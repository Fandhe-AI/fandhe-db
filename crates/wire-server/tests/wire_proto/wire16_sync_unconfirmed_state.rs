//! 同期レプリケーションの確認が取れない状態で、応答の `state`・`ReadyForQuery` の状態バイト・行の有無が
//! 一致すること（WIRE-16・WIRE-11・ERR-5・RECOVER-15・Issue #4570）。
//! OID の予約が済んでいると再現しないため、試験ごとに新しい world を使う。

use crate::common;
use crate::with_hold_world::{world, Conn, Options, Reply, World};

fn unconfirmed(label: &str, ddl: bool) -> World {
    let mut w = confirmed(label, ddl);
    w.standby = None;
    w
}

fn confirmed(label: &str, ddl: bool) -> World {
    world(
        label,
        Options {
            sync_commit: true,
            ddl,
            ..Options::default()
        },
    )
}

fn insert(id: u64, op: &str) -> String {
    format!(
        "INSERT INTO docs (id, embedding, lang) VALUES ({id}, '[1.0,0.0,0.0]', 'ta-public-{id}') USING OPERATION_ID '{op}'"
    )
}

const SELECT_ONE: &str = "SELECT id FROM docs WHERE id = 2 LIMIT 1";

/// 別接続で読んだ `id` の行数。
fn count(w: &World, tenant: usize, id: u64) -> usize {
    let mut reader = Conn::open(w, tenant);
    let n = reader
        .ok(&format!("SELECT id FROM docs WHERE id = {id} LIMIT 10"))
        .rows
        .len();
    reader.assert_no_foreign_private();
    n
}

/// `may_be_committed` のエラー 1 件と、状態バイト `I`。
fn assert_may_be_committed(reply: &Reply) {
    assert_eq!(reply.sqlstate(), Some("XX000"), "{:?}", reply.errors);
    assert_eq!(reply.errors.len(), 1, "{:?}", reply.errors);
    assert_eq!(reply.field(b'D'), Some("state=may_be_committed"));
    assert_eq!(reply.status, Some(b'I'));
}

/// 本来のエラー（`code`）で、`may_be_committed` を付けず、状態バイトが `I`。
fn assert_not_committed(reply: &Reply, code: &str) {
    assert_eq!(reply.sqlstate(), Some(code), "{:?}", reply.errors);
    assert_eq!(reply.errors.len(), 1, "{:?}", reply.errors);
    assert_eq!(reply.field(b'D'), None);
    assert_eq!(reply.status, Some(b'I'));
}

/// `sql` が最後の commit だけ確認できず、行が残る。
fn assert_final_commit_unconfirmed(label: &str, sql: &str) {
    let w = unconfirmed(label, false);
    let mut a = Conn::open(&w, 0);
    let reply = a.query(sql);
    assert_may_be_committed(&reply);
    assert!(reply.kinds.contains(&b'C'), "earlier statements completed");
    assert_eq!(count(&w, 0, 601), 1);
    a.assert_no_foreign_private();
}

#[test]
fn insert_then_select_reports_the_final_commit() {
    assert_final_commit_unconfirmed(
        "wire16-unconfirmed-is",
        &format!("{}; {SELECT_ONE}", insert(601, "a")),
    );
}

#[test]
fn leading_read_does_not_report_an_internal_commit() {
    assert_final_commit_unconfirmed(
        "wire16-unconfirmed-sis",
        &format!("{SELECT_ONE}; {}; {SELECT_ONE}", insert(601, "a")),
    );
}

#[test]
fn leading_copy_out_does_not_report_an_internal_commit() {
    assert_final_commit_unconfirmed(
        "wire16-unconfirmed-copy",
        &format!("COPY docs TO STDOUT; {}; {SELECT_ONE}", insert(601, "a")),
    );
}

#[test]
fn failing_first_statement_keeps_its_own_error() {
    let w = unconfirmed("wire16-unconfirmed-dup", false);
    let mut a = Conn::open(&w, 0);
    let reply = a.query(&format!("{}; {SELECT_ONE}", insert(2, "dup")));
    assert_not_committed(&reply, "23505");
    assert_eq!(count(&w, 0, 2), 1);
    a.assert_no_foreign_private();
}

#[test]
fn failing_later_statement_keeps_its_own_error_and_rolls_back() {
    let w = unconfirmed("wire16-unconfirmed-later", false);
    let mut a = Conn::open(&w, 0);
    let reply = a.query(&format!(
        "{}; SELECT nope FROM docs LIMIT 1",
        insert(601, "a")
    ));
    assert_not_committed(&reply, "42703");
    assert_eq!(count(&w, 0, 601), 0);
    a.assert_no_foreign_private();
}

#[test]
fn extended_query_insert_reports_only_at_sync() {
    let w = unconfirmed("wire16-unconfirmed-extended", false);
    let mut a = Conn::open(&w, 0);
    a.parse_bind("s", &insert(601, "a"));
    let executed = a.execute("s", 0);
    assert_eq!(executed.kinds, b"C", "{:?}", executed.errors);
    assert_may_be_committed(&a.sync());
    assert_eq!(count(&w, 0, 601), 1);
    a.assert_no_foreign_private();
}

