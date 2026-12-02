//! 明示・暗黙トランザクション内の `CREATE TABLE ... AS`（SQL-52・SQL-80・SQL-31 のポインタ、Issue #3856。
//! 設計記録: `docs/design/explicit-transaction.md`「#3856 の実装記録」）の結合テスト。
//!
//! 受理するのは「DDL を積む前・`WITH DATA`・`USING OPERATION_ID` なし・`IF NOT EXISTS` なし・作成先が public」の形だけ。
//! COMMIT で表と行が残り、ROLLBACK・`ROLLBACK TO`・失敗では何も残らない。内側の問い合わせは書き込むセッションの
//! 文脈で既存の読み取り経路（RLS を暗黙に適用）を通り、同じ Tx の先行 DML の結果を読む。alice・bob・carol の
//! 3 テナントで越境（行・同名の SCHEMA の関係・COMMIT 前の表）が結果・件数・エラーに現れないことを固定する。
//! 未対応の形（受け皿 #3859・#3860・#3861）は writer を取る前に固定文言の `0A000` で拒否する。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::recovery::required_op_id::LedgerMode;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::Cell;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn ddl_session() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    s
}

fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_write_lock_wait(std::time::Duration::from_millis(150));
    (core, CleanupGuard(path))
}

fn auto(core: &EngineCore, tenant: &str, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_session(&ctx(tenant), &mut ddl_session(), sql)
}

fn auto_ok(core: &EngineCore, tenant: &str, sql: &str) {
    auto(core, tenant, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn code<T: std::fmt::Debug>(r: Result<T, SqlSurfaceError>) -> String {
    match r {
        Ok(v) => panic!("expected error, got {v:?}"),
        Err(e) => e.wire_code().to_string(),
    }
}

/// 表の行数（自テナントの文脈）。失敗は SQLSTATE を返す。
fn count(core: &EngineCore, tenant: &str, table: &str) -> Result<u64, String> {
    match auto(core, tenant, &format!("SELECT COUNT(*) FROM {table}")) {
        Ok(SqlOutcome::Query(r)) => match r.rows[0].cells[0] {
            Cell::Integer(v) => Ok(v),
            ref o => panic!("unexpected {o:?}"),
        },
        Ok(other) => panic!("expected Query, got {other:?}"),
        Err(e) => Err(e.wire_code().to_string()),
    }
}

/// 行の `id` 列を昇順で返す。
fn ids(core: &EngineCore, tenant: &str, table: &str) -> Vec<i64> {
    match auto(core, tenant, &format!("SELECT id FROM {table} ORDER BY id")) {
        Ok(SqlOutcome::Query(r)) => r
            .rows
            .iter()
            .map(|row| match row.cells[0] {
                Cell::SignedInteger(v) => v,
                ref o => panic!("unexpected {o:?}"),
            })
            .collect(),
        other => panic!("unexpected {other:?}"),
    }
}

fn tx<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx(tenant), session, txn, sql)
}

