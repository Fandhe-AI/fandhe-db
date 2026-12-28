//! 集計 SELECT（`GROUP BY` なし・単一行結果、SQL-13）の実行本体。
//! `GROUP BY` ありの複数行実行は [`crate::sql::group_by::execute_grouped_aggregate`]
//! （SQL-14）が担い、[`execute_aggregate_with_group_limits`] は `BoundAggregate::group_by`
//! の有無で振り分けるだけの薄い分岐を持つ。[`execute_aggregate`] は engine クレート外向けの
//! 公開ラッパーで、`execute_aggregate_with_cache` へキャッシュ `None` で委譲するのみ。
//!
//! [`crate::sql::parser::bind_aggregate`] が返す [`crate::sql::parser::BoundAggregate`] を受け取り、
//! 対象テーブルの行テーブル（`user_rows/{table}`）を**ストリーミングで**（行ごとに判定・集約・
//! 破棄する O(1) メモリで）走査して単一行の [`crate::sql::exec::QueryResult`] を組み立てる。
//! `core.rs::EngineCore::execute_sql_in_session` の `Statement::Aggregate` アームから呼ばれる。
//!
//! [`crate::arena::VectorArena`] は使わない: アリーナはスキーマに `VECTOR` 列が必須
//! （`validated_vector_dim_in_txn`）で可視行の embedding を全件バッファへ確保するため、
//! `VECTOR` 列を持たないテーブルの集計（SQL-13 の要求）や大規模テーブルの `COUNT(*)` には
//! 過剰かつ非対応である。
//!
//! RLS 適用順序は [`crate::arena`] の走査ループと同一の規約（`.claude/rules/security.md`
//! 「テナント境界（P0）」）: 行ヘッダから `tenant_id`・`visibility`・本体デコード再開オフセットを
//! 取り出し（[`crate::storage::decode_row_header`]）、[`crate::policy::PolicyContext::is_visible`]
//! が `false` を返す行は embedding・metadata を一切デコードせずスキップする。可視行は物理キー側
//! `tenant_id`（`key_tenant`）とヘッダ側 `tenant_id` の整合検査（TABLE-12。
//! `storage::verify_row_key_tenant`）を `tier` に関わらず必ず経てから、クエリが参照する
//! データだけを段階的にデコードして SCALAR 段（`WHERE`）・集計へ進む
//! （[`ReferencedColumns`]・[`DecodeTier`] 参照）。`DecodeTier::Embedding` はヘッダのオフセットを
//! 引き継いで本体のみをデコードし（[`crate::storage::decode_row_body_into`]。スクラッチ再利用で
//! ヘッダの二重デコード・行ごとの `Vec<f32>` 新規確保を避ける）、`DecodeTier::Fast`・
//! `DecodeTier::DimAndScalar` は `storage::decode_row_dim_and_metadata_borrowed`
//! （ヒープ確保を伴わない構造検証。embedding 自体は `Vec<f32>` へ確保しない）を必ず通す
//! （`Fast` が構造検証を省略すると破損した可視行を集計結果へ含める fail-open になるため）。
//! `COUNT` 等の集計値から他テナント行の存在・件数を推測できないという契約（RLS-7・RLS-8）は
//! 「不可視行は集約対象に一切現れない」という走査自体の構造で担保し、デコード段階の縮小は
//! これに手を加えない（可視性判定・TABLE-12 の整合検査・metadata の構造検証は全 tier で常に行う）。

use crate::catalog::{self, TableSchema};
use crate::declarative_filter;
use crate::policy::PolicyContext;
use crate::row_codec;
use crate::sql::aggregate_input::{eval_aggregate_input, AggregateRowValue, CountOnlyKind};
use crate::sql::allowlist::{AggregateFunc, SqlSurfaceError};
use crate::sql::exec::{Cell, ColumnMeta, QueryResult, ResultRow};
use crate::sql::expr_program::StackValue;
use crate::sql::parser::{AggregateInput, BoundAggregate};
use crate::sql::udf_call::{self, BoundExpr, ExprValue};
use crate::storage::rowid::hit_id_for_response;
use crate::storage::{self, StorageError};
use redb::ReadableTable;

/// 整数・`id` の AVG の列メタ型（Issue #2270・TABLE-13）。wire の typmod は numeric で常に
/// -1 のため scale は外部に出ないが、0 以外にして整数 numeric 扱い
/// （`subquery` の scale 0 判定）を避ける。セルの実 scale は値ごとに変わる。
pub(crate) const AVG_INTEGER_RESULT_TYPE: crate::catalog::ColumnType =
    crate::catalog::ColumnType::Numeric {
        precision: crate::numeric::MAX_PRECISION,
        scale: 16,
    };

/// 整数 AVG の確定セル。累積（`finish`）と同じ規則を `const_select` と共有する。
/// 38 桁超過は 22003、内部不変条件違反は XX000（fail-closed）。
fn integer_avg_cell(sum: i128, count: u64) -> Result<Cell, SqlSurfaceError> {
    match crate::numeric::avg_integer(sum, count) {
        Ok(d) => Ok(Cell::Numeric(d)),
        Err(crate::numeric::NumericError::OutOfRange) => {
            Err(SqlSurfaceError::numeric_out_of_range(
                "AVG(integer) exceeds the maximum supported precision",
            ))
        }
        Err(_) => Err(accumulator_bug("AVG(integer) produced an invalid result")),
    }
}

/// 型不整合・NULL 契約違反等の意味論的問題ではなく、`bind_aggregate` の型検査を
/// 通過したはずの `(AggregateFunc, AggregateInput)` の組み合わせが
/// [`Accumulator::new`] の網羅から漏れていた場合に返す（実装バグの検出用。
/// untrusted 入力起因ではないため `wire_code` は `XX000`）。
pub(crate) fn accumulator_bug(detail: &str) -> SqlSurfaceError {
    SqlSurfaceError::Internal {
        detail: format!("aggregate accumulator/input type mismatch: {detail}"),
    }
}

/// 単一行集計（`GROUP BY` なし）の既定の結果バイト予算。
/// `crate::sql::scan::MAX_SCAN_RESULT_BYTES`・
/// `crate::sql::cursor::MAX_CURSOR_BYTES_PER_SESSION` と同方針で、通常の
/// （カーソル非経由の）集計呼び出しでは既存の実挙動を変えない十分大きな値を既定
/// とし、[`crate::sql::cursor`] の `DECLARE` 経由の呼び出しだけがより小さい予算
/// （[`crate::sql::cursor::MAX_CURSOR_BYTES_PER_SESSION`]）を明示的に渡す。
pub(crate) const MAX_AGGREGATE_RESULT_BYTES: usize = crate::arena::MAX_ARENA_TOTAL_BYTES;

/// [`accumulate_text_budget`] の予算超過 detail 文言（[`is_aggregate_text_budget_error`]
/// が照合する）。
const AGGREGATE_TEXT_BUDGET_EXCEEDED_DETAIL: &str = "aggregate result exceeds capacity";
/// 同上。`checked_add` のオーバーフロー側の detail 文言。
const AGGREGATE_TEXT_BUDGET_OVERFLOW_DETAIL: &str = "aggregate text budget accounting overflowed";

/// `err` が [`accumulate_text_budget`] の予算超過（処理順序に依存しうる一時的な
/// 超過）かを判定する。
///
/// `MIN`/`MAX(<TEXT 列>)` の保持文字列は後続行でより短い極値へ更新されると縮小する
/// ため、途中の最大値は行の処理順序に依存する。索引経路の候補順と全走査の物理行順が
/// 異なると、同じ最終結果でも索引経路だけが途中で予算を超えて失敗しうる——索引選択
/// によってクエリの成否が変わってはならない（`sql::group_by::
/// is_text_accumulator_budget_error` と同じ理由・同じ設計）ため、索引経路は
/// この超過を検出したら結果を破棄して全走査（処理順序に依存しない基準実装）へ
/// 退避する。
fn is_aggregate_text_budget_error(err: &SqlSurfaceError) -> bool {
    matches!(
        err,
        SqlSurfaceError::PayloadTooLarge { detail }
            if detail == AGGREGATE_TEXT_BUDGET_EXCEEDED_DETAIL
                || detail == AGGREGATE_TEXT_BUDGET_OVERFLOW_DETAIL
    )
}

/// `MIN`/`MAX(<TEXT 列>)` 集計項目（[`Accumulator::TextMin`]/[`Accumulator::TextMax`]）
/// がクエリ全体で保持する文字列の累計バイト数を、呼び出し元が指定する
/// `max_result_bytes` 予算で頭打ちにする。
/// `GROUP BY` なしの単一行集計は項目ごとに高々 1 本の `String` しか保持しないが
/// （[`Accumulator::text_len`] ドキュメント参照）、最大
/// [`crate::sql::allowlist::MAX_AGGREGATE_ITEMS`]（32）項目がそれぞれ独立した
/// `TEXT` 列（1 列あたり最大 [`crate::row_codec::MAX_TEXT_FIELD_LEN`]＝4 MiB）の
/// 極値を同時に保持しうるため、項目数だけでは有界にならない
/// （`sql::group_by::accumulate_row` の `MAX_TEXT_ACCUMULATOR_TOTAL_BYTES` と同じ
/// 「クエリ全体での累計」という考え方を、`GROUP BY` なしの単一行経路にも適用する）。
/// `before`／`after` の比較により、より短い極値への更新（保持量の縮小）を正しく
/// 減算し、正常なクエリを誤って予算超過にしない（`sql::group_by::accumulate_row`
/// と同方針）。
///
/// 超過時の detail は [`AGGREGATE_TEXT_BUDGET_EXCEEDED_DETAIL`]／
/// [`AGGREGATE_TEXT_BUDGET_OVERFLOW_DETAIL`]。より短い極値への更新で縮小しうる
/// ため途中の最大値は処理順序に依存し、索引経路（[`try_scalar_index_aggregate`]）は
/// この超過を検出したら全走査へ退避する（[`is_aggregate_text_budget_error`] 参照）。
fn accumulate_text_budget(
    before: usize,
    after: usize,
    total_text_accumulator_bytes: &mut usize,
    max_result_bytes: usize,
) -> Result<(), SqlSurfaceError> {
    if after > before {
        let delta = after - before;
        *total_text_accumulator_bytes = total_text_accumulator_bytes
            .checked_add(delta)
            .ok_or_else(|| {
                SqlSurfaceError::payload_too_large(AGGREGATE_TEXT_BUDGET_OVERFLOW_DETAIL)
            })?;
        if *total_text_accumulator_bytes > max_result_bytes {
            return Err(SqlSurfaceError::payload_too_large(
                AGGREGATE_TEXT_BUDGET_EXCEEDED_DETAIL,
            ));
        }
    } else if after < before {
        let delta = before - after;
        *total_text_accumulator_bytes = total_text_accumulator_bytes
            .checked_sub(delta)
            .ok_or_else(|| accumulator_bug("aggregate text budget accounting underflowed"))?;
    }
    Ok(())
}

/// 単一行集計の文全体の TEXT 状態予算を、項目の構成から事前に決める（SQL-57）。
/// `string_agg` が 1 項目でもあれば、観測順や `string_agg` の保持量に依らず全項目
/// （`MIN`/`MAX(TEXT)` を含む）の累計へ [`crate::sql::string_agg::MAX_STRING_AGG_STATEMENT_BYTES`]
/// を適用する（単一行集計の既定予算 1 GiB は項目 32 個 × 状態上限を許すため安全でない）。
fn statement_text_budget(accumulators: &[Accumulator], max_result_bytes: usize) -> usize {
    let mut budget = max_result_bytes;
    if accumulators
        .iter()
        .any(|a| matches!(a, Accumulator::StringAgg(_)))
    {
        budget = budget.min(crate::sql::string_agg::MAX_STRING_AGG_STATEMENT_BYTES);
    }
    // `array_agg`（SQL-57・Issue #1801）も同じ理由で文全体の状態を頭打ちにする。
    if accumulators
        .iter()
        .any(|a| matches!(a, Accumulator::ArrayAgg(_)))
    {
        budget = budget.min(crate::sql::array_agg::MAX_ARRAY_AGG_STATEMENT_BYTES);
    }
    budget
}

