//! 境界同点グループ再取得ループ（`hybrid.rs::hybrid_search_boosted`）のレイテンシ影響を
//! 計測するための時間非依存ヘルパ（Issue #324。`docs/spec/04-behavior/core-engine.md` CORE-7・
//! `docs/spec/04-behavior/query-planning.md` PLAN-4, PLAN-6, PLAN-7）。
//!
//! `benches/hybrid_latency_bench.rs`（実測。時間依存・`make ci` 対象外）が使うフィクスチャ生成・
//! 再取得統計の集計・`GITHUB_ACTIONS` 拒否判定を提供する。`tests/hybrid_latency_accept.rs` が
//! `#[path]` で取り込み、実測タイマー・実検索に依存しない契約のみを `make ci` で検証する
//! （`harness/tier.rs`・`tests/tier_latency_accept.rs` と同パターン）。`engine::` への依存は
//! 許される（bench バイナリと統合テストはどちらも `engine` クレートをリンクする外部バイナリで、
//! `harness/mod.rs` が禁じるのは `crate::` 参照）。
//!
//! 再取得ループを誘発する「プロトタイプクラスタ」モード: `hybrid_search_boosted` の境界同点
//! グループ完全化は、密チャネルの `pool_depth` 境界に同点スコアの候補が並ぶと `fetch_k` を
//! 倍増して provider を再呼び出しする。連続値ベクトルではほぼ同点が起きないため、
//! [`generate_corpus`] は `quantize_levels: Some(n)` で文書を `n` 個のプロトタイプベクトルへ
//! クラスタ化し、同一プロトタイプの文書群が任意のクエリに厳密に同一スコアを持つ最悪ケースを
//! 作る。`None` は再取得がほぼ起きない「無再取得」対照。同一ビルド内で両モードを比較すると、
//! 再取得ループの寄与を単一環境で切り分けられる（2 コミット間の worktree A/B より再現性が高い）。
//!
//! 暗号用途禁止: [`crate::rng::DeterministicRng`] 経由の非暗号 PRNG で、ベンチ入力生成専用。

use std::sync::atomic::{AtomicUsize, Ordering};

use engine::kernel::{CandidateHit, KernelError, SearchInput, SearchProvider};
use engine::sparse::{DocId, SparseError, SparseIndex};

use super::bench_engine::BenchEngine;
use super::rng::DeterministicRng;

/// [`generate_corpus`] が許容する文書数の安全上限（coding-rust.md「無制限確保禁止」。
/// `tests/hybrid_recall.rs::MAX_CORPUS_DOCS_GUARD` と同一方針・同一値）。
pub const MAX_CORPUS_DOCS_GUARD: usize = 100_000;

/// 合成コーパス 1 件分（密ベクトル・疎テキストの両方を持つ）。
#[derive(Debug, Clone)]
pub struct Corpus {
    /// 文書 id（0 始まりの連番。[`SearchInput::ids`]・[`SparseIndex::build`] の
    /// `DocId` 双方にそのまま使う）。
    pub ids: Vec<DocId>,
    /// `ids.len() * dim` 要素のフラット化済みベクトル（[`SearchInput::vectors`] と
    /// 同じレイアウト）。
    pub vectors: Vec<f32>,
    /// 文書ごとの疎チャネル本文（[`SparseIndex::build`] への入力）。
    pub texts: Vec<String>,
    pub dim: u32,
}

impl Corpus {
    /// [`SparseIndex::build`] へ渡す `(DocId, &str)` スライスを組み立てる。
    pub fn sparse_docs(&self) -> Vec<(DocId, &str)> {
        self.ids
            .iter()
            .copied()
            .zip(self.texts.iter().map(String::as_str))
            .collect()
    }

    /// [`SparseIndex`] を構築する（`sparse_docs` を経由するだけの薄いヘルパ）。
    pub fn build_sparse_index(&self) -> Result<SparseIndex, SparseError> {
        SparseIndex::build(&self.sparse_docs())
    }
}

