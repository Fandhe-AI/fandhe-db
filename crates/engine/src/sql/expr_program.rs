//! 束縛済み式（[`crate::sql::udf_call::BoundExpr`]）を、束縛時に一度だけ平坦化したステップ列にし、
//! 行ループでは明示スタックで線形実行する（Issue #353。WHERE フィルタ・投影の `Computed` 列・
//! 集計の `ScalarExpr` が共通で使う）。
//!
//! 提供は [`ExprProgram::compile`] と [`ExprProgram::eval`] のみ。値レベルの評価規則（0 除算・
//! 非有限値の fail-closed 判定、`try_reserve_exact` 失敗時の `54000` 写像）は `sql::udf_call` を
//! 共有する。再帰版 `sql::udf_call::eval` は参照実装で、差分テストで同じ結果を検証する。
//!
//! # 評価順序の保存
//!
//! `Binary` は lhs→rhs、`Builtin`/`WasmCall` の引数は左から右へ、いずれも無条件（短絡なし）に
//! 評価する。[`compile_node`] の後行順平坦化は再帰 `eval` と評価順・エラー順が一致する。
//!
//! # 定数畳み込み（defer-on-error）
//!
//! 数値リテラルのみのスカラー算術・比較は [`try_fold_scalar`] が束縛時に 1 回だけ評価して
//! `ConstScalar`/`ConstBool` へ置換する。畳み込み中にエラーになる部分式（定数 0 除算等）は
//! 畳み込まず実行時評価に委ねる（可視行が無ければエラーが出ない既存契約を保つ）。`WasmCall` は
//! 非決定的でありうることと EXT-6 の行単位 deadline/中断契約のため畳み込まない。

use std::borrow::Cow;
use std::sync::Arc;

use crate::row_codec::ScalarRef;
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::expr_alloc_bound::{
    builtin_bound, column_arg, subtree_bound, AllocArg, MAX_VALUE_BYTES,
};
use crate::sql::udf_call::{
    self, apply_builtin, finite_scalar, id_as_finite_scalar, id_compare, map_wasm_call_error,
    BinOp, BoundExpr, BuiltinFn, ExprValue, MAX_BUILTIN_ARITY,
};
use crate::wasm_udf::WasmUdfBackend;

/// ステップ列 1 個分の命令（密な enum。`ExprProgram::eval` の行ループでは
/// `match` による線形ディスパッチのみを行い、再帰しない）。
#[derive(Debug, Clone)]
pub(crate) enum ExprStep {
    /// 定数畳み込み済みのスカラー値（数値リテラル、またはリテラルのみから
    /// なる算術部分式の畳み込み結果）。
    ConstScalar(f64),
    /// 定数畳み込み済みの真偽値（リテラルのみからなる比較部分式の畳み込み結果）。
    ConstBool(bool),
    /// 行 `id` を [`id_as_finite_scalar`] 経由でスカラー値として push する。
    PushId,
    /// 行 `id`（`u64`）と整数 `value` を `i128` で厳密比較し真偽値を push する
    /// （`BoundExpr::IdCompare`。`f64` を経由しないため `2^53` 超でも `22003` にならない）。
    IdCompare { op: BinOp, value: i128 },
    /// 相関 `EXISTS` の外側の行ごとの判定（Issue #1842）。常に `Bool` を push する。
    /// `NOT EXISTS`（Issue #1843）の否定はプローブ内で適用済み。相関 `IN`／`NOT IN`（Issue #1844）も
    /// 同じ葉に載る（名前は `EXISTS` のままだが、判定方式はプローブの `ProbeKind` が持つ）。
    CorrelatedExists(crate::sql::join::semi::CorrelatedProbeRef),
    /// 式の内側の相関スカラーサブクエリの値（Issue #1848）。外側の行ごとにプローブを引いた値
    /// （該当なしは NULL、2 件以上は `21000`）を push する。
    CorrelatedScalar(crate::sql::correlated_scalar::CorrelatedScalarRef),
    /// テーブルの `VECTOR` 列（行の `embedding`）への参照を push する。
    /// `embedding` が空スライス（`VECTOR` 列が NULL。`dim == 0`）の行では [`StackValue::Null`]、
    /// それ以外では [`StackValue::VectorRef`]（マーカーのみ。借用は保持しない）を push する
    /// （Issue #921。`sql::udf_call::eval` の `BoundExpr::VectorRef` 分岐と同じ判定）。
    /// `Cow::Borrowed(embedding)` は `ExprProgram::eval` が当該ステップを消費する時点で都度
    /// 組み立てる（Issue #352 と同じ契約。`vec_norm(embedding)` 等の読み取り専用式では確保・
    /// 複製が起きない）。[`StackValue`] が借用を保持しないため、`Vec<StackValue>` は行フックの
    /// 境界ごとに変わるライフタイム `'a` に紐付かず、行ループの外で 1 回だけ確保して使い回せる。
    PushVector,
    /// 束縛済み文字列リテラルを push する（Issue #919・SQL-26。定数畳み込み
    /// 対象外——[`try_fold_scalar`] はスカラー/真偽値のみを畳み込む——だが、
    /// リテラル自体は行に依存しないため `BoundExpr::Text` から常に 1 対 1 で
    /// 生成される）。
    ConstText(String),
    /// 行の `TEXT` 列参照を push する。スタック格納値は
    /// [`StackValue::TextColumnRef`]（マーカーのみ）で、実際の値は
    /// `ExprProgram::eval` が当該ステップを消費する時点で `row_scalars` 引数
    /// から都度解決する（[`ExprStep::PushVector`] と同じ「借用は行ループの外の
    /// 引数から都度復元する」設計）。
    PushTextColumn(usize),
    /// 定数畳み込み対象外の `DATE` 定数（対象ビヘイビア: SQL-26。Issue #920）。
    /// `date_part`／`date_trunc`／`DateToTimestamp` を `is_foldable_builtin` の
    /// 対象外にした設計判断（`udf_call::is_foldable_builtin` 参照）に合わせ、
    /// `BoundExpr::Date` リテラル自体も常にこのステップへ平坦化するだけで
    /// 畳み込みは行わない。
    ConstDate(i32),
    /// [`ExprStep::ConstDate`] の `TIMESTAMP` 版。
    ConstTimestamp(i64),
    /// `TIME` 定数（Issue #1570）。
    ConstTime(i64),
    /// `TIMESTAMPTZ` 定数（UTC マイクロ秒。Issue #1576）。
    ConstTimestampTz(i64),
    /// `INTERVAL` 定数（Issue #1581）。
    ConstInterval(crate::datetime::Interval),
    /// 行の `DATE` 列参照を push する（[`ExprStep::PushTextColumn`] と同じ
    /// 「借用は行ループの外の引数から都度復元する」設計。対象ビヘイビア:
    /// SQL-26。Issue #920）。
    PushDateColumn(usize),
    /// [`ExprStep::PushDateColumn`] の `TIMESTAMP` 版。
    PushTimestampColumn(usize),
    /// `TIME` 列参照（Issue #1570）。
    PushTimeColumn(usize),
    /// `TIMESTAMPTZ` 列参照（Issue #1576）。
    PushTimestampTzColumn(usize),
    /// `INTERVAL` 列参照（Issue #1581）。
    PushIntervalColumn(usize),
    /// 行の数値列（INTEGER/BIGINT/REAL/DOUBLE）参照を push する（Issue #1075・
    /// TABLE-16 ポインタ。`CHECK` 制約の式述語束縛でのみ生成される。
    /// [`ExprStep::PushTextColumn`] と同じ「借用は行ループの外の引数から都度
    /// 復元する」設計）。
    PushNumericColumn(usize),
    /// 組み込み関数呼び出し。arity 分（[`udf_call::builtin_signature`]）を
    /// スタックから pop し、[`apply_builtin`] へ渡す。
    Builtin(BuiltinFn),
    /// 2 項演算。rhs・lhs の順にスタックから pop し
    /// [`crate::sql::udf_call::eval_binary`] へ渡す。
    Binary(BinOp),
    /// WASM UDF 呼び出し（ABI 固定: `(Vector, Scalar) -> Scalar`。TASK-149・
    /// EXT-5）。scalar 引数（後に push された方）から先に pop する。
    WasmCall { backend: Arc<dyn WasmUdfBackend> },
    /// 定数畳み込み済みの `NULL`（対象ビヘイビア: SQL-26。Issue #921）。
    ConstNull,
    /// 無条件の前方ジャンプ（`CASE` の各 WHEN 分岐末尾）。`target` は
    /// `steps` 内の絶対インデックス。前方（`target > pc`）のみを許可し、実行が
    /// 必ず停止することを構造的に保証する（`ExprProgram::eval` の範囲検査参照）。
    Jump { target: usize },
    /// スタック先頭の Bool を pop し、`true` でなければ `target` へ飛ぶ
    /// （`CASE WHEN` の条件不成立分岐）。Bool 以外（`Null`＝UNKNOWN を含む）も
    /// 「真でない」として同様に飛ぶ。
    JumpIfNotTrue { target: usize },
    /// スタック先頭を pop せず覗き見て、`Null` でなければ値を残したまま
    /// `target` へ飛ぶ（`COALESCE` の非 NULL 早期確定）。`Null` の場合は pop せず
    /// 次の命令（通常は [`ExprStep::Pop`]）へフォールスルーする。
    JumpIfNotNull { target: usize },
    /// スタック先頭を pop して捨てる（`COALESCE` が NULL だった引数を捨てて
    /// 次の引数の評価へ進むために使う）。
    Pop,
    /// `NULLIF(lhs, rhs)`。rhs・lhs の順に pop し、[`crate::sql::udf_call::
    /// eval_nullif`] へ渡す。
    NullIf,
    /// jsonb パス演算子（`->` `->>` `#>` `#>>`。Issue #1596・TABLE-25）の部分木を、
    /// 参照実装 [`udf_call::eval_with_scalars`] でまるごと評価して 1 値を積む。
    /// jsonb は行ごとの再パースが要る重い演算で、演算子連鎖は式ノード予算で有界のため、
    /// ステップ列へ展開せず再帰評価に委ねる（差分テストが不要になり意味論も 1 実装に保てる）。
    JsonSubtree(Box<BoundExpr>),
}

impl PartialEq for ExprStep {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (ExprStep::ConstScalar(a), ExprStep::ConstScalar(b)) => a == b,
            (ExprStep::ConstBool(a), ExprStep::ConstBool(b)) => a == b,
            (ExprStep::PushId, ExprStep::PushId) => true,
            (ExprStep::PushVector, ExprStep::PushVector) => true,
            (ExprStep::ConstText(a), ExprStep::ConstText(b)) => a == b,
            (ExprStep::PushTextColumn(a), ExprStep::PushTextColumn(b)) => a == b,
            (ExprStep::ConstDate(a), ExprStep::ConstDate(b)) => a == b,
            (ExprStep::ConstTimestamp(a), ExprStep::ConstTimestamp(b)) => a == b,
            (ExprStep::ConstTime(a), ExprStep::ConstTime(b)) => a == b,
            (ExprStep::ConstTimestampTz(a), ExprStep::ConstTimestampTz(b)) => a == b,
            (ExprStep::PushTimestampTzColumn(a), ExprStep::PushTimestampTzColumn(b)) => a == b,
            (ExprStep::ConstInterval(a), ExprStep::ConstInterval(b)) => a == b,
            (ExprStep::PushIntervalColumn(a), ExprStep::PushIntervalColumn(b)) => a == b,
            (ExprStep::PushTimeColumn(a), ExprStep::PushTimeColumn(b)) => a == b,
            (ExprStep::PushDateColumn(a), ExprStep::PushDateColumn(b)) => a == b,
            (ExprStep::PushTimestampColumn(a), ExprStep::PushTimestampColumn(b)) => a == b,
            (ExprStep::PushNumericColumn(a), ExprStep::PushNumericColumn(b)) => a == b,
            (ExprStep::Builtin(a), ExprStep::Builtin(b)) => a == b,
            (ExprStep::Binary(a), ExprStep::Binary(b)) => a == b,
            // `Arc<dyn WasmUdfBackend>` は `dyn` 型のため構造的な `PartialEq` を
            // 導出できない。同一性判定は `Arc::ptr_eq`（`BoundExpr::WasmCall` の
            // 既存方針〔`udf_call.rs`〕を踏襲）。
            (ExprStep::WasmCall { backend: a }, ExprStep::WasmCall { backend: b }) => {
                Arc::ptr_eq(a, b)
            }
            (ExprStep::ConstNull, ExprStep::ConstNull) => true,
            (ExprStep::Jump { target: a }, ExprStep::Jump { target: b }) => a == b,
            (ExprStep::JumpIfNotTrue { target: a }, ExprStep::JumpIfNotTrue { target: b }) => {
                a == b
            }
            (ExprStep::JumpIfNotNull { target: a }, ExprStep::JumpIfNotNull { target: b }) => {
                a == b
            }
            (ExprStep::Pop, ExprStep::Pop) => true,
            (ExprStep::NullIf, ExprStep::NullIf) => true,
            (ExprStep::JsonSubtree(a), ExprStep::JsonSubtree(b)) => a == b,
            _ => false,
        }
    }
}

