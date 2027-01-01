//! Tx 内の SCHEMA 配下の `ALTER SEQUENCE`（SQL-80・TABLE-27 のポインタ）の結合テスト。
//! 設計記録: `docs/design/explicit-transaction.md`「#4022 の実装記録」。
//!
//! 基準（オラクル）は同じ DDL を autocommit で先に確定させた世界の結果と SQLSTATE。受理した形・残した拒否・
//! 状態（COMMIT・ROLLBACK・SAVEPOINT）・改名後の取り違え防止・3 テナントの越境・中断を固定する。

use engine::core::EngineCore;
use engine::interrupt::{
    checks_seen, install_fire_after_checks_counting_immediate, DeadlineScope, StatementDeadline,
};
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::Cell;
use engine::sql::transaction::TransactionStatus;
use engine::sql::SqlOutcome;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use crate::sql3746_common::*;

fn world(label: &str) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = new_core(label);
    auto_ok(&core, "CREATE SCHEMA s");
    auto_ok(
        &core,
        "CREATE TABLE public.d (id BIGINT PRIMARY KEY, n BIGINT)",
    );
    auto_ok(&core, "CREATE SEQUENCE s.q START 10");
    (core, g)
}

fn int_of(r: Result<SqlOutcome, SqlSurfaceError>) -> Result<i64, String> {
    match r {
        Ok(SqlOutcome::Query(q)) => match q.rows.first().and_then(|row| row.cells.first()) {
            Some(Cell::SignedInteger(v)) => Ok(*v),
            Some(Cell::Integer(v)) => Ok(i64::try_from(*v).expect("fits")),
            other => panic!("integer cell expected, got {other:?}"),
        },
        Ok(other) => panic!("query expected: {other:?}"),
        Err(e) => Err(e.wire_code().to_string()),
    }
}

static DRAW_ID: AtomicU64 = AtomicU64::new(1);

/// `nextval` は `INSERT ... VALUES` の単独形でだけ使えるため、受け皿の表 `public.d` へ払い出して値を返す。
fn draw_insert(name: &str) -> (u64, String) {
    let id = DRAW_ID.fetch_add(1, Ordering::Relaxed);
    (
        id,
        format!(
            "INSERT INTO public.d (id, n) VALUES ({id}, nextval('{name}')) USING OPERATION_ID 'op-d-{id}'"
        ),
    )
}

fn next_auto(core: &EngineCore, tenant: &str, name: &str) -> Result<i64, String> {
    let _ = auto_as(
        core,
        tenant,
        "CREATE TABLE public.d (id BIGINT PRIMARY KEY, n BIGINT)",
    );
    let (id, sql) = draw_insert(name);
    auto_as(core, tenant, &sql).map_err(|e| e.wire_code().to_string())?;
    int_of(auto_as(
        core,
        tenant,
        &format!("SELECT n FROM public.d WHERE id = {id}"),
    ))
}

fn next_tx<'a>(
    core: &'a EngineCore,
    session: &mut engine::sql::mode::SessionState,
    txn: &mut engine::sql::transaction::SessionTransaction<'a>,
    name: &str,
) -> Result<i64, String> {
    let (_, sql) = draw_insert(name);
    tx(core, session, txn, &sql).map_err(|e| e.wire_code().to_string())?;
    int_of(tx(core, session, txn, "SELECT lastval()"))
}

