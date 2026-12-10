//! DDL を積んだ Tx の `UPDATE`・`DELETE` の越境（3 テナント）・残る拒否の固定文言・閉じたままの形を固定する結合テスト
//! （Issue #3737。SQL-80・TABLE-45・RLS のポインタ。設計記録: `docs/design/explicit-transaction.md` の
//! 「#3737 の実装記録」）。拒否の文言は対象の名前・存在・件数を含まず、対象の有無で変わらない（`to_string()` で比べる）。

use engine::core::EngineCore;
use engine::sql::mode::SessionState;
use engine::sql::transaction::TransactionStatus;

use crate::sql3737_common::{brief, probe_auto, with_world, Ddl, PROBE_SET};
use crate::sql3737_txn_update_delete_triggers::{
    auto, ctx, ddl_session, ddl_session_for, ext, new_core, trigger, tx, tx_ok, PUBLIC_DDL, SETUP,
};

/// 失敗は `<SQLSTATE>|<to_string()>`、成功は簡約表示。
fn verdict(r: &Result<engine::sql::SqlOutcome, engine::sql::allowlist::SqlSurfaceError>) -> String {
    match r {
        Ok(_) => brief(r),
        Err(e) => format!("{}|{e}", e.wire_code()),
    }
}

/// bob・carol が同じ名前の SCHEMA・表・関数・トリガを、別の値・別の公開範囲の行つきで持つ世界。`others` が偽なら
/// alice だけ（比較用）。
fn tenant_world(label: &str, others: bool) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = new_core(label);
    let mut a = ddl_session();
    for q in SETUP {
        auto(&core, "alice", &mut a, q);
    }
    for q in [
        &trigger("a_rec", "AFTER UPDATE", "s.t", "ROW", "rec"),
        &trigger("b_rec", "AFTER DELETE", "s.t", "ROW", "rec"),
    ] {
        auto(&core, "alice", &mut a, q);
    }
    if others {
        for (tenant, rows) in [
            // (テナント, [(id, v, w)])。SQL の INSERT が作る行は常に private で、同じキー 1 を alice と共有する。
            ("bob", [(1, 101, 11), (2, 102, 12)]),
            ("carol", [(1, 201, 21), (3, 203, 23)]),
        ] {
            let mut s = ddl_session_for(tenant);
            for q in SETUP
                .iter()
                .filter(|q| !q.starts_with("CREATE TABLE audit") && !q.starts_with("INSERT"))
            {
                auto(&core, tenant, &mut s, q);
            }
            for q in [
                trigger("a_rec", "AFTER UPDATE", "s.t", "ROW", "rec"),
                trigger("b_rec", "AFTER DELETE", "s.t", "ROW", "rec"),
            ] {
                auto(&core, tenant, &mut s, &q);
            }
            for (id, v, w) in rows {
                let sql = format!(
                    "INSERT INTO s.t (id, v, w) VALUES ({id}, {v}, {w}) USING OPERATION_ID '{tenant}-{id}'"
                );
                core.execute_sql_in_session(&ctx(tenant), &mut s, &sql)
                    .unwrap_or_else(|e| panic!("{tenant}: {sql}: {e:?}"));
            }
        }
    }
    (core, g)
}

fn tenant_rows(core: &EngineCore, tenant: &str) -> String {
    probe_auto(core, tenant, "SELECT id, v, w FROM s.t ORDER BY id")
}

