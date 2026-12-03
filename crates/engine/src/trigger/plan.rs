//! ROW・STATEMENT トリガの発火計画（TABLE-45・Issue #1723・#1724・#1725・#1726）。
//!
//! 書き込み txn 内でカタログを 1 回読み（文の開始時に同じ txn から決める。実行モデルの D5。txn の外で
//! 読むと並行 DDL との TOCTOU になる）、書き込みテナント自身の該当イベント（INSERT・UPDATE・DELETE）の
//! トリガを次の 2 つに分類する。
//!
//! - 該当イベントのトリガなし: 従来経路（`Ok(None)`）
//! - 1 件でもある（BEFORE／AFTER × ROW／STATEMENT の 4 群に分ける）: トリガ経路（`Ok(Some(plan))`。
//!   通過証が無ければ `0A000`）。文トリガしか無い表も従来経路へ落とさない（黙って発火しないのを防ぐ）
//!
//! TRUNCATE は文トリガだけで、[`plan_truncate`] が表ごとに分類する（Issue #1726）。
//!
//! 判定は書き込みテナントの scope のカタログだけで行い、他テナントのトリガ・行の有無に依存しない
//! （存在情報を応答の差に出さない）。呼び出し元は `tenant` の書き込み関数（INSERT・UPSERT・述語形・
//! id 指定形の UPDATE／DELETE・分割実行）。トリガを発火できない経路は [`guard_no_row_triggers`] で
//! 黙って飛ばさず `0A000` にする（実行モデルの D8）。

use super::runtime::TriggerRuntime;
use crate::catalog::trigger::{
    list_triggers_in_txn, TriggerDef, TriggerEvents, TriggerLevel, TriggerTiming,
};
use crate::catalog::{CatalogError, ReferentialAction, TableSchema};
use crate::sql::allowlist::SqlSurfaceError;
use crate::storage::change_log::CaptureWriteTxn as _;
use crate::tenant::TenantWriteError;

/// 発火対象のトリガ（4 群とも名前のバイト順）と、それを呼ぶ通過証。INSERT・UPDATE・DELETE で共通
/// （イベントごとに [`plan_row_triggers`] が絞り込む）。型名は ROW 時代のまま残す（Issue #1726 で
/// 文トリガの群を足した）。
pub(crate) struct RowTriggerPlan<'a> {
    pub(crate) runtime: &'a TriggerRuntime<'a>,
    /// BEFORE ROW（行ごとに書き込みの前に発火する。Issue #1723）。
    pub(crate) before: Vec<TriggerDef>,
    /// AFTER ROW（文の終わりに、書いた行ごとに発火する。Issue #1724）。
    pub(crate) after: Vec<TriggerDef>,
    /// BEFORE STATEMENT（対象の列挙より前に 1 回、対象 0 件でも発火する。Issue #1726）。
    pub(crate) before_stmt: Vec<TriggerDef>,
    /// AFTER STATEMENT（AFTER ROW の後に 1 回、対象 0 件でも発火する。Issue #1726）。
    pub(crate) after_stmt: Vec<TriggerDef>,
}

/// INSERT 経路が使う従来名（Issue #1723・#1724）。
pub(crate) type InsertTriggerPlan<'a> = RowTriggerPlan<'a>;

fn unsupported(detail: &str) -> TenantWriteError {
    TenantWriteError::TriggerFailed(SqlSurfaceError::FeatureNotSupported {
        detail: detail.to_string(),
    })
}

/// `tenant` の表 `table` の INSERT トリガを分類する。`runtime` が `None`（未結線の経路）で INSERT
/// トリガが 1 件でもあれば `0A000`。
pub(crate) fn plan_insert<'a>(
    write_txn: &redb::WriteTransaction,
    tenant: &str,
    table: &str,
    runtime: Option<&'a TriggerRuntime<'a>>,
) -> Result<Option<InsertTriggerPlan<'a>>, TenantWriteError> {
    plan_row_triggers(
        write_txn,
        tenant,
        table,
        TriggerEvents::INSERT,
        None,
        runtime,
    )
}

