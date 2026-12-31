//! 既存 DB のオブジェクトへ起動時に OID を冪等に付与する（設計記録:
//! `docs/design/system-catalog-tenant-boundary.md` D4、Issue #4380。親 #3344 の I1）。
//!
//! 役割: OID 台帳の結線より前に作られたオブジェクト（SCHEMA 自体、SCHEMA 配下の表・ビュー・matview・索引・SEQUENCE・ENUM 型、
//! UDF・ロール・トリガ・ポリシー）と従属物（行型・配列型・制約・既定値）のうち、OID を持たないものへ払い出す。
//! 呼び出しは運用者の起動手順だけ（`Storage::open` の中では走らない。復元の staging・レプリカで払い出さないため）。
//!
//! 不変条件:
//! - テナント境界（P0）: テナントごとに独立して処理し、台帳はそのテナントのスコープの点操作だけで触る。付与順は
//!   `(SCHEMA 名, 種別, 名前部)` で決め、全テナント共有の内部 ID（`#<id>.` の数値）を並びに使わない。
//!   値・欠番・枯渇・skip の判定は自テナントの状態と運用者が与えた下限だけで決まる。
//! - 冪等: 既存の行は消さず値も変えない。各 txn の先頭で状態を読み直し、対象が無ければ書かない。
//! - 異常終了: batch ごとに commit する。途中で止まっても再実行で重複・欠落なく完了する（欠番は残りうる）。
//! - fail-closed: 停止中は払い出さない。1 テナントの失敗はそのテナントだけを飛ばし、I/O の失敗は `Err`。
//! - 非露出: エラー文言は固定でテナント名・鍵・OID を含めない。

use std::collections::BTreeMap;

use redb::{ReadableDatabase, ReadableTable};

use crate::catalog::oid_alloc::{ensure_oid_headroom, OidAllocError, OID_TXN_RESERVE};
use crate::catalog::oid_ddl::{self, OidWriteError};
use crate::catalog::oid_ledger::OidObjectKind;
use crate::storage::read_source::ReadSource;
use crate::storage::writer_use::{InternalUse, WriterUse};
use crate::storage::{Result, Storage, StorageError};

use super::function::FUNCTIONS_TABLE;
use super::namespace::{
    alive_schema_ids_in_txn, enumerate_schema_objects_in_txn, schema_names_for_tenant_in_txn,
    SCHEMAS_TABLE,
};
use super::policy::POLICIES_TABLE;
use super::role::{validate_tenant, ROLES_TABLE};
use super::trigger::TRIGGERS_TABLE;
use super::{
    CatalogError, CATALOG_TABLE, ENUM_TYPES_TABLE, INDEX_CATALOG_TABLE, MAX_LIST_TABLES,
    VIEWS_TABLE,
};

/// 中断時の固定文言。
const INTERRUPTED_MESSAGE: &str = "object identifier assignment interrupted";
/// 失敗時の固定文言。
const FAILED_MESSAGE: &str = "object identifier assignment failed";

/// 1 batch（1 回の write txn）の最大オブジェクト数。
const MAX_BATCH_OBJECTS: usize = 256;
/// 1 テナントが持てる対象の上限。超えたらそのテナントを飛ばす（確保量の上限）。
const MAX_CANDIDATES_PER_TENANT: usize = 200_000;

/// 故障注入の位置（テスト専用の `hook` が参照する。本番は常に中断しない）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BackfillStage {
    /// 先取りの commit の後・batch の write txn を開く前。
    AfterHeadroom,
    /// batch の書き込み後・commit 前。`true` を返すと commit せず破棄する。
    BeforeCommit,
    /// batch の commit 後。
    AfterCommit,
}

/// 付与の結果。件数だけで、テナント名・鍵・OID は持たない。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OidBackfillSummary {
    /// 払い出した OID の個数。
    pub assigned: usize,
    /// 付与を見送ったテナントの数（範囲の枯渇・台帳の破損・上限超過）。
    pub skipped_tenants: usize,
    /// 復元・昇格の後の停止中で、何も払い出さなかった。
    pub suspended: bool,
}

