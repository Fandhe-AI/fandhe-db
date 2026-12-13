//! 主体を取らない parse・bind の結果を、束縛済みセッションの実行入口へ渡したときの権限検査の観測
//! （Issue #4273。ポインタ: RLS-12・SQL-40。設計記録 `docs/design/privilege-check-paths.md`）。
//!
//! - 表・列の ACL の成否は契約として確定していないため固定しない（テナント境界だけを固定する）
//! - 実行段で効くのは TRUNCATE・分割実行 DML の再判定（多重防御）とテナント境界・RLS
//! - 対照として、検査つきの入口は同じロールを `42501` で拒否する

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionLimits};
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

/// 付与の無い束縛ロール `r0`。作成順で ID は 2（`adm` = 1）。
const NO_GRANT: u64 = 2;
/// SELECT・INSERT・UPDATE・DELETE を表単位で持つ陽性対照ロール `g0`（ID 3）。
const FULL_GRANT: u64 = 3;
const FOREIGN_TOKEN: &str = "zzs_dummy_tenant_b_secret";

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn operator(tenant: &str) -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    assert!(s.bind_resolution_tenant(tenant));
    s
}

fn bound(tenant: &str, id: u64) -> SessionState {
    let mut s = SessionState::default();
    s.bind_role_ids(id, id);
    assert!(s.bind_resolution_tenant(tenant));
    s
}

fn setup(core: &EngineCore, tenant: &str, sql: &str) {
    let mut s = if sql.starts_with("GRANT") {
        let mut b = bound(tenant, 1);
        b.allow_ddl();
        b
    } else {
        operator(tenant)
    };
    if let Err(e) = core.execute_sql_in_session(&ctx(tenant), &mut s, sql) {
        panic!("setup {tenant}: {sql}: {e}");
    }
}

fn world(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            "t",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(2), false),
                ColumnDef::new("pub_c", ColumnType::Text, false),
                ColumnDef::new("secret", ColumnType::Text, false),
                ColumnDef::new("n", ColumnType::BigInt, false),
            ],
        ))
        .expect("t");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    for t in ["tenant-a", "tenant-b"] {
        for r in ["adm", "r0", "g0"] {
            setup(&core, t, &format!("CREATE ROLE {r}"));
        }
        if t == "tenant-a" {
            setup(&core, t, "CREATE SEQUENCE sq");
            for op in ["SELECT", "INSERT", "UPDATE", "DELETE"] {
                setup(&core, t, &format!("GRANT {op} ON t TO g0"));
            }
        }
        let secret = if t == "tenant-b" {
            FOREIGN_TOKEN
        } else {
            "own"
        };
        for i in 1..=2 {
            setup(
                &core,
                t,
                &format!("INSERT INTO t (id, embedding, pub_c, secret, n) VALUES ({i}, '[1.0, 0.0]', 'p{i}', '{secret}', {i})"),
            );
        }
    }
    (core, guard)
}

fn count(core: &EngineCore, tenant: &str, table_filter: &str) -> usize {
    let mut s = operator(tenant);
    let sql = format!("SELECT n FROM t {table_filter}");
    match core.execute_sql_in_session(&ctx(tenant), &mut s, &sql) {
        Ok(SqlOutcome::Query(q)) => q.rows.len(),
        other => panic!("{sql}: {other:?}"),
    }
}

/// 権限検査つきの入口を通らない流れ（主体なしの parse・bind）で `ParsedSql` を作る。
fn unchecked(core: &EngineCore, sql: &str, values: &[Option<Vec<u8>>]) -> engine::core::ParsedSql {
    let prepared = core.parse_sql_prepared(sql).expect("parse");
    core.bind_prepared(&prepared, values).expect("bind")
}

fn v(s: &str) -> Vec<Option<Vec<u8>>> {
    vec![Some(s.as_bytes().to_vec())]
}

fn shapes() -> Vec<(String, Vec<Option<Vec<u8>>>)> {
    shapes_with_id(9)
}

/// 新規行の `id` は INSERT ごとに変える（自動コミットの INSERT は残るため）。
fn shapes_with_id(id: u64) -> Vec<(String, Vec<Option<Vec<u8>>>)> {
    let insert = format!(
        "INSERT INTO t (id, embedding, pub_c, secret, n) VALUES ({id}, '[1.0, 0.0]', $1, 'x', 9)"
    );
    vec![
        (
            "SELECT pub_c, secret FROM t WHERE n = $1".to_string(),
            v("1"),
        ),
        (insert, v("newtok")),
        ("UPDATE t SET pub_c = $1 WHERE n = 2".to_string(), v("upd")),
        ("DELETE FROM t WHERE n = $1".to_string(), v("2")),
    ]
}

// 節「実行入口（execute_parsed_in_*）の責務」: ACL の成否は固定せず、テナント境界だけを固定する。
#[test]
fn unchecked_parse_bind_execute_keeps_tenant_boundary() {
    let (core, _g) = world("rls12-unchecked-exec");
    let c = ctx("tenant-a");
    // 自動コミット（セッション入口）。
    for (sql, vals) in shapes() {
        let parsed = unchecked(&core, &sql, &vals);
        let mut s = bound("tenant-a", NO_GRANT);
        let out = core.execute_parsed_in_session(&c, &mut s, &parsed);
        if let Ok(SqlOutcome::Query(q)) = out {
            let dump = format!("{:?}", q.rows);
            assert!(!dump.contains(FOREIGN_TOKEN), "tenant boundary: {dump}");
        }
    }
    // tenant-b の行は tenant-a の実行で変わらない。
    assert_eq!(count(&core, "tenant-b", ""), 2);
    assert_eq!(count(&core, "tenant-b", "WHERE pub_c = 'upd'"), 0);
}

