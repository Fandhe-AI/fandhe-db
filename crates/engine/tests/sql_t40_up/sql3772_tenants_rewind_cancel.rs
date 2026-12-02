//! DDL 済みの Tx で発火するトリガの本体が読むカタログについて、3 テナント（alice・bob・carol）の越境・巻き戻し・中断を
//! 固定する結合テスト（Issue #3772。SQL-80・TABLE-45・RLS のポインタ。設計記録: `docs/design/explicit-transaction.md` の
//! 「#3772 の実装記録」）。受理の読み取り元の一致は `sql3772_body_catalog_reads.rs` が固定し、本ファイルは
//! (1) bob・carol の行・定義を alice の本体が読み書きしないこと、他テナントの SCHEMA のオブジェクトを指す本体の応答が
//! 誰も持たない世界と一致すること、(2) COMMIT・ROLLBACK・SAVEPOINT への `ROLLBACK TO`・積み直し、(3) `57014` の後に
//! 部分適用が残らず `ROLLBACK TO` で復帰できること、を扱う。中断は確認点の通過回数で位置を決め、時間に依存しない。

use std::cell::Cell;
use std::rc::Rc;
use std::time::Instant;

use engine::core::EngineCore;
use engine::interrupt::{
    checks_seen, install_fire_after_checks_counting_immediate, DeadlineScope, InterruptReason,
    InterruptScope, StatementDeadline,
};
use engine::sql::mode::SessionState;
use engine::sql::transaction::TransactionStatus;

use crate::sql3737_common::{brief, probe_auto, probe_in_tx, run_script_ddl, Ddl, PROBE_SET};
use crate::sql3737_txn_update_delete_triggers::{
    auto, ddl_session, ddl_session_for, ext, new_core, tx, tx_ok, SETUP,
};
use crate::sql3772_common::{after_row_trigger, body_fn, body_fn_returning, with_world_ddls};
use crate::temp_db::CleanupGuard;

const AUDIT_Z: &str = "INSERT INTO audit (tg, op, o, n, z) VALUES (TG_NAME, TG_OP, NULL, 1, 7);";
const ADD_Z: &str = "ALTER TABLE audit ADD COLUMN z INTEGER";

/// bob・carol が持つ定義の観測（自分の SCHEMA の表・行・監査表）。alice の文の前後で変わらないこと。
const OTHER_PROBES: [&str; 3] = [
    "SELECT id, v, w FROM s.t ORDER BY id",
    "SELECT id FROM bs.t ORDER BY id",
    "SELECT tg FROM audit",
];

/// alice の世界（`SETUP` ＋ 本体関数・トリガ）と、`others` が真なら bob・carol の世界（同名の SCHEMA `s`・`bs` に表・行・
/// ビュー・SEQUENCE・ENUM 型・ENUM 列の表・関数。行は alice と同じキーで値が違う）を作る。
fn tenant_world(label: &str, others: bool, alice_extra: &[String]) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    let mut a = ddl_session();
    for q in SETUP
        .iter()
        .copied()
        .chain(alice_extra.iter().map(String::as_str))
    {
        auto(&core, "alice", &mut a, q);
    }
    if others {
        for (tenant, base) in [("bob", 100), ("carol", 200)] {
            let mut s = ddl_session_for(tenant);
            let stmts = [
                "CREATE SCHEMA s".to_string(),
                "CREATE TABLE s.t (id BIGINT PRIMARY KEY, v INTEGER, w INTEGER)".to_string(),
                "CREATE SCHEMA bs".to_string(),
                "CREATE TABLE bs.t (id BIGINT PRIMARY KEY)".to_string(),
                "CREATE TABLE bs.vsrc (k INTEGER)".to_string(),
                "CREATE VIEW bs.vw AS SELECT k FROM bs.vsrc".to_string(),
                "CREATE SEQUENCE bs.sq".to_string(),
                "CREATE TYPE bs.mood AS ENUM ('x', 'y')".to_string(),
                "CREATE TABLE bs.em (m bs.mood)".to_string(),
                "CREATE FUNCTION bs.bf() RETURNS INTEGER LANGUAGE plpgsql AS $$ BEGIN RETURN 1; END $$"
                    .to_string(),
                format!(
                    "INSERT INTO s.t (id, v, w) VALUES (1, {}, {}) USING OPERATION_ID '{tenant}-1'",
                    base + 1,
                    base + 2
                ),
                format!("INSERT INTO bs.t (id) VALUES ({}) USING OPERATION_ID '{tenant}-b'", base + 9),
            ];
            for q in stmts {
                auto(&core, tenant, &mut s, &q);
            }
        }
    }
    (core, g)
}

