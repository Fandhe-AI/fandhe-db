//! SCHEMA 単位の GRANT／REVOKE と USAGE 検査の SQL 水準の単体テスト（SQL-40・RLS-12 のポインタ、Issue #2234）。
//!
//! `Storage::create_role` が crate 内限定のため、束縛ロールを要する経路（USAGE の拒否・付与・PUBLIC・
//! 取り消し・`search_path` での不可視・準備済み文の再検査・`ALL TABLES IN SCHEMA` の時点固定・他テナントの
//! 存在オラクル）をここで固定する。未束縛・所有者相当が従来どおり検査されないことも併せて確認する。

use super::EngineCore;
use crate::catalog::privilege::{PrivilegeObject, PRIV_SELECT, PRIV_USAGE};
use crate::catalog::role::{RoleAttributes, RoleDef};
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::mode::SessionState;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

fn new_core(tag: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(tag);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        guard,
    )
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn mk_role(core: &EngineCore, tenant: &str, name: &str) -> u64 {
    core.storage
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

/// 束縛ロールのセッション。`owner` なら DDL 権限ゲート通過済み（所有者相当）。
fn bound(id: u64, owner: bool) -> SessionState {
    let mut s = SessionState::default();
    s.bind_role_ids(id, id);
    if owner {
        s.allow_ddl();
    }
    s
}

fn ok(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) {
    core.execute_sql_in_session(&ctx(tenant), s, sql)
        .unwrap_or_else(|e| panic!("{sql}: {} {e}", e.wire_code()));
}

fn code(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) -> &'static str {
    match core.execute_sql_in_session(&ctx(tenant), s, sql) {
        Ok(o) => panic!("{sql} must fail, got {o:?}"),
        Err(e) => e.wire_code(),
    }
}

fn message(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) -> String {
    match core.execute_sql_in_session(&ctx(tenant), s, sql) {
        Ok(o) => panic!("{sql} must fail, got {o:?}"),
        Err(e) => e.to_string(),
    }
}

/// owner（所有者相当）が `s.t` を持つ SCHEMA を作り、非所有者 alice を返す。
fn fixture(tag: &str) -> (EngineCore, CleanupGuard, SessionState, SessionState) {
    let (core, g) = new_core(tag);
    let owner = mk_role(&core, "t1", "owner_r");
    let alice = mk_role(&core, "t1", "alice");
    let mut o = bound(owner, true);
    ok(&core, "t1", &mut o, "CREATE SCHEMA s");
    ok(
        &core,
        "t1",
        &mut o,
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, name TEXT)",
    );
    // 表単位の SELECT 権限は付与済みにして、USAGE 検査だけを分離して試す（Issue #1967 の読み取りゲート）。
    ok(&core, "t1", &mut o, "GRANT SELECT ON s.t TO alice");
    (core, g, o, bound(alice, false))
}

// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 拒否の根拠（Issue #3532）
#[test]
fn qualified_reference_requires_usage_for_bound_role() {
    let (core, _g, mut o, mut a) = fixture("sacl_usage");
    // USAGE 無し: 修飾名の参照は `42501`。
    assert_eq!(code(&core, "t1", &mut a, "SELECT id FROM s.t"), "42501");
    // 付与後は通る。
    ok(&core, "t1", &mut o, "GRANT USAGE ON SCHEMA s TO alice");
    ok(&core, "t1", &mut a, "SELECT id FROM s.t");
    // 取り消すと再び `42501`。
    ok(&core, "t1", &mut o, "REVOKE USAGE ON SCHEMA s FROM alice");
    assert_eq!(code(&core, "t1", &mut a, "SELECT id FROM s.t"), "42501");
    // CREATE だけでは USAGE にならない。
    ok(&core, "t1", &mut o, "GRANT CREATE ON SCHEMA s TO alice");
    assert_eq!(code(&core, "t1", &mut a, "SELECT id FROM s.t"), "42501");
}

#[test]
fn public_grant_and_all_expansion_cover_every_role() {
    let (core, _g, mut o, mut a) = fixture("sacl_public");
    ok(&core, "t1", &mut o, "GRANT ALL ON SCHEMA s TO PUBLIC");
    ok(&core, "t1", &mut a, "SELECT id FROM s.t");
    let id = core
        .storage
        .schema_id("t1", "s")
        .expect("id")
        .expect("some");
    let rows = core
        .storage
        .list_acl_for_object("t1", &PrivilegeObject::Schema(id))
        .expect("acl");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].grantee_id, 0);
    assert_eq!(
        rows[0].privileges,
        PRIV_USAGE | crate::catalog::privilege::PRIV_CREATE
    );
}

#[test]
fn unbound_and_owner_equivalent_sessions_are_not_checked() {
    let (core, _g, mut o, _a) = fixture("sacl_unbound");
    ok(&core, "t1", &mut o, "SELECT id FROM s.t");
    let mut unbound = SessionState::default();
    ok(&core, "t1", &mut unbound, "SELECT id FROM s.t");
}

// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 拒否の根拠（Issue #3532）
#[test]
fn other_tenant_schema_is_indistinguishable_from_missing() {
    let (core, _g, _o, _a) = fixture("sacl_tenant");
    let r2 = mk_role(&core, "t2", "carol");
    // t2 から見た t1 の `s` と、どこにも無い `nope` は、束縛・未束縛とも同じ `3F000`・同じ文言。
    for mut sess in [bound(r2, false), SessionState::default()] {
        let theirs = message(&core, "t2", &mut sess, "SELECT id FROM s.t");
        let missing = message(&core, "t2", &mut sess, "SELECT id FROM nope.t");
        assert_eq!(code(&core, "t2", &mut sess, "SELECT id FROM s.t"), "3F000");
        assert_eq!(
            theirs.replace(": s", ": X"),
            missing.replace(": nope", ": X")
        );
    }
    // GRANT ... ON SCHEMA も同じ（t2 のロールが t1 の SCHEMA 名を書いても不在と区別できない）。
    let mut o2 = bound(r2, true);
    let a = message(&core, "t2", &mut o2, "GRANT USAGE ON SCHEMA s TO carol");
    let b = message(&core, "t2", &mut o2, "GRANT USAGE ON SCHEMA nope TO carol");
    assert_eq!(
        code(&core, "t2", &mut o2, "GRANT USAGE ON SCHEMA s TO carol"),
        "3F000"
    );
    assert_eq!(a.replace(": s", ": X"), b.replace(": nope", ": X"));
}

#[test]
fn all_tables_in_schema_only_covers_existing_relations() {
    let (core, _g, mut o, _a) = fixture("sacl_all_tables");
    ok(
        &core,
        "t1",
        &mut o,
        "CREATE TABLE s.t2 (id BIGINT PRIMARY KEY)",
    );
    ok(&core, "t1", &mut o, "CREATE VIEW s.v AS SELECT id FROM s.t");
    ok(
        &core,
        "t1",
        &mut o,
        "GRANT SELECT ON ALL TABLES IN SCHEMA s TO alice",
    );
    // 付与後に作った表には効かない。
    ok(
        &core,
        "t1",
        &mut o,
        "CREATE TABLE s.t3 (id BIGINT PRIMARY KEY)",
    );
    let sid = core
        .storage
        .schema_id("t1", "s")
        .expect("id")
        .expect("some");
    let sel = |name: &str| {
        core.storage
            .list_acl_for_object("t1", &PrivilegeObject::Table(format!("#{sid}.{name}")))
            .expect("acl")
            .iter()
            .fold(0u16, |acc, e| acc | e.privileges)
    };
    assert_eq!(sel("t"), PRIV_SELECT);
    assert_eq!(sel("t2"), PRIV_SELECT);
    assert_eq!(sel("v"), PRIV_SELECT);
    assert_eq!(sel("t3"), 0);
    // REVOKE も実行時点の既存 relation に作用する。
    ok(
        &core,
        "t1",
        &mut o,
        "REVOKE SELECT ON ALL TABLES IN SCHEMA s FROM alice",
    );
    assert_eq!(sel("t"), 0);
}

// intentional: docs/design/schema-tenant-namespace.md, docs/design/role-privilege-model.md
// 根拠の節: 拒否の根拠（Issue #3532）・role-privilege-model.md §13 K2（組み込み SCHEMA の `0A000`）
#[test]
fn schema_grant_error_contracts() {
    let (core, _g, mut o, mut a) = fixture("sacl_errors");
    // 組み込み SCHEMA は構文段の `0A000`。
    for sql in [
        "GRANT USAGE ON SCHEMA public TO alice",
        "GRANT USAGE ON SCHEMA pg_catalog TO alice",
        "GRANT SELECT ON ALL TABLES IN SCHEMA public TO alice",
    ] {
        assert_eq!(code(&core, "t1", &mut o, sql), "0A000", "{sql}");
    }
    // SCHEMA に許されない権限は `0LP01`。不在の SCHEMA は `3F000`。
    assert_eq!(
        code(&core, "t1", &mut o, "GRANT SELECT ON SCHEMA s TO alice"),
        "0LP01"
    );
    assert_eq!(
        code(&core, "t1", &mut o, "GRANT USAGE ON SCHEMA nope TO alice"),
        "3F000"
    );
    // 付与者が SCHEMA に権限を持たなければ `42501`。
    assert_eq!(
        code(&core, "t1", &mut a, "GRANT USAGE ON SCHEMA s TO alice"),
        "42501"
    );
}

