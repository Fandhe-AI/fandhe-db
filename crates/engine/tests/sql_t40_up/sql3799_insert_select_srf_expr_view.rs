//! 組み込みの整数 `generate_series` を `FROM` に置く `INSERT ... SELECT` と、`FROM` の関数の上の式項目の
//! 結合テスト（SQL-80・SQL-67 のポインタ、Issue #3799。設計記録: `docs/design/explicit-transaction.md`
//! 「後続の記録（#3799）」・`docs/design/lateral-derived-table.md`）。
//!
//! autocommit・明示 Tx（COMMIT・ROLLBACK・DDL の前後の `ROLLBACK TO`）で、行の値・件数・列型を絶対値で固定する。
//! 数値・時刻の引数、`INSERT ... SELECT` の内側のルーチン集合返却関数、ビュー等の外側の式項目は固定の拒否のまま。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::{Cell, ColumnMeta, QueryResult};
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db::{unique_db_path, CleanupGuard};

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn open(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let core = EngineCore::from_storage(
        Storage::open(&path).expect("open storage"),
        Box::new(CpuScalarProvider),
    );
    (core, CleanupGuard(path))
}

fn session() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    s
}

fn auto(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) -> SqlOutcome {
    core.execute_sql_in_session(&ctx(tenant), s, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
}

fn auto_err(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) -> SqlSurfaceError {
    core.execute_sql_in_session(&ctx(tenant), s, sql)
        .expect_err(sql)
}

fn tx<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx("alice"), s, t, sql)
}

fn tx_ok<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    sql: &str,
) -> SqlOutcome {
    tx(core, s, t, sql).unwrap_or_else(|e| panic!("{sql}: {e}"))
}

fn query(o: SqlOutcome) -> QueryResult {
    match o {
        SqlOutcome::Query(q) => q,
        other => panic!("expected a query result, got {other:?}"),
    }
}

fn rows(q: &QueryResult) -> Vec<Vec<Cell>> {
    q.rows.iter().map(|r| r.cells.clone()).collect()
}

fn ints(vals: &[&[i64]]) -> Vec<Vec<Cell>> {
    vals.iter()
        .map(|r| r.iter().map(|v| Cell::SignedInteger(*v)).collect())
        .collect()
}

fn inserted(o: &SqlOutcome) -> usize {
    match o {
        SqlOutcome::Insert(i) => usize::try_from(i.rows_affected).expect("count"),
        other => panic!("expected an insert outcome, got {other:?}"),
    }
}

fn setup(label: &str) -> (EngineCore, CleanupGuard, SessionState) {
    let (core, g) = open(label);
    let mut s = session();
    auto(&core, "alice", &mut s, "CREATE TABLE dst (a BIGINT, b INT)");
    (core, g, s)
}

const INS: &str = "INSERT INTO dst SELECT 10 + g, g FROM generate_series(1, 2) AS g";

fn dst_rows(core: &EngineCore, s: &mut SessionState) -> Vec<Vec<Cell>> {
    rows(&query(auto(
        core,
        "alice",
        s,
        "SELECT a, b FROM dst ORDER BY a",
    )))
}

#[test]
fn from_generate_series_returns_integer_rows_and_column_types() {
    let (core, _g, mut s) = setup("sql3799_plain");
    let q = query(auto(
        &core,
        "alice",
        &mut s,
        "SELECT * FROM generate_series(1, 3)",
    ));
    assert_eq!(rows(&q), ints(&[&[1], &[2], &[3]]));
    assert!(matches!(
        q.columns.as_slice(),
        [ColumnMeta::Scalar { name, ty }] if name == "generate_series" && *ty == engine::catalog::ColumnType::Integer
    ));
    // int8 の引数が 1 つでもあれば bigint。
    let q = query(auto(
        &core,
        "alice",
        &mut s,
        "SELECT * FROM generate_series(1, 2::bigint) AS g",
    ));
    assert!(matches!(
        q.columns.as_slice(),
        [ColumnMeta::Scalar { name, ty }] if name == "g" && *ty == engine::catalog::ColumnType::BigInt
    ));
    // 3 引数・負の刻み・空集合・NULL。
    let mut r = |sql: &str| rows(&query(auto(&core, "alice", &mut s, sql)));
    assert_eq!(
        r("SELECT * FROM generate_series(5, 1, -2)"),
        ints(&[&[5], &[3], &[1]])
    );
    assert!(r("SELECT * FROM generate_series(3, 1)").is_empty());
    assert!(r("SELECT * FROM generate_series(1, NULL)").is_empty());
    // 外側の式項目（組み込み関数だけ）と WHERE・ORDER BY。
    let q = query(auto(
        &core,
        "alice",
        &mut s,
        "SELECT 10 + g AS x, g FROM generate_series(1, 3) AS g WHERE g > 1 ORDER BY g DESC",
    ));
    assert_eq!(rows(&q), ints(&[&[13, 3], &[12, 2]]));
    // WITH ORDINALITY と式項目。
    let q = query(auto(
        &core,
        "alice",
        &mut s,
        "SELECT g * 2, ordinality FROM generate_series(4, 5) WITH ORDINALITY AS t(g, ordinality)",
    ));
    assert_eq!(rows(&q), ints(&[&[8, 1], &[10, 2]]));
}

