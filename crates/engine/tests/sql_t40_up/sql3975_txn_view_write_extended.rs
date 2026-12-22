//! DDL を積んだ Tx の単純形ビューへの `INSERT`・`UPDATE`・`DELETE` の拡張クエリ（SQL-80・TABLE-43 のポインタ、Issue #3975。
//! 設計記録: `docs/design/explicit-transaction.md` の「#3975 の実装記録」）。
//!
//! Describe(S)・Bind 側の Describe(P)・Execute は、ビュー定義・基表スキーマ・INSTEAD OF トリガを共有 write txn から読む。
//! オラクルは「同じ DDL を autocommit で先に確定させた世界の、DDL なしの Tx の拡張クエリ」で、Describe の列・Execute の
//! 結果・件数・コマンドタグ・SQLSTATE・文言・Tx の状態・終端後の読みが一致することを固定する。

use std::sync::Arc;

use engine::core::{EngineCore, PreparedSql};
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};

use crate::sql3737_common::brief;
use crate::sql3743_common::{auto, ctx, ok, operator, run, world, World};
use crate::sql3769_common::{built, SETUP};
use crate::sql3974_common::read;

const FIXED: &str = "this statement is not supported after DDL inside a transaction block yet";
const ADD_COLUMN: [&str; 2] = [
    "ALTER TABLE u ADD COLUMN extra TEXT",
    "CREATE VIEW nv AS SELECT id, body, extra FROM u",
];
const ADD_DEFAULT: [&str; 2] = [
    "ALTER TABLE u ADD COLUMN d TEXT DEFAULT 'z'",
    "CREATE VIEW nd AS SELECT id, body, d FROM u",
];
const CHECK_OPTION: [&str; 1] =
    ["CREATE VIEW wco AS SELECT id, body FROM u WHERE id > 1 WITH CHECK OPTION"];
const ALIASED: [&str; 1] = ["CREATE VIEW va (k, b) AS SELECT id, body FROM u"];
const OTHER_TABLE: [&str; 1] = ["CREATE TABLE z (id BIGINT PRIMARY KEY)"];
const DROP_TABLE: [&str; 1] = ["DROP TABLE w"];
const NEW_INDEX: [&str; 1] = ["CREATE INDEX u_body ON u (body)"];
const READS: [&str; 1] = ["SELECT id, body FROM u ORDER BY id"];

const PLAIN: [&str; 9] = [
    "INSERT INTO vw (id, body) VALUES (10, 'n')",
    "INSERT INTO vw (id, body) VALUES (10, 'n') RETURNING id, body",
    "UPDATE vw SET body = 'x' WHERE id = 1",
    "UPDATE vw SET body = 'x' WHERE id > 1 RETURNING id, body",
    "DELETE FROM vw WHERE id = 2",
    "DELETE FROM vc WHERE id = 3 RETURNING id",
    "INSERT INTO vv (id, body) VALUES (10, 'n')",
    "INSERT INTO mv (id, body) VALUES (10, 'n')",
    "INSERT INTO vw (id, body) VALUES (1, 'dup')",
];

fn fail(e: &SqlSurfaceError) -> String {
    format!("{}: {e}", e.wire_code())
}

