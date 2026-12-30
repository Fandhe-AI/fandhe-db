//! TABLE-42 (2)(5)(6) のポインタ。matview の定義 codec・文脈単位の実体ストア・名前空間・
//! 依存ガード・索引宣言・DROP を Storage 水準で検証する（SQL 表層の配線は `sql::ddl`・`core.rs`、
//! Issue #1664〜#1667）。
use super::test_support::{
    current_rows_table, lineage_of, put_entity_raw, revert_to_legacy_layout,
    revert_to_pre_keyed_layout,
};
use super::*;
use crate::catalog::{ArrayType, CascadedObject, DropBehavior, EnumTypeDef, IndexDef, IndexKind};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use redb::TableHandle;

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

fn open(label: &str) -> (CleanupGuard, std::path::PathBuf, Storage) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open");
    storage.create_table(&base_schema()).expect("base");
    (guard, path, storage)
}

fn table_names(s: &Storage) -> Vec<String> {
    let rt = s.db().begin_read().expect("read");
    rt.list_tables()
        .expect("list")
        .map(|t| t.name().to_string())
        .collect()
}

#[test]
fn def_codec_roundtrips_and_rejects_corruption() {
    let mut d = def("mv");
    d.column_aliases = vec!["a".to_string(), "b".to_string()];
    let lin = MatviewLineage {
        generation: 7,
        version: 1,
    };
    let bytes = encode_materialized_view_def(&d, lin).expect("encode");
    assert_eq!(
        decode_materialized_view_def("mv", &bytes).expect("decode"),
        d
    );
    for cut in [0, 1, 5, bytes.len() - 1] {
        assert!(matches!(
            decode_materialized_view_def("mv", &bytes[..cut]),
            Err(CatalogError::CorruptSchema(_))
        ));
    }
    let mut trailing = bytes.clone();
    trailing.push(0);
    assert!(matches!(
        decode_materialized_view_def("mv", &trailing),
        Err(CatalogError::CorruptSchema(_))
    ));
    let mut huge = d.clone();
    huge.body_sql = "x".repeat(MAX_VIEW_BODY_BYTES + 1);
    assert!(matches!(
        validate_encode_def_v1_layout(&huge),
        Err(CatalogError::ViewLimitExceeded(_))
    ));
}

#[test]
fn enum_and_enum_array_columns_are_rejected_on_save() {
    let enum_def = std::sync::Arc::new(EnumTypeDef {
        name: "mood".to_string(),
        labels: vec!["a".to_string(), "b".to_string()],
    });
    let arr = ArrayType::new_enum(enum_def.clone(), 4).expect("array");
    let arr2 = ArrayType::new_enum(enum_def.clone(), 4)
        .and_then(|a| a.with_ndims(2))
        .expect("array2");
    for ty in [
        ColumnType::Enum(enum_def),
        ColumnType::Array(arr),
        ColumnType::Array(arr2),
    ] {
        let mut d = def("mv");
        d.columns.push(ColumnDef::new("e", ty, true));
        assert!(matches!(
            validate_encode_def_v1_layout(&d),
            Err(CatalogError::Invalid(_))
        ));
    }
}

#[test]
fn context_key_distinguishes_visibility_sets_and_tenants() {
    let full = ContextKey::from_context(&ctx("a"));
    let public_only = ContextKey::from_context(&PolicyContext::new("a").expect("ctx"));
    assert_ne!(full, public_only);
    assert_ne!(full, ContextKey::from_context(&ctx("b")));
    assert_eq!(full, ContextKey::from_context(&ctx("a")));
    // マルチバイトのテナント ID でも完全一致で区別される。
    assert_ne!(
        ContextKey::from_context(&ctx("あ")),
        ContextKey::from_context(&ctx("い"))
    );
}

/// 作成直後は未実体化で、定義は往復一致する。
#[test]
fn created_matview_is_unpopulated_for_every_context() {
    let (_g, _p, s) = open("mv-created");
    s.create_materialized_view(&def("mv")).expect("create");
    let got = s
        .materialized_view_definition("mv")
        .expect("def")
        .expect("some");
    assert!(!got.populated);
    assert_eq!(got.columns, def("mv").columns);
    assert_eq!(
        s.read_materialized_view("mv", &ctx("a")).expect("read"),
        None
    );
    assert!(matches!(
        s.read_materialized_view("nope", &ctx("a")),
        Err(CatalogError::ViewNotFound(_))
    ));
}

/// AC1 とテナント境界: 文脈ごとに自分の行だけを書いた順で読める。再オープン後も同じ。
#[test]
fn entities_are_isolated_per_context_and_persist() {
    let (_g, path, s) = open("mv-isolation");
    s.create_materialized_view(&def("mv")).expect("create");
    let a = ctx("a");
    let b = ctx("b");
    s.replace_materialized_view_entities(
        "mv",
        &[
            (a.clone(), vec![row("a1", 1), row("a2", 2), row("a0", 0)]),
            (b.clone(), vec![row("b1", 9)]),
        ],
        10,
    )
    .expect("replace");
    let ea = s
        .read_materialized_view("mv", &a)
        .expect("read")
        .expect("a");
    assert_eq!(ea.rows, vec![row("a1", 1), row("a2", 2), row("a0", 0)]);
    let eb = s
        .read_materialized_view("mv", &b)
        .expect("read")
        .expect("b");
    assert_eq!(eb.rows, vec![row("b1", 9)]);
    // Public のみの同テナント文脈・実体のないテナントは未実体化（存在・件数を観測させない）。
    let public_only = PolicyContext::new("a").expect("ctx");
    assert_eq!(
        s.read_materialized_view("mv", &public_only).expect("r"),
        None
    );
    assert_eq!(s.read_materialized_view("mv", &ctx("c")).expect("r"), None);
    assert!(
        s.materialized_view_definition("mv")
            .expect("d")
            .expect("s")
            .populated
    );
    drop(s);
    let s = Storage::open(&path).expect("reopen");
    let ea = s
        .read_materialized_view("mv", &a)
        .expect("read")
        .expect("a");
    assert_eq!(ea.rows.len(), 3);
}

#[test]
fn replace_swaps_all_entities_and_clear_empties() {
    let (_g, _p, s) = open("mv-replace");
    s.create_materialized_view(&def("mv")).expect("create");
    let (a, b) = (ctx("a"), ctx("b"));
    s.replace_materialized_view_entities(
        "mv",
        &[
            (a.clone(), vec![row("x", 1)]),
            (b.clone(), vec![row("y", 2)]),
        ],
        10,
    )
    .expect("first");
    s.replace_materialized_view_entities("mv", &[(a.clone(), vec![row("z", 3)])], 10)
        .expect("second");
    assert_eq!(
        s.read_materialized_view("mv", &a)
            .expect("r")
            .expect("a")
            .rows,
        vec![row("z", 3)]
    );
    assert_eq!(s.read_materialized_view("mv", &b).expect("r"), None);
    s.clear_materialized_view_entities("mv").expect("clear");
    assert_eq!(s.read_materialized_view("mv", &a).expect("r"), None);
    assert!(
        !s.materialized_view_definition("mv")
            .expect("d")
            .expect("s")
            .populated
    );
}

#[test]
fn failed_replace_keeps_old_entities() {
    let (_g, _p, s) = open("mv-atomic");
    s.create_materialized_view(&def("mv")).expect("create");
    let a = ctx("a");
    s.replace_materialized_view_entities("mv", &[(a.clone(), vec![row("old", 1)])], 2)
        .expect("first");
    let bad_type = vec![Value::Integer(1), Value::Integer(1)];
    let cases: Vec<Vec<(PolicyContext, Vec<Vec<Value>>)>> = vec![
        vec![(a.clone(), vec![row("1", 1), row("2", 2), row("3", 3)])],
        vec![(a.clone(), vec![row("ok", 1), bad_type])],
        vec![
            (a.clone(), vec![row("1", 1)]),
            (a.clone(), vec![row("2", 2)]),
        ],
    ];
    for entities in cases {
        assert!(s
            .replace_materialized_view_entities("mv", &entities, 2)
            .is_err());
        assert_eq!(
            s.read_materialized_view("mv", &a)
                .expect("r")
                .expect("a")
                .rows,
            vec![row("old", 1)]
        );
    }
    // 上限ちょうどは通り、合計が上限を超えても文脈ごとなら通る。
    s.replace_materialized_view_entities(
        "mv",
        &[
            (a.clone(), vec![row("1", 1), row("2", 2)]),
            (ctx("b"), vec![row("3", 3), row("4", 4)]),
        ],
        2,
    )
    .expect("per-context limit");
}

#[test]
fn drop_removes_everything_and_recreate_starts_empty() {
    let (_g, _p, s) = open("mv-drop");
    s.create_materialized_view(&def("mv")).expect("create");
    let a = ctx("a");
    s.replace_materialized_view_entities("mv", &[(a.clone(), vec![row("x", 1)])], 10)
        .expect("replace");
    let rows_table = current_rows_table(&s, "mv");
    assert!(table_names(&s).contains(&rows_table));
    let old_generation = lineage_of(&s, "mv").generation;
    s.drop_materialized_view("mv").expect("drop");
    assert!(s.materialized_view_definition("mv").expect("d").is_none());
    // 実体は DROP の txn で消さず、（名前・世代）の掃除要求が覆う（掃除ジョブ #3949 まで物理的に残る。Issue #3947）。
    assert!(table_names(&s).contains(&rows_table));
    assert!(cleanup_request_of(&s, "mv", old_generation));
    s.create_materialized_view(&def("mv")).expect("recreate");
    assert!(lineage_of(&s, "mv").generation > old_generation);
    assert_eq!(s.read_materialized_view("mv", &a).expect("r"), None);
    assert_ne!(current_rows_table(&s, "mv"), rows_table);
    assert!(matches!(
        s.drop_materialized_view("none"),
        Err(CatalogError::ViewNotFound(_))
    ));
}