#[test]
fn search_path_skips_schema_without_usage() {
    let (core, _g, mut o, mut a) = fixture("sacl_path");
    ok(&core, "t1", &mut a, "SET search_path = s, public");
    let current = |core: &EngineCore, s: &mut SessionState| -> String {
        match core
            .execute_sql_in_session(&ctx("t1"), s, "SELECT current_schema()")
            .expect("select")
        {
            crate::sql::SqlOutcome::Query(r) => format!("{:?}", r.rows[0].cells[0]),
            other => panic!("{other:?}"),
        }
    };
    // USAGE が無ければ path 上で飛ばされ、`public` が current_schema になる。
    assert!(current(&core, &mut a).contains("public"));
    ok(&core, "t1", &mut o, "GRANT USAGE ON SCHEMA s TO alice");
    assert!(current(&core, &mut a).contains('s'));
    assert!(!current(&core, &mut a).contains("public"));
}

#[test]
fn dropping_schema_releases_roles_for_drop_role() {
    let (core, _g, mut o, _a) = fixture("sacl_drop");
    ok(&core, "t1", &mut o, "GRANT USAGE ON SCHEMA s TO alice");
    assert_eq!(code(&core, "t1", &mut o, "DROP ROLE alice"), "2BP01");
    ok(&core, "t1", &mut o, "DROP SCHEMA s CASCADE");
    ok(&core, "t1", &mut o, "DROP ROLE alice");
}

// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 拒否の根拠（Issue #3532）
#[test]
fn usage_denial_survives_residual_column_qualifier() {
    let (core, _g, mut o, mut a) = fixture("sacl_qual");
    // 列修飾（`t.id`）が残る文でも USAGE の拒否は `42601` に化けず `42501`。
    assert_eq!(code(&core, "t1", &mut a, "SELECT t.id FROM s.t"), "42501");
    ok(&core, "t1", &mut o, "GRANT USAGE ON SCHEMA s TO alice");
    ok(&core, "t1", &mut a, "SELECT t.id FROM s.t");
}

#[test]
fn prepared_without_params_is_rechecked_by_public_entry() {
    let (core, _g, mut o, mut a) = fixture("sacl_prep");
    ok(&core, "t1", &mut o, "GRANT USAGE ON SCHEMA s TO alice");
    assert!(a.bind_resolution_tenant("t1"));
    // `$n` 無しの文は wire 側で Parsed のまま保持される。Bind の入口（wire が呼ぶ公開メソッド）が
    // USAGE の取り消しを反映して `42501` にする。
    let prepared = core
        .parse_sql_prepared_with_declared_in_session(&a, "SELECT id FROM s.t", &[])
        .expect("parse");
    assert!(core.recheck_prepared_schema_usage(&a, &prepared).is_ok());
    ok(&core, "t1", &mut o, "REVOKE USAGE ON SCHEMA s FROM alice");
    let err = core
        .recheck_prepared_schema_usage(&a, &prepared)
        .expect_err("revoked");
    assert_eq!(err.wire_code(), "42501");
}

/// Parse した文を返す。`GRANT USAGE` の間に Parse し、返す前に `REVOKE USAGE` で取り消す（USAGE の無い主体の Parse は
/// 拒否されるため、後の段の判定はこの文で確かめる）。
fn parse_then_lose_usage(
    core: &EngineCore,
    owner: &mut SessionState,
    subject: &SessionState,
    sql: &str,
) -> crate::core::PreparedSql {
    ok(core, "t1", owner, "GRANT USAGE ON SCHEMA s TO alice");
    let prepared = core
        .parse_sql_prepared_with_declared_in_session(subject, sql, &[])
        .unwrap_or_else(|e| panic!("{sql}: {} {e}", e.wire_code()));
    ok(core, "t1", owner, "REVOKE USAGE ON SCHEMA s FROM alice");
    prepared
}

/// USAGE の無い束縛ロールには、Parse・Describe(S)（`describe_prepared_in_session`）・Bind の再検査のどの段でも
/// 列の名前・型を返さない（Issue #3532・#4532）。拒否はどの段も同じ `42501`・同じ文言。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 拒否の根拠（Issue #3532）
#[test]
fn prepared_describe_requires_usage_for_bound_role() {
    let (core, _g, mut o, mut a) = fixture("sacl_prep_describe");
    assert!(a.bind_resolution_tenant("t1"));
    let sqls = [
        "SELECT id, name FROM s.t",
        "SELECT id, name FROM s.t WHERE id = $1",
    ];
    for sql in sqls {
        let parse_err = core
            .parse_sql_prepared_with_declared_in_session(&a, sql, &[])
            .map(|_| ())
            .expect_err("parse without usage");
        assert_eq!(parse_err.wire_code(), "42501", "{sql}");
        let prepared = parse_then_lose_usage(&core, &mut o, &a, sql);
        let err = core
            .describe_prepared_in_session(&a, &prepared)
            .expect_err("describe without usage");
        assert_eq!(err.wire_code(), "42501", "{sql}");
        let bind_err = core
            .recheck_prepared_schema_usage(&a, &prepared)
            .expect_err("bind recheck without usage");
        assert_eq!(err.to_string(), bind_err.to_string(), "{sql}");
        assert_eq!(parse_err.to_string(), bind_err.to_string(), "{sql}");
    }
    ok(&core, "t1", &mut o, "GRANT USAGE ON SCHEMA s TO alice");
    for sql in sqls {
        let prepared = core
            .parse_sql_prepared_with_declared_in_session(&a, sql, &[])
            .expect("parse");
        let columns = core
            .describe_prepared_in_session(&a, &prepared)
            .unwrap_or_else(|e| panic!("{sql}: {} {e}", e.wire_code()))
            .expect("columns");
        assert_eq!(columns.len(), 2, "{sql}");
    }
}

#[test]
fn prepared_recheck_reports_dropped_schema_as_undefined_table() {
    let (core, _g, mut o, mut a) = fixture("sacl_prep_drop");
    ok(&core, "t1", &mut o, "GRANT USAGE ON SCHEMA s TO alice");
    assert!(a.bind_resolution_tenant("t1"));
    let prepared = core
        .parse_sql_prepared_with_declared_in_session(&a, "SELECT id FROM s.t", &[])
        .expect("parse");
    ok(&core, "t1", &mut o, "DROP SCHEMA s CASCADE");
    // ACL 行も消えるが、権限拒否（42501）ではなく不在（42P01）として扱う。
    let err = core
        .recheck_prepared_schema_usage(&a, &prepared)
        .expect_err("dropped");
    assert_eq!(err.wire_code(), "42P01");
}

/// 複数の SCHEMA を参照する文でも、再検査は参照先ごとに生存と USAGE を確かめる（SCHEMA 一覧は 1 回だけ引く。
/// Issue #3532）。後ろの SCHEMA だけの取り消し・削除も見落とさない。
#[test]
fn prepared_recheck_covers_every_referenced_schema() {
    let (core, _g, mut o, mut a) = fixture("sacl_prep_multi");
    ok(&core, "t1", &mut o, "CREATE SCHEMA s2");
    ok(
        &core,
        "t1",
        &mut o,
        "CREATE TABLE s2.t2 (id BIGINT PRIMARY KEY)",
    );
    ok(&core, "t1", &mut o, "GRANT SELECT ON s2.t2 TO alice");
    ok(&core, "t1", &mut o, "GRANT USAGE ON SCHEMA s TO alice");
    ok(&core, "t1", &mut o, "GRANT USAGE ON SCHEMA s2 TO alice");
    assert!(a.bind_resolution_tenant("t1"));
    let prepared = core
        .parse_sql_prepared_with_declared_in_session(
            &a,
            "SELECT id FROM s.t UNION ALL SELECT id FROM s2.t2",
            &[],
        )
        .expect("parse");
    assert!(core.recheck_prepared_schema_usage(&a, &prepared).is_ok());
    ok(&core, "t1", &mut o, "REVOKE USAGE ON SCHEMA s2 FROM alice");
    let err = core
        .recheck_prepared_schema_usage(&a, &prepared)
        .expect_err("revoked s2");
    assert_eq!(err.wire_code(), "42501");
    ok(&core, "t1", &mut o, "GRANT USAGE ON SCHEMA s2 TO alice");
    ok(&core, "t1", &mut o, "DROP SCHEMA s2 CASCADE");
    let err = core
        .recheck_prepared_schema_usage(&a, &prepared)
        .expect_err("dropped s2");
    assert_eq!(err.wire_code(), "42P01");
}

/// Bind・Describe(S) に渡す値（`$1` を持つ文だけ値を 1 つ渡す）。
fn bind_values(sql: &str) -> Vec<Option<Vec<u8>>> {
    if sql.contains("$1") {
        vec![Some(b"1".to_vec())]
    } else {
        Vec::new()
    }
}

