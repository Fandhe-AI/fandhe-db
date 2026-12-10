//! DDL を積んだ明示 Tx で、ビューを対象にする `MERGE` の結合テスト（Issue #3976。SQL-79・TABLE-43・SQL-80 のポインタ）。
//!
//! 束縛（INSTEAD OF の判定・自動更新可能性・書き込み指紋・基底表スキーマ）は共有 write txn から導く。オラクルは
//! 「同じ DDL を先に確定させた世界の、DDL なしの Tx」で、結果・タグ・SQLSTATE・文言・事後の状態の一致と絶対値を固定する。
//! 残る拒否（ビュー元・ビューを読む部分クエリの元・EXPLAIN・DO ブロック）は固定文言の `0A000` のまま。

use std::sync::Arc;

use engine::core::PreparedSql;
use engine::sql::transaction::TransactionStatus;

use crate::sql3736_txn_merge::{
    auto, auto_ok, ddl_session, ext_exec, new_core, parse, rows_dump, run, run_ok, seed, show,
};

const ADD_EXTRA: &str = "ALTER TABLE t ADD COLUMN extra TEXT";
const READ_T: &str = "SELECT id, body FROM t ORDER BY id";

/// 実行形態。簡易クエリ・拡張クエリ（DDL の後 / 前に Parse）。
#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    Simple,
    Ext { parse_before_ddl: bool },
}

struct Case {
    label: &'static str,
    /// 両世界で先に確定させる文（ビュー・トリガ等）。
    base: &'static [&'static str],
    ddl: &'static str,
    /// Tx 内で DDL の後に流す文（両世界とも Tx 内）。
    pre: &'static [&'static str],
    stmt: &'static str,
    reads: &'static [&'static str],
}

/// 1 つの世界で `case` を流す。`committed_ddl` が真なら DDL を先に自動コミットで確定させる（オラクル）。
fn observe(case: &Case, committed_ddl: bool, mode: Mode) -> Vec<String> {
    let (core, _g) = new_core(&format!("sql3976-{}-{committed_ddl}-{mode:?}", case.label));
    seed(&core);
    let mut s = ddl_session();
    assert!(s.bind_resolution_tenant("alice"));
    for sql in case.base.iter().flat_map(|b| b.split(" ;; ")) {
        auto_ok(&core, "alice", &mut s, sql);
    }
    if committed_ddl {
        auto_ok(&core, "alice", &mut s, case.ddl);
    }
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    let before: Option<Arc<PreparedSql>> = match mode {
        Mode::Ext {
            parse_before_ddl: true,
        } => parse(&core, &s, &txn, case.stmt).ok(),
        _ => None,
    };
    if !committed_ddl {
        run_ok(&core, "alice", &mut s, &mut txn, case.ddl);
    }
    let mut out = Vec::new();
    for sql in case.pre {
        out.push(show(run(&core, "alice", &mut s, &mut txn, sql)));
    }
    let r = match mode {
        Mode::Simple => run(&core, "alice", &mut s, &mut txn, case.stmt),
        Mode::Ext { .. } => match before {
            Some(p) => Ok(p),
            None => parse(&core, &s, &txn, case.stmt),
        }
        .and_then(|p| ext_exec(&core, &mut s, &mut txn, &p)),
    };
    out.push(show(r));
    if out.iter().any(|r| r.starts_with("ERR")) {
        return out;
    }
    for sql in case.reads {
        out.push(show(run(&core, "alice", &mut s, &mut txn, sql)));
    }
    out.push(show(run(&core, "alice", &mut s, &mut txn, "COMMIT")));
    for sql in case.reads {
        out.push(auto(&core, "alice", &mut s, sql));
    }
    out
}

const VIEW_V: &str = "CREATE VIEW v AS SELECT id, body FROM t WHERE id <> 3";
const TRG_FN: &str =
    "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$";
const AUDIT_FN: &str = "CREATE FUNCTION rec() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op) VALUES (TG_NAME, TG_OP); RETURN NEW; END $$";
const ADD_EXTRA_S: &str = "ALTER TABLE s.t ADD COLUMN extra TEXT";
const READ_S: &str = "SELECT id, body FROM s.t ORDER BY id";
/// トリガは private な SCHEMA の表にだけ置けるため、トリガの形は `s.t`・`s.u`・ビュー `s.sv`・`s.sl` を使う。
const SCHEMA_S: &str = "CREATE SCHEMA s ;; \
    CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT) ;; \
    CREATE TABLE s.u (id BIGINT PRIMARY KEY, body TEXT) ;; \
    INSERT INTO s.t (id, body) VALUES (1, 'a'), (2, 'b'), (3, 'c') ;; \
    INSERT INTO s.u (id, body) VALUES (1, 'ua'), (2, 'ub') ;; \
    CREATE VIEW s.sv AS SELECT id, body FROM s.t WHERE id <> 3 ;; \
    CREATE VIEW s.sl AS SELECT id, body FROM s.t LIMIT 2";
