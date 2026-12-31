//! SEQUENCE 関数 `setval`／`lastval`／`nextval` の実行本体（TABLE-24・ERR-6。設計記録:
//! `docs/design/sequence-namespace-and-ledger.md` §10）。
//!
//! `core.rs` の `ParsedSql::SequenceFunction` 腕（autocommit・明示／暗黙トランザクション・Describe）から
//! 呼ばれ、検証済みの [`ValidatedSequenceFunction`] を実行して 1 行 1 列の `bigint` 結果（[`QueryResult`]）
//! を返す。永続状態は `catalog::sequence` へ委譲し、セッションの `currval`／`lastval` 状態は
//! [`crate::sql::sequence_scope`] が持つ。
//!
//! テナント境界（P0）: `setval` が書くのは呼び出し元テナントの状態行だけで、他テナントの採番へ影響しない
//! （TABLE-24 (2)）。`lastval`・`currval` はテナント込みのキーで引く。エラー文言に値・テナント・他テナントの
//! 存在情報を含めない。`setval` は DDL 権限ゲートをかけない（作用範囲が自テナントに閉じるため。§10）。
//!
//! SEQUENCE 単位の権限（`role-privilege-model.md` S1・S2・S4）: ACL で判定すべき主体
//! （`schema_privilege::acl_checked_principal`。未束縛・所有者相当は免除）は、`setval` が UPDATE、`lastval` が
//! USAGE か SELECT を要求する。名前の解決（不在 `42P01`）が先、権限（`42501`）が後、値域（`22003`）はその後。
//! 拒否は副作用の前に返る。
//!
//! 永続化: autocommit は自前の書き込み txn で状態行を書き、commit 成功後にメモリ上の現在値を反映する。
//! トランザクション内は共有 write txn に書いて即時にメモリへ反映する（ROLLBACK してもメモリは戻らず、
//! PostgreSQL の `setval` の非トランザクション性と同じ）。

use crate::catalog::sequence::{AllocError, SetvalArgs, SetvalError};
use crate::catalog::{CatalogError, ColumnType};
use crate::sql::allowlist::{
    SequenceFnKind, SetvalArg, SqlSurfaceError, ValidatedSequenceFunction,
};
use crate::sql::exec::{Cell, ColumnMeta, QueryResult, ResultRow};
use crate::sql::mode::SessionState;
use crate::sql::udf_call::{Expr, ExprType, UdfRegistry};
use crate::storage::Storage;
use redb::ReadableDatabase;

/// 結果列のメタデータ（1 列・`bigint`）。実行と Describe が共有する唯一の写像。
pub(crate) fn columns(f: &ValidatedSequenceFunction) -> Vec<ColumnMeta> {
    vec![ColumnMeta::Computed {
        name: f.column_name(),
        ty: Some(ColumnType::BigInt),
    }]
}

fn result(f: &ValidatedSequenceFunction, value: i64) -> QueryResult {
    result_cell(f, Cell::SignedInteger(value))
}

fn result_cell(f: &ValidatedSequenceFunction, cell: Cell) -> QueryResult {
    QueryResult {
        columns: columns(f),
        rows: vec![ResultRow {
            id: 0,
            score: 0.0,
            cells: vec![cell],
        }],
    }
}