/// writer 取得前の明示トランザクションでは、Describe(S)・Bind の USAGE と表の SELECT を、列の導出と同じ
/// `BEGIN` 時点のスナップショットで判定する（Issue #3561）。`BEGIN` の後に別の接続が SELECT を取り消してから
/// USAGE を付与して確定しても、両方の権限を持つ時点が無いため `42501` で拒否し、列メタデータも行も返さない
/// （USAGE を最新・SELECT を `BEGIN` 時点で見ると、どちらも通ってしまう）。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 拒否の根拠（Issue #3532）
#[test]
fn explicit_txn_prepared_checks_usage_and_select_at_begin_snapshot() {
    let (core, _g, mut o, mut a) = fixture("sacl_prep_txn_split");
    assert!(a.bind_resolution_tenant("t1"));
    let sqls = [
        "SELECT id, name FROM s.t",
        "SELECT id, name FROM s.t WHERE id = $1",
    ];
    // Parse は USAGE と表の SELECT を最新のカタログで見るため、両方がある間に行う。USAGE は `BEGIN` より前に取り消す。
    let prepared: Vec<_> = sqls
        .iter()
        .map(|sql| parse_then_lose_usage(&core, &mut o, &a, sql))
        .collect();
    let mut txn = core.new_session_transaction();
    core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "BEGIN")
        .expect("begin");
    ok(&core, "t1", &mut o, "REVOKE SELECT ON s.t FROM alice");
    ok(&core, "t1", &mut o, "GRANT USAGE ON SCHEMA s TO alice");
    for (sql, p) in sqls.iter().zip(&prepared) {
        let err = core
            .describe_prepared_in_txn(&a, &txn, p)
            .expect_err("describe must not return columns");
        assert_eq!(err.wire_code(), "42501", "{sql}: describe");
        let err = core
            .bind_prepared_in_txn(&a, &txn, p, &bind_values(sql))
            .expect_err("bind must not produce a portal");
        assert_eq!(err.wire_code(), "42501", "{sql}: bind");
    }
    core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "ROLLBACK")
        .expect("rollback");
    // 陰性対照: `BEGIN` 時点で USAGE と SELECT の両方があれば、同じ文は列を返し Bind も通る。
    ok(&core, "t1", &mut o, "GRANT SELECT ON s.t TO alice");
    core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "BEGIN")
        .expect("begin");
    for (sql, p) in sqls.iter().zip(&prepared) {
        let columns = core
            .describe_prepared_in_txn(&a, &txn, p)
            .unwrap_or_else(|e| panic!("{sql}: {} {e}", e.wire_code()))
            .expect("columns");
        assert_eq!(columns.len(), 2, "{sql}");
        core.bind_prepared_in_txn(&a, &txn, p, &bind_values(sql))
            .unwrap_or_else(|e| panic!("{sql}: {} {e}", e.wire_code()));
    }
    core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "ROLLBACK")
        .expect("rollback");
}

/// writer 取得前の明示トランザクションでも、`BEGIN` の後に確定した `REVOKE USAGE` は Describe(S)・Bind に反映して
/// `42501` にする（`BEGIN` 時点と最新の確定済み状態の両方で USAGE がある場合だけ通す。Issue #3561。設計記録
/// `docs/design/schema-tenant-namespace.md` の「判定の時点（Issue #3561）」）。wire-server の使い回し分岐の入口
/// （`recheck_prepared_schema_usage_in_txn`）も同じ。トランザクションの外でも同じく `42501`。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 拒否の根拠（Issue #3532）
#[test]
fn explicit_txn_prepared_reflects_usage_revoked_after_begin() {
    let (core, _g, mut o, mut a) = fixture("sacl_prep_txn_revoke");
    ok(&core, "t1", &mut o, "GRANT USAGE ON SCHEMA s TO alice");
    assert!(a.bind_resolution_tenant("t1"));
    let sqls = [
        "SELECT id, name FROM s.t",
        "SELECT id, name FROM s.t WHERE id = $1",
    ];
    let prepared: Vec<_> = sqls
        .iter()
        .map(|sql| {
            core.parse_sql_prepared_with_declared_in_session(&a, sql, &[])
                .unwrap_or_else(|e| panic!("{sql}: {} {e}", e.wire_code()))
        })
        .collect();
    let mut txn = core.new_session_transaction();
    core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "BEGIN")
        .expect("begin");
    // 陰性対照: 取り消し前は同じトランザクションの中で列を返し、Bind も通る。
    for (sql, p) in sqls.iter().zip(&prepared) {
        let columns = core
            .describe_prepared_in_txn(&a, &txn, p)
            .unwrap_or_else(|e| panic!("{sql}: describe {} {e}", e.wire_code()))
            .expect("columns");
        assert_eq!(columns.len(), 2, "{sql}");
        core.bind_prepared_in_txn(&a, &txn, p, &bind_values(sql))
            .unwrap_or_else(|e| panic!("{sql}: bind {} {e}", e.wire_code()));
    }
    ok(&core, "t1", &mut o, "REVOKE USAGE ON SCHEMA s FROM alice");
    for (sql, p) in sqls.iter().zip(&prepared) {
        let described = core
            .describe_prepared_in_txn(&a, &txn, p)
            .expect_err("describe after revoke");
        assert_eq!(described.wire_code(), "42501", "{sql}: describe");
        let bound = core
            .bind_prepared_in_txn(&a, &txn, p, &bind_values(sql))
            .expect_err("bind after revoke");
        assert_eq!(bound.wire_code(), "42501", "{sql}: bind");
        assert_eq!(described.to_string(), bound.to_string(), "{sql}: wording");
        let reused = core
            .recheck_prepared_schema_usage_in_txn(&a, &txn, p)
            .expect_err("wire reuse branch after revoke");
        assert_eq!(reused.wire_code(), "42501", "{sql}: reuse branch");
    }
    core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "ROLLBACK")
        .expect("rollback");
    // トランザクションの外（`Idle`）でも取り消しを反映する。
    for (sql, p) in sqls.iter().zip(&prepared) {
        let err = core
            .describe_prepared_in_txn(&a, &txn, p)
            .expect_err("revoked");
        assert_eq!(err.wire_code(), "42501", "{sql}: describe");
        let err = core
            .bind_prepared_in_txn(&a, &txn, p, &bind_values(sql))
            .expect_err("revoked");
        assert_eq!(err.wire_code(), "42501", "{sql}: bind");
    }
}

/// 最新のカタログで表の権限を見る静的な `EXPLAIN` は、writer 取得前の明示トランザクションでも USAGE を同じ最新の
/// スナップショットで判定する（`acl_snapshot_for`。Issue #3561）。`BEGIN` の後の `REVOKE USAGE` は反映されて `42501`。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 拒否の根拠（Issue #3532）
#[test]
fn explicit_txn_prepared_explain_checks_usage_at_latest_like_select() {
    let (core, _g, mut o, mut a) = fixture("sacl_prep_txn_explain");
    ok(&core, "t1", &mut o, "GRANT USAGE ON SCHEMA s TO alice");
    assert!(a.bind_resolution_tenant("t1"));
    let prepared = core
        .parse_sql_prepared_with_declared_in_session(&a, "EXPLAIN SELECT id, name FROM s.t", &[])
        .unwrap_or_else(|e| panic!("parse {} {e}", e.wire_code()));
    let mut txn = core.new_session_transaction();
    core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "BEGIN")
        .expect("begin");
    // 陰性対照: 取り消し前は通る。
    core.describe_prepared_in_txn(&a, &txn, &prepared)
        .unwrap_or_else(|e| panic!("describe {} {e}", e.wire_code()));
    core.bind_prepared_in_txn(&a, &txn, &prepared, &[])
        .unwrap_or_else(|e| panic!("bind {} {e}", e.wire_code()));
    ok(&core, "t1", &mut o, "REVOKE USAGE ON SCHEMA s FROM alice");
    let err = core
        .describe_prepared_in_txn(&a, &txn, &prepared)
        .expect_err("revoked");
    assert_eq!(err.wire_code(), "42501");
    let err = core
        .bind_prepared_in_txn(&a, &txn, &prepared, &[])
        .expect_err("revoked");
    assert_eq!(err.wire_code(), "42501");
    core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "ROLLBACK")
        .expect("rollback");
}

/// `USING PLAN` の SELECT は実行が最新の確定済みカタログを読むため、writer 取得前の明示トランザクションでも
/// Describe(S) の再解決・USAGE・表の権限・列の導出を同じ最新のスナップショットで行う（Issue #3561）。`BEGIN` の後に
/// 表が別の列の型で作り直されると、`USING PLAN` は新しい定義の列を返し、通常の SELECT は `0A000`（Issue #3576）で拒否する。
/// 作り直した表に SELECT が無ければ `42501`、`BEGIN` の後に USAGE を取り消せば `42501`。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 拒否の根拠（Issue #3532）
#[test]
fn explicit_txn_prepared_using_plan_describes_on_latest_catalog() {
    let (core, _g, mut o, mut a) = fixture("sacl_prep_txn_plan");
    ok(&core, "t1", &mut o, "GRANT USAGE ON SCHEMA s TO alice");
    ok(
        &core,
        "t1",
        &mut o,
        "CREATE TABLE s.v (embedding VECTOR(2), n BIGINT)",
    );
    ok(&core, "t1", &mut o, "GRANT SELECT ON s.v TO alice");
    assert!(a.bind_resolution_tenant("t1"));
    let plan = core
        .parse_sql_prepared_with_declared_in_session(
            &a,
            "SELECT n FROM s.v USING PLAN('q') LIMIT 5",
            &[],
        )
        .unwrap_or_else(|e| panic!("parse plan {} {e}", e.wire_code()));
    let plain = core
        .parse_sql_prepared_with_declared_in_session(&a, "SELECT n FROM s.v LIMIT 5", &[])
        .unwrap_or_else(|e| panic!("parse plain {} {e}", e.wire_code()));
    let mut txn = core.new_session_transaction();
    core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "BEGIN")
        .expect("begin");
    ok(&core, "t1", &mut o, "DROP TABLE s.v");
    ok(
        &core,
        "t1",
        &mut o,
        "CREATE TABLE s.v (embedding VECTOR(2), n TEXT)",
    );
    // 作り直した表には SELECT が無い（最新の ACL で判定する）。
    let err = core
        .describe_prepared_in_txn(&a, &txn, &plan)
        .expect_err("no select on the recreated table");
    assert_eq!(err.wire_code(), "42501");
    ok(&core, "t1", &mut o, "GRANT SELECT ON s.v TO alice");
    let ty = |columns: Vec<crate::sql::exec::ColumnMeta>| format!("{columns:?}");
    let latest = ty(core
        .describe_prepared_in_txn(&a, &txn, &plan)
        .unwrap_or_else(|e| panic!("describe plan {} {e}", e.wire_code()))
        .expect("columns"));
    assert!(latest.contains("Text"), "{latest}");
    // 通常の SELECT は `BEGIN` 時点の表を読むため、作り直された表では 0A000 で拒否する（Issue #3576）。
    let err = core
        .describe_prepared_in_txn(&a, &txn, &plain)
        .expect_err("recreated table must not be read as the begin-time table");
    assert_eq!(err.wire_code(), "0A000");
    ok(&core, "t1", &mut o, "REVOKE USAGE ON SCHEMA s FROM alice");
    let err = core
        .describe_prepared_in_txn(&a, &txn, &plan)
        .expect_err("usage revoked");
    assert_eq!(err.wire_code(), "42501");
    core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "ROLLBACK")
        .expect("rollback");
}