/// 受理した形は COMMIT 後に autocommit の基準と同じ採番になる（修飾名・path 解決の未修飾名の両方）。
#[test]
fn accepted_forms_match_autocommit() {
    let forms: [(&str, Option<&str>); 8] = [
        ("ALTER SEQUENCE s.q RESTART", None),
        ("ALTER SEQUENCE s.q RESTART WITH 50", None),
        ("ALTER SEQUENCE s.q INCREMENT BY 5", None),
        ("ALTER SEQUENCE s.q MINVALUE 3 MAXVALUE 100 CYCLE", None),
        ("ALTER SEQUENCE s.q START 7", None),
        ("ALTER SEQUENCE s.q RENAME TO q2", None),
        ("ALTER SEQUENCE q RESTART WITH 50", Some("s")),
        ("ALTER SEQUENCE q INCREMENT BY 5", Some("s")),
    ];
    for (sql, path) in forms {
        let (base, _g1) = world("sql4022-accept-base");
        let (core, _g2) = world("sql4022-accept-txn");
        auto_ok(&base, &sql.replace("SEQUENCE q", "SEQUENCE s.q"));
        let (mut session, mut txn) = begin_session(&core, path);
        let r = tx(&core, &mut session, &mut txn, sql);
        assert!(r.is_ok(), "{sql}: {}", shown(&r));
        tx_ok(&core, &mut session, &mut txn, "COMMIT");
        let name = if sql.contains("RENAME") {
            "s.q2"
        } else {
            "s.q"
        };
        for _ in 0..2 {
            let (a, b) = (
                next_auto(&core, "alice", name),
                next_auto(&base, "alice", name),
            );
            assert!(a.is_ok(), "{sql}");
            assert_eq!(a, b, "{sql}");
        }
        if sql.contains("RENAME") {
            assert_eq!(next_auto(&core, "alice", "s.q"), Err("42P01".to_string()));
        }
    }
}

/// `RESTART WITH` の後、同じ Tx の `nextval`・`setval`・`lastval` が通り、COMMIT 後も位置が続く。
#[test]
fn restart_then_use_in_one_transaction() {
    let (core, _g) = world("sql4022-use");
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER SEQUENCE s.q RESTART WITH 50",
    );
    assert_eq!(next_tx(&core, &mut session, &mut txn, "s.q"), Ok(50));
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER SEQUENCE s.q INCREMENT BY 10",
    );
    assert_eq!(next_tx(&core, &mut session, &mut txn, "s.q"), Ok(60));
    assert_eq!(
        int_of(tx(
            &core,
            &mut session,
            &mut txn,
            "SELECT setval('s.q', 200)"
        )),
        Ok(200)
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(next_auto(&core, "alice", "s.q"), Ok(210));
}

/// 失敗の SQLSTATE が autocommit と一致する（構文の段の `0A000` は全経路で同じ）。
#[test]
// intentional: docs/design/sequence-namespace-and-ledger.md
fn rejections_match_autocommit() {
    let forms = [
        "ALTER SEQUENCE s.q RENAME TO q2",
        "ALTER SEQUENCE s.q RENAME TO t",
        "ALTER SEQUENCE s.nosuch RESTART",
        "ALTER SEQUENCE nosuch.q RESTART",
        "ALTER SEQUENCE s.q MINVALUE 100 MAXVALUE 1",
        "ALTER SEQUENCE s.dep RENAME TO dep2",
        "ALTER SEQUENCE s.q SET SCHEMA public",
        "ALTER SEQUENCE IF EXISTS s.q RESTART",
        "ALTER SEQUENCE s.q OWNED BY NONE",
        "ALTER SEQUENCE s.q OWNER TO alice",
        "ALTER SEQUENCE s.q CACHE 5",
        "ALTER SEQUENCE s.q RENAME TO s.q3",
    ];
    let setup = |label: &str| {
        let (core, g) = world(label);
        auto_ok(&core, "CREATE SEQUENCE s.q2");
        auto_ok(&core, "CREATE SEQUENCE s.dep");
        auto_ok(&core, "CREATE TABLE s.t (id BIGINT PRIMARY KEY)");
        auto_ok(
            &core,
            "CREATE TABLE s.u (id BIGINT DEFAULT nextval('s.dep'))",
        );
        (core, g)
    };
    for sql in forms {
        let (base, _g1) = setup("sql4022-rej-base");
        let expected = shown(&auto_as(&base, "alice", sql));
        let (core, _g2) = setup("sql4022-rej-txn");
        let (mut session, mut txn) = begin_session(&core, None);
        let got = shown(&tx(&core, &mut session, &mut txn, sql));
        assert_eq!(got.split(':').next(), expected.split(':').next(), "{sql}");
        if got != "ok" {
            assert_eq!(txn.status(), TransactionStatus::Failed, "{sql}");
        }
        let _ = tx(&core, &mut session, &mut txn, "ROLLBACK");
    }
}

