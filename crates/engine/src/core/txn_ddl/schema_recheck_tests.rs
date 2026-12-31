//! SCHEMA 配下の DDL の再判定（`EngineCore::recheck_schema_target_in_write_txn`。Issue #3725・SQL-80 のポインタ。
//! 設計記録: `docs/design/explicit-transaction.md`「#3725 の実装記録」）の単体テスト。
//!
//! 結合テストでは、DDL 権限のあるセッションは所有者相当で SCHEMA の ACL を引かないため、「同じ Tx の REVOKE の後に
//! 古い権限で通らない」ことを SQL 経由では観測できない。ここでは束縛ロールを持ち所有者相当でないセッションと、
//! REVOKE・GRANT を積んだ共有 write txn を共通関数へ直接渡して固定する。

use super::SchemaTargetRecheck;
use crate::catalog::role::{RoleAttributes, RoleDef};
use crate::core::EngineCore;
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::mode::SessionState;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

fn ctx() -> PolicyContext {
    PolicyContext::with_visibilities("t1", [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn mk_role(core: &EngineCore, name: &str) -> u64 {
    core.storage
        .create_role(
            "t1",
            &RoleDef {
                id: 0,
                name: name.to_string(),
                attributes: RoleAttributes::default(),
                connection_limit: -1,
                valid_until: None,
                scram_verifier: Vec::new(),
                legacy_phc: Vec::new(),
            },
        )
        .expect("role")
}

fn bound(id: u64, owner: bool) -> SessionState {
    let mut s = SessionState::default();
    s.bind_role_ids(id, id);
    if owner {
        s.allow_ddl();
    }
    s
}

/// 所有者相当（SCHEMA `s` を作る）と非所有者 `alice` を用意し、所有者・`alice` のセッションと SCHEMA の ID を返す。
fn fixture(tag: &str) -> (EngineCore, CleanupGuard, SessionState, SessionState, u64) {
    let path = unique_db_path(tag);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let owner = mk_role(&core, "owner_r");
    let alice = mk_role(&core, "alice");
    let mut o = bound(owner, true);
    core.execute_sql_in_session(&ctx(), &mut o, "CREATE SCHEMA s")
        .expect("create schema");
    let id = core
        .storage
        .schema_id("t1", "s")
        .expect("id")
        .expect("some");
    (core, guard, o, bound(alice, false), id)
}

fn not_found(_: crate::catalog::CatalogError) -> crate::sql::allowlist::SqlSurfaceError {
    crate::sql::allowlist::SqlSurfaceError::UndefinedObject {
        name: "missing".to_string(),
    }
}

fn usage_only() -> SchemaTargetRecheck {
    SchemaTargetRecheck {
        require_create: false,
        missing: not_found,
    }
}

fn usage_and_create() -> SchemaTargetRecheck {
    SchemaTargetRecheck {
        require_create: true,
        missing: not_found,
    }
}

fn exec<'e>(
    core: &'e EngineCore,
    s: &mut SessionState,
    txn: &mut crate::sql::transaction::SessionTransaction<'e>,
    sql: &str,
) {
    core.execute_sql_in_txn(&ctx(), s, txn, sql)
        .unwrap_or_else(|e| panic!("{sql}: {} {e}", e.wire_code()));
}

fn recheck(
    core: &EngineCore,
    session: &SessionState,
    txn: &crate::sql::transaction::SessionTransaction<'_>,
    key: &str,
    req: SchemaTargetRecheck,
) -> Result<(), &'static str> {
    let w = txn.write_txn().expect("writer");
    core.recheck_schema_target_in_write_txn(&ctx(), session, w, key, req)
        .map_err(|e| e.wire_code())
}

/// 確定済みでは USAGE が有るが、同じ Tx の REVOKE の後は古い権限で通らない（`42501`）。
#[test]
fn revoke_in_the_same_transaction_is_honored() {
    let (core, _g, mut o, a, id) = fixture("recheck-revoke");
    core.execute_sql_in_session(&ctx(), &mut o, "GRANT USAGE ON SCHEMA s TO alice")
        .expect("grant");
    let key = format!("#{id}.i");
    let mut txn = core.new_session_transaction();
    exec(&core, &mut o, &mut txn, "BEGIN");
    exec(
        &core,
        &mut o,
        &mut txn,
        "REVOKE USAGE ON SCHEMA s FROM alice",
    );
    assert_eq!(recheck(&core, &a, &txn, &key, usage_only()), Err("42501"));
}

/// 確定済みでは USAGE が無いが、同じ Tx の GRANT の後は通る。
#[test]
fn grant_in_the_same_transaction_is_honored() {
    let (core, _g, mut o, a, id) = fixture("recheck-grant");
    let key = format!("#{id}.i");
    let mut txn = core.new_session_transaction();
    exec(&core, &mut o, &mut txn, "BEGIN");
    exec(&core, &mut o, &mut txn, "GRANT USAGE ON SCHEMA s TO alice");
    assert_eq!(recheck(&core, &a, &txn, &key, usage_only()), Ok(()));
}

/// 索引 DDL（USAGE のみ）は CREATE の欠如で落ちず、作成系（USAGE と CREATE）は落ちる。
#[test]
fn create_bit_is_required_only_when_asked() {
    let (core, _g, mut o, a, id) = fixture("recheck-bits");
    let key = format!("#{id}.i");
    let mut txn = core.new_session_transaction();
    exec(&core, &mut o, &mut txn, "BEGIN");
    exec(&core, &mut o, &mut txn, "GRANT USAGE ON SCHEMA s TO alice");
    assert_eq!(recheck(&core, &a, &txn, &key, usage_only()), Ok(()));
    assert_eq!(
        recheck(&core, &a, &txn, &key, usage_and_create()),
        Err("42501")
    );
    exec(&core, &mut o, &mut txn, "GRANT CREATE ON SCHEMA s TO alice");
    assert_eq!(recheck(&core, &a, &txn, &key, usage_and_create()), Ok(()));
}

/// SCHEMA を同じ Tx で消した後は、権限の判定より前に不在の写像で返る（権限の有無が存在オラクルにならない）。
#[test]
fn dropped_schema_is_mapped_before_the_privilege_check() {
    let (core, _g, mut o, a, id) = fixture("recheck-dropped");
    let key = format!("#{id}.i");
    let mut txn = core.new_session_transaction();
    exec(&core, &mut o, &mut txn, "BEGIN");
    exec(&core, &mut o, &mut txn, "DROP SCHEMA s");
    assert_eq!(recheck(&core, &a, &txn, &key, usage_only()), Err("42704"));
}

/// 内部キーでない名前は fail-closed（内部エラー）。
#[test]
fn non_schema_key_is_an_internal_error() {
    let (core, _g, mut o, a, _id) = fixture("recheck-badkey");
    let mut txn = core.new_session_transaction();
    exec(&core, &mut o, &mut txn, "BEGIN");
    exec(&core, &mut o, &mut txn, "GRANT USAGE ON SCHEMA s TO alice");
    assert_eq!(
        recheck(&core, &a, &txn, "plain", usage_only()),
        Err("XX000")
    );
}

/// txn の `DROP INDEX` の SCHEMA 生存確認の写像は、不在（`TableNotFound`）だけを `42704` 側（`UndefinedObject`）にし、
/// カタログ読み取り失敗等は不在扱いにしない（`IF EXISTS` が成功扱いにならない。Issue #3725）。
// intentional: docs/design/rejection-pin-annotation.md
#[test]
fn drop_index_recheck_maps_only_missing_schema_to_undefined_object() {
    use crate::catalog::CatalogError;
    use crate::sql::allowlist::SqlSurfaceError;
    let map = super::map_drop_index_schema_recheck_error;
    assert!(matches!(
        map(CatalogError::TableNotFound("#1.i".to_string())),
        SqlSurfaceError::UndefinedObject { .. }
    ));
    assert!(matches!(
        map(CatalogError::Invalid("x".to_string())),
        SqlSurfaceError::UnsupportedSyntax { .. }
    ));
    assert!(matches!(
        map(CatalogError::WriteLockTimeout),
        e if !matches!(e, SqlSurfaceError::UndefinedObject { .. })
    ));
}

/// txn の `DROP TABLE` の SCHEMA 生存確認の写像は、不在（`TableNotFound`）だけを不在として返し、中断は `57014`、
/// それ以外（カタログの不正・ロック待ち超過）は不在扱いにしない（`IF EXISTS` が成功扱いにならない。Issue #3746）。
// intentional: docs/design/rejection-pin-annotation.md
#[test]
fn drop_table_recheck_maps_only_missing_schema_to_undefined_object() {
    use crate::catalog::CatalogError;
    use crate::sql::allowlist::SqlSurfaceError;
    let map = super::map_drop_table_schema_recheck_error;
    assert!(matches!(
        map(CatalogError::TableNotFound("#1.t".to_string())),
        SqlSurfaceError::UndefinedObject { .. }
    ));
    assert!(matches!(
        map(CatalogError::Interrupted(
            crate::interrupt::InterruptReason::StatementTimeout
        )),
        SqlSurfaceError::QueryCanceled { .. }
    ));
    assert!(matches!(
        map(CatalogError::Invalid("x".to_string())),
        SqlSurfaceError::UnsupportedSyntax { .. }
    ));
    assert!(matches!(
        map(CatalogError::WriteLockTimeout),
        e if !matches!(e, SqlSurfaceError::UndefinedObject { .. })
    ));
}

/// `CREATE VIEW`・`DROP VIEW`（SCHEMA 配下）の SCHEMA 生存確認の写像は、不在だけを番兵（`UndefinedObject`）にし、
/// 中断は `57014`、それ以外は不在扱いにしない（Issue #4020）。
// intentional: docs/design/rejection-pin-annotation.md
#[test]
fn view_recheck_maps_only_missing_schema_to_undefined_object() {
    use crate::catalog::CatalogError;
    use crate::sql::allowlist::SqlSurfaceError;
    let maps: [fn(CatalogError) -> SqlSurfaceError; 2] = [
        super::map_drop_view_schema_recheck_error,
        super::map_view_body_schema_recheck_error,
    ];
    for map in maps {
        assert!(matches!(
            map(CatalogError::TableNotFound("#1.v".to_string())),
            SqlSurfaceError::UndefinedObject { .. }
        ));
        assert!(matches!(
            map(CatalogError::Interrupted(
                crate::interrupt::InterruptReason::StatementTimeout
            )),
            SqlSurfaceError::QueryCanceled { .. }
        ));
        assert!(matches!(
            map(CatalogError::WriteLockTimeout),
            e if !matches!(e, SqlSurfaceError::UndefinedObject { .. })
        ));
    }
}

/// `DROP TABLE` の対象から SCHEMA 配下のキーだけを、異なる `schema_id` ごとに記述順で 1 つ取り出す（public・重複を除く。
/// Issue #3746）。
#[test]
fn drop_target_schema_keys_dedups_per_schema_in_order() {
    let names: Vec<String> = ["#7.a", "plain", "#3.b", "#7.c", "#3.b"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    assert_eq!(
        super::drop_target_schema_keys(&names),
        vec![(7, "#7.a"), (3, "#3.b")]
    );
    assert!(super::drop_target_schema_keys(&["plain".to_string()]).is_empty());
}

/// `ALTER TABLE`（SCHEMA 配下）の SCHEMA 生存確認の失敗の写像（Issue #3747）。不在だけが番兵になり、
/// 列の不在などは番兵にしない（fail-closed）。中断の `57014` は結合テストが固定する。
#[test]
fn alter_table_recheck_error_mapping() {
    use crate::catalog::CatalogError;
    use crate::sql::allowlist::SqlSurfaceError;
    assert!(matches!(
        super::map_alter_table_schema_recheck_error(CatalogError::TableNotFound("x".into())),
        SqlSurfaceError::UndefinedObject { .. }
    ));
    assert!(!matches!(
        super::map_alter_table_schema_recheck_error(CatalogError::ColumnNotFound("x".into())),
        SqlSurfaceError::UndefinedObject { .. }
    ));
}

/// `DROP SEQUENCE`（SCHEMA 配下）の写像は不在だけを番兵にし、`CREATE SEQUENCE` の写像は本体と同じ `42P01` にする。
// intentional: docs/design/rejection-pin-annotation.md
#[test]
fn sequence_recheck_error_mapping() {
    use crate::catalog::CatalogError;
    use crate::sql::allowlist::SqlSurfaceError;
    let timeout = || CatalogError::Interrupted(crate::interrupt::InterruptReason::StatementTimeout);
    let drop = super::map_drop_sequence_schema_recheck_error;
    assert!(matches!(
        drop(CatalogError::TableNotFound("#1.q".to_string())),
        SqlSurfaceError::UndefinedObject { .. }
    ));
    assert!(matches!(
        drop(timeout()),
        SqlSurfaceError::QueryCanceled { .. }
    ));
    assert!(!matches!(
        drop(CatalogError::WriteLockTimeout),
        SqlSurfaceError::UndefinedObject { .. }
    ));
    let create = super::map_create_sequence_schema_recheck_error;
    assert_eq!(
        create(CatalogError::TableNotFound("#1.q".to_string())).wire_code(),
        "42P01"
    );
    assert_eq!(create(timeout()).wire_code(), "57014");
}

/// 採番列（SERIAL・IDENTITY）を足す `ALTER TABLE` だけが、暗黙 SEQUENCE の作成先として CREATE を要求する（Issue #4027）。
/// 同じ Tx の REVOKE・GRANT は write txn 上で反映される。
#[test]
fn alter_table_requires_create_only_when_adding_sequence_columns() {
    let (core, _g, mut o, a, id) = fixture("recheck-alter-create");
    let key = format!("#{id}.t");
    let parse = |sql: &str| {
        let tokens = crate::sql::lexer::tokenize(sql).expect("tokenize");
        crate::sql::allowlist::validate_alter_table_tokens(&tokens).expect("validate")
    };
    let run = |txn: &crate::sql::transaction::SessionTransaction<'_>, sql: &str| {
        let w = txn.write_txn().expect("writer");
        core.recheck_alter_table_schemas_in_write_txn(&ctx(), &a, w, &key, &parse(sql))
            .map_err(|e| e.wire_code())
    };
    let mut txn = core.new_session_transaction();
    exec(&core, &mut o, &mut txn, "BEGIN");
    exec(&core, &mut o, &mut txn, "GRANT USAGE ON SCHEMA s TO alice");
    let plain = "ALTER TABLE t ADD COLUMN c TEXT";
    let serial = [
        "ALTER TABLE t ADD COLUMN n SERIAL",
        "ALTER TABLE t ADD COLUMN n INTEGER GENERATED ALWAYS AS IDENTITY",
        "ALTER TABLE t ADD COLUMN k INTEGER, ADD COLUMN n BIGSERIAL",
    ];
    assert_eq!(run(&txn, plain), Ok(()));
    for sql in serial {
        assert_eq!(run(&txn, sql), Err("42501"), "{sql}");
    }
    exec(&core, &mut o, &mut txn, "GRANT CREATE ON SCHEMA s TO alice");
    for sql in serial {
        assert_eq!(run(&txn, sql), Ok(()), "{sql}");
    }
    exec(
        &core,
        &mut o,
        &mut txn,
        "REVOKE CREATE ON SCHEMA s FROM alice",
    );
    assert_eq!(run(&txn, serial[0]), Err("42501"));
    assert_eq!(run(&txn, plain), Ok(()));
}

/// `DROP TYPE`（SCHEMA 配下）の写像は不在だけを番兵にし、中断は `57014` にする。
// intentional: docs/design/rejection-pin-annotation.md
#[test]
fn drop_type_recheck_error_mapping() {
    use crate::catalog::CatalogError;
    use crate::sql::allowlist::SqlSurfaceError;
    let map = super::map_drop_type_schema_recheck_error;
    assert!(matches!(
        map(CatalogError::TableNotFound("#1.m".to_string())),
        SqlSurfaceError::UndefinedObject { .. }
    ));
    let timeout = CatalogError::Interrupted(crate::interrupt::InterruptReason::StatementTimeout);
    assert_eq!(map(timeout).wire_code(), "57014");
    assert!(!matches!(
        map(CatalogError::WriteLockTimeout),
        SqlSurfaceError::UndefinedObject { .. }
    ));
}

/// SET SCHEMA の移動先は CREATE だけで通り（USAGE 不要）、CREATE が無ければ `42501`（autocommit と同じ契約）。
#[test]
fn set_schema_target_requires_create_but_not_usage() {
    let (core, _g, mut o, a, id) = fixture("recheck-set-schema");
    let key = format!("#{id}.t");
    let mut txn = core.new_session_transaction();
    exec(&core, &mut o, &mut txn, "BEGIN");
    let check = |txn: &crate::sql::transaction::SessionTransaction<'_>| {
        let w = txn.write_txn().expect("writer");
        core.recheck_set_schema_target_in_write_txn(&ctx(), &a, w, &key, id)
            .map_err(|e| e.wire_code())
    };
    exec(&core, &mut o, &mut txn, "GRANT USAGE ON SCHEMA s TO alice");
    assert_eq!(check(&txn), Err("42501"));
    exec(
        &core,
        &mut o,
        &mut txn,
        "REVOKE USAGE ON SCHEMA s FROM alice",
    );
    exec(&core, &mut o, &mut txn, "GRANT CREATE ON SCHEMA s TO alice");
    assert_eq!(check(&txn), Ok(()));
}