/// writer 取得前の明示トランザクションでも、SCHEMA の生存は `BEGIN` 時点と最新の確定済み状態の両方で確かめる
/// （Issue #3561）。`BEGIN` の後に別の接続が `DROP SCHEMA ... CASCADE` を確定すると、`BEGIN` 時点に SCHEMA と表が
/// 在っても Describe(S)・Bind は `42P01`（PostgreSQL 17 もカタログを最新の状態で引く）。トランザクションの外でも `42P01`。
#[test]
fn explicit_txn_prepared_rejects_schema_dropped_after_begin() {
    let (core, _g, mut o, mut a) = fixture("sacl_prep_txn_drop");
    ok(&core, "t1", &mut o, "GRANT USAGE ON SCHEMA s TO alice");
    assert!(a.bind_resolution_tenant("t1"));
    let sqls = [
        "SELECT id, name FROM s.t",
        "SELECT id, name FROM s.t WHERE id = $1",
    ];
    let prepared: Vec<_> = sqls
        .iter()
        .map(|sql| {
            core.parse_sql_prepared_with_declared_in_session(&a, sql, &[])
                .unwrap_or_else(|e| panic!("{sql}: {} {e}", e.wire_code()))
        })
        .collect();
    let mut txn = core.new_session_transaction();
    core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "BEGIN")
        .expect("begin");
    ok(&core, "t1", &mut o, "DROP SCHEMA s CASCADE");
    for (sql, p) in sqls.iter().zip(&prepared) {
        let err = core
            .describe_prepared_in_txn(&a, &txn, p)
            .expect_err("dropped after begin");
        assert_eq!(err.wire_code(), "42P01", "{sql}: describe");
        let err = core
            .bind_prepared_in_txn(&a, &txn, p, &bind_values(sql))
            .expect_err("dropped after begin");
        assert_eq!(err.wire_code(), "42P01", "{sql}: bind");
        let err = core
            .recheck_prepared_schema_usage_in_txn(&a, &txn, p)
            .expect_err("dropped after begin");
        assert_eq!(err.wire_code(), "42P01", "{sql}: reuse branch");
    }
    core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "ROLLBACK")
        .expect("rollback");
    for (sql, p) in sqls.iter().zip(&prepared) {
        let err = core
            .describe_prepared_in_session(&a, p)
            .expect_err("dropped schema");
        assert_eq!(err.wire_code(), "42P01", "{sql}: describe");
        let err = core
            .bind_prepared_in_session(&a, p, &bind_values(sql))
            .expect_err("dropped schema");
        assert_eq!(err.wire_code(), "42P01", "{sql}: bind");
    }
}

/// `BEGIN` の後に USAGE を取り消され（Bind は `42501`）、続けて SCHEMA を削除されても、同じトランザクションの再 Bind・
/// Describe(S) は通らない（最新の状態で SCHEMA が消えているため `42P01`。Issue #3561 のレビュー指摘の形）。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 拒否の根拠（Issue #3532）
#[test]
fn explicit_txn_prepared_rejects_rebind_after_revoke_then_drop() {
    let (core, _g, mut o, mut a) = fixture("sacl_prep_txn_revoke_drop");
    ok(&core, "t1", &mut o, "GRANT USAGE ON SCHEMA s TO alice");
    ok(
        &core,
        "t1",
        &mut o,
        "INSERT INTO s.t (id, name) VALUES (1, 'a')",
    );
    assert!(a.bind_resolution_tenant("t1"));
    let prepared = core
        .parse_sql_prepared_with_declared_in_session(&a, "SELECT id, name FROM s.t", &[])
        .expect("parse");
    let mut txn = core.new_session_transaction();
    core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "BEGIN")
        .expect("begin");
    ok(&core, "t1", &mut o, "REVOKE USAGE ON SCHEMA s FROM alice");
    let err = core
        .bind_prepared_in_txn(&a, &txn, &prepared, &[])
        .expect_err("revoked");
    assert_eq!(err.wire_code(), "42501");
    ok(&core, "t1", &mut o, "DROP SCHEMA s CASCADE");
    let err = core
        .bind_prepared_in_txn(&a, &txn, &prepared, &[])
        .expect_err("revoked then dropped");
    assert_eq!(err.wire_code(), "42P01");
    let err = core
        .describe_prepared_in_txn(&a, &txn, &prepared)
        .expect_err("revoked then dropped");
    assert_eq!(err.wire_code(), "42P01");
    core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "ROLLBACK")
        .expect("rollback");
}

/// writer 取得前の明示トランザクションでも、表の SELECT は `BEGIN` 時点と最新の確定済み状態の両方で判定する
/// （Issue #3561。`BEGIN` 時点の判定は Issue #1967・#2403 の契約のまま残し、最新の判定を追加の拒否条件にする）。
/// `BEGIN` の後に SELECT を取り消されると Describe(S)・Bind は `42501`。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 拒否の根拠（Issue #3532）
#[test]
fn explicit_txn_prepared_rejects_select_revoked_after_begin() {
    let (core, _g, mut o, mut a) = fixture("sacl_prep_txn_select");
    ok(&core, "t1", &mut o, "GRANT USAGE ON SCHEMA s TO alice");
    assert!(a.bind_resolution_tenant("t1"));
    let prepared = core
        .parse_sql_prepared_with_declared_in_session(&a, "SELECT id, name FROM s.t", &[])
        .expect("parse");
    let mut txn = core.new_session_transaction();
    core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "BEGIN")
        .expect("begin");
    ok(&core, "t1", &mut o, "REVOKE SELECT ON s.t FROM alice");
    let err = core
        .describe_prepared_in_txn(&a, &txn, &prepared)
        .expect_err("select revoked");
    assert_eq!(err.wire_code(), "42501");
    let err = core
        .bind_prepared_in_txn(&a, &txn, &prepared, &[])
        .expect_err("select revoked");
    assert_eq!(err.wire_code(), "42501");
    core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "ROLLBACK")
        .expect("rollback");
}

/// 取り消しより前に Bind した portal も、Execute 直前の再検査（`recheck_prepared_read_privileges_in_txn`）で
/// SCHEMA の USAGE を判定し直し、取り消しの後は `42501` で行を返さない（Issue #3561。自動コミットと writer 取得前の
/// 明示トランザクションの両方）。陰性対照として、取り消し前の再検査は通り、行を返す。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 拒否の根拠（Issue #3532）
#[test]
fn portal_execute_rechecks_usage_revoked_after_bind() {
    let (core, _g, mut o, mut a) = fixture("sacl_portal_usage");
    ok(&core, "t1", &mut o, "GRANT USAGE ON SCHEMA s TO alice");
    ok(
        &core,
        "t1",
        &mut o,
        "INSERT INTO s.t (id, name) VALUES (1, 'a')",
    );
    assert!(a.bind_resolution_tenant("t1"));
    let prepared = core
        .parse_sql_prepared_with_declared_in_session(&a, "SELECT id, name FROM s.t", &[])
        .expect("parse");
    for in_txn in [false, true] {
        let mut txn = core.new_session_transaction();
        if in_txn {
            core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "BEGIN")
                .expect("begin");
        }
        let bound = core
            .bind_prepared_in_txn(&a, &txn, &prepared, &[])
            .unwrap_or_else(|e| panic!("in_txn={in_txn}: bind {} {e}", e.wire_code()));
        core.recheck_prepared_read_privileges_in_txn(&a, &txn, &prepared, &bound)
            .unwrap_or_else(|e| panic!("in_txn={in_txn}: recheck {} {e}", e.wire_code()));
        ok(&core, "t1", &mut o, "REVOKE USAGE ON SCHEMA s FROM alice");
        let err = core
            .recheck_prepared_read_privileges_in_txn(&a, &txn, &prepared, &bound)
            .expect_err("usage revoked after bind");
        assert_eq!(err.wire_code(), "42501", "in_txn={in_txn}");
        if in_txn {
            core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "ROLLBACK")
                .expect("rollback");
        }
        ok(&core, "t1", &mut o, "GRANT USAGE ON SCHEMA s TO alice");
    }
}

