//! DDL を積んだ明示トランザクションで発火する INSERT トリガを、wire 越しの `COPY FROM STDIN`・複数文メッセージ・
//! 接続断・別接続から固定する（SQL-80・TABLE-45・WIRE-17・WIRE-20 のポインタ、Issue #3739。親 #3692。
//! 設計記録: `docs/design/explicit-transaction.md`「#3739 の実装記録」）。
//!
//! engine 側の `sql3739_txn_insert_trigger_entries`（in-process）が確定済みオラクルで、本ファイルは同じ観測を生バイトの
//! クライアントで確かめる。比べるのは応答の列（コマンドタグ・SQLSTATE・文言・DataRow・`ReadyForQuery` の状態）で、
//! 「DDL を同じ Tx に積む」と「DDL を先に autocommit で確定させた」の 2 世界の一致に加えて絶対値も固定する。
//! 対象表は SCHEMA `s` 配下、本体の書き込み先・読み取り元は共有 `public`（トリガ本体は SCHEMA 修飾の書き込み先を受けない）。
//! 中断（`57014`）は thread-local のプローブがサーバースレッドへ届かず時間依存になるため、engine 側だけで固定する。
//! サーバーはポート 0・一意な一時 DB で独立させる。

use crate::common;
use crate::temp_db;

use std::net::{Shutdown, TcpStream};
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

fn serve() -> (std::net::SocketAddr, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("wire-sql3739");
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

fn connect(addr: std::net::SocketAddr, user: &str) -> TcpStream {
    authenticate_to_ready_for_query(addr, user, &format!("pw-{user}"))
}

// ---- 応答の読み取り ----

/// COPY FROM の入力側の動き（`CopyInResponse` を受けたときに行う）。
#[derive(Clone, Copy)]
enum Copy<'a> {
    /// `CopyInResponse` を受けてはならない。
    Never,
    /// データを送って `CopyDone`。
    Data(&'a [u8]),
    /// データを送ってから `CopyFail`。
    Fail(&'a [u8], &'a str),
}

/// 1 回の問い合わせに対する応答の全体（`ReadyForQuery` まで）。
#[derive(Debug, PartialEq, Clone, Default)]
struct Resp {
    tags: Vec<String>,
    rows: Vec<String>,
    /// 最初の ErrorResponse の `(SQLSTATE, メッセージ)`。
    err: Option<(String, String)>,
    copy_in: bool,
    status: u8,
}

fn error_fields(body: &[u8]) -> (String, String) {
    let (mut code, mut msg) = (String::new(), String::new());
    let mut rest = body;
    while let Some((&kind, tail)) = rest.split_first() {
        if kind == 0 {
            break;
        }
        let end = tail.iter().position(|b| *b == 0).expect("terminated field");
        let value = String::from_utf8_lossy(&tail[..end]).to_string();
        match kind {
            b'C' => code = value,
            b'M' => msg = value,
            _ => {}
        }
        rest = &tail[end + 1..];
    }
    (code, msg)
}

fn data_row(body: &[u8]) -> String {
    let n = i16::from_be_bytes([body[0], body[1]]) as usize;
    let mut pos = 2;
    let mut cells = Vec::new();
    for _ in 0..n {
        let len = i32::from_be_bytes(body[pos..pos + 4].try_into().expect("len"));
        pos += 4;
        if len < 0 {
            cells.push("NULL".to_string());
        } else {
            let len = len as usize;
            cells.push(String::from_utf8_lossy(&body[pos..pos + len]).to_string());
            pos += len;
        }
    }
    cells.join("|")
}

fn read_resp(s: &mut TcpStream, copy: Copy<'_>) -> Resp {
    let mut r = Resp::default();
    loop {
        let (kind, body) = read_message(s);
        match kind {
            b'D' => r.rows.push(data_row(&body)),
            b'C' => r
                .tags
                .push(String::from_utf8_lossy(&body[..body.len() - 1]).to_string()),
            b'E' => {
                r.err.get_or_insert_with(|| error_fields(&body));
            }
            b'G' => {
                r.copy_in = true;
                match copy {
                    Copy::Never => panic!("CopyInResponse must not be sent"),
                    Copy::Data(d) => {
                        send_length_prefixed_message(s, b'd', d);
                        send_length_prefixed_message(s, b'c', b"");
                    }
                    Copy::Fail(d, reason) => {
                        send_length_prefixed_message(s, b'd', d);
                        let mut b = reason.as_bytes().to_vec();
                        b.push(0);
                        send_length_prefixed_message(s, b'f', &b);
                    }
                }
            }
            // COPY TO STDOUT のデータ行（改行を除いて 1 行にする）。
            b'd' => r
                .rows
                .push(String::from_utf8_lossy(&body).trim_end().replace('\t', "|")),
            b'Z' => {
                r.status = *body.last().expect("status");
                return r;
            }
            _ => {}
        }
    }
}

fn q(s: &mut TcpStream, sql: &str) -> Resp {
    send_simple_query(s, sql);
    read_resp(s, Copy::Never)
}

fn qc(s: &mut TcpStream, sql: &str, copy: Copy<'_>) -> Resp {
    send_simple_query(s, sql);
    read_resp(s, copy)
}

fn ok(s: &mut TcpStream, sql: &str, tag: &str, status: u8) {
    let r = q(s, sql);
    assert_eq!(r.err, None, "{sql}");
    assert_eq!(r.tags, [tag], "{sql}");
    assert_eq!(r.status, status, "{sql}");
}

fn fails(s: &mut TcpStream, sql: &str, code: &str, status: u8) -> Resp {
    let r = q(s, sql);
    assert_eq!(
        r.err.as_ref().map(|e| e.0.as_str()),
        Some(code),
        "{sql}: {r:?}"
    );
    assert_eq!(r.status, status, "{sql}");
    r
}

fn rows(s: &mut TcpStream, sql: &str) -> Vec<String> {
    let r = q(s, sql);
    assert_eq!(r.err, None, "{sql}");
    r.rows
}

/// 失敗なら SQLSTATE を、成功なら行を返す（読み取りの観測用）。
fn peek(s: &mut TcpStream, sql: &str) -> String {
    let r = q(s, sql);
    match r.err {
        Some((code, _)) => code,
        None => r.rows.join(";"),
    }
}

// ---- 世界 ----

const DEFAULT_BODY: &str = "DECLARE v p.c%TYPE := 5; \
     BEGIN INSERT INTO audit (id, c) VALUES (NEW.id, v); RETURN NEW; END";
const DDL: [&str; 2] = [
    "ALTER TABLE p ADD COLUMN c INTEGER;",
    "ALTER TABLE audit ADD COLUMN c INTEGER;",
];
const COPY_SQL: &str = "COPY s.tt (id, body) FROM STDIN;";
/// 確定後の autocommit の発火（トリガ本体が追加列を読めるかの断面）。
const AUTO_INSERT: &str = "INSERT INTO s.tt (id, body) VALUES (9, 'z');";
const DATA: &[u8] = b"1\tx\n2\ty\n";
const TT_OK: [&str; 2] = ["1|x", "2|y"];
const AUDIT_OK: [&str; 2] = ["1|5", "2|5"];

/// alice の世界（本体 `body` のトリガ付き `s.tt`、共有の `p`・`audit`）。
fn make_world(a: &mut TcpStream, body: &str) {
    ok(
        a,
        "CREATE TABLE p (id BIGINT PRIMARY KEY, a TEXT);",
        "CREATE TABLE",
        b'I',
    );
    ok(
        a,
        "CREATE TABLE audit (id BIGINT PRIMARY KEY, note TEXT);",
        "CREATE TABLE",
        b'I',
    );
    ok(a, "CREATE SCHEMA s;", "CREATE SCHEMA", b'I');
    ok(
        a,
        "CREATE TABLE s.tt (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'I',
    );
    ok(
        a,
        &format!("CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $${body}$$;"),
        "CREATE FUNCTION",
        b'I',
    );
    ok(
        a,
        "CREATE TRIGGER tt BEFORE INSERT ON s.tt FOR EACH ROW EXECUTE FUNCTION trg();",
        "CREATE TRIGGER",
        b'I',
    );
}

/// 本体が読む形が足りていることの断面（Tx の外から autocommit で読む）。
fn pristine(s: &mut TcpStream, ddl_committed: bool, what: &str) {
    let want = if ddl_committed { "" } else { "42703" };
    assert_eq!(peek(s, "SELECT c FROM p;"), want, "{what}: p.c");
    assert_eq!(peek(s, "SELECT c FROM audit;"), want, "{what}: audit.c");
    assert!(rows(s, "SELECT id FROM s.tt;").is_empty(), "{what}: s.tt");
    assert!(rows(s, "SELECT id FROM audit;").is_empty(), "{what}: audit");
}

/// 世界ごとの応答の列。DDL の応答は比べず、COPY・読み取り・終了だけを記録する。
fn transcript(shape: &Shape, in_tx: bool, commit: bool) -> Vec<Resp> {
    let (addr, _g) = serve();
    let mut a = connect(addr, "alice");
    make_world(&mut a, shape.body);
    let mut t = Vec::new();
    if !in_tx {
        for d in shape.ddl {
            ok(
                &mut a,
                d,
                d.split_whitespace()
                    .take(2)
                    .collect::<Vec<_>>()
                    .join(" ")
                    .as_str(),
                b'I',
            );
        }
    }
    ok(&mut a, "BEGIN;", "BEGIN", b'T');
    if in_tx {
        for d in shape.ddl {
            let r = q(&mut a, d);
            assert_eq!(r.err, None, "{d}");
            assert_eq!(r.status, b'T');
        }
    }
    let copy = qc(&mut a, COPY_SQL, Copy::Data(DATA));
    t.push(copy.clone());
    if copy.err.is_none() {
        t.push(q(&mut a, shape.read_tt));
        t.push(q(&mut a, shape.read_other));
        t.push(q(&mut a, if commit { "COMMIT;" } else { "ROLLBACK;" }));
    } else {
        t.push(q(&mut a, "ROLLBACK;"));
    }
    t
}

struct Shape {
    name: &'static str,
    ddl: &'static [&'static str],
    body: &'static str,
    read_tt: &'static str,
    read_other: &'static str,
    /// 絶対値: 成功なら `None`、失敗なら SQLSTATE。
    code: Option<&'static str>,
    other_rows: &'static [&'static str],
}

