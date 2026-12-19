//! Sync 区間の暗黙 Tx の 3 テナントの越境・非観測の固定（WIRE-11・SQL-31・SQL-46・RLS-9 のポインタ、
//! Issue #4325、親 #3672）。時間に依存する `55P03`・持続時間・切断は `tests/wire4325_*` に分ける。
//!
//! 観測者（alice・bob・carol の各 1 人）の区間の応答列全体を、他の 2 テナントの確定済みの行が
//! 無い・少ない・多い状態のすべてで絶対値と比べる。区間の後は他テナントの行が変わらず、
//! 観測者には自分の行だけが見える。

#![allow(clippy::needless_range_loop)]

use crate::common;
use crate::temp_db;

use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;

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

fn start(limits: TransactionLimits) -> Env {
    let path = temp_db::unique_db_path("wire11-sync-section-tenant");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = Arc::new(
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
            .with_transaction_limits(limits),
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
    send_simple_query(stream, sql);
    let (kind, body) = read_message(stream);
    assert_eq!(kind, b'C', "{sql}: {}", String::from_utf8_lossy(&body));
    assert_eq!(read_ready_for_query_status(stream), b'I', "{sql}");
}

fn ins(id: u32, op: &str, note: &str) -> String {
    format!("INSERT INTO ti_rows (id, note) VALUES ({id}, '{note}') USING OPERATION_ID '{op}'")
}

/// 他テナントの確定済みの行を作る。note は `secret-<テナント>-<id>`、op は観測者の区間と同じ文字列。
fn seed_others(env: &Env, observer: usize, others: Others) {
    for who in (0..3).filter(|w| *w != observer) {
        let mut s = connect(env.addr, who);
        let tenant = USERS[who].1;
        let n = match others {
            Others::Empty => 0,
            Others::Few | Others::Many => 2,
        };
        for k in 0..n {
            let id = 10 + k;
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

fn seed_observer(env: &Env, observer: usize) {
    let mut s = connect(env.addr, observer);
    let tenant = USERS[observer].1;
    for id in 1..=3u32 {
        simple_ok(
            &mut s,
            &ins(id, &format!("base-{id}"), &format!("base-{tenant}-{id}")),
        );
    }
}

/// 無名の文とポータルで Parse／Bind／Execute を送る。
fn send_stmt(stream: &mut TcpStream, sql: &str) {
    send_length_prefixed_message(stream, b'P', &parse_body("", sql, 0));
    send_length_prefixed_message(stream, b'B', &bind_body("", ""));
    send_length_prefixed_message(stream, b'E', &execute_body("", 0));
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

/// ReadyForQuery まで、すべてのメッセージを種類と本文のまま描画して集める。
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

fn run_section(stream: &mut TcpStream, sqls: &[String]) -> Vec<String> {
    for sql in sqls {
        send_stmt(stream, sql);
    }
    sync(stream);
    read_until_ready(stream)
}

/// `SELECT id, note FROM ti_rows ORDER BY id` の DataRow を `id|note` で返す（簡易クエリ）。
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
        let cell = body.get(pos..pos + len).unwrap_or(&[]);
        cells.push(String::from_utf8_lossy(cell).into_owned());
        pos += len;
    }
    cells.join("|")
}

fn base_rows(observer: usize) -> Vec<String> {
    let t = USERS[observer].1;
    (1..=3).map(|id| format!("{id}|base-{t}-{id}")).collect()
}

/// 観測した文字列に、他テナントのユーザー名・テナント ID・`secret-` が含まれないことを確かめる。
fn assert_no_leak(label: &str, observer: usize, observed: &[String]) {
    let all = observed.join("\n");
    assert!(!all.contains("secret-"), "{label}: leaked secret in {all}");
    for (who, (name, tenant, _)) in USERS.iter().enumerate() {
        if who != observer {
            assert!(
                !all.contains(name) && !all.contains(tenant),
                "{label}: leaked {name}/{tenant} in {all}"
            );
        }
    }
}

/// 区間を全 (観測者 × 他テナントの状態) で流し、応答列が `expected` と完全一致し、
/// 区間の後に他テナントの行が変わらず観測者の行が基準行だけであることを確かめる。
fn check_matrix(limits: TransactionLimits, section: &[String], expected: &[&str]) {
    check_matrix_with(limits, section, expected, |_, _| {});
}

/// `check_matrix` に、区間の途中ではなく区間の後の追加検査（観測者の接続）を足す版。
fn check_matrix_with(
    limits: TransactionLimits,
    section: &[String],
    expected: &[&str],
    after_hook: impl Fn(usize, &mut TcpStream),
) {
    for observer in 0..3 {
        for others in ALL_OTHERS {
            let label = format!("observer={} others={others:?}", USERS[observer].0);
            let env = start(limits);
            let mut alice = connect(env.addr, 0);
            simple_ok(
                &mut alice,
                "CREATE TABLE ti_rows (id INTEGER PRIMARY KEY, note TEXT)",
            );
            seed_observer(&env, observer);
            seed_others(&env, observer, others);

            let mut peers: Vec<(usize, TcpStream)> = (0..3)
                .filter(|w| *w != observer)
                .map(|w| (w, connect(env.addr, w)))
                .collect();
            let before: Vec<Vec<String>> = peers.iter_mut().map(|(_, s)| rows(s)).collect();

            let mut obs = connect(env.addr, observer);
            let got = run_section(&mut obs, section);
            after_hook(observer, &mut obs);
            assert_eq!(got, expected, "{label}");
            assert_no_leak(&label, observer, &got);

            assert_eq!(
                rows(&mut obs),
                base_rows(observer),
                "{label}: observer rows"
            );
            let after: Vec<Vec<String>> = peers.iter_mut().map(|(_, s)| rows(s)).collect();
            assert_eq!(before, after, "{label}: other tenants' rows changed");
            let mut fresh = connect(env.addr, observer);
            assert_eq!(rows(&mut fresh), base_rows(observer), "{label}: fresh conn");
            assert_no_leak(&label, observer, &rows(&mut obs));
        }
    }
}

fn mine(id: u32, suffix: &str) -> String {
    ins(id, &format!("op-{id}{suffix}"), &format!("mine-{id}"))
}

const OK_STMT: [&str; 3] = ["1", "2", "C=INSERT 0 1"];

fn ok_stmts(n: usize) -> Vec<&'static str> {
    (0..n).flat_map(|_| OK_STMT).collect()
}

/// 区間の途中の 0 除算で全体が rollback され、応答は他テナントの行の量に依存しない。
#[test]
fn section_failure_division_by_zero_is_identical_across_other_tenant_states() {
    let mut expected = ok_stmts(1);
    expected.extend(["1", "2", "E[S=ERROR,C=22012,M=division by zero: /]", "Z=I"]);
    check_matrix(
        TransactionLimits::default(),
        &[mine(10, ""), "SELECT 1/0".to_string()],
        &expected,
    );
}

/// 自分の行での一意違反の `23505` は、他テナントに同じ id があっても文言が変わらない。
#[test]
fn section_failure_unique_violation_is_identical_across_other_tenant_states() {
    let mut expected = ok_stmts(1);
    expected.extend([
        "1",
        "2",
        "E[S=ERROR,C=23505,M=unique constraint violation]",
        "Z=I",
    ]);
    check_matrix(
        TransactionLimits::default(),
        &[mine(10, ""), mine(10, "b")],
        &expected,
    );
}

/// Parse の失敗（構文エラー）は区間全体を巻き戻す。
#[test]
// intentional: docs/design/wire-extended-query-bind-execute-sync.md
fn section_failure_parse_error_is_identical_across_other_tenant_states() {
    let mut expected = ok_stmts(1);
    expected.extend([
        "E[S=ERROR,C=42601,M=unsupported SQL syntax: expected literal value, got None]",
        "Z=I",
    ]);
    check_matrix(
        TransactionLimits::default(),
        &[mine(10, ""), "INSERT INTO ti_rows VALUES (".to_string()],
        &expected,
    );
}

/// UPDATE／DELETE の件数は観測者自身の行だけを数え、区間の最後の `ROLLBACK` で基準行が残る。
#[test]
fn section_update_delete_counts_only_own_rows_then_rollback() {
    check_matrix(
        TransactionLimits::default(),
        &[
            "UPDATE ti_rows SET note = 'z' WHERE id = 10".to_string(),
            "DELETE FROM ti_rows WHERE id = 11".to_string(),
            "DELETE FROM ti_rows".to_string(),
            "ROLLBACK".to_string(),
        ],
        &[
            "1",
            "2",
            "C=UPDATE 0",
            "1",
            "2",
            "C=DELETE 0",
            "1",
            "2",
            "C=DELETE 3",
            "1",
            "2",
            "C=ROLLBACK",
            "Z=I",
        ],
    );
}

/// 区間内の `ROLLBACK` の応答は他テナントの行の量に依存しない。
#[test]
fn section_rollback_statement_is_identical_across_other_tenant_states() {
    let mut expected = ok_stmts(1);
    expected.extend(["1", "2", "C=ROLLBACK", "Z=I"]);
    check_matrix(
        TransactionLimits::default(),
        &[mine(10, ""), "ROLLBACK".to_string()],
        &expected,
    );
}

/// 文数の上限（`54000`）の応答は他テナントの行の量に依存しない。
#[test]
fn section_statement_limit_54000_is_identical_across_other_tenant_states() {
    let limits = TransactionLimits {
        max_statements: 3,
        ..Default::default()
    };
    let mut expected = ok_stmts(3);
    expected.extend([
        "1",
        "2",
        "E[S=ERROR,C=54000,M=payload too large: transaction exceeded duration or statement limit]",
        "Z=I",
    ]);
    let section: Vec<String> = (10..14).map(|id| mine(id, "")).collect();
    check_matrix(limits, &section, &expected);
}

/// 失敗した同じ接続で続けて読み取りの区間を流しても、観測者には自分の行だけが見える（fail-closed）。
/// 区間の途中（Flush の後・Sync の前）に他テナントが読んでも、観測者の未確定の行は見えない。
#[test]
fn section_rollback_keeps_other_tenants_rows_and_visibility() {
    for observer in 0..3 {
        for others in ALL_OTHERS {
            let label = format!("observer={} others={others:?}", USERS[observer].0);
            let env = start(TransactionLimits::default());
            let mut alice = connect(env.addr, 0);
            simple_ok(
                &mut alice,
                "CREATE TABLE ti_rows (id INTEGER PRIMARY KEY, note TEXT)",
            );
            seed_observer(&env, observer);
            seed_others(&env, observer, others);
            let mut peers: Vec<TcpStream> = (0..3)
                .filter(|w| *w != observer)
                .map(|w| connect(env.addr, w))
                .collect();
            let before: Vec<Vec<String>> = peers.iter_mut().map(rows).collect();

            let mut obs = connect(env.addr, observer);
            send_stmt(&mut obs, &mine(10, ""));
            send_length_prefixed_message(&mut obs, b'H', b"");
            for want in *b"12C" {
                let (kind, body) = read_message(&mut obs);
                assert_eq!(kind, want, "{label}: {}", String::from_utf8_lossy(&body));
            }
            let during: Vec<Vec<String>> = peers.iter_mut().map(rows).collect();
            assert_eq!(before, during, "{label}: uncommitted row visible to peers");

            send_stmt(&mut obs, "SELECT 1/0");
            sync(&mut obs);
            let got = read_until_ready(&mut obs);
            assert_eq!(got.last().map(String::as_str), Some("Z=I"), "{label}");
            assert_no_leak(&label, observer, &got);

            let read = run_section(
                &mut obs,
                &["SELECT id, note FROM ti_rows ORDER BY id".to_string()],
            );
            assert_no_leak(&label, observer, &read);
            let data_rows = read.iter().filter(|m| m.as_str() == "D").count();
            assert_eq!(data_rows, 3, "{label}: {read:?}");
            let after: Vec<Vec<String>> = peers.iter_mut().map(rows).collect();
            assert_eq!(before, after, "{label}");
        }
    }
}
