//! DDL を積んだ Tx の `UPDATE`・`DELETE` について、別セッション・他テナントへの不可視、ROLLBACK の後に世代が
//! 再利用されても取り消した定義・行が漏れないこと、束縛ロール（主体 5 種 × 簡易／拡張 × UPDATE／DELETE）の結果を
//! 固定する結合テスト（Issue #3737。SQL-80・TABLE-45 のポインタ。設計記録: `docs/design/explicit-transaction.md` の
//! 「#3737 の実装記録」）。

use engine::core::EngineCore;
use engine::sql::mode::SessionState;
use engine::sql::transaction::TransactionStatus;

use crate::sql3737_common::{brief, probe_auto, probe_in_tx, rows_text, Ddl, PROBE_SET};
use crate::sql3737_txn_update_delete_triggers::{
    auto, ctx, ddl_session, ext, new_core, trigger, tx, tx_ok, PUBLIC_DDL, SETUP,
};

fn seeded(label: &str, extra: &[&str]) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = new_core(label);
    let mut s = ddl_session();
    for q in SETUP.iter().chain(extra.iter()) {
        auto(&core, "alice", &mut s, q);
    }
    (core, g)
}

const RD: &str = "CREATE FUNCTION rd() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o, n, z) VALUES (TG_NAME, TG_OP, NULL, 1, 7); RETURN NEW; END $$";
const RG: &str = "CREATE FUNCTION rg() RETURNS trigger LANGUAGE plpgsql AS $$ DECLARE c BIGINT; BEGIN SELECT COUNT(*) INTO c FROM gone; RETURN NEW; END $$";

/// 別セッション（同じテナント・別テナント）の autocommit の観測。`z` 列・`pubx` 表・基表の行・監査の行。
fn outsider_view(core: &EngineCore, tenant: &str) -> Vec<String> {
    [
        "SELECT z FROM audit",
        "SELECT k FROM pubx",
        "SELECT id, v, w FROM s.t ORDER BY id",
        "SELECT tg FROM audit",
    ]
    .iter()
    .map(|q| {
        let r = core.execute_sql_in_session(&ctx(tenant), &mut SessionState::default(), q);
        // 失敗は SQLSTATE だけで比べる（文言は別テストが固定する）。
        match &r {
            Err(e) => e.wire_code().to_string(),
            Ok(_) => brief(&r),
        }
    })
    .collect()
}

/// B7: 未コミットの DDL・基表の変更・追加した列・本体が書いた監査が、同じテナントの別セッションと別テナントの
/// セッションから見えない。COMMIT の後にだけ見える（他テナントは SCHEMA の基表を持たないので `3F000` のまま、監査の
/// 行はテナントごとに閉じる）。
#[test]
fn uncommitted_changes_are_invisible_to_other_sessions_and_tenants() {
    let (core, _g) = seeded(
        "sql3737-invisible",
        &[
            RD,
            "CREATE TRIGGER a_rd AFTER UPDATE ON s.t FOR EACH ROW EXECUTE FUNCTION rd()",
        ],
    );
    // bob は alice と同じ public の表（audit）を使う別テナント。自分の SCHEMA は持たない。
    let mut a = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
    for q in PUBLIC_DDL {
        tx_ok(&core, "alice", &mut a, &mut txn, q);
    }
    let r = tx(
        &core,
        "alice",
        &mut a,
        &mut txn,
        "UPDATE s.t SET v = 50 WHERE id = 1",
    );
    assert_eq!(brief(&r), "UPDATE 1");
    assert_eq!(
        probe_in_tx(&core, &mut a, &mut txn, "SELECT tg, z FROM audit"),
        "a_rd,7"
    );
    let want_before = |tenant: &str| -> Vec<String> {
        let base = if tenant == "alice" {
            "ROWS [1,1,10;2,2,20;3,3,30]"
        } else {
            "3F000"
        };
        vec![
            "42703".to_string(),
            "42P01".to_string(),
            base.to_string(),
            "ROWS []".to_string(),
        ]
    };
    // 同じテナントの別セッション（alice の autocommit）と他テナント（bob）。
    for tenant in ["alice", "bob"] {
        let got = outsider_view(&core, tenant);
        let want = want_before(tenant);
        assert_eq!(got[0], want[0], "{tenant}: added column must be invisible");
        assert_eq!(got[1], want[1], "{tenant}: new table must be invisible");
        assert_eq!(got[2], want[2], "{tenant}: base table rows");
        assert_eq!(got[3], want[3], "{tenant}: audit rows written by the body");
    }
    tx_ok(&core, "alice", &mut a, &mut txn, "COMMIT");
    let alice_after = outsider_view(&core, "alice");
    assert_eq!(alice_after[0], "ROWS [7]");
    assert_eq!(alice_after[1], "ROWS []");
    assert_eq!(alice_after[2], "ROWS [1,50,10;2,2,20;3,3,30]");
    assert_eq!(alice_after[3], "ROWS [a_rd]");
    // COMMIT の後も、他テナントには alice の SCHEMA の基表・alice の監査行は見えない（public の列・表の定義だけが共有）。
    let bob_after = outsider_view(&core, "bob");
    assert_eq!(bob_after[0], "ROWS []");
    assert_eq!(bob_after[1], "ROWS []");
    assert_eq!(bob_after[2], "3F000");
    assert_eq!(bob_after[3], "ROWS []");
}

