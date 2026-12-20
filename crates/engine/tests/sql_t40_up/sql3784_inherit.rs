//! 作り直したオブジェクトが旧オブジェクトの状態（ACL・所有者・トリガ・ポリシー・RLS・行）を引き継がないこと、
//! 束縛ロール別の SQLSTATE が作り直しの前後で基準の世界と一致すること、型に ACL が無いこと
//! （SQL-80 のポインタ、Issue #3784）。比較対象の世界は、同じ DDL を autocommit で先に確定させた世界。

use engine::sql::mode::SessionState;

use crate::sql3736_txn_merge::ctx;
use crate::sql3737_txn_update_delete_triggers::{auto, ddl_session};
use crate::sql3782_common::{step_ok, tag, Worlds};

/// 束縛ロール（DDL 権限なし。付与されたものだけ使える）。
pub(crate) fn role(id: u64) -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant("alice"));
    s.bind_role_ids(id, id);
    s
}

/// 束縛ロール（DDL 権限つき。`ACL` を引かない運用者側）。
pub(crate) fn ddl_role(id: u64) -> SessionState {
    let mut s = role(id);
    s.allow_ddl();
    s
}

pub(crate) const RB: u64 = 2;
const RC: u64 = 3;

const SETUP: &[&str] = &[
    "CREATE ROLE ra",
    "CREATE ROLE rb",
    "CREATE ROLE rc",
    "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)",
    "INSERT INTO t (id, v) VALUES (1, 10)",
    "CREATE TABLE b (id INTEGER PRIMARY KEY)",
    "INSERT INTO b (id) VALUES (7)",
    "CREATE VIEW vw AS SELECT id FROM b",
    "CREATE SEQUENCE sq START 5",
    "CREATE TABLE p (id INTEGER PRIMARY KEY, n BIGINT)",
    "GRANT SELECT, INSERT ON t TO rb",
    "GRANT SELECT ON vw TO rb",
    "GRANT USAGE ON SEQUENCE sq TO rb",
    "GRANT SELECT, INSERT ON p TO rb",
    "GRANT SELECT, INSERT ON p TO rc",
];

const SEQ_INSERT: &str = "INSERT INTO p (id, n) VALUES (1, nextval('sq')) RETURNING n";
const DENIED: &str = "42501: permission denied for relation";
const DENIED_SEQ: &str = "42501: permission denied";

struct Kind {
    label: &'static str,
    ddl: &'static [&'static str],
    stmt: &'static str,
    /// 付与済みのロールの作り直し前の応答。
    before_granted: &'static str,
    /// 作り直し後の、付与済み・未付与の両ロールの応答（旧 ACL を引き継がないので同じ）。
    after: &'static str,
}

const KINDS: &[Kind] = &[
    Kind {
        label: "table",
        ddl: &[
            "DROP TABLE t",
            "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)",
        ],
        stmt: "SELECT id FROM t",
        before_granted: "ok SELECT 1 [1]",
        after: DENIED,
    },
    Kind {
        label: "view",
        ddl: &["DROP VIEW vw", "CREATE VIEW vw AS SELECT id FROM b"],
        stmt: "SELECT id FROM vw",
        before_granted: "ok SELECT 1 [7]",
        after: DENIED,
    },
    Kind {
        label: "sequence",
        ddl: &["DROP SEQUENCE sq", "CREATE SEQUENCE sq START 100"],
        stmt: SEQ_INSERT,
        before_granted: "ok Returning",
        after: DENIED_SEQ,
    },
    Kind {
        label: "index-over-dropped-view-name",
        ddl: &["DROP VIEW vw", "CREATE INDEX vw ON b (id)"],
        stmt: "SELECT id FROM vw",
        before_granted: "ok SELECT 1 [7]",
        after: "42P01: undefined table: vw",
    },
];

/// 旧 ACL で付与されたロール・付与の無いロールの SQLSTATE が、作り直しの前後とも基準の世界と一致する。
/// 作り直した後は両者が同じ応答（旧オブジェクトの有無・旧 ACL を区別させない）で、旧 ACL は効かない（P0）。
#[test]
fn old_acl_does_not_reach_a_recreated_object() {
    for k in KINDS {
        let before = Worlds::new(&format!("sql3784-inh-b-{}", k.label), SETUP, &[]);
        let w = Worlds::new(&format!("sql3784-inh-a-{}", k.label), SETUP, k.ddl);
        // 作り直しの前: 付与済みは通り、未付与は拒否。
        assert_eq!(
            before.oracle_run(&mut role(RB), &[k.stmt]),
            [k.before_granted],
            "{} before rb",
            k.label
        );
        let c = before.oracle_run(&mut role(RC), &[k.stmt]);
        assert!(c[0].starts_with("42501"), "{} before rc: {c:?}", k.label);
        // 作り直しの後（Tx に積む世界と基準の世界の一致、絶対値）。
        for id in [RB, RC] {
            let oracle = w.oracle_run(&mut role(id), &[k.stmt]);
            let stacked = w.stacked_split(&mut ddl_session(), &mut role(id), k.ddl, &[k.stmt]);
            assert_eq!(oracle, stacked, "{} role {id}", k.label);
            assert_eq!(stacked, [k.after], "{} role {id}", k.label);
        }
    }
}

