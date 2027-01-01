//! 書き込み系の文（INSERT／UPDATE／DELETE／UPSERT／TRUNCATE とそのビュー・データ変更 CTE・
//! `EXPLAIN ... PARTITIONED`）の表単位権限検査（SQL-40・RLS-12・SQL-19・SQL-22。
//! 設計は `docs/design/role-privilege-model.md` §17、経路一覧は `docs/design/privilege-check-paths.md`）。
//!
//! 検証済みの文から「書き込み先 relation とその必要ビット」を分類し（[`classify_write`]）、読み取り側の relation
//! （INSERT ... SELECT の元・UPDATE ... FROM・サブクエリ等）に SELECT を課して共通ゲート [`super::check`] へ渡す。
//! 判定そのものは `privilege_gate.rs`、ACL 照会は [`super::read::require_relations_bits`] に一本化する。
//! 呼び出し元: `core::EngineCore::parse_tokens_gated`、`core/temp_route` の拡張クエリ、分割実行 DML の
//! チャンクごとの再判定（[`RelationPrivilegeRecheck`]）と TRUNCATE の CASCADE 閉包の再判定。
//!
//! - 現在ロール未束縛のセッションは、トークン走査も ACL の照会もしない。所有者相当のセッションは、ビューの本文だけを判定する。
//! - 列単位の付与（`columns.rs`）: `INSERT`／`UPDATE` は列リスト・`SET` 対象の列への付与で、`SELECT` は名指しする列
//!   （上位近似）への付与で満たせる。精密化するのは単一 relation の `INSERT ... VALUES`・述語形／`id` 指定形の
//!   `UPDATE`／`DELETE` だけで、それ以外（`ON CONFLICT` の `UPDATE`・`INSERT ... SELECT`・`UPDATE ... FROM`・
//!   データ変更 CTE・`PARTITIONED`・EXPLAIN 形）は全列を要求する。`DELETE`・`TRUNCATE` は常に表単位。
//! - 判別できない式（SET 右辺の式・ON CONFLICT 句）は SELECT を要求する側（厳しい側）に倒す。
//! - ビューへの DML は、利用者にはビュー自身の権限を求め、本文の表には同じ権限をビューの所有者に求める（[`super::view_body`]）。
//! - `SHOW`／`CANCEL PARTITIONED DML`（ジョブ表だけを触り利用者の行に触れない）、一時表だけを対象にする文
//!   （セッションの所有物）は対象外。`COPY` は `copy.rs`、`LOCK` は `lock.rs`（実行時に占有の前後で判定する）。
//! - エラーは固定文言の `42501`。表名・ロール ID・テナントを含めない。

use crate::catalog::privilege::{
    PRIV_DELETE, PRIV_INSERT, PRIV_SELECT, PRIV_TRUNCATE, PRIV_UPDATE,
};
use crate::core::ParsedSql;
use crate::sql::allowlist::{
    ConflictTargetSpec, DeleteStatement, OnConflictAction, OnConflictClause, SetValue,
    SqlSurfaceError, ValidatedInsert, ValidatedUpdateForm,
};
use crate::sql::cte::DmlStatement;
use crate::sql::cursor::CursorStatement;
use crate::sql::explain_analyze::ExplainAnalyzeDmlTarget;
use crate::sql::explain_dml::ExplainDml;
use crate::sql::lexer::Token;
use crate::sql::mode::SessionState;
use crate::sql::temp_catalog::ExpandedView;
use crate::sql::view_write_dispatch::ViewWriteCommand;
use crate::storage::read_source::ReadSource;
use crate::storage::Storage;
use std::sync::Arc;

use super::columns::{ColumnSpec, Want};
use super::read::{
    evaluate_in_txn, gate_relation_names, read_wants, require_expanded_relations,
    require_relations_bits, settled_without_acl, GateTokens, ParsedScope, ReadRequirement,
};
use super::writer_recheck::{
    AfterWriter, Evaluated, NotNeeded, PreparedDemand, RecordedRequirement,
};
use super::Principal;

/// 文の書き込み側の要求。`targets` は書き込み先 relation（キー）と必要ビット。文が参照する他の relation
/// には SELECT を課す（トークン走査で得た参照から `targets` を 1 回ずつ差し引いた残り）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct WriteRequirement {
    pub(crate) targets: Vec<(String, u16)>,
    /// `targets` と同じ並びの列の仕様（短ければ残りは全列）。
    specs: Vec<TargetSpec>,
    /// ビューへ書く文のコマンド（`INSTEAD OF` のトリガーへ振り分けうる文だけ。対象は 1 つ）。
    command: Option<ViewWriteCommand>,
}

/// 書き込み先 1 件の、ビットごとの列の仕様。既定は全列（判別できない形の厳しい側）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct TargetSpec {
    insert: ColumnSpec,
    update: ColumnSpec,
    select: ColumnSpec,
}

impl Default for TargetSpec {
    fn default() -> Self {
        Self {
            insert: ColumnSpec::All,
            update: ColumnSpec::All,
            select: ColumnSpec::All,
        }
    }
}

impl WriteRequirement {
    fn one(table: &str, bits: u16) -> Self {
        Self {
            targets: vec![(table.to_string(), bits)],
            specs: Vec::new(),
            command: None,
        }
    }

    fn with_spec(mut self, spec: TargetSpec) -> Self {
        self.specs = vec![spec];
        self
    }

    /// `INSTEAD OF` のトリガーへ振り分けうる、ビューへの `command` の文にする。
    fn dispatched(mut self, command: ViewWriteCommand) -> Self {
        self.command = Some(command);
        self
    }

    /// 本ゲートの対象外（書き込み先を持たない）か。
    pub(crate) fn is_not_applicable(&self) -> bool {
        self.targets.is_empty()
    }

    /// 全 target のビットの和（ACL 非依存の主体の一括判定に使う）。
    fn all_bits(&self) -> u16 {
        self.targets.iter().fold(0, |a, (_, b)| a | b)
    }
}

