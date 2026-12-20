//! `UNION`／`UNION ALL`／`INTERSECT`／`EXCEPT`（Issue #929。ポインタ: SQL-29 (c)・
//! RLS-10 (b)・TASK-213）の結合テスト。
//!
//! `tests/sql25_offset.rs`・`tests/sql24_like_patterns.rs` と同じ流儀（実
//! `Storage` ＋ `CpuScalarProvider`、`unique_db_path`／`CleanupGuard`、
//! `EngineCore` を production 経路として使う）。各枝は単一テーブルの広域取得
//! （SQL-15）に限定する設計（`sql::set_op` モジュールドキュメント参照）。

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::row_codec::Value;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::QueryResult;
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

const DOCS: &str = "docs";
const OTHER: &str = "other_docs";

fn schema(name: &str) -> TableSchema {
    TableSchema::new(
        name,
        vec![
            ColumnDef::new("embedding", ColumnType::Vector(2), false),
            ColumnDef::new("lang", ColumnType::Text, false),
        ],
    )
}

fn int_schema(name: &str) -> TableSchema {
    TableSchema::new(
        name,
        vec![
            ColumnDef::new("embedding", ColumnType::Vector(2), false),
            ColumnDef::new("score", ColumnType::Integer, false),
        ],
    )
}

/// 裸の BOOLEAN 列参照（`WHERE flag`）の境界判定テスト専用のスキーマ。
fn flag_schema(name: &str) -> TableSchema {
    TableSchema::new(
        name,
        vec![
            ColumnDef::new("embedding", ColumnType::Vector(2), false),
            ColumnDef::new("lang", ColumnType::Text, false),
            ColumnDef::new("flag", ColumnType::Boolean, false),
        ],
    )
}

#[allow(clippy::too_many_arguments)]
fn insert_flag_row(
    storage: &Storage,
    table: &str,
    tenant_ctx: &PolicyContext,
    id: u64,
    lang: &str,
    flag: bool,
    visibility: Visibility,
) {
    let op_id = engine::recovery::required_op_id::OperationId::parse(&format!("seed-{table}-{id}"))
        .expect("valid operation_id");
    engine::tenant::insert_typed_row(
        storage,
        table,
        tenant_ctx,
        id,
        visibility,
        &[
            Value::Vector(vec![id as f32, 0.0]),
            Value::Text(lang.to_string()),
            Value::Bool(flag),
        ],
        &op_id,
    )
    .expect("insert row");
}

fn new_core(storage: Storage) -> EngineCore {
    EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn insert_row(
    storage: &Storage,
    table: &str,
    tenant_ctx: &PolicyContext,
    id: u64,
    lang: &str,
    visibility: Visibility,
) {
    let op_id = engine::recovery::required_op_id::OperationId::parse(&format!("seed-{table}-{id}"))
        .expect("valid operation_id");
    engine::tenant::insert_typed_row(
        storage,
        table,
        tenant_ctx,
        id,
        visibility,
        &[
            Value::Vector(vec![id as f32, 0.0]),
            Value::Text(lang.to_string()),
        ],
        &op_id,
    )
    .expect("insert row");
}

fn expect_query(outcome: SqlOutcome) -> QueryResult {
    match outcome {
        SqlOutcome::Query(result) => result,
        other => panic!("expected SqlOutcome::Query, got {other:?}"),
    }
}

fn run(core: &EngineCore, tenant: &str, sql: &str) -> QueryResult {
    let mut session = SessionState::default();
    expect_query(
        core.execute_sql_in_session(&ctx(tenant), &mut session, sql)
            .unwrap_or_else(|e| panic!("query should succeed: sql={sql:?} err={e:?}")),
    )
}

fn run_err(core: &EngineCore, tenant: &str, sql: &str) -> SqlSurfaceError {
    let mut session = SessionState::default();
    match core.execute_sql_in_session(&ctx(tenant), &mut session, sql) {
        Ok(outcome) => panic!("expected error, got {outcome:?}"),
        Err(e) => e,
    }
}

fn langs(result: &QueryResult) -> Vec<String> {
    result
        .rows
        .iter()
        .map(|r| match &r.cells[0] {
            engine::sql::exec::Cell::Text(s) => s.clone(),
            other => panic!("expected Text cell, got {other:?}"),
        })
        .collect()
}

fn seeded_two_tables() -> (Storage, std::path::PathBuf) {
    let path = unique_db_path("set-op-basic");
    let storage = Storage::open(&path).expect("open storage");
    storage.create_table(&schema(DOCS)).expect("create docs");
    storage
        .create_table(&schema(OTHER))
        .expect("create other_docs");
    let tenant_ctx = ctx("tenant-a");
    insert_row(&storage, DOCS, &tenant_ctx, 1, "ja", Visibility::Public);
    insert_row(&storage, DOCS, &tenant_ctx, 2, "en", Visibility::Public);
    insert_row(&storage, DOCS, &tenant_ctx, 3, "ja", Visibility::Public);
    insert_row(&storage, OTHER, &tenant_ctx, 10, "en", Visibility::Public);
    insert_row(&storage, OTHER, &tenant_ctx, 11, "fr", Visibility::Public);
    (storage, path)
}

// ---------- 意味論 ----------

#[test]
fn union_all_concatenates_without_dedup() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);

    let result = run(
        &core,
        "tenant-a",
        "SELECT lang FROM docs UNION ALL SELECT lang FROM other_docs",
    );
    let mut got = langs(&result);
    got.sort();
    let mut want = vec!["ja", "en", "ja", "en", "fr"]
        .into_iter()
        .map(String::from)
        .collect::<Vec<_>>();
    want.sort();
    assert_eq!(
        got, want,
        "UNION ALL must keep every row, duplicates included"
    );
}

#[test]
fn union_deduplicates_rows() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);

    let result = run(
        &core,
        "tenant-a",
        "SELECT lang FROM docs UNION SELECT lang FROM other_docs",
    );
    let mut got = langs(&result);
    got.sort();
    assert_eq!(
        got,
        vec!["en".to_string(), "fr".to_string(), "ja".to_string()],
        "UNION must remove duplicate rows across both branches"
    );
}

#[test]
fn intersect_keeps_only_rows_present_on_both_sides() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);

    let result = run(
        &core,
        "tenant-a",
        "SELECT lang FROM docs INTERSECT SELECT lang FROM other_docs",
    );
    assert_eq!(langs(&result), vec!["en".to_string()]);
}

#[test]
fn except_keeps_only_left_rows_absent_from_right() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);

    let result = run(
        &core,
        "tenant-a",
        "SELECT lang FROM docs EXCEPT SELECT lang FROM other_docs",
    );
    let mut got = langs(&result);
    got.sort();
    assert_eq!(got, vec!["ja".to_string()]);
}

// ---------- 優先順位（INTERSECT は UNION/EXCEPT より高い優先順位で左結合） ----------

#[test]
fn intersect_binds_tighter_than_union() {
    let path = unique_db_path("set-op-precedence");
    let storage = Storage::open(&path).expect("open storage");
    let _guard = CleanupGuard(path);
    storage.create_table(&schema("a")).expect("create a");
    storage.create_table(&schema("b")).expect("create b");
    storage.create_table(&schema("c")).expect("create c");
    let tenant_ctx = ctx("tenant-a");
    // a = {a}, b = {b}, c = {b}
    // 正しい優先順位の結果（`A UNION (B INTERSECT C)` = {a} ∪ ({b}∩{b}) = {a,b}）と、
    // `UNION`／`INTERSECT` を同一優先順位に平坦化した結果（`(A UNION B) INTERSECT C`
    // = {a,b} ∩ {b} = {b}）が異なる fixture にして、平坦化の回帰を検出できるようにする。
    insert_row(&storage, "a", &tenant_ctx, 1, "a", Visibility::Public);
    insert_row(&storage, "b", &tenant_ctx, 2, "b", Visibility::Public);
    insert_row(&storage, "c", &tenant_ctx, 3, "b", Visibility::Public);
    let core = new_core(storage);

    // `A UNION B INTERSECT C` == `A UNION (B INTERSECT C)` == {a} UNION ({b} ∩ {b}) == {a,b}
    let result = run(
        &core,
        "tenant-a",
        "SELECT lang FROM a UNION SELECT lang FROM b INTERSECT SELECT lang FROM c",
    );
    let mut got = langs(&result);
    got.sort();
    assert_eq!(got, vec!["a".to_string(), "b".to_string()]);
}

#[test]
fn explicit_parens_change_result_vs_default_precedence() {
    let path = unique_db_path("set-op-precedence-parens");
    let storage = Storage::open(&path).expect("open storage");
    let _guard = CleanupGuard(path);
    storage.create_table(&schema("a")).expect("create a");
    storage.create_table(&schema("b")).expect("create b");
    storage.create_table(&schema("c")).expect("create c");
    let tenant_ctx = ctx("tenant-a");
    // a = {a}, b = {b}, c = {b}
    // デフォルト形（`A UNION (B INTERSECT C)`）と明示括弧形（`(A UNION B) INTERSECT C`）が
    // 異なる結果になる fixture（デフォルト = {a,b}、明示括弧 = {b}）にして、括弧の無視・
    // `INTERSECT` と `UNION` の同一優先順位への平坦化を検出できるようにする。
    insert_row(&storage, "a", &tenant_ctx, 1, "a", Visibility::Public);
    insert_row(&storage, "b", &tenant_ctx, 2, "b", Visibility::Public);
    insert_row(&storage, "c", &tenant_ctx, 3, "b", Visibility::Public);
    let core = new_core(storage);

    // デフォルト（左結合・INTERSECT が高優先）: A UNION (B INTERSECT C)
    //   = {a} UNION ({b} ∩ {b}) = {a} UNION {b} = {a,b}
    let default_form = run(
        &core,
        "tenant-a",
        "SELECT lang FROM a UNION SELECT lang FROM b INTERSECT SELECT lang FROM c",
    );
    let mut default_got = langs(&default_form);
    default_got.sort();
    assert_eq!(default_got, vec!["a".to_string(), "b".to_string()]);

    // 明示括弧: (A UNION B) INTERSECT C = {a,b} ∩ {b} = {b}
    let parenthesized = run(
        &core,
        "tenant-a",
        "(SELECT lang FROM a UNION SELECT lang FROM b) INTERSECT SELECT lang FROM c",
    );
    let mut paren_got = langs(&parenthesized);
    paren_got.sort();
    assert_eq!(paren_got, vec!["b".to_string()]);
}

/// 演算子の右枝が丸括弧で囲まれた形（`UNION (SELECT ...)`）が
/// `set_operator_is_followed_by_branch` の `(` 先読み厳密化後も引き続き集合演算
/// として検出・実行されること。
#[test]
fn union_with_parenthesized_right_branch_is_detected_and_executed() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);
    let result = run(
        &core,
        "tenant-a",
        "SELECT lang FROM docs UNION (SELECT lang FROM other_docs)",
    );
    let mut got = langs(&result);
    got.sort();
    assert_eq!(
        got,
        vec!["en".to_string(), "fr".to_string(), "ja".to_string()]
    );
}

