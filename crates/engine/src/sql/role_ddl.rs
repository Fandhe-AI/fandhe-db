//! `CREATE/DROP/ALTER ROLE`・`CREATE USER`・`SET ROLE`・`RESET ROLE` の実行本体（SQL-39・`docs/design/role-privilege-model.md`）。
//!
//! 構造検証済みの文（`sql::allowlist::{ValidatedCreateRole, ValidatedDropRole}`）をロールカタログ
//! （`catalog::role`）への書き込みへ写し、`CatalogError` を SQLSTATE の契約へ写像する。呼び出し元は
//! `core.rs` の `ParsedSql::{CreateRole, DropRole}` 腕で、DDL 権限ゲート（`sql::ddl::
//! require_ddl_permission`。権限なしは対象の有無を問わず `42501`）を通過した後にだけ来る（`ALTER ROLE`
//! も同じ）。`CREATEROLE`／`ADMIN OPTION` による判定は #1966・#1971 の担当で、それまでは DDL 権限
//! ゲートで代替する。
//!
//! - `SET ROLE`: DDL 権限ゲートは通らない。認可は「セッションのロール（`session_role_id`）から `SET`
//!   真のメンバーシップの経路で対象へ到達できるか」だけで決まり（ADR D4）、変えるのは
//!   `SessionState::current_role_id` だけ。ロール未束縛のセッションは、カタログ照会・名前解決より前に
//!   `42501`（ロールの有無を示さない。fail-closed）。`RESET ROLE`・`SET ROLE NONE` は現在のロールを
//!   セッションのロールへ戻す。
//! - パスワード: SCRAM-SHA-256 検証子（`engine::crypto::scram_verifier`）にして保存し、平文は保存も
//!   エラー応答への反映もしない。salt は CSPRNG で作り、乱数源が読めなければロールを作らない。
//! - ログイン名対応表: ロールの作成・削除・改名は `catalog::role` が同じ txn で更新する。`VALID UNTIL`
//!   のリテラルはセッションの TimeZone で UTC マイクロ秒へ解決する（`'infinity'` は期限なし）。
//! - テナント境界（P0）: scope は呼び出し元が渡す検証済みの `tenant_id` だけ。他テナントのロールは
//!   不在と同じ経路・同じ `42704`。エラー文言は固定で内部 ID・tenant_id・依存元・パスワードを含めない。

use redb::ReadableDatabase;

use crate::catalog::role::membership_apply::{MembershipChangeError, NewRoleMemberships};
use crate::catalog::role::{
    resolve_settable_role_in_txn, role_exists_in_txn, DropRolesError, RoleDef, RoleIdMemo,
    SetRoleResolution, ROLE_ALREADY_EXISTS_MESSAGE, ROLE_HAS_DEPENDENTS_MESSAGE,
    ROLE_IN_SESSION_USE_MESSAGE, ROLE_NOT_FOUND_MESSAGE,
};
use crate::catalog::CatalogError;
use crate::crypto::scram_verifier::{
    generate_verifier, GenerateVerifierError, ScramVerifier, SALT_LEN, SCRAM_ITERATIONS,
};
use crate::sql::allowlist::{
    AlterRoleAction, RolePassword, SetRoleTarget, SqlSurfaceError, ValidatedAlterRole,
    ValidatedCreateRole, ValidatedDropRole, ValidatedSetRole,
};
use crate::sql::mode::SessionState;
use crate::storage::read_source::ReadSource;
use crate::storage::Storage;

/// パスワード（平文または検証子文字列）の最大バイト数。超過は `22023`。
const MAX_PASSWORD_BYTES: usize = 1024;

/// 検証子文字列の接頭辞（既にハッシュ済みの形で渡された場合の判別用）。
const VERIFIER_PREFIX: &str = "SCRAM-SHA-256$";

/// `CREATE ROLE`／`CREATE USER` の成功応答（結果を持たない。wire はコマンドタグ `CREATE ROLE` を返す）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CreateRoleOutcome {}

