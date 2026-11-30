//! 明示・暗黙トランザクションで `ALTER TABLE ... DROP CONSTRAINT` を積んだ後の文（SQL-80・WIRE-16 のポインタ、
//! Issue #3740。設計記録: `docs/design/explicit-transaction.md`「#3740 の実装記録」）を、生バイトの wire クライアント
//! 越しに検証する結合テスト。
//!
//! psql の `-f`（文末 `;` の明示 Tx）で、外した制約は効かず残る制約は効くこと、ROLLBACK・失敗で制約が復元すること、
//! 複数文メッセージの暗黙 Tx が全体で確定・ロールバックされること、拡張クエリの Parse・Bind・Execute（DROP の後に Parse
//! したものは受理、DROP の前に Bind した portal は固定文言の拒否）を固定する。engine 側の全面的な表は
//! `crates/engine/tests/sql_t40_up/sql3740_drop_constraint_matrix.rs`。`sql80_txn_table_ddl.rs` と同じ流儀。

use crate::common;
use crate::temp_db;

use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql3740-drop-constraint-wire");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    (
        Arc::new(EngineCore::from_storage(
            storage,
            Box::new(CpuScalarProvider),
        )),
        guard,
    )
}

/// DDL 権限を持つユーザー `alice` で接続し、接続済みの stream とサーバーのアドレスを返す。
fn connect(core: Arc<EngineCore>) -> (std::net::TcpStream, std::net::SocketAddr) {
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine_ddl_users(&users_path, core, &["alice"]);
    (
        authenticate_to_ready_for_query(addr, "alice", "correct-horse"),
        addr,
    )
}

fn expect_tag(stream: &mut std::net::TcpStream, sql: &str, tag: &str, status: u8) {
    send_simple_query(stream, sql);
    assert_eq!(read_command_complete(stream), tag, "{sql}");
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
}

fn expect_error(stream: &mut std::net::TcpStream, sql: &str, sqlstate: &str, status: u8) {
    send_simple_query(stream, sql);
    expect_error_response_with_sqlstate(stream, sqlstate);
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
}

fn count_rows(stream: &mut std::net::TcpStream) -> usize {
    send_simple_query(stream, "SELECT id FROM t ORDER BY id LIMIT 10");
    let _ = read_row_description(stream);
    let mut n = 0;
    loop {
        let (kind, _) = read_message(stream);
        match kind {
            b'D' => n += 1,
            b'C' => {}
            b'Z' => return n,
            other => panic!("unexpected message {other}"),
        }
    }
}

/// `t(id PK, code UNIQUE t_code, n CHECK t_ck)` に 2 行。
fn seed(stream: &mut std::net::TcpStream) {
    expect_tag(
        stream,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, code TEXT, n INTEGER);",
        "CREATE TABLE",
        b'I',
    );
    expect_tag(
        stream,
        "ALTER TABLE t ADD CONSTRAINT t_code UNIQUE (code);",
        "ALTER TABLE",
        b'I',
    );
    expect_tag(
        stream,
        "ALTER TABLE t ADD CONSTRAINT t_ck CHECK (n >= 0);",
        "ALTER TABLE",
        b'I',
    );
    expect_tag(
        stream,
        "INSERT INTO t (id, code, n) VALUES (1, 'c1', 1), (2, 'c2', 2) USING OPERATION_ID 'seed';",
        "INSERT 0 2",
        b'I',
    );
}

const DUP: &str = "INSERT INTO t (id, code, n) VALUES (3, 'c1', 3) USING OPERATION_ID 'dup-3';";

#[test]
fn psql_style_drop_constraint_then_duplicate_commits_for_every_connection() {
    let (core, _guard) = new_core();
    let (mut stream, addr) = connect(core);
    seed(&mut stream);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "ALTER TABLE t DROP CONSTRAINT t_code;",
        "ALTER TABLE",
        b'T',
    );
    expect_tag(&mut stream, DUP, "INSERT 0 1", b'T');
    assert_eq!(count_rows(&mut stream), 3);
    // 別接続（同じテナント）は未コミットの DROP を見ず、制約も効く側のカタログのまま。
    let mut other = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    assert_eq!(count_rows(&mut other), 2);
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    assert_eq!(count_rows(&mut other), 3);
    // COMMIT の後は、別接続でも制約が外れている。
    expect_tag(
        &mut other,
        "INSERT INTO t (id, code, n) VALUES (4, 'c1', 4) USING OPERATION_ID 'dup-4';",
        "INSERT 0 1",
        b'I',
    );
}

