//! Tx 内の SCHEMA 配下の `CREATE SEQUENCE`・`DROP SEQUENCE`（SQL-80・TABLE-27 のポインタ）の結合テスト。
//! 設計記録: `docs/design/explicit-transaction.md`「#4021 の実装記録」。
//!
//! 基準（オラクル）は同じ DDL を autocommit で先に確定させた世界の結果と SQLSTATE。受理した形・残した拒否・
//! 状態（COMMIT・ROLLBACK・SAVEPOINT）・採番の取り違え防止・3 テナントの越境・中断を固定する。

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
    (core, g)
}

/// 1 行 1 列の整数（`nextval` 等）。失敗は SQLSTATE を `Err` で返す。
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

/// autocommit で払い出す（受け皿の表は無ければ作る）。失敗は SQLSTATE を `Err` で返す。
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

/// Tx 内で払い出し、`lastval()` で値を読む。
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

/// 受理した形は COMMIT 後に autocommit の基準と同じ採番になる。同名の再作成は `42P07`。
#[test]
fn accepted_forms_match_autocommit() {
    let forms: [(&str, Option<&str>); 4] = [
        ("CREATE SEQUENCE s.q", None),
        ("CREATE SEQUENCE s.q START 10 INCREMENT 5", None),
        ("CREATE SEQUENCE s.q MINVALUE 3 MAXVALUE 100 CYCLE", None),
        ("CREATE SEQUENCE q", Some("s")),
    ];
    for (sql, path) in forms {
        let (base, _g1) = world("sql4021-accept-base");
        let (core, _g2) = world("sql4021-accept-txn");
        auto_ok(&base, &sql.replace("SEQUENCE q", "SEQUENCE s.q"));
        let (mut session, mut txn) = begin_session(&core, path);
        let r = tx(&core, &mut session, &mut txn, sql);
        assert!(r.is_ok(), "{sql}: {}", shown(&r));
        tx_ok(&core, &mut session, &mut txn, "COMMIT");
        let (a, b) = (
            next_auto(&core, "alice", "s.q"),
            next_auto(&base, "alice", "s.q"),
        );
        assert!(a.is_ok(), "{sql}");
        assert_eq!(a, b, "{sql}");
        assert_eq!(
            auto_as(&core, "alice", "CREATE SEQUENCE s.q")
                .expect_err("dup")
                .wire_code(),
            "42P07"
        );
    }
}

