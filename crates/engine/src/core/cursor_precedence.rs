//! 持ち越したカーソルへの操作の応答の優先順位（ADR `sql-cursor-with-hold.md` D2 の行 1〜8・Issue #4410）を
//! 結線する 1 か所。行 5〜7 はここの [`EngineCore::apply_cursor_precedence`] だけが表の順に適用する。
//!
//! 行 1〜4・8 は文の共通の入口とメッセージ層にあり、ここでは判定しない（[`PrecedenceRow`] の各行に判定箇所を書く）。

use super::EngineCore;
use crate::policy::PolicyContext;
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::cursor::FetchDirection;
use crate::sql::cursor_recheck::{check_caller, recheck_at_operation, HeldCursorInvalidated};
use crate::sql::mode::SessionState;
use crate::sql::transaction::{HeldLookup, SessionTransaction, TransactionStatus};
use crate::sql::SqlOutcome;
use std::cell::Cell;

/// 優先順位の表の行。上の行から順に適用し、上の行が勝つ。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PrecedenceRow {
    /// 行 1: Tx の持続時間の期限切れの通知（`54000`）。SQL は `execute_sql_in_txn_unscrubbed` の parse 前判定、
    /// wire は Parse・Bind・Describe・Execute の先頭の `Failed` ゲート。
    ExpiryNotice = 1,
    /// 行 2: 失敗済みの Tx（`25P02`）。判定箇所は行 1 と同じ。
    FailedTx = 2,
    /// 行 3: 構文・引数の検証。判定箇所は parse。
    Parse = 3,
    /// 行 4: 文数・持続時間の上限。判定箇所は `execute_parsed_in_txn_inner` の `check_and_register_statement`。
    StatementLimit = 4,
    /// 行 5: 個体の照合（名前・世代・id・ロール・`PolicyContext`。`34000`。閉じない）。判定箇所は本モジュール。
    Identity = 5,
    /// 行 6: D4 の再検査（`55000`・`42501`。失敗した個体は閉じる）。判定箇所は本モジュール。
    Recheck = 6,
    /// 行 7: 登録簿の契約（保持行・後退走査・`ALL` の上限）。判定箇所は `CursorRegistry::checked_cursor_mut` と
    /// `fetch` だけ。`57014` の確認点は再検査の呼び出し先に無いため置かない（見つかれば行 6 と行 7 の間へ足す）。
    Registry = 7,
    /// 行 8: 応答を届けられなかった個体の閉鎖。判定箇所は wire の応答経路（`close_moved`・`set_state`）。
    Delivery = 8,
}

/// カーソルへの操作の種類。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorOperation {
    /// SQL の `FETCH`（拡張クエリの最初の Execute を含む）。
    Fetch { direction: FetchDirection },
    /// SQL の `MOVE`。
    Move { direction: FetchDirection },
    /// SQL の `CLOSE <name>`。
    Close,
    /// SQL の `CLOSE ALL`。
    CloseAll,
    /// wire の Bind。
    Bind,
    /// wire の Describe(Statement)。
    DescribeStatement,
    /// wire の Describe(Portal)。
    DescribePortal,
    /// wire の中断 portal の再開。
    Resume,
}

impl CursorOperation {
    /// この操作に適用する最後の行。
    pub const fn last_row(self) -> PrecedenceRow {
        match self {
            Self::CloseAll => PrecedenceRow::StatementLimit,
            Self::Close | Self::Bind => PrecedenceRow::Identity,
            Self::DescribeStatement | Self::DescribePortal => PrecedenceRow::Recheck,
            Self::Fetch { .. } | Self::Move { .. } | Self::Resume => PrecedenceRow::Registry,
        }
    }
}

/// wire の確認だけの入口が受ける操作（位置を動かさない）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorCheck {
    Bind,
    DescribeStatement,
    DescribePortal,
    Resume,
}

