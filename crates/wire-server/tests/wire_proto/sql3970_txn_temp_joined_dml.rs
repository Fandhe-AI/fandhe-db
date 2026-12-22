//! DDL を積んだ明示 Tx の、一時表だけの `UPDATE ... FROM`・`DELETE ... USING` を、生バイトの wire クライアント越しに固定する
//! 結合テスト（Issue #4231。SQL-53・SQL-80 のポインタ。engine 側のオラクルは `sql3970_txn_temp_joined_dml`。設計記録:
//! `docs/design/explicit-transaction.md` の「#4231 の実装記録」）。3 接続（alice・bob・carol）で、コマンドタグ・DataRow・
//! ReadyForQuery の状態、拒否のまま残る形、他テナントの非観測を固定する。中断は時間依存になるため扱わない。

use crate::common;
use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

const UPD: &str = "UPDATE tmp1 SET body = tmp2.body FROM tmp2 WHERE tmp1.id = tmp2.id";
const UPD_RET: &str =
    "UPDATE tmp1 SET body = tmp2.body FROM tmp2 WHERE tmp1.id = tmp2.id RETURNING tmp1.id, tmp1.body";
const DEL: &str = "DELETE FROM tmp1 USING tmp2 WHERE tmp1.id = tmp2.id";
const DEL_RET: &str =
    "DELETE FROM tmp1 USING tmp2 WHERE tmp1.id = tmp2.id RETURNING tmp1.id, tmp1.body";
const READ1: &str = "SELECT id, body FROM tmp1 ORDER BY id;";
const DDL: &str = "ALTER TABLE t ADD COLUMN extra TEXT;";

pub(crate) fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql4231-txn-temp-joined-wire");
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

pub(crate) fn connect_three(core: Arc<EngineCore>) -> (TcpStream, TcpStream, TcpStream) {
    let users_path = write_user_store_file(&[
        ("alice", "tenant-a", "correct-horse"),
        ("bob", "tenant-b", "battery-staple"),
        ("carol", "tenant-c", "staple-battery"),
    ]);
    let addr = spawn_server_with_engine_ddl_users(&users_path, core, &["alice", "bob", "carol"]);
    (
        authenticate_to_ready_for_query(addr, "alice", "correct-horse"),
        authenticate_to_ready_for_query(addr, "bob", "battery-staple"),
        authenticate_to_ready_for_query(addr, "carol", "staple-battery"),
    )
}

pub(crate) fn expect_tag(stream: &mut TcpStream, sql: &str, tag: &str, status: u8) {
    send_simple_query(stream, sql);
    assert_eq!(read_command_complete(stream), tag, "{sql}");
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
}

pub(crate) fn expect_error(stream: &mut TcpStream, sql: &str, sqlstate: &str, status: u8) {
    send_simple_query(stream, sql);
    expect_error_response_with_sqlstate(stream, sqlstate);
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
}

/// 簡易クエリの結果行（`id,body` の連結）とコマンドタグを読む。
pub(crate) fn read_rows(stream: &mut TcpStream, sql: &str, status: u8) -> (Vec<String>, String) {
    send_simple_query(stream, sql);
    let _ = read_row_description(stream);
    let mut rows = Vec::new();
    let tag = loop {
        let (kind, body) = read_message(stream);
        match kind {
            b'D' => rows.push(decode_row(&body)),
            b'C' => {
                break String::from_utf8_lossy(&body)
                    .trim_end_matches('\0')
                    .to_string()
            }
            other => panic!("unexpected message {other}: {sql}"),
        }
    };
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
    (rows, tag)
}

/// DataRow の本体を `a,b` 形式に復号する。
fn decode_row(body: &[u8]) -> String {
    let n = i16::from_be_bytes([body[0], body[1]]) as usize;
    let mut at = 2;
    let mut cells = Vec::new();
    for _ in 0..n {
        let len = i32::from_be_bytes([body[at], body[at + 1], body[at + 2], body[at + 3]]);
        at += 4;
        if len < 0 {
            cells.push("NULL".to_string());
        } else {
            let end = at + len as usize;
            cells.push(String::from_utf8_lossy(&body[at..end]).to_string());
            at = end;
        }
    }
    cells.join(",")
}

pub(crate) fn rows_of(stream: &mut TcpStream, status: u8) -> Vec<String> {
    read_rows(stream, READ1, status).0
}

