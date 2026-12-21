//! `regtype`・`regproc`・`regnamespace` の入出力（Issue #4386）の結合テスト。
//!
//! 期待値は PostgreSQL 17 の実測（`scripts/pg17_compare/reg_types/*.scn`）。`EngineCore::execute_sql_in_session`
//! を production 経路として、3 テナントの境界・D2（読み取り専用の強制）・拒否を固定する。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::{Cell, ColumnMeta};
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db::{unique_db_path, CleanupGuard};

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn session() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    s
}

fn exec_in(
    core: &EngineCore,
    tenant: &str,
    s: &mut SessionState,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_session(&ctx(tenant), s, sql)
}

fn ok_as(core: &EngineCore, tenant: &str, sql: &str) {
    exec_in(core, tenant, &mut session(), sql)
        .unwrap_or_else(|e| panic!("{tenant}: {sql} failed: {e:?}"));
}

fn world(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let core = EngineCore::from_storage(
        Storage::open(&path).expect("open storage"),
        Box::new(CpuScalarProvider),
    );
    (core, guard)
}

/// 単一セルの結果。成功は表示文字列（`Cell::Reg` は `text`）、失敗は `<SQLSTATE>: <文言>`。
fn show_with(core: &EngineCore, tenant: &str, path: Option<&str>, sql: &str) -> String {
    let mut s = session();
    if let Some(p) = path {
        exec_in(core, tenant, &mut s, &format!("SET search_path TO {p}")).expect("set path");
    }
    match exec_in(core, tenant, &mut s, sql) {
        Ok(SqlOutcome::Query(q)) => match q.rows.first().and_then(|r| r.cells.first()) {
            Some(Cell::Reg { text, .. }) => text.clone(),
            Some(Cell::Text(t)) => t.clone(),
            Some(Cell::Bool(b)) => b.to_string(),
            Some(Cell::Oid(v)) => v.to_string(),
            Some(Cell::SignedInteger(v)) => v.to_string(),
            Some(Cell::Integer(v)) => v.to_string(),
            other => format!("cell {other:?}"),
        },
        Ok(_) => "ok".to_string(),
        Err(e) => format!("{}: {e}", e.wire_code()),
    }
}

fn show(core: &EngineCore, sql: &str) -> String {
    show_with(core, "alice", None, sql)
}

fn code(core: &EngineCore, sql: &str) -> String {
    let r = show(core, sql);
    r.split(':').next().unwrap_or_default().to_string()
}

#[test]
fn builtin_input_and_output_match_pg17() {
    let (core, _g) = world("reg-builtin");
    for (sql, want) in [
        ("SELECT 'int4'::regtype", "integer"),
        ("SELECT 'integer'::regtype::text", "integer"),
        ("SELECT 'pg_catalog.int4'::regtype", "integer"),
        ("SELECT 'int4[]'::regtype", "integer[]"),
        ("SELECT 'varchar(10)'::regtype::text", "character varying"),
        ("SELECT 'numeric(5,6)'::regtype::text", "numeric"),
        (
            "SELECT 'double precision'::regtype::text",
            "double precision",
        ),
        (
            "SELECT 'timestamp with time zone'::regtype::text",
            "timestamp with time zone",
        ),
        ("SELECT '\"int4\"'::regtype::text", "integer"),
        ("SELECT 23::regtype::text", "integer"),
        ("SELECT '0'::regtype::text", "-"),
        ("SELECT '-'::regtype::text", "-"),
        ("SELECT '99999'::regtype::text", "99999"),
        ("SELECT 'regtype'::regtype::text", "regtype"),
        ("SELECT 'array_in'::regproc", "array_in"),
        ("SELECT 'pg_catalog.array_in'::regproc::text", "array_in"),
        ("SELECT 750::regproc::text", "array_in"),
        ("SELECT 'pg_catalog'::regnamespace::oid", "11"),
        ("SELECT 'public'::regnamespace::oid", "2200"),
        ("SELECT 'information_schema'::regnamespace::oid", "13283"),
        ("SELECT 11::regnamespace::text", "pg_catalog"),
        ("SELECT 12345::regnamespace::text", "12345"),
        ("SELECT 'int4'::regtype::oid", "23"),
        ("SELECT 'int4'::regtype::int4", "23"),
        ("SELECT 1 WHERE 'int4'::regtype = 'integer'::regtype", "1"),
        ("SELECT 1 WHERE 'int4'::regtype = 23", "1"),
        ("SELECT 1 WHERE 'int4'::regtype = '23'", "1"),
        ("SELECT 1 WHERE 'int4'::regtype < 'text'::regtype", "1"),
        ("SELECT 3000000000::regtype::text", "3000000000"),
    ] {
        assert_eq!(show(&core, sql), want, "{sql}");
    }
}

