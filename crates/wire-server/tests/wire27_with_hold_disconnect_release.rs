//! 切断・`READ_TIMEOUT` で接続の Tx と `WITH HOLD` の登録簿が解放されること（WIRE-27・TASK-347・TASK-348・
//! Issue #3341。設計記録: `docs/design/sql-cursor-with-hold.md` の D5）。
//!
//! 接続ハンドラが抜けると `SessionTransaction` が drop され、途中の Tx の writer も解放される。
//! 実時間（`READ_TIMEOUT`）に依存するため束ねず単独で置く。

#[path = "common/mod.rs"]
mod common;

#[path = "../../engine/src/test_util/temp_db.rs"]
mod temp_db;

use std::io::Read;
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;
use wire_server::limits::SessionLimits;

use common::*;

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("wire27-with-hold-disconnect-release");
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
    for i in 1..=3u64 {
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

/// `Ok` は `DataRow` の件数、`Err` は SQLSTATE 付きのエラー本文。
fn query(stream: &mut TcpStream, sql: &str) -> Result<usize, String> {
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

fn ok(stream: &mut TcpStream, sql: &str) {
    query(stream, sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// 持ち越し `h` と、途中の Tx（書き込み済み・Tx 内の `WITH HOLD` 宣言済み）を残した接続を作る。
fn leave_state(addr: SocketAddr) -> TcpStream {
    let mut s = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    ok(
        &mut s,
        "DECLARE h SCROLL CURSOR WITH HOLD FOR SELECT id FROM documents ORDER BY id LIMIT 100",
    );
    assert_eq!(query(&mut s, "FETCH 1 FROM h"), Ok(1));
    ok(&mut s, "BEGIN");
    ok(
        &mut s,
        "INSERT INTO documents (id, embedding, body) VALUES (50, '[0.1,0.2,0.3]', 'w') USING OPERATION_ID 'dis-1'",
    );
    ok(
        &mut s,
        "DECLARE t CURSOR WITH HOLD FOR SELECT id FROM documents LIMIT 100",
    );
    s
}

/// 解放の確認: 別接続から書き込める（writer 解放）。前の個体は見えず、同名の `DECLARE` が成功する。
fn assert_released(addr: SocketAddr) {
    let mut s = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    // 途中の Tx の writer が残っていれば、ここで待たされる・失敗する。未コミットの行 50 は残らない。
    ok(
        &mut s,
        "INSERT INTO documents (id, embedding, body) VALUES (51, '[0.1,0.2,0.3]', 'w') USING OPERATION_ID 'dis-2'",
    );
    assert_eq!(
        query(&mut s, "SELECT id FROM documents WHERE id = 50"),
        Ok(0)
    );
    for sql in ["FETCH 1 FROM h", "FETCH 1 FROM t", "CLOSE h"] {
        let e = query(&mut s, sql).expect_err(sql);
        assert!(e.contains("34000"), "{sql}: {e}");
    }
    ok(
        &mut s,
        "DECLARE h SCROLL CURSOR WITH HOLD FOR SELECT id FROM documents ORDER BY id LIMIT 100",
    );
    assert_eq!(query(&mut s, "FETCH 1 FROM h"), Ok(1));
}

#[test]
fn disconnect_drops_session_and_held_registry() {
    let (core, _g) = new_core();
    let users = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let (addr, limiter) = spawn_server_with_engine_and_limits(
        &users,
        core,
        8,
        Duration::from_secs(30),
        SessionLimits::default(),
    );
    let s = leave_state(addr);
    wait_for_active_exact(&limiter, 1, Duration::from_secs(5));
    let _ = s.shutdown(std::net::Shutdown::Both);
    drop(s);
    wait_for_active_exact(&limiter, 0, Duration::from_secs(5));
    assert_released(addr);
}

#[test]
fn read_timeout_drops_session_and_held_registry() {
    let (core, _g) = new_core();
    let users = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let (addr, limiter) = spawn_server_with_engine_and_limits(
        &users,
        core,
        8,
        Duration::from_secs(1),
        SessionLimits::default(),
    );
    let mut s = leave_state(addr);
    // 無通信のまま `READ_TIMEOUT` を超えさせる。サーバー側が切断し、枠が戻る。
    wait_for_active_exact(&limiter, 0, Duration::from_secs(10));
    expect_connection_closed(&mut s);
    assert_released(addr);
}
