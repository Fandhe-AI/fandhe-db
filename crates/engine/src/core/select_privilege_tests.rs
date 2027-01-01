//! 読み取り系の文の SELECT 権限検査（SQL-40 (1)(2)(3)(6)・RLS-12 ポインタ。Issue #1967。設計は
//! `docs/design/role-privilege-model.md` §12）の結合テスト。
//!
//! 現在ロールを束縛したセッション（`SessionState::bind_role_ids`）で、`GRANT` で付与した表単位の
//! SELECT が JOIN・サブクエリ・CTE・集合演算・ビュー・EXPLAIN・カーソル・拡張クエリ・行ロック句・
//! HTTP 表層の bound 読み取り API に効くことを固定する。ロールを作る `Storage::create_role` が
//! `pub(crate)` のため crate 内に置く。未束縛のセッションが従来と同一に読めることも確認する。

use super::EngineCore;
use crate::catalog::role::{RoleAttributes, RoleDef};
use crate::catalog::{ColumnDef, ColumnType, TableSchema};
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::mode::SessionState;
use crate::sql::transaction::TransactionStatus;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

const A: &str = "tenant-a";
const B: &str = "tenant-b";

struct Fx {
    core: EngineCore,
    _g: CleanupGuard,
    admin: u64,
    alice: u64,
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn role(storage: &Storage, tenant: &str, name: &str) -> u64 {
    storage
        .create_role(
            tenant,
            &RoleDef {
                id: 0,
                name: name.to_string(),
                attributes: RoleAttributes::default(),
                connection_limit: -1,
                valid_until: None,
                scram_verifier: Vec::new(),
                legacy_phc: Vec::new(),
            },
        )
        .expect("role")
}

fn fx(label: &str) -> Fx {
    let path = unique_db_path(label);
    let g = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open");
    for name in ["ca", "cb", "cc"] {
        storage
            .create_table(&TableSchema::new(
                name,
                vec![
                    ColumnDef::new("embedding", ColumnType::Vector(2), false),
                    ColumnDef::new("n", ColumnType::BigInt, false),
                ],
            ))
            .expect("table");
    }
    let admin = role(&storage, A, "admin_r");
    let alice = role(&storage, A, "alice");
    Fx {
        core: EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        _g: g,
        admin,
        alice,
    }
}

fn bound(id: u64, tenant: &str, ddl: bool) -> SessionState {
    let mut s = SessionState::default();
    s.bind_role_ids(id, id);
    assert!(s.bind_resolution_tenant(tenant));
    if ddl {
        s.allow_ddl();
    }
    s
}

fn code(r: Result<crate::sql::SqlOutcome, SqlSurfaceError>) -> String {
    match r {
        Ok(_) => "ok".to_string(),
        Err(e) => e.wire_code().to_string(),
    }
}

impl Fx {
    fn admin_run(&self, sql: &str) {
        let mut s = bound(self.admin, A, true);
        self.core
            .execute_sql_in_session(&ctx(A), &mut s, sql)
            .unwrap_or_else(|e| panic!("{sql} must succeed, got {e:?}"));
    }

