//! 要素つき `CREATE SCHEMA` の準備（権限・所有者・要素の名前解決）が、確定済みカタログのほかに共有 write txn も
//! 読み取り元にできること（Issue #3820・SQL-80 のポインタ。設計記録: `docs/design/explicit-transaction.md`
//! 「#3820 の実装記録」）の単体テスト。
//!
//! 本番の呼び出し元は `None`（確定済み）だけで、write txn の経路は DDL 済みの Tx の受理を結線する後続
//! （#3701 の子）が使う土台。ここでは `txn.write_txn()` を直接渡して固定する。テストは commit せず、
//! Tx は破棄で終える。

use super::{PreparedElement, SchemaElementKind};
use crate::core::{EngineCore, ParsedSql};
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::allowlist::{SqlSurfaceError, ValidatedCreateSchema};
use crate::sql::mode::SessionState;
use crate::sql::transaction::SessionTransaction;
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

fn ddl_session() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    s
}

fn auto(core: &EngineCore, tenant: &str, sql: &str) {
    let mut s = ddl_session();
    auto_with(core, tenant, &mut s, sql);
}

fn auto_with(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) {
    core.execute_sql_in_session(&ctx(tenant), s, sql)
        .unwrap_or_else(|e| panic!("{sql}: {} {e}", e.wire_code()));
}

fn tx_ok<'e>(
    core: &'e EngineCore,
    tenant: &str,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'e>,
    sql: &str,
) {
    core.execute_sql_in_txn(&ctx(tenant), s, txn, sql)
        .unwrap_or_else(|e| panic!("{sql}: {} {e}", e.wire_code()));
}

/// 本番と同じ解析経路で要素つき `CREATE SCHEMA` を検証済みの文にする。
fn schema_stmt(core: &EngineCore, sql: &str) -> ValidatedCreateSchema {
    match core
        .parse_sql(sql)
        .unwrap_or_else(|e| panic!("parse {sql}: {e}"))
    {
        ParsedSql::CreateSchema(stmt) => stmt,
        _ => panic!("not a CREATE SCHEMA: {sql}"),
    }
}

type Prepared = Result<(Option<u64>, Vec<PreparedElement>), SqlSurfaceError>;

fn prepare(
    core: &EngineCore,
    tenant: &str,
    s: &SessionState,
    sql: &str,
    writer: Option<&redb::WriteTransaction>,
) -> Prepared {
    let stmt = schema_stmt(core, sql);
    core.prepare_create_schema_elements_src(&ctx(tenant), s, &stmt, writer)
}

/// 結果の同値比較用（SQLSTATE と文言）。
fn shape<T>(r: &Result<T, SqlSurfaceError>) -> Result<(), (&'static str, String)> {
    r.as_ref()
        .map(|_| ())
        .map_err(|e| (e.wire_code(), e.to_string()))
}

fn code<T>(r: &Result<T, SqlSurfaceError>) -> &'static str {
    match r {
        Ok(_) => "ok",
        Err(e) => e.wire_code(),
    }
}

fn tokens_of(r: Prepared) -> Vec<Vec<crate::sql::lexer::Token>> {
    r.expect("prepared")
        .1
        .into_iter()
        .map(|p| {
            assert_eq!(p.kind, SchemaElementKind::View);
            p.tokens
        })
        .collect()
}

const VIEW_OVER_B_T: &str = "CREATE SCHEMA x CREATE VIEW v AS SELECT * FROM b.t";

/// 同じ Tx で作った SCHEMA の修飾は write txn 側でだけ解決できる（確定済みでは `3F000`）。
#[test]
fn qualified_schema_created_in_the_txn_is_seen_only_by_the_writer() {
    let (core, _g) = new_core("se-src-schema");
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    tx_ok(&core, "alice", &mut s, &mut txn, "CREATE SCHEMA b");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "CREATE TABLE b.t (id BIGINT PRIMARY KEY)",
    );
    let w = txn.write_txn().expect("writer");
    assert_eq!(
        code(&prepare(&core, "alice", &s, VIEW_OVER_B_T, None)),
        "3F000"
    );
    let toks = tokens_of(prepare(&core, "alice", &s, VIEW_OVER_B_T, Some(w)));
    assert_eq!(toks.len(), 1);
}

