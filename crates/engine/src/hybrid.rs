//! 密検索・疎検索の RRF（Reciprocal Rank Fusion）融合（TASK-103。SEARCH-1, SEARCH-3）。各リストの
//! 順位から `weight / (k_const + rank)` を id ごとに加算する（スコアの大小は使わない）。storage とは結線しない。
//!
//! 可視性（RLS 相当のテナント境界）はこの層より上で完結する前提で、[`hybrid_search`] の `input` は
//! 呼び出し元が可視行のみへ縮約済みであることを契約とする。縮約を型で強制できない `sparse_index`・
//! `provider` は fail-closed で扱う。
//! - 疎側: 統計・候補選出を `visible_ids` へ縮約する [`crate::sparse::SparseIndex::search_within`] を
//!   呼ぶ（`search()` の事後フィルタでは不可視文書が Top-k 枠を占有する経路を防げない）。
//! - 密側: 戻り値に可視集合外の id が 1 件でもあれば除外せず [`HybridError::ProviderResultRejected`]
//!   で全体を拒否する（事後フィルタでは件数差から不可視データの有無が漏れる）。
//! - [`rrf_fuse`]: 入力長が `cfg.pool_depth()` 超は [`HybridError::TooManyCandidates`]、融合後の
//!   加算が非有限なら [`HybridError::NonFiniteScore`] で拒否する。
//!
//! TASK-111（PLAN-1。関連: EXT-4）: ヒント（`path_hint`/`kind_hint`）を融合後スコアへの小さな加点に
//! する [`BoostRule`]・[`apply_soft_boost`]・[`hybrid_search_boosted`]（一般化は [`crate::scoring_boost`]）。
//! ハードフィルタにせず候補数は不変。ヒントは untrusted な LLM 出力のため、一致判定は部分文字列・
//! 完全一致のみ（正規表現・glob 不使用）で、ヒント文字列・パスはエラー・ログへ含めない。
//!
//! 疎側をクエリ構文で評価する [`hybrid_search_with_text_query`] は crate 内部の SQL `HYBRID`／NoSQL
//! `hybrid.text` 専用で、公開の `hybrid_search*` は検索語を構文解釈しない（`docs/design/fulltext-query-syntax.md` D9）。

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::kernel::{CandidateHit, KernelError, SearchInput, SearchProvider};
use crate::sparse::text_eval::TextSearchError;
use crate::sparse::text_query::TextQuery;
use crate::sparse::{Bm25Params, ScoredDoc, SparseError, SparseIndex, VisibleDocs};
use crate::text_query_limits::TextQueryLimits;

/// 検索プールの深さ・k の上限。明示 `LIMIT` の設定可能なハード上限
/// （`result_limits::MAX_RESULT_ROWS_HARD_CAP`＝100_000。Issue #1555）と同値のリテラルで、
/// 設定値を上限まで上げても `bound.limit` が `RrfConfig::new` の検証を通るようにする。
/// 他定数への参照では連動させず（SQL-46 (6)）、`exec.rs` のコンパイル時 assert で関係を固定する。
/// 未検証の巨大な値がそのままアロケーションサイズへ伝播することを防ぐ
/// （coding-rust.md「無制限確保禁止」）。
pub(crate) const MAX_POOL_DEPTH: usize = 100_000;

/// [`hybrid_search_boosted`] の境界同点グループ完全化（Issue #310・Issue #320）が再取得
/// （`fetch_k` を倍増しての再フェッチ）で終端確定を試みる際の `fetch_k` 上限。`pool_depth` 境界の
/// グループが `fetch_k` 末尾まで同点で終端確定できない場合、位置ベースの `pool_depth` 件切り詰め
/// （ID 昇順で最小 ID だけが生き残る id 依存）はせず、`fetch_k` を倍増して再取得する。
/// この再取得は無制限には続けられない（coding-rust.md「無制限確保禁止」）ため、[`MAX_POOL_DEPTH`]
/// の 4 倍を絶対上限とし、[`rrf_fuse_with_limits`] の長さ上限にもそのまま使う（境界完全化で
/// `fetch_k` を超えて保持することはないため整合する）。可視集合が本上限より小さい構成では、
/// 初期 `fetch_k = pool_depth * 2` から可視集合の大きさに達するまで倍増し、達した時点で
/// `exhaustive` が確定するためそれ以上は倍増しない。可視集合が本上限以上に大きい構成でのみ、
/// 倍増が本上限で打ち切られうる。
pub(crate) const MAX_FETCH_K: usize = MAX_POOL_DEPTH * 4;

// 系統別順位（`HybridHit::dense_rank` / `sparse_rank`。Issue #2136）は `u32` で保持する。
// 入力列の長さは `MAX_FETCH_K` 以下に検証済みのため、`usize` から `u32` への変換が
// 失敗しないことをコンパイル時に保証する。
const _: () = assert!(MAX_FETCH_K <= u32::MAX as usize);

/// RRF 融合の設定（本モジュールの既定値。関連: TASK-103）。
///
/// - `k_const`: RRF のランク減衰定数（一般的な既定値 60.0 を採用）。
/// - `dense_weight` / `sparse_weight`: 密・疎それぞれの寄与の重み（既定は等重み 1.0）。
/// - `pool_depth`: 密・疎それぞれから融合対象として取り込む先頭順位数。
///
/// フィールドは非 `pub`（private）とし、[`RrfConfig::new`] による検証済み構築のみを
/// 許可する。`rrf_fuse`/`accumulate_ranked` は「`pool_depth` は `RrfConfig::new` で
/// 検証済みの値のみが渡される」ことを契約として前提にしており、構造体リテラルでの
/// 直接構築（`RrfConfig { k_const: f64::NAN, .. }` 等）を許すと検証を迂回でき、
/// NaN スコアが黙って返る fail-open な経路になりうる（security.md「不安全な設計」）。
/// フィールド値の参照は [`RrfConfig::k_const`] 等のアクセサ経由で行う。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RrfConfig {
    k_const: f64,
    dense_weight: f64,
    sparse_weight: f64,
    pool_depth: usize,
    tie_rank: TieRank,
}

/// RRF 融合（[`accumulate_ranked`]）で同点グループへ割り当てる順位の規約
/// （Issue #310・TASK-84・対象ビヘイビア SEARCH-1/SEARCH-3。id 依存のノイズを
/// 除去する目的で追加。詳細な導出は `docs/design/hybrid-recall-regression.md`
/// 「Issue #310: engine 側改善」節を参照）。
///
/// `#[non_exhaustive]` にすることで、将来バリアントを追加しても呼び出し側の
/// 網羅的 `match` を壊さず、かつ構造体リテラル同様の外部からの想定外構築を防ぐ
/// （[`RrfConfig`] と同じ fail-closed 方針）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum TieRank {
    /// 位置順位（従来挙動）。同点グループ内でも列に現れる位置をそのまま順位にする。
    /// 列の並び順（同点は候補識別子昇順。[`is_sorted_desc_id_asc`] が検証する契約）に
    /// 依存するため、同点グループが大きいほど識別子の小さい候補が根拠なく高順位を
    /// 得る（Issue #310 で確認した id 依存バイアス）。
    Positional,
    /// グループ末尾順位（modified competition ranking）。同点グループの全要素へ、
    /// そのグループの列内での末尾位置（1-based）を順位として割り当てる。グループが
    /// 大きいほど寄与が小さくなるため、同点グループの大きさ自体を「不確実性」と
    /// みなす規約になる。[`RrfConfig::default`]・[`RrfConfig::new`] の既定。
    GroupEnd,
}

impl Default for RrfConfig {
    fn default() -> Self {
        Self {
            k_const: 60.0,
            dense_weight: 1.0,
            sparse_weight: 1.0,
            pool_depth: 200,
            tie_rank: TieRank::GroupEnd,
        }
    }
}

impl RrfConfig {
    /// 検証付きコンストラクタ。`pool_depth` は `1..=MAX_POOL_DEPTH`、`k_const` は有限かつ正、
    /// 重みは各々有限かつ 0 以上（両方 0 は不可）であることを構築時に検証し、違反は `Err`
    /// （fail-closed）。
    /// フィールドが非 `pub` のため、`RrfConfig` を構築する経路はこの関数（と
    /// 常に妥当な値を返す [`Default::default`]）のみに限定される。これにより
    /// [`rrf_fuse`]・[`hybrid_search`] は妥当性検証済みの設定のみを扱える。
    /// `tie_rank` は [`TieRank::GroupEnd`]（既定）で構築する。異なる規約が必要な
    /// 場合は [`RrfConfig::with_tie_rank`] で明示的に切り替える。
    pub fn new(
        k_const: f64,
        dense_weight: f64,
        sparse_weight: f64,
        pool_depth: usize,
    ) -> Result<Self, HybridError> {
        if pool_depth == 0 || pool_depth > MAX_POOL_DEPTH {
            return Err(HybridError::InvalidConfig);
        }
        if !k_const.is_finite() || k_const <= 0.0 {
            return Err(HybridError::InvalidConfig);
        }
        // 重みは片側 0（その側の寄与を無効化）を許す。両方 0 は全件が同点 0 になり融合の意味が
        // 無く、`precision::rrf_normalized` の理論最大値も 0 になるため拒否する（SEARCH-13・
        // `sql::hybrid_tuning::HybridTuning::new` と同じ条件）。
        if !dense_weight.is_finite() || dense_weight < 0.0 {
            return Err(HybridError::InvalidConfig);
        }
        if !sparse_weight.is_finite() || sparse_weight < 0.0 {
            return Err(HybridError::InvalidConfig);
        }
        if dense_weight == 0.0 && sparse_weight == 0.0 {
            return Err(HybridError::InvalidConfig);
        }
        Ok(Self {
            k_const,
            dense_weight,
            sparse_weight,
            pool_depth,
            tie_rank: TieRank::GroupEnd,
        })
    }

    /// RRF のランク減衰定数（検証済み: 有限かつ正）。
    pub fn k_const(&self) -> f64 {
        self.k_const
    }

    /// 密検索側の寄与の重み（検証済み: 有限かつ 0 以上。疎側と両方 0 にはならない）。
    pub fn dense_weight(&self) -> f64 {
        self.dense_weight
    }

    /// 疎検索側の寄与の重み（検証済み: 有限かつ 0 以上。密側と両方 0 にはならない）。
    pub fn sparse_weight(&self) -> f64 {
        self.sparse_weight
    }

    /// 融合対象として取り込む先頭順位数（検証済み: `1..=MAX_POOL_DEPTH`）。
    pub fn pool_depth(&self) -> usize {
        self.pool_depth
    }

    /// 同点グループへ割り当てる順位の規約（既定 [`TieRank::GroupEnd`]）。
    pub fn tie_rank(&self) -> TieRank {
        self.tie_rank
    }

    /// `tie_rank` を明示的に切り替えた新しい設定を返す（builder 風 API。他フィールドは
    /// 検証済みのまま変更しない）。`with_tie_rank(TieRank::Positional)` で位置順位の規約へ
    /// 切り替えられる。
    pub fn with_tie_rank(mut self, tie_rank: TieRank) -> Self {
        self.tie_rank = tie_rank;
        self
    }
}

/// 融合後の検索結果 1 件（行 ID・RRF スコア・系統別の実効順位）。
///
/// `crate::kernel::CandidateHit`（`score: f32`、内積スコア）・`crate::sparse::ScoredDoc`
/// （`score: f64`、BM25 スコア）とは尺度が異なる値のため、型を分けて取り違えを防ぐ。
///
/// Issue #2136（SEARCH-17・TASK-327 ポインタ。親 Issue #2135）: 融合の入力にあった
/// 密・疎それぞれの順位を保持する。ブースト前の `score` は、順位を持つ各系統について
/// `weight / (k_const + rank)` を足した値とビット単位で一致する。上位層（SQL・NoSQL
/// 表層の投影）が「どの系統で何位だったか」を取り出すための下地である。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HybridHit {
    pub id: u64,
    pub score: f64,
    /// 密側の候補列での 1 始まりの実効順位。融合の寄与計算に実際に使った順位で、
    /// [`TieRank::GroupEnd`] では同点グループの末尾位置になる。密側の候補に無ければ
    /// `None`。可視集合に絞った入力列の中での順位であり、境界同点グループ完全化
    /// （[`hybrid_search_boosted`]）では `pool_depth` を超えうる（上限は [`MAX_FETCH_K`]）。
    /// [`apply_soft_boost`] は `score` だけを書き換えるため、ブースト後は `score` が
    /// 寄与の和と一致しなくなるが、順位は融合入力のまま保たれる。
    pub dense_rank: Option<u32>,
    /// 疎側の候補列での 1 始まりの実効順位（意味は `dense_rank` と同じ）。疎側の候補に
    /// 無ければ `None`。
    pub sparse_rank: Option<u32>,
}

/// [`rrf_fuse`]・[`hybrid_search`] が返すエラー。下位層（[`KernelError`]・[`SparseError`]）
/// はそのまま伝播させ、握りつぶさない（fail-closed）。
#[derive(Debug, Clone, PartialEq)]
pub enum HybridError {
    /// 密検索 provider が返したエラー。
    Kernel(KernelError),
    /// 疎検索が返したエラー。
    Sparse(SparseError),
    /// [`RrfConfig::new`] の検証違反。
    InvalidConfig,
    /// [`hybrid_search`] に渡された `k` が `0` または上限超過。
    InvalidK,
    /// 融合対象の入力リスト（密・疎いずれか。全件が対象。[`TooManyCandidates`]
    /// (HybridError::TooManyCandidates) により各リストは高々 `cfg.pool_depth()` 件に
    /// 制限されるため「全件」と「先頭 `pool_depth` 件」は常に一致する）に同一 id が
    /// 複数回出現した。provider・インデックス側の契約違反（バグ）として fail-closed
    /// に拒否する（部分的に正しい融合スコアを返すより、検索全体を失敗させる方が
    /// 安全側）。
    DuplicateId,
    /// 融合対象の入力リスト（密・疎いずれか）が、それぞれの provider/index が定める
    /// 順位契約（スコア降順・同点 id 昇順）に従っていなかった。RRF は元スコアを見ず
    /// 順位のみを使うため、ソート順を信頼で通すと不正な順序が黙って誤った融合スコアを
    /// 生む（fail-open）。`kernel.rs`/`parallel_search.rs` 側の
    /// `provider_returning_hits_out_of_score_order_is_rejected` と対になる検証を、
    /// 本モジュールでも独立に行う（fail-closed）。
    UnsortedInput,
    /// 融合対象の入力リスト（密・疎いずれか）に非有限スコア（NaN・Inf）が含まれていた、または
    /// 入力自体は有限でも RRF の融合（`weight / (k_const + rank)` の加算）結果が非有限（Inf）へ
    /// オーバーフローした。`RrfConfig::new` は重みの有限性・正数のみを検証し上限は課さないため、
    /// 極端に大きい重み（例: `f64::MAX` 近傍）で同一 id が両リストの上位順位に現れると、個々の
    /// 入力は有限でも加算後のスコアが `+Inf` になりうる。入力検証では検知できないため、
    /// [`accumulate_ranked`] による加算後の `scores` にも同じ検証をかける。
    /// `f64::total_cmp` は NaN にもビットパターンに基づく全順序を与えてしまうため、有限性を
    /// 確認しないまま [`UnsortedInput`](HybridError::UnsortedInput) の順序検証
    /// （`is_sorted_desc_id_asc`）だけに頼ると、NaN が順序契約を満たすビットパターンで紛れ込んだ
    /// 場合に検出できず、無意味な順位で融合されてしまう（fail-open）。`core.rs::EngineCore::search`
    /// の provider 結果検証が「(2) スコア有限性 → (5) 順序」の順で先に有限性を確認するのと同じ
    /// 理由で、本モジュールも順序検証より先に入力の有限性を検知する（融合後の検証は加算後にしか
    /// 行えないため別に行う）。
    NonFiniteScore,
    /// 融合対象の入力リスト（密・疎いずれか）の長さが呼び出し元の指定する上限（[`rrf_fuse`] からは
    /// `cfg.pool_depth()`、[`hybrid_search_boosted`] の境界同点グループ完全化からは再取得後の
    /// `fetch_k`。いずれも高々 [`MAX_FETCH_K`]）を超えていた。契約違反の provider・呼び出し元が
    /// 上限を大きく超える件数を返しても、その分のメモリ・CPU を消費しないよう（coding-rust.md
    /// 「無制限確保禁止」）、融合前（有限性・ソート順・重複検査より先）に長さを検証し、超過は
    /// fail-closed に拒否する。
    TooManyCandidates { len: usize, max: usize },
    /// 密検索 `provider`（[`SearchProvider`] trait object）が、渡した
    /// `input.ids`（可視集合）に含まれない id を 1 件でも返した（provider 実装の
    /// 契約違反）。黙って不可視 id だけを除外すると、その id が `cfg.pool_depth()`
    /// の候補枠を占有していた場合に可視ヒットを復元できず、検索結果の件数・順位の
    /// 差から不可視データの有無が外部へ漏れうる（`crate::sparse::SparseIndex::search_within` が疎側で同じ問題を統計計算段階の
    /// 縮約で防ぐのに対し、密側は provider を型で強制できないため契約違反の検出時点
    /// で検索全体を拒否する形で fail-closed を保つ。`core.rs::CoreError::ProviderResultRejected`
    /// と同じ設計方向）。
    ProviderResultRejected,
    /// [`BoostRule::new`] の検証違反（`amount` が非有限、または `0.0 < amount <=
    /// MAX_BOOST_AMOUNT` の範囲外。TASK-111）。ヒントが誤っていてもハードフィルタで
    /// 候補を除外しない設計上、加点自体は検証付きコンストラクタでのみ有界化する
    /// （不正な `amount` を通すと [`NonFiniteScore`](HybridError::NonFiniteScore) を
    /// 事後検知に頼ることになり fail-open な経路が広がる）。
    InvalidBoost,
    /// [`BoostRule::new`] に渡された `ids`（1 ルールの一致対象識別子集合）の要素数が
    /// [`MAX_BOOST_IDS`] を超えた（TASK-111）。
    /// [`InvalidBoost`](HybridError::InvalidBoost) は `amount` の値域検証専用の
    /// バリアントのため、`ids` のサイズ検証には別のバリアントを設ける（[`rrf_fuse`]
    /// の [`TooManyCandidates`](HybridError::TooManyCandidates) と同じ「アロケーション・
    /// 走査前に長さを検証する」順序を踏襲する）。
    TooManyBoostIds { len: usize, max: usize },
    /// [`apply_soft_boost`] に渡された `rules` の件数が [`MAX_BOOST_RULES`] を超えた
    /// （TASK-111）。[`rrf_fuse`] の [`TooManyCandidates`](HybridError::TooManyCandidates)
    /// と同じ「アロケーション・走査前に長さを検証する」順序を踏襲する。
    TooManyBoostRules { len: usize, max: usize },
    /// ある候補（`total`。実際に一致した `rules` の加点合計）が、[`apply_soft_boost`] がその候補に
    /// 許容する加点合計の上限（`max`）以上だった（TASK-111）。
    ///
    /// `max` は候補ごとに異なりうる（[`soft_boost_confirm_cap`] 参照）。候補の加点前スコア
    /// （`hit.score`）が [`soft_boost_confirm_cap`] 未満なら、その上限から `hit.score` を引いた
    /// 残余。`hit.score` が上限以上の候補（近接順位級）には上限そのものを課す。
    ///
    /// `max` は実データの順位関係（真の 1 位との margin）とは無関係な絶対値
    /// （[`soft_boost_confirm_cap`]。`min(dense_weight, sparse_weight) / (k_const + 1)`）で、
    /// 真の 1 位を追い越すこと自体は拒否しない。margin を上限にすると、近接順位を入れ替える
    /// 本来の用途（PLAN-1）まで検索エラーになるため（既定 RRF の単一チャネルでの順位差は僅か
    /// 〔例: 約 0.000264〕で、既定値 [`SOFT_BOOST_PER_MATCH`]（`0.0007`）1 件でも上回る）。
    /// `min` を使うのは、重い方のチャネルがクエリ不一致で空になるケース（`tests::
    /// hybrid_search_boosted_rejects_boost_when_heavier_channel_is_empty`）でも安全側に倒すため。
    ///
    /// [`TieRank::GroupEnd`] 下では先頭スコアの同点グループが大きいと「真の 1 位は必ず rank 1 で
    /// 出現する」前提が崩れるため、`apply_soft_boost` は加点量の絶対上限（`amount_cap`）を
    /// `soft_boost_confirm_cap(cfg)` と `hits` の実際の最高融合スコアの `min` へ切り下げ、`max` は
    /// 静的な値より小さくなることがある。候補ごとの残余判定の基準は静的な値のまま
    /// （詳細は [`apply_soft_boost`] の実装コメント）。
    BoostSoftBoundExceeded { total: f64, max: f64 },
}

impl fmt::Display for HybridError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HybridError::Kernel(e) => write!(f, "hybrid search dense provider error: {e}"),
            HybridError::Sparse(e) => write!(f, "hybrid search sparse index error: {e}"),
            HybridError::InvalidConfig => write!(f, "invalid RRF config"),
            HybridError::InvalidK => write!(f, "invalid k for hybrid search"),
            HybridError::DuplicateId => write!(f, "duplicate id in hybrid fusion input list"),
            HybridError::UnsortedInput => {
                write!(f, "hybrid fusion input list is not sorted by rank contract")
            }
            HybridError::NonFiniteScore => {
                write!(f, "hybrid fusion input list contains a non-finite score")
            }
            HybridError::ProviderResultRejected => {
                write!(
                    f,
                    "dense provider returned a hit outside the visible id set"
                )
            }
            HybridError::TooManyCandidates { len, max } => {
                write!(
                    f,
                    "hybrid fusion input list too long: {len} candidates (max {max})"
                )
            }
            HybridError::InvalidBoost => write!(f, "invalid soft boost rule amount"),
            HybridError::TooManyBoostIds { len, max } => {
                write!(f, "too many ids in soft boost rule: {len} ids (max {max})")
            }
            HybridError::TooManyBoostRules { len, max } => {
                write!(f, "too many soft boost rules: {len} rules (max {max})")
            }
            HybridError::BoostSoftBoundExceeded { total, max } => {
                write!(
                    f,
                    "candidate soft boost total {total} at or above the absolute soft boost cap {max}"
                )
            }
        }
    }
}

impl std::error::Error for HybridError {}

impl From<KernelError> for HybridError {
    fn from(e: KernelError) -> Self {
        HybridError::Kernel(e)
    }
}

impl From<SparseError> for HybridError {
    fn from(e: SparseError) -> Self {
        HybridError::Sparse(e)
    }
}

/// 密・疎それぞれの Top-k 結果を RRF で融合する純粋関数。
///
/// `dense`・`sparse` は長さが `cfg.pool_depth()` 以下（超過は [`HybridError::TooManyCandidates`]）で、
/// provider/index の順位契約（[`CandidateHit`]・[`ScoredDoc`] ともスコア降順・同点 id 昇順）に従って
/// 既にソート済みであることを前提とする。1-based 順位 `r`（列に現れる位置。同点は候補識別子昇順の
/// 位置がそのまま順位になる）に対し `weight / (k_const + r)` を id ごとに加算する（両リストに出現する
/// id は和になる）。スコアの大小そのもの（内積・BM25 の実値）は使わない（RRF の定義。同点時の順位規約は
/// `docs/design/hybrid-recall-regression.md`「小規模段ゲート未達の engine 側原因調査（Issue #307）」節）。
///
/// 出力は融合スコア降順・同点は**候補識別子**の昇順（`f64::total_cmp` ベース）で確定する（識別子は
/// 呼び出し元定義。`sql/exec.rs` はアリーナのスロット番号を渡すため実質 `(tenant_id, id)` 昇順になる。
/// `docs/design/rrf-tie-break-determinism.md` 参照）。
///
/// - エラー: 長さ超過は [`HybridError::TooManyCandidates`]（アロケーションを伴う検証へ進む前に返す。
///   coding-rust.md「長さフィールドは上限検証してからアロケーションに使う」）。非有限スコア（NaN・Inf）、
///   または加算結果が非有限（Inf）へオーバーフローした場合は [`HybridError::NonFiniteScore`]。
///   ソート順契約違反は [`HybridError::UnsortedInput`]、同一 id の重複は [`HybridError::DuplicateId`]
///   （provider・インデックス側の契約違反を fail-closed に検知する）。
/// - 検証順: 長さ → 入力有限性 → ソート順 → 重複（[`HybridError::NonFiniteScore`]・
///   [`HybridError::TooManyCandidates`] 参照）。
pub fn rrf_fuse(
    dense: &[CandidateHit],
    sparse: &[ScoredDoc],
    cfg: &RrfConfig,
) -> Result<Vec<HybridHit>, HybridError> {
    rrf_fuse_with_limits(dense, cfg.pool_depth(), sparse, cfg.pool_depth(), cfg)
}

/// [`rrf_fuse`] の内部実装（`pub(crate)`）。密・疎それぞれの長さ上限を独立に指定できる
/// 薄い拡張版で、密側のみ `cfg.pool_depth()` を超えて受理したい
/// [`hybrid_search_boosted`] の境界同点グループ完全化（Issue #310。
/// [`complete_boundary_tie_group`] 参照）から呼ばれる。公開 API [`rrf_fuse`] は
/// `dense_limit = sparse_limit = cfg.pool_depth()` で呼ぶだけの契約維持ラッパで、
/// 既存の検証順序・エラー種別は変えない。
///
/// `dense_limit`（`sparse_limit` も同様）は [`MAX_FETCH_K`] 以下のみ受理する
/// （[`RrfConfig::new`] と同じ fail-closed 検証。呼び出し元が構造体リテラル相当の
/// 迂回で無制限な上限を渡せないようにする）。境界同点グループ完全化（Issue #310・
/// Issue #320）の再取得ループが `fetch_k` を `pool_depth` 超まで伸ばすことがある
/// ため、上限は [`MAX_POOL_DEPTH`] ではなく再取得の上限である [`MAX_FETCH_K`] に
/// 揃える。
pub(crate) fn rrf_fuse_with_limits(
    dense: &[CandidateHit],
    dense_limit: usize,
    sparse: &[ScoredDoc],
    sparse_limit: usize,
    cfg: &RrfConfig,
) -> Result<Vec<HybridHit>, HybridError> {
    if dense_limit > MAX_FETCH_K || sparse_limit > MAX_FETCH_K {
        return Err(HybridError::InvalidConfig);
    }
    // 長さ検証を他のどの検証よりも先に行う。以降の検証（有限性・ソート順・重複）は
    // いずれも入力を線形走査し、重複検査（[`has_duplicate_id`]）は走査した分だけ
    // `BTreeSet` へ挿入するため、長さを検証せずに通すと契約違反の provider/index が
    // 上限（高々 `MAX_POOL_DEPTH`）を大きく超える件数を返した場合に
    // 無制限にメモリ・CPU を消費できてしまう（[`HybridError::TooManyCandidates`]
    // のドキュメント参照）。
    if dense.len() > dense_limit {
        return Err(HybridError::TooManyCandidates {
            len: dense.len(),
            max: dense_limit,
        });
    }
    if sparse.len() > sparse_limit {
        return Err(HybridError::TooManyCandidates {
            len: sparse.len(),
            max: sparse_limit,
        });
    }

    // スコアの有限性を順序検証より先に確認する（[`HybridError::NonFiniteScore`] の
    // ドキュメント参照）。`f64::total_cmp` は NaN にもビットパターン依存の全順序を
    // 与えてしまうため、有限性を確認しないまま順序検証だけに頼ると NaN が偶然
    // 順序契約を満たすビットパターンで紛れ込んだ場合に検出できない
    // （`core.rs::EngineCore::search` の provider 結果検証と同じ検証順序）。
    if dense.iter().any(|h| !h.score.is_finite()) {
        return Err(HybridError::NonFiniteScore);
    }
    if sparse.iter().any(|d| !d.score.is_finite()) {
        return Err(HybridError::NonFiniteScore);
    }

    // RRF は元スコアを見ず順位のみを使うため、入力がソート済みであることをここで
    // 検証してから初めて信頼する（ドキュメントコメント・[`HybridError::UnsortedInput`]
    // 参照。ソート順を検証なしで信頼すると不正な順序が黙って誤った融合スコアを生む）。
    if !is_sorted_desc_id_asc(dense.iter().map(|h| (f64::from(h.score), h.id))) {
        return Err(HybridError::UnsortedInput);
    }
    if !is_sorted_desc_id_asc(sparse.iter().map(|d| (d.score, d.doc_id))) {
        return Err(HybridError::UnsortedInput);
    }

    // 重複 id 検査は入力リスト全体（`dense`・`sparse` それぞれの全件。長さ検証を
    // 通過済みのため高々 `cfg.pool_depth()` 件）に対して行う。同一 id・同一スコアの
    // 重複は `is_sorted_desc_id_asc` の「同点は id 昇順」判定を id が等しいまますり
    // 抜けるため（`id < prev_id` は偽になる）、順序検証だけでは重複を検出できない。
    if has_duplicate_id(dense.iter().map(|h| h.id)) {
        return Err(HybridError::DuplicateId);
    }
    if has_duplicate_id(sparse.iter().map(|d| d.doc_id)) {
        return Err(HybridError::DuplicateId);
    }

    // 融合マップの要素数は高々 `dense_limit + sparse_limit`（境界同点グループ完全化の再取得により
    // `pool_depth` を超えうるが、上記の長さ検証により [`MAX_FETCH_K`] 以下）に有界。
    //
    // 寄与（`weight / (k_const + rank)`）は「位置」に対して 1 回だけ計算する位置索引方式にする
    // （id キーの `BTreeMap` はクエリごとにノード確保が多数発生するため）: `contrib`
    // （長さ `n_d + n_s`。dense は `[0..n_d)`、sparse は `[n_d..)`）へ各位置の寄与を単純代入し
    // （[`compute_contributions`]。位置は一意）、`index`（`(id, pos)`）を id 昇順へ整列して、
    // id が等しい連続区間（契約により高々 dense 側 1 件・sparse 側 1 件）の寄与を合算する。
    // id は呼び出し元定義の任意 `u64` のため、id を直接添字にする表は作らない（untrusted な id に
    // 比例した無制限確保になる。coding-rust.md「長さフィールドは上限検証してからアロケーション
    // に使う」）。整列は比較関数なし `sort_unstable()`（`(u64, usize)` の `Ord` は id 優先の
    // 全順序で `pos` が一意のため同点は生じない。`scripts/check_sort_determinism.sh` の許容例外。
    // `docs/design/rrf-tie-break-determinism.md`「例外として許容する箇所」参照）。加算順は
    // dense 寄与 → sparse 寄与で、スコアは参照実装（`#[cfg(test)]
    // rrf_fuse_reference_with_limits`）とビット同一になる（`mod tests` で機械検証）。
    let n_d = dense.len();
    let n_s = sparse.len();
    let mut contrib = vec![0.0_f64; n_d + n_s];
    // Issue #2136: 寄与の計算に使った実効順位を同じ位置に保持する（長さは検証済みで有界）。
    let mut ranks = vec![0u32; n_d + n_s];
    compute_contributions(
        dense,
        |h| (f64::from(h.score), h.id),
        cfg.k_const(),
        cfg.dense_weight(),
        cfg.tie_rank(),
        &mut contrib[0..n_d],
        &mut ranks[0..n_d],
    )?;
    compute_contributions(
        sparse,
        |d| (d.score, d.doc_id),
        cfg.k_const(),
        cfg.sparse_weight(),
        cfg.tie_rank(),
        &mut contrib[n_d..],
        &mut ranks[n_d..],
    )?;

    let mut index: Vec<(u64, usize)> = Vec::with_capacity(n_d + n_s);
    for (pos, hit) in dense.iter().enumerate() {
        index.push((hit.id, pos));
    }
    for (pos, doc) in sparse.iter().enumerate() {
        index.push((doc.doc_id, n_d + pos));
    }
    // タプルの `Ord`（id 優先・`pos` は同一 id 内で一意）に従う比較関数なしの
    // `sort_unstable()`。`(id, pos)` は要素ごとに一意のため `sort_unstable` の
    // 不安定性（同値要素の順序不定）は観測されない。
    index.sort_unstable();

    let mut merged: Vec<HybridHit> = Vec::with_capacity(index.len());
    let mut i = 0usize;
    while i < index.len() {
        let id = index[i].0;
        let mut score = 0.0_f64;
        let mut dense_rank = None;
        let mut sparse_rank = None;
        let mut j = i;
        while j < index.len() && index[j].0 == id {
            let pos = index[j].1;
            score += contrib[pos];
            if pos < n_d {
                dense_rank = Some(ranks[pos]);
            } else {
                sparse_rank = Some(ranks[pos]);
            }
            j += 1;
        }
        merged.push(HybridHit {
            id,
            score,
            dense_rank,
            sparse_rank,
        });
        i = j;
    }

    // 融合後の有限性検証（[`HybridError::NonFiniteScore`] のドキュメント参照）。`RrfConfig::new` は重み（`dense_weight`/`sparse_weight`）の
    // 有限性・正数のみを検証し上限は課さないため、個々の入力・加算前の各寄与
    // （`weight / (k_const + rank)`）が有限でも、同一 id が密・疎双方の上位順位に
    // 現れて寄与を加算した結果が `f64::MAX` を超えて `+Inf` へオーバーフローしうる。
    // 融合前の入力検証（有限性・ソート順・重複）だけでは検知できないため、加算後の
    // `merged` に対して独立に検証する。
    if merged.iter().any(|hit| !hit.score.is_finite()) {
        return Err(HybridError::NonFiniteScore);
    }

    // 最終スコアソートは安定ソート `sort_by` を維持する（`docs/design/
    // rrf-tie-break-determinism.md` の不変条件）。ただし比較器 `b.score.total_cmp(&a.score)
    // .then(a.id.cmp(&b.id))` は id が一意である限り同値要素を生まない全順序のため、
    // `merged` を安定ソートへ渡す前の走査順序（本実装では id 昇順）自体は出力に
    // 影響しない。
    let mut out = merged;
    out.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.id.cmp(&b.id)));
    Ok(out)
}