/// `DROP ROLE` の成功応答。`IF EXISTS` で 1 件以上が不在のため skip したかだけを持つ。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DropRoleOutcome {
    pub(crate) skipped: bool,
}

impl DropRoleOutcome {
    /// `IF EXISTS` により対象不在の名前を skip した場合に真。
    pub fn skipped(&self) -> bool {
        self.skipped
    }
}

/// `ALTER ROLE`／`ALTER USER` の成功応答（結果を持たない。wire はコマンドタグ `ALTER ROLE` を返す）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AlterRoleOutcome {}

/// パスワードを保存用の検証子文字列にする。空文字列は「パスワード無し」（空）。
///
/// - `SCRAM-SHA-256$` で始まる文字列は既にハッシュ済みとみなし、構文・反復回数・salt 長が認証側
///   （wire-server の `UserStore`）の要求と一致するときだけそのまま保存する。満たさなければ平文として
///   扱わず `22023`
/// - `md5` + 16 進 32 桁は `0A000`（MD5 認証は持たない）
/// - それ以外は平文として CSPRNG の salt で検証子を生成する（印字可能 ASCII 以外は `22023`）
///
/// どのエラーにもパスワードの内容・長さを含めない。
fn build_verifier(password: Option<&RolePassword>) -> Result<Vec<u8>, SqlSurfaceError> {
    let Some(pw) = password else {
        return Ok(Vec::new());
    };
    let bytes = pw.as_bytes();
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    if bytes.len() > MAX_PASSWORD_BYTES {
        return Err(SqlSurfaceError::InvalidParameterValue {
            detail: "invalid password",
        });
    }
    if bytes.starts_with(VERIFIER_PREFIX.as_bytes()) {
        let parsed = std::str::from_utf8(bytes)
            .ok()
            .and_then(|s| ScramVerifier::parse(s).ok())
            .filter(|v| v.iterations == SCRAM_ITERATIONS && v.salt.len() == SALT_LEN)
            .ok_or(SqlSurfaceError::InvalidParameterValue {
                detail: "invalid password verifier",
            })?;
        return Ok(parsed.to_verifier_string().into_bytes());
    }
    let md5_hex = bytes.strip_prefix(b"md5").filter(|h| h.len() == 32);
    if md5_hex.is_some_and(|h| h.iter().all(u8::is_ascii_hexdigit)) {
        return Err(SqlSurfaceError::feature_not_supported(
            "MD5 password verifiers are not supported",
        ));
    }
    let salt =
        crate::crypto::random::read_urandom(SALT_LEN).map_err(|_| SqlSurfaceError::Internal {
            detail: "password hashing failed".to_string(),
        })?;
    let verifier = generate_verifier(bytes, &salt, SCRAM_ITERATIONS).map_err(|e| match e {
        GenerateVerifierError::NonPrintableAsciiPassword => {
            SqlSurfaceError::InvalidParameterValue {
                detail: "invalid password",
            }
        }
        GenerateVerifierError::InvalidSaltLength => SqlSurfaceError::Internal {
            detail: "password hashing failed".to_string(),
        },
    })?;
    Ok(verifier.to_verifier_string().into_bytes())
}

