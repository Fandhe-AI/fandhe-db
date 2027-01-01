//! 大きい作り直しを小さい commit に分け、文をやり直すことの試験（TABLE-16、Issue #4661。設計記録:
//! `docs/design/unique-index-split-rebuild.md`）。
//!
//! 変更ログの上限を小さくして、40 行の表が 1 回の commit では作り直せない状態を作る。commit の合間は同期点で
//! 固定する（時間に頼らない）。最も重い誤りは、作りかけの索引で判定して重複を通すことと、作り直しの間に
//! 変わった権限・定義を見落として書くこと。

use super::rename::*;
use super::*;
use crate::catalog::role::{RoleAttributes, RoleDef};
use crate::sql::transaction::{SessionTransaction, TransactionStatus};
use crate::test_sync::SyncPoint;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

const NAMES: Names<'static> = ["id", "a2", "k", "v"];
pub(super) const INSERT: &str = "INSERT INTO ux (id, a2, k, v) VALUES (900, 900, 900, 'n')";

/// 索引を持たない（列の改名で消えた）大きい表 `ux` の DB。改名の前に作られたキーは残っていない。
pub(super) fn stuck(label: &str) -> (CleanupGuard, PathBuf) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    seed_all_kinds(&path);
    run(&path, &["ALTER TABLE ux RENAME COLUMN a TO a2"]);
    delete_index_table(&path);
    (guard, path)
}

/// 作り直しの commit のたびに（writer を放した後で）`f(core, 何回目か)` を呼ぶ。
pub(super) fn on_step(
    core: &Arc<EngineCore>,
    f: impl Fn(&EngineCore, usize) + Send + Sync + 'static,
) {
    let weak = Arc::downgrade(core);
    let steps = AtomicUsize::new(0);
    core.storage_handle().set_sync_hook(Some(Arc::new(move |p| {
        if p == SyncPoint::UniqueIndexRebuildStepCommitted {
            let core = weak.upgrade().expect("core");
            f(&core, steps.fetch_add(1, Ordering::SeqCst) + 1);
        }
    })));
}

/// 作り直しの commit の数を数えながら `f` を実行する。
pub(super) fn count_steps<T>(core: &Arc<EngineCore>, f: impl FnOnce() -> T) -> (T, usize) {
    let steps = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&steps);
    on_step(core, move |_, _| {
        seen.fetch_add(1, Ordering::SeqCst);
    });
    let out = f();
    core.storage_handle().set_sync_hook(None);
    let n = steps.load(Ordering::SeqCst);
    (out, n)
}

pub(super) fn limited(path: &Path) -> Arc<EngineCore> {
    Arc::new(open_limited(path))
}

/// 完成した索引を持つか（作りかけ・無しは偽）。
pub(super) fn is_complete(path: &Path, tenant: &str) -> bool {
    marker(&entries(path, tenant))
        .is_some_and(|m| m.get(..4) == Some(FORMAT_VERSION.to_be_bytes().as_slice()))
}

/// 以前は書けないままになった DB が、普通の 1 回の書き込みで回復する。どの形の文も失敗を見せない。
#[test]
fn a_stuck_table_recovers_with_an_ordinary_statement() {
    for sql in [
        INSERT,
        "UPDATE ux SET a2 = 900 WHERE id = 8",
        "INSERT INTO ux (id, a2, k, v) VALUES (8, 900, 900, 'n') ON CONFLICT (id) DO UPDATE SET a2 = 900",
        "INSERT INTO ux (id, a2, k, v) VALUES (900, 900, 900, 'n') ON CONFLICT DO NOTHING",
        "MERGE INTO ux USING src AS s ON ux.id = s.id WHEN MATCHED THEN UPDATE SET a2 = s.n",
        "WITH x AS (UPDATE ux SET a2 = 900 WHERE a2 = 8 RETURNING a2) SELECT a2 FROM x LIMIT 100",
        "UPDATE ux SET a2 = 900 WHERE id IN (SELECT id FROM ux WHERE id = 8)",
    ] {
        let (_g, path) = stuck("uniq-resume-forms");
        run(
            &path,
            &[
                "CREATE TABLE src (id INT PRIMARY KEY, n INT)",
                "INSERT INTO src (id, n) VALUES (8, 900)",
            ],
        );
        {
            let core = limited(&path);
            let (result, steps) = count_steps(&core, || exec(&core, "t1", sql));
            assert_eq!(result, Ok(()), "{sql}");
            assert!(steps > 5, "{sql}: {steps} steps");
            let ((), again) = count_steps(&core, || {
                exec(&core, "t1", "UPDATE ux SET a2 = 901 WHERE id = 8").expect("next write");
            });
            assert_eq!(again, 0, "a finished index is not rebuilt");
        }
        assert!(is_complete(&path, "t1"), "{sql}");
        let rows = "SELECT id FROM ux WHERE a2 = 901";
        exec(&open_limited(&path), "t1", rows).expect(rows);
    }
}