    fn alice_run(&self, sql: &str) -> String {
        let mut s = bound(self.alice, A, false);
        code(self.core.execute_sql_in_session(&ctx(A), &mut s, sql))
    }
}

#[test]
fn unbound_session_reads_without_any_grant() {
    let f = fx("selpriv-unbound");
    let mut s = SessionState::default();
    for sql in [
        "SELECT id FROM ca LIMIT 5",
        "SELECT ca.id FROM ca JOIN cb ON ca.id = cb.id LIMIT 5",
        "EXPLAIN SELECT id FROM ca LIMIT 5",
    ] {
        assert_eq!(
            code(f.core.execute_sql_in_session(&ctx(A), &mut s, sql)),
            "ok",
            "{sql}"
        );
    }
}

#[test]
fn bound_session_needs_select_on_the_table() {
    let f = fx("selpriv-basic");
    assert_eq!(f.alice_run("SELECT id FROM ca LIMIT 5"), "42501");
    f.admin_run("GRANT SELECT ON ca TO alice");
    assert_eq!(f.alice_run("SELECT id FROM ca LIMIT 5"), "ok");
    assert_eq!(f.alice_run("SELECT id FROM cb LIMIT 5"), "42501");
    // kNN の距離順（検索経路）も同じ検査を受ける。
    assert_eq!(
        f.alice_run("SELECT id FROM ca ORDER BY embedding <=> '[1.0, 0.0]' LIMIT 3"),
        "ok"
    );
    assert_eq!(
        f.alice_run("SELECT id FROM cb ORDER BY embedding <=> '[1.0, 0.0]' LIMIT 3"),
        "42501"
    );
}

#[test]
fn join_with_one_ungranted_side_is_denied() {
    let f = fx("selpriv-join");
    f.admin_run("GRANT SELECT ON ca TO alice");
    let join = "SELECT ca.id FROM ca JOIN cb ON ca.id = cb.id LIMIT 5";
    assert_eq!(f.alice_run(join), "42501");
    assert_eq!(
        f.alice_run("SELECT ca.id FROM ca LEFT JOIN cb ON ca.id = cb.id LIMIT 5"),
        "42501"
    );
    f.admin_run("GRANT SELECT ON cb TO alice");
    assert_eq!(f.alice_run(join), "ok");
}

#[test]
fn nested_references_are_checked() {
    let f = fx("selpriv-nested");
    f.admin_run("GRANT SELECT ON ca TO alice");
    for sql in [
        "SELECT id FROM ca WHERE id IN (SELECT id FROM cb) LIMIT 5",
        "SELECT id FROM ca WHERE EXISTS (SELECT 1 FROM cb WHERE cb.id = ca.id) LIMIT 5",
        "WITH c AS (SELECT id FROM cb) SELECT id FROM c LIMIT 5",
        "SELECT id FROM ca UNION SELECT id FROM cb",
        "SELECT id FROM (SELECT id FROM cb) AS d LIMIT 5",
    ] {
        assert_eq!(f.alice_run(sql), "42501", "{sql}");
    }
    f.admin_run("GRANT SELECT ON cb TO alice");
    assert_eq!(
        f.alice_run("SELECT id FROM ca WHERE id IN (SELECT id FROM cb) LIMIT 5"),
        "ok"
    );
}

#[test]
fn explain_is_checked_like_the_statement() {
    let f = fx("selpriv-explain");
    let sql = "EXPLAIN SELECT id FROM ca LIMIT 5";
    let mut s = bound(f.alice, A, false);
    let e = f
        .core
        .execute_sql_in_session(&ctx(A), &mut s, sql)
        .expect_err("denied");
    assert_eq!(e.wire_code(), "42501", "{sql}");
    // 固定文言で、表名・計画の断片を含まない。
    let msg = e.client_message();
    assert!(!msg.contains("ca"), "{msg}");
    f.admin_run("GRANT SELECT ON ca TO alice");
    assert_eq!(f.alice_run("EXPLAIN SELECT id FROM ca LIMIT 5"), "ok");
}

/// Issue #2054（SQL-76 (2)）: `EXPLAIN ANALYZE` は内側の SELECT を実行するため、実行前に同じ SELECT 権限を
/// 要求する（括弧形・前置形とも）。拒否は固定文言で表名を含まない。
#[test]
fn explain_analyze_is_checked_before_execution() {
    let f = fx("selpriv-explain-analyze");
    for sql in [
        "EXPLAIN ANALYZE SELECT id FROM ca LIMIT 5",
        "EXPLAIN (ANALYZE, TIMING OFF) SELECT id FROM ca LIMIT 5",
    ] {
        let mut s = bound(f.alice, A, false);
        let e = f
            .core
            .execute_sql_in_session(&ctx(A), &mut s, sql)
            .expect_err("denied");
        assert_eq!(e.wire_code(), "42501", "{sql}");
        let msg = e.client_message();
        assert!(!msg.contains("ca"), "{msg}");
    }
    f.admin_run("GRANT SELECT ON ca TO alice");
    assert_eq!(
        f.alice_run("EXPLAIN ANALYZE SELECT id FROM ca LIMIT 5"),
        "ok"
    );
}

#[test]
fn view_requires_the_view_privilege_only() {
    let f = fx("selpriv-view");
    f.admin_run("CREATE VIEW va AS SELECT id FROM ca");
    // 基底表だけに付与してもビュー経由では読めない。
    f.admin_run("GRANT SELECT ON ca TO alice");
    assert_eq!(f.alice_run("SELECT id FROM va LIMIT 5"), "42501");
    // ビューだけに付与すれば読める（基底表はビュー所有者の権限で読む扱い）。
    f.admin_run("REVOKE SELECT ON ca FROM alice");
    f.admin_run("GRANT SELECT ON va TO alice");
    // ビューの所有者 `admin_r` は運用者権限だけで、基底表の権限を付与されるまでほかのロールへ読ませられない（Issue #4693）。
    assert_eq!(f.alice_run("SELECT id FROM va LIMIT 5"), "42501");
    f.admin_run("GRANT SELECT ON ca TO admin_r");
    assert_eq!(f.alice_run("SELECT id FROM va LIMIT 5"), "ok");
    assert_eq!(f.alice_run("SELECT id FROM ca LIMIT 5"), "42501");
}

#[test]
fn public_grant_and_revoke() {
    let f = fx("selpriv-public");
    f.admin_run("GRANT SELECT ON ca TO PUBLIC");
    assert_eq!(f.alice_run("SELECT id FROM ca LIMIT 5"), "ok");
    f.admin_run("REVOKE SELECT ON ca FROM PUBLIC");
    assert_eq!(f.alice_run("SELECT id FROM ca LIMIT 5"), "42501");
}

#[test]
fn owner_equivalent_session_reads_without_grants() {
    let f = fx("selpriv-owner");
    let mut s = bound(f.admin, A, true);
    assert_eq!(
        code(
            f.core
                .execute_sql_in_session(&ctx(A), &mut s, "SELECT id FROM ca LIMIT 5")
        ),
        "ok"
    );
}

#[test]
fn grants_do_not_cross_tenants() {
    let f = fx("selpriv-tenant");
    let bob = role(&f.core.storage, B, "bob");
    f.admin_run("GRANT SELECT ON ca TO PUBLIC");
    let mut s = bound(bob, B, false);
    assert_eq!(
        code(
            f.core
                .execute_sql_in_session(&ctx(B), &mut s, "SELECT id FROM ca LIMIT 5")
        ),
        "42501"
    );
}

#[test]
fn error_order_is_resolution_then_privilege_then_syntax() {
    let f = fx("selpriv-order");
    assert_eq!(f.alice_run("SELECT FROM FROM ca"), "42501");
    // 無い表には権限の判定が無く、構文の誤りのまま。
    assert_eq!(f.alice_run("SELECT FROM FROM nosuch"), "42601");
    assert_eq!(f.alice_run("SELECT id FROM nosuch LIMIT 5"), "42P01");
    assert_eq!(f.alice_run("SELECT id FROM s_nowhere.ca LIMIT 5"), "3F000");
    // 権限を 1 つでも持てば、構文の誤りを受け取る。
    f.admin_run("GRANT SELECT ON ca TO alice");
    assert_eq!(f.alice_run("SELECT FROM FROM ca"), "42601");
}

/// 暫定規則（列単位の付与だけでは表単位の要求を満たさない）を Issue #2083 で置き換えた後の契約。列単位の
/// 付与は、文が名指しする列に限って読み取りを満たす（`*`・疑似列 `id` は表単位のまま。詳細は
/// `column_privilege_tests`）。
#[test]
fn column_level_grant_satisfies_only_the_granted_columns() {
    let f = fx("selpriv-column");
    f.admin_run("GRANT SELECT (n) ON ca TO alice");
    assert_eq!(f.alice_run("SELECT n FROM ca LIMIT 5"), "ok");
    assert_eq!(f.alice_run("SELECT embedding FROM ca LIMIT 5"), "42501");
    assert_eq!(f.alice_run("SELECT * FROM ca LIMIT 5"), "42501");
}

#[test]
fn temp_table_is_readable_without_grants() {
    let f = fx("selpriv-temp");
    let mut s = bound(f.alice, A, false);
    f.core
        .execute_sql_in_session(
            &ctx(A),
            &mut s,
            "CREATE TEMP TABLE tmp1 (id BIGINT PRIMARY KEY, n BIGINT)",
        )
        .expect("temp table");
    assert_eq!(
        code(
            f.core
                .execute_sql_in_session(&ctx(A), &mut s, "SELECT id FROM tmp1 LIMIT 5")
        ),
        "ok"
    );
}

#[test]
fn row_lock_needs_update_in_addition_to_select() {
    let f = fx("selpriv-lock");
    f.admin_run("GRANT SELECT ON ca TO alice");
    let mut s = bound(f.alice, A, false);
    let mut txn = f.core.new_session_transaction();
    f.core
        .execute_sql_in_txn(&ctx(A), &mut s, &mut txn, "BEGIN")
        .expect("begin");
    let lock = "SELECT id FROM ca LIMIT 5 FOR UPDATE";
    let r = f.core.execute_sql_in_txn(&ctx(A), &mut s, &mut txn, lock);
    assert_eq!(code(r), "42501");
    assert_eq!(txn.status(), TransactionStatus::Failed);
    f.core
        .execute_sql_in_txn(&ctx(A), &mut s, &mut txn, "ROLLBACK")
        .expect("rollback");
    f.admin_run("GRANT UPDATE ON ca TO alice");
    f.core
        .execute_sql_in_txn(&ctx(A), &mut s, &mut txn, "BEGIN")
        .expect("begin");
    let r = f.core.execute_sql_in_txn(&ctx(A), &mut s, &mut txn, lock);
    assert_ne!(code(r), "42501");
}

#[test]
fn cursor_is_checked_at_declare_and_not_at_fetch() {
    let f = fx("selpriv-cursor");
    let mut s = bound(f.alice, A, false);
    let decl = "DECLARE c CURSOR FOR SELECT id FROM ca LIMIT 5";
    let mut txn = f.core.new_session_transaction();
    f.core
        .execute_sql_in_txn(&ctx(A), &mut s, &mut txn, "BEGIN")
        .expect("begin");
    let r = f.core.execute_sql_in_txn(&ctx(A), &mut s, &mut txn, decl);
    assert_eq!(code(r), "42501");
    assert_eq!(txn.status(), TransactionStatus::Failed);
    f.core
        .execute_sql_in_txn(&ctx(A), &mut s, &mut txn, "ROLLBACK")
        .expect("rollback");

    f.admin_run("GRANT SELECT ON ca TO alice");
    f.core
        .execute_sql_in_txn(&ctx(A), &mut s, &mut txn, "BEGIN")
        .expect("begin");
    f.core
        .execute_sql_in_txn(&ctx(A), &mut s, &mut txn, decl)
        .expect("declare");
    // DECLARE の後の REVOKE は開いているカーソルに影響しない（結果は DECLARE の時点で確定する）。
    f.admin_run("REVOKE SELECT ON ca FROM alice");
    let r = f
        .core
        .execute_sql_in_txn(&ctx(A), &mut s, &mut txn, "FETCH 1 FROM c");
    assert_eq!(code(r), "ok");
    f.core
        .execute_sql_in_txn(&ctx(A), &mut s, &mut txn, "ROLLBACK")
        .expect("rollback");
}

/// Issue #3175: 内側が JOIN の DECLARE は全 relation（別名付き含む）の SELECT 権限を DECLARE の
/// 時点で検査する。片側だけの付与は `42501`（Tx は `Failed`）、両側付与で成功し、後の REVOKE は
/// 開いているカーソルへ影響しない。
#[test]
fn join_cursor_is_checked_on_every_relation_at_declare() {
    let f = fx("selpriv-cursor-join");
    let mut s = bound(f.alice, A, false);
    for decl in [
        "DECLARE c CURSOR FOR SELECT ca.id FROM ca JOIN cb ON ca.id = cb.id LIMIT 5",
        "DECLARE c CURSOR FOR SELECT x.id FROM ca x JOIN cb y ON x.id = y.id LIMIT 5",
    ] {
        f.admin_run("GRANT SELECT ON ca TO alice");
        let mut txn = f.core.new_session_transaction();
        f.core
            .execute_sql_in_txn(&ctx(A), &mut s, &mut txn, "BEGIN")
            .expect("begin");
        let r = f.core.execute_sql_in_txn(&ctx(A), &mut s, &mut txn, decl);
        assert_eq!(code(r), "42501", "{decl}");
        assert_eq!(txn.status(), TransactionStatus::Failed);
        f.core
            .execute_sql_in_txn(&ctx(A), &mut s, &mut txn, "ROLLBACK")
            .expect("rollback");

        f.admin_run("GRANT SELECT ON cb TO alice");
        f.core
            .execute_sql_in_txn(&ctx(A), &mut s, &mut txn, "BEGIN")
            .expect("begin");
        f.core
            .execute_sql_in_txn(&ctx(A), &mut s, &mut txn, decl)
            .expect("declare with both granted");
        f.admin_run("REVOKE SELECT ON ca FROM alice");
        f.admin_run("REVOKE SELECT ON cb FROM alice");
        let r = f
            .core
            .execute_sql_in_txn(&ctx(A), &mut s, &mut txn, "FETCH 1 FROM c");
        assert_eq!(code(r), "ok");
        f.core
            .execute_sql_in_txn(&ctx(A), &mut s, &mut txn, "ROLLBACK")
            .expect("rollback");
    }
}

/// Issue #3176: 内側が集合演算・CTE 入力の JOIN の DECLARE も、全枝・CTE 本文の基底表・JOIN の
/// 相手表の SELECT 権限を DECLARE の時点で検査する（1 つでも欠ければ `42501`。FETCH では再検査しない）。
#[test]
fn set_operation_and_cte_join_cursor_is_checked_on_every_relation_at_declare() {
    let f = fx("selpriv-cursor-setop-cte");
    let mut s = bound(f.alice, A, false);
    for decl in [
        "DECLARE c CURSOR FOR SELECT id FROM ca UNION ALL SELECT id FROM cb",
        "DECLARE c CURSOR FOR SELECT id FROM ca INTERSECT SELECT id FROM cb",
        "DECLARE c CURSOR FOR WITH w AS (SELECT id FROM ca LIMIT 5) SELECT w.id FROM w JOIN cb ON w.id = cb.id LIMIT 5",
        "DECLARE c CURSOR FOR WITH w AS (SELECT id FROM cb LIMIT 5) SELECT w.id FROM w JOIN ca ON w.id = ca.id LIMIT 5",
    ] {
        f.admin_run("GRANT SELECT ON ca TO alice");
        let mut txn = f.core.new_session_transaction();
        f.core
            .execute_sql_in_txn(&ctx(A), &mut s, &mut txn, "BEGIN")
            .expect("begin");
        let r = f.core.execute_sql_in_txn(&ctx(A), &mut s, &mut txn, decl);
        assert_eq!(code(r), "42501", "{decl}");
        assert_eq!(txn.status(), TransactionStatus::Failed);
        f.core
            .execute_sql_in_txn(&ctx(A), &mut s, &mut txn, "ROLLBACK")
            .expect("rollback");

        f.admin_run("GRANT SELECT ON cb TO alice");
        f.core
            .execute_sql_in_txn(&ctx(A), &mut s, &mut txn, "BEGIN")
            .expect("begin");
        f.core
            .execute_sql_in_txn(&ctx(A), &mut s, &mut txn, decl)
            .expect("declare with every relation granted");
        f.admin_run("REVOKE SELECT ON ca FROM alice");
        f.admin_run("REVOKE SELECT ON cb FROM alice");
        let r = f
            .core
            .execute_sql_in_txn(&ctx(A), &mut s, &mut txn, "FETCH 1 FROM c");
        assert_eq!(code(r), "ok", "{decl}");
        f.core
            .execute_sql_in_txn(&ctx(A), &mut s, &mut txn, "ROLLBACK")
            .expect("rollback");
    }
}

#[test]
fn extended_query_is_checked_at_parse_bind_and_describe() {
    let f = fx("selpriv-extended");
    let sql = "SELECT id FROM ca LIMIT 5";
    let s = bound(f.alice, A, false);
    // 付与なし: Parse の時点で拒否する。
    let e = f
        .core
        .parse_sql_prepared_with_declared_in_session(&s, sql, &[])
        .expect_err("denied at parse");
    assert_eq!(e.wire_code(), "42501");

    f.admin_run("GRANT SELECT ON ca TO alice");
    let prepared = f
        .core
        .parse_sql_prepared_with_declared_in_session(&s, sql, &[])
        .expect("parse");
    f.core
        .describe_prepared_in_session(&s, &prepared)
        .expect("describe");
    let txn = f.core.new_session_transaction();
    f.core
        .bind_prepared_in_txn(&s, &txn, &prepared, &[])
        .expect("bind");
    // Parse 後の REVOKE は Bind と Describe で反映する。
    f.admin_run("REVOKE SELECT ON ca FROM alice");
    let e = f
        .core
        .bind_prepared_in_txn(&s, &txn, &prepared, &[])
        .expect_err("denied at bind");
    assert_eq!(e.wire_code(), "42501");
    let e = f
        .core
        .describe_prepared_in_session(&s, &prepared)
        .expect_err("denied at describe");
    assert_eq!(e.wire_code(), "42501");
}

/// portal の Execute 直前の再検査: Bind 済みの文でも、その後の `REVOKE` と `SET ROLE` 相当の主体
/// 変更を反映して `42501` にする（Bind の結果を使い回さない）。
#[test]
fn portal_execute_rechecks_privileges_after_bind() {
    let f = fx("selpriv-portal-exec");
    let sql = "SELECT id FROM ca LIMIT 5";
    f.admin_run("GRANT SELECT ON ca TO alice");
    let s = bound(f.alice, A, false);
    let prepared = f
        .core
        .parse_sql_prepared_with_declared_in_session(&s, sql, &[])
        .expect("parse");
    let txn = f.core.new_session_transaction();
    let parsed = f
        .core
        .bind_prepared_in_txn(&s, &txn, &prepared, &[])
        .expect("bind");
    f.core
        .recheck_prepared_read_privileges_in_txn(&s, &txn, &prepared, &parsed)
        .expect("granted: execute allowed");
    // Bind 後の REVOKE は Execute 前の再検査で拒否する。
    f.admin_run("REVOKE SELECT ON ca FROM alice");
    let e = f
        .core
        .recheck_prepared_read_privileges_in_txn(&s, &txn, &prepared, &parsed)
        .expect_err("denied at execute");
    assert_eq!(e.wire_code(), "42501");
    // 現在ロールが変わった（付与の無いロール）セッションも拒否する。
    f.admin_run("GRANT SELECT ON ca TO alice");
    let other = bound(f.admin, A, false);
    let e = f
        .core
        .recheck_prepared_read_privileges_in_txn(&other, &txn, &prepared, &parsed)
        .expect_err("other principal denied");
    assert_eq!(e.wire_code(), "42501");
}

/// Bind 後に参照先が DROP されても、Execute 前の再検査は検査を省略せず拒否する（fail-closed。
/// 展開済みの文だけが残って、権限の無いロールが読めてしまう経路を作らない）。
#[test]
fn portal_execute_denies_when_referenced_relation_was_dropped() {
    let f = fx("selpriv-portal-dropped");
    let sql = "SELECT id FROM ca LIMIT 5";
    f.admin_run("GRANT SELECT ON ca TO alice");
    let s = bound(f.alice, A, false);
    let prepared = f
        .core
        .parse_sql_prepared_with_declared_in_session(&s, sql, &[])
        .expect("parse");
    let txn = f.core.new_session_transaction();
    let parsed = f
        .core
        .bind_prepared_in_txn(&s, &txn, &prepared, &[])
        .expect("bind");
    f.admin_run("DROP TABLE ca");
    let e = f
        .core
        .recheck_prepared_read_privileges_in_txn(&s, &txn, &prepared, &parsed)
        .expect_err("dropped relation must not skip the check");
    assert_eq!(e.wire_code(), "42P01");
}

/// SCHEMA 修飾の参照先が Bind 後に DROP されたときの再検査エラーは、内部 relation キー
/// （`#<schema_id>.<name>`）を含めず利用者向けの名前だけを返す（内部 ID の露出防止。ADR D2）。
#[test]
fn portal_execute_stale_schema_relation_error_hides_internal_key() {
    let f = fx("selpriv-portal-dropped-schema");
    f.admin_run("CREATE SCHEMA s");
    f.admin_run("CREATE TABLE s.t (id BIGINT PRIMARY KEY, name TEXT)");
    f.admin_run("GRANT USAGE ON SCHEMA s TO alice");
    f.admin_run("GRANT SELECT ON s.t TO alice");
    let s = bound(f.alice, A, false);
    let prepared = f
        .core
        .parse_sql_prepared_with_declared_in_session(&s, "SELECT id FROM s.t", &[])
        .expect("parse");
    let txn = f.core.new_session_transaction();
    let parsed = f
        .core
        .bind_prepared_in_txn(&s, &txn, &prepared, &[])
        .expect("bind");
    f.admin_run("DROP TABLE s.t");
    let e = f
        .core
        .recheck_prepared_read_privileges_in_txn(&s, &txn, &prepared, &parsed)
        .expect_err("dropped relation must not skip the check");
    assert_eq!(e.wire_code(), "42P01");
    assert!(!e.client_message().contains('#'), "{}", e.client_message());
    assert!(e.client_message().contains('t'));
}

/// 未修飾名は `search_path` で SCHEMA 配下の表へは解決されない（`public` の裸の名前だけを引く）ため、
/// 同名の SCHEMA 表への権限は未修飾の参照に効かない。SELECT 権限の無いロールは、SCHEMA の USAGE が
/// あっても未修飾名で SCHEMA 表を読めない（存在しない扱いの `42P01`）。
#[test]
fn unqualified_name_never_reaches_schema_table() {
    let f = fx("selpriv-unqualified-schema");
    f.admin_run("CREATE SCHEMA s");
    f.admin_run("CREATE TABLE s.only_in_schema (id BIGINT PRIMARY KEY)");
    f.admin_run("GRANT USAGE ON SCHEMA s TO alice");
    assert_eq!(f.alice_run("SELECT id FROM only_in_schema"), "42P01");
    assert_eq!(f.alice_run("SELECT id FROM s.only_in_schema"), "42501");
}

#[test]
fn bound_http_read_api_is_checked_before_binding() {
    let f = fx("selpriv-http");
    let s = bound(f.alice, A, false);
    let never_bound = || SqlSurfaceError::invalid_input("binder reached");
    let r = f
        .core
        .execute_bound_scan_in_session(&ctx(A), &s, "ca", |_, _| Err(never_bound()));
    assert_eq!(r.expect_err("denied").wire_code(), "42501");
    let r = f
        .core
        .execute_bound_search_in_session(&ctx(A), &s, "ca", |_, _| Err(never_bound()));
    assert_eq!(r.expect_err("denied").wire_code(), "42501");
    let r = f
        .core
        .execute_bound_aggregate_in_session(&ctx(A), &s, "ca", |_, _| Err(never_bound()));
    assert_eq!(r.expect_err("denied").wire_code(), "42501");
    let r = f
        .core
        .explain_bound_scan_in_session(&ctx(A), &s, "ca", |_, _| Err(never_bound()));
    assert_eq!(r.expect_err("denied").wire_code(), "42501");
    f.admin_run("GRANT SELECT ON ca TO alice");
    let r = f
        .core
        .execute_bound_scan_in_session(&ctx(A), &s, "ca", |_, _| Err(never_bound()));
    // 権限があれば束縛まで進む（束縛クロージャのエラーが返る）。
    assert_ne!(r.expect_err("binder").wire_code(), "42501");
    // 未束縛のセッションは従来どおり束縛まで進む。
    let unbound = SessionState::default();
    let r =
        f.core
            .execute_bound_scan_in_session(&ctx(A), &unbound, "cb", |_, _| Err(never_bound()));
    assert_ne!(r.expect_err("binder").wire_code(), "42501");
}

/// BEGIN 後に別セッションが表を DROP しても、明示 Tx は BEGIN 時のスナップショットで解析・実行する。
/// 権限検査も同じスナップショットで引き、最新カタログで不在の表を検査省略にしない（fail-closed）。
#[test]
fn explicit_txn_check_uses_begin_snapshot_after_concurrent_drop() {
    let f = fx("selpriv-drop-after-begin");
    let mut s = bound(f.alice, A, false);
    let mut txn = f.core.new_session_transaction();
    f.core
        .execute_sql_in_txn(&ctx(A), &mut s, &mut txn, "BEGIN")
        .expect("begin");
    f.admin_run("DROP TABLE ca");
    let r = f
        .core
        .execute_sql_in_txn(&ctx(A), &mut s, &mut txn, "SELECT id FROM ca LIMIT 5");
    assert_eq!(code(r), "42501");
    f.core
        .execute_sql_in_txn(&ctx(A), &mut s, &mut txn, "ROLLBACK")
        .expect("rollback");
}

/// 実表 `"only"` の別名 `x`（`ONLY` 直後の識別子）は、通常 SQL でも準備済み文でも関係名として扱われない。
/// 権限があれば両経路で成功し、権限が無ければ両経路で `42501`。Parse 時に実在を確認した実表が Parse 後に
/// DROP されたときだけ、Bind は `42P01` で拒否する（Issue #1967。規則は通常 SQL と同一）。
#[test]
fn alias_after_quoted_only_table_is_not_a_missing_relation_in_either_protocol() {
    let f = fx("selpriv-only-alias");
    f.admin_run("CREATE TABLE \"only\" (id BIGINT PRIMARY KEY)");
    let sql = "SELECT x.id FROM \"only\" x";
    let s = bound(f.alice, A, false);
    let mut simple = bound(f.alice, A, false);
    let denied = f
        .core
        .execute_sql_in_session(&ctx(A), &mut simple, sql)
        .expect_err("simple denied");
    assert_eq!(denied.wire_code(), "42501");
    let e = f
        .core
        .parse_sql_prepared_with_declared_in_session(&s, sql, &[])
        .expect_err("prepared denied");
    assert_eq!(e.wire_code(), "42501");

    f.admin_run("GRANT SELECT ON \"only\" TO alice");
    f.core
        .execute_sql_in_session(&ctx(A), &mut simple, sql)
        .expect("simple granted");
    let prepared = f
        .core
        .parse_sql_prepared_with_declared_in_session(&s, sql, &[])
        .expect("prepared granted");
    let txn = f.core.new_session_transaction();
    f.core
        .bind_prepared_in_txn(&s, &txn, &prepared, &[])
        .expect("bind");
    f.admin_run("DROP TABLE \"only\"");
    let e = f
        .core
        .bind_prepared_in_txn(&s, &txn, &prepared, &[])
        .expect_err("dropped after parse");
    assert_eq!(e.wire_code(), "42P01");
}

/// Bind 後にビューが DROP され、同名で別本文のビューが作られて GRANT されても、古い portal の
/// Execute 前の照合は失効として拒否する（名前の ACL だけを見ると、新しいビューの権限で古い本文＝別の表を
/// 読めてしまう。Issue #1967）。別の主体（`SET ROLE` 相当）でも同様。変更がなければ通る。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 同じ名前の作り直し（Issue #3576）。作り直されたビューは別のビューとして固定文言の 0A000 で拒否する
#[test]
fn replaced_view_invalidates_bound_portal_even_with_new_grant() {
    let f = fx("selpriv-view-replaced");
    f.admin_run("CREATE VIEW v AS SELECT n FROM ca");
    f.admin_run("GRANT SELECT ON v TO alice");
    f.admin_run("GRANT SELECT ON ca TO admin_r");
    let s = bound(f.alice, A, false);
    let prepared = f
        .core
        .parse_sql_prepared_with_declared_in_session(&s, "SELECT n FROM v", &[])
        .expect("parse");
    let txn = f.core.new_session_transaction();
    let identity = f
        .core
        .prepared_relation_identity_in_txn(&s, &txn, &prepared)
        .expect("identity");
    f.core
        .check_prepared_relation_identity(&s, &txn, &prepared, &identity)
        .expect("unchanged definitions stay valid");
    let parsed = f
        .core
        .bind_prepared_in_txn(&s, &txn, &prepared, &[])
        .expect("bind");

    f.admin_run("DROP VIEW v");
    f.admin_run("CREATE VIEW v AS SELECT n FROM cb");
    f.admin_run("GRANT SELECT ON v TO alice");
    // 新しい本文の表の権限をビューの所有者が持たなければ、再検査だけでも拒否する（Issue #4693）。
    let e = f
        .core
        .recheck_prepared_read_privileges_in_txn(&s, &txn, &prepared, &parsed)
        .expect_err("the owner of the new view cannot read its body");
    assert_eq!(e.wire_code(), "42501");
    f.admin_run("GRANT SELECT ON cb TO admin_r");
    // 所有者が両方の表を読めれば、名前ベースの再検査は新しいビューの権限で通ってしまう（これだけでは足りない）。
    f.core
        .recheck_prepared_read_privileges_in_txn(&s, &txn, &prepared, &parsed)
        .expect("name-based recheck alone passes");
    let e = f
        .core
        .check_prepared_relation_identity(&s, &txn, &prepared, &identity)
        .expect_err("replaced view must invalidate the portal");
    assert_eq!(e.wire_code(), "0A000");
    // 現在ロールが変わった（新しいビューだけに権限を持つ）セッションでも同じ。
    f.admin_run("GRANT SELECT ON v TO admin_r");
    let other = bound(f.admin, A, false);
    let e = f
        .core
        .check_prepared_relation_identity(&other, &txn, &prepared, &identity)
        .expect_err("other principal also invalidated");
    assert_eq!(e.wire_code(), "0A000");
}

/// Parse 後に matview が DROP されると、Bind 後の再検査は誤分類として読み飛ばさず `42P01` で拒否する。
#[test]
fn dropped_materialized_view_is_rejected_after_parse() {
    let f = fx("selpriv-matview-dropped");
    f.admin_run("CREATE MATERIALIZED VIEW mv AS SELECT n FROM ca");
    f.admin_run("GRANT SELECT ON mv TO alice");
    let s = bound(f.alice, A, false);
    let prepared = f
        .core
        .parse_sql_prepared_with_declared_in_session(&s, "SELECT n FROM mv", &[])
        .expect("parse");
    let txn = f.core.new_session_transaction();
    let parsed = f
        .core
        .bind_prepared_in_txn(&s, &txn, &prepared, &[])
        .expect("bind");
    f.admin_run("DROP MATERIALIZED VIEW mv");
    let e = f
        .core
        .recheck_prepared_read_privileges_in_txn(&s, &txn, &prepared, &parsed)
        .expect_err("dropped matview must not skip the check");
    assert_eq!(e.wire_code(), "42P01");
}

/// INHERIT の閉包を SELECT の実効権限に反映する（Issue #1967・#2860）。INHERIT 真の辺（多段を含む）の先への
/// 付与で読め、INHERIT 偽の辺では読めず、`REVOKE` 後は読めない。
#[test]
fn select_follows_inherit_membership_closure() {
    let f = fx("selpriv-inherit");
    let q = "SELECT id FROM ca LIMIT 5";
    f.admin_run("CREATE ROLE readers");
    f.admin_run("CREATE ROLE mid");
    f.admin_run("GRANT SELECT ON ca TO readers");
    assert_eq!(f.alice_run(q), "42501");
    // INHERIT 偽の辺は権限を運ばない。
    f.admin_run("GRANT readers TO alice WITH INHERIT FALSE");
    assert_eq!(f.alice_run(q), "42501");
    f.admin_run("REVOKE readers FROM alice");
    f.admin_run("GRANT readers TO alice WITH INHERIT TRUE");
    assert_eq!(f.alice_run(q), "ok");
    f.admin_run("REVOKE readers FROM alice");
    assert_eq!(f.alice_run(q), "42501");
    // 多段（alice -> mid -> readers）。
    f.admin_run("GRANT readers TO mid WITH INHERIT TRUE");
    f.admin_run("GRANT mid TO alice WITH INHERIT TRUE");
    assert_eq!(f.alice_run(q), "ok");
    // 途中の辺が INHERIT 偽なら届かない。
    f.admin_run("REVOKE mid FROM alice");
    f.admin_run("GRANT mid TO alice WITH INHERIT FALSE");
    assert_eq!(f.alice_run(q), "42501");
}

/// 構文語と同名の実表（`"if"`・`"only"`・`"exists"`）は、暗黙別名・`AS` 別名・別名なしのどれで読んでも
/// 権限検査から外れない（通常 SQL と準備済み文の両方。権限なしは `42501`、権限ありは成功）。収集器の
/// 推測ではなく、解析が実在を確認した relation も検査対象に合成する（Issue #1967）。
#[test]
fn syntax_word_named_tables_are_gated_in_both_protocols() {
    let f = fx("selpriv-syntax-words");
    let s = bound(f.alice, A, false);
    let mut simple = bound(f.alice, A, false);
    for word in ["if", "only", "exists"] {
        f.admin_run(&format!("CREATE TABLE \"{word}\" (id BIGINT PRIMARY KEY)"));
        let queries = [
            format!("SELECT id FROM \"{word}\""),
            format!("SELECT x.id FROM \"{word}\" AS x"),
            format!("SELECT x.id FROM \"{word}\" x"),
            format!("SELECT id FROM \"{word}\" exists"),
        ];
        for q in &queries {
            // `exists` 自身を別名にする形は `"exists"` 表では意味が変わるため、構文が通るものだけを見る。
            let denied_simple = code(f.core.execute_sql_in_session(&ctx(A), &mut simple, q));
            if denied_simple == "42601" || denied_simple == "42P01" {
                continue;
            }
            assert_eq!(denied_simple, "42501", "simple: {q}");
            let e = f
                .core
                .parse_sql_prepared_with_declared_in_session(&s, q, &[])
                .expect_err("prepared denied");
            assert_eq!(e.wire_code(), "42501", "prepared: {q}");
        }
        f.admin_run(&format!("GRANT SELECT ON \"{word}\" TO alice"));
        for q in &queries {
            let granted = code(f.core.execute_sql_in_session(&ctx(A), &mut simple, q));
            if granted == "42601" || granted == "42P01" {
                continue;
            }
            assert_eq!(granted, "ok", "simple granted: {q}");
            f.core
                .parse_sql_prepared_with_declared_in_session(&s, q, &[])
                .unwrap_or_else(|e| panic!("prepared granted {q}: {e:?}"));
        }
    }
    // 対象の形が 1 件も通らずに空振りしていないこと。
    assert_eq!(
        code(
            f.core
                .execute_sql_in_session(&ctx(A), &mut simple, "SELECT id FROM \"if\" exists")
        ),
        "ok"
    );
}

/// ビューだけに SELECT を付与したロールは、基底表と同名の別名・列を含む問い合わせでもビューを読める
/// （ビューの展開中に解決された基底表は ACL を要求しない。通常 SQL と準備済み文の両方。Issue #1967）。
#[test]
fn view_reader_is_not_asked_for_base_table_privilege_by_alias_or_column() {
    let f = fx("selpriv-base-alias");
    f.admin_run("CREATE VIEW v AS SELECT n FROM ca");
    f.admin_run("GRANT SELECT ON v TO alice");
    f.admin_run("GRANT SELECT ON ca TO admin_r");
    let s = bound(f.alice, A, false);
    let mut simple = bound(f.alice, A, false);
    for q in [
        "SELECT n FROM v",
        "SELECT ca.n FROM v AS ca",
        "SELECT ca.n FROM v ca",
        "SELECT n AS ca FROM v",
    ] {
        assert_eq!(
            code(f.core.execute_sql_in_session(&ctx(A), &mut simple, q)),
            "ok",
            "simple: {q}"
        );
        f.core
            .parse_sql_prepared_with_declared_in_session(&s, q, &[])
            .unwrap_or_else(|e| panic!("prepared {q}: {e:?}"));
    }
    // 基底表そのものは読めない。
    assert_eq!(
        code(
            f.core
                .execute_sql_in_session(&ctx(A), &mut simple, "SELECT n FROM ca")
        ),
        "42501"
    );
}

/// 入れ子のビュー（`v_outer` -> `v_inner` -> 表）を Bind した後、外側の定義は変えずに内側のビューだけが
/// `CREATE OR REPLACE` で別の表へ向け直されたら、portal は失効する（外側の定義が不変でも、Bind 時に
/// 展開した本文は古い。`SET ROLE` 相当の別の主体でも同じ。Issue #1967）。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 同じ名前の作り直し（Issue #3576）。作り直されたビューは別のビューとして固定文言の 0A000 で拒否する
#[test]
fn nested_view_replacement_invalidates_bound_portal() {
    let f = fx("selpriv-nested-view");
    f.admin_run("CREATE VIEW v_inner AS SELECT n FROM ca");
    f.admin_run("CREATE VIEW v_outer AS SELECT n FROM v_inner");
    f.admin_run("GRANT SELECT ON v_outer TO alice");
    f.admin_run("GRANT SELECT ON ca TO admin_r");
    let s = bound(f.alice, A, false);
    let prepared = f
        .core
        .parse_sql_prepared_with_declared_in_session(&s, "SELECT n FROM v_outer", &[])
        .expect("parse");
    let txn = f.core.new_session_transaction();
    let identity = f
        .core
        .prepared_relation_identity_in_txn(&s, &txn, &prepared)
        .expect("identity");
    f.core
        .bind_prepared_in_txn(&s, &txn, &prepared, &[])
        .expect("bind");
    f.core
        .check_prepared_relation_identity(&s, &txn, &prepared, &identity)
        .expect("unchanged");
    f.admin_run("CREATE OR REPLACE VIEW v_inner AS SELECT n FROM cb");
    f.admin_run("GRANT SELECT ON v_outer TO admin_r");
    for who in [&s, &bound(f.admin, A, false)] {
        let e = f
            .core
            .check_prepared_relation_identity(who, &txn, &prepared, &identity)
            .expect_err("nested replacement must invalidate the portal");
        assert_eq!(e.wire_code(), "0A000");
    }
}

/// 外側のビューの本文が集合演算で入れ子のビューと別の表（bool リテラルを含む）を読む形でも、入れ子のビューの置換を検知して portal を失効させる。保存済み本文の字句解析が
/// 失敗しても黙って見逃さない（Issue #1967）。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 同じ名前の作り直し（Issue #3576）。作り直されたビューは別のビューとして固定文言の 0A000 で拒否する
#[test]
fn nested_view_in_multi_relation_body_with_bool_literal_invalidates_portal() {
    let f = fx("selpriv-nested-join");
    f.admin_run("CREATE TABLE bt (id BIGINT PRIMARY KEY, n BIGINT, ok BOOLEAN)");
    f.admin_run("CREATE VIEW v_inner AS SELECT n FROM ca");
    f.admin_run(
        "CREATE VIEW v_outer AS SELECT n FROM bt WHERE true \
         UNION ALL SELECT n FROM v_inner",
    );
    f.admin_run("GRANT SELECT ON v_outer TO alice");
    f.admin_run("GRANT SELECT ON ca TO admin_r");
    let s = bound(f.alice, A, false);
    let prepared = f
        .core
        .parse_sql_prepared_with_declared_in_session(&s, "SELECT n FROM v_outer", &[])
        .expect("parse");
    let txn = f.core.new_session_transaction();
    let identity = f
        .core
        .prepared_relation_identity_in_txn(&s, &txn, &prepared)
        .expect("identity must be computable for stored bodies with internal keys");
    f.core
        .check_prepared_relation_identity(&s, &txn, &prepared, &identity)
        .expect("unchanged");
    f.admin_run("CREATE OR REPLACE VIEW v_inner AS SELECT n FROM cb");
    f.admin_run("GRANT SELECT ON v_outer TO admin_r");
    let other = bound(f.admin, A, false);
    let e = f
        .core
        .check_prepared_relation_identity(&other, &txn, &prepared, &identity)
        .expect_err("nested replacement must invalidate the portal");
    assert_eq!(e.wire_code(), "0A000");
}

/// `EXPLAIN`（と `USING PLAN` の SELECT）は明示 Tx でも最新の確定カタログで解析・実行されるため、ACL も
/// 最新で判定する。`BEGIN` 後に別セッションが表を DROP して同名で作り直し（権限は付与しない）たとき、
/// 旧スナップショットの ACL で新しい表を読めてはならない（Issue #1967）。通常の SELECT は従来どおり
/// `BEGIN` 時点の ACL・カタログで判定する。
#[test]
fn latest_catalog_statements_check_acl_on_the_latest_catalog_in_a_transaction() {
    let f = fx("selpriv-latest-acl");
    f.admin_run("GRANT SELECT ON ca TO alice");
    let mut s = bound(f.alice, A, false);
    let mut txn = f.core.new_session_transaction();
    f.core
        .execute_sql_in_txn(&ctx(A), &mut s, &mut txn, "BEGIN")
        .expect("begin");
    // BEGIN 後に同名の表が作り直され、権限は付与されない。
    f.admin_run("DROP TABLE ca");
    f.admin_run("CREATE TABLE ca (embedding VECTOR(2), n BIGINT)");
    let explain = f.core.execute_sql_in_txn(
        &ctx(A),
        &mut s,
        &mut txn,
        "EXPLAIN SELECT n FROM ca LIMIT 5",
    );
    assert_eq!(code(explain), "42501");
}
/// SQL の DDL で作った入れ子の matview について、`WITH HOLD` カーソルの照合に使う指紋
/// （`relation_definition_fingerprint_in_txn`。Issue #3574・#3581）を取る。
fn held_identity(f: &Fx, root: &str) -> Vec<crate::catalog::privilege::RelationFingerprintEntry> {
    use redb::ReadableDatabase;
    let rt = f.core.storage_for_test().db().begin_read().expect("read");
    crate::catalog::privilege::relation_definition_fingerprint_in_txn(&rt, &[root.to_string()])
        .expect("fingerprint")
}

/// SQL 経路の DDL で作った入れ子の matview でも、定義の指紋は基底表まで届く。基底表の `ALTER TABLE` で変わり、
/// 行の書き込みでは変わらない。portal の失効判定（#1967）は基底表の変更で失効せず、挙動は変わらない。
#[test]
fn held_cursor_identity_reaches_base_table_of_sql_created_matviews() {
    let f = fx("selpriv-held-identity");
    f.admin_run("CREATE VIEW v_in AS SELECT n FROM ca");
    f.admin_run("CREATE MATERIALIZED VIEW mv_in AS SELECT n FROM v_in");
    f.admin_run("CREATE MATERIALIZED VIEW mv_out AS SELECT n FROM mv_in");
    f.admin_run("GRANT SELECT ON mv_out TO alice");
    let s = bound(f.alice, A, false);
    let prepared = f
        .core
        .parse_sql_prepared_with_declared_in_session(&s, "SELECT n FROM mv_out", &[])
        .expect("parse");
    let txn = f.core.new_session_transaction();
    let portal_identity = f
        .core
        .prepared_relation_identity_in_txn(&s, &txn, &prepared)
        .expect("identity");

    let before = held_identity(&f, "mv_out");
    for n in ["mv_out", "mv_in", "v_in", "ca"] {
        assert!(
            before.iter().any(|e| e.name == n),
            "{n} missing: {before:?}"
        );
    }
    // 行の書き込みは文ごとに、宣言時相当の指紋と一致し続けることを確かめる（空表へ戻った後だけで比べない）。
    for sql in [
        "INSERT INTO ca (id, embedding, n) VALUES (1, '[1,2]', 1)",
        "UPDATE ca SET n = 2",
        "DELETE FROM ca",
    ] {
        f.admin_run(sql);
        assert_eq!(before, held_identity(&f, "mv_out"), "changed after: {sql}");
    }

    f.admin_run("ALTER TABLE ca ADD COLUMN extra TEXT");
    assert_ne!(before, held_identity(&f, "mv_out"));
    f.core
        .check_prepared_relation_identity(&s, &txn, &prepared, &portal_identity)
        .expect("base table change must not invalidate the portal");
}

/// `suffix` で終わる名前の relation の内部キー（SCHEMA 配下は `#<id>.<name>`。表・ビュー・matview を引く）。
fn internal_keys_named(f: &Fx, name: &str) -> Vec<String> {
    use redb::{ReadableDatabase, ReadableTable};
    let rt = f.core.storage_for_test().db().begin_read().expect("read");
    let mut out = Vec::new();
    let dot = format!(".{name}");
    for def in [
        crate::catalog::VIEWS_TABLE,
        crate::catalog::materialized::MATERIALIZED_VIEWS_TABLE,
    ] {
        if let Ok(t) = redb::ReadTransaction::open_table(&rt, def) {
            for e in t.iter().expect("iter") {
                let (k, _) = e.expect("row");
                if k.value() == name || k.value().ends_with(&dot) {
                    out.push(k.value().to_string());
                }
            }
        }
    }
    out
}

/// 作成時の検証を通った正常な定義では、`WITH HOLD` カーソルの定義の指紋（Issue #3574）が誤って
/// `CorruptSchema` にならない（誤拒否の確認）。作成が受理された形は、根にした指紋が `Ok` になることを固定する。
/// CTE・導出表・テナント SCHEMA 修飾の基底表・LIMIT の無い JOIN は作成時に拒否される（本文の許可形状外・
/// `SchemaDependencyForbidden`）ため、指紋の対象にならない。この拒否が緩んだらこの表の `false` を直して再評価する。
/// `search_path` による未修飾の解決は、保存本文が内部キーでも指紋が `Ok` になることを確かめる。
#[test]
fn held_cursor_identity_accepts_every_form_the_creation_path_accepts() {
    let f = fx("selpriv-held-valid-forms");
    let mut s = bound(f.admin, A, true);
    let mut run =
        |sql: &str| -> bool { f.core.execute_sql_in_session(&ctx(A), &mut s, sql).is_ok() };
    assert!(run("CREATE SCHEMA s"));
    assert!(run("CREATE TABLE s.t (n BIGINT, embedding VECTOR(2))"));
    // (文, 根の名前, 作成が受理されるか)
    let cases: Vec<(&str, &str, bool)> = vec![
        ("CREATE VIEW w_cte AS WITH c AS (SELECT n FROM ca) SELECT n FROM c", "w_cte", false),
        ("CREATE MATERIALIZED VIEW m_cte AS WITH c AS (SELECT n FROM ca) SELECT n FROM c", "m_cte", false),
        ("CREATE VIEW w_shadow AS WITH cb AS (SELECT n FROM ca) SELECT n FROM cb", "w_shadow", false),
        ("CREATE VIEW w_der AS SELECT n FROM (SELECT n FROM ca) AS d", "w_der", false),
        ("CREATE VIEW w_ext AS SELECT EXTRACT(EPOCH FROM n) AS e FROM ca", "w_ext", true),
        ("CREATE VIEW w_sch AS SELECT n FROM s.t", "w_sch", false),
        ("CREATE MATERIALIZED VIEW m_sch AS SELECT n FROM s.t", "m_sch", false),
        ("CREATE VIEW w_dist AS SELECT n FROM ca WHERE n IS DISTINCT FROM 1", "w_dist", true),
        ("CREATE MATERIALIZED VIEW m_dist AS SELECT n FROM ca WHERE n IS DISTINCT FROM 1", "m_dist", true),
        ("CREATE VIEW w_join AS SELECT ca.n FROM ca JOIN cb ON ca.n = cb.n LIMIT 100", "w_join", true),
        ("CREATE MATERIALIZED VIEW m_join AS SELECT ca.n FROM ca JOIN cb ON ca.n = cb.n LIMIT 100", "m_join", true),
        ("CREATE MATERIALIZED VIEW m_base AS SELECT n FROM ca", "m_base", true),
        ("CREATE MATERIALIZED VIEW m_on_m AS SELECT n FROM m_base", "m_on_m", true),
        ("CREATE MATERIALIZED VIEW m_on_w AS SELECT n FROM w_dist", "m_on_w", true),
        ("CREATE MATERIALIZED VIEW m_on_wj AS SELECT n FROM w_join", "m_on_wj", true),
        ("CREATE VIEW w_on_wj AS SELECT n FROM w_join", "w_on_wj", true),
        ("CREATE VIEW w_al (x) AS SELECT n FROM ca", "w_al", true),
        ("CREATE MATERIALIZED VIEW m_al (x) AS SELECT n FROM ca", "m_al", true),
        ("CREATE VIEW w_two (x, y) AS SELECT n, embedding FROM ca", "w_two", true),
        ("CREATE MATERIALIZED VIEW m_two (x) AS SELECT n, embedding FROM ca", "m_two", true),
        ("CREATE MATERIALIZED VIEW m_star AS SELECT * FROM ca", "m_star", true),
        ("CREATE VIEW w_chk AS SELECT n FROM ca WHERE n = 1 WITH CHECK OPTION", "w_chk", true),
        ("CREATE OR REPLACE VIEW w_chk AS SELECT n FROM ca WHERE n = 2 WITH LOCAL CHECK OPTION", "w_chk", true),
    ];
    let mut checked = 0usize;
    for (sql, name, expect_created) in &cases {
        let created = run(sql);
        assert_eq!(created, *expect_created, "creation outcome changed: {sql}");
        if !created {
            continue;
        }
        let keys = internal_keys_named(&f, name);
        assert!(!keys.is_empty(), "{sql}: no stored relation");
        for key in keys {
            use redb::ReadableDatabase;
            let rt = f.core.storage_for_test().db().begin_read().expect("read");
            let r = crate::catalog::privilege::held_cursor_definition_identity_in_txn(
                &rt,
                std::slice::from_ref(&key),
            );
            assert!(r.is_ok(), "{sql}: {r:?}");
            if matches!(*name, "m_on_wj" | "w_on_wj") {
                // JOIN ビューの上の定義は、JOIN ビューと両方の基底表まで閉包が届く。
                let ids = r.expect("closure");
                for n in ["w_join", "ca", "cb"] {
                    assert!(
                        ids.iter().any(|(k, _)| k == n),
                        "{sql}: {n} missing: {ids:?}"
                    );
                }
            }
            checked += 1;
        }
    }
    // search_path による未修飾の解決（保存本文が内部キーになりうる）。
    assert!(run("SET search_path = s"));
    for (sql, name) in [
        ("CREATE VIEW w_sp AS SELECT n FROM t", "w_sp"),
        ("CREATE MATERIALIZED VIEW m_sp AS SELECT n FROM t", "m_sp"),
    ] {
        assert!(run(sql), "{sql}");
        let keys = internal_keys_named(&f, name);
        assert_eq!(keys.len(), 1, "{sql}: stored keys {keys:?}");
        let rt = {
            use redb::ReadableDatabase;
            f.core.storage_for_test().db().begin_read().expect("read")
        };
        let ids = crate::catalog::privilege::held_cursor_definition_identity_in_txn(&rt, &keys)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        // 閉包に SCHEMA 配下の表 `s.t` の内部キー（`#<id>.t`）が含まれる（解決結果が保存本文に現れる）。
        assert!(
            ids.iter().any(|(k, id)| k.starts_with('#')
                && k.ends_with(".t")
                && matches!(
                    id,
                    crate::catalog::privilege::RelationIdentity::TableSchema(_)
                )),
            "{sql}: closure lacks s.t: {ids:?}"
        );
        checked += 1;
    }
    assert!(checked >= 8, "checked too few relations: {checked}");
}

/// SQL の DDL で定義を変えた後（基底表の `ADD COLUMN`・`RENAME COLUMN`・`CREATE OR REPLACE VIEW` で列を末尾に
/// 追加・引用識別子の別名）も、作成時に受理された定義は `WITH HOLD` カーソルの指紋（Issue #3574）で誤って
/// `CorruptSchema` にならない（誤拒否の確認）。
#[test]
fn held_cursor_identity_stays_valid_after_ddl_that_reshapes_definitions() {
    let f = fx("selpriv-held-after-ddl");
    let mut s = bound(f.admin, A, true);
    let mut run = |sql: &str| -> bool {
        let r = f.core.execute_sql_in_session(&ctx(A), &mut s, sql);
        r.is_ok()
    };
    let setup = [
        "CREATE VIEW v_star AS SELECT * FROM ca",
        "CREATE MATERIALIZED VIEW m_star AS SELECT * FROM ca",
        "CREATE VIEW v_ren AS SELECT n FROM cb",
        "CREATE VIEW v_q (\"Mixed\") AS SELECT n FROM cc",
        "CREATE MATERIALIZED VIEW m_q (\"Mixed\") AS SELECT n FROM cc",
        "CREATE VIEW v_rep AS SELECT n FROM ca",
    ];
    for sql in setup {
        assert!(run(sql), "{sql}");
    }
    let ddl = [
        "ALTER TABLE ca ADD COLUMN extra TEXT",
        "ALTER TABLE cb RENAME COLUMN n TO n2",
        "CREATE OR REPLACE VIEW v_rep AS SELECT n, embedding FROM ca",
    ];
    for sql in ddl {
        assert!(run(sql), "{sql}");
    }
    for root in ["v_star", "m_star", "v_ren", "v_q", "m_q", "v_rep"] {
        let keys = internal_keys_named(&f, root);
        assert_eq!(keys.len(), 1, "{root}: stored keys {keys:?}");
        for key in keys {
            use redb::ReadableDatabase;
            let rt = f.core.storage_for_test().db().begin_read().expect("read");
            let r = crate::catalog::privilege::held_cursor_definition_identity_in_txn(
                &rt,
                std::slice::from_ref(&key),
            );
            assert!(r.is_ok(), "{root}: {r:?}");
        }
    }
}

/// 実表 `lateral`（LATERAL の導入語と同じ綴り）を読む単純形のビューでも、指紋が取れて表まで届く。
#[test]
fn held_cursor_identity_handles_a_table_named_lateral() {
    let f = fx("selpriv-held-lateral-name");
    f.admin_run("CREATE TABLE \"lateral\" (n BIGINT, embedding VECTOR(2))");
    f.admin_run("CREATE VIEW w_l AS SELECT n FROM \"lateral\"");
    let keys = internal_keys_named(&f, "w_l");
    assert_eq!(keys.len(), 1, "{keys:?}");
    let rt = {
        use redb::ReadableDatabase;
        f.core.storage_for_test().db().begin_read().expect("read")
    };
    let ids = crate::catalog::privilege::held_cursor_definition_identity_in_txn(&rt, &keys)
        .expect("closure");
    assert!(
        ids.iter().any(|(k, i)| k == "lateral"
            && matches!(
                i,
                crate::catalog::privilege::RelationIdentity::TableSchema(_)
            )),
        "{ids:?}"
    );
}

/// 共有の字句走査（作成・依存記録の経路）は導入語としての `LATERAL` を除外する。`lateral` という表が無くても、
/// `FROM t, LATERAL unnest(t.arr)`・`LATERAL generate_series`・相関の `LATERAL` 派生表のビューは作成でき、
/// 無関係な表 `lateral` を後から作って `DROP` しても依存（`2BP01`）にならない（作成・依存記録は変えない）。
#[test]
fn lateral_views_do_not_depend_on_an_unrelated_table_named_lateral() {
    use crate::catalog::{ArrayElemType, ArrayType};
    let f = fx("selpriv-lateral-no-dep");
    f.core
        .storage_for_test()
        .create_table(&TableSchema::new(
            "da",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(2), false),
                ColumnDef::new(
                    "arr",
                    ColumnType::Array(ArrayType::new(ArrayElemType::Integer, 16).expect("array")),
                    true,
                ),
            ],
        ))
        .expect("array table");
    let mut s = bound(f.admin, A, true);
    let mut run = |sql: &str| code(f.core.execute_sql_in_session(&ctx(A), &mut s, sql));
    for sql in [
        "CREATE VIEW w_un AS SELECT d.id AS did, u.v AS v FROM da d, LATERAL unnest(d.arr) AS u(v) LIMIT 100",
        "CREATE VIEW w_dt AS SELECT d.id AS did, t.n AS tn FROM ca d, LATERAL (SELECT n FROM cb x WHERE x.n = d.n ORDER BY n LIMIT 2) t LIMIT 100",
    ] {
        assert_eq!(run(sql), "ok", "{sql}");
    }
    // 作成できるかどうかが、未対応の形（`0A000` など）であっても `lateral` の有無で変わらないことの確認用に、
    // 先に表なしで試し、表を作った後に同じ文を試して同じ結果になることを固定する。
    let gs = "CREATE VIEW w_gs AS SELECT d.id AS did, u.v AS v FROM ca d, LATERAL generate_series(1, d.n) AS u(v) LIMIT 100";
    let before = run(gs);
    assert_eq!(
        run("CREATE TABLE \"lateral\" (n BIGINT, embedding VECTOR(2))"),
        "ok"
    );
    assert_eq!(run("DROP TABLE \"lateral\""), "ok");
    assert_eq!(
        run("CREATE TABLE \"lateral\" (n BIGINT, embedding VECTOR(2))"),
        "ok"
    );
    let after = run("CREATE VIEW w_gs2 AS SELECT d.id AS did, u.v AS v FROM ca d, LATERAL generate_series(1, d.n) AS u(v) LIMIT 100");
    assert_eq!(
        before, after,
        "creation outcome must not depend on a table named lateral"
    );
}