fn others_snapshot(core: &EngineCore, tenant: &str) -> Vec<String> {
    OTHER_PROBES
        .iter()
        .map(|q| probe_auto(core, tenant, q))
        .collect()
}

/// alice の Tx で `stmts` を流した観測。各文の簡約表示（Tx の状態つき）・Tx 内の probe・COMMIT の後の probe。
fn alice_observe(
    core: &EngineCore,
    search_path: Option<&str>,
    ddl: Ddl,
    extended: bool,
    stmts: &[&str],
    probes: &[&str],
) -> Vec<String> {
    let mut s = SessionState::default();
    s.allow_ddl();
    assert!(s.bind_resolution_tenant("alice"));
    if let Some(sp) = search_path {
        auto(
            core,
            "alice",
            &mut s,
            &format!("SET search_path = {sp}, public"),
        );
    }
    if ddl == Ddl::Committed {
        auto(core, "alice", &mut s, ADD_Z);
    }
    let mut txn = core.new_session_transaction();
    tx_ok(core, "alice", &mut s, &mut txn, "BEGIN");
    if ddl == Ddl::InTx {
        tx_ok(core, "alice", &mut s, &mut txn, ADD_Z);
    }
    let mut out = Vec::new();
    for sql in stmts {
        let r = if extended {
            ext(core, "alice", &mut s, &mut txn, sql)
        } else {
            tx(core, "alice", &mut s, &mut txn, sql)
        };
        out.push(format!("{} [{:?}]", brief(&r), txn.status()));
    }
    if txn.status() == TransactionStatus::Failed {
        tx_ok(core, "alice", &mut s, &mut txn, "ROLLBACK");
    } else {
        for q in probes {
            out.push(format!("in-tx {}", probe_in_tx(core, &mut s, &mut txn, q)));
        }
        tx_ok(core, "alice", &mut s, &mut txn, "COMMIT");
    }
    for q in probes {
        out.push(format!("after {}", probe_auto(core, "alice", q)));
    }
    out
}

/// (a)(c): alice の DDL 済みの Tx の発火は bob・carol の行・定義を読み書きせず、bob・carol の有無で alice の応答
/// （タグ・Tx の状態・監査行・対象表）は変わらない。bob・carol の観測は alice の COMMIT の前後とも不変。
/// 比較対象（DDL を先に確定させた世界）とも、簡易・拡張の両方で一致する。
#[test]
fn trigger_body_reads_and_writes_only_the_callers_catalog() {
    let extra = [body_fn(AUDIT_Z), after_row_trigger("UPDATE")];
    let stmts = ["UPDATE s.t SET v = v + 10"];
    let probes = [
        "SELECT tg, op, n FROM audit ORDER BY tg",
        "SELECT id, v FROM s.t ORDER BY id",
    ];
    let mut seen: Vec<Vec<String>> = Vec::new();
    for others in [false, true] {
        for extended in [false, true] {
            for ddl in [Ddl::InTx, Ddl::Committed] {
                let (core, _g) = tenant_world(
                    &format!("sql3772-t1-{others}-{extended}-{ddl:?}"),
                    others,
                    &extra,
                );
                let before: Vec<Vec<String>> = ["bob", "carol"]
                    .iter()
                    .map(|t| others_snapshot(&core, t))
                    .collect();
                if others {
                    assert_eq!(before[0], ["1,101,102", "109", ""], "bob before");
                    assert_eq!(before[1], ["1,201,202", "209", ""], "carol before");
                }
                seen.push(alice_observe(&core, None, ddl, extended, &stmts, &probes));
                let after: Vec<Vec<String>> = ["bob", "carol"]
                    .iter()
                    .map(|t| others_snapshot(&core, t))
                    .collect();
                if others {
                    assert_eq!(after, before, "other tenants are untouched");
                }
            }
        }
    }
    for o in &seen[1..] {
        assert_eq!(o, &seen[0]);
    }
    assert_eq!(
        seen[0],
        [
            "UPDATE 3 [InTransaction]",
            "in-tx g,UPDATE,1;g,UPDATE,1;g,UPDATE,1",
            "in-tx 1,11;2,12;3,13",
            "after g,UPDATE,1;g,UPDATE,1;g,UPDATE,1",
            "after 1,11;2,12;3,13",
        ]
    );
}