/// UPDATE の `SET` 対象列の集合（`UPDATE OF` の判定に使う。BEFORE トリガが書き換えた列は含めない。
/// 実行モデルの D7）。`schema` は列名を引くための対象表のスキーマ。
pub(crate) struct UpdateTarget<'a> {
    pub(crate) schema: &'a TableSchema,
    pub(crate) set_columns: &'a [usize],
}

/// `tenant` の表 `table` の `event`（`TriggerEvents::INSERT`・`UPDATE`・`DELETE` のいずれか）の
/// トリガを分類する。
///
/// - 該当イベントのトリガなし: `Ok(None)`（従来経路）
/// - ROW・STATEMENT の別を問わず該当トリガあり: 4 群に分けて `Ok(Some(plan))`
/// - `runtime` が `None`（未結線の経路）で該当トリガがある: `0A000`
/// - UPDATE で `UPDATE OF` を持つトリガは、`update` の SET 列と交差しなければ外す。列名を解決できなければ
///   fail-closed に `0A000`
///
/// UPDATE・DELETE では、親側の参照アクションが及ぶ子表（Issue #3284）も見る。
///
/// - `runtime` あり: 子表に該当イベントの ROW トリガがあれば、親に該当トリガが無くても 4 群とも空の
///   `Ok(Some(plan))` を返す（参照アクションが書き換える子行ごとの発火は `constraint` の
///   `referential_triggers` が担い、親は既存のトリガ経路〔`tenant/trigger_dml.rs`〕へ載せるため）。
///   子表に FOR EACH STATEMENT トリガがあれば `0A000`（RI 内部クエリごとの文トリガの回数を再現できない）
/// - `runtime` なし（未結線の経路）: 子表に該当トリガがあれば従来どおり `0A000`（実行モデルの D8）
pub(crate) fn plan_row_triggers<'a>(
    write_txn: &redb::WriteTransaction,
    tenant: &str,
    table: &str,
    event: u8,
    update: Option<&UpdateTarget<'_>>,
    runtime: Option<&'a TriggerRuntime<'a>>,
) -> Result<Option<RowTriggerPlan<'a>>, TenantWriteError> {
    // トリガが 1 件も無い環境では以降（子表の走査を含む）を一切行わない（従来経路・性能不変）。
    if !any_triggers_exist(write_txn)? {
        return Ok(None);
    }
    let mut children_fire = false;
    if event != TriggerEvents::INSERT {
        let is_delete = event == TriggerEvents::DELETE;
        if runtime.is_some() {
            children_fire = inspect_referential_children(write_txn, tenant, table, is_delete)?;
        } else {
            guard_referential_children(write_txn, tenant, table, is_delete)?;
        }
    }
    // 子表だけがトリガを持つとき、親の群が空の計画で既存のトリガ経路へ載せる。
    let child_only = |runtime: Option<&'a TriggerRuntime<'a>>| {
        runtime
            .filter(|_| children_fire)
            .map(|runtime| RowTriggerPlan {
                runtime,
                before: Vec::new(),
                after: Vec::new(),
                before_stmt: Vec::new(),
                after_stmt: Vec::new(),
            })
    };
    let all = list_triggers_in_txn(write_txn, tenant, table)?;
    let mut matching: Vec<TriggerDef> = all
        .into_iter()
        .filter(|t| t.events.contains(event))
        .collect();
    if matching.is_empty() {
        return Ok(child_only(runtime));
    }
    // INSTEAD OF はビューにだけ定義できる（定義の段で表は `42809`）。表の経路でこの状態が見えたら、黙って
    // AFTER 群へ振らず固定文言の `0A000` で拒否する（fail-closed。Issue #3193）。
    if matching
        .iter()
        .any(|t| t.timing == TriggerTiming::InsteadOf)
    {
        return Err(unsupported(
            "INSTEAD OF triggers are only supported on views",
        ));
    }
    let Some(runtime) = runtime else {
        return Err(unsupported(
            "triggers are not supported for this write path",
        ));
    };
    if event == TriggerEvents::UPDATE {
        matching = filter_update_of(matching, update)?;
    }
    let (row, stmt): (Vec<TriggerDef>, Vec<TriggerDef>) = matching
        .into_iter()
        .partition(|t| t.level == TriggerLevel::Row);
    let (before, after): (Vec<TriggerDef>, Vec<TriggerDef>) = row
        .into_iter()
        .partition(|t| t.timing == TriggerTiming::Before);
    let (mut before_stmt, mut after_stmt): (Vec<TriggerDef>, Vec<TriggerDef>) = stmt
        .into_iter()
        .partition(|t| t.timing == TriggerTiming::Before);
    // `MERGE`（Issue #3355）の第 3 段は既存の書き込み経路を句ごとに呼ぶため、文トリガは入口・出口で
    // 操作の種類ごとに 1 回だけ発火する。区間中の対象表（同じ深さ）の文トリガ群はここで空にする
    // （唯一の抑止点。入れ子の DML は深さが違うので抑止されない）。
    if crate::tenant::merge_triggers::suppresses(table) {
        before_stmt.clear();
        after_stmt.clear();
    }
    // `UPDATE OF` の絞り込みで全て外れたときだけ従来経路（4 群とも空）。
    if before.is_empty() && after.is_empty() && before_stmt.is_empty() && after_stmt.is_empty() {
        return Ok(child_only(Some(runtime)));
    }
    Ok(Some(RowTriggerPlan {
        runtime,
        before,
        after,
        before_stmt,
        after_stmt,
    }))
}