#[test]
fn corrupted_entities_fail_closed() {
    let (_g, _p, s) = open("mv-corrupt");
    s.create_materialized_view(&def("mv")).expect("create");
    let a = ctx("a");
    s.replace_materialized_view_entities("mv", &[(a.clone(), vec![row("x", 1)])], 10)
        .expect("replace");
    let key = ContextKey::from_context(&a);
    let loc =
        entity_location::EntityLocation::at("mv", lineage_of(&s, "mv").generation).expect("loc");
    let meta_key = loc.meta_key(&key);
    // メタの row_count を実際の行数と食い違わせる。
    let txn = s.begin_write_txn().expect("w");
    {
        let mut meta = txn.open_table(GENERATION_ENTITY_META_TABLE).expect("meta");
        meta.insert(
            ("mv", meta_key.as_slice()),
            entity_location::encode_meta_v2(1, 5).as_slice(),
        )
        .expect("ins");
    }
    crate::storage::commit_log::note_ddl(&txn, "mv");
    bump_table_generation_in_txn(&txn, "mv").expect("bump");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
    assert!(matches!(
        s.read_materialized_view("mv", &a),
        Err(CatalogError::CorruptSchema(_))
    ));
    // 行ヘッダのテナントが別テナント。
    let schema = TableSchema::new("mv".to_string(), def("mv").columns);
    let foreign =
        row_codec::encode_row(&schema, "b", Visibility::Private, &row("x", 1)).expect("enc");
    let txn = s.begin_write_txn().expect("w");
    {
        let mut meta = txn.open_table(GENERATION_ENTITY_META_TABLE).expect("meta");
        meta.insert(
            ("mv", meta_key.as_slice()),
            entity_location::encode_meta_v2(1, 1).as_slice(),
        )
        .expect("ins");
        let name = loc.rows_table_name();
        let rows_def: MatviewRowsDef = TableDefinition::new(&name);
        let mut rows = txn.open_table(rows_def).expect("rows");
        rows.insert((key.as_bytes(), 0u64), foreign.as_slice())
            .expect("ins");
    }
    crate::storage::commit_log::note_ddl(&txn, "mv");
    bump_table_generation_in_txn(&txn, "mv").expect("bump");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
    assert!(matches!(
        s.read_materialized_view("mv", &a),
        Err(CatalogError::CorruptSchema(_))
    ));
}

#[test]
fn read_and_definition_do_not_create_tables() {
    let (_g, _p, s) = open("mv-no-create");
    // write txn の存在検査は redb の仕様で空表を作りうるため、読み取り API の前後差で見る。
    let before = table_names(&s);
    assert!(s.materialized_view_definition("mv").expect("d").is_none());
    assert!(matches!(
        s.read_materialized_view("mv", &ctx("a")),
        Err(CatalogError::ViewNotFound(_))
    ));
    assert_eq!(table_names(&s), before);
}

#[test]
fn namespace_is_shared_with_tables_views_and_indexes() {
    let (_g, _p, s) = open("mv-namespace");
    s.create_materialized_view(&def("mv")).expect("create");
    assert!(s.relation_name_exists("mv").expect("exists"));
    // matview 名で表・ビュー・改名先を作ると 42P07 系。
    let t = TableSchema::new(
        "mv",
        vec![ColumnDef::new("e", ColumnType::Vector(2), false)],
    );
    assert!(matches!(
        s.create_table(&t),
        Err(CatalogError::TableAlreadyExists(_))
    ));
    assert!(matches!(
        s.create_view("mv", "base", "SELECT embedding FROM base"),
        Err(CatalogError::TableAlreadyExists(_))
    ));
    // CREATE OR REPLACE VIEW も matview 名とは衝突し、VIEWS_TABLE へ書かない（fail-closed）。
    assert!(matches!(
        s.create_or_replace_view("mv", "base", "SELECT embedding FROM base", &[], None),
        Err(CatalogError::WrongObjectKind(_))
    ));
    assert!(s.view_definition("mv").expect("view").is_none());
    s.create_table(&TableSchema::new(
        "other",
        vec![ColumnDef::new("e", ColumnType::Vector(2), false)],
    ))
    .expect("other");
    assert!(s.alter_table_rename("other", "mv").is_err());
    assert!(s.relation_name_exists("other").expect("e"));
    // 既存の名前で matview を作ると 42P07、参照先なしは TableNotFound。
    assert!(matches!(
        s.create_materialized_view(&def("base")),
        Err(CatalogError::TableAlreadyExists(_))
    ));
    assert!(matches!(
        s.create_materialized_view(&def("mv")),
        Err(CatalogError::TableAlreadyExists(_))
    ));
    let mut missing = def("mv2");
    missing.base_relations = vec!["ghost".to_string()];
    assert!(matches!(
        s.create_materialized_view(&missing),
        Err(CatalogError::TableNotFound(_))
    ));
    // 種別不一致（42809）。
    assert!(matches!(
        s.drop_tables(&["mv".to_string()], false, DropBehavior::Restrict),
        Err(CatalogError::WrongObjectKind(_))
    ));
    assert!(matches!(
        s.drop_view("mv"),
        Err(CatalogError::WrongObjectKind(_))
    ));
    assert!(matches!(
        s.drop_index("mv"),
        Err(CatalogError::WrongObjectKind(_))
    ));
    let idx = IndexDef::new(
        "ix".to_string(),
        "mv".to_string(),
        IndexKind::Scalar,
        vec!["label".to_string()],
    );
    // matview への索引は宣言できる（TABLE-42 (5)、Issue #1667）。
    s.create_index(&idx).expect("index on matview");
    assert!(matches!(
        s.create_index(&idx),
        Err(CatalogError::IndexAlreadyExists(_))
    ));
    let idx2 = IndexDef::new(
        "mv".to_string(),
        "base".to_string(),
        IndexKind::Scalar,
        vec!["embedding".to_string()],
    );
    assert!(matches!(
        s.create_index(&idx2),
        Err(CatalogError::IndexAlreadyExists(_))
    ));
}

#[test]
fn referenced_relations_restrict_blocks_drop_and_cascade_removes_dependents() {
    let (_g, _p, s) = open("mv-guard");
    s.create_materialized_view(&def("mv")).expect("create");
    // RESTRICT は参照元の表の削除を拒否する。改名は追随が入るまで拒否のまま。
    assert!(matches!(
        s.drop_tables(&["base".to_string()], false, DropBehavior::Restrict),
        Err(CatalogError::DependentViewsExist(_))
    ));
    assert!(s.alter_table_rename("base", "renamed").is_err());
    assert!(s.relation_name_exists("base").expect("e"));
    // ビューを参照元にした場合もビューの RESTRICT 削除を拒否する。
    s.create_view("v", "base", "SELECT embedding FROM base")
        .expect("view");
    let mut on_view = def("mv_v");
    on_view.base_relations = vec!["v".to_string()];
    s.create_materialized_view(&on_view)
        .expect("create on view");
    assert!(matches!(
        s.drop_view_with_behavior("v", DropBehavior::Restrict),
        Err(CatalogError::DependentViewsExist(_))
    ));
    // matview を参照する matview がある間は RESTRICT で DROP できない。
    let mut on_mv = def("mv_mv");
    on_mv.base_relations = vec!["mv".to_string()];
    s.create_materialized_view(&on_mv)
        .expect("create on matview");
    assert!(matches!(
        s.drop_materialized_view("mv"),
        Err(CatalogError::DependentViewsExist(_))
    ));
    // 拒否は副作用なし。
    for name in ["base", "v", "mv", "mv_v", "mv_mv"] {
        assert!(s.relation_name_exists(name).expect("exists"), "{name}");
    }

    // CASCADE: ビューの削除は、それを読む matview を連鎖削除する。
    let cascaded = s
        .drop_view_with_behavior("v", DropBehavior::Cascade)
        .expect("drop view cascade");
    assert_eq!(
        cascaded,
        vec![CascadedObject::MaterializedView {
            name: "mv_v".to_string()
        }]
    );
    assert!(!s.relation_name_exists("v").expect("v"));
    assert!(!s.relation_name_exists("mv_v").expect("mv_v"));
    // CASCADE: 表の削除は、直接・推移の matview（依存する側が先）を連鎖削除する。
    let report = s
        .drop_tables(&["base".to_string()], false, DropBehavior::Cascade)
        .expect("drop table cascade");
    assert_eq!(
        report.cascaded,
        vec![
            CascadedObject::MaterializedView {
                name: "mv_mv".to_string()
            },
            CascadedObject::MaterializedView {
                name: "mv".to_string()
            },
        ]
    );
    for name in ["base", "mv", "mv_mv"] {
        assert!(!s.relation_name_exists(name).expect("gone"), "{name}");
    }
}

#[test]
fn cascade_closure_drops_matviews_through_view_chains() {
    // 表 base -> ビュー v1 -> ビュー v2 -> matview mv_v2。
    let (_g, _p, s) = open("mv-cascade-closure");
    s.create_view("v1", "base", "SELECT embedding FROM base")
        .expect("v1");
    s.create_view("v2", "v1", "SELECT embedding FROM v1")
        .expect("v2");
    let mut on_v2 = def("mv_v2");
    on_v2.base_relations = vec!["v2".to_string()];
    s.create_materialized_view(&on_v2).expect("create matview");

    // RESTRICT は閉包ではなく直接の依存で拒否する（表 -> v1、ビュー v1 -> v2）。副作用なし。
    assert!(s
        .drop_tables(&["base".to_string()], false, DropBehavior::Restrict)
        .is_err());
    assert!(s
        .drop_view_with_behavior("v1", DropBehavior::Restrict)
        .is_err());
    assert!(s.relation_name_exists("mv_v2").expect("mv"));

    // ビュー -> ビュー -> matview 経路（DROP VIEW CASCADE）。matview はそれを読むビューより先に消える。
    let cascaded = s
        .drop_view_with_behavior("v1", DropBehavior::Cascade)
        .expect("cascade view");
    let pos = |o: &CascadedObject| cascaded.iter().position(|c| c == o).expect("present");
    assert!(
        pos(&CascadedObject::MaterializedView {
            name: "mv_v2".to_string()
        }) < pos(&CascadedObject::View {
            name: "v2".to_string()
        })
    );
    assert!(s.relation_name_exists("base").expect("base"));
    for name in ["v1", "v2", "mv_v2"] {
        assert!(!s.relation_name_exists(name).expect("gone"), "{name}");
    }
}

