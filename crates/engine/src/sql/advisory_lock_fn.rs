//! アドバイザリロックの関数（設計記録: `docs/design/advisory-lock.md`）。
//!
//! - 実行するのは、投影が呼び出し 1 項目だけの `FROM` なし `SELECT`（専用形）で、最上位の実行入口だけが
//!   解釈する。それ以外の位置は束縛段が固定の `0A000` にする。
//! - ロックの鍵のテナントは、認証済みの `PolicyContext` の値だけを使う。
//! - エラー文言は固定で、キー・テナント・保持者を含めない。

use std::time::Duration;

use crate::advisory_lock::{
    AdvisoryKey, AdvisoryLockManager, Contention, LockError, MAX_LOCK_WAIT,
};
use crate::catalog::ColumnType;
use crate::sql::allowlist::{SqlSurfaceError, ValidatedConstSelect};
use crate::sql::cast_value::{parse_int4_text, parse_int8_text, IntTextError};
use crate::sql::exec::{Cell, ColumnMeta, QueryResult, ResultRow};
use crate::sql::mode::SessionState;
use crate::sql::udf_call::Expr;

/// 専用形で提供する関数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AdvisoryFn {
    Lock,
    TryLock,
    Unlock,
    UnlockAll,
}

const PROVIDED: [(&str, AdvisoryFn); 4] = [
    ("pg_advisory_lock", AdvisoryFn::Lock),
    ("pg_try_advisory_lock", AdvisoryFn::TryLock),
    ("pg_advisory_unlock", AdvisoryFn::Unlock),
    ("pg_advisory_unlock_all", AdvisoryFn::UnlockAll),
];

/// アドバイザリロックの関数名の一覧（提供する 4 名と、提供せず `0A000` にする 7 名）。
/// 名前の予約と束縛段の拒否が共有する。`pg_catalog.` 修飾の除去の一覧（`pg_catalog_name`）は
/// 同じ名前を別に持ち、各名が含まれることをそちらの単体テストで固定する。
pub(crate) const FUNCTION_NAMES: [&str; 11] = [
    "pg_advisory_lock",
    "pg_try_advisory_lock",
    "pg_advisory_unlock",
    "pg_advisory_unlock_all",
    "pg_advisory_lock_shared",
    "pg_try_advisory_lock_shared",
    "pg_advisory_unlock_shared",
    "pg_advisory_xact_lock",
    "pg_advisory_xact_lock_shared",
    "pg_try_advisory_xact_lock",
    "pg_try_advisory_xact_lock_shared",
];

pub(crate) fn is_function_name(name: &str) -> bool {
    FUNCTION_NAMES.iter().any(|f| name.eq_ignore_ascii_case(f))
}

/// 専用形の外での呼び出しの拒否（固定文言の `0A000`）。
pub(crate) fn unsupported_context() -> SqlSurfaceError {
    SqlSurfaceError::feature_not_supported("advisory lock functions are not supported in this form")
}

/// 専用形の文。
pub(crate) struct AdvisoryForm<'a> {
    func: AdvisoryFn,
    args: &'a [Expr],
    /// 結果列の名前（別名が無ければ関数名）。
    column: String,
}

impl AdvisoryForm<'_> {
    /// `void` を返す関数は空文字列の `text` 1 列で表す。
    pub(crate) fn columns(&self) -> Vec<ColumnMeta> {
        let ty = match self.func {
            AdvisoryFn::Lock | AdvisoryFn::UnlockAll => ColumnType::Text,
            AdvisoryFn::TryLock | AdvisoryFn::Unlock => ColumnType::Boolean,
        };
        vec![ColumnMeta::Computed {
            name: self.column.clone(),
            ty: Some(ty),
        }]
    }

    fn result(&self, cell: Cell) -> QueryResult {
        QueryResult {
            columns: self.columns(),
            rows: vec![ResultRow {
                id: 0,
                score: 0.0,
                cells: vec![cell],
            }],
        }
    }

    /// 引数を検査して鍵を返す。`None` はいずれかの引数が `NULL`（STRICT）か、引数を持たない関数。
    ///
    /// 個数・型の不一致は `42883`。ロック表には触れない。
    pub(crate) fn key(
        &self,
        session: &SessionState,
    ) -> Result<Option<AdvisoryKey>, SqlSurfaceError> {
        match (self.func, self.args) {
            (AdvisoryFn::UnlockAll, []) => Ok(None),
            (AdvisoryFn::UnlockAll, _) => Err(type_mismatch()),
            (_, [key]) => Ok(bigint_arg(session, key)?.map(AdvisoryKey::Big)),
            (_, [first, second]) => {
                // 片方が `NULL` でも、もう片方の型は検査する。
                let first = integer_arg(session, first)?;
                let second = integer_arg(session, second)?;
                Ok(first.zip(second).map(|(a, b)| AdvisoryKey::Pair(a, b)))
            }
            _ => Err(type_mismatch()),
        }
    }
}

