//! Tx 内の SCHEMA 配下の `DROP TYPE`（ENUM。SQL-80・TABLE-27 のポインタ）の結合テスト。
//! 設計記録: `docs/design/explicit-transaction.md`「#4023 の実装記録」。
//!
//! 基準（オラクル）は同じ DDL を autocommit で先に確定させた世界の結果と SQLSTATE。受理した形・依存列の拒否・
//! 状態（COMMIT・ROLLBACK・SAVEPOINT）・後続文の取り違え防止・3 テナントの越境・残した拒否を固定する。

use engine::core::EngineCore;

use crate::sql3746_common::*;

fn world(label: &str) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = new_core(label);
    auto_ok(&core, "CREATE SCHEMA s");
    auto_ok(&core, "CREATE TYPE s.mood AS ENUM ('a', 'b')");
    (core, g)
}

/// 型 `s.mood` が残っているか（依存のない表を作れるかで見る。作れた表は消す）。
fn type_present(core: &EngineCore) -> bool {
    let ok = auto_as(
        core,
        "alice",
        "CREATE TABLE s.probe (id BIGINT PRIMARY KEY, m s.mood)",
    )
    .is_ok();
    if ok {
        auto_ok(core, "DROP TABLE s.probe");
    }
    ok
}

/// 受理した形は autocommit の基準と同じ応答になり、COMMIT 後に型が消える（確定済みの型も同じ Tx で作った型も）。
#[test]
fn accepted_forms_match_autocommit() {
    let forms: [(&str, &str, Option<&str>); 4] = [
        ("DROP TYPE s.mood", "DROP TYPE s.mood", None),
        (
            "DROP TYPE IF EXISTS s.mood",
            "DROP TYPE IF EXISTS s.mood",
            None,
        ),
        (
            "DROP TYPE IF EXISTS s.nosuch",
            "DROP TYPE IF EXISTS s.nosuch",
            None,
        ),
        ("DROP TYPE mood", "DROP TYPE s.mood", Some("s, public")),
    ];
    for (sql, oracle_sql, path) in forms {
        for same_tx in [false, true] {
            let (base, _g1) = world("sql4023-accept-base");
            let (core, _g2) = world("sql4023-accept-txn");
            let oracle = shown(&auto_as(&base, "alice", oracle_sql));
            if same_tx {
                auto_ok(&core, "DROP TYPE s.mood");
            }
            let (mut session, mut txn) = begin_session(&core, path);
            if same_tx {
                tx_ok(
                    &core,
                    &mut session,
                    &mut txn,
                    "CREATE TYPE s.mood AS ENUM ('a', 'b')",
                );
            }
            let r = shown(&tx(&core, &mut session, &mut txn, sql));
            assert_eq!(r, oracle, "{sql} same_tx={same_tx}");
            tx_ok(&core, &mut session, &mut txn, "COMMIT");
            assert_eq!(
                type_present(&core),
                type_present(&base),
                "{sql} same_tx={same_tx}"
            );
        }
    }
}

/// 依存列があれば autocommit と同じ `2BP01`。`ROLLBACK TO` で戻せる。同じ Tx で作った表の列も依存に数える。
#[test]
fn dependent_column_is_2bp01_like_autocommit() {
    let (base, _g1) = world("sql4023-dep-base");
    auto_ok(&base, "CREATE TABLE s.t (id BIGINT PRIMARY KEY, m s.mood)");
    let oracle = shown(&auto_as(&base, "alice", "DROP TYPE s.mood"));
    assert!(oracle.starts_with("2BP01"), "{oracle}");

    let (core, _g2) = world("sql4023-dep-txn");
    auto_ok(&core, "CREATE TABLE s.t (id BIGINT PRIMARY KEY, m s.mood)");
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT a");
    let r = shown(&tx(&core, &mut session, &mut txn, "DROP TYPE s.mood"));
    assert_eq!(r, oracle);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO a");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    auto_ok(&core, "DROP TABLE s.t");
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(&core, &mut session, &mut txn, "DROP TYPE s.mood");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert!(!type_present(&core));

    let (core, _g3) = world("sql4023-dep-same-tx");
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE s.t2 (id BIGINT PRIMARY KEY, m s.mood)",
    );
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, "DROP TYPE s.mood"),
        "2BP01"
    );
}

/// COMMIT・ROLLBACK・SAVEPOINT の前後の状態（Tx の中と終端後の autocommit の両方）。
#[test]
fn commit_rollback_and_savepoints_around_the_drop() {
    let (core, _g) = world("sql4023-states");
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(&core, &mut session, &mut txn, "DROP TYPE s.mood");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert!(type_present(&core));

    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT a");
    tx_ok(&core, &mut session, &mut txn, "DROP TYPE s.mood");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO a");
    tx_ok(&core, &mut session, &mut txn, "DROP TYPE s.mood");
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT b");
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, "DROP TYPE s.mood"),
        "42704"
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO b");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert!(!type_present(&core));
    auto_ok(&core, "CREATE TYPE s.mood AS ENUM ('z')");
}

