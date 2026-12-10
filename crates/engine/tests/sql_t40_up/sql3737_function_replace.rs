//! `CREATE [OR REPLACE] FUNCTION` と DDL を同じ Tx に積んだ後の `UPDATE`・`DELETE`・`INSERT` の発火を固定する結合テスト
//! （Issue #3737。SQL-80・TABLE-45 のポインタ。設計記録: `docs/design/explicit-transaction.md` の「#3737 の実装記録」
//! の「関数の置換」）。`CREATE FUNCTION` は `has_ddl` を立てない。置換 → DDL の順は #3737 で開き、DDL → 置換は
//! 固定文言の `0A000` のまま。置換した本体は発火元の write txn から読まれ、取り消した本体は別セッションに残らない。

use engine::core::EngineCore;
use engine::sql::mode::SessionState;
use engine::sql::transaction::TransactionStatus;

use crate::sql3737_common::{
    assert_oracle_ddl, brief, probe_auto, probe_in_tx, run_script_ddl, Ddl, PROBE_SET,
};
use crate::sql3737_txn_update_delete_triggers::{
    auto, ctx, ddl_session, ddl_session_for, ext, new_core, trigger, tx, tx_ok, PUBLIC_DDL, SETUP,
};

/// 置換後の本体（`rec` は `o` に 999 を書く。置換前の本体は `OLD.v`・`NEW.v` を書く）。
const NEW_REC: &str = "CREATE OR REPLACE FUNCTION rec() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, 999, NULL); RETURN NEW; END $$";
const NEW_RECS: &str = "CREATE OR REPLACE FUNCTION recs() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, 888, NULL); RETURN NULL; END $$";
const RECCHILD: &str = "CREATE FUNCTION recchild() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, OLD.id, NULL); RETURN OLD; END $$";
const NEW_RECCHILD: &str = "CREATE OR REPLACE FUNCTION recchild() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, 777, NULL); RETURN OLD; END $$";

fn triggers() -> Vec<String> {
    vec![
        RECCHILD.to_string(),
        trigger("a_u", "AFTER UPDATE", "s.t", "ROW", "rec"),
        trigger("a_d", "AFTER DELETE", "s.t", "ROW", "rec"),
        trigger("a_i", "AFTER INSERT", "s.t", "ROW", "rec"),
        trigger("a_su", "AFTER UPDATE", "s.t", "STATEMENT", "recs"),
        trigger("a_c", "AFTER DELETE", "s.chi", "ROW", "recchild"),
    ]
}

fn refs(v: &[String]) -> Vec<&str> {
    v.iter().map(String::as_str).collect()
}

/// 1: 置換 → DDL → UPDATE／DELETE／INSERT（行・文トリガ・外部キーの波及先）は、置換と DDL を先に確定させた世界の Tx と一致し、
/// 新しい本体だけが発火する（古い本体・混在はない）。簡易・拡張クエリの両方。
#[test]
fn replace_then_ddl_fires_only_the_new_body() {
    let extra = triggers();
    let ddls = [NEW_REC, NEW_RECS, NEW_RECCHILD, PUBLIC_DDL[0]];
    for (label, stmt, want_stmt, want_audit) in [
        (
            "update",
            "UPDATE s.t SET v = 9 WHERE id = 1",
            "UPDATE 1 [InTransaction]",
            "a_su,UPDATE,888,NULL;a_u,UPDATE,999,NULL",
        ),
        (
            "delete",
            "DELETE FROM s.t WHERE id = 2",
            "DELETE 1 [InTransaction]",
            "a_d,DELETE,999,NULL",
        ),
        (
            "insert",
            "INSERT INTO s.t (id, v, w) VALUES (7, 7, 70) USING OPERATION_ID 'fr-7'",
            "",
            "a_i,INSERT,999,NULL",
        ),
        (
            "fk-child",
            "DELETE FROM s.par WHERE id = 1",
            "DELETE 1 [InTransaction]",
            "a_c,DELETE,777,NULL",
        ),
    ] {
        let got = assert_oracle_ddl(
            label,
            &ddls,
            &refs(&extra),
            &[stmt],
            &[PROBE_SET[0]],
            "ROLLBACK",
        );
        if !want_stmt.is_empty() {
            assert_eq!(got.stmts, [want_stmt], "{label}");
        } else {
            assert!(
                got.stmts[0].starts_with("Insert(") && got.stmts[0].ends_with("[InTransaction]"),
                "{label}: {:?}",
                got.stmts
            );
        }
        assert_eq!(got.probes, [want_audit], "{label}");
    }
}

