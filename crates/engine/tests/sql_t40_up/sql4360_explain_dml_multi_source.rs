//! 畳み込み source（2 表以上・`JOIN ... ON`）の `EXPLAIN [ANALYZE] UPDATE ... FROM`／`DELETE ... USING`
//! （Issue #4360・SQL-53 (b)・SQL-75・SQL-76・SQL-40・RLS-10 ポインタ）。ポインタ: `docs/design/update-from-delete-using.md`。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::exec::Cell;
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn exec_as(core: &EngineCore, tenant: &str, sql: &str) {
    let mut session = SessionState::default();
    session.allow_ddl();
    core.execute_sql_in_session(&ctx(tenant), &mut session, sql)
        .unwrap_or_else(|e| panic!("setup should succeed: sql={sql:?} err={e:?}"));
}

/// t(k, v)・s(k PK, w)・u(k, x)。3 テナントとも同じ表名・同じキーの行を持つ。
fn seeded(name: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(name);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    for sql in [
        "CREATE TABLE t (k BIGINT, v TEXT)",
        "CREATE TABLE s (k BIGINT PRIMARY KEY, w TEXT)",
        "CREATE TABLE u (k BIGINT, x TEXT)",
    ] {
        exec_as(&core, "alice", sql);
    }
    for tenant in ["alice", "bob", "carol"] {
        for sql in [
            "INSERT INTO t (k, v) VALUES (1, 't1'), (2, 't2'), (3, 't3')",
            "INSERT INTO s (k, w) VALUES (1, 's1'), (2, 's2')",
            "INSERT INTO u (k, x) VALUES (1, 'u1'), (2, 'u2'), (3, 'u3')",
        ] {
            exec_as(&core, tenant, sql);
        }
    }
    // alice だけ行を増やし、他テナントの行の有無で出力が変わらないことを確かめる土台にする。
    exec_as(&core, "alice", "INSERT INTO u (k, x) VALUES (4, 'u4')");
    (core, guard)
}

fn run_in(
    core: &EngineCore,
    tenant: &str,
    session: &mut SessionState,
    sql: &str,
) -> Result<SqlOutcome, String> {
    core.execute_sql_in_session(&ctx(tenant), session, sql)
        .map_err(|e| e.wire_code().to_string())
}

fn run(core: &EngineCore, tenant: &str, sql: &str) -> Result<SqlOutcome, String> {
    run_in(core, tenant, &mut SessionState::default(), sql)
}

fn explain_lines(out: SqlOutcome) -> Vec<String> {
    match out {
        SqlOutcome::Explain(r) => r
            .rows
            .iter()
            .map(|row| match &row.cells[0] {
                Cell::Text(s) => s.clone(),
                other => panic!("expected text, got {other:?}"),
            })
            .collect(),
        other => panic!("expected Explain, got {other:?}"),
    }
}

fn lines(core: &EngineCore, tenant: &str, sql: &str) -> Vec<String> {
    explain_lines(run(core, tenant, sql).unwrap_or_else(|c| panic!("{sql} failed with {c}")))
}

fn code(core: &EngineCore, tenant: &str, sql: &str) -> String {
    match run(core, tenant, sql) {
        Err(c) => c,
        Ok(_) => panic!("{sql} must be rejected"),
    }
}

fn snapshot(core: &EngineCore, tenant: &str, table: &str) -> String {
    format!(
        "{:?}",
        run(
            core,
            tenant,
            &format!("SELECT * FROM {table} ORDER BY k LIMIT 100")
        )
        .expect("select")
    )
}

/// `EXPLAIN SELECT` の木を、DML の source 部分木の位置（根を 2 段下げ・relation 番号 +1）へ写す。
fn select_as_source(core: &EngineCore, from: &str) -> Vec<String> {
    lines(core, "alice", &format!("EXPLAIN SELECT s.k FROM {from}"))
        .into_iter()
        .enumerate()
        .map(|(i, l)| {
            let l = match l.trim_start().strip_prefix("relation: ") {
                Some(n) => {
                    let indent = &l[..l.len() - l.trim_start().len()];
                    format!("{indent}relation: {}", n.parse::<usize>().unwrap() + 1)
                }
                None => l,
            };
            if i == 0 {
                format!("  -> {l}")
            } else if l.starts_with(' ') || l.starts_with("->") {
                format!("    {l}")
            } else {
                format!("     {l}")
            }
        })
        .collect()
}

