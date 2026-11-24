//! `catalog::relation_revision` の単体テスト（Issue #3581）。
//!
//! 受入基準の「定義を元に戻しても版が進む（ABA を検知できる）」「行の書き込み・他テナントの書き込みでは
//! 進まない」「巻き戻しで戻る」「導入前は 0」を Storage 水準で固定する。版を持ち越しカーソルの指紋へ
//! 結線した `FETCH` の `55000` は #3340 の範囲のため、ここでは版の機構だけを検証する。

use super::*;
use crate::catalog::{ColumnDef, ColumnType, DropBehavior, Storage, TableSchema};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use redb::ReadableDatabase;

fn open(label: &str) -> (CleanupGuard, Storage) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let s = Storage::open(&path).expect("open");
    (guard, s)
}

fn t_schema(name: &str) -> TableSchema {
    TableSchema::new(
        name,
        vec![
            ColumnDef::new("a", ColumnType::Text, true),
            ColumnDef::new("b", ColumnType::Text, true),
        ],
    )
}

/// 現在の定義を期待値として `v` を置換する（`expected_old` が無いと `ViewDefinitionChanged` になる）。
fn replace_v(s: &Storage, body: &str) {
    let old = s.view_definition("v").expect("def");
    s.create_or_replace_view("v", "t", body, &[], old.as_ref())
        .expect("replace");
}

fn rev(s: &Storage, key: &str) -> u64 {
    let rt = s.db().begin_read().expect("read");
    relation_revision_in_txn(&rt, key).expect("rev")
}

fn view_bytes(s: &Storage, key: &str) -> Vec<u8> {
    let rt = s.db().begin_read().expect("read");
    let t = redb::ReadTransaction::open_table(&rt, crate::catalog::VIEWS_TABLE).expect("views");
    let v = redb::ReadableTable::get(&t, key)
        .expect("get")
        .expect("row");
    let bytes = v.value().to_vec();
    bytes
}

fn table_bytes(s: &Storage, key: &str) -> Vec<u8> {
    let rt = s.db().begin_read().expect("read");
    let t = redb::ReadTransaction::open_table(&rt, crate::catalog::CATALOG_TABLE).expect("cat");
    let v = redb::ReadableTable::get(&t, key)
        .expect("get")
        .expect("row");
    let bytes = v.value().to_vec();
    bytes
}

#[test]
fn fresh_database_reads_zero_and_creates_no_tables() {
    let (_g, s) = open("relrev-fresh");
    assert_eq!(rev(&s, "nothing"), 0);
    let rt = s.db().begin_read().expect("read");
    assert!(matches!(
        redb::ReadTransaction::open_table(&rt, RELATION_REVISION_TABLE),
        Err(redb::TableError::TableDoesNotExist(_))
    ));
}

#[test]
fn view_replaced_then_restored_changes_revision_although_bytes_match() {
    let (_g, s) = open("relrev-view-aba");
    s.create_table(&t_schema("t")).expect("table");
    s.create_view("v", "t", "SELECT a FROM t").expect("view");
    let r0 = rev(&s, "v");
    let b0 = view_bytes(&s, "v");
    assert!(r0 >= 1);
    replace_v(&s, "SELECT a FROM t WHERE a = 'x'");
    let r1 = rev(&s, "v");
    assert!(r1 > r0);
    replace_v(&s, "SELECT a FROM t");
    // 既存の照合（バイト列の比較）では素通りする状態であることを先に固定する。
    assert_eq!(view_bytes(&s, "v"), b0);
    assert!(rev(&s, "v") > r1);
    assert_ne!(rev(&s, "v"), r0);
}

#[test]
fn identical_replace_still_advances() {
    let (_g, s) = open("relrev-same-replace");
    s.create_table(&t_schema("t")).expect("table");
    s.create_view("v", "t", "SELECT a FROM t").expect("view");
    let r0 = rev(&s, "v");
    replace_v(&s, "SELECT a FROM t");
    assert!(rev(&s, "v") > r0);
}

#[test]
fn base_table_alter_restored_changes_revision_although_bytes_match() {
    let (_g, s) = open("relrev-alter-aba");
    s.create_table(&t_schema("t")).expect("table");
    let r0 = rev(&s, "t");
    let b0 = table_bytes(&s, "t");
    s.alter_table_set_not_null("t", "a").expect("set");
    let r1 = rev(&s, "t");
    assert!(r1 > r0);
    s.alter_table_drop_not_null("t", "a").expect("drop");
    assert_eq!(table_bytes(&s, "t"), b0);
    assert!(rev(&s, "t") > r1);
}

