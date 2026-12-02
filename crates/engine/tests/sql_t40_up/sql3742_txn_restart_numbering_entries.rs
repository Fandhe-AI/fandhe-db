//! 同じ Tx で `ALTER SEQUENCE ... RESTART` した SEQUENCE の採番を、トリガ本体・COPY・`DO` の入口から固定する
//! （SQL-80・SQL-31・TABLE-24 のポインタ、Issue #3742。設計記録: `docs/design/explicit-transaction.md`
//! 「#3742 の実装記録」。#3702 の `sql3702_txn_restart_numbering.rs` は直接の `nextval`・`setval`・`DEFAULT nextval` を固定する）。
//!
//! 比べ方は 2 種類ある。「世界の比較」は、RESTART を発火と同じ Tx に積んだ世界 A と、RESTART を autocommit で先に確定して
//! DDL の無い Tx で同じ文を流した世界 B の結果の一致で、絶対値（件数・採番値・SQLSTATE）も併せて固定する。
//! 「絶対値のみ」は、RESTART 自体を巻き戻す流れ（ROLLBACK・RESTART 前の savepoint への `ROLLBACK TO`）で、比べる世界が無い。
//! 入口は簡易 `INSERT`・拡張クエリの Execute・簡易クエリの `COPY FROM STDIN` の全部に掛ける。
//!
//! COPY の `DEFAULT nextval` の列の省略は、RESTART の有無によらず（autocommit でも）`0A000` の機能未対応のまま
//! （受理は #3762）なので、拒否そのものと値を消費しないことを固定し、実際に採番する COPY は移行済み表の `id` 省略
//! （Issue #1700）とトリガ本体の `nextval` で固定する。`DO` は DDL を積んだ Tx では固定文言の `0A000` のまま（#3533）。

use engine::core::EngineCore;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;

use crate::legacy_table;
use crate::sql3742_common::*;
use crate::temp_db;
use legacy_table::LegacyExec as _;
use temp_db::{unique_db_path, CleanupGuard};

/// RESTART を含む準備を済ませた Tx を開く。世界 A（`restart_in_tx`）は BEGIN の後に RESTART を積み、
/// 世界 B は RESTART を autocommit で先に確定してから DDL の無い Tx を開く。
fn open_txn<'a>(
    core: &'a EngineCore,
    restart_in_tx: bool,
    restarts: &[&str],
) -> (SessionState, SessionTransaction<'a>) {
    if !restart_in_tx {
        for r in restarts {
            auto_ok(core, "alice", r);
        }
    }
    let mut session = bound_session();
    let mut txn = core.new_session_transaction();
    tx_ok(core, &mut session, &mut txn, "BEGIN");
    if restart_in_tx {
        for r in restarts {
            tx_ok(core, &mut session, &mut txn, r);
        }
    }
    (session, txn)
}

/// 1 ケースの観測結果。
#[derive(Debug, PartialEq, Eq)]
struct Observed {
    resp: Result<u64, (&'static str, String)>,
    tx_ns: Vec<i64>,
    committed_ns: Vec<i64>,
    next: i64,
}

/// 表駆動の 1 ケース。`before` は Tx の外（autocommit）で先に払い出す文、`restarts` は RESTART の文、`after` は RESTART の後・
/// 発火の前に Tx で流す文。`ns` と `next` は PG の挙動から決めた絶対値（本体が払い出した値の昇順と、COMMIT 後の次の値）。
struct Case {
    name: &'static str,
    timing: Timing,
    body: Body,
    before: &'static [&'static str],
    restarts: &'static [&'static str],
    after: &'static [&'static str],
    ids: &'static [i64],
    ns: &'static [i64],
    next: i64,
}

const PAY_13: &str = "INSERT INTO probe (id, n) VALUES (1, nextval('s'))";