#[cfg(test)]
thread_local! {
    /// テスト専用: `distinct_footprint` の呼び出し回数（Issue #1488。DISTINCT を含まない
    /// 集計で呼ばれないことの固定用。並列テスト対策でスレッドローカル）。
    static DISTINCT_FOOTPRINT_CALLS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// `Accumulator::observe` 1 回分の呼び出しと、`MIN`/`MAX(<TEXT 列>)`・
/// `COUNT(DISTINCT)`（SQL-25 (c)・TASK-209）の両方の累計予算判定をまとめた
/// 薄いヘルパ。`sql::aggregate` 内の 3 つの observe 呼び出し箇所
/// （`execute_aggregate_with_cache` の Fast 経路・全走査、
/// `observe_candidate_slots`）が共有する（`sql::group_by::accumulate_row` は
/// 独自のグループキー累計・`ResultBudget` 判定を持つため別実装のまま）。
/// `COUNT(DISTINCT)` は [`Accumulator::observe_distinct`] が新規キー 1 件の確定時のみ
/// [`crate::sql::distinct::DistinctBudget::charge`] を呼ぶ（既存キーへの再ヒットでは
/// 計上しない。Issue #1488）。`string_agg`／`array_agg` の DISTINCT 状態は
/// [`Accumulator::distinct_footprint`] の before/after 差分で計上する。DISTINCT 系を
/// 含まないクエリは [`ObserveBudgetPlan`] により [`observe_light`] へ振り分けられる。
///
/// 集計セル単位（行 × 項目）のホットループから呼ばれ、呼び出し層自体が
/// 支配的コストだったため `#[inline(always)]` を付ける（Issue #1487）。
/// 3 箇所の判定（FILTER 短絡・TEXT 予算・`COUNT(DISTINCT)` 予算）は fail-closed
/// 契約に直結するので、手での展開による重複は避けて本ヘルパを共有し続ける。
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn observe_with_budgets(
    accumulator: &mut Accumulator,
    item: &crate::sql::parser::BoundAggregateItem,
    id: u64,
    vector: &RowVector<'_>,
    scanned: &[Option<row_codec::ScalarRef<'_>>],
    scratch: &mut Vec<StackValue>,
    total_text_accumulator_bytes: &mut usize,
    max_result_bytes: usize,
    distinct_budget: &mut crate::sql::distinct::DistinctBudget,
) -> Result<(), SqlSurfaceError> {
    // SQL-57・Issue #1806: `FILTER (WHERE ...)` が偽・NULL の行はこの項目のアキュムレータへ
    // 入れない（他の項目・文の `WHERE`・RLS には影響しない）。
    if let Some(filter) = &item.filter {
        if !item_filter_matches(filter, id, vector, scanned, scratch)? {
            return Ok(());
        }
    }
    let input = &item.input;
    // Issue #1488: `COUNT(DISTINCT)` は専用経路で観測し、新規キー確定時にその場で
    // `DistinctBudget` へ計上する（footprint の before/after 差分は不要）。
    // 状態は `CountDistinct` の集合のみで `text_len` は常に 0 のため TEXT 予算の判定は不要。
    if accumulator.uses_distinct_path() {
        return accumulator.observe_distinct(input, id, vector, scanned, scratch, distinct_budget);
    }
    let text_before = accumulator.text_len();
    let (entries_before, bytes_before) = accumulator.distinct_footprint();
    accumulator.observe(input, id, vector, scanned, scratch)?;
    let text_after = accumulator.text_len();
    accumulate_text_budget(
        text_before,
        text_after,
        total_text_accumulator_bytes,
        max_result_bytes,
    )?;
    let (entries_after, bytes_after) = accumulator.distinct_footprint();
    if entries_after > entries_before {
        let delta = bytes_after
            .checked_sub(bytes_before)
            .ok_or_else(|| accumulator_bug("DISTINCT footprint bytes decreased unexpectedly"))?;
        distinct_budget.charge(delta)?;
    }
    Ok(())
}

/// クエリ単位で 1 回だけ作る「DISTINCT 系の予算計上が要るか」の計画（Issue #1488）。
/// `execute_aggregate_with_cache`／`observe_candidate_slots` が行ループの外で作り、
/// 行ごとに [`observe_with_budgets`]（重い経路）と [`observe_light`]（軽量経路）を選ぶ。
/// 判定は fail-closed 側に倒す: `item.distinct` か DISTINCT footprint を持ち得る
/// アキュムレータ（`CountDistinct`・`StringAgg`・`ArrayAgg`）が 1 つでもあれば重い経路。
#[derive(Clone, Copy)]
struct ObserveBudgetPlan {
    needs_distinct_budget: bool,
}

impl ObserveBudgetPlan {
    fn new(items: &[crate::sql::parser::BoundAggregateItem], accumulators: &[Accumulator]) -> Self {
        let needs_distinct_budget = items.iter().any(|item| item.distinct)
            || accumulators.iter().any(|a| {
                matches!(
                    a,
                    Accumulator::CountDistinct(_)
                        | Accumulator::DistinctFold(_)
                        | Accumulator::StringAgg(_)
                        | Accumulator::ArrayAgg(_)
                )
            });
        Self {
            needs_distinct_budget,
        }
    }
}

/// DISTINCT 系の予算計上が不要なクエリ（[`ObserveBudgetPlan`]）向けの軽量版
/// （FILTER → `observe` → `text_len` 差分）。`distinct_footprint` を呼ばない。
/// 判定順・SQLSTATE は [`observe_with_budgets`] の DISTINCT 以外の部分と同一。
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn observe_light(
    accumulator: &mut Accumulator,
    item: &crate::sql::parser::BoundAggregateItem,
    id: u64,
    vector: &RowVector<'_>,
    scanned: &[Option<row_codec::ScalarRef<'_>>],
    scratch: &mut Vec<StackValue>,
    total_text_accumulator_bytes: &mut usize,
    max_result_bytes: usize,
) -> Result<(), SqlSurfaceError> {
    if let Some(filter) = &item.filter {
        if !item_filter_matches(filter, id, vector, scanned, scratch)? {
            return Ok(());
        }
    }
    let text_before = accumulator.text_len();
    accumulator.observe(&item.input, id, vector, scanned, scratch)?;
    let text_after = accumulator.text_len();
    accumulate_text_budget(
        text_before,
        text_after,
        total_text_accumulator_bytes,
        max_result_bytes,
    )
}

/// 集計項目の `FILTER (WHERE ...)` を 1 行について評価する（SQL-57・Issue #1806）。
/// 全走査・Fast 経路・索引候補経路（[`observe_with_budgets`]）と `GROUP BY` 経路
/// （`sql::group_by::accumulate_row`）が共有する唯一の評価点で、文の `WHERE` の SCALAR 段
/// と同じ意味論（宣言的フィルタ → 式述語〔`Bool(true)` のみ通過。偽・NULL は除外〕→ OR 群）。
/// 呼び出し時点で可視性判定（RLS）と文の `WHERE` は通過済みであり、本関数はそれらを
/// 緩めない。FILTER が embedding を参照するのに `vector.values` が `None` の場合は、
/// 参照列の導出漏れ（実装バグ）として `XX000` で fail-closed にする。
pub(crate) fn item_filter_matches(
    filter: &crate::sql::parser::BoundAggregateFilter,
    id: u64,
    vector: &RowVector<'_>,
    scanned: &[Option<row_codec::ScalarRef<'_>>],
    scratch: &mut Vec<StackValue>,
) -> Result<bool, SqlSurfaceError> {
    if !declarative_filter::matches_all(&filter.metadata_filters, scanned) {
        return Ok(false);
    }
    for (expr, program) in filter.expr_filters.iter().zip(&filter.expr_filter_programs) {
        let embedding: &[f32] = if udf_call::references_embedding(expr) {
            vector.values.ok_or_else(|| {
                accumulator_bug(
                    "FILTER expression references the VECTOR column but it was not decoded",
                )
            })?
        } else {
            &[]
        };
        match program.eval(id, embedding, scanned, scratch)? {
            ExprValue::Bool(true) => {}
            ExprValue::Bool(false) | ExprValue::Null => return Ok(false),
            _ => {
                return Err(SqlSurfaceError::invalid_input(
                    "FILTER expression did not evaluate to a boolean",
                ))
            }
        }
    }
    for group in &filter.or_filters {
        let embedding: &[f32] = if group.references_embedding() {
            vector.values.ok_or_else(|| {
                accumulator_bug(
                    "FILTER expression references the VECTOR column but it was not decoded",
                )
            })?
        } else {
            &[]
        };
        if !group.matches(scanned, id, embedding, vector.dim as usize, scratch)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// 可視行 1 件から取り出した `VECTOR` 列の値のビュー（Issue #350）。
/// [`ReferencedColumns::needs_embedding`] に応じて呼び出し元（`execute_aggregate`・
/// `sql::group_by::execute_grouped_aggregate`）が `values` を実際にデコード済みの
/// embedding（`Some`）か、デコードを省略した状態（`None`。`dim` のみ既知）かで
/// 埋め分ける。`dim > 0` は「`VECTOR` 列が NULL でない」を表す（
/// `storage::Row::embedding` が空 = 未設定という既存契約の dim 版）。ファストパス
/// （[`DecodeTier::Fast`]）でも `dim` は `decode_row_dim_and_metadata_borrowed`
/// による構造検証込みの実値を持つ（破損行を fail-open
/// で見逃さないため。値自体はファストパス到達条件
/// （`VectorColumnPresence`/`ScalarExpr` 系項目を含まない）により集計結果へは
/// 影響しない）。
pub(crate) struct RowVector<'a> {
    pub(crate) dim: u32,
    pub(crate) values: Option<&'a [f32]>,
}

/// [`BoundAggregate`] が実際に参照する列集合（Issue #350）。行走査ループが
/// 可視行 1 件ごとにどこまでデコードすべきか（[`DecodeTier`]）を決めるために
/// 束縛結果から一度だけ導出する。
///
/// `embedding` へのアクセスは束縛段で [`BoundExpr::VectorRef`] に一元化されている
/// （`sql::udf_call::eval` 参照）ため、`references_embedding` による式木の再帰走査は
/// 過小評価が起きない精密判定になる。判定に自信が持てない新 variant が将来
/// `BoundExpr` へ追加された場合は、`references_embedding` 側の非網羅 `match`（`_`
/// パターン禁止）がコンパイルエラーとして検出する設計にしてあり、ここで黙って
/// 「デコード不要」側に倒れることはない。
pub(crate) struct ReferencedColumns {
    /// `schema.columns` と同じ長さ。[`row_codec::scan_scalar_columns_masked`] へ
    /// そのまま渡すマスク。
    scalar_mask: Vec<bool>,
    /// `ScalarExpr` 項目または `expr_filters`（`WHERE`）の式木が embedding へ
    /// 到達する場合に `true`。
    needs_embedding: bool,
    /// `VectorColumnPresence`（`COUNT(<VECTOR 列>)`）項目がある場合に `true`
    /// （embedding 自体は不要・dim のみ必要）。
    needs_vector_presence: bool,
    /// `TextColumn` 項目・`metadata_filters`・`GROUP BY` キー列のいずれかが
    /// スカラー列を参照する場合に `true`。`scalar_mask` への反映（`get_mut`）が
    /// 範囲外インデックスで黙って無視された場合でも、この値は参照の有無を
    /// 直接記録するため `any_scalar_column_referenced()`（`scalar_mask` 経由の
    /// 間接判定）だけに依存せず `DecodeTier::Fast` の誤選択を防ぐ。
    has_scalar_reference: bool,
}

impl ReferencedColumns {
    /// `items`・`metadata_filters`・`expr_filters` に加え、`GROUP BY` キー列
    /// （`extra_scalar_indices`。SQL-25 (d) で複数列 `GROUP BY` に対応するため
    /// `Option<usize>` からスライスへ拡張した。`GROUP BY` なしの単一行集計では
    /// 空スライス）から参照列集合を導出する。
    pub(crate) fn derive(
        schema: &TableSchema,
        items: &[crate::sql::parser::BoundAggregateItem],
        metadata_filters: &[declarative_filter::MetadataFilter],
        expr_filters: &[BoundExpr],
        or_filters: &[crate::sql::where_tree::BoundOrGroup],
        extra_scalar_indices: &[usize],
    ) -> Self {
        let mut scalar_mask = vec![false; schema.columns.len()];
        let mut needs_embedding = false;
        let mut needs_vector_presence = false;
        let mut has_scalar_reference = false;

        for item in items {
            // SQL-57・Issue #1806: `FILTER (WHERE ...)` の参照列・embedding を文の `WHERE`
            // と同じ手順で反映する（漏れると縮小デコードした行で条件が NULL と取り違えられ、
            // 黙った誤集計になる）。FILTER つき項目があれば `has_scalar_reference` を立て、
            // 行を観測しない `DecodeTier::Fast`（visible cache 経路）を構造的に選ばせない。
            if let Some(filter) = &item.filter {
                has_scalar_reference = true;
                if filter.mark_referenced(&mut scalar_mask) {
                    needs_embedding = true;
                }
            }
            match &item.input {
                AggregateInput::TextColumn(index)
                | AggregateInput::CollatedTextColumn { index, .. }
                | AggregateInput::BooleanColumn(index)
                | AggregateInput::DateColumn(index)
                | AggregateInput::TimestampColumn(index)
                | AggregateInput::TimeColumn(index)
                | AggregateInput::IntervalColumn(index)
                | AggregateInput::TimestampTzColumn(index)
                | AggregateInput::ArrayColumn(index)
                | AggregateInput::ByteaColumn(index)
                | AggregateInput::JsonColumn(index)
                | AggregateInput::EnumColumn(index)
                | AggregateInput::UuidColumn(index)
                | AggregateInput::IntegerColumn(index)
                | AggregateInput::SmallIntColumn(index)
                | AggregateInput::BigIntColumn(index)
                | AggregateInput::RealColumn(index)
                | AggregateInput::DoubleColumn(index) => {
                    has_scalar_reference = true;
                    if let Some(slot) = scalar_mask.get_mut(*index) {
                        *slot = true;
                    }
                }
                AggregateInput::NumericColumn { index, .. } => {
                    has_scalar_reference = true;
                    if let Some(slot) = scalar_mask.get_mut(*index) {
                        *slot = true;
                    }
                }
                AggregateInput::ScalarExpr { source, .. } => {
                    if udf_call::references_embedding(source) {
                        needs_embedding = true;
                    }
                    // Issue #919・SQL-26: 集計関数引数（`ScalarExpr`）の返り値は
                    // `ExprType::Scalar` だが、その部分式が `TEXT` 列を参照する
                    // ことはある（例: `SUM(LENGTH(text_col))`）。`scalar_mask` へ
                    // 反映し損ねると評価時に行スカラービュー（`row_scalars`）から読めず
                    // fail-closed の `Internal` エラーへ縮退してしまう
                    // （黙った誤集計ではなく安全側の拒否だが、正当なクエリを
                    // 常に失敗させる回帰になる。§3-7 の他呼び出し元と同じ契約）。
                    if udf_call::mark_referenced_scalar_columns(source, &mut scalar_mask) {
                        has_scalar_reference = true;
                    }
                }
                // SQL-57・Issue #1805: `bool_and` 系の比較式引数も `ScalarExpr` と同じ導出を行う
                // （漏れると縮小デコードした行で列が NULL と取り違えられ結果が黙って誤る）。
                // SQL-57・Issue #1809: 非スカラー式（`TypedExpr`）も同じ導出が必須。
                AggregateInput::BoolExpr { source, .. }
                | AggregateInput::TypedExpr { source, .. } => {
                    if udf_call::references_embedding(source) {
                        needs_embedding = true;
                    }
                    if udf_call::mark_referenced_scalar_columns(source, &mut scalar_mask) {
                        has_scalar_reference = true;
                    }
                }
                AggregateInput::VectorColumnPresence => needs_vector_presence = true,
                // SQL-72 (3)・Issue #2038: 埋め込みの値が必要（dim 判定だけでは足りない）。
                AggregateInput::VectorColumn { .. } => needs_embedding = true,
                // 式は `ScalarExpr` と同じ導出（漏れると全クエリが `accumulator_bug` になる）。
                AggregateInput::VectorExpr { source, .. } => {
                    if udf_call::references_embedding(source) {
                        needs_embedding = true;
                    }
                    if udf_call::mark_referenced_scalar_columns(source, &mut scalar_mask) {
                        has_scalar_reference = true;
                    }
                }
                // SQL-57: 値・区切り・内側 ORDER BY の参照列をすべて反映する（漏れると
                // 列を縮小デコードした行で式が NULL と取り違えられる／内部エラーになる）。
                AggregateInput::StringAgg(inp) => {
                    let mut exprs: Vec<&BoundExpr> = vec![&inp.value.source, &inp.delimiter.source];
                    for key in &inp.keys {
                        match &key.source {
                            crate::sql::parser::StringAggKeySource::Column { index, .. } => {
                                has_scalar_reference = true;
                                if let Some(slot) = scalar_mask.get_mut(*index) {
                                    *slot = true;
                                }
                            }
                            crate::sql::parser::StringAggKeySource::Expr { source, .. } => {
                                exprs.push(source)
                            }
                            crate::sql::parser::StringAggKeySource::Value
                            | crate::sql::parser::StringAggKeySource::Delimiter
                            | crate::sql::parser::StringAggKeySource::Id => {}
                        }
                    }
                    for expr in exprs {
                        if udf_call::references_embedding(expr) {
                            needs_embedding = true;
                        }
                        if udf_call::mark_referenced_scalar_columns(expr, &mut scalar_mask) {
                            has_scalar_reference = true;
                        }
                    }
                }
                // SQL-57・Issue #1801: 裸の列の要素は `BoundExpr` を通らないため列の mask を
                // 明示的に立てる（漏れると列のデコードが省かれ、要素が黙って NULL になる）。
                AggregateInput::ArrayAgg(inp) => {
                    let mut exprs: Vec<&BoundExpr> = Vec::new();
                    match &inp.value {
                        crate::sql::parser::ArrayAggValue::Column { index } => {
                            has_scalar_reference = true;
                            if let Some(slot) = scalar_mask.get_mut(*index) {
                                *slot = true;
                            }
                        }
                        crate::sql::parser::ArrayAggValue::Expr { source, .. } => {
                            exprs.push(source)
                        }
                    }
                    for key in &inp.keys {
                        match &key.source {
                            crate::sql::parser::StringAggKeySource::Column { index, .. } => {
                                has_scalar_reference = true;
                                if let Some(slot) = scalar_mask.get_mut(*index) {
                                    *slot = true;
                                }
                            }
                            crate::sql::parser::StringAggKeySource::Expr { source, .. } => {
                                exprs.push(source)
                            }
                            crate::sql::parser::StringAggKeySource::Value
                            | crate::sql::parser::StringAggKeySource::Delimiter
                            | crate::sql::parser::StringAggKeySource::Id => {}
                        }
                    }
                    for expr in exprs {
                        if udf_call::references_embedding(expr) {
                            needs_embedding = true;
                        }
                        if udf_call::mark_referenced_scalar_columns(expr, &mut scalar_mask) {
                            has_scalar_reference = true;
                        }
                    }
                }
                AggregateInput::AllVisible
                | AggregateInput::IdU64
                | AggregateInput::GroupingKeys(_) => {}
            }
        }
        if !metadata_filters.is_empty() {
            has_scalar_reference = true;
        }
        for filter in metadata_filters {
            if let Some(slot) = scalar_mask.get_mut(filter.column_index()) {
                *slot = true;
            }
        }
        for expr in expr_filters {
            if udf_call::references_embedding(expr) {
                needs_embedding = true;
            }
            // Issue #919・SQL-26: `WHERE` の式述語が参照する `TEXT` 列も
            // `scalar_mask` へ反映する（`sql::scan::decode_tier_for` と同じ理由。
            // マスク外参照を実 NULL と取り違えない fail-closed 契約）。
            if udf_call::mark_referenced_scalar_columns(expr, &mut scalar_mask) {
                has_scalar_reference = true;
            }
        }
        if !extra_scalar_indices.is_empty() {
            has_scalar_reference = true;
        }
        for &index in extra_scalar_indices {
            if let Some(slot) = scalar_mask.get_mut(index) {
                *slot = true;
            }
        }
        // TASK-208・SQL-24（Issue #912）: `WHERE` の OR 群が参照する列・embedding
        // も同様に反映する（`metadata_filters`／`expr_filters` と同じ理由。
        // security.md「不安全な設計」対応）。
        if !or_filters.is_empty() {
            has_scalar_reference = true;
        }
        for group in or_filters {
            group.visit_column_indices(&mut |idx| {
                if let Some(slot) = scalar_mask.get_mut(idx) {
                    *slot = true;
                }
            });
            if group.references_embedding() {
                needs_embedding = true;
            }
        }

        ReferencedColumns {
            scalar_mask,
            needs_embedding,
            needs_vector_presence,
            has_scalar_reference,
        }
    }

    /// 利用者ポリシー（RLS-13・Issue #2276）が参照する列・embedding を反映する。漏れると縮小デコードした行で
    /// ポリシー式が列を NULL と取り違え、ポリシーの判定が黙って誤る（fail-open になりうる）。
    pub(crate) fn include_policy(&mut self, policy: &crate::sql::row_policy::BoundRowPolicy) {
        let needs = policy.mark_needs(&mut self.scalar_mask);
        if needs.scalar {
            self.has_scalar_reference = true;
        }
        if needs.embedding {
            self.needs_embedding = true;
        }
    }

    /// `GROUP BY` 式キー（Issue #1817・SQL-58）が参照する列・embedding を反映する。
    /// `sql::group_by::execute_grouped_aggregate` が [`Self::derive`] の直後に呼ぶ。漏れると縮小
    /// デコードした行でキー式が列を NULL と取り違え、黙って誤ったグループ化になる。
    pub(crate) fn include_group_key_exprs<'e>(
        &mut self,
        exprs: impl Iterator<Item = &'e BoundExpr>,
    ) {
        for expr in exprs {
            if udf_call::references_embedding(expr) {
                self.needs_embedding = true;
            }
            if udf_call::mark_referenced_scalar_columns(expr, &mut self.scalar_mask) {
                self.has_scalar_reference = true;
            }
        }
    }

    /// `DecodeTier::Fast` 選択可否の判定に使う。`scalar_mask`（`get_mut` が
    /// 範囲外インデックスで無視された場合に値が反映されない可能性がある）
    /// ではなく `has_scalar_reference`（参照の有無を直接記録した値）を主とし、
    /// 両者いずれかが立っていれば `true` を返す fail-closed 判定にする。
    fn any_scalar_column_referenced(&self) -> bool {
        self.has_scalar_reference || self.scalar_mask.iter().any(|&wanted| wanted)
    }

    pub(crate) fn scalar_mask(&self) -> &[bool] {
        &self.scalar_mask
    }

    pub(crate) fn needs_embedding(&self) -> bool {
        self.needs_embedding
    }
}

/// 可視行 1 件のデコード段階（Issue #350: embedding 非参照集計のデコードスキップと
/// 必要列限定デコード）。段階が進むほどデコードコストが増える（`Fast` <
/// `DimAndScalar` < `Embedding`）。可視性判定・TABLE-12 のキー/ヘッダ tenant 整合
/// 検査はどの段階でも必ず行う（この列挙自体はデコード「範囲」だけを制御し、RLS 段の
/// 順序・全行実行には関与しない）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DecodeTier {
    /// `COUNT(*)`・`COUNT(id)`・`SUM`/`AVG`/`MIN`/`MAX(id)` のみ・`WHERE` 述語なし・
    /// `GROUP BY` なしの場合に限り選択する（受入条件 3。単一行集計
    /// 〔`execute_aggregate`〕専用で、`GROUP BY` はグループキー列を必ず読む必要が
    /// あるため到達しない）。dim・metadata の構造検証は `DimAndScalar` と同じ
    /// `decode_row_dim_and_metadata_borrowed` を通す
    /// （破損した可視行を fail-open で集計へ含めない）。`DimAndScalar` との
    /// 違いは metadata の `&str` 化・保持（`scan_scalar_columns_masked`）を
    /// 省略する点のみ。
    Fast,
    /// dim・metadata（マスク済み `scan_scalar_columns_masked`）まで。embedding は
    /// 構造検証のみで `Vec<f32>` へ確保しない
    /// （[`storage::decode_row_dim_and_metadata_borrowed`]）。
    DimAndScalar,
    /// embedding を含む完全デコード（[`storage::decode_row_embedding_and_metadata_into`]）。
    Embedding,
}

/// 単一行集計（`GROUP BY` なし）の [`DecodeTier`] 選択本体。`ReferencedColumns` が
/// スカラー型（INTEGER〜ENUM。TABLE-13）の列参照も `scalar_mask`／`has_scalar_reference`
/// へ一律に反映するため、本関数は型ごとの分岐を持たず `DimAndScalar` に収まる
/// （embedding をデコードしない）。
pub(crate) fn select_decode_tier(
    referenced: &ReferencedColumns,
    has_expr_filters: bool,
) -> DecodeTier {
    if referenced.needs_embedding {
        DecodeTier::Embedding
    } else if referenced.needs_vector_presence
        || referenced.any_scalar_column_referenced()
        || has_expr_filters
    {
        DecodeTier::DimAndScalar
    } else {
        // `WHERE`（`metadata_filters`・`expr_filters` いずれも空）・`VECTOR` 列
        // 参照・スカラー列参照のいずれも無い場合のみ（`COUNT(*)`・`COUNT(id)`・
        // `SUM`/`AVG`/`MIN`/`MAX(id)` の組み合わせ）。RLS 可視判定＋TABLE-12 の
        // キー/ヘッダ tenant 整合検査だけで完結する（受入条件 3）。
        DecodeTier::Fast
    }
}

/// `EXPLAIN`（SQL-27）の集計文向け `scalar_plan`／`access_path` を決定する。
/// executor（本ファイルの [`execute_aggregate_with_group_limits`]・
/// [`crate::sql::group_by::execute_grouped_aggregate`]）の実行時ゲートと**同じ判定式**
/// （[`select_decode_tier`]・[`crate::sql::scalar_plan::classify_scalar_plan`]・
/// [`crate::sql::group_by::has_text_min_max_aggregate`]）から静的に導出する単一情報源
/// （D5「矛盾出力の防止」）。呼び出し元 `core.rs::EngineCore::run_relational_explain_aggregate`
/// はこの分類だけを使い、行走査・キャッシュ消費は行わない。`arena_cache`／`scalar_cache` の
/// ヒット/ミスという実行時の縮退結果はテナント存在情報に繋がるため入力に含めない
/// （`schema`・`bound` の構文的形状のみで決まる）。
///
/// `target`（INDEX-7）: 索引宣言の構築対象選択
/// （[`crate::sql::scalar_index::resolve_scalar_index_target_in_txn`]）の結果で、呼び出し元が
/// クエリと同一の `read_txn` から解決して渡す。宣言で対象外にした列への述語・カタログ読み取り
/// 失敗は [`crate::sql::scalar_index::scalar_plan_under_target`] で `PlainScan` へ補正し、
/// `ensure_scalar_index_snapshot` が実際に構築する索引（宣言列だけ）と表示を一致させる。
///
/// `expr_finder`（INDEX-10）: 実行時（[`execute_aggregate_with_group_limits`]）と同じ
/// 式索引の一致判定。呼び出し元が同一の `read_txn` から解決したマッチャを渡す。
pub(crate) fn classify_aggregate_access(
    schema: &TableSchema,
    bound: &BoundAggregate,
    target: &Result<crate::sql::scalar_index::ScalarIndexTargetOwned, ()>,
    expr_finder: crate::sql::scalar_plan::ExprFinder<'_>,
) -> (
    crate::sql::scalar_plan::ScalarPlan,
    Option<crate::sql::scalar_index::ScalarFallbackReason>,
    crate::sql::explain::AccessPath,
) {
    use crate::sql::explain::AccessPath;
    use crate::sql::scalar_index::scalar_plan_under_target_with_reason;
    use crate::sql::scalar_plan::{classify_scalar_plan_with, ScalarPlan, ScalarShapeInput};

    let has_vector = schema.vector_dim().is_some();
    let where_less = !bound.has_where_filters();
    let scalar_shape = ScalarShapeInput {
        scalar_prefilter: true,
        metadata_filters: bound.metadata_filters(),
        expr_filters: bound.expr_filters(),
        or_filters: bound.or_filters(),
    };
    // 式述語の数値列（Issue #1359）も `Declared` の宣言列照合へ加える。
    let metadata_filter_columns: Vec<Option<usize>> = bound
        .metadata_filters()
        .iter()
        .map(|f| Some(f.column_index()))
        .chain(crate::sql::scalar_plan::numeric_predicate_columns(bound.expr_filters()).map(Some))
        .collect();
    // Issue #475 の「索引対応述語のみで構成される」判定と同一
    // （`execute_aggregate_with_cache`・`execute_grouped_aggregate` の
    // `candidate_walk`／索引経路ゲートと同じ呼び出し）。`VECTOR` 列を持たない
    // テーブルはこの索引の構築材料を持てないため `has_vector` で先にゲートする
    // （D5: 矛盾出力〔`scalar_plan: index_equality` と `access_path: full_scan`
    // の同時出力〕を防ぐ）。宣言による対象外化（Issue #1153）は
    // `scalar_plan_under_target` で織り込む。
    let scalar_plan_before_target = if has_vector {
        classify_scalar_plan_with(&scalar_shape, expr_finder)
    } else {
        ScalarPlan::PlainScan
    };
    // 照合込みの使用可否（Issue #2191）。実行時の `ScalarIndex::candidates_for` と同じ
    // `text_index_supports` を通し、照合の不一致なら全走査へ縮退する（理由付き）。
    let text_uses =
        crate::sql::explain::text_predicate_uses(bound.metadata_filters(), bound.expr_filters());
    let (scalar_plan, scalar_fallback) = scalar_plan_under_target_with_reason(
        scalar_plan_before_target,
        metadata_filter_columns.iter().copied(),
        &text_uses,
        schema,
        target,
    );
    let index_candidate_eligible = has_vector && scalar_plan != ScalarPlan::PlainScan;

    if bound.has_group_by() {
        // SQL-25 (d)・Issue #1099: `execute_grouped_aggregate` は複数列
        // `GROUP BY`（`key_count != 1`）を索引経路（列挙形・候補走査形）の
        // 対象外とし常に全走査へ一本化する（`ScalarIndex::column_groups` が
        // 単一キー専用のため）。ここも同じ `key_count == 1` ゲートを掛けないと
        // 複数列 `GROUP BY` で `access_path: full_scan`（実行時の実態）と
        // 異なる索引経路を EXPLAIN が返す D5 矛盾出力になる。
        // Issue #1185: 単一 `TEXT` キー以外（非 `TEXT` キー・疑似列 `id` を含む）も
        // 全走査になるため、実行器と同じ判定関数を共有する。
        let single_key_group_by = bound
            .group_by
            .as_ref()
            .is_some_and(|g| crate::sql::group_by::single_text_key_column(g).is_some());
        let text_min_max_blocks = crate::sql::group_by::has_text_min_max_aggregate(bound.items());
        // Issue #1153: `ScalarIndexGroupEnumeration`（列挙形）は
        // `ScalarIndex::column_groups(key_index)` を直接照会する。宣言で
        // GROUP BY キー列を対象外にした場合、実行時は当該列が
        // `columns[key_index] = None`（未索引）のため列挙形を使えず全走査へ
        // 縮退する（`sql::group_by::execute_grouped_aggregate` 参照）。
        // `target` が `Auto`（常に「含む」扱い）以外で、かつキー列が対象外
        // なら、ここで `ScalarIndexGroupEnumeration` を選ばせない。
        let group_key_targeted = single_key_group_by
            && bound
                .group_by
                .as_ref()
                .and_then(crate::sql::group_by::single_text_key_column)
                .and_then(|idx| schema.columns.get(idx))
                .is_some_and(|column| match target {
                    Err(()) => false,
                    // 列挙形は辞書がバイト列順の列だけが使える（`ScalarIndex::column_groups` が
                    // ICU 順の辞書では `None` を返し全走査へ縮退する。Issue #2191）。
                    Ok(t) => {
                        t.includes(&column.name)
                            && (!crate::collation::is_collatable(&column.ty)
                                || t.as_target().text_index_collation(column).is_byte_order())
                    }
                });
        let access_path = if !single_key_group_by {
            AccessPath::FullScan
        } else if has_vector && where_less && !text_min_max_blocks && group_key_targeted {
            AccessPath::ScalarIndexGroupEnumeration
        } else if has_vector && !where_less && index_candidate_eligible {
            AccessPath::ScalarIndexCandidates
        } else {
            AccessPath::FullScan
        };
        // `execute_grouped_aggregate` は複数列 `GROUP BY` を常に全走査へ倒す
        // （`ScalarIndex::column_groups` が単一キー専用のため、上の
        // `single_key_group_by` ゲートで `access_path` は `FullScan` に一本化済み）。
        // `scalar_plan` はこのゲートより前に `has_vector` のみで計算されるため、
        // 揃えないと `scalar_plan: index_equality` 等と `access_path: full_scan` が
        // 同時に出て D5「矛盾出力の防止」に反する。実行経路（述語索引を使わない）に
        // 合わせ、複数列 `GROUP BY` では `scalar_plan` も `PlainScan` へ揃える。
        let (scalar_plan, scalar_fallback) = if single_key_group_by {
            (scalar_plan, scalar_fallback)
        } else {
            (ScalarPlan::PlainScan, None)
        };
        (scalar_plan, scalar_fallback, access_path)
    } else {
        // `GROUP BY` なし単一行集計の `DecodeTier::Fast` 判定
        // （[`select_decode_tier`]）は `VECTOR` 列の有無を問わない
        // （`COUNT(*)`・`id` 系のみなら可視ビットマップキャッシュを使える）。
        let referenced = ReferencedColumns::derive(
            schema,
            bound.items(),
            bound.metadata_filters(),
            bound.expr_filters(),
            bound.or_filters(),
            &[],
        );
        let fast_tier = select_decode_tier(
            &referenced,
            !bound.expr_filters().is_empty() || !bound.or_filters().is_empty(),
        ) == DecodeTier::Fast;
        let access_path = if fast_tier {
            AccessPath::VisibleBitmapCache
        } else if index_candidate_eligible {
            AccessPath::ScalarIndexCandidates
        } else {
            AccessPath::FullScan
        };
        (scalar_plan, scalar_fallback, access_path)
    }
}

/// `COUNT(DISTINCT)` の集計状態（SQL-25 (c)・TASK-209）。`seen` は正準化済みキー
/// （[`Accumulator::observe_distinct`]）の集合、`bytes` はそのキーの累計バイト数
/// （[`Accumulator::distinct_footprint`] が公開する差分の元で、新規キーのときだけ
/// [`crate::sql::distinct::DistinctBudget`] へ計上される）。`HashSet` は標準の SipHash
/// （ランダム鍵）で構築され hash flooding に強い。`Accumulator` のサイズを抑えるため
/// [`Accumulator::CountDistinct`] は本構造体を Box で包んで持つ（Issue #1489）。
#[derive(Clone, Default)]
pub(crate) struct CountDistinctState {
    seen: std::collections::HashSet<Vec<u8>>,
    bytes: usize,
}

/// `SUM`／`AVG(DISTINCT <expr>)` の集計状態（SQL-25・Issue #3263）。`seen`・`bytes` は
/// [`CountDistinctState`] と同じ意味（正準化キーの集合と累計バイト数。新規キーのみ
/// [`crate::sql::distinct::DistinctBudget`] へ計上）。`inner` は通常の `SUM`／`AVG` 状態で、
/// 新規キーを初めて観測した時点の値だけを畳み込む。確定時に `seen` を反復しないため、
/// 浮動小数の加算順は走査順（決定的）になる。
#[derive(Clone)]
pub(crate) struct DistinctFoldState {
    seen: std::collections::HashSet<Vec<u8>>,
    bytes: usize,
    inner: Accumulator,
}

/// 集計項目 1 つの実行時アキュムレータ（TASK-166・SQL-13）。すべて O(1) 状態
/// （`TextMin`/`TextMax` のみ、新しい極値を更新するたびに高々 1 本の `String` を
/// 保持し直す。`.claude/rules/security.md`「不安全な設計｜無制限リソース確保
/// （DoS）」対応）。
///
/// `Clone`（SQL-30・TASK-214、Issue #930）: `sql::window::execute_window_scan` が
/// ORDER BY ありのウィンドウ集計で、peer グループ境界ごとに `clone().finish()`
/// でスナップショットを取りつつ元のアキュムレータへ観測を積み増し続けるために
/// 使う（`finish` は `self` を消費するため、走査を止めずに中間結果だけ確定する
/// 手段が必要）。既存の集計経路（`aggregate.rs`・`group_by.rs`）は複製せず単一の
/// 所有権のまま走査末尾で `finish` するため、この派生追加で挙動は変わらない。
#[derive(Clone)]
pub(crate) enum Accumulator {
    /// `COUNT(*)`・`COUNT(id)`・`COUNT(<VECTOR 列>)`・`COUNT(<Scalar 式>)`。
    Count(u64),
    /// `SUM(id)`。`checked_add` で正確に演算し、超過は [`SqlSurfaceError::numeric_out_of_range`]。
    IdSum(Option<u64>),
    /// `AVG(id)`。合計は `u64` で正確に保持し、`finish` で `f64` 化して除算する。
    IdAvg {
        sum: Option<u64>,
        count: u64,
    },
    IdMin(Option<u64>),
    IdMax(Option<u64>),
    /// `SUM(<Scalar 式>)`。加算のたびに `is_finite()` を検査する。
    FloatSum(Option<f64>),
    /// `SUM(<REAL 列>)`（Issue #1173）。PostgreSQL の `sum(real)` は `real` を返す
    /// ため、累積は走査順（索引経路と全走査で異なりうる）による丸め差を避けて
    /// `f64` で行い、`finish` で `f32` へ丸める（範囲超過は `22003`）。
    RealSum(Option<f64>),
    /// `SUM(<VECTOR>)`（SQL-72 (3)・Issue #2038）。要素ごとに `f64` で累積し、`finish` で
    /// `f32` へ丸める（`RealSum` と同じ理由: 走査順による丸め差を避ける）。`None` は
    /// 非 NULL 行が 0 件（結果 NULL）。最初の観測で次元ぶんを確保し、以降は長さ不一致を
    /// `22000` とする。状態バイト数は [`Accumulator::text_len`] で予算に計上される。
    VectorSum(Option<Vec<f64>>),
    /// `AVG(<VECTOR>)`（SQL-72 (3)・Issue #2039）。累積は `VectorSum` と同じ要素ごとの `f64`、
    /// `finish` で件数で割って `f32` へ丸める（非有限は `22003`）。`sum == None` は非 NULL 行が
    /// 0 件（結果 NULL）。状態バイト数は [`Accumulator::text_len`] で予算に計上される。
    VectorAvg {
        sum: Option<Vec<f64>>,
        count: u64,
    },
    FloatAvg {
        sum: Option<f64>,
        count: u64,
    },
    /// `MIN(<Scalar 式>)`。`f64` は全順序を持たないため `total_cmp` で比較する。
    FloatMin(Option<f64>),
    FloatMax(Option<f64>),
    /// `MIN(<TEXT 列>)`。保持する照合（列の照合・`COLLATE`。TABLE-28・Issue #2190）の比較器で
    /// 比較する（バイト列順の照合は従来どおりバイト比較）。
    TextMin(Option<String>, crate::collation::Collation),
    TextMax(Option<String>, crate::collation::Collation),
    /// `SUM(<INTEGER>)`（Issue #892・D2）。`i128` の `checked_add` で
    /// 正確に累積し、`finish` で `i64` 範囲を検査する（部分和が一時的に
    /// `i64` を超えても最終値が収まれば成功する契約のため、確定時に検査する）。
    /// 結果は `bigint`（`Cell::SignedInteger`）。
    IntSum(Option<i128>),
    /// `SUM(<BIGINT>)`（Issue #2271。TABLE-13・TASK-330 のポインタ）。累積は
    /// [`Accumulator::IntSum`] と同じ `i128` で、`finish` は `i64` へ縮めず
    /// scale 0 の `Cell::Numeric` を返す（結果型は `numeric(38,0)`）。
    /// 和が 38 桁を超える場合のみ `22003`（fail-closed）。
    BigIntSum(Option<i128>),
    /// `AVG(<INTEGER>/<BIGINT>)`（D3）。合計は `i128` で正確に保持し、`finish`
    /// で `f64` 化して除算する（結果は `Cell::Float`。DOUBLE PRECISION 相当）。
    IntAvg {
        sum: Option<i128>,
        count: u64,
    },
    /// `MIN`/`MAX(<INTEGER>/<BIGINT>)`。`i64` の全順序で比較する。
    IntMin(Option<i64>),
    IntMax(Option<i64>),
    /// `SUM(<NUMERIC(p,s)>)`（D5）。`unscaled` を `i128`（`checked_add`）で累積し、`scale`
    /// （観測値の最大 scale。保存列では列の scale）を結果の scale とする。`finish` で
    /// `Decimal::fits_precision(MAX_PRECISION)` を検査する。
    NumericSum {
        sum: Option<i128>,
        scale: u8,
    },
    /// `AVG(<NUMERIC(p,s)>)`（D6）。結果 scale は
    /// `max(s, min(16, 38 - (p - s)))`（`finish` で算出）。除算は
    /// [`crate::numeric::avg_unscaled`] による長除算（half away from zero）。
    NumericAvg {
        sum: Option<i128>,
        count: u64,
        precision: u8,
        /// `sum` の scale。
        scale: u8,
        /// 列の宣言 scale。結果 scale の下限。
        column_scale: u8,
    },
    /// `MIN`/`MAX(<NUMERIC(p,s)>)`。`value` は `scale` 桁の unscaled 値（極値の元の scale）。
    NumericMin {
        value: Option<i128>,
        scale: u8,
    },
    NumericMax {
        value: Option<i128>,
        scale: u8,
    },
    /// `MIN`/`MAX(<DATE>)`（D7）。1970-01-01 起点の日数（`i32`）の全順序比較。
    DateMin(Option<i32>),
    DateMax(Option<i32>),
    /// `MIN`/`MAX(<TIMESTAMP>)`。1970-01-01 起点のマイクロ秒（`i64`）の
    /// 全順序比較。
    TimestampMin(Option<i64>),
    TimestampMax(Option<i64>),
    /// `MIN`/`MAX(<TIME>)`（Issue #1570）。0 時起点のマイクロ秒（`i64`）の全順序比較。
    TimeMin(Option<i64>),
    TimeMax(Option<i64>),
    /// `MIN`/`MAX(<INTERVAL>)`（Issue #1580）。正規化キー（`datetime::interval_cmp_key`）で比較し、
    /// 結果は元の三要素。キーが同点のときは PG17 の `interval_smaller`／`interval_larger` と同じく
    /// 後から観測した値を採る（`1 mon` と `30 days` が同点なら走査順で後の方を返す）。
    IntervalMin(Option<crate::datetime::Interval>),
    IntervalMax(Option<crate::datetime::Interval>),
    /// `SUM(<INTERVAL>)`（Issue #1580）。三要素ごとの checked 加算（正規化しない。PG17 `interval_pl`）。
    /// あふれは `22008`。
    IntervalSum(Option<crate::datetime::Interval>),
    /// `AVG(<INTERVAL>)`（Issue #1580）。三要素の和を取り、確定時に PG17 `interval_div` で割る。
    IntervalAvg {
        sum: Option<crate::datetime::Interval>,
        count: u64,
    },
    /// `MIN`/`MAX(<TIMESTAMPTZ>)`（Issue #1576）。UTC マイクロ秒（`i64`）の全順序比較。
    TimestampTzMin(Option<i64>),
    TimestampTzMax(Option<i64>),
    /// `COUNT(DISTINCT <expr>)`（SQL-25 (c)・TASK-209）。状態は [`CountDistinctState`]。
    /// Issue #1489: `HashSet` を inline で持つと enum 全体が 64 バイトになるため Box 化し、
    /// 最大の inline variant（`NumericAvg` 系）の 48 バイトに揃える。
    CountDistinct(Box<CountDistinctState>),
    /// `SUM`／`AVG(DISTINCT <expr>)`（SQL-25・Issue #3263）。状態は [`DistinctFoldState`]。
    /// `CountDistinct` と同じく [`Accumulator::observe_distinct`] 経由でのみ観測する。
    DistinctFold(Box<DistinctFoldState>),
    /// `string_agg(<値>, <区切り> [ORDER BY ...])`（SQL-57・Issue #1800）。状態と意味論は
    /// [`crate::sql::string_agg`] が持つ。`DISTINCT` もこの variant の内部で扱う
    /// （`COUNT(DISTINCT)` の [`Accumulator::CountDistinct`] とは別物）。
    StringAgg(Box<crate::sql::string_agg::StringAggState>),
    /// `bool_and` / `every`（SQL-57・Issue #1805）。`None` は未観測（確定時 NULL）。
    BoolAnd(Option<bool>),
    /// `bool_or`（SQL-57・Issue #1805）。`None` は未観測（確定時 NULL）。
    BoolOr(Option<bool>),
    /// `GROUPING(...)`（SQL-59 (1)・Issue #1823）。行を観測せず状態も持たない擬似集計。
    /// [`Accumulator::finish`] は仮の NULL を返し、実値は `sql::group_by::finish_groups` が
    /// セット番号から計算して上書きする（累積器には現在のセットが見えないため）。
    Grouping,
    /// `array_agg([DISTINCT] <式> [ORDER BY ...])`（SQL-57・Issue #1801）。状態と意味論は
    /// [`crate::sql::array_agg`] が持つ（`DISTINCT` もこの variant の内部で扱う）。
    ArrayAgg(Box<crate::sql::array_agg::ArrayAggState>),
    /// `variance`／`var_pop`／`var_samp` の正確演算版（整数系・`id`・`NUMERIC(p,s)` 列。
    /// SQL-57・Issue #1803）。状態と意味論は [`crate::sql::variance`] が持つ。結果は numeric。
    VarianceExact {
        kind: crate::sql::variance::VarianceKind,
        output: crate::sql::variance::VarianceOutput,
        state: Box<crate::sql::variance::VarianceExact>,
    },
    /// 同・浮動小数版（`REAL`／`DOUBLE PRECISION` 列・数値スカラー式）。結果は double。
    VarianceFloat {
        kind: crate::sql::variance::VarianceKind,
        output: crate::sql::variance::VarianceOutput,
        state: crate::sql::variance::VarianceFloat,
    },
}

impl Accumulator {
    /// [`crate::sql::parser::BoundAggregateItem`] からアキュムレータを作る
    /// （SQL-25 (c)・TASK-209）。`item.distinct` が `true` なら
    /// [`Accumulator::CountDistinct`] を、それ以外は既存の [`Self::new`] へ
    /// 委譲する。`sql::aggregate::execute_aggregate_with_cache`・
    /// `sql::aggregate::try_scalar_index_aggregate`・
    /// `sql::group_by::new_accumulators` の 3 箇所（`Accumulator::new` の全直接
    /// 呼び出し箇所）がこの入口へ切り替わる。
    pub(crate) fn for_item(
        item: &crate::sql::parser::BoundAggregateItem,
    ) -> Result<Self, SqlSurfaceError> {
        if item.distinct {
            // 構文層（`Parser::parse_aggregate_item`）・束縛層
            // （`resolve_count_distinct_input`）が `COUNT` 以外での `distinct`
            // を構造的に拒否済みのため、ここへ到達する `item.func` は常に
            // `Count`。念のため多層防御として確認する（`accumulator_bug` は
            // untrusted 入力起因ではなく実装バグ検出用）。
            if item.func == AggregateFunc::StringAgg || item.func.uses_array_agg_state() {
                // `string_agg`・`array_agg` の `DISTINCT` は状態の内部で重複を除く（SQL-57）。
                return Self::new(item.func, &item.input);
            }
            if matches!(item.func, AggregateFunc::Sum | AggregateFunc::Avg) {
                // Issue #3263: 初出の値だけを通常の SUM／AVG 状態へ畳み込む。
                return Ok(Accumulator::DistinctFold(Box::new(DistinctFoldState {
                    seen: std::collections::HashSet::new(),
                    bytes: 0,
                    inner: Self::new(item.func, &item.input)?,
                })));
            }
            // `MIN`／`MAX(DISTINCT)` は構文層が非 DISTINCT 形へ畳み済みのため到達しない。
            if item.func != AggregateFunc::Count {
                return Err(accumulator_bug(
                    "distinct flag set on an unsupported aggregate item",
                ));
            }
            return Ok(Accumulator::CountDistinct(Box::default()));
        }
        Self::new(item.func, &item.input)
    }

    /// [`Self::observe_distinct`] 経由でのみ観測するアキュムレータか（`CountDistinct`・
    /// `DistinctFold`）。行ループの dispatch（`observe_with_budgets`・`group_by`）が使う。
    pub(crate) fn uses_distinct_path(&self) -> bool {
        matches!(
            self,
            Accumulator::CountDistinct(_) | Accumulator::DistinctFold(_)
        )
    }

    /// `CountDistinct` が現在保持しているエントリ数・累計バイト数（それ以外の
    /// 集計種別は常に `(0, 0)`）。`string_agg`／`array_agg` の DISTINCT 状態は呼び出し元が
    /// `observe` 前後でこの値を比較し、増分を [`crate::sql::distinct::DistinctBudget::charge`]
    /// へ計上する（`COUNT(DISTINCT)` は Issue #1488 以降 `observe_distinct` 内で計上）。
    pub(crate) fn distinct_footprint(&self) -> (usize, usize) {
        #[cfg(test)]
        DISTINCT_FOOTPRINT_CALLS.with(|c| c.set(c.get() + 1));
        match self {
            Accumulator::CountDistinct(state) => (state.seen.len(), state.bytes),
            Accumulator::DistinctFold(state) => (state.seen.len(), state.bytes),
            Accumulator::StringAgg(state) => state.distinct_footprint(),
            Accumulator::ArrayAgg(state) => state.distinct_footprint(),
            _ => (0, 0),
        }
    }

    /// `bind_aggregate`（[`crate::sql::parser::resolve_aggregate_input`]）が型検査
    /// 済みの `(func, input)` から初期状態を作る。ここで到達しない組み合わせが
    /// あれば `bind_aggregate` 側のバグであり、[`accumulator_bug`] で fail-closed に
    /// 拒否する（黙って `Count(0)` 等へ縮退しない）。
    pub(crate) fn new(
        func: AggregateFunc,
        input: &AggregateInput,
    ) -> Result<Self, SqlSurfaceError> {
        use AggregateFunc::{Avg, Count, Max, Min, Sum};
        Ok(match (func, input) {
            (Count, _) => Accumulator::Count(0),
            (AggregateFunc::Grouping, AggregateInput::GroupingKeys(_)) => Accumulator::Grouping,
            (
                AggregateFunc::BoolAnd | AggregateFunc::Every,
                AggregateInput::BooleanColumn(_) | AggregateInput::BoolExpr { .. },
            ) => Accumulator::BoolAnd(None),
            (
                AggregateFunc::BoolOr,
                AggregateInput::BooleanColumn(_) | AggregateInput::BoolExpr { .. },
            ) => Accumulator::BoolOr(None),
            (
                AggregateFunc::ArrayAgg | AggregateFunc::JsonAgg | AggregateFunc::JsonbAgg,
                AggregateInput::ArrayAgg(inp),
            ) => Accumulator::ArrayAgg(Box::new(crate::sql::array_agg::ArrayAggState::new(inp))),
            (AggregateFunc::StringAgg, AggregateInput::StringAgg(inp)) => {
                Accumulator::StringAgg(Box::new(crate::sql::string_agg::StringAggState::new(inp)))
            }
            // SQL-57・Issue #1803: 分散系。型の受理行列は `resolve_aggregate_input` が先に絞る。
            (
                AggregateFunc::Variance
                | AggregateFunc::VarPop
                | AggregateFunc::VarSamp
                | AggregateFunc::Stddev
                | AggregateFunc::StddevPop
                | AggregateFunc::StddevSamp,
                variance_input,
            ) => new_variance_accumulator(func, variance_input)?,
            (Sum, AggregateInput::IdU64) => Accumulator::IdSum(None),
            (Avg, AggregateInput::IdU64) => Accumulator::IdAvg {
                sum: None,
                count: 0,
            },
            (Min, AggregateInput::IdU64) => Accumulator::IdMin(None),
            (Max, AggregateInput::IdU64) => Accumulator::IdMax(None),
            (Sum, AggregateInput::ScalarExpr { .. }) => Accumulator::FloatSum(None),
            (Avg, AggregateInput::ScalarExpr { .. }) => Accumulator::FloatAvg {
                sum: None,
                count: 0,
            },
            (Min, AggregateInput::ScalarExpr { .. }) => Accumulator::FloatMin(None),
            (Max, AggregateInput::ScalarExpr { .. }) => Accumulator::FloatMax(None),
            (Min, AggregateInput::TextColumn(_)) => {
                Accumulator::TextMin(None, crate::collation::Collation::DEFAULT)
            }
            (Max, AggregateInput::TextColumn(_)) => {
                Accumulator::TextMax(None, crate::collation::Collation::DEFAULT)
            }
            (Min, AggregateInput::CollatedTextColumn { collation, .. }) => {
                Accumulator::TextMin(None, *collation)
            }
            (Max, AggregateInput::CollatedTextColumn { collation, .. }) => {
                Accumulator::TextMax(None, *collation)
            }
            // Issue #892（D2）: `INTEGER`/`BIGINT` 列。`SUM`/`AVG` は `i128` で
            // 正確に累積する。`SUM(INTEGER/SMALLINT)` は確定時（`finish`）に `i64` 範囲を
            // 検査し、`SUM(BIGINT)` は numeric で返す（Issue #2271）。
            (Sum, AggregateInput::IntegerColumn(_) | AggregateInput::SmallIntColumn(_)) => {
                Accumulator::IntSum(None)
            }
            (Sum, AggregateInput::BigIntColumn(_)) => Accumulator::BigIntSum(None),
            (
                Avg,
                AggregateInput::IntegerColumn(_)
                | AggregateInput::SmallIntColumn(_)
                | AggregateInput::BigIntColumn(_),
            ) => Accumulator::IntAvg {
                sum: None,
                count: 0,
            },
            (
                Min,
                AggregateInput::IntegerColumn(_)
                | AggregateInput::SmallIntColumn(_)
                | AggregateInput::BigIntColumn(_),
            ) => Accumulator::IntMin(None),
            (
                Max,
                AggregateInput::IntegerColumn(_)
                | AggregateInput::SmallIntColumn(_)
                | AggregateInput::BigIntColumn(_),
            ) => Accumulator::IntMax(None),
            // Issue #892（D4）: `REAL`/`DOUBLE PRECISION` 列。`ScalarExpr` と
            // 同じ `f64` 累積アキュムレータを共有する（結果はどちらも
            // `Cell::Float`）。
            (Sum, AggregateInput::RealColumn(_)) => Accumulator::RealSum(None),
            (Sum, AggregateInput::DoubleColumn(_)) => Accumulator::FloatSum(None),
            (Sum, AggregateInput::VectorColumn { .. } | AggregateInput::VectorExpr { .. }) => {
                Accumulator::VectorSum(None)
            }
            (Avg, AggregateInput::VectorColumn { .. } | AggregateInput::VectorExpr { .. }) => {
                Accumulator::VectorAvg {
                    sum: None,
                    count: 0,
                }
            }
            (Avg, AggregateInput::RealColumn(_) | AggregateInput::DoubleColumn(_)) => {
                Accumulator::FloatAvg {
                    sum: None,
                    count: 0,
                }
            }
            (Min, AggregateInput::RealColumn(_) | AggregateInput::DoubleColumn(_)) => {
                Accumulator::FloatMin(None)
            }
            (Max, AggregateInput::RealColumn(_) | AggregateInput::DoubleColumn(_)) => {
                Accumulator::FloatMax(None)
            }
            // Issue #892（D5・D6）: `NUMERIC(p, s)` 列。
            (Sum, AggregateInput::NumericColumn { scale, .. }) => Accumulator::NumericSum {
                sum: None,
                scale: *scale,
            },
            (
                Avg,
                AggregateInput::NumericColumn {
                    precision, scale, ..
                },
            ) => Accumulator::NumericAvg {
                sum: None,
                count: 0,
                precision: *precision,
                scale: *scale,
                column_scale: *scale,
            },
            (Min, AggregateInput::NumericColumn { scale, .. }) => Accumulator::NumericMin {
                value: None,
                scale: *scale,
            },
            (Max, AggregateInput::NumericColumn { scale, .. }) => Accumulator::NumericMax {
                value: None,
                scale: *scale,
            },
            // Issue #892（D7）: `DATE`/`TIMESTAMP` 列は `MIN`/`MAX` のみ
            // （`SUM`/`AVG` は `resolve_aggregate_input` が既に拒否済み）。
            (Min, AggregateInput::DateColumn(_)) => Accumulator::DateMin(None),
            (Max, AggregateInput::DateColumn(_)) => Accumulator::DateMax(None),
            (Min, AggregateInput::TimestampColumn(_)) => Accumulator::TimestampMin(None),
            (Max, AggregateInput::TimestampColumn(_)) => Accumulator::TimestampMax(None),
            (Min, AggregateInput::TimeColumn(_)) => Accumulator::TimeMin(None),
            (Max, AggregateInput::TimeColumn(_)) => Accumulator::TimeMax(None),
            (Min, AggregateInput::IntervalColumn(_)) => Accumulator::IntervalMin(None),
            (Max, AggregateInput::IntervalColumn(_)) => Accumulator::IntervalMax(None),
            (Sum, AggregateInput::IntervalColumn(_)) => Accumulator::IntervalSum(None),
            (Avg, AggregateInput::IntervalColumn(_)) => Accumulator::IntervalAvg {
                sum: None,
                count: 0,
            },
            (Min, AggregateInput::TimestampTzColumn(_)) => Accumulator::TimestampTzMin(None),
            (Max, AggregateInput::TimestampTzColumn(_)) => Accumulator::TimestampTzMax(None),
            // SQL-57・Issue #1809: 非スカラー式の `MIN`/`MAX`。Text は列参照と同じバイト列順
            // （`Collation::DEFAULT`。非バイト列順の照合は式束縛が `0A000` で拒否済み）。
            // Bool は束縛段が `42883` で拒否するためここへは到達せず、到達すれば下の腕で拒否する。
            (Min, AggregateInput::TypedExpr { ty, .. }) => {
                use crate::sql::udf_call::ExprType;
                match ty {
                    ExprType::Text => {
                        Accumulator::TextMin(None, crate::collation::Collation::DEFAULT)
                    }
                    ExprType::Date => Accumulator::DateMin(None),
                    ExprType::Timestamp => Accumulator::TimestampMin(None),
                    ExprType::Time => Accumulator::TimeMin(None),
                    ExprType::TimestampTz => Accumulator::TimestampTzMin(None),
                    _ => return Err(accumulator_bug("unsupported TypedExpr type for MIN")),
                }
            }
            (Max, AggregateInput::TypedExpr { ty, .. }) => {
                use crate::sql::udf_call::ExprType;
                match ty {
                    ExprType::Text => {
                        Accumulator::TextMax(None, crate::collation::Collation::DEFAULT)
                    }
                    ExprType::Date => Accumulator::DateMax(None),
                    ExprType::Timestamp => Accumulator::TimestampMax(None),
                    ExprType::Time => Accumulator::TimeMax(None),
                    ExprType::TimestampTz => Accumulator::TimestampTzMax(None),
                    _ => return Err(accumulator_bug("unsupported TypedExpr type for MAX")),
                }
            }
            _ => return Err(accumulator_bug("unsupported (func, input) combination")),
        })
    }

    /// 可視行 1 件を観測して状態を更新する。`scanned` は同じ行の
    /// `row_codec::scan_scalar_columns_masked` 結果（借用のまま。`vector` が
    /// `values: None` を持つ場合は embedding 未デコードのため、そこへ到達する
    /// `ScalarExpr` は [`accumulator_bug`] で fail-closed に拒否する——
    /// `ReferencedColumns` の導出漏れという実装バグの検出用であり、黙って空
    /// embedding として評価しない）。
    /// `scratch` は [`crate::sql::expr_program::ExprProgram::eval`] が使う
    /// スクラッチスタック（呼び出し元の行ループの外で確保し使い回す）。
    /// [`StackValue`] は行 `embedding` への借用を保持しないため、`embedding` が
    /// 行ごとに異なるライフタイムを持つ呼び出し元（`embedding_scratch` を毎行
    /// `&mut` 上書きデコードする `execute_aggregate`）でも `scratch` を行ループの
    /// 外から使い回せる。`ScalarExpr` 以外の入力では参照されない。
    ///
    /// Issue #1808: 「行ごとの入力評価（[`eval_aggregate_input`]）→ 観測
    /// （`observe_value`）」の 2 段構成。Issue #3211: 式を含まない入力（`*`・id・列参照）は
    /// 中間値 `AggregateRowValue` を作らず 1 段で観測し、式・`VectorColumn` など列挙しない
    /// 入力は従来の 2 段経路へ戻る。値の取り出しと型検査は `aggregate_input::cell_*` を共有する。
    pub(crate) fn observe(
        &mut self,
        input: &AggregateInput,
        id: u64,
        vector: &RowVector<'_>,
        scanned: &[Option<row_codec::ScalarRef<'_>>],
        scratch: &mut Vec<StackValue>,
    ) -> Result<(), SqlSurfaceError> {
        // SQL-25 (c)・TASK-209: `CountDistinct` は「存在のみを数える」既存の
        // `observe_present` 系ではなく、実値を正準化したキーの集合で異なり数を
        // 判定する独立経路（[`Self::observe_distinct`]）を使う。予算計上
        // （[`crate::sql::distinct::DistinctBudget`]）は `observe_distinct` 内で行う。
        // Issue #1488: 予算計上を伴うため `observe_distinct` 経由でのみ観測する。
        // ここへ来たら呼び出し元の見落としなので fail-closed に拒否する。
        if self.uses_distinct_path() {
            return Err(accumulator_bug(
                "DISTINCT accumulator must be observed via the distinct path",
            ));
        }
        // Issue #1823: `GROUPING()` は行を観測しない（値は `finish_groups` が計算する）。
        if matches!(self, Accumulator::Grouping) {
            return Ok(());
        }
        // SQL-57: `string_agg` は入力の評価（値・区切り・ORDER BY の式）も状態側が持つ。
        if let Accumulator::StringAgg(state) = self {
            return match input {
                AggregateInput::StringAgg(inp) => state.observe(inp, id, vector, scanned, scratch),
                _ => Err(accumulator_bug(
                    "string_agg accumulator observed a non-string_agg input",
                )),
            };
        }
        // SQL-57・Issue #1801: `array_agg` も入力の評価（要素・ORDER BY の式）を状態側が持つ。
        if let Accumulator::ArrayAgg(state) = self {
            return match input {
                AggregateInput::ArrayAgg(inp) => state.observe(inp, id, vector, scanned, scratch),
                _ => Err(accumulator_bug(
                    "array_agg accumulator observed a non-array_agg input",
                )),
            };
        }
        // Issue #3211（#2684 の是正）: 式を含まない入力（`*`・id・列参照）は
        // `AggregateRowValue` を作らず直接観測する。意味の基準は現行の
        // 「`eval_aggregate_input` → `observe_value`」の合成で、NULL は種別確認より前に
        // `Ok(())`、型不一致は `cell_*` 経由で同じ `accumulator_bug` 文言に揃う。
        // 列挙しない入力（式・VectorColumn・今後の variant）は `_` で従来の 2 段経路へ戻し、
        // fail-closed を保つ。
        use crate::sql::aggregate_input as ai;
        match input {
            AggregateInput::AllVisible | AggregateInput::GroupingKeys(_) => self.observe_present(),
            AggregateInput::VectorColumnPresence => {
                if vector.dim == 0 {
                    Ok(())
                } else {
                    self.observe_present()
                }
            }
            AggregateInput::IdU64 => self.observe_id(id),
            AggregateInput::TextColumn(index)
            | AggregateInput::CollatedTextColumn { index, .. } => {
                match ai::cell_at(scanned, *index).and_then(|v| v.as_text()) {
                    Some(s) => self.observe_text(Some(s)),
                    None => Ok(()),
                }
            }
            AggregateInput::IntegerColumn(index) | AggregateInput::SmallIntColumn(index) => {
                match ai::cell_i32(scanned, *index)? {
                    Some(v) => self.observe_int(Some(i64::from(v))),
                    None => Ok(()),
                }
            }
            AggregateInput::BigIntColumn(index) => match ai::cell_i64(scanned, *index)? {
                Some(v) => self.observe_int(Some(v)),
                None => Ok(()),
            },
            AggregateInput::RealColumn(index) => match ai::cell_real(scanned, *index)? {
                Some(v) => self.observe_float(v),
                None => Ok(()),
            },
            AggregateInput::DoubleColumn(index) => match ai::cell_double(scanned, *index)? {
                Some(v) => self.observe_float(v),
                None => Ok(()),
            },
            AggregateInput::NumericColumn { index, .. } => {
                match ai::cell_numeric(scanned, *index)? {
                    Some(v) => self.observe_decimal(v),
                    None => Ok(()),
                }
            }
            AggregateInput::DateColumn(index) => match ai::cell_date(scanned, *index)? {
                Some(v) => self.observe_date(Some(v)),
                None => Ok(()),
            },
            AggregateInput::TimestampColumn(index) => match ai::cell_timestamp(scanned, *index)? {
                Some(v) => self.observe_timestamp(Some(v)),
                None => Ok(()),
            },
            AggregateInput::TimeColumn(index) => match ai::cell_time(scanned, *index)? {
                Some(v) => self.observe_time(Some(v)),
                None => Ok(()),
            },
            AggregateInput::IntervalColumn(index) => match ai::cell_interval(scanned, *index)? {
                Some(v) => self.observe_interval(Some(v)),
                None => Ok(()),
            },
            AggregateInput::TimestampTzColumn(index) => {
                match ai::cell_timestamptz(scanned, *index)? {
                    Some(v) => self.observe_timestamptz(Some(v)),
                    None => Ok(()),
                }
            }
            AggregateInput::BooleanColumn(index) => match ai::cell_at(scanned, *index) {
                Some(row_codec::ScalarRef::Bool(b)) => self.observe_bool(Some(b)),
                Some(_) => Err(accumulator_bug(
                    "BooleanColumn observed a ScalarRef that is not Bool",
                )),
                None => Ok(()),
            },
            AggregateInput::ByteaColumn(index)
            | AggregateInput::EnumColumn(index)
            | AggregateInput::UuidColumn(index)
            | AggregateInput::ArrayColumn(index)
            | AggregateInput::JsonColumn(index) => {
                if ai::cell_at(scanned, *index).is_some() {
                    self.observe_present()
                } else {
                    Ok(())
                }
            }
            _ => {
                let value = eval_aggregate_input(input, id, vector, scanned, scratch)?;
                self.observe_value_inline(value)
            }
        }
    }

    /// 評価済みの行値をアキュムレータの入口（`observe_*`）へ振り分ける
    /// （Issue #1808。評価は [`eval_aggregate_input`]）。NULL は集計対象外。
    ///
    /// ウィンドウ評価段（`sql::window`）も、行ごとに先に評価した式入力（Issue #1895）を
    /// この入口へ渡す。
    ///
    /// 本体は [`Self::observe_value_inline`] にあり、これは `sql::window` 向けの薄い入口。
    /// 呼び出し元が 2 つになった #2761 で本体が集計の行ループへインライン化されなくなり
    /// 退行したため、集計経路（[`Self::observe`] の `_` 腕）は inline 版を直接呼ぶ
    /// （Issue #3209）。この入口へ呼び出し元を足してもインライン化は外れない。
    pub(crate) fn observe_value(
        &mut self,
        value: AggregateRowValue<'_>,
    ) -> Result<(), SqlSurfaceError> {
        self.observe_value_inline(value)
    }

    /// [`Self::observe_value`] の本体。集計の行ループへ確実にインライン化する
    /// （Issue #3209。#2761 の是正）。意味論は `observe_value` と同一。
    #[inline(always)]
    fn observe_value_inline(
        &mut self,
        value: AggregateRowValue<'_>,
    ) -> Result<(), SqlSurfaceError> {
        match value {
            AggregateRowValue::Null => Ok(()),
            AggregateRowValue::Present => self.observe_present(),
            // BOOLEAN 列の裸参照は真偽値を観測する（`COUNT` は非 NULL を数え、
            // `bool_and`／`bool_or`／`every` は畳み込む。SQL-57・Issue #1805）。
            AggregateRowValue::CountOnly {
                kind: CountOnlyKind::Bool,
                value,
            } => match value {
                row_codec::ScalarRef::Bool(b) => self.observe_bool(Some(b)),
                _ => Err(accumulator_bug(
                    "BooleanColumn observed a ScalarRef that is not Bool",
                )),
            },
            AggregateRowValue::CountOnly { .. } => self.observe_present(),
            AggregateRowValue::Bool(b) => self.observe_bool(Some(b)),
            AggregateRowValue::Id(id) => self.observe_id(id),
            AggregateRowValue::Text(s) => self.observe_text(Some(s.as_ref())),
            AggregateRowValue::Int32(v) => self.observe_int(Some(i64::from(v))),
            AggregateRowValue::Int64(v) => self.observe_int(Some(v)),
            AggregateRowValue::Float(v) => self.observe_float(v),
            AggregateRowValue::Vector(v) => self.observe_vector(v.as_ref()),
            AggregateRowValue::Numeric(d, _) => self.observe_decimal(d),
            AggregateRowValue::Date(v) => self.observe_date(Some(v)),
            AggregateRowValue::Timestamp(v) => self.observe_timestamp(Some(v)),
            AggregateRowValue::Time(v) => self.observe_time(Some(v)),
            AggregateRowValue::TimestampTz(v) => self.observe_timestamptz(Some(v)),
            AggregateRowValue::Interval(v) => self.observe_interval(Some(v)),
        }
    }

    /// [`Accumulator::CountDistinct`] 専用の観測経路（SQL-25 (c)・TASK-209）。
    /// `input` の型ごとに実値を正準化した `Vec<u8>` キー（NULL は `None`。
    /// `COUNT(DISTINCT)` は NULL を除外する PostgreSQL 互換契約）を作り、集合へ
    /// 挿入する。新規キー確定時に限り、その場で
    /// [`crate::sql::distinct::DistinctBudget::charge`] へ計上する（Issue #1488。
    /// 呼び出し元の footprint 差分は不要）。`observe` からは到達しない。
    pub(crate) fn observe_distinct(
        &mut self,
        input: &AggregateInput,
        id: u64,
        vector: &RowVector<'_>,
        scanned: &[Option<row_codec::ScalarRef<'_>>],
        scratch: &mut Vec<StackValue>,
        distinct_budget: &mut crate::sql::distinct::DistinctBudget,
    ) -> Result<(), SqlSurfaceError> {
        // `resolve_count_distinct_input` は `AllVisible`／`VectorColumnPresence`／
        // `ArrayColumn`／`JsonColumn` を生成しない。到達したら束縛層の実装バグ。
        // 値が NULL の行でも拒否するため、評価の前に入力の種別で検査する。
        if matches!(
            input,
            AggregateInput::AllVisible
                | AggregateInput::VectorColumnPresence
                | AggregateInput::VectorColumn { .. }
                | AggregateInput::VectorExpr { .. }
                | AggregateInput::ArrayColumn(_)
                | AggregateInput::JsonColumn(_)
                | AggregateInput::StringAgg(_)
                | AggregateInput::ArrayAgg(_)
                | AggregateInput::BoolExpr { .. }
        ) {
            return Err(accumulator_bug(
                "COUNT(DISTINCT) accumulator observed an input type that bind-time resolution should have rejected",
            ));
        }
        let value = eval_aggregate_input(input, id, vector, scanned, scratch)?;
        let key = value.distinct_key()?;

        let (seen, bytes, inner) = match self {
            Accumulator::CountDistinct(state) => {
                let CountDistinctState { seen, bytes } = &mut **state;
                (seen, bytes, None)
            }
            Accumulator::DistinctFold(state) => {
                let DistinctFoldState { seen, bytes, inner } = &mut **state;
                (seen, bytes, Some(inner))
            }
            _ => {
                return Err(accumulator_bug(
                    "observe_distinct called on a non-distinct accumulator",
                ))
            }
        };
        if let Some(key) = key {
            let key_len = key.len();
            if crate::sql::expr_program::row_budget_active() && !seen.contains(&key) {
                crate::sql::expr_program::reserve_set_insert(
                    seen.len(),
                    seen.capacity(),
                    std::mem::size_of::<Vec<u8>>(),
                )?;
            }
            if seen.insert(key) {
                *bytes = bytes.checked_add(key_len).ok_or_else(|| {
                    accumulator_bug("DISTINCT aggregate accumulated byte count overflowed")
                })?;
                // 新規キー確定時のみ計上（既存キーへの再ヒットは計上しない）。
                distinct_budget.charge(key_len)?;
                // Issue #3263: 初出の値だけを SUM／AVG の状態へ畳み込む（重複は渡さない）。
                if let Some(inner) = inner {
                    inner.observe_value(value)?;
                }
            }
        }
        Ok(())
    }

    /// `VECTOR` 値 1 件を観測する（`SUM`／`AVG(<VECTOR>)` 専用。SQL-72 (3)・Issue #2038・#2039）。
    /// 最初の観測で次元ぶんの `f64` を確保する（長さは格納済み次元＝`MAX_EMBEDDING_DIM` 以下に
    /// 縛られ、確保失敗は panic にせず `54000`）。以降は長さ不一致を `22000`、要素和が
    /// 非有限になれば `22003` で fail-closed に拒否する。エラー文言に値・行 id は含めない。
    fn observe_vector(&mut self, v: &[f32]) -> Result<(), SqlSurfaceError> {
        let (state, count, label) = match self {
            Accumulator::VectorSum(state) => (state, None, "SUM(VECTOR)"),
            Accumulator::VectorAvg { sum, count } => (sum, Some(count), "AVG(VECTOR)"),
            _ => {
                return Err(accumulator_bug(
                    "observe_vector on a non-vector accumulator",
                ));
            }
        };
        let acc = match state {
            Some(acc) => acc,
            None => {
                crate::sql::expr_program::reserve_row_alloc(
                    v.len().saturating_mul(std::mem::size_of::<f64>()),
                )?;
                let mut fresh: Vec<f64> = Vec::new();
                fresh.try_reserve_exact(v.len()).map_err(|_| {
                    SqlSurfaceError::payload_too_large(format!("{label} state allocation failed"))
                })?;
                fresh.resize(v.len(), 0.0);
                state.insert(fresh)
            }
        };
        if acc.len() != v.len() {
            return Err(SqlSurfaceError::invalid_input(format!(
                "{label} operands have different dimensions"
            )));
        }
        for (a, x) in acc.iter_mut().zip(v.iter()) {
            let next = *a + f64::from(*x);
            if !next.is_finite() {
                return Err(SqlSurfaceError::numeric_out_of_range(format!(
                    "{label} overflowed to a non-finite value"
                )));
            }
            *a = next;
        }
        if let Some(count) = count {
            *count = count.checked_add(1).ok_or_else(|| {
                SqlSurfaceError::numeric_out_of_range("AVG(VECTOR) count exceeds u64 range")
            })?;
        }
        Ok(())
    }

    /// 真偽値 1 件（`None` は NULL で無視）を観測する。`Count`（`COUNT(<boolean 列>)`）は非 NULL を
    /// 数え、`BoolAnd`／`BoolOr`（SQL-57・Issue #1805）は畳み込む。それ以外は束縛層のバグ。
    fn observe_bool(&mut self, value: Option<bool>) -> Result<(), SqlSurfaceError> {
        match (self, value) {
            (Accumulator::Count(_) | Accumulator::BoolAnd(_) | Accumulator::BoolOr(_), None) => {
                Ok(())
            }
            (Accumulator::Count(n), Some(_)) => {
                *n = n.checked_add(1).ok_or_else(|| {
                    SqlSurfaceError::numeric_out_of_range("COUNT exceeds u64 range")
                })?;
                Ok(())
            }
            (Accumulator::BoolAnd(state), Some(v)) => {
                *state = Some(state.unwrap_or(true) && v);
                Ok(())
            }
            (Accumulator::BoolOr(state), Some(v)) => {
                *state = Some(state.unwrap_or(false) || v);
                Ok(())
            }
            _ => Err(accumulator_bug("observe_bool on a non-boolean accumulator")),
        }
    }

    /// NULL・非存在の概念を持たない入力（`*`・`id`・`Scalar` 式）を数えるだけの
    /// 経路。`VECTOR` 列は nullable のため別経路
    /// （[`AggregateInput::VectorColumnPresence`]）を使う。`COUNT` 以外がこの
    /// 経路に来ることはない（[`Accumulator::new`] の型検査）。
    fn observe_present(&mut self) -> Result<(), SqlSurfaceError> {
        match self {
            Accumulator::Count(n) => {
                *n = n.checked_add(1).ok_or_else(|| {
                    SqlSurfaceError::numeric_out_of_range("COUNT exceeds u64 range")
                })?;
                Ok(())
            }
            _ => Err(accumulator_bug(
                "observe_present on a non-Count accumulator",
            )),
        }
    }

    /// `n` 件の可視行を「存在のみ」でまとめて観測する（`COUNT(*)` 専用の
    /// 一括版）。`sql::scalar_index::ScalarIndex` の候補列・値グループが
    /// 「その述語／グループに属する可視行の**正確な**集合」であると静的に
    /// 判定できた場合に限り、行ごとのデコード・述語再適用を省いて件数だけを
    /// 加算する経路（[`count_star_only`] のドキュメント参照）から呼ぶ。
    /// `Count` 以外のアキュムレータへ到達したら実装バグとして fail-closed に
    /// 拒否する（[`Self::observe_present`] と同じ方針）。
    pub(crate) fn observe_present_n(&mut self, n: u64) -> Result<(), SqlSurfaceError> {
        match self {
            Accumulator::Grouping => Ok(()),
            Accumulator::Count(current) => {
                *current = current.checked_add(n).ok_or_else(|| {
                    SqlSurfaceError::numeric_out_of_range("COUNT exceeds u64 range")
                })?;
                Ok(())
            }
            _ => Err(accumulator_bug(
                "observe_present_n on a non-Count accumulator",
            )),
        }
    }

    /// Issue #3214: 可視 id スライスの畳み込み結果を反映する（`observe_id` を件数分呼ぶ結果と
    /// 同値。id は非負なので逐次 `checked_add` の失敗は総和が u64 を超えることと同値）。
    /// [`is_visible_id_fold`] が許す形以外のアキュムレータは実装バグとして fail-closed。
    fn absorb_id_stats(&mut self, stats: &IdSliceStats) -> Result<(), SqlSurfaceError> {
        match self {
            Accumulator::Count(n) => {
                *n = n.checked_add(stats.count).ok_or_else(|| {
                    SqlSurfaceError::numeric_out_of_range("COUNT exceeds u64 range")
                })?;
                Ok(())
            }
            Accumulator::IdSum(sum) => {
                if stats.count == 0 {
                    return Ok(());
                }
                let add = u64::try_from(stats.sum).map_err(|_| {
                    SqlSurfaceError::numeric_out_of_range("SUM(id) exceeds u64 range")
                })?;
                let next = match sum {
                    None => add,
                    Some(cur) => cur.checked_add(add).ok_or_else(|| {
                        SqlSurfaceError::numeric_out_of_range("SUM(id) exceeds u64 range")
                    })?,
                };
                *sum = Some(next);
                Ok(())
            }
            Accumulator::IdAvg { sum, count } => {
                if stats.count == 0 {
                    return Ok(());
                }
                let add = u64::try_from(stats.sum).map_err(|_| {
                    SqlSurfaceError::numeric_out_of_range("AVG(id) exceeds u64 range")
                })?;
                let next = match sum {
                    None => add,
                    Some(cur) => cur.checked_add(add).ok_or_else(|| {
                        SqlSurfaceError::numeric_out_of_range("AVG(id) exceeds u64 range")
                    })?,
                };
                *sum = Some(next);
                *count = count.checked_add(stats.count).ok_or_else(|| {
                    SqlSurfaceError::numeric_out_of_range("AVG(id) row count exceeds u64 range")
                })?;
                Ok(())
            }
            Accumulator::IdMin(m) => {
                if let Some(v) = stats.min {
                    *m = Some(m.map_or(v, |cur| cur.min(v)));
                }
                Ok(())
            }
            Accumulator::IdMax(m) => {
                if let Some(v) = stats.max {
                    *m = Some(m.map_or(v, |cur| cur.max(v)));
                }
                Ok(())
            }
            _ => Err(accumulator_bug(
                "absorb_id_stats on an incompatible accumulator",
            )),
        }
    }

    fn observe_id(&mut self, id: u64) -> Result<(), SqlSurfaceError> {
        match self {
            Accumulator::Count(n) => {
                *n = n.checked_add(1).ok_or_else(|| {
                    SqlSurfaceError::numeric_out_of_range("COUNT exceeds u64 range")
                })?;
                Ok(())
            }
            Accumulator::IdSum(sum) => {
                let next = match sum {
                    None => id,
                    Some(cur) => cur.checked_add(id).ok_or_else(|| {
                        SqlSurfaceError::numeric_out_of_range("SUM(id) exceeds u64 range")
                    })?,
                };
                *sum = Some(next);
                Ok(())
            }
            Accumulator::IdAvg { sum, count } => {
                let next = match sum {
                    None => id,
                    Some(cur) => cur.checked_add(id).ok_or_else(|| {
                        SqlSurfaceError::numeric_out_of_range("AVG(id) exceeds u64 range")
                    })?,
                };
                *sum = Some(next);
                *count = count.checked_add(1).ok_or_else(|| {
                    SqlSurfaceError::numeric_out_of_range("AVG(id) row count exceeds u64 range")
                })?;
                Ok(())
            }
            Accumulator::IdMin(m) => {
                *m = Some(match m {
                    None => id,
                    Some(cur) => id.min(*cur),
                });
                Ok(())
            }
            Accumulator::IdMax(m) => {
                *m = Some(match m {
                    None => id,
                    Some(cur) => id.max(*cur),
                });
                Ok(())
            }
            Accumulator::VarianceExact { state, .. } => state.observe(i128::from(id)),
            _ => Err(accumulator_bug("observe_id on an incompatible accumulator")),
        }
    }

    /// `value` が `None`（`TEXT` 列 NULL）の行は `COUNT`・`MIN`・`MAX` いずれも
    /// 無視する（PostgreSQL 互換の NULL 契約。ポインタ: TASK-166・SQL-13）。
    fn observe_text(&mut self, value: Option<&str>) -> Result<(), SqlSurfaceError> {
        let Some(value) = value else {
            return Ok(());
        };
        match self {
            Accumulator::Count(n) => {
                *n = n.checked_add(1).ok_or_else(|| {
                    SqlSurfaceError::numeric_out_of_range("COUNT exceeds u64 range")
                })?;
                Ok(())
            }
            Accumulator::TextMin(m, collation) => {
                let should_update = match m {
                    None => true,
                    Some(cur) => collation.compare(value.as_bytes(), cur.as_bytes()).is_lt(),
                };
                if should_update {
                    *m = Some(try_clone_str(value)?);
                }
                Ok(())
            }
            Accumulator::TextMax(m, collation) => {
                let should_update = match m {
                    None => true,
                    Some(cur) => collation.compare(value.as_bytes(), cur.as_bytes()).is_gt(),
                };
                if should_update {
                    *m = Some(try_clone_str(value)?);
                }
                Ok(())
            }
            _ => Err(accumulator_bug(
                "observe_text on an incompatible accumulator",
            )),
        }
    }

    /// `sql::udf_call::eval` は各行単独の評価結果が有限であることを保証するが
    /// （`finite_scalar`／`apply_scalar_op` 参照）、複数行にわたる**累積**は
    /// 個々が有限でもオーバーフローで非有限化しうる。ここで加算・平均の分子ごとに
    /// `is_finite()` を検査し、超過は [`SqlSurfaceError::numeric_out_of_range`]
    /// （`22003`）で fail-closed に拒否する（黙って `inf`/`NaN` を返さない）。
    fn observe_float(&mut self, v: f64) -> Result<(), SqlSurfaceError> {
        match self {
            Accumulator::Count(n) => {
                *n = n.checked_add(1).ok_or_else(|| {
                    SqlSurfaceError::numeric_out_of_range("COUNT exceeds u64 range")
                })?;
                Ok(())
            }
            Accumulator::FloatSum(s) => {
                let next = s.unwrap_or(0.0) + v;
                if !next.is_finite() {
                    return Err(SqlSurfaceError::numeric_out_of_range(
                        "SUM overflowed to a non-finite value",
                    ));
                }
                *s = Some(next);
                Ok(())
            }
            Accumulator::RealSum(s) => {
                let next = s.unwrap_or(0.0) + v;
                if !next.is_finite() {
                    return Err(SqlSurfaceError::numeric_out_of_range(
                        "SUM overflowed to a non-finite value",
                    ));
                }
                *s = Some(next);
                Ok(())
            }
            Accumulator::FloatAvg { sum, count } => {
                let next = sum.unwrap_or(0.0) + v;
                if !next.is_finite() {
                    return Err(SqlSurfaceError::numeric_out_of_range(
                        "AVG overflowed to a non-finite value",
                    ));
                }
                *sum = Some(next);
                *count = count.checked_add(1).ok_or_else(|| {
                    SqlSurfaceError::numeric_out_of_range("AVG row count exceeds u64 range")
                })?;
                Ok(())
            }
            Accumulator::FloatMin(m) => {
                *m = Some(match m {
                    None => v,
                    Some(cur) if v.total_cmp(cur) == std::cmp::Ordering::Less => v,
                    Some(cur) => *cur,
                });
                Ok(())
            }
            Accumulator::FloatMax(m) => {
                *m = Some(match m {
                    None => v,
                    Some(cur) if v.total_cmp(cur) == std::cmp::Ordering::Greater => v,
                    Some(cur) => *cur,
                });
                Ok(())
            }
            Accumulator::VarianceFloat { state, .. } => state.observe(v),
            _ => Err(accumulator_bug(
                "observe_float on an incompatible accumulator",
            )),
        }
    }

    /// `value` が `None`（`INTEGER`/`BIGINT` 列 NULL）の行は無視する
    /// （Issue #892・D2）。`SUM`/`AVG` は `i128` の `checked_add` で正確に
    /// 累積し、`i64` 範囲の検査は `finish` の確定時まで遅延させる（部分和が
    /// 一時的に `i64` を超えても最終値が収まれば成功する契約のため）。
    /// `MIN`/`MAX` は `i64` のまま全順序で比較する。
    fn observe_int(&mut self, value: Option<i64>) -> Result<(), SqlSurfaceError> {
        let Some(value) = value else {
            return Ok(());
        };
        match self {
            Accumulator::Count(n) => {
                *n = n.checked_add(1).ok_or_else(|| {
                    SqlSurfaceError::numeric_out_of_range("COUNT exceeds u64 range")
                })?;
                Ok(())
            }
            Accumulator::IntSum(s) | Accumulator::BigIntSum(s) => {
                let widened = i128::from(value);
                let next = match s {
                    None => widened,
                    Some(cur) => cur.checked_add(widened).ok_or_else(|| {
                        SqlSurfaceError::numeric_out_of_range(
                            "SUM(INTEGER/BIGINT) intermediate accumulation overflowed",
                        )
                    })?,
                };
                *s = Some(next);
                Ok(())
            }
            Accumulator::IntAvg { sum, count } => {
                let widened = i128::from(value);
                let next = match sum {
                    None => widened,
                    Some(cur) => cur.checked_add(widened).ok_or_else(|| {
                        SqlSurfaceError::numeric_out_of_range(
                            "AVG(INTEGER/BIGINT) intermediate accumulation overflowed",
                        )
                    })?,
                };
                *sum = Some(next);
                *count = count.checked_add(1).ok_or_else(|| {
                    SqlSurfaceError::numeric_out_of_range(
                        "AVG(INTEGER/BIGINT) row count exceeds u64 range",
                    )
                })?;
                Ok(())
            }
            Accumulator::IntMin(m) => {
                *m = Some(match m {
                    None => value,
                    Some(cur) => value.min(*cur),
                });
                Ok(())
            }
            Accumulator::IntMax(m) => {
                *m = Some(match m {
                    None => value,
                    Some(cur) => value.max(*cur),
                });
                Ok(())
            }
            Accumulator::VarianceExact { state, .. } => state.observe(i128::from(value)),
            _ => Err(accumulator_bug(
                "observe_int on an incompatible accumulator",
            )),
        }
    }

    /// 値の scale を累積器の scale と揃えてから観測する。評価済みの行は値ごとに scale が
    /// 異なりうる。最初の値の scale で始め、大きい scale が来たら累積値を checked で桁上げする
    /// （あふれは `22003`。桁は落とさない）。
    fn observe_decimal(&mut self, d: crate::numeric::Decimal) -> Result<(), SqlSurfaceError> {
        let overflow = || {
            SqlSurfaceError::numeric_out_of_range("numeric aggregate scale alignment overflowed")
        };
        let mut value = d.unscaled();
        match self {
            Accumulator::NumericSum { sum, scale } | Accumulator::NumericAvg { sum, scale, .. }
                if d.scale() != *scale =>
            {
                match *sum {
                    None => *scale = d.scale(),
                    Some(cur) if d.scale() > *scale => {
                        *sum = Some(
                            crate::numeric::scale_up_unscaled(cur, *scale, d.scale())
                                .ok_or_else(overflow)?,
                        );
                        *scale = d.scale();
                    }
                    Some(_) => {
                        value = crate::numeric::scale_up_unscaled(value, d.scale(), *scale)
                            .ok_or_else(overflow)?;
                    }
                }
            }
            // `MIN`／`MAX` は極値を元の scale のまま持ち、厳密比較する。
            Accumulator::NumericMin { value: m, scale } if d.scale() != *scale => {
                let replace = match *m {
                    None => true,
                    Some(cur) => decimal_order(d, cur, *scale)? == std::cmp::Ordering::Less,
                };
                if replace {
                    *m = Some(value);
                    *scale = d.scale();
                }
                return Ok(());
            }
            Accumulator::NumericMax { value: m, scale } if d.scale() != *scale => {
                let replace = match *m {
                    None => true,
                    Some(cur) => decimal_order(d, cur, *scale)? == std::cmp::Ordering::Greater,
                };
                if replace {
                    *m = Some(value);
                    *scale = d.scale();
                }
                return Ok(());
            }
            Accumulator::VarianceExact { state, .. } => return state.observe_decimal(d),
            _ => {}
        }
        self.observe_numeric(Some(value))
    }

    /// `value` が `None`（`NUMERIC` 列 NULL）の行は無視する（Issue #892・D5・D6）。`value` は
    /// 累積器の現在の scale に揃った unscaled 値（[`Self::observe_decimal`]）。`SUM`/`AVG` は
    /// `i128` の `checked_add` で累積し、桁あふれ（38 桁超過）の検査は `finish` の
    /// 確定時まで遅延させる。`MIN`/`MAX` は同一 scale の unscaled 値を直接
    /// 比較する（scale が同一な限り数値としての大小関係と一致する）。
    fn observe_numeric(&mut self, value: Option<i128>) -> Result<(), SqlSurfaceError> {
        let Some(value) = value else {
            return Ok(());
        };
        match self {
            Accumulator::Count(n) => {
                *n = n.checked_add(1).ok_or_else(|| {
                    SqlSurfaceError::numeric_out_of_range("COUNT exceeds u64 range")
                })?;
                Ok(())
            }
            Accumulator::NumericSum { sum, .. } => {
                let next = match sum {
                    None => value,
                    Some(cur) => cur.checked_add(value).ok_or_else(|| {
                        SqlSurfaceError::numeric_out_of_range(
                            "SUM(NUMERIC) intermediate accumulation overflowed",
                        )
                    })?,
                };
                *sum = Some(next);
                Ok(())
            }
            Accumulator::NumericAvg { sum, count, .. } => {
                let next = match sum {
                    None => value,
                    Some(cur) => cur.checked_add(value).ok_or_else(|| {
                        SqlSurfaceError::numeric_out_of_range(
                            "AVG(NUMERIC) intermediate accumulation overflowed",
                        )
                    })?,
                };
                *sum = Some(next);
                *count = count.checked_add(1).ok_or_else(|| {
                    SqlSurfaceError::numeric_out_of_range(
                        "AVG(NUMERIC) row count exceeds u64 range",
                    )
                })?;
                Ok(())
            }
            Accumulator::NumericMin { value: m, .. } => {
                *m = Some(match m {
                    None => value,
                    Some(cur) => value.min(*cur),
                });
                Ok(())
            }
            Accumulator::NumericMax { value: m, .. } => {
                *m = Some(match m {
                    None => value,
                    Some(cur) => value.max(*cur),
                });
                Ok(())
            }
            Accumulator::VarianceExact { state, .. } => state.observe(value),
            _ => Err(accumulator_bug(
                "observe_numeric on an incompatible accumulator",
            )),
        }
    }

    /// `value` が `None`（`DATE` 列 NULL）の行は無視する（Issue #892・D7）。
    /// `resolve_aggregate_input` が `SUM`/`AVG` を既に拒否済みのため、ここで
    /// 到達するのは `Count`／`DateMin`/`DateMax` のいずれか。
    fn observe_date(&mut self, value: Option<i32>) -> Result<(), SqlSurfaceError> {
        let Some(value) = value else {
            return Ok(());
        };
        match self {
            Accumulator::Count(n) => {
                *n = n.checked_add(1).ok_or_else(|| {
                    SqlSurfaceError::numeric_out_of_range("COUNT exceeds u64 range")
                })?;
                Ok(())
            }
            Accumulator::DateMin(m) => {
                *m = Some(match m {
                    None => value,
                    Some(cur) => value.min(*cur),
                });
                Ok(())
            }
            Accumulator::DateMax(m) => {
                *m = Some(match m {
                    None => value,
                    Some(cur) => value.max(*cur),
                });
                Ok(())
            }
            _ => Err(accumulator_bug(
                "observe_date on an incompatible accumulator",
            )),
        }
    }

    /// `TIMESTAMPTZ` 版の [`Self::observe_date`]（同じ契約。UTC マイクロ秒。Issue #1576）。
    fn observe_timestamptz(&mut self, value: Option<i64>) -> Result<(), SqlSurfaceError> {
        let Some(value) = value else {
            return Ok(());
        };
        match self {
            Accumulator::Count(n) => {
                *n = n.checked_add(1).ok_or_else(|| {
                    SqlSurfaceError::numeric_out_of_range("COUNT exceeds u64 range")
                })?;
                Ok(())
            }
            Accumulator::TimestampTzMin(m) => {
                *m = Some(match m {
                    None => value,
                    Some(cur) => value.min(*cur),
                });
                Ok(())
            }
            Accumulator::TimestampTzMax(m) => {
                *m = Some(match m {
                    None => value,
                    Some(cur) => value.max(*cur),
                });
                Ok(())
            }
            _ => Err(accumulator_bug(
                "observe_timestamptz on an incompatible accumulator",
            )),
        }
    }

    /// `INTERVAL` 版の [`Self::observe_date`]（Issue #1580）。`MIN`/`MAX` は正規化キーで比較し、
    /// 同点は後勝ち（PG17 の遷移関数と同じ）。`SUM`/`AVG` の加算あふれは `22008`。
    fn observe_interval(
        &mut self,
        value: Option<crate::datetime::Interval>,
    ) -> Result<(), SqlSurfaceError> {
        use crate::datetime::{checked_add_interval, cmp_interval};
        let Some(value) = value else {
            return Ok(());
        };
        let overflow = |what: &str| {
            SqlSurfaceError::datetime_field_overflow(format!("{what} interval out of range"))
        };
        match self {
            Accumulator::Count(n) => {
                *n = n.checked_add(1).ok_or_else(|| {
                    SqlSurfaceError::numeric_out_of_range("COUNT exceeds u64 range")
                })?;
                Ok(())
            }
            Accumulator::IntervalMin(m) => {
                *m = Some(match m {
                    Some(cur) if cmp_interval(cur, &value).is_lt() => *cur,
                    _ => value,
                });
                Ok(())
            }
            Accumulator::IntervalMax(m) => {
                *m = Some(match m {
                    Some(cur) if cmp_interval(cur, &value).is_gt() => *cur,
                    _ => value,
                });
                Ok(())
            }
            Accumulator::IntervalSum(sum) => {
                *sum = Some(match sum {
                    None => value,
                    Some(cur) => checked_add_interval(cur, &value).map_err(|_| overflow("SUM"))?,
                });
                Ok(())
            }
            Accumulator::IntervalAvg { sum, count } => {
                *sum = Some(match sum {
                    None => value,
                    Some(cur) => checked_add_interval(cur, &value).map_err(|_| overflow("AVG"))?,
                });
                *count = count.checked_add(1).ok_or_else(|| {
                    SqlSurfaceError::numeric_out_of_range(
                        "AVG(INTERVAL) row count exceeds u64 range",
                    )
                })?;
                Ok(())
            }
            _ => Err(accumulator_bug(
                "observe_interval on an incompatible accumulator",
            )),
        }
    }

    /// `TIME` 版の [`Self::observe_date`]（同じ契約。Issue #1570）。
    fn observe_time(&mut self, value: Option<i64>) -> Result<(), SqlSurfaceError> {
        let Some(value) = value else {
            return Ok(());
        };
        match self {
            Accumulator::Count(n) => {
                *n = n.checked_add(1).ok_or_else(|| {
                    SqlSurfaceError::numeric_out_of_range("COUNT exceeds u64 range")
                })?;
                Ok(())
            }
            Accumulator::TimeMin(m) => {
                *m = Some(match m {
                    None => value,
                    Some(cur) => value.min(*cur),
                });
                Ok(())
            }
            Accumulator::TimeMax(m) => {
                *m = Some(match m {
                    None => value,
                    Some(cur) => value.max(*cur),
                });
                Ok(())
            }
            _ => Err(accumulator_bug(
                "observe_time on an incompatible accumulator",
            )),
        }
    }

    /// `TIMESTAMP` 版の [`Self::observe_date`]（同じ契約）。
    fn observe_timestamp(&mut self, value: Option<i64>) -> Result<(), SqlSurfaceError> {
        let Some(value) = value else {
            return Ok(());
        };
        match self {
            Accumulator::Count(n) => {
                *n = n.checked_add(1).ok_or_else(|| {
                    SqlSurfaceError::numeric_out_of_range("COUNT exceeds u64 range")
                })?;
                Ok(())
            }
            Accumulator::TimestampMin(m) => {
                *m = Some(match m {
                    None => value,
                    Some(cur) => value.min(*cur),
                });
                Ok(())
            }
            Accumulator::TimestampMax(m) => {
                *m = Some(match m {
                    None => value,
                    Some(cur) => value.max(*cur),
                });
                Ok(())
            }
            _ => Err(accumulator_bug(
                "observe_timestamp on an incompatible accumulator",
            )),
        }
    }

    /// 確定時に、蓄えた要素を持ったまま追加で確保する量の見積り（`array_agg`・`string_agg`）。
    /// JSON 形の `array_agg` は文字の escape と中間の値で要素より大きくなる。
    pub(crate) fn finish_scratch_bytes(&self) -> usize {
        match self {
            Accumulator::ArrayAgg(state) => state.finish_scratch_bytes(),
            Accumulator::StringAgg(_) => self.text_len(),
            _ => 0,
        }
    }

    /// `TextMin`/`TextMax` が現在保持している文字列のバイト数（未保持なら 0、
    /// それ以外の集計種別は常に 0）。呼び出し元（`sql::group_by`）が `observe`
    /// 前後でこの値を比較し、`GROUP BY` 全体での TEXT アキュムレータ累計バイト数を
    /// 予算管理するために公開する（`GROUP BY` はグループ数に比例して
    /// `TextMin`/`TextMax` インスタンスが増えるため、単一行集計の「項目ごとに高々 1 本」
    /// という有界性だけでは不十分）。
    pub(crate) fn text_len(&self) -> usize {
        match self {
            Accumulator::TextMin(m, _) | Accumulator::TextMax(m, _) => {
                m.as_ref().map(String::len).unwrap_or(0)
            }
            Accumulator::StringAgg(state) => state.text_len(),
            Accumulator::ArrayAgg(state) => state.text_len(),
            // `SUM(<VECTOR>)` の状態バイト数（次元 × 8）。最初の観測で一度だけ増える
            // （SQL-72 (3)・Issue #2038。TEXT に限らない集計状態の予算計上に流用する）。
            Accumulator::VectorSum(Some(acc)) | Accumulator::VectorAvg { sum: Some(acc), .. } => {
                acc.len().saturating_mul(std::mem::size_of::<f64>())
            }
            _ => 0,
        }
    }

    /// 空集合契約: `COUNT` は `0`、それ以外は `NULL`（PostgreSQL 互換。TASK-166・
    /// SQL-13）。`AVG` は合計を保持したまま `finish` の時点で除算する。
    ///
    /// Issue #892（D2・D5・D6）: `SUM(INTEGER/BIGINT)` の `i64` 範囲検査、
    /// `SUM`/`AVG(NUMERIC)` の 38 桁上限検査をここで確定的に行うため
    /// `Result` を返す（`22003`＝[`SqlSurfaceError::numeric_out_of_range`]）。
    pub(crate) fn finish(self) -> Result<Cell, SqlSurfaceError> {
        Ok(match self {
            Accumulator::Count(n) => Cell::Integer(n),
            Accumulator::IdSum(s) => s.map(Cell::Integer).unwrap_or(Cell::Null),
            // Issue #2270（TABLE-13）: 整数・`id` の AVG は numeric。結果 scale は値ごとに
            // PG の `select_div_scale` 規則で決まる（列メタの scale とは一致しない）。
            Accumulator::IdAvg { sum, count } => match sum {
                None => Cell::Null,
                Some(s) => integer_avg_cell(i128::from(s), count)?,
            },
            Accumulator::IdMin(m) => m.map(Cell::Integer).unwrap_or(Cell::Null),
            Accumulator::IdMax(m) => m.map(Cell::Integer).unwrap_or(Cell::Null),
            Accumulator::FloatSum(s) => s.map(Cell::Float).unwrap_or(Cell::Null),
            // Issue #1173: `f32` へ丸めてから `Cell::Float` へ拡張する（wire の
            // float4 出力は丸め済み値を前提とする）。範囲超過は fail-closed。
            Accumulator::RealSum(s) => match s {
                None => Cell::Null,
                Some(sum) => {
                    let narrowed = sum as f32;
                    if !narrowed.is_finite() {
                        return Err(SqlSurfaceError::numeric_out_of_range(
                            "SUM(REAL) exceeds REAL range",
                        ));
                    }
                    Cell::Float(f64::from(narrowed))
                }
            },
            // SQL-72 (3)・Issue #2038: 要素ごとに `f32` へ丸める。範囲超過は fail-closed。
            Accumulator::VectorSum(s) => match s {
                None => Cell::Null,
                Some(sum) => {
                    let mut out: Vec<f32> = Vec::new();
                    out.try_reserve_exact(sum.len()).map_err(|_| {
                        SqlSurfaceError::payload_too_large("SUM(VECTOR) result allocation failed")
                    })?;
                    for x in sum {
                        let narrowed = x as f32;
                        if !narrowed.is_finite() {
                            return Err(SqlSurfaceError::numeric_out_of_range(
                                "SUM(VECTOR) exceeds REAL range",
                            ));
                        }
                        out.push(narrowed);
                    }
                    Cell::Vector(out)
                }
            },
            // SQL-72 (3)・Issue #2039: f64 の和を件数で割ってから `f32` へ丸める。
            Accumulator::VectorAvg { sum, count } => match sum {
                None => Cell::Null,
                Some(_) if count == 0 => {
                    return Err(accumulator_bug("AVG(VECTOR) has a sum but no rows"));
                }
                Some(sum) => {
                    let mut out: Vec<f32> = Vec::new();
                    out.try_reserve_exact(sum.len()).map_err(|_| {
                        SqlSurfaceError::payload_too_large("AVG(VECTOR) result allocation failed")
                    })?;
                    for x in sum {
                        let narrowed = (x / count as f64) as f32;
                        if !narrowed.is_finite() {
                            return Err(SqlSurfaceError::numeric_out_of_range(
                                "AVG(VECTOR) exceeds REAL range",
                            ));
                        }
                        out.push(narrowed);
                    }
                    Cell::Vector(out)
                }
            },
            Accumulator::FloatAvg { sum, count } => match sum {
                None => Cell::Null,
                Some(s) => Cell::Float(s / count as f64),
            },
            Accumulator::FloatMin(m) => m.map(Cell::Float).unwrap_or(Cell::Null),
            Accumulator::FloatMax(m) => m.map(Cell::Float).unwrap_or(Cell::Null),
            Accumulator::TextMin(m, _) => m.map(Cell::Text).unwrap_or(Cell::Null),
            Accumulator::TextMax(m, _) => m.map(Cell::Text).unwrap_or(Cell::Null),
            // Issue #892（D2）: 部分和は `i128` で正確に保持し、ここで初めて
            // `i64`（BIGINT）範囲を検査する（走査順に依存しない確定的判定）。
            Accumulator::IntSum(s) => match s {
                None => Cell::Null,
                Some(sum) => {
                    let narrowed = i64::try_from(sum).map_err(|_| {
                        SqlSurfaceError::numeric_out_of_range(
                            "SUM(INTEGER/BIGINT) exceeds BIGINT range",
                        )
                    })?;
                    Cell::SignedInteger(narrowed)
                }
            },
            // Issue #2271（TABLE-13）: `SUM(BIGINT)` は `numeric(38,0)`。`i64` を
            // 超える和も値として返し、38 桁超過のみ `22003`。
            Accumulator::BigIntSum(s) => match s {
                None => Cell::Null,
                Some(sum) => {
                    let decimal = crate::numeric::Decimal::from_parts(sum, 0)
                        .map_err(|_| accumulator_bug("SUM(BIGINT) produced an invalid scale"))?;
                    if !decimal.fits_precision(crate::numeric::MAX_PRECISION) {
                        return Err(SqlSurfaceError::numeric_out_of_range(
                            "SUM(BIGINT) exceeds the maximum supported precision",
                        ));
                    }
                    Cell::Numeric(decimal)
                }
            },
            Accumulator::IntAvg { sum, count } => match sum {
                None => Cell::Null,
                Some(s) => integer_avg_cell(s, count)?,
            },
            Accumulator::IntMin(m) => m.map(Cell::SignedInteger).unwrap_or(Cell::Null),
            Accumulator::IntMax(m) => m.map(Cell::SignedInteger).unwrap_or(Cell::Null),
            // Issue #892（D5）: `scale` は観測値の scale（`<= MAX_PRECISION`）なので
            // `from_parts` は通る。桁あふれ（38 桁超過）は `fits_precision` で検査する。
            Accumulator::NumericSum { sum, scale } => match sum {
                None => Cell::Null,
                Some(unscaled) => {
                    let decimal = crate::numeric::Decimal::from_parts(unscaled, scale)
                        .map_err(|_| accumulator_bug("SUM(NUMERIC) produced an invalid scale"))?;
                    if !decimal.fits_precision(crate::numeric::MAX_PRECISION) {
                        return Err(SqlSurfaceError::numeric_out_of_range(
                            "SUM(NUMERIC) exceeds the maximum supported precision",
                        ));
                    }
                    Cell::Numeric(decimal)
                }
            },
            // Issue #892（D6）: 結果 scale は列の `precision`/`scale` から
            // `numeric_avg_result_scale` で決め、除算は
            // `crate::numeric::avg_unscaled`（長除算・half away from zero）に
            // 委譲する。丸め後の桁あふれは防御的に再検査する。
            Accumulator::NumericAvg {
                sum,
                count,
                precision,
                scale,
                column_scale,
            } => match sum {
                None => Cell::Null,
                Some(unscaled_sum) => {
                    let result_scale = numeric_avg_result_scale(precision, scale.max(column_scale));
                    let avg =
                        crate::numeric::avg_unscaled(unscaled_sum, count, scale, result_scale)
                            .map_err(|_| {
                                SqlSurfaceError::numeric_out_of_range(
                                    "AVG(NUMERIC) exceeds the maximum supported precision",
                                )
                            })?;
                    let decimal = crate::numeric::Decimal::from_parts(avg, result_scale)
                        .map_err(|_| accumulator_bug("AVG(NUMERIC) produced an invalid scale"))?;
                    if !decimal.fits_precision(crate::numeric::MAX_PRECISION) {
                        return Err(SqlSurfaceError::numeric_out_of_range(
                            "AVG(NUMERIC) exceeds the maximum supported precision",
                        ));
                    }
                    Cell::Numeric(decimal)
                }
            },
            // `value` は `scale` 桁の unscaled 値なので `from_parts` は成功する想定
            // （失敗は実装バグとして fail-closed に拒否する）。
            Accumulator::NumericMin { value, scale } => match value {
                None => Cell::Null,
                Some(unscaled) => Cell::Numeric(
                    crate::numeric::Decimal::from_parts(unscaled, scale).map_err(|_| {
                        accumulator_bug("MIN(NUMERIC) holds a value with an invalid scale")
                    })?,
                ),
            },
            Accumulator::NumericMax { value, scale } => match value {
                None => Cell::Null,
                Some(unscaled) => Cell::Numeric(
                    crate::numeric::Decimal::from_parts(unscaled, scale).map_err(|_| {
                        accumulator_bug("MAX(NUMERIC) holds a value with an invalid scale")
                    })?,
                ),
            },
            Accumulator::DateMin(m) => m.map(Cell::Date).unwrap_or(Cell::Null),
            Accumulator::DateMax(m) => m.map(Cell::Date).unwrap_or(Cell::Null),
            Accumulator::TimestampMin(m) => m.map(Cell::Timestamp).unwrap_or(Cell::Null),
            Accumulator::TimestampMax(m) => m.map(Cell::Timestamp).unwrap_or(Cell::Null),
            Accumulator::TimeMin(m) => m.map(Cell::Time).unwrap_or(Cell::Null),
            Accumulator::TimeMax(m) => m.map(Cell::Time).unwrap_or(Cell::Null),
            Accumulator::IntervalMin(m)
            | Accumulator::IntervalMax(m)
            | Accumulator::IntervalSum(m) => m.map(Cell::Interval).unwrap_or(Cell::Null),
            Accumulator::IntervalAvg { sum, count } => match sum {
                None => Cell::Null,
                Some(s) => {
                    let out =
                        crate::datetime::interval_div_f64(&s, count as f64).map_err(|_| {
                            SqlSurfaceError::datetime_field_overflow("AVG interval out of range")
                        })?;
                    Cell::Interval(out)
                }
            },
            Accumulator::TimestampTzMin(m) => m.map(Cell::TimestampTz).unwrap_or(Cell::Null),
            Accumulator::TimestampTzMax(m) => m.map(Cell::TimestampTz).unwrap_or(Cell::Null),
            // SQL-25 (c)・TASK-209: 空集合・全 NULL はいずれも `0`
            // （PostgreSQL の `COUNT(DISTINCT ...)` と同じ契約。`COUNT` 一般の
            // 「空集合で NULL ではなく 0」という既存契約とも一致する）。
            Accumulator::CountDistinct(state) => Cell::Integer(state.seen.len() as u64),
            Accumulator::DistinctFold(state) => return state.inner.finish(),
            Accumulator::StringAgg(state) => match state.finish()? {
                Some(text) => Cell::Text(text),
                None => Cell::Null,
            },
            Accumulator::BoolAnd(b) | Accumulator::BoolOr(b) => {
                b.map(Cell::Bool).unwrap_or(Cell::Null)
            }
            // 仮の値。`sql::group_by::finish_groups` が直後にセット番号から確定値で上書きする。
            Accumulator::Grouping => Cell::Null,
            Accumulator::ArrayAgg(state) => match state.finish()? {
                Some(crate::sql::array_agg::ArrayAggFinished::Array(array)) => Cell::Array(array),
                Some(crate::sql::array_agg::ArrayAggFinished::Json(text)) => Cell::Json(text),
                None => Cell::Null,
            },
            Accumulator::VarianceExact {
                kind,
                output,
                state,
            } => {
                let finished = match output {
                    crate::sql::variance::VarianceOutput::Variance => state.finish_decimal(kind)?,
                    crate::sql::variance::VarianceOutput::Stddev => {
                        state.finish_stddev_decimal(kind)?
                    }
                };
                match finished {
                    Some(decimal) => Cell::Numeric(decimal),
                    None => Cell::Null,
                }
            }
            Accumulator::VarianceFloat {
                kind,
                output,
                state,
            } => {
                let finished = match output {
                    crate::sql::variance::VarianceOutput::Variance => state.finish_f64(kind)?,
                    crate::sql::variance::VarianceOutput::Stddev => {
                        state.finish_stddev_f64(kind)?
                    }
                };
                match finished {
                    Some(v) => Cell::Float(v),
                    None => Cell::Null,
                }
            }
        })
    }
}

/// 分散系関数（`variance`／`var_pop`／`var_samp`。SQL-57・Issue #1803）の累積器を入力の型から
/// 選ぶ。整数系・`id`・`NUMERIC(p,s)` は正確演算（numeric 結果）、`REAL`／`DOUBLE PRECISION` 列と
/// 数値スカラー式は浮動小数（double 結果）。それ以外は束縛層の実装バグとして `XX000`。
fn new_variance_accumulator(
    func: AggregateFunc,
    input: &AggregateInput,
) -> Result<Accumulator, SqlSurfaceError> {
    use crate::sql::variance::{VarianceExact, VarianceFloat, VarianceKind, VarianceOutput};
    let kind = VarianceKind::from_func(func)
        .ok_or_else(|| accumulator_bug("variance accumulator requested for a non-variance func"))?;
    let output = VarianceOutput::from_func(func)
        .ok_or_else(|| accumulator_bug("variance accumulator requested for a non-variance func"))?;
    Ok(match input {
        AggregateInput::IdU64
        | AggregateInput::IntegerColumn(_)
        | AggregateInput::SmallIntColumn(_)
        | AggregateInput::BigIntColumn(_) => Accumulator::VarianceExact {
            kind,
            output,
            state: Box::new(VarianceExact::new(0)),
        },
        AggregateInput::NumericColumn { scale, .. } => Accumulator::VarianceExact {
            kind,
            output,
            state: Box::new(VarianceExact::new(*scale)),
        },
        AggregateInput::RealColumn(_)
        | AggregateInput::DoubleColumn(_)
        | AggregateInput::ScalarExpr { .. } => Accumulator::VarianceFloat {
            kind,
            output,
            state: VarianceFloat::new(),
        },
        _ => {
            return Err(accumulator_bug(
                "unsupported (variance func, input) combination",
            ))
        }
    })
}

/// `value` と `scale` 桁の `unscaled` 値との厳密な大小。
fn decimal_order(
    value: crate::numeric::Decimal,
    unscaled: i128,
    scale: u8,
) -> Result<std::cmp::Ordering, SqlSurfaceError> {
    let other = crate::numeric::Decimal::from_parts(unscaled, scale)
        .map_err(|_| accumulator_bug("MIN/MAX(NUMERIC) holds a value with an invalid scale"))?;
    Ok(crate::numeric::cmp_exact(&value, &other))
}

/// `AVG(<NUMERIC(p,s)>)` の結果 scale（Issue #892・D6）。列の scale `s` を
/// 下限とし、整数部（`p - s` 桁）と合わせて `crate::numeric::MAX_PRECISION`
/// （38 桁）以内に収まるよう最大 16 桁まで拡張する
/// （`max(s, min(16, MAX_PRECISION - (p - s)))`）。`p >= s` は列宣言時の
/// カタログ検証済み契約。
pub(crate) fn numeric_avg_result_scale(precision: u8, scale: u8) -> u8 {
    let integer_digits = precision.saturating_sub(scale);
    let budget = crate::numeric::MAX_PRECISION.saturating_sub(integer_digits);
    scale.max(budget.min(16))
}

/// `TextMin`/`TextMax` が新しい極値を保持し直す際にのみ呼ぶ（1 項目あたり高々
/// 1 本。`.claude/rules/security.md`「不安全な設計」対応で `try_reserve_exact` を
/// 使い、確保失敗を abort ではなく `54000` として返す）。
pub(crate) fn try_clone_str(value: &str) -> Result<String, SqlSurfaceError> {
    crate::sql::expr_program::reserve_row_alloc(value.len())?;
    let mut owned = String::new();
    owned.try_reserve_exact(value.len()).map_err(|_| {
        SqlSurfaceError::payload_too_large("aggregate text value exceeds available memory")
    })?;
    crate::sql::expr_program::note_value_copy(value.len());
    owned.push_str(value);
    Ok(owned)
}

pub(crate) fn storage_internal(e: impl Into<StorageError>) -> SqlSurfaceError {
    SqlSurfaceError::Internal {
        detail: format!("aggregate row scan failed: {}", e.into()),
    }
}

/// [`BoundAggregate`] を実行する（NOSQL-4・NOSQL-5 の公開 API）。5 引数シグネチャ
/// （`execute_aggregate_with_cache`）の薄いラッパー（[`crate::sql::exec::execute_statement`]
/// と同じ設計判断: `visible_cache`・`arena_cache`・`scalar_cache` の各型が属する
/// `sql::visible_cache`／`sql::arena_cache`／`sql::scalar_index` モジュールが
/// いずれも `pub(crate)` のため crate 外から構築不能で、本関数はすべてに `None`
/// を渡しキャッシュ最適化を経由しない新規走査のみの経路として動作する）。crate
/// 内部のキャッシュ経路（`core.rs::EngineCore::execute_sql_in_session` の
/// `Statement::Aggregate` アーム）は引き続き [`execute_aggregate_with_group_limits`] を
/// 直接呼ぶ。
pub fn execute_aggregate(
    read_txn: &impl crate::storage::read_source::ReadSource,
    ctx: &PolicyContext,
    schema: &TableSchema,
    bound: &BoundAggregate,
) -> Result<QueryResult, SqlSurfaceError> {
    execute_aggregate_with_group_limits(
        read_txn,
        ctx,
        schema,
        bound,
        MAX_AGGREGATE_RESULT_BYTES,
        None,
        None,
        None,
        crate::group_by_limits::GroupByLimits::default(),
    )
}

/// [`execute_aggregate_with_group_limits`] を `GROUP BY` 上限の既定値（ハード上限＝現行挙動）で
/// 呼ぶテスト用ラッパー（Issue #1550。生産経路は設定値を渡す本体を直接呼ぶ）。
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_aggregate_with_cache(
    read_txn: &impl crate::storage::read_source::ReadSource,
    ctx: &PolicyContext,
    schema: &TableSchema,
    bound: &BoundAggregate,
    max_result_bytes: usize,
    visible_cache: Option<crate::sql::visible_cache::VisibleCacheAccess<'_>>,
    arena_cache: Option<crate::sql::arena_cache::ArenaCacheAccess<'_>>,
    scalar_cache: Option<crate::sql::scalar_index::ScalarCacheAccess<'_>>,
) -> Result<QueryResult, SqlSurfaceError> {
    execute_aggregate_with_group_limits(
        read_txn,
        ctx,
        schema,
        bound,
        max_result_bytes,
        visible_cache,
        arena_cache,
        scalar_cache,
        crate::group_by_limits::GroupByLimits::default(),
    )
}

/// [`crate::sql::parser::BoundAggregate`] を実行し、単一行の [`QueryResult`] を返す
/// （SQL-13）。`read_txn` は呼び出し元（`core.rs::EngineCore::execute_sql_in_session`）
/// が `schema` 取得と同一のトランザクションから渡す（検索 SELECT 実行経路
/// `sql::exec::execute_statement` と同じ「単一スナップショット」契約）。
/// `Statement::Aggregate` の唯一の生産用エントリポイント（`core.rs`）は本関数を
/// 直接使う（キャッシュを渡さない場合は `None`）。engine クレート外からは
/// [`execute_aggregate`]（本モジュールの公開ラッパー）を使う。
/// `GROUP BY` なし・`WHERE` なしの
/// `DecodeTier::Fast`（`COUNT(*)`・`COUNT(id)`・`SUM`/`AVG`/`MIN`/`MAX(id)`）に
/// 限り、`visible_cache`（`crate::sql::visible_cache::VisibleBitmapCache`）が
/// 同一テーブル世代でヒットすれば `user_rows/{table}` を一切開かずに
/// `visible_ids` を反復して集計する（A1〜A5 全段の省略。`core.rs::EngineCore`
/// の `Statement::Aggregate` アームから渡される）。ミス時は従来どおり全行走査
/// するが、その走査に相乗りしてスナップショットを構築し `insert` する
/// （`DecodeTier::Fast` はこの走査で dim・metadata の構造検証を毎行実施済みのため、
/// 構築コストは実質ゼロ）。`GROUP BY`（`sql::group_by`
/// への分岐）・`DimAndScalar`/`Embedding` tier はこのキャッシュの対象外
/// （詳細・スコープ判断は `docs/design/visible-bitmap-cache.md` 参照）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_aggregate_with_group_limits(
    read_txn: &impl crate::storage::read_source::ReadSource,
    ctx: &PolicyContext,
    schema: &TableSchema,
    bound: &BoundAggregate,
    // 集計結果（`MIN`/`MAX(<TEXT 列>)` の累計
    // バイト数。`GROUP BY` ありは `sql::group_by::execute_grouped_aggregate` の
    // グループキー・TEXT 集計状態の累計）が、完成した [`QueryResult`] を
    // 呼び出し元へ返す前ではなく生成中に頭打ちになるようにする上限。通常の
    // （カーソル非経由の）呼び出しは [`MAX_AGGREGATE_RESULT_BYTES`]（既存挙動を
    // 変えない大きな既定値）を渡し、`sql::cursor::CursorStatement::Declare` の
    // 内側実行（`core.rs::EngineCore::execute_cursor_inner_query`）だけがより
    // 小さい [`crate::sql::cursor::MAX_CURSOR_BYTES_PER_SESSION`] を明示的に渡す
    // （`sql::scan::execute_scan_with_budget` と同じ設計判断）。
    max_result_bytes: usize,
    visible_cache: Option<crate::sql::visible_cache::VisibleCacheAccess<'_>>,
    // Issue #475: スカラー列二次索引（`sql::scalar_index::ScalarIndex`）経由の
    // 候補削減。索引対応述語（`TEXT` 列の等価・前方一致・`id` の単純比較）を
    // 持つ `WHERE` 付き集計に限り、`arena_cache`（RLS 段適用済みスナップ
    // ショット）・`scalar_cache`（索引本体）の双方が揃っている場合に消費する。
    // `GROUP BY` ありは [`crate::sql::group_by::execute_grouped_aggregate`] へ
    // そのまま引き継ぐ（列挙形・候補走査形の判断はそちら側の責務）。
    arena_cache: Option<crate::sql::arena_cache::ArenaCacheAccess<'_>>,
    scalar_cache: Option<crate::sql::scalar_index::ScalarCacheAccess<'_>>,
    // Issue #1550: `GROUP BY` の列数・グループ数の起動時設定（`EngineCore` が保持）。
    // `GROUP BY` ありの分岐でだけ [`crate::sql::group_by::execute_grouped_aggregate`] へ渡す。
    group_limits: crate::group_by_limits::GroupByLimits,
) -> Result<QueryResult, SqlSurfaceError> {
    // 書き込みトランザクション由来（自トランザクションの未 commit 変更を読む経路。
    // Issue #1179）ではテーブル世代キーのキャッシュを一切使わない（未 commit の
    // 内容から作ったエントリを共有しない。`storage::read_source` モジュールドキュメント
    // 「キャッシュの構造的ゲート」参照）。
    //
    // RLS-13（Issue #2276）: 利用者ポリシーは行を読むのと同じスナップショットから 1 回だけ解決する。
    // 適用表では、ポリシーを反映できない高速経路（可視 id ビットマップ・アリーナ・スカラー索引の
    // 相乗り/候補削減）を使わず、ポリシー段を通る通常の走査へ倒す（件数をそのまま返さない）。
    let policy = crate::sql::row_policy::resolve_row_policy(
        read_txn,
        ctx,
        schema,
        &bound.table,
        crate::sql::row_policy::PolicyCmd::Select,
    )?;
    let (visible_cache, arena_cache, scalar_cache) =
        if read_txn.snapshot().is_some() && policy.is_none() {
            (visible_cache, arena_cache, scalar_cache)
        } else {
            (None, None, None)
        };
    // TASK-167（SQL-14）: `GROUP BY` ありは複数行結果を返すため
    // `sql::group_by::execute_grouped_aggregate` へ分岐する（グループ表の有界化・
    // `HAVING`/`ORDER BY`/`LIMIT` はそちらの責務）。`GROUP BY` なしは以下の
    // TASK-166・SQL-13 の単一行経路を維持する（既存挙動は変更しない）。
    if bound.group_by.is_some() {
        return crate::sql::group_by::execute_grouped_aggregate(
            read_txn,
            ctx,
            schema,
            bound,
            max_result_bytes,
            arena_cache,
            scalar_cache,
            group_limits,
        );
    }

    let mut accumulators = Vec::with_capacity(bound.items.len());
    for item in &bound.items {
        accumulators.push(Accumulator::for_item(item)?);
    }
    let max_result_bytes = statement_text_budget(&accumulators, max_result_bytes);
    let budget_plan = ObserveBudgetPlan::new(&bound.items, &accumulators);
    // SQL-25 (c)・TASK-209: `COUNT(DISTINCT)` の中間状態はクエリ全体
    // （`GROUP BY` なしの単一行集計なので `accumulators` の全項目の合計）で
    // 1 つ。Fast 経路（`visible_ids` のみ走査）・全走査のどちらから observe
    // されても同じ予算を共有する（[`observe_with_budgets`] 参照）。
    let mut distinct_budget = crate::sql::distinct::DistinctBudget::new();
    // `VECTOR` 列を宣言するスキーマのみ次元検証を行う（`VECTOR` 列を持たない
    // テーブルは `row_codec`/`storage` 側で常に埋め込み次元 0 として符号化される
    // ため検証対象がない）。`arena.rs::validated_vector_dim_in_txn` と異なり
    // 「`VECTOR` 列が存在しないと失敗する」制約を持たない実装にする（SQL-13 は
    // `VECTOR` 列なしテーブルでの集計を要求するため、本関数は `arena` を経由しない
    // 独自の走査を持つ）。
    let expected_dim = schema.vector_dim();

    // Issue #350: クエリが実際に参照する列集合から、可視行 1 件あたりの最小限の
    // デコード段階（[`DecodeTier`]）を一度だけ決める（`GROUP BY` なしなので
    // `extra_scalar_index` は無し）。新スカラー型（INTEGER〜ENUM。TABLE-13・
    // TASK-199）の列参照も `ReferencedColumns::derive` が `scalar_mask` へ
    // 反映済みのため、以下の判定式は型を問わず「スカラー列参照の有無」だけを見る
    // （新型ごとの分岐は増えない。#894 で判定式自体の網羅性を確認済み）。
    let mut referenced = ReferencedColumns::derive(
        schema,
        &bound.items,
        &bound.metadata_filters,
        &bound.expr_filters,
        &bound.or_filters,
        &[],
    );
    if let Some(p) = &policy {
        referenced.include_policy(p);
    }
    let tier = select_decode_tier(
        &referenced,
        !bound.expr_filters.is_empty() || !bound.or_filters.is_empty(),
    );

    // Issue #475: `WHERE` が索引対応述語のみ（`classify_scalar_plan` が
    // `PlainScan` 以外）で構成される場合、`user_rows/{table}` の全行走査
    // （O(N)）ではなく `ScalarIndex::resolve_candidates` が絞った候補
    // （概ね O(|hits|)）だけを走査する。`VECTOR` 列を持たないテーブル
    // （SQL-13）はこの索引の構築材料（`SqlArenaSnapshot`／`VectorArena`）を
    // 持てないため対象外。`Fast` tier（`WHERE` 自体が無い）はこの gate に
    // 到達しない（`classify_scalar_plan` は `metadata_filters`・`expr_filters`
    // が両方空なら常に `PlainScan`）。索引が使えない・構築できない・選択度が
    // 悪いなど、あらゆる縮退はこのブロックの外（後続の既存全走査ループ）へ
    // フォールバックするだけでクエリの正しさに影響しない（fail-closed。
    // モジュール「Issue #475」節参照）。
    if let (Some(expected_dim), Some(arena_access), Some(scalar_access)) = (
        schema.vector_dim(),
        arena_cache.as_ref(),
        scalar_cache.as_ref(),
    ) {
        let scalar_shape = crate::sql::scalar_plan::ScalarShapeInput {
            scalar_prefilter: true,
            metadata_filters: &bound.metadata_filters,
            expr_filters: &bound.expr_filters,
            or_filters: &bound.or_filters,
        };
        // INDEX-10（Issue #1650）: 式索引の式一致を分類・候補収集の双方へ同じ `finder` で渡す
        // （`sql::exec` と同じ単一情報源。opt-in なし・式候補なしは空のマッチャ＝従来どおり）。
        let expr_matcher = crate::sql::scalar_index::resolve_expression_matcher_in_txn(
            crate::storage::read_source::require_snapshot(read_txn)?,
            &bound.table,
            schema,
            scalar_access.declarations_enabled,
            &bound.expr_filters,
        );
        let expr_finder = |e: &crate::sql::udf_call::BoundExpr,
                           ty: crate::sql::udf_call::ExprType| {
            expr_matcher.find(e, ty)
        };
        if crate::sql::scalar_plan::classify_scalar_plan_with(&scalar_shape, &expr_finder)
            != crate::sql::scalar_plan::ScalarPlan::PlainScan
        {
            if let Some(result) = try_scalar_index_aggregate(
                crate::storage::read_source::require_snapshot(read_txn)?,
                ctx,
                schema,
                bound,
                &referenced,
                expected_dim,
                arena_access,
                scalar_access,
                max_result_bytes,
                &expr_finder,
            )? {
                return Ok(result);
            }
        }
    }

    // Issue #478: `DecodeTier::Fast` に限り、同一テーブル世代で構築済みの可視
    // `id` 集合がキャッシュにあれば `user_rows/{table}` を一切開かずに集計する
    // （A1〜A5 全段の省略。モジュールドキュメント参照）。`expr_scratch` は
    // `Accumulator::observe` の必須引数だが `Fast` 到達時の入力
    // （`AllVisible`/`IdU64`）は `ScalarExpr` を持たないため未使用のまま渡す。
    if tier == DecodeTier::Fast {
        if let Some(access) = &visible_cache {
            if let Some(snapshot) = read_txn
                .snapshot()
                .and_then(|snap| access.cache.lookup(access.storage, snap, &bound.table, ctx))
            {
                // Issue #3213: 純粋な `COUNT(*)` だけなら件数は可視 id スライス長で確定する。
                // スライスは RLS・TABLE-12 検査済みの可視行の正確な集合で、キャッシュは同一
                // テーブル世代・同一 ctx でのみ命中する（`VisibleCacheAccess::lookup` の契約。
                // ポリシー適用表と書き込み Tx は上流で `visible_cache = None`）。行ごとの
                // 観測を省き、中断確認（Issue #3208）は非空のとき先頭の 1 回だけ維持する。
                if is_pure_count_star(bound, &accumulators) {
                    let ids = snapshot.visible_ids();
                    if !ids.is_empty() {
                        crate::interrupt::RowCheck::new().tick()?;
                    }
                    let n = u64::try_from(ids.len())
                        .map_err(|_| accumulator_bug("visible id count exceeds u64 range"))?;
                    for accumulator in accumulators.iter_mut() {
                        accumulator.observe_present_n(n)?;
                    }
                    return finish_aggregate_result(
                        accumulators,
                        bound,
                        schema,
                        0,
                        max_result_bytes,
                    );
                }
                // Issue #3214: `SUM`／`AVG`／`MIN`／`MAX(id)`（と `COUNT(*)`／`COUNT(id)`）だけなら
                // 可視 id スライスを 1 パスで畳み込み、結果を項目順に各アキュムレータへ反映する。
                // 前提（RLS・TABLE-12 検査済みの同一 ctx・同一世代）は上の Issue #3213 と同じ。
                // 形が外れる場合（FILTER・DISTINCT・式・列・分散系など）は従来の行ループのまま。
                if is_visible_id_fold(bound, &accumulators) {
                    let needs = IdFoldNeeds::of(&accumulators);
                    let stats = fold_visible_ids(snapshot.visible_ids(), needs)?;
                    for accumulator in accumulators.iter_mut() {
                        accumulator.absorb_id_stats(&stats)?;
                    }
                    return finish_aggregate_result(
                        accumulators,
                        bound,
                        schema,
                        0,
                        max_result_bytes,
                    );
                }
                let mut expr_scratch: Vec<StackValue> = Vec::new();
                let empty_vector = RowVector {
                    dim: 0,
                    values: None,
                };
                // `TextMin`/`TextMax` はこの経路（`AllVisible`/`IdU64`/
                // `COUNT(DISTINCT id)` のみ到達）には現れないため、`TEXT` 予算の
                // 累計はこの分岐専用のローカル変数で十分（後続の全走査分岐とは
                // 独立）。`COUNT(DISTINCT)` の予算（`distinct_budget`）は関数
                // 全体で共有する。
                let mut fast_path_text_accumulator_bytes: usize = 0;
                // Issue #3208: 確認は行ループ局所のカウンタで N 行ごと（最初の行は必ず評価）。
                let mut row_check = crate::interrupt::RowCheck::new();
                for &id in snapshot.visible_ids() {
                    // Issue #1952: 協調的中断の確認点（スナップショット可視行の集約ループ。
                    // commit 前の読み取り経路）。
                    row_check.tick()?;
                    if budget_plan.needs_distinct_budget {
                        for (accumulator, item) in accumulators.iter_mut().zip(&bound.items) {
                            observe_with_budgets(
                                accumulator,
                                item,
                                id,
                                &empty_vector,
                                &[],
                                &mut expr_scratch,
                                &mut fast_path_text_accumulator_bytes,
                                max_result_bytes,
                                &mut distinct_budget,
                            )?;
                        }
                    } else {
                        for (accumulator, item) in accumulators.iter_mut().zip(&bound.items) {
                            observe_light(
                                accumulator,
                                item,
                                id,
                                &empty_vector,
                                &[],
                                &mut expr_scratch,
                                &mut fast_path_text_accumulator_bytes,
                                max_result_bytes,
                            )?;
                        }
                    }
                }
                return finish_aggregate_result(
                    accumulators,
                    bound,
                    schema,
                    fast_path_text_accumulator_bytes,
                    max_result_bytes,
                );
            }
        }
    }

    let row_table_name = catalog::user_rows_table_name(&bound.table);
    let table = match read_txn.open_table(catalog::user_rows_table_def(&row_table_name)) {
        Ok(t) => Some(t),
        // 対象テーブルの行が 1 件も書き込まれていない（行テーブル自体が未作成）は
        // 空集合として扱う（既存の検索 SELECT 実行経路
        // `arena::build_filtered_with_rows_in_txn` と同じ契約）。
        Err(redb::TableError::TableDoesNotExist(_)) => None,
        Err(e) => {
            return Err(SqlSurfaceError::Internal {
                detail: format!(
                    "aggregate row scan failed: {}",
                    catalog::map_row_table_error(e)
                ),
            })
        }
    };

    // 可視行ごとの embedding デコード先スクラッチバッファ（Issue #349・Issue #314
    // 横展開）。行ごとに新しい `Vec<f32>` を確保する代わりにループ外で 1 本だけ
    // 確保し、`storage::decode_row_body_into` が `clear()` 後に書き込む。同一
    // テーブルは全行同一次元のため、初回のみ確保が発生し 2 行目以降は再確保なしで
    // 使い回せる（`arena.rs::build_filtered_with_rows_and_limits_in_txn` と同じ方針）。
    let mut embedding_scratch: Vec<f32> = Vec::new();

    // `ExprProgram::eval` の明示スタック。[`StackValue`] は行 `embedding` への借用を
    // 保持しないため、`embedding_scratch` を毎行 `&mut` で上書きデコードするこの
    // ループの外でも 1 回だけ確保し使い回せる。
    let mut expr_scratch: Vec<StackValue> = Vec::new();

    // `MIN`/`MAX(<TEXT 列>)` の累計バイト数予算
    // （[`accumulate_text_budget`] ドキュメント参照）。
    let mut total_text_accumulator_bytes: usize = 0;

    // Issue #478: `DecodeTier::Fast` のミス時（上のキャッシュヒット判定で
    // 早期リターンしなかった場合）は、この既存走査に相乗りして可視行の `id` を
    // 記録する（同じ走査の中で `verify_row_key_tenant` 済みの行のみ記録するため
    // 追加コストは実質ゼロ）。`Fast` 以外の tier ではキャッシュを構築しない
    // （スコープ判断は `docs/design/visible-bitmap-cache.md` 参照）。
    let mut visible_builder = if tier == DecodeTier::Fast && visible_cache.is_some() {
        Some(crate::sql::visible_cache::VisibleSnapshotBuilder::new())
    } else {
        None
    };

    if let Some(table) = table {
        // Issue #3208: 確認は行ループ局所のカウンタで N 行ごと。物理行ごとに進める。
        let mut row_check = crate::interrupt::RowCheck::new();
        'rows: for entry in table.iter().map_err(storage_internal)? {
            let (k, v) = entry.map_err(storage_internal)?;
            let (key_tenant, id) = k.value();
            let buf = v.value();

            // Issue #1798: 協調的中断の確認点（commit 前の読み取りループ。RLS の continue より前）。
            row_check.tick()?;

            // RLS 段（無条件・デコード前）: `arena.rs` の走査ループと同一の順序
            // （ヘッダのみ読み `predicate` 相当を通過しない行は embedding・
            // metadata を一切デコードしない）。不可視行の破損状態が対象テナントの
            // クエリ可用性へ干渉しない設計を踏襲する（security.md P0「テナント境界」）。
            // `offset` は本体デコードの再開位置（[`storage::decode_row_body_into`] へそのまま渡す。Issue #349:
            // ここで一度ヘッダを読んだ後に本体デコード関数の内部でヘッダを
            // もう一度読む二重デコードを、`DecodeTier::Embedding` 到達時は
            // 避ける）。
            let (tenant_id, visibility, offset) =
                storage::decode_row_header(buf).map_err(storage_internal)?;
            if !ctx.is_visible(tenant_id, visibility) {
                continue;
            }

            // 可視行・常に: 複合キー側の `key_tenant` とヘッダ側 `tenant_id` の
            // 不一致（内部バグ・raw redb 書き込みによる異常）を fail-closed に
            // 拒否する（対象ビヘイビア: TABLE-12）。以降の embedding・metadata デコードは
            // `tier`（Issue #350）に応じて必要な範囲のみ行う。
            storage::verify_row_key_tenant(key_tenant, tenant_id).map_err(storage_internal)?;

            // Issue #478: 可視行・TABLE-12 検査済みの `id` をキャッシュ構築用に
            // 記録する（`visible_builder` は `DecodeTier::Fast` かつキャッシュ
            // アクセスが渡された場合のみ `Some`）。
            if let Some(builder) = visible_builder.as_mut() {
                builder.mark_visible(id);
            }

            // 可視行・必要時のみ（Issue #350: embedding 非参照集計のデコード
            // スキップと必要列限定デコード）: `tier` が要求する範囲だけ dim・
            // metadata・embedding をデコードする。`DecodeTier::Fast` は
            // embedding・metadata を一切デコードしないため、`dim` は次元検証の
            // 対象を持たない `0` で表す（ファストパス到達条件は `VECTOR` 列・
            // スカラー列のいずれも参照しないため、この値が誤って観測に使われる
            // ことはない）。
            // `DecodeTier::Fast` も `DecodeTier::DimAndScalar` と同じ
            // `decode_row_dim_and_metadata_borrowed`（ヒープ確保を伴わない構造検証
            // のみ・embedding は境界検証のみで `Vec<f32>` へ確保しない）を必ず通す
            // （`Fast` が構造検証を省略すると、embedding/metadata セクションの切断・
            // 長さ不整合・次元不一致を持つ破損した可視行を集計結果へ含める fail-open に
            // なるため。`Fast` が省略するのは metadata の `&str` 化・保持
            // （`scan_scalar_columns_masked`。呼び出し側で
            // `any_scalar_column_referenced()` が偽の場合は既に省略済み）と
            // embedding の `f32` 変換・確保（`decode_row_embedding_and_metadata_into`）
            // だけであり、破損検知（`XX000`）は全 tier で維持する）。
            let (dim, metadata): (u32, &[u8]) = match tier {
                DecodeTier::Fast | DecodeTier::DimAndScalar => {
                    storage::decode_row_dim_and_metadata_borrowed(buf).map_err(storage_internal)?
                }
                DecodeTier::Embedding => {
                    // 上で読み済みの `offset`（ヘッダ直後の再開位置）を引き継ぎ、
                    // ヘッダの二重デコードを避ける（Issue #349）。
                    storage::decode_row_body_into(buf, offset, &mut embedding_scratch)
                        .map_err(storage_internal)?
                }
            };
            // `dim == 0` = `VECTOR` 列が未設定（NULL、TABLE-5 の
            // `ALTER TABLE ADD COLUMN` で追加された nullable 列を含む）という
            // `storage::Row` の既存契約に従い、次元検証は値が実際に存在する行に
            // だけ行う。空を無条件に次元不一致として拒否すると、`COUNT(*)` 等
            // `VECTOR` 値を参照しない集計まで nullable 列の NULL 行で `XX000`
            // 失敗する。`DecodeTier::Fast` も dim を実際に読むためこの検証を
            // 同じく経る。
            if let Some(expected) = expected_dim {
                if dim != 0 && dim != expected {
                    return Err(SqlSurfaceError::Internal {
                        detail: "aggregate row scan failed: embedding dimension mismatch"
                            .to_string(),
                    });
                }
            }

            // マスク外の列は presence・長さ・バッファ境界・UTF-8 妥当性の構造検証
            // だけを行い `&str` 化・保持を省略する。`referenced.scalar_mask()` が
            // 全列 `false`（どの列も参照しない。`COUNT(*)`・`SUM(id)` 等）でも
            // 構造検証自体は省略しない（丸ごと省略すると metadata の presence・列長・UTF-8・
            // 余剰バイトの構造検証が行われず、破損した可視行を検出できないまま集計が
            // 成功する fail-open になるため）。
            //
            // `DecodeTier::Fast` は `docs/design/aggregate-decode-skip.md` の tier
            // 契約どおり [`row_codec::validate_scalar_columns`]（検証専用・`Vec`
            // 確保なし）を使う（`Fast` は毎行の `Vec<Option<&str>>` 確保自体を省略する
            // tier 契約）。`Fast` 到達時は `scalar_mask` が全列 `false` かつ
            // `metadata_filters`・`expr_filters` が空（tier 決定条件）であるため、
            // 空スライスで安全に代用できる（`matches_all` は無条件で真、
            // `Accumulator::observe` の `TextColumn` はこの tier では出現しない）。
            let scanned: Vec<Option<row_codec::ScalarRef<'_>>> = match tier {
                DecodeTier::Fast => {
                    row_codec::validate_scalar_columns(schema, metadata)?;
                    Vec::new()
                }
                DecodeTier::DimAndScalar | DecodeTier::Embedding => {
                    row_codec::scan_scalar_columns_masked(
                        schema,
                        metadata,
                        Some(referenced.scalar_mask()),
                    )?
                }
            };
            // Issue #919・SQL-26: `expr_filters`（`WHERE`）が参照する `TEXT` 列は
            // `ReferencedColumns::derive` が `scalar_mask` へ反映済みのため、
            // `scanned` をそのまま `.as_text()` へ写せばよい（`sql::scan` と同じ
            // 契約）。

            // POLICY 段（RLS-13・Issue #2276）: テナント境界の内側・利用者の `WHERE` より前。
            if let Some(policy) = &policy {
                let policy_embedding: &[f32] = match tier {
                    DecodeTier::Embedding => embedding_scratch.as_slice(),
                    DecodeTier::Fast | DecodeTier::DimAndScalar => &[],
                };
                if !policy.passes(
                    &scanned,
                    id,
                    policy_embedding,
                    dim as usize,
                    &mut expr_scratch,
                )? {
                    continue;
                }
            }

            // SCALAR 段（WHERE）: 既存の検索 SELECT 実行経路（`sql::exec`）と同じ
            // 意味論（等価・前方一致条件 → 式述語の順）で適用する。
            if !declarative_filter::matches_all(&bound.metadata_filters, &scanned) {
                continue;
            }
            // `expr_filters` が embedding を参照する場合のみ実データを渡す
            // （`references_embedding` は `tier` 決定時と同じ判定関数）。参照しない
            // 式は `id` のみで評価できるため空スライスで安全に評価できる。評価自体は
            // 束縛時にステップ列コンパイル済みの `expr_filter_programs`（`expr_filters`
            // と要素数・評価順が 1 対 1 対応。Issue #353）を使う。
            for (expr, program) in bound.expr_filters.iter().zip(&bound.expr_filter_programs) {
                let embedding: &[f32] = if udf_call::references_embedding(expr) {
                    match tier {
                        DecodeTier::Embedding => embedding_scratch.as_slice(),
                        // `tier` 決定は `expr_filters` の embedding 参照有無も
                        // 見ているため到達しない（実装バグの検出用）。
                        DecodeTier::Fast | DecodeTier::DimAndScalar => {
                            return Err(accumulator_bug(
                                "WHERE expression references the VECTOR column but tier did not decode it",
                            ))
                        }
                    }
                } else {
                    &[]
                };
                match program.eval(id, embedding, &scanned, &mut expr_scratch)? {
                    ExprValue::Bool(true) => {}
                    // NULL（UNKNOWN）は `WHERE` で偽と同義に扱う（Issue #919・
                    // SQL-26（AC2）と Issue #921・SQL-26 の共有契約）。
                    ExprValue::Bool(false) | ExprValue::Null => continue 'rows,
                    // 束縛段（`sql::parser::bind_where_predicates`）が `WHERE` 式
                    // 述語の型を `Bool` に限定済みのため到達しない。
                    _ => {
                        return Err(SqlSurfaceError::invalid_input(
                            "WHERE expression did not evaluate to a boolean",
                        ))
                    }
                }
            }
            // TASK-208・SQL-24（Issue #912）: `WHERE` の OR 群を、既存のメタデータ
            // フィルタ・式述語と同じ SCALAR 段の一部として適用する。
            for group in &bound.or_filters {
                let group_embedding: &[f32] = match tier {
                    DecodeTier::Embedding => embedding_scratch.as_slice(),
                    DecodeTier::Fast | DecodeTier::DimAndScalar => &[],
                };
                if !group.matches(
                    &scanned,
                    id,
                    group_embedding,
                    dim as usize,
                    &mut expr_scratch,
                )? {
                    continue 'rows;
                }
            }

            // defense-in-depth（RlsSafetyNet と同趣旨）: 上のヘッダ由来判定と
            // 独立した検査ではなく、ヘッダから取り出した同じ `tenant_id`・
            // `visibility` に対して `PolicyContext::is_visible` を再適用するだけの
            // 重ね掛け。デコード前判定が唯一の防御線にならないようにする
            // （security.md P0）。
            if !ctx.is_visible(tenant_id, visibility) {
                continue;
            }

            // AGG 段。
            let vector = RowVector {
                dim,
                values: match tier {
                    DecodeTier::Embedding => Some(embedding_scratch.as_slice()),
                    DecodeTier::Fast | DecodeTier::DimAndScalar => None,
                },
            };
            if budget_plan.needs_distinct_budget {
                for (accumulator, item) in accumulators.iter_mut().zip(&bound.items) {
                    observe_with_budgets(
                        accumulator,
                        item,
                        id,
                        &vector,
                        &scanned,
                        &mut expr_scratch,
                        &mut total_text_accumulator_bytes,
                        max_result_bytes,
                        &mut distinct_budget,
                    )?;
                }
            } else {
                for (accumulator, item) in accumulators.iter_mut().zip(&bound.items) {
                    observe_light(
                        accumulator,
                        item,
                        id,
                        &vector,
                        &scanned,
                        &mut expr_scratch,
                        &mut total_text_accumulator_bytes,
                        max_result_bytes,
                    )?;
                }
            }
        }
    }

    // Issue #478: 走査が正常に完了した場合のみ、採取した可視 `id` 集合を
    // キャッシュへ反映する（構築中にエラーで抜けた場合はここへ到達しないため
    // 非登録のまま——キャッシュは常に検証済みの行だけを保持する）。世代の
    // 読み取りに失敗した場合もキャッシュへ登録しないだけで、クエリ応答自体は
    // 確定済みの集計結果をそのまま返す（fail-closed: 判定できないなら常駐
    // させない。`sql/exec.rs` の `SqlArenaCache` 挿入と同じ方針）。
    if let (Some(builder), Some(access)) = (visible_builder, &visible_cache) {
        if let Ok(generation) = crate::catalog::table_generation_in_txn(read_txn, &bound.table) {
            if let Some(snapshot) = builder.finish(ctx.clone(), generation) {
                access
                    .cache
                    .insert(access.storage, &bound.table, ctx, snapshot);
            }
        }
    }

    finish_aggregate_result(
        accumulators,
        bound,
        schema,
        total_text_accumulator_bytes,
        max_result_bytes,
    )
}

/// [`AggregateInput::TypedExpr`] の式の型に対応する結果列型（SQL-57・Issue #1809）。
/// `MIN`/`MAX` の結果型・アキュムレータ選択が共有する。束縛段が受理しない型は `None`。
pub(crate) fn typed_expr_column_type(
    ty: crate::sql::udf_call::ExprType,
) -> Option<crate::catalog::ColumnType> {
    use crate::catalog::ColumnType;
    use crate::sql::udf_call::ExprType;
    match ty {
        ExprType::Text => Some(ColumnType::Text),
        ExprType::Date => Some(ColumnType::Date),
        ExprType::Timestamp => Some(ColumnType::Timestamp),
        ExprType::Time => Some(ColumnType::Time),
        ExprType::TimestampTz => Some(ColumnType::TimestampTz),
        _ => None,
    }
}

/// 集計項目の結果列の静的型（Issue #1173。WIRE-13・TABLE-13 のポインタ）。
///
/// wire-server が型 OID を公告する根拠（[`ColumnMeta::Computed`] の `ty`）で、
/// `Accumulator::finish` が返す `Cell` の型と 1 対 1 に対応する唯一の情報源。
/// `Accumulator::new` が拒否する（到達しない）組み合わせは `None`（wire では text
/// フォールバック）にする。
pub(crate) fn aggregate_result_type(
    func: AggregateFunc,
    input: &AggregateInput,
) -> Option<crate::catalog::ColumnType> {
    use crate::catalog::ColumnType;
    use AggregateFunc::{Avg, Count, Max, Min, Sum};
    Some(match (func, input) {
        (Count, _) => ColumnType::BigInt,
        // `id` は u64 全域を取りうるため `ColumnMeta::Id` と同じく numeric で公告する。
        (Sum | Min | Max, AggregateInput::IdU64) => ColumnType::Numeric {
            precision: 20,
            scale: 0,
        },
        // Issue #2270: 整数・`id` の AVG は numeric。名目 scale 16 は列メタ用で、
        // セルの scale は値ごとに変わる（`integer_avg_cell`）。
        (Avg, AggregateInput::IdU64) => AVG_INTEGER_RESULT_TYPE,
        (Sum, AggregateInput::IntegerColumn(_) | AggregateInput::SmallIntColumn(_)) => {
            ColumnType::BigInt
        }
        // Issue #2271（TABLE-13）: `sum(int8)` は PostgreSQL と同じく numeric。
        (Sum, AggregateInput::BigIntColumn(_)) => ColumnType::Numeric {
            precision: crate::numeric::MAX_PRECISION,
            scale: 0,
        },
        (
            Avg,
            AggregateInput::IntegerColumn(_)
            | AggregateInput::SmallIntColumn(_)
            | AggregateInput::BigIntColumn(_),
        ) => AVG_INTEGER_RESULT_TYPE,
        (Min | Max, AggregateInput::IntegerColumn(_)) => ColumnType::Integer,
        (Min | Max, AggregateInput::SmallIntColumn(_)) => ColumnType::SmallInt,
        (Min | Max, AggregateInput::BigIntColumn(_)) => ColumnType::BigInt,
        // `SUM(REAL)` は PostgreSQL と同じく real（`Accumulator::RealSum`）。
        (Sum | Min | Max, AggregateInput::RealColumn(_)) => ColumnType::Real,
        (Avg, AggregateInput::RealColumn(_)) => ColumnType::Double,
        // SQL-72 (3)・Issue #2038・#2039: 列・式とも次元つき vector で公告する（式の次元は宣言次元。集合演算の型ゲートが検出できるようにする）。
        (
            Sum | Avg,
            AggregateInput::VectorColumn { dim } | AggregateInput::VectorExpr { dim, .. },
        ) => ColumnType::Vector(*dim),
        (Sum | Avg | Min | Max, AggregateInput::DoubleColumn(_)) => ColumnType::Double,
        (Sum | Avg | Min | Max, AggregateInput::ScalarExpr { .. }) => ColumnType::Double,
        (
            Min | Max,
            AggregateInput::NumericColumn {
                precision, scale, ..
            },
        ) => ColumnType::Numeric {
            precision: *precision,
            scale: *scale,
        },
        (Sum, AggregateInput::NumericColumn { scale, .. }) => ColumnType::Numeric {
            precision: crate::numeric::MAX_PRECISION,
            scale: *scale,
        },
        (
            Avg,
            AggregateInput::NumericColumn {
                precision, scale, ..
            },
        ) => ColumnType::Numeric {
            precision: crate::numeric::MAX_PRECISION,
            scale: numeric_avg_result_scale(*precision, *scale),
        },
        (Min | Max, AggregateInput::DateColumn(_)) => ColumnType::Date,
        (Min | Max, AggregateInput::TimestampColumn(_)) => ColumnType::Timestamp,
        (Min | Max, AggregateInput::TimeColumn(_)) => ColumnType::Time,
        (Min | Max | Sum | Avg, AggregateInput::IntervalColumn(_)) => ColumnType::Interval,
        (Min | Max, AggregateInput::TimestampTzColumn(_)) => ColumnType::TimestampTz,
        (Min | Max, AggregateInput::TextColumn(_) | AggregateInput::CollatedTextColumn { .. }) => {
            ColumnType::Text
        }
        // SQL-57・Issue #1809: 非スカラー式の `MIN`/`MAX` は式の型がそのまま結果型。
        (Min | Max, AggregateInput::TypedExpr { ty, .. }) => typed_expr_column_type(*ty)?,
        (AggregateFunc::StringAgg, AggregateInput::StringAgg(_)) => ColumnType::Text,
        // Issue #1823・SQL-59: `GROUPING()` は int4 のビットマスク（セルは `Cell::SignedInteger`）。
        (AggregateFunc::Grouping, AggregateInput::GroupingKeys(_)) => ColumnType::Integer,
        (
            AggregateFunc::BoolAnd | AggregateFunc::BoolOr | AggregateFunc::Every,
            AggregateInput::BooleanColumn(_) | AggregateInput::BoolExpr { .. },
        ) => ColumnType::Boolean,
        // `array_agg` は入力の型の 1 次元配列（要素数の上限は `MAX_ARRAY_ELEMENTS`）。公告できない
        // 要素型（`ArrayType::new` が拒否する位取り）は `None`（wire では text フォールバック）。
        (AggregateFunc::JsonAgg, AggregateInput::ArrayAgg(_)) => ColumnType::Json,
        (AggregateFunc::JsonbAgg, AggregateInput::ArrayAgg(_)) => ColumnType::Jsonb,
        (AggregateFunc::ArrayAgg, AggregateInput::ArrayAgg(inp)) => ColumnType::Array(
            crate::catalog::ArrayType::new(inp.elem, crate::catalog::MAX_ARRAY_ELEMENTS).ok()?,
        ),
        // SQL-57・Issue #1803: 分散系は整数系・`id`・numeric 列が numeric（名目 scale は列メタ用で、
        // セルの scale は値ごとに変わる）、浮動小数列・数値式が double。
        (
            AggregateFunc::Variance
            | AggregateFunc::VarPop
            | AggregateFunc::VarSamp
            | AggregateFunc::Stddev
            | AggregateFunc::StddevPop
            | AggregateFunc::StddevSamp,
            AggregateInput::IdU64
            | AggregateInput::IntegerColumn(_)
            | AggregateInput::SmallIntColumn(_)
            | AggregateInput::BigIntColumn(_),
        ) => AVG_INTEGER_RESULT_TYPE,
        (
            AggregateFunc::Variance
            | AggregateFunc::VarPop
            | AggregateFunc::VarSamp
            | AggregateFunc::Stddev
            | AggregateFunc::StddevPop
            | AggregateFunc::StddevSamp,
            AggregateInput::NumericColumn { scale, .. },
        ) => ColumnType::Numeric {
            precision: crate::numeric::MAX_PRECISION,
            scale: scale
                .saturating_mul(2)
                .clamp(16, crate::numeric::MAX_PRECISION),
        },
        (
            AggregateFunc::Variance
            | AggregateFunc::VarPop
            | AggregateFunc::VarSamp
            | AggregateFunc::Stddev
            | AggregateFunc::StddevPop
            | AggregateFunc::StddevSamp,
            AggregateInput::RealColumn(_)
            | AggregateInput::DoubleColumn(_)
            | AggregateInput::ScalarExpr { .. },
        ) => ColumnType::Double,
        _ => return None,
    })
}

/// 集計（`GROUP BY` の有無を問わない）の出力列メタを `bound.projection` の列順で
/// 組み立てる（Issue #1173）。実行経路（`finish_aggregate_result`・
/// `sql::group_by` の PROJECT 段）と Describe（`sql::describe::aggregate_columns`）
/// が共有し、両者の列メタが構造的に一致する。`GROUP BY` キー列の型は束縛したキー対象
/// から導出する（Issue #1407・WIRE-13/14 のポインタ。列は `schema` の列型、疑似列 `id` は
/// `NUMERIC(20,0)`。実セルは `order_value_to_cell` が同じ型から生成するため、公告型と
/// セルが一致する）。束縛の不変条件に反する状態（式キー・範囲外の列添字）は
/// fail-closed で `Internal`（`XX000`）。
pub(crate) fn aggregate_projection_columns(
    bound: &BoundAggregate,
    schema: &TableSchema,
) -> Result<Vec<ColumnMeta>, SqlSurfaceError> {
    use crate::sql::parser::BoundOrderTarget;
    bound
        .projection
        .iter()
        .map(|col| match col {
            crate::sql::parser::ProjectionColumn::GroupKey { name, key_index } => {
                let target = bound
                    .group_by
                    .as_ref()
                    .and_then(|g| g.keys.get(*key_index))
                    .map(|k| k.target)
                    .ok_or_else(|| accumulator_bug("projection key_index has no bound key"))?;
                let ty = match target {
                    BoundOrderTarget::Id => crate::catalog::ColumnType::Numeric {
                        precision: 20,
                        scale: 0,
                    },
                    BoundOrderTarget::Column(index) => schema
                        .columns
                        .get(index)
                        .ok_or_else(|| accumulator_bug("group key column index out of range"))?
                        .ty
                        .clone(),
                    // Issue #1818・SQL-58: 式キーは束縛時に確定した結果列型を公告する。
                    // 型を公告できない式キーは束縛段が参照を拒否済みで、到達したら不変条件違反。
                    BoundOrderTarget::Expr(j) => bound
                        .group_by
                        .as_ref()
                        .and_then(|g| g.key_exprs.get(j))
                        .and_then(|k| k.result_ty.clone())
                        .ok_or_else(|| {
                            accumulator_bug("group key expression has no result type")
                        })?,
                };
                Ok(ColumnMeta::Computed {
                    name: name.clone(),
                    ty: Some(ty),
                })
            }
            crate::sql::parser::ProjectionColumn::Aggregate { item_index, name } => {
                Ok(ColumnMeta::Computed {
                    name: name.clone(),
                    ty: bound
                        .items
                        .get(*item_index)
                        .and_then(aggregate_item_result_type),
                })
            }
            // 集計式項目（Issue #1541）: 束縛時に確定した結果列型をそのまま公告する。
            crate::sql::parser::ProjectionColumn::Expr {
                name, result_ty, ..
            } => Ok(crate::sql::exec::computed_column_meta(name, result_ty)),
        })
        .collect()
}

/// 集計項目 1 つの結果型。`COUNT(DISTINCT ...)` も `COUNT` と同じ `BigInt`。
fn aggregate_item_result_type(
    item: &crate::sql::parser::BoundAggregateItem,
) -> Option<crate::catalog::ColumnType> {
    aggregate_result_type(item.func, &item.input)
}

/// 確定した [`Accumulator`] 群から単一行の [`QueryResult`] を組み立てる
/// （キャッシュヒット経路・従来の走査経路の両方が共有する終端処理。Issue #478）。
/// Issue #892: `Accumulator::finish` が `Result` を返すようになった
/// （`SUM(INTEGER/BIGINT)` の `i64` 範囲検査・`SUM`/`AVG(NUMERIC)` の 38 桁上限
/// 検査を確定時に行うため）ため、本関数も `Result` を返す。
fn finish_aggregate_result(
    accumulators: Vec<Accumulator>,
    bound: &BoundAggregate,
    schema: &TableSchema,
    text_state_bytes: usize,
    max_result_bytes: usize,
) -> Result<QueryResult, SqlSurfaceError> {
    let mut cells = Vec::with_capacity(bound.items.len());
    for accumulator in accumulators {
        cells.push(accumulator.finish()?);
    }
    // 集計式項目（Issue #1541）が無ければ `projection` は `items` と 1 対 1（`GROUP BY`
    // キー列なし）でセルをそのまま返す。式項目があれば内部集計項目を除いた出力列順で
    // 組み立て直し、式をグループ確定後（ここ）に評価する。
    // 列メタは実行経路・Describe・GROUP BY 経路が共有する
    // `aggregate_projection_columns` で組み立てる（Issue #1173）。
    let columns = aggregate_projection_columns(bound, schema)?;
    // Issue #1819・SQL-58 (4): `GROUP BY` なしの `HAVING` は、可視行（WHERE・RLS 適用後。0 件でも
    // 集計の 1 行は作られる）から確定した単一行に当てる。偽・`NULL` なら 0 行を返す。
    // キャッシュヒット・索引経路・全走査の 3 経路がこの終端処理を共有するため、判定はここだけに置く。
    if let Some(having) = bound.ungrouped_having.as_ref() {
        if !crate::sql::group_by::ungrouped_having_passes(having, schema, &cells)? {
            return Ok(QueryResult {
                columns,
                rows: Vec::new(),
            });
        }
    }
    // `HAVING` だけが使う隠し集計項目は `projection` に現れない。セルをそのまま返すと列数が
    // `columns` とずれるため、`ungrouped_having` があるときは必ず投影を通す。
    let cells = if bound.ungrouped_having.is_some()
        || bound
            .projection
            .iter()
            .any(|c| matches!(c, crate::sql::parser::ProjectionColumn::Expr { .. }))
    {
        crate::sql::group_by::project_ungrouped_row(
            bound,
            schema,
            &cells,
            max_result_bytes,
            text_state_bytes,
            false,
        )?
    } else {
        cells
    };

    Ok(QueryResult {
        columns,
        rows: vec![ResultRow {
            id: 0,
            score: 0.0,
            cells,
        }],
    })
}

/// Issue #3214: 可視 id スライスの畳み込み結果（件数・総和・最小・最大）。
#[derive(Debug, PartialEq, Eq)]
struct IdSliceStats {
    count: u64,
    sum: u128,
    min: Option<u64>,
    max: Option<u64>,
}

/// Issue #3214: 畳み込みで計算が必要な統計（不要な走査を省くための要求集合）。
#[derive(Clone, Copy)]
struct IdFoldNeeds {
    sum: bool,
    minmax: bool,
}

impl IdFoldNeeds {
    fn of(accumulators: &[Accumulator]) -> Self {
        Self {
            sum: accumulators
                .iter()
                .any(|a| matches!(a, Accumulator::IdSum(_) | Accumulator::IdAvg { .. })),
            minmax: accumulators
                .iter()
                .any(|a| matches!(a, Accumulator::IdMin(_) | Accumulator::IdMax(_))),
        }
    }
}

/// Issue #3214: 可視 id スライスを [`ROW_CHECK_INTERVAL`] 件ごとのチャンクで 1 パスに畳み込む。
/// 呼び出し元は `execute_aggregate_with_group_limits` の Fast 分岐（キャッシュ命中時）。
/// 中断確認（Issue #3208・#1952）はチャンク先頭で行い、非空なら必ず 1 回評価する。
/// 総和は `u128` で持つため（id は `u64`・件数は `usize` 上限）オーバーフローしない。
fn fold_visible_ids(ids: &[u64], needs: IdFoldNeeds) -> Result<IdSliceStats, SqlSurfaceError> {
    let count = u64::try_from(ids.len())
        .map_err(|_| accumulator_bug("visible id count exceeds u64 range"))?;
    let mut check = crate::interrupt::RowCheck::new();
    let mut sum: u128 = 0;
    let mut min = u64::MAX;
    let mut max = u64::MIN;
    for chunk in ids.chunks(crate::interrupt::ROW_CHECK_INTERVAL as usize) {
        check.check_chunk()?;
        if needs.sum {
            sum += chunk.iter().map(|&id| u128::from(id)).sum::<u128>();
        }
        if needs.minmax {
            for &id in chunk {
                min = min.min(id);
                max = max.max(id);
            }
        }
    }
    let nonempty = !ids.is_empty();
    Ok(IdSliceStats {
        count,
        sum,
        min: (nonempty && needs.minmax).then_some(min),
        max: (nonempty && needs.minmax).then_some(max),
    })
}

/// Issue #3214: 可視 id スライスの畳み込みで確定してよい形かの判定。全項目が `DISTINCT`・
/// `FILTER` なしで、`COUNT(*)`／`COUNT(id)`／`SUM`／`AVG`／`MIN`／`MAX(id)` のいずれかのときだけ真。
/// それ以外（`GROUPING()`・分散系・式・列・文字列集計など）は偽で従来経路（fail-closed）。
fn is_visible_id_fold(
    bound: &crate::sql::parser::BoundAggregate,
    accumulators: &[Accumulator],
) -> bool {
    !bound.items.is_empty()
        && accumulators.len() == bound.items.len()
        && accumulators.iter().zip(&bound.items).all(|(a, item)| {
            !item.distinct
                && item.filter.is_none()
                && matches!(
                    (a, &item.input),
                    (
                        Accumulator::Count(_),
                        AggregateInput::AllVisible | AggregateInput::IdU64
                    ) | (
                        Accumulator::IdSum(_)
                            | Accumulator::IdAvg { .. }
                            | Accumulator::IdMin(_)
                            | Accumulator::IdMax(_),
                        AggregateInput::IdU64
                    )
                )
        })
}

/// Issue #3213: 可視 id キャッシュ経路で件数のみ加算してよい形かの判定。
/// 全項目が `COUNT(*)`（`DISTINCT`・`FILTER` なし）で、アキュムレータも全て `Count` のとき
/// だけ真。`count_star_only` が許容する `GROUPING()` はここでは除外する（厳格化）。
fn is_pure_count_star(
    bound: &crate::sql::parser::BoundAggregate,
    accumulators: &[Accumulator],
) -> bool {
    count_star_only(&bound.items)
        && accumulators
            .iter()
            .all(|a| matches!(a, Accumulator::Count(_)))
        && bound.items.iter().all(|i| {
            matches!(i.input, AggregateInput::AllVisible) && !i.distinct && i.filter.is_none()
        })
}

/// 集計項目がすべて `COUNT(*)`（[`AggregateInput::AllVisible`]）だけで構成されるかを判定する。
///
/// 真のとき、集計結果は「対象行の**件数**」だけで確定し、行の内容を一切参照しない。
/// このため `sql::scalar_index::ScalarIndex` が返す候補スロット列・値グループが「対象行の
/// 正確な集合」だと静的に保証できる場合に限り、行ごとのデコード・述語再適用
/// （`observe_candidate_slots`／`sql::group_by::observe_group_slots`）を省いて
/// [`Accumulator::observe_present_n`] で件数のみを加算できる。
///
/// **信頼してよい範囲（維持すべき不変条件）**: 索引由来の集合を件数として使えるのは次を
/// すべて満たす場合のみで、1 つでも崩れたら候補再適用・全走査経路へ落とす
/// （索引は「絞る」ことしかできないという多層防御を、この 3 条件下でのみ緩和する）:
///
/// 1. 本関数が `true`（`COUNT(*)` のみ。`COUNT(<列>)` の NULL 意味論は対象外）。
/// 2. `WHERE` が索引で完全被覆されている——`sql::scalar_plan::classify_scalar_plan` が
///    `PlainScan` 以外を返し（索引非対応の残余述語が 1 つでもあれば `PlainScan`）、かつ
///    `ScalarIndex::resolve_candidates` が `Use` を返した場合。`GROUP BY` 列挙形では
///    `WHERE` そのものが空であることが前提。
/// 3. 索引↔スナップショット同一性ガード（行数・構築世代の一致。
///    `ensure_scalar_index_snapshot`／`sql::exec` の SELECT 経路と同じ検査）を通過している
///    ——索引の母集合が当該 `(table, ctx)` の可視集合そのものであることの担保。
///    世代不一致時はこの経路へ入らない。
pub(crate) fn count_star_only(items: &[crate::sql::parser::BoundAggregateItem]) -> bool {
    !items.is_empty()
        && items.iter().all(|item| {
            // Issue #1823: `GROUPING()` は行を観測しない（値は `finish_groups` が計算する）ため、
            // 近道の可否に影響しない。
            item.func.is_grouping()
                || (item.func == crate::sql::allowlist::AggregateFunc::Count
                && matches!(item.input, AggregateInput::AllVisible)
                // SQL-25 (c)・TASK-209: `COUNT(DISTINCT *)` は構文段
                // （`Parser::parse_aggregate_item`）で既に `42601` として拒否
                // 済みのため `AggregateInput::AllVisible` と `distinct: true` が
                // 両立することはないはずだが、多層防御としてここでも明示的に
                // 除外する（索引経由の候補数カウントは異なり値の判定を行わない
                // ため、`distinct` 項目を誤って通すと不正な結果になる）。
                && !item.distinct
                // SQL-57・Issue #1806: `FILTER` つきは行ごとの判定が要るため、索引由来の
                // 候補数をそのまま加算する近道は使えない（全走査・候補再適用へ落とす）。
                && item.filter.is_none())
        })
}

/// `sql::scalar_index::ScalarIndex::resolve_candidates` の候補削減経由で実行
/// できるか試みる。`Ok(Some(_))` は索引経由で確定した応答（呼び出し元はこれを
/// そのまま返す）、`Ok(None)` は索引が使えない・構築できない・選択度が悪い等の
/// 理由で従来の全走査へ委ねるべきことを示す（fail-closed。索引経路の一切の
/// 縮退はここで吸収し、呼び出し元の全走査ループは無変更のまま安全側へ倒れる）。
/// `Err` は実装バグ相当の内部矛盾（[`accumulator_bug`] 等）のみを返す。
#[allow(clippy::too_many_arguments)]
fn try_scalar_index_aggregate(
    read_txn: &redb::ReadTransaction,
    ctx: &PolicyContext,
    schema: &TableSchema,
    bound: &BoundAggregate,
    referenced: &ReferencedColumns,
    expected_dim: u32,
    arena_access: &crate::sql::arena_cache::ArenaCacheAccess<'_>,
    scalar_access: &crate::sql::scalar_index::ScalarCacheAccess<'_>,
    // [`observe_candidate_slots`] へそのまま渡す
    // 結果バイト予算（[`execute_aggregate_with_group_limits`] ドキュメント参照）。
    max_result_bytes: usize,
    // 分類（呼び出し元の `classify_scalar_plan_with`）と同じ式索引の一致判定
    // （INDEX-10、Issue #1650）。候補収集が分類と異なる述語集合を見ないための共有。
    expr_finder: crate::sql::scalar_plan::ExprFinder<'_>,
) -> Result<Option<QueryResult>, SqlSurfaceError> {
    // キャッシュ照会・再利用ロジックは [`ensure_scalar_index_snapshot`] に一本化している
    // （`sql::group_by` の候補走査形と同じヘルパを共有する）。
    let (snapshot, index) = match ensure_scalar_index_snapshot(
        read_txn,
        ctx,
        schema,
        &bound.table,
        expected_dim,
        arena_access,
        scalar_access,
    ) {
        Some(pair) => pair,
        None => {
            scalar_access.cache.record_aggregate_plain_scan_fallback();
            return Ok(None);
        }
    };

    // 数値・日時・`NUMERIC`・`UUID` 列の範囲述語（`FilterOp::TypedCompare`。
    // Issue #891・TASK-199 で production 結線済み）は `bound.metadata_filters`
    // に混在したまま渡り、`ScalarIndex::candidates_for` が内部で振り分ける
    // （Issue #893 production 接続）。
    let slots = match match crate::sql::scalar_plan::collect_expr_index_predicates_with(
        &bound.expr_filters,
        expr_finder,
    ) {
        Some(expr_preds) => index.resolve_candidates(&bound.metadata_filters, &expr_preds),
        // 分類が `PlainScan` 以外なら到達しないが、式述語を 1 件でも落とすと
        // 候補が上位集合になり fail-open になるため、非対応は全走査へ倒す。
        None => crate::sql::scalar_index::CandidateResolution::FallbackNoIndex,
    } {
        crate::sql::scalar_index::CandidateResolution::Use(slots) => slots,
        crate::sql::scalar_index::CandidateResolution::FallbackNoIndex
        | crate::sql::scalar_index::CandidateResolution::FallbackSelectivity => {
            scalar_access.cache.record_aggregate_plain_scan_fallback();
            return Ok(None);
        }
    };

    let mut accumulators = Vec::with_capacity(bound.items.len());
    for item in &bound.items {
        accumulators.push(Accumulator::for_item(item)?);
    }
    let mut text_state_bytes: usize = 0;
    if count_star_only(&bound.items) {
        // 索引で完全被覆された述語のみ（`classify_scalar_plan` が `PlainScan`
        // 以外・`resolve_candidates` が `Use`）かつ `COUNT(*)` だけの集計は、
        // 候補スロット列がそのまま対象行の正確な集合になる（[`count_star_only`]
        // の不変条件 1〜3 参照。同一性ガードは `ensure_scalar_index_snapshot`
        // が通過済み）。行ごとの `scan_scalar_columns_masked`＋`matches_all`＋
        // 式述語の再適用を省き件数のみを加算する。
        let hits = u64::try_from(slots.len())
            .map_err(|_| accumulator_bug("candidate slot count does not fit in u64"))?;
        for acc in &mut accumulators {
            acc.observe_present_n(hits)?;
        }
    } else {
        match observe_candidate_slots(
            &snapshot,
            &slots,
            schema,
            bound,
            referenced,
            &mut accumulators,
            max_result_bytes,
        ) {
            Ok(bytes) => text_state_bytes = bytes,
            // 候補順に依存しうる一時的な
            // `TEXT` 予算超過は、索引経路の途中結果（`accumulators`）を破棄して
            // 全走査へ退避する（[`is_aggregate_text_budget_error`] 参照）。全走査
            // でも超過するなら、そこで同じ `54000` が返る。
            Err(err) if is_aggregate_text_budget_error(&err) => {
                scalar_access.cache.record_aggregate_plain_scan_fallback();
                return Ok(None);
            }
            Err(err) => return Err(err),
        }
    }
    scalar_access.cache.record_aggregate_index_scan();
    Ok(Some(finish_aggregate_result(
        accumulators,
        bound,
        schema,
        text_state_bytes,
        max_result_bytes,
    )?))
}

/// `WHERE` なし・索引対応述語のみの `WHERE` を持つ `GROUP BY` の
/// 候補走査形が使う、`ScalarIndex` 由来のスナップショット・索引を用意する
/// （キャッシュヒットならそのまま、ミスなら [`capture_scalar_index_snapshot`]
/// で構築して両キャッシュへ登録する）。`aggregate.rs`（`GROUP BY` なし。
/// [`try_scalar_index_aggregate`] から）と `sql::group_by`（`GROUP BY` あり）が
/// 共有する（crate 内公開）。
///
/// `SqlArenaCache` がヒットし `ScalarIndexCache` がミス（または索引↔スナップショット
/// 同一性ガード不一致）の場合は、`user_rows` を再走査せず、ヒット済みスナップショットから
/// [`crate::sql::scalar_index::ScalarIndex::build`] のみを実行する（`sql::exec::
/// execute_statement_with_cache` の SELECT 経路と同じ方式。再走査の失敗が
/// `mark_capture_unbuildable` により同一世代の索引経路全体を封じるのを避ける）。
/// 両キャッシュがともにミスした場合のみ [`capture_scalar_index_snapshot`] による全行再走査
/// （`is_capture_known_unbuildable` ゲート・`mark_capture_unbuildable` 記録を含む）へ
/// フォールバックする。
///
/// 索引宣言（`resolve_scalar_index_target_in_txn`）の解決は `declared_index_targets_in_txn`
/// （宣言数に比例するカタログ全件デコードを伴う）を呼ぶため、キャッシュヒット確認
/// （同一性ガード込みの早期 return）を先に行い、実際に構築が必要になった場合にのみ
/// 宣言を解決する。
#[allow(clippy::too_many_arguments)]
pub(crate) fn ensure_scalar_index_snapshot(
    read_txn: &redb::ReadTransaction,
    ctx: &PolicyContext,
    schema: &TableSchema,
    table: &str,
    expected_dim: u32,
    arena_access: &crate::sql::arena_cache::ArenaCacheAccess<'_>,
    scalar_access: &crate::sql::scalar_index::ScalarCacheAccess<'_>,
) -> Option<(
    std::sync::Arc<crate::sql::arena_cache::SqlArenaSnapshot>,
    std::sync::Arc<crate::sql::scalar_index::ScalarIndex>,
)> {
    let arena_hit = arena_access
        .cache
        .lookup(arena_access.storage, read_txn, table, ctx);
    let scalar_hit = scalar_access
        .cache
        .lookup(scalar_access.storage, read_txn, table, ctx);

    if let (Some(snapshot), Some(index)) = (&arena_hit, &scalar_hit) {
        // 索引↔スナップショット同一性ガード（`sql::exec` の SELECT 経路と
        // 同じ検査。`ScalarIndexCache`／`SqlArenaCache` はそれぞれ独立に
        // `(table, ctx)` × 世代でキャッシュされるため、両者が同時に
        // ヒットしても由来スナップショットが一致する保証がない）。
        if index.row_count() == snapshot.arena().len()
            && index.built_table_generation() == snapshot.built_table_generation_for_index()
        {
            return Some((
                std::sync::Arc::clone(snapshot),
                std::sync::Arc::clone(index),
            ));
        }
    }

    // ここに到達するのは、これから構築（部分構築または全走査採取）が必要な
    // 場合のみ。索引宣言（Issue #1065）を、このクエリが使っているのと同一の
    // `read_txn` から解決する。カタログ読み取り失敗は「宣言なし→自動」へは
    // 倒さず即座に構築不能（plain scan フォールバック）とする
    // （`resolve_scalar_index_target_in_txn` ドキュメント参照）。
    let (resolved_target, expression_keys) =
        crate::sql::scalar_index::resolve_scalar_index_target_and_expression_keys_in_txn(
            read_txn,
            table,
            scalar_access.declarations_enabled,
        );
    let target = match resolved_target {
        Ok(t) => t,
        Err(()) => {
            scalar_access.cache.record_build_failure();
            return None;
        }
    };

    if let Some(snapshot) = arena_hit {
        // arena はヒット・スカラー索引はミス（または
        // 同一性ガード不一致）。`user_rows` を再走査せず、ヒット済み
        // スナップショットから索引だけを構築する。
        //
        // この構築が容量超過等で失敗した
        // 場合、[`crate::sql::scalar_index::ScalarIndexCache::mark_build_
        // unbuildable`] で記録しないと、`SqlArenaCache` がヒットし続ける限り
        // 同一世代の集計・`GROUP BY` クエリのたびにこの（確定的に失敗する）
        // 構築——スナップショット全体のデコード・文字列複製——を繰り返して
        // から全走査へ縮退してしまう。まず `is_capture_known_unbuildable`
        // （起点を問わず判定する。同メソッドのドキュメント参照）で既知の
        // 失敗を確認し、既知なら構築自体を試みない。
        if scalar_access
            .cache
            .is_capture_known_unbuildable(read_txn, table, ctx)
        {
            return None;
        }
        return match crate::sql::scalar_index::ScalarIndex::build_targeted_with_expressions(
            schema,
            &snapshot,
            target.as_target(),
            &expression_keys,
        ) {
            Ok(index) => scalar_access
                .cache
                .insert(scalar_access.storage, table, ctx, index)
                .map(|index| (snapshot, index)),
            Err(_) => {
                // このスナップショット（＝この世代）に対して確定的に構築
                // 不能。採取失敗（`capture_scalar_index_snapshot` が `None`
                // を返した場合）とは区別し、`mark_build_unbuildable` で
                // 記録する。
                scalar_access.cache.record_build_failure();
                scalar_access
                    .cache
                    .mark_build_unbuildable(read_txn, table, ctx);
                None
            }
        };
    }

    // 両キャッシュともミス: 従来どおり `capture_scalar_index_snapshot` に
    // よる全走査 piggyback 採取（`is_capture_known_unbuildable` ゲート・
    // `mark_capture_unbuildable` 記録を含む）へフォールバックする。
    if scalar_access
        .cache
        .is_capture_known_unbuildable(read_txn, table, ctx)
    {
        return None;
    }
    let (snapshot, index) = match capture_scalar_index_snapshot(
        read_txn,
        ctx,
        schema,
        table,
        expected_dim,
        target.as_target(),
        &expression_keys,
    ) {
        Some(pair) => pair,
        None => {
            scalar_access
                .cache
                .mark_capture_unbuildable(read_txn, table, ctx);
            return None;
        }
    };
    // `index` は挿入前の `snapshot` から構築済み（`try_scalar_index_aggregate`
    // と同じ理由で再構築不要。同関数のドキュメント参照）。
    let inserted_snapshot = arena_access
        .cache
        .insert(arena_access.storage, table, ctx, snapshot);
    let inserted_index = scalar_access
        .cache
        .insert(scalar_access.storage, table, ctx, index)?;
    Some((inserted_snapshot, inserted_index))
}

/// Issue #475: `ScalarIndex::resolve_candidates` が絞った候補スロット
/// （`snapshot` 上の添字）を走査し、可視行と同じ SCALAR 段・集計判定を適用する。
/// 索引は候補を「絞る」ことしかできないため、ここで `matches_all`・式述語
/// （残余は許されない——`classify_scalar_plan` の gate により `expr_filters` は
/// 常に `id` 単純比較のみ）を候補行にも再適用する（`sql::exec` の SELECT 経路と
/// 同じ多層防御。モジュールドキュメント「Issue #475」節）。
pub(crate) fn observe_candidate_slots(
    snapshot: &crate::sql::arena_cache::SqlArenaSnapshot,
    slots: &[u32],
    schema: &TableSchema,
    bound: &BoundAggregate,
    referenced: &ReferencedColumns,
    accumulators: &mut [Accumulator],
    // `MIN`/`MAX(<TEXT 列>)` の累計バイト数予算
    // （[`accumulate_text_budget`] ドキュメント参照）。索引経由の候補走査は
    // 通常の全走査ループ（本モジュール下部）と別の実行経路のため、同じ予算
    // 検査を独立して適用する。
    max_result_bytes: usize,
) -> Result<usize, SqlSurfaceError> {
    let max_result_bytes = statement_text_budget(accumulators, max_result_bytes);
    let budget_plan = ObserveBudgetPlan::new(&bound.items, accumulators);
    let arena = snapshot.arena();
    let mut expr_scratch: Vec<StackValue> = Vec::new();
    let mut total_text_accumulator_bytes: usize = 0;
    // SQL-25 (c)・TASK-209: `COUNT(DISTINCT)` の中間状態はクエリ全体
    // （`accumulators` の全項目の合計）で 1 つ。索引経路が超過した場合は
    // `is_aggregate_text_budget_error` に一致しない別文言のため呼び出し元
    // （`try_scalar_index_aggregate`）が全走査へフォールバックせず、そのまま
    // `54000` を返す（異なり値の集合は処理順序に依存しない単調増加のため、
    // 索引経路と全走査で成否が変わってはならない）。
    let mut distinct_budget = crate::sql::distinct::DistinctBudget::new();
    // Issue #3208: 確認は行ループ局所のカウンタで N 行ごと。
    let mut row_check = crate::interrupt::RowCheck::new();
    'candidates: for &slot in slots {
        // Issue #1952: 協調的中断の確認点（索引候補スロットごと。`with_visible_row` を通らない
        // 索引経路。中断は `54000` 以外のため呼び出し元で全走査へ退避せずそのまま伝播する）。
        row_check.tick()?;
        let slot_idx = usize::try_from(slot)
            .map_err(|_| accumulator_bug("candidate slot does not fit in usize"))?;
        // 集計 `id` 値は rowid → 応答境界（従来方式の表の `id` 列値）を明示的に通す
        // （Issue #2195・ADR D8）。
        let id = hit_id_for_response(
            arena
                .row_id(slot_idx)
                .ok_or_else(|| accumulator_bug("candidate slot out of bounds (ids)"))?,
        );
        let metadata = snapshot
            .metadata()
            .get(slot_idx)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let scanned = row_codec::scan_scalar_columns_masked(
            schema,
            metadata,
            Some(referenced.scalar_mask()),
        )?;

        if !declarative_filter::matches_all(&bound.metadata_filters, &scanned) {
            continue;
        }
        // Issue #919・SQL-26: `classify_scalar_plan` の gate により通常この経路の
        // `expr_filters` は `id` 単純比較のみだが、`referenced.scalar_mask()` は
        // 上位の `ReferencedColumns::derive` が `TEXT` 参照も反映済みのため、
        // `sql::scan`／本モジュール上部の走査ループと同じ変換で安全に対応できる。
        for (expr, program) in bound.expr_filters.iter().zip(&bound.expr_filter_programs) {
            let embedding: &[f32] = if udf_call::references_embedding(expr) {
                arena
                    .vector_or_null(slot_idx)
                    .ok_or_else(|| accumulator_bug("candidate slot out of bounds (vector)"))?
            } else {
                &[]
            };
            match program.eval(id, embedding, &scanned, &mut expr_scratch)? {
                ExprValue::Bool(true) => {}
                // NULL（UNKNOWN）は非該当として扱う（Issue #919・SQL-26（AC2）と
                // Issue #921・SQL-26 の共有契約）。
                ExprValue::Bool(false) | ExprValue::Null => continue 'candidates,
                _ => {
                    return Err(SqlSurfaceError::invalid_input(
                        "WHERE expression did not evaluate to a boolean",
                    ))
                }
            }
        }
        // TASK-208・Issue #912: `classify_scalar_plan` は（束縛時に `IN` へ畳めなかった）
        // OR 群を含む述語を常に `PlainScan` へ縮退させるため、この索引経由の候補走査へは
        // 通常到達しない（Issue #1305）
        // （`bound.or_filters` は空のはず）。多層防御として、万一到達しても
        // OR を黙って無視しない（fail-open 防止）。
        for group in &bound.or_filters {
            let group_embedding: &[f32] = if group.references_embedding() {
                arena
                    .vector_or_null(slot_idx)
                    .ok_or_else(|| accumulator_bug("candidate slot out of bounds (vector)"))?
            } else {
                &[]
            };
            if !group.matches(
                &scanned,
                id,
                group_embedding,
                arena.dim() as usize,
                &mut expr_scratch,
            )? {
                continue 'candidates;
            }
        }

        let vector = RowVector {
            dim: arena.dim(),
            values: if referenced.needs_embedding() {
                Some(
                    arena
                        .vector_or_null(slot_idx)
                        .ok_or_else(|| accumulator_bug("candidate slot out of bounds (vector)"))?,
                )
            } else {
                None
            },
        };
        if budget_plan.needs_distinct_budget {
            for (accumulator, item) in accumulators.iter_mut().zip(&bound.items) {
                observe_with_budgets(
                    accumulator,
                    item,
                    id,
                    &vector,
                    &scanned,
                    &mut expr_scratch,
                    &mut total_text_accumulator_bytes,
                    max_result_bytes,
                    &mut distinct_budget,
                )?;
            }
        } else {
            for (accumulator, item) in accumulators.iter_mut().zip(&bound.items) {
                observe_light(
                    accumulator,
                    item,
                    id,
                    &vector,
                    &scanned,
                    &mut expr_scratch,
                    &mut total_text_accumulator_bytes,
                    max_result_bytes,
                )?;
            }
        }
    }
    // 確定時点の TEXT 集計状態の累計バイト数。呼び出し元が式列の結果バイト予算と同じプールで
    // 判定できるよう返す（全走査と索引経路で成否を揃える）。
    Ok(total_text_accumulator_bytes)
}

/// Issue #475: `ScalarIndex` 経由の候補削減・`GROUP BY` キー列挙が使う
/// [`crate::sql::arena_cache::SqlArenaSnapshot`] を、この集計クエリ自身の走査
/// から piggyback で構築する（`sql::exec` の SELECT 経路が構築した
/// `SqlArenaCache` エントリに依存すると、集計クエリ単独では索引が永遠に
/// 構築されず候補削減が非 vacuous にならないため）。
///
/// [`crate::arena::SqlArenaCaptureBuilder::push`] は `embedding.len() ==
/// expected_dim` を検証しない（`GrowableArenaBuffers::push_row` が
/// `extend_from_slice` するだけ）ため、呼び出し元がここで dim を検証してから
/// 渡す必要がある。nullable `VECTOR` 列の `NULL` 行（`dim == 0`）を含む世代は
/// アリーナのレイアウト不変条件（`vectors.len() == ids.len() * dim`）を守れず
/// 索引を構築できないため、1 行でも次元不一致を検出した時点で採取全体を
/// 断念する（soft-fail。呼び出し元は `None` を受け取り、この集計クエリ自体は
/// 従来の全走査へフォールバックするだけで失敗しない）。
fn capture_scalar_index_snapshot(
    read_txn: &impl crate::storage::read_source::ReadSource,
    ctx: &PolicyContext,
    schema: &TableSchema,
    table: &str,
    expected_dim: u32,
    target: crate::sql::scalar_index::ScalarIndexTarget<'_>,
    expression_keys: &crate::sql::scalar_index::DerivedKeyDecls,
) -> Option<(
    crate::sql::arena_cache::SqlArenaSnapshot,
    crate::sql::scalar_index::ScalarIndex,
)> {
    let row_table_name = catalog::user_rows_table_name(table);
    let row_table = match read_txn.open_table(catalog::user_rows_table_def(&row_table_name)) {
        Ok(t) => t,
        // 行テーブル未作成（1 行も書き込まれていない）は空の索引を構築する
        // 意味がないため採取を断念する（呼び出し元は全走査へフォールバック。
        // 空テーブルは全走査も O(1) で軽量なため実害はない）。
        Err(_) => return None,
    };

    let mut capture = crate::arena::SqlArenaCaptureBuilder::new(
        expected_dim,
        crate::arena::MAX_ARENA_ROWS,
        crate::arena::MAX_ARENA_TOTAL_BYTES,
        crate::arena::MAX_ARENA_TOTAL_BYTES,
    );
    let mut embedding_scratch: Vec<f32> = Vec::new();
    let mut capture_ok = true;

    for entry in row_table.iter().ok()? {
        let (k, v) = entry.ok()?;
        let (key_tenant, id) = k.value();
        let buf = v.value();
        let (tenant_id, visibility, offset) = storage::decode_row_header(buf).ok()?;
        if !ctx.is_visible(tenant_id, visibility) {
            continue;
        }
        // TABLE-12: 物理キー側 `tenant_id` とヘッダ側 `tenant_id` の不一致は
        // このクエリ本体（呼び出し元の全走査）が独立に検出し `XX000` を返す
        // 契約のため、ここ（piggyback な派生キャッシュの採取）では採取だけを
        // 諦め、クエリ応答の成否には関与しない。
        if storage::verify_row_key_tenant(key_tenant, tenant_id).is_err() {
            capture_ok = false;
            continue;
        }
        if !capture_ok {
            continue;
        }
        let (dim, metadata) =
            match storage::decode_row_body_into(buf, offset, &mut embedding_scratch) {
                Ok(v) => v,
                Err(_) => {
                    capture_ok = false;
                    continue;
                }
            };
        if dim != expected_dim {
            // nullable VECTOR の NULL 行（dim 0）を含む世代はこの索引の対象外
            // （型ドキュメント参照）。
            capture_ok = false;
            continue;
        }
        capture.push(id, tenant_id, visibility, &embedding_scratch, metadata, 0);
        // `capture` が容量超過（`MAX_ARENA_
        // TOTAL_BYTES` 等）で `failed` へ遷移すると、以降の `push` は no-op に
        // 縮退し `finish` は確定で `None` を返す。それにもかかわらずこの
        // ループを最後まで回すと、残り行すべてについて意味のない
        // `decode_row_body_into`（embedding 全量デコード）を続けてしまう
        // （容量超過は行数・バイト量に比例するため、テーブル規模が大きいほど
        // 無駄なデコード・確保コストも比例して増える）。`finish` を待たず
        // ここで打ち切り、呼び出し元を全走査フォールバックへ即座に委ねる。
        if capture.failed() {
            capture_ok = false;
            break;
        }
    }

    if !capture_ok {
        return None;
    }
    let (arena, metadata) = capture.finish(table)?;
    let generation = crate::catalog::table_generation_in_txn(read_txn, table).ok()?;
    let snapshot =
        crate::sql::arena_cache::SqlArenaSnapshot::new(arena, metadata, ctx.clone(), generation);
    let index = crate::sql::scalar_index::ScalarIndex::build_targeted_with_expressions(
        schema,
        &snapshot,
        target,
        expression_keys,
    )
    .ok()?;
    Some((snapshot, index))
}

#[cfg(test)]
mod tests {
    // Issue #3214: 畳み込み＋反映が従来の逐次 observe と一致すること。
    fn fold_via_stats(ids: &[u64], func: AggregateFunc) -> Result<Cell, SqlSurfaceError> {
        let mut acc = Accumulator::new(func, &AggregateInput::IdU64)?;
        let needs = IdFoldNeeds::of(std::slice::from_ref(&acc));
        let stats = fold_visible_ids(ids, needs)?;
        acc.absorb_id_stats(&stats)?;
        acc.finish()
    }

    fn fold_via_rows(ids: &[u64], func: AggregateFunc) -> Result<Cell, SqlSurfaceError> {
        let mut acc = Accumulator::new(func, &AggregateInput::IdU64)?;
        for &id in ids {
            acc.observe_id(id)?;
        }
        acc.finish()
    }

    #[test]
    fn id_fold_matches_row_loop() {
        let n = crate::interrupt::ROW_CHECK_INTERVAL as u64;
        let long = |len: u64| (0..len).map(|i| i * 3 + 1).collect::<Vec<_>>();
        let cases: Vec<Vec<u64>> = vec![
            vec![],
            vec![0],
            vec![7],
            vec![u64::MAX],
            vec![u64::MAX, 0],
            vec![u64::MAX - 1, 1],
            vec![u64::MAX, 1],
            vec![u64::MAX, u64::MAX],
            long(n - 1),
            long(n),
            long(n + 1),
            long(n * 2 + 5),
        ];
        for ids in &cases {
            for func in [
                AggregateFunc::Sum,
                AggregateFunc::Avg,
                AggregateFunc::Min,
                AggregateFunc::Max,
                AggregateFunc::Count,
            ] {
                let a = fold_via_stats(ids, func);
                let b = fold_via_rows(ids, func);
                match (a, b) {
                    (Ok(x), Ok(y)) => assert_eq!(format!("{x:?}"), format!("{y:?}")),
                    (Err(x), Err(y)) => assert_eq!(x.to_string(), y.to_string()),
                    (x, y) => panic!("mismatch {func:?} len={}: {x:?} vs {y:?}", ids.len()),
                }
            }
        }
    }

    #[test]
    fn id_fold_sum_and_avg_error_order_follows_item_order() {
        let ids = [u64::MAX, 1];
        let stats = fold_visible_ids(
            &ids,
            IdFoldNeeds {
                sum: true,
                minmax: false,
            },
        )
        .unwrap();
        let mut accs = [
            Accumulator::new(AggregateFunc::Avg, &AggregateInput::IdU64).unwrap(),
            Accumulator::new(AggregateFunc::Sum, &AggregateInput::IdU64).unwrap(),
        ];
        let first = accs[0].absorb_id_stats(&stats).unwrap_err();
        assert_eq!(first.wire_code(), "22003");
        assert!(first.to_string().contains("AVG(id)"), "{first}");
    }

    use super::*;
    use crate::catalog::{ColumnDef, ColumnType, TableSchema};
    use crate::sql::allowlist::AggregateFunc;
    use crate::sql::parser::{BoundAggregate, BoundAggregateItem};
    use crate::storage::{RowInput, Storage, Visibility};
    use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

    /// nullable な `VECTOR` 列を宣言するテーブルへ、`storage::encode_row`
    /// （低レベル API）で直接行を書き込む。TABLE-5 が想定する「既存行が対象列を
    /// 未設定のまま持つ」状態（`row.embedding` が空）を、現行の公開 INSERT 経路
    /// （`tenant::insert_row` 系。`TableSchema::validate_embedding_dim` を介し常に
    /// 次元一致を要求する）を経由せず直接再現するための検証専用ヘルパ。
    fn write_row_direct(
        storage: &Storage,
        table_name: &str,
        tenant_id: &str,
        id: u64,
        embedding: &[f32],
    ) {
        let write_txn = storage.db().begin_write().expect("begin_write");
        {
            let mut table = write_txn
                .open_table(crate::catalog::user_rows_table_def(
                    &crate::catalog::user_rows_table_name(table_name),
                ))
                .expect("open row table");
            let buf = crate::storage::encode_row(&RowInput {
                tenant_id,
                visibility: Visibility::Public,
                embedding,
                metadata: &[],
            })
            .expect("encode row");
            table
                .insert((tenant_id, id), buf.as_slice())
                .expect("insert row");
        }
        crate::storage::bump_generation_and_commit(write_txn).expect("commit");
    }

    /// 物理キー側 `tenant_id`（`key_tenant`）とヘッダ側 `tenant_id`
    /// （`header_tenant`）を意図的にずらして raw redb 書き込みする（TABLE-12 の
    /// 整合検査を検証するための専用ヘルパ。Issue #349: 旧 `decode_row_for_key`
    /// 内部検査から `execute_aggregate`/`execute_grouped_aggregate` 側の明示比較へ
    /// 移設した後も、この不一致が fail-closed に拒否されることを固定する）。
    fn write_row_with_mismatched_key_tenant(
        storage: &Storage,
        table_name: &str,
        key_tenant: &str,
        header_tenant: &str,
        id: u64,
        embedding: &[f32],
    ) {
        let write_txn = storage.db().begin_write().expect("begin_write");
        {
            let mut table = write_txn
                .open_table(crate::catalog::user_rows_table_def(
                    &crate::catalog::user_rows_table_name(table_name),
                ))
                .expect("open row table");
            let buf = crate::storage::encode_row(&RowInput {
                tenant_id: header_tenant,
                visibility: Visibility::Public,
                embedding,
                metadata: &[],
            })
            .expect("encode row");
            table
                .insert((key_tenant, id), buf.as_slice())
                .expect("insert row");
        }
        crate::storage::bump_generation_and_commit(write_txn).expect("commit");
    }

    /// nullable な `VECTOR` 列（TABLE-5 想定）を単一列として持つテーブルの
    /// スキーマ・空 `BoundAggregate` を組み立てる共通部。
    fn nullable_vector_schema() -> TableSchema {
        TableSchema::new(
            "docs",
            vec![ColumnDef::new("embedding", ColumnType::Vector(3), true)],
        )
    }

    /// Issue #1592: 単一行集計の確定段（全走査・索引経路が共有する `finish_aggregate_result`）は、
    /// 呼び出し元が渡す TEXT 集計状態の累計を式列の CAST 結果と同じ結果バイト予算で判定する。
    /// 索引経路が `observe_candidate_slots` の返す累計を渡すことで、全走査と成否が揃う。
    #[test]
    fn finish_aggregate_result_counts_text_state_against_the_shared_pool() {
        use crate::sql::cast_value::{CastDst, CastFn, CastSrc};
        use crate::sql::udf_call::{BoundExpr, BuiltinFn};
        let expr = BoundExpr::Builtin {
            f: BuiltinFn::Cast(CastFn {
                from: CastSrc::Text,
                to: CastDst::Bytea,
            }),
            args: vec![BoundExpr::Text("abcdefgh".to_string())],
        };
        let mut bound = bound_single(AggregateFunc::Count, AggregateInput::AllVisible);
        bound.projection = vec![crate::sql::parser::ProjectionColumn::Expr {
            program: crate::sql::expr_program::ExprProgram::compile(&expr),
            name: "b".to_string(),
            result_ty: Some(ColumnType::Bytea),
            mask: Vec::new(),
        }];
        let schema = nullable_vector_schema();
        let accs = || vec![Accumulator::for_item(&bound.items[0]).expect("accumulator")];
        finish_aggregate_result(accs(), &bound, &schema, 0, MAX_AGGREGATE_RESULT_BYTES)
            .expect("no text state fits");
        // 既定の予算（`MAX_AGGREGATE_RESULT_BYTES`）ちょうどの TEXT 状態が既にあれば、
        // CAST 結果の分を足した合計が上限を超えて `54000` になる。
        let err = finish_aggregate_result(
            accs(),
            &bound,
            &schema,
            MAX_AGGREGATE_RESULT_BYTES,
            MAX_AGGREGATE_RESULT_BYTES,
        )
        .expect_err("text state plus cast result must exceed the pool");
        assert_eq!(err.wire_code(), "54000");
    }

    fn bound_single(func: AggregateFunc, input: AggregateInput) -> BoundAggregate {
        BoundAggregate {
            table: "docs".to_string(),
            items: vec![BoundAggregateItem {
                func,
                input,
                name: "result".to_string(),
                distinct: false,
                filter: None,
            }],
            metadata_filters: Vec::new(),
            expr_filters: Vec::new(),
            expr_filter_programs: Vec::new(),
            or_filters: Vec::new(),
            rls_predicate_present: false,
            projection: vec![crate::sql::parser::ProjectionColumn::Aggregate {
                item_index: 0,
                name: "result".to_string(),
            }],
            group_by: None,
            ungrouped_having: None,
        }
    }

    fn footprint_calls() -> u64 {
        DISTINCT_FOOTPRINT_CALLS.with(|c| c.get())
    }

    fn reset_footprint_calls() {
        DISTINCT_FOOTPRINT_CALLS.with(|c| c.set(0));
    }

    fn two_row_storage(name: &str) -> (Storage, CleanupGuard, TableSchema) {
        let path = unique_db_path(name);
        let guard = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        let schema = nullable_vector_schema();
        storage.create_table(&schema).expect("create table");
        write_row_direct(&storage, "docs", "tenant-a", 1, &[1.0, 2.0, 3.0]);
        write_row_direct(&storage, "docs", "tenant-a", 2, &[4.0, 5.0, 6.0]);
        (storage, guard, schema)
    }

    /// Issue #1488: DISTINCT を含まない集計は全走査で `distinct_footprint` を呼ばない。
    #[test]
    fn non_distinct_aggregate_does_not_call_distinct_footprint() {
        let (storage, _guard, schema) = two_row_storage("agg-1488-light");
        let ctx = PolicyContext::new("tenant-a").expect("valid tenant");
        use redb::ReadableDatabase;
        let read_txn = storage.db().begin_read().expect("begin_read");
        let mut bound = bound_multi(AggregateFunc::Count, AggregateInput::AllVisible, 1);
        for func in [
            AggregateFunc::Sum,
            AggregateFunc::Avg,
            AggregateFunc::Min,
            AggregateFunc::Max,
        ] {
            let mut item = bound.items[0].clone();
            item.func = func;
            item.input = AggregateInput::IdU64;
            bound.items.push(item);
        }
        bound.projection = (0..bound.items.len())
            .map(|i| crate::sql::parser::ProjectionColumn::Aggregate {
                item_index: i,
                name: format!("c{i}"),
            })
            .collect();
        reset_footprint_calls();
        let result = execute_aggregate_with_cache(
            &read_txn,
            &ctx,
            &schema,
            &bound,
            MAX_AGGREGATE_RESULT_BYTES,
            None,
            None,
            None,
        )
        .expect("aggregate");
        assert_eq!(result.rows[0].cells[0], Cell::Integer(2));
        assert_eq!(footprint_calls(), 0);
    }

    /// Issue #1488: 陽性対照。DISTINCT を含むクエリでは重い経路が残り、
    /// 非 DISTINCT 項目の footprint 取得が行われる（カウンタが空振りしないことの確認）。
    /// `COUNT(DISTINCT)` 自体は結果も正しい。
    #[test]
    fn distinct_query_keeps_heavy_path_and_counts_distinct() {
        let (storage, _guard, schema) = two_row_storage("agg-1488-heavy");
        let ctx = PolicyContext::new("tenant-a").expect("valid tenant");
        use redb::ReadableDatabase;
        let read_txn = storage.db().begin_read().expect("begin_read");
        let mut bound = bound_multi(AggregateFunc::Count, AggregateInput::AllVisible, 1);
        let mut item = bound.items[0].clone();
        item.input = AggregateInput::IdU64;
        item.distinct = true;
        bound.items.push(item);
        bound.projection = (0..2)
            .map(|i| crate::sql::parser::ProjectionColumn::Aggregate {
                item_index: i,
                name: format!("c{i}"),
            })
            .collect();
        reset_footprint_calls();
        let result = execute_aggregate_with_cache(
            &read_txn,
            &ctx,
            &schema,
            &bound,
            MAX_AGGREGATE_RESULT_BYTES,
            None,
            None,
            None,
        )
        .expect("aggregate");
        assert_eq!(result.rows[0].cells[1], Cell::Integer(2));
        assert!(footprint_calls() > 0);
    }

    /// Issue #1488: `observe` に `CountDistinct` が来たら値の有無に関わらず fail-closed。
    #[test]
    fn observe_rejects_count_distinct_accumulator() {
        let mut acc = Accumulator::CountDistinct(Box::default());
        let vector = RowVector {
            dim: 0,
            values: None,
        };
        let mut scratch = Vec::new();
        let err = acc
            .observe(&AggregateInput::IdU64, 1, &vector, &[], &mut scratch)
            .expect_err("must be rejected");
        assert!(format!("{err:?}").contains("distinct path"), "{err:?}");
    }

    fn distinct_fold(func: AggregateFunc) -> Accumulator {
        Accumulator::DistinctFold(Box::new(DistinctFoldState {
            seen: std::collections::HashSet::new(),
            bytes: 0,
            inner: Accumulator::new(func, &AggregateInput::IdU64).unwrap(),
        }))
    }

    fn fold_ids(
        acc: &mut Accumulator,
        ids: &[u64],
        budget: &mut crate::sql::distinct::DistinctBudget,
    ) {
        let vector = RowVector {
            dim: 0,
            values: None,
        };
        let mut scratch = Vec::new();
        for id in ids {
            acc.observe_distinct(
                &AggregateInput::IdU64,
                *id,
                &vector,
                &[],
                &mut scratch,
                budget,
            )
            .expect("observe_distinct");
        }
    }

    /// Issue #3263: `DistinctFold` は `observe` 直呼びを fail-closed で拒否する。
    #[test]
    fn observe_rejects_distinct_fold_accumulator() {
        let mut acc = distinct_fold(AggregateFunc::Sum);
        let vector = RowVector {
            dim: 0,
            values: None,
        };
        let mut scratch = Vec::new();
        let err = acc
            .observe(&AggregateInput::IdU64, 1, &vector, &[], &mut scratch)
            .expect_err("must be rejected");
        assert!(format!("{err:?}").contains("distinct path"), "{err:?}");
    }

    /// Issue #3263: 重複値は inner へ渡さず、新規キーだけを計上する（`[1,1,2]` → SUM 3）。
    #[test]
    fn distinct_fold_feeds_only_first_occurrences() {
        let mut budget = crate::sql::distinct::DistinctBudget::new();
        let mut sum = distinct_fold(AggregateFunc::Sum);
        fold_ids(&mut sum, &[1, 1, 2], &mut budget);
        assert_eq!(sum.distinct_footprint().0, 2);
        assert_eq!(sum.finish().unwrap(), Cell::Integer(3));
        let mut avg = distinct_fold(AggregateFunc::Avg);
        fold_ids(
            &mut avg,
            &[1, 1, 2],
            &mut crate::sql::distinct::DistinctBudget::new(),
        );
        assert_eq!(
            format!("{:?}", avg.finish().unwrap()),
            format!("{:?}", {
                let mut plain =
                    Accumulator::new(AggregateFunc::Avg, &AggregateInput::IdU64).unwrap();
                plain.observe_id(1).unwrap();
                plain.observe_id(2).unwrap();
                plain.finish().unwrap()
            })
        );
        // 空集合は NULL。
        assert_eq!(
            distinct_fold(AggregateFunc::Sum).finish().unwrap(),
            Cell::Null
        );
    }

    /// Issue #3263: 件数上限（100,000）超過は `54000`。`CountDistinct` と同じ予算を共有する。
    #[test]
    fn distinct_fold_shares_the_distinct_budget() {
        let mut budget = crate::sql::distinct::DistinctBudget::new();
        let mut acc = distinct_fold(AggregateFunc::Sum);
        let vector = RowVector {
            dim: 0,
            values: None,
        };
        let mut scratch = Vec::new();
        let mut last = Ok(());
        for id in 0..=(crate::sql::distinct::MAX_DISTINCT_VALUES as u64) {
            last = acc.observe_distinct(
                &AggregateInput::IdU64,
                id,
                &vector,
                &[],
                &mut scratch,
                &mut budget,
            );
            if last.is_err() {
                break;
            }
        }
        assert_eq!(last.expect_err("budget exceeded").wire_code(), "54000");

        // 合算で超過する: COUNT(DISTINCT) が半分、DistinctFold が残りと 1 件。
        let mut budget = crate::sql::distinct::DistinctBudget::new();
        let mut count = Accumulator::CountDistinct(Box::default());
        let half = (crate::sql::distinct::MAX_DISTINCT_VALUES / 2) as u64;
        for id in 0..half {
            count
                .observe_distinct(
                    &AggregateInput::IdU64,
                    id,
                    &vector,
                    &[],
                    &mut scratch,
                    &mut budget,
                )
                .expect("within budget");
        }
        let mut fold = distinct_fold(AggregateFunc::Sum);
        let mut result = Ok(());
        for id in 0..=half {
            result = fold.observe_distinct(
                &AggregateInput::IdU64,
                id,
                &vector,
                &[],
                &mut scratch,
                &mut budget,
            );
            if result.is_err() {
                break;
            }
        }
        assert_eq!(
            result.expect_err("shared budget exceeded").wire_code(),
            "54000"
        );
    }

    #[test]
    fn boxed_states_fit_the_group_fixed_estimate() {
        for size in [
            std::mem::size_of::<CountDistinctState>(),
            std::mem::size_of::<DistinctFoldState>(),
            std::mem::size_of::<crate::sql::array_agg::ArrayAggState>(),
            std::mem::size_of::<crate::sql::string_agg::StringAggState>(),
        ] {
            assert!(
                size <= crate::sql::group_by::GROUP_STATE_BOX_BYTES,
                "{size}"
            );
        }
    }

    /// Issue #1488: `observe_distinct` は新規キーのときだけ予算へ計上する。
    #[test]
    fn observe_distinct_charges_only_new_keys() {
        let mut acc = Accumulator::CountDistinct(Box::default());
        let vector = RowVector {
            dim: 0,
            values: None,
        };
        let mut scratch = Vec::new();
        let mut budget = crate::sql::distinct::DistinctBudget::new();
        for id in [1u64, 1, 2] {
            acc.observe_distinct(
                &AggregateInput::IdU64,
                id,
                &vector,
                &[],
                &mut scratch,
                &mut budget,
            )
            .expect("observe_distinct");
        }
        assert_eq!(acc.distinct_footprint().0, 2);
        // 同じ予算へ追加で計上した 2 件目のバイト数と一致する（再ヒットは未計上）。
        let mut expected = crate::sql::distinct::DistinctBudget::new();
        let bytes = acc.distinct_footprint().1;
        expected.charge(bytes / 2).expect("charge");
        expected.charge(bytes / 2).expect("charge");
        assert_eq!(format!("{budget:?}"), format!("{expected:?}"));
    }

    /// 回帰テスト用: 同一 `(func, input)` の組を
    /// `count` 個並べた `BoundAggregate`（`GROUP BY` なし）を組み立てる。
    /// `MIN`/`MAX(<TEXT 列>)` を複数項目束ねることで、単一行集計が
    /// [`Accumulator::text_len`] の累計をどれだけ保持しうるかを検証する。
    fn bound_multi(func: AggregateFunc, input: AggregateInput, count: usize) -> BoundAggregate {
        let items: Vec<BoundAggregateItem> = (0..count)
            .map(|i| BoundAggregateItem {
                func,
                input: input.clone(),
                name: format!("result_{i}"),
                distinct: false,
                filter: None,
            })
            .collect();
        let projection = (0..count)
            .map(|i| crate::sql::parser::ProjectionColumn::Aggregate {
                item_index: i,
                name: format!("result_{i}"),
            })
            .collect();
        BoundAggregate {
            table: "docs".to_string(),
            items,
            metadata_filters: Vec::new(),
            expr_filters: Vec::new(),
            expr_filter_programs: Vec::new(),
            or_filters: Vec::new(),
            rls_predicate_present: false,
            projection,
            group_by: None,
            ungrouped_having: None,
        }
    }

    /// 検証専用: `encode_row` で組み立てた妥当な行バイト列を、そのまま行テーブルへ
    /// 直接書き込む（`storage::encode_row` の検証をバイパスして任意バイト列を
    /// 挿入する `write_row_direct` とは異なり、ここでは呼び出し元が事前に破損させた
    /// `buf` をそのまま書き込む）。
    fn write_row_raw(storage: &Storage, table_name: &str, tenant_id: &str, id: u64, buf: &[u8]) {
        let write_txn = storage.db().begin_write().expect("begin_write");
        {
            let mut table = write_txn
                .open_table(crate::catalog::user_rows_table_def(
                    &crate::catalog::user_rows_table_name(table_name),
                ))
                .expect("open row table");
            table.insert((tenant_id, id), buf).expect("insert row");
        }
        crate::storage::bump_generation_and_commit(write_txn).expect("commit");
    }

    /// `encode_row` が組み立てた行バイト列の `dim` フィールドを
    /// `MAX_EMBEDDING_DIM` 超過の値へ書き換える（embedding/metadata セクション
    /// 全体の以降のデコードを構造的に破綻させる検証専用ヘルパ）。オフセット計算は
    /// `storage.rs` の行フォーマット（version 1B + tenant_len 2B + tenant_id +
    /// visibility 1B + dim 4B ...）に対応する（`storage.rs` 側の同種テスト
    /// `decode_row_dim_and_metadata_borrowed_rejects_same_corruptions_as_decode_row`
    /// 等と同じオフセット計算）。
    fn corrupt_dim_field(mut buf: Vec<u8>, tenant_id: &str) -> Vec<u8> {
        let dim_offset = 1 + 2 + tenant_id.len() + 1;
        buf[dim_offset..dim_offset + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        buf
    }

    #[test]
    fn count_vector_column_skips_null_rows_but_count_star_does_not() {
        let path = unique_db_path("agg-nullable-vector");
        let _guard = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        let schema = nullable_vector_schema();
        storage.create_table(&schema).expect("create table");

        // id=1: VECTOR 値あり、id=2: nullable 列が未設定（embedding 空 = NULL）。
        write_row_direct(&storage, "docs", "tenant-a", 1, &[1.0, 2.0, 3.0]);
        write_row_direct(&storage, "docs", "tenant-a", 2, &[]);

        let ctx = PolicyContext::new("tenant-a").expect("valid tenant");
        use redb::ReadableDatabase;
        let read_txn = storage.db().begin_read().expect("begin_read");

        // COUNT(embedding) は NULL 行（id=2）を数えない。
        let bound_vec = bound_single(AggregateFunc::Count, AggregateInput::VectorColumnPresence);
        let result = execute_aggregate_with_cache(
            &read_txn,
            &ctx,
            &schema,
            &bound_vec,
            MAX_AGGREGATE_RESULT_BYTES,
            None,
            None,
            None,
        )
        .expect("COUNT(embedding) should succeed even with a NULL row present");
        assert_eq!(result.rows[0].cells[0], Cell::Integer(1));

        // COUNT(*) は VECTOR 値を参照しないため、nullable 列の NULL 行があっても
        // 次元不一致（旧 XX000）を返さず両方の可視行を数える（本 PR の中心的指摘）。
        let bound_star = bound_single(AggregateFunc::Count, AggregateInput::AllVisible);
        let result = execute_aggregate_with_cache(
            &read_txn,
            &ctx,
            &schema,
            &bound_star,
            MAX_AGGREGATE_RESULT_BYTES,
            None,
            None,
            None,
        )
        .expect("COUNT(*) must not fail on a nullable VECTOR column's NULL row");
        assert_eq!(result.rows[0].cells[0], Cell::Integer(2));
    }

    // Issue #349: TABLE-12 の整合検査（物理キー側 `tenant_id` とヘッダ側
    // `tenant_id` の不一致）が、`decode_row_for_key` 呼び出しをやめた後の
    // 明示比較でも従来どおり fail-closed（`XX000`・`SqlSurfaceError::Internal`）に
    // 拒否されることを固定する（旧 `decode_row_for_key` 内部検査への暗黙依存を
    // 解消するための回帰）。
    #[test]
    fn key_tenant_header_tenant_mismatch_is_rejected_fail_closed() {
        let path = unique_db_path("agg-table12-mismatch");
        let _guard = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        let schema = nullable_vector_schema();
        storage.create_table(&schema).expect("create table");

        // key 側は tenant-a、ヘッダ側は tenant-b（tenant-a から見て可視な
        // Public 行だが、key/ヘッダ不一致という異常な行）。
        write_row_with_mismatched_key_tenant(
            &storage,
            "docs",
            "tenant-a",
            "tenant-b",
            1,
            &[1.0, 2.0, 3.0],
        );

        let ctx = PolicyContext::new("tenant-b").expect("valid tenant");
        use redb::ReadableDatabase;
        let read_txn = storage.db().begin_read().expect("begin_read");

        let bound_star = bound_single(AggregateFunc::Count, AggregateInput::AllVisible);
        let err = execute_aggregate_with_cache(
            &read_txn,
            &ctx,
            &schema,
            &bound_star,
            MAX_AGGREGATE_RESULT_BYTES,
            None,
            None,
            None,
        )
        .expect_err("key/header tenant mismatch must be rejected fail-closed");
        assert_eq!(err.wire_code(), "XX000");
    }

    // --- DecodeTier::Fast の破損検知（Issue #350） ---

    #[test]
    fn count_star_fastpath_still_fails_closed_on_corrupted_embedding_section() {
        // `COUNT(*)`（`WHERE` なし・`VECTOR`/スカラー列参照なし）は
        // `DecodeTier::Fast` に到達するが、`decode_row_dim_and_metadata_borrowed`
        // による構造検証（ヒープ確保は伴わない）を `DecodeTier::DimAndScalar` と
        // 共有するため、embedding セクションの `dim` フィールドを構造的に
        // 破綻させた行は fail-closed（`XX000`）で拒否される
        // （破損可視行を集計結果へ黙って含めない）。
        let path = unique_db_path("agg-fastpath-corrupt");
        let _guard = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        let schema = nullable_vector_schema();
        storage.create_table(&schema).expect("create table");

        let good = crate::storage::encode_row(&RowInput {
            tenant_id: "tenant-a",
            visibility: Visibility::Public,
            embedding: &[1.0, 2.0, 3.0],
            metadata: &[],
        })
        .expect("encode row");
        let corrupted = corrupt_dim_field(good, "tenant-a");
        write_row_raw(&storage, "docs", "tenant-a", 1, &corrupted);

        let ctx = PolicyContext::new("tenant-a").expect("valid tenant");
        use redb::ReadableDatabase;
        let read_txn = storage.db().begin_read().expect("begin_read");

        let bound_star = bound_single(AggregateFunc::Count, AggregateInput::AllVisible);
        let err = execute_aggregate_with_cache(
            &read_txn,
            &ctx,
            &schema,
            &bound_star,
            MAX_AGGREGATE_RESULT_BYTES,
            None,
            None,
            None,
        )
        .expect_err("COUNT(*) fast path must fail closed on a corrupted embedding section");
        assert_eq!(err.wire_code(), "XX000");
    }

    #[test]
    fn count_vector_column_on_same_corrupted_row_still_fails_closed() {
        // 同じ破損行に対し、`VECTOR` 列を参照する `COUNT(embedding)`
        // （`DecodeTier::DimAndScalar`）も同じく dim フィールドを実際に読むため、
        // 破損を検出して `Err`（`XX000`）になる——`Fast`/`DimAndScalar` 間で
        // 検証水準に差が無いことの対照テスト。
        let path = unique_db_path("agg-dimscalar-corrupt");
        let _guard = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        let schema = nullable_vector_schema();
        storage.create_table(&schema).expect("create table");

        let good = crate::storage::encode_row(&RowInput {
            tenant_id: "tenant-a",
            visibility: Visibility::Public,
            embedding: &[1.0, 2.0, 3.0],
            metadata: &[],
        })
        .expect("encode row");
        let corrupted = corrupt_dim_field(good, "tenant-a");
        write_row_raw(&storage, "docs", "tenant-a", 1, &corrupted);

        let ctx = PolicyContext::new("tenant-a").expect("valid tenant");
        use redb::ReadableDatabase;
        let read_txn = storage.db().begin_read().expect("begin_read");

        let bound_vec = bound_single(AggregateFunc::Count, AggregateInput::VectorColumnPresence);
        let err = execute_aggregate_with_cache(
            &read_txn,
            &ctx,
            &schema,
            &bound_vec,
            MAX_AGGREGATE_RESULT_BYTES,
            None,
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "XX000");
    }

    #[test]
    fn count_star_still_fails_closed_on_corrupted_metadata_with_no_scalar_reference() {
        // `COUNT(*)`（`VECTOR`/スカラー列いずれも非参照）で `referenced.scalar_mask()`
        // が全 `false` になっても、`scan_scalar_columns_masked` の呼び出し自体は
        // 省略しない（省略すると metadata の presence・列長・UTF-8・余剰バイトの
        // 構造検証が行われず、破損した可視行（不正 UTF-8 を含む `Text` 列）が集計結果へ
        // 黙って含まれる fail-open になるための回帰テスト）。
        let path = unique_db_path("agg-metadata-corrupt-no-scalar-ref");
        let _guard = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        let schema = TableSchema::new(
            "docs",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(3), true),
                ColumnDef::new("body", ColumnType::Text, false),
            ],
        );
        storage.create_table(&schema).expect("create table");

        let mut metadata = row_codec::encode_scalar_columns(
            &schema,
            &[
                row_codec::Value::Null,
                row_codec::Value::Text("hello".to_string()),
            ],
        )
        .expect("encode scalar columns");
        // 妥当な `Text` 値のバイト列を、presence タグ・長さフィールドはそのまま
        // 不正 UTF-8（単独継続バイト）へ書き換える。
        let corrupt_offset = metadata.len() - 1;
        metadata[corrupt_offset] = 0x80;

        let buf = crate::storage::encode_row(&RowInput {
            tenant_id: "tenant-a",
            visibility: Visibility::Public,
            embedding: &[1.0, 2.0, 3.0],
            metadata: &metadata,
        })
        .expect("encode row");
        write_row_raw(&storage, "docs", "tenant-a", 1, &buf);

        let ctx = PolicyContext::new("tenant-a").expect("valid tenant");
        use redb::ReadableDatabase;
        let read_txn = storage.db().begin_read().expect("begin_read");

        let bound_star = bound_single(AggregateFunc::Count, AggregateInput::AllVisible);
        let err = execute_aggregate_with_cache(
            &read_txn,
            &ctx,
            &schema,
            &bound_star,
            MAX_AGGREGATE_RESULT_BYTES,
            None,
            None,
            None,
        )
        .expect_err(
            "COUNT(*) must fail closed on corrupted metadata even with no scalar column referenced",
        );
        assert_eq!(err.wire_code(), "XX000");
    }

    fn count_acc() -> Accumulator {
        Accumulator::new(AggregateFunc::Count, &AggregateInput::AllVisible).unwrap()
    }

    #[test]
    fn count_empty_set_is_zero() {
        let acc = count_acc();
        assert_eq!(acc.finish().unwrap(), Cell::Integer(0));
    }

    #[test]
    fn sum_id_empty_set_is_null() {
        let acc = Accumulator::new(AggregateFunc::Sum, &AggregateInput::IdU64).unwrap();
        assert_eq!(acc.finish().unwrap(), Cell::Null);
    }

    #[test]
    fn sum_id_overflow_is_rejected_as_numeric_out_of_range() {
        let mut acc = Accumulator::new(AggregateFunc::Sum, &AggregateInput::IdU64).unwrap();
        acc.observe_id(u64::MAX).unwrap();
        let err = acc.observe_id(1).unwrap_err();
        assert_eq!(err.wire_code(), "22003");
    }

    #[test]
    fn avg_id_divides_sum_by_count() {
        let mut acc = Accumulator::new(AggregateFunc::Avg, &AggregateInput::IdU64).unwrap();
        acc.observe_id(2).unwrap();
        acc.observe_id(4).unwrap();
        // Issue #2270: 整数・`id` の AVG は numeric（PG の結果 scale 規則で 16 桁）。
        assert_eq!(
            acc.finish().unwrap(),
            Cell::Numeric(crate::numeric::Decimal::from_parts(30_000_000_000_000_000, 16).unwrap())
        );
    }

    #[test]
    fn int_avg_finish_uses_per_value_scale_and_numeric_type() {
        let mut acc =
            Accumulator::new(AggregateFunc::Avg, &AggregateInput::BigIntColumn(0)).unwrap();
        acc.observe_int(Some(1)).unwrap();
        acc.observe_int(Some(1)).unwrap();
        // 2 / 2 = 1（PG は 20 桁: select_div_scale の先頭桁規則）。
        let Cell::Numeric(d) = acc.finish().unwrap() else {
            panic!("AVG(bigint) must be numeric");
        };
        assert_eq!(d.to_string(), "1.00000000000000000000");
        assert!(matches!(
            aggregate_result_type(AggregateFunc::Avg, &AggregateInput::IntegerColumn(0)),
            Some(crate::catalog::ColumnType::Numeric { .. })
        ));
        let empty =
            Accumulator::new(AggregateFunc::Avg, &AggregateInput::SmallIntColumn(0)).unwrap();
        assert_eq!(empty.finish().unwrap(), Cell::Null);
    }

    #[test]
    fn float_sum_overflow_is_rejected_as_numeric_out_of_range() {
        let mut acc = Accumulator::FloatSum(None);
        acc.observe_float(f64::MAX).unwrap();
        let err = acc.observe_float(f64::MAX).unwrap_err();
        assert_eq!(err.wire_code(), "22003");
    }

    #[test]
    fn real_sum_rounds_to_f32_and_rejects_real_overflow() {
        // 0.1f32 + 0.2f32 を f64 で累積し、確定時に f32 へ丸める（PostgreSQL の
        // `sum(real)` は real）。
        let mut acc = Accumulator::RealSum(None);
        acc.observe_float(f64::from(0.1f32)).unwrap();
        acc.observe_float(f64::from(0.2f32)).unwrap();
        let expected = (f64::from(0.1f32) + f64::from(0.2f32)) as f32;
        assert_eq!(acc.finish().unwrap(), Cell::Float(f64::from(expected)));

        // f32 範囲外（f64 では有限）の和は 22003。
        let mut acc = Accumulator::RealSum(None);
        acc.observe_float(f64::from(f32::MAX)).unwrap();
        acc.observe_float(f64::from(f32::MAX)).unwrap();
        assert_eq!(acc.finish().unwrap_err().wire_code(), "22003");

        assert_eq!(Accumulator::RealSum(None).finish().unwrap(), Cell::Null);
    }

    /// Issue #2038・SQL-72 (3): `sum(<VECTOR>)` は要素ごとに `f64` で累積し、確定時に `f32` へ丸める。
    /// `f32` 累積なら `16777216 + 1 + 1` は `16777216` に潰れるが、`f64` 累積では `16777218`。
    #[test]
    fn vector_sum_accumulates_in_f64_and_rounds_at_finish() {
        let mut acc = Accumulator::VectorSum(None);
        for v in [[16_777_216.0f32, 0.5], [1.0, 0.5], [1.0, 0.5]] {
            acc.observe_vector(&v).unwrap();
        }
        assert_eq!(acc.text_len(), 2 * std::mem::size_of::<f64>());
        // `clone().finish()` は元の状態を壊さない（ウィンドウのスナップショット用途と同じ契約）。
        assert_eq!(
            acc.clone().finish().unwrap(),
            Cell::Vector(vec![16_777_218.0, 1.5])
        );
        acc.observe_vector(&[2.0, 1.0]).unwrap();
        assert_eq!(acc.finish().unwrap(), Cell::Vector(vec![16_777_220.0, 2.5]));
    }

    #[test]
    fn vector_sum_empty_is_null_and_text_len_is_zero() {
        let acc = Accumulator::VectorSum(None);
        assert_eq!(acc.text_len(), 0);
        assert_eq!(acc.finish().unwrap(), Cell::Null);
    }

    /// 次元の異なる行が混ざると `22000`（SQL からは作れないため単体で固定する）。
    #[test]
    fn vector_sum_dimension_mismatch_is_22000() {
        let mut acc = Accumulator::VectorSum(None);
        acc.observe_vector(&[1.0, 2.0]).unwrap();
        let err = acc.observe_vector(&[1.0, 2.0, 3.0]).unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    /// 丸めた要素が `f32` 範囲を超えれば `22003`（f64 では有限のため `finish` で検出する）。
    #[test]
    fn vector_sum_overflow_is_22003() {
        let mut acc = Accumulator::VectorSum(None);
        acc.observe_vector(&[3.0e38, 0.0]).unwrap();
        acc.observe_vector(&[3.0e38, 0.0]).unwrap();
        assert_eq!(acc.finish().unwrap_err().wire_code(), "22003");
    }

    /// Issue #2039・SQL-72 (3): `avg(<VECTOR>)` は f64 累積し確定時に割って `f32` へ丸める。
    /// `f32` 累積なら `16777216 + 1 + 1` が潰れて平均が `16777216/3` になる組。
    #[test]
    fn vector_avg_accumulates_in_f64_and_divides_at_finish() {
        let mut acc = Accumulator::VectorAvg {
            sum: None,
            count: 0,
        };
        for v in [[16_777_216.0f32, 0.5], [1.0, 0.5], [1.0, 0.5]] {
            acc.observe_vector(&v).unwrap();
        }
        assert_eq!(acc.text_len(), 2 * std::mem::size_of::<f64>());
        assert_eq!(
            acc.clone().finish().unwrap(),
            Cell::Vector(vec![5_592_406.0, 0.5])
        );
        acc.observe_vector(&[2.0, 1.0]).unwrap();
        assert_eq!(
            acc.finish().unwrap(),
            Cell::Vector(vec![4_194_305.0, 0.625])
        );
    }

    #[test]
    fn vector_avg_empty_is_null_and_text_len_is_zero() {
        let acc = Accumulator::VectorAvg {
            sum: None,
            count: 0,
        };
        assert_eq!(acc.text_len(), 0);
        assert_eq!(acc.finish().unwrap(), Cell::Null);
    }

    #[test]
    fn vector_avg_dimension_mismatch_is_22000() {
        let mut acc = Accumulator::VectorAvg {
            sum: None,
            count: 0,
        };
        acc.observe_vector(&[1.0, 2.0]).unwrap();
        let err = acc.observe_vector(&[1.0, 2.0, 3.0]).unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    /// 和が f32 範囲を超える組でも f64 累積なら平均は有限（`SUM` なら `22003` になる組）。
    #[test]
    fn vector_avg_of_values_whose_sum_exceeds_f32_is_finite() {
        let mut acc = Accumulator::VectorAvg {
            sum: None,
            count: 0,
        };
        acc.observe_vector(&[3.0e38, 0.0]).unwrap();
        acc.observe_vector(&[3.0e38, 0.0]).unwrap();
        assert_eq!(acc.finish().unwrap(), Cell::Vector(vec![3.0e38, 0.0]));
    }

    /// `VectorSum`／`VectorAvg` 以外へのベクトル観測は束縛層のバグとして fail-closed（`XX000`）。
    #[test]
    fn observe_vector_on_other_accumulators_is_an_internal_error() {
        let mut acc = Accumulator::Count(0);
        assert_eq!(acc.observe_vector(&[1.0]).unwrap_err().wire_code(), "XX000");
    }

    /// Issue #1489: `CountDistinct` の集合を Box 化して、`Accumulator` を `CountDistinct` 追加前の
    /// 48 バイト（`NumericAvg` 系 payload: `Option<i128>`＋u64＋u8×2、align 16）に保つ。GROUP BY の
    /// グループごと・集計項目ごとに持つため、`join::aggregate` の予算計算の前提でもある。
    #[cfg(target_pointer_width = "64")]
    #[test]
    fn accumulator_size_matches_pre_count_distinct_layout() {
        assert_eq!(std::mem::size_of::<Accumulator>(), 48);
        assert_eq!(std::mem::size_of::<(Option<i128>, u64, u8, u8)>(), 48);
        // HashSet が inline に戻る退行の検出。
        assert!(
            std::mem::size_of::<Accumulator>()
                < std::mem::size_of::<(std::collections::HashSet<Vec<u8>>, usize)>()
        );
    }

    /// Issue #1803: 分散系の結果型は整数系・numeric 入力が numeric、浮動小数・数値式が double。
    #[test]
    fn variance_result_type_follows_input_type() {
        use crate::catalog::ColumnType;
        for func in [
            AggregateFunc::Variance,
            AggregateFunc::VarPop,
            AggregateFunc::VarSamp,
            AggregateFunc::Stddev,
            AggregateFunc::StddevPop,
            AggregateFunc::StddevSamp,
        ] {
            for input in [
                AggregateInput::IdU64,
                AggregateInput::IntegerColumn(0),
                AggregateInput::SmallIntColumn(0),
                AggregateInput::BigIntColumn(0),
            ] {
                assert_eq!(
                    aggregate_result_type(func, &input),
                    Some(AVG_INTEGER_RESULT_TYPE)
                );
            }
            let numeric = AggregateInput::NumericColumn {
                index: 0,
                precision: 10,
                scale: 2,
            };
            assert!(matches!(
                aggregate_result_type(func, &numeric),
                Some(ColumnType::Numeric { .. })
            ));
            for input in [
                AggregateInput::RealColumn(0),
                AggregateInput::DoubleColumn(0),
            ] {
                assert_eq!(
                    aggregate_result_type(func, &input),
                    Some(ColumnType::Double)
                );
            }
            // 非数値の入力は束縛層が先に拒否するため、累積器の生成は内部エラーで fail-closed。
            assert!(Accumulator::new(func, &AggregateInput::TextColumn(0)).is_err());
        }
    }

    #[test]
    fn aggregate_result_type_follows_input_type() {
        use crate::catalog::ColumnType;
        let real = AggregateInput::RealColumn(0);
        assert_eq!(
            aggregate_result_type(AggregateFunc::Sum, &real),
            Some(ColumnType::Real)
        );
        assert_eq!(
            aggregate_result_type(AggregateFunc::Avg, &real),
            Some(ColumnType::Double)
        );
        assert_eq!(
            aggregate_result_type(AggregateFunc::Count, &AggregateInput::AllVisible),
            Some(ColumnType::BigInt)
        );
        assert_eq!(
            aggregate_result_type(AggregateFunc::Min, &AggregateInput::IntegerColumn(0)),
            Some(ColumnType::Integer)
        );
        assert_eq!(
            aggregate_result_type(AggregateFunc::Sum, &AggregateInput::IntegerColumn(0)),
            Some(ColumnType::BigInt)
        );
        assert_eq!(
            aggregate_result_type(AggregateFunc::Min, &AggregateInput::TextColumn(0)),
            Some(ColumnType::Text)
        );
        assert_eq!(
            aggregate_result_type(
                AggregateFunc::Sum,
                &AggregateInput::NumericColumn {
                    index: 0,
                    precision: 10,
                    scale: 2
                }
            ),
            Some(ColumnType::Numeric {
                precision: 38,
                scale: 2
            })
        );
    }

    #[test]
    fn text_min_max_skip_null_and_compare_by_byte_order() {
        let mut min = Accumulator::TextMin(None, crate::collation::Collation::DEFAULT);
        let mut max = Accumulator::TextMax(None, crate::collation::Collation::DEFAULT);
        for v in [Some("banana"), None, Some("apple"), Some("cherry")] {
            min.observe_text(v).unwrap();
            max.observe_text(v).unwrap();
        }
        assert_eq!(min.finish().unwrap(), Cell::Text("apple".to_string()));
        assert_eq!(max.finish().unwrap(), Cell::Text("cherry".to_string()));
    }

    #[test]
    fn text_min_max_empty_set_is_null() {
        let min = Accumulator::TextMin(None, crate::collation::Collation::DEFAULT);
        assert_eq!(min.finish().unwrap(), Cell::Null);
    }

    /// 回帰テスト: `GROUP BY` なしの単一行集計が
    /// `MIN`/`MAX(<TEXT 列>)` を複数項目束ねた場合、[`accumulate_text_budget`]
    /// が呼び出し元の指定するバイト予算（`sql::cursor::
    /// MAX_CURSOR_BYTES_PER_SESSION` 相当の小さい値を模した `1`）で行生成中に
    /// 打ち切ることを固定する。[`crate::sql::scan::execute_scan_with_budget_
    /// honors_caller_supplied_cap`] と同じ検証形（既定予算では成功・極端に
    /// 小さい予算では `54000` で早期失敗）。
    #[test]
    fn execute_aggregate_with_cache_honors_caller_supplied_result_byte_budget_for_text_min_max() {
        let path = unique_db_path("agg-text-budget-cap");
        let _guard = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        let schema = TableSchema::new(
            "docs",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(3), true),
                ColumnDef::new("body", ColumnType::Text, false),
            ],
        );
        storage.create_table(&schema).expect("create table");

        let metadata = row_codec::encode_scalar_columns(
            &schema,
            &[
                row_codec::Value::Null,
                row_codec::Value::Text("hello world".to_string()),
            ],
        )
        .expect("encode scalar columns");
        let buf = crate::storage::encode_row(&RowInput {
            tenant_id: "tenant-a",
            visibility: Visibility::Public,
            embedding: &[1.0, 2.0, 3.0],
            metadata: &metadata,
        })
        .expect("encode row");
        write_row_raw(&storage, "docs", "tenant-a", 1, &buf);

        let ctx = PolicyContext::new("tenant-a").expect("valid tenant");
        use redb::ReadableDatabase;
        let read_txn = storage.db().begin_read().expect("begin_read");

        // 5 項目（`MIN`/`MAX(body)` を交互に束ねる）の単一行集計。既定予算
        // （[`MAX_AGGREGATE_RESULT_BYTES`]）では成功する。
        let bound = bound_multi(AggregateFunc::Min, AggregateInput::TextColumn(1), 5);
        execute_aggregate_with_cache(
            &read_txn,
            &ctx,
            &schema,
            &bound,
            MAX_AGGREGATE_RESULT_BYTES,
            None,
            None,
            None,
        )
        .expect("default budget should succeed");

        // 同じデータ・同じクエリでも、呼び出し元が極端に小さい予算を渡せば
        // 行生成中に打ち切られる（`sql::cursor::CursorStatement::Declare` の
        // 内側実行が `MAX_CURSOR_BYTES_PER_SESSION` を渡す経路の回帰）。
        let err =
            execute_aggregate_with_cache(&read_txn, &ctx, &schema, &bound, 1, None, None, None)
                .expect_err("tiny caller-supplied budget must reject before default cap");
        assert_eq!(err.wire_code(), "54000");
    }

    /// 回帰テスト: 単一行集計の索引経路
    /// （候補走査）で、候補順に依存する一時的な `MIN(<TEXT 列>)` 予算超過が
    /// 起きても `54000` で失敗させず、全走査（物理行順）へ退避して全走査と同じ
    /// 結果を返す。
    ///
    /// 構成: redb 上は `id` 昇順（1:`a`、2:`bbbbbbbbbb`）だが、温めた
    /// `SqlArenaSnapshot` には `id` 降順で積むため、候補走査は 2 → 1 の順に処理する。
    /// `MIN(v)` の保持量のピークは物理行順なら 1 バイト、候補順なら 10 バイトに
    /// なるため、予算 5 バイトでは候補順だけが途中で超過する。
    #[test]
    fn index_path_text_budget_overflow_falls_back_to_full_scan() {
        let path = unique_db_path("agg-index-text-budget-fallback");
        let _guard = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        let schema = TableSchema::new(
            "docs",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(3), false),
                ColumnDef::new("kind", ColumnType::Text, false),
                ColumnDef::new("v", ColumnType::Text, false),
            ],
        );
        storage.create_table(&schema).expect("create table");

        let rows: [(u64, &str, &str); 5] = [
            (1, "x", "a"),
            (2, "x", "bbbbbbbbbb"),
            (3, "y", "z"),
            (4, "y", "z"),
            (5, "y", "z"),
        ];
        let metadata_of = |kind: &str, v: &str| {
            row_codec::encode_scalar_columns(
                &schema,
                &[
                    row_codec::Value::Null,
                    row_codec::Value::Text(kind.to_string()),
                    row_codec::Value::Text(v.to_string()),
                ],
            )
            .expect("encode scalar columns")
        };
        for (id, kind, v) in rows {
            let metadata = metadata_of(kind, v);
            let buf = crate::storage::encode_row(&RowInput {
                tenant_id: "tenant-a",
                visibility: Visibility::Public,
                embedding: &[1.0, 2.0, 3.0],
                metadata: &metadata,
            })
            .expect("encode row");
            write_row_raw(&storage, "docs", "tenant-a", id, &buf);
        }

        let ctx = PolicyContext::new("tenant-a").expect("valid tenant");
        let expected_dim = schema.vector_dim().expect("vector dim");
        use redb::ReadableDatabase;
        let read_txn = storage.db().begin_read().expect("begin_read");
        let generation = crate::catalog::table_generation_in_txn(&read_txn, "docs")
            .expect("read table generation");

        // 物理行順と逆（`id` 降順）のスナップショットを温める。
        let mut capture = crate::arena::SqlArenaCaptureBuilder::new(
            expected_dim,
            crate::arena::MAX_ARENA_ROWS,
            crate::arena::MAX_ARENA_TOTAL_BYTES,
            crate::arena::MAX_ARENA_TOTAL_BYTES,
        );
        for (id, kind, v) in rows.iter().rev() {
            capture.push(
                *id,
                "tenant-a",
                Visibility::Public,
                &[1.0, 2.0, 3.0],
                &metadata_of(kind, v),
                0,
            );
        }
        let (arena, metadata) = capture.finish("docs").expect("capture");
        let snapshot = crate::sql::arena_cache::SqlArenaSnapshot::new(
            arena,
            metadata,
            ctx.clone(),
            generation,
        );
        let arena_cache = crate::sql::arena_cache::SqlArenaCache::new();
        let scalar_cache = crate::sql::scalar_index::ScalarIndexCache::new();
        arena_cache.insert(&storage, "docs", &ctx, snapshot);

        let crate::sql::allowlist::Statement::Aggregate(validated) =
            crate::sql::allowlist::validate_sql(
                "SELECT MIN(v) AS mn FROM docs WHERE kind = 'x'",
                &storage,
            )
            .expect("validate")
        else {
            panic!("expected aggregate statement");
        };
        let bound = crate::sql::parser::bind_aggregate(
            &validated,
            &schema,
            &crate::sql::udf_call::UdfRegistry::default(),
        )
        .expect("bind");

        let run = |budget: usize| {
            execute_aggregate_with_cache(
                &read_txn,
                &ctx,
                &schema,
                &bound,
                budget,
                None,
                Some(crate::sql::arena_cache::ArenaCacheAccess {
                    storage: &storage,
                    cache: &arena_cache,
                }),
                Some(crate::sql::scalar_index::ScalarCacheAccess {
                    storage: &storage,
                    cache: &scalar_cache,
                    declarations_enabled: false,
                }),
            )
        };

        // 既定予算では索引経路をそのまま使う（非 vacuous 性の確認）。
        let before = scalar_cache.stats();
        let ok = run(MAX_AGGREGATE_RESULT_BYTES).expect("default budget succeeds");
        assert_eq!(ok.rows[0].cells, vec![Cell::Text("a".to_string())]);
        let after = scalar_cache.stats();
        assert_eq!(
            after.aggregate_index_scans,
            before.aggregate_index_scans + 1,
            "the candidate-walk index path must be taken"
        );

        // 予算 5 バイト: 候補順では途中で超過するが、全走査へ退避して成功する。
        let before = scalar_cache.stats();
        let result = run(5).expect("order-dependent overflow must fall back, not fail");
        assert_eq!(result.rows[0].cells, vec![Cell::Text("a".to_string())]);
        let after = scalar_cache.stats();
        assert_eq!(
            after.aggregate_plain_scan_fallbacks,
            before.aggregate_plain_scan_fallbacks + 1,
            "the index path must record a fallback to the full scan"
        );
        assert_eq!(after.aggregate_index_scans, before.aggregate_index_scans);

        // 全走査でも超過する予算では、従来どおり `54000` で失敗する。
        let err = run(0).expect_err("overflow on the full scan must still fail");
        assert_eq!(err.wire_code(), "54000");
    }

    #[test]
    fn float_min_max_use_total_cmp() {
        let mut min = Accumulator::FloatMin(None);
        let mut max = Accumulator::FloatMax(None);
        for v in [3.0, -1.5, 42.0] {
            min.observe_float(v).unwrap();
            max.observe_float(v).unwrap();
        }
        assert_eq!(min.finish().unwrap(), Cell::Float(-1.5));
        assert_eq!(max.finish().unwrap(), Cell::Float(42.0));
    }

    // --- Issue #892: 新スカラー型のアキュムレータ単体テスト ------------------

    #[test]
    fn int_sum_finish_rejects_values_exceeding_i64_range() {
        let mut acc = Accumulator::IntSum(None);
        acc.observe_int(Some(i64::MAX)).unwrap();
        acc.observe_int(Some(1)).unwrap();
        let err = acc.finish().unwrap_err();
        assert_eq!(err.wire_code(), "22003");
    }

    #[test]
    fn int_sum_finish_succeeds_when_partial_overflow_cancels_out() {
        // 部分和が一時的に `i64` を超えても最終値が収まれば成功する（D2）。
        let mut acc = Accumulator::IntSum(None);
        acc.observe_int(Some(i64::MAX)).unwrap();
        acc.observe_int(Some(1)).unwrap();
        acc.observe_int(Some(-1)).unwrap();
        assert_eq!(acc.finish().unwrap(), Cell::SignedInteger(i64::MAX));
    }

    #[test]
    fn bigint_sum_finish_returns_numeric_beyond_i64() {
        // Issue #2271（TABLE-13）: i64 を超える和も numeric(38,0) として返す。
        let mut acc = Accumulator::BigIntSum(None);
        acc.observe_int(Some(i64::MAX)).unwrap();
        acc.observe_int(Some(i64::MAX)).unwrap();
        assert_eq!(
            acc.finish().unwrap(),
            Cell::Numeric(
                crate::numeric::Decimal::from_parts(2 * i128::from(i64::MAX), 0).unwrap()
            )
        );
        assert_eq!(Accumulator::BigIntSum(None).finish().unwrap(), Cell::Null);
    }

    #[test]
    fn bigint_sum_finish_rejects_more_than_38_digits() {
        // 38 桁ちょうどは成功し、39 桁は 22003（fail-closed）。
        let max38 = 10i128.pow(38) - 1;
        assert!(Accumulator::BigIntSum(Some(max38)).finish().is_ok());
        assert!(Accumulator::BigIntSum(Some(-max38)).finish().is_ok());
        let err = Accumulator::BigIntSum(Some(max38 + 1))
            .finish()
            .unwrap_err();
        assert_eq!(err.wire_code(), "22003");
    }

    #[test]
    fn bigint_sum_result_type_is_numeric_38_0() {
        use crate::catalog::ColumnType;
        assert_eq!(
            aggregate_result_type(AggregateFunc::Sum, &AggregateInput::BigIntColumn(0)),
            Some(ColumnType::Numeric {
                precision: 38,
                scale: 0
            })
        );
        assert_eq!(
            aggregate_result_type(AggregateFunc::Sum, &AggregateInput::IntegerColumn(0)),
            Some(ColumnType::BigInt)
        );
    }

    #[test]
    fn int_min_max_null_rows_are_ignored() {
        let mut min = Accumulator::IntMin(None);
        let mut max = Accumulator::IntMax(None);
        min.observe_int(None).unwrap();
        max.observe_int(None).unwrap();
        min.observe_int(Some(-3)).unwrap();
        max.observe_int(Some(-3)).unwrap();
        min.observe_int(Some(5)).unwrap();
        max.observe_int(Some(5)).unwrap();
        assert_eq!(min.finish().unwrap(), Cell::SignedInteger(-3));
        assert_eq!(max.finish().unwrap(), Cell::SignedInteger(5));
    }

    #[test]
    fn numeric_sum_finish_rejects_values_exceeding_38_digits() {
        let near_max = 99_999_999_999_999_999_999_999_999_999_999_999_999i128;
        let mut acc = Accumulator::NumericSum {
            sum: None,
            scale: 0,
        };
        acc.observe_numeric(Some(near_max)).unwrap();
        acc.observe_numeric(Some(1)).unwrap();
        let err = acc.finish().unwrap_err();
        assert_eq!(err.wire_code(), "22003");
    }

    #[test]
    fn numeric_min_max_compare_unscaled_values_at_the_same_scale() {
        let mut min = Accumulator::NumericMin {
            value: None,
            scale: 2,
        };
        let mut max = Accumulator::NumericMax {
            value: None,
            scale: 2,
        };
        for v in [150i128, -50, 300] {
            min.observe_numeric(Some(v)).unwrap();
            max.observe_numeric(Some(v)).unwrap();
        }
        assert_eq!(
            min.finish().unwrap(),
            Cell::Numeric(crate::numeric::Decimal::from_parts(-50, 2).unwrap())
        );
        assert_eq!(
            max.finish().unwrap(),
            Cell::Numeric(crate::numeric::Decimal::from_parts(300, 2).unwrap())
        );
    }

    #[test]
    fn date_and_timestamp_min_max_ignore_null_rows() {
        let mut day_min = Accumulator::DateMin(None);
        let mut day_max = Accumulator::DateMax(None);
        day_min.observe_date(None).unwrap();
        day_max.observe_date(None).unwrap();
        for v in [100i32, -50, 300] {
            day_min.observe_date(Some(v)).unwrap();
            day_max.observe_date(Some(v)).unwrap();
        }
        assert_eq!(day_min.finish().unwrap(), Cell::Date(-50));
        assert_eq!(day_max.finish().unwrap(), Cell::Date(300));

        let mut ts_min = Accumulator::TimestampMin(None);
        let mut ts_max = Accumulator::TimestampMax(None);
        for v in [1_000i64, -500, 3_000] {
            ts_min.observe_timestamp(Some(v)).unwrap();
            ts_max.observe_timestamp(Some(v)).unwrap();
        }
        assert_eq!(ts_min.finish().unwrap(), Cell::Timestamp(-500));
        assert_eq!(ts_max.finish().unwrap(), Cell::Timestamp(3_000));
    }

    fn dec(unscaled: i128, scale: u8) -> crate::numeric::Decimal {
        crate::numeric::Decimal::from_parts(unscaled, scale).unwrap()
    }

    #[test]
    fn numeric_accumulators_align_mixed_scales() {
        let mut sum = Accumulator::NumericSum {
            sum: None,
            scale: 16,
        };
        let mut min = Accumulator::NumericMin {
            value: None,
            scale: 16,
        };
        let mut max = Accumulator::NumericMax {
            value: None,
            scale: 16,
        };
        let mut avg = Accumulator::NumericAvg {
            sum: None,
            count: 0,
            precision: 38,
            scale: 16,
            column_scale: 16,
        };
        // 1.5・2（scale 0）・-0.25。
        for v in [dec(15, 1), dec(2, 0), dec(-25, 2)] {
            for acc in [&mut sum, &mut min, &mut max, &mut avg] {
                acc.observe_decimal(v).unwrap();
            }
        }
        assert_eq!(sum.finish().unwrap(), Cell::Numeric(dec(325, 2)));
        assert_eq!(min.finish().unwrap(), Cell::Numeric(dec(-25, 2)));
        assert_eq!(max.finish().unwrap(), Cell::Numeric(dec(2, 0)));
        assert_eq!(
            avg.finish().unwrap(),
            Cell::Numeric(dec(10_833_333_333_333_333, 16))
        );
    }

    #[test]
    fn numeric_scale_alignment_overflow_is_rejected() {
        let large = dec(10i128.pow(37), 0);
        let fine = dec(5, 20);
        for (first, second) in [(large, fine), (fine, large)] {
            let mut sum = Accumulator::NumericSum {
                sum: None,
                scale: 0,
            };
            sum.observe_decimal(first).unwrap();
            let err = sum.observe_decimal(second).unwrap_err();
            assert_eq!(err.wire_code(), "22003");

            let mut var = crate::sql::variance::VarianceExact::new(0);
            var.observe_decimal(first).unwrap();
            let err = var.observe_decimal(second).unwrap_err();
            assert_eq!(err.wire_code(), "22003");
        }
    }

    #[test]
    fn numeric_avg_result_scale_expands_scale_up_to_16_within_the_38_digit_budget() {
        // `NUMERIC(5, 2)`: 整数部 3 桁 → budget = 38-3 = 35 → min(16,35)=16。
        assert_eq!(numeric_avg_result_scale(5, 2), 16);
        // `NUMERIC(38, 2)`: 整数部 36 桁 → budget = 38-36 = 2 → 列の scale のまま。
        assert_eq!(numeric_avg_result_scale(38, 2), 2);
        // `NUMERIC(38, 38)`: 整数部 0 桁 → budget = 38 → min(16,38)=16 だが
        // 列の scale（38）自体が下限のため、拡張されず 38 のまま。
        assert_eq!(numeric_avg_result_scale(38, 38), 38);
    }

    // --- Issue #475: piggyback 索引採取の soft-fail 契約 ------------------

    /// nullable な `VECTOR` 列（TABLE-5 想定）の `NULL` 行（`dim == 0`）を含む
    /// 世代では、[`capture_scalar_index_snapshot`] が採取全体を断念して `None`
    /// を返すこと（型ドキュメント参照）を固定する。`ScalarIndex` 経由の
    /// 索引化を試みず、呼び出し元（`execute_aggregate_with_cache`）は従来の
    /// 全走査へフォールバックするだけでクエリ自体は失敗しない契約を、この
    /// レイヤ単体のオラクルとして検証する（`tests/scalar_index_aggregate.rs`
    /// の結合テストは現行の公開 INSERT 経路が nullable `VECTOR` 列の NULL 行を
    /// 書き込めない制約——`write_row_direct` 参照——のため代替できない）。
    #[test]
    fn capture_scalar_index_snapshot_soft_fails_on_nullable_vector_null_row() {
        let path = unique_db_path("agg-scalar-index-capture-null-vector");
        let _guard = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        let schema = nullable_vector_schema();
        storage.create_table(&schema).expect("create table");

        // id=1: VECTOR 値あり（dim==expected_dim）、id=2: nullable 列が未設定
        // （embedding 空 = NULL・dim==0）。
        write_row_direct(&storage, "docs", "tenant-a", 1, &[1.0, 2.0, 3.0]);
        write_row_direct(&storage, "docs", "tenant-a", 2, &[]);

        let ctx = PolicyContext::new("tenant-a").expect("valid tenant");
        use redb::ReadableDatabase;
        let read_txn = storage.db().begin_read().expect("begin_read");
        let expected_dim = schema.vector_dim().expect("vector dim");

        assert!(
            capture_scalar_index_snapshot(
                &read_txn,
                &ctx,
                &schema,
                "docs",
                expected_dim,
                crate::sql::scalar_index::ScalarIndexTarget::Auto,
                &crate::sql::scalar_index::DerivedKeyDecls::default(),
            )
            .is_none(),
            "a generation containing a nullable-VECTOR NULL row must not be captured"
        );
    }

    /// 上記と対照的に、`NULL` 行を含まない世代では通常どおり採取・構築できる
    /// ことを固定する（soft-fail が「常に None」の縮退ではないことの確認）。
    #[test]
    fn capture_scalar_index_snapshot_succeeds_without_null_rows() {
        let path = unique_db_path("agg-scalar-index-capture-ok");
        let _guard = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        let schema = nullable_vector_schema();
        storage.create_table(&schema).expect("create table");

        write_row_direct(&storage, "docs", "tenant-a", 1, &[1.0, 2.0, 3.0]);
        write_row_direct(&storage, "docs", "tenant-a", 2, &[4.0, 5.0, 6.0]);

        let ctx = PolicyContext::new("tenant-a").expect("valid tenant");
        use redb::ReadableDatabase;
        let read_txn = storage.db().begin_read().expect("begin_read");
        let expected_dim = schema.vector_dim().expect("vector dim");

        let (snapshot, index) = capture_scalar_index_snapshot(
            &read_txn,
            &ctx,
            &schema,
            "docs",
            expected_dim,
            crate::sql::scalar_index::ScalarIndexTarget::Auto,
            &crate::sql::scalar_index::DerivedKeyDecls::default(),
        )
        .expect("capture should succeed when no row is NULL");
        assert_eq!(snapshot.arena().len(), 2);
        assert_eq!(index.row_count(), 2);
    }

    /// 回帰: `SqlArenaCache` はヒット
    /// （温かい `SqlArenaSnapshot` が既にある）だが `ScalarIndexCache` はミスの
    /// 場合、[`ensure_scalar_index_snapshot`] が `user_rows/{table}` の再走査
    /// （[`capture_scalar_index_snapshot`]）に頼らず、温かいスナップショットから
    /// 索引だけを構築できることを固定する。
    ///
    /// 検証手段: arena キャッシュへ手動でスナップショットを温めた**後**に、
    /// テーブル世代カウンタ（`catalog::table_generation_in_txn` が参照する
    /// `TABLE_GENERATION_TABLE`）を変えないまま行テーブル（`user_rows/docs`）を
    /// 削除する。世代が変わらないため温めた arena キャッシュエントリは
    /// 引き続きヒットし続けるが、もし実装が（修正前のように）
    /// `capture_scalar_index_snapshot` へフォールバックすれば、行テーブル不在
    /// （`TableDoesNotExist`）により必ず `None` になる。したがって
    /// `Some(_)` が返ることは「温かいスナップショットを実際に再利用した」
    /// ことの直接証拠になる。
    #[test]
    fn ensure_scalar_index_snapshot_reuses_warm_arena_snapshot_without_row_table_rescan() {
        let path = unique_db_path("agg-scalar-index-reuse-warm-arena");
        let _guard = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        let schema = nullable_vector_schema();
        storage.create_table(&schema).expect("create table");

        write_row_direct(&storage, "docs", "tenant-a", 1, &[1.0, 2.0, 3.0]);
        write_row_direct(&storage, "docs", "tenant-a", 2, &[4.0, 5.0, 6.0]);

        let ctx = PolicyContext::new("tenant-a").expect("valid tenant");
        let expected_dim = schema.vector_dim().expect("vector dim");

        use redb::ReadableDatabase;
        let arena_cache = crate::sql::arena_cache::SqlArenaCache::new();
        let scalar_cache = crate::sql::scalar_index::ScalarIndexCache::new();
        {
            // arena キャッシュだけを温める（スカラー索引キャッシュへは意図的に
            // 登録しない。ミス状態を維持する）。
            let read_txn = storage.db().begin_read().expect("begin_read");
            let (snapshot, _index) = capture_scalar_index_snapshot(
                &read_txn,
                &ctx,
                &schema,
                "docs",
                expected_dim,
                crate::sql::scalar_index::ScalarIndexTarget::Auto,
                &crate::sql::scalar_index::DerivedKeyDecls::default(),
            )
            .expect("initial capture should succeed");
            arena_cache.insert(&storage, "docs", &ctx, snapshot);
        }

        // 行テーブルを、世代カウンタ（`TABLE_GENERATION_TABLE`）を変えずに
        // 削除する（`Storage::drop_table` はカタログエントリごと削除し世代も
        // 進めてしまうため使わない。`write_row_direct` 等の
        // `bump_generation_and_commit` が進めるのは別カウンタ（`GENERATION_TABLE`。
        // `storage::current_generation_in_txn` 用）であり
        // `catalog::table_generation_in_txn` には影響しない）。
        {
            let write_txn = storage.db().begin_write().expect("begin_write");
            write_txn
                .delete_table(crate::catalog::user_rows_table_def(
                    &crate::catalog::user_rows_table_name("docs"),
                ))
                .expect("delete row table");
            write_txn.commit().expect("commit row table deletion");
        }

        let arena_access = crate::sql::arena_cache::ArenaCacheAccess {
            storage: &storage,
            cache: &arena_cache,
        };
        let scalar_access = crate::sql::scalar_index::ScalarCacheAccess {
            storage: &storage,
            cache: &scalar_cache,
            declarations_enabled: false,
        };
        let read_txn = storage.db().begin_read().expect("begin_read");
        let resolved = ensure_scalar_index_snapshot(
            &read_txn,
            &ctx,
            &schema,
            "docs",
            expected_dim,
            &arena_access,
            &scalar_access,
        );
        let (snapshot, index) = resolved
            .expect("arena キャッシュヒット時は行テーブルの再走査に頼らず索引を構築できるはず");
        assert_eq!(snapshot.arena().len(), 2);
        assert_eq!(index.row_count(), 2);
    }

    /// 回帰: `SqlArenaCache` ヒット・
    /// `ScalarIndexCache` ミスの経路で温かいスナップショットから
    /// `ScalarIndex::build` を実行した結果が失敗した場合、
    /// `mark_build_unbuildable` により同一世代の以降の呼び出しは
    /// `is_capture_known_unbuildable` に阻まれて再試行しないことを固定する。
    ///
    /// 検証手段: `SqlArenaCaptureBuilder` へ、TEXT 列として不正な presence
    /// バイト（`0xFF`）を含むメタデータを直接 `push` することで、通常の redb
    /// 行走査を経由せず `ScalarIndex::build` が確実に失敗する温かいスナップ
    /// ショットを手動で構築する。同一 `read_txn`（＝同一世代）で
    /// `ensure_scalar_index_snapshot` を 2 回呼び、`ScalarIndexCacheStats::
    /// build_failures` が 1 回目でのみ増加し 2 回目では増加しないことを
    /// 確認する（修正前は 2 回目も構築を再試行し `build_failures` がもう
    /// 1 回増えていた）。
    #[test]
    fn ensure_scalar_index_snapshot_does_not_retry_build_after_known_failure_in_same_generation() {
        let path = unique_db_path("agg-scalar-index-build-failure-memo");
        let _guard = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        let schema = TableSchema::new(
            "docs",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(3), false),
                ColumnDef::new("kind", ColumnType::Text, false),
            ],
        );
        storage.create_table(&schema).expect("create table");

        let ctx = PolicyContext::new("tenant-a").expect("valid tenant");
        let expected_dim = schema.vector_dim().expect("vector dim");

        use redb::ReadableDatabase;
        let read_txn = storage.db().begin_read().expect("begin_read");
        let generation = crate::catalog::table_generation_in_txn(&read_txn, "docs")
            .expect("read table generation");

        let mut capture = crate::arena::SqlArenaCaptureBuilder::new(
            expected_dim,
            crate::arena::MAX_ARENA_ROWS,
            crate::arena::MAX_ARENA_TOTAL_BYTES,
            crate::arena::MAX_ARENA_TOTAL_BYTES,
        );
        // `SqlArenaCaptureBuilder::push` はメタデータの内容を検証しない
        // （`ScalarIndex::build` 実行時に初めて `scan_scalar_columns` が
        // 検証する）ため、不正な presence バイトをそのまま仕込める。
        capture.push(
            1,
            "tenant-a",
            Visibility::Public,
            &[1.0, 2.0, 3.0],
            &[0xFF],
            0,
        );
        let (arena, metadata) = capture
            .finish("docs")
            .expect("capture must succeed structurally");
        let snapshot = crate::sql::arena_cache::SqlArenaSnapshot::new(
            arena,
            metadata,
            ctx.clone(),
            generation,
        );

        let arena_cache = crate::sql::arena_cache::SqlArenaCache::new();
        let scalar_cache = crate::sql::scalar_index::ScalarIndexCache::new();
        arena_cache.insert(&storage, "docs", &ctx, snapshot);

        let arena_access = crate::sql::arena_cache::ArenaCacheAccess {
            storage: &storage,
            cache: &arena_cache,
        };
        let scalar_access = crate::sql::scalar_index::ScalarCacheAccess {
            storage: &storage,
            cache: &scalar_cache,
            declarations_enabled: false,
        };

        let failures_before = scalar_cache.stats().build_failures;
        let first = ensure_scalar_index_snapshot(
            &read_txn,
            &ctx,
            &schema,
            "docs",
            expected_dim,
            &arena_access,
            &scalar_access,
        );
        assert!(
            first.is_none(),
            "corrupted TEXT metadata must make ScalarIndex::build fail"
        );
        let failures_after_first = scalar_cache.stats().build_failures;
        assert_eq!(
            failures_after_first,
            failures_before + 1,
            "the first attempt must record exactly one build failure"
        );

        let second = ensure_scalar_index_snapshot(
            &read_txn,
            &ctx,
            &schema,
            "docs",
            expected_dim,
            &arena_access,
            &scalar_access,
        );
        assert!(second.is_none());
        let failures_after_second = scalar_cache.stats().build_failures;
        assert_eq!(
            failures_after_second, failures_after_first,
            "a generation already known to be unbuildable must not retry the build"
        );
    }

    // --- Issue #894: 新スカラー型（TABLE-13・TASK-199）の DecodeTier 選択 ------
    //
    // `select_decode_tier` は Issue #350 の判定式をインライン if 連鎖から抽出した
    // ものであり、`ReferencedColumns` が新型の列参照をどう反映するかにさえ依存
    // しない（`scalar_mask`／`has_scalar_reference` を見るだけで型を区別しない）。
    // ここでは (a) 関数単体を直接構成した `ReferencedColumns` で固定し、
    // (b) 新型 `AggregateInput` を実際に `ReferencedColumns::derive` へ通した
    // 経路でも `DimAndScalar` に収まり `needs_embedding() == false` になることを
    // 固定する（受入条件 3）。

    fn referenced_columns_for_test(
        scalar_mask: Vec<bool>,
        needs_embedding: bool,
        needs_vector_presence: bool,
        has_scalar_reference: bool,
    ) -> ReferencedColumns {
        ReferencedColumns {
            scalar_mask,
            needs_embedding,
            needs_vector_presence,
            has_scalar_reference,
        }
    }

    #[test]
    fn select_decode_tier_no_reference_is_fast() {
        let referenced =
            referenced_columns_for_test(vec![false, false, false], false, false, false);
        assert_eq!(select_decode_tier(&referenced, false), DecodeTier::Fast);
    }

    #[test]
    fn select_decode_tier_scalar_reference_is_dim_and_scalar() {
        let referenced = referenced_columns_for_test(vec![false, true, false], false, false, true);
        assert_eq!(
            select_decode_tier(&referenced, false),
            DecodeTier::DimAndScalar
        );
    }

    #[test]
    fn select_decode_tier_vector_presence_is_dim_and_scalar() {
        let referenced = referenced_columns_for_test(vec![false, false, false], false, true, false);
        assert_eq!(
            select_decode_tier(&referenced, false),
            DecodeTier::DimAndScalar
        );
    }

    #[test]
    fn select_decode_tier_expr_filter_is_dim_and_scalar() {
        let referenced =
            referenced_columns_for_test(vec![false, false, false], false, false, false);
        assert_eq!(
            select_decode_tier(&referenced, true),
            DecodeTier::DimAndScalar
        );
    }

    #[test]
    fn select_decode_tier_needs_embedding_wins_over_scalar_reference() {
        // `needs_embedding` は `scalar_mask`／`has_scalar_reference` の状態を問わず
        // 最優先で `Embedding` を選ぶ（判定式の分岐順序を固定する）。
        let referenced = referenced_columns_for_test(vec![true, true], true, true, true);
        assert_eq!(select_decode_tier(&referenced, true), DecodeTier::Embedding);
    }

    /// 新スカラー型（TABLE-13・TASK-199）を多数含むスキーマ。`ReferencedColumns::
    /// derive` が型ごとに分岐せず一律に `scalar_mask` を立てることを確認する
    /// ための固定 fixture（列順は本 Issue のスコープと無関係で任意）。
    fn many_new_scalar_types_schema() -> TableSchema {
        TableSchema::new(
            "docs",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(3), true), // 0
                ColumnDef::new("u", ColumnType::Uuid, true),              // 1
                ColumnDef::new("bo", ColumnType::Boolean, true),          // 2
                ColumnDef::new(
                    "n",
                    ColumnType::Numeric {
                        precision: 10,
                        scale: 2,
                    },
                    true,
                ), // 3
                ColumnDef::new("dt", ColumnType::Date, true),             // 4
                ColumnDef::new("ts", ColumnType::Timestamp, true),        // 5
                ColumnDef::new("i", ColumnType::Integer, true),           // 6
                ColumnDef::new("bi", ColumnType::BigInt, true),           // 7
                ColumnDef::new("r", ColumnType::Real, true),              // 8
                ColumnDef::new("d", ColumnType::Double, true),            // 9
            ],
        )
    }

    #[test]
    fn derive_and_select_decode_tier_new_type_count_is_dim_and_scalar_without_embedding() {
        let schema = many_new_scalar_types_schema();
        for (input, label) in [
            (AggregateInput::UuidColumn(1), "uuid"),
            (AggregateInput::BooleanColumn(2), "boolean"),
            (
                AggregateInput::NumericColumn {
                    index: 3,
                    precision: 10,
                    scale: 2,
                },
                "numeric",
            ),
            (AggregateInput::DateColumn(4), "date"),
            (AggregateInput::TimestampColumn(5), "timestamp"),
            (AggregateInput::IntegerColumn(6), "integer"),
            (AggregateInput::BigIntColumn(7), "bigint"),
            (AggregateInput::RealColumn(8), "real"),
            (AggregateInput::DoubleColumn(9), "double"),
        ] {
            let items = vec![BoundAggregateItem {
                func: AggregateFunc::Count,
                input: input.clone(),
                name: "result".to_string(),
                distinct: false,
                filter: None,
            }];
            let referenced = ReferencedColumns::derive(&schema, &items, &[], &[], &[], &[]);
            assert!(
                !referenced.needs_embedding(),
                "COUNT({label}) must not require embedding decode"
            );
            let tier = select_decode_tier(&referenced, false);
            assert_eq!(
                tier,
                DecodeTier::DimAndScalar,
                "COUNT({label}) must select DimAndScalar (TABLE-13・TASK-199)"
            );
            let col_index = match &input {
                AggregateInput::UuidColumn(i)
                | AggregateInput::BooleanColumn(i)
                | AggregateInput::DateColumn(i)
                | AggregateInput::TimestampColumn(i)
                | AggregateInput::IntegerColumn(i)
                | AggregateInput::BigIntColumn(i)
                | AggregateInput::RealColumn(i)
                | AggregateInput::DoubleColumn(i) => *i,
                AggregateInput::NumericColumn { index, .. } => *index,
                _ => unreachable!(),
            };
            assert!(
                referenced.scalar_mask()[col_index],
                "COUNT({label}) must mark its own column in scalar_mask"
            );
        }
    }

    #[test]
    fn derive_and_select_decode_tier_count_star_on_new_type_schema_is_fast() {
        // `WHERE`・スカラー列参照・`VECTOR` 列参照のいずれも無い `COUNT(*)` は、
        // 新型列を多数持つスキーマでも `Fast` のまま（受入条件 3）。
        let schema = many_new_scalar_types_schema();
        let items = vec![BoundAggregateItem {
            func: AggregateFunc::Count,
            input: AggregateInput::AllVisible,
            name: "result".to_string(),
            distinct: false,
            filter: None,
        }];
        let referenced = ReferencedColumns::derive(&schema, &items, &[], &[], &[], &[]);
        assert_eq!(select_decode_tier(&referenced, false), DecodeTier::Fast);
    }

    /// SQL-57・Issue #1806: FILTER つきの `COUNT(*)` は、FILTER の参照列を `scalar_mask` へ
    /// 反映し、`DecodeTier::Fast`（行を観測しない近道）を選ばず、件数近道も使わない。
    #[test]
    fn derive_marks_filter_columns_and_disables_row_skipping_shortcuts() {
        let schema = many_new_scalar_types_schema();
        let filter = crate::sql::parser::BoundAggregateFilter {
            metadata_filters: vec![declarative_filter::MetadataFilter::for_test(
                2,
                declarative_filter::FilterOp::BoolEquals(true),
            )],
            expr_filters: Vec::new(),
            expr_filter_programs: Vec::new(),
            or_filters: Vec::new(),
        };
        let items = vec![BoundAggregateItem {
            func: AggregateFunc::Count,
            input: AggregateInput::AllVisible,
            name: "result".to_string(),
            distinct: false,
            filter: Some(Box::new(filter.clone())),
        }];
        let referenced = ReferencedColumns::derive(&schema, &items, &[], &[], &[], &[]);
        assert!(referenced.scalar_mask()[2], "FILTER column must be decoded");
        assert!(!referenced.needs_embedding());
        assert_eq!(
            select_decode_tier(&referenced, false),
            DecodeTier::DimAndScalar
        );
        assert!(!count_star_only(&items));
        // 評価: 参照列が真の行だけを通し、NULL・偽は除外する。
        let vector = RowVector {
            dim: 0,
            values: None,
        };
        let mut scratch = Vec::new();
        let hit = [None, None, Some(row_codec::ScalarRef::Bool(true))];
        let miss = [None, None, Some(row_codec::ScalarRef::Bool(false))];
        let null = [None, None, None];
        assert!(item_filter_matches(&filter, 1, &vector, &hit, &mut scratch).unwrap());
        assert!(!item_filter_matches(&filter, 1, &vector, &miss, &mut scratch).unwrap());
        assert!(!item_filter_matches(&filter, 1, &vector, &null, &mut scratch).unwrap());
    }

    #[test]
    fn derive_and_select_decode_tier_count_embedding_on_new_type_schema_is_dim_and_scalar() {
        // `COUNT(<VECTOR 列>)`（次元のみ必要・embedding 本体は不要）は、新型列を
        // 多数持つスキーマでも従来どおり `DimAndScalar`。
        let schema = many_new_scalar_types_schema();
        let items = vec![BoundAggregateItem {
            func: AggregateFunc::Count,
            input: AggregateInput::VectorColumnPresence,
            name: "result".to_string(),
            distinct: false,
            filter: None,
        }];
        let referenced = ReferencedColumns::derive(&schema, &items, &[], &[], &[], &[]);
        assert!(!referenced.needs_embedding());
        assert_eq!(
            select_decode_tier(&referenced, false),
            DecodeTier::DimAndScalar
        );
    }

    /// 新型列を持つスキーマでの TABLE-12（キー側／ヘッダ側 tenant 不一致）が、
    /// `Fast`／`DimAndScalar` いずれの tier でも fail-closed（`XX000`）で
    /// 拒否されることを固定する（受入条件 2。`key_tenant_header_tenant_mismatch_
    /// is_rejected_fail_closed` の新型版）。
    #[test]
    fn key_tenant_header_tenant_mismatch_is_rejected_fail_closed_on_new_type_schema_fast_and_dim_and_scalar(
    ) {
        let path = unique_db_path("agg-table12-mismatch-new-types");
        let _guard = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        let schema = many_new_scalar_types_schema();
        storage.create_table(&schema).expect("create table");

        write_row_with_mismatched_key_tenant(
            &storage,
            "docs",
            "tenant-a",
            "tenant-b",
            1,
            &[1.0, 2.0, 3.0],
        );

        let ctx = PolicyContext::new("tenant-b").expect("valid tenant");
        use redb::ReadableDatabase;
        let read_txn = storage.db().begin_read().expect("begin_read");

        // Fast tier: COUNT(*)
        let bound_star = bound_single(AggregateFunc::Count, AggregateInput::AllVisible);
        let err = execute_aggregate_with_cache(
            &read_txn,
            &ctx,
            &schema,
            &bound_star,
            MAX_AGGREGATE_RESULT_BYTES,
            None,
            None,
            None,
        )
        .expect_err("Fast tier must reject key/header tenant mismatch");
        assert_eq!(err.wire_code(), "XX000");

        // DimAndScalar tier: COUNT(<UUID 列>)（新型列参照）
        let bound_uuid = bound_single(AggregateFunc::Count, AggregateInput::UuidColumn(1));
        let err = execute_aggregate_with_cache(
            &read_txn,
            &ctx,
            &schema,
            &bound_uuid,
            MAX_AGGREGATE_RESULT_BYTES,
            None,
            None,
            None,
        )
        .expect_err("DimAndScalar tier (new-type column) must reject key/header tenant mismatch");
        assert_eq!(err.wire_code(), "XX000");
    }

    /// `Fast` tier（`COUNT(*)`・新型列は非参照）でも、可視行の新型スカラー列
    /// メタデータが破損していれば fail-closed に拒否する（受入条件 2。
    /// `count_star_still_fails_closed_on_corrupted_metadata_with_no_scalar_
    /// reference` の新型版。REAL 列に NaN のビットパターンを直接書き込む）。
    #[test]
    fn count_star_still_fails_closed_on_corrupted_new_type_metadata_with_no_scalar_reference() {
        let path = unique_db_path("agg-metadata-corrupt-new-type-no-scalar-ref");
        let _guard = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        let schema = TableSchema::new(
            "docs",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(3), true),
                ColumnDef::new("score", ColumnType::Real, false),
            ],
        );
        storage.create_table(&schema).expect("create table");

        let mut metadata = row_codec::encode_scalar_columns(
            &schema,
            &[row_codec::Value::Null, row_codec::Value::Real(1.0)],
        )
        .expect("encode scalar columns");
        // presence タグはそのまま、REAL 値のバイト列だけを NaN へ書き換える
        // （末尾 4 バイトが REAL の値フィールド。`SCALAR_REAL_ENTRY_LEN` = 5 =
        // presence(1) + f32(4)）。
        let value_offset = metadata.len() - 4;
        metadata[value_offset..].copy_from_slice(&f32::NAN.to_le_bytes());

        let buf = crate::storage::encode_row(&RowInput {
            tenant_id: "tenant-a",
            visibility: Visibility::Public,
            embedding: &[1.0, 2.0, 3.0],
            metadata: &metadata,
        })
        .expect("encode row");
        write_row_raw(&storage, "docs", "tenant-a", 1, &buf);

        let ctx = PolicyContext::new("tenant-a").expect("valid tenant");
        use redb::ReadableDatabase;
        let read_txn = storage.db().begin_read().expect("begin_read");

        let bound_star = bound_single(AggregateFunc::Count, AggregateInput::AllVisible);
        let err = execute_aggregate_with_cache(
            &read_txn,
            &ctx,
            &schema,
            &bound_star,
            MAX_AGGREGATE_RESULT_BYTES,
            None,
            None,
            None,
        )
        .expect_err(
            "COUNT(*) must fail closed on corrupted REAL metadata even with no scalar column referenced",
        );
        assert_eq!(err.wire_code(), "XX000");
    }

    /// Issue #3211: 式を含まない入力の 1 段観測（`observe`）が、従来の 2 段経路
    /// （`eval_aggregate_input` → `observe_value`）と、`Ok`／`Err`（SQLSTATE・文言）・`finish`
    /// の結果・`text_len` まで一致することを、入力 × 関数 × 値の組で固定する。
    #[test]
    fn direct_observe_matches_two_stage_path() {
        use crate::numeric::Decimal;
        use crate::row_codec::ScalarRef as R;
        use AggregateFunc::{
            Avg, BoolAnd, BoolOr, Count, Max, Min, StddevPop, Sum, VarSamp, Variance,
        };
        let iv = crate::datetime::Interval {
            months: 1,
            days: 2,
            micros: 3,
        };
        let dec = |u: i128, sc: u8| Decimal::from_parts(u, sc).expect("decimal");
        let inputs = [
            AggregateInput::AllVisible,
            AggregateInput::VectorColumnPresence,
            AggregateInput::IdU64,
            AggregateInput::TextColumn(0),
            AggregateInput::IntegerColumn(0),
            AggregateInput::SmallIntColumn(0),
            AggregateInput::BigIntColumn(0),
            AggregateInput::RealColumn(0),
            AggregateInput::DoubleColumn(0),
            AggregateInput::NumericColumn {
                index: 0,
                precision: 10,
                scale: 2,
            },
            AggregateInput::DateColumn(0),
            AggregateInput::TimestampColumn(0),
            AggregateInput::TimeColumn(0),
            AggregateInput::IntervalColumn(0),
            AggregateInput::TimestampTzColumn(0),
            AggregateInput::BooleanColumn(0),
            AggregateInput::ByteaColumn(0),
            AggregateInput::UuidColumn(0),
            AggregateInput::ArrayColumn(0),
            AggregateInput::JsonColumn(0),
            // 範囲外の添字は NULL 扱い（従来どおり）。
            AggregateInput::IntegerColumn(9),
        ];
        let cells: Vec<Option<R<'static>>> = vec![
            None,
            Some(R::Text("b")),
            Some(R::Text("a")),
            Some(R::Integer(i32::MAX)),
            Some(R::Integer(-3)),
            Some(R::BigInt(i64::MAX)),
            Some(R::BigInt(7)),
            Some(R::Real(1.5)),
            Some(R::Double(-0.0)),
            Some(R::Double(f64::MAX)),
            Some(R::Numeric(dec(12345, 2))),
            Some(R::Numeric(dec(5, 0))),
            Some(R::Date(10)),
            Some(R::Timestamp(11)),
            Some(R::Time(12)),
            Some(R::TimestampTz(13)),
            Some(R::Interval(iv)),
            Some(R::Bool(true)),
            Some(R::Bool(false)),
        ];
        let funcs = [
            Count, Sum, Avg, Min, Max, BoolAnd, BoolOr, Variance, VarSamp, StddevPop,
        ];
        let mut combos = 0usize;
        for input in &inputs {
            for func in funcs {
                if Accumulator::new(func, input).is_err() {
                    continue;
                }
                for dim in [0u32, 3] {
                    let vector = RowVector { dim, values: None };
                    let mut fast = Accumulator::new(func, input).expect("new");
                    let mut slow = Accumulator::new(func, input).expect("new");
                    let mut scratch = Vec::new();
                    for (n, cell) in cells.iter().chain(cells.iter()).enumerate() {
                        let scanned = [*cell];
                        let id = u64::MAX - n as u64;
                        let a = fast.observe(input, id, &vector, &scanned, &mut scratch);
                        let b = eval_aggregate_input(input, id, &vector, &scanned, &mut scratch)
                            .and_then(|v| slow.observe_value(v));
                        assert_eq!(
                            format!("{a:?}"),
                            format!("{b:?}"),
                            "{func:?} {input:?} cell {cell:?}"
                        );
                        assert_eq!(fast.text_len(), slow.text_len());
                    }
                    let fa = format!("{:?}", fast.finish());
                    let fb = format!("{:?}", slow.finish());
                    assert_eq!(fa, fb, "{func:?} {input:?}");
                    combos += 1;
                }
            }
        }
        assert!(combos > 100, "combos={combos}");
    }
}
