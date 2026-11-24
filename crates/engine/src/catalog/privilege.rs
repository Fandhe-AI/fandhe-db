//! 権限（ACL）カタログのスキーマと保存形式、および Storage 水準の読み書き（SQL-40 のポインタ、Issue #1961。
//! 設計記録: `docs/design/role-privilege-model.md` の D5・D12）。
//!
//! 役割: 後続の `GRANT`／`REVOKE`（#1965・#2234・#2235）が書き、権限検査ゲート（#1966〜#1969）が読む付与の
//! 永続化層だけを担う。本ファイルは検査をしない。`catalog.rs` の relation（表・ビュー・matview）の DROP・
//! 改名・列の DROP・改名は、同じ write txn の中で本ファイルの `*_in_txn` を呼び、名前をキーにした付与が
//! 同名の再作成へ引き継がれる fail-open を作らない。
//!
//! キー設計: [`ACL_TABLE`] の `(tenant_id, object_kind, object_key, column, grantee_id, grantor_id)`。先頭が
//! `tenant_id` なので他テナントの行は構造上引けない。`object_kind` は 1=表（ビュー・matview を含む relation）・
//! 2=列・3=スキーマ・4=シーケンス・5=関数。`object_key` は表・列では relation キー、スキーマ・シーケンス・
//! 関数では内部 ID の 10 進正規形（ID は再利用されないため、作り直しても古い付与を拾わない）。`column` は列の
//! 種別だけが識別子を持ち、他では空文字列。`grantee_id` の 0 は PUBLIC（同じテナントのロール全体）の予約 ID、
//! `grantor_id` の 0 は破損（ロール blob・メンバーシップのキーと違い、ID 0 を受理するのは `grantee_id` だけ）。
//!
//! 既知の制約: relation 単位の掃除は名前をキーにした行が全テナントに散るため、ACL 表を全件走査する（計算量は
//! ACL の総件数に比例）。逆引き索引の追加は #1965 以降の判断とする。
//!
//! 既存データの不変: [`ACL_TABLE`] は最初の書き込みまで作らない（遅延作成。読み取りの `TableDoesNotExist` は
//! 0 件と扱い、掃除も表が無ければ何もしない）。
//!
//! fail-closed: 許可集合の外のビット・`grant_options` が `privileges` の部分集合でない値・`privileges` が 0 の値・
//! 未知の版やタグ・切断・末尾の余りは固定文言の `CorruptSchema`。エラーに blob の断片・tenant_id を含めない。

use crate::storage::change_log::CaptureWriteTxn as _;
use redb::{ReadableTable, TableDefinition};

use crate::storage::read_source::ReadSource;

use super::role::validate_tenant;
use super::{validate_identifier, validate_relation_key, CatalogError, Result, Storage};

mod apply;
pub(crate) mod default_acl;
mod function;
pub(crate) mod owner;
mod owner_change;
mod schema;
pub(crate) use owner_change::NewOwnerRef;
mod sequence;
pub(crate) use apply::{
    AclChangeError, AclFunctionRef, AclItem, AclRequest, AclScope, AclWarning, GranteeSpec,
};
pub(crate) use default_acl::{put_default_acl_init_in_txn, put_default_acl_row_in_txn};
#[allow(unused_imports)] // 判定側（`sql::object_privilege`・テスト）が使う。
pub(crate) use function::{
    function_privileges_in_txn, list_acl_initialized_functions_in_txn, mark_acl_initialized_in_txn,
    remove_function_acl_in_txn,
};
pub(crate) use owner::list_owners_for_tenant_in_txn;
pub(crate) use schema::{remove_schema_acl_in_txn, schema_privileges_in_txn};
pub(crate) use sequence::{remove_sequence_acl_in_txn, sequence_privileges_in_txn};

/// ACL の専用カタログ表。キーは `(tenant_id, object_kind, object_key, column, grantee_id, grantor_id)`。
#[allow(clippy::type_complexity)] // 6 成分の複合キー（先頭 tenant_id）。型別名にすると redb の寿命推論が崩れる。
pub(crate) const ACL_TABLE: TableDefinition<(&str, u8, &str, &str, u64, u64), &[u8]> =
    TableDefinition::new("acl");

/// ACL blob の版。
pub(crate) const ACL_BLOB_VERSION: u8 = 1;

/// 1 テナントあたりの ACL 行数の上限（実装既定値）。
pub(crate) const MAX_ACL_ENTRIES_PER_TENANT: usize = 100_000;

/// PUBLIC を表す予約 `grantee_id`。
pub(crate) const PUBLIC_GRANTEE_ID: u64 = 0;

/// 件数上限超過の `ViewLimitExceeded` 文言（`54000`）。
pub(crate) const ACL_LIMIT_MESSAGE: &str = "too many privilege entries";

/// 権限ビット（PostgreSQL 17 の公開の権限種別）。
pub(crate) const PRIV_SELECT: u16 = 1 << 0;
pub(crate) const PRIV_INSERT: u16 = 1 << 1;
pub(crate) const PRIV_UPDATE: u16 = 1 << 2;
pub(crate) const PRIV_DELETE: u16 = 1 << 3;
pub(crate) const PRIV_TRUNCATE: u16 = 1 << 4;
pub(crate) const PRIV_REFERENCES: u16 = 1 << 5;
pub(crate) const PRIV_TRIGGER: u16 = 1 << 6;
pub(crate) const PRIV_MAINTAIN: u16 = 1 << 7;
pub(crate) const PRIV_USAGE: u16 = 1 << 8;
pub(crate) const PRIV_CREATE: u16 = 1 << 9;
pub(crate) const PRIV_EXECUTE: u16 = 1 << 10;

const KIND_TABLE: u8 = 1;
const KIND_COLUMN: u8 = 2;
const KIND_SCHEMA: u8 = 3;
const KIND_SEQUENCE: u8 = 4;
const KIND_FUNCTION: u8 = 5;

/// 1 バッチの件数（掃除の走査）。
const SWEEP_BATCH: usize = 256;

fn corrupt() -> CatalogError {
    CatalogError::CorruptSchema("invalid privilege catalog entry".to_string())
}

fn invalid(msg: &str) -> CatalogError {
    CatalogError::Invalid(msg.to_string())
}

