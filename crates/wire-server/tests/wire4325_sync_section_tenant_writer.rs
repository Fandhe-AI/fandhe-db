//! Sync 区間の暗黙 Tx の 3 テナントの越境・非観測のうち、時間に依存する部分の固定
//! （Issue #4325・WIRE-11・SQL-46・RLS-9 のポインタ。親 #3672）。
//!
//! 他テナントの区間が writer を握る間の `55P03`、持続時間の `54000`、切断の後始末を扱う。
//! 書き込みロックの待機・期限・解放の待ちに依存するため束ねない。時間に依存しない部分は
//! `wire_proto/wire11_sync_section_tenant_isolation.rs`。

// 利用者の添字を接続・基準行・表示名の引数にも使うため、添字ループのまま書く。
#![allow(clippy::needless_range_loop)]

#[path = "common/mod.rs"]
mod common;

#[path = "../../engine/src/test_util/temp_db.rs"]
mod temp_db;

use std::io::Write;
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::sql::transaction::TransactionLimits;
use engine::storage::Storage;

use common::*;

const USERS: [(&str, &str, &str); 3] = [
    ("alice", "tenant-a", "correct-horse"),
    ("bob", "tenant-b", "battery-staple"),
    ("carol", "tenant-c", "paper-clip-stand"),
];

#[derive(Clone, Copy, Debug)]
enum Others {
    Empty,
    Few,
    Many,
}

const ALL_OTHERS: [Others; 3] = [Others::Empty, Others::Few, Others::Many];

struct Env {
    addr: SocketAddr,
    _guard: temp_db::CleanupGuard,
}

fn start(max_duration: Duration) -> Env {
    let path = temp_db::unique_db_path("wire4325-section-tenant");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = Arc::new(
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
            .with_write_lock_wait(Duration::from_millis(300))
            .with_transaction_limits(TransactionLimits {
                max_duration,
                ..Default::default()
            }),
    );
    let users = write_user_store_file(&USERS);
    Env {
        addr: spawn_server_with_engine_ddl_users(&users, core, &["alice"]),
        _guard: guard,
    }
}

fn connect(addr: SocketAddr, who: usize) -> TcpStream {
    let (name, _, pass) = USERS[who];
    authenticate_to_ready_for_query(addr, name, pass)
}

fn simple_ok(stream: &mut TcpStream, sql: &str) {
    simple_ok_in(stream, sql, b'I');
}

fn simple_ok_in(stream: &mut TcpStream, sql: &str, status: u8) {
    send_simple_query(stream, sql);
    let (kind, body) = read_message(stream);
    assert_eq!(kind, b'C', "{sql}: {}", String::from_utf8_lossy(&body));
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
}

fn ins(id: u32, op: &str, note: &str) -> String {
    format!("INSERT INTO ti_rows (id, note) VALUES ({id}, '{note}') USING OPERATION_ID '{op}'")
}

/// 表を作り、`observer` の基準行（id 1〜3）と、`observer` 以外のテナントの確定済みの行（状態 `others`）を作る。
fn populate(env: &Env, others: Others, observer: usize) {
    let mut alice = connect(env.addr, 0);
    simple_ok(
        &mut alice,
        "CREATE TABLE ti_rows (id INTEGER PRIMARY KEY, note TEXT)",
    );
    for who in 0..3 {
        let mut s = connect(env.addr, who);
        let tenant = USERS[who].1;
        if who == observer {
            for id in 1..=3u32 {
                simple_ok(
                    &mut s,
                    &ins(id, &format!("base-{id}"), &format!("base-{tenant}-{id}")),
                );
            }
            continue;
        }
        let n = if matches!(others, Others::Empty) {
            0
        } else {
            2
        };
        for id in (10..).take(n) {
            simple_ok(
                &mut s,
                &ins(id, &format!("op-{id}"), &format!("secret-{tenant}-{id}")),
            );
        }
        if matches!(others, Others::Many) {
            let values = (1..=64u32)
                .filter(|id| *id != 10 && *id != 11)
                .map(|id| format!("({id}, 'secret-{tenant}-{id}')"))
                .collect::<Vec<_>>()
                .join(", ");
            simple_ok(
                &mut s,
                &format!(
                    "INSERT INTO ti_rows (id, note) VALUES {values} USING OPERATION_ID 'bulk'"
                ),
            );
        }
    }
}