/// `public` にだけ同名がある名前への改名は受理され、`public` 側は無傷。
#[test]
fn rename_to_name_only_in_public_is_accepted() {
    let (core, _g) = world("sql4022-rename-public");
    auto_ok(&core, "CREATE SEQUENCE public.q2 START 500");
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER SEQUENCE s.q RENAME TO q2",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(next_auto(&core, "alice", "q2"), Ok(500));
    assert_eq!(next_auto(&core, "alice", "s.q2"), Ok(10));
}

/// 改名の後の未修飾 `q2` は改名先の `s.q2` で、`public` の同名は進まない。
#[test]
fn statements_after_rename_resolve_to_the_new_name() {
    let followups = [
        draw_insert("q2").1,
        "SELECT 1".to_string(),
        "DROP SEQUENCE q2".to_string(),
        "ALTER SEQUENCE q2 RESTART".to_string(),
        "CREATE TABLE s.z (id BIGINT DEFAULT nextval('q2'))".to_string(),
    ];
    for end in ["COMMIT", "ROLLBACK"] {
        for sql in &followups {
            let (core, _g) = world("sql4022-after-rename");
            auto_ok(&core, "CREATE SEQUENCE public.q2 START 100");
            auto_ok(&core, "CREATE SEQUENCE public.q START 200");
            assert_eq!(next_auto(&core, "alice", "q2"), Ok(100));
            assert_eq!(next_auto(&core, "alice", "q"), Ok(200));
            let (mut session, mut txn) = begin_session(&core, Some("s, public"));
            tx_ok(
                &core,
                &mut session,
                &mut txn,
                "ALTER SEQUENCE s.q RENAME TO q2",
            );
            tx_ok(&core, &mut session, &mut txn, sql);
            let _ = tx(&core, &mut session, &mut txn, end);
            assert_eq!(next_auto(&core, "alice", "q2"), Ok(101), "{sql} {end}");
            assert_eq!(next_auto(&core, "alice", "q"), Ok(201), "{sql} {end}");
        }
    }
    // 拡張クエリも同じ解決になる。
    let (core, _g) = world("sql4022-after-rename-ext");
    auto_ok(&core, "CREATE SEQUENCE public.q2 START 100");
    let (mut session, mut txn) = begin_session(&core, Some("s, public"));
    assert!(session.bind_resolution_tenant("alice"));
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER SEQUENCE s.q RENAME TO q2",
    );
    let r = ext(&core, "alice", &mut session, &mut txn, &draw_insert("q2").1);
    r.expect("extended draw");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(next_auto(&core, "alice", "q2"), Ok(100));
}

/// オプション変更・RESTART は後続の未修飾名を閉じない（名前は消えない）。
#[test]
fn option_change_keeps_following_statements_open() {
    let (core, _g) = world("sql4022-open");
    let (mut session, mut txn) = begin_session(&core, Some("s"));
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER SEQUENCE q RESTART WITH 30",
    );
    assert_eq!(next_tx(&core, &mut session, &mut txn, "q"), Ok(30));
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(next_auto(&core, "alice", "s.q"), Ok(31));
}