/// 分けて作った索引は、一度に作った索引とバイト列で一致し、ほかのテナントの索引には触れない。
#[test]
fn the_split_index_equals_one_built_at_once() {
    let (_g, path) = stuck("uniq-resume-equal");
    {
        let core = limited(&path);
        exec(&core, "t10", INSERT).expect("t10");
        assert!(entries(&path_copy(&path).1, "t1").is_empty());
        for tenant in ["t1", "t2"] {
            exec(&core, tenant, INSERT).expect(tenant);
        }
    }
    assert_matches_rebuilt(&path, NAMES, 1000);
}

/// 開いている DB のファイルを写す（commit 済みの状態だけが見える。クラッシュの直後と同じ）。
fn path_copy(path: &Path) -> (CleanupGuard, PathBuf) {
    let copy = unique_db_path("uniq-resume-copy");
    std::fs::copy(path, &copy).expect("copy");
    (CleanupGuard(copy.clone()), copy)
}

/// どの commit の直後にクラッシュしても、重複を通さず、続きから作り終えた索引が正しい。
#[test]
fn a_crash_after_any_step_keeps_uniqueness_and_resumes() {
    let (_g, path) = stuck("uniq-resume-crash");
    let copies = Arc::new(std::sync::Mutex::new(Vec::new()));
    let total = {
        let core = limited(&path);
        let (from, sink) = (path.clone(), Arc::clone(&copies));
        on_step(&core, move |_, _| {
            sink.lock().expect("copies").push(path_copy(&from));
        });
        exec(&core, "t1", INSERT).expect("insert");
        core.storage_handle().set_sync_hook(None);
        let n = copies.lock().expect("copies").len();
        n
    };
    assert!(total > 5, "{total}");
    let copies = std::mem::take(&mut *copies.lock().expect("copies"));
    for (n, (_g, copy)) in copies.iter().enumerate() {
        assert_eq!(is_complete(copy, "t1"), n + 1 == total, "step {n}");
        let core = limited(copy);
        let duplicate = "INSERT INTO ux (id, a2, k, v) VALUES (901, 7, 901, 'm')";
        let (result, steps) = count_steps(&core, || exec(&core, "t1", duplicate));
        assert_eq!(result, Err("23505".to_string()), "step {n}");
        assert!(steps < total - n, "step {n}: restarted from the beginning");
        for tenant in ["t10", "t2"] {
            exec(&core, tenant, INSERT).expect(tenant);
        }
        drop(core);
        assert_matches_rebuilt(copy, NAMES, 1000);
    }
}

/// どこで取り消しても `57014` で、終わった分は残る。取り消しを繰り返しながら続けても必ず完成する。
#[test]
fn cancellation_keeps_the_finished_steps_and_repeated_attempts_complete() {
    let (_g, path) = stuck("uniq-resume-cancel");
    let mut attempts = 0;
    loop {
        let core = open_limited(&path);
        let result = {
            let _probe = crate::interrupt::install_fire_after_checks_counting_immediate(30);
            exec(&core, "t1", INSERT)
        };
        attempts += 1;
        assert!(attempts < 100, "no progress");
        match result {
            Ok(()) => break,
            Err(code) => assert_eq!(code, "57014"),
        }
    }
    assert!(attempts > 2, "{attempts}");
    for tenant in ["t10", "t2"] {
        exec(&open_limited(&path), tenant, INSERT).expect(tenant);
    }
    assert_matches_rebuilt(&path, NAMES, 1000);
}