fn tx_ok<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> SqlOutcome {
    tx(core, tenant, session, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

fn ctas_rows(outcome: &SqlOutcome) -> Option<u64> {
    match outcome {
        SqlOutcome::CreateTableAs(o) => o.rows(),
        other => panic!("expected CreateTableAs, got {other:?}"),
    }
}

/// alice に 2 行・bob に 1 行・carol に 3 行を置いた世界。alice と bob は同名の SCHEMA `s` と `s.src` を別内容で持つ。
fn world(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE src (id BIGINT PRIMARY KEY, a INTEGER, t TEXT)",
    );
    for (tenant, rows) in [
        ("alice", "(1, 10, 'a1'), (2, 20, 'a2')"),
        ("bob", "(3, 30, 'b1')"),
        ("carol", "(4, 40, 'c1'), (5, 50, 'c2'), (6, 60, 'c3')"),
    ] {
        auto_ok(
            &core,
            tenant,
            &format!("INSERT INTO src (id, a, t) VALUES {rows} USING OPERATION_ID 'seed-{tenant}'"),
        );
    }
    for (tenant, row) in [
        ("alice", "(101, 1, 'sa')"),
        ("bob", "(201, 2, 'sb'), (202, 3, 'sb2')"),
    ] {
        auto_ok(&core, tenant, "CREATE SCHEMA s");
        auto_ok(
            &core,
            tenant,
            "CREATE TABLE s.src (id BIGINT PRIMARY KEY, a INTEGER, t TEXT)",
        );
        auto_ok(
            &core,
            tenant,
            &format!(
                "INSERT INTO s.src (id, a, t) VALUES {row} USING OPERATION_ID 'seed-s-{tenant}'"
            ),
        );
    }
    (core, g)
}

const CTAS: &str = "CREATE TABLE dst AS SELECT id, a, t FROM src";

/// COMMIT で表と行が残り、応答の行数と中身は同じ文を autocommit で流した結果（オラクル）と一致する。
#[test]
fn commit_keeps_the_table_and_matches_the_autocommit_oracle() {
    let (core, _g) = world("sql3856-commit");
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE oracle AS SELECT id, a, t FROM src",
    );
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    let out = tx_ok(&core, "alice", &mut s, &mut t, CTAS);
    assert_eq!(ctas_rows(&out), Some(2), "only the executor's own rows");
    assert_eq!(t.status(), TransactionStatus::InTransaction);
    tx_ok(&core, "alice", &mut s, &mut t, "COMMIT");
    assert_eq!(ids(&core, "alice", "dst"), ids(&core, "alice", "oracle"));
    assert_eq!(ids(&core, "alice", "dst"), vec![1, 2]);
    // 他テナントから dst の行は見えない。
    assert_eq!(count(&core, "bob", "dst"), Ok(0));
    assert_eq!(count(&core, "carol", "dst"), Ok(0));
}

/// ROLLBACK では何も残らず、一度も作られていない名前と同じ SQLSTATE になる。
#[test]
fn rollback_leaves_nothing() {
    let (core, _g) = world("sql3856-rollback");
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    tx_ok(&core, "alice", &mut s, &mut t, CTAS);
    tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
    assert_eq!(
        count(&core, "alice", "dst"),
        count(&core, "alice", "never_made")
    );
    assert_eq!(count(&core, "alice", "dst"), Err("42P01".to_string()));
}

/// 成功後の `ROLLBACK TO` で表が消え、savepoint より前の DML は残る。
#[test]
fn rollback_to_after_success_removes_the_table_and_keeps_earlier_dml() {
    let (core, _g) = world("sql3856-rollback-to");
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut t,
        "INSERT INTO src (id, a, t) VALUES (7, 70, 'x')",
    );
    tx_ok(&core, "alice", &mut s, &mut t, "SAVEPOINT a");
    tx_ok(&core, "alice", &mut s, &mut t, CTAS);
    tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK TO a");
    tx_ok(&core, "alice", &mut s, &mut t, "COMMIT");
    assert_eq!(count(&core, "alice", "dst"), Err("42P01".to_string()));
    assert_eq!(ids(&core, "alice", "src"), vec![1, 2, 7]);
}

/// 内側の評価の失敗は部分適用を残さない。`ROLLBACK TO` で戻れ、savepoint なしでは `Failed` になる。
#[test]
fn failed_ctas_leaves_no_partial_application() {
    let (core, _g) = world("sql3856-fail");
    let failing = "CREATE TABLE dst AS SELECT 1 / (a - a) AS x FROM src";
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut t,
        "INSERT INTO src (id, a, t) VALUES (7, 70, 'x')",
    );
    tx_ok(&core, "alice", &mut s, &mut t, "SAVEPOINT a");
    assert!(tx(&core, "alice", &mut s, &mut t, failing).is_err());
    tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK TO a");
    tx_ok(&core, "alice", &mut s, &mut t, "COMMIT");
    assert_eq!(count(&core, "alice", "dst"), Err("42P01".to_string()));
    assert_eq!(ids(&core, "alice", "src"), vec![1, 2, 7]);

    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    assert!(tx(&core, "alice", &mut s, &mut t, failing).is_err());
    assert_eq!(t.status(), TransactionStatus::Failed);
    tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
    assert_eq!(count(&core, "alice", "dst"), Err("42P01".to_string()));
}