/// B3(a)(c): alice の UPDATE・DELETE（簡易・拡張）は bob・carol の行（同じキー）を読み書きせず、
/// 他テナントの行・定義の有無で alice の応答（件数・タグ・監査）が変わらない。他テナントのトリガは alice の文で発火せず、
/// alice のトリガの書き込みは他テナントの監査に現れない。
#[test]
fn other_tenants_rows_are_untouched_and_do_not_change_the_response() {
    let stmts = [
        "UPDATE s.t SET v = v + 1000",
        "DELETE FROM s.t WHERE id = 1",
        "UPDATE s.t SET w = 0 WHERE id = 2 RETURNING id, v, w",
    ];
    let mut observed: Vec<Vec<String>> = Vec::new();
    for others in [false, true] {
        for extended in [false, true] {
            let (core, _g) = tenant_world(&format!("sql3737-tenants-{others}-{extended}"), others);
            let bob_before = tenant_rows(&core, "bob");
            let carol_before = tenant_rows(&core, "carol");
            if others {
                // 前提: 各テナントは自分の行だけを見る（同じキー 1 でも値が異なる）。
                assert_eq!(bob_before, "1,101,11;2,102,12");
                assert_eq!(carol_before, "1,201,21;3,203,23");
            }
            let mut s = ddl_session();
            let mut txn = core.new_session_transaction();
            tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            tx_ok(&core, "alice", &mut s, &mut txn, PUBLIC_DDL[0]);
            let mut seen = Vec::new();
            for sql in stmts {
                let r = if extended {
                    ext(&core, "alice", &mut s, &mut txn, sql)
                } else {
                    tx(&core, "alice", &mut s, &mut txn, sql)
                };
                seen.push(brief(&r));
            }
            for q in PROBE_SET {
                seen.push(crate::sql3737_common::probe_in_tx(
                    &core, &mut s, &mut txn, q,
                ));
            }
            // COMMIT の前: 他テナントの行・監査は変わらない。
            assert_eq!(tenant_rows(&core, "bob"), bob_before);
            assert_eq!(tenant_rows(&core, "carol"), carol_before);
            tx_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
            // COMMIT の後も、他テナントの行は alice の文の影響を受けず、alice のトリガの監査は他テナントに現れない。
            assert_eq!(tenant_rows(&core, "bob"), bob_before);
            assert_eq!(tenant_rows(&core, "carol"), carol_before);
            if others {
                assert_eq!(probe_auto(&core, "bob", "SELECT tg FROM audit"), "");
                assert_eq!(probe_auto(&core, "carol", "SELECT tg FROM audit"), "");
            }
            seen.push(probe_auto(&core, "alice", PROBE_SET[0]));
            observed.push(seen);
        }
    }
    // 他テナントの有無・簡易／拡張で、alice の応答は同一。
    for o in &observed[1..] {
        assert_eq!(o, &observed[0]);
    }
    // 絶対値（alice の行と監査）: 全 3 行 +1000、id = 1 を削除、id = 2 の w を 0 に。
    let o = &observed[0];
    assert_eq!(o[0], "UPDATE 3");
    assert_eq!(o[1], "DELETE 1");
    assert_eq!(o[2], "RETURNING Update 1 [2,1002,0]");
    assert_eq!(o[4], "2,1002,0;3,1003,30");
    assert_eq!(
        o[3],
        "a_rec,UPDATE,1,1001;a_rec,UPDATE,2,1002;a_rec,UPDATE,3,1003;b_rec,DELETE,1001,NULL;a_rec,UPDATE,1002,1002"
    );
}

