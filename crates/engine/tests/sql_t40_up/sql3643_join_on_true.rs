//! 普通の JOIN の `ON true` の結合テスト（SQL-60・SQL-62・Issue #3643）。
//! ポインタ: TABLE-18・RLS-10。設計記録 `docs/design/multi-way-join.md`。
//!
//! 非修飾の `true` 1 葉の ON は、その名前の列が見えないときだけ定数の真（直積の段）として束縛する。
//! 列 `true` が見えるときは従来どおり列参照のまま。実機照合は未実施。

use engine::catalog::{ArrayElemType, ArrayType, ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::recovery::required_op_id::OperationId;
use engine::row_codec::{ArrayValue, Value};
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::{Cell, QueryResult};
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn schema(name: &str) -> TableSchema {
    TableSchema::new(
        name,
        vec![
            ColumnDef::new("embedding", ColumnType::Vector(2), false),
            ColumnDef::new(
                "arr",
                ColumnType::Array(ArrayType::new(ArrayElemType::Integer, 16).expect("array")),
                true,
            ),
        ],
    )
}

fn flags_schema() -> TableSchema {
    TableSchema::new(
        "flags",
        vec![
            ColumnDef::new("embedding", ColumnType::Vector(2), false),
            ColumnDef::new("true", ColumnType::Boolean, false),
        ],
    )
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn ints(v: &[i32]) -> Value {
    Value::Array(ArrayValue::Integer(v.iter().map(|x| Some(*x)).collect()))
}

fn insert(storage: &Storage, table: &str, tenant: &str, id: u64, vis: Visibility, extra: Value) {
    engine::tenant::insert_typed_row(
        storage,
        table,
        &ctx(tenant),
        id,
        vis,
        &[Value::Vector(vec![id as f32, 0.0]), extra],
        &OperationId::parse(&format!("seed-{table}-{id}")).expect("valid operation id"),
    )
    .expect("insert row");
}

/// docs・docs2: alice は public 1 件・private 1 件、bob は public 1 件、carol は private 1 件。
fn open() -> (EngineCore, CleanupGuard) {
    let path = unique_db_path("sql3643-join-on-true");
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    for t in ["docs", "docs2"] {
        storage.create_table(&schema(t)).expect("create table");
    }
    storage.create_table(&flags_schema()).expect("create flags");
    storage
        .create_table(&schema("empty_t"))
        .expect("create empty_t");
    for (t, base) in [("docs", 0u64), ("docs2", 100)] {
        for (i, tenant, vis, a) in [
            (1u64, "alice", Visibility::Public, vec![1, 2]),
            (2, "alice", Visibility::Private, vec![3]),
            (3, "bob", Visibility::Public, vec![4, 5]),
            (4, "carol", Visibility::Private, vec![6]),
        ] {
            insert(&storage, t, tenant, base + i, vis, ints(&a));
        }
    }
    for (id, v) in [(201u64, true), (202, false)] {
        insert(
            &storage,
            "flags",
            "alice",
            id,
            Visibility::Public,
            Value::Bool(v),
        );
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

fn cells(r: &QueryResult) -> Vec<Vec<Cell>> {
    r.rows.iter().map(|x| x.cells.clone()).collect()
}

fn same(core: &EngineCore, tenant: &str, a: &str, b: &str) -> usize {
    let ra = query(core, tenant, a).unwrap_or_else(|e| panic!("{tenant}: {a}: {e}"));
    let rb = query(core, tenant, b).unwrap_or_else(|e| panic!("{tenant}: {b}: {e}"));
    assert_eq!(cells(&ra), cells(&rb), "{tenant}: {a}");
    ra.rows.len()
}

const TENANTS: [&str; 3] = ["alice", "bob", "carol"];

#[test]
fn plain_join_on_true_equals_the_comma_form() {
    let (core, _g) = open();
    for t in TENANTS {
        for kw in ["JOIN", "INNER JOIN"] {
            let n = same(
                &core,
                t,
                &format!("SELECT d.id AS a, e.id AS b FROM docs d {kw} docs2 e ON true ORDER BY a, b LIMIT 100"),
                "SELECT d.id AS a, e.id AS b FROM docs d, docs2 e ORDER BY a, b LIMIT 100",
            );
            assert!(n > 0, "{t}");
        }
    }
}

#[test]
fn outer_joins_on_true_are_accepted() {
    let (core, _g) = open();
    for kw in ["LEFT", "RIGHT", "FULL"] {
        for t in TENANTS {
            let sql = format!(
                "SELECT d.id AS a, e.id AS b FROM docs d {kw} JOIN docs2 e ON true ORDER BY a, b LIMIT 100"
            );
            let r = query(&core, t, &sql).unwrap_or_else(|e| panic!("{t}: {sql}: {e}"));
            assert!(!r.rows.is_empty(), "{t}: {sql}");
            // 両側が非空なら NULL 補完は起きず、直積と同じ行数になる。
            let cross = query(
                &core,
                t,
                "SELECT d.id AS a, e.id AS b FROM docs d CROSS JOIN docs2 e ORDER BY a, b LIMIT 100",
            )
            .expect("cross");
            assert_eq!(r.rows.len(), cross.rows.len(), "{t}: {sql}");
        }
    }
    // 右が空の表でも、左は NULL 補完で残る。
    let r = query(
        &core,
        "bob",
        "SELECT d.id AS a, e.id AS b FROM docs d LEFT JOIN empty_t e ON true ORDER BY a LIMIT 100",
    )
    .expect("left join onto an empty right side");
    assert!(!r.rows.is_empty());
    assert!(r.rows.iter().all(|x| x.cells.get(1) == Some(&Cell::Null)));
}

const LAT_ON: &str = "SELECT d.id AS a, e.id AS b, u.x AS x FROM docs d JOIN docs2 e ON true JOIN LATERAL unnest(d.arr) AS u(x) ON true";
const LAT_COMMA: &str =
    "SELECT d.id AS a, e.id AS b, u.x AS x FROM docs d, docs2 e, LATERAL unnest(d.arr) AS u(x)";

#[test]
fn three_relation_form_matches_the_comma_form() {
    let (core, _g) = open();
    for t in TENANTS {
        let n = same(
            &core,
            t,
            &format!("{LAT_ON} ORDER BY a, b, x LIMIT 100"),
            &format!("{LAT_COMMA} ORDER BY a, b, x LIMIT 100"),
        );
        assert!(n > 0, "{t}");
    }
}

#[test]
fn views_over_on_true_bodies_are_creatable_and_readable() {
    let (core, _g) = open();
    ddl(
        &core,
        "carol",
        &format!("CREATE VIEW v AS {LAT_ON} LIMIT 100"),
    )
    .expect("create v");
    ddl(
        &core,
        "carol",
        "CREATE VIEW v2 AS SELECT d.id AS a, e.id AS b FROM docs d JOIN docs2 e ON true LIMIT 100",
    )
    .expect("create v2");
    let mut seen = Vec::new();
    for t in TENANTS {
        // ビュー越しの id 列は数値型で返るため、行数と配列要素の列で直接の文と照合する。
        let via = query(&core, t, "SELECT * FROM v ORDER BY a, b, x LIMIT 100").expect("v");
        let direct =
            query(&core, t, &format!("{LAT_COMMA} ORDER BY a, b, x LIMIT 100")).expect("direct");
        assert!(!via.rows.is_empty(), "{t}");
        let xs = |r: &QueryResult| -> Vec<Option<Cell>> {
            r.rows.iter().map(|x| x.cells.get(2).cloned()).collect()
        };
        assert_eq!(xs(&via), xs(&direct), "{t}");
        let v2 = query(&core, t, "SELECT * FROM v2 ORDER BY a, b LIMIT 100").expect("v2");
        let d2 = query(
            &core,
            t,
            "SELECT d.id AS a, e.id AS b FROM docs d, docs2 e ORDER BY a, b LIMIT 100",
        )
        .expect("d2");
        assert_eq!(v2.rows.len(), d2.rows.len(), "{t}");
        seen.push(cells(
            &query(&core, t, "SELECT * FROM v2 ORDER BY a, b LIMIT 100").unwrap(),
        ));
    }
    // 参照者の可視行だけが見え、作成者 carol の可視性は引き継がれない。
    assert_ne!(seen.first(), seen.get(2));
    ddl(
        &core,
        "alice",
        "CREATE MATERIALIZED VIEW mv AS SELECT * FROM v",
    )
    .expect("create mv");
    let mv = query(
        &core,
        "alice",
        "SELECT * FROM mv ORDER BY a, b, x LIMIT 100",
    )
    .expect("mv");
    let v = query(&core, "alice", "SELECT * FROM v ORDER BY a, b, x LIMIT 100").expect("v");
    assert_eq!(mv.rows.len(), v.rows.len());
    assert!(!mv.rows.is_empty());
    let xs = |r: &QueryResult| -> Vec<Option<Cell>> {
        r.rows.iter().map(|x| x.cells.get(2).cloned()).collect()
    };
    assert_eq!(xs(&mv), xs(&v));
}

#[test]
fn a_visible_column_named_true_keeps_the_column_meaning() {
    let (core, _g) = open();
    let r = query(
        &core,
        "alice",
        "SELECT d.id AS a, f.id AS b FROM docs d JOIN flags f ON \"true\" ORDER BY a, b LIMIT 100",
    )
    .expect("quoted");
    // 列 "true" が真の flags 行（201）だけが結合される。
    assert!(!r.rows.is_empty());
    assert!(r
        .rows
        .iter()
        .all(|x| x.cells.get(1) == Some(&Cell::Integer(201))));
}

#[test]
fn a_quoted_true_without_such_a_column_stays_undefined_column() {
    let (core, _g) = open();
    for t in TENANTS {
        for (kw, on) in [
            ("JOIN", "\"true\""),
            ("LEFT JOIN", "\"true\""),
            ("JOIN", "(\"true\")"),
            ("LEFT JOIN", "((\"true\"))"),
        ] {
            let sql = format!(
                "SELECT d.id AS a, e.id AS b FROM docs d {kw} docs2 e ON {on} ORDER BY a, b LIMIT 100"
            );
            let err = query(&core, t, &sql).expect_err("quoted true is a column reference");
            assert!(
                matches!(err, SqlSurfaceError::UndefinedColumn { .. }),
                "{t}: {sql}: {err:?}"
            );
        }
    }
}