/// 閉包を `root` の内部キーで取る（`root` は 1 件に決まるビュー・matview の名前）。
fn held_closure(
    f: &Fx,
    root: &str,
) -> crate::catalog::Result<Vec<(String, crate::catalog::privilege::RelationIdentity)>> {
    use redb::ReadableDatabase;
    let keys = internal_keys_named(f, root);
    assert_eq!(keys.len(), 1, "{root}: {keys:?}");
    let rt = f.core.storage_for_test().db().begin_read().expect("read");
    crate::catalog::privilege::held_cursor_definition_identity_in_txn(&rt, &keys)
}

fn array_table_da(f: &Fx) {
    use crate::catalog::{ArrayElemType, ArrayType};
    f.core
        .storage_for_test()
        .create_table(&TableSchema::new(
            "da",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(2), false),
                ColumnDef::new(
                    "arr",
                    ColumnType::Array(ArrayType::new(ArrayElemType::Integer, 16).expect("array")),
                    true,
                ),
            ],
        ))
        .expect("array table");
}

/// 相関 LATERAL・`unnest` を含むビューは、`WITH HOLD` カーソルの定義の指紋の閉包が内側・左側の表まで届き、
/// その定義の変更（`ALTER TABLE`）で指紋が変わる。ビューを根にしても、matview の下でも同じ。
/// 閉包はカタログ（表定義・列の一覧）を読まない（`held_cursor_definition_identity_in_txn` はルックアップを受け取らない）。
#[test]
fn held_cursor_identity_follows_lateral_views_to_inner_and_left_tables() {
    let f = fx("selpriv-held-lateral");
    array_table_da(&f);
    f.admin_run("CREATE VIEW v_corr AS SELECT d.id AS did, t.n AS tn FROM ca d, LATERAL (SELECT n FROM cb x WHERE x.n = d.n ORDER BY n LIMIT 2) t LIMIT 100");
    f.admin_run("CREATE VIEW v_unnest AS SELECT d.id AS did, u.x AS ux FROM da d, LATERAL unnest(d.arr) AS u(x) LIMIT 100");
    f.admin_run("CREATE VIEW v_series AS SELECT d.id AS did, u.x AS ux FROM da d, LATERAL generate_series(1, array_upper(d.arr, 1)) AS u(x) LIMIT 100");
    f.admin_run("CREATE MATERIALIZED VIEW m_corr AS SELECT * FROM v_corr");
    f.admin_run("CREATE VIEW v_over AS SELECT did FROM v_corr");
    for (root, tables) in [
        ("v_corr", vec!["ca", "cb"]),
        ("v_unnest", vec!["da"]),
        ("v_series", vec!["da"]),
        ("m_corr", vec!["ca", "cb"]),
    ] {
        let ids = held_closure(&f, root).unwrap_or_else(|e| panic!("{root}: {e:?}"));
        for t in &tables {
            assert!(
                ids.iter().any(|(k, _)| k == t),
                "{root}: {t} missing {ids:?}"
            );
        }
    }
    let alter =
        |table: &str, col: &str| f.admin_run(&format!("ALTER TABLE {table} ADD COLUMN {col} TEXT"));
    for (root, table) in [
        ("v_corr", "cb"),
        ("v_corr", "ca"),
        ("m_corr", "cb"),
        ("v_unnest", "da"),
        ("v_series", "da"),
    ] {
        let before = held_closure(&f, root).expect("before");
        alter(table, &format!("zz_{root}"));
        let after = held_closure(&f, root).expect("after");
        assert_ne!(
            before, after,
            "{root}: {table} definition change must change the closure"
        );
    }
    // ビューの下にあるビュー（matview を介さない）でも同じ。
    let ids = held_closure(&f, "v_over");
    assert!(ids.is_ok(), "{ids:?}");
}