/// 定義と全文脈の実体を 1 つの write txn で作る（TABLE-42 (2)(3)・Issue #1664）。commit 前に
/// 失敗（行数超過・文脈キー重複・列に合わない行・名前衝突）すれば何も残らない。
fn create_with_entities(
    s: &Storage,
    d: &MaterializedViewDef,
    entities: Option<&[ContextEntity]>,
    max_rows: usize,
) -> Result<()> {
    let write_txn = s
        .begin_write_txn()
        .map_err(crate::catalog::convert_storage_error)?;
    create_materialized_view_in_txn(&write_txn, d, entities, max_rows)?;
    crate::storage::commit_write_txn(write_txn, true).map_err(crate::catalog::convert_storage_error)
}

#[test]
fn create_in_txn_writes_definition_and_all_entities_atomically() {
    let (_g, path, s) = open("mv-create-in-txn");
    let entities = vec![
        (ctx("a"), vec![row("a1", 1), row("a2", 2)]),
        (ctx("b"), vec![row("b1", 3)]),
    ];
    create_with_entities(&s, &def("mv"), Some(&entities), 10).expect("create");
    assert!(
        s.materialized_view_definition("mv")
            .unwrap()
            .unwrap()
            .populated
    );
    assert_eq!(
        s.read_materialized_view("mv", &ctx("a"))
            .unwrap()
            .unwrap()
            .rows,
        vec![row("a1", 1), row("a2", 2)]
    );
    assert_eq!(
        s.read_materialized_view("mv", &ctx("b"))
            .unwrap()
            .unwrap()
            .rows,
        vec![row("b1", 3)]
    );
    assert!(s.read_materialized_view("mv", &ctx("c")).unwrap().is_none());
    drop(s);
    let reopened = Storage::open(&path).expect("reopen");
    assert_eq!(
        reopened
            .read_materialized_view("mv", &ctx("a"))
            .unwrap()
            .unwrap()
            .rows
            .len(),
        2
    );
}

#[test]
fn create_in_txn_without_entities_is_unpopulated() {
    let (_g, _p, s) = open("mv-create-no-data");
    create_with_entities(&s, &def("mv"), None, 10).expect("create");
    assert!(
        !s.materialized_view_definition("mv")
            .unwrap()
            .unwrap()
            .populated
    );
    assert!(s.read_materialized_view("mv", &ctx("a")).unwrap().is_none());
}

#[test]
fn create_in_txn_failure_leaves_nothing() {
    let (_g, _p, s) = open("mv-create-fail");
    // 文脈ごとの行数超過（合計ではなく 1 文脈の件数で判定する）。
    let over = vec![(ctx("a"), vec![row("x", 1), row("y", 2), row("z", 3)])];
    assert!(matches!(
        create_with_entities(&s, &def("mv"), Some(&over), 2),
        Err(CatalogError::ViewLimitExceeded(_))
    ));
    let per_context_ok = vec![
        (ctx("a"), vec![row("x", 1), row("y", 2)]),
        (ctx("b"), vec![row("x", 1), row("y", 2)]),
    ];
    create_with_entities(&s, &def("mv_ok"), Some(&per_context_ok), 2).expect("per-context");
    // 文脈キーの重複。
    let dup = vec![(ctx("a"), vec![]), (ctx("a"), vec![])];
    assert!(matches!(
        create_with_entities(&s, &def("mv_dup"), Some(&dup), 10),
        Err(CatalogError::Invalid(_))
    ));
    // 列に合わない行。
    let bad = vec![(ctx("a"), vec![vec![Value::Integer(1)]])];
    assert!(matches!(
        create_with_entities(&s, &def("mv_bad"), Some(&bad), 10),
        Err(CatalogError::Invalid(_))
    ));
    // 失敗した 3 件は定義も実体も行表も残さない。
    for name in ["mv", "mv_dup", "mv_bad"] {
        assert!(
            s.materialized_view_definition(name).unwrap().is_none(),
            "{name}"
        );
    }
    let tables = table_names(&s);
    for name in ["mv", "mv_dup", "mv_bad"] {
        assert!(
            !tables.contains(&format!("matview_rows/{name}")),
            "{name} rows table leaked"
        );
    }
    // 名前衝突は何も書かない。
    assert!(matches!(
        create_with_entities(&s, &def("base"), None, 10),
        Err(CatalogError::TableAlreadyExists(_))
    ));
}

#[test]
fn read_in_works_over_a_write_txn_snapshot() {
    let (_g, _p, s) = open("mv-read-in-write");
    let entities = vec![(ctx("a"), vec![row("a1", 1)])];
    let write_txn = s.begin_write_txn().expect("write");
    create_materialized_view_in_txn(&write_txn, &def("mv"), Some(&entities), 10).expect("create");
    // 未 commit の実体を同じ txn から読める（確定済みスナップショットからは見えない）。
    let in_txn = read_materialized_view_in(&*write_txn, "mv", &ctx("a")).expect("read");
    assert_eq!(in_txn.unwrap().rows, vec![row("a1", 1)]);
    assert!(s.materialized_view_definition("mv").unwrap().is_none());
    drop(write_txn);
    assert!(s.materialized_view_definition("mv").unwrap().is_none());
}

/// 内部キー（`#` 始まり）は定義が無い扱い（`Ok(None)`＝未 populate と混同しない）。
#[test]
fn read_in_internal_key_is_view_not_found() {
    let (_g, _p, s) = open("mv-read-in-internal");
    let write_txn = s.begin_write_txn().expect("write");
    let r = read_materialized_view_in(&*write_txn, "#1.mv", &ctx("a"));
    assert!(matches!(r, Err(CatalogError::ViewNotFound(_))));
}

/// TABLE-42 (3)・Issue #1665: 逐次 REFRESH は commit すると旧実体を新しい文脈の実体で置き換える。
#[test]
fn streamed_refresh_replaces_all_contexts_on_commit() {
    let (_g, _p, s) = open("mv_refresh_commit");
    s.create_materialized_view(&def("mv")).expect("create");
    let (a, b) = (ctx("alice"), ctx("bob"));
    s.replace_materialized_view_entities(
        "mv",
        &[
            (a.clone(), vec![row("old", 1)]),
            (b.clone(), vec![row("old", 2)]),
        ],
        10,
    )
    .expect("populate");

    let txn = s.begin_write_txn().expect("txn");
    let d = begin_streamed_refresh_in_txn(&txn, "mv").expect("begin");
    let mut seen = Vec::new();
    write_context_entity_in_txn(&txn, &d, &a, &[row("new", 9)], &mut seen, 10, false)
        .expect("write");
    finish_streamed_refresh_in_txn(&txn, &d, true).expect("finish");
    // 世代の bump は finish が bump_table_generation_in_txn で済ませている。
    crate::recovery::commit_boundary::commit(txn).expect("commit");

    let ea = s
        .read_materialized_view("mv", &a)
        .expect("read")
        .expect("a");
    assert_eq!(ea.rows.len(), 1);
    assert_eq!(ea.rows[0], row("new", 9));
    assert!(s.read_materialized_view("mv", &b).expect("read").is_none());
}

/// Issue #1665 指摘: 行 0 件の文脈でも符号化前提（テナント ID 長）を検査し、行ありの文脈と同じく
/// 失敗する（空の実体を populated として保存しない）。失敗時は何も書かず、検証失敗として分類される。
#[test]
fn write_context_entity_rejects_oversized_tenant_even_without_rows() {
    let (_g, _p, s) = open("mv_empty_long_tenant");
    s.create_materialized_view(&def("mv")).expect("create");
    let long = ctx(&"t".repeat(256));
    for rows in [Vec::new(), vec![row("x", 1)]] {
        let txn = s.begin_write_txn().expect("txn");
        let d = begin_streamed_refresh_in_txn(&txn, "mv").expect("begin");
        let mut seen = Vec::new();
        let err = write_context_entity_in_txn(&txn, &d, &long, &rows, &mut seen, 10, false)
            .expect_err("must fail");
        assert!(is_context_local_failure(&err));
        assert!(seen.is_empty());
    }
}

/// ストレージ起因のエラーは文脈固有の検証失敗として隠さない（部分書き込みを残したまま
/// commit させない）。
#[test]
fn storage_errors_are_not_context_local_failures() {
    assert!(!is_context_local_failure(&CatalogError::CorruptSchema(
        "x".to_string()
    )));
    assert!(!is_context_local_failure(
        &CatalogError::TableGenerationCounterOverflow
    ));
    assert!(is_context_local_failure(&CatalogError::Invalid(
        "x".to_string()
    )));
    assert!(is_context_local_failure(
        &CatalogError::UniqueConstraintViolation
    ));
}