// ---------- 型整合（42804） ----------

#[test]
fn column_count_mismatch_is_datatype_mismatch() {
    let path = unique_db_path("set-op-column-count-mismatch");
    let storage = Storage::open(&path).expect("open storage");
    let _guard = CleanupGuard(path);
    storage.create_table(&schema(DOCS)).expect("create docs");
    let core = new_core(storage);

    let err = run_err(
        &core,
        "tenant-a",
        "SELECT lang FROM docs UNION SELECT lang, embedding FROM docs",
    );
    assert_eq!(err.wire_code(), "42804");
}

#[test]
fn column_type_mismatch_is_datatype_mismatch() {
    let path = unique_db_path("set-op-column-type-mismatch");
    let storage = Storage::open(&path).expect("open storage");
    let _guard = CleanupGuard(path);
    storage.create_table(&schema(DOCS)).expect("create docs");
    storage
        .create_table(&int_schema(OTHER))
        .expect("create other_docs");
    let core = new_core(storage);

    let err = run_err(
        &core,
        "tenant-a",
        "SELECT lang FROM docs UNION SELECT score FROM other_docs",
    );
    assert_eq!(err.wire_code(), "42804");
}

// ---------- VECTOR 列と重複除去の組（22000） ----------

#[test]
fn vector_column_with_union_is_rejected() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);

    let err = run_err(
        &core,
        "tenant-a",
        "SELECT embedding FROM docs UNION SELECT embedding FROM other_docs",
    );
    assert_eq!(err.wire_code(), "22000");
}

#[test]
fn vector_column_with_union_all_is_accepted() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);

    let result = run(
        &core,
        "tenant-a",
        "SELECT embedding FROM docs UNION ALL SELECT embedding FROM other_docs",
    );
    assert_eq!(result.rows.len(), 5);
}

// ---------- 構文拒否（42601） ----------

#[test]
fn intersect_all_keeps_min_multiplicity() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let tenant_ctx = ctx("tenant-a");
    // docs: ja,en,ja / other_docs: en,fr + ja x3 => ja は min(2,3)=2、en は min(1,1)=1。
    for id in 20..23 {
        insert_row(&storage, OTHER, &tenant_ctx, id, "ja", Visibility::Public);
    }
    let core = new_core(storage);
    let result = run(
        &core,
        "tenant-a",
        "SELECT lang FROM docs INTERSECT ALL SELECT lang FROM other_docs",
    );
    let mut got = langs(&result);
    got.sort();
    assert_eq!(got, vec!["en", "ja", "ja"]);
}

#[test]
fn intersect_all_multiplicity_ignores_other_tenants_rows() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    // tenant-b の非公開な同値重複行を大量に入れても tenant-a の多重度は変わらない。
    let other = ctx("tenant-b");
    for id in 100..110 {
        insert_row(&storage, DOCS, &other, id, "ja", Visibility::Private);
        insert_row(&storage, OTHER, &other, id, "ja", Visibility::Private);
    }
    let core = new_core(storage);
    let sql = "SELECT lang FROM docs INTERSECT ALL SELECT lang FROM other_docs";
    // tenant-a: docs {ja,en,ja} / other_docs {en,fr} => en のみ。
    assert_eq!(langs(&run(&core, "tenant-a", sql)), vec!["en"]);
}

#[test]
fn explicit_distinct_matches_default_set_operators() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);
    for (explicit, plain) in [
        ("UNION DISTINCT", "UNION"),
        ("INTERSECT DISTINCT", "INTERSECT"),
        ("EXCEPT DISTINCT", "EXCEPT"),
    ] {
        let a = run(
            &core,
            "tenant-a",
            &format!("SELECT lang FROM docs {explicit} SELECT lang FROM other_docs"),
        );
        let b = run(
            &core,
            "tenant-a",
            &format!("SELECT lang FROM docs {plain} SELECT lang FROM other_docs"),
        );
        assert_eq!(langs(&a), langs(&b), "{explicit}");
    }
}

#[test]
fn quantifier_followed_by_another_quantifier_is_rejected() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);
    for sql in [
        "SELECT lang FROM docs INTERSECT ALL DISTINCT SELECT lang FROM other_docs",
        "SELECT lang FROM docs INTERSECT ALL ALL SELECT lang FROM other_docs",
        "SELECT lang FROM docs UNION DISTINCT ALL SELECT lang FROM other_docs",
        "SELECT lang FROM docs EXCEPT ALL DISTINCT SELECT lang FROM other_docs",
        "SELECT lang FROM docs EXCEPT ALL ALL SELECT lang FROM other_docs",
        "SELECT lang FROM docs EXCEPT DISTINCT ALL SELECT lang FROM other_docs",
    ] {
        assert_eq!(
            run_err(&core, "tenant-a", sql).wire_code(),
            "42601",
            "{sql}"
        );
    }
}

#[test]
fn except_all_keeps_difference_multiplicity() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let tenant_ctx = ctx("tenant-a");
    let core = new_core(storage);
    // docs {ja,en,ja} / other_docs {en,fr}: en が相殺され、ja は 2 件とも残る（左の順序）。
    let sql = "SELECT lang FROM docs EXCEPT ALL SELECT lang FROM other_docs";
    assert_eq!(langs(&run(&core, "tenant-a", sql)), vec!["ja", "ja"]);
    // 右にだけ現れる fr は左右を入れ替えると残る。
    assert_eq!(
        langs(&run(
            &core,
            "tenant-a",
            "SELECT lang FROM other_docs EXCEPT ALL SELECT lang FROM docs"
        )),
        vec!["fr"]
    );
    // other_docs に ja を 1 件足すと、左の ja が 1 件だけ相殺される。
    let storage = core_storage_reseed(&tenant_ctx, 1);
    let core1 = new_core(storage.0);
    let _g1 = CleanupGuard(storage.1);
    assert_eq!(langs(&run(&core1, "tenant-a", sql)), vec!["ja"]);
    // 右の件数が左以上なら 0 件（ja x3 で ja も en も消える）。
    let storage = core_storage_reseed(&tenant_ctx, 3);
    let core3 = new_core(storage.0);
    let _g3 = CleanupGuard(storage.1);
    assert!(langs(&run(&core3, "tenant-a", sql)).is_empty());
}

/// `seeded_two_tables` に、other_docs へ ja を `extra` 件足したものを返す。
fn core_storage_reseed(tenant_ctx: &PolicyContext, extra: u64) -> (Storage, std::path::PathBuf) {
    let (storage, path) = seeded_two_tables();
    for id in 20..(20 + extra) {
        insert_row(&storage, OTHER, tenant_ctx, id, "ja", Visibility::Public);
    }
    (storage, path)
}

#[test]
fn except_all_multiplicity_ignores_other_tenants_rows() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let other = ctx("tenant-b");
    for id in 100..110 {
        insert_row(&storage, DOCS, &other, id, "ja", Visibility::Private);
        insert_row(&storage, OTHER, &other, id, "ja", Visibility::Private);
    }
    let core = new_core(storage);
    let sql = "SELECT lang FROM docs EXCEPT ALL SELECT lang FROM other_docs";
    assert_eq!(langs(&run(&core, "tenant-a", sql)), vec!["ja", "ja"]);
}

#[test]
fn except_all_chains_and_precedence() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);
    let sorted = |sql: &str| {
        let mut v = langs(&run(&core, "tenant-a", sql));
        v.sort();
        v
    };
    // 左結合: (docs EXCEPT ALL other_docs) EXCEPT docs => ja,ja から ja,ja を引いて 0 件。
    assert!(sorted(
        "SELECT lang FROM docs EXCEPT ALL SELECT lang FROM other_docs EXCEPT SELECT lang FROM docs"
    )
    .is_empty());
    // (docs UNION ALL other_docs) EXCEPT ALL docs => en,fr。
    assert_eq!(
        sorted("SELECT lang FROM docs UNION ALL SELECT lang FROM other_docs EXCEPT ALL SELECT lang FROM docs"),
        vec!["en", "fr"]
    );
    // INTERSECT が先に結合: docs EXCEPT ALL (other_docs INTERSECT docs) => ja,ja（en が相殺）。
    assert_eq!(
        sorted("SELECT lang FROM docs EXCEPT ALL SELECT lang FROM other_docs INTERSECT SELECT lang FROM docs"),
        vec!["ja", "ja"]
    );
    // 括弧で結果が変わる: docs EXCEPT ALL (other_docs UNION ALL docs) => 0 件。
    assert!(sorted(
        "SELECT lang FROM docs EXCEPT ALL (SELECT lang FROM other_docs UNION ALL SELECT lang FROM docs)"
    )
    .is_empty());
}

#[test]
fn except_all_with_limit_keeps_leading_row() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);
    let result = run(
        &core,
        "tenant-a",
        "SELECT lang FROM docs EXCEPT ALL SELECT lang FROM other_docs LIMIT 1",
    );
    assert_eq!(langs(&result), vec!["ja"]);
}

#[test]
fn vector_column_with_except_all_is_rejected() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);
    let err = run_err(
        &core,
        "tenant-a",
        "SELECT embedding FROM docs EXCEPT ALL SELECT embedding FROM other_docs",
    );
    assert_eq!(err.wire_code(), "22000");
}

#[test]
fn order_by_inside_branch_is_rejected() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);
    let err = run_err(
        &core,
        "tenant-a",
        "SELECT lang FROM docs ORDER BY lang UNION SELECT lang FROM other_docs",
    );
    assert_eq!(err.wire_code(), "42601");
}

#[test]
fn limit_inside_branch_is_rejected() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);
    let err = run_err(
        &core,
        "tenant-a",
        "SELECT lang FROM docs LIMIT 1 UNION SELECT lang FROM other_docs",
    );
    assert_eq!(err.wire_code(), "42601");
}

/// Issue #3270 レビュー対応: 括弧付き枝の select list の値サブクエリは束縛せず `42601`。
#[test]
fn scalar_subquery_in_limited_branch_is_rejected() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);
    let err = run_err(
        &core,
        "tenant-a",
        "(SELECT (SELECT lang FROM other_docs LIMIT 1) FROM docs LIMIT 1) \
         UNION ALL (SELECT lang FROM other_docs LIMIT 1)",
    );
    assert_eq!(err.wire_code(), "42601");
}

#[test]
fn bare_parenthesized_select_without_operator_is_rejected() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);
    let err = run_err(&core, "tenant-a", "(SELECT lang FROM docs)");
    assert_eq!(err.wire_code(), "42601");
}

// ---------- 上限（54000） ----------

#[test]
fn paren_nesting_depth_exceeding_limit_is_rejected() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);
    // 入れ子上限は 4。5 段のネストは `54000`。
    let sql = "((((SELECT lang FROM docs)))) UNION SELECT lang FROM other_docs";
    // 上の式は 4 段の入れ子（許可される）なのでまず成功を確認する。
    let _ = run(&core, "tenant-a", sql);

    let too_deep = "(((((SELECT lang FROM docs))))) UNION SELECT lang FROM other_docs";
    let err = run_err(&core, "tenant-a", too_deep);
    assert_eq!(err.wire_code(), "54000");
}

