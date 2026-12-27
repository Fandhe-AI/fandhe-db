//! 切断でアドバイザリロックと待ちが残らないこと（Issue #4531）。切断の検出が時間に依存するため束ねない。

mod common;
#[path = "../../engine/src/test_util/temp_db.rs"]
mod temp_db;

use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

const PASSWORD: &str = "correct-horse";

fn until_ready(stream: &mut TcpStream) -> Vec<(u8, Vec<u8>)> {
    let mut out = Vec::new();
    loop {
        let msg = read_message(stream);
        let done = msg.0 == b'Z';
        out.push(msg);
        if done {
            return out;
        }
    }
}

fn connect(addr: SocketAddr) -> TcpStream {
    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .expect("timeout");
    send_ssl_request_and_startup(&mut stream, "alice", "app");
    assert_eq!(read_auth_request_type(&mut stream), 3);
    send_password_message(&mut stream, PASSWORD);
    until_ready(&mut stream);
    stream
}

fn wait_for_waiters(core: &EngineCore, n: usize) {
    let started = Instant::now();
    while core.advisory_lock_waiters("tenant-a") != n {
        assert!(started.elapsed() < Duration::from_secs(20), "timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn disconnects_release_locks_and_remove_waiters() {
    let path = temp_db::unique_db_path("wire4531-disconnect");
    let _g = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    let users = write_user_store_file(&[("alice", "tenant-a", PASSWORD)]);
    let addr = spawn_server_with_engine(&users, Arc::clone(&core));

    // `BEGIN` 中に切断しても解放される。
    let mut holder = connect(addr);
    send_simple_query(&mut holder, "BEGIN");
    until_ready(&mut holder);
    send_simple_query(&mut holder, "SELECT pg_advisory_lock(1)");
    until_ready(&mut holder);

    // 待機中に切断した接続は、ロックを取らずに行列から外れる。
    let mut leaver = connect(addr);
    send_simple_query(&mut leaver, "SELECT pg_advisory_lock(1)");
    wait_for_waiters(&core, 1);
    let mut waiter = connect(addr);
    send_simple_query(&mut waiter, "SELECT pg_advisory_lock(1)");
    wait_for_waiters(&core, 2);
    drop(leaver);
    wait_for_waiters(&core, 1);

    // 保持者の切断で、残った待機者が取得する。
    drop(holder);
    let response = until_ready(&mut waiter);
    assert!(response.iter().any(|(t, _)| *t == b'D'), "{response:?}");
    assert_eq!(core.advisory_lock_waiters("tenant-a"), 0);

    // 取得した接続が切れれば、次の接続がすぐ取れる。
    drop(waiter);
    let mut next = connect(addr);
    send_simple_query(&mut next, "SELECT pg_advisory_lock(1)");
    let response = until_ready(&mut next);
    assert!(response.iter().any(|(t, _)| *t == b'D'), "{response:?}");
}