/// 同じ Tx の先行 DML（INSERT・UPDATE・DELETE）の結果を CTAS が読む。結果は先行 DML を確定させた後に
/// autocommit で CTAS した世界と一致する。CTAS の後の SELECT・INSERT も受理される。
#[test]
fn ctas_reads_the_same_transactions_earlier_dml() {
    let (core, _g) = world("sql3856-dml");
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut t,
        "INSERT INTO src (id, a, t) VALUES (7, 70, 'x')",
    );
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut t,
        "UPDATE src SET a = 99 WHERE id = 1",
    );
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut t,
        "DELETE FROM src WHERE id = 2",
    );
    let out = tx_ok(&core, "alice", &mut s, &mut t, CTAS);
    assert_eq!(ctas_rows(&out), Some(2));
    // DDL の後の既存の許可範囲。
    tx_ok(&core, "alice", &mut s, &mut t, "SELECT id FROM dst");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut t,
        "INSERT INTO dst (id, a, t) VALUES (8, 80, 'y')",
    );
    tx_ok(&core, "alice", &mut s, &mut t, "COMMIT");
    assert_eq!(ids(&core, "alice", "dst"), vec![1, 7, 8]);
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE oracle AS SELECT id, a, t FROM src",
    );
    let sum = |table: &str| match auto(
        &core,
        "alice",
        &format!("SELECT SUM(a) FROM {table} WHERE id <> 8"),
    ) {
        Ok(SqlOutcome::Query(r)) => format!("{:?}", r.rows[0].cells[0]),
        other => panic!("{other:?}"),
    };
    assert_eq!(sum("dst"), sum("oracle"));
}

/// 受理する内側の問い合わせの系統（集計・JOIN・集合演算・部分クエリ）でも、先行 DML の行が結果に入る。
#[test]
fn inner_query_shapes_see_earlier_dml() {
    let (core, _g) = world("sql3856-shapes");
    let cases: &[(&str, u64)] = &[
        ("CREATE TABLE d1 AS SELECT COUNT(*) AS n FROM src", 1),
        (
            "CREATE TABLE d2 AS SELECT a.id FROM src a JOIN src b ON a.id = b.id",
            3,
        ),
        (
            "CREATE TABLE d3 AS SELECT id FROM src UNION ALL SELECT id FROM src",
            6,
        ),
        (
            "CREATE TABLE d4 AS SELECT id FROM src WHERE a > 0 ORDER BY id LIMIT 100",
            3,
        ),
    ];
    for (sql, expect) in cases {
        let mut s = ddl_session();
        let mut t = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
        tx_ok(
            &core,
            "alice",
            &mut s,
            &mut t,
            "INSERT INTO src (id, a, t) VALUES (9, 90, 'n')",
        );
        let out = tx_ok(&core, "alice", &mut s, &mut t, sql);
        assert_eq!(ctas_rows(&out), Some(*expect), "{sql}");
        tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
    }
}

