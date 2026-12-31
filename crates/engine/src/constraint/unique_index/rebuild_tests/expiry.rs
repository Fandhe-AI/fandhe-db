//! 文・`COMMIT` の途中で Tx の時間の上限を過ぎたとき、作り直しがちょうど 1 commit 分だけ進むことの試験（TABLE-16・
//! SQL-31、Issue #4661。設計記録: `docs/design/unique-index-split-rebuild.md` 2 節）。
//!
//! 進める所は、Tx の後始末と文の区間の持ち主の 2 つある。時計をどの読み取りで進めても、二重に進めず、取りこぼさない。

use super::limits::with_admin;
use super::rename::*;
use super::resume::*;
use super::*;
use crate::interrupt::schedule_clock_jump;
use crate::sql::transaction::{SessionTransaction, TransactionStatus};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// 上限（既定 20 秒）を確実に過ぎる進み幅。
const JUMP: Duration = Duration::from_secs(3600);
const OTHER: &str = "INSERT INTO other (id) VALUES (2)";
/// `uy` も作り直しが残る表で、確定のときに検査する外部キーを持つ。
const SECOND: &str = "INSERT INTO uy (id, a, p) VALUES (900, 900, 1)";
const COMMIT: &str = "COMMIT";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Form {
    Explicit,
    /// 複数文の簡易クエリの暗黙 Tx。
    Message,
    /// 自動コミットの 1 文。前の文は、別の明示 Tx で流して取り消す（登録だけが残る）。
    Autocommit,
}

fn template(label: &str) -> (CleanupGuard, PathBuf) {
    let (guard, path) = stuck(label);
    let rows: Vec<String> = (1..=ROWS).map(|i| format!("({i}, {i}, 1)")).collect();
    run(&path, &OTHER_TABLE);
    run(
        &path,
        &[
            "CREATE TABLE uy (id INT PRIMARY KEY, a INT UNIQUE, \
             p INT REFERENCES other (id) DEFERRABLE INITIALLY DEFERRED)",
            &format!("INSERT INTO uy (id, a, p) VALUES {}", rows.join(", ")),
        ],
    );
    with_admin(&path);
    let db = redb::Database::create(&path).expect("open raw");
    let txn = db.begin_write().expect("begin");
    let index = crate::catalog::user_uniq_table_name("uy");
    assert!(txn
        .delete_table(crate::catalog::user_uniq_table_def(&index))
        .expect("delete"));
    txn.commit().expect("commit");
    (guard, path)
}

fn step<'e>(
    core: &'e EngineCore,
    form: Form,
    ctx: &PolicyContext,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'e>,
    sql: &str,
) -> Result<(), String> {
    match (form, sql) {
        (Form::Message, COMMIT) => txn.commit_implicit(session),
        _ => core.execute_sql_in_txn(ctx, session, txn, sql).map(|_| ()),
    }
    .map_err(|e| e.wire_code().to_string())
}

/// `earlier` の後の `sql` の途中で、時計の `after` 回目の読み取りから上限を過ぎさせる。戻り値は
/// `(結果, 作り直しの commit の数, 残った登録)`。
fn expire_at(
    template: &Path,
    form: Form,
    earlier: &[&str],
    sql: &str,
    after: u64,
) -> (Result<(), String>, usize, Vec<String>) {
    let path = unique_db_path("uniq-expiry-copy");
    let _guard = CleanupGuard(path.clone());
    std::fs::copy(template, &path).expect("copy");
    let core = Arc::new(EngineCore::open(&path).expect("open"));
    let (ctx, mut session) = role_session(ADMIN);
    let mut txn = core.new_session_transaction();
    if form == Form::Message {
        core.begin_implicit_transaction(&mut txn, &session)
            .expect("begin");
    }
    let mut exec = |txn: &mut _, sql: &str| step(&core, form, &ctx, &mut session, txn, sql);
    if form != Form::Message {
        exec(&mut txn, "BEGIN").expect("begin");
    }
    for sql in earlier {
        exec(&mut txn, sql).expect(sql);
    }
    if form == Form::Autocommit {
        exec(&mut txn, "ROLLBACK").expect("rollback");
    }
    let (result, steps) = count_steps(&core, || {
        let _jump = schedule_clock_jump(after, JUMP);
        exec(&mut txn, sql)
    });
    if form == Form::Explicit && result.is_err() {
        let ended = count_steps(&core, || exec(&mut txn, "ROLLBACK"));
        assert_eq!(ended, (Ok(()), 0), "{sql}, read {after}");
    }
    let pending = core.storage_handle().pending_rebuilds();
    (result, steps, pending.tables_for_test("t1"))
}

/// 上限を過ぎる位置を、文が成功するまで 1 つずつ後ろへずらす。失敗した回の `(commit の数, 残った登録)` を返す。
fn sweep(template: &Path, form: Form, earlier: &[&str], sql: &str) -> Vec<(usize, Vec<String>)> {
    let mut failed = Vec::new();
    for after in 0.. {
        let (result, steps, pending) = expire_at(template, form, earlier, sql, after);
        match result {
            Ok(()) => break,
            Err(code) => assert_eq!(code, "54000", "{form:?}: {sql}, read {after}"),
        }
        failed.push((steps, pending));
    }
    assert!(!failed.is_empty(), "{form:?}: {sql} never expired");
    failed
}