/// 閉包が列挙する依存先は、作成時の実カタログでの再検証（`Resolved`）が返す relation の集合と一致する（取りこぼしを
/// 作らない）。作成が受理された LATERAL 本文だけを比べる。
#[test]
fn held_cursor_lateral_dependencies_match_the_creation_path() {
    let f = fx("selpriv-held-lateral-diff");
    array_table_da(&f);
    for sql in [
        "CREATE TABLE ea (k BIGINT, arr BIGINT[])",
        "CREATE TABLE eb (m BIGINT, j BIGINT)",
        "CREATE TABLE \"lateral\" (n BIGINT)",
        "CREATE TABLE \"group\" (n BIGINT)",
        "CREATE TABLE \"join\" (n BIGINT)",
    ] {
        f.admin_run(sql);
    }
    let inner = "(SELECT n FROM cb x WHERE x.n = d.n ORDER BY n LIMIT 2)";
    let bodies: Vec<String> = vec![
        format!("SELECT d.id AS did, t.n AS tn FROM ca d, LATERAL {inner} t LIMIT 100"),
        format!("SELECT d.id AS did, t.n AS tn FROM ca d LEFT JOIN LATERAL {inner} t ON true LIMIT 100"),
        format!("SELECT d.id AS did, t.n AS tn FROM ca d CROSS JOIN LATERAL {inner} t LIMIT 100"),
        format!("SELECT d.id AS did, t.n AS tn FROM ca d JOIN LATERAL {inner} t ON t.n = d.n LIMIT 100"),
        format!("SELECT d.id AS did, t.n AS tn FROM (SELECT n FROM ca) d, LATERAL {inner} t LIMIT 100"),
        "SELECT e.k AS ek, t.m AS tm FROM ea e, LATERAL (SELECT m FROM eb WHERE j = e.k ORDER BY m LIMIT 2) t LIMIT 100".to_string(),
        "SELECT d.id AS did, u.x AS ux FROM da d, LATERAL unnest(d.arr) AS u(x) LIMIT 100".to_string(),
        "SELECT d.id AS did, u.x AS ux FROM da d, LATERAL unnest(arr) AS u(x) LIMIT 100".to_string(),
        "SELECT d.id AS did, u.x AS ux, u.o AS uo FROM da d, LATERAL unnest(d.arr) WITH ORDINALITY AS u(x, o) LIMIT 100".to_string(),
        "SELECT e.id AS eid, u.x AS ux FROM ea e LEFT JOIN LATERAL unnest(e.arr) AS u(x) ON true LIMIT 100".to_string(),
        "SELECT d.id AS did, t.n AS tn FROM \"lateral\" d, LATERAL (SELECT n FROM \"group\" x WHERE x.n = d.n ORDER BY n LIMIT 2) t LIMIT 100".to_string(),
        "SELECT d.id AS did, t.n AS tn FROM \"group\" d JOIN LATERAL (SELECT n FROM \"join\" x WHERE x.n = d.n ORDER BY n LIMIT 2) t ON true LIMIT 100".to_string(),
        "SELECT d.id AS did, lateral.n AS tn FROM ca d, LATERAL (SELECT n FROM cb x WHERE x.n = d.n ORDER BY n LIMIT 2) lateral LIMIT 100".to_string(),
        "SELECT d.id AS did, t.n AS tn FROM ca d, LATERAL (SELECT n FROM cb x WHERE x.n = d.n AND x.n > 0 ORDER BY n LIMIT 2) t WHERE d.n > 0 LIMIT 100".to_string(),
        "SELECT d.id AS did, t.n AS tn FROM ca d, LATERAL (SELECT n FROM cb ORDER BY n LIMIT 2) t LIMIT 100".to_string(),
        "SELECT d.id AS did, t.n AS tn FROM ca d, LATERAL (SELECT n FROM cc WHERE n IN (SELECT n FROM cb) ORDER BY n LIMIT 2) t LIMIT 100".to_string(),
    ];
    let mut accepted = 0usize;
    for (i, body) in bodies.iter().enumerate() {
        let name = format!("w_diff{i}");
        let mut s = bound(f.admin, A, true);
        let created = f.core.execute_sql_in_session(
            &ctx(A),
            &mut s,
            &format!("CREATE VIEW {name} AS {body}"),
        );
        if created.is_err() {
            continue;
        }
        accepted += 1;
        let keys = internal_keys_named(&f, &name);
        assert_eq!(keys.len(), 1, "{body}");
        let def = crate::sql::allowlist::TableLookup::view_definition(
            f.core.storage_for_test(),
            keys.first().expect("key"),
        )
        .expect("lookup")
        .expect("view def");
        let tokens = crate::sql::lexer::tokenize_stored_view_body(&def.body_sql).expect("tokenize");
        let resolved = match crate::sql::allowlist::classify_view_body(
            &tokens,
            f.core.storage_for_test(),
            crate::sql::allowlist::ViewBodyCheck::Resolved,
        )
        .expect("resolved")
        {
            crate::sql::allowlist::ViewBodyKind::Buffered { mut relations, .. } => {
                relations.sort();
                relations.dedup();
                relations
            }
            _ => panic!("{body}: unexpected kind"),
        };
        let listed = match crate::sql::allowlist::stored_view_body_relations(&tokens)
            .unwrap_or_else(|e| panic!("{body}: {e:?}"))
        {
            crate::sql::allowlist::StoredBodyRelations::Listed(v) => v,
            other => panic!("{body}: {other:?}"),
        };
        assert_eq!(listed, resolved, "{body}");
    }
    assert!(
        accepted >= 12,
        "too few accepted creation forms: {accepted}"
    );
}

