//! ビューへの書き込み（`INSERT INTO <view>`。TABLE-43）の実行区間を表すスレッドローカルのスコープ。
//!
//! `core.rs` の `execute_view_insert` が、ビューを基表へ書き換えた INSERT を既存の基表書き込み
//! 経路（`execute_insert_form` 等 → `tenant::WriteTarget::with_txn`）へ流す間だけ
//! [`ViewWriteScope`] を張る。第 2 の書き込み経路を作らず、既存経路へ「ビュー経由であること」を
//! 搬送する仕組みで、`time_fn::DefaultClockScope` と同じ RAII 型。スコープは次の 3 箇所が読む。
//!
//! - `tenant::WriteTarget::with_txn`: txn の冒頭で [`verify_in_txn`] を呼び、書き換え時点の
//!   ビュー連鎖・基表スキーマの指紋と同一 txn の最新カタログを照合する。不一致なら書き込み前に
//!   中断し（並行 DDL に対する TOCTOU 回避。`CREATE OR REPLACE VIEW` の指紋照合と同じ型）、
//!   [`ViewWriteScope::mismatched`] が真になって呼び出し元が書き換えからやり直す。続けて、ビューと本文の表の権限も
//!   同じ txn の状態で判定する（[`ViewWriteScope::require_privilege`]。SQL-40・Issue #4693）。この txn の占有を取った直後に
//!   同じ要求を判定済みの文だけは省く（`sql::privilege_gate::writer_recheck`）。
//! - `recovery::ledger::record_in_txn_accepting`: 台帳の内容ハッシュへビュー名のドメインを被せる
//!   ([`current_view_name`])。ビュー経由の文と基表への直接の文を同じ `operation_id` で取り違えた
//!   再送を内容不一致（`22023`）として検出する。台帳のキーは基表名のまま。
//! - `constraint::enforce_row_constraints_in_txn`: `WITH CHECK OPTION`（TABLE-43 (2)）の検査述語を
//!   [`current_view_checks`] で読み、書いた行で評価する（`sql::view_check`）。述語は書き込み先の
//!   基表名とともに搬送し、FK の参照アクションの連鎖など別表への書き込みには適用しない。
//!
//! スコープの外では何も変わらない（既存の基表書き込みと台帳ハッシュはビット同一）。

use std::cell::{Cell, RefCell};

use crate::sql::allowlist::{SqlSurfaceError, TableLookup};
use std::rc::Rc;

use crate::catalog::CatalogError;
use crate::sql::allowlist::WherePredicate;
use crate::sql::privilege_gate::write::RelationPrivilegeRecheck;
use crate::sql::view_write_dispatch::ViewWriteCommand;

/// 振り分け時に「INSTEAD OF トリガ無し」と判定した前提（書き込みテナント・イベント）。書き込み txn の
/// 冒頭で同じ前提を照合し、判定後に commit した並行 `CREATE TRIGGER` を検出する（Issue #3193。
/// 指紋はトリガを含まないため別に持つ）。
#[derive(Clone)]
pub(crate) struct InsteadOfGuard {
    tenant: String,
    command: ViewWriteCommand,
}

impl InsteadOfGuard {
    pub(crate) fn new(tenant: &str, command: ViewWriteCommand) -> Self {
        Self {
            tenant: tenant.to_string(),
            command,
        }
    }
}

/// 現在の書き込み区間が張るビュー書き込みの情報。
struct Active {
    instead_of_guard: Option<InsteadOfGuard>,
    trigger_appeared: Rc<Cell<bool>>,
    privilege: Option<RelationPrivilegeRecheck>,
    denied: Rc<Cell<bool>>,
    view_name: String,
    fingerprint: Vec<u8>,
    mismatch: Rc<Cell<bool>>,
    /// 書き込み先の基表名（`WITH CHECK OPTION` の検査をこの表への書き込みにだけ適用するため）。
    base_table: String,
    /// `WITH CHECK OPTION` の検査対象の述語（内側のビューが先頭。DELETE では空）。
    check_predicates: Rc<Vec<Vec<WherePredicate>>>,
}

thread_local! {
    static CURRENT: RefCell<Option<Active>> = const { RefCell::new(None) };
}