/// 3 テナントの越境。他テナントの行・同名の SCHEMA の関係・COMMIT 前の表が、結果・件数・エラーに現れない。
#[test]
fn three_tenants_do_not_cross() {
    let (core, _g) = world("sql3856-tenants");
    let mut sess: Vec<(&str, SessionState)> = ["alice", "bob", "carol"]
        .into_iter()
        .map(|t| (t, ddl_session()))
        .collect();
    // 3 人が順に、それぞれ別の表名へ Tx 内で CTAS する（writer は逐次）。
    let expect = [("alice", 2u64), ("bob", 1), ("carol", 3)];
    for (i, (tenant, want)) in expect.iter().enumerate() {
        let s = &mut sess[i].1;
        let mut t = core.new_session_transaction();
        tx_ok(&core, tenant, s, &mut t, "BEGIN");
        let out = tx_ok(
            &core,
            tenant,
            s,
            &mut t,
            &format!("CREATE TABLE d_{tenant} AS SELECT id, a, t FROM src"),
        );
        assert_eq!(ctas_rows(&out), Some(*want), "{tenant}");
        tx_ok(&core, tenant, s, &mut t, "COMMIT");
    }
    for (tenant, want) in expect {
        assert_eq!(count(&core, tenant, &format!("d_{tenant}")), Ok(want));
        for other in ["alice", "bob", "carol"] {
            if other != tenant {
                assert_eq!(
                    count(&core, other, &format!("d_{tenant}")),
                    Ok(0),
                    "{other} sees {tenant}"
                );
            }
        }
    }
    // 同名 SCHEMA の `s.src`: 自分の SCHEMA の行だけを読む。
    for (tenant, want) in [("alice", 1u64), ("bob", 2)] {
        let s = &mut ddl_session();
        let mut t = core.new_session_transaction();
        tx_ok(&core, tenant, s, &mut t, "BEGIN");
        let out = tx_ok(
            &core,
            tenant,
            s,
            &mut t,
            &format!("CREATE TABLE ds_{tenant} AS SELECT id, a, t FROM s.src"),
        );
        assert_eq!(ctas_rows(&out), Some(want), "{tenant}");
        tx_ok(&core, tenant, s, &mut t, "COMMIT");
    }
    assert_eq!(ids(&core, "alice", "ds_alice"), vec![101]);
    assert_eq!(ids(&core, "bob", "ds_bob"), vec![201, 202]);
}

/// COMMIT 前、他セッションから見た dst は一度も作られていない名前と同じ結果。別セッションの書き込みは writer の待機で
/// `55P03`（名前によらない）。COMMIT 後は成功する。
#[test]
fn uncommitted_table_is_invisible_and_writer_is_held_until_commit() {
    let (core, _g) = world("sql3856-held");
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    tx_ok(&core, "alice", &mut s, &mut t, CTAS);
    for tenant in ["bob", "carol"] {
        assert_eq!(
            count(&core, tenant, "dst"),
            count(&core, tenant, "never_made"),
            "{tenant}"
        );
        assert_eq!(count(&core, tenant, "dst"), Err("42P01".to_string()));
        assert_eq!(
            code(auto(
                &core,
                tenant,
                "INSERT INTO src (id, a, t) VALUES (50, 1, 'q')"
            )),
            "55P03"
        );
    }
    tx_ok(&core, "alice", &mut s, &mut t, "COMMIT");
    auto_ok(
        &core,
        "bob",
        "INSERT INTO src (id, a, t) VALUES (50, 1, 'q')",
    );
}

/// 判定順: DDL 権限 → 作成先 → 未対応の形 → writer → 名前（`42P07`）→ 内側の検証。
#[test]
fn decision_order_matches_autocommit() {
    let (core, _g) = world("sql3856-order");
    auto_ok(&core, "alice", "CREATE TABLE existing (n INTEGER)");
    // 権限なしは、既存名・存在しない元表・SCHEMA 配下でも `42501`（表の有無を返さない）。
    for sql in [
        CTAS,
        "CREATE TABLE existing AS SELECT id FROM src",
        "CREATE TABLE nx AS SELECT id FROM no_such_table",
        "CREATE TABLE s.nx AS SELECT id FROM src",
    ] {
        let mut s = SessionState::default();
        let mut t = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
        assert_eq!(
            code(tx(&core, "alice", &mut s, &mut t, sql)),
            "42501",
            "{sql}"
        );
        assert_eq!(t.status(), TransactionStatus::Failed);
    }
    // 既存名 × 存在しない元表は `42P07`（autocommit と同じ優先順）。
    let auto_code = code(auto(
        &core,
        "alice",
        "CREATE TABLE existing AS SELECT id FROM no_such_table",
    ));
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    let txn_code = code(tx(
        &core,
        "alice",
        &mut s,
        &mut t,
        "CREATE TABLE existing AS SELECT id FROM no_such_table",
    ));
    assert_eq!(auto_code, "42P07");
    assert_eq!(txn_code, auto_code);
    // 存在しない元表は `42P01`。
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    assert_eq!(
        code(tx(
            &core,
            "alice",
            &mut s,
            &mut t,
            "CREATE TABLE nx AS SELECT id FROM no_such_table"
        )),
        "42P01"
    );
}