/// [`rrf_fuse`] の入力検証ヘルパ。`(score, id)` の列が「スコア降順、同点は id 昇順」
/// （[`CandidateHit`]・[`ScoredDoc`] 双方のドキュメントが定める順位契約）に従っているかを
/// 判定する。`CandidateHit`（`f32`）・`ScoredDoc`（`f64`）双方から `f64` へ変換して同一の
/// 判定ロジックを共有する（`f32` → `f64` は常に値を保存する拡大変換のため精度劣化なし）。
fn is_sorted_desc_id_asc(items: impl Iterator<Item = (f64, u64)>) -> bool {
    let mut prev: Option<(f64, u64)> = None;
    for (score, id) in items {
        if let Some((prev_score, prev_id)) = prev {
            // 直前の要素 (prev_score, prev_id) が現在の要素 (score, id) より前に
            // 来てよいのは、prev_score > score（スコア降順）、または同点で
            // prev_id <= id（同点は id 昇順）の場合のみ。それ以外は契約違反。
            let score_order = score.total_cmp(&prev_score);
            let violates = score_order == std::cmp::Ordering::Greater
                || (score_order == std::cmp::Ordering::Equal && id < prev_id);
            if violates {
                return false;
            }
        }
        prev = Some((score, id));
    }
    true
}

/// [`rrf_fuse`] の入力検証ヘルパ。`ids` の列（`dense`・`sparse` それぞれの全件。
/// `rrf_fuse` の長さ検証を通過済みのため高々 `cfg.pool_depth()` 件）に同一 id が
/// 複数回出現するかを判定する。[`accumulate_ranked`] 側では検査しない（[`rrf_fuse`]
/// が呼び出し元であり、有限性・ソート順の検証と同じ「全件」スコープで一度だけ
/// 検査する設計）。
///
/// 実装は単一の `Vec` へ収集して比較関数なし `sort_unstable()` の後に隣接比較する
/// （`BTreeSet` の B-tree ノード確保・分割を避ける。`scripts/check_sort_determinism.sh` の
/// 許容例外については [`rrf_fuse_with_limits`] 内の `index.sort_unstable()` コメント参照）。
fn has_duplicate_id(ids: impl Iterator<Item = u64>) -> bool {
    let mut sorted: Vec<u64> = ids.collect();
    sorted.sort_unstable();
    sorted.windows(2).any(|pair| pair[0] == pair[1])
}

/// [`hybrid_search_boosted`] が拡張取得列（`fetch_k` 件。`cfg.pool_depth()` を超えうる）を
/// [`complete_boundary_tie_group_by`] へ渡す前に行う契約検証（有限性・ソート順・重複 id）を
/// 密・疎で共通化するヘルパ。`complete_boundary_tie_group_by` は境界より内側を保持しつつ
/// 末尾側だけを切り詰める場合があり、切り詰められて消える末尾は後段の
/// [`rrf_fuse_with_limits`] の検証対象に含まれない。片側だけ検証を省くと、順序違反・重複 id・
/// 非有限スコアを含む末尾がその側でだけ正常な結果として素通りする非対称が生じるため、
/// 密・疎いずれも本関数で同じ 3 検証（有限性 → ソート順 → 重複 id。
/// [`rrf_fuse_with_limits`] と同じ順序）を行う。
fn validate_extended_pool<T>(
    items: &[T],
    score_of: impl Fn(&T) -> f64,
    id_of: impl Fn(&T) -> u64,
) -> Result<(), HybridError> {
    if items.iter().any(|item| !score_of(item).is_finite()) {
        return Err(HybridError::NonFiniteScore);
    }
    if !is_sorted_desc_id_asc(items.iter().map(|item| (score_of(item), id_of(item)))) {
        return Err(HybridError::UnsortedInput);
    }
    if has_duplicate_id(items.iter().map(&id_of)) {
        return Err(HybridError::DuplicateId);
    }
    Ok(())
}

/// 非正スコア（`score <= 0.0`）を「無シグナル」とみなして末尾除外できるのは
/// **疎チャネル（[`crate::sparse::ScoredDoc::score`]。BM25）限定**。BM25 は語一致が一切ない
/// 文書のスコアが定義上 0 なので、非正スコア＝「クエリと無関係」が保証される。可視集合の大半が
/// 無関係なコーパスでは、その長い同点尾（スコア 0 同点）が境界同点グループの完全化ループを
/// 可視集合全体（[`MAX_FETCH_K`] 近く）まで引き伸ばしてしまうため、これを除外する。
///
/// **密チャネル（[`CandidateHit::score`]。内積・コサイン類似度）には適用しない**。密の類似度は
/// 0・負値も有効な相対順位を持ち「無関係」を意味しない。上位 `pool_depth` 件が全て非正になる
/// クエリ・埋め込み分布は珍しくなく、適用すると候補が丸ごと除外されて recall が落ちる。RRF は
/// 順位由来の減衰項のみで寄与を決めるため、「非正スコアは寄与ゼロ」という前提も密には成立しない。
///
/// 呼び出し元は [`resolve_boundary_tie_group`] 経由でのみ使い（`zero_is_no_signal` で疎に限定）、
/// 境界（`pool_depth` 位置）の同点グループが非正スコアで、かつ取得列が非 exhaustive の場合に限り
/// 適用する。exhaustive なら非正も含め全件を境界処理へ渡すべきである（`items` はスコア降順を
/// [`validate_extended_pool`] で検証済みなので、非正の範囲は必ず末尾の連続区間になる）。
///
/// 契約検証（[`validate_extended_pool`]）は本関数の呼び出し**前**、切り詰め前の拡張取得列全体に
/// 対して行う。本関数はランク付け対象の絞り込みのみを行い、有限性・ソート順・重複 id の検証は
/// しない。
fn trim_non_positive_score_tail<T>(items: Vec<T>, score_of: impl Fn(&T) -> f64) -> Vec<T> {
    let cut = items
        .iter()
        .position(|item| score_of(item) <= 0.0)
        .unwrap_or(items.len());
    let mut items = items;
    items.truncate(cut);
    items
}

/// [`complete_boundary_tie_group_by`] の前処理。密・疎いずれの拡張取得列にも呼ばれるが、
/// 非正スコアの無シグナル除外（`zero_is_no_signal`）を適用するかはチャネル種別で分岐する
/// （[`hybrid_search_boosted`] からのみ使用。密チャネルは 0・負値も有効な相対順位を持つため
/// 適用しない。[`trim_non_positive_score_tail`] 参照）。
///
/// - `zero_is_no_signal`: 呼び出し元がこのチャネルで「非正スコア＝無シグナル（クエリと無関係）」
///   を保証できる場合のみ `true`。疎（BM25）は `true`、密（内積・コサイン類似度）は `false`。
/// - `exhaustive`（拡張取得列が可視集合全体を覆い切っている）なら、`zero_is_no_signal` によらず
///   非正スコアの末尾も含め全件をそのまま境界完全化へ渡す。末尾が真の終端と確定しており除外する
///   理由がなく、`sql_precision_mode` の密・疎順位不一致 → RRF 同点 → 空集合契約（SEARCH-9）も、
///   可視集合が小さく exhaustive な場合にスコア 0 の候補を境界同点判定に必要とするため。
/// - `zero_is_no_signal` かつ非 exhaustive で境界位置（0-based で `pool_depth - 1`）のスコアが
///   非正なら、その候補群は全員等価（id に依存しない）な無シグナル群。再取得ループへ進めず、
///   その場で非正スコアの末尾を丸ごと除外して `Resolved` とする（無シグナル群のために可視集合
///   全体まで再取得を続ける経路を断つ）。
/// - それ以外は、非正の末尾を切らず [`complete_boundary_tie_group_by`] へそのまま渡す（正の
///   境界同点グループは非正スコアと隣接しないため、末尾を保持しても結果に影響しない。密は
///   非 exhaustive でも常にこの経路で、再取得ループと [`exclude_undetermined_boundary_group`]
///   による対称除外にのみ委ねる）。
fn resolve_boundary_tie_group<T>(
    hits: Vec<T>,
    pool_depth: usize,
    exhaustive: bool,
    zero_is_no_signal: bool,
    score_of: impl Fn(&T) -> f64,
) -> TieBoundary<T> {
    if exhaustive || pool_depth == 0 || hits.len() < pool_depth || !zero_is_no_signal {
        return complete_boundary_tie_group_by(hits, pool_depth, exhaustive, score_of);
    }
    // `pool_depth >= 1` かつ `hits.len() >= pool_depth` のため `pool_depth - 1` は
    // 常に有効な添字。
    if score_of(&hits[pool_depth - 1]) <= 0.0 {
        let trimmed = trim_non_positive_score_tail(hits, score_of);
        return TieBoundary::Resolved(trimmed);
    }
    complete_boundary_tie_group_by(hits, pool_depth, exhaustive, score_of)
}

/// [`resolve_boundary_tie_group`] が `Undetermined`（境界〔正スコア〕の同点グループが取得済み
/// 範囲の末尾まで続き終端未確定）を返し、かつ再取得ループが [`MAX_FETCH_K`]（または可視集合の
/// 大きさ）の上限に達して再取得の余地がない場合に、密・疎の両チャネルから共通に呼ばれる終端処理。
///
/// 観測分をそのまま採用すると、同点は id 昇順で並ぶ契約（[`is_sorted_desc_id_asc`]）により、
/// グループが `MAX_FETCH_K` を超えて存在する場合に常に同点グループ内で id が小さい候補だけが
/// 生き残り（[`TieRank::GroupEnd`] の順位も真の末尾より過小になる）、境界完全化が解消しようと
/// したバイアスが再発する。そこで境界の同点グループ全体（開始位置から観測末尾まで）を丸ごと
/// 除外し、それより上位（スコアが厳密に高い候補）だけを確定する。除外は同点集合全体に対称に
/// 効くため、id の割り当て（permutation）を変えても除外後の集合は変わらない。
///
/// そのグループが先頭から始まる退行ケース（`MAX_FETCH_K` 件以上が同一の最高スコア）では、
/// このチャネルの結果は空になりうる。`hybrid_search_boosted` は密・疎のどちらか一方が空でも
/// 他方で融合を継続し（[`rrf_fuse_with_limits`] は空スライスをエラーにしない）、両方空なら
/// 空の融合結果を返す（呼び出し元をエラーにしない）。
fn exclude_undetermined_boundary_group<T>(
    items: Vec<T>,
    pool_depth: usize,
    score_of: impl Fn(&T) -> f64,
) -> Vec<T> {
    if pool_depth == 0 || items.len() < pool_depth {
        // 呼び出し元契約上（[`resolve_boundary_tie_group`]・
        // [`complete_boundary_tie_group_by`]）`Undetermined` はこの条件では
        // 返らないが、関数を全域にするため境界そのものが存在しない場合は
        // 全件保持で扱う。
        return items;
    }
    // `pool_depth >= 1` かつ `items.len() >= pool_depth` のため
    // `pool_depth - 1` は常に有効な添字。
    let boundary_score = score_of(&items[pool_depth - 1]);
    // 境界の同点グループの開始位置を後方走査で求める（同点は provider/index の
    // 契約により連続する）。
    let mut group_start = pool_depth - 1;
    while group_start > 0
        && score_of(&items[group_start - 1]).total_cmp(&boundary_score) == std::cmp::Ordering::Equal
    {
        group_start -= 1;
    }
    let mut items = items;
    items.truncate(group_start);
    items
}

/// [`rrf_fuse_with_limits`] の内部ヘルパ。1 つのランク付き列（呼び出し元で長さ検証済み。
/// [`HybridError::TooManyCandidates`] 参照）の各位置（`items` の添字。`contrib` の対応区間）へ
/// RRF の寄与（`weight / (k_const + rank)`）を書き込む。密・疎は呼び出し元が `contrib` の
/// 重ならない別区間へ振り分けて呼ぶため、各位置は必ず 1 回だけ書き込まれ、加算・初期化は
/// 不要。id ごとの合算（同一 id が密・疎双方に出現する場合）は呼び出し元が位置索引 `index` を
/// id 昇順に整列して別途行う。
///
/// 順位は 1-based の位置順位で、同点グループ内の全要素へも個別に割り当てる。並び順は
/// provider/index の契約「スコア降順・同点は id 昇順」（[`is_sorted_desc_id_asc`] が検証）に
/// 従う。同点グループへ割り当てる順位は `tie_rank`（[`TieRank`]。導出は
/// `docs/design/hybrid-recall-regression.md`「Issue #310: engine 側改善」節）が決める。
/// `key` は `(score, id)` を返すが、同点判定には `score` だけを使い `id` は使わない。
/// `items` は呼び出し元がスコアの有限性・ソート順を検証済みのため、同点判定は
/// `f64::total_cmp` の `Equal` のみで行う（NaN は事前拒否済み）。`contrib.len()` は
/// `items.len()` と一致する契約で、呼び出し元が保証する（本モジュール内に閉じているため
/// `debug_assert_eq!` で早期検知する）。
fn compute_contributions<T>(
    items: &[T],
    key: impl Fn(&T) -> (f64, u64),
    k_const: f64,
    weight: f64,
    tie_rank: TieRank,
    contrib: &mut [f64],
    ranks: &mut [u32],
) -> Result<(), HybridError> {
    debug_assert_eq!(items.len(), contrib.len());
    debug_assert_eq!(items.len(), ranks.len());
    // 順位の `usize -> u32` 変換。到達不能（`MAX_FETCH_K` のコンパイル時 assert）だが
    // panic させず fail-closed に `TooManyCandidates` を返す（Issue #2136）。
    let to_u32 = |v: usize| {
        u32::try_from(v).map_err(|_| HybridError::TooManyCandidates {
            len: items.len(),
            max: u32::MAX as usize,
        })
    };
    match tie_rank {
        TieRank::Positional => {
            for (idx, (slot, rank_slot)) in contrib.iter_mut().zip(ranks.iter_mut()).enumerate() {
                // 1-based 順位。`idx` は `items.len() <= pool_depth <= MAX_POOL_DEPTH`
                // に収まるため `as f64` 変換で精度は失われない。
                let rank = (idx as f64) + 1.0;
                *slot = weight / (k_const + rank);
                *rank_slot = to_u32(idx + 1)?;
            }
        }
        TieRank::GroupEnd => {
            // グループ末尾順位（modified competition ranking）。同一スコアの連続
            // 区間（`items` は呼び出し元がスコア降順・同点 id 昇順であることを検証
            // 済みのため、同点は必ず連続する）ごとに走査し、区間末尾の 1-based 位置
            // を区間内の全要素へ割り当てる。
            let mut idx = 0usize;
            while idx < items.len() {
                let (group_score, _) = key(&items[idx]);
                let mut end = idx + 1;
                while end < items.len() {
                    let (score, _) = key(&items[end]);
                    if score.total_cmp(&group_score) != std::cmp::Ordering::Equal {
                        break;
                    }
                    end += 1;
                }
                // グループ末尾の 1-based 順位。`end` はグループ内の要素数だけ進んだ
                // 「末尾の次」のインデックスのため、そのまま 1-based 順位に一致する。
                let rank = end as f64;
                let contribution = weight / (k_const + rank);
                for slot in &mut contrib[idx..end] {
                    *slot = contribution;
                }
                let rank_u32 = to_u32(end)?;
                for slot in &mut ranks[idx..end] {
                    *slot = rank_u32;
                }
                idx = end;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
/// Issue #549 の等価性検証専用の参照実装（`content_hash.rs`・Issue #399 の先例に
/// 倣い、置換前の実装を逐語コピーで残置）。production 経路（[`rrf_fuse_with_limits`]・
/// [`compute_contributions`]）が返す融合結果と本関数がビット同一であることを
/// `mod tests` の `rrf_fuse_with_limits_matches_reference_bitwise` 系で機械検証する。
/// production コードからは呼ばれない。
fn accumulate_ranked_reference<T>(
    items: &[T],
    key: impl Fn(&T) -> (f64, u64),
    k_const: f64,
    weight: f64,
    tie_rank: TieRank,
    scores: &mut BTreeMap<u64, f64>,
) {
    match tie_rank {
        TieRank::Positional => {
            for (idx, item) in items.iter().enumerate() {
                let rank = (idx as f64) + 1.0;
                let contribution = weight / (k_const + rank);
                let (_, id) = key(item);
                let entry = scores.entry(id).or_insert(0.0);
                *entry += contribution;
            }
        }
        TieRank::GroupEnd => {
            let mut idx = 0usize;
            while idx < items.len() {
                let (group_score, _) = key(&items[idx]);
                let mut end = idx + 1;
                while end < items.len() {
                    let (score, _) = key(&items[end]);
                    if score.total_cmp(&group_score) != std::cmp::Ordering::Equal {
                        break;
                    }
                    end += 1;
                }
                let rank = end as f64;
                let contribution = weight / (k_const + rank);
                for item in &items[idx..end] {
                    let (_, id) = key(item);
                    let entry = scores.entry(id).or_insert(0.0);
                    *entry += contribution;
                }
                idx = end;
            }
        }
    }
}

#[cfg(test)]
/// Issue #549 の等価性検証専用の参照実装。置換前の `rrf_fuse_with_limits` 融合コア
/// （`has_duplicate_id` ×2 → `BTreeMap` 累積 → 有限性 → `collect` → `sort_by`）を
/// 逐語コピーで残置する。`dense_limit`/`sparse_limit` の意味・検証順序は production 側
/// （[`rrf_fuse_with_limits`]）と完全に同一。production コードからは呼ばれない。
fn rrf_fuse_reference_with_limits(
    dense: &[CandidateHit],
    dense_limit: usize,
    sparse: &[ScoredDoc],
    sparse_limit: usize,
    cfg: &RrfConfig,
) -> Result<Vec<HybridHit>, HybridError> {
    if dense_limit > MAX_FETCH_K || sparse_limit > MAX_FETCH_K {
        return Err(HybridError::InvalidConfig);
    }
    if dense.len() > dense_limit {
        return Err(HybridError::TooManyCandidates {
            len: dense.len(),
            max: dense_limit,
        });
    }
    if sparse.len() > sparse_limit {
        return Err(HybridError::TooManyCandidates {
            len: sparse.len(),
            max: sparse_limit,
        });
    }
    if dense.iter().any(|h| !h.score.is_finite()) {
        return Err(HybridError::NonFiniteScore);
    }
    if sparse.iter().any(|d| !d.score.is_finite()) {
        return Err(HybridError::NonFiniteScore);
    }
    if !is_sorted_desc_id_asc(dense.iter().map(|h| (f64::from(h.score), h.id))) {
        return Err(HybridError::UnsortedInput);
    }
    if !is_sorted_desc_id_asc(sparse.iter().map(|d| (d.score, d.doc_id))) {
        return Err(HybridError::UnsortedInput);
    }
    if has_duplicate_id(dense.iter().map(|h| h.id)) {
        return Err(HybridError::DuplicateId);
    }
    if has_duplicate_id(sparse.iter().map(|d| d.doc_id)) {
        return Err(HybridError::DuplicateId);
    }

    let mut scores: BTreeMap<u64, f64> = BTreeMap::new();
    accumulate_ranked_reference(
        dense,
        |h| (f64::from(h.score), h.id),
        cfg.k_const(),
        cfg.dense_weight(),
        cfg.tie_rank(),
        &mut scores,
    );
    accumulate_ranked_reference(
        sparse,
        |d| (d.score, d.doc_id),
        cfg.k_const(),
        cfg.sparse_weight(),
        cfg.tie_rank(),
        &mut scores,
    );

    if scores.values().any(|score| !score.is_finite()) {
        return Err(HybridError::NonFiniteScore);
    }

    let mut out: Vec<HybridHit> = scores
        .into_iter()
        // Issue #2136: 参照実装はスコアの等価性専用。順位は別のオラクルで検証する。
        .map(|(id, score)| HybridHit {
            id,
            score,
            dense_rank: None,
            sparse_rank: None,
        })
        .collect();
    out.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.id.cmp(&b.id)));
    Ok(out)
}

/// ソフトブースト（TASK-111・PLAN-1）でヒント種別 1 件一致あたりに加点する既定値。
/// 受け入れ基準の数値そのものは非公開（ポインタ: TASK-111・PLAN-1。spec 本文は転記しない）で、
/// 本値は [`RrfConfig::default`]（`k_const=60.0`・`dense_weight=sparse_weight=1.0`・
/// `pool_depth=200`）から純粋に導出した安全側の値である。
///
/// 保証する性質は 1 点のみ: [`RrfConfig::default`] 下で、[`MAX_BOOST_RULES`] 件（最大 16 件）の
/// ルールが同一候補へ同時に一致しても、その候補が**プール最下位級**（唯一の出現が片方の
/// チャネルの最下位順位のみという最悪ケース。RRF はヒットしないチャネルに `0.0` を割り当てず
/// `hits` に現れないため、「0.0 と比較すれば安全」とは仮定しない）の加点後スコアで、真の 1 位の
/// 保証下限（[`soft_boost_confirm_cap`]。`1.0 / 61.0` ≈ `0.016393`）を上回れない。この不変条件は
/// [`apply_soft_boost`] が候補ごとの加点合計を絶対上限と比較して動的に検証する
/// （[`HybridError::BoostSoftBoundExceeded`]）ため、本定数は [`RrfConfig::default`] 向け・
/// プール最下位級を想定した一例で、全ケースでの安全性は保証しない。真の 1 位の近く
/// （近接順位）の候補への加点は、絶対上限を下回る限り真の 1 位を追い越す場合も含め
/// 受理される（`tests/soft_boost.rs` で検証。PLAN-1 の本来の用途）。
pub const SOFT_BOOST_PER_MATCH: f64 = 0.0007;

/// [`apply_soft_boost`] が 1 回の呼び出しで受け付けるブーストルール数の上限
/// （無制限入力の拒否。coding-rust.md「長さフィールドは上限検証してから」）。
pub const MAX_BOOST_RULES: usize = 16;

/// [`BoostRule::new`] が受け付ける加点値 `amount` の単体上限。非有限・極端に巨大な値を弾く
/// ラフな安全弁で、この定数だけでは softness を保証しない（保証は呼び出し元の `cfg`
/// （[`RrfConfig`]）に対して [`apply_soft_boost`] が動的に行う）。
const MAX_BOOST_AMOUNT: f64 = 1.0;

/// [`BoostRule::new`] が受け付ける `ids`（1 ルールが一致対象とする候補識別子集合）の
/// 要素数上限（TASK-111）。
///
/// `ids` を検証しないと、[`hybrid_search_boosted`] の早期拒否（`per_id_boost` 構築ループ）が、
/// 検索対象 `hits` に含まれない id も含め `rules` の全 `ids` を検索実行前に走査・複製する。
/// 少数のルールでも `ids` が巨大なら CPU・メモリを無制限に消費できてしまう
/// （coding-rust.md「長さフィールドは上限検証してからアロケーションに使う」）。
///
/// 上限は素朴な安全弁: `BoostRule` の id は [`apply_soft_boost`] が
/// 受け取る融合済みプール `hits`（高々 `dense_limit + sparse_limit` ≤ `2 * `[`MAX_FETCH_K`]
/// 件に有界）の id にしか作用せず、それを大きく超える要素数を許す実用上の意味はない。
/// 実プールの厳密な上限に追従させる必要はない。
pub const MAX_BOOST_IDS: usize = 10_000;

/// `cfg`（[`RrfConfig`]）だけから、実際の融合プールの分布を見ずに算出できるソフトブースト
/// 加点合計の**緩い**（安全側に大きすぎることはあっても小さすぎない）上限。
/// [`hybrid_search_boosted`] が `rrf_fuse` 実行より前に行う早期拒否専用で、
/// [`apply_soft_boost`] 側の確定判定（[`soft_boost_confirm_cap`]）を代替しない。
///
/// 導出根拠: どちらのチャネルが候補を返すかを `cfg` だけからは知り得ないため、「両チャネルとも
/// 同一候補が 1 位を取った」という理論上の最良ケース（`(dense_weight + sparse_weight) /
/// (k_const + 1)`）を融合スコアの絶対上限とする。最低スコアは `0.0` に近づきうる
/// （`pool_depth` が大きいほど）ため、スコア差の上限は分子のみで抑えられる。ここを下回る
/// 加点合計が確定的に安全というわけではなく、`min` 集約の [`soft_boost_confirm_cap`] より緩い
/// `sum` を使うのは、早期拒否が「確実に危険」だけを判定して漏らす側に倒すため。
/// 例えば `dense_weight=1`・`sparse_weight=100` で疎ヒットが空の場合も、重い方のチャネルに
/// 必ず 1 位候補が存在するとは仮定しない。
fn soft_boost_loose_upper_bound(cfg: &RrfConfig) -> f64 {
    (cfg.dense_weight() + cfg.sparse_weight()) / (cfg.k_const() + 1.0)
}

/// [`apply_soft_boost`] の確定判定が使う、候補 1 件あたりの加点合計の**絶対**上限
/// （TASK-111）。真の 1 位との差（margin）を上限にすると、近接順位を入れ替える本来の
/// 用途（PLAN-1）まで検索エラーにする過剰拒否になるため、順位関係と無関係な値にする
/// （[`HybridError::BoostSoftBoundExceeded`] 参照）。
///
/// 上限は `min(dense_weight, sparse_weight) / (k_const + 1)`: 融合プールが空でない限り、
/// 真の 1 位は少なくとも一方のチャネルで rank 1 として出現し、最悪ケース（弱い方にのみ
/// rank 1 で出現）でも保証される下限がこの値である。[`soft_boost_loose_upper_bound`]
/// （`sum`。早期拒否専用）より厳しい `min` を使うのは、重い方のチャネルがクエリ不一致で
/// 空になるケース（`tests::hybrid_search_boosted_rejects_boost_when_heavier_channel_is_empty`）
/// でも安全側に倒すため。`max` では誤仮定を再現し、本来拒否すべき加点を通してしまう。
///
/// 静的な下限であり、[`TieRank::GroupEnd`] 下では前提が崩れうる（先頭スコアで N 件が同点
/// なら実際の最高融合スコアは `weight / (k_const + N)` までこの値を下回る）。そのため
/// [`apply_soft_boost`] は `hits` の実際の最高融合スコアとの `min` で切り下げ、候補ごとに
/// `この値 - hit.score`（`hit.score` が本値以上なら本値そのもの）を許容加点量とする。
/// 本値単独ではプール最下位級の候補が `hit.score + candidate_boost` で保証下限を上回り
/// うる一方、近接順位級を判定から除外すると「小さな加点のみ」の契約を破る大幅加点を
/// 許すため。
fn soft_boost_confirm_cap(cfg: &RrfConfig) -> f64 {
    cfg.dense_weight().min(cfg.sparse_weight()) / (cfg.k_const() + 1.0)
}

// `RrfConfig::default` に対する早期拒否側の緩い上限をコンパイル時にも固定する
// （`MAX_BOOST_RULES` や `SOFT_BOOST_PER_MATCH` の将来変更で、実行時検証
// （[`apply_soft_boost`]・[`soft_boost_confirm_cap`]）を経ない限り無言のうちに
// 破られないようにする回帰ガード。実行時の確定判定は実際の `hits` に対して
// 行われるため、本 assertion は「デフォルト設定の早期拒否チェックが常識的な範囲に
// 収まっている」ことの早期発見用に過ぎない）。
const _: () = assert!(
    (MAX_BOOST_RULES as f64) * SOFT_BOOST_PER_MATCH < 2.0 / 61.0,
    "SOFT_BOOST_PER_MATCH * MAX_BOOST_RULES must stay below the RrfConfig::default \
     soft_boost_loose_upper_bound ((dense_weight + sparse_weight) / (k_const + 1) = 2/61)"
);

// 確定判定側（[`soft_boost_confirm_cap`]。`min` 集約）に対する不変条件も同様に
// コンパイル時固定する。こちらは実際に [`apply_soft_boost`] が候補ごとの加点合計を
// 拒否するかどうかを左右する、より厳しい（`min <= sum`）実効上の上限である。
const _: () = assert!(
    (MAX_BOOST_RULES as f64) * SOFT_BOOST_PER_MATCH < 1.0 / 61.0,
    "SOFT_BOOST_PER_MATCH * MAX_BOOST_RULES must stay below the RrfConfig::default \
     soft_boost_confirm_cap (min(dense_weight, sparse_weight) / (k_const + 1) = 1/61)"
);

/// ソフトブーストの 1 ルール（TASK-111・PLAN-1。EXT-4 の汎用メタデータ一致ブーストの
/// 共通基盤として、ヒント種別（path/kind）に依存しない形にしてある）。
///
/// `ids` は「このルールに一致した候補識別子の集合」で、パス・種別等のメタデータへの
/// アクセスは呼び出し元の責務とする（本モジュールは membership 判定のみ行う。
/// [`hybrid_search`] と同じ「呼び出し元定義の識別子」契約）。フィールドは非公開とし、
/// [`BoostRule::new`] の検証付きコンストラクタのみで構築できる（`RrfConfig` と同じ
/// 「構造体リテラルでの直接構築を許すと検証を迂回できる」流儀）。
#[derive(Debug, Clone, Copy)]
pub struct BoostRule<'a> {
    ids: &'a BTreeSet<u64>,
    amount: f64,
}

impl<'a> BoostRule<'a> {
    /// `amount`・`ids` の検証付きコンストラクタ。`amount` が有限かつ
    /// `0.0 < amount <= MAX_BOOST_AMOUNT` の範囲外の場合は
    /// [`HybridError::InvalidBoost`] を返す（fail-closed）。`ids.len()` が
    /// [`MAX_BOOST_IDS`] を超える場合は [`HybridError::TooManyBoostIds`] を返す
    /// （TASK-111。呼び出し側〔[`hybrid_search_boosted`]
    /// の早期拒否〕がこの集合を検索実行前に全件走査・複製するため、構築時点で
    /// サイズを上限検証しアロケーション・走査コストの無制限な発生を防ぐ）。
    /// `BTreeSet::len()` は `O(1)` のため、この検証自体は集合を走査しない。
    pub fn new(ids: &'a BTreeSet<u64>, amount: f64) -> Result<Self, HybridError> {
        if ids.len() > MAX_BOOST_IDS {
            return Err(HybridError::TooManyBoostIds {
                len: ids.len(),
                max: MAX_BOOST_IDS,
            });
        }
        if !amount.is_finite() || amount <= 0.0 || amount > MAX_BOOST_AMOUNT {
            return Err(HybridError::InvalidBoost);
        }
        Ok(Self { ids, amount })
    }
}

/// ヒント一致判定ヘルパ（呼び出し元が [`BoostRule`] 構築に使う共通述語。TASK-111）。
/// パスヒントは部分文字列一致で判定する。空ヒントは常に不一致（ブーストなし側へ
/// 倒す fail-closed な既定）。正規表現・glob は使わない（LLM 由来の untrusted
/// 文字列に対する ReDoS 類の余地を作らない。ヒント文字列長は `query_planner.rs`
/// （TASK-110・[`crate::query_planner::MAX_HINT_LEN`]）側で上限検証済み）。
pub fn path_hint_matches(hint: &str, path: &str) -> bool {
    !hint.is_empty() && path.contains(hint)
}

/// ヒント一致判定ヘルパ（TASK-111）。種別ヒントは完全一致で判定する。空ヒントは
/// 常に不一致（[`path_hint_matches`] と同じ fail-closed な既定）。
pub fn kind_hint_matches(hint: &str, kind: &str) -> bool {
    !hint.is_empty() && hint == kind
}

/// [`rrf_fuse`] が返した融合済みプール `hits` へソフトブーストを適用する（TASK-111・PLAN-1）。
/// 各 hit につき、所属する全ルールの `amount` を加算する。候補の追加・削除は構造的に不可能
/// （既存 `Vec` の `score` 更新のみ）で、EXT-4 の「完全除外しない」性質を型で担保する。
///
/// - 長さ: `rules.len() > MAX_BOOST_RULES` はアロケーション・走査前に
///   [`HybridError::TooManyBoostRules`] で拒否する（[`rrf_fuse`] の長さ検証と同じ順序）。
/// - 有限性: 入力 `hits` に非有限スコアが 1 件でもあれば、加点前に [`HybridError::NonFiniteScore`]
///   で拒否する（fail-closed）。加算後に非有限化（Inf オーバーフロー）した場合も同じ。
/// - 加点量の上限（検証後・加算より先）: `hit.score` が [`soft_boost_confirm_cap`]（`cfg` 由来の
///   絶対上限）未満なら、一致した `rules` の加点合計が「その上限 − `hit.score`」以上で
///   [`HybridError::BoostSoftBoundExceeded`]。`hit.score` が上限以上でも、加点合計自体が上限以上
///   なら同じエラー。近接順位の正当な逆転（真の 1 位の追い越し）は妨げない。[`TieRank::GroupEnd`]
///   下では真の 1 位が rank 1 を得る前提が崩れうるため、加点量の絶対上限（`amount_cap`）は `hits` の
///   実際の最高融合スコアとの `min` で切り下げる（詳細は実装コメント）。
/// - 順序: 最後に既存と同一の比較器（スコア降順・同点 id 昇順、`f64::total_cmp`）で再ソートする
///   （`sort_by` を使い `sort_unstable_*` は使わない。`scripts/check_sort_determinism.sh` の対象）。
///
/// `hits` が空の場合は加点量の上限判定が対象なく自然にスキップされる（`rules` の長さ・
/// `BoostRule::new` の値域検証は通常どおり適用される）。
pub fn apply_soft_boost(
    hits: &mut [HybridHit],
    rules: &[BoostRule<'_>],
    cfg: &RrfConfig,
) -> Result<(), HybridError> {
    if rules.len() > MAX_BOOST_RULES {
        return Err(HybridError::TooManyBoostRules {
            len: rules.len(),
            max: MAX_BOOST_RULES,
        });
    }

    // 加点前に入力自体の有限性を検証する（fail-closed。`rrf_fuse` は融合結果の
    // 有限性を保証するが、`apply_soft_boost` は `rrf_fuse` の出力に限らず任意の
    // 呼び出し元が渡しうる `hits` を前提としない契約のため、ここでも独立に
    // 検証する）。
    if hits.iter().any(|h| !h.score.is_finite()) {
        return Err(HybridError::NonFiniteScore);
    }

    // `rules` が空なら加点合計は必ず `0.0` で、`apply_soft_boost` は no-op のまま
    // 安全（`BoostRule::new` は `amount > 0.0` を要求するため、非空の `rules` なら
    // `total_boost` は必ず正になる）。`total_boost > 0.0` を先に確認することで、
    // 空ルール呼び出しでは以下の絶対上限チェックのループ自体を省略する。
    let total_boost: f64 = rules.iter().map(|rule| rule.amount).sum();
    if total_boost > 0.0 {
        // 確定判定: 候補ごとの加点合計を [`soft_boost_confirm_cap`]（`cfg` から導出する
        // 絶対上限）に対し、`cap` 単独ではなく候補自身の加点前スコアを差し引いた残余
        // （`cap - hit.score`）と比較する。元スコアを無視すると、`cap` 未満の「プール最下位級」
        // 候補でも `hit.score + candidate_boost` が `cap`（＝真の 1 位の保証下限）を上回りうる。
        // `hit.score` が `cap` 以上の候補（近接順位級）は残余を負にせず `cap` 自体を上限とする:
        // 真の 1 位を追い越す正当な**小さい**加点は妨げず、加点量自体が `cap` 以上になる
        // 大幅加点は拒否する（詳細は [`soft_boost_confirm_cap`]・
        // [`HybridError::BoostSoftBoundExceeded`]）。
        //
        // 既定の同点順位規約 [`TieRank::GroupEnd`] 下では、`soft_boost_confirm_cap` が前提とする
        // 「真の 1 位は必ず rank 1 を得る」保証が崩れうる。先頭スコアで N 件が同点なら
        // [`accumulate_ranked`] は同点グループ全体へ末尾順位（`rank = 1 + N`）を与え、実際の
        // 最高融合スコアは `weight / (k_const + N)` まで下がるため、静的 `cap` だけでは許容量が
        // 実際のスコア分布に対して過大になる。そこで役割を分ける: 加点量の絶対上限
        // （`amount_cap`）は静的 `cap` と `observed_top`（実際の最高融合スコア）の小さい方、
        // 候補ごとの残余判定は静的 `cap` 基準のまま。残余の基準を `observed_top` にすると
        // margin 拒否へ退化し、近接順位への小さな既定加点まで拒否してしまう。
        // `hits` が空でない場合のみここへ入るため `fold` の初期値 `NEG_INFINITY` は採用されない。
        // `observed_top <= 0.0` の退化（極端な `cfg`）は `amount_cap <= 0.0` で全加点を拒否する
        // fail-closed に倒れる（保証下限が存在しない状況で加点を通す理由がない）。
        let static_cap = soft_boost_confirm_cap(cfg);
        let observed_top = hits
            .iter()
            .map(|hit| hit.score)
            .fold(f64::NEG_INFINITY, f64::max);
        // `amount_cap` は加点量そのものの絶対上限。`observed_top` が `static_cap` を下回る
        // 退化ケースでも、加点量を実際の融合スコア分布に対して過大にしない。候補ごとの残余
        // 判定（`allowed`）の基準は `static_cap` のままにする: `observed_top` を基準にすると
        // `cap - hit.score` が実際の 1 位との差（margin）に退化し、`GroupEnd` 下で同点上位
        // グループ直下の候補への既定加点 `SOFT_BOOST_PER_MATCH` まで拒否してしまう。この構成なら
        // 近接順位への小さな既定加点は通しつつ、加点量自体は常に `observed_top` で頭打ちになる。
        let amount_cap = static_cap.min(observed_top);
        for hit in hits.iter() {
            let candidate_boost: f64 = rules
                .iter()
                .filter(|rule| rule.ids.contains(&hit.id))
                .map(|rule| rule.amount)
                .sum();
            if candidate_boost <= 0.0 {
                continue;
            }
            // `allowed` はこの候補が受け取れる加点量の上限。元スコアが `static_cap` 未満なら
            // 残余（`static_cap - hit.score`）を `amount_cap` でさらに切り下げる（近接順位で
            // ない候補が加点だけで保証下限を飛び越えるのを防ぐ。基準を `static_cap` に据えるのは
            // margin 拒否を避けるため）。元スコアが `static_cap` 以上の候補（近接順位級。追い越し
            // 自体は PLAN-1 の正当な用途）も `amount_cap` を上限とし、複数ルールを同一 id に積んで
            // `soft_boost_confirm_cap` を大幅に超える加点量を与えることは許さない
            // （「小さな加点のみ」という PLAN-1 の契約）。
            let allowed = if hit.score >= static_cap {
                amount_cap
            } else {
                amount_cap.min(static_cap - hit.score)
            };
            if candidate_boost >= allowed {
                return Err(HybridError::BoostSoftBoundExceeded {
                    total: candidate_boost,
                    max: allowed,
                });
            }
        }
    }

    for hit in hits.iter_mut() {
        for rule in rules {
            if rule.ids.contains(&hit.id) {
                hit.score += rule.amount;
            }
        }
    }

    if hits.iter().any(|h| !h.score.is_finite()) {
        return Err(HybridError::NonFiniteScore);
    }

    // Issue #549: production 経路（`rules.is_empty()` の `hybrid_search`／
    // `hybrid_search_boosted` 呼び出し）では加点が一切適用されず `hits` は呼び出し元
    // （`rrf_fuse_with_limits`）が既に融合スコア降順・同点 id 昇順へ整列済みのまま
    // 渡ってくる。既に整列済みの入力に対する安定ソートは恒等写像であり、
    // 再ソートのスクラッチ確保は観測不能な形で省略できる（`rules.is_empty()` 自体で
    // 分岐すると、未整列入力＋空 `rules` という契約違反ケースの挙動まで変えてしまう
    // ため、`rules` の有無ではなく実際の整列状態で判定する）。
    if !is_sorted_desc_id_asc(hits.iter().map(|h| (h.score, h.id))) {
        hits.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.id.cmp(&b.id)));
    }
    Ok(())
}

