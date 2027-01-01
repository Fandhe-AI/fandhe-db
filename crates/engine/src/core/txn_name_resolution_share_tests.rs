//! 共有 write txn 上の名前解決が、内部表の走査・存在確認（`list_tables` の全件走査）を 1 回の名前解決の
//! 中で共有することの単体テスト（Issue #3706・SQL-80 のポインタ。#3633・#3673 の対象外の残り）。
//!
//! 対象は 3 経路。(a) 重ね見の `non_table_relation_keys_split_in_txn`（内部表 3 つの存在確認を 1 回にする）、
//! (b) 修飾名の SCHEMA 解決（`parse_sql_prepared_for_tenant_impl` の `Writer`・`ResolvedTokens::resolve_in_txn`）、
//! (c) ENUM 内部表の存在確認（`TableExistenceCache` への一本化）。計数器は engine 内部の `#[cfg(test)]` 限定のため、
//! 結合テストではなく lib 内のここに置く。回数の値は変更前の実測と並べて
//! `docs/design/explicit-transaction.md` の #3706 の節に記録している。

use super::{failed_parse_gate, EngineCore, PathSnap};
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::mode::SessionState;
use crate::storage::read_source::{ExistenceCachedWriteTxn, TableExistenceCache};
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

fn owner() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    assert!(s.bind_resolution_tenant(TENANT));
    s
}

fn run(core: &EngineCore, s: &mut SessionState, sql: &str) {
    let ctx = PolicyContext::with_visibilities(TENANT, [Visibility::Public, Visibility::Private])
        .expect("tenant");
    core.execute_sql_in_session(&ctx, s, sql)
        .unwrap_or_else(|e| panic!("{sql}: {} {e}", e.wire_code()));
}

/// `list_tables` の呼び出し回数を数えながら `f` を走らせる。
fn counted<T>(f: impl FnOnce() -> T) -> (usize, T) {
    let before = write_txn_list_tables_count();
    let out = f();
    (write_txn_list_tables_count() - before, out)
}

// ---- (a) 重ね見の非表の関係のキーの走査 ----

fn sorted(set: &std::collections::HashSet<String>) -> Vec<String> {
    let mut v: Vec<String> = set.iter().cloned().collect();
    v.sort();
    v
}

/// 内部表が 1 つも無い write txn では、`list_tables` は 1 回で、表を作らず、空の集合を返す。
#[test]
fn keys_scan_without_internal_tables_lists_once_and_creates_nothing() {
    let (core, _g) = new_core("share-keys-none");
    let wt = core.storage.begin_write_txn().expect("write txn");
    let (n, r) = counted(|| crate::catalog::non_table_relation_keys_split_in_txn(&wt));
    let (keys, seqs) = r.expect("scan");
    assert_eq!(n, 1);
    assert!(keys.is_empty() && seqs.is_empty());
    for name in ["views", "materialized_views", "sequences"] {
        assert!(!redb_table_exists(&wt, name, None).expect("list"), "{name}");
    }
}

/// 内部表が 1 つだけ・3 つ・SCHEMA 配下のキーつきのどれでも、走査は 1 回で、集合は総称版と一致する。
#[test]
fn keys_scan_lists_once_and_matches_the_generic_scan() {
    let (core, _g) = new_core("share-keys-some");
    let mut s = owner();
    run(&core, &mut s, "CREATE TABLE a (id BIGINT)");
    run(&core, &mut s, "CREATE VIEW v AS SELECT id FROM a");
    let check = |core: &EngineCore| {
        let wt = core.storage.begin_write_txn().expect("write txn");
        let (n, r) = counted(|| crate::catalog::non_table_relation_keys_split_in_txn(&wt));
        let (keys, seqs) = r.expect("scan");
        assert_eq!(
            n, 1,
            "one list_tables regardless of how many internal tables exist"
        );
        let (gkeys, gseqs) =
            crate::catalog::non_table_relation_keys_split_in(&*wt).expect("generic scan");
        assert_eq!(sorted(&keys), sorted(&gkeys));
        assert_eq!(sorted(&seqs), sorted(&gseqs));
        assert!(!keys.is_empty());
    };
    // VIEWS だけ。
    check(&core);
    // VIEWS・MATERIALIZED_VIEWS・SEQUENCES の 3 表。
    run(
        &core,
        &mut s,
        "CREATE MATERIALIZED VIEW mv AS SELECT id FROM a",
    );
    run(&core, &mut s, "CREATE SEQUENCE sq");
    check(&core);
    // SCHEMA 配下のキー（`#<id>.<name>`）と SEQUENCE。
    run(&core, &mut s, "CREATE SCHEMA s1");
    run(&core, &mut s, "CREATE SEQUENCE s1.sq2");
    run(&core, &mut s, "CREATE TABLE s1.a2 (id BIGINT)");
    run(&core, &mut s, "CREATE VIEW s1.v2 AS SELECT id FROM s1.a2");
    check(&core);
    let wt = core.storage.begin_write_txn().expect("write txn");
    let (keys, seqs) = crate::catalog::non_table_relation_keys_split_in_txn(&wt).expect("scan");
    assert!(keys.iter().any(|k| k == "v") && keys.iter().any(|k| k == "mv"));
    assert!(seqs.iter().any(|k| k == "sq"));
    assert!(keys.iter().any(|k| k.starts_with('#')) && seqs.iter().any(|k| k.starts_with('#')));
}