/// READ ONLY Tx は `25006`。他セッションが writer を保持している間は `55P03` で痕跡を残さない。
#[test]
fn read_only_and_writer_contention() {
    let (core, _g) = world("sql3856-ro");
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN READ ONLY");
    assert_eq!(code(tx(&core, "alice", &mut s, &mut t, CTAS)), "25006");

    let mut holder = ddl_session();
    let mut ht = core.new_session_transaction();
    tx_ok(&core, "bob", &mut holder, &mut ht, "BEGIN");
    tx_ok(
        &core,
        "bob",
        &mut holder,
        &mut ht,
        "INSERT INTO src (id, a, t) VALUES (70, 1, 'h')",
    );
    let mut s2 = ddl_session();
    let mut t2 = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s2, &mut t2, "BEGIN");
    assert_eq!(code(tx(&core, "alice", &mut s2, &mut t2, CTAS)), "55P03");
    tx_ok(&core, "bob", &mut holder, &mut ht, "ROLLBACK");
    assert_eq!(count(&core, "alice", "dst"), Err("42P01".to_string()));
}

/// 台帳必須モードで `operation_id` なしの `WITH DATA` は `23502`。何も残らない（fail-closed）。
#[test]
fn ledger_required_mode_rejects_without_operation_id() {
    let (core, _g) = world("sql3856-ledger");
    let core = core.with_ledger_mode(LedgerMode::Ledgered);
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    assert_eq!(code(tx(&core, "alice", &mut s, &mut t, CTAS)), "23502");
    tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
    assert_eq!(count(&core, "alice", "dst"), Err("42P01".to_string()));
}

/// `now()` は同じ Tx の `SELECT now()` と一致する。
#[test]
fn now_in_the_inner_query_is_the_transaction_start_time() {
    let (core, _g) = world("sql3856-now");
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    let SqlOutcome::Query(q) = tx_ok(&core, "alice", &mut s, &mut t, "SELECT now() AS n") else {
        panic!("query expected")
    };
    let expected = format!("{:?}", q.rows[0].cells[0]);
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut t,
        "CREATE TABLE dn AS SELECT id, now() AS n FROM src",
    );
    let SqlOutcome::Query(r) = tx_ok(&core, "alice", &mut s, &mut t, "SELECT n FROM dn") else {
        panic!("query expected")
    };
    for row in &r.rows {
        assert_eq!(format!("{:?}", row.cells[0]), expected);
    }
    tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
}

/// 世代の再利用: Tx 内の CTAS → 同じ Tx で読む → ROLLBACK → 別テナントが同名の表を別内容で作る。
/// 読むと新しい内容だけが返り、Tx 内の内容が漏れない。
#[test]
fn rolled_back_table_content_does_not_leak_through_name_reuse() {
    let (core, _g) = world("sql3856-reuse");
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    tx_ok(&core, "alice", &mut s, &mut t, CTAS);
    assert_eq!(ids_in_txn(&core, &mut s, &mut t, "dst"), vec![1, 2]);
    tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
    auto_ok(&core, "bob", "CREATE TABLE dst AS SELECT id, a, t FROM src");
    assert_eq!(ids(&core, "bob", "dst"), vec![3]);
    assert_eq!(count(&core, "alice", "dst"), Ok(0));
}

fn ids_in_txn<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    table: &str,
) -> Vec<i64> {
    match tx_ok(
        core,
        "alice",
        s,
        t,
        &format!("SELECT id FROM {table} ORDER BY id"),
    ) {
        SqlOutcome::Query(r) => r
            .rows
            .iter()
            .map(|row| match row.cells[0] {
                Cell::SignedInteger(v) => v,
                ref o => panic!("unexpected {o:?}"),
            })
            .collect(),
        other => panic!("unexpected {other:?}"),
    }
}