// intentional: docs/design/explicit-transaction.md
#[test]
fn series_errors_are_fixed_and_leave_no_effects() {
    let (core, _g, mut s) = setup("sql3799_errors");
    let e = auto_err(
        &core,
        "alice",
        &mut s,
        "SELECT * FROM generate_series(1, 5, 0)",
    );
    assert_eq!(e.wire_code(), "22023");
    let e = auto_err(
        &core,
        "alice",
        &mut s,
        "INSERT INTO dst SELECT g, g FROM generate_series(1, 5, 0) AS g",
    );
    assert_eq!(e.wire_code(), "22023");
    assert!(dst_rows(&core, &mut s).is_empty());
    // 数値・文字列の引数・引数の個数違い。
    for (sql, code) in [
        ("SELECT * FROM generate_series(1.5, 3)", "0A000"),
        ("SELECT * FROM generate_series('a', 'b')", "0A000"),
        ("SELECT * FROM generate_series(1)", "42883"),
        ("SELECT * FROM generate_series(1, 2, 3, 4)", "42883"),
    ] {
        assert_eq!(
            auto_err(&core, "alice", &mut s, sql).wire_code(),
            code,
            "{sql}"
        );
    }
    // 上限超過は行を作らずに `54000`。
    let e = auto_err(
        &core,
        "alice",
        &mut s,
        "SELECT * FROM generate_series(1, 1000000000000)",
    );
    assert_eq!(e.wire_code(), "54000");
}

#[test]
fn insert_select_from_generate_series_autocommit() {
    let (core, _g, mut s) = setup("sql3799_auto");
    let o = auto(&core, "alice", &mut s, INS);
    assert_eq!(inserted(&o), 2);
    assert_eq!(dst_rows(&core, &mut s), ints(&[&[11, 1], &[12, 2]]));
    // 3 引数・int8・NULL。
    let o = auto(
        &core,
        "alice",
        &mut s,
        "INSERT INTO dst SELECT g, 0 FROM generate_series(3::bigint, 1, -1) AS g",
    );
    assert_eq!(inserted(&o), 3);
    let o = auto(
        &core,
        "alice",
        &mut s,
        "INSERT INTO dst SELECT g, 0 FROM generate_series(1, NULL) AS g",
    );
    assert_eq!(inserted(&o), 0);
    // 列名の既定（別名なし）。
    let o = auto(
        &core,
        "alice",
        &mut s,
        "INSERT INTO dst SELECT generate_series, 9 FROM generate_series(7, 7)",
    );
    assert_eq!(inserted(&o), 1);
}

#[test]
fn insert_select_from_generate_series_in_transaction() {
    // 先に DDL を積んだ Tx（COMMIT で確定・ROLLBACK で消える）。
    let (core, _g) = open("sql3799_txn");
    let mut s = session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, "CREATE TABLE dst (a BIGINT, b INT)");
    assert_eq!(inserted(&tx_ok(&core, &mut s, &mut t, INS)), 2);
    let q = query(tx_ok(
        &core,
        &mut s,
        &mut t,
        "SELECT a, b FROM dst ORDER BY a",
    ));
    assert_eq!(rows(&q), ints(&[&[11, 1], &[12, 2]]));
    tx_ok(&core, &mut s, &mut t, "COMMIT");
    assert_eq!(dst_rows(&core, &mut s), ints(&[&[11, 1], &[12, 2]]));

    let (core, _g) = open("sql3799_txn_rb");
    let mut s = session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, "CREATE TABLE dst (a BIGINT, b INT)");
    assert_eq!(inserted(&tx_ok(&core, &mut s, &mut t, INS)), 2);
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    assert_eq!(
        auto_err(&core, "alice", &mut s, "SELECT * FROM dst").wire_code(),
        "42P01"
    );
}