/// 新しい走査でも、ビュー・SEQUENCE の各反復の確認点で中断できる。
#[test]
fn keys_scan_is_interruptible_at_both_sites() {
    use crate::interrupt::{InterruptReason, InterruptScope};
    let (core, _g) = new_core("share-keys-interrupt");
    let mut s = owner();
    run(&core, &mut s, "CREATE TABLE a (id BIGINT)");
    run(&core, &mut s, "CREATE VIEW v AS SELECT id FROM a");
    let fired = || -> Vec<&'static str> {
        crate::interrupt::take_site_log()
            .iter()
            .filter(|r| r.3)
            .map(|r| r.0)
            .collect()
    };
    {
        let wt = core.storage.begin_write_txn().expect("write txn");
        let _ = crate::interrupt::take_site_log();
        let mut calls = 0u32;
        let _scope = InterruptScope::install(Box::new(move || {
            calls += 1;
            (calls == 1).then_some(InterruptReason::UserCancel)
        }));
        let err = crate::catalog::non_table_relation_keys_split_in_txn(&wt).expect_err("cancel");
        assert!(
            matches!(err, crate::catalog::CatalogError::Interrupted(_)),
            "{err:?}"
        );
        assert_eq!(fired().first().copied(), Some("non_table_keys_views"));
    }
    run(&core, &mut s, "DROP VIEW v");
    run(&core, &mut s, "CREATE SEQUENCE sq");
    let wt = core.storage.begin_write_txn().expect("write txn");
    let _ = crate::interrupt::take_site_log();
    let mut calls = 0u32;
    let _scope = InterruptScope::install(Box::new(move || {
        calls += 1;
        (calls == 1).then_some(InterruptReason::UserCancel)
    }));
    let err = crate::catalog::non_table_relation_keys_split_in_txn(&wt).expect_err("cancel");
    assert!(
        matches!(err, crate::catalog::CatalogError::Interrupted(_)),
        "{err:?}"
    );
    assert_eq!(fired().first().copied(), Some("non_table_keys_sequences"));
}

// ---- (b) 修飾名の SCHEMA 解決 ----

fn qualified_select(n: usize) -> String {
    let rels: Vec<String> = (1..=n).map(|i| format!("s{i:02}.t")).collect();
    format!("SELECT * FROM {}", rels.join(", "))
}

fn schema_fixture(tag: &str) -> (EngineCore, CleanupGuard, SessionState) {
    let (core, g) = new_core(tag);
    let mut s = owner();
    for i in 1..=32 {
        run(&core, &mut s, &format!("CREATE SCHEMA s{i:02}"));
    }
    (core, g, s)
}

/// 共有 write txn の Parse の結果の表現と `list_tables` の回数。
fn parse_in_writer(
    core: &EngineCore,
    s: &SessionState,
    sql: &str,
) -> (usize, Result<String, &'static str>) {
    let wt = core.storage.begin_write_txn().expect("write txn");
    let trace = failed_parse_gate::ParseTrace::default();
    let (n, r) = counted(|| {
        core.parse_sql_prepared_for_tenant_in_session(
            sql,
            &[],
            s,
            Some(PathSnap::Writer(&wt)),
            None,
            &trace,
        )
    });
    (
        n,
        r.map(|p| format!("{:?}", p.tokens))
            .map_err(|e| e.wire_code()),
    )
}

fn parse_in_read(core: &EngineCore, s: &SessionState, sql: &str) -> Result<String, &'static str> {
    let rt = core.begin_read_txn().expect("read txn");
    let trace = failed_parse_gate::ParseTrace::default();
    core.parse_sql_prepared_for_tenant_in_session(
        sql,
        &[],
        s,
        Some(PathSnap::Read(&rt)),
        None,
        &trace,
    )
    .map(|p| format!("{:?}", p.tokens))
    .map_err(|e| e.wire_code())
}

/// 修飾名が 1 個でも 32 個でも、Parse の `list_tables` は等しく、定数回に収まり、結果は確定済みスナップショットと一致する。
#[test]
fn qualified_names_in_writer_parse_do_not_scale_with_name_count() {
    let (core, _g, s) = schema_fixture("share-parse-count");
    let (one, r1) = parse_in_writer(&core, &s, &qualified_select(1));
    let (many, r32) = parse_in_writer(&core, &s, &qualified_select(32));
    assert_eq!(one, many, "1 name: {one}, 32 names: {many}");
    assert_eq!(many, 1, "only the SCHEMAS existence check is listed");
    assert_eq!(r1, parse_in_read(&core, &s, &qualified_select(1)));
    assert_eq!(r32, parse_in_read(&core, &s, &qualified_select(32)));
}

