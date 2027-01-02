//! 権限の無いロールの文が、書き込みの占有を取る前に拒否されることの結合テスト（SQL-40・RLS-12・SQL-80 のポインタ。
//! Issue #4675。設計記録: `docs/design/privilege-check-paths.md` の「占有の前の判定」節）。
//!
//! 占有はファイル全体で 1 つなので、拒否される文が占有を取ると、明示 Tx を開いたままにするだけで別テナントの
//! 書き込みを止められる。各文を autocommit・明示 Tx・SAVEPOINT の中・`ROLLBACK TO` の後・拡張クエリの経路で流し、
//! (1) 応答が占有の空き具合に依らないこと、(2) 拒否の後に別テナントが書けることを確かめる。

use std::time::Duration;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::recovery::required_op_id::LedgerMode;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::storage::Storage;

use crate::rls13_matview_refresh_owner_eval::{bound, code, ctx, ok, operator, tx};
use crate::temp_db::{unique_db_path, CleanupGuard};

const OWN: u64 = 1;
const PLAIN: u64 = 2;
const DENIED: &str = "42501: permission denied";

/// 占有の待ちを短くした core（占有が空いていない経路は `55P03` で返る）。
pub(crate) fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let core = EngineCore::from_storage(
        Storage::open(&path).expect("open storage"),
        Box::new(CpuScalarProvider),
    )
    .with_ledger_mode(LedgerMode::CompareOnlyWithoutLedger)
    .with_write_lock_wait(Duration::from_millis(100));
    (core, guard)
}

/// 所有者 `own` の物と、何も持たないロール `plain`・一部だけ持つロールを作る。別テナント `t2` も用意する。
fn world(core: &EngineCore) {
    let mut op = operator("t1");
    for r in ["own", "plain", "usg", "grp", "half", "third"] {
        ok(core, "t1", &mut op, &format!("CREATE ROLE {r}"));
    }
    let mut own = bound("t1", OWN, true);
    for sql in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT)",
        "INSERT INTO t (id, n) VALUES (1, 1), (2, 2)",
        "CREATE TABLE ins (id BIGINT PRIMARY KEY, n BIGINT)",
        "CREATE VIEW vw AS SELECT id, n FROM t",
        "CREATE MATERIALIZED VIEW mv AS SELECT id, n FROM t",
        "CREATE INDEX t_n ON t (n)",
        "CREATE SEQUENCE sq",
        "CREATE TABLE dflt (id BIGINT PRIMARY KEY, n BIGINT DEFAULT nextval('sq'))",
        "CREATE TABLE par (id BIGINT PRIMARY KEY)",
        "CREATE TABLE chi (id BIGINT PRIMARY KEY, p BIGINT REFERENCES par (id))",
        "CREATE FUNCTION f(a BIGINT) RETURNS BIGINT LANGUAGE sql AS 'SELECT a + 1'",
        "CREATE FUNCTION pn() RETURNS BIGINT LANGUAGE plpgsql AS 'BEGIN RETURN nextval(''sq''); END'",
        "CREATE SCHEMA se",
        "CREATE SCHEMA s1",
        "CREATE TABLE s1.t (id BIGINT PRIMARY KEY)",
        "GRANT own TO grp",
        "GRANT INSERT, TRUNCATE ON par, ins TO plain",
        "GRANT INSERT ON dflt TO plain",
        "CREATE VIEW vins AS SELECT id, n FROM ins",
        "GRANT INSERT ON vins TO plain",
        "GRANT SELECT ON ins TO PUBLIC",
        "GRANT half TO plain WITH ADMIN OPTION",
    ] {
        ok(core, "t1", &mut own, sql);
    }
    let mut other = operator("t2");
    for sql in [
        "CREATE TABLE o (id BIGINT PRIMARY KEY)",
        "CREATE SCHEMA other2",
        "CREATE ROLE foreign_role",
    ] {
        ok(core, "t2", &mut other, sql);
    }
}

/// 別テナントの書き込みを 1 件試す（占有を誰かが持っていれば `55P03`）。
pub(crate) fn other_writes(core: &EngineCore, n: &mut u64) -> String {
    *n += 1;
    let sql = format!("INSERT INTO o (id) VALUES ({n})");
    code(core, "t2", &mut operator("t2"), &sql)
}

/// wire の拡張クエリと同じ順（Parse → Bind → Sync 区間の開始 → Execute）で 1 文を流す。
pub(crate) fn extended(core: &EngineCore, s: &mut SessionState, sql: &str) -> String {
    let show = |e: SqlSurfaceError| format!("{}: {e}", e.wire_code());
    let mut t = core.new_session_transaction();
    let parsed = match core
        .parse_sql_prepared_with_declared_in_session(s, sql, &[])
        .and_then(|p| core.bind_prepared_in_session(s, &p, &[]))
    {
        Ok(p) => p,
        Err(e) => return show(e),
    };
    if EngineCore::sync_section_starts_with(s, &parsed) {
        let start = s.clone();
        if let Err(e) = core.begin_sync_section_transaction(&mut t, &start, &parsed) {
            return show(e);
        }
    }
    match core.execute_parsed_in_txn(&ctx("t1"), s, &mut t, &parsed) {
        Ok(_) => "ok".to_string(),
        Err(e) => show(e),
    }
}

