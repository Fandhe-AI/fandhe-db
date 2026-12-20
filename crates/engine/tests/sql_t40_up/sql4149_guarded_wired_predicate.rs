//! guarded の後続文ゲートを「立っている印がすべて結線済み」の述語へ替えた後も、挙動が従来と同一であることの結合テスト
//! （Issue #4149。SQL-80・SQL-40 のポインタ。設計記録: `docs/design/explicit-transaction.md`「#4149 の実装記録」）。
//! 未結線の種別（結線済みの `Policy`・`Privilege`・`Role`・`Owner`・`Trigger` を除く）・混在・各入口で従来の固定文言の `0A000` になる。評価順
//! （`42501` と `0A000`）・`ROLLBACK TO`・他テナントの有無での一致も固定する。権限だけの Tx の読み取りは Issue #4151 で受理に変わった。

use engine::core::EngineCore;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};

use crate::sql3746_common::{ctx, ddl_session, ext, ext_parse, new_core};
use crate::temp_db::CleanupGuard;

const FIXED: &str = "this statement is not supported after privilege, policy, role or trigger DDL inside a transaction block yet";

fn bound(id: u64, ddl: bool) -> SessionState {
    bound_in("t1", id, ddl)
}

fn bound_in(tenant: &str, id: u64, ddl: bool) -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant(tenant));
    s.bind_role_ids(id, id);
    if ddl {
        s.allow_ddl();
    }
    s
}

/// `t1` に ra・rb・carol と表 `docs`・SCHEMA `sa`（表 `t`・トリガ・関数）。`extra` なら他テナントへ同名のロールと別名の表を足す。
fn world(label: &str, extra: bool) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    let mut op = ddl_session();
    for t in ["t1", "t2", "t3"] {
        if t != "t1" && !extra {
            continue;
        }
        for q in ["CREATE ROLE ra", "CREATE ROLE rb", "CREATE ROLE carol"] {
            core.execute_sql_in_session(&ctx(t), &mut op, q).unwrap();
        }
        let mut ra = if t == "t1" {
            bound_in(t, 1, true)
        } else {
            ddl_session()
        };
        let qs: Vec<String> = if t == "t1" {
            [
                "CREATE TABLE docs (a TEXT)",
                "CREATE TABLE tn (a TEXT)",
                "GRANT SELECT ON docs TO rb",
                "CREATE TABLE td (a TEXT)",
                "ALTER TABLE td OWNER TO rb",
                "CREATE SCHEMA sa",
                "CREATE TABLE sa.t (a TEXT)",
                "CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$",
                "CREATE FUNCTION trg2() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$",
                "CREATE TRIGGER g BEFORE INSERT ON sa.t FOR EACH ROW EXECUTE FUNCTION trg()",
            ]
            .map(String::from)
            .to_vec()
        } else {
            vec![format!("CREATE TABLE other_{t} (a TEXT)")]
        };
        for q in qs {
            if let Err(e) = core.execute_sql_in_session(&ctx(t), &mut ra, &q) {
                panic!("{t}: {q}: {} {e}", e.wire_code());
            }
        }
    }
    (core, g)
}

fn run<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<(), SqlSurfaceError> {
    if sql.starts_with("COPY") {
        core.begin_copy_in_txn(&ctx("t1"), s, t, sql).map(|_| ())
    } else {
        core.execute_sql_in_txn(&ctx("t1"), s, t, sql).map(|_| ())
    }
}

fn ok<'a>(core: &'a EngineCore, s: &mut SessionState, t: &mut SessionTransaction<'a>, sql: &str) {
    if let Err(e) = run(core, s, t, sql) {
        panic!("{sql} must succeed: {} {e}", e.wire_code());
    }
}

/// `0A000` と固定文言（名前を含まない）を確かめ、全文を返す。
fn assert_fixed(r: Result<(), SqlSurfaceError>, what: &str) -> String {
    let e = r.expect_err(&format!("{what} must be rejected"));
    assert_eq!(e.wire_code(), "0A000", "{what}");
    let msg = e.to_string();
    assert!(msg.contains(FIXED), "{what}: {msg}");
    for banned in ["docs", "carol", "dave", "trg", "sa."] {
        assert!(!msg.contains(banned), "{what}: {msg}");
    }
    msg
}