#[test]
fn insert_select_from_generate_series_savepoints() {
    // DDL の後に張った SAVEPOINT への `ROLLBACK TO`: 表は残り、行だけ消える。
    let (core, _g) = open("sql3799_sp_after");
    let mut s = session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, "CREATE TABLE dst (a BIGINT, b INT)");
    tx_ok(&core, &mut s, &mut t, "SAVEPOINT sp");
    assert_eq!(inserted(&tx_ok(&core, &mut s, &mut t, INS)), 2);
    tx_ok(&core, &mut s, &mut t, "ROLLBACK TO sp");
    let q = query(tx_ok(&core, &mut s, &mut t, "SELECT a, b FROM dst"));
    assert!(rows(&q).is_empty());
    tx_ok(&core, &mut s, &mut t, "COMMIT");

    // DDL の前に張った SAVEPOINT への `ROLLBACK TO`: 表ごと消える。
    let (core, _g) = open("sql3799_sp_before");
    let mut s = session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, "SAVEPOINT sp");
    tx_ok(&core, &mut s, &mut t, "CREATE TABLE dst (a BIGINT, b INT)");
    assert_eq!(inserted(&tx_ok(&core, &mut s, &mut t, INS)), 2);
    tx_ok(&core, &mut s, &mut t, "ROLLBACK TO sp");
    let e = tx(&core, &mut s, &mut t, "SELECT a, b FROM dst").expect_err("dropped");
    assert_eq!(e.wire_code(), "42P01");
}

/// 外側の式項目は `FROM` の関数の外側だけ。ルーチン集合返却関数は `INSERT ... SELECT` の内側で従来どおり拒否し、
/// 数値引数・ビュー等の外側の式項目も固定の拒否のまま。
// intentional: docs/design/lateral-derived-table.md
#[test]
fn unsupported_forms_stay_rejected() {
    let (core, _g, mut s) = setup("sql3799_rejects");
    auto(
        &core,
        "alice",
        &mut s,
        "CREATE FUNCTION f(lo int, hi int) RETURNS SETOF int LANGUAGE sql AS $$ SELECT 5 $$",
    );
    let e = auto_err(
        &core,
        "alice",
        &mut s,
        "INSERT INTO dst SELECT 1, g FROM f(1, 2) AS g",
    );
    assert_eq!(e.wire_code(), "42601");
    // ルーチンの式項目つき SELECT は受理（FROM の関数の外側）。
    let q = query(auto(
        &core,
        "alice",
        &mut s,
        "SELECT 10 + g, g FROM f(1, 2) AS g",
    ));
    assert_eq!(rows(&q), ints(&[&[15, 5]]));
    // 式項目に UDF 呼び出しは持てない。
    let e = auto_err(
        &core,
        "alice",
        &mut s,
        "SELECT f(1, 2) + g FROM generate_series(1, 2) AS g",
    );
    assert_eq!(e.wire_code(), "42601");
    // 公開していない列（疑似列 `id`）は式からも参照できない。
    let e = auto_err(
        &core,
        "alice",
        &mut s,
        "SELECT id + 1 FROM generate_series(1, 2) AS g",
    );
    assert_eq!(e.wire_code(), "42703");
}

