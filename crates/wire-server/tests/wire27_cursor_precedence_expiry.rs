//! 期限切れの後の拡張クエリのメッセージが `54000` を 1 回だけ返し、次は `25P02` になること（WIRE-27・
//! TASK-348・Issue #4559。設計記録: `docs/design/sql-cursor-with-hold.md` の D2 の優先順位の行 1・2）。
//! sleep に依存するため束ねず単独で置く。

#[path = "common/mod.rs"]
mod common;
#[path = "../../engine/src/test_util/temp_db.rs"]
mod temp_db;
#[path = "common/with_hold_world.rs"]
mod with_hold_world;

use std::time::Duration;

use engine::sql::transaction::TransactionLimits;
use with_hold_world::{
    assert_bystander, bystander, world, Conn, Options, Reply, World, ALICE_VIEW, SELECT_DOCS,
};

/// 上限の内側で終わるべき操作が、混雑した CI でも期限に当たらない長さにする。
const MAX_DURATION: Duration = Duration::from_secs(2);

fn setup(label: &str) -> (World, Conn, Conn) {
    let w = world(
        label,
        Options {
            limits: Some(TransactionLimits {
                max_duration: MAX_DURATION,
                max_statements: 1_000,
            }),
            ..Options::default()
        },
    );
    let other = bystander(&w);
    let mut a = Conn::open(&w, 0);
    a.ok(&format!("DECLARE c CURSOR WITH HOLD FOR {SELECT_DOCS}"));
    (w, a, other)
}

fn expire() {
    std::thread::sleep(MAX_DURATION + Duration::from_millis(500));
}

/// 対象のメッセージを 2 回送り、`54000` の次が `25P02` で、持ち越したカーソルが位置を保って残ること。
fn assert_reported_once(a: &mut Conn, other: Conn, send: impl Fn(&mut Conn) -> Reply) {
    for code in ["54000", "25P02"] {
        let reply = send(a);
        assert_eq!(reply.sqlstate(), Some(code), "{:?}", reply.errors);
        assert!(reply.rows.is_empty());
        assert_eq!(a.sync().status, Some(b'E'));
    }
    a.ok("ROLLBACK");
    a.fetch("FETCH 1 FROM c", &["1"]);
    a.fetch("FETCH ALL FROM c", &ALICE_VIEW[1..]);
    a.assert_no_foreign_private();
    assert_bystander(other);
}

/// 1 メッセージを送り、エラー応答を 1 件読む。
fn send_expecting_error(a: &mut Conn, kind: u8, body: &[u8]) -> Reply {
    a.send(kind, body);
    let (k, body) = a.recv();
    assert_eq!(k, b'E', "expected ErrorResponse");
    let code = body
        .split(|b| *b == 0)
        .find_map(|f| f.strip_prefix(b"C"))
        .map(|v| String::from_utf8_lossy(v).into_owned())
        .expect("sqlstate");
    Reply {
        errors: vec![vec![(b'C', code)]],
        ..Reply::default()
    }
}

#[test]
fn parse_after_expiry_reports_54000_once() {
    let (_w, mut a, other) = setup("wire27-expiry-parse");
    a.ok("BEGIN");
    expire();
    assert_reported_once(&mut a, other, |a| {
        send_expecting_error(a, b'P', &common::parse_body("sf", "FETCH 1 FROM c", 0))
    });
}

#[test]
fn bind_after_expiry_reports_54000_once() {
    let (_w, mut a, other) = setup("wire27-expiry-bind");
    a.parse("sf", "FETCH 1 FROM c");
    a.sync();
    a.ok("BEGIN");
    expire();
    assert_reported_once(&mut a, other, |a| {
        send_expecting_error(a, b'B', &common::bind_body("pf", "sf"))
    });
}

#[test]
fn bind_of_empty_statement_after_expiry_reports_54000_once() {
    let (_w, mut a, other) = setup("wire27-expiry-bind-empty");
    a.parse("se", "");
    a.sync();
    a.ok("BEGIN");
    expire();
    assert_reported_once(&mut a, other, |a| {
        send_expecting_error(a, b'B', &common::bind_body("pe", "se"))
    });
}

#[test]
fn execute_after_expiry_reports_54000_once() {
    let (_w, mut a, other) = setup("wire27-expiry-execute");
    a.parse("sf", "FETCH 1 FROM c");
    a.sync();
    a.ok("BEGIN");
    a.bind("pf", "sf");
    a.sync();
    expire();
    assert_reported_once(&mut a, other, |a| a.execute("pf", 0));
}

#[test]
fn expiry_with_a_suspended_portal_closes_the_cursor() {
    let (_w, mut a, other) = setup("wire27-expiry-suspended");
    a.ok("BEGIN");
    a.suspend("p", "FETCH 3 FROM c");
    a.sync();
    expire();
    // ROLLBACK の前に期限切れを観測する（ROLLBACK だけでも portal の破棄で 34000 になるため）。
    a.err("SELECT id FROM docs LIMIT 1", "54000");
    // portal が残っていれば重複名で拒否される。Sync より前の BindComplete は破棄済みであることを示す。
    a.parse("rb", "ROLLBACK");
    a.bind("p", "rb");
    a.sync();
    // 失敗状態では、破棄済みの portal の Describe も 25P02。
    let described = send_expecting_error(&mut a, b'D', b"Pp\0");
    assert_eq!(described.sqlstate(), Some("25P02"));
    a.sync();
    a.ok("ROLLBACK");
    a.err("FETCH 1 FROM c", "34000");
    a.ok(&format!("DECLARE c CURSOR WITH HOLD FOR {SELECT_DOCS}"));
    a.fetch("FETCH ALL FROM c", &ALICE_VIEW);
    a.assert_no_foreign_private();
    assert_bystander(other);
}
