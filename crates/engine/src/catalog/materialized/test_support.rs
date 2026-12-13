//! matview の実体の置き場所（[`super::entity_location`]）を、単体テストが再現するための部品（`#[cfg(test)]`。Issue #3937）。
//!
//! 役割: 物理名・世代を決め打ちせずに、古い世代の残置・`populated` 偽の下の実体・世代の導入前の DB の形を作る。
//! `catalog::materialized::tests` と `core` 配下の 3 テナントのテストが使う。#3938 の移行の前後のテストでも
//! [`revert_to_legacy_layout`] を再利用できる。本番コードからは参照しない。

use redb::{ReadableDatabase, ReadableTable, TableDefinition};

use super::bump_table_generation_in_txn;
use super::entity_location::{self, EntityLocation, GENERATION_ENTITY_META_TABLE};
use super::lineage::{self, MatviewLineage};
use super::{
    legacy_rows_table_name, ContextKey, MatviewRowsDef, LEGACY_ENTITY_META_TABLE,
    MATERIALIZED_VIEWS_TABLE,
};
use crate::catalog::{Storage, TableSchema};
use crate::policy::PolicyContext;
use crate::row_codec::{self, Value};
use crate::storage::change_log::CaptureWriteTxn as _;
use crate::storage::Visibility;

/// matview `name` の現行の世代・版。
pub(crate) fn lineage_of(s: &Storage, name: &str) -> MatviewLineage {
    let rt = s.db().begin_read().expect("read");
    lineage::read_lineage_in(&rt, name)
        .expect("lineage")
        .expect("definition")
}

/// 現行の世代の行表名。
pub(crate) fn current_rows_table(s: &Storage, name: &str) -> String {
    format!(
        "{}{name}/{}",
        entity_location::ROWS_TABLE_PREFIX,
        lineage_of(s, name).generation
    )
}

fn schema_of(s: &Storage, name: &str) -> TableSchema {
    let def = s
        .materialized_view_definition(name)
        .expect("definition")
        .expect("matview");
    TableSchema::new(name.to_string(), def.columns)
}

/// 指定の世代・文脈へ、メタ v2（版 `version`・件数 `rows.len()`）と行を直接書く（古い世代の残置や、
/// `populated` 偽の下の実体を再現する。定義・`populated` には触れない）。
pub(crate) fn put_entity_raw(
    s: &Storage,
    name: &str,
    generation: u64,
    version: u64,
    context: &PolicyContext,
    rows: &[Vec<Value>],
) {
    let schema = schema_of(s, name);
    let key = ContextKey::from_context(context);
    let loc = EntityLocation::at(name, generation).expect("loc");
    let txn = s.begin_write_txn().expect("w");
    {
        let table_name = loc.rows_table_name();
        let rows_def: MatviewRowsDef = TableDefinition::new(&table_name);
        let mut rows_table = txn.open_table(rows_def).expect("rows");
        for (i, values) in rows.iter().enumerate() {
            let encoded =
                row_codec::encode_row(&schema, context.tenant_id(), Visibility::Private, values)
                    .expect("enc");
            rows_table
                .insert((key.as_bytes(), i as u64), encoded.as_slice())
                .expect("ins");
        }
        let mut meta = txn.open_table(GENERATION_ENTITY_META_TABLE).expect("meta");
        meta.insert(
            (name, loc.meta_key(&key).as_slice()),
            entity_location::encode_meta_v2(version, rows.len() as u64).as_slice(),
        )
        .expect("ins");
    }
    crate::storage::commit_log::note_ddl(&txn, name);
    bump_table_generation_in_txn(&txn, name).expect("bump");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
}

/// 現行の世代の、`context` の実体のメタだけを消す（他の文脈の実体は残る。他テナントの有無で読み取りの応答が
/// 変わらないことの検証に使う）。
pub(crate) fn remove_context_meta_raw(s: &Storage, name: &str, context: &PolicyContext) {
    let key = ContextKey::from_context(context);
    let loc = EntityLocation::at(name, lineage_of(s, name).generation).expect("loc");
    let txn = s.begin_write_txn().expect("w");
    {
        let mut meta = txn.open_table(GENERATION_ENTITY_META_TABLE).expect("meta");
        meta.remove((name, loc.meta_key(&key).as_slice()))
            .expect("remove");
    }
    crate::storage::commit_log::note_ddl(&txn, name);
    bump_table_generation_in_txn(&txn, name).expect("bump");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
}