/// `VALID UNTIL` のリテラルを UTC マイクロ秒へ解決する。`'infinity'`（大小無視）は `None`（期限なし）。
/// 解析できない値は `22007`／`22008`／`22023`（文言に値を含めない。Issue #2233）。
fn resolve_valid_until(
    literal: &str,
    session: &SessionState,
) -> Result<Option<i64>, SqlSurfaceError> {
    use crate::datetime::{DateTimeLiteralError, TimestampTzLiteralError};
    if literal.trim().eq_ignore_ascii_case("infinity") {
        return Ok(None);
    }
    // 日付だけの書式（`'2030-01-01'`）は PostgreSQL と同じくセッション TimeZone の当日 0 時として扱う。
    if let Ok(days) = crate::datetime::parse_date(literal.trim()) {
        let naive = i64::from(days).saturating_mul(crate::datetime::MICROS_PER_DAY);
        return session
            .time_zone()
            .local_to_utc_micros(naive)
            .filter(|m| crate::datetime::validate_timestamptz_micros(*m))
            .map(Some)
            .ok_or_else(|| {
                SqlSurfaceError::datetime_field_overflow("VALID UNTIL value is out of range")
            });
    }
    match crate::datetime::parse_timestamptz(literal.trim(), session.time_zone()) {
        Ok(micros) => Ok(Some(micros)),
        Err(TimestampTzLiteralError::Literal(DateTimeLiteralError::Format(_))) => Err(
            SqlSurfaceError::invalid_datetime_format("invalid VALID UNTIL value"),
        ),
        Err(TimestampTzLiteralError::Literal(DateTimeLiteralError::Overflow(_))) => Err(
            SqlSurfaceError::datetime_field_overflow("VALID UNTIL value is out of range"),
        ),
        Err(TimestampTzLiteralError::UnknownTimeZone) => {
            Err(SqlSurfaceError::InvalidParameterValue {
                detail: "time zone not recognized",
            })
        }
    }
}

/// `CREATE ROLE`／`CREATE USER` を実行する（権限・明示 Tx のゲートは呼び出し元で通過済み）。
pub(crate) fn execute_create_role(
    storage: &Storage,
    tenant_id: &str,
    session: &SessionState,
    stmt: &ValidatedCreateRole,
) -> Result<CreateRoleOutcome, SqlSurfaceError> {
    execute_create_role_in(storage, None, tenant_id, session, stmt)
}

/// [`execute_create_role`] の書き込み先を選べる版（`target` が `Some` なら明示 Tx の共有 write txn の上で
/// 実行し commit しない。ログイン名の対応表も同じ txn に入る。SQL-80・Issue #3316）。
pub(crate) fn execute_create_role_in(
    storage: &Storage,
    target: Option<&redb::WriteTransaction>,
    tenant_id: &str,
    session: &SessionState,
    stmt: &ValidatedCreateRole,
) -> Result<CreateRoleOutcome, SqlSurfaceError> {
    let scram_verifier = build_verifier(stmt.password.as_ref())?;
    let valid_until = match &stmt.valid_until_literal {
        Some(lit) => resolve_valid_until(lit, session)?,
        None => None,
    };
    let def = RoleDef {
        id: 0,
        name: stmt.name.clone(),
        attributes: stmt.attributes,
        connection_limit: stmt.connection_limit.unwrap_or(-1),
        valid_until,
        scram_verifier,
        legacy_phc: Vec::new(),
    };
    let has_memberships =
        !(stmt.in_roles.is_empty() && stmt.member_roles.is_empty() && stmt.admin_roles.is_empty());
    if !has_memberships {
        storage
            .create_role_in(target, tenant_id, &def)
            .map_err(|e| map_role_error(e, &stmt.name))?;
        return Ok(CreateRoleOutcome {});
    }
    // Issue #2232: メンバーシップ句はロール作成と同じ txn で付与する。付与者は現在ロールなので、未束縛は
    // 対象の有無を問わず `42501`（`GRANT` と同じ fail-closed）。
    let actor_id = crate::sql::grant_ddl::require_grant_principal(session)?;
    let m = NewRoleMemberships {
        actor_id,
        owner_equivalent: session.operator_privilege_active(),
        in_roles: &stmt.in_roles,
        member_roles: &stmt.member_roles,
        admin_roles: &stmt.admin_roles,
    };
    storage
        .create_role_with_memberships_in(target, tenant_id, &def, &m)
        .map_err(|e| match e {
            MembershipChangeError::Catalog(c) => map_role_error(c, &stmt.name),
            other => crate::sql::grant_ddl::map_membership_error(other),
        })?;
    Ok(CreateRoleOutcome {})
}

