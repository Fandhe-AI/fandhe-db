//! プーラーの手順（`ROLLBACK` → 初期化 → `CLOSE ALL`）の後に、前の利用者が持ち越した
//! `WITH HOLD` のカーソルが同じロールの次の利用者から見えないこと（WIRE-27・TASK-347・TASK-348。
//! 設計記録: `docs/design/sql-cursor-with-hold.md` の D3）。手順を欠くと見えることも対照で固定する。

use crate::common;

use crate::temp_db;

use std::io::Read;
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("wire27-with-hold-pooler-reset");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            "documents",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(3), false),
                ColumnDef::new("body", ColumnType::Text, false),
            ],
        ))
        .expect("create table");
    let ctx = engine::policy::PolicyContext::new("tenant-a").expect("tenant");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    for i in 1..=6u64 {
        let sql = format!(
            "INSERT INTO documents (id, embedding, body) VALUES ({i}, '[0.1,0.2,0.3]', 'r') USING OPERATION_ID 'seed-{i}'"
        );
        let mut session = engine::sql::mode::SessionState::default();
        core.execute_sql_in_session(&ctx, &mut session, &sql)
            .expect("seed");
    }
    (Arc::new(core), guard)
}

fn read_message(stream: &mut TcpStream) -> (u8, Vec<u8>) {
    let mut head = [0u8; 5];
    stream.read_exact(&mut head).expect("read head");
    let len = i32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
    let mut body = vec![0u8; len.saturating_sub(4)];
    stream.read_exact(&mut body).expect("read body");
    (head[0], body)
}

fn simple_ok(stream: &mut TcpStream, sql: &str) {
    send_simple_query(stream, sql);
    loop {
        let (k, body) = read_message(stream);
        assert_ne!(k, b'E', "{sql}: {}", String::from_utf8_lossy(&body));
        if k == b'Z' {
            return;
        }
    }
}

/// 簡易クエリの結果。`Ok` は受け取った `DataRow` の件数、`Err` は SQLSTATE 付きのエラー本文。
fn simple_result(stream: &mut TcpStream, sql: &str) -> Result<usize, String> {
    send_simple_query(stream, sql);
    let (mut rows, mut err) = (0, None);
    loop {
        let (k, body) = read_message(stream);
        match k {
            b'D' => rows += 1,
            b'E' => err = Some(String::from_utf8_lossy(&body).into_owned()),
            b'Z' => return err.map_or(Ok(rows), Err),
            _ => {}
        }
    }
}

fn assert_code(r: Result<usize, String>, code: &str) {
    let e = r.expect_err("expected an error");
    assert!(e.contains(code), "expected {code}, got {e:?}");
}

/// 同じユーザー（同じロール）で何度でも接続できるサーバーを 1 つ起動する。
fn serve(core: Arc<EngineCore>) -> SocketAddr {
    let users = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    spawn_server_with_engine(&users, core)
}

fn connect(addr: SocketAddr) -> TcpStream {
    authenticate_to_ready_for_query(addr, "alice", "correct-horse")
}

/// `CLOSE ALL` が成功し、完了タグが `CLOSE CURSOR` であること。
fn close_all_ok(stream: &mut TcpStream) {
    send_simple_query(stream, "CLOSE ALL");
    let mut tag = None;
    loop {
        let (k, body) = read_message(stream);
        match k {
            b'E' => panic!("CLOSE ALL: {}", String::from_utf8_lossy(&body)),
            b'C' => tag = Some(String::from_utf8_lossy(&body).into_owned()),
            b'Z' => break,
            _ => {}
        }
    }
    let tag = tag.expect("CommandComplete");
    assert!(tag.starts_with("CLOSE CURSOR"), "unexpected tag {tag:?}");
}

/// 前の利用者が持ち越した `c` と、Tx の中の `d` を残して接続を渡す状態にする。
fn previous_user_leaves_cursors(stream: &mut TcpStream) {
    simple_ok(stream, "BEGIN");
    simple_ok(
        stream,
        "DECLARE c CURSOR WITH HOLD FOR SELECT id FROM documents LIMIT 100",
    );
    simple_ok(stream, "COMMIT");
    simple_ok(stream, "BEGIN");
    simple_ok(
        stream,
        "DECLARE d CURSOR FOR SELECT id FROM documents LIMIT 100",
    );
}

/// プーラーの手順（`ROLLBACK` → 既存の初期化 → `CLOSE ALL`）。
fn pooler_steps(stream: &mut TcpStream) {
    simple_ok(stream, "ROLLBACK");
    simple_ok(stream, "RESET ROLE");
    simple_ok(stream, "RESET search_path");
    close_all_ok(stream);
}

#[test]
fn pooler_steps_hide_previous_cursors_on_reused_connection() {
    let (core, _g) = new_core();
    let mut s = connect(serve(core));
    previous_user_leaves_cursors(&mut s);
    pooler_steps(&mut s);
    assert_code(simple_result(&mut s, "FETCH 1 FROM c"), "34000");
    assert_code(simple_result(&mut s, "FETCH 1 FROM d"), "34000");
}

#[test]
fn close_all_in_failed_tx_is_rejected_and_rollback_first_clears() {
    let (core, _g) = new_core();
    let mut s = connect(serve(core));
    simple_ok(&mut s, "BEGIN");
    simple_ok(
        &mut s,
        "DECLARE c CURSOR WITH HOLD FOR SELECT id FROM documents LIMIT 100",
    );
    simple_ok(&mut s, "COMMIT");
    simple_ok(&mut s, "BEGIN");
    assert!(simple_result(&mut s, "SELECT id FROM no_such_table").is_err());
    assert_code(simple_result(&mut s, "CLOSE ALL"), "25P02");
    simple_ok(&mut s, "ROLLBACK");
    // ROLLBACK だけでは持ち越したカーソルは消えない。
    assert_eq!(simple_result(&mut s, "FETCH 1 FROM c"), Ok(1));
    close_all_ok(&mut s);
    assert_code(simple_result(&mut s, "FETCH 1 FROM c"), "34000");
}

/// 対照: `CLOSE ALL` を欠くと同じロールの次の利用者に前のカーソルの行が返る（DB 側では防がない運用の前提）。
#[test]
fn rollback_and_reset_without_close_all_keep_held_cursor() {
    let (core, _g) = new_core();
    let mut s = connect(serve(core));
    previous_user_leaves_cursors(&mut s);
    simple_ok(&mut s, "ROLLBACK");
    simple_ok(&mut s, "RESET ROLE");
    simple_ok(&mut s, "RESET search_path");
    assert_eq!(simple_result(&mut s, "FETCH 1 FROM c"), Ok(1));
}

#[test]
fn new_connection_with_same_role_does_not_see_previous_cursor() {
    let (core, _g) = new_core();
    let addr = serve(core);
    let mut a = connect(addr);
    previous_user_leaves_cursors(&mut a);
    let mut b = connect(addr);
    assert_code(simple_result(&mut b, "FETCH 1 FROM c"), "34000");
    pooler_steps(&mut a);
    drop(a);
    let mut b2 = connect(addr);
    assert_code(simple_result(&mut b2, "FETCH 1 FROM c"), "34000");
}