/// 副作用のある単独形の関数（`setval`・アドバイザリロック）の引数の定数式を評価する。列参照・ルーチン・
/// `nextval`／`currval` は `0A000`（文言は `constant_only`）、型が `accepts` に合わなければ `mismatch`。
/// 整数は定数式の整数モードで評価し、2^53 超も正確に扱う。
pub(crate) fn eval_constant_arg(
    session: &SessionState,
    expr: &Expr,
    accepts: fn(Option<&ColumnType>, ExprType) -> bool,
    constant_only: &'static str,
    mismatch: fn() -> SqlSurfaceError,
) -> Result<Cell, SqlSurfaceError> {
    let unsupported = || SqlSurfaceError::feature_not_supported(constant_only);
    let mut detect = crate::sql::routine_fold::Folder::new(
        session.udfs(),
        crate::sql::routine_fold::FoldMode::Detect,
    );
    // `Detect` は式木を変えず、拒否もしない。
    let _ = detect.fold(expr, crate::sql::routine_fold::Position::Always);
    if detect.found() || detect.found_sequence() {
        return Err(unsupported());
    }
    crate::sql::const_select::reject_non_constant(expr).map_err(|_| unsupported())?;
    let registry = UdfRegistry::default();
    let mut budget = crate::sql::udf_call::MAX_EXPR_NODES;
    let (bound, ty, result_ty) =
        match crate::sql::udf_call::bind_const_expr_mode(expr, &registry, &mut budget, false) {
            // 整数モードに無いキャストは通常の束縛で試す（2^53 超は `22003` になり、丸めない）。
            Err(e) if e.wire_code() == "0A000" => {
                let mut budget = crate::sql::udf_call::MAX_EXPR_NODES;
                crate::sql::udf_call::bind_const_projection_expr(expr, &registry, &mut budget)?
            }
            other => other?,
        };
    // PostgreSQL と同じく、引数の型の不一致は評価より先に拒否する。
    if !accepts(result_ty.as_ref(), ty) {
        return Err(mismatch());
    }
    let value = crate::sql::udf_call::eval(&bound, 0, &[])?;
    crate::sql::const_select::expr_value_to_cell(value, result_ty.as_ref())
}

fn eval_setval_expr(
    session: &SessionState,
    expr: &Expr,
    accepts: fn(Option<&ColumnType>, ExprType) -> bool,
) -> Result<Cell, SqlSurfaceError> {
    eval_constant_arg(
        session,
        expr,
        accepts,
        "setval arguments support only constant expressions",
        setval_type_mismatch,
    )
}

fn setval_type_mismatch() -> SqlSurfaceError {
    SqlSurfaceError::undefined_function("function setval for the argument types does not exist")
}

/// 値と第 3 引数を確定する。どちらかが `NULL` なら `None`（`setval` は STRICT）。
fn setval_values(
    session: &SessionState,
    value: &SetvalArg<i64>,
    is_called: &SetvalArg<bool>,
) -> Result<Option<(i64, bool)>, SqlSurfaceError> {
    let value = match value {
        SetvalArg::Value(v) => Some(*v),
        SetvalArg::Null => None,
        SetvalArg::Expr(e) => {
            let integer = |col: Option<&ColumnType>, _| {
                matches!(
                    col,
                    Some(ColumnType::SmallInt | ColumnType::Integer | ColumnType::BigInt)
                )
            };
            match eval_setval_expr(session, e, integer)? {
                Cell::SignedInteger(v) => Some(v),
                // 整数モードは 2^53 を超える整数を scale 0 の numeric で運ぶ。`bigint` に
                // 収まらない値は PostgreSQL では numeric 型なので、型の不一致にする。
                Cell::Numeric(d) => Some(
                    d.to_string()
                        .parse::<i64>()
                        .map_err(|_| setval_type_mismatch())?,
                ),
                Cell::Null => None,
                _ => return Err(setval_type_mismatch()),
            }
        }
    };
    let is_called = match is_called {
        SetvalArg::Value(v) => Some(*v),
        SetvalArg::Null => None,
        SetvalArg::Expr(e) => match eval_setval_expr(session, e, |_, ty| ty == ExprType::Bool)? {
            Cell::Bool(b) => Some(b),
            Cell::Null => None,
            _ => return Err(setval_type_mismatch()),
        },
    };
    Ok(value.zip(is_called))
}

fn internal(detail: &str) -> SqlSurfaceError {
    SqlSurfaceError::Internal {
        detail: detail.to_string(),
    }
}

