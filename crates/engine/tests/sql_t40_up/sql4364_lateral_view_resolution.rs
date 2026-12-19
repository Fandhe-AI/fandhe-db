//! LATERAL・相関副問い合わせを含むビューの作成時の解決（Issue #4364。SQL-62 (7)・TABLE-18・RLS-10）。
//! 修飾形へ解決して保存するので、基表への `ADD COLUMN` で結果が変わらない。解決できない形は固定文言の `0A000`。

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::recovery::required_op_id::OperationId;
use engine::row_codec::Value;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::{Cell, QueryResult};
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

/// 外側の表。
const OUTER: &str = "docs";
/// LATERAL の内側だけが読む表（ビューの依存関係の検査に使う）。
const INNER: &str = "other";

fn schema(name: &str) -> TableSchema {
    TableSchema::new(
        name,
        vec![
            ColumnDef::new("embedding", ColumnType::Vector(2), false),
            ColumnDef::new("lang", ColumnType::Text, false),
            ColumnDef::new("body", ColumnType::Text, false),
        ],
    )
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn insert_row(
    storage: &Storage,
    table: &str,
    tenant: &str,
    id: u64,
    lang: &str,
    visibility: Visibility,
) {
    engine::tenant::insert_typed_row(
        storage,
        table,
        &ctx(tenant),
        id,
        visibility,
        &[
            Value::Vector(vec![id as f32, 0.0]),
            Value::Text(lang.to_string()),
            Value::Text("b".to_string()),
        ],
        &OperationId::parse(&format!("seed-{table}-{id}")).expect("valid operation id"),
    )
    .expect("insert row");
}

/// docs: alice は public 2 件（ja）・private 1 件（ja）、bob は public 1 件（en）、carol は private 1 件（ja）。
/// other: alice は private 1 件（ja）、bob は public 1 件（ja）、carol は public 1 件（en）・private 1 件（ja）。
/// public は全テナントに見え、private は所有者だけに見える。
fn open() -> (EngineCore, CleanupGuard) {
    let path = unique_db_path("sql4364-view-resolution");
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    storage.create_table(&schema(OUTER)).expect("create docs");
    storage.create_table(&schema(INNER)).expect("create other");
    for (id, tenant, lang, vis) in [
        (1u64, "alice", "ja", Visibility::Public),
        (2, "alice", "ja", Visibility::Public),
        (3, "alice", "ja", Visibility::Private),
        (4, "bob", "en", Visibility::Public),
        (5, "carol", "ja", Visibility::Private),
    ] {
        insert_row(&storage, OUTER, tenant, id, lang, vis);
    }
    for (id, tenant, lang, vis) in [
        (11u64, "alice", "ja", Visibility::Private),
        (12, "bob", "ja", Visibility::Public),
        (13, "carol", "en", Visibility::Public),
        (14, "carol", "ja", Visibility::Private),
    ] {
        insert_row(&storage, INNER, tenant, id, lang, vis);
    }
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        guard,
    )
}

fn ddl(core: &EngineCore, tenant: &str, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    let mut session = SessionState::default();
    session.allow_ddl();
    core.execute_sql_in_session(&ctx(tenant), &mut session, sql)
}

fn query(core: &EngineCore, tenant: &str, sql: &str) -> Result<QueryResult, SqlSurfaceError> {
    let mut session = SessionState::default();
    match core.execute_sql_in_session(&ctx(tenant), &mut session, sql)? {
        SqlOutcome::Query(r) => Ok(r),
        other => panic!("expected Query for {sql}, got {other:?}"),
    }
}

fn code(result: Result<impl std::fmt::Debug, SqlSurfaceError>, sql: &str) -> String {
    result.expect_err(sql).wire_code().to_string()
}

/// 行ごとのセル（行 ID は結合結果では意味を持たないため比較に含めない）。
fn cells(r: &QueryResult) -> Vec<Vec<Cell>> {
    r.rows.iter().map(|x| x.cells.clone()).collect()
}

fn view_rows(core: &EngineCore, view: &str) -> Vec<Vec<Cell>> {
    let sql = format!("SELECT * FROM {view} ORDER BY did, tl LIMIT 100");
    cells(&query(core, "alice", &sql).unwrap_or_else(|e| panic!("{sql}: {e}")))
}

/// 列が表に在るか（`SELECT <列> FROM <表>` が解決できるか）。
fn has_column(core: &EngineCore, table: &str, column: &str) -> bool {
    query(
        core,
        "alice",
        &format!("SELECT {column} FROM {table} LIMIT 1"),
    )
    .is_ok()
}

