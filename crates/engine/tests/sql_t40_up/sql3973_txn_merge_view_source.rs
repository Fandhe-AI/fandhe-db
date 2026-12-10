//! DDL を積んだ Tx の `MERGE` のビューの元の結合テスト（SQL-79・SQL-80 のポインタ、Issue #3973。設計記録:
//! `docs/design/explicit-transaction.md` の「#3973 の実装記録」）。
//!
//! 各ケースは世界 A（DDL を同じ Tx に積む）と世界 B（同じ DDL を先に確定させた世界の Tx。オラクル）で同じ文を流し、
//! 結果・タグ・SQLSTATE・文言・Tx の状態の一致を比べ、あわせて絶対値を固定する。閉じたままの形は固定文言の `0A000`。

use crate::sql3743_common::{auto, ctx, observe_one, ok, operator, run, shown, Entry, World};
use crate::sql3769_common::{built, operator_session, pair};
use engine::sql::mode::SessionState;

const ENTRIES: [Entry; 3] = [Entry::Simple, Entry::Ext, Entry::Implicit];

const DDLS: [&str; 3] = [
    "ALTER TABLE t ADD COLUMN extra TEXT",
    "ALTER TABLE u ADD COLUMN extra TEXT",
    "CREATE TABLE z (id BIGINT PRIMARY KEY)",
];

const INS: &str = "MERGE INTO t USING vw ON t.id = vw.id WHEN NOT MATCHED THEN INSERT (id, body) VALUES (vw.id, vw.body)";
const INS_PRED: &str = "MERGE INTO t USING vc ON t.id = vc.id WHEN NOT MATCHED THEN INSERT (id, body) VALUES (vc.id, vc.body)";
const UPD_DEL: &str = "MERGE INTO t USING vw ON t.id = vw.id WHEN MATCHED THEN UPDATE SET body = vw.body WHEN NOT MATCHED BY SOURCE THEN DELETE";
const RET: &str = "MERGE INTO t USING vw ON t.id = vw.id WHEN NOT MATCHED THEN INSERT (id, body) VALUES (vw.id, vw.body) RETURNING merge_action(), t.id, vw.body";
const OPID: &str = "MERGE INTO t USING vw ON t.id = vw.id WHEN NOT MATCHED THEN INSERT (id, body) VALUES (vw.id, vw.body) USING OPERATION_ID 'op-3973'";

fn observe(w: &World, entry: Entry, ddls: &[&str], dml: &[String], sql: &str) -> String {
    let mut s = operator_session("alice");
    observe_one(w, "alice", entry, &mut s, ddls, dml, sql)
}

const MERGED: [&str; 4] = [
    "Merge(MergeOutcome { rows_affected: 3 }) [InTransaction]",
    "Merge(MergeOutcome { rows_affected: 3 }) [InTransaction]",
    "Merge(MergeOutcome { rows_affected: 0 }) [InTransaction]",
    "Merge(MergeOutcome { rows_affected: 2 }) [InTransaction]",
];

/// 世界 B の絶対値（t に (2,'x'),(9,'y') を先に入れた状態）。
fn expected(sql: &str) -> String {
    let tag = |n: u32| format!("Merge(MergeOutcome {{ rows_affected: {n} }}) [InTransaction]");
    match sql {
        INS | OPID => tag(2),
        INS_PRED => tag(1),
        UPD_DEL => tag(2),
        RET => "Returning(ReturningOutcome { command: Merge, rows_affected: 2, result: QueryResult { columns: [Scalar { name: \"merge_action\", ty: Text }, Scalar { name: \"id\", ty: BigInt }, Scalar { name: \"body\", ty: Text }], rows: [ResultRow { id: 0, score: 0.0, cells: [Text(\"INSERT\"), SignedInteger(1), Text(\"a\")] }, ResultRow { id: 0, score: 0.0, cells: [Text(\"INSERT\"), SignedInteger(3), Text(\"c\")] }] } }) [InTransaction]".to_string(),
        _ => unreachable!(),
    }
}

#[test]
fn accepted_view_sources_match_the_committed_ddl_oracle() {
    let dml = vec!["INSERT INTO t (id, body) VALUES (2, 'x'), (9, 'y')".to_string()];
    for (i, ddl) in DDLS.iter().enumerate() {
        let p = pair(&format!("m3973-{i}"), &[ddl]);
        for entry in ENTRIES {
            for sql in [INS, INS_PRED, UPD_DEL, RET, OPID] {
                let a = observe(&p.a, entry, &p.ddls, &dml, sql);
                let b = observe(&p.b, entry, &[], &dml, sql);
                assert_eq!(a, b, "{ddl} / {entry:?} / {sql}");
                if i == 0 && entry == Entry::Simple {
                    assert_eq!(b, expected(sql), "{sql}");
                }
            }
        }
    }
}