/// `DROP TABLE`（SCHEMA 配下）の包みは USAGE のみを要求し、同じ Tx の REVOKE の後は古い権限で通らない（`42501`）。
/// GRANT の後は通る（Issue #4029。SQL 経由では観測できない主体の構成をここで固定する）。
#[test]
fn drop_table_wrapper_honors_revoke_and_grant_in_the_same_transaction() {
    let (core, _g, mut o, a, id) = fixture("recheck-drop-table");
    let stmt = crate::sql::allowlist::ValidatedDropTable {
        table_names: vec![format!("#{id}.t")],
        if_exists: false,
        behavior: crate::catalog::DropBehavior::Restrict,
        public_qualified: Vec::new(),
    };
    let run = |txn: &crate::sql::transaction::SessionTransaction<'_>| {
        let w = txn.write_txn().expect("writer");
        core.recheck_drop_table_schemas_in_write_txn(&ctx(), &a, w, &stmt)
            .map_err(|e| e.wire_code())
    };
    let mut txn = core.new_session_transaction();
    exec(&core, &mut o, &mut txn, "BEGIN");
    exec(&core, &mut o, &mut txn, "GRANT USAGE ON SCHEMA s TO alice");
    assert_eq!(run(&txn), Ok(()));
    exec(
        &core,
        &mut o,
        &mut txn,
        "REVOKE USAGE ON SCHEMA s FROM alice",
    );
    assert_eq!(run(&txn), Err("42501"));
    exec(&core, &mut o, &mut txn, "GRANT USAGE ON SCHEMA s TO alice");
    assert_eq!(run(&txn), Ok(()));
}