/// commit の合間に、同じテナントの別の接続が書く。重複は `23505`、挿入・更新・削除は成功し、どちらの行も
/// 完成した索引に正しく入る。別のテナントは、どの合間にも待たずに書ける。
#[test]
fn other_connections_write_between_the_steps() {
    for at in 1..=8 {
        let (_g, path) = stuck("uniq-resume-between");
        {
            let core = limited(&path);
            let foreign = Arc::new(AtomicUsize::new(0));
            let seen = Arc::clone(&foreign);
            on_step(&core, move |core, step| {
                // `DELETE` は索引を作り直さないので、どの合間でも作り直しの commit を入れ子に起こさない。
                exec(core, "t2", "DELETE FROM ux WHERE id = -1").expect("other tenant");
                seen.fetch_add(1, Ordering::SeqCst);
                if step != at {
                    return;
                }
                for sql in [
                    "DELETE FROM ux WHERE id = 1",
                    "DELETE FROM ux WHERE id = 40",
                ] {
                    exec(core, "t1", sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
                }
                for duplicate in [
                    "INSERT INTO ux (id, a2, k, v) VALUES (950, 7, 950, 'm')",
                    "UPDATE ux SET a2 = 7 WHERE id = 30",
                ] {
                    let got = exec(core, "t1", duplicate);
                    assert_eq!(got, Err("23505".to_string()), "{duplicate}");
                }
                for sql in [
                    "INSERT INTO ux (id, a2, k, v) VALUES (1, 2001, 2001, 'V1')",
                    "UPDATE ux SET a2 = 2003 WHERE id = 2",
                    "UPDATE ux SET a2 = 2005 WHERE id = 39",
                ] {
                    exec(core, "t1", sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
                }
            });
            exec(&core, "t1", INSERT).expect("insert");
            core.storage_handle().set_sync_hook(None);
            assert!(foreign.load(Ordering::SeqCst) >= at);
            for tenant in ["t10", "t2"] {
                exec(&core, tenant, INSERT).expect(tenant);
            }
            exec(
                &core,
                "t1",
                "INSERT INTO ux (id, a2, k, v) VALUES (40, 2, 2, 'V40')",
            )
            .expect("the old key of a changed row and the deleted row are free");
        }
        let core = open_limited(&path);
        for taken in [2001, 2003, 2005] {
            let sql = format!("INSERT INTO ux (id, a2, k, v) VALUES (960, {taken}, 960, 'q')");
            assert_eq!(
                exec(&core, "t1", &sql),
                Err("23505".to_string()),
                "{at}: {sql}"
            );
        }
        drop(core);
        assert_matches_rebuilt(&path, NAMES, 1000);
    }
}

/// 作り直しの間に変わった定義で文を判定する。
#[test]
fn the_statement_is_judged_against_the_definitions_after_the_rebuild() {
    for (ddl, sql, expected) in [
        ("DROP TABLE ux", INSERT, Err("42P01")),
        ("ALTER TABLE ux RENAME COLUMN v TO w", INSERT, Err("42703")),
        (
            "DROP INDEX ux_half; DROP INDEX ux_part; DROP INDEX ux_typed; ALTER TABLE ux ALTER COLUMN a2 TYPE TEXT",
            INSERT,
            Err("22000"),
        ),
        (
            "ALTER TABLE ux ADD CONSTRAINT ck CHECK (a2 < 900)",
            INSERT,
            Err("23514"),
        ),
        ("DROP INDEX ux_part", INSERT, Ok(())),
        ("TRUNCATE ux", INSERT, Ok(())),
    ] {
        let (_g, path) = stuck("uniq-resume-ddl");
        // 型の変更は全テナントの行を 1 commit で書き直すので、その分だけ上限を広げる。
        let core = Arc::new(open_with_max_keys(&path, 400));
        on_step(&core, move |core, step| {
            if step == 2 {
                for one in ddl.split("; ") {
                    exec(core, "t1", one).unwrap_or_else(|e| panic!("{one}: {e}"));
                }
            }
        });
        let result = exec(&core, "t1", sql);
        assert_eq!(result, expected.map_err(str::to_string), "{ddl}");
        core.storage_handle().set_sync_hook(None);
        if ddl == "TRUNCATE ux" {
            let reuse = "INSERT INTO ux (id, a2, k, v) VALUES (7, 7, 7, 'V7')";
            exec(&core, "t1", reuse).expect("no keys of the truncated rows remain");
        }
    }
}

/// 同名で作り直された表には、新しい表の行と宣言で書く。
#[test]
fn a_table_recreated_during_the_rebuild_is_written_with_its_new_definition() {
    let (_g, path) = stuck("uniq-resume-recreate");
    let core = limited(&path);
    on_step(&core, |core, step| {
        if step == 3 {
            for sql in [
                "DROP TABLE ux",
                "CREATE TABLE ux (id INT PRIMARY KEY, a2 INT, k INT UNIQUE, v TEXT)",
                "INSERT INTO ux (id, a2, k, v) VALUES (1, 1, 900, 'x')",
            ] {
                exec(core, "t1", sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
            }
        }
    });
    assert_eq!(exec(&core, "t1", INSERT), Err("23505".to_string()));
    core.storage_handle().set_sync_hook(None);
    let ok = "INSERT INTO ux (id, a2, k, v) VALUES (7, 1, 7, 'V7')";
    exec(&core, "t1", ok).expect("only the new constraints apply");
}

pub(super) const ADMIN: u64 = 1;
pub(super) const ALICE: u64 = 2;

/// 初期ロール（`ADMIN`）と、`ux` への `INSERT` だけを持つ `ALICE` を足す。
pub(super) fn with_roles(core: &EngineCore) {
    for name in ["admin_r", "alice"] {
        core.storage_handle()
            .create_role("t1", &role(name))
            .expect("role");
    }
    as_role(core, ADMIN, "GRANT INSERT, SELECT ON ux TO alice").expect("grant");
}

/// [`role_session`] の `ADMIN` が束縛するロールだけを足す（SQL を通さない）。
pub(super) fn with_admin_role(path: &std::path::Path) {
    EngineCore::open(path)
        .expect("open")
        .storage_handle()
        .create_role("t1", &role("admin_r"))
        .expect("role");
}

pub(super) fn role(name: &str) -> RoleDef {
    RoleDef {
        id: 0,
        name: name.to_string(),
        attributes: RoleAttributes::default(),
        connection_limit: -1,
        valid_until: None,
        scram_verifier: Vec::new(),
        legacy_phc: Vec::new(),
    }
}

pub(super) fn role_session(role: u64) -> (PolicyContext, SessionState) {
    let ctx = PolicyContext::with_visibilities("t1", [Visibility::Public, Visibility::Private])
        .expect("valid tenant");
    let mut session = SessionState::default();
    session.bind_role_ids(role, role);
    assert!(session.bind_resolution_tenant("t1"));
    if role == ADMIN {
        session.allow_ddl();
    }
    (ctx, session)
}

pub(super) fn as_role(core: &EngineCore, role: u64, sql: &str) -> Result<(), String> {
    let (ctx, mut session) = role_session(role);
    core.execute_sql_in_session(&ctx, &mut session, sql)
        .map(|_| ())
        .map_err(|e| e.wire_code().to_string())
}

/// 準備済み文を Bind まで行い、Execute する（拡張クエリの自動コミット）。
fn prepared_as_role(core: &EngineCore, role: u64, sql: &str) -> Result<(), String> {
    let (ctx, mut session) = role_session(role);
    let mut txn = core.new_session_transaction();
    let prepared = core
        .parse_sql_prepared_with_declared_in_session(&session, sql, &[])
        .expect("parse");
    let parsed = core
        .bind_prepared_in_txn(&session, &txn, &prepared, &[])
        .expect("bind");
    core.execute_prepared_in_txn(&ctx, &mut session, &mut txn, &prepared, &parsed)
        .map(|_| ())
        .map_err(|e| e.wire_code().to_string())
}

/// Sync 区間の暗黙 Tx の最初の文として Bind・Execute し、確定する（ドライバの自動コミットの書き込み）。
fn section_as_role(core: &EngineCore, role: u64, sql: &str) -> Result<(), String> {
    let (ctx, mut session) = role_session(role);
    let mut txn = core.new_session_transaction();
    in_section(core, &ctx, &mut session, &mut txn, sql)?;
    txn.commit_implicit(&mut session).expect("commit");
    Ok(())
}

/// 区間が無ければ開き、その中で 1 文を実行する。区間の世代は、作り直しを挟んでも変わらない。
pub(super) fn in_section<'e>(
    core: &'e EngineCore,
    ctx: &PolicyContext,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'e>,
    sql: &str,
) -> Result<(), String> {
    let prepared = core
        .parse_sql_prepared_with_declared_in_session(session, sql, &[])
        .expect("parse");
    let parsed = core
        .bind_prepared_in_txn(session, txn, &prepared, &[])
        .expect("bind");
    if !txn.is_implicit_active() {
        assert!(core
            .begin_sync_section_transaction(txn, session, &parsed)
            .expect("begin"));
    }
    let generation = txn.active_generation();
    let result = core.execute_prepared_in_txn(ctx, session, txn, &prepared, &parsed);
    match result {
        Ok(_) => {
            assert!(txn.is_sync_section_active());
            assert_eq!(txn.active_generation(), generation);
            Ok(())
        }
        Err(e) => {
            assert_eq!(txn.status(), TransactionStatus::Idle, "writer released");
            Err(e.wire_code().to_string())
        }
    }
}

/// ドライバの自動コミットの書き込み（Sync 区間の最初の文）は、失敗を見せずに回復する。区間の途中の文と複数文の
/// 簡易クエリは、前の文を失わせないためやり直さず、作り直しを終えて `54000` を 1 回返す。
#[test]
fn implicit_transactions_finish_the_rebuild() {
    let (_g, path) = stuck("uniq-resume-section");
    with_admin_role(&path);
    let core = limited(&path);
    let (result, steps) = count_steps(&core, || section_as_role(&core, ADMIN, INSERT));
    assert_eq!(result, Ok(()));
    assert!(steps > 5, "{steps}");
    let duplicate = "INSERT INTO ux (id, a2, k, v) VALUES (901, 900, 901, 'm')";
    let result = section_as_role(&core, ADMIN, duplicate);
    assert_eq!(result, Err("23505".to_string()));

    // 行ロックだけを残す文も、後の文のやり直しで失わせない。
    const LOCK: &str = "SELECT id FROM other WHERE id = 1 FOR UPDATE";
    const OTHER: &str = "INSERT INTO other (id) VALUES (2)";
    type Attempt = fn(&EngineCore, &str, bool) -> Result<(), String>;
    let entries: [(&str, Attempt); 2] = [("section", section_pair), ("message", message_pair)];
    for (label, attempt) in entries {
        for first in [OTHER, LOCK] {
            for copy in [false, true] {
                let case = format!("{label}, {first}, copy: {copy}");
                let (_g, path) = stuck("uniq-resume-implicit");
                run(&path, &OTHER_TABLE);
                with_admin_role(&path);
                let core = limited(&path);
                let (result, steps) = count_steps(&core, || attempt(&core, first, copy));
                assert_eq!(result, Err("54000".to_string()), "{case}");
                assert!(steps > 5, "{case}: {steps}");
                // 前の文も取り消されているので、同じ行をもう一度入れられる。
                let again = count_steps(&core, || attempt(&core, first, copy));
                assert_eq!(again, (Ok(()), 0), "{case}");
            }
        }
    }
}

pub(super) const OTHER_TABLE: [&str; 2] = [
    "CREATE TABLE other (id INT PRIMARY KEY)",
    "INSERT INTO other (id) VALUES (1)",
];

/// `first` の後に、同じ Sync 区間で `ux` へ書く。
pub(super) fn section_pair(core: &EngineCore, first: &str, copy: bool) -> Result<(), String> {
    let (ctx, mut session) = role_session(ADMIN);
    let mut txn = core.new_session_transaction();
    in_section(core, &ctx, &mut session, &mut txn, first)?;
    if copy {
        copy_in_txn(core, &ctx, &mut session, &mut txn)?;
    } else {
        in_section(core, &ctx, &mut session, &mut txn, INSERT)?;
    }
    txn.commit_implicit(&mut session)
        .map_err(|e| e.wire_code().to_string())
}

/// `first` の後に、同じメッセージの暗黙 Tx で `ux` へ書く（複数文の簡易クエリ）。
pub(super) fn message_pair(core: &EngineCore, first: &str, copy: bool) -> Result<(), String> {
    let (ctx, mut session) = role_session(ADMIN);
    let mut txn = core.new_session_transaction();
    core.begin_implicit_transaction(&mut txn, &session)
        .expect("begin");
    let mut step = |sql: &str| {
        core.execute_sql_in_txn(&ctx, &mut session, &mut txn, sql)
            .map(|_| ())
            .map_err(|e| e.wire_code().to_string())
    };
    step(first)?;
    if copy {
        copy_in_txn(core, &ctx, &mut session, &mut txn)?;
    } else {
        step(INSERT)?;
    }
    txn.commit_implicit(&mut session)
        .map_err(|e| e.wire_code().to_string())
}

/// 開いている Tx の中で、`COPY` で 1 行を `ux` へ入れる。
pub(super) fn copy_in_txn<'e>(
    core: &'e EngineCore,
    ctx: &PolicyContext,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'e>,
) -> Result<(), String> {
    let crate::core::CopyPlan::From(mut state) = core
        .begin_copy_in_txn(ctx, session, txn, "COPY ux (id, a2, k, v) FROM STDIN")
        .expect("begin copy")
    else {
        panic!("copy in expected");
    };
    state.feed(b"900\t900\t900\tn\n").expect("feed");
    core.commit_copy_in_txn(ctx, txn, state.finish().expect("finish"))
        .map(|_| ())
        .map_err(|e| e.wire_code().to_string())
}

/// DDL を積んだ暗黙 Tx は文の中で作り直しを試みる。収まらなくても、同じメッセージの再試行のたびに進んで必ず通る。
#[test]
fn retrying_an_implicit_transaction_with_ddl_always_makes_progress() {
    let (_g, path) = stuck("uniq-resume-implicit-ddl");
    let core = limited(&path);
    with_roles(&core);
    let attempt = || message_pair(&core, OTHER_TABLE[0], false);
    let mut attempts = 0;
    loop {
        let (result, steps) = count_steps(&core, attempt);
        attempts += 1;
        assert!(steps <= 1, "{steps} commits in one message");
        assert!(attempts < 100, "no progress");
        match result {
            Ok(()) => break,
            Err(code) => assert_eq!(code, "54000"),
        }
    }
    assert!(attempts > 3, "{attempts}");
}

/// 作り直しの間の `REVOKE` と行ポリシーの変更は、やり直した文を拒否する（簡易・拡張クエリ・Sync 区間）。
#[test]
fn privileges_and_policies_changed_during_the_rebuild_reject_the_statement() {
    type Execute = fn(&EngineCore, u64, &str) -> Result<(), String>;
    let entries: [Execute; 3] = [as_role, prepared_as_role, section_as_role];
    for execute in entries {
        for change in [
            None,
            Some("REVOKE INSERT ON ux FROM alice"),
            Some("CREATE POLICY p ON ux USING (true) WITH CHECK (a2 < 900)"),
        ] {
            let (_g, path) = stuck("uniq-resume-acl");
            let core = limited(&path);
            with_roles(&core);
            on_step(&core, move |core, step| {
                if let (3, Some(sql)) = (step, change) {
                    as_role(core, ADMIN, sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
                    if sql.starts_with("CREATE POLICY") {
                        as_role(core, ADMIN, "ALTER TABLE ux ENABLE ROW LEVEL SECURITY")
                            .expect("enable");
                    }
                }
            });
            let result = execute(&core, ALICE, INSERT);
            let expected = change.map_or(Ok(()), |_| Err("42501".to_string()));
            assert_eq!(result, expected, "{change:?}");
            core.storage_handle().set_sync_hook(None);
            let (ctx, mut admin) = role_session(ADMIN);
            let select = "SELECT id FROM ux WHERE id = 900 LIMIT 5";
            let out = core.execute_sql_in_session(&ctx, &mut admin, select);
            let Ok(crate::sql::SqlOutcome::Query(found)) = out else {
                panic!("{out:?}");
            };
            assert_eq!(
                found.rows.len(),
                usize::from(change.is_none()),
                "{change:?}"
            );
        }
    }
}

// intentional: docs/design/unique-index-split-rebuild.md
/// 準備済み文の対象が作り直しの間に消えたら、初回の Execute と同じ `0A000` で拒否する。
#[test]
fn a_prepared_statement_is_not_retried_against_a_different_relation() {
    let (_g, path) = stuck("uniq-resume-prepared");
    let core = limited(&path);
    with_roles(&core);
    on_step(&core, |core, step| {
        if step == 3 {
            as_role(core, ADMIN, "DROP TABLE ux").expect("drop");
        }
    });
    let result = prepared_as_role(&core, ADMIN, INSERT);
    core.storage_handle().set_sync_hook(None);
    assert_eq!(result, Err("0A000".to_string()));
}

/// 権限の無い文・ポリシーに反する文は、作り直しも commit も起こさない。
#[test]
fn a_rejected_statement_does_not_start_a_rebuild() {
    let (_g, path) = stuck("uniq-resume-denied");
    let core = limited(&path);
    with_roles(&core);
    for sql in [
        "CREATE POLICY p ON ux USING (true) WITH CHECK (a2 < 900)",
        "ALTER TABLE ux ENABLE ROW LEVEL SECURITY",
    ] {
        as_role(&core, ADMIN, sql).expect(sql);
    }
    let txns = core.storage_handle().write_txn_creations();
    let update = "UPDATE ux SET a2 = 5000 WHERE id = 8";
    assert_eq!(as_role(&core, ALICE, update), Err("42501".to_string()));
    assert_eq!(
        core.storage_handle().write_txn_creations(),
        txns,
        "no writer taken"
    );
    let (result, steps) = count_steps(&core, || as_role(&core, ALICE, INSERT));
    assert_eq!((result, steps), (Err("42501".to_string()), 0));
}

/// 一意キー索引の表を全部消す（SCHEMA の中の表は内部の名前を持つため、接頭辞で探す）。
pub(super) fn delete_every_index_table(path: &Path) {
    let db = redb::Database::create(path).expect("open raw");
    let txn = db.begin_write().expect("begin");
    let prefix = crate::catalog::user_uniq_table_name("");
    let names: Vec<String> = txn
        .list_tables()
        .expect("list")
        .map(|t| t.name().to_string())
        .filter(|n| n.starts_with(&prefix))
        .collect();
    assert!(!names.is_empty());
    for name in &names {
        txn.delete_table(crate::catalog::user_uniq_table_def(name))
            .expect("delete");
    }
    txn.commit().expect("commit");
}

/// 取り消せない効果（ルーチン・トリガ・通知）の後に分かった文は二重に実行しない。`54000` を 1 回返し、
/// 次は通る。文言は固定で、名前を含まない。
#[test]
fn statements_with_irreversible_effects_fail_once_and_are_not_repeated() {
    // トリガは SCHEMA の中の表にだけ付けられる。
    let rows: Vec<String> = (1..=ROWS).map(|i| format!("({i}, {i})")).collect();
    let insert = "INSERT INTO s.tx (id, a) VALUES (900, 900)";
    let trigger = [
        "CREATE TRIGGER tr BEFORE INSERT ON s.tx FOR EACH ROW EXECUTE FUNCTION tf()",
        insert,
    ];
    let block = [
        "SELECT 1",
        "DO $$ BEGIN RAISE NOTICE 'fired'; INSERT INTO tx (id, a) VALUES (900, 900); END $$",
    ];
    for [setup, sql] in [trigger, block] {
        let path = unique_db_path("uniq-resume-effects");
        let _g = CleanupGuard(path.clone());
        run(
            &path,
            &[
                "CREATE SCHEMA s",
                "CREATE TABLE s.tx (id INT PRIMARY KEY, a INT UNIQUE)",
                &format!("INSERT INTO s.tx (id, a) VALUES {}", rows.join(", ")),
                "CREATE TABLE tx (id INT PRIMARY KEY, a INT UNIQUE)",
                &format!("INSERT INTO tx (id, a) VALUES {}", rows.join(", ")),
                "CREATE FUNCTION tf() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE NOTICE 'fired'; RETURN NEW; END $$",
                setup,
            ],
        );
        delete_every_index_table(&path);
        let core = open_limited(&path);
        let ctx = PolicyContext::with_visibilities("t1", [Visibility::Public, Visibility::Private])
            .expect("valid tenant");
        let mut session = SessionState::default();
        session.allow_ddl();
        core.load_session_udfs(&ctx, &mut session).expect("load");
        let mut run_once = || {
            let notices = crate::notice::StatementNotices::enter();
            let result = core.execute_sql_in_session(&ctx, &mut session, sql);
            (result.map(|_| ()), notices.finish().len())
        };
        let (result, notices) = run_once();
        let error = result.expect_err("reported once");
        assert_eq!((error.wire_code(), notices), ("54000", 1), "{sql}");
        assert_eq!(
            error.to_string(),
            "payload too large: unique index rebuild has not finished; completed work is kept, \
             retry the statement to continue"
        );
        let (result, notices) = run_once();
        assert!(result.is_ok(), "{sql}: {result:?}");
        assert_eq!(notices, 1, "{sql}");
    }
}

/// やり直しの入口を持たない書き込み（公開 API）も、作り直しを終えてから `54000` を返し、次は通る。
#[test]
fn a_write_without_a_retry_entry_finishes_the_rebuild_before_failing() {
    let (_g, path) = stuck("uniq-resume-copy-in");
    let core = limited(&path);
    let ctx = PolicyContext::with_visibilities("t1", [Visibility::Public, Visibility::Private])
        .expect("valid tenant");
    let mut session = SessionState::default();
    session.allow_ddl();
    let copy = || {
        let crate::core::CopyPlan::From(mut state) = core
            .begin_copy(&ctx, &session, "COPY ux (id, a2, k, v) FROM STDIN")
            .expect("begin copy")
        else {
            panic!("copy in expected");
        };
        state.feed(b"900\t900\t900\tn\n").expect("feed");
        core.commit_copy_in(&ctx, state.finish().expect("finish"))
            .map(|_| ())
            .map_err(|e| e.wire_code().to_string())
    };
    assert_eq!(copy(), Err("54000".to_string()));
    assert_eq!(count_steps(&core, copy), (Ok(()), 0));
}

/// 分割実行の DML は、ジョブを失敗させずに残りのチャンクだけを続ける。
#[test]
fn a_partitioned_update_continues_after_the_rebuild() {
    let (_g, path) = stuck("uniq-resume-partitioned");
    let core = limited(&path);
    let sql =
        "UPDATE ux SET a2 = a2 + 5000 WHERE id > 0 USING OPERATION_ID 'p1' PARTITIONED CHUNK 3";
    let (result, steps) = count_steps(&core, || exec(&core, "t1", sql));
    assert_eq!(result, Ok(()));
    assert!(steps > 5, "{steps}");
    let taken = "INSERT INTO ux (id, a2, k, v) VALUES (901, 5007, 901, 'm')";
    assert_eq!(exec(&core, "t1", taken), Err("23505".to_string()));
    let old = "INSERT INTO ux (id, a2, k, v) VALUES (902, 7, 902, 'o')";
    exec(&core, "t1", old).expect("the old key is free");
}

/// 作り直しの間に行ポリシーが作り直され、計算の版が変わった場合（Issue #4647）。まだ 1 つもチャンクを終えていない文は、
/// 新しいポリシーで最初から実行する。前の実行が終えたチャンクのあるジョブの再送は、計算を混ぜずに何も書かず `22023` に
/// する。捨てたチャンクで見た版を、終えたチャンクの版と取り違えないことの確認。
#[test]
fn a_policy_recreated_during_the_rebuild_never_mixes_arithmetic() {
    const POLICY: &str = "CREATE POLICY p ON ux USING (a2 / 2 <> 4)";
    const SQL: &str =
        "UPDATE ux SET k = k + 5000 WHERE id > 0 USING OPERATION_ID 'p1' PARTITIONED CHUNK 3";
    let changed = |core: &EngineCore| {
        let ctx = PolicyContext::with_visibilities("t1", [Visibility::Public, Visibility::Private])
            .expect("valid tenant");
        let mut session = SessionState::default();
        session.allow_ddl();
        let sql = "SELECT id FROM ux WHERE k > 5000 ORDER BY id LIMIT 100";
        match core.execute_sql_in_session(&ctx, &mut session, sql) {
            Ok(crate::sql::SqlOutcome::Query(q)) => q.rows.len(),
            other => panic!("{other:?}"),
        }
    };
    for resend in [false, true] {
        let (_g, path) = stuck("uniq-resume-policy");
        let core = limited(&path);
        exec_float(&core, "t1", POLICY);
        run_on(&core, &["ALTER TABLE ux ENABLE ROW LEVEL SECURITY"]);
        run_on(&core, &["ALTER TABLE ux FORCE ROW LEVEL SECURITY"]);
        if resend {
            // 3 チャンク目（`id` = 7）で一意違反にし、2 チャンク分（6 行）を commit した記録を残す。
            let taken = "INSERT INTO ux (id, a2, k, v) VALUES (950, 950, 5007, 'm')";
            exec(&core, "t1", taken).expect("conflicting row");
            assert_eq!(exec(&core, "t1", SQL), Err("VD001".to_string()));
            assert_eq!(changed(&core), 7, "two chunks and the conflicting row");
            exec(&core, "t1", "DELETE FROM ux WHERE id = 950").expect("remove");
        }
        drop(core);
        if resend {
            // 1 回目の実行が作り直した索引を消し、再送でも作り直しが要る状態にする。
            delete_index_table(&path);
        }

        let core = limited(&path);
        on_step(&core, |core, step| {
            if step == 2 {
                run_on(core, &["DROP POLICY p ON ux", POLICY]);
            }
        });
        let result = exec(&core, "t1", SQL);
        core.storage_handle().set_sync_hook(None);
        if resend {
            assert_eq!(result, Err("22023".to_string()));
            assert_eq!(changed(&core), 6, "nothing more is written");
        } else {
            assert_eq!(result, Ok(()));
            // 整数の計算では `a2` = 8・9 が見えない。倍精度なら 8 だけ。
            assert_eq!(changed(&core), 38);
        }
    }
}

fn run_on(core: &EngineCore, statements: &[&str]) {
    for sql in statements {
        exec(core, "t1", sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

/// 明示 Tx の中では作り直せない大きさでも、`BEGIN` からの再試行のたびに 1 commit 分だけ進み、必ず通る。
/// 登録はその表へ次に書いたときに作り直されるので、再起動で消えても進み続ける。
#[test]
fn retrying_an_explicit_transaction_always_makes_progress() {
    for restart in [false, true] {
        let (_g, path) = stuck("uniq-resume-explicit");
        let mut core = limited(&path);
        let mut attempts = 0;
        loop {
            if restart && attempts % 2 == 0 {
                drop(core);
                core = limited(&path);
            }
            let (result, steps) =
                count_steps(&core, || try_txn(&core, "t1", &["BEGIN", INSERT, "COMMIT"]));
            attempts += 1;
            assert!(steps <= 1, "{steps} commits in one transaction");
            assert!(attempts < 100, "no progress");
            match result {
                Ok(()) => break,
                Err(code) => assert_eq!(code, "54000"),
            }
        }
        assert!(attempts > 3, "{attempts}");
        drop(core);
        assert!(is_complete(&path, "t1"));
    }
}

/// 1 つの Tx を流し、最初の失敗の符号を返す（失敗したら `ROLLBACK` する）。
pub(super) fn try_txn(core: &EngineCore, tenant: &str, steps: &[&str]) -> Result<(), String> {
    let ctx = PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant");
    let mut session = SessionState::default();
    session.allow_ddl();
    let mut txn = core.new_session_transaction();
    for sql in steps {
        if let Err(e) = core.execute_sql_in_txn(&ctx, &mut session, &mut txn, sql) {
            core.execute_sql_in_txn(&ctx, &mut session, &mut txn, "ROLLBACK")
                .expect("rollback");
            return Err(e.wire_code().to_string());
        }
    }
    Ok(())
}

/// 無関係な表に書く Tx は、登録された作り直しを高々 1 commit 分しか進めず、その失敗の影響を受けない。
/// 別のテナントの Tx は何も進めない。
#[test]
fn an_unrelated_transaction_advances_one_step_and_never_fails_for_it() {
    const OTHER: [&str; 3] = ["BEGIN", "INSERT INTO other (id) VALUES (1)", "COMMIT"];
    let (_g, path) = stuck("uniq-resume-unrelated");
    run(&path, &["CREATE TABLE other (id INT PRIMARY KEY)"]);
    let core = limited(&path);
    let failed = try_txn(&core, "t1", &["BEGIN", INSERT, "COMMIT"]);
    assert_eq!(failed, Err("54000".to_string()));
    let pending = || {
        core.storage_handle()
            .pending_rebuilds()
            .tables_for_test("t1")
    };
    assert_eq!(pending(), ["ux"]);

    let (result, steps) = count_steps(&core, || try_txn(&core, "t2", &OTHER));
    assert_eq!((result, steps), (Ok(()), 0), "another tenant does no work");
    let (result, steps) = count_steps(&core, || try_txn(&core, "t1", &OTHER));
    assert_eq!((result, steps), (Ok(()), 1));

    // 登録された表が無くなっていれば登録を外すだけで、Tx は続く。
    exec(&core, "t1", "DROP TABLE ux").expect("drop");
    core.storage_handle()
        .pending_rebuilds()
        .end_rests_for_test();
    let (result, steps) = count_steps(&core, || {
        try_txn(&core, "t1", &["BEGIN", "DELETE FROM other", "COMMIT"])
    });
    assert_eq!((result, steps), (Ok(()), 0));
    assert!(pending().is_empty());
}

/// 作り直しの commit は、並んで動く明示 Tx を `40001` にしない（行もスキーマも変えない）。
#[test]
fn rebuild_commits_do_not_conflict_with_an_open_transaction() {
    let (_g, path) = stuck("uniq-resume-serializable");
    run(&path, &["CREATE TABLE other (id INT PRIMARY KEY)"]);
    let core = limited(&path);
    let ctx = PolicyContext::with_visibilities("t2", [Visibility::Public, Visibility::Private])
        .expect("valid tenant");
    let mut session = SessionState::default();
    let mut txn = core.new_session_transaction();
    let mut step = |sql: &str| {
        core.execute_sql_in_txn(&ctx, &mut session, &mut txn, sql)
            .map(|_| ())
            .map_err(|e| e.wire_code().to_string())
    };
    step("BEGIN ISOLATION LEVEL REPEATABLE READ").expect("begin");
    step("SELECT id FROM ux WHERE id = 1").expect("read");
    let duplicate = "INSERT INTO ux (id, a2, k, v) VALUES (901, 7, 901, 'm')";
    let (result, steps) = count_steps(&core, || exec(&core, "t1", duplicate));
    assert_eq!(result, Err("23505".to_string()));
    assert!(steps > 5);
    step("INSERT INTO other (id) VALUES (1)").expect("no 40001");
    step("COMMIT").expect("commit");
}

/// 作り直しの commit ごとの変更ログの記録から、同じ索引を再現できる。
#[test]
fn every_step_fits_the_change_log_limits() {
    for max_keys in [20, 40, 100, 400] {
        let (_g, path) = stuck("uniq-resume-limits");
        let core = open_with_max_keys(&path, max_keys);
        exec(&core, "t1", INSERT).unwrap_or_else(|e| panic!("{max_keys}: {e}"));
    }
}
