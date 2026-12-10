//! Tx 内の SCHEMA 配下の表の `RENAME COLUMN`・`ALTER COLUMN TYPE`（SQL-80・TABLE-27 のポインタ、Issue #4024）の結合テスト。
//! 設計記録: `docs/design/explicit-transaction.md`「#4024 の実装記録」。
//! 基準は同じ DDL を autocommit で流した世界。受理・ENUM の拒否・トリガのガード・後続文・状態・3 テナントを固定する。

use engine::core::EngineCore;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::Cell;
use engine::sql::SqlOutcome;

use crate::sql3746_common::*;

fn world(core: &EngineCore, tenant: &str) {
    auto_ok_as(core, tenant, "CREATE SCHEMA s");
    auto_ok_as(
        core,
        tenant,
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT, n INTEGER)",
    );
    for i in 1..=3 {
        auto_ok_as(
            core,
            tenant,
            &format!(
                "INSERT INTO s.t (id, body, n) VALUES ({i}, 'b{i}', {i}) USING OPERATION_ID 'w{i}'"
            ),
        );
    }
}

fn brief(r: &Result<SqlOutcome, SqlSurfaceError>) -> String {
    match r {
        Ok(_) => "ok".to_string(),
        Err(e) => format!("{}: {e}", e.wire_code()),
    }
}

fn dump(core: &EngineCore, tenant: &str) -> String {
    match auto_as(core, tenant, "SELECT * FROM s.t ORDER BY id LIMIT 1000") {
        Ok(SqlOutcome::Query(q)) => {
            let rows: Vec<Vec<&Cell>> = q.rows.iter().map(|r| r.cells.iter().collect()).collect();
            format!("{:?} {rows:?}", q.columns)
        }
        Ok(_) => "non-query".to_string(),
        Err(e) => e.wire_code().to_string(),
    }
}

/// 基準の autocommit と Tx 内で、結果と確定後の中身が一致する。
#[test]
fn accepted_shapes_match_autocommit() {
    let shapes = [
        "ALTER TABLE s.t RENAME COLUMN body TO b2",
        "ALTER TABLE s.t RENAME COLUMN body TO n",
        "ALTER TABLE s.t RENAME COLUMN nosuch TO b2",
        "ALTER TABLE s.t ALTER COLUMN n TYPE BIGINT",
        "ALTER TABLE s.t ALTER COLUMN n TYPE TEXT",
        "ALTER TABLE s.t ALTER COLUMN body TYPE VARCHAR(10)",
        "ALTER TABLE s.t ALTER COLUMN body TYPE VARCHAR(1)",
        "ALTER TABLE s.t ALTER COLUMN body TYPE INTEGER",
        "ALTER TABLE s.t ALTER COLUMN nosuch TYPE TEXT",
    ];
    for sql in shapes {
        let (base, _g1) = new_core("sql4024-base");
        world(&base, "alice");
        let before = dump(&base, "alice");
        let want = brief(&auto_as(&base, "alice", sql));
        let want_dump = dump(&base, "alice");

        let (core, _g2) = new_core("sql4024-tx");
        world(&core, "alice");
        let (mut session, mut txn) = begin_session(&core, None);
        let got = brief(&tx(&core, &mut session, &mut txn, sql));
        assert_eq!(got, want, "{sql}");
        let _ = tx(&core, &mut session, &mut txn, "COMMIT");
        if want == "ok" {
            assert_eq!(dump(&core, "alice"), want_dump, "{sql}");
        } else {
            assert_eq!(dump(&core, "alice"), before, "{sql}");
        }
    }
}

/// ENUM 型への変更は autocommit と同じ SQLSTATE で、`#` を含まない（Issue #3714）。
#[test]
fn enum_target_type_matches_autocommit() {
    for sql in [
        "ALTER TABLE s.t ALTER COLUMN body TYPE s.mood",
        "ALTER TABLE s.t ALTER COLUMN body TYPE s.mood[]",
    ] {
        let (base, _g0) = new_core("sql4024-enum-base");
        world(&base, "alice");
        auto_ok(&base, "CREATE TYPE s.mood AS ENUM ('a', 'b')");
        // 型名の SCHEMA 修飾の解決にはテナントを束縛したセッションが要る（Tx 側の `begin_session` と同じ）。
        let mut bound = ddl_session();
        assert!(bound.bind_resolution_tenant("alice"));
        let want = brief(&base.execute_sql_in_session(&ctx("alice"), &mut bound, sql));
        let (core, _g) = new_core("sql4024-enum");
        world(&core, "alice");
        auto_ok(&core, "CREATE TYPE s.mood AS ENUM ('a', 'b')");
        let (mut session, mut txn) = begin_session(&core, None);
        let with_table = brief(&tx(&core, &mut session, &mut txn, sql));
        assert!(!with_table.contains('#'), "{sql}: {with_table}");
        assert_eq!(with_table, want, "{sql}");
    }
}