/// 前の文が作り直した表 `ux` と、途中で終わる文の表 `uy` のどちらかが、ちょうど 1 commit 分だけ進む。
#[test]
fn a_statement_that_expires_advances_exactly_one_of_the_tables() {
    let (_g, path) = template("uniq-expiry-two");
    for form in [Form::Explicit, Form::Message] {
        let failed = sweep(&path, form, &[INSERT], SECOND);
        assert!(
            failed.iter().all(|(steps, _)| *steps == 1),
            "{form:?}: {failed:?}"
        );
        // 依頼の前に過ぎれば前の文の表、後に過ぎれば今の文の表。両方の位置を通っている。
        let kept = |(_, pending): &(usize, Vec<String>)| pending.iter().any(|t| t == "ux");
        assert!(!failed.iter().all(kept), "{form:?}: {failed:?}");
        assert!(failed.iter().any(kept), "{form:?}: {failed:?}");
    }
}

/// 前の文に作り直しが無くても、今の文が作り直しを始めた後に過ぎれば取りこぼさない。自動コミットの文は、同じ表が
/// 登録済みでも二重に進めない。
#[test]
fn a_statement_that_expires_after_it_requested_a_rebuild_advances_once() {
    const UPDATE: &str = "UPDATE uy SET a = other.id + 5000 FROM other WHERE uy.id = other.id";
    let (_g, path) = template("uniq-expiry-own");
    for (form, earlier, sql) in [
        (Form::Explicit, OTHER, SECOND),
        (Form::Message, OTHER, SECOND),
        (Form::Autocommit, SECOND, UPDATE),
    ] {
        let failed = sweep(&path, form, &[earlier], sql);
        let steps: Vec<usize> = failed.iter().map(|(steps, _)| *steps).collect();
        assert!(steps.is_sorted(), "{form:?}: {steps:?}");
        assert_eq!(steps.last(), Some(&1), "{form:?}: {steps:?}");
    }
}

/// 確定のときの外部キーの検査の途中で過ぎても、書いた表が 1 commit 分進む。
#[test]
fn a_commit_that_expires_during_its_checks_advances_once() {
    let (_g, path) = template("uniq-expiry-commit");
    for form in [Form::Explicit, Form::Message] {
        let failed = sweep(&path, form, &[INSERT, SECOND], COMMIT);
        assert!(
            failed.iter().all(|(steps, _)| *steps == 1),
            "{form:?}: {failed:?}"
        );
    }
}

/// 登録の残る `ux` へ書く PL/pgSQL の本体を、自動コミットの内部の入口で実行する。`after` は [`expire_at`] と同じ。
/// 失敗しても暗黙 Tx は残らない。戻り値は `(エラーのコード, 作り直しの commit の数)`。
fn fail_in_body(template: &Path, body: &str, after: u64) -> (String, usize) {
    let path = unique_db_path("uniq-expiry-body");
    let _guard = CleanupGuard(path.clone());
    std::fs::copy(template, &path).expect("copy");
    let core = Arc::new(EngineCore::open(&path).expect("open"));
    let (ctx, mut session) = role_session(ADMIN);
    let mut txn = core.new_session_transaction();
    for sql in ["BEGIN", INSERT, "ROLLBACK"] {
        core.execute_sql_in_txn(&ctx, &mut session, &mut txn, sql)
            .expect(sql);
    }
    let (result, steps) = count_steps(&core, || {
        let _jump = schedule_clock_jump(after, JUMP);
        core.run_plpgsql_autocommit_for_test(&ctx, &mut session, &mut txn, body)
    });
    let code = result.expect_err("the body fails").wire_code().to_string();
    assert_eq!(
        txn.status(),
        TransactionStatus::Idle,
        "{code}, read {after}"
    );
    (code, steps)
}

/// PL/pgSQL の本体を自動コミットで実行する入口も、書いた後に上限を過ぎれば 1 commit 分進める。ほかの失敗では
/// 進めない。本体は最後の文で必ず失敗するので、確定の側が進めた分は混ざらない。
#[test]
fn a_routine_body_that_expires_advances_once() {
    let (_g, path) = template("uniq-expiry-routine");
    let body = format!("BEGIN {INSERT}; {OTHER}; {OTHER}; RETURN 1; END");
    let mut steps = Vec::new();
    for after in 0.. {
        let (code, advanced) = fail_in_body(&path, &body, after);
        if code == "23505" {
            assert_eq!(advanced, 0);
            break;
        }
        assert_eq!(code, "54000", "read {after}");
        steps.push(advanced);
    }
    assert!(steps.is_sorted(), "{steps:?}");
    assert_eq!(steps.last(), Some(&1), "{steps:?}");
}
