//! TABLE-42 のポインタ。matview の UNIQUE 索引の文脈ごとの一意性の有効性（Issue #3858）の読み書き・消去を
//! Storage 水準で検証する（fail-closed の読み取り・3 文脈の独立・txn 破棄・DROP 系での消去・変更ログ・整合検査）。
use super::super::{
    begin_streamed_refresh_in_txn, finish_streamed_refresh_in_txn, write_context_entity_in_txn,
    MaterializedViewDef,
};
use super::*;
use crate::catalog::{ColumnDef, ColumnType, DropBehavior, IndexDef, Storage, TableSchema};
use crate::policy::PolicyContext;
use crate::row_codec::Value;
use crate::storage::Visibility;
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use redb::ReadableDatabase as _;

fn base_schema() -> TableSchema {
    TableSchema::new(
        "base",
        vec![ColumnDef::new("embedding", ColumnType::Vector(2), false)],
    )
}

fn def(name: &str) -> MaterializedViewDef {
    MaterializedViewDef {
        name: name.to_string(),
        base_relations: vec!["base".to_string()],
        body_sql: "SELECT embedding FROM base".to_string(),
        column_aliases: Vec::new(),
        columns: vec![
            ColumnDef::new("label", ColumnType::Text, true),
            ColumnDef::new("n", ColumnType::Integer, true),
        ],
        populated: false,
    }
}

fn row(label: &str, n: i32) -> Vec<Value> {
    vec![Value::Text(label.to_string()), Value::Integer(n)]
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("ctx")
}

fn key(tenant: &str) -> ContextKey {
    ContextKey::from_context(&ctx(tenant))
}

fn unique_index(name: &str, table: &str, cols: &[&str]) -> IndexDef {
    IndexDef::new(
        name.to_string(),
        table.to_string(),
        crate::catalog::IndexKind::Scalar,
        cols.iter().map(|c| c.to_string()).collect(),
    )
    .with_unique(true)
}

/// alice・bob・carol の実体を持つ matview `mv` と、UNIQUE 索引 `ux`（label）・`uy`（n）を用意する。
fn setup(label: &str) -> (CleanupGuard, Storage) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let s = Storage::open(&path).expect("open");
    prepare(&s);
    (guard, s)
}

fn prepare(s: &Storage) {
    s.create_table(&base_schema()).expect("base");
    s.create_materialized_view(&def("mv")).expect("create");
    fill(s);
    s.create_index(&unique_index("ux", "mv", &["label"]))
        .expect("ux");
    s.create_index(&unique_index("uy", "mv", &["n"]))
        .expect("uy");
}

fn fill(s: &Storage) {
    s.replace_materialized_view_entities(
        "mv",
        &[
            (ctx("alice"), vec![row("a", 1)]),
            (ctx("bob"), vec![row("b", 2)]),
            (ctx("carol"), vec![row("c", 3)]),
        ],
        10,
    )
    .expect("fill");
}

fn index_def(s: &Storage, name: &str) -> IndexDef {
    s.list_indexes()
        .expect("list")
        .into_iter()
        .find(|d| d.name == name)
        .expect("index")
}

fn read(s: &Storage, index: &str, tenant: &str) -> UniqueValidity {
    let d = index_def(s, index);
    let rt = s.db().begin_read().expect("read");
    read_unique_validity(&rt, &d, &key(tenant)).expect("read validity")
}

fn apply_txn(s: &Storage, f: impl FnOnce(&redb::WriteTransaction)) {
    let txn = s.begin_write_txn().expect("txn");
    f(&txn);
    crate::recovery::commit_boundary::commit(txn).expect("commit");
}

fn mark(s: &Storage, index: &str, tenant: &str) {
    apply_txn(s, |t| {
        mark_unique_valid_in_txn(t, "mv", &key(tenant), index).expect("mark")
    });
}

/// 状態の表の生の内容（キーは (名前, 文脈バイト列)）。表が無ければ空。
fn raw(s: &Storage) -> BTreeMap<(String, Vec<u8>), Vec<u8>> {
    let rt = s.db().begin_read().expect("read");
    let mut out = BTreeMap::new();
    let Ok(t) = rt.open_table(MATVIEW_UNIQUE_VALIDITY_TABLE) else {
        return out;
    };
    for e in t.iter().expect("iter") {
        let (k, v) = e.expect("entry");
        let (n, c) = k.value();
        out.insert((n.to_string(), c.to_vec()), v.value().to_vec());
    }
    out
}