/// 1 文を全経路で流し、期待と違う経路を `bad` へ積む。`want` は応答の前方一致（SQLSTATE、または文言まで）。
/// `auto` が偽なら、Tx の外の経路（`LOCK TABLE` は `25P01`）を省く。
fn probe(core: &EngineCore, n: &mut u64, sql: &str, want: &str, auto: bool, bad: &mut Vec<String>) {
    let session = || bound("t1", PLAIN, false);
    // 占有が空いているときの応答（文言まで）を、残りの経路の期待値にする。
    let free = if auto {
        code(core, "t1", &mut session(), sql)
    } else {
        let (mut s, mut t) = (session(), core.new_session_transaction());
        assert_eq!(tx(core, "t1", &mut s, &mut t, "BEGIN"), "ok");
        tx(core, "t1", &mut s, &mut t, sql)
    };
    if !free.starts_with(want) {
        bad.push(format!("[free] {sql}: got `{free}`, want `{want}`"));
        return;
    }
    let want = free.as_str();
    let mut check = |form: &str, got: String, want: &str| {
        if got != want {
            bad.push(format!("[{form}] {sql}: got `{got}`, want `{want}`"));
        }
    };
    if auto {
        check("extended", extended(core, &mut session(), sql), want);
    }
    for savepoint in [false, true] {
        let mut s = session();
        let mut t = core.new_session_transaction();
        assert_eq!(tx(core, "t1", &mut s, &mut t, "BEGIN"), "ok");
        if savepoint {
            assert_eq!(tx(core, "t1", &mut s, &mut t, "SAVEPOINT a"), "ok");
        }
        check("tx", tx(core, "t1", &mut s, &mut t, sql), want);
        check("tx left open", other_writes(core, n), "ok");
        if savepoint {
            assert_eq!(tx(core, "t1", &mut s, &mut t, "ROLLBACK TO a"), "ok");
            check("after rollback to", other_writes(core, n), "ok");
            check("tx again", tx(core, "t1", &mut s, &mut t, sql), want);
            check("tx again left open", other_writes(core, n), "ok");
        }
        assert_eq!(tx(core, "t1", &mut s, &mut t, "ROLLBACK"), "ok");
    }
    // 別テナントが占有しているとき。
    let mut hs = operator("t2");
    let mut ht: SessionTransaction<'_> = core.new_session_transaction();
    assert_eq!(tx(core, "t2", &mut hs, &mut ht, "BEGIN"), "ok");
    *n += 1;
    let hold = format!("INSERT INTO o (id) VALUES ({n})");
    assert_eq!(tx(core, "t2", &mut hs, &mut ht, &hold), "ok");
    if auto {
        check("busy auto", code(core, "t1", &mut session(), sql), want);
        check("busy extended", extended(core, &mut session(), sql), want);
    }
    let mut s = session();
    let mut t = core.new_session_transaction();
    assert_eq!(tx(core, "t1", &mut s, &mut t, "BEGIN"), "ok");
    check("busy tx", tx(core, "t1", &mut s, &mut t, sql), want);
    assert_eq!(tx(core, "t1", &mut s, &mut t, "ROLLBACK"), "ok");
    assert_eq!(tx(core, "t2", &mut hs, &mut ht, "ROLLBACK"), "ok");
}

fn probe_all(label: &str, cases: &[(&str, &str)]) {
    probe_routes(label, true, cases);
}

