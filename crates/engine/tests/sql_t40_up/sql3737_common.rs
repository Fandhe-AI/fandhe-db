//! `sql3737_*` の追加テスト（Issue #3737）が共有する部品。世界の組み立て（DDL を Tx に積む世界と、同じ DDL を
//! autocommit で先に確定させた世界）・文の簡約表示・行の簡約表示・文列の実行（`run_script`）を持つ。
//! 既存の `sql3737_txn_update_delete_triggers.rs` の入口（`tx`・`ext`・`auto` など）を再利用し、新しい入口は作らない。

use engine::core::EngineCore;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::Cell;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;

use crate::sql3737_txn_update_delete_triggers::{
    auto, ctx, ddl_session, ext, new_core, tx, tx_ok, PUBLIC_DDL, SETUP,
};
use crate::temp_db::CleanupGuard;

/// セルの簡約表示（`Text("a")` → `a`、`SignedInteger(3)` → `3`、`Null` → `NULL`）。
pub(crate) fn cell(c: &Cell) -> String {
    match c {
        Cell::Null => "NULL".to_string(),
        Cell::Text(t) => t.clone(),
        Cell::SignedInteger(n) => n.to_string(),
        Cell::Integer(n) => n.to_string(),
        Cell::Bool(b) => b.to_string(),
        other => format!("{other:?}"),
    }
}

/// 結果集合の簡約表示。行は `;`、セルは `,` で区切る（行の順序は問い合わせの `ORDER BY` に従う）。
pub(crate) fn rows_text(r: &engine::sql::exec::QueryResult) -> String {
    r.rows
        .iter()
        .map(|row| row.cells.iter().map(cell).collect::<Vec<_>>().join(","))
        .collect::<Vec<_>>()
        .join(";")
}

/// 文の結果の簡約表示。成功は `UPDATE 2`・`DELETE 1`・`RETURNING <cmd> <n> <行>`・行、失敗は `<SQLSTATE>: <文言>`。
pub(crate) fn brief(r: &Result<SqlOutcome, SqlSurfaceError>) -> String {
    match r {
        Ok(SqlOutcome::Update(o)) => format!("UPDATE {}", o.rows_affected),
        Ok(SqlOutcome::Delete(o)) => format!("DELETE {}", o.rows_affected),
        Ok(SqlOutcome::Returning(o)) => format!(
            "RETURNING {:?} {} [{}]",
            o.command,
            o.rows_affected,
            rows_text(&o.result)
        ),
        Ok(SqlOutcome::Query(q)) => format!("ROWS [{}]", rows_text(q)),
        Ok(other) => format!("{other:?}"),
        Err(e) => format!("{}: {e}", e.wire_code()),
    }
}

/// DDL を Tx に積むか、先に autocommit で確定させるか、流さないか。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Ddl {
    InTx,
    Committed,
    /// DDL を流さない（呼び出し側が文列の中で流す。`ROLLBACK TO` で古い定義へ戻る形のオラクル）。
    Never,
}

/// 世界を組み、`BEGIN` まで済ませた Tx を `f` へ渡す。`extra` は `SETUP` の後に autocommit で流す（関数・トリガ・表）。
/// `Ddl::Committed` は `PUBLIC_DDL` を先に確定させ、`Ddl::InTx` は `BEGIN` の後に積む。
pub(crate) fn with_world<R>(
    label: &str,
    ddl: Ddl,
    extra: &[&str],
    f: impl for<'a> FnOnce(&'a EngineCore, &mut SessionState, &mut SessionTransaction<'a>) -> R,
) -> R {
    let (core, _g): (EngineCore, CleanupGuard) = new_core(&format!("sql3737c-{label}-{ddl:?}"));
    let mut session = ddl_session();
    for q in SETUP.iter().chain(extra.iter()) {
        auto(&core, "alice", &mut session, q);
    }
    if ddl == Ddl::Committed {
        for q in PUBLIC_DDL {
            auto(&core, "alice", &mut session, q);
        }
    }
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    if ddl == Ddl::InTx {
        for q in PUBLIC_DDL {
            tx_ok(&core, "alice", &mut session, &mut txn, q);
        }
    }
    f(&core, &mut session, &mut txn)
}

