//! 同じ Tx で `CREATE SCHEMA s` の配下へ表・型を作った後の境界（SQL-80・TABLE-27 のポインタ、Issue #3749。親 #3700）の結合テスト。
//! 作成後の簡易クエリは受理し（Issue #4032）、拡張クエリ・列挙外の DDL は固定文言の `0A000` で閉じること、
//! 巻き戻し（ROLLBACK・`ROLLBACK TO`・内部 ID の再利用）、越境（alice・bob・carol）と未コミットの不可視性を固定する。

use crate::sql3748_common::{
    auto, base_world, read, session_for, tx_as, tx_ok, verdict, wire_ext, Entry,
};

const T_DEF: &str = "(id BIGINT PRIMARY KEY, body TEXT)";
const FIXED: &str = "0A000|not supported inside an explicit transaction: this statement is not supported after SCHEMA DDL inside a transaction block yet";

/// 作成後も簡易クエリで閉じる DDL。存在しない名前を含め、文言が対象の有無で変わらないことも見る。
const SIMPLE_CLOSED: &[&str] = &[
    "DROP TABLE t",
    "DROP TABLE nosuch_x",
    "ALTER TABLE t ADD COLUMN c INT",
    "ALTER TABLE nosuch_x ADD COLUMN c INT",
    "CREATE INDEX ix_x ON t (body)",
    "CREATE VIEW vv AS SELECT id FROM t",
];

/// 作成後に拡張クエリで閉じる後続文。修飾・未修飾・`public`・存在しない名前を並べる。
const CLOSED: &[&str] = &[
    "SELECT id, body FROM t ORDER BY id",
    "SELECT id, body FROM s.t",
    "DROP TABLE t",
    "DROP TABLE nosuch_x",
    "ALTER TABLE t ADD COLUMN c INT",
    "ALTER TABLE nosuch_x ADD COLUMN c INT",
    "INSERT INTO t (id, body) VALUES (50, 'x')",
    "INSERT INTO s.t (id, body) VALUES (50, 'x')",
    "UPDATE t SET body = 'x'",
    "DELETE FROM t WHERE id = 1",
    "TRUNCATE t",
    "EXPLAIN SELECT id FROM t",
    "INSERT INTO t (id, body) SELECT id, body FROM s0.t",
    "CREATE INDEX ix_x ON t (body)",
    "CREATE VIEW vv AS SELECT id FROM t",
];

/// `n` 個の作成を済ませた Tx を返す。
macro_rules! populated_tx {
    ($core:ident, $s:ident, $txn:ident, $label:expr, $ddl:expr) => {
        let ($core, _g) = base_world($label, true);
        let mut $s = session_for("alice");
        let mut $txn = $core.new_session_transaction();
        tx_ok(&$core, &mut $s, &mut $txn, "BEGIN");
        tx_ok(&$core, &mut $s, &mut $txn, "CREATE SCHEMA s");
        tx_ok(&$core, &mut $s, &mut $txn, $ddl);
    };
}

/// 表・型を作った後の拡張クエリ（と簡易クエリの DDL）は固定文言の `0A000`。文言は対象の有無に依らず同一で、内部キー `#<id>` を含まない。
// tracked: #4033
#[test]
fn statements_after_populating_the_new_schema_are_closed_with_a_fixed_message() {
    for ddl in [
        format!("CREATE TABLE s.t {T_DEF}"),
        "CREATE TYPE s.e AS ENUM ('a')".to_string(),
    ] {
        for entry in [Entry::Simple, Entry::Extended] {
            let list: &[&str] = if entry == Entry::Simple {
                SIMPLE_CLOSED
            } else {
                CLOSED
            };
            for stmt in list {
                // 型だけを作った Tx には `s.t` が無い（存在しない対象の名前解決の失敗は閉じる判定より先に返る）。
                if ddl.contains("TYPE") && stmt.contains("s.t") {
                    continue;
                }
                populated_tx!(core, s, txn, "sql3749-closed", &ddl);
                let r = match entry {
                    Entry::Simple => tx_as(&core, "alice", &mut s, &mut txn, stmt),
                    Entry::Extended => wire_ext(&core, "alice", &mut s, &mut txn, stmt),
                };
                let v = verdict(&r);
                assert!(v.starts_with(FIXED), "{entry:?} {ddl}: {stmt}: {v}");
                assert!(!v.contains('#'), "{v}");
            }
        }
    }
}