// 節「実行入口（execute_parsed_in_*）の責務」: Tx 入口（自動コミットと明示 Tx）でも ACL の成否は固定せず、テナント境界だけを固定する。
#[test]
fn unchecked_parse_bind_execute_in_txn_keeps_tenant_boundary() {
    let (core, _g) = world("rls12-unchecked-txn");
    let c = ctx("tenant-a");
    for (explicit, id) in [(false, 20), (true, 21)] {
        for (sql, vals) in shapes_with_id(id) {
            let parsed = unchecked(&core, &sql, &vals);
            let mut s = bound("tenant-a", NO_GRANT);
            let mut txn = SessionTransaction::new(TransactionLimits::default());
            if explicit {
                core.execute_sql_in_txn(&c, &mut s, &mut txn, "BEGIN")
                    .expect("begin");
            }
            let out = core.execute_parsed_in_txn(&c, &mut s, &mut txn, &parsed);
            if let Ok(SqlOutcome::Query(q)) = out {
                let dump = format!("{:?}", q.rows);
                assert!(!dump.contains(FOREIGN_TOKEN), "tenant boundary: {dump}");
            }
            if explicit {
                core.execute_sql_in_txn(&c, &mut s, &mut txn, "ROLLBACK")
                    .expect("rollback");
            }
        }
    }
    assert_eq!(count(&core, "tenant-b", ""), 2);
}

#[test]
fn checked_entries_reject_the_same_role() {
    let (core, _g) = world("rls12-checked-entries");
    let c = ctx("tenant-a");
    let mut messages = Vec::new();
    for (sql, vals) in shapes() {
        let literal = sql.replace(
            "$1",
            &format!("'{}'", String::from_utf8_lossy(vals[0].as_ref().unwrap())),
        );
        // 検査つきの簡易入口。
        let mut s = bound("tenant-a", NO_GRANT);
        let e = core
            .execute_sql_in_session(&c, &mut s, &literal)
            .expect_err("simple entry");
        assert_eq!(e.wire_code(), "42501", "{literal}");
        messages.push(e.client_message());
        // 検査つきの Parse（主体つき）。
        let sql = sql.as_str();
        let s = bound("tenant-a", NO_GRANT);
        let e = core
            .parse_sql_prepared_with_declared_in_session(&s, sql, &[])
            .expect_err("parse in session");
        assert_eq!(e.wire_code(), "42501", "{sql}");
        // 主体なしの Parse の結果を、検査つきの Bind へ渡す。
        let prepared = core.parse_sql_prepared(sql).expect("parse");
        let e = core
            .bind_prepared_in_session(&s, &prepared, &vals)
            .expect_err("bind in session");
        assert_eq!(e.wire_code(), "42501", "{sql}");
        messages.push(e.client_message());
        // 陽性対照: 付与のあるロールは同じ流れで通る。
        let sg = bound("tenant-a", FULL_GRANT);
        let bound_ok = core.bind_prepared_in_session(&sg, &prepared, &vals);
        assert!(bound_ok.is_ok(), "{sql}: {bound_ok:?}");
    }
    let mut sg = bound("tenant-a", FULL_GRANT);
    assert!(core
        .execute_sql_in_session(&c, &mut sg, "SELECT pub_c FROM t WHERE n = 1")
        .is_ok());
    for m in &messages {
        for needle in ["tenant-a", "tenant-b", "r0", " t ", "\"t\""] {
            assert!(!m.contains(needle), "{needle} in {m}");
        }
    }
}

// intentional: docs/design/privilege-check-paths.md
// 節「実行入口（execute_parsed_in_*）の責務」: TRUNCATE・分割実行は実行段の再判定で拒否される（多重防御）。
#[test]
fn execution_stage_rechecks_apply_to_unchecked_parsed() {
    let (core, _g) = world("rls12-exec-recheck");
    let c = ctx("tenant-a");
    let partitioned =
        "UPDATE t SET n = 5 WHERE pub_c LIKE '%' USING OPERATION_ID 'op4273' PARTITIONED CHUNK 1";
    let mut messages = Vec::new();
    for sql in ["TRUNCATE t", partitioned, "SELECT nextval('sq')"] {
        let parsed = unchecked(&core, sql, &[]);
        let mut s = bound("tenant-a", NO_GRANT);
        let e = core
            .execute_parsed_in_session(&c, &mut s, &parsed)
            .expect_err(sql);
        assert_eq!(e.wire_code(), "42501", "{sql}");
        messages.push(e.client_message());
    }
    for m in &messages {
        for needle in ["tenant-a", "tenant-b", "r0", "sq"] {
            assert!(!m.contains(needle), "{needle} in {m}");
        }
    }
    assert_eq!(count(&core, "tenant-a", ""), 2);
    assert_eq!(count(&core, "tenant-a", "WHERE n = 5"), 0);
}
