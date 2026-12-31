//! 世代の導入前の matview の実体を、現行の定義の世代へ帰属させる open 時の一方向の移行
//! （TABLE-42 のポインタ。Issue #3938。設計記録: `docs/design/matview-materialization-boundary.md` の 5.2・10 節。
//! 先行例: `catalog::legacy_id_migration`）。
//!
//! 役割: `Storage::open_with_durability`（と、変更ログを有効にする `enable_change_log`）から 1 度だけ呼ばれ、
//! 世代を持たない旧形式（v1）の matview 定義を、新しい世代を払い出した v2 へ上げる。世代つきの定義（v2）で
//! 実体が旧レイアウトのままの DB（世代の導入後・世代つきの実体の導入前の版が作った DB）は、定義を書き換えず今の
//! 世代へそのまま帰属させる。同じ txn で、旧レイアウトの
//! 実体（`matview_entities` と `matview_rows/{名前}`）をその世代へ帰属させる記録
//! （[`super::entity_location::LEGACY_ATTRIBUTION_TABLE`]）を 1 件書く。読み取りは記録と世代が一致する間だけ旧
//! レイアウトを読む（[`super::entity_location::read_meta_in`]）。
//!
//! 方式: 作業量は定義の件数に比例し、実体の行数・文脈数に依存しない（行・メタ・行表は書き直さない。表の改名も
//! 作り直しもしない）。定義 1 件ごとに 1 つの write txn で、先頭で読み直して v1 のままかを再確認する。再実行・
//! 途中のクラッシュ（commit 前は何も残らず、commit 後は v2 になり対象から外れる）・並行プロセスでも収束する。
//! 対象（v1 の定義）が無ければ write txn を開かない。
//!
//! 不変条件:
//! - テナント境界（P0）: テナントの実体・行は読まず書かない。全テナント共有の定義 blob・記録だけを書く。帰属後も
//!   読み取りは自分の文脈キーの点 `get` だけで、他テナントの実体へは触れない。
//! - 孤児: 定義の無い名前の旧レイアウトは帰属させない（読み取りに現れない）。回収は起動時の掃除（#3950。`orphan_generations` が要求へ登録し、掃除ジョブが消す）。
//! - fail-closed: decode できない定義は移行せず残す（アクセス時に `CorruptSchema`。1 件の破損で DB 全体を開けなく
//!   しない）。redb の I/O・トランザクションのエラーは open を失敗させる。
//! - 非露出: エラー文言に名前・テナント・値を含めない（固定文言）。ログも出さない。
//! - 同一性: 定義の本体 bytes は変えず、`relation_revision` も進めない。指紋・portal の同一性は世代・版を除いた
//!   v1 レイアウトへ写すので変わらない（`lineage::to_v1_layout_within_budget`）。
//! - 世代表: 書き換えた定義の表単位の世代（`bump_table_generation_in_txn`）を、カタログの変更と同じ txn で進める。

use redb::{ReadableDatabase, ReadableTable};

use super::{
    decode_materialized_view_def, entity_location, lineage, MATERIALIZED_VIEWS_TABLE,
    MAX_MATERIALIZED_VIEWS,
};
use crate::catalog::CatalogError;
use crate::storage::change_log::CaptureWriteTxn as _;
use crate::storage::writer_use::{InternalUse, WriterUse};
use crate::storage::{Result, Storage, StorageError};

/// 故障注入の位置（テスト専用の `hook` が参照する。本番は常に中断しない）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MigrationStage {
    /// 定義の書き換え後・commit 前。`true` を返すと commit せずトランザクションを破棄する。
    BeforeCommit,
    /// 定義 1 件の commit 後。`true` を返すとそこで open を失敗させる。
    AfterCommit,
}

/// 中断時の固定文言。
const INTERRUPTED_MESSAGE: &str = "matview generation migration interrupted";
/// 定義・記録の異常時の固定文言。
const CATALOG_MESSAGE: &str = "matview generation migration failed to update the catalog";

fn catalog_to_storage(e: CatalogError) -> StorageError {
    match e {
        CatalogError::Backend(err) => StorageError::Backend(err),
        _ => StorageError::Codec(CATALOG_MESSAGE.to_string()),
    }
}

/// `Storage::open_with_durability` と `enable_change_log` から呼ぶ入口。移行した定義の件数を返す。
pub(crate) fn migrate_matview_generations(storage: &Storage) -> Result<usize> {
    migrate_matview_generations_with(storage, &mut |_, _| false)
}

