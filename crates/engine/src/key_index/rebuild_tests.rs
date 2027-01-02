//! 文の中で作る `key_index`・GIN 索引が、作ると上限に当たるときは作らずに書き込みを通すこと（Issue #4669）。
//!
//! 既定の上限で索引を作った DB を、小さい上限で開き直して書く。作らない場合も、参照整合性の判定と
//! 検索の結果は全行走査と同じになる。

use crate::core::EngineCore;
use crate::interrupt::{DeadlineScope, StatementDeadline};
use crate::interrupt::{InterruptReason, InterruptScope};
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::mode::SessionState;
use crate::sql::transaction::{SessionTransaction, TransactionLimits};
use crate::storage::change_log::CaptureLimits;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use std::path::Path;
use std::time::Duration;

const ROWS: i32 = 200;
/// 1 行の書き込みは収まり、[`ROWS`] 行分の索引の作り直しは収まらない上限。
const MAX_KEYS: usize = 100;

/// [`ROWS`] 行分の索引の作り直しが収まる上限。
const ROOMY_KEYS: usize = 600;

fn context(tenant: &str) -> (PolicyContext, SessionState) {
    let ctx = PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant");
    let mut session = SessionState::default();
    session.allow_ddl();
    (ctx, session)
}

fn exec_as(core: &EngineCore, tenant: &str, sql: &str) -> Result<(), String> {
    let (ctx, mut session) = context(tenant);
    core.execute_sql_in_session(&ctx, &mut session, sql)
        .map(|_| ())
        .map_err(|e| e.wire_code().to_string())
}

fn exec(core: &EngineCore, sql: &str) -> Result<(), String> {
    exec_as(core, "t1", sql)
}

fn open(path: &Path, max_keys: Option<usize>) -> EngineCore {
    let mut storage = Storage::open(path).expect("open");
    let limits = CaptureLimits {
        max_keys: max_keys.unwrap_or(CaptureLimits::default().max_keys),
        ..CaptureLimits::default()
    };
    storage.enable_change_log_with(limits).expect("enable");
    EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
}