/// 2: DDL → 置換は固定文言の `0A000` で、Tx は `Failed`。続く文は `25P02`。簡易・拡張クエリで同じ。DDL の前の置換と
/// 後の置換を挟んだ形（置換 → DDL → 置換）も同じ拒否。
// tracked: #3533
#[test]
fn replace_after_ddl_is_rejected_with_a_fixed_text_and_fails_the_tx() {
    let mut texts = Vec::new();
    for ddls in [&[PUBLIC_DDL[0]][..], &[NEW_REC, PUBLIC_DDL[0]][..]] {
        let (core, _g) = new_core("sql3737-fr-after");
        let mut s = ddl_session();
        for q in SETUP {
            auto(&core, "alice", &mut s, q);
        }
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        for q in ddls {
            tx_ok(&core, "alice", &mut s, &mut txn, q);
        }
        let r = tx(&core, "alice", &mut s, &mut txn, NEW_RECS);
        let e = r.as_ref().expect_err("rejected");
        assert_eq!(e.wire_code(), "0A000");
        texts.push(e.to_string());
        assert_eq!(txn.status(), TransactionStatus::Failed);
        let next = tx(
            &core,
            "alice",
            &mut s,
            &mut txn,
            "UPDATE s.t SET v = 9 WHERE id = 1",
        );
        assert_eq!(next.expect_err("25P02").wire_code(), "25P02");
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        assert_eq!(
            probe_auto(&core, "alice", PROBE_SET[1]),
            "1,1,10;2,2,20;3,3,30"
        );
    }
    assert_eq!(texts[0], texts[1]);
    assert!(!texts[0].contains("recs"), "{}", texts[0]);
}

fn seeded(label: &str) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = new_core(label);
    let mut s = ddl_session();
    for q in SETUP.iter().map(|q| q.to_string()).chain(triggers()) {
        auto(&core, "alice", &mut s, &q);
    }
    (core, g)
}