/// 作成の前後とも簡易クエリは受理し、作成の後は `search_path` の先頭の `s` へ解決される。拡張クエリは作成の後だけ閉じる。
// tracked: #4033
#[test]
fn the_gate_closes_only_after_the_first_creation() {
    let (core, _g) = base_world("sql3749-gate", true);
    let mut s = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s");
    tx_ok(&core, &mut s, &mut txn, "SELECT id FROM t");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        &format!("CREATE TABLE s.t {T_DEF}"),
    );
    let v = verdict(&tx_as(&core, "alice", &mut s, &mut txn, "SELECT id FROM t"));
    assert_eq!(v, "rows [[SignedInteger(1)], [SignedInteger(2)]]");
    tx_ok(&core, &mut s, &mut txn, "SET search_path TO s, public");
    let v = verdict(&tx_as(&core, "alice", &mut s, &mut txn, "SELECT id FROM t"));
    assert_eq!(v, "rows []");
    let v = verdict(&wire_ext(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "SELECT id FROM t",
    ));
    assert!(v.starts_with(FIXED), "{v}");
}

/// 作成の後の簡易クエリの DML は `s` へ向かい、`public`・既存 SCHEMA の行は変わらず、`SET`・`SHOW`・SCHEMA の DDL・追加の作成は通る。
#[test]
fn the_closed_gate_leaves_other_rows_untouched_and_keeps_creations_open() {
    let (core, _g) = base_world("sql3749-untouched", true);
    let before_t = read(&core, "alice", "SELECT id, body FROM t ORDER BY id");
    let before_s0 = read(&core, "alice", "SELECT id, body FROM s0.t ORDER BY id");
    let mut s = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        &format!("CREATE TABLE s.t {T_DEF}"),
    );
    tx_ok(&core, &mut s, &mut txn, "SET search_path TO s, public");
    for stmt in [
        "INSERT INTO t (id, body) VALUES (9, 'z')",
        "UPDATE t SET body = 'q'",
    ] {
        tx_ok(&core, &mut s, &mut txn, "SAVEPOINT b");
        let v = verdict(&wire_ext(&core, "alice", &mut s, &mut txn, stmt));
        assert!(v.starts_with(FIXED), "{stmt}: {v}");
        tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO b");
    }
    let v = verdict(&tx_as(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "INSERT INTO t (id, body) VALUES (9, 'z')",
    ));
    assert!(v.contains("rows_affected: 1"), "{v}");
    let v = verdict(&tx_as(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "UPDATE t SET body = 'q'",
    ));
    assert_eq!(v, "UPDATE 1");
    tx_ok(&core, &mut s, &mut txn, "SHOW search_path");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "CREATE TABLE t2 (id BIGINT PRIMARY KEY)",
    );
    tx_ok(&core, &mut s, &mut txn, "CREATE TYPE s.e AS ENUM ('a')");
    tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s2");
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
    assert_eq!(
        read(&core, "alice", "SELECT id, body FROM t ORDER BY id"),
        before_t
    );
    assert_eq!(
        read(&core, "alice", "SELECT id, body FROM s0.t ORDER BY id"),
        before_s0
    );
    // `t2` は未修飾の作成で `s`（`search_path` の先頭）へ作られ、`public` には無い。
    assert!(read(&core, "alice", "SELECT id FROM s.t2").starts_with("rows"));
    // 簡易クエリの DML は `s.t` へ向かう（`public.t` は変わらない）。
    assert_eq!(
        read(&core, "alice", "SELECT id, body FROM s.t"),
        "rows [[SignedInteger(9), Text(\"q\")]]"
    );
    assert!(read(&core, "alice", "SELECT id FROM public.t2").starts_with("42P01|"));
}

// ---- 巻き戻し ----

