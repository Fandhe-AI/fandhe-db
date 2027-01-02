//! 占有の前に展開したビューの定義の照合（SQL-31・SQL-40・TABLE-18 のポインタ。Issue #4675。設計記録:
//! `docs/design/privilege-check-paths.md` の「占有の後の再判定」節）。
//!
//! 役割: 文の解析はビューを本文へ展開し、実行はその本文で動く。展開した定義を文の区間（[`super::writer_recheck`]）に
//! 控え、占有を取った後の確定状態と照合し、変わっていれば `40001` で拒否する。行を書くかどうかは問わない。
//!
//! 契約:
//! - 照合は文の区間の権限の判定の後に行う。権限と定義の両方が変わった文は、`42501` か `40001` のどちらかになる
//! - 比べるのは展開に使う内容だけ。同じ内容での作り直し・所有者・権限・`CHECK OPTION` の変更は、変化として扱わない
//! - 控える文は [`runs_parsed_views`] が決める
//! - 判定を置く側は、控える定義が無いことも [`StatementViews`] で明示する

use std::sync::Arc;

use crate::catalog::namespace::relation_name_part;
use crate::catalog::{relation_name_exists_in, view_definition_in, ViewDef};
use crate::core::ParsedSql;
use crate::sql::allowlist::{MergeSource, SqlSurfaceError};
use crate::sql::temp_catalog::ExpandedView;
use crate::storage::read_source::ReadSource;

/// 控えた定義 `expanded` のどれかが `src` で変わっていれば `40001`。同じ名前が表など別の種類の関係になったときも含む。
/// その名前の関係が無ければ `42P01`。読めなければ拒否する。
/// - 全部を調べてから、変化を消失より先に返す。内側のビューの名前を、外側が残る形のエラーに出さないため
pub(crate) fn require_unchanged<R: ReadSource>(
    src: &R,
    expanded: &[ExpandedView],
) -> Result<(), SqlSurfaceError> {
    let read_error = crate::catalog::table_lookup_error;
    let mut missing = None;
    for view in expanded {
        match view_definition_in(src, &view.name).map_err(read_error)? {
            Some(now) if same_body(&now, &view.def) => {}
            None if !relation_name_exists_in(src, &view.name).map_err(read_error)? => {
                missing.get_or_insert(&view.name);
            }
            _ => return Err(SqlSurfaceError::SerializationFailure),
        }
    }
    match missing {
        None => Ok(()),
        Some(name) => Err(SqlSurfaceError::undefined_table(relation_name_part(name))),
    }
}

/// 文が占有の前に展開し、そのまま実行するビューの定義。文の区間に判定を置く関数が必須の引数で受け取る。
pub(crate) enum StatementViews {
    /// 照合する定義が無い。
    None,
    Expanded(Arc<Vec<ExpandedView>>),
}

impl StatementViews {
    /// `parsed` を実行する区間に置く値。`expanded` は、照合する文のときだけ呼ぶ。`in_txn` は [`RunsParsed::compared`] と同じ。
    pub(crate) fn of(parsed: &ParsedSql, in_txn: bool, expanded: impl FnOnce() -> Self) -> Self {
        if runs_parsed_views(parsed).compared(in_txn) {
            expanded()
        } else {
            Self::None
        }
    }

    /// この文だけが使う定義。ビューが無ければ割り当てない。
    pub(crate) fn owned(views: Vec<ExpandedView>) -> Self {
        if views.is_empty() {
            Self::None
        } else {
            Self::Expanded(Arc::new(views))
        }
    }

    /// 準備済みの文と共有する定義。
    pub(crate) fn shared(views: Arc<Vec<ExpandedView>>) -> Self {
        if views.is_empty() {
            Self::None
        } else {
            Self::Expanded(views)
        }
    }

    /// 控えた定義（無ければ空）。
    pub(crate) fn expanded(&self) -> &[ExpandedView] {
        match self {
            Self::None => &[],
            Self::Expanded(views) => views,
        }
    }

    /// 控えた定義の共有の参照。
    pub(crate) fn shared_expanded(&self) -> Option<Arc<Vec<ExpandedView>>> {
        match self {
            Self::None => None,
            Self::Expanded(views) => Some(Arc::clone(views)),
        }
    }