/// wire-server の Describe(S)・Bind が先に呼ぶ `refresh_prepared_in_txn` も、最新のカタログで判定する文
/// （`USING PLAN`）は最新のカタログで解決し直す（Issue #3561）。`BEGIN` の後に `search_path` の先頭の SCHEMA へ
/// 列の型が違う同名の表が作られ、最新の定義で Parse した文は、`BEGIN` 時点で解決し直すと結果列の変化として
/// `0A000` になってしまう。
#[test]
fn explicit_txn_refresh_resolves_using_plan_on_latest_catalog() {
    let (core, _g, mut o, mut a) = fixture("sacl_prep_txn_refresh");
    ok(&core, "t1", &mut o, "GRANT USAGE ON SCHEMA s TO alice");
    ok(
        &core,
        "t1",
        &mut o,
        "CREATE TABLE v (embedding VECTOR(2), n BIGINT)",
    );
    ok(&core, "t1", &mut o, "GRANT SELECT ON v TO alice");
    ok(&core, "t1", &mut a, "SET search_path = s, public");
    assert!(a.bind_resolution_tenant("t1"));
    let mut txn = core.new_session_transaction();
    core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "BEGIN")
        .expect("begin");
    ok(
        &core,
        "t1",
        &mut o,
        "CREATE TABLE s.v (embedding VECTOR(2), n TEXT)",
    );
    ok(&core, "t1", &mut o, "GRANT SELECT ON s.v TO alice");
    let prepared = std::sync::Arc::new(
        core.parse_sql_prepared_with_declared_in_session(
            &a,
            "SELECT n FROM v USING PLAN('q') LIMIT 5",
            &[],
        )
        .unwrap_or_else(|e| panic!("parse {} {e}", e.wire_code())),
    );
    let refreshed = core
        .refresh_prepared_in_txn(&a, &txn, &prepared)
        .unwrap_or_else(|e| panic!("refresh {} {e}", e.wire_code()));
    let columns = core
        .describe_prepared_in_txn(&a, &txn, &refreshed)
        .unwrap_or_else(|e| panic!("describe {} {e}", e.wire_code()))
        .expect("columns");
    let shown = format!("{columns:?}");
    assert!(shown.contains("Text"), "{shown}");
    core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "ROLLBACK")
        .expect("rollback");
}

/// 書き込み文の `RETURNING` の列は、writer 取得前の明示トランザクションでも、最新の権限判定に使うスナップショットと
/// 同じ最新の表定義から導く（書き込みは writer 取得後の最新の定義で行うため、実行時の結果列と揃える。
/// 設計記録 `docs/design/schema-tenant-namespace.md` の「判定の時点（Issue #3561）」）。`BEGIN` の後に別の接続が
/// 表を別の列の型で作り直すと、Describe(S) は新しい定義の型を返す。
#[test]
fn explicit_txn_returning_columns_use_latest_acl_snapshot() {
    for (i, sql) in [
        "DELETE FROM s.w WHERE id = $1 RETURNING n",
        "INSERT INTO s.w (id, n) VALUES ($1, $2) RETURNING n",
        "UPDATE s.w SET n = $1 WHERE id = $2 RETURNING n",
    ]
    .into_iter()
    .enumerate()
    {
        let (core, _g, mut o, mut a) = fixture(&format!("sacl_prep_txn_returning{i}"));
        ok(&core, "t1", &mut o, "GRANT USAGE ON SCHEMA s TO alice");
        ok(
            &core,
            "t1",
            &mut o,
            "CREATE TABLE s.w (id BIGINT PRIMARY KEY, n BIGINT)",
        );
        ok(
            &core,
            "t1",
            &mut o,
            "GRANT SELECT, INSERT, UPDATE, DELETE ON s.w TO alice",
        );
        assert!(a.bind_resolution_tenant("t1"));
        let prepared = core
            .parse_sql_prepared_with_declared_in_session(&a, sql, &[])
            .unwrap_or_else(|e| panic!("parse {sql} {} {e}", e.wire_code()));
        let mut txn = core.new_session_transaction();
        core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "BEGIN")
            .expect("begin");
        ok(&core, "t1", &mut o, "DROP TABLE s.w");
        ok(
            &core,
            "t1",
            &mut o,
            "CREATE TABLE s.w (id BIGINT PRIMARY KEY, n TEXT)",
        );
        ok(
            &core,
            "t1",
            &mut o,
            "GRANT SELECT, INSERT, UPDATE, DELETE ON s.w TO alice",
        );
        let columns = core
            .describe_prepared_in_txn(&a, &txn, &prepared)
            .unwrap_or_else(|e| panic!("describe {sql} {} {e}", e.wire_code()))
            .expect("columns");
        let shown = format!("{columns:?}");
        assert!(
            shown.contains("Text") && !shown.contains("BigInt"),
            "{sql}: {shown}"
        );
        core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "ROLLBACK")
            .expect("rollback");
    }
}

// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 判定の時点（Issue #3561）。最新の判定を通らない定義から列を返さない
/// 作り直しの後に最新の権限が無ければ、`BEGIN` 時点で通る文でも `42501` で、列を返さない。
#[test]
fn explicit_txn_returning_columns_not_returned_without_latest_privilege() {
    let (core, _g, mut o, mut a) = fixture("sacl_prep_txn_returning_denied");
    ok(&core, "t1", &mut o, "GRANT USAGE ON SCHEMA s TO alice");
    ok(
        &core,
        "t1",
        &mut o,
        "CREATE TABLE s.w (id BIGINT PRIMARY KEY, n BIGINT)",
    );
    ok(&core, "t1", &mut o, "GRANT SELECT, DELETE ON s.w TO alice");
    assert!(a.bind_resolution_tenant("t1"));
    let prepared = core
        .parse_sql_prepared_with_declared_in_session(
            &a,
            "DELETE FROM s.w WHERE id = $1 RETURNING n",
            &[],
        )
        .unwrap_or_else(|e| panic!("parse {} {e}", e.wire_code()));
    let mut txn = core.new_session_transaction();
    core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "BEGIN")
        .expect("begin");
    ok(&core, "t1", &mut o, "DROP TABLE s.w");
    ok(
        &core,
        "t1",
        &mut o,
        "CREATE TABLE s.w (id BIGINT PRIMARY KEY, n TEXT)",
    );
    let err = core
        .describe_prepared_in_txn(&a, &txn, &prepared)
        .expect_err("denied");
    assert_eq!(err.wire_code(), "42501", "{err}");
}

/// `INSERT ... SELECT` の `RETURNING` の型は、束縛に使った挿入先の定義から導く（`BEGIN` の後に列の順が変わる
/// 作り直しでも、別の列の型も `XX000` も返さない）。
#[test]
fn explicit_txn_insert_select_returning_type_follows_one_definition() {
    for (i, order) in [
        "a BIGINT, b TEXT",
        "b TEXT, a BIGINT",
        "c BOOLEAN, b TEXT, a BIGINT",
    ]
    .into_iter()
    .enumerate()
    {
        let (core, _g, mut o, mut a) = fixture(&format!("sacl_prep_txn_ins_sel{i}"));
        ok(&core, "t1", &mut o, "GRANT USAGE ON SCHEMA s TO alice");
        ok(
            &core,
            "t1",
            &mut o,
            "CREATE TABLE s.w (id BIGINT PRIMARY KEY, a BIGINT, b TEXT)",
        );
        ok(&core, "t1", &mut o, "GRANT SELECT, INSERT ON s.w TO alice");
        assert!(a.bind_resolution_tenant("t1"));
        let prepared = core
            .parse_sql_prepared_with_declared_in_session(
                &a,
                "INSERT INTO s.w (id, a, b) SELECT id, id, name FROM s.t RETURNING a",
                &[],
            )
            .unwrap_or_else(|e| panic!("parse {} {e}", e.wire_code()));
        let mut txn = core.new_session_transaction();
        core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "BEGIN")
            .expect("begin");
        ok(&core, "t1", &mut o, "DROP TABLE s.w");
        ok(
            &core,
            "t1",
            &mut o,
            &format!("CREATE TABLE s.w (id BIGINT PRIMARY KEY, {order})"),
        );
        ok(&core, "t1", &mut o, "GRANT SELECT, INSERT ON s.w TO alice");
        let columns = core
            .describe_prepared_in_txn(&a, &txn, &prepared)
            .unwrap_or_else(|e| panic!("describe {order}: {} {e}", e.wire_code()))
            .expect("columns");
        let shown = format!("{columns:?}");
        assert!(
            shown.contains("BigInt") && !shown.contains("Text") && !shown.contains("Bool"),
            "{order}: {shown}"
        );
    }
}

/// Describe(S) は `BEGIN` 時点の表定義を引かない。権限を判定しない主体では、`BEGIN` の後に作られた表への
/// 書き込み文も、`RETURNING` の有無によらず列を導ける（最新の確定済みスナップショットから導く）。
#[test]
fn explicit_txn_write_describe_works_for_table_created_after_begin() {
    let (core, _g, mut o, _a) = fixture("sacl_prep_txn_new_table");
    let mut u = SessionState::default();
    assert!(u.bind_resolution_tenant("t1"));
    let mut txn = core.new_session_transaction();
    core.execute_sql_in_txn(&ctx("t1"), &mut u, &mut txn, "BEGIN")
        .expect("begin");
    ok(
        &core,
        "t1",
        &mut o,
        "CREATE TABLE s.late (id BIGINT PRIMARY KEY, n BIGINT)",
    );
    for (sql, has_columns) in [
        (
            "INSERT INTO s.late (id, n) VALUES ($1, $2) RETURNING n",
            true,
        ),
        ("INSERT INTO s.late (id, n) VALUES ($1, $2)", false),
    ] {
        let prepared = core
            .parse_sql_prepared_with_declared_in_session(&u, sql, &[])
            .unwrap_or_else(|e| panic!("parse {sql} {} {e}", e.wire_code()));
        let columns = core
            .describe_prepared_in_txn(&u, &txn, &prepared)
            .unwrap_or_else(|e| panic!("describe {sql} {} {e}", e.wire_code()));
        assert_eq!(columns.is_some(), has_columns, "{sql}: {columns:?}");
    }
}