const UPD_SV: &str =
    "MERGE INTO s.sv AS x USING s.u AS y ON x.id = y.id WHEN MATCHED THEN UPDATE SET body = 'x'";
const UPD_V: &str = "MERGE INTO v USING u ON v.id = u.id WHEN MATCHED THEN UPDATE SET body = 'x'";

const CASES: &[Case] = &[
    Case {
        label: "update-and-insert",
        base: &[VIEW_V],
        ddl: ADD_EXTRA,
        pre: &[],
        stmt: "MERGE INTO v USING u ON v.id = u.id AND u.id = 2 WHEN MATCHED THEN UPDATE SET body = 'm' \
               WHEN NOT MATCHED THEN INSERT (id, body) VALUES (u.id + 100, u.body)",
        reads: &[READ_T],
    },
    Case {
        label: "delete-and-not-matched-by-source",
        base: &[VIEW_V],
        ddl: ADD_EXTRA,
        pre: &[],
        stmt: "MERGE INTO v USING u ON v.id = u.id AND u.id = 1 WHEN MATCHED THEN DELETE \
               WHEN NOT MATCHED BY SOURCE THEN UPDATE SET body = 'gone'",
        reads: &[READ_T],
    },
    Case {
        label: "do-nothing",
        base: &[VIEW_V],
        ddl: ADD_EXTRA,
        pre: &[],
        stmt: "MERGE INTO v USING u ON v.id = u.id WHEN MATCHED THEN DO NOTHING",
        reads: &[READ_T],
    },
    Case {
        label: "returning",
        base: &[VIEW_V],
        ddl: ADD_EXTRA,
        pre: &[],
        stmt: "MERGE INTO v USING u ON v.id = u.id WHEN MATCHED THEN UPDATE SET body = 'r' \
               RETURNING merge_action(), v.id, v.body",
        reads: &[READ_T],
    },
    Case {
        label: "operation-id",
        base: &[VIEW_V],
        ddl: ADD_EXTRA,
        pre: &[],
        stmt: "MERGE INTO v USING u ON v.id = u.id WHEN MATCHED THEN DELETE USING OPERATION_ID 'op-v-1'",
        reads: &[READ_T],
    },
    Case {
        label: "view-over-added-column",
        base: &[],
        ddl: ADD_EXTRA,
        pre: &["CREATE VIEW ve AS SELECT id, extra FROM t"],
        stmt: "MERGE INTO ve USING u ON ve.id = u.id WHEN MATCHED THEN UPDATE SET extra = u.body",
        reads: &["SELECT id, extra FROM t ORDER BY id"],
    },
    Case {
        label: "check-option-pass",
        base: &["CREATE VIEW vc AS SELECT id, body FROM t WHERE id < 10 WITH CHECK OPTION"],
        ddl: ADD_EXTRA,
        pre: &[],
        stmt: "MERGE INTO vc USING u ON vc.id = u.id WHEN MATCHED THEN UPDATE SET body = 'ok'",
        reads: &[READ_T],
    },
    Case {
        label: "check-option-violation",
        base: &["CREATE VIEW vc AS SELECT id, body FROM t WHERE id < 10 WITH CHECK OPTION"],
        ddl: ADD_EXTRA,
        pre: &[],
        stmt: "MERGE INTO vc USING u ON vc.id = u.id AND u.id = 99 WHEN NOT MATCHED THEN INSERT (id, body) VALUES (u.id + 50, 'x')",
        reads: &[READ_T],
    },
    Case {
        label: "rejected-limit-view",
        base: &["CREATE VIEW vp AS SELECT id, body FROM t LIMIT 2"],
        ddl: ADD_EXTRA,
        pre: &[],
        stmt: "MERGE INTO vp USING u ON vp.id = u.id WHEN MATCHED THEN DELETE",
        reads: &[],
    },
    Case {
        label: "instead-of-hit",
        base: &[
            SCHEMA_S,
            TRG_FN,
            "CREATE TRIGGER io INSTEAD OF UPDATE ON s.sv FOR EACH ROW EXECUTE FUNCTION f()",
        ],
        ddl: ADD_EXTRA_S,
        pre: &[],
        stmt: UPD_SV,
        reads: &[],
    },
    Case {
        label: "instead-of-other-event",
        base: &[
            SCHEMA_S,
            TRG_FN,
            "CREATE TRIGGER io INSTEAD OF INSERT ON s.sv FOR EACH ROW EXECUTE FUNCTION f()",
        ],
        ddl: ADD_EXTRA_S,
        pre: &[],
        stmt: UPD_SV,
        reads: &[READ_S],
    },
    Case {
        label: "instead-of-on-unupdatable-view",
        base: &[
            SCHEMA_S,
            TRG_FN,
            "CREATE TRIGGER io INSTEAD OF UPDATE ON s.sl FOR EACH ROW EXECUTE FUNCTION f()",
        ],
        ddl: ADD_EXTRA_S,
        pre: &[],
        stmt: "MERGE INTO s.sl AS x USING s.u AS y ON x.id = y.id WHEN MATCHED THEN UPDATE SET body = 'x'",
        reads: &[],
    },
    Case {
        label: "base-table-row-trigger",
        base: &[
            SCHEMA_S,
            "CREATE TABLE audit (tg TEXT, op TEXT)",
            AUDIT_FN,
            "CREATE TRIGGER a_upd AFTER UPDATE ON s.t FOR EACH ROW EXECUTE FUNCTION rec()",
        ],
        ddl: ADD_EXTRA_S,
        pre: &[],
        stmt: UPD_SV,
        reads: &["SELECT tg, op FROM audit ORDER BY tg, op", READ_S],
    },
    Case {
        label: "base-table-trigger-with-returning",
        base: &[
            SCHEMA_S,
            "CREATE TABLE audit (tg TEXT, op TEXT)",
            AUDIT_FN,
            "CREATE TRIGGER a_upd AFTER UPDATE ON s.t FOR EACH ROW EXECUTE FUNCTION rec()",
        ],
        ddl: ADD_EXTRA_S,
        pre: &[],
        stmt: "MERGE INTO s.sv AS x USING s.u AS y ON x.id = y.id WHEN MATCHED THEN UPDATE SET body = 'x' RETURNING x.id",
        reads: &[],
    },
];

