//! 起動時の掃除 1 ステップ（TABLE-42 のポインタ。Issue #3950。親 #3632。設計記録:
//! `docs/design/matview-materialization-boundary.md` の 3.2・5・5.2 節）。
//!
//! 役割: 実行器（`matview_executor`）が作業項目として呼ぶ。1 回の呼び出しは 1 つの write txn で、次のどちらかを 1 ページ
//! だけ進める。起動処理は O(1) の要求（[`EngineCore::request_matview_startup_sweep`]）だけで、他テナントの実体量に依存しない。
//! 1. 文脈の掃除: 定義を名前順に辿り、認証構成（注入集合。SCHEMA 配下は所有テナントの文脈だけ。ジョブ・再開走査と共通の
//!    [`EngineCore::injected_contexts_for`]）から外れた文脈の現行の世代の実体・印・一意性の有効性を、件数の上限つきで消す
//!    （`catalog::materialized::context_sweep`）。同じ名前は 0 件になるまで繰り返す。
//! 2. 孤児の世代の登録: 定義にも掃除要求にも属さない世代を（名前, 世代）の要求へ登録する
//!    （`catalog::materialized::orphan_generations`）。削除は既存の掃除ジョブ（#3949）が行う。
//!
//! 呼び出し元は実行器だけ（失敗の扱い・バックオフ・上限・ログは実行器が担う）。書いたときだけ commit し、書かなければ破棄する。
//! writer は譲る入口で取り、取れなければ `Busy`（失敗に数えない）。実行者のセッションの期限・取り消しは掛けない。
//!
//! 非観測（P0）: commit は `commit_cleanup`（表世代の bump も足跡も付けず、キャッシュの世代も進めない）で行う。
//! 消す実体に到達できるのは注入集合に無い文脈だけで、その文脈の
//! セッションは張れない（注入集合は認証構成と一致する）ので、他テナントの `40001`・応答・所要時間に現れない。
//! fail-closed: 注入集合が無い・空の構成では動かさない（空の集合を「全部外れた」と読んで全消去しない）。注入集合の件数が
//! 上限を超える・SCHEMA の所有者を確定できない名前は消さない。ログは出さない（実行器が固定の文言で出す）。

use super::matview_job::{read_failure, JobFailure};
use super::EngineCore;
use crate::catalog::materialized::context_sweep::sweep_removed_contexts_in_txn;
use crate::catalog::materialized::orphan_generations::{
    apply_orphan_plan_in_txn, plan_orphan_page, OrphanCursor,
};
use crate::catalog::materialized::{next_matview_name_after_in, ContextKey};
use crate::storage::StorageError;
use redb::ReadableDatabase as _;

/// 1 txn の削除件数の既定の上限（掃除ジョブ #3949 と同じ）。
pub(super) const DEFAULT_SWEEP_BUDGET: usize = 1024;
/// 孤児の登録で 1 ページに調べる候補の件数。
pub(super) const DEFAULT_ORPHAN_PAGE: usize = 256;
/// 孤児の登録で、1 回の実行が行表の名前をメモリに持つ件数の上限（名前だけ。超える規模はページごとの引き直しへ退避）。
pub(super) const MAX_ROWS_SNAPSHOT: usize = 65_536;
/// 1 文脈ぶんの鍵の削除（一意性の有効性・メタ・印・旧メタ）が予算をまたがないための下限。
const MIN_SWEEP_BUDGET: usize = 4;

/// 掃除の段階（再開位置。メモリだけに持つ。名前を含むのでログへ出さない）。
pub(super) enum SweepPhase {
    /// 外れた文脈の掃除。`done` は完了した最後の名前、`current` は 0 件になるまで繰り返している名前。
    Contexts {
        done: Option<String>,
        current: Option<String>,
    },
    /// 孤児の世代の登録。
    Orphans(OrphanCursor),
}

impl SweepPhase {
    /// 先頭の段階。
    pub(super) fn first() -> Self {
        Self::Contexts {
            done: None,
            current: None,
        }
    }
}

/// 1 ステップの結果。
pub(super) enum SweepStep {
    /// 続きがある。
    Next(SweepPhase),
    /// 掃除が終わった。
    Done,
}

impl EngineCore {
    /// 掃除を 1 ステップ進める。`budget` は 1 txn の削除件数、`page` は孤児の登録で 1 ページに調べる候補の件数。
    pub(super) fn startup_sweep_step(
        &self,
        phase: &SweepPhase,
        budget: usize,
        page: usize,
    ) -> Result<SweepStep, JobFailure> {
        crate::interrupt::suppressed(|| self.startup_sweep_step_inner(phase, budget, page))
    }

