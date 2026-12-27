//! `GROUP BY <列>[, <列>...]` 集計（TASK-167・SQL-14）の実行本体。キーは並べ替え可能な型の列と疑似列
//! `id`。[`crate::sql::aggregate::execute_aggregate`] が `BoundAggregate::group_by` を検出した場合のみ呼ぶ。
//!
//! 行の走査・RLS 適用順序（ヘッダのみで可視性判定 → 可視行のみ本体デコード → `WHERE` → 可視性の
//! 再検査 → 集計）は `aggregate.rs` の単一行経路と同一（security.md「テナント境界（P0）」）。
//! **不可視行のグループキーは結果に一切現れない**（他テナントにしか存在しない値からの存在推測を防ぐ。
//! RLS-7・RLS-8 の `GROUP BY` 版）。
//!
//! グループ数・グループキー文字列の累計バイト数・`MIN`/`MAX(<TEXT 列>)` 集計状態の累計バイト数は
//! [`MAX_GROUPS`]・[`MAX_GROUP_KEY_TOTAL_BYTES`]・[`MAX_TEXT_ACCUMULATOR_TOTAL_BYTES`] で頭打ちにし、
//! 超過は [`SqlSurfaceError::payload_too_large`]（`54000`）で fail-closed に拒否する（security.md
//! 「無制限リソース確保（DoS）」。`TEXT` は 1 件最大 4 MiB で、`GROUP BY` はグループ数倍になる）。
//!
//! 集計表は非 NULL グループ（`string_groups`）と NULL グループ（`null_group`）に分け（Issue #351）、
//! 借用キー（`&str`）で引くため既存グループへの累積は追加確保なし。新規グループのみ
//! [`check_new_group_budget`] の予算検査後にキーを所有化する。FINISH 段は非 NULL 昇順 → NULL 末尾。
//!
//! キー式（[`BoundGroupBy::key_exprs`]、Issue #1817・#1818）を含む文は全走査の `multi_groups` で集計し、
//! 可視性判定・`WHERE`・再検査を通った行に限って評価する（不可視行の評価エラーが他テナントの行の存在を
//! 漏らすため）。値は束縛時の型情報から [`group_key_expr_cell`] で `Cell` へ復元する。

use crate::catalog::{self, TableSchema};
use crate::declarative_filter;
use crate::policy::PolicyContext;
use crate::row_codec;
use crate::sql::aggregate::{
    accumulator_bug, storage_internal, try_clone_str, Accumulator, DecodeTier, ReferencedColumns,
    RowVector,
};
use crate::sql::allowlist::{SqlSurfaceError, MAX_GROUP_BY_COLUMNS};
use crate::sql::exec::{Cell, ColumnMeta, QueryResult, ResultRow};
use crate::sql::expr_program::StackValue;
use crate::sql::order_value::{
    compare_f64, compare_key_refs, compare_nullable, compare_order_key,
    expr_value_into_order_value, expr_value_to_key_ref, extract_order_value_ref,
    order_value_to_cell, scalar_key_ref_to_owned, NullPlacement, OrderValue, ScalarKeyRef,
};
use crate::sql::parser::{
    BoundAggregate, BoundGroupBy, BoundOrderTarget, OrderKind, OrderTarget, ProjectionColumn,
};
use crate::sql::udf_call::{self, BinOp, ExprValue};
use crate::storage;
use crate::storage::rowid::hit_id_for_response;
use redb::ReadableTable;
use std::borrow::Borrow;
use std::collections::BTreeMap;

/// `GROUP BY` が生成してよいグループ数の上限（無制限 `BTreeMap` 確保を避ける）。
///
/// `pub`（TASK-186・NOSQL-5）: `crates/wire-server/tests/nosql5_group_by.rs` が
/// この値ちょうど＋1 グループのフィクスチャを組み立てて上限超過（`54000`）を
/// 検証するために参照する（値・挙動そのものは不変）。
pub const MAX_GROUPS: usize = 10_000;

/// グループキー文字列（`Some` 側）が累計で保持してよいバイト数の上限。`TEXT` 列は
/// 1 件あたり最大 4 MiB を許容するため、[`MAX_GROUPS`] 件数だけでは有界にならない。
const MAX_GROUP_KEY_TOTAL_BYTES: usize = 16 * 1024 * 1024;

/// クエリ全体で `MIN`/`MAX(<TEXT 列>)` 集計項目（`Accumulator::TextMin`/`TextMax`）が
/// 保持してよい文字列の累計バイト数の上限。`TEXT` 列は 1 件あたり最大 4 MiB を
/// 許容し、`GROUP BY` は最大 [`MAX_GROUPS`] グループ×集計項目数だけ独立した
/// アキュムレータを保持しうるため、件数上限だけでは有界にならない
/// （[`MAX_GROUP_KEY_TOTAL_BYTES`] と同じ予算規模を採用）。
const MAX_TEXT_ACCUMULATOR_TOTAL_BYTES: usize = 16 * 1024 * 1024;

/// [`accumulate_row`] が TEXT 集計容量超過を報告する際の固定 detail 文言。索引経路（[`observe_group_enumeration`]・
/// [`observe_candidate_slots_grouped`]）がこの文言かどうかで
/// 「全走査へフォールバックすべき容量超過」（索引の走査順に依存する一時的な
/// 超過）と、それ以外の `SqlSurfaceError`（走査順に依存しない即時失敗）とを
/// 区別するために使う（[`is_text_accumulator_budget_error`] 参照）。
const TEXT_BUDGET_EXCEEDED_DETAIL: &str =
    "GROUP BY TEXT aggregate state exceeds the allowed total size";
/// 同上。`checked_add` のオーバーフロー（実運用では到達しないが `usize` 境界を
/// 明示的に扱うための防御）側の detail 文言。
const TEXT_BUDGET_ACCOUNTING_OVERFLOW_DETAIL: &str =
    "GROUP BY TEXT aggregate size accounting overflowed";
/// [`ResultBudget`]（[`accumulate_row`]・[`check_new_group_budget`] から呼ばれる）が、グループ数に
/// 比例する固定分・グループキー累計バイト数（[`MAX_GROUP_KEY_TOTAL_BYTES`]）・TEXT 集計状態累計バイト数
/// （[`MAX_TEXT_ACCUMULATOR_TOTAL_BYTES`]）の合算を、呼び出し元が指定する結果バイト予算
/// （`execute_grouped_aggregate` の `max_result_bytes`。通常は大きな既定値、
/// `sql::cursor::CursorStatement::Declare` の内側実行だけが
/// `sql::cursor::MAX_CURSOR_BYTES_PER_SESSION`＝16 MiB）で頭打ちにする際の detail 文言。
/// 前二者は各 16 MiB まで許容され合計は最大 32 MiB に達しうるため、`CursorRegistry::declare` が想定する
/// 16 MiB のカーソル容量制限にはならない。[`TEXT_BUDGET_EXCEEDED_DETAIL`] と同じく `MIN`/`MAX(TEXT)` の
/// 縮小方向更新を含むため走査順に依存する一時的な超過がありうる
/// （[`is_text_accumulator_budget_error`] のドキュメント参照）。
const RESULT_BUDGET_EXCEEDED_DETAIL: &str = "GROUP BY result exceeds capacity";
/// [`ResultBudget`] の超過を新規グループ追加時（[`check_new_group_budget`]）に
/// 検出した場合の detail 文言。[`RESULT_BUDGET_EXCEEDED_DETAIL`] と異なり
/// [`is_text_accumulator_budget_error`] の対象に**含めない**（索引経路から全走査への
/// フォールバックを起こさず、どの経路でも同一の即時失敗 `54000` とする）。
///
/// 根拠: グループ追加時の見積りのうちグループ数・キー累計は単調増加で処理順序に依存しない。
/// `TEXT` 集計状態累計は処理順序に依存しうるが、`TEXT` の `MIN`/`MAX` を含むクエリは列挙形を使わず
/// （`execute_grouped_aggregate` の `text_min_max_blocks_enumeration`）、候補走査形は全走査と同一の
/// 物理行順で処理するため、いずれの索引経路で超過しても全走査で同じ時点に超過する。フォールバックしても
/// 結果は変わらず全表走査の無駄になるだけ。
const RESULT_BUDGET_GROUPS_EXCEEDED_DETAIL: &str =
    "GROUP BY groups exceed the allowed result capacity";

/// 生成中の結果 1 行（1 グループ）あたりの固定オーバーヘッド見積り（`id`・`score`
/// 相当）。`sql::cursor::estimate_row_value_bytes` と同じ見積り規約（DoS 対策の概算で
/// あり厳密なメモリ使用量ではない）。
const RESULT_ROW_FIXED_BYTES: usize = 16;
/// 結果セル 1 個あたりの固定見積り（非 `TEXT` の集計値〔整数・浮動小数・日時等〕の
/// 8 バイト、`TEXT` セルの長さ以外の固定分 8 バイト。`sql::cursor::
/// estimate_cell_value_bytes` と同じ規約）。
const RESULT_CELL_FIXED_BYTES: usize = 8;

/// 共有予算下で、グループの集計項目 1 つが箱に持つ状態の固定分の見積り。
pub(crate) const GROUP_STATE_BOX_BYTES: usize = 256;

/// 生成中の `GROUP BY` 結果全体に対する結果バイト予算（`execute_grouped_aggregate`
/// の `max_result_bytes`）の判定器。
///
/// 見積りは「グループ数 × 1 グループあたりの固定分（行オーバーヘッド＋グループキーセル・全集計セルの
/// 固定分）」＋グループキー累計バイト数＋`TEXT` 集計状態累計バイト数。非 `TEXT` の集計値もグループ数に
/// 比例する固定分として含める。判定は新規グループ追加時（[`check_new_group_budget`]）と `TEXT` 集計状態の
/// 増加時（[`accumulate_row`]）の双方で行い、どちらの順で増えても生成途中で打ち切る（既存グループへの
/// 非 `TEXT` 集計値の更新は固定サイズのため見積りを変えない）。通常の（カーソル非経由の）呼び出しは
/// 十分大きい予算（`sql::aggregate::MAX_AGGREGATE_RESULT_BYTES`）を渡す。
#[derive(Debug, Clone, Copy)]
struct ResultBudget {
    max_result_bytes: usize,
    per_group_bytes: usize,
    /// グループ数の上限（Issue #1550。既定は [`MAX_GROUPS`]。起動時設定で下げられる）。
    max_groups: usize,
    /// 結果行数上限の早期中断閾値 `offset + cap`（Issue #1797。`result_cap` が `Some` かつ
    /// HAVING なしのときだけ `Some`。HAVING はグループ確定後に評価するため早期確定できない）。
    max_result_groups: Option<usize>,
    /// 共有バイト予算下か。集計状態を持ったまま作る出力セルの複製も予算へ数える。
    charge_copies: bool,
}

impl ResultBudget {
    /// `bound` の結果形状（投影列数・集計項目数・`GROUP BY` キー列数）から
    /// 1 グループあたりの固定分を求める。メモリ上はグループキー
    /// `key_count`（SQL-25 (d) で複数列に一般化）個＋集計項目ごとの
    /// アキュムレータを保持し、結果は投影列数ぶんのセルになるため、両者の
    /// 大きい方で見積もる（`key_count == 1` では従来と同じ見積り値になる）。
    fn new(
        bound: &BoundAggregate,
        max_result_bytes: usize,
        max_groups: usize,
    ) -> Result<Self, SqlSurfaceError> {
        let key_count = bound.group_by.as_ref().map(|g| g.keys.len()).unwrap_or(1);
        let cells = bound
            .projection
            .len()
            .max(bound.items.len().saturating_add(key_count));
        let per_group_bytes = cells
            .checked_mul(RESULT_CELL_FIXED_BYTES)
            .and_then(|b| b.checked_add(RESULT_ROW_FIXED_BYTES))
            .ok_or_else(|| {
                SqlSurfaceError::payload_too_large(TEXT_BUDGET_ACCOUNTING_OVERFLOW_DETAIL)
            })?;
        let max_result_groups = match bound.group_by.as_ref() {
            Some(g)
                if g.having.is_empty()
                    && g.having_exprs.is_empty()
                    && g.distinct_prefix.is_none() =>
            {
                crate::sql::scan::early_stop_threshold(g.result_cap, g.offset)?
            }
            _ => None,
        };
        Ok(Self {
            max_result_bytes,
            per_group_bytes,
            max_groups,
            max_result_groups,
            charge_copies: false,
        })
    }

    /// `group_count` グループ・キー累計 `total_key_bytes`・`TEXT` 集計状態累計
    /// `total_text_bytes` の生成中結果が予算内かを判定する（超過は `detail` を
    /// 持つ `54000`。`TEXT` 増加時は [`RESULT_BUDGET_EXCEEDED_DETAIL`]、新規グループ
    /// 追加時は [`RESULT_BUDGET_GROUPS_EXCEEDED_DETAIL`]）。
    fn check(
        &self,
        group_count: usize,
        total_key_bytes: usize,
        total_text_bytes: usize,
        detail: &'static str,
    ) -> Result<(), SqlSurfaceError> {
        let estimated = group_count
            .checked_mul(self.per_group_bytes)
            .and_then(|b| b.checked_add(total_key_bytes))
            .and_then(|b| b.checked_add(total_text_bytes))
            .ok_or_else(|| {
                SqlSurfaceError::payload_too_large(TEXT_BUDGET_ACCOUNTING_OVERFLOW_DETAIL)
            })?;
        if estimated > self.max_result_bytes {
            return Err(SqlSurfaceError::payload_too_large(detail));
        }
        Ok(())
    }
}

/// `err` が [`accumulate_row`] の TEXT 集計
/// 容量超過（[`TEXT_BUDGET_EXCEEDED_DETAIL`]／[`TEXT_BUDGET_ACCOUNTING_OVERFLOW_DETAIL`]）
/// かどうかを判定する。
///
/// `GROUP BY` を `ScalarIndex` 経由で処理する索引経路（列挙形・候補走査形）は
/// キー順・候補の索引内順序で行を処理するため、全走査（`user_rows/{table}` の
/// 物理行順）と処理順序が異なる。`MIN`/`MAX(TEXT)` の縮小方向更新
/// （[`accumulate_row`] の `before`/`after` 比較）を含む累計バイト数は
/// 非単調（増加も減少もありうる）であり、その一時的な最大値は処理順序に
/// 依存する。そのため、全走査なら成功するクエリが索引経路の処理順序では
/// 一時的に予算を超過し `54000` として失敗しうる——索引選択によってクエリの
/// 成否が変わってはならない（AGENTS.md「公開 API・エラー契約の互換性」）ため、
/// 索引経路の呼び出し元はこの超過を検出したら索引経路の結果を破棄し、全走査
/// （処理順序に依存しない基準実装）へフォールバックする（[`execute_grouped_aggregate`]
/// 参照）。
///
/// 一方、[`check_new_group_budget`] が管理するグループ数・キーバイト数の予算は
/// 加算のみで減算されない（単調増加）ため、その一時的な最大値は最終合計以下に
/// 抑えられ処理順序に依存しない。したがって当該予算超過はこの判定の対象に含めず、
/// 索引経路・全走査のいずれでも同一の即時失敗として扱ってよい。
fn is_text_accumulator_budget_error(err: &SqlSurfaceError) -> bool {
    matches!(
        err,
        SqlSurfaceError::PayloadTooLarge { detail }
            if detail == TEXT_BUDGET_EXCEEDED_DETAIL
                || detail == TEXT_BUDGET_ACCOUNTING_OVERFLOW_DETAIL
                || detail == RESULT_BUDGET_EXCEEDED_DETAIL
    )
}

/// [`observe_candidate_slots_grouped`] 内部
/// （候補走査形。索引の候補順に依存する処理順序を持つ）専用のエラー型。
/// [`is_text_accumulator_budget_error`] による TEXT 集計容量超過とそれ以外の
/// `SqlSurfaceError` を、`?` 演算子で自然に伝播させつつ区別する
/// （[`From<SqlSurfaceError>`] で自動変換されるため、内部実装は既存どおり `?`
/// を使うだけでよい）。
enum GroupAccumulateError {
    /// キー順・候補順に依存する一時的な TEXT 集計容量超過（[`observe_group_enumeration`]
    /// の同名ドキュメント参照）。呼び出し元は索引経路の途中結果を破棄し全走査へ
    /// フォールバックする。
    TextBudgetExceeded,
    /// それ以外の `SqlSurfaceError`（走査順に依存しない即時失敗）。そのまま伝播する。
    Other(SqlSurfaceError),
}

impl From<SqlSurfaceError> for GroupAccumulateError {
    fn from(err: SqlSurfaceError) -> Self {
        if is_text_accumulator_budget_error(&err) {
            GroupAccumulateError::TextBudgetExceeded
        } else {
            GroupAccumulateError::Other(err)
        }
    }
}

/// グループキー（`GROUP BY` 対象列の組の値。SQL-25 (d) で単一列から複数列
/// タプルへ、Issue #1185 で `TEXT` 限定から並べ替え可能な型・疑似列 `id` へ一般化
/// した）。各成分の `None` は NULL 値のグループ（NULL は 1 つのグループへまとめる。
/// PostgreSQL 互換）。`Ord` は成分ごとの辞書式比較で、各成分は `Some` 同士なら
/// [`compare_key_refs`]（`sql::scan` のスカラー `ORDER BY` と共有する型別比較規約。
/// `TEXT` はバイト順・浮動小数点の NaN／±0 は等価扱い）、`Some` は常に `None` より
/// 小さい（NULL は末尾。`ORDER BY` 未指定時の既定の昇順ソート・表示順を決定的に
/// する）。派生 `Ord`（`Option` は `None` が先頭）とは逆順になるため手動実装する
/// （派生のままだと `ORDER BY` 未指定時に `NULL` グループが先頭に来て `LIMIT` が先頭の非 `NULL`
/// グループを取りこぼす）。
#[derive(Debug, Clone)]
struct GroupKey(Vec<Option<OrderValue>>);

/// [`GroupKey`]（所有）と、行走査ループが構築する借用成分列
/// （[`BorrowedGroupKey`]）を同一の比較規約で扱うためのビュー。`GroupKey::cmp`・
/// [`cmp_group_key_views`] は本トレイトの同じ実装へ委譲するため両者の順序は
/// 構造的に一致する（`Borrow` の契約である「借用後も `Ord` が変わらない」を
/// 保証する）。
///
/// 単一列経路（`string_groups: BTreeMap<String, _>`。`String: Borrow<str>`）と同様に、
/// 複数列経路でも `multi_groups: BTreeMap<GroupKey, _>` を借用キーで先に検索できるようにする
/// （[`Borrow<dyn GroupKeyView>`] impl 参照）。これにより
/// 既存グループへの累積行では成分の所有化（[`scalar_key_ref_to_owned`]）が発生せず、
/// 新規グループが確定した行のみ [`check_new_group_budget`] の予算検査を経てから
/// キーを 1 回所有化する。
trait GroupKeyView {
    /// キーの成分数（`GROUP BY` 対象列数）。
    fn len(&self) -> usize;
    /// `i` 番目の成分（`None` は NULL 値のグループ）。範囲外は NULL 相当。
    fn component(&self, i: usize) -> Option<ScalarKeyRef<'_>>;
}

impl GroupKeyView for GroupKey {
    fn len(&self) -> usize {
        self.0.len()
    }
    fn component(&self, i: usize) -> Option<ScalarKeyRef<'_>> {
        self.0
            .get(i)
            .and_then(|c| c.as_ref())
            .map(OrderValue::as_key_ref)
    }
}

/// 行走査ループが構築する借用成分列（`Bytes` 成分は `scanned` から借用した
/// `&[u8]`）。所有化前に [`GroupKeyView`] 経由で既存グループを検索するための
/// 一時ビュー。
struct BorrowedGroupKey<'a>(&'a [Option<ScalarKeyRef<'a>>]);

impl GroupKeyView for BorrowedGroupKey<'_> {
    fn len(&self) -> usize {
        self.0.len()
    }
    fn component(&self, i: usize) -> Option<ScalarKeyRef<'_>> {
        self.0.get(i).copied().flatten()
    }
}

/// [`GroupKeyView`] 実装同士の辞書式比較（成分ごとに `Some` は常に `None` より
/// 小さい＝NULL は末尾）。所有 [`GroupKey`] 同士の比較（`Ord`）・所有と借用の
/// 比較（`BTreeMap` 探索、`Borrow<dyn GroupKeyView>` 経由）の両方がこの 1 つの
/// 実装に委譲するため、順序が食い違うことはない。
fn cmp_group_key_views(a: &dyn GroupKeyView, b: &dyn GroupKeyView) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let len = a.len().min(b.len());
    for i in 0..len {
        let component_order = match (a.component(i), b.component(i)) {
            (Some(x), Some(y)) => compare_key_refs(&x, &y),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        };
        if component_order != Ordering::Equal {
            return component_order;
        }
    }
    // 成分数は同一クエリ内では常に揃う（`bound.group_by.keys` の宣言列数で
    // 固定されるため）。念のため長さの違いも決定的に扱う。
    a.len().cmp(&b.len())
}

impl PartialEq for dyn GroupKeyView + '_ {
    fn eq(&self, other: &Self) -> bool {
        cmp_group_key_views(self, other) == std::cmp::Ordering::Equal
    }
}

impl Eq for dyn GroupKeyView + '_ {}

impl PartialOrd for dyn GroupKeyView + '_ {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for dyn GroupKeyView + '_ {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        cmp_group_key_views(self, other)
    }
}

/// `BTreeMap<GroupKey, _>::get_mut` を所有化前の借用キー（[`BorrowedGroupKey`]）
/// で呼ぶための `Borrow` 実装。`&self` の生存期間のまま `&dyn GroupKeyView` を
/// 返すだけで新たな確保は発生しない。
impl<'a> Borrow<dyn GroupKeyView + 'a> for GroupKey {
    fn borrow(&self) -> &(dyn GroupKeyView + 'a) {
        self
    }
}

impl PartialEq for GroupKey {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}

impl Eq for GroupKey {}

impl PartialOrd for GroupKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for GroupKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        cmp_group_key_views(self, other)
    }
}

/// 単一 `TEXT` キー経路（`string_groups`／`null_group`・索引経路）を使う
/// `GROUP BY` かどうかを判定し、その場合のキー列添字を返す（Issue #1185）。
/// 単一キーかつ `TEXT` 列のときのみ `Some`。それ以外（複数キー・非 `TEXT` キー・
/// 疑似列 `id`）は型付きグループキーの全走査（`multi_groups`）へ回す。
/// `sql::aggregate::classify_aggregate_access`（EXPLAIN の静的判定）も本関数を
/// 単一の情報源として共有し、実行経路との食い違い（D5 矛盾出力）を防ぐ。
/// キーの実効照合がバイト列順でない場合も `None`（索引の `column_groups` はバイト列順の
/// 辞書で供給し、集計表 `string_groups` もバイト列順で並べ直すため、汎用経路へ縮退させる。
/// TABLE-28・Issue #1610。ICU 順の辞書を持つ列は `column_groups` 自体が `None` を返す。
/// ICU キーの列挙形は集計表側の照合対応が要るため #2191 の対象外）。
pub(crate) fn single_text_key_column(group_by: &crate::sql::parser::BoundGroupBy) -> Option<usize> {
    // Issue #1822・SQL-59: グルーピングセット（`ROLLUP(lang)` のように単一 `TEXT` キーでも）は
    // セットごとの集計表（`set_groups`）で全走査するため、索引の列挙形・候補走査形へ流さない。
    // EXPLAIN の静的判定も本関数を共有するので、全走査として一致する。
    if group_by.grouping_sets.is_some() {
        return None;
    }
    match group_by.keys.as_slice() {
        [key] if key.kind == OrderKind::Bytes && key.collation.is_byte_order() => {
            match key.target {
                BoundOrderTarget::Column(index) => Some(index),
                BoundOrderTarget::Id | BoundOrderTarget::Expr(_) => None,
            }
        }
        _ => None,
    }
}

