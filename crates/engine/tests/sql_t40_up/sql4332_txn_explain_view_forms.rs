//! DDL を積んだ明示 Tx の `EXPLAIN` で、ビュー・部分クエリを元・対象にする結合 DML・`MERGE` と、ビューを入力にする具体化 CTE・
//! 再帰 CTE を受理することの固定（Issue #4332。SQL-80・SQL-76・SQL-79 のポインタ。設計記録: `docs/design/explicit-transaction.md`）。
//!
//! 基準（オラクル）は「同じ DDL を autocommit で先に確定させた世界の、DDL を積んでいない Tx」。形・書き方・DDL の全組で、
//! 世界 A（同じ Tx に DDL を積む）と世界 B（基準）の応答と Tx の状態が一致することを確かめる。

use crate::sql3737_common::Ddl;
use crate::sql3743_common::{
    auto, code, ctx, observe_one, ok, operator, run, shown, world, Entry, World,
};
use crate::sql4048_common::{norm, seed, DDL, READ_T, READ_U};
use crate::sql4049_common::{open, stages, ParseAt};
use crate::sql4050_common::{run_simple, strs, tg_world, trig, ANALYZE, BASE_PROBES, TG_PROBES};

/// 観測値が失敗（`<SQLSTATE>: <文言>` で始まる）か。
fn is_error(obs: &str) -> bool {
    let b = obs.as_bytes();
    b.len() > 7 && b[5] == b':' && b[..5].iter().all(|c| c.is_ascii_alphanumeric())
}

/// 列の書き方（`ANALYZE` と VERBOSE の併用は autocommit でも拒否される形のため入れない）。
/// 先頭の空は `EXPLAIN` なしの本体（本体の受理もオラクルと一致することの確認）。
const PREFIXES: [&str; 5] = [
    "",
    "EXPLAIN ",
    "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) ",
    "EXPLAIN (FORMAT JSON) ",
    "EXPLAIN (VERBOSE) ",
];

/// 受理する形。`{V}` は `u` の上のビュー、`{W}` は `t` の上のビュー。
const ACCEPTED: &[(&str, &str)] = &[
    (
        "update-from-view",
        "UPDATE t SET body = {V}.body FROM {V} WHERE t.id = {V}.id",
    ),
    (
        "update-from-view-returning",
        "UPDATE t SET body = {V}.body FROM {V} WHERE t.id = {V}.id RETURNING t.id, t.body",
    ),
    (
        "delete-using-view",
        "DELETE FROM t USING {V} WHERE t.id = {V}.id",
    ),
    (
        "delete-using-view-returning",
        "DELETE FROM t USING {V} WHERE t.id = {V}.id RETURNING t.id",
    ),
    (
        "merge-view-source",
        "MERGE INTO t USING {V} ON t.id = {V}.id WHEN MATCHED THEN DELETE",
    ),
    (
        "merge-view-target",
        "MERGE INTO {V} USING u ON {V}.id = u.id WHEN MATCHED THEN DELETE",
    ),
    (
        "merge-subquery-source",
        "MERGE INTO t USING (SELECT id, body FROM u) AS q ON t.id = q.id WHEN MATCHED THEN UPDATE SET body = q.body",
    ),
    (
        "cte-materialized-view",
        "WITH c AS (SELECT id, body FROM {V}) SELECT id, body FROM c",
    ),
    (
        "cte-recursive-view",
        "WITH RECURSIVE r(x) AS (SELECT id FROM {W} UNION ALL SELECT x + 10 FROM r WHERE x < 30) SELECT x FROM r",
    ),
];

/// DDL の 4 通り。`(DDL, u の上のビュー, t の上のビュー, ビューを同じ Tx で作るか)`。
const DDLS: &[(&str, &str, &str, bool)] = &[
    ("ALTER TABLE t ADD COLUMN extra TEXT", "vw", "vt", false),
    ("CREATE TABLE side (k INTEGER)", "vw", "vt", false),
    ("CREATE INDEX t_n_idx ON t (n)", "vw", "vt", false),
    (
        "CREATE VIEW vz AS SELECT id, body FROM u ;; CREATE VIEW wz AS SELECT id, n FROM t",
        "vz",
        "wz",
        true,
    ),
];