/// ビューへの INSTEAD OF ROW トリガの発火計画（名前のバイト順。Issue #3193）。
pub(crate) struct InsteadOfPlan<'a> {
    pub(crate) runtime: &'a TriggerRuntime<'a>,
    pub(crate) triggers: Vec<TriggerDef>,
}

/// `tenant` のビュー `view_key` の `event`（`TriggerEvents::INSERT`・`UPDATE`・`DELETE`）に該当する
/// INSTEAD OF ROW トリガを、書き込み txn の中で 1 回だけ読んで分類する（文の開始時に同じ txn から決める。
/// 実行モデルの D5）。該当なしは `Ok(None)`（従来の自動書き換え経路）。該当があり `runtime` が `None`
/// （未結線の経路）なら `0A000`。判定は書き込みテナント自身の scope のカタログだけで行い、他テナントの
/// 定義・行の有無に依存しない（存在情報を応答の差に出さない）。
pub(crate) fn plan_instead_of<'a>(
    write_txn: &redb::WriteTransaction,
    tenant: &str,
    view_key: &str,
    event: u8,
    runtime: Option<&'a TriggerRuntime<'a>>,
) -> Result<Option<InsteadOfPlan<'a>>, TenantWriteError> {
    if !any_triggers_exist(write_txn)? {
        return Ok(None);
    }
    let triggers: Vec<TriggerDef> = list_triggers_in_txn(write_txn, tenant, view_key)?
        .into_iter()
        .filter(|t| {
            t.timing == TriggerTiming::InsteadOf
                && t.level == TriggerLevel::Row
                && t.events.contains(event)
        })
        .collect();
    if triggers.is_empty() {
        return Ok(None);
    }
    let Some(runtime) = runtime else {
        return Err(unsupported(
            "triggers are not supported for this write path",
        ));
    };
    Ok(Some(InsteadOfPlan { runtime, triggers }))
}

