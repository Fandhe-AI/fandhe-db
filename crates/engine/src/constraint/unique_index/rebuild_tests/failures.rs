//! 作り直しの途中・後で失敗した文の後に、作り直しを進めてよい終わり方だけが進むことの試験（TABLE-16、Issue #4661。
//! 設計記録: `docs/design/unique-index-split-rebuild.md` 2 節）。
//!
//! 進めるのは、文の期限・Tx の時間の上限・作り直しのための失敗だけ。取り消し・切断・作り直しと関係の無い失敗では、
//! 応答を返した後に writer を取らない。中断は、作り直しが読む行の数で位置を固定する（時間に頼らない）。

use super::limits::with_admin;
use super::rename::*;
use super::resume::*;
use super::*;
use crate::interrupt::{InterruptReason, InterruptScope};
use crate::sql::transaction::TransactionLimits;
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

/// 主キー・`a2` は新しく、`(k, v)` だけが既存の行と重なる。
const DUPLICATE: &str = "INSERT INTO ux (id, a2, k, v) VALUES (900, 900, 1, 'V1')";
pub(super) const OTHER: &str = "INSERT INTO other (id) VALUES (2)";
pub(super) type Open = fn(&Path) -> EngineCore;
pub(super) const OPEN: [(&str, Open); 2] = [
    ("small", |p| EngineCore::open(p).expect("open")),
    ("large", open_limited),
];

/// 1 つの Tx の終わり方。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum End {
    Rollback,
    /// 時間の上限を過ぎてから、wire 層の確認を通る。
    Expire,
    /// 切断・サーバー停止（`SessionTransaction` を捨てる）。
    Drop,
}

/// `statements` を 1 つの Tx で流し、最初の失敗の符号を返す。`begin` が偽なら複数文の暗黙 Tx。
fn attempt(core: &EngineCore, begin: bool, statements: &[&str], end: End) -> Result<(), String> {
    let (ctx, mut session) = role_session(ADMIN);
    let mut txn = core.new_session_transaction();
    if begin {
        core.execute_sql_in_txn(&ctx, &mut session, &mut txn, "BEGIN")
            .expect("begin");
    } else {
        core.begin_implicit_transaction(&mut txn, &session)
            .expect("begin");
    }
    let mut result = Ok(());
    for sql in statements {
        result = core
            .execute_sql_in_txn(&ctx, &mut session, &mut txn, sql)
            .map(|_| ());
        if result.is_err() {
            break;
        }
    }
    let result = match (result, begin) {
        (Err(e), true) => {
            match end {
                End::Rollback => {
                    core.execute_sql_in_txn(&ctx, &mut session, &mut txn, "ROLLBACK")
                        .expect("rollback");
                }
                End::Expire => {
                    std::thread::sleep(LIMIT + Duration::from_millis(50));
                    txn.release_if_expired();
                }
                End::Drop => {}
            }
            Err(e)
        }
        (Err(e), false) => Err(e),
        (Ok(()), true) => txn.commit(&mut session),
        (Ok(()), false) => txn.commit_implicit(&mut session),
    };
    drop(txn);
    result.map_err(|e| e.wire_code().to_string())
}

type Form = (
    &'static str,
    fn(&EngineCore, &str, End) -> Result<(), String>,
);

const AUTOCOMMIT: Form = ("autocommit", |core, sql, _| exec(core, "t1", sql));
const SECTION: Form = ("section", |core, sql, _| section_as_admin(core, sql));
const MESSAGE: Form = ("message", |core, sql, end| {
    attempt(core, false, &[OTHER, sql], end)
});
const MESSAGE_DDL: Form = ("message with DDL", |core, sql, end| {
    attempt(
        core,
        false,
        &["CREATE TABLE made (id INT PRIMARY KEY)", sql],
        end,
    )
});
const EXPLICIT: Form = ("explicit", |core, sql, end| {
    attempt(core, true, &[sql], end)
});
const SAVEPOINT: Form = ("explicit with a savepoint", |core, sql, end| {
    attempt(core, true, &["SAVEPOINT p", sql], end)
});