/// 現行の世代の、`context` の実体のメタを decode 不能なバイト列へ書き換える（読めない状態の fail-closed の検証用）。
pub(crate) fn corrupt_context_meta_raw(s: &Storage, name: &str, context: &PolicyContext) {
    let key = ContextKey::from_context(context);
    let loc = EntityLocation::at(name, lineage_of(s, name).generation).expect("loc");
    let txn = s.begin_write_txn().expect("w");
    {
        let mut meta = txn.open_table(GENERATION_ENTITY_META_TABLE).expect("meta");
        meta.insert(
            (name, loc.meta_key(&key).as_slice()),
            [0xFFu8; 3].as_slice(),
        )
        .expect("ins");
    }
    crate::storage::commit_log::note_ddl(&txn, name);
    bump_table_generation_in_txn(&txn, name).expect("bump");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
}

/// `contexts` の実体を旧レイアウト（`matview_entities` の v1 値と `matview_rows/{名前}`）へ書く（定義は触らない）。
/// 変更ログ有効の DB でも使えるよう、捕捉の包み（`*_logged`）を通して書く。
fn put_legacy_entities(
    txn: &redb::WriteTransaction,
    name: &str,
    schema: &TableSchema,
    contexts: &[(&PolicyContext, &[Vec<Value>])],
) {
    let legacy_name = legacy_rows_table_name(name);
    let rows_def: MatviewRowsDef = TableDefinition::new(&legacy_name);
    let mut rows_table = txn.open_table_logged(rows_def).expect("rows");
    let mut meta = txn
        .open_table_logged(LEGACY_ENTITY_META_TABLE)
        .expect("meta");
    for (context, rows) in contexts {
        let key = ContextKey::from_context(context);
        for (i, values) in rows.iter().enumerate() {
            let encoded =
                row_codec::encode_row(schema, context.tenant_id(), Visibility::Private, values)
                    .expect("enc");
            rows_table
                .insert((key.as_bytes(), i as u64), encoded.as_slice())
                .expect("ins");
        }
        meta.insert(
            (name, key.as_bytes()),
            entity_location::encode_legacy_meta(rows.len() as u64).as_slice(),
        )
        .expect("ins");
    }
}

/// DB を世代の導入後・世代つきの実体の導入前の形（main の #3936 の形）へ戻す: 定義は v2 のまま（世代・版を持つ）、
/// 現行の世代の実体（メタ・行表）を消し、`contexts` の実体を旧レイアウトへ書く。
pub(crate) fn revert_to_pre_keyed_layout(
    s: &Storage,
    name: &str,
    contexts: &[(&PolicyContext, &[Vec<Value>])],
) {
    let schema = schema_of(s, name);
    let generation = lineage_of(s, name).generation;
    let loc = EntityLocation::at(name, generation).expect("loc");
    let txn = s.begin_write_txn().expect("w");
    {
        let mut meta = txn
            .open_table_logged(GENERATION_ENTITY_META_TABLE)
            .expect("meta");
        let keys: Vec<Vec<u8>> = meta
            .iter()
            .expect("iter")
            .map(|e| e.expect("entry").0.value().1.to_vec())
            .collect();
        for k in keys {
            meta.remove((name, k.as_slice())).expect("remove");
        }
    }
    let rows_name = loc.rows_table_name();
    let rows_def: MatviewRowsDef = TableDefinition::new(&rows_name);
    txn.delete_table_logged(rows_def).expect("drop rows");
    put_legacy_entities(&txn, name, &schema, contexts);
    crate::storage::commit_log::note_ddl(&txn, name);
    bump_table_generation_in_txn(&txn, name).expect("bump");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
}

/// DB を世代の導入前の形へ戻す: 定義を v1（世代 0・未帰属）へ書き換え、`contexts` の実体を旧レイアウト
/// （`matview_entities` の v1 値と `matview_rows/{名前}`）へ書く。現行の世代の実体は消さない（物理的に残り、
/// 読まれないことの確認に使える）。
pub(crate) fn revert_to_legacy_layout(
    s: &Storage,
    name: &str,
    contexts: &[(&PolicyContext, &[Vec<Value>])],
) {
    let schema = schema_of(s, name);
    let txn = s.begin_write_txn().expect("w");
    {
        let mut table = txn
            .open_table_logged(MATERIALIZED_VIEWS_TABLE)
            .expect("defs");
        let v2 = table.get(name).expect("get").expect("def").value().to_vec();
        let v1 = lineage::to_v1_layout_within_budget(&v2, usize::MAX).expect("v1");
        table.insert(name, v1.as_slice()).expect("ins");
    }
    put_legacy_entities(&txn, name, &schema, contexts);
    crate::storage::commit_log::note_ddl(&txn, name);
    bump_table_generation_in_txn(&txn, name).expect("bump");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
}