/// 途中で txn を破棄すれば旧実体がすべて残る（失敗時に旧実体が残る受入基準）。
#[test]
fn streamed_refresh_dropped_txn_keeps_old_entities() {
    let (_g, _p, s) = open("mv_refresh_abort");
    s.create_materialized_view(&def("mv")).expect("create");
    let a = ctx("alice");
    s.replace_materialized_view_entities("mv", &[(a.clone(), vec![row("old", 1)])], 10)
        .expect("populate");
    {
        let txn = s.begin_write_txn().expect("txn");
        let d = begin_streamed_refresh_in_txn(&txn, "mv").expect("begin");
        let mut seen = Vec::new();
        write_context_entity_in_txn(&txn, &d, &a, &[row("new", 9)], &mut seen, 10, false)
            .expect("write");
        finish_streamed_refresh_in_txn(&txn, &d, true).expect("finish");
        drop(txn);
    }
    let e = s
        .read_materialized_view("mv", &a)
        .expect("read")
        .expect("a");
    assert_eq!(e.rows[0], row("old", 1));
}

#[test]
fn streamed_refresh_unpopulate_and_missing_definition() {
    let (_g, _p, s) = open("mv_refresh_nodata");
    s.create_materialized_view(&def("mv")).expect("create");
    let a = ctx("alice");
    s.replace_materialized_view_entities("mv", &[(a.clone(), vec![row("old", 1)])], 10)
        .expect("populate");
    let txn = s.begin_write_txn().expect("txn");
    let d = begin_streamed_refresh_in_txn(&txn, "mv").expect("begin");
    finish_streamed_refresh_in_txn(&txn, &d, false).expect("finish");
    // 世代の bump は finish が bump_table_generation_in_txn で済ませている。
    crate::recovery::commit_boundary::commit(txn).expect("commit");
    assert!(s.read_materialized_view("mv", &a).expect("read").is_none());
    assert!(
        !s.materialized_view_definition("mv")
            .expect("def")
            .expect("some")
            .populated
    );

    let txn = s.begin_write_txn().expect("txn");
    assert!(matches!(
        begin_streamed_refresh_in_txn(&txn, "base"),
        Err(CatalogError::ViewNotFound(_))
    ));
    assert!(matches!(
        begin_streamed_refresh_in_txn(&txn, "nope"),
        Err(CatalogError::ViewNotFound(_))
    ));
}

fn scalar_index(name: &str, table: &str, cols: &[&str]) -> IndexDef {
    IndexDef::new(
        name.to_string(),
        table.to_string(),
        IndexKind::Scalar,
        cols.iter().map(|c| c.to_string()).collect(),
    )
}

fn names(v: &[&str]) -> Vec<String> {
    v.iter().map(|n| n.to_string()).collect()
}

#[test]
fn matview_index_declaration_rules() {
    let (_g, _p, s) = open("mv-index-rules");
    s.create_materialized_view(&def("mv")).expect("create");
    let gen_before = s.table_generation("mv").expect("gen");
    s.create_index(&scalar_index("ix", "mv", &["label", "n"]))
        .expect("scalar index");
    assert!(s.table_generation("mv").expect("gen") > gen_before);
    // 名前衝突（索引・表・matview）は IndexAlreadyExists。
    for taken in ["ix", "base", "mv"] {
        assert!(matches!(
            s.create_index(&scalar_index(taken, "mv", &["label"])),
            Err(CatalogError::IndexAlreadyExists(_))
        ));
    }
    // matview に暗黙の id 列は無い。
    assert!(matches!(
        s.create_index(&scalar_index("ix_id", "mv", &["id"])),
        Err(CatalogError::ColumnNotFound(_))
    ));
    assert!(matches!(
        s.create_index(&scalar_index("ix_nope", "mv", &["nope"])),
        Err(CatalogError::ColumnNotFound(_))
    ));
    // HNSW は対象外（TABLE-42 (6)）。
    let hnsw = IndexDef::new(
        "ix_h".to_string(),
        "mv".to_string(),
        IndexKind::Hnsw(crate::catalog::VectorOpClass::Cosine),
        vec!["label".to_string()],
    );
    assert!(matches!(
        s.create_index(&hnsw),
        Err(CatalogError::IndexKindMismatch(_))
    ));
    // 照合を持てない型への COLLATE。
    let collated = scalar_index("ix_c", "mv", &["n"])
        .with_column_collations(vec![Some(crate::collation::Collation::C)]);
    assert!(matches!(
        s.create_index(&collated),
        Err(CatalogError::IndexCollationNotSupported(_))
    ));
    let listed: Vec<String> = s
        .list_indexes()
        .expect("list")
        .into_iter()
        .map(|d| d.name)
        .collect();
    assert_eq!(listed, vec!["ix".to_string()]);
    // 索引は DROP INDEX で外せる。
    s.drop_index("ix").expect("drop index");
    assert!(s.list_indexes().expect("list").is_empty());
}

#[test]
fn unique_index_is_enforced_per_context() {
    let (_g, _p, s) = open("mv-index-unique");
    s.create_materialized_view(&def("mv")).expect("create");
    // 文脈 a は label 重複なし、文脈 b は a と同じキーを 1 件ずつ持つ（文脈内では一意）。
    s.replace_materialized_view_entities(
        "mv",
        &[
            (ctx("a"), vec![row("k", 1), row("j", 2)]),
            (ctx("b"), vec![row("k", 3)]),
        ],
        10,
    )
    .expect("replace");
    let unique = scalar_index("ux", "mv", &["label"]).with_unique(true);
    s.create_index(&unique)
        .expect("文脈をまたぐ同値は重複ではない");
    // NULL は distinct。
    let nulls = vec![
        vec![Value::Null, Value::Integer(1)],
        vec![Value::Null, Value::Integer(2)],
    ];
    s.replace_materialized_view_entities("mv", &[(ctx("a"), nulls)], 10)
        .expect("NULL は重複しない");
    // 書き込みプリミティブは文脈内の重複を拒否し、旧実体を残す。
    let err = s
        .replace_materialized_view_entities(
            "mv",
            &[(ctx("a"), vec![row("dup", 1), row("dup", 2)])],
            10,
        )
        .expect_err("duplicate");
    assert!(matches!(err, CatalogError::UniqueConstraintViolation));
    assert_eq!(
        s.read_materialized_view("mv", &ctx("a"))
            .unwrap()
            .unwrap()
            .rows
            .len(),
        2
    );
    // 逐次書き込みプリミティブも同じ。
    let write_txn = s.begin_write_txn().expect("txn");
    let mut seen = Vec::new();
    let d = def("mv");
    let res = write_context_entity_in_txn(
        &write_txn,
        &d,
        &ctx("z"),
        &[row("x", 1), row("x", 2)],
        &mut seen,
        10,
        false,
    );
    assert!(matches!(res, Err(CatalogError::UniqueConstraintViolation)));
    drop(write_txn);

    // 既存実体に重複があれば UNIQUE 索引の作成は拒否され、宣言は残らない。
    s.drop_index("ux").expect("drop");
    s.replace_materialized_view_entities(
        "mv",
        &[
            (ctx("a"), vec![row("k", 1), row("k", 2)]),
            (ctx("b"), vec![row("q", 3)]),
        ],
        10,
    )
    .expect("replace");
    let ux2 = scalar_index("ux2", "mv", &["label"]).with_unique(true);
    let as_executor = |tenant: &str| {
        s.create_index_bound(
            &ux2,
            &[],
            None,
            None,
            Some(&ContextKey::from_context(&ctx(tenant))),
            Default::default(),
        )
    };
    // 走査は実行者の文脈だけ（Issue #3865）。重複を持つ文脈 a の実行者は拒否される。
    assert!(matches!(
        as_executor("a"),
        Err(crate::catalog::CreateIndexError::Catalog(
            CatalogError::UniqueConstraintViolation
        ))
    ));
    assert!(s.list_indexes().expect("list").is_empty());
    // 文脈 b の実行者は、他文脈 a の重複に影響されず作成できる。
    assert!(as_executor("b").is_ok());
    assert_eq!(s.list_indexes().expect("list").len(), 1);
    s.drop_index("ux2").expect("drop");
    // 実行者の文脈なし（公開 API）は走査も記録もせず宣言だけを保存する（fail-closed）。
    s.create_index(&ux2).expect("declaration only");
    assert_eq!(s.list_indexes().expect("list").len(), 1);
}

/// 実行者の文脈の走査は他文脈の破損した行・文脈数の上限に依存しない（Issue #3865）。
#[test]
fn unique_index_scan_ignores_other_contexts_corruption_and_count() {
    let (_g, _path, s) = open("mv-unique-other-ctx");
    s.create_materialized_view(&def("mv")).expect("mv");
    s.replace_materialized_view_entities("mv", &[(ctx("a"), vec![row("k", 1), row("q", 2)])], 10)
        .expect("fill");
    // 他文脈（z）のキーへ decode できない行を直接書き込む。
    let other = ContextKey::from_context(&ctx("z"));
    let txn = s.begin_write_txn().expect("txn");
    {
        let rows_table_name = match entity_location::resolve_in(&*txn, "mv").expect("resolve") {
            entity_location::Resolved::At(loc, _) => loc.rows_table_name(),
            _ => panic!("current generation expected"),
        };
        let rows_def: MatviewRowsDef = TableDefinition::new(&rows_table_name);
        let mut t = txn.open_table(rows_def).expect("rows");
        t.insert((other.as_bytes(), 0u64), &[0xffu8, 0xff][..])
            .expect("raw");
    }
    crate::storage::commit_log::note_ddl(&txn, "mv");
    crate::catalog::bump_table_generation_in_txn(&txn, "mv").expect("bump");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
    let ux = scalar_index("ux", "mv", &["label"]).with_unique(true);
    let key_a = ContextKey::from_context(&ctx("a"));
    s.create_index_bound(&ux, &[], None, None, Some(&key_a), Default::default())
        .map_err(|_| ())
        .expect("other context's corrupt row must not affect the executor");
    // 実行者の文脈に実体が無い（他文脈だけ）場合も、状態を書かず成功する。
    s.drop_index("ux").expect("drop");
    let key_none = ContextKey::from_context(&ctx("nobody"));
    s.create_index_bound(&ux, &[], None, None, Some(&key_none), Default::default())
        .map_err(|_| ())
        .expect("executor without entity");
}

