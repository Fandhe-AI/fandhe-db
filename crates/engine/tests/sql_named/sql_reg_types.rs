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
// tracked: #3562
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
    // regproc が引くのはセッションに登録した関数だけ。bob のセッションに実在することを確かめてから観測する。
    let mut bob = session();
    exec_in(
        &core,
        "bob",
        &mut bob,
        "CREATE FUNCTION tb_fn(x DOUBLE PRECISION) RETURNS DOUBLE PRECISION AS x",
    )
    .expect("create function");
    let own = exec_in(&core, "bob", &mut bob, "SELECT 'tb_fn'::regproc").expect_err("udf name");
    assert_eq!(own.wire_code(), "0A000");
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
fn schema_added_in_the_transaction_is_visible_only_inside_it() {
    let (core, _g) = world("reg-txn");
    let mut s = session();
    let mut txn = core.new_session_transaction();
    for sql in ["BEGIN", "CREATE SCHEMA fresh"] {
        core.execute_sql_in_txn(&ctx("alice"), &mut s, &mut txn, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let SqlOutcome::Query(q) = core
        .execute_sql_in_txn(
            &ctx("alice"),
            &mut s,
            &mut txn,
            "SELECT 'fresh'::regnamespace",
        )
        .expect("resolve inside the transaction")
    else {
        panic!("query expected");
    };
    assert!(matches!(
        q.rows.first().and_then(|r| r.cells.first()),
        Some(Cell::Reg { text, .. }) if text == "fresh"
    ));
    assert_eq!(code(&core, "SELECT 'fresh'::regnamespace"), "3F000");
    core.execute_sql_in_txn(&ctx("alice"), &mut s, &mut txn, "ROLLBACK")
        .expect("rollback");
    assert_eq!(code(&core, "SELECT 'fresh'::regnamespace"), "3F000");
}

fn namespace_oid(core: &EngineCore, tenant: &str, name: &str) -> u32 {
    let sql = format!("SELECT '{name}'::regnamespace::oid");
    let got = show_with(core, tenant, None, &sql);
    got.parse().unwrap_or_else(|_| panic!("{sql}: {got}"))
}

fn namespace_text(core: &EngineCore, tenant: &str, oid: u32) -> String {
    show_with(
        core,
        tenant,
        None,
        &format!("SELECT {oid}::regnamespace::text"),
    )
}

/// 名前と OID は往復でき、改名の後は同じ OID が新しい名前になる。
#[test]
fn own_schema_round_trips_and_follows_rename() {
    let (core, _g) = world("reg-ns-roundtrip");
    ok_as(&core, "alice", "CREATE SCHEMA app");
    let oid = namespace_oid(&core, "alice", "app");
    assert!(oid >= 16384, "{oid}");
    for (sql, want) in [
        ("SELECT 'app'::regnamespace".to_string(), "app"),
        ("SELECT 'APP'::regnamespace::text".to_string(), "app"),
        ("SELECT ' app '::regnamespace::text".to_string(), "app"),
        ("SELECT '\"app\"'::regnamespace::text".to_string(), "app"),
        (format!("SELECT {oid}::regnamespace"), "app"),
        (format!("SELECT '{oid}'::regnamespace::text"), "app"),
    ] {
        assert_eq!(show(&core, &sql), want, "{sql}");
    }

    ok_as(&core, "alice", "ALTER SCHEMA app RENAME TO renamed");
    assert_eq!(namespace_oid(&core, "alice", "renamed"), oid);
    assert_eq!(namespace_text(&core, "alice", oid), "renamed");
    assert_eq!(code(&core, "SELECT 'app'::regnamespace"), "3F000");

    ok_as(&core, "alice", "DROP SCHEMA renamed");
    assert_eq!(namespace_text(&core, "alice", oid), oid.to_string());
    assert_eq!(code(&core, "SELECT 'renamed'::regnamespace"), "3F000");
}

/// 他テナントの SCHEMA の名前は、不在の名前と同じ SQLSTATE・文言になる。
#[test]
fn foreign_schema_names_look_absent() {
    let (core, _g) = world("reg-ns-foreign");
    ok_as(&core, "bob", "CREATE SCHEMA tb");
    let foreign = show(&core, "SELECT 'tb'::regnamespace");
    let missing = show(&core, "SELECT 'nosuchschema'::regnamespace");
    assert!(foreign.starts_with("3F000"), "{foreign}");
    assert_eq!(
        foreign.replace("tb", "X"),
        missing.replace("nosuchschema", "X")
    );
}

/// 他テナントの SCHEMA の OID の値は、自テナントに同じ値が無ければ数のまま、あれば自テナントの名前になる。
#[test]
fn foreign_schema_oid_values_resolve_only_within_the_own_tenant() {
    let (core, _g) = world("reg-ns-collision");
    ok_as(&core, "bob", "CREATE SCHEMA b_first");
    ok_as(&core, "bob", "CREATE SCHEMA b_second");
    ok_as(&core, "alice", "CREATE SCHEMA a_first");
    let b_first = namespace_oid(&core, "bob", "b_first");
    let b_second = namespace_oid(&core, "bob", "b_second");
    let a_first = namespace_oid(&core, "alice", "a_first");
    // OID の払い出しはテナントごとに同じ開始値から進む。
    assert_eq!(a_first, b_first);
    assert_eq!(namespace_text(&core, "alice", b_first), "a_first");
    assert_eq!(
        namespace_text(&core, "alice", b_second),
        b_second.to_string()
    );
    assert_eq!(namespace_text(&core, "bob", a_first), "b_first");
    assert_eq!(
        namespace_text(&core, "carol", b_second),
        b_second.to_string()
    );
}

/// 自テナントでも USAGE の無い SCHEMA は、名前は不在と同じ応答、OID は数になる。
#[test]
fn schema_without_usage_looks_absent() {
    let (core, _g) = world("reg-ns-usage");
    let bound = |id: u64, ddl: bool| {
        let mut s = SessionState::default();
        if ddl {
            s.allow_ddl();
        }
        s.bind_role_ids(id, id);
        s
    };
    for role in ["owner", "member"] {
        ok_as(&core, "alice", &format!("CREATE ROLE {role}"));
    }
    exec_in(&core, "alice", &mut bound(1, true), "CREATE SCHEMA app").expect("create schema");
    let oid = namespace_oid(&core, "alice", "app");
    let mut member = bound(2, false);
    let mut run = |sql: &str| match exec_in(&core, "alice", &mut member, sql) {
        Ok(SqlOutcome::Query(q)) => match q.rows.first().and_then(|r| r.cells.first()) {
            Some(Cell::Reg { text, .. }) => text.clone(),
            Some(Cell::Text(t)) => t.clone(),
            other => format!("cell {other:?}"),
        },
        Ok(_) => "ok".to_string(),
        Err(e) => format!("{}: {e}", e.wire_code()),
    };
    let denied = run("SELECT 'app'::regnamespace");
    assert!(denied.starts_with("3F000"), "{denied}");
    assert_eq!(
        denied.replace("app", "X"),
        run("SELECT 'nosuch'::regnamespace").replace("nosuch", "X")
    );
    assert_eq!(
        run(&format!("SELECT {oid}::regnamespace::text")),
        oid.to_string()
    );
}

/// 出力の引用は PostgreSQL の `quote_identifier` に合わせる（非予約でないキーワードは引用する）。
/// 入力は引用なしの名前を小文字に畳むので、大文字を含む名前は引用して指定する。
#[test]
fn schema_and_enum_names_are_quoted_like_postgres() {
    let (core, _g) = world("reg-ns-quote");
    for sql in [
        "CREATE SCHEMA user",
        "CREATE SCHEMA values",
        "CREATE SCHEMA schema",
        "CREATE SCHEMA _x1",
        "CREATE SCHEMA App",
        "CREATE TYPE user.user AS ENUM ('a')",
    ] {
        ok_as(&core, "alice", sql);
    }
    for (input, want) in [
        ("user", "\"user\""),
        ("values", "\"values\""),
        ("schema", "schema"),
        ("_x1", "_x1"),
        ("\"App\"", "\"App\""),
    ] {
        let oid = namespace_oid(&core, "alice", input);
        assert_eq!(namespace_text(&core, "alice", oid), want, "{input}");
    }
    assert_eq!(code(&core, "SELECT 'App'::regnamespace"), "3F000");
    assert_eq!(
        show(&core, "SELECT 'user.user'::regtype::text"),
        "\"user\".\"user\""
    );
}

// intentional: docs/design/cast-conversion-rules.md
#[test]
fn temporary_schema_is_rejected_unsupported() {
    let (core, _g) = world("reg-ns-temp");
    assert_eq!(code(&core, "SELECT 'pg_temp'::regnamespace"), "0A000");
}

/// 共有の `public` で他テナントが無関係な名前の型を作成・削除しても、A の観測は変わらない。
#[test]
fn unrelated_public_enums_of_other_tenants_change_nothing() {
    let (core, _g) = world("reg-public-unrelated");
    ok_as(&core, "alice", "CREATE SCHEMA app");
    ok_as(&core, "alice", "CREATE TYPE app.mood AS ENUM ('a')");
    let oid = show(&core, "SELECT 'app.mood'::regtype::oid");
    let observe = |core: &EngineCore| -> Vec<String> {
        [
            "SELECT 'int4'::regtype".to_string(),
            "SELECT 'mood'::regtype::oid".to_string(),
            "SELECT 'nosuch'::regtype".to_string(),
            "SELECT 'public.nosuch'::regtype".to_string(),
            format!("SELECT {oid}::regtype::text"),
        ]
        .iter()
        .map(|p| show_with(core, "alice", Some("public, app"), p))
        .collect()
    };
    let before = observe(&core);
    ok_as(&core, "bob", "CREATE TYPE bob_only AS ENUM ('x')");
    assert_eq!(observe(&core), before);
    ok_as(&core, "bob", "DROP TYPE bob_only");
    assert_eq!(observe(&core), before);
}

/// `public` の同名の型は search_path の順で解決と表示の修飾を変える。名前は実行時に組み立てても同じ。
#[test]
// intentional: docs/design/system-catalog-tenant-boundary.md
fn public_enum_of_the_same_name_follows_search_path_order() {
    let (core, _g) = world("reg-public-same");
    ok_as(&core, "alice", "CREATE SCHEMA app");
    ok_as(&core, "alice", "CREATE TYPE app.mood AS ENUM ('a')");
    let oid = show(&core, "SELECT 'app.mood'::regtype::oid");
    let output = format!("SELECT {oid}::regtype::text");
    let by_name = "SELECT ('mo' || 'od')::regtype::oid";
    let on = |path: &str, sql: &str| show_with(&core, "alice", Some(path), sql);
    assert_eq!(on("public, app", by_name), oid);
    assert_eq!(on("public, app", &output), "mood");

    ok_as(&core, "bob", "CREATE TYPE mood AS ENUM ('x')");
    assert!(on("public, app", by_name).starts_with("0A000"));
    assert_eq!(on("public, app", &output), "app.mood");
    assert_eq!(on("app, public", by_name), oid);
    assert_eq!(on("app, public", &output), "mood");
    // 複数の異なる名前（自分の型・組み込み・public の型）を 1 文で解決する。
    for (sql, want) in [
        (
            "SELECT 'mood'::regtype, ('pub' || 'lic.mood')::regtype",
            "0A000",
        ),
        (
            "SELECT 'int4'::regtype, 'app.mood'::regtype, ('mo' || 'od')::regtype",
            "integer",
        ),
    ] {
        let got = on("app, public", sql);
        assert!(got.starts_with(want), "{sql}: {got}");
    }
    assert!(on(
        "app, public",
        "SELECT 'mood'::regtype, ('no' || 'such')::regtype"
    )
    .starts_with("42704"));
}

/// 明示 Tx の未 commit の `public` の型は、同じ Tx の中でだけ解決と表示の修飾に効く。
#[test]
// intentional: docs/design/system-catalog-tenant-boundary.md
fn uncommitted_public_enum_is_visible_only_inside_the_transaction() {
    let (core, _g) = world("reg-public-txn");
    ok_as(&core, "alice", "CREATE SCHEMA app");
    ok_as(&core, "alice", "CREATE TYPE app.mood AS ENUM ('a')");
    let oid = show(&core, "SELECT 'app.mood'::regtype::oid");
    let output = format!("SELECT {oid}::regtype::text");
    let mut s = session();
    exec_in(&core, "alice", &mut s, "SET search_path TO public, app").expect("set path");
    let mut txn = core.new_session_transaction();
    for sql in ["BEGIN", "CREATE TYPE mood AS ENUM ('x')"] {
        core.execute_sql_in_txn(&ctx("alice"), &mut s, &mut txn, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let mut inside = |sql: &str| core.execute_sql_in_txn(&ctx("alice"), &mut s, &mut txn, sql);
    // 未 commit の型は、別のセッションの表示には効かない。
    assert_eq!(
        show_with(&core, "alice", Some("public, app"), &output),
        "mood"
    );
    let SqlOutcome::Query(q) = inside(&output).expect("output") else {
        panic!("query expected");
    };
    assert!(matches!(
        q.rows.first().and_then(|r| r.cells.first()),
        Some(Cell::Text(t)) if t == "app.mood"
    ));
    let err = inside("SELECT 'mood'::regtype").expect_err("shared type");
    assert_eq!(err.wire_code(), "0A000");
    inside("ROLLBACK").expect("rollback");
}

/// 自テナントでも USAGE の無い SCHEMA の型は、不在と同じ応答になる。
#[test]
fn types_in_a_schema_without_usage_look_absent() {
    let (core, _g) = world("reg-usage");
    let bound = |id: u64, ddl: bool| {
        let mut s = SessionState::default();
        if ddl {
            s.allow_ddl();
        }
        s.bind_role_ids(id, id);
        s
    };
    for role in ["owner", "member"] {
        ok_as(&core, "alice", &format!("CREATE ROLE {role}"));
    }
    for sql in ["CREATE SCHEMA app", "CREATE TYPE app.mood AS ENUM ('a')"] {
        exec_in(&core, "alice", &mut bound(1, true), sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let oid = show(&core, "SELECT 'app.mood'::regtype::oid");
    let mut member = bound(2, false);
    let mut run = |sql: &str| match exec_in(&core, "alice", &mut member, sql) {
        Ok(SqlOutcome::Query(q)) => match q.rows.first().and_then(|r| r.cells.first()) {
            Some(Cell::Reg { text, .. }) => text.clone(),
            Some(Cell::Text(t)) => t.clone(),
            other => format!("cell {other:?}"),
        },
        Ok(_) => "ok".to_string(),
        Err(e) => format!("{}: {e}", e.wire_code()),
    };
    assert_eq!(
        run("SELECT 'app.mood'::regtype").replace("app", "X"),
        run("SELECT 'nosuch.mood'::regtype").replace("nosuch", "X")
    );
    assert_eq!(run(&format!("SELECT {oid}::regtype::text")), oid);
}

/// `t`（共有の `public`）と `s.t`（トリガを張れる SCHEMA 配下の表）を 1 行ずつ持つ DB。
fn d2_world(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, g) = world(label);
    for sql in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY, v TEXT)",
        "INSERT INTO t (id, v) VALUES (1, 'x')",
        "CREATE SCHEMA s",
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, v TEXT)",
    ] {
        ok_as(&core, "alice", sql);
    }
    (core, g)
}

fn row_count(core: &EngineCore, table: &str) -> usize {
    let sql = format!("SELECT id FROM {table} LIMIT 10");
    match exec_in(core, "alice", &mut session(), &sql) {
        Ok(SqlOutcome::Query(q)) => q.rows.len(),
        other => panic!("{sql}: {other:?}"),
    }
}

/// 保存される式・本文は定義の時点で拒否し、定義を残さない（D2）。
#[test]
// intentional: docs/design/system-catalog-tenant-boundary.md
fn persisted_expressions_and_bodies_reject_reg_types_at_definition() {
    let (core, _g) = d2_world("reg-d2-define");
    ok_as(
        &core,
        "alice",
        "CREATE FUNCTION noop() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$",
    );
    let r = "'int4'::regtype::text";
    let sql_fn =
        |body: &str| format!("CREATE FUNCTION g() RETURNS TEXT LANGUAGE sql AS $$ {body} $$");
    let pl_fn =
        |body: &str| format!("CREATE FUNCTION g() RETURNS TEXT LANGUAGE plpgsql AS $$ {body} $$");
    let cases = [
        // 式の文法が先に拒否する形（matview の FROM あり・なしは本文の形の `42601`）。
        (format!("CREATE MATERIALIZED VIEW m AS SELECT id, {r} AS c FROM t"), "42601"),
        (format!("CREATE MATERIALIZED VIEW m AS SELECT {r} AS c"), "42601"),
        (format!("CREATE VIEW w AS SELECT {r} AS c"), "42601"),
        (format!("CREATE TABLE c (id BIGINT PRIMARY KEY, v TEXT CHECK (v <> {r}))"), "0A000"),
        (format!("CREATE TABLE c (id BIGINT PRIMARY KEY, v TEXT DEFAULT {r})"), "0A000"),
        (format!("CREATE TABLE c (id BIGINT PRIMARY KEY, v TEXT GENERATED ALWAYS AS ({r}) STORED)"), "0A000"),
        (format!("CREATE INDEX i ON t (({r}))"), "0A000"),
        (format!("CREATE INDEX i ON t (v) WHERE v <> {r}"), "0A000"),
        (format!("CREATE POLICY p ON t USING (v <> {r})"), "0A000"),
        (format!("CREATE POLICY p ON t FOR INSERT WITH CHECK (v <> {r})"), "0A000"),
        (format!("CREATE TRIGGER g BEFORE INSERT ON s.t FOR EACH ROW WHEN (NEW.v <> {r}) EXECUTE FUNCTION noop()"), "0A000"),
        ("CREATE FUNCTION g(x TEXT) RETURNS TEXT AS x::regtype::text".to_string(), "0A000"),
        ("CREATE FUNCTION g(x TEXT) RETURNS TEXT AS CAST(x AS regtype)::text".to_string(), "0A000"),
        (sql_fn(&format!("SELECT {r}")), "0A000"),
        (sql_fn("SELECT CAST('int4' AS regtype)::text"), "0A000"),
        (pl_fn(&format!("BEGIN RETURN {r}; END")), "0A000"),
        (pl_fn(&format!("DECLARE a TEXT; BEGIN a := {r}; RETURN a; END")), "0A000"),
        (pl_fn(&format!("DECLARE a TEXT; BEGIN SELECT {r} INTO a; RETURN a; END")), "0A000"),
        (format!("CREATE FUNCTION g() RETURNS TEXT LANGUAGE sql RETURN {r}"), "0A000"),
        (format!("CREATE FUNCTION g() RETURNS TEXT LANGUAGE sql BEGIN ATOMIC SELECT {r}; END"), "0A000"),
        (format!("CREATE FUNCTION g() RETURNS TABLE (c TEXT) LANGUAGE sql AS $$ SELECT {r} $$"), "0A000"),
        (format!("CREATE FUNCTION g() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.v := {r}; RETURN NEW; END $$"), "0A000"),
    ];
    for (sql, want) in &cases {
        assert_eq!(code(&core, sql), *want, "{sql}");
    }
    // どれも保存されていない。
    assert_eq!(code(&core, "DROP FUNCTION g"), "42883");
    // 列の別名・文字列の中身はキャストではないので定義できる。
    ok_as(
        &core,
        "alice",
        "CREATE FUNCTION h() RETURNS TEXT LANGUAGE sql AS $$ SELECT 'x::regtype' $$",
    );
}

/// 本体の中の文は、定義の検査が見えない文字列実行と `DO` でも実行時に拒否し、何も書かない（D2）。
#[test]
// intentional: docs/design/system-catalog-tenant-boundary.md
fn routine_and_do_bodies_cannot_resolve_reg_types_at_runtime() {
    let (core, _g) = d2_world("reg-d2-run");
    // 永続ルーチンは作成したセッションから呼ぶ。
    let mut s = session();
    let mut create = |sql: &str| {
        exec_in(&core, "alice", &mut s, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    };
    let dynamic = "EXECUTE 'SELECT ''int4''::regtype::text' INTO a";
    create(&format!("CREATE FUNCTION g() RETURNS TEXT LANGUAGE plpgsql AS $$ DECLARE a TEXT; BEGIN {dynamic}; RETURN a; END $$"),
    );
    create(&format!("CREATE FUNCTION tf() RETURNS trigger LANGUAGE plpgsql AS $$ DECLARE a TEXT; BEGIN {dynamic}; NEW.v := a; RETURN NEW; END $$"),
    );
    create("CREATE TRIGGER tr BEFORE INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION tf()");
    for sql in [
        "SELECT g()".to_string(),
        "SELECT g(), 'int4'::regtype".to_string(),
        "INSERT INTO s.t (id, v) VALUES (1, 'y')".to_string(),
        "DO $$ DECLARE a TEXT; BEGIN a := 'int4'::regtype::text; INSERT INTO t (id, v) VALUES (9, a); END $$".to_string(),
        "DO $$ DECLARE a TEXT; BEGIN SELECT 'int4'::regtype::text INTO a; INSERT INTO t (id, v) VALUES (9, a); END $$".to_string(),
        format!("DO $$ DECLARE a TEXT; BEGIN {dynamic}; INSERT INTO t (id, v) VALUES (9, a); END $$"),
    ] {
        let err = exec_in(&core, "alice", &mut s, &sql).expect_err(&sql);
        assert_eq!(err.wire_code(), "0A000", "{sql}");
    }
    assert_eq!(row_count(&core, "t"), 1);
    assert_eq!(row_count(&core, "s.t"), 0);
    // 本体を抜ければ、同じスレッドの通常の SELECT は解決できる。
    assert_eq!(show(&core, "SELECT 'int4'::regtype"), "integer");
}

/// 1 回限りの書き込みの文は、式・読み側・`RETURNING` のどこに置いても拒否し、何も書かない（D2）。
#[test]
// intentional: docs/design/system-catalog-tenant-boundary.md
fn writing_statements_reject_reg_types() {
    let (core, _g) = d2_world("reg-d2-write");
    let r = "'int4'::regtype::text";
    for (sql, want) in [
        (format!("CREATE TABLE c AS SELECT {r} AS c"), "0A000"),
        ("CREATE TABLE c AS SELECT 'int4'::regtype AS c WITH NO DATA".to_string(), "0A000"),
        (format!("CREATE TABLE c AS SELECT {r} AS c FROM t"), "0A000"),
        (format!("INSERT INTO t (id, v) SELECT 9, {r}"), "0A000"),
        (format!("INSERT INTO t (id, v) SELECT id + 10, {r} FROM t"), "0A000"),
        (format!("UPDATE t SET v = 'y' WHERE v <> {r}"), "0A000"),
        (format!("UPDATE t SET v = 'y' WHERE id = 1 RETURNING {r}"), "0A000"),
        (format!("DELETE FROM t WHERE v <> {r}"), "0A000"),
        (format!("DELETE FROM t WHERE id = 1 RETURNING {r}"), "0A000"),
        (format!("MERGE INTO t USING (SELECT 1 AS k) AS s ON t.id = s.k WHEN MATCHED THEN UPDATE SET v = {r}"), "0A000"),
        (format!("MERGE INTO t USING (SELECT {r} AS k) AS s ON t.v = s.k WHEN MATCHED THEN DELETE"), "0A000"),
        // 書き込みを含む CTE との同居は、主クエリの形の `42601` が先。
        (format!("WITH w AS (INSERT INTO t (id, v) VALUES (9, 'z') RETURNING id) SELECT {r}"), "42601"),
        (format!("WITH w AS (INSERT INTO t (id, v) VALUES (9, 'z') RETURNING id) SELECT id, {r} FROM w"), "42601"),
    ] {
        assert_eq!(code(&core, &sql), want, "{sql}");
    }
    // 明示 Tx の CTAS も同じ。
    let mut s = session();
    let mut txn = core.new_session_transaction();
    core.execute_sql_in_txn(&ctx("alice"), &mut s, &mut txn, "BEGIN")
        .expect("begin");
    let sql = format!("CREATE TABLE c AS SELECT {r} AS c");
    let err = core
        .execute_sql_in_txn(&ctx("alice"), &mut s, &mut txn, &sql)
        .expect_err("ctas in txn");
    assert_eq!(err.wire_code(), "0A000");
    for sql in [
        format!("COPY (SELECT {r} FROM t) TO STDOUT"),
        format!("COPY (SELECT {r}) TO STDOUT"),
    ] {
        let got = core.begin_copy(&ctx("alice"), &session(), &sql);
        let code = got.err().map(|e| e.wire_code());
        assert!(matches!(code, Some("0A000" | "42601")), "{sql}: {code:?}");
    }
    assert_eq!(row_count(&core, "t"), 1);
    assert_eq!(code(&core, "SELECT c FROM c LIMIT 1"), "42P01");
}

/// 準備済み文（拡張クエリ。SQL の `PREPARE` は未対応）は解決結果を保存せず、実行のたびに解決し直す。
#[test]
fn prepared_statements_resolve_again_on_every_execution() {
    let (core, _g) = world("reg-prepared");
    for sql in [
        "CREATE SCHEMA a",
        "CREATE SCHEMA b",
        "CREATE TYPE a.mood AS ENUM ('x')",
        "CREATE TYPE b.mood AS ENUM ('x')",
    ] {
        ok_as(&core, "alice", sql);
    }
    let a = show(&core, "SELECT 'a.mood'::regtype::oid");
    let b = show(&core, "SELECT 'b.mood'::regtype::oid");
    let cell = |o: SqlOutcome| match o {
        SqlOutcome::Query(q) => format!("{:?}", q.rows.first().and_then(|r| r.cells.first())),
        other => panic!("query expected: {other:?}"),
    };
    let sql = "SELECT 'mood'::regtype::oid";
    let mut s = session();
    let prepared = core.parse_sql_prepared(sql).expect("parse");
    // 束縛は 1 回だけ。以後の実行は同じ束縛結果を使い回す。
    let parsed = core.bind_prepared(&prepared, &[]).expect("bind");
    for (path, want) in [("a", &a), ("b", &b), ("a", &a)] {
        exec_in(
            &core,
            "alice",
            &mut s,
            &format!("SET search_path TO {path}"),
        )
        .expect("set");
        let want = format!("Some(Oid({want}))");
        let extended = core
            .execute_parsed_in_session(&ctx("alice"), &mut s, &parsed)
            .expect("execute");
        assert_eq!(cell(extended), want, "{path}");
    }
}