fn run(path: &Path, statements: &[impl AsRef<str>]) {
    let core = open(path, None);
    for sql in statements {
        let sql = sql.as_ref();
        exec(&core, sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

fn values(row: impl Fn(i32) -> String) -> String {
    (1..=ROWS).map(row).collect::<Vec<_>>().join(", ")
}

/// 参照先 `p` と参照元 `c`。両側のキー索引を登録済みにする。`c` が参照するのは前半の行だけ。
fn seed_fk(path: &Path) {
    seed_fk_rows(path);
    // 参照されていない行を消すと、参照元の索引が登録される。
    run(path, &[format!("DELETE FROM p WHERE id = {ROWS}")]);
}

/// [`seed_fk`] の行だけ。参照先の索引は子の挿入で登録されるが、参照元の索引はまだ作られていない。
fn seed_fk_rows(path: &Path) {
    let half = ROWS / 2;
    run(
        path,
        &[
            "CREATE TABLE p (id INT PRIMARY KEY, code INT UNIQUE, note INT)".to_string(),
            "CREATE TABLE c (id INT PRIMARY KEY, pcode INT REFERENCES p (code), note INT)"
                .to_string(),
            format!(
                "INSERT INTO p (id, code, note) VALUES {}",
                values(|i| format!("({i}, {i}, 0)"))
            ),
            format!(
                "INSERT INTO c (id, pcode, note) VALUES {}",
                values(|i| format!("({i}, {}, 0)", (i - 1) % half + 1))
            ),
        ],
    );
}

/// 参照元・参照先の 1 行の書き込み。列・表の今の名前を受け取る。
fn fk_writes(p: &str, code: &str, c: &str, pcode: &str) -> Vec<(&'static str, String)> {
    vec![
        (
            "child INSERT",
            format!("INSERT INTO {c} (id, {pcode}, note) VALUES (900, 1, 0)"),
        ),
        (
            "child UPDATE key",
            format!("UPDATE {c} SET {pcode} = 2 WHERE id = 1"),
        ),
        (
            "child UPDATE other",
            format!("UPDATE {c} SET note = 1 WHERE id = 1"),
        ),
        ("child DELETE", format!("DELETE FROM {c} WHERE id = 1")),
        (
            "parent INSERT",
            format!("INSERT INTO {p} (id, {code}, note) VALUES (900, 900, 0)"),
        ),
        (
            "parent UPDATE key",
            format!("UPDATE {p} SET {code} = 901 WHERE id = 150"),
        ),
        (
            "parent UPDATE other",
            format!("UPDATE {p} SET note = 1 WHERE id = 150"),
        ),
        ("parent DELETE", format!("DELETE FROM {p} WHERE id = 150")),
    ]
}

/// `prepared` の写しに対して `writes` を 1 つずつ実行し、1 回目で失敗した文を返す。
fn failed_writes(prepared: &Path, writes: &[(&'static str, String)]) -> Vec<String> {
    let mut failed = Vec::new();
    for (what, sql) in writes {
        let path = unique_db_path("key-rebuild-write");
        let _g = CleanupGuard(path.clone());
        std::fs::copy(prepared, &path).expect("copy");
        let core = open(&path, Some(MAX_KEYS));
        if let Err(code) = exec(&core, sql) {
            failed.push(format!("{what}: {code}"));
        }
    }
    failed
}

/// `ddl` の前は全部通ること（対照）を確かめ、`ddl` の後に失敗する文が無いことを確かめる。
fn check_fk(ddl: &[&str], names: [&str; 4]) {
    let path = unique_db_path("key-rebuild");
    let _g = CleanupGuard(path.clone());
    seed_fk(&path);
    let before = failed_writes(&path, &fk_writes("p", "code", "c", "pcode"));
    assert_eq!(before, Vec::<String>::new(), "control");
    run(&path, ddl);
    let [p, code, c, pcode] = names;
    let after = failed_writes(&path, &fk_writes(p, code, c, pcode));
    assert_eq!(after, Vec::<String>::new(), "{ddl:?}");
}

#[test]
fn writes_continue_after_renaming_the_referenced_column() {
    check_fk(
        &["ALTER TABLE p RENAME COLUMN code TO code2"],
        ["p", "code2", "c", "pcode"],
    );
}

#[test]
fn writes_continue_after_renaming_the_referencing_column() {
    check_fk(
        &["ALTER TABLE c RENAME COLUMN pcode TO pcode2"],
        ["p", "code", "c", "pcode2"],
    );
}

#[test]
fn writes_continue_after_renaming_the_referenced_table() {
    check_fk(
        &["ALTER TABLE p RENAME TO p2"],
        ["p2", "code", "c", "pcode"],
    );
}

#[test]
fn writes_continue_after_renaming_the_referencing_table() {
    check_fk(
        &["ALTER TABLE c RENAME TO c2"],
        ["p", "code", "c2", "pcode"],
    );
}

#[test]
fn writes_continue_after_widening_the_referencing_column() {
    check_fk(
        &["ALTER TABLE c ALTER COLUMN pcode TYPE BIGINT"],
        ["p", "code", "c", "pcode"],
    );
}

#[test]
fn writes_continue_after_widening_the_referenced_column() {
    check_fk(
        &["ALTER TABLE p ALTER COLUMN code TYPE BIGINT"],
        ["p", "code", "c", "pcode"],
    );
}

/// DDL が無くても、大きい表で参照元の索引を初めて使う親の書き込みが、作り直しと同じ形になる。
#[test]
fn the_first_parent_change_can_build_the_referencing_index() {
    let path = unique_db_path("key-rebuild-first-use");
    let _g = CleanupGuard(path.clone());
    seed_fk_rows(&path);
    let after = failed_writes(&path, &fk_writes("p", "code", "c", "pcode"));
    assert_eq!(after, Vec::<String>::new());
}

/// 大きい表への `ADD FOREIGN KEY` は、これまでどおり上限の超過で失敗する（作らずに成功させない）。
#[test]
fn adding_a_foreign_key_to_a_large_table_is_still_refused() {
    let path = unique_db_path("key-rebuild-add-fk");
    let _g = CleanupGuard(path.clone());
    seed_fk(&path);
    run(&path, &["ALTER TABLE c DROP CONSTRAINT c_pcode_fkey"]);
    let core = open(&path, Some(MAX_KEYS));
    let sql = "ALTER TABLE c ADD CONSTRAINT c_fk FOREIGN KEY (pcode) REFERENCES p (code)";
    assert_eq!(exec(&core, sql), Err("54000".to_string()));
}

fn seed_gin(path: &Path) {
    run(
        path,
        &[
            "CREATE TABLE g (id INT PRIMARY KEY, doc JSONB, note INT)".to_string(),
            format!(
                "INSERT INTO g (id, doc, note) VALUES {}",
                values(|i| format!("({i}, '{{\"k\": {i}}}', 0)"))
            ),
            "CREATE INDEX g_doc ON g USING gin (doc)".to_string(),
        ],
    );
}

fn gin_writes(doc: &str) -> Vec<(&'static str, String)> {
    vec![
        (
            "INSERT",
            format!("INSERT INTO g (id, {doc}, note) VALUES (900, '{{}}', 0)"),
        ),
        (
            "UPDATE doc",
            format!("UPDATE g SET {doc} = '{{\"k\": 0}}' WHERE id = 1"),
        ),
        (
            "UPDATE other",
            "UPDATE g SET note = 1 WHERE id = 1".to_string(),
        ),
        ("DELETE", "DELETE FROM g WHERE id = 1".to_string()),
    ]
}

/// `table.column` の索引が `tenant` に登録済みか。
fn registered(core: &EngineCore, table: &str, column: &str, tenant: &str) -> bool {
    let name = super::index_name_for_columns(&[column.to_string()]);
    let txn = core.storage_handle().db().begin_write().expect("write");
    let found = super::is_registered(&txn, table, &name, tenant).expect("registry");
    txn.abort().expect("abort");
    found
}

/// 索引の有無によらず、参照先の無い子の挿入と参照中の親の削除は拒否する。
fn assert_rejects(core: &EngineCore, tenant: &str) {
    for sql in [
        "INSERT INTO c (id, pcode, note) VALUES (901, 5000, 0)",
        "DELETE FROM p WHERE id = 1",
    ] {
        let result = exec_as(core, tenant, sql);
        assert_eq!(result, Err("23503".to_string()), "{tenant}: {sql}");
    }
}

#[test]
fn an_index_that_fits_in_the_commit_is_still_built() {
    for (max_keys, built) in [(ROOMY_KEYS, true), (MAX_KEYS, false)] {
        let path = unique_db_path("key-rebuild-boundary");
        let _g = CleanupGuard(path.clone());
        seed_fk_rows(&path);
        run(&path, &["ALTER TABLE c RENAME TO c2"]);
        let core = open(&path, Some(max_keys));
        assert!(!registered(&core, "c2", "pcode", "t1"));
        exec(&core, "DELETE FROM p WHERE id = 150").expect("delete");
        assert_eq!(registered(&core, "c2", "pcode", "t1"), built, "{max_keys}");
        let (ctx, mut session) = context("t1");
        let mut txn = core.new_session_transaction();
        for sql in ["BEGIN", "DELETE FROM p WHERE id = 151", "COMMIT"] {
            core.execute_sql_in_txn(&ctx, &mut session, &mut txn, sql)
                .unwrap_or_else(|e| panic!("{max_keys} {sql}: {e}"));
        }
    }
}

/// 既定の上限では、1,024 行を超える表の索引も文の中で作る。
#[test]
fn a_large_table_is_still_indexed_under_the_default_limits() {
    let path = unique_db_path("key-rebuild-default");
    let _g = CleanupGuard(path.clone());
    let rows = (1..=3000)
        .map(|i| format!("({i}, {i})"))
        .collect::<Vec<_>>()
        .join(", ");
    run(
        &path,
        &[
            "CREATE TABLE p (id INT PRIMARY KEY, code INT UNIQUE)".to_string(),
            "CREATE TABLE c (id INT PRIMARY KEY, pcode INT REFERENCES p (code))".to_string(),
            format!("INSERT INTO p (id, code) VALUES {rows}"),
            format!("INSERT INTO c (id, pcode) VALUES {rows}"),
        ],
    );
    let core = open(&path, None);
    exec(&core, "INSERT INTO p (id, code) VALUES (9000, 9000)").expect("insert");
    exec(&core, "DELETE FROM p WHERE id = 9000").expect("delete");
    assert!(registered(&core, "c", "pcode", "t1"));
    assert!(registered(&core, "p", "code", "t1"));
}

#[test]
fn skipped_indexes_do_not_change_what_the_checks_reject() {
    let path = unique_db_path("key-rebuild-tenants");
    let _g = CleanupGuard(path.clone());
    let tenants = ["t1", "t10", "t2"];
    seed_fk_rows(&path);
    {
        let core = open(&path, None);
        for tenant in &tenants[1..] {
            let rows = values(|i| format!("({i}, {i}, 0)"));
            for sql in [
                format!("INSERT INTO p (id, code, note) VALUES {rows}"),
                format!("INSERT INTO c (id, pcode, note) VALUES {rows}"),
            ] {
                exec_as(&core, tenant, &sql).expect("seed");
            }
        }
    }
    run(
        &path,
        &[
            "ALTER TABLE p RENAME TO p0",
            "ALTER TABLE p0 RENAME TO p",
            "ALTER TABLE c RENAME TO c0",
            "ALTER TABLE c0 RENAME TO c",
        ],
    );
    let core = open(&path, Some(MAX_KEYS));
    for tenant in tenants {
        assert_rejects(&core, tenant);
        assert!(!registered(&core, "c", "pcode", tenant), "{tenant}");
        assert!(!registered(&core, "p", "code", tenant), "{tenant}");
    }
}

/// 同じ列を使う外部キーが複数あっても、自己参照でも、作らずに判定する。
#[test]
fn self_references_and_shared_columns_keep_their_checks() {
    let path = unique_db_path("key-rebuild-shapes");
    let _g = CleanupGuard(path.clone());
    let rows = values(|i| format!("({i}, {i}, {})", if i == 1 { 1 } else { i - 1 }));
    run(
        &path,
        &[
            "CREATE TABLE n (id INT PRIMARY KEY, code INT UNIQUE, up INT, \
             FOREIGN KEY (up) REFERENCES n (code))"
                .to_string(),
            format!("INSERT INTO n (id, code, up) VALUES {rows}"),
            "CREATE TABLE m (id INT PRIMARY KEY, ref INT, \
             FOREIGN KEY (ref) REFERENCES n (code), FOREIGN KEY (ref) REFERENCES n (id))"
                .to_string(),
            "INSERT INTO m (id, ref) VALUES (1, 200)".to_string(),
            "ALTER TABLE n RENAME TO n2".to_string(),
        ],
    );
    let core = open(&path, Some(MAX_KEYS));
    for sql in [
        "DELETE FROM n2 WHERE id = 1",
        "DELETE FROM n2 WHERE id = 200",
        "UPDATE n2 SET code = 900 WHERE id = 200",
        "INSERT INTO n2 (id, code, up) VALUES (901, 901, 5000)",
        "INSERT INTO m (id, ref) VALUES (2, 5000)",
    ] {
        assert_eq!(exec(&core, sql), Err("23503".to_string()), "{sql}");
    }
    exec(
        &core,
        "INSERT INTO n2 (id, code, up) VALUES (902, 902, 200)",
    )
    .expect("insert");
    exec(&core, "DELETE FROM n2 WHERE id = 902").expect("delete");
}

/// 見積もりの後に同じ Tx が書き足して拒否されたら、次は作らずに通す。
#[test]
fn an_index_built_in_a_refused_transaction_is_not_built_again() {
    let path = unique_db_path("key-rebuild-refused");
    let _g = CleanupGuard(path.clone());
    seed_fk_rows(&path);
    let core = open(&path, Some(ROOMY_KEYS));
    let more = (1000..1060)
        .map(|i| format!("({i}, {i}, 0)"))
        .collect::<Vec<_>>()
        .join(", ");
    let statements = [
        "BEGIN".to_string(),
        "DELETE FROM p WHERE id = 150".to_string(),
        format!("INSERT INTO p (id, code, note) VALUES {more}"),
        "COMMIT".to_string(),
    ];
    let attempt = || {
        let (ctx, mut session) = context("t1");
        let mut txn = core.new_session_transaction();
        for sql in &statements {
            core.execute_sql_in_txn(&ctx, &mut session, &mut txn, sql)
                .map_err(|e| e.wire_code().to_string())?;
        }
        Ok::<(), String>(())
    };
    assert_eq!(attempt(), Err("54000".to_string()));
    assert_eq!(attempt(), Ok(()));
    assert!(!registered(&core, "c", "pcode", "t1"));
    // 参照元の行が半分より減れば、また作る。
    exec(&core, "DELETE FROM c WHERE id > 40").expect("shrink");
    exec(&core, "DELETE FROM p WHERE id = 151").expect("delete");
    assert!(registered(&core, "c", "pcode", "t1"));
}

/// 作り直しの時間として試験が注入する値。[`SHORT`] の 2 分の 1 を超える。
const COST: Duration = Duration::from_millis(800);
const SHORT: Duration = Duration::from_secs(1);
const LONG: Duration = Duration::from_secs(60);

/// 文の期限 `limit` の下で実行する。
fn exec_within(core: &EngineCore, sql: &str, limit: Duration) -> Result<(), String> {
    let deadline = StatementDeadline::after(crate::interrupt::clock_now(), limit);
    let _scope = DeadlineScope::install(deadline);
    exec(core, sql)
}

/// `sql` の確認点を 1 つずつ進め、`site` で文の期限に当てて終わる。手前で打ち切った分は取り消される。
fn time_out_at(core: &EngineCore, sql: &str, site: &str) -> u32 {
    for n in 0..20_000 {
        let _ = crate::interrupt::take_site_log();
        let guard = crate::interrupt::install_fire_at_nth_check(n);
        let result = exec(core, sql);
        drop(guard);
        assert_eq!(result, Err("57014".to_string()), "{sql}: {n}");
        let log = crate::interrupt::take_site_log();
        if log.iter().any(|r| r.3 && r.0 == site) {
            return n;
        }
    }
    panic!("{sql}: no check at {site}");
}

/// [`time_out_at`] を、作り直しに `cost` かかったことにして行う。
fn time_out_with_cost(core: &EngineCore, sql: &str, site: &str, cost: Duration) {
    crate::index_build::set_build_cost_for_test(cost);
    time_out_at(core, sql, site);
    crate::index_build::set_build_cost_for_test(Duration::ZERO);
}

/// 作る途中で期限に当たった後は、残り時間が足りない文だけが作らず、長い文は作る。
#[test]
fn a_build_that_timed_out_is_left_to_statements_with_enough_time() {
    let path = unique_db_path("key-rebuild-timeout");
    let _g = CleanupGuard(path.clone());
    seed_fk_rows(&path);
    let core = open(&path, None);
    let _clock = crate::interrupt::advance_clock(Duration::ZERO);
    time_out_with_cost(
        &core,
        "DELETE FROM p WHERE id = 150",
        "key_index_build",
        COST,
    );
    exec_within(&core, "DELETE FROM p WHERE id = 150", SHORT).expect("short");
    assert!(!registered(&core, "c", "pcode", "t1"));
    exec_within(&core, "DELETE FROM p WHERE id = 151", LONG).expect("long");
    assert!(registered(&core, "c", "pcode", "t1"));
}

/// 覚えるのは作り直しだけの時間なので、占有の待ちなどで時間を使い切った文の後でも、短い文が作る。
#[test]
fn a_timeout_that_was_not_the_builds_fault_does_not_disable_the_index() {
    let path = unique_db_path("key-rebuild-waited");
    let _g = CleanupGuard(path.clone());
    seed_fk_rows(&path);
    let core = open(&path, None);
    // 期限の直前まで待ってから作り始め、すぐに切れた形。
    let _clock = crate::interrupt::advance_clock(Duration::from_secs(59));
    time_out_at(&core, "DELETE FROM p WHERE id = 150", "key_index_build");
    exec_within(&core, "DELETE FROM p WHERE id = 150", SHORT).expect("short");
    assert!(registered(&core, "c", "pcode", "t1"));
}

/// 明示 Tx の中で期限に当たったら、`ROLLBACK TO` の後の同じ文も、`ROLLBACK` の次の Tx も、短い期限では作らない。
#[test]
fn a_timeout_inside_an_explicit_transaction_is_remembered_at_once() {
    let delete = "DELETE FROM p WHERE id = 150";
    let first = {
        let path = unique_db_path("key-rebuild-txn-probe");
        let _g = CleanupGuard(path.clone());
        seed_fk_rows(&path);
        time_out_at(&open(&path, None), delete, "key_index_build")
    };
    for end in ["ROLLBACK TO SAVEPOINT a", "ROLLBACK"] {
        let path = unique_db_path("key-rebuild-txn-timeout");
        let _g = CleanupGuard(path.clone());
        seed_fk_rows(&path);
        let core = open(&path, None);
        let _clock = crate::interrupt::advance_clock(Duration::ZERO);
        let (ctx, mut session) = context("t1");
        let mut txn = core.new_session_transaction();
        let mut run_in_txn = |sql: &str| {
            core.execute_sql_in_txn(&ctx, &mut session, &mut txn, sql)
                .map(|_| ())
                .map_err(|e| e.wire_code().to_string())
        };
        run_in_txn("BEGIN").expect("begin");
        run_in_txn("SAVEPOINT a").expect("savepoint");
        crate::index_build::set_build_cost_for_test(COST);
        let guard = crate::interrupt::install_fire_at_nth_check(first);
        assert_eq!(run_in_txn(delete), Err("57014".to_string()));
        drop(guard);
        crate::index_build::set_build_cost_for_test(Duration::ZERO);
        run_in_txn(end).expect(end);
        if end == "ROLLBACK" {
            run_in_txn("BEGIN").expect("begin");
        }
        let deadline = StatementDeadline::after(crate::interrupt::clock_now(), SHORT);
        let scope = DeadlineScope::install(deadline);
        run_in_txn(delete).expect("same statement");
        drop(scope);
        run_in_txn("COMMIT").expect("commit");
        assert!(!registered(&core, "c", "pcode", "t1"), "{end}");
    }
}

/// 作る途中で止めた分を `ROLLBACK TO` の後に確定しても、後の判定は行と一致する。
#[test]
fn a_build_interrupted_inside_a_savepoint_leaves_no_wrong_answers() {
    // 作る段で最初に当たる確認の番号を、同じ形の別の DB で調べる。
    let first = {
        let path = unique_db_path("key-rebuild-savepoint-probe");
        let _g = CleanupGuard(path.clone());
        seed_fk_rows(&path);
        let core = open(&path, None);
        time_out_at(&core, "DELETE FROM p WHERE id = 150", "key_index_build")
    };
    for n in [first, first + 100, first + 190] {
        let path = unique_db_path("key-rebuild-savepoint");
        let _g = CleanupGuard(path.clone());
        seed_fk_rows(&path);
        let core = open(&path, None);
        let (ctx, mut session) = context("t1");
        let mut txn = core.new_session_transaction();
        let mut run_in_txn = |sql: &str| {
            core.execute_sql_in_txn(&ctx, &mut session, &mut txn, sql)
                .map(|_| ())
                .map_err(|e| e.wire_code().to_string())
        };
        run_in_txn("BEGIN").expect("begin");
        run_in_txn("SAVEPOINT a").expect("savepoint");
        let _ = crate::interrupt::take_site_log();
        let guard = crate::interrupt::install_fire_at_nth_check(n);
        let interrupted = run_in_txn("DELETE FROM p WHERE id = 150");
        drop(guard);
        assert_eq!(interrupted, Err("57014".to_string()), "{n}");
        let log = crate::interrupt::take_site_log();
        assert!(log.iter().any(|r| r.3 && r.0 == "key_index_build"), "{n}");
        run_in_txn("ROLLBACK TO SAVEPOINT a").expect("rollback to");
        run_in_txn("DELETE FROM c WHERE pcode = 100").expect("delete children");
        run_in_txn("COMMIT").expect("commit");
        exec(&core, "DELETE FROM p WHERE id = 100").expect("no longer referenced");
        assert_rejects(&core, "t1");
    }
}

/// `COMMIT` の遅延した外部キーの検査が索引を作る途中でも、文の期限で止まる。
#[test]
fn a_build_during_commit_observes_the_statement_deadline() {
    let path = unique_db_path("key-rebuild-commit");
    let _g = CleanupGuard(path.clone());
    let rows = values(|i| format!("({i}, {i})"));
    run(
        &path,
        &[
            "CREATE TABLE p (id INT PRIMARY KEY, code INT UNIQUE)".to_string(),
            "CREATE TABLE c (id INT PRIMARY KEY, pcode INT REFERENCES p (code) \
             DEFERRABLE INITIALLY DEFERRED)"
                .to_string(),
            format!("INSERT INTO p (id, code) VALUES {rows}"),
            "ALTER TABLE p RENAME TO p2".to_string(),
        ],
    );
    let core = open(&path, None);
    let (ctx, mut session) = context("t1");
    let mut hit = false;
    for n in 0..2000 {
        let mut txn = core.new_session_transaction();
        let mut run_in_txn = |sql: &str| {
            core.execute_sql_in_txn(&ctx, &mut session, &mut txn, sql)
                .map(|_| ())
                .map_err(|e| e.wire_code().to_string())
        };
        run_in_txn("BEGIN").expect("begin");
        run_in_txn("INSERT INTO c (id, pcode) VALUES (1, 1)").expect("insert");
        let _ = crate::interrupt::take_site_log();
        let guard = crate::interrupt::install_fire_at_nth_check(n);
        let result = run_in_txn("COMMIT");
        drop(guard);
        let log = crate::interrupt::take_site_log();
        if log.iter().any(|r| r.3 && r.0 == "key_index_build") {
            assert_eq!(result, Err("57014".to_string()));
            hit = true;
            break;
        }
        assert!(result.is_err(), "the commit finished before any build: {n}");
        let _ = run_in_txn("ROLLBACK");
    }
    assert!(hit);
}

/// 登録を外しただけの索引に残るエントリは、作り直す前に消す。残すと、消した参照が「在る」と読まれる。
#[test]
fn leftovers_of_an_unregistered_index_are_not_reused() {
    let path = unique_db_path("key-rebuild-leftovers");
    let _g = CleanupGuard(path.clone());
    seed_fk(&path);
    {
        let core = open(&path, None);
        let name = super::index_name_for_columns(&["pcode".to_string()]);
        let txn = core.storage_handle().db().begin_write().expect("write");
        txn.open_table(super::REGISTRY_TABLE)
            .expect("registry")
            .remove(("c", name.as_str(), "t1"))
            .expect("remove");
        txn.commit().expect("commit");
    }
    let core = open(&path, None);
    exec(&core, "DELETE FROM c WHERE pcode IN (99, 100)").expect("delete children");
    // この文は全行走査で判定してから作る。次の文が、作った索引を使う。
    exec(&core, "DELETE FROM p WHERE id = 99").expect("builds the index");
    assert!(registered(&core, "c", "pcode", "t1"));
    exec(&core, "DELETE FROM p WHERE id = 100").expect("no longer referenced");
}

/// 表を作り直したら、前の表で覚えた大きさは使わない。
#[test]
fn a_recreated_table_does_not_inherit_what_was_remembered() {
    let path = unique_db_path("key-rebuild-recreated");
    let _g = CleanupGuard(path.clone());
    seed_fk_rows(&path);
    let core = open(&path, Some(ROOMY_KEYS));
    {
        let more = (1000..1060)
            .map(|i| format!("({i}, {i}, 0)"))
            .collect::<Vec<_>>()
            .join(", ");
        let (ctx, mut session) = context("t1");
        let mut txn = core.new_session_transaction();
        let mut run_in_txn = |sql: &str| {
            core.execute_sql_in_txn(&ctx, &mut session, &mut txn, sql)
                .map(|_| ())
                .map_err(|e| e.wire_code().to_string())
        };
        run_in_txn("BEGIN").expect("begin");
        run_in_txn("DELETE FROM p WHERE id = 150").expect("delete");
        run_in_txn(&format!("INSERT INTO p (id, code, note) VALUES {more}")).expect("insert");
        assert_eq!(run_in_txn("COMMIT"), Err("54000".to_string()));
    }
    let half = ROWS / 2;
    let run_one = |sql: &str| exec(&core, sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    run_one("DROP TABLE c");
    run_one("CREATE TABLE c (id INT PRIMARY KEY, pcode INT REFERENCES p (code), note INT)");
    // 1 文が上限に収まるように分ける。行数は前の表と同じにする。
    for first in (1..=ROWS).step_by(50) {
        let rows = (first..first + 50)
            .map(|i| format!("({i}, {}, 0)", (i - 1) % half + 1))
            .collect::<Vec<_>>()
            .join(", ");
        run_one(&format!("INSERT INTO c (id, pcode, note) VALUES {rows}"));
    }
    run_one("DELETE FROM p WHERE id = 151");
    assert!(registered(&core, "c", "pcode", "t1"));
}

/// `Storage` の直接の commit 境界（`bump_generation_and_commit`）の拒否でも覚える。
#[test]
fn a_refusal_at_the_storage_commit_boundary_is_remembered() {
    let path = unique_db_path("key-rebuild-storage-refusal");
    let _g = CleanupGuard(path.clone());
    seed_fk_rows(&path);
    let core = open(&path, Some(ROOMY_KEYS));
    let storage = core.storage_handle();
    let schema = storage.get_table_schema("c").expect("schema");
    let columns = ["pcode".to_string()];
    let name = super::index_name_for_columns(&columns);
    for refused in [true, false] {
        let txn = storage.begin_write_txn().expect("begin");
        super::ensure_index_in_txn(&txn, "c", &schema, &columns, "t1").expect("ensure");
        let built = super::is_registered(&txn, "c", &name, "t1").expect("registry");
        assert_eq!(built, refused);
        if !refused {
            txn.abort().expect("abort");
            break;
        }
        {
            let table = super::fwd_table_def("key_index/filler/k:x");
            let mut filler = super::open_kv_table(&txn, table).expect("filler");
            for i in 0..u64::try_from(ROOMY_KEYS).expect("fits") {
                filler.insert(("t1", b"k".as_slice(), i), ()).expect("fill");
            }
        }
        assert!(crate::storage::bump_generation_and_commit(txn).is_err());
    }
}

/// 作らないと決めた Tx では、行が減って収まるようになっても作らない。作ると、削除した参照先キーが
/// 差分に現れず、参照が残ったまま通る。
#[test]
fn a_skipped_index_is_not_built_later_in_the_same_transaction() {
    use crate::constraint::{FkCheckMode, ReferencedRowsChange};
    use crate::storage::rowid::{row_key, RowId};
    use redb::ReadableTable;

    let path = unique_db_path("key-rebuild-sticky");
    let _g = CleanupGuard(path.clone());
    let fillers = values(|i| format!("({i}, {i}, NULL)"));
    run(
        &path,
        &[
            "CREATE TABLE n (id INT PRIMARY KEY, code INT UNIQUE, up INT, \
             FOREIGN KEY (up) REFERENCES n (code))"
                .to_string(),
            format!("INSERT INTO n (id, code, up) VALUES {fillers}"),
            "INSERT INTO n (id, code, up) VALUES (901, 901, NULL)".to_string(),
            "INSERT INTO n (id, code, up) VALUES (902, 902, 1)".to_string(),
            "INSERT INTO n (id, code, up) VALUES (903, 903, 901)".to_string(),
            "ALTER TABLE n RENAME TO n2".to_string(),
        ],
    );
    let core = open(&path, Some(MAX_KEYS));
    let storage = core.storage_handle();
    let schema = storage.get_table_schema("n2").expect("schema");
    let txn = storage.begin_write_txn().expect("begin");
    let row_table_name = crate::catalog::user_rows_table_name("n2");
    let rows = crate::catalog::user_rows_table_def(&row_table_name);
    let mut ids: Vec<RowId> = txn
        .open_table(rows)
        .expect("rows")
        .iter()
        .expect("iter")
        .map(|e| crate::storage::rowid::split_row_key(e.expect("entry").0.value()).1)
        .collect();
    ids.sort_by_key(|id| id.to_index_raw());
    // 末尾 3 行は 901・902・903。902（参照先は 1）を残し、参照先の 1 を含む行を消す。
    let written = ids[ids.len() - 2];
    let removed = &ids[..ids.len() - 3];
    crate::constraint::prepare_referenced_key_indexes_in_txn(&txn, "n2", &schema, "t1")
        .expect("prepare");
    {
        let mut table = txn.open_table(rows).expect("rows");
        for id in removed {
            table.remove(row_key("t1", *id)).expect("remove");
        }
    }
    let last = [ids[ids.len() - 1]];
    crate::constraint::enforce_foreign_keys_for_rows_in_txn(
        &txn,
        "n2",
        &schema,
        "t1",
        &last,
        FkCheckMode::All,
    )
    .expect("903 references 901, which remains");
    let result = crate::constraint::enforce_referencing_rows_in_txn(
        &txn,
        "n2",
        &schema,
        "t1",
        ReferencedRowsChange::Removed { ids: removed },
        None,
        FkCheckMode::All,
    );
    assert!(
        matches!(
            result,
            Err(crate::tenant::TenantWriteError::ForeignKeyViolation)
        ),
        "row {written:?} still references a removed key: {result:?}"
    );
    txn.abort().expect("abort");
}

/// `g_doc` に `tenant` のマーカーがあるか。
fn gin_marker(core: &EngineCore, tenant: &str) -> bool {
    use redb::ReadableTable;
    let name = crate::catalog::user_gin_table_name("g_doc");
    let txn = core.storage_handle().db().begin_write().expect("write");
    let found = txn
        .open_table(crate::catalog::user_gin_table_def(&name))
        .expect("index table")
        .get((tenant, [0u8].as_slice()))
        .expect("get")
        .is_some();
    txn.abort().expect("abort");
    found
}

/// 以前の版の改名でマーカーが合わなくなった状態を作る。
fn break_gin_marker(path: &Path) {
    let core = open(path, None);
    let name = crate::catalog::user_gin_table_name("g_doc");
    let txn = core.storage_handle().db().begin_write().expect("write");
    txn.open_table(crate::catalog::user_gin_table_def(&name))
        .expect("index table")
        .insert(("t1", [0u8].as_slice()), [0u8; 4].as_slice())
        .expect("insert");
    txn.commit().expect("commit");
}

#[test]
fn gin_writes_continue_when_the_index_cannot_be_rebuilt() {
    let path = unique_db_path("gin-rebuild");
    let _g = CleanupGuard(path.clone());
    seed_gin(&path);
    break_gin_marker(&path);
    assert_eq!(
        failed_writes(&path, &gin_writes("doc")),
        Vec::<String>::new()
    );
    let core = open(&path, Some(MAX_KEYS));
    let insert = "INSERT INTO g (id, doc, note) VALUES (900, '{\"k\": 7000}', 0)";
    exec(&core, insert).expect("insert");
    assert!(!gin_marker(&core, "t1"));
    let (ctx, mut session) = context("t1");
    let sql = "SELECT id FROM g WHERE doc @> '{\"k\": 7000}' LIMIT 10";
    let found = core
        .execute_sql_in_session(&ctx, &mut session, sql)
        .expect("select");
    let found = format!("{found:?}");
    assert!(found.contains("900"), "{found}");
}

#[test]
fn a_gin_index_that_fits_in_the_commit_is_still_rebuilt() {
    let path = unique_db_path("gin-rebuild-fits");
    let _g = CleanupGuard(path.clone());
    seed_gin(&path);
    break_gin_marker(&path);
    let core = open(&path, Some(ROOMY_KEYS * 2));
    exec(&core, "UPDATE g SET note = 1 WHERE id = 1").expect("update");
    assert!(gin_marker(&core, "t1"));
}

#[test]
fn a_gin_rebuild_that_timed_out_is_left_to_statements_with_enough_time() {
    let path = unique_db_path("gin-rebuild-timeout");
    let _g = CleanupGuard(path.clone());
    seed_gin(&path);
    break_gin_marker(&path);
    let core = open(&path, None);
    // 文の後の分割は止めて、文の中で作るかだけを見る。
    core.storage_handle().pending_rebuilds().rest_all_for_test();
    let _clock = crate::interrupt::advance_clock(Duration::ZERO);
    let sql = "UPDATE g SET note = 1 WHERE id = 1";
    time_out_with_cost(&core, sql, "gin_index_build", COST);
    exec_within(&core, sql, SHORT).expect("short");
    assert!(!gin_marker(&core, "t1"));
    exec_within(&core, sql, LONG).expect("long");
    assert!(gin_marker(&core, "t1"));
}

/// GIN の索引を作った Tx が大きさの上限で拒否されたら、次は作らない。
#[test]
fn a_gin_index_built_in_a_refused_transaction_is_not_built_again() {
    let path = unique_db_path("gin-rebuild-refused");
    let _g = CleanupGuard(path.clone());
    seed_gin(&path);
    break_gin_marker(&path);
    let core = open(&path, Some(ROOMY_KEYS * 2));
    let more = (1000..1300)
        .map(|i| format!("({i}, '{{\"k\": {i}}}', 0)"))
        .collect::<Vec<_>>()
        .join(", ");
    let statements = [
        "BEGIN".to_string(),
        "UPDATE g SET note = 1 WHERE id = 1".to_string(),
        format!("INSERT INTO g (id, doc, note) VALUES {more}"),
        "COMMIT".to_string(),
    ];
    let attempt = || {
        let (ctx, mut session) = context("t1");
        let mut txn = core.new_session_transaction();
        for sql in &statements {
            core.execute_sql_in_txn(&ctx, &mut session, &mut txn, sql)
                .map_err(|e| e.wire_code().to_string())?;
        }
        Ok::<(), String>(())
    };
    assert_eq!(attempt(), Err("54000".to_string()));
    assert_eq!(attempt(), Ok(()));
    assert!(!gin_marker(&core, "t1"));
}

/// GIN の索引を作らない場合も、値の上限を超える行は書けない。大きさ・覚え・固定のどれで作らない場合も同じ。
#[test]
fn skipping_a_gin_index_keeps_the_value_limits() {
    let long = "x".repeat(5000);
    let insert = format!("INSERT INTO g (id, doc, note) VALUES (900, '{{\"k\": \"{long}\"}}', 0)");
    let update = format!("UPDATE g SET doc = '{{\"k\": \"{long}\"}}' WHERE id = 1");
    for how in ["size", "time", "sticky"] {
        let path = unique_db_path("gin-rebuild-limits");
        let _g = CleanupGuard(path.clone());
        seed_gin(&path);
        break_gin_marker(&path);
        let core = open(&path, (how != "time").then_some(MAX_KEYS));
        core.storage_handle().pending_rebuilds().rest_all_for_test();
        let _clock = crate::interrupt::advance_clock(Duration::ZERO);
        let touch = "UPDATE g SET note = 1 WHERE id = 2";
        if how == "time" {
            time_out_with_cost(&core, touch, "gin_index_build", COST);
        }
        for sql in [&insert, &update] {
            let result = match how {
                "time" => exec_within(&core, sql, SHORT),
                _ => exec(&core, sql),
            };
            assert_eq!(result, Err("54000".to_string()), "{how} autocommit");
            let (ctx, mut session) = context("t1");
            let mut txn = core.new_session_transaction();
            let deadline = StatementDeadline::after(crate::interrupt::clock_now(), SHORT);
            let _scope = (how == "time").then(|| DeadlineScope::install(deadline));
            let mut run_in_txn = |sql: &str| {
                core.execute_sql_in_txn(&ctx, &mut session, &mut txn, sql)
                    .map(|_| ())
                    .map_err(|e| e.wire_code().to_string())
            };
            run_in_txn("BEGIN").expect("begin");
            if how == "sticky" {
                run_in_txn(touch).expect("skips");
            }
            assert_eq!(run_in_txn(sql), Err("54000".to_string()), "{how} explicit");
        }
        // 収まる書き込みは通り、マーカーを残さない。
        match how {
            "time" => exec_within(&core, touch, SHORT),
            _ => exec(&core, touch),
        }
        .expect("a value within the limits");
        assert!(!gin_marker(&core, "t1"), "{how}");
    }
}

/// 作り直しに [`BOUNDARY_COST`] かかったことにする試験で使う Tx の上限。
const TXN_LIMIT: Duration = Duration::from_secs(60);
const BOUNDARY_COST: Duration = Duration::from_secs(40);

fn txn_with<'e>(limit: Duration, statements: u32) -> SessionTransaction<'e> {
    SessionTransaction::new(TransactionLimits {
        max_duration: limit,
        max_statements: statements,
    })
}

fn run_in<'e>(
    core: &'e EngineCore,
    ctx: &PolicyContext,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'e>,
    sql: &str,
) -> Result<(), String> {
    core.execute_sql_in_txn(ctx, session, txn, sql)
        .map(|_| ())
        .map_err(|e| e.wire_code().to_string())
}

/// 索引を作った後、確認点を通らない文の境目で Tx の上限を超えても覚える。文数の上限では覚えない。
#[test]
fn an_expiry_found_at_a_statement_boundary_is_remembered() {
    let delete = "DELETE FROM p WHERE id = 150";
    for end in [
        "commit",
        "statement",
        "savepoint",
        "rollback to",
        "idle",
        "implicit commit",
        "implicit idle",
        "statement count",
    ] {
        let path = unique_db_path("key-rebuild-boundary-expiry");
        let _g = CleanupGuard(path.clone());
        seed_fk_rows(&path);
        let core = open(&path, None);
        let (ctx, mut session) = context("t1");
        {
            let _clock = crate::interrupt::advance_clock(Duration::ZERO);
            let statements = if end == "statement count" { 2 } else { 100 };
            let mut txn = txn_with(TXN_LIMIT, statements);
            let implicit = end.starts_with("implicit");
            if implicit {
                core.begin_implicit_transaction(&mut txn, &session)
                    .expect("implicit");
            }
            if !implicit {
                run_in(&core, &ctx, &mut session, &mut txn, "BEGIN").expect("begin");
            }
            if end == "rollback to" {
                run_in(&core, &ctx, &mut session, &mut txn, "SAVEPOINT a").expect("savepoint");
            }
            crate::index_build::set_build_cost_for_test(BOUNDARY_COST);
            run_in(&core, &ctx, &mut session, &mut txn, delete).expect(end);
            crate::index_build::set_build_cost_for_test(Duration::ZERO);
            if end == "rollback to" {
                let duplicate = "INSERT INTO p (id, code, note) VALUES (1, 1, 0)";
                run_in(&core, &ctx, &mut session, &mut txn, duplicate).expect_err("duplicate");
            }
            if end != "statement count" {
                txn.age_for_test(TXN_LIMIT * 2);
            }
            let next = match end {
                "commit" => "COMMIT",
                "statement" | "statement count" => "UPDATE p SET note = 1 WHERE id = 1",
                "savepoint" => "SAVEPOINT s",
                "rollback to" => "ROLLBACK TO SAVEPOINT a",
                _ => "",
            };
            match end {
                "idle" | "implicit idle" => assert!(txn.release_if_expired(), "{end}"),
                "implicit commit" => {
                    let refused = txn.commit_implicit(&mut session).expect_err(end);
                    assert_eq!(refused.wire_code(), "54000");
                }
                "statement count" => {
                    run_in(&core, &ctx, &mut session, &mut txn, next).expect("last allowed");
                    assert_eq!(
                        run_in(&core, &ctx, &mut session, &mut txn, next),
                        Err("54000".to_string()),
                        "{end}"
                    );
                }
                _ => assert_eq!(
                    run_in(&core, &ctx, &mut session, &mut txn, next),
                    Err("54000".to_string()),
                    "{end}"
                ),
            }
        }
        let (ctx, mut session) = context("t1");
        let mut txn = txn_with(TXN_LIMIT, 100);
        for sql in ["BEGIN", delete, "COMMIT"] {
            core.execute_sql_in_txn(&ctx, &mut session, &mut txn, sql)
                .unwrap_or_else(|e| panic!("{end} {sql}: {e}"));
        }
        let built = registered(&core, "c", "pcode", "t1");
        assert_eq!(built, end == "statement count", "{end}");
    }
}

/// 覚えた時間は、文の期限が無くても Tx の残り時間と比べる。
#[test]
fn the_remaining_time_of_the_transaction_decides_too() {
    let delete = "DELETE FROM p WHERE id = 150";
    for (limit, built) in [(TXN_LIMIT, false), (TXN_LIMIT * 10, true)] {
        let path = unique_db_path("key-rebuild-txn-remaining");
        let _g = CleanupGuard(path.clone());
        seed_fk_rows(&path);
        let core = open(&path, None);
        {
            let _clock = crate::interrupt::advance_clock(Duration::ZERO);
            time_out_with_cost(&core, delete, "key_index_build", BOUNDARY_COST);
        }
        let (ctx, mut session) = context("t1");
        let mut txn = txn_with(limit, 100);
        for sql in ["BEGIN", delete, "COMMIT"] {
            core.execute_sql_in_txn(&ctx, &mut session, &mut txn, sql)
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        assert_eq!(registered(&core, "c", "pcode", "t1"), built, "{limit:?}");
    }
}

/// 小さい索引を作った Tx が別の理由で大きさの上限に当たっても、その索引は覚えない。
#[test]
fn a_small_index_is_not_blamed_for_a_refusal() {
    let path = unique_db_path("key-rebuild-small");
    let _g = CleanupGuard(path.clone());
    seed_fk_rows(&path);
    let core = open(&path, Some(2000));
    let more = (1000..2100)
        .map(|i| format!("({i}, {i}, 0)"))
        .collect::<Vec<_>>()
        .join(", ");
    let (ctx, mut session) = context("t1");
    let mut txn = core.new_session_transaction();
    let mut run_in_txn = |sql: &str| {
        core.execute_sql_in_txn(&ctx, &mut session, &mut txn, sql)
            .map(|_| ())
            .map_err(|e| e.wire_code().to_string())
    };
    run_in_txn("BEGIN").expect("begin");
    run_in_txn("DELETE FROM p WHERE id = 150").expect("delete");
    run_in_txn(&format!("INSERT INTO p (id, code, note) VALUES {more}")).expect("insert");
    assert_eq!(run_in_txn("COMMIT"), Err("54000".to_string()));
    exec(&core, "DELETE FROM p WHERE id = 150").expect("delete");
    assert!(registered(&core, "c", "pcode", "t1"));
}

/// 小さい索引が上限への最後の一押しになる Tx も、2 回拒否された後は索引を作らずに通る。
#[test]
fn a_small_index_that_tips_the_commit_is_skipped_after_two_refusals() {
    let path = unique_db_path("key-rebuild-tips");
    let _g = CleanupGuard(path.clone());
    seed_fk_rows(&path);
    let found = (100..1100).step_by(20).any(|rows| {
        let copy = unique_db_path("key-rebuild-tips-step");
        let _g = CleanupGuard(copy.clone());
        std::fs::copy(&path, &copy).expect("copy");
        let core = open(&copy, Some(2000));
        let more = (1000..1000 + rows)
            .map(|i| format!("({i}, {i}, 0)"))
            .collect::<Vec<_>>()
            .join(", ");
        let insert = format!("INSERT INTO p (id, code, note) VALUES {more}");
        let attempt = || {
            let (ctx, mut session) = context("t1");
            let mut txn = core.new_session_transaction();
            for sql in ["BEGIN", "DELETE FROM p WHERE id = 150", &insert, "COMMIT"] {
                core.execute_sql_in_txn(&ctx, &mut session, &mut txn, sql)
                    .map_err(|e| e.wire_code().to_string())?;
            }
            Ok::<(), String>(())
        };
        let refused = Err("54000".to_string());
        if attempt() != refused || attempt() != refused || attempt() != Ok(()) {
            return false;
        }
        assert!(!registered(&core, "c", "pcode", "t1"));
        true
    });
    assert!(found, "no size where only the index tips the commit");
}

/// 超えすぎる書き込みで覚えた索引は、覚えで外した書き込みがなお拒否されると外れる。小さい索引は、覚えで外した
/// 書き込みが 16 回確定した後にも作り直す。
#[test]
fn a_remembered_index_is_built_again_after_the_memory_is_dropped() {
    // 上限 2000 キーの 4 分の 3 を超え、上限には届かない行数。
    const CROWDED_ROWS: i64 = 290;
    let path = unique_db_path("key-rebuild-dropped-memory");
    let _g = CleanupGuard(path.clone());
    seed_fk_rows(&path);
    let more = (1000..2100)
        .map(|i| format!("({i}, {i}, 0)"))
        .collect::<Vec<_>>()
        .join(", ");
    let insert = format!("INSERT INTO p (id, code, note) VALUES {more}");
    let oversized = |core: &EngineCore| {
        let (ctx, mut session) = context("t1");
        let mut txn = core.new_session_transaction();
        for sql in ["BEGIN", "DELETE FROM p WHERE id = 150", &insert, "COMMIT"] {
            if let Err(e) = core.execute_sql_in_txn(&ctx, &mut session, &mut txn, sql) {
                return e.wire_code().to_string();
            }
        }
        "ok".to_string()
    };
    // 余裕を残さない大きさの書き込みが続く間は、確定の回数で試し直さない（試すとその書き込みが失敗する）。
    {
        let copy = unique_db_path("key-rebuild-dropped-memory-crowded");
        let _g = CleanupGuard(copy.clone());
        std::fs::copy(&path, &copy).expect("copy");
        let core = open(&copy, Some(2000));
        assert_eq!([oversized(&core), oversized(&core)], ["54000", "54000"]);
        for k in 0..17 {
            let from = 10_000 + k * 1000;
            let rows = (from..from + CROWDED_ROWS)
                .map(|i| format!("({i}, {i}, 0)"))
                .collect::<Vec<_>>()
                .join(", ");
            let (ctx, mut session) = context("t1");
            let mut txn = core.new_session_transaction();
            for sql in [
                "BEGIN",
                &format!("DELETE FROM p WHERE id = {}", 151 + k),
                &format!("INSERT INTO p (id, code, note) VALUES {rows}"),
                "COMMIT",
            ] {
                core.execute_sql_in_txn(&ctx, &mut session, &mut txn, sql)
                    .unwrap_or_else(|e| panic!("{k} {sql:.40}: {e}"));
            }
            assert!(!registered(&core, "c", "pcode", "t1"), "{k}");
        }
        exec(&core, "DELETE FROM p WHERE id = 180").expect("delete");
        assert!(!registered(&core, "c", "pcode", "t1"), "crowded");
    }
    for by_refusal in [true, false] {
        let copy = unique_db_path("key-rebuild-dropped-memory-step");
        let _g = CleanupGuard(copy.clone());
        std::fs::copy(&path, &copy).expect("copy");
        let core = open(&copy, Some(2000));
        assert_eq!([oversized(&core), oversized(&core)], ["54000", "54000"]);
        let delete =
            |i: i32| exec(&core, &format!("DELETE FROM p WHERE id = {i}")).expect("delete");
        if by_refusal {
            assert_eq!(oversized(&core), "54000");
        } else {
            for i in 151..167 {
                delete(i);
                assert!(!registered(&core, "c", "pcode", "t1"), "{i}");
            }
        }
        delete(180);
        assert!(registered(&core, "c", "pcode", "t1"), "{by_refusal}");
    }
}

/// 見積もりは記録の長さの欄も数えるので、ペイロードの上限のどこでも 1 回目で書ける。
#[test]
fn the_estimate_covers_the_payload_limit() {
    let path = unique_db_path("key-rebuild-payload");
    let _g = CleanupGuard(path.clone());
    let rows = (1..=1000)
        .map(|i| format!("({i}, {i})"))
        .collect::<Vec<_>>()
        .join(", ");
    let triples = (1..=1000)
        .map(|i| format!("({i}, {i}, {i})"))
        .collect::<Vec<_>>()
        .join(", ");
    run(
        &path,
        &[
            "CREATE TABLE p (id INT PRIMARY KEY, code INT UNIQUE)".to_string(),
            "CREATE TABLE c (id INT PRIMARY KEY, pcode INT REFERENCES p (code), \
             qcode INT REFERENCES p (code))"
                .to_string(),
            format!("INSERT INTO p (id, code) VALUES {rows}"),
            format!("INSERT INTO c (id, pcode, qcode) VALUES {triples}"),
            "DELETE FROM c WHERE id = 900".to_string(),
        ],
    );
    // 上の DELETE は子の側なので、参照元の索引はまだ無い。
    let mut seen = std::collections::BTreeSet::new();
    for max_payload_bytes in (20_000..=160_000).step_by(2_000) {
        let copy = unique_db_path("key-rebuild-payload-step");
        let _g = CleanupGuard(copy.clone());
        std::fs::copy(&path, &copy).expect("copy");
        let mut storage = Storage::open(&copy).expect("open");
        let limits = CaptureLimits {
            max_payload_bytes,
            ..CaptureLimits::default()
        };
        storage.enable_change_log_with(limits).expect("enable");
        let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
        assert!(!registered(&core, "c", "pcode", "t1"));
        exec(&core, "DELETE FROM p WHERE id = 900")
            .unwrap_or_else(|e| panic!("{max_payload_bytes}: {e}"));
        seen.insert(registered(&core, "c", "pcode", "t1"));
    }
    assert_eq!(seen.len(), 2, "the sweep crosses the boundary");
}

/// 1,024 件を超える表は、数える段と残りエントリを消す段でも、かたまりの境目で文の期限を確かめる。
#[test]
fn counting_and_clearing_observe_the_deadline_between_chunks() {
    let path = unique_db_path("key-rebuild-chunks");
    let _g = CleanupGuard(path.clone());
    let rows = (1..=1500)
        .map(|i| format!("({i}, {i})"))
        .collect::<Vec<_>>()
        .join(", ");
    run(
        &path,
        &[
            "CREATE TABLE p (id INT PRIMARY KEY, code INT UNIQUE)".to_string(),
            "CREATE TABLE c (id INT PRIMARY KEY, pcode INT REFERENCES p (code))".to_string(),
            format!("INSERT INTO p (id, code) VALUES {rows}, (9000, 9000)"),
            format!("INSERT INTO c (id, pcode) VALUES {rows}"),
        ],
    );
    let delete = "DELETE FROM p WHERE id = 9000";
    // 参照元の索引を作ってから登録だけを外し、残りエントリがある状態にする。
    {
        let core = open(&path, None);
        cancel_between_chunks(&core, delete, "key_index_count");
        time_out_between_chunks(&core, delete, "key_index_count");
    }
    {
        let core = open(&path, None);
        exec(&core, delete).expect("builds the index");
        exec(&core, "INSERT INTO p (id, code) VALUES (9000, 9000)").expect("restore");
        let name = super::index_name_for_columns(&["pcode".to_string()]);
        let txn = core.storage_handle().db().begin_write().expect("write");
        let removed = txn
            .open_table(super::REGISTRY_TABLE)
            .expect("registry")
            .remove(("c", name.as_str(), "t1"))
            .expect("remove")
            .is_some();
        assert!(removed);
        txn.commit().expect("commit");
    }
    let core = open(&path, None);
    cancel_between_chunks(&core, delete, "key_index_clear");
    time_out_between_chunks(&core, delete, "key_index_clear");
}

/// GIN の索引の数える段も、かたまりの境目で取り消しと文の期限を確かめる。
#[test]
fn counting_a_gin_index_observes_cancellation_between_chunks() {
    let path = unique_db_path("gin-rebuild-chunks");
    let _g = CleanupGuard(path.clone());
    let rows = (1..=1500)
        .map(|i| format!("({i}, '{{\"k\": {i}}}', 0)"))
        .collect::<Vec<_>>()
        .join(", ");
    run(
        &path,
        &[
            "CREATE TABLE g (id INT PRIMARY KEY, doc JSONB, note INT)".to_string(),
            format!("INSERT INTO g (id, doc, note) VALUES {rows}"),
            "CREATE INDEX g_doc ON g USING gin (doc)".to_string(),
        ],
    );
    break_gin_marker(&path);
    let core = open(&path, None);
    let sql = "UPDATE g SET note = 1 WHERE id = 1";
    cancel_between_chunks(&core, sql, "gin_index_count");
    time_out_between_chunks(&core, sql, "gin_index_count");
}

/// 取り消し（poll）を `site` に当てる。`site` が poll を見なければ、文が成功して失敗する。
fn cancel_between_chunks(core: &EngineCore, sql: &str, site: &str) {
    for n in 0..20_000u32 {
        let _ = crate::interrupt::take_site_log();
        let mut calls = 0;
        let guard = InterruptScope::install(Box::new(move || {
            calls += 1;
            (calls > n).then_some(InterruptReason::UserCancel)
        }));
        let result = exec(core, sql);
        drop(guard);
        assert_eq!(result, Err("57014".to_string()), "{sql} at {site}: {n}");
        let log = crate::interrupt::take_site_log();
        if log.iter().any(|r| r.3 && r.0 == site) {
            return;
        }
    }
    panic!("{sql}: no check at {site}");
}

/// かたまりの境目は即時の確認なので、それも数える注入で `site` に当てる。
fn time_out_between_chunks(core: &EngineCore, sql: &str, site: &str) {
    for n in 0..20_000 {
        let _ = crate::interrupt::take_site_log();
        let guard = crate::interrupt::install_fire_after_checks_counting_immediate(n);
        let result = exec(core, sql);
        drop(guard);
        assert_eq!(result, Err("57014".to_string()), "{sql}: {n}");
        let log = crate::interrupt::take_site_log();
        if log.iter().any(|r| r.3 && r.0 == site) {
            return;
        }
    }
    panic!("{sql}: no check at {site}");
}
