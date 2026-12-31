//! 復元・昇格の後に OID の払い出しを止める印と、再開のための下限（設計記録:
//! `docs/design/system-catalog-tenant-boundary.md` D4 の U3、Issue #4382。親 #3344 の I1）。
//!
//! 復元・昇格をした DB は、復元点より後に復元元が払い出した OID を知らない。そのまま払い出すと同じ値を
//! 別オブジェクトへ再利用する（R4）。このため復元・昇格の保守 commit が印を付け、管理経路
//! （[`Storage::set_oid_floor`]）が復元元の最終の上限以上の下限を与えるまで払い出しを拒否する。
//!
//! 保存: DB 全体で 1 行（テナント情報を含まない）。値は版 1・停止中フラグ・下限（u32 LE）の 6 バイト。
//! 表が無ければ「停止していない・下限は範囲の先頭」。変更ログの対象外で、増分・PITR・レプリカの適用は
//! 印を消さない。不正な行は `Corrupt` として払い出しも管理経路も拒否する（fail-closed）。
//!
//! 下限の値だけは別表 `oid_floor_carried`（変更ログの対象）で運ぶ。変更ログの有効化の直後に、状態の下限が
//! 運ぶ値を上回っていれば公開する（単調・冪等）。昇格・復元の印を付ける保守 commit が運ばれた値を
//! 下限へ取り込む。停止の印は運ばず、再開は引き続き管理経路が行う（Issue #4460）。
//!
//! 管理経路は運用者専用で、`EngineCore`・SQL・NoSQL からは届かない。

use redb::{ReadableDatabase as _, ReadableTable as _, TableDefinition, TableHandle as _};

use crate::storage::writer_use::{InternalUse, WriterUse};
use crate::storage::StorageError;

use super::oid_alloc::{decode_row, OID_LEDGER_SCOPE_NAME, OID_LEDGER_SCOPE_TABLE};
use super::oid_ledger::{TENANT_OID_MAX, TENANT_OID_MIN};

/// 印と下限の表の名前。
pub(crate) const OID_FLOOR_STATE_NAME: &str = "oid_floor_state";

const TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new(OID_FLOOR_STATE_NAME);
const KEY: &str = "state";
const VERSION: u8 = 1;
const ROW_LEN: usize = 1 + 1 + 4;
const RANGE_END: u32 = TENANT_OID_MAX + 1;

/// 変更ログで運ぶ下限の表の名前。
pub(crate) const OID_FLOOR_CARRIED_NAME: &str = "oid_floor_carried";
const CARRIED_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new(OID_FLOOR_CARRIED_NAME);
const CARRIED_KEY: &str = "floor";
const CARRIED_LEN: usize = 1 + 4;

/// 払い出しを止めているときの固定文言。スコープ・値・他テナントの情報を含めない。
pub(crate) const OID_ALLOC_SUSPENDED: &str =
    "object identifier allocation is suspended until an administrator sets a new floor";

/// 印と下限。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FloorState {
    /// 復元・昇格の後で、下限がまだ与えられていない。
    pub(crate) suspended: bool,
    /// 全スコープの払い出しの開始位置の下限。
    pub(crate) floor: u32,
}

impl Default for FloorState {
    fn default() -> Self {
        Self {
            suspended: false,
            floor: TENANT_OID_MIN,
        }
    }
}

fn corrupt() -> StorageError {
    StorageError::Codec("invalid oid floor state".to_string())
}

fn encode(st: FloorState) -> [u8; ROW_LEN] {
    let mut out = [0u8; ROW_LEN];
    out[0] = VERSION;
    out[1] = u8::from(st.suspended);
    out[2..].copy_from_slice(&st.floor.to_le_bytes());
    out
}

/// 版・長さ・フラグ・範囲を検証する。
fn decode(bytes: &[u8]) -> Result<FloorState, StorageError> {
    if bytes.len() != ROW_LEN || bytes.first() != Some(&VERSION) {
        return Err(corrupt());
    }
    let suspended = match bytes.get(1) {
        Some(0) => false,
        Some(1) => true,
        _ => return Err(corrupt()),
    };
    let raw: [u8; 4] = bytes
        .get(2..)
        .and_then(|b| b.try_into().ok())
        .ok_or_else(corrupt)?;
    let floor = u32::from_le_bytes(raw);
    if !(TENANT_OID_MIN..=RANGE_END).contains(&floor) {
        return Err(corrupt());
    }
    Ok(FloorState { suspended, floor })
}

/// 新しい読み取りトランザクションで状態を読む（表が無ければ既定）。
pub(crate) fn read_state(db: &redb::Database) -> Result<FloorState, StorageError> {
    read_state_in_read(&db.begin_read()?)
}

