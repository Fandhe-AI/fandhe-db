//! PL/pgSQL 本体の SQL を呼び出し元と同じ Tx・同じ RLS で実行する core 側の `PlHost` 実装
//! （Issue #2226・SQL-68。設計は `docs/design/plpgsql-subset.md` D3・D5・D6・D8）。
//!
//! `plpgsql::interp` は制御フローだけを持ち、SQL・式の評価は [`PlHost`] へ委ねる。本モジュールの
//! [`CorePlHost`] がその実体で、変数・`USING` の値を型付きトークンへ置換し（`plpgsql::subst`。SQL
//! テキストへは戻さない）、既存の許可リスト解析（`parse_tokens_gated`）と実行本体
//! （`execute_in_active_txn`）へそのまま渡す。第 2 の SQL 実行器は作らない。この経路により、
//! `mark_written`・未 commit の変更の読み取り・`--max-result-rows`・DML の影響行数上限・RLS-7 の暗黙
//! 述語が呼び出し元の文と同一に効く。テナントの文脈を切り替える API は持たない（`ctx` は借用のまま）。
//!
//! 入口は [`EngineCore::run_plpgsql_in_txn`]（既に開いている Tx に参加する）と
//! [`EngineCore::run_plpgsql_autocommit`]（Tx が無ければ暗黙 Tx を開き、成功で commit・失敗で abort
//! する）。関数の呼び出し位置は [`EngineCore::run_routine_active`]（Issue #2218。`core::routine_call`
//! が式の畳み込みから呼ぶ）、`DO` は #2228、トリガ関数は発火文脈用のバックエンド（`HostTxn::Trigger`。Issue #3184）が担う。
//!
//! 再入の不変条件（ADR D5）: 入口は、外側の実行器が同じ write txn の表ハンドルを開いていない時点
//! からだけ呼ぶこと（同じ表を二重に開くと `TableAlreadyOpen`）。外側の対象行・可視行は呼び出しの前に
//! 確定させる。本体の各文は `check_and_register_statement` を呼ばない（外側の 1 文の一部であり、文数は
//! `--max-plpgsql-statements` が抑える。operation_id も持たず、台帳は外側の文の単位で 1 つ）。
//!
//! fail-closed: 解析・実行のエラーは固定文言のまま返し、明示 Tx は `Failed`（後続は `25P02`）にする。
//! 本体で許す文は DML と `SELECT` 系だけで、DDL・Tx 制御・`SET`・`COPY`・`USING OPERATION_ID`・
//! `PARTITIONED` は `0A000`。`Ledgered` 構成では本体の書き込みを `23502` で拒否する（外側の
//! operation_id を本体の実行器へ引き継ぐ配線は、呼び出し位置が operation_id を持つ `INSERT ... VALUES`
//! 等へ広がる時に入れる。#2218 の呼び出し位置は `SELECT` で operation_id を持たない）。

use std::collections::{HashMap, HashSet};

use super::{
    is_partitioned_write, parsed_operation_id, session_time_zone_scope, EngineCore, ParsedSql,
};
use crate::catalog::function::FunctionLanguage;
use crate::catalog::{ColumnType, TableSchema};
use crate::numeric::{self, Decimal};
use crate::plpgsql::ast::{
    Body, DeclType, EmbeddedSql, ParseOptions, ReturnShape, SqlExpr, VarRole, VarSite,
};
use crate::plpgsql::bool_expr::{strip_outer_parens_range, Exprs, MAX_BOOL_DEPTH};
use crate::plpgsql::embedded::validate_embedded;
use crate::plpgsql::host::{
    PlHost, PlSavepoint, PlScalar, ResolvedType, RowDemand, SqlOutcome as HostOutcome, VarLookup,
};
use crate::plpgsql::interp::{
    run_function, run_trigger_function, CallOutcome, ExecBudget, ReturnSpec, TriggerReturn,
    TriggerVars,
};
use crate::plpgsql::interp::{run_sql_function, run_sql_set_function};
use crate::plpgsql::subst;
use crate::plpgsql::{check_result_shape, parse_body, parse_sql_function_body};
use crate::policy::PolicyContext;
use crate::recovery::required_op_id::LedgerMode;
use crate::sql::allowlist::{SqlSurfaceError, Statement};
use crate::sql::cast::CastType;
use crate::sql::exec::{Cell, ColumnMeta, QueryResult};
use crate::sql::lexer::{self, Keyword, Token};
use crate::sql::mode::SessionState;
use crate::sql::transaction::{SessionTransaction, TransactionStatus, TxnReadSource};
use crate::sql::udf_call::{RoutineDefinition, RoutineReturn};
use crate::sql::SqlOutcome as CoreOutcome;
use crate::trigger::call::TriggerOutcome;
use crate::trigger::write_handle::TriggerWriteHandle;

/// 呼び出しごとの実行オプション。
#[derive(Debug, Clone, Copy)]
pub(crate) struct PlCallOptions {
    /// 本体が書き込んでよいか（揮発性ゲート。`IMMUTABLE`／`STABLE` 関数は偽で、書き込む文は `0A000`）。
    /// #2217 が関数の属性と `Body::may_write` から決める。
    pub(crate) may_write: bool,
}

/// 1 回の呼び出しの入力（本体・引数・戻り値の形・オプション）。入口の引数を束ねる。
pub(crate) struct PlInvocation<'a> {
    pub(crate) body: &'a Body,
    pub(crate) args: Vec<PlScalar>,
    pub(crate) ret: &'a ReturnSpec,
    pub(crate) opts: PlCallOptions,
}

/// トリガ関数 1 回の呼び出しの入力（Issue #2228）。入口の引数を束ねる。
pub(crate) struct TriggerInvocation<'a> {
    pub(crate) body: &'a Body,
    pub(crate) vars: TriggerVars,
    /// 対象表のスキーマ（戻り値の行を列名・数・順で照合する）。
    pub(crate) schema: &'a TableSchema,
    pub(crate) opts: PlCallOptions,
}

fn internal(detail: &str) -> SqlSurfaceError {
    SqlSurfaceError::Internal {
        detail: detail.to_string(),
    }
}

/// 複合条件で評価できない形を拒否するときの固定文言（入力値・他テナントの情報を含めない）。
const COND_UNSUPPORTED: &str = "this condition form is not supported in PL/pgSQL";

fn unsupported(detail: &str) -> SqlSurfaceError {
    SqlSurfaceError::feature_not_supported(detail)
}

/// 本体・動的 SQL で許す文か（書き込みなら `Some(true)`）。許可リスト解析を通った文のうち、DML と
/// `SELECT` 系以外（DDL・Tx 制御・`SET`・`COPY`・カーソル等）は `0A000`。
fn classify(parsed: &ParsedSql) -> Result<bool, SqlSurfaceError> {
    match parsed {
        ParsedSql::Insert(_)
        | ParsedSql::InsertSelect(_)
        | ParsedSql::Update(_)
        | ParsedSql::Delete(_)
        | ParsedSql::DataModifyingCte(_)
        | ParsedSql::ViewInsert(_)
        | ParsedSql::ViewUpdate(_)
        | ParsedSql::ViewDelete(_) => Ok(true),
        ParsedSql::Statement(
            Statement::Select(_)
            | Statement::Aggregate(_)
            | Statement::Scan(_)
            | Statement::Join(_)
            | Statement::BufferedView(_)
            | Statement::ConstSelect(_)
            | Statement::SetOperation(_),
        ) => Ok(false),
        ParsedSql::SessionRouted(routed) => classify(routed.inner()),
        _ => Err(unsupported(
            "this statement is not supported inside a PL/pgSQL body",
        )),
    }
}

/// 結果列メタを（列名, 型）へ。静的な型を持たない列（ベクトル式等）は `0A000`。
fn column_pair(m: &ColumnMeta) -> Result<(String, ColumnType), SqlSurfaceError> {
    match m {
        ColumnMeta::Id => Ok(("id".to_string(), ColumnType::BigInt)),
        ColumnMeta::AliasedId { name } => Ok((name.clone(), ColumnType::BigInt)),
        ColumnMeta::Scalar { name, ty } => Ok((name.clone(), ty.clone())),
        ColumnMeta::Computed { name, ty: Some(ty) } => Ok((name.clone(), ty.clone())),
        ColumnMeta::Computed { ty: None, .. } | ColumnMeta::Record { .. } => Err(unsupported(
            "a result column type is not supported inside a PL/pgSQL body",
        )),
    }
}

fn from_query(
    qr: QueryResult,
    dml: bool,
    affected: Option<u64>,
    demand: RowDemand,
) -> Result<HostOutcome, SqlSurfaceError> {
    let columns = qr
        .columns
        .iter()
        .map(column_pair)
        .collect::<Result<Vec<_>, _>>()?;
    let total = u64::try_from(qr.rows.len()).unwrap_or(u64::MAX);
    let mut rows: Vec<Vec<Cell>> = qr.rows.into_iter().map(|r| r.cells).collect();
    match demand {
        RowDemand::None => rows.clear(),
        RowDemand::AtMostTwo => rows.truncate(2),
        RowDemand::All => {}
    }
    Ok(HostOutcome {
        columns,
        rows,
        row_count: affected.unwrap_or(total),
        dml,
    })
}

/// 実行結果を境界の形へ写す。想定外の variant は `0A000`（ワイルドカードは fail-closed）。
fn map_outcome(out: CoreOutcome, demand: RowDemand) -> Result<HostOutcome, SqlSurfaceError> {
    let dml_only = |n: u64| HostOutcome {
        columns: Vec::new(),
        rows: Vec::new(),
        row_count: n,
        dml: true,
    };
    match out {
        CoreOutcome::Query(qr) => from_query(qr, false, None, demand),
        CoreOutcome::Insert(o) => Ok(dml_only(o.rows_affected)),
        CoreOutcome::Update(o) => Ok(dml_only(o.rows_affected)),
        CoreOutcome::Delete(o) => Ok(dml_only(o.rows_affected)),
        CoreOutcome::Returning(r) => from_query(r.result, true, Some(r.rows_affected), demand),
        _ => Err(unsupported(
            "this statement result is not supported inside a PL/pgSQL body",
        )),
    }
}