fn send_stmt(stream: &mut TcpStream, sql: &str) {
    send_length_prefixed_message(stream, b'P', &parse_body("", sql, 0));
    send_length_prefixed_message(stream, b'B', &bind_body("", ""));
    send_length_prefixed_message(stream, b'E', &execute_body("", 0));
}

fn flush(stream: &mut TcpStream) {
    send_length_prefixed_message(stream, b'H', b"");
}

fn sync(stream: &mut TcpStream) {
    send_length_prefixed_message(stream, b'S', b"");
}

fn error_fields(body: &[u8]) -> String {
    let mut parts = Vec::new();
    let mut pos = 0usize;
    while let Some(&tag) = body.get(pos) {
        if tag == 0 {
            break;
        }
        let rest = body.get(pos + 1..).unwrap_or(&[]);
        let end = rest.iter().position(|b| *b == 0).unwrap_or(rest.len());
        let text = String::from_utf8_lossy(rest.get(..end).unwrap_or(&[])).into_owned();
        parts.push(format!("{}={text}", tag as char));
        pos += 1 + end + 1;
    }
    format!("E[{}]", parts.join(","))
}

fn render(kind: u8, body: &[u8]) -> String {
    match kind {
        b'E' => error_fields(body),
        b'C' => format!("C={}", String::from_utf8_lossy(body).trim_end_matches('\0')),
        b'Z' => format!("Z={}", body.last().map(|b| *b as char).unwrap_or('?')),
        other => (other as char).to_string(),
    }
}

fn read_until_ready(stream: &mut TcpStream) -> Vec<String> {
    let mut out = Vec::new();
    loop {
        let (kind, body) = read_message(stream);
        out.push(render(kind, &body));
        if kind == b'Z' {
            return out;
        }
    }
}

fn expect_kinds(stream: &mut TcpStream, kinds: &[u8]) {
    for want in kinds {
        let (kind, body) = read_message(stream);
        assert_eq!(
            kind as char,
            *want as char,
            "{}",
            String::from_utf8_lossy(&body)
        );
    }
}

fn decode_row(body: &[u8]) -> String {
    let mut cells = Vec::new();
    let mut pos = 2usize;
    while pos < body.len() {
        let len = body
            .get(pos..pos + 4)
            .and_then(|b| <[u8; 4]>::try_from(b).ok())
            .map(i32::from_be_bytes)
            .unwrap_or(-1);
        pos += 4;
        let Ok(len) = usize::try_from(len) else {
            cells.push("NULL".to_string());
            continue;
        };
        cells.push(String::from_utf8_lossy(body.get(pos..pos + len).unwrap_or(&[])).into_owned());
        pos += len;
    }
    cells.join("|")
}

fn rows(stream: &mut TcpStream) -> Vec<String> {
    send_simple_query(stream, "SELECT id, note FROM ti_rows ORDER BY id");
    let _ = read_row_description(stream);
    let mut out = Vec::new();
    loop {
        let (kind, body) = read_message(stream);
        match kind {
            b'D' => out.push(decode_row(&body)),
            b'C' => {}
            b'Z' => return out,
            other => panic!("unexpected message {}", other as char),
        }
    }
}

fn base_rows(observer: usize) -> Vec<String> {
    let t = USERS[observer].1;
    (1..=3).map(|id| format!("{id}|base-{t}-{id}")).collect()
}

/// 他テナントのユーザー名・テナント ID・`secret-` が観測した文字列に無いことを確かめる。
fn assert_no_leak(label: &str, own: &[usize], observed: &[String]) {
    let all = observed.join("\n");
    assert!(!all.contains("secret-"), "{label}: leaked secret in {all}");
    for (who, (name, tenant, _)) in USERS.iter().enumerate() {
        if !own.contains(&who) {
            assert!(
                !all.contains(name) && !all.contains(tenant),
                "{label}: leaked {name}/{tenant} in {all}"
            );
        }
    }
}

