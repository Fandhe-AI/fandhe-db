//! pg wire 経由の Tx 内の SCHEMA 配下の表の `RENAME TO`・`DROP CONSTRAINT` の固定
//! （SQL-80・TABLE-27 のポインタ、Issue #4025。設計記録: `docs/design/explicit-transaction.md`「#4025 の実装記録」）。
//! 簡易クエリ・複数文メッセージの暗黙 Tx・拡張クエリで、受理のタグ・`ReadyForQuery` の状態・COMMIT と ROLLBACK の後の参照を固定する。
//! 受理しない `DROP CONSTRAINT` の形は、同じ文を autocommit で流した engine の SQLSTATE・文言と一致することを固定する。

use crate::common::*;
use crate::explain_ddl_wire::{error_fields, expect_error, extended_error, new_core};

use std::net::TcpStream;

use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::storage::Visibility;

/// 応答を `ReadyForQuery` まで読み、`<タグ・エラー>|<状態>` に整える。
fn drain(stream: &mut TcpStream) -> String {
    let mut parts: Vec<String> = Vec::new();
    loop {
        let (kind, body) = read_message(stream);
        match kind {
            b'C' => parts.push(
                String::from_utf8_lossy(body.strip_suffix(&[0]).unwrap_or(&body)).into_owned(),
            ),
            b'E' => parts.push(format!("ERR {}", error_fields(&body).0)),
            b'Z' => {
                return format!(
                    "{}|{}",
                    parts.join(","),
                    body.first().map_or('?', |b| *b as char)
                );
            }
            _ => {}
        }
    }
}

fn run(stream: &mut TcpStream, sql: &str) -> String {
    send_simple_query(stream, sql);
    drain(stream)
}

fn ext_parse(stream: &mut TcpStream, sql: &str) -> String {
    send_length_prefixed_message(stream, b'P', &parse_body("", sql, 0));
    send_length_prefixed_message(stream, b'S', b"");
    drain(stream)
}

fn ext_exec(stream: &mut TcpStream) -> String {
    let mut bind = vec![0u8, 0u8];
    bind.extend_from_slice(&[0; 6]);
    send_length_prefixed_message(stream, b'B', &bind);
    send_length_prefixed_message(stream, b'E', &execute_body("", 0));
    send_length_prefixed_message(stream, b'S', b"");
    drain(stream)
}

/// 拡張クエリの 1 文（Parse → Bind → Execute）。Parse が落ちたらその応答。
fn ext_run(stream: &mut TcpStream, sql: &str) -> String {
    let p = ext_parse(stream, sql);
    if p.starts_with('|') {
        ext_exec(stream)
    } else {
        p
    }
}

fn count(stream: &mut TcpStream, table: &str) -> String {
    run(
        stream,
        &format!("SELECT id FROM {table} ORDER BY id LIMIT 10;"),
    )
}

fn ins(id: i64, body: &str, n: i64, op: &str) -> String {
    format!("INSERT INTO s.t (id, body, n) VALUES ({id}, '{body}', {n}) USING OPERATION_ID '{op}';")
}

const WORLD: [&str; 3] = [
    "CREATE SCHEMA s;",
    "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT, n INTEGER, \
     CONSTRAINT t_body UNIQUE (body), CONSTRAINT t_n CHECK (n < 100));",
    "CREATE TABLE s.c (id BIGINT PRIMARY KEY);",
];

fn seed(stream: &mut TcpStream) {
    for sql in WORLD {
        assert!(run(stream, sql).ends_with("|I"), "{sql}");
    }
    for i in 1..=3 {
        let sql = ins(i, &format!("b{i}"), i, &format!("w{i}"));
        assert_eq!(run(stream, &sql), "INSERT 0 1|I", "{sql}");
    }
}

fn alice(label: &str) -> (TcpStream, impl Drop) {
    let (core, guard) = new_core(label);
    let users = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine_ddl_users(&users, core, &["alice"]);
    let mut s = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    seed(&mut s);
    (s, guard)
}