/// 1 列 1 行の結果を型付きスカラーにする。
fn single_scalar(qr: &QueryResult) -> Result<PlScalar, SqlSurfaceError> {
    let (Some(meta), [row]) = (qr.columns.first(), qr.rows.as_slice()) else {
        return Err(internal("PL/pgSQL expression did not return one row"));
    };
    let (_, ty) = column_pair(meta)?;
    let cell = match row.cells.as_slice() {
        [c] => c.clone(),
        _ => return Err(internal("PL/pgSQL expression did not return one column")),
    };
    Ok(PlScalar::new(cell, ty))
}

/// 式が変数 1 個だけ（`x := y`・`IF flag`）なら、その変数をそのまま返す（SQL を経由しない。真偽値や
/// 日時などを `SELECT` の項目に置けない形を避け、型も保つ）。
fn direct_var(expr: &SqlExpr, env: &dyn VarLookup) -> Result<Option<PlScalar>, SqlSurfaceError> {
    match (expr.tokens.as_slice(), expr.var_refs.as_slice()) {
        ([_], [site]) if site.pos == 0 => Ok(Some(env.scalar(&site.var)?.clone())),
        _ => Ok(None),
    }
}

/// 式が `NULL`／`true`／`false` の裸のリテラル 1 個だけなら、その値を返す（FROM の無い `SELECT` は
/// これらを列名として扱い `42703` になるため、SQL を経由しない）。`NULL` の型は `Text`（代入先の
/// 宣言型への当てはめはインタプリタが行う）。
fn bare_literal(expr: &SqlExpr) -> Option<PlScalar> {
    if !expr.var_refs.is_empty() {
        return None;
    }
    let [Token::Ident(w)] = expr.tokens.as_slice() else {
        return None;
    };
    if w.eq_ignore_ascii_case("null") {
        Some(PlScalar::null(ColumnType::Text))
    } else if w.eq_ignore_ascii_case("true") {
        Some(PlScalar::new(Cell::Bool(true), ColumnType::Boolean))
    } else if w.eq_ignore_ascii_case("false") {
        Some(PlScalar::new(Cell::Bool(false), ColumnType::Boolean))
    } else {
        None
    }
}

/// `PlHost` の core 実装。1 回の起動の間だけ生きる（`'e` は `EngineCore` と Tx の寿命）。
pub(super) struct CorePlHost<'a, 'e> {
    pub(super) core: &'e EngineCore,
    pub(super) ctx: &'a PolicyContext,
    pub(super) session: &'a mut SessionState,
    pub(super) txn: HostTxn<'a, 'e>,
    pub(super) opts: PlCallOptions,
    /// `42702` の衝突判定のキャッシュ（種別（式 0・埋め込み SQL 1）とアドレスをキーにし、値は衝突の有無。本体の AST は
    /// 起動の間不変で、ループで判定を繰り返さない。判定できなかった結果は覚えない）。
    conflict_checked: HashMap<(u8, usize), bool>,
    /// 実行中の文（`eval_value`・`eval_cond`・`exec_sql`）が変数と列の衝突を持つか。`run_tokens` と
    /// `run_tokens_trigger` が、埋め込み SQL と同じ解析ゲートを通った後・実行の前に `42702` へ変える。
    active_conflict: bool,
    /// `DO` ブロックの実行か（`W` の呼び出し文脈を `inline_code_block` と表示する。Issue #2227）。
    inline_block: bool,
}

/// 本体の SQL の実行先（Issue #3184）。通常（関数・`DO`・セッション経由の呼び出し）は呼び出し元の Tx、
/// トリガ関数の発火文脈はセッションも `SessionTransaction` も持たないため、外側の write txn を借用する
/// 窓口（[`TriggerWriteHandle`]）。式評価・条件評価・`42702` 検査・`%TYPE` 解決は両者で共有する。
pub(super) enum HostTxn<'a, 'e> {
    Session(&'a mut SessionTransaction<'e>),
    Trigger(TriggerBackend<'a>),
}

/// トリガ発火文脈の実行先。本体が実行できる文は `core::plpgsql_trigger_host` の文種ゲートが決める。
pub(super) struct TriggerBackend<'a> {
    pub(super) handle: &'a TriggerWriteHandle<'a>,
    /// 本体が書き込みを試みた回数（成功・失敗を問わない）。`EXCEPTION` 節が、書き込みを巻き戻せない
    /// ブロックで捕捉する fail-open を作らないための印（`rollback_block` が比べる）。
    pub(super) write_attempts: usize,
}

/// 条件の比較オペランド。リテラルのトークン（SQL を経由しない）か、SQL で求めた型付きの値。
#[derive(Clone)]
enum Operand {
    Literal(Vec<Token>),
    Value(PlScalar),
}

/// 比較に使う数値。PostgreSQL の型昇格に合わせ、整数同士・整数と numeric・numeric 同士は厳密に、
/// 浮動小数が絡むときは f64（double 精度）で比較する。
#[derive(Clone, Copy)]
enum Num {
    Int(i128),
    Dec(Decimal),
    Float(f64),
    /// `Decimal` に収まらない桁数の numeric リテラル（`1e301`・`1e-50` 等）の f64 近似。整数・
    /// `Decimal` との比較は、符号だけで大小が決まる極端な大きさ・小ささのときに限って行う。
    Wide(f64),
}

/// 符号付きの数値リテラル 1 個（`[Number]`・`[-, Number]`）を比較用の数値にする。整数形は i128、
/// 小数・指数形は `Decimal`（桁が収まらなければ [`Num::Wide`]）。解釈できない形は `None`。
fn literal_num(t: &[Token]) -> Option<Num> {
    let (neg, text) = match t {
        [Token::Number(n)] => (false, n.as_str()),
        [Token::Punct('-'), Token::Number(n)] => (true, n.as_str()),
        _ => return None,
    };
    if !lexer::is_single_number_literal(text) {
        return None;
    }
    if text.bytes().all(|b| b.is_ascii_digit()) {
        if let Ok(i) = text.parse::<i128>() {
            return Some(Num::Int(if neg { -i } else { i }));
        }
    } else if let Ok(d) = numeric::parse_literal_exact(text) {
        let u = if neg {
            d.unscaled().checked_neg()?
        } else {
            d.unscaled()
        };
        return Decimal::from_parts(u, d.scale()).ok().map(Num::Dec);
    }
    let f = text.parse::<f64>().ok().filter(|f| f.is_finite())?;
    Some(Num::Wide(if neg { -f } else { f }))
}

impl Num {
    /// f64 への変換（double との比較用。numeric は十進表記からの丸めで PostgreSQL の変換と一致する）。
    fn to_f64(self) -> Option<f64> {
        match self {
            Num::Int(i) => Some(i as f64),
            Num::Dec(d) => d.to_string().parse::<f64>().ok(),
            Num::Float(f) | Num::Wide(f) => Some(f),
        }
    }

    /// 厳密な十進表現（整数・`Decimal`）。
    fn to_decimal(self) -> Option<Decimal> {
        match self {
            Num::Int(i) => Decimal::from_parts(i, 0).ok(),
            Num::Dec(d) => Some(d),
            _ => None,
        }
    }

    fn sign(self) -> std::cmp::Ordering {
        match self {
            Num::Int(i) => i.cmp(&0),
            Num::Dec(d) => d.unscaled().cmp(&0),
            Num::Float(f) | Num::Wide(f) => {
                f.partial_cmp(&0.0).unwrap_or(std::cmp::Ordering::Equal)
            }
        }
    }
}

/// 厳密な数値（整数・`Decimal`）と [`Num::Wide`] の比較。`Wide` が整数・`Decimal` の表現範囲を
/// 十分に超える大きさ（|f| >= 1e39）なら符号で、十分に小さい（0 < |f| < 1e-38）なら相手の符号
/// （0 のときは `Wide` の符号）で決まる。どちらでもない境界の値は `None`。
fn cmp_exact_wide(exact: Num, wide: f64) -> Option<std::cmp::Ordering> {
    use std::cmp::Ordering;
    if wide.abs() >= 1e39 {
        return Some(if wide > 0.0 {
            Ordering::Less
        } else {
            Ordering::Greater
        });
    }
    if wide != 0.0 && wide.abs() < 1e-38 {
        return Some(match exact.sign() {
            Ordering::Equal if wide > 0.0 => Ordering::Less,
            Ordering::Equal => Ordering::Greater,
            o => o,
        });
    }
    None
}

/// 2 つの数値の大小（PostgreSQL の数値型昇格に沿う。解釈できない組は `None`）。
fn cmp_num(l: Num, r: Num) -> Option<std::cmp::Ordering> {
    match (l, r) {
        (Num::Int(a), Num::Int(b)) => Some(a.cmp(&b)),
        (Num::Float(_), _) | (_, Num::Float(_)) | (Num::Wide(_), Num::Wide(_)) => {
            l.to_f64()?.partial_cmp(&r.to_f64()?)
        }
        (Num::Wide(w), e) => cmp_exact_wide(e, w).map(std::cmp::Ordering::reverse),
        (e, Num::Wide(w)) => cmp_exact_wide(e, w),
        (a, b) => Some(numeric::cmp_exact(&a.to_decimal()?, &b.to_decimal()?)),
    }
}

impl Operand {
    /// 値を保つ裸のリテラルのトークン列にする（`FROM` の無い `WHERE` の比較へ渡す形。数値以外の比較と
    /// 非対応の形のフォールバック専用。数値同士は [`native_compare`] が先に評価する）。
    fn into_bare_tokens(self) -> Result<Vec<Token>, SqlSurfaceError> {
        match self {
            Operand::Literal(t) => Ok(t),
            Operand::Value(v) => {
                subst::scalar_tokens_styled(&v, VarRole::Value, subst::NumStyle::Bare)
            }
        }
    }

    /// 数値オペランドなら比較用の数値（非有限の浮動小数・数値以外は `None`）。
    fn num(&self) -> Option<Num> {
        match self {
            Operand::Literal(t) => literal_num(t),
            Operand::Value(v) => match &v.cell {
                Cell::SignedInteger(i) => Some(Num::Int(i128::from(*i))),
                Cell::Integer(u) => Some(Num::Int(i128::from(*u))),
                Cell::Float(f) if f.is_finite() => Some(Num::Float(*f)),
                Cell::Numeric(d) => Some(Num::Dec(*d)),
                _ => None,
            },
        }
    }
}