/// クエリ 1 件（密クエリベクトル・疎クエリ文字列）。
#[derive(Debug, Clone)]
pub struct Query {
    pub vector: Vec<f32>,
    pub text: String,
}

/// 決定的シードから合成コーパスを生成する。`num_docs`・`vocab_size`・`dim` は
/// 呼び出し側（ベンチ内定数）が固定し、環境変数からは受け取らない
/// （`.claude/rules/coding-rust.md`「untrusted 入力の扱い」: フィクスチャ規模を
/// env 経由の untrusted 入力にしない）。
///
/// `quantize_levels`: `Some(n)`（`n >= 2`）を渡すと、連続値ベクトルの代わりに
/// あらかじめ生成した `n` 個のプロトタイプベクトルのいずれかを各文書へそのまま
/// 割り当てる「クラスタモード」になる（モジュールドキュメント参照）。同一
/// プロトタイプを割り当てられた文書群はビット単位で同一のベクトルを持つため、
/// 任意のクエリに対して内積スコアが厳密に一致し、密チャネルの `pool_depth`
/// 境界へ巨大な同点グループを確実に発生させる（各次元を独立に離散化する方式
/// （高次元では組み合わせ数が爆発し、現実的な文書数では衝突がほぼ起きない）
/// より遥かに強い同点誘発効果を持つ）。`None` は量子化なしの連続値ベクトル
/// （文書ごとに独立生成し、衝突はほぼ起きない）。
///
/// `n < 2` はクラスタとして無意味（1 個のプロトタイプに全文書が潰れるなら
/// `n = 1` を明示する意味がない）ため [`HybridLatencyError::InvalidQuantizeLevels`]
/// を返す。
pub fn generate_corpus(
    seed: u64,
    num_docs: usize,
    vocab_size: usize,
    dim: usize,
    quantize_levels: Option<usize>,
) -> Result<Corpus, HybridLatencyError> {
    if num_docs > MAX_CORPUS_DOCS_GUARD {
        return Err(HybridLatencyError::CorpusTooLarge);
    }
    if let Some(levels) = quantize_levels {
        if levels < 2 {
            return Err(HybridLatencyError::InvalidQuantizeLevels);
        }
    }

    let mut rng = DeterministicRng::new(seed);
    // 疎チャネル（`texts`）専用の独立 RNG 系列。`rng`（密ベクトル用）と共有すると、
    // `quantize_levels` の値に応じた消費量の差が `texts` の内容差として伝播し、A/B 比較
    // （`hybrid_latency_bench.rs`）が密チャネルの再取得ループ以外の要因（疎候補・RRF 融合結果の
    // 変化）まで含んでしまう。`seed` に固定オフセットを加えた専用系列にすることで、同一
    // `(seed, num_docs, vocab_size)` に対して `texts` は `quantize_levels` によらず同一になる。
    // オフセット定数は [`generate_query`] の `0x5151_5151_5151_5151`（+ クエリ番号分の加算）と
    // 衝突しない値を選ぶ。
    let mut text_rng = DeterministicRng::new(seed.wrapping_add(0x9e37_79b9_9e37_79b9));
    let mut ids = Vec::with_capacity(num_docs);
    let mut vectors = Vec::with_capacity(num_docs * dim);
    let mut texts = Vec::with_capacity(num_docs);

    // クラスタモード（`Some(levels)`）は、文書ごとに乱数を消費してベクトルを
    // 生成するのではなく、先にプロトタイプを `levels` 個だけ生成し、各文書へ
    // インデックスで割り当てる（プロトタイプの実体を共有することで、同一
    // クラスタの文書が厳密に同一ビットパターンを持つことを保証する）。
    let prototypes: Option<Vec<Vec<f32>>> =
        quantize_levels.map(|levels| (0..levels).map(|_| rng.next_vector(dim)).collect());

    for doc_id in 0..num_docs as u64 {
        ids.push(doc_id);

        let vector = match &prototypes {
            Some(protos) => {
                let idx = (rng.next_u64() as usize) % protos.len();
                protos[idx].clone()
            }
            None => rng.next_vector(dim),
        };
        vectors.extend_from_slice(&vector);

        // 疎チャネル: 語彙サイズ内のトークンを数語連結するだけの合成文（BM25 統計が
        // 退化しない程度の非自明な内容であれば足りる。QA 的な正解判定は本ベンチの
        // 対象外——密側再取得ループの所要時間のみを計測する）。`text_rng`（上記）
        // から消費するため、`rng` 側の消費量（`quantize_levels` に依存）とは
        // 無関係に決定的な内容になる。
        let num_tokens = 3 + (text_rng.next_u64() % 4) as usize; // 3..=6
        let mut text = String::new();
        for i in 0..num_tokens {
            if i > 0 {
                text.push(' ');
            }
            let token_idx = (text_rng.next_u64() as usize) % vocab_size.max(1);
            text.push_str(&format!("tok{token_idx}"));
        }
        texts.push(text);
    }

    Ok(Corpus {
        ids,
        vectors,
        texts,
        dim: dim as u32,
    })
}