/// 台帳の種別ごとの 1 オブジェクトあたりの OID 個数の上限（親 + 行型 + 配列型 + 表の従属物）。
/// 表の従属物は PK 1 + UNIQUE・CHECK・FK 各 32 + 既定値 256 = 353。
fn max_oids(kind: OidObjectKind) -> u32 {
    match kind {
        OidObjectKind::Table => 360,
        OidObjectKind::View | OidObjectKind::MaterializedView => 3,
        OidObjectKind::EnumType => 2,
        _ => 1,
    }
}

fn rank(kind: OidObjectKind) -> u8 {
    match kind {
        // SCHEMA は同じ SCHEMA 名の中で配下より先に付与する（ロールは SCHEMA 名が空なので衝突しない）。
        OidObjectKind::Schema | OidObjectKind::Role => 0,
        OidObjectKind::Function => 1,
        OidObjectKind::Table => 2,
        OidObjectKind::View => 3,
        OidObjectKind::MaterializedView => 4,
        OidObjectKind::Index => 5,
        OidObjectKind::Sequence => 6,
        OidObjectKind::EnumType => 7,
        OidObjectKind::Trigger => 8,
        _ => 9,
    }
}

fn cat<E: Into<CatalogError>>(e: E) -> StorageError {
    match e.into() {
        CatalogError::Backend(err) => StorageError::Backend(err),
        _ => StorageError::Codec(FAILED_MESSAGE.to_string()),
    }
}

/// 付与の対象 1 件。`order` は自テナントから見える属性だけで作った並び順のキー。
struct Candidate {
    order: (String, u8, String),
    kind: OidObjectKind,
    key: String,
}

/// 表を走査して集めた、テナントごとの対象の素材。
#[derive(Default)]
struct RawTenant {
    roles: Vec<String>,
    functions: Vec<String>,
    triggers: Vec<(String, String)>,
    policies: Vec<(String, String)>,
    overflow: bool,
}

fn push_capped<T>(list: &mut Vec<T>, overflow: &mut bool, item: T) {
    if list.len() >= MAX_LIST_TABLES {
        *overflow = true;
    } else {
        list.push(item);
    }
}