/// `looks_like_set_operation`（`starts_with_select_after_parens`）は演算子の右枝を包む
/// 括弧の個数に上限を設けず走査する。深い括弧でも集合演算として検出され、
/// `parse_set_primary` の入れ子上限検査（`54000`）に到達する（無関係な `42601` に
/// ならない）。ちょうど上限（4 段）は受理、上限+1（5 段）と大幅超過（20 段）は
/// いずれも `54000` になることを固定する。
#[test]
fn right_branch_paren_nesting_depth_exceeding_limit_is_rejected() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);

    // ちょうど上限（4 段）は受理される。
    let at_limit = "SELECT lang FROM docs UNION ((((SELECT lang FROM other_docs))))";
    let _ = run(&core, "tenant-a", at_limit);

    // 上限+1（5 段）は `54000`。
    let over_by_one = "SELECT lang FROM docs UNION (((((SELECT lang FROM other_docs)))))";
    let err = run_err(&core, "tenant-a", over_by_one);
    assert_eq!(err.wire_code(), "54000");

    // 大幅超過（20 段）でも同じ `54000`（検出側の走査に上限が無いことの確認）。
    let opens = "(".repeat(20);
    let closes = ")".repeat(20);
    let far_over_limit =
        format!("SELECT lang FROM docs UNION {opens}SELECT lang FROM other_docs{closes}");
    let err = run_err(&core, "tenant-a", &far_over_limit);
    assert_eq!(err.wire_code(), "54000");
}

/// 上と同じ「大幅超過」の文が Describe 経路でも同じ分類（`54000`）になる
/// ことを固定する（構造検証〔括弧入れ子上限〕は Execute／Describe の両方が
/// 共有する単一の構文解析段で完結するため、本来 Execute と分岐しようがない
/// ことの回帰防止）。
#[test]
fn right_branch_paren_nesting_depth_exceeding_limit_is_rejected_by_describe_too() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);

    let opens = "(".repeat(20);
    let closes = ")".repeat(20);
    let far_over_limit =
        format!("SELECT lang FROM docs UNION {opens}SELECT lang FROM other_docs{closes}");

    let exec_err = run_err(&core, "tenant-a", &far_over_limit);
    assert_eq!(exec_err.wire_code(), "54000");

    let describe_err = core
        .parse_sql(&far_over_limit)
        .expect_err("Describe path (shared parsing) must reject with the same classification");
    assert_eq!(describe_err.wire_code(), "54000");
}

/// 括弧走査に上限が無くても、UDF・組み込み関数の
/// 呼び出し形（`union(score)` 等）を集合演算と誤検出しない既存の保証は
/// 変わらないこと（`starts_with_select_after_parens` は呼び出し括弧の先が
/// `SELECT` に到達しない限り `false` のまま）。
#[test]
fn udf_call_form_is_still_not_misdetected_as_set_operation_after_paren_scan_change() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);
    let tenant_ctx = ctx("tenant-a");
    let mut session = SessionState::default();
    session.allow_ddl();
    core.execute_sql_in_session(
        &tenant_ctx,
        &mut session,
        "CREATE FUNCTION union(v) AS vec_norm(v)",
    )
    .expect("CREATE FUNCTION named union should succeed");

    // `union(...)` は呼び出し括弧の先が `SELECT` に到達しないため、深い
    // 括弧走査を導入した後も集合演算とは誤検出されず UDF 呼び出しとして
    // 実行される（従来どおり）。
    let outcome = core
        .execute_sql_in_session(
            &tenant_ctx,
            &mut session,
            "SELECT id, union(embedding) AS n FROM docs \
             ORDER BY embedding <=> '[3.0,4.0]' LIMIT 3",
        )
        .expect("SELECT calling a UDF named union should still succeed");
    let result = expect_query(outcome);
    assert_eq!(result.rows.len(), 3);
}

// ---------- 誤検出防止（UDF・列名・テーブル名としての union/intersect/except） ----------

/// `union`/`intersect`/`except` という名前の宣言的 UDF を `SELECT` リストで
/// 呼び出しても、集合演算の枝解析経路（`Computed` 投影項目を拒否する）へ誤って
/// 回されないこと（`set_operator_is_followed_by_branch` のドキュメンテーション
/// コメント参照）。
#[test]
fn udf_named_union_in_select_list_is_not_routed_to_set_operation() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);
    let tenant_ctx = ctx("tenant-a");
    let mut session = SessionState::default();
    session.allow_ddl();
    core.execute_sql_in_session(
        &tenant_ctx,
        &mut session,
        "CREATE FUNCTION union(v) AS vec_norm(v)",
    )
    .expect("CREATE FUNCTION named union should succeed");
    let outcome = core
        .execute_sql_in_session(
            &tenant_ctx,
            &mut session,
            "SELECT id, union(embedding) AS n FROM docs \
             ORDER BY embedding <=> '[3.0,4.0]' LIMIT 3",
        )
        .expect("SELECT calling a UDF named union should succeed");
    let result = expect_query(outcome);
    assert_eq!(result.rows.len(), 3);
}

/// 上と同じ回帰防止を `intersect`・`except` という UDF 名でも確認する。
#[test]
fn udf_named_intersect_and_except_in_select_list_is_not_routed_to_set_operation() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);
    let tenant_ctx = ctx("tenant-a");
    let mut session = SessionState::default();
    session.allow_ddl();
    core.execute_sql_in_session(
        &tenant_ctx,
        &mut session,
        "CREATE FUNCTION intersect(v) AS vec_norm(v)",
    )
    .expect("CREATE FUNCTION named intersect should succeed");
    core.execute_sql_in_session(
        &tenant_ctx,
        &mut session,
        "CREATE FUNCTION except(v) AS vec_norm(v)",
    )
    .expect("CREATE FUNCTION named except should succeed");

    let outcome = core
        .execute_sql_in_session(
            &tenant_ctx,
            &mut session,
            "SELECT id, intersect(embedding) AS a, except(embedding) AS b FROM docs \
             ORDER BY embedding <=> '[3.0,4.0]' LIMIT 3",
        )
        .expect("SELECT calling UDFs named intersect/except should succeed");
    let result = expect_query(outcome);
    assert_eq!(result.rows.len(), 3);
}

/// `union`/`intersect`/`except` という名前の UDF 呼び出しが `WHERE` 句にあっても
/// 集合演算の枝解析経路へ誤って回されないこと。
#[test]
fn udf_named_union_in_where_clause_is_not_routed_to_set_operation() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);
    let tenant_ctx = ctx("tenant-a");
    let mut session = SessionState::default();
    session.allow_ddl();
    core.execute_sql_in_session(
        &tenant_ctx,
        &mut session,
        "CREATE FUNCTION union(v) AS vec_norm(v)",
    )
    .expect("CREATE FUNCTION named union should succeed");
    let outcome = core
        .execute_sql_in_session(
            &tenant_ctx,
            &mut session,
            "SELECT id FROM docs WHERE union(embedding) > 0.0 \
             ORDER BY embedding <=> '[3.0,4.0]' LIMIT 3",
        )
        .expect("SELECT with a WHERE predicate calling a UDF named union should succeed");
    let _ = expect_query(outcome);
}

/// `union` を列名として使う通常の用法（列名・テーブル名としての互換性維持）が
/// 引き続き動くこと。
#[test]
fn column_named_union_is_still_usable_as_an_ordinary_identifier() {
    let path = unique_db_path("set-op-column-named-union");
    let storage = Storage::open(&path).expect("open storage");
    let _guard = CleanupGuard(path);
    let schema = TableSchema::new(
        "labels",
        vec![
            ColumnDef::new("embedding", ColumnType::Vector(2), false),
            ColumnDef::new("union", ColumnType::Text, false),
        ],
    );
    storage.create_table(&schema).expect("create labels");
    let tenant_ctx = ctx("tenant-a");
    engine::tenant::insert_typed_row(
        &storage,
        "labels",
        &tenant_ctx,
        1,
        Visibility::Public,
        &[Value::Vector(vec![1.0, 0.0]), Value::Text("x".to_string())],
        &engine::recovery::required_op_id::OperationId::parse("seed-labels-1")
            .expect("valid operation_id"),
    )
    .expect("insert row");
    let core = new_core(storage);

    let result = run(
        &core,
        "tenant-a",
        "SELECT union FROM labels WHERE union = 'x' LIMIT 10",
    );
    assert_eq!(result.rows.len(), 1);
}

// ---------- RLS（他テナントの不可視行が中間結果・重複除去・件数に影響しない） ----------

#[test]
fn rls_excludes_other_tenant_rows_from_union() {
    let path = unique_db_path("set-op-rls-union");
    let storage = Storage::open(&path).expect("open storage");
    let _guard = CleanupGuard(path);
    storage.create_table(&schema(DOCS)).expect("create docs");
    storage
        .create_table(&schema(OTHER))
        .expect("create other_docs");
    let tenant_a = ctx("tenant-a");
    let tenant_b = ctx("tenant-b");
    insert_row(&storage, DOCS, &tenant_a, 1, "ja", Visibility::Public);
    // 他テナントの private 行（不可視のはず）。
    insert_row(&storage, OTHER, &tenant_b, 2, "ja", Visibility::Private);
    insert_row(&storage, OTHER, &tenant_a, 3, "en", Visibility::Public);
    let core = new_core(storage);

    let result = run(
        &core,
        "tenant-a",
        "SELECT lang FROM docs UNION SELECT lang FROM other_docs",
    );
    let mut got = langs(&result);
    got.sort();
    // 他テナントの "ja" 行が重複除去の対象や結果件数に影響しないこと
    // （もし混入していれば "ja" は既に docs 側にあるため件数は変わらないが、
    // 追加のテナント境界検証として EXCEPT で不可視行の非存在を確認する）。
    assert_eq!(got, vec!["en".to_string(), "ja".to_string()]);

    // EXCEPT: 他テナントにしか存在しない値（"ja" は tenant-a 自身も持つため
    // 区別できない。tenant-b 専用の値で検証する）。
    let except_result = run(
        &core,
        "tenant-a",
        "SELECT lang FROM other_docs EXCEPT SELECT lang FROM docs",
    );
    // other_docs の可視行は tenant-a 視点で "en" のみ（tenant-b の "ja" は不可視）。
    // docs は "ja" のみなので EXCEPT 結果は "en"。
    assert_eq!(langs(&except_result), vec!["en".to_string()]);
}