fn probe_routes(label: &str, auto: bool, cases: &[(&str, &str)]) {
    let (core, _g) = new_core(label);
    world(&core);
    let (mut n, mut bad) = (0, Vec::new());
    for (sql, want) in cases {
        probe(&core, &mut n, sql, want, auto, &mut bad);
    }
    assert!(
        bad.is_empty(),
        "{} mismatches\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// 所有者・付与権限・ADMIN・SET 経路が要る文と、対象の不在・種別違い。
#[test]
fn denied_definition_statements_never_take_the_writer() {
    probe_all(
        "sql40-before-writer-ddl",
        &[
            ("ALTER TABLE t OWNER TO plain", DENIED),
            ("ALTER TABLE nosuch OWNER TO plain", "42P01"),
            ("ALTER TABLE t OWNER TO nosuch", "42704"),
            ("ALTER TABLE t OWNER TO foreign_role", "42704"),
            ("ALTER TABLE t_n OWNER TO plain", "42809"),
            ("ALTER VIEW vw OWNER TO plain", DENIED),
            ("ALTER VIEW t OWNER TO plain", "42809"),
            ("ALTER MATERIALIZED VIEW mv OWNER TO plain", DENIED),
            ("ALTER SCHEMA s1 OWNER TO plain", DENIED),
            ("ALTER SCHEMA nosuch OWNER TO plain", "3F000"),
            ("ALTER SCHEMA other2 OWNER TO plain", "3F000"),
            ("DROP SCHEMA se", DENIED),
            ("DROP SCHEMA s1", DENIED),
            ("DROP SCHEMA s1 CASCADE", DENIED),
            ("DROP SCHEMA nosuch", "3F000"),
            ("DROP SCHEMA nosuch CASCADE", "3F000"),
            ("DROP SCHEMA other2", "3F000"),
            ("ALTER SCHEMA se RENAME TO x1", DENIED),
            ("ALTER SCHEMA se RENAME TO s1", DENIED),
            ("ALTER SCHEMA nosuch RENAME TO x1", "3F000"),
            ("DROP FUNCTION f", DENIED),
            ("DROP FUNCTION f(BIGINT)", DENIED),
            ("DROP FUNCTION f(TEXT)", "42883"),
            ("DROP FUNCTION nosuch", "42883"),
            ("DROP FUNCTION IF EXISTS f CASCADE", DENIED),
        ],
    );
}

#[test]
fn denied_grants_never_take_the_writer() {
    probe_all(
        "sql40-before-writer-grant",
        &[
            ("GRANT SELECT ON t TO plain", DENIED),
            ("GRANT SELECT ON nosuch TO plain", "42P01"),
            ("GRANT SELECT ON t TO nosuch", "42704"),
            ("GRANT SELECT (id) ON t TO plain", DENIED),
            ("GRANT SELECT (nosuch) ON t TO plain", "42703"),
            ("GRANT SELECT ON t_n TO plain", "42809"),
            ("GRANT USAGE ON SCHEMA s1 TO plain", DENIED),
            ("GRANT USAGE ON SCHEMA nosuch TO plain", "3F000"),
            ("GRANT SELECT ON ALL TABLES IN SCHEMA s1 TO plain", DENIED),
            ("GRANT USAGE ON SEQUENCE sq TO plain", DENIED),
            ("GRANT USAGE ON SEQUENCE t TO plain", "42809"),
            ("GRANT EXECUTE ON FUNCTION nosuch TO plain", "42883"),
            ("REVOKE SELECT ON t FROM usg", DENIED),
            ("REVOKE USAGE ON SCHEMA s1 FROM usg", DENIED),
            ("GRANT own TO plain", DENIED),
            ("GRANT nosuch TO plain", "42704"),
            ("GRANT foreign_role TO plain", "42704"),
            ("GRANT half, own TO usg", DENIED),
            ("GRANT half TO half", "0LP01"),
            ("REVOKE own FROM grp", DENIED),
            ("REVOKE half, own FROM usg", DENIED),
            (
                "ALTER DEFAULT PRIVILEGES FOR ROLE own GRANT SELECT ON TABLES TO plain",
                DENIED,
            ),
            (
                "ALTER DEFAULT PRIVILEGES FOR ROLE nosuch GRANT SELECT ON TABLES TO plain",
                "42704",
            ),
            (
                "ALTER DEFAULT PRIVILEGES IN SCHEMA nosuch GRANT SELECT ON TABLES TO usg",
                "3F000",
            ),
        ],
    );
}

/// SEQUENCE（単独・`VALUES`・列の既定値・関数の本体）と、`TRUNCATE ... CASCADE` の連鎖先。
#[test]
fn denied_sequence_and_cascade_never_take_the_writer() {
    probe_all(
        "sql40-before-writer-seq",
        &[
            ("SELECT nextval('sq')", DENIED),
            ("SELECT nextval('nosuch')", "42P01"),
            ("SELECT nextval('t')", "42809"),
            ("SELECT setval('sq', 5)", DENIED),
            ("SELECT setval('sq', 5, false)", DENIED),
            ("SELECT setval('nosuch', 5)", "42P01"),
            ("INSERT INTO ins (id, n) VALUES (50, nextval('sq'))", DENIED),
            (
                "INSERT INTO ins (id, n) VALUES (50, 1), (51, nextval('sq'))",
                DENIED,
            ),
            (
                "INSERT INTO ins (id, n) VALUES (50, nextval('nosuch'))",
                "42P01",
            ),
            (
                "INSERT INTO ins (id, n) VALUES (50, nextval('sq')) RETURNING id",
                DENIED,
            ),
            (
                "INSERT INTO vins (id, n) VALUES (50, nextval('sq'))",
                DENIED,
            ),
            ("INSERT INTO dflt (id) VALUES (50)", DENIED),
            ("INSERT INTO dflt (id, n) VALUES (50, DEFAULT)", DENIED),
            ("TRUNCATE par CASCADE", "42501"),
        ],
    );
}

/// `LOCK TABLE` の権限不足・不在・種別違い（Tx の中だけ。規則の表は `sql40_lock_table_privileges.rs`）。
#[test]
fn denied_lock_table_never_takes_the_writer() {
    probe_routes(
        "sql40-before-writer-lock",
        false,
        &[
            ("LOCK TABLE t", DENIED),
            ("LOCK TABLE t IN ACCESS SHARE MODE", DENIED),
            ("LOCK TABLE t NOWAIT", DENIED),
            ("LOCK TABLE ONLY t IN SHARE MODE", DENIED),
            ("LOCK TABLE vw", DENIED),
            ("LOCK TABLE vins", DENIED),
            ("LOCK TABLE dflt", DENIED),
            ("LOCK TABLE ins, t", DENIED),
            ("LOCK TABLE nosuch", "42P01"),
            ("LOCK TABLE ins, nosuch", "42P01"),
            // `public` の表の名前はテナントの間で共有なので、ほかの文と同じく `42501`。
            ("LOCK TABLE o", DENIED),
            ("LOCK TABLE s1.t", "42501"),
            ("LOCK TABLE other2.t", "3F000"),
            ("LOCK TABLE nosuch.t", "3F000"),
            ("LOCK TABLE mv", "42809"),
            ("LOCK TABLE t_n", "42809"),
            ("LOCK TABLE sq", "42P01"),
        ],
    );
}

/// 何も変えない成功も占有を取らない。権限の検査は省かない（権限の無い形は上の試験が受け持つ）。
#[test]
fn statements_that_change_nothing_never_take_the_writer() {
    probe_all(
        "sql40-before-writer-noop",
        &[
            ("DROP SCHEMA IF EXISTS nosuch", "ok"),
            ("DROP SCHEMA IF EXISTS nosuch CASCADE", "ok"),
            ("DROP SCHEMA IF EXISTS other2", "ok"),
            ("DROP FUNCTION IF EXISTS nosuch", "ok"),
            ("REVOKE SELECT ON ins FROM usg", "ok"),
            ("REVOKE half FROM usg", "ok"),
            ("GRANT half TO plain", "ok"),
            (
                "ALTER DEFAULT PRIVILEGES REVOKE SELECT ON TABLES FROM usg",
                "ok",
            ),
        ],
    );
}

/// 明示 Tx の中の PL/pgSQL の本体の `nextval` も、占有の前に拒否される（自動コミットの `DO` は文単位の暗黙 Tx が先に占有を
/// 取るので対象外。tracked: #4675）。
#[test]
fn denied_nextval_in_a_routine_body_never_takes_the_writer_in_a_transaction() {
    let (core, _g) = new_core("sql40-before-writer-body");
    world(&core);
    let sql = "DO 'BEGIN PERFORM nextval(''sq''); END'";
    let mut n = 0;
    let mut s = bound("t1", PLAIN, false);
    let mut t = core.new_session_transaction();
    for sql in ["BEGIN", "SAVEPOINT a"] {
        assert_eq!(tx(&core, "t1", &mut s, &mut t, sql), "ok");
    }
    assert_eq!(tx(&core, "t1", &mut s, &mut t, sql), DENIED);
    assert_eq!(other_writes(&core, &mut n), "ok");
    assert_eq!(tx(&core, "t1", &mut s, &mut t, "ROLLBACK TO a"), "ok");

    let mut hs = operator("t2");
    let mut ht = core.new_session_transaction();
    let hold = "INSERT INTO o (id) VALUES (900)";
    for sql in ["BEGIN", hold] {
        assert_eq!(tx(&core, "t2", &mut hs, &mut ht, sql), "ok");
    }
    assert_eq!(tx(&core, "t1", &mut s, &mut t, sql), DENIED);
}

/// 読み取り専用の Tx・セッションでは、事前判定より先に `25006` が返る（権限の無い文・無い名前・何も変えない文のどれも
/// 応答は変わらない）。
#[test]
fn read_only_rejections_come_before_the_first_check() {
    let (core, _g) = new_core("sql40-before-writer-read-only");
    world(&core);
    for sql in [
        "ALTER TABLE t OWNER TO plain",
        "ALTER TABLE nosuch OWNER TO plain",
        "DROP SCHEMA IF EXISTS nosuch",
        "DROP FUNCTION IF EXISTS nosuch",
        "GRANT SELECT ON t TO third",
        "SELECT nextval('sq')",
        "SELECT nextval('nosuch')",
        "INSERT INTO ins (id, n) VALUES (50, nextval('sq'))",
        "TRUNCATE par CASCADE",
        "DO 'BEGIN PERFORM nextval(''sq''); END'",
        "DO 'BEGIN PERFORM nextval(''nosuch''); END'",
    ] {
        let mut s = bound("t1", PLAIN, false);
        let mut t = core.new_session_transaction();
        assert_eq!(tx(&core, "t1", &mut s, &mut t, "BEGIN READ ONLY"), "ok");
        let got = tx(&core, "t1", &mut s, &mut t, sql);
        assert!(got.starts_with("25006"), "tx: {sql}: {got}");

        let mut s = bound("t1", PLAIN, false);
        let mut t = core.new_session_transaction();
        let read_only = "SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY";
        assert_eq!(tx(&core, "t1", &mut s, &mut t, read_only), "ok");
        let got = code(&core, "t1", &mut s, sql);
        assert!(got.starts_with("25006"), "autocommit: {sql}: {got}");
        let got = extended(&core, &mut s, sql);
        assert!(got.starts_with("25006"), "extended: {sql}: {got}");
    }
}

/// 拒否された `nextval`・`setval` は値を進めず、事前判定も値を消費しない。
#[test]
fn denied_and_checked_sequence_calls_do_not_advance_the_value() {
    let (core, _g) = new_core("sql40-before-writer-value");
    world(&core);
    let mut plain = bound("t1", PLAIN, false);
    for sql in [
        "SELECT nextval('sq')",
        "SELECT setval('sq', 90)",
        "INSERT INTO ins (id, n) VALUES (50, nextval('sq'))",
        "INSERT INTO dflt (id) VALUES (50)",
    ] {
        assert_eq!(code(&core, "t1", &mut plain, sql), DENIED, "{sql}");
    }
    let mut own = bound("t1", OWN, true);
    ok(&core, "t1", &mut own, "GRANT USAGE ON SEQUENCE sq TO plain");
    // 1・2 は許可された呼び出しが 1 回ずつ使う。
    ok(&core, "t1", &mut plain, "INSERT INTO dflt (id) VALUES (50)");
    ok(
        &core,
        "t1",
        &mut plain,
        "INSERT INTO ins (id, n) VALUES (50, nextval('sq'))",
    );
    let got = core
        .execute_sql_in_session(&ctx("t1"), &mut own, "SELECT nextval('sq')")
        .expect("nextval");
    assert!(format!("{got:?}").contains("(3)"), "{got:?}");
}

/// 前の判定だけが厳しくて正当な主体を拒むことが無い: Tx の開始後に別のセッションが確定させた付与、同じ Tx の先の
/// 付与・作成、`SET ROLE` の後のどれでも通る。
#[test]
fn legitimate_statements_are_not_denied_by_the_first_check() {
    let (core, _g) = new_core("sql40-before-writer-allowed");
    world(&core);
    let mut own = bound("t1", OWN, true);

    // 拒否 → 別のセッションの付与 → 同じ Tx の再実行。
    let mut s = bound("t1", PLAIN, false);
    let mut t = core.new_session_transaction();
    for (sql, want) in [("BEGIN", "ok"), ("SAVEPOINT a", "ok")] {
        assert_eq!(tx(&core, "t1", &mut s, &mut t, sql), want);
    }
    for (denied, grant) in [
        (
            "SELECT nextval('sq')",
            "GRANT USAGE ON SEQUENCE sq TO plain",
        ),
        ("TRUNCATE par CASCADE", "GRANT TRUNCATE ON chi TO plain"),
        ("DROP SCHEMA se", "ALTER SCHEMA se OWNER TO plain"),
        (
            "GRANT SELECT ON t TO usg",
            "GRANT SELECT ON t TO plain WITH GRANT OPTION",
        ),
        (
            "GRANT third TO usg",
            "GRANT third TO plain WITH ADMIN OPTION",
        ),
    ] {
        let got = tx(&core, "t1", &mut s, &mut t, denied);
        assert!(got.starts_with("42501"), "{denied}: {got}");
        assert_eq!(tx(&core, "t1", &mut s, &mut t, "ROLLBACK TO a"), "ok");
        ok(&core, "t1", &mut own, grant);
        assert_eq!(tx(&core, "t1", &mut s, &mut t, denied), "ok", "{denied}");
        // 次の付与が書けるように占有を手放す。
        assert_eq!(tx(&core, "t1", &mut s, &mut t, "ROLLBACK"), "ok");
        assert_eq!(tx(&core, "t1", &mut s, &mut t, "BEGIN"), "ok");
        assert_eq!(tx(&core, "t1", &mut s, &mut t, "SAVEPOINT a"), "ok");
    }
    assert_eq!(tx(&core, "t1", &mut s, &mut t, "ROLLBACK"), "ok");

    // 同じ Tx の先の作成（未確定）を見る。
    let mut s = bound("t1", OWN, true);
    let mut t = core.new_session_transaction();
    for sql in [
        "BEGIN",
        "CREATE SEQUENCE fresh",
        "SELECT nextval('fresh')",
        "SELECT setval('fresh', 7)",
        "ROLLBACK",
        "BEGIN",
        "GRANT INSERT ON t TO third",
        "REVOKE INSERT ON t FROM third",
        "GRANT INSERT ON t TO usg",
        "COMMIT",
    ] {
        assert_eq!(tx(&core, "t1", &mut s, &mut t, sql), "ok", "{sql}");
    }

    // 同じ Tx の先の付与（未確定）が無ければ通らない文。
    for sql in [
        "CREATE TABLE given (id BIGINT PRIMARY KEY)",
        "ALTER TABLE given OWNER TO plain",
        "CREATE ROLE target",
        "GRANT target TO half WITH ADMIN TRUE, INHERIT FALSE, SET FALSE",
    ] {
        ok(&core, "t1", &mut own, sql);
    }
    let owner_change = "ALTER TABLE given OWNER TO target";
    let mut s = bound("t1", PLAIN, false);
    assert_eq!(code(&core, "t1", &mut s, owner_change), DENIED);
    let mut t = core.new_session_transaction();
    for sql in ["BEGIN", "GRANT target TO plain WITH SET TRUE", owner_change] {
        assert_eq!(tx(&core, "t1", &mut s, &mut t, sql), "ok", "{sql}");
    }
    assert_eq!(tx(&core, "t1", &mut s, &mut t, "ROLLBACK"), "ok");

    // `SET ROLE` で所有者になった主体。
    ok(&core, "t1", &mut own, "GRANT own TO usg");
    let usg = 3;
    let mut s = bound("t1", usg, false);
    let mut t = core.new_session_transaction();
    for sql in ["BEGIN", "SET ROLE own", "GRANT SELECT ON t TO third"] {
        assert_eq!(tx(&core, "t1", &mut s, &mut t, sql), "ok", "{sql}");
    }
    assert_eq!(tx(&core, "t1", &mut s, &mut t, "ROLLBACK"), "ok");
}

/// 名前を解決した後に SCHEMA の `USAGE` を取り消されたら、何も変えない `GRANT`・`REVOKE` も、変える文と同じく `42501`。
/// 占有は取らない。`USAGE` が残っていれば成功する。
#[test]
fn unchanged_grants_recheck_schema_usage_in_a_transaction() {
    let (core, _g) = new_core("sql40-before-writer-usage");
    world(&core);
    let mut own = bound("t1", OWN, true);
    for sql in [
        "CREATE SEQUENCE s1.q",
        "GRANT USAGE ON SCHEMA s1 TO plain",
        "GRANT SELECT ON s1.t TO plain WITH GRANT OPTION",
        "GRANT USAGE ON SEQUENCE s1.q TO plain WITH GRANT OPTION",
    ] {
        ok(&core, "t1", &mut own, sql);
    }
    let mut plain = bound("t1", PLAIN, false);
    ok(&core, "t1", &mut plain, "GRANT SELECT ON s1.t TO third");
    ok(
        &core,
        "t1",
        &mut plain,
        "GRANT USAGE ON SEQUENCE s1.q TO third",
    );
    let mut n = 0;
    for sql in [
        "GRANT SELECT ON s1.t TO third",
        "GRANT USAGE ON SEQUENCE s1.q TO third",
        "REVOKE SELECT ON s1.t FROM usg",
        // 変える文。
        "GRANT SELECT ON s1.t TO usg",
    ] {
        for revoked in [false, true] {
            let mut s = bound("t1", PLAIN, false);
            let parsed = core
                .parse_sql_prepared_with_declared_in_session(&s, sql, &[])
                .and_then(|p| core.bind_prepared_in_session(&s, &p, &[]))
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
            if revoked {
                ok(
                    &core,
                    "t1",
                    &mut own,
                    "REVOKE USAGE ON SCHEMA s1 FROM plain",
                );
            }
            let mut t = core.new_session_transaction();
            assert_eq!(tx(&core, "t1", &mut s, &mut t, "BEGIN"), "ok");
            assert_eq!(tx(&core, "t1", &mut s, &mut t, "SAVEPOINT a"), "ok");
            let got = core
                .execute_parsed_in_txn(&ctx("t1"), &mut s, &mut t, &parsed)
                .map_or_else(|e| e.wire_code().to_string(), |_| "ok".to_string());
            assert_eq!(got, if revoked { "42501" } else { "ok" }, "{revoked} {sql}");
            if revoked {
                assert_eq!(other_writes(&core, &mut n), "ok", "{sql}");
            }
            assert_eq!(tx(&core, "t1", &mut s, &mut t, "ROLLBACK"), "ok");
            if revoked {
                ok(&core, "t1", &mut own, "GRANT USAGE ON SCHEMA s1 TO plain");
            }
        }
    }
}

/// 複数のロールの `GRANT` で、先のロールへの変更が実行ロールの継承の範囲を変え、後のロールの付与者が変わる文は、事前判定が
/// 拒否しない（継承が広がる形と狭まる形）。結果は、占有を先に取った Tx とも同じ。先の変更が影響しない拒否は、占有の前に返る。
/// `b` だけの文の `0A000` は、別の付与者が作ったメンバーシップのオプションを変えられないための既存の拒否。
// intentional: docs/design/role-privilege-model.md
#[test]
fn earlier_roles_that_change_the_grantor_are_left_to_the_real_check() {
    let ids = ["a", "p", "act", "b", "outside", "root"];
    let id = |name: &str| ids.iter().position(|r| *r == name).expect("role") as u64 + 1;
    // 準備の文（実行ロールつき）と、最後に `act` が流す文。
    type Setup<'a> = &'a [(&'a str, &'a str)];
    let widens: Setup<'_> = &[
        ("root", "GRANT p TO act"),
        ("root", "GRANT a TO p WITH ADMIN TRUE, INHERIT FALSE"),
        ("root", "GRANT b TO a WITH ADMIN TRUE"),
        ("act", "GRANT a TO act WITH INHERIT TRUE"),
        ("act", "GRANT b TO act WITH INHERIT FALSE"),
        ("act", "GRANT a TO act WITH INHERIT FALSE"),
        ("root", "GRANT b TO p WITH ADMIN TRUE"),
    ];
    let narrows: Setup<'_> = &[
        ("root", "GRANT p TO act"),
        ("root", "GRANT a TO p WITH ADMIN TRUE, INHERIT FALSE"),
        ("root", "GRANT b TO p WITH ADMIN TRUE"),
        ("act", "GRANT b TO act WITH INHERIT TRUE"),
        ("act", "GRANT a TO act WITH INHERIT TRUE"),
        ("root", "GRANT b TO a WITH ADMIN TRUE"),
    ];
    for (setup, sql, alone) in [
        (
            widens,
            "GRANT a, b TO act WITH INHERIT TRUE",
            "GRANT b TO act WITH INHERIT TRUE",
        ),
        (
            narrows,
            "GRANT a, b TO act WITH INHERIT FALSE",
            "GRANT b TO act WITH INHERIT FALSE",
        ),
    ] {
        for form in ["autocommit", "tx", "tx holding the writer"] {
            let (core, _g) = new_core("sql40-before-writer-grantor");
            for r in ids {
                ok(
                    &core,
                    "t1",
                    &mut operator("t1"),
                    &format!("CREATE ROLE {r}"),
                );
            }
            let o = "CREATE TABLE o (id BIGINT PRIMARY KEY)";
            ok(&core, "t2", &mut operator("t2"), o);
            for (role, grant) in setup {
                ok(
                    &core,
                    "t1",
                    &mut bound("t1", id(role), *role == "root"),
                    grant,
                );
            }
            ok(
                &core,
                "t1",
                &mut bound("t1", id("root"), true),
                "GRANT INSERT ON o TO act",
            );
            let mut act = bound("t1", id("act"), false);

            // `b` だけを変える文は今の付与者では拒否される。`a` の変更が実行ロールの継承に関わらない文も、後のロールの
            // 拒否を占有の前に返す。
            let mut n = 100;
            for (denied, want) in [(alone, "0A000"), ("GRANT a, p TO outside", "42501")] {
                let mut t = core.new_session_transaction();
                assert_eq!(tx(&core, "t1", &mut act, &mut t, "BEGIN"), "ok");
                assert_eq!(tx(&core, "t1", &mut act, &mut t, "SAVEPOINT a"), "ok");
                let got = tx(&core, "t1", &mut act, &mut t, denied);
                assert!(got.starts_with(want), "{denied}: {got}");
                assert_eq!(other_writes(&core, &mut n), "ok", "{denied}");
                assert_eq!(tx(&core, "t1", &mut act, &mut t, "ROLLBACK"), "ok");
            }

            let got = if form == "autocommit" {
                code(&core, "t1", &mut act, sql)
            } else {
                let mut t = core.new_session_transaction();
                assert_eq!(tx(&core, "t1", &mut act, &mut t, "BEGIN"), "ok");
                if form != "tx" {
                    let insert = "INSERT INTO o (id) VALUES (1)";
                    assert_eq!(tx(&core, "t1", &mut act, &mut t, insert), "ok");
                }
                let got = tx(&core, "t1", &mut act, &mut t, sql);
                tx(&core, "t1", &mut act, &mut t, "COMMIT");
                got
            };
            assert_eq!(got, "ok", "{form}: {sql}");
        }
    }
}

