//! SCHEMA 配下の表を作った Tx の拡張 `COPY` と巻き戻し・失敗・SEQUENCE の関数（SQL-80・TABLE-27 のポインタ、Issue #4034。親 #3700）。

use engine::core::{CopyPlan, EngineCore};
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;

use crate::sql4034_common::*;

/// 拡張 `COPY` を流した表示。`FROM` は投入まで行い `FROM n`、`TO` は行、失敗は `wire_code|文言`。
fn ext_shown<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
    data: &[u8],
) -> String {
    let begun = match bind_copy(core, s, txn, sql) {
        Ok(portal) => begin_extended(core, "alice", s, txn, &portal, sql, Some(&portal.0)),
        Err(e) => Err(e),
    };
    from_shown(core, s, txn, begun, data)
}

fn from_shown<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    begun: Result<CopyPlan, engine::sql::allowlist::SqlSurfaceError>,
    data: &[u8],
) -> String {
    match begun {
        Ok(plan @ CopyPlan::From(_)) => match finish_from(core, "alice", s, txn, plan, data) {
            Ok(n) => format!("FROM {n}"),
            Err(e) => format!("{}|{e}", e.wire_code()),
        },
        other => plan_shown(other),
    }
}

/// 作成より前の SAVEPOINT への `ROLLBACK TO` の後、未修飾の `t` は `public.t` へ戻る。巻き戻し前に `s.t` へ入れた行は残らない。
#[test]
fn rollback_to_before_creation_returns_extended_copy_to_public() {
    let (core, _g) = base_world("sql4034-rewind", true);
    let mut s = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, PATH_FIRST);
    tx_ok(&core, &mut s, &mut txn, "SAVEPOINT a");
    tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        &format!("CREATE TABLE s.t {T_DEF}"),
    );
    let from = ext_shown(
        &core,
        &mut s,
        &mut txn,
        "COPY t (id, body) FROM STDIN",
        b"7\tg\n",
    );
    assert_eq!(from, "FROM 1");
    let to = ext_shown(&core, &mut s, &mut txn, "COPY t TO STDOUT", b"");
    assert_eq!(to, "TO [[SignedInteger(7), Text(\"g\")]]");
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO a");
    let to = ext_shown(&core, &mut s, &mut txn, "COPY t TO STDOUT", b"");
    assert!(
        to.contains("Text(\"a\")") && to.contains("Text(\"b\")"),
        "{to}"
    );
    let from = ext_shown(
        &core,
        &mut s,
        &mut txn,
        "COPY t (id, body) FROM STDIN",
        b"8\th\n",
    );
    assert_eq!(from, "FROM 1");
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
    assert!(read(&core, "alice", "SELECT id FROM s.t").starts_with("3F000|"));
    assert_eq!(
        read(&core, "alice", "SELECT id FROM public.t ORDER BY id"),
        "rows [[SignedInteger(1)], [SignedInteger(2)], [SignedInteger(8)]]"
    );
}

/// DDL の後に Bind した portal が、後続の DDL で版が食い違えば、従来どおり `0A000`（Bind し直しを促す）。
/// intentional: docs/design/explicit-transaction.md
#[test]
fn stale_portal_after_more_ddl_is_rejected() {
    let (core, _g) = base_world("sql4034-stale", true);
    let mut s = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, PATH_FIRST);
    tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        &format!("CREATE TABLE s.t {T_DEF}"),
    );
    let portal = bind_copy(&core, &s, &txn, "COPY t TO STDOUT").expect("bind");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        "CREATE TABLE s.u (id BIGINT PRIMARY KEY)",
    );
    let r = begin_extended(
        &core,
        "alice",
        &mut s,
        &mut txn,
        &portal,
        "COPY t TO STDOUT",
        Some(&portal.0),
    );
    assert_eq!(plan_shown(r).split('|').next(), Some("0A000"));
}

/// 失敗した `COPY`（型の不一致・存在しない表）は簡易クエリと同じ応答で、ROLLBACK 後は行が残らない。
#[test]
fn extended_copy_failures_match_the_simple_query() {
    for (sql, data) in [
        ("COPY s.t (id, body) FROM STDIN", &b"x\ta\n"[..]),
        ("COPY s.nope (id) FROM STDIN", &b"1\n"[..]),
    ] {
        let mut shown = Vec::new();
        for extended in [false, true] {
            let (core, _g) = base_world(&format!("sql4034-fail-{extended}"), true);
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
            let r = if extended {
                ext_shown(&core, &mut s, &mut txn, sql, data)
            } else {
                let begun = core.begin_copy_in_txn(&ctx("alice"), &s, &mut txn, sql);
                from_shown(&core, &mut s, &mut txn, begun, data)
            };
            assert!(!r.starts_with("FROM "), "{sql}: {r}");
            shown.push(r);
            tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
            assert!(read(&core, "alice", "SELECT id FROM s.t").starts_with("3F000|"));
        }
        assert_eq!(shown[0], shown[1], "{sql}");
    }
}

/// SEQUENCE の関数を含む `COPY` は、SCHEMA 配下の表を作った Tx の拡張クエリでは閉じたままにする（未修飾の SEQUENCE 名の
/// 実行時の解決が write txn を読まないため）。
// intentional: docs/design/explicit-transaction.md
#[test]
fn extended_copy_with_sequence_function_stays_closed() {
    let (core, _g) = base_world("sql4034-seq", true);
    auto(&core, "alice", "CREATE SEQUENCE q");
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
    let r = ext_shown(
        &core,
        &mut s,
        &mut txn,
        "COPY (SELECT id FROM s.t WHERE id = nextval('q')) TO STDOUT",
        b"",
    );
    assert!(r.starts_with("0A000|"), "{r}");
}