/// A7: DDL と発火を積んだ Tx を ROLLBACK した後、次の commit が同じ世代番号を再利用しても、別セッションの Tx・文が
/// 取り消した定義（`audit.z`）・行（本体が書いた監査）を見ない。取り消した活動の有無で、後続の応答が一致する。
fn generation_scenario(rolled_back_activity: bool) -> Vec<String> {
    let (core, _g) = seeded(
        &format!("sql3737-gen-{rolled_back_activity}"),
        &[
            RD,
            "CREATE TRIGGER a_rd AFTER UPDATE ON s.t FOR EACH ROW EXECUTE FUNCTION rd()",
        ],
    );
    if rolled_back_activity {
        let mut a = ddl_session();
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
        tx_ok(&core, "alice", &mut a, &mut txn, PUBLIC_DDL[0]);
        let r = tx(
            &core,
            "alice",
            &mut a,
            &mut txn,
            "UPDATE s.t SET v = 50 WHERE id = 1",
        );
        assert_eq!(brief(&r), "UPDATE 1");
        assert_eq!(
            probe_in_tx(&core, &mut a, &mut txn, "SELECT tg, z FROM audit"),
            "a_rd,7"
        );
        tx_ok(&core, "alice", &mut a, &mut txn, "ROLLBACK");
    }
    let mut seen = Vec::new();
    let mut b = ddl_session();
    // 別セッションの autocommit: 取り消した列・行は見えず、本体は列が無いので 42703。
    for q in [
        "SELECT z FROM audit",
        "SELECT tg FROM audit",
        "UPDATE s.t SET v = v + 1 WHERE id = 2",
    ] {
        seen.push(brief(&core.execute_sql_in_session(
            &ctx("alice"),
            &mut b,
            q,
        )));
    }
    // 別の列を足す commit は、取り消した DDL の世代を再利用する。
    auto(
        &core,
        "alice",
        &mut b,
        "ALTER TABLE audit ADD COLUMN y INTEGER",
    );
    for q in [
        "SELECT z FROM audit",
        "SELECT y FROM audit",
        "SELECT tg FROM audit",
    ] {
        seen.push(brief(&core.execute_sql_in_session(
            &ctx("alice"),
            &mut b,
            q,
        )));
    }
    // 別セッションの Tx（簡易・拡張）: 発火は再利用した世代の確定済みの定義で判定され、取り消した `z` は現れない。
    for extended in [false, true] {
        let mut c = ddl_session();
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut c, &mut txn, "BEGIN");
        tx_ok(
            &core,
            "alice",
            &mut c,
            &mut txn,
            "CREATE TABLE pubx (k INTEGER)",
        );
        let sql = "UPDATE s.t SET v = v + 1 WHERE id = 3";
        let r = if extended {
            ext(&core, "alice", &mut c, &mut txn, sql)
        } else {
            tx(&core, "alice", &mut c, &mut txn, sql)
        };
        seen.push(format!("{} [{:?}]", brief(&r), txn.status()));
        tx_ok(&core, "alice", &mut c, &mut txn, "ROLLBACK");
    }
    seen.push(probe_auto(&core, "alice", PROBE_SET[1]));
    seen
}