/// 文を実行に載せる経路。
#[derive(Debug, Clone, Copy, PartialEq)]
enum Route {
    Auto,
    Txn,
    /// 複数文の簡易クエリの暗黙 Tx。
    Implicit,
    /// Tx の外の拡張クエリ。Sync の区間の暗黙 Tx に載る文は載せる。
    Prepared,
    PreparedTxn,
}

fn route(core: &EngineCore, s: &mut SessionState, route: Route, sql: &str) -> String {
    let c = ctx("t1");
    let mut t = core.new_session_transaction();
    let answer = (|| {
        if matches!(route, Route::Txn | Route::PreparedTxn) {
            core.execute_sql_in_txn(&c, s, &mut t, "BEGIN")?;
        }
        match route {
            Route::Auto | Route::Txn => core.execute_sql_in_txn(&c, s, &mut t, sql)?,
            Route::Implicit => {
                core.begin_implicit_transaction_for(&mut t, s, &[sql, "SELECT 1"])?;
                core.execute_sql_in_txn(&c, s, &mut t, sql)?;
                let last = core.execute_sql_in_txn(&c, s, &mut t, "SELECT 1")?;
                t.commit_implicit(s)?;
                last
            }
            Route::Prepared | Route::PreparedTxn => {
                let p = core.parse_sql_prepared_with_declared_in_txn(s, &t, sql, &[])?;
                let p = core.refresh_prepared_in_txn(s, &t, &std::sync::Arc::new(p))?;
                let parsed = core.bind_refreshed_in_txn(s, &t, &p, &[])?;
                let in_section =
                    route == Route::Prepared && EngineCore::sync_section_starts_with(s, &parsed);
                if in_section {
                    core.begin_sync_section_transaction(&mut t, &s.clone(), &parsed)?;
                }
                let done = core.execute_prepared_in_txn(&c, s, &mut t, &p, &parsed)?;
                if in_section {
                    t.commit_implicit(s)?;
                }
                done
            }
        };
        if matches!(route, Route::Txn | Route::PreparedTxn) {
            core.execute_sql_in_txn(&c, s, &mut t, "COMMIT")?;
        }
        Ok::<_, SqlSurfaceError>(())
    })();
    match answer {
        Ok(()) => "ok".to_string(),
        Err(e) => format!("{}: {e}", e.wire_code()),
    }
}

