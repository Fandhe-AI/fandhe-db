//! USAGE の DDL だけの Tx の準備済み文・portal の、COMMIT・ROLLBACK・`ROLLBACK TO`・Bind 後の DDL をまたいだ扱いの固定
//! （Issue #4040。SQL-80・SQL-40 のポインタ）。

use std::sync::Arc;

use engine::core::{EngineCore, PreparedSql};
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;

use crate::sql4040_common::{ctx, ext_stages, member, owner, run, step_ok, world};

const SEL: &str = "SELECT a FROM s.t ORDER BY a";
const GRANT: &str = "GRANT USAGE ON SCHEMA s TO rb";
const REVOKE: &str = "REVOKE USAGE ON SCHEMA s FROM rb";

fn tx<'a>(core: &'a EngineCore, a: &mut SessionState, t: &mut SessionTransaction<'a>, sql: &str) {
    let _ = core.execute_sql_in_txn(&ctx("alice"), a, t, sql);
}

fn parse<'a>(
    core: &'a EngineCore,
    m: &SessionState,
    t: &SessionTransaction<'a>,
) -> Result<Arc<PreparedSql>, SqlSurfaceError> {
    core.parse_sql_prepared_with_declared_in_txn(m, t, SEL, &[])
        .map(Arc::new)
}

/// `rb` が USAGE を持つ間に autocommit で Parse し、USAGE を取り消した文を返す（USAGE の無い主体の Parse は拒否されるため、
/// Bind 以降の段の判定はこの文で確かめる）。
fn parse_then_lose_usage(core: &EngineCore, m: &SessionState) -> Arc<PreparedSql> {
    let mut a = owner(0);
    run(core, "alice", &mut a, GRANT);
    let prepared = core
        .parse_sql_prepared_with_declared_in_session(m, SEL, &[])
        .expect("parse with usage");
    run(core, "alice", &mut a, REVOKE);
    Arc::new(prepared)
}

fn member_alice() -> SessionState {
    let mut m = member(0);
    assert!(m.bind_resolution_tenant("alice"));
    m
}

/// 同じ Tx で準備した文を COMMIT・ROLLBACK の後の新しい Tx で流す。COMMIT は確定した USAGE で受理し、ROLLBACK は拒否する。
#[test]
fn prepared_statement_after_commit_and_rollback_follows_the_committed_state() {
    for (end, expect_rows) in [("COMMIT", true), ("ROLLBACK", false)] {
        let (core, _g) = world("sql4040-end", false);
        let mut a = owner(0);
        let mut m = member_alice();
        let mut txn = core.new_session_transaction();
        step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
        step_ok(&core, "alice", &mut a, &mut txn, GRANT);
        let prepared = parse(&core, &m, &txn);
        assert!(prepared.is_ok());
        step_ok(&core, "alice", &mut a, &mut txn, end);
        let mut txn2 = core.new_session_transaction();
        step_ok(&core, "alice", &mut a, &mut txn2, "BEGIN");
        let (_, v) = ext_stages(&core, "alice", &mut m, &mut txn2, prepared, SEL);
        assert_eq!(v.starts_with("rows"), expect_rows, "{end}: {v}");
        if !expect_rows {
            assert!(v.starts_with("42501"), "{end}: {v}");
        }
    }
}

/// `ROLLBACK TO` で DDL を巻き戻すと、USAGE の判定も巻き戻る（DDL の前・後に置いた SAVEPOINT）。
#[test]
fn rollback_to_savepoint_rewinds_the_usage_decision() {
    let (core, _g) = world("sql4040-sp", false);
    let mut a = owner(0);
    let mut m = member_alice();
    let mut txn = core.new_session_transaction();
    step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
    step_ok(&core, "alice", &mut a, &mut txn, "SAVEPOINT before");
    step_ok(&core, "alice", &mut a, &mut txn, GRANT);
    step_ok(&core, "alice", &mut a, &mut txn, "SAVEPOINT after");
    let p = parse(&core, &m, &txn);
    let (_, v) = ext_stages(&core, "alice", &mut m, &mut txn, p, SEL);
    assert!(v.starts_with("rows"), "{v}");
    step_ok(&core, "alice", &mut a, &mut txn, REVOKE);
    let p = parse(&core, &m, &txn);
    let (_, v) = ext_stages(&core, "alice", &mut m, &mut txn, p, SEL);
    assert!(v.starts_with("42501"), "{v}");
    // 失敗した段は Tx を中断するため、`ROLLBACK TO` で戻して続ける。
    tx(&core, &mut a, &mut txn, "ROLLBACK TO after");
    let p = parse(&core, &m, &txn);
    let (_, v) = ext_stages(&core, "alice", &mut m, &mut txn, p, SEL);
    assert!(v.starts_with("rows"), "after: {v}");
    tx(&core, &mut a, &mut txn, "ROLLBACK TO before");
    let p = parse(&core, &m, &txn);
    let (_, v) = ext_stages(&core, "alice", &mut m, &mut txn, p, SEL);
    assert!(v.starts_with("42501"), "before: {v}");
}