/// 3・5: 置換 → DDL → UPDATE → ROLLBACK の後、同じセッション・同じテナントの別セッション・同じ世代を再利用する
/// DDL を commit した後の文・拡張クエリが、旧本体で発火する（取り消した本体が残らない）。COMMIT の後にだけ新本体。
/// 別テナントの同名の関数・トリガは alice の置換の影響を受けない（単一 writer のため Tx 中の他セッションの書き込みは
/// 流せず、Tx の終了後に確かめる）。
#[test]
fn rolled_back_replacement_never_fires_from_another_session_and_commit_publishes_it() {
    let old = "a_u,UPDATE,1,9";
    let (core, _g) = seeded("sql3737-fr-rollback");
    // bob は同名の SCHEMA・表・関数・トリガを持つ（alice の置換の影響を受けない確認用）。
    let mut b = ddl_session_for("bob");
    for q in SETUP
        .iter()
        .filter(|q| !q.starts_with("CREATE TABLE audit") && !q.starts_with("INSERT"))
    {
        auto(&core, "bob", &mut b, q);
    }
    auto(
        &core,
        "bob",
        &mut b,
        &trigger("a_u", "AFTER UPDATE", "s.t", "ROW", "rec"),
    );
    auto(
        &core,
        "bob",
        &mut b,
        "INSERT INTO s.t (id, v, w) VALUES (1, 1, 10) USING OPERATION_ID 'bob-1'",
    );
    let mut a = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
    tx_ok(&core, "alice", &mut a, &mut txn, NEW_REC);
    tx_ok(&core, "alice", &mut a, &mut txn, PUBLIC_DDL[0]);
    assert_eq!(
        brief(&tx(
            &core,
            "alice",
            &mut a,
            &mut txn,
            "UPDATE s.t SET v = 9 WHERE id = 1"
        )),
        "UPDATE 1"
    );
    assert_eq!(
        probe_in_tx(
            &core,
            &mut a,
            &mut txn,
            "SELECT tg, o FROM audit ORDER BY o, tg"
        ),
        "a_u,999;a_su,NULL"
    );
    tx_ok(&core, "alice", &mut a, &mut txn, "ROLLBACK");
    assert_eq!(probe_auto(&core, "alice", "SELECT tg FROM audit"), "");
    // 同じセッション（autocommit）・拡張クエリ・世代を再利用する DDL の commit の後。
    let mut other = ddl_session();
    let r = core.execute_sql_in_session(
        &ctx("alice"),
        &mut other,
        "UPDATE s.t SET v = 9 WHERE id = 1",
    );
    assert_eq!(brief(&r), "UPDATE 1");
    assert_eq!(
        probe_auto(&core, "alice", PROBE_SET[0]),
        format!("{old};a_su,UPDATE,NULL,NULL")
    );
    auto(&core, "alice", &mut other, "DELETE FROM s.t WHERE id = 3");
    auto(&core, "alice", &mut other, PUBLIC_DDL[0]);
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut other, &mut txn, "BEGIN");
    let r = ext(
        &core,
        "alice",
        &mut other,
        &mut txn,
        "UPDATE s.t SET v = 9 WHERE id = 2",
    );
    assert_eq!(brief(&r), "UPDATE 1");
    assert_eq!(
        probe_in_tx(
            &core,
            &mut other,
            &mut txn,
            "SELECT tg, o, n FROM audit ORDER BY o, tg"
        ),
        "a_u,1,9;a_u,2,9;a_d,3,NULL;a_su,NULL,NULL;a_su,NULL,NULL",
        "old body (OLD.v, NEW.v) in a later session"
    );
    tx_ok(&core, "alice", &mut other, &mut txn, "ROLLBACK");
    // bob の同名の関数・トリガは alice の置換の影響を受けない。
    let r = core.execute_sql_in_session(&ctx("bob"), &mut b, "UPDATE s.t SET v = 5 WHERE id = 1");
    assert_eq!(brief(&r), "UPDATE 1");
    assert_eq!(
        probe_auto(&core, "bob", "SELECT tg, o, n FROM audit"),
        "a_u,1,5"
    );
    // COMMIT の後にだけ新本体。
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
    tx_ok(&core, "alice", &mut a, &mut txn, NEW_REC);
    tx_ok(
        &core,
        "alice",
        &mut a,
        &mut txn,
        "CREATE TABLE pubx (k INTEGER)",
    );
    tx_ok(&core, "alice", &mut a, &mut txn, "COMMIT");
    let r = core.execute_sql_in_session(
        &ctx("alice"),
        &mut other,
        "UPDATE s.t SET v = 11 WHERE id = 2",
    );
    assert_eq!(brief(&r), "UPDATE 1");
    assert_eq!(
        probe_auto(&core, "alice", "SELECT tg, o FROM audit WHERE o = 999"),
        "a_u,999"
    );
    // bob は commit 後も自分の本体のまま。
    let r = core.execute_sql_in_session(&ctx("bob"), &mut b, "UPDATE s.t SET v = 6 WHERE id = 1");
    assert_eq!(brief(&r), "UPDATE 1");
    assert_eq!(
        probe_auto(&core, "bob", "SELECT tg, o, n FROM audit ORDER BY n"),
        "a_u,1,5;a_u,5,6"
    );
    let _: Option<SessionState> = None;
}

/// 4: SAVEPOINT → 置換 → DDL → UPDATE → ROLLBACK TO → UPDATE は旧本体。置換 → SAVEPOINT → DDL → ROLLBACK TO → UPDATE は
/// 新本体で DDL（`audit.z`）だけが戻る。
#[test]
fn savepoints_around_replace_and_ddl_restore_each_definition() {
    let extra = triggers();
    let probes = [PROBE_SET[0], "SELECT z FROM audit"];
    // 旧本体へ戻る形の基準: 何もしない世界で最後の文だけを流す。
    let base = run_script_ddl(
        "sp-base",
        &[],
        Ddl::Never,
        false,
        &refs(&extra),
        &["UPDATE s.t SET v = 9 WHERE id = 2"],
        &probes,
        "ROLLBACK",
    );
    for extended in [false, true] {
        let got = run_script_ddl(
            "sp-a",
            &[],
            Ddl::Never,
            extended,
            &refs(&extra),
            &[
                "SAVEPOINT sp",
                NEW_REC,
                PUBLIC_DDL[0],
                "UPDATE s.t SET v = 9 WHERE id = 1",
                "ROLLBACK TO sp",
                "UPDATE s.t SET v = 9 WHERE id = 2",
            ],
            &probes,
            "ROLLBACK",
        );
        assert_eq!(got.stmts[3], "UPDATE 1 [InTransaction]", "ext={extended}");
        assert_eq!(got.stmts[5], base.stmts[0], "ext={extended}");
        assert_eq!(got.probes, base.probes, "ext={extended}");
        assert_eq!(
            got.probes[0], "a_u,UPDATE,2,9;a_su,UPDATE,NULL,NULL",
            "old body"
        );
        // 置換 → SAVEPOINT → DDL → ROLLBACK TO → UPDATE: 新本体・DDL なし。
        let got = run_script_ddl(
            "sp-b",
            &[],
            Ddl::Never,
            extended,
            &refs(&extra),
            &[
                NEW_REC,
                "SAVEPOINT sp",
                PUBLIC_DDL[0],
                "ROLLBACK TO sp",
                "UPDATE s.t SET v = 9 WHERE id = 1",
            ],
            &probes,
            "ROLLBACK",
        );
        assert_eq!(got.stmts[4], "UPDATE 1 [InTransaction]", "ext={extended}");
        assert_eq!(
            got.probes[0], "a_u,UPDATE,999,NULL;a_su,UPDATE,NULL,NULL",
            "new body"
        );
        assert!(
            got.probes[1].starts_with("probe failed: 42703"),
            "{:?}",
            got.probes
        );
    }
}