#[test]
fn rls_visible_rows_are_independent_per_branch_for_intersect() {
    let path = unique_db_path("set-op-rls-intersect");
    let storage = Storage::open(&path).expect("open storage");
    let _guard = CleanupGuard(path);
    storage.create_table(&schema(DOCS)).expect("create docs");
    storage
        .create_table(&schema(OTHER))
        .expect("create other_docs");
    let tenant_a = ctx("tenant-a");
    let tenant_b = ctx("tenant-b");
    // tenant-b の private "fr" は tenant-a からは不可視。tenant-a 自身の "fr" は無い。
    insert_row(&storage, DOCS, &tenant_b, 1, "fr", Visibility::Private);
    insert_row(&storage, OTHER, &tenant_b, 2, "fr", Visibility::Private);
    insert_row(&storage, DOCS, &tenant_a, 3, "en", Visibility::Public);
    insert_row(&storage, OTHER, &tenant_a, 4, "en", Visibility::Public);
    let core = new_core(storage);

    let result = run(
        &core,
        "tenant-a",
        "SELECT lang FROM docs INTERSECT SELECT lang FROM other_docs",
    );
    // 他テナントの private "fr" が両側に存在していても、tenant-a からは不可視
    // なので INTERSECT の判定には一切現れない。
    assert_eq!(langs(&result), vec!["en".to_string()]);
}

// ---------- 全体 LIMIT ----------

#[test]
fn top_level_limit_truncates_result() {
    let path = unique_db_path("set-op-top-limit");
    let storage = Storage::open(&path).expect("open storage");
    let _guard = CleanupGuard(path);
    storage.create_table(&schema(DOCS)).expect("create docs");
    let tenant_ctx = ctx("tenant-a");
    for id in 1..=5u64 {
        insert_row(&storage, DOCS, &tenant_ctx, id, "ja", Visibility::Public);
    }
    let core = new_core(storage);

    let result = run(
        &core,
        "tenant-a",
        "SELECT lang FROM docs UNION ALL SELECT lang FROM docs LIMIT 3",
    );
    assert_eq!(result.rows.len(), 3);
}

// ---------- 枝数上限（54000） ----------

#[test]
fn max_branches_at_limit_succeeds_and_over_limit_is_rejected() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);

    // 枝数上限は 16（`sql::allowlist::MAX_SET_OP_BRANCHES`）。ちょうど 16 枝は
    // 成功し、17 枝は `54000` になることを両側で固定する。
    let branch = "SELECT lang FROM docs";
    let at_limit_sql = std::iter::repeat_n(branch, 16)
        .collect::<Vec<_>>()
        .join(" UNION ALL ");
    let result = run(&core, "tenant-a", &at_limit_sql);
    assert_eq!(
        result.rows.len(),
        16 * 3,
        "16 branches must all be evaluated"
    );

    let over_limit_sql = std::iter::repeat_n(branch, 17)
        .collect::<Vec<_>>()
        .join(" UNION ALL ");
    let err = run_err(&core, "tenant-a", &over_limit_sql);
    assert_eq!(err.wire_code(), "54000");
}

// ---------- 可視行数・合成結果行数の上限（54000） ----------

#[test]
fn branch_visible_rows_over_limit_is_rejected() {
    let path = unique_db_path("set-op-branch-row-limit");
    let storage = Storage::open(&path).expect("open storage");
    let _guard = CleanupGuard(path);
    storage.create_table(&schema("wide")).expect("create wide");
    storage.create_table(&schema(DOCS)).expect("create docs");
    let tenant_ctx = ctx("tenant-a");
    // 単一枝の可視行数上限（`MAX_SET_OP_ROWS` = `MAX_SEARCH_K` = 10000）を単独で
    // 超える枝を用意する（もう一方の枝は最小限）。
    for id in 1..=10_001u64 {
        insert_row(&storage, "wide", &tenant_ctx, id, "ja", Visibility::Public);
    }
    insert_row(&storage, DOCS, &tenant_ctx, 1, "en", Visibility::Public);
    let core = new_core(storage);

    let err = run_err(
        &core,
        "tenant-a",
        "SELECT lang FROM wide UNION ALL SELECT lang FROM docs",
    );
    assert_eq!(err.wire_code(), "54000");
}

#[test]
fn composed_result_rows_over_limit_is_rejected_even_if_each_branch_is_within_limit() {
    let path = unique_db_path("set-op-composed-row-limit");
    let storage = Storage::open(&path).expect("open storage");
    let _guard = CleanupGuard(path);
    storage.create_table(&schema(DOCS)).expect("create docs");
    let tenant_ctx = ctx("tenant-a");
    // 各枝は上限（10000）未満だが、`UNION ALL` で合成すると上限を超える
    // （5001 + 5001 = 10002 > 10000）。
    for id in 1..=5_001u64 {
        insert_row(&storage, DOCS, &tenant_ctx, id, "ja", Visibility::Public);
    }
    let core = new_core(storage);

    let err = run_err(
        &core,
        "tenant-a",
        "SELECT lang FROM docs UNION ALL SELECT lang FROM docs",
    );
    assert_eq!(err.wire_code(), "54000");
}

// ---------- ビューを指す枝（TABLE-18・SQL-23・TASK-205、Issue #909） ----------

#[test]
fn branch_from_view_matches_base_table_equivalent() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);

    let mut ddl_session = SessionState::default();
    ddl_session.allow_ddl();
    core.execute_sql_in_session(
        &ctx("tenant-a"),
        &mut ddl_session,
        "CREATE VIEW docs_view AS SELECT lang FROM docs",
    )
    .expect("create view should succeed");

    // ビューを枝に指定した場合と、ビューが指す基底テーブルを直接指定した場合
    // とで結果が一致すること（`sql::view::resolve_from` による畳み込みが
    // 集合演算の枝でも `Statement::Scan` と同じ経路を通ることの確認）。
    let via_view = run(
        &core,
        "tenant-a",
        "SELECT lang FROM docs_view UNION SELECT lang FROM other_docs",
    );
    let via_base = run(
        &core,
        "tenant-a",
        "SELECT lang FROM docs UNION SELECT lang FROM other_docs",
    );
    let mut via_view_sorted = langs(&via_view);
    via_view_sorted.sort();
    let mut via_base_sorted = langs(&via_base);
    via_base_sorted.sort();
    assert_eq!(via_view_sorted, via_base_sorted);
}

#[test]
fn aggregate_branch_from_simple_view_folds_to_base_table() {
    use engine::sql::exec::Cell;
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);

    let mut ddl_session = SessionState::default();
    ddl_session.allow_ddl();
    core.execute_sql_in_session(
        &ctx("tenant-a"),
        &mut ddl_session,
        "CREATE VIEW docs_view AS SELECT lang FROM docs",
    )
    .expect("create view should succeed");

    // 集計形の枝でも単純形ビューは基底テーブルへ畳み込まれる（Issue #1191。
    // 通常の集計 SELECT と同じ `resolve_from` 経路）。
    let via_view = run(
        &core,
        "tenant-a",
        "SELECT COUNT(*) FROM docs_view UNION ALL SELECT COUNT(*) FROM other_docs",
    );
    let via_base = run(
        &core,
        "tenant-a",
        "SELECT COUNT(*) FROM docs UNION ALL SELECT COUNT(*) FROM other_docs",
    );
    assert_eq!(cells_of(&via_view), cells_of(&via_base));
    assert_eq!(cells_of(&via_view)[0], vec![Cell::Integer(3)]);

    // 存在しない relation は従来どおり 42P01。
    let err = run_err(
        &core,
        "tenant-a",
        "SELECT COUNT(*) FROM no_such_rel UNION ALL SELECT COUNT(*) FROM docs",
    );
    assert_eq!(err.wire_code(), "42P01");
}

// ---------- Describe（拡張クエリプロトコル） ----------

#[test]
fn describe_matches_execute_columns() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);
    let sql = "SELECT lang FROM docs UNION SELECT lang FROM other_docs";

    let describe_session = SessionState::default();
    let parsed = core.parse_sql(sql).expect("parse_sql should succeed");
    let described = core
        .describe_parsed_in_session(&describe_session, &parsed)
        .expect("describe should succeed")
        .expect("set operation must produce result columns");

    let mut exec_session = SessionState::default();
    let executed = expect_query(
        core.execute_sql_in_session(&ctx("tenant-a"), &mut exec_session, sql)
            .expect("execute should succeed"),
    );

    assert_eq!(
        described, executed.columns,
        "describe columns must match execute columns for a set operation"
    );
}

/// 全体 `LIMIT` の範囲外検証（`22000`）は Execute（`execute_sql_in_session`）と
/// Describe（`describe_parsed_in_session`）のいずれでも同じ SQLSTATE で拒否する
/// （Describe だけが範囲外の値を受理することはない）。
#[test]
fn top_level_limit_out_of_range_is_rejected_by_execute_and_describe_alike() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);

    for sql in [
        "SELECT lang FROM docs UNION SELECT lang FROM other_docs LIMIT 0",
        "SELECT lang FROM docs UNION SELECT lang FROM other_docs LIMIT 10001",
    ] {
        let exec_err = run_err(&core, "tenant-a", sql);
        assert_eq!(exec_err.wire_code(), "22000", "execute sql={sql}");

        let parsed = core.parse_sql(sql).expect("parse_sql should succeed");
        let describe_session = SessionState::default();
        let describe_err = core
            .describe_parsed_in_session(&describe_session, &parsed)
            .expect_err("describe must reject out-of-range LIMIT the same way execute does");
        assert_eq!(describe_err.wire_code(), "22000", "describe sql={sql}");
    }
}

// ---------- セッションレス経路（`EngineCore::execute_sql`） ----------

#[test]
fn sessionless_execute_sql_matches_session_execute() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);
    let sql = "SELECT lang FROM docs UNION SELECT lang FROM other_docs";

    let via_sessionless = core
        .execute_sql(&ctx("tenant-a"), sql)
        .expect("session-less execute_sql should succeed");
    let via_session = run(&core, "tenant-a", sql);

    let mut sessionless_sorted = langs(&via_sessionless);
    sessionless_sorted.sort();
    let mut session_sorted = langs(&via_session);
    session_sorted.sort();
    assert_eq!(sessionless_sorted, session_sorted);
}

// ---------- 決定性 ----------

#[test]
fn repeated_calls_are_deterministic() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);

    let first = run(
        &core,
        "tenant-a",
        "SELECT lang FROM docs UNION SELECT lang FROM other_docs",
    );
    let second = run(
        &core,
        "tenant-a",
        "SELECT lang FROM docs UNION SELECT lang FROM other_docs",
    );
    assert_eq!(langs(&first), langs(&second));
}

// ---------- 裸の BOOLEAN 列参照（`WHERE flag`）の境界判定 ----------
//
// `parse_set_branch` は枝の `WHERE` を通常の `parse_where` で解析するが、
// 裸の BOOLEAN 列参照（`WHERE flag`）は直後のトークンが WHERE 句の境界
// （`AND`・`ORDER`・`LIMIT`・文末・`)` 等）である場合に限り受理する
// （`is_where_predicate_boundary_token`）。この境界集合に `UNION`／`INTERSECT`／
// `EXCEPT` を含めることで、`WHERE flag UNION SELECT ...` のような正当な集合演算文が
// 式フォールバックへ落ちて `42601` になるのを防ぐ。

