//! 持ち越した `WITH HOLD` カーソルが、応答を届けられない・中断 portal の保持行を手放す経路で閉じること
//! （WIRE-27・TASK-347・TASK-348・Issue #4559。設計記録: `docs/design/sql-cursor-with-hold.md` の D2・D6）。
//! どの試験も、別テナントが同名のカーソルを保持したまま、他テナントの非 public の行と存在が届かないことを確かめる。

use crate::legacy_table::LegacyExec;
use crate::with_hold_world::{
    assert_bystander, bystander, ctx, world, Conn, Options, Reply, World, ALICE_VIEW, SELECT_DOCS,
    TENANTS,
};

use engine::sql::mode::SessionState;

/// 他テナントの非 public の親行の id と値。
const FOREIGN_PARENT: &str = "999123";
const FOREIGN_PARENT_NAME: &str = "tb-secret-parent";

fn declare(conn: &mut Conn, name: &str) {
    conn.ok(&format!(
        "DECLARE {name} CURSOR WITH HOLD FOR {SELECT_DOCS}"
    ));
}

/// 前の Tx から持ち越したカーソルを作る。
fn carry(conn: &mut Conn, names: &[&str]) {
    conn.ok("BEGIN");
    for name in names {
        declare(conn, name);
    }
    conn.ok("COMMIT");
}

/// 同名の再宣言が先頭から読めること。
fn redeclare_reads_from_start(conn: &mut Conn) {
    declare(conn, "c");
    conn.fetch("FETCH 1 FROM c", &["1"]);
}

/// `name` の残りを末尾まで読み、`read` 行目より後の [`ALICE_VIEW`] と `added`（後から足した自テナントの行）に一致すること。
fn assert_rest(conn: &mut Conn, name: &str, read: usize, added: &[&str]) {
    let rest = [ALICE_VIEW.get(read..).expect("within view"), added].concat();
    conn.fetch(&format!("FETCH ALL FROM {name}"), &rest);
}

fn finish(conn: Conn, other: Conn) {
    conn.assert_no_foreign_private();
    assert_bystander(other);
}

fn doc_count(world: &World, id: u64) -> usize {
    let mut reader = Conn::open(world, 0);
    let n = reader
        .ok(&format!("SELECT id FROM docs WHERE id = {id} LIMIT 10"))
        .rows
        .len();
    reader.assert_no_foreign_private();
    n
}

fn insert_doc(id: u64) -> String {
    format!(
        "INSERT INTO docs (id, embedding, lang) VALUES ({id}, '[1.0,0.0,0.0]', 'ta-public-{id}') USING OPERATION_ID 'ins-{id}'"
    )
}

/// 遅延 `FOREIGN KEY` の表と、他テナントの非 public の親行を作る。
fn setup_deferred_fk(world: &World) {
    let mut ddl = SessionState::default();
    ddl.allow_ddl();
    for sql in [
        "CREATE TABLE parent_t (name TEXT)",
        "CREATE TABLE child_t (parent_id BIGINT REFERENCES parent_t DEFERRABLE INITIALLY DEFERRED)",
    ] {
        world
            .core
            .execute_sql_in_session_legacy(&ctx("sys"), &mut ddl, sql)
            .expect("ddl");
    }
    let mut session = SessionState::default();
    let seed = format!(
        "INSERT INTO parent_t (id, name) VALUES ({FOREIGN_PARENT}, '{FOREIGN_PARENT_NAME}') USING OPERATION_ID 'parent-b'"
    );
    world
        .core
        .execute_sql_in_session(&ctx("tenant-b"), &mut session, &seed)
        .expect("foreign parent");
    // 親行は実在し、持ち主には読めて他テナントには読めない。
    let select = "SELECT id, name FROM parent_t LIMIT 10";
    let mut owner = Conn::open(world, 1);
    assert_eq!(owner.ok(select).ids(), [FOREIGN_PARENT]);
    assert!(Conn::open(world, 0).ok(select).rows.is_empty());
}

/// どのテナントにも無い親の id。
const ABSENT_PARENT: &str = "888777";

fn child_of(parent: &str, id: u64) -> String {
    format!(
        "INSERT INTO child_t (id, parent_id) VALUES ({id}, {parent}) USING OPERATION_ID 'child-{id}'"
    )
}

fn violating_child() -> String {
    child_of(FOREIGN_PARENT, 1)
}