#[test]
fn remaining_constraints_reject_and_rollback_restores_the_dropped_one() {
    let (core, _guard) = new_core();
    let (mut stream, _addr) = connect(core);
    seed(&mut stream);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "ALTER TABLE t DROP CONSTRAINT t_code;",
        "ALTER TABLE",
        b'T',
    );
    // 残る CHECK は効き、Tx は失敗状態になる。
    expect_error(
        &mut stream,
        "INSERT INTO t (id, code, n) VALUES (3, 'x', -1) USING OPERATION_ID 'bad-3';",
        "23514",
        b'E',
    );
    expect_error(&mut stream, DUP, "25P02", b'E');
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    // 外した UNIQUE は ROLLBACK で復元している。
    expect_error(&mut stream, DUP, "23505", b'I');
    assert_eq!(count_rows(&mut stream), 2);
}

#[test]
fn implicit_transaction_message_with_drop_constraint_commits_or_rolls_back_as_a_whole() {
    let (core, _guard) = new_core();
    let (mut stream, _addr) = connect(core);
    seed(&mut stream);
    send_simple_query(
        &mut stream,
        "ALTER TABLE t DROP CONSTRAINT t_code; \
         INSERT INTO t (id, code, n) VALUES (3, 'c1', 3) USING OPERATION_ID 'imp-3'",
    );
    assert_eq!(read_command_complete(&mut stream), "ALTER TABLE");
    assert_eq!(read_command_complete(&mut stream), "INSERT 0 1");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    assert_eq!(count_rows(&mut stream), 3);
    // 後続の文が失敗したら、DROP も先に成功した INSERT も戻る（CHECK を外した形）。
    send_simple_query(
        &mut stream,
        "ALTER TABLE t DROP CONSTRAINT t_ck; \
         INSERT INTO t (id, code, n) VALUES (4, 'c4', -4) USING OPERATION_ID 'imp-4'; \
         INSERT INTO t (id, code, n) VALUES (1, 'c5', 5) USING OPERATION_ID 'imp-5'",
    );
    assert_eq!(read_command_complete(&mut stream), "ALTER TABLE");
    assert_eq!(read_command_complete(&mut stream), "INSERT 0 1");
    expect_error_response_with_sqlstate(&mut stream, "23505");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    assert_eq!(count_rows(&mut stream), 3);
    // CHECK は復元している。
    expect_error(
        &mut stream,
        "INSERT INTO t (id, code, n) VALUES (4, 'c4', -4) USING OPERATION_ID 'imp-6';",
        "23514",
        b'I',
    );
}

fn bind_with_params(portal: &str, statement: &str, values: &[&str]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(portal.as_bytes());
    body.push(0);
    body.extend_from_slice(statement.as_bytes());
    body.push(0);
    body.extend_from_slice(&0i16.to_be_bytes());
    body.extend_from_slice(&(values.len() as i16).to_be_bytes());
    for v in values {
        body.extend_from_slice(&(v.len() as i32).to_be_bytes());
        body.extend_from_slice(v.as_bytes());
    }
    body.extend_from_slice(&0i16.to_be_bytes());
    body
}

fn send_sync(stream: &mut std::net::TcpStream) {
    send_length_prefixed_message(stream, b'S', b"");
}

fn ext_parse(stream: &mut std::net::TcpStream, statement: &str, sql: &str) {
    send_length_prefixed_message(stream, b'P', &parse_body(statement, sql, 0));
    let (kind, body) = read_message(stream);
    assert_eq!(
        kind,
        b'1',
        "ParseComplete for {sql}: {}",
        String::from_utf8_lossy(&body)
    );
}

fn ext_bind(stream: &mut std::net::TcpStream, portal: &str, statement: &str, values: &[&str]) {
    send_length_prefixed_message(stream, b'B', &bind_with_params(portal, statement, values));
    let (kind, body) = read_message(stream);
    assert_eq!(
        kind,
        b'2',
        "BindComplete: {}",
        String::from_utf8_lossy(&body)
    );
}

fn ext_execute_tag(stream: &mut std::net::TcpStream, portal: &str) -> String {
    send_length_prefixed_message(stream, b'E', &execute_body(portal, 0));
    loop {
        let (kind, body) = read_message(stream);
        match kind {
            b'D' => {}
            b'C' => return String::from_utf8_lossy(&body[..body.len() - 1]).into_owned(),
            other => panic!("unexpected message {}", other as char),
        }
    }
}