fn raw_of(s: &Storage, tenant: &str) -> Option<Vec<u8>> {
    raw(s)
        .get(&("mv".to_string(), key(tenant).as_bytes().to_vec()))
        .cloned()
}

fn put_raw(s: &Storage, tenant: &str, bytes: &[u8]) {
    apply_txn(s, |t| {
        let mut tbl = t
            .open_table_logged(MATVIEW_UNIQUE_VALIDITY_TABLE)
            .expect("open");
        tbl.insert(("mv", key(tenant).as_bytes()), bytes)
            .expect("insert");
    });
}

#[test]
fn legacy_database_without_state_reads_invalid() {
    let (_g, s) = setup("uv-legacy");
    assert!(raw(&s).is_empty());
    for t in ["alice", "bob", "carol"] {
        assert_eq!(read(&s, "ux", t), UniqueValidity::Invalid);
    }
    // 表があってもエントリが無ければ無効。
    mark(&s, "ux", "alice");
    apply_txn(&s, |t| {
        mark_unique_invalid_in_txn(t, "mv", &key("alice"), "ux").expect("invalid")
    });
    assert!(raw(&s).is_empty());
    assert_eq!(read(&s, "ux", "alice"), UniqueValidity::Invalid);
}

#[test]
fn three_contexts_are_independent() {
    let (_g, s) = setup("uv-three");
    mark(&s, "ux", "alice");
    assert_eq!(read(&s, "ux", "alice"), UniqueValidity::Valid);
    assert_eq!(read(&s, "ux", "bob"), UniqueValidity::Invalid);
    assert_eq!(read(&s, "ux", "carol"), UniqueValidity::Invalid);
    // 別の索引は有効にならない。
    assert_eq!(read(&s, "uy", "alice"), UniqueValidity::Invalid);

    let alice = raw_of(&s, "alice");
    mark(&s, "ux", "bob");
    assert_eq!(
        raw_of(&s, "alice"),
        alice,
        "bob の書き込みで alice が変わらない"
    );
    mark(&s, "ux", "carol");
    let bob = raw_of(&s, "bob");
    apply_txn(&s, |t| {
        mark_unique_invalid_in_txn(t, "mv", &key("carol"), "ux").expect("invalid")
    });
    assert_eq!(raw_of(&s, "alice"), alice);
    assert_eq!(raw_of(&s, "bob"), bob);
    assert_eq!(raw_of(&s, "carol"), None);
    assert_eq!(read(&s, "ux", "carol"), UniqueValidity::Invalid);
    // 文脈単位の消去も他文脈に触れない。
    apply_txn(&s, |t| {
        remove_context_unique_validity_in_txn(t, "mv", &key("bob")).expect("remove")
    });
    assert_eq!(raw_of(&s, "alice"), alice);
    assert_eq!(raw_of(&s, "bob"), None);
}