#[test]
fn drop_materialized_views_resolution_atomicity_and_cleanup() {
    let (_g, path, s) = open("mv-drop-many");
    s.create_materialized_view(&def("mv1")).expect("mv1");
    s.create_materialized_view(&def("mv2")).expect("mv2");
    s.replace_materialized_view_entities("mv1", &[(ctx("a"), vec![row("a1", 1)])], 10)
        .expect("fill");
    s.create_index(&scalar_index("ux", "mv1", &["label"]).with_unique(true))
        .expect("index");
    s.create_view("v", "base", "SELECT embedding FROM base")
        .expect("view");

    // 1 件でも失敗すれば何も消えない（不在・種別違い）。
    assert!(matches!(
        s.drop_materialized_views(&names(&["mv1", "ghost"]), false, DropBehavior::Restrict),
        Err(CatalogError::ViewNotFound(_))
    ));
    for bad in ["base", "v", "ux"] {
        for if_exists in [false, true] {
            assert!(matches!(
                s.drop_materialized_views(&names(&["mv1", bad]), if_exists, DropBehavior::Restrict),
                Err(CatalogError::WrongObjectKind(_))
            ));
        }
    }
    assert!(s.relation_name_exists("mv1").expect("mv1"));
    // IF EXISTS は不在だけを skip し、全件 skip は副作用なし。
    let gen = s.table_generation("mv2").expect("gen");
    let report = s
        .drop_materialized_views(&names(&["ghost"]), true, DropBehavior::Restrict)
        .expect("skip");
    assert_eq!((report.dropped, report.skipped.len()), (0, 1));
    assert_eq!(s.table_generation("mv2").expect("gen"), gen);
    // 重複指定は除去され、複数を 1 回で消せる。
    let report = s
        .drop_materialized_views(
            &names(&["mv1", "ghost", "mv2", "mv1"]),
            true,
            DropBehavior::Restrict,
        )
        .expect("drop many");
    assert_eq!(report.dropped, 2);
    assert_eq!(report.skipped, vec!["ghost".to_string()]);
    assert!(s.list_indexes().expect("list").is_empty());
    assert!(s.materialized_view_definition("mv1").unwrap().is_none());
    // 実体は掃除要求が覆い、物理的には残る（掃除ジョブ #3949 まで。Issue #3947）。
    assert!(table_names(&s)
        .iter()
        .any(|t| t.contains("matview_rows/mv1")));
    // 同名で作り直すと実体も索引宣言も引き継がない。
    s.create_materialized_view(&def("mv1")).expect("recreate");
    assert!(s
        .read_materialized_view("mv1", &ctx("a"))
        .unwrap()
        .is_none());
    s.create_index(&scalar_index("ux", "mv1", &["label"]).with_unique(true))
        .expect("索引名を再利用できる");
    drop(s);
    // 再オープン後も削除状態が保たれる。
    let s = Storage::open(&path).expect("reopen");
    assert!(s.materialized_view_definition("mv2").unwrap().is_none());
}

#[test]
fn drop_materialized_views_restrict_ignores_dependents_in_the_same_statement() {
    let (_g, _p, s) = open("mv-drop-same-stmt");
    s.create_materialized_view(&def("mv")).expect("mv");
    let mut on_mv = def("mv_mv");
    on_mv.base_relations = vec!["mv".to_string()];
    s.create_materialized_view(&on_mv).expect("mv_mv");
    assert!(matches!(
        s.drop_materialized_views(&names(&["mv"]), false, DropBehavior::Restrict),
        Err(CatalogError::DependentViewsExist(_))
    ));
    // 並べた名前どうしの依存は依存に数えない。
    let report = s
        .drop_materialized_views(&names(&["mv", "mv_mv"]), false, DropBehavior::Restrict)
        .expect("both");
    assert_eq!(report.dropped, 2);
    assert!(report.cascaded.is_empty());
}

/// 不正な保存済み定義（基底 relation の重複）に対する書き戻しの 3 経路（実体の置換・全実体の破棄〔`WITH NO DATA`〕・
/// `REFRESH` の最終段）は、従来の再符号化と同じ形状検証でエラーになり、旧実体と定義のバイト列が残る。
#[test]
fn populated_rewrite_keeps_the_shape_validation_of_the_stored_definition() {
    let (_g, _p, s) = open("mv-populated-validate");
    s.create_table(&TableSchema::new(
        "bas2",
        vec![ColumnDef::new("embedding", ColumnType::Vector(2), false)],
    ))
    .expect("bas2");
    let mut d = def("mv");
    d.base_relations = vec!["base".to_string(), "bas2".to_string()];
    s.create_materialized_view(&d).expect("create");
    let a = ctx("a");
    s.replace_materialized_view_entities("mv", &[(a.clone(), vec![row("x", 1)])], 10)
        .expect("fill");
    let stored = |s: &Storage| {
        use redb::ReadableDatabase;
        let rt = s.db().begin_read().expect("read");
        let t = redb::ReadTransaction::open_table(&rt, MATERIALIZED_VIEWS_TABLE).expect("table");
        let v = t.get("mv").expect("get").expect("row");
        v.value().to_vec()
    };
    // 基底 relation の重複（復号はできるが作成時の検証には通らない形）へ書き換える。
    let mut bytes = stored(&s);
    let at = bytes
        .windows(4)
        .position(|w| w == b"bas2")
        .expect("second base");
    bytes[at..at + 4].copy_from_slice(b"base");
    {
        let txn = s.begin_write_txn().expect("begin");
        txn.open_table(MATERIALIZED_VIEWS_TABLE)
            .expect("table")
            .insert("mv", bytes.as_slice())
            .expect("put");
        crate::storage::commit_log::note_ddl(&txn, "mv");
        bump_table_generation_in_txn(&txn, "mv").expect("bump");
        crate::recovery::commit_boundary::commit(txn).expect("commit");
    }
    let kept = stored(&s);
    assert!(s.clear_materialized_view_entities("mv").is_err());
    assert!(s
        .replace_materialized_view_entities("mv", &[(a.clone(), vec![row("y", 2)])], 10)
        .is_err());
    let txn = s.begin_write_txn().expect("begin");
    let loaded = load_def_in_txn(&txn, "mv").expect("load").expect("def");
    assert!(finish_streamed_refresh_in_txn(&txn, &loaded, true).is_err());
    drop(txn);
    assert_eq!(stored(&s), kept);
    assert_eq!(
        s.read_materialized_view("mv", &a)
            .expect("r")
            .expect("a")
            .rows,
        vec![row("x", 1)]
    );
}
// --- 世代つきの実体（TABLE-42。Issue #3937。設計記録 `docs/design/matview-materialization-boundary.md` 3.6・5.1） ---

fn raw_meta_value(s: &Storage, name: &str, context: &PolicyContext, value: &[u8]) {
    let key = ContextKey::from_context(context);
    let loc = entity_location::EntityLocation::at(name, lineage_of(s, name).generation)
        .expect("location");
    let txn = s.begin_write_txn().expect("w");
    {
        let mut meta = txn.open_table(GENERATION_ENTITY_META_TABLE).expect("meta");
        meta.insert((name, loc.meta_key(&key).as_slice()), value)
            .expect("ins");
    }
    crate::storage::commit_log::note_ddl(&txn, name);
    bump_table_generation_in_txn(&txn, name).expect("bump");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
}

#[test]
fn entities_are_stored_under_the_current_generation_only() {
    let (_g, _p, s) = open("mv-generation-keys");
    s.create_materialized_view(&def("mv")).expect("create");
    let a = ctx("a");
    s.replace_materialized_view_entities("mv", &[(a.clone(), vec![row("x", 1)])], 10)
        .expect("replace");
    let lineage = lineage_of(&s, "mv");
    assert_eq!(
        current_rows_table(&s, "mv"),
        format!("matview_rows/mv/{}", lineage.generation)
    );
    let tables = table_names(&s);
    assert!(tables.contains(&current_rows_table(&s, "mv")));
    // 旧レイアウトの名前は作らない。
    assert!(!tables.iter().any(|n| n == "matview_rows/mv"));
    assert!(!tables.iter().any(|n| n == "matview_entities"));
    assert_eq!(
        s.read_materialized_view("mv", &a)
            .expect("read")
            .map(|e| e.rows),
        Some(vec![row("x", 1)])
    );
}

// intentional: docs/design/matview-materialization-boundary.md
// 3.6 の表（未実体化・世代不一致・populated 偽は固定文言の 55000）
#[test]
fn an_entity_left_by_an_older_generation_is_never_read() {
    let (_g, _p, s) = open("mv-stale-generation");
    s.create_materialized_view(&def("mv")).expect("create");
    let (a, b) = (ctx("a"), ctx("b"));
    s.replace_materialized_view_entities("mv", &[(a.clone(), vec![row("old", 1)])], 10)
        .expect("replace");
    let old_generation = lineage_of(&s, "mv").generation;
    s.drop_materialized_view("mv").expect("drop");
    s.create_materialized_view(&def("mv")).expect("recreate");
    let new_generation = lineage_of(&s, "mv").generation;
    assert_ne!(old_generation, new_generation);
    s.replace_materialized_view_entities("mv", &[(b.clone(), vec![row("new", 2)])], 10)
        .expect("replace");
    // 掃除の済んでいない旧世代の実体（メタ・行）が物理的に残っても、現行の世代の読み取りは届かない。
    put_entity_raw(&s, "mv", old_generation, 1, &a, &[row("old", 1)]);
    assert_eq!(s.read_materialized_view("mv", &a).expect("read a"), None);
    assert_eq!(
        s.read_materialized_view("mv", &b)
            .expect("read b")
            .map(|e| e.rows),
        Some(vec![row("new", 2)])
    );
}