#[test]
fn search_path_creation_target_requires_usage() {
    let (core, _g, _o, mut a) = fixture("sacl_ct");
    ok(&core, "t1", &mut a, "SET search_path = s, public");
    let err = core
        .require_creation_target(&ctx("t1"), &a, false, "x")
        .expect_err("denied");
    assert_eq!(err.wire_code(), "42501");
}
/// Issue #3196: 未修飾名を path で解決した作成は内部キーで `require_creation_target` に届く。USAGE の無い
/// 束縛ロールは、飛ばされず `42501`（CREATE の検査の前に USAGE を見る。多層防御）。USAGE を付けても
/// CREATE が無ければ `42501`、両方付けると通る。裸の名前のまま path 先頭が SCHEMA になる形は `0A000`。
#[test]
fn path_resolved_creation_requires_usage_and_create() {
    let (core, _g, mut o, a) = fixture("sacl_ct_key");
    let id = core
        .storage
        .schema_id("t1", "s")
        .expect("lookup")
        .expect("schema s exists");
    let key = crate::catalog::namespace::RelationKey::InSchema {
        schema_id: id,
        name: "x".to_string(),
    }
    .encode();
    let denied = |core: &EngineCore| {
        core.require_creation_target(&ctx("t1"), &a, false, &key)
            .expect_err("denied")
            .wire_code()
    };
    assert_eq!(denied(&core), "42501");
    ok(&core, "t1", &mut o, "GRANT USAGE ON SCHEMA s TO alice");
    assert_eq!(denied(&core), "42501");
    ok(&core, "t1", &mut o, "GRANT CREATE ON SCHEMA s TO alice");
    assert!(core
        .require_creation_target(&ctx("t1"), &a, false, &key)
        .is_ok());
    // 裸の名前のまま届き、作成先が SCHEMA になる形は public へ黙って作らず `0A000`。
    let mut a2 = a.clone();
    ok(&core, "t1", &mut a2, "SET search_path = s, public");
    assert_eq!(
        core.require_creation_target(&ctx("t1"), &a2, false, "x")
            .expect_err("bare")
            .wire_code(),
        "0A000"
    );
}
/// Issue #3619（#3547 の回帰テストの補強）: Describe（`describe_prepared_in_txn`）は、Bind
/// （`refresh_prepared_in_txn`）と同じ読み取り元（writer の重ね見。`writer_path_src`）で ENUM 型名を解決し直す。
/// `search_path = public, s` で、確定済みの `s.mood` と同じ Tx で作った `public.mood` があるとき、`CREATE TABLE` は
/// 結果列を持たないため Describe の戻り値では選択を区別できない。そこで Describe が再解決して確定した文
/// （`describe_prepared_in_txn_observed` の観測点）に、USAGE の無い束縛ロールで SCHEMA の USAGE の再検査を当てる。
/// `s.mood` を選んでいれば文は SCHEMA `s` を指して `42501`、`public.mood` を選んでいれば `s` を指さず通る。
/// 本番の Describe では DDL セッションが所有者相当で USAGE の再検査を通らないため、束縛ロールの検査はここで当てる。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 拒否の根拠（Issue #3532）
#[test]
fn explicit_txn_describe_resolves_enum_type_on_the_same_source_as_bind() {
    let (core, _g) = new_core("sacl_desc_enum_src");
    let owner = mk_role(&core, "t1", "owner_r");
    let alice = mk_role(&core, "t1", "alice");
    let mut o = bound(owner, true);
    let mut a = bound(alice, false);
    ok(&core, "t1", &mut o, "CREATE SCHEMA s");
    ok(&core, "t1", &mut o, "CREATE TYPE s.mood AS ENUM ('a')");
    ok(&core, "t1", &mut o, "SET search_path TO public, s");
    assert!(o.bind_resolution_tenant("t1"));
    assert!(a.bind_resolution_tenant("t1"));
    let prepared = std::sync::Arc::new(
        core.parse_sql_prepared_with_declared_in_session(
            &o,
            "CREATE TABLE public.t3619 (id BIGINT PRIMARY KEY, m mood)",
            &[],
        )
        .unwrap_or_else(|e| panic!("parse {} {e}", e.wire_code())),
    );
    // 陽性対照: Parse 時の文（確定済みの `s.mood` を選ぶ）は SCHEMA `s` を指し、USAGE の無い alice は `42501`。
    let denied = core
        .recheck_prepared_schema_usage_snap(&a, &prepared, None, None)
        .expect_err("s.mood needs USAGE on s");
    assert_eq!(denied.wire_code(), "42501");

    let mut txn = core.new_session_transaction();
    core.execute_sql_in_txn(&ctx("t1"), &mut o, &mut txn, "BEGIN")
        .expect("begin");
    core.execute_sql_in_txn(
        &ctx("t1"),
        &mut o,
        &mut txn,
        "CREATE TYPE public.mood AS ENUM ('b')",
    )
    .expect("create type");

    let mut captured: Option<super::PreparedSql> = None;
    let columns = core
        .describe_prepared_in_txn_observed(&o, &txn, &prepared, &mut |p| {
            captured = Some(p.clone());
        })
        .unwrap_or_else(|e| panic!("describe {} {e}", e.wire_code()));
    assert!(columns.is_none_or(|c| c.is_empty()));
    let captured = captured.expect("describe observed the resolved statement");
    // 本命: Describe は `public.mood` を選び、SCHEMA `s` を再検査の対象にしない（確定済みへ戻すと `42501`）。
    core.recheck_prepared_schema_usage_snap(&a, &captured, None, None)
        .unwrap_or_else(|e| {
            panic!(
                "describe must resolve public.mood like bind: {} {e}",
                e.wire_code()
            )
        });
    // Bind と同じ読み取り元: Bind が返す文も同じ型を選ぶ。
    let bind_stmt = core
        .refresh_prepared_in_txn(&o, &txn, &prepared)
        .unwrap_or_else(|e| panic!("refresh {} {e}", e.wire_code()));
    assert_eq!(bind_stmt.tokens, captured.tokens);
    core.execute_sql_in_txn(&ctx("t1"), &mut o, &mut txn, "ROLLBACK")
        .expect("rollback");
}

/// 時点ごとの判定順（生存 → USAGE → 表の権限）の試験用に、USAGE の拒否と表の権限の拒否の文言を取る。
fn denial_messages(
    core: &EngineCore,
    o: &mut SessionState,
    a: &mut SessionState,
) -> (String, String) {
    ok(core, "t1", o, "REVOKE SELECT ON s.t FROM alice");
    let usage = message(core, "t1", a, "SELECT id, name FROM s.t");
    ok(core, "t1", o, "GRANT USAGE ON SCHEMA s TO alice");
    let table = message(core, "t1", a, "SELECT id, name FROM s.t");
    assert_ne!(usage, table, "denial messages must be distinguishable");
    (usage, table)
}

/// `BEGIN` 時点では USAGE があり SELECT が無いロールに、`BEGIN` の後に SELECT を付与して Parse し SCHEMA を削除しても、
/// Describe(S)・Bind は最新の `42P01` ではなく `BEGIN` 時点の表の権限の `42501` を返す（時点ごとに判定を終えてから
/// 次の時点へ進む。Issue #3566）。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 判定の時点（Issue #3561）
#[test]
fn explicit_txn_prepared_checks_begin_point_acl_before_latest_liveness() {
    let (core, _g, mut o, mut a) = fixture("sacl_prep_txn_by_point");
    assert!(a.bind_resolution_tenant("t1"));
    let (_usage, table) = denial_messages(&core, &mut o, &mut a);
    let mut txn = core.new_session_transaction();
    core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "BEGIN")
        .expect("begin");
    ok(&core, "t1", &mut o, "GRANT SELECT ON s.t TO alice");
    let sqls = [
        "SELECT id, name FROM s.t",
        "SELECT id, name FROM s.t WHERE id = $1",
    ];
    let prepared: Vec<_> = sqls
        .iter()
        .map(|sql| {
            core.parse_sql_prepared_with_declared_in_session(&a, sql, &[])
                .unwrap_or_else(|e| panic!("{sql}: {} {e}", e.wire_code()))
        })
        .collect();
    ok(&core, "t1", &mut o, "DROP SCHEMA s CASCADE");
    for (sql, p) in sqls.iter().zip(&prepared) {
        let err = core
            .describe_prepared_in_txn(&a, &txn, p)
            .expect_err("describe");
        assert_eq!(
            (err.wire_code(), err.to_string()),
            ("42501", table.clone()),
            "{sql}"
        );
        let err = core
            .bind_prepared_in_txn(&a, &txn, p, &bind_values(sql))
            .expect_err("bind");
        assert_eq!(
            (err.wire_code(), err.to_string()),
            ("42501", table.clone()),
            "{sql}"
        );
    }
    core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "ROLLBACK")
        .expect("rollback");
}