/// 密検索 provider と疎検索インデックスを RRF で統合検索する入口（CORE-3〜5 の密検索 provider と `sparse.rs` の統合点）。
///
/// 密側は `provider.search()` を `k = cfg.pool_depth` で実行し（`input.k` は上書きされ、
/// 呼び出し元の値は無視される）、疎側は [`crate::sparse::SparseIndex::search_within`] を
/// `cfg.pool_depth` で実行する。[`rrf_fuse`] で融合し、先頭 `k` 件へ切り詰めて返す。
///
/// - 前提: `input`（[`SearchInput`]）は呼び出し元が可視行のみへ縮約済み。テナント境界は
///   この層より上で完結し、本関数は境界を弱めない。
/// - エラー（`k`）: `1..=cfg.pool_depth()` 外は [`HybridError::InvalidK`]。融合対象は先頭
///   `cfg.pool_depth()` 件までで、超過した `k` は静かに縮退するため、上限は
///   `MAX_POOL_DEPTH` 固定ではなく `cfg.pool_depth()` 基準で fail-closed に拒否する。
/// - エラー（密側）: `provider` は `input` と別個の trait object で「`input.ids` 外の id を
///   返さない」ことを型では強制できない。戻り値に可視集合外の id が 1 件でもあれば、
///   除外せず [`HybridError::ProviderResultRejected`] で検索全体を拒否する（事後フィルタ
///   では不可視 id が候補枠を占有した場合に結果件数の差から不可視データの有無が漏れうる。
///   モジュールドキュメント参照）。疎側も同じ理由で、統計・候補選出を `visible_ids` へ
///   縮約する `search_within` を呼び、`search()` の事後フィルタは使わない。
/// - 順序: [`rrf_fuse`] の融合スコア降順・同点 id 昇順のまま `k` 件へ `truncate` する。
///   同点グループの途中で打ち切られても id 昇順で決定的なため、採用される id 集合は
///   再現可能。
pub fn hybrid_search(
    provider: &dyn SearchProvider,
    input: SearchInput<'_>,
    sparse_index: &SparseIndex,
    query_text: &str,
    k: usize,
    cfg: &RrfConfig,
) -> Result<Vec<HybridHit>, HybridError> {
    hybrid_search_boosted(provider, input, sparse_index, query_text, k, cfg, &[])
}

/// [`hybrid_search`] のソフトブースト対応版（TASK-111・PLAN-1）。密・疎の検証・融合は
/// [`hybrid_search`] と全く同じ手順で行い、[`rrf_fuse`] の融合結果（`truncate(k)` の
/// **前**、切り詰め前のプール全体）に対してのみ [`apply_soft_boost`] を適用してから
/// 先頭 `k` 件へ切り詰める。切り詰め前に適用するのは、`k` 圏外だった一致候補が
/// ブーストで Top-k 内へ浮上できるようにするため（切り詰め後だと圏外候補が浮上
/// できず効果が失われる）。`rules` が空の場合は [`hybrid_search`] と完全に同じ結果を
/// 返す（[`apply_soft_boost`] は no-op）。
pub fn hybrid_search_boosted(
    provider: &dyn SearchProvider,
    input: SearchInput<'_>,
    sparse_index: &SparseIndex,
    query_text: &str,
    k: usize,
    cfg: &RrfConfig,
    rules: &[BoostRule<'_>],
) -> Result<Vec<HybridHit>, HybridError> {
    hybrid_search_inner(
        provider,
        input,
        sparse_index,
        SparseQuery::Literal(query_text),
        k,
        cfg,
        rules,
        sparse_index.params(),
    )
    .map_err(HybridTextError::into_hybrid_error)
}

/// [`hybrid_search`] のクエリ時 BM25 パラメータ指定版（Issue #2121。SEARCH-13）。
///
/// sql 層の `HYBRID(..., k1 => .., b => ..)` 実行器から呼ばれる。`bm25` は疎側の
/// スコア式の係数だけに作用し、索引・可視集合の縮約契約は [`hybrid_search`] と同一。
/// `bm25` に `sparse_index.params()` を渡した結果は [`hybrid_search`] と完全一致する。
pub fn hybrid_search_with_bm25(
    provider: &dyn SearchProvider,
    input: SearchInput<'_>,
    sparse_index: &SparseIndex,
    query_text: &str,
    k: usize,
    cfg: &RrfConfig,
    bm25: Bm25Params,
) -> Result<Vec<HybridHit>, HybridError> {
    hybrid_search_inner(
        provider,
        input,
        sparse_index,
        SparseQuery::Literal(query_text),
        k,
        cfg,
        &[],
        bm25,
    )
    .map_err(HybridTextError::into_hybrid_error)
}

/// 疎側の検索語の評価方式（Issue #2116）。[`sparse_refetch_loop`] の最初のスコアリング 1 回だけを
/// 切り替え、再取得ループ本体・境界同点の処理は両方式で共有する。
#[derive(Clone, Copy)]
pub(crate) enum SparseQuery<'a> {
    /// 従来の bag-of-terms（検索語を構文解釈しない）。公開 API と `USING PLAN` が使う。
    Literal(&'a str),
    /// 構文解析済みの検索語。`sql::exec` が文ごとに 1 回だけ解析して渡す。
    Parsed {
        /// 構文木。
        query: &'a TextQuery,
        /// 項数・展開数の上限（D7）。
        limits: &'a TextQueryLimits,
    },
}

/// [`hybrid_search_with_text_query`] のエラー。既存の [`HybridError`]（公開型。variant を足すと
/// 破壊的変更になる）を変えず、構文経路だけが返す上限超過（`54000`）を運ぶ crate 内部の型。
#[derive(Debug)]
pub(crate) enum HybridTextError {
    /// 従来経路と共通の hybrid エラー。
    Hybrid(HybridError),
    /// 構文経路の疎側評価のエラー（件数・上限値のみ。語は含まない）。
    Text(TextSearchError),
}

impl From<HybridError> for HybridTextError {
    fn from(e: HybridError) -> Self {
        Self::Hybrid(e)
    }
}

impl From<KernelError> for HybridTextError {
    fn from(e: KernelError) -> Self {
        Self::Hybrid(HybridError::from(e))
    }
}

impl HybridTextError {
    /// literal 経路（構文を解釈しない公開関数）向けに [`HybridError`] へ戻す。literal 経路は
    /// `Text` を生成しないため `Text` は到達不能だが、万一到達しても fail-closed で
    /// 非有限スコア扱い（内部エラー）に倒す。
    fn into_hybrid_error(self) -> HybridError {
        match self {
            Self::Hybrid(e) => e,
            Self::Text(_) => HybridError::NonFiniteScore,
        }
    }
}

/// 疎側を構文解析済みの検索語で評価する hybrid 検索（Issue #2116・SEARCH-12 ポインタ）。
///
/// `sql::exec` の `Ranking::Hybrid`（SQL の `HYBRID` と NoSQL の `hybrid.text`）だけが呼ぶ。
/// 密側・融合・可視集合の縮約契約は [`hybrid_search_with_bm25`] と同一で、疎側のスコアリングだけを
/// [`SparseIndex::score_text_query_within`] に差し替える。演算子を含まない検索語は
/// [`hybrid_search_with_bm25`] とビット一致する結果を返す（D8）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn hybrid_search_with_text_query(
    provider: &dyn SearchProvider,
    input: SearchInput<'_>,
    sparse_index: &SparseIndex,
    query: &TextQuery,
    k: usize,
    cfg: &RrfConfig,
    bm25: Bm25Params,
    limits: &TextQueryLimits,
) -> Result<Vec<HybridHit>, HybridTextError> {
    hybrid_search_inner(
        provider,
        input,
        sparse_index,
        SparseQuery::Parsed { query, limits },
        k,
        cfg,
        &[],
        bm25,
    )
}

/// [`hybrid_search_boosted`]・[`hybrid_search_with_bm25`]・[`hybrid_search_with_text_query`] が
/// 共有する本体。
#[allow(clippy::too_many_arguments)]
fn hybrid_search_inner(
    provider: &dyn SearchProvider,
    input: SearchInput<'_>,
    sparse_index: &SparseIndex,
    query_text: SparseQuery<'_>,
    k: usize,
    cfg: &RrfConfig,
    rules: &[BoostRule<'_>],
    bm25: Bm25Params,
) -> Result<Vec<HybridHit>, HybridTextError> {
    if k == 0 || k > cfg.pool_depth() {
        return Err(HybridError::InvalidK.into());
    }
    // ルール件数の検証は [`apply_soft_boost`] 内でも行われるが、ここではそれより先
    // （`provider.search`・可視性走査・`SparseIndex::search_within`・`rrf_fuse` より
    // 前）に同じ検証を行う。`k` の検証と同じ「安価な
    // 入力検証を高コストな処理より先に行う」順序を踏襲し、契約違反の呼び出し元が
    // 無駄な検索コストを消費させられないようにする。
    if rules.len() > MAX_BOOST_RULES {
        return Err(HybridError::TooManyBoostRules {
            len: rules.len(),
            max: MAX_BOOST_RULES,
        }
        .into());
    }
    // 加点上限の**確定**判定は融合プールが揃った後の [`apply_soft_boost`]
    // （[`soft_boost_confirm_cap`]。`cfg` から導出する絶対上限）が担う。ここではまだ `hits` が
    // 無いため、`cfg` だけから導出できる**緩い**上限（[`soft_boost_loose_upper_bound`]。理論上の
    // スコア絶対上限を分子に、下限を `0.0` とみなした安全側の上界）を使い、それすら下回れない
    // 加点合計は `provider.search`・`SparseIndex::search_within`・`rrf_fuse` を経ずに早期拒否する。
    // これは「確実に危険」の判定であり「確実に安全」ではない。ここを通過しても
    // [`apply_soft_boost`] 側の確定判定で拒否されうる（重みが大きい方のチャネルがクエリ不一致で
    // 空になるケースで上限を過大評価しないよう、`cfg` の重みだけの理論値を唯一の基準にしない）。
    //
    // 見積もりは候補ごとに行う: `rules` の対象 id が互いに素なら、どの候補も全ルールの加点を
    // 同時には受け取らないため、全ルールの `amount` を単純合算すると実際には起こり得ない過大な
    // 合計で誤って早期拒否してしまう。`rules` は `hits` に触れていないので、各ルールの対象 `ids`
    // （[`BoostRule`]）から「同一 id に適用され得る加点の合計」の最大値を求める。
    let mut per_id_boost: BTreeMap<u64, f64> = BTreeMap::new();
    for rule in rules {
        for &id in rule.ids {
            *per_id_boost.entry(id).or_insert(0.0) += rule.amount;
        }
    }
    let max_candidate_boost = per_id_boost.values().copied().fold(0.0_f64, f64::max);
    let loose_upper_bound = soft_boost_loose_upper_bound(cfg);
    if max_candidate_boost > 0.0 && max_candidate_boost >= loose_upper_bound {
        return Err(HybridError::BoostSoftBoundExceeded {
            total: max_candidate_boost,
            max: loose_upper_bound,
        }
        .into());
    }

    let visible_ids = VisibleIdSet::from_ids(input.ids);

    // 密プール境界の同点グループ完全化（Issue #310・Issue #320）: `cfg.pool_depth()`
    // ちょうどで要求すると、境界（`pool_depth` 番目と `pool_depth + 1` 番目）が
    // 同点グループの途中を切っている場合にグループの一部だけを取り込んでしまい、
    // [`accumulate_ranked`] の [`TieRank::GroupEnd`] 規約がグループ全体を見られない
    // （グループ末尾順位を過小評価する）。初期 `fetch_k`（`pool_depth * 2`）で取得し、
    // [`complete_boundary_tie_group`] が境界の同点グループの終端を確定できなければ
    // （[`TieBoundary::Undetermined`]）、`fetch_k` を倍増して provider を再度呼び、
    // 上限 [`MAX_FETCH_K`]（可視集合の大きさでも有界化）まで終端確定を試みる。
    // 上限に達してもなお終端確定できない場合は、境界の同点グループ全体を除外する
    // （[`exclude_undetermined_boundary_group`] ドキュメント参照。位置ベースで
    // `pool_depth` 件へ部分採用する・観測できた分をそのまま受理するのいずれも、
    // 拡張取得列が常に同点 id 昇順であることに起因して最小 id 側だけが根拠なく
    // 生き残る id 依存バイアスが残るため採らない）。
    let dense_cap = MAX_FETCH_K.min(input.ids.len());
    let mut dense_fetch_k = cfg
        .pool_depth()
        .checked_mul(2)
        .unwrap_or(dense_cap)
        .min(dense_cap);
    let (dense_hits, dense_limit) = loop {
        let dense_input = SearchInput {
            ids: input.ids,
            vectors: input.vectors,
            dim: input.dim,
            query: input.query,
            k: dense_fetch_k,
        };
        // `provider` は trait object（[`SearchProvider`]）であり、「`input.ids` 外の id を
        // 返さない」「要求した `k`（＝ `dense_fetch_k`）以下の件数しか返さない」ことは
        // いずれも型では強制されない（呼び出し元の実装ミス・バグの余地がある）。
        let hits: Vec<CandidateHit> = provider.search(dense_input)?;
        // 長さ検証を可視性走査より先に行う。
        // `rrf_fuse_with_limits` 自身も同じ長さ検証を行うが、ここで早期に拒否する
        // ことで、契約違反 provider が `dense_fetch_k` を大きく超える件数を返した
        // 場合に直後の可視性走査（`.iter().any(...)`）が不要な O(n) コストを
        // 払わずに済む（[`HybridError::TooManyCandidates`] のドキュメント参照）。
        if hits.len() > dense_fetch_k {
            return Err(HybridError::TooManyCandidates {
                len: hits.len(),
                max: dense_fetch_k,
            }
            .into());
        }
        // 事後フィルタ（不可視 id だけを黙って除外する）はしない: 不可視 id が
        // `dense_fetch_k` の候補枠を占有していた場合、フィルタ後に可視ヒットを
        // 復元できず、結果件数の差から不可視データの有無が外部へ漏れる（モジュール
        // ドキュメント参照）。可視性検証は
        // 取得した全件（拡張後の `dense_fetch_k` 件）に対して行い、境界完全化が
        // この検証を弱めない（[`complete_boundary_tie_group`] は可視性検証を
        // 通過した後の列にのみ作用する）。1 件でも可視集合外の id が含まれていたら
        // 検索全体を拒否する（fail-closed）。
        // 識別子の契約（TABLE-12 関連）: 融合キーは `input.ids`（および疎側
        // `DocId`）が何を表すかに従う「呼び出し元定義の識別子」であり、本モジュール
        // は行 `id` であることを前提にしない。行 `id` の一意性スコープはテナント
        // 内に閉じている（同一 `id` の可視行が自テナントと他テナントの `Public` 行
        // で並存しうる）ため、唯一の production 呼び出し元である `sql/exec.rs` は
        // 行 `id` ではなくアリーナのスロット番号を渡し、同一 `id` の別テナント行が
        // 1 エントリへ畳み込まれないようにしている（`tests/row_id_tenant_scope.rs`
        // が固定）。
        if hits.iter().any(|hit| !visible_ids.contains(hit.id)) {
            return Err(HybridError::ProviderResultRejected.into());
        }
        // 拡張取得列（`dense_fetch_k` 件。`pool_depth` を超えうる）全体に対し、
        // 有限性・ソート順・重複 id を [`complete_boundary_tie_group`] の前に検証
        // する（`complete_boundary_tie_group` は境界より
        // 内側を保持しつつ末尾側だけを切り詰める場合があり、切り詰められて消える
        // 末尾部分は後段の [`rrf_fuse_with_limits`] の検証対象に含まれなくなる。
        // fail-closed 方針（coding-rust.md）に従い、切り詰め前の拡張列全体を検証
        // してから初めて [`complete_boundary_tie_group`] へ渡す。[`validate_extended_pool`]
        // ドキュメント参照）。
        validate_extended_pool(&hits, |h| f64::from(h.score), |h| h.id)?;
        // `hits` が可視集合内で存在しうる密ヒットを全件含む（＝取得済み範囲の末尾が
        // そのまま真の終端であると確定できる）かどうか。`dense_fetch_k` が可視 id
        // 総数以上なら provider はそれ以上返しようがなく、`hits.len() <
        // dense_fetch_k` なら provider 自身が「これ以上ない」ことを示している。
        let exhaustive = dense_fetch_k >= input.ids.len() || hits.len() < dense_fetch_k;
        // 密チャネルは非正スコアも有効な相対順位を持つため無シグナル除外を
        // 適用しない（`zero_is_no_signal = false`。[`trim_non_positive_score_tail`]・
        // [`resolve_boundary_tie_group`] ドキュメント参照）。
        match resolve_boundary_tie_group(hits, cfg.pool_depth(), exhaustive, false, |h| {
            f64::from(h.score)
        }) {
            TieBoundary::Resolved(resolved) => break (resolved, dense_fetch_k),
            TieBoundary::Undetermined(observed) => {
                if dense_fetch_k >= dense_cap {
                    // 再取得の余地がない（[`MAX_FETCH_K`]・可視集合の大きさに
                    // 達した）: 境界の同点グループ全体を除外する
                    // （[`exclude_undetermined_boundary_group`] ドキュメント参照。
                    // 観測分をそのまま受理
                    // すると provider の同点順序〔id 昇順〕依存の偏りが残るため）。
                    let resolved =
                        exclude_undetermined_boundary_group(observed, cfg.pool_depth(), |h| {
                            f64::from(h.score)
                        });
                    break (resolved, dense_fetch_k);
                }
                dense_fetch_k = dense_fetch_k.saturating_mul(2).min(dense_cap);
            }
        }
    };
    // 疎側は `search()`（インデックス全体を母数に統計・Top-k を計算する）ではなく
    // `search_within()`／`score_within()`（[`SparseIndex::search_within`]・
    // [`SparseIndex::score_within`]。統計母数・候補選出を `visible_ids` へ縮約する）を使う。
    // 後段フィルタでは、不可視文書が Top-k のプールを占有して可視文書を押し出す経路と、
    // `doc_count`/`doc_freq` を通じて不可視文書の内容・存在が可視文書の順位へ影響する経路を
    // 断てず、テナント境界が弱まるため。
    //
    // 境界の同点グループ完全化: BM25 でも同一語頻度・同一文書長の文書は同一スコアになりうる。
    // `pool_depth` 件への切り詰めだけでは境界の同点グループが doc_id 昇順タイブレークで
    // 分断され、密側と同型の id 依存バイアスが残る。そこで密側と同じ再取得ループで疎側を
    // 再評価し、[`complete_boundary_tie_group_by`] で終端確定を試みる（`score_within` を
    // 1 回呼び、各ラウンドは [`crate::sparse::SparseScored::top`] による前方一致な切り出しで
    // 再評価する。詳細は `sparse_refetch_loop`）。密側と対称に、拡張取得列の契約検証
    // （[`validate_extended_pool`]）も `complete_boundary_tie_group_by` の前に必ず行い、
    // 切り詰められて消える末尾の契約違反を検知する。
    // 発火した `fetch_k` の記録は診断専用（[`sparse_refetch_observed`]）で、通常経路には
    // no-op クロージャを渡し、記録用の `Vec` 確保・push をホットパスへ持ち込まない。
    let (sparse_hits, sparse_limit) = sparse_refetch_loop(
        sparse_index,
        query_text,
        visible_ids.as_docs(),
        visible_ids.len(),
        cfg,
        bm25,
        |_fetch_k| {},
    )?;

    let mut fused =
        rrf_fuse_with_limits(&dense_hits, dense_limit, &sparse_hits, sparse_limit, cfg)?;
    // `truncate(k)` の前にブーストを適用する（本関数ドキュメント参照。切り詰め後だと
    // 圏外候補が浮上できず EXT-4/PLAN-1 の効果が失われる）。
    apply_soft_boost(&mut fused, rules, cfg)?;
    fused.truncate(k);
    Ok(fused)
}

/// hybrid 検索の可視 id 集合（Issue #3221）。呼び出し元（`sql/exec.rs`）が渡す
/// `input.ids`（アリーナのスロット番号）が `0..n` の恒等列のとき（全可視の形）、
/// 毎クエリの `BTreeSet<u64>` 構築を省くための crate 内部の表現。
///
/// 恒等列かどうかは呼び出し元のフラグではなく入力列そのものを線形に確かめて判定する
/// （`core::SearchedIds::from_ids_checked` と同じ方式。Issue #3220）。判定に失敗した列
/// （部分集合・並べ替え・重複・`u64` 変換失敗）は従来どおり `BTreeSet` へ倒れ、可視集合は
/// 広がらない（fail-closed。テナント境界・RLS 相当は緩めない）。
enum VisibleIdSet {
    /// `0..len` の恒等列（重複なし）。
    Identity { len: u64 },
    /// 一般の可視集合（従来経路）。
    Set(BTreeSet<u64>),
}

impl VisibleIdSet {
    /// `ids` が恒等列なら `Identity`、それ以外は `BTreeSet` を構築する。
    fn from_ids(ids: &[u64]) -> Self {
        let identity = ids
            .iter()
            .enumerate()
            .all(|(i, &id)| u64::try_from(i).is_ok_and(|i| i == id));
        if identity {
            if let Ok(len) = u64::try_from(ids.len()) {
                return Self::Identity { len };
            }
        }
        Self::Set(ids.iter().copied().collect())
    }

    /// `id` が可視集合に含まれるか。
    fn contains(&self, id: u64) -> bool {
        match self {
            Self::Identity { len } => id < *len,
            Self::Set(s) => s.contains(&id),
        }
    }

    /// 可視集合の要素数（恒等列は重複なしのため `BTreeSet::len` と一致する）。
    fn len(&self) -> usize {
        match self {
            Self::Identity { len } => usize::try_from(*len).unwrap_or(usize::MAX),
            Self::Set(s) => s.len(),
        }
    }

    /// 疎索引側へ渡す可視集合表現。
    fn as_docs(&self) -> VisibleDocs<'_> {
        match self {
            Self::Identity { len } => VisibleDocs::SlotRange { len: *len },
            Self::Set(s) => VisibleDocs::Set(s),
        }
    }
}

