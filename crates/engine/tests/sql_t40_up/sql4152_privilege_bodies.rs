//! 権限の DDL だけを積んだ明示 Tx の書き込みの周辺の固定（Issue #4152。SQL-80・SQL-40 のポインタ）。
//! トリガ本体の書き込み先の ACL、ビュー経由の書き込み・DO の意図的な拒否、COPY FROM の開始、巻き戻し、3 テナントの不可視。

use engine::sql::transaction::TransactionStatus;

use crate::sql4039_common::{member, observe, owner, run, step, step_ok, world, TENANTS};

const FIXED: &str = "this statement is not supported after privilege, policy, role or trigger DDL inside a transaction block yet";

const TRIGGER_SETUP: &[&str] = &[
    "GRANT USAGE ON SCHEMA s TO rb",
    "CREATE TABLE lg (a TEXT)",
    "GRANT SELECT, INSERT ON lg TO rb",
    "CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO lg (a) VALUES ('fired'); RETURN NEW; END $$",
    "CREATE TRIGGER g AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION trg()",
];

/// BEGIN 前に作った行トリガの本体が書く表の権限を同じ Tx で変えても、外側の DML とログの結果がオラクルと一致する。
#[test]
fn trigger_body_target_acl_matches_the_oracle() {
    for (pre, ddl) in [
        (&[][..], "REVOKE INSERT ON lg FROM rb"),
        (
            &["REVOKE INSERT ON lg FROM rb"][..],
            "GRANT INSERT ON lg TO rb",
        ),
        (&[][..], "REVOKE INSERT ON s.t FROM rb"),
    ] {
        let mut results = Vec::new();
        for oracle in [true, false] {
            let (core, _g) = world(&format!("sql4152-trg-{oracle}"), false);
            let mut a = owner(0);
            let mut m = member(0);
            for q in TRIGGER_SETUP.iter().chain(pre) {
                run(&core, "alice", &mut a, q);
            }
            if oracle {
                run(&core, "alice", &mut a, ddl);
            }
            let mut txn = core.new_session_transaction();
            step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
            if !oracle {
                step_ok(&core, "alice", &mut a, &mut txn, ddl);
            }
            let r = step(
                &core,
                "alice",
                &mut m,
                &mut txn,
                "INSERT INTO s.t (a) VALUES ('n')",
            );
            let status = txn.status();
            let log = if status == TransactionStatus::Failed {
                String::new()
            } else {
                step(&core, "alice", &mut a, &mut txn, "SELECT a FROM lg")
            };
            let _ = step(&core, "alice", &mut a, &mut txn, "ROLLBACK");
            results.push((r, status, log));
        }
        assert_eq!(results[0], results[1], "{ddl}");
    }
}

/// ビュー経由の書き込みと DO は、権限の DDL の後は固定文言の `0A000` で閉じる（意図的な拒否）。
// intentional: docs/design/explicit-transaction.md
// 根拠の節: 「#4152 の実装記録」
#[test]
fn view_writes_and_do_stay_closed() {
    for sql in [
        "INSERT INTO v (a) VALUES ('n')",
        "UPDATE v SET a = 'u'",
        "DELETE FROM v",
        "DO $$ BEGIN NULL; END $$",
    ] {
        let (core, _g) = world("sql4152-closed", false);
        let mut a = owner(0);
        run(&core, "alice", &mut a, "CREATE VIEW v AS SELECT a FROM t");
        let mut txn = core.new_session_transaction();
        step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
        step_ok(&core, "alice", &mut a, &mut txn, "GRANT SELECT ON t TO rc");
        let r = step(&core, "alice", &mut a, &mut txn, sql);
        assert!(r.starts_with("0A000|") && r.contains(FIXED), "{sql}: {r}");
        assert!(!r.contains(" v ") && !r.contains("rc"), "{sql}: {r}");
        assert_eq!(txn.status(), TransactionStatus::Failed, "{sql}");
    }
}