/// 権限の対象。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PrivilegeObject {
    /// 表・ビュー・matview（relation キー）。
    Table(String),
    /// 表の列。
    Column { table: String, column: String },
    /// スキーマ（内部 ID）。
    Schema(u64),
    /// シーケンス（内部 ID）。
    Sequence(u64),
    /// 関数（内部 ID）。
    Function(u64),
}

impl PrivilegeObject {
    /// 種別ごとに許す権限ビットの集合。
    pub(crate) fn allowed_privileges(&self) -> u16 {
        match self {
            Self::Table(_) => {
                PRIV_SELECT
                    | PRIV_INSERT
                    | PRIV_UPDATE
                    | PRIV_DELETE
                    | PRIV_TRUNCATE
                    | PRIV_REFERENCES
                    | PRIV_TRIGGER
                    | PRIV_MAINTAIN
            }
            Self::Column { .. } => PRIV_SELECT | PRIV_INSERT | PRIV_UPDATE | PRIV_REFERENCES,
            Self::Schema(_) => PRIV_USAGE | PRIV_CREATE,
            Self::Sequence(_) => PRIV_USAGE | PRIV_SELECT | PRIV_UPDATE,
            Self::Function(_) => PRIV_EXECUTE,
        }
    }

    /// 形状の検証（キー成分へ分解する前に通す）。
    fn validate(&self) -> Result<()> {
        match self {
            Self::Table(t) => validate_relation_key(t),
            Self::Column { table, column } => {
                validate_relation_key(table)?;
                validate_identifier(column)
            }
            Self::Schema(id) | Self::Sequence(id) | Self::Function(id) => {
                if *id == 0 {
                    return Err(invalid("invalid privilege object"));
                }
                Ok(())
            }
        }
    }

    /// キー成分 `(object_kind, object_key, column)` へ分解する。
    fn to_components(&self) -> Result<(u8, String, String)> {
        self.validate()?;
        Ok(match self {
            Self::Table(t) => (KIND_TABLE, t.clone(), String::new()),
            Self::Column { table, column } => (KIND_COLUMN, table.clone(), column.clone()),
            Self::Schema(id) => (KIND_SCHEMA, id.to_string(), String::new()),
            Self::Sequence(id) => (KIND_SEQUENCE, id.to_string(), String::new()),
            Self::Function(id) => (KIND_FUNCTION, id.to_string(), String::new()),
        })
    }

    /// キー成分から復元する。未知のタグ・形状の不整合・`column` の不整合・ID の正規形でない値は破損。
    fn from_components(kind: u8, key: &str, column: &str) -> Result<Self> {
        let id_of = |key: &str| -> Result<u64> {
            let id: u64 = key.parse().map_err(|_| corrupt())?;
            if id == 0 || id.to_string() != key {
                return Err(corrupt());
            }
            Ok(id)
        };
        let object = match kind {
            KIND_TABLE => Self::Table(key.to_string()),
            KIND_COLUMN => Self::Column {
                table: key.to_string(),
                column: column.to_string(),
            },
            KIND_SCHEMA => Self::Schema(id_of(key)?),
            KIND_SEQUENCE => Self::Sequence(id_of(key)?),
            KIND_FUNCTION => Self::Function(id_of(key)?),
            _ => return Err(corrupt()),
        };
        if kind != KIND_COLUMN && !column.is_empty() {
            return Err(corrupt());
        }
        object.validate().map_err(|_| corrupt())?;
        Ok(object)
    }
}

/// ACL の 1 行（対象はキー成分で、本構造体には持たない）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AclEntry {
    /// 付与先のロール ID（0 は PUBLIC）。
    pub(crate) grantee_id: u64,
    /// 付与者のロール ID（0 は破損）。
    pub(crate) grantor_id: u64,
    pub(crate) privileges: u16,
    /// `privileges` の部分集合（GRANT OPTION）。
    pub(crate) grant_options: u16,
}

/// 権限集合の検証（0・許可集合の外・部分集合違反）。
fn validate_privileges(allowed: u16, privileges: u16, grant_options: u16) -> bool {
    privileges != 0 && privileges & !allowed == 0 && grant_options & !privileges == 0
}

/// ACL blob へ符号化する（版 1・`privileges(u16)`・`grant_options(u16)`。リトルエンディアン）。
pub(crate) fn encode_acl_blob(
    object: &PrivilegeObject,
    privileges: u16,
    grant_options: u16,
) -> Result<Vec<u8>> {
    if !validate_privileges(object.allowed_privileges(), privileges, grant_options) {
        return Err(invalid("invalid privilege set"));
    }
    let mut out = vec![ACL_BLOB_VERSION];
    out.extend_from_slice(&privileges.to_le_bytes());
    out.extend_from_slice(&grant_options.to_le_bytes());
    Ok(out)
}

/// ACL blob を復号する（`object` はキー成分から復元した対象。許可集合の判定に使う）。
pub(crate) fn decode_acl_blob(object: &PrivilegeObject, bytes: &[u8]) -> Result<(u16, u16)> {
    let [version, p0, p1, g0, g1] = *bytes else {
        return Err(corrupt());
    };
    if version != ACL_BLOB_VERSION {
        return Err(corrupt());
    }
    let privileges = u16::from_le_bytes([p0, p1]);
    let grant_options = u16::from_le_bytes([g0, g1]);
    if !validate_privileges(object.allowed_privileges(), privileges, grant_options) {
        return Err(corrupt());
    }
    Ok((privileges, grant_options))
}

type AclKey = (String, u8, String, String, u64, u64);

fn decode_row(
    key: (&str, u8, &str, &str, u64, u64),
    value: &[u8],
) -> Result<(PrivilegeObject, AclEntry)> {
    let (_, kind, object_key, column, grantee_id, grantor_id) = key;
    let object = PrivilegeObject::from_components(kind, object_key, column)?;
    if grantor_id == 0 {
        return Err(corrupt());
    }
    let (privileges, grant_options) = decode_acl_blob(&object, value)?;
    Ok((
        object,
        AclEntry {
            grantee_id,
            grantor_id,
            privileges,
            grant_options,
        },
    ))
}