#[test]
fn views_created_in_the_same_tx_match_the_oracle() {
    let m = "MERGE INTO t USING nv ON t.id = nv.id WHEN NOT MATCHED THEN INSERT (id, body) VALUES (nv.id, nv.body)";
    let cases: [(&[&str], &str); 4] = [
        (&["CREATE VIEW nv AS SELECT id, body FROM u"], m),
        (
            &[
                "ALTER TABLE u ADD COLUMN extra TEXT",
                "CREATE VIEW nv AS SELECT id, extra FROM u",
            ],
            "MERGE INTO t USING nv ON t.id = nv.id WHEN NOT MATCHED THEN INSERT (id, body) VALUES (nv.id, nv.extra)",
        ),
        (
            &[
                "CREATE TABLE n (id BIGINT PRIMARY KEY, body TEXT)",
                "CREATE VIEW nv AS SELECT id, body FROM n",
            ],
            m,
        ),
        (&["CREATE VIEW nv AS SELECT id, body FROM vw WHERE id > 1"], m),
    ];
    for (i, (ddls, sql)) in cases.iter().enumerate() {
        let p = pair(&format!("n3973-{i}"), ddls);
        for entry in ENTRIES {
            let a = observe(&p.a, entry, &p.ddls, &[], sql);
            let b = observe(&p.b, entry, &[], &[], sql);
            assert_eq!(a, b, "{i} / {entry:?}");
            if entry == Entry::Simple {
                assert_eq!(b, MERGED[i], "{i}");
            }
        }
    }
}

const VIEW_GATE: &str = "0A000: not supported inside an explicit transaction: reading a view after DDL inside a transaction block is not supported yet";
const SIMPLE_ONLY: &str = "0A000: feature not supported: MERGE supports only simple views without column aliases as the USING source";

// tracked: #3533
// intentional: docs/design/explicit-transaction.md
#[test]
fn closed_forms_stay_fixed_in_every_entry() {
    let cases: [(&str, &str); 5] = [
        (
            "MERGE INTO t USING vv ON t.id = vv.id WHEN MATCHED THEN DELETE",
            SIMPLE_ONLY,
        ),
        (
            "MERGE INTO t USING mv ON t.id = mv.id WHEN MATCHED THEN DELETE",
            SIMPLE_ONLY,
        ),
        (
            "MERGE INTO vw USING vw AS s ON vw.id = s.id WHEN MATCHED THEN DELETE",
            VIEW_GATE,
        ),
        (
            "MERGE INTO t USING (SELECT id FROM vw) AS q ON t.id = q.id WHEN MATCHED THEN DELETE",
            VIEW_GATE,
        ),
        (
            "EXPLAIN MERGE INTO t USING vw ON t.id = vw.id WHEN MATCHED THEN DELETE",
            VIEW_GATE,
        ),
    ];
    let p = pair("x3973", &["ALTER TABLE t ADD COLUMN extra TEXT"]);
    for entry in ENTRIES {
        for (sql, want) in cases {
            let a = observe(&p.a, entry, &p.ddls, &[], sql);
            assert!(a.starts_with(want), "{entry:?} / {sql}: {a}");
            assert!(!a.contains("alice") && !a.contains("extra"), "{a}");
        }
    }
    // 列別名・評価後射影形・matview の拒否はオラクルと同じ。
    for sql in [cases[0].0, cases[1].0] {
        let b = observe(&p.b, Entry::Simple, &[], &[], sql);
        assert_eq!(observe(&p.a, Entry::Simple, &p.ddls, &[], sql), b);
    }
}

const NV: &str = "CREATE VIEW nv AS SELECT id, body FROM u";
const M_NV: &str = "MERGE INTO t USING nv ON t.id = nv.id WHEN NOT MATCHED THEN INSERT (id, body) VALUES (nv.id, nv.body)";

