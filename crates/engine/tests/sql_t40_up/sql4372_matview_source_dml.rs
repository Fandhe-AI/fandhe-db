//! matview を元（source）にする結合 DML・`MERGE` の結合テスト（Issue #4372。SQL-53 (b)・SQL-79・SQL-80・TABLE-42・
//! RLS-10・RECOVER-10/11 のポインタ。設計記録: `docs/design/update-from-delete-using.md` の「matview を元にする形」）。
//!
//! 絶対値は PostgreSQL 17.11 実機（`scripts/pg17_compare/matview_source/matview_source.scn`）の応答と一致させている。
//! 元の行は実行者の文脈の実体（REFRESH 時点の固定）だけで、拒否は副作用（行・台帳）を残さない。3 テナントの越境は
//! `table_rls/table4372_matview_source_cross_tenant.rs`。

use std::sync::Arc;

use engine::core::{EngineCore, PreparedSql};
use engine::join_limits::JoinSizeLimits;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::Cell;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        CleanupGuard(path),
    )
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn ddl_session() -> SessionState {
    let mut session = SessionState::default();
    session.allow_ddl();
    session
}

fn cell(c: &Cell) -> String {
    match c {
        Cell::Null => "NULL".to_string(),
        Cell::SignedInteger(n) => n.to_string(),
        Cell::Text(s) => s.clone(),
        other => format!("{other:?}"),
    }
}

fn rows_of(q: &engine::sql::exec::QueryResult) -> String {
    q.rows
        .iter()
        .map(|r| r.cells.iter().map(cell).collect::<Vec<_>>().join(","))
        .collect::<Vec<_>>()
        .join(";")
}

/// 結果の簡約表示。成功は件数・行、失敗は `ERR <SQLSTATE>`。
fn verdict(r: &Result<SqlOutcome, SqlSurfaceError>) -> String {
    match r {
        Ok(SqlOutcome::Query(q)) => rows_of(q),
        Ok(SqlOutcome::Update(o)) => format!("UPDATE {}", o.rows_affected),
        Ok(SqlOutcome::Delete(o)) => format!("DELETE {}", o.rows_affected),
        Ok(SqlOutcome::Merge(o)) => format!("MERGE {}", o.rows_affected),
        Ok(SqlOutcome::Returning(o)) => {
            format!("RETURNING {} [{}]", o.rows_affected, rows_of(&o.result))
        }
        Ok(other) => format!("{other:?}"),
        Err(e) => format!("ERR {}", e.wire_code()),
    }
}

fn auto(core: &EngineCore, tenant: &str, sql: &str) -> String {
    let mut s = ddl_session();
    verdict(&core.execute_sql_in_session(&ctx(tenant), &mut s, sql))
}

fn auto_ok(core: &EngineCore, tenant: &str, sql: &str) {
    let mut s = ddl_session();
    core.execute_sql_in_session(&ctx(tenant), &mut s, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn run<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx("alice"), session, txn, sql)
}

fn run_s<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> String {
    verdict(&run(core, session, txn, sql))
}

const SETUP: &[&str] = &[
    "CREATE TABLE t (id INT PRIMARY KEY, k TEXT, x INT)",
    "CREATE TABLE u (id INT PRIMARY KEY, k TEXT, w INT)",
    "INSERT INTO t (id, k, x) VALUES (1, 'a', 10) USING OPERATION_ID 'seed-t1'",
    "INSERT INTO t (id, k, x) VALUES (2, 'b', 20) USING OPERATION_ID 'seed-t2'",
    "INSERT INTO t (id, k, x) VALUES (3, 'c', 30) USING OPERATION_ID 'seed-t3'",
    "INSERT INTO t (id, k, x) VALUES (4, NULL, 40) USING OPERATION_ID 'seed-t4'",
    "INSERT INTO u (id, k, w) VALUES (1, 'a', 100) USING OPERATION_ID 'seed-u1'",
    "INSERT INTO u (id, k, w) VALUES (2, 'b', 200) USING OPERATION_ID 'seed-u2'",
    "INSERT INTO u (id, k, w) VALUES (3, 'a', 300) USING OPERATION_ID 'seed-u3'",
    "INSERT INTO u (id, k, w) VALUES (4, NULL, 400) USING OPERATION_ID 'seed-u4'",
    "INSERT INTO u (id, k, w) VALUES (5, 'z', 500) USING OPERATION_ID 'seed-u5'",
    "CREATE MATERIALIZED VIEW mv AS SELECT id, k, w FROM u",
    "CREATE MATERIALIZED VIEW mv_nodata AS SELECT id, k, w FROM u WITH NO DATA",
];