/// ROLLBACK は SCHEMA と配下をすべて消す。同じ名前の再作成（別の列）でも古い表・型が現れない。
#[test]
fn rollback_removes_the_schema_and_everything_under_it() {
    let (core, _g) = base_world("sql3749-rollback", true);
    let mut s = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "CREATE TYPE s.e AS ENUM ('a', 'b')",
    );
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, k s.e)",
    );
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
    assert!(read(&core, "alice", "SELECT id FROM s.t").starts_with("3F000|"));
    assert!(read(&core, "alice", "CREATE TABLE s.t (id BIGINT)").starts_with("3F000|"));
    // 内部 ID が再利用されても古い表・型・ACL が現れない（別の列・別のラベルで作り直せる）。
    auto(&core, "alice", "CREATE SCHEMA s");
    assert!(read(&core, "alice", "SELECT id FROM s.t").starts_with("42P01|"));
    auto(&core, "alice", "CREATE TYPE s.e AS ENUM ('only')");
    auto(&core, "alice", "CREATE TABLE s.t (a TEXT, k s.e)");
    assert!(read(
        &core,
        "alice",
        "INSERT INTO s.t (a, k) VALUES ('x', 'only')"
    )
    .contains("Insert"));
    assert!(read(&core, "alice", "INSERT INTO s.t (a, k) VALUES ('x', 'a')").starts_with("22"));
    // bob（別テナント）の SCHEMA 作成でも古い内容は現れない。
    auto(&core, "carol", "CREATE SCHEMA s");
    assert!(read(&core, "carol", "SELECT id FROM s.t").starts_with("42P01|"));
    assert!(read(&core, "carol", "CREATE TABLE s.t (id BIGINT)").starts_with("Create"));
}

/// `CREATE SCHEMA` の前の savepoint への `ROLLBACK TO` で SCHEMA と配下が消え、閉じた印は戻らず（安全側）、
/// 同じ Tx で作り直せる。失敗した文の後も `ROLLBACK TO` で復帰する。
#[test]
fn rollback_to_before_create_schema_removes_everything_and_the_mark_stays() {
    let (core, _g) = base_world("sql3749-rbto", true);
    let mut s = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "SAVEPOINT a");
    tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        &format!("CREATE TABLE s.t {T_DEF}"),
    );
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO a");
    // 巻き戻した後は `s` が無い（失敗した文は Tx を `Failed` にし、`ROLLBACK TO` で復帰する）。
    let v = verdict(&tx_as(
        &core,
        "alice",
        &mut s,
        &mut txn,
        &format!("CREATE TABLE s.t {T_DEF}"),
    ));
    assert!(v.starts_with("3F000|"), "{v}");
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO a");
    // 作り直す。印は戻らないため、作成の後の拡張クエリは閉じたまま（簡易クエリは `public.t` を読む）。
    tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        &format!("CREATE TABLE s.t {T_DEF}"),
    );
    tx_ok(&core, &mut s, &mut txn, "SAVEPOINT b");
    let v = verdict(&tx_as(&core, "alice", &mut s, &mut txn, "SELECT id FROM t"));
    assert_eq!(v, "rows [[SignedInteger(1)], [SignedInteger(2)]]");
    let v = verdict(&wire_ext(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "SELECT id FROM t",
    ));
    assert!(v.starts_with(FIXED), "{v}");
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO b");
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
    assert!(read(&core, "alice", "SELECT id FROM s.t").starts_with("rows"));
}

/// 作成の後の savepoint への `ROLLBACK TO` は作成だけを取り消す（SCHEMA は残る）。印は戻らず拡張クエリは閉じたまま。
#[test]
fn rollback_to_after_create_schema_removes_only_the_creation() {
    let (core, _g) = base_world("sql3749-rbto2", true);
    let mut s = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s");
    tx_ok(&core, &mut s, &mut txn, "SAVEPOINT a");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        &format!("CREATE TABLE s.t {T_DEF}"),
    );
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO a");
    // 作成は取り消され、同じ名前を作り直せる（`42P07` にならない）。
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        &format!("CREATE TABLE s.t {T_DEF}"),
    );
    tx_ok(&core, &mut s, &mut txn, "SAVEPOINT b");
    let v = verdict(&tx_as(&core, "alice", &mut s, &mut txn, "SELECT id FROM t"));
    assert_eq!(v, "rows [[SignedInteger(1)], [SignedInteger(2)]]");
    let v = verdict(&wire_ext(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "SELECT id FROM t",
    ));
    assert!(v.starts_with(FIXED), "{v}");
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO b");
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
    assert!(read(&core, "alice", "SELECT id FROM s.t").starts_with("rows"));
}