fn vworld(label: &str, ddl: &str, same_tx_view: bool, in_tx: bool, others: bool) -> World {
    let w = world(label);
    seed(&w, false, others);
    let mut op = operator("alice");
    if !same_tx_view {
        for q in [
            "CREATE VIEW vw AS SELECT id, body FROM u",
            "CREATE VIEW vt AS SELECT id, n FROM t",
        ] {
            auto(&w, "alice", &mut op, q);
        }
    }
    if !in_tx {
        for q in ddl.split(" ;; ") {
            auto(&w, "alice", &mut op, q);
        }
    }
    w
}

fn observe_pair(
    label: &str,
    ddl: &str,
    same_tx_view: bool,
    entry: Entry,
    sql: &str,
    others: bool,
) -> (String, String) {
    let a = vworld(&format!("{label}-a"), ddl, same_tx_view, true, others);
    let b = vworld(&format!("{label}-b"), ddl, same_tx_view, false, others);
    let ddls: Vec<&str> = ddl.split(" ;; ").collect();
    let ra = observe_one(&a, "alice", entry, &mut operator("alice"), &ddls, &[], sql);
    let rb = observe_one(&b, "alice", entry, &mut operator("alice"), &[], &[], sql);
    (norm(ra), norm(rb))
}

#[test]
fn accepted_forms_match_the_oracle_in_every_entry_prefix_and_ddl() {
    let mut bad = Vec::new();
    for (di, (ddl, v, w, same)) in DDLS.iter().enumerate() {
        for (name, body) in ACCEPTED {
            let body = body.replace("{V}", v).replace("{W}", w);
            for (pi, p) in PREFIXES.iter().enumerate() {
                for entry in [Entry::Simple, Entry::Ext] {
                    let sql = format!("{p}{body}");
                    let (a, b) = observe_pair(
                        &format!("s4332-{di}-{name}-{pi}-{entry:?}"),
                        ddl,
                        *same,
                        entry,
                        &sql,
                        true,
                    );
                    eprintln!(
                        "PROBE {ddl} / {name} [{p}] {entry:?} => {}",
                        a.chars().take(70).collect::<String>()
                    );
                    if a != b || is_error(&a) {
                        bad.push(format!("{ddl} / {name} [{p}] {entry:?}\n  A={a}\n  B={b}"));
                    }
                }
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// 拡張クエリの段（Parse を DDL の前・後に置く 2 通り）の結果が、基準の世界と一致する。
#[test]
fn extended_stages_match_the_oracle_for_both_parse_times() {
    for (name, body) in ACCEPTED {
        let body = body.replace("{V}", "vw").replace("{W}", "vt");
        for (pi, p) in PREFIXES.iter().enumerate().skip(1) {
            let sql = format!("{p}{body}");
            for at in [ParseAt::BeforeDdl, ParseAt::AfterDdl] {
                let mut got = Vec::new();
                for in_tx in [true, false] {
                    let mut s = operator("alice");
                    let w = vworld(
                        &format!("s4332-ext-{name}-{pi}-{at:?}-{in_tx}"),
                        DDL,
                        false,
                        in_tx,
                        false,
                    );
                    let (mut t, prepared) = open(&w, &mut s, in_tx, at, &sql);
                    got.push(stages(&w, "alice", &mut s, &mut t, &prepared, &[]));
                }
                assert_eq!(got[0], got[1], "{name} [{p}] {at:?}");
                assert_eq!(got[0].parse, "ok", "{name} [{p}] {at:?}");
                assert!(
                    !is_error(&got[0].execute),
                    "{name} [{p}] {at:?}: {:?}",
                    got[0]
                );
            }
        }
    }
}

/// 同じ Tx で足した列・作ったビューを読む形では、`output:` に新しい列が出る。
#[test]
fn output_lists_columns_added_in_the_same_transaction() {
    let w = vworld("s4332-output", DDL, true, true, false);
    let mut s = operator("alice");
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
    ok(&w.core, "alice", &mut s, &mut t, DDL);
    ok(
        &w.core,
        "alice",
        &mut s,
        &mut t,
        "CREATE VIEW vx AS SELECT id, body, extra FROM t",
    );
    let r = run(
        &w.core,
        "alice",
        &mut s,
        &mut t,
        "EXPLAIN (VERBOSE) WITH c AS (SELECT id, extra FROM vx) SELECT id, extra FROM c",
    );
    let text = norm(shown(&r));
    assert!(text.contains("output: id, extra"), "{text}");
    let r = run(
        &w.core,
        "alice",
        &mut s,
        &mut t,
        "EXPLAIN (VERBOSE) UPDATE t SET extra = vx.body FROM vx WHERE t.id = vx.id RETURNING t.id, t.extra",
    );
    let text = norm(shown(&r));
    assert!(text.contains("output: id, extra"), "{text}");
    ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK");
}

/// `EXPLAIN ANALYZE` の書き込みは、`ROLLBACK` の後に残らず、`COMMIT` の後は本体と同じ状態になる。
#[test]
fn analyze_side_effects_match_the_statement_after_rollback_and_commit() {
    let pairs: [(&str, &str); 3] = [
        (
            "UPDATE t SET body = vw.body FROM vw WHERE t.id = vw.id RETURNING t.id",
            "uf",
        ),
        ("DELETE FROM t USING vw WHERE t.id = vw.id", "du"),
        (
            "MERGE INTO t USING vw ON t.id = vw.id WHEN MATCHED THEN UPDATE SET body = vw.body \
             WHEN NOT MATCHED THEN INSERT (id, n, body) VALUES (vw.id, 0, vw.body)",
            "merge",
        ),
    ];
    let read = |w: &World| -> Vec<String> {
        let mut s = operator("alice");
        [READ_T, READ_U]
            .iter()
            .map(|q| shown(&w.core.execute_sql_in_session(&ctx("alice"), &mut s, q)))
            .collect()
    };
    for (stmt, label) in pairs {
        let ana = format!("{ANALYZE}{stmt}");
        for end in ["ROLLBACK", "COMMIT"] {
            let mut states = Vec::new();
            for (sql, in_tx) in [
                (stmt.to_string(), true),
                (ana.clone(), true),
                (ana.clone(), false),
            ] {
                let w = vworld(
                    &format!("s4332-fx-{label}-{end}-{}-{in_tx}", states.len()),
                    DDL,
                    false,
                    in_tx,
                    true,
                );
                let mut s = operator("alice");
                let mut t = w.core.new_session_transaction();
                ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
                if in_tx {
                    ok(&w.core, "alice", &mut s, &mut t, DDL);
                }
                let r = run(&w.core, "alice", &mut s, &mut t, &sql);
                assert!(
                    !matches!(code(&r), c if c != "OK"),
                    "{label}: {}",
                    shown(&r)
                );
                ok(&w.core, "alice", &mut s, &mut t, end);
                states.push(read(&w));
            }
            // 本体と ANALYZE（DDL を積む世界）は一致し、基準の世界の ANALYZE とも一致する。
            assert_eq!(states[0], states[1], "{label} {end}: stmt vs analyze");
            let base = read(&vworld("s4332-fx-base", DDL, false, true, true));
            if end == "ROLLBACK" {
                assert_eq!(states[1], base, "{label}: nothing remains");
            } else {
                assert_ne!(states[1], base, "{label}: the write is committed");
                assert_eq!(states[1], states[2], "{label}: oracle");
            }
        }
    }
}

/// トリガつきの対象（SCHEMA `s` の表）で、ビュー元・部分クエリ元の `EXPLAIN ANALYZE` の発火と効果が本体・基準と一致する。
#[test]
fn analyze_fires_triggers_like_the_statement() {
    let triggers = vec![
        trig("a", "AFTER UPDATE", "s.t", "ROW", "recm"),
        trig("d", "AFTER DELETE", "s.t", "ROW", "recm"),
    ];
    let mut world = tg_world(&triggers);
    world.push("CREATE VIEW tg_vsrc AS SELECT id, v FROM tg_src".to_string());
    let extra = strs(&world);
    for (label, stmt) in [
        (
            "uf-view",
            "UPDATE s.t AS x SET v = 9 FROM tg_vsrc AS q WHERE x.id = q.id",
        ),
        (
            "du-view",
            "DELETE FROM s.t AS x USING tg_vsrc AS q WHERE x.id = q.id",
        ),
        (
            "merge-view",
            "MERGE INTO s.t AS x USING tg_vsrc AS q ON x.id = q.id WHEN MATCHED THEN UPDATE SET v = q.v",
        ),
        (
            "merge-subquery",
            "MERGE INTO s.t AS x USING (SELECT id, v FROM tg_src) AS q ON x.id = q.id WHEN MATCHED THEN DELETE",
        ),
    ] {
        let ana = format!("{ANALYZE}{stmt}");
        let st = format!("EXPLAIN {stmt}");
        let run = |ddl, stmts: &[&str], end| run_simple(label, ddl, &extra, stmts, &TG_PROBES, end);
        let plain = run(Ddl::InTx, &[stmt], "ROLLBACK");
        assert_ne!(plain.probes, BASE_PROBES, "{label}: the statement fires");
        let got = run(Ddl::InTx, &[&ana], "ROLLBACK");
        assert_eq!(got.probes, plain.probes, "{label}: analyze vs plain");
        assert_eq!(got.after, BASE_PROBES, "{label}: nothing remains");
        assert_eq!(got, run(Ddl::Committed, &[&ana], "ROLLBACK"), "{label}: oracle");
        let got_c = run(Ddl::InTx, &[&ana], "COMMIT");
        let plain_c = run(Ddl::InTx, &[stmt], "COMMIT");
        assert_eq!(got_c.after, plain_c.after, "{label}: commit");
        let stat = run(Ddl::InTx, &[&st], "COMMIT");
        assert_eq!(stat.after, BASE_PROBES, "{label}: static EXPLAIN fires nothing");
    }
}

/// `ROLLBACK TO` の後の積み直し、存在しない名前の `42P01`、3 テナントの越境、世代の再利用。
#[test]
fn savepoint_restack_missing_names_and_three_tenants() {
    for others in [false, true] {
        let w = vworld(&format!("s4332-sp-{others}"), DDL, false, true, others);
        let mut s = operator("alice");
        let mut t = w.core.new_session_transaction();
        ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
        ok(&w.core, "alice", &mut s, &mut t, "SAVEPOINT sp0");
        ok(&w.core, "alice", &mut s, &mut t, DDL);
        let q = format!("{ANALYZE}UPDATE t SET extra = vw.body FROM vw WHERE t.id = vw.id");
        let first = norm(shown(&run(&w.core, "alice", &mut s, &mut t, &q)));
        assert!(first.contains("EXPLAIN ["), "{first}");
        assert!(
            !first.contains("bob") && !first.contains("carol"),
            "{first}"
        );
        ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK TO sp0");
        // 列が無い世界では 42703、積み直すと同じ応答に戻る（世代が同じでも古い答えを返さない）。
        let gone = shown(&run(&w.core, "alice", &mut s, &mut t, &q));
        assert!(gone.starts_with("42703"), "{gone}");
        ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK TO sp0");
        ok(&w.core, "alice", &mut s, &mut t, DDL);
        let again = norm(shown(&run(&w.core, "alice", &mut s, &mut t, &q)));
        assert_eq!(first, again);
        // 存在しない名前は他テナントの有無によらず 42P01。
        let nope = shown(&run(
            &w.core,
            "alice",
            &mut s,
            &mut t,
            "EXPLAIN SELECT id FROM nope_vw",
        ));
        assert!(nope.starts_with("42P01"), "{nope}");
        ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK");
        // 未確定の列は他セッション・他テナントから見えない。
        for tenant in ["alice", "bob", "carol"] {
            let mut o = operator(tenant);
            let r = w
                .core
                .execute_sql_in_session(&ctx(tenant), &mut o, "SELECT extra FROM t");
            assert!(shown(&r).starts_with("42703"), "{tenant}: {}", shown(&r));
        }
    }
}

/// 同じ Tx で作ったビューは、別セッション・他テナントから見えない（`42P01`）。
#[test]
fn uncommitted_view_is_invisible_to_other_sessions_and_tenants() {
    let w = vworld(
        "s4332-invisible",
        "CREATE VIEW vz AS SELECT id, body FROM u",
        true,
        true,
        true,
    );
    let mut s = operator("alice");
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
    ok(
        &w.core,
        "alice",
        &mut s,
        &mut t,
        "CREATE VIEW vz AS SELECT id, body FROM u",
    );
    let r = run(
        &w.core,
        "alice",
        &mut s,
        &mut t,
        "EXPLAIN MERGE INTO t USING vz ON t.id = vz.id WHEN MATCHED THEN DELETE",
    );
    assert!(!is_error(&norm(shown(&r))), "{}", shown(&r));
    for tenant in ["alice", "bob", "carol"] {
        let mut o = operator(tenant);
        let r = w
            .core
            .execute_sql_in_session(&ctx(tenant), &mut o, "EXPLAIN SELECT id FROM vz");
        assert!(shown(&r).starts_with("42P01"), "{tenant}: {}", shown(&r));
    }
    ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK");
}

/// 残る拒否は固定文言で、名前・件数・他テナントの有無を含まず、他テナントの有無で変わらない。
// tracked: #3534, #4333
// intentional: docs/design/explicit-transaction.md
#[test]
fn remaining_rejections_are_fixed_and_do_not_leak() {
    // (名前, 事前の DDL, 文, 期待する SQLSTATE)。注記は関数直前に書く（行ごとの受け皿は設計記録の表）。
    let cases: &[(&str, &str, &str, &str)] = &[
        (
            "merge-subquery-over-view",
            "CREATE VIEW vw AS SELECT id, body FROM u",
            "MERGE INTO t USING (SELECT id, body FROM vw) AS q ON t.id = q.id WHEN MATCHED THEN DELETE",
            "0A000",
        ),
        (
            "merge-both-views",
            "CREATE VIEW vw AS SELECT id, body FROM u ;; CREATE VIEW vv AS SELECT id, body FROM t",
            "MERGE INTO vv USING vw ON vv.id = vw.id WHEN MATCHED THEN DELETE",
            "0A000",
        ),
        (
            "update-from-matview",
            "CREATE MATERIALIZED VIEW mv AS SELECT id, n FROM t",
            "UPDATE t SET body = m.id FROM mv AS m WHERE t.id = m.id",
            "0A000",
        ),
        (
            "merge-matview-source",
            "CREATE MATERIALIZED VIEW mv AS SELECT id, n FROM t",
            "MERGE INTO t USING mv ON t.id = mv.id WHEN MATCHED THEN DELETE",
            "0A000",
        ),
    ];
    for (name, setup, body, want) in cases {
        for p in &PREFIXES[1..] {
            let sql = format!("{p}{body}");
            let mut seen = Vec::new();
            for others in [false, true] {
                let mk = |in_tx: bool| {
                    let w = world(&format!("s4332-rej-{name}-{others}-{in_tx}"));
                    seed(&w, false, others);
                    let mut op = operator("alice");
                    for q in setup.split(" ;; ") {
                        auto(&w, "alice", &mut op, q);
                    }
                    if !in_tx {
                        auto(&w, "alice", &mut op, DDL);
                    }
                    w
                };
                let a = observe_one(
                    &mk(true),
                    "alice",
                    Entry::Simple,
                    &mut operator("alice"),
                    &[DDL],
                    &[],
                    &sql,
                );
                let b = observe_one(
                    &mk(false),
                    "alice",
                    Entry::Simple,
                    &mut operator("alice"),
                    &[],
                    &[],
                    &sql,
                );
                assert!(a.starts_with(want), "{name} [{p}]: {a}");
                for needle in ["vw", "vv", "mv", "alice", "bob", "carol", "extra"] {
                    assert!(!a.contains(needle), "{name} [{p}] leaks {needle}: {a}");
                }
                // 基準が拒否する形は同じ SQLSTATE で拒否する。
                if is_error(&b) {
                    assert_eq!(&a[..5], &b[..5], "{name} [{p}]");
                }
                seen.push(a);
            }
            assert_eq!(
                seen[0], seen[1],
                "{name} [{p}]: other tenants must not change it"
            );
        }
    }
}
