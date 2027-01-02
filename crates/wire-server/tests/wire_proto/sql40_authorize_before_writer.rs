//! 権限の無いロールの文が、wire の拡張クエリ・簡易クエリ・明示 Tx のどれでも、書き込みの占有を取る前に拒否されること
//! （SQL-40・RLS-12・WIRE-11 のポインタ。Issue #4675）。拡張クエリの DML は Sync 区間の暗黙 Tx が Execute の前に占有を
//! 取るため、engine の行列試験（`table_rls/sql40_authorize_before_writer.rs`）とは別に、生バイトの往復で確かめる。

use crate::common;
use crate::temp_db;

use std::io::Write;
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::storage::{Storage, Visibility};

use common::*;

fn setup(core: &EngineCore, tenant: &str, role: Option<u64>, sql: &str) {
    let ctx = PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant");
    let mut s = SessionState::default();
    if let Some(id) = role {
        s.bind_role_ids(id, id);
    }
    s.allow_ddl();
    if let Err(e) = core.execute_sql_in_session(&ctx, &mut s, sql) {
        panic!("setup {tenant}: {sql}: {e}");
    }
}

/// `alice`（所有者。DDL 可）と `eve`（一部の権限だけ）が tenant-a、`bob` が tenant-b。占有の待ちは短い。
fn serve() -> (SocketAddr, temp_db::CleanupGuard) {
    serve_with(Duration::from_millis(200))
}

fn serve_with(write_lock_wait: Duration) -> (SocketAddr, temp_db::CleanupGuard) {
    serve_for(write_lock_wait, true)
}

/// `roles` が偽なら、ロールを 1 つも作らない（どの接続もロールに束縛されない）。
fn serve_for(write_lock_wait: Duration, roles: bool) -> (SocketAddr, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql40-authorize-before-writer-wire");
    let guard = temp_db::CleanupGuard(path.clone());
    let core = Arc::new(
        EngineCore::from_storage(
            Storage::open(&path).expect("open storage"),
            Box::new(CpuScalarProvider),
        )
        .with_write_lock_wait(write_lock_wait),
    );
    if roles {
        for (tenant, role) in [
            ("tenant-a", "alice"),
            ("tenant-a", "eve"),
            ("tenant-b", "bob"),
        ] {
            setup(&core, tenant, None, &format!("CREATE ROLE {role} LOGIN"));
        }
    }
    for sql in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT)",
        "CREATE TABLE ins (id BIGINT PRIMARY KEY, n BIGINT)",
        "CREATE TABLE par (id BIGINT PRIMARY KEY)",
        "CREATE TABLE chi (id BIGINT PRIMARY KEY, p BIGINT REFERENCES par (id))",
        "CREATE SEQUENCE sq",
        "CREATE SCHEMA se",
        "GRANT INSERT ON ins TO eve",
        "GRANT TRUNCATE ON par TO eve",
        "CREATE TABLE lk (id BIGINT PRIMARY KEY)",
        "GRANT SELECT, UPDATE ON lk TO eve",
        "CREATE SCHEMA sw",
        "CREATE TABLE sw.w (id BIGINT PRIMARY KEY)",
        "GRANT USAGE ON SCHEMA sw TO eve",
        "GRANT INSERT, TRUNCATE ON sw.w TO eve",
        "CREATE TABLE o (id BIGINT PRIMARY KEY)",
        "CREATE TABLE rd (id BIGINT PRIMARY KEY)",
        "INSERT INTO rd (id) VALUES (1), (2) USING OPERATION_ID 'rd1'",
        "CREATE SEQUENCE sn",
        "GRANT SELECT ON rd TO eve",
        "GRANT USAGE ON SEQUENCE sn TO eve",
        "CREATE VIEW vw AS SELECT id FROM rd",
        "GRANT SELECT ON vw TO eve",
    ] {
        if roles || !sql.starts_with("GRANT") {
            setup(&core, "tenant-a", roles.then_some(1), sql);
        }
    }
    if roles {
        setup(&core, "tenant-b", Some(3), "GRANT INSERT ON o TO bob");
    }
    let users = write_user_store_file(&[
        ("alice", "tenant-a", "pw-alice"),
        ("eve", "tenant-a", "pw-eve"),
        ("bob", "tenant-b", "pw-bob"),
    ]);
    (
        spawn_server_with_engine_ddl_users(&users, core, &["alice"]),
        guard,
    )
}