/// 数値同士の比較を値のまま行う（`=`・`<`・`>`・`<=`・`>=`・`<>`／`!=`）。`FROM` の無い `SELECT` の
/// 評価器は 2^53 以上の整数・値を正確に扱えない（どの書き方でも `22003`）ため、数値の比較は SQL を
/// 経由せずここで PostgreSQL の型昇格どおりに決める。数値以外・非有限値・判定できない組は `None`
/// （呼び出し側が従来の値のリテラル経由の比較へ回す）。
fn native_compare(l: &Operand, op: &[Token], r: &Operand) -> Option<bool> {
    use std::cmp::Ordering;
    let ord = cmp_num(l.num()?, r.num()?)?;
    Some(match op {
        [Token::Punct('=')] => ord == Ordering::Equal,
        [Token::Punct('<')] => ord == Ordering::Less,
        [Token::Punct('>')] => ord == Ordering::Greater,
        [Token::Le] => ord != Ordering::Greater,
        [Token::Ge] => ord != Ordering::Less,
        [Token::Punct('<'), Token::Punct('>')] => ord != Ordering::Equal,
        _ => return None,
    })
}

/// オペランドを単独で評価できない形の失敗か（構文誤り `42601`・未対応の形 `0A000`）。これらは条件
/// 全体を `WHERE` 形で評価し直す。それ以外（22xxx の評価エラー等）は本物のエラーとして返す。
fn is_shape_failure(e: &SqlSurfaceError) -> bool {
    matches!(e.wire_code(), "42601" | "0A000")
}

/// `tokens` から、`FROM` を含む最外の副問い合わせ `( SELECT .. )` の内側のトークン列を取り出す
/// （[`CorePlHost::pregate_expression`] が解析ゲートへ通す対象。入れ子は外側の中に含まれる）。
fn subquery_groups(tokens: &[Token]) -> Vec<Vec<Token>> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < tokens.len() {
        let is_open = matches!(tokens.get(i), Some(Token::Punct('(')))
            && matches!(tokens.get(i + 1), Some(Token::Keyword(Keyword::Select)));
        if !is_open {
            i += 1;
            continue;
        }
        let mut depth = 0usize;
        let mut j = i;
        let mut end = None;
        while let Some(t) = tokens.get(j) {
            match t {
                Token::Punct('(') => depth += 1,
                Token::Punct(')') => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        end = Some(j);
                        break;
                    }
                }
                _ => {}
            }
            j += 1;
        }
        let Some(end) = end else {
            break;
        };
        if let Some(inner) = tokens.get(i + 1..end) {
            if inner
                .iter()
                .any(|t| matches!(t, Token::Keyword(Keyword::From)))
            {
                out.push(inner.to_vec());
            }
        }
        i = end + 1;
    }
    out
}

/// 衝突判定の結果をキャッシュへ覚え、その値（判定できなかった `None` は覚えず `false`）を返す。
/// 判定できた結果（衝突あり・なしとも）だけを覚えるので、`EXCEPTION` で `42702` を捕捉した後の同じ文の再評価でも
/// 衝突は毎回返り、名前解決の一時的な失敗が「衝突なし」として固定されることもない。
fn remember_conflict(
    cache: &mut HashMap<(u8, usize), bool>,
    key: (u8, usize),
    computed: Option<bool>,
) -> bool {
    if let Some(c) = computed {
        cache.insert(key, c);
    }
    computed.unwrap_or(false)
}

/// 変数名と列名が衝突しうる役割（列としても読める位置）。リテラル専用位置（`LiteralSlot`）と
/// `INSERT .. VALUES` の定数式（`ConstExpr`・`ConstLone`。表の列を参照できない）は列を受理しないため除く。
fn is_column_capable(role: VarRole) -> bool {
    matches!(
        role,
        VarRole::Value
            | VarRole::WhereHead
            | VarRole::SelectItemBare
            | VarRole::OrderKey
            | VarRole::GroupKey
    )
}

impl<'a, 'e> CorePlHost<'a, 'e> {
    /// セッション文脈の 1 文を許可リスト解析・権限ゲート（`parse_tokens_gated`）へ通す。明示 Tx の writer 取得前は
    /// `BEGIN` 時点のスナップショットで解析する（実行の読み取り元と揃える。Issue #2403）。実行はしない。
    fn parse_session_tokens(&mut self, tokens: Vec<Token>) -> Result<ParsedSql, SqlSurfaceError> {
        let HostTxn::Session(txn) = &self.txn else {
            return Err(internal("PL/pgSQL host backend changed during a statement"));
        };
        // parse 中の定数式畳み込みがセッション TimeZone を読む。
        let _tz = session_time_zone_scope(self.session);
        let resolver = self.core.schema_resolver_for(self.ctx, self.session);
        let read_snap = if txn.status() == TransactionStatus::InTransaction {
            match txn.read_source()? {
                TxnReadSource::BeginSnapshot(snap) => Some(snap),
                _ => None,
            }
        } else {
            None
        };
        self.core.parse_tokens_gated(
            tokens,
            self.session,
            self.ctx.tenant_id(),
            Some(&resolver),
            read_snap.map(crate::core::PathSnap::Read),
        )
    }

    /// 1 文を実行せずに、実行時と同じ解析ゲート（権限・参照ゲートを含む）へ通す。バックエンドに応じて
    /// セッション文脈は [`Self::parse_session_tokens`]、トリガ発火文脈は `parse_trigger_tokens` を使う。
    fn parse_gate_only(&mut self, tokens: Vec<Token>) -> Result<(), SqlSurfaceError> {
        if matches!(self.txn, HostTxn::Trigger(_)) {
            let _clock_scope = self.core.trigger_firing_clock_scope()?;
            return self.parse_trigger_tokens(tokens).map(|_| ());
        }
        self.parse_session_tokens(tokens).map(|_| ())
    }

    /// 式に含まれる表参照つきの副問い合わせ（`( SELECT .. FROM ..)`）を、評価の前にすべて解析ゲートへ通す
    /// （実行しない。副作用なし）。短絡評価（`AND`／`OR`・`IN` の左辺 NULL 等）で実行されない部分も含め、
    /// 権限の無い主体には変数と列の衝突の有無・短絡の有無によらず同じ応答（`42501`）を返すための前置き。
    /// 表を参照しない式（副問い合わせに `FROM` が無い）は何もしない。
    ///
    /// 戻り値は「ゲートの判定が確定したか」。権限エラー（`42501`）だけを返す。それ以外の解析エラー（`LIMIT` の
    /// NULL・負値、型の不一致など、短絡で評価されなければ起きない値依存のエラー）は確定できないものとして
    /// `false` を返し、評価時の解析に任せる（main で成功していた短絡の枝を落とさない。評価される場合は
    /// `run_tokens` が同じゲートと衝突判定を行うため、衝突の有無で応答が変わることもない）。
    fn pregate_expression(
        &mut self,
        tokens: &[Token],
        sites: &[VarSite],
        env: &dyn VarLookup,
    ) -> Result<bool, SqlSurfaceError> {
        if subquery_groups(tokens).is_empty() {
            return Ok(true);
        }
        let Ok(toks) = subst::substitute(tokens, sites, env, false, subst::NumStyle::Bare) else {
            return Ok(false);
        };
        let mut conclusive = true;
        for group in subquery_groups(&toks) {
            match self.parse_gate_only(group) {
                Ok(()) => {}
                Err(e) if e.wire_code() == "42501" => return Err(e),
                Err(_) => conclusive = false,
            }
        }
        Ok(conclusive)
    }

    /// 許可リスト解析 → 文種・書き込みのゲート → 既存の実行本体、の順で 1 文を実行する。トリガ発火文脈
    /// （[`HostTxn::Trigger`]）は `core::plpgsql_trigger_host` の文種ゲート付きの経路へ回す（Issue #3184）。
    fn run_tokens(&mut self, tokens: Vec<Token>) -> Result<CoreOutcome, SqlSurfaceError> {
        if matches!(self.txn, HostTxn::Trigger(_)) {
            return self.run_tokens_trigger(tokens);
        }
        let parsed = self.parse_session_tokens(tokens)?;
        let writes = self.gate_parsed(&parsed)?;
        // 埋め込み SQL と同じ解析ゲートを通った後・実行の前に、変数と列の衝突を `42702` にする。
        self.raise_active_conflict()?;
        if writes {
            // 本体の文は operation_id を持たない。台帳必須の構成では書き込みを実行前に拒否する
            // （副作用ゼロ。D8）。
            if self.core.ledger_mode == LedgerMode::Ledgered {
                return Err(SqlSurfaceError::missing_operation_id());
            }
        }
        let HostTxn::Session(txn) = &mut self.txn else {
            return Err(internal("PL/pgSQL host backend changed during a statement"));
        };
        self.core
            .execute_in_active_txn(self.ctx, self.session, txn, &parsed)
    }

    /// 解析済みの文が本体で許す形か（文種・`USING OPERATION_ID`／`PARTITIONED`・揮発性）を検査し、
    /// 書き込む文なら `true`（両バックエンド共通のゲート）。
    pub(super) fn gate_parsed(&self, parsed: &ParsedSql) -> Result<bool, SqlSurfaceError> {
        let writes = classify(parsed)?;
        if parsed_operation_id(parsed).is_some() || is_partitioned_write(parsed) {
            return Err(unsupported(
                "USING OPERATION_ID and PARTITIONED are not supported inside a PL/pgSQL body",
            ));
        }
        if writes && !self.opts.may_write {
            return Err(unsupported(
                "a non-volatile PL/pgSQL function cannot modify data",
            ));
        }
        Ok(writes)
    }

