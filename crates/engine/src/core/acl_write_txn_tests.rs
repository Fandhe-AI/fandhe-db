//! ACL ゲートの読み取り元（`AclSource`）を write txn にしたときの判定の単体テスト（SQL-80・SQL-40・Issue #3752）。
//!
//! 許可リストを通さず、ゲートを直接呼ぶ。同じ Tx の write txn に積んだ GRANT・REVOKE が、`Writer` では
//! 直後の判定に現れ、`Latest`・`Snapshot`（確定済み）では従来どおりであることを固定する。

use super::EngineCore;
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::mode::SessionState;
use crate::sql::privilege_gate::read::{
    require_read_privileges, AclSource, ParsedScope, ReadRequirement,
};
use crate::sql::transaction::SessionTransaction;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

pub(super) const TENANT: &str = "t1";

pub(super) fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

/// 運用者権限（DDL 可・所有者相当）で、ロール `id` を束縛したセッション。
pub(super) fn operator(id: u64) -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    s.bind_role_ids(id, id);
    s
}

/// ACL で判定される非所有者のセッション。
pub(super) fn member(id: u64) -> SessionState {
    let mut s = SessionState::default();
    s.bind_role_ids(id, id);
    s
}

pub(super) const ALICE: u64 = 1;
pub(super) const BOB: u64 = 2;

/// 各テナントに alice（所有者）・bob・carol・grp を作り、表 `docs`・SCHEMA `s`（配下の表 `s.t`）・SEQUENCE `q`・
/// 関数 `fn1` を確定させた DB。ロール ID は作成順（1..=4）。
pub(super) fn fixture_for(tenants: &[&str], tag: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(tag);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    // ロール ID は全テナントで通し番号（テナントごとに 4 つ）。i 番目のテナントの alice は `4*i + 1`。
    for (i, t) in tenants.iter().enumerate() {
        let mut op = SessionState::default();
        op.allow_ddl();
        for r in ["alice", "bob", "carol", "grp"] {
            run(&core, t, &mut op, &format!("CREATE ROLE {r}"));
        }
        let mut a = operator(4 * i as u64 + 1);
        // 表・SEQUENCE・関数の名前はテナントをまたいで共有されるため、最初のテナントだけが作る。
        let shared: &[&str] = if i == 0 {
            &[
                "CREATE TABLE docs (a TEXT, b TEXT)",
                "CREATE SEQUENCE q",
                "CREATE FUNCTION fn1() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$",
            ]
        } else {
            &[]
        };
        for sql in shared
            .iter()
            .chain(["CREATE SCHEMA s", "CREATE TABLE s.t (a TEXT)"].iter())
        {
            run(&core, t, &mut a, sql);
        }
    }
    (core, guard)
}

pub(super) fn fixture(tag: &str) -> (EngineCore, CleanupGuard) {
    fixture_for(&[TENANT], tag)
}

pub(super) fn run(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) {
    if let Err(e) = core.execute_sql_in_session(&ctx(tenant), s, sql) {
        panic!("{sql} must succeed: {} {e}", e.wire_code());
    }
}

/// Tx を開いて `sqls` を順に流す（途中の失敗は panic）。
pub(super) fn open_txn<'e>(
    core: &'e EngineCore,
    tenant: &str,
    s: &mut SessionState,
    sqls: &[&str],
) -> SessionTransaction<'e> {
    let mut txn = core.new_session_transaction();
    exec(core, tenant, s, &mut txn, "BEGIN");
    for sql in sqls {
        exec(core, tenant, s, &mut txn, sql);
    }
    txn
}

pub(super) fn exec<'a>(
    core: &'a EngineCore,
    tenant: &str,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) {
    if let Err(e) = core.execute_sql_in_txn(&ctx(tenant), s, txn, sql) {
        panic!("{sql} must succeed: {} {e}", e.wire_code());
    }
}