#[test]
fn extended_query_read_then_insert_reports_at_sync() {
    let w = unconfirmed("wire16-unconfirmed-extended-read", false);
    let mut a = Conn::open(&w, 0);
    a.parse_bind("r", SELECT_ONE);
    a.parse_bind("s", &insert(601, "a"));
    let read = a.execute("r", 0);
    assert_eq!(read.kinds, b"DC", "{:?}", read.errors);
    let executed = a.execute("s", 0);
    assert_eq!(executed.kinds, b"C", "{:?}", executed.errors);
    assert_may_be_committed(&a.sync());
    assert_eq!(count(&w, 0, 601), 1);
    a.assert_no_foreign_private();
}

#[test]
fn extended_query_failing_first_execute_keeps_its_own_error() {
    let w = unconfirmed("wire16-unconfirmed-extended-dup", false);
    let mut a = Conn::open(&w, 0);
    a.parse_bind("dup", &insert(2, "dup"));
    a.parse_bind("next", &insert(601, "a"));
    let failed = a.execute("dup", 0);
    assert_eq!(failed.sqlstate(), Some("23505"), "{:?}", failed.errors);
    assert_eq!(failed.errors.len(), 1, "{:?}", failed.errors);
    assert_eq!(failed.field(b'D'), None);
    // エラー後の Execute は Sync まで読み捨てられる。
    a.send(b'E', &common::execute_body("next", 0));
    let synced = a.sync();
    assert_eq!(synced.kinds, b"Z", "{:?}", synced.errors);
    assert_eq!(synced.status, Some(b'I'));
    assert_eq!(count(&w, 0, 2), 1);
    assert_eq!(count(&w, 0, 601), 0);
    a.assert_no_foreign_private();
}

#[test]
fn extended_query_in_explicit_tx_reports_at_commit() {
    let w = unconfirmed("wire16-unconfirmed-extended-commit", true);
    let mut a = Conn::open(&w, 0);
    a.ok("BEGIN");
    a.parse_bind("t", "CREATE TABLE extra (name TEXT)");
    let created = a.execute("t", 0);
    assert_eq!(created.kinds, b"C", "{:?}", created.errors);
    a.parse_bind("s", &insert(601, "a"));
    let executed = a.execute("s", 0);
    assert_eq!(executed.kinds, b"C", "{:?}", executed.errors);
    let synced = a.sync();
    assert_eq!(synced.kinds, b"Z", "{:?}", synced.errors);
    assert_eq!(synced.status, Some(b'T'));
    assert_may_be_committed(&a.query("COMMIT"));
    assert_eq!(count(&w, 0, 601), 1);
    a.assert_no_foreign_private();
}

#[test]
fn explicit_tx_reports_at_commit() {
    let w = unconfirmed("wire16-unconfirmed-commit", true);
    let mut a = Conn::open(&w, 0);
    a.ok("BEGIN");
    let created = a.ok("CREATE TABLE extra (name TEXT)");
    assert_eq!(created.status, Some(b'T'));
    assert_eq!(a.ok(&insert(601, "a")).status, Some(b'T'));
    assert_may_be_committed(&a.query("COMMIT"));
    assert_eq!(count(&w, 0, 601), 1);
    a.assert_no_foreign_private();
}

#[test]
fn explicit_tx_rollback_leaves_nothing() {
    let w = unconfirmed("wire16-unconfirmed-rollback", true);
    let mut a = Conn::open(&w, 0);
    a.ok("BEGIN");
    a.ok("CREATE TABLE extra (name TEXT)");
    a.ok(&insert(601, "a"));
    assert_eq!(a.ok("ROLLBACK").status, Some(b'I'));
    assert_eq!(count(&w, 0, 601), 0);
    a.assert_no_foreign_private();
}

#[test]
fn autocommit_ddl_keeps_its_own_error() {
    let w = unconfirmed("wire16-unconfirmed-ddl", true);
    let mut a = Conn::open(&w, 0);
    let reply = a.query("CREATE POLICY p1 ON missing_t USING (lang = 'x')");
    assert_not_committed(&reply, "42P01");
    a.assert_no_foreign_private();
}

/// 書き込みロックが残らないことの回帰の固定（別接続の commit も確認できないため `may_be_committed`）。
#[test]
fn write_lock_is_released_for_another_tenant() {
    let w = unconfirmed("wire16-unconfirmed-lock", false);
    let mut a = Conn::open(&w, 0);
    assert_may_be_committed(&a.query(&format!("{}; {SELECT_ONE}", insert(601, "a"))));
    let mut b = Conn::open(&w, 1);
    assert_may_be_committed(&b.query(&insert(701, "b")));
    assert_eq!(count(&w, 1, 701), 1);
    a.assert_no_foreign_private();
    b.assert_no_foreign_private();
}

#[test]
fn single_insert_still_reports_may_be_committed() {
    let w = unconfirmed("wire16-unconfirmed-single", false);
    let mut a = Conn::open(&w, 0);
    assert_may_be_committed(&a.query(&insert(601, "a")));
    assert_eq!(count(&w, 0, 601), 1);
    a.assert_no_foreign_private();
}

#[test]
fn confirmed_multi_statement_succeeds() {
    let w = confirmed("wire16-confirmed", false);
    let mut a = Conn::open(&w, 0);
    let reply = a.ok(&format!("{}; {SELECT_ONE}", insert(601, "a")));
    assert_eq!(reply.status, Some(b'I'));
    assert_eq!(count(&w, 0, 601), 1);
    a.assert_no_foreign_private();
}