fn seeded(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    seed(&core);
    (core, g)
}

fn seed(core: &EngineCore) {
    for sql in SETUP {
        auto_ok(core, "alice", sql);
    }
}

const READ_T: &str = "SELECT id, x FROM t ORDER BY id";
const READ_TK: &str = "SELECT id, k, x FROM t ORDER BY id";

struct Case {
    label: &'static str,
    sql: &'static str,
    /// 文の応答。
    want: &'static str,
    /// 文の後の `t`。
    read: &'static str,
    after: &'static str,
}

const UNCHANGED: &str = "1,10;2,20;3,30;4,40";

/// PG17 の応答と一致する絶対値（`matview_source.scn` の各ケース）。
const CASES: &[Case] = &[
    Case {
        label: "update-all",
        sql: "UPDATE t SET x = mv.w FROM mv WHERE t.id = mv.id",
        want: "UPDATE 4",
        read: READ_T,
        after: "1,100;2,200;3,300;4,400",
    },
    Case {
        label: "update-alias",
        sql: "UPDATE t SET x = m.w FROM mv AS m WHERE t.id = m.id",
        want: "UPDATE 4",
        read: READ_T,
        after: "1,100;2,200;3,300;4,400",
    },
    Case {
        label: "update-source-predicate",
        sql: "UPDATE t SET x = mv.w FROM mv WHERE t.id = mv.id AND mv.w > 150",
        want: "UPDATE 3",
        read: READ_T,
        after: "1,10;2,200;3,300;4,400",
    },
    Case {
        label: "update-non-equi-residual",
        sql: "UPDATE t SET x = 0 FROM mv WHERE t.x < mv.w AND t.k = mv.k",
        want: "UPDATE 2",
        read: READ_T,
        after: "1,0;2,0;3,30;4,40",
    },
    Case {
        label: "delete-or-residual",
        sql: "DELETE FROM t USING mv WHERE t.k = mv.k OR t.x = mv.w",
        want: "DELETE 2",
        read: READ_T,
        after: "3,30;4,40",
    },
    Case {
        label: "delete-source-predicate",
        sql: "DELETE FROM t USING mv WHERE t.id = mv.id AND mv.k = 'a'",
        want: "DELETE 2",
        read: READ_T,
        after: "2,20;4,40",
    },
    Case {
        label: "update-multi-match",
        sql: "UPDATE t SET x = 0 FROM mv WHERE t.k = mv.k",
        want: "UPDATE 2",
        read: READ_T,
        after: "1,0;2,0;3,30;4,40",
    },
    Case {
        label: "update-returning",
        sql: "UPDATE t SET x = mv.w FROM mv WHERE t.id = mv.id RETURNING t.id, t.x, mv.k",
        want: "RETURNING 4 [1,100,a;2,200,b;3,300,a;4,400,NULL]",
        read: READ_T,
        after: "1,100;2,200;3,300;4,400",
    },
    Case {
        label: "delete-returning",
        sql: "DELETE FROM t USING mv WHERE t.id = mv.id AND mv.w >= 200 RETURNING t.id, mv.w",
        want: "RETURNING 3 [2,200;3,300;4,400]",
        read: READ_T,
        after: "1,10",
    },
    Case {
        label: "update-no-data",
        sql: "UPDATE t SET x = mv.w FROM mv_nodata AS mv WHERE t.id = mv.id",
        want: "ERR 55000",
        read: READ_T,
        after: UNCHANGED,
    },
    Case {
        label: "delete-no-data",
        sql: "DELETE FROM t USING mv_nodata WHERE t.id = mv_nodata.id",
        want: "ERR 55000",
        read: READ_T,
        after: UNCHANGED,
    },
    Case {
        label: "merge-update-insert",
        sql: "MERGE INTO t USING mv ON t.id = mv.id WHEN MATCHED THEN UPDATE SET x = mv.w WHEN NOT MATCHED THEN INSERT (id, k, x) VALUES (mv.id, mv.k, mv.w)",
        want: "MERGE 5",
        read: READ_TK,
        after: "1,a,100;2,b,200;3,c,300;4,NULL,400;5,z,500",
    },
    Case {
        label: "merge-pk-conflict-via-on-predicate",
        sql: "MERGE INTO t USING mv AS m ON t.id = m.id AND m.w > 150 WHEN MATCHED THEN UPDATE SET x = m.w WHEN NOT MATCHED THEN INSERT (id, k, x) VALUES (m.id, m.k, m.w)",
        want: "ERR 23505",
        read: READ_TK,
        after: "1,a,10;2,b,20;3,c,30;4,NULL,40",
    },
    Case {
        label: "merge-delete-update-by-condition",
        sql: "MERGE INTO t USING mv ON t.id = mv.id WHEN MATCHED AND mv.w > 150 THEN DELETE WHEN MATCHED THEN UPDATE SET x = -1",
        want: "MERGE 4",
        read: READ_TK,
        after: "1,a,-1",
    },
    Case {
        label: "merge-insert-with-source-condition",
        sql: "MERGE INTO t USING mv ON t.id = mv.id WHEN NOT MATCHED AND mv.w < 450 THEN INSERT (id, k, x) VALUES (mv.id, mv.k, mv.w)",
        want: "MERGE 0",
        read: READ_TK,
        after: "1,a,10;2,b,20;3,c,30;4,NULL,40",
    },
    Case {
        label: "merge-returning-merge-action",
        sql: "MERGE INTO t USING mv ON t.id = mv.id WHEN MATCHED THEN UPDATE SET x = mv.w WHEN NOT MATCHED THEN INSERT (id, k, x) VALUES (mv.id, mv.k, mv.w) RETURNING merge_action(), t.id, t.x",
        want: "RETURNING 5 [UPDATE,1,100;UPDATE,2,200;UPDATE,3,300;UPDATE,4,400;INSERT,5,500]",
        read: READ_TK,
        after: "1,a,100;2,b,200;3,c,300;4,NULL,400;5,z,500",
    },
    Case {
        label: "merge-multi-match-cardinality",
        sql: "MERGE INTO t USING mv ON t.k = mv.k WHEN MATCHED THEN UPDATE SET x = 0",
        want: "ERR 21000",
        read: READ_TK,
        after: "1,a,10;2,b,20;3,c,30;4,NULL,40",
    },
    Case {
        label: "merge-no-data",
        sql: "MERGE INTO t USING mv_nodata ON t.id = mv_nodata.id WHEN MATCHED THEN DELETE",
        want: "ERR 55000",
        read: READ_TK,
        after: "1,a,10;2,b,20;3,c,30;4,NULL,40",
    },
];

