//! SQL 表層の実行計画層（TASK-75・TASK-76、対象ビヘイビア: SQL-1, SQL-2, SQL-3, SQL-4,
//! SQL-7。ポインタ: `docs/spec/05-tasks.md` TASK-75・TASK-76・
//! `docs/spec/04-behavior/sql-surface.md`・`docs/spec/04-behavior/rls.md` RLS-5）。
//!
//! 責務境界: [`parser::bind`](crate::sql::parser::bind) が返す [`BoundStatement`] を、
//! 既定順序 **RLS → SCALAR → DISTANCE**、または `HINT ORDER(...)` が指定した順序
//! （[`crate::sql::plan::EvaluationOrder`]）で実行する。順序が実効を持つのは
//! SCALAR と DISTANCE の相対位置のみ（[`crate::sql::plan::ExecutionPlan`] 参照）:
//! SCALAR が先なら候補構築時に等価条件を事前適用し（従来どおり正確に `limit` 件）、
//! DISTANCE が先なら DISTANCE 段の後で等価条件を事後適用する（`limit` 未満になり
//! 得る。under-fetch の救済（オーバーサンプル等）は本モジュールの管轄外）。
//!
//! RLS は **`HINT ORDER` の内容に関係なく**、唯一の実効的な防御である候補構築時の
//! 暗黙事前フィルタ（`VectorArena::build_filtered_with_rows_in_txn` の `predicate`。
//! `WHERE` 句の `visible()` 呼び出し（[`BoundStatement::rls_predicate_present`]）の
//! 有無に**関係なく**無条件に適用する。SQL-3・RLS-7・RLS-8）を必ず経由する。この
//! 事前フィルタの述語は RLS の暗黙適用フック（[`crate::rls::ImplicitRlsHook`]）
//! 経由で取得する（TASK-137・RLS-6, RLS-7）。加えて
//! [`crate::rls::RlsSafetyNet`]（TASK-136・RLS-5）を最終結果へ無条件に適用するが、
//! この安全網は事前フィルタと同じ `arena`（既に `ctx.is_visible` を通過済みの候補
//! 集合）由来のラベルで再判定するため、現状の実行経路では不可視行を追加で落とす
//! ことはない。無効化できない構造にしてあるのは、候補集合の構築元が将来広がった
//! 場合の defense-in-depth としてで、「独立した 2 つの検査が効いている」という
//! 意味ではない（詳細は `plan.rs` のモジュールドキュメント参照）。`HINT ORDER` で
//! RLS 段を後段に置いても、事前フィルタの適用そのものは外れない（security.md P0
//! 「テナント分離の検査を外す/緩める/バイパス経路を作らない」）。安全網通過済みの
//! `hits` は [`crate::rls::RlsVerifiedHits`]（witness 型）としてのみ投影段へ渡り、
//! 生の `Vec<(u64, f64)>` から投影へ到達する経路は型として存在しない。
//!
//! リランク段（Issue #2142・SEARCH-15。`sql::rerank_stage`）は、`EngineCore::with_rerank` で
//! 有効化された起動時設定のときだけ、`Ranking::Hybrid`（recall モード）の文について、
//! 事後 SCALAR フィルタと PRECISION ゲートの後・`RlsSafetyNet::apply` の前で窓内の候補を
//! 並べ替える。off では段自体を通らず、従来の段構成と結果は変わらない。
//!
//! `core.rs::EngineCore::execute_sql`（TASK-75 で追加する固有メソッド。`VectorCore`
//! trait は不変）からのみ呼ばれる想定で、`Storage`・`SearchProvider`・`PolicyContext`
//! を束ねる。

use std::collections::{HashMap, HashSet};

/// ハイブリッド検索の融合段が退避する「slot 番号 → (密順位, 疎順位)」の対応表
/// （SEARCH-17・Issue #2137。`project_rows` が `hybrid_dense_rank()` 等の値を引く）。
type HybridRankMap = HashMap<u64, (Option<u32>, Option<u32>)>;
use std::sync::Arc;

use crate::arena::{ArenaError, VectorArena};
use crate::catalog::{CatalogError, ColumnType, TableSchema};
use crate::core;
use crate::declarative_filter;
use crate::hybrid::{self, HybridError, HybridHit};
use crate::kernel::{KernelError, SearchInput, SearchProvider};
use crate::policy::PolicyContext;
use crate::rls::{ImplicitRlsHook, RlsSafetyNet, RlsVerifiedHits};
use crate::row_codec::{self, RowCodecError, ScalarRef, Value};
use crate::sparse::{DocId, SparseError, SparseIndex};
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::exec_stats::{stage_end, stage_start, ExecStage, ExecStats};
use crate::sql::parser::{
    BoundConflictAction, BoundPredicateDelete, BoundPredicateUpdate, BoundStatement, BoundUpsert,
    BoundUpsertValue, ProjectedColumn, Ranking,
};
use crate::sql::plan::ExecutionPlan;
use crate::sql::udf_call;
use crate::storage::rowid::hit_id_for_response;
use crate::storage::StorageError;

/// `candidate_columns`（RLS/SCALAR 段を通過した可視行のうち、投影で実際に使う
/// スカラー列だけを保持するキャッシュ）が累計で保持してよいバイト数の上限
/// （Issue #56 レビュー指摘対応・codex P1: 1 フィールド最大 4 MiB（`row_codec::MAX_TEXT_FIELD_LEN`）
/// × 候補最大 `arena::MAX_ARENA_ROWS`（100 万行）の組み合わせでは、投影に不要な列まで
/// 複製・保持すると巨大確保に至り得る。`on_visible_row` は投影で使う列のみを保持し、
/// かつ保持前にこの累計上限をアロケーション前に検証する。上限判定の主体は
/// テキスト実体（`Value::Text` の複製バイト数）であり、これが本対応の中心。
/// 加えて、行ごとに必ず確保される `Vec<Value>` 自体の構造体サイズ
/// （`schema.columns.len() * size_of::<Value>()`）も加算する。列数が少ない
/// スキーマでは `MAX_ARENA_ROWS`（100 万行）分でも本上限には遠く及ばないため、
/// この構造体分の加算は「投影列を一切持たない `SELECT id ...` かつ列数が多い
/// スキーマ」の残余リスクを塞ぐ副次的な安全網であり、主たる歯止めではない。
/// `arena::MAX_ARENA_TOTAL_BYTES`
/// と同一の 1 GiB を採用する（256 MiB 等より小さい値にすると、候補行数が多いが
/// 1 行あたりは小さいテーブルへの `LIMIT` 付き正当なクエリを不必要に拒否しうるため、
/// 密ベクタ側の総量上限と同じ桁数に揃えて過度に厳しくしない）。
const MAX_CANDIDATE_SCALAR_BYTES: usize = crate::arena::MAX_ARENA_TOTAL_BYTES;

/// `current` に `add` を加えた累計が `cap` を超えないことを検証してから返す
/// （超過時は [`ArenaError::CapacityExceeded`]。アロケーション前の累計バイト量
/// 検証を 1 箇所に集約するための共通ヘルパー。`on_visible_row` の構造体バイト・
/// テキストバイトの両方の検証で使う）。
fn try_accumulate_budget(current: usize, add: usize, cap: usize) -> Result<usize, ArenaError> {
    let next = current.saturating_add(add);
    if next > cap {
        return Err(ArenaError::CapacityExceeded);
    }
    Ok(next)
}

/// `!scalar_prefilter`（DISTANCE 先行・SCALAR 事後フィルタ）の precision 経路で、
/// `visible_len`（`arena.ids().len()`。`ImplicitRlsHook` で RLS 済みの可視集合件数）
/// が `core::MAX_SEARCH_K` を超えるかどうかを純粋関数として切り出したもの
/// （`sql::exec::execute_statement` の DISTANCE 段呼び出し直前で使う）。超える場合、
/// DISTANCE 段の取得件数 `k_eff` は `MAX_SEARCH_K` へクランプされ、可視集合全体を
/// 対象にした「WHERE を満たす候補の完全な順位列」を構築できなくなる（`MAX_SEARCH_K`
/// 件目より後ろに僅差の Top-2 相当が存在しても取得できず、`precision::apply_gate`
/// が「Top-2 不在＝マージン成立」と誤判定する fail-open 経路になる。codex-review
/// 指摘・PRRT_kwDOUAKASM6cPLHE）。呼び出し元は `true` の場合、DISTANCE 検索自体を
/// 実行せず空集合（fail-closed の通常応答）へ倒す。
fn precision_completeness_unbounded(
    is_precision: bool,
    scalar_prefilter: bool,
    visible_len: usize,
) -> bool {
    is_precision && !scalar_prefilter && visible_len > core::MAX_SEARCH_K
}

/// `on_visible_row`（RLS/SCALAR 段の行フック）専用の、借用 `&str` から `String` への
/// 選択的複製ヘルパー（Issue #56 レビュー指摘対応・codex P1: `decode_scalar_columns`
/// の全列無条件確保を廃し、`row_codec::scan_scalar_columns` の borrow 結果から実際に
/// 必要な列だけを複製する設計へ切り替えた本対応の中心）。累計バイト量
/// （`budget`）を `cap` 超過なら**確保前**に `ArenaError::CapacityExceeded` として拒否し
/// （行単位の上限は `on_visible_row` 側で行構造体分を別途計上する）、確保自体も
/// `String::try_reserve_exact` を使うことで、論理サイズが上限内でもホスト側メモリが
/// 実際に不足した場合に abort ではなく `Err(ArenaError::AllocationFailed)` を返す
/// （`try_clone_text`・`arena.rs::try_reserve_exact` と同方針）。
fn try_alloc_text_for_budget(
    text: &str,
    budget: &mut usize,
    cap: usize,
) -> Result<String, ArenaError> {
    *budget = try_accumulate_budget(*budget, text.len(), cap)?;
    let mut owned = String::new();
    owned.try_reserve_exact(text.len()).map_err(|e| {
        ArenaError::AllocationFailed(format!("failed to reserve scalar text field: {e}"))
    })?;
    owned.push_str(text);
    Ok(owned)
}

/// [`try_alloc_text_for_budget`] の配列列版（Issue #888）。要素本文の合計バイト数
/// （TEXT 要素は文字列長・BOOLEAN 要素は 1 バイト／個）を確保前に予算計上してから
/// [`row_codec::ArrayRef::to_value`] で複製する。`ArrayRef` はすでに走査時
/// （[`row_codec::scan_scalar_columns`]）で構造・UTF-8 を検証済みのため、ここでの
/// 複製自体が失敗するのはメモリ不足時のみ。
fn try_alloc_array_for_budget(
    array_ref: row_codec::ArrayRef<'_>,
    budget: &mut usize,
    cap: usize,
) -> Result<Value, ArenaError> {
    // 要素本文（`payload_bytes`。TEXT 要素の実体を含む）に加え、`Vec<String>`
    // の構造体分（`String` 1 個あたり）も計上する（Issue #888 レビュー指摘:
    // 要素数のみでは可変長 TEXT 要素の実バイト量を捉えられない）。
    let approx_bytes = array_ref
        .payload_bytes()
        .saturating_add((array_ref.count() as usize).saturating_mul(std::mem::size_of::<String>()));
    *budget = try_accumulate_budget(*budget, approx_bytes, cap)?;
    let array_value = array_ref
        .to_value()
        .map_err(|e| ArenaError::AllocationFailed(format!("failed to decode array field: {e}")))?;
    Ok(Value::Array(array_value))
}

/// [`try_alloc_bytes_for_budget`] の `BIT(n)` 版（Issue #2021）。本体バイト数を予算へ計上してから
/// 複製する。借用形は行 codec が検証済みだが、不変条件は所有形への変換で再検証する。
fn try_alloc_bit_for_budget(
    r: crate::bit_string::BitRef<'_>,
    budget: &mut usize,
    cap: usize,
) -> Result<crate::bit_string::BitString, ArenaError> {
    // テキスト展開（n 文字）後の大きさで課金するため、packed 分は下の委譲先が計上し、
    // 展開による増分（ビット数 − packed バイト数）をここで先に計上する。
    let expansion = usize::try_from(r.bit_len())
        .unwrap_or(usize::MAX)
        .saturating_sub(r.as_bytes().len());
    *budget = try_accumulate_budget(*budget, expansion, cap)?;
    let bytes = try_alloc_bytes_for_budget(r.as_bytes(), budget, cap)?;
    crate::bit_string::BitString::from_parts(r.bit_len(), bytes)
        .map_err(|e| ArenaError::AllocationFailed(e.message().to_string()))
}

/// [`try_alloc_bytes_for_budget`] の `HALFVEC(N)` 版（Issue #2014）。検証済みの要素バイト列
/// （`u16` LE の並び）を f16 ビット列へ複製する。投影で f32 へ展開されるため、展開後の大きさ
/// （次元 × 4）で予算へ計上する。
fn try_alloc_halfvec_for_budget(
    body: &[u8],
    budget: &mut usize,
    cap: usize,
) -> Result<Vec<u16>, ArenaError> {
    let expanded = (body.len() / 2).saturating_mul(std::mem::size_of::<f32>());
    *budget = try_accumulate_budget(*budget, expanded, cap)?;
    let mut owned: Vec<u16> = Vec::new();
    owned.try_reserve_exact(body.len() / 2).map_err(|e| {
        ArenaError::AllocationFailed(format!("failed to reserve scalar halfvec field: {e}"))
    })?;
    owned.extend(row_codec::halfvec_bytes_to_bits(body));
    Ok(owned)
}

/// [`try_alloc_bytes_for_budget`] の `INT8VEC(N)` 版（Issue #2018）。検証済みの要素バイト列
/// （1 バイト = 1 要素）を i8 列へ複製する。投影で f32 へ展開されるため、展開後の大きさ
/// （次元 × 4）で予算へ計上する。
fn try_alloc_int8vec_for_budget(
    body: &[u8],
    budget: &mut usize,
    cap: usize,
) -> Result<Vec<i8>, ArenaError> {
    let expanded = body.len().saturating_mul(std::mem::size_of::<f32>());
    *budget = try_accumulate_budget(*budget, expanded, cap)?;
    let mut owned: Vec<i8> = Vec::new();
    owned.try_reserve_exact(body.len()).map_err(|e| {
        ArenaError::AllocationFailed(format!("failed to reserve scalar int8vec field: {e}"))
    })?;
    owned.extend(row_codec::int8vec_bytes_to_values(body));
    Ok(owned)
}

/// [`try_alloc_bytes_for_budget`] の `SPARSEVEC(N)` 版（Issue #2025）。検証済みフレーム本体から
/// 値を複製する。出力時にテキストへ整形されるため、整形後のおおよその大きさ（非ゼロ 1 要素あたり
/// 32 バイト）で予算へ計上する。
fn try_alloc_sparsevec_for_budget(
    body: &[u8],
    budget: &mut usize,
    cap: usize,
) -> Result<crate::sparse_vector::SparseVector, ArenaError> {
    let nnz = body.len().saturating_sub(8) / 8;
    *budget = try_accumulate_budget(*budget, nnz.saturating_mul(32), cap)?;
    row_codec::sparsevec_bytes_to_value(body)
        .map_err(|e| ArenaError::AllocationFailed(format!("failed to copy sparsevec field: {e:?}")))
}

/// [`try_alloc_text_for_budget`] の `BYTEA` 版（Issue #886）。UTF-8 検証が
/// 無い点のみ異なり、累計バイト量の予算管理・確保失敗時の扱いは共有する。
fn try_alloc_bytes_for_budget(
    bytes: &[u8],
    budget: &mut usize,
    cap: usize,
) -> Result<Vec<u8>, ArenaError> {
    *budget = try_accumulate_budget(*budget, bytes.len(), cap)?;
    let mut owned: Vec<u8> = Vec::new();
    owned.try_reserve_exact(bytes.len()).map_err(|e| {
        ArenaError::AllocationFailed(format!("failed to reserve scalar bytea field: {e}"))
    })?;
    owned.extend_from_slice(bytes);
    Ok(owned)
}

// `pool_depth = k_eff.max(既定深さ 200)`（`window` 未指定。取得件数 = `limit + offset`。
// 束縛段が合計を設定値以下に検証済み。Issue #2008）か、`window` 指定時はその値（束縛段が
// `--max-result-rows` 以下を検証済み。Issue #2120。`sql::hybrid_tuning::hybrid_rrf_config`）が常に
// `hybrid::RrfConfig::new` の検証（`1..=hybrid::MAX_POOL_DEPTH`）を通過するのは、
// `bound.limit` の上限（設定可能なハード上限 `MAX_RESULT_ROWS_HARD_CAP`。`sql::parser::bind` が
// 設定値 `<=` ハード上限で検証済み。Issue #1555）が
// `hybrid::MAX_POOL_DEPTH` を超えない場合に限る。両定数は独立に管理されているため、
// 片方だけの変更でこの前提が崩れないようコンパイル時に固定する
// （`row_codec.rs`・`catalog.rs` の既存 `const _: () = assert!(...)` と同方針）。
const _: () = assert!(
    crate::result_limits::MAX_RESULT_ROWS_HARD_CAP <= hybrid::MAX_POOL_DEPTH,
    "sql::exec's hybrid pool_depth derivation assumes MAX_RESULT_ROWS_HARD_CAP <= hybrid::MAX_POOL_DEPTH"
);

// `precision` 時の `k_eff`（SCALAR 事前フィルタ経路: `bound.limit.max(2)`。
// SCALAR 事後フィルタ経路: `arena.dense_len().clamp(2, core::MAX_SEARCH_K)`。
// いずれも「`LIMIT 1` でも Top-2 を取得する」ための下限が `2`）の事後フィルタ側が
// `core::MAX_SEARCH_K`（内部固定の防御上限。明示 `LIMIT` の設定値とは連動しない。
// Issue #1555）の範囲内に収まることをコンパイル時に固定する
// （事後フィルタ経路は `.clamp(2, core::MAX_SEARCH_K)` で明示的にクランプ済みのため、
// `MAX_SEARCH_K < 2` でない限り下限と矛盾しない。事前フィルタ経路の `bound.limit` は
// 設定値 `<=` `MAX_RESULT_ROWS_HARD_CAP` で、上の assert により RRF 設定にも収まる）。
const _: () = assert!(
    2 <= core::MAX_SEARCH_K,
    "sql::exec's precision k_eff derivation assumes core::MAX_SEARCH_K >= 2"
);

/// 検索の取得件数 `k_eff` のうち、文から静的に決まる分を返す（Issue #3051）。非 precision は
/// `LIMIT + OFFSET`、precision の SCALAR 先行は `max(2)`。precision で SCALAR 先行でない場合は可視件数
/// に依存するため `None`（呼び出し側が動的に求める）。実行器（`execute_statement_with_cache`）と
/// EXPLAIN（`core.rs::search_explain_from_bound`）が同じ導出を共有するための単一情報源。
pub(crate) fn static_fetch_k(
    is_precision: bool,
    scalar_prefilter: bool,
    fetch_count: usize,
) -> Option<usize> {
    if !is_precision {
        Some(fetch_count)
    } else if scalar_prefilter {
        Some(fetch_count.max(2))
    } else {
        None
    }
}

/// 投影結果 1 セル。`row_codec::Value` の公開 enum は変更せず、`id` 疑似列
/// （`u64`）を表現するため独自の enum を持つ。
/// **TASK-79（SQL-9）で追加した破壊的変更（BREAKING CHANGE）**: `Float`・`Bool`
/// variant を追加した（宣言的 UDF・組み込み関数呼び出しの結果列。`row_codec::Value`
/// は変更しない方針を踏襲する）。
#[derive(Debug, Clone, PartialEq)]
pub enum Cell {
    Null,
    Integer(u64),
    Text(String),
    Vector(Vec<f32>),
    /// 式項目（TASK-79・SQL-9）の `Scalar` 型評価結果。
    Float(f64),
    /// 式項目（TASK-79・SQL-9）の `Bool` 型評価結果。BOOLEAN 列（TABLE-13・
    /// TASK-196、Issue #883）の投影結果もこの variant を共有する。
    Bool(bool),
    /// `INTEGER`／`BIGINT` 列の投影結果（Issue #881・TABLE-13・TASK-196）。
    /// 既存の `Integer(u64)`（疑似列 `id`・`COUNT` 用）とは意味が異なるため
    /// 別 variant とする。`INTEGER` 列は `i64::from` で無損失に格上げして格納する。
    SignedInteger(i64),
    /// `DATE` 列の投影結果（TABLE-13・TASK-197、Issue #884）。1970-01-01 起点の
    /// 日数。テキスト整形は [`crate::datetime::format_date`] に委譲する。
    Date(i32),
    /// `TIMESTAMP` 列の投影結果（TABLE-13・TASK-197、Issue #884）。1970-01-01
    /// 00:00:00 起点のマイクロ秒（タイムゾーンなし）。テキスト整形は
    /// [`crate::datetime::format_timestamp`] に委譲する。
    Timestamp(i64),
    /// `TIME` 列の投影結果（TABLE-32・Issue #1569）。0 時起点のマイクロ秒
    /// （タイムゾーンなし）。テキスト整形は [`crate::datetime::format_time`] に委譲する。
    Time(i64),
    /// `TIMESTAMPTZ` 列の投影結果（TABLE-33・Issue #1574）。UTC の 1970-01-01 起点
    /// マイクロ秒。テキスト整形は [`crate::datetime::format_timestamptz`] に委譲する
    /// （セッション TimeZone での表示は #1575）。
    TimestampTz(i64),
    /// `INTERVAL` 列の投影結果（TABLE-34・Issue #1579）。月・日・マイクロ秒の三要素。
    /// テキスト整形は [`crate::datetime::format_interval`] に委譲する。
    Interval(crate::datetime::Interval),
    /// `BIT(n)` 列の投影結果（TABLE-48・Issue #2021）。テキスト整形は
    /// [`crate::bit_string::BitString::format_text`]（`0`／`1` の並び）に委譲する。
    Bit(crate::bit_string::BitString),
    /// `SPARSEVEC(N)` 列の値（TABLE-47・Issue #2025）。テキスト出力は
    /// [`crate::sparse_vector::SparseVector::format_text`]（`{1:1,3:2}/5`）。`Text` や `Vector` を
    /// 流用しない（式・集合演算・サブクエリの値族判定で比較を通してしまうのを防ぐ fail-closed）。
    SparseVec(crate::sparse_vector::SparseVector),
    /// 配列列（TABLE-14・TASK-198、Issue #888）の投影結果。
    Array(row_codec::ArrayValue),
    /// `BYTEA` 列の投影結果（Issue #886）。
    Bytes(Vec<u8>),
    /// `JSON`／`JSONB` 列の投影結果（TABLE-14・TASK-198、Issue #889）。格納テキスト
    /// をそのまま保持する（`JSON` 列は入力テキスト・`JSONB` 列は正規化済みテキスト。
    /// wire のテキスト表現はこれをそのまま出力する）。
    Json(String),
    /// `NUMERIC` 列の投影結果（TABLE-13〔検討中〕・TASK-197、Issue #885）。
    /// 正規テキスト表現は [`crate::numeric::Decimal`] の `Display` を参照。
    Numeric(crate::numeric::Decimal),
    /// `UUID` 列の投影結果（TABLE-13〔検討中〕・TASK-197、Issue #887）。
    /// 正規テキスト表現は [`crate::uuid::Uuid`] の `Display` を参照。
    Uuid(crate::uuid::Uuid),
    /// 再帰 CTE の `SEARCH ... SET` 順序列（幅優先）の値（SQL-35・Issue #2213）。PostgreSQL の
    /// `record` 相当で、フィールドは `(深さ, BY 列の値...)`。`sql::recursive_eval` だけが構築し、
    /// 表への保存・行 codec・JOIN キー・集合演算などの経路へは到達させない（到達したら fail-closed）。
    /// フィールドに `Record`／`RecordArray` を入れ子にしない。
    Record(Vec<Cell>),
    /// 再帰 CTE の `SEARCH DEPTH FIRST` 順序列の値（SQL-35・Issue #2213）。PostgreSQL の
    /// `record[]` 相当で、要素は「根から当該行までの BY 列の行値」。`Record` と同じ到達制約。
    RecordArray(Vec<Vec<Cell>>),
}

/// 投影結果の列メタデータ。`Id` は疑似列（`ColumnType` を持たない）。
///
/// **TASK-79（SQL-9）で追加した破壊的変更（BREAKING CHANGE）**: `Computed` variant を
/// 追加した。
///
/// **Issue #1173 で追加した破壊的変更（BREAKING CHANGE）**: `Computed` variant に
/// `ty: Option<ColumnType>` フィールドを追加した（集計結果・式列の静的な結果型。
/// wire-server が型 OID を公告する根拠。WIRE-13・TABLE-13 のポインタ）。
#[derive(Debug, Clone, PartialEq)]
pub enum ColumnMeta {
    Id,
    /// 別名付き疑似列 `id`（Issue #1540・SQL-42 の査読対応）。wire 上の型は `Id` と同じ
    /// numeric で公告するが、サブクエリの値族判定では別名なしの `Id` と同じ整数族として
    /// 扱うため、`Computed { Numeric }` とは別 variant で由来を保持する。
    AliasedId {
        name: String,
    },
    Scalar {
        name: String,
        ty: ColumnType,
    },
    /// 式項目（TASK-79・SQL-9）・集計結果列。`ty` は束縛時に確定する静的な結果型
    /// （Issue #1173）。`Some(t)` の列は wire 上で `Scalar { ty: t }` と同じ型
    /// OID で公告される。`None` は静的な型を持たない（ベクトル式など）ことを表し、
    /// wire では `text` にフォールバックする。
    Computed {
        name: String,
        ty: Option<ColumnType>,
    },
    /// 再帰 CTE の `SEARCH ... SET` 順序列の結果列（SQL-35・Issue #2213）。`array` が偽なら
    /// `record`（幅優先。`fields` は `[BIGINT, BY 列の型...]`）、真なら `record[]`（深さ優先。
    /// `fields` は BY 列の型）。`None` のフィールドは行 id 型の列（セルは `Cell::Integer(u64)`）。
    /// `ColumnType`（カタログ型）へは足さず、表へ保存される経路を作らない。
    Record {
        name: String,
        fields: Vec<Option<ColumnType>>,
        array: bool,
    },
}

/// 式列の [`ColumnMeta`] を作る（Issue #1173・#1539）。
///
/// 通常 SELECT 投影（`execute_statement`）・スキャン投影（`sql::scan`）・
/// Describe（`sql::describe::projected_columns`）が共有する唯一の写像。型は束縛時に
/// 確定した結果列型 `result_ty`（[`crate::sql::udf_call::expr_result_column_type`]。
/// 整数算術は `Integer`／`BigInt`、単精度は `Real`、それ以外は `Double`・`Boolean`・
/// `Text`・`Date`・`Timestamp`）をそのまま公告する。`None`（`Vector` 式）は静的な
/// `ColumnType` を持たない（`VECTOR(N)` の次元が式から決まらない）ため wire では text
/// フォールバックになる。実行時セルは [`scalar_cell_for`] が同じ `result_ty` から作る。
pub(crate) fn computed_column_meta(name: &str, result_ty: &Option<ColumnType>) -> ColumnMeta {
    ColumnMeta::Computed {
        name: name.to_string(),
        ty: result_ty.clone(),
    }
}

/// [`ColumnMeta::AliasedId`] が wire 上・型比較で公告する静的型（疑似列 `id` と同じ numeric）。
pub(crate) static ALIASED_ID_TYPE: ColumnType = ColumnType::Numeric {
    precision: 20,
    scale: 0,
};

/// 別名付き疑似列 `id`（`ProjectedColumn::AliasedId`。Issue #1540・SQL-42）の結果列メタ。
/// `ColumnMeta::Id` は名前を持てないため、専用の [`ColumnMeta::AliasedId`] で別名を公告する
/// （wire 上の型 OID は `Id` と同じ numeric。サブクエリの値族判定では整数族を維持する。
/// JOIN 経路の `meta_with_alias` と同じ写像。通常 SELECT・スキャン・Describe が共有する）。
pub(crate) fn aliased_id_column_meta(name: &str) -> ColumnMeta {
    ColumnMeta::AliasedId {
        name: name.to_string(),
    }
}

/// 式のスカラー評価値（f64）を結果列型に合わせたセルへ変換する（Issue #1539・SQL-42）。
/// `Integer`／`BigInt` は整数値を `Cell::SignedInteger` に、それ以外は従来どおり
/// `Cell::Float`。整数列型で値が整数でない・範囲外なのは束縛段の不変条件違反なので
/// `Internal`（fail-closed。panic しない）。通常 SELECT・スキャン・`FROM` なし SELECT の
/// 3 経路が共有する。
pub(crate) fn scalar_cell_for(
    v: f64,
    result_ty: Option<&ColumnType>,
) -> Result<Cell, SqlSurfaceError> {
    const EXACT_MAX: f64 = 9_007_199_254_740_992.0; // 2^53
    let invariant = |detail: &str| SqlSurfaceError::Internal {
        detail: detail.to_string(),
    };
    match result_ty {
        // `CAST(.. AS smallint)` の結果列（Issue #1591）。範囲は束縛段が保証する不変条件。
        Some(ColumnType::SmallInt) => {
            if v.is_finite() && v.fract() == 0.0 && v.abs() <= f64::from(i16::MAX) + 1.0 {
                let i = i16::try_from(v as i64)
                    .map_err(|_| SqlSurfaceError::numeric_out_of_range("smallint out of range"))?;
                Ok(Cell::SignedInteger(i64::from(i)))
            } else {
                Err(invariant("smallint projection value is not an int2"))
            }
        }
        Some(ColumnType::Integer) => {
            if v.is_finite() && v.fract() == 0.0 && v.abs() <= f64::from(i32::MAX) + 1.0 {
                // `abs(int4 の最小値)` のように、整数として正しいが型の範囲を 1 だけ超える値は
                // PostgreSQL と同じ `22003`（束縛段の不変条件違反ではない。Issue #1812）。
                let i = i32::try_from(v as i64)
                    .map_err(|_| SqlSurfaceError::numeric_out_of_range("integer out of range"))?;
                Ok(Cell::SignedInteger(i64::from(i)))
            } else {
                Err(invariant("integer projection value is not an int4"))
            }
        }
        Some(ColumnType::BigInt) => {
            if v.is_finite() && v.fract() == 0.0 && v.abs() <= EXACT_MAX {
                Ok(Cell::SignedInteger(v as i64))
            } else {
                Err(invariant("bigint projection value is not an exact int8"))
            }
        }
        _ => Ok(Cell::Float(v)),
    }
}

/// 投影結果 1 行。
#[derive(Debug, Clone, PartialEq)]
pub struct ResultRow {
    pub id: u64,
    pub score: f64,
    pub cells: Vec<Cell>,
}

/// `EngineCore::execute_sql` の成功応答。
#[derive(Debug, Clone, PartialEq)]
pub struct QueryResult {
    pub columns: Vec<ColumnMeta>,
    pub rows: Vec<ResultRow>,
}

/// `EngineCore::execute_insert_sql` の成功応答（SQL-10、TASK-80）。行形 `INSERT` は
/// 単一行 `VALUES (...)` では `rows_affected` が常に `1` になるが、複数行
/// `VALUES (...), (...)`（SQL-16・TASK-190）では束縛した行数がそのまま
/// `rows_affected` になる（`INSERT 0 N` 相当の wire 応答〔TASK-73〕へ写像しやすい
/// よう件数フィールドとして保持する設計は不変）。ファイル形 `INSERT`
/// （TASK-120・INDEX-1, INDEX-2）は複数チャンク行を書き込むため `incremental` に
/// 計測・件数を保持し、行形では常に `None`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InsertOutcome {
    pub rows_affected: u64,
    pub incremental: Option<crate::incremental::IndexOutcome>,
}

/// `EngineCore::execute_truncate_sql` の成功応答（SQL-22、TASK-193）。削除件数を
/// 一切返さない契約（SQL-22。自テナント件数であっても再送側が件数推定に使えない
/// ようにする設計）を型で表現するタグ中心の応答。公開フィールドは持たず、
/// 将来の拡張余地を残すため `#[non_exhaustive]` にする。
///
/// `CASCADE`（SQL-48 (2)、Issue #1644）で連鎖して加わった表名だけを [`Self::cascaded`] で
/// 返す（カタログ上の表名のみ。行数・テナント情報は含めない）。wire 層が NOTICE を送る際の
/// 材料で、RESTRICT では常に空。**BREAKING CHANGE**: `Copy` を外した。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct TruncateOutcome {
    cascaded: Vec<String>,
}

impl TruncateOutcome {
    /// CASCADE で連鎖して対象に加わった表（決定的な順序。明示した表は含まない）。
    pub fn cascaded(&self) -> &[String] {
        &self.cascaded
    }
}

/// `EngineCore::execute_delete_sql` の成功応答（SQL-18、TASK-191、#867）。
/// 単一行・`id` 等価指定形（[`execute_delete`]）では `rows_affected` は `0`
/// または `1` のいずれかになる——他テナント保持 id・未存在 id への削除要求は
/// [`execute_delete`] のドキュメント参照のとおり `0` へ写像し、対象行の
/// 有無（他テナント所有か未存在か）を応答から一切区別しない（RLS-9・RLS-10。
/// security.md「エラー・ログ経由で他テナントのデータ・存在情報を漏らさない」）。
///
/// 述語形（SQL-19・TASK-192、Issue #871。[`execute_predicate_delete`]）では
/// `rows_affected` は一致した自テナント所有かつ可視の行の件数をそのまま表す（同じく
/// 他テナント行・不可視行は候補にすら含まれない）。呼び出し元
/// `core.rs::EngineCore::dml_limits.max_affected_rows`（`Option<NonZeroUsize>`。
/// Issue #997 オーナー判断の改訂〔2026-09-27〕で既定 `None`＝上限なしへ変更）が
/// `Some(limit)` の場合は `0..=limit.get()`、`None` の場合は
/// `crate::tenant::MAX_SCANNED_ROWS`（総走査行数上限）が資源上限として働く。
///
/// `rows_affected` は自テナントの結果を表すのみのため、`TruncateOutcome` と
/// 異なり露出しても再送側の件数推定材料にはならない（`INSERT 0 <rows>` と
/// 同じ pg 互換タグ `DELETE <rows>` へ写像する。`wire-server::simple_query`
/// 参照）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeleteOutcome {
    pub rows_affected: u64,
}

/// `RETURNING` 句（Issue #873・#1182・SQL-21）付き `INSERT`（UPSERT を含む）／
/// `UPDATE`／`DELETE` の成功応答。
/// `rows_affected` は既存の `InsertOutcome`／`DeleteOutcome` と同じ意味（実際に
/// 変更した行数）で、`result.rows.len()` とは**独立**の値である——RLS 再判定
/// （[`crate::policy::PolicyContext::is_visible`]。多層防御）で書き込み本人にも
/// 不可視な行は `result.rows` から除外されるため、`rows.len() < rows_affected`
/// になりうる（`PolicyContext::new`〔`Public` のみ可視〕で `Private` 行を
/// `RETURNING` した場合など）。`CommandComplete` のタグ（`INSERT 0 <n>` 等）は
/// 必ず `rows_affected` を使い、`result.rows.len()` を使わない
/// （`wire-server::simple_query` 参照）。
#[derive(Debug, Clone, PartialEq)]
pub struct ReturningOutcome {
    pub command: crate::sql::returning::DmlCommand,
    pub rows_affected: u64,
    pub result: QueryResult,
}

/// `EngineCore::execute_sql_in_session` の `UPDATE` が成功したことを示す応答。
/// 単一行・`id` 完全一致形（SQL-17・TASK-191、Issue #865。
/// [`execute_update`]・`EngineCore::execute_update_sql` 経由）・述語形
/// （SQL-19・TASK-192、Issue #871。[`execute_predicate_update`]・
/// `EngineCore::execute_predicate_update_form` 経由）の両方がこの型を共有する。
/// `TruncateOutcome` とは異なり `UPDATE` は pg 互換の `CommandComplete` タグ
/// （`UPDATE <n>`）が更新行数を要求するため、`rows_affected` を保持する。
///
/// 単一行形: 対象行が他テナントの行・未存在 id・RLS 可視集合外のいずれであっても
/// `Ok(UpdateOutcome { rows_affected: 0 })` を返す（区別しない。
/// `tenant::update_row_columns_unchecked` ドキュメント参照）。
///
/// 述語形: `rows_affected` は一致した自テナント所有かつ可視の行の件数をそのまま表す
/// （他テナント行・不可視行は候補にすら含まれない。[`DeleteOutcome`] の
/// 述語形と同じ意味論。`EngineCore::dml_limits.max_affected_rows` の
/// `Some`/`None` に応じた範囲・資源上限の扱いも同じ）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpdateOutcome {
    pub rows_affected: u64,
}

/// `MERGE`（SQL-79・Issue #3353）の実行結果。`rows_affected` は UPDATE と DELETE で実際に変更した行数の合計
/// （DO NOTHING・どの WHEN 句にも当たらなかった組は含めない）。応答のコマンドタグは `MERGE <n>`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MergeOutcome {
    pub rows_affected: u64,
}

impl From<RowCodecError> for SqlSurfaceError {
    /// スカラーペイロードのデコード失敗は、格納済みデータの破損・実装バグの
    /// いずれかであり、SQL 入力自体の不正ではないため fail-closed に `XX000` へ
    /// 丸め込む（他テナントの行内容をエラー経由で漏らさない。security.md 準拠）。
    fn from(_e: RowCodecError) -> Self {
        SqlSurfaceError::Internal {
            detail: "scalar payload decode failed".to_string(),
        }
    }
}

/// `arena::build_filtered_with_rows` の RLS/SCALAR 段が返す `ArenaError` を SQL 表層の
/// エラー契約へ写像する。テーブル不在は `42P01`、容量上限超過は `54000`、それ以外
/// （データ破損・実装バグ）は `XX000` に丸め込む（他テナントの存在情報を漏らさない）。
fn map_arena_error(table: &str, e: ArenaError) -> SqlSurfaceError {
    match e {
        ArenaError::Catalog(CatalogError::TableNotFound(_)) => SqlSurfaceError::UndefinedTable {
            name: table.to_string(),
        },
        ArenaError::CapacityExceeded => {
            SqlSurfaceError::payload_too_large("candidate set exceeds arena capacity")
        }
        // TASK-79（SQL-9）: `WHERE` 式述語の評価（`sql::udf_call::eval`）が 0 除算・
        // 非有限値等で fail-closed に拒否した場合（`expr_eval_error_to_arena` 参照）。
        // データ破損・実装バグ（`Storage`/`Catalog`/`InvalidDim`/`DimMismatch`/
        // `AllocationFailed`）とは異なり、入力値に起因する「受理構文だが値が不正」
        // として `22000` へ写像する（`sql::parser::bind_in_session` の他の
        // `InvalidInput` と同じ分類）。
        ArenaError::InvalidInput(detail) => SqlSurfaceError::invalid_input(detail),
        // Issue #1163: 0 除算は `22012`、算術あふれは `22003` を往復で保つ。
        ArenaError::DivisionByZero(detail) => SqlSurfaceError::division_by_zero(detail),
        ArenaError::SubstringError(detail) => SqlSurfaceError::substring_error(detail),
        ArenaError::InvalidArgumentForLogarithm(detail) => {
            SqlSurfaceError::invalid_argument_for_logarithm(detail)
        }
        ArenaError::NumericOutOfRange(detail) => SqlSurfaceError::numeric_out_of_range(detail),
        // Issue #1953: 構築中の協調キャンセルポイントが検出した中断は `57014` のまま返す（`XX000`
        // へ丸めない）。`expr_eval_error_to_arena` の `QueryCanceled` 腕との往復。
        ArenaError::Interrupted(reason) => SqlSurfaceError::QueryCanceled { reason },
        // 自テナントの可視行に NULL の VECTOR（空 embedding）がある表の検索は、kNN からの NULL
        // 行除外（Issue #2043）が入るまで `0A000` で拒否する過渡措置（Issue #2042・TABLE-26。
        // #2043 でこの腕は除外ロジックに置き換える。可視性判定は decode より前なので他テナントの
        // NULL 行はここへ到達しない）。
        ArenaError::DimMismatch { found: 0, .. } => SqlSurfaceError::FeatureNotSupported {
            detail: "search over a table with NULL vector rows is not supported yet".to_string(),
        },
        ArenaError::Storage(_)
        | ArenaError::Catalog(_)
        | ArenaError::InvalidDim
        | ArenaError::DimMismatch { .. }
        | ArenaError::AllocationFailed(_) => SqlSurfaceError::Internal {
            detail: "arena build failed".to_string(),
        },
    }
}

/// `sql::udf_call::eval` が返す [`SqlSurfaceError`] を、`on_visible_row`（行フック。
/// 戻り値が [`ArenaError`] に固定されている）から返せる形へ写像する（TASK-79・
/// SQL-9）。`map_arena_error` がこの逆写像（`ArenaError` → `SqlSurfaceError`）を
/// 呼び出し元で行い、`22000`／`22003`／`22012`／`54000` の wire_code を保つ（`arena.rs` は sql 表層の
/// 型に依存しないため、両関数の対で往復させる）。
fn expr_eval_error_to_arena(e: SqlSurfaceError) -> ArenaError {
    match e {
        SqlSurfaceError::PayloadTooLarge { detail } => {
            let _ = detail;
            ArenaError::CapacityExceeded
        }
        SqlSurfaceError::InvalidInput { detail } => ArenaError::InvalidInput(detail),
        SqlSurfaceError::DivisionByZero { detail } => ArenaError::DivisionByZero(detail),
        SqlSurfaceError::SubstringError { detail } => ArenaError::SubstringError(detail),
        SqlSurfaceError::InvalidArgumentForLogarithm { detail } => {
            ArenaError::InvalidArgumentForLogarithm(detail)
        }
        SqlSurfaceError::NumericOutOfRange { detail } => ArenaError::NumericOutOfRange(detail),
        // Issue #1953: `WHERE` 内の副問い合わせ・関数評価が検出した中断（`57014`）を `XX000` に丸めない。
        SqlSurfaceError::QueryCanceled { reason } => ArenaError::Interrupted(reason),
        other => ArenaError::Storage(StorageError::Codec(other.to_string())),
    }
}

/// `candidate_columns[slot]`（`on_visible_row` が `needed_column_indices` に
/// 含まれる列だけ実値を保持し、それ以外は `Value::Null` で埋めた `Vec<Value>`）
/// から、DISTANCE 段の後（`sql::exec::execute_statement_with_cache` の
/// SCALAR 事後フィルタ）で `row_codec::ScalarRef` へ再構成する（TASK-208・
/// Issue #912/#913、codex-review 指摘対応）。
///
/// **前提（呼び出し元が保証する不変条件）**: `values` の各要素は
/// `needed_column_indices` に含まれる列のみが `on_visible_row` の生の
/// `scan_scalar_columns` 結果をそのまま複製した値で、それ以外は
/// `Value::Null`（投影・フィルタのいずれにも不要な列。実 NULL とは限らない）
/// である。本関数は `needed_column_indices` に含まれない列へは呼ばれない
/// 契約（呼び出し元が `bound.or_filters`／`bound.expr_filter_programs` が
/// 参照する列だけを対象にする）ため、`Value::Null` は常に「実 NULL」と解釈して
/// 安全（`is_null` 判定・SCALAR 事後フィルタの唯一の消費者である宣言的フィルタ
/// ・式述語の双方がこの契約を前提にする）。
///
/// `Value::Integer`／`BigInt` は主要な `codex-review` 指摘の対象（`IS NULL` の
/// fail-open）で、実値をそのまま `Some(ScalarRef::Integer/BigInt)` へ写す
/// （`None` へ丸めない）。`Value::Array` は正準ペイロード（`array_payload_scratch`
/// が行ごとに組み立てたスクラッチ）への借用から本物の `ArrayRef` を再構成する
/// （Issue #1193: 配列等価述語〔`FilterOp::ArrayEquals`／`InArray`〕が内容を読むため、
/// 空プレースホルダで「非 NULL」だけを表す従来方式は fail-open になる）。
/// `Value::Vector` は `scan_scalar_columns` が常に `None` を返す列（実体は
/// `arena` 経由）のため到達しない契約だが、防御的に `None` へ倒す。
fn candidate_value_to_scalar_ref<'a>(
    value: &'a Value,
    array_payload: Option<&'a [u8]>,
) -> Option<ScalarRef<'a>> {
    match value {
        Value::Null | Value::Vector(_) => None,
        Value::Text(t) => Some(ScalarRef::Text(t.as_str())),
        Value::Integer(v) => Some(ScalarRef::Integer(*v)),
        Value::BigInt(v) => Some(ScalarRef::BigInt(*v)),
        Value::Real(v) => Some(ScalarRef::Real(*v)),
        Value::Double(v) => Some(ScalarRef::Double(*v)),
        Value::Bool(v) => Some(ScalarRef::Bool(*v)),
        Value::Date(v) => Some(ScalarRef::Date(*v)),
        Value::Timestamp(v) => Some(ScalarRef::Timestamp(*v)),
        Value::Time(v) => Some(ScalarRef::Time(*v)),
        Value::TimestampTz(v) => Some(ScalarRef::TimestampTz(*v)),
        Value::Interval(v) => Some(ScalarRef::Interval(*v)),
        Value::Bit(v) => Some(ScalarRef::Bit(v.as_bit_ref())),
        // HALFVEC は f16 ビット列を LE で並べたペイロード（`array_payload_scratch` が行ごとに組み立てた
        // スクラッチ）の借用から本物の `ScalarRef::HalfVec` を再構成する（Issue #2016: ANN 経路の
        // 投影・WHERE の HALFVEC 距離式が読む）。スクラッチが無い場合は NULL 扱い（`None`）にせず、
        // 型不一致の `Bytes(&[])` を返して fail-closed にする（Issue #2014）。
        Value::HalfVec(_) => Some(match array_payload {
            Some(payload) => ScalarRef::HalfVec(payload),
            None => ScalarRef::Bytes(&[]),
        }),
        // INT8VEC も同じ理由で型不一致の `Bytes(&[])` を返して fail-closed にする（Issue #2018）。
        Value::Int8Vec(_) => Some(ScalarRef::Bytes(&[])),
        // SPARSEVEC も同じ理由で型不一致の `Bytes(&[])` を返して fail-closed にする（Issue #2025）。
        Value::SparseVec(_) => Some(ScalarRef::Bytes(&[])),
        Value::Bytes(b) => Some(ScalarRef::Bytes(b.as_slice())),
        Value::Json(t) => Some(ScalarRef::Json(t.as_str())),
        Value::Enum(label) => Some(ScalarRef::Enum(label.as_str())),
        Value::Numeric(d) => Some(ScalarRef::Numeric(*d)),
        Value::Uuid(u) => Some(ScalarRef::Uuid(*u)),
        Value::Array(a) => {
            // スクラッチが無い場合は `None`（NULL 扱い）ではなく、配列述語が UNKNOWN と
            // する型不一致の `Bytes(&[])` を返す（fail-closed）。
            let Some(payload) = array_payload else {
                return Some(ScalarRef::Bytes(&[]));
            };
            let Ok(count) = u32::try_from(a.len()) else {
                return Some(ScalarRef::Bytes(&[]));
            };
            Some(ScalarRef::Array(row_codec::ArrayRef::from_owned(
                a.elem(),
                count,
                a.frame_flags(),
                payload,
            )))
        }
    }
}

/// 候補行の `Value::Array`・`Value::HalfVec` を [`candidate_value_to_scalar_ref`] が借用する
/// ペイロードへエンコードしたスクラッチ（列位置ごとに `Some`／`None`）。配列は正準ペイロード、
/// HALFVEC は f16 ビット列の LE 並び（Issue #2016）。行ごとに高々 1 列あたり
/// `MAX_ARRAY_PAYLOAD_LEN` バイト（配列）／宣言次元 × 2 バイト（HALFVEC。Top-k 行のみが対象）。
pub(crate) fn array_payload_scratch(
    values: &[Value],
) -> Result<Vec<Option<Vec<u8>>>, SqlSurfaceError> {
    values
        .iter()
        .map(|v| match v {
            Value::Array(a) => {
                let mut payload = Vec::new();
                row_codec::write_array_elements_payload(&mut payload, a)
                    .map(|()| Some(payload))
                    .map_err(|_| SqlSurfaceError::Internal {
                        detail: "candidate array column could not be re-encoded".to_string(),
                    })
            }
            Value::HalfVec(bits) => {
                let mut payload = Vec::new();
                payload
                    .try_reserve_exact(bits.len().saturating_mul(2))
                    .map_err(|_| {
                        SqlSurfaceError::payload_too_large(
                            "halfvec payload exceeds available memory",
                        )
                    })?;
                for b in bits {
                    payload.extend_from_slice(&b.to_le_bytes());
                }
                Ok(Some(payload))
            }
            _ => Ok(None),
        })
        .collect()
}

/// 候補行の値列を `ScalarRef` ビューへ変換する（`scratch` は
/// [`array_payload_scratch`] の戻り値で、`values` と同じ添字を持つ）。
pub(crate) fn candidate_scalar_view<'a>(
    values: &'a [Value],
    scratch: &'a [Option<Vec<u8>>],
) -> Vec<Option<ScalarRef<'a>>> {
    values
        .iter()
        .enumerate()
        .map(|(i, v)| candidate_value_to_scalar_ref(v, scratch.get(i).and_then(|p| p.as_deref())))
        .collect()
}

/// 文の期限を確認する行間隔（`exact_full_scan` の全走査ループ。Issue #1953 と同じ流儀）。
const FULL_SCAN_DEADLINE_STRIDE: usize = 4096;

/// 距離順の厳密全走査（Issue #2009 の `DESC`、Issue #2242 の `LIMIT` 省略）。`sql::exec` の
/// DISTANCE 段から呼ばれ、ANN 索引・[`SearchProvider`] を通さない（カスタム provider が近似でも
/// 厳密さを保つため）。`farthest_first` が `true` なら遠い順（`DESC`）、`false` なら近い順。
///
/// `slots` は通常経路と同じ候補（アリーナの行番号。スカラー索引の候補マスクがあればその行番号）。
/// 返す `(slot, 距離値)` は演算子の距離値そのもの（Issue #1991。DISTANCE 段の出力は距離昇順の規約）。
/// - `DistanceKind::Cosine`（`<=>`）: `1 - cos`（f64）。ゼロノルム等の NaN 行は除外せず、近い順では
///   末尾・遠い順では先頭に置き、`k` の枠も消費する（SQL-33 (3)）。通常経路の
///   `SearchProvider::search_cosine` と同じ式（`cosine_distance_from_parts`）で求める。
/// - `DistanceKind::NegativeInnerProduct`（`<#>`）: 内積スコアの符号反転（`-dot`）。非有限スコアの
///   行は通常経路（`CpuScalarProvider`）と同じく除く。
///
/// 範囲外の行を除く規約は通常経路と同じ。選出は近い順が `AscDistanceTopK`／`TopKSelector`、
/// 遠い順が `select_farthest_distance_k`／`select_farthest_k`（同点は順序キー昇順）。走査量は
/// アリーナの既存上限（`MAX_ARENA_ROWS`／総バイト数）で閉じており、新しい打ち切りは持たない。
/// 保持件数は高々 `k` 件で、事前確保は `k` に依存させない。長い走査は期限を確認する。
/// L2／L1 は実行入口が拒否済みで到達しない（到達したら `Internal` で fail-closed）。
fn exact_full_scan(
    arena: &crate::arena::VectorArena,
    slots: &[u64],
    query: &[f32],
    k: usize,
    farthest_first: bool,
    kind: crate::sql::lexer::DistanceKind,
) -> Result<Vec<(u64, f64)>, SqlSurfaceError> {
    use crate::sql::lexer::DistanceKind;
    let dim = arena.dim() as usize;
    if query.len() != dim {
        return Err(map_kernel_error(KernelError::DimMismatch {
            expected: arena.dim(),
            found: query.len(),
        }));
    }
    if query.iter().any(|v| !v.is_finite()) {
        return Err(map_kernel_error(KernelError::NonFiniteQuery));
    }
    if k == 0 || slots.is_empty() {
        return Ok(Vec::new());
    }
    if !matches!(
        kind,
        DistanceKind::Cosine | DistanceKind::NegativeInnerProduct
    ) {
        return Err(SqlSurfaceError::Internal {
            detail: "exact scan reached with an unconnected distance kind".to_string(),
        });
    }
    let vectors = arena.vectors();
    let deadline = crate::interrupt::current_deadline();
    deadline.check()?;
    // 期限超過は選出器へ流す反復子の中で検知し、走査を止めてから呼び出し元へ返す（途中までの
    // 結果は返さない）。
    let mut failure: Option<SqlSurfaceError> = None;
    let mut visited: usize = 0;
    let rows = slots
        .iter()
        .map_while(|&slot| {
            visited = visited.saturating_add(1);
            if visited.is_multiple_of(FULL_SCAN_DEADLINE_STRIDE) {
                if let Err(e) = deadline.check() {
                    failure = Some(e);
                    return None;
                }
            }
            Some(slot)
        })
        .filter_map(|slot| {
            let start = usize::try_from(slot).ok()?.checked_mul(dim)?;
            let end = start.checked_add(dim)?;
            Some((slot, vectors.get(start..end)?))
        });
    let out: Vec<(u64, f64)> = match kind {
        DistanceKind::Cosine => {
            let q_norm_sq = crate::kernel::dot(query, query);
            let candidates = rows.map(|(slot, v)| crate::kernel::DistanceHit {
                id: slot,
                distance: crate::kernel::cosine_distance_from_parts(
                    crate::kernel::dot(v, query),
                    crate::kernel::dot(v, v),
                    q_norm_sq,
                ),
            });
            let hits = if farthest_first {
                crate::kernel::select_farthest_distance_k(candidates, k)
            } else {
                let mut selector = crate::kernel::AscDistanceTopK::new(k);
                for hit in candidates {
                    selector.push(hit);
                }
                selector.into_sorted_vec()
            };
            hits.into_iter().map(|h| (h.id, h.distance)).collect()
        }
        _ => {
            let candidates = rows.filter_map(|(slot, v)| {
                let score = crate::kernel::dot(v, query);
                score
                    .is_finite()
                    .then_some(crate::kernel::CandidateHit { id: slot, score })
            });
            let hits = if farthest_first {
                crate::kernel::select_farthest_k(candidates, k)
            } else {
                let mut selector = crate::kernel::TopKSelector::new(k);
                for hit in candidates {
                    selector.push(hit);
                }
                selector.into_sorted_vec()
            };
            hits.into_iter()
                .map(|h| (h.id, -(f64::from(h.score))))
                .collect()
        }
    };
    if let Some(e) = failure {
        return Err(e);
    }
    deadline.check()?;
    Ok(out)
}

/// HNSW（内積グラフ。正規化済み入力の契約。`docs/design/hnsw-search.md`）が返した `<=>` の候補を、
/// 厳密なコサイン距離（`1 - cos`）で再採点して距離昇順（同点は順序キー昇順・NaN は末尾）に並べ直す
/// （Issue #1991・SQL-33 (1)(3)(5)）。`hits` の `id` はアリーナのスロット番号。範囲外のスロットは
/// 索引・マージの不整合を意味するので黙って落とさず `Internal` で fail-closed に拒否する。
/// 再採点は高々 `k` 件 × 次元で、候補集合は呼び出し元が `provider_result_is_valid` で検証済み。
/// 近似経路の取りこぼし（内積順で上位に入らなかった行）は補わない。HNSW のコサイン正確化は
/// 別 Issue（#1998）の担当で、ここでは返した候補の距離値と並びだけを `<=>` の意味に揃える。
fn rescore_cosine(
    arena: &crate::arena::VectorArena,
    hits: &[crate::kernel::CandidateHit],
    query: &[f32],
) -> Result<Vec<(u64, f64)>, SqlSurfaceError> {
    let q_norm_sq = crate::kernel::dot(query, query);
    let mut scored: Vec<crate::kernel::DistanceHit> = Vec::new();
    scored
        .try_reserve_exact(hits.len())
        .map_err(|e| SqlSurfaceError::Internal {
            detail: format!("failed to reserve rescored hits: {e}"),
        })?;
    for hit in hits {
        let vector = usize::try_from(hit.id)
            .ok()
            .and_then(|slot| arena.vector(slot))
            .ok_or_else(|| SqlSurfaceError::Internal {
                detail: "rescored candidate slot out of range".to_string(),
            })?;
        scored.push(crate::kernel::DistanceHit {
            id: hit.id,
            distance: crate::kernel::cosine_distance_from_parts(
                crate::kernel::dot(vector, query),
                crate::kernel::dot(vector, vector),
                q_norm_sq,
            ),
        });
    }
    scored.sort_by(|a, b| {
        crate::search_order::cmp_distance_asc_then_tie(
            a.distance,
            crate::search_order::tie_key_for_response_id(a.id),
            b.distance,
            crate::search_order::tie_key_for_response_id(b.id),
        )
    });
    Ok(scored.into_iter().map(|h| (h.id, h.distance)).collect())
}

/// HYBRID の密側を `<=>`（コサイン距離）で順位付けするための [`SearchProvider`] アダプタ
/// （Issue #1991・SQL-33。`hybrid::hybrid_search`／`rrf_fuse` は「スコア降順」の `CandidateHit` を
/// 前提にするため、距離昇順の結果をその形へ写す）。
///
/// `search` は内側 provider の `search_cosine` を呼び、NaN 距離（ゼロノルム行。末尾にしか来ない）を
/// 除いたうえで `score = (1 - distance) as f32` に写し、`cmp_score_desc_then_tie` で再整列する
/// （f32 への丸めで同点が増えても `rrf_fuse` の順序検証を通すため）。NaN を除くのは `rrf_fuse` が
/// 非有限スコアを拒否し、ゼロノルム行が 1 件あるだけで hybrid 全体が失敗するのを避けるため
/// （RRF は順位ベースで、末尾の NaN 行を除いた影響は小さい）。`sql::exec` の `Ranking::Hybrid`
/// 分岐だけが使う crate 内部の型で、行の可視性は呼び出し元が絞り込み済みの入力に従う。
///
/// Issue #2043・TABLE-26: `dense_slots` が `Some` のとき（arena が NULL の VECTOR 行を含む）、密側は
/// NULL 行を除いた候補スロットだけを走査する（疎側の `input.ids` は全スロットのまま呼び出し元が
/// 持つため、NULL 行は疎側の候補に残る）。`input` が当該 arena のバッファ（`ids` が恒等スロット列で
/// `vectors.len() == ids.len() * dim`）でなければ、黙って全体を走査せず `KernelError` で拒否する。
///
/// Issue #3217: `row_norms_sq` はスナップショット常駐のノルム²（`snapshot_norms_for_full_scan` が
/// 位置対応を確認した場合のみ `Some`）。`dense_slots: None` の全走査でだけ使い、長さが `ids` と
/// 不一致なら kernel 側が C1 へ縮退する。
///
/// ノルム² の計算は構築時ではなく `search` の全走査経路（`dense_slots: None`）に入った時点まで
/// 遅延する（`norms`。HNSW 選択時・`dense_slots` の部分集合経路では adapter が使われない／ノルムを
/// 使わないため、O(n·dim) の走査コストを払わない）。
struct CosineDenseAdapter<'a> {
    inner: &'a dyn SearchProvider,
    dense_slots: Option<&'a [u32]>,
    norms: Option<FullScanNormsSource<'a>>,
}

/// `snapshot_norms_for_full_scan` の引数一式。全走査が必要になるまで評価を遅延させるための束。
#[derive(Clone, Copy)]
struct FullScanNormsSource<'a> {
    snapshot: Option<&'a std::sync::Arc<crate::sql::arena_cache::SqlArenaSnapshot>>,
    arena: &'a VectorArena,
    mask_kept_slots: Option<&'a Vec<u32>>,
    slot_count: usize,
}

impl<'a> FullScanNormsSource<'a> {
    fn resolve(self) -> Option<&'a [f32]> {
        snapshot_norms_for_full_scan(
            self.snapshot,
            self.arena,
            self.mask_kept_slots,
            self.slot_count,
        )
    }
}

/// Issue #3217: 全走査が走査する `arena` がキャッシュ済みスナップショット自身の arena で、候補マスク
/// が無く、長さが slot 数と一致するときだけスナップショット常駐のノルム² を返す。縮約 arena・
/// 新規構築 arena・マスク経路は位置が対応しないため `None`（別行のノルムを使う誤結果を防ぐ fail-closed）。
fn snapshot_norms_for_full_scan<'a>(
    snapshot: Option<&'a std::sync::Arc<crate::sql::arena_cache::SqlArenaSnapshot>>,
    arena: &VectorArena,
    mask_kept_slots: Option<&Vec<u32>>,
    slot_count: usize,
) -> Option<&'a [f32]> {
    if mask_kept_slots.is_some() {
        return None;
    }
    let snap = snapshot?;
    if !std::ptr::eq(snap.arena(), arena) {
        return None;
    }
    let norms = snap.row_norms_sq()?;
    (norms.len() == slot_count).then_some(norms)
}

impl SearchProvider for CosineDenseAdapter<'_> {
    fn search(
        &self,
        input: SearchInput<'_>,
    ) -> Result<Vec<crate::kernel::CandidateHit>, KernelError> {
        let hits = match self.dense_slots {
            None => self.inner.search_cosine(crate::kernel::CosineSearchInput {
                ids: input.ids,
                vectors: input.vectors,
                row_norms_sq: self.norms.and_then(FullScanNormsSource::resolve),
                dim: input.dim,
                query: input.query,
                k: input.k,
            })?,
            Some(slots) => {
                let rows = input.vectors.len().checked_div(input.dim as usize);
                let identity = rows == Some(input.ids.len())
                    && input.ids.iter().enumerate().all(|(i, &id)| id == i as u64)
                    && slots.iter().all(|&s| (s as usize) < input.ids.len());
                if !identity {
                    return Err(KernelError::WorkerPanicked);
                }
                self.inner
                    .search_cosine_subset(crate::kernel::SubsetSearchInput {
                        slots,
                        vectors: input.vectors,
                        dim: input.dim,
                        query: input.query,
                        k: input.k,
                    })?
            }
        };
        // provider は untrusted: NaN 除去・スコア変換・再整列の前に生の結果全体で契約
        // （件数・可視 id の多重集合・距離昇順・NaN 末尾）を検証し、違反は fail-closed に拒否する。
        // Issue #2043: 実際に渡した候補（`dense_slots`。NULL 行を除く）の集合で検証し、範囲外の
        // id（NULL 行など）の返却を fail-closed に拒否する。
        let visible_ids = crate::core::SearchedIds::from_ids_checked(input.ids, self.dense_slots);
        if !crate::core::distance_result_is_valid_with(&hits, input.k, &visible_ids) {
            return Err(KernelError::WorkerPanicked);
        }
        let mut out: Vec<crate::kernel::CandidateHit> = hits
            .into_iter()
            .filter(|h| !h.distance.is_nan())
            .map(|h| crate::kernel::CandidateHit {
                id: h.id,
                score: (1.0 - h.distance) as f32,
            })
            .collect();
        out.sort_by(|a, b| {
            crate::search_order::cmp_score_desc_then_tie(
                a.score,
                crate::search_order::tie_key_for_response_id(a.id),
                b.score,
                crate::search_order::tie_key_for_response_id(b.id),
            )
        });
        Ok(out)
    }
}

fn map_kernel_error(_e: KernelError) -> SqlSurfaceError {
    // クエリの次元・有限性は `sql::parser::bind`（ベクトルリテラル解析）が既に
    // 検証済みのため、ここへ到達するのは provider 側の契約違反・実装バグのみ
    // （fail-closed に内部エラーへ丸め込む）。
    SqlSurfaceError::Internal {
        detail: "search provider error".to_string(),
    }
}

/// 投影段（`VECTOR` 列を返す `SELECT *`・明示投影）で、候補選択と同一スナップショット
/// の `embedding`（`arena` が保持するバッファのスライス）を応答行用に複製する
/// （Issue #56 レビュー指摘対応・codex P1: `catalog::validate_schema` は 1 テーブルに
/// つき `VECTOR` 列を高々 1 本しか許さず、`hits.len()` は候補集合（`arena`。既に
/// `arena::MAX_ARENA_TOTAL_BYTES` で総量検査済み）の部分集合であるため、この複製の
/// 論理上限は arena 自体の容量検査で既に閉じている。残る懸念は `Vec::to_vec`
/// （内部で `Vec::with_capacity` を使い、確保失敗時に abort する）が、arena の
/// 検査を通過した論理サイズであってもホスト側のメモリが実際に不足した場合に
/// プロセスを OOM abort させてしまう点。`try_reserve_exact` を使うことで、その場合を
/// abort ではなく `Err`（fail-closed に `PayloadTooLarge`）として呼び出し元へ伝える
/// （`arena.rs::try_reserve_exact`・security.md「不安全な設計｜無制限リソース確保
/// （DoS）」と同方針）。
fn try_clone_embedding(embedding: &[f32]) -> Result<Vec<f32>, SqlSurfaceError> {
    let mut out: Vec<f32> = Vec::new();
    out.try_reserve_exact(embedding.len()).map_err(|_| {
        SqlSurfaceError::payload_too_large("projected vector payload exceeds available memory")
    })?;
    out.extend_from_slice(embedding);
    Ok(out)
}

/// 投影段で `HALFVEC` 列の f16 ビット列を f32 へ広げる（確保失敗は abort ではなく `54000`。
/// Issue #2014）。`sql::returning` など他の投影経路も共有する。
pub(crate) fn expand_halfvec(bits: &[u16]) -> Result<Vec<f32>, SqlSurfaceError> {
    let mut out: Vec<f32> = Vec::new();
    out.try_reserve_exact(bits.len()).map_err(|_| {
        SqlSurfaceError::payload_too_large("projected halfvec payload exceeds available memory")
    })?;
    out.extend(bits.iter().map(|&b| crate::f16::f16_bits_to_f32(b)));
    Ok(out)
}

/// 行スカラーの `HALFVEC` ペイロード（f16 の LE バイト列）を f32 へ広げる（確保失敗は `54000`）。
/// 距離式・距離関数の評価（`udf_call::eval_with_scalars`）が行ごとに呼ぶ。長さが 2 の倍数でない
/// ペイロードは破損として `Internal`（fail-closed）。f16 → f32 は誤差なしの変換。
pub(crate) fn expand_halfvec_bytes(body: &[u8]) -> Result<Vec<f32>, SqlSurfaceError> {
    if !body.len().is_multiple_of(2) {
        return Err(SqlSurfaceError::Internal {
            detail: "HALFVEC payload length is not a multiple of 2".to_string(),
        });
    }
    let mut out: Vec<f32> = Vec::new();
    out.try_reserve_exact(body.len() / 2).map_err(|_| {
        SqlSurfaceError::payload_too_large("halfvec payload exceeds available memory")
    })?;
    out.extend(
        body.as_chunks::<2>()
            .0
            .iter()
            .map(|c| crate::f16::f16_bits_to_f32(u16::from_le_bytes(*c))),
    );
    Ok(out)
}

/// 問い合わせ側のベクトルを f16 に丸めて f32 へ戻す（Issue #2015・TABLE-46。pgvector は型なしリテラルを
/// halfvec 列の相手として halfvec に解決する）。有限値が f16 の範囲外で ±Inf に飽和する場合は `22003`
/// （`bind_halfvec_values` と同じ判定）。エラーに値は含めない。
pub(crate) fn round_to_halfvec_f32(values: &[f32]) -> Result<Vec<f32>, SqlSurfaceError> {
    let mut out: Vec<f32> = Vec::new();
    out.try_reserve_exact(values.len()).map_err(|_| {
        SqlSurfaceError::payload_too_large("halfvec payload exceeds available memory")
    })?;
    for v in values {
        let widened = crate::f16::f16_bits_to_f32(crate::f16::f32_to_f16_bits(*v));
        if !widened.is_finite() {
            return Err(SqlSurfaceError::numeric_out_of_range(
                "value out of range for type halfvec",
            ));
        }
        out.push(widened);
    }
    Ok(out)
}

/// 投影段で `INT8VEC` 列の i8 を f32 へ広げる（確保失敗は abort ではなく `54000`。
/// Issue #2018）。`sql::returning`・`sql::scan` など他の投影経路も共有する。i8 → f32 は
/// 厳密変換で、f32 の Display が整数値を `1`・`-2` と出すためテキスト出力は `[1,-2,3]` になる。
pub(crate) fn expand_int8vec(values: &[i8]) -> Result<Vec<f32>, SqlSurfaceError> {
    let mut out: Vec<f32> = Vec::new();
    out.try_reserve_exact(values.len()).map_err(|_| {
        SqlSurfaceError::payload_too_large("projected int8vec payload exceeds available memory")
    })?;
    out.extend(values.iter().map(|&v| f32::from(v)));
    Ok(out)
}

/// 投影段で `Text` 列を応答行用に複製する。`candidate_columns`（`on_visible_row`）
/// 側は [`MAX_CANDIDATE_SCALAR_BYTES`] で累計バイト量を検証済みだが、`String::clone`
/// （内部で `String::with_capacity` 相当を使い、確保失敗時に abort する）を素朴に
/// 使うと、その論理上限内であってもホスト側のメモリが実際に不足した場合に
/// プロセスを OOM abort させ得る（Issue #56 レビュー指摘対応・codex P1:
/// `decode_scalar_columns`／`candidate_columns` の複製に関する指摘と同根の問題が
/// 応答構築側にも残っていたための追加対応。[`try_clone_embedding`] と同方針で
/// `try_reserve_exact` を使い、失敗を abort ではなく `Err`（fail-closed に
/// `PayloadTooLarge`）へ変換する）。
fn try_clone_text(text: &str) -> Result<String, SqlSurfaceError> {
    let mut out = String::new();
    out.try_reserve_exact(text.len()).map_err(|_| {
        SqlSurfaceError::payload_too_large("projected text payload exceeds available memory")
    })?;
    out.push_str(text);
    Ok(out)
}

/// 調整値（重み・`rrf_k`）だけで融合スコアの理論最大値が非有限になるかを返す。
/// `precision::rrf_normalized` と同じ項別和（和を先に取らない）で評価する。
fn tuning_overflows(cfg: &hybrid::RrfConfig) -> bool {
    let denom = cfg.k_const() + 1.0;
    !(cfg.dense_weight() / denom + cfg.sparse_weight() / denom).is_finite()
}

fn map_hybrid_error(e: HybridError, cfg: &hybrid::RrfConfig) -> SqlSurfaceError {
    match e {
        HybridError::Sparse(SparseError::QueryTooLong { .. })
        | HybridError::Sparse(SparseError::TooManyQueryTerms { .. }) => {
            SqlSurfaceError::invalid_input("hybrid query text exceeds allowed length")
        }
        HybridError::Sparse(
            SparseError::DocTooLong { .. }
            | SparseError::TooManyDocs { .. }
            | SparseError::CorpusTooLarge { .. }
            | SparseError::TooManyTokens { .. },
        ) => SqlSurfaceError::payload_too_large("hybrid sparse corpus exceeds capacity"),
        // 利用者指定の重み・`rrf_k` の極端値で理論最大スコア（各寄与の項別和）自体が
        // オーバーフローする場合だけ入力起因として `22000` にする（SEARCH-13）。調整値が
        // 有限な最大値に収まるのに非有限が出た場合は dense/sparse プロバイダ・索引の
        // 契約違反（NaN/Inf）なので、従来どおり `Internal`（XX000）に倒す。
        // クエリ時の `k1`／`b` が数値的に不正なスコアを生んだ場合（Issue #2121）。値は含めない。
        HybridError::Sparse(SparseError::InvalidParams { .. }) => {
            SqlSurfaceError::invalid_input("HYBRID BM25 arguments produced an invalid score")
        }
        HybridError::NonFiniteScore if tuning_overflows(cfg) => {
            SqlSurfaceError::invalid_input("HYBRID tuning produced a non-finite score")
        }
        _ => SqlSurfaceError::Internal {
            detail: "hybrid search error".to_string(),
        },
    }
}

/// 構文経路の hybrid エラーを SQL 表層のエラーへ写す（Issue #2116・SEARCH-12 のポインタ）。
/// `Hybrid` は既存の [`map_hybrid_error`] に委ねる。`Text` は `wire_code` で分ける: 既存上限（`22000`）は
/// 従来と同じ固定文言、上限超過（`54000`）は固定の英語文にする。件数・上限値・語・語幹は
/// 他テナントの語の存在を推測させ得るため含めない（fail-closed）。
fn map_hybrid_text_error(e: hybrid::HybridTextError, cfg: &hybrid::RrfConfig) -> SqlSurfaceError {
    match e {
        hybrid::HybridTextError::Hybrid(e) => map_hybrid_error(e, cfg),
        hybrid::HybridTextError::Text(e) => map_text_search_error(&e),
    }
}

/// [`crate::sparse::text_eval::TextSearchError`] の写像（固定の英語文のみ）。
fn map_text_search_error(e: &crate::sparse::text_eval::TextSearchError) -> SqlSurfaceError {
    use crate::sparse::text_eval::TextSearchError as T;
    match e {
        T::QueryTooLong { .. } | T::TooManyQueryTerms { .. } => {
            SqlSurfaceError::invalid_input("hybrid query text exceeds allowed length")
        }
        T::InvalidParams { .. } => {
            SqlSurfaceError::invalid_input("HYBRID BM25 arguments produced an invalid score")
        }
        T::TooManyTerms { .. } | T::TooManyPrefixExpansions { .. } | T::PhraseTooLong { .. } => {
            SqlSurfaceError::payload_too_large("hybrid query text is too complex")
        }
    }
}

/// SQL 実行経路にまだ接続していない距離演算子（`<->`／`<+>`）の文を実行入口で `0A000` に倒す関門
/// （Issue #1977・SQL-33 (2)(4)。Issue #1991 で `<=>`〔コサイン距離〕と `<#>`〔負の内積〕を接続し、
/// 対象を L2／L1 に狭めた）。構文と `$n` 束縛は 4 種とも通るが、L2／L1 の距離カーネルは SQL 実行経路に
/// 未接続（カーネル自体は #1981／#1988 で実装済み。接続は別 Issue）。別種別が黙って内積順として
/// 返る fail-open を防ぐため、SQL テキスト・明示トランザクション・NoSQL 束縛済み計画・`USING PLAN` の
/// すべてが通る [`execute_statement_with_cache`] の先頭で、行ポリシー解決やストレージ読み取りより前に
/// 拒否する。文言は固定の英語で、テナント・表・行の情報を含めない。分岐は 1 種別 1 アームにしてあり、
/// 後続 Issue は該当アームを外して DISTANCE 段の分岐を足す。
fn ensure_distance_kind_executable(bound: &BoundStatement) -> Result<(), SqlSurfaceError> {
    use crate::sql::lexer::DistanceKind;
    match bound.distance_kind {
        DistanceKind::Cosine | DistanceKind::NegativeInnerProduct => Ok(()),
        kind @ (DistanceKind::L2 | DistanceKind::L1) => {
            Err(SqlSurfaceError::feature_not_supported(format!(
                "distance operator {} is not supported yet",
                kind.operator()
            )))
        }
    }
}

/// [`BoundStatement`] を実行する（TASK-75 の公開 API）。`read_txn`・`schema` は
/// 呼び出し元（`core.rs::EngineCore::execute_sql`）が単一の read トランザクション上で
/// `catalog::get_table_schema_in_txn` により取得し、`sql::parser::bind` へ渡したのと
/// 同一のものを渡す契約とする（Issue #56 レビュー指摘対応・codex P1: スキーマ取得
/// （`bind` 用）と候補走査（[`VectorArena::build_filtered_with_rows_in_txn`]）が別
/// read トランザクションに分かれていると、その間に並行 DDL（`alter_table_add_column`
/// 等）がコミットされた場合、`bind` が束縛した旧スキーマで新スナップショットの行を
/// 走査することになり、新設列の欠落や `row_codec` デコード失敗（スキーマ世代不一致）
/// が生じ得た。同一 `read_txn` を型で強制することで、スキーマ取得・bind・候補走査を
/// 単一スナップショットへ閉じ込める）。
///
/// `sparse_cache`（Issue #357・[`crate::sql::sparse_cache::SparseIndexCache`]）は
/// hybrid ランキング（[`Ranking::Hybrid`]）かつ `bound.metadata_filters`・
/// `bound.expr_filters` がともに空のクエリに限り経由する（詳細は
/// `sql/sparse_cache.rs` モジュールドキュメントの「適用条件」参照）。それ以外の
/// クエリ（DISTANCE 専用・フィルタ付き hybrid）は本関数内で一切参照しない。
/// `None` を渡した場合はキャッシュを一切経由せず、常に新規構築する（下記
/// [`execute_statement`] 参照）。
///
/// `arena_cache`（Issue #363・[`crate::sql::arena_cache::SqlArenaCache`]）が
/// `Some` の場合、候補構築（`VectorArena` の RLS 段アリーナ・行 metadata）を同一
/// テーブル世代内で再利用する。`None`（[`execute_statement`] からの呼び出し・
/// テスト等）の場合は従来どおり毎回 redb を走査する。`arena_cache` 内の `storage`
/// 参照は「クエリ実行に使う `read_txn` と同一テーブルを対象とする」契約を呼び出し
/// 元が保証する（`SqlArenaCache::lookup` は `read_txn` 自身からテーブル世代を読む
/// ため、呼び出し元が異なるテーブルの `read_txn` を渡す誤りを構造的に防げない点は
/// `bound.table` との一致を前提にする既存の契約と同じ）。ヒット時・ミス時いずれも、
/// SCALAR 段（`on_visible_row`。`WHERE`・hybrid 疎コーパス蓄積・投影用スカラー列
/// 保持）はクエリごとに毎回このまま実行する（キャッシュするのは RLS 段まで通過した
/// 行の埋め込み・metadata のみ。モジュールドキュメント「RLS → SCALAR →
/// DISTANCE」の責務境界は変えない）。
///
/// crate 内部専用（`pub(crate)`）。[`crate::sql::sparse_cache::SparseCacheAccess`]・
/// [`crate::sql::arena_cache::ArenaCacheAccess`] が属するモジュールはいずれも
/// `pub(crate)` であり、両型は crate 外から構築不能（AGENTS.md「公開 API・エラー
/// 契約の互換性（P1）」）。公開 API としては下記の [`execute_statement`]（従来
/// シグネチャを維持し両方に `None` を渡す薄いラッパー）のみを経由させ、この拡張版は
/// `core.rs::EngineCore::execute_validated_in_session` の `Statement::Select`
/// アーム（`USING PLAN` 展開経由を含む）からの crate 内呼び出し専用とする。
///
/// `hnsw_cache`（Issue #408・[`crate::sql::hnsw_cache::HnswIndexCache`]）は
/// `Ranking::Distance` かつ `bound.metadata_filters`・`bound.expr_filters` がともに
/// 空のクエリに限り経由する（詳細は `sql/hnsw_cache.rs` モジュールドキュメントの
/// 「適用条件」参照）。それ以外のクエリ（hybrid・フィルタ付き DISTANCE）は本関数内で
/// 一切参照しない。`None` を渡した場合はキャッシュを一切経由せず、常に全件
/// brute-force で探索する（下記 [`execute_statement`] 参照）。
///
/// `text_query_limits`（Issue #2116・SEARCH-12 のポインタ）は `HYBRID` の検索語をクエリ構文として
/// 評価するときの項数・前方一致展開数の上限。`EngineCore::run_select_plan` が `--` 起動設定の値を渡す。
///
/// `text_analysis`（Issue #2130・SEARCH-16 のポインタ）は疎索引の構築に固定するテキスト処理
/// 設定（ストップワード・同義語）。`SparseCacheAccess` には載せない: 書き込みトランザクション由来の
/// 読み取りでは疎キャッシュが `None` に落ちるが、設定はその経路でも効かせる必要があるため。
///
/// `sparse_cache`・`arena_cache`・`hnsw_cache` の 3 引数を追加した結果
/// `clippy::too_many_arguments` の閾値（7）を超える。3 キャッシュアクセス束は意味の
/// 異なる独立したオプションパラメータであり、1 つの構造体へまとめると「呼ばれない
/// 方にも常に `None` を明示する」契約が読み取りにくくなるため、`pub(crate)` 専用の
/// 内部関数としてここで許容する（公開 API である [`execute_statement`] は従来どおり
/// 6 引数のまま）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_statement_with_cache(
    read_txn: &impl crate::storage::read_source::ReadSource,
    provider: &dyn SearchProvider,
    ctx: &PolicyContext,
    schema: &TableSchema,
    bound: &BoundStatement,
    precision_policy: &crate::precision::PrecisionPolicy,
    sparse_cache: Option<crate::sql::sparse_cache::SparseCacheAccess<'_>>,
    arena_cache: Option<crate::sql::arena_cache::ArenaCacheAccess<'_>>,
    hnsw_cache: Option<crate::sql::hnsw_cache::HnswCacheAccess<'_>>,
    scalar_cache: Option<crate::sql::scalar_index::ScalarCacheAccess<'_>>,
    text_analysis: &Arc<crate::sparse::TextAnalysis>,
    text_query_limits: &crate::text_query_limits::TextQueryLimits,
    rerank: Option<crate::sql::rerank_stage::RerankAccess<'_>>,
) -> Result<QueryResult, SqlSurfaceError> {
    execute_statement_with_cache_observed(
        read_txn,
        provider,
        ctx,
        schema,
        bound,
        precision_policy,
        sparse_cache,
        arena_cache,
        hnsw_cache,
        scalar_cache,
        text_analysis,
        text_query_limits,
        rerank,
        None,
    )
}

/// [`execute_statement_with_cache`] の本体（Issue #2053・SQL-76 (2)(3)）。末尾の `stats` が
/// `Some` のときだけ、段境界（Scan／Distance／PostFilter／PrecisionGate／Limit／Project）で
/// 出力行数・ループ回数・経過時間を [`ExecStats`] へ記録する。`None` では段境界ごとの分岐のみで、
/// 結果・エラー・キャッシュの挙動は計測の有無で変わらない（`sql::exec_stats` 参照）。
/// 行数は RLS 暗黙適用後の可視行だけから取る。
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_statement_with_cache_observed(
    read_txn: &impl crate::storage::read_source::ReadSource,
    provider: &dyn SearchProvider,
    ctx: &PolicyContext,
    schema: &TableSchema,
    bound: &BoundStatement,
    precision_policy: &crate::precision::PrecisionPolicy,
    sparse_cache: Option<crate::sql::sparse_cache::SparseCacheAccess<'_>>,
    arena_cache: Option<crate::sql::arena_cache::ArenaCacheAccess<'_>>,
    hnsw_cache: Option<crate::sql::hnsw_cache::HnswCacheAccess<'_>>,
    scalar_cache: Option<crate::sql::scalar_index::ScalarCacheAccess<'_>>,
    text_analysis: &Arc<crate::sparse::TextAnalysis>,
    text_query_limits: &crate::text_query_limits::TextQueryLimits,
    rerank: Option<crate::sql::rerank_stage::RerankAccess<'_>>,
    mut stats: Option<&mut ExecStats>,
) -> Result<QueryResult, SqlSurfaceError> {
    // SQL 実行経路に未接続の距離演算子（L2／L1）は、行ポリシー解決・ストレージ読み取りより前に
    // fail-closed で止める（Issue #1977・#1991）。
    ensure_distance_kind_executable(bound)?;
    // RLS-13（Issue #2279）: 利用者ポリシーは、アリーナ構築と同じ read txn から 1 回だけ解決し、下の
    // `on_visible_row`（RLS 段の直後・利用者の `WHERE` より前）で各行へ適用する。キャッシュ
    // （アリーナ・HNSW・疎索引・スカラー索引）はテナント境界だけの内容のまま保ち（`rls_capture` は
    // `on_visible_row` の判定と無関係に RLS 段の行を採取する）、ポリシーは問い合わせごとの候補マスクとして
    // 掛ける。ポリシーを迂回しうる経路（遅延投影・キャッシュ高速経路・索引の信頼マスク・疎キャッシュ・
    // FullVisible の ANN）は `row_policy` がある間は無効化する。`row_security = off`（`42501`）・
    // 解決失敗（`XX000`）はそのまま伝播させる（fail-closed）。設計記録は
    // `docs/design/row-security-policy-composition.md`。
    let row_policy = crate::sql::row_policy::resolve_row_policy(
        read_txn,
        ctx,
        schema,
        &bound.table,
        crate::sql::row_policy::PolicyCmd::Select,
    )?;
    let policy_present = row_policy.is_some();
    let row_filters_present = bound.has_where_filters() || policy_present;
    // 書き込みトランザクション由来（自トランザクションの未 commit 変更を読む経路。
    // Issue #1179）ではテーブル世代キーのキャッシュ群を一切使わない（未 commit の
    // 内容から作ったエントリを共有しない。`storage::read_source` モジュールドキュメント
    // 「キャッシュの構造的ゲート」参照）。
    let (sparse_cache, arena_cache, hnsw_cache, scalar_cache) = if read_txn.snapshot().is_some() {
        (sparse_cache, arena_cache, hnsw_cache, scalar_cache)
    } else {
        (None, None, None, None)
    };
    // TASK-162（対象ビヘイビア SEARCH-9）: `precision` の実行契約本体は
    // `crate::precision`（確信度判定・空集合 fail-closed 応答の純粋関数群）に
    // 切り出してあり、本関数は適用位置（DISTANCE 段＋事後 SCALAR フィルタの後・
    // `RlsSafetyNet::apply` の前）を決めるだけの薄い配線を担う（詳細は
    // `crate::precision` モジュールドキュメント「PRECISION ゲート段」参照）。
    // `recall`（既定）の実行経路はこの分岐に触れないため一切変わらない。
    let is_precision = bound.mode.mode == crate::sql::mode::SearchMode::Precision;

    // HINT ORDER（未指定なら既定の RLS→SCALAR→DISTANCE）から導出する実行方針。
    // `scalar_prefilter` のみが分岐点（`ExecutionPlan::from_evaluation_order` の
    // ドキュメント参照。TASK-76・SQL-7）。RLS 安全網はこの構造体に分岐用の
    // フィールドを持たせず、下記で無条件に呼び出す。
    let plan = ExecutionPlan::from_evaluation_order(bound.evaluation_order);

    // Issue #2142・#2143・SEARCH-15（設計記録 `docs/design/rerank-wiring-policy.md` D3）: リランクを
    // 実際に走らせるのは「設定が有効・recall モード」かつ、ハイブリッド（全方式）または密のみ
    // （埋め込みを読む方式だけ。MMR）の文。密のみで字句一致系・precision は文の形で決まる
    // 「適用外」で、素通しする（off と同じ結果。拒否もログも出さない）。off（`rerank == None`）は
    // この判定の外で、以降の追加処理は一切走らない。計算量予算（MMR）は `k_eff` 確定後に判定する。
    let rerank_shape_active: Option<crate::sql::rerank_stage::RerankAccess<'_>> =
        rerank.filter(|r| {
            // Issue #2147: EXPLAIN の `rerank:` 行と同じ判定関数を共有する。
            crate::sql::rerank_stage::classify_rerank_shape(
                r.settings,
                matches!(bound.ranking, Ranking::Hybrid { .. }),
                is_precision,
            ) == Some(crate::sql::rerank_stage::RerankPlan::Eligible)
        });

    // RLS 段（無条件）+ SCALAR 段（同一走査の行フック。`plan.scalar_prefilter` が
    // `false` の場合はここでは等価条件を判定せず、DISTANCE 段の後で事後適用する）。
    // 可視行だけがフックへ到達する（`arena::VectorArena::build_filtered_with_rows`
    // のドキュメント参照）。
    let mut sparse_docs: Vec<(u64, String)> = Vec::new();
    let is_hybrid = matches!(bound.ranking, Ranking::Hybrid { .. });
    let text_column_index = match &bound.ranking {
        Ranking::Hybrid {
            text_column_index, ..
        } => Some(*text_column_index),
        Ranking::Distance { .. } => None,
    };

    // Issue #357: `SparseIndex` のテーブル世代整合キャッシュ。フィルタなし hybrid
    // クエリに限り経由する（`sql/sparse_cache.rs` モジュールドキュメント「適用条件」
    // 参照。疎コーパスは SCALAR 事前フィルタ通過行にのみ割り当てられるため、
    // フィルタが無い場合のみ「RLS 可視行のうち本文非 NULL の全行」というクエリ
    // 非依存のコーパスが成立し、同一世代内でのスロット番号割当を含む再現性
    // 不変条件を満たす）。ヒットした場合は下の `on_visible_row` で疎コーパスへの
    // 複製蓄積自体を省略し（`skip_sparse_accumulation`）、フュージョン段で
    // キャッシュ済み索引をそのまま使う。
    // `sparse_cache` が `None`（公開ラッパー `execute_statement` 経由。モジュール
    // 冒頭ドキュメント参照）の場合はキャッシュを一切経由しない。
    // TASK-208・Issue #912: `or_filters` を含めないと `WHERE a OR b` だけの
    // クエリが「フィルタなし」と誤判定され、疎索引・HNSW フィルタなし専用
    // キャッシュ経路（下記 `sparse_cache_eligible`／`hnsw_full_visible_eligible`）
    // が OR 条件を一切適用せず全可視行を対象にしてしまう fail-open のバグに
    // なる（security.md「不安全な設計」対応）。
    let filters_empty = !row_filters_present;
    let sparse_cache_eligible = sparse_cache.is_some() && is_hybrid && filters_empty;
    // Issue #408: `HnswIndexCache` の適用条件は `Ranking::Distance`（hybrid でない）
    // かつフィルタなし。`sparse_cache_eligible` の hybrid 版と対称の条件（`sql/
    // hnsw_cache.rs` モジュールドキュメント「適用条件」参照）。`hnsw_cache` が
    // `None`（`execute_statement` 経由・フィルタ付き DISTANCE）の場合は経由しない。
    // Issue #408 追記（Bugbot High 指摘）: `precision` モードは対象外とする。
    // `precision::apply_gate`（本ファイル下部）は DISTANCE 段が返す近似 Top-2 の
    // マージンで確信度ゲートを評価するため、ANN（HNSW）の近似近傍を渡すと真の
    // 最近傍を取りこぼしてマージンを過大評価し、SEARCH-9 が要求する「確信度不足
    // 時は空集合の fail-closed 応答」を満たせない可能性がある
    // （TASK-162・SEARCH-9）。`precision` では従来どおり厳密 brute-force 経路
    // （`hnsw_full_visible_eligible`／`hnsw_subset_eligible` いずれも `false`
    // の分岐）でゲートを評価する。
    //
    // Issue #409: 上記フィルタなし DISTANCE（`FullVisible` 形状）に加え、
    // SCALAR 事前フィルタ付き DISTANCE（`Subset` 形状。`!filters_empty &&
    // plan.scalar_prefilter`）も候補マスク付き ANN 経路へ載せる
    // （`sql::hnsw_cache::search_subset_or_fallback`）。DISTANCE 先行・SCALAR
    // 事後フィルタ（`!plan.scalar_prefilter`）の場合はフィルタの有無に関わらず
    // アリーナが可視全集合のままであり（`on_visible_row` が等価条件を判定せず
    // 素通しする。上のコメント「DISTANCE 先行時」参照）、`FullVisible` の不変
    // 条件（索引済みベースの `IndexedBase::build` 入力と一致するアリーナ）を
    // そのまま満たすため `filters_empty` を要求しない。逆に `!filters_empty &&
    // plan.scalar_prefilter` はアリーナが WHERE 適用後の**真部分集合**になり、
    // `FullVisible` の索引済みベースをそのまま探索対象にはできないため
    // `Subset` 形状（per-query 写像・キャッシュ非登録）へ回す
    // （`sql::hnsw_cache` モジュールドキュメント「適用条件」・
    // `docs/design/hnsw-rls-cardinality-switch.md` 参照）。
    // Issue #411: 判定本体は `sql::hnsw_cache::classify_ann_plan` に集約した
    // （`EXPLAIN` の `ann_plan:` 行が同じ関数を呼ぶ単一情報源。上記コメント
    // 「Issue #408」「Issue #409」の適用条件そのものは不変）。ここでは
    // `AnnShapeInput` を組み立てて分類し、`is_hybrid` で 4 boolean へ振り分ける
    // だけに簡素化する。
    // Issue #1065: `hnsw_enabled` は起動時 opt-in（`hnsw_cache.is_some()`）に
    // 加え、テーブル単位の適格性ゲート（`catalog::hnsw_targeted_in_txn`。
    // `HnswScope::All` は全テーブル・`Declared` は `USING hnsw` 宣言テーブルのみ）
    // も満たす必要がある。ゲートは他テーブルの宣言に影響されず、索引カタログを
    // 読み取れない場合は fail-closed に `false`（厳密 brute-force）へ倒す。ここで無効化すれば DISTANCE/hybrid
    // の 4 boolean すべて・`HnswIndexCache` 照会（適格性判定より後段）にも
    // 波及し、ゲート対象外では `HnswIndexCache` へ一切照会・構築されない
    // （stale 使用の経路が無い）。カタログ全件検証の結果は `hnsw_cache`
    // （`Some` の場合のみ `HnswCacheAccess::index_gate_cache` 経由）を通じて
    // `EngineCore::index_catalog_gate_cache` を共有し、クエリのたびに再走査
    // しない（codex-review P2 対応・PR #1124）。`hnsw_cache` が `None`（起動時
    // opt-in なし）の場合はカタログに一切触れない。
    // Issue #1979: ゲートは索引の距離種別（opclass）と問い合わせの距離種別も照合する 3 状態
    // （`catalog::hnsw_gate_in_txn`）。`Targeted` だけが HNSW を有効にし、`MetricMismatch` は
    // 下の `ann_plan_for_direction` で `PlainScanOpclassMismatch` へ上書きして厳密全走査に倒す
    // （HNSW の 4 boolean は `ann_plan` から導くので、自動で brute-force へ落ちる）。
    let hnsw_gate = match hnsw_cache.as_ref() {
        Some(access) => match read_txn.snapshot() {
            Some(snapshot) => crate::catalog::hnsw_gate_in_txn(
                snapshot,
                access.index_gate_cache,
                &bound.table,
                // `HALFVEC` 表は暗黙の HNSW を作らないため、エンジンの scope にかかわらず宣言必須
                // （Issue #2016・fail-closed。`core.rs` の経路判定と同じ規則）。
                crate::sql::hnsw_cache::hnsw_scope_for_dense(access.hnsw_scope, bound.dense_source),
                true,
                crate::sql::hnsw_cache::query_metric_of_bound(bound),
            ),
            // 書き込みトランザクション由来では `hnsw_cache` 自体が `None` に落ちて
            // いるため到達しない。万一到達しても fail-closed（厳密 brute-force）。
            None => crate::catalog::HnswGate::NotTargeted,
        },
        None => crate::catalog::HnswGate::NotTargeted,
    };
    // Issue #2000: ゲートが `Targeted` のときだけ、問い合わせ側 metric を物理グラフの metric へ
    // 写してキャッシュアクセスへ載せる（キャッシュキーの一部）。それ以外・未対応 metric は
    // `None` のままで、prepare 系が全件走査へ倒す（fail-closed）。
    let hnsw_cache = hnsw_cache.map(|access| {
        // SQL-33 (5)（Issue #2029）: 宣言の `WITH (m, ef_construction)` も同じゲート結果から載せる。
        let (graph_metric, build_options) = match hnsw_gate {
            crate::catalog::HnswGate::Targeted { metric, options } => (
                crate::sql::hnsw_cache::hnsw_graph_metric_for(metric),
                options,
            ),
            _ => (None, None),
        };
        access.with_graph(graph_metric, build_options)
    });
    let hnsw_enabled = matches!(hnsw_gate, crate::catalog::HnswGate::Targeted { .. });
    let metric_mismatch = matches!(hnsw_gate, crate::catalog::HnswGate::MetricMismatch { .. });
    // Issue #2009・SQL-33 (2)・SQL-75 (4): 距離順 `DESC` は分類結果を `PlainScanDescending` へ
    // 上書きする（`EXPLAIN` も同じ `ann_plan_for_direction` を通す）。これで HNSW の 2 つの
    // 適用判定が偽になり、索引キャッシュの照会・準備は一切走らない。
    let ann_plan = crate::sql::hnsw_cache::ann_plan_for_direction(
        crate::sql::hnsw_cache::classify_ann_plan(
            crate::sql::hnsw_cache::ann_shape_with_row_policy(
                crate::sql::hnsw_cache::AnnShapeInput {
                    hnsw_enabled,
                    // Issue #411 追記（codex-review P1 指摘・PR #437）:
                    // `sql::exec` の 4 boolean は `AnnPlan::UnknownCustomProvider` と
                    // `AnnPlan::PlainScanEngine` のどちらであっても等しく `false`
                    // （いずれも `HnswFullVisible`／`HnswSubset` ではない）ため、この
                    // 判別は `EXPLAIN`（`core.rs`）専用の表示情報。ここでは常に
                    // `false`（「エンジン種別は既知」）を渡す。
                    engine_kind_unknown: false,
                    is_hybrid,
                    is_precision,
                    filters_empty,
                    scalar_prefilter: plan.scalar_prefilter,
                },
                policy_present,
            ),
        ),
        bound.distance_descending,
        metric_mismatch,
        bound.result_cap.is_some(),
    );
    let hnsw_full_visible_eligible =
        !is_hybrid && ann_plan == crate::sql::hnsw_cache::AnnPlan::HnswFullVisible;
    let hnsw_subset_eligible =
        !is_hybrid && ann_plan == crate::sql::hnsw_cache::AnnPlan::HnswSubset;
    // Issue #410: hybrid 密側の再取得ループ（`hybrid.rs::hybrid_search_boosted`
    // の `dense_fetch_k` 倍増ループ）向けの適用条件。`hnsw_full_visible_eligible`／
    // `hnsw_subset_eligible` と対称だが `is_hybrid` を要求する点のみが異なる
    // （`FullVisible`／`Subset` の形状判定自体は DISTANCE と同じロジックを流用
    // できる——両方とも「アリーナが可視全集合か WHERE 適用後の部分集合か」の
    // 判定であり `Ranking` の種別に依存しない）。`precision` を除外する理由は
    // DISTANCE と同じ（`precision_policy.hybrid()` の確信度ゲートは厳密順位を
    // 前提とするため。TASK-162・SEARCH-9）。実際の結線は `sql::hnsw_hybrid::
    // HnswDenseProvider` を介して行う（`hybrid.rs`・`SearchProvider` trait は
    // 無変更）。詳細は `docs/design/hnsw-hybrid-iterative-scan.md` 参照。
    let hnsw_hybrid_full_visible_eligible =
        is_hybrid && ann_plan == crate::sql::hnsw_cache::AnnPlan::HnswFullVisible;
    let hnsw_hybrid_subset_eligible =
        is_hybrid && ann_plan == crate::sql::hnsw_cache::AnnPlan::HnswSubset;
    // `sparse_cache_eligible` を満たす場合、`is_hybrid` の定義から
    // `text_column_index` は必ず `Some`（`Ranking::Hybrid` 分岐由来）。キャッシュ
    // キーに `text_column_index` を含める理由は `sql/sparse_cache.rs` モジュール
    // ドキュメント参照（同一テーブルで異なる TEXT 列を hybrid 本文に指定する 2
    // クエリを取り違えないため）。`sparse_cache.as_ref()` と `is_hybrid`・
    // `filters_empty` を独立に再チェックすることで、`expect`/`unwrap` を使わず
    // `sparse_cache_eligible` と実際の分岐を一致させる。
    let cached_sparse_index: Option<Arc<SparseIndex>> = if is_hybrid && filters_empty {
        match (sparse_cache.as_ref(), text_column_index) {
            (Some(access), Some(idx)) => access.cache.lookup(
                access.storage,
                crate::storage::read_source::require_snapshot(read_txn)?,
                &bound.table,
                ctx,
                idx,
                text_analysis.analysis_id(),
            ),
            _ => None,
        }
    } else {
        None
    };
    let skip_sparse_accumulation = cached_sparse_index.is_some();

    // 疎コーパスへ蓄積する累計文書数・バイト量。`sparse::SparseIndex::build` の上限
    // （`MAX_CORPUS_DOCS`・`MAX_CORPUS_BYTES`）は `try_alloc_text_for_budget` が
    // `String` 確保の**前**に検証する（.claude/rules/coding-rust.md「長さフィールドは
    // 上限検証してからアロケーションに使う」・security.md「不安全な設計｜無制限
    // リソース確保（DoS）」対応。可視行数の上限は `arena::MAX_ARENA_ROWS`（最大 100 万件）
    // だが、疎コーパス側の上限はそれよりずっと小さいため、蓄積前の検証がないと候補集合
    // 構築の途中で無制限に近いメモリを確保してから拒否することになる）。
    let mut sparse_bytes: usize = 0;

    // RLS → SCALAR 段（`on_visible_row`）で候補選択に使ったのと同一の read
    // トランザクション由来のデコード済みスカラー列を、投影段でそのまま再利用する
    // ために保持する（Issue #56 レビュー指摘対応・codex P1 / Bugbot Medium:
    // 以前は投影段で `storage.get_row_from_table` により id ごとに**別スナップショット**
    // を再取得しており、可視性のみ再検証してスカラー WHERE 条件は再検証していなかった
    // ため、候補選択後に行が更新されるとスカラー条件不一致の値や候補選択時と異なる
    // embedding を旧 score と組み合わせて返し得た。ここで候補構築時の行データを
    // 保持して投影に流用することで、SQL 実行全体を単一スナップショット
    // （`VectorArena::build_filtered_with_rows` が開く read トランザクション）に
    // 閉じ込め、再取得によるスナップショット不一致の窓をなくす）。
    //
    // 対応づけのキーは行 `id` ではなく**アリーナのスロット番号**
    // （`VectorArena::build_filtered_with_rows_in_txn` が `on_visible_row` の第 1 引数で
    // 渡す値。`arena.ids()` 等の添字と一致する）。行 `id` の一意性スコープはテナント内に
    // 閉じている（対象ビヘイビア: TABLE-12）ため、1 つの可視集合に同じ `id` の行が
    // 複数含まれうる（自テナント行と他テナントの `Public` 行）。`id` をキーにすると
    // embedding（アリーナ由来）とスカラー列（本表由来）が別テナントの行から混ざる
    // （Bugbot High 指摘）。スロット番号は `(tenant_id, id)` の行と 1 対 1 に対応するため、
    // 混線が構造的に起こらない。`Vec` の添字がスロット番号そのものであることは
    // `on_visible_row` が `true` を返した行だけが順番に push される契約で担保する。
    let mut candidate_columns: Vec<Vec<Value>> = Vec::new();

    // DISTANCE 先行（`!plan.scalar_prefilter`）の SCALAR 事後フィルタが読む
    // 判定結果（SQL-24・TASK-208 是正）。`candidate_columns`（`Value`）を
    // DISTANCE 段の後で `row_codec::ScalarRef` へ逆変換すると、`Value::Integer`／
    // `BigInt`／`Array`（IN/BETWEEN 等 TEXT 前提の他フィルタでは未対応のため
    // 従来 `None` へ倒していた）が実 NULL（`Value::Null` の逆変換結果も `None`）と
    // 区別できなくなる。`IsNull`/`IsNotNull`（本 Issue で追加。VECTOR 以外の
    // 全列型を許容する）はこの `None` を「NULL」と解釈するため、非 NULL の
    // INTEGER/BIGINT/ARRAY 列が `IS NULL` に誤って一致する fail-open が生じる
    // （codex-review 実機再現）。ここでは逆変換を経由せず、`on_visible_row` が
    // 生の `row_codec::ScalarRef`（`scan_scalar_columns` 由来。実 NULL と
    // 型不一致を区別できる）を直接見ている時点で判定結果だけを記録し、DISTANCE
    // 段の後でその真偽値を引くだけにする（`candidate_columns` と 1 対 1、push 順も
    // 同一。SCALAR 先行時は既に事前判定済みのため常に `true` を積む）。
    let mut postfilter_verdicts: Vec<bool> = Vec::new();

    // TASK-208・Issue #912/#913、codex-review 指摘対応（Issue #913 マージ後の
    // レビュー是正）: `bound.or_filters` が式述語を 1 つでも含む場合、その式述語
    // （ゼロ除算等でエラーを返しうる）を `on_visible_row` で全可視行に対して
    // 前倒し評価すると、DISTANCE 段で選ばれない（Top-k 外の）行のエラーまで
    // クエリ全体の失敗として伝播してしまう（従来の DISTANCE 先行時の評価順序・
    // エラー契約からの回帰）。式述語を含まない OR 群は宣言的述語のみで完結し
    // エラーを返し得ないため、これまでどおり `on_visible_row` で確定させて
    // よい（`bound.or_filters` は束縛時に固定されクエリ全体で不変のため、
    // ループの外で 1 回だけ判定すれば足りる）。
    let or_filters_have_expr = bound
        .or_filters
        .iter()
        .any(crate::sql::where_tree::BoundOrGroup::contains_expr);

    // 投影段（下記ループ）が実際に参照する Text 列インデックスの集合。`VECTOR` 列は
    // `scan_scalar_columns` が常に `None` を返すだけ（実体は `arena` から引く）ため
    // 対象外。この集合に含まれない列は `on_visible_row` で借用のまま素通りし、
    // `String` として複製・保持しない（[`MAX_CANDIDATE_SCALAR_BYTES`] のドキュメント
    // 参照。投影に不要な列まで全候補分複製・保持する P1 指摘への対応）。
    // DISTANCE 先行時（`!plan.scalar_prefilter`）は SCALAR 条件を DISTANCE 段の後で
    // 事後適用するため、`metadata_filters`（TASK-147・EXT-3。等価・前方一致）が
    // 参照する列も候補構築時に保持しておく必要がある（TASK-76・SQL-7）。SCALAR
    // 先行時（既定）はここで条件を判定し終えるため、値の保持自体は不要（従来どおり
    // 投影列のみ保持する）。
    let mut needed_column_indices: HashSet<usize> = bound
        .projection
        .iter()
        .filter_map(|col| match col {
            ProjectedColumn::Column { index, .. } => Some(*index),
            // `Computed`（TASK-79・SQL-9）は既定では候補構築時に保持した
            // `candidate_columns` を参照しない（評価に使うのは `arena` 由来の
            // `id`／embedding のみ）が、Issue #919・SQL-26 以降は `TEXT` 列参照
            // （`BoundExpr::TextColumnRef`）を持ちうるため、その列だけは下で
            // 個別に追加する（この `filter_map` 自体は単一列版のみを返せるため
            // `None` のまま素通しし、複数列を返せる下のループへ委ねる）。
            // `HybridDetail`（SEARCH-17）は列を参照しない（値は融合段の対応表由来）。
            ProjectedColumn::Id
            | ProjectedColumn::AliasedId { .. }
            | ProjectedColumn::HybridDetail { .. }
            | ProjectedColumn::Computed { .. } => None,
        })
        .collect();
    for col in &bound.projection {
        if let ProjectedColumn::Computed { expr, .. } = col {
            udf_call::visit_referenced_scalar_columns(expr, &mut |idx| {
                needed_column_indices.insert(idx);
            });
        }
    }
    if !plan.scalar_prefilter {
        needed_column_indices.extend(bound.metadata_filters.iter().map(|f| f.column_index()));
        // TASK-208・Issue #912: OR 群が参照する列も同様に保持する（DISTANCE
        // 先行時は SCALAR 条件を DISTANCE 段の後で事後適用するため、候補構築時に
        // 保持しておかないと事後適用の時点で値が無く、OR 条件が判定不能になる）。
        for group in &bound.or_filters {
            group.visit_column_indices(&mut |idx| {
                needed_column_indices.insert(idx);
            });
        }
        // Issue #919・SQL-26: `WHERE` の式述語（DISTANCE 先行時に事後適用する
        // `expr_filter_programs`）が参照する `TEXT` 列も同様に候補構築時に保持する
        // （postfilter が `candidate_columns` から復元する `scanned` に値が無いと
        // 常に NULL 扱いになり、比較・関数の結果が誤る）。
        for expr in &bound.expr_filters {
            udf_call::visit_referenced_scalar_columns(expr, &mut |idx| {
                needed_column_indices.insert(idx);
            });
        }
    }

    // Issue #453（SQL-1・SQL-3。ポインタ: `docs/spec/04-behavior/sql-surface.md`
    // SQL-1・SQL-3、`docs/design/crossdb-bench.md`「self の投影コスト切り分け」節）:
    // `WHERE`（メタデータフィルタ・式述語）も hybrid（疎コーパス蓄積に本文列を
    // 要する）も絡まないクエリでスカラー列を投影する場合に限り、`on_visible_row`
    // での毎行 `scan_scalar_columns`（構造検証＋`Text` 列の `String` 複製）を
    // 省略し、`RlsSafetyNet::apply` 通過後の Top-k（またはそれ以下）の行だけへ
    // 遅延させる（下記 `project_rows` の `ScalarSource::Deferred` 参照）。この
    // 3 条件が成り立つ場合、SCALAR 段は `HINT ORDER` の内容に関係なく事前・事後
    // いずれの等価条件判定も持たない恒等写像になるため、遅延しても既存の実行順序
    // 契約（モジュールドキュメント「RLS → SCALAR → DISTANCE」）を変えない。
    //
    // Issue #660 の改善候補 P2: 「hybrid でない」条件を
    // 「hybrid なら疎索引キャッシュヒット時のみ」へ緩和する。hybrid が
    // 遅延対象外だったのは `on_visible_row` が疎コーパス（本文 `TEXT` 列）の
    // 蓄積のために必ず行を走査する必要があったためで、`SparseIndexCache`
    // （Issue #357）がヒットしていれば（`skip_sparse_accumulation`）その蓄積は
    // 行われず SCALAR 段は恒等写像になる。この場合の投影列デコードは
    // Top-k 確定後（`ScalarSource::Deferred`）へ安全に遅らせられる
    // （hybrid の Top-k スロット番号はアリーナ＝スナップショットのスロット
    // 番号そのものであり、`DeferredScalars::Snapshot` の添字と一致する）。
    // 書き込みトランザクション由来（自トランザクションの未 commit 変更を読む経路。
    // Issue #1179）では投影の遅延（確定済みスナップショットの再オープン）を使わず、
    // 候補構築時に投影列を保持する既存の eager 経路へ倒す。
    let defer_projection = read_txn.snapshot().is_some()
        && !row_filters_present
        && (!is_hybrid || skip_sparse_accumulation)
        && !needed_column_indices.is_empty();

    // `candidate_columns` に保持する Text 値の実バイト数に加え、行ごとに必ず確保する
    // `Vec<Value>` 自体の構造体サイズも累計する（[`MAX_CANDIDATE_SCALAR_BYTES`] の
    // ドキュメント参照。投影列を持たない `SELECT id ...` でも候補行数に比例して
    // 積み上がる構造体アロケーションを見逃さないため）。
    let mut candidate_scalar_bytes: usize = 0;
    let row_struct_bytes = schema
        .columns
        .len()
        .saturating_mul(std::mem::size_of::<Value>());

    // Issue #353・PR #373 codex-review 指摘対応: `ExprProgram::eval` の明示
    // スタック。`on_visible_row`（下記クロージャ）は行ごとに異なる late-bound
    // ライフタイムで `embedding` を受け取るが、[`crate::sql::expr_program::StackValue`]
    // は借用を保持しないため `embedding` のライフタイムに紐付かない。そのため
    // このクロージャの外（行ループの外）で 1 回だけ確保し、`&mut` 捕獲で
    // 行ごとに使い回せる（以前は `ExprValue<'a>` を直接積んでおり、クロージャ
    // 境界を越える借用の衝突（E0521）を避けるためクロージャ本体のローカルとして
    // 毎呼び出し新規確保していた）。
    let mut expr_scratch: Vec<crate::sql::expr_program::StackValue> = Vec::new();
    // TASK-208・Issue #912: `WHERE` の OR 群評価（`BoundOrGroup::matches`）用の
    // スクラッチバッファ。`expr_scratch` と同じ理由で行ループの外に 1 回だけ
    // 確保し、行ごとに使い回す。
    let mut or_scratch: Vec<crate::sql::expr_program::StackValue> = Vec::new();

    // RLS-13（Issue #2279）: 利用者ポリシー評価用のスクラッチ。`expr_scratch` と同じ理由で行ループの
    // 外に 1 回だけ確保する。
    let mut policy_scratch: Vec<crate::sql::expr_program::StackValue> = Vec::new();
    let row_policy_ref = row_policy.as_ref();

    let on_visible_row = |slot: usize,
                          id: u64,
                          embedding: &[f32],
                          metadata: &[u8]|
     -> std::result::Result<bool, ArenaError> {
        // Issue #453: `defer_projection` が真の場合（`WHERE`・式述語・hybrid の
        // いずれも絡まずスカラー列を投影するクエリ）、SCALAR 段は恒等写像であり
        // ここで判定すべきフィルタが存在しない。`scan_scalar_columns`（構造検証＋
        // `Text` 列の `String` 複製）を全可視行に適用するコストを避けるため、
        // ここでは一切走査せず可視行をそのまま通過させる。投影に必要なスカラー
        // 列の取得・デコードは `RlsSafetyNet::apply` 通過後の Top-k 行に限って
        // `project_rows` の `ScalarSource::Deferred` が行う（下記参照）。
        if defer_projection {
            debug_assert_eq!(candidate_columns.len(), slot);
            candidate_columns.push(Vec::new());
            // `defer_projection` は `bound.metadata_filters.is_empty()` を前提と
            // する（上記算出式）ため、SCALAR 事後フィルタは常に無条件一致。
            postfilter_verdicts.push(true);
            return Ok(true);
        }
        // Issue #56 レビュー指摘対応・codex P1: 旧実装は `decode_scalar_columns` で
        // 全 `Text` 列を無条件に `to_string()` 確保してから、投影に不要な列を
        // 捨てていた。最大長 `Text` 列を多数持つスキーマでは `SELECT id` のような
        // 値を保持しないクエリでも 1 行分の巨大な一時確保が先に発生し得た
        // （security.md「不安全な設計｜無制限リソース確保（DoS）」）。
        // `scan_scalar_columns` は構造検証のみを行い `Text` 値を `metadata` 借用の
        // `&str` として返すため、ここではヒープ確保が一切発生しない。フィルタ条件
        // の突合も借用のまま行い、投影・hybrid 本文として実際に必要な列だけを
        // 下のループで選択的に複製する。
        let scanned = row_codec::scan_scalar_columns(schema, metadata)
            .map_err(|e| ArenaError::Storage(StorageError::Codec(e.to_string())))?;
        // RLS-13（Issue #2279）: 利用者ポリシー段。テナント境界（RLS 段）の内側・利用者の `WHERE`
        // より前に無条件で評価する（`HINT ORDER` でも切り替えない。隠れた行にだけ評価エラーを起こす
        // 式が利用者の `WHERE` に混じっても、ポリシーが先に行を除くため存在が推測できない）。偽なら
        // スロットを消費させず、疎コーパスにも蓄積しない（BM25 の統計に隠れた行を入れない）。
        // `scan_scalar_columns` は全列を復号するため、ポリシーの参照列の取り違えは起きない。
        if let Some(policy) = row_policy_ref {
            if !policy
                .passes(
                    &scanned,
                    id,
                    embedding,
                    embedding.len(),
                    &mut policy_scratch,
                )
                .map_err(expr_eval_error_to_arena)?
            {
                return Ok(false);
            }
        }
        // Issue #919・SQL-26: `scan_scalar_columns`（マスクなし）は全列を
        // デコードするため、マスク外＝実 NULL の取り違えは生じない。
        // DISTANCE 先行時（`!plan.scalar_prefilter`）の SCALAR 事後フィルタ判定を
        // ここで（生の `scanned: Vec<Option<ScalarRef>>` に対して）確定させ、
        // `postfilter_verdicts` へ記録する。DISTANCE 段の後で `Value` から
        // `ScalarRef` へ逆変換して判定し直すと実 NULL と型不一致（INTEGER・
        // BIGINT・ARRAY 列）が区別できなくなる（上記 `postfilter_verdicts`
        // 宣言のコメント参照）ため、区別可能なこの時点で 1 回だけ評価する。
        // SCALAR 先行時は下の早期 return が担保する（到達すれば常に一致済み）。
        // TASK-208・Issue #912/#913: DISTANCE 先行時は OR 群（`bound.or_filters`）の
        // 宣言的（メタデータ）部分も、同じ生の `scanned`（`row_codec::ScalarRef`）に
        // 対してここで判定する。`needed_column_indices`（上記）が OR 群参照列を
        // 含むため必要な値は必ず保持済み。
        //
        // 式述語を含む OR 群（`or_filters_have_expr`）は、式述語自体の評価
        // （ゼロ除算等でエラーを返しうる）を DISTANCE 段の後、実際に Top-k として
        // 選ばれた行に限って行う（codex-review 指摘対応: 式評価を全可視行へ
        // 前倒しすると、Top-k 外の行のエラーまでクエリ全体の失敗にしてしまう）。
        // ここでは判定結果を（`postfilter_verdicts` 以外に）一切保持せず、宣言的
        // 部分だけで「式述語の値に関わらず不一致」と確定できる行
        // （`OrGroupMetadataVerdict::is_definitely_false`）だけを、この場限りの
        // 一時的な木（`&scanned` を借用するだけで `candidate_columns` とは独立）
        // で判定し安全に除外する（式を一切評価しないため）。DISTANCE 段の後の
        // 最終判定（式述語を含む場合）は `candidate_columns`（`Value`。`Value::Text`
        // 以外の型も含め、`needed_column_indices` に含まれる列は取り違えなく
        // 保持される）から `scanned` 相当を再構成し、既存の `BoundOrGroup::matches`
        // をそのまま再利用する（第 2 の評価器・行ごとの無制限な判定結果保持を
        // 作らない。codex-review 指摘対応: `Vec<OrGroupMetadataVerdict>` を
        // スロットごとに保持すると、最大可視行数〔100 万〕× OR 群の分岐数分の
        // メモリをアリーナのバイト予算とは別に無制限に消費してしまう）。
        let scalar_postfilter_matched = if plan.scalar_prefilter {
            true
        } else {
            let metadata_matched =
                declarative_filter::matches_all(&bound.metadata_filters, &scanned);
            if or_filters_have_expr {
                let or_definitely_false = bound
                    .or_filters
                    .iter()
                    .any(|group| group.metadata_verdict(&scanned).is_definitely_false());
                metadata_matched && !or_definitely_false
            } else {
                metadata_matched
                    && bound
                        .or_filters
                        .iter()
                        .try_fold(true, |acc, group| {
                            if !acc {
                                return Ok(false);
                            }
                            group.matches(&scanned, id, embedding, embedding.len(), &mut or_scratch)
                        })
                        .map_err(expr_eval_error_to_arena)?
            }
        };
        // SCALAR 先行（既定）の場合のみここでメタデータフィルタ（TASK-147・EXT-3。
        // 等価・前方一致）を事前適用する。DISTANCE 先行（`HINT ORDER`）の場合は
        // 可視行を無条件に通過させ、DISTANCE 段の後で `apply_scalar_postfilter` が
        // 事後適用する（§モジュールドキュメント参照）。
        if plan.scalar_prefilter {
            if !declarative_filter::matches_all(&bound.metadata_filters, &scanned) {
                return Ok(false);
            }
            // TASK-79（SQL-9）: `WHERE` の式述語（宣言的 UDF・組み込み関数呼び出し）を
            // 既存のメタデータフィルタと同じ SCALAR 段の一部として事前適用する。可視行
            // （RLS-8 の暗黙適用を通過した行）にのみ到達するため、不可視行では
            // 式が一切評価されない。評価エラー（0 除算・非有限値等）は当該行を
            // 黙ってスキップせず、クエリ全体の失敗として fail-closed に伝播する
            // （`expr_eval_error_to_arena` 経由で `22000`／`54000` へ写像）。
            for program in &bound.expr_filter_programs {
                match program
                    .eval(id, embedding, &scanned, &mut expr_scratch)
                    .map_err(expr_eval_error_to_arena)?
                {
                    udf_call::ExprValue::Bool(true) => {}
                    // NULL（UNKNOWN）は `WHERE` で偽と同義に扱う（Issue #919・
                    // SQL-26（AC2）と Issue #921・SQL-26 の共有契約）。
                    udf_call::ExprValue::Bool(false) | udf_call::ExprValue::Null => {
                        return Ok(false)
                    }
                    // 束縛段（`sql::parser::bind_in_session`）が `WHERE` 式述語の型を
                    // `Bool` に限定済みのため到達しない（`ExprType::Bool` 検査参照）。
                    _ => {
                        return Err(ArenaError::InvalidInput(
                            "WHERE expression did not evaluate to a boolean".to_string(),
                        ))
                    }
                }
            }
            // TASK-208・SQL-24（Issue #912）: `WHERE` の OR 群を、既存の
            // メタデータフィルタ・式述語と同じ SCALAR 事前フィルタ段の一部として
            // 適用する（宣言順で AND 結合される最後の条件群という位置づけ）。
            for group in &bound.or_filters {
                if !group
                    .matches(&scanned, id, embedding, embedding.len(), &mut or_scratch)
                    .map_err(expr_eval_error_to_arena)?
                {
                    return Ok(false);
                }
            }
        }
        // Issue #357: キャッシュヒット時（`skip_sparse_accumulation`）は疎コーパスの
        // 複製蓄積自体を省略する（フュージョン段でキャッシュ済み索引をそのまま使う
        // ため、ここで文書を複製・保持する必要がない。上のキャッシュ lookup のドキュ
        // メント参照）。
        if is_hybrid && !skip_sparse_accumulation {
            if let Some(idx) = text_column_index {
                if let Some(t) = scanned
                    .get(idx)
                    .copied()
                    .flatten()
                    .and_then(|v| v.as_text())
                {
                    if sparse_docs.len() >= crate::sparse::MAX_CORPUS_DOCS {
                        return Err(ArenaError::CapacityExceeded);
                    }
                    let owned = try_alloc_text_for_budget(
                        t,
                        &mut sparse_bytes,
                        crate::sparse::MAX_CORPUS_BYTES,
                    )?;
                    // 疎コーパスの文書 id もスロット番号（`DocId = u64`）にする。
                    // 行 `id` を使うと、同一 `id` の可視行が 2 テナント分あるときに
                    // `SparseIndex::build` が `DuplicateDocId` で失敗し、ハイブリッド
                    // SQL 全体が落ちる（Bugbot Medium 指摘。対象ビヘイビア: TABLE-12）。
                    let doc_id = u64::try_from(slot).map_err(|_| ArenaError::CapacityExceeded)?;
                    sparse_docs.push((doc_id, owned));
                }
                // NULL 本文は疎側に含めない（密のみへ寄与する）。
            }
        }
        // スカラー条件（あれば）を通過した行のみを、投影段で再利用するために保持する。
        // ただし投影で実際に参照される列（`needed_column_indices`）だけを複製し、
        // それ以外は `Value::Null` として保持する（複製しない）。行を保持することで
        // 増える累計バイト量（行構造体分 `row_struct_bytes` を先に、Text 実体分は
        // 複製する列ごとに）を、それぞれの確保の**前**に検証し、上限超過は
        // fail-closed に `ArenaError::CapacityExceeded`（`map_arena_error` 経由で
        // `PayloadTooLarge`）として拒否する（投影列を持たない `SELECT id ...` でも、
        // 候補行数に比例する `Vec<Value>` 構造体分だけで無制限に積み上がらない
        // ようにする）。行単位の上限は「投影された列と hybrid 本文 1 本のみが複製
        // 対象になる」という構造そのものが担保する（必要な列だけを、必要な分だけ
        // 確保前に検証してから複製するため、行あたりの複製量は投影列の実バイト数
        // を超えない）。
        candidate_scalar_bytes = try_accumulate_budget(
            candidate_scalar_bytes,
            row_struct_bytes,
            MAX_CANDIDATE_SCALAR_BYTES,
        )?;
        // 投影で参照される列が 1 つも無い（`SELECT id ...`。TASK-83 条件7 の C1
        // 規範形）場合、下のループは全件 `Value::Null` を積むだけになる。その値は
        // `project_rows` で一切読まれない（`candidate_columns.get(slot)` は存在
        // 確認のみに使われ、`ProjectedColumn::Id` のみの投影では中身を見ない。
        // `project_rows` のドキュメント参照）ため、行数分のヒープ確保・push を
        // 省略できる（Issue #314・SQL-1・TASK-83 条件7: SQL 表層 C1 経路の固定
        // コスト削減）。`Vec::new()` は容量 0 でヒープ確保しない。スロット添字
        // 契約（`candidate_columns[slot]` が可視行と 1 対 1）は空 `Vec` でも
        // `candidate_columns.push` によって維持される。
        let kept: Vec<Value> = if needed_column_indices.is_empty() {
            Vec::new()
        } else {
            let mut kept: Vec<Value> = Vec::new();
            kept.try_reserve_exact(scanned.len()).map_err(|e| {
                ArenaError::AllocationFailed(format!("failed to reserve scalar column slots: {e}"))
            })?;
            for (idx, slot) in scanned.into_iter().enumerate() {
                if !needed_column_indices.contains(&idx) {
                    kept.push(Value::Null);
                    continue;
                }
                match slot {
                    None => kept.push(Value::Null),
                    Some(row_codec::ScalarRef::Text(t)) => {
                        let owned = try_alloc_text_for_budget(
                            t,
                            &mut candidate_scalar_bytes,
                            MAX_CANDIDATE_SCALAR_BYTES,
                        )?;
                        kept.push(Value::Text(owned));
                    }
                    Some(row_codec::ScalarRef::Integer(v)) => kept.push(Value::Integer(v)),
                    Some(row_codec::ScalarRef::BigInt(v)) => kept.push(Value::BigInt(v)),
                    // REAL/DOUBLE は固定長のためヒープ確保・バイト予算計上を
                    // 要しない（`Value::Real`/`Value::Double` はスタック上の値）。
                    Some(row_codec::ScalarRef::Real(v)) => kept.push(Value::Real(v)),
                    Some(row_codec::ScalarRef::Double(v)) => kept.push(Value::Double(v)),
                    Some(row_codec::ScalarRef::Enum(label)) => {
                        let owned = try_alloc_text_for_budget(
                            label,
                            &mut candidate_scalar_bytes,
                            MAX_CANDIDATE_SCALAR_BYTES,
                        )?;
                        kept.push(Value::Enum(owned));
                    }
                    Some(row_codec::ScalarRef::Bool(b)) => {
                        kept.push(Value::Bool(b));
                    }
                    Some(row_codec::ScalarRef::Date(d)) => {
                        kept.push(Value::Date(d));
                    }
                    Some(row_codec::ScalarRef::Timestamp(t)) => {
                        kept.push(Value::Timestamp(t));
                    }
                    Some(row_codec::ScalarRef::Time(t)) => {
                        kept.push(Value::Time(t));
                    }
                    Some(row_codec::ScalarRef::TimestampTz(t)) => {
                        kept.push(Value::TimestampTz(t));
                    }
                    Some(row_codec::ScalarRef::Interval(v)) => {
                        kept.push(Value::Interval(v));
                    }
                    Some(row_codec::ScalarRef::Bit(r)) => {
                        let owned = try_alloc_bit_for_budget(
                            r,
                            &mut candidate_scalar_bytes,
                            MAX_CANDIDATE_SCALAR_BYTES,
                        )?;
                        kept.push(Value::Bit(owned));
                    }
                    Some(row_codec::ScalarRef::HalfVec(body)) => {
                        let owned = try_alloc_halfvec_for_budget(
                            body,
                            &mut candidate_scalar_bytes,
                            MAX_CANDIDATE_SCALAR_BYTES,
                        )?;
                        kept.push(Value::HalfVec(owned));
                    }
                    Some(row_codec::ScalarRef::Int8Vec(body)) => {
                        let owned = try_alloc_int8vec_for_budget(
                            body,
                            &mut candidate_scalar_bytes,
                            MAX_CANDIDATE_SCALAR_BYTES,
                        )?;
                        kept.push(Value::Int8Vec(owned));
                    }
                    Some(row_codec::ScalarRef::SparseVec(body)) => {
                        let owned = try_alloc_sparsevec_for_budget(
                            body,
                            &mut candidate_scalar_bytes,
                            MAX_CANDIDATE_SCALAR_BYTES,
                        )?;
                        kept.push(Value::SparseVec(owned));
                    }
                    Some(row_codec::ScalarRef::Array(array_ref)) => {
                        let value = try_alloc_array_for_budget(
                            array_ref,
                            &mut candidate_scalar_bytes,
                            MAX_CANDIDATE_SCALAR_BYTES,
                        )?;
                        kept.push(value);
                    }
                    Some(row_codec::ScalarRef::Bytes(bytes)) => {
                        let owned = try_alloc_bytes_for_budget(
                            bytes,
                            &mut candidate_scalar_bytes,
                            MAX_CANDIDATE_SCALAR_BYTES,
                        )?;
                        kept.push(Value::Bytes(owned));
                    }
                    Some(row_codec::ScalarRef::Json(t)) => {
                        let owned = try_alloc_text_for_budget(
                            t,
                            &mut candidate_scalar_bytes,
                            MAX_CANDIDATE_SCALAR_BYTES,
                        )?;
                        kept.push(Value::Json(owned));
                    }
                    Some(row_codec::ScalarRef::Numeric(d)) => {
                        kept.push(Value::Numeric(d));
                    }
                    Some(row_codec::ScalarRef::Uuid(u)) => {
                        kept.push(Value::Uuid(u));
                    }
                }
            }
            kept
        };
        // `slot` は「これから push される行の添字」（アリーナ側の契約）。ここでの
        // push により `candidate_columns[slot] == kept` が成立する。両者がずれた場合は
        // 後続の投影で誤った行を返しうるため、デバッグビルドで不変条件を固定する。
        debug_assert_eq!(candidate_columns.len(), slot);
        candidate_columns.push(kept);
        debug_assert_eq!(postfilter_verdicts.len(), slot);
        postfilter_verdicts.push(scalar_postfilter_matched);
        Ok(true)
    };

    // キャッシュヒット時、SCALAR 段（`on_visible_row`）が全行を無条件に通過させる
    // だけ（＝恒等写像）であると静的に判定できる場合、行単位ループ自体
    // （`push_visible_row` の `tenant_id.to_string()` 複製・`GrowableArenaBuffers`
    // への再構築）を丸ごと省略し、キャッシュ済みスナップショットの `VectorArena` を
    // 直接借用する（Issue #363 追補: `build_from_cached_rls_rows` 経由の複製でも
    // redb 走査・デコードは避けられるが、行数が多いテーブルではこの per-row
    // コピー自体が支配的コストになることが実測〔`make bench-c1` 相当〕で判明した）。
    // 3 条件がすべて成り立つ場合のみ SCALAR 段が恒等写像になる（`on_visible_row`
    // の実装〔本関数冒頭〕参照）: (a) メタデータフィルタなし (b) 式述語なし
    // (c) hybrid でない（疎コーパス蓄積が不要）。この場合 `HINT ORDER` の内容
    // （`plan.scalar_prefilter`）によらず結果は変わらない（SCALAR 段が空判定で
    // ある以上、先行でも後行でも同じ）。
    //
    // Issue #453 以前は「投影が候補スカラー列を一切参照しない
    // （`needed_column_indices` が空）」も 4 つ目の条件だった。投影列を参照する
    // クエリはこの高速経路から外れ、`SELECT id ...`（Issue #314）以外は毎回
    // `build_from_cached_rls_rows` 経由の全行再構築を経ていた。`defer_projection`
    // （投影で参照するスカラー列のデコード自体を Top-k 確定後へ遅延する。上記
    // ドキュメント参照）の導入により、投影列の有無は SCALAR 段の恒等写像性に
    // 影響しなくなった（`defer_projection` が真のとき `on_visible_row` は
    // `needed_column_indices` の中身に関係なく空 `Vec` を積むだけの早期リターンに
    // なる）ため、この条件は不要になり撤去した。
    //
    // Issue #660 の改善候補 P1: (c) の「hybrid でない」は、hybrid が
    // `on_visible_row` で疎コーパス（本文 `TEXT` 列）を蓄積する必要があることに
    // 由来する条件だった。`SparseIndexCache`（Issue #357）がヒットした場合
    // （`skip_sparse_accumulation`）はその蓄積自体が省略される
    // （`on_visible_row` 本体の `if is_hybrid && !skip_sparse_accumulation`）ため、
    // hybrid でも SCALAR 段は恒等写像になり高速経路へ載せられる。ヒットした
    // 疎索引の `DocId` は構築時のスロット番号であり、高速経路が借用する
    // スナップショットのスロット番号と同一（同一 `(table, ctx)` × 同一テーブル
    // 世代のキャッシュキーで揃う。複製経路でも `build_from_cached_rls_rows` は
    // 全行を順に通すためスロット写像は恒等）。`skip_sparse_accumulation` が偽
    // （疎キャッシュミス・`sparse_cache` 非配線）の場合は従来どおり複製経路。
    //
    // 投影が候補スカラー列を参照する場合（`needed_column_indices` が非空）は
    // `defer_projection`（Issue #453・P2 で hybrid へも拡張）が Top-k 確定後の
    // 遅延デコードを担うため、高速経路側に追加条件は要らない
    // （`defer_projection` と本条件はいずれも同じ「SCALAR 段が恒等写像」を
    // 判定しており、hybrid 時の `skip_sparse_accumulation` 要求も共通）。
    let cache_fast_path_eligible = !row_filters_present && (!is_hybrid || skip_sparse_accumulation);

    // Issue #474: SCALAR 事前フィルタの索引対応述語形状の静的判定
    // （`sql::scalar_plan::classify_scalar_plan`）。索引の gated 構築（下記）と
    // 候補削減（「ヒットだが SCALAR 段に実質的な処理がある」分岐）の双方が参照
    // するため、`bound.metadata_filters`／`expr_filters` が変わらないこの
    // クエリ内で 1 回だけ計算する（`sql::hnsw_cache::classify_ann_plan` を
    // 一度だけ呼ぶ既存の流儀と同じ）。
    //
    // INDEX-10（Issue #1650）: 式索引の式一致を分類に加えるため、クエリと同一の `read_txn` から
    // 対象テーブルの式宣言（`resolve_expression_matcher_in_txn`）を解決する。opt-in なし・
    // 式候補なし（構造フィルタ）・`scalar_cache` なし・カタログ読み取り失敗では空のマッチャ
    // （＝従来の分類とビット単位で同じ）になる。以降の分類・候補収集は同じ `expr_finder` を通す。
    let expr_matcher = match (scalar_cache.as_ref(), read_txn.snapshot()) {
        (Some(scalar_access), Some(snapshot_txn)) if plan.scalar_prefilter => {
            crate::sql::scalar_index::resolve_expression_matcher_in_txn(
                snapshot_txn,
                &bound.table,
                schema,
                scalar_access.declarations_enabled,
                &bound.expr_filters,
            )
        }
        _ => crate::sql::expression_key_index::ExpressionIndexMatcher::empty(),
    };
    let expr_finder = |e: &crate::sql::udf_call::BoundExpr, ty: crate::sql::udf_call::ExprType| {
        expr_matcher.find(e, ty)
    };
    let scalar_plan_kind = crate::sql::scalar_plan::classify_scalar_plan_with(
        &crate::sql::scalar_plan::ScalarShapeInput {
            scalar_prefilter: plan.scalar_prefilter,
            metadata_filters: &bound.metadata_filters,
            expr_filters: &bound.expr_filters,
            or_filters: &bound.or_filters,
        },
        &expr_finder,
    );

    // INDEX-11（Issue #1656）: 通常の分類が `PlainScan` のクエリに限り、`WHERE`（Q）が部分索引の述語（P）を
    // 含意する索引の名前をクエリと同一の `read_txn` から解決する。式索引を含む通常の索引経路には
    // 触れず（カタログ読み取りは全走査になるクエリだけが払う）、解決できない・含意しない・opt-in
    // なしはいずれも空（全走査）。
    //
    // 健全性の不変条件: Q ⇒ P のとき部分索引の格納行は Q に一致する行の**上位集合**にすぎない
    // （残りの述語は未評価）。そのため部分索引の候補は必ず `on_visible_row` を再適用する経路へ流し、
    // 索引信頼マスク（`mask_trusted_defer`。完全被覆が前提）には決して入れない。
    let partial_names: Vec<String> = match (scalar_cache.as_ref(), read_txn.snapshot()) {
        (Some(scalar_access), Some(snapshot_txn))
            if scalar_access.declarations_enabled
                && plan.scalar_prefilter
                && bound.has_where_filters()
                && scalar_plan_kind == crate::sql::scalar_plan::ScalarPlan::PlainScan =>
        {
            crate::sql::scalar_index::resolve_implied_partial_indexes_in_txn(
                snapshot_txn,
                &bound.table,
                schema,
                scalar_access.declarations_enabled,
                (
                    &bound.metadata_filters,
                    &bound.expr_filters,
                    &bound.or_filters,
                ),
            )
        }
        _ => Vec::new(),
    };

    let rls_hook = ImplicitRlsHook::new(ctx);
    // 借用元を関数スコープ末尾まで生かすための保持先（`arena` はこのいずれかを
    // 指す `&VectorArena` になる。ミス／フォールバック経路は `owned_arena` へ、
    // 高速経路は `cache_hit_snapshot`〔`Arc` でキャッシュ本体と共有〕へ格納する）。
    // `Option::insert` で値を格納しつつそのまま `&mut T`（ここでは即座に `&T` へ
    // 落とす）を受け取ることで、受信データ経路での `unwrap`/`expect` 禁止
    // （.claude/rules/coding-rust.md）に抵触する「直後に取り出す」形の
    // `expect("just assigned")` を書かずに済む。
    let mut owned_arena: Option<VectorArena> = None;
    let mut cache_hit_snapshot: Option<std::sync::Arc<crate::sql::arena_cache::SqlArenaSnapshot>> =
        None;
    // Issue #473: スカラー列二次索引（`scalar_index::ScalarIndex`）の gated 構築
    // （§4.4）が使う `SqlArenaSnapshot` の保持先。索引は `arena_cache` 経由で
    // スナップショットが手に入った経路（ヒット・ミスいずれも）でのみ構築する
    // （`arena_cache` が `None` の場合はこのクエリでは構築しない。索引の消費
    // 〔候補削減〕は本 Issue のスコープ外。モジュールドキュメント参照）。
    let mut scalar_snapshot_for_index: Option<
        std::sync::Arc<crate::sql::arena_cache::SqlArenaSnapshot>,
    > = None;
    // Issue #474: 索引消費の候補削減（下記「ヒットだが SCALAR 段に実質的な
    // 処理がある」分岐）が `ScalarIndexCache::lookup` を既に呼んだ場合、その
    // 結果（`Some(index)` を得られたか）をここへ記録する。直後の gated 構築
    // ブロック（`already_cached` の判定）が同じクエリ中に重複して `lookup` を
    // 呼ぶと、`lookup` 自体が副作用として `hits`/`misses` 統計を加算するため、
    // 観測用カウンタが実際の照会回数（1 回）より多く計上されてしまう
    // （`ScalarIndexCacheStats` はテナント存在情報を含まない機微性の低い値だが、
    // 二重計上は観測契約を破る。`tests/scalar_index_cache.rs` が固定）。
    let mut scalar_index_lookup_hit: Option<bool> = None;
    // Issue #654: 候補削減が「絞る」だけに使われ、`VectorArena` への複製
    // （`build_from_cached_rls_rows_subset`）を経ずキャッシュ済みスナップショットの
    // `VectorArena` を借用したままスロットマスクで直接探索できた場合、通過した
    // 元スロット番号（`arena`＝`snapshot.arena()` に対する添字。狭義昇順）を
    // ここへ記録する。`Some` の場合、下の `slot_ids` 生成・DISTANCE 段は
    // `provider.search`（複製前提）ではなく `provider.search_subset`（マスク）を
    // 使う。対象は `Ranking::Distance`（`!is_hybrid`）——HNSW `Subset` 形状
    // （`hnsw_subset_eligible`）も含む（Issue #676。DISTANCE 段が
    // `sql::hnsw_cache::prepare_subset_from_slots` で plain scan 縮退と判明した
    // 場合のみ本フィールドをそのまま使い、ANN 探索へ進む場合はそこで初めて
    // `build_from_cached_rls_rows_subset` を呼び複製する。hybrid `Subset` 形状
    // （`hnsw_hybrid_subset_eligible`）は対象外のまま従来どおり複製経路。
    // モジュールドキュメント冒頭・`docs/design/scalar-index-mask-search.md`・
    // `docs/design/hnsw-rls-cardinality-switch.md` 参照）。
    let mut mask_kept_slots: Option<Vec<u32>> = None;
    // Issue #660 系（Step 4）: 索引信頼マスク経路（下記）を通った場合に立てる。
    // この経路は `on_visible_row` を一度も呼ばないため `candidate_columns` が
    // 空のままになる。投影がスカラー列を参照する場合の取得元は
    // `defer_projection`（Issue #453）と同じ `ScalarSource::Deferred`
    // （キャッシュヒット済みスナップショットの metadata をスロット添字で引く）
    // に委ねる必要があるため、投影段の分岐で `defer_projection` と同値に扱う。
    // `defer_projection` 自体は `WHERE` なしを要求するためこの経路では常に偽。
    let mut mask_trusted_defer = false;
    let scan_started = stage_start(&stats);
    let arena: &VectorArena = match arena_cache {
        None => owned_arena.insert(
            VectorArena::build_filtered_with_rows_from_source_in_txn(
                read_txn,
                &bound.table,
                bound.dense_source,
                rls_hook.predicate(),
                on_visible_row,
            )
            .map_err(|e| map_arena_error(&bound.table, e))?,
        ),
        Some(access) => {
            let sql_cache = access.cache;
            let storage = access.storage;
            if let Some(snapshot) = sql_cache.lookup(
                storage,
                crate::storage::read_source::require_snapshot(read_txn)?,
                &bound.table,
                ctx,
            ) {
                if cache_fast_path_eligible {
                    // 高速経路: SCALAR 段が恒等写像なので `on_visible_row` を
                    // 一切呼ばず（呼んでも常に `Ok(true)` を返すだけで副作用が
                    // ない）、`candidate_columns` だけスロット数分の空 `Vec` で
                    // 埋める（`on_visible_row` 本体の「`needed_column_indices` が
                    // 空なら `Vec::new()` を積むだけ」という既存分岐と同じ結果を、
                    // 呼び出しなしで再現する。空 `Vec` はヒープ確保しないため
                    // 行数分の確保コストも発生しない）。
                    candidate_columns
                        .try_reserve_exact(snapshot.arena().len())
                        .map_err(|e| {
                            map_arena_error(
                                &bound.table,
                                ArenaError::AllocationFailed(format!(
                                    "failed to reserve candidate column slots: {e}"
                                )),
                            )
                        })?;
                    for _ in 0..snapshot.arena().len() {
                        candidate_columns.push(Vec::new());
                    }
                    // `cache_fast_path_eligible` は `bound.metadata_filters.is_empty()`
                    // を前提とする（上記算出式）ため、SCALAR 事後フィルタは常に
                    // 無条件一致（`postfilter_verdicts` のドキュメント参照）。
                    postfilter_verdicts
                        .try_reserve_exact(snapshot.arena().len())
                        .map_err(|e| {
                            map_arena_error(
                                &bound.table,
                                ArenaError::AllocationFailed(format!(
                                    "failed to reserve postfilter verdict slots: {e}"
                                )),
                            )
                        })?;
                    postfilter_verdicts.resize(snapshot.arena().len(), true);
                    // Issue #453: `cache_hit_snapshot` を `.insert()`（排他借用）
                    // ではなく通常代入 + `.as_ref()`（共有借用）で埋める。投影段
                    // （`defer_projection`）が Top-k 確定後に `cache_hit_snapshot`
                    // の `metadata()` を再度参照するため、`arena` 変数の生存期間中
                    // ずっと排他借用が居座る `.insert()` の戻り値を使うと、後続の
                    // 共有借用（`scalar_source` の組み立て）と競合する（E0502）。
                    // 共有借用同士は共存できるためこの形にする。
                    scalar_snapshot_for_index = Some(std::sync::Arc::clone(&snapshot));
                    // 借用高速経路の観測用カウンタ（`SqlArenaCacheStats::
                    // fast_path_borrows`）。hybrid がこの経路へ載ったことの
                    // 非 vacuous な証跡としてテストが参照する。
                    sql_cache.record_fast_path_borrow();
                    cache_hit_snapshot = Some(snapshot);
                    cache_hit_snapshot
                        .as_ref()
                        .ok_or_else(|| {
                            map_arena_error(
                                &bound.table,
                                ArenaError::AllocationFailed(
                                    "cache hit snapshot missing immediately after assignment"
                                        .to_string(),
                                ),
                            )
                        })?
                        .arena()
                } else {
                    // ヒットだが SCALAR 段に実質的な処理がある。
                    //
                    // Issue #474: `bound.metadata_filters`/`expr_filters` が
                    // 索引対応述語（`sql::scalar_plan::classify_scalar_plan`）
                    // のみからなる場合、`ScalarIndex::resolve_candidates` が
                    // 削減した候補スロットだけを
                    // `build_from_cached_rls_rows_subset` へ渡し、行単位の
                    // `scan_scalar_columns`/`matches_all`/式述語評価
                    // （`on_visible_row`）を可視行全件ではなく候補行のみに
                    // 適用する。非対応形状・索引未消費（列未索引・`id_index`
                    // が `None`・選択度超過・索引↔スナップショット同一性
                    // 不一致のいずれか）の場合は、従来どおりキャッシュ済み
                    // スナップショットへ `on_visible_row` を全行再適用する
                    // （モジュールドキュメント「RLS → SCALAR → DISTANCE」の
                    // 責務境界・クエリ結果はいずれの経路でも不変。索引は
                    // 候補行を「絞る」ことしかできず「通す」ことはできない
                    // ため、`on_visible_row` を省略しない）。
                    let expected_dim = crate::arena::dense_dim_of(schema, bound.dense_source)
                        .map_err(|e| map_arena_error(&bound.table, e))?;
                    scalar_snapshot_for_index = Some(std::sync::Arc::clone(&snapshot));

                    let mut index_candidate_slots: Option<Vec<u32>> = None;
                    // 候補が「一致集合」（通常の索引で完全被覆）か、部分索引由来の上位集合か。
                    let mut candidates_exact = true;
                    if scalar_plan_kind != crate::sql::scalar_plan::ScalarPlan::PlainScan
                        || !partial_names.is_empty()
                    {
                        if let Some(scalar_access) = scalar_cache.as_ref() {
                            let looked_up = scalar_access.cache.lookup(
                                scalar_access.storage,
                                crate::storage::read_source::require_snapshot(read_txn)?,
                                &bound.table,
                                ctx,
                            );
                            scalar_index_lookup_hit = Some(looked_up.is_some());
                            if let Some(index) = looked_up {
                                // 索引↔スナップショット同一性ガード（ADR
                                // 「実行時の同一性検査」節）: `ScalarIndexCache`
                                // のキーは `(table, ctx)` × 世代でありこの
                                // クエリの `snapshot` そのものの同一性ではない
                                // ため、行数・構築世代の両方が一致する場合に
                                // 限って候補を使う。不一致時は「絞る」経路を
                                // 使わず安全側（全走査）へ縮退するだけで
                                // クエリの正しさには影響しない。
                                if index.row_count() == snapshot.arena().len()
                                    && index.built_table_generation()
                                        == snapshot.built_table_generation_for_index()
                                {
                                    // 数値・日時・`NUMERIC`・`UUID` 列の範囲
                                    // 述語（`FilterOp::TypedCompare`。Issue
                                    // #891・TASK-199 で production 結線済み）は
                                    // `bound.metadata_filters` に混在したまま
                                    // 渡り、`ScalarIndex::candidates_for` が
                                    // 内部で振り分ける（Issue #893 production
                                    // 接続）。
                                    let resolution = if scalar_plan_kind
                                        == crate::sql::scalar_plan::ScalarPlan::PlainScan
                                    {
                                        // 部分索引（Issue #1656）。候補は上位集合のため再評価が必須。
                                        candidates_exact = false;
                                        index.resolve_partial_candidates(&partial_names)
                                    } else {
                                        match crate::sql::scalar_plan::collect_expr_index_predicates_with(&bound.expr_filters, &expr_finder) {
                                            Some(expr_preds) => index.resolve_candidates(&bound.metadata_filters, &expr_preds),
                                            // 分類が `PlainScan` 以外なら到達しないが、式述語を 1 件でも落とすと
                                            // 候補が上位集合になり fail-open になるため、非対応は全走査へ倒す。
                                            None => crate::sql::scalar_index::CandidateResolution::FallbackNoIndex,
                                        }
                                    };
                                    match resolution {
                                        crate::sql::scalar_index::CandidateResolution::Use(
                                            slots,
                                        ) => {
                                            index_candidate_slots = Some(slots);
                                        }
                                        crate::sql::scalar_index::CandidateResolution::FallbackNoIndex
                                        | crate::sql::scalar_index::CandidateResolution::FallbackSelectivity => {
                                            scalar_access.cache.record_plain_scan_fallback();
                                        }
                                    }
                                } else {
                                    scalar_access.cache.record_plain_scan_fallback();
                                }
                            }
                        }
                    }

                    // Issue #654・#676: 候補削減が発火し（`index_candidate_slots`
                    // が `Some`）、かつこのクエリが `Ranking::Distance` の場合、
                    // `VectorArena` への複製を経ずキャッシュ済みスナップショットの
                    // `VectorArena` をそのまま借用し、`filter_cached_rls_rows_subset`
                    // が返す元スロット番号だけを DISTANCE 段の候補マスクとして使う
                    // （§モジュールドキュメント「Issue #654」参照）。HNSW `Subset`
                    // 経路（`hnsw_subset_eligible`）も Issue #676 でここへ合流した
                    // ——DISTANCE 段が `sql::hnsw_cache::prepare_subset_from_slots`
                    // で plain scan 縮退と判定した場合はこのマスクをそのまま使い、
                    // ANN 探索へ進む場合はそこで初めて複製する（下の DISTANCE 段
                    // 参照）。hybrid の `Subset` 形状（疎コーパスの `DocId` が
                    // スロット番号に依存するため）のみ対象外で従来どおり複製経路
                    // を使う。
                    if let Some(slots) = index_candidate_slots.take() {
                        if !is_hybrid {
                            // Issue #660 系（Step 4）: 索引の候補集合を一致集合と
                            // して信頼し、候補スロットへの `on_visible_row` 再適用
                            // （masked decode ＋ `matches_all` ＋ 式述語評価）を
                            // 省く。信頼してよい不変条件は
                            // `sql::aggregate::count_star_only` のドキュメント
                            // （1〜3）と同型で、DISTANCE 経路では次をすべて満たす
                            // 場合に限る:
                            //
                            // 1. `WHERE` が索引で完全被覆されている——この分岐は
                            //    `scalar_plan_kind != PlainScan`（残余述語ゼロが
                            //    `sql::scalar_plan` の契約により静的に保証される）
                            //    かつ `resolve_candidates` が `Use` を返した場合
                            //    にしか到達しない。
                            // 2. 索引↔スナップショット同一性ガード（行数・構築
                            //    世代の一致）を通過している（直上の分岐で検査済み）。
                            // 3. hybrid でない（疎コーパスの `DocId` 割当が絡まない）
                            //    かつ HNSW `Subset` 形状でない——後者は ANN 探索へ
                            //    進む場合に `candidate_columns` をスロット写像
                            //    （`ScalarSource::EagerSubset`）で引く既存契約
                            //    （Issue #676）があり、本 Step の対象外として
                            //    従来どおり再適用経路を通す。
                            //
                            // 崩れた場合は下の従来経路（`filter_cached_rls_rows_
                            // subset` による候補行への `on_visible_row` 再適用）へ
                            // 落ちるだけで、クエリの正しさ・テナント境界は不変。
                            // 部分索引由来の候補（`candidates_exact == false`）は上位集合なので、
                            // 信頼マスクではなく `on_visible_row` 再適用経路を必ず通す（Issue #1656）。
                            let kept =
                                if !hnsw_subset_eligible && candidates_exact && !policy_present {
                                    if let Some(scalar_access) = scalar_cache.as_ref() {
                                        scalar_access.cache.record_index_trusted_mask_scan();
                                    }
                                    // 投影段は常に `ScalarSource::Deferred(Snapshot)`
                                    // 側へ倒す。`EagerSubset` は
                                    // `candidate_columns` が候補行ぶん埋まっている
                                    // ことを前提に `kept_slots` 経由で引く契約
                                    // （Issue #654）であり、この経路では
                                    // `on_visible_row` を一度も呼ばないため空のまま
                                    // ＝ fail-closed な内部エラーになる。投影列が
                                    // 無い（`SELECT id`）場合も `needed_mask` が
                                    // 全 false になるだけで Top-k 行のデコードは
                                    // 実質発生しない（`tests/scalar_index_mask_search.rs::
                                    // trusted_mask_matches_plain_scan_for_each_predicate_shape`
                                    // の `SELECT id` ケースが固定する）。
                                    mask_trusted_defer = true;
                                    slots
                                } else {
                                    VectorArena::filter_cached_rls_rows_subset(
                                        expected_dim,
                                        snapshot.arena(),
                                        snapshot.metadata(),
                                        &slots,
                                        on_visible_row,
                                        crate::arena::MAX_ARENA_ROWS,
                                        crate::arena::MAX_ARENA_TOTAL_BYTES,
                                    )
                                    .map_err(|e| map_arena_error(&bound.table, e))?
                                };
                            if let Some(scalar_access) = scalar_cache.as_ref() {
                                scalar_access.cache.record_index_scan();
                                scalar_access.cache.record_index_mask_scan();
                            }
                            mask_kept_slots = Some(kept);
                            cache_hit_snapshot = Some(snapshot);
                            cache_hit_snapshot
                                .as_ref()
                                .ok_or_else(|| {
                                    map_arena_error(
                                        &bound.table,
                                        ArenaError::AllocationFailed(
                                            "cache hit snapshot missing immediately after assignment"
                                                .to_string(),
                                        ),
                                    )
                                })?
                                .arena()
                        } else {
                            let built = VectorArena::build_from_cached_rls_rows_subset(
                                &bound.table,
                                expected_dim,
                                snapshot.arena(),
                                snapshot.metadata(),
                                &slots,
                                on_visible_row,
                                crate::arena::MAX_ARENA_ROWS,
                                crate::arena::MAX_ARENA_TOTAL_BYTES,
                            )
                            .map_err(|e| map_arena_error(&bound.table, e))?;
                            if let Some(scalar_access) = scalar_cache.as_ref() {
                                scalar_access.cache.record_index_scan();
                            }
                            owned_arena.insert(built)
                        }
                    } else {
                        // 可視全行の複製経路（`SqlArenaCacheStats::
                        // full_rebuild_copies`）。高速経路が働いていれば
                        // hybrid ではこのカウンタが増えない。
                        sql_cache.record_full_rebuild_copy();
                        let built = VectorArena::build_from_cached_rls_rows(
                            &bound.table,
                            expected_dim,
                            snapshot.arena(),
                            snapshot.metadata(),
                            on_visible_row,
                            crate::arena::MAX_ARENA_ROWS,
                            crate::arena::MAX_ARENA_TOTAL_BYTES,
                        )
                        .map_err(|e| map_arena_error(&bound.table, e))?;
                        owned_arena.insert(built)
                    }
                }
            } else {
                // ミス: 従来どおり redb を走査するが、`rls_capture` で RLS 通過行
                // （SCALAR 段の判定結果に関係なく全件）を同一走査の中で同時に採取し、
                // 次回以降のクエリが再利用できるスナップショットとしてキャッシュへ
                // 登録する（`SqlArenaCaptureBuilder` のドキュメント参照。容量超過等で
                // 採取を断念した場合はキャッシュへ反映しないだけで、このクエリ自体の
                // 応答には影響しない）。
                let expected_dim = crate::arena::dense_dim_of(schema, bound.dense_source)
                    .map_err(|e| map_arena_error(&bound.table, e))?;
                // `max_bytes`（第 3 引数）・`metadata_byte_cap`（第 4 引数）はいずれも
                // `MAX_ARENA_TOTAL_BYTES` を渡すが、クエリ本体（応答用アリーナ）と
                // 独立した別枠の予算ではない。`SqlArenaCaptureBuilder::push` へ渡す
                // `external_bytes_in_use`（応答用アリーナの現在使用量）と合算した
                // 単一のピーク予算として扱われる（Issue #379 codex-review P1 対応。
                // 型・`push` のドキュメント参照。以前は応答用アリーナ・採取用
                // embedding・採取用 metadata がそれぞれ独立に `MAX_ARENA_TOTAL_BYTES`
                // まで確保でき、単一クエリのピークメモリが最大で約 3 倍〔付随バッファ
                // 除く〕に膨らみ得た）。
                let mut capture = crate::arena::SqlArenaCaptureBuilder::new(
                    expected_dim,
                    crate::arena::MAX_ARENA_ROWS,
                    crate::arena::MAX_ARENA_TOTAL_BYTES,
                    crate::arena::MAX_ARENA_TOTAL_BYTES,
                );
                let mut rls_capture = |id: u64,
                                       tenant_id: &str,
                                       visibility,
                                       embedding: &[f32],
                                       metadata: &[u8],
                                       response_arena_bytes_in_use: usize|
                 -> std::result::Result<(), ArenaError> {
                    capture.push(
                        id,
                        tenant_id,
                        visibility,
                        embedding,
                        metadata,
                        response_arena_bytes_in_use,
                    );
                    Ok(())
                };
                let built = VectorArena::build_filtered_with_rows_from_source_in_txn_capturing(
                    read_txn,
                    &bound.table,
                    bound.dense_source,
                    rls_hook.predicate(),
                    on_visible_row,
                    &mut rls_capture,
                )
                .map_err(|e| map_arena_error(&bound.table, e))?;
                // キャッシュ登録用のテーブル世代は、クエリ実行そのものに使った
                // `read_txn`（＝この走査が観測したスナップショット）から読む。
                // `SqlArenaCache::insert` 側が挿入直前に別途フレッシュな世代と
                // 再照合するため、ここでの読み取りは「採取したスナップショットが
                // どの世代由来か」を記録するだけでよい。読み取り自体に失敗した場合は
                // キャッシュへ登録せず、クエリ応答（`built`）はそのまま返す
                // （fail-closed: 判定できないなら常駐させない。クエリ自体は失敗させない）。
                if let Ok(built_table_generation) =
                    crate::catalog::table_generation_in_txn(read_txn, &bound.table)
                {
                    if let Some((cache_arena, cache_metadata)) = capture.finish(&bound.table) {
                        let snapshot = crate::sql::arena_cache::SqlArenaSnapshot::new(
                            cache_arena,
                            cache_metadata,
                            ctx.clone(),
                            built_table_generation,
                        );
                        // Issue #473: `sql_cache.insert` は世代整合済みか否かに
                        // 関わらず常に構築済みスナップショットの `Arc` を返す
                        // （`SqlArenaCache::insert` のドキュメント参照。呼び出し元
                        // がこのクエリ自身の `read_txn` から構築した結果のため、
                        // このクエリ限りで使う分には stale にならない）。従来
                        // 捨てていた戻り値をスカラー索引の構築材料として保持する。
                        let inserted = sql_cache.insert(storage, &bound.table, ctx, snapshot);
                        scalar_snapshot_for_index = Some(inserted);
                    }
                }
                owned_arena.insert(built)
            }
        }
    };

    // Issue #473: スカラー列二次索引（`scalar_index::ScalarIndex`）の gated 構築。
    // Issue #474 で建てゲート条件を `bound.metadata_filters` の非空判定から
    // `classify_scalar_plan(..) != PlainScan` へ拡張した（`id` 単純比較のみ
    // （`metadata_filters` は空）のクエリでも索引が構築されないと、上記の
    // 候補削減分岐が `lookup` で永久にミスし続け索引を一切消費できないため）。
    // `arena_cache` 経由で得たスナップショットから索引を構築しキャッシュへ登録
    // する。構築済み索引は「ヒットだが SCALAR 段に実質的な処理がある」分岐
    // （上記）で候補削減にも消費される。構築・登録の失敗はこのクエリを失敗させ
    // ない（fail-soft な派生キャッシュ。`scalar_index::ScalarIndexCache` の
    // ドキュメント参照）。
    if let (Some(scalar_access), Some(snapshot_for_scalar)) =
        (scalar_cache.as_ref(), scalar_snapshot_for_index.as_ref())
    {
        if scalar_plan_kind != crate::sql::scalar_plan::ScalarPlan::PlainScan
            || !partial_names.is_empty()
        {
            // Issue #474: 上記の候補削減分岐が同じクエリ中に既に `lookup` を
            // 呼んでいれば（`scalar_index_lookup_hit`）その結果を再利用し、
            // `lookup` の重複呼び出しによる `hits`/`misses` 統計の二重計上を
            // 避ける（呼んでいなければ通常どおり照会する）。
            let already_cached = match scalar_index_lookup_hit {
                Some(hit) => hit,
                None => scalar_access
                    .cache
                    .lookup(
                        scalar_access.storage,
                        crate::storage::read_source::require_snapshot(read_txn)?,
                        &bound.table,
                        ctx,
                    )
                    .is_some(),
            };
            if !already_cached {
                // 索引宣言（Issue #1065）をこのクエリの `read_txn` から解決する。
                // カタログ読み取り失敗は「宣言なし→自動」へは倒さず構築を
                // 断念する（`resolve_scalar_index_target_in_txn` ドキュメント
                // 参照。構築断念はこの派生キャッシュの fail-soft 契約の範囲内で、
                // クエリ自体は plain scan へ縮退するだけで失敗しない）。
                let (resolved_target, expression_keys) =
                    crate::sql::scalar_index::resolve_scalar_index_target_and_expression_keys_in_txn(
                        crate::storage::read_source::require_snapshot(read_txn)?,
                        &bound.table,
                        scalar_access.declarations_enabled,
                    );
                match resolved_target {
                    Ok(target) => {
                        match crate::sql::scalar_index::ScalarIndex::build_targeted_with_expressions(
                            schema,
                            snapshot_for_scalar,
                            target.as_target(),
                            &expression_keys,
                        ) {
                            Ok(index) => {
                                let _ = scalar_access.cache.insert(
                                    scalar_access.storage,
                                    &bound.table,
                                    ctx,
                                    index,
                                );
                            }
                            Err(_) => {
                                scalar_access.cache.record_build_failure();
                            }
                        }
                    }
                    Err(()) => {
                        scalar_access.cache.record_build_failure();
                    }
                }
            }
        }
    }

    // provider へ渡す id は行 `id` ではなく**アリーナのスロット番号**（0..n）にする。
    // 行 `id` の一意性スコープはテナント内（対象ビヘイビア: TABLE-12）であり、1 つの
    // 可視集合に同じ `id` の行が複数含まれうるため、`id` のままでは
    // (a) provider 結果の重複検証、(b) RRF 融合の結合キー、(c) 投影段の行同定 の
    // いずれもが別テナントの行を取り違えうる（Bugbot High/Medium 指摘）。スロット番号は
    // 可視集合内で一意かつ `(tenant_id, id)` の行と 1 対 1 に対応するため、これらの
    // 契約が構造的に回復する。クライアントへ返す `ResultRow.id` は投影段で
    // `arena.ids()[slot]`（本来の行 id）へ戻す。
    // Issue #654: `mask_kept_slots` が `Some` の場合、`arena` はキャッシュ済み
    // スナップショットの `VectorArena` を丸ごと借用したまま（複製していない）で
    // あり、候補は `mask_kept_slots` が指す元スロット番号だけに絞る。`None` の
    // 場合は従来どおり `arena` の全スロット（`0..arena.ids().len()`）を候補にする
    // （`arena` 自体が候補選択済みの縮約アリーナであるため）。
    let mut slot_ids: Vec<u64> = Vec::new();
    match mask_kept_slots.as_ref() {
        Some(kept) => {
            slot_ids
                .try_reserve_exact(kept.len())
                .map_err(|e| SqlSurfaceError::Internal {
                    detail: format!("failed to reserve candidate slot ids: {e}"),
                })?;
            for &slot in kept {
                slot_ids.push(slot as u64);
            }
        }
        None => {
            slot_ids.try_reserve_exact(arena.ids().len()).map_err(|e| {
                SqlSurfaceError::Internal {
                    detail: format!("failed to reserve candidate slot ids: {e}"),
                }
            })?;
            for slot in 0..arena.ids().len() {
                let slot_id = u64::try_from(slot).map_err(|_| SqlSurfaceError::Internal {
                    detail: "candidate slot index does not fit in u64".to_string(),
                })?;
                slot_ids.push(slot_id);
            }
        }
    }
    // スロット番号は重複しないため、多重集合の各件数は必ず 1 になる
    // （`core::provider_result_is_valid` の (3)(4) 検証はそのまま使える）。

    // Issue #2043・TABLE-26: NULL の VECTOR 行（空 embedding）は arena にスロットを持つ（疎側の
    // DocId・投影が同じスロット番号を使うため）が、密側の kNN 候補には入れない。NULL 行が 1 件も
    // 無ければ `None` で、以降の全経路は従来と同一に動く。HNSW の索引は NULL 行を含められない
    // ため、NULL 行を含む arena では HNSW 経路を使わず（下のシャドーイング）、同じ候補集合
    // （`dense_slots`）の厳密走査へ倒す（結果は経路間で一致する）。
    let dense_slots: Option<Vec<u32>> = if arena.null_row_count() == 0 {
        None
    } else {
        match mask_kept_slots.as_ref() {
            Some(kept) => arena.dense_subset(kept),
            None => arena.dense_slots(),
        }
        .map_err(|e| map_arena_error(&bound.table, e))?
    };
    // Issue #2043: 密側（NULL 行除外後）の返却 id 検証用の多重集合。provider へ実際に渡した候補
    // （`dense_slots`、無ければ全スロット）に限定する。疎側・hybrid の可視集合は
    // 全スロット（`slot_ids`）のまま保持する。
    // Issue #3220: `slot_ids` が実際に 0..n の恒等列で `dense_slots` が無いときだけ HashMap を
    // 作らず O(1) 判定にする（mask で絞った kept・NULL 行除外は従来の多重集合へ倒す）。
    let dense_id_counts = core::SearchedIds::from_ids_checked(&slot_ids, dense_slots.as_deref());
    let has_null_rows = arena.null_row_count() != 0;
    // 静的には HNSW 適格だったのに実行時の NULL 行で外れた縮退は、`EXPLAIN ANALYZE` の観測へ
    // 厳密走査への切り替えとして記録する（Issue #2056。`has_null_rows` は自テナントの可視行だけで決まる）。
    if has_null_rows
        && (hnsw_full_visible_eligible
            || hnsw_subset_eligible
            || hnsw_hybrid_full_visible_eligible
            || hnsw_hybrid_subset_eligible)
    {
        crate::sql::hnsw_observe::note(|o| {
            o.exact_scan_switches = o.exact_scan_switches.saturating_add(1);
        });
    }
    let hnsw_full_visible_eligible = hnsw_full_visible_eligible && !has_null_rows;
    let hnsw_subset_eligible = hnsw_subset_eligible && !has_null_rows;
    let hnsw_hybrid_full_visible_eligible = hnsw_hybrid_full_visible_eligible && !has_null_rows;
    let hnsw_hybrid_subset_eligible = hnsw_hybrid_subset_eligible && !has_null_rows;
    // SQL-76 (2)(3): Scan 段の終端。出力行数は DISTANCE 段へ渡す RLS・ポリシー通過後の候補スロット数
    // （arena のキャッシュヒット有無によらず同じ値）。
    stage_end(
        &mut stats,
        ExecStage::Scan,
        scan_started,
        slot_ids.len(),
        None,
    );

    // `precision` 時は DISTANCE 段の取得件数を `bound.limit` より広く取る
    // （`LIMIT 1` でも Top-2 を取得し、`precision::apply_gate` のマージン判定を
    // 行えるようにする。`crate::precision` モジュールドキュメント参照）。`recall`
    // 時は従来どおり `bound.limit`。
    //
    // `!plan.scalar_prefilter`（DISTANCE 先行・SCALAR 事後フィルタ経路）では
    // `bound.limit.max(2)` 件だけを取得すると、事後フィルタで候補が間引かれた
    // 結果「Top-2 が最初から存在しなかった」のか「取得件数不足で Top-2 を
    // 取りこぼしただけ」なのかを区別できない。後者を前者と誤認すると
    // `precision::apply_gate` が「Top-2 不在＝マージン条件成立」と誤判定し、
    // 本来は僅差で拒否すべき候補を通す fail-open 経路になる（codex-review・
    // Bugbot 指摘。SEARCH-9 は確信度不足時の fail-closed を要求する）。この
    // 経路のみ可視集合全体（`arena.ids().len()`。`ImplicitRlsHook` で RLS 済み）
    // を取得し、事後フィルタ後の残存件数が「WHERE を満たす候補の完全な順位列」
    // になるようにする。`core::MAX_SEARCH_K` でクランプする（下記 `const _` で
    // `2 <= core::MAX_SEARCH_K` を固定済みのため `k_eff` は常に provider・RRF
    // 設定の許容範囲に収まる）。
    // RLS-13（Issue #2279）: ポリシー適用表の `Subset` 形状では、テナント可視の全集合スナップショット
    // から索引ベースを用意する（`prepare_subset` はベース未構築だと構築せず plain scan に縮退するため）。
    // スナップショットが無い（キャッシュ無効・書き込み txn 由来）ときは何もせず、厳密走査で正しい結果になる。
    if policy_present && (hnsw_subset_eligible || hnsw_hybrid_subset_eligible) {
        if let (Some(access), Some(snapshot)) =
            (hnsw_cache.as_ref(), scalar_snapshot_for_index.as_ref())
        {
            crate::sql::hnsw_cache::prepare_base_from_full_visible(
                access,
                crate::storage::read_source::require_snapshot(read_txn)?,
                &bound.table,
                ctx,
                snapshot.arena(),
            );
        }
    }

    // Issue #2008・SQL-33 (8)・SQL-73 (3): 取得件数は `LIMIT + OFFSET`（非 precision）。先頭 `OFFSET`
    // 件は RLS 安全網の後で捨てる（下の `skip_front`）。HNSW・厳密走査・hybrid はいずれもこの
    // `k_eff` を探索件数として受けるため、経路間の恒等式が構造的に成り立つ。静的に決まらない
    // precision（SCALAR 事後フィルタ）だけ可視件数から求める（Issue #3051: 静的部分は EXPLAIN と共有）。
    let k_eff = static_fetch_k(is_precision, plan.scalar_prefilter, bound.fetch_count())
        .unwrap_or_else(|| arena.dense_len().clamp(2, core::MAX_SEARCH_K));

    // Issue #2143・ADR D4: MMR の計算量予算（`W × min(k_eff, W)`）は取得の前に設定値と `k_eff`
    // だけで静的に判定する（表の内容に依存しない）。超過は縮退（`mmr_budget`）で、窓を広げず
    // リランクも走らせないため結果は off と同一になる（`off_prefix`・再検索は不要）。
    let mut rerank_budget_degraded = false;
    let rerank_active: Option<crate::sql::rerank_stage::RerankAccess<'_>> =
        match rerank_shape_active {
            Some(r) if crate::sql::rerank_stage::mmr_over_budget(r.settings, k_eff) => {
                r.counters
                    .record_degraded(crate::rerank::RerankDegradeReason::MmrBudget);
                crate::sql::rerank_stage::log_degraded(
                    crate::rerank::RerankDegradeReason::MmrBudget,
                    r.settings.method().kind_name(),
                );
                rerank_budget_degraded = true;
                None
            }
            other => other,
        };
    let rerank_fetch_window: Option<usize> = rerank_active.map(|r| r.settings.window());
    // 密のみの DISTANCE 段の取得幅（Issue #2143・ADR D6）。リランクが有効なときだけ窓まで広げる
    // （上限は `MAX_SEARCH_K`）。縮退時は `k_eff` で DISTANCE 段をやり直す。
    let dense_fetch_target: usize = match (&rerank_active, &bound.ranking) {
        (Some(r), Ranking::Distance { .. }) => k_eff
            .max(r.settings.window())
            .min(core::MAX_SEARCH_K)
            .max(k_eff),
        _ => k_eff,
    };

    // `!plan.scalar_prefilter`（DISTANCE 先行・SCALAR 事後フィルタ）の precision
    // 経路で `arena.ids().len()` が `core::MAX_SEARCH_K` を超える場合、直上の
    // `k_eff` は `MAX_SEARCH_K` へクランプされ、DISTANCE 段は可視集合全体ではなく
    // 先頭 `MAX_SEARCH_K` 件しか取得できない（provider の `k` 契約上限）。この場合
    // `MAX_SEARCH_K` 件目より後ろに WHERE を満たす僅差の Top-2 相当が存在しても
    // 取得できず、SCALAR 事後フィルタ後に「Top-2 を取りこぼしただけ」なのか
    // 「Top-2 が最初から存在しない」のかを再び区別できなくなる（直上のコメントが
    // 解消しようとした fail-open の再発。codex-review 指摘・PRRT_kwDOUAKASM6cPLHE）。
    // 「WHERE を満たす候補の完全な順位列を取得できる」という本経路の前提が崩れる
    // 以上、DISTANCE 検索自体を実行せず空集合へ倒す（`crate::precision` モジュール
    // ドキュメントが定める「確信度が判定できない＝空集合の通常応答」という既存の
    // fail-closed パターンに合わせる。完全性を保証できないこと自体は仕様上の
    // fail-closed 応答であり `SqlSurfaceError` への昇格対象ではない）。
    let completeness_unbounded =
        precision_completeness_unbounded(is_precision, plan.scalar_prefilter, arena.dense_len());

    // DISTANCE 段。カーネル・HNSW・hybrid の内部には確認点を置けない（`KernelError`／`SearchProvider` の
    // 公開 API 変更と `search_or_fallback` の縮退吸収の整理が要るため。Issue #1953 の対象外）。代わりに
    // 呼び出しの直前と直後で文の期限を即時に確認する（中断遅れの上限は探索 1 回分。
    // `docs/design/statement-interrupt.md`）。無効なら時計を読まない。
    // SCALAR 事後フィルタの本体（DISTANCE 先行時のみ。TASK-76・SQL-7）。反復スキャン
    // （SQL-73・Issue #2033）が DISTANCE 段の回ごとに呼べるよう、クロージャとして切り出している。
    // 通過した hit だけを順序を保って返す。評価エラーはクエリ全体の失敗として伝播する。
    let apply_postfilter = |hits: Vec<(u64, f64)>| -> Result<Vec<(u64, f64)>, SqlSurfaceError> {
        // TASK-79（SQL-9）: `WHERE` の式述語も既存のメタデータフィルタ（TASK-147・
        // EXT-3）と同じ SCALAR 事後フィルタの一部として扱う（DISTANCE 先行時。
        // §モジュールドキュメント参照）。評価に使う embedding は候補選択と同一
        // スナップショットの `arena` から（投影段と同じ経路。再取得なし）。
        // 評価エラーはこの場で fail-closed にクエリ全体の失敗として伝播する
        // （当該行だけを黙ってスキップしない。`on_visible_row` の事前フィルタ経路と
        // 同じ方針）。
        let mut filtered = Vec::with_capacity(hits.len());
        // Issue #353: DISTANCE 段の後で事後適用する `expr_filter_programs` の
        // 明示スタック（`on_visible_row` とは別ループのため個別に確保。行数分
        // 使い回す）。
        let mut expr_scratch: Vec<crate::sql::expr_program::StackValue> = Vec::new();
        // TASK-208・Issue #912/#913（codex-review 指摘対応）: `or_filters_have_expr`
        // の場合に `BoundOrGroup::matches` が使うスクラッチ（`on_visible_row`
        // の `or_scratch` と同じ理由で個別に確保。行数分使い回す）。
        let mut or_scratch: Vec<crate::sql::expr_program::StackValue> = Vec::new();
        for (slot_id, score) in hits {
            // `slot_id` はアリーナのスロット番号（上記参照）。範囲外はデータ不整合
            // として fail-closed に除去する。
            let Some(slot) = usize::try_from(slot_id).ok() else {
                continue;
            };
            // 索引信頼マスク経路（`mask_trusted_defer`）等、`on_visible_row` が
            // 呼ばれずスロットに判定結果が記録されていない場合は fail-closed に
            // 除去する（`candidate_columns` も同様に空のままであり従来から
            // 同じ挙動）。
            let Some(&matched) = postfilter_verdicts.get(slot) else {
                continue;
            };
            if !matched {
                continue;
            }
            // `bound.or_filters` に式述語が無い場合、その宣言的判定は `matched`
            // （`postfilter_verdicts`。上記）に既に含まれる——`on_visible_row` が
            // OR 群参照列を保持済みの生 `scanned` に対して判定済みのため、ここでは
            // `expr_filter_programs`（embedding・行 `id` を要する式述語）のみを
            // 事後適用すればよい。式述語を含む OR 群（`or_filters_have_expr`）は
            // 式述語自体の評価をここで初めて行う（codex-review 指摘対応: Top-k
            // として選ばれた行だけに限定することで、選ばれない行のゼロ除算等の
            // エラーがクエリ全体を失敗させないようにする）。
            if !bound.expr_filter_programs.is_empty() || or_filters_have_expr {
                // Issue #919・SQL-26、TASK-208・Issue #912/#913（codex-review
                // 指摘対応）: `needed_column_indices`（本関数入口）が
                // `expr_filters`／OR 群の参照列を候補構築時に含め済みのため、
                // `candidate_columns[slot]`（`Value`）から `scan_scalar_columns`
                // 相当（`row_codec::ScalarRef`）を安全に再構成できる
                // （`candidate_value_to_scalar_ref` のドキュメント参照。
                // `Value::Integer`／`BigInt` を実値のまま復元するため、単純な
                // `Value → ScalarRef` 変換にありがちな `IS NULL` fail-open は
                // 生じない）。行ごとの判定結果を保持する第 2 のデータ構造
                // （スロット数 × OR 群の分岐数分のメモリを無制限に消費する
                // `Vec<OrGroupMetadataVerdict>` 等）を作らず、既存の
                // `BoundOrGroup::matches`（`on_visible_row` の非 `or_filters_have_expr`
                // 経路と同じ評価器。第 2 の評価器を作らない）をそのまま再利用する。
                let Some(columns) = candidate_columns.get(slot) else {
                    continue;
                };
                let array_scratch = array_payload_scratch(columns)?;
                let scanned_view: Vec<Option<ScalarRef<'_>>> =
                    candidate_scalar_view(columns, &array_scratch);
                let Some(embedding) = arena.vector_or_null(slot) else {
                    continue;
                };
                let Some(row_id) = arena.row_id(slot).map(hit_id_for_response) else {
                    continue;
                };
                let mut expr_ok = true;
                for program in &bound.expr_filter_programs {
                    match program.eval(row_id, embedding, &scanned_view, &mut expr_scratch)? {
                        udf_call::ExprValue::Bool(true) => {}
                        // NULL（UNKNOWN）は非該当として扱う（Issue #919・SQL-26
                        // （AC2）と Issue #921・SQL-26 の共有契約）。
                        udf_call::ExprValue::Bool(false) | udf_call::ExprValue::Null => {
                            expr_ok = false;
                            break;
                        }
                        // 束縛段が型を `Bool` に限定済みのため到達しない。
                        _ => {
                            return Err(SqlSurfaceError::Internal {
                                detail: "WHERE expression did not evaluate to a boolean"
                                    .to_string(),
                            })
                        }
                    }
                }
                if expr_ok && or_filters_have_expr {
                    for group in &bound.or_filters {
                        if !group.matches(
                            &scanned_view,
                            row_id,
                            embedding,
                            embedding.len(),
                            &mut or_scratch,
                        )? {
                            expr_ok = false;
                            break;
                        }
                    }
                }
                if !expr_ok {
                    continue;
                }
            }
            filtered.push((slot_id, score));
        }
        Ok(filtered)
    };

    // SEARCH-17・Issue #2137: 投影に `hybrid_dense_rank()` 等があるときだけ、融合段の系統別順位を
    // slot 番号で引ける対応表へ退避する（`project_rows` が引く）。呼び出しごとに上書きする。
    // ハイブリッドで `compute_hits` を複数回呼ぶ反復スキャン経路は無い（反復スキャンは
    // `Ranking::Distance` 専用）ため、表は最後の 1 回分で常に完結している。
    let wants_hybrid_detail = bound
        .projection
        .iter()
        .any(|c| matches!(c, ProjectedColumn::HybridDetail { .. }));
    let hybrid_ranks: std::cell::RefCell<Option<HybridRankMap>> = std::cell::RefCell::new(None);

    let compute_hits = |k_eff: usize| -> Result<Vec<(u64, f64)>, SqlSurfaceError> {
        Ok(if completeness_unbounded {
            Vec::new()
        } else {
            match &bound.ranking {
                // Issue #2009・SQL-33 (2): 距離順 `DESC`（遠い順）。ANN も provider も通さず、昇順経路と
                // 同じ候補（`slot_ids`）・同じスコア関数で可視行を全走査して返す。precision との併用は
                // 束縛が `0A000` で拒否済みのため `completeness_unbounded` は到達しない。
                //
                // Issue #2242・SQL-34: `LIMIT` 省略（`result_cap`）も同じ厳密全走査で返す（方向は
                // `distance_descending` に従う）。取得件数 `k_eff` は `OFFSET + cap + 1`。
                Ranking::Distance { query }
                    if bound.distance_descending || bound.result_cap.is_some() =>
                {
                    let exact_slots: Vec<u64> = match dense_slots.as_ref() {
                        Some(d) => d.iter().map(|&s| u64::from(s)).collect(),
                        None => Vec::new(),
                    };
                    let raw = exact_full_scan(
                        arena,
                        if dense_slots.is_some() {
                            &exact_slots
                        } else {
                            &slot_ids
                        },
                        query,
                        k_eff,
                        bound.distance_descending,
                        bound.distance_kind,
                    )?;
                    if raw.len() > k_eff || raw.iter().any(|h| !dense_id_counts.contains(h.0)) {
                        return Err(SqlSurfaceError::Internal {
                            detail: "exact scan returned a result violating its contract"
                                .to_string(),
                        });
                    }
                    raw
                }
                // Issue #1991・SQL-33 (1)(3): `<=>` の昇順は本物のコサイン距離（`1 - cos`）で返す。HNSW を
                // 使わない経路（索引なし・opt-in なし・opclass 不一致の全走査・カスタム provider）は
                // `SearchProvider::search_cosine`（候補マスクがあれば `search_cosine_subset`）を通し、
                // 契約検証（`distance_result_is_valid`）で provider を untrusted として扱う。
                // HNSW を使う経路は次の汎用アームで内積の候補を取り、厳密なコサイン距離で再採点する。
                Ranking::Distance { query }
                    if bound.distance_kind == crate::sql::lexer::DistanceKind::Cosine
                        && !hnsw_full_visible_eligible
                        && !hnsw_subset_eligible =>
                {
                    let raw = if let Some(kept) = dense_slots.as_ref().or(mask_kept_slots.as_ref())
                    {
                        // スロット番号を位置ベースの `CosineSearchInput` へ渡さない（Issue #654 の
                        // 注意と同じ。行番号は明示的な候補マスクとして渡す）。
                        provider
                            .search_cosine_subset(crate::kernel::SubsetSearchInput {
                                slots: kept,
                                vectors: arena.vectors(),
                                dim: arena.dim(),
                                query,
                                k: k_eff,
                            })
                            .map_err(map_kernel_error)?
                    } else {
                        provider
                            .search_cosine(crate::kernel::CosineSearchInput {
                                ids: &slot_ids,
                                vectors: arena.vectors(),
                                row_norms_sq: snapshot_norms_for_full_scan(
                                    cache_hit_snapshot.as_ref(),
                                    arena,
                                    mask_kept_slots.as_ref(),
                                    slot_ids.len(),
                                ),
                                dim: arena.dim(),
                                query,
                                k: k_eff,
                            })
                            .map_err(map_kernel_error)?
                    };
                    if !core::distance_result_is_valid_with(&raw, k_eff, &dense_id_counts) {
                        return Err(SqlSurfaceError::Internal {
                            detail:
                                "search provider returned a result violating the top-k contract"
                                    .to_string(),
                        });
                    }
                    raw.into_iter().map(|h| (h.id, h.distance)).collect()
                }
                Ranking::Distance { query } => {
                    // Issue #408・#409: `hnsw_cache`（`None` の場合は `execute_statement`
                    // 経由。従来どおり全件 brute-force のみ）が `Some` の場合、適用条件
                    // （`hnsw_full_visible_eligible`／`hnsw_subset_eligible` 参照）に応じて
                    // `FullVisible`（索引済みノード＋未索引分 brute-force の併用。#408）
                    // または `Subset`（per-query 写像・キャッシュ非登録。#409）の経路を
                    // 試みる。
                    let raw = if hnsw_full_visible_eligible {
                        match hnsw_cache.as_ref() {
                            Some(access) => crate::sql::hnsw_cache::search_or_fallback(
                                access,
                                crate::storage::read_source::require_snapshot(read_txn)?,
                                &bound.table,
                                ctx,
                                arena,
                                &slot_ids,
                                provider,
                                query,
                                k_eff,
                            )
                            .map_err(map_kernel_error)?,
                            None => {
                                let input = SearchInput {
                                    ids: &slot_ids,
                                    vectors: arena.vectors(),
                                    dim: arena.dim(),
                                    query,
                                    k: k_eff,
                                };
                                provider.search(input).map_err(map_kernel_error)?
                            }
                        }
                    } else if hnsw_subset_eligible {
                        // Issue #676: SCALAR 段の候補削減（Issue #654）が `VectorArena`
                        // を複製せず借用したまま候補スロットだけを絞り込めていた場合
                        // （`mask_kept_slots`／`cache_hit_snapshot` が揃っている場合）、
                        // まず `sql::hnsw_cache::prepare_subset_from_slots` で
                        // 複製する**前**に plain scan／ANN を判定する。plain scan なら
                        // 複製せず候補 id マスク経路（`search_subset`）へ委譲し、ANN へ
                        // 進む場合のみこの時点で初めて `build_from_cached_rls_rows_subset`
                        // を呼んで複製する（従来どおりの経路）。索引が候補削減を発火
                        // できなかった場合（`mask_kept_slots` が `None`）は、従来どおり
                        // `search_subset_or_fallback`（`arena` は行フィルタ済みの複製
                        // アリーナ）を使う。
                        match (
                            hnsw_cache.as_ref(),
                            mask_kept_slots.as_ref(),
                            cache_hit_snapshot.as_ref(),
                        ) {
                            (Some(access), Some(kept), Some(snapshot)) => {
                                match crate::sql::hnsw_cache::prepare_subset_from_slots(
                                    access,
                                    crate::storage::read_source::require_snapshot(read_txn)?,
                                    &bound.table,
                                    ctx,
                                    snapshot.arena(),
                                    kept,
                                    k_eff,
                                ) {
                                    crate::sql::hnsw_cache::SubsetSlotPlan::MaskScan => provider
                                        .search_subset(crate::kernel::SubsetSearchInput {
                                            slots: kept,
                                            vectors: snapshot.arena().vectors(),
                                            dim: snapshot.arena().dim(),
                                            query,
                                            k: k_eff,
                                        })
                                        .map_err(map_kernel_error)?,
                                    crate::sql::hnsw_cache::SubsetSlotPlan::Ann(prepared) => {
                                        // ANN 探索へ進む場合のみ、ここで初めて `kept` から
                                        // subset アリーナを複製する（従来の HNSW `Subset`
                                        // 経路と同じ複製。`sql/exec.rs` モジュールドキュメント
                                        // 「Issue #654」節・`docs/design/
                                        // scalar-index-mask-search.md`「Issue #676」節参照）。
                                        let built = VectorArena::build_from_cached_rls_rows_subset(
                                            &bound.table,
                                            snapshot.arena().dim(),
                                            snapshot.arena(),
                                            snapshot.metadata(),
                                            kept,
                                            |_, _, _, _| Ok(true),
                                            crate::arena::MAX_ARENA_ROWS,
                                            crate::arena::MAX_ARENA_TOTAL_BYTES,
                                        )
                                        .map_err(|e| map_arena_error(&bound.table, e))?;
                                        access.cache.record_subset_arena_copy();
                                        let subset_slot_ids: Vec<u64> =
                                            (0..built.ids().len() as u64).collect();
                                        let raw_ann = crate::sql::hnsw_cache::search_prepared(
                                            access,
                                            &prepared,
                                            provider,
                                            &built,
                                            &subset_slot_ids,
                                            query,
                                            k_eff,
                                        )
                                        .map_err(map_kernel_error)?;
                                        // `search_prepared` が返す `id` は subset アリーナ
                                        // 内の連番（ordinal）——`Overlay::compute_over_slots`
                                        // が `kept` の列挙順で座標系を作った（§`Overlay::
                                        // compute_over_slots` ドキュメンテーションコメント
                                        // 参照）ため、`kept.get(ordinal)` で元スロット番号
                                        // （`snapshot.arena()` に対する添字）へ写像し戻す。
                                        // 範囲外は索引・マージロジックの不整合を意味するため
                                        // 黙って落とさず fail-closed に拒否する。
                                        let mut mapped = Vec::with_capacity(raw_ann.len());
                                        for hit in raw_ann {
                                            let ordinal =
                                                usize::try_from(hit.id).map_err(|_| {
                                                    SqlSurfaceError::Internal {
                                                detail: "hnsw subset ordinal does not fit in usize"
                                                    .to_string(),
                                            }
                                                })?;
                                            let orig_slot = kept.get(ordinal).copied().ok_or(
                                            SqlSurfaceError::Internal {
                                                detail:
                                                    "hnsw subset ordinal out of range of candidate slots"
                                                        .to_string(),
                                            },
                                        )?;
                                            mapped.push(crate::kernel::CandidateHit {
                                                id: orig_slot as u64,
                                                score: hit.score,
                                            });
                                        }
                                        mapped
                                    }
                                }
                            }
                            _ => match hnsw_cache.as_ref() {
                                Some(access) => crate::sql::hnsw_cache::search_subset_or_fallback(
                                    access,
                                    crate::storage::read_source::require_snapshot(read_txn)?,
                                    &bound.table,
                                    ctx,
                                    arena,
                                    &slot_ids,
                                    provider,
                                    query,
                                    k_eff,
                                )
                                .map_err(map_kernel_error)?,
                                None => {
                                    let input = SearchInput {
                                        ids: &slot_ids,
                                        vectors: arena.vectors(),
                                        dim: arena.dim(),
                                        query,
                                        k: k_eff,
                                    };
                                    provider.search(input).map_err(map_kernel_error)?
                                }
                            },
                        }
                    } else if let Some(kept) = dense_slots.as_ref().or(mask_kept_slots.as_ref()) {
                        // Issue #2043: NULL 行を含む arena では `dense_slots`（NULL 行を除いた候補）を
                        // 優先する。`mask_kept_slots` のみのときは従来どおり。
                        // Issue #654: `arena` はキャッシュ済みスナップショットの
                        // `VectorArena` を丸ごと借用したまま（複製していない）。`slot_ids`
                        // （＝`kept`）は `arena.vectors()` に対する行番号そのものであり、
                        // 位置ベースの `SearchInput`（`ids[idx]` ではなく配列中の位置
                        // `idx` で `vectors` の行を決める契約。`kernel.rs::CpuScalarProvider`
                        // 参照）へそのまま渡すと誤った行を候補にしてしまう。行番号を
                        // 明示的な候補マスクとして扱う `search_subset` を使う。
                        provider
                            .search_subset(crate::kernel::SubsetSearchInput {
                                slots: kept,
                                vectors: arena.vectors(),
                                dim: arena.dim(),
                                query,
                                k: k_eff,
                            })
                            .map_err(map_kernel_error)?
                    } else {
                        let input = SearchInput {
                            ids: &slot_ids,
                            vectors: arena.vectors(),
                            dim: arena.dim(),
                            query,
                            k: k_eff,
                        };
                        provider.search(input).map_err(map_kernel_error)?
                    };
                    if !core::provider_result_is_valid_with(&raw, k_eff, &dense_id_counts) {
                        return Err(SqlSurfaceError::Internal {
                            detail:
                                "search provider returned a result violating the top-k contract"
                                    .to_string(),
                        });
                    }
                    match bound.distance_kind {
                        // HNSW（内積グラフ）の候補を厳密なコサイン距離で再採点・再整列する
                        // （`rescore_cosine` 参照）。
                        crate::sql::lexer::DistanceKind::Cosine => {
                            rescore_cosine(arena, &raw, query)?
                        }
                        // `<#>`: 内積スコアの符号を反転した距離値（昇順）。順位は内積降順のまま。
                        _ => raw
                            .into_iter()
                            .map(|h| (h.id, -(f64::from(h.score))))
                            .collect(),
                    }
                }
                Ranking::Hybrid {
                    query,
                    query_text,
                    text_column_index: hybrid_text_column_index,
                    tuning,
                } => {
                    let cfg = crate::sql::hybrid_tuning::hybrid_rrf_config(tuning, k_eff)?;
                    // Issue #2142・D4: リランク窓のため融合済みリストの先頭 `max(k_eff, W)` 件を
                    // 取る。RRF 設定（`pool_depth` 等）は常に外側の `k_eff` から作り、候補生成は
                    // off と同一のまま取得件数だけを広げる（`hybrid_search_inner` は `k` を
                    // `InvalidK` 判定と最後の `truncate` にしか使わないため、先頭 `k_eff` 件は
                    // off と一致する）。上限は融合リスト長に当たる `pool_depth`。
                    let k_fetch = match rerank_fetch_window {
                        Some(w) => k_eff.max(w).min(cfg.pool_depth()).max(k_eff),
                        None => k_eff,
                    };
                    let input = SearchInput {
                        ids: &slot_ids,
                        vectors: arena.vectors(),
                        dim: arena.dim(),
                        query,
                        k: k_fetch,
                    };
                    // Issue #410: hybrid 密側の再取得ループ（下記の密のみ縮退経路・
                    // `hybrid::hybrid_search` の両方）へ HNSW を結線するアダプタ。
                    // `hnsw_hybrid_full_visible_eligible`／`hnsw_hybrid_subset_eligible`
                    // のいずれかが真かつ `hnsw_cache` が `Some` の場合のみ構築する。
                    // `prepare_full_visible`／`prepare_subset`（`Overlay::compute`／
                    // `IndexedBase::build` を伴う重い解決）はここで 1 回だけ呼び、
                    // 複数ラウンドにわたる `k` 依存の探索は `HnswDenseProvider::search`
                    // が都度 `search_prepared` で担う（`sql::hnsw_hybrid` モジュール
                    // ドキュメント参照）。`hybrid.rs`・`SearchProvider` trait は無変更。
                    let hnsw_dense_provider: Option<
                        crate::sql::hnsw_hybrid::HnswDenseProvider<'_>,
                    > = if hnsw_hybrid_full_visible_eligible {
                        match hnsw_cache.as_ref() {
                            Some(access) => {
                                let prepared = crate::sql::hnsw_cache::prepare_full_visible(
                                    access,
                                    crate::storage::read_source::require_snapshot(read_txn)?,
                                    &bound.table,
                                    ctx,
                                    arena,
                                );
                                Some(crate::sql::hnsw_hybrid::HnswDenseProvider::new(
                                    access, arena, &slot_ids, provider, prepared,
                                ))
                            }
                            None => None,
                        }
                    } else if hnsw_hybrid_subset_eligible {
                        match hnsw_cache.as_ref() {
                            Some(access) => {
                                let prepared = crate::sql::hnsw_cache::prepare_subset(
                                    access,
                                    crate::storage::read_source::require_snapshot(read_txn)?,
                                    &bound.table,
                                    ctx,
                                    arena,
                                );
                                Some(crate::sql::hnsw_hybrid::HnswDenseProvider::new(
                                    access, arena, &slot_ids, provider, prepared,
                                ))
                            }
                            None => None,
                        }
                    } else {
                        None
                    };
                    // 索引経路が適用条件を満たさない・`hnsw_cache` が `None`（
                    // `SearchEngineKind::Hnsw` opt-in 構築時以外）のいずれの場合も
                    // `provider`（従来どおり全件 brute-force）へフォールバックする。
                    // Issue #1991: HNSW を使わない密側は `<=>` の意味（コサイン）で順位付けする。
                    // `HnswDenseProvider`（内積グラフ）は従来の内積順のまま残る（HNSW のコサイン正確化は
                    // #1998。非対称は `docs/design/cosine-operator-migration.md` に記録）。
                    let cosine_dense = CosineDenseAdapter {
                        inner: provider,
                        dense_slots: dense_slots.as_deref(),
                        norms: Some(FullScanNormsSource {
                            snapshot: cache_hit_snapshot.as_ref(),
                            arena,
                            mask_kept_slots: mask_kept_slots.as_ref(),
                            slot_count: slot_ids.len(),
                        }),
                    };
                    let dense_provider: &dyn SearchProvider = match &hnsw_dense_provider {
                        Some(adapter) => adapter,
                        None => &cosine_dense,
                    };
                    // Issue #357: キャッシュヒット済みの索引があればそれをそのまま使う。
                    // ミスの場合のみ `sparse_docs`（このクエリのスナップショットから
                    // 蓄積した本文）から新規構築し、`sparse_cache_eligible` なら
                    // キャッシュへの挿入を試みる（`SparseIndexCache::insert` は挿入の
                    // 成否に関わらず構築済みの索引そのものを返す契約。
                    // `sql/sparse_cache.rs` モジュールドキュメント参照）。
                    let sparse_index_for_fusion: Option<Arc<SparseIndex>> = if let Some(idx) =
                        &cached_sparse_index
                    {
                        Some(Arc::clone(idx))
                    } else if sparse_docs.is_empty() {
                        // 疎文書が 0 件（可視行に本文を持つ行が 1 件もない）の場合は
                        // `SparseIndex::build` が空コーパスを拒否する
                        // （`SparseError::EmptyCorpus`）ため、密のみへ縮退させる
                        // （下の `None` 分岐）。空コーパスはキャッシュへも積まない
                        // （`SparseIndex::build` 自体が拒否するため構築できない）。
                        None
                    } else {
                        let doc_refs: Vec<(DocId, &str)> = sparse_docs
                            .iter()
                            .map(|(id, text)| (*id, text.as_str()))
                            .collect();
                        let built =
                            SparseIndex::build_with_analysis(&doc_refs, Arc::clone(text_analysis))
                                .map_err(HybridError::Sparse)
                                .map_err(|e| map_hybrid_error(e, &cfg))?;
                        match (sparse_cache_eligible, sparse_cache.as_ref()) {
                            (true, Some(access)) => {
                                // `built_generation` はこのクエリの `read_txn`
                                // スナップショットにおけるテーブル世代
                                // （`SparseIndexCache::insert` の契約。読み取れない
                                // 場合はキャッシュへ積まず、この場で構築した索引を
                                // そのまま使う）。
                                match crate::catalog::table_generation_in_txn(
                                    read_txn,
                                    &bound.table,
                                ) {
                                    Ok(built_generation) => Some(access.cache.insert(
                                        access.storage,
                                        &bound.table,
                                        ctx,
                                        *hybrid_text_column_index,
                                        built,
                                        built_generation,
                                    )),
                                    Err(_) => Some(Arc::new(built)),
                                }
                            }
                            _ => Some(Arc::new(built)),
                        }
                    };
                    // 疎索引が無く密のみへ縮退する文でも `k1`／`b` を検証する（データ依存で
                    // 不正な引数が受理されないようにする。Issue #2121）。
                    let bm25_default = crate::sparse::Bm25Params::default();
                    crate::sql::hybrid_tuning::hybrid_bm25_params(tuning, bm25_default)?;
                    // 検索語の構文解析は文 1 回につき 1 回だけ行う（Issue #2116・SEARCH-12 のポインタ）。
                    // `Literal`（`USING PLAN` の `search_terms`）は解析せず従来の語列経路に残す（D9）。
                    let parsed_text_query: Option<crate::sparse::text_query::TextQuery> =
                        match bound.hybrid_text_syntax {
                            crate::sql::hybrid_tuning::HybridTextSyntax::WebSearch => Some(
                                crate::sparse::text_query::parse_text_query(query_text).map_err(
                                    |e| {
                                        map_text_search_error(
                                            &crate::sparse::text_eval::TextSearchError::from(e),
                                        )
                                    },
                                )?,
                            ),
                            crate::sql::hybrid_tuning::HybridTextSyntax::Literal => None,
                        };
                    let fused: Vec<HybridHit> = match &sparse_index_for_fusion {
                        None => {
                            // 疎索引が無くても、データに依存しない検索語の検査（項数・フレーズ長）は
                            // 行う。結果が表の内容（本文の有無）次第で受理／拒否に変わらないようにする
                            // 直前の `k1`／`b` 検証と同じ fail-closed の方針。
                            if let Some(q) = &parsed_text_query {
                                crate::sparse::text_eval::validate_text_query_static(
                                    q,
                                    text_analysis,
                                    text_query_limits,
                                )
                                .map_err(|e| map_text_search_error(&e))?;
                            }
                            // 疎側の寄与を 0 件として扱い、密側のみを `rrf_fuse` に通して
                            // 密のみの順序契約へ縮退させる（密側の可視性検証は
                            // `hybrid::hybrid_search` と同じ理由でここでも行う）。
                            let dense_input = SearchInput {
                                ids: &slot_ids,
                                vectors: arena.vectors(),
                                dim: arena.dim(),
                                query,
                                k: cfg.pool_depth(),
                            };
                            let dense_hits = dense_provider
                                .search(dense_input)
                                .map_err(map_kernel_error)?;
                            // 可視集合への包含判定（件数ではなく所属のみを見るため多重集合の
                            // キー存在で判定する。TABLE-12 の重複 id については
                            // `core::provider_result_is_valid` のドキュメント参照）。
                            if dense_hits.iter().any(|h| !dense_id_counts.contains(h.id)) {
                                return Err(SqlSurfaceError::Internal {
                                    detail:
                                        "search provider returned a hit outside the visible id set"
                                            .to_string(),
                                });
                            }
                            let mut fused = hybrid::rrf_fuse(&dense_hits, &[], &cfg)
                                .map_err(|e| map_hybrid_error(e, &cfg))?;
                            fused.truncate(k_fetch);
                            fused
                        }
                        Some(idx) => {
                            // `k1`／`b` はクエリ時の計算だけに渡す（SEARCH-13・Issue #2121）。
                            // 索引は上で常に既定値（`SparseIndex::build`）で構築・キャッシュ
                            // しており、文ごとの値をここで `with_params` へ焼き込んではならない
                            // （キャッシュ索引へ文ごとの値が混入し、他のクエリへ影響するため）。
                            let bm25 = crate::sql::hybrid_tuning::hybrid_bm25_params(
                                tuning,
                                idx.params(),
                            )?;
                            match &parsed_text_query {
                                Some(q) => hybrid::hybrid_search_with_text_query(
                                    dense_provider,
                                    input,
                                    idx,
                                    q,
                                    k_fetch,
                                    &cfg,
                                    bm25,
                                    text_query_limits,
                                )
                                .map_err(|e| map_hybrid_text_error(e, &cfg))?,
                                None => hybrid::hybrid_search_with_bm25(
                                    dense_provider,
                                    input,
                                    idx,
                                    query_text,
                                    k_fetch,
                                    &cfg,
                                    bm25,
                                )
                                .map_err(|e| map_hybrid_error(e, &cfg))?,
                            }
                        }
                    };
                    // このクエリで観測された密側再取得ラウンド数を `HnswIndexCache` の
                    // 統計へ反映する（索引経路が一度も使われなかった場合は no-op。
                    // §`HnswDenseProvider::finish` ドキュメンテーションコメント参照）。
                    if let Some(adapter) = &hnsw_dense_provider {
                        adapter.finish();
                    }
                    if wants_hybrid_detail {
                        // 件数は `fused.len() <= k_eff`（検証済みの LIMIT + OFFSET で上限あり）。
                        // スコアは融合結果の値そのまま（SQL 経路はソフトブーストを使わない。
                        // 結線する場合は SEARCH-17 (1) のスコア一致が崩れるため再検討が要る）。
                        let map: HybridRankMap = fused
                            .iter()
                            .map(|h| (h.id, (h.dense_rank, h.sparse_rank)))
                            .collect();
                        *hybrid_ranks.borrow_mut() = Some(map);
                    }
                    fused.into_iter().map(|h| (h.id, h.score)).collect()
                }
            }
        })
    };

    // 反復スキャン・`off` 打ち切りの対象は、HNSW を使える `Ranking::Distance` の経路
    // （`hnsw_full_visible_eligible`／`hnsw_subset_eligible`。DESC・LIMIT 省略・precision・hybrid・
    // opclass 不一致・opt-in なしは構造的に偽）に限る。厳密走査とハイブリッドの結果は変えない
    // （SQL-73 (4)）。
    let hnsw_knn_path =
        (hnsw_full_visible_eligible || hnsw_subset_eligible) && !completeness_unbounded;
    let iter_cfg = match (&hnsw_cache, hnsw_knn_path) {
        (Some(access), true) => Some((
            access.provider.iterative_scan(),
            access.provider.max_scan_tuples(),
            access.provider.effective_ef_search(),
        )),
        _ => None,
    };
    // Issue #2143・ADR D6: 密のみ＋MMR の縮退では off と同一の結果へ戻すため、`k_eff` で
    // DISTANCE 段（事後 SCALAR フィルタを含む）をやり直す。それ以外の文は 1 周で抜ける。
    let mut k_target = dense_fetch_target;
    let mut refetched = false;
    let hits: Vec<(u64, f64)> = loop {
        // 再検索（2 周目）は同じ検索の再実行なので、キャッシュ状態を重ねて数えない。
        let _suppress_refetch = refetched.then(crate::sql::hnsw_observe::suppress_cache_notes);
        let mut postfilter_done = false;
        crate::interrupt::current_deadline().check()?;
        let distance_started = stage_start(&stats);
        let hits: Vec<(u64, f64)> = match iter_cfg {
            // DISTANCE 先行（SCALAR 事後フィルタ）で WHERE があるときだけ、事後フィルタ後の件数が
            // 目標（`OFFSET + LIMIT`）に届くまで取得件数を倍々に増やして再探索する。上限は
            // `max_scan_tuples`（core.rs が SQL-46 の走査行数上限との min 済み）・`MAX_SEARCH_K`・
            // 可視行数。上限到達はエラーにせずそれまでの結果を返す。
            Some((mode, max_scan, _))
                if mode != crate::hnsw::HnswIterativeScan::Off
                    && !plan.scalar_prefilter
                    && bound.has_where_filters() =>
            {
                let visible = slot_ids.len();
                let cap = max_scan.min(core::MAX_SEARCH_K).min(visible).max(1);
                let mut k_round = k_target.min(cap).max(1);
                let mut rounds: u64 = 0;
                let mut rows_examined: u64 = 0;
                let (filtered, cap_hit) = loop {
                    crate::interrupt::current_deadline().check()?;
                    // 2 ラウンド目以降は同じ検索の再実行なので、キャッシュ状態を重ねて数えない。
                    let _suppress =
                        (rounds > 0).then(crate::sql::hnsw_observe::suppress_cache_notes);
                    // Distance 段は反復スキャンではラウンドごとに記録する（loops＝ラウンド数、
                    // rows_out＝事後フィルタ前の候補件数の合計、時間は compute_hits のみ。Issue #2053）。
                    let round_started = stage_start(&stats);
                    let raw = compute_hits(k_round)?;
                    drop(_suppress);
                    rounds += 1;
                    let raw_len = raw.len();
                    rows_examined = rows_examined.saturating_add(raw_len as u64);
                    stage_end(
                        &mut stats,
                        ExecStage::Distance,
                        round_started,
                        raw_len,
                        None,
                    );
                    // 反復中の事後フィルタも PostFilter 段として記録する（ラウンドごとに loops を積む）。
                    let postfilter_started = stage_start(&stats);
                    let mut kept = apply_postfilter(raw)?;
                    stage_end(
                        &mut stats,
                        ExecStage::PostFilter,
                        postfilter_started,
                        kept.len(),
                        Some(raw_len.saturating_sub(kept.len())),
                    );
                    if kept.len() >= k_target {
                        kept.truncate(k_target);
                        break (kept, false);
                    }
                    // 可視集合を使い切った（取得件数が要求に満たない、または全行を要求済み）。
                    if raw_len < k_round || k_round >= visible {
                        break (kept, false);
                    }
                    if k_round >= cap {
                        break (kept, true);
                    }
                    k_round = k_round.saturating_mul(2).min(cap);
                };
                if let Some(access) = hnsw_cache.as_ref() {
                    access
                        .cache
                        .record_iterative_scan(rounds, cap_hit, rows_examined);
                }
                postfilter_done = true;
                filtered
            }
            // `off`: 反復せず、取得件数を実効 `ef_search` で打ち切る（pgvector の `off` 相当。
            // 経路内部で索引探索か厳密走査へ縮退したかによらず件数を揃える）。
            Some((crate::hnsw::HnswIterativeScan::Off, _, ef)) => {
                let mut h = compute_hits(k_target.min(ef).max(1))?;
                h.truncate(ef);
                h
            }
            _ => compute_hits(k_target)?,
        };

        // 反復スキャン経路は各ラウンドで Distance 段を記録済みのため、ここでは非反復経路のみ記録する。
        if !postfilter_done {
            stage_end(
                &mut stats,
                ExecStage::Distance,
                distance_started,
                hits.len(),
                None,
            );
        }
        // DISTANCE 段の直後の確認点（Issue #1953。上の直前確認と対）。
        crate::interrupt::current_deadline().check()?;

        // Issue #2142・D6: 縮退したとき off と同一の列へ戻すため、事後 SCALAR フィルタの**前**に
        // 「off が返したはずの先頭 `k_eff` 件」のスロット集合を控える。事後フィルタは順序を保つ
        // 行単位の判定なので、off の結果は「フィルタ後の列のうち、この集合に属する行」と一致する。
        // リランクが無効（`rerank_active == None`）や密のみの文では何も確保しない。
        let rerank_off_prefix: Option<HashSet<u64>> = rerank_active
            .filter(|_| matches!(bound.ranking, Ranking::Hybrid { .. }))
            .map(|_| {
                hits.iter()
                    .take(k_eff)
                    .map(|h| h.0)
                    .collect::<HashSet<u64>>()
            });

        // SCALAR 事後フィルタ（DISTANCE 先行時のみ。TASK-76・SQL-7）。`on_visible_row` は
        // `plan.scalar_prefilter == false` の間、等価条件を判定せず可視行を通過させて
        // いるため、ここで `postfilter_verdicts`（`on_visible_row` が生の
        // `row_codec::ScalarRef` に対して判定済みの真偽値。宣言箇所のコメント参照）を
        // 引く。値の取得不能（データ不整合。fail-closed）は除去する。返却件数が
        // `limit` 未満になり得る（under-fetch。オーバーサンプルによる救済は行わない）。
        // 反復スキャン（SQL-73・Issue #2033）で事後フィルタを済ませた場合は二重にかけない。
        let hits: Vec<(u64, f64)> = if plan.scalar_prefilter || postfilter_done {
            hits
        } else {
            let postfilter_started = stage_start(&stats);
            let before = hits.len();
            let kept = apply_postfilter(hits)?;
            stage_end(
                &mut stats,
                ExecStage::PostFilter,
                postfilter_started,
                kept.len(),
                Some(before.saturating_sub(kept.len())),
            );
            kept
        };

        // PRECISION ゲート段（TASK-162・SEARCH-9）。SCALAR 事後フィルタの**後**・
        // `RlsSafetyNet::apply` の**前**に置く（`crate::precision` モジュール
        // ドキュメント参照）。`WHERE` を満たす行だけを対象に Top-1／Top-2 の確信度を
        // 見るため SCALAR 段より後、`RlsSafetyNet` は行を「減らす」ことしかしないため
        // ゲート通過後に安全網が行を落としても確信のない行が増える方向にはならず、
        // この位置より前に置く必要がある。候補集合自体は `ImplicitRlsHook` により
        // 事前フィルタ済み（`arena` 構築時）のため、他テナント不可視行が Top-1／Top-2
        // の比較対象に混入することはない。`HINT ORDER` の内容に関係なく無条件に適用
        // する（`is_precision` は `bound.mode` のみに依存し、`plan.scalar_prefilter`
        // の分岐に触れない）。`recall`（既定）はこのブロックを一切通らないため、
        // 挙動は変わらない（SEARCH-1〜8 不変）。
        let precision_started = if is_precision {
            stage_start(&stats)
        } else {
            None
        };
        let hits: Vec<(u64, f64)> = if is_precision {
            // 確信度指標はランキング方式ごとに正規化する（`crate::precision` モジュール
            // ドキュメント参照）: dense はクエリ・候補 embedding の cosine 類似度、
            // hybrid は融合スコアを理論最大値で割った正規化 RRF スコア。確信度は
            // 先頭 `min(limit, max_results) + 1` 件分だけ計算する（有界・小規模。
            // DoS 対策）。
            let thresholds = match &bound.ranking {
                Ranking::Distance { .. } => precision_policy.dense(),
                Ranking::Hybrid { .. } => precision_policy.hybrid(),
            };
            let want = bound
                .fetch_count()
                .min(precision_policy.max_results())
                .saturating_add(1);
            let take_n = want.min(hits.len());
            let mut conf: Vec<f64> = Vec::with_capacity(take_n);
            match &bound.ranking {
                Ranking::Distance { query } => {
                    for (slot_id, _score) in hits.iter().take(take_n) {
                        let slot =
                            usize::try_from(*slot_id).map_err(|_| SqlSurfaceError::Internal {
                                detail: "candidate slot index out of range".to_string(),
                            })?;
                        let embedding = arena.vector_or_null(slot).ok_or_else(|| {
                            SqlSurfaceError::Internal {
                                detail: "candidate arena index out of range".to_string(),
                            }
                        })?;
                        // ノルム 0・次元不一致・非有限値は「確信なし」（`0.0`）として
                        // 扱う。`ConfidenceThresholds::new` が閾値を厳密に正へ限定して
                        // いるため、`0.0` は常に `min_top1` 未満となり空集合へ倒れる
                        // （fail-closed。`crate::precision::cosine_similarity` の
                        // ドキュメント参照）。
                        conf.push(
                            crate::precision::cosine_similarity(query, embedding).unwrap_or(0.0),
                        );
                    }
                }
                Ranking::Hybrid { tuning, .. } => {
                    // 正規化は DISTANCE 段の融合と同じ調整値（`rrf_k`・`weights`）の `RrfConfig` で行う
                    // （理論最大値が重み・定数に依存するため。SEARCH-13・Issue #2120）。`pool_depth` は
                    // 正規化式に現れない。
                    let cfg = crate::sql::hybrid_tuning::hybrid_rrf_config(tuning, k_eff)?;
                    for (_slot_id, score) in hits.iter().take(take_n) {
                        conf.push(crate::precision::rrf_normalized(*score, &cfg).unwrap_or(0.0));
                    }
                }
            }
            let n = crate::precision::apply_gate(
                &conf,
                &thresholds,
                bound.fetch_count(),
                precision_policy.max_results(),
            )
            .map_err(|e| SqlSurfaceError::Internal {
                detail: format!("precision gate contract violation: {e}"),
            })?;
            let mut truncated = hits;
            truncated.truncate(n);
            truncated
        } else {
            hits
        };
        if is_precision {
            stage_end(
                &mut stats,
                ExecStage::PrecisionGate,
                precision_started,
                hits.len(),
                None,
            );
        }

        // リランク段（Issue #2142・SEARCH-15。設計記録 `docs/design/rerank-wiring-policy.md`
        // D3・D4・D6）。事後 SCALAR フィルタと precision ゲート（precision ではリランクしない）の
        // **後**・`RlsSafetyNet::apply` の**前**に置く。候補は `ImplicitRlsHook` で RLS 適用済みの
        // アリーナ由来の可視行だけで、窓内の行テキストはこの場で（キャッシュのヒット・ミスに
        // 関わらず）認可済みの行から都度読む。契約違反・上限超過は縮退（off と同一の列へ戻す）で、
        // 検索全体は拒否しない。`statement_timeout`／キャンセルは 57014 が優先で縮退にしない。
        // 安全網・`OFFSET`・`LIMIT` 省略時の上限判定は従来どおり以降で無条件に適用される。
        let hits: Vec<(u64, f64)> =
            match (rerank_active, &bound.ranking, rerank_off_prefix.as_ref()) {
                (Some(access), ranking, off_prefix) if !refetched => {
                    crate::interrupt::current_deadline().check()?;
                    let snapshot_metadata = if defer_projection || mask_trusted_defer {
                        cache_hit_snapshot.as_ref().map(|s| s.metadata())
                    } else {
                        None
                    };
                    let (query_text, text_column_index, dense) = match ranking {
                        Ranking::Hybrid {
                            query_text,
                            text_column_index,
                            ..
                        } => (query_text.as_str(), *text_column_index, false),
                        Ranking::Distance { .. } => ("", 0, true),
                    };
                    let src = crate::sql::rerank_stage::StageSource {
                        read_txn,
                        schema,
                        table: &bound.table,
                        arena,
                        snapshot_metadata,
                        text_column_index,
                        query_text,
                        dense,
                    };
                    let result =
                        crate::sql::rerank_stage::run_stage(access, &src, hits, k_eff, off_prefix);
                    // 57014（期限・キャンセル）は縮退より優先する（ADR D5）。
                    crate::interrupt::current_deadline().check()?;
                    match result {
                        crate::sql::rerank_stage::StageResult::Rows(rows) => rows,
                        crate::sql::rerank_stage::StageResult::RefetchOff => {
                            k_target = k_eff;
                            refetched = true;
                            // 2 周目のキャッシュ観測は 1 周目と重ねて数えない（ループ先頭の抑止ガード）。
                            continue;
                        }
                    }
                }
                _ => {
                    // 設定は有効だが文の形（密のみで字句一致系・precision）により適用外。素通しして件数だけ
                    // 数える。MMR 予算超過で縮退済みの文と、縮退後の再検索（2 周目）は数えない。
                    if !refetched && !rerank_budget_degraded {
                        if let Some(access) = &rerank {
                            access.counters.record_not_applicable();
                        }
                    }
                    hits
                }
            };
        break hits;
    };

    // RLS 実行時安全網（TASK-136・RLS-5）。`HINT ORDER` の内容に関係なく常に適用する
    // （モジュールドキュメント参照）。`ExecutionPlan` にはこの適用を分岐させる
    // フィールドを持たせておらず（`plan.rs` のドキュメント参照）、呼び出しを
    // 迂回する経路が型として存在しない。`arena` は候補構築と同一スナップショットの
    // テナント・可視性ラベルを保持しているため、`storage` の再取得なしに安全網を
    // 評価できる。現状は事前フィルタと同じ `arena` から再判定するため、この安全網
    // 単体で不可視行を追加で落とすことはない（defense-in-depth。モジュール
    // ドキュメント参照）。戻り値の [`RlsVerifiedHits`]（witness 型）は
    // [`project_rows`] へのみ渡り、安全網を経由しない生の `hits` から投影へ
    // 到達する経路は型として存在しない（`rls.rs` の型ドキュメント参照）。
    // `hits` の第 1 要素はアリーナのスロット番号。範囲外のスロット（provider の契約
    // 違反・データ不整合）は `None` を返し、`RlsSafetyNet::apply` が fail-closed に
    // 除去する（従来の「id が索引に無い」case と同じ扱い）。
    let limit_started = stage_start(&stats);
    let verified: RlsVerifiedHits = RlsSafetyNet::new(ctx).apply(hits, |slot_id| {
        let slot = usize::try_from(slot_id).ok()?;
        let tenant = arena.tenant_id(slot)?;
        let visibility = arena.visibility(slot)?;
        Some((tenant, visibility))
    });
    // Issue #2008・SQL-33 (8): 先頭 `OFFSET` 件の除去は必ず安全網の「後」に行う。安全網より前で
    // 除去すると、後で除去される不可視行まで OFFSET の計数に入り、OFFSET の算術から不可視行の
    // 存在が推測できる経路になる（RLS-7/8。広域取得 OFFSET の「可視行のみ計数」契約と同じ）。
    // `offset == 0` は no-op。precision モードは「`LIMIT + OFFSET` の precision 結果から先頭
    // `OFFSET` 件を除いたもの」と定義する（ゲートが `OFFSET` 件以下に絞れば空集合）。
    let verified = verified.skip_front(bound.offset);
    // Issue #2242・SQL-34: `LIMIT` 省略の距離順は、RLS 安全網と `OFFSET` の後（可視行のみを数えた
    // 件数）が結果行数上限を超えたら、黙って切り詰めず `54000` で文全体を拒否する（行は 1 件も
    // 返さない）。不可視行は計数にも判定の時点にも現れないため、`54000` の有無から他テナントの
    // 行数は推測できない（RLS-7/8/10）。
    if let Some(cap) = bound.result_cap {
        if verified.len() > cap {
            return Err(crate::sql::scan::row_limit_exceeded());
        }
    }
    stage_end(
        &mut stats,
        ExecStage::Limit,
        limit_started,
        verified.len(),
        None,
    );

    // Issue #453: `defer_projection` が真のとき、`candidate_columns` は
    // 全スロットぶん空 `Vec` が積まれているだけ（`on_visible_row` の早期リターン・
    // 高速経路の空 `Vec` 埋めのいずれか）で使えない。投影で参照する列のマスクと、
    // Top-k 行の metadata 取得元（キャッシュヒットなら `SqlArenaSnapshot`、
    // それ以外は候補選択と同一 `read_txn` 上での行テーブル再取得）を
    // `project_rows` へ渡す。
    let deferred_projection_source = defer_projection || mask_trusted_defer;
    let needed_mask: Vec<bool> = if deferred_projection_source {
        let mut mask = vec![false; schema.columns.len()];
        for idx in &needed_column_indices {
            if let Some(slot) = mask.get_mut(*idx) {
                *slot = true;
            }
        }
        mask
    } else {
        Vec::new()
    };
    let scalar_source = if deferred_projection_source {
        match &cache_hit_snapshot {
            Some(snapshot) => {
                ScalarSource::Deferred(DeferredScalars::Snapshot(snapshot.metadata()))
            }
            None => ScalarSource::Deferred(DeferredScalars::Redb {
                read_txn: crate::storage::read_source::require_snapshot(read_txn)?,
                row_table_name: crate::catalog::user_rows_table_name(&bound.table),
            }),
        }
    } else if let Some(kept) = mask_kept_slots.as_ref() {
        // Issue #654: `arena` は複製されていない借用アリーナのため、`hits` の
        // スロット番号（元スロット）と `candidate_columns` の添字（出力側連番）が
        // 一致しない。`project_rows` 側で `kept` を通じて写像する。
        ScalarSource::EagerSubset {
            columns: &candidate_columns,
            kept_slots: kept,
        }
    } else {
        ScalarSource::Eager(&candidate_columns)
    };

    let project_started = stage_start(&stats);
    let rows = project_rows(
        verified,
        &bound.projection,
        schema,
        arena,
        scalar_source,
        &needed_mask,
        hybrid_ranks.borrow().as_ref(),
    )?;
    stage_end(
        &mut stats,
        ExecStage::Project,
        project_started,
        rows.len(),
        None,
    );

    let columns = bound
        .projection
        .iter()
        .map(|col| match col {
            ProjectedColumn::Id => ColumnMeta::Id,
            ProjectedColumn::AliasedId { name } => crate::sql::exec::aliased_id_column_meta(name),
            ProjectedColumn::Column { index, name } => ColumnMeta::Scalar {
                name: name.clone(),
                ty: schema
                    .columns
                    .get(*index)
                    .map(|c| c.ty.clone())
                    .unwrap_or(ColumnType::Text),
            },
            ProjectedColumn::Computed {
                name, result_ty, ..
            } => computed_column_meta(name, result_ty),
            ProjectedColumn::HybridDetail { name, kind } => {
                computed_column_meta(name, &Some(kind.result_type()))
            }
        })
        .collect();

    Ok(QueryResult { columns, rows })
}

/// [`BoundStatement`] を実行する（TASK-75 の公開 API）。従来の 6 引数シグネチャを
/// 維持する薄いラッパー（Issue #357・#363 レビュー指摘対応・AGENTS.md「公開 API・
/// エラー契約の互換性（P1）」: [`execute_statement_with_cache`] へ
/// `SparseCacheAccess`・`ArenaCacheAccess` を追加した際、両型が属する
/// `sql::sparse_cache`／`sql::arena_cache` モジュールがいずれも `pub(crate)` の
/// ため crate 外から構築不能になり、本関数を呼べなくなる破壊的変更を招いていた。
/// 本ラッパーは両方に `None` を渡し、それぞれのキャッシュ最適化を経由しない
/// 従来どおりの新規構築のみの経路として動作する）。crate 内部のキャッシュ経路
/// （`core.rs`）は [`execute_statement_with_cache`] を直接呼ぶ。
pub fn execute_statement(
    read_txn: &impl crate::storage::read_source::ReadSource,
    provider: &dyn SearchProvider,
    ctx: &PolicyContext,
    schema: &TableSchema,
    bound: &BoundStatement,
    precision_policy: &crate::precision::PrecisionPolicy,
) -> Result<QueryResult, SqlSurfaceError> {
    execute_statement_with_cache(
        read_txn,
        provider,
        ctx,
        schema,
        bound,
        precision_policy,
        None,
        None,
        None,
        None,
        // 公開ラッパーは既定のテキスト処理（恒等）。ストップワード・同義語は
        // `EngineCore::with_text_analysis` 経由でのみ有効になる（Issue #2130）。
        &Arc::new(crate::sparse::TextAnalysis::default()),
        // ハード上限＝既定値（公開ラッパーは `EngineCore::with_text_query_limits` を経由しない）。
        &crate::text_query_limits::TextQueryLimits::default(),
        // 公開ラッパーはリランクしない（`EngineCore::with_rerank` 経由でのみ有効。Issue #2142）。
        None,
    )
}

/// 投影段（TASK-136・RLS-5）が参照するスカラー列の取得元（Issue #453・#654）。
///
/// `Eager` は従来どおり `on_visible_row` が全可視行分あらかじめ複製しておいた
/// [`Value`] を参照するだけ（`WHERE`・式述語・hybrid のいずれかが絡むクエリ）。
/// `columns` は「出力側の連番」（`push_visible_row`／`filter_cached_rls_rows_subset`
/// が管理するカウンタ）で添字づけられており、`arena` が候補選択済みの縮約
/// アリーナ（＝スロット番号が出力側連番とそのまま一致する）である場合にのみ、
/// [`project_rows`] の `slot`（`hits` の第 1 要素＝アリーナのスロット番号）を
/// 直接 `columns.get(slot)` の添字として使える。
///
/// `EagerSubset` は Issue #654 のマスク経路専用: `arena` がキャッシュ済み
/// スナップショットの `VectorArena` を複製せず借用したままのため、`slot`
/// （＝スナップショットの元スロット番号）と `columns` の添字（出力側連番）が
/// 一致しない。`kept_slots`（`filter_cached_rls_rows_subset` の戻り値。狭義昇順）
/// に対する `slot` の位置（`binary_search`）を出力側連番として使い、
/// `columns.get(その位置)` を引く。
///
/// `Deferred` は SCALAR 段の走査・複製そのものを省略しており、`project_rows` の
/// 行ループが `RlsSafetyNet::apply` 通過後の Top-k 行に限って必要列だけを都度
/// デコードする（`defer_projection` のドキュメント参照。`sql::exec` モジュール
/// 冒頭）。
enum ScalarSource<'a> {
    Eager(&'a [Vec<Value>]),
    EagerSubset {
        columns: &'a [Vec<Value>],
        kept_slots: &'a [u32],
    },
    Deferred(DeferredScalars<'a>),
}

/// 1 行分のスカラー列（[`ScalarSource`] のどちらから取得したかを吸収する）。
/// `Eager` は `candidate_columns` を借用するだけ、`Deferred` は
/// [`decode_deferred_scalars`]／[`decode_deferred_scalars_from_redb`] が返す
/// 新規複製の `Vec<Value>` を保持する。
enum RowScalars<'a> {
    Borrowed(&'a [Value]),
    Owned(Vec<Value>),
}

impl RowScalars<'_> {
    fn as_slice(&self) -> &[Value] {
        match self {
            RowScalars::Borrowed(values) => values,
            RowScalars::Owned(values) => values.as_slice(),
        }
    }

    fn get(&self, index: usize) -> Option<&Value> {
        match self {
            RowScalars::Borrowed(values) => values.get(index),
            RowScalars::Owned(values) => values.get(index),
        }
    }
}

/// [`ScalarSource::Deferred`] の 2 通りの取得元（いずれも候補選択と同一
/// スナップショットに閉じる。モジュールドキュメント「単一スナップショット」契約
/// 参照）。
enum DeferredScalars<'a> {
    /// キャッシュヒット時（`cache_fast_path_eligible`）。応答 `arena` が
    /// `snapshot.arena()` の直接借用であるため、スロット添字が
    /// `SqlArenaSnapshot::metadata()` とそのまま一致する。
    Snapshot(&'a [Vec<u8>]),
    /// キャッシュミス／`arena_cache == None`（公開ラッパー `execute_statement`）。
    /// 候補選択に使ったのと同一の `read_txn` 上で行テーブルを再度開き、
    /// `(tenant_id, id)` の複合キーで metadata を再取得する（TABLE-12）。
    Redb {
        read_txn: &'a redb::ReadTransaction,
        row_table_name: String,
    },
}

/// [`ScalarSource::Deferred`] の metadata バイト列から、`needed_mask` で示された
/// 列だけを [`Value`] として複製する（`row_codec::scan_scalar_columns_masked` の
/// マスク契約: マスク外列も UTF-8 妥当性検証は行うが `&str` 化・複製は省略する。
/// PR #369 の契約はここでも弱めない）。`budget`（呼び出し元が Top-k 全体で使い回す
/// 累計カウンタ）は [`MAX_CANDIDATE_SCALAR_BYTES`] を超えたら確保前に fail-closed
/// で拒否する（`try_alloc_text_for_budget` と同じ契約。Top-k 行だけが対象のため
/// 実際の複製量は従来の全可視行版よりも小さくなる）。
fn decode_deferred_scalars(
    schema: &TableSchema,
    metadata: &[u8],
    needed_mask: &[bool],
    budget: &mut usize,
) -> Result<Vec<Value>, SqlSurfaceError> {
    let scanned = row_codec::scan_scalar_columns_masked(schema, metadata, Some(needed_mask))
        .map_err(SqlSurfaceError::from)?;
    let mut out = Vec::with_capacity(scanned.len());
    for (idx, slot) in scanned.into_iter().enumerate() {
        if !needed_mask.get(idx).copied().unwrap_or(false) {
            out.push(Value::Null);
            continue;
        }
        match slot {
            None => out.push(Value::Null),
            Some(row_codec::ScalarRef::Text(t)) => {
                let owned = try_alloc_text_for_budget(t, budget, MAX_CANDIDATE_SCALAR_BYTES)
                    .map_err(|_| {
                        SqlSurfaceError::payload_too_large(
                            "deferred scalar projection exceeds candidate budget",
                        )
                    })?;
                out.push(Value::Text(owned));
            }
            Some(row_codec::ScalarRef::Integer(v)) => out.push(Value::Integer(v)),
            Some(row_codec::ScalarRef::BigInt(v)) => out.push(Value::BigInt(v)),
            Some(row_codec::ScalarRef::Real(v)) => out.push(Value::Real(v)),
            Some(row_codec::ScalarRef::Double(v)) => out.push(Value::Double(v)),
            Some(row_codec::ScalarRef::Enum(label)) => {
                let owned = try_alloc_text_for_budget(label, budget, MAX_CANDIDATE_SCALAR_BYTES)
                    .map_err(|_| {
                        SqlSurfaceError::payload_too_large(
                            "deferred scalar projection exceeds candidate budget",
                        )
                    })?;
                out.push(Value::Enum(owned));
            }
            Some(row_codec::ScalarRef::Bool(b)) => out.push(Value::Bool(b)),
            Some(row_codec::ScalarRef::Date(d)) => out.push(Value::Date(d)),
            Some(row_codec::ScalarRef::Timestamp(t)) => out.push(Value::Timestamp(t)),
            Some(row_codec::ScalarRef::Time(t)) => out.push(Value::Time(t)),
            Some(row_codec::ScalarRef::TimestampTz(t)) => out.push(Value::TimestampTz(t)),
            Some(row_codec::ScalarRef::Interval(v)) => out.push(Value::Interval(v)),
            Some(row_codec::ScalarRef::Bit(r)) => {
                let owned = try_alloc_bit_for_budget(r, budget, MAX_CANDIDATE_SCALAR_BYTES)
                    .map_err(|_| {
                        SqlSurfaceError::payload_too_large(
                            "deferred scalar projection exceeds candidate budget",
                        )
                    })?;
                out.push(Value::Bit(owned));
            }
            Some(row_codec::ScalarRef::HalfVec(body)) => {
                let owned = try_alloc_halfvec_for_budget(body, budget, MAX_CANDIDATE_SCALAR_BYTES)
                    .map_err(|_| {
                        SqlSurfaceError::payload_too_large(
                            "deferred scalar projection exceeds candidate budget",
                        )
                    })?;
                out.push(Value::HalfVec(owned));
            }
            Some(row_codec::ScalarRef::Int8Vec(body)) => {
                let owned = try_alloc_int8vec_for_budget(body, budget, MAX_CANDIDATE_SCALAR_BYTES)
                    .map_err(|_| {
                        SqlSurfaceError::payload_too_large(
                            "deferred scalar projection exceeds candidate budget",
                        )
                    })?;
                out.push(Value::Int8Vec(owned));
            }
            Some(row_codec::ScalarRef::SparseVec(body)) => {
                let owned =
                    try_alloc_sparsevec_for_budget(body, budget, MAX_CANDIDATE_SCALAR_BYTES)
                        .map_err(|_| {
                            SqlSurfaceError::payload_too_large(
                                "deferred scalar projection exceeds candidate budget",
                            )
                        })?;
                out.push(Value::SparseVec(owned));
            }
            Some(row_codec::ScalarRef::Array(array_ref)) => {
                let value =
                    try_alloc_array_for_budget(array_ref, budget, MAX_CANDIDATE_SCALAR_BYTES)
                        .map_err(|_| {
                            SqlSurfaceError::payload_too_large(
                                "deferred scalar projection exceeds candidate budget",
                            )
                        })?;
                out.push(value);
            }
            Some(row_codec::ScalarRef::Bytes(bytes)) => {
                let owned = try_alloc_bytes_for_budget(bytes, budget, MAX_CANDIDATE_SCALAR_BYTES)
                    .map_err(|_| {
                    SqlSurfaceError::payload_too_large(
                        "deferred scalar projection exceeds candidate budget",
                    )
                })?;
                out.push(Value::Bytes(owned));
            }
            Some(row_codec::ScalarRef::Json(t)) => {
                let owned = try_alloc_text_for_budget(t, budget, MAX_CANDIDATE_SCALAR_BYTES)
                    .map_err(|_| {
                        SqlSurfaceError::payload_too_large(
                            "deferred scalar projection exceeds candidate budget",
                        )
                    })?;
                out.push(Value::Json(owned));
            }
            Some(row_codec::ScalarRef::Numeric(d)) => out.push(Value::Numeric(d)),
            Some(row_codec::ScalarRef::Uuid(u)) => out.push(Value::Uuid(u)),
        }
    }
    Ok(out)
}

/// [`ScalarSource::Deferred(DeferredScalars::Redb { .. })`] 専用: `slot` に対応する
/// 行を `(tenant_id, id)` の複合キーで再取得し、metadata を
/// [`decode_deferred_scalars`] へ渡す。TABLE-12 のキー/ヘッダ tenant 整合検査
/// （`storage::verify_row_key_tenant`）をここで行う——候補選択のアリーナ構築経路
/// （`arena.rs`）は可視行を格納する時点で同じ検査により整合性を保証しているが、
/// 遅延投影の再取得側でも defense-in-depth として独立に再検査する（受け入れ条件 2
/// 「現状どおり維持」を弱めず、むしろ強化する）。
/// 行欠落・デコード失敗・tenant 不整合はいずれも当該行を黙ってスキップせず
/// `SqlSurfaceError::Internal`（固定文言。テナント・id を含めない）として
/// クエリ全体を fail-closed に拒否する。
#[allow(clippy::too_many_arguments)]
fn decode_deferred_scalars_from_redb(
    table: &redb::ReadOnlyTable<(&'static str, u64), &'static [u8]>,
    schema: &TableSchema,
    arena: &VectorArena,
    slot: usize,
    row_id: u64,
    needed_mask: &[bool],
    budget: &mut usize,
) -> Result<Vec<Value>, SqlSurfaceError> {
    let key_tenant = arena
        .tenant_id(slot)
        .ok_or_else(|| SqlSurfaceError::Internal {
            detail: "candidate arena index out of range".to_string(),
        })?;
    let guard = table
        .get((key_tenant, row_id))
        .map_err(|_| SqlSurfaceError::Internal {
            detail: "deferred scalar projection lookup failed".to_string(),
        })?
        .ok_or_else(|| SqlSurfaceError::Internal {
            detail: "deferred scalar projection row not found".to_string(),
        })?;
    let buf = guard.value();
    let (header_tenant, _visibility) = crate::storage::decode_row_tenant_and_visibility(buf)
        .map_err(|_| SqlSurfaceError::Internal {
            detail: "deferred scalar projection header decode failed".to_string(),
        })?;
    crate::storage::verify_row_key_tenant(key_tenant, header_tenant).map_err(|_| {
        SqlSurfaceError::Internal {
            detail: "deferred scalar projection tenant mismatch".to_string(),
        }
    })?;
    let metadata = crate::storage::decode_row_metadata_borrowed(buf).map_err(|_| {
        SqlSurfaceError::Internal {
            detail: "deferred scalar projection metadata decode failed".to_string(),
        }
    })?;
    decode_deferred_scalars(schema, metadata, needed_mask, budget)
}

/// 投影段（TASK-136・RLS-5）。引数を [`RlsVerifiedHits`]（witness 型）に固定する
/// ことで、[`RlsSafetyNet::apply`] を経由しない生の `Vec<(u64, f64)>` から本関数へ
/// 到達する経路を型として作れなくする（`execute_statement` からのみ呼ばれる）。
/// `storage` への再取得は行わず、候補選択（`build_filtered_with_rows`）と同一
/// スナップショットで保持しておいた embedding（`arena`）・デコード済みスカラー列
/// （`scalar_source`）から返却行を構築する（候補選択後に対象行が更新・削除
/// されても、投影は候補選択時点の値を返すため、RLS・スカラー WHERE・embedding が
/// 候補選択と投影とで食い違うことはない）。`scalar_source` が
/// [`ScalarSource::Deferred`] の場合のみ Top-k 確定後にここで再取得・デコードが
/// 発生する（`needed_mask` はその場合にのみ意味を持ち、`Eager` では無視する）。
fn project_rows(
    verified: RlsVerifiedHits,
    projection: &[ProjectedColumn],
    schema: &TableSchema,
    arena: &VectorArena,
    scalar_source: ScalarSource<'_>,
    needed_mask: &[bool],
    hybrid_ranks: Option<&HybridRankMap>,
) -> Result<Vec<ResultRow>, SqlSurfaceError> {
    // `ScalarSource::Deferred(DeferredScalars::Redb { .. })` のときだけ行テーブルを
    // 1 回開く。行を 1 件も持たないテーブル（`user_rows/{table}` 未作成）は
    // `TableDoesNotExist` になるが、この場合ヒットも必ず 0 件（可視行が存在
    // しなければ候補も存在しない）なので、下の行ループで実際に参照されることは
    // ない。ここでは `None` として通し、実際に参照されたときにだけ
    // fail-closed に拒否する（`redb_table.as_ref().ok_or_else(...)` 参照）。
    let redb_table = match &scalar_source {
        ScalarSource::Deferred(DeferredScalars::Redb {
            read_txn,
            row_table_name,
        }) => match read_txn.open_table(crate::catalog::user_rows_table_def(row_table_name)) {
            Ok(table) => Some(table),
            Err(redb::TableError::TableDoesNotExist(_)) => None,
            Err(_) => {
                return Err(SqlSurfaceError::Internal {
                    detail: "deferred scalar projection table open failed".to_string(),
                })
            }
        },
        ScalarSource::Eager(_)
        | ScalarSource::EagerSubset { .. }
        | ScalarSource::Deferred(DeferredScalars::Snapshot(_)) => None,
    };
    let mut deferred_budget: usize = 0;
    let hits = verified.into_hits();
    let mut rows = Vec::with_capacity(hits.len());
    // Issue #353: `ProjectedColumn`（`pub` enum）の形状は変えず、`Computed` 列の
    // 式を行ループの**外**（本関数の入口）で 1 回だけステップ列コンパイルする。
    // `projection` と添字が 1 対 1 対応する（`Computed` 以外は `None`）。行ループは
    // 明示スタック（`expr_scratch`）を使い回し、`sql::udf_call::eval` の再帰
    // 呼び出しを一切行わない。
    let computed_programs: Vec<Option<crate::sql::expr_program::ExprProgram>> = projection
        .iter()
        .map(|col| match col {
            ProjectedColumn::Computed { expr, .. } => {
                Some(crate::sql::expr_program::ExprProgram::compile(expr))
            }
            ProjectedColumn::Id
            | ProjectedColumn::AliasedId { .. }
            | ProjectedColumn::HybridDetail { .. }
            | ProjectedColumn::Column { .. } => None,
        })
        .collect();
    let mut expr_scratch: Vec<crate::sql::expr_program::StackValue> = Vec::new();
    for (slot_id, score) in hits {
        // ヒットの第 1 要素はアリーナのスロット番号（`execute_statement` の
        // `slot_ids` 参照）。embedding・スカラー列・行 `id` の 3 者すべてを同じ
        // スロットから引くため、同一 `id` の別テナント行が混ざる余地がない
        // （対象ビヘイビア: TABLE-12。Bugbot High 指摘への対応）。
        let slot = usize::try_from(slot_id).map_err(|_| SqlSurfaceError::Internal {
            detail: "candidate slot index out of range".to_string(),
        })?;
        let embedding = arena
            .vector_or_null(slot)
            .ok_or_else(|| SqlSurfaceError::Internal {
                detail: "candidate arena index out of range".to_string(),
            })?;
        // クライアントへ返す id は本来の行 `id`（スロット番号ではない）。`decoded`
        // の取得元によっては（`Deferred(Redb)`）行の再取得キーとしても使うため
        // `decoded` の前に確定させる。
        let id =
            hit_id_for_response(
                arena
                    .row_id(slot)
                    .ok_or_else(|| SqlSurfaceError::Internal {
                        detail: "candidate arena index out of range".to_string(),
                    })?,
            );
        // Issue #453: `Eager` は `on_visible_row` が全可視行分あらかじめ複製して
        // おいた値を借用するだけ（従来どおり）。`Deferred` はここで初めて
        // metadata を取得し、投影に必要な列だけをデコードする（Top-k 確定後の
        // 行だけが対象になるため、`WHERE`・hybrid が絡まないクエリでは全可視行
        // 分のデコードコストが `limit` に依存しない固定コストではなくなる）。
        let decoded: RowScalars<'_> = match &scalar_source {
            ScalarSource::Eager(candidate_columns) => {
                RowScalars::Borrowed(candidate_columns.get(slot).ok_or_else(|| {
                    SqlSurfaceError::Internal {
                        detail: "search hit is missing from candidate scalar columns".to_string(),
                    }
                })?)
            }
            ScalarSource::EagerSubset {
                columns,
                kept_slots,
            } => {
                // Issue #654: `slot`（アリーナのスロット番号＝元スロット）を
                // `kept_slots`（狭義昇順。`filter_cached_rls_rows_subset` の戻り値）
                // 上の位置（＝出力側連番）へ写像してから `columns` を引く。
                // `kept_slots` に無いスロットは呼び出し規約違反・データ不整合として
                // fail-closed に拒否する（黙って別行の列を返さない）。
                let slot_u32 = u32::try_from(slot).map_err(|_| SqlSurfaceError::Internal {
                    detail: "candidate arena index does not fit in u32".to_string(),
                })?;
                let ordinal =
                    kept_slots
                        .binary_search(&slot_u32)
                        .map_err(|_| SqlSurfaceError::Internal {
                            detail: "search hit slot is missing from mask candidate slots"
                                .to_string(),
                        })?;
                RowScalars::Borrowed(columns.get(ordinal).ok_or_else(|| {
                    SqlSurfaceError::Internal {
                        detail: "search hit is missing from candidate scalar columns".to_string(),
                    }
                })?)
            }
            ScalarSource::Deferred(DeferredScalars::Snapshot(metadata)) => {
                let meta = metadata
                    .get(slot)
                    .ok_or_else(|| SqlSurfaceError::Internal {
                        detail: "search hit is missing from candidate scalar columns".to_string(),
                    })?;
                RowScalars::Owned(decode_deferred_scalars(
                    schema,
                    meta,
                    needed_mask,
                    &mut deferred_budget,
                )?)
            }
            ScalarSource::Deferred(DeferredScalars::Redb { .. }) => {
                let table = redb_table
                    .as_ref()
                    .ok_or_else(|| SqlSurfaceError::Internal {
                        detail: "deferred scalar projection table missing".to_string(),
                    })?;
                RowScalars::Owned(decode_deferred_scalars_from_redb(
                    table,
                    schema,
                    arena,
                    slot,
                    id,
                    needed_mask,
                    &mut deferred_budget,
                )?)
            }
        };
        // Issue #919・SQL-26・Issue #920（SQL-26 日時関数群）: `Computed` 投影の
        // 式が参照する列（`needed_mask`／`needed_column_indices` に含め済み）を、
        // `decoded` の型差（`Value` 由来）を吸収したビューへ変換する。
        // `candidate_value_to_scalar_ref` を共有することで、`TEXT` に加えて
        // `DATE`／`TIMESTAMP` 列参照もこの遅延投影経路で正しく解決できる。
        let row_array_scratch = array_payload_scratch(decoded.as_slice())?;
        let row_scalars: Vec<Option<ScalarRef<'_>>> = {
            let view = candidate_scalar_view(decoded.as_slice(), &row_array_scratch);
            (0..schema.columns.len())
                .map(|idx| view.get(idx).copied().flatten())
                .collect()
        };
        let mut cells = Vec::with_capacity(projection.len());
        for (col_idx, col) in projection.iter().enumerate() {
            match col {
                ProjectedColumn::Id | ProjectedColumn::AliasedId { .. } => {
                    cells.push(Cell::Integer(id))
                }
                ProjectedColumn::HybridDetail { kind, .. } => {
                    // RLS 適用後の可視候補だけで融合した順位（SEARCH-17 (2)）。対応表に slot が
                    // 無いのは不変条件違反で、黙って NULL にせず fail-closed で拒否する。
                    let ranks = hybrid_ranks.and_then(|m| m.get(&slot_id)).ok_or_else(|| {
                        SqlSurfaceError::Internal {
                            detail: "hybrid rank is missing for a search hit".to_string(),
                        }
                    })?;
                    let rank = match kind {
                        crate::sql::hybrid_detail::HybridDetailKind::DenseRank => Some(ranks.0),
                        crate::sql::hybrid_detail::HybridDetailKind::SparseRank => Some(ranks.1),
                        crate::sql::hybrid_detail::HybridDetailKind::Score => None,
                    };
                    cells.push(match rank {
                        Some(Some(r)) => Cell::SignedInteger(i64::from(r)),
                        Some(None) => Cell::Null,
                        None => Cell::Float(score),
                    });
                }
                ProjectedColumn::Column { index, .. } => {
                    let column =
                        schema
                            .columns
                            .get(*index)
                            .ok_or_else(|| SqlSurfaceError::Internal {
                                detail: "projected column index out of range".to_string(),
                            })?;
                    match &column.ty {
                        // 空 embedding は NULL の VECTOR（Issue #2043・TABLE-26）。hybrid で疎側
                        // だけがヒットした NULL 行がここへ到達する。
                        ColumnType::Vector(_) if embedding.is_empty() => cells.push(Cell::Null),
                        ColumnType::Vector(_) => {
                            cells.push(Cell::Vector(try_clone_embedding(embedding)?))
                        }
                        ColumnType::Text | ColumnType::Varchar(_) | ColumnType::Bpchar(_) => {
                            match decoded.get(*index) {
                                Some(Value::Text(t)) => cells.push(Cell::Text(try_clone_text(t)?)),
                                Some(Value::Null) | None => cells.push(Cell::Null),
                                Some(Value::Integer(_))
                                | Some(Value::BigInt(_))
                                | Some(Value::Vector(_))
                                | Some(Value::Real(_))
                                | Some(Value::Double(_))
                                | Some(Value::Bool(_))
                                | Some(Value::Date(_))
                                | Some(Value::Timestamp(_))
                                | Some(Value::Time(_))
                                | Some(Value::TimestampTz(_))
                                | Some(Value::Interval(_))
                                | Some(Value::Bit(_))
                                | Some(Value::HalfVec(_))
                                | Some(Value::Int8Vec(_))
                                | Some(Value::SparseVec(_))
                                | Some(Value::Array(_))
                                | Some(Value::Bytes(_))
                                | Some(Value::Json(_))
                                | Some(Value::Enum(_))
                                | Some(Value::Numeric(_))
                                | Some(Value::Uuid(_)) => {
                                    return Err(SqlSurfaceError::Internal {
                                        detail: "scalar payload type mismatch".to_string(),
                                    })
                                }
                            }
                        }
                        ColumnType::SmallInt | ColumnType::Integer => match decoded.get(*index) {
                            Some(Value::Integer(v)) => {
                                cells.push(Cell::SignedInteger(i64::from(*v)))
                            }
                            Some(Value::Null) | None => cells.push(Cell::Null),
                            Some(Value::BigInt(_))
                            | Some(Value::Text(_))
                            | Some(Value::Vector(_))
                            | Some(Value::Real(_))
                            | Some(Value::Double(_))
                            | Some(Value::Bool(_))
                            | Some(Value::Date(_))
                            | Some(Value::Timestamp(_))
                            | Some(Value::Time(_))
                            | Some(Value::TimestampTz(_))
                            | Some(Value::Interval(_))
                            | Some(Value::Bit(_))
                            | Some(Value::HalfVec(_))
                            | Some(Value::Int8Vec(_))
                            | Some(Value::SparseVec(_))
                            | Some(Value::Array(_))
                            | Some(Value::Bytes(_))
                            | Some(Value::Json(_))
                            | Some(Value::Enum(_))
                            | Some(Value::Numeric(_))
                            | Some(Value::Uuid(_)) => {
                                return Err(SqlSurfaceError::Internal {
                                    detail: "scalar payload type mismatch".to_string(),
                                })
                            }
                        },
                        ColumnType::BigInt => match decoded.get(*index) {
                            Some(Value::BigInt(v)) => cells.push(Cell::SignedInteger(*v)),
                            Some(Value::Null) | None => cells.push(Cell::Null),
                            Some(Value::Integer(_))
                            | Some(Value::Text(_))
                            | Some(Value::Vector(_))
                            | Some(Value::Real(_))
                            | Some(Value::Double(_))
                            | Some(Value::Bool(_))
                            | Some(Value::Date(_))
                            | Some(Value::Timestamp(_))
                            | Some(Value::Time(_))
                            | Some(Value::TimestampTz(_))
                            | Some(Value::Interval(_))
                            | Some(Value::Bit(_))
                            | Some(Value::HalfVec(_))
                            | Some(Value::Int8Vec(_))
                            | Some(Value::SparseVec(_))
                            | Some(Value::Array(_))
                            | Some(Value::Bytes(_))
                            | Some(Value::Json(_))
                            | Some(Value::Enum(_))
                            | Some(Value::Numeric(_))
                            | Some(Value::Uuid(_)) => {
                                return Err(SqlSurfaceError::Internal {
                                    detail: "scalar payload type mismatch".to_string(),
                                })
                            }
                        },
                        // F8（Issue #882 計画）: REAL は f64 への無損失拡大、DOUBLE
                        // はそのまま `Cell::Float` へ投影する（`Cell` enum への
                        // variant 追加は #882 計画で見送り、既存の Float 経路を
                        // 共有する設計判断）。
                        ColumnType::Real => match decoded.get(*index) {
                            Some(Value::Real(v)) => cells.push(Cell::Float(f64::from(*v))),
                            Some(Value::Null) | None => cells.push(Cell::Null),
                            _ => {
                                return Err(SqlSurfaceError::Internal {
                                    detail: "scalar payload type mismatch".to_string(),
                                })
                            }
                        },
                        ColumnType::Double => match decoded.get(*index) {
                            Some(Value::Double(v)) => cells.push(Cell::Float(*v)),
                            Some(Value::Null) | None => cells.push(Cell::Null),
                            _ => {
                                return Err(SqlSurfaceError::Internal {
                                    detail: "scalar payload type mismatch".to_string(),
                                })
                            }
                        },
                        // ENUM 列の投影は既存の `Cell::Text` に写像する（Issue #890
                        // D7。表示形式が TEXT と同一のため wire 側の追加変更を
                        // 抑えられる。`RETURNING`／NoSQL 応答も同じ写像を共有する）。
                        ColumnType::Enum(_) => match decoded.get(*index) {
                            Some(Value::Enum(label)) => {
                                cells.push(Cell::Text(try_clone_text(label)?))
                            }
                            Some(Value::Null) | None => cells.push(Cell::Null),
                            Some(Value::Integer(_))
                            | Some(Value::BigInt(_))
                            | Some(Value::Vector(_))
                            | Some(Value::Real(_))
                            | Some(Value::Double(_))
                            | Some(Value::Bool(_))
                            | Some(Value::Date(_))
                            | Some(Value::Timestamp(_))
                            | Some(Value::Time(_))
                            | Some(Value::TimestampTz(_))
                            | Some(Value::Interval(_))
                            | Some(Value::Bit(_))
                            | Some(Value::HalfVec(_))
                            | Some(Value::Int8Vec(_))
                            | Some(Value::SparseVec(_))
                            | Some(Value::Array(_))
                            | Some(Value::Bytes(_))
                            | Some(Value::Json(_))
                            | Some(Value::Text(_))
                            | Some(Value::Numeric(_))
                            | Some(Value::Uuid(_)) => {
                                return Err(SqlSurfaceError::Internal {
                                    detail: "scalar payload type mismatch".to_string(),
                                })
                            }
                        },
                        ColumnType::Boolean => match decoded.get(*index) {
                            Some(Value::Bool(b)) => cells.push(Cell::Bool(*b)),
                            Some(Value::Null) | None => cells.push(Cell::Null),
                            Some(Value::Integer(_))
                            | Some(Value::BigInt(_))
                            | Some(Value::Vector(_))
                            | Some(Value::Real(_))
                            | Some(Value::Double(_))
                            | Some(Value::Text(_))
                            | Some(Value::Date(_))
                            | Some(Value::Timestamp(_))
                            | Some(Value::Time(_))
                            | Some(Value::TimestampTz(_))
                            | Some(Value::Interval(_))
                            | Some(Value::Bit(_))
                            | Some(Value::HalfVec(_))
                            | Some(Value::Int8Vec(_))
                            | Some(Value::SparseVec(_))
                            | Some(Value::Array(_))
                            | Some(Value::Bytes(_))
                            | Some(Value::Json(_))
                            | Some(Value::Enum(_))
                            | Some(Value::Numeric(_))
                            | Some(Value::Uuid(_)) => {
                                return Err(SqlSurfaceError::Internal {
                                    detail: "scalar payload type mismatch".to_string(),
                                })
                            }
                        },
                        ColumnType::Date => match decoded.get(*index) {
                            Some(Value::Date(d)) => cells.push(Cell::Date(*d)),
                            Some(Value::Null) | None => cells.push(Cell::Null),
                            Some(Value::Integer(_))
                            | Some(Value::BigInt(_))
                            | Some(Value::Vector(_))
                            | Some(Value::Real(_))
                            | Some(Value::Double(_))
                            | Some(Value::Text(_))
                            | Some(Value::Bool(_))
                            | Some(Value::Timestamp(_))
                            | Some(Value::Time(_))
                            | Some(Value::TimestampTz(_))
                            | Some(Value::Interval(_))
                            | Some(Value::Bit(_))
                            | Some(Value::HalfVec(_))
                            | Some(Value::Int8Vec(_))
                            | Some(Value::SparseVec(_))
                            | Some(Value::Array(_))
                            | Some(Value::Bytes(_))
                            | Some(Value::Json(_))
                            | Some(Value::Enum(_))
                            | Some(Value::Numeric(_))
                            | Some(Value::Uuid(_)) => {
                                return Err(SqlSurfaceError::Internal {
                                    detail: "scalar payload type mismatch".to_string(),
                                })
                            }
                        },
                        ColumnType::Timestamp => match decoded.get(*index) {
                            Some(Value::Timestamp(t)) => cells.push(Cell::Timestamp(*t)),
                            Some(Value::Null) | None => cells.push(Cell::Null),
                            Some(Value::Integer(_))
                            | Some(Value::BigInt(_))
                            | Some(Value::Vector(_))
                            | Some(Value::Real(_))
                            | Some(Value::Double(_))
                            | Some(Value::Text(_))
                            | Some(Value::Bool(_))
                            | Some(Value::Date(_))
                            | Some(Value::Time(_))
                            | Some(Value::TimestampTz(_))
                            | Some(Value::Interval(_))
                            | Some(Value::Bit(_))
                            | Some(Value::HalfVec(_))
                            | Some(Value::Int8Vec(_))
                            | Some(Value::SparseVec(_))
                            | Some(Value::Array(_))
                            | Some(Value::Bytes(_))
                            | Some(Value::Json(_))
                            | Some(Value::Enum(_))
                            | Some(Value::Numeric(_))
                            | Some(Value::Uuid(_)) => {
                                return Err(SqlSurfaceError::Internal {
                                    detail: "scalar payload type mismatch".to_string(),
                                })
                            }
                        },
                        ColumnType::Time => match decoded.get(*index) {
                            Some(Value::Time(t)) => cells.push(Cell::Time(*t)),
                            Some(Value::Null) | None => cells.push(Cell::Null),
                            Some(Value::Integer(_))
                            | Some(Value::BigInt(_))
                            | Some(Value::Vector(_))
                            | Some(Value::Real(_))
                            | Some(Value::Double(_))
                            | Some(Value::Text(_))
                            | Some(Value::Bool(_))
                            | Some(Value::Date(_))
                            | Some(Value::Timestamp(_))
                            | Some(Value::TimestampTz(_))
                            | Some(Value::Interval(_))
                            | Some(Value::Bit(_))
                            | Some(Value::HalfVec(_))
                            | Some(Value::Int8Vec(_))
                            | Some(Value::SparseVec(_))
                            | Some(Value::Array(_))
                            | Some(Value::Bytes(_))
                            | Some(Value::Json(_))
                            | Some(Value::Enum(_))
                            | Some(Value::Numeric(_))
                            | Some(Value::Uuid(_)) => {
                                return Err(SqlSurfaceError::Internal {
                                    detail: "scalar payload type mismatch".to_string(),
                                })
                            }
                        },
                        ColumnType::TimestampTz => match decoded.get(*index) {
                            Some(Value::TimestampTz(t)) => cells.push(Cell::TimestampTz(*t)),
                            Some(Value::Null) | None => cells.push(Cell::Null),
                            Some(Value::Integer(_))
                            | Some(Value::BigInt(_))
                            | Some(Value::Vector(_))
                            | Some(Value::Real(_))
                            | Some(Value::Double(_))
                            | Some(Value::Text(_))
                            | Some(Value::Bool(_))
                            | Some(Value::Date(_))
                            | Some(Value::Timestamp(_))
                            | Some(Value::Time(_))
                            | Some(Value::Interval(_))
                            | Some(Value::Bit(_))
                            | Some(Value::HalfVec(_))
                            | Some(Value::Int8Vec(_))
                            | Some(Value::SparseVec(_))
                            | Some(Value::Array(_))
                            | Some(Value::Bytes(_))
                            | Some(Value::Json(_))
                            | Some(Value::Enum(_))
                            | Some(Value::Numeric(_))
                            | Some(Value::Uuid(_)) => {
                                return Err(SqlSurfaceError::Internal {
                                    detail: "scalar payload type mismatch".to_string(),
                                })
                            }
                        },
                        ColumnType::Interval => match decoded.get(*index) {
                            Some(Value::Interval(v)) => cells.push(Cell::Interval(*v)),
                            Some(Value::Null) | None => cells.push(Cell::Null),
                            Some(Value::Bit(_))
                            | Some(Value::HalfVec(_))
                            | Some(Value::Int8Vec(_))
                            | Some(Value::SparseVec(_))
                            | Some(Value::Integer(_))
                            | Some(Value::BigInt(_))
                            | Some(Value::Vector(_))
                            | Some(Value::Real(_))
                            | Some(Value::Double(_))
                            | Some(Value::Text(_))
                            | Some(Value::Bool(_))
                            | Some(Value::Date(_))
                            | Some(Value::Timestamp(_))
                            | Some(Value::Time(_))
                            | Some(Value::TimestampTz(_))
                            | Some(Value::Array(_))
                            | Some(Value::Bytes(_))
                            | Some(Value::Json(_))
                            | Some(Value::Enum(_))
                            | Some(Value::Numeric(_))
                            | Some(Value::Uuid(_)) => {
                                return Err(SqlSurfaceError::Internal {
                                    detail: "scalar payload type mismatch".to_string(),
                                })
                            }
                        },
                        // HALFVEC は f16 を f32 へ広げた `Cell::Vector` で返す（Issue #2014・TABLE-46。
                        // 公開 enum `Cell` を増やさない。テキスト出力は VECTOR と同じ `[a,b,...]`）。
                        ColumnType::HalfVec(_) => match decoded.get(*index) {
                            Some(Value::HalfVec(v)) => cells.push(Cell::Vector(expand_halfvec(v)?)),
                            Some(Value::Null) | None => cells.push(Cell::Null),
                            Some(_) => {
                                return Err(SqlSurfaceError::Internal {
                                    detail: "scalar payload type mismatch".to_string(),
                                })
                            }
                        },
                        // INT8VEC も i8 を f32 へ広げた `Cell::Vector` で返す（Issue #2018・TABLE-49）。
                        ColumnType::Int8Vec(_) => match decoded.get(*index) {
                            Some(Value::Int8Vec(v)) => cells.push(Cell::Vector(expand_int8vec(v)?)),
                            Some(Value::Null) | None => cells.push(Cell::Null),
                            Some(_) => {
                                return Err(SqlSurfaceError::Internal {
                                    detail: "scalar payload type mismatch".to_string(),
                                })
                            }
                        },
                        // SPARSEVEC は専用の `Cell::SparseVec` で返す（Issue #2025・TABLE-47）。
                        ColumnType::SparseVec(_) => match decoded.get(*index) {
                            Some(Value::SparseVec(v)) => cells.push(Cell::SparseVec(v.clone())),
                            Some(Value::Null) | None => cells.push(Cell::Null),
                            Some(_) => {
                                return Err(SqlSurfaceError::Internal {
                                    detail: "scalar payload type mismatch".to_string(),
                                })
                            }
                        },
                        ColumnType::Bit(_) => match decoded.get(*index) {
                            Some(Value::Bit(v)) => cells.push(Cell::Bit(v.clone())),
                            Some(Value::Null) | None => cells.push(Cell::Null),
                            // 列型と値の不一致は内部不整合（fail-closed）。
                            Some(_) => {
                                return Err(SqlSurfaceError::Internal {
                                    detail: "scalar payload type mismatch".to_string(),
                                })
                            }
                        },
                        ColumnType::Array(_) => match decoded.get(*index) {
                            Some(Value::Array(array_value)) => {
                                cells.push(Cell::Array(array_value.clone()))
                            }
                            Some(Value::Null) | None => cells.push(Cell::Null),
                            Some(Value::Integer(_))
                            | Some(Value::BigInt(_))
                            | Some(Value::Vector(_))
                            | Some(Value::Real(_))
                            | Some(Value::Double(_))
                            | Some(Value::Text(_))
                            | Some(Value::Bool(_))
                            | Some(Value::Date(_))
                            | Some(Value::Timestamp(_))
                            | Some(Value::Time(_))
                            | Some(Value::TimestampTz(_))
                            | Some(Value::Interval(_))
                            | Some(Value::Bit(_))
                            | Some(Value::HalfVec(_))
                            | Some(Value::Int8Vec(_))
                            | Some(Value::SparseVec(_))
                            | Some(Value::Bytes(_))
                            | Some(Value::Json(_))
                            | Some(Value::Enum(_))
                            | Some(Value::Numeric(_))
                            | Some(Value::Uuid(_)) => {
                                return Err(SqlSurfaceError::Internal {
                                    detail: "scalar payload type mismatch".to_string(),
                                })
                            }
                        },
                        ColumnType::Bytea => match decoded.get(*index) {
                            Some(Value::Bytes(b)) => {
                                let mut owned: Vec<u8> = Vec::new();
                                owned.try_reserve_exact(b.len()).map_err(|_| {
                                    SqlSurfaceError::Internal {
                                        detail: "failed to reserve bytea projection cell"
                                            .to_string(),
                                    }
                                })?;
                                owned.extend_from_slice(b);
                                cells.push(Cell::Bytes(owned));
                            }
                            Some(Value::Null) | None => cells.push(Cell::Null),
                            Some(Value::Integer(_))
                            | Some(Value::BigInt(_))
                            | Some(Value::Vector(_))
                            | Some(Value::Real(_))
                            | Some(Value::Double(_))
                            | Some(Value::Text(_))
                            | Some(Value::Bool(_))
                            | Some(Value::Date(_))
                            | Some(Value::Timestamp(_))
                            | Some(Value::Time(_))
                            | Some(Value::TimestampTz(_))
                            | Some(Value::Interval(_))
                            | Some(Value::Bit(_))
                            | Some(Value::HalfVec(_))
                            | Some(Value::Int8Vec(_))
                            | Some(Value::SparseVec(_))
                            | Some(Value::Array(_))
                            | Some(Value::Json(_))
                            | Some(Value::Enum(_))
                            | Some(Value::Numeric(_))
                            | Some(Value::Uuid(_)) => {
                                return Err(SqlSurfaceError::Internal {
                                    detail: "scalar payload type mismatch".to_string(),
                                })
                            }
                        },
                        ColumnType::Json | ColumnType::Jsonb => match decoded.get(*index) {
                            Some(Value::Json(t)) => cells.push(Cell::Json(try_clone_text(t)?)),
                            Some(Value::Null) | None => cells.push(Cell::Null),
                            Some(Value::Integer(_))
                            | Some(Value::BigInt(_))
                            | Some(Value::Vector(_))
                            | Some(Value::Real(_))
                            | Some(Value::Double(_))
                            | Some(Value::Text(_))
                            | Some(Value::Bool(_))
                            | Some(Value::Date(_))
                            | Some(Value::Timestamp(_))
                            | Some(Value::Time(_))
                            | Some(Value::TimestampTz(_))
                            | Some(Value::Interval(_))
                            | Some(Value::Bit(_))
                            | Some(Value::HalfVec(_))
                            | Some(Value::Int8Vec(_))
                            | Some(Value::SparseVec(_))
                            | Some(Value::Array(_))
                            | Some(Value::Bytes(_))
                            | Some(Value::Enum(_))
                            | Some(Value::Numeric(_))
                            | Some(Value::Uuid(_)) => {
                                return Err(SqlSurfaceError::Internal {
                                    detail: "scalar payload type mismatch".to_string(),
                                })
                            }
                        },
                        ColumnType::Numeric { .. } => match decoded.get(*index) {
                            Some(Value::Numeric(d)) => cells.push(Cell::Numeric(*d)),
                            Some(Value::Null) | None => cells.push(Cell::Null),
                            Some(Value::Integer(_))
                            | Some(Value::BigInt(_))
                            | Some(Value::Vector(_))
                            | Some(Value::Real(_))
                            | Some(Value::Double(_))
                            | Some(Value::Text(_))
                            | Some(Value::Bool(_))
                            | Some(Value::Date(_))
                            | Some(Value::Timestamp(_))
                            | Some(Value::Time(_))
                            | Some(Value::TimestampTz(_))
                            | Some(Value::Interval(_))
                            | Some(Value::Bit(_))
                            | Some(Value::HalfVec(_))
                            | Some(Value::Int8Vec(_))
                            | Some(Value::SparseVec(_))
                            | Some(Value::Array(_))
                            | Some(Value::Bytes(_))
                            | Some(Value::Json(_))
                            | Some(Value::Enum(_))
                            | Some(Value::Uuid(_)) => {
                                return Err(SqlSurfaceError::Internal {
                                    detail: "scalar payload type mismatch".to_string(),
                                })
                            }
                        },
                        ColumnType::Uuid => match decoded.get(*index) {
                            Some(Value::Uuid(u)) => cells.push(Cell::Uuid(*u)),
                            Some(Value::Null) | None => cells.push(Cell::Null),
                            Some(Value::Integer(_))
                            | Some(Value::BigInt(_))
                            | Some(Value::Vector(_))
                            | Some(Value::Real(_))
                            | Some(Value::Double(_))
                            | Some(Value::Text(_))
                            | Some(Value::Bool(_))
                            | Some(Value::Date(_))
                            | Some(Value::Timestamp(_))
                            | Some(Value::Time(_))
                            | Some(Value::TimestampTz(_))
                            | Some(Value::Interval(_))
                            | Some(Value::Bit(_))
                            | Some(Value::HalfVec(_))
                            | Some(Value::Int8Vec(_))
                            | Some(Value::SparseVec(_))
                            | Some(Value::Array(_))
                            | Some(Value::Bytes(_))
                            | Some(Value::Json(_))
                            | Some(Value::Enum(_))
                            | Some(Value::Numeric(_)) => {
                                return Err(SqlSurfaceError::Internal {
                                    detail: "scalar payload type mismatch".to_string(),
                                })
                            }
                        },
                    }
                }
                ProjectedColumn::Computed { result_ty, .. } => {
                    // TASK-79（SQL-9）: 結果列位置の式項目。候補選択と同一スナップショット
                    // の `id`・embedding で評価する（投影段は再取得を行わない既存契約と
                    // 同方針）。評価エラーはクエリ全体の失敗として fail-closed に伝播する
                    // （行値・テナントを含まない固定文言。`sql::udf_call::eval` 参照）。
                    // Issue #353: `expr` の再帰評価ではなく、入口で 1 回だけ
                    // コンパイルした `computed_programs[col_idx]` を線形実行する。
                    let program = computed_programs
                        .get(col_idx)
                        .and_then(|p| p.as_ref())
                        .ok_or_else(|| SqlSurfaceError::Internal {
                            detail: "computed projection program missing at evaluation time"
                                .to_string(),
                        })?;
                    let computed = program.eval(id, embedding, &row_scalars, &mut expr_scratch)?;
                    // 式が返したセルは型を問わず（TEXT・BYTEA・配列・JSON 等）、複製・変換の前に
                    // scan 経路と同じ上限（`MAX_CANDIDATE_SCALAR_BYTES`）で累計を検証する（fail-closed。
                    // Issue #1592。計上漏れの型を作らないため variant ごとの例外を置かない）。
                    deferred_budget = try_accumulate_budget(
                        deferred_budget,
                        computed.estimated_cell_bytes(),
                        MAX_CANDIDATE_SCALAR_BYTES,
                    )
                    .map_err(|_| {
                        SqlSurfaceError::payload_too_large("projected result exceeds capacity")
                    })?;
                    match computed {
                        udf_call::ExprValue::Scalar(v) => {
                            cells.push(scalar_cell_for(v, result_ty.as_ref())?)
                        }
                        udf_call::ExprValue::Vector(v) => {
                            // Issue #352: `VectorRef` 単体評価は行データを借用する
                            // だけになった（確保ゼロ）ため、応答行として行データより
                            // 長く保持する必要があるここ（投影段）でのみ
                            // `into_owned_vector` により fail-closed な確保・複製を
                            // 行う（`Cow::Owned`＝`vec_div` 等の構築結果はそのまま
                            // move し再確保しない）。
                            cells.push(Cell::Vector(udf_call::into_owned_vector(v)?))
                        }
                        udf_call::ExprValue::Bool(b) => cells.push(Cell::Bool(b)),
                        // Issue #919・SQL-26（AC2）: `Cell::Text`/`Cell::Null` へ
                        // 写像する（`ColumnType::Text` 直接投影と同じ複製経路
                        // `try_clone_text` を共有する）。
                        udf_call::ExprValue::Text(t) => cells.push(Cell::Text(try_clone_text(&t)?)),
                        // 対象ビヘイビア: SQL-26（Issue #920）。`DATE`／
                        // `TIMESTAMP` を返す式（`date_trunc` 等）を
                        // `Cell::Date`／`Cell::Timestamp` へ写像する（`ColumnType`
                        // 直接投影と同じテキスト整形経路を共有する）。
                        udf_call::ExprValue::Date(d) => cells.push(Cell::Date(d)),
                        udf_call::ExprValue::Timestamp(t) => cells.push(Cell::Timestamp(t)),
                        udf_call::ExprValue::Time(t) => cells.push(Cell::Time(t)),
                        udf_call::ExprValue::TimestampTz(t) => cells.push(Cell::TimestampTz(t)),
                        udf_call::ExprValue::Interval(v) => cells.push(Cell::Interval(v)),
                        // Issue #919・SQL-26（AC2）と Issue #921・SQL-26 の共有
                        // 契約: NULL は `Cell::Null` へ写像する。
                        udf_call::ExprValue::Null => cells.push(Cell::Null),
                        // jsonb パス演算子 `->`／`#>` の結果（Issue #1596・TABLE-25）。
                        // jsonb 列の直接投影と同じ `Cell::Json`（text 形式で OID 3802）。
                        udf_call::ExprValue::Json(j) => cells.push(Cell::Json(try_clone_text(&j)?)),
                        // `json`（原文保存）式の結果（Issue #2180）。`json` 列の直接投影と同じ
                        // `Cell::Json`（結果列型が `Json` のため text 形式で OID 114）。
                        udf_call::ExprValue::JsonText(j) => {
                            cells.push(Cell::Json(try_clone_text(&j)?))
                        }
                        // `CAST(.. AS numeric)` の結果（Issue #1591）。`Cell::Numeric` は列直接投影と共通。
                        udf_call::ExprValue::Numeric(d) => cells.push(Cell::Numeric(d)),
                        // `CAST` の結果（Issue #1592）。列直接投影と同じセルへ写す。
                        udf_call::ExprValue::Uuid(u) => cells.push(Cell::Uuid(u)),
                        udf_call::ExprValue::Bytes(b) => cells.push(Cell::Bytes(b.into_owned())),
                        udf_call::ExprValue::Array(a) => cells.push(Cell::Array(a)),
                        // `binary_quantize` の結果（Issue #2023）。バイト予算は上の
                        // `estimated_cell_bytes` が計上済み。
                        udf_call::ExprValue::Bit(b) => cells.push(Cell::Bit(b)),
                    }
                }
            }
        }
        // 採番方式の表（TABLE-23・Issue #2199）は kNN 経路でも内部 rowid を応答へ出さない
        // （通常走査・RETURNING と同じ契約）。再取得・式評価には上で確定した生の `id` を使う。
        rows.push(ResultRow {
            id: crate::sql::scan::response_row_id(schema, id),
            score,
            cells,
        });
    }
    Ok(rows)
}

/// **ベンチ計測専用**（非既定 feature `bench-internals`。Issue #660・PR #668
/// codex-review 指摘対応）。[`project_rows`] のうち `ProjectedColumn::Id` のみを
/// 対象とした投影経路——スロット番号から行 `id` への解決・[`ResultRow`]／
/// [`Cell`] の構築——を、`RlsSafetyNet::apply` 通過後の hits に対して
/// 単体で再現する。`crates/engine/benches/hybrid_profile_bench.rs` の S8
/// 計測（`SELECT id ... LIMIT k` 相当のハイブリッドクエリの末尾処理）が、
/// `RlsSafetyNet::apply`（Top-k のみ）だけでなく本来の投影コストも含められる
/// ようにするための限定公開で、`execute_statement` からは呼ばれない
/// （production 経路は引き続き [`project_rows`] のみを通る）。
///
/// スカラー列投影・`Computed` 列は対象外（本ベンチが計測する SQL は
/// `SELECT id` 固定のため、[`project_rows`] のうち該当分岐のみを複製する）。
#[cfg(feature = "bench-internals")]
pub fn project_id_only_rows(
    verified: RlsVerifiedHits,
    arena: &VectorArena,
) -> Result<Vec<ResultRow>, SqlSurfaceError> {
    let hits = verified.into_hits();
    let mut rows = Vec::with_capacity(hits.len());
    for (slot_id, score) in hits {
        // [`project_rows`] と同じ「hits の第 1 要素はアリーナのスロット番号」
        // 契約（モジュールドキュメント参照）。範囲外は fail-closed に拒否する。
        let slot = usize::try_from(slot_id).map_err(|_| SqlSurfaceError::Internal {
            detail: "candidate slot index out of range".to_string(),
        })?;
        let id =
            hit_id_for_response(
                arena
                    .row_id(slot)
                    .ok_or_else(|| SqlSurfaceError::Internal {
                        detail: "candidate arena index out of range".to_string(),
                    })?,
            );
        rows.push(ResultRow {
            id,
            score,
            cells: vec![Cell::Integer(id)],
        });
    }
    Ok(rows)
}

/// [`crate::sql::parser::BoundInsert`] を実行する（SQL-10、TASK-80。TASK-186・
/// NOSQL-6 の前提として Issue #730 で公開 API へ昇格。`BoundScan`／`BoundAggregate`
/// と同じ「同作法」で `execute_scan`／`execute_aggregate` に続く）。`core.rs::
/// EngineCore::execute_insert_sql` からもクレート外からも呼べる（`execute_statement`
/// と対称の役割）。
///
/// **公開してよい根拠**（ファイル形 [`execute_file_insert`] が `pub(crate)` に
/// 閉じられている〔codex-review P1 指摘・PR #221〕のとの対比）: `operation_id`
/// 必須化ガード（TASK-92・RECOVER-1）は本関数の**内部**で
/// `ledger_mode.resolve(bound.operation_id.as_ref())` として適用される
/// （呼び出し元の `sql::allowlist::validate_insert` に依存しない。下記
/// ドキュメント参照）。`execute_file_insert` はこのガードを関数外
/// （`sql::allowlist::validate_insert`）に依存する設計のため `pub(crate)` の
/// まま維持する（`BoundFileInsert` を直接構築してガードを迂回できてしまうため。
/// 対象外）。可視性は常に `Visibility::Private` に固定し、テナントは
/// `ctx.tenant_id()` からのみ導出される（`BoundInsert` にテナント・可視性
/// フィールドは存在しない）。重複検出は呼び出し元テナントの名前空間内に閉じる
/// （TABLE-12・RLS-9。存在オラクルにならない）。`ledger_mode` に
/// [`crate::recovery::required_op_id::LedgerMode::CompareOnlyWithoutLedger`]
/// を渡す構成は本 Issue で新規に開いたバイパスではない
/// （`core.rs::EngineCore::with_ledger_mode` で既にクレート外から選択可能）。
/// `batch_limits.rs`（INDEX-4）のバッチ上限は本関数（単行 API）では適用しない
/// （上限判定は呼び出し元の責務）。
///
/// 行の書き込みはガードなし実体 [`crate::tenant::insert_typed_row_unchecked`]（`pub(crate)`）
/// へ委譲する（TASK-95・TABLE-12・RLS-9）。ガード（`operation_id` 必須化）は
/// `crate::tenant::insert_typed_row` のような呼び出し先ではなく本関数自身が
/// `ledger_mode.resolve(..)` で適用する（下記ドキュメント参照。TASK-92・
/// RECOVER-1・codex-review P1 指摘・PR #217）ため、ガード付き公開版
/// `crate::tenant::insert_typed_row` は経由しない。SQL 表層経由（`core.rs`）
/// では `sql::allowlist::validate_insert` の事前検査が同じ判定を本関数の
/// 呼び出し前に重ねて行うため、本関数内の判定は SQL 表層にとっては冗長な
/// 多層防御になるが、engine クレート外の呼び出し元（Issue #730）にとっては
/// これが**唯一**のガードである。`catalog.rs` の生の挿入 API は `pub(crate)` かつ
/// テナント名前空間の指定を呼び出し元任せにするため、SQL 表層からは使わない
/// （ガードを迂回できる書き込み入口を増やさない。security.md P0）。テナントは
/// `ctx.tenant_id()` からサーバー側で導出され（クライアントが列リストへテナント
/// 相当の値を指定しても無視される）、可視性は常に `Visibility::Private` に固定する
/// （`PolicyContext::is_visible` は `Public` 行を他テナントへも可視とするため、
/// 既定 `Public` は越境露出になる。fail-closed に `Private` を採用する）。
///
/// 単一の write トランザクションで完結し、既存 `id` への黙った上書きは行わない。
/// 重複検出のスコープは**呼び出し元テナントの名前空間内**に閉じる（行ストアの物理
/// キーが `(tenant_id, id)` であるため。TABLE-12・RLS-9）。したがって:
///
/// - 同一テナント内の `id` 重複は [`SqlSurfaceError::IdConflict`]（`23505`）
/// - 同一 `(tenant_id, table, operation_id)` への 2 回目以降の書き込みは
///   [`SqlSurfaceError::DuplicateOperationId`]（`23505`。TASK-94・対象ビヘイビア:
///   RECOVER-3）。台帳追記が行書き込みより先に同一 write トランザクション内で行われる
///   ため（`tenant.rs` モジュールドキュメント参照）、同一文の再送はこちらが先に検出する
/// - 他テナントが同じ `id`／`operation_id` を保持していても本経路は成功する
///   （応答・実行経路のいずれも他テナントの存在で分岐しないため、存在オラクルに
///   ならない）
///
/// `23505` は行キー `(tenant_id, id)` の衝突と `operation_id` の重複という 2 つの
/// 別原因を共有し、`code` ラベルで区別する（`error_format.rs` の
/// `ErrorClass::UniqueViolation`・`ErrorClass::DuplicateOperationId` 参照）。
/// 内容不一致検出（同一 `operation_id`・異なる内容）は TASK-101、対象ビヘイビア:
/// RECOVER-10 の管轄で未提供。
///
/// `ledger_mode` は呼び出し元が保持する構成をそのまま受け取り、
/// `ledger_mode.resolve(bound.operation_id.as_ref())` で
/// [`crate::recovery::ledger::LedgerWrite`] へ変換したうえで
/// [`crate::tenant::insert_typed_row_unchecked`] へ渡す（TASK-93、対象ビヘイビア:
/// RECOVER-2。台帳への追記が行書き込みと同一 write トランザクションで行われる点は
/// `tenant.rs` モジュールドキュメント参照）。この `resolve` 呼び出しが
/// `bound.operation_id` の必須化（TASK-92・RECOVER-1）そのものであり、
/// `LedgerMode::Ledgered`（`--require-operation-id`）で `None` を渡すと `resolve` が `Err` を返し
/// [`SqlSurfaceError::MissingOperationId`]（`23502`）へ写像される——SQL 表層
/// 経由（`core.rs`）では `sql::allowlist::validate_insert` の事前検査が同じ
/// 判定を本関数の呼び出し前に既に行っているため通常は到達しないが、
/// engine クレート外の呼び出し元（Issue #730）にとってはこの経路が
/// **唯一到達可能な** fail-closed ガードである（`execute_insert_rejects_
/// missing_operation_id_under_ledgered` で固定）。
/// `LedgerMode::CompareOnlyWithoutLedger` では `None` でも `resolve` は
/// `LedgerWrite::Disabled` を返して成功し、台帳へは触れない。
pub fn execute_insert(
    storage: &crate::storage::Storage,
    ctx: &PolicyContext,
    bound: &crate::sql::parser::BoundInsert,
    ledger_mode: crate::recovery::required_op_id::LedgerMode,
) -> Result<InsertOutcome, SqlSurfaceError> {
    execute_insert_with_schema(storage, ctx, bound, ledger_mode, None)
}

/// [`execute_insert`] の実体（`pub(crate)`）。`expected_schema` を追加で受け取る点
/// のみが異なる（codex-review P1 指摘・PR #823）。[`execute_insert`] 自身は
/// Issue #730 で公開 API へ昇格済みのため、シグネチャ変更（`check_core_api.sh`
/// スナップショット更新）を避けてこの内部版へ切り出した。呼び出し元は
/// [`execute_insert`]（`None` を渡す既存動作）と、`Some(&schema)` を渡す
/// [`execute_insert_batch_with_schema`]（`bounds.len() == 1` の委譲先）・
/// `core::EngineCore::execute_bound_insert_in_session`（束縛時スキーマと
/// write トランザクション内で再取得したスキーマの不一致検査。詳細は
/// `tenant::insert_typed_row_unchecked` のドキュメント参照）。
pub(crate) fn execute_insert_with_schema(
    storage: &crate::storage::Storage,
    ctx: &PolicyContext,
    bound: &crate::sql::parser::BoundInsert,
    ledger_mode: crate::recovery::required_op_id::LedgerMode,
    expected_schema: Option<&crate::catalog::TableSchema>,
) -> Result<InsertOutcome, SqlSurfaceError> {
    execute_insert_with_schema_in(
        crate::tenant::WriteTarget::Autocommit(storage),
        ctx,
        bound,
        ledger_mode,
        expected_schema,
        None,
    )
}

/// [`execute_insert_with_schema`] の本体（明示トランザクション対応版。SQL-31・
/// TASK-221）。`target` が `InTxn` の場合は呼び出し元（`sql::transaction`）が
/// 保持する共有 `redb::WriteTransaction` へ書き込み、commit は行わない
/// （`COMMIT`/`ROLLBACK` 文が一括で行う）。`Autocommit` 経路は
/// [`execute_insert_with_schema`] とビット同一の挙動を保つ。
pub(crate) fn execute_insert_with_schema_in(
    target: crate::tenant::WriteTarget<'_>,
    ctx: &PolicyContext,
    bound: &crate::sql::parser::BoundInsert,
    ledger_mode: crate::recovery::required_op_id::LedgerMode,
    expected_schema: Option<&crate::catalog::TableSchema>,
    triggers: Option<&crate::trigger::TriggerRuntime>,
) -> Result<InsertOutcome, SqlSurfaceError> {
    execute_insert_with_schema_in_projecting(
        target,
        ctx,
        bound,
        ledger_mode,
        expected_schema,
        triggers,
        None,
    )
    .map(|(outcome, _)| outcome)
}

/// [`execute_insert_with_schema_in`] の `RETURNING` 投影つき本体（Issue #3192）。`project` は INSERT トリガ
/// 経路が書いた行の最終 NEW を commit 前に受け取る。戻りの `bool` は、その経路を通ったか
/// （[`crate::tenant::InsertWriteReport::trigger_path`]）。偽なら `project` は呼ばれていない。
pub(crate) fn execute_insert_with_schema_in_projecting(
    target: crate::tenant::WriteTarget<'_>,
    ctx: &PolicyContext,
    bound: &crate::sql::parser::BoundInsert,
    ledger_mode: crate::recovery::required_op_id::LedgerMode,
    expected_schema: Option<&crate::catalog::TableSchema>,
    triggers: Option<&crate::trigger::TriggerRuntime>,
    project: Option<&mut crate::tenant::ReturningProjectFn<'_>>,
) -> Result<(InsertOutcome, bool), SqlSurfaceError> {
    use crate::storage::Visibility;

    let ledger_write = ledger_mode
        .resolve(bound.operation_id.as_ref())
        .map_err(|_| SqlSurfaceError::MissingOperationId)?;

    let report = crate::tenant::insert_typed_row_unchecked(
        target,
        &bound.table,
        ctx,
        bound.id,
        Visibility::Private,
        &bound.values,
        ledger_write,
        expected_schema,
        &bound.volatile_default_columns,
        bound.id_omitted,
        triggers,
        project,
    )
    .map_err(map_insert_write_error)?;

    Ok((
        InsertOutcome {
            rows_affected: report.rows_written,
            incremental: None,
        },
        report.trigger_path,
    ))
}

/// SQL 表層 `TRUNCATE [TABLE] [ONLY] <table> [*] [, ...] USING OPERATION_ID '<id>'`（複数テーブルは SQL-48 (4)、Issue #1643）
/// （SQL-22、TASK-193）の実行入口。`validated`（`sql::allowlist::validate_truncate`
/// 済み構造）の `operation_id` を `ledger_mode` で台帳書き込み指示へ解決してから
/// [`crate::tenant::truncate_tables_unchecked`] へ委譲する（[`execute_insert`] と
/// 同じ設計）。
///
/// `LedgerMode::Ledgered`（`--require-operation-id`）で `operation_id` が `None` の場合は
/// `resolve` が
/// `Err` を返し [`SqlSurfaceError::MissingOperationId`]（`23502`）へ写像される——
/// SQL 表層経由（`core.rs`）では `sql::allowlist::validate_truncate` の事前検査が
/// 同じ判定を本関数の呼び出し前に既に行っているため通常は到達しないが、
/// `execute_insert` と同じく本関数単体でも fail-closed を保つ。
pub fn execute_truncate(
    storage: &crate::storage::Storage,
    ctx: &PolicyContext,
    validated: &crate::sql::allowlist::ValidatedTruncate,
    ledger_mode: crate::recovery::required_op_id::LedgerMode,
) -> Result<TruncateOutcome, SqlSurfaceError> {
    execute_truncate_in(
        crate::tenant::WriteTarget::Autocommit(storage),
        ctx,
        validated,
        ledger_mode,
        // 公開入口はトリガの通過証を持たない（TRUNCATE トリガがあれば `0A000`。Issue #1726）。
        None,
        // 主体を持たない Rust API は権限を再判定しない（セッション経由の入口が構文段で判定する）。
        None,
    )
}

/// [`execute_truncate`] の本体（明示トランザクション対応版。SQL-31・TASK-221。
/// [`execute_insert_with_schema_in`] と同じ設計）。
pub(crate) fn execute_truncate_in(
    target: crate::tenant::WriteTarget<'_>,
    ctx: &PolicyContext,
    validated: &crate::sql::allowlist::ValidatedTruncate,
    ledger_mode: crate::recovery::required_op_id::LedgerMode,
    triggers: Option<&crate::trigger::TriggerRuntime>,
    privilege_recheck: Option<&crate::sql::privilege_gate::write::RelationPrivilegeRecheck>,
) -> Result<TruncateOutcome, SqlSurfaceError> {
    let ledger_write = ledger_mode
        .resolve(validated.operation_id.as_ref())
        .map_err(|_| SqlSurfaceError::MissingOperationId)?;

    let cascaded = crate::tenant::truncate_tables_unchecked(
        target,
        &validated.table_names,
        validated.behavior,
        validated.restart_identity,
        ctx,
        ledger_write,
        triggers,
        privilege_recheck,
    )
    .map_err(map_insert_write_error)?;

    Ok(TruncateOutcome { cascaded })
}

/// SQL 表層 `DELETE FROM <table> WHERE id = <n> USING OPERATION_ID '<id>'`
/// （SQL-18、TASK-191、#867）の実行入口。`bound`（`sql::parser::bind_delete`
/// 束縛済み）の `operation_id` を `ledger_mode` で台帳書き込み指示へ解決してから
/// [`crate::tenant::delete_row_ledgered_unchecked`] へ委譲する（[`execute_insert`]・
/// [`execute_truncate`] と同じ設計）。
///
/// **0 行成功への写像（RLS-9・RLS-10）**: `delete_row_ledgered_unchecked` は
/// 「対象行が不存在」と「対象行が存在するが他テナント所有または自テナント所有だが
/// 不可視（Issue #1253）」を区別せず
/// [`crate::tenant::DeleteRowOutcome::NotFound`] を返す契約（`tenant.rs`
/// ドキュメント参照）。本関数はこれを `Ok(DeleteOutcome { rows_affected: 0 })`
/// へ写像する。他テナント保持 id・未存在 id のいずれでも成否・件数・
/// `wire_code`・文言・副作用が完全に同一になるため、これらのケースを応答から
/// 区別できない。
///
/// **台帳記録（`NotFound` を含む。codex-review P1 指摘・PR #983 対応）**:
/// `delete_row_ledgered_unchecked` は `NotFound` の場合でも台帳への tentative
/// 追記を同一トランザクションで commit する（テーブル世代は進行させない）。
/// これにより、0 行成功として応答した `operation_id` を後から実在する `id`
/// （新規 INSERT 後）へ再送しても、台帳照合（TASK-101・RECOVER-10）が
/// `DuplicateOperationId`（`23505`）／`OperationIdContentMismatch`（`22023`）
/// のいずれかとして検出し、意図しない実削除を防ぐ（`docs/design/
/// sql-delete-single-row.md` 参照。旧実装は `delete_row_unchecked` を流用し
/// `NotFound` で台帳を commit しなかったため、この再送安全性違反があった）。
///
/// `LedgerMode::Ledgered`（`--require-operation-id`）で `operation_id` が `None` の場合は
/// `resolve` が
/// `Err` を返し [`SqlSurfaceError::MissingOperationId`]（`23502`）へ写像される——
/// SQL 表層経由（`core.rs`）では `sql::allowlist::validate_delete` の事前検査が
/// 同じ判定を本関数の呼び出し前に既に行っているため通常は到達しないが、
/// `execute_insert`／`execute_truncate` と同じく本関数単体でも fail-closed を保つ。
pub fn execute_delete(
    storage: &crate::storage::Storage,
    ctx: &PolicyContext,
    bound: &crate::sql::parser::BoundDelete,
    ledger_mode: crate::recovery::required_op_id::LedgerMode,
) -> Result<DeleteOutcome, SqlSurfaceError> {
    execute_delete_in(
        crate::tenant::WriteTarget::Autocommit(storage),
        ctx,
        bound,
        ledger_mode,
        None,
    )
}

/// [`execute_delete`] の本体（明示トランザクション対応版。SQL-31・TASK-221、Issue #1179）。
/// `target` が `InTxn` の場合は呼び出し元（`core::EngineCore::execute_in_active_txn`）が
/// 保持する共有 `redb::WriteTransaction` へ書き込み、commit は行わない
/// （`COMMIT`／`ROLLBACK` 文が一括で行う）。`Autocommit` は [`execute_delete`] と
/// ビット同一の挙動を保つ。
pub(crate) fn execute_delete_in(
    target: crate::tenant::WriteTarget<'_>,
    ctx: &PolicyContext,
    bound: &crate::sql::parser::BoundDelete,
    ledger_mode: crate::recovery::required_op_id::LedgerMode,
    // DELETE トリガの通過証（Issue #1725）。`None` では該当トリガがあれば `0A000`。
    triggers: Option<&crate::trigger::TriggerRuntime>,
) -> Result<DeleteOutcome, SqlSurfaceError> {
    let ledger_write = ledger_mode
        .resolve(bound.operation_id.as_ref())
        .map_err(|_| SqlSurfaceError::MissingOperationId)?;

    match crate::tenant::delete_row_ledgered_with_triggers(
        target,
        &bound.table,
        ctx,
        bound.id,
        ledger_write,
        triggers,
    ) {
        Ok(crate::tenant::DeleteRowOutcome::Deleted) => Ok(DeleteOutcome { rows_affected: 1 }),
        Ok(crate::tenant::DeleteRowOutcome::NotFound) => Ok(DeleteOutcome { rows_affected: 0 }),
        Err(e) => Err(map_write_error(e, "delete")),
    }
}

/// 採番方式の表（TABLE-23・Issue #2199）では内部 rowid を応答 `id` へ出さないため `0` に置換する
/// （従来方式の表はそのまま返す）。RETURNING の行投影に使う。
fn mask_returning_row_id(schema: &crate::catalog::TableSchema, mut row: ResultRow) -> ResultRow {
    if schema.is_allocated() {
        row.id = 0;
    }
    row
}

/// `RETURNING` 付き DML 全経路（単一行 `DELETE`／`UPDATE`・述語形 `DELETE`／
/// `UPDATE`・UPSERT。Issue #873・#1182）が共有する投影コールバックの生成器。
/// `tenant.rs` の各 `*_capturing_*` 関数が write トランザクション内・commit 前に
/// 行ごとに呼ぶ `project` の実体で、第 2 の投影実装を作らない
/// （[`crate::sql::returning::project_row`] を再利用）。
///
/// - RLS 再判定（多層防御）: `ctx.is_visible(row_tenant, row_visibility)` を
///   再適用する。新規挿入行（`CapturedRowOrigin::Inserted`）が不可視なら `XX000`
///   で write を中止し（fail-closed）、更新・削除行は #1253／#1254 まで従来どおり
///   結果へ積まない（`rows_affected` は `tenant` 層の実変更行数から決まる）。
/// - `budget` は文全体で共有し、全行の累計で `MAX_RETURNING_RESULT_BYTES` を
///   適用する（`PayloadTooLarge` は `ReturningProjectionTooLarge`〔`54000`〕、
///   その他は `ReturningProjectionFailed`〔`XX000`〕へ写像し、いずれも
///   `write_txn` の abort を伴う）。
/// - 行バッファの拡張は `try_reserve` で OOM を `Err` 化する。
fn returning_collector<'a>(
    ctx: &'a PolicyContext,
    returning: &'a [crate::sql::parser::ProjectedColumn],
    schema: &TableSchema,
    mask_row_id: bool,
    budget: &'a mut usize,
    rows: &'a mut Vec<ResultRow>,
) -> impl FnMut(&crate::tenant::CapturedRow) -> Result<(), crate::tenant::TenantWriteError> + 'a {
    // 式項目は文ごとに 1 回だけコンパイルし、行ごとには評価スタックを使い回す（Issue #3249）。
    let mut projector = crate::sql::returning::ReturningProjector::new(returning, schema);
    move |row: &crate::tenant::CapturedRow| {
        if !ctx.is_visible(&row.tenant_id, row.visibility) {
            // 新規挿入行は不可視なら `XX000` で書き込みを中止する（fail-closed。
            // 黙って落とすと影響行数と返却行数がずれる）。更新・削除行は対象選定を
            // 可視集合へ揃える #1253／#1254 まで従来どおり返却から除外する。
            if row.origin == crate::tenant::CapturedRowOrigin::Inserted {
                return Err(crate::tenant::TenantWriteError::ReturningProjectionFailed(
                    "RETURNING row is not visible under the policy context".to_string(),
                ));
            }
            return Ok(());
        }
        match projector.project_row(row.id, &row.values, budget) {
            Ok(mut result_row) => {
                // 採番方式の表は内部 rowid を応答へ出さない（TABLE-23・Issue #2199）。
                if mask_row_id {
                    result_row.id = 0;
                }
                rows.try_reserve(1).map_err(|e| {
                    crate::tenant::TenantWriteError::ReturningProjectionFailed(format!(
                        "failed to reserve RETURNING row buffer: {e}"
                    ))
                })?;
                rows.push(result_row);
                Ok(())
            }
            Err(SqlSurfaceError::PayloadTooLarge { detail }) => {
                Err(crate::tenant::TenantWriteError::ReturningProjectionTooLarge(detail))
            }
            // 内部不整合は従来どおり `XX000`。式の評価エラー（`22012` 等）は元の SQLSTATE のまま
            // 透過する（Issue #3249。同じ式の SELECT と同じ `wire_code`）。
            Err(other @ SqlSurfaceError::Internal { .. }) => Err(
                crate::tenant::TenantWriteError::ReturningProjectionFailed(other.to_string()),
            ),
            Err(other) => Err(crate::tenant::TenantWriteError::ReturningExpressionFailed(
                other,
            )),
        }
    }
}

/// `RETURNING` 句（Issue #873・SQL-21）付き単一行 `DELETE`（SQL-18・TASK-191。
/// 述語形 `DELETE` の `RETURNING` は Issue #1182 で
/// [`execute_predicate_delete_returning`] へ結線済み）の実行入口。[`execute_delete`] と同じ
/// `tenant::delete_row_ledgered_capturing_unchecked` を `capture: Some(schema)`
/// で呼び、削除**前**の行内容を `crate::tenant::CapturedRow`（クレート内部型）
/// として捕捉する。
///
/// **RLS 再判定（多層防御）**: 捕捉行は書き込み経路（テナント名前空間キー
/// `(tenant_id, id)`・TABLE-12）由来のため通常は `ctx` から可視だが、
/// `ctx.is_visible(row_tenant, row_visibility)`（RLS-7・RLS-8 と同じ判定）を
/// 再適用し、不可視の場合は `result.rows` を空にする——`rows_affected` は
/// 実際に削除した件数のまま変えない（[`ReturningOutcome`] のドキュメント
/// 参照）。`schema` は呼び出し元が束縛した時点のスキーマで、`tenant.rs` の
/// TOCTOU 対策（束縛後・削除実行前のスキーマ変更検出）に使われる。
///
/// **投影は commit 前・同一トランザクション内で行う（codex-review P1 指摘・
/// PR #991 対応）**: [`execute_insert_returning`] は書き込み予定値
/// （`bounds[*].values`）が呼び出し前から既知なので `column_meta`・
/// `project_row` を書き込みより先に呼べるが、DELETE の場合は捕捉行の実体
/// （`CapturedRow::values`）が `tenant::delete_row_ledgered_capturing_unchecked`
/// の write トランザクション内でしか得られない。そこで `project_row`
/// （文字列・ベクトルの `try_reserve_exact` 失敗や結果容量超過で失敗しうる）
/// は `project` コールバックとして渡し、`tenant::delete_row_impl` に
/// **commit の前**に呼ばせる（`tenant.rs` の `project` ドキュメント参照）。
/// これにより、投影の失敗は `write_txn` の abort（行削除・台帳追記ともに
/// 破棄）を伴うため、「DELETE は失敗応答なのに行は既に永続化されている」と
/// いう commit 成功境界違反が起きない——旧実装は commit 後に `project_row` を
/// 呼んでいたため、この違反が起こり得た。`column_meta` 自体は `projection`・
/// `schema` のみに依存する純粋な計算（redb I/O を伴わない）であり、書き込み
/// より前に呼んでも同じ理由で安全なため従来どおり先に呼ぶ。
pub fn execute_delete_returning(
    storage: &crate::storage::Storage,
    ctx: &PolicyContext,
    bound: &crate::sql::parser::BoundDelete,
    ledger_mode: crate::recovery::required_op_id::LedgerMode,
    returning: &[crate::sql::parser::ProjectedColumn],
    schema: &TableSchema,
) -> Result<ReturningOutcome, SqlSurfaceError> {
    execute_delete_returning_in(
        crate::tenant::WriteTarget::Autocommit(storage),
        ctx,
        bound,
        ledger_mode,
        returning,
        schema,
        None,
    )
}

/// [`execute_delete_returning`] の本体（明示トランザクション対応版。SQL-31・TASK-221、Issue #1179）。
/// `target` が `InTxn` の場合は呼び出し元（`core::EngineCore::execute_in_active_txn`）が
/// 保持する共有 `redb::WriteTransaction` へ書き込み、commit は行わない
/// （`COMMIT`／`ROLLBACK` 文が一括で行う）。`Autocommit` は [`execute_delete_returning`] と
/// ビット同一の挙動を保つ。
pub(crate) fn execute_delete_returning_in(
    target: crate::tenant::WriteTarget<'_>,
    ctx: &PolicyContext,
    bound: &crate::sql::parser::BoundDelete,
    ledger_mode: crate::recovery::required_op_id::LedgerMode,
    returning: &[crate::sql::parser::ProjectedColumn],
    schema: &TableSchema,
    // トリガの通過証（Issue #3192）。`RETURNING` 付きでも該当トリガを発火する。公開の非セッション入口は `None`。
    triggers: Option<&crate::trigger::TriggerRuntime>,
) -> Result<ReturningOutcome, SqlSurfaceError> {
    let ledger_write = ledger_mode
        .resolve(bound.operation_id.as_ref())
        .map_err(|_| SqlSurfaceError::MissingOperationId)?;

    let columns = crate::sql::returning::column_meta(returning, schema)?;

    // `project` コールバック（`tenant::delete_row_impl` が commit 前に呼ぶ）の
    // 結果は共有コレクタ（[`returning_collector`]）が `rows` へ積む。
    let mut rows: Vec<ResultRow> = Vec::new();
    let mut budget = 0usize;
    let mut project = returning_collector(
        ctx,
        returning,
        schema,
        schema.is_allocated(),
        &mut budget,
        &mut rows,
    );

    let (outcome, _captured) = crate::tenant::delete_row_ledgered_capturing_unchecked(
        target,
        &bound.table,
        ctx,
        bound.id,
        ledger_write,
        Some(schema),
        Some(&mut project),
        triggers,
    )
    // [`execute_delete`]（RETURNING なし）と同じ `"delete"` 語彙で写像する
    // （Cursor Bugbot Low 指摘・PR #991）。本関数は DELETE の実行であり、
    // `map_insert_write_error`（固定文言 `"insert"`）を使うと束縛後のスキーマ
    // 変更・捕捉行デコード失敗・ストレージエラー等の一般的な書き込み失敗で
    // 「insert rejected」という誤った操作名がクライアントへ返っていた。
    .map_err(|e| map_write_error(e, "delete"))?;

    let rows_affected = match outcome {
        crate::tenant::DeleteRowOutcome::Deleted => 1,
        crate::tenant::DeleteRowOutcome::NotFound => 0,
    };

    drop(project);
    Ok(ReturningOutcome {
        command: crate::sql::returning::DmlCommand::Delete,
        rows_affected,
        result: QueryResult { columns, rows },
    })
}

/// SQL 表層 `UPDATE <table> SET <col> = <lit>[, ...] WHERE id = <n>
/// USING OPERATION_ID '<id>'`（SQL-17、TASK-191。Issue #865）の実行入口。
/// `bound`（`sql::parser::bind_update` 済み）の `operation_id` を `ledger_mode` で
/// 台帳書き込み指示へ解決してから [`crate::tenant::update_row_columns_unchecked`]
/// へ委譲する（[`execute_truncate`] と同じ設計）。
///
/// `LedgerMode::Ledgered`（`--require-operation-id`）で `operation_id` が `None` の場合は
/// `resolve` が
/// `Err` を返し [`SqlSurfaceError::MissingOperationId`]（`23502`）へ写像される——
/// SQL 表層経由（`core.rs`）では `sql::allowlist::validate_update` の事前検査が
/// 同じ判定を本関数の呼び出し前に既に行っているため通常は到達しないが、
/// `execute_insert`／`execute_truncate` と同じく本関数単体でも fail-closed を保つ。
///
/// 本関数は束縛時のスキーマ（`expected_schema`）を持たないため、SET 右辺に式
/// （[`crate::sql::parser::BoundUpdate::set_exprs`]。Issue #1544・SQL-45 のポインタ）を含む `bound` は
/// 列 index の対応を確認できず `XX000` で拒否する（fail-closed）。式付き UPDATE は
/// `core::EngineCore` の SQL 入口（束縛時のスキーマを渡す）から実行する。
pub fn execute_update(
    storage: &crate::storage::Storage,
    ctx: &PolicyContext,
    bound: &crate::sql::parser::BoundUpdate,
    ledger_mode: crate::recovery::required_op_id::LedgerMode,
) -> Result<UpdateOutcome, SqlSurfaceError> {
    execute_update_with_schema(storage, ctx, bound, ledger_mode, None)
}

/// [`execute_update`] の実体（`pub(crate)`）。`expected_schema` を追加で受け取る点
/// のみが異なる（`execute_insert_with_schema` と同型。`core.rs::
/// execute_update_form` が `InsertSchemaLookup` でキャッシュ済みのスキーマを渡す
/// 経路として使う）。
pub(crate) fn execute_update_with_schema(
    storage: &crate::storage::Storage,
    ctx: &PolicyContext,
    bound: &crate::sql::parser::BoundUpdate,
    ledger_mode: crate::recovery::required_op_id::LedgerMode,
    expected_schema: Option<&crate::catalog::TableSchema>,
) -> Result<UpdateOutcome, SqlSurfaceError> {
    execute_update_with_schema_in(
        crate::tenant::WriteTarget::Autocommit(storage),
        ctx,
        bound,
        ledger_mode,
        expected_schema,
        None,
    )
}

/// [`execute_update_with_schema`] の本体（明示トランザクション対応版。SQL-31・TASK-221、Issue #1179）。
/// `target` が `InTxn` の場合は呼び出し元（`core::EngineCore::execute_in_active_txn`）が
/// 保持する共有 `redb::WriteTransaction` へ書き込み、commit は行わない
/// （`COMMIT`／`ROLLBACK` 文が一括で行う）。`Autocommit` は [`execute_update_with_schema`] と
/// ビット同一の挙動を保つ。
pub(crate) fn execute_update_with_schema_in(
    target: crate::tenant::WriteTarget<'_>,
    ctx: &PolicyContext,
    bound: &crate::sql::parser::BoundUpdate,
    ledger_mode: crate::recovery::required_op_id::LedgerMode,
    expected_schema: Option<&crate::catalog::TableSchema>,
    // UPDATE トリガの通過証（Issue #1725）。`None` では該当トリガがあれば `0A000`。
    triggers: Option<&crate::trigger::TriggerRuntime>,
) -> Result<UpdateOutcome, SqlSurfaceError> {
    let ledger_write = ledger_mode
        .resolve(bound.operation_id.as_ref())
        .map_err(|_| SqlSurfaceError::MissingOperationId)?;

    let rows_affected = crate::tenant::update_row_columns_with_triggers(
        target,
        &bound.table,
        ctx,
        bound.id,
        &bound.assignments,
        &bound.set_exprs,
        ledger_write,
        expected_schema,
        triggers,
    )
    .map_err(|e| map_write_error(e, "update"))?;

    Ok(UpdateOutcome {
        rows_affected: rows_affected as u64,
    })
}

/// `RETURNING` 句（Issue #1182・SQL-21）付き単一行 `UPDATE`
/// （SQL-17・TASK-191。`EngineCore::execute_sql_in_session` の `UPDATE` 分岐）
/// の実行入口。[`execute_update_with_schema`] と同じ台帳・スキーマ照合契約で
/// `tenant::update_row_columns_capturing_unchecked` を呼び、**更新後**の行内容を
/// commit 前・同一トランザクション内で投影する（[`execute_delete_returning`] と
/// 同じ commit 成功境界。`column_meta` は純粋計算のため書き込み前に呼ぶ）。
///
/// 対象行が他テナント・不存在・RLS 不可視のいずれでも `rows_affected: 0`・
/// 空の結果行で、応答は区別できない（RLS-9・RLS-10）。`schema` は呼び出し元が
/// 束縛した時点のスキーマで、TOCTOU 検出（`expected_schema`）に使う。
pub fn execute_update_returning(
    storage: &crate::storage::Storage,
    ctx: &PolicyContext,
    bound: &crate::sql::parser::BoundUpdate,
    ledger_mode: crate::recovery::required_op_id::LedgerMode,
    returning: &[crate::sql::parser::ProjectedColumn],
    schema: &TableSchema,
) -> Result<ReturningOutcome, SqlSurfaceError> {
    execute_update_returning_in(
        crate::tenant::WriteTarget::Autocommit(storage),
        ctx,
        bound,
        ledger_mode,
        returning,
        schema,
        None,
    )
}

/// [`execute_update_returning`] の本体（明示トランザクション対応版。Issue #1179・#1182）。
/// `target` が `InTxn` の場合の commit 責務は [`execute_update_with_schema_in`] と同じ。
pub(crate) fn execute_update_returning_in(
    target: crate::tenant::WriteTarget<'_>,
    ctx: &PolicyContext,
    bound: &crate::sql::parser::BoundUpdate,
    ledger_mode: crate::recovery::required_op_id::LedgerMode,
    returning: &[crate::sql::parser::ProjectedColumn],
    schema: &TableSchema,
    // トリガの通過証（Issue #3192）。`RETURNING` 付きでも該当トリガを発火する。公開の非セッション入口は `None`。
    triggers: Option<&crate::trigger::TriggerRuntime>,
) -> Result<ReturningOutcome, SqlSurfaceError> {
    let ledger_write = ledger_mode
        .resolve(bound.operation_id.as_ref())
        .map_err(|_| SqlSurfaceError::MissingOperationId)?;

    let columns = crate::sql::returning::column_meta(returning, schema)?;

    let mut rows: Vec<ResultRow> = Vec::new();
    let mut budget = 0usize;
    let mut project = returning_collector(
        ctx,
        returning,
        schema,
        schema.is_allocated(),
        &mut budget,
        &mut rows,
    );
    let rows_affected = crate::tenant::update_row_columns_capturing_unchecked(
        target,
        &bound.table,
        ctx,
        bound.id,
        &bound.assignments,
        &bound.set_exprs,
        ledger_write,
        Some(schema),
        Some(&mut project),
        triggers,
    )
    .map_err(|e| map_write_error(e, "update"))?;

    drop(project);
    Ok(ReturningOutcome {
        command: crate::sql::returning::DmlCommand::Update,
        rows_affected: rows_affected as u64,
        result: QueryResult { columns, rows },
    })
}

/// [`map_write_error`] の `"insert"` 版ラッパー（既存呼び出し元との後方互換用。
/// Issue #865 で `op` パラメータ化した本体へ切り出した。挙動は切り出し前と
/// 完全に同一）。
pub(crate) fn map_insert_write_error(e: crate::tenant::TenantWriteError) -> SqlSurfaceError {
    map_write_error(e, "insert")
}

/// [`execute_insert`]・[`execute_insert_batch`]・[`execute_truncate`]・
/// [`execute_update`]・[`execute_delete`]・述語つき `DELETE`／`UPDATE`
/// 実行結線〔[`execute_predicate_delete`]・[`execute_predicate_update`]。
/// Issue #871〕が共有する `TenantWriteError` → `SqlSurfaceError` の写像本体
/// （Issue #771・TASK-178・NOSQL-6 で切り出し、Issue #865 で `op` を追加
/// パラメータ化した）。`TenantWriteError::Catalog(CatalogError::Invalid(_))` /
/// `TenantWriteError::Storage(StorageError::Codec(_))` アームの detail 文言
/// （`"{op} rejected: invalid row"`）に呼び出し元の操作名を埋め込む点のみが
/// 変更点で、`wire_code` 自体は不変。UPDATE の既存行デコード失敗・列値の不正
/// （TEXT の `MAX_TEXT_FIELD_LEN` 超過等）・DELETE の失敗を「insert が拒否
/// された」という誤った文言でクライアントへ返さないための変更（`client_message()`
/// はこの detail をそのまま含める）。呼び出し元ごとに専用の写像本体は追加しない
/// （`TenantWriteError` の variant 集合は insert／update／truncate／delete で
/// 共通のため）。`execute_truncate` は本 Issue のスコープ外のため引き続き
/// `map_insert_write_error`（固定文言 `"insert"`）を呼んでおり、TRUNCATE 失敗時の
/// detail が `"insert rejected"`／`"insert failed"` になる既存の不整合は本 PR
/// 時点でも未解消のまま残る（新規のリグレッションではない。是正は別 Issue の
/// 担当）。
pub(crate) fn map_write_error(
    e: crate::tenant::TenantWriteError,
    op: &'static str,
) -> SqlSurfaceError {
    use crate::catalog::CatalogError;
    use crate::storage::StorageError;
    use crate::tenant::TenantWriteError;

    match e {
        // 同一テナント内の id 重複（`23505`）。SQL-10 の再送判定が識別できるよう、
        // 値不正（`22000`）へ丸めずに専用の wire_code を維持する。
        TenantWriteError::IdConflict => SqlSurfaceError::IdConflict,
        // UPSERT `DO UPDATE` の衝突先が所有だが不可視（Issue #1254）。`_` 節
        // （`XX000`）へ落とさず `42501` を維持する。
        TenantWriteError::ConflictTargetNotVisible => SqlSurfaceError::ConflictTargetNotVisible,
        // RLS-13（Issue #2277）: 利用者定義ポリシーの `WITH CHECK` 違反。`42501` を維持する。
        TenantWriteError::RowSecurityPolicyViolation {
            table,
            policy,
            using_expression,
        } => SqlSurfaceError::RowSecurityPolicyViolation {
            table,
            policy,
            using_expression,
        },
        TenantWriteError::RowSecurityOffRejected { table } => {
            SqlSurfaceError::RowSecurityOffRejected { table }
        }
        // `PRIMARY KEY`（Issue #903）・UNIQUE 制約（Issue #905。TABLE-16・TASK-204）のテナント内一意性制約
        // 違反。行キー衝突（`IdConflict`）と原因は異なるが `23505` は共有する。
        TenantWriteError::UniqueViolation => SqlSurfaceError::unique_violation(),
        // `CHECK` 制約違反（TABLE-16・TASK-204、Issue #906）を `_` 節（`XX000`）へ
        // 丸めると、クライアントが「内部事象」と「宣言済み制約への違反」を
        // 判別できなくなる。制約名のみを含む固定文言（行の値・テナントは含まない）。
        TenantWriteError::WithCheckOptionViolation => SqlSurfaceError::WithCheckOptionViolation,
        TenantWriteError::CheckViolation { constraint } => {
            SqlSurfaceError::check_violation(constraint)
        }
        // オーナー判断（2026-09-28・Issue #1075、ERR-6・SQL-26・TABLE-16
        // ポインタ）: `XX000` へ丸めず、`CompiledChecks::enforce`（通常の式
        // 評価と共有する `ExprProgram`）が返した `SqlSurfaceError` をそのまま
        // 透過する。`inner` は既に `sql::allowlist::SqlSurfaceError` のため
        // 変換不要（`tenant::TenantWriteError::CheckEvaluationFailed` のドキュ
        // メント参照）。
        TenantWriteError::CheckEvaluationFailed(inner) => inner,
        // 式索引の式の評価エラー（INDEX-10、Issue #1649）も内側の `SqlSurfaceError` を透過する。
        TenantWriteError::IndexExpressionEvaluationFailed(inner) => inner,
        // SET 右辺式の評価エラー（Issue #1544・SQL-45 のポインタ）も内側の
        // `SqlSurfaceError` を透過する（通常の式評価と同じ `wire_code`）。
        TenantWriteError::SetExpressionEvaluationFailed(inner) => inner,
        // RETURNING 式項目の評価エラー（Issue #3249）も内側の `SqlSurfaceError` を透過する。
        TenantWriteError::ReturningExpressionFailed(inner) => inner,
        // `nextval`／`currval` の採番・解決の失敗（`2200H`・`55000`・`22003`・`0A000` 等。
        // TABLE-24・Issue #1690）も内側の `SqlSurfaceError` を透過する。
        TenantWriteError::SequenceEvaluationFailed(inner) => inner,
        // BEFORE ROW INSERT トリガの発火失敗（`0A000`・`42804`・`57014`・関数が返したエラー。
        // TABLE-45・Issue #1723）も内側の `SqlSurfaceError` を透過する。
        TenantWriteError::TriggerFailed(inner) => inner,
        // `FOREIGN KEY` 制約違反（`23503`。TABLE-17・TASK-205、Issue #907）。`_` 節
        // （`XX000`）へ丸めると、クライアントが参照整合性違反をサーバー内部事象と
        // 取り違える。値・参照先の有無の理由を含まない固定文言。
        TenantWriteError::ForeignKeyViolation => SqlSurfaceError::ForeignKeyViolation,
        // `tenant::insert_typed_row_unchecked`／`insert_typed_rows_unchecked`／
        // `update_row_columns_unchecked` 自体は `operation_id` 必須化ガード
        // （`recovery::required_op_id::LedgerMode`）を持たない（`tenant.rs`
        // モジュールドキュメント参照）。本経路（SQL `INSERT`／`UPDATE`・
        // NoSQL `insert` op）ではガードを呼び出し元（[`execute_insert`]・
        // [`execute_insert_batch`]・[`execute_update`]）が書き込みトランザクション
        // 開始前に既に適用済みのため、この写像アームは実際には到達しない。ただし
        // `TenantWriteError` の網羅性を保ち、`23502` を返す正しい写像を明示して
        // おく（TASK-92・対象ビヘイビア: RECOVER-1）。
        TenantWriteError::MissingOperationId => SqlSurfaceError::MissingOperationId,
        // 台帳照合（TASK-101・RECOVER-10）: 同一 operation_id・同一内容の再送は
        // `23505`、内容不一致（v1 レガシーエントリへの再送を含む）は `22023` へ
        // 写像する。`_` 節（`XX000`）へ丸めると、再送検知の応答をクライアントが
        // 判別できなくなる。
        TenantWriteError::DuplicateOperationId => SqlSurfaceError::DuplicateOperationId,
        TenantWriteError::OperationIdContentMismatch => SqlSurfaceError::OperationIdContentMismatch,
        // 明示トランザクション（SQL-31・TASK-221）が `writer_gate` を保持している間、
        // 別セッションの自動コミット INSERT/UPDATE/DELETE/TRUNCATE が待機タイムアウト
        // した（`55P03`）。`_` 節（`XX000`）へ丸めると、クライアントがリトライ可能な
        // ロック競合とサーバー内部エラーを判別できなくなる。`catalog::table_lookup_error`・
        // `tenant::ClassifiedError` と同じ写像先（codex-review 指摘）。
        TenantWriteError::WriteLockTimeout => crate::interrupt::lock_wait_error(),
        // ビュー経由の INSERT（TABLE-43・Issue #1671）で、書き換え後にビュー連鎖・基表スキーマが変わった
        // （通常は core の再試行が吸収する。上限到達時は `CREATE OR REPLACE VIEW` と同じ `55P03`）。
        TenantWriteError::Catalog(CatalogError::ViewDefinitionChanged(_)) => {
            SqlSurfaceError::LockNotAvailable
        }
        // `RETURNING` 句（Issue #873・SQL-21）の捕捉行投影が容量上限超過で失敗した
        // （[`execute_delete_returning`] の `project` コールバック。commit **前**に
        // 検出し `write_txn` を abort させる設計のため、この写像に到達する時点で
        // 削除は永続化されていない）。`_` 節（`XX000`）へ丸めると `54000` を失う。
        TenantWriteError::ReturningProjectionTooLarge(_) => {
            SqlSurfaceError::payload_too_large("RETURNING result exceeds capacity")
        }
        // 述語つき UPDATE/DELETE の候補列挙（`tenant::enumerate_dml_candidates`）が
        // 総走査行数上限（`tenant::MAX_SCANNED_ROWS`）に達した（codex-review P1
        // 指摘・Issue #871）。`_` 節（`XX000`）へ丸めると、一致件数上限超過
        // （`PredicateDmlOutcome::LimitExceeded` 由来の `54000`）と別コードに
        // なってしまい、クライアントが同種の「上限超過」を判別できなくなる。
        TenantWriteError::TooManyRowsScanned { .. } => {
            SqlSurfaceError::payload_too_large("too many rows scanned")
        }
        // `TRUNCATE ... RESTRICT` が指定外の表の FK に参照される表を拒否した（SQL-48 (2)、
        // Issue #1644）。`_` 節（`XX000`）へ丸めず `0A000` を維持する。文言は全テナント共有の
        // カタログ上の表名のみ（行・テナントの情報は含めない）。
        TenantWriteError::TruncateReferencedByForeignKey {
            table,
            referencing_table,
        } => SqlSurfaceError::feature_not_supported(format!(
            "cannot truncate a table referenced in a foreign key constraint: \
             table \"{referencing_table}\" references \"{table}\""
        )),
        // 生成列を持つ表への書き込み（計算点が未結線の経路。TABLE-50・Issue #3327）。`_` 節（`XX000`）へ
        // 丸めず固定文言の `0A000` で返す（表名・テナント・値を含めない）。
        TenantWriteError::GeneratedColumnWriteUnsupported => {
            SqlSurfaceError::feature_not_supported(
                "writes to tables with generated columns are not supported yet",
            )
        }
        // `FOREIGN KEY` の参照アクション（`CASCADE`・`SET NULL`・`SET DEFAULT`。
        // Issue #1076）の連鎖が深さ・行数の上限を超えた。`_` 節（`XX000`）へ丸めると
        // クライアントが上限超過をサーバー内部事象と取り違える。
        TenantWriteError::ReferentialActionLimitExceeded => {
            SqlSurfaceError::payload_too_large("referential action limit exceeded")
        }
        // GIN 相当索引（INDEX-8、Issue #2207）の抽出上限超過。`_` 節（`XX000`）へ丸めず `54000` の
        // 固定文言で返す（テナント・値・件数を含めない）。
        TenantWriteError::GinIndexEntryLimitExceeded => {
            SqlSurfaceError::payload_too_large("gin index entry limit exceeded")
        }
        // 同じく commit 前 abort の内部事象版（型不整合等。untrusted 入力起因では
        // ないため `XX000`。`_` 節と同じ分類だが意図を明示する）。
        TenantWriteError::ReturningProjectionFailed(_) => SqlSurfaceError::Internal {
            detail: "RETURNING projection failed".to_string(),
        },
        TenantWriteError::Catalog(CatalogError::TableNotFound(name)) => {
            SqlSurfaceError::UndefinedTable { name }
        }
        // 省略された非 nullable 列（DEFAULT なし）の `23502`。台帳照合（再送判定）の後に
        // `tenant` が返す（`VolatileColumn::MissingNotNull`。Issue #1629）。列名のみを運ぶ。
        TenantWriteError::Catalog(CatalogError::NotNullConstraintViolation(column)) => {
            SqlSurfaceError::not_null_violation(column)
        }
        // 入力値に起因すると型で確認できるものだけを「受理構文だが値が不正」として
        // `22000` へ丸め込む（`CatalogError::Invalid` は識別子・次元・スキーマ検証の
        // 失敗、`StorageError::Codec` は行エンコード時の不正値）。エラー文言に行内容・
        // 所有テナントは含めない（security.md「エラー・ログ経由で他テナントのデータ・
        // 存在情報を漏らさない」）。`TenantWriteError::LedgerCorrupted`（`op_ledger` の
        // 未知フォーマット・バックエンド障害）はここに含めない: 台帳破損は送信された
        // 行データとは無関係のサーバー内部事象であり、クライアントの行を「不正」と
        // 誤認させると誤った再試行を誘発する（Cursor Bugbot 指摘・PR #226）。下の
        // `_` 節（`XX000`）へ委ねる。
        // 行識別方式が未対応の表（TABLE-23・Issue #2193）は固定文言の `0A000`。入力不正ではない。
        TenantWriteError::Catalog(e) if crate::catalog::is_row_identity_unsupported(&e) => {
            SqlSurfaceError::FeatureNotSupported {
                detail: crate::catalog::ROW_IDENTITY_UNSUPPORTED_MESSAGE.to_string(),
            }
        }
        TenantWriteError::Catalog(CatalogError::Invalid(_))
        | TenantWriteError::Storage(StorageError::Codec(_)) => {
            SqlSurfaceError::invalid_input(format!("{op} rejected: invalid row"))
        }
        // commit 記録の足跡を安全に記録できない書き込み（1 commit あたりの上限超過など。
        // 明示トランザクションの書き込み時直列化検査〔Issue #2404〕）。commit 前の fail-closed の
        // 拒否で、固定文言のみ（テナント ID・表名・件数を含めない）。
        TenantWriteError::Storage(StorageError::CommitFootprintUnrecordable) => {
            SqlSurfaceError::PayloadTooLarge {
                detail: "commit footprint limit exceeded".to_string(),
            }
        }
        // それ以外（redb バックエンド障害・commit 失敗・カタログ破損・認可失敗・
        // 台帳破損等）はサーバー側の内部事象として `XX000` へ写像する
        // （codex-review P0/P1 指摘・PR #189: バックエンド障害を入力不正として返すと
        // 再試行・障害判定を誤らせる。また `TenantWriteError` の `Display`/`Debug` は
        // 原因を秘匿する契約のため、detail には原因を一切展開せず固定文言に留める）。
        _ => SqlSurfaceError::Internal {
            detail: format!("{op} failed"),
        },
    }
}

/// 述語つき `DELETE FROM <table> WHERE ... USING OPERATION_ID '<id>'`
/// （SQL-19・TASK-192、Issue #871）の実行本体。唯一の到達経路は
/// `core.rs::EngineCore` の `DELETE` 分岐（述語形。
/// `EngineCore::execute_predicate_delete_form`）。`pub(crate)`（`execute_file_insert`
/// と同じ理由でクレート外へ公開しない）。
///
/// `content_hash_value` は呼び出し元（`core.rs`）が束縛の直前に
/// `recovery::content_hash::for_delete_where` で 1 回だけ計算した値を渡す
/// （計算位置の詳細は `docs/design/predicate-dml-exec.md` 参照）。`schema` は
/// 呼び出し元が既に取得済みのスキーマ（`bind_predicate_delete` と同一のもの）を
/// 渡し、`tenant::delete_rows_where_unchecked` の `expected_schema` 照合へ
/// 引き継ぐ（並行 `ALTER TABLE` 検知。`upsert_typed_rows_unchecked` と同じ判断）。
///
/// `WHERE` 述語の評価は `sql/scan.rs::execute_scan` の走査ループと同一の意味論
/// （`declarative_filter::matches_all` → 各 `expr_filters` を `ExprProgram::eval`。
/// `dim == 0`（`VECTOR` 列が NULL）の行を式が実際に参照する場合は `eval` 自身が
/// `ExprValue::Null` を返し非該当扱いになる。第 2 の述語評価器を作らない）を、
/// 候補行列挙のクロージャとして `tenant::delete_rows_where_unchecked` へ注入する。
///
/// `max_affected_rows` は呼び出し元（`core.rs::execute_predicate_delete_form`）が
/// `EngineCore::dml_limits.max_affected_rows` から渡す 1 文あたり影響行数上限
/// （Issue #997・オーナー判断の改訂〔2026-09-27〕。`None`＝上限なし・既定。
/// `Some(limit)`＝`wire-server` の `--max-dml-affected-rows` で明示指定した値。
/// プロセス全体で起動時に 1 回だけ設定する契約——`execute_predicate_update` と
/// 同じ上限判定 API [`crate::sql::parser::check_dml_affected_rows_with_limit`]
/// を共有する）。
/// [`execute_predicate_delete`] の本体（明示トランザクション対応版。SQL-31・TASK-221、Issue #1179）。
/// `target` が `InTxn` の場合は呼び出し元（`core::EngineCore::execute_in_active_txn`）が
/// 保持する共有 `redb::WriteTransaction` へ書き込み、commit は行わない
/// （`COMMIT`／`ROLLBACK` 文が一括で行う）。`Autocommit` は [`execute_predicate_delete`] と
/// ビット同一の挙動を保つ。
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_predicate_delete_in(
    target: crate::tenant::WriteTarget<'_>,
    ctx: &PolicyContext,
    bound: &BoundPredicateDelete,
    ledger_mode: crate::recovery::required_op_id::LedgerMode,
    schema: &TableSchema,
    content_hash_value: &crate::recovery::content_hash::ContentHash,
    max_affected_rows: Option<std::num::NonZeroUsize>,
    max_scanned_rows: usize,
    triggers: Option<&crate::trigger::TriggerRuntime>,
) -> Result<DeleteOutcome, SqlSurfaceError> {
    let rows_affected = execute_predicate_delete_inner(
        target,
        ctx,
        bound,
        ledger_mode,
        schema,
        content_hash_value,
        max_affected_rows,
        max_scanned_rows,
        None,
        triggers,
    )?;
    Ok(DeleteOutcome { rows_affected })
}

/// [`execute_predicate_delete`] の `RETURNING` 版（Issue #1182・SQL-21）。
/// 削除**前**の値を候補列挙順（テナント内 `id` 昇順）で結果へ積む。他は
/// [`execute_predicate_delete`] と同一（上限・台帳・エラー写像は
/// [`execute_predicate_delete_inner`] で共有）。`rows_affected` は実際に削除した
/// 件数で、RLS 再判定で除外された行があっても変わらない
/// （[`ReturningOutcome`] 参照）。唯一の到達経路は `core.rs::EngineCore` の
/// `execute_predicate_delete_returning_form`（autocommit のセッション経路と、
/// 明示・暗黙トランザクション内の `WriteTarget::InTxn` 経路。Issue #1272。どちらも
/// 返却行数＝影響行数・可視集合での対象選定・RLS の契約は同一）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_predicate_delete_returning(
    target: crate::tenant::WriteTarget<'_>,
    ctx: &PolicyContext,
    bound: &BoundPredicateDelete,
    ledger_mode: crate::recovery::required_op_id::LedgerMode,
    schema: &TableSchema,
    content_hash_value: &crate::recovery::content_hash::ContentHash,
    max_affected_rows: Option<std::num::NonZeroUsize>,
    max_scanned_rows: usize,
    returning: &[crate::sql::parser::ProjectedColumn],
    // トリガの通過証（Issue #3192）。`RETURNING` 付きでも該当トリガを発火する。公開の非セッション入口は `None`。
    triggers: Option<&crate::trigger::TriggerRuntime>,
) -> Result<ReturningOutcome, SqlSurfaceError> {
    let columns = crate::sql::returning::column_meta(returning, schema)?;
    let mut rows: Vec<ResultRow> = Vec::new();
    let mut budget = 0usize;
    let mut project = returning_collector(
        ctx,
        returning,
        schema,
        schema.is_allocated(),
        &mut budget,
        &mut rows,
    );
    let rows_affected = execute_predicate_delete_inner(
        target,
        ctx,
        bound,
        ledger_mode,
        schema,
        content_hash_value,
        max_affected_rows,
        max_scanned_rows,
        Some(&mut project),
        triggers,
    )?;
    drop(project);
    Ok(ReturningOutcome {
        command: crate::sql::returning::DmlCommand::Delete,
        rows_affected,
        result: QueryResult { columns, rows },
    })
}

/// 述語形 `WHERE` の述語評価クロージャを構築し、`run` へ渡す（述語形
/// `DELETE`／`UPDATE`・`RETURNING` 有無の 4 経路が共有する唯一の実装。
/// `sql/scan.rs::execute_scan` の走査ループと同一の意味論。第 2 の述語評価器を
/// 作らない）。`run` の第 1 引数は候補列挙で embedding を復号する必要があるか
/// （`WHERE` が embedding を参照するか）、第 2 引数が述語。
pub(crate) fn run_where_predicate<R>(
    schema: &TableSchema,
    metadata_filters: &[crate::declarative_filter::MetadataFilter],
    expr_filters: &[udf_call::BoundExpr],
    or_filters: &[crate::sql::where_tree::BoundOrGroup],
    run: impl FnOnce(
        bool,
        &mut dyn FnMut(&crate::tenant::DmlCandidate<'_>) -> Result<bool, SqlSurfaceError>,
    ) -> R,
) -> R {
    let needs_embedding = expr_filters.iter().any(udf_call::references_embedding)
        || or_filters
            .iter()
            .any(crate::sql::where_tree::BoundOrGroup::references_embedding);
    let expr_programs: Vec<crate::sql::expr_program::ExprProgram> = expr_filters
        .iter()
        .map(crate::sql::expr_program::ExprProgram::compile)
        .collect();
    let mut scratch: Vec<crate::sql::expr_program::StackValue> = Vec::new();

    let mut predicate =
        |candidate: &crate::tenant::DmlCandidate<'_>| -> Result<bool, SqlSurfaceError> {
            let scanned = row_codec::scan_scalar_columns(schema, candidate.metadata)?;
            if !declarative_filter::matches_all(metadata_filters, &scanned) {
                return Ok(false);
            }
            // Issue #919・SQL-26: マスクなし全列デコードのため取り違えは生じない。
            for (expr, program) in expr_filters.iter().zip(&expr_programs) {
                let references_embedding = udf_call::references_embedding(expr);
                // `dim == 0`（`VECTOR` 列が NULL）の行の NULL 伝播は `program.eval`
                // 自身（`ExprStep::PushVector` の空スライス判定。`sql::expr_program`
                // 参照）が行う（codex-review P1 指摘対応: 静的な式木走査による事前
                // 除外は `CASE` の選ばれない分岐に embedding 参照があるだけの行まで
                // 誤って除外していたため撤去し、評価時点の判定へ一本化した）。
                let embedding: &[f32] = if references_embedding {
                    candidate.embedding
                } else {
                    &[]
                };
                match program.eval(candidate.id, embedding, &scanned, &mut scratch)? {
                    udf_call::ExprValue::Bool(true) => {}
                    // NULL（UNKNOWN）は `WHERE` で偽と同義に扱う（Issue #919・
                    // SQL-26（AC2）と Issue #921・SQL-26 の共有契約）。
                    udf_call::ExprValue::Bool(false) | udf_call::ExprValue::Null => {
                        return Ok(false)
                    }
                    _ => {
                        return Err(SqlSurfaceError::invalid_input(
                            "WHERE expression did not evaluate to a boolean",
                        ))
                    }
                }
            }
            // TASK-208・SQL-24（Issue #912）: `WHERE` の OR 群を、既存のメタデータ
            // フィルタ・式述語と同じ述語評価の一部として適用する。
            for group in or_filters {
                let group_embedding: &[f32] = if group.references_embedding() {
                    candidate.embedding
                } else {
                    &[]
                };
                if !group.matches(
                    &scanned,
                    candidate.id,
                    group_embedding,
                    candidate.dim as usize,
                    &mut scratch,
                )? {
                    return Ok(false);
                }
            }
            Ok(true)
        };
    run(needs_embedding, &mut predicate)
}

/// [`execute_predicate_delete`]・[`execute_predicate_delete_returning`] の共有
/// 実体。`project` が `None` なら従来の `tenant::delete_rows_where_unchecked`、
/// `Some` なら `tenant::delete_rows_where_capturing_unchecked` を呼ぶ。実際に
/// 削除した行数を返す。
#[allow(clippy::too_many_arguments)]
fn execute_predicate_delete_inner(
    target: crate::tenant::WriteTarget<'_>,
    ctx: &PolicyContext,
    bound: &BoundPredicateDelete,
    ledger_mode: crate::recovery::required_op_id::LedgerMode,
    schema: &TableSchema,
    content_hash_value: &crate::recovery::content_hash::ContentHash,
    max_affected_rows: Option<std::num::NonZeroUsize>,
    max_scanned_rows: usize,
    project: Option<&mut crate::tenant::ReturningProjectFn<'_>>,
    // DELETE トリガの通過証（Issue #1725）。`RETURNING` 付き（`project: Some`）でも発火する（Issue #3192）。
    triggers: Option<&crate::trigger::TriggerRuntime>,
) -> Result<u64, SqlSurfaceError> {
    let ledger_write = ledger_mode
        .resolve(bound.operation_id())
        .map_err(|_| SqlSurfaceError::MissingOperationId)?;

    // 上限は UPDATE と共有する唯一の上限 API（`check_dml_affected_rows_with_limit`。
    // Issue #997 で CLI 起動時設定値まで一本化）に、呼び出し元から渡された
    // `max_affected_rows`（`EngineCore::dml_limits`）を渡す。
    let limit = max_affected_rows;
    // RLS-13（Issue #2276）: PostgreSQL と同じく、`WHERE` が列を参照する・`RETURNING` がある文は既存行を
    // 読むので DELETE のポリシーに SELECT のポリシーも AND する（`WHERE` 無しの全件削除は DELETE のみ）。
    let reads_existing = project.is_some()
        || !bound.metadata_filters().is_empty()
        || !bound.expr_filters().is_empty()
        || !bound.or_filters().is_empty();
    let result = run_where_predicate(
        schema,
        bound.metadata_filters(),
        bound.expr_filters(),
        bound.or_filters(),
        |needs_embedding, predicate| match project {
            None => crate::tenant::delete_rows_where_with_triggers(
                target,
                bound.table(),
                ctx,
                ledger_write,
                content_hash_value,
                Some(schema),
                needs_embedding,
                limit,
                max_scanned_rows,
                predicate,
                triggers,
                reads_existing,
            ),
            Some(project) => crate::tenant::delete_rows_where_capturing_unchecked(
                target,
                bound.table(),
                ctx,
                ledger_write,
                content_hash_value,
                Some(schema),
                needs_embedding,
                limit,
                max_scanned_rows,
                predicate,
                project,
                reads_existing,
                triggers,
            ),
        },
    );
    match result {
        Ok(crate::tenant::PredicateDmlOutcome::Applied { rows_affected }) => {
            Ok(rows_affected as u64)
        }
        Ok(crate::tenant::PredicateDmlOutcome::LimitExceeded { count }) => {
            crate::sql::parser::check_dml_affected_rows_with_limit(count, limit)?;
            Err(SqlSurfaceError::Internal {
                detail: "predicate DELETE limit check did not reject an over-limit count"
                    .to_string(),
            })
        }
        Err(crate::tenant::PredicateDmlError::Predicate(e)) => Err(e),
        Err(crate::tenant::PredicateDmlError::Write(e)) => Err(map_write_error(e, "delete")),
    }
}

/// 述語つき `UPDATE <table> SET ... WHERE ... USING OPERATION_ID '<id>'`
/// （SQL-19・TASK-192、Issue #871）の実行本体。唯一の到達経路は
/// `core.rs::EngineCore` の `UPDATE` 分岐（述語形。
/// `EngineCore::execute_predicate_update_form`）。[`execute_predicate_delete`]
/// と同じ設計（候補行列挙のクロージャ注入・`content_hash_value`／`schema` を
/// 呼び出し元から受け取る）で、適用段のみ `tenant::update_rows_where_unchecked`
/// の read-merge-write（`upsert_typed_rows_unchecked` の `DoUpdate` 腕と同型）に
/// 委譲する。
///
/// Issue #997 で `max_affected_rows`（起動時 CLI 設定値）を追加した結果
/// `clippy::too_many_arguments` の閾値（7）を超える。`pub(crate)` 専用の内部
/// 関数であり（唯一の呼び出し元は上記 `EngineCore::execute_predicate_update_form`）、
/// 各引数は意味の異なる独立した値のため構造体へまとめると可読性が下がる
/// （`execute_statement_with_cache` と同じ判断）。
/// [`execute_predicate_update`] の本体（明示トランザクション対応版。SQL-31・TASK-221、Issue #1179）。
/// `target` が `InTxn` の場合は呼び出し元（`core::EngineCore::execute_in_active_txn`）が
/// 保持する共有 `redb::WriteTransaction` へ書き込み、commit は行わない
/// （`COMMIT`／`ROLLBACK` 文が一括で行う）。`Autocommit` は [`execute_predicate_update`] と
/// ビット同一の挙動を保つ。
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_predicate_update_in(
    target: crate::tenant::WriteTarget<'_>,
    ctx: &PolicyContext,
    bound: &BoundPredicateUpdate,
    ledger_mode: crate::recovery::required_op_id::LedgerMode,
    schema: &TableSchema,
    content_hash_value: &crate::recovery::content_hash::ContentHash,
    // Issue #1061: VECTOR 列 SET 割当ハッシュの正準化前に記録されえた台帳
    // エントリと照合するための候補群（`tenant::update_rows_where_unchecked`
    // 経由で `ledger::record_in_txn_accepting` の `legacy_hashes` へ渡す）。
    // 呼び出し元（`core.rs::execute_predicate_update_form`）が
    // `content_hash::needs_legacy_vector_hash` で必要な場合のみ計算する。
    legacy_hashes: &[crate::recovery::content_hash::ContentHash],
    // Issue #997: `EngineCore::dml_limits.max_affected_rows`（起動時 CLI 設定値・
    // 既定 `None`＝上限なし）。[`execute_predicate_delete`] のドキュメント参照。
    max_affected_rows: Option<std::num::NonZeroUsize>,
    max_scanned_rows: usize,
    triggers: Option<&crate::trigger::TriggerRuntime>,
) -> Result<UpdateOutcome, SqlSurfaceError> {
    let rows_affected = execute_predicate_update_inner(
        target,
        ctx,
        bound,
        ledger_mode,
        schema,
        content_hash_value,
        legacy_hashes,
        max_affected_rows,
        max_scanned_rows,
        None,
        triggers,
    )?;
    Ok(UpdateOutcome { rows_affected })
}

/// [`execute_predicate_update`] の `RETURNING` 版（Issue #1182・SQL-21）。
/// **更新後**の値を候補列挙順（テナント内 `id` 昇順）で結果へ積む。契約は
/// [`execute_predicate_delete_returning`] と同一。
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_predicate_update_returning(
    target: crate::tenant::WriteTarget<'_>,
    ctx: &PolicyContext,
    bound: &BoundPredicateUpdate,
    ledger_mode: crate::recovery::required_op_id::LedgerMode,
    schema: &TableSchema,
    content_hash_value: &crate::recovery::content_hash::ContentHash,
    legacy_hashes: &[crate::recovery::content_hash::ContentHash],
    max_affected_rows: Option<std::num::NonZeroUsize>,
    max_scanned_rows: usize,
    returning: &[crate::sql::parser::ProjectedColumn],
    // トリガの通過証（Issue #3192）。`RETURNING` 付きでも該当トリガを発火する。公開の非セッション入口は `None`。
    triggers: Option<&crate::trigger::TriggerRuntime>,
) -> Result<ReturningOutcome, SqlSurfaceError> {
    let columns = crate::sql::returning::column_meta(returning, schema)?;
    let mut rows: Vec<ResultRow> = Vec::new();
    let mut budget = 0usize;
    let mut project = returning_collector(
        ctx,
        returning,
        schema,
        schema.is_allocated(),
        &mut budget,
        &mut rows,
    );
    let rows_affected = execute_predicate_update_inner(
        target,
        ctx,
        bound,
        ledger_mode,
        schema,
        content_hash_value,
        legacy_hashes,
        max_affected_rows,
        max_scanned_rows,
        Some(&mut project),
        triggers,
    )?;
    drop(project);
    Ok(ReturningOutcome {
        command: crate::sql::returning::DmlCommand::Update,
        rows_affected,
        result: QueryResult { columns, rows },
    })
}

/// [`execute_predicate_update`]・[`execute_predicate_update_returning`] の共有
/// 実体（[`execute_predicate_delete_inner`] と同型）。実際に更新した行数を返す。
#[allow(clippy::too_many_arguments)]
fn execute_predicate_update_inner(
    target: crate::tenant::WriteTarget<'_>,
    ctx: &PolicyContext,
    bound: &BoundPredicateUpdate,
    ledger_mode: crate::recovery::required_op_id::LedgerMode,
    schema: &TableSchema,
    content_hash_value: &crate::recovery::content_hash::ContentHash,
    legacy_hashes: &[crate::recovery::content_hash::ContentHash],
    max_affected_rows: Option<std::num::NonZeroUsize>,
    max_scanned_rows: usize,
    project: Option<&mut crate::tenant::ReturningProjectFn<'_>>,
    // UPDATE トリガの通過証（Issue #1725）。`RETURNING` 付き（`project: Some`）でも発火する（Issue #3192）。
    triggers: Option<&crate::trigger::TriggerRuntime>,
) -> Result<u64, SqlSurfaceError> {
    let ledger_write = ledger_mode
        .resolve(bound.operation_id())
        .map_err(|_| SqlSurfaceError::MissingOperationId)?;

    // 上限は DELETE と共有する唯一の上限 API（`check_dml_affected_rows_with_limit`。
    // ADR §6「上限 API の統合」。Issue #997 で CLI 起動時設定値まで一本化）に、
    // 呼び出し元から渡された `max_affected_rows`（`EngineCore::dml_limits`）を渡す。
    let limit = max_affected_rows;
    // RLS-13（Issue #2276）: `WHERE` が列を参照する・`RETURNING` がある・`SET` の右辺が式（列を参照しうる）の
    // 文は既存行を読むので、UPDATE のポリシーに SELECT のポリシーも AND する。リテラルだけの SET を
    // `WHERE` 無しで行う文は UPDATE のポリシーのみ（PostgreSQL 17 と同じ）。
    let reads_existing = project.is_some()
        || !bound.metadata_filters().is_empty()
        || !bound.expr_filters().is_empty()
        || !bound.or_filters().is_empty()
        || !bound.set_exprs().is_empty();
    let result = run_where_predicate(
        schema,
        bound.metadata_filters(),
        bound.expr_filters(),
        bound.or_filters(),
        |needs_embedding, predicate| match project {
            None => crate::tenant::update_rows_where_with_triggers(
                target,
                bound.table(),
                ctx,
                ledger_write,
                content_hash_value,
                legacy_hashes,
                Some(schema),
                bound.assignments(),
                bound.set_exprs(),
                needs_embedding,
                limit,
                max_scanned_rows,
                predicate,
                triggers,
                reads_existing,
            ),
            Some(project) => crate::tenant::update_rows_where_capturing_unchecked(
                target,
                bound.table(),
                ctx,
                ledger_write,
                content_hash_value,
                legacy_hashes,
                Some(schema),
                bound.assignments(),
                bound.set_exprs(),
                needs_embedding,
                limit,
                max_scanned_rows,
                predicate,
                project,
                reads_existing,
                triggers,
            ),
        },
    );
    match result {
        Ok(crate::tenant::PredicateDmlOutcome::Applied { rows_affected }) => {
            Ok(rows_affected as u64)
        }
        Ok(crate::tenant::PredicateDmlOutcome::LimitExceeded { count }) => {
            crate::sql::parser::check_dml_affected_rows_with_limit(count, limit)?;
            Err(SqlSurfaceError::Internal {
                detail: "predicate UPDATE limit check did not reject an over-limit count"
                    .to_string(),
            })
        }
        Err(crate::tenant::PredicateDmlError::Predicate(e)) => Err(e),
        Err(crate::tenant::PredicateDmlError::Write(e)) => Err(map_write_error(e, "update")),
    }
}

/// 述語形 `DELETE ... PARTITIONED [CHUNK n]`（Issue #1129・SQL-19）の実行本体。
/// 述語評価は原子経路と同じ [`run_where_predicate`] を共有し（第 2 の述語評価器を作らない）、
/// 実行は [`crate::tenant::partitioned_dml`] の非原子実行器（チャンクごとに commit）へ渡す。
/// 唯一の到達経路は `core.rs::EngineCore::execute_partitioned_delete_form`（autocommit 専用。
/// [`crate::tenant::WriteTarget`] を取らず、トランザクション内での分割実行を型で不可能にする）。
/// `limits` は `CHUNK n` 適用済みの実効設定。成功時は再開をまたいだジョブ累計件数を返し、
/// 停止は [`crate::sql::partitioned::map_partitioned_failure`] で `VD001`／`VD002`／原因コードへ写す。
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_predicate_delete_partitioned(
    storage: &crate::storage::Storage,
    ctx: &PolicyContext,
    bound: &BoundPredicateDelete,
    ledger_mode: crate::recovery::required_op_id::LedgerMode,
    schema: &TableSchema,
    content_hash_value: &crate::recovery::content_hash::ContentHash,
    limits: &crate::sql::parser::PartitionedDmlLimits,
    max_affected_rows: Option<std::num::NonZeroUsize>,
    fixed_time: Option<i64>,
    privilege_recheck: Option<crate::sql::privilege_gate::write::RelationPrivilegeRecheck>,
    // 行トリガの通過証（Issue #3283）。`None` は該当トリガのある表を `0A000` で拒否する。
    triggers: Option<&crate::trigger::TriggerRuntime>,
) -> Result<DeleteOutcome, SqlSurfaceError> {
    let ledger_write = ledger_mode
        .resolve(bound.operation_id())
        .map_err(|_| SqlSurfaceError::MissingOperationId)?;
    let op_id = bound.operation_id().map(|o| o.as_str()).unwrap_or("");
    let result = run_where_predicate(
        schema,
        bound.metadata_filters(),
        bound.expr_filters(),
        bound.or_filters(),
        |needs_embedding, predicate| {
            crate::tenant::partitioned_dml::delete_rows_where_partitioned_unchecked(
                storage,
                bound.table(),
                ctx,
                ledger_write,
                content_hash_value,
                Some(schema),
                needs_embedding,
                limits,
                max_affected_rows,
                fixed_time,
                privilege_recheck.clone(),
                triggers,
                predicate,
            )
        },
    );
    match result {
        Ok(crate::tenant::partitioned_dml::PartitionedDmlOutcome::Completed { total_rows }) => {
            Ok(DeleteOutcome {
                rows_affected: total_rows,
            })
        }
        Err(failure) => Err(crate::sql::partitioned::map_partitioned_failure(
            failure,
            op_id,
            "delete",
            |e| e,
        )),
    }
}

/// 述語形 `UPDATE ... PARTITIONED [CHUNK n]`（Issue #1129・SQL-19）の実行本体。
/// [`execute_predicate_delete_partitioned`] と同じ設計。UPDATE は分割実行用ハッシュだけを
/// 使い、旧ハッシュ互換（`legacy_hashes`）は持たない。
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_predicate_update_partitioned(
    storage: &crate::storage::Storage,
    ctx: &PolicyContext,
    bound: &BoundPredicateUpdate,
    ledger_mode: crate::recovery::required_op_id::LedgerMode,
    schema: &TableSchema,
    content_hash_value: &crate::recovery::content_hash::ContentHash,
    limits: &crate::sql::parser::PartitionedDmlLimits,
    max_affected_rows: Option<std::num::NonZeroUsize>,
    fixed_time: Option<i64>,
    privilege_recheck: Option<crate::sql::privilege_gate::write::RelationPrivilegeRecheck>,
    // 行トリガの通過証（Issue #3283）。`None` は該当トリガのある表を `0A000` で拒否する。
    triggers: Option<&crate::trigger::TriggerRuntime>,
) -> Result<UpdateOutcome, SqlSurfaceError> {
    let ledger_write = ledger_mode
        .resolve(bound.operation_id())
        .map_err(|_| SqlSurfaceError::MissingOperationId)?;
    let op_id = bound.operation_id().map(|o| o.as_str()).unwrap_or("");
    let result = run_where_predicate(
        schema,
        bound.metadata_filters(),
        bound.expr_filters(),
        bound.or_filters(),
        |needs_embedding, predicate| {
            crate::tenant::partitioned_dml::update_rows_where_partitioned_unchecked(
                storage,
                bound.table(),
                ctx,
                ledger_write,
                content_hash_value,
                Some(schema),
                bound.assignments(),
                bound.set_exprs(),
                needs_embedding,
                limits,
                max_affected_rows,
                fixed_time,
                privilege_recheck.clone(),
                triggers,
                predicate,
            )
        },
    );
    match result {
        Ok(crate::tenant::partitioned_dml::PartitionedDmlOutcome::Completed { total_rows }) => {
            Ok(UpdateOutcome {
                rows_affected: total_rows,
            })
        }
        Err(failure) => Err(crate::sql::partitioned::map_partitioned_failure(
            failure,
            op_id,
            "update",
            |e| e,
        )),
    }
}

/// NoSQL 表層（`wire-server::http::query::insert`。Issue #771・TASK-178・NOSQL-6）
/// の `insert` op が `rows` 配列全体を 1 つの `operation_id` に対応づけて書き込む
/// ための複数行版。SQL-10 の [`execute_insert`]（1 呼び出し = 1 台帳エントリ）とは
/// 異なり、`bounds` 全体を単一の write トランザクション・単一の台帳エントリへ
/// まとめる（`crate::tenant::insert_typed_rows_unchecked`／
/// `crate::recovery::content_hash::for_typed_insert_batch` のドキュメント参照）。
///
/// `bounds` は呼び出し元（wire-server）が JSON `rows[*]` を `BoundInsert` へ
/// 束縛した結果。以下を呼び出し元の責務としてではなく、ここで検証する
/// （engine クレート外から `BoundInsert` を直接構築してガード・整合性検査を
/// 迂回できる経路を作らないため。`execute_insert` と同じ設計判断）:
///
/// - `bounds` が空 → `22000`（`insert_typed_rows_unchecked` 自体は空バッチを
///   `Ok(())` で受理するが、`rows: []` は NoSQL 表層の意味論として拒否する。
///   `core.rs::execute_bound_insert_in_session` の判定順序ドキュメント参照）
/// - 全要素の `table`・`operation_id` が一致しない → `22000`（fail-closed。
///   1 要求 = 1 テーブル・1 `operation_id` という契約を守る）
///
/// `operation_id` 必須化ガード（TASK-92・RECOVER-1）は本関数が自己完結して
/// 適用する（`bounds[0].operation_id` を代表値として使う。上記の一致検証により
/// 全要素で同一であることが保証されている）。`bounds.len() == 1` は
/// [`execute_insert`] へ委譲し、単行の NoSQL insert が SQL-10 単行 INSERT と
/// 同一の台帳ハッシュ空間に属するようにする（表層を跨いだ再送も同じ
/// `(tenant, table, operation_id)` キーで判定される）。
///
/// 可視性は [`execute_insert`] と同じく常に [`crate::storage::Visibility::Private`]
/// に固定する（`Public` 既定は越境露出になるため。上記ドキュメント参照）。
pub fn execute_insert_batch(
    storage: &crate::storage::Storage,
    ctx: &PolicyContext,
    bounds: &[crate::sql::parser::BoundInsert],
    ledger_mode: crate::recovery::required_op_id::LedgerMode,
) -> Result<InsertOutcome, SqlSurfaceError> {
    execute_insert_batch_with_schema(storage, ctx, bounds, ledger_mode, None)
}

/// [`execute_insert_batch`] の実体（`pub(crate)`）。`expected_schema` を追加で
/// 受け取る点のみが異なる（codex-review P1 指摘・PR #823。[`execute_insert_with_schema`]
/// のドキュメント参照。[`execute_insert_batch`] 自身は Issue #771 で公開 API へ
/// 昇格済みのためシグネチャは変更しない）。呼び出し元は
/// `core::EngineCore::execute_bound_insert_in_session`（NoSQL 表層 `rows[]`・
/// NOSQL-6・TASK-178）と `core::EngineCore::execute_insert_form` の `RowBatch`
/// 分岐（SQL 表層の複数行 `VALUES`・SQL-16・TASK-190・Issue #863）の 2 箇所
/// （第 2 の書き込み経路を作らず本関数を共有する設計。両呼び出し元とも
/// `operation_id` 必須化ガード・INDEX-4 上限は各自が本関数呼び出しの前段で
/// 適用済みの `bounds` を渡す）。
pub(crate) fn execute_insert_batch_with_schema(
    storage: &crate::storage::Storage,
    ctx: &PolicyContext,
    bounds: &[crate::sql::parser::BoundInsert],
    ledger_mode: crate::recovery::required_op_id::LedgerMode,
    expected_schema: Option<&crate::catalog::TableSchema>,
) -> Result<InsertOutcome, SqlSurfaceError> {
    execute_insert_batch_with_schema_in(
        crate::tenant::WriteTarget::Autocommit(storage),
        ctx,
        bounds,
        ledger_mode,
        expected_schema,
        None,
    )
}

/// [`execute_insert_batch_with_schema`] の本体（明示トランザクション対応版。SQL-31・TASK-221、Issue #1179）。
/// `target` が `InTxn` の場合は呼び出し元（`core::EngineCore::execute_in_active_txn`）が
/// 保持する共有 `redb::WriteTransaction` へ書き込み、commit は行わない
/// （`COMMIT`／`ROLLBACK` 文が一括で行う）。`Autocommit` は [`execute_insert_batch_with_schema`] と
/// ビット同一の挙動を保つ。
pub(crate) fn execute_insert_batch_with_schema_in(
    target: crate::tenant::WriteTarget<'_>,
    ctx: &PolicyContext,
    bounds: &[crate::sql::parser::BoundInsert],
    ledger_mode: crate::recovery::required_op_id::LedgerMode,
    expected_schema: Option<&crate::catalog::TableSchema>,
    triggers: Option<&crate::trigger::TriggerRuntime>,
) -> Result<InsertOutcome, SqlSurfaceError> {
    execute_insert_batch_with_schema_in_projecting(
        target,
        ctx,
        bounds,
        ledger_mode,
        expected_schema,
        triggers,
        None,
    )
    .map(|(outcome, _)| outcome)
}

/// [`execute_insert_batch_with_schema_in`] の `RETURNING` 投影つき本体（Issue #3192）。`project` と戻りの
/// `bool` の契約は [`execute_insert_with_schema_in_projecting`] と同じ。
pub(crate) fn execute_insert_batch_with_schema_in_projecting(
    target: crate::tenant::WriteTarget<'_>,
    ctx: &PolicyContext,
    bounds: &[crate::sql::parser::BoundInsert],
    ledger_mode: crate::recovery::required_op_id::LedgerMode,
    expected_schema: Option<&crate::catalog::TableSchema>,
    triggers: Option<&crate::trigger::TriggerRuntime>,
    project: Option<&mut crate::tenant::ReturningProjectFn<'_>>,
) -> Result<(InsertOutcome, bool), SqlSurfaceError> {
    let Some(first) = bounds.first() else {
        return Err(SqlSurfaceError::invalid_input(
            "INSERT batch must contain at least one row",
        ));
    };
    if bounds.len() == 1 {
        return execute_insert_with_schema_in_projecting(
            target,
            ctx,
            first,
            ledger_mode,
            expected_schema,
            triggers,
            project,
        );
    }

    let table = first.table.as_str();
    if bounds
        .iter()
        .any(|b| b.table != table || b.operation_id != first.operation_id)
    {
        return Err(SqlSurfaceError::invalid_input(
            "INSERT batch rows must share the same table and operation_id",
        ));
    }
    // `id` の省略は全行一様のバッチだけが受理する（Issue #1700。SQL の複数行 VALUES は列リストを
    // 共有するため常に一様）。省略行と明示行の混在は表現できない形（NoSQL の行ごとの有無）で、
    // ハッシュに行ごとの有無を持ち込まないため `0A000` で拒否する（束縛段の拒否と別に、仮値が
    // 行 id として書かれる fail-open を実行段でも塞ぐ多層防御）。
    let id_omitted = first.id_omitted;
    if bounds.iter().any(|b| b.id_omitted != id_omitted) {
        return Err(reject_mixed_id_omission());
    }

    let ledger_write = ledger_mode
        .resolve(first.operation_id.as_ref())
        .map_err(|_| SqlSurfaceError::MissingOperationId)?;

    let rows: Vec<(u64, &[crate::row_codec::Value])> =
        bounds.iter().map(|b| (b.id, b.values.as_slice())).collect();

    let volatile = volatile_default_columns_of(bounds);
    let report = crate::tenant::insert_typed_rows_unchecked(
        target,
        table,
        ctx,
        INSERT_ROW_VISIBILITY,
        &rows,
        id_omitted,
        ledger_write,
        expected_schema,
        &volatile,
        triggers,
        project,
    )
    .map_err(map_insert_write_error)?;

    Ok((
        InsertOutcome {
            rows_affected: report.rows_written,
            incremental: None,
        },
        report.trigger_path,
    ))
}

/// `INSERT ... SELECT` の内側 SELECT 評価**前**の台帳事前照合（SQL-51 (5)・Issue #1733）。
/// 同じ `operation_id` の記録が既にあれば、結果行の値を見る前に文ハッシュで `23505`（同一文）
/// または `22023`（別文）を返す。`ledger_mode` が記録しない構成・`operation_id` 省略（Optional）では
/// 何もしない。`operation_id` 必須構成での省略は `23502` 相当の `MissingOperationId`。
pub(crate) fn precheck_insert_select_ledger(
    target: &crate::tenant::WriteTarget<'_>,
    ctx: &PolicyContext,
    table: &str,
    operation_id: Option<&crate::recovery::required_op_id::OperationId>,
    ledger_mode: crate::recovery::required_op_id::LedgerMode,
    statement_hash: &crate::recovery::content_hash::ContentHash,
) -> Result<(), SqlSurfaceError> {
    let ledger_write = ledger_mode
        .resolve(operation_id)
        .map_err(|_| SqlSurfaceError::MissingOperationId)?;
    let result = match target {
        crate::tenant::WriteTarget::Autocommit(storage) => {
            use redb::ReadableDatabase;
            let read_txn = storage
                .db()
                .begin_read()
                .map_err(|_| SqlSurfaceError::Internal {
                    detail: "failed to begin read transaction".to_string(),
                })?;
            crate::recovery::ledger::precheck_in_read_txn(
                &read_txn,
                ctx.tenant_id(),
                table,
                ledger_write,
                statement_hash,
            )
        }
        crate::tenant::WriteTarget::InTxn(write_txn) => {
            crate::recovery::ledger::precheck_in_write_txn(
                write_txn,
                ctx.tenant_id(),
                table,
                ledger_write,
                statement_hash,
            )
        }
    };
    result.map_err(|e| map_insert_write_error(crate::tenant::TenantWriteError::from(e)))
}

/// `INSERT ... SELECT` が 0 行だったときの台帳だけの記録（SQL-51 (5)・Issue #1733）。`trigger_mode` が
/// `Insert(Some)` のとき、INSERT 文トリガ（BEFORE／AFTER STATEMENT）を 1 回ずつ発火する（Issue #1726）。
/// CTAS・データ変更 CTE からは `Skip`（トリガを見ない純粋な台帳記録）で呼ぶ。
pub(crate) fn record_insert_select_ledger_only(
    target: crate::tenant::WriteTarget<'_>,
    ctx: &PolicyContext,
    table: &str,
    operation_id: Option<&crate::recovery::required_op_id::OperationId>,
    ledger_mode: crate::recovery::required_op_id::LedgerMode,
    statement_hash: &crate::recovery::content_hash::ContentHash,
    trigger_mode: crate::tenant::LedgerOnlyTriggers<'_>,
) -> Result<(), SqlSurfaceError> {
    let ledger_write = ledger_mode
        .resolve(operation_id)
        .map_err(|_| SqlSurfaceError::MissingOperationId)?;
    crate::tenant::record_ledger_only_unchecked(
        target,
        table,
        ctx,
        ledger_write,
        statement_hash,
        trigger_mode,
    )
    .map_err(map_insert_write_error)
}

/// `id` 省略の行を受理できない経路（UPSERT）の固定文言拒否（`0A000`。設計記録 D9）。
fn reject_id_omission_unsupported() -> SqlSurfaceError {
    SqlSurfaceError::FeatureNotSupported {
        detail: "omitting the id pseudo-column is not supported for INSERT ... ON CONFLICT"
            .to_string(),
    }
}

/// 同じバッチ内で `id` を省略した行と明示した行が混在する形の固定文言拒否（`0A000`。Issue #1700）。
fn reject_mixed_id_omission() -> SqlSurfaceError {
    SqlSurfaceError::FeatureNotSupported {
        detail: "mixing omitted and explicit id values in one INSERT batch is not supported"
            .to_string(),
    }
}

/// 各行の揮発性 DEFAULT 適用列（`BoundInsert::volatile_default_columns`）を `tenant` の
/// 行ごと指定へ並べる。どの行にも無ければ空（従来のハッシュ形。SQL-37・Issue #1587）。
fn volatile_default_columns_of(
    bounds: &[crate::sql::parser::BoundInsert],
) -> Vec<&[crate::sql::parser::VolatileColumn]> {
    if bounds.iter().all(|b| b.volatile_default_columns.is_empty()) {
        return Vec::new();
    }
    bounds
        .iter()
        .map(|b| b.volatile_default_columns.as_slice())
        .collect()
}

/// `RETURNING` 句（Issue #873・SQL-21）付き行形 `INSERT`（単一行・複数行
/// `VALUES` の双方）の実行入口。ファイル形（`BoundInsertForm::File`）は
/// 呼び出し元（`core.rs`）が束縛段で `42601` 拒否するため本関数へは到達しない
/// 契約（サーバー側チャンク化行を返す応答形が未定義のため fail-closed）。
/// 既存の書き込み経路（[`execute_insert_batch_with_schema`]）をそのまま通した
/// うえで、書き込んだ値そのもの（`bounds[*].values`。INSERT トリガの無い表では
/// 既定値・トリガの類が無いため常に書き込んだ値と一致する）を `RowDescription` へ再読み込み
/// なしで投影する。INSERT トリガのある表（Issue #3192）では、トリガ適用後の最終行
/// （BEFORE が書き換えた NEW）が書き込み後にしか確定しないため、書いた各行を txn 内・commit 前に
/// 投影コールバックで集めて採用する（`InsertWriteReport::trigger_path`）。
///
/// **RLS 可視性の検査（fail-closed）**: 挿入行の tenant は常に `ctx.tenant_id()`・
/// visibility は常に `Private` 固定。`ctx` から不可視（`Public` のみの
/// `PolicyContext::new` を直接使う場合）なら、書き込み前に `XX000` で拒否する
/// （黙って返却から外さない）。wire／HTTP の認証経路は RLS-11 により発生しない。
pub fn execute_insert_returning(
    storage: &crate::storage::Storage,
    ctx: &PolicyContext,
    bounds: &[crate::sql::parser::BoundInsert],
    ledger_mode: crate::recovery::required_op_id::LedgerMode,
    returning: &[crate::sql::parser::ProjectedColumn],
    schema: &TableSchema,
) -> Result<ReturningOutcome, SqlSurfaceError> {
    execute_insert_returning_in(
        crate::tenant::WriteTarget::Autocommit(storage),
        ctx,
        bounds,
        ledger_mode,
        returning,
        schema,
        None,
    )
}

/// 採番が要る列（`nextval`／`currval` の値・`DEFAULT nextval`。TABLE-24・Issue #1690）の印か。
fn is_sequence_mark(c: &crate::sql::parser::VolatileColumn) -> bool {
    matches!(
        c,
        crate::sql::parser::VolatileColumn::Sequence(..)
            | crate::sql::parser::VolatileColumn::DefaultSequence(..)
    )
}

/// `bound.values` の採番列を、列位置から引いた整数 `pick` で列型の値に差し替えた複製を返す
/// （`RETURNING` の投影用。`pick` が `None`・整数 3 型以外・範囲外は内部不整合として `Internal`。
/// 書き込み側（`tenant::assign_sequence_values`）が同じ検査を済ませているため通常到達しない）。
fn sequence_patched_values(
    bound: &crate::sql::parser::BoundInsert,
    schema: &TableSchema,
    pick: impl Fn(usize) -> Option<i64>,
) -> Result<Vec<crate::row_codec::Value>, SqlSurfaceError> {
    use crate::catalog::ColumnType;
    use crate::row_codec::Value;
    let internal = || SqlSurfaceError::Internal {
        detail: "RETURNING sequence column mismatch".to_string(),
    };
    let mut values = bound.values.clone();
    for mark in bound
        .volatile_default_columns
        .iter()
        .filter(|c| is_sequence_mark(c))
    {
        let idx = mark.index();
        let column = schema.columns.get(idx).ok_or_else(internal)?;
        let v = pick(idx).ok_or_else(internal)?;
        let patched = match column.ty {
            ColumnType::SmallInt => {
                Value::Integer(i32::from(i16::try_from(v).map_err(|_| internal())?))
            }
            ColumnType::Integer => Value::Integer(i32::try_from(v).map_err(|_| internal())?),
            ColumnType::BigInt => Value::BigInt(v),
            _ => return Err(internal()),
        };
        *values.get_mut(idx).ok_or_else(internal)? = patched;
    }
    Ok(values)
}

/// 束縛済み INSERT 群の対象表名（空は空文字。呼び出し元が空でないことを先に保証する）。
fn schema_table_key(bounds: &[crate::sql::parser::BoundInsert]) -> &str {
    bounds.first().map(|b| b.table.as_str()).unwrap_or("")
}

/// `tenant` の表 `table` に INSERT イベントのトリガがあるか（事前投影の要否判定用。読み取りのみ）。
fn table_has_insert_triggers<R: crate::storage::read_source::ReadSource>(
    src: &R,
    tenant: &str,
    table: &str,
) -> Result<bool, SqlSurfaceError> {
    let defs =
        crate::catalog::trigger::list_triggers_in_source(src, tenant, table).map_err(|e| {
            SqlSurfaceError::Internal {
                detail: format!("trigger lookup failed: {e}"),
            }
        })?;
    Ok(defs.iter().any(|t| {
        t.events
            .contains(crate::catalog::trigger::TriggerEvents::INSERT)
    }))
}

/// `INSERT` の挿入行に固定で付く可視性（書き込み側と RETURNING の可視性検査で共有する）。
const INSERT_ROW_VISIBILITY: crate::storage::Visibility = crate::storage::Visibility::Private;

/// [`execute_insert_returning`] の本体（明示トランザクション対応版。SQL-31・TASK-221、Issue #1179）。
/// `target` が `InTxn` の場合は呼び出し元（`core::EngineCore::execute_in_active_txn`）が
/// 保持する共有 `redb::WriteTransaction` へ書き込み、commit は行わない
/// （`COMMIT`／`ROLLBACK` 文が一括で行う）。`Autocommit` は [`execute_insert_returning`] と
/// ビット同一の挙動を保つ。
pub(crate) fn execute_insert_returning_in(
    target: crate::tenant::WriteTarget<'_>,
    ctx: &PolicyContext,
    bounds: &[crate::sql::parser::BoundInsert],
    ledger_mode: crate::recovery::required_op_id::LedgerMode,
    returning: &[crate::sql::parser::ProjectedColumn],
    schema: &TableSchema,
    // INSERT トリガの通過証（Issue #3192）。`RETURNING` 付きでも該当トリガを発火する。公開の非セッション入口は
    // `None`（該当トリガがあれば `0A000`）。
    triggers: Option<&crate::trigger::TriggerRuntime>,
) -> Result<ReturningOutcome, SqlSurfaceError> {
    // codex-review Low 指摘（PR #873）対応: `column_meta`・`project_row` は
    // いずれも `bounds`（呼び出し元が既に束縛済みの書き込み予定値）・
    // `projection`・`schema`・`ctx` のみに依存する純粋な計算（redb I/O を
    // 伴わない）であり、`returning_bug`／`54000`（バイト予算超過）以外では
    // 失敗しない。書き込み（commit 境界）の *前* に呼ぶことで、投影の構築
    // 失敗が「書き込みは成功したのにエラー応答を返す」（commit 成功境界後の
    // 失敗）経路に紛れ込むのを防ぐ（[`execute_delete_returning`] は捕捉行の
    // 実体が write トランザクション内でしか得られないため `project_row` を
    // 書き込みより前には呼べず、`tenant::delete_row_impl` の `project`
    // コールバックとして commit の**前**（トランザクション内）に呼ばせる、
    // 同じ目的の別経路を使う。codex-review P1 指摘・PR #991 対応。
    // ドキュメント参照）。
    let columns = crate::sql::returning::column_meta(returning, schema)?;
    // 挿入行の可視性は書き込み側（`execute_insert_batch_with_schema_in` が渡す
    // `Visibility::Private`）と同じ値で判定する。不可視なら書き込み**前**に `XX000`
    // で拒否する（行も台帳も消費しない。黙って空にして「影響 n 行・返却 0 行」の
    // ずれを作らない。docs/design/sql-returning.md・SQL-21・RLS-7）。
    if !ctx.is_visible(ctx.tenant_id(), INSERT_ROW_VISIBILITY) {
        return Err(SqlSurfaceError::Internal {
            detail: "RETURNING row is not visible under the policy context".to_string(),
        });
    }
    // `nextval`／`currval` の列（TABLE-24・Issue #1690）は束縛時点では仮値 `Null` のため、書き込み前の
    // 投影（バイト予算の検査）には列型の代表値を置き、書き込み後に払い出された値で投影し直す
    // （どちらも整数セルで大きさが同じなので、再投影は失敗しない）。印が無い文は従来どおり。
    // `id` を省略した行（移行済み表の単一行 INSERT。Issue #1699）の `RETURNING id` も同じ方式で、
    // 書き込み前は仮値 `0`（`u64` セルで大きさが同じ）で投影し、書き込み後に払い出し値で投影し直す。
    let has_sequence = bounds
        .iter()
        .any(|b| b.id_omitted || b.volatile_default_columns.iter().any(is_sequence_mark));
    // 式項目（Issue #3249）は文ごとに 1 回だけコンパイルする。採番・`id` 省略の仮値では式を正しく
    // 評価できず（`10 / seq_col` が仮値 0 で誤って拒否される）、払い出し後の再投影は commit 後に
    // 失敗しうる（commit 成功境界の違反）ため、この組み合わせは書き込み前に fail-closed で拒否する。
    let mut projector = crate::sql::returning::ReturningProjector::new(returning, schema);
    if projector.has_computed() && has_sequence {
        return Err(SqlSurfaceError::feature_not_supported(
            "RETURNING expressions are not supported with sequence-assigned values yet",
        ));
    }
    let mut rows = Vec::new();
    let mut budget = 0usize;
    // INSERT トリガがある表では、BEFORE が値を短縮したり行をスキップしたりして最終行が入力値より小さく
    // なり得るため、入力値の事前投影による予算拒否（`54000`）を行わない。実際に返す行の予算は txn 内の
    // 収集（下の `returning_collector`）が検査する（Issue #3192）。トリガの無い表は従来どおり。
    // 生成列（TABLE-50・Issue #3328）を持つ表も同様に、束縛値には生成列の値が無く、計算後の値は書き込み txn 内で
    // しか確定しないため、事前投影を省いて txn 内の収集（計算後の行）の結果を採用する。
    let has_generated = schema.columns.iter().any(|c| c.generated.is_some());
    let skip_pre_projection = match (&target, triggers) {
        _ if has_generated => true,
        (_, None) => false,
        (crate::tenant::WriteTarget::InTxn(txn), Some(_)) => {
            table_has_insert_triggers(*txn, ctx.tenant_id(), schema_table_key(bounds))?
        }
        (crate::tenant::WriteTarget::Autocommit(storage), Some(_)) => {
            use redb::ReadableDatabase as _;
            let read = storage
                .db()
                .begin_read()
                .map_err(|e| SqlSurfaceError::Internal {
                    detail: format!("trigger lookup failed: {e}"),
                })?;
            table_has_insert_triggers(&read, ctx.tenant_id(), schema_table_key(bounds))?
        }
    };
    for bound in bounds {
        if skip_pre_projection {
            break;
        }
        if has_sequence {
            let probe = sequence_patched_values(bound, schema, |_| Some(0))?;
            rows.push(mask_returning_row_id(
                schema,
                projector.project_row(bound.id, &probe, &mut budget)?,
            ));
        } else {
            rows.push(mask_returning_row_id(
                schema,
                projector.project_row(bound.id, &bound.values, &mut budget)?,
            ));
        }
    }
    if has_sequence {
        // 前の文の受け渡し値を持ち越さない。
        let _ = crate::sql::sequence_scope::take_assigned();
    }

    // 公開入口を直接呼ぶ経路（`core.rs` の `SequenceScope` が無い）でも払い出し値を捕捉できるよう、
    // `Autocommit` ではセッション状態なしのスコープを張る（commit 後に値が取れず失敗するのを防ぐ）。
    // `InTxn` はスコープが無ければ採番が `0A000` で書き込み前に拒否される。
    let _local_scope = match (&target, has_sequence) {
        (crate::tenant::WriteTarget::Autocommit(storage), true)
            if crate::sql::sequence_scope::current().is_none() =>
        {
            Some(
                crate::sql::sequence_scope::SequenceScope::enter_sessionless(
                    std::sync::Arc::clone(storage.sequence_allocator()),
                ),
            )
        }
        _ => None,
    };
    // トリガ経路では最終行（BEFORE が書き換えた後の NEW）が書き込み後にしか確定しないため、書いた各行を
    // txn 内・commit 前に集める（投影の失敗は txn の abort。台帳・行・トリガの書き込みは残らない）。
    // 事前投影（上）は fail-fast の予算検査として残し、トリガ経路ではこちらの結果を採用する。
    let mut trigger_rows: Vec<ResultRow> = Vec::new();
    let mut trigger_budget = 0usize;
    let mut trigger_project = returning_collector(
        ctx,
        returning,
        schema,
        schema.is_allocated(),
        &mut trigger_budget,
        &mut trigger_rows,
    );
    let (insert_outcome, trigger_path) = execute_insert_batch_with_schema_in_projecting(
        target,
        ctx,
        bounds,
        ledger_mode,
        Some(schema),
        triggers,
        // トリガ判定の確定は書き込み txn 内。事前判定とずれてトリガ無し経路になった場合も、tenant 側が
        // commit 前にこの収集で予算を検査する（Issue #3192）。トリガ機構が無い構成（`None`）では渡さない。
        (triggers.is_some() || has_generated)
            .then_some(&mut trigger_project as &mut crate::tenant::ReturningProjectFn<'_>),
    )?;
    drop(trigger_project);

    if trigger_path || has_generated {
        // 払い出し値は `final_row` に入っているため再投影は不要。ただし採番の受け渡し値は持ち越さない。
        if has_sequence {
            let _ = crate::sql::sequence_scope::take_assigned();
        }
        return Ok(ReturningOutcome {
            command: crate::sql::returning::DmlCommand::Insert,
            rows_affected: insert_outcome.rows_affected,
            result: QueryResult {
                columns,
                rows: trigger_rows,
            },
        });
    }

    // 事前判定（別 snapshot）ではトリガありとして事前投影を省いたが、書き込み txn の計画ではトリガ無し
    // （判定後に最後の INSERT トリガが DROP された）場合は `trigger_rows` を使わない。トリガが
    // 走っていないので書き込んだ値は束縛値そのものであり、ここで束縛値から投影し直して行の欠落を防ぐ。
    // 予算検査は tenant 側が commit 前に同じ収集で済ませているため、ここでの投影は失敗しない。
    if has_sequence || skip_pre_projection {
        // 行・列をキーにした索引を一度だけ構築し、RETURNING の検索を線形時間に保つ
        // （重複記録は先頭を優先。従来の線形 `find` と同じ意味論）。
        let mut assigned: std::collections::HashMap<(usize, usize), i64> =
            std::collections::HashMap::new();
        if has_sequence {
            for (r, c, v) in crate::sql::sequence_scope::take_assigned() {
                assigned.entry((r, c)).or_insert(v);
            }
        }
        rows.clear();
        let mut budget = 0usize;
        for (row_idx, bound) in bounds.iter().enumerate() {
            // 払い出し値が記録されていない列は黙って 0 にせず内部不整合として拒否する
            // （fail-closed。書き込みは commit 済みだが、誤った値を返すより失敗を返す）。
            let values = if has_sequence {
                sequence_patched_values(bound, schema, |col| {
                    assigned.get(&(row_idx, col)).copied()
                })?
            } else {
                bound.values.clone()
            };
            let row_id = if bound.id_omitted {
                let assigned_id = assigned
                    .get(&(row_idx, crate::sql::sequence_scope::PSEUDO_ID_COLUMN))
                    .copied()
                    .and_then(|v| u64::try_from(v).ok())
                    .ok_or_else(|| SqlSurfaceError::Internal {
                        detail: "RETURNING id assignment mismatch".to_string(),
                    })?;
                assigned_id
            } else {
                bound.id
            };
            rows.push(mask_returning_row_id(
                schema,
                projector.project_row(row_id, &values, &mut budget)?,
            ));
        }
    }

    Ok(ReturningOutcome {
        command: crate::sql::returning::DmlCommand::Insert,
        rows_affected: insert_outcome.rows_affected,
        result: QueryResult { columns, rows },
    })
}

/// SQL 表層 `INSERT INTO <table> (...) VALUES (...)[, ...] ON CONFLICT (id)
/// DO NOTHING | DO UPDATE SET ... USING OPERATION_ID '<id>'`（SQL-20、
/// TASK-193、Issue #872）の実行入口。`bound`（`sql::parser::bind_insert_form`
/// の `Upsert` 分岐が束縛済み）を `crate::tenant::upsert_typed_rows_unchecked`
/// へ委譲する（[`execute_insert`]・[`execute_insert_batch`] と同じ設計）。
///
/// **衝突判定スコープ・応答意味論**: `docs/design/sql-upsert.md` 参照。行 `id`
/// 衝突は本構文では常に `DO NOTHING`／`DO UPDATE` のいずれかへ分岐し、行制約
/// 由来の [`SqlSurfaceError::IdConflict`]（`23505`）は構造的に到達しない
/// （テナント名前空間化された物理キー内の衝突は必ずこの経路で処理される）。
/// `InsertOutcome::rows_affected` は「新規挿入した行数＋更新した行数」（全行
/// `DO NOTHING` で衝突した場合は `0`）。
///
/// `ledger_mode` の解決・`operation_id` 必須化ガード（TASK-92・RECOVER-1）は
/// [`execute_insert`] と同じ契約。
///
/// `bound_schema` は `bound`（`BoundUpsert`）の列インデックス（`DO UPDATE SET`
/// の対象列・`EXCLUDED` 参照列を含む）を解決した時点のスキーマを**必須**で
/// 受け取る（`Option` ではない。codex-review P1 指摘・PR #990。
/// [`execute_insert_with_schema`]・[`execute_insert_batch_with_schema`] は
/// `Option<&TableSchema>`（`None` を許す `pub` 経由路が存在するが、それらは
/// Issue #730・#823 で既に確定した既存契約であり本 PR の対象外）だが、
/// `execute_upsert` は本 PR（Issue #872）で新設される唯一の公開入口であり
/// 後方互換の制約が無いため、スキーマ照合を省略できる経路をそもそも作らない
/// 設計にする。これが無いと、束縛後・書き込み前に同名テーブルが `DROP`・
/// 再作成され列の宣言順・型が入れ替わった場合、`DO UPDATE SET` の列インデックス
/// が別の列を指したまま `crate::tenant::upsert_typed_rows_unchecked` へ渡り、
/// 意図しない列を更新し得る（TOCTOU）。呼び出し元は必ず「束縛直前に取得した
/// スキーマ」を渡すこと（`core::EngineCore::execute_insert_sql` の唯一の
/// 呼び出し元を参照）。
pub fn execute_upsert(
    storage: &crate::storage::Storage,
    ctx: &PolicyContext,
    bound: &BoundUpsert,
    ledger_mode: crate::recovery::required_op_id::LedgerMode,
    bound_schema: &crate::catalog::TableSchema,
) -> Result<InsertOutcome, SqlSurfaceError> {
    execute_upsert_in(
        crate::tenant::WriteTarget::Autocommit(storage),
        ctx,
        bound,
        ledger_mode,
        bound_schema,
        None,
    )
}

/// [`execute_upsert`] の本体（明示トランザクション対応版。SQL-31・TASK-221、Issue #1179）。
/// `target` が `InTxn` の場合は呼び出し元（`core::EngineCore::execute_in_active_txn`）が
/// 保持する共有 `redb::WriteTransaction` へ書き込み、commit は行わない
/// （`COMMIT`／`ROLLBACK` 文が一括で行う）。`Autocommit` は [`execute_upsert`] と
/// ビット同一の挙動を保つ。
pub(crate) fn execute_upsert_in(
    target: crate::tenant::WriteTarget<'_>,
    ctx: &PolicyContext,
    bound: &BoundUpsert,
    ledger_mode: crate::recovery::required_op_id::LedgerMode,
    bound_schema: &crate::catalog::TableSchema,
    triggers: Option<&crate::trigger::TriggerRuntime>,
) -> Result<InsertOutcome, SqlSurfaceError> {
    let rows_affected = execute_upsert_inner(
        target,
        ctx,
        bound,
        ledger_mode,
        bound_schema,
        triggers,
        None,
    )?;
    Ok(InsertOutcome {
        rows_affected,
        incremental: None,
    })
}

/// [`execute_upsert`] の `RETURNING` 版（Issue #1182・SQL-21）。変更した各行を
/// `VALUES` の記述順に返す——新規挿入行は挿入した値、`DO UPDATE` 行は更新後の値。
/// `DO NOTHING` で衝突し何も変えなかった行は返さない（PostgreSQL と同じ）。
/// 投影は commit 前・同一トランザクション内で行う
/// （[`execute_delete_returning`] と同じ commit 成功境界）。`rows_affected` は
/// 「挿入した行数＋更新した行数」で `CommandComplete` タグ `INSERT 0 <n>` に使う。
/// `bound_schema` の契約は [`execute_upsert`] と同一（必須・TOCTOU 対策）。
pub fn execute_upsert_returning(
    storage: &crate::storage::Storage,
    ctx: &PolicyContext,
    bound: &BoundUpsert,
    ledger_mode: crate::recovery::required_op_id::LedgerMode,
    returning: &[crate::sql::parser::ProjectedColumn],
    bound_schema: &crate::catalog::TableSchema,
) -> Result<ReturningOutcome, SqlSurfaceError> {
    execute_upsert_returning_in(
        crate::tenant::WriteTarget::Autocommit(storage),
        ctx,
        bound,
        ledger_mode,
        returning,
        bound_schema,
        None,
    )
}

/// [`execute_upsert_returning`] の本体（明示トランザクション対応版。Issue #1179・#1182）。
/// `target` が `InTxn` の場合の commit 責務は [`execute_upsert_in`] と同じ。
/// 呼び出し元: `core::EngineCore::execute_insert_returning_form`
/// （autocommit、および `execute_in_active_txn` 経由の `InTxn`。Issue #1273）。
pub(crate) fn execute_upsert_returning_in(
    target: crate::tenant::WriteTarget<'_>,
    ctx: &PolicyContext,
    bound: &BoundUpsert,
    ledger_mode: crate::recovery::required_op_id::LedgerMode,
    returning: &[crate::sql::parser::ProjectedColumn],
    bound_schema: &crate::catalog::TableSchema,
    triggers: Option<&crate::trigger::TriggerRuntime>,
) -> Result<ReturningOutcome, SqlSurfaceError> {
    let columns = crate::sql::returning::column_meta(returning, bound_schema)?;
    let mut rows: Vec<ResultRow> = Vec::new();
    let mut budget = 0usize;
    let mut project = returning_collector(
        ctx,
        returning,
        bound_schema,
        bound_schema.is_allocated(),
        &mut budget,
        &mut rows,
    );
    let rows_affected = execute_upsert_inner(
        target,
        ctx,
        bound,
        ledger_mode,
        bound_schema,
        triggers,
        Some(&mut project),
    )?;
    drop(project);
    Ok(ReturningOutcome {
        command: crate::sql::returning::DmlCommand::Insert,
        rows_affected,
        result: QueryResult { columns, rows },
    })
}

/// [`execute_upsert`]・[`execute_upsert_returning`] の共有実体。`project` が
/// `Some` なら `tenant::upsert_typed_rows_capturing_unchecked` を呼ぶ。
/// 挿入した行数＋更新した行数（`INSERT 0 <n>` の `n`）を返す。
fn execute_upsert_inner(
    target: crate::tenant::WriteTarget<'_>,
    ctx: &PolicyContext,
    bound: &BoundUpsert,
    ledger_mode: crate::recovery::required_op_id::LedgerMode,
    bound_schema: &crate::catalog::TableSchema,
    triggers: Option<&crate::trigger::TriggerRuntime>,
    project: Option<&mut crate::tenant::ReturningProjectFn<'_>>,
) -> Result<u64, SqlSurfaceError> {
    use crate::storage::Visibility;

    let ledger_write = ledger_mode
        .resolve(bound.operation_id.as_ref())
        .map_err(|_| SqlSurfaceError::MissingOperationId)?;

    // UPSERT は `id` 省略を受理しない（Issue #1699。束縛段が拒否済みの多層防御）。
    if bound.rows.iter().any(|b| b.id_omitted) {
        return Err(reject_id_omission_unsupported());
    }
    let rows: Vec<(u64, &[crate::row_codec::Value])> = bound
        .rows
        .iter()
        .map(|b| (b.id, b.values.as_slice()))
        .collect();

    // `sql::parser::BoundConflictAction`／`BoundUpsertValue` を
    // `tenant::UpsertAction`／`UpsertSetValue`（`sql` へ依存しない最小表現）へ
    // 変換する（`tenant.rs` モジュールドキュメント参照）。
    let tenant_assignments: Vec<(usize, crate::tenant::UpsertSetValue<'_>)> = match &bound.action {
        BoundConflictAction::DoNothing => Vec::new(),
        BoundConflictAction::DoUpdate { assignments, .. } => assignments
            .iter()
            .map(|(col_idx, value)| {
                let v = match value {
                    BoundUpsertValue::Excluded(src_idx) => {
                        crate::tenant::UpsertSetValue::Excluded(*src_idx)
                    }
                    BoundUpsertValue::Literal(v) => crate::tenant::UpsertSetValue::Literal(v),
                    BoundUpsertValue::Expr(expr) => {
                        crate::tenant::UpsertSetValue::Expr(expr.set_expr())
                    }
                    BoundUpsertValue::Add(operand) => {
                        crate::tenant::UpsertSetValue::Add(match operand {
                            crate::sql::parser::BoundUpsertAddOperand::Literal(v) => {
                                crate::tenant::UpsertAddOperandRef::Literal(v)
                            }
                            crate::sql::parser::BoundUpsertAddOperand::Excluded(i) => {
                                crate::tenant::UpsertAddOperandRef::Excluded(*i)
                            }
                        })
                    }
                };
                (*col_idx, v)
            })
            .collect(),
    };
    // `DO UPDATE SET ... WHERE <条件>`（SQL-49 (3)、Issue #1740）: 束縛段で検証済みの述語列を
    // 文ごとに 1 回コンパイルし、評価クロージャとして tenant へ渡す（`tenant` は `sql` に
    // 依存しない）。評価は衝突した既存行のビューと `EXCLUDED`（挿入しようとした行）の
    // ビューを連結して行う。
    let compiled_where = match &bound.action {
        BoundConflictAction::DoUpdate { condition, .. } if !condition.is_empty() => Some(
            crate::sql::upsert_where::CompiledUpsertWhere::compile(condition, bound_schema)?,
        ),
        _ => None,
    };
    let where_fn = |existing: &[Option<ScalarRef<'_>>],
                    excluded_values: &[Value],
                    id: u64|
     -> Result<bool, SqlSurfaceError> {
        let Some(compiled) = compiled_where.as_ref() else {
            return Ok(true);
        };
        let payload = array_payload_scratch(excluded_values)?;
        let excluded = candidate_scalar_view(excluded_values, &payload);
        compiled.matches(existing, &excluded, id)
    };
    let tenant_action = match &bound.action {
        BoundConflictAction::DoNothing => crate::tenant::UpsertAction::DoNothing,
        BoundConflictAction::DoUpdate { condition, .. } => crate::tenant::UpsertAction::DoUpdate(
            &tenant_assignments,
            compiled_where.as_ref().map(|_| crate::tenant::UpsertWhere {
                eval: &where_fn,
                predicates: condition,
            }),
        ),
    };
    // `sql::parser::BoundConflictTarget` を `tenant::UpsertTarget`（`sql` へ
    // 依存しない最小表現）へ変換する（Issue #1074。`tenant.rs` モジュール
    // ドキュメント参照）。
    let tenant_target = match &bound.target {
        crate::sql::parser::BoundConflictTarget::RowId => crate::tenant::UpsertTarget::RowId,
        crate::sql::parser::BoundConflictTarget::AnyUnique => {
            crate::tenant::UpsertTarget::AnyUnique
        }
        crate::sql::parser::BoundConflictTarget::Unique(indices) => {
            crate::tenant::UpsertTarget::Unique(indices)
        }
    };

    let volatile = volatile_default_columns_of(&bound.rows);
    let outcome = match project {
        None => crate::tenant::upsert_typed_rows_unchecked(
            target,
            &bound.table,
            ctx,
            Visibility::Private,
            &rows,
            &tenant_target,
            &tenant_action,
            ledger_write,
            Some(bound_schema),
            &volatile,
            triggers,
        ),
        Some(project) => crate::tenant::upsert_typed_rows_capturing_unchecked(
            target,
            &bound.table,
            ctx,
            Visibility::Private,
            &rows,
            &tenant_target,
            &tenant_action,
            ledger_write,
            Some(bound_schema),
            &volatile,
            triggers,
            project,
        ),
    }
    .map_err(map_insert_write_error)?;

    outcome
        .inserted
        .checked_add(outcome.updated)
        .ok_or_else(|| SqlSurfaceError::Internal {
            detail: "upsert row count overflow".to_string(),
        })
}

/// ファイル形 `INSERT`（TASK-120・対象ビヘイビア: INDEX-1, INDEX-2）を実行する。
/// `sql::parser::bind_insert_form` が判別した `BoundFileInsert` を受け取り、
/// `incremental::index_file` へ委譲する。`embedder` が未設定（`None`）の場合は
/// fail-closed に拒否する（意味のないベクトルが黙って索引化される fail-open を
/// 防ぐ。`core.rs::EngineCore` モジュールドキュメント参照）。
///
/// `IncrementalError` → `SqlSurfaceError` の写像をここに集約する（他の SQL 表層
/// エラー写像と同じ「呼び出し元の型で fail-closed に丸める」方針。security.md
/// 「エラー・ログ経由で他テナントのデータ・存在情報を漏らさない」対応）。
/// 可視性: `operation_id` 必須化ガード（TASK-92・RECOVER-1）は呼び出し元
/// `core::EngineCore::execute_insert_sql` が `sql::allowlist::validate_insert` 経由で
/// 適用済みであり、本関数自体はガードを持たない。クレート外へ公開すると
/// `BoundFileInsert` を直接構築してガードを迂回できるため `pub(crate)` に閉じる
/// （codex-review P1 指摘・PR #221。security.md P0）。行形 `INSERT`
/// （[`execute_insert`]）はガードを関数内部で自己完結して適用するため
/// Issue #730 で公開 API へ昇格した対比がある（本関数は対象外のまま）。
/// 明示トランザクション対応（Issue #1353・SQL-31・TASK-221）: `target` が `InTxn` の場合、
/// 置換書き込みは呼び出し元（`sql::transaction`）が保持する共有 write トランザクションへ行い
/// commit しない。チャンク化段階のスキーマ（ベクトル次元）は `InTxn` なら同じ共有 write トランザクションから
/// 読む（Issue #3548・SQL-80: 同じ Tx の `ALTER TABLE` 等の DDL を反映する。確定済みカタログは読まない）。
/// `storage` は `Autocommit` のチャンク化段階のスキーマ取得用で、`Autocommit` は従来どおり 1 文 1 トランザクション。
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_file_insert(
    target: crate::tenant::WriteTarget<'_>,
    storage: &crate::storage::Storage,
    ctx: &PolicyContext,
    embedder: Option<&dyn crate::embedding::Embedder>,
    config: &crate::incremental::IncrementalConfig,
    bound: &crate::sql::parser::BoundFileInsert,
    ledger_mode: crate::recovery::required_op_id::LedgerMode,
    max_scanned_rows: usize,
) -> Result<InsertOutcome, SqlSurfaceError> {
    // 行形 `INSERT`（[`execute_insert`]）と同一の契約で `operation_id` を解決し、
    // 台帳書き込み指示（`LedgerWrite`）へ写像する（TASK-93・RECOVER-2）。
    // `LedgerMode::Ledgered` で `operation_id` が無い場合は `23502`（この分岐は
    // `sql::allowlist::validate_insert` が既に拒否済みのため通常到達しない）。
    let ledger_write = ledger_mode
        .resolve(bound.operation_id.as_ref())
        .map_err(|_| SqlSurfaceError::MissingOperationId)?;

    let embedder = embedder.ok_or_else(|| SqlSurfaceError::Internal {
        detail: "no embedder configured for file-form insert".to_string(),
    })?;

    let input = crate::incremental::BoundFileIndexInput {
        table: &bound.table,
        path: &bound.path,
        body: &bound.body,
        template_values: &bound.template_values,
        default_applied_columns: &bound.default_applied_columns,
        path_column_index: bound.path_column_index,
        body_column_index: bound.body_column_index,
        vector_column_index: bound.vector_column_index,
    };

    let outcome = crate::incremental::index_file(
        target,
        storage,
        ctx,
        embedder,
        config,
        &input,
        ledger_write,
        max_scanned_rows,
    )
    .map_err(map_incremental_error)?;

    Ok(InsertOutcome {
        rows_affected: outcome.rows_replaced as u64,
        incremental: Some(outcome),
    })
}

/// [`crate::incremental::IncrementalError`] を SQL 表層のエラー契約へ写像する
/// （`execute_file_insert` の唯一の呼び出し元。detail はサーバー内部の固定文言・
/// チャンク数等の非機密情報のみで、本文・応答本文は含めない）。
fn map_incremental_error(e: crate::incremental::IncrementalError) -> SqlSurfaceError {
    use crate::incremental::IncrementalError;
    use crate::tenant::TenantWriteError;

    match e {
        IncrementalError::ChunkingTooLarge(detail) => SqlSurfaceError::payload_too_large(detail),
        // サーバー構成の誤り・メモリ逼迫はクライアント入力起因の `54000` ではなく
        // 内部失敗 `XX000` として返す（Cursor Bugbot 指摘・PR #221）。
        IncrementalError::Internal(detail) => SqlSurfaceError::Internal {
            detail: detail.to_string(),
        },
        IncrementalError::Embed(crate::embedding::EmbedError::TooManyInputs { len, max }) => {
            SqlSurfaceError::payload_too_large(format!(
                "embedding batch too large: {len} inputs (max {max})"
            ))
        }
        IncrementalError::Embed(_) => SqlSurfaceError::Internal {
            detail: "embedding failed".to_string(),
        },
        IncrementalError::Write(TenantWriteError::Catalog(CatalogError::TableNotFound(name))) => {
            SqlSurfaceError::UndefinedTable { name }
        }
        IncrementalError::Write(TenantWriteError::Catalog(e))
            if crate::catalog::is_row_identity_unsupported(&e) =>
        {
            SqlSurfaceError::FeatureNotSupported {
                detail: crate::catalog::ROW_IDENTITY_UNSUPPORTED_MESSAGE.to_string(),
            }
        }
        IncrementalError::Write(TenantWriteError::Catalog(CatalogError::Invalid(_))) => {
            SqlSurfaceError::invalid_input("insert rejected: invalid row")
        }
        // 台帳照合（TASK-101・RECOVER-10。TASK-94・RECOVER-3 の重複拒否契約を包含する）:
        // ファイル形 INSERT（`replace_typed_rows_by_text_key` 経由）でも行形 INSERT
        // （[`execute_insert`]）と同じ写像を適用する。`_` 節（`XX000`）へ丸めない。
        IncrementalError::Write(TenantWriteError::DuplicateOperationId) => {
            SqlSurfaceError::DuplicateOperationId
        }
        IncrementalError::Write(TenantWriteError::OperationIdContentMismatch) => {
            SqlSurfaceError::OperationIdContentMismatch
        }
        // `PRIMARY KEY`（Issue #903）・UNIQUE 制約（Issue #905。TABLE-16・TASK-204）のテナント内一意性制約違反
        // （`replace_typed_rows_by_text_key` の採番 id 範囲検査。`constraint.rs`
        // ドキュメント参照）。行形 INSERT（[`map_write_error`]）と同じ `23505` へ
        // 写像し、`_` 節（`XX000`）へ丸めない（クライアントが一意制約違反を内部
        // エラーと取り違えないようにする）。
        IncrementalError::Write(TenantWriteError::UniqueViolation) => {
            SqlSurfaceError::unique_violation()
        }
        // `CHECK` 制約違反（TABLE-16・TASK-204、Issue #906）もファイル形 INSERT で
        // 行形 INSERT（[`map_write_error`]）と同じ `23514` へ写像する（`_` 節へ
        // 丸めない）。制約名のみを含む固定文言。
        IncrementalError::Write(TenantWriteError::RowSecurityPolicyViolation {
            table,
            policy,
            using_expression,
        }) => SqlSurfaceError::RowSecurityPolicyViolation {
            table,
            policy,
            using_expression,
        },
        IncrementalError::Write(TenantWriteError::RowSecurityOffRejected { table }) => {
            SqlSurfaceError::RowSecurityOffRejected { table }
        }
        IncrementalError::Write(TenantWriteError::WithCheckOptionViolation) => {
            SqlSurfaceError::WithCheckOptionViolation
        }
        IncrementalError::Write(TenantWriteError::CheckViolation { constraint }) => {
            SqlSurfaceError::check_violation(constraint)
        }
        // オーナー判断（2026-09-28・Issue #1075、ERR-6・SQL-26・TABLE-16
        // ポインタ）: 行形 INSERT（[`map_write_error`]）と同じく、ファイル形
        // INSERT でも通常の式評価と同じ `SqlSurfaceError` をそのまま透過する
        // （`_` 節の `XX000` へ丸めない）。
        IncrementalError::Write(TenantWriteError::CheckEvaluationFailed(inner)) => inner,
        IncrementalError::Write(TenantWriteError::IndexExpressionEvaluationFailed(inner)) => inner,
        // `FOREIGN KEY` 制約違反（`23503`。TABLE-17・TASK-205、Issue #907）: ファイル形
        // `INSERT` の置換（`replace_typed_rows_by_text_key`）で旧チャンク行を削除しようと
        // して参照先側の検査に違反した場合、または新規チャンク行の参照元列が参照元側の
        // 検査に違反した場合。行形 `INSERT`（[`map_write_error`]）と同じ写像にし、`_` 節
        // （`XX000`）へ丸めない。
        IncrementalError::Write(TenantWriteError::ForeignKeyViolation) => {
            SqlSurfaceError::ForeignKeyViolation
        }
        // 参照アクション（Issue #1076）の連鎖上限超過。行形 INSERT
        // （[`map_write_error`]）と同じ `54000` へ写像し、`_` 節（`XX000`）へ
        // 丸めない。
        IncrementalError::Write(TenantWriteError::ReferentialActionLimitExceeded) => {
            SqlSurfaceError::payload_too_large("referential action limit exceeded")
        }
        IncrementalError::Write(TenantWriteError::GinIndexEntryLimitExceeded) => {
            SqlSurfaceError::payload_too_large("gin index entry limit exceeded")
        }
        // ファイル形 INSERT の置換前走査が総走査行数上限（`--max-scanned-rows`。
        // Issue #1549）を超えた場合。述語形 DML と同じ固定文言の `54000` へ写像する
        // （設定値・他テナントの存在情報を含めない）。
        IncrementalError::Write(TenantWriteError::TooManyRowsScanned { .. }) => {
            SqlSurfaceError::payload_too_large("too many rows scanned")
        }
        // INSERT トリガの発火に未対応のファイル形 INSERT 拒否（`0A000`。Issue #1723）は行形と同じく透過する。
        IncrementalError::Write(TenantWriteError::TriggerFailed(inner)) => inner,
        IncrementalError::Write(_) => SqlSurfaceError::Internal {
            detail: "incremental index write failed".to_string(),
        },
        IncrementalError::EmptyChunks => {
            SqlSurfaceError::invalid_input("insert rejected: file body produced no chunks to index")
        }
    }
}

/// [`crate::incremental::BatchIncrementalError`] を SQL 表層のエラー契約へ写像する
/// （TASK-122・対象ビヘイビア: INDEX-4。`core::EngineCore::execute_insert_sql_batch`
/// の唯一の呼び出し元）。一括投入 4 上限（`crate::batch_limits::BatchLimitsError`）は
/// 全 variant が `54000`（`payload_too_large`。ERR-2・TASK-152）へ写像する。個々の
/// ファイルに起因する非上限系の失敗（`Item`）は単一ファイル経路と同じ写像
/// （[`map_incremental_error`]）を再利用し、バッチ内のどのファイルかは detail に
/// 含めない（本文・パス・テナント情報を含めない契約は単一ファイル経路と同一）。
/// 特定ファイルに起因しないバッチ全体の内部エラー（`Internal`。一括バッファの
/// 確保拒否等）は `Internal` 系へ写像する。
pub(crate) fn map_batch_incremental_error(
    e: crate::incremental::BatchIncrementalError,
) -> SqlSurfaceError {
    use crate::incremental::BatchIncrementalError;

    match e {
        BatchIncrementalError::Limits(limits_err) => {
            SqlSurfaceError::payload_too_large(limits_err.to_string())
        }
        BatchIncrementalError::Item { source, .. } => map_incremental_error(source),
        BatchIncrementalError::Internal(detail) => SqlSurfaceError::Internal {
            detail: detail.to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 非有限スコアの写像: 調整値起因は `22000`、プロバイダ起因（調整値は有限）は `XX000`。
    #[test]
    fn non_finite_score_maps_by_origin() {
        let sane = hybrid::RrfConfig::default();
        assert!(matches!(
            map_hybrid_error(HybridError::NonFiniteScore, &sane),
            SqlSurfaceError::Internal { .. }
        ));
        let huge = hybrid::RrfConfig::new(1e-300, 1e308, 1e308, 10).expect("cfg");
        assert!(!matches!(
            map_hybrid_error(HybridError::NonFiniteScore, &huge),
            SqlSurfaceError::Internal { .. }
        ));
    }

    /// Issue #1977・#1991: 未接続の距離種別（L2／L1）は実行入口の関門が `0A000` の固定文言で止め、
    /// 接続済みの Cosine（`<=>`）と NegativeInnerProduct（`<#>`）は通す。
    #[test]
    fn unconnected_distance_kind_is_rejected_at_execution_entry() {
        use crate::sql::lexer::DistanceKind;
        let bound = BoundStatement::new(
            "documents".to_string(),
            Vec::new(),
            Vec::new(),
            false,
            Ranking::Distance {
                query: vec![1.0, 0.0],
            },
            3,
            crate::sql::plan::EvaluationOrder::DEFAULT,
        );
        assert!(ensure_distance_kind_executable(&bound).is_ok());
        assert!(ensure_distance_kind_executable(
            &bound
                .clone()
                .with_distance_kind(DistanceKind::NegativeInnerProduct)
        )
        .is_ok());
        for kind in [DistanceKind::L2, DistanceKind::L1] {
            let err = ensure_distance_kind_executable(&bound.clone().with_distance_kind(kind))
                .expect_err("must be rejected");
            assert_eq!(err.wire_code(), "0A000");
            assert!(err.to_string().contains(kind.operator()), "{err}");
            assert!(!err.to_string().contains("documents"), "{err}");
        }
    }

    fn dh(id: u64, distance: f64) -> crate::kernel::DistanceHit {
        crate::kernel::DistanceHit { id, distance }
    }

    /// Issue #1991: コサイン距離経路の契約検証は、順序違反・NaN が途中にある並び・不可視 id・
    /// 件数超過・同一行の重複返却を拒否し、正常な並び（NaN が末尾）を受理する。
    #[test]
    fn distance_result_is_valid_enforces_contract() {
        let counts = core::visible_id_counts(&[0, 1, 2, 3]);
        let ok = [dh(1, 0.1), dh(0, 0.5), dh(2, 0.5), dh(3, f64::NAN)];
        assert!(core::distance_result_is_valid(&ok, 4, &counts));
        // 件数超過
        assert!(!core::distance_result_is_valid(&ok, 3, &counts));
        // 距離の順序違反
        assert!(!core::distance_result_is_valid(
            &[dh(1, 0.5), dh(0, 0.1)],
            4,
            &counts
        ));
        // 同点の識別子順違反
        assert!(!core::distance_result_is_valid(
            &[dh(2, 0.5), dh(0, 0.5)],
            4,
            &counts
        ));
        // NaN が途中にある
        assert!(!core::distance_result_is_valid(
            &[dh(0, f64::NAN), dh(1, 0.2)],
            4,
            &counts
        ));
        // 不可視 id
        assert!(!core::distance_result_is_valid(&[dh(9, 0.1)], 4, &counts));
        // 同一行の重複返却
        assert!(!core::distance_result_is_valid(
            &[dh(1, 0.1), dh(1, 0.1)],
            4,
            &counts
        ));
    }

    struct CosineOnly(Vec<crate::kernel::DistanceHit>);
    impl SearchProvider for CosineOnly {
        fn search(
            &self,
            _input: SearchInput<'_>,
        ) -> Result<Vec<crate::kernel::CandidateHit>, KernelError> {
            Err(KernelError::NonFiniteQuery)
        }
        fn search_cosine(
            &self,
            _input: crate::kernel::CosineSearchInput<'_>,
        ) -> Result<Vec<crate::kernel::DistanceHit>, KernelError> {
            Ok(self.0.clone())
        }
    }

    /// Issue #1991 レビュー指摘: 不可視 id の NaN 行・k 超過・距離順違反は NaN 除去前に拒否する。
    #[test]
    fn cosine_dense_adapter_rejects_contract_violations_before_nan_removal() {
        let run = |hits: Vec<crate::kernel::DistanceHit>, k: usize| {
            let inner = CosineOnly(hits);
            let adapter = CosineDenseAdapter {
                inner: &inner,
                dense_slots: None,
                norms: None,
            };
            adapter.search(SearchInput {
                ids: &[1_u64, 2],
                vectors: &[0.0, 0.0],
                dim: 1,
                query: &[1.0],
                k,
            })
        };
        assert!(run(vec![dh(1, 0.1), dh(99, f64::NAN)], 2).is_err());
        assert!(run(vec![dh(1, 0.1), dh(2, f64::NAN), dh(2, f64::NAN)], 2).is_err());
        assert!(run(vec![dh(1, 0.9), dh(2, 0.1)], 2).is_err());
        assert!(run(vec![dh(1, 0.1), dh(2, f64::NAN)], 2).is_ok());
    }

    /// Issue #3220: 恒等スロット列（高速経路）でも範囲外 id・重複・NaN 重複を拒否し、正常な並びを受理する。
    #[test]
    fn cosine_dense_adapter_identity_ids_reject_contract_violations() {
        let run = |hits: Vec<crate::kernel::DistanceHit>, k: usize| {
            let inner = CosineOnly(hits);
            let adapter = CosineDenseAdapter {
                inner: &inner,
                dense_slots: None,
                norms: None,
            };
            adapter.search(SearchInput {
                ids: &[0_u64, 1, 2],
                vectors: &[0.0, 0.0, 0.0],
                dim: 1,
                query: &[1.0],
                k,
            })
        };
        assert!(run(vec![dh(0, 0.1), dh(3, 0.2)], 3).is_err());
        assert!(run(vec![dh(u64::MAX, 0.1)], 3).is_err());
        assert!(run(vec![dh(1, 0.1), dh(1, 0.1)], 3).is_err());
        assert!(run(vec![dh(1, f64::NAN), dh(1, f64::NAN)], 3).is_err());
        assert!(run(vec![dh(0, 0.1), dh(1, 0.2), dh(2, f64::NAN)], 3).is_ok());
    }

    struct CosineSubsetOnly(Vec<crate::kernel::DistanceHit>);
    impl SearchProvider for CosineSubsetOnly {
        fn search(
            &self,
            _input: SearchInput<'_>,
        ) -> Result<Vec<crate::kernel::CandidateHit>, KernelError> {
            Err(KernelError::NonFiniteQuery)
        }
        fn search_cosine_subset(
            &self,
            _input: crate::kernel::SubsetSearchInput<'_>,
        ) -> Result<Vec<crate::kernel::DistanceHit>, KernelError> {
            Ok(self.0.clone())
        }
    }

    /// Issue #2043 レビュー指摘: 密側アダプタは実際に渡した `dense_slots` の集合で返却 id を検証する。
    /// NULL 行（slot 0）を候補から外したのに provider が slot 0 を返したら fail-closed に拒否する。
    #[test]
    fn cosine_dense_adapter_rejects_hit_outside_dense_slots() {
        let run = |hits: Vec<crate::kernel::DistanceHit>| {
            let inner = CosineSubsetOnly(hits);
            let adapter = CosineDenseAdapter {
                inner: &inner,
                dense_slots: Some(&[1_u32]),
                norms: None,
            };
            adapter.search(SearchInput {
                ids: &[0_u64, 1],
                vectors: &[0.0, 1.0],
                dim: 1,
                query: &[1.0],
                k: 2,
            })
        };
        assert!(run(vec![dh(0, 0.1)]).is_err());
        assert!(run(vec![dh(0, 0.1), dh(1, 0.2)]).is_err());
        assert!(run(vec![dh(1, 0.2)]).is_ok());
    }

    /// Issue #3217 レビュー指摘: ノルム² は adapter 構築では計算せず、全走査経路に入った時点で
    /// 初めて計算する（構築のみ・`dense_slots` 部分集合経路では計算しない）。
    #[test]
    fn cosine_dense_adapter_computes_norms_lazily_only_on_full_scan() {
        use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
        let path = unique_db_path("exec-norms-lazy");
        let _guard = CleanupGuard(path.clone());
        let storage = crate::storage::Storage::open(&path).expect("open storage");
        storage
            .create_table(&crate::catalog::TableSchema::new(
                "docs",
                vec![
                    crate::catalog::ColumnDef::new("path", crate::catalog::ColumnType::Text, false),
                    crate::catalog::ColumnDef::new(
                        "embedding",
                        crate::catalog::ColumnType::Vector(2),
                        false,
                    ),
                ],
            ))
            .expect("create table");
        let arena = VectorArena::build(&storage, "docs").expect("arena");
        let ctx = crate::policy::PolicyContext::new("tenant-a").expect("ctx");
        let snap = std::sync::Arc::new(crate::sql::arena_cache::SqlArenaSnapshot::new(
            arena,
            Vec::new(),
            ctx,
            0,
        ));
        let src = FullScanNormsSource {
            snapshot: Some(&snap),
            arena: snap.arena(),
            mask_kept_slots: None,
            slot_count: 0,
        };
        let inner = CosineOnly(Vec::new());
        let input = || SearchInput {
            ids: &[],
            vectors: &[],
            dim: 2,
            query: &[1.0, 0.0],
            k: 1,
        };
        // 構築のみ（HNSW 選択時に相当）: 計算されない。
        let adapter = CosineDenseAdapter {
            inner: &inner,
            dense_slots: None,
            norms: Some(src),
        };
        assert!(!snap.row_norms_sq_is_computed());
        // 部分集合経路: 計算されない。
        let subset_inner = CosineSubsetOnly(Vec::new());
        let subset = CosineDenseAdapter {
            inner: &subset_inner,
            dense_slots: Some(&[]),
            norms: Some(src),
        };
        subset.search(input()).expect("subset search");
        assert!(!snap.row_norms_sq_is_computed());
        // 全走査経路: ここで初めて計算される。
        adapter.search(input()).expect("full scan");
        assert!(snap.row_norms_sq_is_computed());
    }

    /// Issue #1991: HYBRID 密側アダプタは NaN 行を除き、`1 - d` のスコア降順・同点は id 昇順で返す。
    #[test]
    fn cosine_dense_adapter_returns_finite_hits_in_score_order() {
        let inner = CosineOnly(vec![
            dh(4, 0.0),
            dh(2, 0.5),
            dh(7, 0.5),
            dh(1, 1.5),
            dh(9, f64::NAN),
        ]);
        let adapter = CosineDenseAdapter {
            inner: &inner,
            dense_slots: None,
            norms: None,
        };
        let ids = [4_u64, 2, 7, 1, 9];
        let hits = adapter
            .search(SearchInput {
                ids: &ids,
                vectors: &[0.0],
                dim: 1,
                query: &[1.0],
                k: 5,
            })
            .expect("adapter search");
        assert_eq!(
            hits.iter().map(|h| h.id).collect::<Vec<_>>(),
            vec![4, 2, 7, 1]
        );
        assert_eq!(hits[0].score, 1.0);
        assert_eq!(hits[3].score, -0.5);
    }

    /// Issue #1991: `SearchProvider` の既定 `search_cosine`／`search_cosine_subset` は参照カーネル
    /// （`cosine_top_k`）と一致する。
    #[test]
    fn default_search_cosine_methods_match_reference_kernel() {
        let provider = crate::kernel::CpuScalarProvider;
        let vectors = [10.0_f32, 10.0, 1.0, 0.0, 0.0, 5.0, 0.0, 0.0];
        let ids = [0_u64, 1, 2, 3];
        let query = [1.0_f32, 0.0];
        let got = provider
            .search_cosine(crate::kernel::CosineSearchInput {
                ids: &ids,
                vectors: &vectors,
                row_norms_sq: None,
                dim: 2,
                query: &query,
                k: 4,
            })
            .expect("search_cosine");
        // 行 1（[1,0]）が距離 0、行 0（[10,10]）が 1 - 1/√2、行 2（[0,5]）が 1、行 3（ゼロ）が NaN。
        assert_eq!(
            got.iter().map(|h| h.id).collect::<Vec<_>>(),
            vec![1, 0, 2, 3]
        );
        assert!(got[3].distance.is_nan());
        let slots = [1_u32, 2, 3];
        let sub = provider
            .search_cosine_subset(crate::kernel::SubsetSearchInput {
                slots: &slots,
                vectors: &vectors,
                dim: 2,
                query: &query,
                k: 2,
            })
            .expect("search_cosine_subset");
        assert_eq!(sub.iter().map(|h| h.id).collect::<Vec<_>>(), vec![1, 2]);
    }

    /// Issue #1953（SQL-71）: `57014` は `expr_eval_error_to_arena` ↔ `map_arena_error` の往復で
    /// 理由ごと保たれ、`XX000` に丸められない。
    #[test]
    fn query_canceled_round_trips_through_arena_error() {
        for reason in [
            crate::interrupt::InterruptReason::StatementTimeout,
            crate::interrupt::InterruptReason::ClientGone,
            crate::interrupt::InterruptReason::UserCancel,
        ] {
            let arena_err = expr_eval_error_to_arena(SqlSurfaceError::QueryCanceled { reason });
            assert!(matches!(arena_err, ArenaError::Interrupted(r) if r == reason));
            assert_eq!(arena_err.to_string(), "arena build interrupted");
            let back = map_arena_error("t", arena_err);
            assert!(matches!(back, SqlSurfaceError::QueryCanceled { reason: r } if r == reason));
            assert_eq!(back.wire_code(), "57014");
        }
    }

    // Issue #56 レビュー指摘対応・codex P1 の 2 件（`decode_scalar_columns` の
    // 無制限保持・`embedding.to_vec()` の abort し得る確保）に対する境界値テスト。
    // 本体（`execute_statement`）を通した巨大データでの再現は非現実的なため、
    // 上限判定を担う純粋関数を直接検証する（`arena.rs`・`sparse.rs` の
    // 境界値テストと同方針）。

    #[test]
    fn try_accumulate_budget_accepts_up_to_cap_exactly() {
        assert_eq!(try_accumulate_budget(90, 10, 100).unwrap(), 100);
    }

    /// [`try_alloc_array_for_budget`] は要素数だけでなく TEXT 要素の実体
    /// バイト量（`ArrayRef::payload_bytes`）を予算に計上する（Issue #888
    /// レビュー指摘対応: `count * size_of::<String>()` のみでは大きな TEXT
    /// 要素を持つ配列の実バイト量を過小評価し、予算検証を迂回できてしまう）。
    #[test]
    fn try_alloc_array_for_budget_counts_text_element_payload_bytes() {
        let schema = crate::catalog::TableSchema::new(
            "docs",
            vec![crate::catalog::ColumnDef::new(
                "tags",
                ColumnType::Array(
                    crate::catalog::ArrayType::new(crate::catalog::ArrayElemType::Text, 4)
                        .expect("array ty"),
                ),
                true,
            )],
        );
        // 1 要素だが本文は 10,000 バイト。`count * size_of::<String>()`
        // （24 バイト程度）だけでは検出できない大きさにする。
        let big_text = "x".repeat(10_000);
        let values = vec![Value::Array(row_codec::ArrayValue::Text(vec![Some(
            big_text,
        )]))];
        let encoded = row_codec::encode_scalar_columns(&schema, &values).expect("encode scalar");
        let scanned = row_codec::scan_scalar_columns(&schema, &encoded).expect("scan");
        let array_ref = match scanned[0] {
            Some(row_codec::ScalarRef::Array(array_ref)) => array_ref,
            _ => panic!("expected ScalarRef::Array"),
        };
        let mut budget = 0usize;
        let result = try_alloc_array_for_budget(array_ref, &mut budget, 100);
        assert!(
            matches!(result, Err(ArenaError::CapacityExceeded)),
            "large TEXT array element must trip the budget cap"
        );
    }

    #[test]
    fn try_accumulate_budget_rejects_one_byte_over_cap() {
        assert!(matches!(
            try_accumulate_budget(90, 11, 100),
            Err(ArenaError::CapacityExceeded)
        ));
    }

    #[test]
    fn try_accumulate_budget_saturates_instead_of_overflowing() {
        // `saturating_add` により usize::MAX 近傍でもオーバーフローで未定義動作にならず、
        // 必ず `CapacityExceeded` として拒否される（coding-rust.md「整数演算は
        // checked_*／saturating_* を使う」対応）。
        assert!(matches!(
            try_accumulate_budget(usize::MAX - 1, 10, 100),
            Err(ArenaError::CapacityExceeded)
        ));
    }

    // codex-review 指摘（PRRT_kwDOUAKASM6cPLHE）の回帰テスト: `!scalar_prefilter`
    // の precision 経路で可視集合が `core::MAX_SEARCH_K` を超えるかどうかの判定
    // （`k_eff` クランプにより完全な順位列を構築できなくなる境界）。本体
    // （`execute_statement`）を `MAX_SEARCH_K` 超の巨大データで再現するのは
    // 非現実的なため、上限判定を担う純粋関数を直接検証する（`try_accumulate_budget`
    // と同方針）。

    // codex-review P1・Bugbot 指摘（PR #991）の回帰テスト: DELETE RETURNING が
    // 削除直前の既存行を捕捉する際のデコード失敗（`tenant::TenantWriteError::
    // CapturedRowDecodeFailed`）は、送信されたクライアント入力の不正ではなく
    // サーバー内部事象のため、`22000`（`insert rejected: invalid row`）ではなく
    // `XX000`（内部事象）へ写像されなければならない。旧実装は
    // `TenantWriteError::Storage`/`Catalog(Invalid)` を共用していたため
    // `map_insert_write_error` の `22000` アームに誤って丸め込まれていた。
    #[test]
    fn map_insert_write_error_maps_captured_row_decode_failed_to_internal_not_invalid_input() {
        let mapped =
            map_insert_write_error(crate::tenant::TenantWriteError::CapturedRowDecodeFailed(
                "test decode failure".to_string(),
            ));
        assert!(
            matches!(mapped, SqlSurfaceError::Internal { .. }),
            "CapturedRowDecodeFailed はクライアント入力不正（22000）ではなく \
             内部事象（XX000）へ写像されるべき: {mapped:?}"
        );
    }

    #[test]
    fn precision_completeness_unbounded_false_when_recall_mode() {
        // `is_precision == false`（recall）は本経路自体を通らないため常に `false`。
        assert!(!precision_completeness_unbounded(
            false,
            false,
            core::MAX_SEARCH_K + 1
        ));
    }

    #[test]
    fn precision_completeness_unbounded_false_when_scalar_prefilter() {
        // SCALAR 先行経路は `k_eff = bound.limit.max(2)` を使い、可視集合の広さに
        // 依存しないため常に `false`。
        assert!(!precision_completeness_unbounded(
            true,
            true,
            core::MAX_SEARCH_K + 1
        ));
    }

    #[test]
    fn precision_completeness_unbounded_false_at_max_search_k_boundary() {
        // 可視集合が `MAX_SEARCH_K` ちょうどなら `k_eff` はクランプされず完全な
        // 順位列を取得できるため `false`。
        assert!(!precision_completeness_unbounded(
            true,
            false,
            core::MAX_SEARCH_K
        ));
    }

    #[test]
    fn precision_completeness_unbounded_true_one_over_max_search_k() {
        // 1 件でも超過すれば `k_eff` がクランプされ完全性を保証できなくなるため
        // `true`（呼び出し元は空集合へ倒す）。
        assert!(precision_completeness_unbounded(
            true,
            false,
            core::MAX_SEARCH_K + 1
        ));
    }

    #[test]
    fn try_clone_embedding_copies_values_without_aliasing_source() {
        let source = vec![1.0f32, 2.0, 3.0];
        let cloned = try_clone_embedding(&source).expect("small copy must succeed");
        assert_eq!(cloned, source);
    }

    #[test]
    fn try_clone_embedding_handles_empty_slice() {
        let cloned = try_clone_embedding(&[]).expect("empty copy must succeed");
        assert!(cloned.is_empty());
    }

    #[test]
    fn try_clone_text_copies_without_aliasing_source() {
        let source = "hello world".to_string();
        let cloned = try_clone_text(&source).expect("small copy must succeed");
        assert_eq!(cloned, source);
    }

    #[test]
    fn try_clone_text_handles_empty_string() {
        let cloned = try_clone_text("").expect("empty copy must succeed");
        assert!(cloned.is_empty());
    }

    // codex-review P1 指摘（PR #823）の回帰テスト: `execute_insert_batch_with_schema`／
    // `execute_insert_with_schema`（`core::EngineCore::execute_bound_insert_in_session`
    // の実書き込み経路。`tenant::insert_typed_row_unchecked`／
    // `insert_typed_rows_unchecked` のドキュメント参照）が、`expected_schema` に
    // 渡した束縛時点のスキーマと、実際の write トランザクションで再取得したスキーマの
    // 不一致を検出することを固定する。
    //
    // シナリオ: `TEXT` 列 2 個（`lang`・`title`）を持つテーブルへ、`schema_before`
    // （`lang` が先・`title` が後）の列順で束縛した `values` を渡す。書き込み直前に
    // `DROP TABLE` → 同名・同じ `VECTOR` 列位置/次元だが `TEXT` 2 列の宣言順だけを
    // 入れ替えて `CREATE TABLE` した状態（`schema_after`）を実際のスキーマとして
    // 用意する。`expected_schema` チェックが無ければ `insert_typed_row_unchecked` は
    // `schema_after`（新しい列順）を使って `values` を位置ベースで再解釈し、
    // `lang` の値が `title` 列へ（逆も同様）誤って保存され得る（`VECTOR` 列の位置・
    // 次元は不変のため `validate_embedding_dim` はこの入れ替えを検出しない）。
    mod bound_schema_mismatch {
        use crate::catalog::{ColumnDef, ColumnType, TableSchema};
        use crate::policy::PolicyContext;
        use crate::recovery::required_op_id::{LedgerMode, OperationId};
        use crate::row_codec::Value;
        use crate::sql::parser::BoundInsert;
        use crate::storage::Storage;
        use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

        const TABLE: &str = "docs";

        fn schema_before() -> TableSchema {
            TableSchema::new(
                TABLE,
                vec![
                    ColumnDef::new("embedding", ColumnType::Vector(2), false),
                    ColumnDef::new("lang", ColumnType::Text, false),
                    ColumnDef::new("title", ColumnType::Text, false),
                ],
            )
        }

        /// `schema_before` と同じ `VECTOR` 列位置・次元・列名集合だが、`TEXT` 2 列
        /// （`lang`・`title`）の宣言順だけを入れ替えたスキーマ（`DROP TABLE` →
        /// 再 `CREATE TABLE` で再現する、production の TOCTOU シナリオそのもの）。
        fn schema_after_swap() -> TableSchema {
            TableSchema::new(
                TABLE,
                vec![
                    ColumnDef::new("embedding", ColumnType::Vector(2), false),
                    ColumnDef::new("title", ColumnType::Text, false),
                    ColumnDef::new("lang", ColumnType::Text, false),
                ],
            )
        }

        fn bound(id: u64, op_id: &OperationId) -> BoundInsert {
            // `schema_before` の列順（embedding は VECTOR 列のためスキップ・lang→title）
            // で束縛した値配列。
            BoundInsert {
                table: TABLE.to_string(),
                id,
                values: vec![
                    Value::Vector(vec![1.0, 0.0]),
                    Value::Text("ja".to_string()),
                    Value::Text("hello".to_string()),
                ],
                operation_id: Some(op_id.clone()),
                volatile_default_columns: Vec::new(),
                id_omitted: false,
            }
        }

        #[test]
        fn execute_insert_with_schema_rejects_stale_schema_after_column_reorder() {
            let path = unique_db_path("exec-insert-schema-mismatch-single");
            let _guard = CleanupGuard(path.clone());
            let storage = Storage::open(&path).expect("open storage");
            storage
                .create_table(&schema_before())
                .expect("create table");
            storage.drop_table(TABLE).expect("drop table");
            storage
                .create_table(&schema_after_swap())
                .expect("recreate table with swapped column order");

            let ctx = PolicyContext::new("tenant-a").expect("valid tenant ctx");
            let op_id = OperationId::parse("op-1").expect("valid operation_id");
            let bound_row = bound(1, &op_id);

            let before = schema_before();
            let err = super::super::execute_insert_with_schema(
                &storage,
                &ctx,
                &bound_row,
                LedgerMode::Ledgered,
                Some(&before),
            )
            .expect_err("stale bound schema must be rejected, not silently written");
            assert_eq!(
                err.wire_code(),
                "22000",
                "schema mismatch must map to the existing invalid-row classification"
            );
        }

        #[test]
        fn execute_insert_with_schema_accepts_matching_schema() {
            // 対照テスト: `expected_schema` が実際のスキーマと一致する（通常経路・
            // 競合なし）場合は従来どおり書き込みが成功する（fail-closed 化が
            // 通常経路を巻き込んで壊していないことを確認する）。
            let path = unique_db_path("exec-insert-schema-mismatch-single-ok");
            let _guard = CleanupGuard(path.clone());
            let storage = Storage::open(&path).expect("open storage");
            storage
                .create_table(&schema_before())
                .expect("create table");

            let ctx = PolicyContext::new("tenant-a").expect("valid tenant ctx");
            let op_id = OperationId::parse("op-1").expect("valid operation_id");
            let bound_row = bound(1, &op_id);

            let expected = schema_before();
            let outcome = super::super::execute_insert_with_schema(
                &storage,
                &ctx,
                &bound_row,
                LedgerMode::Ledgered,
                Some(&expected),
            )
            .expect("matching schema must still succeed");
            assert_eq!(outcome.rows_affected, 1);
        }

        #[test]
        fn execute_insert_batch_with_schema_rejects_stale_schema_after_column_reorder() {
            let path = unique_db_path("exec-insert-schema-mismatch-batch");
            let _guard = CleanupGuard(path.clone());
            let storage = Storage::open(&path).expect("open storage");
            storage
                .create_table(&schema_before())
                .expect("create table");
            storage.drop_table(TABLE).expect("drop table");
            storage
                .create_table(&schema_after_swap())
                .expect("recreate table with swapped column order");

            let ctx = PolicyContext::new("tenant-a").expect("valid tenant ctx");
            let op_id = OperationId::parse("op-1").expect("valid operation_id");
            let bounds = vec![bound(1, &op_id), bound(2, &op_id)];

            let before = schema_before();
            let err = super::super::execute_insert_batch_with_schema(
                &storage,
                &ctx,
                &bounds,
                LedgerMode::Ledgered,
                Some(&before),
            )
            .expect_err("stale bound schema must be rejected for multi-row batches too");
            assert_eq!(err.wire_code(), "22000");
        }

        // codex-review P1 指摘（PR #990・Issue #872）の回帰テスト: `execute_upsert`
        // は `bound_schema` を必須引数（`Option` ではない）として要求し、
        // `DO UPDATE SET` の対象列インデックスを解決した束縛時点のスキーマと、
        // write トランザクション内で再取得した実際のスキーマとの不一致を検出する。
        // 上記 `execute_insert_with_schema_rejects_stale_schema_after_column_reorder`
        // と同じシナリオ（`TEXT` 2 列の宣言順入れ替え）で、`SET title = 'ja'`
        // （束縛時点では `title` 列を指す col_idx）が再作成後のスキーマでは
        // `lang` 列を指してしまう TOCTOU を固定する。
        #[test]
        fn execute_upsert_rejects_stale_schema_after_column_reorder() {
            use crate::sql::parser::{BoundConflictAction, BoundUpsert, BoundUpsertValue};

            let path = unique_db_path("exec-upsert-schema-mismatch");
            let _guard = CleanupGuard(path.clone());
            let storage = Storage::open(&path).expect("open storage");
            storage
                .create_table(&schema_before())
                .expect("create table");
            // 既存行を 1 件用意する（DO UPDATE 分岐に到達させるため）。
            let ctx = PolicyContext::new("tenant-a").expect("valid tenant ctx");
            let op_id = OperationId::parse("op-1").expect("valid operation_id");
            super::super::execute_insert(&storage, &ctx, &bound(1, &op_id), LedgerMode::Ledgered)
                .expect("seed row insert must succeed");

            storage.drop_table(TABLE).expect("drop table");
            storage
                .create_table(&schema_after_swap())
                .expect("recreate table with swapped column order");
            // 再作成直後にテナント名前空間つきの物理キーへ既存行を再投入し
            // （`schema_after_swap` の列順で）、`DO UPDATE` の衝突分岐へ到達
            // させる（`TABLE-12` のテナント整合検査を満たすため
            // `execute_insert` を経由する）。
            let seed_op_id = OperationId::parse("op-seed").expect("valid operation_id");
            super::super::execute_insert(
                &storage,
                &ctx,
                &BoundInsert {
                    table: TABLE.to_string(),
                    id: 1,
                    values: vec![
                        Value::Vector(vec![1.0, 0.0]),
                        Value::Text("hello".to_string()),
                        Value::Text("ja".to_string()),
                    ],
                    operation_id: Some(seed_op_id),
                    volatile_default_columns: Vec::new(),
                    id_omitted: false,
                },
                LedgerMode::Ledgered,
            )
            .expect("reseed row insert under swapped schema must succeed");

            // 束縛時点のスキーマ（`schema_before`）で `SET title = 'stale'` を
            // 束縛する（`title` の col_idx は `schema_before` では 2）。
            let upsert_op_id = OperationId::parse("op-2").expect("valid operation_id");
            let stale_bound = BoundUpsert {
                table: TABLE.to_string(),
                rows: vec![BoundInsert {
                    table: TABLE.to_string(),
                    id: 1,
                    values: vec![
                        Value::Vector(vec![0.0, 1.0]),
                        Value::Text("en".to_string()),
                        Value::Text("world".to_string()),
                    ],
                    operation_id: Some(upsert_op_id.clone()),
                    volatile_default_columns: Vec::new(),
                    id_omitted: false,
                }],
                target: crate::sql::parser::BoundConflictTarget::RowId,
                action: BoundConflictAction::DoUpdate {
                    assignments: vec![(
                        2,
                        BoundUpsertValue::Literal(Value::Text("stale".to_string())),
                    )],
                    condition: Vec::new(),
                },
                operation_id: Some(upsert_op_id),
            };

            let before_for_call = schema_before();
            let err = super::super::execute_upsert(
                &storage,
                &ctx,
                &stale_bound,
                LedgerMode::Ledgered,
                &before_for_call,
            )
            .expect_err("stale bound schema must be rejected for upsert too");
            assert_eq!(err.wire_code(), "22000");
        }
    }

    /// `returning_collector` の不可視行の扱いを由来別に検査する（Issue #1252・SQL-21）。
    /// 新規挿入行は `XX000` 相当（`ReturningProjectionFailed`）、更新・削除行は #1253／#1254
    /// まで従来どおり黙って除外、可視行は積む。
    mod returning_collector_origin {
        use super::super::returning_collector;
        use crate::policy::PolicyContext;
        use crate::row_codec::Value;
        use crate::sql::exec::ResultRow;
        use crate::sql::parser::ProjectedColumn;
        use crate::storage::Visibility;
        use crate::tenant::{CapturedRow, CapturedRowOrigin, TenantWriteError};

        fn row(origin: CapturedRowOrigin) -> CapturedRow {
            CapturedRow {
                id: 7,
                tenant_id: "tenant-a".to_string(),
                visibility: Visibility::Private,
                values: vec![Value::Null],
                origin,
            }
        }

        fn collect(
            ctx: &PolicyContext,
            origin: CapturedRowOrigin,
        ) -> (Result<(), TenantWriteError>, Vec<ResultRow>) {
            let projection = [ProjectedColumn::Id];
            let mut budget = 0usize;
            let mut rows = Vec::new();
            let schema = crate::catalog::TableSchema::new("docs", Vec::new());
            let result =
                returning_collector(ctx, &projection, &schema, false, &mut budget, &mut rows)(
                    &row(origin),
                );
            (result, rows)
        }

        #[test]
        fn invisible_inserted_row_is_rejected_fail_closed() {
            let ctx = PolicyContext::new("tenant-a").expect("valid tenant");
            let (result, rows) = collect(&ctx, CapturedRowOrigin::Inserted);
            assert!(matches!(
                result,
                Err(TenantWriteError::ReturningProjectionFailed(_))
            ));
            assert!(rows.is_empty());
        }

        #[test]
        fn invisible_updated_or_deleted_row_is_silently_excluded() {
            let ctx = PolicyContext::new("tenant-a").expect("valid tenant");
            for origin in [CapturedRowOrigin::Updated, CapturedRowOrigin::Deleted] {
                let (result, rows) = collect(&ctx, origin);
                assert!(result.is_ok());
                assert!(rows.is_empty());
            }
        }

        #[test]
        fn visible_row_is_collected_for_every_origin() {
            let ctx = PolicyContext::with_visibilities(
                "tenant-a",
                [Visibility::Public, Visibility::Private],
            )
            .expect("valid tenant");
            for origin in [
                CapturedRowOrigin::Inserted,
                CapturedRowOrigin::Updated,
                CapturedRowOrigin::Deleted,
            ] {
                let (result, rows) = collect(&ctx, origin);
                assert!(result.is_ok());
                assert_eq!(rows.len(), 1);
            }
        }
    }

    // Issue #453・3.5 節「契約上の注記」の回帰テスト: `defer_projection` は
    // Top-k 確定後の行だけをデコードするため、Top-k **に含まれない**可視行の
    // スカラーペイロード破損は当該クエリでは検出されなくなる（`SELECT id` 高速
    // 経路・Issue #314・#363 と同じ既存の挙動）。一方 Top-k **に含まれる**行の
    // 破損は従来どおり fail-closed に検出する。`catalog::user_rows_table_def` は
    // `pub(crate)` のため結合テスト（`tests/`）からは直接行を破損できず、本テストは
    // crate 内単体テストとして `arena.rs::tests` の破損注入手法（生の write
    // トランザクションで `encode_row` 済みバイト列を直接書き込む）を踏襲する。
    mod deferred_projection_corruption {
        use crate::catalog::{self, ColumnDef, ColumnType, TableSchema};
        use crate::core::EngineCore;
        use crate::kernel::CpuScalarProvider;
        use crate::policy::PolicyContext;
        use crate::recovery::required_op_id::OperationId;
        use crate::row_codec::Value;
        use crate::sql::allowlist::SqlSurfaceError;
        use crate::storage::{RowInput, Storage, Visibility};
        use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

        const TENANT: &str = "tenant-a";

        fn op_id(label: &str) -> OperationId {
            OperationId::parse(label).expect("valid operation id")
        }

        fn schema() -> TableSchema {
            TableSchema::new(
                "docs",
                vec![
                    ColumnDef::new("embedding", ColumnType::Vector(2), false),
                    ColumnDef::new("body", ColumnType::Text, false),
                ],
            )
        }

        /// `id` の行を正規の `insert_typed_row` 経由で投入したうえで、その
        /// metadata（`body` 列のペイロード）だけを不正 UTF-8 へ書き換えた raw
        /// バイト列で直接上書きする（`arena.rs::tests` の次元不一致注入と同じ、
        /// 検証を経由しない生の write トランザクション）。
        fn seed_then_corrupt_body(
            storage: &Storage,
            ctx: &PolicyContext,
            id: u64,
            embedding: [f32; 2],
            seed_label: &str,
        ) {
            crate::tenant::insert_typed_row(
                storage,
                "docs",
                ctx,
                id,
                Visibility::Public,
                &[
                    Value::Vector(embedding.to_vec()),
                    Value::Text("placeholder".to_string()),
                ],
                &op_id(seed_label),
            )
            .expect("seed row before corruption");

            let mut metadata = crate::row_codec::encode_scalar_columns(
                &schema(),
                &[Value::Null, Value::Text("placeholder".to_string())],
            )
            .expect("encode scalar metadata");
            // `metadata` レイアウト: [presence=NULL (embedding列はスキップされる
            // ため実際は body 列の presence から始まる)] presence(1) + len(4 LE) +
            // text_bytes。`encode_scalar_columns` は VECTOR 列をスキップするため
            // 先頭バイトは body 列の presence タグ（`PRESENCE_VALUE`）になる。
            // 末尾のテキストバイトの 1 バイトを不正な UTF-8 継続バイトへ書き換える
            // （宣言長・presence タグは変えないため構造検証自体は通り、UTF-8
            // 検証でのみ失敗する）。
            let last = metadata.len() - 1;
            metadata[last] = 0xFF;

            let encoded = crate::storage::encode_row(&RowInput {
                tenant_id: TENANT,
                visibility: Visibility::Public,
                embedding: &embedding,
                metadata: &metadata,
            })
            .expect("encode corrupted row");

            let write_txn = storage.db().begin_write().expect("begin_write");
            {
                let row_table_name = catalog::user_rows_table_name("docs");
                let mut row_table = write_txn
                    .open_table(catalog::user_rows_table_def(&row_table_name))
                    .expect("open row table");
                row_table
                    .insert((TENANT, id), encoded.as_slice())
                    .expect("overwrite row with corrupted metadata");
            }
            write_txn.commit().expect("commit corrupted row");
        }

        #[test]
        fn corrupted_row_outside_top_k_is_not_detected_and_query_succeeds() {
            let path = unique_db_path("deferred-projection-corrupt-outside-topk");
            let _guard = CleanupGuard(path.clone());
            let storage = Storage::open(&path).expect("open storage");
            storage.create_table(&schema()).expect("create table");
            let ctx = PolicyContext::new(TENANT).expect("valid tenant");

            // id=1 は距離最小（Top-1）、id=2 は破損させたうえで距離最大（Top-k
            // 圏外）に置く。`LIMIT 1` で Top-k に含まれない id=2 の破損が
            // 観測されないことを固定する。
            crate::tenant::insert_typed_row(
                &storage,
                "docs",
                &ctx,
                1,
                Visibility::Public,
                &[
                    Value::Vector(vec![1.0, 0.0]),
                    Value::Text("winner".to_string()),
                ],
                &op_id("outside-topk-1"),
            )
            .expect("insert winning row");
            seed_then_corrupt_body(&storage, &ctx, 2, [0.0, 1.0], "outside-topk-2");

            let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
            let result = core
                .execute_sql(
                    &ctx,
                    "SELECT id, body FROM docs ORDER BY embedding <=> '[1.0,0.0]' LIMIT 1",
                )
                .expect("query must succeed: corrupted row is outside top-k");
            assert_eq!(result.rows.len(), 1);
            assert_eq!(result.rows[0].id, 1);
        }

        #[test]
        fn corrupted_row_inside_top_k_is_rejected_fail_closed() {
            let path = unique_db_path("deferred-projection-corrupt-inside-topk");
            let _guard = CleanupGuard(path.clone());
            let storage = Storage::open(&path).expect("open storage");
            storage.create_table(&schema()).expect("create table");
            let ctx = PolicyContext::new(TENANT).expect("valid tenant");

            // id=1 を破損させたうえで距離最小（Top-1 圏内）に置く。
            seed_then_corrupt_body(&storage, &ctx, 1, [1.0, 0.0], "inside-topk-1");
            crate::tenant::insert_typed_row(
                &storage,
                "docs",
                &ctx,
                2,
                Visibility::Public,
                &[
                    Value::Vector(vec![0.0, 1.0]),
                    Value::Text("loser".to_string()),
                ],
                &op_id("inside-topk-2"),
            )
            .expect("insert losing row");

            let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
            let err = core
                .execute_sql(
                    &ctx,
                    "SELECT id, body FROM docs ORDER BY embedding <=> '[1.0,0.0]' LIMIT 1",
                )
                .expect_err("query must fail: corrupted row is inside top-k");
            assert!(
                matches!(err, SqlSurfaceError::Internal { .. }),
                "corruption must be rejected fail-closed as an internal error, got {err:?}"
            );
        }
    }

    /// Issue #2121: クエリ時 BM25 パラメータの不正は入力起因の `22000`（固定文言・値を含めない）。
    #[test]
    fn invalid_bm25_params_map_to_22000() {
        let cfg = hybrid::RrfConfig::default();
        let e = map_hybrid_error(
            HybridError::Sparse(SparseError::InvalidParams { k1: 1e308, b: 0.5 }),
            &cfg,
        );
        assert_eq!(e.wire_code(), "22000");
        assert!(!e.to_string().contains("1e308"));
    }
}