/// 付与を書く（同じ `(対象, grantee, grantor)` は置き換え）。`privileges` が 0 なら行を消す。`grantor_id` 0・
/// 許可集合の外のビット・部分集合違反は拒否する。テナントあたりの上限は [`MAX_ACL_ENTRIES_PER_TENANT`]。
pub(crate) fn upsert_acl_in_txn(
    write_txn: &redb::WriteTransaction,
    tenant: &str,
    object: &PrivilegeObject,
    grantee_id: u64,
    grantor_id: u64,
    privileges: u16,
    grant_options: u16,
) -> Result<()> {
    upsert_acl_limited(
        write_txn,
        tenant,
        object,
        grantee_id,
        grantor_id,
        privileges,
        grant_options,
        MAX_ACL_ENTRIES_PER_TENANT,
    )
}

#[allow(clippy::too_many_arguments)]
fn upsert_acl_limited(
    write_txn: &redb::WriteTransaction,
    tenant: &str,
    object: &PrivilegeObject,
    grantee_id: u64,
    grantor_id: u64,
    privileges: u16,
    grant_options: u16,
    max_entries: usize,
) -> Result<()> {
    validate_tenant(tenant)?;
    let (kind, key, column) = object.to_components()?;
    if grantor_id == 0 {
        return Err(invalid("invalid privilege grantor"));
    }
    if privileges == 0 {
        if grant_options != 0 {
            return Err(invalid("invalid privilege set"));
        }
        remove_acl_in_txn(write_txn, tenant, object, grantee_id, grantor_id)?;
        return Ok(());
    }
    let blob = encode_acl_blob(object, privileges, grant_options)?;
    let k = (
        tenant,
        kind,
        key.as_str(),
        column.as_str(),
        grantee_id,
        grantor_id,
    );
    let is_new = match ReadSource::open_table(write_txn, ACL_TABLE) {
        Ok(t) => t.get(k)?.is_none(),
        Err(redb::TableError::TableDoesNotExist(_)) => true,
        Err(e) => return Err(e.into()),
    };
    if is_new && count_tenant_entries(write_txn, tenant, max_entries)? >= max_entries {
        return Err(CatalogError::ViewLimitExceeded(
            ACL_LIMIT_MESSAGE.to_string(),
        ));
    }
    let mut table = write_txn.open_table_logged(ACL_TABLE)?;
    table.insert(k, blob.as_slice())?;
    Ok(())
}

/// テナントの行数を `limit` まで数える（上限判定用。無制限に走査しない）。
fn count_tenant_entries<R: ReadSource>(src: &R, tenant: &str, limit: usize) -> Result<usize> {
    let table = match src.open_table(ACL_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(0),
        Err(e) => return Err(e.into()),
    };
    let mut n = 0usize;
    for entry in table.range((tenant, 0u8, "", "", 0u64, 0u64)..)? {
        let (k, _) = entry?;
        if k.value().0 != tenant || n >= limit {
            break;
        }
        n += 1;
    }
    Ok(n)
}

/// 付与 1 行を削除し、存在して消したら `true`。
pub(crate) fn remove_acl_in_txn(
    write_txn: &redb::WriteTransaction,
    tenant: &str,
    object: &PrivilegeObject,
    grantee_id: u64,
    grantor_id: u64,
) -> Result<bool> {
    validate_tenant(tenant)?;
    let (kind, key, column) = object.to_components()?;
    let k = (
        tenant,
        kind,
        key.as_str(),
        column.as_str(),
        grantee_id,
        grantor_id,
    );
    let exists = match ReadSource::open_table(write_txn, ACL_TABLE) {
        Ok(t) => t.get(k)?.is_some(),
        Err(redb::TableError::TableDoesNotExist(_)) => false,
        Err(e) => return Err(e.into()),
    };
    if !exists {
        return Ok(false);
    }
    let mut table = write_txn.open_table_logged(ACL_TABLE)?;
    table.remove(k)?;
    Ok(true)
}