#[test]
fn bare_bool_column_before_union_is_accepted_and_filters_correctly() {
    let path = unique_db_path("set-op-flag-boundary-union");
    let storage = Storage::open(&path).expect("open storage");
    let _guard = CleanupGuard(path);
    storage.create_table(&flag_schema("a")).expect("create a");
    storage.create_table(&flag_schema("b")).expect("create b");
    let tenant_ctx = ctx("tenant-a");
    insert_flag_row(
        &storage,
        "a",
        &tenant_ctx,
        1,
        "ja",
        true,
        Visibility::Public,
    );
    insert_flag_row(
        &storage,
        "a",
        &tenant_ctx,
        2,
        "en",
        false,
        Visibility::Public,
    );
    insert_flag_row(
        &storage,
        "b",
        &tenant_ctx,
        3,
        "fr",
        true,
        Visibility::Public,
    );
    let core = new_core(storage);

    let result = run(
        &core,
        "tenant-a",
        "SELECT lang FROM a WHERE flag UNION SELECT lang FROM b",
    );
    let mut got = langs(&result);
    got.sort();
    assert_eq!(got, vec!["fr".to_string(), "ja".to_string()]);
}

#[test]
fn bare_bool_column_before_intersect_is_accepted_and_filters_correctly() {
    let path = unique_db_path("set-op-flag-boundary-intersect");
    let storage = Storage::open(&path).expect("open storage");
    let _guard = CleanupGuard(path);
    storage.create_table(&flag_schema("a")).expect("create a");
    storage.create_table(&flag_schema("b")).expect("create b");
    let tenant_ctx = ctx("tenant-a");
    insert_flag_row(
        &storage,
        "a",
        &tenant_ctx,
        1,
        "ja",
        true,
        Visibility::Public,
    );
    insert_flag_row(
        &storage,
        "a",
        &tenant_ctx,
        2,
        "en",
        false,
        Visibility::Public,
    );
    insert_flag_row(
        &storage,
        "b",
        &tenant_ctx,
        3,
        "ja",
        true,
        Visibility::Public,
    );
    let core = new_core(storage);

    let result = run(
        &core,
        "tenant-a",
        "SELECT lang FROM a WHERE flag INTERSECT SELECT lang FROM b",
    );
    assert_eq!(langs(&result), vec!["ja".to_string()]);
}

#[test]
fn bare_bool_column_before_except_is_accepted_and_filters_correctly() {
    let path = unique_db_path("set-op-flag-boundary-except");
    let storage = Storage::open(&path).expect("open storage");
    let _guard = CleanupGuard(path);
    storage.create_table(&flag_schema("a")).expect("create a");
    storage.create_table(&flag_schema("b")).expect("create b");
    let tenant_ctx = ctx("tenant-a");
    insert_flag_row(
        &storage,
        "a",
        &tenant_ctx,
        1,
        "ja",
        true,
        Visibility::Public,
    );
    insert_flag_row(
        &storage,
        "a",
        &tenant_ctx,
        2,
        "en",
        true,
        Visibility::Public,
    );
    insert_flag_row(
        &storage,
        "b",
        &tenant_ctx,
        3,
        "ja",
        true,
        Visibility::Public,
    );
    let core = new_core(storage);

    let result = run(
        &core,
        "tenant-a",
        "SELECT lang FROM a WHERE flag EXCEPT SELECT lang FROM b",
    );
    assert_eq!(langs(&result), vec!["en".to_string()]);
}

/// 括弧で囲んだ枝（`(SELECT ... WHERE flag) UNION ...`）でも同じ境界問題が
/// 起き得る（`)` の直前で境界判定される点は同じだが、枝の WHERE 自体は
/// 通常の `parse_where` 経路であることを確認する回帰）。
#[test]
fn bare_bool_column_inside_parenthesized_branch_is_accepted() {
    let path = unique_db_path("set-op-flag-boundary-paren");
    let storage = Storage::open(&path).expect("open storage");
    let _guard = CleanupGuard(path);
    storage.create_table(&flag_schema("a")).expect("create a");
    storage.create_table(&flag_schema("b")).expect("create b");
    let tenant_ctx = ctx("tenant-a");
    insert_flag_row(
        &storage,
        "a",
        &tenant_ctx,
        1,
        "ja",
        true,
        Visibility::Public,
    );
    insert_flag_row(
        &storage,
        "a",
        &tenant_ctx,
        2,
        "en",
        false,
        Visibility::Public,
    );
    insert_flag_row(
        &storage,
        "b",
        &tenant_ctx,
        3,
        "fr",
        true,
        Visibility::Public,
    );
    let core = new_core(storage);

    let result = run(
        &core,
        "tenant-a",
        "(SELECT lang FROM a WHERE flag) UNION SELECT lang FROM b",
    );
    let mut got = langs(&result);
    got.sort();
    assert_eq!(got, vec!["fr".to_string(), "ja".to_string()]);
}

/// 裸の BOOLEAN 列参照が `AND` 連鎖の最後の述語として現れる場合。
#[test]
fn bare_bool_column_as_last_and_predicate_before_union_is_accepted() {
    let path = unique_db_path("set-op-flag-boundary-and-chain");
    let storage = Storage::open(&path).expect("open storage");
    let _guard = CleanupGuard(path);
    storage.create_table(&flag_schema("a")).expect("create a");
    storage.create_table(&flag_schema("b")).expect("create b");
    let tenant_ctx = ctx("tenant-a");
    insert_flag_row(
        &storage,
        "a",
        &tenant_ctx,
        1,
        "ja",
        true,
        Visibility::Public,
    );
    insert_flag_row(
        &storage,
        "a",
        &tenant_ctx,
        2,
        "ja",
        false,
        Visibility::Public,
    );
    insert_flag_row(
        &storage,
        "b",
        &tenant_ctx,
        3,
        "fr",
        true,
        Visibility::Public,
    );
    let core = new_core(storage);

    let result = run(
        &core,
        "tenant-a",
        "SELECT lang FROM a WHERE lang = 'ja' AND flag UNION SELECT lang FROM b",
    );
    let mut got = langs(&result);
    got.sort();
    assert_eq!(got, vec!["fr".to_string(), "ja".to_string()]);
}

/// 全体 `LIMIT`（最後の枝の直後）の境界判定は本修正の対象外のまま従来どおり
/// 機能すること（`LIMIT` は既存の境界集合に含まれている）。
#[test]
fn bare_bool_column_in_last_branch_with_top_level_limit_is_accepted() {
    let path = unique_db_path("set-op-flag-boundary-limit");
    let storage = Storage::open(&path).expect("open storage");
    let _guard = CleanupGuard(path);
    storage.create_table(&flag_schema("a")).expect("create a");
    storage.create_table(&flag_schema("b")).expect("create b");
    let tenant_ctx = ctx("tenant-a");
    insert_flag_row(
        &storage,
        "a",
        &tenant_ctx,
        1,
        "ja",
        true,
        Visibility::Public,
    );
    insert_flag_row(
        &storage,
        "b",
        &tenant_ctx,
        2,
        "fr",
        true,
        Visibility::Public,
    );
    insert_flag_row(
        &storage,
        "b",
        &tenant_ctx,
        3,
        "en",
        false,
        Visibility::Public,
    );
    let core = new_core(storage);

    let result = run(
        &core,
        "tenant-a",
        "SELECT lang FROM a UNION SELECT lang FROM b WHERE flag LIMIT 5",
    );
    let mut got = langs(&result);
    got.sort();
    assert_eq!(got, vec!["fr".to_string(), "ja".to_string()]);
}

/// 非集合演算文の既存挙動は変えないことの固定（回帰防止）。`union` の直後が
/// `SELECT`／`(` でないため `looks_like_set_operation` は偽になり、通常の
/// `Statement::Scan` 経路（`parse_where`。境界集合は変更前のまま）を通る。
/// `WHERE flag union LIMIT 10` は「`flag` の直後が `union`」であり、
/// `union` は境界トークンではないため式フォールバックへ落ち、比較演算子が
/// 無く `42601` になる——この挙動は本修正の前後で変わらない。
#[test]
fn bare_bool_column_followed_by_non_operator_union_ident_is_unaffected() {
    let path = unique_db_path("set-op-flag-boundary-unaffected");
    let storage = Storage::open(&path).expect("open storage");
    let _guard = CleanupGuard(path);
    storage.create_table(&flag_schema("a")).expect("create a");
    let tenant_ctx = ctx("tenant-a");
    insert_flag_row(
        &storage,
        "a",
        &tenant_ctx,
        1,
        "ja",
        true,
        Visibility::Public,
    );
    let core = new_core(storage);

    let err = run_err(
        &core,
        "tenant-a",
        "SELECT lang FROM a WHERE flag union LIMIT 10",
    );
    assert_eq!(err.wire_code(), "42601");
}
// ---------- 集計の枝・括弧付き枝の ORDER BY／LIMIT／OFFSET（Issue #1191） ----------

fn cells_of(result: &QueryResult) -> Vec<Vec<engine::sql::exec::Cell>> {
    result.rows.iter().map(|r| r.cells.clone()).collect()
}

#[test]
fn aggregate_branches_combine_left_to_right() {
    use engine::sql::exec::Cell;
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);

    // docs=3 行・other_docs=2 行。`COUNT` 同士は静的型 BIGINT で互換。
    let result = run(
        &core,
        "tenant-a",
        "SELECT COUNT(*) FROM docs UNION ALL SELECT COUNT(*) FROM other_docs",
    );
    assert_eq!(
        cells_of(&result),
        vec![vec![Cell::Integer(3)], vec![Cell::Integer(2)]]
    );
    // `UNION` は同値の行を除去する。
    let result = run(
        &core,
        "tenant-a",
        "SELECT COUNT(*) FROM docs UNION SELECT COUNT(*) FROM docs",
    );
    assert_eq!(cells_of(&result), vec![vec![Cell::Integer(3)]]);
    // `GROUP BY` の枝（グループキー＋集計の 2 列）。
    let result = run(
        &core,
        "tenant-a",
        "SELECT lang, COUNT(*) FROM docs GROUP BY lang \
         UNION ALL SELECT lang, COUNT(*) FROM other_docs GROUP BY lang",
    );
    let mut got: Vec<(String, u64)> = result
        .rows
        .iter()
        .map(|r| match (&r.cells[0], &r.cells[1]) {
            (Cell::Text(l), Cell::Integer(n)) => (l.clone(), *n),
            other => panic!("unexpected cells {other:?}"),
        })
        .collect();
    got.sort();
    assert_eq!(
        got,
        vec![
            ("en".to_string(), 1),
            ("en".to_string(), 1),
            ("fr".to_string(), 1),
            ("ja".to_string(), 2)
        ]
    );
    // 集計の枝と広域取得の枝の型整合（`MAX(TEXT)` は TEXT）。
    let result = run(
        &core,
        "tenant-a",
        "SELECT MAX(lang) FROM docs UNION SELECT lang FROM other_docs",
    );
    let mut got = langs(&result);
    got.sort();
    assert_eq!(
        got,
        vec!["en".to_string(), "fr".to_string(), "ja".to_string()]
    );
}

