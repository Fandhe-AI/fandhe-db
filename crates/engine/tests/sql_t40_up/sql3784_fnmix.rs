//! 関数の DDL と作り直しが同じ Tx に入ったときの後続文（`RENAME TO` との混在も「旧 ACL が通らない」ことを確かめる）
//! （SQL-80 のポインタ、Issue #3784。PR レビューの P0 指摘）。`renamed_acl_writer` は関数 DDL と同居すると
//! 確定済みカタログの ACL を読むため、旧オブジェクトへの GRANT が新しいオブジェクトへ効かないよう、
//! 後続文は共有 write txn の ACL で判定する（Issue #4350）。旧 ACL のロールは、どの順序・入口でも作り直した関係を読めない。

use crate::sql3737_common::copy_in;
use crate::sql3737_txn_update_delete_triggers::{auto, ctx, ddl_session, ddl_session_for, ext, tx};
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
    "GRANT SELECT, INSERT, UPDATE, DELETE, TRUNCATE ON t TO rb",
    "GRANT SELECT ON vw TO rb",
    "GRANT USAGE ON SEQUENCE sq TO rb",
    "GRANT SELECT, INSERT ON p TO rb",
    "CREATE TABLE ct (id INTEGER PRIMARY KEY, a INTEGER)",
    "INSERT INTO ct (id, a) VALUES (1, 10)",
    "GRANT SELECT (a) ON ct TO rb",
];
const FN: &str =
    "CREATE FUNCTION f() RETURNS INTEGER LANGUAGE plpgsql AS $$ BEGIN RETURN 1; END $$";

const CLOSED: &str = "0A000: not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet";

/// 関数 DDL と作り直しが同居した Tx の簡易・拡張クエリは、ACL を共有 write txn で判定するため、作り直した関係に付与の無い旧 ACL の
/// ロールは基準（同じ DDL を確定させた世界）と同じ `42501`（Issue #4343・#4344）。
const DENIED: &str = "42501: permission denied for relation";
const DENIED_SEQ: &str = "42501: permission denied";
const ABORT: &str =
    "25P02: current transaction is aborted, commands ignored until end of transaction block";
const MISSING_VW: &str = "42P01: undefined table: vw";

struct Form {
    label: &'static str,
    ddl: &'static [&'static str],
    stmt: &'static str,
    /// 関数 DDL が先の順での、旧 ACL のロール `rb` の応答（簡易クエリ・拡張クエリ）。
    first: (&'static str, &'static str),
    /// 関数 DDL が先の順で、DDL の途中（2 つ目の DDL）が閉じる形か。
    first_ddl_closed: bool,
    /// 関数 DDL が後の順での `rb` の応答（簡易クエリ・拡張クエリ）。
    last: (&'static str, &'static str),
}

