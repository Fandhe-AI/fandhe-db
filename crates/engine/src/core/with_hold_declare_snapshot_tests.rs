//! `DECLARE ... WITH HOLD` の途中にビュー置換を差し込み、行と定義の指紋が同じ読み取り源で揃うことを固定する
//! （ADR `sql-cursor-with-hold.md` D4・Issue #4403）。許される組は「置換前どうし」か「置換後どうし」だけ。

use super::declare_stage_hook::{install, DeclareStage};
use super::EngineCore;
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::exec::Cell;
use crate::sql::mode::SessionState;
use crate::sql::SqlOutcome;
use crate::storage::{Storage, Visibility};
use std::sync::Arc;

struct Cleanup(std::path::PathBuf);

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn ctx() -> PolicyContext {
    PolicyContext::with_visibilities("alice", [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn op_session() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    assert!(s.bind_resolution_tenant("alice"));
    s
}

fn world(tag: &str) -> (Arc<EngineCore>, Cleanup) {
    let path = std::env::temp_dir().join(format!(
        "with-hold-declare-{tag}-{}-{:?}.redb",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_file(&path);
    let cleanup = Cleanup(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = Arc::new(
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
            .accept_with_hold_cursors_for_tests(),
    );
    let mut s = op_session();
    let c = ctx();
    let mut run = |sql: &str| {
        core.execute_sql_in_session(&c, &mut s, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    };
    run("CREATE TABLE tb (n INTEGER)");
    for i in 1..=3 {
        run(&format!(
            "INSERT INTO tb (n) VALUES ({i}) USING OPERATION_ID 'seed-{i}'"
        ));
    }
    run("CREATE VIEW vb AS SELECT n FROM tb WHERE n <= 2");
    (core, cleanup)
}

const REPLACE: &str = "CREATE OR REPLACE VIEW vb AS SELECT n FROM tb WHERE n >= 2";
const DECL: &str = "DECLARE h CURSOR WITH HOLD FOR SELECT n FROM vb LIMIT 100";

/// `stage` に達した時点で別セッションがビューを置換する。
fn replace_at(core: &Arc<EngineCore>, stage: DeclareStage) -> super::declare_stage_hook::HookGuard {
    let core = Arc::clone(core);
    let mut done = false;
    install(move |s| {
        if s == stage && !done {
            done = true;
            let mut other = op_session();
            core.execute_sql_in_session(&ctx(), &mut other, REPLACE)
                .expect("replace view");
        }
    })
}

fn fetch_all<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    txn: &mut crate::sql::transaction::SessionTransaction<'a>,
) -> Result<Vec<i64>, String> {
    // 各行の n を昇順で返す（件数だけでは置換前後の行の混在を見分けられない）。
    match core.execute_sql_in_txn(&ctx(), s, txn, "FETCH ALL FROM h") {
        Ok(SqlOutcome::Fetch(r)) => {
            let mut ns: Vec<i64> = r
                .rows
                .iter()
                .map(|row| match row.cells.first() {
                    Some(Cell::SignedInteger(n)) => *n,
                    other => panic!("{other:?}"),
                })
                .collect();
            ns.sort_unstable();
            Ok(ns)
        }
        Ok(other) => panic!("{other:?}"),
        Err(e) => Err(e.wire_code().to_string()),
    }
}

fn code<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    txn: &mut crate::sql::transaction::SessionTransaction<'a>,
    sql: &str,
) -> String {
    core.execute_sql_in_txn(&ctx(), s, txn, sql)
        .expect_err(sql)
        .wire_code()
        .to_string()
}

#[test]
fn replace_before_the_read_source_opens_pairs_new_rows_with_new_fingerprint() {
    let (core, _g) = world("entered");
    let _hook = replace_at(&core, DeclareStage::Entered);
    let mut s = op_session();
    let mut txn = core.new_session_transaction();
    core.execute_sql_in_txn(&ctx(), &mut s, &mut txn, DECL)
        .expect("declare");
    // 置換後の行 {2,3} と置換後の指紋なので、再検査を通って全行を返す。
    assert_eq!(fetch_all(&core, &mut s, &mut txn), Ok(vec![2, 3]));
}

#[test]
fn replace_after_the_read_source_opens_pairs_old_rows_with_old_fingerprint() {
    for stage in [
        DeclareStage::ReadSourceOpened,
        DeclareStage::Validated,
        DeclareStage::PremiseCaptured,
    ] {
        let (core, _g) = world("later");
        let _hook = replace_at(&core, stage);
        let mut s = op_session();
        let mut txn = core.new_session_transaction();
        core.execute_sql_in_txn(&ctx(), &mut s, &mut txn, DECL)
            .expect("declare");
        // 置換前の行 {1,2} と置換前の指紋。確定状態は置換後なので再検査が閉じる。
        assert_eq!(
            fetch_all(&core, &mut s, &mut txn),
            Err("55000".into()),
            "{stage:?}"
        );
        assert_eq!(
            code(&core, &mut s, &mut txn, "FETCH ALL FROM h"),
            "34000",
            "{stage:?}"
        );
    }
}

#[test]
fn begin_snapshot_branch_keeps_old_rows_with_old_fingerprint() {
    let (core, _g) = world("begin");
    let _hook = replace_at(&core, DeclareStage::Validated);
    let mut s = op_session();
    let mut txn = core.new_session_transaction();
    core.execute_sql_in_txn(&ctx(), &mut s, &mut txn, "BEGIN")
        .expect("begin");
    core.execute_sql_in_txn(&ctx(), &mut s, &mut txn, DECL)
        .expect("declare");
    core.execute_sql_in_txn(&ctx(), &mut s, &mut txn, "COMMIT")
        .expect("commit");
    assert_eq!(fetch_all(&core, &mut s, &mut txn), Err("55000".into()));
}