/// 対象 1 つの付与を `(grantee_id, grantor_id)` の昇順で返す（表が無ければ空）。破損した行が 1 件でもあれば
/// `Err`（読み飛ばして「付与なし」「付与あり」のどちらにも倒さない）。他テナントの行は構造上引けない。
pub(crate) fn list_acl_for_object_in_txn<R: ReadSource>(
    src: &R,
    tenant: &str,
    object: &PrivilegeObject,
) -> Result<Vec<AclEntry>> {
    validate_tenant(tenant)?;
    let (kind, key, column) = object.to_components()?;
    let table = match src.open_table(ACL_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut out = Vec::new();
    for entry in table.range((tenant, kind, key.as_str(), column.as_str(), 0u64, 0u64)..)? {
        let (k, v) = entry?;
        let kv = k.value();
        if kv.0 != tenant || kv.1 != kind || kv.2 != key || kv.3 != column {
            break;
        }
        if out.len() >= MAX_ACL_ENTRIES_PER_TENANT {
            return Err(corrupt());
        }
        let (_, e) = decode_row(kv, v.value())?;
        out.push(e);
    }
    Ok(out)
}

/// `tenant` の ACL 行をすべて `(対象, 行)` で返す（論理ダンプの書き出し専用。RECOVER-16・Issue #3096。
/// 先頭が `tenant_id` のキー範囲だけを走査するため他テナントの行は構造上引けない）。破損行・上限超過は
/// `Err`（読み飛ばさない）。
pub(crate) fn list_acl_for_tenant_in_txn<R: ReadSource>(
    src: &R,
    tenant: &str,
) -> Result<Vec<(PrivilegeObject, AclEntry)>> {
    validate_tenant(tenant)?;
    let table = match src.open_table(ACL_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut out = Vec::new();
    for entry in table.range((tenant, 0u8, "", "", 0u64, 0u64)..)? {
        let (k, v) = entry?;
        let kv = k.value();
        if kv.0 != tenant {
            break;
        }
        if out.len() >= MAX_ACL_ENTRIES_PER_TENANT {
            return Err(corrupt());
        }
        out.push(decode_row(kv, v.value())?);
    }
    Ok(out)
}

/// 対象 `object` について、`role_ids` のいずれか（と PUBLIC）が持つ権限ビットの和を返す（種別を問わない
/// 汎用の読み取り。SCHEMA・SEQUENCE・関数の判定の共通部）。継承（メンバーシップ経由）は呼び出し元が渡す
/// ロール集合に含める。表が無い・行が無ければ 0。破損行は `Err`（fail-closed）。
pub(crate) fn object_privileges_in_txn<R: ReadSource>(
    src: &R,
    tenant: &str,
    object: &PrivilegeObject,
    role_ids: &[u64],
) -> Result<u16> {
    let entries = list_acl_for_object_in_txn(src, tenant, object)?;
    Ok(entries
        .iter()
        .filter(|e| e.grantee_id == PUBLIC_GRANTEE_ID || role_ids.contains(&e.grantee_id))
        .fold(0u16, |acc, e| acc | e.privileges))
}

/// `collect_matching` の戻り値（集めた行と、続きがありうるときの再開キー）。
type MatchBatch = (Vec<(AclKey, Vec<u8>)>, Option<AclKey>);

/// relation（表・列）に属する行で `pred(kind, object_key, column)` が真のものを、全テナントから最大 `limit`
/// 件集める（バッチ走査。ACL 表が無ければ空）。`after` が `Some` ならそのキーの直後から走査を再開し、
/// 毎回表の先頭から走り直す O(N×バッチ数) の再走査を避ける。戻り値の 2 要素目は、上限に達して続きが
/// ありうるときの再開キー（最後に集めたキー）で、`None` は走査完了を表す。
fn collect_matching<R: ReadSource>(
    src: &R,
    limit: usize,
    after: Option<&AclKey>,
    pred: &dyn Fn(u8, &str, &str) -> bool,
    interruptible: bool,
) -> Result<MatchBatch> {
    let table = match src.open_table(ACL_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok((Vec::new(), None)),
        Err(e) => return Err(e.into()),
    };
    let mut out = Vec::new();
    let iter = match after {
        Some(a) => table.range::<(&str, u8, &str, &str, u64, u64)>((
            std::ops::Bound::Excluded((a.0.as_str(), a.1, a.2.as_str(), a.3.as_str(), a.4, a.5)),
            std::ops::Bound::Unbounded,
        ))?,
        None => table.iter()?,
    };
    let mut cursor = None;
    for entry in iter {
        // Issue #3552: 無関係な行も含めて全テナントの ACL を読み進めるため、`interruptible` のときは
        // 文の期限・切断検出を確認する（commit 前の `Err`。呼び出し元は txn を破棄する）。
        if interruptible {
            crate::interrupt::check_reason_at("acl_sweep_1").map_err(CatalogError::Interrupted)?;
        }
        let (k, v) = entry?;
        let (t, kind, key, col, grantee, grantor) = k.value();
        if pred(kind, key, col) {
            out.push((
                (
                    t.to_string(),
                    kind,
                    key.to_string(),
                    col.to_string(),
                    grantee,
                    grantor,
                ),
                v.value().to_vec(),
            ));
            if out.len() >= limit {
                cursor = out.last().map(|(key, _)| key.clone());
                break;
            }
        }
    }
    Ok((out, cursor))
}

fn remove_matching(
    write_txn: &redb::WriteTransaction,
    pred: &dyn Fn(u8, &str, &str) -> bool,
    interruptible: bool,
) -> Result<()> {
    let mut cursor: Option<AclKey> = None;
    loop {
        let (batch, next) =
            collect_matching(write_txn, SWEEP_BATCH, cursor.as_ref(), pred, interruptible)?;
        if batch.is_empty() {
            return Ok(());
        }
        let mut table = write_txn.open_table_logged(ACL_TABLE)?;
        for ((t, kind, key, col, grantee, grantor), _) in &batch {
            if interruptible {
                crate::interrupt::check_reason_at("acl_sweep_2")
                    .map_err(CatalogError::Interrupted)?;
            }
            table.remove((
                t.as_str(),
                *kind,
                key.as_str(),
                col.as_str(),
                *grantee,
                *grantor,
            ))?;
        }
        match next {
            Some(c) => cursor = Some(c),
            None => return Ok(()),
        }
    }
}

fn move_matching(
    write_txn: &redb::WriteTransaction,
    pred: &dyn Fn(u8, &str, &str) -> bool,
    rewrite: &dyn Fn(&AclKey) -> AclKey,
    interruptible: bool,
) -> Result<()> {
    let mut cursor: Option<AclKey> = None;
    loop {
        let (batch, next) =
            collect_matching(write_txn, SWEEP_BATCH, cursor.as_ref(), pred, interruptible)?;
        if batch.is_empty() {
            return Ok(());
        }
        let mut table = write_txn.open_table_logged(ACL_TABLE)?;
        for (old, blob) in &batch {
            if interruptible {
                crate::interrupt::check_reason_at("acl_sweep_3")
                    .map_err(CatalogError::Interrupted)?;
            }
            let new = rewrite(old);
            table.remove((
                old.0.as_str(),
                old.1,
                old.2.as_str(),
                old.3.as_str(),
                old.4,
                old.5,
            ))?;
            table.insert(
                (
                    new.0.as_str(),
                    new.1,
                    new.2.as_str(),
                    new.3.as_str(),
                    new.4,
                    new.5,
                ),
                blob.as_slice(),
            )?;
        }
        match next {
            Some(c) => cursor = Some(c),
            None => return Ok(()),
        }
    }
}

fn is_relation_row(kind: u8) -> bool {
    kind == KIND_TABLE || kind == KIND_COLUMN
}

/// relation `relation_key` の全テナント分の表・列の付与を削除する（`DROP TABLE`・`DROP VIEW`・
/// `DROP MATERIALIZED VIEW` から同じ write txn で呼ぶ。同名の再作成へ付与を引き継がせない）。
/// ID をキーにした種別（スキーマ・シーケンス・関数）には触れない。表が無ければ何もしない。
pub(crate) fn remove_relation_acl_in_txn(
    write_txn: &redb::WriteTransaction,
    relation_key: &str,
) -> Result<()> {
    remove_relation_acl_with(write_txn, relation_key, false)
}

/// [`remove_relation_acl_in_txn`] の本体。`interruptible` が真なら走査・適用で中断を確認する
/// （改名の掃除用。`DROP` 系は偽で従来どおり中断しない）。
fn remove_relation_acl_with(
    write_txn: &redb::WriteTransaction,
    relation_key: &str,
    interruptible: bool,
) -> Result<()> {
    remove_matching(
        write_txn,
        &|kind, key, _| is_relation_row(kind) && key == relation_key,
        interruptible,
    )
}

/// relation の改名に追随して全テナント分の表・列の付与を新しいキーへ移す。改名先に残っていた孤児の行は先に
/// 消す。
pub(crate) fn rename_relation_acl_in_txn(
    write_txn: &redb::WriteTransaction,
    old_key: &str,
    new_key: &str,
) -> Result<()> {
    if old_key == new_key {
        return Ok(());
    }
    // 改名は走査・移送とも文の期限・切断検出を確認する（Issue #3552。中断なら Tx ごと破棄）。
    remove_relation_acl_with(write_txn, new_key, true)?;
    move_matching(
        write_txn,
        &|kind, key, _| is_relation_row(kind) && key == old_key,
        &|old| {
            (
                old.0.clone(),
                old.1,
                new_key.to_string(),
                old.3.clone(),
                old.4,
                old.5,
            )
        },
        true,
    )
}

/// 列 `column` の全テナント分の付与を削除する（`ALTER TABLE DROP COLUMN` から同じ write txn で呼ぶ）。
pub(crate) fn remove_column_acl_in_txn(
    write_txn: &redb::WriteTransaction,
    relation_key: &str,
    column: &str,
) -> Result<()> {
    remove_column_acl_with(write_txn, relation_key, column, false)
}

/// [`remove_column_acl_in_txn`] の本体（`interruptible` の意味は [`remove_relation_acl_with`] と同じ）。
fn remove_column_acl_with(
    write_txn: &redb::WriteTransaction,
    relation_key: &str,
    column: &str,
    interruptible: bool,
) -> Result<()> {
    remove_matching(
        write_txn,
        &|kind, key, col| kind == KIND_COLUMN && key == relation_key && col == column,
        interruptible,
    )
}

/// 列の改名に追随して全テナント分の付与を新しい列名へ移す。改名先の列名に残っていた孤児の行は先に消す。
pub(crate) fn rename_column_acl_in_txn(
    write_txn: &redb::WriteTransaction,
    relation_key: &str,
    old_column: &str,
    new_column: &str,
) -> Result<()> {
    if old_column == new_column {
        return Ok(());
    }
    // 改名は走査・移送とも文の期限・切断検出を確認する（Issue #3552）。
    remove_column_acl_with(write_txn, relation_key, new_column, true)?;
    move_matching(
        write_txn,
        &|kind, key, col| kind == KIND_COLUMN && key == relation_key && col == old_column,
        &|old| {
            (
                old.0.clone(),
                old.1,
                old.2.clone(),
                new_column.to_string(),
                old.4,
                old.5,
            )
        },
        true,
    )
}

impl Storage {
    /// `tenant` の対象 `object` の付与を返す（読み取り専用。破損は `Err`）。
    pub(crate) fn list_acl_for_object(
        &self,
        tenant: &str,
        object: &PrivilegeObject,
    ) -> Result<Vec<AclEntry>> {
        use redb::ReadableDatabase;
        let rt = self.db().begin_read()?;
        list_acl_for_object_in_txn(&rt, tenant, object)
    }
}

/// relation 1 件の実効権限。表単位のビットと、列単位のビット（列名順）を同じスナップショットで集めたもの。
/// 所有者の暗黙権限は `table_bits = u16::MAX` で表す（列の行は数えない）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct RelationGrants {
    /// 表単位の付与（INHERIT 閉包・PUBLIC の和。所有者は `u16::MAX`）。
    pub(crate) table_bits: u16,
    /// 列単位の付与（列名の昇順。ビットが 0 の列は含めない）。
    pub(crate) column_bits: Vec<(String, u16)>,
}

/// relation の列の形（列単位の権限判定の入力。`sql::privilege_gate` が使う）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RelationShape {
    /// 実表の生存列名（宣言順）。ビュー・matview は空。
    pub(crate) columns: Vec<String>,
    /// 従来方式の表の疑似列 `id`（利用者が与える行キー）を持つか。列単位の付与は作れないため、
    /// 参照は表単位の権限でしか満たせない。
    pub(crate) pseudo_id: bool,
    /// 実行時の `SELECT *` 等の全列展開が疑似列 `id` を追加するか（従来方式の表。同名の実列があって
    /// 名前の解決が実列に遮蔽される場合も真）。全列の要求（`ColumnDemand::All`）が表単位の権限を要する
    /// 根拠で、`pseudo_id`（名前 `id` の解決先）とは独立に保持する。
    pub(crate) pseudo_column: bool,
    /// ビュー・matview か（列単位の付与を持てない。参照は relation 自身の表単位の権限で判定する）。
    pub(crate) view_like: bool,
}