/// (b)(c): bob・carol の SCHEMA（`bs`）のオブジェクトを指す本体は、誰も持たない世界と SQLSTATE・文言が一致する
/// （存在の手がかりを漏らさない）。DDL を積む世界・先に確定させた世界・簡易・拡張・bob と carol の有無のすべてで同じ応答で、
/// 絶対値も固定する。失敗した文は Tx を `Failed` にし、監査行・対象表の変更を残さない。
#[test]
fn body_naming_other_tenants_objects_matches_a_world_without_them() {
    // (ラベル, 本体, 期待する応答の先頭)
    let cases = [
        (
            "insert-table",
            "INSERT INTO t (id) VALUES (1);",
            "42P01: undefined table: t",
        ),
        (
            "select-table",
            "SELECT id INTO x FROM t;",
            "42P01: undefined table: t",
        ),
        (
            "view",
            "SELECT k INTO x FROM vw;",
            "42P01: undefined table: vw",
        ),
        (
            "enum-table",
            "INSERT INTO em (m) VALUES ('x');",
            "42P01: undefined table: em",
        ),
        (
            "routine",
            "x := bf();",
            "42883: undefined function: function bf does not exist",
        ),
        (
            "sequence",
            "INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, nextval('sq'), 1);",
            "42P01: undefined table: sq",
        ),
    ];
    for (label, body, want) in cases {
        let extra = [body_fn(body), after_row_trigger("UPDATE")];
        let stmts = ["UPDATE s.t SET v = 0 WHERE id = 1"];
        let mut seen: Vec<Vec<String>> = Vec::new();
        for others in [false, true] {
            for extended in [false, true] {
                for ddl in [Ddl::InTx, Ddl::Committed] {
                    let (core, _g) = tenant_world(
                        &format!("sql3772-t2-{label}-{others}-{extended}-{ddl:?}"),
                        others,
                        &extra,
                    );
                    let before = others_snapshot(&core, "bob");
                    seen.push(alice_observe(
                        &core,
                        Some("bs"),
                        ddl,
                        extended,
                        &stmts,
                        &PROBE_SET,
                    ));
                    assert_eq!(
                        others_snapshot(&core, "bob"),
                        before,
                        "{label}: bob untouched"
                    );
                }
            }
        }
        for o in &seen[1..] {
            assert_eq!(o, &seen[0], "{label}");
        }
        assert!(seen[0][0].starts_with(want), "{label}: {:?}", seen[0]);
        assert!(seen[0][0].ends_with("[Failed]"), "{label}: {:?}", seen[0]);
        // ROLLBACK の後: 監査行なし・対象表は元のまま。
        assert_eq!(seen[0][1], "after ", "{label}");
        assert_eq!(seen[0][2], "after 1,1,10;2,2,20;3,3,30", "{label}");
    }
}