/// 表・ビューの読み取りのゲートを `src` で直接呼ぶ。SCHEMA の解決器は `src` と同じ読み取り元にそろえる。
pub(super) fn gate(
    core: &EngineCore,
    who: &SessionState,
    src: AclSource<'_>,
    req: ReadRequirement,
    sql: &str,
    parsed: &[String],
) -> Result<(), SqlSurfaceError> {
    gate_in(core, TENANT, who, src, req, sql, parsed)
}

pub(super) fn gate_in(
    core: &EngineCore,
    tenant: &str,
    who: &SessionState,
    src: AclSource<'_>,
    req: ReadRequirement,
    sql: &str,
    parsed: &[String],
) -> Result<(), SqlSurfaceError> {
    let tokens = crate::sql::lexer::tokenize(sql).expect("tokenize");
    let c = ctx(tenant);
    let writer = match src {
        AclSource::Writer(w) => Some(w),
        _ => None,
    };
    let resolver = core.schema_resolver_for_src(&c, who, writer);
    require_read_privileges(
        &core.storage,
        tenant,
        who,
        &mut crate::sql::privilege_gate::read::GateTokens::new(tokens, Some(&resolver)),
        req,
        ParsedScope {
            acl_src: src,
            parsed_relations: parsed,
            expanded: &[],
        },
    )
    .map(drop)
}

pub(super) fn code(r: Result<(), SqlSurfaceError>) -> &'static str {
    match r {
        Ok(()) => "ok",
        Err(e) => e.wire_code(),
    }
}

pub(super) const SELECT: ReadRequirement = ReadRequirement::Select;

/// Writer の結果が `in_txn`、確定済み（Latest・Snapshot）の結果が `committed`。
pub(super) fn assert_flip(
    core: &EngineCore,
    txn: &SessionTransaction<'_>,
    who: &SessionState,
    req: ReadRequirement,
    sql: &str,
    committed: &str,
    in_txn: &str,
) {
    let w = txn.write_txn().expect("writer");
    let snap = txn.read_snapshot().expect("snapshot");
    assert_eq!(
        code(gate(core, who, AclSource::Writer(w), req, sql, &[])),
        in_txn,
        "{sql}: writer"
    );
    assert_eq!(
        code(gate(core, who, AclSource::Latest, req, sql, &[])),
        committed,
        "{sql}: latest"
    );
    assert_eq!(
        code(gate(core, who, AclSource::Snapshot(snap), req, sql, &[])),
        committed,
        "{sql}: snapshot"
    );
}

/// GRANT 直後は Writer だけ許可、確定後に REVOKE を積むと Writer だけ拒否。
fn check_grant_revoke(
    tag: &str,
    sql: &str,
    req: ReadRequirement,
    grant: &str,
    revoke: &str,
    who: u64,
) {
    let (core, _g) = fixture(tag);
    let mut a = operator(ALICE);
    let who = member(who);
    assert_eq!(
        code(gate(&core, &who, AclSource::Latest, req, sql, &[])),
        "42501"
    );
    let mut txn = open_txn(&core, TENANT, &mut a, &[grant]);
    assert_flip(&core, &txn, &who, req, sql, "42501", "ok");
    exec(&core, TENANT, &mut a, &mut txn, "COMMIT");
    assert_eq!(
        code(gate(&core, &who, AclSource::Latest, req, sql, &[])),
        "ok"
    );
    let mut txn = open_txn(&core, TENANT, &mut a, &[revoke]);
    assert_flip(&core, &txn, &who, req, sql, "ok", "42501");
    exec(&core, TENANT, &mut a, &mut txn, "ROLLBACK");
    assert_eq!(
        code(gate(&core, &who, AclSource::Latest, req, sql, &[])),
        "ok"
    );
}

#[test]
fn table_select_grant_and_revoke_are_visible_to_writer_only() {
    check_grant_revoke(
        "aclw_table",
        "SELECT * FROM docs",
        SELECT,
        "GRANT SELECT ON docs TO bob",
        "REVOKE SELECT ON docs FROM bob",
        BOB,
    );
}