/// COMMIT の後の次の Tx には印が持ち越されない（`s` が確定済みで、DDL を積んでいない Tx の読み取りは通る）。
#[test]
fn the_mark_does_not_survive_the_transaction() {
    let (core, _g) = base_world("sql3749-next-tx", true);
    let mut s = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        &format!("CREATE TABLE s.t {T_DEF}"),
    );
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "SELECT id FROM s.t");
    tx_ok(&core, &mut s, &mut txn, "SELECT id FROM t");
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
}

// ---- 越境・可視性 ----

/// alice の作成の応答は、bob・carol が同名の SCHEMA・表・型を持つかどうかで変わらない。bob の SCHEMA・表は影響を受けない。
#[test]
fn creations_do_not_depend_on_or_touch_the_other_tenants() {
    let stmts = [
        format!("CREATE TABLE s.t {T_DEF}"),
        "CREATE TYPE s.e AS ENUM ('a')".to_string(),
        "CREATE TABLE s.u (id BIGINT PRIMARY KEY, k s.e)".to_string(),
    ];
    for entry in [Entry::Simple, Entry::Extended] {
        let mut got = Vec::new();
        for with_others in [true, false] {
            let (core, _g) =
                base_world(&format!("sql3749-ten-{entry:?}-{with_others}"), with_others);
            let bob_before = read(&core, "bob", "SELECT id, body FROM s.t");
            let mut s = session_for("alice");
            let mut txn = core.new_session_transaction();
            tx_ok(&core, &mut s, &mut txn, "BEGIN");
            tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s");
            let mut out = Vec::new();
            for q in &stmts {
                let r = match entry {
                    Entry::Simple => tx_as(&core, "alice", &mut s, &mut txn, q),
                    Entry::Extended => wire_ext(&core, "alice", &mut s, &mut txn, q),
                };
                out.push(verdict(&r));
                if entry == Entry::Extended {
                    break;
                }
            }
            tx_ok(&core, &mut s, &mut txn, "COMMIT");
            if with_others {
                assert_eq!(read(&core, "bob", "SELECT id, body FROM s.t"), bob_before);
                assert!(bob_before.contains("bobs"), "{bob_before}");
            }
            got.push(out);
        }
        assert_eq!(got[0], got[1], "{entry:?}");
    }
}

/// 未コミットの SCHEMA・表は、別セッション（同テナント）にも別テナントにも見えない。別テナントの同名の SCHEMA は不在と同じ。
#[test]
fn uncommitted_creations_are_invisible_to_other_sessions_and_tenants() {
    let (core, _g) = base_world("sql3749-vis", true);
    let mut s = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        &format!("CREATE TABLE s.t {T_DEF}"),
    );
    tx_ok(&core, &mut s, &mut txn, "CREATE TYPE s.e AS ENUM ('a')");
    assert!(read(&core, "alice", "SELECT id FROM s.t").starts_with("3F000|"));
    assert!(read(&core, "alice", "CREATE TYPE s.e AS ENUM ('a')").starts_with("3F000|"));
    // 同じ名前を別セッションが書こうとしても Tx の writer が塞ぐ（衝突の結果は出ない）。
    let w = read(&core, "alice", &format!("CREATE TABLE s.x {T_DEF}"));
    assert!(!w.starts_with("Create"), "{w}");
    // bob の `s.t` は bob の行のまま。
    assert!(read(&core, "bob", "SELECT id, body FROM s.t").contains("bobs"));
    assert!(read(&core, "carol", "SELECT id FROM s.t").starts_with("3F000|"));
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
    assert!(read(&core, "bob", "SELECT id, body FROM s.t").contains("bobs"));
}
// ---- 中断 ----

