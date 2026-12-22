//! DDL を積んだ明示 Tx のカーソル（`DECLARE`・`FETCH`・`MOVE`・`CLOSE`。Issue #4337。SQL-80・WIRE-15 のポインタ。
//! 設計記録: `docs/design/explicit-transaction.md`）の結合テスト。
//!
//! 受理した形は、同じ DDL を autocommit で先に確定させた世界（オラクル）の DDL なし Tx と応答・COMMIT 後の状態が一致すること、
//! 閉じた形は固定文言の `0A000` で他テナントの有無に依らないことを固定する。

use engine::core::cursor_precedence::{BoundCursor, CursorCheck, CursorTarget};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

const GATE: &str = "0A000: not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet";

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn ddl_session() -> SessionState {
    let mut session = SessionState::default();
    session.allow_ddl();
    session
}

fn auto(core: &EngineCore, tenant: &str, sql: &str) {
    core.execute_sql_in_session(&ctx(tenant), &mut ddl_session(), sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

/// alice: `t`(3 行)・`u`(2 行)・ビュー `vw`。`with_bob` なら bob が同名の表・ビューに別の行を持つ。
fn world(label: &str, with_bob: bool) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    auto(
        &core,
        "alice",
        "CREATE TABLE t (id BIGINT PRIMARY KEY, code TEXT, n INTEGER)",
    );
    auto(
        &core,
        "alice",
        "ALTER TABLE t ADD CONSTRAINT t_ck CHECK (n >= 0)",
    );
    auto(&core, "alice", "CREATE TABLE u (id BIGINT PRIMARY KEY)");
    auto(&core, "alice", "CREATE VIEW vw AS SELECT id FROM t");
    for i in 1..=3 {
        auto(
            &core,
            "alice",
            &format!(
                "INSERT INTO t (id, code, n) VALUES ({i}, 'c{i}', {i}) USING OPERATION_ID 'a-{i}'"
            ),
        );
    }
    for i in 1..=2 {
        auto(
            &core,
            "alice",
            &format!("INSERT INTO u (id) VALUES ({i}) USING OPERATION_ID 'au-{i}'"),
        );
    }
    if with_bob {
        for i in 10..=14 {
            auto(
                &core,
                "bob",
                &format!("INSERT INTO t (id, code, n) VALUES ({i}, 'b{i}', {i}) USING OPERATION_ID 'b-{i}'"),
            );
        }
    }
    (core, CleanupGuard(path))
}

fn step<'a>(
    core: &'a EngineCore,
    tenant: &str,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<String, String> {
    match core.execute_sql_in_txn(&ctx(tenant), s, t, sql) {
        Ok(out) => Ok(format!("{out:?}")),
        Err(e) => Err(format!("{}: {e}", e.wire_code())),
    }
}

/// 観測: 各文の応答、Tx の最終状態、COMMIT の応答、COMMIT 後の alice の表の行。
#[derive(Debug, PartialEq)]
struct Run {
    steps: Vec<Result<String, String>>,
    failed: bool,
    commit: Result<String, String>,
    after: Vec<Result<String, &'static str>>,
}

const PROBES: [&str; 3] = ["SELECT id FROM t", "SELECT id FROM u", "SELECT id FROM vw"];

fn observe(core: &EngineCore, tenant: &str, ddls: &[&str], in_tx: bool, stmts: &[&str]) -> Run {
    let mut s = ddl_session();
    if !in_tx {
        for d in ddls {
            auto(core, tenant, d);
        }
    }
    let mut t = core.new_session_transaction();
    step(core, tenant, &mut s, &mut t, "BEGIN").expect("begin");
    if in_tx {
        for d in ddls {
            step(core, tenant, &mut s, &mut t, d).unwrap_or_else(|e| panic!("{d}: {e}"));
        }
    }
    let steps = stmts
        .iter()
        .map(|q| step(core, tenant, &mut s, &mut t, q))
        .collect();
    let failed = t.status() == TransactionStatus::Failed;
    let commit = step(core, tenant, &mut s, &mut t, "COMMIT");
    let after = PROBES
        .iter()
        .map(|q| {
            core.execute_sql_in_session(&ctx(tenant), &mut SessionState::default(), q)
                .map(|o| format!("{o:?}"))
                .map_err(|e| e.wire_code())
        })
        .collect();
    Run {
        steps,
        failed,
        commit,
        after,
    }
}

const SCROLL_SCRIPT: [&str; 8] = [
    "DECLARE c SCROLL CURSOR FOR SELECT id FROM t ORDER BY id",
    "FETCH 1 FROM c",
    "FETCH ABSOLUTE 3 FROM c",
    "MOVE BACKWARD 1 FROM c",
    "FETCH NEXT FROM c",
    "FETCH ALL FROM c",
    "MOVE ABSOLUTE 1 FROM c",
    "CLOSE c",
];

const FORMS: [&str; 6] = [
    "DECLARE c CURSOR FOR SELECT id FROM t",
    "DECLARE c CURSOR FOR SELECT id FROM vw",
    "DECLARE c CURSOR FOR SELECT COUNT(*) AS n FROM t",
    "DECLARE c CURSOR FOR SELECT t.id FROM t JOIN u ON t.id = u.id",
    "DECLARE c CURSOR FOR SELECT id FROM t UNION SELECT id FROM u",
    "DECLARE c CURSOR FOR SELECT id FROM nope",
];

const ACCEPTED_DDLS: [&[&str]; 6] = [
    &["CREATE TABLE w (id BIGINT PRIMARY KEY, x TEXT)"],
    &["ALTER TABLE t ADD COLUMN extra TEXT"],
    &["ALTER TABLE t DROP CONSTRAINT t_ck"],
    &["DROP TABLE u"],
    &["DROP VIEW vw"],
    &["CREATE VIEW vw2 AS SELECT id FROM t"],
];

#[test]
fn cursors_declared_after_ddl_match_the_oracle() {
    for (i, ddls) in ACCEPTED_DDLS.iter().enumerate() {
        let mut scripts: Vec<Vec<String>> =
            vec![SCROLL_SCRIPT.iter().map(|q| q.to_string()).collect()];
        for f in FORMS {
            scripts.push(vec![f.into(), "FETCH ALL FROM c".into(), "CLOSE c".into()]);
            scripts.push(vec![
                f.replace("CURSOR", "NO SCROLL CURSOR"),
                "FETCH 2 FROM c".into(),
                "MOVE FORWARD ALL FROM c".into(),
                "CLOSE c".into(),
            ]);
        }
        for (j, sc) in scripts.iter().enumerate() {
            let sc: Vec<&str> = sc.iter().map(String::as_str).collect();
            let (tx_core, _g1) = world(&format!("sql4337-tx-{i}-{j}"), false);
            let (or_core, _g2) = world(&format!("sql4337-or-{i}-{j}"), false);
            let got = observe(&tx_core, "alice", ddls, true, &sc);
            let want = observe(&or_core, "alice", ddls, false, &sc);
            // オラクルの COMMIT 後の状態は DDL を先に確定済みなので、Tx 側と同じになる。
            if got.failed {
                // 失敗した Tx は ROLLBACK になり、COMMIT 後の状態はオラクル（DDL 確定済み）と異なる。
                assert_eq!(
                    (&got.steps, got.failed),
                    (&want.steps, want.failed),
                    "{ddls:?} {sc:?}"
                );
            } else {
                assert_eq!(got, want, "{ddls:?} {sc:?}");
            }
        }
        // 受理側の絶対値: 表を読むカーソルは行を返す（DROP TABLE u 以外）。
        let (tx_core, _g3) = world(&format!("sql4337-abs-{i}"), false);
        let got = observe(&tx_core, "alice", ddls, true, &SCROLL_SCRIPT);
        assert!(
            got.steps.iter().all(Result::is_ok),
            "{ddls:?}: {:?}",
            got.steps
        );
    }
}

#[test]
fn cursor_after_ddl_over_a_dropped_relation_is_undefined_like_the_oracle() {
    for (ddl, q) in [
        ("DROP TABLE u", "DECLARE c CURSOR FOR SELECT id FROM u"),
        ("DROP VIEW vw", "DECLARE c CURSOR FOR SELECT id FROM vw"),
    ] {
        let (a, _g1) = world("sql4337-gone-tx", false);
        let (b, _g2) = world("sql4337-gone-or", false);
        let sc = [q, "FETCH ALL FROM c"];
        let got = observe(&a, "alice", &[ddl], true, &sc);
        let want = observe(&b, "alice", &[ddl], false, &sc);
        // Tx は失敗して ROLLBACK になるため、COMMIT 後の状態はオラクル（DDL 確定済み）と異なる。
        assert_eq!(
            (&got.steps, got.failed),
            (&want.steps, want.failed),
            "{ddl}"
        );
        assert!(
            matches!(&got.steps[0], Err(e) if e.starts_with("42P01")),
            "{:?}",
            got.steps
        );
    }
}

#[test]
fn cursor_declared_before_ddl_is_closed_with_the_fixed_message() {
    for ddls in ACCEPTED_DDLS {
        for motion in ["FETCH ALL FROM c", "MOVE FORWARD 1 FROM c"] {
            let (core, _g) = world("sql4337-before", false);
            let mut s = ddl_session();
            let mut t = core.new_session_transaction();
            step(&core, "alice", &mut s, &mut t, "BEGIN").unwrap();
            step(
                &core,
                "alice",
                &mut s,
                &mut t,
                "DECLARE c SCROLL CURSOR FOR SELECT id FROM t",
            )
            .unwrap();
            for d in ddls {
                step(&core, "alice", &mut s, &mut t, d).unwrap();
            }
            let got = step(&core, "alice", &mut s, &mut t, motion);
            assert_eq!(got, Err(GATE.to_string()), "{ddls:?} {motion}");
            assert_eq!(t.status(), TransactionStatus::Failed);
            step(&core, "alice", &mut s, &mut t, "ROLLBACK").unwrap();
            assert_eq!(
                observe(&core, "alice", &[], false, &["SELECT id FROM t"]).after,
                observe(
                    &world("sql4337-seed", false).0,
                    "alice",
                    &[],
                    false,
                    &["SELECT id FROM t"]
                )
                .after,
            );
        }
    }
}

#[test]
fn rollback_to_after_ddl_over_declared_cursor_is_closed_and_missing_name_is_34000() {
    let (core, _g) = world("sql4337-rbto", false);
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    step(&core, "alice", &mut s, &mut t, "BEGIN").unwrap();
    step(
        &core,
        "alice",
        &mut s,
        &mut t,
        "ALTER TABLE t DROP CONSTRAINT t_ck",
    )
    .unwrap();
    step(
        &core,
        "alice",
        &mut s,
        &mut t,
        "DECLARE c SCROLL CURSOR FOR SELECT id FROM t",
    )
    .unwrap();
    step(&core, "alice", &mut s, &mut t, "SAVEPOINT s1").unwrap();
    step(
        &core,
        "alice",
        &mut s,
        &mut t,
        "ALTER TABLE t ADD COLUMN extra TEXT",
    )
    .unwrap();
    step(&core, "alice", &mut s, &mut t, "ROLLBACK TO SAVEPOINT s1").unwrap();
    // 版が進んだ個体は閉じる（過剰拒否）。不在の名前は先に `34000`。
    let missing = step(&core, "alice", &mut s, &mut t, "FETCH ALL FROM zz");
    assert!(
        matches!(&missing, Err(e) if e.starts_with("34000")),
        "{missing:?}"
    );
    step(&core, "alice", &mut s, &mut t, "ROLLBACK TO SAVEPOINT s1").unwrap();
    assert_eq!(
        step(&core, "alice", &mut s, &mut t, "FETCH ALL FROM c"),
        Err(GATE.to_string())
    );
}

// tracked: #3533, #3534, #4339
// intentional: docs/design/explicit-transaction.md
#[test]
fn closed_forms_stay_fixed_message_0a000() {
    // removed（改名先が確定済みの RENAME TO。意図的な拒否）・guarded・WITH HOLD。受け皿: #3533・#3534。
    let cases: [(&[&str], &str); 4] = [
        // intentional: docs/design/explicit-transaction.md
        (
            &["DROP TABLE u", "ALTER TABLE t RENAME TO u"],
            "DECLARE c CURSOR FOR SELECT id FROM u",
        ),
        // tracked: #3533
        (
            &["ALTER TABLE t ENABLE ROW LEVEL SECURITY"],
            "DECLARE c CURSOR FOR SELECT id FROM t",
        ),
        // tracked: #3534
        (
            &["ALTER TABLE t DROP CONSTRAINT t_ck"],
            "DECLARE c CURSOR WITH HOLD FOR SELECT id FROM t",
        ),
        // tracked: #4339
        (
            &["CREATE SCHEMA s1"],
            "DECLARE c CURSOR FOR SELECT id FROM t",
        ),
    ];
    for (ddls, decl) in cases {
        let (core, _g) = world("sql4337-closed", false);
        let mut s = ddl_session();
        let mut t = core.new_session_transaction();
        step(&core, "alice", &mut s, &mut t, "BEGIN").unwrap();
        for d in ddls {
            step(&core, "alice", &mut s, &mut t, d).unwrap_or_else(|e| panic!("{d}: {e}"));
        }
        let got = step(&core, "alice", &mut s, &mut t, decl);
        let err = match got {
            Err(e) => e,
            Ok(o) => panic!("{ddls:?} {decl}: accepted {o}"),
        };
        assert!(err.starts_with("0A000"), "{ddls:?} {decl}: {err}");
        assert_eq!(t.status(), TransactionStatus::Failed);
    }
}

#[test]
fn responses_do_not_depend_on_other_tenants_and_uncommitted_ddl_is_invisible() {
    let scripts: [Vec<&str>; 3] = [
        SCROLL_SCRIPT.to_vec(),
        vec![
            "DECLARE c CURSOR FOR SELECT id FROM t",
            "FETCH ALL FROM c",
            "FETCH 1 FROM nope",
        ],
        vec!["DECLARE c CURSOR FOR SELECT id FROM vw", "FETCH ALL FROM c"],
    ];
    for ddls in ACCEPTED_DDLS {
        for sc in &scripts {
            let (with, _g1) = world("sql4337-bob-yes", true);
            let (without, _g2) = world("sql4337-bob-no", false);
            let a = observe(&with, "alice", ddls, true, sc);
            let b = observe(&without, "alice", ddls, true, sc);
            assert_eq!(a, b, "{ddls:?} {sc:?}");
        }
    }
    // alice の Tx の途中、carol と alice の別セッションは確定済みの状態だけを見る。
    let (core, _g) = world("sql4337-vis", true);
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    step(&core, "alice", &mut s, &mut t, "BEGIN").unwrap();
    step(&core, "alice", &mut s, &mut t, "DROP VIEW vw").unwrap();
    step(
        &core,
        "alice",
        &mut s,
        &mut t,
        "CREATE TABLE w (id BIGINT PRIMARY KEY)",
    )
    .unwrap();
    step(
        &core,
        "alice",
        &mut s,
        &mut t,
        "DECLARE c CURSOR FOR SELECT id FROM w",
    )
    .unwrap();
    assert_eq!(
        step(&core, "alice", &mut s, &mut t, "FETCH ALL FROM c").map(|o| o.contains("rows: []")),
        Ok(true)
    );
    for who in ["carol", "alice"] {
        let r = |q: &str| {
            core.execute_sql_in_session(&ctx(who), &mut SessionState::default(), q)
                .map_err(|e| e.wire_code())
                .map(|o| format!("{o:?}"))
        };
        assert!(r("SELECT id FROM vw").is_ok(), "{who}");
        assert_eq!(r("SELECT id FROM w").err(), Some("42P01"), "{who}");
    }
    step(&core, "alice", &mut s, &mut t, "ROLLBACK").unwrap();
}

#[test]
fn resuming_a_portal_after_further_ddl_is_closed_with_the_fixed_message() {
    let (core, _g) = world("sql4337-resume", false);
    let mut s = ddl_session();
    let mut t = core.new_session_transaction();
    step(&core, "alice", &mut s, &mut t, "BEGIN").unwrap();
    step(
        &core,
        "alice",
        &mut s,
        &mut t,
        "ALTER TABLE t ADD COLUMN extra TEXT",
    )
    .unwrap();
    step(
        &core,
        "alice",
        &mut s,
        &mut t,
        "DECLARE c SCROLL CURSOR FOR SELECT id FROM t",
    )
    .unwrap();
    let id = t.cursor_id("c").expect("declared");
    // 版が同じ間は再開できる。
    core.check_cursor_operation_in_txn(
        &ctx("alice"),
        &s,
        &mut t,
        CursorCheck::Resume,
        &CursorTarget {
            name: "c",
            bound: Some(BoundCursor {
                id,
                generation_ok: true,
            }),
        },
    )
    .expect("same view");
    step(
        &core,
        "alice",
        &mut s,
        &mut t,
        "ALTER TABLE t ADD COLUMN extra2 TEXT",
    )
    .unwrap();
    let err = core
        .check_cursor_operation_in_txn(
            &ctx("alice"),
            &s,
            &mut t,
            CursorCheck::Resume,
            &CursorTarget {
                name: "c",
                bound: Some(BoundCursor {
                    id,
                    generation_ok: true,
                }),
            },
        )
        .expect_err("stale view must be rejected");
    assert_eq!(format!("{}: {err}", err.wire_code()), GATE);
}

/// 別テナントの主体からの `FETCH`／`MOVE` は、DDL 済みの Tx でも版照合より先に主体照合で
/// 不在のカーソルと同じ `34000` になる（held カーソルの存在を漏らさない）。
#[test]
fn foreign_tenant_motion_on_a_held_cursor_after_ddl_is_34000_like_absent() {
    let path = unique_db_path("sql4337-held-foreign");
    let _g = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    // WITH HOLD は既定で受理される（#4427）ので、テスト用の有効化は要らない。
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    auto(&core, "alice", "CREATE TABLE t (id BIGINT PRIMARY KEY)");
    auto(&core, "bob", "CREATE TABLE tb (id BIGINT PRIMARY KEY)");
    let mut sa = ddl_session();
    let mut t = core.new_session_transaction();
    for sql in [
        "BEGIN",
        "DECLARE hc SCROLL CURSOR WITH HOLD FOR SELECT id FROM t",
        "COMMIT",
    ] {
        step(&core, "alice", &mut sa, &mut t, sql).unwrap();
    }
    let norm = |e: String, n: &str| e.replace(n, "N");
    for verb in ["FETCH NEXT FROM", "MOVE NEXT FROM"] {
        let mut run = |name: &str| {
            let mut sb = ddl_session();
            step(&core, "bob", &mut sb, &mut t, "BEGIN").unwrap();
            step(
                &core,
                "bob",
                &mut sb,
                &mut t,
                "ALTER TABLE tb ADD COLUMN x TEXT",
            )
            .unwrap();
            let e = step(&core, "bob", &mut sb, &mut t, &format!("{verb} {name}")).unwrap_err();
            step(&core, "bob", &mut sb, &mut t, "ROLLBACK").unwrap();
            e
        };
        let held = run("hc");
        assert!(held.starts_with("34000"), "{verb}: {held}");
        assert_eq!(norm(held, "hc"), norm(run("nope"), "nope"), "{verb}");
    }
}