    /// `42702`（変数名と列名の衝突。D3）の検出。参照する表（`FROM` 等の関係位置）のスキーマを引き、
    /// 列としても読める位置の未修飾の変数名が、その表の列名（疑似列 `id` を含む）と一致するかを
    /// `active_conflict` へ記録する。ここでは権限を判定せず、エラーも返さない: 衝突は、埋め込み SQL と同じ
    /// 解析ゲート（`parse_tokens_gated`）を通った文にだけ、実行の前に `42702` として返す
    /// （[`Self::raise_active_conflict`]）。ゲートで拒否される主体には、衝突の有無で応答が変わらない。
    /// 結果（bool）は文ごとにキャッシュし、`EXCEPTION` で捕捉した後の再実行でも衝突を落とさない。
    /// CTE・導出表・ビューの列は対象外（既知の差。設計書の追記参照）。
    fn check_conflicts(
        &mut self,
        key: (u8, usize),
        tokens: &[Token],
        sites: &[VarSite],
        env: Option<&dyn VarLookup>,
    ) -> Result<(), SqlSurfaceError> {
        let conflict = match self.conflict_checked.get(&key) {
            Some(c) => *c,
            None => {
                let computed = self.compute_conflict(tokens, sites);
                remember_conflict(&mut self.conflict_checked, key, computed)
            }
        };
        self.active_conflict = conflict;
        // 値・条件の式は、短絡で実行されない部分を含めて先に解析ゲートへ通し、その後で衝突を `42702` にする。
        if let Some(env) = env {
            if self.pregate_expression(tokens, sites, env)? {
                self.raise_active_conflict()?;
            }
        }
        Ok(())
    }

    /// 実行前の最終判定。ゲートを通った文に衝突があれば `42702`。
    pub(super) fn raise_active_conflict(&self) -> Result<(), SqlSurfaceError> {
        if self.active_conflict {
            return Err(SqlSurfaceError::ambiguous_column(
                "(a PL/pgSQL variable conflicts with a column)",
            ));
        }
        Ok(())
    }

    /// [`Self::check_conflicts`] の本体（キャッシュなし）。
    fn compute_conflict(&self, tokens: &[Token], sites: &[VarSite]) -> Option<bool> {
        let names: Vec<&str> = sites
            .iter()
            .filter(|s| is_column_capable(s.role))
            .filter_map(|s| match tokens.get(s.pos) {
                Some(Token::Ident(n)) => Some(n.as_str()),
                _ => None,
            })
            .collect();
        if names.is_empty() {
            return Some(false);
        }
        let mut work: Vec<Token> = tokens.to_vec();
        // 埋め込み SQL と同じ順（`search_path` → 関係名の書き換え）で未修飾名を解決する。解決に失敗する文は、
        // 後続の解析が同じ理由で拒否する（ここでは検査を省く）。
        if self.resolve_search_path_names(&mut work).is_err() {
            return None;
        }
        {
            let resolver = self.core.schema_resolver_for(self.ctx, self.session);
            // 関係名の解決に失敗する文は、後続の解析が同じ理由で拒否する（ここでは検査を省く）。
            if crate::sql::relation_name::rewrite_relation_names_full(&mut work, Some(&resolver))
                .is_err()
            {
                return None;
            }
        }
        let site_positions: HashSet<usize> = sites.iter().map(|s| s.pos).collect();
        let walk = crate::sql::relation_name::relation_positions(&work);
        for p in walk.positions {
            if site_positions.contains(&p.index) {
                continue;
            }
            let Some(Token::Ident(rel)) = work.get(p.index) else {
                continue;
            };
            let Ok(schema) = self.relation_schema(rel) else {
                continue;
            };
            let clash = names.iter().any(|n| {
                (n.eq_ignore_ascii_case("id") && schema.has_pseudo_id())
                    || schema
                        .columns
                        .iter()
                        .any(|c| c.name.eq_ignore_ascii_case(n))
            });
            if clash {
                return Some(true);
            }
        }
        Some(false)
    }

    /// `SELECT 1 WHERE <条件>` を実行して行の有無を返す。FROM の無い `SELECT` の `WHERE` は比較 1 個
    /// （または真偽値の式）だけを受理するため、複合条件の構文拒否は `0A000` に写す。
    fn where_probe(&mut self, cond_tokens: Vec<Token>) -> Result<bool, SqlSurfaceError> {
        let mut full = vec![
            Token::Keyword(Keyword::Select),
            Token::Number("1".to_string()),
            Token::Keyword(Keyword::Where),
        ];
        full.extend(cond_tokens);
        match self.run_tokens(full) {
            Ok(CoreOutcome::Query(qr)) => Ok(!qr.rows.is_empty()),
            Ok(_) => Err(internal("PL/pgSQL condition returned an unexpected result")),
            Err(e) if e.wire_code() == "42601" => Err(unsupported(
                "this condition form is not supported in PL/pgSQL",
            )),
            Err(e) => Err(e),
        }
    }

    /// オペランド（置換済みのトークン列）の値を求める。NULL は `None`。単独のリテラルは SQL を
    /// 経由せずそのまま返し、それ以外は `SELECT <式>` を同じ Tx・RLS で実行して 1 セルを取る。
    /// SQL で求めた値は型付きの [`PlScalar`] のまま返す（裸のリテラルへ戻すと、大きな整数・浮動小数が
    /// 整数精度の検査で `22003` になる。比較は [`native_compare`] か [`Operand::into_bare_tokens`]）。
    fn operand_value(&mut self, operand: &[Token]) -> Result<Option<Operand>, SqlSurfaceError> {
        match operand {
            [] => Err(unsupported(
                "this condition form is not supported in PL/pgSQL",
            )),
            [t] if is_word(t, "NULL") => Ok(None),
            [Token::Number(_) | Token::StringLiteral(_)]
            | [Token::Punct('-'), Token::Number(_)] => Ok(Some(Operand::Literal(operand.to_vec()))),
            [t] if is_word(t, "true") || is_word(t, "false") => {
                Ok(Some(Operand::Literal(operand.to_vec())))
            }
            _ => {
                let mut full = vec![Token::Keyword(Keyword::Select)];
                full.extend_from_slice(operand);
                match self.run_tokens(full)? {
                    CoreOutcome::Query(qr) => {
                        let v = single_scalar(&qr)?;
                        Ok((!v.is_null()).then_some(Operand::Value(v)))
                    }
                    _ => Err(internal("PL/pgSQL condition returned an unexpected result")),
                }
            }
        }
    }

    /// 評価済みの 2 オペランドを `op` で比べる。数値同士は評価済みの値のまま比較し（SQL へ戻すと、
    /// 書き方によらず 2^53 以上の値が `22003` になる）、それ以外（文字列・日時等）は値のリテラルに
    /// 置き換えて `where_probe` で比べる（`FROM` の無い `WHERE` は演算を含む式を受理しない）。
    fn compare_operands(
        &mut self,
        lv: Operand,
        op: &[Token],
        rv: Operand,
    ) -> Result<bool, SqlSurfaceError> {
        if let Some(b) = native_compare(&lv, op, &rv) {
            return Ok(b);
        }
        let mut lt = lv.into_bare_tokens()?;
        lt.extend_from_slice(op);
        lt.extend(rv.into_bare_tokens()?);
        self.where_probe(lt)
    }

    /// 複合条件の葉のオペランドを求める。「この形は評価できない」失敗（構文・未対応の形）は固定文言の
    /// `0A000` にし、評価の本物のエラー（`22012`・`22003` 等）はそのまま返す。比較・論理語を含む
    /// オペランドは受理しない（fail-closed）。
    fn leaf_operand(
        &mut self,
        expr: &SqlExpr,
        env: &dyn VarLookup,
        range: std::ops::Range<usize>,
    ) -> Result<Option<Operand>, SqlSurfaceError> {
        let slice = expr
            .tokens
            .get(range.clone())
            .ok_or_else(|| internal("PL/pgSQL condition operand out of range"))?;
        if has_compound_word(slice) || split_single_comparison(slice).is_some() {
            return Err(unsupported(COND_UNSUPPORTED));
        }
        self.operand_value_in(expr, env, range).map_err(|e| {
            if is_shape_failure(&e) {
                unsupported(COND_UNSUPPORTED)
            } else {
                e
            }
        })
    }

    /// `OR`・`AND`・`NOT` を含む条件の 3 値論理による評価（NULL は `None`）。`OR`/`AND` は左から右へ
    /// 短絡評価する（PostgreSQL の評価順に合わせ、`x <> 0 AND 10 / x > 1` は x=0 で偽）。`depth` は
    /// 再帰深さ（`MAX_BOOL_DEPTH` 超過は `0A000`）。`eval_cond` から呼ばれる。
    fn eval_bool_range(
        &mut self,
        expr: &SqlExpr,
        env: &dyn VarLookup,
        x: &Exprs<'_>,
        range: std::ops::Range<usize>,
        depth: usize,
    ) -> Result<Option<bool>, SqlSurfaceError> {
        if depth > MAX_BOOL_DEPTH {
            return Err(unsupported("condition is nested too deeply"));
        }
        let bad = || unsupported(COND_UNSUPPORTED);
        let range = x.strip_parens(range);
        let ors = x.split_or(&range).ok_or_else(bad)?;
        if ors.len() > 1 {
            let mut saw_null = false;
            for p in ors {
                match self.eval_bool_range(expr, env, x, p, depth + 1)? {
                    Some(true) => return Ok(Some(true)),
                    None => saw_null = true,
                    Some(false) => {}
                }
            }
            return Ok(if saw_null { None } else { Some(false) });
        }
        let ands = x.split_and(&range).ok_or_else(bad)?;
        if ands.len() > 1 {
            let mut saw_null = false;
            for p in ands {
                match self.eval_bool_range(expr, env, x, p, depth + 1)? {
                    Some(false) => return Ok(Some(false)),
                    None => saw_null = true,
                    Some(true) => {}
                }
            }
            return Ok(if saw_null { None } else { Some(true) });
        }
        let (rest, nots) = x.strip_not(range.clone());
        if nots > 0 {
            let v = self.eval_bool_range(expr, env, x, rest, depth + 1)?;
            return Ok(v.map(|b| if nots % 2 == 1 { !b } else { b }));
        }
        self.eval_bool_leaf(expr, env, x, range)
    }