/// 一時表の `COPY FROM` は権限の DDL の後も開始できる（Issue #4341）。RLS との混在は受理し、行セキュリティで
/// `42501`（オラクルと同じ）。
#[test]
fn mixtures_and_temp_copy_are_accepted() {
    let (core, _g) = world("sql4152-mix", false);
    let mut a = owner(0);
    run(&core, "alice", &mut a, "CREATE TEMP TABLE tmp (a TEXT)");
    for (ddls, sql) in [
        (
            &[
                "GRANT SELECT ON t TO rc",
                "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
            ][..],
            "INSERT INTO t (a) VALUES ('n')",
        ),
        (&["GRANT SELECT ON t TO rc"][..], "COPY tmp FROM STDIN"),
    ] {
        let mut txn = core.new_session_transaction();
        step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
        for d in ddls {
            step_ok(&core, "alice", &mut a, &mut txn, d);
        }
        let r = step(&core, "alice", &mut a, &mut txn, sql);
        let want = if sql.starts_with("COPY") {
            "copy-from ok"
        } else {
            "42501|new row violates row-level security policy"
        };
        assert!(r.starts_with(want), "{sql}: {r}");
        let _ = step(&core, "alice", &mut a, &mut txn, "ROLLBACK");
    }
}

/// COPY FROM は同じ Tx の REVOKE の後に開始すると `42501`、GRANT の後は開始まで通る（開始だけを観測し ROLLBACK する）。
#[test]
fn copy_from_follows_the_write_txn() {
    let (core, _g) = world("sql4152-copy", false);
    let mut a = owner(0);
    let mut m = member(0);
    let mut txn = core.new_session_transaction();
    step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
    step_ok(
        &core,
        "alice",
        &mut a,
        &mut txn,
        "REVOKE INSERT ON t FROM rb",
    );
    let r = step(&core, "alice", &mut m, &mut txn, "COPY t FROM STDIN");
    assert!(r.starts_with("42501|"), "{r}");
    step_ok(&core, "alice", &mut a, &mut txn, "ROLLBACK");

    run(&core, "alice", &mut a, "REVOKE INSERT ON t FROM rb");
    let mut txn = core.new_session_transaction();
    step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
    step_ok(&core, "alice", &mut a, &mut txn, "GRANT INSERT ON t TO rb");
    let r = step(&core, "alice", &mut m, &mut txn, "COPY t FROM STDIN");
    assert_eq!(r, "copy-from ok");
    step_ok(&core, "alice", &mut a, &mut txn, "ROLLBACK");
}

/// TRUNCATE ... CASCADE の閉包の再判定は write txn を読む（子表の TRUNCATE 権限を同じ Tx で REVOKE すると `42501`）。
#[test]
fn truncate_cascade_closure_reads_the_write_txn() {
    let mut results = Vec::new();
    for oracle in [true, false] {
        let (core, _g) = world(&format!("sql4152-cascade-{oracle}"), false);
        let mut a = owner(0);
        let mut m = member(0);
        run(
            &core,
            "alice",
            &mut a,
            "CREATE TABLE par (id BIGINT PRIMARY KEY)",
        );
        run(
            &core,
            "alice",
            &mut a,
            "CREATE TABLE child (a BIGINT REFERENCES par (id))",
        );
        run(&core, "alice", &mut a, "GRANT TRUNCATE ON par, child TO rb");
        let ddl = "REVOKE TRUNCATE ON child FROM rb";
        if oracle {
            run(&core, "alice", &mut a, ddl);
        }
        let mut txn = core.new_session_transaction();
        step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
        if !oracle {
            step_ok(&core, "alice", &mut a, &mut txn, ddl);
        }
        results.push(step(
            &core,
            "alice",
            &mut m,
            &mut txn,
            "TRUNCATE par CASCADE",
        ));
        let _ = step(&core, "alice", &mut a, &mut txn, "ROLLBACK");
    }
    assert_eq!(results[0], results[1]);
    assert!(results[1].starts_with("42501|"), "{results:?}");
}