#[test]
fn drop_removes_row_and_recreate_gets_new_revision() {
    let (_g, s) = open("relrev-recreate");
    s.create_table(&t_schema("t")).expect("table");
    s.create_view("v", "t", "SELECT a FROM t").expect("view");
    let r0 = rev(&s, "v");
    s.drop_view("v").expect("drop view");
    assert_eq!(rev(&s, "v"), 0);
    s.create_view("v", "t", "SELECT a FROM t").expect("again");
    assert!(rev(&s, "v") > r0);

    let t0 = rev(&s, "t");
    s.drop_view("v").expect("drop view");
    s.drop_tables(&["t".to_string()], false, DropBehavior::Restrict)
        .expect("drop table");
    assert_eq!(rev(&s, "t"), 0);
    s.create_table(&t_schema("t")).expect("recreate");
    assert!(rev(&s, "t") > t0);
}

#[test]
fn legacy_relation_without_row_reads_zero_and_alter_makes_it_positive() {
    let (_g, s) = open("relrev-legacy");
    s.create_table(&t_schema("t")).expect("table");
    // 導入前の relation を模す（版の行だけを消す）。
    let w = s.begin_write_txn().expect("w");
    remove_relation_revision_in_txn(&w, "t").expect("rm");
    crate::recovery::commit_boundary::commit(w).expect("commit");
    assert_eq!(rev(&s, "t"), 0);
    s.alter_table_set_not_null("t", "a").expect("set");
    assert!(rev(&s, "t") >= 1);
}

#[test]
fn row_writes_do_not_advance_revision() {
    use crate::policy::PolicyContext;
    use crate::row_codec::Value;
    use crate::storage::Visibility;
    use crate::tenant::insert_typed_row;
    let (_g, s) = open("relrev-rows");
    s.create_table(&TableSchema::new(
        "t",
        vec![ColumnDef::new("a", ColumnType::Text, true)],
    ))
    .expect("table");
    let r0 = rev(&s, "t");
    let ctx_a = PolicyContext::with_visibilities("a", [Visibility::Public, Visibility::Private])
        .expect("a");
    let ctx_b = PolicyContext::with_visibilities("b", [Visibility::Public, Visibility::Private])
        .expect("b");
    let op = |n: &str| crate::sql::using_operation_id::OperationId::parse(n).expect("op");
    insert_typed_row(
        &s,
        "t",
        &ctx_a,
        1,
        Visibility::Private,
        &[Value::Text("x".into())],
        &op("op-a1"),
    )
    .expect("insert a");
    // 他テナントの書き込みでも自テナントが読む版は変わらない。
    insert_typed_row(
        &s,
        "t",
        &ctx_b,
        2,
        Visibility::Private,
        &[Value::Text("y".into())],
        &op("op-b1"),
    )
    .expect("insert b");
    assert_eq!(rev(&s, "t"), r0);
}

#[test]
fn rename_removes_old_key_and_stamps_new_key() {
    let (_g, s) = open("relrev-rename");
    s.create_table(&t_schema("t")).expect("table");
    assert!(rev(&s, "t") >= 1);
    s.alter_table_rename("t", "t2").expect("rename");
    assert_eq!(rev(&s, "t"), 0);
    assert!(rev(&s, "t2") >= 1);
}

#[test]
fn rollback_restores_previous_revision() {
    let (_g, s) = open("relrev-rollback");
    s.create_table(&t_schema("t")).expect("table");
    let r0 = rev(&s, "t");
    let w = s.begin_write_txn().expect("w");
    stamp_relation_revision_in_txn(&w, "t").expect("stamp");
    drop(w);
    assert_eq!(rev(&s, "t"), r0);
}

/// savepoint への復元は、同じ write txn の DDL が書いた定義と版を一緒に元へ戻す（commit 後も両方が元の値。Issue #3581）。
#[test]
fn savepoint_restore_reverts_definition_and_revision_together() {
    let (_g, s) = open("relrev-savepoint");
    s.create_table(&t_schema("t")).expect("table");
    let def0 = table_bytes(&s, "t");
    let r0 = rev(&s, "t");
    let mut w = s.db().begin_write().expect("w");
    // redb の制約上、savepoint は writer が表を開く前に作る。
    let sp = w.ephemeral_savepoint().expect("savepoint");
    Storage::alter_table_set_not_null_in_txn(&w, "t", "a").expect("alter");
    assert_ne!(relation_revision_in_txn(&w, "t").expect("in-txn rev"), r0);
    w.restore_savepoint(&sp).expect("restore");
    w.commit().expect("commit");
    assert_eq!(table_bytes(&s, "t"), def0);
    assert_eq!(rev(&s, "t"), r0);
}