/// `key` の [`RelationShape`] を `src` のスナップショットで引く（列単位の判定が要るときだけ呼ぶ）。
/// 引けない・復号できない場合は `Err`（fail-closed。素通しにしない）。
pub(crate) fn relation_shape_in_txn<R: ReadSource>(src: &R, key: &str) -> Result<RelationShape> {
    match relation_identity_in_txn(src, key)? {
        RelationIdentity::View(_) | RelationIdentity::MaterializedView(_) => Ok(RelationShape {
            columns: Vec::new(),
            pseudo_id: false,
            pseudo_column: false,
            view_like: true,
        }),
        RelationIdentity::Table => {
            let schema = super::get_table_schema_in_txn(src, key)?;
            let columns: Vec<String> = schema.columns.iter().map(|c| c.name.clone()).collect();
            let pseudo_column = schema.has_pseudo_id();
            let pseudo_id = pseudo_column && !columns.iter().any(|c| c == "id");
            Ok(RelationShape {
                columns,
                pseudo_id,
                pseudo_column,
                view_like: false,
            })
        }
        RelationIdentity::Missing => Err(CatalogError::TableNotFound(key.to_string())),
    }
}

/// `key` の列単位の ACL のうち、`roles`（INHERIT 閉包）か PUBLIC への付与を列ごとに和にして返す。
/// relation あたり 1 回の範囲走査で、列数に比例する個別照会はしない。破損行・件数超過は `Err`。
fn column_grants_in_txn<R: ReadSource>(
    src: &R,
    tenant: &str,
    key: &str,
    roles: &[u64],
) -> Result<Vec<(String, u16)>> {
    let table = match src.open_table(ACL_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut out: Vec<(String, u16)> = Vec::new();
    let mut seen = 0usize;
    for entry in table.range((tenant, KIND_COLUMN, key, "", 0u64, 0u64)..)? {
        let (k, v) = entry?;
        let kv = k.value();
        if kv.0 != tenant || kv.1 != KIND_COLUMN || kv.2 != key {
            break;
        }
        seen += 1;
        if seen > MAX_ACL_ENTRIES_PER_TENANT {
            return Err(corrupt());
        }
        let (_, e) = decode_row(kv, v.value())?;
        if e.grantee_id != PUBLIC_GRANTEE_ID && !roles.contains(&e.grantee_id) {
            continue;
        }
        match out.last_mut() {
            Some((c, bits)) if c == kv.3 => *bits |= e.privileges,
            _ => out.push((kv.3.to_string(), e.privileges)),
        }
    }
    Ok(out)
}

/// 読み取り系の権限検査（#1967。`sql::privilege_gate::read` から呼ばれる）の ACL 照会。`keys` の各 relation
/// （表・ビュー・matview のキー）について、存在しなければ `None`、存在すれば `tenant` の ACL のうち付与先が
/// `role_id` の INHERIT 閉包のロールか PUBLIC の行の権限を [`RelationGrants`]（表単位のビットと列単位の
/// ビット）で返す（列単位の判定は Issue #2083。ADR `docs/design/column-level-privilege.md`）。
/// 1 つの read txn・同じ閉包・同じ PUBLIC 規則で全件を引く。形が不正なキーは relation として存在しない扱い
/// （`None`。誤分類された識別子を拒否側へも利用者エラーへも倒さない）。ACL 行の破損・件数超過は `Err`
/// （素通しにしない）。
pub(crate) fn relation_grants_in_txn<R: ReadSource>(
    src: &R,
    tenant: &str,
    keys: &[String],
    role_id: u64,
) -> Result<Vec<Option<RelationGrants>>> {
    validate_tenant(tenant)?;
    // 同じスナップショットで INHERIT が真の辺だけの閉包を求め、到達するロール（自身を含む）への付与と
    // 所有者の暗黙権限を合算する（INHERIT FALSE の辺・他テナントのロールには波及しない）。PUBLIC の予約
    // ID 0 は主体になれないため閉包を求めず、PUBLIC の付与だけを数える。
    let roles: Vec<u64> = if role_id == PUBLIC_GRANTEE_ID {
        Vec::new()
    } else {
        super::role::graph::effective_roles_in_txn(
            src,
            tenant,
            role_id,
            super::role::graph::Mode::Inherit,
        )?
        .into_iter()
        .map(|(id, _)| id)
        .collect()
    };
    let mut out = Vec::with_capacity(keys.len());
    for key in keys {
        if validate_relation_key(key).is_err() || !relation_exists_in_txn(src, key)? {
            out.push(None);
            continue;
        }
        let entries =
            list_acl_for_object_in_txn(src, tenant, &PrivilegeObject::Table(key.clone()))?;
        let bits = entries
            .iter()
            .filter(|e| e.grantee_id == PUBLIC_GRANTEE_ID || roles.contains(&e.grantee_id))
            .fold(0u16, |acc, e| acc | e.privileges);
        // 所有者は自身の relation の全権限を暗黙に持つ（`OWNER TO` は自己付与行を作らない・消す）。
        // 閉包内のいずれかのロールが所有者なら、同じ読み取りスナップショットで確認して加算する。
        let owner_id = owner::owner_of_in_txn(src, tenant, &PrivilegeObject::Table(key.clone()))?;
        let owned = owner_id.is_some_and(|o| roles.contains(&o));
        let table_bits = if owned { bits | u16::MAX } else { bits };
        // 表単位の付与が全権限なら列の行を引く必要がない（高速経路。所有者の判定を変えない）。
        let column_bits = if table_bits == u16::MAX {
            Vec::new()
        } else {
            column_grants_in_txn(src, tenant, key, &roles)?
        };
        out.push(Some(RelationGrants {
            table_bits,
            column_bits,
        }));
    }
    Ok(out)
}

/// relation の同一性（名前ではなく定義の中身。portal の失効判定用。Issue #1967）。ビュー・matview は
/// 定義のバイト列そのものを持つため、DROP のあとに同名で別本文を作り直すと必ず別の値になる。
/// 表は種別だけを持つ（表の行は名前で引かれ、展開済みの本文を持たない）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RelationIdentity {
    /// 表・ビュー・matview のいずれとしても登録されていない。
    Missing,
    /// 実表。
    Table,
    /// ビュー（定義のバイト列）。
    View(Vec<u8>),
    /// matview（定義のバイト列）。
    MaterializedView(Vec<u8>),
}

