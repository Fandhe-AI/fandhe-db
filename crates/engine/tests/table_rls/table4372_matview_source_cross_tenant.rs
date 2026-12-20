//! matview を元にする結合 DML・`MERGE` の 3 テナント越境の結合テスト（Issue #4372。TABLE-42・RLS-10・SQL-53 (b)・SQL-79 の
//! ポインタ）。alice・bob・carol の各文脈の実体の内容を変え、次の規則を固定する。
//!
//! 1. 元に現れる行は実行者の文脈に完全一致する実体の行だけ（他テナントの実体・基表の行は現れない）
//! 2. 実体が無い文脈（実体化対象に注入していない・`WITH NO DATA`）は固定の `55000` で、どちらの理由かも他テナントの
//!    有無も区別できない
//! 3. alice の応答（件数・SQLSTATE・文言）は、bob の実体・行の有無で変わらない
//! 4. エラー文言は他テナント名・行の値を含まない

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::Cell;
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::matview_jobs::drain_materialization_jobs;
use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn ddl_session() -> SessionState {
    let mut session = SessionState::default();
    session.allow_ddl();
    session
}

fn rows_of(q: &engine::sql::exec::QueryResult) -> String {
    q.rows
        .iter()
        .map(|r| {
            r.cells
                .iter()
                .map(|c| match c {
                    Cell::Text(s) => s.clone(),
                    Cell::SignedInteger(n) => n.to_string(),
                    Cell::Null => "NULL".to_string(),
                    other => format!("{other:?}"),
                })
                .collect::<Vec<_>>()
                .join(",")
        })
        .collect::<Vec<_>>()
        .join(";")
}

/// 応答の簡約表示（成功は件数・行、失敗は SQLSTATE と文言）。
fn show(r: &Result<SqlOutcome, SqlSurfaceError>) -> String {
    match r {
        Ok(SqlOutcome::Query(q)) => rows_of(q),
        Ok(SqlOutcome::Update(o)) => format!("UPDATE {}", o.rows_affected),
        Ok(SqlOutcome::Delete(o)) => format!("DELETE {}", o.rows_affected),
        Ok(SqlOutcome::Merge(o)) => format!("MERGE {}", o.rows_affected),
        Ok(SqlOutcome::Returning(o)) => {
            format!("RETURNING {} [{}]", o.rows_affected, rows_of(&o.result))
        }
        Ok(other) => format!("{other:?}"),
        Err(e) => format!("ERR {}: {e}", e.wire_code()),
    }
}

fn auto(core: &EngineCore, tenant: &str, sql: &str) -> String {
    let mut s = ddl_session();
    show(&core.execute_sql_in_session(&ctx(tenant), &mut s, sql))
}

fn auto_ok(core: &EngineCore, tenant: &str, sql: &str) {
    let mut s = ddl_session();
    core.execute_sql_in_session(&ctx(tenant), &mut s, sql)
        .unwrap_or_else(|e| panic!("{tenant}: {sql}: {e:?}"));
}

/// 世界の構成。`injected` が実体化対象の文脈、`bob_rows` が bob の基表の行の有無。
struct Spec {
    injected: &'static [&'static str],
    bob_rows: bool,
    /// matview を `WITH NO DATA` で作るか。
    no_data: bool,
}

const FULL: Spec = Spec {
    injected: &["alice", "bob", "carol"],
    bob_rows: true,
    no_data: false,
};

fn world(label: &str, spec: &Spec) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_materialization_contexts(spec.injected.iter().map(|t| ctx(t)).collect::<Vec<_>>());
    for sql in [
        "CREATE TABLE t (id INT PRIMARY KEY, body TEXT)",
        "CREATE TABLE u (id INT PRIMARY KEY, body TEXT)",
    ] {
        auto_ok(&core, "alice", sql);
    }
    let mut n = 0;
    let mut put = |tenant: &str, table: &str, id: i32, body: &str| {
        n += 1;
        auto_ok(
            &core,
            tenant,
            &format!("INSERT INTO {table} (id, body) VALUES ({id}, '{body}') USING OPERATION_ID 'seed-{n}'"),
        );
    };
    for tenant in ["alice", "bob", "carol"] {
        if tenant == "bob" && !spec.bob_rows {
            continue;
        }
        for id in 1..=4 {
            put(tenant, "t", id, &format!("{tenant}-t{id}"));
        }
    }
    for (tenant, ids) in [
        ("alice", &[1, 2][..]),
        ("bob", &[1, 3, 4][..]),
        ("carol", &[2][..]),
    ] {
        if tenant == "bob" && !spec.bob_rows {
            continue;
        }
        for &id in ids {
            put(tenant, "u", id, &format!("{tenant}-u{id}"));
        }
    }
    let with = if spec.no_data { " WITH NO DATA" } else { "" };
    auto_ok(
        &core,
        "alice",
        &format!("CREATE MATERIALIZED VIEW mv AS SELECT id, body FROM u{with}"),
    );
    drain_materialization_jobs(&core);
    (core, guard)
}

const READ_T: &str = "SELECT id, body FROM t ORDER BY id";
const UPD: &str = "UPDATE t SET body = mv.body FROM mv WHERE t.id = mv.id";
const DEL: &str = "DELETE FROM t USING mv WHERE t.id = mv.id";
const MERGE: &str = "MERGE INTO t USING mv ON t.id = mv.id WHEN MATCHED THEN UPDATE SET body = mv.body WHEN NOT MATCHED THEN INSERT (id, body) VALUES (mv.id, mv.body)";