// intentional: docs/design/matview-materialization-boundary.md
// 3.6 の表（未実体化・世代不一致・populated 偽は固定文言の 55000）
#[test]
fn an_unpopulated_definition_hides_every_context_even_with_a_current_entity() {
    let (_g, _p, s) = open("mv-unpopulated-hides");
    s.create_materialized_view(&def("mv")).expect("create");
    let a = ctx("a");
    s.replace_materialized_view_entities("mv", &[(a.clone(), vec![row("x", 1)])], 10)
        .expect("replace");
    s.clear_materialized_view_entities("mv").expect("clear");
    // WITH NO DATA の後に、現行の世代へ実体が残っていても（部品で再現）読まない。
    put_entity_raw(
        &s,
        "mv",
        lineage_of(&s, "mv").generation,
        1,
        &a,
        &[row("x", 1)],
    );
    assert_eq!(s.read_materialized_view("mv", &a).expect("read"), None);
    assert_eq!(
        s.read_materialized_view("mv", &ctx("b")).expect("read"),
        None
    );
}

#[test]
fn entity_metadata_out_of_range_fails_closed_without_returning_rows() {
    let (_g, _p, s) = open("mv-meta-range");
    s.create_materialized_view(&def("mv")).expect("create");
    let a = ctx("a");
    s.replace_materialized_view_entities("mv", &[(a.clone(), vec![row("x", 1)])], 10)
        .expect("replace");
    let over_cap = MAX_RESULT_ROWS_HARD_CAP as u64 + 1;
    let mut short = entity_location::encode_meta_v2(1, 1);
    short.pop();
    let cases: Vec<Vec<u8>> = vec![
        // 版が 0・定義の版（1）より大きい。
        entity_location::encode_meta_v2(0, 1),
        entity_location::encode_meta_v2(2, 1),
        // 件数が上限を超える。
        entity_location::encode_meta_v2(1, over_cap),
        // 旧形式（v1）の値・長さ不足。
        entity_location::encode_legacy_meta(1),
        short,
        Vec::new(),
    ];
    for bad in cases {
        raw_meta_value(&s, "mv", &a, &bad);
        assert!(
            matches!(
                s.read_materialized_view("mv", &a),
                Err(CatalogError::CorruptSchema(_))
            ),
            "{bad:?}"
        );
    }
    // 他の文脈は影響を受けず、実体が無いまま（`None`）。
    assert_eq!(
        s.read_materialized_view("mv", &ctx("b")).expect("read"),
        None
    );
}

#[test]
fn a_pre_generation_definition_is_read_only_readable_unwritable_and_clearable() {
    let (_g, _p, s) = open("mv-pre-generation");
    s.create_materialized_view(&def("mv")).expect("create");
    let a = ctx("a");
    s.replace_materialized_view_entities("mv", &[(a.clone(), vec![row("x", 1)])], 10)
        .expect("replace");
    revert_to_legacy_layout(&s, "mv", &[(&a, &[row("x", 1)])]);
    assert!(table_names(&s).iter().any(|n| n == "matview_rows/mv"));
    // 読み取りは旧レイアウトを読み取り専用で読む（Issue #3938）。論理ダンプの判定も実体あり。実体の無い文脈は `None`。
    let got = s
        .read_materialized_view("mv", &a)
        .expect("read")
        .expect("entity");
    assert_eq!(got.rows, vec![row("x", 1)]);
    assert_eq!(
        s.read_materialized_view("mv", &ctx("b")).expect("read"),
        None
    );
    let rt = s.db().begin_read().expect("read");
    assert!(tenant_has_entity_in(&rt, "mv", "a").expect("has"));
    assert!(!tenant_has_entity_in(&rt, "mv", "b").expect("has"));
    drop(rt);
    // 実体を書く経路は固定文言の `CorruptSchema` で拒否する（部分書き込みを残さない）。
    let err = s
        .replace_materialized_view_entities("mv", &[(a.clone(), vec![row("y", 2)])], 10)
        .expect_err("unattributed write");
    assert!(matches!(&err, CatalogError::CorruptSchema(m)
        if m == "materialized view entities are not attributed to a generation"));
    assert!(!is_context_local_failure(&err));
    let txn = s.begin_write_txn().expect("w");
    let d = s
        .materialized_view_definition("mv")
        .expect("d")
        .expect("def");
    let res = write_context_entity_in_txn(&txn, &d, &a, &[row("y", 2)], &mut Vec::new(), 10, false);
    assert!(matches!(res, Err(CatalogError::CorruptSchema(_))));
    drop(txn);
    // WITH NO DATA 相当は通り、旧レイアウトを消す。
    s.clear_materialized_view_entities("mv").expect("clear");
    assert!(!table_names(&s).iter().any(|n| n == "matview_rows/mv"));
    let rt = s.db().begin_read().expect("read");
    assert!(!meta_range_nonempty(&rt, LEGACY_ENTITY_META_TABLE, "mv", None).expect("meta"));
}

#[test]
fn dropping_a_pre_generation_matview_removes_the_legacy_layout() {
    let (_g, _p, s) = open("mv-pre-generation-drop");
    s.create_materialized_view(&def("mv")).expect("create");
    let a = ctx("a");
    s.replace_materialized_view_entities("mv", &[(a.clone(), vec![row("x", 1)])], 10)
        .expect("replace");
    let gen_rows = current_rows_table(&s, "mv");
    revert_to_legacy_layout(&s, "mv", &[(&a, &[row("x", 1)])]);
    remove_generation_rows_table(&s, &gen_rows);
    s.drop_materialized_view("mv").expect("drop");
    // 旧レイアウトは DROP の txn で消さず、帰属の記録と要求の世代へ結び付けて覆う（Issue #3947）。
    assert!(table_names(&s).iter().any(|n| n == "matview_rows/mv"));
    let rt = s.db().begin_read().expect("read");
    assert!(meta_range_nonempty(&rt, LEGACY_ENTITY_META_TABLE, "mv", None).expect("meta"));
    let recorded = entity_location::recorded_attribution_in(&rt, "mv")
        .expect("attribution")
        .expect("recorded");
    drop(rt);
    assert!(cleanup_request_of(&s, "mv", recorded));
    assert!(verify_consistent(&s));
    // 同名で作り直しても旧実体は復活せず、作り直しは旧レイアウトを消さない。
    s.create_materialized_view(&def("mv")).expect("recreate");
    assert_eq!(s.read_materialized_view("mv", &a).expect("read"), None);
    assert!(table_names(&s).iter().any(|n| n == "matview_rows/mv"));
    assert!(verify_consistent(&s));
}

/// DROP で掃除要求へ結び付けた旧レイアウトは、同名の再作成後の実体の書き込み（WITH DATA 相当）でも消えない。
/// 旧世代の旧行表は、作り直した matview の UNIQUE 索引の検査にも影響しない（Issue #3947）。
#[test]
fn recreate_keeps_the_attributed_legacy_layout_and_unique_scan_ignores_it() {
    let (_g, _p, s) = open("mv-recreate-keeps-legacy");
    s.create_materialized_view(&def("mv")).expect("create");
    let a = ctx("a");
    s.replace_materialized_view_entities("mv", &[(a.clone(), vec![row("x", 1)])], 10)
        .expect("replace");
    let gen_rows = current_rows_table(&s, "mv");
    revert_to_legacy_layout(&s, "mv", &[(&a, &[row("k", 1), row("k", 2)])]);
    remove_generation_rows_table(&s, &gen_rows);
    s.drop_materialized_view("mv").expect("drop");
    s.create_materialized_view(&def("mv")).expect("recreate");
    // 削除済み世代の旧行表の重複は、空の新しい matview の UNIQUE 索引の作成を拒否しない。
    let key_a = ContextKey::from_context(&a);
    s.create_index_bound(
        &scalar_index("ux", "mv", &["label"]).with_unique(true),
        &[],
        None,
        None,
        Some(&key_a),
        Default::default(),
    )
    .expect("legacy rows of the dropped generation are not scanned");
    // 実体の書き込み（置換）でも、帰属済みの旧レイアウトは掃除要求の持ち物として残る。
    s.replace_materialized_view_entities("mv", &[(a.clone(), vec![row("y", 1)])], 10)
        .expect("replace after recreate");
    assert!(table_names(&s).iter().any(|n| n == "matview_rows/mv"));
    let rt = s.db().begin_read().expect("read");
    assert!(meta_range_nonempty(&rt, LEGACY_ENTITY_META_TABLE, "mv", None).expect("meta"));
    assert!(entity_location::recorded_attribution_in(&rt, "mv")
        .expect("attribution")
        .is_some());
}

/// 帰属の記録が現行の世代と違っても、その世代の掃除要求が無ければ旧レイアウトは誰も回収しない残骸なので、
/// REFRESH 相当の clear が従来どおり消す（Issue #3947）。
#[test]
fn clear_removes_the_legacy_layout_attributed_to_a_generation_without_cleanup_request() {
    let (_g, _p, s) = open("mv-stale-attribution-clear");
    s.create_materialized_view(&def("mv")).expect("create");
    let a = ctx("a");
    s.replace_materialized_view_entities("mv", &[(a.clone(), vec![row("x", 1)])], 10)
        .expect("replace");
    let gen_rows = current_rows_table(&s, "mv");
    revert_to_legacy_layout(&s, "mv", &[(&a, &[row("x", 1)])]);
    remove_generation_rows_table(&s, &gen_rows);
    {
        let txn = s.begin_write_txn().expect("w");
        entity_location::record_legacy_attribution_in_txn(&txn, "mv", 987_654).expect("rec");
        crate::storage::commit_log::note_ddl(&txn, "mv");
        bump_table_generation_in_txn(&txn, "mv").expect("bump");
        crate::recovery::commit_boundary::commit(txn).expect("commit");
    }
    assert!(!cleanup_request_of(&s, "mv", 987_654));
    s.clear_materialized_view_entities("mv").expect("clear");
    assert!(!table_names(&s).iter().any(|n| n == "matview_rows/mv"));
    let rt = s.db().begin_read().expect("read");
    assert!(!meta_range_nonempty(&rt, LEGACY_ENTITY_META_TABLE, "mv", None).expect("meta"));
    assert!(entity_location::recorded_attribution_in(&rt, "mv")
        .expect("attribution")
        .is_none());
}