/// 修飾名の解決と `search_path` の解決が同じ SCHEMAS の存在確認を共有する（`search_path` が SCHEMA を含む場合も同じ）。
#[test]
fn qualified_names_and_search_path_share_the_schemas_check() {
    let (core, _g, mut s) = schema_fixture("share-parse-path");
    run(&core, &mut s, "SET search_path TO s01, s02, public");
    run(&core, &mut s, "CREATE TABLE s01.u (id BIGINT)");
    let one_sql = "SELECT * FROM s05.t, u";
    let many_sql = format!(
        "SELECT * FROM {}, u",
        (1..=32)
            .map(|i| format!("s{i:02}.t"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let (n1, r1) = parse_in_writer(&core, &s, one_sql);
    let (n32, r32) = parse_in_writer(&core, &s, &many_sql);
    assert_eq!(n1, n32, "1 name: {n1}, 32 names: {n32}");
    assert!(n1 <= 3, "bounded by the internal tables: {n1}");
    assert_eq!(r1, parse_in_read(&core, &s, one_sql));
    assert_eq!(r32, parse_in_read(&core, &s, &many_sql));
}

/// `ResolvedTokens::resolve_in_txn` は総称関数のため、書き込み Tx から呼ぶ側が `ExistenceCachedWriteTxn` で包めば、
/// 修飾名の数によらず走査は同じ回数で、結果は確定済みスナップショットと一致する。
#[test]
fn resolve_in_txn_wrapped_in_cache_does_not_scale_with_name_count() {
    use crate::sql::relation_name::ResolvedTokens;
    let (core, _g, s) = schema_fixture("share-resolve-in-txn");
    let rt = core.begin_read_txn().expect("read txn");
    let mut counts = Vec::new();
    for n in [1usize, 32] {
        let tokens = crate::sql::lexer::tokenize(&qualified_select(n)).expect("tokenize");
        let wt = core.storage.begin_write_txn().expect("write txn");
        let cache = TableExistenceCache::default();
        let (calls, got) = counted(|| {
            ResolvedTokens::resolve_in_txn(
                &ExistenceCachedWriteTxn::new(&wt, &cache),
                TENANT,
                &s,
                &tokens,
            )
        });
        let got = got.expect("resolve");
        let want = ResolvedTokens::resolve_in_txn(&rt, TENANT, &s, &tokens).expect("resolve read");
        assert_eq!(got.tokens(), want.tokens());
        counts.push(calls);
    }
    assert_eq!(counts[0], counts[1], "{counts:?}");
    assert_eq!(counts[0], 1, "{counts:?}");
}

// ---- (c) ENUM 内部表の存在確認 ----

/// `get_enum_type_in_shared_txn` は同じキャッシュを渡せば走査 1 回、別のキャッシュなら呼び出しごとに走査する。
#[test]
fn enum_type_lookup_shares_the_existence_check_through_the_cache() {
    let (core, _g) = new_core("share-enum-cache");
    core.storage
        .create_enum_type("mood", vec!["a".to_string()])
        .expect("type");
    let wt = core.storage.begin_write_txn().expect("write txn");
    let shared = TableExistenceCache::default();
    let (n, _) = counted(|| {
        for _ in 0..5 {
            Storage::get_enum_type_in_shared_txn(&wt, &shared, "mood").expect("get");
        }
    });
    assert_eq!(n, 1);
    let (n, _) = counted(|| {
        for _ in 0..5 {
            let fresh = TableExistenceCache::default();
            Storage::get_enum_type_in_shared_txn(&wt, &fresh, "mood").expect("get");
        }
    });
    assert_eq!(n, 5);
}

/// 型名と SCHEMA の解決が混ざる文でも、ENUM・SCHEMAS・ACL・OWNERS の各内部表の存在確認は 1 つのキャッシュで
/// 1 回ずつ（合計で 4 回以下）になり、型名の数にも `search_path` の長さにも比例しない。
#[test]
fn search_path_lookup_in_writer_shares_one_cache_across_enum_and_schema_checks() {
    let (core, _g) = new_core("share-enum-path");
    let mut s = owner();
    for i in 1..=4 {
        run(&core, &mut s, &format!("CREATE SCHEMA s{i}"));
    }
    for i in 1..=32 {
        run(
            &core,
            &mut s,
            &format!("CREATE TYPE s3.t{i:02} AS ENUM ('a')"),
        );
    }
    run(&core, &mut s, "SET search_path TO s1, s2, s3, s4, public");
    let count = |n: usize| {
        let cols: Vec<String> = (1..=n).map(|i| format!("c{i} t{i:02}")).collect();
        let tokens = crate::sql::lexer::tokenize(&format!("CREATE TABLE x ({})", cols.join(", ")))
            .expect("tokenize");
        let wt = core.storage.begin_write_txn().expect("write txn");
        let (calls, r) = counted(|| {
            core.with_search_path_lookup_src(TENANT, &s, Some(PathSnap::Writer(&wt)), None, |l| {
                crate::sql::search_path::resolve_statement_refs(&s, &tokens, &[], l)
            })
        });
        assert_eq!(r.expect("resolve").rewrites.len(), n + 1);
        calls
    };
    let (one, many) = (count(1), count(32));
    assert_eq!(one, many);
    assert!(many <= 4, "{many}");
}
