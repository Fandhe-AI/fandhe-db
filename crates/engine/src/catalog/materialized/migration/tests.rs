//! 世代の導入前の matview の実体の帰属（open 時の一方向の移行。TABLE-42・Issue #3938）を Storage 水準で検証する。
//! 旧形式の DB は `test_support::revert_to_legacy_layout` で作る。SQL 経路・3 テナントの検証は
//! `core::matview_legacy_migration_tests`。
use super::*;
use crate::catalog::materialized::store_populated_in_txn;
use crate::catalog::materialized::test_support::{
    lineage_of, put_entity_raw, revert_to_legacy_layout, revert_to_pre_keyed_layout,
};
use crate::catalog::materialized::{tenant_has_entity_in, MaterializedViewDef};
use crate::catalog::{table_generation_in_txn, ColumnDef, ColumnType, TableSchema};
use crate::policy::PolicyContext;
use crate::row_codec::Value;
use crate::storage::Visibility;
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use redb::TableDefinition;

fn def(name: &str) -> MaterializedViewDef {
    MaterializedViewDef {
        name: name.to_string(),
        base_relations: vec!["base".to_string()],
        body_sql: "SELECT embedding FROM base".to_string(),
        column_aliases: Vec::new(),
        columns: vec![ColumnDef::new("label", ColumnType::Text, true)],
        populated: false,
    }
}

fn row(label: &str) -> Vec<Value> {
    vec![Value::Text(label.to_string())]
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("ctx")
}

fn open(label: &str) -> (CleanupGuard, Storage) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open");
    storage
        .create_table(&TableSchema::new(
            "base",
            vec![ColumnDef::new("embedding", ColumnType::Vector(2), false)],
        ))
        .expect("base");
    (guard, storage)
}

/// 3 テナント（alice・bob・carol）の実体を持つ旧形式の matview `name` を作る。
fn legacy_matview(s: &Storage, name: &str) {
    s.create_materialized_view(&def(name)).expect("create");
    let entities: Vec<(PolicyContext, Vec<Vec<Value>>)> = ["alice", "bob", "carol"]
        .iter()
        .map(|t| (ctx(t), vec![row(&format!("{t}-row"))]))
        .collect();
    s.replace_materialized_view_entities(name, &entities, 10)
        .expect("replace");
    let a = [row("alice-row")];
    let b = [row("bob-row")];
    let c = [row("carol-row")];
    let (ca, cb, cc) = (ctx("alice"), ctx("bob"), ctx("carol"));
    revert_to_legacy_layout(s, name, &[(&ca, &a[..]), (&cb, &b[..]), (&cc, &c[..])]);
}

fn raw_def(s: &Storage, name: &str) -> Vec<u8> {
    let rt = s.db().begin_read().expect("read");
    let t = rt.open_table(MATERIALIZED_VIEWS_TABLE).expect("defs");
    let v = t.get(name).expect("get").expect("def").value().to_vec();
    v
}

fn attribution(s: &Storage, name: &str) -> Option<u64> {
    let rt = s.db().begin_read().expect("read");
    let t = rt
        .open_table(TableDefinition::<&str, u64>::new(
            "matview_legacy_attributions",
        ))
        .ok()?;
    let v = t.get(name).expect("get").map(|g| g.value());
    v
}

