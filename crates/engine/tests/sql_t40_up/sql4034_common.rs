//! `sql4034_*` 共通の世界の組み立てと拡張 `COPY` の駆動（Issue #4034。SQL-80・TABLE-27 のポインタ。親 #3700）。
//!
//! オラクルは、SCHEMA 配下の表の作成を autocommit で先に確定させた世界の簡易 `COPY`。比較対象は、同じ Tx で作った世界
//! （SCHEMA `s`）と、確定済み SCHEMA（`se`）の配下へ Tx で表を作った世界の簡易・拡張 `COPY`。

use engine::core::{CopyPlan, EngineCore};
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;

pub(crate) use crate::sql3723_txn_extended_copy::{begin_extended, bind_copy, finish_from, rebind};
pub(crate) use crate::sql4032_common::*;

/// 世界の種類。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Kind {
    /// 作成を autocommit で確定させた後、DDL の無い Tx で流す。
    Oracle,
    /// 同じ Tx で `CREATE SCHEMA` と `CREATE TABLE` を積む（SCHEMA 名は `s`）。
    Same,
    /// 確定済みの SCHEMA `se` の配下へ Tx で `CREATE TABLE` を積む。
    Confirmed,
}

/// 入口。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Via {
    Simple,
    /// DDL の後に Parse・Bind・Execute。
    ExtAfter,
    /// DDL の前に Parse し、DDL の後に Bind・Execute。
    ExtBefore,
}

pub(crate) fn plan_shown(plan: Result<CopyPlan, SqlSurfaceError>) -> String {
    match plan {
        Ok(CopyPlan::To(_, result, _)) => format!(
            "TO {:?}",
            result.rows.iter().map(|r| &r.cells).collect::<Vec<_>>()
        ),
        Ok(CopyPlan::From(_)) => "FROM".to_string(),
        Err(e) => format!("{}|{e}", e.wire_code()),
    }
}

/// 世界の SCHEMA 名の `sch`（`s` か `se`）を使い、`SET search_path = {sch}, public`（`first`）または
/// `public, {sch}` の下の `COPY`（`sql` の `{S}` は SCHEMA 名）を流した表示。失敗のときは `FROM` が出ないことで
/// `CopyInResponse` を送らないことも分かる。
pub(crate) fn run_copy(
    label: &str,
    kind: Kind,
    sch: &str,
    via: Via,
    first: bool,
    sql: &str,
    data: &[u8],
) -> Vec<String> {
    let sql = sql.replace("{S}", sch);
    let set = if first {
        format!("SET search_path = {sch}, public")
    } else {
        format!("SET search_path = public, {sch}")
    };
    let (core, _g) = base_world(&format!("{label}-{kind:?}-{via:?}"), true);
    let mut ddl = Vec::new();
    if sch == "s" {
        ddl.push("CREATE SCHEMA s".to_string());
    }
    ddl.push(format!("CREATE TABLE {sch}.t {T_DEF}"));
    if kind == Kind::Oracle {
        for d in &ddl {
            auto(&core, "alice", d);
        }
    }
    let mut s = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, &set);
    let before = if kind != Kind::Oracle && via == Via::ExtBefore {
        Some(
            core.parse_sql_prepared_with_declared_in_txn(&s, &txn, &sql, &[])
                .map(std::sync::Arc::new),
        )
    } else {
        None
    };
    if kind != Kind::Oracle {
        for d in &ddl {
            tx_ok(&core, &mut s, &mut txn, d);
        }
    }
    let begun = if kind == Kind::Oracle || via == Via::Simple {
        core.begin_copy_in_txn(&ctx("alice"), &s, &mut txn, &sql)
    } else {
        let portal = match before {
            Some(Ok(p)) => rebind(&core, &s, &txn, &p),
            Some(Err(e)) => Err(e),
            None => bind_copy(&core, &s, &txn, &sql),
        };
        match portal {
            Ok(portal) => begin_extended(
                &core,
                "alice",
                &mut s,
                &mut txn,
                &portal,
                &sql,
                Some(&portal.0),
            ),
            Err(e) => Err(e),
        }
    };
    let shown = match begun {
        Ok(plan @ CopyPlan::From(_)) => {
            match finish_from(&core, "alice", &mut s, &mut txn, plan, data) {
                Ok(n) => format!("FROM {n}"),
                Err(e) => format!("FROM {}|{e}", e.wire_code()),
            }
        }
        other => plan_shown(other),
    };
    let mut out = vec![format!("{shown} [{:?}]", txn.status())];
    finish(&core, &mut s, &mut txn, &mut out);
    out
}

fn finish<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    out: &mut Vec<String>,
) {
    let c = tx_as(core, "alice", s, txn, "COMMIT");
    out.push(format!("COMMIT {}", verdict(&c)));
    for q in [
        "SELECT id, body FROM t ORDER BY id",
        "SELECT id, body FROM s.t ORDER BY id",
        "SELECT id, body FROM se.t ORDER BY id",
    ] {
        out.push(read(core, "alice", q));
    }
}