/// 同じ Tx で作った表の見え方は読み取り元ではなく文の区間の重ね見が決める（準備は表を write txn から読まない）。
/// 重ね見の外では両方とも確定済みの `a.t`、重ね見の中では両方とも Tx の `public.t` に解決する。
#[test]
fn unqualified_table_created_in_the_txn_is_seen_through_the_overlay_only() {
    let (core, _g) = new_core("se-src-unqualified");
    auto(&core, "alice", "CREATE SCHEMA a");
    auto(&core, "alice", "CREATE TABLE a.t (id BIGINT PRIMARY KEY)");
    let mut s = ddl_session();
    auto_with(&core, "alice", &mut s, "SET search_path TO public, a");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "CREATE TABLE t (id BIGINT PRIMARY KEY)",
    );
    let w = txn.write_txn().expect("writer");
    let sql = "CREATE SCHEMA x CREATE VIEW v AS SELECT * FROM t";
    let outside = tokens_of(prepare(&core, "alice", &s, sql, None));
    assert_eq!(
        outside,
        tokens_of(prepare(&core, "alice", &s, sql, Some(w)))
    );
    {
        let _scope = crate::sql::txn_overlay::TxnCatalogOverlayScope::enter(
            &core.storage,
            &txn,
            &s,
            "SELECT * FROM t",
        )
        .expect("overlay")
        .expect("overlay active");
        let inside = tokens_of(prepare(&core, "alice", &s, sql, Some(w)));
        assert_ne!(outside, inside);
    }
}

// tracked: #3825
/// 同じ Tx で作ったロールを `AUTHORIZATION` に指定できるのは write txn 側だけ。
#[test]
fn authorization_role_created_in_the_txn_is_seen_only_by_the_writer() {
    let (core, _g) = new_core("se-src-role");
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    tx_ok(&core, "alice", &mut s, &mut txn, "CREATE ROLE r");
    let w = txn.write_txn().expect("writer");
    let sql = "CREATE SCHEMA x AUTHORIZATION r CREATE TABLE a (id BIGINT PRIMARY KEY)";
    let stmt = schema_stmt(&core, sql);
    let auth = stmt.authorization.as_ref();
    let committed =
        crate::sql::owner_ddl::resolve_schema_owner_src(&core.storage, None, "alice", &s, auth);
    assert_eq!(code(&committed), "42704");
    let in_txn =
        crate::sql::owner_ddl::resolve_schema_owner_src(&core.storage, Some(w), "alice", &s, auth);
    assert!(matches!(in_txn, Ok(Some(_))));
    // 統合入口: 確定済みでは不在、write txn では所有者が現在ロールでないため要素つきは拒否（昇格経路）。
    assert_eq!(code(&prepare(&core, "alice", &s, sql, None)), "42704");
    assert_eq!(code(&prepare(&core, "alice", &s, sql, Some(w))), "0A000");
}

/// Tx で足した列は準備の結果を変えない（準備は既存表の列定義を読まない）。
#[test]
fn added_column_does_not_change_the_preparation() {
    let (core, _g) = new_core("se-src-added-column");
    auto(&core, "alice", "CREATE TABLE t (id BIGINT PRIMARY KEY)");
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "ALTER TABLE t ADD COLUMN m BIGINT",
    );
    let w = txn.write_txn().expect("writer");
    let sql = "CREATE SCHEMA x CREATE VIEW v AS SELECT m FROM t";
    let committed = prepare(&core, "alice", &s, sql, None);
    let in_txn = prepare(&core, "alice", &s, sql, Some(w));
    assert_eq!(committed.expect("committed"), in_txn.expect("writer"));
}