const SHAPES: &[Shape] = &[
    Shape {
        name: "add_column",
        ddl: &DDL,
        body: DEFAULT_BODY,
        read_tt: "SELECT id, body FROM s.tt ORDER BY id;",
        read_other: "SELECT id, c FROM audit ORDER BY id;",
        code: None,
        other_rows: &AUDIT_OK,
    },
    Shape {
        name: "create_table",
        ddl: &["CREATE TABLE q (x INTEGER);"],
        body: "BEGIN INSERT INTO q (x) VALUES (NEW.id); RETURN NEW; END",
        read_tt: "SELECT id, body FROM s.tt ORDER BY id;",
        read_other: "SELECT x FROM q ORDER BY x;",
        code: None,
        other_rows: &["1", "2"],
    },
    Shape {
        name: "drop_column",
        ddl: &["ALTER TABLE p DROP COLUMN a;"],
        body: "DECLARE v p.a%TYPE; BEGIN RETURN NEW; END",
        read_tt: "",
        read_other: "",
        code: Some("42703"),
        other_rows: &[],
    },
    Shape {
        name: "variable_clash",
        ddl: &["ALTER TABLE p ADD COLUMN c INTEGER;"],
        body: "DECLARE c INTEGER := 1; BEGIN PERFORM 1 FROM p WHERE c = 1; RETURN NEW; END",
        read_tt: "",
        read_other: "",
        code: Some("42702"),
        other_rows: &[],
    },
];