/// 作成直後の `nextval`・`lastval`・`setval` が Tx 内で通り、COMMIT 後も位置が続く。
#[test]
fn create_then_use_in_one_transaction() {
    let (core, _g) = world("sql4021-use");
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(&core, &mut session, &mut txn, "CREATE SEQUENCE s.q START 7");
    assert_eq!(next_tx(&core, &mut session, &mut txn, "s.q"), Ok(7));
    assert_eq!(
        int_of(tx(&core, &mut session, &mut txn, "SELECT lastval()")),
        Ok(7)
    );
    assert_eq!(
        int_of(tx(
            &core,
            &mut session,
            &mut txn,
            "SELECT setval('s.q', 50)"
        )),
        Ok(50)
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(next_auto(&core, "alice", "s.q"), Ok(51));
}

/// 同じ Tx で作って消すと何も残らず、DROP の COMMIT で採番位置が捨てられ再作成は START から始まる。
#[test]
fn create_then_drop_leaves_nothing_and_recreate_restarts() {
    let (core, _g) = world("sql4021-roundtrip");
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(&core, &mut session, &mut txn, "CREATE SEQUENCE s.q");
    tx_ok(&core, &mut session, &mut txn, "DROP SEQUENCE s.q");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(next_auto(&core, "alice", "s.q"), Err("42P01".to_string()));

    auto_ok(&core, "CREATE SEQUENCE s.q START 5");
    assert_eq!(next_auto(&core, "alice", "s.q"), Ok(5));
    assert_eq!(next_auto(&core, "alice", "s.q"), Ok(6));
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(&core, &mut session, &mut txn, "DROP SEQUENCE s.q RESTRICT");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    auto_ok(&core, "CREATE SEQUENCE s.q START 5");
    assert_eq!(next_auto(&core, "alice", "s.q"), Ok(5));
}

/// 失敗の SQLSTATE が autocommit と一致する（`IF [NOT] EXISTS`・`CASCADE`・複数名は構文の段で全経路 `0A000`）。
#[test]
// intentional: docs/design/sequence-namespace-and-ledger.md
fn rejections_match_autocommit() {
    let forms = [
        "CREATE SEQUENCE IF NOT EXISTS s.q",
        "CREATE SEQUENCE s.q",
        "CREATE SEQUENCE nosuch.q",
        "DROP SEQUENCE IF EXISTS s.q",
        "DROP SEQUENCE s.q CASCADE",
        "DROP SEQUENCE s.q, s.q2",
        "DROP SEQUENCE s.nosuch",
        "DROP SEQUENCE nosuch.q",
        "DROP SEQUENCE s.t",
    ];
    let setup = |label: &str| {
        let (core, g) = world(label);
        auto_ok(&core, "CREATE SEQUENCE s.q");
        auto_ok(&core, "CREATE SEQUENCE s.q2");
        auto_ok(&core, "CREATE TABLE s.t (id BIGINT PRIMARY KEY)");
        (core, g)
    };
    for sql in forms {
        let (base, _g1) = setup("sql4021-rej-base");
        let expected = shown(&auto_as(&base, "alice", sql));
        let (core, _g2) = setup("sql4021-rej-txn");
        let (mut session, mut txn) = begin_session(&core, None);
        let got = shown(&tx(&core, &mut session, &mut txn, sql));
        assert_eq!(got.split(':').next(), expected.split(':').next(), "{sql}");
        if got != "ok" {
            assert_eq!(txn.status(), TransactionStatus::Failed, "{sql}");
        }
        let _ = tx(&core, &mut session, &mut txn, "ROLLBACK");
    }
}

/// 列の DEFAULT が使う SEQUENCE の DROP は `2BP01` で、Tx は Failed。
#[test]
fn dependent_sequence_drop_is_2bp01() {
    let (core, _g) = world("sql4021-owned");
    auto_ok(&core, "CREATE SEQUENCE s.q");
    auto_ok(&core, "CREATE TABLE s.t (id BIGINT DEFAULT nextval('s.q'))");
    let (mut session, mut txn) = begin_session(&core, None);
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, "DROP SEQUENCE s.q"),
        "2BP01"
    );
    assert_eq!(txn.status(), TransactionStatus::Failed);
}

/// DROP の後は Tx 制御と `SET`/`SHOW` 以外を `0A000` で閉じる。消した後の未修飾 `q` が `public.q` へ取り違えられない。
#[test]
// tracked: #3533
fn statements_after_drop_are_closed_and_never_resolve_to_public() {
    let (core, _g) = world("sql4021-closed");
    auto_ok(&core, "CREATE SEQUENCE q");
    auto_ok(&core, "CREATE SEQUENCE s.q");
    assert_eq!(next_auto(&core, "alice", "q"), Ok(1));
    let (mut session, mut txn) = begin_session(&core, Some("s, public"));
    tx_ok(&core, &mut session, &mut txn, "DROP SEQUENCE q");
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, &draw_insert("q").1),
        "0A000"
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(next_auto(&core, "alice", "s.q"), Ok(1));
    assert_eq!(next_auto(&core, "alice", "q"), Ok(2));
    let (mut session, mut txn) = begin_session(&core, Some("s, public"));
    tx_ok(&core, &mut session, &mut txn, "DROP SEQUENCE q");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(next_auto(&core, "alice", "s.q"), Err("42P01".to_string()));
    assert_eq!(next_auto(&core, "alice", "q"), Ok(3));
}