/// 簡易クエリの明示 Tx で表を改名する。改名後の参照は閉じ、ROLLBACK・`ROLLBACK TO` で戻り、COMMIT で確定する。
// tracked: #3699, #3693
#[test]
fn psql_style_rename_commits_or_rolls_back() {
    let (mut s, _g) = alice("sql4025-wire-rename");
    assert_eq!(run(&mut s, "BEGIN;"), "BEGIN|T");
    assert_eq!(run(&mut s, "ALTER TABLE s.t RENAME TO u;"), "ALTER TABLE|T");
    assert_eq!(count(&mut s, "s.u"), "ERR 0A000|E");
    assert_eq!(run(&mut s, "ROLLBACK;"), "ROLLBACK|I");
    assert_eq!(count(&mut s, "s.t"), "SELECT 3|I");
    assert_eq!(count(&mut s, "s.u"), "ERR 42P01|I");

    assert_eq!(run(&mut s, "BEGIN;"), "BEGIN|T");
    assert_eq!(run(&mut s, "SAVEPOINT a;"), "SAVEPOINT|T");
    assert_eq!(run(&mut s, "ALTER TABLE s.t RENAME TO u;"), "ALTER TABLE|T");
    assert_eq!(count(&mut s, "s.u"), "ERR 0A000|E");
    assert_eq!(run(&mut s, "ROLLBACK TO a;"), "ROLLBACK|T");
    assert_eq!(count(&mut s, "s.t"), "SELECT 3|T");
    assert_eq!(run(&mut s, "ROLLBACK;"), "ROLLBACK|I");

    assert_eq!(run(&mut s, "BEGIN;"), "BEGIN|T");
    assert_eq!(run(&mut s, "ALTER TABLE s.t RENAME TO u;"), "ALTER TABLE|T");
    assert_eq!(run(&mut s, "COMMIT;"), "COMMIT|I");
    assert_eq!(count(&mut s, "s.u"), "SELECT 3|I");
    assert_eq!(count(&mut s, "s.t"), "ERR 42P01|I");
}

/// `DROP CONSTRAINT` は Tx を開いたままにし、外した制約に縛られず残る制約は効く。ROLLBACK で戻り、COMMIT で確定する。
#[test]
fn psql_style_drop_constraint_keeps_transaction_open() {
    let (mut s, _g) = alice("sql4025-wire-dropc");
    assert_eq!(run(&mut s, "BEGIN;"), "BEGIN|T");
    assert_eq!(
        run(&mut s, "ALTER TABLE s.t DROP CONSTRAINT t_body;"),
        "ALTER TABLE|T"
    );
    assert_eq!(run(&mut s, &ins(10, "b1", 1, "x1")), "INSERT 0 1|T");
    assert_eq!(
        run(&mut s, "ALTER TABLE s.t DROP CONSTRAINT t_n;"),
        "ALTER TABLE|T"
    );
    assert_eq!(run(&mut s, &ins(11, "z", 500, "x2")), "INSERT 0 1|T");
    assert_eq!(run(&mut s, "ROLLBACK;"), "ROLLBACK|I");
    assert_eq!(run(&mut s, &ins(12, "b1", 1, "x3")), "ERR 23505|I");
    assert_eq!(run(&mut s, &ins(13, "z", 500, "x4")), "ERR 23514|I");
    assert_eq!(count(&mut s, "s.t"), "SELECT 3|I");

    assert_eq!(run(&mut s, "BEGIN;"), "BEGIN|T");
    assert_eq!(
        run(&mut s, "ALTER TABLE s.t DROP CONSTRAINT t_body;"),
        "ALTER TABLE|T"
    );
    assert_eq!(run(&mut s, "COMMIT;"), "COMMIT|I");
    assert_eq!(run(&mut s, &ins(14, "b1", 1, "x5")), "INSERT 0 1|I");
    assert_eq!(run(&mut s, &ins(15, "z", 500, "x6")), "ERR 23514|I");
}

/// 複数文メッセージ（暗黙 Tx）は全体が戻る。
// tracked: #3699, #3693
#[test]
fn implicit_transaction_message_rolls_back_as_a_whole() {
    let (mut s, _g) = alice("sql4025-wire-implicit");
    assert_eq!(
        run(&mut s, "ALTER TABLE s.t RENAME TO u; SELECT id FROM s.u;"),
        "ALTER TABLE,ERR 0A000|I"
    );
    assert_eq!(count(&mut s, "s.t"), "SELECT 3|I");
    let msg = format!(
        "ALTER TABLE s.t DROP CONSTRAINT t_body; {} {}",
        ins(20, "b1", 1, "y1"),
        ins(1, "q", 1, "y2")
    );
    assert_eq!(run(&mut s, &msg), "ALTER TABLE,INSERT 0 1,ERR 23505|I");
    assert_eq!(run(&mut s, &ins(21, "b1", 1, "y3")), "ERR 23505|I");
    assert_eq!(count(&mut s, "s.t"), "SELECT 3|I");
}