/// 本体が DROP TABLE した表を読む形を含む: 取り消した DROP・再作成の後に世代が再利用されても、別セッションの
/// 発火が取り消した定義を読まない。
fn drop_scenario(rolled_back_activity: bool) -> Vec<String> {
    let (core, _g) = seeded(
        &format!("sql3737-gen-drop-{rolled_back_activity}"),
        &[
            "CREATE TABLE gone (k INTEGER)",
            "INSERT INTO gone (k) VALUES (5) USING OPERATION_ID 'g5'",
            RG,
            "CREATE TRIGGER a_rg BEFORE UPDATE ON s.t FOR EACH ROW EXECUTE FUNCTION rg()",
        ],
    );
    let mut notes = Vec::new();
    if rolled_back_activity {
        let mut a = ddl_session();
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
        tx_ok(&core, "alice", &mut a, &mut txn, "DROP TABLE gone");
        let r = tx(
            &core,
            "alice",
            &mut a,
            &mut txn,
            "UPDATE s.t SET v = 9 WHERE id = 1",
        );
        assert!(
            r.as_ref().err().is_some_and(|e| e.wire_code() == "42P01"),
            "{}",
            brief(&r)
        );
        tx_ok(&core, "alice", &mut a, &mut txn, "ROLLBACK");
    }
    let mut b = ddl_session();
    for q in [
        "SELECT k FROM gone",
        "UPDATE s.t SET v = v + 1 WHERE id = 1",
        "SELECT id, v FROM s.t ORDER BY id",
    ] {
        notes.push(brief(&core.execute_sql_in_session(
            &ctx("alice"),
            &mut b,
            q,
        )));
    }
    // 別セッションが同じ表を作り直して commit（取り消した世代を再利用）。読み取りは新しい定義だけを見る。
    auto(&core, "alice", &mut b, "DROP TABLE gone");
    auto(&core, "alice", &mut b, "CREATE TABLE gone (k TEXT)");
    for q in [
        "SELECT k FROM gone",
        "UPDATE s.t SET v = v + 1 WHERE id = 2",
    ] {
        notes.push(brief(&core.execute_sql_in_session(
            &ctx("alice"),
            &mut b,
            q,
        )));
    }
    notes
}

#[test]
fn rolled_back_definitions_and_rows_do_not_leak_through_a_reused_generation() {
    let with = generation_scenario(true);
    let without = generation_scenario(false);
    assert_eq!(with, without, "rolled-back activity must leave no trace");
    // 絶対値: z は最後まで存在せず、y だけが足された。本体が z を書こうとする発火は 42703。
    assert_eq!(with[0], "42703: column does not exist: z");
    assert_eq!(with[1], "ROWS []");
    assert!(with[2].starts_with("42703:"), "{}", with[2]);
    assert_eq!(with[3], "42703: column does not exist: z");
    assert_eq!(with[4], "ROWS []");
    assert_eq!(with[5], "ROWS []");
    assert!(
        with[6].starts_with("42703:") && with[6].ends_with("[Failed]"),
        "{}",
        with[6]
    );
    assert!(
        with[7].starts_with("42703:") && with[7].ends_with("[Failed]"),
        "{}",
        with[7]
    );
    assert_eq!(with[8], "1,1,10;2,2,20;3,3,30");

    let with = drop_scenario(true);
    let without = drop_scenario(false);
    assert_eq!(with, without, "rolled-back DROP/CREATE must leave no trace");
    assert_eq!(with[0], "ROWS [5]");
    assert_eq!(with[1], "UPDATE 1");
    assert_eq!(with[2], "ROWS [1,2;2,2;3,3]");
    assert_eq!(with[3], "ROWS []");
    assert_eq!(with[4], "UPDATE 1");
    let _ = (rows_text, TransactionStatus::Failed, trigger, Ddl::InTx);
}

// ---- A8: 束縛ロール ----

#[derive(Clone, Copy, Debug)]
enum Who {
    /// 運用者権限つきの未束縛セッション。
    Operator,
    /// 運用者権限つきの束縛ロール。
    RoleDdl,
    /// 初期ロールの全権限（DDL 権限なし）。
    Bootstrap,
    /// 初期ロールの全権限＋運用者権限。
    BootstrapDdl,
    /// ACL の対象（DDL 権限なしの束縛ロール）。
    Acl,
}