/// テナントを鍵に持つカタログ表を 1 回ずつ走査して、テナントごとの素材に振り分ける（保守経路。各行は
/// 自分のテナントの素材にだけ入り、他テナントの用途で読んで捨てる処理は無い）。
fn gather_raw(read: &redb::ReadTransaction) -> Result<BTreeMap<String, RawTenant>> {
    let mut out: BTreeMap<String, RawTenant> = BTreeMap::new();
    match read.open_table(SCHEMAS_TABLE) {
        Ok(t) => {
            for entry in t.iter().map_err(cat)? {
                let (k, _) = entry.map_err(cat)?;
                let tenant = k.value().0;
                if validate_tenant(tenant).is_ok() && !out.contains_key(tenant) {
                    out.insert(tenant.to_string(), RawTenant::default());
                }
            }
        }
        Err(redb::TableError::TableDoesNotExist(_)) => {}
        Err(e) => return Err(cat(e)),
    }
    match read.open_table(ROLES_TABLE) {
        Ok(t) => {
            for entry in t.iter().map_err(cat)? {
                let (k, _) = entry.map_err(cat)?;
                let (tenant, name) = k.value();
                if validate_tenant(tenant).is_ok() {
                    let raw = out.entry(tenant.to_string()).or_default();
                    push_capped(&mut raw.roles, &mut raw.overflow, name.to_string());
                }
            }
        }
        Err(redb::TableError::TableDoesNotExist(_)) => {}
        Err(e) => return Err(cat(e)),
    }
    match read.open_table(FUNCTIONS_TABLE) {
        Ok(t) => {
            for entry in t.iter().map_err(cat)? {
                let (k, _) = entry.map_err(cat)?;
                let (tenant, function_key, _sig) = k.value();
                if validate_tenant(tenant).is_ok() {
                    let raw = out.entry(tenant.to_string()).or_default();
                    // 同じ名前の定義はシグネチャ違いで連続する。台帳の鍵は名前だけなので 1 件にまとめる。
                    if raw.functions.last().map(String::as_str) != Some(function_key) {
                        push_capped(
                            &mut raw.functions,
                            &mut raw.overflow,
                            function_key.to_string(),
                        );
                    }
                }
            }
        }
        Err(redb::TableError::TableDoesNotExist(_)) => {}
        Err(e) => return Err(cat(e)),
    }
    match read.open_table(TRIGGERS_TABLE) {
        Ok(t) => {
            for entry in t.iter().map_err(cat)? {
                let (k, _) = entry.map_err(cat)?;
                let (table_key, tenant, name) = k.value();
                if validate_tenant(tenant).is_ok() {
                    let raw = out.entry(tenant.to_string()).or_default();
                    push_capped(
                        &mut raw.triggers,
                        &mut raw.overflow,
                        (table_key.to_string(), name.to_string()),
                    );
                }
            }
        }
        Err(redb::TableError::TableDoesNotExist(_)) => {}
        Err(e) => return Err(cat(e)),
    }
    match read.open_table(POLICIES_TABLE) {
        Ok(t) => {
            for entry in t.iter().map_err(cat)? {
                let (k, _) = entry.map_err(cat)?;
                let (table_key, tenant, name) = k.value();
                if validate_tenant(tenant).is_ok() {
                    let raw = out.entry(tenant.to_string()).or_default();
                    push_capped(
                        &mut raw.policies,
                        &mut raw.overflow,
                        (table_key.to_string(), name.to_string()),
                    );
                }
            }
        }
        Err(redb::TableError::TableDoesNotExist(_)) => {}
        Err(e) => return Err(cat(e)),
    }
    Ok(out)
}

/// 関係のキーを `(SCHEMA 名, 名前部)` に直す。`public` 形は SCHEMA 名が空。`#<id>.` はこのテナントの SCHEMA の
/// 名前へ置き換え、テナントに無い ID（取り残し）は `None`（付与しない）。
fn place(key: &str, names: &BTreeMap<u64, String>) -> Option<(String, String)> {
    match key.strip_prefix('#') {
        Some(rest) => {
            let (digits, name) = rest.split_once('.')?;
            let id: u64 = digits.parse().ok()?;
            Some((names.get(&id)?.clone(), name.to_string()))
        }
        None => Some((String::new(), key.to_string())),
    }
}

