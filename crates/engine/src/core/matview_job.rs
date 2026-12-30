//! 1 文脈の matview 実体化ジョブの本体（TABLE-42 のポインタ。Issue #3940・#3941。親 #3632。設計記録:
//! `docs/design/matview-materialization-boundary.md` の 3.2〜3.5・3.8 節）。
//!
//! 役割: commit の後に文脈ごとの独立した write txn で行う他文脈の実体化のうち、「1 文脈ぶんの本文を評価し、
//! 1 つの write txn で再確認・実体の入れ替え・印の消し込みを行う」部分だけを持つ。入力は matview 名・世代・版・
//! [`ContextKey`]。呼び出し元（起動・再試行・上限・失敗への移行）は実行器（`matview_executor`。#3941）が担い、
//! writer は譲る入口（`Storage::begin_background_job_txn`）で取る。起動時の再開は #3942 が担う。
//!
//! 再確認（書く write txn の中で読み直す。読んだ時点の値を持ち越さない）: 定義があり世代が一致する・
//! `populated` が真・対象文脈が注入集合に含まれる・版が一致する。さらに、印があり版が一致すること、実体のメタの版が
//! ジョブの版より新しくないことを確かめる。捨てる理由が定義・世代・`populated`・注入集合の不一致のときだけ、印の
//! （世代・版）が一致するなら比較つきで消す（版の不一致では印に触らない。新しい版の印を消さない）。
//!
//! 評価の読み取り源: 書く write txn の中で評価する（CREATE・REFRESH と同じ）。評価と再確認と書き込みが writer 保持中の
//! 1 つのスナップショットにそろうため、txn の外で評価した場合に要る「基表の DDL の有無の再確認」が自明に満たされる。
//! 代償は 1 文脈の評価の間 writer を保持することで、文脈ごとの行数上限（`matview_eval_plan` の `cap` と
//! [`super::matview_executor::MaterializationJobLimits`] の小さい方）で有界にし、所要時間の上限は評価中の確認点（ジョブ専用の期限。
//! 実行者の取り消しとは独立）と評価の直後・commit の直前に注入時計で評価する。writer の譲りは txn を文脈ごとに 1 つにすることと、
//! 通常の書き込みの待機中に取得を見送る入口で実現する。実行者のセッションの期限・取り消しは掛けない（[`crate::interrupt::suppressed`]）。
//!
//! テナント境界（P0）: 対象文脈の `PolicyContext` は注入集合から [`ContextKey`] の完全一致でだけ引く（鍵の文脈キーから
//! `PolicyContext` を作らない）。SCHEMA 配下の名前は、文脈のテナントがその SCHEMA の所有者として生存していることを書く
//! txn の中で確かめる。評価は対象文脈の `PolicyContext` で既存の RLS 経路を通し、書き込み・削除はその文脈の鍵・行の
//! 範囲だけで他文脈のメタ・行・印・有効性に触れない。
//!
//! commit 記録（SQL-38。`40001` の判定）: 実体を書く commit は DDL（`note_ddl`）ではなく、文脈のテナントの `Private` の
//! 行足跡（`note_row`）として積む。`note_ddl` は全読み手へ可視なので、あるテナントのジョブの commit の時期が他テナントの
//! 明示 Tx の `40001` に現れてしまう。行足跡は同じテナントの読み手だけに効く（偽陽性もテナント内に閉じる）。表世代の bump は
//! 足跡の無い表世代の変化を commit が拒否するため必須で、他テナントの DML が共有表の表世代を進めるのと同じ既存の性質である。
//!
//! fail-closed（P0）: 判断できないとき（印・メタの decode 不能・帰属待ちの旧レイアウト・比較つき削除が適用されない）は
//! 書かずに txn を破棄し、旧実体と印を残して失敗にする。エラー値は固定のバリアントだけで、テナント名・件数・世代・版・
//! 文脈キーを持たない。ログは出さない（出力は実行器が固定の文言だけで行う）。

use super::matview_exec::EvalLimits;
use super::matview_subject::{matview_owner_in_txn, OwnerSelectCheck, SubjectError};
use super::EngineCore;
use crate::catalog::materialized::lineage::{read_lineage_in, MatviewLineage};
use crate::catalog::materialized::materialization_marks::{
    read_mark_in, remove_mark_if_matches_in_txn, MarkCas,
};
use crate::catalog::materialized::{
    context_entity_version_in, legacy_layout_pending_in, load_def_in_txn,
    replace_context_entity_in_txn, ContextKey, MAX_MATVIEW_CONTEXTS,
};
use crate::catalog::{bump_table_generation_in_txn, CatalogError};
use crate::sql::mode::SessionState;
use crate::storage::StorageError;