/// 取り違え防止: `public.q` を進めた後、`search_path = s, public` の Tx で `s.q` を作り、未修飾 `nextval('q')` を流す。
/// 簡易クエリは `s.q` に当たり、拡張クエリは閉じる。どちらでも `public.q` は進まない。
#[test]
// intentional: docs/design/explicit-transaction.md
fn unqualified_nextval_never_advances_public_sequence() {
    for extended in [false, true] {
        for end in ["COMMIT", "ROLLBACK"] {
            let (core, _g) = world("sql4021-swap");
            auto_ok(&core, "CREATE SEQUENCE q START 100");
            assert_eq!(next_auto(&core, "alice", "q"), Ok(100));
            let (mut session, mut txn) = begin_session(&core, Some("s, public"));
            tx_ok(&core, &mut session, &mut txn, "CREATE SEQUENCE q START 1");
            if extended {
                let r = ext(&core, "alice", &mut session, &mut txn, &draw_insert("q").1);
                assert_eq!(r.as_ref().err().map(|e| e.wire_code()), Some("0A000"));
                tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
            } else {
                assert_eq!(next_tx(&core, &mut session, &mut txn, "q"), Ok(1));
                tx_ok(&core, &mut session, &mut txn, end);
            }
            assert_eq!(
                next_auto(&core, "alice", "q"),
                Ok(101),
                "extended={extended} end={end}"
            );
        }
    }
}

/// ROLLBACK・SAVEPOINT への `ROLLBACK TO` で CREATE は消え、DROP は採番位置ごと戻る。
#[test]
fn rollback_and_savepoint_restore_sequence_state() {
    let (core, _g) = world("sql4021-state");
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT a");
    tx_ok(&core, &mut session, &mut txn, "CREATE SEQUENCE s.q");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO a");
    assert_eq!(
        next_tx(&core, &mut session, &mut txn, "s.q"),
        Err("42P01".to_string())
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO a");
    tx_ok(&core, &mut session, &mut txn, "CREATE SEQUENCE s.q");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(next_auto(&core, "alice", "s.q"), Err("42P01".to_string()));

    auto_ok(&core, "CREATE SEQUENCE s.q");
    assert_eq!(next_auto(&core, "alice", "s.q"), Ok(1));
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT b");
    tx_ok(&core, &mut session, &mut txn, "DROP SEQUENCE s.q");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO b");
    assert_eq!(next_tx(&core, &mut session, &mut txn, "s.q"), Ok(2));
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(next_auto(&core, "alice", "s.q"), Ok(3));
}

/// 同じ Tx の `CREATE SCHEMA` 直後の `CREATE SEQUENCE` は受理を広げず `0A000`。
#[test]
// intentional: docs/design/explicit-transaction.md
fn create_sequence_right_after_create_schema_stays_closed() {
    let (core, _g) = world("sql4021-after-create-schema");
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(&core, &mut session, &mut txn, "CREATE SCHEMA n");
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, "CREATE SEQUENCE n.q"),
        "0A000"
    );
}

/// BEGIN の後に別セッションが確定した `DROP SCHEMA` の後は、autocommit と同じ SQLSTATE。
#[test]
fn dropped_schema_is_not_reachable() {
    for sql in ["CREATE SEQUENCE s.q2", "DROP SEQUENCE s.q"] {
        let (core, _g) = world("sql4021-concurrent");
        auto_ok(&core, "CREATE SEQUENCE s.q");
        let (mut session, mut txn) = begin_session(&core, None);
        auto_ok(&core, "DROP SCHEMA s CASCADE");
        let got = shown(&tx(&core, &mut session, &mut txn, sql));
        let expected = shown(&auto_as(&core, "alice", sql));
        assert_eq!(got.split(':').next(), expected.split(':').next(), "{sql}");
    }
}