/// `23503` が不在の親を指した場合と同じ内容で、他テナントの親の値が出ず、子行が残らないこと。
fn assert_fk_rejected(conn: &mut Conn, errors: &[Vec<(u8, String)>]) {
    conn.ok("BEGIN");
    conn.ok(&child_of(ABSENT_PARENT, 2));
    let absent = conn.err("COMMIT", "23503");
    assert_eq!(
        errors, absent.errors,
        "existence of the foreign parent leaks"
    );
    for (_, value) in errors.iter().flatten() {
        assert!(!value.contains(FOREIGN_PARENT), "{value}");
    }
    assert!(!conn.contains(FOREIGN_PARENT_NAME));
    assert!(conn.ok("SELECT id FROM child_t LIMIT 10").rows.is_empty());
}

#[test]
fn may_be_committed_commit_closes_only_the_suspended_cursor() {
    for extended_commit in [false, true] {
        let mut w = world(
            "wire27-abandon-may-be-committed",
            Options {
                sync_commit: true,
                ..Options::default()
            },
        );
        let other = bystander(&w);
        let mut a = Conn::open(&w, 0);
        a.ok("BEGIN");
        a.ok(&insert_doc(600));
        declare(&mut a, "c");
        declare(&mut a, "d");
        a.suspend("p", "FETCH 3 FROM c");
        a.sync();
        w.standby = None;

        let reply = if extended_commit {
            a.parse_bind("done", "COMMIT");
            let reply = a.execute("done", 0);
            assert_eq!(a.sync().status, Some(b'I'));
            reply
        } else {
            let reply = a.query("COMMIT");
            assert_eq!(reply.status, Some(b'I'));
            reply
        };
        assert_eq!(reply.sqlstate(), Some("XX000"), "{:?}", reply.errors);
        assert_eq!(reply.field(b'D'), Some("state=may_be_committed"));

        a.err("FETCH 1 FROM c", "34000");
        a.fetch("FETCH 1 FROM d", &["1"]);
        assert_eq!(doc_count(&w, 600), 1, "commit is durable on the primary");
        redeclare_reads_from_start(&mut a);
        for name in ["c", "d"] {
            assert_rest(&mut a, name, 1, &["600"]);
        }
        finish(a, other);
    }
}

#[test]
fn deferred_fk_commit_failure_closes_the_suspended_carried_cursor() {
    let w = world("wire27-abandon-deferred-fk", Options::default());
    setup_deferred_fk(&w);
    let other = bystander(&w);
    let mut a = Conn::open(&w, 0);
    carry(&mut a, &["c", "d"]);
    a.fetch("FETCH 1 FROM d", &["1"]);
    a.ok("BEGIN");
    a.suspend("p", "FETCH 3 FROM c");
    a.sync();
    a.ok(&violating_child());
    let reply = a.err("COMMIT", "23503");
    assert_eq!(reply.status, Some(b'I'));

    a.err("FETCH 1 FROM c", "34000");
    a.fetch("FETCH 1 FROM d", &["2"]);
    assert_fk_rejected(&mut a, &reply.errors);
    redeclare_reads_from_start(&mut a);
    assert_rest(&mut a, "c", 1, &[]);
    assert_rest(&mut a, "d", 2, &[]);
    finish(a, other);
}

/// 失敗した Tx の中で保持行を手放すメッセージ。
#[derive(Debug, Clone, Copy)]
enum Abandon {
    Execute,
    Sync,
    Rollback,
}

/// 持ち越した `c` を後の Tx の portal `p` で中断し、Sync を挟まず簡易クエリの失敗で `Failed` にする。
fn suspend_then_fail(a: &mut Conn, savepoint: bool) {
    carry(a, &["c"]);
    a.ok("BEGIN");
    if savepoint {
        a.ok("SAVEPOINT sp");
    }
    a.suspend("p", "FETCH 3 FROM c");
    let failed = a.err("SELECT nope FROM docs", "42703");
    assert_eq!(failed.status, Some(b'E'));
}