/// どの種類の文をどの経路で流しても、占有の後の判定を決めないまま占有を取る形（`XX000` の固定文言の拒否）に当たらない。
#[test]
fn every_statement_kind_decides_its_recheck_on_every_route() {
    let statements = [
        "INSERT INTO t (id, n) VALUES (10, 1)",
        "INSERT INTO t (id, n) VALUES (11, nextval('sq')) RETURNING n",
        "INSERT INTO t (id, n) VALUES (10, 2) ON CONFLICT (id) DO UPDATE SET n = 2",
        "INSERT INTO ins (id, n) SELECT id, n FROM t LIMIT 10",
        "INSERT INTO vw (id, n) VALUES (12, 3)",
        "INSERT INTO dflt (id) VALUES (1)",
        "UPDATE t SET n = 5 WHERE id = 10",
        "UPDATE t SET n = 5 WHERE n > 1",
        "UPDATE t SET n = ins.n FROM ins WHERE t.id = ins.id",
        "UPDATE vw SET n = 6 WHERE id = 12",
        "DELETE FROM vw WHERE id = 12",
        "DELETE FROM t USING ins WHERE t.id = ins.id AND t.id = 11",
        "DELETE FROM t WHERE id = 99",
        "MERGE INTO ins USING t ON ins.id = t.id WHEN MATCHED THEN UPDATE SET n = t.n",
        "WITH x AS (INSERT INTO ins (id, n) VALUES (20, 1) RETURNING id) SELECT id FROM t",
        "DELETE FROM ins WHERE id > 0 USING OPERATION_ID 'part' PARTITIONED CHUNK 1",
        "SELECT id FROM t WHERE id = 1 FOR UPDATE",
        "SELECT nextval('sq')",
        "SELECT nextval('sq'), id FROM t",
        "SELECT setval('sq', 9)",
        "CREATE FUNCTION rf() RETURNS BIGINT LANGUAGE plpgsql AS \
         $$ BEGIN UPDATE t SET n = 3 WHERE id = 1; RETURN nextval('sq'); END $$",
        "SELECT rf()",
        "SELECT id FROM t LIMIT 1",
        "EXPLAIN ANALYZE UPDATE t SET n = 7 WHERE id = 1",
        "EXPLAIN ANALYZE SELECT nextval('sq'), id FROM t",
        "EXPLAIN ANALYZE INSERT INTO t (id, n) VALUES (13, 1)",
        "DO $$ BEGIN UPDATE t SET n = 8 WHERE id = 1; PERFORM nextval('sq'); END $$",
        "DECLARE c CURSOR FOR SELECT id FROM t",
        "DECLARE h CURSOR WITH HOLD FOR SELECT id FROM t",
        "LOCK TABLE t",
        "SET CONSTRAINTS ALL IMMEDIATE",
        "SET ROLE own",
        "CREATE TEMP TABLE tmp (id BIGINT PRIMARY KEY)",
        "TRUNCATE chi",
        "CREATE TABLE made (id BIGINT PRIMARY KEY, n BIGINT)",
        "CREATE TABLE copied AS SELECT id, n FROM t",
        "ALTER TABLE made ADD COLUMN x BIGINT",
        "ALTER TABLE made RENAME COLUMN x TO y",
        "CREATE INDEX made_n ON made (n)",
        "DROP INDEX made_n",
        "CREATE TYPE mood AS ENUM ('a', 'b')",
        "DROP TYPE mood",
        "CREATE VIEW made_v AS SELECT id FROM made",
        "DROP VIEW made_v",
        "CREATE MATERIALIZED VIEW made_m AS SELECT id FROM made",
        "REFRESH MATERIALIZED VIEW made_m",
        "DROP MATERIALIZED VIEW made_m",
        "CREATE SEQUENCE made_s",
        "ALTER SEQUENCE made_s INCREMENT BY 2",
        "DROP SEQUENCE made_s",
        "CREATE FUNCTION made_f(a BIGINT) RETURNS BIGINT LANGUAGE sql AS 'SELECT a'",
        "DROP FUNCTION made_f",
        "CREATE FUNCTION tf() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN UPDATE t SET n = 1 WHERE id = 1; RETURN NEW; END $$",
        "CREATE TRIGGER tr BEFORE INSERT ON s1.t FOR EACH ROW EXECUTE FUNCTION tf()",
        "INSERT INTO s1.t (id) VALUES (1)",
        "DROP TRIGGER tr ON s1.t",
        "CREATE POLICY p ON made FOR SELECT USING (n > 0)",
        "ALTER POLICY p ON made USING (n > 1)",
        "DROP POLICY p ON made",
        "GRANT SELECT ON made TO plain",
        "REVOKE SELECT ON made FROM plain",
        "ALTER DEFAULT PRIVILEGES FOR ROLE own GRANT SELECT ON TABLES TO plain",
        "CREATE ROLE made_r",
        "ALTER ROLE made_r CONNECTION LIMIT 3",
        "DROP ROLE made_r",
        "CREATE SCHEMA made_c",
        "ALTER SCHEMA made_c RENAME TO made_d",
        "DROP SCHEMA made_d",
        "ALTER TABLE made OWNER TO own",
        "DROP TABLE made",
        "DISCARD ALL",
    ];
    let mut bad = Vec::new();
    for r in [
        Route::Auto,
        Route::Txn,
        Route::Implicit,
        Route::Prepared,
        Route::PreparedTxn,
    ] {
        let (core, _g) = new_core("sql40-recheck-decided");
        let core = core.with_ledger_mode(LedgerMode::Optional);
        world(&core);
        let mut s = bound("t1", OWN, true);
        let mut refused = Vec::new();
        for sql in statements {
            let got = route(&core, &mut s, r, sql);
            if got != "ok" {
                refused.push(format!("{sql}: {got}"));
            }
            if got.starts_with("XX000") || got.contains("were not decided") {
                bad.push(format!("{r:?} {sql}: {got}"));
            }
        }
        // 経路ごとに使えない文（Tx の中の `DISCARD ALL` など）だけが、本来のエラーになる。
        assert!(refused.len() <= 6, "{r:?}:\n{}", refused.join("\n"));
    }
    assert!(bad.is_empty(), "{} wrong:\n{}", bad.len(), bad.join("\n"));
}