#[test]
// intentional: docs/design/system-catalog-tenant-boundary.md
fn builtin_errors_use_pg17_sqlstates() {
    let (core, _g) = world("reg-errors");
    for (sql, want) in [
        ("SELECT 'nosuch'::regtype", "42704"),
        ("SELECT '\"INT4\"'::regtype", "42704"),
        ("SELECT 'nosuch.int4'::regtype", "3F000"),
        ("SELECT 'pg_catalog.nosuch'::regtype", "42704"),
        ("SELECT 'public.int4'::regtype", "42704"),
        ("SELECT 'int4 junk'::regtype", "42601"),
        ("SELECT 'varchar(1 2)'::regtype", "42601"),
        ("SELECT 'varchar(--1)'::regtype", "42601"),
        ("SELECT 'varchar(0)'::regtype", "42601"),
        ("SELECT 'numeric(0)'::regtype", "42601"),
        ("SELECT 'varchar(10485761)'::regtype", "42601"),
        ("SELECT 'character(10) varying'::regtype", "42601"),
        ("SELECT 'timestamp(3) with time(4) zone'::regtype", "42601"),
        ("SELECT 'timestamp(-1)'::regtype", "42601"),
        ("SELECT '4294967296'::regtype", "22003"),
        ("SELECT 'nosuch'::regproc", "42883"),
        ("SELECT 'public.array_in'::regproc", "42883"),
        ("SELECT 'nosuch'::regnamespace", "3F000"),
        ("SELECT 'int4'::regtype::int2", "42846"),
        ("SELECT 'int4'::regtype::regproc", "42846"),
        ("SELECT 'array_in'::regproc::regtype", "42846"),
        ("SELECT 1.5::regtype", "42846"),
        ("SELECT 'int4'::regtype + 1", "0A000"),
        ("SELECT 5000000000::regtype", "22003"),
    ] {
        assert_eq!(code(&core, sql), want, "{sql}");
    }
}

#[test]
fn result_column_metadata_is_the_reg_type() {
    let (core, _g) = world("reg-meta");
    let SqlOutcome::Query(q) =
        exec_in(&core, "alice", &mut session(), "SELECT 'int4'::regtype").expect("select")
    else {
        panic!("query expected");
    };
    assert!(matches!(
        q.columns.first(),
        Some(ColumnMeta::Computed {
            ty: Some(engine::catalog::ColumnType::Reg(
                engine::oid_value::RegKind::Type
            )),
            ..
        })
    ));
}

#[test]
fn own_schema_enum_resolves_with_search_path_qualification() {
    let (core, _g) = world("reg-enum");
    ok_as(&core, "alice", "CREATE SCHEMA app");
    ok_as(&core, "alice", "CREATE TYPE app.mood AS ENUM ('a', 'b')");
    let q = show_with(&core, "alice", None, "SELECT 'app.mood'::regtype::oid");
    let oid: u32 = q.parse().expect("an oid");
    assert!(oid >= 16384, "{q}");
    // 修飾の要否は search_path で決まる。
    let sql = format!("SELECT {oid}::regtype::text");
    assert_eq!(show_with(&core, "alice", None, &sql), "app.mood");
    assert_eq!(show_with(&core, "alice", Some("app, public"), &sql), "mood");
    assert_eq!(
        show_with(
            &core,
            "alice",
            Some("app, public"),
            "SELECT 'mood'::regtype::oid"
        ),
        q
    );
    // 配列型。
    let arr = show_with(&core, "alice", None, "SELECT 'app.mood[]'::regtype::oid");
    assert_ne!(arr, q);
    assert_eq!(
        show_with(
            &core,
            "alice",
            Some("app, public"),
            &format!("SELECT {arr}::regtype::text")
        ),
        "mood[]"
    );
    // 未修飾で見えない型は不在。
    assert_eq!(
        code_with(&core, "alice", None, "SELECT 'mood'::regtype"),
        "42704"
    );
}