/// 削除の後の後続文は基準の世界と同じ応答になる（確定済みカタログの古い定義も、食い違う `public` の型も引かない）。
#[test]
fn follow_ups_match_the_committed_oracle() {
    let follow_ups = [
        "CREATE TABLE x (id BIGINT PRIMARY KEY, c mood)",
        "DROP TYPE mood",
        "SELECT 'a'::mood",
        "SELECT CAST('a' AS mood)",
    ];
    for path in ["s, public", "public, s"] {
        for q in follow_ups {
            let (base, _g1) = world("sql4023-fu-base");
            auto_ok(&base, "CREATE TYPE public.mood AS ENUM ('p')");
            auto_ok(&base, "DROP TYPE s.mood");
            let (mut bs, mut bt) = begin_session(&base, Some(path));
            let oracle = shown(&tx(&base, &mut bs, &mut bt, q));

            let (core, _g2) = world("sql4023-fu-txn");
            auto_ok(&core, "CREATE TYPE public.mood AS ENUM ('p')");
            let (mut session, mut txn) = begin_session(&core, Some(path));
            tx_ok(&core, &mut session, &mut txn, "DROP TYPE s.mood");
            let r = shown(&tx(&core, &mut session, &mut txn, q));
            assert_eq!(r, oracle, "path={path} q={q}");
        }
    }
}

/// BEGIN の後に別セッションが確定した `DROP SCHEMA` の後の応答は autocommit と同じ。
#[test]
fn schema_dropped_by_another_session_matches_autocommit() {
    for sql in ["DROP TYPE s.mood", "DROP TYPE IF EXISTS s.mood"] {
        let (base, _g1) = world("sql4023-race-base");
        auto_ok(&base, "DROP SCHEMA s CASCADE");
        let oracle = shown(&auto_as(&base, "alice", sql));
        let (core, _g2) = world("sql4023-race-txn");
        let (mut session, mut txn) = begin_session(&core, None);
        auto_ok(&core, "DROP SCHEMA s CASCADE");
        let r = shown(&tx(&core, &mut session, &mut txn, sql));
        assert_eq!(
            r.split(':').next(),
            oracle.split(':').next(),
            "{sql}: {r} / {oracle}"
        );
    }
}

/// 3 テナント: 他テナントの同名の SCHEMA・型の有無が alice の結果に現れず、alice の DROP は他を消さない。
#[test]
fn three_tenants_do_not_cross() {
    let (core, _g) = new_core("sql4023-tenants");
    for t in ["alice", "bob", "carol"] {
        auto_ok_as(&core, t, "CREATE SCHEMA s");
    }
    auto_ok_as(&core, "alice", "CREATE TYPE s.mood AS ENUM ('a')");
    auto_ok_as(&core, "bob", "CREATE TYPE s.mood AS ENUM ('b')");
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(&core, &mut session, &mut txn, "DROP TYPE s.mood");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert!(auto_as(&core, "bob", "DROP TYPE s.mood").is_ok());
    // carol は型を持たず、alice の削除後も同じ応答（42704）。
    assert_eq!(
        auto_as(&core, "carol", "DROP TYPE s.mood")
            .expect_err("none")
            .wire_code(),
        "42704"
    );
    assert_eq!(
        auto_as(&core, "alice", "DROP TYPE s.mood")
            .expect_err("none")
            .wire_code(),
        "42704"
    );
    // 他テナントだけにある SCHEMA と存在しない SCHEMA は見分けられない。
    auto_ok_as(&core, "bob", "CREATE SCHEMA only_bob");
    let observe = |schema: &str| {
        let (mut s, mut t) = begin_session(&core, None);
        let r = shown(&tx(&core, &mut s, &mut t, &format!("DROP TYPE {schema}.m")));
        assert!(!r.contains('#'), "{r}");
        r.replace(schema, "X")
    };
    assert_eq!(observe("only_bob"), observe("nosuch"));
}

/// 残す拒否: 同じ Tx の `CREATE SCHEMA` の後は固定文言の `0A000`。
// intentional: docs/design/explicit-transaction.md
#[test]
fn drop_type_after_create_schema_in_the_txn_stays_rejected() {
    let (core, _g) = world("sql4023-keep-a");
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(&core, &mut session, &mut txn, "CREATE SCHEMA s2");
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, "DROP TYPE s.mood"),
        "0A000"
    );
}

/// 残す拒否: SCHEMA 配下の `DROP TABLE` の後は固定文言の `0A000`。
// tracked: #3693
#[test]
fn drop_type_after_dropping_a_schema_table_stays_rejected() {
    let (core, _g) = world("sql4023-keep-b");
    auto_ok(&core, "CREATE TABLE s.t (id BIGINT PRIMARY KEY)");
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(&core, &mut session, &mut txn, "DROP TABLE s.t");
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, "DROP TYPE s.mood"),
        "0A000"
    );
}