#[test]
fn failed_tx_paths_close_the_suspended_carried_cursor() {
    for path in [Abandon::Execute, Abandon::Sync, Abandon::Rollback] {
        let w = world("wire27-abandon-failed-tx", Options::default());
        let other = bystander(&w);
        let mut a = Conn::open(&w, 0);
        suspend_then_fail(&mut a, false);
        match path {
            Abandon::Execute => {
                let reply = a.execute("p", 0);
                assert_eq!(reply.sqlstate(), Some("25P02"), "{path:?}");
                assert!(reply.rows.is_empty(), "{path:?}");
                a.sync();
            }
            Abandon::Sync => {
                a.sync();
            }
            Abandon::Rollback => {}
        }
        a.ok("ROLLBACK");
        a.err("FETCH 1 FROM c", "34000");
        redeclare_reads_from_start(&mut a);
        assert_rest(&mut a, "c", 1, &[]);
        finish(a, other);
    }
}

#[test]
fn rollback_to_savepoint_does_not_revive_the_abandoned_cursor() {
    for path in [Abandon::Execute, Abandon::Sync] {
        let w = world("wire27-abandon-savepoint", Options::default());
        let other = bystander(&w);
        let mut a = Conn::open(&w, 0);
        suspend_then_fail(&mut a, true);
        if let Abandon::Execute = path {
            assert_eq!(a.execute("p", 0).sqlstate(), Some("25P02"), "{path:?}");
        }
        a.sync();
        a.ok("ROLLBACK TO sp");
        a.err("FETCH 1 FROM c", "34000");
        a.ok("ROLLBACK");
        a.err("FETCH 1 FROM c", "34000");
        redeclare_reads_from_start(&mut a);
        assert_rest(&mut a, "c", 1, &[]);
        finish(a, other);
    }
}

#[test]
fn portal_surviving_sync_closes_the_cursor_after_rollback() {
    let w = world("wire27-abandon-across-sync", Options::default());
    let other = bystander(&w);
    let mut a = Conn::open(&w, 0);
    carry(&mut a, &["c"]);
    a.ok("BEGIN");
    a.suspend("p", "FETCH 3 FROM c");
    a.sync();
    a.err("SELECT nope FROM docs", "42703");
    a.ok("ROLLBACK");
    a.err("FETCH 1 FROM c", "34000");
    redeclare_reads_from_start(&mut a);
    assert_rest(&mut a, "c", 1, &[]);
    finish(a, other);
}

/// 複数文の暗黙 Tx で、途中の `FETCH` は届き、最後の `FETCH` の応答がエラーになる。
/// 閉じるのは最後の文が動かした `c` だけ。
fn assert_only_final_fetch_cursor_closed(a: &mut Conn, write: &str, code: &str) -> Reply {
    let reply = a.query(&format!("{write}; FETCH 1 FROM d; FETCH 1 FROM c"));
    assert_eq!(reply.sqlstate(), Some(code), "{:?}", reply.errors);
    assert_eq!(reply.ids(), ["1"], "only the response of d is delivered");
    assert_eq!(reply.status, Some(b'I'));
    a.err("FETCH 1 FROM c", "34000");
    a.fetch("FETCH 1 FROM d", &["2"]);
    a.fetch("FETCH 1 FROM e", &["1"]);
    reply
}

#[test]
fn implicit_tx_commit_failure_closes_only_the_cursor_of_the_final_statement() {
    let w = world("wire27-abandon-implicit-fk", Options::default());
    setup_deferred_fk(&w);
    let other = bystander(&w);
    let mut a = Conn::open(&w, 0);
    carry(&mut a, &["c", "d", "e"]);
    let reply = assert_only_final_fetch_cursor_closed(&mut a, &violating_child(), "23503");
    assert_fk_rejected(&mut a, &reply.errors);
    redeclare_reads_from_start(&mut a);
    assert_rest(&mut a, "c", 1, &[]);
    assert_rest(&mut a, "d", 2, &[]);
    assert_rest(&mut a, "e", 1, &[]);
    finish(a, other);
}

#[test]
fn implicit_tx_may_be_committed_closes_only_the_cursor_of_the_final_statement() {
    let mut w = world(
        "wire27-abandon-implicit-sync",
        Options {
            sync_commit: true,
            ..Options::default()
        },
    );
    let other = bystander(&w);
    let mut a = Conn::open(&w, 0);
    carry(&mut a, &["c", "d", "e"]);
    // 書き込みを含む暗黙 Tx の開始は OID の予約を commit することがある。確認が届くうちに済ませ、
    // 失敗させる対象を最後の文の commit だけにする。
    a.ok(&format!(
        "{}; SELECT id FROM docs WHERE id = 1 LIMIT 1",
        insert_doc(599)
    ));
    w.standby = None;
    assert_only_final_fetch_cursor_closed(&mut a, &insert_doc(601), "XX000");
    assert_eq!(doc_count(&w, 601), 1, "commit is durable on the primary");
    redeclare_reads_from_start(&mut a);
    assert_rest(&mut a, "c", 1, &["599", "601"]);
    assert_rest(&mut a, "d", 2, &[]);
    assert_rest(&mut a, "e", 1, &[]);
    finish(a, other);
}