/// 自動コミット: 各形が PG17 と同じ応答・同じ事後状態になる。
#[test]
fn autocommit_forms_match_pg17() {
    for (i, c) in CASES.iter().enumerate() {
        let (core, _g) = seeded(&format!("sql4372-auto-{i}"));
        assert_eq!(auto(&core, "alice", c.sql), c.want, "{}", c.label);
        assert_eq!(auto(&core, "alice", c.read), c.after, "{}", c.label);
    }
}

/// 明示 Tx（DDL なし）でも同じ応答・同じ事後状態（COMMIT 後に確定、ROLLBACK で元に戻る）。
#[test]
fn explicit_transaction_forms_match_autocommit() {
    for (i, c) in CASES.iter().enumerate() {
        let (core, _g) = seeded(&format!("sql4372-tx-{i}"));
        let mut s = ddl_session();
        let mut txn = core.new_session_transaction();
        run(&core, &mut s, &mut txn, "BEGIN").expect("begin");
        assert_eq!(run_s(&core, &mut s, &mut txn, c.sql), c.want, "{}", c.label);
        if c.want.starts_with("ERR") {
            assert_eq!(txn.status(), TransactionStatus::Failed, "{}", c.label);
            run(&core, &mut s, &mut txn, "ROLLBACK").expect("rollback");
        } else {
            // read-your-writes。
            assert_eq!(
                run_s(&core, &mut s, &mut txn, c.read),
                c.after,
                "{}",
                c.label
            );
            run(&core, &mut s, &mut txn, "ROLLBACK").expect("rollback");
            assert_eq!(auto(&core, "alice", READ_TK), {
                "1,a,10;2,b,20;3,c,30;4,NULL,40"
            });
            let mut txn = core.new_session_transaction();
            run(&core, &mut s, &mut txn, "BEGIN").expect("begin");
            run(&core, &mut s, &mut txn, c.sql).expect("rerun");
            run(&core, &mut s, &mut txn, "COMMIT").expect("commit");
            assert_eq!(auto(&core, "alice", c.read), c.after, "{}", c.label);
        }
    }
}