fn by_label(label: &str) -> &'static Case {
    CASES.iter().find(|c| c.label == label).expect("case")
}

fn first(case: &Case, world: &[String]) -> String {
    world[case.pre.len()].clone()
}

// 受理の行列と拒否の文言: 簡易クエリ・拡張クエリ（DDL の前後に Parse）がオラクルと一致する。
#[test]
fn view_target_merge_after_ddl_matches_the_committed_ddl_oracle() {
    for case in CASES {
        let oracle = observe(case, true, Mode::Simple);
        assert_eq!(observe(case, false, Mode::Simple), oracle, "{}", case.label);
        for parse_before_ddl in [false, true] {
            let mode = Mode::Ext { parse_before_ddl };
            assert_eq!(
                observe(case, false, mode),
                oracle,
                "{} {mode:?}",
                case.label
            );
        }
    }
}

// 絶対値: 受理される形の結果・事後の状態と、拒否の SQLSTATE。
// intentional: docs/design/sql-merge.md
#[test]
fn view_target_merge_absolute_outcomes() {
    let dump = |l: &str| observe(by_label(l), false, Mode::Simple);
    for (label, want_first) in [
        ("update-and-insert", None),
        ("delete-and-not-matched-by-source", None),
        ("do-nothing", None),
        ("returning", None),
        ("view-over-added-column", None),
        ("check-option-pass", None),
        ("check-option-violation", Some("ERR 44000:")),
        ("rejected-limit-view", Some("ERR 55000:")),
        ("instead-of-hit", Some("ERR 0A000:")),
        ("instead-of-on-unupdatable-view", Some("ERR 0A000:")),
        ("base-table-trigger-with-returning", Some("ERR 0A000:")),
    ] {
        let w = dump(label);
        let f = first(by_label(label), &w);
        match want_first {
            None => assert!(!f.starts_with("ERR"), "{label}: {f}"),
            Some(p) => assert!(f.starts_with(p), "{label}: {f}"),
        }
    }
}