const CASES: &[Case] = &[
    Case {
        name: "before_row_explicit",
        timing: Timing::BeforeRow,
        body: Body::Explicit,
        before: &[],
        restarts: &["ALTER SEQUENCE s RESTART"],
        after: &[],
        ids: &[1, 2],
        ns: &[10, 11],
        next: 12,
    },
    Case {
        name: "after_row_explicit",
        timing: Timing::AfterRow,
        body: Body::Explicit,
        before: &[],
        restarts: &["ALTER SEQUENCE s RESTART"],
        after: &[],
        ids: &[1, 2],
        ns: &[10, 11],
        next: 12,
    },
    Case {
        name: "before_row_default",
        timing: Timing::BeforeRow,
        body: Body::Default,
        before: &[],
        restarts: &["ALTER SEQUENCE s RESTART"],
        after: &[],
        ids: &[1, 2],
        ns: &[10, 11],
        next: 12,
    },
    Case {
        name: "after_row_default",
        timing: Timing::AfterRow,
        body: Body::Default,
        before: &[],
        restarts: &["ALTER SEQUENCE s RESTART"],
        after: &[],
        ids: &[1, 2],
        ns: &[10, 11],
        next: 12,
    },
    Case {
        name: "before_row_both",
        timing: Timing::BeforeRow,
        body: Body::Both,
        before: &[],
        restarts: &["ALTER SEQUENCE s RESTART"],
        after: &[],
        ids: &[1, 2],
        ns: &[10, 11, 12, 13],
        next: 14,
    },
    Case {
        name: "after_row_both_single_row",
        timing: Timing::AfterRow,
        body: Body::Both,
        before: &[],
        restarts: &["ALTER SEQUENCE s RESTART"],
        after: &[],
        ids: &[1],
        ns: &[10, 11],
        next: 12,
    },
    Case {
        name: "before_statement_explicit",
        timing: Timing::BeforeStatement,
        body: Body::Explicit,
        before: &[],
        restarts: &["ALTER SEQUENCE s RESTART"],
        after: &[],
        ids: &[1, 2],
        ns: &[10],
        next: 11,
    },
    Case {
        name: "after_statement_default",
        timing: Timing::AfterStatement,
        body: Body::Default,
        before: &[],
        restarts: &["ALTER SEQUENCE s RESTART"],
        after: &[],
        ids: &[1, 2],
        ns: &[10],
        next: 11,
    },
    Case {
        name: "before_statement_both",
        timing: Timing::BeforeStatement,
        body: Body::Both,
        before: &[],
        restarts: &["ALTER SEQUENCE s RESTART"],
        after: &[],
        ids: &[1, 2],
        ns: &[10, 11],
        next: 12,
    },
    Case {
        name: "restart_with_value",
        timing: Timing::BeforeRow,
        body: Body::Explicit,
        before: &[],
        restarts: &["ALTER SEQUENCE s RESTART WITH 100"],
        after: &[],
        ids: &[1, 2],
        ns: &[100, 101],
        next: 102,
    },
    Case {
        name: "increment_and_restart_with",
        timing: Timing::AfterRow,
        body: Body::Both,
        before: &[],
        restarts: &["ALTER SEQUENCE s INCREMENT BY 5 RESTART WITH 100"],
        after: &[],
        ids: &[1, 2],
        ns: &[100, 105, 110, 115],
        next: 120,
    },
    Case {
        name: "two_restarts",
        timing: Timing::BeforeRow,
        body: Body::Default,
        before: &[],
        restarts: &[
            "ALTER SEQUENCE s RESTART WITH 50",
            "ALTER SEQUENCE s RESTART WITH 100",
        ],
        after: &[],
        ids: &[1, 2],
        ns: &[100, 101],
        next: 102,
    },
    Case {
        name: "setval_after_restart",
        timing: Timing::BeforeRow,
        body: Body::Explicit,
        before: &[],
        restarts: &["ALTER SEQUENCE s RESTART"],
        after: &["SELECT setval('s', 50)"],
        ids: &[1, 2],
        ns: &[51, 52],
        next: 53,
    },
    Case {
        name: "setval_is_called_false_after_restart",
        timing: Timing::AfterRow,
        body: Body::Default,
        before: &[],
        restarts: &["ALTER SEQUENCE s RESTART"],
        after: &["SELECT setval('s', 70, false)"],
        ids: &[1, 2],
        ns: &[70, 71],
        next: 72,
    },
    Case {
        // RESTART の前に払い出した値（13）は、RESTART の後の採番に影響しない（両世界とも Tx の外で払い出す）。
        name: "payout_before_restart",
        timing: Timing::BeforeRow,
        body: Body::Explicit,
        before: &[PAY_13],
        restarts: &["ALTER SEQUENCE s RESTART"],
        after: &[],
        ids: &[1, 2],
        ns: &[10, 11],
        next: 12,
    },
];