/// COMMIT の後に別セッション（autocommit）から見ても、旧 ACL・旧行は戻らない（基準の世界と一致）。
#[test]
fn old_acl_and_rows_do_not_return_after_commit() {
    for k in KINDS {
        let w = Worlds::new(&format!("sql3784-inh-c-{}", k.label), SETUP, k.ddl);
        let core = &w.stacked;
        let mut owner = ddl_session();
        let mut t = core.new_session_transaction();
        step_ok(core, &mut owner, &mut t, "BEGIN");
        for q in k.ddl {
            step_ok(core, &mut owner, &mut t, q);
        }
        step_ok(core, &mut owner, &mut t, "COMMIT");
        for id in [RB, RC] {
            let got = tag(&core.execute_sql_in_session(&ctx("alice"), &mut role(id), k.stmt));
            let want = tag(&w
                .oracle
                .execute_sql_in_session(&ctx("alice"), &mut role(id), k.stmt));
            assert_eq!(got, want, "{} role {id}", k.label);
            assert_eq!(got, k.after, "{} role {id}", k.label);
        }
    }
    // 旧表の行は戻らない（新しい表は空）。
    let ddl = KINDS[0].ddl;
    let w = Worlds::new("sql3784-inh-rows", SETUP, ddl);
    let core = &w.stacked;
    let mut owner = ddl_session();
    let mut t = core.new_session_transaction();
    for q in std::iter::once(&"BEGIN")
        .chain(ddl.iter())
        .chain([&"COMMIT"])
    {
        step_ok(core, &mut owner, &mut t, q);
    }
    let r =
        tag(&core.execute_sql_in_session(&ctx("alice"), &mut ddl_session(), "SELECT id FROM t"));
    assert_eq!(r, "ok SELECT 0 []");
}

/// 旧オブジェクトの所有者は、別の主体が作り直したオブジェクトの所有者ではない。
#[test]
fn old_owner_is_not_the_owner_of_a_recreated_table() {
    let ddl = [
        "DROP TABLE o",
        "CREATE TABLE o (id INTEGER PRIMARY KEY, v INTEGER)",
    ];
    let w = Worlds::new(
        "sql3784-owner",
        &["CREATE ROLE ra", "CREATE ROLE rb", "CREATE ROLE rc"],
        &[],
    );
    for core in [&w.oracle, &w.stacked] {
        auto(
            core,
            "alice",
            &mut ddl_role(1),
            "CREATE TABLE o (id INTEGER PRIMARY KEY, v INTEGER)",
        );
    }
    let q = "SELECT id FROM o";
    // 旧所有者（ID 1）は作り直し前は読める。
    assert_eq!(w.oracle_run(&mut role(1), &[q]), ["ok SELECT 0 []"]);
    for core in [&w.oracle] {
        for d in ddl {
            auto(core, "alice", &mut ddl_role(RC), d);
        }
    }
    let oracle = w.oracle_run(&mut role(1), &[q]);
    let stacked = w.stacked_split(&mut ddl_role(RC), &mut role(1), &ddl, &[q]);
    assert_eq!(oracle, stacked);
    assert_eq!(stacked, [DENIED]);
    // 新しい作成者（ID 3）は読める。
    let stacked = w.stacked_split(&mut ddl_role(RC), &mut role(RC), &ddl, &[q]);
    assert_eq!(stacked, w.oracle_run(&mut role(RC), &[q]));
    assert_eq!(stacked, ["ok SELECT 0 []"]);
}

const TRIGGER_SETUP: &[&str] = &[
    "CREATE TABLE audit (tg TEXT)",
    "CREATE TABLE tt (id INTEGER PRIMARY KEY, x INTEGER)",
    "ALTER TABLE tt ENABLE ROW LEVEL SECURITY",
    "CREATE POLICY pol ON tt FOR INSERT WITH CHECK (x > 0)",
];
const TRIGGER_DDL: &[&str] = &[
    "DROP TABLE tt",
    "CREATE TABLE tt (id INTEGER PRIMARY KEY, x INTEGER)",
];