/// 種別ごとの代表の DDL（SCHEMA の USAGE だけの形と、結線済みの `Policy`・`Privilege`・`Role`・`Owner`・`Trigger` は受理側のため含めない）。
const KIND_DDLS: &[&str] = &["DROP FUNCTION trg2"];

const FOLLOWERS: &[&str] = &[
    "SELECT a FROM docs",
    "INSERT INTO docs (a) VALUES ('x')",
    "UPDATE docs SET a = 'y'",
    "DELETE FROM docs",
    "EXPLAIN SELECT a FROM docs",
    "COPY docs TO STDOUT",
    "COPY docs FROM STDIN",
];

/// 未結線の種別（関数）を含む和は、後続文が従来と同じ固定文言の `0A000`。DDL・`SET`/`SHOW` は通る。
// tracked: #4350
#[test]
fn every_kind_and_mixture_keeps_the_fixed_rejection() {
    let (core, _g) = world("sql4149_kinds", false);
    let mut sets: Vec<Vec<&str>> = KIND_DDLS.iter().map(|d| vec![*d]).collect();
    sets.push(vec![
        "ALTER TABLE docs OWNER TO carol",
        "DROP FUNCTION trg2",
    ]);
    sets.push(vec!["DROP FUNCTION trg2", "DROP TRIGGER g ON sa.t"]);
    for ddls in &sets {
        for f in FOLLOWERS {
            let mut s = bound(1, true);
            let mut t = core.new_session_transaction();
            ok(&core, &mut s, &mut t, "BEGIN");
            for d in ddls {
                ok(&core, &mut s, &mut t, d);
            }
            assert_fixed(run(&core, &mut s, &mut t, f), &format!("{ddls:?} / {f}"));
            if !f.starts_with("COPY") {
                assert_eq!(t.status(), TransactionStatus::Failed, "{ddls:?} / {f}");
            }
            let _ = run(&core, &mut s, &mut t, "ROLLBACK");
        }
        // 許可リストの形は従来どおり通る。
        let mut s = bound(1, true);
        let mut t = core.new_session_transaction();
        ok(&core, &mut s, &mut t, "BEGIN");
        for d in ddls {
            ok(&core, &mut s, &mut t, d);
        }
        ok(&core, &mut s, &mut t, "SET statement_timeout = 1000");
        ok(&core, &mut s, &mut t, "SHOW statement_timeout");
        ok(&core, &mut s, &mut t, "CREATE TABLE late (a TEXT)");
        let _ = run(&core, &mut s, &mut t, "ROLLBACK");
    }
}

/// 結線済みの種別どうしの混在は後続文を受理する（固定文言の `0A000` にならない。結果はオラクルと一致する: `sql4345_guarded_mixtures`）。
#[test]
fn wired_kind_mixtures_are_accepted() {
    let (core, _g) = world("sql4149_mixed", false);
    let sets: Vec<Vec<&str>> = vec![
        vec![
            "CREATE ROLE dave",
            "ALTER TABLE docs ENABLE ROW LEVEL SECURITY",
        ],
        vec!["CREATE ROLE dave", "DROP TRIGGER g ON sa.t"],
        vec![
            "GRANT USAGE ON SCHEMA sa TO carol",
            "GRANT SELECT ON docs TO carol",
        ],
        vec![
            "DROP TRIGGER g ON sa.t",
            "ALTER TABLE docs ENABLE ROW LEVEL SECURITY",
        ],
        vec!["DROP TRIGGER g ON sa.t", "GRANT SELECT ON docs TO carol"],
        vec!["DROP TRIGGER g ON sa.t", "CREATE ROLE dave"],
        vec![
            "GRANT SELECT ON docs TO carol",
            "ALTER TABLE docs ENABLE ROW LEVEL SECURITY",
        ],
        vec!["GRANT SELECT ON docs TO carol", "DROP TRIGGER g ON sa.t"],
    ];
    for ddls in &sets {
        for f in ["SELECT a FROM docs", "EXPLAIN SELECT a FROM docs"] {
            let mut s = bound(1, true);
            let mut t = core.new_session_transaction();
            ok(&core, &mut s, &mut t, "BEGIN");
            for d in ddls {
                ok(&core, &mut s, &mut t, d);
            }
            if let Err(e) = run(&core, &mut s, &mut t, f) {
                assert!(
                    !e.to_string().contains(FIXED),
                    "{ddls:?} / {f}: {} {e}",
                    e.wire_code()
                );
            }
            let _ = run(&core, &mut s, &mut t, "ROLLBACK");
        }
    }
}