/// [`generate_corpus`] と同じ決定的 RNG 系列の続きからクエリを 1 件生成する。
///
/// プロトタイプクラスタモード（[`generate_corpus`] の `quantize_levels`）の同点誘発は
/// 「同一クラスタの文書群が厳密に同一ベクトルを持つ」ことのみに依存し、クエリ側の
/// 値には依存しない（同一クラスタの文書はどんなクエリに対しても内積スコアが一致する）。
/// そのためクエリは常に通常の連続値ベクトルとして生成する（コーパス側のモードに
/// 合わせて特別扱いする必要がない）。
pub fn generate_query(seed: u64, dim: usize, vocab_size: usize) -> Query {
    // コーパス生成と系列を分離するため、シードへ固定オフセットを加えた別系列を使う
    // （同一シードから同一クエリを再現しつつ、コーパス生成の消費量に依存しない
    // 決定性を保つ）。
    let mut rng = DeterministicRng::new(seed.wrapping_add(0x5151_5151_5151_5151));
    let vector = rng.next_vector(dim);
    let token_idx = (rng.next_u64() as usize) % vocab_size.max(1);
    Query {
        vector,
        text: format!("tok{token_idx}"),
    }
}

/// [`generate_corpus`]／[`generate_query`] の失敗系。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HybridLatencyError {
    /// [`MAX_CORPUS_DOCS_GUARD`] を超過した。
    CorpusTooLarge,
    /// `quantize_levels` に 2 未満の値が渡された。
    InvalidQuantizeLevels,
    /// `GITHUB_ACTIONS` 実行環境下で本ベンチの実行が要求された（本ベンチは
    /// `.github/workflows/*` へ配線しない運用のため、誤って CI 経由で実行された
    /// 場合に defense-in-depth で拒否する。計画「fail-closed」節参照）。
    RefusedUnderGitHubActions,
    /// SQL 表層（hnsw opt-in）計測モードの env 変数（`BENCH_HYBRID_LATENCY_*`）
    /// が未知値・範囲外だった（Issue #506）。
    InvalidEnvValue(String),
    /// [`check_ann_non_vacuous`] が ANN opt-in 統計の非 vacuous 性を確認できな
    /// かった（Issue #506。索引が構築されなかった・hybrid 密側再取得ループが
    /// 索引経路を通らなかった・`hybrid_resumed_rounds` が期待どおり増えな
    /// かった等）。
    VacuousAnnMeasurement(String),
}