/// テナントの付与対象を、付与順に並べて返す。`None` はそのテナントを見送る（上限超過・破損）。
fn build_candidates(
    read: &redb::ReadTransaction,
    tenant: &str,
    raw: &RawTenant,
) -> Result<Option<Vec<Candidate>>> {
    if raw.overflow {
        return Ok(None);
    }
    let names = match schema_names_for_tenant_in_txn(read, tenant) {
        Ok(n) => n,
        Err(CatalogError::Backend(e)) => return Err(StorageError::Backend(e)),
        Err(_) => return Ok(None),
    };
    let mut out: Vec<Candidate> = Vec::new();
    let add = |out: &mut Vec<Candidate>,
               kind: OidObjectKind,
               key: String,
               place: Option<(String, String)>,
               name_prefix: Option<&str>| {
        let Some((schema, name)) = place else { return };
        let name = match name_prefix {
            Some(p) => format!("{name}/{p}"),
            None => name,
        };
        out.push(Candidate {
            order: (schema, rank(kind), name),
            kind,
            key,
        });
    };
    for (id, name) in &names {
        add(
            &mut out,
            OidObjectKind::Schema,
            oid_ddl::schema_ledger_key(*id).map_err(cat)?,
            Some((name.clone(), String::new())),
            None,
        );
        let objs = match enumerate_schema_objects_in_txn(read, *id) {
            Ok(o) => o,
            Err(CatalogError::Backend(e)) => return Err(StorageError::Backend(e)),
            Err(_) => return Ok(None),
        };
        for (kind, keys) in [
            (OidObjectKind::Table, objs.tables),
            (OidObjectKind::View, objs.views),
            (OidObjectKind::MaterializedView, objs.matviews),
            (OidObjectKind::Index, objs.indexes),
            (OidObjectKind::Sequence, objs.sequences),
            (OidObjectKind::EnumType, objs.enum_types),
        ] {
            for key in keys {
                let p = place(&key, &names);
                add(&mut out, kind, key, p, None);
            }
        }
        if out.len() > MAX_CANDIDATES_PER_TENANT {
            return Ok(None);
        }
    }
    for name in &raw.roles {
        if let Ok(key) = oid_ddl::role_ledger_key(name) {
            add(
                &mut out,
                OidObjectKind::Role,
                key,
                Some((String::new(), name.clone())),
                None,
            );
        }
    }
    for function_key in &raw.functions {
        if let Ok(key) = oid_ddl::function_ledger_key(function_key) {
            let p = place(function_key, &names);
            add(&mut out, OidObjectKind::Function, key, p, None);
        }
    }
    for (kind, list) in [
        (OidObjectKind::Trigger, &raw.triggers),
        (OidObjectKind::Policy, &raw.policies),
    ] {
        for (table_key, name) in list {
            if let Ok(key) = oid_ddl::relation_child_ledger_key(table_key, name) {
                let p = place(table_key, &names);
                add(&mut out, kind, key, p, Some(name));
            }
        }
    }
    if out.len() > MAX_CANDIDATES_PER_TENANT {
        return Ok(None);
    }
    out.sort_by(|a, b| a.order.cmp(&b.order).then_with(|| a.key.cmp(&b.key)));
    Ok(Some(out))
}