/// 参照アクションが書き換える子表 `table` の `event`（`UPDATE` か `DELETE`）の ROW トリガを分類する
/// （Issue #3284。`constraint` の `referential_triggers` が子行ごとの発火の前に 1 回呼ぶ）。
///
/// 該当する ROW トリガが無い（`UPDATE OF` が `update` の列と交差しない場合を含む）ときは `Ok(None)`。
/// 文トリガは親の計画の段で拒否済みだが、取りこぼしても黙って飛ばさないよう、ここでも `0A000`。
/// 書き込みテナント自身の scope のカタログだけを見る（他テナントの定義は構造上引けない）。
pub(crate) fn plan_child_row_triggers<'a>(
    write_txn: &redb::WriteTransaction,
    tenant: &str,
    table: &str,
    event: u8,
    update: Option<&UpdateTarget<'_>>,
    runtime: &'a TriggerRuntime<'a>,
) -> Result<Option<RowTriggerPlan<'a>>, TenantWriteError> {
    let mut matching: Vec<TriggerDef> = list_triggers_in_txn(write_txn, tenant, table)?
        .into_iter()
        .filter(|t| t.events.contains(event))
        .collect();
    if matching.is_empty() {
        return Ok(None);
    }
    if event == TriggerEvents::UPDATE {
        matching = filter_update_of(matching, update)?;
    }
    if matching.iter().any(|t| t.level == TriggerLevel::Statement) {
        return Err(unsupported(STATEMENT_ON_REFERENTIAL_CHILD));
    }
    let (before, after): (Vec<TriggerDef>, Vec<TriggerDef>) = matching
        .into_iter()
        .partition(|t| t.timing == TriggerTiming::Before);
    if before.is_empty() && after.is_empty() {
        return Ok(None);
    }
    Ok(Some(RowTriggerPlan {
        runtime,
        before,
        after,
        before_stmt: Vec::new(),
        after_stmt: Vec::new(),
    }))
}

/// TRUNCATE の発火計画（表ごと。BEFORE／AFTER 別のトリガ。Issue #1726）。
pub(crate) struct TruncatePlan {
    /// BEFORE TRUNCATE（名前のバイト順）。
    pub(crate) before: Vec<TriggerDef>,
    /// AFTER TRUNCATE（名前のバイト順）。
    pub(crate) after: Vec<TriggerDef>,
}

impl TruncatePlan {
    /// 発火するトリガが 1 件も無いか。
    pub(crate) fn is_empty(&self) -> bool {
        self.before.is_empty() && self.after.is_empty()
    }
}

/// `tenant` の表 `table` の TRUNCATE トリガを分類する（書き込みテナントの scope のカタログだけを見る）。
/// 該当が無ければ空の計画。該当があり `runtime` が `None`（未結線の経路）なら `0A000`。TRUNCATE は
/// 文トリガだけ（行トリガは定義の段で拒否済み）。参照アクションは発火しないので子表は見ない。
pub(crate) fn plan_truncate(
    write_txn: &redb::WriteTransaction,
    tenant: &str,
    table: &str,
    runtime: Option<&TriggerRuntime>,
) -> Result<TruncatePlan, TenantWriteError> {
    let empty = TruncatePlan {
        before: Vec::new(),
        after: Vec::new(),
    };
    if !any_triggers_exist(write_txn)? {
        return Ok(empty);
    }
    let matching: Vec<TriggerDef> = list_triggers_in_txn(write_txn, tenant, table)?
        .into_iter()
        .filter(|t| t.events.contains(TriggerEvents::TRUNCATE))
        .collect();
    if matching.is_empty() {
        return Ok(empty);
    }
    if runtime.is_none() {
        return Err(unsupported(
            "triggers are not supported for this write path",
        ));
    }
    let (before, after): (Vec<TriggerDef>, Vec<TriggerDef>) = matching
        .into_iter()
        .partition(|t| t.timing == TriggerTiming::Before);
    Ok(TruncatePlan { before, after })
}