/// 旧表のポリシー・RLS の有効化は新しい表に適用されない（`public` の表にはトリガを付けられないため、
/// 旧トリガが新しい表で発火する経路は作れない。下の `triggers_cannot_survive_a_public_recreate` で固定）。
#[test]
fn old_trigger_policy_and_rls_do_not_apply_to_the_recreated_table() {
    let before = Worlds::new("sql3784-trg-b", TRIGGER_SETUP, &[]);
    let w = Worlds::new("sql3784-trg-a", TRIGGER_SETUP, TRIGGER_DDL);
    let stmts = [
        "INSERT INTO tt (id, x) VALUES (1, -1)",
        "SELECT tg FROM audit",
        "SELECT x FROM tt",
    ];
    // 作り直し前は、ポリシーが負の値を拒否する（有効だったことの確認）。
    let b = before.oracle_run(&mut ddl_session(), &stmts[..1]);
    assert!(!b[0].starts_with("ok"), "{b:?}");
    let oracle = w.oracle_run(&mut ddl_session(), &stmts);
    let stacked = w.stacked_run(&mut ddl_session(), TRIGGER_DDL, &stmts);
    assert_eq!(oracle, stacked);
    assert_eq!(
        stacked,
        ["ok INSERT 1", "ok SELECT 0 []", "ok SELECT 1 [-1]"]
    );
}

/// 型には ACL が無い（`GRANT ... ON TYPE` は未対応で `0A000`）。同じ Tx で `DROP TYPE` → `CREATE TYPE` しても、
/// 引き継ぐ旧 USAGE が存在せず、新しい型は基準の世界と同じ応答で使える。
// tracked: #4335
#[test]
fn type_has_no_acl_to_inherit_and_recreated_type_matches_the_oracle() {
    let setup = [
        "CREATE ROLE ra",
        "CREATE ROLE rb",
        "CREATE TYPE m AS ENUM ('a', 'b')",
    ];
    let ddl = ["DROP TYPE m", "CREATE TYPE m AS ENUM ('x', 'y')"];
    let w = Worlds::new("sql3784-type", &setup, &ddl);
    let grant = "GRANT USAGE ON TYPE m TO rb";
    let r = w.oracle_run(&mut ddl_role(1), &[grant]);
    assert_eq!(
        r,
        ["0A000: feature not supported: GRANT/REVOKE on this object type is not supported yet"]
    );
    let stmts = [
        "CREATE TABLE tm (id INTEGER PRIMARY KEY, c m)",
        "INSERT INTO tm (id, c) VALUES (1, 'x')",
        "INSERT INTO tm (id, c) VALUES (2, 'a')",
    ];
    for bound in [true, false] {
        let mk = || if bound { ddl_role(1) } else { ddl_session() };
        let (mut a, mut b) = (mk(), mk());
        let oracle = w.oracle_run(&mut a, &stmts);
        let stacked = w.stacked_run(&mut b, &ddl, &stmts);
        assert_eq!(oracle, stacked);
        assert_eq!(stacked[1], "ok INSERT 1");
        assert!(
            stacked[2].starts_with("22P02") || stacked[2].starts_with("22"),
            "{stacked:?}"
        );
    }
}

/// 作り直した SEQUENCE は START から始まり、表は旧行・旧列を持たず、UPDATE・DELETE・TRUNCATE の件数が固定される。
#[test]
fn recreated_objects_start_fresh_with_absolute_values() {
    let ddl = [
        "DROP SEQUENCE sq",
        "CREATE SEQUENCE sq START 100",
        "DROP TABLE t",
        "CREATE TABLE t (id INTEGER PRIMARY KEY, w TEXT DEFAULT 'd')",
    ];
    let w = Worlds::new("sql3784-abs", SETUP, &ddl);
    let stmts = [
        SEQ_INSERT,
        "SELECT n FROM p",
        "INSERT INTO t (id) VALUES (1)",
        "INSERT INTO t (id) VALUES (2)",
        "UPDATE t SET w = 'x'",
        "SELECT w FROM t ORDER BY id",
        "DELETE FROM t WHERE id = 1",
        "TRUNCATE t",
        "SELECT id FROM t",
    ];
    let oracle = w.oracle_run(&mut ddl_session(), &stmts);
    let stacked = w.stacked_run(&mut ddl_session(), &ddl, &stmts);
    assert_eq!(oracle, stacked);
    assert_eq!(stacked[1], "ok SELECT 1 [100]");
    assert_eq!(stacked[2], "ok INSERT 1");
    assert_eq!(stacked[4], "ok UPDATE 2");
    assert_eq!(stacked[5], "ok SELECT 2 [x;x]");
    assert_eq!(stacked[6], "ok DELETE 1");
    assert_eq!(stacked[8], "ok SELECT 0 []");
}