#[test]
fn column_select_grant_and_revoke_are_visible_to_writer_only() {
    check_grant_revoke(
        "aclw_column",
        "SELECT a FROM docs",
        ReadRequirement::SelectPrecise,
        "GRANT SELECT (a) ON docs TO bob",
        "REVOKE SELECT (a) ON docs FROM bob",
        BOB,
    );
}

#[test]
fn public_grant_and_revoke_are_visible_to_writer_only() {
    check_grant_revoke(
        "aclw_public",
        "SELECT * FROM docs",
        SELECT,
        "GRANT SELECT ON docs TO PUBLIC",
        "REVOKE SELECT ON docs FROM PUBLIC",
        BOB,
    );
}

#[test]
fn role_inherited_grant_is_visible_to_writer_only() {
    let (core, _g) = fixture("aclw_role");
    let mut a = operator(ALICE);
    run(&core, TENANT, &mut a, "GRANT SELECT ON docs TO grp");
    let bob = member(BOB);
    let sql = "SELECT * FROM docs";
    let txn = open_txn(&core, TENANT, &mut a, &["GRANT grp TO bob"]);
    assert_flip(&core, &txn, &bob, SELECT, sql, "42501", "ok");
    drop(txn);
    run(&core, TENANT, &mut a, "GRANT grp TO bob");
    let txn = open_txn(&core, TENANT, &mut a, &["REVOKE grp FROM bob"]);
    assert_flip(&core, &txn, &bob, SELECT, sql, "ok", "42501");
}

/// 解決 → USAGE → 権限の順。SCHEMA の USAGE が無ければ表の権限があっても `42501`。
#[test]
fn schema_usage_is_read_from_the_writer_and_precedes_table_privilege() {
    let (core, _g) = fixture("aclw_schema");
    let mut a = operator(ALICE);
    run(&core, TENANT, &mut a, "GRANT SELECT ON s.t TO bob");
    let bob = member(BOB);
    let sql = "SELECT * FROM s.t";
    let txn = open_txn(&core, TENANT, &mut a, &["GRANT USAGE ON SCHEMA s TO bob"]);
    assert_flip(&core, &txn, &bob, SELECT, sql, "42501", "ok");
    let w = txn.write_txn().expect("writer");
    let id = crate::catalog::namespace::schema_id_in_txn(w, TENANT, "s")
        .expect("lookup")
        .expect("schema");
    let snap = txn.read_snapshot().expect("snapshot");
    assert!(core
        .check_schema_usage_for_in_txn(w, TENANT, &bob, id)
        .is_ok());
    assert!(core
        .check_schema_usage_for_in_txn(snap, TENANT, &bob, id)
        .is_err());
}

#[test]
fn sequence_privileges_are_read_from_the_writer() {
    use crate::catalog::privilege::sequence_privileges_in_txn;
    let (core, _g) = fixture("aclw_seq");
    let mut a = operator(ALICE);
    let txn = open_txn(&core, TENANT, &mut a, &["GRANT USAGE ON SEQUENCE q TO bob"]);
    let w = txn.write_txn().expect("writer");
    let id = crate::catalog::sequence::sequence_definition_in_txn(w, "q")
        .expect("def")
        .expect("exists")
        .id;
    let in_txn = sequence_privileges_in_txn(w, TENANT, id, &[BOB]).expect("writer");
    let committed = core
        .storage
        .sequence_privileges(TENANT, id, &[BOB])
        .expect("latest");
    assert_ne!(in_txn, 0);
    assert_eq!(committed, 0);
}