/// COMMIT・ROLLBACK・SAVEPOINT への `ROLLBACK TO` の後の定義と採番位置。
#[test]
fn rollback_and_savepoint_restore_sequence_state() {
    for sql in [
        "ALTER SEQUENCE s.q RESTART WITH 50",
        "ALTER SEQUENCE s.q INCREMENT BY 5",
        "ALTER SEQUENCE s.q RENAME TO q2",
    ] {
        let (core, _g) = world("sql4022-state");
        // DDL の前の SAVEPOINT への ROLLBACK TO: 取り消され、後続文が再び開く。
        let (mut session, mut txn) = begin_session(&core, None);
        tx_ok(&core, &mut session, &mut txn, "SAVEPOINT a");
        tx_ok(&core, &mut session, &mut txn, sql);
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO a");
        assert_eq!(
            next_tx(&core, &mut session, &mut txn, "s.q"),
            Ok(10),
            "{sql}"
        );
        tx_ok(&core, &mut session, &mut txn, "COMMIT");
        assert_eq!(next_auto(&core, "alice", "s.q"), Ok(11), "{sql}");
        // ROLLBACK: 定義は元のまま。
        let (mut session, mut txn) = begin_session(&core, None);
        tx_ok(&core, &mut session, &mut txn, sql);
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
        assert_eq!(next_auto(&core, "alice", "s.q"), Ok(12), "{sql}");
        assert_eq!(
            next_auto(&core, "alice", "s.q2"),
            Err("42P01".to_string()),
            "{sql}"
        );
        // DDL の後の SAVEPOINT への ROLLBACK TO: DDL は残る。
        let (mut session, mut txn) = begin_session(&core, None);
        tx_ok(&core, &mut session, &mut txn, sql);
        tx_ok(&core, &mut session, &mut txn, "SAVEPOINT b");
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO b");
        tx_ok(&core, &mut session, &mut txn, "COMMIT");
        let name = if sql.contains("RENAME") {
            "s.q2"
        } else {
            "s.q"
        };
        assert!(next_auto(&core, "alice", name).is_ok(), "{sql}");
    }
}

/// SCHEMA DDL の後の `ALTER SEQUENCE` は既存の門のまま `0A000`。
#[test]
// intentional: docs/design/explicit-transaction.md
fn alter_after_schema_ddl_stays_closed() {
    let (core, _g) = world("sql4022-after-schema-ddl");
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(&core, &mut session, &mut txn, "CREATE SCHEMA n");
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, "ALTER SEQUENCE s.q RESTART"),
        "0A000"
    );
}

/// BEGIN の後に別セッションが確定した `DROP SCHEMA` の後は、autocommit と同じ SQLSTATE。
#[test]
fn dropped_schema_is_not_reachable() {
    for sql in [
        "ALTER SEQUENCE s.q RESTART",
        "ALTER SEQUENCE s.q RENAME TO q2",
    ] {
        let (core, _g) = world("sql4022-concurrent");
        let (mut session, mut txn) = begin_session(&core, None);
        auto_ok(&core, "DROP SCHEMA s CASCADE");
        let got = shown(&tx(&core, &mut session, &mut txn, sql));
        let expected = shown(&auto_as(&core, "alice", sql));
        assert_eq!(got.split(':').next(), expected.split(':').next(), "{sql}");
    }
}