/// `setval` の失敗を SQL 表層のエラーへ写像する（範囲外 `22003`・件数上限 `54000`・
/// カタログ系は SEQUENCE DDL と同じ写像）。文言は固定で値・テナントを含まない。
fn map_setval_error(e: SetvalError, poisoned: bool) -> SqlSurfaceError {
    use crate::catalog::sequence::AllocError;
    match e {
        SetvalError::OutOfRange => {
            SqlSurfaceError::numeric_out_of_range("setval: value is out of bounds for sequence")
        }
        SetvalError::SessionFull if poisoned => internal("sequence session state unavailable"),
        SetvalError::SessionFull => SqlSurfaceError::payload_too_large("too many sequences"),
        SetvalError::Alloc(AllocError::TooManyCursors) => {
            SqlSurfaceError::payload_too_large("too many sequences")
        }
        SetvalError::Alloc(AllocError::Catalog(c)) | SetvalError::Catalog(c) => {
            crate::sql::ddl::map_sequence_error(c, "setval failed")
        }
        SetvalError::Alloc(_) => internal("sequence allocator unavailable"),
        SetvalError::PermissionDenied => SqlSurfaceError::InsufficientPrivilege,
    }
}

/// `nextval` の失敗を SQL 表層のエラーへ写像する（上限到達 `2200H`・件数上限 `54000`・権限 `42501`・
/// ロック毒化 `XX000`。カタログ系は SEQUENCE DDL と同じ写像）。文言は固定で値・テナントを含まない。
fn map_nextval_error(e: SetvalError, poisoned: bool) -> SqlSurfaceError {
    match e {
        SetvalError::Alloc(AllocError::LimitReached { ascending }) => {
            SqlSurfaceError::SequenceGeneratorLimitExceeded { ascending }
        }
        SetvalError::Alloc(AllocError::Poisoned) => internal("sequence allocator unavailable"),
        SetvalError::OutOfRange => internal("sequence value unavailable"),
        // カタログ系だけ文言を `nextval failed` にする（SQLSTATE の写像は `map_setval_error` と同じ）。
        SetvalError::Alloc(AllocError::Catalog(c)) | SetvalError::Catalog(c) => {
            crate::sql::ddl::map_sequence_error(c, "nextval failed")
        }
        other => map_setval_error(other, poisoned),
    }
}

/// `nextval` が払い出した値をセッションの `currval`／`lastval` へ記録する。
fn record_nextval(
    session: &SessionState,
    storage: &Storage,
    tenant_id: &str,
    sequence_id: u64,
    value: i64,
) -> Result<(), SqlSurfaceError> {
    let handle = session.sequences_handle();
    let mut state = handle
        .lock()
        .map_err(|_| internal("sequence session state unavailable"))?;
    if state.record_nextval(
        tenant_id,
        sequence_id,
        value,
        storage.sequence_allocator().generation(sequence_id),
    ) {
        Ok(())
    } else {
        Err(SqlSurfaceError::payload_too_large("too many sequences"))
    }
}

/// `setval(..., true)` の値をセッションの `currval` へ記録する（`lastval` の対象は変えない）。
fn record_session(
    session: &SessionState,
    storage: &Storage,
    tenant_id: &str,
    sequence_id: u64,
    value: i64,
) -> Result<(), SqlSurfaceError> {
    let handle = session.sequences_handle();
    let mut state = handle
        .lock()
        .map_err(|_| internal("sequence session state unavailable"))?;
    if state.record_setval(
        tenant_id,
        sequence_id,
        value,
        storage.sequence_allocator().generation(sequence_id),
    ) {
        Ok(())
    } else {
        Err(SqlSurfaceError::payload_too_large("too many sequences"))
    }
}