/// `ExprProgram::eval` の明示スタックが積む値表現。`ExprValue<'a>` と異なり
/// 行 embedding への借用をスタック要素の型として持たない（[`ExprStep::PushVector`]
/// 参照）。これにより `Vec<StackValue>` は行ごとに変わる借用ライフタイムに
/// 紐付かず、呼び出し元の行ループの外で 1 回だけ確保し使い回せる
/// （Issue #353: 行ごとの `Vec::new()` 確保・解放を排除する）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum StackValue {
    /// `oid` 値（Issue #4385）。
    Oid(u32),
    /// OID 別名型の値（Issue #4386）。
    Reg(crate::oid_value::RegKind, u32),
    Scalar(f64),
    Bool(bool),
    /// SQL `NULL`（Issue #919・SQL-26 の nullable TEXT 列・strict 関数の NULL
    /// 入力と、Issue #921・SQL-26 の `CASE`／`COALESCE`／`NULLIF` のいずれの
    /// 評価結果からも生じる共有 variant）。
    Null,
    /// 現在評価中の行の `embedding` への参照を表すマーカー
    /// （[`ExprStep::PushVector`] が push する）。実体は `ExprProgram::eval` の
    /// `embedding: &'a [f32]` 引数から都度解決する。
    VectorRef,
    /// 組み込み関数・二項演算が新規構築したベクトル（例: `vec_div`・
    /// vector×scalar 演算）。行データとは独立した所有データのため、そのまま
    /// スタックへ持ち回れる。
    VectorOwned(Vec<f32>),
    /// 文字列値（リテラル畳み込み・関数結果いずれも所有データ。
    /// `crate::sql::string_fn` の関数は常に新規 `String` を返すため、`Vector` の
    /// ような借用マーカーは不要）。
    Text(String),
    /// 現在評価中の行の `TEXT` 列参照を表すマーカー
    /// （[`ExprStep::PushTextColumn`] が push する）。実体は `ExprProgram::eval`
    /// の `row_scalars` 引数から都度解決する。
    TextColumnRef(usize),
    /// `DATE` 値（対象ビヘイビア: SQL-26。Issue #920）。
    Date(i32),
    /// `TIMESTAMP` 値（[`StackValue::Date`] 参照）。
    Timestamp(i64),
    /// `TIME` 値（Issue #1570）。
    Time(i64),
    /// `TIMESTAMPTZ` 値（Issue #1576）。
    TimestampTz(i64),
    /// `INTERVAL` 値（Issue #1581）。
    Interval(crate::datetime::Interval),
    /// 現在評価中の行の `DATE` 列参照を表すマーカー（[`StackValue::
    /// TextColumnRef`] と同じ「実体は行スカラービューから都度解決する」設計）。
    DateColumnRef(usize),
    /// [`StackValue::DateColumnRef`] の `TIMESTAMP` 版。
    TimestampColumnRef(usize),
    /// [`StackValue::DateColumnRef`] の `TIME` 版（Issue #1570）。
    TimeColumnRef(usize),
    /// [`StackValue::DateColumnRef`] の `TIMESTAMPTZ` 版（Issue #1576）。
    TimestampTzColumnRef(usize),
    /// [`StackValue::DateColumnRef`] の `INTERVAL` 版（Issue #1581）。
    IntervalColumnRef(usize),
    /// 現在評価中の行の数値列（INTEGER/BIGINT/REAL/DOUBLE）参照を表すマーカー
    /// （Issue #1075・TABLE-16 ポインタ。[`StackValue::TextColumnRef`] と同じ
    /// 「実体は行スカラービューから都度解決する」設計）。
    NumericColumnRef(usize),
    /// jsonb 値の正規化テキスト（[`ExprStep::JsonSubtree`] の結果。所有データ）。
    Json(String),
    /// `json`（原文保存）値の原文テキスト（Issue #2180。[`ExprStep::JsonSubtree`] の結果）。
    JsonText(String),
    /// `NUMERIC` 値（Issue #1591。`CAST` の結果・NUMERIC 列の被演算子。[`ExprStep::JsonSubtree`]
    /// と同じ再帰評価の結果として積まれる）。
    Decimal(crate::numeric::Decimal),
    /// `UUID` 値（Issue #1592。`CAST` の結果・UUID 列の被演算子。[`StackValue::Decimal`] と同じ経路）。
    Uuid(crate::uuid::Uuid),
    /// `BYTEA` 値（Issue #1592。[`StackValue::Uuid`] と同じ経路）。
    Bytes(Vec<u8>),
    /// 配列値（Issue #1592。[`StackValue::Uuid`] と同じ経路）。
    Array(crate::row_codec::ArrayValue),
    /// `BIT(n)` 値（Issue #2023。`binary_quantize` の結果。[`StackValue::Uuid`] と同じ経路）。
    Bit(crate::bit_string::BitString),
}

impl StackValue {
    /// この値が所有する可変長領域の大きさ（[`ExprProgram::eval_within`] の残量検査用）。列参照の
    /// マーカーと固定長の値は 0。variant を足したときに漏れないよう全列挙する。
    fn owned_bytes(&self) -> usize {
        match self {
            StackValue::Text(s) | StackValue::Json(s) | StackValue::JsonText(s) => s.len(),
            StackValue::Bytes(b) => b.len(),
            StackValue::VectorOwned(v) => v.len().saturating_mul(std::mem::size_of::<f32>()),
            StackValue::Array(a) => a.approx_heap_bytes(),
            StackValue::Bit(b) => usize::try_from(b.bit_len().div_ceil(8)).unwrap_or(usize::MAX),
            StackValue::Oid(_)
            | StackValue::Reg(..)
            | StackValue::Scalar(_)
            | StackValue::Bool(_)
            | StackValue::Null
            | StackValue::VectorRef
            | StackValue::TextColumnRef(_)
            | StackValue::Date(_)
            | StackValue::Timestamp(_)
            | StackValue::Time(_)
            | StackValue::TimestampTz(_)
            | StackValue::Interval(_)
            | StackValue::DateColumnRef(_)
            | StackValue::TimestampColumnRef(_)
            | StackValue::TimeColumnRef(_)
            | StackValue::TimestampTzColumnRef(_)
            | StackValue::IntervalColumnRef(_)
            | StackValue::NumericColumnRef(_)
            | StackValue::Decimal(_)
            | StackValue::Uuid(_) => 0,
        }
    }
}