/// `DROP ROLE` を実行する。全件を 1 つの write txn で処理し、途中で失敗したら全件取り消す。
/// `session` の現在ロール・セッションロールが対象に含まれれば `55006` で何も削除しない。
pub(crate) fn execute_drop_role(
    storage: &Storage,
    tenant_id: &str,
    session: &SessionState,
    stmt: &ValidatedDropRole,
) -> Result<DropRoleOutcome, SqlSurfaceError> {
    execute_drop_role_in(storage, None, tenant_id, session, stmt).map(|(outcome, _)| outcome)
}

/// [`execute_drop_role`] の書き込み先を選べる版（`target` の扱いは [`execute_create_role_in`] と同じ）。
pub(crate) fn execute_drop_role_in(
    storage: &Storage,
    target: Option<&redb::WriteTransaction>,
    tenant_id: &str,
    session: &SessionState,
    stmt: &ValidatedDropRole,
) -> Result<(DropRoleOutcome, bool), SqlSurfaceError> {
    let dropped = storage.drop_roles_in(
        target,
        tenant_id,
        &stmt.names,
        stmt.if_exists,
        session.current_role_id(),
        session.session_role_id(),
    );
    match dropped {
        // 第 2 要素は 1 件以上を実際に削除したか（明示 Tx が no-op の guard 印を巻き戻す判定に使う）。
        Ok(removed) => Ok((
            DropRoleOutcome {
                skipped: removed < stmt.names.len(),
            },
            removed > 0,
        )),
        Err(DropRolesError::NotFound(name)) => Err(SqlSurfaceError::UndefinedRole { name }),
        Err(DropRolesError::HasDependents(name)) => {
            Err(SqlSurfaceError::RoleHasDependents { name })
        }
        Err(DropRolesError::CurrentRole) => Err(SqlSurfaceError::RoleInUse {
            detail: "current user cannot be dropped",
        }),
        Err(DropRolesError::SessionRole) => Err(SqlSurfaceError::RoleInUse {
            detail: "session user cannot be dropped",
        }),
        Err(DropRolesError::Catalog(e)) => Err(map_role_error(
            e,
            stmt.names.first().map(String::as_str).unwrap_or_default(),
        )),
    }
}

/// `ALTER ROLE`／`ALTER USER` を実行する（DDL 権限・明示 Tx のゲートは呼び出し元で通過済み。Issue #1963）。
///
/// - オプション変更: 指定した属性・パスワードだけを書き換える（`PASSWORD NULL` は検証子を空にする。
///   `legacy_phc` は空にする〔旧パスワードを無効にする。Issue #2238〕。`VALID UNTIL`・`CONNECTION LIMIT` は指定時だけ書き換える）。指定が空なら存在の確認だけをする
/// - `RENAME TO`: 格納キーだけを移す。対象がセッションのロール・現在のロールなら `0A000`
///   （PostgreSQL と同じ）。新名の重複は `42710`
///
/// 他テナントにだけ在るロールは不在と同じ `42704`。
pub(crate) fn execute_alter_role(
    storage: &Storage,
    tenant_id: &str,
    session: &SessionState,
    stmt: &ValidatedAlterRole,
) -> Result<AlterRoleOutcome, SqlSurfaceError> {
    execute_alter_role_in(storage, None, tenant_id, session, stmt).map(|(outcome, _)| outcome)
}