/// `ON CONFLICT` 句が足す必要ビット。`DO UPDATE` は UPDATE と、衝突対象・SET 式・条件が読む列のための
/// SELECT。`DO NOTHING` は衝突対象を明示したときだけ推論に使う列のため SELECT を足す（厳しい側）。
fn on_conflict_bits(oc: Option<&OnConflictClause>) -> u16 {
    match oc {
        None => 0,
        Some(c) => match &c.action {
            OnConflictAction::DoUpdate { .. } => PRIV_UPDATE | PRIV_SELECT,
            OnConflictAction::DoNothing => match c.target {
                ConflictTargetSpec::Omitted => 0,
                ConflictTargetSpec::Columns(_) | ConflictTargetSpec::Constraint(_) => PRIV_SELECT,
            },
        },
    }
}

/// 単一行／複数行 `INSERT ... VALUES` の列の仕様。列リストがあればその列、無ければ全列。`ON CONFLICT` の
/// `UPDATE` は全列。`RETURNING`・衝突対象が読む列は、列リストの宣言位置を除いたトークンから集める。
fn insert_spec(v: &ValidatedInsert) -> TargetSpec {
    // `ON CONFLICT ON CONSTRAINT <name>` は制約名しかトークンに現れず、制約の対象列を SELECT 要求へ
    // 上位近似できない（衝突判定が未許可列の値を読む）。fail-closed で SELECT を全列に倒す。
    let constraint_target = v
        .on_conflict
        .as_ref()
        .is_some_and(|c| matches!(c.target, ConflictTargetSpec::Constraint(_)));
    TargetSpec {
        insert: if v.columns_omitted || v.columns.is_empty() {
            ColumnSpec::All
        } else {
            ColumnSpec::Names(v.columns.clone())
        },
        update: ColumnSpec::All,
        select: if constraint_target {
            ColumnSpec::All
        } else {
            ColumnSpec::ScanExcludingWrites
        },
    }
}

/// `UPDATE` の列の仕様。`SET` 対象の列に UPDATE、読む列（`WHERE`・`RETURNING`・右辺）に SELECT。
/// `PARTITIONED` はチャンクごとの再判定（全列）と揃えるため全列。
fn update_spec(u: &ValidatedUpdateForm) -> TargetSpec {
    match u {
        ValidatedUpdateForm::Single(v) => TargetSpec {
            insert: ColumnSpec::All,
            update: ColumnSpec::Names(v.assignments.iter().map(|(c, _)| c.clone()).collect()),
            select: ColumnSpec::ScanExcludingWrites,
        },
        ValidatedUpdateForm::Predicate(v) if v.partitioned.is_none() => TargetSpec {
            insert: ColumnSpec::All,
            update: ColumnSpec::Names(v.assignments.iter().map(|(c, _)| c.clone()).collect()),
            select: ColumnSpec::ScanExcludingWrites,
        },
        ValidatedUpdateForm::Predicate(_) => TargetSpec::default(),
    }
}

/// `DELETE` の列の仕様。`DELETE` 自体は表単位で、`WHERE`・`RETURNING` が読む列に SELECT。
fn delete_spec(d: &DeleteStatement) -> TargetSpec {
    match d {
        DeleteStatement::SingleRow(_) => TargetSpec {
            select: ColumnSpec::Scan,
            ..TargetSpec::default()
        },
        DeleteStatement::Predicate(v) if v.partitioned.is_none() => TargetSpec {
            select: ColumnSpec::Scan,
            ..TargetSpec::default()
        },
        DeleteStatement::Predicate(_) => TargetSpec::default(),
    }
}

/// `INSERT ... VALUES` の対象に課すビット。
pub(crate) fn insert_bits(v: &ValidatedInsert) -> u16 {
    let mut b = PRIV_INSERT | on_conflict_bits(v.on_conflict.as_ref());
    if v.returning.is_some() {
        b |= PRIV_SELECT;
    }
    b
}

/// SET 右辺が行の列を読まない（リテラル・DEFAULT）か。式は列を読みうるので SELECT 側に倒す。
fn sets_are_literal(assignments: &[(String, SetValue)]) -> bool {
    assignments
        .iter()
        .all(|(_, v)| matches!(v, SetValue::Literal(_) | SetValue::Default))
}

/// `UPDATE` の対象と、対象に課すビット。
pub(crate) fn update_form_bits(u: &ValidatedUpdateForm) -> (String, u16) {
    match u {
        // `WHERE id = ...` は列を読む。
        ValidatedUpdateForm::Single(v) => (v.table_name.clone(), PRIV_UPDATE | PRIV_SELECT),
        ValidatedUpdateForm::Predicate(v) => {
            let mut b = PRIV_UPDATE;
            if !v.where_predicates.is_empty()
                || v.returning.is_some()
                || !sets_are_literal(&v.assignments)
            {
                b |= PRIV_SELECT;
            }
            (v.table_name.clone(), b)
        }
    }
}

/// `DELETE` の対象と、対象に課すビット。
pub(crate) fn delete_form_bits(d: &DeleteStatement) -> (String, u16) {
    match d {
        DeleteStatement::SingleRow(v) => (v.table_name.clone(), PRIV_DELETE | PRIV_SELECT),
        DeleteStatement::Predicate(v) => {
            let mut b = PRIV_DELETE;
            if !v.where_predicates.is_empty() || v.returning.is_some() {
                b |= PRIV_SELECT;
            }
            (v.table_name.clone(), b)
        }
    }
}

fn dml_statement_bits(s: &DmlStatement) -> (String, u16) {
    match s {
        DmlStatement::Insert(v) => (v.table_name.clone(), insert_bits(v)),
        DmlStatement::Update(u) => update_form_bits(u),
        DmlStatement::Delete(d) => delete_form_bits(d),
    }
}