    /// [`require_unchanged`]。控えが無ければ何も読まない。
    pub(crate) fn require_unchanged<R: ReadSource>(&self, src: &R) -> Result<(), SqlSurfaceError> {
        match self {
            Self::None => Ok(()),
            Self::Expanded(views) => require_unchanged(src, views),
        }
    }
}

/// 展開した結果が同じになるか。`CHECK OPTION` は展開に使わないので比べない。
fn same_body(a: &ViewDef, b: &ViewDef) -> bool {
    let ViewDef {
        base_relation,
        body_sql,
        column_aliases,
        check_option: _,
    } = a;
    *base_relation == b.base_relation
        && *body_sql == b.body_sql
        && *column_aliases == b.column_aliases
}

/// 解析が展開した本文のまま実行する文か。実行（[`Self::compared`]）と束縛（[`Self::may_be_compared`]）が同じ分類を使い、
/// 束縛し直しても同じ本文で拒否され続ける文を作らない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunsParsed {
    Always,
    /// 実行のときに開いている Tx（Sync 区間を含む）の中だけ。
    InTxn,
    Never,
}

impl RunsParsed {
    /// 実行が控えて照合するか。`in_txn` は、実行のときに Tx が開いているか。
    pub(crate) fn compared(self, in_txn: bool) -> bool {
        match self {
            Self::Always => true,
            Self::InTxn => in_txn,
            Self::Never => false,
        }
    }

    /// どれかの状態で照合されるか。束縛した文は、束縛の後に始まった Tx の中でも実行される。
    pub(crate) fn may_be_compared(self) -> bool {
        self != Self::Never
    }
}

/// `parsed` の分類。`WHERE` などの部分クエリの中のビューは、解析では展開せず実行時に読むので、ここへは来ない。
/// ワイルドカード腕を置かず、文の種類が増えたときに分類を強制する。
pub(crate) fn runs_parsed_views(parsed: &ParsedSql) -> RunsParsed {
    match parsed {
        ParsedSql::SessionRouted(r) if r.is_persistent() => runs_parsed_views(r.inner()),
        ParsedSql::SessionRouted(_) => RunsParsed::Never,
        ParsedSql::ExplainJson(inner) | ParsedSql::ExplainVerbose(inner) => {
            runs_parsed_views(inner)
        }
        // `MERGE` は元の形で分類する。
        ParsedSql::Merge(merge) => match &merge.source {
            MergeSource::Table(_) => RunsParsed::InTxn,
            MergeSource::Subquery { .. } => RunsParsed::Always,
        },
        ParsedSql::Statement(_)
        | ParsedSql::LockingSelect(_)
        | ParsedSql::InsertSelect(_)
        | ParsedSql::UpdateFrom(_)
        | ParsedSql::DeleteUsing(_)
        | ParsedSql::DataModifyingCte(_)
        | ParsedSql::ExplainAnalyze(_)
        | ParsedSql::ExplainAnalyzeDml(_) => RunsParsed::Always,
        // この分類では控えない。
        ParsedSql::ViewInsert(_)
        | ParsedSql::ViewDelete(_)
        | ParsedSql::ViewUpdate(_)
        | ParsedSql::CreateTableAs(_)
        | ParsedSql::CreateView(_)
        | ParsedSql::CreateMaterializedView(_)
        | ParsedSql::RefreshMaterializedView(_)
        | ParsedSql::Copy(_)
        | ParsedSql::Insert(_)
        | ParsedSql::Update(_)
        | ParsedSql::Delete(_)
        | ParsedSql::Truncate(_)
        | ParsedSql::Partitioned(_)
        | ParsedSql::ExplainInsert(_)
        | ParsedSql::ExplainDml(_)
        | ParsedSql::Cursor(_)
        | ParsedSql::Lock(_)
        | ParsedSql::Do(_)
        | ParsedSql::Transaction(_)
        | ParsedSql::SetTransaction(_)
        | ParsedSql::SetConstraints(_)
        | ParsedSql::SetRole(_)
        | ParsedSql::DiscardAll
        | ParsedSql::SequenceFunction(_)
        | ParsedSql::DropTable(_)
        | ParsedSql::CreateTable(_)
        | ParsedSql::CreateTempTable(_)
        | ParsedSql::AlterTable(_)
        | ParsedSql::DropView(_)
        | ParsedSql::DropMaterializedView(_)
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
        | ParsedSql::AlterOwner(_) => RunsParsed::Never,
    }
}
