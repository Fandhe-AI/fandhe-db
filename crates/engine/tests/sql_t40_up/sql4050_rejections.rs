//! DDL を積んだ明示 Tx の `EXPLAIN` のうち、いまも拒否する形の個別固定（Issue #4050。SQL-80・SQL-76・SQL-79 のポインタ。設計記録:
//! `docs/design/explicit-transaction.md` の「#4050 の実装記録」）。ビュー・matview を含む形と、guarded の Tx（権限・ポリシー・ロール・
//! トリガの DDL を積んだ Tx）の形ごとに、固定文言の `0A000`・名前を含まないこと・対象の有無・他テナントの有無で文言が変わらないことを
//! 確かめる。文言は絶対値の定数で固定する。受け皿は関数直前の `tracked:` 注記に書く（`docs/design/rejection-pin-annotation.md`）。
//!
//! 世界は alice が public の表 `t`・`u`、ビュー `vw`（`u` の上）・`vt`（`t` の上）、matview `mv` を持つ。軸は「alice の基底表の行の
//! 有無」と「bob・carol の同名の表の行の有無」。

use engine::sql::mode::SessionState;

use crate::sql3743_common::ok;
use crate::sql3743_common::{auto, operator, owner, run, shown, world, World};
use crate::sql4048_common::DDL;

/// ビューを読む形の固定文言（DDL を積んだ Tx）。
const VIEW_MSG: &str = "not supported inside an explicit transaction: reading a view after DDL inside a transaction block is not supported yet";
/// 部分クエリを元にする `MERGE` の固定文言（DDL を積んだ Tx）。
const SUBQUERY_MSG: &str = "not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet";
/// `UPDATE ... FROM`・`DELETE ... USING` の元が matview のときの固定文言（autocommit でも同じ）。
const MV_JOIN_MSG: &str = "feature not supported: UPDATE ... FROM / DELETE ... USING supports only simple views without column aliases as the FROM / USING relation";
/// `MERGE` の元が matview のときの固定文言（autocommit でも同じ）。
const MV_MERGE_MSG: &str =
    "feature not supported: MERGE supports only simple views without column aliases as the USING source";
/// matview を読む `EXPLAIN` の文言（`42601`。autocommit でも同じ。DDL を積んだ Tx に固有の拒否ではない）。
const MV_EXPLAIN_MSG: &str =
    "unsupported SQL syntax: EXPLAIN is not supported for a view with an aggregate/LIMIT body";
/// guarded の Tx の固定文言。
const GUARDED_MSG: &str = "not supported inside an explicit transaction: this statement is not supported after privilege, policy, role or trigger DDL inside a transaction block yet";

/// 列の書き方（`ANALYZE` と VERBOSE の併用は autocommit でも拒否される形のため入れない）。
const PREFIXES: [&str; 4] = [
    "EXPLAIN ",
    "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) ",
    "EXPLAIN (FORMAT JSON) ",
    "EXPLAIN (VERBOSE) ",
];

/// 世界の 4 通り（alice の行の有無 × 他テナントの行の有無）。
const AXES: [(bool, bool); 4] = [(true, false), (true, true), (false, false), (false, true)];

fn rej_world(label: &str, alice_rows: bool, others: bool) -> World {
    let w = world(label);
    let mut op = operator("alice");
    for q in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY, n INTEGER, body TEXT)",
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
    ] {
        auto(&w, "alice", &mut op, q);
    }
    if alice_rows {
        for q in [
            "INSERT INTO t (id, n, body) VALUES (1, 10, 'alice-a'), (2, 20, 'alice-b') USING OPERATION_ID 'a-t'",
            "INSERT INTO u (id, body) VALUES (1, 'alice-ua'), (2, 'del'), (9, 'alice-new') USING OPERATION_ID 'a-u'",
        ] {
            auto(&w, "alice", &mut op, q);
        }
    }
    for q in [
        "CREATE VIEW vw AS SELECT id, body FROM u",
        "CREATE VIEW vt AS SELECT id, n FROM t",
        "CREATE MATERIALIZED VIEW mv AS SELECT id, n FROM t",
    ] {
        auto(&w, "alice", &mut op, q);
    }
    if others {
        for tenant in ["bob", "carol"] {
            let mut s = operator(tenant);
            for q in [
                format!("INSERT INTO t (id, n, body) VALUES (1, 99, '{tenant}-a'), (7, 99, '{tenant}-z') USING OPERATION_ID '{tenant}-t'"),
                format!("INSERT INTO u (id, body) VALUES (1, '{tenant}-ua') USING OPERATION_ID '{tenant}-u'"),
            ] {
                auto(&w, tenant, &mut s, &q);
            }
        }
    }
    w
}

