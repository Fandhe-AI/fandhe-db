//! 明示・暗黙トランザクション内の SCHEMA 配下の `CREATE VIEW`・`DROP VIEW`（SQL-80・TABLE-27 のポインタ、Issue #4020。
//! 設計記録: `docs/design/explicit-transaction.md`「#4020 の実装記録」）の結合テスト。
//!
//! 基準（オラクル）は「同じ DDL を autocommit で先に確定させた世界」の結果と SQLSTATE。受理した形・残した拒否・
//! 状態（COMMIT・ROLLBACK・SAVEPOINT）・再判定・3 テナントの越境を、相対（基準との一致）と絶対（値・SQLSTATE）で固定する。

use engine::core::EngineCore;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::SqlOutcome;

use crate::sql3746_common::*;

fn world(label: &str) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = new_core(label);
    auto_ok(&core, "CREATE SCHEMA s");
    auto_ok(&core, CREATE_ST);
    auto_ok(&core, "INSERT INTO s.t (id, body) VALUES (1, 'x')");
    auto_ok(&core, "INSERT INTO s.t (id, body) VALUES (2, 'y')");
    (core, g)
}

fn shown_v(r: &Result<SqlOutcome, SqlSurfaceError>) -> String {
    match r {
        Ok(SqlOutcome::DropView(o)) => format!("ok DROP VIEW skipped={}", o.skipped()),
        other => shown(other),
    }
}

/// 受理した形（修飾名・`search_path` の未修飾名・列別名・CHECK OPTION）は COMMIT 後に autocommit の基準と同じ結果になる。
#[test]
fn accepted_create_view_forms_match_autocommit() {
    let forms: [(&str, Option<&str>); 5] = [
        ("CREATE VIEW s.v AS SELECT id, body FROM s.t", None),
        ("CREATE VIEW v AS SELECT id, body FROM t", Some("s")),
        (
            "CREATE VIEW s.v (id, body) AS SELECT id, body FROM s.t",
            None,
        ),
        (
            "CREATE VIEW s.v AS SELECT id, body FROM s.t WHERE id > 0 WITH CHECK OPTION",
            None,
        ),
        (
            "CREATE VIEW s.v AS SELECT id, body FROM s.t WHERE id > 0 WITH LOCAL CHECK OPTION",
            None,
        ),
    ];
    for (sql, path) in forms {
        let (base, _g1) = world("sql4020-accept-base");
        let (core, _g2) = world("sql4020-accept-txn");
        // 基準は同じ意味の修飾名の文を autocommit で確定させた世界。
        let qualified = sql
            .replace("VIEW v ", "VIEW s.v ")
            .replace("FROM t", "FROM s.t");
        auto_ok(&base, &qualified);
        let (mut session, mut txn) = begin_session(&core, path);
        let r = tx(&core, &mut session, &mut txn, sql);
        assert!(r.is_ok(), "{sql}: {}", shown(&r));
        tx_ok(&core, &mut session, &mut txn, "COMMIT");
        let a = auto_as(&core, "alice", "SELECT id FROM s.v LIMIT 100");
        let b = auto_as(&base, "alice", "SELECT id FROM s.v LIMIT 100");
        assert_eq!(shown(&a), "ok", "{sql}");
        assert_eq!(shown(&a), shown(&b), "{sql}");
        assert_eq!(ids_of(&core, "alice", "s.v"), Ok(vec![1, 2]), "{sql}");
        // 同名の再作成は autocommit と同じ `42P07`。
        assert_eq!(
            auto_as(&core, "alice", &qualified)
                .expect_err("dup")
                .wire_code(),
            "42P07"
        );
    }
}

/// 同じ Tx で作ったビューを同じ Tx で消す往復が成立し、COMMIT 後に何も残らない。
#[test]
fn create_then_drop_in_one_transaction_leaves_nothing() {
    let (core, _g) = world("sql4020-roundtrip");
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE VIEW s.v AS SELECT id FROM s.t",
    );
    tx_ok(&core, &mut session, &mut txn, "DROP VIEW s.v");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(ids_of(&core, "alice", "s.v"), Err("42P01".to_string()));
    assert_eq!(ids_of(&core, "alice", "s.t"), Ok(vec![1, 2]));
}