/// 検証済みの `FROM` なし `SELECT` が専用形なら返す。当たらない文は束縛段が拒否する。
pub(crate) fn form(validated: &ValidatedConstSelect) -> Option<AdvisoryForm<'_>> {
    if validated.where_clause().is_some()
        || validated.having().is_some()
        || validated.limit().is_some()
        || validated.offset().is_some()
        || !validated.hidden_keys.is_empty()
    {
        return None;
    }
    let [item] = validated.items() else {
        return None;
    };
    if item.aggregate().is_some() {
        return None;
    }
    let Expr::Call { name, args } = item.expr() else {
        return None;
    };
    let (canonical, func) = PROVIDED
        .iter()
        .find(|(f, _)| name.eq_ignore_ascii_case(f))?;
    Some(AdvisoryForm {
        func: *func,
        args,
        column: item.alias().unwrap_or(canonical).to_string(),
    })
}

fn type_mismatch() -> SqlSurfaceError {
    SqlSurfaceError::undefined_function(
        "advisory lock function for the argument types does not exist",
    )
}

const CONSTANT_ONLY: &str = "advisory lock arguments support only constant expressions";

/// 定数でない引数の拒否。引用付きの `"null"`・`"true"`・`"false"` は構文段がこれで拒否する。
pub(crate) fn non_constant_argument() -> SqlSurfaceError {
    SqlSurfaceError::feature_not_supported(CONSTANT_ONLY)
}

fn is_null(e: &Expr) -> bool {
    match e {
        Expr::Null => true,
        Expr::Ident(n) => n.eq_ignore_ascii_case("null"),
        _ => false,
    }
}

fn is_boolean_keyword(e: &Expr) -> bool {
    matches!(e, Expr::Ident(n) if n.eq_ignore_ascii_case("true") || n.eq_ignore_ascii_case("false"))
}

/// 型の決まらない文字列リテラルは、PostgreSQL と同じく引数の整数型の入力文法で読む。
/// 失敗の文言は固定で、入力値を含めない。
fn literal_error(e: IntTextError) -> SqlSurfaceError {
    match e {
        IntTextError::Range => {
            SqlSurfaceError::numeric_out_of_range("advisory lock key is out of range")
        }
        IntTextError::Syntax => SqlSurfaceError::invalid_text_representation(
            "invalid input syntax for an advisory lock key",
        ),
    }
}

fn eval_integer(
    session: &SessionState,
    expr: &Expr,
    accepts: fn(Option<&ColumnType>, crate::sql::udf_call::ExprType) -> bool,
) -> Result<Option<i64>, SqlSurfaceError> {
    let cell = crate::sql::sequence_fn::eval_constant_arg(
        session,
        expr,
        accepts,
        CONSTANT_ONLY,
        type_mismatch,
    )?;
    match cell {
        Cell::SignedInteger(v) => Ok(Some(v)),
        // 整数モードは 2^53 を超える整数を scale 0 の numeric で運ぶ。`bigint` に収まらない値は
        // PostgreSQL では numeric 型なので、型の不一致にする。
        Cell::Numeric(d) => d.to_string().parse().map(Some).map_err(|_| type_mismatch()),
        Cell::Null => Ok(None),
        _ => Err(type_mismatch()),
    }
}