/// SCHEMA の USAGE だけの Tx は従来どおり受理し、他の結線済みの印が混ざっても受理する。
#[test]
fn schema_usage_only_keeps_its_own_acceptance() {
    let (core, _g) = world("sql4149_usage", false);
    let mut s = bound(1, true);
    let mut t = core.new_session_transaction();
    ok(&core, &mut s, &mut t, "BEGIN");
    ok(&core, &mut s, &mut t, "GRANT USAGE ON SCHEMA sa TO carol");
    ok(&core, &mut s, &mut t, "SELECT a FROM docs");
    ok(&core, &mut s, &mut t, "COPY docs TO STDOUT");
    ok(&core, &mut s, &mut t, "GRANT SELECT ON docs TO carol");
    ok(&core, &mut s, &mut t, "SELECT a FROM docs");
}

/// `ROLLBACK TO` は印の集合ごと戻る。前に立てた印は残り、後の印だけが消える。
#[test]
fn rollback_to_restores_the_set() {
    let (core, _g) = world("sql4149_rollback_to", false);
    // (b) 前: Function（未結線）、後: Policy → 戻しても Function が残り拒否のまま。
    let mut s = bound(1, true);
    let mut t = core.new_session_transaction();
    ok(&core, &mut s, &mut t, "BEGIN");
    ok(&core, &mut s, &mut t, "DROP FUNCTION trg2");
    ok(&core, &mut s, &mut t, "SAVEPOINT sp");
    ok(
        &core,
        &mut s,
        &mut t,
        "ALTER TABLE docs ENABLE ROW LEVEL SECURITY",
    );
    ok(&core, &mut s, &mut t, "ROLLBACK TO sp");
    assert_fixed(run(&core, &mut s, &mut t, "SELECT a FROM docs"), "(b)");
    let _ = run(&core, &mut s, &mut t, "ROLLBACK");
    // (c) 前: SchemaUsage、後: Privilege → 戻すと usage-only の受理形が再び通る。
    let mut s = bound(1, true);
    let mut t = core.new_session_transaction();
    ok(&core, &mut s, &mut t, "BEGIN");
    ok(&core, &mut s, &mut t, "GRANT USAGE ON SCHEMA sa TO carol");
    ok(&core, &mut s, &mut t, "SAVEPOINT sp");
    ok(&core, &mut s, &mut t, "GRANT SELECT ON docs TO carol");
    ok(&core, &mut s, &mut t, "SELECT a FROM docs");
    ok(&core, &mut s, &mut t, "ROLLBACK TO sp");
    ok(&core, &mut s, &mut t, "SELECT a FROM docs");
    let _ = run(&core, &mut s, &mut t, "ROLLBACK");
    // (a) savepoint の後の DDL だけ → 戻すと印は空で通常どおり通る。
    let mut s = bound(1, true);
    let mut t = core.new_session_transaction();
    ok(&core, &mut s, &mut t, "BEGIN");
    ok(&core, &mut s, &mut t, "SAVEPOINT sp");
    ok(&core, &mut s, &mut t, "CREATE ROLE dave");
    ok(&core, &mut s, &mut t, "ROLLBACK TO sp");
    ok(&core, &mut s, &mut t, "SELECT a FROM docs");
}