/// 拡張クエリの全入口（Describe(S) → 再解決 → Bind → Describe(P) → Execute）を流し、列・結果を 1 行にまとめる。
/// Describe(S)・Describe(P) の列は一致し、Execute の結果列とも一致することをその場で確かめる。
fn ext_full<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    prepared: &Arc<PreparedSql>,
    values: &[Option<Vec<u8>>],
) -> String {
    let ds = match core.describe_prepared_in_txn(s, t, prepared) {
        Ok(d) => d,
        Err(e) => return format!("describe(S) {}", fail(&e)),
    };
    let r = match core.refresh_prepared_in_txn(s, t, prepared) {
        Ok(r) => r,
        Err(e) => return format!("refresh {}", fail(&e)),
    };
    let parsed = match core.bind_refreshed_in_txn(s, t, &r, values) {
        Ok(p) => p,
        Err(e) => return format!("bind {}", fail(&e)),
    };
    let dp = match core.describe_parsed_in_txn(s, t, &parsed) {
        Ok(d) => d,
        Err(e) => return format!("describe(P) {}", fail(&e)),
    };
    assert_eq!(
        ds, dp,
        "Describe(S) and Describe(P) advertise the same columns"
    );
    let out = core.execute_prepared_in_txn(&ctx("alice"), s, t, &r, &parsed);
    if let Ok(engine::sql::SqlOutcome::Query(q)) = &out {
        assert_eq!(ds.as_ref(), Some(&q.columns), "Describe matches Execute");
    }
    if let Ok(engine::sql::SqlOutcome::Returning(o)) = &out {
        assert_eq!(
            ds.as_ref(),
            Some(&o.result.columns),
            "Describe matches Execute"
        );
    }
    format!("{ds:?} | {}", brief(&out))
}

fn parse<'a>(
    core: &'a EngineCore,
    s: &SessionState,
    t: &SessionTransaction<'a>,
    sql: &str,
) -> Result<Arc<PreparedSql>, SqlSurfaceError> {
    core.parse_sql_prepared_with_declared_in_txn(s, t, sql, &[])
        .map(Arc::new)
}

/// 文列を 1 本の Tx で流す。`x:<SQL>` は拡張クエリ（`@@ a,b` でテキスト形式の `$n` 値）、他は簡易クエリ。
/// 各文の出力と Tx の状態を並べる。Tx が開いたままなら巻き戻す。
fn script_x(w: &World, tenant: &str, s: &mut SessionState, steps: &[&str]) -> Vec<String> {
    let mut t = w.core.new_session_transaction();
    let mut out = Vec::new();
    for q in std::iter::once(&"BEGIN").chain(steps.iter()) {
        let line = match q.strip_prefix("x:") {
            Some(rest) => {
                let (sql, vals) = rest.split_once(" @@ ").unwrap_or((rest, ""));
                let values: Vec<Option<Vec<u8>>> = if vals.is_empty() {
                    Vec::new()
                } else {
                    vals.split(',')
                        .map(|v| Some(v.as_bytes().to_vec()))
                        .collect()
                };
                match parse(&w.core, s, &t, sql) {
                    Ok(p) => ext_full(&w.core, s, &mut t, &p, &values),
                    Err(e) => format!("parse {}", fail(&e)),
                }
            }
            None => brief(&run(&w.core, tenant, s, &mut t, q)),
        };
        out.push(format!("{line} [{:?}]", t.status()));
    }
    if t.status() != TransactionStatus::Idle {
        let _ = run(&w.core, tenant, s, &mut t, "ROLLBACK");
    }
    out
}