const DENIED: [&str; 7] = [
    "ALTER TABLE t OWNER TO eve",
    "GRANT SELECT ON t TO eve",
    "DROP SCHEMA se",
    "SELECT nextval('sq')",
    "INSERT INTO ins (id, n) VALUES (1, nextval('sq')) USING OPERATION_ID 'e1'",
    "INSERT INTO ins (id, n) VALUES (1, 1), (2, nextval('sq')) RETURNING id USING OPERATION_ID 'e2'",
    "TRUNCATE par CASCADE USING OPERATION_ID 'e3'",
];

/// 次の `ReadyForQuery` まで、または `until_error` なら ErrorResponse まで読み、SQLSTATE（無ければ `ok`）を返す。
/// 失敗した文が、エラーの前に行を返していないことも確かめる。
fn outcome(stream: &mut TcpStream, until_error: bool) -> String {
    outcome_and_rows(stream, until_error).0
}

/// [`outcome`] と、最後の文が返した行数。行を返さない書き込みは、書いた行数。
fn outcome_and_rows(stream: &mut TcpStream, until_error: bool) -> (String, usize) {
    let mut code = "ok".to_string();
    // 実行中の文が返した行数と、最後に終わった文の行数。
    let (mut current, mut rows) = (0, 0);
    loop {
        let (ty, body) = read_message(stream);
        if ty == b'D' {
            current += 1;
        }
        if ty == b'C' {
            // 書き込みの完了タグは、行数で終わる。
            let tag = String::from_utf8_lossy(&body);
            let mut words = tag.trim_end_matches('\0').split(' ');
            rows = match words.next() {
                Some("INSERT" | "UPDATE" | "DELETE" | "MERGE") => words
                    .next_back()
                    .and_then(|n| n.parse().ok())
                    .expect("row count"),
                _ => current,
            };
            current = 0;
        }
        if ty == b'E' {
            assert_eq!(current, 0, "rows before the error");
            code = body
                .split(|b| *b == 0)
                .find_map(|f| f.strip_prefix(b"C"))
                .map(|c| String::from_utf8_lossy(c).to_string())
                .expect("sqlstate");
            if until_error {
                return (code, rows);
            }
        }
        if ty == b'Z' {
            return (code, rows);
        }
    }
}

fn simple(stream: &mut TcpStream, sql: &str) -> String {
    send_simple_query(stream, sql);
    outcome(stream, false)
}

fn send_extended(stream: &mut TcpStream, sql: &str) {
    send_length_prefixed_message(stream, b'P', &parse_body("", sql, 0));
    send_length_prefixed_message(stream, b'B', &bind_body("", ""));
    send_length_prefixed_message(stream, b'E', &execute_body("", 0));
}

fn bob_insert(n: &mut u32) -> String {
    *n += 1;
    format!("INSERT INTO o (id) VALUES ({n}) USING OPERATION_ID 'b{n}'")
}