#[test]
fn aggregate_branch_with_incompatible_column_type_is_datatype_mismatch() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);
    // BIGINT（COUNT）と TEXT は列型不一致（`42804`）。
    let err = run_err(
        &core,
        "tenant-a",
        "SELECT COUNT(*) FROM docs UNION SELECT lang FROM other_docs",
    );
    assert_eq!(err.wire_code(), "42804");
    // 括弧なしの末尾 `ORDER BY` は集合演算全体のキーとして実行される（Issue #3266・#3267）。
    let result = run(
        &core,
        "tenant-a",
        "SELECT lang FROM docs UNION SELECT lang FROM other_docs ORDER BY lang",
    );
    assert_eq!(langs(&result), vec!["en", "fr", "ja"]);
}

#[test]
fn aggregate_branch_counts_only_rows_visible_to_the_session() {
    use engine::sql::exec::Cell;
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    // tenant-a の private 行を追加（tenant-b からは見えない）。
    insert_row(
        &storage,
        DOCS,
        &ctx("tenant-a"),
        4,
        "ja",
        Visibility::Private,
    );
    let core = new_core(storage);
    let sql = "SELECT COUNT(*) FROM docs UNION ALL SELECT COUNT(*) FROM other_docs";
    assert_eq!(
        cells_of(&run(&core, "tenant-a", sql)),
        vec![vec![Cell::Integer(4)], vec![Cell::Integer(2)]]
    );
    // tenant-b は public 行のみ（private の 1 行は数えない）。
    assert_eq!(
        cells_of(&run(&core, "tenant-b", sql)),
        vec![vec![Cell::Integer(3)], vec![Cell::Integer(2)]]
    );
}

#[test]
fn parenthesized_branches_accept_order_by_limit_offset() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);

    // docs は昇順で en, ja, ja。先頭 2 件 = [en, ja]、other_docs の降順先頭 = fr。
    let result = run(
        &core,
        "tenant-a",
        "(SELECT lang FROM docs ORDER BY lang LIMIT 2) \
         UNION ALL (SELECT lang FROM other_docs ORDER BY lang DESC LIMIT 1)",
    );
    assert_eq!(
        langs(&result),
        vec!["en".to_string(), "ja".to_string(), "fr".to_string()]
    );
    // `OFFSET`（docs の 2 番目 = ja）。右枝は既定の枝（括弧なし）。
    let result = run(
        &core,
        "tenant-a",
        "(SELECT lang FROM docs ORDER BY lang LIMIT 1 OFFSET 1) \
         UNION ALL SELECT lang FROM other_docs",
    );
    let got = langs(&result);
    assert_eq!(got.first().map(String::as_str), Some("ja"));
    assert_eq!(got.len(), 3);
    // 括弧付き枝の切り詰めは 54000 にならず、全体 `LIMIT` は集合演算全体に掛かる。
    let result = run(
        &core,
        "tenant-a",
        "(SELECT lang FROM docs ORDER BY lang LIMIT 3) UNION ALL SELECT lang FROM other_docs LIMIT 4",
    );
    assert_eq!(result.rows.len(), 4);
    // 集計の括弧付き枝（`GROUP BY` 句内の `ORDER BY`／`LIMIT`）。
    let result = run(
        &core,
        "tenant-a",
        "(SELECT lang, COUNT(*) AS n FROM docs GROUP BY lang ORDER BY n DESC LIMIT 1) \
         UNION ALL (SELECT lang, COUNT(*) AS n FROM other_docs GROUP BY lang ORDER BY n LIMIT 1)",
    );
    assert_eq!(result.rows.len(), 2);
}

#[test]
fn parenthesized_branch_rejects_out_of_scope_forms() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);
    for sql in [
        // ベクトル順位付けの枝。
        "(SELECT lang FROM docs ORDER BY embedding <=> '[0.1,0.2]' LIMIT 2) UNION SELECT lang FROM other_docs",
        // `ORDER BY` のみ（`LIMIT` なし）は広域取得の形状パーサーが要求する `LIMIT` を欠く。
        "(SELECT lang FROM docs ORDER BY lang) UNION SELECT lang FROM other_docs",
        // 入れ子の集合演算の全体 `ORDER BY`／`LIMIT`。
        "(SELECT lang FROM docs UNION SELECT lang FROM other_docs ORDER BY lang LIMIT 2) UNION SELECT lang FROM other_docs",
        // 括弧なしの枝内 `LIMIT`／`OFFSET`。
        "SELECT lang FROM docs LIMIT 1 OFFSET 1 UNION SELECT lang FROM other_docs",
    ] {
        let err = run_err(&core, "tenant-a", sql);
        assert_eq!(err.wire_code(), "42601", "sql={sql} err={err:?}");
    }
    // 括弧付き枝の `LIMIT` 範囲外は通常の広域取得と同じ分類で拒否する。
    let plain = run_err(&core, "tenant-a", "SELECT lang FROM docs LIMIT 0");
    let err = run_err(
        &core,
        "tenant-a",
        "(SELECT lang FROM docs ORDER BY lang LIMIT 0) UNION SELECT lang FROM other_docs",
    );
    assert_eq!(err.wire_code(), plain.wire_code());
}

#[test]
fn describe_matches_execute_for_aggregate_and_limited_branches() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);
    for sql in [
        "SELECT lang, COUNT(*) FROM docs GROUP BY lang UNION ALL SELECT lang, COUNT(*) FROM other_docs GROUP BY lang",
        "(SELECT lang FROM docs ORDER BY lang LIMIT 2) UNION SELECT lang FROM other_docs",
    ] {
        let describe_session = SessionState::default();
        let parsed = core.parse_sql(sql).expect("parse_sql should succeed");
        let described = core
            .describe_parsed_in_session(&describe_session, &parsed)
            .expect("describe should succeed")
            .expect("set operation must produce result columns");
        let mut exec_session = SessionState::default();
        let executed = expect_query(
            core.execute_sql_in_session(&ctx("tenant-a"), &mut exec_session, sql)
                .expect("execute should succeed"),
        );
        assert_eq!(described, executed.columns, "sql={sql}");
    }
}

// ---------- 括弧なし末尾 ORDER BY（集合全体のソートキー。Issue #3266） ----------

const SET_BASE: &str = "SELECT lang FROM docs UNION SELECT lang FROM other_docs";

/// 全体 `ORDER BY`（OFFSET／LIMIT／FETCH を含む）は合成結果をソートして PostgreSQL と同じ順で返す
/// （Issue #3267）。docs は ja, en, ja、other_docs は en, fr。
#[test]
fn trailing_order_by_over_set_operation_sorts_the_combined_result() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);
    let cases: Vec<(String, Vec<&str>)> = vec![
        (format!("{SET_BASE} ORDER BY lang"), vec!["en", "fr", "ja"]),
        (format!("{SET_BASE} ORDER BY 1 DESC"), vec!["ja", "fr", "en"]),
        (
            format!("{SET_BASE} ORDER BY 1 DESC NULLS FIRST"),
            vec!["ja", "fr", "en"],
        ),
        (
            "SELECT lang FROM docs UNION ALL SELECT lang FROM other_docs ORDER BY lang".to_string(),
            vec!["en", "en", "fr", "ja", "ja"],
        ),
        (
            "SELECT lang FROM docs INTERSECT SELECT lang FROM other_docs ORDER BY lang".to_string(),
            vec!["en"],
        ),
        (
            "SELECT lang FROM docs INTERSECT ALL SELECT lang FROM other_docs ORDER BY lang"
                .to_string(),
            vec!["en"],
        ),
        (
            "SELECT lang FROM docs EXCEPT SELECT lang FROM other_docs ORDER BY lang DESC"
                .to_string(),
            vec!["ja"],
        ),
        (
            "SELECT lang FROM docs EXCEPT ALL SELECT lang FROM other_docs ORDER BY lang"
                .to_string(),
            vec!["ja", "ja"],
        ),
        (
            format!("{SET_BASE} ORDER BY lang LIMIT 2 OFFSET 1"),
            vec!["fr", "ja"],
        ),
        (format!("{SET_BASE} ORDER BY lang OFFSET 2"), vec!["ja"]),
        (format!("{SET_BASE} ORDER BY lang;"), vec!["en", "fr", "ja"]),
        (
            format!("{SET_BASE} ORDER BY lang FETCH FIRST 2 ROWS ONLY"),
            vec!["en", "fr"],
        ),
        (
            format!("{SET_BASE} ORDER BY lang OFFSET 1 ROWS FETCH NEXT 1 ROWS ONLY"),
            vec!["fr"],
        ),
        (
            format!("{SET_BASE} ORDER BY 1, lang DESC LIMIT 1"),
            vec!["en"],
        ),
        (
            format!("{SET_BASE} ORDER BY lang ASC NULLS LAST LIMIT 1"),
            vec!["en"],
        ),
        // 最後の枝が括弧付きの単一 SELECT（枝内の句と全体の句の両立）。
        (
            "SELECT lang FROM docs UNION (SELECT lang FROM other_docs ORDER BY lang DESC LIMIT 1) ORDER BY 1"
                .to_string(),
            vec!["en", "fr", "ja"],
        ),
    ];
    for (sql, want) in &cases {
        let got = langs(&run(&core, "tenant-a", sql));
        assert_eq!(&got, want, "sql={sql}");
        // 同じ文を再実行しても結果は決定的。
        assert_eq!(langs(&run(&core, "tenant-a", sql)), got, "rerun sql={sql}");
    }
}

/// 集計枝（`Cell::Integer`）・`GROUP BY` 枝との全体 `ORDER BY`。
#[test]
fn trailing_order_by_orders_aggregate_branches() {
    use engine::sql::exec::Cell;
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);
    let result = run(
        &core,
        "tenant-a",
        "SELECT COUNT(*) FROM docs UNION ALL SELECT COUNT(*) FROM other_docs ORDER BY 1",
    );
    assert_eq!(
        cells_of(&result),
        vec![vec![Cell::Integer(2)], vec![Cell::Integer(3)]]
    );
    let result = run(
        &core,
        "tenant-a",
        "SELECT lang, COUNT(*) FROM docs GROUP BY lang UNION ALL \
         SELECT lang, COUNT(*) FROM other_docs GROUP BY lang ORDER BY 2 DESC, 1",
    );
    let got: Vec<(String, u64)> = result
        .rows
        .iter()
        .map(|r| match (&r.cells[0], &r.cells[1]) {
            (Cell::Text(l), Cell::Integer(n)) => (l.clone(), *n),
            other => panic!("unexpected cells {other:?}"),
        })
        .collect();
    assert_eq!(
        got,
        vec![
            ("ja".to_string(), 2),
            ("en".to_string(), 1),
            ("en".to_string(), 1),
            ("fr".to_string(), 1)
        ]
    );
}