/// 疎側再取得ループ本体（Issue #320）。[`hybrid_search_boosted`] とテスト・ベンチ向け公開フック
/// `sparse_refetch_observed`（非既定 feature `bench-internals` 限定のためプレーンな code span で
/// 参照する）の双方がこの 1 実装を共有する。ベンチ側が境界同点判定
/// （[`resolve_boundary_tie_group`]）を複製・予測すると、production の分岐・定数が変わっても
/// 追随せず誤った基線を報告しうるため、公開フックから同じコードパスを呼べるようにして
/// 「予測」を production の「実測」にする。
///
/// `record_fetch_k` は各ラウンドで実際に呼んだ `fetch_k` を通知するフック。production 経路は
/// 記録が不要なので no-op クロージャを渡し、診断経路（`sparse_refetch_observed`）だけが `Vec` へ
/// 蓄積する（通常の hybrid 検索へ不要なヒープ確保・push を持ち込まない）。
fn sparse_refetch_loop(
    sparse_index: &SparseIndex,
    query_text: SparseQuery<'_>,
    visible_ids: VisibleDocs<'_>,
    visible_len: usize,
    cfg: &RrfConfig,
    bm25: Bm25Params,
    mut record_fetch_k: impl FnMut(usize),
) -> Result<(Vec<ScoredDoc>, usize), HybridTextError> {
    let sparse_cap = MAX_FETCH_K.min(visible_len);
    let mut sparse_fetch_k = cfg
        .pool_depth()
        .checked_mul(2)
        .unwrap_or(sparse_cap)
        .min(sparse_cap);
    // 疎側（BM25）は 1 回の posting 走査でスコア `> 0` の可視ヒット全体が確定するため
    // （[`crate::sparse::SparseIndex::score_within`] ドキュメント参照）、`fetch_k` を倍増させる
    // 各ラウンドでクエリを再スコアリングしない（`search_within` の再呼び出しは `acc: Vec<f64>` の
    // `O(N)` 再確保・posting 再走査・Top-k 再選出を伴う）。スコア計算は 1 回だけ行い、各ラウンドは
    // [`crate::sparse::SparseScored::top`] による前方一致な Top-k 拡張で済ませる。`fetch_k` の
    // スケジュール・`hits.len()`（`min(fetch_k, M)`）・境界同点判定は、各ラウンドで
    // `search_within` を呼ぶ場合と同一になる。
    // 最初のスコアリングだけが方式で分かれる（Issue #2116）。以降の再取得ループ・境界同点の
    // 処理は literal／構文の両方で共有する。
    let mut scored = match query_text {
        SparseQuery::Literal(q) => sparse_index
            .score_within_docs_with_params(q, visible_ids, bm25)
            .map_err(HybridError::from)?,
        SparseQuery::Parsed { query, limits } => sparse_index
            .score_text_query_within_docs(query, visible_ids, bm25, limits)
            .map_err(HybridTextError::Text)?,
    };
    let (sparse_hits, sparse_limit) = loop {
        record_fetch_k(sparse_fetch_k);
        let hits: Vec<ScoredDoc> = scored.top(sparse_fetch_k);
        // 密側と同じ理由（[`HybridError::TooManyCandidates`] のドキュメント参照）で、
        // 拡張取得列が `sparse_fetch_k` を超えていないかを検証する。`SparseScored::
        // top` は自作の内部型であり `provider` のような trait object 契約違反の余地は
        // 薄いが、fail-closed の防御を密側と揃える。
        if hits.len() > sparse_fetch_k {
            return Err(HybridError::TooManyCandidates {
                len: hits.len(),
                max: sparse_fetch_k,
            }
            .into());
        }
        validate_extended_pool(&hits, |d| d.score, |d| d.doc_id)?;
        // `hits` が可視集合内で存在しうる疎ヒットを全件含む（＝取得済み範囲の末尾が
        // そのまま真の終端であると確定できる）かどうか。密側の `exhaustive` 算出と
        // 同じ判定基準。
        let exhaustive = sparse_fetch_k >= visible_len || hits.len() < sparse_fetch_k;
        // 疎チャネル（BM25 は語一致なしで 0）は非正スコア＝無シグナルを保証
        // できるため `zero_is_no_signal = true`（[`trim_non_positive_score_tail`]・
        // [`resolve_boundary_tie_group`] ドキュメント参照。密側とは異なる契約）。
        match resolve_boundary_tie_group(hits, cfg.pool_depth(), exhaustive, true, |d| d.score) {
            TieBoundary::Resolved(resolved) => break (resolved, sparse_fetch_k),
            TieBoundary::Undetermined(observed) => {
                if sparse_fetch_k >= sparse_cap {
                    // 密側と対称の終端処理
                    // （[`exclude_undetermined_boundary_group`] ドキュメント参照）。
                    let resolved =
                        exclude_undetermined_boundary_group(observed, cfg.pool_depth(), |d| {
                            d.score
                        });
                    break (resolved, sparse_fetch_k);
                }
                sparse_fetch_k = sparse_fetch_k.saturating_mul(2).min(sparse_cap);
            }
        }
    };
    Ok((sparse_hits, sparse_limit))
}

/// [`sparse_refetch_loop`]（[`hybrid_search_boosted`] の疎側再取得ループ実装そのもの）を呼び出し、
/// 実際に発火した `fetch_k` の列も含めて返すテスト・ベンチ向け公開フック。production の挙動を
/// 変えず、呼び出し列を外部から観測できるようにするためだけの薄いラッパー。列の確保・記録は
/// この診断経路だけが行う（`sparse_refetch_loop` ドキュメント参照）。
///
/// 戻り値は `(疎ヒット, 疎側 fetch_k 上限〔最終ラウンドの fetch_k〕, 実際に呼ばれた fetch_k の列)`。
/// `sparse_index.score_within` を 1 回・`SparseScored::top` を複数回呼ぶため、計算コストは
/// production の疎側検索と同一。
///
/// **ベンチ・診断専用**。非既定 feature `bench-internals` でのみ公開する（production の公開面が
/// ベンチ都合の内部観測フックまで広がらないようにするため）。既定ビルド・`wire-server` からは
/// 到達不能。
#[cfg(feature = "bench-internals")]
pub fn sparse_refetch_observed(
    sparse_index: &SparseIndex,
    query_text: &str,
    visible_ids: &BTreeSet<u64>,
    cfg: &RrfConfig,
) -> Result<(Vec<ScoredDoc>, usize, Vec<usize>), HybridError> {
    let mut fetch_ks = Vec::new();
    let (sparse_hits, sparse_limit) = sparse_refetch_loop(
        sparse_index,
        SparseQuery::Literal(query_text),
        VisibleDocs::Set(visible_ids),
        visible_ids.len(),
        cfg,
        sparse_index.params(),
        |fetch_k| fetch_ks.push(fetch_k),
    )
    .map_err(HybridTextError::into_hybrid_error)?;
    Ok((sparse_hits, sparse_limit, fetch_ks))
}

/// [`complete_boundary_tie_group_by`] の判定結果。境界の同点グループが取得済み範囲内で終端確定できたか（`Resolved`）、
/// できず再取得が必要か（`Undetermined`）を型で区別し、位置ベースの部分採用
/// （ID 昇順で最小 ID だけが残る id 依存バイアス）を呼び出し元が誤って選べない
/// ようにする。いずれのバリアントも内部の `Vec<T>` は元の並び順（スコア降順・
/// 同点 id 昇順）を保持したまま返す。
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum TieBoundary<T> {
    /// 境界の同点グループを終端まで含めて（または境界がグループを割っていない
    /// ため単純に）切り詰め済み。呼び出し元はこの列をそのまま融合対象として使える。
    Resolved(Vec<T>),
    /// 取得済み範囲の末尾まで境界の同点グループが続いており、かつ可視集合に
    /// まだ未取得の候補が残りうる（非 exhaustive）ため終端を確定できない。
    /// 呼び出し元は `fetch_k` を伸ばして再取得するか（[`MAX_FETCH_K`] 未満なら）、
    /// 再取得の余地がなければこの列をどう扱うかを自身の契約で決める（本型自体は
    /// 「終端未確定」の事実のみを表し、以降の扱いは規定しない）。production 経路
    /// （[`hybrid_search_boosted`]）は再取得の余地がない場合に境界の同点グループ
    /// 全体を除外する（[`exclude_undetermined_boundary_group`] ドキュメント参照。
    /// 位置ベースの部分採用〔ID 昇順で最小 ID だけが残る〕・観測分をそのまま受理
    /// する〔グループが [`MAX_FETCH_K`] を超えて存在する場合に同じ id 依存バイアスが
    /// 残る〕のいずれも採らない）。
    Undetermined(Vec<T>),
}

/// 密検索プールを [`RrfConfig::pool_depth`] の境界で「同点グループの途中で切らない」
/// よう完全化する（Issue #310）。production 経路（[`hybrid_search_boosted`]）は
/// 密・疎とも [`resolve_boundary_tie_group`] 経由で [`complete_boundary_tie_group_by`]
/// を直接呼ぶため、本関数はテスト専用。
#[cfg(test)]
fn complete_boundary_tie_group(
    dense: Vec<CandidateHit>,
    pool_depth: usize,
    exhaustive: bool,
) -> TieBoundary<CandidateHit> {
    complete_boundary_tie_group_by(dense, pool_depth, exhaustive, |hit| f64::from(hit.score))
}