/// 世界: alice の永続表 `t`（bob・carol も同名の行を持つ）と、各接続の一時表 `tmp1`・`tmp2`（接続ごとに別の行）。
pub(crate) fn seed(alice: &mut TcpStream, bob: &mut TcpStream, carol: &mut TcpStream) {
    expect_tag(
        alice,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'I',
    );
    for (stream, name) in [
        (&mut *alice, "alice"),
        (&mut *bob, "bob"),
        (&mut *carol, "carol"),
    ] {
        expect_tag(
            stream,
            &format!(
                "INSERT INTO t (id, body) VALUES (1, 'perm-{name}') USING OPERATION_ID 'p-{name}';"
            ),
            "INSERT 0 1",
            b'I',
        );
        expect_tag(
            stream,
            "CREATE TEMP TABLE tmp1 (id BIGINT PRIMARY KEY, body TEXT);",
            "CREATE TABLE",
            b'I',
        );
        expect_tag(
            stream,
            "CREATE TEMP TABLE tmp2 (id BIGINT PRIMARY KEY, body TEXT);",
            "CREATE TABLE",
            b'I',
        );
        expect_tag(
            stream,
            &format!("INSERT INTO tmp1 (id, body) VALUES (1, '{name}-a'), (2, '{name}-b'), (3, '{name}-c');"),
            "INSERT 0 3",
            b'I',
        );
        let (x, y) = if name == "alice" {
            ("x", "y")
        } else {
            ("bx", "by")
        };
        expect_tag(
            stream,
            &format!("INSERT INTO tmp2 (id, body) VALUES (1, '{x}'), (2, '{y}');"),
            "INSERT 0 2",
            b'I',
        );
    }
}

pub(crate) fn assert_others_untouched(bob: &mut TcpStream, carol: &mut TcpStream) {
    for (stream, name) in [(bob, "bob"), (carol, "carol")] {
        assert_eq!(
            rows_of(stream, b'I'),
            [
                format!("1,{name}-a"),
                format!("2,{name}-b"),
                format!("3,{name}-c")
            ],
            "{name} temp rows"
        );
        let (perm, _) = read_rows(stream, "SELECT id, body FROM t ORDER BY id;", b'I');
        assert_eq!(perm, [format!("1,perm-{name}")], "{name} permanent rows");
    }
}

/// 簡易クエリ: 各段のコマンドタグ・DataRow・ReadyForQuery（`T`）。ROLLBACK で一時表が戻り、COMMIT で確定する。
/// bob・carol の一時表・永続表は変わらない。
#[test]
fn simple_temp_joined_dml_after_ddl_reports_exact_tags_and_rows() {
    let (core, _g) = new_core();
    let (mut alice, mut bob, mut carol) = connect_three(core);
    seed(&mut alice, &mut bob, &mut carol);

    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut alice, DDL, "ALTER TABLE", b'T');
    expect_tag(&mut alice, &format!("{UPD};"), "UPDATE 2", b'T');
    assert_eq!(
        rows_of(&mut alice, b'T'),
        ["1,x", "2,y", "3,alice-c"],
        "after update"
    );
    expect_tag(&mut alice, &format!("{DEL};"), "DELETE 2", b'T');
    assert_eq!(rows_of(&mut alice, b'T'), ["3,alice-c"], "after delete");
    assert_others_untouched(&mut bob, &mut carol);
    expect_tag(&mut alice, "ROLLBACK;", "ROLLBACK", b'I');
    assert_eq!(
        rows_of(&mut alice, b'I'),
        ["1,alice-a", "2,alice-b", "3,alice-c"],
        "after rollback"
    );
    // DDL も ROLLBACK で戻り、追加列は見えない。
    expect_error(&mut alice, "SELECT extra FROM t;", "42703", b'I');

    // RETURNING つき。DataRow の内容と件数。
    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut alice, DDL, "ALTER TABLE", b'T');
    let (rows, tag) = read_rows(&mut alice, &format!("{UPD_RET};"), b'T');
    assert_eq!(
        (rows.as_slice(), tag.as_str()),
        (&["1,x".to_string(), "2,y".to_string()][..], "UPDATE 2")
    );
    let (rows, tag) = read_rows(&mut alice, &format!("{DEL_RET};"), b'T');
    assert_eq!(
        (rows.as_slice(), tag.as_str()),
        (&["1,x".to_string(), "2,y".to_string()][..], "DELETE 2")
    );
    expect_tag(&mut alice, "COMMIT;", "COMMIT", b'I');
    assert_eq!(rows_of(&mut alice, b'I'), ["3,alice-c"], "after commit");
    assert_others_untouched(&mut bob, &mut carol);
}

pub(crate) fn send_sync(stream: &mut TcpStream) {
    send_length_prefixed_message(stream, b'S', b"");
}

fn send_describe(stream: &mut TcpStream, kind: u8, name: &str) {
    let mut body = vec![kind];
    body.extend_from_slice(name.as_bytes());
    body.push(0);
    send_length_prefixed_message(stream, b'D', &body);
}

fn send_execute_portal(stream: &mut TcpStream) {
    let mut body = vec![0u8];
    body.extend_from_slice(&0i32.to_be_bytes());
    send_length_prefixed_message(stream, b'E', &body);
}