thread_local! {
    /// [`LiveByteLimit`] が設定する、この文脈の式評価が持てる所有値の上限。
    static LIVE_BYTE_LIMIT: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// このスコープ内の [`ExprProgram::eval`] に上限を掛けるガード。`WHERE`・ウィンドウ・集計のように
/// 評価器の呼び出しが深い位置にある経路を、呼び出し元の 1 箇所で同じ契約にする。drop で元へ戻す。
pub(crate) struct LiveByteLimit {
    prev: Option<usize>,
}

impl LiveByteLimit {
    pub(crate) fn enter(max_live_bytes: Option<usize>) -> Self {
        LiveByteLimit {
            prev: LIVE_BYTE_LIMIT.with(|c| c.replace(max_live_bytes)),
        }
    }
}

impl Drop for LiveByteLimit {
    fn drop(&mut self) {
        LIVE_BYTE_LIMIT.with(|c| c.set(self.prev));
    }
}

/// 集計の値の複製が実際に行われた位置で呼ぶ試験用の計数（検査とは独立に置く）。
pub(crate) fn note_value_copy(bytes: usize) {
    #[cfg(test)]
    VALUE_COPY_PROBE.with(|c| c.set(c.get().saturating_add(bytes)));
    #[cfg(not(test))]
    let _ = bytes;
}

/// 共有バイト予算下で集計 1 行を処理する間の確保の台帳。
#[derive(Debug, Clone, Copy)]
struct RowBytes {
    /// 行の開始時点の残量（保持中の集計状態を引いた後）。
    room: usize,
    /// この行で確保すると申告した量の累計（一時領域も行の終わりまで数える）。
    used: usize,
    /// そのうち行を越えて残る量（集合・配列の伸長ぶんなど、状態の見積りに現れないもの）。
    retained: usize,
}

thread_local! {
    static ROW_BYTES: std::cell::Cell<Option<RowBytes>> = const { std::cell::Cell::new(None) };
}

/// このスコープ内の集計の行処理に、確保前の残量検査を掛けるガード。設定するのは
/// `sql::group_by::GroupedRowAccumulator::observe`（共有バイト予算下だけ）で、それ以外の経路では
/// [`reserve_row_alloc`] も式評価も何も変えない。drop で元へ戻す。
pub(crate) struct RowAllocBudget {
    prev: Option<RowBytes>,
    /// 式評価の上限（[`LiveByteLimit`]）も、同じスコープの終わりで元へ戻す。
    _limit: LiveByteLimit,
}

impl RowAllocBudget {
    pub(crate) fn enter(room: usize) -> Self {
        let budget = RowBytes {
            room,
            used: 0,
            retained: 0,
        };
        RowAllocBudget {
            prev: ROW_BYTES.with(|c| c.replace(Some(budget))),
            _limit: LiveByteLimit::enter(Some(room)),
        }
    }

    /// この行で状態に残ると申告された量（呼び出し元が以後の保持量へ加える）。
    pub(crate) fn retained(&self) -> usize {
        ROW_BYTES
            .with(std::cell::Cell::get)
            .map_or(0, |b| b.retained)
    }
}

impl Drop for RowAllocBudget {
    fn drop(&mut self) {
        ROW_BYTES.with(|c| c.set(self.prev));
    }
}

/// 行の台帳が有効か。
pub(crate) fn row_budget_active() -> bool {
    ROW_BYTES.with(std::cell::Cell::get).is_some()
}

/// `bytes` を確保する **直前** に呼ぶ。台帳が有効で残量を超えるなら `54000`（確保させない）。
pub(crate) fn reserve_row_alloc(bytes: usize) -> Result<(), SqlSurfaceError> {
    reserve_row_growth(bytes, 0)
}

/// [`reserve_row_alloc`] に、行を越えて残る量 `retained` の申告を加えた版。
pub(crate) fn reserve_row_growth(bytes: usize, retained: usize) -> Result<(), SqlSurfaceError> {
    ROW_BYTES.with(|c| {
        if let Some(mut budget) = c.get() {
            budget.used = budget.used.saturating_add(bytes);
            if budget.used > budget.room {
                return Err(SqlSurfaceError::payload_too_large(
                    "aggregation exceeds the shared result byte budget",
                ));
            }
            budget.retained = budget.retained.saturating_add(retained);
            c.set(Some(budget));
            // 同じ行の後続の式評価（`FILTER`）は、複製済みの量を引いた残量で抑える。
            LIVE_BYTE_LIMIT.with(|l| l.set(Some(budget.room - budget.used)));
        }
        Ok(())
    })
}

/// 要素 `slot` バイトの `Vec` へ 1 件足す直前に、伸長ぶんを申告する。
pub(crate) fn reserve_vec_push(len: usize, cap: usize, slot: usize) -> Result<(), SqlSurfaceError> {
    if !row_budget_active() || len < cap {
        return Ok(());
    }
    let new_cap = cap.saturating_mul(2).max(4);
    reserve_row_growth(
        new_cap.saturating_mul(slot),
        new_cap.saturating_sub(cap).saturating_mul(slot),
    )
}

/// 要素 `slot` バイトの `HashSet` へ新しいキーを足す直前に、表の伸長ぶんを申告する
/// （負荷率 7/8・倍々の伸長。制御バイト 1 を含む）。
pub(crate) fn reserve_set_insert(
    len: usize,
    cap: usize,
    slot: usize,
) -> Result<(), SqlSurfaceError> {
    if !row_budget_active() || len < cap {
        return Ok(());
    }
    let slot = slot.saturating_add(1);
    let buckets = cap.saturating_add(1).saturating_mul(16) / 7;
    let new_bytes = buckets.max(8).saturating_mul(slot);
    reserve_row_growth(
        new_bytes,
        new_bytes.saturating_sub(cap.saturating_mul(slot)),
    )
}

#[cfg(test)]
thread_local! {
    static VALUE_COPY_PROBE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// 記録した複製量を取り出して 0 へ戻す（試験専用）。
#[cfg(test)]
pub(crate) fn take_value_copy_probe() -> usize {
    VALUE_COPY_PROBE.with(|c| c.replace(0))
}

fn over_live_limit() -> SqlSurfaceError {
    SqlSurfaceError::payload_too_large(
        "expression evaluation exceeds the shared result byte budget",
    )
}

/// スタックが保持する所有値の合計。
fn live_bytes(stack: &[StackValue]) -> usize {
    stack
        .iter()
        .fold(0usize, |acc, v| acc.saturating_add(v.owned_bytes()))
}

/// スタックの値を関数へ渡すときの大きさ（列参照・ベクトルは行の実値を見る）。
fn stack_arg<'s>(
    v: &'s StackValue,
    embedding: &[f32],
    row_scalars: &[Option<ScalarRef<'s>>],
) -> AllocArg<'s> {
    match v {
        StackValue::Text(s) => AllocArg::of_text(s),
        StackValue::Scalar(n) => AllocArg {
            num: Some(*n),
            ..AllocArg::default()
        },
        StackValue::VectorRef => AllocArg::sized(std::mem::size_of_val(embedding)),
        StackValue::TextColumnRef(i) | StackValue::NumericColumnRef(i) => {
            column_arg(row_scalars, *i)
        }
        other => AllocArg::sized(other.owned_bytes()),
    }
}

impl ExprStep {
    /// このステップが新しく確保しうるバイト数の上界（[`ExprProgram::eval_within`] が実行前に使う）。
    fn alloc_bound<'s>(
        &self,
        stack: &'s [StackValue],
        embedding: &[f32],
        row_scalars: &[Option<ScalarRef<'s>>],
    ) -> usize {
        // 上から `depth` 番目（0 が先頭）の値。
        let peek = |depth: usize| {
            stack
                .len()
                .checked_sub(depth.saturating_add(1))
                .and_then(|i| stack.get(i))
                .map(|v| stack_arg(v, embedding, row_scalars))
                .unwrap_or_default()
        };
        match self {
            ExprStep::ConstText(s) => s.len(),
            ExprStep::Builtin(f) => {
                let arity = udf_call::builtin_signature(*f).0.len();
                let mut args = [AllocArg::default(); MAX_BUILTIN_ARITY];
                for (i, slot) in args.iter_mut().take(arity).enumerate() {
                    *slot = peek(arity - 1 - i);
                }
                builtin_bound(*f, &args)
            }
            // ベクトル演算の結果は被演算子のベクトルと同じ次元。ほかは固定長。
            ExprStep::Binary(_) => {
                let vector = |depth: usize| match stack
                    .len()
                    .checked_sub(depth + 1)
                    .and_then(|i| stack.get(i))
                {
                    Some(StackValue::VectorRef | StackValue::VectorOwned(_)) => peek(depth).bytes,
                    _ => 0,
                };
                vector(0).max(vector(1))
            }
            // 返すのは左辺。所有値は移すだけで、列参照は複製する。
            ExprStep::NullIf => match stack.len().checked_sub(2).and_then(|i| stack.get(i)) {
                Some(StackValue::TextColumnRef(i)) => column_arg(row_scalars, *i).bytes,
                _ => 0,
            },
            ExprStep::CorrelatedScalar(_) => MAX_VALUE_BYTES,
            // 部分木の評価中の保持分に、結果を積むときの複製 1 個分を足す。
            ExprStep::JsonSubtree(subtree) => {
                let (out, peak) = subtree_bound(subtree, row_scalars);
                peak.saturating_add(out)
            }
            ExprStep::ConstScalar(_)
            | ExprStep::ConstBool(_)
            | ExprStep::PushId
            | ExprStep::IdCompare { .. }
            | ExprStep::CorrelatedExists(_)
            | ExprStep::PushVector
            | ExprStep::PushTextColumn(_)
            | ExprStep::ConstDate(_)
            | ExprStep::ConstTimestamp(_)
            | ExprStep::ConstTime(_)
            | ExprStep::ConstTimestampTz(_)
            | ExprStep::ConstInterval(_)
            | ExprStep::PushDateColumn(_)
            | ExprStep::PushTimestampColumn(_)
            | ExprStep::PushTimeColumn(_)
            | ExprStep::PushTimestampTzColumn(_)
            | ExprStep::PushIntervalColumn(_)
            | ExprStep::PushNumericColumn(_)
            | ExprStep::WasmCall { .. }
            | ExprStep::ConstNull
            | ExprStep::Jump { .. }
            | ExprStep::JumpIfNotTrue { .. }
            | ExprStep::JumpIfNotNull { .. }
            | ExprStep::Pop => 0,
        }
    }
}

/// [`StackValue`] を、eval 呼び出しスコープに閉じたライフタイム `'a` を持つ
/// [`ExprValue`] へ変換する（[`apply_builtin`]・[`udf_call::eval_binary`] へ渡す
/// 直前にのみ使う。変換結果を `'a` を超えて `Vec<StackValue>` へ書き戻すことは
/// ない——書き戻しは必ず [`expr_value_to_stack`] を経由し、借用ではなく
/// マーカー／所有データへ変換し直す）。
/// [`StackValue`] を `'a`（`embedding`／`row_scalars` と共有するライフタイム）の
/// [`ExprValue`] へ変換する。`TextColumnRef` マーカーの解決はここで
/// `row_scalars` から行うため `Result` を返す（マスク外参照は
/// `udf_call::eval_with_scalars` と同じ `Internal` に写像する。fail-closed）。
fn stack_to_expr_value<'a>(
    v: StackValue,
    embedding: &'a [f32],
    row_scalars: &'a [Option<ScalarRef<'a>>],
) -> Result<ExprValue<'a>, SqlSurfaceError> {
    match v {
        StackValue::Scalar(s) => Ok(ExprValue::Scalar(s)),
        StackValue::Bool(b) => Ok(ExprValue::Bool(b)),
        StackValue::VectorRef => Ok(ExprValue::Vector(Cow::Borrowed(embedding))),
        StackValue::VectorOwned(v) => Ok(ExprValue::Vector(Cow::Owned(v))),
        StackValue::Null => Ok(ExprValue::Null),
        StackValue::Text(s) => Ok(ExprValue::Text(Cow::Owned(s))),
        StackValue::Date(d) => Ok(ExprValue::Date(d)),
        StackValue::Timestamp(t) => Ok(ExprValue::Timestamp(t)),
        StackValue::Time(t) => Ok(ExprValue::Time(t)),
        StackValue::TimestampTz(t) => Ok(ExprValue::TimestampTz(t)),
        StackValue::Interval(v) => Ok(ExprValue::Interval(v)),
        StackValue::IntervalColumnRef(index) => match row_scalars.get(index) {
            None => Err(SqlSurfaceError::Internal {
                detail: "INTERVAL column reference is outside the decoded row scalar view"
                    .to_string(),
            }),
            Some(None) => Ok(ExprValue::Null),
            Some(Some(ScalarRef::Interval(v))) => Ok(ExprValue::Interval(*v)),
            Some(Some(_)) => Err(SqlSurfaceError::Internal {
                detail: "INTERVAL column reference resolved to a non-INTERVAL row scalar value"
                    .to_string(),
            }),
        },
        StackValue::TextColumnRef(index) => match row_scalars.get(index) {
            None => Err(SqlSurfaceError::Internal {
                detail: "TEXT column reference is outside the decoded row scalar view".to_string(),
            }),
            Some(None) => Ok(ExprValue::Null),
            Some(Some(v)) => match v.as_text() {
                Some(s) => Ok(ExprValue::Text(Cow::Borrowed(s))),
                None => Err(SqlSurfaceError::Internal {
                    detail: "TEXT column reference resolved to a non-TEXT row scalar value"
                        .to_string(),
                }),
            },
        },
        StackValue::DateColumnRef(index) => match row_scalars.get(index) {
            None => Err(SqlSurfaceError::Internal {
                detail: "DATE column reference is outside the decoded row scalar view".to_string(),
            }),
            Some(None) => Ok(ExprValue::Null),
            Some(Some(ScalarRef::Date(d))) => Ok(ExprValue::Date(*d)),
            Some(Some(_)) => Err(SqlSurfaceError::Internal {
                detail: "DATE column reference resolved to a non-DATE row scalar value".to_string(),
            }),
        },
        StackValue::TimestampColumnRef(index) => match row_scalars.get(index) {
            None => Err(SqlSurfaceError::Internal {
                detail: "TIMESTAMP column reference is outside the decoded row scalar view"
                    .to_string(),
            }),
            Some(None) => Ok(ExprValue::Null),
            Some(Some(ScalarRef::Timestamp(t))) => Ok(ExprValue::Timestamp(*t)),
            Some(Some(_)) => Err(SqlSurfaceError::Internal {
                detail: "TIMESTAMP column reference resolved to a non-TIMESTAMP row scalar value"
                    .to_string(),
            }),
        },
        StackValue::TimestampTzColumnRef(index) => match row_scalars.get(index) {
            None => Err(SqlSurfaceError::Internal {
                detail: "TIMESTAMPTZ column reference is outside the decoded row scalar view"
                    .to_string(),
            }),
            Some(None) => Ok(ExprValue::Null),
            Some(Some(ScalarRef::TimestampTz(t))) => Ok(ExprValue::TimestampTz(*t)),
            Some(Some(_)) => Err(SqlSurfaceError::Internal {
                detail:
                    "TIMESTAMPTZ column reference resolved to a non-TIMESTAMPTZ row scalar value"
                        .to_string(),
            }),
        },
        StackValue::TimeColumnRef(index) => match row_scalars.get(index) {
            None => Err(SqlSurfaceError::Internal {
                detail: "TIME column reference is outside the decoded row scalar view".to_string(),
            }),
            Some(None) => Ok(ExprValue::Null),
            Some(Some(ScalarRef::Time(t))) => Ok(ExprValue::Time(*t)),
            Some(Some(_)) => Err(SqlSurfaceError::Internal {
                detail: "TIME column reference resolved to a non-TIME row scalar value".to_string(),
            }),
        },
        StackValue::Json(s) => Ok(ExprValue::Json(Cow::Owned(s))),
        StackValue::JsonText(s) => Ok(ExprValue::JsonText(Cow::Owned(s))),
        StackValue::Decimal(d) => Ok(ExprValue::Numeric(d)),
        StackValue::Uuid(u) => Ok(ExprValue::Uuid(u)),
        StackValue::Bytes(b) => Ok(ExprValue::Bytes(Cow::Owned(b))),
        StackValue::Array(a) => Ok(ExprValue::Array(a)),
        StackValue::Bit(b) => Ok(ExprValue::Bit(b)),
        StackValue::Oid(v) => Ok(ExprValue::Oid(v)),
        StackValue::Reg(k, v) => Ok(ExprValue::Reg(k, v)),
        StackValue::NumericColumnRef(index) => match row_scalars.get(index) {
            None => Err(SqlSurfaceError::Internal {
                detail: "NUMERIC column reference is outside the decoded row scalar view"
                    .to_string(),
            }),
            Some(None) => Ok(ExprValue::Null),
            Some(Some(v)) => udf_call::numeric_scalar_from_ref(v).map(ExprValue::Scalar),
        },
    }
}

/// [`ExprValue`] を [`StackValue`] へ変換する（[`stack_to_expr_value`] の逆。
/// [`apply_builtin`]・[`udf_call::eval_binary`] の評価結果をスタックへ積み戻す
/// ときに使う）。`Cow::Borrowed` は [`ExprStep::PushVector`] 以外の経路
/// （`apply_builtin`・`udf_call::eval_binary` の各実装）が生成することはなく
/// （常に `Cow::Owned` で新規構築するか `Scalar`/`Bool` を返す。`udf_call.rs`
/// 参照）、常に現在行の `embedding` を指す。そのため `Cow::Borrowed` は
/// [`StackValue::VectorRef`] マーカーへ戻して問題ない。
fn expr_value_to_stack(v: ExprValue<'_>) -> StackValue {
    match v {
        ExprValue::Scalar(s) => StackValue::Scalar(s),
        ExprValue::Bool(b) => StackValue::Bool(b),
        ExprValue::Null => StackValue::Null,
        ExprValue::Vector(Cow::Borrowed(_)) => StackValue::VectorRef,
        ExprValue::Vector(Cow::Owned(v)) => StackValue::VectorOwned(v),
        // `apply_builtin`／`udf_call::eval_binary` が返す `Text` は常に
        // `Cow::Owned`（`crate::sql::string_fn` は新規 `String` を構築する）。
        // `udf_call::eval_nullif` が `TextColumnRef` 由来の非等価オペランド
        // （`stack_to_expr_value` が返す `Cow::Borrowed`）をそのまま返す経路が
        // 追加されたため、`Cow::Borrowed` もここへ到達しうる。いずれの場合も
        // 所有化して落とす（fail-safe。`unreachable!` にはしない——
        // `.claude/rules/coding-rust.md`「panic させない」）。
        ExprValue::Text(s) => StackValue::Text(s.into_owned()),
        ExprValue::Date(d) => StackValue::Date(d),
        ExprValue::Timestamp(t) => StackValue::Timestamp(t),
        ExprValue::Time(t) => StackValue::Time(t),
        ExprValue::TimestampTz(t) => StackValue::TimestampTz(t),
        ExprValue::Interval(v) => StackValue::Interval(v),
        ExprValue::Json(j) => StackValue::Json(j.into_owned()),
        ExprValue::JsonText(j) => StackValue::JsonText(j.into_owned()),
        ExprValue::Numeric(d) => StackValue::Decimal(d),
        ExprValue::Uuid(u) => StackValue::Uuid(u),
        ExprValue::Bytes(b) => StackValue::Bytes(b.into_owned()),
        ExprValue::Array(a) => StackValue::Array(a),
        ExprValue::Bit(b) => StackValue::Bit(b),
        ExprValue::Oid(v) => StackValue::Oid(v),
        ExprValue::Reg(k, v) => StackValue::Reg(k, v),
    }
}

/// 束縛済み式 1 本をコンパイルした平坦なステップ列。束縛時（`sql::parser::bind_*`
/// 経由）に 1 回だけ構築し、行ループでは [`ExprProgram::eval`] を呼ぶだけにする
/// ことで、行ごとの再帰ツリーウォーク・enum マッチの分岐分散をなくす。
#[derive(Debug, Clone)]
pub(crate) struct ExprProgram {
    steps: Vec<ExprStep>,
    /// 実行時に値スタックが到達しうる最大深さ（コンパイル時に確定）。
    /// `ExprProgram::eval` は行ループの外で確保したスクラッチバッファを
    /// 使い回すため直接は使わないが、`steps.len()` と共に構造的な健全性の
    /// 検証（テスト）に用いる。
    pub(crate) max_stack: usize,
}