/// 述語形 `UPDATE ... PARTITIONED` の必要ビット（チャンクごとの再判定が使う。文の入口の判定と同じ値）。
pub(crate) fn partitioned_update_bits(u: &crate::sql::allowlist::ValidatedPredicateUpdate) -> u16 {
    update_form_bits(&ValidatedUpdateForm::Predicate(u.clone())).1
}

/// 述語形 `DELETE ... PARTITIONED` の必要ビット。[`partitioned_update_bits`] と同じ位置付け。
pub(crate) fn partitioned_delete_bits(d: &crate::sql::allowlist::ValidatedPredicateDelete) -> u16 {
    delete_form_bits(&DeleteStatement::Predicate(d.clone())).1
}

/// `INSERT ... SELECT` の対象表に課すビット（`INSERT`、`ON CONFLICT` の分、`RETURNING` の `SELECT`）。
fn insert_select_bits(v: &crate::sql::allowlist::ValidatedInsertSelect) -> u16 {
    let mut b = PRIV_INSERT | on_conflict_bits(v.on_conflict.as_ref());
    if v.returning.is_some() {
        b |= PRIV_SELECT;
    }
    b
}

/// `MERGE` の対象表に課す権限ビット。WHEN 句に現れた操作の和（INSERT／UPDATE／DELETE。`DO NOTHING` は
/// 足さない）に SELECT を加える。非 EXPLAIN の `MERGE` と `EXPLAIN [ANALYZE] MERGE` が同じ関数を使い、
/// EXPLAIN を権限の抜け道にしない（SQL-40・Issue #3357）。
pub(crate) fn merge_bits(v: &crate::sql::allowlist::ValidatedMerge) -> u16 {
    v.when_clauses
        .iter()
        .fold(PRIV_SELECT, |acc, w| match &w.action {
            crate::sql::allowlist::MergeAction::Update { .. } => acc | PRIV_UPDATE,
            crate::sql::allowlist::MergeAction::Delete => acc | PRIV_DELETE,
            crate::sql::allowlist::MergeAction::Insert { .. } => acc | PRIV_INSERT,
            crate::sql::allowlist::MergeAction::DoNothing => acc,
        })
}