pub(crate) fn ext_parse(stream: &mut TcpStream, name: &str, sql: &str) {
    send_length_prefixed_message(stream, b'P', &parse_body(name, sql, 0));
    let (kind, body) = read_message(stream);
    assert_eq!(
        kind,
        b'1',
        "ParseComplete: {}",
        String::from_utf8_lossy(&body)
    );
}

/// Bind・Describe(P)・Execute・Sync を送り、DataRow の件数・コマンドタグ・`ReadyForQuery`（`T`）を確かめる。
pub(crate) fn bind_execute(
    stream: &mut TcpStream,
    statement: &str,
    returning: bool,
    expected_rows: &[&str],
    tag: &str,
) {
    send_length_prefixed_message(stream, b'B', &bind_body("", statement));
    send_describe(stream, b'P', "");
    send_execute_portal(stream);
    send_sync(stream);
    let (kind, body) = read_message(stream);
    assert_eq!(
        kind,
        b'2',
        "BindComplete: {}",
        String::from_utf8_lossy(&body)
    );
    if returning {
        assert_eq!(read_row_description(stream), ["id", "body"], "{statement}");
    } else {
        let (kind, _) = read_message(stream);
        assert_eq!(kind, b'n', "NoData: {statement}");
    }
    let mut actual_rows = Vec::new();
    for _ in 0..expected_rows.len() {
        let (kind, body) = read_message(stream);
        assert_eq!(kind, b'D', "DataRow: {statement}");
        actual_rows.push(decode_row(&body));
    }
    assert_eq!(actual_rows, expected_rows, "DataRow values: {statement}");
    assert_eq!(read_command_complete(stream), tag, "{statement}");
    assert_eq!(read_ready_for_query_status(stream), b'T', "{statement}");
}

/// 拡張クエリ: DDL の後に Parse した場合と、DDL の前に Parse した文を DDL の後に実行する場合の両方で、タグ・DataRow・状態が
/// 簡易クエリと一致する。
#[test]
fn extended_temp_joined_dml_after_ddl_reports_exact_tags_and_rows() {
    let (core, _g) = new_core();
    let (mut alice, mut bob, mut carol) = connect_three(core);
    seed(&mut alice, &mut bob, &mut carol);

    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    // DDL の前に Parse した文（名前つき）。
    ext_parse(&mut alice, "s_upd", UPD_RET);
    send_sync(&mut alice);
    assert_eq!(read_ready_for_query_status(&mut alice), b'T');
    expect_tag(&mut alice, DDL, "ALTER TABLE", b'T');
    bind_execute(&mut alice, "s_upd", true, &["1,x", "2,y"], "UPDATE 2");
    assert_eq!(
        rows_of(&mut alice, b'T'),
        ["1,x", "2,y", "3,alice-c"],
        "after parsed-before-ddl update"
    );
    // DDL の後に Parse した文。
    ext_parse(&mut alice, "", DEL);
    bind_execute(&mut alice, "", false, &[], "DELETE 2");
    assert_eq!(rows_of(&mut alice, b'T'), ["3,alice-c"], "after delete");
    assert_others_untouched(&mut bob, &mut carol);
    expect_tag(&mut alice, "ROLLBACK;", "ROLLBACK", b'I');
    assert_eq!(
        rows_of(&mut alice, b'I'),
        ["1,alice-a", "2,alice-b", "3,alice-c"],
        "after rollback"
    );
    assert_others_untouched(&mut bob, &mut carol);
}

/// 拒否のまま残る形（永続表との混在・`USING OPERATION_ID`）は `0A000` で Tx を `E` にし、ROLLBACK で `I` に戻る。
/// 拒否の後も一時表・他テナントの行は変わらない。
// intentional: docs/design/explicit-transaction.md
#[test]
fn mixed_and_operation_id_forms_stay_rejected_after_ddl() {
    let (core, _g) = new_core();
    let (mut alice, mut bob, mut carol) = connect_three(core);
    seed(&mut alice, &mut bob, &mut carol);
    for sql in [
        "UPDATE tmp1 SET body = t.body FROM t WHERE tmp1.id = t.id;",
        "DELETE FROM tmp1 USING t WHERE tmp1.id = t.id;",
        "UPDATE tmp1 SET body = tmp2.body FROM tmp2 WHERE tmp1.id = tmp2.id USING OPERATION_ID 'op-1';",
        "DELETE FROM tmp1 USING tmp2 WHERE tmp1.id = tmp2.id USING OPERATION_ID 'op-2';",
    ] {
        expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
        expect_tag(&mut alice, DDL, "ALTER TABLE", b'T');
        expect_error(&mut alice, sql, "0A000", b'E');
        expect_tag(&mut alice, "ROLLBACK;", "ROLLBACK", b'I');
        assert_eq!(
            rows_of(&mut alice, b'I'),
            ["1,alice-a", "2,alice-b", "3,alice-c"],
            "{sql}"
        );
        assert_others_untouched(&mut bob, &mut carol);
    }
}