fn code_with(core: &EngineCore, tenant: &str, path: Option<&str>, sql: &str) -> String {
    show_with(core, tenant, path, sql)
        .split(':')
        .next()
        .unwrap_or_default()
        .to_string()
}

// tracked: #3562
#[test]
fn objects_without_an_oid_are_rejected_not_guessed() {
    let (core, _g) = world("reg-noid");
    ok_as(&core, "alice", "CREATE SCHEMA app");
    ok_as(&core, "alice", "CREATE TYPE shared_mood AS ENUM ('a')");
    let mut s = session();
    exec_in(
        &core,
        "alice",
        &mut s,
        "CREATE FUNCTION my_fn(x DOUBLE PRECISION) RETURNS DOUBLE PRECISION AS x",
    )
    .expect("create function");
    let udf = exec_in(&core, "alice", &mut s, "SELECT 'my_fn'::regproc").expect_err("udf name");
    assert_eq!(udf.wire_code(), "0A000");
    for sql in [
        "SELECT 'shared_mood'::regtype",
        "SELECT 'public.shared_mood'::regtype",
        "SELECT 'app'::regnamespace",
        "SELECT 'pg_temp'::regnamespace",
        "SELECT 'vector'::regtype",
    ] {
        assert_eq!(code(&core, sql), "0A000", "{sql}");
    }
}

// tracked: #3562
#[test]
fn contexts_outside_the_top_level_const_select_are_rejected() {
    let (core, _g) = world("reg-d2");
    ok_as(
        &core,
        "alice",
        "CREATE TABLE t (id BIGINT PRIMARY KEY, v TEXT)",
    );
    ok_as(&core, "alice", "INSERT INTO t (id, v) VALUES (1, 'x')");
    for sql in [
        "SELECT 'int4'::regtype FROM t",
        "SELECT v FROM t WHERE 'int4'::regtype = 23",
        "INSERT INTO t (id, v) VALUES (2, 'int4'::regtype::text)",
        "UPDATE t SET v = 'int4'::regtype::text WHERE id = 1",
        "INSERT INTO t (id, v) VALUES (3, 'y') RETURNING 'int4'::regtype",
        "EXPLAIN SELECT id FROM t WHERE 'int4'::regtype = 23",
        "SELECT nextval('s'), 'int4'::regtype",
    ] {
        let c = code(&core, sql);
        assert!(c == "0A000" || c == "42P01", "{sql}: {c}");
        if c == "42P01" {
            // 採番の対象が無いだけで、reg 型の判定は行われていない。
            assert!(sql.contains("nextval"), "{sql}");
        }
    }
    // 副作用ゼロ: 表は 1 行のまま・値は変わらない。
    let rows = exec_in(&core, "alice", &mut session(), "SELECT id FROM t LIMIT 10").expect("rows");
    let SqlOutcome::Query(q) = rows else {
        panic!("query")
    };
    assert_eq!(q.rows.len(), 1);
    // 永続定義（ビュー）は作成を受理しても、呼び出し時の束縛がスコープ外として `0A000` で拒否する。
    let created = show(
        &core,
        "CREATE VIEW vw AS SELECT id, 'int4'::regtype::text AS c FROM t",
    );
    assert!(created == "ok" || created.starts_with("0A000"), "{created}");
    if created == "ok" {
        assert_eq!(code(&core, "SELECT id, c FROM vw"), "0A000");
    }
}

// tracked: #3562
#[test]
fn sequence_state_is_unchanged_when_combined_with_reg_types() {
    let (core, _g) = world("reg-seq");
    ok_as(&core, "alice", "CREATE SEQUENCE sq");
    assert_eq!(
        code(&core, "SELECT nextval('sq'), 'int4'::regtype"),
        "0A000"
    );
    assert_eq!(show(&core, "SELECT nextval('sq')"), "1");
}

// tracked: #3562
#[test]
fn catalog_relations_stay_rejected() {
    let (core, _g) = world("reg-catalog");
    for sql in [
        "SELECT * FROM pg_catalog.pg_type",
        "SELECT * FROM information_schema.tables",
    ] {
        assert_eq!(code(&core, sql), "0A000", "{sql}");
    }
}