fn run_case(case: &Case, entry: Entry, restart_in_tx: bool) -> Observed {
    let (core, _g) = world("sql3742-case", case.timing, case.body);
    for b in case.before {
        auto_ok(&core, "alice", b);
    }
    let (mut session, mut txn) = open_txn(&core, restart_in_tx, case.restarts);
    for a in case.after {
        tx_ok(&core, &mut session, &mut txn, a);
    }
    let resp = fire(&core, &mut session, &mut txn, entry, case.ids);
    let tx_ns = tx_audit_ns(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    let committed_ns = audit_ns(&core, &mut ddl_session());
    let next = auto_next(&core, "alice", "s");
    Observed {
        resp,
        tx_ns,
        committed_ns,
        next,
    }
}

/// 世界 A（RESTART を同じ Tx に積む）と世界 B（RESTART を先に確定）の応答・Tx 内の行・COMMIT 後の行・次の値が一致し、
/// どちらも PG の挙動から決めた絶対値と同じ（比較の種類: 世界の比較 + 絶対値）。全ケースを 3 つの入口へ掛ける。
#[test]
fn trigger_body_numbering_after_restart_matches_the_autocommit_restart_world() {
    for case in CASES {
        for entry in ENTRIES {
            let a = run_case(case, entry, true);
            let b = run_case(case, entry, false);
            assert_eq!(a, b, "{} {entry:?}: world A and B diverge", case.name);
            assert_eq!(a.resp, Ok(case.ids.len() as u64), "{} {entry:?}", case.name);
            assert_eq!(a.tx_ns, case.ns, "{} {entry:?}: in-tx numbers", case.name);
            assert_eq!(
                a.committed_ns, case.ns,
                "{} {entry:?}: committed numbers",
                case.name
            );
            assert_eq!(a.next, case.next, "{} {entry:?}: next value", case.name);
        }
    }
}

/// 同じ Tx で直接の `nextval` とトリガ本体の `nextval` を交互に流しても、1 本の列（重複なし）になる。
#[test]
fn direct_and_trigger_body_nextval_share_one_txn_cursor() {
    for entry in ENTRIES {
        let (core, _g) = world("sql3742-interleave", Timing::BeforeRow, Body::Explicit);
        let (mut session, mut txn) = open_txn(&core, true, &["ALTER SEQUENCE s RESTART"]);
        assert_eq!(tx_next(&core, &mut session, &mut txn, "s"), 10, "{entry:?}");
        assert_eq!(fire(&core, &mut session, &mut txn, entry, &[1]), Ok(1));
        assert_eq!(tx_next(&core, &mut session, &mut txn, "s"), 12, "{entry:?}");
        assert_eq!(fire(&core, &mut session, &mut txn, entry, &[2, 3]), Ok(2));
        assert_eq!(tx_next(&core, &mut session, &mut txn, "s"), 15, "{entry:?}");
        assert_eq!(
            tx_audit_ns(&core, &mut session, &mut txn),
            vec![11, 13, 14],
            "{entry:?}"
        );
        tx_ok(&core, &mut session, &mut txn, "COMMIT");
        assert_eq!(auto_next(&core, "alice", "s"), 16, "{entry:?}");
    }
}

// ---------------------------------------------------------------------------
// 巻き戻し（入口ごとに、Tx の中と Tx の後の autocommit の両方）
// ---------------------------------------------------------------------------

/// RESTART → 発火 → ROLLBACK（絶対値のみ）: 行は残らず、共有の現在値は RESTART 前の続き（次は 13）。
#[test]
fn rollback_after_restart_and_fire_keeps_the_previous_position() {
    for entry in ENTRIES {
        let (core, _g) = world("sql3742-rb", Timing::BeforeRow, Body::Both);
        let (mut session, mut txn) = open_txn(&core, true, &["ALTER SEQUENCE s RESTART"]);
        assert_eq!(fire(&core, &mut session, &mut txn, entry, &[1, 2]), Ok(2));
        assert_eq!(
            tx_audit_ns(&core, &mut session, &mut txn),
            vec![10, 11, 12, 13]
        );
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
        assert_eq!(audit_ns(&core, &mut ddl_session()), Vec::<i64>::new());
        assert_eq!(auto_next(&core, "alice", "s"), 13, "{entry:?}");
    }
}

/// `nextval`(13) → RESTART → 発火 → ROLLBACK（絶対値のみ）: RESTART の前に払い出した値は戻らず、次は 14。
#[test]
fn rollback_does_not_return_a_value_paid_out_before_the_restart() {
    for entry in ENTRIES {
        let (core, _g) = world("sql3742-rb-before", Timing::AfterRow, Body::Explicit);
        let mut session = bound_session();
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut session, &mut txn, "BEGIN");
        assert_eq!(tx_next(&core, &mut session, &mut txn, "s"), 13);
        tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s RESTART");
        assert_eq!(fire(&core, &mut session, &mut txn, entry, &[1, 2]), Ok(2));
        assert_eq!(
            tx_audit_ns(&core, &mut session, &mut txn),
            vec![10, 11],
            "{entry:?}"
        );
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
        assert_eq!(auto_next(&core, "alice", "s"), 14, "{entry:?}");
    }
}