impl PartialEq for ExprProgram {
    fn eq(&self, other: &Self) -> bool {
        self.steps == other.steps && self.max_stack == other.max_stack
    }
}

/// 定数畳み込みの結果値。`ExprValue` は `Vector` variant を持つため、畳み込み
/// 対象をスカラー算術・比較のみへ構造的に限定するために専用の小さな型を使う
/// （`Vector` が生じうるかどうかを呼び出し側で判定する必要をなくす。P0
/// 「ライブラリコードで panic させない」対応・`.claude/rules/coding-rust.md`）。
enum FoldedConst {
    Scalar(f64),
    Bool(bool),
}

/// 定数畳み込みの対象を、行に依存しないスカラー算術・比較のみに限定した
/// 純粋関数（副作用なし。`ExprProgram::compile` から呼ばれる）。`IdRef`・
/// `VectorRef`・`Builtin`・`WasmCall` は行依存または非決定的なため常に
/// `None`（畳み込まない）を返す。畳み込み中の評価が `Err`（0 除算・非有限値）
/// になる場合も `None` を返し、defer-on-error を保つ（§モジュールドキュメント
/// 参照）。
fn try_fold_scalar(expr: &BoundExpr) -> Option<FoldedConst> {
    match expr {
        BoundExpr::Number(v) => Some(FoldedConst::Scalar(*v)),
        BoundExpr::Binary { op, lhs, rhs } => {
            let l = match try_fold_scalar(lhs)? {
                FoldedConst::Scalar(v) => ExprValue::Scalar(v),
                FoldedConst::Bool(b) => ExprValue::Bool(b),
            };
            let r = match try_fold_scalar(rhs)? {
                FoldedConst::Scalar(v) => ExprValue::Scalar(v),
                FoldedConst::Bool(b) => ExprValue::Bool(b),
            };
            match udf_call::eval_binary(*op, l, r).ok()? {
                ExprValue::Scalar(v) => Some(FoldedConst::Scalar(v)),
                ExprValue::Bool(b) => Some(FoldedConst::Bool(b)),
                // `l`/`r` は `try_fold_scalar` の再帰でスカラー・真偽値に限定
                // 済みのため、四則演算・比較の結果は理論上 `Vector`/`Text`/`Null`
                // になり得ない（`FoldedConst` に `Text`/`Null` 相当の variant が
                // 無いため）。`unreachable!` ではなく畳み込み対象外（`None`）
                // として fail-safe に扱う（`compile_node` は通常のステップ平坦化
                // へフォールバックする）。
                ExprValue::Vector(_)
                | ExprValue::Text(_)
                | ExprValue::Date(_)
                | ExprValue::Timestamp(_)
                | ExprValue::Time(_)
                | ExprValue::TimestampTz(_)
                | ExprValue::Interval(_)
                | ExprValue::Json(_)
                | ExprValue::JsonText(_)
                | ExprValue::Numeric(_)
                | ExprValue::Uuid(_)
                | ExprValue::Bytes(_)
                | ExprValue::Array(_)
                | ExprValue::Bit(_)
                | ExprValue::Oid(_) | ExprValue::Reg(..)
                | ExprValue::Null => None,
            }
        }
        // Issue #919・SQL-26: 文字列は `try_fold_scalar` の対象外（`FoldedConst`
        // は `Scalar`/`Bool` のみを表す型のため）。`Text`/`TextColumnRef` は
        // 常に平坦化のみ行い（`compile_node`）、定数畳み込みの最適化は行わない
        // （正しさには影響しない。§3-8 は本 Issue のスコープ外＝対象外事項）。
        BoundExpr::Builtin { f, args } => {
            // 数値スカラー関数群（SQL-26、Issue #920）のうち行に依存しない
            // ものだけを畳み込む（`udf_call::is_foldable_builtin` 参照。
            // `vec_norm` 等の Vector 引数を取る組み込みは常に `VectorRef` を
            // 引数に持つため実質畳み込み対象にならないが、念のため名前空間で
            // 明示的に除外する）。引数のいずれかが畳み込めない（行依存・
            // 非決定的）場合は `None` を返して通常のステップ平坦化へ委ねる。
            if !udf_call::is_foldable_builtin(*f) {
                return None;
            }
            let mut values: Vec<Option<ExprValue<'static>>> = Vec::with_capacity(args.len());
            for a in args {
                match try_fold_scalar(a)? {
                    FoldedConst::Scalar(v) => values.push(Some(ExprValue::Scalar(v))),
                    // 数値スカラー関数群の引数は常に Scalar のため理論上
                    // 到達しないが、`Bool` が畳み込まれてきた場合は畳み込み
                    // 対象外として defer-on-error にフォールバックする
                    // （fail-safe。`unreachable!` は使わない）。
                    FoldedConst::Bool(_) => return None,
                }
            }
            // 畳み込み中にエラーになる部分式（0 除算・非有限値等）は畳み込まず、
            // `None` を返して実行時評価に委ねる（defer-on-error。§モジュール
            // ドキュメント参照）。
            match apply_builtin(*f, &mut values).ok()? {
                ExprValue::Scalar(v) => Some(FoldedConst::Scalar(v)),
                // 数値スカラー関数群の戻り値は常に Scalar のため理論上到達
                // しないが、他の値種別が返ってきた場合も畳み込み対象外として
                // fail-safe に扱う。
                _ => None,
            }
        }
        // `Null`／`Case`／`Coalesce`／`NullIf`（対象ビヘイビア: SQL-26。Issue #921）
        // も同様に畳み込み対象に含めない。`Case`/`Coalesce` は選ばれない分岐を
        // 評価しないという実行時契約（defer-on-error）を、ジャンプ命令への
        // コンパイル（`compile_case`/`compile_coalesce`）だけで満たすため、
        // 定数畳み込みの対象を広げなくても既存の受け入れ条件（0 除算 defer）は
        // 成立する。
        // 対象ビヘイビア: SQL-26（Issue #920）。`udf_call::is_foldable_builtin`
        // が `DatePart`／`DateTrunc`／`DateToTimestamp` を対象外にした設計判断
        // （`FoldedConst` が `Scalar`／`Bool` のみを表現できる型のため）に揃え、
        // `Date`／`Timestamp` リテラル・列参照も畳み込み対象に含めない。
        BoundExpr::Text(_)
        | BoundExpr::TextColumnRef { .. }
        | BoundExpr::Date(_)
        | BoundExpr::Timestamp(_)
        | BoundExpr::Time(_)
        | BoundExpr::TimestampTz(_)
        | BoundExpr::Interval(_)
        | BoundExpr::DateColumnRef { .. }
        | BoundExpr::TimestampColumnRef { .. }
        | BoundExpr::TimeColumnRef { .. }
        | BoundExpr::TimestampTzColumnRef { .. }
        | BoundExpr::IntervalColumnRef { .. }
        // Issue #1075・TABLE-16 ポインタ: 数値列参照は行に依存するため畳み込まない
        // （`IdRef` と同じ理由。CHECK の式述語束縛でのみ生成される）。
        | BoundExpr::ColumnRef { .. }
        | BoundExpr::IdRef
        | BoundExpr::IdCompare { .. }
        | BoundExpr::CorrelatedExists(_)
        | BoundExpr::CorrelatedScalar(_)
        | BoundExpr::VectorRef
        | BoundExpr::VectorDistance { .. }
        | BoundExpr::Int8VecDistance { .. }
        | BoundExpr::HalfVecColumnRef { .. }
        | BoundExpr::HalfVecDistance { .. }
        | BoundExpr::BitColumnRef { .. }
        | BoundExpr::BitLiteral(_)
        | BoundExpr::VectorLiteral(_)
        | BoundExpr::WasmCall { .. }
        | BoundExpr::Null
        | BoundExpr::Case { .. }
        | BoundExpr::Coalesce(_)
        | BoundExpr::JsonbColumnRef { .. }
        | BoundExpr::JsonColumnRef { .. }
        | BoundExpr::Numeric(_)
        | BoundExpr::DecimalColumnRef { .. }
        | BoundExpr::BoolColumnRef { .. }
        | BoundExpr::UuidColumnRef { .. }
        | BoundExpr::ByteaColumnRef { .. }
        | BoundExpr::ArrayColumnRef { .. }
        | BoundExpr::ArrayConstructor { .. }
        | BoundExpr::ArrayIndex { .. }
        | BoundExpr::ArraySlice { .. }
        | BoundExpr::ArrayCompare { .. }
        | BoundExpr::ArrayContainment { .. }
        | BoundExpr::ArrayQuantified { .. }
        | BoundExpr::JsonTextFn(_)
        | BoundExpr::ArrayFn(_)
        | BoundExpr::JsonPathFn(_)
        | BoundExpr::JsonbLiteral(_)
        | BoundExpr::JsonAccess { .. }
        | BoundExpr::JsonFn { .. }
        | BoundExpr::JsonPredicate { .. }
        | BoundExpr::JsonModify { .. }
        | BoundExpr::IsDistinctFrom { .. }
        | BoundExpr::RegexMatch { .. }
        | BoundExpr::Like { .. }
        | BoundExpr::MinMax { .. }
        | BoundExpr::NullIf { .. } => None,
    }
}