/// 応答（SQLSTATE・文言・Tx の状態）。`BEGIN` → `ddl` → `sql` → `ROLLBACK`。
fn answer(w: &World, mut s: SessionState, ddl: &str, sql: &str) -> (String, String, String) {
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
    ok(&w.core, "alice", &mut s, &mut t, ddl);
    let r = run(&w.core, "alice", &mut s, &mut t, sql);
    let out = match &r {
        Ok(_) => ("OK".to_string(), String::new()),
        Err(e) => (e.wire_code().to_string(), e.to_string()),
    };
    let st = format!("{:?}", t.status());
    let _ = run(&w.core, "alice", &mut s, &mut t, "ROLLBACK");
    (out.0, out.1, st)
}

/// 文言に、名前・テナント・利用者が追加した列を含まない。
fn assert_no_names(msg: &str, what: &str) {
    for needle in ["vw", "vt", "mv", "alice", "bob", "carol", "extra", "side_"] {
        assert!(!msg.contains(needle), "{what}: {msg}");
    }
}

/// 確定済みの読み（書き込みが残っていないことの確認用）。
fn committed(w: &World) -> Vec<String> {
    let mut s = operator("alice");
    [
        "SELECT id, n, body FROM t ORDER BY id",
        "SELECT id, body FROM u ORDER BY id",
    ]
    .iter()
    .map(|q| {
        shown(
            &w.core
                .execute_sql_in_session(&crate::sql3743_common::ctx("alice"), &mut s, q),
        )
    })
    .collect()
}

/// 形ごとに、全軸（alice の行・他テナントの行の有無）・全書き方で `(code, msg)` が `want` と一致し、Tx が `Failed` になり、書き込みが
/// 残らないことを確かめる。
fn assert_fixed(
    forms: &[(&str, &str)],
    ddl: &str,
    session: fn() -> SessionState,
    code: &str,
    want: &str,
) {
    for (name, body) in forms {
        for (alice_rows, others) in AXES {
            let w = rej_world(
                &format!("sql4050-rej-{name}-{alice_rows}-{others}"),
                alice_rows,
                others,
            );
            let before = committed(&w);
            for p in PREFIXES {
                let sql = format!("{p}{body}");
                let (c, m, st) = answer(&w, session(), ddl, &sql);
                let what = format!("{name} [{p}] rows={alice_rows} others={others}");
                assert_eq!(
                    (c.as_str(), m.as_str(), st.as_str()),
                    (code, want, "Failed"),
                    "{what}"
                );
                assert_no_names(&m, &what);
            }
            assert_eq!(committed(&w), before, "{name}: ANALYZE leaves no write");
        }
    }
}

fn operator_alice() -> SessionState {
    operator("alice")
}

fn owner_alice() -> SessionState {
    owner("alice")
}