#[test]
fn malformed_state_reads_invalid_never_err() {
    let (_g, s) = setup("uv-malformed");
    mark(&s, "ux", "alice");
    let good = raw_of(&s, "alice").expect("good");

    let mut bad_version = good.clone();
    bad_version[0] = 9;
    let mut trailing = good.clone();
    trailing.push(0);
    let mut huge_count = good.clone();
    huge_count[1..5].copy_from_slice(&u32::MAX.to_le_bytes());
    let mut long_name = vec![VALIDITY_FORMAT_VERSION];
    long_name.extend_from_slice(&1u32.to_le_bytes());
    long_name.extend_from_slice(&u32::MAX.to_le_bytes());
    let mut bad_utf8 = vec![VALIDITY_FORMAT_VERSION];
    bad_utf8.extend_from_slice(&1u32.to_le_bytes());
    bad_utf8.extend_from_slice(&2u32.to_le_bytes());
    bad_utf8.extend_from_slice(&[0xff, 0xfe]);
    bad_utf8.extend_from_slice(&0u32.to_le_bytes());
    let cases: Vec<Vec<u8>> = vec![
        Vec::new(),
        bad_version,
        good[..good.len() - 1].to_vec(),
        trailing,
        huge_count,
        long_name,
        bad_utf8,
    ];
    for bytes in cases {
        put_raw(&s, "alice", &bytes);
        assert_eq!(
            read(&s, "ux", "alice"),
            UniqueValidity::Invalid,
            "{bytes:?}"
        );
    }
    // 列リストの不一致・未知の索引名。
    let mut entries = Entries::new();
    entries.insert("ux".to_string(), vec!["n".to_string()]);
    put_raw(&s, "alice", &encode_entries(&entries).expect("enc"));
    assert_eq!(read(&s, "ux", "alice"), UniqueValidity::Invalid);
    let mut entries = Entries::new();
    entries.insert("ghost".to_string(), vec!["label".to_string()]);
    put_raw(&s, "alice", &encode_entries(&entries).expect("enc"));
    assert_eq!(read(&s, "ux", "alice"), UniqueValidity::Invalid);

    // 壊れた値の上に有効を書くと、新しいエントリだけが有効になる。
    put_raw(&s, "alice", &[1, 255]);
    mark(&s, "uy", "alice");
    assert_eq!(read(&s, "uy", "alice"), UniqueValidity::Valid);
    assert_eq!(read(&s, "ux", "alice"), UniqueValidity::Invalid);
}

#[test]
fn state_without_entity_meta_reads_invalid() {
    let (_g, s) = setup("uv-no-meta");
    mark(&s, "ux", "alice");
    // 実体の無い文脈へ状態だけが残っても有効と読まない（読み取りの照合）。
    put_raw(&s, "zed", &raw_of(&s, "alice").expect("alice"));
    assert_eq!(read(&s, "ux", "zed"), UniqueValidity::Invalid);
}

#[test]
fn dropped_transaction_leaves_nothing() {
    let (_g, s) = setup("uv-rollback");
    let txn = s.begin_write_txn().expect("txn");
    mark_unique_valid_in_txn(&txn, "mv", &key("alice"), "ux").expect("mark");
    drop(txn);
    assert_eq!(read(&s, "ux", "alice"), UniqueValidity::Invalid);
    assert!(raw(&s).is_empty());

    // 同じ txn の後続操作が失敗して破棄された場合も残らない。
    let txn = s.begin_write_txn().expect("txn");
    mark_unique_valid_in_txn(&txn, "mv", &key("alice"), "ux").expect("mark");
    assert!(mark_unique_valid_in_txn(&txn, "mv", &key("alice"), "ghost").is_err());
    drop(txn);
    assert_eq!(read(&s, "ux", "alice"), UniqueValidity::Invalid);
}

#[test]
fn precondition_violations_error_and_write_nothing() {
    let (_g, s) = setup("uv-preconditions");
    s.create_index(&IndexDef::new(
        "plain".to_string(),
        "mv".to_string(),
        crate::catalog::IndexKind::Scalar,
        vec!["label".to_string()],
    ))
    .expect("plain");
    s.create_materialized_view(&def("other")).expect("other");
    s.create_index(&unique_index("uo", "other", &["label"]))
        .expect("uo");
    let txn = s.begin_write_txn().expect("txn");
    // 実体メタの無い文脈・存在しない索引・UNIQUE でない索引・別 matview の索引。
    assert!(mark_unique_valid_in_txn(&txn, "mv", &key("zed"), "ux").is_err());
    assert!(mark_unique_valid_in_txn(&txn, "mv", &key("alice"), "ghost").is_err());
    assert!(mark_unique_valid_in_txn(&txn, "mv", &key("alice"), "plain").is_err());
    assert!(mark_unique_valid_in_txn(&txn, "mv", &key("alice"), "uo").is_err());
    commit_txn(txn);
    assert!(raw(&s).is_empty());
    // 非 UNIQUE の宣言は有効と読まれない。
    assert_eq!(read(&s, "plain", "alice"), UniqueValidity::Invalid);
}

fn commit_txn(txn: crate::storage::GatedWriteTxn) {
    crate::recovery::commit_boundary::commit(txn).expect("commit");
}