/// `ALTER TABLE`（SCHEMA 配下）の包みは、採番列を足さない形（素の列追加）でも USAGE を要求し、同じ Tx の REVOKE の後は
/// 古い権限で通らない（`42501`）。CREATE は要求しない（Issue #4029）。
#[test]
fn alter_table_wrapper_honors_revoke_of_usage_for_plain_forms() {
    let (core, _g, mut o, a, id) = fixture("recheck-alter-usage");
    let key = format!("#{id}.t");
    let tokens = crate::sql::lexer::tokenize("ALTER TABLE t ADD COLUMN c TEXT").expect("tokenize");
    let stmt = crate::sql::allowlist::validate_alter_table_tokens(&tokens).expect("validate");
    let run = |txn: &crate::sql::transaction::SessionTransaction<'_>| {
        let w = txn.write_txn().expect("writer");
        core.recheck_alter_table_schemas_in_write_txn(&ctx(), &a, w, &key, &stmt)
            .map_err(|e| e.wire_code())
    };
    let mut txn = core.new_session_transaction();
    exec(&core, &mut o, &mut txn, "BEGIN");
    exec(&core, &mut o, &mut txn, "GRANT USAGE ON SCHEMA s TO alice");
    assert_eq!(run(&txn), Ok(()));
    exec(
        &core,
        &mut o,
        &mut txn,
        "REVOKE USAGE ON SCHEMA s FROM alice",
    );
    assert_eq!(run(&txn), Err("42501"));
}