/// B3(b): 他テナントの SCHEMA のオブジェクトを指す UPDATE・DELETE と、本体が他テナントの SCHEMA の表を指す形
/// （FROM・INSERT）の SQLSTATE・文言が、誰も持たない世界と一致する（`to_string()`）。拡張クエリでも同じ。
#[test]
fn foreign_schema_objects_look_like_missing_ones() {
    let run = |others: bool| -> Vec<String> {
        let (core, _g) = new_core(&format!("sql3737-foreign-{others}"));
        let mut a = ddl_session();
        for q in SETUP {
            auto(&core, "alice", &mut a, q);
        }
        if others {
            for tenant in ["bob", "carol"] {
                let mut s = ddl_session_for(tenant);
                for q in [
                    "CREATE SCHEMA hid",
                    "CREATE TABLE hid.secret (id BIGINT PRIMARY KEY, k INTEGER)",
                    "INSERT INTO hid.secret (id, k) VALUES (1, 5) USING OPERATION_ID 'hs'",
                ] {
                    auto(&core, tenant, &mut s, q);
                }
            }
        }
        // 本体 SQL の FROM は SCHEMA 修飾名を受理しないため、`%TYPE`・`%ROWTYPE`・`search_path` 経由で指す。
        let bodies = [
            (
                "typeb",
                None,
                "DECLARE v hid.secret.k%TYPE; BEGIN RETURN NEW; END",
            ),
            (
                "rowtypeb",
                None,
                "DECLARE r hid.secret%ROWTYPE; BEGIN RETURN NEW; END",
            ),
            (
                "fromb",
                Some("hid"),
                "DECLARE k INTEGER := 1; BEGIN PERFORM 1 FROM secret WHERE k = 1; RETURN NEW; END",
            ),
        ];
        let mut seen = Vec::new();
        for (name, path, body) in bodies {
            let mut s = ddl_session();
            if let Some(p) = path {
                auto(
                    &core,
                    "alice",
                    &mut s,
                    &format!("SET search_path = {p}, public"),
                );
            }
            auto(
                &core,
                "alice",
                &mut s,
                &format!(
                    "CREATE FUNCTION {name}() RETURNS trigger LANGUAGE plpgsql AS $$ {body} $$"
                ),
            );
            auto(
                &core,
                "alice",
                &mut s,
                &format!("CREATE TRIGGER g_{name} BEFORE UPDATE ON s.t FOR EACH ROW EXECUTE FUNCTION {name}()"),
            );
            for extended in [false, true] {
                let mut txn = core.new_session_transaction();
                tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
                tx_ok(&core, "alice", &mut s, &mut txn, PUBLIC_DDL[0]);
                let sql = "UPDATE s.t SET v = 0 WHERE id = 1";
                let r = if extended {
                    ext(&core, "alice", &mut s, &mut txn, sql)
                } else {
                    tx(&core, "alice", &mut s, &mut txn, sql)
                };
                seen.push(format!("{name}/{extended}: {}", verdict(&r)));
                assert_eq!(txn.status(), TransactionStatus::Failed, "{name}");
                tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
            }
            auto(
                &core,
                "alice",
                &mut s,
                &format!("DROP TRIGGER g_{name} ON s.t"),
            );
        }
        // 直接指す文: DDL を積んだ Tx と積まない Tx で、SQLSTATE・文言・Tx の状態が同じ。
        for sql in [
            "UPDATE hid.secret SET k = 1 WHERE id = 1",
            "DELETE FROM hid.secret WHERE id = 1",
        ] {
            for extended in [false, true] {
                let mut lines = Vec::new();
                for with_ddl in [true, false] {
                    let mut s = ddl_session();
                    let mut txn = core.new_session_transaction();
                    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
                    if with_ddl {
                        tx_ok(&core, "alice", &mut s, &mut txn, PUBLIC_DDL[0]);
                    }
                    let r = if extended {
                        ext(&core, "alice", &mut s, &mut txn, sql)
                    } else {
                        tx(&core, "alice", &mut s, &mut txn, sql)
                    };
                    lines.push(format!(
                        "{sql}/{extended}: {} [{:?}]",
                        verdict(&r),
                        txn.status()
                    ));
                    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
                }
                assert_eq!(lines[0], lines[1], "DDL in tx vs DDL-less tx");
                seen.push(lines.remove(0));
            }
        }
        seen
    };
    let present = run(true);
    let absent = run(false);
    assert_eq!(present, absent);
    for line in &present {
        assert!(
            line.contains("|") && (line.contains("3F000|") || line.contains("42P01|")),
            "{line}"
        );
        // 他テナントの名前・値は文言に現れない。
        assert!(
            !line.contains("secret=") && !line.contains("k = 5"),
            "{line}"
        );
    }
}