/// `who` の書き込みが期限内に成功するまで繰り返し、成功時の応答列を返す（`55P03` は未解放のしるし）。
fn write_until_success(stream: &mut TcpStream, sql: &str, within: Duration) -> Vec<String> {
    let deadline = Instant::now() + within;
    loop {
        send_simple_query(stream, sql);
        let got = read_until_ready(stream);
        if got.first().is_some_and(|m| m.starts_with("C=")) {
            return got;
        }
        assert!(
            Instant::now() < deadline,
            "writer was not released: {got:?}"
        );
    }
}

enum Holder {
    Explicit,
    Section,
}

/// holder が writer を握った状態にする。区間は書き込みの Execute と Flush まで（Sync は送らない）。
fn hold(stream: &mut TcpStream, kind: &Holder, id: u32) {
    let sql = ins(id, &format!("held-{id}"), &format!("held-{id}"));
    match kind {
        Holder::Explicit => {
            simple_ok_in(stream, "BEGIN", b'T');
            simple_ok_in(stream, &sql, b'T');
        }
        Holder::Section => {
            send_stmt(stream, &sql);
            flush(stream);
            expect_kinds(stream, b"12C");
        }
    }
}

/// holder の解放（区間は Sync、明示 Tx は COMMIT）の応答列。
fn release(stream: &mut TcpStream, kind: &Holder) -> Vec<String> {
    match kind {
        Holder::Explicit => {
            send_simple_query(stream, "COMMIT");
            read_until_ready(stream)
        }
        Holder::Section => {
            sync(stream);
            read_until_ready(stream)
        }
    }
}

/// waiter の 3 つの形（自動コミットの簡易クエリ・`FOR UPDATE NOWAIT`・自分の区間の書き込み）の応答列。
fn waiter_responses(w: &mut TcpStream) -> (Vec<String>, Vec<String>, Vec<String>) {
    let started = Instant::now();
    send_simple_query(w, &ins(30, "w-30", "waiter-30"));
    let w1 = read_until_ready(w);
    let waited = started.elapsed();
    assert!(
        waited >= Duration::from_millis(300) && waited < Duration::from_secs(5),
        "{waited:?}"
    );

    send_simple_query(w, "SELECT id FROM ti_rows WHERE id = 1 FOR UPDATE NOWAIT");
    let w2 = read_until_ready(w);

    send_stmt(w, &ins(31, "w-31", "waiter-31"));
    sync(w);
    let w3 = read_until_ready(w);
    (w1, w2, w3)
}

/// 他テナントの区間が writer を握る間の `55P03` は、明示 Tx が握るときと同じ応答列で、
/// holder のテナント・行の量・holder の種類に依存せず、holder の情報を含まない。
#[test]
fn write_lock_conflict_response_is_independent_of_holder() {
    let reference = {
        let env = start(Duration::from_secs(20));
        populate(&env, Others::Empty, 1);
        let mut h = connect(env.addr, 0);
        let mut w = connect(env.addr, 1);
        hold(&mut h, &Holder::Explicit, 200);
        let r = waiter_responses(&mut w);
        release(&mut h, &Holder::Explicit);
        r
    };
    const BUSY: &str =
        "E[S=ERROR,C=55P03,M=write lock not available: timed out waiting for writer]";
    assert_eq!(reference.0, [BUSY, "Z=I"]);
    assert_eq!(reference.1, [BUSY, "Z=I"]);
    assert_eq!(reference.2, ["1", "2", BUSY, "Z=I"]);

    for (kind, holder_user) in [
        (Holder::Explicit, 0),
        (Holder::Section, 0),
        (Holder::Section, 1),
        (Holder::Section, 2),
    ] {
        for others in ALL_OTHERS {
            for waiter in (0..3).filter(|w| *w != holder_user) {
                let label = format!(
                    "holder={} waiter={} others={others:?}",
                    USERS[holder_user].0, USERS[waiter].0
                );
                let env = start(Duration::from_secs(20));
                populate(&env, others, waiter);
                let mut h = connect(env.addr, holder_user);
                let mut w = connect(env.addr, waiter);
                hold(&mut h, &kind, 200);

                let got = waiter_responses(&mut w);
                assert_eq!(got, reference, "{label}");
                let observed: Vec<String> = [&got.0, &got.1, &got.2]
                    .into_iter()
                    .flatten()
                    .cloned()
                    .collect();
                assert_no_leak(&label, &[waiter], &observed);
                assert!(
                    !observed.join("\n").contains("held-"),
                    "{label}: holder's row leaked"
                );

                let released = release(&mut h, &kind);
                let expected: &[&str] = match kind {
                    Holder::Explicit => &["C=COMMIT", "Z=I"],
                    Holder::Section => &["Z=I"],
                };
                assert_eq!(released, expected, "{label}: holder saw the contention");
                let retry = write_until_success(
                    &mut w,
                    &ins(30, "w-30r", "waiter-30"),
                    Duration::from_secs(5),
                );
                assert_eq!(retry, ["C=INSERT 0 1", "Z=I"], "{label}");
            }
        }
    }
}