fn section_as_admin(core: &EngineCore, sql: &str) -> Result<(), String> {
    super::limits::section(core, &[sql])
}

/// `End::Expire` の試験の上限。`BEGIN` から文の終わりまでが、遅い機械でも収まる長さ。
pub(super) const LIMIT: Duration = Duration::from_secs(2);

pub(super) fn fixture(label: &str, open: Open, end: End) -> (CleanupGuard, Arc<EngineCore>) {
    let (guard, path) = stuck(label);
    run(&path, &OTHER_TABLE);
    with_admin(&path);
    let core = open(&path);
    let core = if end == End::Expire {
        core.with_transaction_limits(TransactionLimits {
            max_duration: LIMIT,
            ..TransactionLimits::default()
        })
    } else {
        core
    };
    (guard, Arc::new(core))
}

/// 作り直しが `rows` 行を読んだところで `reason` の中断を起こす。戻り値は
/// `(結果, 中断までの commit の数, 中断より後の commit の数)`。
pub(super) fn interrupted_after<T>(
    core: &Arc<EngineCore>,
    rows: usize,
    reason: InterruptReason,
    f: impl FnOnce() -> T,
) -> (T, usize, usize) {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            ROWS_BEFORE_POLL.with(|c| c.set(None));
        }
    }
    let steps = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = Arc::clone(&steps);
    on_step(core, move |_, step| {
        count.store(step, std::sync::atomic::Ordering::SeqCst);
    });
    let now = move || steps.load(std::sync::atomic::Ordering::SeqCst);
    let fired = Rc::new(Cell::new(None));
    let _reset = Reset;
    ROWS_BEFORE_POLL.with(|c| c.set(Some(rows)));
    let out = {
        let (fired, now) = (Rc::clone(&fired), now.clone());
        let _scope = InterruptScope::install(Box::new(move || {
            // 作り直しの行の確認だけで発火する（行の数を使い切った後の最初の確認）。
            let due = ROWS_BEFORE_POLL.with(Cell::get).is_none();
            due.then(|| {
                fired.set(Some(now()));
                reason
            })
        }));
        f()
    };
    core.storage_handle().set_sync_hook(None);
    let before = fired.get().expect("the rebuild was not reached");
    (out, before, now() - before)
}

/// 取り消し・切断で終わった文は、終わった後に何も進めない。登録だけが残り、`ROLLBACK`・時間の上限・切断の後始末でも
/// 進まない。文の期限で終わったときだけ、ちょうど 1 commit 分進む。SAVEPOINT があれば writer を持ち続けるので、進むのは
/// Tx の後始末まで遅れ、切断ではその機会が無い。
#[test]
fn only_an_expired_statement_advances_after_an_interruption() {
    let cases: [(Form, End); 10] = [
        (AUTOCOMMIT, End::Rollback),
        (SECTION, End::Rollback),
        (MESSAGE, End::Rollback),
        (MESSAGE_DDL, End::Rollback),
        (EXPLICIT, End::Rollback),
        (EXPLICIT, End::Expire),
        (EXPLICIT, End::Drop),
        (SAVEPOINT, End::Rollback),
        (SAVEPOINT, End::Expire),
        (SAVEPOINT, End::Drop),
    ];
    for ((form, run), end) in cases {
        for (size, open) in OPEN {
            for reason in [
                InterruptReason::UserCancel,
                InterruptReason::ClientGone,
                InterruptReason::StatementTimeout,
            ] {
                let label = format!("{form}, {size}, {end:?}, {reason:?}");
                let (_g, core) = fixture("uniq-failures-interrupt", open, end);
                let (result, before, after) =
                    interrupted_after(&core, 2, reason, || run(&core, INSERT, end));
                assert_eq!(result, Err("57014".to_string()), "{label}");
                let dropped = form == SAVEPOINT.0 && end == End::Drop;
                let advances = reason == InterruptReason::StatementTimeout && !dropped;
                assert_eq!((before, after), (0, usize::from(advances)), "{label}");
            }
        }
    }
}