/// SAVEPOINT → RESTART → 発火(10) → ROLLBACK TO → 発火（絶対値のみ）: RESTART ごと取り消され、行は消え、
/// RESTART 前の現在値の続き（13）から採番する。
#[test]
fn rollback_to_before_the_restart_undoes_the_restart_and_the_rows() {
    for entry in ENTRIES {
        let (core, _g) = world("sql3742-rbto-before", Timing::BeforeRow, Body::Explicit);
        let mut session = bound_session();
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut session, &mut txn, "BEGIN");
        tx_ok(&core, &mut session, &mut txn, "SAVEPOINT p");
        tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s RESTART");
        assert_eq!(fire(&core, &mut session, &mut txn, entry, &[1]), Ok(1));
        assert_eq!(tx_audit_ns(&core, &mut session, &mut txn), vec![10]);
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO p");
        assert_eq!(
            tx_audit_ns(&core, &mut session, &mut txn),
            Vec::<i64>::new(),
            "{entry:?}"
        );
        assert_eq!(fire(&core, &mut session, &mut txn, entry, &[2]), Ok(1));
        assert_eq!(
            tx_audit_ns(&core, &mut session, &mut txn),
            vec![13],
            "{entry:?}"
        );
        tx_ok(&core, &mut session, &mut txn, "COMMIT");
        assert_eq!(audit_ns(&core, &mut ddl_session()), vec![13]);
        assert_eq!(auto_next(&core, "alice", "s"), 14, "{entry:?}");
    }
}