/// 3 テナントの越境: 他テナントの同名 SEQUENCE の採番は動かず、他テナントだけが持つ名前の応答は不在と同じ。
#[test]
fn three_tenants_do_not_see_each_other() {
    let (core, _g) = new_core("sql4022-tenants");
    for t in ["alice", "bob", "carol"] {
        auto_ok_as(&core, t, "CREATE SCHEMA s");
    }
    auto_ok_as(&core, "alice", "CREATE SEQUENCE s.q START 1");
    auto_ok_as(&core, "bob", "CREATE SEQUENCE s.q START 1000");
    auto_ok_as(&core, "carol", "CREATE SEQUENCE s.q START 2000");
    for end in ["COMMIT", "ROLLBACK"] {
        let (mut session, mut txn) = begin_session(&core, None);
        tx_ok(
            &core,
            &mut session,
            &mut txn,
            "ALTER SEQUENCE s.q RESTART WITH 7",
        );
        tx_ok(
            &core,
            &mut session,
            &mut txn,
            "ALTER SEQUENCE s.q INCREMENT BY 3",
        );
        tx_ok(
            &core,
            &mut session,
            &mut txn,
            "ALTER SEQUENCE s.q RENAME TO q2",
        );
        tx_ok(&core, &mut session, &mut txn, end);
        if end == "COMMIT" {
            auto_ok_as(&core, "alice", "ALTER SEQUENCE s.q2 RENAME TO q");
        }
    }
    assert_eq!(next_auto(&core, "bob", "s.q"), Ok(1000));
    assert_eq!(next_auto(&core, "carol", "s.q"), Ok(2000));
    assert_eq!(next_auto(&core, "alice", "s.q"), Ok(7));

    auto_ok_as(&core, "bob", "CREATE SCHEMA only_bob");
    auto_ok_as(&core, "bob", "CREATE SEQUENCE only_bob.q");
    auto_ok_as(&core, "bob", "CREATE SEQUENCE s.w");
    let (w2, _g2) = new_core("sql4022-tenants-empty");
    auto_ok_as(&w2, "alice", "CREATE SCHEMA s");
    for sql in [
        "ALTER SEQUENCE s.w RESTART",
        "ALTER SEQUENCE s.w RENAME TO w2",
        "ALTER SEQUENCE only_bob.q RESTART",
        "ALTER SEQUENCE only_bob.q RENAME TO q2",
    ] {
        let observe = |c: &EngineCore| {
            let (mut session, mut txn) = begin_session(c, None);
            let r = shown(&tx(c, &mut session, &mut txn, sql));
            let _ = tx(c, &mut session, &mut txn, "ROLLBACK");
            r
        };
        let (a, b) = (observe(&core), observe(&w2));
        assert!(!a.contains('#'), "{sql}: {a}");
        assert_eq!(a.split(':').next(), b.split(':').next(), "{sql}");
    }
}

/// 中断: 確認点を前倒しで発火させても `57014` で、`ROLLBACK TO` の後に定義と採番位置が元のまま。
/// `nextval` で進んだ番号は `ROLLBACK TO` で戻らないので、位置ごとに新しい DB で確かめる。
#[test]
fn interrupt_leaves_no_partial_effect() {
    for sql in [
        "ALTER SEQUENCE s.q RESTART WITH 50",
        "ALTER SEQUENCE s.q INCREMENT BY 5",
        "ALTER SEQUENCE s.q RENAME TO q2",
    ] {
        let total = {
            let (core, _g) = world("sql4022-cancel");
            let (mut session, mut txn) = begin_session(&core, None);
            let _g = install_fire_after_checks_counting_immediate(u32::MAX);
            tx_ok(&core, &mut session, &mut txn, sql);
            checks_seen()
        };
        // 値の変更は確認点を持たない。改名は持つので、数え漏れると掃引が空になる。
        assert!(
            total > 0 || !sql.contains("RENAME"),
            "{sql}: nothing is swept"
        );
        for n in 0..total {
            let (core, _g) = world("sql4022-cancel");
            let (mut session, mut txn) = begin_session(&core, None);
            tx_ok(&core, &mut session, &mut txn, "SAVEPOINT sp");
            let r = {
                let _g = install_fire_after_checks_counting_immediate(n);
                tx(&core, &mut session, &mut txn, sql)
            };
            let e = r.expect_err("every position stops the statement");
            assert_eq!(e.wire_code(), "57014", "{sql} n={n}");
            assert_eq!(txn.status(), TransactionStatus::Failed, "{sql} n={n}");
            tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO sp");
            let next = next_tx(&core, &mut session, &mut txn, "s.q");
            assert_eq!(next, Ok(10), "{sql} n={n}");
        }

        let (core, _g) = world("sql4022-cancel");
        let (mut session, mut txn) = begin_session(&core, None);
        let r = {
            let _g = DeadlineScope::install(StatementDeadline::at(Instant::now()));
            tx(&core, &mut session, &mut txn, sql)
        };
        // 確認点を持たない形は期限切れでも通る。どちらでも ROLLBACK で何も残らない。
        if let Err(e) = &r {
            assert_eq!(e.wire_code(), "57014", "{sql}");
        }
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
        assert_eq!(next_auto(&core, "alice", "s.q"), Ok(10), "{sql}");
    }
}