/// [`execute_alter_role`] の書き込み先を選べる版（`target` の扱いは [`execute_create_role_in`] と同じ）。
pub(crate) fn execute_alter_role_in(
    storage: &Storage,
    target: Option<&redb::WriteTransaction>,
    tenant_id: &str,
    session: &SessionState,
    stmt: &ValidatedAlterRole,
) -> Result<(AlterRoleOutcome, bool), SqlSurfaceError> {
    // 第 2 要素は何かを書き込んだか（指定なしの存在確認だけなら偽。明示 Tx が guard 印を巻き戻す判定に使う）。
    match &stmt.action {
        AlterRoleAction::Options(patch) => {
            let new_verifier = match &patch.password {
                Some(pw) => Some(build_verifier(pw.as_ref())?),
                None => None,
            };
            let new_valid_until = match &patch.valid_until_literal {
                Some(lit) => Some(resolve_valid_until(lit, session)?),
                None => None,
            };
            if new_verifier.is_none()
                && new_valid_until.is_none()
                && patch.connection_limit.is_none()
                && patch.login.is_none()
                && patch.inherit.is_none()
                && patch.createrole.is_none()
                && patch.createdb.is_none()
            {
                // 指定なしは存在の確認だけ（書き込まない）。
                // 明示 Tx（`target` が `Some`）では、同じ Tx で作った・改名したロールを見るため write txn で引く。
                let found = match target {
                    Some(write_txn) => {
                        crate::catalog::role::get_role_in_txn(write_txn, tenant_id, &stmt.name)
                    }
                    None => storage.get_role(tenant_id, &stmt.name),
                };
                return match found {
                    Ok(Some(_)) => Ok((AlterRoleOutcome {}, false)),
                    Ok(None) => Err(SqlSurfaceError::UndefinedRole {
                        name: stmt.name.clone(),
                    }),
                    Err(e) => Err(map_role_error(e, &stmt.name)),
                };
            }
            storage
                .alter_role_in(target, tenant_id, &stmt.name, |def| {
                    if let Some(v) = patch.login {
                        def.attributes.login = v;
                    }
                    if let Some(v) = patch.inherit {
                        def.attributes.inherit = v;
                    }
                    if let Some(v) = patch.createrole {
                        def.attributes.createrole = v;
                    }
                    if let Some(v) = patch.createdb {
                        def.attributes.createdb = v;
                    }
                    if let Some(v) = new_verifier {
                        def.scram_verifier = v;
                        // パスワードを変えたら旧形式ハッシュ（ブートストラップで取り込んだ値）も無効にする。
                        // 残すと旧パスワードが cleartext 認証で通り続ける（`PASSWORD NULL` も同じ。Issue #2238）。
                        def.legacy_phc.clear();
                    }
                    if let Some(v) = new_valid_until {
                        def.valid_until = v;
                    }
                    if let Some(v) = patch.connection_limit {
                        def.connection_limit = v;
                    }
                })
                .map_err(|e| map_role_error(e, &stmt.name))?;
            Ok((AlterRoleOutcome {}, true))
        }
        AlterRoleAction::Rename { new_name } => {
            let protected: Vec<u64> = [session.session_role_id(), session.current_role_id()]
                .into_iter()
                .flatten()
                .collect();
            match storage.rename_role_in(target, tenant_id, &stmt.name, new_name, &protected) {
                Ok(()) => Ok((AlterRoleOutcome {}, true)),
                Err(CatalogError::Invalid(m)) if m == ROLE_ALREADY_EXISTS_MESSAGE => {
                    Err(SqlSurfaceError::DuplicateRole {
                        name: new_name.clone(),
                    })
                }
                Err(e) => Err(map_role_error(e, &stmt.name)),
            }
        }
    }
}