/// RESTART → SAVEPOINT → 発火(10) → ROLLBACK TO → 発火（世界の比較 + 絶対値）: 行は消えるが採番は戻らず、続きの 11 になる。
#[test]
fn rollback_to_after_the_restart_keeps_the_cursor_but_drops_the_rows() {
    for entry in ENTRIES {
        let mut observed = Vec::new();
        for restart_in_tx in [true, false] {
            let (core, _g) = world("sql3742-rbto-after", Timing::AfterRow, Body::Explicit);
            let (mut session, mut txn) =
                open_txn(&core, restart_in_tx, &["ALTER SEQUENCE s RESTART"]);
            tx_ok(&core, &mut session, &mut txn, "SAVEPOINT p");
            assert_eq!(fire(&core, &mut session, &mut txn, entry, &[1]), Ok(1));
            tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO p");
            assert_eq!(fire(&core, &mut session, &mut txn, entry, &[2]), Ok(1));
            let ns = tx_audit_ns(&core, &mut session, &mut txn);
            tx_ok(&core, &mut session, &mut txn, "COMMIT");
            observed.push((
                ns,
                audit_ns(&core, &mut ddl_session()),
                auto_next(&core, "alice", "s"),
            ));
        }
        assert_eq!(observed[0], observed[1], "{entry:?}: world A and B diverge");
        assert_eq!(observed[0], (vec![11], vec![11], 12), "{entry:?}");
    }
}

/// 戻した後に `RESTART WITH 500` を積み直す（絶対値）: 積み直した RESTART から採番し、COMMIT 後は 501 から続く。
#[test]
fn a_new_restart_after_rollback_to_numbers_from_the_new_start() {
    for entry in ENTRIES {
        let (core, _g) = world("sql3742-restack", Timing::BeforeRow, Body::Explicit);
        let mut session = bound_session();
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut session, &mut txn, "BEGIN");
        tx_ok(&core, &mut session, &mut txn, "SAVEPOINT p");
        tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s RESTART");
        assert_eq!(fire(&core, &mut session, &mut txn, entry, &[1]), Ok(1));
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO p");
        tx_ok(
            &core,
            &mut session,
            &mut txn,
            "ALTER SEQUENCE s RESTART WITH 500",
        );
        assert_eq!(fire(&core, &mut session, &mut txn, entry, &[2]), Ok(1));
        tx_ok(&core, &mut session, &mut txn, "COMMIT");
        assert_eq!(audit_ns(&core, &mut ddl_session()), vec![500], "{entry:?}");
        assert_eq!(auto_next(&core, "alice", "s"), 501, "{entry:?}");
    }
}

/// 本体の一意制約違反で文が失敗した形（絶対値のみ）: Tx は失敗状態になり、`ROLLBACK TO`（RESTART より後の savepoint）の
/// 後に行は残らず、採番は戻らない（失敗までに払い出した値は飛ぶ）。ROLLBACK では共有の現在値は不変（次は 13）。
#[test]
fn failed_trigger_body_rolls_back_rows_but_not_the_cursor() {
    for entry in ENTRIES {
        let (core, _g) = world("sql3742-failed", Timing::BeforeRow, Body::Explicit);
        // audit の id=2 を先に埋めておき、2 行目の本体の INSERT を一意制約違反にする。
        auto_ok(&core, "alice", "INSERT INTO audit (id, n) VALUES (2, 0)");
        let (mut session, mut txn) = open_txn(&core, true, &["ALTER SEQUENCE s RESTART"]);
        tx_ok(&core, &mut session, &mut txn, "SAVEPOINT p");
        let err =
            fire(&core, &mut session, &mut txn, entry, &[1, 2]).expect_err("unique violation");
        assert_eq!(err.0, "23505", "{entry:?}");
        // Failed の Tx は ROLLBACK / ROLLBACK TO 以外を受け付けない。
        assert_eq!(
            tx_err(&core, &mut session, &mut txn, "SELECT 1").wire_code(),
            "25P02"
        );
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO p");
        assert_eq!(
            tx_audit_ns(&core, &mut session, &mut txn),
            vec![0],
            "{entry:?}: rows of the failed statement must be gone"
        );
        let next = tx_next(&core, &mut session, &mut txn, "s");
        // 1 行目の本体が 10、失敗する 2 行目の本体が 11 を払い出した後なので、次は 12（行ごとに本体が走る BEFORE ROW）。
        assert_eq!(
            next, 12,
            "{entry:?}: the cursor must not go back, and the failed row's value is skipped"
        );
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
        assert_eq!(audit_ns(&core, &mut ddl_session()), vec![0], "{entry:?}");
        assert_eq!(auto_next(&core, "alice", "s"), 13, "{entry:?}");
    }
}