/// SCHEMA 配下の表の `ALTER TABLE` が別 SCHEMA の ENUM 型を列型にするとき、型の SCHEMA の USAGE も write txn 上で
/// 判定し直す（Issue #3714）。同じ Tx の REVOKE の後は古い権限で通らず（`42501`）、GRANT の後は通る。
#[test]
fn alter_table_wrapper_rechecks_usage_of_the_enum_type_schema() {
    use crate::sql::allowlist::ValidatedAlterTable as A;
    use crate::sql::ddl_column_type::SqlColumnTypeName as T;
    let (core, _g, mut o, a, id) = fixture("recheck-alter-enum-type");
    core.execute_sql_in_session(&ctx(), &mut o, "CREATE SCHEMA s2")
        .expect("create schema");
    let id2 = core
        .storage
        .schema_id("t1", "s2")
        .expect("id")
        .expect("some");
    core.execute_sql_in_session(&ctx(), &mut o, "GRANT USAGE ON SCHEMA s TO alice")
        .expect("grant");
    let key = format!("#{id}.t");
    for sql in [
        "ALTER TABLE t ADD COLUMN m mood",
        "ALTER TABLE t ALTER COLUMN c TYPE mood[]",
    ] {
        let mut stmt = parse_alter(sql);
        let ty = T::Enum(format!("#{id2}.mood"));
        match &mut stmt {
            A::AddColumn(c) => c.column_type = ty,
            A::AlterColumnType(c) => {
                c.column_type = T::Array {
                    elem: Box::new(ty),
                    max_len: None,
                    ndims: 1,
                }
            }
            other => panic!("unexpected form: {other:?}"),
        }
        let run = |txn: &crate::sql::transaction::SessionTransaction<'_>| {
            let w = txn.write_txn().expect("writer");
            core.recheck_alter_table_schemas_in_write_txn(&ctx(), &a, w, &key, &stmt)
                .map_err(|e| e.wire_code())
        };
        let mut txn = core.new_session_transaction();
        exec(&core, &mut o, &mut txn, "BEGIN");
        // 反映済みの `GRANT` だけでは占有を取らない（Issue #4675）ため、`REVOKE` を挟んで write txn を開く。
        exec(
            &core,
            &mut o,
            &mut txn,
            "REVOKE USAGE ON SCHEMA s FROM alice",
        );
        exec(&core, &mut o, &mut txn, "GRANT USAGE ON SCHEMA s TO alice");
        assert_eq!(run(&txn), Err("42501"), "{sql}");
        exec(&core, &mut o, &mut txn, "GRANT USAGE ON SCHEMA s2 TO alice");
        assert_eq!(run(&txn), Ok(()), "{sql}");
        exec(&core, &mut o, &mut txn, "ROLLBACK");
    }
}