/// `BoundExpr` を後行順（postorder）で `steps` へ平坦化する（[`ExprProgram::compile`]
/// の内部再帰）。`current_depth`／`max_stack` は実行時の値スタックの深さを
/// コンパイル時にシミュレートし、`ExprProgram::max_stack` を確定させる。
fn compile_node(
    expr: &BoundExpr,
    steps: &mut Vec<ExprStep>,
    current_depth: &mut usize,
    max_stack: &mut usize,
) {
    if let Some(folded) = try_fold_scalar(expr) {
        match folded {
            FoldedConst::Scalar(v) => steps.push(ExprStep::ConstScalar(v)),
            FoldedConst::Bool(b) => steps.push(ExprStep::ConstBool(b)),
        }
        *current_depth += 1;
        *max_stack = (*max_stack).max(*current_depth);
        return;
    }
    match expr {
        // `try_fold_scalar` が `Number` を必ず畳み込むため実行時には到達しない
        // 分岐だが、`BoundExpr` の全 variant を網羅する `match` として残す。
        BoundExpr::Number(v) => {
            steps.push(ExprStep::ConstScalar(*v));
            *current_depth += 1;
            *max_stack = (*max_stack).max(*current_depth);
        }
        BoundExpr::IdRef => {
            steps.push(ExprStep::PushId);
            *current_depth += 1;
            *max_stack = (*max_stack).max(*current_depth);
        }
        BoundExpr::IdCompare { op, value } => {
            steps.push(ExprStep::IdCompare {
                op: *op,
                value: *value,
            });
            *current_depth += 1;
            *max_stack = (*max_stack).max(*current_depth);
        }
        BoundExpr::CorrelatedExists(probe) => {
            steps.push(ExprStep::CorrelatedExists(probe.clone()));
            *current_depth += 1;
            *max_stack = (*max_stack).max(*current_depth);
        }
        BoundExpr::CorrelatedScalar(leaf) => {
            steps.push(ExprStep::CorrelatedScalar(leaf.clone()));
            *current_depth += 1;
            *max_stack = (*max_stack).max(*current_depth);
        }
        BoundExpr::VectorRef => {
            steps.push(ExprStep::PushVector);
            *current_depth += 1;
            *max_stack = (*max_stack).max(*current_depth);
        }
        BoundExpr::Text(s) => {
            steps.push(ExprStep::ConstText(s.clone()));
            *current_depth += 1;
            *max_stack = (*max_stack).max(*current_depth);
        }
        BoundExpr::TextColumnRef { index } => {
            steps.push(ExprStep::PushTextColumn(*index));
            *current_depth += 1;
            *max_stack = (*max_stack).max(*current_depth);
        }
        BoundExpr::Date(d) => {
            steps.push(ExprStep::ConstDate(*d));
            *current_depth += 1;
            *max_stack = (*max_stack).max(*current_depth);
        }
        BoundExpr::Timestamp(t) => {
            steps.push(ExprStep::ConstTimestamp(*t));
            *current_depth += 1;
            *max_stack = (*max_stack).max(*current_depth);
        }
        BoundExpr::TimestampTz(t) => {
            steps.push(ExprStep::ConstTimestampTz(*t));
            *current_depth += 1;
            *max_stack = (*max_stack).max(*current_depth);
        }
        BoundExpr::TimestampTzColumnRef { index } => {
            steps.push(ExprStep::PushTimestampTzColumn(*index));
            *current_depth += 1;
            *max_stack = (*max_stack).max(*current_depth);
        }
        BoundExpr::Interval(v) => {
            steps.push(ExprStep::ConstInterval(*v));
            *current_depth += 1;
            *max_stack = (*max_stack).max(*current_depth);
        }
        BoundExpr::IntervalColumnRef { index } => {
            steps.push(ExprStep::PushIntervalColumn(*index));
            *current_depth += 1;
            *max_stack = (*max_stack).max(*current_depth);
        }
        BoundExpr::Time(t) => {
            steps.push(ExprStep::ConstTime(*t));
            *current_depth += 1;
            *max_stack = (*max_stack).max(*current_depth);
        }
        BoundExpr::TimeColumnRef { index } => {
            steps.push(ExprStep::PushTimeColumn(*index));
            *current_depth += 1;
            *max_stack = (*max_stack).max(*current_depth);
        }
        BoundExpr::DateColumnRef { index } => {
            steps.push(ExprStep::PushDateColumn(*index));
            *current_depth += 1;
            *max_stack = (*max_stack).max(*current_depth);
        }
        BoundExpr::TimestampColumnRef { index } => {
            steps.push(ExprStep::PushTimestampColumn(*index));
            *current_depth += 1;
            *max_stack = (*max_stack).max(*current_depth);
        }
        BoundExpr::ColumnRef { index } => {
            steps.push(ExprStep::PushNumericColumn(*index));
            *current_depth += 1;
            *max_stack = (*max_stack).max(*current_depth);
        }
        // `NUMERIC`／`BOOLEAN` 列と NUMERIC 定数（Issue #1591）も、専用ステップを増やさず
        // 参照実装 `eval_with_scalars` の部分木評価に委ねる（意味論を 1 実装に保つ）。
        BoundExpr::JsonbColumnRef { .. }
        | BoundExpr::JsonColumnRef { .. }
        | BoundExpr::Numeric(_)
        | BoundExpr::DecimalColumnRef { .. }
        | BoundExpr::HalfVecColumnRef { .. }
        | BoundExpr::HalfVecDistance { .. }
        | BoundExpr::BitColumnRef { .. }
        | BoundExpr::BitLiteral(_)
        | BoundExpr::BoolColumnRef { .. }
        | BoundExpr::UuidColumnRef { .. }
        | BoundExpr::ByteaColumnRef { .. }
        | BoundExpr::ArrayColumnRef { .. }
        | BoundExpr::ArrayConstructor { .. }
        | BoundExpr::ArrayIndex { .. }
        | BoundExpr::ArraySlice { .. }
        | BoundExpr::ArrayCompare { .. }
        | BoundExpr::ArrayContainment { .. }
        | BoundExpr::ArrayQuantified { .. }
        | BoundExpr::JsonTextFn(_)
        | BoundExpr::ArrayFn(_)
        | BoundExpr::JsonPathFn(_)
        | BoundExpr::JsonbLiteral(_)
        | BoundExpr::JsonAccess { .. }
        | BoundExpr::JsonFn { .. }
        | BoundExpr::JsonPredicate { .. }
        | BoundExpr::JsonModify { .. }
        // `IS [NOT] DISTINCT FROM`（SQL-54。Issue #1783）は NULL 判定を先に行う専用評価の
        // ため、段コンパイルせず木評価（`udf_call::eval_with_scalars`）へ委ねる。
        | BoundExpr::IsDistinctFrom { .. }
        // 正規表現マッチ（SQL-55。Issue #1787）はコンパイル済みマッチャを持つため同様に木評価へ委ねる。
        | BoundExpr::RegexMatch { .. }
        // 式左辺の `LIKE`（SQL-54。Issue #1782）も同様に木評価へ委ねる。
        | BoundExpr::Like { .. }
        // `GREATEST`／`LEAST`（SQL-65。Issue #1909）は可変長引数を畳み込む専用評価
        // （`udf_call::fold_min_max`）を 1 箇所に保つため木評価へ委ねる。
        | BoundExpr::MinMax { .. }
        // 距離式（SQL-74 (1)・Issue #2036）は行の embedding を直接読む専用評価のため木評価へ委ねる。
        | BoundExpr::VectorDistance { .. }
        | BoundExpr::Int8VecDistance { .. }
        // ベクトルリテラル（SQL-72 (1)・Issue #2011）も木評価に委ねる（距離関数の引数）。
        | BoundExpr::VectorLiteral(_) => {
            steps.push(ExprStep::JsonSubtree(Box::new(expr.clone())));
            *current_depth += 1;
            *max_stack = (*max_stack).max(*current_depth);
        }
        BoundExpr::Builtin { f, args } => {
            for a in args {
                compile_node(a, steps, current_depth, max_stack);
            }
            steps.push(ExprStep::Builtin(*f));
            *current_depth = current_depth.saturating_sub(args.len()).saturating_add(1);
            *max_stack = (*max_stack).max(*current_depth);
        }
        BoundExpr::Binary { op, lhs, rhs } => {
            compile_node(lhs, steps, current_depth, max_stack);
            compile_node(rhs, steps, current_depth, max_stack);
            steps.push(ExprStep::Binary(*op));
            *current_depth = current_depth.saturating_sub(2).saturating_add(1);
            *max_stack = (*max_stack).max(*current_depth);
        }
        BoundExpr::WasmCall { backend, args, .. } => {
            // ABI 固定（`bind_call` が保証）: args[0] = Vector, args[1] = Scalar。
            // 再帰 `eval` は `eval_vector_arg(args, 0, ...)` の後に
            // `eval_scalar_arg(args, 1, ...)` を呼ぶ（左→右）ため、同じ順で
            // push する。
            if let Some(vector_arg) = args.first() {
                compile_node(vector_arg, steps, current_depth, max_stack);
            }
            if let Some(scalar_arg) = args.get(1) {
                compile_node(scalar_arg, steps, current_depth, max_stack);
            }
            steps.push(ExprStep::WasmCall {
                backend: Arc::clone(backend),
            });
            // 束縛段（`bind_call`）が args.len() == 2 を保証する。ここで args が
            // 2 要素に満たない場合でも push 済みステップ数分だけ減算する
            // （負方向へ折り込まず `saturating_sub` で 0 未満にしない）。
            *current_depth = current_depth
                .saturating_sub(args.len().min(2))
                .saturating_add(1);
            *max_stack = (*max_stack).max(*current_depth);
        }
        BoundExpr::Null => {
            steps.push(ExprStep::ConstNull);
            *current_depth += 1;
            *max_stack = (*max_stack).max(*current_depth);
        }
        BoundExpr::Case { whens, else_result } => {
            compile_case(whens, else_result, steps, current_depth, max_stack);
        }
        BoundExpr::Coalesce(args) => {
            compile_coalesce(args, steps, current_depth, max_stack);
        }
        BoundExpr::NullIf { lhs, rhs } => {
            compile_node(lhs, steps, current_depth, max_stack);
            compile_node(rhs, steps, current_depth, max_stack);
            steps.push(ExprStep::NullIf);
            *current_depth = current_depth.saturating_sub(2).saturating_add(1);
            *max_stack = (*max_stack).max(*current_depth);
        }
    }
}

/// 検索形 `CASE` を `cond_i → JumpIfNotTrue(next_i) → result_i → Jump(end)` の
/// 並びへコンパイルする（対象ビヘイビア: SQL-26。Issue #921）。最後の WHEN 分岐の
/// `Jump(end)` は次の命令（`end`）へ飛ぶだけの冗長な命令になるが、全分岐を
/// 均一に扱うことでコンパイルロジックを単純に保つ（実行コストは無視できる）。
/// ジャンプ先はいったん `usize::MAX` で仮置きし、対応する分岐の実アドレスが
/// 確定した時点で `steps.get_mut` により書き換える（前方参照の解決）。
fn compile_case(
    whens: &[(BoundExpr, BoundExpr)],
    else_result: &BoundExpr,
    steps: &mut Vec<ExprStep>,
    current_depth: &mut usize,
    max_stack: &mut usize,
) {
    let depth_before_case = *current_depth;
    let mut jump_to_end: Vec<usize> = Vec::with_capacity(whens.len());
    for (cond, result) in whens {
        *current_depth = depth_before_case;
        compile_node(cond, steps, current_depth, max_stack);
        // `JumpIfNotTrue` は条件値（Bool/Null いずれも）を pop する。
        *current_depth = current_depth.saturating_sub(1);
        let jump_if_not_true_idx = steps.len();
        steps.push(ExprStep::JumpIfNotTrue { target: usize::MAX });
        // 分岐前の深さから THEN 結果をコンパイルする（§モジュールドキュメント
        // 「評価順序の保存」参照。どの分岐も合流時には値を 1 個だけ積む）。
        *current_depth = depth_before_case;
        compile_node(result, steps, current_depth, max_stack);
        let jump_to_end_idx = steps.len();
        steps.push(ExprStep::Jump { target: usize::MAX });
        jump_to_end.push(jump_to_end_idx);
        // `JumpIfNotTrue` の飛び先（次の WHEN の条件、または ELSE）を確定する。
        let next_target = steps.len();
        if let Some(ExprStep::JumpIfNotTrue { target }) = steps.get_mut(jump_if_not_true_idx) {
            *target = next_target;
        }
    }
    *current_depth = depth_before_case;
    compile_node(else_result, steps, current_depth, max_stack);
    let end_target = steps.len();
    for idx in jump_to_end {
        if let Some(ExprStep::Jump { target }) = steps.get_mut(idx) {
            *target = end_target;
        }
    }
    *max_stack = (*max_stack).max(*current_depth);
}

/// `COALESCE` を `a_1 → JumpIfNotNull(end) → Pop → a_2 → … → a_n` の並びへ
/// コンパイルする（対象ビヘイビア: SQL-26。Issue #921）。最後の引数は非 NULL
/// 判定を行わず、そのまま結果として残す。
fn compile_coalesce(
    args: &[BoundExpr],
    steps: &mut Vec<ExprStep>,
    current_depth: &mut usize,
    max_stack: &mut usize,
) {
    let depth_before = *current_depth;
    let mut jump_to_end: Vec<usize> = Vec::with_capacity(args.len().saturating_sub(1));
    for (i, a) in args.iter().enumerate() {
        *current_depth = depth_before;
        compile_node(a, steps, current_depth, max_stack);
        if i + 1 == args.len() {
            break;
        }
        let jump_idx = steps.len();
        steps.push(ExprStep::JumpIfNotNull { target: usize::MAX });
        // 非 NULL なら `JumpIfNotNull` が値を残したまま飛ぶため、ここ（`Pop`）は
        // NULL だった場合のみ実行される。
        steps.push(ExprStep::Pop);
        *current_depth = current_depth.saturating_sub(1);
        jump_to_end.push(jump_idx);
    }
    let end_target = steps.len();
    for idx in jump_to_end {
        if let Some(ExprStep::JumpIfNotNull { target }) = steps.get_mut(idx) {
            *target = end_target;
        }
    }
    *max_stack = (*max_stack).max(*current_depth);
}

impl ExprProgram {
    /// `BoundExpr` 木を平坦なステップ列へコンパイルする（束縛時に 1 回だけ
    /// 呼ぶ想定。`sql::parser::bind_where_predicates` 等から呼ばれる）。
    pub(crate) fn compile(expr: &BoundExpr) -> ExprProgram {
        let mut steps = Vec::new();
        let mut current_depth = 0usize;
        let mut max_stack = 0usize;
        compile_node(expr, &mut steps, &mut current_depth, &mut max_stack);
        ExprProgram { steps, max_stack }
    }

