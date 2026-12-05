//! UPDATE の束縛中に NOT NULL 検査を後回しにするかの判定（Issue #4019・SQL-80 のポインタ。親: #3699）。
//!
//! 責務境界: `core.rs`（SQL 表層・NoSQL 表層の UPDATE 実行入口）・`core/explain_dml.rs`・
//! `core/plpgsql_trigger_host.rs`（トリガ本体の UPDATE）が、`bind_*` を呼ぶ直前にここへ問い合わせ、
//! 返ったガードを束縛区間だけ保持する。判定そのもの（BEFORE の UPDATE 行トリガが NEW を書き換え得るか）は
//! 純関数 [`update_triggers_defer_not_null`] が担い、トリガ定義をどこから読むかは呼び出し元が
//! [`DeferTriggerSource`] で明示する。
//!
//! 読み取り元の契約: 呼び出し元は「その文の束縛が表スキーマを読む元」と同じ読み取り元を渡す。
//! 明示 Tx（`WriteTarget::InTxn`）は共有 write txn、autocommit は確定済みカタログ。これにより束縛・
//! 発火計画（`trigger::plan::plan_row_triggers` が write txn から読む）・延期判定が同じトリガ集合を見て、
//! DDL を積んだ Tx でも `23502` と `UPDATE 0` の差から行の存在が漏れない（Issue #1725・#1726 の再発防止）。
//! autocommit と DDL を積んでいない Tx では、single-writer の write txn のトリガ集合は確定済みと等しいので
//! 結果は変わらない。
//!
//! fail-closed: 読み取りに失敗したら「延期しない」（束縛時に検査する）側へ倒す。別の読み取り元への
//! フォールバックは作らない。最終 NEW の NOT NULL 検査は実行器側に残る（多層防御）。
//!
//! 世代キャッシュ（V4）: どの読み口も世代を鍵にするキャッシュを経ない（redb の表を直接開く）。
//! write txn の内容をキャッシュへ載せない。
//!
//! テナント境界: 読むのは `ctx.tenant_id()` の scope だけで、キー `(table_key, scope, name)` の構造上
//! 他テナントの定義は引けない。`storage.list_triggers` が掛ける入力検証は、ここでは解決済みスキーマの
//! 表名しか渡さないため write txn 側の読み口（発火計画と同じ）にそろえて省く。

use super::EngineCore;
use crate::catalog::trigger::{TriggerDef, TriggerEvents, TriggerLevel, TriggerTiming};
use crate::policy::PolicyContext;
use crate::sql::set_expr::DeferNotNullBindScope;
use crate::tenant::WriteTarget;
use crate::trigger::write_handle::TriggerWriteHandle;

/// 延期判定がトリガ定義を読む元。呼び出し元が束縛の読み取り元に合わせて選ぶ。
pub(super) enum DeferTriggerSource<'a> {
    /// 確定済みカタログ（autocommit の束縛と同じ読み取り元）。
    Committed,
    /// 共有 write txn（明示 Tx の束縛・発火計画と同じ読み取り元）。
    WriteTxn(&'a redb::WriteTransaction),
    /// トリガ本体の窓口（外側の write txn。raw な write txn を出さない契約のため窓口経由で読む）。
    TriggerHandle(&'a TriggerWriteHandle<'a>),
}

impl<'a> DeferTriggerSource<'a> {
    /// 書き込み先に合わせた読み取り元（`InTxn` は write txn、`Autocommit` は確定済み）。
    pub(super) fn from_target(target: &'a WriteTarget<'_>) -> Self {
        match target {
            WriteTarget::InTxn(w) => Self::WriteTxn(w),
            WriteTarget::Autocommit(_) => Self::Committed,
        }
    }
}

impl<'a> DeferTriggerSource<'a> {
    /// `EXPLAIN` の束縛が使う `schema_txn`（`Some` は write txn、`None` は確定済み）に合わせた読み取り元。
    pub(super) fn from_schema_txn(schema_txn: Option<&'a redb::WriteTransaction>) -> Self {
        match schema_txn {
            Some(w) => Self::WriteTxn(w),
            None => Self::Committed,
        }
    }
}

/// `triggers` のうち、BEFORE の UPDATE 行トリガが `set_columns` の UPDATE で発火し得るものがあるか。
/// 文トリガは NEW を書き換えられないので数えない（延期すると `23502` と `UPDATE 0` の差で行の存在を
/// 漏らす。Issue #1726）。`UPDATE OF` 付きは SET 列（`DEFAULT` 指定列を含む）と交差するときだけ数える
/// （`trigger::plan` の `filter_update_of` と同じ規則）。
pub(super) fn update_triggers_defer_not_null(
    triggers: &[TriggerDef],
    set_columns: &[&str],
) -> bool {
    triggers.iter().any(|t| {
        t.timing == TriggerTiming::Before
            && t.level == TriggerLevel::Row
            && t.events.contains(TriggerEvents::UPDATE)
            && (t.update_of.is_empty()
                || t.update_of
                    .iter()
                    .any(|c| set_columns.contains(&c.as_str())))
    })
}

impl EngineCore {
    /// UPDATE の束縛区間（`bind_*` 呼び出しの範囲だけ）で NOT NULL 検査を後回しにするガードを返す。
    /// 対象表に BEFORE の UPDATE 行トリガ（NEW を書き換え得る）があるときだけで、AFTER のみ・文のみの
    /// トリガ・トリガ無しは従来どおり束縛時に `23502` を返す（Issue #1725）。`table` は束縛に渡す
    /// スキーマの表名、`source` は束縛と同じ読み取り元（本モジュールの doc 参照）。
    /// 読み取りの失敗は `None`（延期しない。fail-closed）。
    pub(super) fn defer_not_null_scope_for_update(
        &self,
        ctx: &PolicyContext,
        source: DeferTriggerSource<'_>,
        table: &str,
        set_columns: &[&str],
    ) -> Option<DeferNotNullBindScope> {
        let scope = ctx.tenant_id();
        let triggers = match source {
            DeferTriggerSource::Committed => self.storage.list_triggers(scope, table).ok()?,
            DeferTriggerSource::WriteTxn(w) => {
                crate::catalog::trigger::list_triggers_in_txn(w, scope, table).ok()?
            }
            DeferTriggerSource::TriggerHandle(handle) => handle
                .with_read_source(|src| {
                    crate::catalog::trigger::list_triggers_in_source(src, scope, table).map_err(
                        |_| crate::sql::allowlist::SqlSurfaceError::Internal {
                            detail: "failed to list triggers".to_string(),
                        },
                    )
                })
                .ok()?,
        };
        update_triggers_defer_not_null(&triggers, set_columns)
            .then(|| DeferNotNullBindScope::enter(table))
    }
}