fn parse_alter(sql: &str) -> crate::sql::allowlist::ValidatedAlterTable {
    let tokens = crate::sql::lexer::tokenize(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    crate::sql::allowlist::validate_alter_table_tokens(&tokens)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

/// `ValidatedAlterTable` の variant 名。ワイルドカードを置かず、variant の増減でコンパイルを止める。
fn variant_label(a: &crate::sql::allowlist::ValidatedAlterTable) -> &'static str {
    use crate::sql::allowlist::ValidatedAlterTable as A;
    match a {
        A::Multiple(_) => "Multiple",
        A::AddColumn(_) => "AddColumn",
        A::AddUnique(_) => "AddUnique",
        A::AddCheck(_) => "AddCheck",
        A::DropConstraint(_) => "DropConstraint",
        A::AddForeignKey(_) => "AddForeignKey",
        A::DropColumn(_) => "DropColumn",
        A::AlterColumnType(_) => "AlterColumnType",
        A::AddPrimaryKey(_) => "AddPrimaryKey",
        A::AlterColumnSetNotNull(_) => "AlterColumnSetNotNull",
        A::AlterColumnSetDefault(_) => "AlterColumnSetDefault",
        A::AlterColumnDropDefault(_) => "AlterColumnDropDefault",
        A::AlterColumnDropNotNull(_) => "AlterColumnDropNotNull",
        A::AlterColumnDropExpression(_) => "AlterColumnDropExpression",
        A::RenameColumn(_) => "RenameColumn",
        A::RenameTable(_) => "RenameTable",
        A::SetSchema(_) => "SetSchema",
        A::RowSecurity(_) => "RowSecurity",
    }
}

/// `schema_alter_shape_allowed` の真偽表（SQL-80・TABLE-27 のポインタ）。全 variant と、列型の種類ごとの値を固定する。
/// `SetSchema`（真）・`RowSecurity`（偽）は呼び出し元で先に分岐し到達しないが、現状の値を固定する。
// intentional: docs/design/explicit-transaction.md
#[test]
fn schema_alter_shape_allowed_truth_table() {
    use std::collections::BTreeSet;
    let rows: &[(&str, bool)] = &[
        ("ALTER TABLE t ADD COLUMN c TEXT", true),
        ("ALTER TABLE t ADD COLUMN c INT4", true),
        ("ALTER TABLE t ADD COLUMN c INTEGER[]", true),
        ("ALTER TABLE t ADD COLUMN n SERIAL", true),
        ("ALTER TABLE t ADD COLUMN n BIGSERIAL", true),
        (
            "ALTER TABLE t ADD COLUMN n INTEGER GENERATED ALWAYS AS IDENTITY",
            true,
        ),
        ("ALTER TABLE t DROP COLUMN c", true),
        ("ALTER TABLE t ALTER COLUMN c SET NOT NULL", true),
        ("ALTER TABLE t ALTER COLUMN c DROP NOT NULL", true),
        ("ALTER TABLE t ALTER COLUMN c SET DEFAULT 'z'", true),
        ("ALTER TABLE t ALTER COLUMN c DROP DEFAULT", true),
        ("ALTER TABLE t ADD CONSTRAINT u UNIQUE (c)", true),
        ("ALTER TABLE t ADD PRIMARY KEY (c)", true),
        ("ALTER TABLE t ADD CONSTRAINT k CHECK (id < 10)", true),
        (
            "ALTER TABLE t ADD FOREIGN KEY (p) REFERENCES par (id)",
            true,
        ),
        ("ALTER TABLE t RENAME COLUMN c TO d", true),
        ("ALTER TABLE t RENAME TO t2", true),
        ("ALTER TABLE t DROP CONSTRAINT u", true),
        ("ALTER TABLE t SET SCHEMA s2", true),
        ("ALTER TABLE t ALTER COLUMN c TYPE VARCHAR(10)", true),
        ("ALTER TABLE t ALTER COLUMN c TYPE TEXT", true),
        ("ALTER TABLE t ADD COLUMN a INTEGER, DROP COLUMN b", true),
        (
            "ALTER TABLE t ADD COLUMN a INTEGER, ADD COLUMN n SERIAL",
            true,
        ),
        (
            "ALTER TABLE t ALTER COLUMN a SET NOT NULL, ALTER COLUMN b DROP DEFAULT",
            true,
        ),
        ("ALTER TABLE t ADD COLUMN m mood", true),
        ("ALTER TABLE t ADD COLUMN m mood[]", true),
        ("ALTER TABLE t ALTER COLUMN c TYPE mood", true),
        ("ALTER TABLE t ALTER COLUMN c TYPE mood[]", true),
        ("ALTER TABLE t ALTER COLUMN c DROP EXPRESSION", true),
        ("ALTER TABLE t ENABLE ROW LEVEL SECURITY", false),
        (
            "ALTER TABLE t ADD COLUMN a INTEGER, ADD COLUMN m mood",
            true,
        ),
        (
            "ALTER TABLE t ADD COLUMN a INTEGER, ALTER COLUMN b DROP EXPRESSION",
            true,
        ),
    ];
    let mut seen: BTreeSet<&'static str> = BTreeSet::new();
    for (sql, expected) in rows {
        let stmt = parse_alter(sql);
        seen.insert(variant_label(&stmt));
        assert_eq!(super::schema_alter_shape_allowed(&stmt), *expected, "{sql}");
    }
    // 構文段では作れない `Multiple`（列単位でないアクションを含む形）は手で組み、すべて偽であることを固定する。
    for non_column in [
        "ALTER TABLE t ADD CONSTRAINT u UNIQUE (c)",
        "ALTER TABLE t RENAME TO t2",
        "ALTER TABLE t ALTER COLUMN c TYPE TEXT",
        "ALTER TABLE t DROP CONSTRAINT u",
        "ALTER TABLE t RENAME COLUMN c TO d",
    ] {
        let stmt = crate::sql::allowlist::ValidatedAlterTable::Multiple(
            crate::sql::allowlist::ValidatedAlterTableMultiple {
                table_name: "t".to_string(),
                actions: vec![
                    parse_alter("ALTER TABLE t DROP COLUMN c"),
                    parse_alter(non_column),
                ],
            },
        );
        seen.insert(variant_label(&stmt));
        assert!(!super::schema_alter_shape_allowed(&stmt), "{non_column}");
    }
    let all: BTreeSet<&'static str> = [
        "Multiple",
        "AddColumn",
        "AddUnique",
        "AddCheck",
        "DropConstraint",
        "AddForeignKey",
        "DropColumn",
        "AlterColumnType",
        "AddPrimaryKey",
        "AlterColumnSetNotNull",
        "AlterColumnSetDefault",
        "AlterColumnDropDefault",
        "AlterColumnDropNotNull",
        "AlterColumnDropExpression",
        "RenameColumn",
        "RenameTable",
        "SetSchema",
        "RowSecurity",
    ]
    .into_iter()
    .collect();
    assert_eq!(seen, all);
}