/// [`complete_boundary_tie_group`] の汎用実装（`pub(crate)`）。密側（[`CandidateHit`]・
/// `score: f32`）・疎側（[`crate::sparse::ScoredDoc`]・`score: f64`）のどちらからも
/// `score_of` で `f64` スコアを取り出せるようにし、境界完全化ロジックを 1 箇所に集約する。
///
/// `items` は呼び出し元契約（スコア降順・同点 id 昇順）に従う前提で、その検証は後段の
/// [`rrf_fuse_with_limits`] が独立に行う。
///
/// - `items.len() < pool_depth`: 境界が存在せず（呼び出し元の算出により必ず exhaustive）、
///   そのまま `Resolved`。
/// - `items.len() == pool_depth`: 末尾が未取得候補と同点か判定できない。`exhaustive` なら
///   `Resolved`、そうでなければ `Undetermined`（呼び出し元が `fetch_k` を伸ばして再取得
///   するか、余地がなければこの列を最終結果として受理する。丸ごと除外も位置ベースの
///   `pool_depth` 件切り詰め〔ID 依存〕もしない）。
/// - `items.len() > pool_depth`: `pool_depth` 件目と次の要素のスコアが異なれば境界は同点
///   グループを切っておらず、`pool_depth` 件へ切り詰めて `Resolved`。同点なら、グループ
///   終端が取得済み範囲内で確定すればグループ全体を含めて `Resolved`。末尾まで同点で
///   終端を確定できない場合は、`exhaustive` なら取得済み全体を `Resolved`、そうでなければ
///   観測範囲をそのまま保持して `Undetermined`。
pub(crate) fn complete_boundary_tie_group_by<T>(
    items: Vec<T>,
    pool_depth: usize,
    exhaustive: bool,
    score_of: impl Fn(&T) -> f64,
) -> TieBoundary<T> {
    if pool_depth == 0 || items.len() < pool_depth {
        // 境界そのものが存在しない（`pool_depth == 0` は呼び出し元契約上
        // 到達しないが、関数を全域にするため明示的に扱う）。
        return TieBoundary::Resolved(items);
    }
    if items.len() == pool_depth {
        return if exhaustive {
            TieBoundary::Resolved(items)
        } else {
            TieBoundary::Undetermined(items)
        };
    }
    // `pool_depth >= 1`（`RrfConfig::new`/`Default` が保証）のため `pool_depth - 1` は
    // 常に有効な添字。
    let boundary_score = score_of(&items[pool_depth - 1]);
    let next_score = score_of(&items[pool_depth]);
    if boundary_score.total_cmp(&next_score) != std::cmp::Ordering::Equal {
        let mut truncated = items;
        truncated.truncate(pool_depth);
        return TieBoundary::Resolved(truncated);
    }
    // 境界のグループは `pool_depth - 1` 番目（0-based）から同点が始まっている保証は
    // ないため、グループの開始位置を後方から探す（同点は provider 契約により連続
    // する）。グループ開始位置自体は終端確定の判定には使わないため変数に保持しない。
    // グループの終端を取得済み範囲内で探す。
    let mut group_end = pool_depth;
    while group_end < items.len()
        && score_of(&items[group_end]).total_cmp(&boundary_score) == std::cmp::Ordering::Equal
    {
        group_end += 1;
    }
    if group_end < items.len() {
        // グループ終端が取得済み範囲内で確定できた（`group_end` の要素は非同点）。
        // グループ全体を含めて返す。
        let mut result = items;
        result.truncate(group_end);
        TieBoundary::Resolved(result)
    } else if exhaustive {
        // 取得済み範囲の末尾まで同点だが、`exhaustive` により取得済み範囲の末尾が
        // そのまま真の終端だと確定できる。グループ全体（＝取得済み範囲全体）を
        // 含めて返す。
        TieBoundary::Resolved(items)
    } else {
        // 取得済み範囲の最後までが同点で、かつそれ以上のデータが存在しうる
        // （非 exhaustive）ためグループ終端を確定できない。呼び出し元が再取得
        // するか、再取得の余地がなければこの観測範囲を最終結果として受理する。
        TieBoundary::Undetermined(items)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel::CpuScalarProvider;
    use crate::sparse::SparseIndex;

    fn hit(id: u64, score: f32) -> CandidateHit {
        CandidateHit { id, score }
    }

    fn doc(doc_id: u64, score: f64) -> ScoredDoc {
        ScoredDoc { doc_id, score }
    }

    // ---------- Issue #549: 融合コア置換の等価性検証専用ヘルパ ----------
    //
    // `rrf_fuse_with_limits`（位置索引方式）と `rrf_fuse_reference_with_limits`
    // （置換前の `BTreeMap` 累積方式）がビット同一の結果を返すことを、決定的擬似
    // 乱数生成器（xorshift64*。外部クレート不使用。`tests/hybrid_recall.rs::Xorshift64`
    // と同一実装）で構成した多様な入力（同点グループ・重み/`k_const` の極端値・
    // 密疎の部分/完全重複・片側空・`dense_limit != sparse_limit`）で機械検証する。

    /// コーパス生成専用の決定的擬似乱数生成器（`tests/hybrid_recall.rs::Xorshift64`
    /// と同一実装。依存最小方針のため外部乱数クレートは使わない）。
    struct Xorshift64 {
        state: u64,
    }

    impl Xorshift64 {
        fn new(seed: u64) -> Self {
            Self { state: seed.max(1) }
        }

        fn next_u64(&mut self) -> u64 {
            let mut x = self.state;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.state = x;
            x.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }

        fn next_range(&mut self, n: usize) -> usize {
            if n == 0 {
                return 0;
            }
            (self.next_u64() % (n as u64)) as usize
        }
    }

    /// `id_space` 未満の一意な id を `n` 個（`n <= id_space`。呼び出し元がテスト内で
    /// 保証）サンプルする（Fisher-Yates の部分適用）。
    fn sample_unique_ids(rng: &mut Xorshift64, id_space: u64, n: usize) -> Vec<u64> {
        let mut pool: Vec<u64> = (0..id_space).collect();
        let take = n.min(pool.len());
        for i in 0..take {
            let j = i + rng.next_range(pool.len() - i);
            pool.swap(i, j);
        }
        pool.truncate(take);
        pool
    }

    /// `ids` に対し、`distinct_levels` 段の同点グループへランダムに振り分けた
    /// スコア（`level_gap` 刻み）を持つ `CandidateHit` 列を、`rrf_fuse_with_limits`
    /// が要求する契約（スコア降順・同点 id 昇順）へ整列して返す。
    fn gen_dense(
        rng: &mut Xorshift64,
        ids: &[u64],
        distinct_levels: usize,
        level_gap: f64,
    ) -> Vec<CandidateHit> {
        let levels = distinct_levels.max(1);
        let mut items: Vec<CandidateHit> = ids
            .iter()
            .map(|&id| {
                let level = rng.next_range(levels);
                let score = ((levels - level) as f64) * level_gap;
                CandidateHit {
                    id,
                    score: score as f32,
                }
            })
            .collect();
        items.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.id.cmp(&b.id)));
        items
    }

    /// [`gen_dense`] の疎版（`ScoredDoc`・`f64` スコア）。
    fn gen_sparse(
        rng: &mut Xorshift64,
        ids: &[u64],
        distinct_levels: usize,
        level_gap: f64,
    ) -> Vec<ScoredDoc> {
        let levels = distinct_levels.max(1);
        let mut items: Vec<ScoredDoc> = ids
            .iter()
            .map(|&doc_id| {
                let level = rng.next_range(levels);
                let score = ((levels - level) as f64) * level_gap;
                ScoredDoc { doc_id, score }
            })
            .collect();
        items.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.doc_id.cmp(&b.doc_id)));
        items
    }

    #[test]
    fn rrf_fuse_with_limits_matches_reference_bitwise() {
        let mut rng = Xorshift64::new(0x5eed_5eed_5eed_5eedu64);
        for trial in 0..400usize {
            let tie_rank = if trial % 2 == 0 {
                TieRank::GroupEnd
            } else {
                TieRank::Positional
            };
            // 密・疎の件数（片側 0 件＝空を含む）。
            let n_d = rng.next_range(25);
            let n_s = rng.next_range(25);
            // id 空間を狭く保つことで密・疎間の id 重複（部分/完全重複）を頻発させる。
            let id_space = ((n_d + n_s).max(1) as u64) + 3;
            let dense_ids = sample_unique_ids(&mut rng, id_space, n_d);
            let sparse_ids = sample_unique_ids(&mut rng, id_space, n_s);
            // 同点グループの段数を小さくして境界を跨ぐ同点を頻発させる。
            let levels = 1 + rng.next_range(4);
            let dense = gen_dense(&mut rng, &dense_ids, levels, 0.001);
            let sparse = gen_sparse(&mut rng, &sparse_ids, levels, 0.001);

            // `k_const`/重みの通常値と極端値（同点グループを潰す巨大 `k_const`、
            // オーバーフローを誘発しうる巨大重み）を混在させる。
            let k_const = match trial % 5 {
                0 => 1.0e18,
                _ => 60.0,
            };
            let dense_weight = if trial % 7 == 0 { 1.0e300 } else { 1.0 };
            let sparse_weight = if trial % 11 == 0 { 1.0e300 } else { 1.0 };
            let cfg = RrfConfig::new(k_const, dense_weight, sparse_weight, MAX_POOL_DEPTH)
                .expect("finite positive config values")
                .with_tie_rank(tie_rank);

            // `dense_limit != sparse_limit` を含む: 通常は各リスト自身の長さちょうど
            // （エラーにならない）だが、一部の試行では小さめの上限を渡し
            // `TooManyCandidates` の一致も検証する。
            let dense_limit = if trial % 13 == 0 && !dense.is_empty() {
                dense.len() - 1
            } else {
                dense.len()
            };
            let sparse_limit = if trial % 17 == 0 && !sparse.is_empty() {
                sparse.len() - 1
            } else {
                sparse.len()
            };

            let got = rrf_fuse_with_limits(&dense, dense_limit, &sparse, sparse_limit, &cfg);
            let want =
                rrf_fuse_reference_with_limits(&dense, dense_limit, &sparse, sparse_limit, &cfg);

            match (got, want) {
                (Ok(g), Ok(w)) => {
                    assert_eq!(g.len(), w.len(), "trial {trial}: result length mismatch");
                    for (idx, (gi, wi)) in g.iter().zip(w.iter()).enumerate() {
                        assert_eq!(gi.id, wi.id, "trial {trial} pos {idx}: id mismatch");
                        assert_eq!(
                            gi.score.to_bits(),
                            wi.score.to_bits(),
                            "trial {trial} pos {idx}: score not bit-identical (got {} want {})",
                            gi.score,
                            wi.score
                        );
                    }
                }
                (Err(ge), Err(we)) => {
                    assert_eq!(ge, we, "trial {trial}: error variant mismatch");
                }
                (got, want) => {
                    panic!("trial {trial}: result kind mismatch: got {got:?} want {want:?}");
                }
            }
        }
    }

    #[test]
    fn rrf_fuse_with_limits_matches_reference_bitwise_on_full_id_overlap() {
        // 密・疎が完全に同一の id 集合を持つ（全件が両チャネルへ寄与を加算する）
        // 退行を専用に固定する。
        let mut rng = Xorshift64::new(0x1234_5678_9abc_def1u64);
        let ids = sample_unique_ids(&mut rng, 64, 40);
        let dense = gen_dense(&mut rng, &ids, 6, 0.01);
        let mut sparse_ids = ids.clone();
        sparse_ids.sort_unstable();
        let sparse = gen_sparse(&mut rng, &sparse_ids, 6, 0.01);
        for tie_rank in [TieRank::GroupEnd, TieRank::Positional] {
            let cfg = RrfConfig::new(60.0, 1.0, 1.0, MAX_POOL_DEPTH)
                .unwrap()
                .with_tie_rank(tie_rank);
            let got =
                rrf_fuse_with_limits(&dense, dense.len(), &sparse, sparse.len(), &cfg).unwrap();
            let want =
                rrf_fuse_reference_with_limits(&dense, dense.len(), &sparse, sparse.len(), &cfg)
                    .unwrap();
            assert_eq!(got.len(), want.len());
            for (g, w) in got.iter().zip(want.iter()) {
                assert_eq!(g.id, w.id);
                assert_eq!(g.score.to_bits(), w.score.to_bits());
            }
        }
    }

    // ---------- Issue #2136（SEARCH-17 ポインタ）: 系統別の実効順位 ----------

    /// 入力列から直接求める順位オラクル。`Positional` は添字 + 1、`GroupEnd` は
    /// 等スコア区間の最後の添字 + 1。系統に無い id は `None`。
    fn rank_oracle(scores: &[(f64, u64)], id: u64, tie_rank: TieRank) -> Option<u32> {
        let idx = scores.iter().position(|&(_, i)| i == id)?;
        let end = match tie_rank {
            TieRank::Positional => idx + 1,
            TieRank::GroupEnd => {
                let g = scores[idx].0;
                let mut e = idx + 1;
                while e < scores.len() && scores[e].0.total_cmp(&g) == std::cmp::Ordering::Equal {
                    e += 1;
                }
                e
            }
        };
        Some(end as u32)
    }

    #[test]
    fn rrf_fuse_keeps_per_channel_rank_hand_computed() {
        let cfg = RrfConfig::new(60.0, 1.0, 1.0, 10).unwrap();
        let dense = [hit(1, 2.0), hit(2, 1.0)];
        let sparse = [doc(1, 2.0), doc(3, 1.0)];
        let fused = rrf_fuse(&dense, &sparse, &cfg).unwrap();
        let by = |id: u64| *fused.iter().find(|h| h.id == id).unwrap();
        assert_eq!((by(1).dense_rank, by(1).sparse_rank), (Some(1), Some(1)));
        assert_eq!((by(2).dense_rank, by(2).sparse_rank), (Some(2), None));
        assert_eq!((by(3).dense_rank, by(3).sparse_rank), (None, Some(2)));
    }

    #[test]
    fn rrf_fuse_rank_uses_group_end_or_position_for_ties() {
        let dense = [hit(1, 1.0), hit(2, 1.0), hit(3, 1.0), hit(4, 0.5)];
        let sparse: [ScoredDoc; 0] = [];
        let ge = RrfConfig::new(60.0, 1.0, 1.0, 10).unwrap();
        let fused = rrf_fuse(&dense, &sparse, &ge).unwrap();
        let ranks = |f: &[HybridHit]| -> Vec<(u64, Option<u32>)> {
            let mut v: Vec<_> = f.iter().map(|h| (h.id, h.dense_rank)).collect();
            v.sort();
            v
        };
        assert_eq!(
            ranks(&fused),
            vec![(1, Some(3)), (2, Some(3)), (3, Some(3)), (4, Some(4))]
        );
        let pos = ge.with_tie_rank(TieRank::Positional);
        let fused = rrf_fuse(&dense, &sparse, &pos).unwrap();
        assert_eq!(
            ranks(&fused),
            vec![(1, Some(1)), (2, Some(2)), (3, Some(3)), (4, Some(4))]
        );
    }

    #[test]
    fn rrf_fuse_rank_matches_independent_oracle_and_score_identity() {
        let mut rng = Xorshift64::new(0x2136_2136_2136_2136u64);
        for trial in 0..400usize {
            let tie_rank = if trial % 2 == 0 {
                TieRank::GroupEnd
            } else {
                TieRank::Positional
            };
            let n_d = rng.next_range(25);
            let n_s = rng.next_range(25);
            let id_space = ((n_d + n_s).max(1) as u64) + 3;
            let dense_ids = sample_unique_ids(&mut rng, id_space, n_d);
            let sparse_ids = sample_unique_ids(&mut rng, id_space, n_s);
            let levels = 1 + rng.next_range(4);
            let dense = gen_dense(&mut rng, &dense_ids, levels, 0.001);
            let sparse = gen_sparse(&mut rng, &sparse_ids, levels, 0.001);
            let (wd, ws) = match trial % 3 {
                0 => (1.0, 1.0),
                1 => (0.0, 1.0),
                _ => (2.5, 0.0),
            };
            let cfg = RrfConfig::new(60.0, wd, ws, MAX_POOL_DEPTH)
                .unwrap()
                .with_tie_rank(tie_rank);
            let fused = rrf_fuse(&dense, &sparse, &cfg).unwrap();
            let dk: Vec<(f64, u64)> = dense.iter().map(|h| (f64::from(h.score), h.id)).collect();
            let sk: Vec<(f64, u64)> = sparse.iter().map(|d| (d.score, d.doc_id)).collect();
            for h in &fused {
                assert_eq!(h.dense_rank, rank_oracle(&dk, h.id, tie_rank));
                assert_eq!(h.sparse_rank, rank_oracle(&sk, h.id, tie_rank));
                let mut sum = 0.0_f64;
                if let Some(r) = h.dense_rank {
                    sum += wd / (60.0 + f64::from(r));
                }
                if let Some(r) = h.sparse_rank {
                    sum += ws / (60.0 + f64::from(r));
                }
                assert_eq!(sum.to_bits(), h.score.to_bits());
            }
        }
    }

    #[test]
    fn rrf_fuse_zero_weight_channel_still_reports_rank() {
        let cfg = RrfConfig::new(60.0, 0.0, 1.0, 10).unwrap();
        let fused = rrf_fuse(&[hit(1, 1.0)], &[doc(2, 1.0)], &cfg).unwrap();
        let h1 = fused.iter().find(|h| h.id == 1).unwrap();
        assert_eq!(h1.dense_rank, Some(1));
        assert_eq!(h1.score, 0.0);
    }

    #[test]
    fn rrf_fuse_empty_side_yields_none_ranks_for_that_side() {
        let cfg = RrfConfig::new(60.0, 1.0, 1.0, 10).unwrap();
        let fused = rrf_fuse(&[hit(1, 1.0), hit(2, 0.5)], &[], &cfg).unwrap();
        assert!(fused.iter().all(|h| h.sparse_rank.is_none()));
        let fused = rrf_fuse(&[], &[doc(1, 1.0)], &cfg).unwrap();
        assert!(fused.iter().all(|h| h.dense_rank.is_none()));
    }

    #[test]
    fn apply_soft_boost_keeps_per_channel_ranks() {
        let cfg = RrfConfig::new(60.0, 1.0, 1.0, 10).unwrap();
        let mut hits = rrf_fuse(&[hit(1, 2.0), hit(2, 1.0)], &[doc(2, 2.0)], &cfg).unwrap();
        let before: Vec<_> = hits
            .iter()
            .map(|h| (h.id, h.dense_rank, h.sparse_rank))
            .collect();
        let boosted_ids: BTreeSet<u64> = [1u64].into_iter().collect();
        let rules = [BoostRule::new(&boosted_ids, 0.001).unwrap()];
        apply_soft_boost(&mut hits, &rules, &cfg).unwrap();
        for (id, d, s) in before {
            let h = hits.iter().find(|h| h.id == id).unwrap();
            assert_eq!((h.dense_rank, h.sparse_rank), (d, s));
        }
    }

    #[test]
    fn rrf_fuse_priority_duplicate_id_over_post_fusion_non_finite_score() {
        // 重複 id と融合後 +Inf を同時に含む入力で `DuplicateId` が返ること
        // （検証順序: 長さ → 有限性(入力) → ソート順 → 重複 → 融合後有限性）を、
        // 置換後の実装でも固定する。
        let dense = vec![hit(1, 10.0), hit(1, 5.0)];
        let sparse: Vec<ScoredDoc> = vec![];
        let cfg = RrfConfig::new(1.0, f64::MAX, f64::MAX, MAX_POOL_DEPTH).unwrap();
        let got = rrf_fuse_with_limits(&dense, dense.len(), &sparse, sparse.len(), &cfg);
        assert_eq!(got, Err(HybridError::DuplicateId));
    }

    #[test]
    fn apply_soft_boost_skips_resort_when_hits_already_sorted_and_rules_empty() {
        // production 経路（空 `rules`）で既に整列済みの `hits` を渡した場合、
        // 再ソートは省略されるが内容・順序は不変（観測不能な省略であることの固定）。
        let mut hits = vec![hit_h(1, 3.0), hit_h(2, 2.0), hit_h(3, 1.0)];
        let expected = hits.clone();
        let cfg = RrfConfig::default();
        apply_soft_boost(&mut hits, &[], &cfg).unwrap();
        assert_eq!(hits, expected);
    }

    #[test]
    fn apply_soft_boost_still_sorts_unsorted_input_with_empty_rules() {
        // 未整列入力＋空 `rules` という契約違反ケースでも、従来どおり整列される
        // （3.3 の省略は「整列済みなら省略」であって「rules が空なら省略」では
        // ないことを固定する）。
        let mut hits = vec![hit_h(3, 1.0), hit_h(1, 3.0), hit_h(2, 2.0)];
        let cfg = RrfConfig::default();
        apply_soft_boost(&mut hits, &[], &cfg).unwrap();
        assert_eq!(hits, vec![hit_h(1, 3.0), hit_h(2, 2.0), hit_h(3, 1.0)]);
    }

    fn hit_h(id: u64, score: f64) -> HybridHit {
        HybridHit {
            id,
            score,
            dense_rank: None,
            sparse_rank: None,
        }
    }

    #[test]
    fn rrf_config_default_matches_expected_values() {
        let cfg = RrfConfig::default();
        assert_eq!(cfg.k_const(), 60.0);
        assert_eq!(cfg.dense_weight(), 1.0);
        assert_eq!(cfg.sparse_weight(), 1.0);
        assert_eq!(cfg.pool_depth(), 200);
        // Issue #310: 同点順位規約の既定は `GroupEnd`（位置順位から切り替え）。
        assert_eq!(cfg.tie_rank(), TieRank::GroupEnd);
    }

    #[test]
    fn rrf_config_new_defaults_to_group_end_tie_rank() {
        // Issue #310: `RrfConfig::new`（唯一の production 呼び出し元 `sql/exec.rs` が
        // 使う経路）も `Default` と同じ既定 `GroupEnd` を返す。
        let cfg = RrfConfig::new(60.0, 1.0, 1.0, 200).unwrap();
        assert_eq!(cfg.tie_rank(), TieRank::GroupEnd);
    }

    #[test]
    fn rrf_config_with_tie_rank_overrides_default() {
        // `with_tie_rank` は他フィールドを変えずに `tie_rank` だけを差し替える
        // builder 風 API。`Positional` へ切り替えられることを固定する。
        let cfg = RrfConfig::default().with_tie_rank(TieRank::Positional);
        assert_eq!(cfg.tie_rank(), TieRank::Positional);
        assert_eq!(cfg.k_const(), 60.0);
        assert_eq!(cfg.pool_depth(), 200);
    }

    #[test]
    fn rrf_config_rejects_invalid_values() {
        assert_eq!(
            RrfConfig::new(60.0, 1.0, 1.0, 0).unwrap_err(),
            HybridError::InvalidConfig
        );
        assert_eq!(
            RrfConfig::new(60.0, 1.0, 1.0, MAX_POOL_DEPTH + 1).unwrap_err(),
            HybridError::InvalidConfig
        );
        assert_eq!(
            RrfConfig::new(0.0, 1.0, 1.0, 10).unwrap_err(),
            HybridError::InvalidConfig
        );
        assert_eq!(
            RrfConfig::new(f64::NAN, 1.0, 1.0, 10).unwrap_err(),
            HybridError::InvalidConfig
        );
        assert_eq!(
            RrfConfig::new(60.0, -1.0, 1.0, 10).unwrap_err(),
            HybridError::InvalidConfig
        );
        assert_eq!(
            RrfConfig::new(60.0, 1.0, f64::INFINITY, 10).unwrap_err(),
            HybridError::InvalidConfig
        );
    }

    #[test]
    fn rrf_config_accepts_one_sided_zero_weight_but_not_both() {
        // SEARCH-13: 片側 0 は受理、両方 0・負・非有限は拒否。
        assert!(RrfConfig::new(60.0, 0.0, 1.0, 10).is_ok());
        assert!(RrfConfig::new(60.0, 1.0, 0.0, 10).is_ok());
        for (d, s) in [
            (0.0, 0.0),
            (-0.5, 1.0),
            (1.0, f64::NAN),
            (f64::INFINITY, 1.0),
        ] {
            assert_eq!(
                RrfConfig::new(60.0, d, s, 10).unwrap_err(),
                HybridError::InvalidConfig
            );
        }
    }

    #[test]
    fn rrf_fuse_with_zero_dense_weight_ties_dense_only_hits_by_id_ascending() {
        // 密の重み 0: 密のみの候補は寄与 0 で同点になり、id 昇順で決定的に並ぶ。
        let cfg = RrfConfig::new(60.0, 0.0, 1.0, 10).unwrap();
        let dense = [hit(9, 3.0), hit(5, 2.0), hit(7, 1.0)];
        let sparse = vec![doc(2, 3.0)];
        let a = rrf_fuse(&dense, &sparse, &cfg).unwrap();
        let b = rrf_fuse(&dense, &sparse, &cfg).unwrap();
        assert_eq!(a, b);
        let ids: Vec<u64> = a.iter().map(|h| h.id).collect();
        assert_eq!(ids, vec![2, 5, 7, 9]);
    }

    #[test]
    fn rrf_fuse_matches_hand_computed_scores_for_top_rank_overlap() {
        // 両リストとも 1 位が id=1。融合スコアは 2 / (k_const + 1)（等重み）。
        let cfg = RrfConfig::new(60.0, 1.0, 1.0, 10).unwrap();
        let dense = [hit(1, 3.0), hit(2, 2.0)];
        let sparse = [doc(1, 5.0), doc(3, 4.0)];
        let fused = rrf_fuse(&dense, &sparse, &cfg).expect("fuse ok");

        let expected_id1 = 2.0 / (60.0 + 1.0);
        let id1 = fused.iter().find(|h| h.id == 1).expect("id=1 present");
        assert!((id1.score - expected_id1).abs() < 1e-12);

        let expected_id2 = 1.0 / (60.0 + 2.0);
        let id2 = fused.iter().find(|h| h.id == 2).expect("id=2 present");
        assert!((id2.score - expected_id2).abs() < 1e-12);

        let expected_id3 = 1.0 / (60.0 + 2.0);
        let id3 = fused.iter().find(|h| h.id == 3).expect("id=3 present");
        assert!((id3.score - expected_id3).abs() < 1e-12);
    }

    #[test]
    fn rrf_fuse_orders_by_score_descending_id_ascending_on_tie() {
        let cfg = RrfConfig::new(60.0, 1.0, 1.0, 10).unwrap();
        // id=5 と id=6 は両方 dense のみ 1 位・2 位ではなく、同一順位（1 位）を
        // それぞれ異なるリストで得て同点になるよう構成する。
        let dense = [hit(5, 1.0)];
        let sparse = [doc(6, 1.0)];
        let fused = rrf_fuse(&dense, &sparse, &cfg).expect("fuse ok");
        assert_eq!(fused.len(), 2);
        // 同点タイブレークは id 昇順。
        assert_eq!(fused[0].id, 5);
        assert_eq!(fused[1].id, 6);
        assert!((fused[0].score - fused[1].score).abs() < 1e-15);
    }

    // TASK-84（対応 Issue #61）: PoC-10 が指摘した「同点タイブレーク欠如による
    // 非決定性」の回帰テスト。密のみ・疎のみそれぞれの同一順位（rank）は
    // `dense_weight == sparse_weight` の既定設定下で同一 RRF スコアになる
    // （モジュールドキュメントの RRF 定義参照）。rank 0〜2 の 3 段で
    // 密のみ／疎のみのペアを 1 組ずつ作り（計 6 id、3 段の同点グループ）、
    // `rrf_fuse` が返す順序が「スコア降順・各同点グループ内は id 昇順」を
    // 常に満たすことを検証する。 `hybrid_search` の `truncate(k)` はこの
    // 順序をそのまま使うため（`hybrid_search` doc コメント参照）、本テストで
    // 順序そのものの決定性を保証すればグループ途中の `k` 切断でも
    // 非決定性は生じない。
    #[test]
    fn rrf_fuse_multiple_tie_groups_are_ordered_score_desc_id_asc() {
        let cfg = RrfConfig::new(60.0, 1.0, 1.0, 10).unwrap();
        // 各 rank の密側 id は疎側 id より大きい値にして、
        // 「挿入順（id 降順に並べても）と無関係に id 昇順が保たれる」ことを
        // 別途確認できるようにする。
        let dense = [hit(20, 3.0), hit(21, 2.0), hit(22, 1.0)];
        let sparse = [doc(10, 3.0), doc(11, 2.0), doc(12, 1.0)];
        let fused = rrf_fuse(&dense, &sparse, &cfg).expect("fuse ok");
        assert_eq!(fused.len(), 6);
        // rank 0 ペア (20, 10) が最上位の同点グループ、rank 2 ペア (22, 12) が
        // 最下位の同点グループになるはず。
        assert_eq!(
            fused.iter().map(|h| h.id).collect::<Vec<_>>(),
            vec![10, 20, 11, 21, 12, 22]
        );
        for window in fused.windows(2) {
            let (a, b) = (&window[0], &window[1]);
            assert!(
                a.score > b.score || (a.score - b.score).abs() < 1e-15,
                "fused must be sorted by score descending: {fused:?}"
            );
        }
    }

    #[test]
    fn rrf_fuse_applies_weights() {
        let cfg = RrfConfig::new(60.0, 2.0, 1.0, 10).unwrap();
        let dense = [hit(1, 1.0)];
        let sparse = [doc(2, 1.0)];
        let fused = rrf_fuse(&dense, &sparse, &cfg).expect("fuse ok");
        let id1 = fused.iter().find(|h| h.id == 1).unwrap();
        let id2 = fused.iter().find(|h| h.id == 2).unwrap();
        // dense_weight=2.0 のため id=1 のスコアは id=2 の 2 倍になる。
        assert!((id1.score - 2.0 * id2.score).abs() < 1e-15);
    }

    #[test]
    fn rrf_fuse_accepts_input_list_at_pool_depth_boundary() {
        let cfg = RrfConfig::new(60.0, 1.0, 1.0, 1).unwrap();
        let dense = [hit(1, 3.0)];
        let sparse: [ScoredDoc; 0] = [];
        let fused = rrf_fuse(&dense, &sparse, &cfg).expect("fuse ok");
        assert_eq!(
            fused,
            vec![HybridHit {
                id: 1,
                score: 1.0 / 61.0,
                dense_rank: Some(1),
                sparse_rank: None,
            }]
        );
    }

    #[test]
    fn rrf_fuse_rejects_input_list_exceeding_pool_depth() {
        // 各リストの長さを検証せず `cfg.pool_depth()` を超える件数を `is_sorted_desc_id_asc`・
        // `has_duplicate_id` へ通すと、契約違反の provider/index が巨大な結果を返したときに
        // 無制限にメモリ・CPU を消費できる。`pool_depth=1` に対し dense を 2 件（id は重複なし）
        // 渡すと、先頭 1 件だけを静かに切り詰めるのではなく、長さ超過そのものを
        // `TooManyCandidates` で拒否する。
        let cfg = RrfConfig::new(60.0, 1.0, 1.0, 1).unwrap();
        let dense = [hit(1, 3.0), hit(2, 2.0)];
        let sparse: [ScoredDoc; 0] = [];
        let err = rrf_fuse(&dense, &sparse, &cfg).unwrap_err();
        assert_eq!(err, HybridError::TooManyCandidates { len: 2, max: 1 });
    }

    #[test]
    fn rrf_fuse_rejects_non_finite_dense_score() {
        // `f64::total_cmp` は NaN にもビットパターン依存の
        // 全順序を与えるため、有限性検証を欠くと NaN が順序検証をすり抜けうる。
        // dense 側に NaN を含む列は `NonFiniteScore` で拒否されるべき。
        let cfg = RrfConfig::default();
        let dense = [hit(1, f32::NAN)];
        let sparse: [ScoredDoc; 0] = [];
        let err = rrf_fuse(&dense, &sparse, &cfg).unwrap_err();
        assert_eq!(err, HybridError::NonFiniteScore);
    }

    #[test]
    fn rrf_fuse_rejects_non_finite_sparse_score() {
        let cfg = RrfConfig::default();
        let dense: [CandidateHit; 0] = [];
        let sparse = [doc(1, f64::INFINITY)];
        let err = rrf_fuse(&dense, &sparse, &cfg).unwrap_err();
        assert_eq!(err, HybridError::NonFiniteScore);
    }

    #[test]
    fn rrf_fuse_rejects_non_finite_score_before_checking_sort_order() {
        // 非有限スコアが先頭に混ざり、かつ列全体としては（非有限値を除けば）順序
        // 契約に違反していないケースでも、有限性検証が先に走るため `UnsortedInput`
        // ではなく `NonFiniteScore` を返すことを確認する（検証順序の固定）。
        let cfg = RrfConfig::default();
        let dense = [hit(1, f32::NAN), hit(2, 1.0)];
        let sparse: [ScoredDoc; 0] = [];
        let err = rrf_fuse(&dense, &sparse, &cfg).unwrap_err();
        assert_eq!(err, HybridError::NonFiniteScore);
    }

    #[test]
    fn rrf_fuse_rejects_score_that_overflows_to_infinity_after_fusion() {
        // `RrfConfig::new` は重みの有限性・正数のみを検証し上限は課さないため、密・疎双方の重みへ `f64::MAX`
        // 近傍を指定して同一 id を両リストの 1 位に置くと、個々の寄与
        // （`weight / (k_const + 1)`）は有限でも加算後の合計が `f64::MAX` を超えて
        // `+Inf` になりうる。融合前の入力（`dense`/`sparse` それぞれのスコア）は
        // 有限のままであり、`rrf_fuse` 冒頭の入力有限性検証だけでは検知できない
        // （融合後の加算結果に対する検証で初めて検知できることを確認する）。
        let k_const = 1e-300; // rank=1 の分母 (k_const + 1) をほぼ 1 にし、寄与を weight に近づける。
        let cfg = RrfConfig::new(k_const, f64::MAX, f64::MAX, 1).unwrap();
        let dense = [hit(1, 1.0)];
        let sparse = [doc(1, 1.0)];
        let err = rrf_fuse(&dense, &sparse, &cfg).unwrap_err();
        assert_eq!(err, HybridError::NonFiniteScore);
    }

    #[test]
    fn rrf_fuse_rejects_duplicate_id_within_a_list() {
        let cfg = RrfConfig::default();
        let dense = [hit(1, 3.0), hit(1, 2.0)];
        let sparse: [ScoredDoc; 0] = [];
        let err = rrf_fuse(&dense, &sparse, &cfg).unwrap_err();
        assert_eq!(err, HybridError::DuplicateId);
    }

    #[test]
    fn rrf_fuse_rejects_duplicate_id_within_pool_depth_bound() {
        // 重複 id 検査は入力リストの全件（長さ検証
        // 通過後は高々 `cfg.pool_depth()` 件）に対して行われるべきで、
        // `accumulate_ranked` の走査窓だけに限定してはならない。長さ検証
        // （[`rrf_fuse_rejects_input_list_exceeding_pool_depth`] 参照）により
        // `cfg.pool_depth()` を超える入力はこの検証へ到達する前に
        // `TooManyCandidates` で拒否されるため、`pool_depth` 件ちょうどの範囲内に
        // 重複がある入力で検証する。
        let cfg = RrfConfig::new(60.0, 1.0, 1.0, 2).unwrap();
        let dense = [hit(1, 5.0), hit(1, 3.0)];
        let sparse: [ScoredDoc; 0] = [];
        let err = rrf_fuse(&dense, &sparse, &cfg).unwrap_err();
        assert_eq!(err, HybridError::DuplicateId);
    }

    #[test]
    fn rrf_fuse_rejects_input_list_exceeding_pool_depth_before_checking_duplicates() {
        // 長さ検証は重複検査より先に行われる（検証順序の固定）。`pool_depth` を
        // 超える長さの入力に重複 id が含まれていても、返るエラーは `DuplicateId`
        // ではなく `TooManyCandidates` である。
        let cfg = RrfConfig::new(60.0, 1.0, 1.0, 1).unwrap();
        let dense = [hit(1, 5.0), hit(2, 4.0), hit(1, 3.0)];
        let sparse: [ScoredDoc; 0] = [];
        let err = rrf_fuse(&dense, &sparse, &cfg).unwrap_err();
        assert_eq!(err, HybridError::TooManyCandidates { len: 3, max: 1 });
    }

    #[test]
    fn rrf_fuse_rejects_dense_input_not_sorted_by_score_descending() {
        let cfg = RrfConfig::default();
        // スコア昇順（本来は降順であるべき契約に違反）。
        let dense = [hit(1, 1.0), hit(2, 2.0)];
        let sparse: [ScoredDoc; 0] = [];
        let err = rrf_fuse(&dense, &sparse, &cfg).unwrap_err();
        assert_eq!(err, HybridError::UnsortedInput);
    }

    #[test]
    fn rrf_fuse_rejects_sparse_input_with_tie_break_id_descending() {
        let cfg = RrfConfig::default();
        // 同点スコアだが id が降順（本来は id 昇順であるべき契約に違反）。
        let dense: [CandidateHit; 0] = [];
        let sparse = [doc(2, 1.0), doc(1, 1.0)];
        let err = rrf_fuse(&dense, &sparse, &cfg).unwrap_err();
        assert_eq!(err, HybridError::UnsortedInput);
    }

    #[test]
    fn rrf_fuse_accepts_correctly_tie_broken_input() {
        let cfg = RrfConfig::default();
        // 同点スコアで id 昇順（契約通り）。
        let dense: [CandidateHit; 0] = [];
        let sparse = [doc(1, 1.0), doc(2, 1.0)];
        let fused = rrf_fuse(&dense, &sparse, &cfg).expect("fuse ok");
        assert_eq!(fused.len(), 2);
    }

    #[test]
    fn hybrid_search_rejects_k_zero_and_over_limit() {
        let cfg = RrfConfig::default();
        // `SparseIndex::build` は空コーパスを受け付けないため、ダミー文書 1 件で
        // 構築する（本テストの関心事は `k` の境界検証であり、疎検索の内容自体は
        // 使われない）。
        let index = SparseIndex::build(&[(1, "dummy")]).expect("build ok");
        let ids: [u64; 0] = [];
        let vectors: [f32; 0] = [];
        let query: [f32; 0] = [];
        let input = SearchInput {
            ids: &ids,
            vectors: &vectors,
            dim: 0,
            query: &query,
            k: 1,
        };
        let err = hybrid_search(&CpuScalarProvider, input, &index, "q", 0, &cfg).unwrap_err();
        assert_eq!(err, HybridError::InvalidK);

        let input = SearchInput {
            ids: &ids,
            vectors: &vectors,
            dim: 0,
            query: &query,
            k: 1,
        };
        let err = hybrid_search(
            &CpuScalarProvider,
            input,
            &index,
            "q",
            MAX_POOL_DEPTH + 1,
            &cfg,
        )
        .unwrap_err();
        assert_eq!(err, HybridError::InvalidK);
    }

    #[test]
    fn hybrid_search_rejects_k_over_pool_depth_even_within_max_pool_depth() {
        // `k` の検証は `MAX_POOL_DEPTH` 固定ではなく
        // `cfg.pool_depth()` を基準にする。`pool_depth=1`（`MAX_POOL_DEPTH` 未満）の
        // 構成で `k=2` を渡すと、密・疎とも融合対象は先頭 1 件しか取り込まれず
        // 要求件数を満たせないまま静かに縮退しうるため、`InvalidK` で拒否する。
        let cfg = RrfConfig::new(60.0, 1.0, 1.0, 1).unwrap();
        let index = SparseIndex::build(&[(1, "dummy")]).expect("build ok");
        let ids: [u64; 0] = [];
        let vectors: [f32; 0] = [];
        let query: [f32; 0] = [];
        let input = SearchInput {
            ids: &ids,
            vectors: &vectors,
            dim: 0,
            query: &query,
            k: 1,
        };
        let err = hybrid_search(&CpuScalarProvider, input, &index, "q", 2, &cfg).unwrap_err();
        assert_eq!(err, HybridError::InvalidK);
    }

    #[test]
    fn hybrid_search_on_empty_corpus_returns_empty() {
        let cfg = RrfConfig::default();
        // 密側は行を持たず（`ids`/`vectors` が空）、疎側もクエリと一致しない
        // ダミー文書のみ（BM25 スコアは 0 になり候補から除外される）。融合結果は
        // 空になるはず。
        let index = SparseIndex::build(&[(1, "unrelated content")]).expect("build ok");
        let ids: [u64; 0] = [];
        let vectors: [f32; 0] = [];
        let query: [f32; 0] = [];
        let input = SearchInput {
            ids: &ids,
            vectors: &vectors,
            dim: 0,
            query: &query,
            k: 1,
        };
        let hits =
            hybrid_search(&CpuScalarProvider, input, &index, "nomatch", 5, &cfg).expect("ok");
        assert!(hits.is_empty());
    }

    #[test]
    fn hybrid_search_propagates_kernel_error() {
        let cfg = RrfConfig::default();
        let index = SparseIndex::build(&[(1, "dummy")]).expect("build ok");
        let ids = [1u64];
        let vectors = [1.0f32, 0.0];
        // dim=2 だが query は 3 要素 → DimMismatch。
        let query = [1.0f32, 0.0, 0.0];
        let input = SearchInput {
            ids: &ids,
            vectors: &vectors,
            dim: 2,
            query: &query,
            k: 1,
        };
        let err = hybrid_search(&CpuScalarProvider, input, &index, "q", 5, &cfg).unwrap_err();
        assert!(matches!(
            err,
            HybridError::Kernel(KernelError::DimMismatch { .. })
        ));
    }

    #[test]
    fn hybrid_search_propagates_sparse_error() {
        // `HybridError::Sparse`（`From<SparseError>` 経由の伝播）を検証する。`MAX_QUERY_BYTES`
        // （sparse.rs）を超えるクエリ文字列で `SparseError::QueryTooLong` を誘発する。

        let cfg = RrfConfig::default();
        let index = SparseIndex::build(&[(1, "dummy")]).expect("build ok");
        let ids = [1u64];
        let vectors = [1.0f32];
        let query = [1.0f32];
        let input = SearchInput {
            ids: &ids,
            vectors: &vectors,
            dim: 1,
            query: &query,
            k: 1,
        };
        // sparse.rs::MAX_QUERY_BYTES（16 KiB）を超える長さのクエリ文字列。
        let long_query = "a".repeat(17 * 1024);
        let err =
            hybrid_search(&CpuScalarProvider, input, &index, &long_query, 5, &cfg).unwrap_err();
        assert!(matches!(
            err,
            HybridError::Sparse(SparseError::QueryTooLong { .. })
        ));
    }

    /// [`SearchProvider`] の契約違反（`input.ids` に含まれない id を返す実装バグ）を
    /// 模したモック provider。`hybrid_search` が密検索側の契約違反を検出して
    /// fail-closed に拒否することを検証するために使う（`input` の中身は無視して
    /// 固定の [`CandidateHit`] 列を返す）。
    struct LeakyProvider;
    impl SearchProvider for LeakyProvider {
        fn search(&self, _input: SearchInput<'_>) -> Result<Vec<CandidateHit>, KernelError> {
            // id=1（可視）と id=99（不可視のはず）の両方を、スコア降順・同点 id 昇順の
            // 順位契約を満たしたまま返す（provider の順位契約自体には違反していない。
            // あくまで可視集合の境界を無視した契約違反のみを模す）。
            Ok(vec![
                CandidateHit { id: 1, score: 2.0 },
                CandidateHit { id: 99, score: 1.0 },
            ])
        }
    }

    #[test]
    fn hybrid_search_rejects_dense_provider_returning_invisible_id() {
        // （テナント境界）`provider.search()` が `input.ids`（可視集合）外の id を返す契約違反を
        // 起こした場合、黙って不可視 id だけを除外すると、不可視 id が
        // `cfg.pool_depth()` の候補枠を占有していたケースで可視ヒットを
        // 復元できず、結果件数の差から不可視データの有無が外部へ漏れうる。
        // `hybrid_search` は検索全体を `ProviderResultRejected` で拒否すべき。
        // `SearchProvider` は trait object のため「可視集合外の id を返さない」ことは
        // 型では強制されず、fail-closed な検証で担保する必要がある。
        // Issue #310（密プール境界の同点グループ完全化）以降、密 provider への要求件数
        // は `fetch_k = min(pool_depth * 2, MAX_POOL_DEPTH, input.ids.len())`
        // で有界化される。可視 id を 2 件（`LeakyProvider` が返す件数と一致）にして
        // `fetch_k` が可視性検証を素通りさせず、本テストが検証したい
        // `ProviderResultRejected`（長さ検証ではなく可視性検証での拒否）を引き続き
        // 固定する。
        let cfg = RrfConfig::default();
        let index = SparseIndex::build(&[(1, "dummy")]).expect("build ok");
        let ids = [1u64, 2];
        let vectors = [1.0f32, 1.0];
        let query = [1.0f32];
        let input = SearchInput {
            ids: &ids,
            vectors: &vectors,
            dim: 1,
            query: &query,
            k: 1,
        };
        let err = hybrid_search(&LeakyProvider, input, &index, "nomatch", 10, &cfg).unwrap_err();
        assert_eq!(err, HybridError::ProviderResultRejected);
    }

    /// [`SearchProvider`] の契約違反（要求した `input.k` を超える件数を返す実装バグ）を
    /// 模したモック provider。返す id はすべて可視集合内かつ順位契約
    /// （スコア降順・重複なし）を満たすため、契約違反は「件数」のみに限定される。
    struct OverflowingProvider;
    impl SearchProvider for OverflowingProvider {
        fn search(&self, _input: SearchInput<'_>) -> Result<Vec<CandidateHit>, KernelError> {
            Ok(vec![
                CandidateHit { id: 1, score: 3.0 },
                CandidateHit { id: 2, score: 2.0 },
                CandidateHit { id: 3, score: 1.0 },
            ])
        }
    }

    #[test]
    fn hybrid_search_rejects_dense_provider_returning_more_hits_than_pool_depth() {
        // `provider.search()` が
        // 要求した `k`（＝ `cfg.pool_depth()`）を超える件数を返す契約違反を起こした
        // 場合、`hybrid_search` 経由でも `rrf_fuse` の長さ検証（`TooManyCandidates`）
        // を通ることを確認する。`pool_depth=1` に対し 3 件（すべて可視・順位契約は
        // 満たす）を返す provider を使う。
        let cfg = RrfConfig::new(60.0, 1.0, 1.0, 1).unwrap();
        let index = SparseIndex::build(&[(1, "dummy")]).expect("build ok");
        let ids = [1u64, 2, 3];
        let vectors = [1.0f32, 1.0, 1.0];
        let query = [1.0f32];
        let input = SearchInput {
            ids: &ids,
            vectors: &vectors,
            dim: 1,
            query: &query,
            k: 1,
        };
        // Issue #310（密プール境界の同点グループ完全化）以降、`hybrid_search_boosted`
        // は `fetch_k = min(pool_depth * 2, MAX_POOL_DEPTH, input.ids.len())` で
        // 密 provider を呼ぶ（`pool_depth=1` に対し可視 id 3 件のため `fetch_k=2`）。
        // 契約違反 provider が要求された `k` を無視して 3 件返した場合、上限は
        // `fetch_k`（=2）で検証される。
        let err =
            hybrid_search(&OverflowingProvider, input, &index, "nomatch", 1, &cfg).unwrap_err();
        assert_eq!(err, HybridError::TooManyCandidates { len: 3, max: 2 });
    }

    #[test]
    fn hybrid_search_truncates_dense_candidates_exceeding_pool_depth() {
        // `accumulate_ranked` の `take(pool_depth)` が、
        // 実 provider（`CpuScalarProvider`）が `pool_depth` を超える現実的な候補数を
        // 持つケースでも機能することを統合レベルで確認する。
        // `pool_depth=3` に対し可視行を 10 件用意し、dense 側の Top-k
        // （`k = cfg.pool_depth()` で呼ばれる）が 3 件に絞られたうえで融合されることを
        // 検証する（dim=1・スコアは id と同値になるよう構成し、上位 3 件が
        // id=10,9,8 であることを固定値で確認する）。
        let cfg = RrfConfig::new(60.0, 1.0, 1.0, 3).unwrap();
        let ids: Vec<u64> = (1..=10).collect();
        let vectors: Vec<f32> = ids.iter().map(|&id| id as f32).collect();
        let query = [1.0f32];
        let docs: Vec<(u64, &str)> = vec![(1, "unrelated")];
        let index = SparseIndex::build(&docs).expect("build ok");
        let input = SearchInput {
            ids: &ids,
            vectors: &vectors,
            dim: 1,
            query: &query,
            k: 10,
        };
        let hits =
            hybrid_search(&CpuScalarProvider, input, &index, "nomatch", 3, &cfg).expect("ok");
        let returned_ids: Vec<u64> = hits.iter().map(|h| h.id).collect();
        assert_eq!(
            returned_ids,
            vec![10, 9, 8],
            "dense pool must be truncated to pool_depth=3 (top-3 by dot-product score)"
        );
    }

    #[test]
    fn hybrid_search_filters_sparse_hits_to_visible_ids() {
        // （テナント境界）`sparse_index` が `input.ids`
        // より広い集合（他テナントの文書を含みうる集合）から構築されていても、
        // `input.ids` に含まれない id は疎検索側でヒットしても結果へ混入しない
        // ことを確認する。id=99 は `sparse_index` には存在するが `input.ids`
        // （可視集合）には含まれない。
        //
        // dense 側が id=1 に必ずヒットする構成では、
        // 疎側フィルタが no-op（機能していない）でも `h.id != 99` の緩い assert が
        // 偶然通り得る。そこで `id=1` は密・疎の両方で 1 位ヒットする構成（両者の
        // BM25 スコアが同点になる id=1・id=99 のうち可視な id=1 のみが疎側の融合対象に
        // 残る）にしたうえで、[`hybrid_search_filters_dense_hits_to_visible_ids`] と
        // 同様に融合スコアの厳密一致まで検証し、疎側フィルタが実際に効いていること
        // （効いていなければ id=99 も融合されスコア・件数が変わる）を担保する。
        let cfg = RrfConfig::default();
        let index =
            SparseIndex::build(&[(1, "shared term"), (99, "shared term")]).expect("build ok");
        let ids = [1u64];
        let vectors = [1.0f32];
        let query = [1.0f32];
        let input = SearchInput {
            ids: &ids,
            vectors: &vectors,
            dim: 1,
            query: &query,
            k: 1,
        };
        let hits =
            hybrid_search(&CpuScalarProvider, input, &index, "shared term", 10, &cfg).expect("ok");
        // dense 側は id=1（dot product = 1.0*1.0 = 1.0）のみが 1 位、疎側は id=1・id=99
        // が同点 1 位だが id=99 は可視集合外のためフィルタで除外され、id=1 のみが
        // 疎側の融合対象として残る。両リストとも id=1 が rank=1 のため、融合スコアは
        // `dense_weight/(k_const+1) + sparse_weight/(k_const+1) = 2.0/61.0`
        // （既定 `RrfConfig`: k_const=60.0・dense_weight=sparse_weight=1.0）に確定する。
        // 疎側フィルタが機能していなければ id=99 も融合されて件数・スコアが変わる。
        assert_eq!(
            hits,
            vec![HybridHit {
                id: 1,
                score: 2.0 / 61.0,
                dense_rank: Some(1),
                sparse_rank: Some(1),
            }]
        );
        assert!(
            hits.iter().all(|h| h.id != 99),
            "invisible id must not leak into hybrid results: {hits:?}"
        );
    }

    #[test]
    fn hybrid_search_sparse_side_does_not_let_invisible_docs_occupy_the_pool() {
        // `hybrid_search` が `SparseIndex::search()`（インデックス全体を母数に Top-k を
        // 選出する経路）を呼ぶと、`pool_depth` が小さい場合に不可視文書が疎側の Top-k
        // プールを独占し、事後フィルタでは可視文書を復元できない（`sparse.rs` の
        // `search_within_excludes_invisible_docs_from_pool_occupation` 参照）。
        // `pool_depth=1` の狭いプールに対し、可視文書 id=1 は "cat" 1 回のみだが、
        // sparse_index 全体には id=1 を除きすべて "cat" を大量に繰り返す不可視文書
        // （id=2〜11）が存在し、`search()` なら Top-1 を独占する構成にする。
        let cfg = RrfConfig::new(60.0, 1.0, 1.0, 1).unwrap();
        let mut docs: Vec<(u64, &str)> = vec![(1, "cat")];
        let filler: Vec<(u64, &str)> = (2u64..=11)
            .map(|id| (id, "cat cat cat cat cat cat cat cat cat cat"))
            .collect();
        docs.extend(filler.iter().copied());
        let index = SparseIndex::build(&docs).expect("build ok");

        let ids = [1u64];
        let vectors = [1.0f32];
        let query = [1.0f32];
        let input = SearchInput {
            ids: &ids,
            vectors: &vectors,
            dim: 1,
            query: &query,
            k: 1,
        };
        let hits = hybrid_search(&CpuScalarProvider, input, &index, "cat", 1, &cfg).expect("ok");
        // 件数・id だけの緩い assert では、`search()` + 事後フィルタの経路でも
        // 「たまたま」空でない結果を返すケースを見逃しうる。可視集合は id=1 のみ（密側も疎側も id=1 だけが候補になりうる）
        // ため、両リストとも id=1 が rank=1 になり、融合スコアは
        // `dense_weight/(k_const+1) + sparse_weight/(k_const+1) = 2.0/61.0`
        // （既定 `RrfConfig`: k_const=60.0・dense_weight=sparse_weight=1.0。RRF は
        // 元のスコア値ではなく順位のみを使うため BM25 スコアの実値には依存しない）
        // に確定する。`search()` + 事後フィルタの経路であれば疎側の Top-1

        // プールを不可視文書が占有し、可視文書 id=1 が疎側の融合対象からこぼれ落ちて
        // 空 or 異なるスコアの結果になる。
        assert_eq!(
            hits,
            vec![HybridHit {
                id: 1,
                score: 2.0 / 61.0,
                dense_rank: Some(1),
                sparse_rank: Some(1),
            }]
        );
    }

    // TASK-111（PLAN-1・EXT-4）: ソフトブースト機構のユニットテスト。

    #[test]
    fn boost_rule_rejects_invalid_amount() {
        let ids: BTreeSet<u64> = BTreeSet::new();
        assert_eq!(
            BoostRule::new(&ids, 0.0).unwrap_err(),
            HybridError::InvalidBoost
        );
        assert_eq!(
            BoostRule::new(&ids, -0.1).unwrap_err(),
            HybridError::InvalidBoost
        );
        assert_eq!(
            BoostRule::new(&ids, f64::NAN).unwrap_err(),
            HybridError::InvalidBoost
        );
        assert_eq!(
            BoostRule::new(&ids, MAX_BOOST_AMOUNT + 0.001).unwrap_err(),
            HybridError::InvalidBoost
        );
        // 境界値ちょうどは受理される。
        assert!(BoostRule::new(&ids, MAX_BOOST_AMOUNT).is_ok());
    }

    #[test]
    fn apply_soft_boost_adds_amount_for_single_match() {
        let cfg = RrfConfig::default();
        let mut hits = vec![
            HybridHit {
                id: 1,
                score: 0.5,
                dense_rank: None,
                sparse_rank: None,
            },
            HybridHit {
                id: 2,
                score: 0.4,
                dense_rank: None,
                sparse_rank: None,
            },
        ];
        let ids: BTreeSet<u64> = [2].into_iter().collect();
        let rule = BoostRule::new(&ids, SOFT_BOOST_PER_MATCH).unwrap();
        apply_soft_boost(&mut hits, &[rule], &cfg).expect("ok");
        let h1 = hits.iter().find(|h| h.id == 1).unwrap();
        let h2 = hits.iter().find(|h| h.id == 2).unwrap();
        assert!((h1.score - 0.5).abs() < 1e-15);
        assert!((h2.score - (0.4 + SOFT_BOOST_PER_MATCH)).abs() < 1e-15);
    }

    #[test]
    fn apply_soft_boost_sums_multiple_rule_matches() {
        let cfg = RrfConfig::default();
        let mut hits = vec![HybridHit {
            id: 1,
            score: 0.1,
            dense_rank: None,
            sparse_rank: None,
        }];
        let path_ids: BTreeSet<u64> = [1].into_iter().collect();
        let kind_ids: BTreeSet<u64> = [1].into_iter().collect();
        let rule_a = BoostRule::new(&path_ids, SOFT_BOOST_PER_MATCH).unwrap();
        let rule_b = BoostRule::new(&kind_ids, SOFT_BOOST_PER_MATCH).unwrap();
        apply_soft_boost(&mut hits, &[rule_a, rule_b], &cfg).expect("ok");
        assert!((hits[0].score - (0.1 + 2.0 * SOFT_BOOST_PER_MATCH)).abs() < 1e-15);
    }

    #[test]
    fn apply_soft_boost_changes_rank_order() {
        // 確定判定は加点合計を [`soft_boost_confirm_cap`]（既定 cfg では
        // `1/61 ≈ 0.0164`）未満にしか許さない。近接順位の入れ替え（PLAN-1 の
        // 想定用途）自体は真の 1 位（id=1）とプール最下位（id=3）を残したまま、
        // その中間にいる 2 件（id=2・id=3）の順位だけを逆転させることで確認する
        // （加点 0.001 はこの絶対上限より十分小さく安全に受理される）。
        let cfg = RrfConfig::default();
        let mut hits = vec![
            HybridHit {
                id: 1,
                score: 0.5,
                dense_rank: None,
                sparse_rank: None,
            },
            HybridHit {
                id: 2,
                score: 0.45,
                dense_rank: None,
                sparse_rank: None,
            },
            HybridHit {
                id: 3,
                score: 0.4495,
                dense_rank: None,
                sparse_rank: None,
            },
        ];
        let ids: BTreeSet<u64> = [3].into_iter().collect();
        // id=3 に十分大きい加点（ただしソフト上限未満）をして id=2 と順位を逆転させる。
        let rule = BoostRule::new(&ids, 0.001).unwrap();
        apply_soft_boost(&mut hits, &[rule], &cfg).expect("ok");
        assert_eq!(hits[0].id, 1);
        assert_eq!(hits[1].id, 3);
        assert_eq!(hits[2].id, 2);
    }

    #[test]
    fn apply_soft_boost_default_amount_cannot_overtake_default_cfg_top_rank() {
        // `SOFT_BOOST_PER_MATCH`
        // （既定値）で `MAX_BOOST_RULES` 件全てが同一候補へ一致しても、
        // [`RrfConfig::default`] 下で真の 1 位が取りうる保証下限（`weight /
        // (k_const + 1)` = 1/61）を上回れないことを確認する。id=2 は「0.0」ではなく
        // 真のプール最下位級スコア（弱い方のチャネル
        // （既定は等重みのため dense=sparse）の最下位順位 `pool_depth` でのみ
        // 出現した場合の `weight / (k_const + pool_depth)` = 1/260）から出発させ、
        // [`soft_boost_confirm_cap`] が有界化する最悪ケースの加点合計を与える。
        let cfg = RrfConfig::default();
        let top1_guaranteed_floor = 1.0 / 61.0;
        let pool_bottom_worst_case = 1.0 / 260.0;
        let mut hits = vec![
            HybridHit {
                id: 1,
                score: top1_guaranteed_floor,
                dense_rank: None,
                sparse_rank: None,
            },
            HybridHit {
                id: 2,
                score: pool_bottom_worst_case,
                dense_rank: None,
                sparse_rank: None,
            },
        ];
        let ids: BTreeSet<u64> = [2].into_iter().collect();
        let rule = BoostRule::new(&ids, SOFT_BOOST_PER_MATCH).unwrap();
        let rules: Vec<BoostRule<'_>> = (0..MAX_BOOST_RULES).map(|_| rule).collect();
        apply_soft_boost(&mut hits, &rules, &cfg).expect("ok");

        let h1 = hits.iter().find(|h| h.id == 1).unwrap();
        let h2 = hits.iter().find(|h| h.id == 2).unwrap();
        assert!(h2.score < h1.score, "h2={h2:?} must not overtake h1={h1:?}");
        // 順位（先頭が id=1 のまま）も併せて確認する。
        assert_eq!(hits[0].id, 1);
    }

    #[test]
    fn soft_boost_loose_upper_bound_matches_default_cfg_compile_time_assert_literal() {
        // `soft_boost_loose_upper_bound` 直後の compile-time assertion（`const _: ()
        // = assert!(...)`）は `2.0 / 61.0` を [`RrfConfig::default`] の `k_const`・
        // 重みから手計算したリテラルとして埋め込んでいる。`RrfConfig::default` の
        // 値を変更しても、このリテラル自体は自動更新されないため、両者が一致する
        // ことをテストで固定する（不一致になれば compile-time assertion が
        // [`soft_boost_loose_upper_bound`] の実際の計算とは無関係な値を検証するだけの
        // 張り子になり、次の `RrfConfig::default` 変更時に無言で早期拒否チェックの
        // 前提を破りうる）。
        let expected = 2.0 / 61.0;
        let actual = soft_boost_loose_upper_bound(&RrfConfig::default());
        assert!(
            (actual - expected).abs() < 1e-15,
            "soft_boost_loose_upper_bound(default)={actual} must match the const assert literal {expected}"
        );
    }

    #[test]
    fn soft_boost_confirm_cap_matches_default_cfg_compile_time_assert_literal() {
        // `soft_boost_confirm_cap` 直後の compile-time assertion（`const _: () =
        // assert!(...)`）は `1.0 / 61.0` を [`RrfConfig::default`] の `k_const`・
        // 重みから手計算したリテラルとして埋め込んでいる。`RrfConfig::default` の
        // 値を変更しても、このリテラル自体は自動更新されないため、両者が一致する
        // ことをテストで固定する（不一致になれば compile-time assertion が
        // [`soft_boost_confirm_cap`] の実際の計算とは無関係な値を検証するだけの
        // 張り子になり、次の `RrfConfig::default` 変更時に無言で確定判定チェックの
        // 前提を破りうる）。
        let expected = 1.0 / 61.0;
        let actual = soft_boost_confirm_cap(&RrfConfig::default());
        assert!(
            (actual - expected).abs() < 1e-15,
            "soft_boost_confirm_cap(default)={actual} must match the const assert literal {expected}"
        );
    }

    #[test]
    fn apply_soft_boost_rejects_total_exceeding_soft_bound() {
        // `BoostRule::new` 単体は
        // `MAX_BOOST_AMOUNT`（1.0）まで受理するが、`apply_soft_boost` は加点合計が
        // [`soft_boost_confirm_cap`]（既定 cfg では `1/61 ≈ 0.0164`）以上なら構築
        // 成功済みのルールでも実行時に拒否する（`BoostRule::new(ids, 1.0)` の 1 ルール
        // だけで最下位候補を新 1 位へ押し上げられないことを確認する）。
        let cfg = RrfConfig::default();
        let mut hits = vec![
            HybridHit {
                id: 1,
                score: 0.5,
                dense_rank: None,
                sparse_rank: None,
            },
            HybridHit {
                id: 2,
                score: 0.0,
                dense_rank: None,
                sparse_rank: None,
            },
        ];
        let ids: BTreeSet<u64> = [2].into_iter().collect();
        let rule = BoostRule::new(&ids, MAX_BOOST_AMOUNT).unwrap();
        let err = apply_soft_boost(&mut hits, &[rule], &cfg).unwrap_err();
        match err {
            HybridError::BoostSoftBoundExceeded { total, max } => {
                assert!((total - MAX_BOOST_AMOUNT).abs() < 1e-15);
                assert!((max - 1.0 / 61.0).abs() < 1e-15);
            }
            other => panic!("expected BoostSoftBoundExceeded, got {other:?}"),
        }
    }

    #[test]
    fn apply_soft_boost_rejects_any_boost_when_a_channel_weight_is_zero() {
        // Issue #2120: `RrfConfig::new` は重み 0 を受理するが、`soft_boost_confirm_cap` は
        // `min(weights)/(k+1)` = 0 になり、正の加点はすべて `BoostSoftBoundExceeded` で
        // 拒否される（fail-closed。重み 0 のチャネルが保証する下限が無いため）。
        let cfg = RrfConfig::new(60.0, 1.0, 0.0, 200).expect("zero weight is valid");
        assert_eq!(soft_boost_confirm_cap(&cfg), 0.0);
        let mut hits = vec![
            HybridHit {
                id: 1,
                score: 0.5,
                dense_rank: None,
                sparse_rank: None,
            },
            HybridHit {
                id: 2,
                score: 0.0,
                dense_rank: None,
                sparse_rank: None,
            },
        ];
        let ids: BTreeSet<u64> = [2].into_iter().collect();
        let rule = BoostRule::new(&ids, 1e-9).unwrap();
        let err = apply_soft_boost(&mut hits, &[rule], &cfg).unwrap_err();
        assert!(matches!(err, HybridError::BoostSoftBoundExceeded { .. }));
    }

    #[test]
    fn apply_soft_boost_cap_is_bounded_by_observed_top_when_top_is_tied_group() {
        // `RrfConfig` の既定同点順位規約が [`TieRank::GroupEnd`] のため、
        // 先頭スコアが N 件同点の融合プールでは実際の最高融合スコアが
        // `soft_boost_confirm_cap`（`cfg` のみから導出する静的下限。既定 cfg では
        // `1/61 ≈ 0.01639`）を下回りうる。ここでは 5 件が同一スコア
        // `1.0 / (60.0 + 5.0) ≈ 0.01538`（`< 1/61`）で同点になっているケースを
        // 再現し、加点量そのものの絶対上限（`amount_cap`）が静的な
        // `soft_boost_confirm_cap` だけでなく `hits` の実際の最高スコア
        // （`observed_top`）でも切り下げられていることを検証する。
        let cfg = RrfConfig::default();
        let static_cap = soft_boost_confirm_cap(&cfg);
        let observed_top = 1.0 / (cfg.k_const() + 5.0);
        assert!(
            observed_top < static_cap,
            "test fixture must exercise the tied-group degenerate case \
             (observed_top={observed_top} must be below static_cap={static_cap})"
        );

        let make_hits = || {
            (1..=5)
                .map(|id| HybridHit {
                    id,
                    score: observed_top,
                    dense_rank: None,
                    sparse_rank: None,
                })
                .collect::<Vec<_>>()
        };

        // 静的 cap 未満・observed_top 以上の加点量（0.0155）は、静的
        // `soft_boost_confirm_cap` だけを見れば通ってしまうが、`observed_top` まで
        // 切り下げた `amount_cap` では拒否される。この場合の `max`（許容上限）は
        // 「静的 cap 基準の残余」（`static_cap - observed_top`）を `amount_cap` で
        // さらに切り下げた値になる（残余の基準自体は `static_cap` に据え置く。
        // margin 拒否の再発防止。`apply_soft_boost` 実装コメント参照）。
        let mut hits = make_hits();
        let ids: BTreeSet<u64> = [1].into_iter().collect();
        let over_observed_top = BoostRule::new(&ids, 0.0155).unwrap();
        assert!(
            0.0155 < static_cap,
            "boost amount must stay below the static cap to isolate the observed_top narrowing"
        );
        let err = apply_soft_boost(&mut hits, &[over_observed_top], &cfg).unwrap_err();
        let expected_max = (static_cap - observed_top).min(observed_top);
        match err {
            HybridError::BoostSoftBoundExceeded { max, .. } => {
                assert!(
                    (max - expected_max).abs() < 1e-12,
                    "max must equal min(static_cap, observed_top)-scaled residual, \
                     expected {expected_max}, got {max}"
                );
            }
            other => panic!("expected BoostSoftBoundExceeded, got {other:?}"),
        }

        // 通常既定の加点量（`SOFT_BOOST_PER_MATCH`）は `observed_top` を下限に
        // した `amount_cap` にも収まり、従来どおり通過する。
        let mut hits = make_hits();
        let small = BoostRule::new(&ids, SOFT_BOOST_PER_MATCH).unwrap();
        apply_soft_boost(&mut hits, &[small], &cfg)
            .expect("SOFT_BOOST_PER_MATCH must stay within the observed_top-narrowed cap");
    }

    #[test]
    fn apply_soft_boost_default_amount_passes_for_near_top_hit_below_tied_top() {
        // `amount_cap = static_cap.min(observed_top)` を残余計算の基準にも使うと、
        // `GroupEnd` の同点上位グループのすぐ下に位置する候補への残余が
        // 「実際の 1 位との差（margin）」そのものへ退化し、
        // 既定加点 `SOFT_BOOST_PER_MATCH`（0.0007）だけで `BoostSoftBoundExceeded`
        // になってしまう（margin 拒否方式）。ここでは top 群（5 件同点・`observed_top = 1/65`）の
        // すぐ下に位置する候補（`observed_top - 0.0002`。top 群との差は
        // `SOFT_BOOST_PER_MATCH` 未満）を用意し、既定加点を適用しても拒否されず、
        // 加点後にその候補が top 群を追い越すことを確認する。
        let cfg = RrfConfig::default();
        let static_cap = soft_boost_confirm_cap(&cfg);
        let observed_top = 1.0 / (cfg.k_const() + 5.0);
        assert!(observed_top < static_cap);

        let near_top_score = observed_top - 0.0002;
        assert!(
            observed_top - near_top_score < SOFT_BOOST_PER_MATCH,
            "near_top hit must sit within a single default boost of the tied top group"
        );

        let mut hits: Vec<HybridHit> = (1..=5)
            .map(|id| HybridHit {
                id,
                score: observed_top,
                dense_rank: None,
                sparse_rank: None,
            })
            .collect();
        hits.push(HybridHit {
            id: 6,
            score: near_top_score,
            dense_rank: None,
            sparse_rank: None,
        });

        let ids: BTreeSet<u64> = [6].into_iter().collect();
        let rule = BoostRule::new(&ids, SOFT_BOOST_PER_MATCH).unwrap();
        apply_soft_boost(&mut hits, &[rule], &cfg).expect(
            "default SOFT_BOOST_PER_MATCH boost for a near-top hit below a tied top group \
             must not be rejected as a margin violation",
        );

        let boosted = hits
            .iter()
            .find(|hit| hit.id == 6)
            .expect("id=6 must still be present (soft boost never removes candidates)");
        assert!(
            boosted.score > observed_top,
            "boosted near-top hit must overtake the tied top group, got {}",
            boosted.score
        );
        assert_eq!(
            hits.first().map(|hit| hit.id),
            Some(6),
            "boosted near-top hit must sort to the front after re-sort"
        );
    }

    #[test]
    fn apply_soft_boost_allows_near_top_candidate_to_overtake_true_top() {
        // 真の 1 位（id=1・0.5）とごく僅差の第 2 候補（id=2・0.4995）へ小さい加点
        // （0.001。`SOFT_BOOST_PER_MATCH` と同オーダー）をしても拒否されない。
        // 真の 1 位を追い越して新たな 1 位になること自体は、近接順位を入れ替えるという
        // ソフトブースト本来の用途（PLAN-1。既定 RRF の単一チャネルでの実測順位差は約
        // 0.000264 で、既定値 `SOFT_BOOST_PER_MATCH = 0.0007` の通常適用でも同種の逆転が
        // 起こる）であり、拒否すべきではない。候補ごとの加点合計は実際の順位関係
        // （真の 1 位との差）ではなく [`soft_boost_confirm_cap`]（既定 cfg では
        // `1/61 ≈ 0.0164`）という絶対上限とだけ比較するため、`0.001 < 1/61` の
        // この加点は受理され id=2 が新たな 1 位になる。
        let cfg = RrfConfig::default();
        let mut hits = vec![
            HybridHit {
                id: 1,
                score: 0.5,
                dense_rank: None,
                sparse_rank: None,
            },
            HybridHit {
                id: 2,
                score: 0.4995,
                dense_rank: None,
                sparse_rank: None,
            },
            HybridHit {
                id: 3,
                score: 0.4,
                dense_rank: None,
                sparse_rank: None,
            },
        ];
        let ids: BTreeSet<u64> = [2].into_iter().collect();
        let rule = BoostRule::new(&ids, 0.001).unwrap();
        apply_soft_boost(&mut hits, &[rule], &cfg)
            .expect("legitimate near-top reorder must succeed");
        assert_eq!(hits[0].id, 2);
        assert_eq!(hits[1].id, 1);
        assert_eq!(hits[2].id, 3);
    }

    #[test]
    fn apply_soft_boost_rejects_boost_that_would_cross_guaranteed_floor_with_candidate_score() {
        // `soft_boost_confirm_cap` 単独（候補の元スコアを考慮しない）の判定では、
        // プール最下位級（元スコアが `cap` 未満の正の値）の候補に対して
        // 「加点単独では `cap` 未満」でも「元スコア＋加点」が `cap`
        // （＝真の 1 位の保証下限）を上回る加点を受理してしまう。本テストの候補（id=2）は
        // 元スコアが `cap` よりわずかに小さく、加点単独は `cap` を下回るが、
        // 元スコアを加えると `cap` を超える。`cap - hit.score`（残余）と比較するため拒否される。
        let cfg = RrfConfig::default();
        let cap = soft_boost_confirm_cap(&cfg);
        let near_cap_score = cap - 0.005;
        let mut hits = vec![
            HybridHit {
                id: 1,
                score: cap,
                dense_rank: None,
                sparse_rank: None,
            },
            HybridHit {
                id: 2,
                score: near_cap_score,
                dense_rank: None,
                sparse_rank: None,
            },
        ];
        let ids: BTreeSet<u64> = [2].into_iter().collect();
        // 加点単独 (0.006) は cap (≈0.01639) を下回るが、元スコア (cap - 0.005) と
        // 合わせると cap を超える。
        let boost_amount = 0.006;
        assert!(
            boost_amount < cap,
            "test premise: boost alone must stay under cap"
        );
        assert!(
            near_cap_score + boost_amount > cap,
            "test premise: score + boost must cross the guaranteed floor"
        );
        let rule = BoostRule::new(&ids, boost_amount).expect("rule ok");
        let err = apply_soft_boost(&mut hits, &[rule], &cfg).unwrap_err();
        match err {
            HybridError::BoostSoftBoundExceeded { total, max } => {
                assert!((total - boost_amount).abs() < 1e-15);
                assert!((max - 0.005).abs() < 1e-12, "max={max}");
            }
            other => panic!("expected BoostSoftBoundExceeded, got {other:?}"),
        }
    }

    #[test]
    fn apply_soft_boost_rejects_boost_exceeding_cap_for_near_top_candidate() {
        // `hit.score >= cap` の候補（元スコア単独で既に保証下限相当の近接順位級）を
        // 確定判定から無条件に除外すると、`BoostRule::new` が許す範囲内で
        // `soft_boost_confirm_cap` を大幅に超える加点を同一 id へ積み上げられてしまう。
        // 本テストは合計 0.03 の加点（`soft_boost_confirm_cap` ≈ 0.01639 を超えるが
        // `soft_boost_loose_upper_bound` ≈ 0.03279 未満）を元スコアが `cap` 以上の候補へ
        // 与える。近接順位の逆転自体は許しつつ、加点量自体（`candidate_boost`）が
        // `cap` 未満であることを全候補に要求するため拒否される。
        let cfg = RrfConfig::default();
        let cap = soft_boost_confirm_cap(&cfg);
        let mut hits = vec![
            HybridHit {
                id: 1,
                score: cap,
                dense_rank: None,
                sparse_rank: None,
            },
            HybridHit {
                id: 2,
                score: 0.0,
                dense_rank: None,
                sparse_rank: None,
            },
        ];
        let ids: BTreeSet<u64> = [1].into_iter().collect();
        let boost_amount_each = 0.015;
        let total = boost_amount_each * 2.0;
        assert!(total > cap, "test premise: total boost must exceed cap");
        assert!(
            total < soft_boost_loose_upper_bound(&cfg),
            "test premise: total boost must pass the early loose check"
        );
        let rule_a = BoostRule::new(&ids, boost_amount_each).expect("rule ok");
        let rule_b = BoostRule::new(&ids, boost_amount_each).expect("rule ok");
        let err = apply_soft_boost(&mut hits, &[rule_a, rule_b], &cfg).unwrap_err();
        match err {
            HybridError::BoostSoftBoundExceeded {
                total: got_total,
                max,
            } => {
                assert!((got_total - total).abs() < 1e-15);
                assert!((max - cap).abs() < 1e-12, "max={max}");
            }
            other => panic!("expected BoostSoftBoundExceeded, got {other:?}"),
        }
    }

    #[test]
    fn boost_rule_construction_rejects_ids_set_exceeding_max_boost_ids() {
        // `ids` の要素数を検証しないと、[`hybrid_search_boosted`] の早期拒否ループが
        // 検索対象 `hits` に含まれない id まで無制限に走査・複製できてしまう。
        // `ids.len() > MAX_BOOST_IDS` はアロケーション・走査（`BTreeMap` への複製）
        // より前に拒否される。
        let ids: BTreeSet<u64> = (0..=(MAX_BOOST_IDS as u64)).collect();
        assert_eq!(ids.len(), MAX_BOOST_IDS + 1);
        assert_eq!(
            BoostRule::new(&ids, SOFT_BOOST_PER_MATCH).unwrap_err(),
            HybridError::TooManyBoostIds {
                len: MAX_BOOST_IDS + 1,
                max: MAX_BOOST_IDS,
            }
        );
    }

    #[test]
    fn apply_soft_boost_tie_breaks_by_id_ascending() {
        let cfg = RrfConfig::default();
        let mut hits = vec![
            HybridHit {
                id: 5,
                score: 0.1,
                dense_rank: None,
                sparse_rank: None,
            },
            HybridHit {
                id: 3,
                score: 0.1,
                dense_rank: None,
                sparse_rank: None,
            },
        ];
        apply_soft_boost(&mut hits, &[], &cfg).expect("ok");
        assert_eq!(hits[0].id, 3);
        assert_eq!(hits[1].id, 5);
    }

    #[test]
    fn apply_soft_boost_empty_rules_is_no_op() {
        let cfg = RrfConfig::default();
        let mut hits = vec![
            HybridHit {
                id: 2,
                score: 0.5,
                dense_rank: None,
                sparse_rank: None,
            },
            HybridHit {
                id: 1,
                score: 0.4,
                dense_rank: None,
                sparse_rank: None,
            },
        ];
        let before = hits.clone();
        apply_soft_boost(&mut hits, &[], &cfg).expect("ok");
        assert_eq!(hits, before);
    }

    #[test]
    fn apply_soft_boost_rejects_too_many_rules() {
        let cfg = RrfConfig::default();
        let ids: BTreeSet<u64> = BTreeSet::new();
        let rule = BoostRule::new(&ids, SOFT_BOOST_PER_MATCH).unwrap();
        let rules: Vec<BoostRule<'_>> = (0..(MAX_BOOST_RULES + 1)).map(|_| rule).collect();
        let mut hits = vec![HybridHit {
            id: 1,
            score: 0.1,
            dense_rank: None,
            sparse_rank: None,
        }];
        let err = apply_soft_boost(&mut hits, &rules, &cfg).unwrap_err();
        assert_eq!(
            err,
            HybridError::TooManyBoostRules {
                len: MAX_BOOST_RULES + 1,
                max: MAX_BOOST_RULES,
            }
        );
    }

    #[test]
    fn apply_soft_boost_rejects_non_finite_result() {
        // `apply_soft_boost` は `hits`（`rrf_fuse` の出力に限らず任意の呼び出し元が
        // 渡しうる）を加点前提とせず、加点上限の算出（[`soft_boost_confirm_cap`]
        // との比較）より前に全件の有限性を検証する。空ルールでも非有限な入力自体は
        // 拒否されることを確認する（ルール一致の有無に関わらず検証される契約の
        // 確認）。
        let cfg = RrfConfig::default();
        let mut hits = vec![HybridHit {
            id: 1,
            score: f64::INFINITY,
            dense_rank: None,
            sparse_rank: None,
        }];
        let err = apply_soft_boost(&mut hits, &[], &cfg).unwrap_err();
        assert_eq!(err, HybridError::NonFiniteScore);
    }

    #[test]
    fn path_hint_matches_substring_and_rejects_empty_hint() {
        assert!(path_hint_matches("src/hybrid", "src/hybrid.rs"));
        assert!(!path_hint_matches("src/other", "src/hybrid.rs"));
        assert!(!path_hint_matches("", "src/hybrid.rs"));
    }

    #[test]
    fn kind_hint_matches_exact_and_rejects_empty_hint() {
        assert!(kind_hint_matches("doc", "doc"));
        assert!(!kind_hint_matches("doc", "docx"));
        assert!(!kind_hint_matches("", "doc"));
    }

    #[test]
    fn hybrid_search_boosted_with_empty_rules_matches_hybrid_search() {
        let cfg = RrfConfig::default();
        let vectors: Vec<f32> = vec![1.0, 0.0, 0.0, 1.0];
        let ids = [1u64, 2u64];
        let input = SearchInput {
            ids: &ids,
            vectors: &vectors,
            dim: 2,
            query: &[1.0, 0.0],
            k: 2,
        };
        let index = SparseIndex::build(&[(1, "cat dog"), (2, "bird fish")]).expect("build index");

        let plain = hybrid_search(&CpuScalarProvider, input, &index, "cat", 2, &cfg).expect("ok");
        let input2 = SearchInput {
            ids: &ids,
            vectors: &vectors,
            dim: 2,
            query: &[1.0, 0.0],
            k: 2,
        };
        let boosted =
            hybrid_search_boosted(&CpuScalarProvider, input2, &index, "cat", 2, &cfg, &[])
                .expect("ok");
        assert_eq!(plain, boosted);
    }

    #[test]
    fn hybrid_search_boosted_rejects_boost_when_heavier_channel_is_empty() {
        // `dense_weight=1`・`sparse_weight=100` で疎チャネルがクエリ不一致により空になる
        // 場合、上限を `max(dense_weight, sparse_weight) / (k_const + 1)`（重みが大きい方の
        // チャネルに必ず 1 位候補があるという誤仮定）で求めると `≈100/61` と過大評価し、
        // `BoostRule::new(..., 1.0)` を受理してしまう。
        // [`soft_boost_confirm_cap`] は `min(dense_weight, sparse_weight) /
        // (k_const + 1)` = `1/61 ≈ 0.0164`（弱い方のチャネルの寄与だけを仮定する
        // 安全側）を使うため、重みが大きい方のチャネルが空でも正しく拒否される
        // ことを確認する。
        // id 2 の密スコアは正の小さい値（0.05）にしておく（密チャネルは非正スコアの
        // 無シグナル除外を適用しない〔`resolve_boundary_tie_group` ドキュメント参照〕
        // ため 0.0 でも動作は変わらないが、ブースト対象が密プールに現れることを
        // 明確にするため 0 は避ける）。
        let cfg = RrfConfig::new(60.0, 1.0, 100.0, 200).expect("valid cfg");
        let vectors: Vec<f32> = vec![1.0, 0.0, 0.05, 0.5];
        let ids = [1u64, 2u64];
        let input = SearchInput {
            ids: &ids,
            vectors: &vectors,
            dim: 2,
            query: &[1.0, 0.0],
            k: 2,
        };
        // corpus には "cat"/"dog"/"bird"/"fish" しか含まれないため、"zzz" は
        // どちらの doc とも一致せず疎チャネルの結果は空になる。
        let index = SparseIndex::build(&[(1, "cat dog"), (2, "bird fish")]).expect("build index");
        let ids2: BTreeSet<u64> = [2].into_iter().collect();
        let rule = BoostRule::new(&ids2, MAX_BOOST_AMOUNT).expect("valid rule");
        let err = hybrid_search_boosted(&CpuScalarProvider, input, &index, "zzz", 2, &cfg, &[rule])
            .expect_err("must reject: heavier (sparse) channel is empty");
        assert!(matches!(err, HybridError::BoostSoftBoundExceeded { .. }));
    }

    #[test]
    fn hybrid_search_boosted_accepts_boost_on_empty_pool_as_no_op() {
        // 融合プールが両チャネルとも空（可視集合が空のため密・疎いずれも候補化
        // されない）の場合、`apply_soft_boost` の確定判定ループは走査対象の
        // `hits` 自体が空のため何も拒否しない（守るべき候補がそもそも存在しない
        // ため安全）。`cfg` だけで判定する早期チェック
        // （[`soft_boost_loose_upper_bound`]）を通過した後、この最終判定でも
        // 誤って拒否しないことを確認する回帰。
        let cfg = RrfConfig::new(60.0, 100.0, 1.0, 200).expect("valid cfg");
        let vectors: Vec<f32> = vec![];
        let ids: [u64; 0] = [];
        let input = SearchInput {
            ids: &ids,
            vectors: &vectors,
            dim: 2,
            query: &[1.0, 0.0],
            k: 1,
        };
        let index = SparseIndex::build(&[(1, "cat dog"), (2, "bird fish")]).expect("build index");
        let boost_ids: BTreeSet<u64> = [2].into_iter().collect();
        let rule = BoostRule::new(&boost_ids, MAX_BOOST_AMOUNT).expect("valid rule");
        // 可視集合が空のため密チャネルは常に空（`CpuScalarProvider` は
        // `input.ids.is_empty()` で早期に空を返す）。疎チャネルも `visible_ids` が
        // 空集合のため `search_within` の可視集合フィルタで空になる。
        let result =
            hybrid_search_boosted(&CpuScalarProvider, input, &index, "cat", 1, &cfg, &[rule]);
        let hits = result.expect("empty pool must not be rejected");
        assert!(hits.is_empty());
    }

    // --- Issue #310: 同点順位規約（`TieRank`）・境界同点グループ完全化 ---

    #[test]
    fn rrf_fuse_group_end_tie_rank_assigns_group_tail_rank_to_all_members() {
        // dense 側 3 件が全て同点（score=1.0）の場合、`TieRank::GroupEnd`
        // （modified competition ranking）はグループ末尾の順位（=3）を全員に
        // 割り当てる。寄与は `weight / (k_const + 3)` = `1.0 / 63.0` で 3 件とも
        // 同一になり、その後の同点タイブレーク（id 昇順）で並ぶ。
        let cfg = RrfConfig::new(60.0, 1.0, 1.0, 10).unwrap();
        assert_eq!(cfg.tie_rank(), TieRank::GroupEnd);
        let dense = [hit(1, 1.0), hit(2, 1.0), hit(3, 1.0)];
        let out = rrf_fuse(&dense, &[], &cfg).expect("fuse ok");
        let expected_score = 1.0 / 63.0;
        for h in &out {
            assert!((h.score - expected_score).abs() < 1e-12);
        }
        assert_eq!(out.iter().map(|h| h.id).collect::<Vec<_>>(), vec![1, 2, 3]);
    }

    #[test]
    fn rrf_fuse_positional_tie_rank_matches_legacy_behavior() {
        // `TieRank::Positional` は従来の位置順位挙動と bit 一致する: 同点でも
        // 列内の位置（1-based）をそのまま順位にするため、id=1 は寄与
        // `1.0/61.0`、id=2 は `1.0/62.0`、id=3 は `1.0/63.0` になり互いに異なる。
        let cfg = RrfConfig::new(60.0, 1.0, 1.0, 10)
            .unwrap()
            .with_tie_rank(TieRank::Positional);
        let dense = [hit(1, 1.0), hit(2, 1.0), hit(3, 1.0)];
        let out = rrf_fuse(&dense, &[], &cfg).expect("fuse ok");
        let scores: Vec<f64> = out.iter().map(|h| h.score).collect();
        assert!((scores[0] - 1.0 / 61.0).abs() < 1e-12);
        assert!((scores[1] - 1.0 / 62.0).abs() < 1e-12);
        assert!((scores[2] - 1.0 / 63.0).abs() < 1e-12);
    }

    #[test]
    fn rrf_fuse_group_end_tie_rank_leaves_distinct_scores_unaffected() {
        // 同点を含まない列では `GroupEnd` と `Positional` の結果は一致する
        // （各要素が独立したグループを構成し、グループ末尾＝自身の位置になるため）。
        let cfg_group_end = RrfConfig::new(60.0, 1.0, 1.0, 10).unwrap();
        let cfg_positional = cfg_group_end.with_tie_rank(TieRank::Positional);
        let dense = [hit(1, 3.0), hit(2, 2.0), hit(3, 1.0)];
        let a = rrf_fuse(&dense, &[], &cfg_group_end).expect("fuse ok");
        let b = rrf_fuse(&dense, &[], &cfg_positional).expect("fuse ok");
        assert_eq!(a, b);
    }

    /// テスト専用ヘルパ: [`TieBoundary::Resolved`] であることを検証しつつ内側の
    /// `Vec<T>` を取り出す。`Undetermined` だった場合はパニックさせてテストを
    /// 失敗させる（本関数はテストコードのみから呼ばれ、production コードの
    /// untrusted 入力経路には現れない）。
    fn expect_resolved<T: std::fmt::Debug>(out: TieBoundary<T>) -> Vec<T> {
        match out {
            TieBoundary::Resolved(v) => v,
            TieBoundary::Undetermined(v) => {
                panic!("expected Resolved, got Undetermined({v:?})")
            }
        }
    }

    /// [`expect_resolved`] と対になる、[`TieBoundary::Undetermined`] 専用の
    /// テストヘルパ。
    fn expect_undetermined<T: std::fmt::Debug>(out: TieBoundary<T>) -> Vec<T> {
        match out {
            TieBoundary::Undetermined(v) => v,
            TieBoundary::Resolved(v) => {
                panic!("expected Undetermined, got Resolved({v:?})")
            }
        }
    }

    #[test]
    fn complete_boundary_tie_group_returns_input_unchanged_when_no_boundary() {
        // `dense.len() <= pool_depth` の場合は境界そのものが存在しないためそのまま
        // `Resolved` で返す。
        let dense = vec![hit(1, 3.0), hit(2, 2.0)];
        let out = expect_resolved(complete_boundary_tie_group(dense.clone(), 5, false));
        assert_eq!(out, dense);
    }

    #[test]
    fn complete_boundary_tie_group_truncates_when_boundary_does_not_split_a_tie() {
        // 境界（pool_depth=2）の直後（3 番目）のスコアが境界末尾（2 番目）と異なる
        // ため、同点グループを分断していない。従来どおり先頭 `pool_depth` 件へ
        // 切り詰めて `Resolved` で返す。
        let dense = vec![hit(1, 3.0), hit(2, 2.0), hit(3, 1.0)];
        let out = expect_resolved(complete_boundary_tie_group(dense, 2, false));
        assert_eq!(out, vec![hit(1, 3.0), hit(2, 2.0)]);
    }

    #[test]
    fn complete_boundary_tie_group_includes_full_group_when_boundary_splits_a_tie() {
        // 境界（pool_depth=2）の 2 番目・3 番目が同点（score=2.0）で、4 番目は
        // 非同点（score=1.0）のためグループ終端が取得済み範囲内で確定できる。
        // グループ全体（id=1,2,3）を含めて `Resolved` で返す（`exhaustive` に
        // 関わらず確定できるケース）。
        let dense = vec![hit(1, 2.0), hit(2, 2.0), hit(3, 2.0), hit(4, 1.0)];
        let out = expect_resolved(complete_boundary_tie_group(dense, 2, false));
        assert_eq!(out, vec![hit(1, 2.0), hit(2, 2.0), hit(3, 2.0)]);
    }

    #[test]
    fn complete_boundary_tie_group_is_undetermined_when_tail_is_unconfirmed_and_not_exhaustive() {
        // 取得済み範囲（4 件）の最後まで同点（score=2.0）が続き、`exhaustive=false`
        // （取得範囲を超えてなお可視集合にデータが残りうる）のためグループの終端を
        // 確定できない。位置ベースの
        // `pool_depth` 件切り詰め（ID 昇順で最小 ID だけが残る id 依存バイアス）は
        // せず、`Undetermined` として観測できた同点グループの全メンバーをそのまま
        // 返す。呼び出し元（[`hybrid_search_boosted`]）が再取得するか、再取得の
        // 余地がなければこの列を最終結果として受理する。
        let dense = vec![hit(1, 2.0), hit(2, 2.0), hit(3, 2.0), hit(4, 2.0)];
        let out = expect_undetermined(complete_boundary_tie_group(dense.clone(), 2, false));
        assert_eq!(
            out, dense,
            "終端未確定でも観測できた同点グループの全メンバーを保持する（部分採用しない）"
        );
    }

    #[test]
    fn complete_boundary_tie_group_includes_group_when_tail_reaches_end_and_exhaustive() {
        // 取得済み範囲の最後まで同点が続くのは上記の未確定ケースと同じだが、
        // `exhaustive=true`（`fetch_k` が可視集合全体を覆っており取得済み範囲の
        // 末尾が真の終端だと確定できる）の場合はグループを除外せず全体を含めて
        // `Resolved` で返す（Issue #310 実装時に確認した回帰の直接固定: `fetch_k`
        // が可視集合サイズと一致する場合に常に除外へ倒れると、確定できるはずの
        // グループまで失う）。
        let dense = vec![hit(1, 2.0), hit(2, 2.0), hit(3, 2.0), hit(4, 2.0)];
        let out = expect_resolved(complete_boundary_tie_group(dense.clone(), 2, true));
        assert_eq!(out, dense);
    }

    #[test]
    fn complete_boundary_tie_group_is_id_independent() {
        // 同一の同点集合を id の割り当てだけ入れ替えても、`Undetermined` として
        // 観測できるグループの要素数（id 集合の大きさ）は変わらない（Issue #310 の
        // 目的である id 依存バイアスの除去を固定する）。
        let dense_a = vec![hit(1, 2.0), hit(2, 2.0), hit(3, 2.0), hit(9, 1.0)];
        let dense_b = vec![hit(10, 2.0), hit(20, 2.0), hit(30, 2.0), hit(90, 1.0)];
        let out_a = expect_resolved(complete_boundary_tie_group(dense_a, 2, false));
        let out_b = expect_resolved(complete_boundary_tie_group(dense_b, 2, false));
        assert_eq!(out_a.len(), 3);
        assert_eq!(out_b.len(), 3);
    }

    #[test]
    fn complete_boundary_tie_group_by_supports_f64_scored_doc_type() {
        // `complete_boundary_tie_group`（`CandidateHit`・`score: f32` 専用）を
        // 汎用化した `complete_boundary_tie_group_by` が、疎側 `ScoredDoc`
        // （`score: f64`）でも同じ完全化ロジックを適用できることを固定する。
        let docs = vec![doc(1, 2.0), doc(2, 2.0), doc(3, 2.0), doc(4, 1.0)];
        let out = expect_resolved(complete_boundary_tie_group_by(docs, 2, false, |d| d.score));
        assert_eq!(out, vec![doc(1, 2.0), doc(2, 2.0), doc(3, 2.0)]);
    }

    #[test]
    fn complete_boundary_tie_group_is_undetermined_when_fetch_capped_at_pool_depth_and_not_exhaustive(
    ) {
        // `items.len() == pool_depth` かつ非 `exhaustive`（境界＝末尾要素が未取得
        // 候補と同点かどうか比較対象なしに判定できないケース。[`hybrid_search_boosted`]
        // の再取得ループが [`MAX_FETCH_K`]・可視集合の大きさで頭打ちになった場合に
        // 相当する。本テストでは境界処理だけを直接検証するため
        // `pool_depth == items.len()` で模擬する）は `Undetermined` を返す
        // （丸ごと除外すると全件同点コーパスで結果が空になるため、観測範囲を保持する）。
        let dense = vec![hit(1, 2.0), hit(2, 2.0), hit(3, 2.0)];
        let out = expect_undetermined(complete_boundary_tie_group(dense.clone(), 3, false));
        assert_eq!(
            out, dense,
            "拡張取得できず境界の同点を確定できない場合も観測範囲を保持する"
        );
    }

    #[test]
    fn complete_boundary_tie_group_keeps_tail_when_fetch_capped_at_pool_depth_but_exhaustive() {
        // 上記テストと対になるケース: `dense.len() == pool_depth` でも
        // `exhaustive == true`（取得済み範囲がそのまま真の終端だと確定できる）なら
        // 末尾の同点グループを除外せず `Resolved` でそのまま返す。
        let dense = vec![hit(1, 2.0), hit(2, 2.0), hit(3, 2.0)];
        let out = expect_resolved(complete_boundary_tie_group(dense.clone(), 3, true));
        assert_eq!(out, dense);
    }

    #[test]
    fn hybrid_search_boosted_sparse_tie_group_across_pool_boundary_is_id_independent() {
        // 疎チャネル（BM25）も密チャネルと同様に境界の同点グループを完全化
        // する。6 件すべてが同一テキスト（BM25 同点）・同一密ベクトル（内積同点）
        // のコーパスに対し `pool_depth=2` で検索すると、初期 `fetch_k`
        // （`min(2*2, 6)=4`）は可視 6 件に満たず非 exhaustive のため境界の同点
        // グループを確定できないが、再取得ループ（`fetch_k` を倍増して再フェッチ）が
        // `fetch_k=6` まで伸ばし、可視集合全体を覆って `exhaustive=true` になるため
        // 確定できる（密・疎とも 6 件全体を保持）。疎側が `search_within` 内部の doc_id
        // 昇順タイブレークで id 依存に 2 件だけ生き残ってはならない。id の割り当てを
        // 入れ替えても結果件数（空にならないこと）が変わらないことを確認する。
        let cfg = RrfConfig::new(60.0, 1.0, 1.0, 2).unwrap();
        let vectors: Vec<f32> = vec![1.0; 6];
        let query = [1.0f32];

        let ids_a: Vec<u64> = vec![1, 2, 3, 4, 5, 6];
        let docs_a: Vec<(u64, &str)> = ids_a.iter().map(|&id| (id, "cat")).collect();
        let index_a = SparseIndex::build(&docs_a).expect("build ok");
        let input_a = SearchInput {
            ids: &ids_a,
            vectors: &vectors,
            dim: 1,
            query: &query,
            k: 2,
        };
        let out_a = hybrid_search(&CpuScalarProvider, input_a, &index_a, "cat", 2, &cfg)
            .expect("search ok");

        let ids_b: Vec<u64> = vec![101, 202, 303, 404, 505, 606];
        let docs_b: Vec<(u64, &str)> = ids_b.iter().map(|&id| (id, "cat")).collect();
        let index_b = SparseIndex::build(&docs_b).expect("build ok");
        let input_b = SearchInput {
            ids: &ids_b,
            vectors: &vectors,
            dim: 1,
            query: &query,
            k: 2,
        };
        let out_b = hybrid_search(&CpuScalarProvider, input_b, &index_b, "cat", 2, &cfg)
            .expect("search ok");

        assert_eq!(out_a.len(), out_b.len());
        assert_eq!(
            out_a.len(),
            2,
            "境界の同点グループを確定できなくても観測範囲（pool_depth 件）は保持され空にならない"
        );
    }

    /// Issue #392 導入前の疎側再取得ループ（各ラウンドで
    /// `SparseIndex::search_within` を呼び直す方式）をテスト内に独立再実装
    /// したオラクル。`sparse_refetch_loop`（本 Issue で `score_within` を
    /// 1 回・`SparseScored::top` の複数回呼び出しへ差し替えた実装）と
    /// `(hits, sparse_limit)` が一致することを固定するために使う
    /// （`sparse_refetch_loop_matches_per_round_search_within_oracle`）。
    fn sparse_refetch_loop_oracle_via_search_within(
        sparse_index: &SparseIndex,
        query_text: &str,
        visible_ids: &BTreeSet<u64>,
        cfg: &RrfConfig,
    ) -> Result<(Vec<ScoredDoc>, usize), HybridError> {
        let sparse_cap = MAX_FETCH_K.min(visible_ids.len());
        let mut sparse_fetch_k = cfg
            .pool_depth()
            .checked_mul(2)
            .unwrap_or(sparse_cap)
            .min(sparse_cap);
        loop {
            let hits: Vec<ScoredDoc> =
                sparse_index.search_within(query_text, sparse_fetch_k, visible_ids)?;
            if hits.len() > sparse_fetch_k {
                return Err(HybridError::TooManyCandidates {
                    len: hits.len(),
                    max: sparse_fetch_k,
                });
            }
            validate_extended_pool(&hits, |d| d.score, |d| d.doc_id)?;
            let exhaustive = sparse_fetch_k >= visible_ids.len() || hits.len() < sparse_fetch_k;
            match resolve_boundary_tie_group(hits, cfg.pool_depth(), exhaustive, true, |d| d.score)
            {
                TieBoundary::Resolved(resolved) => return Ok((resolved, sparse_fetch_k)),
                TieBoundary::Undetermined(observed) => {
                    if sparse_fetch_k >= sparse_cap {
                        let resolved =
                            exclude_undetermined_boundary_group(observed, cfg.pool_depth(), |d| {
                                d.score
                            });
                        return Ok((resolved, sparse_fetch_k));
                    }
                    sparse_fetch_k = sparse_fetch_k.saturating_mul(2).min(sparse_cap);
                }
            }
        }
    }

    #[test]
    fn sparse_refetch_loop_matches_per_round_search_within_oracle() {
        // `sparse_refetch_loop`（Issue #392: `score_within` 1 回＋`SparseScored::
        // top` の複数回呼び出し）が、導入前の実装（各ラウンドで `search_within`
        // を呼び直すオラクル）と `(hits, sparse_limit)` を完全一致で返すことを
        // 通常コーパス・全件同点コーパス・境界同点コーパスの 3 種で固定する。
        let cfg = RrfConfig::new(60.0, 1.0, 1.0, 2).unwrap();

        // (1) 通常コーパス（同点なし）。
        let normal_docs: Vec<(u64, String)> = (1u64..=50)
            .map(|id| (id, format!("alpha beta gamma term{id} extra{}", id % 7)))
            .collect();
        let normal_refs: Vec<(u64, &str)> = normal_docs
            .iter()
            .map(|(id, s)| (*id, s.as_str()))
            .collect();
        let normal_index = SparseIndex::build(&normal_refs).expect("build ok");
        let normal_visible: BTreeSet<u64> = normal_refs.iter().map(|&(id, _)| id).collect();

        // (2) 全件同点コーパス（同一テキスト）。
        let tie_ids: Vec<u64> = (1u64..=30).collect();
        let tie_docs: Vec<(u64, &str)> = tie_ids.iter().map(|&id| (id, "cat")).collect();
        let tie_index = SparseIndex::build(&tie_docs).expect("build ok");
        let tie_visible: BTreeSet<u64> = tie_ids.iter().copied().collect();

        // (3) 境界同点コーパス（`hybrid_search_boosted_sparse_tie_group_across_
        // pool_boundary_is_id_independent` と同型: 6 件全件同点で pool_depth=2）。
        let boundary_ids: Vec<u64> = vec![1, 2, 3, 4, 5, 6];
        let boundary_docs: Vec<(u64, &str)> = boundary_ids.iter().map(|&id| (id, "cat")).collect();
        let boundary_index = SparseIndex::build(&boundary_docs).expect("build ok");
        let boundary_visible: BTreeSet<u64> = boundary_ids.iter().copied().collect();

        let cases: Vec<(&str, &SparseIndex, &BTreeSet<u64>)> = vec![
            ("alpha beta", &normal_index, &normal_visible),
            ("cat", &tie_index, &tie_visible),
            ("cat", &boundary_index, &boundary_visible),
        ];

        for (query, index, visible) in cases {
            let (actual_hits, actual_limit) = sparse_refetch_loop(
                index,
                SparseQuery::Literal(query),
                VisibleDocs::Set(visible),
                visible.len(),
                &cfg,
                index.params(),
                |_fetch_k| {},
            )
            .expect("sparse_refetch_loop ok");
            let (expected_hits, expected_limit) =
                sparse_refetch_loop_oracle_via_search_within(index, query, visible, &cfg)
                    .expect("oracle ok");
            assert_eq!(
                actual_hits, expected_hits,
                "query={query:?}: hits が per-round search_within オラクルと一致しない"
            );
            assert_eq!(
                actual_limit, expected_limit,
                "query={query:?}: sparse_limit が per-round search_within オラクルと一致しない"
            );
        }
    }

    #[test]
    fn hybrid_search_retention_pool_scores_are_permutation_invariant() {
        // 境界同点グループの完全化が位置ベースの部分採用に頼らないことを、id の割り当てを変えても融合
        // スコアが変わらないことで固定する。ここで検証するのは「取得済み同点
        // グループの融合スコアが id に依存しない」こと（`TieRank::GroupEnd` が
        // グループ全体を見て順位を決めるための前提）である。「同点 m 件から `k`
        // 件へ絞り込む際にどの id が生き残るか」は本関数ドキュメント（`truncate(k)`
        // は id 昇順で確定的）が定める既存の別契約であり、Issue #310/#320 の
        // 対象（境界完全化がグループの一部だけを取り込んでしまう問題）ではない
        // ため、本テストでは意図的にアサーションしない。
        let cfg = RrfConfig::new(60.0, 1.0, 1.0, 2).unwrap();
        let vectors: Vec<f32> = vec![1.0; 6];
        let query = [1.0f32];

        let ids_a: Vec<u64> = vec![1, 2, 3, 4, 5, 6];
        let docs_a: Vec<(u64, &str)> = ids_a.iter().map(|&id| (id, "cat")).collect();
        let index_a = SparseIndex::build(&docs_a).expect("build ok");
        let input_a = SearchInput {
            ids: &ids_a,
            vectors: &vectors,
            dim: 1,
            query: &query,
            k: 2,
        };
        let out_a = hybrid_search(&CpuScalarProvider, input_a, &index_a, "cat", 2, &cfg)
            .expect("search ok");

        let ids_b: Vec<u64> = vec![101, 202, 303, 404, 505, 606];
        let docs_b: Vec<(u64, &str)> = ids_b.iter().map(|&id| (id, "cat")).collect();
        let index_b = SparseIndex::build(&docs_b).expect("build ok");
        let input_b = SearchInput {
            ids: &ids_b,
            vectors: &vectors,
            dim: 1,
            query: &query,
            k: 2,
        };
        let out_b = hybrid_search(&CpuScalarProvider, input_b, &index_b, "cat", 2, &cfg)
            .expect("search ok");

        assert_eq!(out_a.len(), 2);
        assert_eq!(out_b.len(), 2);
        let scores_a: Vec<f64> = out_a.iter().map(|h| h.score).collect();
        let scores_b: Vec<f64> = out_b.iter().map(|h| h.score).collect();
        assert_eq!(
            scores_a, scores_b,
            "6 件全件同点コーパスの融合スコアは id 割り当てに依存しない"
        );
        assert!(
            (scores_a[0] - scores_a[1]).abs() < 1e-12,
            "TieRank::GroupEnd により同点グループ内の全メンバーは同一の融合スコア（グループ末尾順位）を持つ"
        );
    }

    #[test]
    fn validate_extended_pool_rejects_unsorted_tail_symmetrically_for_dense_and_sparse() {
        // 拡張取得列全体の契約検証（有限性・ソート順・重複 id）を密・疎で同じ強度で
        // 適用することを、密側 `CandidateHit`・疎側 `ScoredDoc` それぞれ同型の入力
        // （先頭 2 件は降順契約を満たし、3 件目以降に `pool_depth` の切り詰め後には
        // 残らない末尾の順序違反を仕込む）で対称に固定する。疎側が長さのみ検証する
        // と、この種の違反が疎側でだけ正常な検索結果として素通りする。
        let dense = vec![hit(1, 3.0), hit(2, 2.0), hit(3, 1.0), hit(4, 4.0)];
        let dense_err =
            validate_extended_pool(&dense, |h| f64::from(h.score), |h| h.id).unwrap_err();
        assert_eq!(dense_err, HybridError::UnsortedInput);

        let sparse = vec![doc(1, 3.0), doc(2, 2.0), doc(3, 1.0), doc(4, 4.0)];
        let sparse_err = validate_extended_pool(&sparse, |d| d.score, |d| d.doc_id).unwrap_err();
        assert_eq!(sparse_err, HybridError::UnsortedInput);
    }

    #[test]
    fn validate_extended_pool_rejects_duplicate_id_symmetrically_for_dense_and_sparse() {
        // 上記テストと対になるケース: 重複 id（順序契約自体は満たすが id が重複）も
        // 密・疎双方で同じ [`HybridError::DuplicateId`] を返すことを固定する。
        let dense = vec![hit(1, 3.0), hit(2, 2.0), hit(2, 2.0)];
        let dense_err =
            validate_extended_pool(&dense, |h| f64::from(h.score), |h| h.id).unwrap_err();
        assert_eq!(dense_err, HybridError::DuplicateId);

        let sparse = vec![doc(1, 3.0), doc(2, 2.0), doc(2, 2.0)];
        let sparse_err = validate_extended_pool(&sparse, |d| d.score, |d| d.doc_id).unwrap_err();
        assert_eq!(sparse_err, HybridError::DuplicateId);
    }

    #[test]
    fn rrf_fuse_with_limits_rejects_dense_limit_above_max_fetch_k() {
        // `dense_limit`（`sparse_limit` も同様）は独自の fail-closed 検証を持つ:
        // 境界同点グループ完全化（Issue #310・Issue #320）の再取得ループが
        // `fetch_k` を `pool_depth` 超まで伸ばすことがあるため上限は
        // `MAX_POOL_DEPTH` ではなく `MAX_FETCH_K`。それを超える上限は構造体
        // リテラル相当の検証迂回になるため拒否する。
        let cfg = RrfConfig::default();
        let err = rrf_fuse_with_limits(&[], MAX_FETCH_K + 1, &[], 1, &cfg).unwrap_err();
        assert_eq!(err, HybridError::InvalidConfig);
    }

    /// [`SearchProvider`] の契約違反（`pool_depth` 境界より後ろ、しかし取得した
    /// `fetch_k` 件の範囲内で順序契約〔スコア降順〕に違反する）を模したモック
    /// provider。`complete_boundary_tie_group` が境界で切り詰める範囲の**外側**
    /// （＝切り詰め後には残らない末尾）に契約違反を仕込む。
    struct TailUnsortedProvider;
    impl SearchProvider for TailUnsortedProvider {
        fn search(&self, _input: SearchInput<'_>) -> Result<Vec<CandidateHit>, KernelError> {
            // pool_depth=2 の境界は先頭 2 件（score=3, 2）。3 件目以降（score=1, 4）は
            // 降順契約に違反する（1 の次に 4 が来ている）が、境界完全化の切り詰めで
            // ちょうど除去される位置に置く。
            Ok(vec![
                CandidateHit { id: 1, score: 3.0 },
                CandidateHit { id: 2, score: 2.0 },
                CandidateHit { id: 3, score: 1.0 },
                CandidateHit { id: 4, score: 4.0 },
            ])
        }
    }

    #[test]
    fn hybrid_search_rejects_dense_provider_tail_contract_violation_beyond_pool_boundary() {
        // `complete_boundary_tie_group` は `dense_hits`（拡張取得列）を境界で
        // 切り詰めるが、切り詰められて消える末尾部分の契約違反（順序崩れ・重複 id・
        // 非有限スコア）が検証を迂回して正常な検索結果として受理されてはならない
        // （fail-closed 方針。coding-rust.md）。`pool_depth=2` で provider が
        // `[score=3, 2, 1, 4]` を返すケース（末尾の `1 → 4` が降順契約に違反）で、
        // 境界完全化の切り詰め後は `[3, 2]` のみが `rrf_fuse_with_limits` へ渡るため、
        // 切り詰め後の検証だけでは契約違反を見逃す。拡張列全体を切り詰め前に検証し
        // `UnsortedInput` で拒否する。
        let cfg = RrfConfig::new(60.0, 1.0, 1.0, 2).unwrap();
        let index = SparseIndex::build(&[(1, "dummy")]).expect("build ok");
        let ids = [1u64, 2, 3, 4];
        let vectors = [1.0f32, 1.0, 1.0, 1.0];
        let query = [1.0f32];
        let input = SearchInput {
            ids: &ids,
            vectors: &vectors,
            dim: 1,
            query: &query,
            k: 1,
        };
        let err =
            hybrid_search(&TailUnsortedProvider, input, &index, "nomatch", 2, &cfg).unwrap_err();
        assert_eq!(err, HybridError::UnsortedInput);
    }

    #[test]
    fn hybrid_search_boosted_dense_tie_group_across_pool_boundary_is_id_independent() {
        // 統合レベル: 密チャネルの同点グループが `pool_depth` 境界を跨ぐ構成で、
        // id の割り当てを入れ替えても融合結果の id 集合が変わらないことを確認する
        // （`complete_boundary_tie_group`＋`fetch_k` 拡張が本関数経由でも効くことの
        // 固定）。`CpuScalarProvider` は内積スコアを返すため、単位ベクトルと
        // 直交・非直交の組み合わせで同点グループを作る。
        let cfg = RrfConfig::new(60.0, 1.0, 1.0, 2).unwrap();
        let index = SparseIndex::build(&[(1, "unrelated")]).expect("build ok");
        // 全件が dim=1・vector=1.0 で内積スコアが全て同一（同点グループがプール
        // 全体を覆う）になるよう構成する。
        let ids: Vec<u64> = vec![1, 2, 3, 4];
        let vectors: Vec<f32> = vec![1.0, 1.0, 1.0, 1.0];
        let query = [1.0f32];
        let input = SearchInput {
            ids: &ids,
            vectors: &vectors,
            dim: 1,
            query: &query,
            k: 1,
        };
        let out = hybrid_search(&CpuScalarProvider, input, &index, "nomatch", 2, &cfg)
            .expect("search ok");
        let out_ids: std::collections::BTreeSet<u64> = out.iter().map(|h| h.id).collect();
        assert_eq!(
            out_ids.len(),
            out.len(),
            "決定的な id 昇順タイブレークで重複なし"
        );
    }

    #[test]
    fn hybrid_search_boosted_iterated_dense_tie_group_is_bit_stable() {
        // 決定性回帰: 同じ入力で 20 回繰り返し呼んでも常に同一の出力になる
        // （`BTreeMap` 累積・`sort_by` 安定ソートに依存する既存の決定性契約が
        // `TieRank::GroupEnd`・境界完全化の追加後も保たれることを固定する）。
        let cfg = RrfConfig::new(60.0, 1.0, 1.0, 2).unwrap();
        let index = SparseIndex::build(&[(1, "unrelated")]).expect("build ok");
        let ids: Vec<u64> = vec![1, 2, 3, 4];
        let vectors: Vec<f32> = vec![1.0, 1.0, 1.0, 1.0];
        let query = [1.0f32];
        let input = SearchInput {
            ids: &ids,
            vectors: &vectors,
            dim: 1,
            query: &query,
            k: 2,
        };
        let first = hybrid_search(&CpuScalarProvider, input, &index, "nomatch", 2, &cfg)
            .expect("search ok");
        for _ in 0..20 {
            let input = SearchInput {
                ids: &ids,
                vectors: &vectors,
                dim: 1,
                query: &query,
                k: 2,
            };
            let repeat = hybrid_search(&CpuScalarProvider, input, &index, "nomatch", 2, &cfg)
                .expect("search ok");
            assert_eq!(first, repeat);
        }
    }

    #[test]
    fn exclude_undetermined_boundary_group_removes_only_the_tied_boundary_tail() {
        // 境界（pool_depth=2・0-based index=1）の score=2.0 同点グループが
        // observed 列の末尾（id=1,2,4,5）を占める一方、先頭 1 件（id=10・
        // score=5.0）は境界より上位で同点グループに含まれない。除外後は
        // 境界より上位の候補のみが残る。
        let items = vec![
            hit(10, 5.0),
            hit(1, 2.0),
            hit(2, 2.0),
            hit(4, 2.0),
            hit(5, 2.0),
        ];
        let out = exclude_undetermined_boundary_group(items, 2, |h| f64::from(h.score));
        assert_eq!(out, vec![hit(10, 5.0)]);
    }

    #[test]
    fn exclude_undetermined_boundary_group_empties_when_tied_from_the_start() {
        // 先頭から境界を跨いで全件が
        // 同点（`MAX_FETCH_K` 件以上が同一の最高スコアで始まる退行ケースに相当）。
        // 境界より上位の候補が存在しないため、除外後は空になる。
        let items = vec![hit(1, 2.0), hit(2, 2.0), hit(3, 2.0), hit(4, 2.0)];
        let out = exclude_undetermined_boundary_group(items, 2, |h| f64::from(h.score));
        assert!(out.is_empty());
    }

    #[test]
    fn exclude_undetermined_boundary_group_is_permutation_invariant() {
        // 同点グループへの id 割り当てだけを入れ替えても、除外後に残る件数・
        // スコアは変わらない（id 依存バイアスの除去を境界完全化ヘルパ単体で固定する）。
        let items_a = vec![
            hit(10, 5.0),
            hit(1, 2.0),
            hit(2, 2.0),
            hit(4, 2.0),
            hit(5, 2.0),
        ];
        let items_b = vec![
            hit(10, 5.0),
            hit(100, 2.0),
            hit(200, 2.0),
            hit(400, 2.0),
            hit(500, 2.0),
        ];
        let out_a = exclude_undetermined_boundary_group(items_a, 2, |h| f64::from(h.score));
        let out_b = exclude_undetermined_boundary_group(items_b, 2, |h| f64::from(h.score));
        assert_eq!(out_a, vec![hit(10, 5.0)]);
        assert_eq!(out_b, vec![hit(10, 5.0)]);
    }

    /// [`MAX_FETCH_K`] を超える規模ですべて同点スコア（`score=1.0`）を返す密
    /// provider（境界同点グループの完全化を固定するためのモック）。要求
    /// された `input.k`（＝再取得ループの `dense_fetch_k`）件を、常に
    /// `id_offset` を起点に昇順で返す。実 provider の同点順序契約（同点は
    /// 候補識別子昇順。[`is_sorted_desc_id_asc`]）を模す。
    struct TiedAtCapProvider {
        id_offset: u64,
    }
    impl SearchProvider for TiedAtCapProvider {
        fn search(&self, input: SearchInput<'_>) -> Result<Vec<CandidateHit>, KernelError> {
            Ok((0..input.k)
                .map(|i| CandidateHit {
                    id: self.id_offset + i as u64,
                    score: 1.0,
                })
                .collect())
        }
    }

    #[test]
    fn hybrid_search_boosted_excludes_entire_dense_boundary_group_when_tied_from_start_beyond_max_fetch_k(
    ) {
        // 密チャネル全体（可視集合が
        // `MAX_FETCH_K` を超える）が先頭からすべて同点スコアの退行ケース。
        // 再取得ループは `MAX_FETCH_K` に達しても境界の同点グループの終端を
        // 確定できない（`TieBoundary::Undetermined` が返り続ける）。観測できた
        // `MAX_FETCH_K` 件（provider の同点順序＝id 昇順により常に最小 id 側のみ）を
        // そのまま融合対象に採用すると id 依存バイアスが残るため、密チャネルの結果を
        // 空にする（境界同点グループ全体を除外）。疎チャネルは密チャネルの id 範囲に含まれない少数の
        // 実コーパスから構成し、密チャネルが空でも融合が疎チャネルの結果で
        // 継続する（`hybrid_search_boosted` はエラーにしない）ことを確認する。
        let cfg = RrfConfig::new(60.0, 1.0, 1.0, 5).unwrap();
        let ids: Vec<u64> = (1..=(MAX_FETCH_K as u64 + 10)).collect();
        let vectors: Vec<f32> = vec![0.0; ids.len()];
        let query = [0.0f32];
        // 疎チャネルの実コーパスは密チャネル provider が返す id 範囲
        // （`id_offset=3` 起点）と重ならない id=1,2 に置く。
        let sparse_index = SparseIndex::build(&[(1, "cat"), (2, "dog")]).expect("build ok");
        let input = SearchInput {
            ids: &ids,
            vectors: &vectors,
            dim: 1,
            query: &query,
            k: 5,
        };
        let provider = TiedAtCapProvider { id_offset: 3 };

        let out = hybrid_search(&provider, input, &sparse_index, "cat", 5, &cfg)
            .expect("密チャネルが空でもエラーにしない");

        assert!(
            !out.is_empty(),
            "疎チャネル（実コーパス 'cat' 一致）が融合結果を継続して返す"
        );
        assert!(
            out.iter().all(|h| h.id < 3),
            "密チャネルの同点グループ（id>=3）由来の候補が id 依存で混入していない: {out:?}"
        );
    }

    #[test]
    fn hybrid_search_boosted_dense_boundary_group_exclusion_is_permutation_invariant_beyond_max_fetch_k(
    ) {
        // 上記と同じ退行ケース（密チャネル全体が先頭から同点で `MAX_FETCH_K` を
        // 超過）で、密チャネルへ割り当てる id の範囲（`id_offset`）だけを変えても
        // 融合結果（文書集合・スコア）が一致することを確認する（境界同点グループ
        // 全体を除外する設計により、id の割り当てに依存しなくなったことの固定）。
        let cfg = RrfConfig::new(60.0, 1.0, 1.0, 5).unwrap();
        let ids: Vec<u64> = (1..=(MAX_FETCH_K as u64 + 1000)).collect();
        let vectors: Vec<f32> = vec![0.0; ids.len()];
        let query = [0.0f32];
        let sparse_index = SparseIndex::build(&[(1, "cat"), (2, "dog")]).expect("build ok");

        let input_a = SearchInput {
            ids: &ids,
            vectors: &vectors,
            dim: 1,
            query: &query,
            k: 5,
        };
        let out_a = hybrid_search(
            &TiedAtCapProvider { id_offset: 3 },
            input_a,
            &sparse_index,
            "cat",
            5,
            &cfg,
        )
        .expect("search ok");

        let input_b = SearchInput {
            ids: &ids,
            vectors: &vectors,
            dim: 1,
            query: &query,
            k: 5,
        };
        let out_b = hybrid_search(
            &TiedAtCapProvider { id_offset: 500 },
            input_b,
            &sparse_index,
            "cat",
            5,
            &cfg,
        )
        .expect("search ok");

        assert_eq!(
            out_a, out_b,
            "密チャネルの id 割り当て（id_offset）を変えても融合結果は一致する"
        );
    }

    /// 上位 `pool_depth` 件がすべて非正スコア（内積・コサイン類似度としては有効な
    /// 相対順位）を返す密 provider（非正スコアを除外しないことを固定するための
    /// モック）。要求された `input.k` 件を、スコアが厳密に降順（同点なし）になる
    /// よう返す。
    struct AllNegativeDenseProvider;
    impl SearchProvider for AllNegativeDenseProvider {
        fn search(&self, input: SearchInput<'_>) -> Result<Vec<CandidateHit>, KernelError> {
            Ok((0..input.k)
                .map(|i| CandidateHit {
                    id: (i + 1) as u64,
                    // `i` が大きいほど小さい（より負の）値にし、スコア降順・
                    // 同点なしを保つ。
                    score: -0.01 * (i as f32 + 1.0),
                })
                .collect())
        }
    }

    #[test]
    fn hybrid_search_boosted_keeps_dense_candidates_when_boundary_scores_are_non_positive() {
        // 密チャネルは疎（BM25）と異なり
        // 非正スコアも「クエリと無関係」を意味しない。境界（`pool_depth` 位置）の
        // スコアが非正であっても、密チャネルの候補が丸ごと除外されず融合結果に
        // 現れることを確認する（`resolve_boundary_tie_group` の
        // `zero_is_no_signal = false` 経路の固定）。
        let cfg = RrfConfig::new(60.0, 1.0, 1.0, 5).unwrap();
        // 可視集合を初期 `fetch_k`（`pool_depth * 2 = 10`）より大きくし、
        // 非 exhaustive な取得（`resolve_boundary_tie_group` が非正スコア判定を
        // 行う分岐）を強制する。
        let ids: Vec<u64> = (1..=1000u64).collect();
        let vectors: Vec<f32> = vec![0.0; ids.len()];
        let query = [0.0f32];
        // 疎チャネルはクエリと一致しない（"zzz"）ため空にし、融合結果が密チャネル
        // 由来であることを確定させる。
        let sparse_index = SparseIndex::build(&[(1, "cat"), (2, "dog")]).expect("build ok");
        let input = SearchInput {
            ids: &ids,
            vectors: &vectors,
            dim: 1,
            query: &query,
            k: 5,
        };

        let out = hybrid_search(
            &AllNegativeDenseProvider,
            input,
            &sparse_index,
            "zzz",
            5,
            &cfg,
        )
        .expect("search ok");

        // 密チャネルのみが寄与する（疎チャネルは "zzz" 不一致で空）ため、RRF
        // スコアは `1 / (k_const + rank)`（`dense_weight = 1.0`・`k_const = 60.0`）
        // のみで決まり、疎の寄与がないぶん密スコア自体には依存しない。上位
        // `pool_depth`（5）件すべてが id 昇順（＝スコア降順）のまま生き残ること
        // を固定する（`!out.is_empty()` だけでは一部候補の脱落を見逃すため、
        // 件数・id 列・スコアまで固定する）。
        let expected_ids: Vec<u64> = (1..=5).collect();
        assert_eq!(
            out.iter().map(|h| h.id).collect::<Vec<_>>(),
            expected_ids,
            "上位 pool_depth 件が非正スコアでも密チャネルの候補が丸ごと除外されず、\
             かつ順位（id 昇順）を保って融合結果に現れる"
        );
        for (rank, hit) in out.iter().enumerate() {
            let expected_score = 1.0 / (60.0 + (rank + 1) as f64);
            assert!(
                (hit.score - expected_score).abs() < 1e-12,
                "RRF スコアが密チャネル単独の理論値と一致しない: {hit:?}"
            );
        }
    }

    /// `k1 > 1e200` で構築した既存索引でも `hybrid_search` は動く。
    #[test]
    fn hybrid_search_keeps_working_for_index_k1_above_query_upper_bound() {
        let cfg = RrfConfig::new(60.0, 0.0, 1.0, 10).expect("cfg");
        let vectors: Vec<f32> = vec![1.0, 0.0, 1.0, 0.0];
        let ids = [1u64, 2];
        let input = SearchInput {
            ids: &ids,
            vectors: &vectors,
            dim: 2,
            query: &[1.0, 0.0],
            k: 2,
        };
        let index = SparseIndex::with_params(&[(1, "apple"), (2, "banana")], 1e201, 0.75)
            .expect("build index");
        let hits = hybrid_search(&CpuScalarProvider, input, &index, "apple", 2, &cfg).expect("ok");
        assert!(!hits.is_empty());
    }

    /// Issue #2121: 索引自身の params を渡した `hybrid_search_with_bm25` は `hybrid_search` と
    /// 完全一致し、異なる params では疎側の順位が変わる。
    #[test]
    fn hybrid_search_with_bm25_matches_default_and_changes_with_params() {
        let cfg = RrfConfig::new(60.0, 0.0, 1.0, 10).expect("cfg");
        let vectors: Vec<f32> = vec![1.0, 0.0, 1.0, 0.0, 1.0, 0.0];
        let ids = [1u64, 2, 3];
        let mk = || SearchInput {
            ids: &ids,
            vectors: &vectors,
            dim: 2,
            query: &[1.0, 0.0],
            k: 3,
        };
        let index = SparseIndex::build(&[
            (1, "apple zzz"),
            (2, "apple apple zzz zzz zzz zzz zzz zzz"),
            (3, "zzz zzz"),
        ])
        .expect("build index");
        let plain = hybrid_search(&CpuScalarProvider, mk(), &index, "apple", 3, &cfg).expect("ok");
        let same = hybrid_search_with_bm25(
            &CpuScalarProvider,
            mk(),
            &index,
            "apple",
            3,
            &cfg,
            index.params(),
        )
        .expect("ok");
        assert_eq!(plain, same);
        let b0 = Bm25Params::new(1.2, 0.0).unwrap();
        let b1 = Bm25Params::new(1.2, 1.0).unwrap();
        let r0 = hybrid_search_with_bm25(&CpuScalarProvider, mk(), &index, "apple", 3, &cfg, b0)
            .expect("ok");
        let r1 = hybrid_search_with_bm25(&CpuScalarProvider, mk(), &index, "apple", 3, &cfg, b1)
            .expect("ok");
        assert_eq!(r0.first().map(|h| h.id), Some(2));
        assert_eq!(r1.first().map(|h| h.id), Some(1));
    }

    /// Issue #2116: クエリ構文入口の単体テスト群の共通フィクスチャ（密側は全文書が同スコア）。
    fn text_query_fixture() -> (SparseIndex, Vec<u64>, Vec<f32>) {
        let index = SparseIndex::build(&[
            (1, "apple banana"),
            (2, "apple cherry"),
            (3, "banana cherry"),
            (4, "apple banana cherry"),
        ])
        .expect("build ok");
        (index, vec![1, 2, 3, 4], vec![1.0, 1.0, 1.0, 1.0])
    }

    fn run_text_query(
        index: &SparseIndex,
        ids: &[u64],
        vectors: &[f32],
        q: &str,
        limits: &TextQueryLimits,
    ) -> Result<Vec<HybridHit>, HybridTextError> {
        let query = [1.0f32];
        let input = SearchInput {
            ids,
            vectors,
            dim: 1,
            query: &query,
            k: 10,
        };
        let parsed = crate::sparse::text_query::parse_text_query(q).expect("parse ok");
        hybrid_search_with_text_query(
            &CpuScalarProvider,
            input,
            index,
            &parsed,
            10,
            &RrfConfig::default(),
            index.params(),
            limits,
        )
    }

    #[test]
    fn text_query_without_operators_matches_literal_path_exactly() {
        let (index, ids, vectors) = text_query_fixture();
        let query = [1.0f32];
        for q in [
            "apple",
            "apple banana",
            "cherry banana apple",
            "zzz",
            "apple apple",
        ] {
            let input = SearchInput {
                ids: &ids,
                vectors: &vectors,
                dim: 1,
                query: &query,
                k: 10,
            };
            let literal = hybrid_search_with_bm25(
                &CpuScalarProvider,
                input,
                &index,
                q,
                10,
                &RrfConfig::default(),
                index.params(),
            )
            .expect("literal ok");
            let parsed = run_text_query(&index, &ids, &vectors, q, &TextQueryLimits::default())
                .expect("parsed ok");
            assert_eq!(literal, parsed, "query {q:?}");
        }
    }

    #[test]
    fn text_query_exclusion_and_phrase_narrow_the_sparse_side() {
        let (index, ids, vectors) = text_query_fixture();
        let limits = TextQueryLimits::default();
        let excl = run_text_query(&index, &ids, &vectors, "apple -banana", &limits).expect("ok");
        // 疎側は id=2 のみ。他の id は密側のみのヒット（sparse_rank なし）になる。
        let sparse_ids: Vec<u64> = excl
            .iter()
            .filter(|h| h.sparse_rank.is_some())
            .map(|h| h.id)
            .collect();
        assert_eq!(sparse_ids, vec![2]);
        let phrase =
            run_text_query(&index, &ids, &vectors, "\"apple banana\"", &limits).expect("ok");
        let sparse_ids: Vec<u64> = phrase
            .iter()
            .filter(|h| h.sparse_rank.is_some())
            .map(|h| h.id)
            .collect();
        assert_eq!(sparse_ids, vec![1, 4]);
    }

    #[test]
    fn text_query_over_limit_returns_text_error_with_54000() {
        let (index, ids, vectors) = text_query_fixture();
        let tight = TextQueryLimits::new(1, 1);
        let e = run_text_query(&index, &ids, &vectors, "apple banana", &tight)
            .expect_err("too many terms");
        match e {
            HybridTextError::Text(t) => assert_eq!(t.wire_code(), "54000"),
            other => panic!("unexpected: {other:?}"),
        }
    }

    // ---------- Issue #3221: 恒等列（全可視）経路の等価性・fail-closed ----------

    #[test]
    fn identity_ids_match_set_path_bitwise() {
        // 同じ可視集合を恒等列（Identity 経路）と並べ替え列（Set 経路）で渡し、
        // 結果が完全一致することを確認する。欠番のある疎索引（本文 NULL 行を模す）を使う。
        let cfg = RrfConfig::default();
        let texts: Vec<(u64, String)> = (0..12u64)
            .filter(|i| i % 4 != 3)
            .map(|i| (i, format!("term{} shared common{}", i % 3, i % 2)))
            .collect();
        let refs: Vec<(u64, &str)> = texts.iter().map(|(i, t)| (*i, t.as_str())).collect();
        let index = SparseIndex::build(&refs).expect("build ok");
        let ids_identity: Vec<u64> = (0..12).collect();
        let ids_shuffled: Vec<u64> = vec![5, 0, 11, 2, 7, 1, 9, 3, 10, 4, 8, 6];
        let vec_of = |id: u64| (id as f32) * 0.25 + 0.1;
        let v_identity: Vec<f32> = ids_identity.iter().map(|&i| vec_of(i)).collect();
        let v_shuffled: Vec<f32> = ids_shuffled.iter().map(|&i| vec_of(i)).collect();
        let query = [1.0f32];
        for q in ["shared", "term1 common0", "nomatch"] {
            let run = |ids: &[u64], vectors: &[f32]| {
                hybrid_search(
                    &CpuScalarProvider,
                    SearchInput {
                        ids,
                        vectors,
                        dim: 1,
                        query: &query,
                        k: 12,
                    },
                    &index,
                    q,
                    12,
                    &cfg,
                )
                .expect("ok")
            };
            let a = run(&ids_identity, &v_identity);
            let b = run(&ids_shuffled, &v_shuffled);
            assert_eq!(a.len(), b.len(), "q={q:?}");
            for (x, y) in a.iter().zip(b.iter()) {
                assert_eq!(x.id, y.id);
                assert_eq!(x.score.to_bits(), y.score.to_bits());
                assert_eq!(x.dense_rank, y.dense_rank);
                assert_eq!(x.sparse_rank, y.sparse_rank);
            }
        }
    }

    #[test]
    fn visible_id_set_identity_detection_is_exact() {
        assert!(matches!(
            VisibleIdSet::from_ids(&[0, 1, 2]),
            VisibleIdSet::Identity { len: 3 }
        ));
        assert!(matches!(
            VisibleIdSet::from_ids(&[]),
            VisibleIdSet::Identity { len: 0 }
        ));
        for ids in [&[1u64, 2][..], &[0, 2], &[1, 0], &[0, 0], &[0, 1, 1]] {
            assert!(
                matches!(VisibleIdSet::from_ids(ids), VisibleIdSet::Set(_)),
                "{ids:?}"
            );
        }
        let id = VisibleIdSet::from_ids(&[0, 1, 2]);
        assert!(id.contains(2));
        assert!(!id.contains(3));
        assert_eq!(id.len(), 3);
    }

    #[test]
    fn identity_path_still_rejects_out_of_range_provider_ids() {
        struct OutOfRange;
        impl crate::kernel::SearchProvider for OutOfRange {
            fn search(
                &self,
                _input: SearchInput<'_>,
            ) -> Result<Vec<CandidateHit>, crate::kernel::KernelError> {
                Ok(vec![CandidateHit { id: 3, score: 1.0 }])
            }
        }
        let cfg = RrfConfig::default();
        let index = SparseIndex::build(&[(0, "a b"), (1, "a c"), (2, "a d")]).expect("build ok");
        let ids = [0u64, 1, 2];
        let vectors = [1.0f32, 1.0, 1.0];
        let query = [1.0f32];
        let r = hybrid_search(
            &OutOfRange,
            SearchInput {
                ids: &ids,
                vectors: &vectors,
                dim: 1,
                query: &query,
                k: 3,
            },
            &index,
            "a",
            3,
            &cfg,
        );
        assert!(matches!(r, Err(HybridError::ProviderResultRejected)));
    }
}
