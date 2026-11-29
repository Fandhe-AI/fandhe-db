//! 共有 write txn 上の search_path の SCHEMA 解決（`sid`・`usage`）が、内部表（SCHEMAS・ACL・OWNERS）の
//! 存在確認（`list_tables` の全件走査）を 1 回の名前解決の中で共有することの単体テスト
//! （Issue #3673・SQL-80 のポインタ）。
//!
//! 呼び出し元は `EngineCore::with_search_path_lookup_src` の `PathSnap::Writer` の腕。計数器は engine 内部の
//! `#[cfg(test)]` 限定のため、結合テストではなく lib 内のここに置く。判定の同値性は確定済みスナップショット
//! （`PathSnap::Read`）の解決結果との一致で固定する。

use super::{EngineCore, PathSnap};
use crate::catalog::role::{RoleAttributes, RoleDef};
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::mode::SessionState;
use crate::storage::table_listing::{redb_table_exists, write_txn_list_tables_count};
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

const TENANT: &str = "t1";

fn new_core(tag: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(tag);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        guard,
    )
}

fn mk_role(core: &EngineCore, name: &str) -> u64 {
    core.storage
        .create_role(
            TENANT,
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

fn bound(id: u64, owner: bool) -> SessionState {
    let mut s = SessionState::default();
    s.bind_role_ids(id, id);
    if owner {
        s.allow_ddl();
    }
    s
}

fn run(core: &EngineCore, s: &mut SessionState, sql: &str) {
    let ctx = PolicyContext::with_visibilities(TENANT, [Visibility::Public, Visibility::Private])
        .expect("tenant");
    core.execute_sql_in_session(&ctx, s, sql)
        .unwrap_or_else(|e| panic!("{sql}: {} {e}", e.wire_code()));
}

fn path_sql(n: usize) -> String {
    let mut names: Vec<String> = (1..=n).map(|i| format!("s{i:02}")).collect();
    names.push("public".to_string());
    format!("SET search_path TO {}", names.join(", "))
}

/// s01..s32 を作り、うち先頭 `granted` 個の USAGE を alice へ付与する。(core, guard, owner, alice) を返す。
fn fixture(tag: &str, granted: usize) -> (EngineCore, CleanupGuard, SessionState, SessionState) {
    let (core, g) = new_core(tag);
    let owner_id = mk_role(&core, "owner");
    let alice_id = mk_role(&core, "alice");
    let mut owner = bound(owner_id, true);
    run(&core, &mut owner, "CREATE TABLE t (id BIGINT)");
    for i in 1..=32 {
        run(&core, &mut owner, &format!("CREATE SCHEMA s{i:02}"));
        if i <= granted {
            run(
                &core,
                &mut owner,
                &format!("GRANT USAGE ON SCHEMA s{i:02} TO alice"),
            );
        }
    }
    (core, g, owner, bound(alice_id, false))
}

/// 共有 write txn で `sql` を解決し、(`list_tables` 回数の差分, 結果の表現) を返す。
fn resolve_in_writer(
    core: &EngineCore,
    s: &SessionState,
    sql: &str,
) -> (usize, Result<String, &'static str>) {
    let tokens = crate::sql::lexer::tokenize(sql).expect("tokenize");
    let wt = core.storage.begin_write_txn().expect("write txn");
    let before = write_txn_list_tables_count();
    let r = core.with_search_path_lookup_src(TENANT, s, Some(PathSnap::Writer(&wt)), None, |l| {
        crate::sql::search_path::resolve_statement_refs(s, &tokens, &[], l)
    });
    let n = write_txn_list_tables_count() - before;
    (
        n,
        r.map(|r| format!("{:?}", r.rewrites))
            .map_err(|e| e.wire_code()),
    )
}

/// 確定済みスナップショットでの同じ解決の結果の表現。
fn resolve_in_read(core: &EngineCore, s: &SessionState, sql: &str) -> Result<String, &'static str> {
    let tokens = crate::sql::lexer::tokenize(sql).expect("tokenize");
    let rt = core.begin_read_txn().expect("read txn");
    core.with_search_path_lookup_src(TENANT, s, Some(PathSnap::Read(&rt)), None, |l| {
        crate::sql::search_path::resolve_statement_refs(s, &tokens, &[], l)
    })
    .map(|r| format!("{:?}", r.rewrites))
    .map_err(|e| e.wire_code())
}

/// 束縛した非所有者の解決で、走査回数が path 長に比例しない。
#[test]
fn list_tables_count_does_not_scale_with_search_path_length() {
    let (core, _g, _o, mut alice) = fixture("schema-path-count", 32);
    run(&core, &mut alice, &path_sql(1));
    let (one, r1) = resolve_in_writer(&core, &alice, "SELECT * FROM t");
    run(&core, &mut alice, &path_sql(32));
    let (many, r32) = resolve_in_writer(&core, &alice, "SELECT * FROM t");
    assert!(r1.is_ok() && r32.is_ok());
    assert_eq!(
        one, many,
        "list_tables calls must not grow with path length (1: {one}, 32: {many})"
    );
    assert!(many <= 3, "bounded by the internal tables: {many}");
}

/// 所有者相当（USAGE を引かない）でも path 長に比例しない。
#[test]
fn list_tables_count_is_constant_for_owner_like_session() {
    let (core, _g, mut owner, _a) = fixture("schema-path-owner", 0);
    run(&core, &mut owner, &path_sql(1));
    let (one, _) = resolve_in_writer(&core, &owner, "SELECT * FROM t");
    run(&core, &mut owner, &path_sql(32));
    let (many, _) = resolve_in_writer(&core, &owner, "SELECT * FROM t");
    assert_eq!(one, many, "1: {one}, 32: {many}");
}

/// USAGE の無い要素の飛ばし・作成先の `42501`・不在 SCHEMA の飛ばしが、確定済みスナップショットと一致する。
#[test]
fn writer_resolution_matches_snapshot_resolution() {
    // s01..s03 だけ USAGE を付与する。
    let (core, _g, _o, mut alice) = fixture("schema-path-equiv", 3);
    run(
        &core,
        &mut alice,
        "SET search_path TO s09, s02, nope, public",
    );
    for sql in ["SELECT * FROM t", "CREATE TABLE x (id BIGINT)"] {
        let (_, w) = resolve_in_writer(&core, &alice, sql);
        assert_eq!(w, resolve_in_read(&core, &alice, sql), "{sql}");
    }
    // 作成先の先頭に USAGE が無い場合（解決の段では書き換えを見送る。拒否は実行側）と、有る場合の書き換え。
    run(&core, &mut alice, "SET search_path TO s09, public");
    let (_, w) = resolve_in_writer(&core, &alice, "CREATE TABLE x (id BIGINT)");
    assert_eq!(
        w,
        resolve_in_read(&core, &alice, "CREATE TABLE x (id BIGINT)")
    );
    run(&core, &mut alice, "SET search_path TO s01, public");
    let (_, w) = resolve_in_writer(&core, &alice, "CREATE TABLE x (id BIGINT)");
    assert_eq!(
        w,
        resolve_in_read(&core, &alice, "CREATE TABLE x (id BIGINT)")
    );
    // USAGE の無い要素は飛ばされ、public の表へ解決される。
    let (_, w) = resolve_in_writer(&core, &alice, "SELECT * FROM t");
    assert_eq!(w, resolve_in_read(&core, &alice, "SELECT * FROM t"));
}

/// 解決の前後で比較する、内部表の存在の一覧（ACL・OWNERS・SCHEMAS の物理表名）。
fn internal_tables_present(wt: &redb::WriteTransaction) -> Vec<bool> {
    use redb::TableHandle;
    [
        crate::catalog::privilege::ACL_TABLE.name(),
        crate::catalog::privilege::owner::OWNERS_TABLE.name(),
        crate::catalog::namespace::SCHEMAS_TABLE.name(),
    ]
    .iter()
    .map(|n| redb_table_exists(wt, n, None).expect("list"))
    .collect()
}

/// 内部表が無い DB でも、解決の前後で内部表の有無が変わらない（作成の副作用なし）。
#[test]
fn missing_internal_tables_are_not_created() {
    let (core, _g) = new_core("schema-path-missing");
    let alice_id = mk_role(&core, "alice");
    let mut alice = bound(alice_id, false);
    run(&core, &mut alice, "SET search_path TO s01, public");
    let tokens = crate::sql::lexer::tokenize("SELECT * FROM t").expect("tokenize");
    let wt = core.storage.begin_write_txn().expect("write txn");
    let before = internal_tables_present(&wt);
    let _ =
        core.with_search_path_lookup_src(TENANT, &alice, Some(PathSnap::Writer(&wt)), None, |l| {
            crate::sql::search_path::resolve_statement_refs(&alice, &tokens, &[], l)
        });
    assert_eq!(
        before,
        internal_tables_present(&wt),
        "no internal table may be created"
    );
}