/// 整数・NULL・負数を含む列の全体 `ORDER BY`（NULL 位置は PG 既定と明示指定）。
#[test]
fn trailing_order_by_handles_integers_and_nulls() {
    use engine::sql::exec::Cell;
    let path = unique_db_path("set-op-order-int");
    let _guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let nullable_int = |name: &str| {
        TableSchema::new(
            name,
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(2), false),
                ColumnDef::new("score", ColumnType::Integer, true),
            ],
        )
    };
    storage.create_table(&nullable_int("s1")).expect("s1");
    storage.create_table(&nullable_int("s2")).expect("s2");
    let c = ctx("tenant-a");
    for (table, id, score) in [
        ("s1", 1u64, Some(5i32)),
        ("s1", 2, Some(-3)),
        ("s1", 3, None),
        ("s2", 4, Some(0)),
        ("s2", 5, Some(5)),
    ] {
        let op_id =
            engine::recovery::required_op_id::OperationId::parse(&format!("seed-{table}-{id}"))
                .expect("op id");
        let v = match score {
            Some(n) => Value::Integer(n),
            None => Value::Null,
        };
        engine::tenant::insert_typed_row(
            &storage,
            table,
            &c,
            id,
            Visibility::Public,
            &[Value::Vector(vec![id as f32, 0.0]), v],
            &op_id,
        )
        .expect("insert");
    }
    let core = new_core(storage);
    let scores = |sql: &str| -> Vec<Option<i64>> {
        run(&core, "tenant-a", sql)
            .rows
            .iter()
            .map(|r| match &r.cells[0] {
                Cell::SignedInteger(n) => Some(*n),
                Cell::Integer(n) => Some(*n as i64),
                Cell::Null => None,
                other => panic!("unexpected cell {other:?}"),
            })
            .collect()
    };
    let base = "SELECT score FROM s1 UNION ALL SELECT score FROM s2";
    assert_eq!(
        scores(&format!("{base} ORDER BY 1")),
        vec![Some(-3), Some(0), Some(5), Some(5), None]
    );
    assert_eq!(
        scores(&format!("{base} ORDER BY 1 DESC")),
        vec![None, Some(5), Some(5), Some(0), Some(-3)]
    );
    assert_eq!(
        scores(&format!("{base} ORDER BY score NULLS FIRST")),
        vec![None, Some(-3), Some(0), Some(5), Some(5)]
    );
    assert_eq!(
        scores(&format!("{base} ORDER BY score DESC NULLS LAST LIMIT 2")),
        vec![Some(5), Some(5)]
    );
}

/// 構文の誤りは `42601` のまま（枝の句と誤解釈しない）。
#[test]
fn malformed_set_operation_order_by_stays_syntax_error() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);
    for sql in [
        // 最後以外の枝の直後。キーが式でも `42601`。
        "SELECT lang FROM docs ORDER BY lang UNION SELECT lang FROM other_docs",
        "SELECT lang FROM docs ORDER BY lower(lang) UNION SELECT lang FROM other_docs",
        // 句の順序違い・キーなし・末尾カンマ。
        "SELECT lang FROM docs UNION SELECT lang FROM other_docs LIMIT 2 ORDER BY lang",
        "SELECT lang FROM docs UNION SELECT lang FROM other_docs ORDER BY",
        "SELECT lang FROM docs UNION SELECT lang FROM other_docs ORDER BY lang,",
        // 修飾名・距離演算子キー。
        "SELECT lang FROM docs UNION SELECT lang FROM other_docs ORDER BY docs.lang",
        "SELECT lang FROM docs UNION SELECT lang FROM other_docs ORDER BY embedding <=> '[0.1,0.2]'",
        // LIMIT の無い括弧付き枝・括弧内の入れ子集合式。
        "(SELECT lang FROM docs ORDER BY lang) UNION SELECT lang FROM other_docs",
        "(SELECT lang FROM docs UNION SELECT lang FROM other_docs ORDER BY lang LIMIT 2) UNION SELECT lang FROM other_docs",
    ] {
        let err = run_err(&core, "tenant-a", sql);
        assert_eq!(err.wire_code(), "42601", "sql={sql} err={err:?}");
    }
}

/// 式キー・存在しない列・序数範囲外・キー過多・型不一致の分類。式キーは PostgreSQL と同じく
/// 結果列名・序数だけを許す形のため意図的な拒否（`0A000`）。
// intentional: docs/design/set-operations.md
#[test]
fn set_operation_order_by_classifies_unresolvable_keys() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);
    let nine = ["lang"; 9].join(", ");
    let cases: Vec<(String, &str)> = vec![
        (format!("{SET_BASE} ORDER BY lower(lang)"), "0A000"),
        (
            format!("{SET_BASE} ORDER BY CASE WHEN lang = 'en' THEN 0 ELSE 1 END"),
            "0A000",
        ),
        (format!("{SET_BASE} ORDER BY embedding"), "42703"),
        (format!("{SET_BASE} ORDER BY nope"), "42703"),
        // 列名は大文字小文字を区別して照合する（広域取得の ORDER BY と同じ）。
        (format!("{SET_BASE} ORDER BY LANG"), "42703"),
        (format!("{SET_BASE} ORDER BY 0"), "42P10"),
        (format!("{SET_BASE} ORDER BY 2"), "42P10"),
        (format!("{SET_BASE} ORDER BY {nine}"), "54000"),
        // 型不一致（`42804`）はキーの解決・関門より優先する。
        (
            "SELECT COUNT(*) FROM docs UNION SELECT lang FROM other_docs ORDER BY 1".to_string(),
            "42804",
        ),
    ];
    for (sql, want) in &cases {
        let err = run_err(&core, "tenant-a", sql);
        assert_eq!(err.wire_code(), *want, "sql={sql} err={err:?}");
    }
}

/// 重複する出力列名は `42702`。
#[test]
fn set_operation_order_by_on_duplicate_output_name_is_ambiguous() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);
    let sql = "SELECT lang, lang FROM docs UNION SELECT lang, lang FROM other_docs ORDER BY lang";
    let err = run_err(&core, "tenant-a", sql);
    assert_eq!(err.wire_code(), "42702", "err={err:?}");
}

/// Describe と Execute は同じ分類を返す（式キーの `0A000` は意図的な拒否）。
// intentional: docs/design/set-operations.md
#[test]
fn describe_matches_execute_for_set_operation_order_by() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);
    for sql in [
        format!("{SET_BASE} ORDER BY lang"),
        format!("{SET_BASE} ORDER BY 1"),
        format!("{SET_BASE} ORDER BY nope"),
        format!("{SET_BASE} ORDER BY 3"),
        format!("{SET_BASE} ORDER BY lower(lang)"),
    ] {
        let described = core
            .parse_sql(&sql)
            .and_then(|parsed| core.describe_parsed_in_session(&SessionState::default(), &parsed))
            .map(|cols| cols.expect("set operation must produce result columns"))
            .map_err(|e| e.wire_code());
        let mut session = SessionState::default();
        let executed = core
            .execute_sql_in_session(&ctx("tenant-a"), &mut session, &sql)
            .map(|o| expect_query(o).columns)
            .map_err(|e| e.wire_code());
        assert_eq!(described, executed, "sql={sql}");
    }
}

/// テナントによって可視行が違っても、誤りの分類と文言は同一で行の値を含まない。成功する形の
/// 結果は呼び出しセッションの可視行だけで構成され、他テナントの private 行は現れない。
// intentional: docs/design/set-operations.md
#[test]
fn set_operation_order_by_results_and_errors_respect_tenant_boundary() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    insert_row(
        &storage,
        DOCS,
        &ctx("tenant-a"),
        4,
        "secret-private-value",
        Visibility::Private,
    );
    let core = new_core(storage);
    let sql = format!("{SET_BASE} ORDER BY lang DESC");
    // tenant-a は自分の private 行を含めて降順。
    assert_eq!(
        langs(&run(&core, "tenant-a", &sql)),
        vec!["secret-private-value", "ja", "fr", "en"]
    );
    // tenant-b からは private 行が見えない（ソート・件数のどちらにも現れない）。
    assert_eq!(langs(&run(&core, "tenant-b", &sql)), vec!["ja", "fr", "en"]);
    for sql in [
        format!("{SET_BASE} ORDER BY nope"),
        format!("{SET_BASE} ORDER BY lower(lang)"),
        format!("{SET_BASE} ORDER BY 3"),
    ] {
        let a = run_err(&core, "tenant-a", &sql);
        let b = run_err(&core, "tenant-b", &sql);
        assert_eq!(a.wire_code(), b.wire_code(), "sql={sql}");
        assert_eq!(a.to_string(), b.to_string(), "sql={sql}");
        assert!(!a.to_string().contains("secret-private-value"));
    }
}

/// `DECLARE CURSOR` とビュー定義でも全体 `ORDER BY` がソート順で返る。
#[test]
fn set_operation_order_by_works_for_cursor_and_view() {
    let (storage, path) = seeded_two_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);
    let mut session = SessionState::default();
    let c = ctx("tenant-a");
    let mut txn = core.new_session_transaction();
    core.execute_sql_in_txn(&c, &mut session, &mut txn, "BEGIN")
        .expect("begin");
    core.execute_sql_in_txn(
        &c,
        &mut session,
        &mut txn,
        &format!("DECLARE c CURSOR FOR {SET_BASE} ORDER BY lang DESC"),
    )
    .expect("declare cursor over ordered set operation");
    let fetched = match core
        .execute_sql_in_txn(&c, &mut session, &mut txn, "FETCH ALL FROM c")
        .expect("fetch")
    {
        SqlOutcome::Fetch(result) => result,
        other => panic!("expected Fetch, got {other:?}"),
    };
    assert_eq!(langs(&fetched), vec!["ja", "fr", "en"]);
    let _ = core.execute_sql_in_txn(&c, &mut session, &mut txn, "ROLLBACK");

    let mut ddl = SessionState::default();
    ddl.allow_ddl();
    core.execute_sql_in_session(
        &c,
        &mut ddl,
        &format!("CREATE VIEW v AS {SET_BASE} ORDER BY lang DESC"),
    )
    .expect("create view over ordered set operation");
    let viewed = expect_query(
        core.execute_sql_in_session(&c, &mut ddl, "SELECT lang FROM v")
            .expect("select from view"),
    );
    assert_eq!(langs(&viewed), vec!["ja", "fr", "en"]);
}