/// psql 形（`BEGIN;` → DDL → `COPY ... FROM STDIN;`）の明示 Tx で、本体が DDL 済みの形を読む。DDL を先に確定させた
/// 世界と応答の列が一致し、タグ・`ReadyForQuery` の状態・本体が書いた値・SQLSTATE が絶対値と一致する。
#[test]
fn psql_copy_reads_ddl_of_the_same_tx() {
    for shape in SHAPES {
        for commit in [true, false] {
            let a = transcript(shape, true, commit);
            let b = transcript(shape, false, commit);
            assert_eq!(a, b, "{} commit={commit}: A and B must agree", shape.name);
            let copy = &a[0];
            assert!(copy.copy_in, "{}: CopyInResponse", shape.name);
            match shape.code {
                None => {
                    assert_eq!(copy.tags, ["COPY 2"], "{}", shape.name);
                    assert_eq!(copy.status, b'T', "{}", shape.name);
                    assert_eq!(a[1].rows, TT_OK, "{}", shape.name);
                    assert_eq!(a[2].rows, shape.other_rows, "{}", shape.name);
                    let want = if commit { "COMMIT" } else { "ROLLBACK" };
                    assert_eq!(a[3].tags, [want], "{}", shape.name);
                    assert_eq!(a[3].status, b'I', "{}", shape.name);
                }
                Some(code) => {
                    assert_eq!(copy.err.as_ref().map(|e| e.0.as_str()), Some(code));
                    assert_eq!(copy.status, b'E', "{}", shape.name);
                    assert_eq!(a[1].tags, ["ROLLBACK"], "{}", shape.name);
                    assert_eq!(a[1].status, b'I', "{}", shape.name);
                }
            }
        }
    }
}

/// 確定の後の断面: COMMIT なら DDL と行と本体の書き込みが残り、ROLLBACK ならどれも残らず、次の autocommit の発火は
/// DDL 前の形（`42703`）になる。
#[test]
fn commit_keeps_and_rollback_discards_ddl_rows_and_audit() {
    for commit in [true, false] {
        let (addr, _g) = serve();
        let mut a = connect(addr, "alice");
        make_world(&mut a, DEFAULT_BODY);
        ok(&mut a, "BEGIN;", "BEGIN", b'T');
        for d in DDL {
            ok(&mut a, d, "ALTER TABLE", b'T');
        }
        let r = qc(&mut a, COPY_SQL, Copy::Data(DATA));
        assert_eq!(
            (r.tags.as_slice(), r.status),
            (&["COPY 2".to_string()][..], b'T')
        );
        ok(
            &mut a,
            if commit { "COMMIT;" } else { "ROLLBACK;" },
            if commit { "COMMIT" } else { "ROLLBACK" },
            b'I',
        );
        let insert = "INSERT INTO s.tt (id, body) VALUES (9, 'z');";
        if commit {
            assert_eq!(
                rows(&mut a, "SELECT id, body FROM s.tt ORDER BY id;"),
                TT_OK
            );
            assert_eq!(
                rows(&mut a, "SELECT id, c FROM audit ORDER BY id;"),
                AUDIT_OK
            );
            ok(&mut a, insert, "INSERT 0 1", b'I');
        } else {
            pristine(&mut a, false, "after rollback");
            fails(&mut a, insert, "42703", b'I');
        }
    }
}

/// `ROLLBACK TO` の 3 形。DDL の前の SAVEPOINT へ戻すと本体は DDL 前の形を読み（`42703`）、DDL の後の SAVEPOINT へ
/// 戻すと DDL 後の形を読む。戻した後に別の DDL を積み直しても古い内容は見えない。
#[test]
fn rollback_to_savepoint_forms() {
    // DDL の前の SAVEPOINT。
    {
        let (addr, _g) = serve();
        let mut a = connect(addr, "alice");
        make_world(&mut a, DEFAULT_BODY);
        ok(&mut a, "BEGIN;", "BEGIN", b'T');
        ok(&mut a, "SAVEPOINT before_ddl;", "SAVEPOINT", b'T');
        for d in DDL {
            ok(&mut a, d, "ALTER TABLE", b'T');
        }
        let r = qc(&mut a, COPY_SQL, Copy::Data(DATA));
        assert_eq!(r.tags, ["COPY 2"]);
        ok(&mut a, "ROLLBACK TO before_ddl;", "ROLLBACK", b'T');
        let r = qc(&mut a, COPY_SQL, Copy::Data(DATA));
        assert_eq!(r.err.as_ref().map(|e| e.0.as_str()), Some("42703"));
        assert_eq!(r.status, b'E');
        ok(&mut a, "ROLLBACK TO before_ddl;", "ROLLBACK", b'T');
        ok(&mut a, "COMMIT;", "COMMIT", b'I');
        pristine(&mut a, false, "rollback to before ddl");
        // COMMIT の後の autocommit の発火も DDL 前の形（`42703`）。
        fails(&mut a, AUTO_INSERT, "42703", b'I');
    }
    // DDL の後の SAVEPOINT。
    {
        let (addr, _g) = serve();
        let mut a = connect(addr, "alice");
        make_world(&mut a, DEFAULT_BODY);
        ok(&mut a, "BEGIN;", "BEGIN", b'T');
        for d in DDL {
            ok(&mut a, d, "ALTER TABLE", b'T');
        }
        ok(&mut a, "SAVEPOINT after_ddl;", "SAVEPOINT", b'T');
        let r = qc(&mut a, COPY_SQL, Copy::Data(DATA));
        assert_eq!(r.tags, ["COPY 2"]);
        ok(&mut a, "ROLLBACK TO after_ddl;", "ROLLBACK", b'T');
        assert!(rows(&mut a, "SELECT id FROM s.tt;").is_empty());
        let r = qc(&mut a, COPY_SQL, Copy::Data(DATA));
        assert_eq!(
            (r.tags.as_slice(), r.status),
            (&["COPY 2".to_string()][..], b'T')
        );
        ok(&mut a, "COMMIT;", "COMMIT", b'I');
        assert_eq!(
            rows(&mut a, "SELECT id, body FROM s.tt ORDER BY id;"),
            TT_OK
        );
        assert_eq!(
            rows(&mut a, "SELECT id, c FROM audit ORDER BY id;"),
            AUDIT_OK
        );
    }
    // 戻した後に別の DDL を積み直す（`audit.c` を足さないので古い DDL が見えれば成功してしまう）。
    {
        let (addr, _g) = serve();
        let mut a = connect(addr, "alice");
        make_world(&mut a, DEFAULT_BODY);
        ok(&mut a, "BEGIN;", "BEGIN", b'T');
        ok(&mut a, "SAVEPOINT before_ddl;", "SAVEPOINT", b'T');
        for d in DDL {
            ok(&mut a, d, "ALTER TABLE", b'T');
        }
        ok(&mut a, "ROLLBACK TO before_ddl;", "ROLLBACK", b'T');
        ok(
            &mut a,
            "ALTER TABLE p ADD COLUMN c INTEGER;",
            "ALTER TABLE",
            b'T',
        );
        let r = qc(&mut a, COPY_SQL, Copy::Data(DATA));
        assert_eq!(r.err.as_ref().map(|e| e.0.as_str()), Some("42703"));
        assert_eq!(r.status, b'E');
        ok(&mut a, "ROLLBACK;", "ROLLBACK", b'I');
        pristine(&mut a, false, "restack");
        fails(&mut a, AUTO_INSERT, "42703", b'I');
    }
    // 戻した後に完全な DDL を積み直す: COPY が通って COMMIT でき、確定後の autocommit の発火も DDL 後の形で通る。
    {
        let (addr, _g) = serve();
        let mut a = connect(addr, "alice");
        make_world(&mut a, DEFAULT_BODY);
        ok(&mut a, "BEGIN;", "BEGIN", b'T');
        ok(&mut a, "SAVEPOINT before_ddl;", "SAVEPOINT", b'T');
        for d in DDL {
            ok(&mut a, d, "ALTER TABLE", b'T');
        }
        let r = qc(&mut a, COPY_SQL, Copy::Data(DATA));
        assert_eq!(r.tags, ["COPY 2"]);
        ok(&mut a, "ROLLBACK TO before_ddl;", "ROLLBACK", b'T');
        for d in DDL {
            ok(&mut a, d, "ALTER TABLE", b'T');
        }
        let r = qc(&mut a, COPY_SQL, Copy::Data(DATA));
        assert_eq!(
            (r.tags.as_slice(), r.status),
            (&["COPY 2".to_string()][..], b'T')
        );
        ok(&mut a, "COMMIT;", "COMMIT", b'I');
        assert_eq!(
            rows(&mut a, "SELECT id, body FROM s.tt ORDER BY id;"),
            TT_OK
        );
        ok(&mut a, AUTO_INSERT, "INSERT 0 1", b'I');
        assert_eq!(
            rows(&mut a, "SELECT id, c FROM audit ORDER BY id;"),
            ["1|5", "2|5", "9|5"]
        );
    }
}