#[test]
fn savepoints_rewind_the_view_and_the_merge() {
    let w = built("s3973", &[]);
    let mut s = operator_session("alice");
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
    ok(&w.core, "alice", &mut s, &mut t, "SAVEPOINT a");
    ok(&w.core, "alice", &mut s, &mut t, NV);
    ok(&w.core, "alice", &mut s, &mut t, "SAVEPOINT b");
    ok(&w.core, "alice", &mut s, &mut t, M_NV);
    let r = run(
        &w.core,
        "alice",
        &mut s,
        &mut t,
        "SELECT id FROM t ORDER BY id",
    );
    assert_eq!(shown(&r), "SELECT 3 [1;2;3]");
    ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK TO b");
    let r = run(
        &w.core,
        "alice",
        &mut s,
        &mut t,
        "SELECT id FROM t ORDER BY id",
    );
    assert_eq!(shown(&r), "SELECT 0 []");
    ok(&w.core, "alice", &mut s, &mut t, M_NV);
    ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK TO a");
    assert_eq!(
        shown(&run(&w.core, "alice", &mut s, &mut t, M_NV)),
        "42P01: undefined table: nv"
    );
    let _ = run(&w.core, "alice", &mut s, &mut t, "ROLLBACK");

    // COMMIT 後はビューも MERGE の行も確定する。
    let mut s = operator_session("alice");
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
    ok(&w.core, "alice", &mut s, &mut t, NV);
    ok(&w.core, "alice", &mut s, &mut t, M_NV);
    ok(&w.core, "alice", &mut s, &mut t, "COMMIT");
    let mut s2 = SessionState::default();
    let r = w
        .core
        .execute_sql_in_session(&ctx("alice"), &mut s2, "SELECT id FROM t ORDER BY id");
    assert_eq!(shown(&r), "SELECT 3 [1;2;3]");
}

/// 他テナントの行の有無で alice の応答は変わらず、他テナントの行は変わらない。
#[test]
fn other_tenants_rows_do_not_change_responses() {
    let probe = |others: bool| {
        let w = built(&format!("t3973-{others}"), &[]);
        if others {
            for tenant in ["bob", "carol"] {
                let mut s = operator(tenant);
                for q in [
                    "INSERT INTO u (id, body) VALUES (1, 'z'), (2, 'z'), (7, 'z')",
                    "INSERT INTO t (id, body) VALUES (7, 'keep')",
                ] {
                    auto(&w, tenant, &mut s, q);
                }
            }
        }
        let mut out = Vec::new();
        for entry in ENTRIES {
            for sql in [INS, INS_PRED, UPD_DEL] {
                out.push(observe(
                    &w,
                    entry,
                    &["ALTER TABLE t ADD COLUMN extra TEXT"],
                    &[],
                    sql,
                ));
            }
        }
        out.push(observe(&w, Entry::Simple, &[], &[], M_NV));
        if others {
            let mut s = SessionState::default();
            let r = w
                .core
                .execute_sql_in_session(&ctx("bob"), &mut s, "SELECT id, body FROM t");
            assert_eq!(shown(&r), "SELECT 1 [7,keep]");
            let r = w
                .core
                .execute_sql_in_session(&ctx("bob"), &mut s, "SELECT id FROM nv");
            assert_eq!(shown(&r), "42P01: undefined table: nv");
        }
        out
    };
    let base = probe(false);
    assert_eq!(probe(true), base);
    assert_eq!(
        base[0],
        "Merge(MergeOutcome { rows_affected: 3 }) [InTransaction]"
    );
    assert_eq!(
        base[1],
        "Merge(MergeOutcome { rows_affected: 2 }) [InTransaction]"
    );
    assert_eq!(
        base.last().map(String::as_str),
        Some("42P01: undefined table: nv [Failed]")
    );
}

/// 同じ Tx で `DROP VIEW vw` した後の `MERGE ... USING vw` は、DROP を先に確定させた世界と一致し `42P01`。
#[test]
fn merge_from_a_view_dropped_in_the_same_tx_is_undefined_table() {
    let p = pair("d3973", &["DROP VIEW vc", "DROP VIEW vw"]);
    for entry in ENTRIES {
        let a = observe(&p.a, entry, &p.ddls, &[], INS);
        let b = observe(&p.b, entry, &[], &[], INS);
        assert_eq!(a, b, "{entry:?}");
        // 拡張クエリの Parse の拒否は Tx の状態を変えない（接続層が応答する）。暗黙 Tx は拒否で巻き戻る。
        let status = match entry {
            Entry::Simple => "Failed",
            Entry::Ext => "InTransaction",
            Entry::Implicit => "Idle",
        };
        assert_eq!(
            b,
            format!("42P01: undefined table: vw [{status}]"),
            "{entry:?}"
        );
    }
}