/// グループキー 1 成分の予算計上バイト数（[`check_new_group_budget`] の `key_len`
/// 用）。`TEXT` は実バイト数、それ以外は固定見積り（[`RESULT_CELL_FIXED_BYTES`]）。
/// NULL は 0。
fn key_component_budget_bytes(value: Option<&ScalarKeyRef<'_>>) -> usize {
    match value {
        None => 0,
        Some(ScalarKeyRef::Bytes(b) | ScalarKeyRef::Collated { text: b, .. }) => b.len(),
        Some(_) => RESULT_CELL_FIXED_BYTES,
    }
}

/// 起動時設定の `GROUP BY` 列数上限（Issue #1550）を超える場合に `54000` で拒否する。
/// 走査・アロケーションより前に呼ぶ（データに依存しない判定）。ハード上限（
/// [`MAX_GROUP_BY_COLUMNS`]）は構文段・束縛段・固定長スタック配列で別途維持される。
fn check_configured_column_count(
    key_count: usize,
    group_limits: crate::group_by_limits::GroupByLimits,
) -> Result<(), SqlSurfaceError> {
    let max = group_limits.max_group_by_columns();
    if key_count > max {
        return Err(SqlSurfaceError::payload_too_large(format!(
            "GROUP BY column count {key_count} exceeds limit {max}"
        )));
    }
    Ok(())
}

/// グループ表への新規グループキー追加前に有界性を検査する（[`MAX_GROUPS`]・
/// [`MAX_GROUP_KEY_TOTAL_BYTES`]）。呼び出し元が「このキーは表に存在しない」ことを
/// 確認済みの場合にのみ呼ぶ（既存キーの更新では追加コストが発生しないため呼ばない）。
/// 成功時は `total_key_bytes` へ今回のキー分のバイト数を加算する。加えて、追加後の
/// グループ数・キー累計と現時点の `TEXT` 集計状態累計で生成中の結果全体を
/// [`ResultBudget`] と照合する。
///
/// `key_len` はグループキーのバイト数（NULL グループは 0）。Issue #351 で行走査
/// ループが借用キー（`&str`）主体に変わったため、所有 `String`/`Option<String>`
/// ではなくバイト数のみを引数に取る（予算検査の時点ではまだキーを所有化しない）。
fn check_new_group_budget(
    current_group_count: usize,
    total_key_bytes: &mut usize,
    key_len: usize,
    total_text_accumulator_bytes: usize,
    budget: &ResultBudget,
) -> Result<(), SqlSurfaceError> {
    // Issue #1797・SQL-34: `cap + 1` 件目のグループ（OFFSET 適用後）が確定した時点で中断する。
    if matches!(budget.max_result_groups, Some(m) if current_group_count >= m) {
        return Err(crate::sql::scan::row_limit_exceeded());
    }
    if current_group_count >= budget.max_groups {
        return Err(SqlSurfaceError::payload_too_large(
            "GROUP BY result exceeds the allowed number of groups",
        ));
    }
    let next = total_key_bytes.checked_add(key_len).ok_or_else(|| {
        SqlSurfaceError::payload_too_large("GROUP BY key size accounting overflowed")
    })?;
    if next > MAX_GROUP_KEY_TOTAL_BYTES {
        return Err(SqlSurfaceError::payload_too_large(
            "GROUP BY key values exceed the allowed total size",
        ));
    }
    let next_group_count = current_group_count.checked_add(1).ok_or_else(|| {
        SqlSurfaceError::payload_too_large("GROUP BY group count accounting overflowed")
    })?;
    budget.check(
        next_group_count,
        next,
        total_text_accumulator_bytes,
        RESULT_BUDGET_GROUPS_EXCEEDED_DETAIL,
    )?;
    *total_key_bytes = next;
    Ok(())
}

/// 新規グループ 1 件分のアキュムレータ列を確保する（`bound.items` の項目ごとに
/// [`Accumulator::new`]）。既存グループへの累積では呼ばない（グループ発生行のみ
/// のコストに留める。Issue #351）。
fn new_accumulators(
    items: &[crate::sql::parser::BoundAggregateItem],
) -> Result<Vec<Accumulator>, SqlSurfaceError> {
    let mut accs = Vec::new();
    accs.try_reserve_exact(items.len()).map_err(|_| {
        SqlSurfaceError::payload_too_large(
            "aggregate accumulator allocation exceeds available memory",
        )
    })?;
    for item in items {
        accs.push(Accumulator::for_item(item)?);
    }
    Ok(accs)
}

/// 1 行分の値を、対象グループのアキュムレータ列へ反映する（`observe`）と同時に
/// `MIN`/`MAX(<TEXT 列>)` の累計バイト数予算（[`MAX_TEXT_ACCUMULATOR_TOTAL_BYTES`]）
/// を更新する。既存グループ・新規グループどちらの行からも呼ばれる共通 helper
/// （Issue #351 で行ループから抽出。before/after 比較による加算・減算ロジックは
/// 抽出前と完全に同一）。`vector` は呼び出し元が `tier`（[`DecodeTier`]）に応じて
/// 組み立てた行 1 件分の `VECTOR` 列ビュー（Issue #350。embedding 未デコード時は
/// `values: None`）。`expr_scratch` は [`Accumulator::observe`] が内部で
/// `ExprProgram::eval` を呼ぶ際の明示スタック（Issue #353。行に依存する借用を
/// 保持しないため、呼び出し元が行ループの外で 1 回だけ確保したバッファを
/// 使い回せる。`aggregate.rs::execute_aggregate` と同じ方針）。
#[allow(clippy::too_many_arguments)]
fn accumulate_row(
    accs: &mut [Accumulator],
    items: &[crate::sql::parser::BoundAggregateItem],
    id: u64,
    vector: &RowVector<'_>,
    scanned: &[Option<row_codec::ScalarRef<'_>>],
    total_text_accumulator_bytes: &mut usize,
    // 呼び出し時点のグループ数（この行が属するグループを含む。新規グループはまだ表へ挿入して
    // いなくても数に含める）とグループキー累計バイト数（いずれも読み取り専用。本関数は
    // グループ・キーを追加しない）。`TEXT` 集計状態の増加時に生成中の結果全体を [`ResultBudget`] と
    // 照合するために使う。
    group_count: usize,
    total_key_bytes: usize,
    budget: &ResultBudget,
    expr_scratch: &mut Vec<StackValue>,
    // SQL-25 (c)・TASK-209: `COUNT(DISTINCT)` の中間状態はクエリ全体
    // （全グループ・全項目の合計）で 1 つ。呼び出し元
    // （`execute_grouped_aggregate` の直接呼び出し・`observe_group_slots`・
    // `observe_candidate_slots_grouped_inner` のいずれも同一インスタンスを
    // 使い回す）。
    distinct_budget: &mut crate::sql::distinct::DistinctBudget,
) -> Result<(), SqlSurfaceError> {
    for (accumulator, item) in accs.iter_mut().zip(items) {
        // `MIN`/`MAX(<TEXT 列>)` は 1 グループ・1 項目あたり高々 1 本の
        // `String` を保持するが、`GROUP BY` はグループ数倍に増えるため
        // クエリ全体の累計バイト数を予算管理する（before/after 比較で、
        // 増加方向は加算・縮小方向〔より短い極値への更新〕は減算し、
        // 実際の保持量を正確に反映する）。
        // SQL-57・Issue #1806: `FILTER (WHERE ...)` が偽・NULL の行はこの項目に入れない
        // （評価は `sql::aggregate::item_filter_matches` の 1 箇所）。
        if let Some(filter) = &item.filter {
            if !crate::sql::aggregate::item_filter_matches(
                filter,
                id,
                vector,
                scanned,
                expr_scratch,
            )? {
                continue;
            }
        }
        // Issue #1488: `COUNT(DISTINCT)` は専用経路で観測し、新規キー確定時に
        // `distinct_budget` へその場で計上する（状態は集合のみで TEXT 予算の対象外）。
        if accumulator.uses_distinct_path() {
            accumulator.observe_distinct(
                &item.input,
                id,
                vector,
                scanned,
                expr_scratch,
                distinct_budget,
            )?;
            continue;
        }
        let before = accumulator.text_len();
        let (distinct_entries_before, distinct_bytes_before) = accumulator.distinct_footprint();
        accumulator.observe(&item.input, id, vector, scanned, expr_scratch)?;
        let after = accumulator.text_len();
        let (distinct_entries_after, distinct_bytes_after) = accumulator.distinct_footprint();
        if distinct_entries_after > distinct_entries_before {
            let delta = distinct_bytes_after
                .checked_sub(distinct_bytes_before)
                .ok_or_else(|| {
                    accumulator_bug("COUNT(DISTINCT) footprint bytes decreased unexpectedly")
                })?;
            distinct_budget.charge(delta)?;
        }
        if after > before {
            let delta = after - before;
            *total_text_accumulator_bytes = total_text_accumulator_bytes
                .checked_add(delta)
                .ok_or_else(|| {
                    SqlSurfaceError::payload_too_large(TEXT_BUDGET_ACCOUNTING_OVERFLOW_DETAIL)
                })?;
            if *total_text_accumulator_bytes > MAX_TEXT_ACCUMULATOR_TOTAL_BYTES {
                return Err(SqlSurfaceError::payload_too_large(
                    TEXT_BUDGET_EXCEEDED_DETAIL,
                ));
            }
            // グループキー累計・TEXT 集計状態累計はそれぞれ独立に [`MAX_GROUP_KEY_TOTAL_BYTES`]・
            // [`MAX_TEXT_ACCUMULATOR_TOTAL_BYTES`]（各 16 MiB）で頭打ちになるのみで、合計（＋グループ数に
            // 比例する非 TEXT 集計値の固定分）はそれを超えうる。生成中の結果全体を呼び出し元が指定する
            // 予算（[`ResultBudget`]）で追加検査し、`sql::cursor::CursorStatement::Declare` の内側実行では
            // `CursorRegistry::declare` の 16 MiB 判定に到達する前に生成中の段階で打ち切る
            // （新規グループ追加時の判定は [`check_new_group_budget`] が担う）。
            budget.check(
                group_count,
                total_key_bytes,
                *total_text_accumulator_bytes,
                RESULT_BUDGET_EXCEEDED_DETAIL,
            )?;
        } else if after < before {
            // MIN/MAX(TEXT) の極値がより短い文字列へ更新された縮小方向。
            // 実際の保持量を正確に反映するため減算する（`checked_sub` の
            // 失敗＝内部不整合は `XX000` の accumulator_bug へ落とし、
            // fail-open にはしない）。減算しないと過去の増加量が
            // 累積し続け、実保持量が予算内でも正常なクエリを
            // 誤って 54000 で拒否してしまう。
            let delta = before - after;
            *total_text_accumulator_bytes = total_text_accumulator_bytes
                .checked_sub(delta)
                .ok_or_else(|| {
                    accumulator_bug("GROUP BY TEXT aggregate size accounting underflowed")
                })?;
        }
    }
    Ok(())
}

/// Issue #475: `WHERE` なしの `GROUP BY` を、`ScalarIndex` が保持する値グループ
/// （[`crate::sql::scalar_index::ScalarIndex::column_groups`]）へそのまま写像
/// する（列挙形）。`WHERE` が無いため候補の再検証は不要——`ScalarIndex::build`
/// は当該列の可視行が持つ非 `NULL` 値を**すべて**索引化する契約（同モジュール
/// ドキュメント参照）であり、一部の値だけを取りこぼして索引を返すことはない。
/// `Ok(false)` は列挙形が使えない（`GROUP BY` キー列が `TEXT` でない・未索引・
/// NULL 補完不能）ことを示し、呼び出し元は全走査へフォールバックする。
/// `MAX_GROUPS`／`MAX_GROUP_KEY_TOTAL_BYTES` の予算超過は（全走査と同じく）
/// `Err`（`54000`）として伝播する——索引が使えたかどうかに関わらずクエリの
/// 容量契約は変えない。ただし `MAX_TEXT_ACCUMULATOR_TOTAL_BYTES` の超過
/// （[`is_text_accumulator_budget_error`]）に限っては、キー順の列挙が全走査の
/// 物理行順と異なる一時的な超過を誤検出しうるため `Err` を伝播せず、
/// 索引経路の途中結果を破棄して `Ok(false)`（全走査へフォールバック）を返す。
#[allow(clippy::too_many_arguments)]
fn observe_group_enumeration(
    snapshot: &crate::sql::arena_cache::SqlArenaSnapshot,
    index: &crate::sql::scalar_index::ScalarIndex,
    schema: &TableSchema,
    bound: &BoundAggregate,
    referenced: &ReferencedColumns,
    group_by: &crate::sql::parser::BoundGroupBy,
    string_groups: &mut BTreeMap<String, Vec<Accumulator>>,
    null_group: &mut Option<Vec<Accumulator>>,
    total_key_bytes: &mut usize,
    total_text_accumulator_bytes: &mut usize,
    budget: &ResultBudget,
    distinct_budget: &mut crate::sql::distinct::DistinctBudget,
) -> Result<bool, SqlSurfaceError> {
    // 列挙形（[`observe_group_enumeration`]）は単一 `TEXT` キー専用（呼び出し元
    // `execute_grouped_aggregate` が [`single_text_key_column`] が `Some` の場合のみ
    // 呼ぶ。複数キー・非 `TEXT` キーは全走査に一本化する。§計画 3.5）。
    let column_index = single_text_key_column(group_by)
        .ok_or_else(|| accumulator_bug("single-key GROUP BY path called without a TEXT key"))?;
    let Some(groups) = index.column_groups(column_index) else {
        return Ok(false);
    };
    let Some(null_slots) = index.slots_without_value(column_index) else {
        return Ok(false);
    };

    // Issue #660 系（索引経路の残存コスト削減）: 集計項目がすべて `COUNT(*)` のとき、
    // 列挙形の各グループの結果は「そのグループに属する可視行の件数」だけで
    // 確定し行の内容を参照しない。`ScalarIndex::column_groups`／
    // `slots_without_value` は当該列の可視行を漏れなく値グループ／NULL 群へ
    // 分割する契約（`sql::scalar_index` モジュールドキュメント・本関数冒頭の
    // 説明参照）であり、かつ本経路は `WHERE` なし（列挙形の前提）・索引↔
    // スナップショット同一性ガード通過済みのため、スロット列の長さがそのまま
    // グループ件数になる（`sql::aggregate::count_star_only` の不変条件 1〜3）。
    // この場合だけ `observe_group_slots`（全スロットの
    // `scan_scalar_columns_masked`）を丸ごと省く。
    let count_star_only = crate::sql::aggregate::count_star_only(&bound.items);

    // `groups`（索引本体への借用イテレータ）はループの間ずっと `index` を借用
    // したままにし、キー・スロットいずれも `check_new_group_budget` の容量検査
    // を通過した分だけ所有データへ複製する（fail-closed 契約。容量超過時は
    // 索引全体を無条件で `to_string`/`to_vec` する既存の infallible な複製を
    // 避け、容量検査より前に確保が起きないようにする）。スロット列
    // （`&[u32]`）は借用のまま [`observe_group_slots`] へ渡せるため複製不要。
    // スロット単位の確認は列挙全体で 1 つの RowCheck を共有する（グループごとに作ると即時評価が増える）。
    let mut row_check = crate::interrupt::RowCheck::new();
    for (value, slots) in groups {
        // Issue #1952: 協調的中断の確認点（索引経路のグループ値ごと。`with_visible_row` を通らない
        // commit 前の読み取り経路）。
        crate::interrupt::check()?;
        let current_group_count = string_groups.len() + usize::from(null_group.is_some());
        check_new_group_budget(
            current_group_count,
            total_key_bytes,
            value.len(),
            *total_text_accumulator_bytes,
            budget,
        )?;
        let mut accs = new_accumulators(&bound.items)?;
        if count_star_only {
            observe_group_count_only(slots, &mut accs)?;
            string_groups.insert(try_clone_str(value)?, accs);
            continue;
        }
        match observe_group_slots(
            &mut row_check,
            snapshot,
            slots,
            schema,
            bound,
            referenced,
            &mut accs,
            total_text_accumulator_bytes,
            current_group_count.saturating_add(1),
            *total_key_bytes,
            budget,
            distinct_budget,
        ) {
            Ok(()) => {}
            Err(err) if is_text_accumulator_budget_error(&err) => {
                // キー順の列挙による一時的な TEXT 容量超過の誤検出。ここまでに構築した索引経路の
                // 途中結果（このグループを含め）を破棄し、呼び出し元に全走査へのフォールバックを促す。
                // SQL-25 (c)・TASK-209: `distinct_budget`（クエリ全体で共有）もここまでの部分計上を
                // 巻き戻す（全走査の再実行は 0 から数え直すため、二重計上を避ける）。
                string_groups.clear();
                *null_group = None;
                *total_key_bytes = 0;
                *total_text_accumulator_bytes = 0;
                *distinct_budget = crate::sql::distinct::DistinctBudget::new();
                return Ok(false);
            }
            Err(err) => return Err(err),
        }
        string_groups.insert(try_clone_str(value)?, accs);
    }
    if !null_slots.is_empty() {
        let current_group_count = string_groups.len() + usize::from(null_group.is_some());
        check_new_group_budget(
            current_group_count,
            total_key_bytes,
            0,
            *total_text_accumulator_bytes,
            budget,
        )?;
        let mut accs = new_accumulators(&bound.items)?;
        if count_star_only {
            observe_group_count_only(&null_slots, &mut accs)?;
            *null_group = Some(accs);
            return Ok(true);
        }
        match observe_group_slots(
            &mut row_check,
            snapshot,
            &null_slots,
            schema,
            bound,
            referenced,
            &mut accs,
            total_text_accumulator_bytes,
            current_group_count.saturating_add(1),
            *total_key_bytes,
            budget,
            distinct_budget,
        ) {
            Ok(()) => {}
            Err(err) if is_text_accumulator_budget_error(&err) => {
                string_groups.clear();
                *null_group = None;
                *total_key_bytes = 0;
                *total_text_accumulator_bytes = 0;
                *distinct_budget = crate::sql::distinct::DistinctBudget::new();
                return Ok(false);
            }
            Err(err) => return Err(err),
        }
        *null_group = Some(accs);
    }
    Ok(true)
}

/// Issue #660 系（索引経路の残存コスト削減）: `COUNT(*)` のみの列挙形専用。`slots`
/// （そのグループに属する可視行スロットの正確な集合）の件数だけを `accs` へ
/// 加算し、行のデコード（`scan_scalar_columns_masked`）を一切行わない。
/// 適用条件（不変条件）は `sql::aggregate::count_star_only` のドキュメント参照。
fn observe_group_count_only(
    slots: &[u32],
    accs: &mut [Accumulator],
) -> Result<(), SqlSurfaceError> {
    let hits = u64::try_from(slots.len())
        .map_err(|_| accumulator_bug("group slot count does not fit in u64"))?;
    for acc in accs.iter_mut() {
        acc.observe_present_n(hits)?;
    }
    Ok(())
}

/// Issue #475: `slots`（`snapshot` 上の添字。同一グループに属することが呼び
/// 出し元で確定済み）を走査し、`accs`（1 グループ分のアキュムレータ列）へ
/// 累積する。`WHERE` が無い列挙形専用のため候補の再検証は行わない
/// （[`observe_group_enumeration`] のドキュメント参照）。
#[allow(clippy::too_many_arguments)]
fn observe_group_slots(
    row_check: &mut crate::interrupt::RowCheck,
    snapshot: &crate::sql::arena_cache::SqlArenaSnapshot,
    slots: &[u32],
    schema: &TableSchema,
    bound: &BoundAggregate,
    referenced: &ReferencedColumns,
    accs: &mut [Accumulator],
    total_text_accumulator_bytes: &mut usize,
    // このグループを含むグループ数（[`accumulate_row`] の同名引数参照）。
    group_count: usize,
    total_key_bytes: usize,
    budget: &ResultBudget,
    distinct_budget: &mut crate::sql::distinct::DistinctBudget,
) -> Result<(), SqlSurfaceError> {
    let arena = snapshot.arena();
    let mut expr_scratch: Vec<StackValue> = Vec::new();
    for &slot in slots {
        // Issue #1952・#3585: 協調的中断の確認点（列挙形のスロットごと。commit 前の読み取り経路）。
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
        accumulate_row(
            accs,
            &bound.items,
            id,
            &vector,
            &scanned,
            total_text_accumulator_bytes,
            group_count,
            total_key_bytes,
            budget,
            &mut expr_scratch,
            distinct_budget,
        )?;
    }
    Ok(())
}

/// Issue #475: `ScalarIndex::resolve_candidates` が絞った候補（`WHERE` が
/// 索引対応述語のみで構成される場合の候補走査形）を走査し、既存の全走査ループ
/// と同一の GROUP 段ロジック（借用キー探索 → 新規グループのみ所有化）で
/// `string_groups`／`null_group` へ振り分ける。索引は候補を「絞る」ことしか
/// できないため、`matches_all`・式述語（`classify_scalar_plan` の gate により
/// `expr_filters` は常に `id` 単純比較のみ）を候補行にも再適用する
/// （`aggregate.rs::observe_candidate_slots` と同じ多層防御）。
///
/// `Ok(true)` は候補走査形を最後まで使えたことを示す。`Ok(false)` は
/// [`is_text_accumulator_budget_error`] が指す走査順依存の一時的な TEXT 集計
/// 容量超過を検出したことを示し、`string_groups`／`null_group`／
/// `total_key_bytes`／`total_text_accumulator_bytes` はすべて呼び出し前の
/// 空状態へ戻したうえで返す——呼び出し元は全走査へフォールバックする。走査順に依存しないそれ以外の
/// 予算超過（`MAX_GROUPS`／`MAX_GROUP_KEY_TOTAL_BYTES`）は `Err`（`54000`）として伝播する。
#[allow(clippy::too_many_arguments)]
fn observe_candidate_slots_grouped(
    snapshot: &crate::sql::arena_cache::SqlArenaSnapshot,
    slots: &[u32],
    schema: &TableSchema,
    bound: &BoundAggregate,
    referenced: &ReferencedColumns,
    group_by: &crate::sql::parser::BoundGroupBy,
    string_groups: &mut BTreeMap<String, Vec<Accumulator>>,
    null_group: &mut Option<Vec<Accumulator>>,
    total_key_bytes: &mut usize,
    total_text_accumulator_bytes: &mut usize,
    budget: &ResultBudget,
    distinct_budget: &mut crate::sql::distinct::DistinctBudget,
) -> Result<bool, SqlSurfaceError> {
    match observe_candidate_slots_grouped_inner(
        snapshot,
        slots,
        schema,
        bound,
        referenced,
        group_by,
        string_groups,
        null_group,
        total_key_bytes,
        total_text_accumulator_bytes,
        budget,
        distinct_budget,
    ) {
        Ok(()) => Ok(true),
        Err(GroupAccumulateError::TextBudgetExceeded) => {
            string_groups.clear();
            *null_group = None;
            *total_key_bytes = 0;
            *total_text_accumulator_bytes = 0;
            // SQL-25 (c)・TASK-209: 全走査への退避時は `distinct_budget` も
            // 巻き戻す（`observe_group_enumeration` と同じ理由）。
            *distinct_budget = crate::sql::distinct::DistinctBudget::new();
            Ok(false)
        }
        Err(GroupAccumulateError::Other(err)) => Err(err),
    }
}

/// [`observe_candidate_slots_grouped`] の実処理本体。`?` は
/// [`GroupAccumulateError::from`] により `SqlSurfaceError` から自動変換される。
#[allow(clippy::too_many_arguments)]
fn observe_candidate_slots_grouped_inner(
    snapshot: &crate::sql::arena_cache::SqlArenaSnapshot,
    slots: &[u32],
    schema: &TableSchema,
    bound: &BoundAggregate,
    referenced: &ReferencedColumns,
    group_by: &crate::sql::parser::BoundGroupBy,
    string_groups: &mut BTreeMap<String, Vec<Accumulator>>,
    null_group: &mut Option<Vec<Accumulator>>,
    total_key_bytes: &mut usize,
    total_text_accumulator_bytes: &mut usize,
    budget: &ResultBudget,
    distinct_budget: &mut crate::sql::distinct::DistinctBudget,
) -> Result<(), GroupAccumulateError> {
    let arena = snapshot.arena();
    let mut expr_scratch: Vec<StackValue> = Vec::new();
    // 候補走査形も列挙形と同じく単一 `TEXT` キー専用（呼び分けは
    // [`observe_group_enumeration`] と同じ）。行ごとに引き直さないよう
    // ループ前に 1 回だけ解決する。
    let column_index = single_text_key_column(group_by)
        .ok_or_else(|| accumulator_bug("single-key GROUP BY path called without a TEXT key"))?;
    'candidates: for &slot in slots {
        // Issue #1952: 協調的中断の確認点（索引経路の候補スロットごと。commit 前の読み取り経路）。
        crate::interrupt::check()?;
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
        let scanned =
            row_codec::scan_scalar_columns_masked(schema, metadata, Some(referenced.scalar_mask()))
                .map_err(SqlSurfaceError::from)?;
        if !declarative_filter::matches_all(&bound.metadata_filters, &scanned) {
            continue;
        }
        // Issue #919・SQL-26: `scalar_mask` は `ReferencedColumns::derive` が
        // `expr_filters` の `TEXT` 参照も反映済み（`sql::aggregate` と共有する
        // 導出ロジック）。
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
                    return Err(GroupAccumulateError::Other(SqlSurfaceError::invalid_input(
                        "WHERE expression did not evaluate to a boolean",
                    )))
                }
            }
        }
        // TASK-208・Issue #912: `classify_scalar_plan` は（束縛時に `IN` へ畳めなかった）
        // OR 群を含む述語を常に `PlainScan` へ縮退させるため通常到達しないが、多層防御として評価する
        // （`aggregate::observe_candidate_slots` と同じ判断）。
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

        // 単一 `TEXT` キー経路のため、キー列は常に `Text` のはずだが、
        // untrusted な格納済みデータに由来する不変条件のため念のため
        // fail-closed に扱う（`as_text()` が `None` を返す＝NULL 相当として扱う）。
        let key_value = scanned
            .get(column_index)
            .copied()
            .flatten()
            .and_then(|v| v.as_text());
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
        let total_group_count = string_groups.len() + usize::from(null_group.is_some());
        match key_value {
            Some(key_str) => {
                if let Some(accs) = string_groups.get_mut(key_str) {
                    accumulate_row(
                        accs,
                        &bound.items,
                        id,
                        &vector,
                        &scanned,
                        total_text_accumulator_bytes,
                        total_group_count,
                        *total_key_bytes,
                        budget,
                        &mut expr_scratch,
                        distinct_budget,
                    )?;
                } else {
                    check_new_group_budget(
                        total_group_count,
                        total_key_bytes,
                        key_str.len(),
                        *total_text_accumulator_bytes,
                        budget,
                    )?;
                    let mut accs = new_accumulators(&bound.items)?;
                    accumulate_row(
                        &mut accs,
                        &bound.items,
                        id,
                        &vector,
                        &scanned,
                        total_text_accumulator_bytes,
                        total_group_count.saturating_add(1),
                        *total_key_bytes,
                        budget,
                        &mut expr_scratch,
                        distinct_budget,
                    )?;
                    string_groups.insert(try_clone_str(key_str)?, accs);
                }
            }
            None => {
                if null_group.is_none() {
                    check_new_group_budget(
                        total_group_count,
                        total_key_bytes,
                        0,
                        *total_text_accumulator_bytes,
                        budget,
                    )?;
                    *null_group = Some(new_accumulators(&bound.items)?);
                }
                // NULL グループは直前で存在が確定しているため、グループ数は
                // 非 NULL グループ数＋1。
                let group_count = string_groups.len().saturating_add(1);
                let accs = null_group.as_mut().ok_or_else(|| {
                    accumulator_bug("null group entry disappeared after insertion")
                })?;
                accumulate_row(
                    accs,
                    &bound.items,
                    id,
                    &vector,
                    &scanned,
                    total_text_accumulator_bytes,
                    group_count,
                    *total_key_bytes,
                    budget,
                    &mut expr_scratch,
                    distinct_budget,
                )?;
            }
        }
    }
    Ok(())
}