    /// 論理結合を含まない葉（`IS NULL`・`BETWEEN`・`IN (リスト)`・比較・真偽値のオペランド）の評価。
    /// 単独で真偽（NULL を含む）を返せない形は、`where_probe` で NULL を偽に潰さず `0A000` にする。
    fn eval_bool_leaf(
        &mut self,
        expr: &SqlExpr,
        env: &dyn VarLookup,
        x: &Exprs<'_>,
        range: std::ops::Range<usize>,
    ) -> Result<Option<bool>, SqlSurfaceError> {
        let slice = expr
            .tokens
            .get(range.clone())
            .ok_or_else(|| internal("PL/pgSQL condition operand out of range"))?;
        if let Some((operand, negated)) = split_is_null(slice) {
            let r = range.start..range.start.saturating_add(operand.len());
            let is_null = self.leaf_operand(expr, env, r)?.is_none();
            return Ok(Some(is_null != negated));
        }
        if let Some((xr, neg, lo, hi)) = x.split_between(&range) {
            let xv = self.leaf_operand(expr, env, xr)?;
            let lov = self.leaf_operand(expr, env, lo)?;
            let hiv = self.leaf_operand(expr, env, hi)?;
            let ge = match (&xv, &lov) {
                (Some(a), Some(b)) => {
                    Some(self.compare_operands(a.clone(), &[Token::Ge], b.clone())?)
                }
                _ => None,
            };
            let le = match (&xv, &hiv) {
                (Some(a), Some(b)) => {
                    Some(self.compare_operands(a.clone(), &[Token::Le], b.clone())?)
                }
                _ => None,
            };
            let both = match (ge, le) {
                (Some(false), _) | (_, Some(false)) => Some(false),
                (Some(true), Some(true)) => Some(true),
                _ => None,
            };
            return Ok(both.map(|b| b != neg));
        }
        if x.is_boolean_form(&range) {
            let Some((xr, neg, items)) = x.split_in_list(&range) else {
                return Err(unsupported(COND_UNSUPPORTED));
            };
            let Some(xv) = self.leaf_operand(expr, env, xr)? else {
                return Ok(None);
            };
            let mut saw_null = false;
            for it in items {
                match self.leaf_operand(expr, env, it)? {
                    None => saw_null = true,
                    Some(iv) => {
                        if self.compare_operands(xv.clone(), &[Token::Punct('=')], iv)? {
                            return Ok(Some(!neg));
                        }
                    }
                }
            }
            return Ok(if saw_null { None } else { Some(neg) });
        }
        if has_compound_word(slice) {
            return Err(unsupported(COND_UNSUPPORTED));
        }
        if let Some((l, op, _)) = split_single_comparison(slice) {
            let l_end = range.start.saturating_add(l.len());
            let r_start = l_end.saturating_add(op.len());
            let lv = self.leaf_operand(expr, env, range.start..l_end)?;
            let rv = self.leaf_operand(expr, env, r_start..range.end)?;
            let (Some(lv), Some(rv)) = (lv, rv) else {
                return Ok(None);
            };
            return Ok(Some(self.compare_operands(lv, op, rv)?));
        }
        // 真偽値の変数・リテラル・関数呼び出し等の単独オペランド。
        let mismatch =
            || SqlSurfaceError::datatype_mismatch("argument of a condition must be type boolean");
        match self.leaf_operand(expr, env, range)? {
            None => Ok(None),
            Some(Operand::Value(v)) => match v.cell {
                Cell::Bool(b) => Ok(Some(b)),
                _ => Err(mismatch()),
            },
            Some(Operand::Literal(t)) => match t.as_slice() {
                [w] if is_word(w, "true") => Ok(Some(true)),
                [w] if is_word(w, "false") => Ok(Some(false)),
                _ => Err(mismatch()),
            },
        }
    }

    /// 式 `expr` の置換前トークン列の範囲 `range` を 1 個のオペランドとして評価する。範囲が変数 1 個
    /// だけなら環境の値をそのまま返し（NULL は `None`）、それ以外は範囲内の変数を置換して
    /// [`Self::operand_value`] で求める。
    fn operand_value_in(
        &mut self,
        expr: &SqlExpr,
        env: &dyn VarLookup,
        range: std::ops::Range<usize>,
    ) -> Result<Option<Operand>, SqlSurfaceError> {
        let Some(slice) = expr.tokens.get(range.clone()) else {
            return Err(internal("PL/pgSQL condition operand out of range"));
        };
        let sites: Vec<VarSite> = expr
            .var_refs
            .iter()
            .filter(|s| range.contains(&s.pos))
            .map(|s| VarSite {
                pos: s.pos - range.start,
                role: s.role,
                var: s.var.clone(),
            })
            .collect();
        if let ([_], [site]) = (slice, sites.as_slice()) {
            let v = env.scalar(&site.var)?;
            return Ok((!v.is_null()).then(|| Operand::Value(v.clone())));
        }
        let toks = subst::substitute(slice, &sites, env, false, subst::NumStyle::Typed)?;
        self.operand_value(&toks)
    }

    fn typed_relation_schema(&self, parts: &[String]) -> Result<TableSchema, SqlSurfaceError> {
        // 表が無い場合も他テナントの SCHEMA の表の場合も、区別のない同じ応答にする。
        let not_found = || SqlSurfaceError::undefined_table("relation");
        let rel = match parts {
            [name] => Token::Ident(name.clone()),
            [schema, name] => Token::QualifiedIdent {
                qualifier: schema.clone(),
                name: name.clone(),
            },
            _ => return Err(not_found()),
        };
        let mut toks = vec![
            Token::Keyword(Keyword::Select),
            Token::Ident("x".to_string()),
            Token::Keyword(Keyword::From),
            rel,
        ];
        self.resolve_search_path_names(&mut toks)
            .map_err(|e| match e {
                SqlSurfaceError::InsufficientPrivilege => e,
                _ => not_found(),
            })?;
        let resolver = self.core.schema_resolver_for(self.ctx, self.session);
        crate::sql::relation_name::rewrite_relation_names_full(&mut toks, Some(&resolver))
            .map_err(|e| match e {
                // USAGE の拒否は `42501` のまま返す（`42P01` へ化けさせない。Issue #2234）。
                SqlSurfaceError::InsufficientPrivilege => e,
                _ => not_found(),
            })?;
        let Some(Token::Ident(key)) = toks.get(3) else {
            return Err(not_found());
        };
        self.relation_schema(key).map_err(|_| not_found())
    }

    /// 未修飾の関係名を、発火元・呼び出し元から引き継いだ `search_path` で内部キーへ書き換える。埋め込み SQL の
    /// 解析入口（`EngineCore::parse_tokens_gated`）と同じ解決（`EngineCore::with_search_path_lookup`）を通し、
    /// 変数と列の衝突判定・`%TYPE`・`%ROWTYPE` の表の解決を実行される文の解決先にそろえる（Issue #3546）。
    /// 既定の path（テナント SCHEMA を含まず `public` も隠れない）では何もしない。`public` が隠れた path では
    /// 参照ゲート（`check_unqualified_refs`）も通す。
    fn resolve_search_path_names(&self, tokens: &mut [Token]) -> Result<(), SqlSurfaceError> {
        let session: &SessionState = &*self.session;
        if !(session.search_path_may_hold_tenant_schema() || session.search_path_hides_public()) {
            return Ok(());
        }
        let read_snap = self.begin_snapshot()?;
        let resolution = self.core.with_search_path_lookup(
            self.ctx.tenant_id(),
            session,
            read_snap,
            |lookup| crate::sql::search_path::resolve_path_refs(session, tokens, &[], lookup),
        )?;
        crate::sql::search_path::apply_rewrites(tokens, resolution.rewrites);
        // 埋め込み SQL の解析入口（`parse_tokens_gated_core`）と同じ参照ゲート。`public` が隠れた path で
        // どの要素にも無い未修飾名を、`public` の表として読まず `42P01` にそろえる。
        crate::sql::search_path::check_unqualified_refs(session, tokens, &[])?;
        Ok(())
    }

    /// 解決済みの表キーのスキーマを引く。トリガ発火文脈は外側の write txn から読み、同じ Tx で先に
    /// 行った DDL（`ADD COLUMN` 等）を取り込む（本体の SELECT・INSERT と同じ定義を見る。Issue #3546）。
    /// それ以外は確定済みカタログから読む。
    fn relation_schema(&self, key: &str) -> Result<TableSchema, SqlSurfaceError> {
        match &self.txn {
            HostTxn::Trigger(b) => b.handle.table_schema(key),
            HostTxn::Session(_) => {
                let not_found = |_| SqlSurfaceError::undefined_table("relation");
                match self.begin_snapshot()? {
                    Some(snap) => {
                        crate::catalog::get_table_schema_in_txn(snap, key).map_err(not_found)
                    }
                    None => self.core.storage.get_table_schema(key).map_err(not_found),
                }
            }
        }
    }

    /// セッション文脈で、明示 Tx の writer 取得前なら `BEGIN` 時点のスナップショットを返す。埋め込み SQL の
    /// 解析（`run_tokens`）と同じ読み取り元にそろえ、事前検査・型宣言の表解決が実行先の表とずれないようにする。
    /// それ以外（トリガ発火文脈・Tx 外・writer 取得後）は `None`。
    fn begin_snapshot(&self) -> Result<Option<&redb::ReadTransaction>, SqlSurfaceError> {
        let HostTxn::Session(txn) = &self.txn else {
            return Ok(None);
        };
        if txn.status() != TransactionStatus::InTransaction {
            return Ok(None);
        }
        match txn.read_source()? {
            TxnReadSource::BeginSnapshot(snap) => Ok(Some(snap)),
            _ => Ok(None),
        }
    }
}
/// 語（`IS`・`NOT` 等）の一致（大文字小文字を区別しない）。
fn is_word(t: &Token, w: &str) -> bool {
    matches!(t, Token::Ident(s) if s.eq_ignore_ascii_case(w))
}

/// 論理結合・述語など、オペランド単位の NULL 判定では扱わない語を含むか。
fn has_compound_word(toks: &[Token]) -> bool {
    toks.iter().any(|t| {
        matches!(t, Token::Keyword(Keyword::And))
            || ["OR", "NOT", "IS", "BETWEEN", "IN", "LIKE", "ILIKE", "CASE"]
                .iter()
                .any(|w| is_word(t, w))
    })
}

/// 深さ 0 の比較演算子の連なり（`=`・`<`・`>`・`<=`・`>=`・`<>`）が 1 個だけなら、その前後のオペランド。
fn split_single_comparison(toks: &[Token]) -> Option<(&[Token], &[Token], &[Token])> {
    let is_cmp = |t: &Token| matches!(t, Token::Punct('=' | '<' | '>') | Token::Le | Token::Ge);
    let mut depth = 0usize;
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for (i, t) in toks.iter().enumerate() {
        match t {
            Token::Punct('(') => depth = depth.saturating_add(1),
            Token::Punct(')') => depth = depth.checked_sub(1)?,
            t if depth == 0 && is_cmp(t) => match runs.last_mut() {
                Some(last) if last.1.checked_add(1) == Some(i) => last.1 = i,
                _ => runs.push((i, i)),
            },
            _ => {}
        }
    }
    let [(start, end)] = runs.as_slice() else {
        return None;
    };
    Some((
        toks.get(..*start)?,
        toks.get(*start..=*end)?,
        toks.get(end.checked_add(1)?..)?,
    ))
}