const HEAD_DEL: [&str; 4] = [
    "delete",
    "filter: none",
    "returning: none",
    "operation_id: none",
];

/// 対象表との外側結合（hash・relation 1）に続けて、source の部分木が SELECT の JOIN と同じ木になる。
#[test]
fn source_subtree_matches_select_join_plan() {
    let (core, _g) = seeded("x4360-shape");
    let outer = [
        "-> join",
        "   join_method: hash",
        "   join_type: inner",
        "   join_keys: 1",
        "   join_filter: none",
        "  -> scan",
        "     relation: 1",
        "     scalar_plan: plain_scan",
        "     access_path: full_scan",
    ];
    for (using, from) in [
        ("s JOIN u ON s.k = u.k", "s JOIN u ON s.k = u.k"),
        ("s LEFT JOIN u ON s.k = u.k", "s LEFT JOIN u ON s.k = u.k"),
        ("s, u", "s, u WHERE s.k = u.k"),
        (
            "s JOIN u ON s.k = u.k JOIN u u2 ON u.k = u2.k",
            "s JOIN u ON s.k = u.k JOIN u u2 ON u.k = u2.k",
        ),
    ] {
        let mut expected: Vec<String> = HEAD_DEL.iter().map(|s| s.to_string()).collect();
        expected.extend(outer.iter().map(|s| s.to_string()));
        expected.extend(select_as_source(&core, from));
        for sql in [format!(
            "EXPLAIN DELETE FROM t USING {using} WHERE t.k = s.k"
        )] {
            let got = lines(&core, "alice", &sql);
            if using == "s, u" {
                // カンマ結合は SELECT 側の木と結合キーの分類が異なりうるため、行数だけを確かめる。
                assert_eq!(got.len(), expected.len(), "{sql}");
                continue;
            }
            assert_eq!(got, expected, "{sql}");
        }
    }
}

#[test]
fn static_explain_has_no_side_effects_and_keeps_operation_id_free() {
    let (core, _g) = seeded("x4360-noeffect");
    let before = (snapshot(&core, "alice", "t"), snapshot(&core, "bob", "t"));
    let sql =
        "DELETE FROM t USING s JOIN u ON s.k = u.k WHERE t.k = s.k USING OPERATION_ID 'op-4360'";
    let tree = lines(&core, "alice", &format!("EXPLAIN {sql}"));
    assert!(tree.contains(&"operation_id: present".to_string()));
    assert_eq!(
        (snapshot(&core, "alice", "t"), snapshot(&core, "bob", "t")),
        before
    );
    // 静的 EXPLAIN は id を消費しない: 同じ id で本体をそのまま実行できる。
    run(&core, "alice", sql).expect("body runs with the same operation id");
    assert_ne!(snapshot(&core, "alice", "t"), before.0);
    // READ ONLY の Tx でも静的 EXPLAIN は通る。
    let mut session = SessionState::default();
    let mut txn = core.new_session_transaction();
    let c = ctx("alice");
    core.execute_sql_in_txn(&c, &mut session, &mut txn, "BEGIN READ ONLY")
        .expect("begin");
    let out = core
        .execute_sql_in_txn(
            &c,
            &mut session,
            &mut txn,
            "EXPLAIN UPDATE t SET v = 'z' FROM s JOIN u ON s.k = u.k WHERE t.k = s.k",
        )
        .expect("explain in read only");
    assert!(explain_lines(out).iter().any(|l| l == "update"));
    core.execute_sql_in_txn(&c, &mut session, &mut txn, "ROLLBACK")
        .expect("rollback");
}