/// 持続時間の超過後の Sync の応答は、他テナントの行の量に依存せず、区間の行は残らず writer が解放される。
#[test]
fn duration_limit_response_is_identical_across_other_tenant_states() {
    for observer in 0..3 {
        for others in ALL_OTHERS {
            let label = format!("observer={} others={others:?}", USERS[observer].0);
            let env = start(Duration::from_millis(500));
            populate(&env, others, observer);
            let peer = (observer + 1) % 3;
            let third = (observer + 2) % 3;
            let mut peer_conn = connect(env.addr, peer);
            let mut third_conn = connect(env.addr, third);
            let third_before = rows(&mut third_conn);

            let mut obs = connect(env.addr, observer);
            hold(&mut obs, &Holder::Section, 20);
            std::thread::sleep(Duration::from_millis(1000));
            sync(&mut obs);
            let got = read_until_ready(&mut obs);
            assert_eq!(
                got,
                [
                    "E[S=ERROR,C=54000,M=payload too large: transaction exceeded duration or statement limit]",
                    "Z=I",
                ],
                "{label}"
            );
            assert_no_leak(&label, &[observer], &got);

            let done = write_until_success(
                &mut peer_conn,
                &ins(90, "peer-90", "peer-new"),
                Duration::from_secs(5),
            );
            assert_eq!(done, ["C=INSERT 0 1", "Z=I"], "{label}");
            assert_eq!(rows(&mut obs), base_rows(observer), "{label}");
            assert_eq!(rows(&mut third_conn), third_before, "{label}");
        }
    }
}

/// 切断（ソケットの close・Sync なしの Terminate）は区間を巻き戻し、他テナントの次の書き込みは
/// 期限内に通り、観測者の行は基準行だけで、他テナントの行は変わらない。
#[test]
fn disconnect_rolls_back_section_identically_across_other_tenant_states() {
    for observer in 0..3 {
        for others in ALL_OTHERS {
            for terminate in [false, true] {
                let label = format!(
                    "observer={} others={others:?} terminate={terminate}",
                    USERS[observer].0
                );
                let env = start(Duration::from_secs(20));
                populate(&env, others, observer);
                let peer = (observer + 1) % 3;
                let third = (observer + 2) % 3;
                let mut peer_conn = connect(env.addr, peer);
                let mut third_conn = connect(env.addr, third);
                let peer_before = rows(&mut peer_conn);
                let third_before = rows(&mut third_conn);

                let mut obs = connect(env.addr, observer);
                hold(&mut obs, &Holder::Section, 20);
                if terminate {
                    send_length_prefixed_message(&mut obs, b'X', b"");
                    obs.flush().expect("flush");
                }
                drop(obs);

                let done = write_until_success(
                    &mut peer_conn,
                    &ins(90, "peer-90", "peer-new"),
                    Duration::from_secs(5),
                );
                assert_eq!(done, ["C=INSERT 0 1", "Z=I"], "{label}");

                let mut fresh = connect(env.addr, observer);
                let seen = rows(&mut fresh);
                assert_eq!(seen, base_rows(observer), "{label}");
                assert_no_leak(&label, &[observer], &seen);
                let mut peer_expected = peer_before.clone();
                peer_expected.push("90|peer-new".to_string());
                assert_eq!(rows(&mut peer_conn), peer_expected, "{label}");
                assert_eq!(rows(&mut third_conn), third_before, "{label}");
            }
        }
    }
}