/// 検証済みの文を書き込みの要求に分類する。ワイルドカード腕を置かない網羅 `match` で、`ParsedSql` に
/// variant が足されたときに分類の更新（書き込みか否か）をコンパイラが強制する。
pub(crate) fn classify_write(parsed: &ParsedSql) -> WriteRequirement {
    use crate::sql::partitioned::PartitionedControl;
    let na = WriteRequirement::default;
    match parsed {
        ParsedSql::Insert(v) => {
            WriteRequirement::one(&v.table_name, insert_bits(v)).with_spec(insert_spec(v))
        }
        ParsedSql::InsertSelect(v) => WriteRequirement::one(&v.table_name, insert_select_bits(v)),
        // Issue #2051: `EXPLAIN INSERT` は通常の `INSERT` と同じビットを課す（実行しなくても、
        // 権限の無い主体に計画を見せない）。
        ParsedSql::ExplainInsert(t) => match &**t {
            crate::sql::insert_explain::ExplainInsertTarget::Values(v) => {
                WriteRequirement::one(&v.table_name, insert_bits(v))
            }
            crate::sql::insert_explain::ExplainInsertTarget::Select { insert, .. } => {
                WriteRequirement::one(insert.table_name(), insert_select_bits(insert))
            }
        },
        ParsedSql::Update(u) => {
            let (t, b) = update_form_bits(u);
            WriteRequirement::one(&t, b).with_spec(update_spec(u))
        }
        ParsedSql::Delete(d) => {
            let (t, b) = delete_form_bits(d);
            WriteRequirement::one(&t, b).with_spec(delete_spec(d))
        }
        ParsedSql::UpdateFrom(v) => {
            WriteRequirement::one(v.target.table(), PRIV_UPDATE | PRIV_SELECT)
        }
        ParsedSql::DeleteUsing(v) => {
            WriteRequirement::one(v.target.table(), PRIV_DELETE | PRIV_SELECT)
        }
        // SQL-79・Issue #3351: 対象表に、WHEN 句に現れた操作の和（INSERT／UPDATE／DELETE）と SELECT を課す
        // （`DO NOTHING` は操作ビットを足さない）。実行が `0A000` の間も権限の無い主体は `42501` で止め、
        // `na()` で素通りさせない。元側の読み取り（元の表・ビュー・部分クエリの中の表）は、本関数の対象外で、
        // `build_wants` が参照トークンから対象表を差し引いた残りに SELECT を課す（Issue #3355 で検証済み）。
        ParsedSql::Merge(v) => WriteRequirement::one(v.target.table(), merge_bits(v)),
        ParsedSql::Truncate(v) => WriteRequirement {
            targets: v
                .table_names
                .iter()
                .map(|t| (t.clone(), PRIV_TRUNCATE))
                .collect(),
            ..WriteRequirement::default()
        },
        ParsedSql::ViewInsert(v) => {
            WriteRequirement::one(v.view_name(), insert_bits(&v.shape)).dispatched(v.command())
        }
        ParsedSql::ViewUpdate(v) => {
            let (t, b) = update_form_bits(&v.shape);
            WriteRequirement::one(&t, b).dispatched(v.command())
        }
        ParsedSql::ViewDelete(v) => {
            let (t, b) = delete_form_bits(&v.shape);
            WriteRequirement::one(&t, b).dispatched(v.command())
        }
        ParsedSql::DataModifyingCte(v) => WriteRequirement {
            targets: v
                .dm_ctes
                .iter()
                .map(|d| dml_statement_bits(&d.statement))
                .collect(),
            ..WriteRequirement::default()
        },
        // Issue #2050: 実行した場合と同じ DELETE／UPDATE 権限を要求する（SQL-40）。
        // Issue #2060: 中身と同じ検査（形式の違いで権限を緩めない）。
        ParsedSql::ExplainVerbose(inner) => classify_write(inner),
        ParsedSql::ExplainDml(e) => match e {
            ExplainDml::Delete(d) => {
                let (t, b) = delete_form_bits(&DeleteStatement::Predicate(d.clone()));
                WriteRequirement::one(&t, b)
            }
            ExplainDml::Update(u) => {
                let (t, b) = update_form_bits(&ValidatedUpdateForm::Predicate(u.clone()));
                WriteRequirement::one(&t, b)
            }
            // Issue #3293: 非 EXPLAIN の結合形と同じビット（EXPLAIN を抜け道にしない。SQL-40）。
            ExplainDml::UpdateFrom(v) => {
                WriteRequirement::one(v.target.table(), PRIV_UPDATE | PRIV_SELECT)
            }
            ExplainDml::DeleteUsing(v) => {
                WriteRequirement::one(v.target.table(), PRIV_DELETE | PRIV_SELECT)
            }
            // Issue #3357: 非 EXPLAIN の `MERGE` と同じビット（EXPLAIN を抜け道にしない。SQL-40）。
            ExplainDml::Merge(v) => WriteRequirement::one(v.target.table(), merge_bits(v)),
        },
        // Issue #2055: ANALYZE は実際に書き込むため、内側の DML と同じ権限ビットを実行前に要求する（SQL-40）。
        ParsedSql::ExplainAnalyzeDml(ea) => match &ea.target {
            ExplainAnalyzeDmlTarget::Dml(ExplainDml::Delete(d)) => {
                let (t, b) = delete_form_bits(&DeleteStatement::Predicate(d.clone()));
                WriteRequirement::one(&t, b)
            }
            ExplainAnalyzeDmlTarget::Dml(ExplainDml::Update(u)) => {
                let (t, b) = update_form_bits(&ValidatedUpdateForm::Predicate(u.clone()));
                WriteRequirement::one(&t, b)
            }
            ExplainAnalyzeDmlTarget::Dml(ExplainDml::UpdateFrom(v)) => {
                WriteRequirement::one(v.target.table(), PRIV_UPDATE | PRIV_SELECT)
            }
            ExplainAnalyzeDmlTarget::Dml(ExplainDml::DeleteUsing(v)) => {
                WriteRequirement::one(v.target.table(), PRIV_DELETE | PRIV_SELECT)
            }
            ExplainAnalyzeDmlTarget::Dml(ExplainDml::Merge(v)) => {
                WriteRequirement::one(v.target.table(), merge_bits(v))
            }
            ExplainAnalyzeDmlTarget::Insert(t) => match &**t {
                crate::sql::insert_explain::ExplainInsertTarget::Values(v) => {
                    WriteRequirement::one(&v.table_name, insert_bits(v))
                }
                crate::sql::insert_explain::ExplainInsertTarget::Select { insert, .. } => {
                    WriteRequirement::one(insert.table_name(), insert_select_bits(insert))
                }
            },
        },
        ParsedSql::Partitioned(c) => match c {
            PartitionedControl::ExplainDelete(d) => {
                let (t, b) = delete_form_bits(&DeleteStatement::Predicate(d.clone()));
                WriteRequirement::one(&t, b)
            }
            PartitionedControl::ExplainUpdate(u) => {
                let (t, b) = update_form_bits(&ValidatedUpdateForm::Predicate(u.clone()));
                WriteRequirement::one(&t, b)
            }
            // ジョブ表だけを読み書きし利用者の行に触れない（ジョブのロール単位の所有はスコープ外）。
            PartitionedControl::Show(_) | PartitionedControl::Cancel(_) => na(),
        },
        // 一時表だけを対象にする文はセッションの所有物。永続側はセッション経由でも同じ検査を受ける。
        // Issue #2059: 包んだ `EXPLAIN` は中身と同じ検査を受ける。
        ParsedSql::ExplainJson(inner) => classify_write(inner),
        ParsedSql::SessionRouted(r) => {
            if r.is_persistent() {
                classify_write(r.inner())
            } else {
                na()
            }
        }
        // 読み取り・カーソル・行ロック（read ゲートが担う）。COPY は `copy.rs`（#1969。begin_copy* が直接呼ぶ）、LOCK TABLE は `lock.rs`。
        ParsedSql::Statement(_)
        | ParsedSql::LockingSelect(_)
        // Issue #2054: `EXPLAIN ANALYZE <SELECT>` は読み取りのみ（SELECT 権限は read ゲート）。
        | ParsedSql::ExplainAnalyze(_)
        | ParsedSql::Cursor(_)
        | ParsedSql::Copy(_)
        | ParsedSql::Lock(_)
        // トランザクション・セッション制御・DDL・関数呼び出し（DDL は運用者権限ゲートが担う）。
        | ParsedSql::Transaction(_)
        | ParsedSql::SetTransaction(_) | ParsedSql::SetConstraints(_)
        | ParsedSql::DropTable(_)
        | ParsedSql::CreateTable(_)
        | ParsedSql::CreateTempTable(_)
        | ParsedSql::AlterTable(_)
        | ParsedSql::CreateView(_)
        | ParsedSql::DropView(_)
        | ParsedSql::DropMaterializedView(_)
        | ParsedSql::CreateMaterializedView(_)
        | ParsedSql::CreateTableAs(_)
        | ParsedSql::RefreshMaterializedView(_)
        | ParsedSql::CreateIndex(_)
        | ParsedSql::DropIndex(_)
        | ParsedSql::CreateType(_)
        | ParsedSql::DropType(_)
        | ParsedSql::CreateSequence(_)
        | ParsedSql::DropSequence(_)
        | ParsedSql::DropFunction(_)
        | ParsedSql::CreateTrigger(_)
        | ParsedSql::DropTrigger(_)
        | ParsedSql::CreatePolicy(_)
        | ParsedSql::AlterPolicy(_)
        | ParsedSql::DropPolicy(_)
        | ParsedSql::GrantRevoke(_)
        | ParsedSql::AlterDefaultPrivileges(_)
        | ParsedSql::CreateRole(_)
        | ParsedSql::DropRole(_)
        | ParsedSql::AlterRole(_)
        | ParsedSql::SetRole(_)
        | ParsedSql::DiscardAll
        | ParsedSql::Do(_)
        | ParsedSql::CreateSchema(_)
        | ParsedSql::DropSchema(_)
        | ParsedSql::AlterSchema(_)
        | ParsedSql::AlterOwner(_)
        | ParsedSql::AlterSequence(_)
        | ParsedSql::SequenceFunction(_) => na(),
    }
}