/// B4: 子表の文トリガ（波及する DELETE の起点）と `TRUNCATE ... RESTART IDENTITY`（TRUNCATE トリガあり）の固定文言は、
/// 対象の有無・名前・件数で変わらず、名前・件数を含まない（`to_string()` の比較。`TRUNCATE` 自体の発火は Issue #3738 で受理）。
// 子表の文トリガの拒否の根拠は trigger-execution-model.md、`RESTART IDENTITY` と TRUNCATE トリガの組み合わせの拒否の根拠は
// trigger-statement-truncate.md（いずれも意図的な拒否。Issue #3772 で `tracked: #3533` から付け替え）。
// intentional: docs/design/trigger-execution-model.md, docs/design/trigger-statement-truncate.md
#[test]
fn fixed_rejection_texts_do_not_vary_with_the_target() {
    // (表の名前の組, 親の行, 子の行数)
    let mut child_texts = Vec::new();
    for (parent, child, rows) in [("p", "c", 1), ("parent_zz", "child_zz", 3), ("p", "c", 0)] {
        let mut extra = vec![
            format!("CREATE TABLE s.{parent} (id BIGINT PRIMARY KEY)"),
            format!("CREATE TABLE s.{child} (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES s.{parent} ON DELETE CASCADE)"),
            format!("INSERT INTO s.{parent} (id) VALUES (1) USING OPERATION_ID 'pp1'"),
            "CREATE FUNCTION recs2() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END $$".to_string(),
            format!("CREATE TRIGGER g_stmt AFTER DELETE ON s.{child} FOR EACH STATEMENT EXECUTE FUNCTION recs2()"),
        ];
        for i in 0..rows {
            extra.push(format!(
                "INSERT INTO s.{child} (id, pid) VALUES ({}, 1) USING OPERATION_ID 'cc{i}'",
                i + 1
            ));
        }
        let extra: Vec<&str> = extra.iter().map(String::as_str).collect();
        for sql in [
            format!("DELETE FROM s.{parent} WHERE id = 1"),
            format!("DELETE FROM s.{parent} WHERE id = 99"),
        ] {
            let text = with_world("fixed-child", Ddl::InTx, &extra, |core, s, txn| {
                let r = tx(core, "alice", s, txn, &sql);
                assert_eq!(txn.status(), TransactionStatus::Failed);
                verdict(&r)
            });
            assert!(text.starts_with("0A000|"), "{text}");
            assert!(
                !text.contains(parent) || parent == "p" && !text.contains("s.p"),
                "{text}"
            );
            assert!(
                !text.contains("zz") && !text.contains(child) || child == "c",
                "{text}"
            );
            child_texts.push(text);
        }
    }
    for t in &child_texts[1..] {
        assert_eq!(t, &child_texts[0]);
    }
    // TRUNCATE ... RESTART IDENTITY: 行のある・空の・別名の・CASCADE 付きの、TRUNCATE トリガを持つ表。
    let mut truncate_texts = Vec::new();
    for (name, rows, stmt_tpl) in [
        ("tt", 1, "TRUNCATE s.{} RESTART IDENTITY"),
        ("tt_empty_zz", 0, "TRUNCATE s.{} RESTART IDENTITY"),
        ("tt", 1, "TRUNCATE s.{} RESTART IDENTITY CASCADE"),
    ] {
        let mut extra = vec![
            format!("CREATE TABLE s.{name} (id BIGINT PRIMARY KEY)"),
            "CREATE FUNCTION rect() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END $$".to_string(),
            format!("CREATE TRIGGER g_t AFTER TRUNCATE ON s.{name} FOR EACH STATEMENT EXECUTE FUNCTION rect()"),
        ];
        for i in 0..rows {
            extra.push(format!(
                "INSERT INTO s.{name} (id) VALUES ({}) USING OPERATION_ID 'tr{i}'",
                i + 1
            ));
        }
        let extra: Vec<&str> = extra.iter().map(String::as_str).collect();
        let sql = stmt_tpl.replace("{}", name);
        let text = with_world("fixed-truncate", Ddl::InTx, &extra, |core, s, txn| {
            let r = tx(core, "alice", s, txn, &sql);
            assert_eq!(txn.status(), TransactionStatus::Failed);
            verdict(&r)
        });
        assert!(text.starts_with("0A000|"), "{text}");
        assert!(!text.contains("zz") && !text.contains("tt"), "{text}");
        truncate_texts.push(text);
    }
    for t in &truncate_texts[1..] {
        assert_eq!(t, &truncate_texts[0]);
    }
    assert_ne!(truncate_texts[0], child_texts[0]);
}

