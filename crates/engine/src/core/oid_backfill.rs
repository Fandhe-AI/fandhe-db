//! 既存 DB のオブジェクトへ OID を付与する運用者向けの入口（Issue #4380。設計記録:
//! `docs/design/system-catalog-tenant-boundary.md` D4）。

use super::EngineCore;
use crate::catalog::oid_backfill::{assign_missing_oids, OidBackfillSummary};

/// 付与に失敗した（読み書きの失敗・中断）。内容は持たない（固定文言）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OidBackfillError;

impl std::fmt::Display for OidBackfillError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("object identifier assignment failed")
    }
}

impl std::error::Error for OidBackfillError {}

impl EngineCore {
    /// OID を持たない既存のオブジェクトへ OID を付与する（起動時に 1 回。冪等）。
    /// - プライマリの起動手順だけが呼ぶ。SQL・読み取りの文からは呼ばれない（R6）
    /// - レプリカ・一時 DB・変更ログが要るのに無効な DB・停止中は何も書かず `Ok`（停止中は `suspended`）
    /// - 1 テナントの失敗はそのテナントだけを見送る（`skipped_tenants`）。I/O の失敗は `Err`（起動を拒否する）
    pub fn assign_missing_object_identifiers(
        &self,
    ) -> Result<OidBackfillSummary, OidBackfillError> {
        assign_missing_oids(&self.storage).map_err(|_| OidBackfillError)
    }

    /// 復元・昇格の後で OID の払い出しを止めているか（起動時の警告用。読むだけで書かない）。
    /// - 保存された 1 行だけを読む（全スコープは走査しない）。払い出し器のキャッシュには触れない
    /// - 状態が壊れている・読めないときは `Err`（呼び出し側は「印なし」と扱わない）
    pub fn oid_allocation_suspended(
        &self,
    ) -> Result<bool, crate::catalog::oid_floor::OidFloorError> {
        crate::catalog::oid_floor::read_state(self.storage.db())
            .map(|s| s.suspended)
            .map_err(crate::catalog::oid_floor::OidFloorError::Storage)
    }
}