#[test]
fn extended_statements_parsed_after_drop_constraint_see_the_dropped_state() {
    let (core, _guard) = new_core();
    let (mut stream, _addr) = connect(core);
    seed(&mut stream);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "ALTER TABLE t DROP CONSTRAINT t_code;",
        "ALTER TABLE",
        b'T',
    );
    // 重複 INSERT は通る。
    ext_parse(
        &mut stream,
        "ins",
        "INSERT INTO t (id, code, n) VALUES ($1, $2, $3) USING OPERATION_ID 'ext-3'",
    );
    ext_bind(&mut stream, "", "ins", &["3", "c1", "3"]);
    assert_eq!(ext_execute_tag(&mut stream, ""), "INSERT 0 1");
    send_sync(&mut stream);
    assert_eq!(read_ready_for_query_status(&mut stream), b'T');
    // 外した UNIQUE を指す `ON CONFLICT (code)` は推論先が無く `42P10`。
    ext_parse(
        &mut stream,
        "ups",
        "INSERT INTO t (id, code, n) VALUES ($1, $2, $3) ON CONFLICT (code) DO NOTHING",
    );
    send_length_prefixed_message(
        &mut stream,
        b'B',
        &bind_with_params("", "ups", &["4", "c1", "4"]),
    );
    let (kind, _) = read_message(&mut stream);
    if kind == b'2' {
        send_length_prefixed_message(&mut stream, b'E', &execute_body("", 0));
        expect_error_response_with_sqlstate(&mut stream, "42P10");
    } else {
        assert_eq!(kind, b'E', "an error at Bind");
    }
    send_sync(&mut stream);
    assert_eq!(read_ready_for_query_status(&mut stream), b'E');
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    assert_eq!(count_rows(&mut stream), 2);
}

/// DROP の前に Bind した portal は、DROP の後の Execute で固定文言の `0A000`（DDL を積んだ Tx に共通の拒否。古い索引・
/// 推論で成功する fail-open を作らない）。Tx は失敗状態で、何も書かれない。
#[test]
// intentional: docs/design/explicit-transaction.md
fn extended_portal_bound_before_drop_constraint_is_rejected_at_execute() {
    let (core, _guard) = new_core();
    let (mut stream, _addr) = connect(core);
    seed(&mut stream);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    ext_parse(
        &mut stream,
        "ins",
        "INSERT INTO t (id, code, n) VALUES ($1, $2, $3) USING OPERATION_ID 'ext-4'",
    );
    ext_bind(&mut stream, "p", "ins", &["3", "c1", "3"]);
    send_sync(&mut stream);
    assert_eq!(read_ready_for_query_status(&mut stream), b'T');
    expect_tag(
        &mut stream,
        "ALTER TABLE t DROP CONSTRAINT t_code;",
        "ALTER TABLE",
        b'T',
    );
    send_length_prefixed_message(&mut stream, b'E', &execute_body("p", 0));
    expect_error_response_with_sqlstate(&mut stream, "0A000");
    send_sync(&mut stream);
    assert_eq!(read_ready_for_query_status(&mut stream), b'E');
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    assert_eq!(count_rows(&mut stream), 2);
    expect_error(&mut stream, DUP, "23505", b'I');
}

/// ドライバの形: `BEGIN` の前に Parse だけ済ませ、同じ Tx で DROP を積んだ後に Bind・Execute する。外した UNIQUE を前提に
/// した `ON CONFLICT (code)` は推論先が無く `42P10`（古い推論で成功しない）。重複 INSERT は通る。
#[test]
fn extended_statement_parsed_before_begin_is_bound_after_drop_constraint() {
    let (core, _guard) = new_core();
    let (mut stream, _addr) = connect(core);
    seed(&mut stream);
    ext_parse(
        &mut stream,
        "ups",
        "INSERT INTO t (id, code, n) VALUES ($1, $2, $3) ON CONFLICT (code) DO NOTHING",
    );
    ext_parse(
        &mut stream,
        "ins",
        "INSERT INTO t (id, code, n) VALUES ($1, $2, $3) USING OPERATION_ID 'pre-3'",
    );
    send_sync(&mut stream);
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "ALTER TABLE t DROP CONSTRAINT t_code;",
        "ALTER TABLE",
        b'T',
    );
    ext_bind(&mut stream, "", "ins", &["3", "c1", "3"]);
    assert_eq!(ext_execute_tag(&mut stream, ""), "INSERT 0 1");
    send_sync(&mut stream);
    assert_eq!(read_ready_for_query_status(&mut stream), b'T');
    send_length_prefixed_message(
        &mut stream,
        b'B',
        &bind_with_params("", "ups", &["4", "c1", "4"]),
    );
    let (kind, _) = read_message(&mut stream);
    if kind == b'2' {
        send_length_prefixed_message(&mut stream, b'E', &execute_body("", 0));
        expect_error_response_with_sqlstate(&mut stream, "42P10");
    } else {
        assert_eq!(kind, b'E', "an error at Bind");
    }
    send_sync(&mut stream);
    assert_eq!(read_ready_for_query_status(&mut stream), b'E');
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    assert_eq!(count_rows(&mut stream), 2);
}