/// 作成後の `ADD COLUMN` で、内側の表または別の左側の表に外側参照と同名の列が増えても、閉包・宣言は誤って拒否されない
/// （閉包は列を引かない）。表の定義の変更なので指紋は変わる。
#[test]
fn held_cursor_identity_ignores_columns_added_after_lateral_view_creation() {
    let f = fx("selpriv-held-lateral-addcol");
    for sql in [
        "CREATE TABLE ea (k BIGINT)",
        "CREATE TABLE eb (m BIGINT, j BIGINT)",
    ] {
        f.admin_run(sql);
    }
    f.admin_run("CREATE VIEW v_un AS SELECT e.k AS ek, t.m AS tm FROM ea e, LATERAL (SELECT m FROM eb WHERE j = e.k ORDER BY m LIMIT 2) t LIMIT 100");
    f.admin_run("CREATE MATERIALIZED VIEW m_un AS SELECT * FROM v_un");
    let before_v = held_closure(&f, "v_un").expect("before view");
    let before_m = held_closure(&f, "m_un").expect("before matview");
    // 外側参照 `k` と同名の列を内側の表へ足す（参照時の再束縛は曖昧になりうるが、閉包は列を引かない）。
    f.admin_run("ALTER TABLE eb ADD COLUMN k BIGINT");
    let after_v = held_closure(&f, "v_un").expect("after view");
    let after_m = held_closure(&f, "m_un").expect("after matview");
    assert_ne!(before_v, after_v);
    assert_ne!(before_m, after_m);
    f.admin_run("ALTER TABLE ea ADD COLUMN j BIGINT");
    assert!(held_closure(&f, "v_un").is_ok());
    assert!(held_closure(&f, "m_un").is_ok());
}

