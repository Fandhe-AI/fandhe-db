//! OID の払い出しの下限の管理経路（Issue #4382。設計記録: `docs/design/system-catalog-tenant-boundary.md`）。
//!
//! 運用者専用の入口で、停止中の DB に対して wire-server の `oid-floor` サブコマンドが呼ぶ
//! （`EngineCore`・SQL・NoSQL・テナントの経路からは届かない）。全スコープを走査する集計もここだけが行う。

use redb::ReadableDatabase as _;

use super::{Storage, StorageError};
use crate::catalog::oid_floor::{
    check_floor_range, max_ceiling_in_read, max_ceiling_in_txn, read_carried_in_read,
    read_carried_in_txn, read_state_in_read, read_state_in_txn, write_state_in_txn, FloorState,
    OidFloorError, OidFloorStatus,
};
use crate::storage::writer_use::{InternalUse, WriterUse};

impl Storage {
    /// 印・下限・与えられる下限の最小値を返す。保存された状態が壊れていれば `Err`（fail-closed）。
    pub fn oid_floor_status(&self) -> Result<OidFloorStatus, OidFloorError> {
        // 印・下限と全スコープの上限を同じスナップショットから読む。
        let read = self.db.begin_read().map_err(StorageError::from)?;
        let st = read_state_in_read(&read)?;
        let ceiling = max_ceiling_in_read(&read)?.max(read_carried_in_read(&read)?);
        Ok(OidFloorStatus {
            suspended: st.suspended,
            floor: st.floor,
            minimum: st.floor.max(ceiling),
        })
    }

    /// 下限を与えて払い出しの停止を解く。
    ///
    /// - 下限は `minimum`（復元元の最終の上限以上）でなければ拒否し、何も書かない。下げることはできない
    /// - 停止中でない DB にも受理する。同じ値の再実行は成功する
    /// - 一時表用ストレージと、変更ログを有効にして開いた `Storage` は拒否する（復元先・昇格先の確定前の DB 専用）
    /// - 変更ログが有効な間は下限を動かせない（上の拒否）ため、運搬表（`oid_floor_carried`）が状態の下限に遅れることはない。
    ///   無効中に上げた下限は次の有効化の `publish_floor` が運搬表へ反映する
    /// - 1 本の保守 commit で行う。成功後はメモリの払い出し状態を捨てる
    pub fn set_oid_floor(&mut self, floor: u32) -> Result<OidFloorStatus, OidFloorError> {
        if self.temp_scoped || self.change_log.is_some() {
            return Err(OidFloorError::NotAllowed);
        }
        check_floor_range(floor)?;
        // 変更ログを有効にしたことのある DB を有効にしないまま開いた DB は通常の書き込みを拒否される。
        // この保守 commit は記録対象を持たないので、検査を一時的に外し、結果にかかわらず戻す。
        let guard = std::mem::replace(&mut self.change_log_on_disk, false);
        let result = self.set_floor_in_txn(floor);
        self.change_log_on_disk = guard;
        let status = result?;
        self.oid_allocator = Default::default();
        Ok(status)
    }

    fn set_floor_in_txn(&self, floor: u32) -> Result<OidFloorStatus, OidFloorError> {
        let txn = self.begin_write_txn_for(WriterUse::Internal(InternalUse::FileAdmin))?;
        let cur = read_state_in_txn(&txn)?;
        let minimum = cur
            .floor
            .max(max_ceiling_in_txn(&txn)?)
            .max(read_carried_in_txn(&txn)?);
        if floor < minimum {
            return Err(OidFloorError::BelowMinimum);
        }
        write_state_in_txn(
            &txn,
            FloorState {
                suspended: false,
                floor,
            },
        )?;
        crate::recovery::commit_boundary::commit_maintenance(txn)?;
        Ok(OidFloorStatus {
            suspended: false,
            floor,
            minimum: floor.max(minimum),
        })
    }
}