/// ビューを入力にする形（具体化 CTE・再帰 CTE・`UPDATE ... FROM`・`DELETE ... USING`）は、形ごとに固定文言の `0A000`
/// （具体化 CTE・再帰 CTE は #3533、`UPDATE ... FROM`・`DELETE ... USING` は #3691）。CTE を入力にする JOIN の
/// ビュー入力は autocommit と同じ `42601`。素の SELECT は受理する（受理表は `sql4050_acceptance`）。
// tracked: #3533, #3691
#[test]
fn view_forms_stay_fixed_0a000_per_form() {
    let forms = [
        ("cte-materialized", "WITH c AS (SELECT id FROM vw) SELECT id FROM c"),
        (
            "cte-recursive",
            "WITH RECURSIVE r(x) AS (SELECT id FROM vt UNION ALL SELECT x + 10 FROM r WHERE x < 30) SELECT x FROM r",
        ),
        (
            "update-from",
            "UPDATE t SET body = vw.body FROM vw WHERE t.id = vw.id",
        ),
        ("delete-using", "DELETE FROM t USING vw WHERE t.id = vw.id"),
    ];
    assert_fixed(&forms, DDL, operator_alice, "0A000", VIEW_MSG);
    assert_fixed(
        &[(
            "cte-join",
            "WITH c AS (SELECT id FROM t) SELECT c.id, vw.body FROM c JOIN vw ON c.id = vw.id",
        )],
        DDL,
        operator_alice,
        "42601",
        "unsupported SQL syntax: JOIN does not support view references",
    );
}

/// matview を入力にする形。`EXPLAIN` の matview の読みは autocommit でも `42601`（DDL を積んだ Tx に固有ではない）、
/// `UPDATE ... FROM`・`MERGE` の元が matview の形は autocommit と同じ固定文言の `0A000`。
// intentional: docs/design/explicit-transaction.md
#[test]
fn matview_forms_stay_fixed_per_form() {
    assert_fixed(
        &[("select-matview", "SELECT id, n FROM mv ORDER BY id")],
        DDL,
        operator_alice,
        "42601",
        MV_EXPLAIN_MSG,
    );
    assert_fixed(
        &[(
            "update-from-matview",
            "UPDATE t SET body = m.id FROM mv AS m WHERE t.id = m.id",
        )],
        DDL,
        operator_alice,
        "0A000",
        MV_JOIN_MSG,
    );
    assert_fixed(
        &[(
            "merge-matview-source",
            "MERGE INTO t USING mv ON t.id = mv.id WHEN MATCHED THEN DELETE",
        )],
        DDL,
        operator_alice,
        "0A000",
        MV_MERGE_MSG,
    );
}

/// `MERGE` の対象・元がビュー・部分クエリの形は、固定文言の `0A000`（部分クエリの元・ビューとも #3691）。
// tracked: #3691
#[test]
fn merge_with_view_target_or_source_stays_fixed_0a000() {
    assert_fixed(
        &[
            (
                "merge-view-target",
                "MERGE INTO vw USING u ON vw.id = u.id WHEN MATCHED THEN DELETE",
            ),
            (
                "merge-view-source",
                "MERGE INTO t USING vw ON t.id = vw.id WHEN MATCHED THEN DELETE",
            ),
            (
                "merge-subquery-over-view",
                "MERGE INTO t USING (SELECT id, body FROM vw) AS q ON t.id = q.id WHEN MATCHED THEN DELETE",
            ),
        ],
        DDL,
        operator_alice,
        "0A000",
        VIEW_MSG,
    );
    assert_fixed(
        &[(
            "merge-subquery-source",
            "MERGE INTO t USING (SELECT id, body FROM u) AS q ON t.id = q.id WHEN MATCHED THEN DELETE",
        )],
        DDL,
        operator_alice,
        "0A000",
        SUBQUERY_MSG,
    );
}