/// 元の行は REFRESH 時点で固定される。基表の後の変更は REFRESH まで元に現れない（同じ Tx の変更も同様）。
#[test]
fn source_rows_are_frozen_until_refresh() {
    let (core, _g) = seeded("sql4372-stale");
    auto_ok(&core, "alice", "UPDATE u SET w = 111 WHERE id = 1");
    let upd = "UPDATE t SET x = mv.w FROM mv WHERE t.id = mv.id AND t.id = 1";
    assert_eq!(auto(&core, "alice", upd), "UPDATE 1");
    assert_eq!(auto(&core, "alice", READ_T), "1,100;2,20;3,30;4,40");
    auto_ok(&core, "alice", "REFRESH MATERIALIZED VIEW mv");
    assert_eq!(auto(&core, "alice", upd), "UPDATE 1");
    assert_eq!(auto(&core, "alice", READ_T), "1,111;2,20;3,30;4,40");

    // 同じ Tx で基表を変えても、元には現れない。
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    run(&core, &mut s, &mut txn, "BEGIN").expect("begin");
    run(&core, &mut s, &mut txn, "UPDATE u SET w = 999 WHERE id = 2").expect("base change");
    assert_eq!(
        run_s(
            &core,
            &mut s,
            &mut txn,
            "UPDATE t SET x = mv.w FROM mv WHERE t.id = mv.id AND t.id = 2"
        ),
        "UPDATE 1"
    );
    assert_eq!(
        run_s(&core, &mut s, &mut txn, READ_T),
        "1,111;2,200;3,30;4,40"
    );
    run(&core, &mut s, &mut txn, "ROLLBACK").expect("rollback");
}

/// 元側だけの述語は黙って捨てられず、matview 側の列だけで評価される（`SELECT ... FROM mv` と同じ評価器）。
#[test]
fn source_only_predicates_filter_rows_like_a_select() {
    let (core, _g) = seeded("sql4372-pred");
    assert_eq!(
        auto(
            &core,
            "alice",
            "DELETE FROM t USING mv WHERE t.id = mv.id AND (mv.w = 100 OR mv.k = 'b') AND mv.w IS NOT NULL"
        ),
        "DELETE 2"
    );
    assert_eq!(auto(&core, "alice", READ_T), "3,30;4,40");
    // 述語の型が合わない形は束縛で拒否され、何も書かない。
    assert_eq!(
        auto(
            &core,
            "alice",
            "DELETE FROM t USING mv WHERE t.id = mv.id AND mv.w = 'x'"
        )
        .split(' ')
        .next(),
        Some("ERR")
    );
    assert_eq!(auto(&core, "alice", READ_T), "3,30;4,40");
}