impl std::fmt::Display for HybridLatencyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HybridLatencyError::CorpusTooLarge => {
                write!(f, "num_docs exceeds {MAX_CORPUS_DOCS_GUARD}")
            }
            HybridLatencyError::InvalidQuantizeLevels => {
                write!(f, "quantize_levels must be >= 2")
            }
            HybridLatencyError::RefusedUnderGitHubActions => write!(
                f,
                "hybrid_latency_bench is refused while running under GitHub Actions \
                 (GITHUB_ACTIONS is set); this bench is not wired into any workflow \
                 and must be run locally via `make bench-hybrid`"
            ),
            HybridLatencyError::InvalidEnvValue(msg) => write!(f, "{msg}"),
            HybridLatencyError::VacuousAnnMeasurement(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for HybridLatencyError {}

/// `GITHUB_ACTIONS`（値を解釈せず存在有無のみ判定。`tests/hybrid_recall.rs::
/// resolve_verbose` 等と同じ規約）が設定された実行環境下では本ベンチの実行自体を
/// 拒否する純関数（単体テスト可能）。呼び出し元（`hybrid_latency_bench.rs::main`）は
/// `std::env::var_os("GITHUB_ACTIONS").is_some()` を渡す。
pub fn refuse_under_github_actions(under_github_actions: bool) -> Result<(), HybridLatencyError> {
    if under_github_actions {
        return Err(HybridLatencyError::RefusedUnderGitHubActions);
    }
    Ok(())
}

/// 再取得ループの進行を観測する [`SearchProvider`] ラッパ（`tests/hybrid_recall.rs::
/// MaxKTrackingProvider` と同型。呼び出し回数・要求された `k`（＝密側 `fetch_k`）の
/// 最大値をクエリ単位で集計する診断用ラッパで、`hybrid_search`/`hybrid_search_boosted`
/// は `SearchProvider` を `&dyn` で受け取るため、内部の再取得進行はこのラッパ経由
/// でのみ観測できる（`hybrid.rs::MAX_FETCH_K` は `pub(crate)` のため本クレート外の
/// ベンチ・統合テストからは参照できない）。挙動そのものは変えない（`search` は
/// 無条件に `inner` へ委譲する）。
pub struct RefetchTrackingProvider<P> {
    inner: P,
    calls: AtomicUsize,
    max_k_seen: AtomicUsize,
}

impl<P: SearchProvider> RefetchTrackingProvider<P> {
    pub fn new(inner: P) -> Self {
        Self {
            inner,
            calls: AtomicUsize::new(0),
            max_k_seen: AtomicUsize::new(0),
        }
    }

    /// クエリ 1 件ごとの計測前に呼ぶ（累積カウンタをリセットする）。
    pub fn reset(&self) {
        self.calls.store(0, Ordering::Relaxed);
        self.max_k_seen.store(0, Ordering::Relaxed);
    }

    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::Relaxed)
    }

    pub fn max_k_seen(&self) -> usize {
        self.max_k_seen.load(Ordering::Relaxed)
    }
}

impl<P: SearchProvider> SearchProvider for RefetchTrackingProvider<P> {
    fn search(&self, input: SearchInput<'_>) -> Result<Vec<CandidateHit>, KernelError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.max_k_seen.fetch_max(input.k, Ordering::Relaxed);
        self.inner.search(input)
    }
}

/// 1 クエリ分の再取得統計（[`RefetchTrackingProvider`] の計測後の値を集約した
/// 時間非依存の結果型。単体テストで直接構築して [`aggregate_refetch_stats`] の
/// 判定条件を検証できるようにする）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RefetchStats {
    /// provider が呼ばれた回数（初回 1 回 + 再取得回数）。
    pub calls: usize,
    /// クエリ内で観測された `k`（密側 `fetch_k`）の最大値。
    pub max_k_seen: usize,
    /// 再取得ループが可視集合サイズ（実質的な上限）まで到達したか
    /// （`tests/hybrid_recall.rs::hybrid_recall_large_scale_dense_refetch_is_bounded_by_visible_set_size`
    /// と同じ判定条件）。
    pub reached_visible_set: bool,
}

/// [`RefetchTrackingProvider`] の計測値から [`RefetchStats`] を組み立てる純関数。
pub fn aggregate_refetch_stats(
    calls: usize,
    max_k_seen: usize,
    visible_set_size: usize,
) -> RefetchStats {
    RefetchStats {
        calls,
        max_k_seen,
        reached_visible_set: max_k_seen >= visible_set_size,
    }
}

/// クエリ集合全体（複数クエリ分の [`RefetchStats`]）の要約。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RefetchSummary {
    pub queries: usize,
    pub calls_max: usize,
    pub max_k_across_queries: usize,
    pub reached_visible_set_count: usize,
}