    /// ステップ列を明示スタック（`scratch`）で線形実行する（再帰しない）。
    /// `scratch` は呼び出し元の行ループの外で 1 回だけ確保して使い回してよい（先頭で `clear` する
    /// ため空である必要はない）。借用を持たない [`StackValue`] を積むので `embedding` の
    /// ライフタイム `'a` に紐付かない（詳細は [`ExprStep::PushVector`]）。
    ///
    /// - エラー: 再帰 `eval`（[`crate::sql::udf_call::eval`]）と同一。スタック underflow・型不一致は
    ///   `SqlSurfaceError::Internal`（束縛段の不変条件が崩れた場合の保険）、0 除算（`22012`）・
    ///   非有限値（`22003`）・確保失敗（`54000`）は既存の写像を共有する
    ///   （[`apply_builtin`]・[`crate::sql::udf_call::eval_binary`]）。
    /// - `row_scalars`: [`udf_call::eval_with_scalars`] と同じ契約（`schema.columns` と同じ論理列
    ///   インデックスの `TEXT` 値ビュー。`None` は実 NULL）。`TextColumnRef` を含まない式は空スライスでよい。
    /// - 分岐: `CASE`／`COALESCE`（SQL-26・Issue #921）の [`ExprStep::Jump`]・
    ///   [`ExprStep::JumpIfNotTrue`]・[`ExprStep::JumpIfNotNull`] のためプログラムカウンタ（`pc`）で
    ///   進める。ジャンプ先は前方（`target > pc`）のみ許可し `pc` は単調増加するため必ず停止する
    ///   （security.md「不安全な設計」対応）。
    pub(crate) fn eval<'a>(
        &self,
        id: u64,
        embedding: &'a [f32],
        row_scalars: &'a [Option<ScalarRef<'a>>],
        scratch: &mut Vec<StackValue>,
    ) -> Result<ExprValue<'a>, SqlSurfaceError> {
        let limit = LIVE_BYTE_LIMIT.with(std::cell::Cell::get);
        self.eval_within(id, embedding, row_scalars, scratch, limit)
    }

    /// [`Self::eval`] と同じ評価を、同時に保持する所有値の合計を `max_live_bytes`
    /// （文全体の共有予算の残量）以内に抑えて行う。超えたら `54000`。
    ///
    /// 各ステップの **前** に「保持中の量＋そのステップの確保の上界」を残量と照らすので、残量を
    /// 超える値は作り始めない。上界は実際の結果より大きいことがある（fail-closed）。ステップの後の
    /// 検査は、上界の見積りの取りこぼしに備える保険。
    pub(crate) fn eval_within<'a>(
        &self,
        id: u64,
        embedding: &'a [f32],
        row_scalars: &'a [Option<ScalarRef<'a>>],
        scratch: &mut Vec<StackValue>,
        max_live_bytes: Option<usize>,
    ) -> Result<ExprValue<'a>, SqlSurfaceError> {
        scratch.clear();
        let mut pc = 0usize;
        while let Some(step) = self.steps.get(pc) {
            if let Some(max) = max_live_bytes {
                let next = step.alloc_bound(scratch, embedding, row_scalars);
                if live_bytes(scratch).saturating_add(next) > max {
                    return Err(over_live_limit());
                }
            }
            match step {
                ExprStep::ConstScalar(v) => {
                    scratch.push(StackValue::Scalar(*v));
                    pc += 1;
                }
                ExprStep::ConstBool(b) => {
                    scratch.push(StackValue::Bool(*b));
                    pc += 1;
                }
                ExprStep::ConstNull => {
                    scratch.push(StackValue::Null);
                    pc += 1;
                }
                ExprStep::PushId => {
                    scratch.push(StackValue::Scalar(id_as_finite_scalar(id)?));
                    pc += 1;
                }
                ExprStep::IdCompare { op, value } => {
                    scratch.push(StackValue::Bool(id_compare(*op, id, *value)));
                    pc += 1;
                }
                ExprStep::CorrelatedExists(probe) => {
                    scratch.push(StackValue::Bool(probe.probe().eval(row_scalars, id)?));
                    pc += 1;
                }
                ExprStep::CorrelatedScalar(leaf) => {
                    scratch.push(expr_value_to_stack(leaf.eval(row_scalars, id)?));
                    pc += 1;
                }
                ExprStep::PushVector => {
                    // マーカーのみを push する。借用のみで確保・複製なしという Issue #352 の契約は、
                    // `stack_to_expr_value` が消費時に `Cow::Borrowed(embedding)` として復元して維持する。
                    // `embedding` が空スライスの行は `VECTOR` 列が NULL（`dim == 0`。呼び出し元は
                    // 非 NULL なら実データ・NULL なら空スライスで渡す契約）なので、`StackValue::Null`
                    // を push する（`sql::udf_call::eval` の `BoundExpr::VectorRef` 分岐と同じ判定）。
                    // `Case`／`Coalesce` は選ばれない分岐のステップを実行しないため、実際に選択された
                    // 枝が `PushVector` を含む場合にのみ NULL が伝播する。
                    scratch.push(if embedding.is_empty() {
                        StackValue::Null
                    } else {
                        StackValue::VectorRef
                    });
                    pc += 1;
                }
                ExprStep::Pop => {
                    scratch.pop().ok_or_else(stack_underflow)?;
                    pc += 1;
                }
                ExprStep::Jump { target } => {
                    pc = validate_jump_target(*target, pc, self.steps.len())?;
                }
                ExprStep::JumpIfNotTrue { target } => {
                    let v = scratch.pop().ok_or_else(stack_underflow)?;
                    if matches!(v, StackValue::Bool(true)) {
                        pc += 1;
                    } else {
                        pc = validate_jump_target(*target, pc, self.steps.len())?;
                    }
                }
                ExprStep::JumpIfNotNull { target } => {
                    // peek のみ（pop しない）。非 NULL なら値をスタックに残したまま飛ぶ
                    // （`compile_coalesce` 参照）。
                    //
                    // `TextColumnRef`／`DateColumnRef`／`TimestampColumnRef` 等は行の実値を持たない
                    // 遅延マーカーで、NULL 性は `row_scalars` を引かないと分からない。
                    // `StackValue::Null` だけを見ると NULL 列のマーカーを「非 NULL」と誤判定し、
                    // `COALESCE(text_col, 'default')` が NULL 伝播契約（Issue #919・SQL-26 AC2）に
                    // 違反する。そのためマーカーを pop せず `row_scalars` で覗いて判定する
                    // （`stack_to_expr_value` と同じマスク外参照の fail-closed 判定〔`Internal`〕を
                    // 共有し、値そのものは複製しない）。
                    let is_null = match scratch.last() {
                        Some(StackValue::Null) => true,
                        Some(StackValue::TextColumnRef(index))
                        | Some(StackValue::DateColumnRef(index))
                        | Some(StackValue::TimestampColumnRef(index))
                        | Some(StackValue::TimeColumnRef(index))
                        | Some(StackValue::TimestampTzColumnRef(index))
                        | Some(StackValue::IntervalColumnRef(index))
                        | Some(StackValue::NumericColumnRef(index)) => {
                            match row_scalars.get(*index) {
                                Some(Some(_)) => false,
                                Some(None) => true,
                                None => return Err(SqlSurfaceError::Internal {
                                    detail:
                                        "column reference is outside the decoded row scalar view"
                                            .to_string(),
                                }),
                            }
                        }
                        // `Scalar`/`Bool`/`VectorRef`/`VectorOwned`/`Text`/`Date`/
                        // `Timestamp`（既に所有済みの値）はいずれも実値を持つため
                        // 非 NULL。
                        Some(_) => false,
                        None => return Err(stack_underflow()),
                    };
                    if is_null {
                        pc += 1;
                    } else {
                        pc = validate_jump_target(*target, pc, self.steps.len())?;
                    }
                }
                ExprStep::NullIf => {
                    let r = scratch.pop().ok_or_else(stack_underflow)?;
                    let l = scratch.pop().ok_or_else(stack_underflow)?;
                    let result = udf_call::eval_nullif(
                        stack_to_expr_value(l, embedding, row_scalars)?,
                        stack_to_expr_value(r, embedding, row_scalars)?,
                    )?;
                    scratch.push(expr_value_to_stack(result));
                    pc += 1;
                }
                // Issue #919・SQL-26 と Issue #921・SQL-26 の合流点: `eval` が
                // `for step in &self.steps` の逐次実行から `pc`（プログラム
                // カウンタ）によるジャンプ対応ループへ置き換わったため、既存の
                // 全ステップが自前で `pc` を進める契約になった。この 2 腕は
                // マージ時に conflict marker の外（auto-merge）で取り残され、
                // `pc` が進まないまま無限ループ・無限確保に陥っていた
                // （origin/main 取り込み時の是正）。
                ExprStep::ConstText(s) => {
                    scratch.push(StackValue::Text(s.clone()));
                    pc += 1;
                }
                ExprStep::PushTextColumn(index) => {
                    scratch.push(StackValue::TextColumnRef(*index));
                    pc += 1;
                }
                ExprStep::ConstDate(d) => {
                    scratch.push(StackValue::Date(*d));
                    pc += 1;
                }
                ExprStep::ConstTimestamp(t) => {
                    scratch.push(StackValue::Timestamp(*t));
                    pc += 1;
                }
                ExprStep::ConstTimestampTz(t) => {
                    scratch.push(StackValue::TimestampTz(*t));
                    pc += 1;
                }
                ExprStep::PushTimestampTzColumn(index) => {
                    scratch.push(StackValue::TimestampTzColumnRef(*index));
                    pc += 1;
                }
                ExprStep::ConstInterval(v) => {
                    scratch.push(StackValue::Interval(*v));
                    pc += 1;
                }
                ExprStep::PushIntervalColumn(index) => {
                    scratch.push(StackValue::IntervalColumnRef(*index));
                    pc += 1;
                }
                ExprStep::ConstTime(t) => {
                    scratch.push(StackValue::Time(*t));
                    pc += 1;
                }
                ExprStep::PushTimeColumn(index) => {
                    scratch.push(StackValue::TimeColumnRef(*index));
                    pc += 1;
                }
                ExprStep::PushDateColumn(index) => {
                    scratch.push(StackValue::DateColumnRef(*index));
                    pc += 1;
                }
                ExprStep::PushTimestampColumn(index) => {
                    scratch.push(StackValue::TimestampColumnRef(*index));
                    pc += 1;
                }
                ExprStep::PushNumericColumn(index) => {
                    scratch.push(StackValue::NumericColumnRef(*index));
                    pc += 1;
                }
                ExprStep::JsonSubtree(subtree) => {
                    let v = udf_call::eval_with_scalars(subtree, id, embedding, row_scalars)?;
                    scratch.push(expr_value_to_stack(v));
                    pc += 1;
                }
                ExprStep::Builtin(f) => {
                    let arity = udf_call::builtin_signature(*f).0.len();
                    if scratch.len() < arity {
                        return Err(stack_underflow());
                    }
                    if arity > MAX_BUILTIN_ARITY {
                        // 束縛時（`udf_call::builtin_signature`）が保証する不変条件が崩れた場合の
                        // 保険（実行時には到達しない）。固定長バッファ（追加 `Vec` 確保なしで引数を
                        // 受け渡す。`builtin_arities_fit_max_arity` 参照）の上限超過は fail-closed に拒否する。
                        return Err(SqlSurfaceError::Internal {
                            detail: "builtin arity exceeds compiled argument buffer".to_string(),
                        });
                    }
                    let split_at = scratch.len() - arity;
                    // `Vec::drain` は末尾（`split_at..`）を in-place で取り除くだけで新規バッファを
                    // 確保しない（`split_off` と異なる）。取り出した [`StackValue`] は固定長配列
                    // （スタック確保）へ積み替えてから `apply_builtin` へ渡す。
                    let mut arg_buf: [Option<ExprValue<'a>>; MAX_BUILTIN_ARITY] =
                        [None, None, None];
                    for (slot, value) in arg_buf.iter_mut().zip(scratch.drain(split_at..)) {
                        *slot = Some(stack_to_expr_value(value, embedding, row_scalars)?);
                    }
                    let result = apply_builtin(*f, &mut arg_buf[..arity])?;
                    scratch.push(expr_value_to_stack(result));
                    pc += 1;
                }
                ExprStep::Binary(op) => {
                    let r = scratch.pop().ok_or_else(stack_underflow)?;
                    let l = scratch.pop().ok_or_else(stack_underflow)?;
                    let result = udf_call::eval_binary(
                        *op,
                        stack_to_expr_value(l, embedding, row_scalars)?,
                        stack_to_expr_value(r, embedding, row_scalars)?,
                    )?;
                    scratch.push(expr_value_to_stack(result));
                    pc += 1;
                }
                ExprStep::WasmCall { backend } => {
                    let scalar_val = scratch.pop().ok_or_else(stack_underflow)?;
                    let vector_val = scratch.pop().ok_or_else(stack_underflow)?;
                    // Issue #1075・TABLE-16 ポインタ: `scalar_val` は数値列参照
                    // （`StackValue::NumericColumnRef`）でもありうるようになった
                    // （`CHECK` の式述語束縛が `ColumnRef` を `ExprType::Scalar`
                    // として束縛するため、静的型検査は WASM UDF の scalar 引数
                    // としても数値列参照を通す）。マーカーのままでは NULL 判定も
                    // 値の取り出しもできないため、`stack_to_expr_value` で
                    // 行スカラービューから実値へ解決してから判定する
                    // （`vector_val` は WASM ABI 上 Vector 型としてしか束縛
                    // されず列参照マーカーになりえないが、対称に同じ経路で
                    // 解決する）。
                    let vector_ev = stack_to_expr_value(vector_val, embedding, row_scalars)?;
                    let scalar_ev = stack_to_expr_value(scalar_val, embedding, row_scalars)?;
                    // WASM UDF は RETURNS NULL ON NULL INPUT（対象ビヘイビア:
                    // SQL-26。Issue #921）。いずれかが NULL ならバックエンドを
                    // 呼ばず NULL を積む（`sql::udf_call::eval` の `WasmCall`
                    // 分岐と同じ契約）。
                    let vector_is_null = matches!(vector_ev, ExprValue::Null);
                    let scalar_is_null = matches!(scalar_ev, ExprValue::Null);
                    if vector_is_null || scalar_is_null {
                        scratch.push(StackValue::Null);
                    } else {
                        let v = match vector_ev {
                            ExprValue::Vector(v) => v,
                            ExprValue::Scalar(_)
                            | ExprValue::Bool(_)
                            | ExprValue::Null
                            | ExprValue::Text(_)
                            | ExprValue::Date(_)
                            | ExprValue::Json(_)
                            | ExprValue::Time(_)
                            | ExprValue::TimestampTz(_)
                            | ExprValue::Interval(_)
                            | ExprValue::JsonText(_)
                            | ExprValue::Numeric(_)
                            | ExprValue::Uuid(_)
                            | ExprValue::Bytes(_)
                            | ExprValue::Array(_)
                            | ExprValue::Bit(_)
                            | ExprValue::Oid(_)
                            | ExprValue::Reg(..)
                            | ExprValue::Timestamp(_) => return Err(type_mismatch()),
                        };
                        let s = match scalar_ev {
                            ExprValue::Scalar(s) => s,
                            ExprValue::Bool(_)
                            | ExprValue::Vector(_)
                            | ExprValue::Null
                            | ExprValue::Text(_)
                            | ExprValue::Date(_)
                            | ExprValue::Json(_)
                            | ExprValue::Time(_)
                            | ExprValue::TimestampTz(_)
                            | ExprValue::Interval(_)
                            | ExprValue::JsonText(_)
                            | ExprValue::Numeric(_)
                            | ExprValue::Uuid(_)
                            | ExprValue::Bytes(_)
                            | ExprValue::Array(_)
                            | ExprValue::Bit(_)
                            | ExprValue::Oid(_)
                            | ExprValue::Reg(..)
                            | ExprValue::Timestamp(_) => return Err(type_mismatch()),
                        };
                        // バックエンドの失敗は `map_wasm_call_error` で写像する
                        // （`sql::udf_call::eval` の `WasmCall` 分岐と同じ契約。上限超過は
                        // `54000`、他のトラップは `22000`。プロセスは生存する）。
                        let result = backend
                            .call_vector_scalar(&v, s)
                            .map_err(map_wasm_call_error)?;
                        scratch.push(expr_value_to_stack(finite_scalar(result, "wasm udf")?));
                    }
                    pc += 1;
                }
            }
            if max_live_bytes.is_some_and(|max| live_bytes(scratch) > max) {
                return Err(over_live_limit());
            }
        }
        let result = scratch.pop().ok_or_else(stack_underflow)?;
        stack_to_expr_value(result, embedding, row_scalars)
    }
}