/// `req` と参照トークンから relation ごと・ビットごとの要求を組み立てる。参照から target を 1 回ずつ差し引いた
/// 残りには全列の SELECT を課す。target が参照に余分に現れる（自己参照）ときは、その分が残りに入り、同名の
/// target に SELECT が足される。
fn build_wants(req: &WriteRequirement, candidates: &[String]) -> Vec<Want> {
    let mut remaining: Vec<&String> = candidates.iter().collect();
    let mut wants: Vec<Want> = Vec::new();
    for (i, (t, b)) in req.targets.iter().enumerate() {
        let spec = req.specs.get(i).cloned().unwrap_or_default();
        let first = wants.len();
        wants.extend(Want::split(t, b & PRIV_INSERT, spec.insert));
        wants.extend(Want::split(t, b & PRIV_UPDATE, spec.update));
        wants.extend(Want::split(t, b & PRIV_SELECT, spec.select));
        let rest = b & !(PRIV_INSERT | PRIV_UPDATE | PRIV_SELECT);
        wants.extend(Want::split(t, rest, ColumnSpec::TableOnly));
        for want in wants.iter_mut().skip(first) {
            want.command = req.command;
        }
        if let Some(i) = remaining.iter().position(|c| *c == t) {
            remaining.remove(i);
        }
    }
    for c in remaining {
        wants.extend(Want::all(c, PRIV_SELECT));
    }
    wants
}

/// 文の書き込み先と参照先に必要な権限があるかを判定する（権限不足は `42501`）。`tokens` は構文解析へ
/// 渡した字句列（名前解決前）。呼び出し元は構文解析の成功後に
/// 呼ぶ。現在ロール未束縛のセッションは何もしない。判定した要求を返す（占有の後に判定し直すため。
/// 判定しない主体・文と、自前で判定し直す文は `None`）。
pub(crate) fn require_write_privileges(
    storage: &Storage,
    tenant: &str,
    session: &SessionState,
    tokens: &mut GateTokens<'_>,
    parsed: &ParsedSql,
    scope: ParsedScope<'_>,
) -> Result<Option<RecordedRequirement>, SqlSurfaceError> {
    let req = classify_write(parsed);
    if req.is_not_applicable() {
        return Ok(None);
    }
    let principal = Principal::from_session(session);
    if settled_without_acl(&principal, req.all_bits())? {
        return Ok(None);
    }
    let resolved = tokens.resolved()?;
    let parsed_relations = super::read::with_deferred(storage, session, &resolved, scope)?;
    let demand = Demand::assemble(&req, &resolved, &parsed_relations);
    demand.require(storage, tenant, &principal, &resolved, scope)?;
    if rechecked_by_itself(parsed) {
        return Ok(None);
    }
    Ok(demand.record(principal, tenant, resolved, scope.expanded))
}

/// [`require_write_privileges`] の、名前解決済みのトークン列を受け取る版（拡張クエリの Parse・Bind・
/// Describe）。
pub(crate) fn require_write_privileges_resolved(
    storage: &Storage,
    tenant: &str,
    session: &SessionState,
    resolved_tokens: &[Token],
    parsed: &ParsedSql,
    scope: ParsedScope<'_>,
) -> Result<(), SqlSurfaceError> {
    let req = classify_write(parsed);
    if req.is_not_applicable() {
        return Ok(());
    }
    let principal = Principal::from_session(session);
    if settled_without_acl(&principal, req.all_bits())? {
        return Ok(());
    }
    let parsed_relations = super::read::with_deferred(storage, session, resolved_tokens, scope)?;
    Demand::assemble(&req, resolved_tokens, &parsed_relations).require(
        storage,
        tenant,
        &principal,
        resolved_tokens,
        scope,
    )
}

/// 簡易クエリの文の、占有の後の判定。`read`・`write` は、解析時のゲートが実際に評価した要求で、`tokens` はその字句列。
pub(crate) fn after_writer(
    read: Option<RecordedRequirement>,
    write: Option<RecordedRequirement>,
    tenant: &str,
    session: &SessionState,
    tokens: &mut GateTokens<'_>,
    parsed: &ParsedSql,
) -> Result<AfterWriter, SqlSurfaceError> {
    if let Some(requirement) = read.or(write) {
        return Ok(AfterWriter::Check(requirement));
    }
    let reason = not_needed(session, parsed);
    let schemas = if matches!(reason, NotNeeded::NoRelation) {
        RecordedRequirement::schemas_only(
            Principal::from_session(session),
            tenant,
            tokens.resolved()?,
        )
    } else {
        None
    };
    Ok(AfterWriter::check_or(schemas, reason))
}

/// 準備済みの文の、占有の後の判定（Bind で判定したものと同じ要求）。ここでは判定も組み立てもしない。
pub(crate) fn prepared_after_writer(
    tenant: &str,
    session: &SessionState,
    resolved_tokens: &Arc<Vec<Token>>,
    parsed: &ParsedSql,
    parsed_relations: &Arc<Vec<String>>,
    expanded: Arc<Vec<ExpandedView>>,
) -> AfterWriter {
    let demand = match super::read::classify(parsed) {
        ReadRequirement::NotApplicable => {
            let write = classify_write(parsed);
            if write.is_not_applicable() || rechecked_by_itself(parsed) {
                let reason = not_needed(session, parsed);
                let schemas = matches!(reason, NotNeeded::NoRelation)
                    .then(|| Principal::from_session(session))
                    .and_then(|p| {
                        RecordedRequirement::schemas_only(p, tenant, Arc::clone(resolved_tokens))
                    });
                return AfterWriter::check_or(schemas, reason);
            }
            PreparedDemand::Write(write)
        }
        read => PreparedDemand::Read(read),
    };
    AfterWriter::check_or(
        RecordedRequirement::prepared(
            Principal::from_session(session),
            tenant,
            demand,
            Arc::clone(resolved_tokens),
            Arc::clone(parsed_relations),
            expanded,
        ),
        NotNeeded::NoAclSubject,
    )
}