impl RelationIdentity {
    /// 保持している定義のバイト数（表・不在は 0）。
    pub(crate) fn retained_bytes(&self) -> usize {
        match self {
            Self::Missing | Self::Table => 0,
            Self::View(b) | Self::MaterializedView(b) => b.len(),
        }
    }
}

/// `key` の [`RelationIdentity`] を `src` のスナップショットで引く。形が不正なキーは `Missing`。
pub(crate) fn relation_identity_in_txn<R: ReadSource>(
    src: &R,
    key: &str,
) -> Result<RelationIdentity> {
    relation_identity_within_limit_in_txn(src, key, usize::MAX)
}

/// [`relation_identity_in_txn`] の定義バイト数の上限つき版。ビュー・matview の定義が `limit` を超えるときは、
/// redb の値を借用している間に長さを検査して `Err`（fail-closed）を返し、複製しない
/// （閉包・指紋の残り予算を超える定義を確保してから捨てないため）。
fn relation_identity_within_limit_in_txn<R: ReadSource>(
    src: &R,
    key: &str,
    limit: usize,
) -> Result<RelationIdentity> {
    if validate_relation_key(key).is_err() {
        return Ok(RelationIdentity::Missing);
    }
    let too_large = || {
        CatalogError::ViewLimitExceeded("referenced relation definitions are too large".to_string())
    };
    match src.open_table(super::VIEWS_TABLE) {
        Ok(t) => {
            if let Some(v) = t.get(key)? {
                let bytes = v.value();
                if bytes.len() > limit {
                    return Err(too_large());
                }
                return Ok(RelationIdentity::View(bytes.to_vec()));
            }
        }
        Err(redb::TableError::TableDoesNotExist(_)) => {}
        Err(e) => return Err(e.into()),
    }
    match src.open_table(super::materialized::MATERIALIZED_VIEWS_TABLE) {
        Ok(t) => {
            if let Some(v) = t.get(key)? {
                let bytes = v.value();
                if bytes.len() > limit {
                    return Err(too_large());
                }
                return Ok(RelationIdentity::MaterializedView(bytes.to_vec()));
            }
        }
        Err(redb::TableError::TableDoesNotExist(_)) => {}
        Err(e) => return Err(e.into()),
    }
    match src.open_table(super::CATALOG_TABLE) {
        Ok(t) => {
            if t.get(key)?.is_some() {
                return Ok(RelationIdentity::Table);
            }
        }
        Err(redb::TableError::TableDoesNotExist(_)) => {}
        Err(e) => return Err(e.into()),
    }
    Ok(RelationIdentity::Missing)
}