/// B が SCHEMA・ENUM・関数を作成・削除しても、A の解決結果（成功の値も失敗の SQLSTATE・文言も）は変わらない。
#[test]
fn other_tenants_do_not_change_the_resolution_for_alice() {
    let (core, _g) = world("reg-tenants");
    ok_as(&core, "alice", "CREATE SCHEMA app");
    ok_as(&core, "alice", "CREATE TYPE app.mood AS ENUM ('a')");
    let probes = [
        "SELECT 'app.mood'::regtype::oid",
        "SELECT 'tb.secret'::regtype",
        "SELECT 'nosuchschema.secret'::regtype",
        "SELECT 'tb'::regnamespace",
        "SELECT 'nosuchschema'::regnamespace",
        "SELECT 'tb_fn'::regproc",
        "SELECT 'nosuch_fn'::regproc",
        "SELECT 16400::regtype::text",
        "SELECT 16401::regtype::text",
    ];
    let observe =
        |core: &EngineCore| -> Vec<String> { probes.iter().map(|p| show(core, p)).collect() };
    let before = observe(&core);
    ok_as(&core, "bob", "CREATE SCHEMA tb");
    ok_as(&core, "bob", "CREATE TYPE tb.secret AS ENUM ('x')");
    ok_as(&core, "carol", "CREATE SCHEMA tb");
    let during = observe(&core);
    assert_eq!(before, during);
    ok_as(&core, "bob", "DROP TYPE tb.secret");
    ok_as(&core, "bob", "DROP SCHEMA tb");
    let after = observe(&core);
    assert_eq!(before, after);
    // 他テナントの名前を不在と同じ文言で返す（SCHEMA 修飾の有無・実在の有無で応答が分かれない）。
    assert_eq!(
        show(&core, "SELECT 'tb.secret'::regtype").replace("tb", "X"),
        show(&core, "SELECT 'nosuchschema.secret'::regtype").replace("nosuchschema", "X")
    );
    assert!(!before.iter().any(|s| s.contains("secret'")), "{before:?}");
}

/// B の ENUM の OID 値を A の `::regtype::text` に渡しても B の名前は出ない（A に同じ値が無ければ数）。
#[test]
fn foreign_oid_values_never_resolve_to_other_tenants_names() {
    let (core, _g) = world("reg-foreign-oid");
    ok_as(&core, "bob", "CREATE SCHEMA tb");
    ok_as(&core, "bob", "CREATE TYPE tb.secret AS ENUM ('x')");
    let bob_oid = show_with(&core, "bob", None, "SELECT 'tb.secret'::regtype::oid");
    let sql = format!("SELECT {bob_oid}::regtype::text");
    let alice = show_with(&core, "alice", None, &sql);
    assert!(!alice.contains("secret"), "{alice}");
    assert_eq!(alice, bob_oid);
    // A が作る型には A の名前だけが付く。
    ok_as(&core, "alice", "CREATE SCHEMA app");
    ok_as(&core, "alice", "CREATE TYPE app.mine AS ENUM ('x')");
    let alice_oid = show_with(&core, "alice", None, "SELECT 'app.mine'::regtype::oid");
    let bob_view = show_with(
        &core,
        "bob",
        None,
        &format!("SELECT {alice_oid}::regtype::text"),
    );
    assert!(!bob_view.contains("mine"), "{bob_view}");
}

/// 明示 Tx の中で足した SCHEMA は、文と同じ読み取り元（共有 write txn）から同じ Tx の中でだけ見える。
#[test]
// intentional: docs/design/system-catalog-tenant-boundary.md
fn schema_added_in_the_transaction_is_visible_only_inside_it() {
    let (core, _g) = world("reg-txn");
    let mut s = session();
    let mut txn = core.new_session_transaction();
    for sql in ["BEGIN", "CREATE SCHEMA fresh"] {
        core.execute_sql_in_txn(&ctx("alice"), &mut s, &mut txn, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    // 同じ Tx の中では解決でき（SCHEMA の OID が無いので 0A000）、別セッションでは不在（3F000）。
    let inside = core
        .execute_sql_in_txn(
            &ctx("alice"),
            &mut s,
            &mut txn,
            "SELECT 'fresh'::regnamespace",
        )
        .expect_err("schema without an oid");
    assert_eq!(inside.wire_code(), "0A000");
    assert_eq!(code(&core, "SELECT 'fresh'::regnamespace"), "3F000");
    core.execute_sql_in_txn(&ctx("alice"), &mut s, &mut txn, "ROLLBACK")
        .expect("rollback");
    assert_eq!(code(&core, "SELECT 'fresh'::regnamespace"), "3F000");
}