/// Execute 直前の再検査も同じ順にする。`BEGIN` 時点で USAGE だけを持つ主体は、`BEGIN` の後に SELECT を付与され
/// SCHEMA が削除されても、表の権限の `42501` で拒否する（Issue #3566）。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 判定の時点（Issue #3561）
#[test]
fn portal_execute_checks_begin_point_acl_before_latest_liveness() {
    let (core, _g, mut o, mut a) = fixture("sacl_portal_by_point");
    ok(&core, "t1", &mut o, "GRANT USAGE ON SCHEMA s TO alice");
    assert!(a.bind_resolution_tenant("t1"));
    let bob_id = mk_role(&core, "t1", "bob");
    ok(&core, "t1", &mut o, "GRANT USAGE ON SCHEMA s TO bob");
    let mut b = bound(bob_id, false);
    assert!(b.bind_resolution_tenant("t1"));
    let table = message(&core, "t1", &mut b, "SELECT id, name FROM s.t");
    let prepared = core
        .parse_sql_prepared_with_declared_in_session(&a, "SELECT id, name FROM s.t", &[])
        .expect("parse");
    let mut txn = core.new_session_transaction();
    core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "BEGIN")
        .expect("begin");
    let bound_stmt = core
        .bind_prepared_in_txn(&a, &txn, &prepared, &[])
        .expect("bind");
    ok(&core, "t1", &mut o, "GRANT SELECT ON s.t TO bob");
    ok(&core, "t1", &mut o, "DROP SCHEMA s CASCADE");
    let err = core
        .recheck_prepared_read_privileges_in_txn(&b, &txn, &prepared, &bound_stmt)
        .expect_err("execute");
    assert_eq!((err.wire_code(), err.to_string()), ("42501", table));
    core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "ROLLBACK")
        .expect("rollback");
}

/// 各時点の中の順序（生存 → USAGE → 表の権限）。`BEGIN` 時点で USAGE も SELECT も無ければ USAGE の拒否、最新で両方
/// 取り消されても USAGE の拒否、さらに SCHEMA が削除されていれば `42P01`。`BEGIN` 時点の表の権限の欠落は、最新の時点の
/// USAGE の取り消しより先に返す（Issue #3566）。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 判定の時点（Issue #3561）
#[test]
fn explicit_txn_prepared_orders_checks_within_each_point() {
    let (core, _g, mut o, mut a) = fixture("sacl_prep_txn_within_point");
    assert!(a.bind_resolution_tenant("t1"));
    let (usage, table) = denial_messages(&core, &mut o, &mut a);
    let sql = "SELECT id, name FROM s.t";
    let prepared = {
        ok(&core, "t1", &mut o, "GRANT SELECT ON s.t TO alice");
        core.parse_sql_prepared_with_declared_in_session(&a, sql, &[])
            .expect("parse")
    };
    let mut txn = core.new_session_transaction();
    let expect = |txn: &_, a: &SessionState, want: (&str, &str), what: &str| {
        for r in [
            core.describe_prepared_in_txn(a, txn, &prepared).map(|_| ()),
            core.bind_prepared_in_txn(a, txn, &prepared, &[])
                .map(|_| ()),
        ] {
            let err = r.expect_err(what);
            assert_eq!((err.wire_code(), err.to_string().as_str()), want, "{what}");
        }
    };
    // BEGIN 時点: USAGE も SELECT も無い。
    ok(&core, "t1", &mut o, "REVOKE SELECT ON s.t FROM alice");
    ok(&core, "t1", &mut o, "REVOKE USAGE ON SCHEMA s FROM alice");
    core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "BEGIN")
        .expect("begin");
    expect(&txn, &a, ("42501", &usage), "begin: no usage no select");
    core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "ROLLBACK")
        .expect("rollback");
    // BEGIN 時点は USAGE だけ。BEGIN の後に USAGE を取り消し SELECT を付与する。
    ok(&core, "t1", &mut o, "GRANT USAGE ON SCHEMA s TO alice");
    core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "BEGIN")
        .expect("begin");
    ok(&core, "t1", &mut o, "REVOKE USAGE ON SCHEMA s FROM alice");
    ok(&core, "t1", &mut o, "GRANT SELECT ON s.t TO alice");
    expect(
        &txn,
        &a,
        ("42501", &table),
        "begin table before latest usage",
    );
    core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "ROLLBACK")
        .expect("rollback");
    // BEGIN 時点は両方あり、BEGIN の後に両方取り消す。
    ok(&core, "t1", &mut o, "GRANT USAGE ON SCHEMA s TO alice");
    core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "BEGIN")
        .expect("begin");
    ok(&core, "t1", &mut o, "REVOKE USAGE ON SCHEMA s FROM alice");
    ok(&core, "t1", &mut o, "REVOKE SELECT ON s.t FROM alice");
    expect(&txn, &a, ("42501", &usage), "latest: usage before select");
    ok(&core, "t1", &mut o, "DROP SCHEMA s CASCADE");
    for r in [
        core.describe_prepared_in_txn(&a, &txn, &prepared)
            .map(|_| ()),
        core.bind_prepared_in_txn(&a, &txn, &prepared, &[])
            .map(|_| ()),
    ] {
        assert_eq!(r.expect_err("dropped").wire_code(), "42P01");
    }
    core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "ROLLBACK")
        .expect("rollback");
}

/// カーソル文の Describe(S)（wire が解決結果を使い回す分岐で呼ぶ入口）は、Parse の後の表の SELECT の
/// 取り消しも Bind と同じ `42501`・同じ文言で拒否する（Issue #3568）。取り消し前は通り、列は返さない。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 判定の時点（Issue #3561）
#[test]
fn cursor_describe_rechecks_table_select_like_bind() {
    let (core, _g, mut o, mut a) = fixture("sacl_cursor_desc");
    ok(&core, "t1", &mut o, "GRANT USAGE ON SCHEMA s TO alice");
    assert!(a.bind_resolution_tenant("t1"));
    let prepared = core
        .parse_sql_prepared_with_declared_in_session(
            &a,
            "DECLARE c CURSOR FOR SELECT id, name FROM s.t",
            &[],
        )
        .expect("parse");
    for in_txn in [false, true] {
        let mut txn = core.new_session_transaction();
        if in_txn {
            core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "BEGIN")
                .expect("begin");
        }
        core.recheck_prepared_privileges_for_describe_in_txn(
            &a,
            &txn,
            &prepared,
            &prepared.dummy_parsed,
        )
        .unwrap_or_else(|e| panic!("in_txn={in_txn}: {} {e}", e.wire_code()));
        assert!(core
            .describe_parsed_in_txn(&a, &txn, &prepared.dummy_parsed)
            .expect("columns")
            .is_none());
        ok(&core, "t1", &mut o, "REVOKE SELECT ON s.t FROM alice");
        // USAGE だけを見る入口は通る（表の権限を見ない）。
        assert!(core
            .recheck_prepared_schema_usage_in_txn(&a, &txn, &prepared)
            .is_ok());
        let described = core
            .recheck_prepared_privileges_for_describe_in_txn(
                &a,
                &txn,
                &prepared,
                &prepared.dummy_parsed,
            )
            .expect_err("select revoked");
        let bound = core
            .bind_prepared_in_txn(&a, &txn, &prepared, &[])
            .expect_err("select revoked");
        assert_eq!(described.wire_code(), "42501", "in_txn={in_txn}");
        assert_eq!(bound.wire_code(), "42501", "in_txn={in_txn}");
        assert_eq!(described.to_string(), bound.to_string(), "in_txn={in_txn}");
        if in_txn {
            core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "ROLLBACK")
                .expect("rollback");
        }
        ok(&core, "t1", &mut o, "GRANT SELECT ON s.t TO alice");
    }
}

/// `USING PLAN` の準備済み文を Parse した後に `s.v`（`public.v` の前に見える）が現れる形の下準備。
/// Parse 時は `public.v`（`n BIGINT`）に解決し、公告列は BIGINT。alice の `search_path` は `s, public`。
fn plan_describe_fixture(
    tag: &str,
    sql: &str,
) -> (
    EngineCore,
    CleanupGuard,
    SessionState,
    SessionState,
    super::PreparedSql,
) {
    let (core, g, mut o, mut a) = fixture(tag);
    ok(&core, "t1", &mut o, "GRANT USAGE ON SCHEMA s TO alice");
    ok(
        &core,
        "t1",
        &mut o,
        "CREATE TABLE public.v (embedding VECTOR(2), n BIGINT)",
    );
    ok(&core, "t1", &mut o, "GRANT SELECT ON public.v TO alice");
    ok(&core, "t1", &mut a, "SET search_path = s, public");
    assert!(a.bind_resolution_tenant("t1"));
    let prepared = core
        .parse_sql_prepared_with_declared_in_session(&a, sql, &[])
        .unwrap_or_else(|e| panic!("parse {} {e}", e.wire_code()));
    (core, g, o, a, prepared)
}

/// `s.v` を指定の列の型で作り直し、alice へ SELECT を付与する。
fn recreate_sv(core: &EngineCore, o: &mut SessionState, ty: &str) {
    ok(core, "t1", o, "DROP TABLE IF EXISTS s.v");
    ok(
        core,
        "t1",
        o,
        &format!("CREATE TABLE s.v (embedding VECTOR(2), n {ty})"),
    );
    ok(core, "t1", o, "GRANT SELECT ON s.v TO alice");
}

const USING_PLAN_V: &str = "SELECT n FROM v USING PLAN('q') LIMIT 5";