/// 別テナントが占有している間も `42501` のままで、拒否の後（Sync の前・明示 Tx を開いたまま）に別テナントが書ける。
#[test]
fn denied_statements_never_take_the_writer_over_the_wire() {
    let (addr, _g) = serve();
    let mut eve = authenticate_to_ready_for_query(addr, "eve", "pw-eve");
    let mut bob = authenticate_to_ready_for_query(addr, "bob", "pw-bob");
    let mut n = 0;
    for sql in DENIED {
        // Sync を送る前。
        send_extended(&mut eve, sql);
        send_length_prefixed_message(&mut eve, b'H', &[]);
        eve.flush().expect("flush");
        assert_eq!(outcome(&mut eve, true), "42501", "{sql}");
        assert_eq!(simple(&mut bob, &bob_insert(&mut n)), "ok", "{sql}");
        send_length_prefixed_message(&mut eve, b'S', &[]);
        assert_eq!(outcome(&mut eve, false), "ok", "{sql}");

        // 明示 Tx を開いたまま（簡易・拡張）。
        for extended in [false, true] {
            // SAVEPOINT があると、失敗した Tx も占有を手放さない。
            assert_eq!(simple(&mut eve, "BEGIN"), "ok");
            assert_eq!(simple(&mut eve, "SAVEPOINT a"), "ok");
            let got = if extended {
                send_extended(&mut eve, sql);
                send_length_prefixed_message(&mut eve, b'S', &[]);
                outcome(&mut eve, false)
            } else {
                simple(&mut eve, sql)
            };
            assert_eq!(got, "42501", "extended={extended} {sql}");
            assert_eq!(simple(&mut bob, &bob_insert(&mut n)), "ok", "{sql}");
            assert_eq!(simple(&mut eve, "ROLLBACK"), "ok");
        }

        // 別テナントが占有している間。
        assert_eq!(simple(&mut bob, "BEGIN"), "ok");
        assert_eq!(simple(&mut bob, &bob_insert(&mut n)), "ok");
        assert_eq!(simple(&mut eve, sql), "42501", "busy simple {sql}");
        send_extended(&mut eve, sql);
        send_length_prefixed_message(&mut eve, b'S', &[]);
        assert_eq!(outcome(&mut eve, false), "42501", "busy extended {sql}");
        assert_eq!(simple(&mut bob, "COMMIT"), "ok");
    }
}

/// Bind の後に取り消された権限は、別テナントが占有している間でも `42501`。権限が残っていれば今までどおり書ける。
/// 拒否するのは Execute の前のゲート。占有を待つ間の `REVOKE` は `revoke_while_waiting_for_the_writer_is_denied`。
#[test]
fn revoke_after_bind_is_denied_before_the_writer() {
    let (addr, _g) = serve();
    let mut alice = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
    let mut eve = authenticate_to_ready_for_query(addr, "eve", "pw-eve");
    let mut bob = authenticate_to_ready_for_query(addr, "bob", "pw-bob");
    let mut n = 0;
    let bind_sql = |eve: &mut TcpStream, sql: &str| {
        send_length_prefixed_message(eve, b'P', &parse_body("", sql, 0));
        send_length_prefixed_message(eve, b'B', &bind_body("", ""));
        send_length_prefixed_message(eve, b'H', &[]);
        eve.flush().expect("flush");
        assert_eq!(read_message(eve).0, b'1');
        assert_eq!(read_message(eve).0, b'2');
    };
    let bind = |eve: &mut TcpStream, id: u32| {
        let sql = format!("INSERT INTO ins (id, n) VALUES ({id}, 1) USING OPERATION_ID 'p{id}'");
        bind_sql(eve, &sql);
    };
    let execute = |eve: &mut TcpStream| {
        send_length_prefixed_message(eve, b'E', &execute_body("", 0));
        send_length_prefixed_message(eve, b'S', &[]);
        outcome(eve, false)
    };

    bind(&mut eve, 1);
    assert_eq!(execute(&mut eve), "ok");

    bind(&mut eve, 2);
    assert_eq!(simple(&mut alice, "REVOKE INSERT ON ins FROM eve"), "ok");
    assert_eq!(simple(&mut bob, "BEGIN"), "ok");
    assert_eq!(simple(&mut bob, &bob_insert(&mut n)), "ok");
    assert_eq!(execute(&mut eve), "42501");
    assert_eq!(simple(&mut bob, "COMMIT"), "ok");

    for lock in ["FOR UPDATE", "FOR SHARE"] {
        let sql = format!("SELECT id FROM lk {lock}");
        bind_sql(&mut eve, &sql);
        assert_eq!(execute(&mut eve), "ok", "{sql}");
        bind_sql(&mut eve, &sql);
        assert_eq!(simple(&mut alice, "REVOKE UPDATE ON lk FROM eve"), "ok");
        assert_eq!(execute(&mut eve), "42501", "{sql}");
        assert_eq!(simple(&mut alice, "GRANT UPDATE ON lk TO eve"), "ok");
    }
    // 表の権限は残し、SCHEMA の `USAGE` だけを取り消す。
    for (i, sql) in ["INSERT INTO sw.w (id) VALUES (1)", "TRUNCATE sw.w"]
        .iter()
        .enumerate()
    {
        let with_id = |n: u32| format!("{sql} USING OPERATION_ID 'sw{i}{n}'");
        bind_sql(&mut eve, &with_id(1));
        assert_eq!(execute(&mut eve), "ok", "{sql}");
        bind_sql(&mut eve, &with_id(2));
        let revoke = "REVOKE USAGE ON SCHEMA sw FROM eve";
        assert_eq!(simple(&mut alice, revoke), "ok");
        assert_eq!(execute(&mut eve), "42501", "{sql}");
        let grant = "GRANT USAGE ON SCHEMA sw TO eve";
        assert_eq!(simple(&mut alice, grant), "ok");
    }
}

