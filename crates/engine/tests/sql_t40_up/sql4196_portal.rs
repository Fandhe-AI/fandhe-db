//! DDL の前に Parse・Bind した文を、作り直しの後に Execute する形の固定（SQL-80 のポインタ、Issue #4196。
//! 設計記録: `docs/design/explicit-transaction.md`「#3822 の実装記録」「#4196 の実装記録」）。

use engine::sql::transaction::TransactionStatus;

use crate::sql3737_common::brief;
use crate::sql3737_txn_update_delete_triggers::{ddl_session, tx};
use crate::sql4196_common::{bind, execute, parse, state, world, Kind, INDEX, SEQ, TABLE, VIEW};

const PORTAL_MSG: &str = "0A000: not supported inside an explicit transaction: the portal was bound before DDL in this transaction; bind it again";

/// 各種類の「DDL の前に使える参照文」。
fn reference(kind: &Kind) -> &'static str {
    match kind.name {
        "table" => "SELECT v FROM t",
        "view" | "index" => "SELECT id FROM vw",
        _ => "INSERT INTO p (id, n) VALUES (1, nextval('sq')) RETURNING n",
    }
}

// intentional: docs/design/explicit-transaction.md
#[test]
fn portal_bound_before_recreate_is_rejected_with_the_fixed_message() {
    for kind in [&TABLE, &VIEW, &SEQ, &INDEX] {
        let (core, _g) = world(&format!("sql4196-portal-{}", kind.name), kind, false, false);
        let before = state(&core, kind.old_probe);
        let mut s = ddl_session();
        let mut txn = core.new_session_transaction();
        tx(&core, "alice", &mut s, &mut txn, "BEGIN").expect("begin");
        let prepared = parse(&core, &s, &txn, reference(kind)).expect("parse");
        let portal = bind(&core, &s, &txn, &prepared, &[]).expect("bind");
        for q in kind.ddl {
            tx(&core, "alice", &mut s, &mut txn, q).expect("ddl");
        }
        let err = execute(&core, &mut s, &mut txn, &portal).expect_err("stale portal");
        assert_eq!(
            format!("{}: {err}", err.wire_code()),
            PORTAL_MSG,
            "{}",
            kind.name
        );
        // 拒否は Tx を失敗にする（呼び出し側の wire 層が行う `fail`）。ROLLBACK 後は旧定義のまま。
        txn.fail();
        assert_eq!(txn.status(), TransactionStatus::Failed);
        tx(&core, "alice", &mut s, &mut txn, "ROLLBACK").expect("rollback");
        assert_eq!(state(&core, kind.old_probe), before, "{}", kind.name);
    }
}

// intentional: docs/design/explicit-transaction.md
#[test]
fn write_portal_bound_before_recreate_leaves_no_row() {
    let (core, _g) = world("sql4196-portal-write", &TABLE, false, false);
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx(&core, "alice", &mut s, &mut txn, "BEGIN").expect("begin");
    let prepared = parse(&core, &s, &txn, "INSERT INTO t (id, v) VALUES ($1, $2)").expect("parse");
    let vals = [Some(b"2".to_vec()), Some(b"20".to_vec())];
    let portal = bind(&core, &s, &txn, &prepared, &vals).expect("bind");
    for q in TABLE.ddl {
        tx(&core, "alice", &mut s, &mut txn, q).expect("ddl");
    }
    let err = execute(&core, &mut s, &mut txn, &portal).expect_err("stale portal");
    assert_eq!(format!("{}: {err}", err.wire_code()), PORTAL_MSG);
    txn.fail();
    // 失敗した Tx への COMMIT は確定せず 25P02 で拒否され、ROLLBACK 後も行は残らない。
    let commit = brief(&tx(&core, "alice", &mut s, &mut txn, "COMMIT"));
    assert_eq!(
        commit,
        "25P02: current transaction is aborted, commands ignored until end of transaction block"
    );
    tx(&core, "alice", &mut s, &mut txn, "ROLLBACK").expect("rollback");
    assert_eq!(state(&core, TABLE.old_probe), "1,10");
}

/// Parse だけ DDL の前で、Bind が DDL の後の形。旧定義の列・行を返さない（種類ごとの結果を絶対値で固定する）。
#[test]
fn parse_before_and_bind_after_recreate_never_reads_the_old_definition() {
    for kind in [&TABLE, &VIEW, &SEQ, &INDEX] {
        let (core, _g) = world(
            &format!("sql4196-portal2-{}", kind.name),
            kind,
            false,
            false,
        );
        let mut s = ddl_session();
        let mut txn = core.new_session_transaction();
        tx(&core, "alice", &mut s, &mut txn, "BEGIN").expect("begin");
        let prepared = parse(&core, &s, &txn, reference(kind)).expect("parse");
        for q in kind.ddl {
            tx(&core, "alice", &mut s, &mut txn, q).expect("ddl");
        }
        let got = bind(&core, &s, &txn, &prepared, &[])
            .and_then(|p| execute(&core, &mut s, &mut txn, &p));
        let shown = brief(&got);
        let simple = brief(&tx(&core, "alice", &mut s, &mut txn, reference(kind)));
        // 種類ごとの期待値（Ok の内容か SQLSTATE）を絶対値で固定する。
        let want = match kind.name {
            "table" => "42703: column does not exist: v",
            "view" => "42703: column does not exist: id",
            "sequence" => "RETURNING Insert 1 [100]",
            _ => "42P01: undefined table: vw",
        };
        assert_eq!(shown, want, "{}", kind.name);
        if kind.name != "sequence" {
            // 簡易クエリで同じ文を流した結果と一致する（SEQUENCE は同じキーの再挿入になるので比べない）。
            assert_eq!(shown, simple, "{}", kind.name);
        }
        let _ = tx(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        assert_eq!(txn.status(), TransactionStatus::Idle);
    }
}