/// `Cell::Integer`（`u64`。`COUNT`/`SUM` 等の集計結果で `2^53` を超えうる）と
/// HAVING リテラル（`f64`。構文段 `parse_number_literal` が非有限値を拒否済み）
/// を精度損失なく比較し、両者の大小関係を返す（`Cell::Integer` を `f64` へキャストすると `2^53` 超の
/// 集計値が丸められ `HAVING` の等号・不等号比較が誤判定し得るため）。
fn cmp_integer_to_literal(n: u64, literal: f64) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    if literal.is_nan() {
        // 到達しない想定（構文段が非有限値を拒否済み）。fail-closed に「常に
        // 不一致」となるよう Equal 以外を返す（呼び出し元の Eq 判定が false
        // になれば十分なため、方向は問わない）。
        return Ordering::Greater;
    }
    if literal < 0.0 {
        // `u64` は常に 0 以上のため、負のリテラルより常に大きい。
        return Ordering::Greater;
    }
    if literal >= 18_446_744_073_709_551_616.0 {
        // 2^64（`u64` の表現域の上限超）。`n` は常にこれより小さい。
        return Ordering::Less;
    }
    // 上の範囲チェックにより `literal.floor()` は [0, 2^64) に収まるため、
    // `as u64` は精度・範囲の両面で安全（Rust の float→int キャストは
    // 飽和変換であり未定義動作にならない）。
    let floor_u64 = literal.floor() as u64;
    match n.cmp(&floor_u64) {
        Ordering::Equal if literal.fract() != 0.0 => {
            // n == floor(literal) だが literal 自体は非整数 → 実際には n < literal。
            Ordering::Less
        }
        other => other,
    }
}

/// `HAVING`/`WHERE` 相当ではなく、完了済みグループの集計結果 [`Cell`] と数値
/// リテラルを比較する（TASK-167・SQL-14）。`Cell::Null`（空グループはあり得ないが
/// `SUM`/`MIN`/`MAX` 等の空集合契約由来で `NULL` になりうる）との比較は常に偽
/// （PostgreSQL の `NULL` 比較契約と同じ）。`Cell::Integer` は
/// [`cmp_integer_to_literal`] で精度損失なく比較する（`SUM(id)` 等 `2^53` を
/// 超えうる値を無条件に `f64` へキャストしない）。`Cell::Float` は `total_cmp`
/// 相当の通常比較（非有限値は [`Accumulator`] 側が既に拒否済みのため到達しない）。
pub(crate) fn having_matches(cell: &Cell, op: BinOp, literal: f64) -> bool {
    match cell {
        Cell::Integer(n) => {
            use std::cmp::Ordering;
            let ord = cmp_integer_to_literal(*n, literal);
            match op {
                BinOp::Gt => ord == Ordering::Greater,
                BinOp::Lt => ord == Ordering::Less,
                BinOp::Ge => ord != Ordering::Less,
                BinOp::Le => ord != Ordering::Greater,
                BinOp::Eq => ord == Ordering::Equal,
                BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem => false,
            }
        }
        Cell::Float(f) => match op {
            BinOp::Gt => *f > literal,
            BinOp::Lt => *f < literal,
            BinOp::Ge => *f >= literal,
            BinOp::Le => *f <= literal,
            BinOp::Eq => *f == literal,
            // 構文段（`allowlist::Parser::expect_cmp_op`）が算術演算子を HAVING の
            // 比較演算子として構造上生成しないため到達しない。
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem => false,
        },
        // Issue #892（D8）: `SUM`/`AVG`/`MIN`/`MAX(<INTEGER>/<BIGINT>)` の結果
        // （`Cell::SignedInteger`）。`Cell::Integer`（`u64`。疑似列 `id`・
        // `COUNT`）とは符号付き/符号なしの境界が異なるため、専用の比較関数
        // （[`cmp_signed_to_literal`]）で `f64` リテラルと厳密に比較する。
        Cell::SignedInteger(n) => {
            use std::cmp::Ordering;
            let ord = cmp_signed_to_literal(*n, literal);
            match op {
                BinOp::Gt => ord == Ordering::Greater,
                BinOp::Lt => ord == Ordering::Less,
                BinOp::Ge => ord != Ordering::Less,
                BinOp::Le => ord != Ordering::Greater,
                BinOp::Eq => ord == Ordering::Equal,
                BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem => false,
            }
        }
        // Issue #2271・#2270（TABLE-13）: `SUM(<BIGINT>)`（scale 0）と整数 `AVG`（値ごとに
        // scale が異なる）は `Cell::Numeric`。`Decimal` 同士の厳密比較で `f64` リテラルと
        // 比べる（[`cmp_decimal_to_literal`]。近似も scale 不一致による縮退もしない）。
        Cell::Numeric(d) => {
            use std::cmp::Ordering;
            let ord = cmp_decimal_to_literal(d, literal);
            match op {
                BinOp::Gt => ord == Ordering::Greater,
                BinOp::Lt => ord == Ordering::Less,
                BinOp::Ge => ord != Ordering::Less,
                BinOp::Le => ord != Ordering::Greater,
                BinOp::Eq => ord == Ordering::Equal,
                BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem => false,
            }
        }
        // 束縛段（`sql::parser::check_having_target_is_numeric`。Issue #892・
        // D8）が TEXT・NUMERIC 型の集計結果・`DATE`/`TIMESTAMP` の `MIN`/`MAX`
        // を HAVING の対象として拒否済みのため到達しない（`f64` リテラルとの
        // 厳密な数値比較に意味論が無いため）。ARRAY/BYTEA/JSON/UUID も同様に
        // 集計対象外。fail-closed に「不一致」として扱う。
        Cell::Null
        | Cell::Text(_)
        | Cell::Vector(_)
        | Cell::Bool(_)
        | Cell::Date(_)
        | Cell::Timestamp(_)
        | Cell::Time(_)
        | Cell::TimestampTz(_)
        | Cell::Interval(_)
        | Cell::Bit(_)
        | Cell::Oid(_)
        | Cell::Reg { .. }
        | Cell::SparseVec(_)
        | Cell::Array(_)
        | Cell::Bytes(_)
        | Cell::Json(_)
        | Cell::Uuid(_)
        | Cell::Record(_)
        | Cell::RecordArray(_) => false,
    }
}

/// `Cell::SignedInteger`（`i64`）と `HAVING` の `f64` リテラルを厳密に比較する
/// （Issue #892・D8）。[`cmp_integer_to_literal`]（`u64` 版）と同じ規約
/// （`literal` が非有限・範囲外・非整数の場合の扱い）を符号付きへ拡張したもの。
fn cmp_signed_to_literal(n: i64, literal: f64) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    if literal.is_nan() {
        // `cmp_integer_to_literal` と同じ fail-closed 方針: `Eq` が false に
        // なれば十分なため、`Equal` 以外であれば方向は問わない。
        return Ordering::Greater;
    }
    // `i64` の表現域は `[-2^63, 2^63 - 1]`。範囲外のリテラルは符号だけで確定する。
    if literal < -9_223_372_036_854_775_808.0 {
        return Ordering::Greater;
    }
    if literal >= 9_223_372_036_854_775_808.0 {
        return Ordering::Less;
    }
    // 上の範囲チェックにより `literal.floor()` は `i64` の表現域に収まる。
    let floor_i64 = literal.floor() as i64;
    match n.cmp(&floor_i64) {
        Ordering::Equal if literal.fract() != 0.0 => {
            // n == floor(literal) だが literal 自体は非整数 → 実際には n < literal。
            Ordering::Less
        }
        other => other,
    }
}

