//! `DEFAULT nextval` の列を省いた `COPY FROM STDIN` を wire 越しに固定する E2E（TABLE-24・WIRE-17 のポインタ、Issue #3762）。
//! 採番値の意味論の確定オラクルは engine の `crates/engine/tests/sql_t40_up/sql3762_copy_default_nextval.rs`
//! （設計記録は `docs/design/sequence-namespace-and-ledger.md`「Issue #3762 実装記録」）。
//!
//! 見るのは wire 層の責務（`COPY n` タグ・`ReadyForQuery` の状態・`CopyFail`・不正データ・2 接続）。
//! サーバーはポート 0・一意な一時 DB で、sleep は使わない。

use crate::common;
use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

fn serve() -> (std::net::SocketAddr, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("wire-sql3762");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    let users_path = write_user_store_file(&[
        ("alice", "tenant-a", "pw-alice"),
        ("bob", "tenant-b", "pw-bob"),
    ]);
    let addr = spawn_server_with_engine_ddl_users(&users_path, core, &["alice", "bob"]);
    (addr, guard)
}

fn exec(s: &mut TcpStream, sql: &str) {
    send_simple_query(s, sql);
    let _ = read_command_complete(s);
    read_ready_for_query(s);
}

fn collect_until_ready(s: &mut TcpStream) -> (Vec<(u8, Vec<u8>)>, u8) {
    let mut out = Vec::new();
    loop {
        let (kind, body) = read_message(s);
        if kind == b'Z' {
            return (out, *body.last().expect("status byte"));
        }
        out.push((kind, body));
    }
}

fn tag_of(msgs: &[(u8, Vec<u8>)]) -> Option<String> {
    msgs.iter()
        .find(|(k, _)| *k == b'C')
        .map(|(_, b)| String::from_utf8_lossy(b.strip_suffix(&[0]).unwrap_or(b)).to_string())
}

fn sqlstate_of(msgs: &[(u8, Vec<u8>)]) -> Option<String> {
    let (_, body) = msgs.iter().find(|(k, _)| *k == b'E')?;
    body.split(|b| *b == 0).find_map(|f| match f.split_first() {
        Some((b'C', v)) => Some(String::from_utf8_lossy(v).into_owned()),
        _ => None,
    })
}

fn copy_simple(s: &mut TcpStream, sql: &str, payload: &[u8]) -> (Vec<(u8, Vec<u8>)>, u8) {
    send_simple_query(s, sql);
    let (ty, _) = read_message(s);
    assert_eq!(ty, b'G', "expected CopyInResponse");
    send_length_prefixed_message(s, b'd', payload);
    send_length_prefixed_message(s, b'c', b"");
    collect_until_ready(s)
}

/// `SELECT n FROM cd ORDER BY id` の整数列。
fn ns(s: &mut TcpStream) -> Vec<i64> {
    send_simple_query(s, "SELECT n FROM cd ORDER BY id");
    let _ = read_row_description(s);
    let mut v = Vec::new();
    loop {
        let (kind, body) = read_message(s);
        match kind {
            b'D' => {
                let len = body
                    .get(2..6)
                    .and_then(|b| <[u8; 4]>::try_from(b).ok())
                    .map(i32::from_be_bytes)
                    .expect("column length");
                let n = usize::try_from(len).expect("non-null column");
                let text = String::from_utf8_lossy(body.get(6..6 + n).expect("value")).to_string();
                v.push(text.parse::<i64>().expect("integer"));
            }
            b'C' => break,
            other => panic!("unexpected message {}", other as char),
        }
    }
    read_ready_for_query(s);
    v
}

fn setup(s: &mut TcpStream) {
    exec(s, "CREATE SEQUENCE s START 10");
    exec(
        s,
        "CREATE TABLE cd (id BIGINT PRIMARY KEY, n BIGINT DEFAULT nextval('s'))",
    );
}

const COPY_CD: &str = "COPY cd (id) FROM STDIN;";

/// psql 形の autocommit の COPY は `COPY n` を返し、`I` に戻り、行の順に採番する。
#[test]
fn wire_autocommit_copy_numbers_and_returns_to_idle() {
    let (addr, _g) = serve();
    let mut s = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
    setup(&mut s);
    let (m, st) = copy_simple(&mut s, COPY_CD, b"1\n2\n3\n");
    assert_eq!((tag_of(&m).as_deref(), st), (Some("COPY 3"), b'I'));
    assert_eq!(ns(&mut s), vec![10, 11, 12]);
}

/// `CopyFail` と k 行目の不正データは行を残さず採番もしない。明示 Tx では Tx が失敗状態（`E`）になる。
#[test]
fn wire_copy_fail_and_bad_data_leave_nothing() {
    let (addr, _g) = serve();
    let mut s = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
    setup(&mut s);

    send_simple_query(&mut s, COPY_CD);
    let (ty, _) = read_message(&mut s);
    assert_eq!(ty, b'G');
    send_length_prefixed_message(&mut s, b'd', b"1\n2\n");
    send_length_prefixed_message(&mut s, b'f', b"client abort\0");
    let (m, st) = collect_until_ready(&mut s);
    assert_eq!((sqlstate_of(&m).as_deref(), st), (Some("22000"), b'I'));

    let (m, st) = copy_simple(&mut s, COPY_CD, b"1\n2\nx\n");
    assert_eq!((sqlstate_of(&m).as_deref(), st), (Some("22P02"), b'I'));
    assert_eq!(ns(&mut s), Vec::<i64>::new());

    exec(&mut s, "BEGIN;");
    let (m, st) = copy_simple(&mut s, COPY_CD, b"1\nx\n");
    assert_eq!((sqlstate_of(&m).as_deref(), st), (Some("22P02"), b'E'));
    exec(&mut s, "ROLLBACK;");

    let (m, st) = copy_simple(&mut s, COPY_CD, b"7\n");
    assert_eq!((tag_of(&m).as_deref(), st), (Some("COPY 1"), b'I'));
    assert_eq!(ns(&mut s), vec![10]);
}

/// 2 接続（alice・bob）の採番位置は独立している。
#[test]
fn wire_two_tenants_number_independently() {
    let (addr, _g) = serve();
    let mut a = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
    let mut b = authenticate_to_ready_for_query(addr, "bob", "pw-bob");
    setup(&mut a);
    let (m, _) = copy_simple(&mut a, COPY_CD, b"1\n2\n");
    assert_eq!(tag_of(&m).as_deref(), Some("COPY 2"));
    let (m, _) = copy_simple(&mut b, COPY_CD, b"1\n");
    assert_eq!(tag_of(&m).as_deref(), Some("COPY 1"));
    assert_eq!(ns(&mut a), vec![10, 11]);
    assert_eq!(ns(&mut b), vec![10]);
}