/// LATERAL を含まない本文は、予約語名・`lateral` 名の表を読んでも、指紋が取れて表まで届き、その表の変更で変わる
/// （無関係な同名表の作成・変更では変わらない）。LATERAL の保留の本文だけが固定のエラーで拒否される（上のテスト）。
#[test]
fn held_cursor_identity_handles_keyword_named_tables_outside_lateral_bodies() {
    let f = fx("selpriv-held-keyword-tables");
    let names = ["group", "lateral", "distinct", "union", "join"];
    for t in names {
        f.admin_run(&format!(
            "CREATE TABLE \"{t}\" (n BIGINT, embedding VECTOR(2))"
        ));
        f.admin_run(&format!("CREATE VIEW v_{t} AS SELECT n FROM \"{t}\""));
        f.admin_run(&format!(
            "CREATE MATERIALIZED VIEW m_{t} AS SELECT n FROM v_{t}"
        ));
    }
    let closure = |root: &str| {
        use redb::ReadableDatabase;
        let keys = internal_keys_named(&f, root);
        assert_eq!(keys.len(), 1, "{root}: {keys:?}");
        let rt = f.core.storage_for_test().db().begin_read().expect("read");
        crate::catalog::privilege::held_cursor_definition_identity_in_txn(&rt, &keys)
            .unwrap_or_else(|e| panic!("{root}: {e:?}"))
    };
    for t in names {
        for root in [format!("v_{t}"), format!("m_{t}")] {
            let before = closure(&root);
            assert!(before.iter().any(|(k, _)| k == t), "{root}: {before:?}");
            f.admin_run("CREATE TABLE zzz_unrelated (n BIGINT, embedding VECTOR(2))");
            f.admin_run("DROP TABLE zzz_unrelated");
            assert_eq!(before.len(), closure(&root).len(), "{root}");
            f.admin_run(&format!("ALTER TABLE \"{t}\" ADD COLUMN extra_{root} TEXT"));
            assert_ne!(before, closure(&root), "{root}");
        }
    }
}