/// `DROP VIEW` の形（有・無・`IF EXISTS`・RESTRICT の依存・CASCADE・種別違い・不在の SCHEMA）の結果と SQLSTATE が
/// autocommit と一致する。
#[test]
fn drop_view_forms_match_autocommit() {
    let forms = [
        "DROP VIEW s.v",
        "DROP VIEW IF EXISTS s.v",
        "DROP VIEW s.nosuch",
        "DROP VIEW IF EXISTS s.nosuch",
        "DROP VIEW s.v RESTRICT",
        "DROP VIEW s.v CASCADE",
        "DROP VIEW s.t",
        "DROP VIEW nosuch.v",
        "DROP VIEW IF EXISTS nosuch.v",
    ];
    for sql in forms {
        let setup = |label: &str| {
            let (core, g) = world(label);
            auto_ok(&core, "CREATE VIEW s.v AS SELECT id, body FROM s.t");
            auto_ok(&core, "CREATE VIEW s.w AS SELECT id FROM s.v");
            (core, g)
        };
        let (base, _g1) = setup("sql4020-drop-base");
        let expected = shown_v(&auto_as(&base, "alice", sql));
        let (core, _g2) = setup("sql4020-drop-txn");
        let (mut session, mut txn) = begin_session(&core, None);
        let got = shown_v(&tx(&core, &mut session, &mut txn, sql));
        assert_eq!(got, expected, "{sql}");
        let _ = tx(&core, &mut session, &mut txn, "ROLLBACK");
    }
    // 依存ありの RESTRICT は `2BP01`（絶対値）。
    let (core, _g) = world("sql4020-drop-abs");
    auto_ok(&core, "CREATE VIEW s.v AS SELECT id FROM s.t");
    auto_ok(&core, "CREATE VIEW s.w AS SELECT id FROM s.v");
    let (mut session, mut txn) = begin_session(&core, None);
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, "DROP VIEW s.v"),
        "2BP01"
    );
}

/// CASCADE は依存ビューも同じ Tx で消し、COMMIT 後は両方消える。ROLLBACK では全部残る。
#[test]
fn cascade_drop_commits_and_rolls_back_atomically() {
    for end in ["COMMIT", "ROLLBACK"] {
        let (core, _g) = world("sql4020-cascade");
        auto_ok(&core, "CREATE VIEW s.v AS SELECT id FROM s.t");
        auto_ok(&core, "CREATE VIEW s.w AS SELECT id FROM s.v");
        let (mut session, mut txn) = begin_session(&core, None);
        tx_ok(&core, &mut session, &mut txn, "DROP VIEW s.v CASCADE");
        tx_ok(&core, &mut session, &mut txn, end);
        let (v, w) = (ids_of(&core, "alice", "s.v"), ids_of(&core, "alice", "s.w"));
        if end == "COMMIT" {
            assert_eq!((v, w), (Err("42P01".into()), Err("42P01".into())));
        } else {
            assert_eq!((v, w), (Ok(vec![1, 2]), Ok(vec![1, 2])));
        }
    }
}

/// SAVEPOINT への `ROLLBACK TO` は定義を部分的に残さない。
#[test]
fn savepoint_rollback_restores_view_state() {
    let (core, _g) = world("sql4020-savepoint");
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT a");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE VIEW s.v AS SELECT id FROM s.t",
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO a");
    // 作成は戻り、同名の再作成が通る。
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE VIEW s.v AS SELECT id FROM s.t",
    );
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT b");
    tx_ok(&core, &mut session, &mut txn, "DROP VIEW s.v");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO b");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(ids_of(&core, "alice", "s.v"), Ok(vec![1, 2]));
}

/// DROP の後は Tx 制御と `SET`/`SHOW` 以外を `0A000` で閉じる（`schema_relations_dropped`。受け皿 #3693）。
/// `search_path = s, public` で `s.v` を消した後の未修飾の `v` が `public.v` へ取り違えられない（閉じる）。
#[test]
// tracked: #3693
fn statements_after_drop_are_closed_and_never_resolve_to_public() {
    let (core, _g) = world("sql4020-closed");
    auto_ok(&core, "CREATE TABLE public.p (id BIGINT PRIMARY KEY)");
    auto_ok(&core, "CREATE VIEW public.v AS SELECT id FROM public.p");
    auto_ok(&core, "CREATE VIEW s.v AS SELECT id FROM s.t");
    let (mut session, mut txn) = begin_session(&core, Some("s, public"));
    tx_ok(&core, &mut session, &mut txn, "DROP VIEW v");
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, "SELECT id FROM v"),
        "0A000"
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    // 後ろの COMMIT 後は public.v が残り、s.v だけが消える。
    let (mut session, mut txn) = begin_session(&core, Some("s, public"));
    tx_ok(&core, &mut session, &mut txn, "DROP VIEW v");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(ids_of(&core, "alice", "s.v"), Err("42P01".to_string()));
    assert_eq!(ids_of(&core, "alice", "public.v"), Ok(vec![]));
}