/// B6: ロールの定義の変更の後（#3533 の残件。権限の DDL だけの Tx は #4152、トリガの DDL だけの Tx は #4153 で受理に変わった）と SCHEMA の DDL の後（#3700）は、UPDATE・DELETE が従来どおり
/// 固定文言の `0A000` で閉じたまま。拒否された Tx は `ROLLBACK` の後に何も残らない。
// tracked: #3533
// intentional: docs/design/explicit-transaction.md
#[test]
fn statements_after_role_and_schema_ddl_stay_closed() {
    let schema_text = "0A000|not supported inside an explicit transaction: this statement is not supported after SCHEMA DDL inside a transaction block yet";
    let security_text = "0A000|not supported inside an explicit transaction: this statement is not supported after privilege, policy, role or trigger DDL inside a transaction block yet";
    let _ = (schema_text, security_text);
    for (label, ddl, who_bound, want) in [
        // 要素つき作成は `schema_reshaped`（空の SCHEMA を足しただけの形は Issue #3748 で受理に変わった）。
        (
            "create-schema",
            "CREATE SCHEMA s2 CREATE TABLE zt (k INTEGER)",
            false,
            schema_text,
        ),
        (
            "create-role-with-policy",
            "CREATE ROLE rz ;; ALTER TABLE s.t ENABLE ROW LEVEL SECURITY",
            true,
            security_text,
        ),
        // Issue #4153・#4154: トリガとロールの混在は、どちらの許可リストも受理しない形（`ddl_trigger_only`・`ddl_acl_catalog_only` が共に偽）。
        (
            "create-role-with-trigger",
            "CREATE ROLE rz ;; CREATE TRIGGER zz AFTER UPDATE ON s.t FOR EACH STATEMENT EXECUTE FUNCTION recs()",
            true,
            security_text,
        ),
    ] {
        for stmt in [
            "UPDATE s.t SET v = 9 WHERE id = 1",
            "DELETE FROM s.t WHERE id = 2",
        ] {
            for extended in [false, true] {
                let (core, _g) = new_core(&format!("sql3737-closed-{label}-{extended}"));
                let mut op = ddl_session();
                for q in SETUP {
                    auto(&core, "alice", &mut op, q);
                }
                auto(&core, "alice", &mut op, "CREATE ROLE ra");
                auto(
                    &core,
                    "alice",
                    &mut op,
                    &trigger("a_rec", "AFTER UPDATE", "s.t", "ROW", "rec"),
                );
                let mut s = if who_bound {
                    let mut b = SessionState::default();
                    assert!(b.bind_resolution_tenant("alice"));
                    b.bind_role_ids(1, 1);
                    b.allow_ddl();
                    b
                } else {
                    ddl_session()
                };
                let mut txn = core.new_session_transaction();
                tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
                let d = tx(&core, "alice", &mut s, &mut txn, ddl);
                assert!(d.is_ok(), "{label}: {}", verdict(&d));
                let r = if extended {
                    ext(&core, "alice", &mut s, &mut txn, stmt)
                } else {
                    tx(&core, "alice", &mut s, &mut txn, stmt)
                };
                let got = verdict(&r);
                assert_eq!(got, want, "{label} extended={extended}: {stmt}");
                let _ = tx(&core, "alice", &mut s, &mut txn, "ROLLBACK");
                assert_eq!(
                    probe_auto(&core, "alice", PROBE_SET[1]),
                    "1,1,10;2,2,20;3,3,30",
                    "{label}"
                );
                assert_eq!(
                    probe_auto(&core, "alice", "SELECT tg FROM audit"),
                    "",
                    "{label}"
                );
            }
        }
    }
}