/// `UPDATE OF` を持つトリガを SET 列との交差で絞る。`update` が `None`（SET 列を知らない経路）で
/// `UPDATE OF` を持つトリガがあれば fail-closed に `0A000`。
fn filter_update_of(
    triggers: Vec<TriggerDef>,
    update: Option<&UpdateTarget<'_>>,
) -> Result<Vec<TriggerDef>, TenantWriteError> {
    let mut out = Vec::with_capacity(triggers.len());
    for t in triggers {
        if t.update_of.is_empty() {
            out.push(t);
            continue;
        }
        let Some(update) = update else {
            return Err(unsupported("UPDATE OF triggers are not supported here"));
        };
        let mut hit = false;
        for name in &t.update_of {
            let Some(idx) = update.schema.columns.iter().position(|c| &c.name == name) else {
                return Err(unsupported("UPDATE OF column cannot be resolved"));
            };
            if update.set_columns.contains(&idx) {
                hit = true;
            }
        }
        if hit {
            out.push(t);
        }
    }
    Ok(out)
}

/// 分割実行 DML（Issue #3283）が、該当イベントの文トリガ（BEFORE／AFTER STATEMENT）を持つ表を固定文言の
/// `0A000` で拒否するための検査。「文につき 1 回・全行の前後」は、チャンクごとに commit し再開もある
/// 非原子実行では保証できない（毎チャンク発火か初回・最終のみかが再開・取消・上限停止で曖昧になる）ため、
/// 黙って飛ばさず拒否する（実行モデルの D8）。行トリガだけの計画は通す。
pub(crate) fn reject_statement_triggers(plan: &RowTriggerPlan<'_>) -> Result<(), TenantWriteError> {
    if plan.before_stmt.is_empty() && plan.after_stmt.is_empty() {
        return Ok(());
    }
    Err(unsupported(
        "statement triggers are not supported for partitioned DML",
    ))
}

/// 任意のイベント集合（`events_mask`）に該当するトリガ（行・文を問わない）が表にあれば `0A000`。
/// 分割実行 DML・NoSQL・UPSERT など、トリガを発火できない経路が黙って飛ばさないための検査
/// （カタログだけを見る。他テナントの定義は構造上引けない）。
pub(crate) fn guard_no_row_triggers(
    write_txn: &redb::WriteTransaction,
    tenant: &str,
    table: &str,
    events_mask: u8,
) -> Result<(), TenantWriteError> {
    if !any_triggers_exist(write_txn)? {
        return Ok(());
    }
    let hit = list_triggers_in_txn(write_txn, tenant, table)?
        .iter()
        .any(|t| t.events.bits() & events_mask != 0);
    if hit {
        return Err(unsupported(
            "triggers are not supported for this write path",
        ));
    }
    Ok(())
}

/// UPDATE／DELETE を、トリガの結線が無い経路（NoSQL・RETURNING 付き・分割実行など）から行うときの検査。
/// 対象表の該当イベントのトリガ（行・文）と、参照アクションが及ぶ子表のトリガのどちらかがあれば `0A000`。
pub(crate) fn guard_unwired_dml(
    write_txn: &redb::WriteTransaction,
    tenant: &str,
    table: &str,
    is_delete: bool,
) -> Result<(), TenantWriteError> {
    let mask = if is_delete {
        TriggerEvents::DELETE
    } else {
        TriggerEvents::UPDATE
    };
    guard_no_row_triggers(write_txn, tenant, table, mask)?;
    if any_triggers_exist(write_txn)? {
        guard_referential_children(write_txn, tenant, table, is_delete)?;
    }
    Ok(())
}

/// トリガ表に 1 件でも定義があるか（全テナント。有無の判定だけで中身は読まない）。
pub(crate) fn any_triggers_exist(
    write_txn: &redb::WriteTransaction,
) -> Result<bool, TenantWriteError> {
    use redb::ReadableTableMetadata;
    let table = match write_txn.open_table_logged(crate::catalog::trigger::TRIGGERS_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(false),
        Err(e) => return Err(TenantWriteError::from(CatalogError::from(e))),
    };
    let len = table
        .len()
        .map_err(|e| TenantWriteError::from(CatalogError::from(e)))?;
    Ok(len > 0)
}

