//! 権限の DDL だけを積んだ Tx でも閉じたままの形（書き込み系・列挙外の形・他の DDL との混在）と、巻き戻し・他テナントの
//! 不可視の固定（Issue #4151。SQL-80・SQL-40 のポインタ）。拒否の文言は固定で、対象の名前・存在を含まない。

use engine::sql::transaction::TransactionStatus;

use crate::sql4151_common::{ctx, member, observe, owner, run, step, step_ok, world};

const FIXED: &str = "this statement is not supported after privilege, policy, role or trigger DDL inside a transaction block yet";
const GRANT: &str = "GRANT SELECT ON t TO rc";
const REVOKE: &str = "REVOKE SELECT ON t FROM rb";

fn assert_fixed(r: &str, what: &str) {
    assert!(r.starts_with("0A000") && r.contains(FIXED), "{what}: {r}");
    assert!(!r.contains("s.t") && !r.contains("rb"), "{what}: {r}");
}

/// 書き込み系は受理する（Issue #4152）。所有者相当の主体で、許可リストだけを観測する。
// intentional: docs/design/rejection-pin-annotation.md
#[test]
fn writes_are_accepted() {
    for sql in [
        "INSERT INTO s.t (a) VALUES ('n')",
        "UPDATE s.t SET a = 'u'",
        "DELETE FROM s.t",
        "TRUNCATE s.t",
        "INSERT INTO t (a) SELECT a FROM s.t",
        "EXPLAIN INSERT INTO t (a) VALUES ('n')",
        "EXPLAIN UPDATE t SET a = 'u'",
        "EXPLAIN ANALYZE DELETE FROM t",
        "COPY t FROM STDIN",
    ] {
        let (core, _g) = world("sql4151-w", false);
        let mut a = owner(0);
        let mut txn = core.new_session_transaction();
        step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
        step_ok(&core, "alice", &mut a, &mut txn, GRANT);
        let r = step(&core, "alice", &mut a, &mut txn, sql);
        assert!(!r.starts_with("0A000"), "{sql}: {r}");
    }
}

/// 列挙外の形（結合 DML・データ変更 CTE・CTAS・SEQUENCE 関数・カーソル）も閉じたまま（意図的な拒否）。
// intentional: docs/design/explicit-transaction.md
// 根拠の節: 「#4155 の整理記録」
#[test]
fn unlisted_forms_stay_closed() {
    for sql in [
        "UPDATE s.t SET a = x.a FROM s.t AS x",
        "DELETE FROM s.t USING s.t AS x WHERE s.t.a = x.a",
        "WITH d AS (DELETE FROM s.t RETURNING a) SELECT a FROM d",
        "CREATE TABLE s.t2 AS SELECT a FROM s.t",
        "DECLARE c CURSOR FOR SELECT a FROM t",
    ] {
        let (core, _g) = world("sql4151-u", false);
        let mut a = owner(0);
        let mut txn = core.new_session_transaction();
        step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
        step_ok(&core, "alice", &mut a, &mut txn, GRANT);
        let r = step(&core, "alice", &mut a, &mut txn, sql);
        assert!(r.contains('|') && !r.starts_with("rows"), "{sql}: {r}");
    }
}