/// `RENAME TO`・`DROP CONSTRAINT` を含む許可された形は、同じ Tx の REVOKE USAGE の後に `42501` で閉じる（Issue #4118）。
/// CREATE は USAGE の代わりにならず、再度 GRANT USAGE すれば通る。
#[test]
fn alter_table_recheck_honors_revoke_usage_in_the_same_transaction() {
    let (core, _g, mut o, a, id) = fixture("recheck-alter-revoke");
    let key = format!("#{id}.t");
    let forms = [
        "ALTER TABLE t RENAME TO t2",
        "ALTER TABLE t DROP CONSTRAINT u",
        "ALTER TABLE t ADD COLUMN c TEXT",
        "ALTER TABLE t RENAME COLUMN c TO d",
        "ALTER TABLE t ALTER COLUMN c TYPE TEXT",
    ];
    let run = |txn: &crate::sql::transaction::SessionTransaction<'_>, sql: &str| {
        let w = txn.write_txn().expect("writer");
        core.recheck_alter_table_schemas_in_write_txn(&ctx(), &a, w, &key, &parse_alter(sql))
            .map_err(|e| e.wire_code())
    };
    let mut txn = core.new_session_transaction();
    exec(&core, &mut o, &mut txn, "BEGIN");
    exec(&core, &mut o, &mut txn, "GRANT USAGE ON SCHEMA s TO alice");
    for sql in forms {
        assert_eq!(run(&txn, sql), Ok(()), "{sql}");
    }
    exec(
        &core,
        &mut o,
        &mut txn,
        "REVOKE USAGE ON SCHEMA s FROM alice",
    );
    for sql in forms {
        assert_eq!(run(&txn, sql), Err("42501"), "{sql}");
    }
    exec(&core, &mut o, &mut txn, "GRANT CREATE ON SCHEMA s TO alice");
    for sql in forms {
        assert_eq!(run(&txn, sql), Err("42501"), "{sql}");
    }
    exec(&core, &mut o, &mut txn, "GRANT USAGE ON SCHEMA s TO alice");
    for sql in forms {
        assert_eq!(run(&txn, sql), Ok(()), "{sql}");
    }
}