// ---------------------------------------------------------------------------
// COPY
// ---------------------------------------------------------------------------

/// 従来方式の `items (n BIGINT)`（alice の id 3・10）を移行した core。`id` を省略した COPY は所有 SEQUENCE
/// `items_id_seq` から採番する（Issue #1700。`table24_migrated_id_batch.rs` と同じ fixture）。
fn migrated_core(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    {
        let core = EngineCore::open(&path).expect("open");
        let mut s = ddl_session();
        core.execute_sql_in_session_legacy(&ctx("alice"), &mut s, "CREATE TABLE items (n BIGINT)")
            .expect("create");
        for id in [3, 10] {
            let sql = format!("INSERT INTO items (id, n) VALUES ({id}, {id})");
            core.execute_sql_in_session_legacy(&ctx("alice"), &mut s, &sql)
                .expect("seed");
        }
    }
    let core = EngineCore::open(&path).expect("reopen migrates");
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE probe (id BIGINT PRIMARY KEY, n BIGINT)",
    );
    (core, guard)
}

fn item_ids<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
) -> Vec<u64> {
    let mut v = match tx_ok(core, session, txn, "SELECT id FROM items LIMIT 100") {
        SqlOutcome::Query(r) => r.rows.iter().map(|row| row.id).collect::<Vec<_>>(),
        other => panic!("unexpected outcome {other:?}"),
    };
    v.sort_unstable();
    v
}

/// 実際に採番する COPY（トリガなし）: 移行済み表の `id` 省略の COPY が、同じ Tx で `RESTART WITH 100` した所有 SEQUENCE
/// から採番する（世界の比較 + 絶対値）。複数行・1 行の両方。COMMIT 後の続きは 102（1 行は 101）。
#[test]
fn migrated_id_copy_numbers_from_the_restarted_sequence() {
    for (data, copied, expected, next) in [
        (&b"1\n2\n"[..], 2u64, vec![3, 10, 100, 101], 102),
        (&b"1\n"[..], 1u64, vec![3, 10, 100], 101),
    ] {
        let mut observed = Vec::new();
        for restart_in_tx in [true, false] {
            let (core, _g) = migrated_core("sql3742-migrated");
            let (mut session, mut txn) = open_txn(
                &core,
                restart_in_tx,
                &["ALTER SEQUENCE items_id_seq RESTART WITH 100"],
            );
            let n = copy_stmt_as(
                &core,
                "alice",
                &mut session,
                &mut txn,
                "COPY items (n) FROM STDIN",
                data,
            );
            assert_eq!(n.expect("copy"), copied);
            let ids = item_ids(&core, &mut session, &mut txn);
            tx_ok(&core, &mut session, &mut txn, "COMMIT");
            observed.push((ids, auto_next(&core, "alice", "items_id_seq")));
        }
        assert_eq!(observed[0], observed[1], "world A and B diverge");
        assert_eq!(observed[0], (expected, next));
    }
}

/// 移行済み表の COPY の ROLLBACK（絶対値のみ）: 行は残らず、共有の現在値は RESTART 前のまま（次は 11）。
#[test]
fn migrated_id_copy_rolled_back_leaves_the_shared_position() {
    let (core, _g) = migrated_core("sql3742-migrated-rb");
    let (mut session, mut txn) = open_txn(
        &core,
        true,
        &["ALTER SEQUENCE items_id_seq RESTART WITH 100"],
    );
    let n = copy_stmt_as(
        &core,
        "alice",
        &mut session,
        &mut txn,
        "COPY items (n) FROM STDIN",
        b"1\n2\n",
    )
    .expect("copy");
    assert_eq!(n, 2);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(auto_next(&core, "alice", "items_id_seq"), 11);
}