#[test]
fn a_pre_generation_matview_is_attributed_and_every_tenant_reads_its_own_rows() {
    let (_g, s) = open("mig-unit-attribute");
    legacy_matview(&s, "mv");
    let v1 = raw_def(&s, "mv");
    assert_eq!(v1.first(), Some(&1));
    let table_gen = {
        let rt = s.db().begin_read().expect("read");
        table_generation_in_txn(&rt, "mv").expect("gen")
    };
    // 移行前も旧レイアウトを読み取り専用で読める（書き込みは移行後に限る）。
    for t in ["alice", "bob", "carol"] {
        let got = s
            .read_materialized_view("mv", &ctx(t))
            .expect("read")
            .expect("entity");
        assert_eq!(got.rows, vec![row(&format!("{t}-row"))], "{t}");
    }
    assert_eq!(
        s.read_materialized_view("mv", &ctx("dave")).expect("read"),
        None
    );
    assert_eq!(migrate_matview_generations(&s).expect("migrate"), 1);
    let lin = lineage_of(&s, "mv");
    assert!(lin.generation != 0 && lin.version == 1);
    assert_eq!(attribution(&s, "mv"), Some(lin.generation));
    // 本体の bytes は変わらず（v1 へ写すと移行前と同じ）、表単位の世代は同じ txn で進む。
    let v2 = raw_def(&s, "mv");
    let mapped = lineage::to_v1_layout_within_budget(&v2, usize::MAX).expect("map");
    assert_eq!(mapped, v1);
    let rt = s.db().begin_read().expect("read");
    assert!(table_generation_in_txn(&rt, "mv").expect("gen") > table_gen);
    drop(rt);
    for t in ["alice", "bob", "carol"] {
        let got = s
            .read_materialized_view("mv", &ctx(t))
            .expect("read")
            .expect("entity");
        assert_eq!(got.rows, vec![row(&format!("{t}-row"))], "{t}");
    }
    // 実体を持たないテナントには何も見えない。
    assert_eq!(
        s.read_materialized_view("mv", &ctx("dave")).expect("read"),
        None
    );
    let rt = s.db().begin_read().expect("read");
    assert!(tenant_has_entity_in(&rt, "mv", "alice").expect("has"));
    assert!(!tenant_has_entity_in(&rt, "mv", "dave").expect("has"));
    drop(rt);
    // 再実行は何もしない（冪等）。
    assert_eq!(migrate_matview_generations(&s).expect("again"), 0);
    assert_eq!(raw_def(&s, "mv"), v2);
}

#[test]
fn nothing_to_migrate_opens_no_write_transaction() {
    let (_g, s) = open("mig-unit-noop");
    s.create_materialized_view(&def("mv")).expect("create");
    let before = {
        let rt = s.db().begin_read().expect("read");
        crate::storage::current_generation_in_txn(&rt).expect("gen")
    };
    let mut touched = false;
    let n = migrate_matview_generations_with(&s, &mut |_, _| {
        touched = true;
        false
    })
    .expect("migrate");
    assert_eq!(n, 0);
    assert!(!touched);
    let rt = s.db().begin_read().expect("read");
    assert_eq!(
        crate::storage::current_generation_in_txn(&rt).expect("gen"),
        before
    );
}

#[test]
fn an_orphan_legacy_layout_is_not_attributed_and_never_read() {
    let (_g, s) = open("mig-unit-orphan");
    // 定義の無い名前の旧レイアウト（孤児）。
    {
        let txn = s.begin_write_txn().expect("w");
        {
            let mut meta = txn
                .open_table(entity_location::LEGACY_ENTITY_META_TABLE)
                .expect("meta");
            let key = super::super::ContextKey::from_context(&ctx("alice"));
            meta.insert(
                ("ghost", key.as_bytes()),
                entity_location::encode_legacy_meta(1).as_slice(),
            )
            .expect("ins");
        }
        // commit 記録（SQL-38）: 素の書き込みは DDL として記録する（変更ログ有効のオラクル試験で記録不能にならないため）。
        crate::storage::commit_log::note_ddl(&txn, "ghost");
        crate::catalog::bump_table_generation_in_txn(&txn, "ghost").expect("bump");
        crate::recovery::commit_boundary::commit(txn).expect("commit");
    }
    assert_eq!(migrate_matview_generations(&s).expect("migrate"), 0);
    assert_eq!(attribution(&s, "ghost"), None);
    // 定義が無い間は、孤児の旧メタは読み取りに現れない（`ViewNotFound`）。
    assert!(matches!(
        s.read_materialized_view("ghost", &ctx("alice")),
        Err(CatalogError::ViewNotFound(_))
    ));
    let rt = s.db().begin_read().expect("read");
    assert!(!tenant_has_entity_in(&rt, "ghost", "alice").expect("has"));
    drop(rt);
    // 同名の matview を後から作る（CREATE の経路）と、孤児の旧メタ・旧行表は同じ txn で消え、新しい定義の
    // 実体として読まれない。前提: 孤児は上で素の書き込みで作った（CREATE の経路を通らない fixture）。
    s.create_materialized_view(&def("ghost")).expect("create");
    let txn = s.begin_write_txn().expect("w");
    store_populated_in_txn(&txn, "ghost", true).expect("populated");
    crate::storage::commit_log::note_ddl(&txn, "ghost");
    crate::catalog::bump_table_generation_in_txn(&txn, "ghost").expect("bump");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
    assert_eq!(
        s.read_materialized_view("ghost", &ctx("alice"))
            .expect("read"),
        None
    );
    let rt = s.db().begin_read().expect("read");
    assert!(!entity_location::meta_present_in(
        &rt,
        entity_location::LEGACY_ENTITY_META_TABLE,
        "ghost",
        None
    )
    .expect("probe"));
    assert!(!tenant_has_entity_in(&rt, "ghost", "alice").expect("has"));
}