/// 関数 EXECUTE の拒否集合（`function_acl_scope_src`）が読み取り元ごとの内容になる。
#[test]
fn function_execute_is_read_from_the_writer() {
    let (core, _g) = fixture("aclw_fn");
    let mut a = operator(ALICE);
    run(
        &core,
        TENANT,
        &mut a,
        "REVOKE EXECUTE ON FUNCTION fn1 FROM PUBLIC",
    );
    let mut bob = member(BOB);
    core.load_session_udfs(&ctx(TENANT), &mut bob)
        .expect("load");
    let allowed = |src: AclSource<'_>| {
        let scope = core
            .function_acl_scope_src(&ctx(TENANT), &bob, src)
            .expect("scope")
            .expect("active");
        let r = crate::sql::object_privilege::check_execute("fn1").is_ok();
        drop(scope);
        r
    };
    let mut txn = open_txn(
        &core,
        TENANT,
        &mut a,
        &["GRANT EXECUTE ON FUNCTION fn1 TO bob"],
    );
    {
        let w = txn.write_txn().expect("writer");
        assert!(allowed(AclSource::Writer(w)));
        assert!(!allowed(AclSource::Latest));
        assert!(!allowed(AclSource::Snapshot(
            txn.read_snapshot().expect("snapshot")
        )));
    }
    exec(&core, TENANT, &mut a, &mut txn, "COMMIT");
    assert!(allowed(AclSource::Latest));
    let txn = open_txn(
        &core,
        TENANT,
        &mut a,
        &["REVOKE EXECUTE ON FUNCTION fn1 FROM bob"],
    );
    let w = txn.write_txn().expect("writer");
    assert!(!allowed(AclSource::Writer(w)));
    assert!(allowed(AclSource::Latest));
}

/// 同じ Tx で DROP した表・ロールは Writer で不在・拒否になり、確定済みの「在る」へ落ちない（fail-closed）。
#[test]
fn dropped_in_the_same_tx_is_denied_on_the_writer() {
    let (core, _g) = fixture("aclw_dropped");
    let mut a = operator(ALICE);
    run(&core, TENANT, &mut a, "GRANT SELECT ON docs TO bob");
    let bob = member(BOB);
    let sql = "SELECT * FROM docs";
    let parsed = ["docs".to_string()];
    let txn = open_txn(&core, TENANT, &mut a, &["DROP TABLE docs"]);
    let w = txn.write_txn().expect("writer");
    assert_eq!(
        code(gate(
            &core,
            &bob,
            AclSource::Writer(w),
            SELECT,
            sql,
            &parsed
        )),
        "42P01"
    );
    assert_eq!(
        code(gate(&core, &bob, AclSource::Latest, SELECT, sql, &parsed)),
        "ok"
    );
    drop(txn);
}

/// 同じ Tx で作った表の所有者・既定権限を Writer で判定する。確定済みでは表が不在。
#[test]
fn table_created_in_the_same_tx_is_judged_with_owner_and_default_acl() {
    let (core, _g) = fixture("aclw_created");
    let mut a = operator(ALICE);
    run(
        &core,
        TENANT,
        &mut a,
        "ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO bob",
    );
    let bob = member(BOB);
    let carol = member(3);
    let sql = "SELECT * FROM t2";
    let parsed = ["t2".to_string()];
    let txn = open_txn(&core, TENANT, &mut a, &["CREATE TABLE t2 (a TEXT)"]);
    let w = txn.write_txn().expect("writer");
    let on = |who: &SessionState, src| code(gate(&core, who, src, SELECT, sql, &parsed));
    assert_eq!(on(&bob, AclSource::Writer(w)), "ok");
    assert_eq!(on(&carol, AclSource::Writer(w)), "42501");
    assert_eq!(on(&bob, AclSource::Latest), "42P01");
}

/// 静的な EXPLAIN・`USING PLAN` では `Snapshot` だけ `Latest` へ落とし、`Writer` は保つ。
#[test]
fn acl_source_for_keeps_the_writer_for_static_explain() {
    let (core, _g) = fixture("aclw_explain");
    let mut a = operator(ALICE);
    let txn = open_txn(&core, TENANT, &mut a, &["GRANT SELECT ON docs TO bob"]);
    let w = txn.write_txn();
    let snap = txn.read_snapshot().expect("snapshot");
    let parsed = core.parse_sql("EXPLAIN SELECT * FROM docs").expect("parse");
    assert!(matches!(
        EngineCore::acl_source_for(&parsed, AclSource::Snapshot(snap)),
        AclSource::Latest
    ));
    if let Some(w) = w {
        assert!(matches!(
            EngineCore::acl_source_for(&parsed, AclSource::Writer(w)),
            AclSource::Writer(_)
        ));
    }
}