/// ビュー経由の書き込み区間を現スレッドへ張る RAII ガード。drop で直前の状態へ戻す。
pub(crate) struct ViewWriteScope {
    prev: Option<Active>,
    mismatch: Rc<Cell<bool>>,
    trigger_appeared: Rc<Cell<bool>>,
    denied: Rc<Cell<bool>>,
}

impl ViewWriteScope {
    /// `view_name` 経由の書き込み区間に入る。`fingerprint` は書き換えに使ったカタログの指紋
    /// （[`crate::catalog::Storage::view_write_fingerprint`]）。
    #[cfg(test)]
    pub(crate) fn enter(view_name: &str, fingerprint: Vec<u8>) -> Self {
        Self::enter_with_checks(view_name, fingerprint, "", Vec::new())
    }

    /// [`Self::enter`] に、書き込み先の基表名と `WITH CHECK OPTION` の検査対象の述語を加えた版
    /// （INSERT・UPDATE のみ検査を載せる。DELETE は空を渡す）。
    pub(crate) fn enter_with_checks(
        view_name: &str,
        fingerprint: Vec<u8>,
        base_table: &str,
        check_predicates: Vec<Vec<WherePredicate>>,
    ) -> Self {
        let mismatch = Rc::new(Cell::new(false));
        let trigger_appeared = Rc::new(Cell::new(false));
        let denied = Rc::new(Cell::new(false));
        let active = Active {
            instead_of_guard: None,
            trigger_appeared: Rc::clone(&trigger_appeared),
            privilege: None,
            denied: Rc::clone(&denied),
            view_name: view_name.to_string(),
            fingerprint,
            mismatch: Rc::clone(&mismatch),
            base_table: base_table.to_string(),
            check_predicates: Rc::new(check_predicates),
        };
        let prev = CURRENT.with(|c| c.replace(Some(active)));
        ViewWriteScope {
            prev,
            mismatch,
            trigger_appeared,
            denied,
        }
    }

    /// 書き込み txn の冒頭で、ビューとその本文の表への権限を判定させる（最初に文を受理したときの判定の結果には頼らない）。
    pub(crate) fn require_privilege(&self, recheck: RelationPrivilegeRecheck) {
        CURRENT.with(|c| {
            if let Some(a) = c.borrow_mut().as_mut() {
                a.privilege = Some(recheck);
            }
        });
    }

    /// 区間中の判定が、権限の不足で書き込みを止めたか。
    pub(crate) fn denied(&self) -> bool {
        self.denied.get()
    }

    /// 書き込み txn の冒頭で、`guard` のイベントの INSTEAD OF トリガが無いことを照合させる。
    pub(crate) fn require_no_instead_of(&self, guard: InsteadOfGuard) {
        CURRENT.with(|c| {
            if let Some(a) = c.borrow_mut().as_mut() {
                a.instead_of_guard = Some(guard);
            }
        });
    }

    /// 区間中の照合が、振り分け後に現れた INSTEAD OF トリガを検出したか。
    pub(crate) fn trigger_appeared(&self) -> bool {
        self.trigger_appeared.get()
    }

    /// 区間中に書き込み txn 内の指紋照合が不一致を検出したか。
    pub(crate) fn mismatched(&self) -> bool {
        self.mismatch.get()
    }
}

impl Drop for ViewWriteScope {
    fn drop(&mut self) {
        let prev = self.prev.take();
        CURRENT.with(|c| *c.borrow_mut() = prev);
    }
}

/// 現スレッドがビュー経由の書き込み区間にいるとき、そのビュー名。
pub(crate) fn current_view_name() -> Option<String> {
    CURRENT.with(|c| c.borrow().as_ref().map(|a| a.view_name.clone()))
}

/// 現スレッドがビュー経由の書き込み区間にいて、その書き込み先の基表が `table_name` か。生成列の
/// 計算点（`sql::generated_column::write_wired`・Issue #3329）が、ビュー経由で基表へ流れた書き込みだけを
/// 結線済みとみなすために読む。基表名が一致しない書き込み（FK の参照アクションの連鎖等）は偽。
pub(crate) fn current_view_base_table_is(table_name: &str) -> bool {
    CURRENT.with(|c| {
        c.borrow()
            .as_ref()
            .is_some_and(|a| !a.base_table.is_empty() && a.base_table == table_name)
    })
}