/// 件数上限の事前検査（commit の前に呼び、commit 後の記録失敗を防ぐ）。ロックの毒化は
/// `poisoned` を立てて拒否側に倒す。
fn admit_fn<'a>(
    session: &'a SessionState,
    tenant_id: &'a str,
    is_called: bool,
    poisoned: &'a std::cell::Cell<bool>,
) -> impl FnOnce(u64) -> bool + 'a {
    move |id| {
        if !is_called {
            return true;
        }
        match session.sequences_handle().lock() {
            Ok(state) => state.can_record(tenant_id, id),
            Err(_) => {
                poisoned.set(true);
                false
            }
        }
    }
}

/// [`setval_values`] の失敗・`NULL` は、名前の解決（`42P01`・`42809`）を先に確かめてから返す。
fn setval_args(
    session: &SessionState,
    value: &SetvalArg<i64>,
    is_called: &SetvalArg<bool>,
    resolve: impl FnOnce() -> Result<(), CatalogError>,
) -> Result<Option<(i64, bool)>, SqlSurfaceError> {
    let values = setval_values(session, value, is_called);
    if !matches!(values, Ok(Some(_))) {
        resolve().map_err(|e| crate::sql::ddl::map_sequence_error(e, "setval failed"))?;
    }
    values
}

/// autocommit での実行（`setval` は自前の書き込み txn、`lastval` はスナップショット読み取り）。
pub(crate) fn execute_autocommit(
    storage: &Storage,
    session: &SessionState,
    tenant_id: &str,
    f: &ValidatedSequenceFunction,
) -> Result<QueryResult, SqlSurfaceError> {
    match &f.kind {
        SequenceFnKind::Setval {
            name,
            value,
            is_called,
        } => {
            let Some((value, is_called)) = setval_args(session, value, is_called, || {
                let read_txn = storage.db().begin_read()?;
                crate::catalog::sequence::resolve_sequence_in_src(&read_txn, name).map(|_| ())
            })?
            else {
                return Ok(result_cell(f, Cell::Null));
            };
            let poisoned = std::cell::Cell::new(false);
            let args = SetvalArgs {
                name,
                value,
                is_called,
                acl_role: crate::sql::schema_privilege::acl_checked_principal(session),
            };
            let id = storage
                .set_sequence_value(
                    tenant_id,
                    &args,
                    admit_fn(session, tenant_id, is_called, &poisoned),
                )
                .map_err(|e| map_setval_error(e, poisoned.get()))?;
            // commit 済みの後段。件数上限は `admit_fn` が commit 前に検査済みで、ここで失敗しうるのは
            // セッション状態のロックの毒化だけ（接続単位の値で、発生は想定しない）。
            if is_called {
                record_session(session, storage, tenant_id, id, value)?;
            }
            Ok(result(f, value))
        }
        SequenceFnKind::Nextval { name } => {
            let poisoned = std::cell::Cell::new(false);
            let (id, value) = storage
                .next_sequence_value(
                    tenant_id,
                    name,
                    crate::sql::schema_privilege::acl_checked_principal(session),
                    admit_fn(session, tenant_id, true, &poisoned),
                )
                .map_err(|e| map_nextval_error(e, poisoned.get()))?;
            // 値は消費済み。件数上限は `admit_fn` が事前検査済みで、ここで失敗しうるのはロックの毒化だけ。
            record_nextval(session, storage, tenant_id, id, value)?;
            Ok(result(f, value))
        }
        SequenceFnKind::Lastval => lastval(
            storage,
            session,
            tenant_id,
            f,
            |id| storage.sequence_id_exists(id),
            |id, role| storage.sequence_privileges(tenant_id, id, &[role]),
            true,
        ),
    }
}