/// 世界 A（`ddls` を Tx に積む）と世界 B（`ddls` を確定済み）に同じ `rest` を流す。`BEGIN` と DDL の出力は除く。
fn pair_x(
    label: &str,
    ddls: &[&'static str],
    rest: &[&str],
    probes: &[&str],
) -> (Vec<String>, Vec<String>) {
    let a = built(&format!("{label}-a"), &[]);
    let b = built(&format!("{label}-b"), ddls);
    let mut steps_a: Vec<&str> = ddls.to_vec();
    steps_a.extend_from_slice(rest);
    let mut out_a = script_x(&a, "alice", &mut operator("alice"), &steps_a);
    assert!(
        out_a[..=ddls.len()].iter().all(|o| !o.contains("[Failed]")),
        "{out_a:?}"
    );
    out_a.drain(0..=ddls.len());
    let mut out_b = script_x(&b, "alice", &mut operator("alice"), rest);
    out_b.remove(0);
    for p in probes {
        out_a.push(read(&a, "alice", p));
        out_b.push(read(&b, "alice", p));
    }
    (out_a, out_b)
}

fn check(label: &str, ddls: &[&'static str], stmts: &[&str]) {
    for (i, stmt) in stmts.iter().enumerate() {
        let x = format!("x:{stmt}");
        let (a, b) = pair_x(
            &format!("{label}-{i}"),
            ddls,
            &[&x, "SELECT id, body FROM vw ORDER BY id", "COMMIT"],
            &READS,
        );
        assert_eq!(a, b, "{ddls:?} / {stmt}");
    }
}

#[test]
fn plain_forms_match_the_oracle_after_each_ddl() {
    check("x3975-col", &ADD_COLUMN, &PLAIN);
    check("x3975-def", &ADD_DEFAULT, &PLAIN);
    check("x3975-tbl", &OTHER_TABLE, &PLAIN);
    check("x3975-drop", &DROP_TABLE, &PLAIN);
    check("x3975-idx", &NEW_INDEX, &PLAIN);
}

#[test]
fn view_created_in_the_same_tx_and_new_columns_match_the_oracle() {
    check(
        "x3975-nv",
        &ADD_COLUMN,
        &[
            "INSERT INTO nv (id, body, extra) VALUES (10, 'n', 'e') RETURNING id, extra",
            "UPDATE nv SET extra = 'q' WHERE id = 1 RETURNING extra",
            "DELETE FROM nv WHERE extra IS NULL AND id = 3 RETURNING extra",
        ],
    );
    check(
        "x3975-nd",
        &ADD_DEFAULT,
        &[
            "INSERT INTO nd (id, body) VALUES (10, 'n') RETURNING d",
            "UPDATE nd SET d = 'q' WHERE id = 1",
        ],
    );
    // 列別名つきのビューは公開名で列を公告する。
    check(
        "x3975-va",
        &ALIASED,
        &[
            "INSERT INTO va (k, b) VALUES (10, 'n') RETURNING k, b",
            "UPDATE va SET b = 'q' WHERE k = 1 RETURNING k",
            "DELETE FROM va WHERE k = 2 RETURNING b",
        ],
    );
    check(
        "x3975-wco",
        &CHECK_OPTION,
        &[
            "INSERT INTO wco (id, body) VALUES (10, 'n')",
            "INSERT INTO wco (id, body) VALUES (1, 'n')",
            "UPDATE wco SET id = 1 WHERE id = 2",
        ],
    );
}

#[test]
fn parameters_match_the_oracle() {
    for (i, (sql, vals)) in [
        (
            "INSERT INTO vw (id, body) VALUES ($1, $2) RETURNING id, body",
            "10,n",
        ),
        ("UPDATE vw SET body = $1 WHERE id = $2", "x,1"),
        (
            "UPDATE vw SET body = $1 WHERE id = $2 RETURNING id, body",
            "x,1",
        ),
        ("DELETE FROM vw WHERE id = $1 RETURNING id", "2"),
    ]
    .iter()
    .enumerate()
    {
        let x = format!("x:{sql} @@ {vals}");
        let (a, b) = pair_x(&format!("x3975-p{i}"), &ADD_COLUMN, &[&x, "COMMIT"], &READS);
        assert_eq!(a, b, "{sql}");
        assert!(
            !a[0].contains(": ") || a[0].contains("RETURNING"),
            "{sql}: {a:?}"
        );
    }
}

/// DDL の前に Parse した文・Parse の後に 2 つ目の DDL を挟んだ文も、確定済みの世界と同じ結果になる。
fn staged(w: &World, before: &[&str], sql: &str, after: &[&str]) -> Vec<String> {
    let mut s = operator("alice");
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
    for d in before {
        ok(&w.core, "alice", &mut s, &mut t, d);
    }
    let p = parse(&w.core, &s, &t, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    for d in after {
        ok(&w.core, "alice", &mut s, &mut t, d);
    }
    let line = ext_full(&w.core, &mut s, &mut t, &p, &[]);
    let state = format!("{:?}", t.status());
    let _ = run(&w.core, "alice", &mut s, &mut t, "COMMIT");
    vec![
        line,
        state,
        read(w, "alice", READS[0]),
        read(w, "alice", "SELECT id, body FROM vw ORDER BY id"),
    ]
}

#[test]
fn parse_before_the_ddl_and_second_ddl_after_parse_match_the_oracle() {
    for (i, sql) in [
        "INSERT INTO vw (id, body) VALUES (10, 'n') RETURNING id, body",
        "UPDATE vw SET body = 'x' WHERE id > 1 RETURNING id",
        "DELETE FROM vc WHERE id = 3 RETURNING id",
        "INSERT INTO vw (id, body) VALUES (10, 'n')",
    ]
    .iter()
    .enumerate()
    {
        let oracle = built(&format!("s3975-{i}-b"), &ADD_COLUMN);
        let want = staged(&oracle, &[], sql, &[]);
        // DDL の前に Parse する。
        let a = built(&format!("s3975-{i}-a"), &[]);
        assert_eq!(staged(&a, &[], sql, &ADD_COLUMN), want, "early / {sql}");
        // DDL の後に Parse し、その後に 2 つ目の DDL を挟む（基準列の再導出が「cached plan」に化けない）。
        let c = built(&format!("s3975-{i}-c"), &[]);
        assert_eq!(
            staged(
                &c,
                &ADD_COLUMN,
                sql,
                &["ALTER TABLE u ADD COLUMN extra2 TEXT"]
            ),
            staged(
                &built(
                    &format!("s3975-{i}-d"),
                    &[
                        ADD_COLUMN[0],
                        ADD_COLUMN[1],
                        "ALTER TABLE u ADD COLUMN extra2 TEXT"
                    ]
                ),
                &[],
                sql,
                &[]
            ),
            "second ddl / {sql}"
        );
    }
    // 同じ Tx で作ったビューは、2 つ目の DDL の後でも解決できる。
    let sql = "INSERT INTO nv (id, body, extra) VALUES (10, 'n', 'e') RETURNING id, extra";
    let c = built("s3975-nv-a", &[]);
    let out = staged(&c, &ADD_COLUMN, sql, &["CREATE INDEX u_i ON u (body)"]);
    let d = built(
        "s3975-nv-b",
        &[ADD_COLUMN[0], ADD_COLUMN[1], "CREATE INDEX u_i ON u (body)"],
    );
    assert_eq!(out, staged(&d, &[], sql, &[]));
    assert!(out[0].contains("RETURNING Insert 1"), "{out:?}");
}

#[test]
fn absolute_values_are_fixed() {
    let (a, b) = pair_x(
        "x3975-abs",
        &ADD_COLUMN,
        &[
            "x:INSERT INTO nv (id, body, extra) VALUES (10, 'n', 'e') RETURNING id, extra",
            "x:UPDATE vw SET body = 'x' WHERE id > 1",
            "x:DELETE FROM vc WHERE id = 3",
            "x:INSERT INTO vw (id, body) VALUES (1, 'dup')",
        ],
        &READS,
    );
    assert_eq!(a, b);
    assert!(a[0].contains("RETURNING Insert 1 [10,e]"), "{a:?}");
    assert!(a[0].starts_with("Some(["), "{a:?}");
    assert!(a[1].ends_with("| UPDATE 3 [InTransaction]"), "{a:?}");
    assert!(a[2].ends_with("| DELETE 1 [InTransaction]"), "{a:?}");
    assert!(a[3].contains("23505: unique constraint violation"), "{a:?}");
    assert!(a[3].ends_with("[Failed]"), "{a:?}");
    assert_eq!(a[4], "ROWS [1,a;2,b;3,c]");
}

// V4: Describe は書き込み・台帳の記録・世代キャッシュへの登録をしない。
#[test]
fn describe_has_no_side_effects() {
    let w = built("v3975", &[]);
    let mut s = operator("alice");
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
    ok(&w.core, "alice", &mut s, &mut t, ADD_COLUMN[0]);
    let sql = "INSERT INTO vw (id, body) VALUES (10, 'n') RETURNING id USING OPERATION_ID 'desc-1'";
    let p = parse(&w.core, &s, &t, sql).expect("parse");
    for _ in 0..3 {
        assert!(w
            .core
            .describe_prepared_in_txn(&s, &t, &p)
            .expect("S")
            .is_some());
        let r = w.core.refresh_prepared_in_txn(&s, &t, &p).expect("refresh");
        let parsed = w.core.bind_refreshed_in_txn(&s, &t, &r, &[]).expect("bind");
        assert!(w
            .core
            .describe_parsed_in_txn(&s, &t, &parsed)
            .expect("P")
            .is_some());
    }
    assert_eq!(
        brief(&run(
            &w.core,
            "alice",
            &mut s,
            &mut t,
            "SELECT id, body FROM u ORDER BY id"
        )),
        "ROWS [1,a;2,b;3,c]"
    );
    // 台帳に残っていない: 同じ operation_id の Execute が初回として受理される。
    let out = ext_full(&w.core, &mut s, &mut t, &p, &[]);
    assert!(out.contains("RETURNING Insert 1 [10]"), "{out}");
    // 台帳に残ったので、同じ operation_id の再送は再実行されない。
    let again = ext_full(&w.core, &mut s, &mut t, &p, &[]);
    assert!(!again.contains("RETURNING Insert 1 [10]"), "{again}");
    ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK");
    assert_eq!(read(&w, "alice", READS[0]), "ROWS [1,a;2,b;3,c]");
}

#[test]
fn commit_rollback_and_savepoints_match_the_oracle() {
    let ins = "x:INSERT INTO vw (id, body) VALUES (10, 'n') RETURNING id";
    let sel = "SELECT id, body FROM vw ORDER BY id";
    for (name, rest) in [
        ("commit", vec![ins, sel, "COMMIT"]),
        ("rollback", vec![ins, "ROLLBACK"]),
        (
            "sp-after",
            vec![
                "SAVEPOINT s",
                ins,
                "ROLLBACK TO s",
                "x:INSERT INTO vw (id, body) VALUES (11, 'm') RETURNING id",
                sel,
                "COMMIT",
            ],
        ),
    ] {
        let (a, b) = pair_x(&format!("w3975-{name}"), &ADD_COLUMN, &rest, &READS);
        assert_eq!(a, b, "{name}");
    }
    // DDL の前の SAVEPOINT へ戻ると DDL と書き込みが消え、その後は DDL なしの Tx と同じ。
    let a = built("w3975-sp-before-a", &[]);
    let b = built("w3975-sp-before-b", &ADD_COLUMN);
    let tail = [
        ins,
        "ROLLBACK TO s",
        "x:INSERT INTO vw (id, body) VALUES (11, 'm') RETURNING id",
        sel,
        "COMMIT",
    ];
    let mut steps_a = vec!["SAVEPOINT s", ADD_COLUMN[0], ADD_COLUMN[1]];
    steps_a.extend(tail);
    let mut steps_b = vec!["SAVEPOINT s"];
    steps_b.extend(tail);
    let mut out_a = script_x(&a, "alice", &mut operator("alice"), &steps_a);
    out_a.drain(2..4);
    let out_b = script_x(&b, "alice", &mut operator("alice"), &steps_b);
    assert_eq!(out_a, out_b);
    assert_eq!(read(&a, "alice", READS[0]), "ROWS [1,a;2,b;3,c;11,m]");
    // ビュー `nv` は DDL とともに消える。
    let gone = script_x(
        &a,
        "alice",
        &mut operator("alice"),
        &[
            "SAVEPOINT s",
            ADD_COLUMN[0],
            ADD_COLUMN[1],
            "ROLLBACK TO s",
            "x:INSERT INTO nv (id, body) VALUES (20, 'q')",
        ],
    );
    assert!(gone[5].contains("42P01"), "{gone:?}");
}

// V7: Bind の後に同じ Tx で DDL・`ROLLBACK TO` を挟んだ portal は Execute で再 Bind を促される。書き込みは残らない。
// intentional: docs/design/explicit-transaction.md
#[test]
fn portal_bound_before_a_later_ddl_or_rewind_must_be_bound_again() {
    let w = built("p3975", &[]);
    let sql = "INSERT INTO vw (id, body) VALUES (10, 'n') RETURNING id";
    for rewind in [false, true] {
        let mut s = operator("alice");
        let mut t = w.core.new_session_transaction();
        ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
        ok(&w.core, "alice", &mut s, &mut t, "SAVEPOINT sp");
        ok(&w.core, "alice", &mut s, &mut t, ADD_COLUMN[0]);
        let p = parse(&w.core, &s, &t, sql).expect("parse");
        let r = w.core.refresh_prepared_in_txn(&s, &t, &p).expect("refresh");
        let parsed = w.core.bind_refreshed_in_txn(&s, &t, &r, &[]).expect("bind");
        if rewind {
            ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK TO sp");
        } else {
            ok(
                &w.core,
                "alice",
                &mut s,
                &mut t,
                "CREATE INDEX u_i ON u (body)",
            );
        }
        let err = w
            .core
            .execute_prepared_in_txn(&ctx("alice"), &mut s, &mut t, &r, &parsed)
            .expect_err("stale portal");
        assert_eq!(err.wire_code(), "0A000", "rewind={rewind}");
        assert!(err.to_string().contains("bind it again"), "{err}");
        ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK");
        // 新しい Tx で DDL の後に Bind し直すと受理される。
        ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
        ok(&w.core, "alice", &mut s, &mut t, ADD_COLUMN[0]);
        let p2 = parse(&w.core, &s, &t, sql).expect("parse again");
        let line = ext_full(&w.core, &mut s, &mut t, &p2, &[]);
        assert!(
            line.contains("RETURNING Insert 1 [10]"),
            "rewind={rewind}: {line}"
        );
        ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK");
        assert_eq!(read(&w, "alice", READS[0]), "ROWS [1,a;2,b;3,c]");
    }
}

fn tenant_world(label: &str, others: bool) -> World {
    let w = world(label);
    let mut s = operator("alice");
    for q in SETUP {
        auto(&w, "alice", &mut s, q);
    }
    if others {
        for t in ["bob", "carol"] {
            let mut s = operator(t);
            auto(
                &w,
                t,
                &mut s,
                &format!("INSERT INTO u (id, body) VALUES (1, '{t}1'), (2, '{t}2')"),
            );
        }
    }
    w
}

#[test]
fn other_tenants_neither_change_nor_leak_into_describe_or_execute() {
    let steps = [
        ADD_COLUMN[0],
        "x:INSERT INTO vw (id, body) VALUES (10, 'n') RETURNING id, body",
        "x:UPDATE vw SET body = 'x' WHERE id > 1 RETURNING id",
        "x:DELETE FROM vw WHERE id = 1",
        "x:INSERT INTO vv (id, body) VALUES (11, 'n')",
    ];
    let all = tenant_world("t3975-all", true);
    let alone = tenant_world("t3975-alone", false);
    let a = script_x(&all, "alice", &mut operator("alice"), &steps);
    let b = script_x(&alone, "alice", &mut operator("alice"), &steps);
    assert_eq!(a, b);
    assert!(a[2].contains("RETURNING Insert 1 [10,n]"), "{a:?}");
    let q = "SELECT id, body FROM vw ORDER BY id";
    let before: Vec<String> = ["bob", "carol"].iter().map(|t| read(&all, t, q)).collect();
    assert_eq!(before[0], "ROWS [1,bob1;2,bob2]");
    let mut commit = steps.to_vec();
    commit.pop();
    commit.push("COMMIT");
    script_x(&all, "alice", &mut operator("alice"), &commit);
    let after: Vec<String> = ["bob", "carol"].iter().map(|t| read(&all, t, q)).collect();
    assert_eq!(before, after);
}

/// INSTEAD OF トリガを持つビューへの書き込みは、拡張クエリの全段でオラクルと一致する。
/// `RETURNING` つきは、オラクルと同じ固定文言の `0A000`。
// tracked: #3534
#[test]
fn instead_of_triggers_match_the_oracle_in_every_extended_entry() {
    let extra = [
        "CREATE SCHEMA s",
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
        "CREATE FUNCTION f_io() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END $$",
        "CREATE VIEW s.v AS SELECT id, body FROM s.t",
        "CREATE TRIGGER g_i INSTEAD OF INSERT ON s.v FOR EACH ROW EXECUTE FUNCTION f_io()",
        "CREATE TRIGGER g_d INSTEAD OF DELETE ON s.v FOR EACH ROW EXECUTE FUNCTION f_io()",
        "CREATE TRIGGER g_u INSTEAD OF UPDATE ON s.v FOR EACH ROW EXECUTE FUNCTION f_io()",
    ];
    let mut both = extra.to_vec();
    both.push(ADD_COLUMN[0]);
    let w = built("i3975", &extra);
    let o = built("i3975-b", &both);
    for (stmt, accepted) in [
        ("INSERT INTO s.v (id, body) VALUES (1, 'a')", true),
        (
            "INSERT INTO s.v (id, body) VALUES (1, 'a') RETURNING id",
            false,
        ),
        ("UPDATE s.v SET body = 'x' WHERE id = 1", true),
        ("DELETE FROM s.v WHERE id = 1", true),
        ("DELETE FROM s.v WHERE id = 1 RETURNING id", false),
    ] {
        let x = format!("x:{stmt}");
        let out = script_x(&w, "alice", &mut operator("alice"), &[ADD_COLUMN[0], &x]);
        let base = script_x(&o, "alice", &mut operator("alice"), &[&x]);
        assert_eq!(out[2], base[1], "{stmt}");
        assert_eq!(accepted, !out[2].contains("0A000"), "{stmt}: {}", out[2]);
        assert!(!out[2].contains("s.v") && !out[2].contains("g_"), "{stmt}");
        assert_eq!(read(&w, "alice", "SELECT id FROM s.t"), "ROWS []", "{stmt}");
    }
}

// tracked: #4338
// intentional: docs/design/explicit-transaction.md
#[test]
fn unwired_ddl_keeps_extended_view_writes_closed() {
    for (label, ddls) in [
        (
            "renamed",
            vec![
                "ALTER TABLE z RENAME TO z_tmp",
                "ALTER TABLE z_tmp RENAME TO z",
            ],
        ),
        ("schema", vec!["CREATE SCHEMA q"]),
        (
            "policy",
            vec![
                "ALTER TABLE u ENABLE ROW LEVEL SECURITY",
                "CREATE POLICY p ON u FOR SELECT USING (id > 0)",
            ],
        ),
    ] {
        let w = built(
            &format!("u3975-{label}"),
            &["CREATE TABLE z (id BIGINT PRIMARY KEY)"],
        );
        let mut steps = ddls.clone();
        steps.push("x:INSERT INTO vw (id, body) VALUES (10, 'n') RETURNING id");
        let out = script_x(&w, "alice", &mut operator("alice"), &steps);
        let last = out.last().expect("output");
        assert!(last.contains("0A000"), "{label}: {last}");
        assert!(
            last.contains(FIXED) || last.contains("not supported"),
            "{label}: {last}"
        );
        assert!(!last.contains("Some(["), "{label}: {last}");
        assert_eq!(read(&w, "alice", READS[0]), "ROWS [1,a;2,b;3,c]", "{label}");
    }
}

// intentional: docs/design/explicit-transaction.md
#[test]
fn rejections_shared_with_autocommit_match_the_oracle() {
    for (i, stmt) in [
        "INSERT INTO vv (id, body) VALUES (10, 'n')",
        "UPDATE vv SET body = 'x' WHERE id = 1",
        "INSERT INTO mv (id, body) VALUES (10, 'n')",
        "DELETE FROM vw WHERE id IN (SELECT id FROM t)",
    ]
    .iter()
    .enumerate()
    {
        let x = format!("x:{stmt}");
        let (a, b) = pair_x(&format!("r3975-{i}"), &ADD_COLUMN, &[&x], &[]);
        assert_eq!(a, b, "{stmt}");
        assert!(a[0].contains(": "), "{stmt}: {a:?}");
    }
}