impl From<CursorCheck> for CursorOperation {
    fn from(c: CursorCheck) -> Self {
        match c {
            CursorCheck::Bind => Self::Bind,
            CursorCheck::DescribeStatement => Self::DescribeStatement,
            CursorCheck::DescribePortal => Self::DescribePortal,
            CursorCheck::Resume => Self::Resume,
        }
    }
}

/// portal が束縛した個体の期待値。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoundCursor {
    /// Bind 時に記録した個体識別子。
    pub id: u64,
    /// Bind 時の Tx 世代が現在も一致するか（wire だけが知る）。
    pub generation_ok: bool,
}

/// 操作の対象。`bound` が `Some` のとき行 5 で個体を照合する。
#[derive(Debug, Clone, Copy)]
pub struct CursorTarget<'a> {
    pub name: &'a str,
    pub bound: Option<BoundCursor>,
}

impl<'a> CursorTarget<'a> {
    /// 束縛の無い対象（SQL 文）。
    pub fn named(name: &'a str) -> Self {
        Self { name, bound: None }
    }
}

/// 最初の Execute が engine へ渡す、portal の束縛の期待値（文の区間だけ有効）。
#[derive(Clone, Copy)]
enum ScopeState {
    /// 張られていない（SQL 文）。
    Unset,
    /// `FETCH` なのに束縛が無い。fail-closed で `34000`。
    Missing,
    Bound(BoundCursor),
}

thread_local! {
    static SCOPE: Cell<ScopeState> = const { Cell::new(ScopeState::Unset) };
}

/// 最初の Execute の区間だけ、portal の束縛の期待値を engine の `FETCH` へ渡す RAII。drop で元へ戻す。
pub struct BoundCursorScope {
    prev: ScopeState,
}

impl BoundCursorScope {
    /// `None` は「束縛が無い」（`34000`）を表す。
    pub fn enter(bound: Option<BoundCursor>) -> Self {
        let state = bound.map_or(ScopeState::Missing, ScopeState::Bound);
        Self {
            prev: SCOPE.with(|s| s.replace(state)),
        }
    }
}

impl Drop for BoundCursorScope {
    fn drop(&mut self) {
        SCOPE.with(|s| s.set(self.prev));
    }
}

/// 行 7 の `ALL` の上限。本番は既定値をそのまま使う。
#[cfg(not(test))]
fn fetch_max_rows(default: usize) -> usize {
    default
}

/// 試験ビルドだけ、行 7 の `ALL` の上限をフックで下げられる（SQL からは `DECLARE` の時点で行数が切られ到達できない）。
#[cfg(test)]
fn fetch_max_rows(default: usize) -> usize {
    FETCH_MAX_ROWS.with(Cell::get).unwrap_or(default)
}

#[cfg(test)]
thread_local! {
    static FETCH_MAX_ROWS: Cell<Option<usize>> = const { Cell::new(None) };
}

impl EngineCore {
    /// 行 5〜7 を表の順に適用して操作を実行する（`Fetch`／`Move`／`Close`／`CloseAll`）。
    /// - 前提: 行 1〜4 は呼び出し元の入口で判定済み。`Failed` の Tx は `25P02` で何もしない（`54000` を消費しない）
    /// - 行 5 → 表の外の `0A000`（DDL 後の版照合）→ 行 6 → 行 7 の順。`CLOSE` は行 5 まで、`CLOSE ALL` は行を判定しない
    pub(super) fn apply_cursor_precedence(
        &self,
        ctx: &PolicyContext,
        session: &SessionState,
        txn: &mut SessionTransaction<'_>,
        op: CursorOperation,
        name: &str,
    ) -> Result<SqlOutcome, SqlSurfaceError> {
        if op == CursorOperation::CloseAll {
            if txn.status() == TransactionStatus::Failed {
                return Err(SqlSurfaceError::InFailedSqlTransaction);
            }
            txn.close_all_cursors()?;
            return Ok(SqlOutcome::CloseCursor);
        }
        let target = match (op, SCOPE.with(Cell::get)) {
            (CursorOperation::Fetch { .. }, ScopeState::Bound(b)) => CursorTarget {
                name,
                bound: Some(b),
            },
            (CursorOperation::Fetch { .. }, ScopeState::Missing) => {
                return Err(SqlSurfaceError::invalid_cursor_name())
            }
            _ => CursorTarget::named(name),
        };
        self.gate_rows_5_to_6(ctx, session, txn, op, &target)?;
        match op {
            CursorOperation::Fetch { direction } => {
                let max = fetch_max_rows(self.result_limits.max_result_rows());
                Ok(SqlOutcome::Fetch(txn.fetch_cursor(name, direction, max)?))
            }
            CursorOperation::Move { direction } => {
                Ok(SqlOutcome::Move(txn.move_cursor(name, direction)?))
            }
            CursorOperation::Close => {
                txn.close_cursor(name)?;
                Ok(SqlOutcome::CloseCursor)
            }
            _ => Err(SqlSurfaceError::Internal {
                detail: "internal error".to_string(),
            }),
        }
    }