/// 書き込みの占有を取る前の判定（Issue #4675）。解決・権限・範囲・セッション状態の上限を [`execute_in_txn`] と同じ
/// 関数・同じ順で確かめ、値は進めない。`Ok(Some)` は書き込まずに終わる結果（`setval` の引数が `NULL`）、
/// `Ok(None)` は占有を取って本体へ進む。`lastval()` は占有を取らないので対象外。
pub(crate) fn precheck_in_src<R: crate::storage::read_source::ReadSource>(
    src: &R,
    session: &SessionState,
    tenant_id: &str,
    f: &ValidatedSequenceFunction,
) -> Result<Option<QueryResult>, SqlSurfaceError> {
    let poisoned = std::cell::Cell::new(false);
    match &f.kind {
        SequenceFnKind::Setval {
            name,
            value,
            is_called,
        } => {
            let Some((value, is_called)) = setval_args(session, value, is_called, || {
                crate::catalog::sequence::resolve_sequence_in_src(src, name).map(|_| ())
            })?
            else {
                return Ok(Some(result_cell(f, Cell::Null)));
            };
            let args = SetvalArgs {
                name,
                value,
                is_called,
                acl_role: crate::sql::schema_privilege::acl_checked_principal(session),
            };
            crate::catalog::sequence::authorize_setval_in(
                src,
                tenant_id,
                &args,
                admit_fn(session, tenant_id, is_called, &poisoned),
            )
            .map_err(|e| map_setval_error(e, poisoned.get()))?;
            Ok(None)
        }
        SequenceFnKind::Nextval { name } => {
            precheck_nextval_in_src(src, session, tenant_id, name)?;
            Ok(None)
        }
        SequenceFnKind::Lastval => Ok(None),
    }
}

/// `nextval` の占有の前の判定（単独の文と、式位置の [`nextval_value`] が共有する。Issue #4675）。値は進めない。
pub(crate) fn precheck_nextval_in_src<R: crate::storage::read_source::ReadSource>(
    src: &R,
    session: &SessionState,
    tenant_id: &str,
    name: &str,
) -> Result<(), SqlSurfaceError> {
    let poisoned = std::cell::Cell::new(false);
    crate::catalog::sequence::authorize_nextval_in(
        src,
        tenant_id,
        name,
        crate::sql::schema_privilege::acl_checked_principal(session),
        admit_fn(session, tenant_id, true, &poisoned),
    )
    .map(|_| ())
    .map_err(|e| map_nextval_error(e, poisoned.get()))
}

/// 明示／暗黙トランザクション内での実行。`write_txn` はセッションの共有書き込み txn で、
/// `setval` はこれへ状態行を書き（commit は呼び出し元の COMMIT）、メモリ上の現在値を即時に
/// 反映する（同じ Tx で RESTART 済みの ID は共有メモリでなく Tx カーソルを更新する。Issue #3702）。
/// 戻り値の真偽は「永続状態を書いたか」（呼び出し元が `has_writes` を立てる根拠）。
pub(crate) fn execute_in_txn(
    storage: &Storage,
    write_txn: &redb::WriteTransaction,
    session: &SessionState,
    tenant_id: &str,
    f: &ValidatedSequenceFunction,
) -> Result<(QueryResult, bool), SqlSurfaceError> {
    match &f.kind {
        SequenceFnKind::Setval {
            name,
            value,
            is_called,
        } => {
            let Some((value, is_called)) = setval_args(session, value, is_called, || {
                crate::catalog::sequence::resolve_sequence_in_src(write_txn, name).map(|_| ())
            })?
            else {
                return Ok((result_cell(f, Cell::Null), false));
            };
            let poisoned = std::cell::Cell::new(false);
            let args = SetvalArgs {
                name,
                value,
                is_called,
                acl_role: crate::sql::schema_privilege::acl_checked_principal(session),
            };
            let id = crate::catalog::sequence::setval_in_txn(
                storage.sequence_allocator(),
                write_txn,
                tenant_id,
                &args,
                admit_fn(session, tenant_id, is_called, &poisoned),
                true,
            )
            .map_err(|e| map_setval_error(e, poisoned.get()))?;
            if is_called {
                record_session(session, storage, tenant_id, id, value)?;
            }
            Ok((result(f, value), true))
        }
        SequenceFnKind::Nextval { name } => {
            let poisoned = std::cell::Cell::new(false);
            let (id, value) = crate::catalog::sequence::nextval_in_txn(
                storage.sequence_allocator(),
                write_txn,
                tenant_id,
                name,
                crate::sql::schema_privilege::acl_checked_principal(session),
                admit_fn(session, tenant_id, true, &poisoned),
            )
            .map_err(|e| map_nextval_error(e, poisoned.get()))?;
            record_nextval(session, storage, tenant_id, id, value)?;
            Ok((result(f, value), true))
        }
        SequenceFnKind::Lastval => {
            let r = lastval(
                storage,
                session,
                tenant_id,
                f,
                |id| crate::catalog::sequence::sequence_id_exists_in(write_txn, id),
                |id, role| {
                    crate::catalog::privilege::sequence_privileges_in_txn(
                        write_txn,
                        tenant_id,
                        id,
                        &[role],
                    )
                },
                // Tx 内の不在は未コミットの DROP のことがある。履歴を消すと ROLLBACK で SEQUENCE が戻っても
                // 戻らないため、ここでは捨てない（COMMIT 後は世代の回収と次回の確認が捨てる。Issue #3779）。
                false,
            )?;
            Ok((r, false))
        }
    }
}