/// 1 文脈の実体化ジョブの入力。印の鍵（名前・世代・文脈）と版そのもので、評価に要る値（TimeZone 等）は書く txn の
/// 中で印から読む。`Debug` は実装しない（文脈キーにテナント ID が含まれ、ログへ出さないため）。
pub(crate) struct MaterializationJob {
    /// matview 名（SCHEMA 配下は内部キー `#<id>.<name>`）。
    pub(crate) name: String,
    /// 起こした時点の世代・版。
    pub(crate) lineage: MatviewLineage,
    /// 対象の文脈キー。
    pub(crate) context: ContextKey,
}

/// ジョブの結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MaterializationJobOutcome {
    /// 実体を入れ替え、印を消し、表世代を進めて commit した。
    Materialized,
    /// 再確認で捨てた（実体は書いていない）。
    Discarded(JobDiscard),
}

/// 捨てた理由（固定のバリアントだけ。値を持たない）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JobDiscard {
    /// 定義が無い。印は（世代・版）が一致すれば比較つきで消した。
    DefinitionMissing,
    /// 定義の世代がジョブと違う。印は一致すれば消した。
    GenerationMismatch,
    /// `populated` が偽。印は一致すれば消した。
    NotPopulated,
    /// 対象文脈が注入集合に含まれない。印は一致すれば消した。
    ContextNotInjected,
    /// 定義または印の版がジョブと違う。印に触らない（新しい版の印を消さない）。
    VersionMismatch,
    /// 印が無い（起こした印が既に消えている）。書かない。
    MarkAbsent,
    /// 実体のメタの版がジョブの版より新しい。書かず、印に触らない。
    EntityNewer,
}

/// 失敗の種類（固定のバリアントだけ。内部の文言・テナント・件数は捨てる）。失敗では txn を破棄し、旧実体と印が残る。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JobFailure {
    /// writer を取れなかった（待機上限の超過・同じスレッドの保持）。失敗に数えない。
    Busy,
    /// 本文の出力列が定義と合わない（基表の列追加等）。
    ColumnsChanged,
    /// 本文の評価・符号化・一意性の検査に失敗した（行数上限の超過を含む）。
    EvaluationFailed,
    /// 1 試行の所要時間が上限を超えた（書かずに破棄した）。
    DurationExceeded,
    /// 注入集合が文脈数の上限を超えている（構成の問題。印に触らない）。
    ContextLimit,
    /// 旧レイアウトが帰属待ちの状態。書かず、移行（#3938）の後の再試行に任せる。
    LegacyLayoutPending,
    /// 印・メタ・定義などの保存値を decode できない、または比較つき削除が適用されなかった。
    Corrupt,
    /// ストレージのエラー。
    Storage,
}

/// 再確認 1〜3 の結果（[`EngineCore::recheck_definition_and_context`]）。
pub(super) enum Recheck<'a> {
    /// 有効。定義・現行の世代版・注入集合の中の対象文脈。
    Valid {
        def: crate::catalog::materialized::MaterializedViewDef,
        current: MatviewLineage,
        ctx: &'a crate::policy::PolicyContext,
    },
    /// 無効。捨てる理由（`DefinitionMissing`・`GenerationMismatch`・`NotPopulated`・`ContextNotInjected`）。
    Invalid(JobDiscard),
}

/// 読み取り側（・印の比較つき書き換え）の `CatalogError` を失敗の種類へ写す（文言は捨てる）。
/// 再試行で直りうる一時的な失敗（backend・中断・writer 待ちの超過）だけを `Storage` にし、それ以外は
/// 再試行しても変わらない永続的な失敗として `Corrupt` にする（実行器の失敗への移行が `Storage` を
/// 成功まで保持するため、永続的な失敗を `Storage` にすると要求が枠を占有し続ける）。
pub(super) fn read_failure(e: &CatalogError) -> JobFailure {
    match e {
        CatalogError::Backend(_)
        | CatalogError::Interrupted(_)
        | CatalogError::WriteLockTimeout => JobFailure::Storage,
        _ => JobFailure::Corrupt,
    }
}