/// 書き込みの前の暗黙 Tx の読み取りの権限は、文の開始時点の状態だけで判定する。開始の後の `REVOKE`・`GRANT` は次の文に
/// 効き、`40001` にしない（Issue #4675）。
#[test]
fn an_implicit_txn_judges_read_privileges_at_each_statement() {
    let (core, _g) = new_core("sql40-before-writer-implicit-read");
    world(&core);
    let read = "SELECT id FROM ins LIMIT 10";
    let mut s = bound("t1", PLAIN, false);
    let mut t = core.new_session_transaction();
    core.begin_implicit_transaction(&mut t, &s)
        .expect("begin implicit");
    assert_eq!(tx(&core, "t1", &mut s, &mut t, read), "ok");
    let mut own = bound("t1", OWN, true);
    ok(&core, "t1", &mut own, "REVOKE SELECT ON ins FROM PUBLIC");
    let got = tx(&core, "t1", &mut s, &mut t, read);
    assert!(got.starts_with(DENIED), "{got}");
    // 拒否で暗黙 Tx は終わる。開始の後の `GRANT` は次の文に効く。
    core.begin_implicit_transaction(&mut t, &s)
        .expect("begin implicit again");
    ok(&core, "t1", &mut own, "GRANT SELECT ON ins TO PUBLIC");
    assert_eq!(tx(&core, "t1", &mut s, &mut t, read), "ok");
}