fn principal(who: Who) -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant("alice"));
    match who {
        Who::Operator => s.allow_ddl(),
        Who::RoleDdl => {
            s.bind_role_ids(1, 1);
            s.allow_ddl();
        }
        Who::Bootstrap => {
            s.bind_role_ids(1, 1);
            s.grant_bootstrap_all_privileges();
        }
        Who::BootstrapDdl => {
            s.bind_role_ids(1, 1);
            s.grant_bootstrap_all_privileges();
            s.allow_ddl();
        }
        Who::Acl => s.bind_role_ids(1, 1),
    }
    s
}

fn role_core(label: &str) -> (EngineCore, crate::temp_db::CleanupGuard) {
    seeded(
        label,
        &[
            "CREATE ROLE ra",
            &trigger("a_rec", "AFTER UPDATE", "s.t", "ROW", "rec"),
            &trigger("b_rec", "AFTER DELETE", "s.t", "ROW", "rec"),
        ],
    )
}

fn code_of(r: &Result<engine::sql::SqlOutcome, engine::sql::allowlist::SqlSurfaceError>) -> String {
    match r {
        Ok(engine::sql::SqlOutcome::Update(_) | engine::sql::SqlOutcome::Delete(_)) => brief(r),
        Ok(_) => "ok".to_string(),
        Err(e) => e.wire_code().to_string(),
    }
}

/// A8: 主体ごとの BEGIN → DDL → UPDATE／DELETE の結果表（簡易・拡張）。`ddl|文|Tx の状態` で固定する。
/// ACL の対象・初期ロールの全権限（DDL 権限なし）は DDL の段で `42501` となり、DDL 済みの Tx に到達しない。
/// 運用者権限つきの束縛ロール・初期ロールの全権限＋運用者権限は所有者相当で、拡張クエリも簡易クエリと同じ結果を受理する
/// （Issue #3744）。
#[test]
fn bound_role_matrix_after_ddl_is_pinned() {
    let table: [(Who, [&str; 4]); 5] = [
        // [簡易 UPDATE, 簡易 DELETE, 拡張 UPDATE, 拡張 DELETE]
        (
            Who::Operator,
            [
                "ok|UPDATE 1|InTransaction",
                "ok|DELETE 1|InTransaction",
                "ok|UPDATE 1|InTransaction",
                "ok|DELETE 1|InTransaction",
            ],
        ),
        (
            Who::RoleDdl,
            [
                "ok|UPDATE 1|InTransaction",
                "ok|DELETE 1|InTransaction",
                "ok|UPDATE 1|InTransaction",
                "ok|DELETE 1|InTransaction",
            ],
        ),
        (
            Who::Bootstrap,
            [
                "42501|25P02|Failed",
                "42501|25P02|Failed",
                "42501|25P02|Failed",
                "42501|25P02|Failed",
            ],
        ),
        (
            Who::BootstrapDdl,
            [
                "ok|UPDATE 1|InTransaction",
                "ok|DELETE 1|InTransaction",
                "ok|UPDATE 1|InTransaction",
                "ok|DELETE 1|InTransaction",
            ],
        ),
        (
            Who::Acl,
            [
                "42501|25P02|Failed",
                "42501|25P02|Failed",
                "42501|42501|Failed",
                "42501|42501|Failed",
            ],
        ),
    ];
    for (who, want) in table {
        let mut i = 0;
        for extended in [false, true] {
            for sql in [
                "UPDATE s.t SET v = 9 WHERE id = 1",
                "DELETE FROM s.t WHERE id = 2",
            ] {
                let (core, _g) = role_core(&format!("sql3737-role-{who:?}-{extended}-{i}"));
                let mut s = principal(who);
                let mut txn = core.new_session_transaction();
                tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
                let d = tx(&core, "alice", &mut s, &mut txn, PUBLIC_DDL[0]);
                let r = if extended {
                    ext(&core, "alice", &mut s, &mut txn, sql)
                } else {
                    tx(&core, "alice", &mut s, &mut txn, sql)
                };
                let got = format!("{}|{}|{:?}", code_of(&d), code_of(&r), txn.status());
                assert_eq!(got, want[i], "{who:?} extended={extended}: {sql}");
                // 失敗・拒否の後に何も残らない。
                let _ = tx(&core, "alice", &mut s, &mut txn, "ROLLBACK");
                assert_eq!(
                    probe_auto(&core, "alice", PROBE_SET[1]),
                    "1,1,10;2,2,20;3,3,30",
                    "{who:?} extended={extended}: {sql}"
                );
                assert_eq!(probe_auto(&core, "alice", "SELECT tg FROM audit"), "");
                i += 1;
            }
        }
    }
}