/// `CopyFail`: DDL 済みの Tx の COPY を途中で破棄すると、Tx は失敗状態（`E`）になり、`COMMIT` は確定できず（`25P02`）、
/// `ROLLBACK` で `I`。DDL の列・行・監査が残らず、次の autocommit の発火は DDL 前の形。`ROLLBACK TO` で戻せば同じ COPY が通る。
#[test]
fn copy_fail_rolls_back() {
    let (addr, _g) = serve();
    let mut a = connect(addr, "alice");
    make_world(&mut a, DEFAULT_BODY);
    ok(&mut a, "BEGIN;", "BEGIN", b'T');
    for d in DDL {
        ok(&mut a, d, "ALTER TABLE", b'T');
    }
    let r = qc(&mut a, COPY_SQL, Copy::Fail(b"1\tx\n", "client aborted"));
    assert!(r.copy_in);
    let (code, msg) = r.err.clone().expect("CopyFail must be an error");
    assert_eq!(
        (code.as_str(), msg.as_str()),
        ("22000", "COPY failed on the client side")
    );
    assert_eq!(r.status, b'E', "{code}: {msg}");
    // 失敗状態の Tx への COMMIT は確定できない。
    fails(&mut a, "COMMIT;", "25P02", b'E');
    ok(&mut a, "ROLLBACK;", "ROLLBACK", b'I');
    pristine(&mut a, false, "after copy fail");
    fails(
        &mut a,
        "INSERT INTO s.tt (id, body) VALUES (9, 'z');",
        "42703",
        b'I',
    );

    // 同じ失敗の後に `ROLLBACK TO` で戻して COPY が通る形。
    ok(&mut a, "BEGIN;", "BEGIN", b'T');
    for d in DDL {
        ok(&mut a, d, "ALTER TABLE", b'T');
    }
    ok(&mut a, "SAVEPOINT after_ddl;", "SAVEPOINT", b'T');
    let r = qc(&mut a, COPY_SQL, Copy::Fail(b"1\tx\n", "again"));
    assert_eq!(
        (r.err.as_ref().map(|e| e.0.clone()), r.status),
        (Some(code), b'E')
    );
    ok(&mut a, "ROLLBACK TO after_ddl;", "ROLLBACK", b'T');
    let r = qc(&mut a, COPY_SQL, Copy::Data(DATA));
    assert_eq!(
        (r.tags.as_slice(), r.status),
        (&["COPY 2".to_string()][..], b'T')
    );
    ok(&mut a, "COMMIT;", "COMMIT", b'I');
    assert_eq!(
        rows(&mut a, "SELECT id, c FROM audit ORDER BY id;"),
        AUDIT_OK
    );
}

/// writer が解放済みであること（別接続の DDL が完了する）を同期点にする。sleep は使わない。
fn assert_writer_released(addr: std::net::SocketAddr) {
    let mut other = connect(addr, "alice");
    ok(
        &mut other,
        "CREATE TABLE sync_probe (id BIGINT PRIMARY KEY);",
        "CREATE TABLE",
        b'I',
    );
    pristine(&mut other, false, "after disconnect");
}

/// 切断: CopyInResponse の後に CopyData を送って接続を切ると、DDL・行・監査はすべて巻き戻り、writer が解放される。
/// COPY の確定後・COMMIT 前の切断も同じ。
#[test]
fn disconnect_rolls_back() {
    for after_copy_committed in [false, true] {
        let (addr, _g) = serve();
        let mut a = connect(addr, "alice");
        make_world(&mut a, DEFAULT_BODY);
        ok(&mut a, "BEGIN;", "BEGIN", b'T');
        for d in DDL {
            ok(&mut a, d, "ALTER TABLE", b'T');
        }
        if after_copy_committed {
            let r = qc(&mut a, COPY_SQL, Copy::Data(DATA));
            assert_eq!(r.tags, ["COPY 2"]);
        } else {
            send_simple_query(&mut a, COPY_SQL);
            let (kind, _) = read_message(&mut a);
            assert_eq!(kind, b'G', "expected CopyInResponse");
            send_length_prefixed_message(&mut a, b'd', b"1\tx\n");
        }
        a.shutdown(Shutdown::Both).expect("shutdown");
        drop(a);
        assert_writer_released(addr);
    }
}