/// `VECTOR` のキーは `0A000`（未ソートの行を返さない）。Describe と Execute で一致し、文言はテナントによらず同一で、
/// 拒否は副作用（ビュー・可視行）を残さない。意図的な拒否（`set-operations.md` の `VECTOR` キーの節）。
// intentional: docs/design/set-operations.md
#[test]
fn set_operation_order_by_rejects_vector_key() {
    let path = unique_db_path("set-op-order-vector");
    let _guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    for name in ["u1", "u2"] {
        storage.create_table(&ts_schema(name)).expect("create");
    }
    let tenant_a = ctx("tenant-a");
    insert_ts_row(
        &storage,
        "u1",
        &tenant_a,
        1,
        "a",
        Some(1),
        Visibility::Public,
    );
    let core = new_core(storage);
    let mut messages = Vec::new();
    for sql in [
        "SELECT embedding FROM u1 UNION ALL SELECT embedding FROM u2 ORDER BY 1",
        "SELECT embedding FROM u1 UNION ALL SELECT embedding FROM u2 ORDER BY embedding",
    ] {
        for tenant in ["tenant-a", "tenant-b"] {
            let err = run_err(&core, tenant, sql);
            assert_eq!(err.wire_code(), "0A000", "sql={sql}");
            messages.push(err.to_string());
        }
        let parsed = core.parse_sql(sql).expect("parse");
        let described = core
            .describe_parsed_in_session(&SessionState::default(), &parsed)
            .err()
            .map(|e| e.wire_code());
        assert_eq!(described, Some("0A000"), "describe sql={sql}");
    }
    assert!(messages.windows(2).all(|w| w[0] == w[1]), "{messages:?}");
    assert!(
        messages[0].contains("ORDER BY over a set operation result is not supported"),
        "{messages:?}"
    );

    let mut ddl = SessionState::default();
    ddl.allow_ddl();
    let created = core.execute_sql_in_session(
        &ctx("tenant-a"),
        &mut ddl,
        "CREATE VIEW vv AS SELECT embedding FROM u1 UNION ALL SELECT embedding FROM u2 ORDER BY embedding",
    );
    // 本文は使用時に検査される。作成が通っても、読み出しは行を返さず `0A000` で止まる。
    let after = core.execute_sql_in_session(&ctx("tenant-a"), &mut ddl, "SELECT embedding FROM vv");
    assert!(
        created.is_err() || after.as_ref().err().map(|e| e.wire_code()) == Some("0A000"),
        "{created:?} {after:?}"
    );
    assert_eq!(
        run(&core, "tenant-a", "SELECT tag FROM u1").rows.len(),
        1,
        "visible rows must be unchanged"
    );
}

const TS_BASE: i64 = 1_767_225_600_000_000;
const TS_D: i64 = TS_BASE + 1_800_000_000;
const TS_P: i64 = -304_819_200_000_000;
const TS_Y: i64 = 946_684_799_999_999;

fn ts_schema(name: &str) -> TableSchema {
    TableSchema::new(
        name,
        vec![
            ColumnDef::new("embedding", ColumnType::Vector(2), false),
            ColumnDef::new("tag", ColumnType::Text, false),
            ColumnDef::new("ts", ColumnType::TimestampTz, true),
        ],
    )
}

/// タグから時点が決まる（`a` は NULL）。結果の行順をタグ列で比べるための対応表。
fn ts_of_tag(tag: &str) -> Option<i64> {
    match tag {
        "a" => None,
        "b" | "e" => Some(TS_BASE),
        "c" => Some(TS_P),
        "d" => Some(TS_D),
        "z" => Some(TS_Y),
        other => panic!("unknown tag {other}"),
    }
}

fn insert_ts_row(
    storage: &Storage,
    table: &str,
    tenant_ctx: &PolicyContext,
    id: u64,
    tag: &str,
    ts: Option<i64>,
    visibility: Visibility,
) {
    let op_id = engine::recovery::required_op_id::OperationId::parse(&format!("seed-{table}-{id}"))
        .expect("valid operation_id");
    engine::tenant::insert_typed_row(
        storage,
        table,
        tenant_ctx,
        id,
        visibility,
        &[
            Value::Vector(vec![id as f32, 0.0]),
            Value::Text(tag.to_string()),
            ts.map_or(Value::Null, Value::TimestampTz),
        ],
        &op_id,
    )
    .expect("insert row");
}

/// `(ts, tag)` の 2 列結果をタグ列へ畳み、時点がタグの対応表と一致することも確かめる。
fn ts_tags(result: &QueryResult) -> String {
    result
        .rows
        .iter()
        .map(|r| {
            let (ts, tag) = match (&r.cells[0], &r.cells[1]) {
                (engine::sql::exec::Cell::TimestampTz(t), engine::sql::exec::Cell::Text(g)) => {
                    (Some(*t), g.clone())
                }
                (engine::sql::exec::Cell::Null, engine::sql::exec::Cell::Text(g)) => {
                    (None, g.clone())
                }
                other => panic!("unexpected cells {other:?}"),
            };
            assert_eq!(ts, ts_of_tag(&tag), "tag={tag}");
            tag
        })
        .collect()
}

fn seeded_ts_tables() -> (Storage, std::path::PathBuf) {
    let path = unique_db_path("set-op-order-ts");
    let storage = Storage::open(&path).expect("open storage");
    for name in ["u1", "u2"] {
        storage.create_table(&ts_schema(name)).expect("create");
    }
    let a = ctx("tenant-a");
    let b = ctx("tenant-b");
    let pub_ = Visibility::Public;
    let t1: [(&str, Option<i64>); 6] = [
        ("a", None),
        ("b", Some(TS_BASE)),
        ("c", Some(TS_P)),
        ("d", Some(TS_D)),
        ("e", Some(TS_BASE)),
        ("a", None),
    ];
    for (i, (tag, ts)) in t1.iter().enumerate() {
        insert_ts_row(&storage, "u1", &a, 1 + i as u64, tag, *ts, pub_);
    }
    let t2: [(&str, Option<i64>); 5] = [
        ("a", None),
        ("e", Some(TS_BASE)),
        ("c", Some(TS_P)),
        ("d", Some(TS_D)),
        ("z", Some(TS_Y)),
    ];
    for (i, (tag, ts)) in t2.iter().enumerate() {
        insert_ts_row(&storage, "u2", &a, 1 + i as u64, tag, *ts, pub_);
    }
    // 他テナントの private 行は並びにも件数にも現れない。
    insert_ts_row(
        &storage,
        "u1",
        &b,
        100,
        "z",
        Some(TS_Y),
        Visibility::Private,
    );
    insert_ts_row(
        &storage,
        "u2",
        &b,
        101,
        "b",
        Some(TS_BASE),
        Visibility::Private,
    );
    (storage, path)
}

/// 集合演算 4 種と `ALL` の全体 `ORDER BY` が `TIMESTAMPTZ` キーを時点順で並べる。期待値は PostgreSQL 17 の結果
/// （`scripts/pg17_compare/set_operation_order_by/timestamptz.scn`）。Describe と Execute の列が一致する。
#[test]
fn set_operation_order_by_accepts_timestamptz_keys() {
    let (storage, path) = seeded_ts_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);
    let keys = [
        "ORDER BY ts, tag",
        "ORDER BY 1 DESC, 2",
        "ORDER BY ts NULLS FIRST, tag",
        "ORDER BY ts DESC NULLS LAST, tag",
        "ORDER BY ts, tag LIMIT 3 OFFSET 1",
    ];
    let cases: [(&str, [&str; 5]); 6] = [
        (
            "UNION ALL",
            [
                "ccz beedd aaa",
                "aaaddbeezcc",
                "aaaccz beedd",
                "ddbeezcc aaa",
                "czb",
            ],
        ),
        ("UNION", ["czbeda", "adbezc", "aczbed", "dbezca", "zbe"]),
        ("INTERSECT", ["ceda", "adec", "aced", "deca", "eda"]),
        ("INTERSECT ALL", ["ceda", "adec", "aced", "deca", "eda"]),
        ("EXCEPT", ["b", "b", "b", "b", ""]),
        ("EXCEPT ALL", ["ba", "ab", "ab", "ba", "a"]),
    ];
    for (op, expected) in cases {
        for (key, want) in keys.iter().zip(expected) {
            let want: String = want.chars().filter(|c| !c.is_whitespace()).collect();
            let sql = format!("SELECT ts, tag FROM u1 {op} SELECT ts, tag FROM u2 {key}");
            let result = run(&core, "tenant-a", &sql);
            assert_eq!(ts_tags(&result), want, "sql={sql}");
            let parsed = core.parse_sql(&sql).expect("parse");
            core.describe_parsed_in_session(&SessionState::default(), &parsed)
                .unwrap_or_else(|e| panic!("describe should succeed: sql={sql} err={e:?}"));
        }
    }
}

/// 集計枝の `TIMESTAMPTZ` 列・カーソル・ビューの入口でも時点順になる。
#[test]
fn set_operation_order_by_timestamptz_works_for_aggregate_cursor_and_view() {
    let (storage, path) = seeded_ts_tables();
    let _guard = CleanupGuard(path);
    let core = new_core(storage);
    let agg = run(
        &core,
        "tenant-a",
        "SELECT max(ts) FROM u1 UNION ALL SELECT min(ts) FROM u2 ORDER BY 1 DESC",
    );
    let got: Vec<_> = agg.rows.iter().map(|r| r.cells[0].clone()).collect();
    assert_eq!(
        got,
        vec![
            engine::sql::exec::Cell::TimestampTz(TS_D),
            engine::sql::exec::Cell::TimestampTz(TS_P)
        ]
    );

    let c = ctx("tenant-a");
    let mut session = SessionState::default();
    let mut txn = core.new_session_transaction();
    core.execute_sql_in_txn(&c, &mut session, &mut txn, "BEGIN")
        .expect("begin");
    core.execute_sql_in_txn(
        &c,
        &mut session,
        &mut txn,
        "DECLARE c CURSOR FOR SELECT ts, tag FROM u1 UNION SELECT ts, tag FROM u2 ORDER BY ts DESC NULLS LAST, tag",
    )
    .expect("declare cursor");
    let fetched = match core
        .execute_sql_in_txn(&c, &mut session, &mut txn, "FETCH ALL FROM c")
        .expect("fetch")
    {
        SqlOutcome::Fetch(result) => result,
        other => panic!("expected Fetch, got {other:?}"),
    };
    assert_eq!(ts_tags(&fetched), "dbezca");
    let _ = core.execute_sql_in_txn(&c, &mut session, &mut txn, "ROLLBACK");

    let mut ddl = SessionState::default();
    ddl.allow_ddl();
    core.execute_sql_in_session(
        &c,
        &mut ddl,
        "CREATE VIEW v AS SELECT ts, tag FROM u1 UNION SELECT ts, tag FROM u2 ORDER BY ts NULLS FIRST, tag",
    )
    .expect("create view");
    let viewed = expect_query(
        core.execute_sql_in_session(&c, &mut ddl, "SELECT ts, tag FROM v")
            .expect("select from view"),
    );
    assert_eq!(ts_tags(&viewed), "aczbed");
    let explained = core.execute_sql_in_session(
        &c,
        &mut SessionState::default(),
        "EXPLAIN SELECT ts FROM u1 UNION ALL SELECT ts FROM u2 ORDER BY ts",
    );
    assert!(explained.is_ok(), "{explained:?}");
}
