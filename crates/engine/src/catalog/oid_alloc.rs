//! 永続オブジェクトへ払い出す OID の払い出し器と、先取りの上限の永続化（設計記録:
//! `docs/design/system-catalog-tenant-boundary.md` D4・U4、Issue #4375。親 #3344 の I1）。
//!
//! 役割: スコープ（テナント）ごとのカウンタから、テナントの範囲（[`TENANT_OID_MIN`]..=[`TENANT_OID_MAX`]）の
//! OID を非トランザクションで払い出す。払い出した値は ROLLBACK・savepoint・異常終了・再起動で戻さず、再利用しない（R4）。
//!
//! 方式: 先取りの上限 `ceiling` を主 DB の表 [`OID_LEDGER_SCOPE_TABLE`] へ永続化する。上限は利用者の txn が
//! writer を取る前の独立した短い commit（[`ensure_oid_headroom`]）だけが進める。利用者の txn の中
//! （[`allocate_in_txn`]）は永続化済みの上限未満しか払い出さず、メモリのカウンタだけを進める。再起動後の
//! 開始位置は永続化済みの上限なので、前のプロセスが払い出した値を再び払い出さない。
//!
//! テナント境界（P0）: 行はスコープを鍵にした点引きだけで読む。値・欠番・枯渇・Tx 中の超過の判定は自スコープ
//! の状態だけで決まる。メモリの状態は追い出さず、件数による拒否も置かない（他テナントの活動で結果が変わるため）。
//! 先取りの commit は変更ログへ載せつつ、キャッシュの世代を進めず、同期の確認待ちの対象にしない（`commit_cleanup`）。
//!
//! fail-closed: 行の復号に失敗したら払い出さず `CorruptSchema` 相当の内部エラー。レプリカ・一時 DB は拒否する（R6）。
//! エラー文言にスコープ・OID の値を含めない。DDL への結線は `oid_ddl`（#4376）が行う。
//!
//! 復元・昇格の後（#4382）: [`super::oid_floor`] の印がある間は全スコープで一様に `Suspended`。判定は
//! スコープの読み書きより前で、表も要求量も残さない。下限は、スコープの行を初めて読むとき開始位置へ反映する。

use std::collections::HashMap;
use std::sync::Mutex;

use redb::{ReadableTable as _, TableDefinition};

use crate::sql::allowlist::SqlSurfaceError;
use crate::storage::change_log::CaptureWriteTxn as _;
use crate::storage::writer_use::{InternalUse, WriterUse};
use crate::storage::{Storage, StorageError};

use super::oid_floor::{self, FloorState};
use super::oid_ledger::{TENANT_OID_MAX, TENANT_OID_MIN};
use super::role::validate_tenant;

/// 払い出し状態の表の名前。
pub(crate) const OID_LEDGER_SCOPE_NAME: &str = "oid_ledger_scope";

/// `scope` → 版 1 + `next`（u32 LE）+ `ceiling`（u32 LE）。既存の形（`(&str, &[u8])`）の再利用。
pub(crate) const OID_LEDGER_SCOPE_TABLE: TableDefinition<&str, &[u8]> =
    TableDefinition::new(OID_LEDGER_SCOPE_NAME);

/// 1 回の先取りで進める上限の幅（計測の結論は設計記録 D4 の実装記録）。
pub(crate) const OID_PREFETCH_WIDTH: u32 = 4096;
/// 1 回の払い出し・先取りの要求の最大個数（無制限の確保を防ぐ）。
pub(crate) const MAX_OIDS_PER_CALL: u32 = 65_536;
/// 範囲の排他的な上端。
const RANGE_END: u32 = TENANT_OID_MAX + 1;

const VERSION: u8 = 1;
const ROW_LEN: usize = 1 + 4 + 4;

/// 範囲が尽きたときの固定文言。
pub(crate) const OID_RANGE_EXHAUSTED: &str = "object identifier space for this tenant is exhausted";
/// 1 つのトランザクションが先取り済みの量を超えて要求したときの固定文言。
pub(crate) const OID_TXN_HEADROOM_EXCEEDED: &str =
    "too many object identifiers requested in one transaction";