/// ビュー・表の定義はテナント間で共有のカタログに属し、テナントごとに別の定義は持てない（行だけがテナントで分かれる）。
/// bob が alice と同名のビューを別の定義で作ろうとしても重複で拒否され、alice の定義は変わらない（行の有無の比較は
/// `other_tenants_rows_do_not_change_responses`）。
#[test]
fn other_tenants_cannot_redefine_a_same_named_view() {
    let w = built("v3973", &[]);
    let mut b = operator("bob");
    let r = w.core.execute_sql_in_session(
        &ctx("bob"),
        &mut b,
        "CREATE VIEW vw AS SELECT id, body FROM u WHERE id > 100",
    );
    assert_eq!(shown(&r), "42P07: relation already exists: vw");
    let a = observe(&w, Entry::Simple, &[], &[], INS);
    assert_eq!(
        a,
        "Merge(MergeOutcome { rows_affected: 3 }) [InTransaction]"
    );
}

/// ROLLBACK・ROLLBACK TO の後に、autocommit でビューと行の有無を確かめる。
#[test]
fn rollback_and_rollback_to_leave_no_view_and_no_rows_in_autocommit() {
    let w = built("r3973", &[]);
    let read = |sql: &str| {
        let mut s = SessionState::default();
        shown(&w.core.execute_sql_in_session(&ctx("alice"), &mut s, sql))
    };
    let mut s = operator_session("alice");
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
    ok(&w.core, "alice", &mut s, &mut t, "SAVEPOINT a");
    ok(&w.core, "alice", &mut s, &mut t, NV);
    ok(&w.core, "alice", &mut s, &mut t, M_NV);
    ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK TO a");
    ok(&w.core, "alice", &mut s, &mut t, "COMMIT");
    assert_eq!(read("SELECT id FROM t"), "SELECT 0 []");
    assert_eq!(read("SELECT id FROM nv"), "42P01: undefined table: nv");

    let mut s = operator_session("alice");
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
    ok(&w.core, "alice", &mut s, &mut t, NV);
    ok(&w.core, "alice", &mut s, &mut t, M_NV);
    ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK");
    assert_eq!(read("SELECT id FROM t"), "SELECT 0 []");
    assert_eq!(read("SELECT id FROM nv"), "42P01: undefined table: nv");
}

/// 基表 `u` に RLS のポリシー（`id > 1`）があるとき、ビュー元の MERGE は実行者（束縛ロール）のポリシーで絞られた行だけを
/// 対象にする。DDL を同じ Tx に積んだ世界と、先に確定させた世界で一致する。
#[test]
fn view_source_merge_sees_only_rows_allowed_by_the_executors_policy() {
    const EXTRA: &str = "ALTER TABLE t ADD COLUMN extra TEXT";
    let owner_session = || {
        let mut s = SessionState::default();
        s.allow_ddl();
        s.bind_role_ids(1, 1);
        assert!(s.bind_resolution_tenant("alice"));
        s
    };
    let role_session = || {
        let mut s = SessionState::default();
        s.allow_ddl();
        s.bind_role_ids(2, 2);
        assert!(s.bind_resolution_tenant("alice"));
        s
    };
    let make = |label: &str, committed: &[&str]| {
        let w = crate::sql3743_common::world(label);
        let mut op = operator_session("alice");
        auto(&w, "alice", &mut op, "CREATE ROLE own");
        auto(&w, "alice", &mut op, "CREATE ROLE r");
        let mut o = owner_session();
        for q in crate::sql3769_common::SETUP
            .iter()
            .chain(
                [
                    "GRANT SELECT, INSERT, UPDATE, DELETE ON t TO r",
                    "GRANT SELECT ON u TO r",
                    "GRANT SELECT ON vw TO r",
                    "ALTER TABLE u ENABLE ROW LEVEL SECURITY",
                    "CREATE POLICY u_sel ON u FOR SELECT USING (id > 1)",
                ]
                .iter(),
            )
            .chain(committed.iter())
        {
            auto(&w, "alice", &mut o, q);
        }
        w
    };
    let a = make("p3973-a", &[]);
    let b = make("p3973-b", &[EXTRA]);
    for entry in ENTRIES {
        let ra = observe_one(&a, "alice", entry, &mut role_session(), &[EXTRA], &[], INS);
        let rb = observe_one(&b, "alice", entry, &mut role_session(), &[], &[], INS);
        assert_eq!(ra, rb, "{entry:?}");
        assert_eq!(
            rb, "Merge(MergeOutcome { rows_affected: 2 }) [InTransaction]",
            "{entry:?}"
        );
    }
}