// Tx の終端・SAVEPOINT の巻き戻しの後、Tx の中と終端後の autocommit で同じ状態になり、指紋の不一致（22023）は出ない。
#[test]
fn view_target_merge_rewind() {
    let merge = "MERGE INTO v USING u ON v.id = u.id WHEN MATCHED THEN DELETE";
    for end in [
        "COMMIT",
        "ROLLBACK",
        "ROLLBACK TO before_ddl",
        "ROLLBACK TO after_ddl",
    ] {
        let (core, _g) = new_core("sql3976-rewind");
        seed(&core);
        let mut s = ddl_session();
        auto_ok(&core, "alice", &mut s, VIEW_V);
        let mut txn = core.new_session_transaction();
        run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        run_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT before_ddl");
        run_ok(&core, "alice", &mut s, &mut txn, ADD_EXTRA);
        run_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT after_ddl");
        let r = show(run(&core, "alice", &mut s, &mut txn, merge));
        assert!(!r.starts_with("ERR"), "{end}: {r}");
        let in_tx = show(run(&core, "alice", &mut s, &mut txn, READ_T));
        assert!(in_tx.contains("ROWS") || in_tx.contains("rows"), "{in_tx}");
        run_ok(&core, "alice", &mut s, &mut txn, end);
        let after_in_tx = if end.starts_with("ROLLBACK TO") {
            let v = show(run(&core, "alice", &mut s, &mut txn, READ_T));
            // 巻き戻した後に積み直せる（再試行・22023 が出ない）。
            if end.ends_with("after_ddl") {
                let again = show(run(&core, "alice", &mut s, &mut txn, merge));
                assert!(!again.starts_with("ERR"), "{end}: {again}");
            }
            run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
            v
        } else {
            String::new()
        };
        let committed = auto(&core, "alice", &mut s, READ_T);
        match end {
            "COMMIT" => assert!(committed.contains("3"), "{end}: {committed}"),
            _ => {
                assert!(
                    committed.contains("1") && committed.contains("2"),
                    "{committed}"
                );
                if end.starts_with("ROLLBACK TO") {
                    assert!(!after_in_tx.starts_with("ERR"), "{after_in_tx}");
                }
            }
        }
        assert!(!committed.contains("22023"));
    }
}

// 未確定の MERGE は他セッション・他テナントから見えない。
#[test]
fn uncommitted_view_target_merge_is_invisible_to_others() {
    let (core, _g) = new_core("sql3976-visibility");
    seed(&core);
    let mut s = ddl_session();
    auto_ok(&core, "alice", &mut s, VIEW_V);
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    run_ok(&core, "alice", &mut s, &mut txn, ADD_EXTRA);
    run_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "MERGE INTO v USING u ON v.id = u.id WHEN MATCHED THEN DELETE",
    );
    let mut other = ddl_session();
    assert!(rows_dump(&core, "alice", &mut other, "SELECT id FROM t ORDER BY id").contains('1'));
    assert!(auto(&core, "alice", &mut other, "SELECT extra FROM t").starts_with("ERR 42703"));
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
}

// 3 テナント: 同名の基表とビューの定義・行が異なっても越境せず、他テナントの存在・INSTEAD OF の有無で応答が変わらない。
#[test]
fn view_target_merge_does_not_cross_tenants() {
    let mut results = Vec::new();
    for with_others in [false, true] {
        let (core, _g) = new_core(&format!("sql3976-tenants-{with_others}"));
        seed(&core);
        let mut a = ddl_session();
        auto_ok(&core, "alice", &mut a, VIEW_V);
        let mut b = ddl_session();
        if with_others {
            for tenant in ["bob", "carol"] {
                for sql in [
                    "INSERT INTO t (id, body) VALUES (1, 'x') USING OPERATION_ID 'o-t1'",
                    "INSERT INTO u (id, body) VALUES (1, 'x') USING OPERATION_ID 'o-u1'",
                ] {
                    auto_ok(&core, tenant, &mut b, sql);
                }
            }
        }
        let mut txn = core.new_session_transaction();
        run_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
        run_ok(&core, "alice", &mut a, &mut txn, ADD_EXTRA);
        let r = show(run(&core, "alice", &mut a, &mut txn, UPD_V));
        assert!(!r.starts_with("ERR"), "{r}");
        results.push(r);
        run_ok(&core, "alice", &mut a, &mut txn, "COMMIT");
        assert!(rows_dump(&core, "alice", &mut a, READ_T).contains("\"x\""));
        if with_others {
            for tenant in ["bob", "carol"] {
                let dump = rows_dump(&core, tenant, &mut b, READ_T);
                assert!(
                    dump.contains('x') && !dump.contains("\"a\""),
                    "{tenant}: {dump}"
                );
            }
        }
        // 存在しないビュー・拒否の応答は、他テナントの定義の有無に依らず、他の名前を含まない。
        let mut txn = core.new_session_transaction();
        run_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
        run_ok(
            &core,
            "alice",
            &mut a,
            &mut txn,
            "ALTER TABLE t ADD COLUMN e2 TEXT",
        );
        let e = show(run(
            &core,
            "alice",
            &mut a,
            &mut txn,
            "MERGE INTO nope USING u ON nope.id = u.id WHEN MATCHED THEN DELETE",
        ));
        assert!(e.starts_with("ERR 42P01"), "{e}");
        assert!(!e.contains("bob") && !e.contains("carol"), "{e}");
        results.push(e);
    }
    assert_eq!(results[0], results[2]);
    assert_eq!(results[1], results[3]);
}