#[test]
fn an_undecodable_definition_is_left_alone_without_blocking_the_others() {
    let (_g, s) = open("mig-unit-corrupt");
    legacy_matview(&s, "mv");
    let junk = vec![lineage::FORMAT_V1, 1, 0xFF, 0xFF, 0xFF];
    {
        let txn = s.begin_write_txn().expect("w");
        {
            let mut t = txn.open_table(MATERIALIZED_VIEWS_TABLE).expect("defs");
            t.insert("bad", junk.as_slice()).expect("ins");
        }
        // commit 記録（SQL-38）: 素の書き込みは DDL として記録する（変更ログ有効のオラクル試験で記録不能にならないため）。
        crate::storage::commit_log::note_ddl(&txn, "bad");
        crate::catalog::bump_table_generation_in_txn(&txn, "bad").expect("bump");
        crate::recovery::commit_boundary::commit(txn).expect("commit");
    }
    assert_eq!(migrate_matview_generations(&s).expect("migrate"), 1);
    assert_eq!(raw_def(&s, "bad"), junk);
    assert_eq!(attribution(&s, "bad"), None);
    assert!(lineage_of(&s, "mv").generation != 0);
}

#[test]
fn a_crash_before_commit_leaves_nothing_and_the_next_run_converges() {
    let (_g, s) = open("mig-unit-before");
    legacy_matview(&s, "mv");
    let v1 = raw_def(&s, "mv");
    let err =
        migrate_matview_generations_with(&s, &mut |stage, _| stage == MigrationStage::BeforeCommit)
            .expect_err("interrupted");
    assert!(err.to_string().contains("interrupted"));
    assert_eq!(raw_def(&s, "mv"), v1);
    assert_eq!(attribution(&s, "mv"), None);
    assert_eq!(migrate_matview_generations(&s).expect("retry"), 1);
    assert!(attribution(&s, "mv").is_some());
}

#[test]
fn a_crash_after_commit_is_already_attributed_on_the_next_run() {
    let (_g, s) = open("mig-unit-after");
    legacy_matview(&s, "mv");
    let err =
        migrate_matview_generations_with(&s, &mut |stage, _| stage == MigrationStage::AfterCommit)
            .expect_err("interrupted");
    assert!(err.to_string().contains("interrupted"));
    let lin = lineage_of(&s, "mv");
    assert_eq!(attribution(&s, "mv"), Some(lin.generation));
    assert_eq!(migrate_matview_generations(&s).expect("retry"), 0);
    assert_eq!(lineage_of(&s, "mv"), lin);
}

#[test]
fn error_messages_do_not_carry_names_or_tenants() {
    for m in [INTERRUPTED_MESSAGE, CATALOG_MESSAGE] {
        assert!(!m.contains("mv") && !m.contains("alice"));
    }
}

/// main（世代の導入後・世代つきの実体の導入前）の形の DB: 定義は v2 のまま、実体は旧レイアウト。
fn pre_keyed_matview(s: &Storage, name: &str) {
    s.create_materialized_view(&def(name)).expect("create");
    let a = [row("alice-row")];
    let b = [row("bob-row")];
    let c = [row("carol-row")];
    let (ca, cb, cc) = (ctx("alice"), ctx("bob"), ctx("carol"));
    s.replace_materialized_view_entities(
        name,
        &[
            (ca.clone(), a.to_vec()),
            (cb.clone(), b.to_vec()),
            (cc.clone(), c.to_vec()),
        ],
        10,
    )
    .expect("replace");
    revert_to_pre_keyed_layout(s, name, &[(&ca, &a[..]), (&cb, &b[..]), (&cc, &c[..])]);
}