/// 文の外の作り直しの途中の取り消し・切断は、読み終えていた 1 区切りより先へは進まず、終わった分だけが残る。
#[test]
fn a_rebuild_outside_the_statement_stops_at_once_when_canceled() {
    for (form, run) in [AUTOCOMMIT, SECTION, MESSAGE] {
        for reason in [InterruptReason::UserCancel, InterruptReason::ClientGone] {
            let (_g, core) = fixture("uniq-failures-outside", open_limited, End::Rollback);
            let (result, before, after) =
                interrupted_after(&core, 20, reason, || run(&core, INSERT, End::Rollback));
            assert_eq!(result, Err("57014".to_string()), "{form}, {reason:?}");
            assert!(before > 0, "{form}, {reason:?}");
            assert!(after <= 1, "{form}, {reason:?}: {after}");
        }
    }
}

/// 作り直しと関係の無い失敗（`23505`・行ポリシー違反・`23503`・文数の上限）では、何も進めない。
#[test]
fn an_unrelated_failure_never_advances() {
    // 文の中で作り直す形。大きい索引を文の外で作り直す形は、完成しないと重複を判定できないので下で別に見る。
    for (size, open) in OPEN {
        for (form, run) in [
            AUTOCOMMIT,
            SECTION,
            MESSAGE,
            MESSAGE_DDL,
            EXPLICIT,
            SAVEPOINT,
        ] {
            let outside = matches!(form, "autocommit" | "section" | "message");
            if size == "large" && outside {
                continue;
            }
            for end in [End::Rollback, End::Expire] {
                let (_g, core) = fixture("uniq-failures-duplicate", open, end);
                let (result, steps) = count_steps(&core, || run(&core, DUPLICATE, end));
                let expected = (Err("23505".to_string()), 0);
                assert_eq!((result, steps), expected, "{form}, {size}, {end:?}");
            }
        }
    }
    let (_g, path) = stuck("uniq-failures-duplicate-outside");
    let core = limited(&path);
    let (result, steps) = count_steps(&core, || exec(&core, "t1", DUPLICATE));
    assert_eq!(result, Err("23505".to_string()));
    assert!(steps > 0, "the duplicate is only known after the rebuild");
    drop(core);
    assert!(is_complete(&path, "t1"));
}

#[test]
fn a_row_policy_violation_never_advances() {
    for (size, open) in OPEN {
        let (_g, path) = stuck("uniq-failures-policy");
        let core = Arc::new(open(&path));
        with_roles(&core);
        for sql in [
            "CREATE POLICY p ON ux USING (true) WITH CHECK (a2 < 900)",
            "ALTER TABLE ux ENABLE ROW LEVEL SECURITY",
        ] {
            as_role(&core, ADMIN, sql).expect(sql);
        }
        for begin in [None, Some(false), Some(true)] {
            let (result, steps) = count_steps(&core, || {
                let Some(begin) = begin else {
                    return as_role(&core, ALICE, INSERT);
                };
                let (ctx, mut session) = role_session(ALICE);
                let mut txn = core.new_session_transaction();
                if begin {
                    core.execute_sql_in_txn(&ctx, &mut session, &mut txn, "BEGIN")
                        .expect("begin");
                } else {
                    core.begin_implicit_transaction(&mut txn, &session)
                        .expect("begin");
                }
                let result = core.execute_sql_in_txn(&ctx, &mut session, &mut txn, INSERT);
                if begin {
                    txn.rollback(&mut session).expect("rollback");
                }
                result.map(|_| ()).map_err(|e| e.wire_code().to_string())
            });
            assert_eq!(
                (result, steps),
                (Err("42501".to_string()), 0),
                "{size}, {begin:?}"
            );
        }
    }
}