/// 文列の観測。各文の簡約表示に直後の Tx の状態を付け、終端（`ROLLBACK`／`COMMIT`）の後の確定済みの状態も持つ。
#[derive(Debug, PartialEq)]
pub(crate) struct Run {
    pub(crate) stmts: Vec<String>,
    /// 終端の前の probe（Tx が `Failed` なら空）。
    pub(crate) probes: Vec<String>,
    /// 終端の後の autocommit の probe。
    pub(crate) after: Vec<String>,
}

/// probe（`SELECT` 1 本）を Tx 内で読んで簡約表示にする。
pub(crate) fn probe_in_tx<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> String {
    match tx(core, "alice", session, txn, sql) {
        Ok(SqlOutcome::Query(q)) => rows_text(&q),
        other => format!("probe failed: {}", brief(&other)),
    }
}

/// 確定済みの状態の probe（別セッションの autocommit）。
pub(crate) fn probe_auto(core: &EngineCore, tenant: &str, sql: &str) -> String {
    match core.execute_sql_in_session(&ctx(tenant), &mut SessionState::default(), sql) {
        Ok(SqlOutcome::Query(q)) => rows_text(&q),
        other => format!("probe failed: {}", brief(&other)),
    }
}

/// 既定の probe（監査表・対象表・子表の中身。並びは主キー・内容で固定する）。
pub(crate) const PROBE_SET: [&str; 3] = [
    "SELECT tg, op, o, n FROM audit ORDER BY o, n, tg, op",
    "SELECT id, v, w FROM s.t ORDER BY id",
    "SELECT id FROM s.chi ORDER BY id",
];

/// 簡易クエリの `COPY ... FROM STDIN` を開始→投入→確定まで（`COPY ... TO STDOUT` は開始で実体化された結果の簡約表示まで）流し、簡約表示（`COPY <n>`・`<SQLSTATE>: <文言>`）を返す
/// （Issue #3773）。`stmt_and_data` は 1 行目が文、2 行目以降が `CopyData` の本文。wire と同じく、失敗した COPY は
/// Tx を `Failed` にする（`txn.fail()`。`Active` 以外では何もしない）。
pub(crate) fn copy_in<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    stmt_and_data: &str,
) -> String {
    let (stmt, data) = stmt_and_data
        .split_once('\n')
        .unwrap_or((stmt_and_data, ""));
    let policy = ctx(tenant);
    let r = (|| -> Result<String, SqlSurfaceError> {
        let plan = core.begin_copy_in_txn(&policy, session, txn, stmt)?;
        match plan {
            engine::core::CopyPlan::From(mut cs) => {
                cs.feed(data.as_bytes())?;
                let batch = cs.finish()?;
                core.commit_copy_in_txn_in_session(&policy, session, txn, batch)
                    .map(|o| format!("COPY {}", o.rows_affected))
            }
            // `COPY ... TO STDOUT`（Issue #3774）。件数・形式・オプションと、走査順の行を簡約表示にする。
            engine::core::CopyPlan::To(format, result, options) => Ok(format!(
                "COPY {} {format:?} {options:?} [{}]",
                result.rows.len(),
                rows_text(&result)
            )),
        }
    })();
    match r {
        Ok(shown) => shown,
        Err(e) => {
            txn.fail();
            format!("{}: {e}", e.wire_code())
        }
    }
}