/// 集計項目の `FILTER (WHERE ...)` 内の副問い合わせだけが読む表も、`WITH HOLD` カーソルの定義の指紋の依存先に入り、その表の
/// 変更で指紋が変わる（ビュー直接。FILTER つきの集計ビューの上の matview は作成時に拒否される `42601`。直接書いた保存済みの
/// matview 本文は privilege のテストで固定）。実行時（`resolve_aggregate_item_filters`）は FILTER 内の表を読むが、
/// 作成・依存記録が使う構造検証の relations にも同じ表が入る（Issue #3645。不在の表は作成時に `42P01`）。
#[test]
fn held_cursor_identity_follows_tables_read_only_inside_an_aggregate_filter() {
    let f = fx("selpriv-held-agg-filter");
    f.admin_run("CREATE TABLE cz (n BIGINT, embedding VECTOR(2))");
    f.admin_run("CREATE TABLE cy (n BIGINT, embedding VECTOR(2))");
    f.admin_run("CREATE VIEW v_ex AS SELECT count(*) FILTER (WHERE EXISTS (SELECT 1 FROM cz WHERE cz.n = ca.n)) AS c FROM ca");
    f.admin_run(
        "CREATE VIEW v_in AS SELECT count(*) FILTER (WHERE n IN (SELECT n FROM cz)) AS c FROM ca",
    );
    f.admin_run("CREATE VIEW v_grp AS SELECT n, count(*) FILTER (WHERE n IN (SELECT n FROM cy)) AS c FROM ca GROUP BY n");
    let closure = |root: &str| {
        use redb::ReadableDatabase;
        let keys = internal_keys_named(&f, root);
        assert_eq!(keys.len(), 1, "{root}: {keys:?}");
        let rt = f.core.storage_for_test().db().begin_read().expect("read");
        crate::catalog::privilege::held_cursor_definition_identity_in_txn(&rt, &keys)
            .unwrap_or_else(|e| panic!("{root}: {e:?}"))
    };
    for (root, table) in [("v_ex", "cz"), ("v_in", "cz"), ("v_grp", "cy")] {
        let before = closure(root);
        assert!(before.iter().any(|(k, _)| k == table), "{root}: {before:?}");
        f.admin_run(&format!("ALTER TABLE {table} ADD COLUMN extra_{root} TEXT"));
        assert_ne!(before, closure(root), "{root}: {table} must be tracked");
    }
}