/// 末尾が `IS [NOT] NULL` で、その前が単一のオペランド（論理結合なし）なら、(オペランド, 否定か)。
fn split_is_null(toks: &[Token]) -> Option<(&[Token], bool)> {
    let (last, rest) = toks.split_last()?;
    if !is_word(last, "NULL") {
        return None;
    }
    let (rest, negated) = match rest.split_last() {
        Some((t, r)) if is_word(t, "NOT") => (r, true),
        _ => (rest, false),
    };
    let (is, operand) = rest.split_last()?;
    if !is_word(is, "IS") || operand.is_empty() || has_compound_word(operand) {
        return None;
    }
    split_single_comparison(operand)
        .is_none()
        .then_some((operand, negated))
}

impl CorePlHost<'_, '_> {
    fn eval_value_inner(
        &mut self,
        expr: &SqlExpr,
        env: &dyn VarLookup,
        _budget: &mut ExecBudget,
    ) -> Result<PlScalar, SqlSurfaceError> {
        if let Some(v) = direct_var(expr, env)? {
            return Ok(v);
        }
        if let Some(v) = bare_literal(expr) {
            return Ok(v);
        }
        // 条件式は `eval_cond` が衝突検査と事前ゲートを行う（ここで先に行うと二重に走る）。
        if expr.cond {
            let c = self.eval_cond(expr, env, _budget)?;
            return Ok(match c {
                Some(b) => PlScalar::new(Cell::Bool(b), ColumnType::Boolean),
                None => PlScalar::null(ColumnType::Boolean),
            });
        }
        let key = (0u8, std::ptr::from_ref(expr) as usize);
        self.check_conflicts(key, &expr.tokens, &expr.var_refs, Some(env))?;
        let toks = subst::substitute(
            &expr.tokens,
            &expr.var_refs,
            env,
            true,
            subst::NumStyle::Typed,
        )?;
        let mut full = vec![Token::Keyword(Keyword::Select)];
        full.extend(toks);
        match self.run_tokens(full) {
            Ok(CoreOutcome::Query(qr)) => single_scalar(&qr),
            Ok(_) => Err(internal(
                "PL/pgSQL expression returned an unexpected result",
            )),
            // 定義時分類が `WHERE` 形で受理した式（比較・論理式）は、条件として評価する。
            Err(e) if e.wire_code() == "42601" => {
                let c = self.eval_cond(expr, env, _budget)?;
                Ok(match c {
                    Some(b) => PlScalar::new(Cell::Bool(b), ColumnType::Boolean),
                    None => PlScalar::null(ColumnType::Boolean),
                })
            }
            Err(e) => Err(e),
        }
    }

    fn eval_cond_inner(
        &mut self,
        expr: &SqlExpr,
        env: &dyn VarLookup,
        _budget: &mut ExecBudget,
    ) -> Result<Option<bool>, SqlSurfaceError> {
        if let Some(v) = direct_var(expr, env)? {
            return match v.cell {
                Cell::Bool(b) => Ok(Some(b)),
                Cell::Null => Ok(None),
                _ => Err(SqlSurfaceError::datatype_mismatch(
                    "argument of a condition must be type boolean",
                )),
            };
        }
        let key = (0u8, std::ptr::from_ref(expr) as usize);
        self.check_conflicts(key, &expr.tokens, &expr.var_refs, Some(env))?;
        // 以降のオペランドは置換前のトークン列の範囲で扱う。変数 1 個だけのオペランドは値を環境から直接
        // 取り、SQL を経由しない（経由すると大きな整数・浮動小数が整数精度の検査で `22003` になる）。
        let orig = expr.tokens.as_slice();
        let base_range = strip_outer_parens_range(orig);
        let inner = orig.get(base_range.clone()).unwrap_or(orig);
        let base = base_range.start;
        // `<式> IS [NOT] NULL` は `FROM` の無い `SELECT .. WHERE` が構文として受理しないため、式の
        // 値を直接求めて判定する（三値論理に乗らず、常に真偽値）。
        if let Some((operand, negated)) = split_is_null(inner) {
            let range = base..base.saturating_add(operand.len());
            let is_null = self.operand_value_in(expr, env, range)?.is_none();
            return Ok(Some(is_null != negated));
        }
        // 単純比較は、いずれかのオペランドが NULL なら結果は NULL（`where_probe` の「行なし」＝偽に
        // 潰さない）。`a + 1 = 3` のような演算・括弧を含むオペランドも、値を求めて判定する。
        if !has_compound_word(inner) {
            if let Some((l, op, _)) = split_single_comparison(inner) {
                let l_end = base.saturating_add(l.len());
                let r_start = l_end.saturating_add(op.len());
                let r_end = base.saturating_add(inner.len());
                // 「この形は評価できない」失敗（構文・未対応の形）だけを後続の条件評価へ回す。0 除算
                // （22012）・範囲外（22003）などの評価の本物のエラーはそのまま返す（解析し直して
                // 別のコードに化けさせない）。
                let lv = self.operand_value_in(expr, env, base..l_end);
                let rv = self.operand_value_in(expr, env, r_start..r_end);
                match (lv, rv) {
                    (Ok(lv), Ok(rv)) => {
                        let (Some(lv), Some(rv)) = (lv, rv) else {
                            return Ok(None);
                        };
                        return Ok(Some(self.compare_operands(lv, op, rv)?));
                    }
                    (Err(e), _) | (_, Err(e)) if !is_shape_failure(&e) => return Err(e),
                    _ => {}
                }
            }
        }
        // `AND`・`OR`・`NOT`・`BETWEEN`・`IN (リスト)` を含む条件は、葉（比較・`IS NULL`・真偽値）を
        // 個別に評価して 3 値論理で結合する（Issue #2880・SQL-68）。`FROM` の無い `WHERE` は比較 1 個の
        // 形しか受理せず、数値も 2^53 以上を扱えないため、ここでは使わない。
        let vars: Vec<usize> = expr.var_refs.iter().map(|s| s.pos).collect();
        let x = Exprs::new(orig, &vars);
        if x.is_boolean_form(&base_range) {
            return self.eval_bool_range(expr, env, &x, base_range, 0);
        }
        // 単純比較・`IS NULL` 以外の形（複合条件・述語・真偽値の式）の最終手段。`FROM` の無い `WHERE` は
        // 比較に出る `CAST` の結果を受理しない場合があるため値を保つ裸の数値で置換し直す。この `WHERE` は
        // 比較 1 個の形しか受理せず、また SQL の評価器は 2^53
        // 以上の値を `CAST` 形でも裸でも `22003` にするため、ここでの置換形は精度の可否を変えない。
        let bare = subst::substitute(
            &expr.tokens,
            &expr.var_refs,
            env,
            false,
            subst::NumStyle::Bare,
        )?;
        Ok(Some(self.where_probe(bare)?))
    }

    fn exec_sql_inner(
        &mut self,
        sql: &EmbeddedSql,
        env: &dyn VarLookup,
        demand: RowDemand,
        _budget: &mut ExecBudget,
    ) -> Result<HostOutcome, SqlSurfaceError> {
        let key = (1u8, std::ptr::from_ref(sql) as usize);
        self.check_conflicts(key, &sql.tokens, &sql.var_refs, None)?;
        let toks = subst::substitute(
            &sql.tokens,
            &sql.var_refs,
            env,
            true,
            subst::NumStyle::Typed,
        )?;
        let out = self.run_tokens(toks)?;
        map_outcome(out, demand)
    }
}

impl PlHost for CorePlHost<'_, '_> {
    fn eval_value(
        &mut self,
        expr: &SqlExpr,
        env: &dyn VarLookup,
        _budget: &mut ExecBudget,
    ) -> Result<PlScalar, SqlSurfaceError> {
        let r = self.eval_value_inner(expr, env, _budget);
        self.active_conflict = false;
        r
    }

    fn eval_cond(
        &mut self,
        expr: &SqlExpr,
        env: &dyn VarLookup,
        _budget: &mut ExecBudget,
    ) -> Result<Option<bool>, SqlSurfaceError> {
        let r = self.eval_cond_inner(expr, env, _budget);
        self.active_conflict = false;
        r
    }

    fn values_equal(
        &mut self,
        a: &PlScalar,
        b: &PlScalar,
    ) -> Result<Option<bool>, SqlSurfaceError> {
        if a.is_null() || b.is_null() {
            return Ok(None);
        }
        if let (Cell::Bool(x), Cell::Bool(y)) = (&a.cell, &b.cell) {
            return Ok(Some(x == y));
        }
        // 整数・浮動小数同士は値のまま比較する（裸のリテラルへ戻すと大きな値が `22003` になる）。
        let (la, lb) = (Operand::Value(a.clone()), Operand::Value(b.clone()));
        if let Some(eq) = native_compare(&la, &[Token::Punct('=')], &lb) {
            return Ok(Some(eq));
        }
        let mut toks = la.into_bare_tokens()?;
        toks.push(Token::Punct('='));
        toks.extend(lb.into_bare_tokens()?);
        Ok(Some(self.where_probe(toks)?))
    }

    fn exec_sql(
        &mut self,
        sql: &EmbeddedSql,
        env: &dyn VarLookup,
        demand: RowDemand,
        _budget: &mut ExecBudget,
    ) -> Result<HostOutcome, SqlSurfaceError> {
        let r = self.exec_sql_inner(sql, env, demand, _budget);
        self.active_conflict = false;
        r
    }

    fn exec_dynamic(
        &mut self,
        query: &str,
        using: &[PlScalar],
        demand: RowDemand,
        _budget: &mut ExecBudget,
    ) -> Result<HostOutcome, SqlSurfaceError> {
        if query.len() > lexer::MAX_INPUT_LEN {
            return Err(SqlSurfaceError::payload_too_large(
                "EXECUTE string is too large",
            ));
        }
        let toks = lexer::tokenize_with_params(query)
            .map_err(|_| SqlSurfaceError::unsupported("syntax error in the EXECUTE string"))?;
        let toks = subst::substitute_params(&toks, using, subst::NumStyle::Typed)?;
        let out = self.run_tokens(toks)?;
        map_outcome(out, demand)
    }