/// 確定のときの `23503` と文数の上限は、書いた表の作り直しが取り消されても、それを進めない。
#[test]
fn a_transaction_ended_for_an_unrelated_reason_never_advances() {
    let path = unique_db_path("uniq-failures-commit");
    let _g = CleanupGuard(path.clone());
    let rows: Vec<String> = (1..=ROWS).map(|i| format!("({i}, {i})")).collect();
    run(
        &path,
        &[
            "CREATE TABLE p (id INT PRIMARY KEY)",
            "CREATE TABLE c (id INT PRIMARY KEY, a INT UNIQUE, \
             p INT REFERENCES p (id) DEFERRABLE INITIALLY DEFERRED)",
            &format!("INSERT INTO c (id, a) VALUES {}", rows.join(", ")),
        ],
    );
    with_admin(&path);
    delete_every_index_table(&path);
    const ORPHAN: &str = "INSERT INTO c (id, a, p) VALUES (900, 900, 77)";
    // 前の試行の登録を次の Tx の開始が進めないよう、毎回開き直す。
    for begin in [false, true] {
        let core = Arc::new(EngineCore::open(&path).expect("open"));
        let (result, steps) =
            count_steps(&core, || attempt(&core, begin, &[ORPHAN], End::Rollback));
        assert_eq!((result, steps), (Err("23503".to_string()), 0), "{begin}");
    }

    const WRITE: &str = "INSERT INTO c (id, a) VALUES (900, 900)";
    const READ: &str = "SELECT id FROM p LIMIT 1";
    for begin in [false, true] {
        let limits = TransactionLimits {
            max_statements: 3,
            ..TransactionLimits::default()
        };
        let core = EngineCore::open(&path).expect("open");
        let core = Arc::new(core.with_transaction_limits(limits));
        let statements = [WRITE, READ, READ, READ, READ];
        let (result, steps) =
            count_steps(&core, || attempt(&core, begin, &statements, End::Rollback));
        assert_eq!((result, steps), (Err("54000".to_string()), 0), "{begin}");
    }
}

/// 複数文の暗黙 Tx と明示 Tx が、`INSERT` の後の DDL の走査中に時間の上限を過ぎても、`INSERT` と一緒に取り消された
/// 作り直しを 1 commit 分だけ進める。走査の確認点で上限まで待つので、位置は機械の速さに依らない。
#[test]
fn a_transaction_that_expires_during_a_ddl_scan_advances() {
    for ddl in [
        "ALTER TABLE ux ADD CONSTRAINT added UNIQUE (id, a2)",
        "CREATE UNIQUE INDEX added ON ux (id, a2)",
    ] {
        for begin in [false, true] {
            let (_g, core) = fixture("uniq-failures-ddl", OPEN[0].1, End::Expire);
            let (ctx, mut session) = role_session(ADMIN);
            let mut txn = core.new_session_transaction();
            if begin {
                core.execute_sql_in_txn(&ctx, &mut session, &mut txn, "BEGIN")
                    .expect("begin");
            } else {
                core.begin_implicit_transaction(&mut txn, &session)
                    .expect("begin");
            }
            core.execute_sql_in_txn(&ctx, &mut session, &mut txn, INSERT)
                .expect("insert");
            let reached = Rc::new(Cell::new(false));
            let (code, steps) = count_steps(&core, || {
                let reached = Rc::clone(&reached);
                let _scope = InterruptScope::install(Box::new(move || {
                    reached.set(true);
                    std::thread::sleep(LIMIT + Duration::from_millis(50));
                    Some(InterruptReason::StatementTimeout)
                }));
                let result = core.execute_sql_in_txn(&ctx, &mut session, &mut txn, ddl);
                result.expect_err(ddl).wire_code().to_string()
            });
            assert!(reached.get(), "{ddl}, {begin}: the scan was not reached");
            assert_eq!((code.as_str(), steps), ("54000", 1), "{ddl}, {begin}");
            if begin {
                let (result, steps) = count_steps(&core, || txn.rollback(&mut session));
                assert_eq!((result.is_ok(), steps), (true, 0), "{ddl}");
            }
        }
    }
}
