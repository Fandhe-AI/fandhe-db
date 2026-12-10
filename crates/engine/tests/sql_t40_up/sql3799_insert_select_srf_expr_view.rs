//! 組み込みの整数 `generate_series` を `FROM` に置く `INSERT ... SELECT` と、`FROM` の関数の上の式項目の
//! 結合テスト（SQL-80・SQL-67 のポインタ、Issue #3799。設計記録: `docs/design/explicit-transaction.md`
//! 「後続の記録（#3799）」・`docs/design/lateral-derived-table.md`）。
//!
//! autocommit・明示 Tx（COMMIT・ROLLBACK・DDL の前後の `ROLLBACK TO`）で、行の値・件数・列型を絶対値で固定する。
//! 数値・時刻の引数、`INSERT ... SELECT` の内側のルーチン集合返却関数、ビュー等の外側の式項目は固定の拒否のまま。

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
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

// tracked: #3160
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
// tracked: #3533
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
// tracked: #3533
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
    // carol は定義も行も持たない第三者。bob の定義の有無と同様に alice の応答を変えない。
    let mut sc = session();
    let alice_rows = dst_rows(&core, &mut s);
    assert_eq!(inserted(&auto(&core, "carol", &mut sc, INS)), before);
    // carol の行は alice から見えず、alice の件数・タグも変わらない。
    assert_eq!(dst_rows(&core, &mut s), alice_rows);
    let after_carol = inserted(&auto(&core, "alice", &mut s, INS));
    assert_eq!(after_carol, before);
    let e_c = auto_err(
        &core,
        "carol",
        &mut sc,
        "SELECT * FROM generate_series(1, 5, 0)",
    );
    assert_eq!(e_c.wire_code(), "22023");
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
// tracked: #3160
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
    // carol は表も行も持たない第三者。alice・bob の結果は変わらず、carol 自身は空の結果になる。
    let mut sc = session();
    let q = query(auto(
        &core,
        "carol",
        &mut sc,
        "SELECT id, v FROM sv ORDER BY id",
    ));
    assert!(rows(&q).is_empty());
    let after_carol = rows(&query(auto(
        &core,
        "alice",
        &mut s,
        "SELECT id, v FROM sv ORDER BY id",
    )));
    assert_eq!(after_carol, before);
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

/// ロール ID で束縛したセッション（`bind_role_ids`。権限・行ポリシーの検査を受ける）。
fn bound(tenant: &str, id: u64) -> SessionState {
    let mut s = SessionState::default();
    s.bind_role_ids(id, id);
    assert!(s.bind_resolution_tenant(tenant));
    s
}

/// 式つき列のビューの権限: ビューの権限が無いと `42501`、基底表だけの付与でも `42501`、ビューだけの付与で読める。
/// 基底表の行ポリシーで見えない行は式の計算（集計を含む）に入らない。
#[test]
fn computed_column_view_privileges_and_row_policy() {
    let (core, _g, mut s) = setup_src("sql3799_view_priv");
    // ロール ID は作成順（adm=1・only_view=2・only_base=3・nobody=4）。
    for sql in [
        "CREATE ROLE adm",
        "CREATE ROLE only_view",
        "CREATE ROLE only_base",
        "CREATE ROLE nobody",
        "INSERT INTO src (id, v) VALUES (3, 50)",
        VIEW,
    ] {
        auto(&core, "alice", &mut s, sql);
    }
    let mut adm = bound("alice", 1);
    adm.allow_ddl();
    for sql in [
        "GRANT SELECT ON sv TO only_view",
        "GRANT SELECT ON src TO only_base",
    ] {
        auto(&core, "alice", &mut adm, sql);
    }
    let read = "SELECT id, v FROM sv ORDER BY id";
    // ビューの権限が無い・基底表だけに付与のどちらも `42501`。
    for id in [3, 4] {
        let mut r = bound("alice", id);
        assert_eq!(
            auto_err(&core, "alice", &mut r, read).wire_code(),
            "42501",
            "role {id}"
        );
    }
    // ビューだけに付与すれば、基底表の権限が無くても読める（行ポリシー前は 3 行）。
    let mut r = bound("alice", 2);
    assert_eq!(
        rows(&query(auto(&core, "alice", &mut r, read))),
        ints(&[&[301, 1], &[302, 2], &[303, 50]])
    );
    // 基底表の行ポリシー（テナント以外の条件）で `v = 50` の行を隠す。
    for sql in [
        "ALTER TABLE src ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY p ON src USING (v < 10)",
    ] {
        auto(&core, "alice", &mut s, sql);
    }
    let mut r = bound("alice", 2);
    assert_eq!(
        rows(&query(auto(&core, "alice", &mut r, read))),
        ints(&[&[301, 1], &[302, 2]])
    );
    // 隠れた行は集計・述語にも入らない（`303` は現れず、件数は 2）。
    assert_eq!(
        rows(&query(auto(
            &core,
            "alice",
            &mut r,
            "SELECT count(*), max(id) FROM sv"
        ))),
        vec![vec![Cell::Integer(2), Cell::SignedInteger(302)]]
    );
    assert!(rows(&query(auto(
        &core,
        "alice",
        &mut r,
        "SELECT id FROM sv WHERE id = 303"
    )))
    .is_empty());
}