/// エンジン内のオラクル: matview 名で書いた `MERGE` は、同じ matview を部分クエリで読んだ `MERGE` と同じ結果になる。
#[test]
fn merge_matches_the_subquery_oracle() {
    let forms: &[(&str, &str)] = &[
        (
            "MERGE INTO t USING mv ON t.id = mv.id WHEN MATCHED THEN UPDATE SET x = mv.w WHEN NOT MATCHED THEN INSERT (id, k, x) VALUES (mv.id, mv.k, mv.w)",
            "MERGE INTO t USING (SELECT * FROM mv) AS mv ON t.id = mv.id WHEN MATCHED THEN UPDATE SET x = mv.w WHEN NOT MATCHED THEN INSERT (id, k, x) VALUES (mv.id, mv.k, mv.w)",
        ),
        (
            "MERGE INTO t USING mv AS m ON t.id = m.id AND m.w >= 300 WHEN MATCHED THEN DELETE",
            "MERGE INTO t USING (SELECT * FROM mv) AS m ON t.id = m.id AND m.w >= 300 WHEN MATCHED THEN DELETE",
        ),
        (
            "MERGE INTO t USING mv ON t.id = mv.id WHEN MATCHED THEN UPDATE SET x = mv.w WHEN NOT MATCHED BY SOURCE THEN DELETE",
            "MERGE INTO t USING (SELECT * FROM mv) AS mv ON t.id = mv.id WHEN MATCHED THEN UPDATE SET x = mv.w WHEN NOT MATCHED BY SOURCE THEN DELETE",
        ),
    ];
    for (i, (direct, oracle)) in forms.iter().enumerate() {
        let (a, _ga) = seeded(&format!("sql4372-orc-a-{i}"));
        let (b, _gb) = seeded(&format!("sql4372-orc-b-{i}"));
        let got = auto(&a, "alice", direct);
        assert!(!got.starts_with("ERR"), "{direct}: {got}");
        assert_eq!(got, auto(&b, "alice", oracle), "{direct}");
        assert_eq!(auto(&a, "alice", READ_TK), auto(&b, "alice", READ_TK));
    }
}

/// `NOT MATCHED BY SOURCE` は PG17 にない拡張。matview 元でも他の元と同じ規則で動く。
#[test]
fn merge_not_matched_by_source_with_matview() {
    let (core, _g) = seeded("sql4372-nmbs");
    assert_eq!(
        auto(&core, "alice", "DELETE FROM u WHERE id >= 3 AND id <= 5"),
        "DELETE 3"
    );
    assert_eq!(
        auto(
            &core,
            "alice",
            "MERGE INTO t USING mv ON t.id = mv.id AND mv.w <= 200 WHEN MATCHED THEN UPDATE SET x = mv.w WHEN NOT MATCHED BY SOURCE THEN DELETE"
        ),
        "MERGE 4"
    );
    assert_eq!(auto(&core, "alice", READ_T), "1,100;2,200");
}

/// 自己参照（matview の基表が対象表）。元は REFRESH 時点の固定で、書き込みの前に全部の一致が確定する。
#[test]
fn self_referencing_matview_source() {
    let (core, _g) = seeded("sql4372-self");
    auto_ok(
        &core,
        "alice",
        "CREATE MATERIALIZED VIEW mvt AS SELECT id, x FROM t",
    );
    assert_eq!(
        auto(
            &core,
            "alice",
            "UPDATE t SET x = mvt.x + 1 FROM mvt WHERE t.id = mvt.id"
        ),
        "UPDATE 4"
    );
    assert_eq!(auto(&core, "alice", READ_T), "1,11;2,21;3,31;4,41");
    // 実体は古いまま（REFRESH まで 10 のまま）。
    assert_eq!(
        auto(
            &core,
            "alice",
            "DELETE FROM t USING mvt WHERE t.id = mvt.id AND mvt.x = 10"
        ),
        "DELETE 1"
    );
    assert_eq!(auto(&core, "alice", READ_T), "2,21;3,31;4,41");
}

/// Parse → Describe(S) → Bind → Describe(P) → Execute。結果列（Describe(S)）と応答の簡約表示を返す。
fn ext<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
    values: &[Option<Vec<u8>>],
) -> (Vec<String>, String) {
    let prepared: Arc<PreparedSql> =
        match core.parse_sql_prepared_with_declared_in_txn(s, txn, sql, &[]) {
            Ok(p) => Arc::new(p),
            Err(e) => return (vec![], format!("ERR {}", e.wire_code())),
        };
    let mut cols = Vec::new();
    let r = (|| {
        let d = core.describe_prepared_in_txn(s, txn, &prepared)?;
        cols = d
            .unwrap_or_default()
            .iter()
            .map(|c| format!("{c:?}"))
            .collect();
        let r = core.refresh_prepared_in_txn(s, txn, &prepared)?;
        let parsed = core.bind_refreshed_in_txn(s, txn, &r, values)?;
        core.describe_parsed_in_txn(s, txn, &parsed)?;
        core.execute_prepared_in_txn(&ctx("alice"), s, txn, &r, &parsed)
    })();
    (cols, verdict(&r))
}