/// 残す拒否: SCHEMA 配下の `CREATE OR REPLACE VIEW`（#3533）は固定文言の `0A000`、Tx は Failed、
/// ROLLBACK 後に何も残らない。
#[test]
// tracked: #3533
fn or_replace_in_schema_stays_closed() {
    let (core, _g) = world("sql4020-or-replace");
    let (mut session, mut txn) = begin_session(&core, None);
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "CREATE OR REPLACE VIEW s.v AS SELECT id FROM s.t"
        ),
        "0A000"
    );
    assert_eq!(tx_code(&core, &mut session, &mut txn, "SELECT 1"), "25P02");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(ids_of(&core, "alice", "s.v"), Err("42P01".to_string()));
}

/// 同じ Tx の `CREATE SCHEMA` 直後の `CREATE VIEW` は受理を広げず `0A000`（#3700）。
#[test]
// intentional: docs/design/explicit-transaction.md
fn create_view_right_after_create_schema_stays_closed() {
    let (core, _g) = world("sql4020-after-create-schema");
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(&core, &mut session, &mut txn, "CREATE SCHEMA n");
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "CREATE VIEW n.v AS SELECT id FROM s.t"
        ),
        "0A000"
    );
}

/// 再判定: BEGIN の後に別セッションが確定した `DROP SCHEMA` の後は、autocommit と同じ SQLSTATE で拒否する
/// （古い確定済みカタログで通さない）。同じ Tx の `DROP SCHEMA` の後も受理を広げない。
#[test]
fn dropped_schema_is_not_reachable() {
    for sql in [
        "CREATE VIEW s.v AS SELECT id FROM s.t",
        "DROP VIEW s.v",
        "DROP VIEW IF EXISTS s.v",
    ] {
        let (core, _g) = world("sql4020-concurrent");
        auto_ok(&core, "CREATE VIEW s.v AS SELECT id FROM s.t");
        let (mut session, mut txn) = begin_session(&core, None);
        auto_ok(&core, "DROP SCHEMA s CASCADE");
        let got = shown_v(&tx(&core, &mut session, &mut txn, sql));
        let expected = shown_v(&auto_as(&core, "alice", sql));
        assert_eq!(got.split(':').next(), expected.split(':').next(), "{sql}");
    }
    let (core, _g) = world("sql4020-same-tx");
    auto_ok(&core, "CREATE VIEW s.v AS SELECT id FROM s.t");
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(&core, &mut session, &mut txn, "DROP SCHEMA s CASCADE");
    let r = tx(&core, &mut session, &mut txn, "DROP VIEW s.v");
    assert!(r.is_err(), "{}", shown_v(&r));
}

/// 3 テナントの越境: 自テナントの CREATE/DROP が他テナントの定義を変えず、他テナントの有無で応答が変わらない。
#[test]
fn three_tenants_do_not_see_each_other() {
    let (core, _g) = new_core("sql4020-tenants");
    for (tenant, id) in [("alice", 1), ("bob", 11), ("carol", 21)] {
        auto_ok_as(&core, tenant, "CREATE SCHEMA s");
        auto_ok_as(&core, tenant, CREATE_ST);
        auto_ok_as(
            &core,
            tenant,
            &format!("INSERT INTO s.t (id, body) VALUES ({id}, 'x')"),
        );
    }
    auto_ok_as(&core, "bob", "CREATE VIEW s.v AS SELECT id FROM s.t");
    auto_ok_as(&core, "carol", "CREATE VIEW s.v AS SELECT id FROM s.t");
    // alice の作成は、bob・carol が同名のビューを持っていても成功する（`42P07` を返さない）。
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE VIEW s.v AS SELECT id FROM s.t",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(ids_of(&core, "alice", "s.v"), Ok(vec![1]));
    // alice の DROP は bob・carol のビューを消さない。
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(&core, &mut session, &mut txn, "DROP VIEW s.v");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(ids_of(&core, "alice", "s.v"), Err("42P01".to_string()));
    assert_eq!(ids_of(&core, "bob", "s.v"), Ok(vec![11]));
    assert_eq!(ids_of(&core, "carol", "s.v"), Ok(vec![21]));
    // 他テナントだけが持つビューを指す DROP の応答は、誰も持たない世界と同じ。
    let (w2, _g2) = new_core("sql4020-tenants-empty");
    auto_ok_as(&w2, "alice", "CREATE SCHEMA s");
    auto_ok_as(&core, "bob", "CREATE VIEW s.w AS SELECT id FROM s.t");
    for sql in ["DROP VIEW s.w", "DROP VIEW IF EXISTS s.w"] {
        let observe = |c: &EngineCore| {
            let (mut session, mut txn) = begin_session(c, None);
            let r = shown_v(&tx(c, &mut session, &mut txn, sql));
            let _ = tx(c, &mut session, &mut txn, "ROLLBACK");
            r
        };
        assert_eq!(observe(&core), observe(&w2), "{sql}");
    }
}
