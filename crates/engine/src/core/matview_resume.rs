//! 起動時の実体化の再開走査 1 ページ（TABLE-42 のポインタ。Issue #3942。親 #3632。設計記録:
//! `docs/design/matview-materialization-boundary.md` の 3.2・3.8 節）。
//!
//! 役割: 実行器（`matview_executor`）が作業項目として呼ぶ。印の表全体を再開位置つきで 1 ページ読み、
//! 各印をジョブと同じ再確認（[`EngineCore::recheck_definition_and_context`]。定義・世代・`populated`・注入集合）で
//! 分類する。無効な印は（世代・版）の比較つきで消して 1 つの txn で commit し（件数の上限はページ件数。txn の間で
//! writer を手放す）、有効な「待ち」の印の (名前, 世代) は呼び出し元が未展開の項目へ積み直せるよう返す。
//!
//! 触らないもの（fail-closed）: decode 不能な印（整合検査が報告する）・定義を読めない名前の印・版が定義と違う印
//! （3.8 の「版の違いは印に触らない」）・有効な「失敗」の印（次の `REFRESH ... WITH DATA` の打ち直しを待つ）。
//!
//! テナント境界（P0）: 鍵の文脈キーから `PolicyContext` を作らない。所属の判定は注入集合との完全一致だけ（ジョブと共通）。
//! 削除は 1 鍵ずつの比較つき削除で、他文脈の印・実体・有効性に触れない。commit は印の表だけを書き、表世代の bump も
//! 足跡も付けない（他テナントの `40001`・応答・所要時間に現れない）。ログは出さない（実行器が固定の文言で出す）。

use super::matview_job::{read_failure, JobFailure, Recheck};
use super::EngineCore;
use crate::catalog::materialized::lineage::MatviewLineage;
use crate::catalog::materialized::materialization_marks::{
    list_all_marks_page_in, remove_mark_if_matches_in_txn, AllListedMark, MarkCas, MarkState,
    MarkTableCursor,
};
use crate::catalog::materialized::ContextKey;
use crate::storage::StorageError;

/// 再開走査 1 ページの結果。
pub(super) struct ResumePage {
    /// 有効な「待ち」の印の (名前, 世代)（重複なし。最大でページ件数）。
    pub(super) candidates: Vec<(String, u64)>,
    /// 続きがあるときだけ `Some`。
    pub(super) next: Option<MarkTableCursor>,
}

impl EngineCore {
    /// 再開走査の 1 ページ。実行者のセッションの期限・取り消しは掛けない（[`crate::interrupt::suppressed`]）。
    /// writer は譲る入口で取り、取れなければ `Busy`（失敗に数えない）。`ContextLimit` は何も書かず返す。
    pub(super) fn resume_scan_page(
        &self,
        cursor: Option<&MarkTableCursor>,
        limit: usize,
    ) -> Result<ResumePage, JobFailure> {
        crate::interrupt::suppressed(|| self.resume_scan_page_inner(cursor, limit))
    }

    fn resume_scan_page_inner(
        &self,
        cursor: Option<&MarkTableCursor>,
        limit: usize,
    ) -> Result<ResumePage, JobFailure> {
        let write_txn = match self.storage.begin_background_job_txn() {
            Ok(Some(t)) => t,
            Ok(None) | Err(StorageError::WriteTxnHeldByCurrentSession) => {
                return Err(JobFailure::Busy)
            }
            Err(_) => return Err(JobFailure::Storage),
        };
        let page =
            list_all_marks_page_in(&*write_txn, cursor, limit).map_err(|e| read_failure(&e))?;

        // 全件を先に分類してから消す（反復中に表を書き換えない）。
        let mut to_remove: Vec<(String, MatviewLineage, ContextKey)> = Vec::new();
        let mut candidates: Vec<(String, u64)> = Vec::new();
        for entry in page.entries {
            // decode 不能は触らない（再開も削除もしない）。
            let AllListedMark::Valid {
                name,
                generation,
                context,
                mark,
            } = entry
            else {
                continue;
            };
            match self.recheck_definition_and_context(&write_txn, &name, generation, &context) {
                Ok(Recheck::Invalid(_)) => to_remove.push((
                    name,
                    MatviewLineage {
                        generation,
                        version: mark.version,
                    },
                    context,
                )),
                Ok(Recheck::Valid { current, .. }) => {
                    // 版が定義と違う印は触らない。「失敗」は次の打ち直しまで再試行しない。
                    if mark.version == current.version
                        && mark.state == MarkState::Pending
                        && !candidates
                            .iter()
                            .any(|(n, g)| *n == name && *g == generation)
                    {
                        candidates.push((name, generation));
                    }
                }
                Err(JobFailure::ContextLimit) => return Err(JobFailure::ContextLimit),
                // 一時的な保存の失敗はページごと再試行する。永続的な読み取り不能（定義の decode 不能等）は
                // その印にだけ触れずに次へ進む。
                Err(JobFailure::Storage) => return Err(JobFailure::Storage),
                Err(_) => {}
            }
        }

        let mut removed = 0usize;
        for (name, lineage, context) in &to_remove {
            match remove_mark_if_matches_in_txn(&write_txn, name, *lineage, context) {
                Ok(MarkCas::Applied) => removed += 1,
                Ok(MarkCas::Absent | MarkCas::VersionMismatch) => {}
                Err(e) if read_failure(&e) == JobFailure::Storage => {
                    return Err(JobFailure::Storage)
                }
                Err(_) => {}
            }
        }
        if removed > 0 {
            crate::recovery::commit_boundary::commit(write_txn).map_err(|_| JobFailure::Storage)?;
        } else {
            drop(write_txn);
        }
        Ok(ResumePage {
            candidates,
            next: page.next,
        })
    }
}