/// `lastval()` の本体。対象はこのセッション・呼び出し元テナントで最後に `nextval` が成功した
/// SEQUENCE で、内部 ID で存在確認する（RENAME は ID を保つため生き、DROP 後は同名で作り直しても
/// 別 ID なので無効）。無効なら該当エントリを捨てて `55000`（fail-closed。設計記録 D6）。
fn lastval(
    storage: &Storage,
    session: &SessionState,
    tenant_id: &str,
    f: &ValidatedSequenceFunction,
    exists: impl FnOnce(u64) -> Result<bool, CatalogError>,
    privileges: impl Fn(u64, u64) -> Result<u16, CatalogError>,
    forget_missing: bool,
) -> Result<QueryResult, SqlSurfaceError> {
    let handle = session.sequences_handle();
    let target = {
        let mut state = handle
            .lock()
            .map_err(|_| internal("sequence session state unavailable"))?;
        let generation_of = |id| storage.sequence_allocator().generation(id);
        // 世代不一致（DROP・ID 再利用）のエントリは返す前に回収する（スロット漏れ防止）。
        state.reclaim_stale_last(tenant_id, generation_of);
        state.lastval(tenant_id, generation_of)
    };
    let Some((id, value)) = target else {
        return Err(SqlSurfaceError::LastvalNotYetDefined);
    };
    let alive = exists(id).map_err(|e| crate::sql::ddl::map_sequence_error(e, "lastval failed"))?;
    if !alive {
        if forget_missing {
            handle
                .lock()
                .map_err(|_| internal("sequence session state unavailable"))?
                .forget(tenant_id, id);
        }
        return Err(SqlSurfaceError::LastvalNotYetDefined);
    }
    // 権限検査は対象が決まり存在が確認された後（USAGE か SELECT。Issue #2235）。読み取り失敗は拒否側。
    crate::sql::object_privilege::check_any_of(
        crate::sql::schema_privilege::acl_checked_principal(session),
        crate::catalog::privilege::PRIV_USAGE | crate::catalog::privilege::PRIV_SELECT,
        &|role| {
            privileges(id, role)
                .map_err(|e| crate::sql::ddl::map_sequence_error(e, "lastval failed"))
        },
    )?;
    Ok(result(f, value))
}