/// A8: トリガ本体の権限判定は、DDL を積んだ Tx（運用者権限は所有者相当で ACL を飛ばす）でも、DDL を積まない Tx
/// と一致する。ACL の対象は DDL を積めないので、DDL の有無（確定済みの DDL）にかかわらず本体の INSERT に権限が
/// 要り（`42501`）、権限を付与した後に初めて通る。古い権限・他人の権限では通らない。
#[test]
fn trigger_body_privilege_check_matches_a_tx_without_ddl() {
    // 運用者権限つきの主体: DDL を積んだ Tx と DDL を確定させた世界の Tx で同じ結果。
    for who in [Who::Operator, Who::RoleDdl, Who::BootstrapDdl] {
        let mut seen = Vec::new();
        for ddl in [Ddl::InTx, Ddl::Committed] {
            let (core, _g) = role_core(&format!("sql3737-bodypriv-{who:?}-{ddl:?}"));
            let mut s = principal(who);
            if ddl == Ddl::Committed {
                let mut op = ddl_session();
                auto(&core, "alice", &mut op, PUBLIC_DDL[0]);
            }
            let mut txn = core.new_session_transaction();
            tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            if ddl == Ddl::InTx {
                tx_ok(&core, "alice", &mut s, &mut txn, PUBLIC_DDL[0]);
            }
            let r = tx(
                &core,
                "alice",
                &mut s,
                &mut txn,
                "UPDATE s.t SET v = 9 WHERE id = 1",
            );
            seen.push(brief(&r));
            tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        }
        assert_eq!(seen[0], seen[1], "{who:?}");
        assert_eq!(seen[0], "UPDATE 1", "{who:?}");
    }
    // ACL の対象: 本体の INSERT の権限の有無で結果が変わる（DDL の有無・確定済みの DDL に依らない）。
    for committed_ddl in [false, true] {
        let (core, _g) = role_core(&format!("sql3737-bodypriv-acl-{committed_ddl}"));
        let mut op = ddl_session();
        auto(&core, "alice", &mut op, "CREATE ROLE rb");
        if committed_ddl {
            auto(&core, "alice", &mut op, PUBLIC_DDL[0]);
        }
        let mut owner = principal(Who::RoleDdl);
        for g in [
            "GRANT USAGE ON SCHEMA s TO rb",
            "GRANT SELECT ON s.t TO rb",
            "GRANT UPDATE ON s.t TO rb",
            "GRANT DELETE ON s.t TO rb",
        ] {
            auto(&core, "alice", &mut owner, g);
        }
        let mut acl = SessionState::default();
        assert!(acl.bind_resolution_tenant("alice"));
        acl.bind_role_ids(2, 2);
        let run = |core: &EngineCore, acl: &mut SessionState, sql: &str| {
            let mut txn = core.new_session_transaction();
            tx_ok(core, "alice", acl, &mut txn, "BEGIN");
            let r = tx(core, "alice", acl, &mut txn, sql);
            let out = brief(&r);
            let _ = tx(core, "alice", acl, &mut txn, "ROLLBACK");
            out
        };
        let before = run(&core, &mut acl, "UPDATE s.t SET v = 9 WHERE id = 1");
        assert_eq!(
            before, "42501: permission denied for relation",
            "{committed_ddl}"
        );
        auto(&core, "alice", &mut owner, "GRANT INSERT ON audit TO rb");
        let after = run(&core, &mut acl, "UPDATE s.t SET v = 9 WHERE id = 1");
        assert_eq!(after, "UPDATE 1", "{committed_ddl}");
        // 他人（別ロール）の権限・付与前の判定は引き継がれない: 付与を取り消すと再び拒否される。
        auto(&core, "alice", &mut owner, "REVOKE INSERT ON audit FROM rb");
        let revoked = run(&core, &mut acl, "UPDATE s.t SET v = 9 WHERE id = 1");
        assert_eq!(revoked, before, "{committed_ddl}");
    }
}