#[test]
fn a_versioned_definition_with_legacy_entities_is_attributed_to_its_current_generation() {
    let (_g, s) = open("mig-unit-v2");
    pre_keyed_matview(&s, "mv");
    let before = raw_def(&s, "mv");
    assert_eq!(before.first(), Some(&2));
    let lin = lineage_of(&s, "mv");
    assert_eq!(migrate_matview_generations(&s).expect("migrate"), 1);
    // 定義は書き換えず（世代も払い出し直さない）、今の世代へ帰属させる。
    assert_eq!(raw_def(&s, "mv"), before);
    assert_eq!(attribution(&s, "mv"), Some(lin.generation));
    for t in ["alice", "bob", "carol"] {
        let got = s
            .read_materialized_view("mv", &ctx(t))
            .expect("read")
            .expect("entity");
        assert_eq!(got.rows, vec![row(&format!("{t}-row"))], "{t}");
    }
    assert_eq!(
        s.read_materialized_view("mv", &ctx("dave")).expect("read"),
        None
    );
    let rt = s.db().begin_read().expect("read");
    assert!(tenant_has_entity_in(&rt, "mv", "bob").expect("has"));
    drop(rt);
    assert_eq!(migrate_matview_generations(&s).expect("again"), 0);
}

#[test]
fn a_versioned_definition_with_generation_entities_or_without_entities_is_left_alone() {
    let (_g, s) = open("mig-unit-v2-noop");
    s.create_materialized_view(&def("empty")).expect("create");
    s.create_materialized_view(&def("keyed")).expect("create");
    s.replace_materialized_view_entities("keyed", &[(ctx("alice"), vec![row("x")])], 10)
        .expect("replace");
    let mut touched = false;
    let n = migrate_matview_generations_with(&s, &mut |_, _| {
        touched = true;
        false
    })
    .expect("migrate");
    assert_eq!(n, 0);
    assert!(!touched);
    assert_eq!(attribution(&s, "empty"), None);
    assert_eq!(attribution(&s, "keyed"), None);
}

#[test]
fn legacy_entities_are_readable_without_the_migration_having_run() {
    // 変更ログを有効にした既存 DB は open で移行を書かない（LSN を欠落させない）。記録が無くても、帰属待ちの
    // 状態（旧レイアウトのメタがあり世代つきのメタが無い）の旧レイアウトは今の世代の実体として読める。
    let (_g, s) = open("mig-unit-pending-read");
    pre_keyed_matview(&s, "mv");
    let before = {
        let rt = s.db().begin_read().expect("read");
        crate::storage::current_generation_in_txn(&rt).expect("gen")
    };
    for t in ["alice", "bob", "carol"] {
        let got = s
            .read_materialized_view("mv", &ctx(t))
            .expect("read")
            .expect("entity");
        assert_eq!(got.rows, vec![row(&format!("{t}-row"))], "{t}");
    }
    assert_eq!(
        s.read_materialized_view("mv", &ctx("dave")).expect("read"),
        None
    );
    let rt = s.db().begin_read().expect("read");
    assert!(tenant_has_entity_in(&rt, "mv", "carol").expect("has"));
    assert!(!tenant_has_entity_in(&rt, "mv", "dave").expect("has"));
    assert_eq!(
        crate::storage::current_generation_in_txn(&rt).expect("gen"),
        before
    );
    drop(rt);
    assert_eq!(attribution(&s, "mv"), None);
}

#[test]
fn legacy_entities_are_not_read_once_a_generation_entity_exists() {
    let (_g, s) = open("mig-unit-coexist");
    pre_keyed_matview(&s, "mv");
    let generation = lineage_of(&s, "mv").generation;
    put_entity_raw(&s, "mv", generation, 1, &ctx("alice"), &[row("new")]);
    let got = s
        .read_materialized_view("mv", &ctx("alice"))
        .expect("read")
        .expect("entity");
    assert_eq!(got.rows, vec![row("new")]);
    // 世代つきの実体と旧レイアウトが併存する定義は、旧レイアウトを読まない（fail-closed）。
    for t in ["bob", "carol"] {
        assert_eq!(s.read_materialized_view("mv", &ctx(t)).expect("read"), None);
    }
}