/// DDL を積んでいない Tx では、両方の読み取り元の結果が同値になる（成功・失敗とも）。
#[test]
fn both_sources_agree_without_ddl_in_the_txn() {
    let (core, _g) = new_core("se-src-equivalence");
    auto(&core, "alice", "CREATE SCHEMA s");
    auto(&core, "alice", "CREATE TABLE s.t (id BIGINT PRIMARY KEY)");
    auto(&core, "alice", "CREATE SEQUENCE s.q");
    auto(&core, "alice", "CREATE TABLE p (id BIGINT PRIMARY KEY)");
    let cases = [
        "CREATE SCHEMA x CREATE VIEW v AS SELECT * FROM s.t",
        "CREATE SCHEMA x CREATE VIEW v AS SELECT * FROM p",
        "CREATE SCHEMA x CREATE TABLE a (id BIGINT PRIMARY KEY) CREATE VIEW v AS SELECT * FROM a",
        "CREATE SCHEMA x CREATE TABLE a (id BIGINT DEFAULT nextval('s.q'), PRIMARY KEY (id))",
        "CREATE SCHEMA x CREATE VIEW v AS SELECT * FROM nosuch.t",
        "CREATE SCHEMA x CREATE VIEW v AS SELECT * FROM missing",
        "CREATE SCHEMA x AUTHORIZATION nobody CREATE TABLE a (id BIGINT PRIMARY KEY)",
    ];
    let mut sessions = vec![ddl_session()];
    let mut hidden = ddl_session();
    auto_with(&core, "alice", &mut hidden, "SET search_path TO s");
    sessions.push(hidden);
    let mut temp = ddl_session();
    auto_with(
        &core,
        "alice",
        &mut temp,
        "CREATE TEMP TABLE tmpt (id BIGINT)",
    );
    sessions.push(temp);
    for (i, s) in sessions.iter_mut().enumerate() {
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", s, &mut txn, "BEGIN");
        txn.ensure_writer(&ctx("alice")).expect("writer");
        let w = txn.write_txn().expect("writer");
        let mut all = cases.to_vec();
        if i == 2 {
            all.push("CREATE SCHEMA x CREATE VIEW v AS SELECT * FROM tmpt");
        }
        for sql in all {
            let a = prepare(&core, "alice", s, sql, None);
            let b = prepare(&core, "alice", s, sql, Some(w));
            assert_eq!(shape(&a), shape(&b), "{sql}");
            if let (Ok(a), Ok(b)) = (a, b) {
                assert_eq!(a, b, "{sql}");
            }
        }
    }
}

/// 3 テナント: 他テナントの SCHEMA・表・ロールの有無は、どちらの読み取り元でも結果・文言を変えない。
#[test]
fn other_tenants_objects_do_not_change_the_result() {
    let (core, _g) = new_core("se-src-tenants");
    auto(&core, "bob", "CREATE SCHEMA s");
    auto(&core, "bob", "CREATE TABLE s.t (id BIGINT PRIMARY KEY)");
    auto(&core, "bob", "CREATE ROLE r");
    let s = ddl_session();
    let cases = [
        "CREATE SCHEMA x CREATE VIEW v AS SELECT * FROM s.t",
        "CREATE SCHEMA x AUTHORIZATION r CREATE TABLE a (id BIGINT PRIMARY KEY)",
    ];
    for tenant in ["alice", "carol"] {
        let mut ss = ddl_session();
        let mut txn = core.new_session_transaction();
        tx_ok(&core, tenant, &mut ss, &mut txn, "BEGIN");
        txn.ensure_writer(&ctx(tenant)).expect("writer");
        let w = txn.write_txn().expect("writer");
        for sql in cases {
            let a = prepare(&core, tenant, &s, sql, None);
            let b = prepare(&core, tenant, &s, sql, Some(w));
            assert_eq!(shape(&a), shape(&b), "{tenant}: {sql}");
            assert!(a.is_err(), "{tenant}: {sql}");
        }
    }
    // alice と carol で文言まで同じ（存在オラクルが無い）。
    let msgs = |tenant: &str| -> Vec<_> {
        cases
            .iter()
            .map(|sql| shape(&prepare(&core, tenant, &s, sql, None)))
            .collect()
    };
    assert_eq!(msgs("alice"), msgs("carol"));
}

/// alice の Tx で作った SCHEMA は、bob の確定済み準備に見えない。
#[test]
fn schema_created_in_the_txn_is_invisible_to_other_tenants() {
    let (core, _g) = new_core("se-src-tenant-txn");
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    tx_ok(&core, "alice", &mut s, &mut txn, "CREATE SCHEMA b");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "CREATE TABLE b.t (id BIGINT PRIMARY KEY)",
    );
    let s2 = ddl_session();
    assert_eq!(
        code(&prepare(&core, "bob", &s2, VIEW_OVER_B_T, None)),
        "3F000"
    );
}

// tracked: #3825
/// 本番の門は変わらない: DDL を積んだ Tx の要素つき `CREATE SCHEMA` は従来どおり固定文言の `0A000`。
#[test]
fn txn_after_ddl_still_rejects_schema_elements() {
    let (core, _g) = new_core("se-src-gate");
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "CREATE TABLE t (id BIGINT PRIMARY KEY)",
    );
    let err = core
        .execute_sql_in_txn(
            &ctx("alice"),
            &mut s,
            &mut txn,
            "CREATE SCHEMA x CREATE VIEW v AS SELECT * FROM t",
        )
        .expect_err("rejected");
    assert_eq!(err.wire_code(), "0A000");
    assert!(err
        .to_string()
        .contains("after DDL inside a transaction block"));
}
