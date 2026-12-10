//! 関数の DDL と作り直しが同じ Tx に入ったときの後続文（`RENAME TO` との混在も「旧 ACL が通らない」ことを確かめる）
//! （SQL-80 のポインタ、Issue #3784。PR レビューの P0 指摘）。`renamed_acl_writer` は関数 DDL と同居すると
//! 確定済みカタログの ACL を読むため、旧オブジェクトへの GRANT が新しいオブジェクトへ効かないよう、
//! 後続文は固定文言の `0A000` で閉じる。どの順序・入口でも `ok` にならない（fail-closed）。

use crate::sql3737_txn_update_delete_triggers::{auto, ddl_session, ddl_session_for, ext, tx};
use crate::sql3782_common::{step_ok, tag, Worlds};
use engine::sql::mode::SessionState;

fn role(id: u64) -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant("alice"));
    s.bind_role_ids(id, id);
    s
}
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
];
const FN: &str =
    "CREATE FUNCTION f() RETURNS INTEGER LANGUAGE plpgsql AS $$ BEGIN RETURN 1; END $$";

const CLOSED: &str = "0A000: not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet";

struct Form {
    label: &'static str,
    ddl: &'static [&'static str],
    stmt: &'static str,
}

const FORMS: &[Form] = &[
    Form {
        label: "table-select",
        ddl: &[
            "DROP TABLE t",
            "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)",
        ],
        stmt: "SELECT id FROM t",
    },
    Form {
        label: "table-insert",
        ddl: &[
            "DROP TABLE t",
            "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)",
        ],
        stmt: "INSERT INTO t (id, v) VALUES (5, 5)",
    },
    Form {
        label: "view",
        ddl: &["DROP VIEW vw", "CREATE VIEW vw AS SELECT id FROM b"],
        stmt: "SELECT id FROM vw",
    },
    Form {
        label: "sequence",
        ddl: &["DROP SEQUENCE sq", "CREATE SEQUENCE sq START 100"],
        stmt: "INSERT INTO p (id, n) VALUES (1, nextval('sq'))",
    },
    Form {
        label: "index-over-dropped-view-name",
        ddl: &["DROP VIEW vw", "CREATE INDEX vw ON b (id)"],
        stmt: "SELECT id FROM vw",
    },
    Form {
        label: "rename-new-name",
        ddl: &["ALTER TABLE t RENAME TO u"],
        stmt: "SELECT id FROM u",
    },
    Form {
        label: "rename-old-name",
        ddl: &["ALTER TABLE t RENAME TO u"],
        stmt: "SELECT id FROM t",
    },
];

/// 1 形・1 順序・1 入口を流し、(DDL の各段の応答, 旧 ACL のロール `rb` の応答) を返す。
fn observe(w: &Worlds, f: &Form, fn_first: bool, use_ext: bool) -> (Vec<String>, String) {
    let core = &w.stacked;
    let mut owner = ddl_session();
    let mut sub = role(2);
    let mut t = core.new_session_transaction();
    step_ok(core, &mut owner, &mut t, "BEGIN");
    if fn_first {
        step_ok(core, &mut owner, &mut t, FN);
    }
    let mut res = Vec::new();
    for d in f.ddl {
        res.push(tag(&tx(core, "alice", &mut owner, &mut t, d)));
    }
    if !fn_first {
        res.push(tag(&tx(core, "alice", &mut owner, &mut t, FN)));
    }
    let r = if use_ext {
        ext(core, "alice", &mut sub, &mut t, f.stmt)
    } else {
        tx(core, "alice", &mut sub, &mut t, f.stmt)
    };
    let out = tag(&r);
    let _ = tx(core, "alice", &mut owner, &mut t, "ROLLBACK");
    (res, out)
}

/// 関数 DDL → 作り直し・改名の順は、後続文が `0A000`（旧 ACL が効いて `ok` にならない）。作り直し・改名の後に
/// `CREATE FUNCTION` する順は、その `CREATE FUNCTION` が `0A000` で、後続文は Tx 失敗（`25P02`）。
/// 簡易クエリ・拡張クエリの両方で、どの形も `ok` にならない。
#[test]
fn function_ddl_mixed_with_recreate_or_rename_never_lets_old_acl_through() {
    for f in FORMS {
        let w = Worlds::new(&format!("sql3784-fnmix-{}", f.label), SETUP, &[]);
        for use_ext in [false, true] {
            let (ddl, got) = observe(&w, f, true, use_ext);
            assert!(
                ddl.iter().all(|r| r.starts_with("ok")),
                "{}: {ddl:?}",
                f.label
            );
            assert!(!got.starts_with("ok"), "{} ext={use_ext}: {got}", f.label);
            assert!(
                got == CLOSED || got.starts_with("42P01"),
                "{} ext={use_ext}: {got}",
                f.label
            );
            if !use_ext && !f.label.starts_with("rename") && !f.label.starts_with("index") {
                assert_eq!(got, CLOSED, "{}", f.label);
            }
            let (ddl, got) = observe(&w, f, false, use_ext);
            assert_eq!(ddl.last().map(String::as_str), Some(CLOSED), "{}", f.label);
            assert!(
                !got.starts_with("ok"),
                "{} fn-last ext={use_ext}: {got}",
                f.label
            );
        }
    }
}

/// 3 テナント: bob・carol の行・定義の有無で、alice の応答（閉じ方）が変わらない。
#[test]
fn function_ddl_mix_closes_the_same_way_with_other_tenants_present() {
    let run = |others: bool| -> Vec<(Vec<String>, String)> {
        let w = Worlds::new(&format!("sql3784-fnmix-t-{others}"), SETUP, &[]);
        if others {
            for tenant in ["bob", "carol"] {
                auto(
                    &w.stacked,
                    tenant,
                    &mut ddl_session_for(tenant),
                    "INSERT INTO t (id, v) VALUES (1, 99) USING OPERATION_ID 'o-fm'",
                );
            }
        }
        FORMS.iter().map(|f| observe(&w, f, true, false)).collect()
    };
    assert_eq!(run(false), run(true));
}