/// 巻き戻しの 5 形（COMMIT・ROLLBACK・DDL の前の SAVEPOINT への `ROLLBACK TO`・DDL の後の SAVEPOINT への `ROLLBACK TO`・
/// 戻した後の積み直し）で、本体が読む列 `z` が各時点の定義どおりになる。Tx の中の観測と COMMIT・ROLLBACK の後の autocommit の
/// 観測の両方を、簡易・拡張で比べ、絶対値で固定する。BEFORE ROW トリガにして、起点が後で失敗する形（重複キー）の
/// 部分適用の無さも見る。
#[test]
fn rewind_forms_keep_the_body_reading_the_current_definition() {
    let extra = [
        body_fn_returning(AUDIT_Z, "NEW"),
        "CREATE TRIGGER g BEFORE UPDATE ON s.t FOR EACH ROW EXECUTE FUNCTION f()".to_string(),
    ];
    let extra: Vec<&str> = extra.iter().map(String::as_str).collect();
    let probes = [
        "SELECT tg, op, n FROM audit ORDER BY tg",
        "SELECT id, v FROM s.t ORDER BY id",
    ];
    let u1 = "UPDATE s.t SET v = 0 WHERE id = 1";
    let u2 = "UPDATE s.t SET v = 5 WHERE id = 2";
    // (ラベル, 文列, 終端, 期待: (文の表示, Tx 内の probe, 終端後の probe))
    type Form<'a> = (&'a str, Vec<&'a str>, &'a str, [&'a str; 2], [&'a str; 2]);
    let forms: Vec<Form> = vec![
        // DDL を積んで発火し COMMIT: 監査行と列が残る。
        (
            "commit",
            vec![ADD_Z, u1],
            "COMMIT",
            ["g,UPDATE,1", "1,0;2,2;3,3"],
            ["g,UPDATE,1", "1,0;2,2;3,3"],
        ),
        // 同じ文列を ROLLBACK: 何も残らない（列も監査行も）。
        (
            "rollback",
            vec![ADD_Z, u1],
            "ROLLBACK",
            ["g,UPDATE,1", "1,0;2,2;3,3"],
            ["", "1,1;2,2;3,3"],
        ),
        // DDL の前の SAVEPOINT へ戻す: 本体は旧定義（`z` なし）を読み、起点の文は失敗する（SQLSTATE 42703）。
        (
            "rollback-to-before-ddl",
            vec![
                "SAVEPOINT p",
                ADD_Z,
                u1,
                "ROLLBACK TO p",
                u2,
                "ROLLBACK TO p",
            ],
            "COMMIT",
            ["", "1,1;2,2;3,3"],
            ["", "1,1;2,2;3,3"],
        ),
        // DDL の後の SAVEPOINT へ戻す: 列は残り、戻した発火の効果だけが消える。
        (
            "rollback-to-after-ddl",
            vec![ADD_Z, "SAVEPOINT p", u1, "ROLLBACK TO p", u2],
            "COMMIT",
            ["g,UPDATE,1", "1,1;2,5;3,3"],
            ["g,UPDATE,1", "1,1;2,5;3,3"],
        ),
        // 戻した後の積み直し: 2 回目の DDL で再び列が見え、発火する。
        (
            "restack",
            vec!["SAVEPOINT p", ADD_Z, u1, "ROLLBACK TO p", ADD_Z, u2],
            "COMMIT",
            ["g,UPDATE,1", "1,1;2,5;3,3"],
            ["g,UPDATE,1", "1,1;2,5;3,3"],
        ),
        // 起点が途中で失敗する形（主キー重複）: BEFORE トリガの監査行も残らず、`ROLLBACK TO` で復帰できる。
        (
            "failed-statement",
            vec![
                ADD_Z,
                "SAVEPOINT p",
                "UPDATE s.t SET id = 1 WHERE id = 2",
                "ROLLBACK TO p",
                u2,
            ],
            "COMMIT",
            ["g,UPDATE,1", "1,1;2,5;3,3"],
            ["g,UPDATE,1", "1,1;2,5;3,3"],
        ),
    ];
    for (label, stmts, end, in_tx, after) in forms {
        let mut runs = Vec::new();
        for extended in [false, true] {
            runs.push(run_script_ddl(
                label,
                &[],
                Ddl::Never,
                extended,
                &extra,
                &stmts,
                &probes,
                end,
            ));
        }
        assert_eq!(runs[0], runs[1], "{label}: simple vs extended");
        let got = &runs[0];
        if end == "ROLLBACK" {
            assert_eq!(got.probes, in_tx, "{label}");
        } else if label != "rollback-to-before-ddl" {
            assert_eq!(got.probes, in_tx, "{label}: {got:?}");
        }
        assert_eq!(got.after, after, "{label}: {got:?}");
        // 戻した後の起点の文・失敗する起点の文の SQLSTATE（旧定義で通らない・主キー重複）。
        match label {
            "rollback-to-before-ddl" => assert!(got.stmts[4].starts_with("42703:"), "{got:?}"),
            "failed-statement" => assert!(got.stmts[2].starts_with("23505:"), "{got:?}"),
            _ => {}
        }
    }
}

