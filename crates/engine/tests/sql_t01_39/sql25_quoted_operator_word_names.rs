//! 項を待つ語（`NOT`・`OR`・`IS` など）と同じ綴りの引用付き識別子が、表名・列名・別名として
//! SELECT・INSERT・UPDATE・ビューの作成と参照で従来どおり動くことの固定（Issue #3558 の追跡。
//! 対象ビヘイビア: `docs/spec/04-behavior/sql-surface.md` SQL-25）。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::exec::Cell;
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

/// 引用付きでだけ識別子になる語（`AND`・`BY` などの予約語は引用でも識別子にできない）。
const WORDS: [&str; 10] = [
    "foo", "not", "or", "is", "in", "on", "between", "like", "as", "to",
];

fn run(core: &EngineCore, s: &mut SessionState, sql: &str) -> SqlOutcome {
    let ctx = PolicyContext::with_visibilities("alice", [Visibility::Public, Visibility::Private])
        .expect("valid tenant");
    core.execute_sql_in_session(&ctx, s, sql)
        .unwrap_or_else(|e| panic!("{sql}: {} {e}", e.wire_code()))
}

fn rows(core: &EngineCore, s: &mut SessionState, sql: &str) -> Vec<Vec<Cell>> {
    match run(core, s, sql) {
        SqlOutcome::Query(q) => q.rows.into_iter().map(|r| r.cells).collect(),
        other => panic!("{sql}: expected a query result, got {other:?}"),
    }
}

fn ints(rows: Vec<Vec<Cell>>) -> Vec<Vec<i64>> {
    rows.into_iter()
        .map(|r| {
            r.into_iter()
                .map(|c| match c {
                    Cell::Integer(n) => n as i64,
                    Cell::SignedInteger(n) => n,
                    o => panic!("unexpected cell {o:?}"),
                })
                .collect()
        })
        .collect()
}

#[test]
fn quoted_operator_words_work_as_table_column_and_alias_names() {
    let path = unique_db_path("sql25-quoted-operator-words");
    let _guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let mut s = SessionState::default();
    s.allow_ddl();
    for w in WORDS {
        run(
            &core,
            &mut s,
            &format!("CREATE TABLE \"{w}\" (id INTEGER, \"{w}\" INTEGER)"),
        );
        run(
            &core,
            &mut s,
            &format!("INSERT INTO \"{w}\" VALUES (1, 10), (2, 20)"),
        );
        run(
            &core,
            &mut s,
            &format!("INSERT INTO \"{w}\" (id, \"{w}\") VALUES (3, 30)"),
        );
        assert_eq!(
            ints(rows(
                &core,
                &mut s,
                &format!("SELECT id, \"{w}\" FROM \"{w}\" WHERE id > 1 ORDER BY id")
            )),
            vec![vec![2, 20], vec![3, 30]],
            "{w}"
        );
        assert_eq!(
            ints(rows(
                &core,
                &mut s,
                &format!(
                    "SELECT \"{w}\" AS \"{w}\" FROM \"{w}\" WHERE id = 1 OR id = 3 ORDER BY id"
                )
            )),
            vec![vec![10], vec![30]],
            "{w}"
        );
        run(
            &core,
            &mut s,
            &format!("UPDATE \"{w}\" SET \"{w}\" = 99 WHERE id = 1"),
        );
        run(
            &core,
            &mut s,
            &format!("CREATE VIEW \"v{w}\" AS SELECT id, \"{w}\" FROM \"{w}\" WHERE id > 0"),
        );
        assert_eq!(
            ints(rows(
                &core,
                &mut s,
                &format!("SELECT id, \"{w}\" FROM \"v{w}\" ORDER BY id")
            )),
            vec![vec![1, 99], vec![2, 20], vec![3, 30]],
            "{w}"
        );
    }
}

/// 引用なしの `NOT offset = 1` のように、演算子の直後の列名は引き続き列名として読まれる。
#[test]
fn unquoted_operator_context_keeps_offset_as_column() {
    let path = unique_db_path("sql25-quoted-operator-words-offset");
    let _guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let mut s = SessionState::default();
    s.allow_ddl();
    run(
        &core,
        &mut s,
        "CREATE TABLE o (id INTEGER, \"offset\" INTEGER)",
    );
    run(&core, &mut s, "INSERT INTO o VALUES (1, 1), (2, 2), (3, 3)");
    assert_eq!(
        ints(rows(
            &core,
            &mut s,
            "SELECT id FROM o WHERE NOT \"offset\" = 1 ORDER BY id"
        )),
        vec![vec![2], vec![3]]
    );
}
