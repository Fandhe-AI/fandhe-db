//! 明示トランザクション内の SCHEMA 配下の `DROP TABLE`（SQL-80・TABLE-27 のポインタ、Issue #3746。設計記録:
//! `docs/design/explicit-transaction.md`「#3746 の実装記録」）の境界テスト（3 テナントの越境・他セッションからの不可視・
//! 束縛ロールの 4 主体・文言の一致・中断）。基準は autocommit の同じ文。

use engine::sql::mode::SessionState;

use crate::sql3746_common::*;

/// alice・bob・carol がそれぞれ SCHEMA `s` と同名の表 `t` を持つ世界。行は alice=[1,2]、bob=[11]、carol=[21]。
fn three_tenants(core: &engine::core::EngineCore) {
    for (tenant, id) in [("alice", 1), ("bob", 11), ("carol", 21)] {
        auto_ok_as(core, tenant, "CREATE SCHEMA s");
        auto_ok_as(core, tenant, CREATE_ST);
        auto_ok_as(
            core,
            tenant,
            &format!("INSERT INTO s.t (id, body) VALUES ({id}, 'x')"),
        );
    }
    auto_ok_as(core, "alice", "INSERT INTO s.t (id, body) VALUES (2, 'y')");
}

/// alice の DROP は bob・carol の同名の SCHEMA・表に触れない（COMMIT の後も）。
#[test]
fn drop_never_touches_other_tenants() {
    let (core, _g) = new_core("sql3746-tenants");
    three_tenants(&core);
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(&core, &mut session, &mut txn, "DROP TABLE s.t");
    // 未コミットの変更は同じテナントの別セッション・別テナントから見えない。
    assert_eq!(ids_of(&core, "alice", "s.t"), Ok(vec![1, 2]));
    assert_eq!(ids_of(&core, "bob", "s.t"), Ok(vec![11]));
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(ids_of(&core, "alice", "s.t"), Err("42P01".to_string()));
    assert_eq!(ids_of(&core, "bob", "s.t"), Ok(vec![11]));
    assert_eq!(ids_of(&core, "carol", "s.t"), Ok(vec![21]));
}