/// `nextval`／`currval` の文字列引数を relation キーへ正規化する（Issue #4211。TABLE-24・TABLE-27）。
///
/// - 未修飾: そのまま（search_path の解決は Parse 時のトークン書き換えが済ませている）
/// - `public.<名>`: search_path を介さず public の `<名>`
/// - 組み込み SCHEMA・`pg_temp` の修飾: SEQUENCE は存在しないため `42P01`（名前は書かれたとおり）
/// - それ以外の修飾（解決器を通らなかったテナント SCHEMA 等）・引用付き: `0A000`（fail-closed）
/// - 識別子規則違反: `42601`
pub(crate) fn normalize_sequence_name(raw: &str) -> Result<String, SqlSurfaceError> {
    if raw.contains('"') {
        return Err(SqlSurfaceError::feature_not_supported(
            "schema-qualified or quoted sequence names are not supported",
        ));
    }
    let invalid = || SqlSurfaceError::unsupported("invalid sequence name");
    let Some((schema, rest)) = raw.split_once('.') else {
        crate::catalog::validate_identifier(raw).map_err(|_| invalid())?;
        return Ok(raw.to_string());
    };
    crate::catalog::validate_identifier(schema).map_err(|_| invalid())?;
    crate::catalog::validate_identifier(rest).map_err(|_| invalid())?;
    if schema.eq_ignore_ascii_case("public") {
        return Ok(rest.to_string());
    }
    if schema.eq_ignore_ascii_case("pg_temp")
        || crate::catalog::namespace::is_builtin_schema_name(schema)
    {
        return Err(SqlSurfaceError::undefined_table(raw));
    }
    Err(SqlSurfaceError::feature_not_supported(
        "schema-qualified or quoted sequence names are not supported",
    ))
}

/// 文字列引数の名前の形だけを検証する（解決・存在確認はしない。式位置の事前検証用）。引用付きは `0A000`、
/// `.` で分けた各部が識別子規則に反するものは `42601`。SCHEMA の解決は実行セッションが行うため、
/// 修飾の種別による拒否（`42P01`・`0A000`）は含めない。
pub(crate) fn check_sequence_name_shape(raw: &str) -> Result<(), SqlSurfaceError> {
    if raw.contains('"') {
        return Err(SqlSurfaceError::feature_not_supported(
            "schema-qualified or quoted sequence names are not supported",
        ));
    }
    let invalid = || SqlSurfaceError::unsupported("invalid sequence name");
    match raw.split_once('.') {
        None => crate::catalog::validate_identifier(raw).map_err(|_| invalid()),
        Some((schema, rest)) => {
            crate::catalog::validate_identifier(schema).map_err(|_| invalid())?;
            crate::catalog::validate_identifier(rest).map_err(|_| invalid())
        }
    }
}

/// 名前引数を relation キーへ（内部キーは再検証だけ、文字列は [`normalize_sequence_name`]）。
pub(crate) fn resolve_arg_name(
    arg: &crate::sql::routine_fold::SequenceArgName,
) -> Result<String, SqlSurfaceError> {
    use crate::sql::routine_fold::SequenceArgName;
    match arg {
        SequenceArgName::Literal(s) => normalize_sequence_name(s),
        SequenceArgName::Key(k) => {
            crate::catalog::validate_relation_key(k)
                .map_err(|_| SqlSurfaceError::unsupported("invalid sequence name"))?;
            Ok(k.clone())
        }
    }
}

/// 事前検証: 名前の解決（不在 `42P01`・他種別 `42809`）→ 権限（`nextval` は USAGE か UPDATE、`currval` は
/// USAGE か SELECT。`42501`）だけを確認する。値の消費・現在値の参照はしない（後続項目の拒否で先行項目の採番を進めない）。
pub(crate) fn check_sequence_access<R: crate::storage::read_source::ReadSource>(
    src: &R,
    session: &SessionState,
    tenant_id: &str,
    func: crate::sql::allowlist::SequenceFunc,
    name: &str,
) -> Result<(), SqlSurfaceError> {
    let map = |c| crate::sql::ddl::map_sequence_error(c, "sequence lookup failed");
    let def = crate::catalog::sequence::resolve_sequence_in_src(src, name).map_err(map)?;
    let needed = match func {
        crate::sql::allowlist::SequenceFunc::Currval => {
            crate::catalog::privilege::PRIV_USAGE | crate::catalog::privilege::PRIV_SELECT
        }
        _ => crate::catalog::privilege::PRIV_USAGE | crate::catalog::privilege::PRIV_UPDATE,
    };
    crate::sql::object_privilege::check_any_of(
        crate::sql::schema_privilege::acl_checked_principal(session),
        needed,
        &|role| {
            crate::catalog::privilege::sequence_privileges_in_txn(src, tenant_id, def.id, &[role])
                .map_err(|e| crate::sql::ddl::map_sequence_error(e, "sequence lookup failed"))
        },
    )
}