/// 複数文メッセージ（暗黙 Tx）。`ALTER ...; INSERT ...` が明示 Tx と同じ結果になり、`ALTER; INSERT; 失敗文` は全体が
/// 巻き戻って `I`。末尾が `COPY ... FROM STDIN` の形と、その `CopyFail` も同じ。
#[test]
fn multi_statement_message_matches_explicit_tx() {
    let ins = "INSERT INTO s.tt (id, body) VALUES (1, 'x'), (2, 'y');";
    let dup = "INSERT INTO s.tt (id, body) VALUES (1, 'dup');";
    let alter_p = DDL[0];
    let alter_a = DDL[1];
    let joined = |parts: &[&str]| parts.join(" ");

    // 成功: 暗黙 Tx と明示 Tx の応答が一致し、DDL・行・監査が確定する。
    let run_ok = |explicit: bool| -> Resp {
        let (addr, _g) = serve();
        let mut a = connect(addr, "alice");
        make_world(&mut a, DEFAULT_BODY);
        let r = if explicit {
            let mut r = Resp::default();
            for sql in ["BEGIN;", alter_p, alter_a, ins, "COMMIT;"] {
                let one = q(&mut a, sql);
                assert_eq!(one.err, None, "{sql}");
                r.tags.extend(one.tags);
                r.status = one.status;
            }
            r.tags.remove(0);
            r.tags.pop();
            r
        } else {
            q(&mut a, &joined(&[alter_p, alter_a, ins]))
        };
        assert_eq!(
            rows(&mut a, "SELECT id, body FROM s.tt ORDER BY id;"),
            TT_OK
        );
        assert_eq!(
            rows(&mut a, "SELECT id, c FROM audit ORDER BY id;"),
            AUDIT_OK
        );
        r
    };
    let implicit = run_ok(false);
    let explicit = run_ok(true);
    assert_eq!(implicit.tags, ["ALTER TABLE", "ALTER TABLE", "INSERT 0 2"]);
    assert_eq!(implicit.status, b'I');
    assert_eq!(
        (implicit.tags, implicit.status),
        (explicit.tags, explicit.status)
    );

    // 失敗: 重複キーで全体が巻き戻る。
    let (addr, _g) = serve();
    let mut a = connect(addr, "alice");
    make_world(&mut a, DEFAULT_BODY);
    let r = q(&mut a, &joined(&[alter_p, alter_a, ins, dup]));
    assert_eq!(r.err.as_ref().map(|e| e.0.as_str()), Some("23505"));
    assert_eq!(r.status, b'I');
    pristine(&mut a, false, "failed message");
    fails(
        &mut a,
        "INSERT INTO s.tt (id, body) VALUES (9, 'z');",
        "42703",
        b'I',
    );

    // 末尾が COPY: 成功。
    let r = qc(
        &mut a,
        &joined(&[alter_p, alter_a, COPY_SQL]),
        Copy::Data(DATA),
    );
    assert_eq!(r.tags, ["ALTER TABLE", "ALTER TABLE", "COPY 2"]);
    assert_eq!((r.err.clone(), r.status, r.copy_in), (None, b'I', true));
    assert_eq!(
        rows(&mut a, "SELECT id, c FROM audit ORDER BY id;"),
        AUDIT_OK
    );

    // 末尾が COPY: CopyFail。別の世界で確かめる（上の成功で DDL が確定済みのため）。
    let (addr, _g) = serve();
    let mut a = connect(addr, "alice");
    make_world(&mut a, DEFAULT_BODY);
    let r = qc(
        &mut a,
        &joined(&[alter_p, alter_a, COPY_SQL]),
        Copy::Fail(b"1\tx\n", "client aborted"),
    );
    assert!(r.copy_in);
    assert!(r.err.is_some());
    assert_eq!(r.status, b'I');
    pristine(&mut a, false, "copy fail in a message");
    fails(
        &mut a,
        "INSERT INTO s.tt (id, body) VALUES (9, 'z');",
        "42703",
        b'I',
    );

    // 末尾が COPY: 先行の INSERT との重複（23505）で全体が巻き戻る。
    let r = qc(
        &mut a,
        &joined(&[
            alter_p,
            alter_a,
            "INSERT INTO s.tt (id, body) VALUES (1, 'x');",
            COPY_SQL,
        ]),
        Copy::Data(b"1\tdup\n"),
    );
    assert_eq!(r.err.as_ref().map(|e| e.0.as_str()), Some("23505"));
    assert_eq!(r.status, b'I');
    pristine(&mut a, false, "conflicting copy in a message");
}