    // ---- `EXCEPTION` 節（Issue #2227・SQL-70）。Tx の内部 savepoint API へ委ねる ----

    fn block_savepoint(&mut self) -> Result<PlSavepoint, SqlSurfaceError> {
        match &mut self.txn {
            HostTxn::Session(txn) => txn.pl_savepoint_push(&*self.session).map(PlSavepoint),
            // トリガ発火文脈は savepoint を持てない。印には、ブロックに入った時点の書き込み試行回数を
            // 入れ、`rollback_block` が「ブロック内で書き込みを試みたか」を判定する。
            HostTxn::Trigger(b) => Ok(PlSavepoint(b.write_attempts)),
        }
    }

    fn rollback_block(&mut self, sp: &PlSavepoint) -> Result<(), SqlSurfaceError> {
        match &mut self.txn {
            HostTxn::Session(txn) => txn.pl_rollback_to(sp.0, self.session),
            // 書き込みを試みたブロックは巻き戻せない（既定の `Ok(())` で捕捉すると、書き込みを残したまま
            // 続行する fail-open になる）。捕捉せずに `0A000` を伝える。純粋な評価エラーだけ捕捉できる。
            HostTxn::Trigger(b) => {
                if b.write_attempts > sp.0 {
                    Err(unsupported(
                        "an EXCEPTION block after a data modification is not supported inside a trigger function",
                    ))
                } else {
                    Ok(())
                }
            }
        }
    }

    fn release_block(&mut self, sp: PlSavepoint) {
        if let HostTxn::Session(txn) = &mut self.txn {
            txn.pl_release(sp.0);
        }
    }

    fn can_catch(&self) -> bool {
        match &self.txn {
            HostTxn::Session(txn) => txn.status() == TransactionStatus::InTransaction,
            HostTxn::Trigger(_) => true,
        }
    }

    /// `SQLERRM` は、入口の出口と同じ `scrub_error`（SCHEMA 配下の内部キー `#<id>.` を利用者向けの
    /// 名前へ戻す）を通した文言にする。
    fn handler_message(&mut self, e: &SqlSurfaceError) -> String {
        self.core.scrub_error(self.ctx, e.clone()).client_message()
    }

    fn context_label(&self) -> String {
        if self.inline_block {
            "PL/pgSQL function inline_code_block".to_string()
        } else {
            "PL/pgSQL function".to_string()
        }
    }

    fn resolve_type(&mut self, ty: &DeclType) -> Result<ResolvedType, SqlSurfaceError> {
        match ty {
            DeclType::Named(_) => Err(internal(
                "named PL/pgSQL type is resolved by the interpreter",
            )),
            DeclType::Record => Ok(ResolvedType::Record(None)),
            DeclType::PercentType { path } => {
                let Some((col, rel)) = path.split_last() else {
                    return Err(unsupported("unsupported %TYPE reference in PL/pgSQL"));
                };
                // `x%TYPE`（変数の型）は初版の対象外。`表.列%TYPE`・`スキーマ.表.列%TYPE` のみ。
                if rel.is_empty() || rel.len() > 2 {
                    return Err(unsupported("unsupported %TYPE reference in PL/pgSQL"));
                }
                let schema = self.typed_relation_schema(rel)?;
                // 可視の `id` 疑似列は `schema.columns` に無いが `SELECT id` では BigInt として読める。
                if schema.has_pseudo_id() && col.eq_ignore_ascii_case("id") {
                    return Ok(ResolvedType::Scalar(ColumnType::BigInt));
                }
                schema
                    .columns
                    .iter()
                    .find(|c| c.name.eq_ignore_ascii_case(col))
                    .map(|c| ResolvedType::Scalar(c.ty.clone()))
                    .ok_or_else(|| SqlSurfaceError::undefined_column("column"))
            }
            DeclType::PercentRowType { path } => {
                let schema = self.typed_relation_schema(path)?;
                // `SELECT *` は可視の `id` 疑似列を先頭に返す（旧式・移行済みの表）ため、行型にも含める。
                let mut fields: Vec<(String, ColumnType)> = Vec::new();
                if schema.has_pseudo_id() {
                    fields.push(("id".to_string(), ColumnType::BigInt));
                }
                fields.extend(
                    schema
                        .columns
                        .iter()
                        .map(|c| (c.name.clone(), c.ty.clone())),
                );
                Ok(ResolvedType::Record(Some(fields)))
            }
        }
    }
}

/// トリガ関数の戻り値を発火側の [`TriggerOutcome`] へ写す（Tx 版・発火文脈版で共有）。NULL は `Skip`、行は
/// 表の列と名前・数・型で照合して `Proceed`。
fn map_trigger_return(
    schema: &TableSchema,
    ret: TriggerReturn,
) -> Result<TriggerOutcome, SqlSurfaceError> {
    match ret {
        TriggerReturn::Null => Ok(TriggerOutcome::Skip),
        TriggerReturn::Row(mut fields) => {
            // `%ROWTYPE`／`SELECT *` は可視の `id` 疑似列を先頭に含める。`id` はトリガから書き換えられず
            // 元の行 ID を保つため、戻り値に先頭の `id` があれば構造検査の前に取り除く。
            if schema.has_pseudo_id()
                && fields.len() == schema.columns.len().saturating_add(1)
                && fields
                    .first()
                    .is_some_and(|(n, _)| n.eq_ignore_ascii_case("id"))
            {
                fields.remove(0);
            }
            let mismatch = || {
                SqlSurfaceError::datatype_mismatch(
                    "returned row structure does not match the structure of the triggering table",
                )
            };
            if fields.len() != schema.columns.len() {
                return Err(mismatch());
            }
            let mut row = Vec::with_capacity(fields.len());
            for ((name, v), col) in fields.into_iter().zip(&schema.columns) {
                if name != col.name {
                    return Err(mismatch());
                }
                let v = crate::plpgsql::value::assign_cast(v, &col.ty)?;
                row.push(
                    crate::sql::matview::cell_to_value(v.cell, &col.ty).map_err(|_| {
                        SqlSurfaceError::feature_not_supported(
                            "trigger row has a column type unsupported in PL/pgSQL",
                        )
                    })?,
                );
            }
            crate::trigger::fire::check_returned_row(schema, &row)?;
            Ok(TriggerOutcome::Proceed(row))
        }
    }
}