/// 払い出し・先取りの失敗。文言にスコープ・値・他テナントの情報を含めない。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OidAllocError {
    /// テナントの範囲が尽きた（`54000`）。
    Exhausted,
    /// トランザクション内の要求が先取り済みの量を超えた（`54000`）。
    TxnHeadroomExceeded,
    /// 読み取りレプリカ（`25006`）。
    ReadOnly,
    /// 一時 DB・writer 保持中の先取りなど、この文脈では払い出せない。
    Unavailable,
    /// 書き込みロックの待ち上限超過（`55P03`）。
    LockNotAvailable,
    /// スコープ名・要求個数が不正。
    Invalid,
    /// 復元・昇格の後で、下限が与えられるまで払い出しを止めている（`55000`）。
    Suspended,
    /// 保存先の読み書きの失敗（固定文言）。
    Storage,
    /// 行が復号できない・不変条件を満たさない。
    Corrupt,
}

impl From<redb::TableError> for OidAllocError {
    fn from(_: redb::TableError) -> Self {
        Self::Storage
    }
}

impl From<redb::StorageError> for OidAllocError {
    fn from(_: redb::StorageError) -> Self {
        Self::Storage
    }
}

impl From<OidAllocError> for SqlSurfaceError {
    fn from(e: OidAllocError) -> Self {
        let internal = |d: &str| SqlSurfaceError::Internal {
            detail: d.to_string(),
        };
        match e {
            OidAllocError::Exhausted => SqlSurfaceError::payload_too_large(OID_RANGE_EXHAUSTED),
            OidAllocError::TxnHeadroomExceeded => {
                SqlSurfaceError::payload_too_large(OID_TXN_HEADROOM_EXCEEDED)
            }
            OidAllocError::ReadOnly => SqlSurfaceError::ReadOnlySqlTransaction,
            OidAllocError::Suspended => SqlSurfaceError::ObjectIdentifierAllocationSuspended,
            OidAllocError::LockNotAvailable => SqlSurfaceError::LockNotAvailable,
            OidAllocError::Unavailable => internal("object identifier allocation unavailable"),
            OidAllocError::Invalid => internal("invalid object identifier request"),
            OidAllocError::Storage => internal("object identifier storage failure"),
            OidAllocError::Corrupt => internal("invalid oid allocator record"),
        }
    }
}

/// 払い出した連続区間。先頭から順に [`Self::take`] で渡す。
#[derive(Debug)]
pub(crate) struct OidBlock {
    next: u32,
    remaining: u32,
}

impl OidBlock {
    /// 次の値を返す。確保した数を使い切ったら `None`。
    pub(crate) fn take(&mut self) -> Option<u32> {
        if self.remaining == 0 {
            return None;
        }
        let v = self.next;
        self.next = self.next.saturating_add(1);
        self.remaining -= 1;
        Some(v)
    }

    /// 区間の先頭の値（試験用）。
    #[cfg(test)]
    pub(crate) fn start(&self) -> u32 {
        self.next
    }
}

#[derive(Debug, Clone, Copy)]
struct ScopeState {
    /// 次に払い出す値。
    next: u32,
    /// 永続化済みの先取りの上限（排他）。
    ceiling: u32,
    /// Tx 中の超過で拒否した要求の個数。次の先取りがこの分以上を確保する。
    pending_demand: u32,
    /// 永続化済みの行から開始位置を読み込み済みか。
    loaded: bool,
}

impl ScopeState {
    fn unloaded() -> Self {
        Self {
            next: TENANT_OID_MIN,
            ceiling: TENANT_OID_MIN,
            pending_demand: 0,
            loaded: false,
        }
    }

    fn headroom(&self) -> u32 {
        self.ceiling.saturating_sub(self.next)
    }
}