/// 接続間: alice の Tx 中は、alice の 2 本目と bob の接続が読み取り・`COPY (SELECT ...) TO STDOUT`・未コミット表への
/// `COPY FROM`（`CopyInResponse` に入らず `42P01`）だけで確かめ、追加列・作った表・行が見えない。bob の書き込みは alice の
/// COMMIT の後に行う（writer を最大 30 秒待つため）。SCHEMA 配下の表と行は COMMIT 後も bob に見えない。
#[test]
fn uncommitted_effects_are_invisible_to_other_connections() {
    let (addr, _g) = serve();
    let mut a1 = connect(addr, "alice");
    make_world(&mut a1, DEFAULT_BODY);
    let mut b = connect(addr, "bob");
    ok(&mut b, "CREATE SCHEMA s;", "CREATE SCHEMA", b'I');
    ok(
        &mut b,
        "CREATE TABLE s.tt (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'I',
    );
    ok(
        &mut b,
        "INSERT INTO s.tt (id, body) VALUES (1, 'b1'), (2, 'b2');",
        "INSERT 0 2",
        b'I',
    );
    ok(
        &mut b,
        "INSERT INTO audit (id, note) VALUES (1, 'b1'), (2, 'b2');",
        "INSERT 0 2",
        b'I',
    );
    let bob_tt = ["1|b1", "2|b2"];

    ok(&mut a1, "BEGIN;", "BEGIN", b'T');
    for d in DDL {
        ok(&mut a1, d, "ALTER TABLE", b'T');
    }
    ok(&mut a1, "CREATE TABLE q (x INTEGER);", "CREATE TABLE", b'T');
    ok(
        &mut a1,
        "INSERT INTO s.tt (id, body) VALUES (1, 'x'), (2, 'y');",
        "INSERT 0 2",
        b'T',
    );

    let mut a2 = connect(addr, "alice");
    for (name, conn) in [("alice2", &mut a2), ("bob", &mut b)] {
        assert_eq!(peek(conn, "SELECT c FROM p;"), "42703", "{name}");
        assert_eq!(peek(conn, "SELECT c FROM audit;"), "42703", "{name}");
        assert_eq!(peek(conn, "SELECT x FROM q;"), "42P01", "{name}");
        let r = qc(conn, "COPY q FROM STDIN;", Copy::Never);
        assert_eq!(
            r.err.as_ref().map(|e| e.0.as_str()),
            Some("42P01"),
            "{name}"
        );
        assert!(!r.copy_in, "{name}");
    }
    assert!(rows(&mut a2, "SELECT id FROM s.tt;").is_empty());
    assert!(rows(&mut a2, "SELECT id FROM audit;").is_empty());
    let r = q(&mut a2, "COPY (SELECT id FROM s.tt) TO STDOUT;");
    assert_eq!((r.err, r.tags), (None, vec!["COPY 0".to_string()]));
    assert_eq!(
        rows(&mut b, "SELECT id, body FROM s.tt ORDER BY id;"),
        bob_tt
    );
    let r = q(
        &mut b,
        "COPY (SELECT id, body FROM s.tt ORDER BY id) TO STDOUT;",
    );
    assert_eq!(
        (r.err, r.tags, r.rows),
        (
            None,
            vec!["COPY 2".to_string()],
            bob_tt.map(String::from).to_vec()
        )
    );

    ok(&mut a1, "COMMIT;", "COMMIT", b'I');
    // COMMIT 後は alice の 2 本目から見える。定義は共有でも、bob の SCHEMA の行は alice の行を含まない。
    assert_eq!(
        rows(&mut a2, "SELECT id, body FROM s.tt ORDER BY id;"),
        TT_OK
    );
    assert_eq!(peek(&mut b, "SELECT c FROM p;"), "");
    assert_eq!(
        rows(&mut b, "SELECT id, body FROM s.tt ORDER BY id;"),
        bob_tt
    );
    assert_eq!(
        rows(&mut b, "SELECT id, c FROM audit ORDER BY id;"),
        ["1|NULL", "2|NULL"]
    );
    // bob の書き込み（alice の Tx が終わった後）。alice のトリガは bob の COPY で発火しない。
    let r = qc(
        &mut b,
        "COPY s.tt (id, body) FROM STDIN;",
        Copy::Data(b"3\tb3\n"),
    );
    assert_eq!((r.err, r.tags), (None, vec!["COPY 1".to_string()]));
    assert_eq!(
        rows(&mut b, "SELECT id, c FROM audit ORDER BY id;"),
        ["1|NULL", "2|NULL"]
    );
    assert_eq!(
        rows(&mut a2, "SELECT id, body FROM s.tt ORDER BY id;"),
        TT_OK
    );
}

/// 拡張クエリ（Parse・Bind・Execute・Sync）で 1 文を流し、`ReadyForQuery` までの応答を返す（Issue #3723）。
fn qx(s: &mut TcpStream, sql: &str, copy: Copy<'_>) -> Resp {
    send_length_prefixed_message(s, b'P', &parse_body("", sql, 0));
    send_length_prefixed_message(s, b'B', &bind_body("", ""));
    send_length_prefixed_message(s, b'E', &execute_body("", 0));
    send_length_prefixed_message(s, b'S', b"");
    let mut r = Resp::default();
    loop {
        let (kind, body) = read_message(s);
        match kind {
            b'D' => r.rows.push(data_row(&body)),
            b'C' => {
                r.tags
                    .push(String::from_utf8_lossy(&body[..body.len() - 1]).to_string());
                if r.copy_in {
                    // copy-in 中に届いた最初の Sync は無視されるため、完了後にもう 1 つ送る。
                    send_length_prefixed_message(s, b'S', b"");
                }
            }
            b'E' => {
                r.err.get_or_insert_with(|| error_fields(&body));
            }
            b'G' => {
                r.copy_in = true;
                match copy {
                    Copy::Never => panic!("CopyInResponse must not be sent"),
                    Copy::Data(d) => {
                        send_length_prefixed_message(s, b'd', d);
                        send_length_prefixed_message(s, b'c', b"");
                    }
                    Copy::Fail(d, reason) => {
                        send_length_prefixed_message(s, b'd', d);
                        let mut b = reason.as_bytes().to_vec();
                        b.push(0);
                        send_length_prefixed_message(s, b'f', &b);
                    }
                }
            }
            b'Z' => {
                r.status = *body.last().expect("status");
                return r;
            }
            _ => {}
        }
    }
}

/// 拡張クエリ（Parse・Bind・Execute）の COPY も DDL 済みの Tx で受理し、簡易クエリと応答の列が一致する（Issue #3723。
/// 旧: `0A000`）。トリガは発火し、本体が書いた値・COMMIT 後の行は簡易クエリと同じ。
#[test]
fn extended_copy_after_ddl_matches_the_simple_query() {
    let simple = transcript(&SHAPES[0], true, true);
    let (addr, _g) = serve();
    let mut a = connect(addr, "alice");
    make_world(&mut a, DEFAULT_BODY);
    ok(&mut a, "BEGIN;", "BEGIN", b'T');
    for d in DDL {
        ok(&mut a, d, "ALTER TABLE", b'T');
    }
    let copy = qx(&mut a, "COPY s.tt (id, body) FROM STDIN", Copy::Data(DATA));
    assert_eq!(copy, simple[0], "extended COPY must match the simple query");
    assert!(copy.copy_in);
    assert_eq!(copy.tags, ["COPY 2"]);
    assert_eq!(copy.status, b'T');
    assert_eq!(
        rows(&mut a, "SELECT id, body FROM s.tt ORDER BY id;"),
        TT_OK
    );
    assert_eq!(
        rows(&mut a, "SELECT id, c FROM audit ORDER BY id;"),
        AUDIT_OK
    );
    ok(&mut a, "ROLLBACK;", "ROLLBACK", b'I');
    pristine(&mut a, false, "after extended copy rollback");
}

// ---- 他テナントの SCHEMA を指す文 ----