/// 作り直し（表）の後の、カタログを読む形の `CREATE VIEW`（列別名・`WITH CHECK OPTION`・`OR REPLACE`）は受理し、
/// 同じ DDL を先に確定させた世界と結果・SQLSTATE が一致する（Issue #4334）。作り直し後の本文・別名は旧定義の列を見ない。
#[test]
fn catalog_reading_create_view_after_a_recreate_matches_the_oracle() {
    let ddl = [
        "DROP TABLE t",
        "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)",
    ];
    let w = Worlds::new("sql3784-cv", SETUP, &ddl);
    let run = |q: &str| w.stacked_run(&mut ddl_session(), &ddl, &[q]).remove(0);
    let oracle = |q: &str| w.oracle_run(&mut ddl_session(), &[q]).remove(0);
    let forms = [
        "CREATE VIEW fresh (k) AS SELECT id FROM b",
        "CREATE OR REPLACE VIEW fresh AS SELECT id FROM b",
        "CREATE VIEW fresh2 (k, j) AS SELECT id, v FROM t",
        "CREATE VIEW fresh2 (k) AS SELECT id, v FROM t",
        "CREATE VIEW fresh2 (k, j, z) AS SELECT id, v FROM t",
        "CREATE VIEW fresh2 (k, k) AS SELECT id, v FROM t",
        "CREATE VIEW fresh2 AS SELECT id, v FROM t WITH CHECK OPTION",
        "CREATE OR REPLACE VIEW fresh2 (k) AS SELECT id, v FROM t",
        "CREATE VIEW fresh2 AS SELECT id FROM t WHERE v > 0 WITH CHECK OPTION",
        "CREATE VIEW fresh2 (w) AS SELECT w FROM t",
    ];
    for q in forms {
        let (got, want) = (run(q), oracle(q));
        assert_eq!(got, want, "{q}");
        assert!(!got.contains("after DDL"), "{q}: {got}");
    }
    assert_eq!(
        run("CREATE VIEW fresh (k) AS SELECT id FROM b"),
        "ok CreateView"
    );
    assert_eq!(
        run("CREATE VIEW fresh2 (k, j) AS SELECT id, v FROM t"),
        "ok CreateView"
    );
}

/// `public` の表にはトリガを付けられない（旧トリガが作り直した表で発火する経路が無い）。SCHEMA 配下の表の
/// 作り直しは従来どおり閉じたまま（固定文言の `0A000`）。
#[test]
// tracked: #4335
fn triggers_cannot_survive_a_public_recreate() {
    let setup = [
        "CREATE TABLE audit (tg TEXT)",
        "CREATE TABLE tt (id INTEGER PRIMARY KEY, x INTEGER)",
        "CREATE TABLE ob (id INTEGER PRIMARY KEY)",
        "CREATE FUNCTION rec() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$",
        "CREATE SCHEMA s",
        "CREATE TABLE s.st (id INTEGER PRIMARY KEY)",
    ];
    let w = Worlds::new("sql3784-trg-pub", &setup, &[]);
    let r = w.stacked_run(
        &mut ddl_session(),
        &[],
        &["CREATE TRIGGER trg AFTER INSERT ON tt FOR EACH ROW EXECUTE FUNCTION rec()"],
    );
    assert_eq!(
        r,
        ["0A000: feature not supported: triggers on shared public tables are not supported"]
    );
    let r = w.stacked_run(
        &mut ddl_session(),
        &["DROP TABLE s.st"],
        &["CREATE TABLE s.st (id INTEGER PRIMARY KEY)"],
    );
    assert!(r[0].starts_with("0A000"), "{r:?}");
}

/// 種類の違う取り直し（残る拒否）の文言は、対象の種類・名前に依らず同じで、名前を含まない。
// tracked: #4335
#[test]
fn rejected_retake_message_does_not_depend_on_the_target() {
    let w = Worlds::new("sql3784-rej", SETUP, &[]);
    let mut seen = Vec::new();
    for ddl in [
        ["DROP TABLE t", "CREATE VIEW t AS SELECT id FROM b"],
        ["DROP VIEW vw", "CREATE SEQUENCE vw"],
        [
            "DROP SEQUENCE sq",
            "CREATE TABLE sq (id INTEGER PRIMARY KEY)",
        ],
    ] {
        let r = w.stacked_run(&mut ddl_session(), &ddl, &["SELECT id FROM b"]);
        assert!(r[0].starts_with("0A000"), "{ddl:?}: {r:?}");
        seen.push(r[0].clone());
    }
    assert!(seen.iter().all(|m| *m == seen[0]), "{seen:?}");
    assert_eq!(
        seen[0],
        "0A000: not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet"
    );
    for name in ["vw", "sq"] {
        assert!(!seen[0].contains(name), "{seen:?}");
    }
}
