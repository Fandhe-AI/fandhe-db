//! JOIN の順位付け窓関数の本文の選択リストに併せる式（pgjdbc `getColumns` の形）の結合テスト
//! （SQL-64・SQL-67・Issue #4533、親 #3562）。ポインタ: RLS-10。
//! 受理する形の期待値は PostgreSQL 17.11 の実機
//! （`scripts/pg17_compare/srf_call_forms/window_join_expr.scn`）と照合した固定値。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::result_limits::ResultLimits;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::{Cell, ColumnMeta, QueryResult};
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::sql3737_txn_update_delete_triggers::{auto, ddl_session};
use crate::sql3782_common::{acl_session, owner_session};
use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn session() -> SessionState {
    let mut session = SessionState::default();
    session.allow_ddl();
    session.bind_database_name(Some("app_db"));
    session
}

fn run(core: &EngineCore, tenant: &str, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_session(&ctx(tenant), &mut session(), sql)
}

fn exec(core: &EngineCore, tenant: &str, sql: &str) {
    run(core, tenant, sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn query(core: &EngineCore, tenant: &str, sql: &str) -> QueryResult {
    match run(core, tenant, sql).unwrap_or_else(|e| panic!("{sql}: {e}")) {
        SqlOutcome::Query(r) => r,
        other => panic!("expected Query outcome for {sql}, got {other:?}"),
    }
}

fn rows(core: &EngineCore, tenant: &str, sql: &str) -> Vec<Vec<Cell>> {
    query(core, tenant, sql)
        .rows
        .into_iter()
        .map(|r| r.cells)
        .collect()
}

fn columns(core: &EngineCore, sql: &str) -> Vec<(String, String)> {
    query(core, "alice", sql)
        .columns
        .iter()
        .map(|c| match c {
            ColumnMeta::Scalar { name, ty } => (name.clone(), format!("{ty:?}")),
            other => (format!("{other:?}"), String::new()),
        })
        .collect()
}

/// 拒否の SQLSTATE。文言に内部名（制御文字）が出ないことも確かめる。
fn code(core: &EngineCore, tenant: &str, sql: &str) -> &'static str {
    match run(core, tenant, sql) {
        Ok(o) => panic!("{sql}: unexpectedly accepted: {o:?}"),
        Err(e) => {
            assert!(!e.to_string().contains('\u{1}'), "{sql}: {e}");
            e.wire_code()
        }
    }
}

fn i(n: i64) -> Cell {
    Cell::SignedInteger(n)
}

fn n(n: u64) -> Cell {
    Cell::Integer(n)
}

fn t(s: &str) -> Cell {
    Cell::Text(s.to_string())
}

fn b(v: bool) -> Cell {
    Cell::Bool(v)
}

const NULL: Cell = Cell::Null;

/// `pg_namespace`・`pg_class`・`pg_attribute`・`pg_type` の代わりの表。
const SCHEMA: [&str; 8] = [
    "CREATE TABLE ns (id int PRIMARY KEY, nspname text)",
    "CREATE TABLE cls (id int PRIMARY KEY, nsid int, relname text)",
    "CREATE TABLE typ (id int PRIMARY KEY, typtype text, typnotnull boolean NOT NULL)",
    "CREATE TABLE att (id int PRIMARY KEY, relid int, attname text, attnum int, typid int, \
     attnotnull boolean NOT NULL, attidentity text, attgenerated text)",
    "INSERT INTO ns VALUES (1, 'public')",
    "INSERT INTO cls VALUES (1, 1, 't1'), (2, 1, 't2')",
    "INSERT INTO typ VALUES (1, 'b', false), (2, 'd', true), (3, 'd', false)",
    "INSERT INTO att VALUES (1, 1, 'a', 1, 1, true, '', ''), (2, 1, 'b', 2, 2, false, 'a', NULL), \
     (3, 1, 'c', 3, 3, false, NULL, 's'), (4, 2, 'd', 5, 1, false, ' ', '')",
];

fn open_with(f: impl FnOnce(EngineCore) -> EngineCore) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path("sql4533-window-expr");
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = f(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    for sql in SCHEMA {
        exec(&core, "alice", sql);
    }
    (core, guard)
}

fn open() -> (EngineCore, CleanupGuard) {
    open_with(|c| c)
}

const JOINS: &str = "FROM ns n JOIN cls c ON (c.nsid = n.id) JOIN att a ON (a.relid = c.id) \
                     JOIN typ t ON (a.typid = t.id)";

/// pgjdbc 42.7.8 `getColumns` の本文の選択リスト（カタログ固有の型と `pg_get_expr` を除く）。
const ITEMS: &str = "current_database() AS current_database, n.nspname, c.relname, a.attname, \
     a.attnotnull OR (t.typtype = 'd' AND t.typnotnull) AS attnotnull, \
     row_number() OVER (PARTITION BY a.relid ORDER BY a.attnum) AS attnum, \
     nullif(a.attidentity, '') as attidentity, nullif(a.attgenerated, '') as attgenerated, \
     t.typtype";

fn get_columns() -> String {
    format!(
        "SELECT * FROM (SELECT {ITEMS} {JOINS}) c WHERE true AND attname LIKE '%' \
         ORDER BY nspname,c.relname,attnum"
    )
}

fn get_columns_rows() -> Vec<Vec<Cell>> {
    let row = |rel: &str, name: &str, nn: bool, num: u64, identity: Cell, generated: Cell, ty| {
        vec![
            t("app_db"),
            t("public"),
            t(rel),
            t(name),
            b(nn),
            n(num),
            identity,
            generated,
            t(ty),
        ]
    };
    vec![
        row("t1", "a", true, 1, NULL, NULL, "b"),
        row("t1", "b", true, 2, t("a"), NULL, "d"),
        row("t1", "c", false, 3, NULL, t("s"), "d"),
        row("t2", "d", false, 1, t(" "), NULL, "b"),
    ]
}

#[test]
fn get_columns_shape_matches_postgres() {
    let (core, _g) = open();
    assert_eq!(rows(&core, "alice", &get_columns()), get_columns_rows());
    let inner = format!("SELECT {ITEMS} {JOINS} ORDER BY a.id");
    assert_eq!(rows(&core, "alice", &inner), get_columns_rows());
    let meta = columns(&core, &get_columns());
    let expected = [
        ("current_database", "Text"),
        ("nspname", "Text"),
        ("relname", "Text"),
        ("attname", "Text"),
        ("attnotnull", "Boolean"),
        ("attnum", ""),
        ("attidentity", "Text"),
        ("attgenerated", "Text"),
        ("typtype", "Text"),
    ];
    for (got, (name, ty)) in meta.iter().zip(expected) {
        assert!(got.0.contains(name), "{meta:?}");
        assert!(got.1.contains(ty), "{meta:?}");
    }
    assert_eq!(meta.len(), expected.len());
    // 本文の結果と派生表の結果は同じ列になる。
    assert_eq!(columns(&core, &inner), meta);
}

/// 別名の無い項目の列名、`LIMIT`・`OFFSET`、列を読まない式だけの形、外側の `WHERE`。
#[test]
fn default_names_slicing_and_outer_filters() {
    let (core, _g) = open();
    let from = "FROM att a JOIN typ t ON a.typid = t.id";
    let sql = format!(
        "SELECT a.attnotnull OR (t.typtype = 'd' AND t.typnotnull), nullif(a.attname, 'b'), \
         current_database(), row_number() OVER (ORDER BY a.id) {from} ORDER BY a.id LIMIT 2 OFFSET 1"
    );
    assert_eq!(
        rows(&core, "alice", &sql),
        vec![
            vec![b(true), NULL, t("app_db"), n(2)],
            vec![b(false), t("c"), t("app_db"), n(3)],
        ]
    );
    assert_eq!(
        columns(&core, &sql)
            .iter()
            .map(|c| c.0.clone())
            .take(3)
            .collect::<Vec<_>>(),
        ["?column?", "nullif", "current_database"]
    );
    let sql = format!("SELECT current_database(), row_number() OVER () {from}");
    assert_eq!(
        rows(&core, "alice", &sql),
        (1..=4).map(|k| vec![t("app_db"), n(k)]).collect::<Vec<_>>()
    );
    let sql = format!(
        "SELECT x.id, x.r FROM (SELECT a.id, a.attnotnull OR (t.typtype = 'd' AND t.typnotnull) \
         AS r, row_number() OVER (ORDER BY a.id) AS n {from}) x WHERE x.r = true ORDER BY x.r, x.id"
    );
    assert_eq!(
        rows(&core, "alice", &sql),
        vec![vec![i(1), b(true)], vec![i(2), b(true)]]
    );
}

/// 外部結合で NULL 埋めされた側は、`NOT NULL` の列でも 3 値論理の不明になる。
#[test]
fn null_extended_rows_use_three_valued_logic() {
    let (core, _g) = open();
    for q in [
        "CREATE TABLE typ2 (id int PRIMARY KEY, typtype text, typnotnull boolean NOT NULL)",
        "INSERT INTO typ2 VALUES (2, 'd', true)",
        "CREATE TABLE att2 (id int PRIMARY KEY, typid int, attname text, attnotnull boolean NOT NULL)",
        "INSERT INTO att2 VALUES (2, 2, 'b', false)",
    ] {
        exec(&core, "alice", q);
    }
    let sql = "SELECT a.id, a.attnotnull OR (t.typtype = 'd' AND t.typnotnull) AS r, \
               t.typnotnull OR (a.attidentity = '' AND a.attnotnull) AS s, \
               nullif(t.typtype, 'd') AS u, row_number() OVER (ORDER BY a.id) AS n \
               FROM att a LEFT JOIN typ2 t ON a.typid = t.id ORDER BY a.id";
    assert_eq!(
        rows(&core, "alice", sql),
        vec![
            vec![i(1), b(true), b(true), NULL, n(1)],
            vec![i(2), b(true), b(true), NULL, n(2)],
            vec![i(3), NULL, NULL, NULL, n(3)],
            vec![i(4), NULL, NULL, NULL, n(4)],
        ]
    );
    let sql = "SELECT t.id, a.attnotnull OR (t.typtype = 'd' AND a.attnotnull) AS r, \
               nullif(a.attname, 'b'), row_number() OVER (ORDER BY t.id) AS n \
               FROM typ t LEFT JOIN att2 a ON a.typid = t.id ORDER BY t.id";
    assert_eq!(
        rows(&core, "alice", sql),
        vec![
            vec![i(1), NULL, NULL, n(1)],
            vec![i(2), b(false), NULL, n(2)],
            vec![i(3), NULL, NULL, n(3)],
        ]
    );
}

/// `x`・`y = 'd'`・`z` の 27 通りすべて。偽 < 不明 < 真 の順で、AND は小さい方、OR は大きい方。
#[test]
fn boolean_form_covers_all_three_valued_combinations() {
    let (core, _g) = open();
    exec(
        &core,
        "alice",
        "CREATE TABLE e (id int PRIMARY KEY, x boolean, y text, z boolean)",
    );
    let literal = |v: Option<bool>| v.map_or("NULL".to_string(), |v| v.to_string());
    let values = [Some(false), None, Some(true)];
    let mut expected = Vec::new();
    let mut inserts = Vec::new();
    for x in 0..3usize {
        for y in 0..3usize {
            for z in 0..3usize {
                let id = inserts.len() + 1;
                let text = ["'b'", "NULL", "'d'"][y];
                inserts.push(format!(
                    "({id}, {}, {text}, {})",
                    literal(values[x]),
                    literal(values[z])
                ));
                let rank = x.max(y.min(z));
                expected.push(vec![
                    i(id as i64),
                    values[rank].map_or(NULL, Cell::Bool),
                    n(id as u64),
                ]);
            }
        }
    }
    exec(
        &core,
        "alice",
        &format!("INSERT INTO e VALUES {}", inserts.join(", ")),
    );
    let sql =
        "SELECT e.id, e.x OR (e.y = 'd' AND e.z) AS r, row_number() OVER (ORDER BY e.id) AS n \
               FROM e JOIN e AS g ON e.id = g.id ORDER BY e.id";
    assert_eq!(rows(&core, "alice", sql), expected);
}

/// 原文に無い式の形・窓の無い形・式を指す `ORDER BY`・裸の予約語は、従来の応答のまま。
// tracked: #4533
#[test]
fn other_expression_forms_stay_rejected() {
    let (core, _g) = open();
    let from = "FROM att a JOIN typ t ON a.typid = t.id";
    let window = "row_number() OVER (ORDER BY a.id)";
    for item in [
        "a.attnotnull OR t.typnotnull",
        "a.attnotnull AND t.typnotnull",
        "a.attnotnull OR t.typtype = 'd' AND t.typnotnull",
        "a.attnotnull OR (t.typtype = 'd' OR t.typnotnull)",
        "a.attnotnull OR (t.typtype <> 'd' AND t.typnotnull)",
        "a.attnotnull OR (t.typtype = a.attname AND t.typnotnull)",
        "(a.attnotnull OR (t.typtype = 'd' AND t.typnotnull))",
        "true OR (t.typtype = 'd' AND t.typnotnull)",
        "a.attnotnull OR (t.typtype = 'd' AND false)",
        "a.attnotnull OR (null = 'd' AND t.typnotnull)",
        "nullif(a.attname, t.typtype)",
        "nullif(true, 'a')",
        "nullif(a.attname, null)",
        "nullif(nullif(a.attname, 'a'), 'b')",
        "lower(a.attname)",
        "CASE WHEN a.attnotnull THEN a.attname END",
        "a.attnum + 1",
        "current_database() = 'app_db'",
    ] {
        let sql = format!("SELECT {item}, {window} {from}");
        assert_eq!(code(&core, "alice", &sql), "42601", "{sql}");
    }
    // 裸の予約語は式の列にしない（応答は後続の組み込みの経路のまま）。
    for (item, expected) in [
        ("user OR (t.typtype = 'd' AND t.typnotnull)", "0A000"),
        ("nullif(user, 'a')", "42601"),
    ] {
        let sql = format!("SELECT {item}, {window} {from}");
        assert_eq!(code(&core, "alice", &sql), expected, "{sql}");
    }
    for sql in [
        // 窓を持たない JOIN。
        format!("SELECT a.attnotnull OR (t.typtype = 'd' AND t.typnotnull) {from}"),
        format!("SELECT nullif(a.attname, 'a') {from}"),
        // 単一表の本文。
        "SELECT attnotnull OR (attname = 'a' AND attnotnull), row_number() OVER (ORDER BY id) \
         FROM att"
            .to_string(),
        // 式の列を指す `ORDER BY`（列名が読む列と同じ形を含む）。
        format!(
            "SELECT a.attnotnull OR (t.typtype = 'd' AND t.typnotnull) AS attnotnull, {window} \
             {from} ORDER BY attnotnull"
        ),
        format!("SELECT nullif(a.attname, 'a') AS attname, {window} {from} ORDER BY attname"),
        format!("SELECT current_database(), {window} {from} ORDER BY 1"),
    ] {
        assert_eq!(code(&core, "alice", &sql), "42601", "{sql}");
    }
}

/// 型の合わない列は固定の `0A000`、無い列は `42703`。文言に内部名を出さない。
// tracked: #4533
#[test]
fn operand_types_and_names_are_checked() {
    let (core, _g) = open();
    exec(
        &core,
        "alice",
        "CREATE TABLE ty (id int PRIMARY KEY, c char(3), v varchar(5), a text[], n int, ok boolean)",
    );
    let window = "row_number() OVER (ORDER BY ty.id)";
    let from = "FROM ty JOIN att ON ty.id = att.id";
    for item in [
        "nullif(ty.c, '')",
        "nullif(ty.v, '')",
        "nullif(ty.a, '')",
        "nullif(ty.n, '1')",
        "nullif(ty.id, '1')",
        "ty.n OR (att.attname = 'd' AND ty.ok)",
        "ty.ok OR (ty.c = 'd' AND ty.ok)",
        "ty.ok OR (ty.a = 'd' AND ty.ok)",
        "ty.ok OR (att.attname = 'd' AND ty.n)",
    ] {
        let sql = format!("SELECT {item}, {window} {from}");
        assert_eq!(code(&core, "alice", &sql), "0A000", "{sql}");
    }
    let sql = format!("SELECT nullif(ty.missing, ''), {window} {from}");
    assert_eq!(code(&core, "alice", &sql), "42703");
}

#[test]
fn other_tenants_rows_never_change_the_result() {
    let (core, _g) = open();
    for tenant in ["bob", "carol"] {
        for sql in [
            "INSERT INTO ns VALUES (9, 'hidden')",
            "INSERT INTO cls VALUES (9, 1, 't0')",
            "INSERT INTO typ VALUES (9, 'd', true)",
            "INSERT INTO att VALUES (9, 1, 'h', 0, 3, true, 'h', 'h')",
        ] {
            exec(&core, tenant, sql);
        }
    }
    assert_eq!(rows(&core, "alice", &get_columns()), get_columns_rows());
    assert!(rows(&core, "bob", &get_columns()).is_empty());
}

#[test]
fn privileges_and_row_policies_cover_columns_read_by_expressions() {
    let path = unique_db_path("sql4533-window-expr-acl");
    let _g = CleanupGuard(path.clone());
    let core = EngineCore::from_storage(
        Storage::open(&path).expect("open storage"),
        Box::new(CpuScalarProvider),
    );
    let mut ddl = ddl_session();
    for q in ["CREATE ROLE ra", "CREATE ROLE rb"].iter().chain(&SCHEMA) {
        auto(&core, "alice", &mut ddl, q);
    }
    let grant = |q: &str| {
        auto(&core, "alice", &mut owner_session(), q);
    };
    // `typ` の列は式の中だけで読む。
    let sql = "SELECT a.attname, a.attnotnull OR (t.typtype = 'd' AND t.typnotnull) AS r, \
               row_number() OVER (ORDER BY a.id) AS n FROM att a JOIN typ t ON a.typid = t.id \
               ORDER BY a.id";
    let as_rb = || core.execute_sql_in_session(&ctx("alice"), &mut acl_session(), sql);
    grant("GRANT SELECT ON att TO rb");
    assert_eq!(as_rb().expect_err("no grant on typ").wire_code(), "42501");
    // 列単位の付与は、式の中だけで読む列が欠けると通らず、全列に付与すると通る。
    grant("GRANT SELECT (id, typtype) ON typ TO rb");
    assert_eq!(as_rb().expect_err("column grant").wire_code(), "42501");
    grant("GRANT SELECT (typnotnull) ON typ TO rb");
    as_rb().expect("grants on every column of the table");
    grant("GRANT SELECT ON typ TO rb");
    for q in [
        "ALTER TABLE typ ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY pt ON typ FOR SELECT USING (id < 3)",
    ] {
        grant(q);
    }
    let SqlOutcome::Query(got) = as_rb().expect("granted") else {
        panic!("expected rows");
    };
    let got: Vec<Vec<Cell>> = got.rows.into_iter().map(|r| r.cells).collect();
    assert_eq!(
        got,
        vec![
            vec![t("a"), b(true), n(1)],
            vec![t("b"), b(true), n(2)],
            vec![t("d"), b(false), n(3)],
        ]
    );
}

#[test]
fn result_row_limit_applies() {
    let (core, _g) = open_with(|c| c.with_result_limits(ResultLimits::new(4)));
    assert_eq!(rows(&core, "alice", &get_columns()).len(), 4);
    for tenant in ["bob", "carol"] {
        exec(
            &core,
            tenant,
            "INSERT INTO att VALUES (20, 1, 'x', 9, 1, true, '', '')",
        );
    }
    assert_eq!(rows(&core, "alice", &get_columns()).len(), 4);
    exec(
        &core,
        "alice",
        "INSERT INTO att VALUES (7, 1, 'y', 9, 1, true, '', '')",
    );
    assert_eq!(code(&core, "alice", &get_columns()), "54000");
}

/// 明示の Tx は自分の書き込みを読む。cursor と `EXPLAIN` は受理しない。
// tracked: #4533
#[test]
fn transactions_and_other_entry_points() {
    let (core, _g) = open();
    let mut session = session();
    let mut txn = core.new_session_transaction();
    let mut step = |sql: &str| core.execute_sql_in_txn(&ctx("alice"), &mut session, &mut txn, sql);
    step("BEGIN").expect("begin");
    step("INSERT INTO att VALUES (5, 2, 'e', 6, 2, false, 'a', 'b')").expect("insert");
    let mut own = get_columns_rows();
    own.push(vec![
        t("app_db"),
        t("public"),
        t("t2"),
        t("e"),
        b(true),
        n(2),
        t("a"),
        t("b"),
        t("d"),
    ]);
    let cells = |o: SqlOutcome| match o {
        SqlOutcome::Query(r) => r.rows.into_iter().map(|r| r.cells).collect::<Vec<_>>(),
        other => panic!("expected rows, got {other:?}"),
    };
    assert_eq!(cells(step(&get_columns()).expect("read")), own);
    let err = step(&format!("DECLARE cur CURSOR FOR {}", get_columns())).expect_err("cursor");
    assert_eq!(err.wire_code(), "42601", "{err}");
    assert!(!err.to_string().contains('\u{1}'), "{err}");
    step("ROLLBACK").expect("rollback");
    step("BEGIN").expect("begin");
    step("CREATE TABLE extra (id int PRIMARY KEY)").expect("ddl");
    assert_eq!(
        cells(step(&get_columns()).expect("read after ddl")),
        get_columns_rows()
    );
    step("ROLLBACK").expect("rollback");
    for sql in [
        format!("EXPLAIN {}", get_columns()),
        format!("EXPLAIN SELECT {ITEMS} {JOINS}"),
    ] {
        assert_eq!(code(&core, "alice", &sql), "42601", "{sql}");
    }
}

/// ほかの文脈に置いた本文は受理しない。`count(*)` と `array_agg` は派生表の外側の集計として受ける。
// tracked: #4533
#[test]
fn other_contexts_stay_rejected() {
    let (core, _g) = open();
    exec(
        &core,
        "alice",
        "CREATE TABLE sink (a text, b boolean, c int)",
    );
    let body = "SELECT current_database() AS d, a.attnotnull OR (t.typtype = 'd' AND t.typnotnull) \
                AS r, row_number() OVER (ORDER BY a.id) AS n FROM att a JOIN typ t ON a.typid = t.id";
    let derived = format!("SELECT * FROM ({body}) s");
    for sql in [
        format!("CREATE VIEW v AS {body}"),
        format!("CREATE VIEW v AS {derived}"),
        format!("CREATE MATERIALIZED VIEW m AS {body}"),
        format!("CREATE MATERIALIZED VIEW m AS {derived}"),
        format!("CREATE TABLE c AS {body}"),
        format!("CREATE TABLE c AS {derived}"),
        format!("INSERT INTO sink {body}"),
        format!("INSERT INTO sink {derived}"),
        format!("WITH w AS ({body}) SELECT * FROM w"),
        format!("WITH w AS ({derived}) SELECT * FROM w"),
        format!("{body} UNION ALL {body}"),
        format!("{derived} UNION ALL {derived}"),
        format!("SELECT * FROM att x, LATERAL ({body}) s"),
        format!("SELECT * FROM att x WHERE EXISTS ({body})"),
        format!("SELECT * FROM att x WHERE x.id IN (SELECT s.n FROM ({body}) s)"),
        format!("SELECT (SELECT s.n FROM ({body}) s LIMIT 1) FROM att"),
    ] {
        assert_eq!(code(&core, "alice", &sql), "42601", "{sql}");
    }
    for sql in [
        format!("SELECT * FROM ({derived}) s2"),
        format!("SELECT * FROM att x JOIN ({body}) s ON x.id = s.n"),
    ] {
        assert_eq!(code(&core, "alice", &sql), "0A000", "{sql}");
    }
    assert_eq!(
        rows(&core, "alice", &format!("SELECT count(*) FROM ({body}) s")),
        vec![vec![n(4)]]
    );
}