/// 拡張クエリ（Parse・Describe・Bind・Execute）も同じ列・同じ件数・同じ SQLSTATE を返す。`$n` は元側の述語にも使える。
#[test]
fn extended_query_matches_the_simple_query() {
    let (core, _g) = seeded("sql4372-ext");
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    run(&core, &mut s, &mut txn, "BEGIN").expect("begin");
    let (cols, got) = ext(
        &core,
        &mut s,
        &mut txn,
        "UPDATE t SET x = mv.w FROM mv WHERE t.id = mv.id AND mv.w = $1 RETURNING t.id, mv.k",
        &[Some(b"200".to_vec())],
    );
    assert_eq!(got, "RETURNING 1 [2,b]");
    assert_eq!(cols.len(), 2, "{cols:?}");
    let (cols, got) = ext(
        &core,
        &mut s,
        &mut txn,
        "DELETE FROM t USING mv WHERE t.id = mv.id AND mv.k = $1",
        &[Some(b"a".to_vec())],
    );
    assert_eq!((cols.len(), got.as_str()), (0, "DELETE 2"));
    let (_, got) = ext(
        &core,
        &mut s,
        &mut txn,
        "MERGE INTO t USING mv ON t.id = mv.id AND mv.w = 400 WHEN MATCHED THEN UPDATE SET x = -5",
        &[],
    );
    assert_eq!(got, "MERGE 1");
    assert_eq!(run_s(&core, &mut s, &mut txn, READ_T), "2,200;4,-5");
    let (_, got) = ext(
        &core,
        &mut s,
        &mut txn,
        "UPDATE t SET x = 0 FROM mv_nodata WHERE t.id = mv_nodata.id",
        &[],
    );
    assert_eq!(got, "ERR 55000");
    run(&core, &mut s, &mut txn, "ROLLBACK").expect("rollback");
    assert_eq!(auto(&core, "alice", READ_T), UNCHANGED);
}

/// Parse の後で matview が別の列で作り直されても、古い列で束縛した文は行を書かない。
#[test]
fn redefined_matview_between_parse_and_execute_writes_nothing() {
    let (core, _g) = seeded("sql4372-redef");
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    let sql = "UPDATE t SET x = mv.w FROM mv WHERE t.id = mv.id";
    let prepared = Arc::new(
        core.parse_sql_prepared_with_declared_in_txn(&s, &txn, sql, &[])
            .expect("parse"),
    );
    auto_ok(&core, "alice", "DROP MATERIALIZED VIEW mv");
    auto_ok(
        &core,
        "alice",
        "CREATE MATERIALIZED VIEW mv AS SELECT id, k FROM u",
    );
    let r = (|| {
        core.describe_prepared_in_txn(&s, &txn, &prepared)?;
        let r = core.refresh_prepared_in_txn(&s, &txn, &prepared)?;
        let parsed = core.bind_refreshed_in_txn(&s, &txn, &r, &[])?;
        core.execute_prepared_in_txn(&ctx("alice"), &mut s, &mut txn, &r, &parsed)
    })();
    assert!(r.is_err(), "{}", verdict(&r));
    assert_eq!(auto(&core, "alice", READ_T), UNCHANGED);
}

/// DDL を積んだ明示 Tx では、matview 元は固定文言の `0A000`（受け皿は #3533）。Tx は `Failed` で副作用なし。
// tracked: #3533
#[test]
fn matview_source_after_ddl_in_transaction_is_rejected() {
    for (i, sql) in [
        "UPDATE t SET x = mv.w FROM mv WHERE t.id = mv.id",
        "DELETE FROM t USING mv WHERE t.id = mv.id",
        "MERGE INTO t USING mv ON t.id = mv.id WHEN MATCHED THEN DELETE",
    ]
    .iter()
    .enumerate()
    {
        let (core, _g) = seeded(&format!("sql4372-ddltx-{i}"));
        let mut s = ddl_session();
        let mut txn = core.new_session_transaction();
        run(&core, &mut s, &mut txn, "BEGIN").expect("begin");
        run(
            &core,
            &mut s,
            &mut txn,
            "ALTER TABLE t ADD COLUMN extra TEXT",
        )
        .expect("ddl");
        let e = run(&core, &mut s, &mut txn, sql).expect_err(sql);
        assert_eq!(e.wire_code(), "0A000", "{sql}: {e}");
        for needle in ["alice", "bob", "carol", "mv"] {
            assert!(!e.to_string().contains(needle), "{sql}: {e}");
        }
        assert_eq!(txn.status(), TransactionStatus::Failed, "{sql}");
        run(&core, &mut s, &mut txn, "ROLLBACK").expect("rollback");
        assert_eq!(auto(&core, "alice", READ_T), UNCHANGED, "{sql}");
    }
}