/// 世界を組んで `stmts` を順に流す（失敗しても続ける。失敗後の `ROLLBACK TO` で復帰する形のため）。`extended` は
/// 拡張クエリ（Parse → Bind → Describe → Execute）で流す。`end` は `ROLLBACK` か `COMMIT`。
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_script_ddl(
    label: &str,
    ddls: &[&str],
    ddl: Ddl,
    extended: bool,
    extra: &[&str],
    stmts: &[&str],
    probes: &[&str],
    end: &str,
) -> Run {
    // 世界を作る関数の中で観測し、`after` は `with_world` の外（同じ core）で読む必要があるため、ここで組み直す。
    let (core, _g) = new_core(&format!("sql3737r-{label}-{ddl:?}-{extended}-{end}"));
    let mut session = ddl_session();
    for q in SETUP.iter().chain(extra.iter()) {
        auto(&core, "alice", &mut session, q);
    }
    if ddl == Ddl::Committed {
        for q in ddls {
            auto(&core, "alice", &mut session, q);
        }
    }
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    if ddl == Ddl::InTx {
        for q in ddls {
            tx_ok(&core, "alice", &mut session, &mut txn, q);
        }
    }
    let mut out = Vec::new();
    for sql in stmts {
        let control = sql.starts_with("SAVEPOINT")
            || sql.starts_with("ROLLBACK")
            || sql.starts_with("RELEASE");
        // `COPY ... FROM STDIN\n<データ>` の形の文は、簡易クエリの COPY として流す（Issue #3773。拡張クエリでは流さない）。
        if sql.starts_with("COPY ") {
            assert!(!extended, "COPY statements run as simple queries only");
            let shown = copy_in(&core, "alice", &mut session, &mut txn, sql);
            out.push(format!("{shown} [{:?}]", txn.status()));
            continue;
        }
        let r = if extended && !control {
            ext(&core, "alice", &mut session, &mut txn, sql)
        } else {
            tx(&core, "alice", &mut session, &mut txn, sql)
        };
        out.push(format!("{} [{:?}]", brief(&r), txn.status()));
    }
    let in_tx_probes = if txn.status() == engine::sql::transaction::TransactionStatus::Failed {
        Vec::new()
    } else {
        probes
            .iter()
            .map(|q| probe_in_tx(&core, &mut session, &mut txn, q))
            .collect()
    };
    // `Failed` の Tx は COMMIT できない（`25P02`）ので、ROLLBACK で閉じる。
    let end = if txn.status() == engine::sql::transaction::TransactionStatus::Failed {
        "ROLLBACK"
    } else {
        end
    };
    tx_ok(&core, "alice", &mut session, &mut txn, end);
    let after = probes
        .iter()
        .map(|q| probe_auto(&core, "alice", q))
        .collect();
    Run {
        stmts: out,
        probes: in_tx_probes,
        after,
    }
}

/// オラクル（`Ddl::Committed`）と DDL を積んだ世界（簡易・拡張）を比べ、一致を確かめて DDL 済みの簡易の観測を返す。
/// `ROLLBACK` 終端のとき、DDL の効果（`audit.z` 列・`pubx` 表）は probe に現れない形で組むこと。
pub(crate) fn assert_oracle(
    label: &str,
    extra: &[&str],
    stmts: &[&str],
    probes: &[&str],
    end: &str,
) -> Run {
    assert_oracle_ddl(label, &PUBLIC_DDL, extra, stmts, probes, end)
}

/// [`assert_oracle`] の DDL 列を指定できる版。
pub(crate) fn assert_oracle_ddl(
    label: &str,
    ddls: &[&str],
    extra: &[&str],
    stmts: &[&str],
    probes: &[&str],
    end: &str,
) -> Run {
    let r = |ddl, extended| run_script_ddl(label, ddls, ddl, extended, extra, stmts, probes, end);
    let want = r(Ddl::Committed, false);
    let got = r(Ddl::InTx, false);
    assert_eq!(got, want, "{label}: simple query vs committed-DDL oracle");
    let want_ext = r(Ddl::Committed, true);
    let got_ext = r(Ddl::InTx, true);
    assert_eq!(
        got_ext, want_ext,
        "{label}: extended query vs committed-DDL oracle"
    );
    assert_eq!(
        got_ext, got,
        "{label}: extended and simple query agree on results"
    );
    got
}
