//! 占有の前の判定（`writer_precheck`）と、占有の後の判定の間に権限・対象が変わったときのクレート内テスト（SQL-40・RLS-12・
//! SQL-80 のポインタ。Issue #4675）。前の判定を通っても、後の判定が変化を拾って拒否することを、同期点で別スレッドから
//! 変化を確定させて確かめる。文ごとの応答と占有の有無は `tests/table_rls/sql40_authorize_before_writer.rs` が受け持つ。

use super::matview_job_tests::{ctx, new_core_with, run_ok};
use super::EngineCore;
use crate::sql::mode::SessionState;
use crate::test_sync::SyncPoint;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Weak};

fn bound(id: u64, ddl: bool) -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant("alice"));
    s.bind_role_ids(id, id);
    if ddl {
        s.allow_ddl();
    }
    s
}

/// ロール `op`（1。運用者）・`act`（2。文を実行する）・`oth`（3）・`grp`（4）。
fn world(core: &EngineCore) {
    for r in ["op", "act", "oth", "grp"] {
        run_ok(core, "alice", &format!("CREATE ROLE {r}"));
    }
    for sql in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT)",
        "CREATE TABLE par (id BIGINT PRIMARY KEY)",
        "CREATE TABLE chi (id BIGINT PRIMARY KEY, p BIGINT REFERENCES par (id))",
        "CREATE SEQUENCE sq",
        "CREATE SCHEMA se",
        "GRANT INSERT ON t TO act",
        "GRANT USAGE, UPDATE ON SEQUENCE sq TO act",
        "GRANT TRUNCATE ON par, chi TO act",
        "ALTER SCHEMA se OWNER TO act",
        "GRANT oth TO act WITH ADMIN OPTION",
        "GRANT grp TO act",
        "CREATE TABLE mine (id BIGINT PRIMARY KEY)",
        "ALTER TABLE mine OWNER TO act",
        "CREATE VIEW lv AS SELECT id FROM mine",
        "ALTER VIEW lv OWNER TO act",
        "CREATE SCHEMA sc",
        "CREATE TABLE sc.t (id BIGINT PRIMARY KEY)",
        "CREATE VIEW sc.v AS SELECT id FROM sc.t",
        "GRANT USAGE ON SCHEMA sc TO act",
        "GRANT ALL ON sc.t, sc.v TO act",
    ] {
        core.execute_sql_in_session(&ctx("alice"), &mut bound(1, true), sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    // 関数は作成者が所有者になる。
    let f = "CREATE FUNCTION f(a BIGINT) RETURNS BIGINT LANGUAGE sql AS 'SELECT a + 1'";
    core.execute_sql_in_session(&ctx("alice"), &mut bound(2, true), f)
        .unwrap_or_else(|e| panic!("{f}: {e}"));
}

/// `sql` を `act` で流し、2 つの判定の間に運用者の `changes` を確定させる。応答の SQLSTATE（成功は `ok`）を返す。
fn run_with_change(label: &str, in_txn: bool, sql: &str, changes: &[&str]) -> String {
    let (core, _g) = new_core_with(label, None);
    let core = Arc::new(core);
    world(&core);
    let calls = Arc::new(AtomicUsize::new(0));
    let (weak, seen): (Weak<_>, _) = (Arc::downgrade(&core), Arc::clone(&calls));
    let changes: Vec<String> = changes.iter().map(|s| s.to_string()).collect();
    core.storage.set_sync_hook(Some(Arc::new(move |p| {
        // 変化の側の文も同じ同期点を通るので、最初の 1 回だけ反応する。
        if p != SyncPoint::WriterPrechecked || seen.fetch_add(1, Ordering::SeqCst) != 0 {
            return;
        }
        let core = weak.upgrade().expect("core");
        let changes = changes.clone();
        std::thread::spawn(move || {
            for sql in &changes {
                core.execute_sql_in_session(&ctx("alice"), &mut bound(1, true), sql)
                    .unwrap_or_else(|e| panic!("{sql}: {e}"));
            }
        })
        .join()
        .expect("join");
    })));
    let mut s = bound(2, false);
    let result = if in_txn {
        let mut t = core.new_session_transaction();
        core.execute_sql_in_txn(&ctx("alice"), &mut s, &mut t, "BEGIN")
            .expect("begin");
        core.execute_sql_in_txn(&ctx("alice"), &mut s, &mut t, sql)
            .map(|_| ())
    } else {
        core.execute_sql_in_session(&ctx("alice"), &mut s, sql)
            .map(|_| ())
    };
    assert!(calls.load(Ordering::SeqCst) >= 1, "{sql}: no sync point");
    match result {
        Ok(()) => "ok".to_string(),
        Err(e) => e.wire_code().to_string(),
    }
}

/// 前の判定を通った後の `REVOKE`・所有者の変更・`DROP`・作り直しは、占有の後の判定が拒否する。
#[test]
fn changes_between_the_two_checks_are_seen_by_the_second_one() {
    let recreated_function = [
        "DROP FUNCTION f",
        "CREATE FUNCTION f(a BIGINT) RETURNS BIGINT LANGUAGE sql AS 'SELECT a + 2'",
    ];
    let recreated_sequence = ["DROP SEQUENCE sq", "CREATE SEQUENCE sq"];
    let cases: &[(&str, &[&str], &str)] = &[
        (
            "SELECT nextval('sq')",
            &["REVOKE USAGE, UPDATE ON SEQUENCE sq FROM act"],
            "42501",
        ),
        ("SELECT nextval('sq')", &["DROP SEQUENCE sq"], "42P01"),
        ("SELECT nextval('sq')", &recreated_sequence, "42501"),
        (
            "SELECT setval('sq', 5)",
            &["REVOKE USAGE, UPDATE ON SEQUENCE sq FROM act"],
            "42501",
        ),
        (
            "INSERT INTO t (id, n) VALUES (1, nextval('sq'))",
            &["REVOKE USAGE, UPDATE ON SEQUENCE sq FROM act"],
            "42501",
        ),
        (
            "TRUNCATE par CASCADE",
            &["REVOKE TRUNCATE ON chi FROM act"],
            "42501",
        ),
        (
            "GRANT SELECT ON mine TO oth",
            &["ALTER TABLE mine OWNER TO op"],
            "42501",
        ),
        (
            "ALTER TABLE mine OWNER TO grp",
            &["ALTER TABLE mine OWNER TO op"],
            "42501",
        ),
        ("DROP SCHEMA se", &["ALTER SCHEMA se OWNER TO op"], "42501"),
        (
            "DROP SCHEMA se",
            &["CREATE TABLE se.x (id BIGINT PRIMARY KEY)"],
            "2BP01",
        ),
        (
            "ALTER SCHEMA se RENAME TO s9",
            &["CREATE SCHEMA s9"],
            "42P06",
        ),
        ("DROP FUNCTION f", &recreated_function, "42501"),
        ("GRANT oth TO grp", &["REVOKE oth FROM act"], "42501"),
        (
            "ALTER DEFAULT PRIVILEGES FOR ROLE grp GRANT SELECT ON TABLES TO oth",
            &["REVOKE grp FROM act"],
            "42501",
        ),
    ];
    for in_txn in [false, true] {
        for (sql, changes, want) in cases {
            let got = run_with_change("writer-precheck-toctou", in_txn, sql, changes);
            assert_eq!(&got, want, "in_txn={in_txn} {sql} / {changes:?}");
        }
    }
}

/// `LOCK TABLE` も 2 つの判定の間の変化を後の判定で見る（ビューの所有者の権限・同名の別の種別への作り直し・SCHEMA の
/// `USAGE` を含む）。
#[test]
fn lock_table_is_checked_again_after_the_writer() {
    let usage: &[&str] = &["REVOKE USAGE ON SCHEMA sc FROM act"];
    let cases: &[(&str, &[&str], &str)] = &[
        ("LOCK TABLE t IN ROW EXCLUSIVE MODE", &[], "ok"),
        (
            "LOCK TABLE t IN ROW EXCLUSIVE MODE",
            &["REVOKE INSERT ON t FROM act"],
            "42501",
        ),
        (
            "LOCK TABLE t IN ROW EXCLUSIVE MODE",
            &["DROP TABLE t"],
            "42P01",
        ),
        (
            "LOCK TABLE t IN ROW EXCLUSIVE MODE",
            &["DROP TABLE t", "CREATE TABLE t (id BIGINT PRIMARY KEY)"],
            "42501",
        ),
        (
            "LOCK TABLE t IN ROW EXCLUSIVE MODE",
            &[
                "DROP TABLE t",
                "CREATE MATERIALIZED VIEW t AS SELECT id FROM par",
            ],
            "42809",
        ),
        ("LOCK TABLE lv", &[], "ok"),
        ("LOCK TABLE lv", &["ALTER TABLE mine OWNER TO op"], "42501"),
        ("LOCK TABLE sc.t", &[], "ok"),
        ("LOCK TABLE sc.v", &[], "ok"),
        ("LOCK TABLE sc.t", usage, "42501"),
        ("LOCK TABLE sc.t IN ACCESS SHARE MODE", usage, "42501"),
        ("LOCK TABLE sc.v", usage, "42501"),
        ("LOCK TABLE lv, sc.t", usage, "42501"),
        ("LOCK TABLE lv", usage, "ok"),
        ("LOCK TABLE sc.t", &["DROP SCHEMA sc CASCADE"], "42P01"),
        ("LOCK TABLE sc.t", &["ALTER SCHEMA sc RENAME TO sd"], "ok"),
    ];
    for (sql, changes, want) in cases {
        let got = run_with_change("writer-precheck-lock", true, sql, changes);
        assert_eq!(&got, want, "{sql} / {changes:?}");
    }
}

/// 前の判定を通った後に、別の主体が同じ変更を先に確定させても成功する（後の判定が「変更なし」を扱う）。
#[test]
fn the_same_change_made_in_between_still_succeeds() {
    for in_txn in [false, true] {
        for (sql, change) in [
            ("GRANT SELECT ON mine TO oth", "GRANT SELECT ON mine TO oth"),
            ("GRANT oth TO grp", "GRANT oth TO grp"),
        ] {
            let got = run_with_change("writer-precheck-same", in_txn, sql, &[change]);
            assert_eq!(got, "ok", "in_txn={in_txn} {sql}");
        }
    }
}

/// 事前判定の読みは Tx の読み取り集合に入らず、占有を取るときの `40001` を増やさない。判定が終われば記録は元に戻る。
#[test]
fn the_first_check_does_not_extend_the_read_set() {
    let (core, _g) = new_core_with("writer-precheck-readset", None);
    world(&core);
    let scope = crate::sql::read_set::ReadSetScope::enter();
    let pre = core.storage.begin_preflight().expect("preflight");
    crate::catalog::get_table_schema_in_txn(pre.read_txn(), "par").expect("schema");
    drop(pre);
    crate::sql::read_set::record("mine");
    let set = scope.finish();
    assert!(!set.contains("par"));
    assert!(set.contains("mine"));
}