/// FROM／USING が 2 relation 以上で matview を含む形・EXPLAIN 系は固定文言の `0A000`（受け皿は #3534）。
// tracked: #3534
#[test]
fn multi_relation_and_explain_forms_are_rejected() {
    let (core, _g) = seeded("sql4372-rej");
    for sql in [
        "UPDATE t SET x = mv.w FROM mv, u WHERE t.id = mv.id AND mv.id = u.id",
        "DELETE FROM t USING mv JOIN u ON mv.id = u.id WHERE t.id = mv.id",
        "UPDATE t SET x = u.w FROM u, mv WHERE t.id = u.id AND u.id = mv.id",
        "EXPLAIN UPDATE t SET x = mv.w FROM mv WHERE t.id = mv.id",
        "EXPLAIN DELETE FROM t USING mv WHERE t.id = mv.id",
        "EXPLAIN MERGE INTO t USING mv ON t.id = mv.id WHEN MATCHED THEN DELETE",
        "EXPLAIN ANALYZE UPDATE t SET x = mv.w FROM mv WHERE t.id = mv.id",
        "EXPLAIN ANALYZE DELETE FROM t USING mv WHERE t.id = mv.id",
        "EXPLAIN ANALYZE MERGE INTO t USING mv ON t.id = mv.id WHEN MATCHED THEN DELETE",
        "EXPLAIN (VERBOSE) UPDATE t SET x = mv.w FROM mv WHERE t.id = mv.id",
    ] {
        assert_eq!(auto(&core, "alice", sql), "ERR 0A000", "{sql}");
        assert_eq!(auto(&core, "alice", READ_T), UNCHANGED, "{sql}");
    }
}

/// 対象が matview、列別名つき・評価後射影形ビュー元、ビュー経由の matview は従来どおり拒否される。
// tracked: #3534
// intentional: docs/design/update-from-delete-using.md
#[test]
fn other_view_shaped_forms_stay_rejected() {
    let (core, _g) = seeded("sql4372-other");
    auto_ok(
        &core,
        "alice",
        "CREATE VIEW va (id, w) AS SELECT id, w FROM u",
    );
    auto_ok(
        &core,
        "alice",
        "CREATE VIEW vl AS SELECT id, w FROM u LIMIT 3",
    );
    for sql in [
        "DELETE FROM t USING va WHERE t.id = va.id",
        "DELETE FROM t USING vl WHERE t.id = vl.id",
        "UPDATE mv SET w = 0 FROM u WHERE mv.id = u.id",
        "DELETE FROM mv USING u WHERE mv.id = u.id",
    ] {
        assert_eq!(auto(&core, "alice", sql), "ERR 0A000", "{sql}");
    }
    assert_eq!(auto(&core, "alice", READ_T), UNCHANGED);
}

/// 一時表を対象にして matview を元にする形は、永続と一時の混在として固定文言の `0A000`。
// intentional: docs/design/update-from-delete-using.md
#[test]
fn temp_target_with_matview_source_is_rejected() {
    let (core, _g) = seeded("sql4372-temp");
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    for sql in [
        "CREATE TEMP TABLE tt (id INT PRIMARY KEY, x INT)",
        "INSERT INTO tt (id, x) VALUES (1, 1)",
    ] {
        core.execute_sql_in_session(&ctx("alice"), &mut s, sql)
            .expect(sql);
    }
    for sql in [
        "UPDATE tt SET x = mv.w FROM mv WHERE tt.id = mv.id",
        "DELETE FROM tt USING mv WHERE tt.id = mv.id",
        "MERGE INTO tt USING mv ON tt.id = mv.id WHEN MATCHED THEN DELETE",
    ] {
        let got = verdict(&core.execute_sql_in_session(&ctx("alice"), &mut s, sql));
        assert_eq!(got, "ERR 0A000", "{sql}");
    }
    drop(txn.status());
    txn = core.new_session_transaction();
    let _ = txn;
    assert_eq!(auto(&core, "alice", READ_T), UNCHANGED);
}