impl PreparedDemand {
    /// ゲートと同じ関数で要求を組み立てる。
    pub(super) fn assemble(
        &self,
        tokens: Arc<Vec<Token>>,
        parsed_relations: &[String],
        expanded: &[ExpandedView],
    ) -> Evaluated {
        let demand = match self {
            Self::Read(read) => Demand {
                wants: read_wants(*read, &gate_relation_names(&tokens, parsed_relations)),
                parsed_relations: parsed_relations.to_vec(),
            },
            Self::Write(write) => Demand::assemble(write, &tokens, parsed_relations),
        };
        Evaluated {
            wants: demand.wants,
            tokens,
            parsed_relations: demand.parsed_relations,
            expanded: expanded.to_vec(),
        }
    }
}

/// ゲートが要求を返さなかった文の理由。ワイルドカード腕を置かず、文を足すとここを決めるまでコンパイルできない。
fn not_needed(session: &SessionState, parsed: &ParsedSql) -> NotNeeded {
    if !Principal::from_session(session).needs_acl_lookup() {
        return NotNeeded::NoAclSubject;
    }
    if rechecked_by_itself(parsed) {
        return NotNeeded::JudgedPerChunk;
    }
    match parsed {
        ParsedSql::SessionRouted(r) if !r.is_persistent() => NotNeeded::TempOnly,
        ParsedSql::SessionRouted(r) => not_needed(session, r.inner()),
        ParsedSql::CreateTempTable(_) => NotNeeded::TempOnly,
        ParsedSql::Partitioned(_) => NotNeeded::JobRecord,
        ParsedSql::Do(_) => NotNeeded::JudgedPerStatement,
        // `DECLARE` は読み取りのゲートが要求を返す。表を読まない `DECLARE` は、ほかの文と同じ理由にする。
        ParsedSql::Cursor(CursorStatement::Declare { .. }) => NotNeeded::NoRelation,
        ParsedSql::Cursor(_) => NotNeeded::OpenCursor,
        ParsedSql::Statement(_)
        | ParsedSql::LockingSelect(_)
        | ParsedSql::Insert(_)
        | ParsedSql::InsertSelect(_)
        | ParsedSql::DataModifyingCte(_)
        | ParsedSql::ViewInsert(_)
        | ParsedSql::ViewDelete(_)
        | ParsedSql::ViewUpdate(_)
        | ParsedSql::Truncate(_)
        | ParsedSql::Delete(_)
        | ParsedSql::Update(_)
        | ParsedSql::UpdateFrom(_)
        | ParsedSql::DeleteUsing(_)
        | ParsedSql::Merge(_)
        | ParsedSql::ExplainInsert(_)
        | ParsedSql::ExplainDml(_)
        | ParsedSql::ExplainAnalyze(_)
        | ParsedSql::ExplainAnalyzeDml(_)
        | ParsedSql::ExplainJson(_)
        | ParsedSql::ExplainVerbose(_)
        | ParsedSql::Transaction(_)
        | ParsedSql::SetTransaction(_)
        | ParsedSql::SetConstraints(_)
        | ParsedSql::SetRole(_)
        | ParsedSql::DiscardAll
        | ParsedSql::SequenceFunction(_) => NotNeeded::NoRelation,
        ParsedSql::Copy(_)
        | ParsedSql::Lock(_)
        | ParsedSql::DropTable(_)
        | ParsedSql::CreateTable(_)
        | ParsedSql::AlterTable(_)
        | ParsedSql::CreateView(_)
        | ParsedSql::DropView(_)
        | ParsedSql::DropMaterializedView(_)
        | ParsedSql::CreateMaterializedView(_)
        | ParsedSql::CreateTableAs(_)
        | ParsedSql::RefreshMaterializedView(_)
        | ParsedSql::CreateIndex(_)
        | ParsedSql::DropIndex(_)
        | ParsedSql::CreateType(_)
        | ParsedSql::DropType(_)
        | ParsedSql::CreateSequence(_)
        | ParsedSql::DropSequence(_)
        | ParsedSql::AlterSequence(_)
        | ParsedSql::DropFunction(_)
        | ParsedSql::CreateTrigger(_)
        | ParsedSql::DropTrigger(_)
        | ParsedSql::CreatePolicy(_)
        | ParsedSql::AlterPolicy(_)
        | ParsedSql::DropPolicy(_)
        | ParsedSql::GrantRevoke(_)
        | ParsedSql::AlterDefaultPrivileges(_)
        | ParsedSql::CreateRole(_)
        | ParsedSql::DropRole(_)
        | ParsedSql::AlterRole(_)
        | ParsedSql::CreateSchema(_)
        | ParsedSql::DropSchema(_)
        | ParsedSql::AlterSchema(_)
        | ParsedSql::AlterOwner(_) => NotNeeded::JudgedInBody,
    }
}

/// 占有のたびに自前で判定し直す文か。分割実行は、途中で拒否しても確定したチャンクの報告を保つため、チャンクの中で判定する
/// （[`RelationPrivilegeRecheck`]）。
fn rechecked_by_itself(parsed: &ParsedSql) -> bool {
    match parsed {
        ParsedSql::SessionRouted(routed) => rechecked_by_itself(routed.inner()),
        ParsedSql::Update(ValidatedUpdateForm::Predicate(v)) => v.partitioned().is_some(),
        ParsedSql::Delete(DeleteStatement::Predicate(v)) => v.partitioned().is_some(),
        _ => false,
    }
}