/// 故障注入つきの本体。`hook(stage, 0 始まりの移行済み件数)` が `true` を返すと中断する。
pub(crate) fn migrate_matview_generations_with(
    storage: &Storage,
    hook: &mut dyn FnMut(MigrationStage, usize) -> bool,
) -> Result<usize> {
    let candidates = candidates(storage)?;
    let mut migrated = 0usize;
    for name in candidates {
        let txn = storage.begin_write_txn_for(WriterUse::Internal(InternalUse::OpenMigration))?;
        // 同一 txn の先頭で読み直して再確認する（再実行・並行プロセスでの冪等性）。
        let bytes = {
            let table = txn
                .open_table_logged(MATERIALIZED_VIEWS_TABLE)
                .map_err(|e| catalog_to_storage(e.into()))?;
            let guard = table
                .get(name.as_str())
                .map_err(|e| catalog_to_storage(e.into()))?;
            match guard {
                Some(g) => g.value().to_vec(),
                None => continue,
            }
        };
        // 世代つきの定義（v2）へ旧レイアウトで実体を書いていた版の DB も対象にする。判定は定義の版ではなく
        // 「記録も世代つきの実体も無く、旧レイアウトの実体がある」こと。v2 は既に世代を持つので、払い出し直さず
        // 今の世代へそのまま帰属させる（定義は書き換えない）。v1 は新しい世代を払い出して v2 へ上げる。
        let first = bytes.first().copied();
        if first != Some(lineage::FORMAT_V1) && first != Some(lineage::FORMAT_V2) {
            continue;
        }
        // 壊れた定義は移行せず残す（アクセス時に fail-closed で拒否される）。
        match decode_materialized_view_def(&name, &bytes) {
            Ok(_) => {}
            Err(CatalogError::Backend(err)) => return Err(StorageError::Backend(err)),
            Err(_) => continue,
        }
        let (generation, upgraded) = if first == Some(lineage::FORMAT_V1) {
            let generation =
                lineage::stamp_matview_generation_in_txn(&txn).map_err(catalog_to_storage)?;
            match lineage::attribute_v1_bytes(&bytes, generation) {
                Ok(b) => (generation, Some(b)),
                Err(CatalogError::Backend(err)) => return Err(StorageError::Backend(err)),
                Err(_) => continue,
            }
        } else {
            let generation = match lineage::lineage_of_bytes(&bytes) {
                Ok(l) => l.generation,
                Err(CatalogError::Backend(err)) => return Err(StorageError::Backend(err)),
                Err(_) => continue,
            };
            match entity_location::legacy_pending_in(&*txn, &name, generation) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(CatalogError::Backend(err)) => return Err(StorageError::Backend(err)),
                Err(_) => continue,
            }
            (generation, None)
        };
        if let Some(upgraded) = upgraded {
            let mut table = txn
                .open_table_logged(MATERIALIZED_VIEWS_TABLE)
                .map_err(|e| catalog_to_storage(e.into()))?;
            table
                .insert(name.as_str(), upgraded.as_slice())
                .map_err(|e| catalog_to_storage(e.into()))?;
        }
        entity_location::record_legacy_attribution_in_txn(&txn, &name, generation)
            .map_err(catalog_to_storage)?;
        if hook(MigrationStage::BeforeCommit, migrated) {
            drop(txn);
            return Err(StorageError::Codec(INTERRUPTED_MESSAGE.to_string()));
        }
        // commit 記録（SQL-38・Issue #2404）: 移行はカタログを変える書き込みのため DDL として記録する。
        crate::storage::commit_log::note_ddl(&txn, &name);
        // 定義が変わるため表単位の世代を同じ txn で進める（世代照合の網羅検査に従う。カタログ変更と組にする規約）。
        super::super::bump_table_generation_in_txn(&txn, &name).map_err(catalog_to_storage)?;
        crate::recovery::commit_boundary::commit(txn)?;
        migrated += 1;
        if hook(MigrationStage::AfterCommit, migrated) {
            return Err(StorageError::Codec(INTERRUPTED_MESSAGE.to_string()));
        }
    }
    Ok(migrated)
}

/// 読み取り txn で、移行の対象（v1 の定義、または旧レイアウトの実体が帰属待ちの v2 の定義）の名前を集める（辞書順）。対象が無ければ空を返し、
/// write txn を開かない。件数は定義の上限で頭打ちにする（上限を超える分は未帰属のまま残り、読まれない）。
fn candidates(storage: &Storage) -> Result<Vec<String>> {
    let read = storage.db().begin_read().map_err(StorageError::from)?;
    let table = match read.open_table(MATERIALIZED_VIEWS_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
        Err(e) => return Err(catalog_to_storage(e.into())),
    };
    let mut names = Vec::new();
    for entry in table.iter().map_err(|e| catalog_to_storage(e.into()))? {
        let (key, value) = entry.map_err(|e| catalog_to_storage(e.into()))?;
        let bytes = value.value();
        let pending = match bytes.first().copied() {
            Some(lineage::FORMAT_V1) => true,
            // v2 は旧レイアウトの実体が帰属待ちのときだけ（定義 1 件につき点検査 3 回。実体の件数に依存しない）。
            Some(lineage::FORMAT_V2) => match lineage::lineage_of_bytes(bytes) {
                Ok(l) => {
                    match entity_location::legacy_pending_in(&read, key.value(), l.generation) {
                        Ok(p) => p,
                        Err(CatalogError::Backend(err)) => return Err(StorageError::Backend(err)),
                        Err(_) => false,
                    }
                }
                Err(_) => false,
            },
            _ => false,
        };
        if pending {
            if names.len() >= MAX_MATERIALIZED_VIEWS {
                break;
            }
            names.push(key.value().to_string());
        }
    }
    Ok(names)
}

#[cfg(test)]
mod tests;