/// 拡張クエリでも同じ受理・拒否・状態になる。簡易クエリで積んだ DDL の後の拡張の DDL も通る。
// tracked: #3699, #3693
#[test]
fn extended_rename_and_drop_constraint() {
    let (mut s, _g) = alice("sql4025-wire-ext");
    assert_eq!(run(&mut s, "BEGIN;"), "BEGIN|T");
    assert_eq!(
        ext_run(&mut s, "ALTER TABLE s.t RENAME TO u"),
        "ALTER TABLE|T"
    );
    assert_eq!(ext_run(&mut s, "SELECT id FROM s.u"), "ERR 0A000|E");
    assert_eq!(run(&mut s, "ROLLBACK;"), "ROLLBACK|I");
    assert_eq!(count(&mut s, "s.t"), "SELECT 3|I");

    assert_eq!(run(&mut s, "BEGIN;"), "BEGIN|T");
    assert_eq!(
        run(&mut s, "ALTER TABLE s.t DROP CONSTRAINT t_body;"),
        "ALTER TABLE|T"
    );
    assert_eq!(
        ext_run(&mut s, "ALTER TABLE s.t DROP CONSTRAINT t_n"),
        "ALTER TABLE|T"
    );
    assert_eq!(ext_run(&mut s, &ins(31, "z", 500, "e2")), "INSERT 0 1|T");
    assert_eq!(run(&mut s, "ROLLBACK;"), "ROLLBACK|I");
    assert_eq!(ext_run(&mut s, &ins(32, "z", 500, "e3")), "ERR 23514|I");
    assert_eq!(run(&mut s, "BEGIN;"), "BEGIN|T");
    assert_eq!(
        ext_run(&mut s, "ALTER TABLE s.t DROP CONSTRAINT t_body"),
        "ALTER TABLE|T"
    );
    assert_eq!(ext_run(&mut s, &ins(30, "b1", 1, "e1")), "INSERT 0 1|T");
    assert_eq!(run(&mut s, "COMMIT;"), "COMMIT|I");
    assert_eq!(count(&mut s, "s.t"), "SELECT 4|I");
}

/// `IF EXISTS`・`CASCADE`・`RESTRICT` は autocommit も構文の段で `42601`。Tx 内でも engine と同じ SQLSTATE・文言で閉じる。
// intentional: docs/design/explicit-transaction.md
#[test]
fn rejected_drop_constraint_forms_match_engine() {
    let forms = [
        "ALTER TABLE s.t DROP CONSTRAINT IF EXISTS t_n",
        "ALTER TABLE s.t DROP CONSTRAINT t_n CASCADE",
        "ALTER TABLE s.t DROP CONSTRAINT t_n RESTRICT",
    ];
    let (base, _bg) = new_core("sql4025-wire-base");
    let ctx =
        PolicyContext::with_visibilities("tenant-a", [Visibility::Public, Visibility::Private])
            .expect("valid tenant");
    let mut bs = SessionState::default();
    bs.allow_ddl();
    for sql in &WORLD {
        base.execute_sql_in_session(&ctx, &mut bs, sql.trim_end_matches(';'))
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let (mut s, _g) = alice("sql4025-wire-reject");
    for sql in forms {
        let e = base
            .execute_sql_in_session(&ctx, &mut bs, sql)
            .expect_err("autocommit baseline rejects");
        let (want_code, want_msg) = (e.wire_code().to_string(), e.client_message());
        assert_eq!(want_code, "42601", "{sql}");
        assert!(!want_msg.contains('#'), "{sql}: {want_msg}");

        assert_eq!(run(&mut s, "BEGIN;"), "BEGIN|T");
        let got = expect_error(&mut s, sql, &want_code, b'E');
        assert_eq!(got, want_msg, "{sql}");
        assert_eq!(run(&mut s, "ROLLBACK;"), "ROLLBACK|I");

        assert_eq!(run(&mut s, "BEGIN;"), "BEGIN|T");
        let (_stage, code, msg, status) = extended_error(&mut s, sql);
        assert_eq!(
            (code.as_str(), msg.as_str(), status),
            (want_code.as_str(), want_msg.as_str(), b'E'),
            "{sql}"
        );
        assert_eq!(run(&mut s, "ROLLBACK;"), "ROLLBACK|I");

        assert_eq!(run(&mut s, &ins(40, "z", 500, "r1")), "ERR 23514|I");
    }
}