#[test]
fn dropping_a_pending_legacy_matview_records_the_attribution_and_covers_it() {
    let (_g, _p, s) = open("mv-v1-drop");
    s.create_materialized_view(&def("mv")).expect("create");
    let a = ctx("a");
    s.replace_materialized_view_entities("mv", &[(a.clone(), vec![row("x", 1)])], 10)
        .expect("replace");
    let gen_rows = current_rows_table(&s, "mv");
    revert_to_legacy_layout(&s, "mv", &[(&a, &[row("x", 1)])]);
    remove_generation_rows_table(&s, &gen_rows);
    // 記録を外し、帰属待ちの状態（記録なし・世代つきメタなし）にする。
    {
        let txn = s.begin_write_txn().expect("w");
        entity_location::remove_legacy_attribution_in_txn(&txn, "mv").expect("rm");
        crate::storage::commit_log::note_ddl(&txn, "mv");
        bump_table_generation_in_txn(&txn, "mv").expect("bump");
        crate::recovery::commit_boundary::commit(txn).expect("commit");
    }
    s.drop_materialized_view("mv").expect("drop");
    let rt = s.db().begin_read().expect("read");
    let recorded = entity_location::recorded_attribution_in(&rt, "mv")
        .expect("attribution")
        .expect("recorded");
    drop(rt);
    assert!(cleanup_request_of(&s, "mv", recorded));
    s.create_materialized_view(&def("mv")).expect("recreate");
    assert!(lineage_of(&s, "mv").generation > recorded);
    assert_eq!(s.read_materialized_view("mv", &a).expect("read"), None);
    assert!(verify_consistent(&s));
}

#[test]
fn drop_writes_one_cleanup_request_regardless_of_context_count_and_rolls_back_with_the_txn() {
    for contexts in [1usize, 3] {
        let (_g, _p, s) = open("mv-drop-request");
        s.create_materialized_view(&def("mv")).expect("create");
        let entries: Vec<_> = ["a", "b", "c"]
            .iter()
            .take(contexts)
            .map(|t| (ctx(t), vec![row("x", 1)]))
            .collect();
        s.replace_materialized_view_entities("mv", &entries, 10)
            .expect("replace");
        let generation = lineage_of(&s, "mv").generation;
        let rows_table = current_rows_table(&s, "mv");
        // commit しない DROP は定義も要求も残さない。
        {
            let txn = s.begin_write_txn().expect("w");
            drop_materialized_view_in_txn(&txn, "mv").expect("drop");
            drop(txn);
        }
        assert!(s.materialized_view_definition("mv").expect("d").is_some());
        assert!(!cleanup_request_of(&s, "mv", generation));
        s.drop_materialized_view("mv").expect("drop");
        assert!(cleanup_request_of(&s, "mv", generation));
        assert!(table_names(&s).contains(&rows_table));
        let rt = s.db().begin_read().expect("read");
        let listed = cleanup_requests::list_cleanup_requests_page_in(&rt, None, 10).expect("list");
        assert_eq!(listed.entries.len(), 1);
        drop(rt);
        let report = s
            .verify_integrity(&crate::storage::IntegrityOptions::default())
            .expect("verify");
        assert!(report.is_consistent());
        assert_eq!(report.total(crate::storage::FindingKind::OrphanRowStore), 0);
        assert_eq!(
            report.total(crate::storage::FindingKind::MatviewCleanupPending),
            1
        );
    }
}

#[test]
fn drop_removes_unique_validity_so_a_recreated_matview_does_not_inherit_it() {
    let (_g, _p, s) = open("mv-drop-validity");
    s.create_materialized_view(&def("mv")).expect("create");
    s.create_index(&scalar_index("ux", "mv", &["label"]).with_unique(true))
        .expect("index");
    let entries: Vec<_> = ["a", "b", "c"]
        .iter()
        .map(|t| (ctx(t), vec![row("x", 1)]))
        .collect();
    s.replace_materialized_view_entities("mv", &entries, 10)
        .expect("replace");
    let validity = |s: &Storage, t: &str| {
        let rt = s.db().begin_read().expect("read");
        let decl = scalar_index("ux", "mv", &["label"]).with_unique(true);
        unique_validity::read_unique_validity(&rt, &decl, &ContextKey::from_context(&ctx(t)))
            .expect("validity")
    };
    assert_eq!(validity(&s, "a"), unique_validity::UniqueValidity::Valid);
    s.drop_materialized_view("mv").expect("drop");
    s.create_materialized_view(&def("mv")).expect("recreate");
    s.create_index(&scalar_index("ux", "mv", &["label"]).with_unique(true))
        .expect("index");
    for t in ["a", "b", "c"] {
        assert_eq!(
            validity(&s, t),
            unique_validity::UniqueValidity::Invalid,
            "{t}"
        );
    }
    s.replace_materialized_view_entities("mv", &[(ctx("a"), vec![row("y", 1)])], 10)
        .expect("replace a");
    assert_eq!(validity(&s, "a"), unique_validity::UniqueValidity::Valid);
    assert_eq!(validity(&s, "b"), unique_validity::UniqueValidity::Invalid);
    assert_eq!(validity(&s, "c"), unique_validity::UniqueValidity::Invalid);
}

/// 世代の導入前の DB を作る試験の後始末: `revert_to_legacy_layout` が物理的に残した現行の世代の行表を消す
/// （本物の導入前の DB には存在しない。残すと、世代を引けない DROP の後に要求で覆えず孤児になる）。
fn remove_generation_rows_table(s: &Storage, rows_table: &str) {
    let txn = s.begin_write_txn().expect("w");
    let def: MatviewRowsDef = TableDefinition::new(rows_table);
    txn.delete_table_logged(def).expect("delete");
    crate::storage::commit_log::note_ddl(&txn, "mv");
    bump_table_generation_in_txn(&txn, "mv").expect("bump");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
}

fn cleanup_request_of(s: &Storage, name: &str, generation: u64) -> bool {
    let rt = s.db().begin_read().expect("read");
    cleanup_requests::read_cleanup_request_in(&rt, name, generation)
        .expect("read")
        .is_some()
}

fn verify_consistent(s: &Storage) -> bool {
    let report = s
        .verify_integrity(&crate::storage::IntegrityOptions::default())
        .expect("verify");
    report.is_consistent()
        && report.total(crate::storage::FindingKind::OrphanRowStore) == 0
        && report.total(crate::storage::FindingKind::MaterializationMarkOrphan) == 0
}

#[test]
fn unique_index_creation_scans_the_legacy_layout_of_a_pre_generation_matview() {
    let (_g, _p, s) = open("mv-pre-generation-unique");
    s.create_materialized_view(&def("mv")).expect("create");
    let a = ctx("a");
    s.replace_materialized_view_entities("mv", &[(a.clone(), vec![row("k", 1)])], 10)
        .expect("replace");
    revert_to_legacy_layout(&s, "mv", &[(&a, &[row("k", 1), row("k", 2)])]);
    let key_a = ContextKey::from_context(&a);
    let err = s
        .create_index_bound(
            &scalar_index("ux", "mv", &["label"]).with_unique(true),
            &[],
            None,
            None,
            Some(&key_a),
            Default::default(),
        )
        .expect_err("duplicate in the legacy layout");
    assert!(matches!(
        err,
        crate::catalog::CreateIndexError::Catalog(CatalogError::UniqueConstraintViolation)
    ));
    assert!(s.list_indexes().expect("list").is_empty());
}

#[test]
fn unique_validity_requires_the_current_generation_meta() {
    use unique_validity::{read_unique_validity, UniqueValidity};
    let (_g, _p, s) = open("mv-validity-generation");
    s.create_materialized_view(&def("mv")).expect("create");
    let (a, b) = (ctx("a"), ctx("b"));
    s.create_index(&scalar_index("ux", "mv", &["label"]).with_unique(true))
        .expect("index");
    s.replace_materialized_view_entities(
        "mv",
        &[
            (a.clone(), vec![row("x", 1)]),
            (b.clone(), vec![row("y", 1)]),
        ],
        10,
    )
    .expect("replace");
    let declared = s
        .list_indexes()
        .expect("list")
        .into_iter()
        .find(|d| d.name == "ux")
        .expect("ux");
    let rt = s.db().begin_read().expect("read");
    let valid = |context: &PolicyContext| {
        read_unique_validity(&rt, &declared, &ContextKey::from_context(context)).expect("validity")
    };
    assert_eq!(valid(&a), UniqueValidity::Valid);
    assert_eq!(valid(&b), UniqueValidity::Valid);
    assert_eq!(valid(&ctx("carol")), UniqueValidity::Invalid);
    drop(rt);
    // 世代が進んだ後（#3948 の更新を部品で再現）は、状態が残っていても、新しい世代のメタが無い文脈は Invalid。
    let txn = s.begin_write_txn().expect("w");
    let next = MatviewLineage {
        generation: lineage_of(&s, "mv").generation + 1,
        version: 1,
    };
    lineage::store_lineage_in_txn(&txn, "mv", next).expect("advance");
    crate::storage::commit_log::note_ddl(&txn, "mv");
    bump_table_generation_in_txn(&txn, "mv").expect("bump");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
    let rt = s.db().begin_read().expect("read");
    for context in [&a, &b] {
        assert_eq!(
            read_unique_validity(&rt, &declared, &ContextKey::from_context(context))
                .expect("validity"),
            UniqueValidity::Invalid
        );
    }
}
#[test]
fn clearing_retires_the_current_generation_and_leaves_other_generations_untouched() {
    let (_g, _p, s) = open("mv-clear-scope");
    s.create_materialized_view(&def("mv")).expect("create");
    let a = ctx("a");
    s.replace_materialized_view_entities("mv", &[(a.clone(), vec![row("x", 1)])], 10)
        .expect("replace");
    let current = lineage_of(&s, "mv").generation;
    // 現行より大きい別世代（`u64::MAX` を含む。小さい世代はカウンタ上ここでは作れない）の実体を残置する。
    let others = [current + 1, current + 2, u64::MAX];
    for generation in others {
        put_entity_raw(&s, "mv", generation, 1, &a, &[row("other", 9)]);
    }
    s.clear_materialized_view_entities("mv").expect("clear");
    let rt = s.db().begin_read().expect("read");
    for generation in others {
        assert!(
            meta_range_nonempty(&rt, GENERATION_ENTITY_META_TABLE, "mv", Some(generation))
                .expect("meta"),
            "generation {generation} meta must remain"
        );
    }
    // 旧世代の実体は物理的に残り、旧世代の掃除要求が 1 件書かれる（削除は掃除ジョブの仕事。Issue #3948）。
    assert!(
        meta_range_nonempty(&rt, GENERATION_ENTITY_META_TABLE, "mv", Some(current)).expect("meta")
    );
    assert!(
        cleanup_requests::read_cleanup_request_in(&rt, "mv", current)
            .expect("request")
            .is_some()
    );
    assert_ne!(lineage_of(&s, "mv").generation, current);
}