/// 他の DDL・他種別との混在は、読み取りも固定文言で閉じる（意図的な拒否）。
// intentional: docs/design/explicit-transaction.md
// 根拠の節: 「#4155 の整理記録」
#[test]
fn mixtures_stay_closed() {
    let mixes: &[&[&str]] = &[
        &["GRANT USAGE ON SCHEMA s TO rc", GRANT],
        &[GRANT, "ALTER TABLE t ENABLE ROW LEVEL SECURITY"],
        &[
            GRANT,
            "CREATE ROLE rz",
            "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        ],
        &[GRANT, "CREATE TABLE late (a TEXT)"],
        &[GRANT, "ALTER TABLE t RENAME TO t2"],
        &[GRANT, "CREATE SCHEMA s2"],
    ];
    for ddls in mixes {
        let (core, _g) = world("sql4151-m", false);
        let mut a = owner(0);
        let mut txn = core.new_session_transaction();
        step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
        for d in *ddls {
            step_ok(&core, "alice", &mut a, &mut txn, d);
        }
        let r = step(&core, "alice", &mut a, &mut txn, "SELECT a FROM s.t");
        assert!(r.starts_with("0A000"), "{ddls:?}: {r}");
        assert_eq!(txn.status(), TransactionStatus::Failed, "{ddls:?}");
    }
}

/// 巻き戻し: ROLLBACK の後は古い権限、COMMIT の後は新しい権限。DDL の前後の `ROLLBACK TO`・積み直しも追随する。
#[test]
fn rewinds_follow_the_privilege_state() {
    let sel = "SELECT a FROM t ORDER BY a";
    let (core, _g) = world("sql4151-rw", false);
    let mut a = owner(0);
    let mut m = member(0);
    let code = |s: &str| s.split('|').next().unwrap_or(s).to_string();
    // ROLLBACK
    let mut txn = core.new_session_transaction();
    step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
    step_ok(&core, "alice", &mut a, &mut txn, REVOKE);
    assert_eq!(code(&step(&core, "alice", &mut m, &mut txn, sel)), "42501");
    assert!(observe(&core, "alice", member(0), sel).starts_with("rows"));
    step_ok(&core, "alice", &mut a, &mut txn, "ROLLBACK");
    assert!(observe(&core, "alice", member(0), sel).starts_with("rows"));
    // DDL の前の SAVEPOINT への ROLLBACK TO、積み直し、COMMIT。
    let mut txn = core.new_session_transaction();
    step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
    step_ok(&core, "alice", &mut a, &mut txn, "SAVEPOINT p");
    step_ok(&core, "alice", &mut a, &mut txn, REVOKE);
    step_ok(&core, "alice", &mut a, &mut txn, "ROLLBACK TO p");
    assert!(step(&core, "alice", &mut m, &mut txn, sel).starts_with("rows"));
    step_ok(&core, "alice", &mut a, &mut txn, REVOKE);
    assert_eq!(code(&step(&core, "alice", &mut m, &mut txn, sel)), "42501");
    step_ok(&core, "alice", &mut a, &mut txn, "ROLLBACK TO p");
    step_ok(&core, "alice", &mut a, &mut txn, REVOKE);
    step_ok(&core, "alice", &mut a, &mut txn, "COMMIT");
    assert_eq!(code(&observe(&core, "alice", member(0), sel)), "42501");
    // Failed の後は ROLLBACK でしか戻れない。
    let mut txn = core.new_session_transaction();
    step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
    step_ok(&core, "alice", &mut a, &mut txn, "GRANT SELECT ON t TO rb");
    let _ = step(&core, "alice", &mut m, &mut txn, "SELECT a FROM nosuch");
    assert_eq!(txn.status(), TransactionStatus::Failed);
    step_ok(&core, "alice", &mut a, &mut txn, "ROLLBACK");
}

/// 未コミットの権限変更は、同じテナントの別セッション・他テナントに現れず、他テナントの同名の表・ロールの判定も変えない。
#[test]
fn uncommitted_privilege_ddl_is_invisible_to_others() {
    let sel = "SELECT a FROM t ORDER BY a";
    let (core, _g) = world("sql4151-ten", true);
    let mut a = owner(0);
    let mut m = member(0);
    let mut txn = core.new_session_transaction();
    step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
    step_ok(&core, "alice", &mut a, &mut txn, REVOKE);
    assert!(step(&core, "alice", &mut m, &mut txn, sel).starts_with("42501"));
    for (i, t) in ["alice", "bob", "carol"].iter().enumerate() {
        let r = observe(&core, t, member(i), sel);
        assert!(r.starts_with("rows") || r.starts_with("42501"), "{t}: {r}");
        if i == 0 {
            assert!(r.starts_with("rows"), "{t}: {r}");
        }
    }
    step_ok(&core, "alice", &mut a, &mut txn, "ROLLBACK");
}

/// 他テナントの定義の有無で、alice の応答（全文）が変わらない。
#[test]
fn responses_do_not_depend_on_other_tenants() {
    let observe_all = |with_others: bool| {
        let (core, _g) = world(&format!("sql4151-resp-{with_others}"), with_others);
        let mut out = Vec::new();
        for ddl in [REVOKE, "GRANT SELECT ON t TO rc"] {
            for sql in [
                "SELECT a FROM t",
                "COPY t TO STDOUT",
                "SELECT a FROM nosuch",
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

/// 関数 EXECUTE の拒否集合も同じ write txn から引く。同じ Tx の `GRANT`／`REVOKE EXECUTE` の後は、UDF を呼ぶ読み取りが
/// オラクルと一致し、確定済みの ACL で決まらない。
// intentional: docs/design/explicit-transaction.md
// 根拠の節: 「#4155 の整理記録」
#[test]
fn function_execute_follows_the_write_txn() {
    let revoke_public = "REVOKE EXECUTE ON FUNCTION f FROM PUBLIC";
    let run_one = |in_txn: bool, pre: &[&str], ddl: &str, sql: &str| {
        let (core, _g) = world(&format!("sql4151-fn-{in_txn}"), false);
        let mut a = owner(0);
        let mut m = member(0);
        for q in ["CREATE FUNCTION f() RETURNS int LANGUAGE sql AS $$ SELECT 1 $$"]
            .iter()
            .chain(pre)
        {
            run(&core, "alice", &mut a, q);
        }
        if !in_txn {
            run(&core, "alice", &mut a, ddl);
        }
        let mut txn = core.new_session_transaction();
        step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
        if in_txn {
            step_ok(&core, "alice", &mut a, &mut txn, ddl);
        }
        core.load_session_udfs(&ctx("alice"), &mut m)
            .expect("load udfs");
        let out = step(&core, "alice", &mut m, &mut txn, sql);
        let _ = core.execute_sql_in_txn(&ctx("alice"), &mut a, &mut txn, "ROLLBACK");
        out
    };
    for sql in [
        "SELECT f()",
        "SELECT f() FROM t",
        "SELECT a FROM t WHERE f() = 1",
    ] {
        for (pre, ddl) in [
            (&[][..], revoke_public),
            (&[revoke_public][..], "GRANT EXECUTE ON FUNCTION f TO rb"),
        ] {
            let oracle = run_one(false, pre, ddl, sql);
            let target = run_one(true, pre, ddl, sql);
            // 受理する形はオラクルと一致し、閉じた形（ルーチンを呼ぶ定数 SELECT。意図的な拒否）は固定文言で拒否する。
            assert!(
                oracle == target || (target.starts_with("0A000") && target.contains(FIXED)),
                "{sql} / {ddl}: {oracle} / {target}"
            );
        }
    }
}

/// 一時表を参照する `COPY` は、権限の DDL の後は受理しない（意図的な拒否）。
// intentional: docs/design/explicit-transaction.md
// 根拠の節: 「#4155 の整理記録」
#[test]
fn temp_table_copy_stays_closed() {
    let (core, _g) = world("sql4151-temp", false);
    let mut a = owner(0);
    run(&core, "alice", &mut a, "CREATE TEMP TABLE tmp (a TEXT)");
    let mut txn = core.new_session_transaction();
    step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
    step_ok(&core, "alice", &mut a, &mut txn, GRANT);
    assert_fixed(
        &step(&core, "alice", &mut a, &mut txn, "COPY tmp TO STDOUT"),
        "temp copy",
    );
}