/// `LOCK TABLE` の拒否も占有を取らない。1 メッセージに `BEGIN` と並べた形・拡張クエリ・占有の競合中も `42501`・`42P01` のまま。
/// 権限を付ければ取れる。
#[test]
fn denied_lock_table_never_takes_the_writer_over_the_wire() {
    let (addr, _g) = serve();
    let mut alice = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
    let mut eve = authenticate_to_ready_for_query(addr, "eve", "pw-eve");
    let mut bob = authenticate_to_ready_for_query(addr, "bob", "pw-bob");
    let mut n = 0;
    for (sql, want) in [
        ("LOCK TABLE t", "42501"),
        ("LOCK TABLE t IN ACCESS SHARE MODE NOWAIT", "42501"),
        ("LOCK TABLE ins", "42501"),
        ("LOCK TABLE nosuch", "42P01"),
    ] {
        for busy in [false, true] {
            for form in ["simple", "extended", "one message"] {
                if busy {
                    assert_eq!(simple(&mut bob, "BEGIN"), "ok");
                    assert_eq!(simple(&mut bob, &bob_insert(&mut n)), "ok");
                }
                let got = if form == "one message" {
                    simple(&mut eve, &format!("BEGIN; SAVEPOINT a; {sql}"))
                } else {
                    assert_eq!(simple(&mut eve, "BEGIN"), "ok");
                    assert_eq!(simple(&mut eve, "SAVEPOINT a"), "ok");
                    if form == "simple" {
                        simple(&mut eve, sql)
                    } else {
                        send_extended(&mut eve, sql);
                        send_length_prefixed_message(&mut eve, b'S', &[]);
                        outcome(&mut eve, false)
                    }
                };
                assert_eq!(got, want, "busy={busy} {form} {sql}");
                if busy {
                    assert_eq!(simple(&mut bob, "COMMIT"), "ok");
                }
                assert_eq!(simple(&mut bob, &bob_insert(&mut n)), "ok", "{form} {sql}");
                assert_eq!(simple(&mut eve, "ROLLBACK"), "ok");
            }
        }
    }
    let row_exclusive = "LOCK TABLE ins IN ROW EXCLUSIVE MODE";
    assert_eq!(simple(&mut alice, "GRANT MAINTAIN ON t TO eve"), "ok");
    for sql in ["LOCK TABLE t", row_exclusive] {
        assert_eq!(simple(&mut eve, "BEGIN"), "ok");
        assert_eq!(simple(&mut eve, sql), "ok", "{sql}");
        assert_eq!(simple(&mut bob, &bob_insert(&mut n)), "55P03", "{sql}");
        assert_eq!(simple(&mut eve, "COMMIT"), "ok");
    }
}

const ON_INS: &str = "INSERT ON ins";
const ON_SCHEMA: &str = "USAGE ON SCHEMA sw";
const ON_RD: &str = "SELECT ON rd";

