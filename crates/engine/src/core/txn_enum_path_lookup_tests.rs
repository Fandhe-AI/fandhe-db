//! 共有 write txn 上の ENUM 型名の探索が、内部表の存在確認（`list_tables` の全件走査）を
//! 1 回の名前解決の中で共有することの単体テスト（Issue #3620・SQL-80 のポインタ）。
//!
//! 呼び出し元は `EngineCore::with_search_path_lookup_src`（Tx 内 `CREATE TABLE` の列型の解決）。
//! 計数器は engine 内部の `#[cfg(test)]` 限定のため、結合テストではなくここに置く。

use super::{EngineCore, PathSnap};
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

fn run(core: &EngineCore, s: &mut SessionState, sql: &str) {
    let ctx = PolicyContext::with_visibilities(TENANT, [Visibility::Public, Visibility::Private])
        .expect("tenant");
    core.execute_sql_in_session(&ctx, s, sql)
        .unwrap_or_else(|e| panic!("{sql}: {} {e}", e.wire_code()));
}

fn create_table_sql(n: usize) -> String {
    let cols: Vec<String> = (1..=n).map(|i| format!("c{i} t{i:02}")).collect();
    format!("CREATE TABLE x ({})", cols.join(", "))
}

/// 共有 write txn の読み取り源で `sql` の名前解決だけを行い、(`list_tables` 回数の差分, 書き換え数) を返す。
fn resolve_in_writer(core: &EngineCore, s: &SessionState, sql: &str) -> (usize, usize) {
    let tokens = crate::sql::lexer::tokenize(sql).expect("tokenize");
    let wt = core.storage.begin_write_txn().expect("write txn");
    let before = write_txn_list_tables_count();
    let r = core
        .with_search_path_lookup_src(TENANT, s, Some(PathSnap::Writer(&wt)), None, |l| {
            crate::sql::search_path::resolve_statement_refs(s, &tokens, &[], l)
        })
        .expect("resolve");
    (write_txn_list_tables_count() - before, r.rewrites.len())
}

fn fixture(tag: &str, types_in: &str) -> (EngineCore, CleanupGuard, SessionState) {
    let (core, g) = new_core(tag);
    let mut s = SessionState::default();
    s.allow_ddl();
    for i in 1..=4 {
        run(&core, &mut s, &format!("CREATE SCHEMA s{i}"));
    }
    for i in 1..=32 {
        run(
            &core,
            &mut s,
            &format!("CREATE TYPE {types_in}.t{i:02} AS ENUM ('a')"),
        );
    }
    run(&core, &mut s, "SET search_path TO s1, s2, s3, s4, public");
    (core, g, s)
}

/// 走査回数が型名（候補）の数に比例しない。`sid`・`usage` の走査は path 長に比例し型名数に依らない。
#[test]
fn list_tables_count_does_not_scale_with_type_name_count() {
    let (core, _g, s) = fixture("enum-path-count", "s3");
    let (one, rw1) = resolve_in_writer(&core, &s, &create_table_sql(1));
    let (many, rw32) = resolve_in_writer(&core, &s, &create_table_sql(32));
    // 書き換えは作成先の表名 `x`（先頭の SCHEMA）1 件 + 型名の数。
    assert_eq!(rw1, 2, "the schema-resident type is rewritten");
    assert_eq!(rw32, 33);
    assert_eq!(
        one, many,
        "list_tables calls must not grow with the number of type names (1 name: {one}, 32 names: {many})"
    );
}

/// ENUM 内部表が無い DB では、書き換えもエラーも無く、内部表を作らない（副作用なし）。
#[test]
fn missing_enum_table_resolves_without_creating_it() {
    let (core, _g) = new_core("enum-path-missing");
    let mut s = SessionState::default();
    s.allow_ddl();
    run(&core, &mut s, "CREATE SCHEMA s1");
    run(&core, &mut s, "SET search_path TO s1, public");
    let tokens = crate::sql::lexer::tokenize(&create_table_sql(3)).expect("tokenize");
    let wt = core.storage.begin_write_txn().expect("write txn");
    let r = core
        .with_search_path_lookup_src(TENANT, &s, Some(PathSnap::Writer(&wt)), None, |l| {
            crate::sql::search_path::resolve_statement_refs(&s, &tokens, &[], l)
        })
        .expect("resolve");
    assert_eq!(r.rewrites.len(), 1, "only the table name is rewritten");
    assert!(!redb_table_exists(&wt, "enum_types", None).expect("list"));
}

/// 型が public にあれば書き換えない（SCHEMA にある場合は上のテストで書き換わる。共有化で結果が変わらない）。
#[test]
fn public_type_is_not_rewritten() {
    let (core, _g, s) = fixture("enum-path-public", "public");
    let (_, rw) = resolve_in_writer(&core, &s, &create_table_sql(5));
    assert_eq!(rw, 1, "only the table name is rewritten");
}