fn bigint_arg(session: &SessionState, expr: &Expr) -> Result<Option<i64>, SqlSurfaceError> {
    match expr {
        e if is_null(e) => Ok(None),
        e if is_boolean_keyword(e) => Err(type_mismatch()),
        Expr::String(s) => parse_int8_text(s).map(Some).map_err(literal_error),
        e => eval_integer(session, e, |col, _| {
            matches!(
                col,
                Some(ColumnType::SmallInt | ColumnType::Integer | ColumnType::BigInt)
            )
        }),
    }
}

fn integer_arg(session: &SessionState, expr: &Expr) -> Result<Option<i32>, SqlSurfaceError> {
    match expr {
        e if is_null(e) => Ok(None),
        e if is_boolean_keyword(e) => Err(type_mismatch()),
        Expr::String(s) => parse_int4_text(s).map(Some).map_err(literal_error),
        e => eval_integer(session, e, |col, _| {
            matches!(col, Some(ColumnType::SmallInt | ColumnType::Integer))
        })?
        .map(|v| i32::try_from(v).map_err(|_| type_mismatch()))
        .transpose(),
    }
}

fn map_lock_error(e: LockError) -> SqlSurfaceError {
    match e {
        LockError::Deadlock => SqlSurfaceError::DeadlockDetected,
        LockError::NotAvailable => SqlSurfaceError::AdvisoryLockNotAvailable,
        LockError::LimitExceeded => SqlSurfaceError::payload_too_large("too many advisory locks"),
        LockError::Interrupted(reason) => SqlSurfaceError::QueryCanceled { reason },
        LockError::Internal => SqlSurfaceError::Internal {
            detail: "advisory lock failed".to_string(),
        },
    }
}

/// 文を取り巻くトランザクションの状態。
pub(crate) struct LockWaitContext {
    /// 単一 writer を保持しているか。持ったまま待つと全テナントの書き込みが止まるため、待たない。
    pub(crate) writer_held: bool,
    /// トランザクションの持続時間上限までの残り。
    pub(crate) remaining: Option<Duration>,
}

/// 専用形の実行結果。`acquired` はこの文がロックを取得したか（Tx の読み取り起点の開き直しに使う）。
pub(crate) struct LockOutcome {
    pub(crate) result: QueryResult,
    pub(crate) acquired: bool,
}

/// 専用形の実行。`tenant` は認証済みのテナント。
pub(crate) fn execute(
    manager: &AdvisoryLockManager,
    session: &SessionState,
    tenant: &str,
    form: &AdvisoryForm<'_>,
    context: LockWaitContext,
) -> Result<LockOutcome, SqlSurfaceError> {
    let done = |cell, acquired| LockOutcome {
        result: form.result(cell),
        acquired,
    };
    let key = form.key(session)?;
    let locks = session.advisory_locks();
    if form.func == AdvisoryFn::UnlockAll {
        locks.release_all();
        return Ok(done(Cell::Text(String::new()), false));
    }
    let Some(key) = key else {
        return Ok(done(Cell::Null, false));
    };
    let contention = match form.func {
        AdvisoryFn::TryLock => Contention::Skip,
        _ if context.writer_held => Contention::Fail,
        _ => Contention::Wait(
            context
                .remaining
                .map_or(MAX_LOCK_WAIT, |r| r.min(MAX_LOCK_WAIT)),
        ),
    };
    let mut locked = false;
    let cell = match form.func {
        AdvisoryFn::Unlock => {
            let released = locks.release(tenant, key).map_err(map_lock_error)?;
            if !released {
                crate::notice::push_notice(crate::notice::Notice {
                    level: crate::notice::NoticeLevel::Warning,
                    sqlstate: "01000".to_string(),
                    message: "you don't own a lock of type ExclusiveLock".to_string(),
                    detail: None,
                    hint: None,
                });
            }
            Cell::Bool(released)
        }
        func => {
            let acquired = locks
                .acquire(manager, tenant, key, contention, || {
                    crate::interrupt::check_now_at("advisory-lock-wait")
                })
                .map_err(map_lock_error)?;
            locked = acquired;
            if func == AdvisoryFn::TryLock {
                Cell::Bool(acquired)
            } else {
                Cell::Text(String::new())
            }
        }
    };
    Ok(done(cell, locked))
}