#[test]
fn a_recreated_matview_does_not_revive_the_legacy_entities() {
    let (_g, s) = open("mig-unit-recreate");
    pre_keyed_matview(&s, "mv");
    s.drop_materialized_view("mv").expect("drop");
    s.create_materialized_view(&def("mv")).expect("recreate");
    s.replace_materialized_view_entities("mv", &[(ctx("alice"), vec![row("fresh")])], 10)
        .expect("replace");
    assert_eq!(
        s.read_materialized_view("mv", &ctx("bob")).expect("read"),
        None
    );
    let got = s
        .read_materialized_view("mv", &ctx("alice"))
        .expect("read")
        .expect("entity");
    assert_eq!(got.rows, vec![row("fresh")]);
}

#[test]
fn a_version_one_definition_reads_legacy_entities_but_still_rejects_writes() {
    let (_g, s) = open("mig-unit-v1-read");
    legacy_matview(&s, "mv");
    assert_eq!(lineage_of(&s, "mv").generation, 0);
    let rt = s.db().begin_read().expect("read");
    assert!(tenant_has_entity_in(&rt, "mv", "alice").expect("has"));
    assert!(!tenant_has_entity_in(&rt, "mv", "dave").expect("has"));
    drop(rt);
    // 書き込みは移行後に限り、固定文言の `CorruptSchema` で拒否する（fail-closed のまま）。
    let err = s
        .replace_materialized_view_entities("mv", &[(ctx("alice"), vec![row("new")])], 10)
        .expect_err("unattributed write");
    assert!(matches!(err, CatalogError::CorruptSchema(_)));
    let got = s
        .read_materialized_view("mv", &ctx("alice"))
        .expect("read")
        .expect("entity");
    assert_eq!(got.rows, vec![row("alice-row")]);
}

/// 帰属の記録を `generation` で書く（素の書き込みの fixture。CREATE・移行の経路を通らない前提）。
fn write_attribution_raw(s: &Storage, name: &str, generation: u64) {
    let txn = s.begin_write_txn().expect("w");
    {
        let mut t = txn
            .open_table_logged(TableDefinition::<&str, u64>::new(
                "matview_legacy_attributions",
            ))
            .expect("attributions");
        t.insert(name, generation).expect("ins");
    }
    crate::storage::commit_log::note_ddl(&txn, name);
    crate::catalog::bump_table_generation_in_txn(&txn, name).expect("bump");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
}

// intentional: docs/design/matview-materialization-boundary.md
// 3.6 の表（世代が合わない実体は読まず、移行も記録を上書きしない）
#[test]
fn legacy_entities_attributed_to_another_generation_are_neither_read_nor_overwritten() {
    let (_g, s) = open("mig-unit-other-generation");
    pre_keyed_matview(&s, "mv");
    let generation = lineage_of(&s, "mv").generation;
    let other = generation + 7;
    write_attribution_raw(&s, "mv", other);
    // 定義の世代と合わない記録がある旧レイアウトは、どのテナントにも読まれない（alice の実体も）。
    for t in ["alice", "bob", "carol", "dave"] {
        assert_eq!(
            s.read_materialized_view("mv", &ctx(t)).expect("read"),
            None,
            "{t}"
        );
    }
    let rt = s.db().begin_read().expect("read");
    assert!(!tenant_has_entity_in(&rt, "mv", "alice").expect("has"));
    drop(rt);
    // open 時の移行は記録を書き換えない（対象にならず write txn も開かない）。
    let mut touched = false;
    let n = migrate_matview_generations_with(&s, &mut |_, _| {
        touched = true;
        false
    })
    .expect("migrate");
    assert_eq!(n, 0);
    assert!(!touched);
    assert_eq!(attribution(&s, "mv"), Some(other));
    // 記録が定義の世代と一致すれば読める（既存の正常系）。
    write_attribution_raw(&s, "mv", generation);
    let got = s
        .read_materialized_view("mv", &ctx("alice"))
        .expect("read")
        .expect("entity");
    assert_eq!(got.rows, vec![row("alice-row")]);
    assert_eq!(
        s.read_materialized_view("mv", &ctx("dave")).expect("read"),
        None
    );
}