fn str_key_exists<R: ReadSource>(
    src: &R,
    def: redb::TableDefinition<&str, &[u8]>,
    key: &str,
) -> std::result::Result<bool, CatalogError> {
    match src.open_table(def) {
        Ok(t) => Ok(t.get(key)?.is_some()),
        Err(redb::TableError::TableDoesNotExist(_)) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// 対象の本体が（この txn の見え方で）まだ存在するか。読み取りから書き込みまでの間に消えた対象へ払い出さない。
fn exists_in_txn<R: ReadSource>(
    src: &R,
    scope: &str,
    kind: OidObjectKind,
    key: &str,
) -> std::result::Result<bool, CatalogError> {
    match kind {
        OidObjectKind::Table => str_key_exists(src, CATALOG_TABLE, key),
        OidObjectKind::View => str_key_exists(src, VIEWS_TABLE, key),
        OidObjectKind::MaterializedView => {
            str_key_exists(src, super::materialized::MATERIALIZED_VIEWS_TABLE, key)
        }
        OidObjectKind::Index => str_key_exists(src, INDEX_CATALOG_TABLE, key),
        OidObjectKind::EnumType => str_key_exists(src, ENUM_TYPES_TABLE, key),
        OidObjectKind::Sequence => {
            let Some((schema, name)) = key.split_once('.') else {
                return Ok(false);
            };
            match src.open_table(super::sequence::SEQUENCES_TABLE) {
                Ok(t) => Ok(t.get((schema, name))?.is_some()),
                Err(redb::TableError::TableDoesNotExist(_)) => Ok(false),
                Err(e) => Err(e.into()),
            }
        }
        OidObjectKind::Role => match src.open_table(ROLES_TABLE) {
            Ok(t) => Ok(t.get((scope, key))?.is_some()),
            Err(redb::TableError::TableDoesNotExist(_)) => Ok(false),
            Err(e) => Err(e.into()),
        },
        OidObjectKind::Function => match src.open_table(FUNCTIONS_TABLE) {
            Ok(t) => match t.range((scope, key, "")..)?.next().transpose()? {
                Some((k, _)) => {
                    let (s, f, _) = k.value();
                    Ok(s == scope && f == key)
                }
                None => Ok(false),
            },
            Err(redb::TableError::TableDoesNotExist(_)) => Ok(false),
            Err(e) => Err(e.into()),
        },
        OidObjectKind::Trigger | OidObjectKind::Policy => {
            let Some((table_key, name)) = key.rsplit_once('/') else {
                return Ok(false);
            };
            let def = if kind == OidObjectKind::Trigger {
                TRIGGERS_TABLE
            } else {
                POLICIES_TABLE
            };
            match src.open_table(def) {
                Ok(t) => Ok(t.get((table_key, scope, name))?.is_some()),
                Err(redb::TableError::TableDoesNotExist(_)) => Ok(false),
                Err(e) => Err(e.into()),
            }
        }
        _ => Ok(false),
    }
}

/// 起動手順から呼ぶ入口。払い出した OID の個数などを返す。
pub(crate) fn assign_missing_oids(storage: &Storage) -> Result<OidBackfillSummary> {
    assign_missing_oids_with(storage, &mut |_, _| false)
}

/// 故障注入つきの本体。`hook(段階, 0 始まりの batch 番号)` が `true` を返すと中断して `Err`。
pub(crate) fn assign_missing_oids_with(
    storage: &Storage,
    hook: &mut dyn FnMut(BackfillStage, usize) -> bool,
) -> Result<OidBackfillSummary> {
    let mut summary = OidBackfillSummary::default();
    // レプリカ・一時 DB・変更ログが要るのに無効な DB では書かない（R6）。
    if storage.is_read_replica() || storage.is_temp_scoped() || storage.change_log_required() {
        return Ok(summary);
    }
    match storage.oid_allocator().is_suspended(storage) {
        Ok(false) => {}
        Ok(true) => {
            summary.suspended = true;
            return Ok(summary);
        }
        Err(_) => return Err(StorageError::Codec(FAILED_MESSAGE.to_string())),
    }
    let raw = {
        let read = storage.db().begin_read().map_err(StorageError::from)?;
        gather_raw(&read)?
    };
    let mut batch_no = 0usize;
    for (tenant, raw) in &raw {
        match run_tenant(storage, tenant, raw, hook, &mut batch_no)? {
            TenantEnd::Done(n) => summary.assigned += n,
            TenantEnd::Skipped(n) => {
                summary.assigned += n;
                summary.skipped_tenants += 1;
            }
        }
    }
    Ok(summary)
}

enum TenantEnd {
    Done(usize),
    /// 見送り。それまでに commit できた個数を持つ。
    Skipped(usize),
}

fn run_tenant(
    storage: &Storage,
    scope: &str,
    raw: &RawTenant,
    hook: &mut dyn FnMut(BackfillStage, usize) -> bool,
    batch_no: &mut usize,
) -> Result<TenantEnd> {
    let pending: Vec<Candidate> = {
        let read = storage.db().begin_read().map_err(StorageError::from)?;
        let Some(cands) = build_candidates(&read, scope, raw)? else {
            return Ok(TenantEnd::Skipped(0));
        };
        let mut pending = Vec::new();
        for c in cands {
            match oid_ddl::backfill_needed(&read, scope, c.kind, &c.key) {
                Ok(true) => pending.push(c),
                Ok(false) => {}
                Err(CatalogError::Backend(e)) => return Err(StorageError::Backend(e)),
                // 台帳の破損など Backend 以外の失敗は、付与を続けずテナントごと見送る（fail-closed）。
                Err(_) => return Ok(TenantEnd::Skipped(0)),
            }
        }
        pending
    };
    let mut assigned = 0usize;
    let mut start = 0usize;
    while start < pending.len() {
        let mut end = start;
        let mut cost = 0u32;
        while end < pending.len() && end - start < MAX_BATCH_OBJECTS {
            let next = max_oids(pending[end].kind);
            if end > start && cost + next > OID_TXN_RESERVE {
                break;
            }
            cost += next;
            end += 1;
        }
        match run_batch(storage, scope, &pending[start..end], cost, hook, *batch_no)? {
            Some(n) => assigned += n,
            None => return Ok(TenantEnd::Skipped(assigned)),
        }
        *batch_no += 1;
        start = end;
    }
    Ok(TenantEnd::Done(assigned))
}

/// 1 batch を 1 回の write txn で書いて commit する。`None` はテナントの見送り（txn は破棄済み）。
fn run_batch(
    storage: &Storage,
    scope: &str,
    batch: &[Candidate],
    want: u32,
    hook: &mut dyn FnMut(BackfillStage, usize) -> bool,
    batch_no: usize,
) -> Result<Option<usize>> {
    let interrupted = || StorageError::Codec(INTERRUPTED_MESSAGE.to_string());
    match ensure_oid_headroom(storage, scope, want) {
        Ok(()) => {}
        Err(OidAllocError::Storage) => return Err(StorageError::Codec(FAILED_MESSAGE.to_string())),
        Err(_) => return Ok(None),
    }
    if hook(BackfillStage::AfterHeadroom, batch_no) {
        return Err(interrupted());
    }
    let txn = storage.begin_write_txn_for(WriterUse::Internal(InternalUse::OpenMigration))?;
    // SCHEMA の生存は batch 分をまとめて 1 回の走査で確かめる（自テナントの範囲だけを読む）。
    let schema_ids: Vec<u64> = batch
        .iter()
        .filter(|c| c.kind == OidObjectKind::Schema)
        .filter_map(|c| oid_ddl::schema_id_from_ledger_key(&c.key))
        .collect();
    let alive_schemas = match alive_schema_ids_in_txn(&*txn, scope, &schema_ids) {
        Ok(ids) => ids,
        Err(CatalogError::Backend(e)) => return Err(StorageError::Backend(e)),
        Err(_) => return Ok(None),
    };
    let mut assigned = 0usize;
    for c in batch {
        let exists = if c.kind == OidObjectKind::Schema {
            Ok(oid_ddl::schema_id_from_ledger_key(&c.key)
                .is_some_and(|id| alive_schemas.contains(&id)))
        } else {
            exists_in_txn(&*txn, scope, c.kind, &c.key)
        };
        match exists {
            Ok(true) => {}
            Ok(false) => continue,
            Err(CatalogError::Backend(e)) => return Err(StorageError::Backend(e)),
            Err(_) => continue,
        }
        match oid_ddl::backfill_object_in_txn(&txn, storage.oid_allocator(), scope, c.kind, &c.key)
        {
            Ok(n) => assigned += n,
            Err(OidWriteError::Catalog(CatalogError::Backend(e))) => {
                return Err(StorageError::Backend(e))
            }
            Err(OidWriteError::Alloc(OidAllocError::Storage)) => {
                return Err(StorageError::Codec(FAILED_MESSAGE.to_string()))
            }
            Err(_) => return Ok(None),
        }
    }
    if hook(BackfillStage::BeforeCommit, batch_no) {
        drop(txn);
        return Err(interrupted());
    }
    if assigned == 0 {
        drop(txn);
        return Ok(Some(0));
    }
    crate::recovery::commit_boundary::commit(txn)?;
    if hook(BackfillStage::AfterCommit, batch_no) {
        return Err(interrupted());
    }
    Ok(Some(assigned))
}

#[cfg(test)]
mod tests;