/// プロセス内の払い出し器。スコープごとの状態を追い出さずに保持する（件数は呼び出し元が導出した
/// 検証済みスコープの数で抑えられる）。
#[derive(Debug, Default)]
pub(crate) struct OidAllocator {
    scopes: Mutex<HashMap<Box<str>, ScopeState>>,
    /// 印と下限の遅延読み込みのキャッシュ。変わるのは復元・昇格・管理経路だけで、いずれも `&mut Storage`
    /// か別プロセスの操作のため、稼働中は古くならない（変えた側が払い出し器ごと作り直す）。
    floor: Mutex<Option<FloorState>>,
}

impl OidAllocator {
    /// 印と下限を返す。壊れた行はキャッシュせず、毎回 `Corrupt`。
    fn floor_state(&self, storage: &Storage) -> Result<FloorState, OidAllocError> {
        let mut cached = self.floor.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(st) = *cached {
            return Ok(st);
        }
        let st = oid_floor::read_state(storage.db()).map_err(|_| OidAllocError::Corrupt)?;
        *cached = Some(st);
        Ok(st)
    }

    /// 復元・昇格後の停止中か（印の読み取りに失敗したときは `Err`）。
    pub(crate) fn is_suspended(&self, storage: &Storage) -> Result<bool, OidAllocError> {
        Ok(self.floor_state(storage)?.suspended)
    }

    /// `scope` に、Tx 中の超過で拒否した未充足の要求があるか（自スコープの点引きだけで決まる）。
    pub(crate) fn has_pending_demand(&self, scope: &str) -> bool {
        self.snapshot(scope).is_some_and(|st| st.pending_demand > 0)
    }

    /// `scope` の払い出し器が、読み込み済みで `want` 個の先取りを既に満たしているか。
    pub(crate) fn headroom_satisfied(&self, scope: &str, want: u32) -> bool {
        self.snapshot(scope)
            .is_some_and(|st| st.loaded && st.headroom() >= want.max(st.pending_demand))
    }

    fn snapshot(&self, scope: &str) -> Option<ScopeState> {
        let map = self.scopes.lock().unwrap_or_else(|e| e.into_inner());
        map.get(scope).copied()
    }

    fn store(&self, scope: &str, st: ScopeState) {
        let mut map = self.scopes.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(scope.into(), st);
    }

    /// メモリの状態を読み込み済みとして直接設定する（試験用）。
    #[cfg(test)]
    pub(crate) fn set_state_for_test(&self, scope: &str, next: u32, ceiling: u32) {
        self.store(
            scope,
            ScopeState {
                next,
                ceiling,
                pending_demand: 0,
                loaded: true,
            },
        );
    }

    /// メモリの状態 `(next, ceiling, pending_demand)`（試験用）。
    #[cfg(test)]
    pub(crate) fn state_for_test(&self, scope: &str) -> Option<(u32, u32, u32)> {
        self.snapshot(scope)
            .map(|s| (s.next, s.ceiling, s.pending_demand))
    }
}

fn encode_row(next: u32, ceiling: u32) -> [u8; ROW_LEN] {
    let mut out = [0u8; ROW_LEN];
    out[0] = VERSION;
    out[1..5].copy_from_slice(&next.to_le_bytes());
    out[5..].copy_from_slice(&ceiling.to_le_bytes());
    out
}

/// 版・長さ・範囲・`next <= ceiling` を検証して `(next, ceiling)` を返す。
pub(super) fn decode_row(bytes: &[u8]) -> Result<(u32, u32), OidAllocError> {
    if bytes.len() != ROW_LEN || bytes.first() != Some(&VERSION) {
        return Err(OidAllocError::Corrupt);
    }
    let word = |r: std::ops::Range<usize>| -> Result<u32, OidAllocError> {
        let raw: [u8; 4] = bytes
            .get(r)
            .and_then(|b| b.try_into().ok())
            .ok_or(OidAllocError::Corrupt)?;
        Ok(u32::from_le_bytes(raw))
    };
    let next = word(1..5)?;
    let ceiling = word(5..9)?;
    if next < TENANT_OID_MIN || !(TENANT_OID_MIN..=RANGE_END).contains(&ceiling) || next > ceiling {
        return Err(OidAllocError::Corrupt);
    }
    Ok((next, ceiling))
}