/// Bind が DDL より前の portal は、REVOKE の後も GRANT の後も「bind it again」の `0A000` で閉じたままにする。
// intentional: docs/design/explicit-transaction.md
// 根拠の節: 「#3822 の実装記録」
#[test]
fn portal_bound_before_ddl_stays_closed_with_bind_again() {
    for ddl in [REVOKE, GRANT] {
        let (core, _g) = world("sql4040-portal", false);
        let mut a = owner(0);
        let mut m = member_alice();
        let early = parse_then_lose_usage(&core, &m);
        if ddl == REVOKE {
            run(&core, "alice", &mut a, GRANT);
        }
        let mut txn = core.new_session_transaction();
        step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
        let prepared = if ddl == REVOKE {
            parse(&core, &m, &txn).expect("parse")
        } else {
            let denied = parse(&core, &m, &txn).map(|_| ()).unwrap_err();
            assert_eq!(denied.wire_code(), "42501");
            early
        };
        let refreshed = core.refresh_prepared_in_txn(&m, &txn, &prepared);
        let parsed = refreshed
            .as_ref()
            .map_err(|e| e.clone())
            .and_then(|r| core.bind_refreshed_in_txn(&m, &txn, r, &[]));
        if ddl == GRANT {
            // USAGE の無い Bind は拒否される（portal を持てない）。
            assert_eq!(parsed.unwrap_err().wire_code(), "42501");
            continue;
        }
        let parsed = parsed.expect("bind");
        let refreshed = refreshed.expect("refresh");
        step_ok(&core, "alice", &mut a, &mut txn, ddl);
        let err = core
            .execute_prepared_in_txn(&ctx("alice"), &mut m, &mut txn, &refreshed, &parsed)
            .expect_err("stale portal must be rejected");
        assert_eq!(err.wire_code(), "0A000");
        assert!(err.to_string().contains("bind it again"), "{err}");
    }
}

/// 公開の Bind 入口（`bind_prepared_in_txn`）と USAGE の再検査入口も、write txn の USAGE で判定する。
#[test]
fn public_bind_and_usage_recheck_entries_follow_the_txn_usage() {
    // 最後の組は、確定済みの USAGE があっても、同じ Tx の `REVOKE` の後は拒否する。
    for (pre, ddls, ok) in [
        (&[][..], &[GRANT][..], true),
        (&[][..], &[GRANT, REVOKE][..], false),
        (&[GRANT][..], &[REVOKE][..], false),
    ] {
        let (core, _g) = world("sql4040-entries", false);
        let mut a = owner(0);
        let m = member_alice();
        let early = parse_then_lose_usage(&core, &m);
        for d in pre {
            run(&core, "alice", &mut a, d);
        }
        let mut txn = core.new_session_transaction();
        step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
        for d in ddls {
            step_ok(&core, "alice", &mut a, &mut txn, d);
        }
        // Parse も同じ USAGE で判定する。拒否される側は、USAGE のある間に Parse した文で 2 つの入口を確かめる。
        let parsed = parse(&core, &m, &txn);
        assert_eq!(
            parsed.as_ref().err().map(|e| e.wire_code()),
            (!ok).then_some("42501"),
            "{pre:?} {ddls:?}"
        );
        let prepared = parsed.unwrap_or(early);
        let recheck = core.recheck_prepared_schema_usage_in_txn(&m, &txn, &prepared);
        let bind = core.bind_prepared_in_txn(&m, &txn, &prepared, &[]);
        assert_eq!(recheck.is_ok(), ok, "{pre:?} {ddls:?}: {recheck:?}");
        assert_eq!(bind.is_ok(), ok, "{pre:?} {ddls:?}");
        if !ok {
            assert_eq!(recheck.unwrap_err().wire_code(), "42501");
            assert_eq!(bind.unwrap_err().wire_code(), "42501");
        }
    }
}