/// 6: 権限。置換した関数の判定は、DDL を積まない Tx（置換だけ）と一致する。運用者権限の主体・運用者権限つきの束縛ロール・
/// 初期ロールの全権限＋運用者権限は置換できて発火し、DDL 権限のない主体は置換が `42501`。
#[test]
fn replace_privileges_match_a_tx_without_ddl() {
    let mut table = Vec::new();
    for who in ["operator", "role-ddl", "bootstrap", "bootstrap-ddl", "acl"] {
        for with_ddl in [false, true] {
            let (core, _g) = seeded(&format!("sql3737-fr-priv-{who}-{with_ddl}"));
            let mut op = ddl_session();
            auto(&core, "alice", &mut op, "CREATE ROLE ra");
            let mut s = SessionState::default();
            assert!(s.bind_resolution_tenant("alice"));
            match who {
                "operator" => s.allow_ddl(),
                "role-ddl" => {
                    s.bind_role_ids(1, 1);
                    s.allow_ddl();
                }
                "bootstrap" => {
                    s.bind_role_ids(1, 1);
                    s.grant_bootstrap_all_privileges();
                }
                "bootstrap-ddl" => {
                    s.bind_role_ids(1, 1);
                    s.grant_bootstrap_all_privileges();
                    s.allow_ddl();
                }
                _ => s.bind_role_ids(1, 1),
            }
            let mut line = Vec::new();
            for (kind, stmt) in [
                ("update", "UPDATE s.t SET v = 9 WHERE id = 1"),
                ("delete", "DELETE FROM s.t WHERE id = 2"),
                (
                    "insert",
                    "INSERT INTO s.t (id, v, w) VALUES (7, 7, 70) USING OPERATION_ID 'p7'",
                ),
            ] {
                let mut txn = core.new_session_transaction();
                tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
                let rep = tx(&core, "alice", &mut s, &mut txn, NEW_REC);
                if with_ddl && rep.is_ok() {
                    tx_ok(&core, "alice", &mut s, &mut txn, PUBLIC_DDL[0]);
                }
                let r = tx(&core, "alice", &mut s, &mut txn, stmt);
                let aud = if txn.status() == TransactionStatus::Failed {
                    "-".to_string()
                } else {
                    probe_in_tx(
                        &core,
                        &mut s,
                        &mut txn,
                        "SELECT tg, o FROM audit ORDER BY o, tg",
                    )
                };
                let code = |e: &engine::sql::allowlist::SqlSurfaceError| e.wire_code().to_string();
                line.push(format!(
                    "{kind}:{}|{}|{aud}",
                    rep.as_ref().map_or_else(code, |_| "ok".into()),
                    r.as_ref().map_or_else(code, |_| "ok".into()),
                ));
                let _ = tx(&core, "alice", &mut s, &mut txn, "ROLLBACK");
            }
            table.push((who, with_ddl, line));
        }
    }
    for pair in table.chunks(2) {
        // DDL 権限のない主体は置換の段で 42501（DDL の段へ進めない）。そうでなければ発火し、DDL の有無で結果が同じ。
        assert_eq!(pair[0].2, pair[1].2, "{}", pair[0].0);
        let want: &[&str] = match pair[0].0 {
            "bootstrap" | "acl" => &[
                "update:42501|25P02|-",
                "delete:42501|25P02|-",
                "insert:42501|25P02|-",
            ],
            _ => &[
                "update:ok|ok|a_u,999;a_su,NULL",
                "delete:ok|ok|a_d,999",
                "insert:ok|ok|a_i,999",
            ],
        };
        assert_eq!(pair[0].2, want, "{}", pair[0].0);
    }
}