/// テナント境界: 他テナントの同名ルーチン・行の有無で、alice の件数・タグ・文言は変わらない。
// intentional: docs/design/explicit-transaction.md
#[test]
fn other_tenants_routines_do_not_change_the_response() {
    let (core, _g, mut s) = setup("sql3799_tenants");
    let before = inserted(&auto(&core, "alice", &mut s, INS));
    // bob は同名のルーチン `generate_series` を持つ。
    let mut sb = session();
    auto(
        &core,
        "bob",
        &mut sb,
        "CREATE FUNCTION generate_series(lo int, hi int) RETURNS SETOF int LANGUAGE sql AS $$ SELECT 5 $$",
    );
    let after = inserted(&auto(&core, "alice", &mut s, INS));
    assert_eq!(before, 2);
    assert_eq!(after, before);
    let e_a = auto_err(
        &core,
        "alice",
        &mut s,
        "SELECT * FROM generate_series(1, 5, 0)",
    );
    assert_eq!(e_a.wire_code(), "22023");
    // bob 自身は自分のルーチンへ解決され、`INSERT ... SELECT` の内側ではルーチンの集合返却は固定の拒否。
    let e = auto_err(&core, "bob", &mut sb, INS);
    assert_eq!(e.wire_code(), "0A000");
}

fn setup_src(label: &str) -> (EngineCore, CleanupGuard, SessionState) {
    let (core, g, mut s) = setup(label);
    auto(
        &core,
        "alice",
        &mut s,
        "CREATE TABLE src (id BIGINT PRIMARY KEY, v INT)",
    );
    auto(
        &core,
        "alice",
        &mut s,
        "INSERT INTO src (id, v) VALUES (1, 1), (2, 2)",
    );
    (core, g, s)
}

const VIEW: &str = "CREATE VIEW sv AS SELECT id + 300 AS id, v FROM src";

#[test]
fn computed_column_view_autocommit() {
    let (core, _g, mut s) = setup_src("sql3799_view_auto");
    let o = auto(&core, "alice", &mut s, VIEW);
    assert!(matches!(o, SqlOutcome::CreateView(_)), "{o:?}");
    let q = query(auto(
        &core,
        "alice",
        &mut s,
        "SELECT id, v FROM sv ORDER BY id",
    ));
    assert_eq!(rows(&q), ints(&[&[301, 1], &[302, 2]]));
    let q = query(auto(
        &core,
        "alice",
        &mut s,
        "SELECT id FROM sv WHERE id > 301 ORDER BY id DESC",
    ));
    assert_eq!(rows(&q), ints(&[&[302]]));
    let q = query(auto(&core, "alice", &mut s, "SELECT sum(id) FROM sv"));
    assert_eq!(q.rows.len(), 1);
    let o = auto(
        &core,
        "alice",
        &mut s,
        "INSERT INTO dst SELECT id, v FROM sv",
    );
    assert_eq!(inserted(&o), 2);
    assert_eq!(dst_rows(&core, &mut s), ints(&[&[301, 1], &[302, 2]]));
    let e = auto_err(&core, "alice", &mut s, "DROP TABLE src");
    assert_eq!(e.wire_code(), "2BP01");
}

#[test]
fn computed_column_view_in_transaction() {
    let (core, _g, mut s) = setup_src("sql3799_view_txn");
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, VIEW);
    let q = query(tx_ok(
        &core,
        &mut s,
        &mut t,
        "SELECT id, v FROM sv ORDER BY id",
    ));
    assert_eq!(rows(&q), ints(&[&[301, 1], &[302, 2]]));
    let o = tx_ok(
        &core,
        &mut s,
        &mut t,
        "INSERT INTO dst SELECT id, v FROM sv",
    );
    assert_eq!(inserted(&o), 2);
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    assert_eq!(
        auto_err(&core, "alice", &mut s, "SELECT * FROM sv").wire_code(),
        "42P01"
    );
    assert!(dst_rows(&core, &mut s).is_empty());

    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, "SAVEPOINT sp");
    tx_ok(&core, &mut s, &mut t, VIEW);
    tx_ok(&core, &mut s, &mut t, "ROLLBACK TO sp");
    assert_eq!(
        tx(&core, &mut s, &mut t, "SELECT * FROM sv")
            .expect_err("rolled back")
            .wire_code(),
        "42P01"
    );
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    tx_ok(&core, &mut s, &mut t, VIEW);
    tx_ok(&core, &mut s, &mut t, "COMMIT");
    let q = query(auto(
        &core,
        "alice",
        &mut s,
        "SELECT id, v FROM sv ORDER BY id",
    ));
    assert_eq!(rows(&q), ints(&[&[301, 1], &[302, 2]]));
}

