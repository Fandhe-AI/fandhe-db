//! 論理ダンプの書き出し（`export_schema_ddl`・`export_logical_dump`）の文を、復元と同じ入口で空の DB へ流す試験用の道具
//! （RECOVER-16 のポインタ。Issue #3096・#4647）。
//!
//! 結合テスト（`tests/table_rls/main.rs`・`tests/sql_t40_up/main.rs`）が `#[path = ".../dump_replay.rs"] mod dump_replay;`
//! で取り込む。wire-server の `dump-restore`（版 3 の形式）と同じ振り分けをする: 計算の版の指示・印は次の文まで溜め、
//! 表・索引・ポリシーは `EngineCore::restore_definition` で指示・印と過不足なく照合し、ほかの `RESTORE` は
//! `apply_restore_directive`、残りは通常の SQL の入口へ渡す。失敗はその場で panic する。

use engine::catalog::ddl_export::restore_directive::{ArithmeticDirectives, TYPED_MARK_PREFIX};
use engine::core::{EngineCore, RestoredArithmetic};
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;

/// 復元先のテナントの文脈 `ctx`（可視性集合を含む）と `session` で文を順に流す。最後に [`Self::finish`] を呼ぶ。
pub struct DumpReplay<'a> {
    core: &'a EngineCore,
    ctx: PolicyContext,
    session: SessionState,
    pending: ArithmeticDirectives,
}

impl<'a> DumpReplay<'a> {
    pub fn new(core: &'a EngineCore, ctx: PolicyContext, mut session: SessionState) -> Self {
        session.allow_ddl();
        Self {
            core,
            ctx,
            session,
            pending: ArithmeticDirectives::default(),
        }
    }

    /// 1 文を流す。
    pub fn apply(&mut self, sql: &str) {
        if sql.starts_with(TYPED_MARK_PREFIX) {
            self.pending
                .push_typed(sql)
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
            return;
        }
        if sql.starts_with("RESTORE ARITHMETIC ") {
            self.pending
                .push(sql)
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
            return;
        }
        let creates = [
            "CREATE TABLE ",
            "CREATE INDEX ",
            "CREATE UNIQUE INDEX ",
            "CREATE POLICY ",
        ]
        .iter()
        .any(|p| sql.starts_with(p));
        if creates {
            let directives = std::mem::take(&mut self.pending);
            self.core
                .restore_definition(
                    &self.ctx,
                    &mut self.session,
                    sql,
                    RestoredArithmetic::Declared(&directives),
                )
                .unwrap_or_else(|e| panic!("{sql} must be restored: {e}"));
            return;
        }
        assert!(self.pending.is_empty(), "a directive has no target: {sql}");
        if sql.starts_with("RESTORE ") {
            self.core
                .apply_restore_directive(self.ctx.tenant_id(), sql)
                .unwrap_or_else(|e| panic!("restore directive must apply: {e}"));
        } else {
            self.core
                .execute_sql_in_session(&self.ctx, &mut self.session, sql)
                .unwrap_or_else(|e| panic!("{sql} must succeed: {e}"));
        }
    }

    /// 対象の文が続かない指示が残っていないことを確かめ、使ったセッションを返す。
    pub fn finish(self) -> SessionState {
        assert!(self.pending.is_empty(), "a directive has no target");
        self.session
    }
}
