//! TABLE-42 のポインタ。matview の UNIQUE 索引の文脈ごとの一意性の有効性（Issue #3858）の読み書き・消去を
//! Storage 水準で検証する（fail-closed の読み取り・3 文脈の独立・txn 破棄・DROP 系での消去・変更ログ・整合検査）。
//! Issue #3862 の記録経路（実体の書き込み・全置換・`CREATE UNIQUE INDEX` の走査成功時）もここで検証する。
//! 部品単体の検査は「状態なし」から始めるため、`setup` は準備で記録された状態を消してから返す。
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
    clear_state(&s);
    (guard, s)
}

/// 準備（実体の書き込み・索引作成）で記録された状態を全文脈ぶん消す。
fn clear_state(s: &Storage) {
    apply_txn(s, |t| {
        remove_all_unique_validity_with(t, "mv", false).expect("clear")
    });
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

/// 実行者 `tenant` の文脈で索引を作る（SQL 表層の `CREATE INDEX` と同じく実行者の文脈キーを渡す。#3865）。
fn create_index_as(s: &Storage, def: &IndexDef, tenant: &str) {
    s.create_index_bound(def, &[], None, None, Some(&key(tenant)), Default::default())
        .map_err(|_| ())
        .expect("create index as executor");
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

/// `mv` の現行の定義の世代（未帰属・定義なしなら 0）。
/// matview を作り直して世代を 2 以上へ進める（旧世代 `g - 1` が 0 にならず、復号できる旧世代になる）。
fn advance_generation(s: &Storage) {
    s.drop_materialized_view("mv").expect("drop");
    s.create_materialized_view(&def("mv")).expect("recreate");
    fill(s);
    s.create_index(&unique_index("ux", "mv", &["label"]))
        .expect("ux");
    s.create_index(&unique_index("uy", "mv", &["n"]))
        .expect("uy");
    clear_state(s);
    assert!(current_gen(s) >= 2, "generation must be advanced");
}

fn current_gen(s: &Storage) -> u64 {
    let rt = s.db().begin_read().expect("read");
    match super::super::entity_location::resolve_in(&rt, "mv").expect("resolve") {
        super::super::entity_location::Resolved::At(loc, _) => loc.generation(),
        _ => 0,
    }
}

/// 世代つき（v2）の値を現行の世代で符号化する。
fn enc(s: &Storage, entries: &Entries) -> Vec<u8> {
    encode_entries(current_gen(s), entries).expect("enc")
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
    advance_generation(&s);
    mark(&s, "ux", "alice");
    let good = raw_of(&s, "alice").expect("good");

    let mut bad_version = good.clone();
    bad_version[0] = 9;
    let mut trailing = good.clone();
    trailing.push(0);
    let mut huge_count = good.clone();
    huge_count[9..13].copy_from_slice(&u32::MAX.to_le_bytes());
    let g = current_gen(&s);
    let mut zero_gen = good.clone();
    zero_gen[1..9].copy_from_slice(&0u64.to_le_bytes());
    let mut older_gen = good.clone();
    older_gen[1..9].copy_from_slice(&(g - 1).to_le_bytes());
    let mut newer_gen = good.clone();
    newer_gen[1..9].copy_from_slice(&(g + 1).to_le_bytes());
    let mut long_name = vec![VALIDITY_FORMAT_VERSION];
    long_name.extend_from_slice(&g.to_le_bytes());
    long_name.extend_from_slice(&1u32.to_le_bytes());
    long_name.extend_from_slice(&u32::MAX.to_le_bytes());
    let mut bad_utf8 = vec![VALIDITY_FORMAT_VERSION];
    bad_utf8.extend_from_slice(&g.to_le_bytes());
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
        zero_gen,
        older_gen,
        newer_gen,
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
    put_raw(&s, "alice", &enc(&s, &entries));
    assert_eq!(read(&s, "ux", "alice"), UniqueValidity::Invalid);
    let mut entries = Entries::new();
    entries.insert("ghost".to_string(), vec!["label".to_string()]);
    put_raw(&s, "alice", &enc(&s, &entries));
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
    let old_ux = index_def(&s, "ux");
    for t in ["alice", "bob", "carol"] {
        mark(&s, "ux", t);
        mark(&s, "uy", t);
    }
    s.drop_index("ux").expect("drop");
    for t in ["alice", "bob", "carol"] {
        assert_eq!(read(&s, "uy", t), UniqueValidity::Valid);
        let rt = s.db().begin_read().expect("read");
        assert_eq!(
            read_unique_validity(&rt, &old_ux, &key(t)).expect("read"),
            UniqueValidity::Invalid,
            "DROP 後に古い宣言で読んでも有効にならない"
        );
    }
    for v in raw(&s).values() {
        let (_, entries) = decode_entries(v).expect("decode");
        assert!(!entries.contains_key("ux"), "DROP 直後の状態に ux が無い");
    }
    // 同名・同列で作り直すと、実行者（alice）の文脈だけが有効になる（Issue #3865）。bob・carol は
    // DROP で消えた古い状態を引き継がず、欠落のまま無効（#3858 の不変条件）。
    create_index_as(&s, &unique_index("ux", "mv", &["label"]), "alice");
    assert_eq!(read(&s, "ux", "alice"), UniqueValidity::Valid);
    for t in ["bob", "carol"] {
        assert_eq!(read(&s, "ux", t), UniqueValidity::Invalid, "{t}");
    }
    s.drop_index("ux").expect("drop ux");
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
    // 宣言が無い間の実体の書き込みは状態を作らない。
    assert!(raw(&s).is_empty());
    // 索引を作ると、実行者（alice）の文脈だけが有効になる（Issue #3865）。
    create_index_as(&s, &unique_index("ux", "mv", &["label"]), "alice");
    assert_eq!(read(&s, "ux", "alice"), UniqueValidity::Valid);
    for t in ["bob", "carol"] {
        assert_eq!(read(&s, "ux", t), UniqueValidity::Invalid, "{t}");
    }
    // 基表の DROP TABLE ... CASCADE による連鎖削除でも消える。
    s.drop_tables(&["base".to_string()], false, DropBehavior::Cascade)
        .expect("cascade");
    assert!(raw(&s).is_empty());
}

#[test]
fn rewriting_the_entities_judges_again_and_never_inherits() {
    let (_g, s) = setup("uv-rewrite");
    let all_valid = |s: &Storage, expected: &[&str]| {
        for t in ["alice", "bob", "carol"] {
            let want = if expected.contains(&t) {
                UniqueValidity::Valid
            } else {
                UniqueValidity::Invalid
            };
            for ix in ["ux", "uy"] {
                assert_eq!(read(s, ix, t), want, "{ix} {t}");
            }
        }
    };
    // 全置換: 書いた文脈は新しい実体で判定し直されて有効になる。
    fill(&s);
    all_valid(&s, &["alice", "bob", "carol"]);
    // 一部の文脈だけを書く全置換: 書かなかった文脈は無効。
    s.replace_materialized_view_entities("mv", &[(ctx("alice"), vec![row("a", 1)])], 10)
        .expect("alice only");
    all_valid(&s, &["alice"]);
    // WITH NO DATA。
    s.clear_materialized_view_entities("mv").expect("clear");
    // 旧世代の状態は物理的に残るが、現行の世代のメタが無いので全文脈・全索引が無効（関門。Issue #3948）。
    assert_eq!(raw(&s).len(), 1, "WITH NO DATA は状態表を消さない");
    all_valid(&s, &[]);
    fill(&s);
    // REFRESH の流れ（旧実体の消去 → 文脈ごとの書き込み）。alice だけを書く。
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
    all_valid(&s, &["alice"]);
    assert_eq!(raw(&s).len(), 1);
    // 重複する行で書き換えた文脈は一意性違反になり、txn を破棄すると旧状態が残る。
    let before = raw(&s);
    let txn = s.begin_write_txn().expect("txn");
    let d = begin_streamed_refresh_in_txn(&txn, "mv").expect("begin");
    let mut seen = Vec::new();
    let err = write_context_entity_in_txn(
        &txn,
        &d,
        &ctx("alice"),
        &[row("dup", 1), row("dup", 2)],
        &mut seen,
        10,
        false,
    )
    .expect_err("duplicate");
    assert!(matches!(err, CatalogError::UniqueConstraintViolation));
    assert!(super::super::is_context_local_failure(&err));
    drop(txn);
    assert_eq!(raw(&s), before);
    all_valid(&s, &["alice"]);
}

#[test]
fn zero_and_one_row_contexts_are_valid() {
    let (_g, s) = setup("uv-small");
    s.replace_materialized_view_entities(
        "mv",
        &[(ctx("alice"), Vec::new()), (ctx("bob"), vec![row("b", 2)])],
        10,
    )
    .expect("fill");
    for t in ["alice", "bob"] {
        assert_eq!(read(&s, "ux", t), UniqueValidity::Valid, "{t}");
    }
    assert_eq!(read(&s, "ux", "carol"), UniqueValidity::Invalid);
}

#[test]
fn only_eligible_declarations_are_recorded() {
    let (_g, s) = setup("uv-eligible");
    s.create_index(&IndexDef::new(
        "plain".to_string(),
        "mv".to_string(),
        crate::catalog::IndexKind::Scalar,
        vec!["label".to_string()],
    ))
    .expect("plain");
    fill(&s);
    let (_, entries) = decode_entries(&raw_of(&s, "alice").expect("alice")).expect("decode");
    assert_eq!(
        entries.keys().map(String::as_str).collect::<Vec<_>>(),
        vec!["ux", "uy"]
    );
    assert_eq!(read(&s, "plain", "alice"), UniqueValidity::Invalid);
}

#[test]
fn create_unique_index_prunes_stale_and_survives_corrupt_values() {
    let (_g, s) = setup("uv-prune");
    // 壊れた値・現在の宣言に無いエントリ・列リストが食い違うエントリがあっても、
    // CREATE UNIQUE INDEX は論理エラーにならず、実行者（alice）の文脈だけで新しい索引が（既存の一致する
    // ものと共に）有効になる。他文脈（bob・carol）の値は壊れていても触れない（Issue #3865）。
    put_raw(&s, "alice", &[1, 255]);
    let mut entries = Entries::new();
    entries.insert("ghost".to_string(), vec!["label".to_string()]);
    entries.insert("ux".to_string(), vec!["n".to_string()]);
    put_raw(&s, "bob", &enc(&s, &entries));
    let bob_before = raw_of(&s, "bob");
    create_index_as(&s, &unique_index("uz", "mv", &["label", "n"]), "alice");
    assert_eq!(read(&s, "uz", "alice"), UniqueValidity::Valid);
    for t in ["bob", "carol"] {
        assert_eq!(read(&s, "uz", t), UniqueValidity::Invalid, "{t}");
    }
    assert_eq!(read(&s, "ux", "alice"), UniqueValidity::Invalid);
    assert_eq!(raw_of(&s, "bob"), bob_before, "bob の値は触れられない");
    let (_, alice) = decode_entries(&raw_of(&s, "alice").expect("alice")).expect("decode");
    assert_eq!(
        alice.keys().map(String::as_str).collect::<Vec<_>>(),
        vec!["uz"]
    );
}

#[test]
fn matview_without_declarations_creates_no_state_table() {
    let path = unique_db_path("uv-no-decl");
    let _g = CleanupGuard(path.clone());
    let s = Storage::open(&path).expect("open");
    s.create_table(&base_schema()).expect("base");
    s.create_materialized_view(&def("mv")).expect("create");
    fill(&s);
    let rt = s.db().begin_read().expect("read");
    assert!(matches!(
        rt.open_table(MATVIEW_UNIQUE_VALIDITY_TABLE),
        Err(redb::TableError::TableDoesNotExist(_))
    ));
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

/// 集約関数（#3864）の判定。実行者 `tenant` について読み、`Err` は panic にする。
fn eligible(s: &Storage, tenant: &str) -> bool {
    let txn = s.begin_write_txn().expect("txn");
    super::super::concurrent_refresh_eligible_in_txn(&txn, "mv", &key(tenant)).expect("eligible")
}

#[test]
fn concurrent_eligibility_without_declarations_or_with_non_unique_only_is_false() {
    let path = unique_db_path("uv-elig-none");
    let _g = CleanupGuard(path.clone());
    let s = Storage::open(&path).expect("open");
    s.create_table(&base_schema()).expect("base");
    s.create_materialized_view(&def("mv")).expect("create");
    fill(&s);
    assert!(!eligible(&s, "alice"));
    let non_unique = IndexDef::new(
        "nx".to_string(),
        "mv".to_string(),
        crate::catalog::IndexKind::Scalar,
        vec!["label".to_string()],
    );
    s.create_index(&non_unique).expect("nx");
    assert!(!eligible(&s, "alice"));
}

#[test]
fn concurrent_eligibility_reads_only_the_refreshers_own_state() {
    let (_g, s) = setup("uv-elig-own");
    // 印なし（既存 DB 相当）は不適格。
    assert!(!eligible(&s, "alice"));
    // 他文脈だけが有効でも、実行者は不適格。
    mark(&s, "ux", "bob");
    mark(&s, "ux", "carol");
    assert!(!eligible(&s, "alice"));
    // 実行者が有効なら、他文脈が無効・印なしでも適格。
    mark(&s, "ux", "alice");
    assert!(eligible(&s, "alice"));
    assert!(eligible(&s, "bob"));
    apply_txn(&s, |t| {
        remove_context_unique_validity_in_txn(t, "mv", &key("bob")).expect("remove")
    });
    assert!(eligible(&s, "alice"));
    apply_txn(&s, |t| {
        let generation = super::super::current_generation_in(t, "mv").expect("gen");
        super::super::delete_all_meta_in_txn(t, "mv", generation).expect("meta")
    });
    // 実体メタが無ければ、状態が残っていても不適格（fail-closed）。
    assert!(!eligible(&s, "alice"));
}

#[test]
fn concurrent_eligibility_treats_broken_or_mismatched_state_as_ineligible() {
    let (_g, s) = setup("uv-elig-broken");
    put_raw(&s, "alice", &[0xff, 0x00, 0x01]);
    assert!(!eligible(&s, "alice"));
    // 宣言（label）と列リストが違うエントリ。
    let mut entries = Entries::new();
    entries.insert("ux".to_string(), vec!["n".to_string()]);
    put_raw(&s, "alice", &enc(&s, &entries));
    assert!(!eligible(&s, "alice"));
}

/// 走査の上限は差し替えられないため単体で固定する（上限の値は変えない）。
/// 上限ちょうどは通り、1 行超過は固定文言で失敗し、他文脈の記録は変わらない。
#[test]
fn create_unique_index_over_the_scan_cap_fails_closed_and_keeps_other_contexts_validity() {
    use crate::catalog::CreateIndexError;
    use crate::result_limits::MAX_RESULT_ROWS_HARD_CAP;
    let (_g, s) = setup("uv-scan-cap");
    mark(&s, "ux", "bob");
    mark(&s, "uy", "carol");
    assert_eq!(read(&s, "ux", "bob"), UniqueValidity::Valid);
    assert_eq!(read(&s, "uy", "carol"), UniqueValidity::Valid);

    let lineage = super::super::test_support::lineage_of(&s, "mv");
    let rows: Vec<Vec<Value>> = (0..MAX_RESULT_ROWS_HARD_CAP)
        .map(|i| row(&format!("r{i}"), i as i32))
        .collect();
    super::super::test_support::put_entity_raw(
        &s,
        "mv",
        lineage.generation,
        lineage.version,
        &ctx("alice"),
        &rows,
    );

    // 上限ちょうどは走査できる。
    let uz = unique_index("uz", "mv", &["label"]);
    s.create_index_bound(
        &uz,
        &[],
        None,
        None,
        Some(&key("alice")),
        Default::default(),
    )
    .map_err(|_| ())
    .expect("exactly at the cap");
    assert_eq!(read(&s, "uz", "alice"), UniqueValidity::Valid);
    s.drop_index("uz").expect("drop");

    // 行表へ 1 行だけ直接足して超過させる（メタの件数は上限内のまま）。
    let txn = s.begin_write_txn().expect("txn");
    {
        let name = super::super::test_support::current_rows_table(&s, "mv");
        let rows_def: super::super::MatviewRowsDef = redb::TableDefinition::new(&name);
        let columns = s
            .materialized_view_definition("mv")
            .expect("def")
            .expect("matview")
            .columns;
        let schema = TableSchema::new("mv", columns);
        let encoded = crate::row_codec::encode_row(
            &schema,
            "alice",
            Visibility::Private,
            &row("over-cap", -1),
        )
        .expect("enc");
        let mut t = txn.open_table(rows_def).expect("rows");
        t.insert(
            (key("alice").as_bytes(), MAX_RESULT_ROWS_HARD_CAP as u64),
            encoded.as_slice(),
        )
        .expect("insert");
    }
    crate::storage::commit_log::note_ddl(&txn, "mv");
    crate::catalog::bump_table_generation_in_txn(&txn, "mv").expect("bump");
    crate::recovery::commit_boundary::commit(txn).expect("commit");

    let before = raw(&s);
    let names = |s: &Storage| -> Vec<String> {
        s.list_indexes()
            .expect("list")
            .into_iter()
            .map(|d| d.name)
            .collect()
    };
    let names_before = names(&s);
    match s.create_index_bound(
        &uz,
        &[],
        None,
        None,
        Some(&key("alice")),
        Default::default(),
    ) {
        Err(CreateIndexError::Catalog(CatalogError::CorruptSchema(m))) => {
            assert_eq!(m, "materialized view entity row count out of range");
        }
        other => panic!("expected CorruptSchema, got ok={}", other.is_ok()),
    }
    assert_eq!(raw(&s), before, "validity records must not change");
    assert_eq!(names(&s), names_before);
    assert_eq!(read(&s, "ux", "bob"), UniqueValidity::Valid);
    assert_eq!(read(&s, "uy", "carol"), UniqueValidity::Valid);
    assert_eq!(read(&s, "ux", "alice"), UniqueValidity::Invalid);
    assert_eq!(read(&s, "uy", "alice"), UniqueValidity::Invalid);
}

/// 稼働中バックアップの複製は、元と同じ記録を読み、記録の無い文脈を無効として読む。
#[test]
fn live_backup_copy_reads_the_same_unique_validity_and_missing_contexts_as_invalid() {
    let dir = crate::test_util::temp_db::TempDir::new("uv-backup-copy-dest");
    let dest = dir.path().join("copy.redb");
    let (_g, s) = setup("uv-backup-copy");
    mark(&s, "ux", "alice");
    mark(&s, "uy", "bob");
    let before = raw(&s);
    assert!(!before.is_empty());

    s.export_snapshot(&dest).expect("export");
    // export 後の書き込みは複製に入らない。
    mark(&s, "ux", "carol");
    assert_eq!(read(&s, "ux", "carol"), UniqueValidity::Valid);

    let copy = Storage::open(&dest).expect("open copy");
    assert_eq!(raw(&copy), before);
    assert_eq!(read(&copy, "ux", "alice"), UniqueValidity::Valid);
    assert_eq!(read(&copy, "uy", "bob"), UniqueValidity::Valid);
    assert_eq!(read(&copy, "ux", "carol"), UniqueValidity::Invalid);
    assert_eq!(read(&copy, "ux", "dave"), UniqueValidity::Invalid);
    assert!(copy
        .verify_integrity(&crate::storage::IntegrityOptions::default())
        .expect("verify")
        .is_consistent());
}

/// 世代なし（v1）の値を組む（載せる版以外は v2 と同じ並び）。
fn v1_value(entries: &Entries) -> Vec<u8> {
    let mut out = vec![1u8];
    push_count(&mut out, entries.len()).expect("count");
    for (index, columns) in entries {
        push_str(&mut out, index).expect("index");
        push_count(&mut out, columns.len()).expect("cols");
        for c in columns {
            push_str(&mut out, c).expect("col");
        }
    }
    out
}

fn ux_entries() -> Entries {
    let mut entries = Entries::new();
    entries.insert("ux".to_string(), vec!["label".to_string()]);
    entries
}

#[test]
fn v1_state_reads_invalid_even_with_entity_meta_and_matching_entries() {
    let (_g, s) = setup("uv-v1-invalid");
    put_raw(&s, "alice", &v1_value(&ux_entries()));
    assert_eq!(read(&s, "ux", "alice"), UniqueValidity::Invalid);
    // v1 の上に有効を書くと、v2 の新しいエントリだけが有効になる。
    mark(&s, "uy", "alice");
    assert_eq!(read(&s, "uy", "alice"), UniqueValidity::Valid);
    assert_eq!(read(&s, "ux", "alice"), UniqueValidity::Invalid);
    let (g, _) = decode_entries(&raw_of(&s, "alice").expect("alice")).expect("v2");
    assert_eq!(g, current_gen(&s));
}

#[test]
fn state_of_another_generation_reads_invalid_and_is_not_inherited() {
    let (_g, s) = setup("uv-other-gen");
    advance_generation(&s);
    let other = encode_entries(current_gen(&s) + 1, &ux_entries()).expect("enc");
    put_raw(&s, "alice", &other);
    assert_eq!(read(&s, "ux", "alice"), UniqueValidity::Invalid);
    mark(&s, "uy", "alice");
    assert_eq!(read(&s, "uy", "alice"), UniqueValidity::Valid);
    assert_eq!(read(&s, "ux", "alice"), UniqueValidity::Invalid);

    // CREATE UNIQUE INDEX 相当の記録も、別の世代のエントリを引き継がない。
    let older = encode_entries(current_gen(&s) - 1, &ux_entries()).expect("enc");
    put_raw(&s, "bob", &older);
    let ux = index_def(&s, "ux");
    let uy = index_def(&s, "uy");
    apply_txn(&s, |t| {
        mark_index_valid_for_context_in_txn(t, &uy, &[ux.clone(), uy.clone()], &key("bob"))
            .expect("mark");
    });
    assert_eq!(read(&s, "uy", "bob"), UniqueValidity::Valid);
    assert_eq!(read(&s, "ux", "bob"), UniqueValidity::Invalid);
}

#[test]
fn drop_index_keeps_the_stored_generation_and_removes_v1_values() {
    let (_g, s) = setup("uv-drop-index-gen");
    mark(&s, "ux", "alice");
    mark(&s, "uy", "alice");
    let (before, _) = decode_entries(&raw_of(&s, "alice").expect("alice")).expect("v2");
    put_raw(&s, "bob", &v1_value(&ux_entries()));
    apply_txn(&s, |t| {
        remove_index_unique_validity_in_txn(t, "mv", "ux").expect("remove");
    });
    let (after, entries) = decode_entries(&raw_of(&s, "alice").expect("alice")).expect("v2");
    assert_eq!(after, before, "残すエントリは保存された世代のまま");
    assert_eq!(entries.keys().collect::<Vec<_>>(), vec!["uy"]);
    assert_eq!(read(&s, "uy", "alice"), UniqueValidity::Valid);
    assert!(raw_of(&s, "bob").is_none(), "v1 の値はキーごと消える");
}

#[test]
fn zero_generation_is_never_encoded() {
    let (_g, s) = setup("uv-zero-gen");
    let defs = vec![index_def(&s, "ux")];
    assert!(encode_eligible_entries(&defs, 0).expect("enc").is_none());
    assert!(encode_eligible_entries(&defs, 1).expect("enc").is_some());
}