/// bob が SCHEMA `hidden`・表 `hidden.secret`・1 行を持つ（`present`）、誰も持たない（`absent`）、alice 自身が持つ
/// （`own`。陽性対照）世界を作る。
fn foreign_world(addr: std::net::SocketAddr, a: &mut TcpStream, kind: &str) {
    let create = |s: &mut TcpStream| {
        ok(s, "CREATE SCHEMA hidden;", "CREATE SCHEMA", b'I');
        ok(
            s,
            "CREATE TABLE hidden.secret (x INTEGER, id BIGINT);",
            "CREATE TABLE",
            b'I',
        );
    };
    match kind {
        "present" => {
            let mut b = connect(addr, "bob");
            create(&mut b);
            ok(
                &mut b,
                "INSERT INTO hidden.secret (x, id) VALUES (7, 1);",
                "INSERT 0 1",
                b'I',
            );
        }
        "own" => create(a),
        _ => {}
    }
}

const FOREIGN_STMTS: [(&str, &str); 3] = [
    ("insert", "INSERT INTO hidden.secret (x, id) VALUES (1, 1);"),
    ("alter", "ALTER TABLE hidden.secret ADD COLUMN z INTEGER;"),
    ("copy", "COPY hidden.secret (x, id) FROM STDIN;"),
];

/// 世界ごとに新しいサーバーで、DDL 済みの文を明示 Tx（`explicit`）か 1 つの複数文メッセージで流した応答（と ROLLBACK）。
fn foreign_transcript(kind: &str, stmt: &str, is_copy: bool, explicit: bool) -> Vec<Resp> {
    let (addr, _g) = serve();
    let mut a = connect(addr, "alice");
    make_world(&mut a, DEFAULT_BODY);
    foreign_world(addr, &mut a, kind);
    // 他テナントの SCHEMA を指す COPY は `CopyInResponse` を送らない。alice 自身の表なら通る。
    let copy = if kind == "own" {
        Copy::Data(b"1\t1\n")
    } else {
        Copy::Never
    };
    let mut t = Vec::new();
    if explicit {
        ok(&mut a, "BEGIN;", "BEGIN", b'T');
        for d in DDL {
            ok(&mut a, d, "ALTER TABLE", b'T');
        }
        t.push(if is_copy {
            qc(&mut a, stmt, copy)
        } else {
            q(&mut a, stmt)
        });
        t.push(q(&mut a, "ROLLBACK;"));
    } else {
        let joined = format!("{} {} {stmt}", DDL[0], DDL[1]);
        t.push(qc(&mut a, &joined, copy));
    }
    if kind != "own" {
        // 失敗した文は何も残さず、bob の行・定義も不変。
        pristine(&mut a, false, "after foreign statement");
        fails(&mut a, AUTO_INSERT, "42703", b'I');
        if kind == "present" {
            let mut b = connect(addr, "bob");
            assert_eq!(peek(&mut b, "SELECT x, id FROM hidden.secret;"), "7|1");
            assert_eq!(peek(&mut b, "SELECT z FROM hidden.secret;"), "42703");
        }
    }
    t
}

/// 他テナントの SCHEMA を指す INSERT・COPY・ALTER TABLE は、DDL 済みの明示 Tx でも複数文メッセージでも、誰も持たない
/// 世界と応答（SQLSTATE・文言・`ReadyForQuery` の状態・`CopyInResponse` の有無）が一致する（`3F000`）。alice 自身が
/// 持つ世界（陽性対照）では INSERT・COPY は通り、ALTER は Tx 内の SCHEMA 配下の DDL として既知の拒否になる。
// tracked: #3533
#[test]
fn statements_naming_a_foreign_schema_look_missing_over_the_wire() {
    for (name, stmt) in FOREIGN_STMTS {
        let is_copy = name == "copy";
        for explicit in [true, false] {
            let tag = format!("{name} explicit={explicit}");
            let present = foreign_transcript("present", stmt, is_copy, explicit);
            let absent = foreign_transcript("absent", stmt, is_copy, explicit);
            assert_eq!(
                present, absent,
                "{tag}: indistinguishable from a missing SCHEMA"
            );
            let first = &present[0];
            assert_eq!(
                first.err,
                Some((
                    "3F000".to_string(),
                    "schema does not exist: hidden".to_string()
                )),
                "{tag}"
            );
            assert!(!first.copy_in, "{tag}: no CopyInResponse");
            assert_eq!(first.status, if explicit { b'E' } else { b'I' }, "{tag}");
            if explicit {
                assert_eq!(present[1].tags, ["ROLLBACK"], "{tag}");
                assert_eq!(present[1].status, b'I', "{tag}");
            }

            let own = foreign_transcript("own", stmt, is_copy, explicit);
            let r = &own[0];
            match name {
                "alter" => {
                    // Issue #3747: SCHEMA 配下の表への `ADD COLUMN` は Tx 内でも受理される。
                    assert_eq!(r.err, None, "{tag} (own)");
                    assert_eq!(
                        r.tags.last().map(String::as_str),
                        Some("ALTER TABLE"),
                        "{tag} (own)"
                    );
                    assert_eq!(r.status, if explicit { b'T' } else { b'I' }, "{tag} (own)");
                }
                _ => {
                    assert_eq!(r.err, None, "{tag} (own)");
                    assert_eq!(r.copy_in, is_copy, "{tag} (own)");
                    let want = if is_copy { "COPY 1" } else { "INSERT 0 1" };
                    assert_eq!(r.tags.last().map(String::as_str), Some(want), "{tag} (own)");
                    assert_eq!(r.status, if explicit { b'T' } else { b'I' }, "{tag} (own)");
                }
            }
        }
    }
}

// ---- データ不正・他テナントの同名の定義 ----