/// 文脈を検査し、開始位置の下限を返す。停止中の判定はスコープの検証・読み書きより前に置き、
/// 結果が他テナントの状態に依らないようにする。
fn check_context(storage: &Storage, scope: &str) -> Result<u32, OidAllocError> {
    if storage.is_read_replica() {
        return Err(OidAllocError::ReadOnly);
    }
    if storage.is_temp_scoped() {
        return Err(OidAllocError::Unavailable);
    }
    let floor = storage.oid_allocator().floor_state(storage)?;
    if floor.suspended {
        return Err(OidAllocError::Suspended);
    }
    validate_tenant(scope).map_err(|_| OidAllocError::Invalid)?;
    Ok(floor.floor)
}

/// `scope` が `want` 個を超過なく払い出せるよう、先取りの上限を永続化する。
///
/// 呼び出し元が writer を持っていない時点で呼ぶ（持っていれば `Unavailable`）。利用者の txn とは別の
/// 短い commit で上限を進め、成功した後にだけメモリの上限を進める。残りが十分なら何も書かない。
/// レプリカ・一時 DB は拒否する。範囲に収まらない要求は何も書かず `Exhausted`。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn ensure_oid_headroom(
    storage: &Storage,
    scope: &str,
    want: u32,
) -> Result<(), OidAllocError> {
    ensure_oid_headroom_with(storage, scope, want, true)
}

/// [`ensure_oid_headroom`] の本体。`wait` が偽なら writer を待たず、他者が保持していれば `LockNotAvailable`。
pub(crate) fn ensure_oid_headroom_with(
    storage: &Storage,
    scope: &str,
    want: u32,
    wait: bool,
) -> Result<(), OidAllocError> {
    let floor = check_context(storage, scope)?;
    if want == 0 || want > MAX_OIDS_PER_CALL {
        return Err(OidAllocError::Invalid);
    }
    let alloc = storage.oid_allocator();
    let enough = |st: &ScopeState| st.loaded && st.headroom() >= want.max(st.pending_demand);
    if alloc.snapshot(scope).is_some_and(|st| enough(&st)) {
        return Ok(());
    }
    let begun = if wait {
        storage.begin_write_txn_for(WriterUse::Internal(InternalUse::OidHeadroom))
    } else {
        storage.begin_explicit_write_txn_nowait_for(WriterUse::Internal(InternalUse::OidHeadroom))
    };
    let mut txn = begun.map_err(|e| match e {
        StorageError::WriteLockTimeout => OidAllocError::LockNotAvailable,
        StorageError::WriteTxnHeldByCurrentSession => OidAllocError::Unavailable,
        _ => OidAllocError::Storage,
    })?;
    // 同期なしの構成でも、払い出し前に上限を同期永続化する（強制終了で上限を失うと OID を再利用するため）。
    txn.set_durability(redb::Durability::Immediate)
        .map_err(|_| OidAllocError::Storage)?;
    // writer を持つ間は他の払い出し・先取りが走らないため、ここで読んだ状態は commit まで変わらない。
    let mut st = alloc.snapshot(scope).unwrap_or_else(ScopeState::unloaded);
    {
        let mut table = txn.open_table_logged(OID_LEDGER_SCOPE_TABLE)?;
        if !st.loaded {
            let persisted = match table.get(scope)? {
                Some(v) => Some(decode_row(v.value())?),
                None => None,
            };
            // 行の上限未満は前のプロセスが払い出した可能性があるため使わない。行が無いスコープにも
            // 下限を適用する（復元元で復元点の後に初めて払い出した値を再利用しないため）。
            let start = persisted.map_or(TENANT_OID_MIN, |(_, c)| c).max(floor);
            st.next = start;
            st.ceiling = start;
            st.loaded = true;
        }
        // 範囲の残りを超える過去の要求量は満たせないため捨てる（残りで払い出せる要求まで詰まらせない）。
        if st.pending_demand > RANGE_END.saturating_sub(st.next) {
            st.pending_demand = 0;
        }
        let need = want.max(st.pending_demand);
        if st.headroom() >= need {
            drop(table);
            alloc.store(scope, st);
            txn.abort().map_err(|_| OidAllocError::Storage)?;
            return Ok(());
        }
        let width = OID_PREFETCH_WIDTH.max(need);
        let new_ceiling = st.next.saturating_add(width).min(RANGE_END);
        if new_ceiling.saturating_sub(st.next) < need {
            drop(table);
            alloc.store(scope, st);
            txn.abort().map_err(|_| OidAllocError::Storage)?;
            return Err(OidAllocError::Exhausted);
        }
        table.insert(scope, encode_row(st.next, new_ceiling).as_slice())?;
        st.ceiling = new_ceiling;
        st.pending_demand = 0;
    }
    // メモリの上限の反映は commit 後・writer 解放前に行う（解放後だと他 txn の払い出しを古い値で上書きする）。
    crate::recovery::commit_boundary::commit_cleanup_then(storage, txn, || alloc.store(scope, st))
        .map_err(|_| OidAllocError::Storage)?;
    Ok(())
}