/// 1 文の要求。候補（収集器の候補 ∪ 解析が直接解決した名前）から必要ビットを組み立てる。
struct Demand {
    wants: Vec<Want>,
    parsed_relations: Vec<String>,
}

impl Demand {
    /// 書き込み先は解析が実在を確認した名前として扱い、照会の時点で見つからなければ拒否する（fail-closed。
    /// BEGIN 後の DROP でスナップショットの行を権限なしで書かせない）。
    fn assemble(
        req: &WriteRequirement,
        resolved_tokens: &[Token],
        parsed_relations: &[String],
    ) -> Self {
        let candidates = gate_relation_names(resolved_tokens, parsed_relations);
        let mut parsed_relations = parsed_relations.to_vec();
        for (t, _) in &req.targets {
            if !parsed_relations.contains(t) {
                parsed_relations.push(t.clone());
            }
        }
        let mut wants = build_wants(req, &candidates);
        // 書き込み先が読み取り側にも現れる文（自己参照の `INSERT ... SELECT`・`UPDATE ... FROM`・
        // `DELETE ... USING`・サブクエリ）は、収集器の候補の数え引きに頼らず SELECT を必ず要求する。
        for name in self_read_targets(req, resolved_tokens) {
            wants.extend(Want::all(&name, PRIV_SELECT));
        }
        Self {
            wants,
            parsed_relations,
        }
    }

    fn require(
        &self,
        storage: &Storage,
        tenant: &str,
        principal: &Principal,
        resolved_tokens: &[Token],
        scope: ParsedScope<'_>,
    ) -> Result<(), SqlSurfaceError> {
        require_expanded_relations(
            storage,
            tenant,
            principal,
            &self.wants,
            resolved_tokens,
            ParsedScope {
                parsed_relations: &self.parsed_relations,
                ..scope
            },
        )
    }

    fn record(
        self,
        principal: Principal,
        tenant: &str,
        tokens: Arc<Vec<Token>>,
        expanded: &[ExpandedView],
    ) -> Option<RecordedRequirement> {
        let evaluated = Evaluated {
            wants: self.wants,
            tokens,
            parsed_relations: self.parsed_relations,
            expanded: expanded.to_vec(),
        };
        RecordedRequirement::new(principal, tenant, evaluated)
    }
}

/// 書き込み先 relation のうち、トークン列に「書き込み先の宣言として必要な回数」を超えて名前が現れるもの。
/// 超過した出現は読み取り側（SELECT 元・FROM／USING・サブクエリ）にある自己参照であり、読み取りには
/// SELECT が要る。収集器は `"only"` のような構文語と同名の実表を、文頭が INSERT 等で別名が続く位置で
/// 構文語として落とし、解析の記録（重複なし）も書き込み先と同名なら 1 件に畳まれるため、候補の数え引きでは
/// 自己参照を見落とす。ここは生のトークンを数えるので、収集器の除外規則に左右されない。大文字小文字は
/// 区別せず（引用の有無はトークンに残らない）、同名の別名・列名と重なる場合は拒否側（SELECT 要求）へ
/// 倒れる。TRUNCATE のように読み取りを持たない文（必要ビットが TRUNCATE のみ）は対象外。
fn self_read_targets(req: &WriteRequirement, tokens: &[Token]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (name, bits) in &req.targets {
        if *bits == PRIV_TRUNCATE || out.contains(name) {
            continue;
        }
        let declared = req.targets.iter().filter(|(n, _)| n == name).count();
        let seen = tokens
            .iter()
            .filter_map(crate::sql::relation_name::unqualified_ident_name)
            .filter(|t| t.eq_ignore_ascii_case(name))
            .count();
        if seen > declared {
            out.push(name.clone());
        }
    }
    out
}

/// 表名を直接受け取る入口（HTTP 表層の bound 書き込み API。Issue #1969）用。`table` は解決済みの relation
/// キーで、`required_bits` は SQL 表層の同等の文と同じ関数（[`partitioned_update_bits`] 等）が決めた値。
/// 現在ロール未束縛のセッションは何もしない。権限不足は固定文言の `42501`。戻り値は、占有の後に判定し直す要求。
pub(crate) fn require_table_write(
    storage: &Storage,
    tenant: &str,
    session: &SessionState,
    table: &str,
    required_bits: u16,
) -> Result<Option<RecordedRequirement>, SqlSurfaceError> {
    let principal = Principal::from_session(session);
    if settled_without_acl(&principal, required_bits)? {
        return Ok(None);
    }
    // 呼び出し元が名前解決（`42P01`）を済ませた表なので、照会で見つからなければ解決後に DROP された
    // ものとして拒否する（fail-closed。DML の書き込み先と同じ規則）。
    // 束縛前後を問わず列は特定できないので、列で満たせるビットは全列への要求にする（厳しい側）。
    let demand = Demand {
        wants: Want::all(table, required_bits),
        parsed_relations: vec![table.to_string()],
    };
    require_relations_bits(
        storage,
        tenant,
        &principal,
        &demand.wants,
        &[],
        super::read::AclSource::Latest,
        &demand.parsed_relations,
    )?;
    Ok(demand.record(principal, tenant, Arc::default(), &[]))
}