/// [`RefetchStats`] の列から [`RefetchSummary`] を集計する純関数。
///
/// `stats` が空の場合は全フィールド 0 の要約を返す（`Result` を返す必要のある
/// エラーではない: 0 件のクエリで計測を回すこと自体は呼び出し元の構成ミスであり、
/// ここでは「観測結果が空だった」という事実をそのまま表す）。
pub fn summarize_refetch_stats(stats: &[RefetchStats]) -> RefetchSummary {
    let queries = stats.len();
    let calls_max = stats.iter().map(|s| s.calls).max().unwrap_or(0);
    let max_k_across_queries = stats.iter().map(|s| s.max_k_seen).max().unwrap_or(0);
    let reached_visible_set_count = stats.iter().filter(|s| s.reached_visible_set).count();
    RefetchSummary {
        queries,
        calls_max,
        max_k_across_queries,
        reached_visible_set_count,
    }
}

/// 1 段（stage）分の実測結果行を描画する（`hybrid_latency_bench.rs::main` から
/// 呼ぶ）。本ベンチは spec 由来の非公開閾値を持たない情報提供専用のため
/// （計画「出力規約」節）、`sql_c1_bench.rs`/`batch_bench.rs` のような verbose
/// opt-in ゲートは設けず、実測値（p95・median・再取得統計）を常に含める。
pub fn render_stage_line(
    stage: &str,
    median_us: u128,
    p95_us: u128,
    summary: RefetchSummary,
) -> String {
    format!(
        "hybrid_latency: stage={stage} p95_us={p95_us} median_us={median_us} \
         queries={} provider_calls_max={} max_k_across_queries={} reached_visible_set={}/{}",
        summary.queries,
        summary.calls_max,
        summary.max_k_across_queries,
        summary.reached_visible_set_count,
        summary.queries,
    )
}

// --------------------------------------------------------------------------
// SQL 表層（hnsw opt-in）計測モード。
//
// 既定の in-build 比較（`hybrid::hybrid_search` を `ParallelSearchProvider` で直接呼ぶ）は
// `sql::hnsw_hybrid::HnswDenseProvider` の再開型探索を通らない。そこへ到達できる production
// API は SQL 表層（`EngineCore::from_storage_with_engine` ＋ `ORDER BY HYBRID(...)`）だけ。
// fixture 構築（`SqlHybridBenchFixture`）は `hybrid_latency_bench.rs` 側に置く。`temp_db` を
// `#[path]` で本ファイルへ持ち込むと、独自の `mod temp_db;` を持つ他の bench/test バイナリで
// 同一物理ファイルの二重 `mod` になり `clippy::duplicate_mod` に抵触するため。
// 本節の関数・型は `temp_db` に依存しない統計・パース・描画のみ。
/// `HnswIndexCacheStats`（`sql::hnsw_cache` は `pub(crate)` で型名を綴れない。フィールド値は
/// `EngineCore::hnsw_index_cache_stats()` の戻り値から直接読める。
/// `tests/fixtures/recall_engine.rs::AnnStats` と同じパターン）を計測用に複製した統計サマリ。
///
/// `hybrid_resumed_rounds` のみ `Option<u64>`: before バイナリのツリーには該当フィールドが
/// 無く、直接アクセスすると overlay でコンパイルが壊れる。[`extract_counter`] で `{:?}` の
/// Debug 文字列越しに読むことで、両ツリーでコンパイルできる（無いツリーでは常に `None`）。
#[derive(Debug, Clone, Copy, Default)]
pub struct AnnRoundStats {
    pub builds: u64,
    pub build_failures: u64,
    pub hybrid_dense_searches: u64,
    pub hybrid_rounds_max: u64,
    pub masked_short: u64,
    pub fallbacks: u64,
    pub ef_cap_fallbacks: u64,
    pub f16_residency_fallbacks: u64,
    pub hybrid_resumed_rounds: Option<u64>,
}