fn begin_grant(core: &EngineCore) -> (SessionState, SessionTransaction<'_>) {
    let mut s = bound(2, false);
    let mut t = core.new_session_transaction();
    ok(core, &mut s, &mut t, "BEGIN");
    ok(core, &mut s, &mut t, "GRANT SELECT ON td TO ra");
    (s, t)
}

/// 権限だけの Tx の読み取りの判定順（実測。Issue #4151）。ACL の照会が要る主体 rb（表 `td` の所有者）が GRANT を積んだ後、
/// 付与のある表は受理、付与の無い表は `42501`。簡易クエリ・拡張クエリ・COPY とも同じ（ACL は同じ write txn を読む）。
#[test]
fn acl_gate_decides_reads_after_privilege_ddl() {
    let (core, _g) = world("sql4149_order", false);

    // 簡易クエリ。
    let (mut s, mut t) = begin_grant(&core);
    ok(&core, &mut s, &mut t, "SELECT a FROM docs");
    assert_eq!(t.status(), TransactionStatus::InTransaction);
    let e = run(&core, &mut s, &mut t, "SELECT a FROM tn").unwrap_err();
    assert_eq!(e.wire_code(), "42501");
    assert_eq!(t.status(), TransactionStatus::Failed);
    // 拡張クエリ: Parse の段の ACL（`42501`）で Tx は `InTransaction` のまま。付与済みは受理。
    let _ = run(&core, &mut s, &mut t, "ROLLBACK");
    let (mut s, mut t) = begin_grant(&core);
    let e = ext_parse(&core, &mut s, &mut t, "SELECT a FROM tn").unwrap_err();
    assert_eq!(e.wire_code(), "42501");
    assert_eq!(t.status(), TransactionStatus::InTransaction);
    ext(&core, "t1", &mut s, &mut t, "SELECT a FROM docs").expect("granted read");
    assert_eq!(t.status(), TransactionStatus::InTransaction);
    // COPY TO も同じ。
    let _ = run(&core, &mut s, &mut t, "ROLLBACK");
    let (mut s2, mut t2) = begin_grant(&core);
    ok(&core, &mut s2, &mut t2, "COPY docs TO STDOUT");
    let _ = run(&core, &mut s2, &mut t2, "ROLLBACK");
    let (mut s2, mut t2) = begin_grant(&core);
    let e = run(&core, &mut s2, &mut t2, "COPY tn TO STDOUT").unwrap_err();
    assert_eq!(e.wire_code(), "42501");
}

/// 他テナントに同名のロール・表・SCHEMA があっても、応答（SQLSTATE・全文・Tx の状態）は変わらない。
#[test]
fn responses_do_not_depend_on_other_tenants() {
    let (solo, _g1) = world("sql4149_solo", false);
    let (multi, _g2) = world("sql4149_multi", true);
    let observe = |core: &EngineCore| {
        let mut out = Vec::new();
        for d in KIND_DDLS {
            for f in FOLLOWERS {
                let mut s = bound(1, true);
                let mut t = core.new_session_transaction();
                ok(core, &mut s, &mut t, "BEGIN");
                ok(core, &mut s, &mut t, d);
                let m = assert_fixed(run(core, &mut s, &mut t, f), f);
                out.push(format!("{m} [{:?}]", t.status()));
                let _ = run(core, &mut s, &mut t, "ROLLBACK");
            }
        }
        for sel in ["SELECT a FROM docs", "SELECT a FROM tn"] {
            let mut s = bound(2, false);
            let mut t = core.new_session_transaction();
            ok(core, &mut s, &mut t, "BEGIN");
            ok(core, &mut s, &mut t, "GRANT SELECT ON td TO ra");
            let shown = match run(core, &mut s, &mut t, sel) {
                Ok(()) => "ok".to_string(),
                Err(e) => format!("{}: {e}", e.wire_code()),
            };
            out.push(format!("{shown} [{:?}]", t.status()));
        }
        out
    };
    assert_eq!(observe(&solo), observe(&multi));
}