/// `USING OPERATION_ID`: 再送は `23505`、別の文への再利用は `22023`。拒否された文は台帳を消費しない。
#[test]
fn operation_id_ledger_contract() {
    let (core, _g) = seeded("sql4372-ledger");
    let upd = "UPDATE t SET x = mv.w FROM mv WHERE t.id = mv.id";
    // 未実体化の拒否（55000）は台帳を消費しない。
    assert_eq!(
        auto(
            &core,
            "alice",
            "UPDATE t SET x = 0 FROM mv_nodata WHERE t.id = mv_nodata.id USING OPERATION_ID 'op-1'"
        ),
        "ERR 55000"
    );
    assert_eq!(
        auto(&core, "alice", &format!("{upd} USING OPERATION_ID 'op-1'")),
        "UPDATE 4"
    );
    assert_eq!(
        auto(&core, "alice", &format!("{upd} USING OPERATION_ID 'op-1'")),
        "ERR 23505"
    );
    assert_eq!(
        auto(
            &core,
            "alice",
            "DELETE FROM t USING mv WHERE t.id = mv.id USING OPERATION_ID 'op-1'"
        ),
        "ERR 22023"
    );
    assert_eq!(auto(&core, "alice", READ_T), "1,100;2,200;3,300;4,400");
    // MERGE も同じ契約。
    let merge = "MERGE INTO t USING mv ON t.id = mv.id WHEN MATCHED THEN UPDATE SET x = 0";
    assert_eq!(
        auto(
            &core,
            "alice",
            &format!("{merge} USING OPERATION_ID 'op-2'")
        ),
        "MERGE 4"
    );
    assert_eq!(
        auto(
            &core,
            "alice",
            &format!("{merge} USING OPERATION_ID 'op-2'")
        ),
        "ERR 23505"
    );
}

/// 元の可視行数が上限を超えたら `54000`。副作用は無い。
#[test]
fn row_limit_exceeded_is_rejected_without_side_effects() {
    let path = unique_db_path("sql4372-limit");
    let _g = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_join_limits(JoinSizeLimits::new(4, 3, 100));
    seed(&core);
    for sql in [
        "UPDATE t SET x = mv.w FROM mv WHERE t.id = mv.id",
        "DELETE FROM t USING mv WHERE t.id = mv.id",
        "MERGE INTO t USING mv ON t.id = mv.id WHEN MATCHED THEN DELETE",
    ] {
        assert_eq!(auto(&core, "alice", sql), "ERR 54000", "{sql}");
    }
    assert_eq!(auto(&core, "alice", READ_T), UNCHANGED);
}

/// matview 元の読み取りは、その matview 自身の SELECT 権限で判定される（無ければ固定文言の `42501`。書き込みは行われない）。
#[test]
fn matview_source_requires_select_privilege_on_the_matview() {
    use crate::sql4039_common::{member, owner, run as run_as, world};
    let (core, _g) = world("sql4372-priv", false);
    let mut o = owner(0);
    run_as(
        &core,
        "alice",
        &mut o,
        "CREATE MATERIALIZED VIEW mv AS SELECT a FROM t",
    );
    let forms = [
        "UPDATE t SET a = mv.a FROM mv WHERE t.a = mv.a",
        "DELETE FROM t USING mv WHERE t.a = mv.a",
        "MERGE INTO t USING mv ON t.a = mv.a WHEN MATCHED THEN DELETE",
    ];
    for sql in forms {
        let mut m = member(0);
        let got = verdict(&core.execute_sql_in_session(&ctx("alice"), &mut m, sql));
        assert_eq!(got, "ERR 42501", "{sql}");
    }
    let rows = |core: &EngineCore| auto(core, "alice", "SELECT a FROM t ORDER BY a");
    assert_eq!(rows(&core), "p1");
    run_as(&core, "alice", &mut o, "GRANT SELECT ON mv TO rb");
    let mut m = member(0);
    let got = verdict(&core.execute_sql_in_session(&ctx("alice"), &mut m, forms[0]));
    assert_eq!(got, "UPDATE 1");
}