#[test]
fn other_schema_ddl_does_not_change_own_key() {
    let (_g, s) = open("relrev-tenant");
    s.create_schema("tenant-a", "s", false).expect("schema a");
    s.create_schema("tenant-b", "s", false).expect("schema b");
    s.create_table(&t_schema("#1.docs")).expect("a docs");
    s.create_table(&t_schema("#2.docs")).expect("b docs");
    let ra = rev(&s, "#1.docs");
    s.alter_table_set_not_null("#2.docs", "a").expect("b alter");
    assert_eq!(rev(&s, "#1.docs"), ra);
    assert!(rev(&s, "#2.docs") > ra);
}

#[test]
fn matview_create_stamps_and_drop_removes() {
    let (_g, s) = open("relrev-matview");
    s.create_table(&t_schema("base")).expect("base");
    let def = crate::catalog::materialized::MaterializedViewDef {
        name: "mv".to_string(),
        base_relations: vec!["base".to_string()],
        body_sql: "SELECT a FROM base".to_string(),
        column_aliases: Vec::new(),
        columns: vec![ColumnDef::new("a", ColumnType::Text, true)],
        populated: false,
    };
    s.create_materialized_view(&def).expect("mv");
    assert!(rev(&s, "mv") >= 1);
    let w = s.begin_write_txn().expect("w");
    crate::catalog::materialized::drop_materialized_view_in_txn(&w, "mv").expect("drop");
    crate::recovery::commit_boundary::commit(w).expect("commit");
    assert_eq!(rev(&s, "mv"), 0);
}

#[test]
fn corrupt_value_is_error_not_zero() {
    let (_g, s) = open("relrev-corrupt");
    // 値の型が違う表（u64 ではなく bytes）を同名で作ると、読み取りは `Ok(0)` に倒れず `Err` になる。
    let w = s.begin_write_txn().expect("w");
    {
        let def: TableDefinition<&str, &[u8]> = TableDefinition::new("relation_revision");
        let mut t = w.open_table(def).expect("t");
        t.insert("k", b"x".as_slice()).expect("ins");
    }
    crate::recovery::commit_boundary::commit(w).expect("commit");
    let rt = s.db().begin_read().expect("read");
    assert!(relation_revision_in_txn(&rt, "k").is_err());
}

#[test]
fn bulk_read_is_bounded() {
    let (_g, s) = open("relrev-bound");
    let rt = s.db().begin_read().expect("read");
    let keys: Vec<String> = (0..=MAX_IDENTITY_RELATIONS)
        .map(|i| format!("k{i}"))
        .collect();
    assert!(relation_revisions_in_txn(&rt, &keys).is_err());
    assert_eq!(
        relation_revisions_in_txn(&rt, &keys[..2]).expect("ok"),
        vec![("k0".to_string(), 0), ("k1".to_string(), 0)]
    );
}

/// 持ち越しカーソルの定義の再検査が取る指紋（`relation_definition_fingerprint_in_txn`）で、ビューを置換して
/// 元へ戻した場合と、基底表の `ALTER TABLE` を戻した場合の ABA が食い違うことを固定する（Issue #3581）。
/// 行の書き込みで版が進まないことは `row_writes_do_not_advance_revision` が固定する。`FETCH` の `55000` への
/// 結線は #3340（held 登録簿）の範囲。
#[test]
fn fingerprint_detects_aba() {
    use crate::catalog::privilege::relation_definition_fingerprint_in_txn;
    let (_g, s) = open("relrev-fingerprint");
    s.create_table(&t_schema("t")).expect("table");
    s.create_view("v", "t", "SELECT a FROM t").expect("view");
    let fp = |s: &Storage| {
        let rt = s.db().begin_read().expect("read");
        relation_definition_fingerprint_in_txn(&rt, &["v".to_string()]).expect("fp")
    };
    let f0 = fp(&s);
    assert_eq!(f0.len(), 2);
    assert_eq!(f0, fp(&s));

    replace_v(&s, "SELECT a FROM t WHERE a = 'x'");
    replace_v(&s, "SELECT a FROM t");
    let f1 = fp(&s);
    assert_ne!(f0, f1);

    s.alter_table_set_not_null("t", "a").expect("set");
    s.alter_table_drop_not_null("t", "a").expect("drop");
    assert_ne!(f1, fp(&s));
}

/// 版の表が無い DB（導入前）での `remove_relation_revision_in_txn` は空の表を作って永続化しない（Issue #3581）。
#[test]
fn remove_does_not_create_revision_table() {
    let (_g, s) = open("relrev-remove-noop");
    let w = s.db().begin_write().expect("write");
    remove_relation_revision_in_txn(&w, "nope").expect("remove");
    w.commit().expect("commit");
    let rt = s.db().begin_read().expect("read");
    assert!(matches!(
        redb::ReadTransaction::open_table(&rt, RELATION_REVISION_TABLE),
        Err(redb::TableError::TableDoesNotExist(_))
    ));
}

