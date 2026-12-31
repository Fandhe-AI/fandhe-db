//! 期限で終わった文から `ROLLBACK TO` で復帰し、`COMMIT` が成功した明示 Tx の後に、作り直しが進むことの試験（TABLE-16、
//! Issue #4661。設計記録: `docs/design/unique-index-split-rebuild.md` 2 節）。
//!
//! 中断は、作り直しが読む行の数で位置を固定する（時間に頼らない）。

use super::failures::*;
use super::limits::with_admin;
use super::rename::*;
use super::resume::*;
use super::*;
use crate::interrupt::{DeadlineScope, InterruptReason, StatementDeadline};
use crate::sql::transaction::SessionTransaction;
use std::sync::Arc;
use std::time::Instant;

const TIMEOUT: InterruptReason = InterruptReason::StatementTimeout;

/// 1 つの明示 Tx。`section` なら、Sync 区間の Tx を `BEGIN` で昇格させ、全部の文を準備済み文として流す。
struct Block<'e> {
    core: &'e Arc<EngineCore>,
    ctx: PolicyContext,
    session: SessionState,
    txn: SessionTransaction<'e>,
    section: bool,
}

impl<'e> Block<'e> {
    fn begin(core: &'e Arc<EngineCore>, section: bool) -> Self {
        let (ctx, mut session) = role_session(ADMIN);
        let mut txn = core.new_session_transaction();
        if section {
            let first = "SELECT id FROM other";
            in_section(core, &ctx, &mut session, &mut txn, first).expect(first);
        }
        let mut block = Self {
            core,
            ctx,
            session,
            txn,
            section,
        };
        block.exec("BEGIN");
        block
    }

    fn try_exec(&mut self, sql: &str) -> Result<(), String> {
        let (core, ctx) = (self.core, &self.ctx);
        let (session, txn) = (&mut self.session, &mut self.txn);
        let result = if self.section {
            let prepared = core
                .parse_sql_prepared_with_declared_in_session(session, sql, &[])
                .expect("parse");
            let parsed = core
                .bind_prepared_in_txn(session, txn, &prepared, &[])
                .expect("bind");
            core.execute_prepared_in_txn(ctx, session, txn, &prepared, &parsed)
        } else {
            core.execute_sql_in_txn(ctx, session, txn, sql)
        };
        result.map(|_| ()).map_err(|e| e.wire_code().to_string())
    }

    fn exec(&mut self, sql: &str) {
        assert_eq!(self.try_exec(sql), Ok(()), "{sql}");
    }

    /// 作り直しの途中で `reason` により終わる `INSERT`。writer を持ち続けるので、この時点では何も進まない。
    fn interrupted_insert(&mut self, reason: InterruptReason) {
        let core = Arc::clone(self.core);
        let outcome = interrupted_after(&core, 2, reason, || self.try_exec(INSERT));
        assert_eq!(outcome, (Err("57014".to_string()), 0, 0), "{reason:?}");
    }

    /// `COMMIT` が成功することを確かめ、その間の作り直しの commit の数を返す。
    fn commit(&mut self) -> usize {
        let core = Arc::clone(self.core);
        count_steps(&core, || self.exec("COMMIT")).1
    }
}

fn pending(core: &EngineCore) -> Vec<String> {
    core.storage_handle()
        .pending_rebuilds()
        .tables_for_test("t1")
}

/// 別の表への書き込みをどこに挟むか。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Other {
    None,
    BeforeSavepoint,
    AfterRecovery,
}

/// 期限で終わった文の後の `COMMIT` は、書き込みの有無・Tx の始め方によらず 1 commit 分だけ進める。取り消し・切断で
/// 終わった文の後では何も進めない。
#[test]
fn a_successful_commit_after_an_expired_statement_advances() {
    for (size, open) in OPEN {
        for other in [Other::None, Other::BeforeSavepoint, Other::AfterRecovery] {
            for section in [false, true] {
                // 昇格の前に占有した writer へ書いた後の SAVEPOINT には戻れない。文が失敗した時点で Tx が終わる。
                if section && other == Other::BeforeSavepoint {
                    continue;
                }
                for reason in [
                    TIMEOUT,
                    InterruptReason::UserCancel,
                    InterruptReason::ClientGone,
                ] {
                    let label = format!("{size}, {other:?}, section: {section}, {reason:?}");
                    let (_g, core) = fixture("uniq-commits", open, End::Rollback);
                    let mut block = Block::begin(&core, section);
                    if other == Other::BeforeSavepoint {
                        block.exec(OTHER);
                    }
                    block.exec("SAVEPOINT p");
                    block.interrupted_insert(reason);
                    block.exec("ROLLBACK TO p");
                    if other == Other::AfterRecovery {
                        block.exec(OTHER);
                    }
                    let steps = block.commit();
                    assert_eq!(steps, usize::from(reason == TIMEOUT), "{label}");
                    // 確定した書き込みは残る。
                    let again = exec(&core, "t1", OTHER);
                    assert_eq!(again.is_err(), other != Other::None, "{label}");
                }
            }
        }
    }
}