    /// wire の確認だけの入口（Bind・Describe・中断 portal の再開）。位置は動かさない。
    /// 適用する行は [`CursorOperation::last_row`]（再開の行 7 は自分の portal なので対象外）。
    pub fn check_cursor_operation_in_txn(
        &self,
        ctx: &PolicyContext,
        session: &SessionState,
        txn: &mut SessionTransaction<'_>,
        check: CursorCheck,
        target: &CursorTarget<'_>,
    ) -> Result<(), SqlSurfaceError> {
        // wire は準備済み文の入口より前にこれを呼ぶので、削除されたロールはここでも拒否する（`25P02` は先）。
        if txn.status() != TransactionStatus::Failed {
            self.require_switched_role_exists(
                Some(ctx.tenant_id()),
                session,
                txn.role_catalog_writer(),
            )?;
        }
        self.gate_rows_5_to_6(ctx, session, txn, check.into(), target)
    }

    /// 行 5 → 表の外の `0A000` → 行 6。
    fn gate_rows_5_to_6(
        &self,
        ctx: &PolicyContext,
        session: &SessionState,
        txn: &mut SessionTransaction<'_>,
        op: CursorOperation,
        target: &CursorTarget<'_>,
    ) -> Result<(), SqlSurfaceError> {
        if txn.status() == TransactionStatus::Failed {
            return Err(SqlSurfaceError::InFailedSqlTransaction);
        }
        let name = target.name;
        // 行 5: 個体の照合。閉じない。
        if let Some(b) = target.bound {
            if !b.generation_ok || txn.cursor_id(name) != Some(b.id) {
                return Err(SqlSurfaceError::invalid_cursor_name());
            }
        }
        match txn.held_cursor_lookup(name)? {
            HeldLookup::NotHeld => {}
            HeldLookup::HeldWithoutPremise => match op {
                CursorOperation::Bind => return Err(SqlSurfaceError::CursorNoLongerValid),
                // 記録の無い個体は閉じられる側に倒す。
                CursorOperation::Close => return Ok(()),
                _ => {}
            },
            HeldLookup::Held(premise) => {
                check_caller(premise, session, ctx).map_err(|inv| inv.into_error())?;
            }
        }
        if op.last_row() < PrecedenceRow::Recheck {
            return Ok(());
        }
        // 表の外の既存ゲート（同じ Tx で DDL を積んだ後の `0A000`）。
        txn.check_cursor_catalog_view(name)?;
        // 行 6: D4 の再検査。Tx 登録簿の個体には掛けない。
        let verdict = match txn.held_cursor_lookup(name)? {
            HeldLookup::NotHeld => return Ok(()),
            HeldLookup::HeldWithoutPremise => Err(HeldCursorInvalidated::PremiseChanged),
            HeldLookup::Held(premise) => {
                recheck_at_operation(&self.storage, txn.write_txn(), premise, session, ctx)
            }
        };
        match verdict {
            Ok(()) => Ok(()),
            Err(inv) => {
                if inv.closes_cursor() {
                    txn.close_held_cursor(name);
                }
                Err(inv.into_error())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENGINE_SOURCES: [(&str, &str); 2] = [
        ("core.rs", include_str!("../core.rs")),
        ("cursor_precedence.rs", include_str!("cursor_precedence.rs")),
    ];

    /// 行の判定と登録簿の操作を呼ぶのは、本モジュールだけ（定義と本ファイルの試験を除く）。
    #[test]
    fn precedence_calls_live_only_in_this_module() {
        let (_, core_rs) = ENGINE_SOURCES[0];
        let calls = [
            "check_caller(",
            "recheck_at_operation(",
            "close_held_cursor(",
            "held_cursor_lookup(",
            "txn.fetch_cursor(",
            "txn.move_cursor(",
            "txn.close_cursor(",
            "txn.close_all_cursors(",
            "check_cursor_catalog_view(",
        ];
        for call in calls {
            let hits: Vec<&str> = core_rs
                .lines()
                .filter(|l| l.contains(call))
                .filter(|l| !l.trim_start().starts_with("//"))
                .collect();
            assert!(hits.is_empty(), "core.rs calls {call}: {hits:?}");
        }
    }

    /// 操作ごとに適用する最後の行を固定する。
    #[test]
    fn last_row_per_operation() {
        let d = FetchDirection::Current { backward: false };
        assert_eq!(
            CursorOperation::CloseAll.last_row(),
            PrecedenceRow::StatementLimit
        );
        assert_eq!(CursorOperation::Close.last_row(), PrecedenceRow::Identity);
        assert_eq!(CursorOperation::Bind.last_row(), PrecedenceRow::Identity);
        assert_eq!(
            CursorOperation::DescribeStatement.last_row(),
            PrecedenceRow::Recheck
        );
        assert_eq!(
            CursorOperation::DescribePortal.last_row(),
            PrecedenceRow::Recheck
        );
        for op in [
            CursorOperation::Fetch { direction: d },
            CursorOperation::Move { direction: d },
            CursorOperation::Resume,
        ] {
            assert_eq!(op.last_row(), PrecedenceRow::Registry);
        }
    }

    use crate::kernel::CpuScalarProvider;
    use crate::sql::exec::Cell as SqlCell;
    use crate::storage::{Storage, Visibility};
    use std::sync::Arc;

    struct HookReset;
    impl Drop for HookReset {
        fn drop(&mut self) {
            FETCH_MAX_ROWS.with(|c| c.set(None));
        }
    }

    fn ctx() -> PolicyContext {
        PolicyContext::with_visibilities("alice", [Visibility::Public, Visibility::Private])
            .expect("valid tenant")
    }

    fn world(tag: &str) -> (Arc<EngineCore>, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "cursor-precedence-{tag}-{}-{:?}.redb",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_file(&path);
        let core = Arc::new(EngineCore::from_storage(
            Storage::open(&path).expect("open storage"),
            Box::new(CpuScalarProvider),
        ));
        let mut s = SessionState::default();
        s.allow_ddl();
        assert!(s.bind_resolution_tenant("alice"));
        let mut run = |sql: &str| {
            core.execute_sql_in_session(&ctx(), &mut s, sql)
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
        };
        run("CREATE TABLE tb (n INTEGER)");
        for i in 1..=3 {
            run(&format!(
                "INSERT INTO tb (n) VALUES ({i}) USING OPERATION_ID 'seed-{i}'"
            ));
        }
        (core, path)
    }

    fn run<'a>(
        core: &'a EngineCore,
        s: &mut SessionState,
        txn: &mut SessionTransaction<'a>,
        sql: &str,
    ) -> Result<SqlOutcome, SqlSurfaceError> {
        core.execute_sql_in_txn(&ctx(), s, txn, sql)
    }

    fn first_n(out: SqlOutcome) -> i64 {
        match out {
            SqlOutcome::Fetch(r) => match r.rows.first().and_then(|row| row.cells.first()) {
                Some(SqlCell::SignedInteger(n)) => *n,
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        }
    }

    /// 行 7: `FETCH ALL` の上限超過は `54000`。savepoint があれば復帰でき、位置は動かない。`MOVE ALL` は対象外。
    #[test]
    fn fetch_all_over_limit_is_54000_and_recoverable_with_savepoint() {
        let (core, path) = world("row7");
        let mut s = SessionState::default();
        s.allow_ddl();
        assert!(s.bind_resolution_tenant("alice"));
        let mut txn = core.new_session_transaction();
        run(&core, &mut s, &mut txn, "BEGIN").expect("begin");
        run(
            &core,
            &mut s,
            &mut txn,
            "DECLARE c CURSOR FOR SELECT n FROM tb ORDER BY n LIMIT 100",
        )
        .expect("declare");
        run(&core, &mut s, &mut txn, "SAVEPOINT s1").expect("savepoint");
        {
            FETCH_MAX_ROWS.with(|c| c.set(Some(1)));
            let _reset = HookReset;
            let e = run(&core, &mut s, &mut txn, "FETCH ALL FROM c").expect_err("limit");
            assert_eq!(e.wire_code(), "54000");
            assert!(!e.to_string().contains("100"));
        }
        assert_eq!(txn.status(), TransactionStatus::Failed);
        run(&core, &mut s, &mut txn, "ROLLBACK TO s1").expect("recover");
        let out = run(&core, &mut s, &mut txn, "FETCH 1 FROM c").expect("fetch");
        assert_eq!(first_n(out), 1);
        {
            FETCH_MAX_ROWS.with(|c| c.set(Some(1)));
            let _reset = HookReset;
            run(&core, &mut s, &mut txn, "MOVE ALL FROM c").expect("move all");
        }
        drop(txn);
        let _ = std::fs::remove_file(path);
    }

    /// 束縛の無い `FETCH`（`enter(None)`）は engine が `34000` で拒否し、位置を動かさない。
    #[test]
    fn fetch_without_binding_is_34000() {
        let (core, path) = world("missing");
        let mut s = SessionState::default();
        assert!(s.bind_resolution_tenant("alice"));
        let mut txn = core.new_session_transaction();
        run(&core, &mut s, &mut txn, "BEGIN").expect("begin");
        run(
            &core,
            &mut s,
            &mut txn,
            "DECLARE c CURSOR FOR SELECT n FROM tb ORDER BY n LIMIT 100",
        )
        .expect("declare");
        {
            let _scope = BoundCursorScope::enter(None);
            let e = run(&core, &mut s, &mut txn, "FETCH 1 FROM c").expect_err("missing");
            assert_eq!(e.wire_code(), "34000");
        }
        run(&core, &mut s, &mut txn, "ROLLBACK").expect("rollback");
        drop(txn);
        let _ = std::fs::remove_file(path);
    }

    /// 行 7: savepoint が無ければ復帰できない `Failed`。
    #[test]
    fn fetch_all_over_limit_without_savepoint_is_failed() {
        let (core, path) = world("row7b");
        let mut s = SessionState::default();
        assert!(s.bind_resolution_tenant("alice"));
        let mut txn = core.new_session_transaction();
        run(&core, &mut s, &mut txn, "BEGIN").expect("begin");
        run(
            &core,
            &mut s,
            &mut txn,
            "DECLARE c CURSOR FOR SELECT n FROM tb LIMIT 100",
        )
        .expect("declare");
        FETCH_MAX_ROWS.with(|c| c.set(Some(1)));
        let _reset = HookReset;
        let e = run(&core, &mut s, &mut txn, "FETCH ALL FROM c").expect_err("limit");
        assert_eq!(e.wire_code(), "54000");
        assert_eq!(txn.status(), TransactionStatus::Failed);
        let e = run(&core, &mut s, &mut txn, "ROLLBACK TO s1").expect_err("failed");
        assert_eq!(e.wire_code(), "25P02");
        drop(txn);
        let _ = std::fs::remove_file(path);
    }
}