/// 子表に FOR EACH STATEMENT トリガがあるときの固定文言（値・表名を含めない）。
const STATEMENT_ON_REFERENTIAL_CHILD: &str =
    "statement-level triggers on tables affected by referential actions are not supported";

/// 子表に該当イベントのトリガがあるときの固定文言（未結線の経路）。
const TRIGGER_ON_REFERENTIAL_CHILD: &str =
    "triggers on tables affected by referential actions are not supported";

/// 参照アクションが及ぶ子表の走査の判定方式。
#[derive(Clone, Copy, PartialEq, Eq)]
enum ChildWalk {
    /// 未結線の経路: 該当イベントのトリガ（行・文）が 1 件でもあれば `0A000`。
    RejectAny,
    /// 結線済みの経路: ROW トリガの有無を返し、FOR EACH STATEMENT トリガは `0A000`。
    FireRow,
}

/// 参照アクション（CASCADE・SET NULL・SET DEFAULT）が及ぶ子表を、カタログの FK 宣言だけから再帰的に
/// たどり、該当イベントのトリガがある子表を `mode` に応じて扱う（実行モデルの D8・Issue #3284）。
/// 訪問済み集合で循環を断つ。過大近似（実際には書き換わらない行も含む）で、拒否側に倒す。
/// 戻り値は子表に該当イベントの ROW トリガがあったか（`FireRow` のみ意味を持つ）。
fn walk_referential_children(
    write_txn: &redb::WriteTransaction,
    tenant: &str,
    table: &str,
    is_delete: bool,
    mode: ChildWalk,
    interruptible: bool,
) -> Result<bool, TenantWriteError> {
    let mut found_row = false;
    let mut visited: Vec<(String, bool)> = vec![(table.to_string(), is_delete)];
    let mut stack: Vec<(String, bool)> = vec![(table.to_string(), is_delete)];
    while let Some((parent, delete)) = stack.pop() {
        // 間引き付きの中断確認を入れる経路（DDL 済みの Tx のトリガ判定と、Issue #3737 で結線した実行本体の子表走査）。
        // 走査は台帳・行の書き込みより前なので、中断（`57014`）でも部分適用は残らない。
        let children = if interruptible {
            crate::interrupt::check_reason_at("trigger_walk").map_err(|reason| {
                TenantWriteError::TriggerFailed(SqlSurfaceError::QueryCanceled { reason })
            })?;
            crate::catalog::referencing_foreign_keys_interruptible_in_txn(write_txn, &parent)
                .map_err(|e| match e {
                    // 中断は `57014` のまま運ぶ。ほかのカタログのエラー（上限超過など）は `22000` の行不正へ化けさせず、
                    // 表の参照用の既存の写像で返す。
                    CatalogError::Interrupted(reason) => {
                        TenantWriteError::TriggerFailed(SqlSurfaceError::QueryCanceled { reason })
                    }
                    // 実行本体（`FireRow`）は従来どおり `From<CatalogError>` の写像のまま（SQLSTATE を変えない）。
                    other if mode == ChildWalk::FireRow => TenantWriteError::from(other),
                    other => {
                        TenantWriteError::TriggerFailed(crate::catalog::table_lookup_error(other))
                    }
                })?
        } else {
            crate::catalog::referencing_foreign_keys_in_txn(write_txn, &parent)?
        };
        for (child_schema, fk) in children {
            let action = if delete {
                fk.on_delete()
            } else {
                fk.on_update()
            };
            let child_delete = match action {
                ReferentialAction::NoAction => continue,
                ReferentialAction::Cascade => delete,
                ReferentialAction::SetNull | ReferentialAction::SetDefault => false,
            };
            let event = if child_delete {
                TriggerEvents::DELETE
            } else {
                TriggerEvents::UPDATE
            };
            let child = child_schema.name.clone();
            // 対象表自身（自己参照 FK）も子表として数える。
            for t in list_triggers_in_txn(write_txn, tenant, &child)?
                .iter()
                .filter(|t| t.events.contains(event))
            {
                match mode {
                    ChildWalk::RejectAny => {
                        return Err(unsupported(TRIGGER_ON_REFERENTIAL_CHILD));
                    }
                    ChildWalk::FireRow if t.level == TriggerLevel::Statement => {
                        return Err(unsupported(STATEMENT_ON_REFERENTIAL_CHILD));
                    }
                    ChildWalk::FireRow => found_row = true,
                }
            }
            let key = (child, child_delete);
            if !visited.contains(&key) {
                visited.push(key.clone());
                stack.push(key);
            }
        }
    }
    Ok(found_row)
}