/// 暗黙 Tx（WIRE-16）: `INSERT; CTAS` が 1 つの Tx で確定し、後続の失敗では INSERT も表も残らない。
#[test]
fn implicit_transaction_commits_or_rolls_back_as_a_unit() {
    let (core, _g) = world("sql3856-implicit");
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    core.begin_implicit_transaction(&mut t, &s)
        .expect("begin implicit");
    for sql in ["INSERT INTO src (id, a, t) VALUES (7, 70, 'x')", CTAS] {
        tx_ok(&core, "alice", &mut s, &mut t, sql);
    }
    t.commit_implicit(&mut s).expect("commit");
    assert_eq!(ids(&core, "alice", "dst"), vec![1, 2, 7]);

    let mut t = core.new_session_transaction();
    core.begin_implicit_transaction(&mut t, &s)
        .expect("begin implicit");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut t,
        "INSERT INTO src (id, a, t) VALUES (8, 80, 'y')",
    );
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut t,
        "CREATE TABLE dst2 AS SELECT id FROM src",
    );
    assert!(tx(
        &core,
        "alice",
        &mut s,
        &mut t,
        "SELECT * FROM no_such_table"
    )
    .is_err());
    t.abort_implicit();
    assert_eq!(ids(&core, "alice", "src"), vec![1, 2, 7]);
    assert_eq!(count(&core, "alice", "dst2"), Err("42P01".to_string()));
}

/// `USING OPERATION_ID`・`IF NOT EXISTS`・`WITH NO DATA` は writer を取る前に拒否する（受け皿 #3859）。
#[test]
// tracked: #3859
fn operation_id_if_not_exists_and_no_data_forms_are_rejected_without_the_writer() {
    let (core, _g) = world("sql3856-forms");
    for sql in [
        "CREATE TABLE dst AS SELECT id FROM src USING OPERATION_ID 'op-1'",
        "CREATE TABLE IF NOT EXISTS dst AS SELECT id FROM src",
        "CREATE TABLE dst AS SELECT id FROM src WITH NO DATA",
    ] {
        let mut holder = ddl_session();
        let mut ht = core.new_session_transaction();
        tx_ok(&core, "bob", &mut holder, &mut ht, "BEGIN");
        let mut s = ddl_session();
        let mut t = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
        // 他セッションが writer を保持していても `55P03` ではなく `0A000`（writer を待たない）。
        tx_ok(
            &core,
            "bob",
            &mut holder,
            &mut ht,
            "INSERT INTO src (id, a, t) VALUES (70, 1, 'h')",
        );
        assert_eq!(
            code(tx(&core, "alice", &mut s, &mut t, sql)),
            "0A000",
            "{sql}"
        );
        tx_ok(&core, "bob", &mut holder, &mut ht, "ROLLBACK");
    }
    assert_eq!(count(&core, "alice", "dst"), Err("42P01".to_string()));
}

/// 同じ Tx で DDL を積んだ後の CTAS は拒否する（受け皿 #3860）。
#[test]
// tracked: #3860
fn ctas_after_ddl_in_the_same_transaction_is_rejected() {
    let (core, _g) = world("sql3856-after-ddl");
    for first in [
        "CREATE TABLE early (n INTEGER)",
        "CREATE TABLE early AS SELECT id FROM src",
    ] {
        let mut s = ddl_session();
        let mut t = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
        tx_ok(&core, "alice", &mut s, &mut t, first);
        assert_eq!(
            code(tx(&core, "alice", &mut s, &mut t, CTAS)),
            "0A000",
            "{first}"
        );
        assert_eq!(t.status(), TransactionStatus::Failed);
        tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
    }
}