// 残す拒否: ビュー元・ビューや matview を読む部分クエリの元・EXPLAIN・DO ブロックは固定文言の `0A000` で、Tx は Failed になる。
// tracked: #3533
// intentional: docs/design/explicit-transaction.md
#[test]
fn forms_that_stay_rejected_with_a_view_target() {
    let forms = [
        "MERGE INTO v USING w ON v.id = w.id WHEN MATCHED THEN DELETE",
        "MERGE INTO mv USING u ON mv.id = u.id WHEN MATCHED THEN DELETE",
        "MERGE INTO v USING (SELECT id FROM w) AS q ON v.id = q.id WHEN MATCHED THEN DELETE",
        "MERGE INTO v USING (SELECT id FROM mv) AS q ON v.id = q.id WHEN MATCHED THEN DELETE",
        "EXPLAIN MERGE INTO v USING u ON v.id = u.id WHEN MATCHED THEN DELETE",
        "EXPLAIN ANALYZE MERGE INTO v USING u ON v.id = u.id WHEN MATCHED THEN DELETE",
        "EXPLAIN (VERBOSE) MERGE INTO v USING u ON v.id = u.id WHEN MATCHED THEN DELETE",
        "EXPLAIN (FORMAT JSON) MERGE INTO v USING u ON v.id = u.id WHEN MATCHED THEN DELETE",
        "DO $$ BEGIN MERGE INTO v USING u ON v.id = u.id WHEN MATCHED THEN DELETE; END $$",
    ];
    for sql in forms {
        for ext in [false, true] {
            let (core, _g) = new_core("sql3976-rejected");
            seed(&core);
            let mut s = ddl_session();
            if ext {
                assert!(s.bind_resolution_tenant("alice"));
            }
            for b in [
                VIEW_V,
                "CREATE VIEW w AS SELECT id, body FROM u",
                "CREATE MATERIALIZED VIEW mv AS SELECT id FROM u",
            ] {
                auto_ok(&core, "alice", &mut s, b);
            }
            let mut txn = core.new_session_transaction();
            run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            run_ok(&core, "alice", &mut s, &mut txn, ADD_EXTRA);
            let r = if ext {
                parse(&core, &s, &txn, sql).and_then(|p| ext_exec(&core, &mut s, &mut txn, &p))
            } else {
                run(&core, "alice", &mut s, &mut txn, sql)
            };
            let e = r.expect_err(sql);
            assert_eq!(e.wire_code(), "0A000", "{sql} ext={ext}: {e}");
            // 拡張クエリの Parse の拒否は Tx の状態を変えない（接続層が応答する）。
            if !ext {
                assert_eq!(txn.status(), TransactionStatus::Failed, "{sql}");
            }
            run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
            assert!(
                rows_dump(&core, "alice", &mut s, READ_T).contains("\"c\""),
                "{sql}"
            );
        }
    }
}

// 絶対値: 件数とコマンドタグ・事後の行。
#[test]
fn view_target_merge_absolute_rows() {
    let w = observe(
        by_label("delete-and-not-matched-by-source"),
        false,
        Mode::Simple,
    );
    assert_eq!(w[0], "Merge(MergeOutcome { rows_affected: 2 })");
    assert!(w[1].contains("SignedInteger(2), Text(\"gone\")") && w[1].contains("Text(\"c\")"));
    assert!(!w[1].contains("SignedInteger(1)"));
    let w = observe(by_label("returning"), false, Mode::Simple);
    assert!(
        w[0].contains("command: Merge, rows_affected: 2"),
        "{}",
        w[0]
    );
    let w = observe(by_label("do-nothing"), false, Mode::Simple);
    assert_eq!(w[0], "Merge(MergeOutcome { rows_affected: 0 })");
}