/// 分割実行 DML（チャンクごとに commit する非原子実行）向けの入口。参照アクションが及ぶ子表に該当
/// イベントのトリガがあれば `0A000`（子トリガの副作用がチャンク commit で文の途中に永続化され、再開で
/// 再発火・欠落しうるため結線しない。Issue #3284 の対象外）。`event` は `UPDATE` か `DELETE`。
pub(crate) fn reject_referential_child_triggers(
    write_txn: &redb::WriteTransaction,
    tenant: &str,
    table: &str,
    event: u8,
) -> Result<(), TenantWriteError> {
    if !any_triggers_exist(write_txn)? {
        return Ok(());
    }
    guard_referential_children(write_txn, tenant, table, event == TriggerEvents::DELETE)
}

/// [`reject_referential_child_triggers`] の、走査に間引き付きの中断確認（`57014`）を入れた版（Issue #3546。
/// DDL 済みの Tx の最上位の `UPDATE`・`DELETE` が子表のトリガを発火しうるかの事前判定だけが使う。既存の経路は変えない）。
/// 非テストの呼び出し元は Issue #3981 で無くなった（`catalog/dependency.rs` の単体テストだけが使う。撤去は Issue #3983）。
#[cfg(test)]
pub(crate) fn reject_referential_child_triggers_interruptible(
    write_txn: &redb::WriteTransaction,
    tenant: &str,
    table: &str,
    event: u8,
) -> Result<(), TenantWriteError> {
    if !any_triggers_exist(write_txn)? {
        return Ok(());
    }
    walk_referential_children(
        write_txn,
        tenant,
        table,
        event == TriggerEvents::DELETE,
        ChildWalk::RejectAny,
        true,
    )
    .map(|_| ())
}

/// 未結線の経路（`runtime` なし・[`guard_unwired_dml`]）向け。子表に該当イベントのトリガがあれば `0A000`
/// （子表の行は参照アクション内で書き換わりトリガが発火しないため、黙って飛ばさない）。
fn guard_referential_children(
    write_txn: &redb::WriteTransaction,
    tenant: &str,
    table: &str,
    is_delete: bool,
) -> Result<(), TenantWriteError> {
    walk_referential_children(
        write_txn,
        tenant,
        table,
        is_delete,
        ChildWalk::RejectAny,
        false,
    )
    .map(|_| ())
}

/// 結線済みの経路向け。子表に該当イベントの ROW トリガがあれば `true`（`constraint` が子行ごとに発火する）。
/// 子表に FOR EACH STATEMENT トリガがあれば、固定文言の `0A000`。
fn inspect_referential_children(
    write_txn: &redb::WriteTransaction,
    tenant: &str,
    table: &str,
    is_delete: bool,
) -> Result<bool, TenantWriteError> {
    walk_referential_children(
        write_txn,
        tenant,
        table,
        is_delete,
        ChildWalk::FireRow,
        true,
    )
}