/// 文が占有を待っている間に確定した `REVOKE` を、占有の後に見て拒否する。拒否の後は、占有が空いていて、行も無い。
/// `alice` が明示 Tx で占有を持ったまま `REVOKE` を流し、`eve` の文に応答が無いこと（待っていること）を確かめて確定する。
fn check_revoke_while_waiting(statements: &[(&str, &str)]) {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Form {
        Simple,
        SimpleTxn,
        Extended,
        ExtendedTxn,
    }
    let (addr, _g) = serve_with(Duration::from_secs(30));
    let mut alice = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
    let mut bob = authenticate_to_ready_for_query(addr, "bob", "pw-bob");
    let mut n = 0;
    for &(sql, right) in statements {
        for form in [
            Form::Simple,
            Form::SimpleTxn,
            Form::Extended,
            Form::ExtendedTxn,
        ] {
            let is_copy = sql.starts_with("COPY");
            let extended = matches!(form, Form::Extended | Form::ExtendedTxn);
            // Tx の外の拡張クエリの DML は、Sync の区間が占有を取った後に Execute のゲートが判定する。
            if extended && (is_copy || (form == Form::Extended && right != ON_RD)) {
                continue;
            }
            for revoked in [false, true] {
                let mut eve = authenticate_to_ready_for_query(addr, "eve", "pw-eve");
                n += 1;
                let case = format!("{form:?} {sql} revoked={revoked}");
                let two_columns = sql.contains("(id, n)");
                let sql = sql.replace("{k}", &(1000 + n).to_string());
                let in_txn = matches!(form, Form::SimpleTxn | Form::ExtendedTxn);
                if in_txn {
                    assert_eq!(simple(&mut eve, "BEGIN"), "ok");
                }
                assert_eq!(simple(&mut alice, "BEGIN"), "ok");
                let hold = format!("INSERT INTO t (id) VALUES ({n}) USING OPERATION_ID 'h{n}'");
                assert_eq!(simple(&mut alice, &hold), "ok", "{case}");
                if revoked {
                    let revoke = format!("REVOKE {right} FROM eve");
                    assert_eq!(simple(&mut alice, &revoke), "ok", "{case}");
                }
                if is_copy {
                    send_simple_query(&mut eve, &sql);
                    assert_eq!(read_message(&mut eve).0, b'G', "{case}");
                    let row = if two_columns {
                        format!("{}\t1\n", 1000 + n)
                    } else {
                        format!("{}\n", 1000 + n)
                    };
                    send_length_prefixed_message(&mut eve, b'd', row.as_bytes());
                    send_length_prefixed_message(&mut eve, b'c', b"");
                } else if extended {
                    send_extended(&mut eve, &sql);
                    send_length_prefixed_message(&mut eve, b'S', &[]);
                } else {
                    send_simple_query(&mut eve, &sql);
                }
                eve.flush().expect("flush");
                if extended {
                    assert_eq!(read_message(&mut eve).0, b'1', "{case}");
                    assert_eq!(read_message(&mut eve).0, b'2', "{case}");
                }
                let previous = eve.read_timeout().expect("read timeout");
                eve.set_read_timeout(Some(Duration::from_millis(150)))
                    .expect("set timeout");
                let answered = eve.peek(&mut [0u8; 1]);
                assert!(answered.is_err(), "{case}: did not wait: {answered:?}");
                eve.set_read_timeout(previous).expect("restore timeout");
                assert_eq!(simple(&mut alice, "COMMIT"), "ok", "{case}");
                let want = if revoked { "42501" } else { "ok" };
                assert_eq!(outcome(&mut eve, false), want, "{case}");
                if in_txn && !revoked {
                    assert_eq!(simple(&mut eve, "COMMIT"), "ok", "{case}");
                }
                // `eve` の Tx を失敗したまま開いていても、別テナントが書ける。
                let id = 5000 + n;
                let insert = format!("INSERT INTO o (id) VALUES ({id}) USING OPERATION_ID 'o{id}'");
                assert_eq!(simple(&mut bob, &insert), "ok", "{case}");
                if revoked {
                    // 書けていれば、同じ行の追加が一意性の違反になる。
                    let table = if right == ON_SCHEMA { "sw.w" } else { "ins" };
                    let again = format!(
                        "INSERT INTO {table} (id) VALUES ({0}) USING OPERATION_ID 'a{0}'",
                        1000 + n
                    );
                    if right != "UPDATE ON lk" {
                        assert_eq!(simple(&mut alice, &again), "ok", "{case}");
                    }
                    let grant = format!("GRANT {right} TO eve");
                    assert_eq!(simple(&mut alice, &grant), "ok", "{case}");
                }
            }
        }
    }
}