/// `Decimal` と `f64` リテラルの厳密比較（Issue #2270）。リテラルは最短往復表現の
/// 10 進文字列として読み直し [`crate::numeric::cmp_exact`] で比べるため、scale の異なる
/// 値も近似なしで順序づく。`NaN` は既存規約どおり `Greater`、±inf は大きさで確定する。
/// 38 桁で表せないリテラル（|x| ≥ 10^38 または非ゼロで |x| < 10^-38）は符号と大きさだけで決める。
fn cmp_decimal_to_literal(d: &crate::numeric::Decimal, literal: f64) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    if literal.is_nan() {
        return Ordering::Greater;
    }
    if literal.is_infinite() {
        return if literal > 0.0 {
            Ordering::Less
        } else {
            Ordering::Greater
        };
    }
    // Rust の `Display` は f64 を指数表記にしない（長さは高々 ~330 文字）。
    // 整数値のリテラルは最短往復表現が桁を丸める（2^63 → "9223372036854776000"）ため、
    // 厳密な 10 進展開（`{:.0}`）で読み直す。非整数は最短往復表現（0.1 を 0.1 と読む）を使う。
    let text = if literal.fract() == 0.0 {
        format!("{literal:.0}")
    } else {
        format!("{literal}")
    };
    let parsed = crate::numeric::parse_literal_exact(&text);
    match parsed {
        Ok(lit) => crate::numeric::cmp_exact(d, &lit),
        Err(_) if literal.abs() >= 1.0 => {
            // 整数部が 38 桁を超える巨大リテラル: 符号だけで確定。
            if literal > 0.0 {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        Err(_) => {
            // 0 でない極小リテラル（|x| < 10^-38）: d は 0 か |d| ≥ 10^-38。
            let d_sign = d.unscaled().cmp(&0);
            if literal > 0.0 {
                if d_sign == Ordering::Greater {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            } else if d_sign == Ordering::Less {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
    }
}

/// `ORDER BY` 対象 1 つの並び替えキーのうち、非 `NULL` 値どうしの比較のみを行う
/// （`Cell`（集計結果）を共通の [`Ordering`](std::cmp::Ordering) へ写像する）。
/// `NULL` 配置の判定は呼び出し元 [`cmp_cells_pg_nulls`] が方向反転より外側で行うため、ここでは
/// 非 `NULL` 値どうしの大小関係のみを返す（`DESC` で `NULL` 配置まで反転して `LIMIT` が非 `NULL`
/// グループを取りこぼすのを避ける）。
fn cmp_cell_values(a: &Cell, b: &Cell) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (a, b) {
        (Cell::Integer(x), Cell::Integer(y)) => x.cmp(y),
        (Cell::Integer(x), Cell::Float(y)) => (*x as f64).total_cmp(y),
        (Cell::Float(x), Cell::Integer(y)) => x.total_cmp(&(*y as f64)),
        (Cell::Float(x), Cell::Float(y)) => x.total_cmp(y),
        // 集計結果の `ORDER BY` は項目の照合を運ばない（既定照合の比較器）。非バイト列順の照合の
        // MIN/MAX を並べ替えに使う形は束縛段が拒否する（TABLE-28・Issue #2190）。
        (Cell::Text(x), Cell::Text(y)) => {
            crate::collation::Collation::DEFAULT.compare(x.as_bytes(), y.as_bytes())
        }
        // Issue #892（D9）: `ORDER BY` が新スカラー型の集計結果を並べ替える際に
        // 使う。`ORDER BY` 対象は同一集計項目（`OrderTarget::Aggregate`）の
        // 複数グループ分の結果であり、`Cell` の variant は常に揃っている
        // （束縛段が集計関数・入力列型から一意に決まる結果型を割り当てるため）。
        (Cell::SignedInteger(x), Cell::SignedInteger(y)) => x.cmp(y),
        // `bool_and` / `bool_or` / `every` の結果（SQL-57・Issue #1805）。PostgreSQL と同じく false < true。
        (Cell::Bool(x), Cell::Bool(y)) => x.cmp(y),
        (Cell::Date(x), Cell::Date(y)) => x.cmp(y),
        (Cell::Timestamp(x), Cell::Timestamp(y)) => x.cmp(y),
        (Cell::Time(x), Cell::Time(y)) => x.cmp(y),
        // 集計結果（MIN/MAX/SUM/AVG）の ORDER BY は正規化キーで比べる（Issue #1580）。
        (Cell::Interval(x), Cell::Interval(y)) => crate::datetime::cmp_interval(x, y),
        (Cell::TimestampTz(x), Cell::TimestampTz(y)) => x.cmp(y),
        // `NUMERIC` は scale が異なりうる（整数 `AVG` は値ごとに scale が変わる。
        // Issue #2270）ため、`cmp_exact` で scale を揃えて厳密に比較する。
        (Cell::Numeric(x), Cell::Numeric(y)) => crate::numeric::cmp_exact(x, y),
        // `Cell::Null` は呼び出し元が別途処理するため、ここへ渡ってきても
        // （防御的フォールバックとして）到達しない想定。型不一致も同様に
        // Equal を返す（並び替え全体が破綻しないようにする防御的フォールバック）。
        _ => Ordering::Equal,
    }
}

/// 集計値 [`Cell`] 1 キー分の最終比較（NULL 位置・降順を適用済み。ASC は `NULL` を
/// 末尾、DESC は `NULL` を先頭に置く PostgreSQL 既定。Issue #1185・SQL-25 (a)。
/// グループキー成分の [`compare_order_key`] と同じ規約）。非 `NULL` 同士の大小は
/// [`cmp_cell_values`]。戻り値は「昇順に安定ソートすると最終的な出力順になる」意味の
/// `Ordering`（`Less` が先頭）。
pub(crate) fn cmp_cells_pg_nulls(
    a: &Cell,
    b: &Cell,
    descending: bool,
    nulls: NullPlacement,
) -> std::cmp::Ordering {
    fn to_opt(c: &Cell) -> Option<&Cell> {
        if matches!(c, Cell::Null) {
            None
        } else {
            Some(c)
        }
    }
    compare_nullable(to_opt(a), to_opt(b), descending, nulls, cmp_cell_values)
}

/// `DISTINCT ON` を持つ文の集計キーの比較。浮動小数は走査側のキー比較（[`compare_f64`]）と同じく
/// `-0.0` と `0.0`、NaN 同士を同値にする（`cmp_cells_pg_nulls` の `total_cmp` は区別するため、
/// 同じグループが分かれ代表も変わる）。それ以外の型は [`cmp_cells_pg_nulls`] と同じ。
pub(crate) fn cmp_distinct_on_cells(
    a: &Cell,
    b: &Cell,
    descending: bool,
    nulls: NullPlacement,
) -> std::cmp::Ordering {
    match (a, b) {
        (Cell::Float(x), Cell::Float(y)) => {
            compare_nullable(Some(*x), Some(*y), descending, nulls, compare_f64)
        }
        _ => cmp_cells_pg_nulls(a, b, descending, nulls),
    }
}

/// `bound.items` に `MIN`/`MAX(<TEXT 列>)` 集計、または `string_agg`（SQL-57・Issue #1800。
/// `ORDER BY` なしだと処理順が連結順になる）が 1 つでも含まれるかを判定する。列挙形
/// （[`observe_group_enumeration`]）はこの判定が真の場合、[`execute_grouped_aggregate`] から
/// 呼ばれない（本関数の呼び出し側の「列挙形はグループ完了のたびに累計が縮む」旨のコメント参照）。
/// `pub(crate)`: `sql::aggregate::classify_aggregate_access`（Issue #922・SQL-27 の EXPLAIN
/// 静的判定）が executor と同じ単一情報源として本関数を共有する。
pub(crate) fn has_text_min_max_aggregate(items: &[crate::sql::parser::BoundAggregateItem]) -> bool {
    items.iter().any(|item| {
        // SQL-57: ORDER BY なしの `string_agg` は行の処理順が結果の連結順になるため、キー順の
        // 列挙形（グループ単位に処理順が変わる）を使わず物理行順の全走査・候補走査に揃える。
        (item.func == crate::sql::allowlist::AggregateFunc::StringAgg
            || item.func.uses_array_agg_state())
            || matches!(
                item.func,
                crate::sql::allowlist::AggregateFunc::Min
                    | crate::sql::allowlist::AggregateFunc::Max
            ) && matches!(
                item.input,
                crate::sql::parser::AggregateInput::TextColumn(_)
                | crate::sql::parser::AggregateInput::CollatedTextColumn { .. }
                // SQL-57・Issue #1809: Text 式の MIN/MAX も TEXT 列と同じ累計バイト予算の対象。
                | crate::sql::parser::AggregateInput::TypedExpr {
                    ty: crate::sql::udf_call::ExprType::Text,
                    ..
                }
            )
    })
}

/// [`BoundAggregate`]（`group_by` が `Some` であることを前提。呼び出し元
/// [`crate::sql::aggregate::execute_aggregate`] が判定済み）を実行し、複数行の
/// [`QueryResult`] を返す（TASK-167・SQL-14）。RLS 適用順序・行走査は
/// `aggregate.rs::execute_aggregate` の単一行経路と同一の規約
/// （ヘッダのみで可視性判定 → 可視行のみヘッダのオフセットを引き継いで本体デコード
/// → `WHERE` → 可視性再検査）を独立して踏襲する（責務分離のためモジュールを分けた
/// ことによる意図的な複製。変更する際は両モジュールの規約を揃えること）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_grouped_aggregate(
    read_txn: &impl crate::storage::read_source::ReadSource,
    ctx: &PolicyContext,
    schema: &TableSchema,
    bound: &BoundAggregate,
    // 生成中の結果全体（グループ数に比例する固定分＋グループキー累計＋TEXT 集計状態累計。
    // [`ResultBudget`]）に対する結果バイト予算（[`RESULT_BUDGET_EXCEEDED_DETAIL`]・
    // `aggregate.rs::execute_aggregate_with_cache` ドキュメント参照）。通常の（カーソル非経由の）
    // 呼び出し元は [`crate::sql::aggregate::MAX_AGGREGATE_RESULT_BYTES`] を渡し、
    // `sql::cursor::CursorStatement::Declare` の内側実行だけがより小さい
    // [`crate::sql::cursor::MAX_CURSOR_BYTES_PER_SESSION`] を渡す。
    max_result_bytes: usize,
    // Issue #475: `sql::scalar_index::ScalarIndex` 経由の候補削減・キー列挙。
    // `WHERE` なしの `GROUP BY`（列挙形）・索引対応述語のみの `WHERE` を持つ
    // `GROUP BY`（候補走査形）に限り消費する（`aggregate.rs::
    // execute_aggregate_with_cache` から引き継ぐ。詳細はモジュールドキュメント
    // 「Issue #475」節参照）。
    arena_cache: Option<crate::sql::arena_cache::ArenaCacheAccess<'_>>,
    scalar_cache: Option<crate::sql::scalar_index::ScalarCacheAccess<'_>>,
    // Issue #1550: `GROUP BY` の列数・グループ数の起動時設定。列数は走査より前に
    // （データに依存せず）判定し、グループ数は [`ResultBudget`] 経由で新規グループ追加時に判定する。
    group_limits: crate::group_by_limits::GroupByLimits,
) -> Result<QueryResult, SqlSurfaceError> {
    let group_by = bound
        .group_by
        .as_ref()
        .ok_or_else(|| accumulator_bug("execute_grouped_aggregate called without a GROUP BY"))?;
    check_configured_column_count(group_by.keys.len(), group_limits)?;

    let expected_dim = schema.vector_dim();

    // RLS-13（Issue #2276）: 利用者ポリシーを行を読むのと同じスナップショットから 1 回だけ解決する。
    // 適用表ではポリシーを反映できない索引・アリーナ経由の候補削減を使わず、ポリシー段を通る
    // 全走査へ倒す（グループ・件数にポリシーで隠れた行を現さない）。
    let policy = crate::sql::row_policy::resolve_row_policy(
        read_txn,
        ctx,
        schema,
        &bound.table,
        crate::sql::row_policy::PolicyCmd::Select,
    )?;
    let (arena_cache, scalar_cache) = if policy.is_some() {
        (None, None)
    } else {
        (arena_cache, scalar_cache)
    };

    // Issue #350: `GROUP BY` キー列（`group_by.column_indices`。SQL-25 (d) で
    // 複数列へ一般化）は必ず参照するため `extra_scalar_indices` へ渡す。
    // `GROUP BY` は複数グループの走査を要するため `aggregate.rs::
    // DecodeTier::Fast`（ヘッダのみ）は選ばず、embedding 参照の有無だけで
    // `DimAndScalar`／`Embedding` の 2 段階を切り替える。
    let key_columns = group_by.column_indices();
    let mut referenced = ReferencedColumns::derive(
        schema,
        &bound.items,
        &bound.metadata_filters,
        &bound.expr_filters,
        &bound.or_filters,
        &key_columns,
    );
    // Issue #1817・SQL-58: 式キーが参照する列・embedding もデコード対象へ反映する。
    referenced.include_group_key_exprs(group_by.key_exprs.iter().map(|k| &k.source));
    if let Some(p) = &policy {
        referenced.include_policy(p);
    }
    let tier = if referenced.needs_embedding() {
        DecodeTier::Embedding
    } else {
        DecodeTier::DimAndScalar
    };

    // 単一 `TEXT` キー（[`single_text_key_column`] が `Some`）は既存の索引経路・
    // `string_groups`／`null_group` 分割（Issue #351）をそのまま使う。複数キー
    // （SQL-25 (d)）・非 `TEXT` キー・疑似列 `id`（Issue #1185）は全走査限定の
    // 型付き `multi_groups: BTreeMap<GroupKey, _>` に一本化する（§計画 3.5「複数列
    // 経路は全走査のみ」）。
    let single_text_column = single_text_key_column(group_by);
    // 集計表を非 NULL（`string_groups`）と NULL（`null_group`）に分割する
    // （Issue #351）。`string_groups: BTreeMap<String, _>` は `String: Borrow<str>`
    // により `get_mut(&str)` の借用キー検索が標準 API のまま可能で、既存グループ
    // への累積では追加のヒープ確保・二重探索が発生しない。索引経路（Issue #475）・
    // 全走査経路のいずれも同じ変数へ書き込む共有の集計表（単一キー限定）。
    let mut string_groups: BTreeMap<String, Vec<Accumulator>> = BTreeMap::new();
    let mut null_group: Option<Vec<Accumulator>> = None;
    // 単一 `TEXT` キー以外専用の集計表。索引経路を使わない全走査のみが書き込む。
    let mut multi_groups: BTreeMap<GroupKey, Vec<Accumulator>> = BTreeMap::new();
    let mut total_key_bytes: usize = 0;
    let mut total_text_accumulator_bytes: usize = 0;
    // 生成中の結果全体に対する予算判定器（[`ResultBudget`]）。索引経路・全走査経路の双方が共有する。
    let budget = ResultBudget::new(bound, max_result_bytes, group_limits.max_groups())?;
    // SQL-25 (c)・TASK-209: `COUNT(DISTINCT)` の中間状態はクエリ全体
    // （全グループ・全項目の合計）で 1 つ。索引経路が
    // `is_text_accumulator_budget_error` で全走査へ退避する際は呼び出し先
    // （`observe_group_enumeration`・`observe_candidate_slots_grouped`）が
    // このインスタンスを空へ巻き戻すため、下の全走査はそのまま同じ変数を
    // 使い回せる（二重計上しない）。
    let mut distinct_budget = crate::sql::distinct::DistinctBudget::new();

    // Issue #1822・SQL-59: グルーピングセット（`ROLLUP`・`CUBE`・`GROUPING SETS`）は 1 パスで
    // セットごとの集計表を持つ。同内容のセットも重複排除せず別の表にする（PostgreSQL と同じく
    // 行は重複して出る）。`set_group_total` は全セット合計のグループ数で、グループ数上限・
    // 結果行数上限・結果バイト予算の判定はすべてこの合計で行う。
    let set_masks = grouping_set_masks(group_by)?;
    let mut set_groups: Vec<BTreeMap<GroupKey, Vec<Accumulator>>> = Vec::new();
    let mut set_group_total: usize = 0;
    if let Some(masks) = set_masks.as_ref() {
        set_groups.try_reserve_exact(masks.len()).map_err(|_| {
            SqlSurfaceError::payload_too_large("GROUPING SETS allocation exceeds available memory")
        })?;
        for mask in masks {
            let mut table = BTreeMap::new();
            // 空のセット（総計）は入力 0 行でも 1 行出す（PostgreSQL と同じ）。可視行に依存しない
            // 行（0 件の集計）なので、テナント境界の情報は含まない。
            if !mask.iter().any(|m| *m) {
                check_new_group_budget(
                    set_group_total,
                    &mut total_key_bytes,
                    0,
                    total_text_accumulator_bytes,
                    &budget,
                )?;
                table.insert(
                    GroupKey(vec![None; group_by.keys.len()]),
                    new_accumulators(&bound.items)?,
                );
                set_group_total = set_group_total.saturating_add(1);
            }
            set_groups.push(table);
        }
    }

    // Issue #475: `WHERE` なしの `GROUP BY`（列挙形。`ScalarIndex::column_groups`/
    // `slots_without_value` で索引済みの値ごとにグループを直接構築する）、また
    // 索引対応述語のみの `WHERE` を持つ `GROUP BY`（候補走査形。
    // `resolve_candidates` の候補を読みながらグループへ振り分ける）のいずれかに
    // 該当する場合、`user_rows/{table}` の全行走査を候補削減へ置き換える。
    // `VECTOR` 列を持たないテーブル（SQL-13）・`GROUP BY` キー列が `TEXT` でない
    // か未索引・索引の構築/選択度が悪い等、あらゆる縮退は「使えなかった」
    // として以下の全走査（`used_index_path == false`）へフォールバックするだけで
    // クエリの正しさに影響しない（fail-closed。`aggregate.rs` モジュール
    // ドキュメント「Issue #475」節と同じ設計）。
    let mut used_index_path = false;
    if single_text_column.is_none() {
        // `ScalarIndex::column_groups`／`resolve_candidates` 経由の索引経路は
        // 単一 `TEXT` キー専用（`sql::scalar_index::ScalarIndex::column_groups`
        // の契約）。複数列 `GROUP BY`（SQL-25 (d)）・非 `TEXT` キー（Issue #1185）は
        // 全走査に一本化するため（§計画 3.5）、使わない索引スナップショットを
        // cold cache で構築しない（`text_min_max_blocks_enumeration` 分岐と同じ判断）。
        if let Some(scalar_access) = scalar_cache.as_ref() {
            scalar_access.cache.record_aggregate_plain_scan_fallback();
        }
    } else if let (Some(expected_dim_value), Some(arena_access), Some(scalar_access)) =
        (expected_dim, arena_cache.as_ref(), scalar_cache.as_ref())
    {
        // TASK-208・Issue #912: `or_filters` を含めないと `WHERE a OR b` だけの
        // `GROUP BY`（`metadata_filters`／`expr_filters` は両方空）が
        // 「WHERE なし」と誤判定され、列挙形（`ScalarIndex::column_groups`。
        // フィルタを一切適用しない）へ流れて OR 条件が黙って無視される
        // fail-open のバグになる（security.md「不安全な設計」対応）。
        let where_less = !bound.has_where_filters();
        let scalar_shape = crate::sql::scalar_plan::ScalarShapeInput {
            scalar_prefilter: true,
            metadata_filters: &bound.metadata_filters,
            expr_filters: &bound.expr_filters,
            or_filters: &bound.or_filters,
        };
        // INDEX-10（Issue #1650）: 式索引の式一致を分類・候補収集の双方へ同じ `finder` で渡す。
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
        let candidate_walk = !where_less
            && crate::sql::scalar_plan::classify_scalar_plan_with(&scalar_shape, &expr_finder)
                != crate::sql::scalar_plan::ScalarPlan::PlainScan;
        // 列挙形はグループ（値）ごとに全スロットをまとめて処理し、グループ完了のたびに
        // `MIN`/`MAX(<TEXT 列>)` の一時的な累計バイト数が縮小しうる。全走査（物理行順）で大きい値が
        // 積み上がって予算超過するケースを列挙形の処理順序は再現できず、`observe_group_enumeration` の
        // `is_text_accumulator_budget_error` による捕捉・フォールバックでも救えない。索引が使えるかで
        // `54000` の成否が変わるのはエラー契約の互換性に反するため（AGENTS.md）、TEXT `MIN`/`MAX` を
        // 含む場合は列挙形を使わず全走査へ委ねる。候補走査形（`observe_candidate_slots_grouped`）は
        // スロット昇順＝物理行順で処理するため対象外。
        let text_min_max_blocks_enumeration =
            where_less && has_text_min_max_aggregate(&bound.items);
        if text_min_max_blocks_enumeration {
            // 列挙形を使わないと確定しているため `ensure_scalar_index_snapshot` を呼ばない
            // （cold cache では全可視行の embedding をデコードして使われない `ScalarIndex` を
            // 構築してから全走査へ落ちる無駄なコストになる）。
            scalar_access.cache.record_aggregate_plain_scan_fallback();
        } else if where_less || candidate_walk {
            match crate::sql::aggregate::ensure_scalar_index_snapshot(
                crate::storage::read_source::require_snapshot(read_txn)?,
                ctx,
                schema,
                &bound.table,
                expected_dim_value,
                arena_access,
                scalar_access,
            ) {
                Some((snapshot, index)) => {
                    if where_less {
                        used_index_path = observe_group_enumeration(
                            &snapshot,
                            &index,
                            schema,
                            bound,
                            &referenced,
                            group_by,
                            &mut string_groups,
                            &mut null_group,
                            &mut total_key_bytes,
                            &mut total_text_accumulator_bytes,
                            &budget,
                            &mut distinct_budget,
                        )?;
                    } else {
                        // 数値・日時・`NUMERIC`・`UUID` 列の範囲述語
                        // （`FilterOp::TypedCompare`。Issue #891・TASK-199 で
                        // production 結線済み）は `bound.metadata_filters` に
                        // 混在したまま渡り、`ScalarIndex::candidates_for` が
                        // 内部で振り分ける（Issue #893 production 接続）。
                        if let crate::sql::scalar_index::CandidateResolution::Use(slots) =
                            match crate::sql::scalar_plan::collect_expr_index_predicates_with(
                                &bound.expr_filters,
                                &expr_finder,
                            ) {
                                Some(expr_preds) => {
                                    index.resolve_candidates(&bound.metadata_filters, &expr_preds)
                                }
                                // 分類が `PlainScan` 以外なら到達しないが、式述語を 1 件でも落とすと
                                // 候補が上位集合になり fail-open になるため、非対応は全走査へ倒す。
                                None => {
                                    crate::sql::scalar_index::CandidateResolution::FallbackNoIndex
                                }
                            }
                        {
                            used_index_path = observe_candidate_slots_grouped(
                                &snapshot,
                                &slots,
                                schema,
                                bound,
                                &referenced,
                                group_by,
                                &mut string_groups,
                                &mut null_group,
                                &mut total_key_bytes,
                                &mut total_text_accumulator_bytes,
                                &budget,
                                &mut distinct_budget,
                            )?;
                        }
                    }
                    if used_index_path {
                        scalar_access.cache.record_aggregate_index_scan();
                    } else {
                        scalar_access.cache.record_aggregate_plain_scan_fallback();
                    }
                }
                None => {
                    scalar_access.cache.record_aggregate_plain_scan_fallback();
                }
            }
        }
    }

    // 可視行ごとの embedding デコード先スクラッチバッファ（Issue #349・Issue #314
    // 横展開。`aggregate.rs::execute_aggregate` と同じ方針）。
    let mut embedding_scratch: Vec<f32> = Vec::new();
    // `ExprProgram::eval` の明示スタック（Issue #353）。[`StackValue`] は行 `embedding` への借用を
    // 保持しないため、`embedding_scratch` を毎行 `&mut` で上書きデコードするこのループの外でも
    // 1 回だけ確保し使い回せる（`aggregate.rs::execute_aggregate` と同じ方針）。
    let mut expr_scratch: Vec<StackValue> = Vec::new();

    if !used_index_path {
        let row_table_name = catalog::user_rows_table_name(&bound.table);
        let table = match read_txn.open_table(catalog::user_rows_table_def(&row_table_name)) {
            Ok(t) => Some(t),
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

        if let Some(table) = table {
            'rows: for entry in table.iter().map_err(storage_internal)? {
                let (k, v) = entry.map_err(storage_internal)?;
                let (key_tenant, id) = k.value();
                let buf = v.value();

                // Issue #1798: 協調的中断の確認点（commit 前の読み取りループ）。
                crate::interrupt::check()?;

                // RLS 段（無条件・デコード前）: `aggregate.rs` の単一行経路と同一順序。
                // `offset` は本体デコードの再開位置（Issue #349: ヘッダの二重デコード
                // 排除。`aggregate.rs::execute_aggregate` のドキュメント参照）。
                let (tenant_id, visibility, offset) =
                    storage::decode_row_header(buf).map_err(storage_internal)?;
                if !ctx.is_visible(tenant_id, visibility) {
                    continue;
                }

                // 可視行・常に: TABLE-12 のキー/ヘッダ tenant 整合検査（`aggregate.rs` と同一の
                // 切り出しヘルパ。Issue #350）。`tier` に関わらず必ず行う。
                storage::verify_row_key_tenant(key_tenant, tenant_id).map_err(storage_internal)?;

                // 可視行・必要時のみ（Issue #350）: `tier` が要求する範囲だけ dim・
                // metadata・embedding をデコードする。`DecodeTier::Embedding` は
                // 上で読み済みの `offset` を引き継いで本体のみをデコードし、ヘッダの
                // 二重デコードを避ける（Issue #349）。
                let (dim, metadata): (u32, &[u8]) = match tier {
                    DecodeTier::DimAndScalar => storage::decode_row_dim_and_metadata_borrowed(buf)
                        .map_err(storage_internal)?,
                    DecodeTier::Embedding => {
                        storage::decode_row_body_into(buf, offset, &mut embedding_scratch)
                            .map_err(storage_internal)?
                    }
                    // `GROUP BY` はヘッダのみのファストパスを持たない
                    // （`tier` 決定ロジック参照）。
                    DecodeTier::Fast => {
                        return Err(accumulator_bug(
                            "GROUP BY execution reached DecodeTier::Fast, which it never selects",
                        ))
                    }
                };
                if let Some(expected) = expected_dim {
                    if dim != 0 && dim != expected {
                        return Err(SqlSurfaceError::Internal {
                            detail: "aggregate row scan failed: embedding dimension mismatch"
                                .to_string(),
                        });
                    }
                }

                // マスク外の列は構造検証のみで `&str` 化を省略する
                // （`row_codec::scan_scalar_columns_masked`）。`GROUP BY` キー列は
                // `ReferencedColumns::derive` の `extra_scalar_index` で常にマスクへ
                // 含まれるため、`any_scalar_column_referenced()` は常に真。
                let scanned: Vec<Option<row_codec::ScalarRef<'_>>> =
                    row_codec::scan_scalar_columns_masked(
                        schema,
                        metadata,
                        Some(referenced.scalar_mask()),
                    )?;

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

                // SCALAR 段（WHERE）。
                if !declarative_filter::matches_all(&bound.metadata_filters, &scanned) {
                    continue;
                }
                for (expr, program) in bound.expr_filters.iter().zip(&bound.expr_filter_programs) {
                    let embedding: &[f32] = if udf_call::references_embedding(expr) {
                        match tier {
                        DecodeTier::Embedding => embedding_scratch.as_slice(),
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
                        // NULL（UNKNOWN）は非該当として扱う（Issue #919・SQL-26
                        // （AC2）と Issue #921・SQL-26 の共有契約）。
                        ExprValue::Bool(false) | ExprValue::Null => continue 'rows,
                        _ => {
                            return Err(SqlSurfaceError::invalid_input(
                                "WHERE expression did not evaluate to a boolean",
                            ))
                        }
                    }
                }
                // TASK-208・SQL-24（Issue #912）: `WHERE` の OR 群を、既存の
                // メタデータフィルタ・式述語と同じ SCALAR 段の一部として適用する。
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

                // defense-in-depth（RlsSafetyNet と同趣旨）。ヘッダから取り出した
                // `tenant_id`・`visibility` に対して再適用する（独立した二重検証では
                // ない点を含め `aggregate.rs::execute_aggregate` の同一箇所のドキュメント
                // 参照）。
                if !ctx.is_visible(tenant_id, visibility) {
                    continue;
                }

                // GROUP 段: グループキーを確定してから、可視行のみをグループ表へ
                // 反映する（このため他テナントにしか存在しないキーはグループとして
                // 一切現れない＝RLS-7・RLS-8 の `GROUP BY` 版）。
                //
                // 行 1 件分の `VECTOR` 列ビュー（Issue #350）。`tier` が
                // `DecodeTier::Embedding` を選んだ場合のみ実体（`embedding_scratch`）を
                // 持ち、それ以外は `dim` のみで `values: None`（`Accumulator::observe`
                // 側が `ScalarExpr` の embedding 参照を fail-closed に拒否する仕組みで
                // 誤用を防ぐ）。
                let vector = RowVector {
                    dim,
                    values: match tier {
                        DecodeTier::Embedding => Some(embedding_scratch.as_slice()),
                        DecodeTier::Fast | DecodeTier::DimAndScalar => None,
                    },
                };

                if let Some(column_index) = single_text_column {
                    // 単一 `TEXT` キー: 借用キー（`&str`）でまず既存グループを
                    // 1 回だけ探索し、ヒットした行では所有 `String` を一切確保
                    // しない（Issue #351）。キー列は常に `Text` のはずだが、
                    // untrusted な格納済みデータに由来する不変条件のため念のため
                    // fail-closed に扱う（`as_text()` が `None` を返す＝NULL 相当
                    // として扱う）。
                    let key_value = scanned
                        .get(column_index)
                        .copied()
                        .flatten()
                        .and_then(|v| v.as_text());
                    let total_group_count = string_groups.len() + usize::from(null_group.is_some());
                    match key_value {
                        Some(key_str) => {
                            if let Some(accs) = string_groups.get_mut(key_str) {
                                // 既存グループへの累積: 探索 1 回・String 確保 0 回。
                                accumulate_row(
                                    accs,
                                    &bound.items,
                                    id,
                                    &vector,
                                    &scanned,
                                    &mut total_text_accumulator_bytes,
                                    total_group_count,
                                    total_key_bytes,
                                    &budget,
                                    &mut expr_scratch,
                                    &mut distinct_budget,
                                )?;
                            } else {
                                // 新規グループ: 予算検査 → ローカルでアキュムレータを
                                // 確保・累積 → 確定後に 1 回だけキーを所有化して挿入
                                // する（挿入後の再探索は不要）。
                                check_new_group_budget(
                                    total_group_count,
                                    &mut total_key_bytes,
                                    key_str.len(),
                                    total_text_accumulator_bytes,
                                    &budget,
                                )?;
                                let mut accs = new_accumulators(&bound.items)?;
                                accumulate_row(
                                    &mut accs,
                                    &bound.items,
                                    id,
                                    &vector,
                                    &scanned,
                                    &mut total_text_accumulator_bytes,
                                    total_group_count.saturating_add(1),
                                    total_key_bytes,
                                    &budget,
                                    &mut expr_scratch,
                                    &mut distinct_budget,
                                )?;
                                string_groups.insert(try_clone_str(key_str)?, accs);
                            }
                        }
                        None => {
                            if null_group.is_none() {
                                check_new_group_budget(
                                    total_group_count,
                                    &mut total_key_bytes,
                                    0,
                                    total_text_accumulator_bytes,
                                    &budget,
                                )?;
                                null_group = Some(new_accumulators(&bound.items)?);
                            }
                            // NULL グループは直前で存在が確定しているため、グループ数は
                            // 非 NULL グループ数＋1。
                            let group_count = string_groups.len().saturating_add(1);
                            let accs = null_group.as_mut().ok_or_else(|| {
                                accumulator_bug("null group entry disappeared after insertion")
                            })?;
                            accumulate_row(
                                accs,
                                &bound.items,
                                id,
                                &vector,
                                &scanned,
                                &mut total_text_accumulator_bytes,
                                group_count,
                                total_key_bytes,
                                &budget,
                                &mut expr_scratch,
                                &mut distinct_budget,
                            )?;
                        }
                    }
                } else {
                    // 複数キー・非 `TEXT` キー・疑似列 `id`（SQL-25 (d)・Issue #1185）:
                    // 索引経路を持たない全走査専用の `multi_groups` へ振り分ける。
                    // 各成分は `sql::order_value::extract_order_value_ref`（`sql::scan`
                    // のスカラー `ORDER BY` と共有）で列型ごとに解決する（型不一致は
                    // fail-closed の `XX000`）。
                    //
                    // 単一キー経路（`string_groups.get_mut(key_str)`）と同じく、まず
                    // 借用成分列（`scanned` から借用。所有化なし）で `multi_groups` を
                    // 検索し（[`GroupKey`] の `Borrow<dyn GroupKeyView>` impl 経由）、
                    // 既存グループへの累積だけで済む行では成分の所有化
                    // （[`scalar_key_ref_to_owned`]）を一切発生させない。新規グループが
                    // 確定した行のみ [`check_new_group_budget`] の予算検査を経てから
                    // 成分を 1 回所有化する。借用成分列自体も、`GROUP BY` 列数が束縛段
                    // （[`crate::sql::allowlist::check_group_by_column_count`]）で
                    // [`MAX_GROUP_BY_COLUMNS`] 以下へ検査済みのため固定長スタック配列
                    // で足り、行走査のたびのヒープ確保は不要。束縛段の不変条件が破れて
                    // 上限を超えていた場合は fail-closed で `accumulator_bug`
                    // （`XX000`）へ落とす。
                    let key_count = group_by.keys.len();
                    if key_count > MAX_GROUP_BY_COLUMNS {
                        return Err(accumulator_bug(
                            "GROUP BY column count exceeds MAX_GROUP_BY_COLUMNS at execution time",
                        ));
                    }
                    // Issue #1817・SQL-58: 式キーはこの行（可視性判定・本体デコード・`WHERE`・
                    // 可視性の再検査を通過済み）に限って評価する。不可視行・`WHERE` 非該当行の
                    // 値で評価エラー（`22012` 等）が起きると他テナントの行の存在が漏れるため、
                    // 評価位置をここ以前へ移してはならない。評価エラーは文全体を失敗させる
                    // （部分結果を返さない）。
                    let key_embedding: &[f32] = match tier {
                        DecodeTier::Embedding => embedding_scratch.as_slice(),
                        DecodeTier::Fast | DecodeTier::DimAndScalar => &[],
                    };
                    let mut evaluated: [Option<ExprValue<'_>>; MAX_GROUP_BY_COLUMNS] =
                        Default::default();
                    for (slot, key_expr) in evaluated.iter_mut().zip(&group_by.key_exprs) {
                        *slot = Some(key_expr.program.eval(
                            id,
                            key_embedding,
                            &scanned,
                            &mut expr_scratch,
                        )?);
                    }
                    let mut borrowed_storage: [Option<ScalarKeyRef<'_>>; MAX_GROUP_BY_COLUMNS] =
                        [None; MAX_GROUP_BY_COLUMNS];
                    let mut key_len: usize = 0;
                    for (slot, key) in borrowed_storage.iter_mut().zip(&group_by.keys) {
                        let value = match key.target {
                            BoundOrderTarget::Expr(j) => {
                                let evaluated_value =
                                    evaluated.get(j).and_then(Option::as_ref).ok_or_else(|| {
                                        accumulator_bug("GROUP BY expression key was not evaluated")
                                    })?;
                                expr_value_to_key_ref(evaluated_value, key.kind, key.collation)?
                            }
                            BoundOrderTarget::Id | BoundOrderTarget::Column(_) => {
                                extract_order_value_ref(schema, key, id, &scanned)?
                            }
                        };
                        key_len = key_len
                            .checked_add(key_component_budget_bytes(value.as_ref()))
                            .ok_or_else(|| {
                                accumulator_bug("GROUP BY key length accounting overflowed")
                            })?;
                        *slot = value;
                    }
                    let borrowed_components = borrowed_storage
                        .get(..key_count)
                        .ok_or_else(|| accumulator_bug("GROUP BY key slice out of range"))?;
                    if let Some(masks) = set_masks.as_ref() {
                        // Issue #1822・SQL-59: 和集合キーは上で 1 回だけ評価済み。セットごとに、
                        // そのセットに含まれないキー成分を NULL（`None`）にしたキーで、セット専用の
                        // 集計表へ累積する（予算は全セット合計で計上）。
                        for (set_index, mask) in masks.iter().enumerate() {
                            let mut set_components: [Option<ScalarKeyRef<'_>>;
                                MAX_GROUP_BY_COLUMNS] = [None; MAX_GROUP_BY_COLUMNS];
                            let mut set_key_len: usize = 0;
                            for (i, (dst, src)) in set_components
                                .iter_mut()
                                .zip(borrowed_components.iter())
                                .enumerate()
                            {
                                if mask.get(i).copied().unwrap_or(false) {
                                    *dst = *src;
                                    set_key_len = set_key_len
                                        .checked_add(key_component_budget_bytes(src.as_ref()))
                                        .ok_or_else(|| {
                                            accumulator_bug(
                                                "GROUP BY key length accounting overflowed",
                                            )
                                        })?;
                                }
                            }
                            let set_components =
                                set_components.get(..key_count).ok_or_else(|| {
                                    accumulator_bug("GROUP BY key slice out of range")
                                })?;
                            let groups = set_groups.get_mut(set_index).ok_or_else(|| {
                                accumulator_bug("grouping set table out of range")
                            })?;
                            accumulate_into_multi_group(
                                groups,
                                set_components,
                                set_key_len,
                                &mut set_group_total,
                                &mut total_key_bytes,
                                &mut total_text_accumulator_bytes,
                                bound,
                                id,
                                &vector,
                                &scanned,
                                &budget,
                                &mut expr_scratch,
                                &mut distinct_budget,
                            )?;
                        }
                    } else {
                        let mut group_total = multi_groups.len();
                        accumulate_into_multi_group(
                            &mut multi_groups,
                            borrowed_components,
                            key_len,
                            &mut group_total,
                            &mut total_key_bytes,
                            &mut total_text_accumulator_bytes,
                            bound,
                            id,
                            &vector,
                            &scanned,
                            &budget,
                            &mut expr_scratch,
                            &mut distinct_budget,
                        )?;
                    }
                }
            }
        }
    }

    // FINISH 段: 各グループを確定 Cell へ変換し、HAVING で絞り込む。`h.item_index`・
    // `ProjectionColumn::Aggregate.item_index` は束縛段
    // （`sql::parser::bind_group_by_clause`）が `items.len()` 範囲内であることを
    // 保証済みの内部添字だが、untrusted 入力に由来する添字アクセスを避ける
    // 方針（`.claude/rules/coding-rust.md`）に従い、ここでも `.get()` で明示的に
    // 扱い、万一の不整合は panic ではなく [`accumulator_bug`]（`XX000`）へ落とす。
    //
    // 単一 `TEXT` キーは分割前の `GroupKey::Ord`（非 NULL はバイト
    // 昇順・NULL は常に末尾）と同一の走査順にするため、`string_groups`
    // （`BTreeMap` の昇順 `into_iter`）→ `null_group` の順で連結する
    // （Issue #351。`sort-determinism-check`・決定性テストが前提とする順序を
    // 維持）。複数キー（SQL-25 (d)）は `multi_groups`（`BTreeMap<GroupKey, _>`。
    // 既に `GroupKey::Ord` の昇順）をそのまま使う。
    let total_group_count = string_groups.len()
        + usize::from(null_group.is_some())
        + multi_groups.len()
        + set_group_total;
    // 要素の先頭はセット番号（グルーピングセット以外は 0）。並び順（セット宣言順 → キー昇順）と、
    // 同じキーを持つ別セットの行（データ上の NULL と総計の NULL 等）の区別に使う。
    let group_entries: Box<dyn Iterator<Item = (usize, GroupKey, Vec<Accumulator>)>> =
        if single_text_column.is_some() {
            Box::new(
                string_groups
                    .into_iter()
                    .map(|(k, accs)| {
                        (
                            0,
                            GroupKey(vec![Some(OrderValue::Bytes(k.into_bytes()))]),
                            accs,
                        )
                    })
                    .chain(
                        null_group
                            .into_iter()
                            .map(|accs| (0, GroupKey(vec![None]), accs)),
                    ),
            )
        } else if set_masks.is_some() {
            Box::new(
                set_groups
                    .into_iter()
                    .enumerate()
                    .flat_map(|(set_index, table)| {
                        table.into_iter().map(move |(k, accs)| (set_index, k, accs))
                    }),
            )
        } else {
            Box::new(multi_groups.into_iter().map(|(k, accs)| (0, k, accs)))
        };

    finish_groups(
        group_entries,
        total_group_count,
        bound,
        schema,
        &budget,
        total_key_bytes,
        total_text_accumulator_bytes,
    )
}

/// 束縛済みのセット列（[`crate::sql::parser::BoundGroupBy::grouping_sets`]）を、セットごとの
/// 「キー所属マスク」へ変換する（Issue #1822・SQL-59）。セット数は構文段が上限検査済みだが、
/// 確保は `try_reserve_exact` で行う。キー添字の範囲外は内部不整合として `XX000`。
fn grouping_set_masks(
    group_by: &crate::sql::parser::BoundGroupBy,
) -> Result<Option<Vec<[bool; MAX_GROUP_BY_COLUMNS]>>, SqlSurfaceError> {
    let Some(sets) = group_by.grouping_sets.as_ref() else {
        return Ok(None);
    };
    let mut masks: Vec<[bool; MAX_GROUP_BY_COLUMNS]> = Vec::new();
    masks.try_reserve_exact(sets.len()).map_err(|_| {
        SqlSurfaceError::payload_too_large("GROUPING SETS allocation exceeds available memory")
    })?;
    for set in sets {
        let mut mask = [false; MAX_GROUP_BY_COLUMNS];
        for &index in set {
            if index >= group_by.keys.len() {
                return Err(accumulator_bug("grouping set index out of bounds"));
            }
            let slot = mask
                .get_mut(index)
                .ok_or_else(|| accumulator_bug("grouping set index exceeds key limit"))?;
            *slot = true;
        }
        masks.push(mask);
    }
    Ok(Some(masks))
}

/// `GROUPING(<キー>, ...)` の値（SQL-59 (1)・Issue #1823）を計算する。`keys` は引数のキー添字
/// （引数順）、`in_set` は「そのキーが現在のグルーピングセットに含まれるか」。含まれない引数 i が
/// ビット 1 で、最初の引数が最上位ビット（`n` 個なら i 番目は `1 << (n - 1 - i)`）。引数は構文段が
/// 31 個以下に制限済みのため結果は int4 に収まるが、シフト・加算は `checked_*` で行い、
/// 範囲外は内部不整合として `XX000`（panic・黙った切り詰めにしない）。
fn grouping_value(
    keys: &[usize],
    in_set: impl Fn(usize) -> Result<bool, SqlSurfaceError>,
) -> Result<i64, SqlSurfaceError> {
    let n = u32::try_from(keys.len())
        .map_err(|_| accumulator_bug("GROUPING argument count does not fit in u32"))?;
    let mut value: i64 = 0;
    for (i, &key_index) in keys.iter().enumerate() {
        if in_set(key_index)? {
            continue;
        }
        let shift = u32::try_from(i)
            .ok()
            .and_then(|i| n.checked_sub(1)?.checked_sub(i))
            .ok_or_else(|| accumulator_bug("GROUPING bit position out of range"))?;
        let bit = 1i64
            .checked_shl(shift)
            .ok_or_else(|| accumulator_bug("GROUPING bit position out of range"))?;
        value = value
            .checked_add(bit)
            .ok_or_else(|| accumulator_bug("GROUPING value overflowed"))?;
    }
    if i32::try_from(value).is_err() {
        return Err(accumulator_bug("GROUPING value exceeds int4"));
    }
    Ok(value)
}

/// 複数キー集計表 `groups` へ可視行 1 件を累積する（既存グループなら累積のみ、新規なら予算検査 →
/// 成分の所有化 → 累積 → 挿入）。通常の複数キー経路と、グルーピングセット（Issue #1822・SQL-59）の
/// セットごとの集計表が共有する。`group_total` は予算判定に使う「全表合計のグループ数」で、
/// 新規挿入のたびに加算する（グルーピングセットでは全セット合計。上限を展開後の合計に適用するため）。
/// `key_len` は `components` のうち予算計上する成分（セットに含まれるキー）のバイト数合計。
#[allow(clippy::too_many_arguments)]
fn accumulate_into_multi_group(
    groups: &mut BTreeMap<GroupKey, Vec<Accumulator>>,
    components: &[Option<ScalarKeyRef<'_>>],
    key_len: usize,
    group_total: &mut usize,
    total_key_bytes: &mut usize,
    total_text_accumulator_bytes: &mut usize,
    bound: &BoundAggregate,
    id: u64,
    vector: &RowVector<'_>,
    scanned: &[Option<row_codec::ScalarRef<'_>>],
    budget: &ResultBudget,
    expr_scratch: &mut Vec<StackValue>,
    distinct_budget: &mut crate::sql::distinct::DistinctBudget,
) -> Result<(), SqlSurfaceError> {
    let probe = BorrowedGroupKey(components);
    if let Some(accs) = groups.get_mut(&probe as &dyn GroupKeyView) {
        return accumulate_row(
            accs,
            &bound.items,
            id,
            vector,
            scanned,
            total_text_accumulator_bytes,
            *group_total,
            *total_key_bytes,
            budget,
            expr_scratch,
            distinct_budget,
        );
    }
    check_new_group_budget(
        *group_total,
        total_key_bytes,
        key_len,
        *total_text_accumulator_bytes,
        budget,
    )?;
    // 予算検査を通過した行のみ、各成分を所有化する（`try_reserve_exact` ベースの確保。
    // untrusted な格納済み TEXT 列値のサイズに対して abort し得る無条件の確保は使わない）。
    let mut key_components: Vec<Option<OrderValue>> = Vec::new();
    key_components
        .try_reserve_exact(components.len())
        .map_err(|_| {
            SqlSurfaceError::payload_too_large("GROUP BY key allocation exceeds available memory")
        })?;
    for value in components {
        key_components.push(match value {
            Some(v) => Some(scalar_key_ref_to_owned(*v)?),
            None => None,
        });
    }
    let group_key = GroupKey(key_components);
    let mut accs = new_accumulators(&bound.items)?;
    accumulate_row(
        &mut accs,
        &bound.items,
        id,
        vector,
        scanned,
        total_text_accumulator_bytes,
        group_total.saturating_add(1),
        *total_key_bytes,
        budget,
        expr_scratch,
        distinct_budget,
    )?;
    groups.insert(group_key, accs);
    *group_total = group_total.saturating_add(1);
    Ok(())
}

/// 確定したグループ表（キー昇順。[`GroupKey`] の `Ord`）から結果を組み立てる終端処理
/// （FINISH／ORDER BY／OFFSET・LIMIT／PROJECT 段）。[`execute_grouped_aggregate`]（ストレージ
/// 走査）と [`GroupedRowAccumulator`]（評価済みセル。`sql::view_buffered`・Issue #1411）が
/// 共有し、`HAVING`・`ORDER BY`・結果列の組み立てを第 2 の実装にしない。
fn finish_groups(
    group_entries: Box<dyn Iterator<Item = (usize, GroupKey, Vec<Accumulator>)>>,
    total_group_count: usize,
    bound: &BoundAggregate,
    schema: &TableSchema,
    budget: &ResultBudget,
    total_key_bytes: usize,
    total_text_accumulator_bytes: usize,
) -> Result<QueryResult, SqlSurfaceError> {
    let group_by = bound
        .group_by
        .as_ref()
        .ok_or_else(|| accumulator_bug("finish_groups called without a GROUP BY"))?;
    // Issue #1188・SQL-26: 式述語の `HAVING`・式キーの `ORDER BY` は、確定済みグループ
    // （可視行のみから作られたグループ）のキー・集計結果を並べた行ビューに対して評価する。
    // グループが 0 件なら一切評価されない（可視行 0 件でエラーにならない既存契約〔Issue #353〕）。
    let mut row_expr_scratch: Vec<StackValue> = Vec::new();
    // 第 3 要素は式キーの事前評価値（`sort_by` のクロージャは `Result` を返せないため、
    // ソート前に 1 グループ 1 回だけ評価してエラーをここで返す）。
    // `(セット番号, グループキー, 集計セル, 式キーの事前評価値)`。
    type FinishedGroup = (usize, GroupKey, Vec<Cell>, Vec<Option<OrderValue>>);
    let mut finished: Vec<FinishedGroup> = Vec::with_capacity(total_group_count);
    // 式キーの所有値（`finished` がソート完了まで全グループ分保持する）の累計見積り
    // バイト数。所有値化の前に [`OrderKeyCharge`] 経由で [`ResultBudget`] へ課金する。
    let mut order_key_bytes: usize = 0;
    // Issue #1823・SQL-59 (1): `GROUPING()` 項目の値はセット番号から決まるため、セットごとの
    // キー所属マスクを 1 回だけ作る（通常の `GROUP BY` は `None` で常に 0）。
    let set_masks = grouping_set_masks(group_by)?;
    for (set_index, key, accs) in group_entries {
        // Issue #1952: 協調的中断の確認点（グループ確定・HAVING 評価のグループごと。
        // commit 前の読み取り経路）。
        crate::interrupt::check()?;
        let mut cells: Vec<Cell> = accs
            .into_iter()
            .map(Accumulator::finish)
            .collect::<Result<Vec<_>, _>>()?;
        // 従来形の `HAVING`・式の `HAVING`／`ORDER BY`・投影が同じセルを読むよう、`finish` 直後に
        // 仮の NULL を確定値へ上書きする。
        for (item, cell) in bound.items.iter().zip(cells.iter_mut()) {
            if let crate::sql::parser::AggregateInput::GroupingKeys(keys) = &item.input {
                let in_set = |key_index: usize| -> Result<bool, SqlSurfaceError> {
                    match &set_masks {
                        None => Ok(true),
                        Some(masks) => masks
                            .get(set_index)
                            .and_then(|mask| mask.get(key_index))
                            .copied()
                            .ok_or_else(|| accumulator_bug("GROUPING key index out of bounds")),
                    }
                };
                *cell = Cell::SignedInteger(grouping_value(keys, in_set)?);
            }
        }
        let mut keep = true;
        for h in &group_by.having {
            let cell = cells
                .get(h.item_index)
                .ok_or_else(|| accumulator_bug("HAVING item_index out of bounds"))?;
            if !having_matches(cell, h.op, h.literal) {
                keep = false;
                break;
            }
        }
        let mut order_values: Vec<Option<OrderValue>> = Vec::new();
        if keep && (!group_by.having_exprs.is_empty() || !group_by.order_exprs.is_empty()) {
            (keep, order_values) = eval_group_row_exprs(
                group_by,
                schema,
                &key,
                &cells,
                &mut row_expr_scratch,
                &mut OrderKeyCharge {
                    budget,
                    group_count: total_group_count,
                    total_key_bytes,
                    total_text_bytes: total_text_accumulator_bytes,
                    order_key_bytes: &mut order_key_bytes,
                },
            )?;
        }
        if keep {
            finished.push((set_index, key, cells, order_values));
        }
    }

    // ORDER BY: 未指定時はグループキー昇順（`GroupKey` の `Ord`。NULL は末尾）。
    // 指定時は宣言順の複数キーで比較し（Issue #1185・SQL-25 (a)）、NULL 位置は
    // `sql::scan` のスカラー `ORDER BY` と同じ PostgreSQL 既定（ASC は末尾・DESC は
    // 先頭）にそろえる。全キーが同値ならグループキー昇順で決める（集計行には
    // `id` がないため、`sql::scan` の「次いで `id` 昇順」の代わり）。`sort_by`
    // のクロージャは `Result` を返せないため、`.get()` の失敗（内部不整合。到達
    // しない想定）は NULL 相当へ安全側にフォールバックする（panic させない。束縛段の
    // 保証によりそもそも到達しない防御的分岐）。`sort_by`（安定ソート）を使い、
    // `sort_unstable*` は使わない（決定性。`make sort-determinism-check`）。
    // `ORDER BY` キー部分だけの比較（タイブレークのグループキー昇順を含まない）。`WITH TIES`
    // （SQL-56 (3)・Issue #1793）の同値判定と全順序の比較が同じ実装を共有する。
    let prefix_cmp =
        |(_, ka, ca, va): &FinishedGroup, (_, kb, cb, vb): &FinishedGroup, keys: usize| {
            for order_by in group_by.order_by.iter().take(keys) {
                let ord = match order_by.target {
                    OrderTarget::GroupKey(key_index) => compare_order_key(
                        ka.0.get(key_index).and_then(Option::as_ref),
                        kb.0.get(key_index).and_then(Option::as_ref),
                        order_by.descending,
                        order_by.nulls,
                    ),
                    OrderTarget::Aggregate(idx) => {
                        let a = ca.get(idx).unwrap_or(&Cell::Null);
                        let b = cb.get(idx).unwrap_or(&Cell::Null);
                        if group_by.distinct_prefix.is_some() {
                            cmp_distinct_on_cells(a, b, order_by.descending, order_by.nulls)
                        } else {
                            cmp_cells_pg_nulls(a, b, order_by.descending, order_by.nulls)
                        }
                    }
                    // 式キー（Issue #1188）: 事前評価済みの値を PostgreSQL 既定の NULL 位置
                    // （ASC 末尾・DESC 先頭）で比較する（広域取得の式 `ORDER BY` と同じ比較器）。
                    OrderTarget::Expr(idx) => compare_order_key(
                        va.get(idx).and_then(Option::as_ref),
                        vb.get(idx).and_then(Option::as_ref),
                        order_by.descending,
                        order_by.nulls,
                    ),
                };
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
            std::cmp::Ordering::Equal
        };
    let order_keys_cmp = |a: &FinishedGroup, b: &FinishedGroup| prefix_cmp(a, b, usize::MAX);
    if group_by.order_by.is_empty() {
        // Issue #1822: グルーピングセットはセット宣言順 → キー昇順（単一セットは常に 0）。
        finished.sort_by(|(sa, ka, _, _), (sb, kb, _, _)| sa.cmp(sb).then_with(|| ka.cmp(kb)));
    } else {
        // 同じキーの別セット行（データ上の NULL と総計の NULL 等）はセット番号で決定的にする。
        finished.sort_by(|a, b| {
            order_keys_cmp(a, b)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.0.cmp(&b.0))
        });
    }
    // Issue #1952: ソート本体の比較関数内では中断しない（全順序が崩れると panic しうる）。
    // 直後に 1 回確認して以降の射影段へ進む前に期限切れを検出する。
    crate::interrupt::check()?;

    // `DISTINCT ON`: 整列順で先頭 k キーが等しい連続グループの先頭だけを残す（`OFFSET`・`LIMIT` より前）。
    if let Some(prefix) = group_by.distinct_prefix {
        finished
            .dedup_by(|later, kept| prefix_cmp(kept, later, prefix) == std::cmp::Ordering::Equal);
    }

    // Issue #916・SQL-25 (b)・TASK-209: `OFFSET` はソート確定後・`LIMIT` 適用前に
    // 適用する（グループはすでに可視行のみから構成済み〔`sql::aggregate` の
    // 走査ループが RLS を適用してから集約する〕ため、この段で読み飛ばしても RLS
    // 契約は変わらない）。`drain` の範囲は `finished.len()` でクランプし、添字
    // アクセス（`[]`）を使わない（`.claude/rules/coding-rust.md`）。直接構築経路
    // （`BoundAggregate::with_group_offset`・Issue #1198）では `limit` なしでも
    // `offset` > 0 になりうるが、本段は `limit` の有無に依存しない。
    if group_by.offset > 0 {
        let drop_to = group_by.offset.min(finished.len());
        finished.drain(..drop_to);
    }

    if let Some(limit) = group_by.limit {
        // `WITH TIES`: `limit` 件目のグループと `ORDER BY` キーが等しい後続グループも残す。
        // 数えるのは自テナントの可視行から作られたグループだけ。件数が `MAX_GROUPS` を
        // 超えたら結果を打ち切らず `54000`。
        let keep = if group_by.with_ties && !group_by.order_by.is_empty() {
            let boundary = limit.checked_sub(1).and_then(|i| finished.get(i));
            let mut keep = limit.min(finished.len());
            if let Some(boundary) = boundary {
                keep = keep.max(
                    finished
                        .iter()
                        .skip(limit)
                        .take_while(|g| order_keys_cmp(boundary, g) == std::cmp::Ordering::Equal)
                        .count()
                        .saturating_add(limit),
                );
            }
            if keep > MAX_GROUPS {
                return Err(SqlSurfaceError::payload_too_large(format!(
                    "WITH TIES result exceeds the maximum number of groups ({MAX_GROUPS})"
                )));
            }
            keep
        } else {
            limit
        };
        finished.truncate(keep);
    }

    // PROJECT 段: `bound.projection` の列順で `GroupKey`／集計結果を組み立てる。
    let columns: Vec<ColumnMeta> =
        crate::sql::aggregate::aggregate_projection_columns(bound, schema)?;

    let mut rows = Vec::with_capacity(finished.len());
    let mut project_scratch: Vec<StackValue> = Vec::new();
    // 式列が返す BYTEA／配列セルの累計見積りバイト数（結果バイト予算への課金。Issue #1592）。
    let mut computed = ComputedBytes {
        total: 0,
        copies: budget.charge_copies,
    };
    for (_, key, cells, _) in finished {
        // Issue #1952: 協調的中断の確認点（出力射影のグループごと）。
        crate::interrupt::check()?;
        let row_cells = project_row(
            bound,
            schema,
            &key,
            &cells,
            &mut project_scratch,
            &mut computed,
            &|computed| {
                budget.check(
                    total_group_count,
                    total_key_bytes,
                    total_text_accumulator_bytes
                        .saturating_add(order_key_bytes)
                        .saturating_add(computed),
                    RESULT_BUDGET_EXCEEDED_DETAIL,
                )
            },
        )?;
        rows.push(ResultRow {
            id: 0,
            score: 0.0,
            cells: row_cells,
        });
    }

    Ok(QueryResult { columns, rows })
}

/// [`project_row`] が出力行をまたいで累計する、式の結果と出力セルの見積りバイト数。
struct ComputedBytes {
    total: usize,
    /// 集計セルの複製も数えるか（[`ResultBudget`] の `charge_copies`）。
    copies: bool,
}

/// 確定済みグループ 1 件（`GROUP BY` なしは単一行）の出力セルを `bound.projection` の列順で
/// 組み立てる（PROJECT 段の唯一の実装。[`finish_groups`]・`sql::aggregate` の単一行集計・
/// [`GroupedRowAccumulator`] が共有する）。式列（[`ProjectionColumn::Expr`]。Issue #1541）は
/// グループ出力行ビュー（`GROUP BY` キー→集計項目の順。HAVING／ORDER BY の式と同じ添字系列）を
/// 行スカラーとして評価する。呼び出しは `OFFSET`／`LIMIT` 適用後の出力行に限り、式の評価
/// エラー（`22003`／`22012` 等）は可視行から作られたグループの値のみから生じるため
/// そのまま fail-closed で返す。
fn project_row(
    bound: &BoundAggregate,
    schema: &TableSchema,
    key: &GroupKey,
    cells: &[Cell],
    scratch: &mut Vec<StackValue>,
    computed: &mut ComputedBytes,
    charge: &dyn Fn(usize) -> Result<(), SqlSurfaceError>,
) -> Result<Vec<Cell>, SqlSurfaceError> {
    let group_keys: &[crate::sql::parser::BoundOrderKey] = bound
        .group_by
        .as_ref()
        .map(|g| g.keys.as_slice())
        .unwrap_or(&[]);
    let group_key_exprs: &[crate::sql::parser::BoundGroupKeyExpr] = bound
        .group_by
        .as_ref()
        .map(|g| g.key_exprs.as_slice())
        .unwrap_or(&[]);
    // 式列が参照する行ビュー列のマスク（全式列の和）。式列が無ければ行ビューは作らない。
    let mut union_mask: Option<Vec<bool>> = None;
    for col in &bound.projection {
        if let ProjectionColumn::Expr { mask, .. } = col {
            let acc = union_mask.get_or_insert_with(Vec::new);
            if acc.len() < mask.len() {
                acc.resize(mask.len(), false);
            }
            for (slot, wanted) in acc.iter_mut().zip(mask) {
                *slot |= *wanted;
            }
        }
    }
    let key_cells: Vec<Cell> = match &union_mask {
        Some(mask) => group_key_cells(group_keys, group_key_exprs, mask, schema, key)?,
        None => Vec::new(),
    };
    let scalars: Option<Vec<Option<row_codec::ScalarRef<'_>>>> = match &union_mask {
        Some(mask) => Some(group_row_scalars(&key_cells, cells, mask)?),
        None => None,
    };

    let mut row_cells = Vec::with_capacity(bound.projection.len());
    for col in &bound.projection {
        let cell = match col {
            // `key_index` は束縛段が `column_indices`（＝ `key.0`）の範囲内で
            // あることを保証済みの内部添字だが、`.get()` で明示的に扱い
            // 範囲外は fail-closed に `accumulator_bug`（`XX000`）へ落とす
            // （`.claude/rules/coding-rust.md`）。
            ProjectionColumn::GroupKey { key_index, .. } => match key.0.get(*key_index) {
                Some(Some(value)) => {
                    // 列型（疑似列 `id` は `None`）から出力セルを復元する
                    // （Issue #1185。`sql::scan` の同型列の投影と同じ variant）。
                    let target = group_keys
                        .get(*key_index)
                        .map(|k| k.target)
                        .ok_or_else(|| accumulator_bug("projection key_index has no bound key"))?;
                    let ty = match target {
                        BoundOrderTarget::Id => None,
                        // Issue #1818・SQL-58: 式キーは束縛時に確定した型情報から出力セルを復元する。
                        BoundOrderTarget::Expr(j) => {
                            let key_expr = group_key_exprs.get(j).ok_or_else(|| {
                                accumulator_bug("group key expression out of range")
                            })?;
                            row_cells.push(group_key_expr_cell(value, key_expr)?);
                            continue;
                        }
                        BoundOrderTarget::Column(index) => Some(
                            &schema
                                .columns
                                .get(index)
                                .ok_or_else(|| {
                                    accumulator_bug("group key column index out of range")
                                })?
                                .ty,
                        ),
                    };
                    order_value_to_cell(value, ty)?
                }
                Some(None) => Cell::Null,
                None => {
                    return Err(accumulator_bug(
                        "projection key_index out of bounds for GROUP BY key",
                    ))
                }
            },
            ProjectionColumn::Aggregate { item_index, .. } => {
                let cell = cells
                    .get(*item_index)
                    .ok_or_else(|| accumulator_bug("projection item_index out of bounds"))?;
                if computed.copies {
                    computed.total = computed
                        .total
                        .saturating_add(crate::sql::join::cell_payload_bytes(cell));
                    charge(computed.total)?;
                }
                cell.clone()
            }
            ProjectionColumn::Expr {
                program, result_ty, ..
            } => {
                let row_scalars = scalars
                    .as_ref()
                    .ok_or_else(|| accumulator_bug("projection expression without a row view"))?;
                let value = program.eval(0, &[], row_scalars, scratch)?;
                // 式が返したセルは型を問わず（TEXT・BYTEA・配列・JSON 等）、変換・複製の前に累計見積りを
                // 呼び出し元の `charge`（`ResultBudget::check` へグループ数・キー・TEXT 集計状態と
                // 同じプールで照会する）へ渡し、超過は `54000` で拒否する（Issue #1592。fail-closed）。
                computed.total = computed.total.saturating_add(value.estimated_cell_bytes());
                charge(computed.total)?;
                let cell = expr_value_to_cell(value, result_ty.as_ref())?;
                cell
            }
        };
        row_cells.push(cell);
    }
    Ok(row_cells)
}

/// `GROUP BY` なしの単一行集計の出力セルを組み立てる（[`project_row`] の空キー版。
/// `sql::aggregate::finish_aggregate_result` と [`GroupedRowAccumulator::finish`] が使う）。
pub(crate) fn project_ungrouped_row(
    bound: &BoundAggregate,
    schema: &TableSchema,
    cells: &[Cell],
    max_result_bytes: usize,
    text_state_bytes: usize,
    charge_copies: bool,
) -> Result<Vec<Cell>, SqlSurfaceError> {
    if bound
        .projection
        .iter()
        .any(|c| matches!(c, ProjectionColumn::GroupKey { .. }))
    {
        return Err(accumulator_bug("group key projected without GROUP BY"));
    }
    let mut scratch: Vec<StackValue> = Vec::new();
    let budget = ResultBudget::new(bound, max_result_bytes, MAX_GROUPS)?;
    let mut computed = ComputedBytes {
        total: 0,
        copies: charge_copies,
    };
    project_row(
        bound,
        schema,
        &GroupKey(Vec::new()),
        cells,
        &mut scratch,
        &mut computed,
        &|computed| {
            // 単一行は 1 グループ・キーなし。結果バイト予算は `ResultBudget` と同じ判定器で共有する。
            budget.check(
                1,
                0,
                text_state_bytes.saturating_add(computed),
                RESULT_BUDGET_EXCEEDED_DETAIL,
            )
        },
    )
}

/// 式の評価値を出力セルへ変換する（Issue #1541）。`Scalar` は束縛時に確定した結果列型に
/// 合わせて `Integer`／`BigInt` は整数セル、それ以外は浮動小数セル
/// （[`crate::sql::exec::scalar_cell_for`]。通常 SELECT・スキャンと同じ写像）。
/// 集計結果由来の式がベクトルを返すことは束縛上ありえないため `Vector` は fail-closed。
fn expr_value_to_cell(
    value: ExprValue<'_>,
    result_ty: Option<&crate::catalog::ColumnType>,
) -> Result<Cell, SqlSurfaceError> {
    Ok(match value {
        // Issue #1812: 結果型が NUMERIC の式（`coalesce(sum(bigint), 0)` 等）で整数の分岐が選ばれた
        // 場合、値は 2^53 以内の整数（束縛段が整数種別の分岐だけを通す）。scale 0 の numeric へ正確に変換する。
        ExprValue::Scalar(v)
            if matches!(result_ty, Some(crate::catalog::ColumnType::Numeric { .. })) =>
        {
            Cell::Numeric(crate::sql::udf_call::scalar_to_decimal(v)?)
        }
        ExprValue::Scalar(v) => crate::sql::exec::scalar_cell_for(v, result_ty)?,
        ExprValue::Bool(b) => Cell::Bool(b),
        ExprValue::Text(t) => Cell::Text(t.into_owned()),
        ExprValue::Date(d) => Cell::Date(d),
        ExprValue::Timestamp(t) => Cell::Timestamp(t),
        ExprValue::Time(t) => Cell::Time(t),
        ExprValue::TimestampTz(t) => Cell::TimestampTz(t),
        ExprValue::Interval(v) => Cell::Interval(v),
        ExprValue::Null => Cell::Null,
        ExprValue::Json(_) | ExprValue::JsonText(_) => {
            return Err(accumulator_bug(
                "aggregate projection expression produced a json value",
            ))
        }
        ExprValue::Numeric(d) => Cell::Numeric(d),
        ExprValue::Uuid(u) => Cell::Uuid(u),
        ExprValue::Bytes(b) => Cell::Bytes(b.into_owned()),
        ExprValue::Array(a) => Cell::Array(a),
        ExprValue::Bit(b) => Cell::Bit(b),
        ExprValue::Oid(v) => Cell::Oid(v),
        ExprValue::Reg(k, v) => crate::sql::reg_resolve::reg_cell(k, v)?,
        ExprValue::Vector(_) => {
            return Err(accumulator_bug(
                "aggregate projection expression produced a vector",
            ))
        }
    })
}

/// 評価済みの行（セル由来の `scanned`）を 1 行ずつ受け取って集計する実行器
/// （Issue #1411・TABLE-18。`sql::view_buffered` が評価後射影形ビューの本文結果に対する
/// 外側集計で使う）。ストレージを読まないため RLS・可視性判定には関与しない
/// （渡される行は呼び出し元＝本文の実行経路が参照セッションの `PolicyContext` で確定済み）。
///
/// グループ表・予算（[`MAX_GROUPS`]・グループキー累計・TEXT 集計状態・`COUNT(DISTINCT)`）・
/// 終端処理（[`finish_groups`]）はストレージ走査経路と同じ実装を共有し、`GROUP BY` なしは
/// 可視行が 0 件でも 1 行（`COUNT` は 0、他は NULL）を返す。
pub(crate) struct GroupedRowAccumulator<'a> {
    bound: &'a BoundAggregate,
    schema: &'a TableSchema,
    budget: ResultBudget,
    /// `GROUP BY` ありの集計表（キー昇順。NULL は末尾）。
    groups: BTreeMap<GroupKey, Vec<Accumulator>>,
    /// `GROUP BY` なしの単一行集計のアキュムレータ。
    single: Option<Vec<Accumulator>>,
    total_key_bytes: usize,
    total_text_accumulator_bytes: usize,
    distinct_budget: crate::sql::distinct::DistinctBudget,
    scratch: Vec<StackValue>,
    /// 文の共有バイト予算の内側で動かすか（[`Self::limit_to_shared_budget`]）。
    shared: bool,
    /// 共有予算下で、状態の見積りに現れない伸長ぶんの累計（集合・配列・グループの固定領域）。
    retained_growth_bytes: usize,
}

impl<'a> GroupedRowAccumulator<'a> {
    /// `bound` は合成スキーマ `schema`（本文の結果列と同じ並び）に束縛済みの集計。
    pub(crate) fn new(
        bound: &'a BoundAggregate,
        schema: &'a TableSchema,
        max_result_bytes: usize,
        group_limits: crate::group_by_limits::GroupByLimits,
    ) -> Result<Self, SqlSurfaceError> {
        // Issue #1823・SQL-59 (1): `GROUPING()` はビューの外側では未対応（fail-closed。グルーピング
        // セットと同じく、集計表のセット番号を持たない文脈で値を黙って作らない）。
        if bound.items.iter().any(|item| item.func.is_grouping()) {
            return Err(SqlSurfaceError::feature_not_supported(
                "GROUPING is not supported over a view",
            ));
        }
        if let Some(group_by) = bound.group_by.as_ref() {
            check_configured_column_count(group_by.keys.len(), group_limits)?;
            // Issue #1822・SQL-59: 評価後射影形ビューの外側集計はグルーピングセットの実行段を
            // 持たない。通常の `GROUP BY` として誤った行を返さないよう fail-closed で拒否する。
            if group_by.grouping_sets.is_some() {
                return Err(SqlSurfaceError::feature_not_supported(
                    "GROUPING SETS, ROLLUP and CUBE are not supported over a view",
                ));
            }
        }
        let single = if bound.group_by.is_none() {
            Some(new_accumulators(&bound.items)?)
        } else {
            None
        };
        Ok(Self {
            bound,
            schema,
            budget: ResultBudget::new(bound, max_result_bytes, group_limits.max_groups())?,
            groups: BTreeMap::new(),
            single,
            total_key_bytes: 0,
            total_text_accumulator_bytes: 0,
            distinct_budget: crate::sql::distinct::DistinctBudget::new(),
            scratch: Vec::new(),
            shared: false,
            retained_growth_bytes: 0,
        })
    }

    /// 生成時の `max_result_bytes` を文の共有バイト予算の残量として扱う。`DISTINCT` の集合・
    /// 確定時の組み立て・出力セルの複製も同じ残量で検査する（超過は `54000`）。
    pub(crate) fn limit_to_shared_budget(&mut self) {
        self.shared = true;
        self.budget.charge_copies = true;
    }

    /// 保持中の集計状態の見積りバイト数。
    fn held_bytes(&self) -> usize {
        self.budget
            .per_group_bytes
            .saturating_mul(self.groups.len().max(1))
            .saturating_add(self.total_key_bytes)
            .saturating_add(self.total_text_accumulator_bytes)
            .saturating_add(self.distinct_budget.bytes())
            .saturating_add(self.retained_growth_bytes)
    }

    /// 残量から保持中の状態を引いた量（式の評価の上限に使う）。
    pub(crate) fn room(&self) -> usize {
        self.budget
            .max_result_bytes
            .saturating_sub(self.held_bytes())
    }

    /// 共有予算下で、保持中の量＋これから確保する `add` が残量に収まるかを調べる。
    fn check_shared(&self, add: usize) -> Result<(), SqlSurfaceError> {
        if self.shared && self.held_bytes().saturating_add(add) > self.budget.max_result_bytes {
            return Err(SqlSurfaceError::payload_too_large(
                RESULT_BUDGET_EXCEEDED_DETAIL,
            ));
        }
        Ok(())
    }

    /// 1 行（`scanned` は合成スキーマ長のセル由来スカラー。`WHERE` 通過済み）を集計へ反映する。
    /// 共有バイト予算下では、キー・値の複製と集合・配列の伸長を、確保の直前に残量と照らす。
    pub(crate) fn observe(
        &mut self,
        scanned: &[Option<row_codec::ScalarRef<'_>>],
    ) -> Result<(), SqlSurfaceError> {
        if !self.shared {
            return self.observe_row(scanned);
        }
        // 共有予算下では、行の中の確保を始める前に残量と照らす（式評価の上限も同じ台帳が持つ）。
        let row = crate::sql::expr_program::RowAllocBudget::enter(self.room());
        let observed = self.observe_row(scanned);
        self.retained_growth_bytes = self.retained_growth_bytes.saturating_add(row.retained());
        drop(row);
        observed?;
        self.check_shared(0)
    }

    fn observe_row(
        &mut self,
        scanned: &[Option<row_codec::ScalarRef<'_>>],
    ) -> Result<(), SqlSurfaceError> {
        let vector = RowVector {
            dim: 0,
            values: None,
        };
        let bound = self.bound;
        let Some(group_by) = bound.group_by.as_ref() else {
            let accs = self
                .single
                .as_mut()
                .ok_or_else(|| accumulator_bug("single-row accumulators missing"))?;
            return accumulate_row(
                accs,
                &bound.items,
                0,
                &vector,
                scanned,
                &mut self.total_text_accumulator_bytes,
                1,
                0,
                &self.budget,
                &mut self.scratch,
                &mut self.distinct_budget,
            );
        };
        let key_count = group_by.keys.len();
        if key_count > MAX_GROUP_BY_COLUMNS {
            return Err(accumulator_bug(
                "GROUP BY column count exceeds MAX_GROUP_BY_COLUMNS at execution time",
            ));
        }
        let mut borrowed_storage: [Option<ScalarKeyRef<'_>>; MAX_GROUP_BY_COLUMNS] =
            [None; MAX_GROUP_BY_COLUMNS];
        let mut key_len: usize = 0;
        for (slot, key) in borrowed_storage.iter_mut().zip(&group_by.keys) {
            let value = extract_order_value_ref(self.schema, key, 0, scanned)?;
            key_len = key_len
                .checked_add(key_component_budget_bytes(value.as_ref()))
                .ok_or_else(|| accumulator_bug("GROUP BY key length accounting overflowed"))?;
            *slot = value;
        }
        let borrowed_components = borrowed_storage
            .get(..key_count)
            .ok_or_else(|| accumulator_bug("GROUP BY key slice out of range"))?;
        let probe = BorrowedGroupKey(borrowed_components);
        let group_count = self.groups.len();
        if let Some(accs) = self.groups.get_mut(&probe as &dyn GroupKeyView) {
            return accumulate_row(
                accs,
                &bound.items,
                0,
                &vector,
                scanned,
                &mut self.total_text_accumulator_bytes,
                group_count,
                self.total_key_bytes,
                &self.budget,
                &mut self.scratch,
                &mut self.distinct_budget,
            );
        }
        check_new_group_budget(
            group_count,
            &mut self.total_key_bytes,
            key_len,
            self.total_text_accumulator_bytes,
            &self.budget,
        )?;
        // グループ 1 件が持つ固定領域（キー配列・状態の配列・対応表の節点。最初の 1 件は葉 1 枚）。
        let entry = std::mem::size_of::<GroupKey>() + std::mem::size_of::<Vec<Accumulator>>();
        let group_fixed = entry
            .saturating_mul(if group_count == 0 { 12 } else { 2 })
            .saturating_add(key_count.saturating_mul(std::mem::size_of::<Option<OrderValue>>()))
            .saturating_add(
                bound
                    .items
                    .len()
                    .saturating_mul(std::mem::size_of::<Accumulator>() + GROUP_STATE_BOX_BYTES),
            );
        crate::sql::expr_program::reserve_row_growth(group_fixed, group_fixed)?;
        let mut key_components: Vec<Option<OrderValue>> = Vec::new();
        key_components
            .try_reserve_exact(borrowed_components.len())
            .map_err(|_| {
                SqlSurfaceError::payload_too_large(
                    "GROUP BY key allocation exceeds available memory",
                )
            })?;
        for value in borrowed_components {
            key_components.push(match value {
                Some(v) => Some(scalar_key_ref_to_owned(*v)?),
                None => None,
            });
        }
        let mut accs = new_accumulators(&bound.items)?;
        accumulate_row(
            &mut accs,
            &bound.items,
            0,
            &vector,
            scanned,
            &mut self.total_text_accumulator_bytes,
            group_count.saturating_add(1),
            self.total_key_bytes,
            &self.budget,
            &mut self.scratch,
            &mut self.distinct_budget,
        )?;
        self.groups.insert(GroupKey(key_components), accs);
        Ok(())
    }

    /// 集計を確定して結果を返す（`GROUP BY` ありは `HAVING`・`ORDER BY`・`OFFSET`／`LIMIT` を
    /// 適用済み。なしは 1 行）。
    pub(crate) fn finish(self) -> Result<QueryResult, SqlSurfaceError> {
        // `array_agg`／`string_agg` は、蓄えた要素を持ったまま結果を組み立てる。
        let collected: usize = self
            .single
            .iter()
            .chain(self.groups.values())
            .flatten()
            .map(Accumulator::finish_scratch_bytes)
            .fold(0, usize::saturating_add);
        // グループごとに作る確定用の行と出力行（`finish_groups`）の固定分。
        let cells = self
            .bound
            .items
            .len()
            .saturating_add(self.bound.projection.len());
        let finish_fixed = self.groups.len().saturating_mul(
            cells
                .saturating_mul(std::mem::size_of::<Cell>())
                .saturating_add(std::mem::size_of::<ResultRow>() * 2),
        );
        let collected = collected.saturating_add(finish_fixed);
        self.check_shared(collected)?;
        let shared = self.shared;
        let _limit = shared.then(|| {
            crate::sql::expr_program::LiveByteLimit::enter(Some(
                self.room().saturating_sub(collected),
            ))
        });
        let distinct_bytes = self.distinct_budget.bytes();
        let Self {
            bound,
            schema,
            budget,
            groups,
            single,
            total_key_bytes,
            total_text_accumulator_bytes,
            ..
        } = self;
        if bound.group_by.is_none() {
            let accs = single.ok_or_else(|| accumulator_bug("single-row accumulators missing"))?;
            let mut cells = Vec::with_capacity(accs.len());
            for acc in accs {
                cells.push(acc.finish()?);
            }
            let columns = crate::sql::aggregate::aggregate_projection_columns(bound, schema)?;
            // Issue #1819: `GROUP BY` なしの `HAVING` は構文段が評価後射影形ビューの外側を拒否する
            // が、`HAVING` を黙って落とす経路を残さないよう、ここでも同じ判定を当てる。
            if let Some(having) = bound.ungrouped_having.as_ref() {
                if !ungrouped_having_passes(having, schema, &cells)? {
                    return Ok(QueryResult {
                        columns,
                        rows: Vec::new(),
                    });
                }
            }
            let row_cells = project_ungrouped_row(
                bound,
                schema,
                &cells,
                budget.max_result_bytes,
                total_text_accumulator_bytes.saturating_add(if shared {
                    distinct_bytes
                } else {
                    0
                }),
                shared,
            )?;
            return Ok(QueryResult {
                columns,
                rows: vec![ResultRow {
                    id: 0,
                    score: 0.0,
                    cells: row_cells,
                }],
            });
        }
        let total_group_count = groups.len();
        finish_groups(
            Box::new(groups.into_iter().map(|(k, accs)| (0, k, accs))),
            total_group_count,
            bound,
            schema,
            &budget,
            total_key_bytes,
            total_text_accumulator_bytes.saturating_add(if shared { distinct_bytes } else { 0 }),
        )
    }
}
/// 集計文の式 `ORDER BY` キーの所有値（[`eval_group_row_exprs`] が作り、`finished` が
/// ソート完了まで全グループ分保持する）を [`ResultBudget`] へ課金する状態（Issue #1188）。
/// 長い TEXT を返す式（`concat` 等）を最大 [`MAX_GROUPS`] グループ分
/// 保持して容量上限を超えるメモリを確保させないため、所有値化の前に累計を加算し、
/// 超過は `54000`（[`RESULT_BUDGET_GROUPS_EXCEEDED_DETAIL`]。索引経路の全走査フォール
/// バック対象ではない）で拒否する。
struct OrderKeyCharge<'a> {
    budget: &'a ResultBudget,
    group_count: usize,
    total_key_bytes: usize,
    total_text_bytes: usize,
    order_key_bytes: &'a mut usize,
}

impl OrderKeyCharge<'_> {
    /// `value` の保持分（固定分＋TEXT 長）を加算して予算照合する。
    fn charge(&mut self, value: &ExprValue<'_>) -> Result<(), SqlSurfaceError> {
        let len = match value {
            ExprValue::Text(t) => t.len(),
            _ => 0,
        };
        let add = len.saturating_add(RESULT_CELL_FIXED_BYTES);
        let next = self.order_key_bytes.checked_add(add).ok_or_else(|| {
            SqlSurfaceError::payload_too_large(TEXT_BUDGET_ACCOUNTING_OVERFLOW_DETAIL)
        })?;
        let held = self.total_key_bytes.checked_add(next).ok_or_else(|| {
            SqlSurfaceError::payload_too_large(TEXT_BUDGET_ACCOUNTING_OVERFLOW_DETAIL)
        })?;
        self.budget.check(
            self.group_count,
            held,
            self.total_text_bytes,
            RESULT_BUDGET_GROUPS_EXCEEDED_DETAIL,
        )?;
        *self.order_key_bytes = next;
        Ok(())
    }
}

/// 確定済みグループ 1 件について、式述語の `HAVING`（[`BoundGroupBy::having_exprs`]）と式キーの
/// `ORDER BY`（[`BoundGroupBy::order_exprs`]）を評価する（Issue #1188・SQL-26）。戻り値は
/// `(グループを残すか, 式キーの比較値)`。`HAVING` は `Bool(true)` のグループだけを残す
/// （`false`／`NULL` は除外。PostgreSQL の 3 値論理）。評価エラー（`22012`／`22003`／`22008`
/// 等）は可視行から作られたグループの値のみから生じ、そのまま fail-closed で返す。
///
/// 行ビューは [`BoundGroupBy::group_row_mask`] が立つ列だけ値化する（`GROUP BY` キー〔`keys`〕→
/// 集計項目〔`items`〕の順。束縛側の `sql::parser::group_row_schema` と同じ添字系列）。
fn eval_group_row_exprs(
    group_by: &BoundGroupBy,
    schema: &TableSchema,
    key: &GroupKey,
    cells: &[Cell],
    scratch: &mut Vec<StackValue>,
    charge: &mut OrderKeyCharge<'_>,
) -> Result<(bool, Vec<Option<OrderValue>>), SqlSurfaceError> {
    let key_cells = group_key_cells(
        &group_by.keys,
        &group_by.key_exprs,
        &group_by.group_row_mask,
        schema,
        key,
    )?;
    let scalars = group_row_scalars(&key_cells, cells, &group_by.group_row_mask)?;

    if !having_exprs_pass(group_by, &scalars, scratch)? {
        return Ok((false, Vec::new()));
    }
    let mut order_values = Vec::with_capacity(group_by.order_exprs.len());
    for (program, kind) in &group_by.order_exprs {
        let value = program.eval(0, &[], &scalars, scratch)?;
        // 所有値化（TEXT の複製）の前に、式キーの保持分を結果予算へ課金する。
        charge.charge(&value)?;
        order_values.push(expr_value_into_order_value(
            value,
            *kind,
            // 集計文の式 `ORDER BY` は照合を運ばない（既定照合）。グループキー・集計結果が非バイト列順の
            // 照合を持つ場合の式への参照は、行ビューの列が照合を持つため式束縛が拒否する（Issue #2190）。
            crate::collation::Collation::DEFAULT,
        )?);
    }
    Ok((true, order_values))
}

/// 行ビューのスカラー `scalars` に対し、式述語の `HAVING`（[`BoundGroupBy::having_exprs`]）が
/// すべて `Bool(true)` か（`false`／`NULL` は不通過。PostgreSQL の 3 値論理）。
/// [`eval_group_row_exprs`]（グループごと）と [`ungrouped_having_passes`]（単一行）が共有する。
fn having_exprs_pass(
    group_by: &BoundGroupBy,
    scalars: &[Option<row_codec::ScalarRef<'_>>],
    scratch: &mut Vec<StackValue>,
) -> Result<bool, SqlSurfaceError> {
    for program in &group_by.having_exprs {
        match program.eval(0, &[], scalars, scratch)? {
            ExprValue::Bool(true) => {}
            ExprValue::Bool(false) | ExprValue::Null => return Ok(false),
            _ => {
                return Err(SqlSurfaceError::invalid_input(
                    "HAVING expression did not evaluate to a boolean",
                ))
            }
        }
    }
    Ok(true)
}

/// `GROUP BY` なしの `HAVING`（Issue #1819・SQL-58 (4)。[`BoundAggregate::ungrouped_having`]）を、
/// 確定済みの単一行の集計セル `cells`（`bound.items` 順）へ当てて、行を返すか判定する。
/// 従来形・式形の述語を [`finish_groups`] のグループ判定と同じ規則（`having_matches`・
/// [`having_exprs_pass`]）で評価する。`cells` は WHERE・RLS を通った可視行だけから作られた
/// ため、評価エラー（`22012`／`22003` 等）をそのまま返しても他テナントの情報は載らない。
/// `sql::aggregate::finish_aggregate_result` と [`GroupedRowAccumulator::finish`] が呼ぶ。
pub(crate) fn ungrouped_having_passes(
    having: &BoundGroupBy,
    schema: &TableSchema,
    cells: &[Cell],
) -> Result<bool, SqlSurfaceError> {
    for h in &having.having {
        let cell = cells
            .get(h.item_index)
            .ok_or_else(|| accumulator_bug("HAVING item_index out of bounds"))?;
        if !having_matches(cell, h.op, h.literal) {
            return Ok(false);
        }
    }
    if having.having_exprs.is_empty() {
        return Ok(true);
    }
    let key_cells = group_key_cells(
        &having.keys,
        &having.key_exprs,
        &having.group_row_mask,
        schema,
        &GroupKey(Vec::new()),
    )?;
    let scalars = group_row_scalars(&key_cells, cells, &having.group_row_mask)?;
    let mut scratch: Vec<StackValue> = Vec::new();
    having_exprs_pass(having, &scalars, &mut scratch)
}

/// 行ビューのキー成分を出力セルと同じ復元規則（`order_value_to_cell`）で `Cell` 化する
/// （`ENUM` はラベル文字列・疑似列 `id` は `Cell::Integer`）。`mask` が偽のキー列は値化せず
/// `Cell::Null` にする。[`eval_group_row_exprs`]（HAVING／ORDER BY の式）と [`project_row`]
/// （投影式。Issue #1541）が共有する。
fn group_key_cells(
    keys: &[crate::sql::parser::BoundOrderKey],
    key_exprs: &[crate::sql::parser::BoundGroupKeyExpr],
    mask: &[bool],
    schema: &TableSchema,
    key: &GroupKey,
) -> Result<Vec<Cell>, SqlSurfaceError> {
    let mut key_cells: Vec<Cell> = Vec::with_capacity(keys.len());
    for (i, bound_key) in keys.iter().enumerate() {
        let wanted = mask.get(i).copied().unwrap_or(false);
        let component = key.0.get(i).and_then(Option::as_ref);
        let cell = match (wanted, component) {
            (true, Some(value)) => {
                let ty = match bound_key.target {
                    BoundOrderTarget::Id => None,
                    BoundOrderTarget::Column(index) => Some(
                        &schema
                            .columns
                            .get(index)
                            .ok_or_else(|| accumulator_bug("group key column index out of range"))?
                            .ty,
                    ),
                    // Issue #1818・SQL-58: 式キーは評価時の型情報（`BoundGroupKeyExpr`）から復元する。
                    BoundOrderTarget::Expr(j) => {
                        let key_expr = key_exprs
                            .get(j)
                            .ok_or_else(|| accumulator_bug("group key expression out of range"))?;
                        key_cells.push(group_key_expr_cell(value, key_expr)?);
                        continue;
                    }
                };
                order_value_to_cell(value, ty)?
            }
            _ => Cell::Null,
        };
        key_cells.push(cell);
    }
    Ok(key_cells)
}

/// `GROUP BY` 式キー（Issue #1817・SQL-58）の比較値を、投影式と同じ結果型の写像で出力セルへ
/// 復元する（Issue #1818）。呼び出し元は [`project_row`]（SELECT の `GroupKey` 投影）と
/// [`group_key_cells`]（HAVING／ORDER BY／投影式の行ビュー）。値の種別が式の静的型と食い違う場合は
/// 束縛の不変条件違反として `XX000`（fail-closed。黙って丸めない）。
fn group_key_expr_cell(
    value: &OrderValue,
    key_expr: &crate::sql::parser::BoundGroupKeyExpr,
) -> Result<Cell, SqlSurfaceError> {
    use crate::sql::udf_call::ExprType;
    let text_of = |bytes: &[u8]| -> Result<ExprValue<'static>, SqlSurfaceError> {
        String::from_utf8(bytes.to_vec())
            .map(|s| ExprValue::Text(std::borrow::Cow::Owned(s)))
            .map_err(|_| accumulator_bug("group key expression text is not valid UTF-8"))
    };
    let evaluated = match (value, key_expr.ty) {
        (OrderValue::Float(f), ExprType::Scalar) => ExprValue::Scalar(*f),
        (OrderValue::Bytes(b), ExprType::Text) => text_of(b)?,
        (OrderValue::Collated { text, .. }, ExprType::Text) => text_of(text)?,
        (OrderValue::Bool(b), ExprType::Bool) => ExprValue::Bool(*b),
        (OrderValue::SignedInt(v), ExprType::Date) => ExprValue::Date(
            i32::try_from(*v).map_err(|_| accumulator_bug("group key DATE value out of range"))?,
        ),
        (OrderValue::SignedInt(v), ExprType::Timestamp) => ExprValue::Timestamp(*v),
        (OrderValue::SignedInt(v), ExprType::TimestampTz) => ExprValue::TimestampTz(*v),
        (OrderValue::SignedInt(v), ExprType::Time) => ExprValue::Time(*v),
        _ => {
            return Err(accumulator_bug(
                "group key expression value does not match its static type",
            ))
        }
    };
    expr_value_to_cell(evaluated, key_expr.result_ty.as_ref())
}

/// グループ出力行ビュー（`keys`→集計項目の順。束縛側 `sql::parser::group_row_schema` と同じ
/// 添字系列）の行スカラーを作る。`mask` が偽の列は値化しない（`None`）。
fn group_row_scalars<'a>(
    key_cells: &'a [Cell],
    cells: &'a [Cell],
    mask: &[bool],
) -> Result<Vec<Option<row_codec::ScalarRef<'a>>>, SqlSurfaceError> {
    let nkeys = key_cells.len();
    let mut scalars: Vec<Option<row_codec::ScalarRef<'a>>> =
        Vec::with_capacity(nkeys.saturating_add(cells.len()));
    for (i, cell) in key_cells.iter().enumerate() {
        if mask.get(i).copied().unwrap_or(false) {
            scalars.push(cell_to_scalar_ref(cell)?);
        } else {
            scalars.push(None);
        }
    }
    for (j, cell) in cells.iter().enumerate() {
        let idx = nkeys.saturating_add(j);
        if mask.get(idx).copied().unwrap_or(false) {
            scalars.push(cell_to_scalar_ref(cell)?);
        } else {
            scalars.push(None);
        }
    }
    Ok(scalars)
}

/// 集計・キーの出力セルを、式評価用の行スカラー（[`row_codec::ScalarRef`]）へ写す
/// （Issue #1188。束縛側の合成列型 `INTEGER`／`BIGINT`→`BIGINT`・`REAL`／`DOUBLE`→`DOUBLE`
/// と対応）。`COUNT`・`id` 系の `Cell::Integer(u64)` は、`WHERE`・投影の式で `id` を参照する
/// ときと同じ `f64` で正確に表現できる範囲（`2^53` 以下。
/// [`crate::sql::udf_call::id_as_finite_scalar`]）に限り受け付け、超える値は黙って丸めず
/// 同じ `22000` で拒否する（`i64` 範囲外の値も同じ扱い）。
/// 参照されない列（`group_row_mask` が偽）はそもそも本関数を通らない。
pub(crate) fn cell_to_scalar_ref(
    cell: &Cell,
) -> Result<Option<row_codec::ScalarRef<'_>>, SqlSurfaceError> {
    Ok(match cell {
        Cell::Null => None,
        Cell::Integer(v) => {
            crate::sql::udf_call::id_as_finite_scalar(*v)?;
            Some(row_codec::ScalarRef::BigInt(i64::try_from(*v).map_err(
                |_| accumulator_bug("integer within 2^53 did not fit in i64"),
            )?))
        }
        Cell::SignedInteger(v) => Some(row_codec::ScalarRef::BigInt(*v)),
        Cell::Float(v) => Some(row_codec::ScalarRef::Double(*v)),
        Cell::Text(t) => Some(row_codec::ScalarRef::Text(t.as_str())),
        Cell::Date(d) => Some(row_codec::ScalarRef::Date(*d)),
        Cell::Timestamp(t) => Some(row_codec::ScalarRef::Timestamp(*t)),
        Cell::Bool(b) => Some(row_codec::ScalarRef::Bool(*b)),
        Cell::Numeric(d) => Some(row_codec::ScalarRef::Numeric(*d)),
        Cell::Uuid(u) => Some(row_codec::ScalarRef::Uuid(*u)),
        Cell::Time(t) => Some(row_codec::ScalarRef::Time(*t)),
        Cell::TimestampTz(t) => Some(row_codec::ScalarRef::TimestampTz(*t)),
        Cell::Interval(v) => Some(row_codec::ScalarRef::Interval(*v)),
        Cell::Vector(_)
        | Cell::Bit(_)
        | Cell::Oid(_)
        | Cell::Reg { .. }
        | Cell::SparseVec(_)
        | Cell::Array(_)
        | Cell::Bytes(_)
        | Cell::Json(_)
        | Cell::Record(_)
        | Cell::RecordArray(_) => {
            return Err(accumulator_bug(
                "group row cell type is not usable in an expression",
            ))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `DISTINCT ON` の集計キーは、`-0.0` と `0.0`、NaN 同士を同値にする。
    #[test]
    fn distinct_on_cells_treat_signed_zero_and_nan_as_equal() {
        use std::cmp::Ordering;
        let cmp = |a: f64, b: f64| {
            cmp_distinct_on_cells(&Cell::Float(a), &Cell::Float(b), false, NullPlacement::Last)
        };
        assert_eq!(cmp(-0.0, 0.0), Ordering::Equal);
        assert_eq!(cmp(f64::NAN, -f64::NAN), Ordering::Equal);
        assert_eq!(cmp(-f64::NAN, f64::INFINITY), Ordering::Greater);
        let null = cmp_distinct_on_cells(
            &Cell::Float(f64::NAN),
            &Cell::Null,
            false,
            NullPlacement::Last,
        );
        assert_eq!(null, Ordering::Less);
    }

    /// Issue #1188: 式形の `HAVING`／`ORDER BY` が参照する `Cell::Integer(u64)` は、`WHERE`・
    /// 投影の式の `id` と同じ `2^53` 境界で扱う（`i64` 範囲外を含め超過は `22003`）。
    #[test]
    fn group_row_integer_cell_uses_exact_f64_boundary() {
        let exact = 1u64 << 53;
        assert!(matches!(
            cell_to_scalar_ref(&Cell::Integer(exact)),
            Ok(Some(row_codec::ScalarRef::BigInt(v))) if v == exact as i64
        ));
        for v in [exact + 1, i64::MAX as u64 + 1, u64::MAX] {
            let err = cell_to_scalar_ref(&Cell::Integer(v)).expect_err("must be rejected");
            assert_eq!(err.wire_code(), "22003", "v={v}");
        }
    }
    use crate::catalog::{ColumnDef, ColumnType, TableSchema};
    use crate::sql::allowlist::AggregateFunc;
    use crate::sql::parser::{AggregateInput, BoundAggregate, BoundAggregateItem, BoundGroupBy};
    use crate::storage::{RowInput, Storage, Visibility};
    use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

    /// 物理キー側 `tenant_id`（`key_tenant`）とヘッダ側 `tenant_id`
    /// （`header_tenant`）を意図的にずらして raw redb 書き込みする（TABLE-12 の
    /// 整合検査を検証するための専用ヘルパ。`sql::aggregate::tests` の同名ヘルパと
    /// 同じ方針。Issue #349）。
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

    fn schema_with_text_group_column() -> TableSchema {
        TableSchema::new(
            "docs",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(3), false),
                ColumnDef::new("lang", ColumnType::Text, true),
            ],
        )
    }

    fn bound_count_star_grouped_by_lang() -> BoundAggregate {
        BoundAggregate {
            table: "docs".to_string(),
            items: vec![BoundAggregateItem {
                func: AggregateFunc::Count,
                input: AggregateInput::AllVisible,
                name: "result".to_string(),
                distinct: false,
                filter: None,
            }],
            metadata_filters: Vec::new(),
            expr_filters: Vec::new(),
            expr_filter_programs: Vec::new(),
            or_filters: Vec::new(),
            rls_predicate_present: false,
            projection: vec![
                crate::sql::parser::ProjectionColumn::GroupKey {
                    key_index: 0,
                    name: "lang".to_string(),
                },
                crate::sql::parser::ProjectionColumn::Aggregate {
                    item_index: 0,
                    name: "result".to_string(),
                },
            ],
            group_by: Some(BoundGroupBy {
                key_exprs: Vec::new(),
                having_exprs: Vec::new(),
                order_exprs: Vec::new(),
                with_ties: false,
                group_row_mask: Vec::new(),
                keys: vec![crate::sql::parser::BoundOrderKey {
                    target: BoundOrderTarget::Column(1),
                    kind: OrderKind::Bytes,
                    descending: false,
                    nulls: NullPlacement::Last,
                    collation: crate::collation::Collation::DEFAULT,
                }],
                having: Vec::new(),
                order_by: Vec::new(),
                limit: None,
                offset: 0,
                result_cap: None,
                grouping_sets: None,
                distinct_prefix: None,
            }),
            ungrouped_having: None,
        }
    }

    /// Issue #916・SQL-25 (b)・TASK-209: `OFFSET` はソート確定後・`LIMIT` 適用前に
    /// 適用する（3.3 節）ことを、`ORDER BY` なし（既定のグループキー昇順ソート）の
    /// `GROUP BY` 集計で確認する。5 グループ（"a".."e"）を昇順ソート後、
    /// `OFFSET 2 LIMIT 2` は 3・4 番目（"c"・"d"）だけを返す。
    #[test]
    fn group_by_offset_skips_leading_sorted_groups_before_limit_applies() {
        let path = unique_db_path("group-by-offset-paging");
        let _guard = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        let schema = schema_with_text_group_column();
        storage.create_table(&schema).expect("create table");
        write_lang_rows(
            &storage,
            &schema,
            &[(1, "a"), (2, "b"), (3, "c"), (4, "d"), (5, "e")],
        );

        let ctx = PolicyContext::new("tenant-a").expect("valid tenant");
        use redb::ReadableDatabase;
        let read_txn = storage.db().begin_read().expect("begin_read");

        let mut bound = bound_count_star_grouped_by_lang();
        if let Some(group_by) = bound.group_by.as_mut() {
            group_by.offset = 2;
            group_by.limit = Some(2);
        }

        let result = execute_grouped_aggregate(
            &read_txn,
            &ctx,
            &schema,
            &bound,
            crate::sql::aggregate::MAX_AGGREGATE_RESULT_BYTES,
            None,
            None,
            crate::group_by_limits::GroupByLimits::default(),
        )
        .expect("grouped aggregate with OFFSET should succeed");

        let keys: Vec<&str> = result
            .rows
            .iter()
            .map(|row| match &row.cells[0] {
                Cell::Text(s) => s.as_str(),
                other => panic!("expected group key cell to be Text, got {other:?}"),
            })
            .collect();
        assert_eq!(keys, vec!["c", "d"]);
    }

    // Issue #349: TABLE-12 の整合検査（物理キー側 `tenant_id` とヘッダ側
    // `tenant_id` の不一致）が、`decode_row_for_key` 呼び出しをやめた後の
    // 明示比較でも従来どおり fail-closed（`XX000`・`SqlSurfaceError::Internal`）に
    // 拒否されることを固定する（`sql::aggregate::tests` の単一行経路と同一の
    // 回帰を `GROUP BY` 経路で検証する）。
    #[test]
    fn key_tenant_header_tenant_mismatch_is_rejected_fail_closed() {
        let path = unique_db_path("group-by-table12-mismatch");
        let _guard = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        let schema = schema_with_text_group_column();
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

        let bound = bound_count_star_grouped_by_lang();
        let err = execute_grouped_aggregate(
            &read_txn,
            &ctx,
            &schema,
            &bound,
            crate::sql::aggregate::MAX_AGGREGATE_RESULT_BYTES,
            None,
            None,
            crate::group_by_limits::GroupByLimits::default(),
        )
        .expect_err("key/header tenant mismatch must be rejected fail-closed");
        assert_eq!(err.wire_code(), "XX000");
    }

    /// [`bound_count_star_grouped_by_lang`] と同じスキーマ・グループ列だが、`MIN`/`MAX(lang)` を
    /// 集計項目に持つ `BoundAggregate`。グループキー累計バイト数（`lang` 自身）と `TEXT` 集計状態
    /// 累計バイト数（同じく `lang`）の両方が同時に発生する形。
    fn bound_min_max_grouped_by_lang() -> BoundAggregate {
        BoundAggregate {
            table: "docs".to_string(),
            items: vec![
                BoundAggregateItem {
                    func: AggregateFunc::Min,
                    input: AggregateInput::TextColumn(1),
                    name: "result_min".to_string(),
                    distinct: false,
                    filter: None,
                },
                BoundAggregateItem {
                    func: AggregateFunc::Max,
                    input: AggregateInput::TextColumn(1),
                    name: "result_max".to_string(),
                    distinct: false,
                    filter: None,
                },
            ],
            metadata_filters: Vec::new(),
            expr_filters: Vec::new(),
            expr_filter_programs: Vec::new(),
            or_filters: Vec::new(),
            rls_predicate_present: false,
            projection: vec![
                crate::sql::parser::ProjectionColumn::GroupKey {
                    key_index: 0,
                    name: "lang".to_string(),
                },
                crate::sql::parser::ProjectionColumn::Aggregate {
                    item_index: 0,
                    name: "result_min".to_string(),
                },
                crate::sql::parser::ProjectionColumn::Aggregate {
                    item_index: 1,
                    name: "result_max".to_string(),
                },
            ],
            group_by: Some(BoundGroupBy {
                key_exprs: Vec::new(),
                having_exprs: Vec::new(),
                order_exprs: Vec::new(),
                with_ties: false,
                group_row_mask: Vec::new(),
                keys: vec![crate::sql::parser::BoundOrderKey {
                    target: BoundOrderTarget::Column(1),
                    kind: OrderKind::Bytes,
                    descending: false,
                    nulls: NullPlacement::Last,
                    collation: crate::collation::Collation::DEFAULT,
                }],
                having: Vec::new(),
                order_by: Vec::new(),
                limit: None,
                offset: 0,
                result_cap: None,
                grouping_sets: None,
                distinct_prefix: None,
            }),
            ungrouped_having: None,
        }
    }

    /// `GROUP BY` ありの集計は、グループキー累計・`TEXT` 集計状態累計をそれぞれ
    /// [`MAX_GROUP_KEY_TOTAL_BYTES`]・[`MAX_TEXT_ACCUMULATOR_TOTAL_BYTES`]（各 16 MiB）で頭打ちに
    /// するだけでは、両者の合計が呼び出し元指定の結果バイト予算（`sql::cursor::
    /// MAX_CURSOR_BYTES_PER_SESSION` 相当の小さい値を模した `1`）を超えうる。[`accumulate_row`] の
    /// 合算検査が行生成中にこれを打ち切ることを固定する（[`crate::sql::scan::execute_scan_with_
    /// budget_honors_caller_supplied_cap`] と同じ検証形）。
    #[test]
    fn execute_grouped_aggregate_honors_caller_supplied_result_byte_budget() {
        let path = unique_db_path("group-by-result-budget-cap");
        let _guard = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        let schema = schema_with_text_group_column();
        storage.create_table(&schema).expect("create table");

        let write_txn = storage.db().begin_write().expect("begin_write");
        {
            let mut table = write_txn
                .open_table(crate::catalog::user_rows_table_def(
                    &crate::catalog::user_rows_table_name("docs"),
                ))
                .expect("open row table");
            let metadata = crate::row_codec::encode_scalar_columns(
                &schema,
                &[
                    crate::row_codec::Value::Null,
                    crate::row_codec::Value::Text("ja".to_string()),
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
            table
                .insert(("tenant-a", 1u64), buf.as_slice())
                .expect("insert row");
        }
        crate::storage::bump_generation_and_commit(write_txn).expect("commit");

        let ctx = PolicyContext::new("tenant-a").expect("valid tenant");
        use redb::ReadableDatabase;
        let read_txn = storage.db().begin_read().expect("begin_read");

        let bound = bound_min_max_grouped_by_lang();
        // 既定予算（`sql::aggregate::MAX_AGGREGATE_RESULT_BYTES`）では成功する。
        execute_grouped_aggregate(
            &read_txn,
            &ctx,
            &schema,
            &bound,
            crate::sql::aggregate::MAX_AGGREGATE_RESULT_BYTES,
            None,
            None,
            crate::group_by_limits::GroupByLimits::default(),
        )
        .expect("default budget should succeed");

        // 同じデータ・同じクエリでも、呼び出し元が極端に小さい予算を渡せば
        // 行生成中に打ち切られる（`sql::cursor::CursorStatement::Declare` の
        // 内側実行が `MAX_CURSOR_BYTES_PER_SESSION` を渡す経路の回帰）。
        let err = execute_grouped_aggregate(
            &read_txn,
            &ctx,
            &schema,
            &bound,
            1,
            None,
            None,
            crate::group_by_limits::GroupByLimits::default(),
        )
        .expect_err("tiny caller-supplied budget must reject before default cap");
        assert_eq!(err.wire_code(), "54000");
    }

    /// Issue #1592: 式列の `CAST(.. AS bytea)` 結果は結果バイト予算へ課金され、超過は `54000`。
    #[test]
    fn ungrouped_projection_charges_cast_bytea_to_result_budget() {
        use crate::sql::cast_value::{CastDst, CastFn, CastSrc};
        use crate::sql::udf_call::{BoundExpr, BuiltinFn};
        let expr = BoundExpr::Builtin {
            f: BuiltinFn::Cast(CastFn {
                from: CastSrc::Text,
                to: CastDst::Bytea,
            }),
            args: vec![BoundExpr::Text("abcdefgh".to_string())],
        };
        let mut bound = bound_count_star_grouped_by_lang();
        bound.group_by = None;
        bound.projection = vec![crate::sql::parser::ProjectionColumn::Expr {
            program: crate::sql::expr_program::ExprProgram::compile(&expr),
            name: "b".to_string(),
            result_ty: Some(ColumnType::Bytea),
            mask: Vec::new(),
        }];
        let schema = schema_with_text_group_column();
        let cells =
            project_ungrouped_row(&bound, &schema, &[], 1_000, 0, false).expect("within budget");
        assert!(matches!(cells.as_slice(), [Cell::Bytes(b)] if b.len() == 8));
        let err = project_ungrouped_row(&bound, &schema, &[], 8, 0, false)
            .expect_err("bytea result over the budget must be rejected");
        assert_eq!(err.wire_code(), "54000");
        // TEXT 集計状態など他の消費者と同じプールを使う: CAST 単独では上限内でも、
        // 既に消費済みのバイト数との合計が上限を超えれば拒否する。
        let per_row = ResultBudget::new(&bound, 1_000, MAX_GROUPS)
            .expect("budget")
            .per_group_bytes;
        let cap = per_row + 16; // 1 グループ分の固定分＋bytea セルの見積り（8 バイト＋固定 8 バイト）
        project_ungrouped_row(&bound, &schema, &[], cap, 0, false).expect("fits the shared pool");
        let err = project_ungrouped_row(&bound, &schema, &[], cap, 1, false)
            .expect_err("other pool consumers must count against the same budget");
        assert_eq!(err.wire_code(), "54000");
    }

    /// `(id, lang)` の行を tenant-a・Public で raw redb 書き込みする
    /// （[`schema_with_text_group_column`] 専用）。
    fn write_lang_rows(storage: &Storage, schema: &TableSchema, rows: &[(u64, &str)]) {
        let write_txn = storage.db().begin_write().expect("begin_write");
        {
            let mut table = write_txn
                .open_table(crate::catalog::user_rows_table_def(
                    &crate::catalog::user_rows_table_name("docs"),
                ))
                .expect("open row table");
            for (id, lang) in rows {
                let metadata = crate::row_codec::encode_scalar_columns(
                    schema,
                    &[
                        crate::row_codec::Value::Null,
                        crate::row_codec::Value::Text((*lang).to_string()),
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
                table
                    .insert(("tenant-a", *id), buf.as_slice())
                    .expect("insert row");
            }
        }
        crate::storage::bump_generation_and_commit(write_txn).expect("commit");
    }

    /// `TEXT` 集計を含まない `COUNT(*) ... GROUP BY lang` でも、グループ追加のたびに生成中の結果
    /// 全体（グループ数 × 1 グループあたりの固定分＋キー累計）を予算と照合する。非 `TEXT` 集計の
    /// グループ数・キー追加だけで予算を超えた場合も打ち切られることを固定する。
    ///
    /// 見積り: 投影 2 列・集計 1 項目 → 1 グループ 16＋2×8＝32 バイト。3 グループ
    /// （`ja`・`en`・`fr`、キー計 6 バイト）で 3×32＋6＝102 バイト。
    #[test]
    fn grouped_non_text_aggregate_is_bounded_by_result_budget_on_group_addition() {
        let path = unique_db_path("group-by-result-budget-non-text");
        let _guard = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        let schema = schema_with_text_group_column();
        storage.create_table(&schema).expect("create table");
        write_lang_rows(&storage, &schema, &[(1, "ja"), (2, "en"), (3, "fr")]);

        let ctx = PolicyContext::new("tenant-a").expect("valid tenant");
        use redb::ReadableDatabase;
        let read_txn = storage.db().begin_read().expect("begin_read");
        let bound = bound_count_star_grouped_by_lang();

        let ok = execute_grouped_aggregate(
            &read_txn,
            &ctx,
            &schema,
            &bound,
            102,
            None,
            None,
            crate::group_by_limits::GroupByLimits::default(),
        )
        .expect("estimate exactly at the budget must succeed");
        assert_eq!(ok.rows.len(), 3);

        let err = execute_grouped_aggregate(
            &read_txn,
            &ctx,
            &schema,
            &bound,
            101,
            None,
            None,
            crate::group_by_limits::GroupByLimits::default(),
        )
        .expect_err("adding the third group must exceed the budget");
        assert_eq!(err.wire_code(), "54000");
        // グループ追加時の超過は索引経路から全走査へのフォールバック対象
        // （走査順依存の TEXT 超過）として分類しない。
        assert!(
            !is_text_accumulator_budget_error(&err),
            "group-addition budget overflow must not trigger an index-path fallback"
        );
        assert!(
            is_text_accumulator_budget_error(&SqlSurfaceError::payload_too_large(
                RESULT_BUDGET_EXCEEDED_DETAIL
            )),
            "TEXT-growth budget overflow stays order-dependent (fallback)"
        );
    }

    /// [`ResultBudget::check`] はグループ数に比例する固定分・キー累計・`TEXT`
    /// 集計状態累計の合計で判定し、どの成分の増加でも超過を検出する。
    #[test]
    fn result_budget_counts_groups_keys_and_text_state() {
        let bound = bound_count_star_grouped_by_lang();
        let budget = ResultBudget::new(
            &bound,
            100,
            crate::group_by_limits::GroupByLimits::default().max_groups(),
        )
        .expect("budget");
        assert_eq!(budget.per_group_bytes, 32);
        let d = RESULT_BUDGET_EXCEEDED_DETAIL;
        budget.check(3, 4, 0, d).expect("3*32+4 = 100 fits");
        assert_eq!(budget.check(3, 5, 0, d).unwrap_err().wire_code(), "54000");
        assert_eq!(budget.check(3, 4, 1, d).unwrap_err().wire_code(), "54000");
        assert_eq!(budget.check(4, 0, 0, d).unwrap_err().wire_code(), "54000");
        assert_eq!(
            budget.check(usize::MAX, 0, 0, d).unwrap_err().wire_code(),
            "54000",
            "overflow must fail closed"
        );
    }

    // --- cmp_signed_to_literal（Issue #892・D8） --------------------------

    #[test]
    fn cmp_decimal_to_literal_handles_boundaries_and_fractions() {
        use std::cmp::Ordering;
        let d = |u: i128, sc: u8| crate::numeric::Decimal::from_parts(u, sc).unwrap();
        // リテラルは最短往復表現の 10 進として読むため、2^53 以下の整数で厳密に確かめる。
        let n = 1i128 << 53;
        assert_eq!(
            cmp_decimal_to_literal(&d(n, 0), 9_007_199_254_740_992.0),
            Ordering::Equal
        );
        assert_eq!(
            cmp_decimal_to_literal(&d(n - 1, 0), 9_007_199_254_740_992.0),
            Ordering::Less
        );
        assert_eq!(cmp_decimal_to_literal(&d(5, 0), 5.5), Ordering::Less);
        assert_eq!(cmp_decimal_to_literal(&d(-6, 0), -5.5), Ordering::Less);
        assert_eq!(cmp_decimal_to_literal(&d(-5, 0), -5.5), Ordering::Greater);
        assert_eq!(
            cmp_decimal_to_literal(&d(0, 0), f64::NAN),
            Ordering::Greater
        );
        assert_eq!(
            cmp_decimal_to_literal(&d(i128::MAX, 0), 1.0e39),
            Ordering::Less
        );
        assert_eq!(
            cmp_decimal_to_literal(&d(i128::MIN + 1, 0), -1.0e39),
            Ordering::Greater
        );
        assert_eq!(
            cmp_decimal_to_literal(&d(i128::MAX, 0), f64::INFINITY),
            Ordering::Less
        );
        // 値ごとに scale が異なる整数 AVG（Issue #2270）。
        assert_eq!(
            cmp_decimal_to_literal(&d(15_000_000_000_000_000, 16), 1.5),
            Ordering::Equal
        );
        assert_eq!(
            cmp_decimal_to_literal(&d(100_000_000_000_000_000_000, 20), 1.0),
            Ordering::Equal
        );
        // 極小リテラル（10^-38 未満）は符号と 0 判定で決まる。
        assert_eq!(cmp_decimal_to_literal(&d(0, 20), 1e-50), Ordering::Less);
        assert_eq!(cmp_decimal_to_literal(&d(1, 20), 1e-50), Ordering::Greater);
        assert_eq!(cmp_decimal_to_literal(&d(0, 20), -1e-50), Ordering::Greater);
        assert_eq!(cmp_decimal_to_literal(&d(-1, 20), -1e-50), Ordering::Less);
    }

    #[test]
    fn having_matches_numeric_uses_exact_comparison_at_any_scale() {
        let d =
            |u: i128, sc: u8| Cell::Numeric(crate::numeric::Decimal::from_parts(u, sc).unwrap());
        assert!(having_matches(&d(10, 0), BinOp::Gt, 9.5));
        assert!(having_matches(&d(10, 0), BinOp::Eq, 10.0));
        assert!(!having_matches(&d(10, 0), BinOp::Lt, 10.0));
        // Issue #2270: scale 非 0 も厳密比較（整数 AVG）。
        assert!(having_matches(&d(1000, 2), BinOp::Eq, 10.0));
        assert!(having_matches(
            &d(15_000_000_000_000_000, 16),
            BinOp::Ge,
            1.5
        ));
        assert!(!having_matches(
            &d(15_000_000_000_000_000, 16),
            BinOp::Gt,
            1.5
        ));
    }

    #[test]
    fn having_matches_numeric_large_integer_literal_is_exact() {
        // 2^63 は f64 で厳密に表せるが最短往復表現は丸められる。
        let d = Cell::Numeric(
            crate::numeric::Decimal::from_parts(9_223_372_036_854_775_808, 0).unwrap(),
        );
        assert!(having_matches(&d, BinOp::Eq, 9_223_372_036_854_775_808.0));
    }

    #[test]
    fn cmp_signed_to_literal_handles_exact_boundaries() {
        use std::cmp::Ordering;
        assert_eq!(cmp_signed_to_literal(0, 0.0), Ordering::Equal);
        assert_eq!(cmp_signed_to_literal(-5, -5.0), Ordering::Equal);
        // `i64::MAX` 自体は `f64` で厳密に表現できない（2^63 に丸まる）ため、
        // `f64` で厳密表現できる大きな値で境界を確認する。
        assert_eq!(
            cmp_signed_to_literal(1_000_000_000_000_000, 1_000_000_000_000_000.0),
            Ordering::Equal
        );
        // `i64::MIN`（`-2^63`）は `f64` で厳密に表現できる。
        assert_eq!(
            cmp_signed_to_literal(i64::MIN, i64::MIN as f64),
            Ordering::Equal
        );
    }

    #[test]
    fn cmp_signed_to_literal_handles_fractional_literals() {
        use std::cmp::Ordering;
        // n == floor(literal) だが literal 自体は非整数 → n < literal。
        assert_eq!(cmp_signed_to_literal(-4, -3.5), Ordering::Less);
        assert_eq!(cmp_signed_to_literal(3, 3.5), Ordering::Less);
        assert_eq!(cmp_signed_to_literal(4, 3.5), Ordering::Greater);
    }

    #[test]
    fn cmp_signed_to_literal_handles_out_of_range_literals() {
        use std::cmp::Ordering;
        // `i64` の表現域を超えるリテラルは符号だけで確定する。
        assert_eq!(cmp_signed_to_literal(i64::MAX, 1e30), Ordering::Less);
        assert_eq!(cmp_signed_to_literal(i64::MIN, -1e30), Ordering::Greater);
    }

    /// Issue #1188・codex P1: 式 `ORDER BY` キーの TEXT 所有値は、複製の前に累計が
    /// 結果予算へ課金され、超過は `54000` で拒否される（予算内なら通る）。
    #[test]
    fn order_key_charge_rejects_text_keys_exceeding_result_budget() {
        let budget = ResultBudget {
            max_groups: MAX_GROUPS,
            max_result_bytes: 1_000,
            per_group_bytes: 16,
            max_result_groups: None,
            charge_copies: false,
        };
        let long = "x".repeat(400);
        let mut held = 0usize;
        let mut charge = OrderKeyCharge {
            budget: &budget,
            group_count: 2,
            total_key_bytes: 0,
            total_text_bytes: 0,
            order_key_bytes: &mut held,
        };
        let value = ExprValue::Text(std::borrow::Cow::Borrowed(long.as_str()));
        charge.charge(&value).expect("first key fits");
        charge.charge(&value).expect("second key fits");
        let err = charge.charge(&value).expect_err("third key exceeds budget");
        assert!(matches!(err, SqlSurfaceError::PayloadTooLarge { .. }));
        // 超過した課金は累計へ反映されない。
        assert_eq!(held, 2 * (400 + RESULT_CELL_FIXED_BYTES));
    }

    #[test]
    fn cmp_signed_to_literal_rejects_nan_as_not_equal() {
        use std::cmp::Ordering;
        assert_ne!(cmp_signed_to_literal(0, f64::NAN), Ordering::Equal);
    }

    // --- cmp_cell_values（Issue #892・D9） ---------------------------------

    /// SQL-57・Issue #1805: boolean の集計結果は false < true で並ぶ。
    #[test]
    fn cmp_cell_values_orders_bool_false_before_true() {
        use std::cmp::Ordering;
        assert_eq!(
            cmp_cell_values(&Cell::Bool(false), &Cell::Bool(true)),
            Ordering::Less
        );
        assert_eq!(
            cmp_cell_values(&Cell::Bool(true), &Cell::Bool(true)),
            Ordering::Equal
        );
    }

    #[test]
    fn cmp_cell_values_orders_signed_integer_date_timestamp_and_numeric() {
        use std::cmp::Ordering;
        assert_eq!(
            cmp_cell_values(&Cell::SignedInteger(-5), &Cell::SignedInteger(3)),
            Ordering::Less
        );
        assert_eq!(
            cmp_cell_values(&Cell::Date(100), &Cell::Date(50)),
            Ordering::Greater
        );
        assert_eq!(
            cmp_cell_values(&Cell::Timestamp(1_000), &Cell::Timestamp(1_000)),
            Ordering::Equal
        );
        let a = Cell::Numeric(crate::numeric::Decimal::from_parts(150, 2).unwrap());
        let b = Cell::Numeric(crate::numeric::Decimal::from_parts(200, 2).unwrap());
        assert_eq!(cmp_cell_values(&a, &b), Ordering::Less);
        // Issue #2270: scale が異なる値も厳密に比較する（1.5@16 < 2.0@20）。
        let c =
            Cell::Numeric(crate::numeric::Decimal::from_parts(15_000_000_000_000_000, 16).unwrap());
        let e = Cell::Numeric(
            crate::numeric::Decimal::from_parts(200_000_000_000_000_000_000, 20).unwrap(),
        );
        assert_eq!(cmp_cell_values(&c, &e), Ordering::Less);
        assert_eq!(cmp_cell_values(&e, &c), Ordering::Greater);
    }

    // --- Issue #894: 新スカラー型（TABLE-13・TASK-199）の GROUP BY 経路 --------

    fn schema_with_text_group_column_and_uuid() -> TableSchema {
        TableSchema::new(
            "docs",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(3), false),
                ColumnDef::new("lang", ColumnType::Text, true),
                ColumnDef::new("ext_id", ColumnType::Uuid, true),
            ],
        )
    }

    fn bound_count_uuid_grouped_by_lang() -> BoundAggregate {
        BoundAggregate {
            table: "docs".to_string(),
            items: vec![BoundAggregateItem {
                func: AggregateFunc::Count,
                input: AggregateInput::UuidColumn(2),
                name: "result".to_string(),
                distinct: false,
                filter: None,
            }],
            metadata_filters: Vec::new(),
            expr_filters: Vec::new(),
            expr_filter_programs: Vec::new(),
            or_filters: Vec::new(),
            rls_predicate_present: false,
            projection: vec![
                crate::sql::parser::ProjectionColumn::GroupKey {
                    key_index: 0,
                    name: "lang".to_string(),
                },
                crate::sql::parser::ProjectionColumn::Aggregate {
                    item_index: 0,
                    name: "result".to_string(),
                },
            ],
            group_by: Some(BoundGroupBy {
                key_exprs: Vec::new(),
                having_exprs: Vec::new(),
                order_exprs: Vec::new(),
                with_ties: false,
                group_row_mask: Vec::new(),
                keys: vec![crate::sql::parser::BoundOrderKey {
                    target: BoundOrderTarget::Column(1),
                    kind: OrderKind::Bytes,
                    descending: false,
                    nulls: NullPlacement::Last,
                    collation: crate::collation::Collation::DEFAULT,
                }],
                having: Vec::new(),
                order_by: Vec::new(),
                limit: None,
                offset: 0,
                result_cap: None,
                grouping_sets: None,
                distinct_prefix: None,
            }),
            ungrouped_having: None,
        }
    }

    /// `GROUP BY`（`TEXT` キー）＋新型（`UUID`）集計は `derive` を通じても
    /// embedding を要求せず（`DimAndScalar` に収まる。受入条件 3）、TABLE-12
    /// のキー／ヘッダ tenant 不一致は fail-closed で拒否される（受入条件 2。
    /// `key_tenant_header_tenant_mismatch_is_rejected_fail_closed` の新型版）。
    #[test]
    fn key_tenant_header_tenant_mismatch_is_rejected_fail_closed_with_new_type_aggregate() {
        let path = unique_db_path("group-by-table12-mismatch-new-type");
        let _guard = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        let schema = schema_with_text_group_column_and_uuid();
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

        let bound = bound_count_uuid_grouped_by_lang();
        let referenced = crate::sql::aggregate::ReferencedColumns::derive(
            &schema,
            &bound.items,
            &bound.metadata_filters,
            &bound.expr_filters,
            &bound.or_filters,
            &bound
                .group_by
                .as_ref()
                .map(|g| g.column_indices())
                .unwrap_or_default(),
        );
        assert!(
            !referenced.needs_embedding(),
            "COUNT(<UUID column>) grouped by TEXT must not require embedding decode"
        );

        let err = execute_grouped_aggregate(
            &read_txn,
            &ctx,
            &schema,
            &bound,
            crate::sql::aggregate::MAX_AGGREGATE_RESULT_BYTES,
            None,
            None,
            crate::group_by_limits::GroupByLimits::default(),
        )
        .expect_err("key/header tenant mismatch must be rejected fail-closed");
        assert_eq!(err.wire_code(), "XX000");
    }

    /// 新型（`UUID`）集計付き `GROUP BY` の結果が、可視行だけから算出した値と
    /// 一致することを固定する（受入条件 1・3 の正しさの確認）。
    #[test]
    fn group_by_with_new_type_count_produces_expected_counts_per_group() {
        let path = unique_db_path("group-by-new-type-count");
        let _guard = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        let schema = schema_with_text_group_column_and_uuid();
        storage.create_table(&schema).expect("create table");

        let write_txn = storage.db().begin_write().expect("begin_write");
        {
            let mut table = write_txn
                .open_table(crate::catalog::user_rows_table_def(
                    &crate::catalog::user_rows_table_name("docs"),
                ))
                .expect("open row table");
            let rows: [(u64, &str, crate::row_codec::Value); 3] = [
                (
                    1,
                    "ja",
                    crate::row_codec::Value::Uuid(crate::uuid::Uuid::from_bytes([1u8; 16])),
                ),
                (2, "ja", crate::row_codec::Value::Null),
                (
                    3,
                    "en",
                    crate::row_codec::Value::Uuid(crate::uuid::Uuid::from_bytes([2u8; 16])),
                ),
            ];
            for (id, lang, ext_id) in rows {
                // `encode_scalar_columns` の `values` は `schema.columns` と同じ
                // 添字（`embedding` を含む）で揃える（`VECTOR` 列自体は内部で
                // スキップされ値を消費しない）。
                let metadata = crate::row_codec::encode_scalar_columns(
                    &schema,
                    &[
                        crate::row_codec::Value::Null,
                        crate::row_codec::Value::Text(lang.to_string()),
                        ext_id,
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
                table
                    .insert(("tenant-a", id), buf.as_slice())
                    .expect("insert row");
            }
        }
        crate::storage::bump_generation_and_commit(write_txn).expect("commit");

        let ctx = PolicyContext::new("tenant-a").expect("valid tenant");
        use redb::ReadableDatabase;
        let read_txn = storage.db().begin_read().expect("begin_read");

        let bound = bound_count_uuid_grouped_by_lang();
        let result = execute_grouped_aggregate(
            &read_txn,
            &ctx,
            &schema,
            &bound,
            crate::sql::aggregate::MAX_AGGREGATE_RESULT_BYTES,
            None,
            None,
            crate::group_by_limits::GroupByLimits::default(),
        )
        .expect("grouped COUNT(<UUID column>) should succeed");

        let mut counts: std::collections::BTreeMap<String, u64> = std::collections::BTreeMap::new();
        for row in &result.rows {
            let lang = match &row.cells[0] {
                Cell::Text(s) => s.clone(),
                other => panic!("unexpected group key cell: {other:?}"),
            };
            let count = match &row.cells[1] {
                Cell::Integer(n) => *n,
                other => panic!("unexpected count cell: {other:?}"),
            };
            counts.insert(lang, count);
        }
        // "ja" は 2 行あるが id=2 の ext_id が NULL のため COUNT(<UUID column>) は 1。
        assert_eq!(counts.get("ja"), Some(&1));
        assert_eq!(counts.get("en"), Some(&1));
    }
}
