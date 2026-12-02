//! 同じ Tx で RESTART した SEQUENCE の採番を、トリガ・COPY・拡張クエリの入口から wire 越しに固定する E2E
//! （SQL-80・SQL-31・TABLE-24・WIRE-17・WIRE-19 のポインタ、Issue #3742）。結果の確定オラクルは engine の
//! `crates/engine/tests/sql_t40_up/sql3742_txn_restart_numbering_entries.rs`（in-process。設計記録は
//! `docs/design/explicit-transaction.md`「#3742 の実装記録」）。
//!
//! 見るのは wire 層の責務（psql 形の文末 `;`・`ReadyForQuery` の状態・`CopyFail`・COPY データの不正・切断・2 接続）で、
//! 採番値の意味論は engine の結合テストが持つ。サーバーはポート 0・一意な一時 DB で、sleep は使わない。
//! `57014` の決定的な注入は thread-local のプローブで時間依存になるため engine だけで固定し、ここでは固定しない。

use crate::common;
use crate::temp_db;

use std::net::TcpStream;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

fn serve() -> (std::net::SocketAddr, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("wire-sql3742");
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

fn connect(addr: std::net::SocketAddr, user: &str, pw: &str) -> TcpStream {
    authenticate_to_ready_for_query(addr, user, pw)
}

fn exec(s: &mut TcpStream, sql: &str) -> String {
    send_simple_query(s, sql);
    let tag = read_command_complete(s);
    read_ready_for_query(s);
    tag
}

/// 1 文を送り、`ReadyForQuery` までの全メッセージ（種別・本体）と最後の状態バイトを返す。
fn run(s: &mut TcpStream, sql: &str) -> (Vec<(u8, Vec<u8>)>, u8) {
    send_simple_query(s, sql);
    collect_until_ready(s)
}

fn collect_until_ready(s: &mut TcpStream) -> (Vec<(u8, Vec<u8>)>, u8) {
    let mut out = Vec::new();
    loop {
        let (kind, body) = read_message(s);
        if kind == b'Z' {
            let status = *body.last().expect("status byte");
            return (out, status);
        }
        out.push((kind, body));
    }
}

fn has_error(msgs: &[(u8, Vec<u8>)], sqlstate: &str) -> bool {
    let needle = format!("C{sqlstate}\0");
    msgs.iter()
        .any(|(k, b)| *k == b'E' && String::from_utf8_lossy(b).contains(&needle))
}

/// 最初の `ErrorResponse` の SQLSTATE（`C`）と文言（`M`）。無ければ `None`。
fn error_of(msgs: &[(u8, Vec<u8>)]) -> Option<(String, String)> {
    let (_, body) = msgs.iter().find(|(k, _)| *k == b'E')?;
    let mut code = String::new();
    let mut text = String::new();
    for field in body.split(|b| *b == 0) {
        match field.split_first() {
            Some((b'C', v)) => code = String::from_utf8_lossy(v).into_owned(),
            Some((b'M', v)) => text = String::from_utf8_lossy(v).into_owned(),
            _ => {}
        }
    }
    Some((code, text))
}

fn tag_of(msgs: &[(u8, Vec<u8>)]) -> Option<String> {
    msgs.iter()
        .find(|(k, _)| *k == b'C')
        .map(|(_, b)| String::from_utf8_lossy(b.strip_suffix(&[0]).unwrap_or(b)).to_string())
}

static NEXT_ID: AtomicI64 = AtomicI64::new(900_000);

/// `nextval('s')` を 1 回払い出した値（`probe` 表への INSERT ... RETURNING で観測する）。
fn next_val(s: &mut TcpStream) -> i64 {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    send_simple_query(
        s,
        &format!(
            "INSERT INTO probe (id, n) VALUES ({id}, nextval('s')) RETURNING n USING OPERATION_ID 'w-{id}'"
        ),
    );
    let _ = read_row_description(s);
    let row = read_data_row(s);
    let n = row
        .first()
        .and_then(|v| v.as_deref())
        .and_then(|v| v.parse::<i64>().ok())
        .expect("n");
    let _ = read_command_complete(s);
    read_ready_for_query(s);
    n
}

/// `audit` の `n` を昇順で返す。
fn audit_ns(s: &mut TcpStream) -> Vec<i64> {
    send_simple_query(s, "SELECT n FROM audit");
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
    v.sort_unstable();
    v
}

/// SEQUENCE `s`（`START 10`、3 回払い出して現在値 12）・`probe`・`audit`・SCHEMA `app` の `app.tt`（`audit` へ
/// 採番つきで書く BEFORE ROW トリガ付き）・`DEFAULT nextval` の列を持つ `cd` を作る。
fn setup(s: &mut TcpStream) {
    exec(s, "CREATE TABLE probe (id BIGINT PRIMARY KEY, n BIGINT)");
    exec(s, "CREATE SEQUENCE s START 10");
    for _ in 0..3 {
        next_val(s);
    }
    exec(s, "CREATE TABLE audit (id BIGINT PRIMARY KEY, n BIGINT)");
    exec(
        s,
        "CREATE TABLE cd (id BIGINT PRIMARY KEY, n BIGINT DEFAULT nextval('s'))",
    );
    exec(s, "CREATE SCHEMA app");
    exec(s, "CREATE TABLE app.tt (id BIGINT PRIMARY KEY, body TEXT)");
    exec(
        s,
        "CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN INSERT INTO audit (id, n) VALUES (NEW.id, nextval('s')); RETURN NEW; END $$",
    );
    exec(
        s,
        "CREATE TRIGGER trg BEFORE INSERT ON app.tt FOR EACH ROW EXECUTE FUNCTION trg()",
    );
}

/// CopyInResponse を受け取り、CopyData と CopyDone を送る。
fn copy_in_send(s: &mut TcpStream, payload: &[u8]) {
    let (ty, body) = read_message(s);
    assert_eq!(
        ty,
        b'G',
        "expected CopyInResponse, got {}: {:?}",
        ty as char,
        String::from_utf8_lossy(&body)
    );
    send_length_prefixed_message(s, b'd', payload);
    send_length_prefixed_message(s, b'c', b"");
}

/// 簡易クエリで COPY を送りデータを流す。`ReadyForQuery` までの全メッセージと状態バイトを返す。
fn copy_simple(s: &mut TcpStream, sql: &str, payload: &[u8]) -> (Vec<(u8, Vec<u8>)>, u8) {
    send_simple_query(s, sql);
    copy_in_send(s, payload);
    collect_until_ready(s)
}

const COPY_TT: &str = "COPY app.tt (id, body) FROM STDIN;";

/// psql 形（文末 `;`）の `BEGIN;` → `ALTER SEQUENCE s RESTART;` → `COPY ... FROM STDIN;` → `COMMIT;` は、タグと
/// `ReadyForQuery` の状態（Tx 中は `T`・終了後は `I`）が正しく、トリガ本体が RESTART 後の位置（10・11）から採番する。
#[test]
fn wire_psql_shape_copy_after_restart_numbers_from_the_start() {
    let (addr, _g) = serve();
    let mut s = connect(addr, "alice", "pw-alice");
    setup(&mut s);
    let (m, st) = run(&mut s, "BEGIN;");
    assert_eq!((tag_of(&m).as_deref(), st), (Some("BEGIN"), b'T'));
    let (m, st) = run(&mut s, "ALTER SEQUENCE s RESTART;");
    assert_eq!((tag_of(&m).as_deref(), st), (Some("ALTER SEQUENCE"), b'T'));
    let (m, st) = copy_simple(&mut s, COPY_TT, b"1\tx\n2\tx\n");
    assert_eq!((tag_of(&m).as_deref(), st), (Some("COPY 2"), b'T'));
    assert_eq!(audit_ns(&mut s), vec![10, 11]);
    let (m, st) = run(&mut s, "COMMIT;");
    assert_eq!((tag_of(&m).as_deref(), st), (Some("COMMIT"), b'I'));
    assert_eq!(audit_ns(&mut s), vec![10, 11]);
    assert_eq!(next_val(&mut s), 12);
}

/// `CopyFail`・COPY データの不正・`DEFAULT nextval` の列の省略（`0A000`）は、Tx を失敗状態（`E`）にし、`COMMIT` は何も
/// 確定せず `25P02` で、ROLLBACK の後の共有の現在値は不変（次は 13）。`DEFAULT nextval` の列の省略は autocommit でも `0A000`
/// の機能未対応で、受理は #3762。
// tracked: #3762
#[test]
fn wire_failed_copy_after_restart_aborts_the_txn_and_keeps_the_position() {
    let (addr, _g) = serve();
    let mut s = connect(addr, "alice", "pw-alice");
    setup(&mut s);

    // CopyFail
    exec(&mut s, "BEGIN;");
    exec(&mut s, "ALTER SEQUENCE s RESTART;");
    send_simple_query(&mut s, COPY_TT);
    let (ty, _) = read_message(&mut s);
    assert_eq!(ty, b'G');
    send_length_prefixed_message(&mut s, b'f', b"client abort\0");
    let (m, st) = collect_until_ready(&mut s);
    assert_eq!(
        error_of(&m),
        Some((
            "22000".to_string(),
            "COPY failed on the client side".to_string()
        )),
        "{m:?}"
    );
    assert_eq!(st, b'E');
    // COMMIT は何も確定せず 25P02 で失敗し、Tx は失敗状態のまま ROLLBACK だけが受理される。
    let (m, st) = run(&mut s, "COMMIT;");
    assert!(has_error(&m, "25P02"), "{m:?}");
    assert_eq!(st, b'E');
    exec(&mut s, "ROLLBACK;");
    assert_eq!(next_val(&mut s), 13);

    // COPY データの不正（id が整数でない）
    exec(&mut s, "BEGIN;");
    exec(&mut s, "ALTER SEQUENCE s RESTART;");
    let (m, st) = copy_simple(&mut s, COPY_TT, b"x\tx\n");
    assert_eq!(
        error_of(&m),
        Some((
            "22P02".to_string(),
            "invalid text representation: invalid input syntax for integer column \"id\""
                .to_string()
        )),
        "{m:?}"
    );
    assert_eq!(st, b'E');
    exec(&mut s, "ROLLBACK;");
    assert_eq!(audit_ns(&mut s), Vec::<i64>::new());
    assert_eq!(next_val(&mut s), 14);

    // DEFAULT nextval の列の省略（0A000）
    exec(&mut s, "BEGIN;");
    exec(&mut s, "ALTER SEQUENCE s RESTART;");
    let (m, st) = copy_simple(&mut s, "COPY cd (id) FROM STDIN;", b"1\n");
    assert_eq!(
        error_of(&m),
        Some((
            "0A000".to_string(),
            "feature not supported: nextval and currval are not supported in this context"
                .to_string()
        )),
        "{m:?}"
    );
    assert_eq!(st, b'E');
    exec(&mut s, "ROLLBACK;");
    assert_eq!(next_val(&mut s), 15);
}

/// RESTART と COPY を積んだ接続が COMMIT 前に切断されても、残骸は残らず採番は不変（別接続の DDL を同期点にする）。
#[test]
fn wire_disconnect_mid_txn_after_restart_leaves_no_trace() {
    let (addr, _g) = serve();
    let mut a = connect(addr, "alice", "pw-alice");
    setup(&mut a);
    exec(&mut a, "BEGIN;");
    exec(&mut a, "ALTER SEQUENCE s RESTART;");
    let (m, _) = copy_simple(&mut a, COPY_TT, b"1\tx\n");
    assert_eq!(tag_of(&m).as_deref(), Some("COPY 1"));
    drop(a);
    // 切断した接続の Tx が終わるまで書き込みは待たされる。別接続の DDL が通れば Tx は破棄済み。
    let mut b = connect(addr, "alice", "pw-alice");
    exec(&mut b, "CREATE TABLE sync_point (id BIGINT PRIMARY KEY)");
    assert_eq!(audit_ns(&mut b), Vec::<i64>::new());
    assert_eq!(next_val(&mut b), 13);
}

/// 2 接続: alice の Tx の未コミットの行は、同じテナントの 2 本目の接続にも bob にも見えず、COMMIT の後にだけ alice に見える。
#[test]
fn wire_uncommitted_rows_are_invisible_to_other_connections() {
    let (addr, _g) = serve();
    let mut a = connect(addr, "alice", "pw-alice");
    setup(&mut a);
    let mut a2 = connect(addr, "alice", "pw-alice");
    let mut b = connect(addr, "bob", "pw-bob");
    exec(&mut a, "BEGIN;");
    exec(&mut a, "ALTER SEQUENCE s RESTART;");
    let (m, _) = copy_simple(&mut a, COPY_TT, b"1\tx\n2\tx\n");
    assert_eq!(tag_of(&m).as_deref(), Some("COPY 2"));
    assert_eq!(audit_ns(&mut a), vec![10, 11]);
    assert_eq!(audit_ns(&mut a2), Vec::<i64>::new());
    assert_eq!(audit_ns(&mut b), Vec::<i64>::new());
    exec(&mut a, "COMMIT;");
    assert_eq!(audit_ns(&mut a2), vec![10, 11]);
    assert_eq!(audit_ns(&mut b), Vec::<i64>::new());
}

/// 拡張クエリ（Parse/Bind/Execute/Sync）の `INSERT`（トリガ発火）は RESTART を積んだ Tx でも採番し、`DO` は
/// 固定文言の `0A000`（受け皿は #3533）。拒否後の Tx は失敗状態（`E`）で、ROLLBACK の後の共有の現在値は不変（次は 13）。
// intentional: docs/design/explicit-transaction.md
#[test]
fn wire_extended_insert_numbers_and_do_stays_rejected_after_restart() {
    let (addr, _g) = serve();
    let mut s = connect(addr, "alice", "pw-alice");
    setup(&mut s);
    exec(&mut s, "BEGIN;");
    exec(&mut s, "ALTER SEQUENCE s RESTART;");

    let ext = |s: &mut TcpStream, name: &str, sql: &str| {
        send_length_prefixed_message(s, b'P', &parse_body(name, sql, 0));
        send_length_prefixed_message(s, b'B', &bind_body(name, name));
        send_length_prefixed_message(s, b'E', &execute_body(name, 0));
        send_length_prefixed_message(s, b'S', &[]);
        collect_until_ready(s)
    };

    let (m, st) = ext(
        &mut s,
        "i1",
        "INSERT INTO app.tt (id, body) VALUES (1, 'x')",
    );
    assert_eq!((tag_of(&m).as_deref(), st), (Some("INSERT 0 1"), b'T'));
    assert_eq!(audit_ns(&mut s), vec![10]);

    let (m, st) = ext(
        &mut s,
        "d1",
        "DO $$ BEGIN INSERT INTO probe (id, n) VALUES (1, nextval('s')); END $$",
    );
    assert!(has_error(&m, "0A000"), "{m:?}");
    assert_eq!(st, b'E');
    exec(&mut s, "ROLLBACK;");
    assert_eq!(audit_ns(&mut s), Vec::<i64>::new());
    assert_eq!(next_val(&mut s), 13);
}