#[test]
fn revoke_while_waiting_for_the_writer_is_denied() {
    check_revoke_while_waiting(&[
        (
            "INSERT INTO ins (id, n) VALUES ({k}, 1) USING OPERATION_ID 'w{k}'",
            ON_INS,
        ),
        ("SELECT id FROM lk FOR UPDATE", "UPDATE ON lk"),
        (
            "INSERT INTO sw.w (id) VALUES ({k}) USING OPERATION_ID 'w{k}'",
            ON_SCHEMA,
        ),
    ]);
}

/// 占有を取る読み取りも同じ。拒否された文は行も値も返さない（`42501` だけを返す）。
#[test]
fn revoke_while_a_read_waits_for_the_writer_is_denied() {
    check_revoke_while_waiting(&[
        ("SELECT nextval('sn'), id FROM rd", ON_RD),
        ("EXPLAIN ANALYZE SELECT nextval('sn'), id FROM rd", ON_RD),
    ]);
}

#[test]
fn revoke_while_a_copy_waits_for_the_writer_is_denied() {
    check_revoke_while_waiting(&[
        (
            "COPY ins (id, n) FROM STDIN USING OPERATION_ID 'w{k}'",
            ON_INS,
        ),
        (
            "COPY sw.w (id) FROM STDIN USING OPERATION_ID 'w{k}'",
            ON_SCHEMA,
        ),
    ]);
}

const VIEW_SAME: &str = "CREATE OR REPLACE VIEW vw AS SELECT id FROM rd";
const VIEW_NEW: &str = "CREATE OR REPLACE VIEW vw AS SELECT id FROM rd WHERE id = 2";