const J_BODY: &str = "SELECT d.id AS did, t.lang AS tl FROM docs d, docs2 e, LATERAL (SELECT lang FROM other x WHERE x.lang = d.lang AND x.body = j ORDER BY lang LIMIT 2) t LIMIT 100";

fn open_with_j() -> (EngineCore, CleanupGuard) {
    let (core, g) = open();
    ddl(&core, "alice", "ALTER TABLE docs ADD COLUMN j text").expect("add j");
    ddl(
        &core,
        "alice",
        "CREATE TABLE docs2 (embedding vector(2), lang text, body text)",
    )
    .expect("create docs2");
    (core, g)
}

/// 追加は「受理して結果が変わらない」か「固定文言の 0A000 で拒否して何も残さない」のどちらかに限る。
fn assert_accepted_unchanged_or_refused(core: &EngineCore, view: &str, sql: &str, table: &str) {
    let before = view_rows(core, view);
    match ddl(core, "alice", sql) {
        Ok(_) => assert!(has_column(core, table, "j"), "{sql}"),
        Err(e) => {
            assert_eq!(e.wire_code(), "0A000", "{sql}");
            assert!(!has_column(core, table, "j"), "{sql}");
        }
    }
    assert_eq!(view_rows(core, view), before, "{sql}");
}

#[test]
fn qualifier_collision_with_the_inner_relation_never_changes_the_result() {
    // 左側の別名 `x` が内側の別名 `x` と衝突する形（修飾形へ書き換えられない）。
    let (core, _g) = open_with_j();
    let body = "SELECT d.id AS did, t.lang AS tl FROM docs d, docs2 x, LATERAL (SELECT lang FROM other x WHERE x.body = j ORDER BY lang LIMIT 2) t LIMIT 100";
    if ddl(&core, "alice", &format!("CREATE VIEW v_c AS {body}")).is_err() {
        return;
    }
    assert_accepted_unchanged_or_refused(
        &core,
        "v_c",
        "ALTER TABLE docs2 ADD COLUMN j text",
        "docs2",
    );
}

#[test]
fn top_level_bare_names_never_change_the_result() {
    let (core, _g) = open_with_j();
    let body = "SELECT d.id AS did, t.lang AS tl FROM docs d, docs2 e, LATERAL (SELECT lang FROM other x WHERE x.lang = d.lang ORDER BY lang LIMIT 2) t WHERE j = 'zz' OR j IS NULL ORDER BY did, tl LIMIT 100";
    if ddl(&core, "alice", &format!("CREATE VIEW v_t AS {body}")).is_err() {
        return;
    }
    assert_accepted_unchanged_or_refused(
        &core,
        "v_t",
        "ALTER TABLE docs2 ADD COLUMN j text",
        "docs2",
    );
}

#[test]
fn correlated_subquery_view_forms_are_refused_and_nothing_is_rebound() {
    let (core, _g) = open_with_j();
    for (i, body) in [
        "SELECT d.id AS did FROM docs d WHERE EXISTS (SELECT 1 FROM other x WHERE x.body = d.j) LIMIT 100",
        "SELECT id AS did FROM docs WHERE EXISTS (SELECT 1 FROM other x WHERE x.body = j) LIMIT 100",
        "SELECT id AS did FROM docs WHERE id IN (SELECT id FROM other x WHERE x.body = j) LIMIT 100",
        "SELECT id AS did, (SELECT count(*) FROM other x WHERE x.body = j) AS n FROM docs LIMIT 100",
    ]
    .iter()
    .enumerate()
    {
        let sql = format!("CREATE VIEW c{i} AS {body}");
        assert_eq!(code(ddl(&core, "alice", &sql), &sql), "42601", "{sql}");
        assert!(query(&core, "alice", &format!("SELECT * FROM c{i} LIMIT 1")).is_err());
    }
    // 作成が拒否されるので、内側への同名列の追加は何も束縛し直さない。
    ddl(&core, "alice", "ALTER TABLE other ADD COLUMN j text").expect("add j to other");
}

#[test]
fn explicit_replace_resolves_the_replaced_body_too() {
    let (core, _g) = open_with_j();
    ddl(&core, "alice", "CREATE VIEW v_j AS SELECT d.id AS did, t.lang AS tl FROM docs d, LATERAL (SELECT lang FROM other x WHERE x.lang = d.lang ORDER BY lang LIMIT 2) t LIMIT 100").expect("create");
    ddl(
        &core,
        "alice",
        &format!("CREATE OR REPLACE VIEW v_j AS {J_BODY}"),
    )
    .expect("replace");
    let before = view_rows(&core, "v_j");
    ddl(&core, "alice", "ALTER TABLE docs2 ADD COLUMN j text").expect("add j");
    assert_eq!(view_rows(&core, "v_j"), before);
}