    fn startup_sweep_step_inner(
        &self,
        phase: &SweepPhase,
        budget: usize,
        page: usize,
    ) -> Result<SweepStep, JobFailure> {
        // 注入集合が無い・空の構成では何もしない（`None`・空を「全部外れた」と読まない）。
        if self
            .materialization_contexts
            .as_ref()
            .is_none_or(|l| l.is_empty())
        {
            return Ok(SweepStep::Done);
        }
        let begin_writer = || match self.storage.begin_background_job_txn() {
            Ok(Some(t)) => Ok(t),
            Ok(None) | Err(StorageError::WriteTxnHeldByCurrentSession) => Err(JobFailure::Busy),
            Err(_) => Err(JobFailure::Storage),
        };
        match phase {
            SweepPhase::Contexts { done, current } => {
                let write_txn = begin_writer()?;
                let name = match current {
                    Some(n) => n.clone(),
                    None => match next_matview_name_after_in(&*write_txn, done.as_deref())
                        .map_err(|e| read_failure(&e))?
                    {
                        Some(n) => n,
                        None => {
                            drop(write_txn);
                            return Ok(SweepStep::Next(SweepPhase::Orphans(
                                OrphanCursor::default(),
                            )));
                        }
                    },
                };
                let skip = |name: String| {
                    Ok(SweepStep::Next(SweepPhase::Contexts {
                        done: Some(name),
                        current: None,
                    }))
                };
                // 期待する文脈（ジョブ・再開走査と共通の述語）。SCHEMA の所有者を確定できない名前は消さずに飛ばす。
                let contexts = match self.injected_contexts_for(&*write_txn, &name) {
                    Ok(Some(list)) => list,
                    Ok(None) => return Ok(SweepStep::Done),
                    Err(JobFailure::Storage) => return Err(JobFailure::Storage),
                    Err(JobFailure::ContextLimit) => return Err(JobFailure::ContextLimit),
                    Err(_) => return skip(name),
                };
                // SCHEMA 配下で絞った結果が空のとき、所有者がまだ生きているなら「所有テナントの文脈が外れた」ので全部が対象、
                // 所有者を確定できない（SCHEMA が生存していない）なら消さずに飛ばす。
                if contexts.is_empty() {
                    let owners =
                        crate::catalog::namespace::schema_owner_tenants_in(&*write_txn, &name);
                    if !matches!(owners, Ok(Some(o)) if !o.is_empty()) {
                        return skip(name);
                    }
                }
                let expected: Vec<ContextKey> = contexts
                    .iter()
                    .map(|c| ContextKey::from_context(c))
                    .collect();
                let budget = budget.max(MIN_SWEEP_BUDGET);
                match sweep_removed_contexts_in_txn(&write_txn, &name, &expected, budget) {
                    Ok(0) => {
                        drop(write_txn);
                        skip(name)
                    }
                    Ok(_) => {
                        self.commit_sweep(write_txn)?;
                        Ok(SweepStep::Next(SweepPhase::Contexts {
                            done: done.clone(),
                            current: Some(name),
                        }))
                    }
                    Err(e) => match read_failure(&e) {
                        JobFailure::Storage => Err(JobFailure::Storage),
                        // 永続的な読み取り不能（decode 不能等）はその名前だけ触れずに次へ進む。
                        _ => skip(name),
                    },
                }
            }
            SweepPhase::Orphans(cursor) => {
                // 候補の選別（物理表の一覧・メタの走査・定義と要求の読み取り）は read txn で済ませ、writer は登録が要る
                // ときだけ、計画の件数ぶんの作業のために取る（writer を握る間に全件走査をしない）。
                let plan = {
                    let read = self
                        .storage
                        .db()
                        .begin_read()
                        .map_err(|_| JobFailure::Storage)?;
                    plan_orphan_page(&read, cursor, page, MAX_ROWS_SNAPSHOT)
                        .map_err(|e| read_failure(&e))?
                };
                if !plan.is_empty() {
                    let write_txn = begin_writer()?;
                    let written = apply_orphan_plan_in_txn(&write_txn, &plan)
                        .map_err(|e| read_failure(&e))?;
                    if written > 0 {
                        self.commit_sweep(write_txn)?;
                    } else {
                        drop(write_txn);
                    }
                }
                Ok(match plan.next {
                    Some(next) => SweepStep::Next(SweepPhase::Orphans(next)),
                    None => SweepStep::Done,
                })
            }
        }
    }

    /// 掃除の commit。表世代の bump も足跡も付けず、変更ログ無効時はストレージ世代も進めない。変更ログ有効時は LSN 採番で
    /// 世代が進むが、キャッシュの世代（`cache_generation`）には数えない（掃除ジョブ #3949 と同じ
    /// `commit_cleanup`。通常の commit は全テナントの prefilter 等のキャッシュを無効にしてしまう）。
    fn commit_sweep(&self, write_txn: impl crate::storage::CommitTxn) -> Result<(), JobFailure> {
        crate::recovery::commit_boundary::commit_cleanup(&self.storage, write_txn)
            .map_err(|_| JobFailure::Storage)
    }
}