/// 7: DROP FUNCTION の後の UPDATE・DELETE は、置換の有無にかかわらず固定文言の `0A000`（権限・ポリシー・ロール・トリガの
/// DDL と同じ。`sql3737_boundary_texts.rs` の `statements_after_trigger_privilege_role_and_schema_ddl_stay_closed` は
/// CREATE TRIGGER・GRANT・CREATE ROLE・CREATE SCHEMA を固定する）。
// tracked: #3533
#[test]
fn drop_function_keeps_following_dml_closed() {
    let want = "not supported inside an explicit transaction: this statement is not supported after privilege, policy, role or trigger DDL inside a transaction block yet";
    for pre in [&[][..], &[NEW_REC][..]] {
        for stmt in [
            "UPDATE s.t SET v = 9 WHERE id = 1",
            "DELETE FROM s.t WHERE id = 2",
        ] {
            let (core, _g) = seeded("sql3737-fr-drop");
            let mut s = ddl_session();
            auto(&core, "alice", &mut s, "CREATE FUNCTION spare() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$");
            let mut txn = core.new_session_transaction();
            tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            for q in pre {
                tx_ok(&core, "alice", &mut s, &mut txn, q);
            }
            tx_ok(&core, "alice", &mut s, &mut txn, PUBLIC_DDL[0]);
            tx_ok(&core, "alice", &mut s, &mut txn, "DROP FUNCTION spare()");
            let r = tx(&core, "alice", &mut s, &mut txn, stmt);
            assert_eq!(r.expect_err("closed").to_string(), want);
            let _ = tx(&core, "alice", &mut s, &mut txn, "ROLLBACK");
            assert_eq!(probe_auto(&core, "alice", PROBE_SET[0]), "");
        }
    }
}

/// 8: 置換の形（引数・戻り値の型の変更、存在しない表を参照する壊れた本体）。いずれも置換と DDL を先に確定させた世界の Tx と
/// 結果・Tx の状態が一致し、古い本体では発火しない。
#[test]
fn unusual_replacements_match_the_committed_oracle() {
    let extra = triggers();
    let cases = [
        (
            "new-signature",
            "CREATE OR REPLACE FUNCTION rec(x INTEGER) RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$",
        ),
        (
            "new-return-type",
            "CREATE OR REPLACE FUNCTION rec() RETURNS integer LANGUAGE plpgsql AS $$ BEGIN RETURN 1; END $$",
        ),
        (
            "broken-body",
            "CREATE OR REPLACE FUNCTION rec() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO nowhere (k) VALUES (1); RETURN NEW; END $$",
        ),
    ];
    for (label, replace) in cases {
        // 置換そのものの受理・拒否は、autocommit と DDL なしの Tx と同じ（置換は `has_ddl` を立てない）。
        let (core, _g) = seeded(&format!("sql3737-fr-odd-{label}"));
        let mut s = ddl_session();
        let auto_r = core.execute_sql_in_session(&ctx("alice"), &mut s, replace);
        let (core2, _g2) = seeded(&format!("sql3737-fr-odd2-{label}"));
        let mut s2 = ddl_session();
        let mut txn = core2.new_session_transaction();
        tx_ok(&core2, "alice", &mut s2, &mut txn, "BEGIN");
        let tx_r = tx(&core2, "alice", &mut s2, &mut txn, replace);
        assert_eq!(brief(&auto_r), brief(&tx_r), "{label}");
        let _ = tx(&core2, "alice", &mut s2, &mut txn, "ROLLBACK");
        if auto_r.is_err() {
            // 拒否された置換は何も変えない: 旧本体のまま発火する。
            assert_eq!(
                auto_r.as_ref().err().map(|e| e.wire_code()),
                tx_r.as_ref().err().map(|e| e.wire_code())
            );
            println!("FRODD {label} rejected {}", brief(&auto_r));
            continue;
        }
        let got = assert_oracle_ddl(
            label,
            &[replace, PUBLIC_DDL[0]],
            &refs(&extra),
            &["UPDATE s.t SET v = 9 WHERE id = 1"],
            &[PROBE_SET[0], PROBE_SET[1]],
            "ROLLBACK",
        );
        // 壊れた本体は発火の時点で `42P01`、Tx は `Failed`、効果は残らない。
        assert!(
            got.stmts[0].starts_with("42P01:") && got.stmts[0].ends_with("[Failed]"),
            "{label}: {:?}",
            got.stmts
        );
        assert_eq!(got.after, ["", "1,1,10;2,2,20;3,3,30"], "{label}");
    }
}