/// 自分が持たない SCHEMA・表を指す DROP の応答は、他テナントが同名を持つかどうかで変わらない（存在オラクルにならない）。
#[test]
fn response_does_not_depend_on_other_tenants_objects() {
    let forms = [
        "DROP TABLE s.t",
        "DROP TABLE IF EXISTS s.t",
        "DROP TABLE s.t, s.u",
        "DROP TABLE nosuch.t",
    ];
    for sql in forms {
        // 世界 1: alice は何も持たず、bob・carol が s.t を持つ。世界 2: 誰も持たない。
        let (w1, _g1) = new_core("sql3746-oracle-1");
        for tenant in ["bob", "carol"] {
            auto_ok_as(&w1, tenant, "CREATE SCHEMA s");
            auto_ok_as(&w1, tenant, CREATE_ST);
        }
        let (w2, _g2) = new_core("sql3746-oracle-2");
        let observe = |core: &engine::core::EngineCore| {
            let (mut session, mut txn) = begin_session(core, None);
            let r = shown(&tx(core, &mut session, &mut txn, sql));
            let _ = tx(core, &mut session, &mut txn, "ROLLBACK");
            let a = shown(&auto_as(core, "alice", sql));
            (r, a)
        };
        let (r1, a1) = observe(&w1);
        let (r2, a2) = observe(&w2);
        assert_eq!(r1, r2, "{sql}: tx");
        assert_eq!(a1, a2, "{sql}: autocommit");
        // Tx の応答は autocommit と同じ SQLSTATE（`IF EXISTS` は両方成功）。
        assert_eq!(
            r1.split(':').next(),
            a1.split(':').next(),
            "{sql}: tx vs autocommit"
        );
    }
    // bob が同名の SCHEMA・表を持っても、alice の `IF EXISTS` は不在と同じ skip。
    let (core, _g) = new_core("sql3746-oracle-3");
    auto_ok_as(&core, "bob", "CREATE SCHEMA s");
    auto_ok_as(&core, "bob", CREATE_ST);
    let (mut session, mut txn) = begin_session(&core, None);
    assert_eq!(
        shown(&tx(
            &core,
            &mut session,
            &mut txn,
            "DROP TABLE IF EXISTS s.t"
        )),
        shown(&auto_as(&core, "carol", "DROP TABLE IF EXISTS s.t")),
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(ids_of(&core, "bob", "s.t"), Ok(vec![]));
}

/// BEGIN の後に別セッションが確定した `DROP SCHEMA` の後の DROP は通らない（writer 取得後の再判定）。
#[test]
fn schema_dropped_by_another_session_after_begin_is_not_reachable() {
    let (core, _g) = new_core("sql3746-concurrent");
    auto_ok(&core, "CREATE SCHEMA s");
    auto_ok(&core, CREATE_ST);
    let (mut session, mut txn) = begin_session(&core, None);
    // BEGIN 後の最初の書き込み前に別セッションで確定する（writer 未取得の間）。
    auto_ok(&core, "DROP SCHEMA s CASCADE");
    let r = tx(&core, &mut session, &mut txn, "DROP TABLE s.t");
    assert_eq!(
        r.expect_err("schema gone").wire_code(),
        auto_as(&core, "alice", "DROP TABLE s.t")
            .expect_err("autocommit")
            .wire_code()
    );
}

/// 束縛ロールの 4 主体。所有者相当（ID 1・運用者権限）・運用者権限つきの別ロール（所有者相当として ACL を引かない）・
/// DDL 権限なしで SCHEMA の USAGE あり・DDL 権限なし。SQLSTATE は autocommit と一致し、権限の無い主体へ対象の有無を
/// 返さない（存在する表と無い表で同じ拒否）。DDL 権限のある主体は所有者相当のため、同じ Tx の `REVOKE` の後の `42501` は
/// SQL 経由では観測できず、`core/txn_ddl/schema_recheck_tests.rs` の単体テストが固定する。
#[test]
fn bound_role_principals_match_autocommit() {
    #[derive(Clone, Copy, Debug)]
    enum Who {
        Owner,
        NoDdlWithUsage,
        DdlRole2,
        NoDdl,
    }
    fn principal(who: Who) -> SessionState {
        let mut s = SessionState::default();
        assert!(s.bind_resolution_tenant("alice"));
        match who {
            Who::Owner => {
                s.bind_role_ids(1, 1);
                s.allow_ddl();
            }
            Who::DdlRole2 => {
                s.bind_role_ids(2, 2);
                s.allow_ddl();
            }
            Who::NoDdlWithUsage | Who::NoDdl => s.bind_role_ids(2, 2),
        }
        s
    }
    let world = |who: Who| {
        let (core, g) = new_core("sql3746-roles");
        let mut op = ddl_session();
        for q in [
            "CREATE ROLE ra",
            "CREATE ROLE rb",
            "CREATE SCHEMA s",
            CREATE_ST,
        ] {
            core.execute_sql_in_session(&ctx("alice"), &mut op, q)
                .unwrap_or_else(|e| panic!("{q}: {e:?}"));
        }
        if matches!(who, Who::NoDdlWithUsage) {
            let mut owner = principal(Who::Owner);
            core.execute_sql_in_session(&ctx("alice"), &mut owner, "GRANT USAGE ON SCHEMA s TO rb")
                .expect("grant usage");
        }
        (core, g)
    };
    for who in [Who::Owner, Who::NoDdlWithUsage, Who::DdlRole2, Who::NoDdl] {
        for sql in [
            "DROP TABLE s.t",
            "DROP TABLE s.nosuch",
            "DROP TABLE IF EXISTS s.t",
        ] {
            let (base, _g1) = world(who);
            let r_base =
                shown(&base.execute_sql_in_session(&ctx("alice"), &mut principal(who), sql));
            let (core, _g2) = world(who);
            let mut s = principal(who);
            let mut txn = core.new_session_transaction();
            tx_ok(&core, &mut s, &mut txn, "BEGIN");
            let r_tx = shown(&tx(&core, &mut s, &mut txn, sql));
            assert_eq!(r_tx, r_base, "{who:?}: {sql}");
        }
        // 権限の無い主体へ対象の有無を返さない: 存在する表と無い表で同じ応答。
        if matches!(who, Who::NoDdlWithUsage | Who::NoDdl) {
            let (core, _g) = world(who);
            let mut s = principal(who);
            let mut txn = core.new_session_transaction();
            tx_ok(&core, &mut s, &mut txn, "BEGIN");
            let present = shown(&tx(&core, &mut s, &mut txn, "DROP TABLE s.t"));
            tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
            let mut txn = core.new_session_transaction();
            tx_ok(&core, &mut s, &mut txn, "BEGIN");
            let absent = shown(&tx(&core, &mut s, &mut txn, "DROP TABLE s.nosuch"));
            assert_eq!(present, absent, "{who:?}");
            assert!(present.starts_with("42501"), "{who:?}: {present}");
        }
    }
}

/// 後続文の拒否の文言は、対象が有る場合と無い場合で一致する（名前・存在・件数を含まない）。
#[test]
fn closed_statement_message_is_identical_for_present_and_absent_targets() {
    let (core, _g) = new_core("sql3746-msg");
    auto_ok(&core, "CREATE SCHEMA s");
    auto_ok(&core, CREATE_ST);
    auto_ok(&core, "CREATE TABLE public.t (id BIGINT PRIMARY KEY)");
    let observe = |sql: &str| {
        let (mut session, mut txn) = begin_session(&core, Some("s, public"));
        tx_ok(&core, &mut session, &mut txn, "DROP TABLE t");
        let m = tx(&core, &mut session, &mut txn, sql)
            .expect_err("closed")
            .to_string();
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
        m
    };
    // 名前の解決の段で決まる拒否（不在の表の `42P01`）は autocommit と同じで、閉じたゲートの文言とは別。ここでは、閉じた
    // ゲートに届く文（対象が有る表・public の表・名前を持たない文）の文言が同一であることを固定する。
    let present = observe("SELECT id FROM t");
    let absent = observe("SELECT 1");
    assert_eq!(present, observe("DELETE FROM public.t"));
    assert_eq!(present, absent);
    assert!(
        !present.contains('#') && !present.contains("public"),
        "{present}"
    );
}