/// 現スレッドがビュー経由の書き込み区間にいて、書き込み先が `table_name`（基表）のとき、
/// `WITH CHECK OPTION` の検査対象の述語を返す（検査対象が無ければ `None`）。表名が一致しない
/// 書き込み（FK の参照アクションの連鎖等）には適用しない。
pub(crate) fn current_view_checks(table_name: &str) -> Option<Rc<Vec<Vec<WherePredicate>>>> {
    CURRENT.with(|c| {
        c.borrow().as_ref().and_then(|a| {
            (a.base_table == table_name && !a.check_predicates.is_empty())
                .then(|| Rc::clone(&a.check_predicates))
        })
    })
}

/// 書き込み txn の冒頭の指紋照合。スコープ外なら何もしない。不一致は印を立てて
/// [`CatalogError::ViewDefinitionChanged`] を返す（書き込み前のため副作用はゼロ）。
/// 指紋の再計算に失敗した場合もそのまま返し、「一致」側へは倒さない（fail-closed）。
pub(crate) fn verify_in_txn(write_txn: &redb::WriteTransaction) -> Result<(), CatalogError> {
    let Some((view_name, expected, mismatch, guard, appeared, privilege, denied)) =
        CURRENT.with(|c| {
            c.borrow().as_ref().map(|a| {
                (
                    a.view_name.clone(),
                    a.fingerprint.clone(),
                    Rc::clone(&a.mismatch),
                    a.instead_of_guard.clone(),
                    Rc::clone(&a.trigger_appeared),
                    a.privilege.clone(),
                    Rc::clone(&a.denied),
                )
            })
        })
    else {
        return Ok(());
    };
    let actual = crate::catalog::view_write_fingerprint_in_txn(write_txn, &view_name)?;
    if actual != expected {
        mismatch.set(true);
        return Err(CatalogError::ViewDefinitionChanged(view_name));
    }
    if let Some(g) = &guard {
        // 読み取りに失敗したときは「無し」側へ倒さず、そのまま返す（fail-closed）。
        if (g.command).is_replaced_in(write_txn, &g.tenant, &view_name)? {
            appeared.set(true);
            return Err(CatalogError::ViewDefinitionChanged(view_name));
        }
    }
    // この txn を開いた占有の直後に、文の要求として同じ判定を済ませていれば省く。それ以外の経路は、ここで判定する。
    // トリガーに置き換わる文として判定した要求は、置き換わらないと上で確かめたコマンドのものだけを使う。
    let direct = guard.map(|g| g.command);
    if let Some(p) = privilege.filter(|p| !p.judged_since_acquired(&view_name, direct)) {
        // 照会の失敗も拒否に倒す（fail-closed）。
        if p.check_in_txn(write_txn, std::slice::from_ref(&view_name))
            .is_err()
        {
            denied.set(true);
            return Err(CatalogError::ViewDefinitionChanged(view_name));
        }
    }
    Ok(())
}

/// ビュー経由の書き込みの、書く時点で確かめる権限（[`crate::core::EngineCore`] の `run_view_write` の引数）。
#[derive(Clone)]
pub(crate) struct ViewWritePrivilege<'w> {
    /// 判定する要求。`None` は権限を判定しない主体（未束縛）。
    pub(crate) recheck: Option<RelationPrivilegeRecheck>,
    /// 文が書き込みに使う、取得済みの write txn。`None`（自動コミット）は、書き換えに使うスナップショットで先に判定する。
    pub(crate) held: Option<&'w redb::WriteTransaction>,
}