/// DDL 済みの明示 Tx、または DDL を先に確定した世界で `COPY s.tt (...) FROM STDIN;` に `data` を送った応答。
/// 最後に ROLLBACK し、確定済みの断面（DDL・行・監査）と autocommit の発火の SQLSTATE も記録する。
fn data_transcript(data: &[u8], in_tx: bool) -> (Vec<Resp>, Vec<String>) {
    let (addr, _g) = serve();
    let mut a = connect(addr, "alice");
    make_world(&mut a, DEFAULT_BODY);
    if !in_tx {
        for d in DDL {
            ok(&mut a, d, "ALTER TABLE", b'I');
        }
    }
    ok(&mut a, "BEGIN;", "BEGIN", b'T');
    if in_tx {
        for d in DDL {
            ok(&mut a, d, "ALTER TABLE", b'T');
        }
    }
    let r = qc(&mut a, COPY_SQL, Copy::Data(data));
    let rollback = q(&mut a, "ROLLBACK;");
    let after = vec![
        peek(&mut a, "SELECT c FROM p;"),
        peek(&mut a, "SELECT id FROM s.tt;"),
        peek(&mut a, "SELECT id FROM audit;"),
    ];
    (vec![r, rollback], after)
}

/// DDL 済みの Tx の `COPY` に列不足・型不正の行を送ると、DDL を先に確定した世界と同じ SQLSTATE・文言で失敗し、
/// `ReadyForQuery` は `E`。`ROLLBACK` で `I` に戻り、DDL・行・監査は残らない（1 行目が正しい形も含む）。
/// `ROLLBACK TO` で戻せば、同じ Tx で正しいデータの `COPY` が通る。
#[test]
fn bad_copy_data_after_ddl_is_rejected_like_the_committed_world() {
    let short = "invalid input: COPY record field count 1 does not match column count 2";
    let cases: [(&str, &[u8], &str, &str); 3] = [
        ("short_row", b"1\n", "22000", short),
        (
            "bad_type",
            b"abc\tx\n",
            "22P02",
            "invalid text representation: invalid input syntax for integer column \"id\"",
        ),
        ("second_row_short", b"1\tx\n2\n", "22000", short),
    ];
    for (name, data, want_code, want_msg) in cases {
        let (a, a_after) = data_transcript(data, true);
        let (b, b_after) = data_transcript(data, false);
        assert_eq!(a, b, "{name}: A and B must agree");
        assert_eq!(
            a[0].err,
            Some((want_code.to_string(), want_msg.to_string())),
            "{name}"
        );
        assert!(a[0].copy_in, "{name}");
        assert_eq!(a[0].status, b'E', "{name}");
        assert_eq!(a[1].tags, ["ROLLBACK"], "{name}");
        assert_eq!(a[1].status, b'I', "{name}");
        // A は DDL ごと消え（`p.c` が無い）、B は確定済みの DDL が残る。どちらも行・監査は無い。
        assert_eq!(a_after, ["42703", "", ""], "{name}: A after");
        assert_eq!(b_after, ["", "", ""], "{name}: B after");
    }

    // 失敗の後に `ROLLBACK TO` で戻せば、同じ Tx で正しい COPY が通る。
    let (addr, _g) = serve();
    let mut a = connect(addr, "alice");
    make_world(&mut a, DEFAULT_BODY);
    ok(&mut a, "BEGIN;", "BEGIN", b'T');
    for d in DDL {
        ok(&mut a, d, "ALTER TABLE", b'T');
    }
    ok(&mut a, "SAVEPOINT after_ddl;", "SAVEPOINT", b'T');
    let r = qc(&mut a, COPY_SQL, Copy::Data(b"1\tx\n2\n"));
    assert_eq!(r.status, b'E');
    ok(&mut a, "ROLLBACK TO after_ddl;", "ROLLBACK", b'T');
    assert!(rows(&mut a, "SELECT id FROM s.tt;").is_empty());
    let r = qc(&mut a, COPY_SQL, Copy::Data(DATA));
    assert_eq!(
        (r.tags.as_slice(), r.status),
        (&["COPY 2".to_string()][..], b'T')
    );
    ok(&mut a, "COMMIT;", "COMMIT", b'I');
    assert_eq!(
        rows(&mut a, "SELECT id, c FROM audit ORDER BY id;"),
        AUDIT_OK
    );
}

/// alice の `COPY` の応答は、bob が同名の SCHEMA `s`・表 `s.tt`・同じキーの行を持つ世界と持たない世界で一致する
/// （タグ・文言・`ReadyForQuery`）。成功（`COPY 2`）と、同じキーの再投入の重複（`23505`）の両方で比べ、bob の行は不変。
#[test]
fn copy_response_is_the_same_whether_or_not_bob_has_the_same_names() {
    let transcript = |bob_has: bool| -> (Vec<Resp>, Vec<String>) {
        let (addr, _g) = serve();
        let mut a = connect(addr, "alice");
        make_world(&mut a, DEFAULT_BODY);
        let mut b = connect(addr, "bob");
        if bob_has {
            ok(&mut b, "CREATE SCHEMA s;", "CREATE SCHEMA", b'I');
            ok(
                &mut b,
                "CREATE TABLE s.tt (id BIGINT PRIMARY KEY, body TEXT);",
                "CREATE TABLE",
                b'I',
            );
            ok(
                &mut b,
                "INSERT INTO s.tt (id, body) VALUES (1, 'b1'), (2, 'b2');",
                "INSERT 0 2",
                b'I',
            );
        }
        ok(&mut a, "BEGIN;", "BEGIN", b'T');
        for d in DDL {
            ok(&mut a, d, "ALTER TABLE", b'T');
        }
        let mut t = vec![qc(&mut a, COPY_SQL, Copy::Data(DATA))];
        // 同じキーの再投入（alice 自身の行との重複。bob の行とは無関係に判定される）。
        t.push(qc(&mut a, COPY_SQL, Copy::Data(b"1\tagain\n")));
        t.push(q(&mut a, "ROLLBACK;"));
        (
            t,
            vec![peek(&mut b, "SELECT id, body FROM s.tt ORDER BY id;")],
        )
    };
    let (present, bob_present) = transcript(true);
    let (absent, bob_absent) = transcript(false);
    assert_eq!(present, absent, "alice must not observe bob's names");
    assert_eq!(present[0].tags, ["COPY 2"]);
    assert_eq!(present[0].status, b'T');
    assert_eq!(present[1].err.as_ref().map(|e| e.0.as_str()), Some("23505"));
    assert_eq!(present[1].status, b'E');
    assert_eq!(present[2].status, b'I');
    // bob の行は不変（持つ世界）、持たない世界では bob に表が見えない。
    assert_eq!(bob_present, ["1|b1;2|b2"]);
    assert_eq!(bob_absent, ["3F000"]);
}