const FORMS: &[Form] = &[
    Form {
        label: "table-select",
        ddl: &[
            "DROP TABLE t",
            "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)",
        ],
        stmt: "SELECT id FROM t",
        first: (DENIED, DENIED),
        first_ddl_closed: false,
        last: (ABORT, ABORT),
    },
    Form {
        label: "table-insert",
        ddl: &[
            "DROP TABLE t",
            "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)",
        ],
        stmt: "INSERT INTO t (id, v) VALUES (5, 5)",
        first: (DENIED, DENIED),
        first_ddl_closed: false,
        last: (ABORT, ABORT),
    },
    Form {
        label: "view",
        ddl: &["DROP VIEW vw", "CREATE VIEW vw AS SELECT id FROM b"],
        stmt: "SELECT id FROM vw",
        first: (DENIED, DENIED),
        first_ddl_closed: false,
        last: (ABORT, ABORT),
    },
    Form {
        label: "sequence",
        ddl: &["DROP SEQUENCE sq", "CREATE SEQUENCE sq START 100"],
        stmt: "INSERT INTO p (id, n) VALUES (1, nextval('sq'))",
        first: (DENIED_SEQ, DENIED_SEQ),
        first_ddl_closed: false,
        last: (ABORT, ABORT),
    },
    Form {
        label: "index-over-dropped-view-name",
        ddl: &["DROP VIEW vw", "CREATE INDEX vw ON b (id)"],
        stmt: "SELECT id FROM vw",
        first: (MISSING_VW, MISSING_VW),
        first_ddl_closed: false,
        last: (ABORT, ABORT),
    },
    Form {
        label: "column-rename-then-add-same-name",
        ddl: &[
            "ALTER TABLE ct RENAME COLUMN a TO b",
            "ALTER TABLE ct ADD COLUMN a INTEGER",
        ],
        stmt: "SELECT a FROM ct",
        first: (DENIED, DENIED),
        first_ddl_closed: false,
        last: (ABORT, ABORT),
    },
    Form {
        label: "rename-new-name",
        ddl: &["ALTER TABLE t RENAME TO u"],
        stmt: "SELECT id FROM u",
        first: ("ok SELECT 1 [1]", "ok SELECT 1 [1]"),
        first_ddl_closed: false,
        last: (ABORT, "42P01: undefined table: u"),
    },
    Form {
        label: "rename-old-name",
        ddl: &["ALTER TABLE t RENAME TO u"],
        stmt: "SELECT id FROM t",
        first: ("42P01: undefined table: t", "42P01: undefined table: t"),
        first_ddl_closed: false,
        last: (ABORT, ABORT),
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

/// 関数 DDL と作り直し・改名が同居する Tx で、旧 ACL のロールの応答が形ごとの期待値（SQLSTATE と文言）に一致する。
/// 関数 DDL が先の順は、後続文（または 2 つ目の DDL）が固定文言の `0A000`、または名前解決の `42P01`。
/// 関数 DDL が後の順は、その `CREATE FUNCTION` が `0A000` で、後続文は Tx 失敗（`25P02`）。どの形も `ok` にならない。
#[test]
fn function_ddl_mixed_with_recreate_or_rename_never_lets_old_acl_through() {
    for f in FORMS {
        let w = Worlds::new(&format!("sql3784-fnmix-{}", f.label), SETUP, &[]);
        for use_ext in [false, true] {
            let (ddl, got) = observe(&w, f, true, use_ext);
            let want = if use_ext { f.first.1 } else { f.first.0 };
            assert_eq!(got, want, "{} fn-first ext={use_ext}", f.label);
            // 関数 DDL が先の順は、同じ DDL を確定させた世界（基準）の応答と一致する。
            let mut committed: Vec<&str> = vec![FN];
            committed.extend(f.ddl);
            let ow = Worlds::new(&format!("sql3784-fnmix-o-{}", f.label), SETUP, &committed);
            let oracle = ow.oracle_run(&mut role(2), &[f.stmt]);
            assert_eq!(
                oracle.first().map(String::as_str),
                Some(got.as_str()),
                "{} oracle",
                f.label
            );
            if f.first_ddl_closed {
                assert_eq!(ddl.last().map(String::as_str), Some(CLOSED), "{}", f.label);
            } else {
                assert!(
                    ddl.iter().all(|r| r.starts_with("ok")),
                    "{}: {ddl:?}",
                    f.label
                );
            }
            let (ddl, got) = observe(&w, f, false, use_ext);
            let want = if use_ext { f.last.1 } else { f.last.0 };
            assert_eq!(got, want, "{} fn-last ext={use_ext}", f.label);
            assert_eq!(ddl.last().map(String::as_str), Some(CLOSED), "{}", f.label);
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

/// 関数 DDL と表の作り直しが入った Tx で `rb`（旧 ACL あり）が流す形ごとの応答。
/// 文の種類が違っても `ok` にならない（旧 ACL が新しい表へ効かない）。
fn after_fn_and_recreate(q: &str) -> String {
    let w = Worlds::new("sql3784-fnmix-stmts", SETUP, &[]);
    let core = &w.stacked;
    let mut owner = ddl_session();
    let mut sub = role(2);
    let mut t = core.new_session_transaction();
    for d in [
        "BEGIN",
        FN,
        "DROP TABLE t",
        "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)",
    ] {
        step_ok(core, &mut owner, &mut t, d);
    }
    let r = if q.starts_with("COPY") {
        copy_in(core, "alice", &mut sub, &mut t, q)
    } else {
        tag(&tx(core, "alice", &mut sub, &mut t, q))
    };
    let _ = tx(core, "alice", &mut owner, &mut t, "ROLLBACK");
    r
}

/// UPDATE・DELETE・TRUNCATE・EXPLAIN・COPY（両方向）は新しい表に付与が無く `42501`。
/// 旧 ACL は UPDATE・DELETE・TRUNCATE も付与していた（新しい表には効かない）。
#[test]
fn dml_explain_and_copy_are_closed_after_function_ddl_and_recreate() {
    for (q, want) in [
        ("UPDATE t SET v = 1", DENIED),
        ("DELETE FROM t", DENIED),
        ("TRUNCATE t", DENIED),
        ("EXPLAIN SELECT id FROM t", DENIED),
        ("COPY t TO STDOUT", DENIED),
        ("COPY t FROM STDIN\n5\t5\n", DENIED),
    ] {
        assert_eq!(after_fn_and_recreate(q), want, "{q}");
    }
}

/// Tx 制御と `SET ROLE`・`RESET ROLE`（Issue #4354）は通る。`SET`・`SHOW` の許可は `search_path` で確かめる。
#[test]
fn transaction_control_session_variables_and_role_switch_stay_allowed() {
    for (q, want) in [
        ("SAVEPOINT s9", "ok Savepoint"),
        ("SET search_path TO public", "ok Set"),
        ("SHOW search_path", "ok Show"),
        ("SET ROLE rb", "ok SetRole"),
        ("RESET ROLE", "ok SetRole"),
    ] {
        let got = after_fn_and_recreate(q);
        assert!(
            got == want || (want.starts_with("ok") && got.starts_with("ok")),
            "{q}: {got}"
        );
    }
}

/// 関数 DDL だけの Tx（作り直し・改名なし）は、これまでどおり旧 ACL のまま通る（回帰の確認）。
#[test]
fn function_ddl_alone_keeps_working() {
    let w = Worlds::new("sql3784-fnmix-alone", SETUP, &[]);
    let core = &w.stacked;
    let mut owner = ddl_session();
    let mut sub = role(2);
    let mut t = core.new_session_transaction();
    for d in ["BEGIN", FN] {
        step_ok(core, &mut owner, &mut t, d);
    }
    assert_eq!(
        tag(&tx(core, "alice", &mut sub, &mut t, "SELECT id FROM t")),
        "ok SELECT 1 [1]"
    );
    assert_eq!(
        tag(&tx(
            core,
            "alice",
            &mut sub,
            &mut t,
            "INSERT INTO t (id, v) VALUES (5, 5)"
        )),
        "ok INSERT 1"
    );
    let _ = tx(core, "alice", &mut owner, &mut t, "ROLLBACK");
}

/// `ROLLBACK TO` の 2 形。作り直しの前に取った savepoint へ戻すと、作り直しの印は戻り旧定義・旧 ACL のとおり読める
/// （`has_function_ddl` は戻らないため、積み直した作り直しは再び閉じる）。作り直しの後に取った savepoint へ戻しても閉じたまま。
#[test]
fn rollback_to_keeps_the_function_ddl_restriction() {
    let w = Worlds::new("sql3784-fnmix-rb", SETUP, &[]);
    let core = &w.stacked;
    let mut owner = ddl_session();
    let mut sub = role(2);
    let mut t = core.new_session_transaction();
    for d in [
        "BEGIN",
        "SAVEPOINT s0",
        FN,
        "DROP TABLE t",
        "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)",
        "SAVEPOINT s1",
    ] {
        step_ok(core, &mut owner, &mut t, d);
    }
    let read =
        |t: &mut _, sub: &mut SessionState| tag(&tx(core, "alice", sub, t, "SELECT id FROM t"));
    assert_eq!(read(&mut t, &mut sub), DENIED);
    step_ok(core, &mut owner, &mut t, "ROLLBACK TO SAVEPOINT s1");
    assert_eq!(read(&mut t, &mut sub), DENIED);
    step_ok(core, &mut owner, &mut t, "ROLLBACK TO SAVEPOINT s0");
    assert_eq!(read(&mut t, &mut sub), "ok SELECT 1 [1]");
    for d in [
        "DROP TABLE t",
        "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)",
    ] {
        step_ok(core, &mut owner, &mut t, d);
    }
    assert_eq!(read(&mut t, &mut sub), DENIED);
    let _ = tx(core, "alice", &mut owner, &mut t, "ROLLBACK");
}

/// DDL の前に Parse した文を DDL の後に Execute する形、Parse・Describe の段も、旧 ACL の列・型を見せない。
#[test]
fn portal_and_describe_never_show_the_old_acl_after_function_ddl_and_recreate() {
    let w = Worlds::new("sql3784-fnmix-portal", SETUP, &[]);
    let core = &w.stacked;
    let mut owner = ddl_session();
    let sub = role(2);
    let mut t = core.new_session_transaction();
    step_ok(core, &mut owner, &mut t, "BEGIN");
    step_ok(core, &mut owner, &mut t, FN);
    let q = "SELECT id FROM t";
    let before = core
        .parse_sql_prepared_with_declared_in_txn(&sub, &t, q, &[])
        .expect("parse before the recreate");
    for d in [
        "DROP TABLE t",
        "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)",
    ] {
        step_ok(core, &mut owner, &mut t, d);
    }
    // DDL の前の Parse の結果を DDL の後に再利用する形（Bind・Execute）。再 Parse か実行の段で `42501`。
    let refreshed = core.refresh_prepared_in_txn(&sub, &t, &std::sync::Arc::new(before));
    let shown = match &refreshed {
        Err(e) => format!("{}: {e}", e.wire_code()),
        Ok(r) => {
            let mut sub = role(2);
            match core.bind_refreshed_in_txn(&sub, &t, r, &[]) {
                Err(e) => format!("{}: {e}", e.wire_code()),
                Ok(p) => match core.execute_prepared_in_txn(&ctx("alice"), &mut sub, &mut t, r, &p)
                {
                    Ok(_) => "ok".to_string(),
                    Err(e) => format!("{}: {e}", e.wire_code()),
                },
            }
        }
    };
    assert!(shown.starts_with("42501"), "{shown}");
    // DDL の後の Parse（Describe の入口）は、作り直した表に付与の無い旧 ACL のロールを基準と同じ `42501` で拒否する（Issue #4343）。
    let parsed = core.parse_sql_prepared_with_declared_in_txn(&sub, &t, q, &[]);
    let shown = match &parsed {
        Ok(_) => "ok".to_string(),
        Err(e) => format!("{}: {e}", e.wire_code()),
    };
    assert_eq!(shown, DENIED);
    let _ = tx(core, "alice", &mut owner, &mut t, "ROLLBACK");
}

/// 暗黙 Tx（複数文の簡易クエリ）でも、関数 DDL・作り直し・参照が同じメッセージに入ると新しい表を読み、全体が戻る。
#[test]
fn implicit_transaction_message_reads_the_recreated_table_and_rolls_back() {
    let w = Worlds::new("sql3784-fnmix-implicit", SETUP, &[]);
    let core = &w.stacked;
    let mut session = ddl_session();
    let mut t = core.new_session_transaction();
    core.begin_implicit_transaction(&mut t, &session)
        .expect("begin implicit");
    let mut got = Vec::new();
    for q in [
        FN,
        "DROP TABLE t",
        "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)",
        "SELECT id FROM t",
    ] {
        got.push(tag(&tx(core, "alice", &mut session, &mut t, q)));
    }
    t.abort_implicit();
    assert_eq!(
        got.last().map(String::as_str),
        Some("ok SELECT 0 []"),
        "{got:?}"
    );
    // 全体が戻る: 旧表の行が残る。
    assert_eq!(
        w.stacked_run(&mut ddl_session(), &[], &["SELECT id FROM t"]),
        ["ok SELECT 1 [1]"]
    );
}