#[test]
fn computed_column_view_survives_reopen() {
    let path = unique_db_path("sql3799_view_reopen");
    let _g = CleanupGuard(path.clone());
    {
        let core = EngineCore::from_storage(
            Storage::open(&path).expect("open"),
            Box::new(CpuScalarProvider),
        );
        let mut s = session();
        auto(
            &core,
            "alice",
            &mut s,
            "CREATE TABLE src (id BIGINT PRIMARY KEY, v INT)",
        );
        auto(
            &core,
            "alice",
            &mut s,
            "INSERT INTO src (id, v) VALUES (1, 1), (2, 2)",
        );
        auto(&core, "alice", &mut s, VIEW);
    }
    let core = EngineCore::from_storage(
        Storage::open(&path).expect("reopen"),
        Box::new(CpuScalarProvider),
    );
    let mut s = session();
    let q = query(auto(
        &core,
        "alice",
        &mut s,
        "SELECT id, v FROM sv ORDER BY id",
    ));
    assert_eq!(rows(&q), ints(&[&[301, 1], &[302, 2]]));
}

/// 式つき列のビューの対象外の形は固定の拒否のまま。
// intentional: docs/design/create-view.md
#[test]
fn computed_column_view_unsupported_forms_stay_rejected() {
    let (core, _g, mut s) = setup_src("sql3799_view_rejects");
    auto(
        &core,
        "alice",
        &mut s,
        "CREATE FUNCTION f1(x int) RETURNS int LANGUAGE sql AS $$ SELECT x $$",
    );
    for sql in [
        "CREATE VIEW u1 AS SELECT f1(v) AS x FROM src",
        "CREATE VIEW u2 AS SELECT id + 1 AS x FROM src ORDER BY x",
        "CREATE VIEW u3 AS SELECT (SELECT 1) + v AS x FROM src",
        "CREATE MATERIALIZED VIEW m1 AS SELECT id + 1 AS x FROM src",
    ] {
        assert_eq!(
            auto_err(&core, "alice", &mut s, sql).wire_code(),
            "42601",
            "{sql}"
        );
    }
    auto(&core, "alice", &mut s, VIEW);
    let e = auto_err(
        &core,
        "alice",
        &mut s,
        "INSERT INTO sv (id, v) VALUES (9, 9)",
    );
    assert_eq!(e.wire_code(), "55000");
}

/// テナント境界: bob の行は alice の結果に影響せず、bob から見えるのは bob の行だけ。
#[test]
fn computed_column_view_respects_tenant_boundaries() {
    let (core, _g, mut s) = setup_src("sql3799_view_tenants");
    auto(&core, "alice", &mut s, VIEW);
    let before = rows(&query(auto(
        &core,
        "alice",
        &mut s,
        "SELECT id, v FROM sv ORDER BY id",
    )));
    let mut sb = session();
    auto(
        &core,
        "bob",
        &mut sb,
        "INSERT INTO src (id, v) VALUES (50, 5)",
    );
    let after = rows(&query(auto(
        &core,
        "alice",
        &mut s,
        "SELECT id, v FROM sv ORDER BY id",
    )));
    assert_eq!(before, after);
    assert_eq!(before, ints(&[&[301, 1], &[302, 2]]));
    let q = query(auto(
        &core,
        "bob",
        &mut sb,
        "SELECT id, v FROM sv ORDER BY id",
    ));
    assert_eq!(rows(&q), ints(&[&[350, 5]]));
}

/// 本文が結果行数上限（既定 10000）を超えたら黙って切り詰めず `54000`（式つき列のビュー本文は暗黙上限）。
#[test]
fn computed_column_view_body_over_the_cap_fails_closed() {
    let (core, _g, mut s) = setup("sql3799_view_cap");
    auto(
        &core,
        "alice",
        &mut s,
        "CREATE TABLE src (id BIGINT PRIMARY KEY, v INT)",
    );
    auto(&core, "alice", &mut s, VIEW);
    for (lo, hi) in [(1, 4000), (4001, 8000), (8001, 12000)] {
        let sql = format!("INSERT INTO src SELECT g, 0 FROM generate_series({lo}, {hi}) AS g");
        auto(&core, "alice", &mut s, &sql);
    }
    let e = auto_err(&core, "alice", &mut s, "SELECT id FROM sv WHERE id > 12299");
    assert_eq!(e.wire_code(), "54000");
}