/// 同一性を取る relation の上限（ビューの入れ子を辿る探索の打ち切り。untrusted 入力で無制限に広げない）。
pub(crate) const MAX_IDENTITY_RELATIONS: usize = 1024;

/// 1 文の同一性として保持する定義バイト列の合計上限（ビュー・matview の定義。生成中に打ち切る）。portal ごとに
/// 保持されるため、接続単位の保持量上限（wire-server の `MAX_BOUND_PARAM_BYTES_PER_SESSION`）より十分小さくする。
pub(crate) const MAX_IDENTITY_BYTES: usize = 256 * 1024;

/// `roots` と、そこから到達するビューの定義（入れ子の展開先。`base_relation` と本文が参照する名前）を
/// 推移的に辿り、全 relation の [`RelationIdentity`] を同じスナップショットで返す。外側のビューの定義が
/// 不変でも、展開先の入れ子のビューが置換されれば検知できる（Bind 時に展開済みの本文が古くなる）。
/// 上限超過は `Err`（fail-closed）。
pub(crate) fn relation_identity_closure_in_txn<R: ReadSource>(
    src: &R,
    roots: &[String],
) -> Result<Vec<(String, RelationIdentity)>> {
    let mut out: Vec<(String, RelationIdentity)> = Vec::new();
    let mut total_bytes = 0usize;
    let mut queue: Vec<String> = roots.to_vec();
    let mut cursor = 0usize;
    while let Some(name) = queue.get(cursor).cloned() {
        cursor += 1;
        if out.iter().any(|(n, _)| *n == name) {
            continue;
        }
        if out.len() >= MAX_IDENTITY_RELATIONS {
            return Err(CatalogError::ViewLimitExceeded(
                "too many relations referenced".to_string(),
            ));
        }
        let identity = relation_identity_within_limit_in_txn(
            src,
            &name,
            MAX_IDENTITY_BYTES.saturating_sub(total_bytes),
        )?;
        // 定義のバイト列は生成中に合計を数え、上限を超えたら保持せず拒否する（fail-closed）。
        total_bytes = total_bytes.saturating_add(identity.retained_bytes());
        if total_bytes > MAX_IDENTITY_BYTES {
            return Err(CatalogError::ViewLimitExceeded(
                "referenced relation definitions are too large".to_string(),
            ));
        }
        if let RelationIdentity::View(bytes) = &identity {
            let def = super::decode_view_def(bytes)?;
            queue.push(def.base_relation.clone());
            // 保存済みの本文は展開側と同じ字句解析（bool リテラルのマーカー・引用された内部キーを受理）で読む。
            // 読めない本文は展開側でも検証に失敗する破損として、辿りきれない入れ子を見逃さず拒否する。
            let tokens = crate::sql::lexer::tokenize_stored_view_body(&def.body_sql)
                .map_err(|_| CatalogError::CorruptSchema("invalid stored view body".to_string()))?;
            queue.extend(crate::sql::search_path::resolved_relation_ref_names(
                &tokens,
            ));
        }
        out.push((name, identity));
    }
    Ok(out)
}

/// 持ち越しカーソルの定義の再検査が比べる指紋の 1 relation ぶん。
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) struct RelationFingerprintEntry {
    /// relation のキー。
    pub(crate) name: String,
    /// 同一性。matview の定義は `populated` を落とした形に正規化する（`REFRESH ... WITH NO DATA` は
    /// 行の内容の変化であり定義の変化ではないため、指紋を変えない）。
    pub(crate) identity: RelationIdentity,
    /// 実表の定義（`CATALOG_TABLE` の格納バイト列）。実表以外は空。同じ版のままの定義差も検知する。
    pub(crate) table_definition: Vec<u8>,
    /// 定義の版（導入前は 0）。
    pub(crate) revision: u64,
}

/// matview の定義バイト列から共有フラグ `populated` を落とす（`REFRESH` で変わる行の状態を指紋へ入れない）。
/// 読めない定義は破損として `Err`（fail-closed）。
fn normalize_materialized_definition(name: &str, bytes: &[u8]) -> Result<Vec<u8>> {
    let mut def = super::materialized::decode_materialized_view_def(name, bytes)?;
    def.populated = false;
    super::materialized::encode_materialized_view_def(&def)
}