/// `debug`（`format!("{stats:?}")` の出力）から `"<name>: <digits>"` という
/// 部分文字列を探し、`<digits>` を `u64` として読む。`derive(Debug)` の出力
/// 形式（`Struct { field: value, ... }`）に依存する薄いパーサで、`name` の
/// フィールドが構造体に存在しない場合・パースに失敗した場合は `None` を
/// 返す（黙って `0` へ倒すと「フィールドが存在するが値が 0」と「フィールド
/// 自体が無い」を区別できず、before ツリーでの非対応を誤って「0 回」と
/// 報告してしまう。coding-rust.md「untrusted 入力の扱い」と同じ fail-closed
/// 方針を、ここでは「他ツリーの Debug 出力」という半信頼入力に対しても適用
/// する）。
pub fn extract_counter(debug: &str, name: &str) -> Option<u64> {
    let needle = format!("{name}: ");
    let idx = debug.find(&needle)?;
    let rest = &debug[idx + needle.len()..];
    let digits_end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    if digits_end == 0 {
        return None;
    }
    rest[..digits_end].parse::<u64>().ok()
}

/// [`SqlHybridBenchFixture::ann_stats`] を描画する（`render_stage_line` と同じ
/// 「実測値を常に出力する」情報提供専用の方針）。`hybrid_resumed_rounds` が
/// `None`（before ツリー・フィールド非対応）の場合は `n/a` と明示する。
pub fn render_ann_stage_line(
    stage: &str,
    engine: BenchEngine,
    median_us: u128,
    p95_us: u128,
    stats: AnnRoundStats,
) -> String {
    let resumed = stats
        .hybrid_resumed_rounds
        .map(|v| v.to_string())
        .unwrap_or_else(|| "n/a".to_string());
    format!(
        "hybrid_latency: stage={stage} engine={} p95_us={p95_us} median_us={median_us} \
         builds={} build_failures={} hybrid_dense_searches={} hybrid_rounds_max={} \
         masked_short={} fallbacks={} ef_cap_fallbacks={} f16_residency_fallbacks={} \
         hybrid_resumed_rounds={resumed}",
        engine.token(),
        stats.builds,
        stats.build_failures,
        stats.hybrid_dense_searches,
        stats.hybrid_rounds_max,
        stats.masked_short,
        stats.fallbacks,
        stats.ef_cap_fallbacks,
        stats.f16_residency_fallbacks,
    )
}

/// ANN opt-in 統計の非 vacuous 検証（`tests/fixtures/recall_engine.rs::
/// SqlHybridFixture::assert_ann_non_vacuous` の bench 版）。`expect_resumed` は `tie_refetch`
/// 条件の after 側計測にのみ `true` を渡す。`no_refetch` コーパスは `hybrid_rounds_max == 1`
/// に留まり複数ラウンドに到達しないため `hybrid_resumed_rounds == 0` が正しく、`true` を
/// 渡すと構造的に失敗する（`hybrid_rounds_max == 1` は `hybrid.rs` が境界の同点グループを
/// `TieBoundary::Resolved` と判定した時点での探索終了を意味するのみで、初回ラウンドが可視
/// 集合全体を取り切った証明ではない。`docs/design/hnsw-hybrid-iterative-scan.md` 参照）。
pub fn check_ann_non_vacuous(
    stats: AnnRoundStats,
    expect_resumed: bool,
) -> Result<(), HybridLatencyError> {
    if stats.builds < 1 {
        return Err(HybridLatencyError::VacuousAnnMeasurement(
            "expected at least one HNSW build".to_string(),
        ));
    }
    if stats.build_failures != 0 {
        return Err(HybridLatencyError::VacuousAnnMeasurement(format!(
            "HNSW build must not fail (build_failures={})",
            stats.build_failures
        )));
    }
    if stats.hybrid_dense_searches == 0 {
        return Err(HybridLatencyError::VacuousAnnMeasurement(
            "expected the hybrid dense refetch loop to use the HNSW index".to_string(),
        ));
    }
    if expect_resumed {
        match stats.hybrid_resumed_rounds {
            Some(v) if v > 0 => {}
            Some(0) => {
                return Err(HybridLatencyError::VacuousAnnMeasurement(
                    "hybrid_resumed_rounds is 0; the resumable refetch path did not engage"
                        .to_string(),
                ))
            }
            None => {
                return Err(HybridLatencyError::VacuousAnnMeasurement(
                    "hybrid_resumed_rounds counter is unavailable on this build (pre-#505 \
                     tree); BENCH_HYBRID_LATENCY_EXPECT_RESUMED must only be set against an \
                     after binary"
                        .to_string(),
                ))
            }
            Some(_) => unreachable!(),
        }
    }
    Ok(())
}