/// 中断 portal の保持行の上限（接続全体で 16 MiB）を超える `FETCH` の形。
const BIG_ROWS: u64 = 11;
const BIG_DECLARE: &str = "SELECT id, lang FROM big ORDER BY id LIMIT 11";

fn big_world(label: &str) -> World {
    let w = world(
        label,
        Options {
            big_rows: BIG_ROWS,
            ..Options::default()
        },
    );
    // 陽性対照: 他テナントの非 public の行は `big` に実在し、持ち主には読める。
    for (tenant, id) in [(1, "1"), (2, "5")] {
        let mut owner = Conn::open(&w, tenant);
        let reply = owner.ok("SELECT id, lang FROM big ORDER BY id LIMIT 100");
        assert_eq!(reply.ids(), [id], "tenant {}", TENANTS[tenant].0);
        assert!(owner.contains(&format!("{}-secret-big", TENANTS[tenant].3)));
    }
    w
}

fn carry_big_and_small(a: &mut Conn) {
    a.ok("BEGIN");
    a.ok(&format!("DECLARE c CURSOR WITH HOLD FOR {BIG_DECLARE}"));
    declare(a, "d");
    a.ok("COMMIT");
}

/// 別 portal で約 10 MB を保持させてから、残り 8 行を保持する `FETCH` を中断させる（`54000`）。
fn overflow_retained_rows(a: &mut Conn) {
    a.suspend("fill", BIG_DECLARE);
    a.parse_bind("p", "FETCH 9 FROM c");
    let reply = a.execute("p", 1);
    assert_eq!(reply.sqlstate(), Some("54000"), "{:?}", reply.errors);
    assert!(reply.rows.is_empty(), "no row before the error");
}

#[test]
fn retained_row_overflow_closes_the_carried_cursor_when_idle() {
    let w = big_world("wire27-abandon-overflow-idle");
    let other = bystander(&w);
    let mut a = Conn::open(&w, 0);
    carry_big_and_small(&mut a);
    overflow_retained_rows(&mut a);
    assert_eq!(a.sync().status, Some(b'I'));
    a.err("FETCH 1 FROM c", "34000");
    a.fetch("FETCH 1 FROM d", &["1"]);
    assert_rest(&mut a, "d", 1, &[]);
    finish(a, other);
}

#[test]
fn retained_row_overflow_closes_the_carried_cursor_in_a_failed_tx() {
    let w = big_world("wire27-abandon-overflow-tx");
    let other = bystander(&w);
    let mut a = Conn::open(&w, 0);
    carry_big_and_small(&mut a);
    a.ok("BEGIN");
    overflow_retained_rows(&mut a);
    assert_eq!(a.sync().status, Some(b'E'));
    a.err("FETCH 1 FROM c", "25P02");
    a.ok("ROLLBACK");
    a.err("FETCH 1 FROM c", "34000");
    a.fetch("FETCH 1 FROM d", &["1"]);
    assert_rest(&mut a, "d", 1, &[]);
    finish(a, other);
}

#[test]
fn retained_rows_within_the_limit_resume_without_gaps() {
    let w = big_world("wire27-abandon-overflow-control");
    let other = bystander(&w);
    let mut a = Conn::open(&w, 0);
    carry_big_and_small(&mut a);
    a.ok("BEGIN");
    a.parse_bind("p", "FETCH 9 FROM c");
    let first = a.execute("p", 1);
    assert_eq!(first.ids(), ["1"], "{:?}", first.errors);
    let rest = a.execute("p", 0);
    let ids: Vec<String> = (2..=9u64).map(|n| n.to_string()).collect();
    assert_eq!(rest.ids(), ids, "{:?}", rest.errors);
    a.sync();
    a.ok("COMMIT");
    a.fetch("FETCH 1 FROM c", &["10"]);
    a.fetch("FETCH ALL FROM c", &["11"]);
    assert_rest(&mut a, "d", 0, &[]);
    finish(a, other);
}
