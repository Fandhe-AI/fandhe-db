//! `SET CONSTRAINTS`（Issue #4242。TABLE-17・TABLE-21 のポインタ）の結合テストが共有する部品。
//! 簡易クエリ（`execute_sql_in_txn`）と拡張クエリ（Parse → Bind → Execute）を同じ文列で流す。

use engine::core::EngineCore;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;

pub(super) use super::sql3737_txn_update_delete_triggers::{
    auto, ctx, ddl_session_for, ext, new_core, tx, tx_ok,
};

/// 結果の短い表示（成功は `OK`、失敗は SQLSTATE）。
pub(super) fn run<'a>(
    core: &'a EngineCore,
    extended: bool,
    tenant: &str,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> String {
    let r = if extended {
        ext(core, tenant, s, txn, sql)
    } else {
        tx(core, tenant, s, txn, sql)
    };
    match r {
        Ok(_) => "OK".to_string(),
        Err(e) => e.wire_code().to_string(),
    }
}

/// 結果の完全な表示（SQLSTATE と文言。他テナントの情報が出ないことの比較用）。
pub(super) fn run_full<'a>(
    core: &'a EngineCore,
    extended: bool,
    tenant: &str,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> String {
    let r = if extended {
        ext(core, tenant, s, txn, sql)
    } else {
        tx(core, tenant, s, txn, sql)
    };
    match r {
        Ok(o) => format!("OK {o:?}"),
        Err(e) => format!("{}: {e}", e.wire_code()),
    }
}

/// 公開表: 親 `p`、子 `cd`（`DEFERRABLE INITIALLY DEFERRED`）・`cd2`（同）・`ci`（`DEFERRABLE INITIALLY
/// IMMEDIATE`）・`cn`（`NOT DEFERRABLE`）・DDL 用の `t`・無関係な `u`。制約名は `<表>_fk`。
pub(super) fn schema(core: &EngineCore) {
    let mut s = ddl_session_for("alice");
    for q in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY)",
        "CREATE TABLE u (id BIGINT PRIMARY KEY)",
        "CREATE TABLE p (id BIGINT PRIMARY KEY)",
        "CREATE TABLE cd (id BIGINT PRIMARY KEY, pid BIGINT, CONSTRAINT cd_fk FOREIGN KEY (pid) REFERENCES p DEFERRABLE INITIALLY DEFERRED)",
        "CREATE TABLE cd2 (id BIGINT PRIMARY KEY, pid BIGINT, CONSTRAINT cd2_fk FOREIGN KEY (pid) REFERENCES p DEFERRABLE INITIALLY DEFERRED)",
        "CREATE TABLE ci (id BIGINT PRIMARY KEY, pid BIGINT, CONSTRAINT ci_fk FOREIGN KEY (pid) REFERENCES p DEFERRABLE INITIALLY IMMEDIATE)",
        "CREATE TABLE cn (id BIGINT PRIMARY KEY, pid BIGINT, CONSTRAINT cn_fk FOREIGN KEY (pid) REFERENCES p)",
    ] {
        auto(core, "alice", &mut s, q);
    }
}

/// 確定済みの表の内容（Debug 表現）。
pub(super) fn rows(core: &EngineCore, tenant: &str, sql: &str) -> String {
    match core.execute_sql_in_session(&ctx(tenant), &mut SessionState::default(), sql) {
        Ok(SqlOutcome::Query(r)) => format!("{:?}", r.rows),
        Ok(other) => panic!("{sql}: expected Query, got {other:?}"),
        Err(e) => format!("{}: {e}", e.wire_code()),
    }
}

/// 簡易・拡張の両方で `f` を流す。
pub(super) fn both(mut f: impl FnMut(bool)) {
    for extended in [false, true] {
        f(extended);
    }
}