/// 意味を変えない書き直しの経路（権限の付与・剥奪・所有者・RLS・索引・実体の `REFRESH`〔`WITH NO DATA` を含む〕）では、
/// 定義の指紋は変わらない。権限・所有者・RLS と、別のカタログだけを更新する索引操作（`CREATE INDEX`・条件つき `CREATE UNIQUE INDEX`・matview の索引）は定義の格納バイト列と別の表にあり、`REFRESH` は `populated`
/// だけを差し替えるため（`COMMENT`・`ANALYZE`・`VACUUM` はこの文法に無い）。
#[test]
fn held_cursor_identity_ignores_rewrites_that_keep_the_definition() {
    let f = fx("selpriv-held-rewrites");
    f.admin_run("CREATE VIEW v_in AS SELECT n FROM ca");
    f.admin_run("CREATE MATERIALIZED VIEW mv_in AS SELECT n FROM v_in");
    f.admin_run("CREATE MATERIALIZED VIEW mv_out AS SELECT n FROM mv_in");
    let before = held_identity(&f, "mv_out");
    for sql in [
        "GRANT SELECT ON mv_out TO alice",
        "REVOKE SELECT ON mv_out FROM alice",
        "GRANT SELECT ON ca TO alice",
        "REVOKE SELECT ON ca FROM alice",
        "GRANT SELECT ON v_in TO alice",
        "GRANT SELECT ON mv_in TO alice",
        "REFRESH MATERIALIZED VIEW mv_in",
        "REFRESH MATERIALIZED VIEW mv_in WITH NO DATA",
        "REFRESH MATERIALIZED VIEW mv_in",
        "REFRESH MATERIALIZED VIEW mv_out",
        "CREATE INDEX ix_ca ON ca (n)",
        "CREATE INDEX ix_part ON ca (n) WHERE n > 1",
        "CREATE UNIQUE INDEX ux_part ON ca (n) WHERE n > 5",
        "CREATE INDEX ix_mv ON mv_in (n)",
        "CREATE UNIQUE INDEX ux_mv ON mv_in (n)",
        "ALTER TABLE ca OWNER TO alice",
        "ALTER MATERIALIZED VIEW mv_in OWNER TO alice",
        "ALTER VIEW v_in OWNER TO alice",
        "ALTER TABLE ca ENABLE ROW LEVEL SECURITY",
    ] {
        f.admin_run(sql);
        assert_eq!(before, held_identity(&f, "mv_out"), "changed after: {sql}");
    }
}

/// 条件の無い `CREATE UNIQUE INDEX` は表の定義（`CATALOG_TABLE`）を更新して版を進めるため、指紋が変わる
/// （意図どおり。表の定義の変更として失効にする）。条件つき・非 UNIQUE の索引は変えない
/// （`held_cursor_identity_ignores_rewrites_that_keep_the_definition`）。
#[test]
fn held_cursor_identity_follows_an_unconditional_unique_index() {
    let f = fx("selpriv-held-unique-index");
    f.admin_run("CREATE VIEW v_in AS SELECT n FROM ca");
    let before = held_identity(&f, "v_in");
    f.admin_run("CREATE UNIQUE INDEX ux_ca ON ca (n)");
    assert_ne!(before, held_identity(&f, "v_in"));
}

/// 集計項目の `FILTER` 内の副問い合わせは作成時に検証されないため、作成できても実行時（`execute_inner_query`）が
/// `42601` で失敗する形がある。`WITH HOLD` カーソルの定義の指紋は、実行側と共有する純粋な判定
/// （`sql::subquery::inner_statement_shape_accepted`。用途ごとに単一表の走査と、スカラー用途の集計だけを受理）が
/// 受理した形だけを依存先（内側の表・ビュー）まで列挙し、受理しない形は内部エラー（`CorruptSchema`）
/// にせず固定のエラー（`0A000`）で拒否する。形で決まる形では「実行時の SELECT が成功する ⇔ 指紋を作れる」が成り立つ。
/// 内側の表の実在・相関参照・列の束縛と式の型・`SELECT *` の列数はカタログ依存で純粋な判定に含まれないため、その形
/// （相関 `EXISTS`・`SELECT *`・式の型の不一致。表の第 3 項が `true`）は SELECT が失敗しても指紋は作れる（依存先を多めに集めるだけで漏れにならない。SELECT のときは実行時のエラー
/// 〔相関 `EXISTS` は `42601`〕になる）。
// intentional: docs/design/sql-cursor-with-hold.md
#[test]
fn held_cursor_identity_handles_every_aggregate_filter_subquery_the_creation_path_accepts() {
    use redb::ReadableDatabase;
    let f = fx("selpriv-held-filter-forms");
    f.admin_run("CREATE TABLE cz (n BIGINT, m BIGINT, embedding VECTOR(2))");
    f.admin_run("CREATE TABLE cy (n BIGINT, embedding VECTOR(2))");
    f.admin_run("CREATE VIEW v_in AS SELECT n FROM ca");
    // (述語, 閉包に含まれるべき表。`None` は固定のエラーで拒否される形, カタログ依存で SELECT と食い違いうる形か)
    let forms: &[(&str, Option<&[&str]>, bool)] = &[
        ("n IN (SELECT n FROM cz)", Some(&["cz"]), false),
        (
            "EXISTS (SELECT 1 FROM cz WHERE cz.n = ca.n)",
            Some(&["cz"]),
            true,
        ),
        (
            "n IN (SELECT n FROM cz WHERE n IN (SELECT n FROM cy))",
            Some(&["cz", "cy"]),
            false,
        ),
        ("n = (SELECT count(*) FROM cz)", Some(&["cz"]), false),
        ("n = (SELECT n FROM cz LIMIT 1)", Some(&["cz"]), false),
        ("n = ANY (SELECT n FROM cz)", Some(&["cz"]), false),
        (
            "n IN (SELECT n FROM cz ORDER BY n LIMIT 3)",
            Some(&["cz"]),
            false,
        ),
        ("n IN (SELECT n FROM v_in)", Some(&["v_in"]), false),
        ("n IN (SELECT count(*) FROM cz)", None, false),
        (
            "EXISTS (SELECT 1 FROM cz JOIN cy ON cz.n = cy.n)",
            None,
            false,
        ),
        (
            "n IN (SELECT cz.n FROM cz JOIN cy ON cz.n = cy.n)",
            None,
            false,
        ),
        ("n IN (SELECT n FROM (SELECT n FROM cz) d)", None, false),
        ("n IN (SELECT 1)", None, false),
        ("n IN (SELECT n FROM cz GROUP BY n)", None, false),
        // 共有の純粋な判定が拒否する形（検査ごとに 1 形。投影列数・集計項目数・`LIMIT 0`・DISTINCT・HAVING）。
        ("n IN (SELECT n, m FROM cz)", None, false),
        ("n = ANY (SELECT n, m FROM cz)", None, false),
        ("n = (SELECT n, m FROM cz LIMIT 1)", None, false),
        ("n = (SELECT count(*), sum(n) FROM cz)", None, false),
        ("n IN (SELECT n FROM cz LIMIT 0)", None, false),
        ("EXISTS (SELECT n FROM cz LIMIT 0)", None, false),
        ("n = (SELECT n FROM cz LIMIT 0)", None, false),
        ("n IN (SELECT DISTINCT n FROM cz)", None, false),
        (
            "n = (SELECT count(*) FROM cz HAVING count(*) > 0)",
            None,
            false,
        ),
        // 受理される形（`EXISTS` は投影列数を見ない。スカラーの GROUP BY つき集計・LIMIT／OFFSET つき走査）。
        ("EXISTS (SELECT n, m FROM cz)", Some(&["cz"]), false),
        (
            "n = (SELECT count(*) FROM cz GROUP BY n)",
            Some(&["cz"]),
            false,
        ),
        (
            "n IN (SELECT n FROM cz LIMIT 5 OFFSET 1)",
            Some(&["cz"]),
            false,
        ),
        // カタログ依存の検査（`SELECT *` の列数・式の型）は指紋では判定せず、SELECT だけが失敗する。
        ("n IN (SELECT * FROM cz)", Some(&["cz"]), true),
        ("n IN (SELECT upper(n) FROM cz)", Some(&["cz"]), true),
    ];
    for (i, (pred, expect, catalog_dependent)) in forms.iter().enumerate() {
        let name = format!("vf{i}");
        f.admin_run(&format!(
            "CREATE VIEW {name} AS SELECT count(*) FILTER (WHERE {pred}) AS c FROM ca"
        ));
        let select_ok = {
            let mut s = bound(f.admin, A, true);
            f.core
                .execute_sql_in_session(&ctx(A), &mut s, &format!("SELECT c FROM {name}"))
                .is_ok()
        };
        let keys = internal_keys_named(&f, &name);
        assert_eq!(keys.len(), 1, "{pred}: {keys:?}");
        let rt = f.core.storage_for_test().db().begin_read().expect("read");
        let r = crate::catalog::privilege::held_cursor_definition_identity_in_txn(&rt, &keys);
        if !catalog_dependent {
            assert_eq!(select_ok, r.is_ok(), "{pred}: select_ok={select_ok} {r:?}");
        }
        match expect {
            Some(tables) => {
                let got = r.unwrap_or_else(|e| panic!("{pred}: {e:?}"));
                for t in *tables {
                    assert!(got.iter().any(|(k, _)| k == t), "{pred}: {t} missing");
                }
            }
            None => {
                assert!(
                    matches!(&r, Err(crate::catalog::CatalogError::Invalid(m)) if m == crate::catalog::privilege::HELD_CURSOR_FILTER_DEFINITION_MESSAGE),
                    "{pred}: {r:?}"
                );
                let e = crate::catalog::table_lookup_error(r.expect_err("rejected"));
                assert_eq!(e.wire_code(), "0A000", "{pred}");
            }
        }
    }
}