/// `ALTER TABLE` の ENUM 型の依存先の SCHEMA が消えているとき、型の定義が残っていれば不変条件の違反として
/// 内部エラー（`XX000`）で閉じる。型が無ければ本体の型解決（`42704`）へ渡すため再判定は通る（Issue #3714）。
#[test]
fn alter_table_enum_type_in_a_dead_schema_with_a_stale_definition_is_an_internal_error() {
    let (core, _g, mut o, _a, id) = fixture("recheck-alter-stale-enum");
    let table_key = format!("#{id}.t");
    let dead_key = format!("#{}.mood", id + 1000);
    // 内部キーは字句解析を通らないため、型名を解決済みの形（内部キー）へ差し替えた文を使う。
    let tokens = crate::sql::lexer::tokenize("ALTER TABLE t ADD COLUMN m mood").expect("tokenize");
    let mut stmt = crate::sql::allowlist::validate_alter_table_tokens(&tokens).expect("validate");
    match &mut stmt {
        crate::sql::allowlist::ValidatedAlterTable::AddColumn(c) => {
            c.column_type = crate::sql::ddl_column_type::SqlColumnTypeName::Enum(dead_key.clone());
        }
        other => panic!("unexpected shape: {other:?}"),
    }
    let mut txn = core.new_session_transaction();
    exec(&core, &mut o, &mut txn, "BEGIN");
    exec(
        &core,
        &mut o,
        &mut txn,
        "GRANT USAGE ON SCHEMA s TO owner_r",
    );
    let run = |txn: &crate::sql::transaction::SessionTransaction<'_>| {
        let w = txn.write_txn().expect("writer");
        core.recheck_alter_table_schemas_in_write_txn(&ctx(), &o, w, &table_key, &stmt)
            .map_err(|e| e.wire_code())
    };
    // 型の定義が無い（正常）: 再判定は通し、本体の型解決へ渡す。
    assert_eq!(run(&txn), Ok(()));
    // 存在しない SCHEMA の配下に型の定義が残っている（不変条件の違反）。
    {
        let w = txn.write_txn().expect("writer");
        let def: redb::TableDefinition<&str, &[u8]> = redb::TableDefinition::new("enum_types");
        let mut t = w.open_table(def).expect("open enum_types");
        t.insert(dead_key.as_str(), b"x".as_slice())
            .expect("insert stale definition");
    }
    assert_eq!(run(&txn), Err("XX000"));
}