/// 式位置の `nextval`（共有 write txn 上）。名前の解決・権限・採番・`currval` 記録は standalone と同じ。
pub(crate) fn nextval_value(
    storage: &Storage,
    write_txn: &redb::WriteTransaction,
    session: &SessionState,
    tenant_id: &str,
    name: &str,
) -> Result<i64, SqlSurfaceError> {
    let poisoned = std::cell::Cell::new(false);
    let (id, value) = crate::catalog::sequence::nextval_in_txn(
        storage.sequence_allocator(),
        write_txn,
        tenant_id,
        name,
        crate::sql::schema_privilege::acl_checked_principal(session),
        admit_fn(session, tenant_id, true, &poisoned),
    )
    .map_err(|e| map_nextval_error(e, poisoned.get()))?;
    record_nextval(session, storage, tenant_id, id, value)?;
    Ok(value)
}

/// 式位置の `currval`（読み取り源 `src` 上。書き込みを要求しない）。解決（不在 `42P01`・他種別 `42809`）→
/// 権限（USAGE か SELECT。`42501`）→ このセッションの現在値（未定義 `55000`）の順。戻りは (値, SEQUENCE の ID)。
pub(crate) fn currval_value<R: crate::storage::read_source::ReadSource>(
    storage: &Storage,
    src: &R,
    session: &SessionState,
    tenant_id: &str,
    name: &str,
) -> Result<(i64, u64), SqlSurfaceError> {
    let map = |c| crate::sql::ddl::map_sequence_error(c, "currval failed");
    let def = crate::catalog::sequence::resolve_sequence_in_src(src, name).map_err(map)?;
    crate::sql::object_privilege::check_any_of(
        crate::sql::schema_privilege::acl_checked_principal(session),
        crate::catalog::privilege::PRIV_USAGE | crate::catalog::privilege::PRIV_SELECT,
        &|role| {
            crate::catalog::privilege::sequence_privileges_in_txn(src, tenant_id, def.id, &[role])
                .map_err(|e| crate::sql::ddl::map_sequence_error(e, "currval failed"))
        },
    )?;
    let value = session
        .sequences_handle()
        .lock()
        .map_err(|_| internal("sequence session state unavailable"))?
        .currval(
            tenant_id,
            def.id,
            storage.sequence_allocator().generation(def.id),
        )
        .ok_or(SqlSurfaceError::SequenceNotYetDefined)?;
    Ok((value, def.id))
}

/// 書き込み済みの共有 write txn 上の `currval`。値の参照は [`currval_value`] と同じで、メモリ上の現在値を
/// 同じ txn へ永続化する（INSERT の `currval` と同じ。値は戻さない）。
pub(crate) fn currval_value_persisting(
    storage: &Storage,
    write_txn: &redb::WriteTransaction,
    session: &SessionState,
    tenant_id: &str,
    name: &str,
) -> Result<i64, SqlSurfaceError> {
    let (value, id) = currval_value(storage, write_txn, session, tenant_id, name)?;
    storage
        .sequence_allocator()
        .persist_current_in_txn(write_txn, tenant_id, id)
        .map_err(|e| match e {
            AllocError::Catalog(c) => crate::sql::ddl::map_sequence_error(c, "currval failed"),
            _ => internal("sequence allocator unavailable"),
        })?;
    Ok(value)
}