/// 改名の後は非 DDL が閉じ、`ROLLBACK TO` で戻る。COMMIT・ROLLBACK の後の状態も確かめる。
/// intentional: docs/design/alter-table-rename-column.md
#[test]
fn rename_column_state_and_savepoints() {
    let (core, _g) = new_core("sql4024-rename");
    world(&core, "alice");
    let (mut session, mut txn) = begin_session(&core, None);
    let rn = "ALTER TABLE s.t RENAME COLUMN body TO b2";
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT before");
    tx_ok(&core, &mut session, &mut txn, rn);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT after");
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, "SELECT b2 FROM s.t"),
        "0A000"
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO after");
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, "SELECT b2 FROM s.t"),
        "0A000"
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO before");
    tx_ok(&core, &mut session, &mut txn, "SELECT body FROM s.t");
    tx_ok(&core, &mut session, &mut txn, rn);
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    auto_ok(&core, "SELECT b2 FROM s.t");
    let old = auto_as(&core, "alice", "SELECT body FROM s.t").expect_err("renamed");
    assert_eq!(old.wire_code(), "42703");

    let (mut s2, mut t2) = begin_session(&core, None);
    tx_ok(
        &core,
        &mut s2,
        &mut t2,
        "ALTER TABLE s.t RENAME COLUMN b2 TO b3",
    );
    tx_ok(&core, &mut s2, &mut t2, "ROLLBACK");
    auto_ok(&core, "SELECT b2 FROM s.t");
}

/// 型変更の後の後続文は新しい型に従い、`ROLLBACK TO` で戻る。
#[test]
fn alter_type_later_statements_follow_new_type() {
    let (core, _g) = new_core("sql4024-type");
    world(&core, "alice");
    let (mut session, mut txn) = begin_session(&core, None);
    let ins = "INSERT INTO s.t (id, body) VALUES (9, 'toolong') USING OPERATION_ID 'x9'";
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT sp");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE s.t ALTER COLUMN body TYPE VARCHAR(3)",
    );
    assert_eq!(tx_code(&core, &mut session, &mut txn, ins), "22001");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO sp");
    tx_ok(&core, &mut session, &mut txn, ins);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(ids_of(&core, "alice", "s.t"), Ok(vec![1, 2, 3]));
}

fn trigger_world(core: &EngineCore, tenant: &str, update_of: &str) {
    world(core, tenant);
    auto_ok_as(
        core,
        tenant,
        "CREATE FUNCTION s.f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$",
    );
    auto_ok_as(
        core,
        tenant,
        &format!(
            "CREATE TRIGGER g BEFORE UPDATE OF {update_of} ON s.t FOR EACH ROW EXECUTE FUNCTION s.f()"
        ),
    );
}

/// 列を参照するトリガがあれば autocommit と同じ `0A000`。無関係な列は受理する。
// intentional: docs/design/explicit-transaction.md
#[test]
fn trigger_guard_matches_autocommit() {
    let shapes = [
        "ALTER TABLE s.t RENAME COLUMN n TO n2",
        "ALTER TABLE s.t ALTER COLUMN n TYPE BIGINT",
        "ALTER TABLE s.t RENAME COLUMN body TO b2",
        "ALTER TABLE s.t ALTER COLUMN body TYPE VARCHAR(10)",
    ];
    let mut saw_reject = false;
    for sql in shapes {
        let (base, _g1) = new_core("sql4024-trg-base");
        trigger_world(&base, "alice", "n");
        let want = brief(&auto_as(&base, "alice", sql));
        saw_reject |= want.starts_with("0A000");
        let (core, _g2) = new_core("sql4024-trg-tx");
        trigger_world(&core, "alice", "n");
        let before = dump(&core, "alice");
        let (mut session, mut txn) = begin_session(&core, None);
        assert_eq!(
            brief(&tx(&core, &mut session, &mut txn, sql)),
            want,
            "{sql}"
        );
        let _ = tx(&core, &mut session, &mut txn, "ROLLBACK");
        assert_eq!(dump(&core, "alice"), before, "{sql}");
    }
    assert!(saw_reject);
}

/// 他テナントの同名の表・トリガの有無が、alice の判定にも文言にも現れない。
/// intentional: docs/design/alter-table-rename-column.md
#[test]
fn other_tenants_triggers_do_not_leak() {
    let sql = "ALTER TABLE s.t ALTER COLUMN n TYPE BIGINT";
    let (solo, _g0) = new_core("sql4024-solo");
    trigger_world(&solo, "alice", "n");
    let (mut s0, mut t0) = begin_session(&solo, None);
    let alone = brief(&tx(&solo, &mut s0, &mut t0, sql));
    assert!(alone.starts_with("0A000"), "{alone}");

    // alice のトリガは対象列を参照せず、bob・carol は参照する世界。
    let (core, _g) = new_core("sql4024-tenants");
    trigger_world(&core, "alice", "body");
    trigger_world(&core, "bob", "n");
    trigger_world(&core, "carol", "n");
    let (mut s, mut t) = begin_session(&core, None);
    let got = brief(&tx(&core, &mut s, &mut t, sql));
    assert_eq!(got, "ok");
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    assert_eq!(dump(&core, "bob"), dump(&solo, "alice"));

    // 逆: alice が参照し、他テナントは参照しない。文言は単独の世界と同じ。
    let (core2, _g2) = new_core("sql4024-tenants2");
    trigger_world(&core2, "alice", "n");
    trigger_world(&core2, "bob", "body");
    trigger_world(&core2, "carol", "body");
    let (mut s2, mut t2) = begin_session(&core2, None);
    assert_eq!(brief(&tx(&core2, &mut s2, &mut t2, sql)), alone);
}