/// SQL 表層計測モードのスケール選択（`BENCH_HYBRID_LATENCY_SCALE`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LatencyScale {
    Small,
    Large,
}

/// `BENCH_HYBRID_LATENCY_SCALE` から測定対象スケールの一覧を解決する。
/// 未設定・空文字列・`"all"` は両方、`"small"`／`"large"` は片方のみ。
/// 未知値は fail-closed で拒否する（`bench_engine::parse_engine` と同方針）。
pub fn parse_scale_selection(raw: Option<&str>) -> Result<Vec<LatencyScale>, HybridLatencyError> {
    match raw.map(str::trim) {
        None | Some("") | Some("all") => Ok(vec![LatencyScale::Small, LatencyScale::Large]),
        Some("small") => Ok(vec![LatencyScale::Small]),
        Some("large") => Ok(vec![LatencyScale::Large]),
        Some(other) => Err(HybridLatencyError::InvalidEnvValue(format!(
            "BENCH_HYBRID_LATENCY_SCALE must be unset, \"all\", \"small\", or \"large\" \
             (got {other:?})"
        ))),
    }
}

/// SQL 表層計測モードのコーパス選択（`BENCH_HYBRID_LATENCY_CORPUS`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LatencyCorpusKind {
    NoRefetch,
    TieRefetch,
}

/// `BENCH_HYBRID_LATENCY_CORPUS` から測定対象コーパスの一覧を解決する。
/// [`parse_scale_selection`] と同じ語彙構造（未設定/空/`"all"` は両方）。
pub fn parse_corpus_selection(
    raw: Option<&str>,
) -> Result<Vec<LatencyCorpusKind>, HybridLatencyError> {
    match raw.map(str::trim) {
        None | Some("") | Some("all") => Ok(vec![
            LatencyCorpusKind::NoRefetch,
            LatencyCorpusKind::TieRefetch,
        ]),
        Some("no_refetch") => Ok(vec![LatencyCorpusKind::NoRefetch]),
        Some("tie_refetch") => Ok(vec![LatencyCorpusKind::TieRefetch]),
        Some(other) => Err(HybridLatencyError::InvalidEnvValue(format!(
            "BENCH_HYBRID_LATENCY_CORPUS must be unset, \"all\", \"no_refetch\", or \
             \"tie_refetch\" (got {other:?})"
        ))),
    }
}

/// `BENCH_HYBRID_LATENCY_NUM_DOCS`／`_DIM`／`_VOCAB_SIZE`／`_QUANTIZE_LEVELS` の
/// 共有パーサ（`bench_engine::parse_dim` と同型の bound 付き正整数パーサ）。
/// 環境変数由来の untrusted 値をそのまま `Vec::with_capacity` 等へ渡さない
/// （coding-rust.md「長さフィールドは上限検証してから」）。
pub fn parse_bounded_usize(
    raw: Option<&str>,
    default: usize,
    min: usize,
    max: usize,
    var_name: &str,
) -> Result<usize, HybridLatencyError> {
    let trimmed = raw.map(str::trim);
    let value: usize = match trimmed {
        None | Some("") => return Ok(default),
        Some(s) => s.parse::<usize>().map_err(|_| {
            HybridLatencyError::InvalidEnvValue(format!(
                "{var_name} must be a positive integer (got {s:?})"
            ))
        })?,
    };
    if value < min || value > max {
        return Err(HybridLatencyError::InvalidEnvValue(format!(
            "{var_name} must be in {min}..={max} (got {value})"
        )));
    }
    Ok(value)
}