/// `DEFAULT nextval` の列を省いた COPY は、autocommit・DDL の無い Tx・RESTART 済みの Tx のどれでも同じ SQLSTATE と文言で
/// 拒否され、値を 1 つも消費しない（次は 13 のまま）。autocommit でも拒否する機能未対応で、受理は #3762。
// tracked: #3762
#[test]
fn copy_omitting_a_default_nextval_column_stays_rejected_and_consumes_nothing() {
    let (core, _g) = world("sql3742-copy-default", Timing::BeforeRow, Body::Explicit);
    auto_ok(
        &core,
        "alice",
        "CREATE TABLE cd (id BIGINT PRIMARY KEY, n BIGINT DEFAULT nextval('s'))",
    );
    let mut messages = Vec::new();
    for shape in ["autocommit", "plain_tx", "restarted_tx"] {
        let mut session = bound_session();
        let mut txn = core.new_session_transaction();
        if shape != "autocommit" {
            tx_ok(&core, &mut session, &mut txn, "BEGIN");
        }
        if shape == "restarted_tx" {
            tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s RESTART");
        }
        let err = copy_stmt_as(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "COPY cd (id) FROM STDIN",
            b"1\n2\n",
        )
        .expect_err(shape);
        assert_eq!(err.wire_code(), "0A000", "{shape}");
        messages.push(err.to_string());
        if shape != "autocommit" {
            tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
        }
    }
    assert!(
        messages.windows(2).all(|w| w[0] == w[1]),
        "the rejection text must not depend on the transaction shape: {messages:?}"
    );
    assert_eq!(
        messages[0],
        "feature not supported: nextval and currval are not supported in this context"
    );
    assert_eq!(auto_next(&core, "alice", "s"), 13);
}

// ---------------------------------------------------------------------------
// DO
// ---------------------------------------------------------------------------

const DO_STMT: &str = "DO $$ BEGIN INSERT INTO probe (id, n) VALUES (1, nextval('s')); END $$";

/// DDL を積んだ Tx（RESTART だけを積んだ Tx）の `DO` は固定文言の `0A000` のまま（簡易クエリ・拡張クエリの両方）。
/// 拒否後に Tx は失敗状態になり、採番・行は不変。RESTART より後の savepoint へ戻せば採番が続き（10）、RESTART より前へ
/// 戻せば RESTART 前の現在値の続き（13）になる。意図的な拒否（「#3854 の実装記録」節）。
// intentional: docs/design/explicit-transaction.md
#[test]
fn do_block_after_restart_stays_rejected_and_leaves_numbering_untouched() {
    for extended in [false, true] {
        let (core, _g) = world("sql3742-do-rej", Timing::BeforeRow, Body::Explicit);
        let mut session = bound_session();
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut session, &mut txn, "BEGIN");
        tx_ok(&core, &mut session, &mut txn, "SAVEPOINT before_restart");
        tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s RESTART");
        tx_ok(&core, &mut session, &mut txn, "SAVEPOINT after_restart");
        let err: SqlSurfaceError = if extended {
            ext_as(&core, "alice", &mut session, &mut txn, DO_STMT, &[]).expect_err("DO")
        } else {
            tx_err(&core, &mut session, &mut txn, DO_STMT)
        };
        assert_eq!(err.wire_code(), "0A000", "extended={extended}");
        assert_eq!(
            err.to_string(),
            "not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet",
            "extended={extended}"
        );
        assert_eq!(
            tx_err(&core, &mut session, &mut txn, "SELECT 1").wire_code(),
            "25P02",
            "extended={extended}"
        );
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO after_restart");
        assert_eq!(tx_next(&core, &mut session, &mut txn, "s"), 10);
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO before_restart");
        assert_eq!(tx_next(&core, &mut session, &mut txn, "s"), 13);
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
        // 先頭の savepoint まで戻したあとの 13 は払い出し済みなので、共有の現在値は 14 から進む。
        assert_eq!(auto_next(&core, "alice", "s"), 14, "extended={extended}");
    }
}