impl ViewWritePrivilege<'_> {
    /// 書き換え・基表の読み取りの前の判定。取得済みの write txn があればその状態で判定し、これが書く時点の判定になる。無ければ
    /// 書き込み txn の冒頭の判定（[`verify_in_txn`]）とは別に、途中のエラーで本文の表の状態を見せないために行う。
    pub(crate) fn check_before(
        &self,
        src: &ViewWriteSrc<'_>,
        view_name: &str,
    ) -> std::result::Result<(), SqlSurfaceError> {
        match (self.held, src) {
            (Some(w), _) => self.check(w, view_name),
            (None, ViewWriteSrc::Snapshot(s)) => self.check(s.source(), view_name),
            (None, ViewWriteSrc::Writer(s)) => self.check(s.source(), view_name),
        }
    }

    /// `src` の状態で判定する。照会の失敗も拒否に倒す（fail-closed）。
    pub(crate) fn check<R: crate::storage::read_source::ReadSource>(
        &self,
        src: &R,
        view_name: &str,
    ) -> std::result::Result<(), SqlSurfaceError> {
        let Some(recheck) = &self.recheck else {
            return Ok(());
        };
        recheck
            .check_in_txn(src, &[view_name.to_string()])
            .map_err(|()| SqlSurfaceError::RelationPermissionDenied)
    }
}

/// ビュー書き込みの読み取り源。確定済みの read スナップショットか、DDL 済みの Tx の共有 write txn。
pub(crate) enum ViewWriteSrc<'a> {
    Snapshot(&'a crate::catalog::ViewWriteSnapshot<'a, redb::ReadTransaction>),
    Writer(&'a crate::catalog::ViewWriteSnapshot<'a, redb::WriteTransaction>),
}

impl ViewWriteSrc<'_> {
    /// 読み取り源から表スキーマを読む（束縛用）。
    pub(crate) fn table_schema(
        &self,
        name: &str,
    ) -> crate::catalog::Result<crate::catalog::TableSchema> {
        match self {
            Self::Snapshot(s) => s.table_schema(name),
            Self::Writer(s) => s.table_schema(name),
        }
    }
}

macro_rules! delegate_src {
    ($self:ident, $m:ident($($a:expr),*)) => {
        match $self {
            ViewWriteSrc::Snapshot(s) => s.$m($($a),*),
            ViewWriteSrc::Writer(s) => s.$m($($a),*),
        }
    };
}

impl TableLookup for ViewWriteSrc<'_> {
    fn table_exists(&self, name: &str) -> std::result::Result<bool, SqlSurfaceError> {
        delegate_src!(self, table_exists(name))
    }

    fn view_definition(
        &self,
        name: &str,
    ) -> std::result::Result<Option<crate::catalog::ViewDef>, SqlSurfaceError> {
        delegate_src!(self, view_definition(name))
    }

    fn table_columns(
        &self,
        name: &str,
    ) -> std::result::Result<Option<Vec<String>>, SqlSurfaceError> {
        delegate_src!(self, table_columns(name))
    }

    fn table_is_allocated(&self, name: &str) -> std::result::Result<bool, SqlSurfaceError> {
        delegate_src!(self, table_is_allocated(name))
    }

    fn table_has_non_byte_collation(
        &self,
        name: &str,
    ) -> std::result::Result<bool, SqlSurfaceError> {
        delegate_src!(self, table_has_non_byte_collation(name))
    }

    fn table_materialization_hazards(
        &self,
        name: &str,
    ) -> std::result::Result<crate::catalog::TableMaterializationHazards, SqlSurfaceError> {
        delegate_src!(self, table_materialization_hazards(name))
    }

    fn table_star_columns(
        &self,
        name: &str,
    ) -> std::result::Result<Option<Vec<String>>, SqlSurfaceError> {
        delegate_src!(self, table_star_columns(name))
    }

    fn materialized_view_columns(
        &self,
        name: &str,
    ) -> std::result::Result<Option<Vec<crate::catalog::ColumnDef>>, SqlSurfaceError> {
        delegate_src!(self, materialized_view_columns(name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_is_restored_on_drop_and_nests() {
        assert_eq!(current_view_name(), None);
        let outer = ViewWriteScope::enter("v1", vec![1]);
        assert_eq!(current_view_name().as_deref(), Some("v1"));
        {
            let inner = ViewWriteScope::enter("v2", vec![2]);
            assert_eq!(current_view_name().as_deref(), Some("v2"));
            assert!(!inner.mismatched());
        }
        assert_eq!(current_view_name().as_deref(), Some("v1"));
        assert!(!outer.mismatched());
        drop(outer);
        assert_eq!(current_view_name(), None);
    }
}