/// 1 文ぶんの期待。`(statement, 動詞, [(tenant, 期待する件数, 事後の `t` の行)])`。
type Case<'a> = (&'a str, &'a str, &'a [(&'a str, &'a str, &'a str)]);

/// 各テナントの結合 DML・`MERGE` は、自分の文脈の実体の行だけを元にする。
#[test]
fn each_tenant_sees_only_its_own_materialization() {
    // (statement, 期待する件数, 事後の `t` の行) を tenant ごとに。
    let expect: &[Case] = &[
        (
            UPD,
            "UPDATE",
            &[
                (
                    "alice",
                    "UPDATE 2",
                    "1,alice-u1;2,alice-u2;3,alice-t3;4,alice-t4",
                ),
                ("bob", "UPDATE 3", "1,bob-u1;2,bob-t2;3,bob-u3;4,bob-u4"),
                (
                    "carol",
                    "UPDATE 1",
                    "1,carol-t1;2,carol-u2;3,carol-t3;4,carol-t4",
                ),
            ],
        ),
        (
            DEL,
            "DELETE",
            &[
                ("alice", "DELETE 2", "3,alice-t3;4,alice-t4"),
                ("bob", "DELETE 3", "2,bob-t2"),
                ("carol", "DELETE 1", "1,carol-t1;3,carol-t3;4,carol-t4"),
            ],
        ),
        (
            MERGE,
            "MERGE",
            &[
                (
                    "alice",
                    "MERGE 2",
                    "1,alice-u1;2,alice-u2;3,alice-t3;4,alice-t4",
                ),
                ("bob", "MERGE 3", "1,bob-u1;2,bob-t2;3,bob-u3;4,bob-u4"),
                (
                    "carol",
                    "MERGE 1",
                    "1,carol-t1;2,carol-u2;3,carol-t3;4,carol-t4",
                ),
            ],
        ),
    ];
    for (i, (sql, _, per_tenant)) in expect.iter().enumerate() {
        for (tenant, want, after) in *per_tenant {
            let (core, _g) = world(&format!("table4372-own-{i}-{tenant}"), &FULL);
            let before: Vec<String> = ["alice", "bob", "carol"]
                .iter()
                .map(|t| auto(&core, t, READ_T))
                .collect();
            assert_eq!(auto(&core, tenant, sql), *want, "{tenant}: {sql}");
            assert_eq!(auto(&core, tenant, READ_T), *after, "{tenant}: {sql}");
            // 他テナントの `t` は変わらない。
            for (j, other) in ["alice", "bob", "carol"].iter().enumerate() {
                if other != tenant {
                    assert_eq!(auto(&core, other, READ_T), before[j], "{tenant} -> {other}");
                }
            }
        }
    }
}

/// `RETURNING` に他テナントの行・値は現れない。
#[test]
fn returning_never_exposes_another_tenants_rows() {
    let (core, _g) = world("table4372-returning", &FULL);
    let got = auto(
        &core,
        "alice",
        "UPDATE t SET body = mv.body FROM mv WHERE t.id = mv.id RETURNING t.id, mv.body",
    );
    assert_eq!(got, "RETURNING 2 [1,alice-u1;2,alice-u2]");
    let got = auto(
        &core,
        "carol",
        "DELETE FROM t USING mv WHERE t.id = mv.id RETURNING t.id, mv.body",
    );
    assert_eq!(got, "RETURNING 1 [2,carol-u2]");
}

/// alice の応答は、bob の実体・基表の行の有無で変わらない（件数・SQLSTATE・文言・事後の状態）。
#[test]
fn alices_responses_do_not_depend_on_bobs_data() {
    let worlds = [
        ("full", FULL),
        (
            "no-bob-rows",
            Spec {
                bob_rows: false,
                ..FULL
            },
        ),
        (
            "bob-not-injected",
            Spec {
                injected: &["alice", "carol"],
                ..FULL
            },
        ),
    ];
    for sql in [UPD, DEL, MERGE] {
        let mut seen: Vec<(String, String)> = Vec::new();
        for (name, spec) in &worlds {
            let (core, _g) = world(&format!("table4372-indep-{name}"), spec);
            let resp = auto(&core, "alice", sql);
            seen.push((resp, auto(&core, "alice", READ_T)));
        }
        assert!(
            seen.windows(2).all(|w| w[0] == w[1]),
            "{sql}: alice must not observe bob: {seen:?}"
        );
    }
}

/// 実体が無い文脈（実体化対象に注入していない・`WITH NO DATA`）は、どちらも同じ固定の `55000`。他テナントの
/// 名前・行の値を含まず、行は書かれない。
#[test]
fn missing_materialization_is_one_fixed_55000() {
    let (not_injected, _g1) = world(
        "table4372-missing-ctx",
        &Spec {
            injected: &["alice", "carol"],
            ..FULL
        },
    );
    let (no_data, _g2) = world(
        "table4372-missing-nodata",
        &Spec {
            no_data: true,
            ..FULL
        },
    );
    for sql in [UPD, DEL, MERGE] {
        let a = auto(&not_injected, "bob", sql);
        let b = auto(&no_data, "bob", sql);
        assert!(a.starts_with("ERR 55000"), "{sql}: {a}");
        assert_eq!(a, b, "{sql}: reason must be indistinguishable");
        for needle in ["alice", "carol", "bob", "u1", "u2", "u3"] {
            assert!(!a.contains(needle), "{sql}: leaks {needle}: {a}");
        }
        assert_eq!(
            auto(&not_injected, "bob", READ_T),
            "1,bob-t1;2,bob-t2;3,bob-t3;4,bob-t4"
        );
    }
}