impl EngineCore {
    /// 既に開いている Tx（明示・暗黙）の上で PL/pgSQL の本体を実行する（Issue #2226・ADR D5）。
    /// `txn` が `Idle` なら `Internal`（呼び出し側の不変条件違反。fail-closed）、`Failed` なら `25P02`。
    /// 本体のエラーでは Tx を `Failed` にする（暗黙 Tx は破棄）。エラーは出口で内部キー
    /// （`#<id>.<name>`）を利用者向けの名前へ戻す。再入の不変条件は本モジュールの doc を参照。
    pub(crate) fn run_plpgsql_in_txn<'e>(
        &'e self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        txn: &mut SessionTransaction<'e>,
        call: PlInvocation<'_>,
    ) -> Result<CallOutcome, SqlSurfaceError> {
        Self::check_resolution_tenant(session, ctx)?;
        match txn.status() {
            TransactionStatus::Idle => {
                return Err(internal("PL/pgSQL body requires an active transaction"))
            }
            TransactionStatus::Failed => return Err(txn.take_failed_error()),
            TransactionStatus::InTransaction => {}
        }
        let r = self.run_plpgsql_active(ctx, session, txn, call);
        if r.is_err() {
            txn.fail();
        }
        r.map_err(|e| self.scrub_error(ctx, e))
    }

    /// `txn` が `Idle` なら暗黙 Tx を開いて本体を実行し、成功で commit・失敗で abort する（すべての
    /// 経路で後始末する）。開いている Tx があればそこへ参加する（[`Self::run_plpgsql_in_txn`]）。
    pub(crate) fn run_plpgsql_autocommit<'e>(
        &'e self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        txn: &mut SessionTransaction<'e>,
        call: PlInvocation<'_>,
    ) -> Result<CallOutcome, SqlSurfaceError> {
        if txn.status() != TransactionStatus::Idle {
            return self.run_plpgsql_in_txn(ctx, session, txn, call);
        }
        Self::check_resolution_tenant(session, ctx)?;
        txn.begin_implicit(&self.storage, session)
            .map_err(|e| self.scrub_error(ctx, e))?;
        match self.run_plpgsql_active(ctx, session, txn, call) {
            Ok(out) => {
                txn.commit_implicit(session)
                    .map_err(|e| self.scrub_error(ctx, e))?;
                Ok(out)
            }
            Err(e) => {
                txn.abort_implicit();
                Err(self.scrub_error(ctx, e))
            }
        }
    }

    /// Active な Tx の上で本体を実行する（状態遷移は呼び出し側が行う）。
    fn run_plpgsql_active<'e>(
        &'e self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        txn: &mut SessionTransaction<'e>,
        call: PlInvocation<'_>,
    ) -> Result<CallOutcome, SqlSurfaceError> {
        let PlInvocation {
            body,
            args,
            ret,
            opts,
        } = call;
        let mut budget = ExecBudget::new(self.plpgsql_limits, self.result_limits.max_result_rows());
        let mut host = CorePlHost {
            core: self,
            ctx,
            session,
            txn: HostTxn::Session(txn),
            opts,
            conflict_checked: HashMap::new(),
            active_conflict: false,
            inline_block: true,
        };
        run_function(body, args, ret, &mut host, &mut budget)
    }

    /// `LANGUAGE sql|plpgsql` の関数 1 回を、既に開いている Tx の上で実行する（Issue #2218・SQL-67 (5)）。
    /// 呼び出し元は `core::routine_call` の `RoutineCallHost`（式の畳み込みから）。本体は原文から毎回
    /// 解析して定義時と同じ検証を通し、呼び出し元と同じ `PolicyContext`（RLS）・Tx で実行する。Tx の
    /// 状態遷移（`Failed` 化・暗黙 Tx の破棄）とエラーの `scrub_error` は外側の実行入口が担う。
    /// 再入の不変条件は本モジュールの doc を参照（外側の実行器が表ハンドルを開いていない時点から呼ぶ）。
    pub(crate) fn run_routine_active<'e>(
        &'e self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        txn: &mut SessionTransaction<'e>,
        def: &RoutineDefinition,
        args: Vec<PlScalar>,
        may_write: bool,
    ) -> Result<PlScalar, SqlSurfaceError> {
        // 集合返却・トリガ関数はここ（スカラー起動）では実行しない。集合返却は `run_set_routine_active`。
        let RoutineReturn::Scalar(ret) = &def.ret else {
            return Err(unsupported(
                "this function cannot be called as an ordinary scalar function",
            ));
        };
        let typed: Vec<Option<CastType>> = def.param_types.iter().cloned().map(Some).collect();
        let decls = super::function_define::param_decls(&def.params, &typed)?;
        let limits = &self.plpgsql_limits;
        let opts = ParseOptions::new(decls, ReturnShape::Scalar)
            .with_limits(limits.max_nesting_depth(), limits.max_body_bytes());
        let mut budget = ExecBudget::new(self.plpgsql_limits, self.result_limits.max_result_rows());
        let mut host = CorePlHost {
            core: self,
            ctx,
            session,
            txn: HostTxn::Session(txn),
            opts: PlCallOptions { may_write },
            conflict_checked: HashMap::new(),
            active_conflict: false,
            inline_block: false,
        };
        match def.language {
            FunctionLanguage::Sql => {
                let mut body = parse_sql_function_body(&def.body_source, &opts)?;
                validate_embedded(&mut body, self)?;
                check_result_shape(&body)?;
                run_sql_function(&body, args, ret, &mut host, &mut budget)
            }
            FunctionLanguage::Plpgsql => {
                let mut body = parse_body(&def.body_source, &opts)?;
                validate_embedded(&mut body, self)?;
                let spec = ReturnSpec {
                    shape: ReturnShape::Scalar,
                    ty: Some(ret.result_column_type().ok_or_else(|| {
                        unsupported("unsupported return type of a function call")
                    })?),
                };
                match run_function(&body, args, &spec, &mut host, &mut budget)? {
                    CallOutcome::Scalar(v) => Ok(v),
                    _ => Err(internal("PL/pgSQL function did not return a scalar")),
                }
            }
            FunctionLanguage::Declarative => {
                Err(internal("declarative function routed as routine"))
            }
        }
    }

    /// 集合返却の `LANGUAGE sql` 関数 1 回を、既に開いている Tx の上で実行する（Issue #2220・SQL-67）。
    /// 呼び出し元は `core::function_scan_exec`（`FROM` 句の関数呼び出し）だけ。本体は原文から毎回解析して
    /// 定義時と同じ検証を通し、呼び出し元と同じ `PolicyContext`（RLS）・Tx で実行する。返す行は宣言された
    /// 出力列の型へ変換済みで、行数・バイト数は `ExecBudget`（`--max-result-rows`）の上限内。
    /// Tx の状態遷移とエラーの `scrub_error` は外側の実行入口が担う。
    pub(crate) fn run_set_routine_active<'e>(
        &'e self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        txn: &mut SessionTransaction<'e>,
        def: &RoutineDefinition,
        args: Vec<PlScalar>,
        may_write: bool,
    ) -> Result<Vec<Vec<PlScalar>>, SqlSurfaceError> {
        let RoutineReturn::Set(cols) = &def.ret else {
            return Err(unsupported("this function is not a set-returning function"));
        };
        // 集合返却は `LANGUAGE sql` だけ（構文段が拒否済み。ここは防御）。
        if def.language != FunctionLanguage::Sql {
            return Err(unsupported(
                "set-returning functions are supported only for LANGUAGE sql",
            ));
        }
        let col_types: Vec<CastType> = cols.iter().map(|(_, t)| t.clone()).collect();
        let typed: Vec<Option<CastType>> = def.param_types.iter().cloned().map(Some).collect();
        let decls = super::function_define::param_decls(&def.params, &typed)?;
        let limits = &self.plpgsql_limits;
        let opts = ParseOptions::new(decls, ReturnShape::Scalar)
            .with_limits(limits.max_nesting_depth(), limits.max_body_bytes());
        let mut budget = ExecBudget::new(self.plpgsql_limits, self.result_limits.max_result_rows());
        let mut host = CorePlHost {
            core: self,
            ctx,
            session,
            txn: HostTxn::Session(txn),
            opts: PlCallOptions { may_write },
            conflict_checked: HashMap::new(),
            active_conflict: false,
            inline_block: false,
        };
        let mut body = parse_sql_function_body(&def.body_source, &opts)?;
        validate_embedded(&mut body, self)?;
        check_result_shape(&body)?;
        run_sql_set_function(&body, args, &col_types, &mut host, &mut budget)
    }

    /// 既に開いている Tx の上でトリガ関数を 1 回実行する内部 API（Issue #2228・ADR D9）。状態ゲートと
    /// エラー時の `Failed` 化は [`Self::run_plpgsql_in_txn`] と同じ。戻り値は発火側の
    /// [`TriggerOutcome`]（NULL は `Skip`、行は表の列と照合して `Proceed`）。本番の
    /// `TriggerFunctionInvoker`（発火時はセッション・Tx を持たない）は [`Self::run_trigger_with_handle`]（Issue #3184）が担う。
    pub(crate) fn invoke_trigger_function_in_txn<'e>(
        &'e self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        txn: &mut SessionTransaction<'e>,
        inv: TriggerInvocation<'_>,
    ) -> Result<TriggerOutcome, SqlSurfaceError> {
        Self::check_resolution_tenant(session, ctx)?;
        match txn.status() {
            TransactionStatus::Idle => {
                return Err(internal("PL/pgSQL body requires an active transaction"))
            }
            TransactionStatus::Failed => return Err(txn.take_failed_error()),
            TransactionStatus::InTransaction => {}
        }
        let r = self.run_trigger_active(ctx, session, txn, inv);
        if r.is_err() {
            txn.fail();
        }
        r.map_err(|e| self.scrub_error(ctx, e))
    }

    fn run_trigger_active<'e>(
        &'e self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        txn: &mut SessionTransaction<'e>,
        inv: TriggerInvocation<'_>,
    ) -> Result<TriggerOutcome, SqlSurfaceError> {
        let mut budget = ExecBudget::new(self.plpgsql_limits, self.result_limits.max_result_rows());
        let mut host = CorePlHost {
            core: self,
            ctx,
            session,
            txn: HostTxn::Session(txn),
            opts: inv.opts,
            conflict_checked: HashMap::new(),
            active_conflict: false,
            inline_block: false,
        };
        let ret = run_trigger_function(inv.body, &inv.vars, &mut host, &mut budget)?;
        map_trigger_return(inv.schema, ret)
    }
    /// セッションも `SessionTransaction` も持たない発火文脈で、トリガ関数の本体を実行する（Issue #3184）。
    /// `handle` は外側の文の write txn と呼び出しテナントの `PolicyContext` の借用で、本体の SQL はこれを
    /// 通して同じ txn・同じ RLS で実行される（[`HostTxn::Trigger`]）。`session` は発火元の主体の写しから
    /// 作った派生セッション（`core::plpgsql_trigger_host`）。Tx の状態遷移は持たない（文の取り消しは
    /// 発火側が txn ごと破棄して行う）。呼び出し元は `TriggerHost for EngineCore` だけ。
    pub(super) fn run_trigger_with_handle(
        &self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        handle: &TriggerWriteHandle<'_>,
        inv: TriggerInvocation<'_>,
    ) -> Result<TriggerOutcome, SqlSurfaceError> {
        // 文数・反復の計数は `ExecBudget` の現スレッド共有カウンタで、外側のトリガ本体の `ExecBudget` が生きている間に
        // 入れ子の発火で作るこの予算は、そのカウンタへ合算される（実行モデル D11。テストは
        // `nested_triggers_share_the_statement_budget`）。
        let mut budget = ExecBudget::new(self.plpgsql_limits, self.result_limits.max_result_rows());
        // 本体全体（複数文・入れ子の発火）で時刻を 1 つに揃える（SQL-37）。外側の文が式スコープの時刻を
        // 張っていなければここで 1 回だけ確定して張る（本体の文ごとに張り直さない）。
        let _firing_clock_scope = self.trigger_firing_clock_scope()?;
        let mut host = CorePlHost {
            core: self,
            ctx,
            session,
            txn: HostTxn::Trigger(TriggerBackend {
                handle,
                write_attempts: 0,
            }),
            opts: inv.opts,
            conflict_checked: HashMap::new(),
            active_conflict: false,
            inline_block: false,
        };
        let ret = run_trigger_function(inv.body, &inv.vars, &mut host, &mut budget)?;
        map_trigger_return(inv.schema, ret)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 衝突ありの結果は覚えられ（再評価で素通りしない）、判定できなかった結果は覚えない。
    #[test]
    fn conflict_cache_keeps_conflicts_and_skips_unresolved() {
        let mut cache = HashMap::new();
        assert!(!remember_conflict(&mut cache, (0, 1), None));
        assert!(cache.is_empty());
        assert!(remember_conflict(&mut cache, (0, 1), Some(true)));
        assert_eq!(cache.get(&(0, 1)), Some(&true));
        assert!(!remember_conflict(&mut cache, (0, 2), Some(false)));
        assert_eq!(cache.get(&(0, 2)), Some(&false));
    }

    /// 副問い合わせの取り出しは `FROM` を含む最外の `( SELECT .. )` だけ（入れ子は外側に含める。表を参照しない
    /// 副問い合わせ・括弧だけの式は対象外）。
    #[test]
    fn subquery_groups_picks_outermost_from_bearing_selects() {
        let toks = lexer::tokenize(
            "p + 1 > 0 AND (SELECT count(*) FROM d WHERE n >= (SELECT 1 FROM e)) > 0 AND (SELECT 1) = 1 AND (2 + 3) = 5",
        )
        .expect("tokenize");
        let groups = subquery_groups(&toks);
        assert_eq!(groups.len(), 1);
        assert!(groups[0]
            .iter()
            .any(|t| matches!(t, Token::Keyword(Keyword::From))));
        assert!(matches!(
            groups[0].first(),
            Some(Token::Keyword(Keyword::Select))
        ));
    }
}
