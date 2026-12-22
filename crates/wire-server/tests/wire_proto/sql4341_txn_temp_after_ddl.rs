//! DDL を積んだ明示 Tx の一時表だけの文と、権限系の DDL の後の一時表の `COPY` を、生バイトの wire クライアント越しに固定する
//! 結合テスト（Issue #4341。SQL-80・WIRE-17・WIRE-20 のポインタ。engine 側のオラクルは `sql4341_temp_after_ddl`。設計記録:
//! `docs/design/explicit-transaction.md` の「#4341 の実装記録」）。世界と補助は `sql3970_txn_temp_joined_dml` を使う。

use std::net::TcpStream;

use crate::common::*;
use crate::sql3970_txn_temp_joined_dml::{
    assert_others_untouched, bind_execute, connect_three, expect_error, expect_tag, ext_parse,
    new_core, rows_of, seed, send_sync,
};

/// 名前が消える DDL の往復（`removed`）。
const REMOVED: [&str; 2] = [
    "ALTER TABLE t RENAME TO t_rn;",
    "ALTER TABLE t_rn RENAME TO t;",
];
const SEEDED: [&str; 3] = ["1,alice-a", "2,alice-b", "3,alice-c"];

fn removed(stream: &mut TcpStream) {
    for sql in REMOVED {
        expect_tag(stream, sql, "ALTER TABLE", b'T');
    }
}

/// `COPY ... FROM STDIN` を開始し、データを送って完了タグと状態を確かめる。
fn copy_from(stream: &mut TcpStream, data: &[u8], tag: &str, status: u8) {
    let (kind, body) = read_message(stream);
    assert_eq!(
        kind,
        b'G',
        "CopyInResponse: {}",
        String::from_utf8_lossy(&body)
    );
    send_length_prefixed_message(stream, b'd', data);
    send_length_prefixed_message(stream, b'c', b"");
    assert_eq!(read_command_complete(stream), tag);
    assert_eq!(read_ready_for_query_status(stream), status);
}

fn copy_to(stream: &mut TcpStream, rows: usize) {
    send_simple_query(stream, "COPY tmp1 TO STDOUT;");
    let (kind, body) = read_message(stream);
    assert_eq!(
        kind,
        b'H',
        "CopyOutResponse: {}",
        String::from_utf8_lossy(&body)
    );
    let mut data_rows = 0;
    loop {
        match read_message(stream).0 {
            b'd' => data_rows += 1,
            b'c' => break,
            other => panic!("unexpected message {}", other as char),
        }
    }
    assert_eq!(data_rows, rows);
    assert_eq!(read_command_complete(stream), format!("COPY {rows}"));
    assert_eq!(read_ready_for_query_status(stream), b'T');
}

#[test]
fn simple_and_extended_temp_statements_after_removed_ddl_are_accepted() {
    let (core, _g) = new_core();
    let (mut alice, mut bob, mut carol) = connect_three(core);
    seed(&mut alice, &mut bob, &mut carol);

    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    // DDL の前に Parse した文（名前つき）。
    ext_parse(&mut alice, "s_sel", "SELECT id, body FROM tmp1 ORDER BY id");
    send_sync(&mut alice);
    assert_eq!(read_ready_for_query_status(&mut alice), b'T');
    removed(&mut alice);
    bind_execute(&mut alice, "s_sel", true, &SEEDED, "SELECT 3");
    expect_tag(
        &mut alice,
        "UPDATE tmp1 SET body = 'z' WHERE id = 1;",
        "UPDATE 1",
        b'T',
    );
    // DDL の後に Parse した文。
    ext_parse(&mut alice, "", "DELETE FROM tmp1 WHERE id = 2");
    bind_execute(&mut alice, "", false, &[], "DELETE 1");
    assert_eq!(rows_of(&mut alice, b'T'), ["1,z", "3,alice-c"]);
    assert_others_untouched(&mut bob, &mut carol);
    expect_tag(&mut alice, "ROLLBACK;", "ROLLBACK", b'I');
    assert_eq!(rows_of(&mut alice, b'I'), SEEDED);
    assert_others_untouched(&mut bob, &mut carol);
}

#[test]
fn simple_temp_copy_after_role_ddl_is_accepted() {
    let (core, _g) = new_core();
    let (mut alice, mut bob, mut carol) = connect_three(core);
    seed(&mut alice, &mut bob, &mut carol);

    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut alice, "CREATE ROLE rx;", "CREATE ROLE", b'T');
    send_simple_query(&mut alice, "COPY tmp1 (id, body) FROM STDIN;");
    copy_from(&mut alice, b"4\td\n", "COPY 1", b'T');
    copy_to(&mut alice, 4);
    assert_others_untouched(&mut bob, &mut carol);
    expect_tag(&mut alice, "COMMIT;", "COMMIT", b'I');
    assert_eq!(rows_of(&mut alice, b'I').len(), 4);
    assert_others_untouched(&mut bob, &mut carol);
}

/// 複数文の暗黙トランザクション（末尾が `COPY`。WIRE-20）: 権限系の DDL と一時表の `COPY` が 1 つの単位になる。
#[test]
fn implicit_transaction_message_accepts_temp_copy_after_role_ddl() {
    let (core, _g) = new_core();
    let (mut alice, mut bob, mut carol) = connect_three(core);
    seed(&mut alice, &mut bob, &mut carol);

    send_simple_query(
        &mut alice,
        "CREATE ROLE ry; COPY tmp1 (id, body) FROM STDIN;",
    );
    assert_eq!(read_command_complete(&mut alice), "CREATE ROLE");
    copy_from(&mut alice, b"4\td\n", "COPY 1", b'I');
    assert_eq!(rows_of(&mut alice, b'I').len(), 4);
    assert_others_untouched(&mut bob, &mut carol);
}

/// `removed` の後の一時表の `COPY` は閉じたまま（固定文言の `0A000`。Tx は `E`）。
// tracked: #3533
#[test]
fn temp_copy_after_removed_ddl_stays_rejected() {
    let (core, _g) = new_core();
    let (mut alice, mut bob, mut carol) = connect_three(core);
    seed(&mut alice, &mut bob, &mut carol);

    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    removed(&mut alice);
    expect_error(&mut alice, "COPY tmp1 TO STDOUT;", "0A000", b'E');
    expect_tag(&mut alice, "ROLLBACK;", "ROLLBACK", b'I');
    assert_eq!(rows_of(&mut alice, b'I'), SEEDED);
    assert_others_untouched(&mut bob, &mut carol);
}