/// 巻き戻し: ROLLBACK の後は古い権限、COMMIT の後は新しい権限。SAVEPOINT への ROLLBACK TO と積み直しも追随する。
#[test]
fn rewinds_follow_the_privilege_state_for_writes() {
    let ins = "INSERT INTO t (a) VALUES ('n')";
    let (core, _g) = world("sql4152-rw", false);
    let mut a = owner(0);
    let mut m = member(0);
    let code = |s: &str| s.split('|').next().unwrap_or(s).to_string();
    let mut txn = core.new_session_transaction();
    step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
    step_ok(&core, "alice", &mut a, &mut txn, "SAVEPOINT p");
    step_ok(
        &core,
        "alice",
        &mut a,
        &mut txn,
        "REVOKE INSERT ON t FROM rb",
    );
    step_ok(&core, "alice", &mut a, &mut txn, "ROLLBACK TO p");
    assert_eq!(step(&core, "alice", &mut m, &mut txn, ins), "Insert");
    step_ok(
        &core,
        "alice",
        &mut a,
        &mut txn,
        "REVOKE INSERT ON t FROM rb",
    );
    assert_eq!(code(&step(&core, "alice", &mut m, &mut txn, ins)), "42501");
    assert_eq!(txn.status(), TransactionStatus::Failed);
    step_ok(&core, "alice", &mut a, &mut txn, "ROLLBACK");
    assert_eq!(observe(&core, "alice", member(0), ins), "Insert");
    let mut txn = core.new_session_transaction();
    step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
    step_ok(
        &core,
        "alice",
        &mut a,
        &mut txn,
        "REVOKE INSERT ON t FROM rb",
    );
    step_ok(&core, "alice", &mut a, &mut txn, "COMMIT");
    assert_eq!(code(&observe(&core, "alice", member(0), ins)), "42501");
}

/// 未コミットの REVOKE と書き込みは他テナント・別セッションに現れず、他テナントの行は変わらない。
#[test]
fn uncommitted_writes_are_invisible_to_others() {
    let sel = "SELECT a FROM s.t ORDER BY a";
    let (core, _g) = world("sql4152-ten", true);
    let before: Vec<String> = TENANTS
        .iter()
        .enumerate()
        .map(|(i, t)| observe(&core, t, owner(i), sel))
        .collect();
    let mut a = owner(0);
    let mut m = member(0);
    run(
        &core,
        "alice",
        &mut owner(0),
        "GRANT USAGE ON SCHEMA s TO rb",
    );
    let mut txn = core.new_session_transaction();
    step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
    step_ok(
        &core,
        "alice",
        &mut a,
        &mut txn,
        "REVOKE DELETE ON s.t FROM rb",
    );
    assert_eq!(
        step(&core, "alice", &mut m, &mut txn, "UPDATE s.t SET a = 'u'"),
        "UPDATE 1"
    );
    for (i, t) in TENANTS.iter().enumerate().skip(1) {
        assert_eq!(observe(&core, t, owner(i), sel), before[i], "{t}");
    }
    assert_eq!(observe(&core, "alice", owner(0), sel), before[0]);
    assert!(step(&core, "alice", &mut m, &mut txn, "DELETE FROM s.t").starts_with("42501|"));
    step_ok(&core, "alice", &mut a, &mut txn, "ROLLBACK");
    for (i, t) in TENANTS.iter().enumerate() {
        assert_eq!(observe(&core, t, owner(i), sel), before[i], "{t}");
    }
}

/// 他テナントの定義の有無で、alice の応答（全文）が変わらない。
#[test]
fn responses_do_not_depend_on_other_tenants_for_writes() {
    let observe_all = |with_others: bool| {
        let (core, _g) = world(&format!("sql4152-resp-{with_others}"), with_others);
        let mut out = Vec::new();
        for ddl in ["REVOKE INSERT ON t FROM rb", "GRANT INSERT ON t TO rc"] {
            for sql in [
                "INSERT INTO t (a) VALUES ('n')",
                "UPDATE t SET a = 'u'",
                "COPY t FROM STDIN",
                "INSERT INTO nosuch (a) VALUES ('n')",
            ] {
                let mut a = owner(0);
                let mut m = member(0);
                let mut txn = core.new_session_transaction();
                step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
                step_ok(&core, "alice", &mut a, &mut txn, ddl);
                out.push(step(&core, "alice", &mut m, &mut txn, sql));
                let _ = step(&core, "alice", &mut a, &mut txn, "ROLLBACK");
            }
        }
        out
    };
    assert_eq!(observe_all(false), observe_all(true));
}