/// 実体の入れ替え（[`replace_context_entity_in_txn`]）の `CatalogError` を失敗の種類へ写す。
fn write_failure(e: &CatalogError) -> JobFailure {
    match e {
        CatalogError::Invalid(_)
        | CatalogError::ViewLimitExceeded(_)
        | CatalogError::UniqueConstraintViolation => JobFailure::EvaluationFailed,
        CatalogError::CorruptSchema(_) => JobFailure::Corrupt,
        _ => JobFailure::Storage,
    }
}

impl EngineCore {
    /// 1 文脈の実体化ジョブを実行する。本体の全体を [`crate::interrupt::suppressed`] で包み、後続の実行器（#3941）が
    /// 実行者のスレッドから呼んでも、そのセッションの期限・取り消しがこのジョブへ効かないようにする。
    /// 呼び出し元は実行器（#3941）と起動時の再開（#3942）。上限は [`EngineCore`] の設定を使う。
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn run_materialization_job(
        &self,
        job: &MaterializationJob,
    ) -> Result<MaterializationJobOutcome, JobFailure> {
        crate::interrupt::suppressed(|| self.run_materialization_job_inner(job))
    }

    /// 捨てる経路の後始末。印の（世代・版）が一致するときだけ比較つきで消して commit する（印の表だけを書き、表世代の
    /// bump も足跡も付けない）。印が無い・版が違うときは何も書かず txn を破棄する。
    fn discard_with_mark_removal(
        write_txn: crate::storage::GatedWriteTxn,
        job: &MaterializationJob,
        reason: JobDiscard,
    ) -> Result<MaterializationJobOutcome, JobFailure> {
        match remove_mark_if_matches_in_txn(&write_txn, &job.name, job.lineage, &job.context) {
            Ok(MarkCas::Applied) => {
                crate::recovery::commit_boundary::commit(write_txn)
                    .map_err(|_| JobFailure::Storage)?;
            }
            Ok(MarkCas::Absent | MarkCas::VersionMismatch) => drop(write_txn),
            Err(e) => return Err(read_failure(&e)),
        }
        Ok(MaterializationJobOutcome::Discarded(reason))
    }

    /// 名前 `name` の matview が実体化の対象にする注入済みの文脈（認証構成のテナントごとのセッション文脈）を返す。
    /// 注入集合が無ければ `None`（空の集合とは区別する）。件数が [`MAX_MATVIEW_CONTEXTS`] を超えれば
    /// `ContextLimit`。SCHEMA 配下（`#<id>.<name>`）は、`materialization_contexts_for` と同じく SCHEMA の所有テナントと
    /// 同じテナントの文脈だけに絞る（所有者は 1 回の走査で求める）。読めなければ `read_failure` の写像で失敗にする。
    /// ジョブの再確認 3・起動時の再開走査（#3942）・起動時の文脈の掃除（#3950）が同じ判定を共有する
    /// （どれか 1 者だけが緩むことを防ぐ唯一の述語）。
    pub(super) fn injected_contexts_for<S: crate::storage::read_source::ReadSource>(
        &self,
        src: &S,
        name: &str,
    ) -> Result<Option<Vec<&crate::policy::PolicyContext>>, JobFailure> {
        let Some(list) = &self.materialization_contexts else {
            return Ok(None);
        };
        if list.len() > MAX_MATVIEW_CONTEXTS {
            return Err(JobFailure::ContextLimit);
        }
        if !name.starts_with('#') {
            return Ok(Some(list.iter().collect()));
        }
        let owners = crate::catalog::namespace::schema_owner_tenants_in(src, name)
            .map_err(|e| read_failure(&e))?
            .unwrap_or_default();
        Ok(Some(
            list.iter()
                .filter(|c| owners.iter().any(|o| o == c.tenant_id()))
                .collect(),
        ))
    }

