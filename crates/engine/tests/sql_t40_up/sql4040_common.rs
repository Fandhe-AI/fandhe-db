//! `sql4040_*` 共通の補助（Issue #4040。SQL-80・SQL-40 のポインタ。親 #3700）。
//!
//! SCHEMA の USAGE の DDL だけを積んだ明示 Tx の拡張クエリを、wire-server の本番の呼び出し順の各段
//! （Parse → Describe(S) → refresh → 同一性 → Bind → Describe(P) → 同一性の照合 → 権限の再検査 → Execute／`COPY`）で流し、
//! 段ごとの失敗と公告列を観測する。比べる相手は「同じ DDL を autocommit で先に確定させた世界」（オラクル）と簡易クエリ。

use std::sync::Arc;

use engine::core::{CopyPlan, EngineCore, PreparedSql};
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;

pub(crate) use crate::sql4039_common::{ctx, member, owner, run, step, step_ok, verdict, world};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Entry {
    Simple,
    Extended,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ParseAt {
    BeforeDdl,
    AfterDdl,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum World {
    Oracle,
    Target,
}

pub(crate) type Prepared = Result<Arc<PreparedSql>, SqlSurfaceError>;

fn fail_str(e: &SqlSurfaceError) -> String {
    format!("{}|{e}", e.wire_code())
}

/// 準備済み文を、Describe(S) から Execute まで本番の順で流す。Describe(S) の公告列と最終の結果の表示を返す
/// （段の途中の失敗は Tx を中断状態へ倒し、その表示を返す）。
pub(crate) fn ext_stages<'a>(
    core: &'a EngineCore,
    tenant: &str,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    prepared: Prepared,
    sql: &str,
) -> (String, String) {
    let prepared = match prepared {
        Ok(p) => p,
        Err(e) => {
            txn.fail();
            return ("-".into(), fail_str(&e));
        }
    };
    let mut cols = "-".to_string();
    let result = (|| -> Result<String, SqlSurfaceError> {
        cols = format!("{:?}", core.describe_prepared_in_txn(s, txn, &prepared)?);
        let refreshed = core.refresh_prepared_in_txn(s, txn, &prepared)?;
        let identity = core.prepared_relation_identity_in_txn(s, txn, &refreshed)?;
        let parsed = core.bind_refreshed_in_txn(s, txn, &refreshed, &[])?;
        let portal_cols = core.describe_parsed_in_txn(s, txn, &parsed)?;
        core.check_prepared_relation_identity(s, txn, &refreshed, &identity)?;
        core.recheck_prepared_read_privileges_in_txn(s, txn, &refreshed, &parsed)?;
        if sql.starts_with("COPY") {
            parsed.require_session_current(s)?;
            if let Err(e) = core.arm_copy_target(s, txn, &parsed, Some(&refreshed)) {
                s.clear_copy_target_pin();
                return Err(e);
            }
            return match core.begin_copy_in_txn_armed(&ctx(tenant), s, txn, sql) {
                Ok(CopyPlan::To(..)) => Ok("copy-to ok".to_string()),
                Ok(_) => Ok("copy-from ok".to_string()),
                Err(e) => Err(e),
            };
        }
        let r = core.execute_prepared_in_txn(&ctx(tenant), s, txn, &refreshed, &parsed);
        let _ = portal_cols;
        Ok(verdict(&r))
    })();
    match result {
        Ok(v) => (cols, v),
        Err(e) => {
            txn.fail();
            (cols, fail_str(&e))
        }
    }
}

/// 1 つの世界で、`scenarios` の各シナリオを新しい Tx（`ROLLBACK` で終える）で `rb` として流した表示を返す
/// （`Entry::Extended` は `ParseAt` の時点で Parse する。オラクルの `BeforeDdl` は DDL の確定前に autocommit で Parse する）。
pub(crate) fn run_world_ext(
    label: &str,
    kind: World,
    entry: Entry,
    parse_at: ParseAt,
    pre: &[&str],
    ddls: &[&str],
    scenarios: &[&[&str]],
) -> Vec<Vec<String>> {
    let (core, _g) = world(&format!("{label}-{kind:?}-{entry:?}-{parse_at:?}"), false);
    let mut a = owner(0);
    for sql in pre {
        run(&core, "alice", &mut a, sql);
    }
    let mut out = Vec::new();
    for stmts in scenarios {
        let mut m = member(0);
        assert!(m.bind_resolution_tenant("alice"));
        // オラクルの BeforeDdl は DDL の確定前に Parse する（確定は各シナリオの前に 1 回だけ行うため、ここでは先頭で確定）。
        let mut early: Vec<Prepared> = Vec::new();
        if entry == Entry::Extended
            && parse_at == ParseAt::BeforeDdl
            && kind == World::Oracle
            && !ddls.is_empty()
        {
            for sql in *stmts {
                early.push(
                    core.parse_sql_prepared_with_declared_in_session(&m, sql, &[])
                        .map(Arc::new),
                );
            }
        }
        // オラクルの DDL は autocommit で確定させる（以降のシナリオは確定済みの世界を見る。冪等でない DDL は最初の 1 回だけ）。
        if kind == World::Oracle && out.is_empty() {
            for sql in ddls {
                run(&core, "alice", &mut a, sql);
            }
        }
        let mut oa = owner(0);
        let mut txn = core.new_session_transaction();
        step_ok(&core, "alice", &mut oa, &mut txn, "BEGIN");
        let mut early_tx: Vec<Prepared> = Vec::new();
        if entry == Entry::Extended && parse_at == ParseAt::BeforeDdl && kind == World::Target {
            for sql in *stmts {
                early_tx.push(
                    core.parse_sql_prepared_with_declared_in_txn(&m, &txn, sql, &[])
                        .map(Arc::new),
                );
            }
        }
        if kind == World::Target {
            for sql in ddls {
                step_ok(&core, "alice", &mut oa, &mut txn, sql);
            }
        }
        let mut row = Vec::new();
        for (i, sql) in stmts.iter().enumerate() {
            // 中断した Tx の後続は Parse の時点で確定済みの状態を見るため比べない。
            if txn.status() == engine::sql::transaction::TransactionStatus::Failed {
                row.push("skipped [Failed]".to_string());
                continue;
            }
            let shown = match entry {
                Entry::Simple => {
                    format!("{}", step(&core, "alice", &mut m, &mut txn, sql))
                }
                Entry::Extended => {
                    let prepared = match (parse_at, kind) {
                        (ParseAt::AfterDdl, _) => core
                            .parse_sql_prepared_with_declared_in_txn(&m, &txn, sql, &[])
                            .map(Arc::new),
                        (ParseAt::BeforeDdl, World::Target) => std::mem::replace(
                            &mut early_tx[i],
                            Err(SqlSurfaceError::InsufficientPrivilege),
                        ),
                        (ParseAt::BeforeDdl, World::Oracle) => {
                            if early.is_empty() {
                                core.parse_sql_prepared_with_declared_in_txn(&m, &txn, sql, &[])
                                    .map(Arc::new)
                            } else {
                                std::mem::replace(
                                    &mut early[i],
                                    Err(SqlSurfaceError::InsufficientPrivilege),
                                )
                            }
                        }
                    };
                    let (cols, v) = ext_stages(&core, "alice", &mut m, &mut txn, prepared, sql);
                    format!("{cols} => {v}")
                }
            };
            row.push(format!("{shown} [{:?}]", txn.status()));
        }
        let _ = core.execute_sql_in_txn(&ctx("alice"), &mut oa, &mut txn, "ROLLBACK");
        out.push(row);
    }
    out
}