#[test]
fn create_unique_index_marks_validity_only_for_contexts_with_current_generation_meta() {
    use unique_validity::{read_unique_validity, UniqueValidity};
    let (_g, _p, s) = open("mv-mark-current");
    s.create_materialized_view(&def("mv")).expect("create");
    let (a, b) = (ctx("a"), ctx("b"));
    s.replace_materialized_view_entities("mv", &[(a.clone(), vec![row("x", 1)])], 10)
        .expect("replace");
    // b は別世代の実体だけを持つ（現行の世代のメタが無い）。
    put_entity_raw(
        &s,
        "mv",
        lineage_of(&s, "mv").generation + 1,
        1,
        &b,
        &[row("y", 2)],
    );
    // 実行者の文脈ごとに作成を試す（現行の世代のメタを持たない b では有効にならない）。
    let ux = scalar_index("ux", "mv", &["label"]).with_unique(true);
    let key_b = ContextKey::from_context(&b);
    s.create_index_bound(&ux, &[], None, None, Some(&key_b), Default::default())
        .map_err(|_| ())
        .expect("index as b");
    s.drop_index("ux").expect("drop");
    let key_a = ContextKey::from_context(&a);
    s.create_index_bound(&ux, &[], None, None, Some(&key_a), Default::default())
        .map_err(|_| ())
        .expect("index as a");
    let declared = s
        .list_indexes()
        .expect("list")
        .into_iter()
        .find(|d| d.name == "ux")
        .expect("ux");
    let rt = s.db().begin_read().expect("read");
    let validity = |context: &PolicyContext| {
        read_unique_validity(&rt, &declared, &ContextKey::from_context(context)).expect("validity")
    };
    assert_eq!(validity(&a), UniqueValidity::Valid);
    assert_eq!(validity(&b), UniqueValidity::Invalid);
}

/// Issue #3940: 1 文脈の入れ替えは、その文脈の旧実体（縮小しても旧行を残さない）だけを置き換え、
/// 他文脈のメタ・行・版には触れない。
#[test]
fn replace_context_entity_swaps_one_context_and_leaves_others_untouched() {
    let (_g, _p, s) = open("mv-replace-one");
    s.create_materialized_view(&def("mv")).expect("create");
    let (a, b, c) = (ctx("alice"), ctx("bob"), ctx("carol"));
    let three = vec![row("x", 1), row("y", 2), row("z", 3)];
    s.replace_materialized_view_entities(
        "mv",
        &[
            (a.clone(), three.clone()),
            (b.clone(), three.clone()),
            (c.clone(), three.clone()),
        ],
        10,
    )
    .expect("populate");
    let d = s
        .materialized_view_definition("mv")
        .expect("d")
        .expect("def");
    let txn = s.begin_write_txn().expect("txn");
    replace_context_entity_in_txn(&txn, &d, &a, &[row("new", 9)], 10, false).expect("replace");
    assert_eq!(
        context_entity_version_in(&*txn, "mv", &ContextKey::from_context(&a)).expect("version"),
        Some(lineage_of(&s, "mv").version)
    );
    // 1 文脈のジョブと同じく、実体を書く commit の前に足跡を積み、表世代を進める。
    crate::storage::commit_log::note_row(&txn, "mv", "alice", Visibility::Private);
    crate::storage::commit_log::note_ddl(&txn, "mv");
    bump_table_generation_in_txn(&txn, "mv").expect("bump");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
    let ea = s
        .read_materialized_view("mv", &a)
        .expect("read")
        .expect("a");
    assert_eq!(ea.rows, vec![row("new", 9)]);
    for other in [&b, &c] {
        let e = s
            .read_materialized_view("mv", other)
            .expect("read")
            .expect("entity");
        assert_eq!(e.rows, three);
    }
}

/// Issue #3940: 旧レイアウトが帰属待ちの状態では、書かずに固定文言の `CorruptSchema` で拒否する
/// （1 文脈だけ世代つきのメタを書いて他の全文脈の旧実体を読めなくしない）。
#[test]
fn replace_context_entity_refuses_while_legacy_layout_is_pending() {
    let (_g, _p, s) = open("mv-replace-pending");
    s.create_materialized_view(&def("mv")).expect("create");
    let (a, b) = (ctx("alice"), ctx("bob"));
    s.replace_materialized_view_entities(
        "mv",
        &[
            (a.clone(), vec![row("x", 1)]),
            (b.clone(), vec![row("y", 2)]),
        ],
        10,
    )
    .expect("populate");
    revert_to_pre_keyed_layout(&s, "mv", &[(&a, &[row("x", 1)]), (&b, &[row("y", 2)])]);
    let d = s
        .materialized_view_definition("mv")
        .expect("d")
        .expect("def");
    let txn = s.begin_write_txn().expect("txn");
    let generation = lineage_of(&s, "mv").generation;
    assert!(legacy_layout_pending_in(&*txn, "mv", generation).expect("pending"));
    let res = replace_context_entity_in_txn(&txn, &d, &a, &[row("new", 9)], 10, false);
    assert!(matches!(&res, Err(CatalogError::CorruptSchema(m))
        if m == "materialized view entities are pending legacy attribution"));
    drop(txn);
}

#[test]
fn unique_validity_of_an_older_generation_is_invalid_even_when_the_gate_passes() {
    use unique_validity::{read_unique_validity, UniqueValidity};
    let (_g, _p, s) = open("mv-validity-stored-generation");
    s.create_materialized_view(&def("mv")).expect("create");
    let b = ctx("b");
    s.create_index(&scalar_index("ux", "mv", &["label"]).with_unique(true))
        .expect("index");
    s.replace_materialized_view_entities("mv", &[(b.clone(), vec![row("y", 1)])], 10)
        .expect("replace");
    let declared = s
        .list_indexes()
        .expect("list")
        .into_iter()
        .find(|d| d.name == "ux")
        .expect("ux");
    let key_b = ContextKey::from_context(&b);
    let valid = |s: &Storage| {
        let rt = s.db().begin_read().expect("read");
        read_unique_validity(&rt, &declared, &key_b).expect("validity")
    };
    assert_eq!(valid(&s), UniqueValidity::Valid);
    // 世代を進め、新しい世代の b のメタだけを書く（状態は更新しない）。関門は通るが、状態の世代が古い。
    let txn = s.begin_write_txn().expect("w");
    let current = lineage_of(&s, "mv").generation;
    lineage::store_lineage_in_txn(
        &txn,
        "mv",
        MatviewLineage {
            generation: current + 1,
            version: 1,
        },
    )
    .expect("advance");
    crate::storage::commit_log::note_ddl(&txn, "mv");
    bump_table_generation_in_txn(&txn, "mv").expect("bump");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
    put_entity_raw(&s, "mv", current + 1, 1, &b, &[row("y", 1)]);
    {
        let rt = s.db().begin_read().expect("read");
        assert!(entity_location::meta_exists_in(
            &rt,
            "mv",
            entity_location::EntityLocation::at("mv", current + 1).expect("loc"),
            &key_b
        )
        .expect("meta"));
    }
    assert_eq!(valid(&s), UniqueValidity::Invalid);
    // 新しい世代で書き直せば有効に戻る。
    s.replace_materialized_view_entities("mv", &[(b.clone(), vec![row("y", 1)])], 10)
        .expect("rewrite");
    assert_eq!(valid(&s), UniqueValidity::Valid);
}

#[test]
fn unattributed_definition_never_reads_valid() {
    use unique_validity::{read_unique_validity, UniqueValidity};
    let (_g, _p, s) = open("mv-validity-unattributed");
    s.create_materialized_view(&def("mv")).expect("create");
    let a = ctx("a");
    s.create_index(&scalar_index("ux", "mv", &["label"]).with_unique(true))
        .expect("index");
    s.replace_materialized_view_entities("mv", &[(a.clone(), vec![row("x", 1)])], 10)
        .expect("replace");
    revert_to_legacy_layout(&s, "mv", &[(&a, &[row("x", 1)])]);
    let declared = s
        .list_indexes()
        .expect("list")
        .into_iter()
        .find(|d| d.name == "ux")
        .expect("ux");
    let key_a = ContextKey::from_context(&a);
    let rt = s.db().begin_read().expect("read");
    assert_eq!(
        read_unique_validity(&rt, &declared, &key_a).expect("validity"),
        UniqueValidity::Invalid
    );
}