/// 3 テナントの越境: 他テナントの同名 SCHEMA・SEQUENCE の有無で alice の応答が変わらず、bob・carol の採番は動かない。
#[test]
fn three_tenants_do_not_see_each_other() {
    let (core, _g) = new_core("sql4021-tenants");
    for t in ["alice", "bob", "carol"] {
        auto_ok_as(&core, t, "CREATE SCHEMA s");
    }
    auto_ok_as(&core, "bob", "CREATE SEQUENCE s.q START 1000");
    auto_ok_as(&core, "carol", "CREATE SEQUENCE s.q START 2000");
    assert_eq!(next_auto(&core, "bob", "s.q"), Ok(1000));
    assert_eq!(next_auto(&core, "carol", "s.q"), Ok(2000));
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(&core, &mut session, &mut txn, "CREATE SEQUENCE s.q");
    assert_eq!(next_tx(&core, &mut session, &mut txn, "s.q"), Ok(1));
    tx_ok(&core, &mut session, &mut txn, "DROP SEQUENCE s.q");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(&core, &mut session, &mut txn, "CREATE SEQUENCE s.q");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(next_auto(&core, "alice", "s.q"), Ok(1));
    assert_eq!(next_auto(&core, "bob", "s.q"), Ok(1001));
    assert_eq!(next_auto(&core, "carol", "s.q"), Ok(2001));

    // 他テナントだけが持つ SEQUENCE・SCHEMA を指す応答は、誰も持たない世界と同じ。
    auto_ok_as(&core, "bob", "CREATE SCHEMA only_bob");
    auto_ok_as(&core, "bob", "CREATE SEQUENCE only_bob.q");
    auto_ok_as(&core, "bob", "CREATE SEQUENCE s.w");
    let (w2, _g2) = new_core("sql4021-tenants-empty");
    auto_ok_as(&w2, "alice", "CREATE SCHEMA s");
    for sql in [
        "DROP SEQUENCE s.w",
        "CREATE SEQUENCE only_bob.q",
        "DROP SEQUENCE only_bob.q",
    ] {
        let observe = |c: &EngineCore| {
            let (mut session, mut txn) = begin_session(c, None);
            let r = shown(&tx(c, &mut session, &mut txn, sql));
            let _ = tx(c, &mut session, &mut txn, "ROLLBACK");
            r
        };
        let (a, b) = (observe(&core), observe(&w2));
        assert_eq!(a.split(':').next(), b.split(':').next(), "{sql}");
        assert!(!a.contains('#'), "{sql}: {a}");
    }
}

/// 中断: `DROP SEQUENCE` の確認点を 1 回ずつ前倒しで発火させても `57014` で、`ROLLBACK TO` の後に採番位置が戻る。
/// 全回数ぶん通せば完了する。期限切れ・`CREATE` の中断も部分適用を残さない。
#[test]
fn interrupt_leaves_no_partial_effect() {
    let (core, _g) = world("sql4021-cancel");
    auto_ok(&core, "CREATE SEQUENCE s.q");
    assert_eq!(next_auto(&core, "alice", "s.q"), Ok(1));
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT sp");
    let total = {
        let _g = install_fire_after_checks_counting_immediate(u32::MAX);
        tx_ok(&core, &mut session, &mut txn, "DROP SEQUENCE s.q");
        checks_seen()
    };
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO sp");
    // 本体の確認点の回数は実装に依存するため、あれば全位置を掃引する。
    for n in 0..total {
        let r = {
            let _g = install_fire_after_checks_counting_immediate(n);
            tx(&core, &mut session, &mut txn, "DROP SEQUENCE s.q")
        };
        assert_eq!(
            r.as_ref().err().map(|e| e.wire_code()),
            Some("57014"),
            "n={n}"
        );
        assert_eq!(txn.status(), TransactionStatus::Failed, "n={n}");
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO sp");
        assert_eq!(
            int_of(tx(&core, &mut session, &mut txn, "SELECT setval('s.q', 1)")),
            Ok(1),
            "n={n}"
        );
    }
    if total >= 1 {
        let _g = install_fire_after_checks_counting_immediate(total);
        tx_ok(&core, &mut session, &mut txn, "DROP SEQUENCE s.q");
    }
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(next_auto(&core, "alice", "s.q"), Ok(2));

    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT sp");
    let r = {
        let _g = DeadlineScope::install(StatementDeadline::at(Instant::now()));
        tx(&core, &mut session, &mut txn, "DROP SEQUENCE s.q")
    };
    assert_eq!(r.as_ref().err().map(|e| e.wire_code()), Some("57014"));
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO sp");
    // `CREATE` の確認点の回数は固定しない。中断しても通っても、巻き戻せば定義は残らない。
    for n in 0..3 {
        let r = {
            let _g = install_fire_after_checks_counting_immediate(n);
            tx(&core, &mut session, &mut txn, "CREATE SEQUENCE s.z")
        };
        if let Err(e) = &r {
            assert_eq!(e.wire_code(), "57014", "n={n}");
        }
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO sp");
        assert_eq!(
            next_tx(&core, &mut session, &mut txn, "s.z"),
            Err("42P01".to_string()),
            "n={n}"
        );
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO sp");
    }
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(next_auto(&core, "alice", "s.z"), Err("42P01".to_string()));
}