/// `key` の実表定義（`CATALOG_TABLE` の格納バイト列）。実表でなければ `None`。
/// 値が `limit` バイトを超えるときは、redb の値を借用している間に長さを検査して `Err` を返し、複製しない
/// （カタログ値は最大 2 MiB。残り予算を超える定義を照合のたびに確保しないため）。
pub(super) fn table_definition_bytes_in_txn<R: ReadSource>(
    src: &R,
    key: &str,
    limit: usize,
) -> Result<Option<Vec<u8>>> {
    let table = match src.open_table(super::CATALOG_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let found = match table.get(key)? {
        Some(v) => {
            let bytes = v.value();
            if bytes.len() > limit {
                return Err(CatalogError::ViewLimitExceeded(
                    "referenced relation definitions are too large".to_string(),
                ));
            }
            Some(bytes.to_vec())
        }
        None => None,
    };
    Ok(found)
}

/// 持ち越しカーソルの定義の再検査（#3340。設計記録 `docs/design/sql-cursor-with-hold.md` の D4・Issue #3581）が
/// 宣言時と照合時に取り比べる指紋。[`relation_identity_closure_in_txn`] の同一性に、relation ごとの
/// 「定義の版」（[`super::relation_revision`]）と実表の定義バイト列を添える。版は定義を書き換える DDL で
/// だけ進むので、定義を置き換えて元へ戻した場合も食い違う。導入前の relation は版 0。matview の `populated`
/// は落として比べる（既存 portal の同一性判定 [`relation_identity_in_txn`] は変えない）。
/// 版・実表定義・matview 定義のバイト数も [`MAX_IDENTITY_BYTES`] の課金に含め、超過・読み取りの失敗は
/// `Err`（fail-closed）で返す。結線先の `WITH HOLD` の held 登録簿は #3340 で実装する（本関数はその前提の部品）。
#[allow(dead_code)]
pub(crate) fn relation_definition_fingerprint_in_txn<R: ReadSource>(
    src: &R,
    roots: &[String],
) -> Result<Vec<RelationFingerprintEntry>> {
    let identities = relation_identity_closure_in_txn(src, roots)?;
    // 閉包が保持したビュー・matview の定義ぶんを先に課金し、実表定義・版と同じ予算を共有する。
    let mut total_bytes = identities
        .iter()
        .fold(0usize, |acc, (_, i)| acc.saturating_add(i.retained_bytes()));
    // 版の表は 1 回だけ開き、全 relation で使い回す。
    let revision_table = super::relation_revision::open_revision_table(src)?;
    let mut out = Vec::with_capacity(identities.len());
    for (name, identity) in identities {
        let before = identity.retained_bytes();
        let identity = match identity {
            RelationIdentity::MaterializedView(b) => {
                RelationIdentity::MaterializedView(normalize_materialized_definition(&name, &b)?)
            }
            other => other,
        };
        // 正規化で定義が伸びた場合の差分だけ追加で課金する（元のぶんは閉包ぶんとして課金済み）。
        total_bytes = total_bytes.saturating_add(identity.retained_bytes().saturating_sub(before));
        let table_definition = match identity {
            RelationIdentity::Table => {
                // 残り予算（同一性・版の課金を引いた後）を超える定義は、複製する前に拒否する。
                let remaining = MAX_IDENTITY_BYTES
                    .saturating_sub(total_bytes)
                    .saturating_sub(super::relation_revision::RELATION_REVISION_RETAINED_BYTES);
                table_definition_bytes_in_txn(src, &name, remaining)?.ok_or_else(|| {
                    CatalogError::CorruptSchema("table vanished within snapshot".to_string())
                })?
            }
            _ => Vec::new(),
        };
        total_bytes = total_bytes
            .saturating_add(table_definition.len())
            .saturating_add(super::relation_revision::RELATION_REVISION_RETAINED_BYTES);
        if total_bytes > MAX_IDENTITY_BYTES {
            return Err(CatalogError::ViewLimitExceeded(
                "referenced relation definitions are too large".to_string(),
            ));
        }
        let revision =
            super::relation_revision::revision_from_table(revision_table.as_ref(), &name)?;
        out.push(RelationFingerprintEntry {
            name,
            identity,
            table_definition,
            revision,
        });
    }
    Ok(out)
}

impl Storage {
    /// [`relation_identity_closure_in_txn`] を新しい読み取り Tx で呼ぶ。
    pub(crate) fn relation_identities(
        &self,
        roots: &[String],
    ) -> Result<Vec<(String, RelationIdentity)>> {
        use redb::ReadableDatabase;
        let rt = self.db().begin_read()?;
        relation_identity_closure_in_txn(&rt, roots)
    }
}

/// `key` が表・ビュー・matview のいずれかとして登録済みか（索引・SEQUENCE は relation ではない）。
fn relation_exists_in_txn<R: ReadSource>(src: &R, key: &str) -> Result<bool> {
    for def in [
        super::CATALOG_TABLE,
        super::VIEWS_TABLE,
        super::materialized::MATERIALIZED_VIEWS_TABLE,
    ] {
        match src.open_table(def) {
            Ok(t) => {
                if t.get(key)?.is_some() {
                    return Ok(true);
                }
            }
            Err(redb::TableError::TableDoesNotExist(_)) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(false)
}

impl Storage {
    /// [`relation_grants_in_txn`] を新しい読み取り Tx で呼ぶ。
    #[cfg(test)]
    pub(crate) fn relation_grants(
        &self,
        tenant: &str,
        keys: &[String],
        role_id: u64,
    ) -> Result<Vec<Option<RelationGrants>>> {
        use redb::ReadableDatabase;
        let rt = self.db().begin_read()?;
        relation_grants_in_txn(&rt, tenant, keys, role_id)
    }
}

/// `tenant` の ACL に、ロール `role_id` が付与先（`grantee_id`）または付与者（`grantor_id`）として載る行が
/// あるか（`DROP ROLE` の依存検査。Issue #1962・`sql::role_ddl` から `catalog::role` 経由で呼ばれる）。
/// PUBLIC の予約 ID 0 は対象外。テナントの範囲だけを走査するため他テナントの行は構造上引けない。件数が
/// [`MAX_ACL_ENTRIES_PER_TENANT`] を超える・行が破損している場合は読み飛ばさず `Err`（fail-closed）。
pub(crate) fn acl_references_role_in_txn<R: ReadSource>(
    src: &R,
    tenant: &str,
    role_id: u64,
) -> Result<bool> {
    validate_tenant(tenant)?;
    if role_id == PUBLIC_GRANTEE_ID {
        return Ok(false);
    }
    let table = match src.open_table(ACL_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    let mut seen = 0usize;
    for entry in table.range((tenant, 0u8, "", "", 0u64, 0u64)..)? {
        let (k, v) = entry?;
        let key = k.value();
        if key.0 != tenant {
            break;
        }
        seen += 1;
        if seen > MAX_ACL_ENTRIES_PER_TENANT {
            return Err(corrupt());
        }
        // 破損行は参照の有無に関わらず Err にする（decode_row が構造を検証する）。
        decode_row(key, v.value())?;
        if key.4 == role_id || key.5 == role_id {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests;