/// 旧方式（疑似列 `id`）の表を本文にした式つき列のビュー: 実挙動を確かめる。
#[test]
fn computed_column_view_over_legacy_pseudo_id_table() {
    let path = unique_db_path("sql3799_view_legacy");
    let _g = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            "lt",
            vec![ColumnDef::new("n", ColumnType::BigInt, false)],
        ))
        .expect("lt");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let mut s = session();
    auto(
        &core,
        "alice",
        &mut s,
        "INSERT INTO lt (id, n) VALUES (1, 10)",
    );
    // 受理される（拒否・fail-open ではない）。疑似列 `id` は表の行 ID に解決され、他テナントの行は入らない。
    let o = auto(
        &core,
        "alice",
        &mut s,
        "CREATE VIEW lv AS SELECT id + 300 AS id, n FROM lt",
    );
    assert!(matches!(o, SqlOutcome::CreateView(_)), "{o:?}");
    let q = query(auto(&core, "alice", &mut s, "SELECT id, n FROM lv"));
    // 旧方式の表の `id` の算術は直接の `SELECT id + 300 FROM lt` と同じく倍精度で返る（値は 301）。
    assert_eq!(
        rows(&q),
        vec![vec![Cell::Float(301.0), Cell::SignedInteger(10)]]
    );
    let direct = query(auto(
        &core,
        "alice",
        &mut s,
        "SELECT id + 300 AS id, n FROM lt",
    ));
    assert_eq!(rows(&direct), rows(&q));
    let mut sb = session();
    let q = query(auto(&core, "bob", &mut sb, "SELECT id, n FROM lv"));
    assert!(rows(&q).is_empty());
}

/// 明示 `LIMIT` つきの式つき列ビューは `ORDER BY`（昇順・降順）・`OFFSET` つきでも受理し、
/// 参照結果の行と順序が PostgreSQL 17 の意味（本文の `ORDER BY`・`OFFSET`・`LIMIT` を先に適用）と一致する。
#[test]
fn computed_column_view_with_explicit_limit_keeps_order_and_offset() {
    let (core, _g, mut s) = setup("sql3799_view_limit");
    auto(
        &core,
        "alice",
        &mut s,
        "CREATE TABLE t (n BIGINT PRIMARY KEY, v INT)",
    );
    auto(
        &core,
        "alice",
        &mut s,
        "INSERT INTO t (n, v) VALUES (5, 50), (1, 10), (4, 40), (2, 20), (3, 30), (6, 60)",
    );
    for sql in [
        "CREATE VIEW va AS SELECT n + 1 AS x FROM t ORDER BY n LIMIT 3 OFFSET 1",
        "CREATE VIEW vd AS SELECT n + 1 AS x FROM t ORDER BY n DESC LIMIT 3 OFFSET 1",
        "CREATE VIEW vl AS SELECT n + 1 AS x FROM t ORDER BY n LIMIT 2",
    ] {
        let o = auto(&core, "alice", &mut s, sql);
        assert!(matches!(o, SqlOutcome::CreateView(_)), "{sql}: {o:?}");
    }
    // 本文: n 昇順 1..6 のうち OFFSET 1・LIMIT 3 は n = 2,3,4 で x = 3,4,5。
    let q = query(auto(&core, "alice", &mut s, "SELECT x FROM va"));
    assert_eq!(rows(&q), ints(&[&[3], &[4], &[5]]));
    // 本文: n 降順 6..1 のうち OFFSET 1・LIMIT 3 は n = 5,4,3 で x = 6,5,4。
    let q = query(auto(&core, "alice", &mut s, "SELECT x FROM vd"));
    assert_eq!(rows(&q), ints(&[&[6], &[5], &[4]]));
    // 外側の ORDER BY・WHERE は本文の切り出しの後に掛かる。
    let q = query(auto(
        &core,
        "alice",
        &mut s,
        "SELECT x FROM vd WHERE x > 4 ORDER BY x",
    ));
    assert_eq!(rows(&q), ints(&[&[5], &[6]]));
    let q = query(auto(&core, "alice", &mut s, "SELECT x FROM vl"));
    assert_eq!(rows(&q), ints(&[&[2], &[3]]));
}