/// 書き込み txn の中で `n` 個の連続した OID を払い出す（文脈の検査込み）。
///
/// [`allocate_with_in_txn`] の前に、レプリカ・一時 DB・不正なスコープを拒否する。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn allocate_in_txn(
    storage: &Storage,
    write_txn: &redb::WriteTransaction,
    scope: &str,
    n: u32,
) -> Result<OidBlock, OidAllocError> {
    check_context(storage, scope)?;
    allocate_with_in_txn(storage.oid_allocator(), write_txn, scope, n)
}

/// 書き込み txn の中で `n` 個の連続した OID を払い出す。
///
/// 書き込み txn の参照を必須にすることで、書き込み文脈の外では払い出せない（R6）。永続化済みの上限未満
/// だけを払い出す。範囲を超える要求は `Exhausted`、上限を超える要求は `TxnHeadroomExceeded`（必要量を
/// 記録して次の [`ensure_oid_headroom`] が確保する）。どちらも何も消費しない。メモリのカウンタは txn の
/// ROLLBACK で戻らない。レプリカ・一時 DB・スコープの検査は呼び出し元（`oid_ddl` の guard の構築）が済ませる。
pub(crate) fn allocate_with_in_txn(
    alloc: &OidAllocator,
    write_txn: &redb::WriteTransaction,
    scope: &str,
    n: u32,
) -> Result<OidBlock, OidAllocError> {
    if n == 0 || n > MAX_OIDS_PER_CALL {
        return Err(OidAllocError::Invalid);
    }
    let mut st = alloc.snapshot(scope).unwrap_or_else(ScopeState::unloaded);
    let end = st.next.checked_add(n).filter(|e| *e <= RANGE_END);
    let Some(end) = end else {
        return Err(OidAllocError::Exhausted);
    };
    if !st.loaded || end > st.ceiling {
        st.pending_demand = st.pending_demand.max(n);
        alloc.store(scope, st);
        return Err(OidAllocError::TxnHeadroomExceeded);
    }
    // 表を読まず、メモリの値から書く。ROLLBACK で行は先取りの値へ戻るが、メモリは戻らない。
    {
        let mut table = write_txn.open_table_logged(OID_LEDGER_SCOPE_TABLE)?;
        table.insert(scope, encode_row(end, st.ceiling).as_slice())?;
    }
    let block = OidBlock {
        next: st.next,
        remaining: n,
    };
    st.next = end;
    alloc.store(scope, st);
    Ok(block)
}

/// 利用者の Tx が writer を取る前に先取りする個数（幅 [`OID_PREFETCH_WIDTH`] の半分。1 Tx の移行が約 2000
/// 個になる設計を、追加の先取りなしで収める）。
pub(crate) const OID_TXN_RESERVE: u32 = OID_PREFETCH_WIDTH / 2;

#[cfg(test)]
mod tests;