/// ジャンプ先が現在位置より前方（`target > pc`）かつステップ列の範囲内
/// （`target <= len`。`len` は「末尾へ飛んで自然にループを終える」ケースを
/// 許すための一つ上の境界）であることを検査する（対象ビヘイビア: SQL-26。
/// Issue #921）。`compile_case`/`compile_coalesce` が生成する目標値は常にこの
/// 条件を満たすが、コンパイル時の仮置き（`usize::MAX`）の書き換え漏れや
/// 実装バグに対する fail-closed な多重防御として実行時にも検査する
/// （security.md「不安全な設計」対応。`pc` が単調に増加することがループの
/// 停止性を保証する）。
fn validate_jump_target(target: usize, pc: usize, len: usize) -> Result<usize, SqlSurfaceError> {
    if target > pc && target <= len {
        Ok(target)
    } else {
        Err(SqlSurfaceError::Internal {
            detail: "expression program jump target out of range".to_string(),
        })
    }
}

fn stack_underflow() -> SqlSurfaceError {
    SqlSurfaceError::Internal {
        detail: "expression program stack underflow at evaluation time".to_string(),
    }
}

fn type_mismatch() -> SqlSurfaceError {
    SqlSurfaceError::Internal {
        detail: "function argument type mismatch at evaluation time".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::udf_call::MAX_EXPR_NODES;

    fn num(v: f64) -> BoundExpr {
        BoundExpr::Number(v)
    }

    fn bin(op: BinOp, lhs: BoundExpr, rhs: BoundExpr) -> BoundExpr {
        BoundExpr::Binary {
            op,
            lhs: Box::new(lhs),
            rhs: Box::new(rhs),
        }
    }

    /// 差分テスト用の共通比較（コンパイル実行結果と再帰 `eval` の結果が
    /// 一致することを検証する）。
    fn assert_matches_recursive_eval(expr: &BoundExpr, id: u64, embedding: &[f32]) {
        let program = ExprProgram::compile(expr);
        let mut scratch = Vec::new();
        let compiled = program.eval(id, embedding, &[], &mut scratch);
        let recursive = udf_call::eval(expr, id, embedding);
        match (compiled, recursive) {
            (Ok(a), Ok(b)) => assert_eq!(a, b, "compiled/recursive eval diverged"),
            (Err(_), Err(_)) => {} // 両者ともエラー（詳細メッセージの一致までは要求しない）
            (a, b) => panic!("compiled={a:?} recursive={b:?} diverged in Ok/Err"),
        }
    }

    #[test]
    fn number_literal_folds_to_const_scalar() {
        let expr = num(3.5);
        let program = ExprProgram::compile(&expr);
        assert_eq!(program.steps, vec![ExprStep::ConstScalar(3.5)]);
        assert_eq!(program.max_stack, 1);
    }

    #[test]
    fn constant_arithmetic_folds_to_single_step() {
        let expr = bin(BinOp::Mul, num(2.0), num(3.0));
        let program = ExprProgram::compile(&expr);
        assert_eq!(program.steps, vec![ExprStep::ConstScalar(6.0)]);
        assert_eq!(program.max_stack, 1);
    }

    #[test]
    fn constant_comparison_folds_to_const_bool() {
        let expr = bin(BinOp::Lt, num(1.0), num(2.0));
        let program = ExprProgram::compile(&expr);
        assert_eq!(program.steps, vec![ExprStep::ConstBool(true)]);
    }

    #[test]
    fn constant_division_by_zero_is_not_folded_defer_on_error() {
        // defer-on-error: 定数 0 除算はコンパイル時に畳み込まず、平坦化のみ
        // 行う（§モジュールドキュメント参照）。畳み込まれていれば
        // `ConstScalar`/`ConstBool` 1 ステップになるはずが、ここでは
        // `Binary` ステップが残ることを確認する。
        let expr = bin(BinOp::Div, num(1.0), num(0.0));
        let program = ExprProgram::compile(&expr);
        assert!(matches!(
            program.steps.last(),
            Some(ExprStep::Binary(BinOp::Div))
        ));
        // 実行時（行が評価された時点）でのみ 22012（0 除算）のエラーになる。
        let mut scratch = Vec::new();
        let err = program.eval(1, &[], &[], &mut scratch).unwrap_err();
        assert_eq!(err.wire_code(), "22012");
    }

    #[test]
    fn id_ref_is_not_folded_and_reflects_row_id() {
        let expr = BoundExpr::IdRef;
        assert_matches_recursive_eval(&expr, 42, &[]);
        let program = ExprProgram::compile(&expr);
        assert_eq!(program.steps, vec![ExprStep::PushId]);
    }

    #[test]
    fn id_beyond_exact_f64_range_is_rejected_fail_closed() {
        let expr = BoundExpr::IdRef;
        let program = ExprProgram::compile(&expr);
        let mut scratch = Vec::new();
        assert!(program.eval(1u64 << 60, &[], &[], &mut scratch).is_err());
    }

    #[test]
    fn vector_ref_matches_recursive_eval() {
        let expr = BoundExpr::VectorRef;
        assert_matches_recursive_eval(&expr, 1, &[1.0, 2.0, 3.0]);
    }

    /// `ExprStep::PushVector` が行の embedding を確保・複製せず借用のまま返すことを検証する
    /// （Issue #352 の `Cow::Borrowed` 契約をステップ列経由でも維持）。ポインタ一致
    /// （`as_ptr`）まで確認し、`Cow::Owned` へコピーされていないことを保証する。
    #[test]
    fn vector_ref_borrows_embedding_without_copy() {
        let expr = BoundExpr::VectorRef;
        let program = ExprProgram::compile(&expr);
        let embedding = [1.0f32, 2.0, 3.0];
        let mut scratch = Vec::new();
        let value = program
            .eval(1, &embedding, &[], &mut scratch)
            .expect("VectorRef eval should succeed");
        match value {
            ExprValue::Vector(Cow::Borrowed(borrowed)) => {
                assert_eq!(borrowed.as_ptr(), embedding.as_ptr());
            }
            other => panic!("expected Cow::Borrowed vector, got {other:?}"),
        }
    }

    #[test]
    fn mixed_row_dependent_and_constant_subexpr_matches_recursive_eval() {
        // `id * (2.0 * 3.0)`: 右部分木のみ畳み込まれ、左部分木（行依存）は
        // 実行時にのみ確定する。
        let expr = bin(
            BinOp::Mul,
            BoundExpr::IdRef,
            bin(BinOp::Mul, num(2.0), num(3.0)),
        );
        assert_matches_recursive_eval(&expr, 4, &[]);
        let program = ExprProgram::compile(&expr);
        assert_eq!(
            program.steps,
            vec![
                ExprStep::PushId,
                ExprStep::ConstScalar(6.0),
                ExprStep::Binary(BinOp::Mul)
            ]
        );
    }

    #[test]
    fn builtin_vec_norm_matches_recursive_eval() {
        let expr = BoundExpr::Builtin {
            f: BuiltinFn::VecNorm,
            args: vec![BoundExpr::VectorRef],
        };
        assert_matches_recursive_eval(&expr, 1, &[3.0, 4.0]);
    }

    #[test]
    fn builtin_vec_div_by_zero_is_fail_closed_and_matches_recursive_eval() {
        let expr = BoundExpr::Builtin {
            f: BuiltinFn::VecDiv,
            args: vec![BoundExpr::VectorRef, num(0.0)],
        };
        assert_matches_recursive_eval(&expr, 1, &[1.0, 2.0]);
        let program = ExprProgram::compile(&expr);
        let mut scratch = Vec::new();
        assert!(program.eval(1, &[1.0, 2.0], &[], &mut scratch).is_err());
    }

    #[test]
    fn comparison_expression_matches_recursive_eval() {
        let expr = bin(BinOp::Gt, BoundExpr::IdRef, num(10.0));
        assert_matches_recursive_eval(&expr, 5, &[]);
        assert_matches_recursive_eval(&expr, 20, &[]);
    }

    /// Issue #353 の受け入れ条件 3（前後比較の記録）用の手動専用ベンチマーク。
    /// 本リポには計画が名指した `feature_bench` 相当の汎用ベンチ例が存在せず
    /// （`crates/engine/examples/` を参照）、既存の SQL 表層ベンチ
    /// （`benches/sql_c1_bench.rs`）は spec 由来の非公開閾値環境変数が前提のため
    /// 本セッションからは実行できない。そのため、行ループの分岐機構そのもの
    /// （再帰ツリーウォーク vs 平坦ステップ列の線形実行）を同一プロセス内で
    /// 直接比較する。両実装は本 PR で並存する（`udf_call::eval` は参照実装として
    /// 残置）ため、この比較は「Issue #353 が変えた部分」の前後差を厳密に表す。
    /// `cargo test -p fandhe-db-engine --lib sql::expr_program -- --ignored --nocapture`
    /// で手動実行し、実測値を `docs/design/expr-step-compilation.md` へ転記する
    /// （CI では実行しない。デフォルトでは無視される診断用ベンチのため）。
    #[test]
    #[ignore]
    fn bench_recursive_eval_vs_compiled_program() {
        use std::time::Instant;

        // WHERE 述語で典型的な複合式（`vec_norm(embedding) > 2.0 AND vec_sum(...) ...`
        // 相当の 1 述語分に近い深さ）を模した式木。定数畳み込みが効かない
        // 行依存の組み込み関数呼び出し中心（実クエリの主要コストである行ごとの
        // 評価そのものを測る）。
        let embedding: Vec<f32> = (0..16).map(|i| i as f32 * 0.5 + 1.0).collect();
        let expr = bin(
            BinOp::Gt,
            BoundExpr::Builtin {
                f: BuiltinFn::VecNorm,
                args: vec![BoundExpr::VectorRef],
            },
            num(2.0),
        );
        let program = ExprProgram::compile(&expr);
        let mut scratch = Vec::new();

        const ITERS: u64 = 200_000;

        // ウォームアップ（ページフォールト・分岐予測のコールドスタートを両者から除く）。
        for id in 0..1000u64 {
            let _ = udf_call::eval(&expr, id, &embedding);
            let _ = program.eval(id, &embedding, &[], &mut scratch);
        }

        let start = Instant::now();
        for id in 0..ITERS {
            std::hint::black_box(udf_call::eval(&expr, id, &embedding).unwrap());
        }
        let recursive_elapsed = start.elapsed();

        let start = Instant::now();
        for id in 0..ITERS {
            std::hint::black_box(program.eval(id, &embedding, &[], &mut scratch).unwrap());
        }
        let compiled_elapsed = start.elapsed();

        eprintln!(
            "bench_recursive_eval_vs_compiled_program: recursive={recursive_elapsed:?} \
             compiled={compiled_elapsed:?} iters={ITERS}"
        );
    }

    #[test]
    fn step_count_never_exceeds_bound_expr_node_budget() {
        // `steps.len()` はコンパイル時に 1 ノード → 高々 1 ステップの対応で
        // 平坦化するため、束縛段の `MAX_EXPR_NODES`（node_budget）を超えない
        // （境界の検証。DoS 耐性の裏付け）。ここでは深いが定数畳み込みされない
        // （id 参照を交互に挟む）連鎖式で検証する。
        let mut expr = BoundExpr::IdRef;
        let depth = 64; // MAX_EXPR_DEPTH 内に収まる程度の深さ
        for _ in 0..depth {
            expr = bin(BinOp::Add, expr, num(1.0));
        }
        let program = ExprProgram::compile(&expr);
        assert!(program.steps.len() <= MAX_EXPR_NODES);
        assert!(program.max_stack <= program.steps.len());
    }

    // --- 数値スカラー関数群の定数畳み込み（Issue #920・AC3） --------------------

    #[test]
    fn deterministic_numeric_builtin_folds_to_const_scalar() {
        // `abs(0 - 1)` は行に依存しない部分式のみで構成されるため 1 ステップへ
        // 畳み込まれる。
        let expr = BoundExpr::Builtin {
            f: BuiltinFn::Abs,
            args: vec![bin(BinOp::Sub, num(0.0), num(1.0))],
        };
        let program = ExprProgram::compile(&expr);
        assert_eq!(program.steps, vec![ExprStep::ConstScalar(1.0)]);
    }

    #[test]
    fn numeric_builtin_over_row_dependent_argument_is_not_folded() {
        // `abs(id)` は行 `id` に依存するため畳み込まれず、`Builtin` ステップが
        // 実行時まで残る（defer-on-error と同じ「行に依存する式は畳み込まない」
        // 方針）。
        let expr = BoundExpr::Builtin {
            f: BuiltinFn::Abs,
            args: vec![BoundExpr::IdRef],
        };
        let program = ExprProgram::compile(&expr);
        assert!(matches!(
            program.steps.last(),
            Some(ExprStep::Builtin(BuiltinFn::Abs))
        ));
    }

    #[test]
    fn numeric_builtin_that_errors_when_folded_defers_to_runtime() {
        // `sqrt(0 - 1)` は定数のみから成るが計算がエラーになるため、
        // defer-on-error により畳み込まれず実行時評価に委ねられる。可視行が
        // 0 件のテーブルでは実行時評価自体が起きないため、これによって
        // クエリ全体が失敗することはない（既存の defer-on-error 契約）。
        let expr = BoundExpr::Builtin {
            f: BuiltinFn::Sqrt,
            args: vec![bin(BinOp::Sub, num(0.0), num(1.0))],
        };
        let program = ExprProgram::compile(&expr);
        assert!(matches!(
            program.steps.last(),
            Some(ExprStep::Builtin(BuiltinFn::Sqrt))
        ));
        let mut scratch = Vec::new();
        assert!(program.eval(1, &[], &[], &mut scratch).is_err());
    }

    #[test]
    fn vec_norm_builtin_is_never_folded_regardless_of_argument() {
        // `is_foldable_builtin` が Vector 系組み込みを畳み込み対象外にしている
        // ことの直接的な回帰固定。
        let expr = BoundExpr::Builtin {
            f: BuiltinFn::VecNorm,
            args: vec![BoundExpr::VectorRef],
        };
        let program = ExprProgram::compile(&expr);
        assert!(matches!(
            program.steps.last(),
            Some(ExprStep::Builtin(BuiltinFn::VecNorm))
        ));
    }

    /// `scratch`（[`StackValue`] スタック）が行ループの外で 1 回だけ確保され、`eval` のたびに
    /// `Vec::new()` で再確保されないことを検証する。`eval` は先頭で `clear()` するのみで
    /// 容量は保つ契約のため、事前確保した容量が複数回の呼び出し後も縮小しない
    /// （`Vec::new()` に置き換わっていれば 0 へ戻る）ことを確かめる。`Builtin`（`vec_norm`）を含む
    /// 式で、固定長引数バッファ経由の実行がスタックの再確保を起こさないことも合わせて見る。
    #[test]
    fn scratch_buffer_retains_capacity_across_repeated_eval_calls() {
        let expr = bin(
            BinOp::Gt,
            BoundExpr::Builtin {
                f: BuiltinFn::VecNorm,
                args: vec![BoundExpr::VectorRef],
            },
            num(2.0),
        );
        let program = ExprProgram::compile(&expr);
        let embedding = [3.0f32, 4.0];

        let mut scratch: Vec<StackValue> = Vec::with_capacity(8);
        let reserved_capacity = scratch.capacity();
        assert!(reserved_capacity >= 8);

        for id in 0..100u64 {
            let result = program
                .eval(id, &embedding, &[], &mut scratch)
                .expect("vec_norm(embedding) > 2.0 should evaluate successfully");
            assert_eq!(result, ExprValue::Bool(true));
            // `eval` は `clear()` のみを行うため、事前に確保した容量を
            // 下回ることはない（`Vec::new()` による再確保であれば容量は 0 に
            // 戻り、このアサーションが失敗する）。
            assert!(
                scratch.capacity() >= reserved_capacity,
                "scratch capacity shrank at id={id}, indicating a fresh Vec allocation \
                 inside eval() rather than buffer reuse"
            );
        }
    }

    // --- CASE／COALESCE／NULLIF（対象ビヘイビア: SQL-26。Issue #921） ----------

    fn case_bound(whens: Vec<(BoundExpr, BoundExpr)>, else_result: BoundExpr) -> BoundExpr {
        BoundExpr::Case {
            whens,
            else_result: Box::new(else_result),
        }
    }

    #[test]
    fn case_compiled_matches_recursive_eval_for_matching_and_fallthrough_branches() {
        let expr = case_bound(
            vec![(bin(BinOp::Gt, BoundExpr::IdRef, num(1.0)), num(10.0))],
            num(0.0),
        );
        assert_matches_recursive_eval(&expr, 2, &[]);
        assert_matches_recursive_eval(&expr, 1, &[]);
    }

    #[test]
    fn case_unselected_branch_division_by_zero_does_not_error() {
        let expr = case_bound(
            vec![(bin(BinOp::Eq, num(1.0), num(1.0)), num(1.0))],
            bin(BinOp::Div, num(1.0), num(0.0)),
        );
        let program = ExprProgram::compile(&expr);
        let mut scratch = Vec::new();
        assert_eq!(
            program.eval(1, &[], &[], &mut scratch).unwrap(),
            ExprValue::Scalar(1.0)
        );
    }

    #[test]
    fn case_without_else_compiles_to_null_and_matches_recursive_eval() {
        let expr = case_bound(
            vec![(bin(BinOp::Gt, BoundExpr::IdRef, num(100.0)), num(1.0))],
            BoundExpr::Null,
        );
        assert_matches_recursive_eval(&expr, 1, &[]);
        let program = ExprProgram::compile(&expr);
        let mut scratch = Vec::new();
        assert_eq!(
            program.eval(1, &[], &[], &mut scratch).unwrap(),
            ExprValue::Null
        );
    }

    #[test]
    fn coalesce_compiled_matches_recursive_eval() {
        let expr = BoundExpr::Coalesce(vec![BoundExpr::Null, BoundExpr::Null, num(7.0), num(8.0)]);
        assert_matches_recursive_eval(&expr, 1, &[]);
        let program = ExprProgram::compile(&expr);
        let mut scratch = Vec::new();
        assert_eq!(
            program.eval(1, &[], &[], &mut scratch).unwrap(),
            ExprValue::Scalar(7.0)
        );
    }

    #[test]
    fn coalesce_short_circuits_and_does_not_evaluate_later_division_by_zero() {
        let expr = BoundExpr::Coalesce(vec![num(1.0), bin(BinOp::Div, num(1.0), num(0.0))]);
        let program = ExprProgram::compile(&expr);
        let mut scratch = Vec::new();
        assert_eq!(
            program.eval(1, &[], &[], &mut scratch).unwrap(),
            ExprValue::Scalar(1.0)
        );
    }

    #[test]
    fn nullif_compiled_matches_recursive_eval() {
        let expr = BoundExpr::NullIf {
            lhs: Box::new(BoundExpr::IdRef),
            rhs: Box::new(num(2.0)),
        };
        assert_matches_recursive_eval(&expr, 2, &[]);
        assert_matches_recursive_eval(&expr, 3, &[]);
    }

    #[test]
    fn null_literal_compiles_to_const_null_step() {
        let program = ExprProgram::compile(&BoundExpr::Null);
        assert_eq!(program.steps, vec![ExprStep::ConstNull]);
        let mut scratch = Vec::new();
        assert_eq!(
            program.eval(1, &[], &[], &mut scratch).unwrap(),
            ExprValue::Null
        );
    }

    #[test]
    fn jump_target_not_strictly_forward_is_rejected_fail_closed() {
        // 仮置きのジャンプ先が書き換え漏れ・実装バグで不正な値になっていた場合の
        // fail-closed 検査を、不正な `ExprProgram` を直接組み立てて検証する。
        let program = ExprProgram {
            steps: vec![
                ExprStep::ConstBool(true),
                ExprStep::JumpIfNotTrue { target: 0 }, // 前方でない（自身以前）。
                ExprStep::ConstScalar(1.0),
            ],
            max_stack: 1,
        };
        let mut scratch = Vec::new();
        // 条件が true のため JumpIfNotTrue は分岐しないが、他の分岐（false 側）を
        // 検査するために別プログラムで範囲外ジャンプも確認する。
        let _ = program.eval(1, &[], &[], &mut scratch);

        let program_out_of_range = ExprProgram {
            steps: vec![
                ExprStep::ConstBool(false),
                ExprStep::JumpIfNotTrue { target: 99 },
                ExprStep::ConstScalar(1.0),
            ],
            max_stack: 1,
        };
        let err = program_out_of_range
            .eval(1, &[], &[], &mut scratch)
            .unwrap_err();
        assert_eq!(err.wire_code(), "XX000");
    }

    /// [`BoundExpr::ColumnRef`]（Issue #1075・TABLE-16 ポインタ。`CHECK` 制約の
    /// 式述語束縛でのみ生成される数値列参照）の差分テスト: コンパイル実行
    /// （`ExprProgram::eval`）と再帰参照実装（`udf_call::eval_with_scalars`）が
    /// 同じ結果を返すことを、`Some`（数値）／`Some(None)`（NULL）／算術との
    /// 組み合わせで固定する。
    #[test]
    fn numeric_column_ref_matches_recursive_eval_with_scalars() {
        use crate::row_codec::ScalarRef;

        fn assert_matches_recursive_eval_with_scalars<'a>(
            expr: &BoundExpr,
            id: u64,
            embedding: &'a [f32],
            row_scalars: &'a [Option<ScalarRef<'a>>],
        ) {
            let program = ExprProgram::compile(expr);
            let mut scratch = Vec::new();
            let compiled = program.eval(id, embedding, row_scalars, &mut scratch);
            let recursive = udf_call::eval_with_scalars(expr, id, embedding, row_scalars);
            match (compiled, recursive) {
                (Ok(a), Ok(b)) => assert_eq!(a, b, "compiled/recursive eval diverged"),
                (Err(_), Err(_)) => {}
                (a, b) => panic!("compiled={a:?} recursive={b:?} diverged in Ok/Err"),
            }
        }

        let column_ref = BoundExpr::ColumnRef { index: 0 };
        assert_matches_recursive_eval_with_scalars(
            &column_ref,
            1,
            &[],
            &[Some(ScalarRef::Integer(5))],
        );
        assert_matches_recursive_eval_with_scalars(&column_ref, 1, &[], &[None]);
        assert_matches_recursive_eval_with_scalars(
            &column_ref,
            1,
            &[],
            &[Some(ScalarRef::BigInt((1i64 << 53) + 1))],
        );

        // 算術との組み合わせ（`qty + 1 > 0` 相当）。NULL 列は `Binary` の評価
        // ステップまで到達させ、比較全体が UNKNOWN（NULL）へ伝播することを
        // 固定する。
        let expr = bin(
            BinOp::Gt,
            bin(BinOp::Add, BoundExpr::ColumnRef { index: 0 }, num(1.0)),
            num(0.0),
        );
        assert_matches_recursive_eval_with_scalars(&expr, 1, &[], &[Some(ScalarRef::Integer(-1))]);
        assert_matches_recursive_eval_with_scalars(&expr, 1, &[], &[None]);
    }

    /// 残量の検査はステップの前に行う。上界ちょうどは通り、1 バイト足りなければ、その値を
    /// 作り始めずに `54000`。上界は実際に積む値の大きさ以上。
    #[test]
    fn live_byte_limit_is_checked_before_each_step() {
        let text = |s: &str| BoundExpr::Text(s.to_string());
        let call = |f, args| BoundExpr::Builtin { f, args };
        let cases = [
            // (式, 通る最小の上限)
            (text("abcd"), 4),
            // 引数 4 バイトを持ったまま、結果 4 バイトを作る。
            (call(BuiltinFn::Upper, vec![text("abcd")]), 8),
            // 非 ASCII は 3 倍を見込む。
            (call(BuiltinFn::Upper, vec![text("éé")]), 16),
            (call(BuiltinFn::Concat2, vec![text("abc"), text("de")]), 10),
        ];
        for (expr, needed) in cases {
            let program = ExprProgram::compile(&expr);
            let mut scratch = Vec::new();
            let ok = program.eval_within(1, &[], &[], &mut scratch, Some(needed));
            assert!(ok.is_ok(), "{expr:?}: {ok:?}");
            let err = program
                .eval_within(1, &[], &[], &mut scratch, Some(needed - 1))
                .expect_err("one byte short");
            assert_eq!(err.wire_code(), "54000", "{expr:?}");
            // 拒否は実行前なので、そのステップの結果はスタックに無い。
            assert!(live_bytes(&scratch) < needed, "{expr:?}");

            // 分岐の無い式なので、先頭から 1 ステップずつ増やして各段の実際の大きさを測る。
            let (mut before, mut stack) = (0usize, Vec::new());
            for (i, step) in program.steps.iter().enumerate() {
                let prefix = ExprProgram {
                    steps: program.steps[..i].to_vec(),
                    max_stack: program.max_stack,
                };
                let mut args = Vec::new();
                if i > 0 {
                    let top = prefix.eval(1, &[], &[], &mut args).expect("prefix");
                    args.push(expr_value_to_stack(top));
                }
                let bound = step.alloc_bound(&args, &[], &[]);
                let through = ExprProgram {
                    steps: program.steps[..=i].to_vec(),
                    max_stack: program.max_stack,
                };
                let top = through.eval(1, &[], &[], &mut stack).expect("through");
                let after =
                    live_bytes(&stack).saturating_add(expr_value_to_stack(top).owned_bytes());
                assert!(after <= before.saturating_add(bound), "{expr:?}: {step:?}");
                before = after;
            }
        }
    }
}