/// `COMMIT` の文の期限を過ぎていても `COMMIT` は成功し、少なくとも 1 行か 1 件のキーが進む。登録はメモリだけにあるので、
/// 毎回開き直せば、次の Tx の開始が代わりに進めることは無い。
#[test]
fn every_retry_that_ends_in_a_commit_advances() {
    for (size, open) in OPEN {
        let (_g, path) = stuck("uniq-commits-retry");
        run(&path, &OTHER_TABLE);
        with_admin(&path);
        for attempt in 0..4 {
            let core = Arc::new(open(&path));
            let mut block = Block::begin(&core, false);
            block.exec("SAVEPOINT p");
            block.interrupted_insert(TIMEOUT);
            block.exec("ROLLBACK TO p");
            let _scope = DeadlineScope::install(StatementDeadline::at(Instant::now()));
            assert_eq!(block.commit(), 1, "{size}, attempt {attempt}");
        }
        let core = open(&path);
        assert_eq!(exec(&core, "t1", INSERT), Ok(()), "{size}");
        drop(core);
        assert!(is_complete(&path, "t1"), "{size}");
    }
}

/// 1 つの明示 Tx が進めるのは 1 commit 分まで。期限で終わった文の数にも、Tx の開始で進めたかにも依らない。
#[test]
fn a_transaction_advances_at_most_once() {
    let (_g, core) = fixture("uniq-commits-once", open_limited, End::Rollback);
    let mut block = Block::begin(&core, false);
    block.exec("SAVEPOINT p");
    for _ in 0..2 {
        block.interrupted_insert(TIMEOUT);
        block.exec("ROLLBACK TO p");
    }
    assert_eq!(block.commit(), 1);
    assert_eq!(pending(&core), ["ux"]);

    // writer を取る最初の文が、登録された作り直しを進める。
    let mut block = Block::begin(&core, false);
    let ((), at_start) = count_steps(&core, || block.exec(OTHER));
    block.exec("SAVEPOINT p");
    block.interrupted_insert(TIMEOUT);
    block.exec("ROLLBACK TO p");
    assert_eq!((at_start, block.commit()), (1, 0));
}

/// 同じ Tx の中で作り直しが終わっていれば、`COMMIT` は何も進めない。終わった作り直しが `ROLLBACK TO` で取り消されて
/// いれば進める。
#[test]
fn a_rebuild_finished_within_the_transaction_is_not_repeated() {
    for undone in [false, true] {
        let (_g, core) = fixture("uniq-commits-finished", OPEN[0].1, End::Rollback);
        let mut block = Block::begin(&core, false);
        block.exec("SAVEPOINT p");
        block.interrupted_insert(TIMEOUT);
        block.exec("ROLLBACK TO p");
        block.exec(INSERT);
        if undone {
            block.exec("ROLLBACK TO p");
        }
        assert_eq!(block.commit(), usize::from(undone), "{undone}");
        if !undone {
            assert!(pending(&core).is_empty());
        }
    }
}

/// 終わっている作り直しの登録は、writer を取らずに外す（`COMMIT` の応答を、ほかの書き手の待ちで遅らせない）。
#[test]
fn a_finished_rebuild_is_dropped_without_the_writer() {
    let (_g, core) = fixture("uniq-commits-writer", OPEN[0].1, End::Rollback);
    let mut block = Block::begin(&core, false);
    block.exec(INSERT);
    assert_eq!(block.commit(), 0);
    assert_eq!(pending(&core), ["ux"], "registered by the statement");

    let storage = core.storage_handle();
    let _writer = storage.begin_explicit_write_txn().expect("writer");
    let written = [("t1".to_string(), "ux".to_string())].into();
    crate::constraint::rebuild::advance_written(storage, &written);
    assert!(pending(&core).is_empty());
}