/// 未結線の guarded（権限は Issue #4151 で受理に変わった）の Tx は、受理側の形（結合形・`MERGE`・CTE・素の SELECT・述語形）の全部を、DDL の種類によらず 1 つの固定文言の
/// `0A000` で拒否する。
// intentional: docs/design/explicit-transaction.md
// 根拠の節: 「#4155 の整理記録」
#[test]
fn guarded_tx_rejects_every_explain_form_with_one_fixed_text() {
    let forms = [
        ("update-from", "UPDATE t SET body = u.body FROM u WHERE t.id = u.id"),
        ("delete-using", "DELETE FROM t USING u WHERE t.id = u.id"),
        (
            "merge",
            "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN DELETE",
        ),
        (
            "cte-materialized",
            "WITH c AS (SELECT id FROM t ORDER BY id LIMIT 2) SELECT id FROM c",
        ),
        (
            "cte-recursive",
            "WITH RECURSIVE r(x) AS (SELECT id FROM t UNION ALL SELECT x + 10 FROM r WHERE x < 30) SELECT x FROM r",
        ),
        (
            "cte-join",
            "WITH c AS (SELECT id FROM t) SELECT c.id, u.body FROM c JOIN u ON c.id = u.id",
        ),
        ("select", "SELECT id, n FROM t ORDER BY id"),
        ("predicate-update", "UPDATE t SET n = 1 WHERE id = 1"),
    ];
    // guarded にする DDL（Step の実測で、後続の `EXPLAIN` が固定文言になると確かめた種類）。
    for ddl in [
        "CREATE ROLE rx ;; ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "ALTER TABLE t OWNER TO ra ;; ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "CREATE ROLE rx ;; CREATE TRIGGER trg AFTER INSERT ON s.tt FOR EACH ROW EXECUTE FUNCTION fx()",
    ] {
        for (name, body) in forms {
            for (alice_rows, others) in AXES {
                let w = guarded_world(alice_rows, others);
                for p in PREFIXES {
                    let sql = format!("{p}{body}");
                    let (c, m, st) = answer(&w, owner_alice(), ddl, &sql);
                    let what = format!("{ddl} / {name} [{p}] rows={alice_rows} others={others}");
                    assert_eq!(
                        (c.as_str(), m.as_str(), st.as_str()),
                        ("0A000", GUARDED_MSG, "Failed"),
                        "{what}"
                    );
                    assert_no_names(&m, &what);
                }
            }
        }
    }
}

fn guarded_world(alice_rows: bool, others: bool) -> World {
    let w = rej_world(
        &format!("sql4050-guarded-{alice_rows}-{others}"),
        alice_rows,
        others,
    );
    let mut o = owner_alice();
    for q in [
        "CREATE ROLE ra",
        "CREATE SCHEMA s",
        "CREATE TABLE s.tt (id BIGINT PRIMARY KEY)",
        "CREATE FUNCTION fx() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$",
    ] {
        auto(&w, "alice", &mut o, q);
    }
    w
}

/// guarded の Tx でも、名前の解決の段で決まる誤りは DDL を積まない世界と同じ（存在しない表は `42P01`）。他テナントだけが持つ
/// SCHEMA の名指しは、誰も持たない世界と同じ応答になる（存在を露出しない）。
#[test]
fn guarded_tx_name_resolution_errors_do_not_reveal_other_tenants() {
    for p in PREFIXES {
        let nope = format!("{p}SELECT id FROM nope");
        let mut seen = Vec::new();
        for (alice_rows, others) in AXES {
            let w = guarded_world(alice_rows, others);
            let (c, m, st) = answer(&w, owner_alice(), "CREATE ROLE rx", &nope);
            assert_eq!((c.as_str(), st.as_str()), ("42P01", "Failed"), "{p}");
            assert_no_names(&m, &nope);
            seen.push(m);
        }
        assert!(seen.windows(2).all(|x| x[0] == x[1]), "{p}: {seen:?}");
    }
    // bob だけが SCHEMA `sb` を持つ世界と、誰も持たない世界。
    let with_sb = guarded_world(true, true);
    let mut b = operator("bob");
    auto(&with_sb, "bob", &mut b, "CREATE SCHEMA sb");
    auto(
        &with_sb,
        "bob",
        &mut b,
        "CREATE TABLE sb.t (id BIGINT PRIMARY KEY)",
    );
    let without_sb = guarded_world(true, true);
    for p in PREFIXES {
        let sql = format!("{p}SELECT id FROM sb.t");
        let a = answer(&with_sb, owner_alice(), "CREATE ROLE rx", &sql);
        let b = answer(&without_sb, owner_alice(), "CREATE ROLE rx", &sql);
        assert_eq!(a, b, "{p}: sb existence must not change the answer");
        let never = answer(
            &without_sb,
            owner_alice(),
            "CREATE ROLE rx",
            &format!("{p}SELECT id FROM zz.t"),
        );
        assert_eq!(a.1.replace("sb", "zz"), never.1, "{p}");
    }
}