/// `SET [SESSION] ROLE`／`RESET ROLE` を実行する（Issue #1963）。判定順は未束縛 `42501`（照会より前）→
/// 自テナントのカタログで名前解決（不在・他テナントのみは同じ `42704`）→ 認可（`42501`）→ 代入。
/// 失敗した `SET ROLE` はセッションを変えない。`SessionState` を書き換えるのは認可後の 1 か所だけ。
///
/// `writer` はロールの定義を変えた明示 Tx の write txn（`SessionTransaction::role_catalog_writer`）。`Some` なら
/// 同じ Tx の作成・改名・削除・付与・剥奪の結果で判定し、`None` は確定済みを引く。
/// 名前を引く前にセッションロールの実在を確かめ、無ければ名前の有無に依らず `42501`。
pub(crate) fn execute_set_role(
    storage: &Storage,
    writer: Option<&redb::WriteTransaction>,
    tenant_id: &str,
    session: &mut SessionState,
    stmt: &ValidatedSetRole,
) -> Result<(), SqlSurfaceError> {
    match &stmt.target {
        SetRoleTarget::None => {
            session.reset_current_role();
            Ok(())
        }
        SetRoleTarget::Role(name) => {
            let Some(session_role) = session.session_role_id() else {
                return Err(SqlSurfaceError::InsufficientPrivilege);
            };
            // 実在の確認と名前の解決は、1 つの読み取り元で行う。
            let hint = session.session_user();
            let memo = storage.role_id_memo();
            let resolution = match writer {
                Some(write_txn) => {
                    resolve_for_session_role(write_txn, tenant_id, session_role, hint, name, memo)
                }
                None => {
                    let src = storage
                        .db()
                        .begin_read()
                        .map_err(|_| SqlSurfaceError::Internal {
                            detail: "could not verify the current role".to_string(),
                        })?;
                    resolve_for_session_role(&src, tenant_id, session_role, hint, name, memo)
                }
            };
            let Some(resolution) = resolution.map_err(|e| map_role_error(e, name))? else {
                return Err(SqlSurfaceError::InsufficientPrivilege);
            };
            match resolution {
                SetRoleResolution::NotFound => {
                    Err(SqlSurfaceError::UndefinedRole { name: name.clone() })
                }
                SetRoleResolution::Denied => Err(SqlSurfaceError::InsufficientPrivilege),
                SetRoleResolution::Allowed(id) => {
                    session.set_current_role(id, name);
                    Ok(())
                }
            }
        }
    }
}

/// `SET ROLE` の名前解決。セッションロールが `src` に無ければ、名前を引かず `None`。
fn resolve_for_session_role<R: ReadSource>(
    src: &R,
    tenant: &str,
    session_role: u64,
    session_role_hint: Option<&str>,
    name: &str,
    memo: &RoleIdMemo,
) -> Result<Option<SetRoleResolution>, CatalogError> {
    if !role_exists_in_txn(src, tenant, session_role, session_role_hint, Some(memo))? {
        return Ok(None);
    }
    resolve_settable_role_in_txn(src, tenant, session_role, name).map(Some)
}

/// ロールカタログの失敗を SQL 表層の契約へ写像する（同名の既存 `42710`・ロール不在 `42704`・使用中の改名 `0A000`・依存あり
/// `2BP01`・件数上限 `54000`・形状不正 `22000`・ロック timeout `55P03`・その他 `XX000`）。文言は固定で、
/// 内部 ID・tenant_id・依存元・パスワードを含めない。`role_name` は利用者自身が書いた名前。
pub(crate) fn map_role_error(e: CatalogError, role_name: &str) -> SqlSurfaceError {
    match e {
        CatalogError::Invalid(m) if m == ROLE_ALREADY_EXISTS_MESSAGE => {
            SqlSurfaceError::DuplicateRole {
                name: role_name.to_string(),
            }
        }
        CatalogError::Invalid(m) if m == ROLE_HAS_DEPENDENTS_MESSAGE => {
            SqlSurfaceError::RoleHasDependents {
                name: role_name.to_string(),
            }
        }
        CatalogError::Invalid(m) if m == ROLE_NOT_FOUND_MESSAGE => SqlSurfaceError::UndefinedRole {
            name: role_name.to_string(),
        },
        CatalogError::Invalid(m) if m == ROLE_IN_SESSION_USE_MESSAGE => {
            SqlSurfaceError::feature_not_supported("a role in use by the session cannot be renamed")
        }
        CatalogError::Invalid(_) => SqlSurfaceError::invalid_input("invalid role definition"),
        CatalogError::ViewLimitExceeded(_) => SqlSurfaceError::payload_too_large("too many roles"),
        CatalogError::WriteLockTimeout => crate::interrupt::lock_wait_error(),
        _ => SqlSurfaceError::Internal {
            detail: "role catalog operation failed".to_string(),
        },
    }
}

#[cfg(test)]
mod tests;