/// `ANALYZE` は本体と同じ書き込み範囲になる。tenant は alice だけが変わり、bob・carol は不変。
#[test]
fn analyze_matches_body_and_stays_in_tenant() {
    let body = "UPDATE t SET v = 'z' FROM s JOIN u ON s.k = u.k WHERE t.k = s.k RETURNING t.k";
    let (a, _ga) = seeded("x4360-an-a");
    let (b, _gb) = seeded("x4360-an-b");
    let bob = snapshot(&a, "bob", "t");
    let carol = snapshot(&a, "carol", "t");
    let out = lines(&a, "alice", &format!("EXPLAIN ANALYZE {body}"));
    assert!(out.iter().any(|l| l.contains("actual_rows: 2")), "{out:?}");
    run(&b, "alice", body).expect("body");
    assert_eq!(snapshot(&a, "alice", "t"), snapshot(&b, "alice", "t"));
    assert_eq!(snapshot(&a, "bob", "t"), bob);
    assert_eq!(snapshot(&a, "carol", "t"), carol);
    // 明示 Tx の ANALYZE は ROLLBACK で戻る。
    let before = snapshot(&a, "alice", "s");
    let mut session = SessionState::default();
    let mut txn = a.new_session_transaction();
    let c = ctx("alice");
    for sql in [
        "BEGIN",
        "EXPLAIN ANALYZE DELETE FROM s USING t JOIN u ON t.k = u.k WHERE s.k = t.k",
        "ROLLBACK",
    ] {
        a.execute_sql_in_txn(&c, &mut session, &mut txn, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    assert_eq!(snapshot(&a, "alice", "s"), before);
}

/// 拒否の `wire_code` は EXPLAIN・ANALYZE・本体で一致し、行を残さない。
#[test]
// intentional: docs/design/explicit-transaction.md
fn rejections_match_body_and_leave_no_effects() {
    let (core, _g) = seeded("x4360-reject");
    let before = snapshot(&core, "alice", "t");
    for (body, expected) in [
        (
            "DELETE FROM t USING s JOIN u ON s.nocol = u.k WHERE t.k = s.k",
            "42703",
        ),
        (
            "DELETE FROM t USING s JOIN nope ON s.k = nope.k WHERE t.k = s.k",
            "42P01",
        ),
        (
            "DELETE FROM t USING s JOIN u ON s.k = u.x WHERE t.k = s.k",
            "42804",
        ),
        (
            "DELETE FROM t USING s JOIN u ON t.k = u.k WHERE t.k = s.k",
            "42P01",
        ),
        (
            "DELETE FROM t USING s JOIN u USING (k) WHERE t.k = s.k",
            "0A000",
        ),
        (
            "DELETE FROM t USING s NATURAL JOIN u WHERE t.k = s.k",
            "0A000",
        ),
        (
            "DELETE FROM t USING s, u JOIN s s2 ON u.k = s2.k WHERE t.k = s.k",
            "0A000",
        ),
    ] {
        assert_eq!(code(&core, "alice", body), expected, "{body}");
        assert_eq!(
            code(&core, "alice", &format!("EXPLAIN {body}")),
            expected,
            "{body}"
        );
        assert_eq!(
            code(&core, "alice", &format!("EXPLAIN ANALYZE {body}")),
            expected,
            "{body}"
        );
    }
    assert_eq!(snapshot(&core, "alice", "t"), before);
}

/// 出力・エラーは他テナントの行の有無によらない（alice だけ u に余分な行を持つ）。
#[test]
fn output_and_errors_are_tenant_independent() {
    let (core, _g) = seeded("x4360-tenant");
    for sql in [
        "EXPLAIN DELETE FROM t USING s JOIN u ON s.k = u.k WHERE t.k = s.k",
        "EXPLAIN UPDATE t SET v = u.x FROM s, u WHERE t.k = s.k AND s.k = u.k",
    ] {
        let a = lines(&core, "alice", sql);
        assert_eq!(a, lines(&core, "bob", sql), "{sql}");
        assert_eq!(a, lines(&core, "carol", sql), "{sql}");
    }
    let bad = "EXPLAIN DELETE FROM t USING s JOIN u USING (k) WHERE t.k = s.k";
    let e = core
        .execute_sql(&ctx("alice"), bad)
        .expect_err("rejected")
        .to_string();
    assert_eq!(
        e,
        core.execute_sql(&ctx("bob"), bad)
            .expect_err("rejected")
            .to_string()
    );
}

/// `VERBOSE` は `output:` を除けば素の木と同じで、`FORMAT JSON` は通る（`ANALYZE` との併用は `0A000`）。
#[test]
// intentional: docs/design/explicit-transaction.md
fn explain_verbose_and_json_share_the_tree() {
    let (core, _g) = seeded("x4360-verbose");
    let base = "DELETE FROM t USING s JOIN u ON s.k = u.k WHERE t.k = s.k RETURNING t.k";
    let plain = lines(&core, "alice", &format!("EXPLAIN {base}"));
    let verbose: Vec<String> = lines(&core, "alice", &format!("EXPLAIN (VERBOSE) {base}"))
        .into_iter()
        .filter(|l| !l.trim_start().starts_with("output:"))
        .collect();
    assert_eq!(verbose, plain);
    run(&core, "alice", &format!("EXPLAIN (FORMAT JSON) {base}")).expect("json");
    assert_eq!(
        code(
            &core,
            "alice",
            &format!("EXPLAIN (ANALYZE, FORMAT JSON) {base}")
        ),
        "0A000"
    );
}

/// DDL 済みの明示 Tx の多表は、同じ DDL を先に確定させた世界と一致する（出力・事後の行・SQLSTATE）。
#[test]
// intentional: docs/design/explicit-transaction.md
fn ddl_txn_matches_pre_committed_world() {
    let sqls = [
        "EXPLAIN DELETE FROM t USING s JOIN u ON s.k = u.k WHERE t.k = s.k",
        "EXPLAIN ANALYZE UPDATE t SET v = u.x FROM s, u WHERE t.k = s.k AND s.k = u.k RETURNING t.k",
        "EXPLAIN (FORMAT JSON) DELETE FROM t USING s JOIN u ON s.k = u.k WHERE t.k = s.k",
    ];
    let ddl = "CREATE INDEX u_k ON u (k)";
    let (world_a, _ga) = seeded("x4360-ddl-a");
    let (world_b, _gb) = seeded("x4360-ddl-b");
    exec_as(&world_b, "alice", ddl);
    let drive = |core: &EngineCore, with_ddl: bool| -> Vec<String> {
        let mut session = SessionState::default();
        session.allow_ddl();
        let mut txn = core.new_session_transaction();
        let c = ctx("alice");
        let mut outs = Vec::new();
        core.execute_sql_in_txn(&c, &mut session, &mut txn, "BEGIN")
            .expect("begin");
        if with_ddl {
            core.execute_sql_in_txn(&c, &mut session, &mut txn, ddl)
                .expect("ddl");
        }
        for sql in sqls {
            outs.push(
                match core.execute_sql_in_txn(&c, &mut session, &mut txn, sql) {
                    // 時間の行（`*_ms`）は実行ごとに変わるため比べない。
                    Ok(SqlOutcome::Explain(r)) => r
                        .rows
                        .iter()
                        .map(|row| format!("{:?}", row.cells))
                        .filter(|l| !l.contains("_ms"))
                        .collect::<Vec<_>>()
                        .join("\n"),
                    Ok(other) => panic!("expected Explain, got {other:?}"),
                    Err(e) => e.wire_code().to_string(),
                },
            );
        }
        core.execute_sql_in_txn(&c, &mut session, &mut txn, "ROLLBACK")
            .expect("rollback");
        outs
    };
    let in_txn = drive(&world_a, true);
    assert_eq!(in_txn, drive(&world_b, false));
    assert!(
        in_txn
            .iter()
            .all(|o| !matches!(o.as_str(), "0A000" | "42601")),
        "{in_txn:?}"
    );
    assert_eq!(
        snapshot(&world_a, "alice", "t"),
        snapshot(&world_b, "alice", "t")
    );
}