/// 占有を待つ間にビューの定義が変わった文は `40001`。同じ定義の作り直しと、変更が無いときは成功し、どの応答でも、失敗した
/// Tx を開いたままにして別テナントが書ける。
///
/// Tx の外の拡張クエリの DML は、占有を取ってから portal を照合するので、ロールに束縛したセッションでは `0A000` になる。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn a_view_changed_while_waiting_for_the_writer() {
    let mut n = 0;
    let mut wrong = Vec::new();
    let insert = "INSERT INTO ins (id) SELECT id + {k} FROM vw LIMIT 5 USING OPERATION_ID 'v{k}'";
    let merge = "MERGE INTO tg USING vw ON tg.id = vw.id WHEN MATCHED THEN UPDATE SET n = {k} USING OPERATION_ID 'v{k}'";
    for roles in [true, false] {
        let (addr, _g) = serve_for(Duration::from_secs(30), roles);
        let mut alice = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
        let mut bob = authenticate_to_ready_for_query(addr, "bob", "pw-bob");
        assert_eq!(
            simple(
                &mut alice,
                "CREATE TABLE tg (id BIGINT PRIMARY KEY, n BIGINT)"
            ),
            "ok"
        );
        let rows = "INSERT INTO tg (id, n) VALUES (1, 1), (2, 2) USING OPERATION_ID 'tg'";
        assert_eq!(simple(&mut alice, rows), "ok");
        if roles {
            assert_eq!(
                simple(&mut alice, "GRANT SELECT, UPDATE ON tg TO eve"),
                "ok"
            );
        }
        for sql in [insert, "SELECT nextval('sn'), id FROM vw", merge] {
            for (extended, in_txn) in [(false, false), (false, true), (true, false), (true, true)] {
                for change in [None, Some(VIEW_SAME), Some(VIEW_NEW)] {
                    n += 1;
                    let case =
                        format!("roles={roles} ext={extended} txn={in_txn} {sql} / {change:?}");
                    let sql = sql.replace("{k}", &(1000 * n).to_string());
                    assert_eq!(simple(&mut alice, VIEW_SAME), "ok", "{case}");
                    let mut waiting = authenticate_to_ready_for_query(addr, "eve", "pw-eve");
                    if in_txn {
                        assert_eq!(simple(&mut waiting, "BEGIN"), "ok");
                    }
                    assert_eq!(simple(&mut alice, "BEGIN"), "ok");
                    let hold = format!("INSERT INTO t (id) VALUES ({n}) USING OPERATION_ID 'w{n}'");
                    assert_eq!(simple(&mut alice, &hold), "ok", "{case}");
                    if let Some(change) = change {
                        assert_eq!(simple(&mut alice, change), "ok", "{case}");
                    }
                    if extended {
                        send_extended(&mut waiting, &sql);
                        send_length_prefixed_message(&mut waiting, b'S', &[]);
                        waiting.flush().expect("flush");
                        assert_eq!(read_message(&mut waiting).0, b'1', "{case}");
                        assert_eq!(read_message(&mut waiting).0, b'2', "{case}");
                    } else {
                        send_simple_query(&mut waiting, &sql);
                        waiting.flush().expect("flush");
                    }
                    let previous = waiting.read_timeout().expect("read timeout");
                    waiting
                        .set_read_timeout(Some(Duration::from_millis(150)))
                        .expect("set timeout");
                    let answered = waiting.peek(&mut [0u8; 1]);
                    assert!(answered.is_err(), "{case}: did not wait: {answered:?}");
                    waiting.set_read_timeout(previous).expect("restore timeout");
                    assert_eq!(simple(&mut alice, "COMMIT"), "ok", "{case}");
                    let (got, rows) = outcome_and_rows(&mut waiting, false);
                    let succeeds = sql.starts_with("MERGE") && !extended && !in_txn;
                    if got == "ok" {
                        let changed = succeeds && change == Some(VIEW_NEW);
                        assert_eq!(rows, if changed { 1 } else { 2 }, "{case}");
                    }
                    let portal_gate = extended && !in_txn && roles && !sql.contains("nextval");
                    let want = match change {
                        Some(_) if portal_gate => "0A000",
                        Some(VIEW_NEW) if !succeeds => "40001",
                        _ => "ok",
                    };
                    if got != want {
                        wrong.push(format!("{case}: {got}, want {want}"));
                    }
                    if in_txn && got == "ok" {
                        assert_eq!(simple(&mut waiting, "COMMIT"), "ok", "{case}");
                    }
                    let id = 9000 + n;
                    let other =
                        format!("INSERT INTO o (id) VALUES ({id}) USING OPERATION_ID 'p{id}'");
                    assert_eq!(simple(&mut bob, &other), "ok", "{case}");
                }
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// 名前つきの準備済みの文を束縛するときの、Tx の状態。
#[derive(Debug, Clone, Copy, PartialEq)]
enum BoundIn {
    NoTxn,
    /// まだ書いていない明示 Tx。
    Txn,
    /// 先に書いた明示 Tx。
    TxnAfterWrite,
    /// 同じ Sync 区間の、先の書き込みを実行した後。
    SectionAfterWrite,
    /// 同じ Sync 区間の、先の書き込みを実行する前（束縛だけを先に送る）。
    SectionBeforeWrite,
}

const IN_TXN: [BoundIn; 4] = [
    BoundIn::Txn,
    BoundIn::TxnAfterWrite,
    BoundIn::SectionAfterWrite,
    BoundIn::SectionBeforeWrite,
];

/// 名前つきの準備済みの文は、準備の後にビューの定義が変わっても、変わった後の定義で成功する。束縛と実行の間に占有を取った
/// Tx の `SELECT` は、`40001` になっても束縛し直せば成功する。
#[test]
fn a_named_statement_follows_a_view_changed_after_parse() {
    let statements = [
        "INSERT INTO ins (id) SELECT id + {k} FROM vw LIMIT 5 USING OPERATION_ID 'n{k}'",
        "UPDATE tg SET n = 7 FROM vw WHERE tg.id = vw.id USING OPERATION_ID 'n{k}'",
        "DELETE FROM tg USING vw WHERE tg.id = vw.id USING OPERATION_ID 'n{k}'",
        "MERGE INTO tg USING vw ON tg.id = vw.id WHEN MATCHED THEN UPDATE SET n = 8 USING OPERATION_ID 'n{k}'",
        "WITH x AS (INSERT INTO ins (id) VALUES ({k}) RETURNING id) SELECT id FROM vw USING OPERATION_ID 'n{k}'",
        "EXPLAIN ANALYZE INSERT INTO ins (id) SELECT id + {k} FROM vw LIMIT 5 USING OPERATION_ID 'n{k}'",
        "EXPLAIN ANALYZE UPDATE tg SET n = 9 FROM vw WHERE tg.id = vw.id USING OPERATION_ID 'n{k}'",
        "EXPLAIN ANALYZE SELECT nextval('sn'), id FROM vw",
        "SELECT id FROM vw FOR UPDATE",
        "SELECT nextval('sn'), id FROM vw",
    ];
    let select = "SELECT id FROM vw";
    let mut k = 0;
    let mut wrong = Vec::new();
    for roles in [true, false] {
        let (addr, _g) = serve_for(Duration::from_millis(200), roles);
        let mut alice = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
        assert_eq!(
            simple(
                &mut alice,
                "CREATE TABLE tg (id BIGINT PRIMARY KEY, n BIGINT)"
            ),
            "ok"
        );
        if roles {
            for sql in [
                "GRANT SELECT, INSERT, UPDATE, DELETE ON tg TO eve",
                "GRANT SELECT, UPDATE ON vw TO eve",
                "GRANT SELECT ON ins TO eve",
            ] {
                assert_eq!(simple(&mut alice, sql), "ok", "{sql}");
            }
        }
        let all = statements.iter().flat_map(|sql| {
            [BoundIn::NoTxn]
                .into_iter()
                .chain(IN_TXN)
                .map(move |s| (*sql, s))
        });
        for (sql, state) in all.chain(IN_TXN.map(|s| (select, s))) {
            k += 1;
            let case = format!("roles={roles} {state:?} {sql}");
            let is_select = sql == select;
            let sql = sql.replace("{k}", &(k * 1000).to_string());
            let in_txn = matches!(state, BoundIn::Txn | BoundIn::TxnAfterWrite);
            let refill = format!("INSERT INTO tg (id, n) VALUES (1, 1), (2, 2) ON CONFLICT (id) DO NOTHING USING OPERATION_ID 't{k}'");
            assert_eq!(simple(&mut alice, &refill), "ok", "{case}");
            assert_eq!(simple(&mut alice, VIEW_SAME), "ok");
            let mut c = authenticate_to_ready_for_query(addr, "eve", "pw-eve");
            send_length_prefixed_message(&mut c, b'P', &parse_body("s", &sql, 0));
            send_length_prefixed_message(&mut c, b'S', &[]);
            assert_eq!(outcome(&mut c, false), "ok", "{case}");
            assert_eq!(simple(&mut alice, VIEW_NEW), "ok");
            let write = format!("INSERT INTO ins (id) VALUES ({k}) USING OPERATION_ID 'f{k}'");
            let mut attempt = || {
                if in_txn {
                    assert_eq!(simple(&mut c, "BEGIN"), "ok", "{case}");
                }
                if state == BoundIn::TxnAfterWrite {
                    assert_eq!(simple(&mut c, &write), "ok", "{case}");
                }
                let section = matches!(
                    state,
                    BoundIn::SectionAfterWrite | BoundIn::SectionBeforeWrite
                );
                if section {
                    send_length_prefixed_message(&mut c, b'P', &parse_body("", &write, 0));
                    send_length_prefixed_message(&mut c, b'B', &bind_body("w", ""));
                }
                if state == BoundIn::SectionBeforeWrite {
                    send_length_prefixed_message(&mut c, b'B', &bind_body("p", "s"));
                }
                if section {
                    send_length_prefixed_message(&mut c, b'E', &execute_body("w", 0));
                }
                if state != BoundIn::SectionBeforeWrite {
                    send_length_prefixed_message(&mut c, b'B', &bind_body("p", "s"));
                }
                send_length_prefixed_message(&mut c, b'E', &execute_body("p", 0));
                send_length_prefixed_message(&mut c, b'S', &[]);
                let got = outcome_and_rows(&mut c, false);
                if in_txn {
                    assert_eq!(simple(&mut c, "ROLLBACK"), "ok", "{case}");
                }
                got
            };
            let first = attempt();
            let again = if first.0 == "ok" {
                first.clone()
            } else {
                attempt()
            };
            let explained = sql.starts_with("EXPLAIN");
            let may_retry = !roles && is_select && state == BoundIn::SectionBeforeWrite;
            let first_ok = first.0 == "ok" || (may_retry && first.0 == "40001");
            if !first_ok || again.0 != "ok" || (again.1 != 1 && !explained) {
                wrong.push(format!("{case}: {first:?}, then {again:?}"));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}