/// 中断の掃引で使う世界。`ddls` を Tx に積み、起点（本体が `z`・ENUM 列・DROP TABLE の後の `dropped` を読む形）を流す。
struct CancelCase {
    label: &'static str,
    ddls: &'static [&'static str],
    extra: &'static [&'static str],
    body: &'static str,
    event: &'static str,
    stmt: &'static str,
    probes: &'static [&'static str],
}

const CANCEL_CASES: &[CancelCase] = &[
    CancelCase {
        label: "update-col",
        ddls: &[ADD_Z],
        extra: &[],
        body: AUDIT_Z,
        event: "UPDATE",
        stmt: "UPDATE s.t SET v = v + 1",
        probes: &PROBE_SET,
    },
    CancelCase {
        label: "update-enum",
        ddls: &[
            "CREATE TYPE mood AS ENUM ('a', 'b')",
            "CREATE TABLE em (m mood)",
        ],
        extra: &[],
        body: "INSERT INTO em (m) VALUES ('a');",
        event: "UPDATE",
        stmt: "UPDATE s.t SET v = v + 1",
        probes: &[
            "SELECT tg, op, o, n FROM audit ORDER BY o, n, tg, op",
            "SELECT id, v, w FROM s.t ORDER BY id",
            "SELECT m FROM em ORDER BY m",
        ],
    },
    CancelCase {
        label: "dropped-insert",
        ddls: &[ADD_Z, "DROP TABLE dx"],
        extra: &["CREATE TABLE dx (k INTEGER)"],
        body: AUDIT_Z,
        event: "INSERT",
        stmt: "INSERT INTO s.t (id, v, w) SELECT id + 100, v, w FROM s.t USING OPERATION_ID 'cx'",
        probes: &PROBE_SET,
    },
];

fn cancel_world<R>(
    c: &CancelCase,
    f: impl for<'a> FnOnce(
        &'a EngineCore,
        &mut SessionState,
        &mut engine::sql::transaction::SessionTransaction<'a>,
    ) -> R,
) -> R {
    let mut extra: Vec<String> = c.extra.iter().map(|s| s.to_string()).collect();
    extra.push(body_fn(c.body));
    extra.push(after_row_trigger(c.event));
    let extra: Vec<&str> = extra.iter().map(String::as_str).collect();
    with_world_ddls(c.label, c.ddls, Ddl::InTx, &extra, f)
}

fn snapshot<'a>(
    c: &CancelCase,
    core: &'a EngineCore,
    s: &mut SessionState,
    txn: &mut engine::sql::transaction::SessionTransaction<'a>,
) -> Vec<String> {
    c.probes
        .iter()
        .map(|q| probe_in_tx(core, s, txn, q))
        .collect()
}

