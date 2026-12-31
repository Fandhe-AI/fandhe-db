//! 同じ Tx で RESTART した SEQUENCE の採番の境界（SQL-80・SQL-31・TABLE-24 のポインタ、Issue #3742。設計記録:
//! `docs/design/explicit-transaction.md`「#3742 の実装記録」）。
//!
//! 3 テナント（alice・bob・carol）の越境（行・採番位置・文言のどれからも他テナントの存在が分からないこと）、
//! 未コミットの行が他セッション・他テナントから見えないこと、文の途中の中断（`57014`）の後に部分適用も値の漏れも
//! 残らないことを、トリガ本体・COPY の入口で固定する。#3742 の `sql3742_txn_restart_numbering_entries.rs` と同じ世界
//! （`sql3742_common.rs`）を使う。`57014` の決定的な注入は thread-local のプローブで時間依存になるため engine だけで固定し、
//! wire 層では固定しない（対応しない。理由は設計記録）。

use engine::core::{CopyPlan, EngineCore};
use engine::interrupt::{
    install_fire_after_checks_counting_immediate, InterruptReason, InterruptScope,
};
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;

use crate::sql3742_common::*;

/// 任意のテナントの `audit`・`audit2` の `n` を昇順で返す（autocommit の読み取り。確定済みの行と自テナントの行だけが見える）。
fn tenant_ns(core: &EngineCore, tenant: &str) -> Vec<i64> {
    let mut v = Vec::new();
    for table in ["audit", "audit2"] {
        let sql = format!("SELECT n FROM {table} LIMIT 1000");
        let out = auto(core, tenant, &sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        if let SqlOutcome::Query(r) = out {
            v.extend(r.rows.iter().map(|row| int_cell(row.cells.first())));
        }
    }
    v.sort_unstable();
    v
}

/// bob・carol が alice と同じキー（`audit` の id 1）の行と、同名の SCHEMA・表を持つ世界。
fn seed_other_tenants(core: &EngineCore) {
    for (tenant, n) in [("bob", 777), ("carol", 888)] {
        auto_ok(
            core,
            tenant,
            &format!("INSERT INTO audit (id, n) VALUES (1, {n})"),
        );
        auto_ok(core, tenant, "CREATE SCHEMA app");
        auto_ok(
            core,
            tenant,
            "CREATE TABLE app.tt (id BIGINT PRIMARY KEY, body TEXT)",
        );
        // 各テナントの採番位置は独立（それぞれ 10・11 を払い出して現在値 11）。
        assert_eq!(auto_next(core, tenant, "s"), 10);
        assert_eq!(auto_next(core, tenant, "s"), 11);
    }
}

// ---------------------------------------------------------------------------
// 3 テナントの越境
// ---------------------------------------------------------------------------

/// alice の Tx（RESTART → 発火）の途中・ROLLBACK では、bob・carol の行と採番位置が不変で、alice の払い出した値も行も
/// 漏れない。COMMIT では public SEQUENCE の RESTART が全テナントへ効き（既存の決定）、bob・carol は START から始まる。
/// これは RESTART を autocommit で行った世界と同じ値で、alice の払い出しは漏れない。
#[test]
fn other_tenants_rows_and_positions_are_untouched_by_a_restart_txn() {
    for entry in ENTRIES {
        // ROLLBACK
        let (core, _g) = world("sql3742-bounds-rb", Timing::BeforeRow, Body::Both);
        seed_other_tenants(&core);
        let mut session = bound_session();
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut session, &mut txn, "BEGIN");
        tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s RESTART");
        assert_eq!(fire(&core, &mut session, &mut txn, entry, &[1, 2]), Ok(2));
        // alice 自身の読み取りに、bob・carol の行は混ざらない。
        assert_eq!(
            tx_audit_ns(&core, &mut session, &mut txn),
            vec![10, 11, 12, 13],
            "{entry:?}"
        );
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
        assert_eq!(tenant_ns(&core, "bob"), vec![777], "{entry:?}");
        assert_eq!(tenant_ns(&core, "carol"), vec![888], "{entry:?}");
        assert_eq!(tenant_ns(&core, "alice"), Vec::<i64>::new(), "{entry:?}");
        for t in ["bob", "carol"] {
            assert_eq!(auto_next(&core, t, "s"), 12, "{entry:?} {t}");
        }
        assert_eq!(auto_next(&core, "alice", "s"), 13, "{entry:?}");

        // COMMIT（世界 A）と、RESTART を autocommit で行った世界（世界 B）の bob・carol・alice の次の値が一致する。
        let mut worlds = Vec::new();
        for restart_in_tx in [true, false] {
            let (core, _g) = world("sql3742-bounds-commit", Timing::BeforeRow, Body::Both);
            seed_other_tenants(&core);
            let mut session = bound_session();
            let mut txn;
            if restart_in_tx {
                txn = core.new_session_transaction();
                tx_ok(&core, &mut session, &mut txn, "BEGIN");
                tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s RESTART");
            } else {
                auto_ok(&core, "alice", "ALTER SEQUENCE s RESTART");
                txn = core.new_session_transaction();
                tx_ok(&core, &mut session, &mut txn, "BEGIN");
            }
            assert_eq!(fire(&core, &mut session, &mut txn, entry, &[1, 2]), Ok(2));
            tx_ok(&core, &mut session, &mut txn, "COMMIT");
            worlds.push((
                tenant_ns(&core, "alice"),
                tenant_ns(&core, "bob"),
                tenant_ns(&core, "carol"),
                auto_next(&core, "alice", "s"),
                auto_next(&core, "bob", "s"),
                auto_next(&core, "carol", "s"),
            ));
        }
        assert_eq!(worlds[0], worlds[1], "{entry:?}: world A and B diverge");
        assert_eq!(
            worlds[0],
            (vec![10, 11, 12, 13], vec![777], vec![888], 14, 10, 10),
            "{entry:?}"
        );
    }
}