/// 進める処理が失敗しても、成功した `COMMIT` は成功のまま返り、書き込みは残る。
#[test]
fn a_failure_to_advance_does_not_fail_the_commit() {
    let (_g, path) = stuck("uniq-commits-broken");
    run(&path, &OTHER_TABLE);
    with_admin(&path);
    // 最後の行が読めないので、1 commit 分は確定できない。
    set_last_row(&path, None);
    let core = Arc::new(EngineCore::open(&path).expect("open"));
    let mut block = Block::begin(&core, false);
    block.exec(OTHER);
    block.exec("SAVEPOINT p");
    block.interrupted_insert(TIMEOUT);
    block.exec("ROLLBACK TO p");
    assert_eq!(block.commit(), 0);
    assert_eq!(pending(&core), ["ux"], "still unfinished");
    assert_eq!(exec(&core, "t1", OTHER), Err("23505".to_string()));
}

/// 索引の定義が、同じ名前・同じ SQL のまま、もう一方の計算（倍精度・整数。Issue #4647）で作り直された後に、前の計算の
/// 作りかけ・完成の記録が残っていても、続きから進めず、完成とみなして登録を外さない。今の計算で最初から作り直す。
#[test]
fn a_record_of_the_other_arithmetic_is_neither_continued_nor_taken_as_finished() {
    // `a2` = 3 の行は、倍精度（1.5）なら述語を満たし、整数（1）なら満たさない。
    const DEFINITION: &str = "CREATE UNIQUE INDEX ux_part ON ux (k) WHERE a2 / 2 > 1";
    const SAME_K_AS_ROW_3: &str = "INSERT INTO ux (id, a2, k, v) VALUES (903, 903, 3, 'm')";
    const SAME_K_AS_ROW_7: &str = "INSERT INTO ux (id, a2, k, v) VALUES (907, 907, 7, 'm')";
    const TOUCH: &str = "UPDATE ux SET k = 40 WHERE id = 40";
    let written = [("t1".to_string(), "ux".to_string())].into();
    // 変更ログを有効にした DB は、有効にせずに開くと書けない。上限は既定のまま、いつも有効にして開く。
    let open = |path: &Path| {
        let max_keys = crate::storage::change_log::CaptureLimits::default().max_keys;
        Arc::new(open_with_max_keys(path, max_keys))
    };
    let define = |path: &Path, typed: bool| {
        let core = open(path);
        exec(&core, "t1", "DROP INDEX ux_part").expect("drop");
        if typed {
            exec(&core, "t1", DEFINITION).expect(DEFINITION);
        } else {
            exec_float(&core, "t1", DEFINITION);
        }
    };
    for (typed, finished) in [(true, false), (true, true), (false, false), (false, true)] {
        let what = format!("typed: {typed}, finished: {finished}");
        let (_g, path) = stuck("uniq-commits-arith");
        define(&path, !typed);
        if finished {
            // 行を足さずに索引だけを完成させる。
            exec(&open(&path), "t1", TOUCH).expect(TOUCH);
        } else {
            let core = limited(&path);
            for _ in 0..5 {
                let (result, ..) =
                    interrupted_after(&core, 2, TIMEOUT, || exec(&core, "t1", INSERT));
                assert_eq!(result, Err("57014".to_string()), "{what}");
            }
        }
        let old = entries(&path, "t1");
        assert!(marker(&old).is_some() && old.len() > 1, "{what}");
        assert_eq!(is_complete(&path, "t1"), finished, "{what}");
        define(&path, typed);
        replace_entries(&path, "t1", &old);

        let core = open(&path);
        let rolled_back = ["BEGIN", INSERT, "ROLLBACK"];
        try_txn(&core, "t1", &rolled_back).expect("registers the rebuild");
        assert_eq!(pending(&core), ["ux"], "{what}");
        let storage = core.storage_handle();
        let advance = || crate::constraint::rebuild::advance_written(storage, &written);
        let (advanced, steps) = count_steps(&core, advance);
        assert!(advanced, "{what}");
        assert_eq!(steps, 1, "{what}: rebuilt, not dropped as finished");
        assert!(pending(&core).is_empty(), "{what}");

        drop(core);
        let rebuilt = entries(&path, "t1");
        assert_ne!(marker(&rebuilt), marker(&old), "{what}");
        // 索引を消して一度に作ったものと、バイト列で一致する。
        delete_index_table(&path);
        exec(&open(&path), "t1", TOUCH).expect(TOUCH);
        assert_eq!(rebuilt, entries(&path, "t1"), "{what}");

        let core = open(&path);
        let duplicate = Err("23505".to_string());
        assert_eq!(exec(&core, "t1", SAME_K_AS_ROW_7), duplicate, "{what}");
        let expected = if typed { Ok(()) } else { duplicate };
        assert_eq!(exec(&core, "t1", SAME_K_AS_ROW_3), expected, "{what}");
    }
}