/// DDL の無い Tx の `DO` の採番は #3742 の前後で変わらない: 未 RESTART なら 13、autocommit で RESTART 済みなら 10 から。
/// ROLLBACK しても払い出した値は戻らない（次は 14・11）。
#[test]
fn do_block_in_a_plain_txn_numbers_from_the_shared_position() {
    for (restart_first, expected_first, expected_next) in [(false, 13, 14), (true, 10, 11)] {
        let (core, _g) = world("sql3742-do-plain", Timing::BeforeRow, Body::Explicit);
        if restart_first {
            auto_ok(&core, "alice", "ALTER SEQUENCE s RESTART");
        }
        let mut session = bound_session();
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut session, &mut txn, "BEGIN");
        tx_ok(&core, &mut session, &mut txn, DO_STMT);
        let sql = "SELECT n FROM probe WHERE id = 1 LIMIT 10";
        match tx_ok(&core, &mut session, &mut txn, sql) {
            SqlOutcome::Query(r) => {
                assert_eq!(r.rows.len(), 1);
                assert_eq!(int_cell(r.rows[0].cells.first()), expected_first);
            }
            other => panic!("{sql}: {other:?}"),
        }
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
        assert_eq!(auto_next(&core, "alice", "s"), expected_next);
    }
}

/// トリガ本体の式位置の `nextval`・`setval`（`x := nextval`・`SELECT nextval INTO`・`PERFORM nextval`・`PERFORM setval`）は、
/// RESTART を積んだ Tx でも autocommit でも固定文言の `0A000` で拒否され、採番を消費しない（受理は #3763）。
// tracked: #3763
#[test]
fn trigger_body_expression_nextval_and_setval_stay_unsupported() {
    const NEXTVAL_TEXT: &str =
        "feature not supported: nextval and currval are not supported in this context";
    let bodies = [
        (
            "DECLARE x BIGINT; BEGIN x := nextval('s'); RETURN NEW; END",
            NEXTVAL_TEXT,
        ),
        (
            "DECLARE x BIGINT; BEGIN SELECT nextval('s') INTO x; RETURN NEW; END",
            NEXTVAL_TEXT,
        ),
        ("BEGIN PERFORM nextval('s'); RETURN NEW; END", NEXTVAL_TEXT),
        (
            "BEGIN PERFORM setval('s', 50); RETURN NEW; END",
            "feature not supported: this statement is not supported inside a PL/pgSQL body",
        ),
    ];
    for (body, text) in bodies {
        for restarted in [false, true] {
            let (core, _g) = world("sql3742-body-expr", Timing::BeforeRow, Body::Explicit);
            auto_ok(&core, "alice", "DROP TRIGGER trg ON app.tt");
            auto_ok(
                &core,
                "alice",
                &format!("CREATE FUNCTION trg2() RETURNS trigger LANGUAGE plpgsql AS $$ {body} $$"),
            );
            auto_ok(
                &core,
                "alice",
                "CREATE TRIGGER trg2 BEFORE INSERT ON app.tt FOR EACH ROW EXECUTE FUNCTION trg2()",
            );
            let (mut session, mut txn) = open_txn(&core, restarted, &["ALTER SEQUENCE s RESTART"]);
            let err = fire(&core, &mut session, &mut txn, Entry::Insert, &[1])
                .expect_err("expression nextval in a trigger body");
            assert_eq!(err.0, "0A000", "{body} restarted={restarted}");
            assert_eq!(err.1, text, "{body} restarted={restarted}");
            tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
            // 世界 B（`restarted = false`）は RESTART を autocommit で確定済みなので START の 10、世界 A は ROLLBACK で 13。
            assert_eq!(
                auto_next(&core, "alice", "s"),
                if restarted { 13 } else { 10 },
                "{body} restarted={restarted}: the rejection must not consume or move the sequence"
            );
            assert_eq!(audit_ns(&core, &mut ddl_session()), Vec::<i64>::new());
        }
    }
}