/// 期限切れ（確認点の通過回数 N を 0 から全回数まで掃引）: どの位置でも `57014`・部分適用なし・`ROLLBACK TO` で復帰でき、
/// 全回数ぶん通せば完了して効果が現れる。起点は本体が（同じ Tx の DDL で足した）列・ENUM 列の表を読む UPDATE と、
/// DROP TABLE の後の `dropped` の Tx の `INSERT ... SELECT`。
#[test]
fn deadline_check_points_leave_no_partial_effect_and_recover() {
    for c in CANCEL_CASES {
        cancel_world(c, |core, s, txn| {
            tx_ok(core, "alice", s, txn, "SAVEPOINT sp");
            let baseline = snapshot(c, core, s, txn);
            let total = {
                let _g = install_fire_after_checks_counting_immediate(u32::MAX);
                let r = tx(core, "alice", s, txn, c.stmt);
                assert!(r.is_ok(), "{}: calibration {}", c.label, brief(&r));
                checks_seen()
            };
            tx_ok(core, "alice", s, txn, "ROLLBACK TO sp");
            assert!(total >= 1, "{}: expect check points", c.label);
            for n in 0..total {
                let r = {
                    let _g = install_fire_after_checks_counting_immediate(n);
                    tx(core, "alice", s, txn, c.stmt)
                };
                assert_eq!(
                    r.as_ref().err().map(|e| e.wire_code()),
                    Some("57014"),
                    "{}: n={n}: {}",
                    c.label,
                    brief(&r)
                );
                assert_eq!(
                    txn.status(),
                    TransactionStatus::Failed,
                    "{}: n={n}",
                    c.label
                );
                tx_ok(core, "alice", s, txn, "ROLLBACK TO sp");
                assert_eq!(snapshot(c, core, s, txn), baseline, "{}: n={n}", c.label);
            }
            // 境界: 全回数ぶん通せば完了し、効果が現れる。
            let done = {
                let _g = install_fire_after_checks_counting_immediate(total);
                tx(core, "alice", s, txn, c.stmt)
            };
            assert!(done.is_ok(), "{}: n={total}: {}", c.label, brief(&done));
            assert_ne!(snapshot(c, core, s, txn), baseline, "{}", c.label);
            tx_ok(core, "alice", s, txn, "ROLLBACK");
        });
    }
}

/// キャンセル（`InterruptScope` が N 回目の poll で `UserCancel` を返す）と既に過ぎた期限: どの poll でも `57014`・
/// 部分適用なし・`ROLLBACK TO` で復帰でき、復帰後は中断なしで同じ文が通る。
#[test]
fn user_cancel_and_expired_deadline_leave_no_partial_effect_and_recover() {
    for c in CANCEL_CASES {
        cancel_world(c, |core, s, txn| {
            tx_ok(core, "alice", s, txn, "SAVEPOINT sp");
            let baseline = snapshot(c, core, s, txn);
            let polls = Rc::new(Cell::new(0u32));
            {
                let p = polls.clone();
                let _g = InterruptScope::install(Box::new(move || {
                    p.set(p.get() + 1);
                    None
                }));
                assert!(tx(core, "alice", s, txn, c.stmt).is_ok(), "{}", c.label);
            }
            tx_ok(core, "alice", s, txn, "ROLLBACK TO sp");
            let total = polls.get();
            assert!(total >= 1, "{}: expect polls", c.label);
            for fire_at in 1..=total {
                let seen = Rc::new(Cell::new(0u32));
                let k = seen.clone();
                let r = {
                    let _g = InterruptScope::install(Box::new(move || {
                        k.set(k.get() + 1);
                        (k.get() == fire_at).then_some(InterruptReason::UserCancel)
                    }));
                    tx(core, "alice", s, txn, c.stmt)
                };
                assert_eq!(
                    r.as_ref().err().map(|e| e.wire_code()),
                    Some("57014"),
                    "{}: poll {fire_at}: {}",
                    c.label,
                    brief(&r)
                );
                assert_eq!(txn.status(), TransactionStatus::Failed, "{}", c.label);
                tx_ok(core, "alice", s, txn, "ROLLBACK TO sp");
                assert_eq!(
                    snapshot(c, core, s, txn),
                    baseline,
                    "{}: poll {fire_at}",
                    c.label
                );
            }
            // 既に過ぎた期限は最初の確認点で 57014（時間の経過に依存しない）。
            let r = {
                let _g = DeadlineScope::install(StatementDeadline::at(Instant::now()));
                tx(core, "alice", s, txn, c.stmt)
            };
            assert_eq!(
                r.as_ref().err().map(|e| e.wire_code()),
                Some("57014"),
                "{}: deadline: {}",
                c.label,
                brief(&r)
            );
            assert_eq!(txn.status(), TransactionStatus::Failed, "{}", c.label);
            tx_ok(core, "alice", s, txn, "ROLLBACK TO sp");
            assert_eq!(snapshot(c, core, s, txn), baseline, "{}: deadline", c.label);
            // 復帰後は中断なしで同じ文が通る。
            assert!(
                tx(core, "alice", s, txn, c.stmt).is_ok(),
                "{}: recovered",
                c.label
            );
            tx_ok(core, "alice", s, txn, "ROLLBACK");
        });
    }
}
