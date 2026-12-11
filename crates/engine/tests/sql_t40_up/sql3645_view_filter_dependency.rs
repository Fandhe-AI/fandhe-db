//! 集計の `FILTER` 内の副問い合わせだけが読む表をビューの依存に含める結合テスト
//! （TABLE-18 のポインタ。Issue #3645）。DROP・OR REPLACE・作成時の存在検査が `FILTER` 内の表を見る。

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::error_format::ClassifiedError;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn schema(name: &str) -> TableSchema {
    TableSchema::new(
        name,
        vec![
            ColumnDef::new("embedding", ColumnType::Vector(2), false),
            ColumnDef::new("n", ColumnType::BigInt, true),
        ],
    )
}

fn ctx() -> PolicyContext {
    PolicyContext::with_visibilities("t1", [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn setup() -> (EngineCore, PolicyContext, CleanupGuard) {
    let path = unique_db_path("sql3645-view-filter-dep");
    let storage = Storage::open(&path).expect("open storage");
    for t in ["ca", "cb", "cz", "cy"] {
        storage.create_table(&schema(t)).expect("create table");
    }
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    (core, ctx(), CleanupGuard(path))
}

fn run(core: &EngineCore, c: &PolicyContext, sql: &str) {
    core.execute_sql_in_session(c, &mut ddl_session(), sql)
        .unwrap_or_else(|e| panic!("sql={sql:?} should succeed: {e:?}"));
}

fn code(core: &EngineCore, c: &PolicyContext, sql: &str) -> String {
    match core.execute_sql_in_session(c, &mut ddl_session(), sql) {
        Ok(r) => panic!("sql={sql:?} should be rejected but returned {r:?}"),
        Err(e) => e.error_class().wire_code().to_string(),
    }
}

fn ddl_session() -> SessionState {
    let mut session = SessionState::default();
    session.allow_ddl();
    session
}

fn filter_view(filter: &str) -> String {
    format!("CREATE VIEW v AS SELECT count(*) FILTER (WHERE {filter}) AS c FROM ca")
}

#[test]
fn drop_table_read_only_inside_filter_is_restricted() {
    let cases = [
        "EXISTS (SELECT 1 FROM cz WHERE cz.n = ca.n)",
        "n IN (SELECT n FROM cz)",
        "n = (SELECT max(n) FROM cz)",
        "n = ANY (SELECT n FROM cz)",
        "NOT (n IN (SELECT n FROM cz))",
        "n = 1 OR n IN (SELECT n FROM cz)",
        "n IN (SELECT n FROM cb WHERE n IN (SELECT n FROM cz))",
    ];
    for f in cases {
        let (core, c, _g) = setup();
        run(&core, &c, &filter_view(f));
        assert_eq!(code(&core, &c, "DROP TABLE cz"), "2BP01", "filter={f}");
        run(&core, &c, "DROP VIEW v");
        run(&core, &c, "DROP TABLE cz");
    }
}

#[test]
fn second_aggregate_item_and_group_by_are_covered() {
    let (core, c, _g) = setup();
    run(
        &core,
        &c,
        "CREATE VIEW v AS SELECT n, count(*) AS a, count(*) FILTER (WHERE n IN (SELECT n FROM cz)) AS b FROM ca GROUP BY n",
    );
    assert_eq!(code(&core, &c, "DROP TABLE cz"), "2BP01");
}

#[test]
fn cascade_drops_the_view() {
    let (core, c, _g) = setup();
    run(&core, &c, &filter_view("n IN (SELECT n FROM cz)"));
    run(&core, &c, "DROP TABLE cz CASCADE");
    assert_eq!(code(&core, &c, "DROP VIEW v"), "42P01");
}

#[test]
fn drop_view_read_only_inside_filter_is_restricted() {
    let (core, c, _g) = setup();
    run(&core, &c, "CREATE VIEW w AS SELECT n FROM cz");
    run(&core, &c, &filter_view("n IN (SELECT n FROM w)"));
    assert_eq!(code(&core, &c, "DROP VIEW w"), "2BP01");
}

#[test]
fn unrelated_table_drop_is_not_blocked() {
    let (core, c, _g) = setup();
    run(&core, &c, &filter_view("n IN (SELECT n FROM cz)"));
    run(&core, &c, "DROP TABLE cy");
}

#[test]
fn missing_filter_table_is_rejected_at_creation() {
    let (core, c, _g) = setup();
    assert_eq!(
        code(&core, &c, &filter_view("n IN (SELECT n FROM nope)")),
        "42P01"
    );
}

#[test]
fn unlistable_filter_subquery_does_not_block_unrelated_ddl() {
    let (core, c, _g) = setup();
    run(
        &core,
        &c,
        &filter_view("n IN (SELECT x.n FROM (SELECT n FROM cz) x)"),
    );
    run(&core, &c, "DROP TABLE cy");
    run(&core, &c, "DROP VIEW v");
}