/// 指紋は実表の定義バイト列を含む（Issue #3581 D4）。
#[test]
fn fingerprint_includes_table_definition() {
    use crate::catalog::privilege::relation_definition_fingerprint_in_txn;
    let (_g, s) = open("relrev-fp-tabledef");
    s.create_table(&t_schema("t")).expect("table");
    let rt = s.db().begin_read().expect("read");
    let fp = relation_definition_fingerprint_in_txn(&rt, &["t".to_string()]).expect("fp");
    assert_eq!(fp.len(), 1);
    assert_eq!(fp[0].table_definition, table_bytes(&s, "t"));
}

/// matview の `REFRESH`（`populated` の書き戻し）と `WITH NO DATA` への戻しの前後で、版も指紋全体も変わらない
/// （行の状態の変化は定義の変化ではない。#3340 の結線後に誤失効しない。Issue #3581）。
#[test]
fn matview_refresh_keeps_fingerprint_and_revision() {
    use crate::catalog::privilege::relation_definition_fingerprint_in_txn;
    let (_g, s) = open("relrev-matview-refresh");
    s.create_table(&t_schema("base")).expect("base");
    let def = crate::catalog::materialized::MaterializedViewDef {
        name: "mv".to_string(),
        base_relations: vec!["base".to_string()],
        body_sql: "SELECT a FROM base".to_string(),
        column_aliases: Vec::new(),
        columns: vec![ColumnDef::new("a", ColumnType::Text, true)],
        populated: false,
    };
    s.create_materialized_view(&def).expect("mv");
    let fp = |s: &Storage| {
        let rt = s.db().begin_read().expect("read");
        relation_definition_fingerprint_in_txn(&rt, &["mv".to_string()]).expect("fp")
    };
    let f0 = fp(&s);
    let r0 = rev(&s, "mv");
    // populated: false -> true
    s.replace_materialized_view_entities("mv", &[], 10)
        .expect("refresh");
    assert_eq!(rev(&s, "mv"), r0);
    assert_eq!(fp(&s), f0);
    // populated: true -> false
    s.clear_materialized_view_entities("mv").expect("clear");
    assert_eq!(rev(&s, "mv"), r0);
    assert_eq!(fp(&s), f0);
}

/// 実表定義の複製は残り予算を超える場合に拒否され、予算内なら格納バイト列と一致する（Issue #3581）。
#[test]
fn table_definition_copy_is_bounded_by_remaining_budget() {
    use crate::catalog::privilege::table_definition_bytes_in_txn;
    let (_g, s) = open("relrev-tabledef-limit");
    s.create_table(&t_schema("t")).expect("table");
    let bytes = table_bytes(&s, "t");
    let rt = s.db().begin_read().expect("read");
    assert!(table_definition_bytes_in_txn(&rt, "t", bytes.len() - 1).is_err());
    assert_eq!(
        table_definition_bytes_in_txn(&rt, "t", bytes.len()).expect("ok"),
        Some(bytes)
    );
    assert_eq!(
        table_definition_bytes_in_txn(&rt, "absent", 0).expect("none"),
        None
    );
}

/// 複数表の `DROP TABLE` は全対象の版を 1 回の一括削除で消す。版の表が無い DB では空の表を作らない（Issue #3581）。
#[test]
fn multi_table_drop_removes_all_revisions() {
    let (_g, s) = open("relrev-multi-drop");
    s.create_table(&t_schema("t1")).expect("t1");
    s.create_table(&t_schema("t2")).expect("t2");
    assert!(rev(&s, "t1") >= 1 && rev(&s, "t2") >= 1);
    s.drop_tables(
        &["t1".to_string(), "t2".to_string()],
        false,
        DropBehavior::Restrict,
    )
    .expect("drop");
    assert_eq!(rev(&s, "t1"), 0);
    assert_eq!(rev(&s, "t2"), 0);

    let (_g2, s2) = open("relrev-multi-remove-noop");
    let w = s2.db().begin_write().expect("write");
    remove_relation_revisions_in_txn(&w, ["x", "y"]).expect("remove");
    w.commit().expect("commit");
    let rt = s2.db().begin_read().expect("read");
    assert!(matches!(
        redb::ReadTransaction::open_table(&rt, RELATION_REVISION_TABLE),
        Err(redb::TableError::TableDoesNotExist(_))
    ));
}