#[test]
fn drop_index_removes_only_that_index_from_every_context() {
    let (_g, s) = setup("uv-drop-index");
    for t in ["alice", "bob", "carol"] {
        mark(&s, "ux", t);
        mark(&s, "uy", t);
    }
    s.drop_index("ux").expect("drop");
    for t in ["alice", "bob", "carol"] {
        assert_eq!(read(&s, "uy", t), UniqueValidity::Valid);
    }
    // 同名・同列で作り直しても古い有効を引き継がない。
    s.create_index(&unique_index("ux", "mv", &["label"]))
        .expect("recreate");
    for t in ["alice", "bob", "carol"] {
        assert_eq!(read(&s, "ux", t), UniqueValidity::Invalid);
    }
    s.drop_index("uy").expect("drop uy");
    assert!(raw(&s).is_empty(), "空になったキーは消える");
}

#[test]
fn drop_materialized_view_and_cascade_remove_all_state() {
    let (_g, s) = setup("uv-drop-mv");
    for t in ["alice", "bob", "carol"] {
        mark(&s, "ux", t);
    }
    s.drop_materialized_view("mv").expect("drop");
    assert!(raw(&s).is_empty());
    s.create_materialized_view(&def("mv")).expect("recreate");
    fill(&s);
    s.create_index(&unique_index("ux", "mv", &["label"]))
        .expect("ux");
    for t in ["alice", "bob", "carol"] {
        assert_eq!(read(&s, "ux", t), UniqueValidity::Invalid);
    }
    // 基表の DROP TABLE ... CASCADE による連鎖削除でも消える。
    mark(&s, "ux", "alice");
    s.drop_tables(&["base".to_string()], false, DropBehavior::Cascade)
        .expect("cascade");
    assert!(raw(&s).is_empty());
}

#[test]
fn rewriting_the_entities_clears_state() {
    let (_g, s) = setup("uv-rewrite");
    let all = |s: &Storage| {
        for t in ["alice", "bob", "carol"] {
            mark(s, "ux", t);
        }
    };
    all(&s);
    fill(&s);
    assert!(raw(&s).is_empty(), "全置換");
    all(&s);
    s.clear_materialized_view_entities("mv").expect("clear");
    assert!(raw(&s).is_empty(), "WITH NO DATA");
    fill(&s);
    all(&s);
    // REFRESH の流れ（旧実体の消去 → 文脈ごとの書き込み）。
    let txn = s.begin_write_txn().expect("txn");
    let d = begin_streamed_refresh_in_txn(&txn, "mv").expect("begin");
    assert!(raw(&s).len() == 3, "txn 内の消去は commit まで見えない");
    let mut seen = Vec::new();
    write_context_entity_in_txn(
        &txn,
        &d,
        &ctx("alice"),
        &[row("z", 9)],
        &mut seen,
        10,
        false,
    )
    .expect("write");
    finish_streamed_refresh_in_txn(&txn, &d, true).expect("finish");
    commit_txn(txn);
    assert!(raw(&s).is_empty());
    for t in ["alice", "bob", "carol"] {
        assert_eq!(read(&s, "ux", t), UniqueValidity::Invalid);
    }
    // write_context_entity_in_txn 単独でも、書き換えた文脈の古い有効を引き継がない。
    mark(&s, "ux", "alice");
    let txn = s.begin_write_txn().expect("txn");
    let mut seen = Vec::new();
    write_context_entity_in_txn(
        &txn,
        &d,
        &ctx("alice"),
        &[row("y", 8)],
        &mut seen,
        10,
        false,
    )
    .expect("write");
    commit_txn(txn);
    assert_eq!(read(&s, "ux", "alice"), UniqueValidity::Invalid);
}

#[test]
fn change_log_and_integrity_accept_the_state_table() {
    let path = unique_db_path("uv-change-log");
    let _g = CleanupGuard(path.clone());
    let mut s = Storage::open(&path).expect("open");
    s.enable_change_log().expect("enable");
    prepare(&s);
    mark(&s, "ux", "alice");
    assert_eq!(read(&s, "ux", "alice"), UniqueValidity::Valid);
    let report = s
        .verify_integrity(&crate::storage::IntegrityOptions::default())
        .expect("verify");
    assert!(report.is_consistent());
}