/// SCHEMA 配下の作成先（修飾名・`search_path` で解決した未修飾名）は writer を取る前に拒否する（受け皿 #3861）。
#[test]
// tracked: #3861
fn schema_scoped_target_is_rejected_without_the_writer() {
    let (core, _g) = world("sql3856-schema-target");
    for pre in [None, Some("SET search_path TO s")] {
        let mut s = ddl_session();
        let mut t = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
        if let Some(pre) = pre {
            let _ = tx(&core, "alice", &mut s, &mut t, pre);
        }
        let sql = if pre.is_some() {
            "CREATE TABLE dst AS SELECT id FROM src"
        } else {
            "CREATE TABLE s.dst AS SELECT id FROM src"
        };
        let r = tx(&core, "alice", &mut s, &mut t, sql);
        if pre.is_none() {
            assert_eq!(code(r), "0A000", "{sql}");
            // writer を取っていないため、別セッションの書き込みは通る。
            auto_ok(
                &core,
                "bob",
                "INSERT INTO src (id, a, t) VALUES (60, 1, 'q')",
            );
        }
        let _ = tx(&core, "alice", &mut s, &mut t, "ROLLBACK");
    }
}

/// 一時表の CTAS は autocommit でも未対応で、Tx 固有の欠落ではない。構文段で writer・カタログに触れず拒否する。
#[test]
// intentional: docs/design/ctas-column-inference.md
fn temp_table_ctas_is_rejected_before_the_writer() {
    let (core, _g) = world("sql3856-temp");
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    assert_eq!(
        code(tx(
            &core,
            "alice",
            &mut s,
            &mut t,
            "CREATE TEMP TABLE tmp AS SELECT id FROM src"
        )),
        "0A000"
    );
    auto_ok(
        &core,
        "bob",
        "INSERT INTO src (id, a, t) VALUES (61, 1, 'q')",
    );
}

/// `CTAS` を確認回数 `fire_after` の後で期限切れにする Tx 内で実行し、SQLSTATE（成功なら `ok`）を返す。
fn ctas_expiring_after(core: &EngineCore, fire_after: u32) -> String {
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    tx_ok(core, "alice", &mut s, &mut t, "BEGIN");
    let r = {
        let _p = engine::interrupt::install_fire_after_checks_counting_immediate(fire_after);
        tx(core, "alice", &mut s, &mut t, CTAS)
    };
    let out = match r {
        Ok(_) => "ok".to_string(),
        Err(e) => e.wire_code().to_string(),
    };
    if out != "ok" {
        assert_eq!(t.status(), TransactionStatus::Failed);
    }
    tx_ok(core, "alice", &mut s, &mut t, "ROLLBACK");
    out
}

/// 総確認数を二分探索で求める（`fire_after` が総確認数以上なら成功する単調性を使う）。
fn total_check_points(core: &EngineCore) -> u32 {
    let (mut lo, mut hi) = (0u32, 1_000_000u32);
    assert_eq!(ctas_expiring_after(core, hi), "ok");
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if ctas_expiring_after(core, mid) == "ok" {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    lo
}

/// 期限・切断の確認点は、どこで発火しても `57014` で表も行も残さない。確認数は行数に応じて増える（行ループで効く）。
#[test]
fn deadline_fires_inside_the_row_loop_and_leaves_nothing() {
    let (core, _g) = world("sql3856-deadline");
    let small = total_check_points(&core);
    for i in 0..300u32 {
        auto_ok(
            &core,
            "alice",
            &format!(
                "INSERT INTO src (id, a, t) VALUES ({}, 1, 'x') USING OPERATION_ID 'bulk-{i}'",
                1000 + i
            ),
        );
    }
    let total = total_check_points(&core);
    assert!(
        total > small,
        "checks must grow with rows: {small} -> {total}"
    );
    for n in [0, 1, 2, total / 4, total / 2, total - 2, total - 1] {
        assert_eq!(ctas_expiring_after(&core, n), "57014", "n={n} of {total}");
        assert_eq!(
            count(&core, "alice", "dst"),
            Err("42P01".to_string()),
            "n={n}"
        );
    }
    assert_eq!(ctas_expiring_after(&core, total), "ok");
}