/// 書き込み txn の内側で権限を再判定するための値（分割実行 DML のチャンクごとの再検査と、TRUNCATE の
/// CASCADE 閉包の再判定）。主体が束縛済みかつ運用者権限なしのときだけ作られる（それ以外は `None` を渡し、
/// 従来と同一）。ACL 行は呼び出し側の txn から読むので、同じ txn の GRANT／REVOKE の結果を見る。
/// 列で満たせるビット（`SELECT`／`INSERT`／`UPDATE`）は全列への要求として判定する（入口の判定も `PARTITIONED`
/// は全列にしてあり、途中の列の剥奪も含めて入口と同じ結論になる）。
#[derive(Debug, Clone)]
pub(crate) struct RelationPrivilegeRecheck {
    principal: Principal,
    tenant: String,
    required_bits: u16,
    /// 列で満たせるビットの要求先。既定は全列（[`ColumnSpec::All`]）。COPY FROM だけが列リストへ絞る。
    cols: ColumnSpec,
    /// トリガーに置き換わる文の要求にするか（[`Want::command`]）。`None` は、表へ直接書く文として全部を求める。
    command: Option<ViewWriteCommand>,
}

impl RelationPrivilegeRecheck {
    /// 検査が要る主体のときだけ `Some`。
    pub(crate) fn for_session(
        session: &SessionState,
        tenant: &str,
        required_bits: u16,
    ) -> Option<Self> {
        let principal = Principal::from_session(session);
        if !principal.needs_acl_lookup() {
            return None;
        }
        Some(Self {
            principal,
            tenant: tenant.to_string(),
            required_bits,
            cols: ColumnSpec::All,
            command: None,
        })
    }

    /// [`Self::for_session`] の、対象がビューの文の版。所有者相当の主体も、ビューの本文の判定（[`super::view_body`]）が
    /// 要るので `Some` にする。`None` は未束縛の主体だけ。表へ直接書くと決まった文の要求で、ビューのトリガーによらず、本文の表にも
    /// 同じ権限を求める。トリガーで動く文は [`Self::dispatched`] を足す。
    pub(crate) fn for_view_write(
        session: &SessionState,
        tenant: &str,
        required_bits: u16,
    ) -> Option<Self> {
        let principal = Principal::from_session(session);
        principal.current_role_id()?;
        Some(Self {
            principal,
            tenant: tenant.to_string(),
            required_bits,
            cols: ColumnSpec::All,
            command: None,
        })
    }

    /// `INSTEAD OF` のトリガーへ振り分けた、`command` の文の要求にする。
    #[must_use]
    pub(crate) fn dispatched(mut self, command: ViewWriteCommand) -> Self {
        self.command = Some(command);
        self
    }

    /// 列で満たせるビットの要求先を COPY FROM の列リストへ絞る（`copy.rs` の開始時の判定と同じ
    /// [`super::copy::copy_from_columns`] の結果を渡す。開始時と commit 時で列集合を食い違わせない）。
    #[must_use]
    pub(crate) fn with_columns(mut self, cols: ColumnSpec) -> Self {
        self.cols = cols;
        self
    }

    /// 占有を取った直後に判定し直す形にした、`table` への同じ要求（COPY の確定）。必要ビットが無ければ `None`。
    pub(crate) fn recorded(&self, table: &str) -> Option<RecordedRequirement> {
        RecordedRequirement::new(
            self.principal,
            &self.tenant,
            Evaluated {
                wants: Want::split(table, self.required_bits, self.cols.clone()),
                parsed_relations: vec![table.to_string()],
                ..Evaluated::default()
            },
        )
    }

    /// `relation` への同じ要求を、いま持っている占有を取った直後に判定済みか（[`super::writer_recheck::judged_since_acquired`]）。
    /// - `direct`: 占有の中で、トリガーに置き換わらないと確かめたコマンド。そのコマンドの要求は、全部の権限を判定している
    pub(crate) fn judged_since_acquired(
        &self,
        relation: &str,
        direct: Option<ViewWriteCommand>,
    ) -> bool {
        self.required_bits != 0
            && super::writer_recheck::judged_since_acquired(
                &self.principal,
                &self.tenant,
                relation,
                self.required_bits,
                direct,
            )
    }

    /// 文が名前を書いた `tables` について、SCHEMA の `USAGE` と必要ビットの両方があり、文が通した関数の `EXECUTE` も
    /// 残っているか（分割実行のチャンクと COPY の commit 時。入口と同じ判定）。`TRUNCATE` の連鎖先のように名前を書いていない表は [`Self::check_in_txn`] を使う。
    pub(crate) fn check_named_in_txn<R: ReadSource>(
        &self,
        src: &R,
        tables: &[String],
    ) -> Result<(), ()> {
        use crate::catalog::namespace::RelationKey;
        for table in tables {
            let RelationKey::InSchema { schema_id, .. } =
                RelationKey::parse(table).map_err(|_| ())?
            else {
                continue;
            };
            crate::sql::schema_privilege::check_schema_privilege_of_role(
                self.principal.current_role_id(),
                crate::catalog::privilege::PRIV_USAGE,
                &|role| {
                    crate::catalog::privilege::schema_privileges_in_txn(
                        src,
                        &self.tenant,
                        schema_id,
                        &[role],
                    )
                    .map_err(crate::catalog::table_lookup_error)
                },
            )
            .map_err(|_| ())?;
        }
        self.check_in_txn(src, tables)?;
        super::writer_recheck::refresh_functions_in_txn(src).map_err(|_| ())
    }

    /// `tables` のすべてに必要ビットがあるか。`Err(())` は権限不足、または照会失敗（fail-closed）。
    pub(crate) fn check_in_txn<R: ReadSource>(&self, src: &R, tables: &[String]) -> Result<(), ()> {
        if self.required_bits == 0 {
            return Err(());
        }
        let wants: Vec<Want> = tables
            .iter()
            .flat_map(|t| Want::split(t, self.required_bits, self.cols.clone()))
            .map(|want| Want {
                command: self.command,
                ..want
            })
            .collect();
        // ACL を解決できない表は権限を確認できないので拒否する（fail-closed。parse 時の
        // `require_relations_bits` と同じ扱い。`tables` をすべて「実在を確認した名前」として渡す）。
        evaluate_in_txn(
            &self.principal,
            src,
            &self.tenant,
            tables,
            &wants,
            &[],
            tables,
        )
        .map_err(|_| ())
    }
}