/// 与えられた読み取りトランザクションから状態を読む（表が無ければ既定）。他の表と同じスナップショットで
/// 読むときに使う。
pub(crate) fn read_state_in_read(read: &redb::ReadTransaction) -> Result<FloorState, StorageError> {
    match read.open_table(TABLE) {
        Ok(t) => match t.get(KEY)? {
            Some(v) => decode(v.value()),
            None => Err(corrupt()),
        },
        Err(redb::TableError::TableDoesNotExist(_)) => Ok(FloorState::default()),
        Err(e) => Err(e.into()),
    }
}

fn table_exists(txn: &redb::WriteTransaction, name: &str) -> Result<bool, StorageError> {
    Ok(txn.list_tables()?.any(|h| h.name() == name))
}

/// 書き込み txn の中で状態を読む（表が無ければ既定）。
pub(crate) fn read_state_in_txn(txn: &redb::WriteTransaction) -> Result<FloorState, StorageError> {
    if !table_exists(txn, OID_FLOOR_STATE_NAME)? {
        return Ok(FloorState::default());
    }
    // 許可（clippy::disallowed_methods）: 変更ログの捕捉・表世代の対象外の表で、存在を確かめてから開く。
    #[allow(clippy::disallowed_methods)]
    let t = txn.open_table(TABLE)?;
    let st = match t.get(KEY)? {
        Some(v) => decode(v.value())?,
        None => return Err(corrupt()),
    };
    Ok(st)
}

/// 状態を書く。保守 commit だけが呼ぶ（変更ログの対象外）。
pub(crate) fn write_state_in_txn(
    txn: &redb::WriteTransaction,
    st: FloorState,
) -> Result<(), StorageError> {
    // 許可（clippy::disallowed_methods）: 本表は印と下限の専用で、変更ログの捕捉・表世代の対象外。
    #[allow(clippy::disallowed_methods)]
    let mut t = txn.open_table(TABLE)?;
    t.insert(KEY, encode(st).as_slice())?;
    Ok(())
}

fn encode_carried(floor: u32) -> [u8; CARRIED_LEN] {
    let mut out = [0u8; CARRIED_LEN];
    out[0] = VERSION;
    out[1..].copy_from_slice(&floor.to_le_bytes());
    out
}

/// 版・長さ・範囲を検証する。
fn decode_carried(bytes: &[u8]) -> Result<u32, StorageError> {
    if bytes.len() != CARRIED_LEN || bytes.first() != Some(&VERSION) {
        return Err(corrupt());
    }
    let raw: [u8; 4] = bytes
        .get(1..)
        .and_then(|b| b.try_into().ok())
        .ok_or_else(corrupt)?;
    let floor = u32::from_le_bytes(raw);
    if !(TENANT_OID_MIN..=RANGE_END).contains(&floor) {
        return Err(corrupt());
    }
    Ok(floor)
}

/// 変更ログで運ばれた下限を読む（表が無ければ範囲の先頭。表があって行が無いのは壊れた状態）。壊れていれば `Err`。
pub(crate) fn read_carried_in_read(read: &redb::ReadTransaction) -> Result<u32, StorageError> {
    match read.open_table(CARRIED_TABLE) {
        Ok(t) => match t.get(CARRIED_KEY)? {
            Some(v) => decode_carried(v.value()),
            // 表があって行が無いのは壊れた状態（fail-closed）。
            None => Err(corrupt()),
        },
        Err(redb::TableError::TableDoesNotExist(_)) => Ok(TENANT_OID_MIN),
        Err(e) => Err(e.into()),
    }
}

/// 書き込み txn の中で運ばれた下限を読む（表が無ければ範囲の先頭。表があって行が無いのは壊れた状態）。
pub(crate) fn read_carried_in_txn(txn: &redb::WriteTransaction) -> Result<u32, StorageError> {
    if !table_exists(txn, OID_FLOOR_CARRIED_NAME)? {
        return Ok(TENANT_OID_MIN);
    }
    // 許可（clippy::disallowed_methods）: 読むだけで、存在を確かめてから開く。
    #[allow(clippy::disallowed_methods)]
    let t = txn.open_table(CARRIED_TABLE)?;
    let floor = match t.get(CARRIED_KEY)? {
        Some(v) => decode_carried(v.value())?,
        // 表があって行が無いのは壊れた状態（fail-closed）。
        None => return Err(corrupt()),
    };
    Ok(floor)
}