/// 互換性確認（`refresh_prepared_snap`）は、渡されたスナップショットの列と公告列を比べる（Issue #3565）。
/// 渡した後に表が作り直されても、渡したスナップショットで互換なら通り、非互換なら `0A000`（互換性を確かめていない
/// 列を通さない）。最新の定義と比べると両方向とも逆になる。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 判定の時点（Issue #3561）
#[test]
fn refresh_compat_check_uses_passed_snapshot() {
    let (core, _g, mut o, a, prepared) = plan_describe_fixture("sacl_refresh_snap", USING_PLAN_V);
    // (i) 渡したスナップショットでは互換（BIGINT）、最新では非互換（TEXT）。
    recreate_sv(&core, &mut o, "BIGINT");
    let snap = core.begin_read_txn().expect("snapshot");
    recreate_sv(&core, &mut o, "TEXT");
    let refreshed = core
        .refresh_prepared_snap(&a, &prepared, Some(&snap))
        .unwrap_or_else(|e| panic!("compatible at the passed snapshot {} {e}", e.wire_code()));
    assert!(refreshed.is_some(), "re-resolved to s.v");
    // (ii) 渡したスナップショットでは非互換（TEXT）、最新では互換（BIGINT）。
    recreate_sv(&core, &mut o, "TEXT");
    let snap = core.begin_read_txn().expect("snapshot");
    recreate_sv(&core, &mut o, "BIGINT");
    let err = core
        .refresh_prepared_snap(&a, &prepared, Some(&snap))
        .expect_err("incompatible at the passed snapshot");
    assert_eq!(err.wire_code(), "0A000");
}

/// Describe(S) は、再解決・互換性確認・列の導出を入口が開く 1 つの最新スナップショットで行う（Issue #3565）。
/// 再解決の後に表定義が変わる形で、(i) スナップショットで互換なら、その列（BIGINT）を返す。(ii) スナップショットで
/// 非互換なら、互換性を確かめていない列（TEXT）を返さず `0A000`。陰性対照として、自前で最新を開く公開入口は
/// 最新の定義に従う。`Idle` と writer 取得前の明示 Tx の両方で固定する。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 判定の時点（Issue #3561）
#[test]
fn describe_shares_one_snapshot_from_refresh_to_columns() {
    let (core, _g, mut o, mut a, prepared) =
        plan_describe_fixture("sacl_describe_one_snap", USING_PLAN_V);
    for in_txn in [false, true] {
        let mut txn = core.new_session_transaction();
        if in_txn {
            core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "BEGIN")
                .expect("begin");
        }
        let at = |snap: &redb::ReadTransaction| {
            core.describe_prepared_in_txn_at(&a, &txn, &prepared, Some(snap), &mut |_| {})
        };
        // (i) スナップショットでは互換、最新では非互換。
        recreate_sv(&core, &mut o, "BIGINT");
        let snap = core.begin_read_txn().expect("snapshot");
        recreate_sv(&core, &mut o, "TEXT");
        let shown = format!(
            "{:?}",
            at(&snap)
                .unwrap_or_else(|e| panic!("in_txn={in_txn}: (i) {} {e}", e.wire_code()))
                .expect("columns")
        );
        assert!(
            shown.contains("BigInt") && !shown.contains("Text"),
            "in_txn={in_txn}: {shown}"
        );
        let err = core
            .describe_prepared_in_txn(&a, &txn, &prepared)
            .expect_err("latest is incompatible");
        assert_eq!(err.wire_code(), "0A000", "in_txn={in_txn}: (i) latest");
        // (ii) スナップショットでは非互換、最新では互換。
        recreate_sv(&core, &mut o, "TEXT");
        let snap = core.begin_read_txn().expect("snapshot");
        recreate_sv(&core, &mut o, "BIGINT");
        let err = at(&snap).expect_err("incompatible at the snapshot");
        assert_eq!(err.wire_code(), "0A000", "in_txn={in_txn}: (ii)");
        let shown = format!(
            "{:?}",
            core.describe_prepared_in_txn(&a, &txn, &prepared)
                .unwrap_or_else(|e| panic!("in_txn={in_txn}: (ii) latest {} {e}", e.wire_code()))
                .expect("columns")
        );
        assert!(shown.contains("BigInt"), "in_txn={in_txn}: {shown}");
        ok(&core, "t1", &mut o, "DROP TABLE s.v");
        if in_txn {
            core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "ROLLBACK")
                .expect("rollback");
        }
    }
}

/// 静的な `EXPLAIN` の Describe(S) も、再解決と権限の判定を入口が開く 1 つの最新スナップショットで行う
/// （Issue #3565）。スナップショットに `s.v` が無ければ `public.v`（SELECT あり）に解決して通り、最新で作られた
/// SELECT の無い `s.v` には解決しない。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 判定の時点（Issue #3561）
#[test]
fn static_explain_describe_reads_one_snapshot() {
    let (core, _g, mut o, mut a, prepared) =
        plan_describe_fixture("sacl_explain_one_snap", "EXPLAIN SELECT n FROM v");
    for in_txn in [false, true] {
        let mut txn = core.new_session_transaction();
        if in_txn {
            core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "BEGIN")
                .expect("begin");
        }
        let snap = core.begin_read_txn().expect("snapshot");
        // 最新では alice に SELECT の無い `s.v` が `public.v` の前に現れる。
        ok(
            &core,
            "t1",
            &mut o,
            "CREATE TABLE s.v (embedding VECTOR(2), n BIGINT)",
        );
        let shown = format!(
            "{:?}",
            core.describe_prepared_in_txn_at(&a, &txn, &prepared, Some(&snap), &mut |_| {})
                .unwrap_or_else(|e| panic!("in_txn={in_txn}: at snapshot {} {e}", e.wire_code()))
                .expect("columns")
        );
        assert!(shown.contains("QUERY PLAN"), "in_txn={in_txn}: {shown}");
        let err = core
            .describe_prepared_in_txn(&a, &txn, &prepared)
            .expect_err("no select on s.v at latest");
        assert_eq!(err.wire_code(), "42501", "in_txn={in_txn}: latest");
        ok(&core, "t1", &mut o, "DROP TABLE s.v");
        if in_txn {
            core.execute_sql_in_txn(&ctx("t1"), &mut a, &mut txn, "ROLLBACK")
                .expect("rollback");
        }
    }
}

/// カーソル文の Describe(S) の入口は、DDL を積んだ Tx でも、付与のある主体を共有 write txn の ACL で判定して通す
/// （Issue #4343。拒否は主体に依らない後続のゲートが担う）。
#[test]
fn cursor_describe_follows_the_txn_acl_after_ddl() {
    let (core, _g, mut o, mut a) = fixture("sacl_cursor_desc_ddl");
    ok(&core, "t1", &mut o, "GRANT USAGE ON SCHEMA s TO alice");
    assert!(a.bind_resolution_tenant("t1"));
    let prepared = core
        .parse_sql_prepared_with_declared_in_session(
            &a,
            "DECLARE c CURSOR FOR SELECT id, name FROM s.t",
            &[],
        )
        .expect("parse");
    let mut txn = core.new_session_transaction();
    core.execute_sql_in_txn(&ctx("t1"), &mut o, &mut txn, "BEGIN")
        .expect("begin");
    core.recheck_prepared_privileges_for_describe_in_txn(
        &a,
        &txn,
        &prepared,
        &prepared.dummy_parsed,
    )
    .expect("no ddl yet");
    core.execute_sql_in_txn(
        &ctx("t1"),
        &mut o,
        &mut txn,
        "CREATE TABLE s.x1 (id BIGINT)",
    )
    .expect("ddl");
    assert!(txn.has_ddl());
    core.recheck_prepared_privileges_for_describe_in_txn(
        &a,
        &txn,
        &prepared,
        &prepared.dummy_parsed,
    )
    .expect("granted subject after ddl");
}

/// USAGE の無い主体は、DDL を積んだ Tx のカーソル Describe(S) でも DDL の無い Tx と同じ `42501` になる（Issue #4343）。
/// 文は USAGE のある間に Parse しておく（USAGE の無い主体の Parse は、それだけで拒否される）。
#[test]
fn cursor_describe_after_ddl_denies_an_unprivileged_subject() {
    let (core, _g, mut o, mut a) = fixture("sacl_cursor_desc_ddl_nopriv");
    assert!(a.bind_resolution_tenant("t1"));
    let declare = "DECLARE c CURSOR FOR SELECT id, name FROM s.t";
    let denied = core
        .parse_sql_prepared_with_declared_in_session(&a, declare, &[])
        .map(|_| ())
        .expect_err("parse without usage");
    assert_eq!(denied.wire_code(), "42501");
    let prepared = parse_then_lose_usage(&core, &mut o, &a, declare);
    let mut txn = core.new_session_transaction();
    core.execute_sql_in_txn(&ctx("t1"), &mut o, &mut txn, "BEGIN")
        .expect("begin");
    let e = core
        .recheck_prepared_privileges_for_describe_in_txn(
            &a,
            &txn,
            &prepared,
            &prepared.dummy_parsed,
        )
        .expect_err("no privilege without ddl");
    assert_eq!(e.wire_code(), "42501", "control: no ddl");
    core.execute_sql_in_txn(
        &ctx("t1"),
        &mut o,
        &mut txn,
        "CREATE TABLE s.x1 (id BIGINT)",
    )
    .expect("ddl");
    assert!(txn.has_ddl());
    let e = core
        .recheck_prepared_privileges_for_describe_in_txn(
            &a,
            &txn,
            &prepared,
            &prepared.dummy_parsed,
        )
        .expect_err("still denied after ddl");
    assert_eq!(e.wire_code(), "42501");
}