/// 作成の途中の中断（`57014`）は部分適用を残さず、`ROLLBACK TO` で復帰して同じ作成が通る（`42P07` にならない）。
/// 中断の位置は確認点の通過回数（`InterruptScope` の N 回目の poll）と期限切れで決め、時間に依存しない。
#[test]
fn cancellation_during_creation_leaves_no_partial_effect() {
    use engine::interrupt::{DeadlineScope, InterruptReason, InterruptScope, StatementDeadline};
    use engine::sql::transaction::TransactionStatus;
    use std::cell::Cell;
    use std::rc::Rc;
    use std::time::Instant;

    let ddl = format!("CREATE TABLE s.t {T_DEF}");
    let (core, _g) = base_world("sql3749-cancel", true);
    let mut s = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s");
    tx_ok(&core, &mut s, &mut txn, "SAVEPOINT sp");
    // 確認点の総数を数える。
    let polls = Rc::new(Cell::new(0u32));
    {
        let c = polls.clone();
        let _g = InterruptScope::install(Box::new(move || {
            c.set(c.get() + 1);
            None
        }));
        tx_ok(&core, &mut s, &mut txn, &ddl);
    }
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO sp");
    let total = polls.get();
    for fire_at in 1..=total {
        let seen = Rc::new(Cell::new(0u32));
        let c = seen.clone();
        let r = {
            let _g = InterruptScope::install(Box::new(move || {
                c.set(c.get() + 1);
                (c.get() == fire_at).then_some(InterruptReason::UserCancel)
            }));
            tx_as(&core, "alice", &mut s, &mut txn, &ddl)
        };
        assert_eq!(
            r.as_ref().err().map(|e| e.wire_code()),
            Some("57014"),
            "poll {fire_at}"
        );
        assert_eq!(txn.status(), TransactionStatus::Failed);
        tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO sp");
    }
    // 期限切れ（すでに過ぎた期限）。新しい空の表の作成は確認点が少なく、中断されずに完了することもある。
    // どちらでも `57014` か成功で、`ROLLBACK TO` の後に部分適用が残らないことを固定する。
    let r = {
        let _g = DeadlineScope::install(StatementDeadline::at(Instant::now()));
        tx_as(&core, "alice", &mut s, &mut txn, &ddl)
    };
    match &r {
        Ok(_) => assert_eq!(txn.status(), TransactionStatus::InTransaction),
        Err(e) => {
            assert_eq!(e.wire_code(), "57014");
            assert_eq!(txn.status(), TransactionStatus::Failed);
        }
    }
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO sp");
    // 復帰後は同じ作成が通り、COMMIT の後に 1 つだけ現れる。
    tx_ok(&core, &mut s, &mut txn, &ddl);
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
    assert_eq!(read(&core, "alice", "SELECT id, body FROM s.t"), "rows []");
    println!("polls={total}");
}

/// 既存（確定済み）の SCHEMA への作成では印を立てない: 追加した空の SCHEMA は空のままなので、後続の読み取りは受理される。
#[test]
fn creating_in_an_existing_schema_does_not_close_the_added_empty_schema() {
    let (core, _g) = base_world("sql3749-existing", true);
    let mut s = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "CREATE TABLE s0.fresh (id BIGINT PRIMARY KEY)",
    );
    let v = verdict(&tx_as(&core, "alice", &mut s, &mut txn, "SELECT id FROM t"));
    assert!(!v.starts_with(FIXED), "{v}");
}

/// 追加した SCHEMA がある Tx で一時表の `CREATE` は拒否される（fail-closed）。
#[test]
fn temporary_create_table_is_rejected_after_schema_added() {
    for entry in [Entry::Simple, Entry::Extended] {
        let (core, _g) = base_world("sql3749-temp", true);
        let mut s = session_for("alice");
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut s, &mut txn, "BEGIN");
        tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s");
        let stmt = "CREATE TEMP TABLE tt (id BIGINT)";
        let r = match entry {
            Entry::Simple => tx_as(&core, "alice", &mut s, &mut txn, stmt),
            Entry::Extended => wire_ext(&core, "alice", &mut s, &mut txn, stmt),
        };
        let v = verdict(&r);
        assert!(v.starts_with(FIXED), "{entry:?}: {v}");
    }
}