/// bob が持つ SCHEMA・表・SEQUENCE を指す alice の文は、誰も持たない世界と同じ SQLSTATE・文言で拒否される
/// （RESTART を積んだ明示 Tx と、DDL の無い明示 Tx の両方）。4 文とも `3F000` の固定文言（`schema does not exist: hidden`）。
#[test]
fn statements_naming_another_tenants_objects_answer_as_if_absent() {
    let statements: &[(&str, &str)] = &[
        ("insert", "INSERT INTO hidden.x (id) VALUES (1)"),
        (
            "nextval",
            "INSERT INTO probe (id, n) VALUES (1, nextval('hidden.q'))",
        ),
        ("alter_restart", "ALTER SEQUENCE hidden.q RESTART"),
        ("copy", "COPY hidden.x FROM STDIN"),
    ];
    for in_tx in [true, false] {
        let mut answers: Vec<Vec<(&'static str, String)>> = Vec::new();
        for bob_has_objects in [true, false] {
            let (core, _g) = world("sql3742-hidden", Timing::BeforeRow, Body::Explicit);
            if bob_has_objects {
                auto_ok(&core, "bob", "CREATE SCHEMA hidden");
                auto_ok(
                    &core,
                    "bob",
                    "CREATE TABLE hidden.x (id BIGINT PRIMARY KEY)",
                );
                auto_ok(&core, "bob", "CREATE SEQUENCE hidden.q");
            }
            let mut one = Vec::new();
            for (name, sql) in statements {
                let mut session = bound_session();
                let mut txn = core.new_session_transaction();
                tx_ok(&core, &mut session, &mut txn, "BEGIN");
                if in_tx {
                    tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s RESTART");
                }
                let err = if *name == "copy" {
                    copy_stmt_as(&core, "alice", &mut session, &mut txn, sql, b"1\n")
                        .expect_err(sql)
                } else {
                    tx_err(&core, &mut session, &mut txn, sql)
                };
                one.push((err.wire_code(), err.to_string()));
                let _ = tx_as(&core, "alice", &mut session, &mut txn, "ROLLBACK");
            }
            answers.push(one);
        }
        assert_eq!(
            answers[0], answers[1],
            "in_tx={in_tx}: an answer depends on another tenant's objects"
        );
        // 4 文とも、bob の SCHEMA の有無によらず固定の `3F000`・文言（bob の存在を示さない）。
        let absent = ("3F000", "schema does not exist: hidden".to_string());
        assert_eq!(
            answers[0],
            vec![absent; statements.len()],
            "in_tx={in_tx}: unexpected answers"
        );
    }
}

/// bob・carol の行・定義の有無で、alice の件数・タグ・文言・採番値が変わらない（世界の比較 + 絶対値）。
#[test]
fn alices_answers_do_not_depend_on_other_tenants_data() {
    for entry in ENTRIES {
        let mut observed = Vec::new();
        for others in [true, false] {
            let (core, _g) = world("sql3742-indep", Timing::AfterRow, Body::Both);
            if others {
                seed_other_tenants(&core);
            }
            let mut session = bound_session();
            let mut txn = core.new_session_transaction();
            tx_ok(&core, &mut session, &mut txn, "BEGIN");
            tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s RESTART");
            let r = fire(&core, &mut session, &mut txn, entry, &[1, 2]);
            // 同じキーの重複: alice 自身の 1 行目は一意制約違反。bob・carol の id 1 の行があっても文言は変わらない。
            let ns = tx_audit_ns(&core, &mut session, &mut txn);
            let dup = fire(&core, &mut session, &mut txn, entry, &[1]);
            observed.push((r, dup, ns));
        }
        assert_eq!(observed[0], observed[1], "{entry:?}");
        assert_eq!(observed[0].0, Ok(2), "{entry:?}");
        assert_eq!(observed[0].2, vec![10, 11, 12, 13], "{entry:?}");
        assert_eq!(
            observed[0].1.clone().expect_err("duplicate").0,
            "23505",
            "{entry:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// 未コミットの不可視
// ---------------------------------------------------------------------------

/// alice の Tx 中、同じテナントの別セッションにも bob・carol にも、本体が書いた行・COPY の行は見えない。COMMIT の後にだけ
/// alice の別セッションに見える。採番は Tx の終了後の値（14）で確かめる。
#[test]
fn uncommitted_trigger_and_copy_rows_are_invisible_outside_the_txn() {
    for entry in ENTRIES {
        let (core, _g) = world("sql3742-invisible", Timing::BeforeRow, Body::Both);
        seed_other_tenants(&core);
        let mut session = bound_session();
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut session, &mut txn, "BEGIN");
        tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s RESTART");
        assert_eq!(fire(&core, &mut session, &mut txn, entry, &[1, 2]), Ok(2));
        assert_eq!(
            tx_audit_ns(&core, &mut session, &mut txn),
            vec![10, 11, 12, 13]
        );
        // 別セッション（同じテナント）と他テナントの読み取り。
        assert_eq!(tenant_ns(&core, "alice"), Vec::<i64>::new(), "{entry:?}");
        assert_eq!(tenant_ns(&core, "bob"), vec![777], "{entry:?}");
        assert_eq!(tenant_ns(&core, "carol"), vec![888], "{entry:?}");
        tx_ok(&core, &mut session, &mut txn, "COMMIT");
        assert_eq!(tenant_ns(&core, "alice"), vec![10, 11, 12, 13], "{entry:?}");
        assert_eq!(tenant_ns(&core, "bob"), vec![777], "{entry:?}");
        assert_eq!(auto_next(&core, "alice", "s"), 14, "{entry:?}");
    }
}

// ---------------------------------------------------------------------------
// 中断（57014）
// ---------------------------------------------------------------------------

/// COPY の確定（`commit_copy_in_txn_in_session`）だけにプローブをかけて駆動する。`probe` が `Some(n)` なら通過回数 `n` で
/// 期限切れを発火させる。確認点の名前は返さない（掃引の終端は成功で判定する）。
fn copy_commit_with_probe<'e>(
    core: &'e EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'e>,
    data: &[u8],
    probe: u32,
) -> Result<u64, engine::sql::allowlist::SqlSurfaceError> {
    let policy = ctx("alice");
    let plan =
        core.begin_copy_in_txn(&policy, session, txn, "COPY app.tt (id, body) FROM STDIN")?;
    let CopyPlan::From(mut cs) = plan else {
        panic!("expected COPY FROM STDIN plan");
    };
    cs.feed(data)?;
    let batch = cs.finish()?;
    let _p = install_fire_after_checks_counting_immediate(probe);
    core.commit_copy_in_txn_in_session(&policy, session, txn, batch)
        .map(|o| o.rows_affected)
}

/// 通過回数 `n` で中断した文が払い出していた値の数を 10（RESTART の START）へ足した、再実行の先頭の採番値。
/// 確認点の配置（本体 1 回の実行ごとに数回通る）で決まる実測の絶対値で、3 入口で同じ。確認点を増減したら見直す。
/// 空の 3 表（`audit`・`audit2`・`app.tt`）は、最初の書き込みで一意キーの索引を作り、書いた 1 行ぶんの確認点を通る。
fn start_after_interrupt_at(n: u32) -> i64 {
    match n {
        0..=3 => 10,
        4..=7 => 11,
        8..=15 => 12,
        16..=18 => 13,
        _ => 14,
    }
}

/// 期限切れの確認点の通過回数 `n` を 0 から「発火せず成功する最初の `n`」まで掃引する（簡易 INSERT・拡張 Execute・COPY の確定）。
/// 各 `n` で、部分適用が残らず（`ROLLBACK TO` の後に行なし）、Tx が失敗状態になり、RESTART より後の savepoint へ戻した後の
/// 同じ文が通り、採番が単調増加で重複せず、ROLLBACK 後の共有の現在値が不変（次は 13）であることを固定する。
#[test]
fn deadline_in_trigger_body_and_copy_commit_leaves_no_partial_state() {
    for entry in ENTRIES {
        let mut fired_somewhere = false;
        let mut finished = false;
        for n in 0..400u32 {
            let (core, _g) = world("sql3742-deadline", Timing::BeforeRow, Body::Both);
            let mut session = bound_session();
            let mut txn = core.new_session_transaction();
            tx_ok(&core, &mut session, &mut txn, "BEGIN");
            tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s RESTART");
            tx_ok(&core, &mut session, &mut txn, "SAVEPOINT p");
            let first = match entry {
                Entry::Copy => {
                    copy_commit_with_probe(&core, &mut session, &mut txn, b"1\tx\n2\tx\n", n)
                        .map_err(|e| (e.wire_code(), e.to_string()))
                }
                _ => {
                    let _p = install_fire_after_checks_counting_immediate(n);
                    fire(&core, &mut session, &mut txn, entry, &[1, 2])
                }
            };
            match first {
                Ok(rows) => {
                    assert_eq!(rows, 2, "{entry:?} n={n}");
                    assert_eq!(
                        tx_audit_ns(&core, &mut session, &mut txn),
                        vec![10, 11, 12, 13],
                        "{entry:?} n={n}"
                    );
                    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
                    finished = true;
                    break;
                }
                Err((code, msg)) => {
                    fired_somewhere = true;
                    assert_eq!(code, "57014", "{entry:?} n={n}: {msg}");
                    assert_eq!(
                        tx_err(&core, &mut session, &mut txn, "SELECT 1").wire_code(),
                        "25P02",
                        "{entry:?} n={n}"
                    );
                    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO p");
                    assert_eq!(
                        tx_audit_ns(&core, &mut session, &mut txn),
                        Vec::<i64>::new(),
                        "{entry:?} n={n}: partial rows must be gone"
                    );
                    // 同じ文が通る。採番は中断までに払い出した分の続きで、位置ごとに決まる絶対値（4 値は連続）。
                    assert_eq!(
                        fire(&core, &mut session, &mut txn, entry, &[1, 2]),
                        Ok(2),
                        "{entry:?} n={n}"
                    );
                    // COPY の確定は、トリガより前の入口に確認点が 1 つ多い。
                    let start = start_after_interrupt_at(match entry {
                        Entry::Copy => n.saturating_sub(1),
                        _ => n,
                    });
                    assert_eq!(
                        tx_audit_ns(&core, &mut session, &mut txn),
                        vec![start, start + 1, start + 2, start + 3],
                        "{entry:?} n={n}"
                    );
                    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
                }
            }
            // 中断・ROLLBACK のどちらでも共有の現在値は不変。
            assert_eq!(auto_next(&core, "alice", "s"), 13, "{entry:?} n={n}");
            assert_eq!(audit_ns(&core, &mut ddl_session()), Vec::<i64>::new());
        }
        assert!(fired_somewhere, "{entry:?}: no check point fired");
        assert!(finished, "{entry:?}: the sweep did not reach a success");
    }
}

/// 中断の確認点を 1024 回以上通る行数（`CHECK_STRIDE` ごとに `poll` が評価されるため、`poll` の 2 回目を文の途中で呼ばせる）。
const MANY_ROWS: i64 = 600;

/// 利用者の取り消し・クライアント切断の割り込み（`InterruptScope`）でも、中断した文は `57014` で部分適用を残さず、
/// RESTART より後の savepoint へ戻すと同じ文が通る。`poll` は最初の確認点（文の入口）と、その後は `CHECK_STRIDE` 回ごとに
/// しか呼ばれないため、入口で止める形（`k = 0`: 最初の `poll` で切断）と、行数を多くして 2 回目の `poll`（`k = 1`）を
/// トリガ本体の実行中に呼ばせる形の 2 つを固定する。後者は、中断した文が既に採番を進めたこと（再実行の先頭が 10 を超える）
/// で、入口だけで止まっていないことを示す。
#[test]
fn client_gone_interrupt_in_trigger_body_leaves_no_partial_state() {
    for entry in ENTRIES {
        // 拡張クエリはパラメータ数の上限（64）で 32 行までしか流せず `poll` の 2 回目まで届かないため、入口の停止だけを固定する。
        let (rows, ks): (i64, &[u32]) = match entry {
            Entry::Ext => (32, &[0]),
            _ => (MANY_ROWS, &[0, 1]),
        };
        let ids: Vec<i64> = (1..=rows).collect();
        for &k in ks {
            let (core, _g) = world("sql3742-interrupt", Timing::BeforeRow, Body::Both);
            let mut session = bound_session();
            let mut txn = core.new_session_transaction();
            tx_ok(&core, &mut session, &mut txn, "BEGIN");
            tx_ok(&core, &mut session, &mut txn, "ALTER SEQUENCE s RESTART");
            tx_ok(&core, &mut session, &mut txn, "SAVEPOINT p");
            let r = {
                let mut calls = 0u32;
                let _scope = InterruptScope::install(Box::new(move || {
                    calls += 1;
                    (calls > k).then_some(InterruptReason::ClientGone)
                }));
                fire(&core, &mut session, &mut txn, entry, &ids)
            };
            let (code, msg) = r.expect_err("the interrupt must stop the statement");
            assert_eq!(code, "57014", "{entry:?} k={k}: {msg}");
            assert_eq!(
                tx_err(&core, &mut session, &mut txn, "SELECT 1").wire_code(),
                "25P02",
                "{entry:?} k={k}"
            );
            tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO p");
            assert_eq!(
                tx_audit_ns(&core, &mut session, &mut txn),
                Vec::<i64>::new(),
                "{entry:?} k={k}: partial rows must be gone"
            );
            assert_eq!(
                fire(&core, &mut session, &mut txn, entry, &ids),
                Ok(rows as u64),
                "{entry:?} k={k}"
            );
            let ns = tx_audit_ns(&core, &mut session, &mut txn);
            let start = *ns.first().expect("rows");
            assert_eq!(ns.len() as i64, 2 * rows, "{entry:?} k={k}");
            assert!(
                ns.windows(2).all(|w| w[1] == w[0] + 1),
                "{entry:?} k={k}: numbers must be consecutive and unique"
            );
            if k == 0 {
                assert_eq!(start, 10, "{entry:?}: the entry stop consumes nothing");
            } else {
                assert!(start > 10, "{entry:?}: no trigger body ran before the stop");
            }
            tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
            assert_eq!(auto_next(&core, "alice", "s"), 13, "{entry:?} k={k}");
        }
    }
}