/// 状態の下限が運ばれた値を上回るとき、記録される commit で運ぶ値を引き上げる（単調・冪等）。
/// 変更ログの有効化の直後に呼ぶ。上回らなければ何も書かない。壊れた行は `Err`（fail-closed）。
pub(crate) fn publish_floor(storage: &crate::storage::Storage) -> Result<(), StorageError> {
    use crate::storage::change_log::CaptureWriteTxn as _;
    {
        let read = storage.db().begin_read()?;
        if read_state_in_read(&read)?.floor <= read_carried_in_read(&read)? {
            return Ok(());
        }
    }
    let txn = storage.begin_write_txn_for(WriterUse::Internal(InternalUse::FileAdmin))?;
    let local = read_state_in_txn(&txn)?.floor;
    if local <= read_carried_in_txn(&txn)? {
        txn.abort()?;
        return Ok(());
    }
    {
        let mut t = txn.open_table_logged(CARRIED_TABLE)?;
        t.insert(CARRIED_KEY, encode_carried(local).as_slice())?;
    }
    crate::recovery::commit_boundary::commit_cleanup(storage, txn)
}

/// 復元・昇格の保守 commit の中で印を付ける。下限は既存値と運ばれた値の大きい方にする。
/// 既存の行が壊れていれば拒否する。
pub(crate) fn mark_suspended_in_txn(txn: &redb::WriteTransaction) -> Result<(), StorageError> {
    let cur = read_state_in_txn(txn)?;
    let carried = read_carried_in_txn(txn)?;
    write_state_in_txn(
        txn,
        FloorState {
            suspended: true,
            floor: cur.floor.max(carried),
        },
    )
}

/// 全スコープの先取りの上限の最大値を書き込み txn から求める（無ければ範囲の先頭）。
pub(crate) fn max_ceiling_in_txn(txn: &redb::WriteTransaction) -> Result<u32, StorageError> {
    if !table_exists(txn, OID_LEDGER_SCOPE_NAME)? {
        return Ok(TENANT_OID_MIN);
    }
    // 許可（clippy::disallowed_methods）: 読むだけで、存在を確かめてから開く。
    #[allow(clippy::disallowed_methods)]
    let t = txn.open_table(OID_LEDGER_SCOPE_TABLE)?;
    max_ceiling(t.iter()?)
}

/// 読み取りトランザクションから全スコープの上限の最大値を求める。
pub(crate) fn max_ceiling_in_read(read: &redb::ReadTransaction) -> Result<u32, StorageError> {
    match read.open_table(OID_LEDGER_SCOPE_TABLE) {
        Ok(t) => max_ceiling(t.iter()?),
        Err(redb::TableError::TableDoesNotExist(_)) => Ok(TENANT_OID_MIN),
        Err(e) => Err(e.into()),
    }
}

fn max_ceiling(iter: redb::Range<'_, &str, &[u8]>) -> Result<u32, StorageError> {
    let mut max = TENANT_OID_MIN;
    for entry in iter {
        let (_, v) = entry?;
        let (_, ceiling) = decode_row(v.value()).map_err(|_| corrupt())?;
        max = max.max(ceiling);
    }
    Ok(max)
}

/// 管理経路が見る状態。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OidFloorStatus {
    /// 払い出しを止めている。
    pub suspended: bool,
    /// 現在の下限。
    pub floor: u32,
    /// 与えられる下限の最小値（現在の下限・運ばれた下限・全スコープの先取りの上限の最大）。
    pub minimum: u32,
}

/// 下限の設定の失敗。`Display` は固定の英語で、値・パスを含まない。
#[derive(Debug)]
#[non_exhaustive]
pub enum OidFloorError {
    /// 下限が OID の範囲の外。
    OutOfRange,
    /// 下限が復元元の最終の上限（`minimum`）未満。
    BelowMinimum,
    /// 一時表用ストレージ・変更ログを有効にした `Storage` では使えない。
    NotAllowed,
    /// ストレージ層のエラー（保存された状態が壊れている場合を含む）。
    Storage(StorageError),
}

impl std::fmt::Display for OidFloorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::OutOfRange => "object identifier floor is out of range",
            Self::BelowMinimum => "object identifier floor is below the minimum",
            Self::NotAllowed => "object identifier floor cannot be changed on this storage",
            Self::Storage(_) => "storage error while handling the object identifier floor",
        })
    }
}

impl std::error::Error for OidFloorError {}

impl From<StorageError> for OidFloorError {
    fn from(e: StorageError) -> Self {
        Self::Storage(e)
    }
}

/// 下限の範囲検査（`TENANT_OID_MIN..=RANGE_END`）。
///
/// 上端は保存値の検証（`decode`）・スコープの上限と同じ `RANGE_END`。いずれかのスコープが範囲の終端まで
/// 先取りした DB では `minimum` が `RANGE_END` になるため、これを受理しないと停止を解けなくなる。
/// `RANGE_END` を与えた後の払い出しは全スコープで `Exhausted` になる（再利用はしない）。
pub(crate) fn check_floor_range(floor: u32) -> Result<(), OidFloorError> {
    if (TENANT_OID_MIN..=RANGE_END).contains(&floor) {
        Ok(())
    } else {
        Err(OidFloorError::OutOfRange)
    }
}

#[cfg(test)]
mod tests;