    /// 再確認 1〜3（書く write txn の中で読み直す）: 定義があり世代が一致する・`populated` が真・対象文脈が注入集合に
    /// 含まれる（完全一致で引く。SCHEMA 配下は所有テナントの生存も確かめる）。ジョブ本体と、起動時の再開走査
    /// （`matview_resume`。Issue #3942）が同じ判定を共有する。無効なら捨てる理由を返す（印の扱いは呼び出し元）。
    /// 注入集合が `None` のときは `ContextNotInjected`（再開走査は入口で注入なしを止めるので、全消去には使われない）。
    pub(super) fn recheck_definition_and_context<'a>(
        &'a self,
        write_txn: &crate::storage::GatedWriteTxn,
        name: &str,
        generation: u64,
        context: &ContextKey,
    ) -> Result<Recheck<'a>, JobFailure> {
        let invalid = |r| Ok(Recheck::Invalid(r));
        // 再確認 1: 定義があり、世代が一致する。
        let Some(def) = load_def_in_txn(write_txn, name).map_err(|e| read_failure(&e))? else {
            return invalid(JobDiscard::DefinitionMissing);
        };
        let Some(current) = read_lineage_in(&**write_txn, name).map_err(|e| read_failure(&e))?
        else {
            return invalid(JobDiscard::DefinitionMissing);
        };
        if current.generation != generation {
            return invalid(JobDiscard::GenerationMismatch);
        }
        // 再確認 2: `populated` が真。
        if !def.populated {
            return invalid(JobDiscard::NotPopulated);
        }
        // 再確認 3: 対象文脈が注入集合に含まれる（SCHEMA 配下は所有テナントの文脈だけ。共通のヘルパ）。
        let Some(list) = self.injected_contexts_for(&**write_txn, name)? else {
            return invalid(JobDiscard::ContextNotInjected);
        };
        let Some(ctx) = list
            .into_iter()
            .find(|c| ContextKey::from_context(c) == *context)
        else {
            return invalid(JobDiscard::ContextNotInjected);
        };
        Ok(Recheck::Valid { def, current, ctx })
    }

    fn run_materialization_job_inner(
        &self,
        job: &MaterializationJob,
    ) -> Result<MaterializationJobOutcome, JobFailure> {
        let name = job.name.as_str();
        // 譲る入口で取る（通常の書き込みの待機中は見送る）。待機上限の超過も同じスレッドの保持も失敗に数えない。
        let write_txn = match self.storage.begin_background_job_txn() {
            Ok(Some(t)) => t,
            Ok(None) | Err(StorageError::WriteTxnHeldByCurrentSession) => {
                return Err(JobFailure::Busy)
            }
            Err(_) => return Err(JobFailure::Storage),
        };
        let started = crate::interrupt::clock_now();
        let max_duration = self.materialization_job_limits.max_job_duration();
        let over_budget =
            || crate::interrupt::clock_now().saturating_duration_since(started) > max_duration;

        // 再確認 1〜3: 定義・世代・`populated`・注入集合（起動時の再開走査と共通のヘルパ）。
        let (def, current, ctx) = match self.recheck_definition_and_context(
            &write_txn,
            name,
            job.lineage.generation,
            &job.context,
        )? {
            Recheck::Valid { def, current, ctx } => (def, current, ctx),
            Recheck::Invalid(reason) => {
                return Self::discard_with_mark_removal(write_txn, job, reason);
            }
        };
        // 再確認 4: 版が一致する（不一致は印に触らない。打ち直された新しい版の印を消さない）。
        if current.version != job.lineage.version {
            return Ok(MaterializationJobOutcome::Discarded(
                JobDiscard::VersionMismatch,
            ));
        }
        // 印を点読みする（評価の TimeZone は印の値から取る）。
        let mark = match read_mark_in(&*write_txn, name, job.lineage.generation, &job.context)
            .map_err(|e| read_failure(&e))?
        {
            None => return Ok(MaterializationJobOutcome::Discarded(JobDiscard::MarkAbsent)),
            Some(m) if m.version != job.lineage.version => {
                return Ok(MaterializationJobOutcome::Discarded(
                    JobDiscard::VersionMismatch,
                ));
            }
            Some(m) => m,
        };
        // 実体のメタの版がジョブの版より新しければ書かない（新しい実体を古い版で上書きしない）。
        if context_entity_version_in(&*write_txn, name, &job.context)
            .map_err(|e| read_failure(&e))?
            .is_some_and(|v| v > job.lineage.version)
        {
            return Ok(MaterializationJobOutcome::Discarded(
                JobDiscard::EntityNewer,
            ));
        }
        // 旧レイアウトが帰属待ちなら、1 文脈だけ世代つきのメタを書くと他の全文脈の旧実体を読めなくする。
        if legacy_layout_pending_in(&*write_txn, name, job.lineage.generation)
            .map_err(|e| read_failure(&e))?
        {
            return Err(JobFailure::LegacyLayoutPending);
        }

        // 評価区間のスレッドローカルを専用スレッドの既定値（row_security on・ロール未束縛・UTC）に固定し、
        // 呼び出し元のスレッドの束縛を持ち込まない（RAII で戻る）。印の TimeZone で束縛するかは未決で、現状の意味論は変えない。
        let _row_security = crate::sql::policy_applicability::RowSecurityScope::enter(true, None);
        let _time_zone =
            crate::datetime::SessionTimeZoneScope::enter(crate::datetime::SessionTimeZone::utc());
        // 評価。呼び出し元のセッションは使わず、既定値に印の TimeZone だけを写す。
        let mut session = SessionState::default();
        session.set_time_zone(mark.time_zone);
        if !self
            .matview_columns_still_match(&session, &def)
            .map_err(|_| JobFailure::EvaluationFailed)?
        {
            return Err(JobFailure::ColumnsChanged);
        }
        let plan = self
            .matview_eval_plan(&def.body_sql)
            .map_err(|_| JobFailure::EvaluationFailed)?;
        let cap = plan
            .cap
            .min(self.materialization_job_limits.max_rows_per_context());
        self.check_matview_body_collations(&*write_txn, &plan.stmt)
            .map_err(|_| JobFailure::EvaluationFailed)?;
        // 評価の主体は、この文脈のテナントに記録された所有者（Issue #4665。REFRESH の実行者のテナントのロールを
        // 他テナントの文脈へ持ち込まない）。記録が無ければ上で固定したロール無しで評価する。所有者の `SELECT` の不足は
        // 評価の失敗と同じ扱いで、旧実体・印を変えない。
        let owner = matview_owner_in_txn(&*write_txn, ctx.tenant_id(), name)
            .map_err(|e| read_failure(&e))?;
        let subject = self
            .matview_body_subject_in_txn(
                &write_txn,
                ctx.tenant_id(),
                owner,
                session.time_zone(),
                &def,
                &plan.stmt,
                OwnerSelectCheck::Required { executor: None },
            )
            .map_err(|e| match e {
                SubjectError::Catalog(e) => read_failure(&e),
                SubjectError::Denied(_) => JobFailure::EvaluationFailed,
            })?;
        // 評価中も 1 試行の期限を効かせる（実行者の取り消しは抑止したまま、ジョブ専用の期限だけが確認点で効く）。
        // 期限は checked_add で作る（Duration::MAX 等で Instant が溢れても panic せず、期限なし扱いで評価する）。
        let run_eval = || {
            self.eval_matview_body_for(
                &*write_txn,
                ctx,
                &subject,
                &plan,
                &def.columns,
                EvalLimits {
                    cap,
                    interruptible: false,
                },
            )
        };
        let eval = match started.checked_add(max_duration) {
            Some(deadline) => crate::interrupt::with_job_deadline(deadline, run_eval),
            None => run_eval(),
        };
        let rows = match eval {
            Ok(rows) => rows,
            Err(_) if over_budget() => return Err(JobFailure::DurationExceeded),
            Err(_) => return Err(JobFailure::EvaluationFailed),
        };
        if over_budget() {
            return Err(JobFailure::DurationExceeded);
        }

        // 入れ替え・印の消し込み・commit 記録・表世代の bump を、同じ write txn で行う。
        replace_context_entity_in_txn(&write_txn, &def, ctx, &rows, cap, false)
            .map_err(|e| write_failure(&e))?;
        drop(rows);
        match remove_mark_if_matches_in_txn(&write_txn, name, job.lineage, &job.context) {
            Ok(MarkCas::Applied) => {}
            Ok(MarkCas::Absent | MarkCas::VersionMismatch) => return Err(JobFailure::Corrupt),
            Err(e) => return Err(read_failure(&e)),
        }
        crate::storage::commit_log::note_context_entity(&write_txn, name, ctx.tenant_id());
        bump_table_generation_in_txn(&write_txn, name).map_err(|_| JobFailure::Storage)?;
        if over_budget() {
            return Err(JobFailure::DurationExceeded);
        }
        crate::recovery::commit_boundary::commit(write_txn).map_err(|_| JobFailure::Storage)?;
        Ok(MaterializationJobOutcome::Materialized)
    }
}
