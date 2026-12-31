//! 書き込みの文が占有の前に見た、行ポリシーの控え（RLS-12・SQL-51 のポインタ。Issue #4675。設計記録:
//! `docs/design/privilege-check-paths.md` の「占有の後の再判定」節）。
//!
//! 役割: 占有の前の確定状態から行を選んで書く文（自動コミットの `INSERT ... SELECT`）は、占有の後も有効な行ポリシーで
//! 選んだ行だけを書く。読んだときの状態を控え、占有の直後に照合し、変わっていれば `40001` で拒否する。
//!
//! 契約: 控えは、行を読むためにポリシーを引く入口（[`crate::sql::row_policy`] の `policies_apply`・`resolve_row_policy`）が、
//! 判定と同じ読み取り元から作り、文の区間（`privilege_gate/writer_recheck.rs`）に置く。文の形では選ばない。照合は
//! 自テナントの状態だけを見て、読めなければ拒否する。

use std::collections::BTreeMap;

use crate::catalog::policy::{list_policies_in_source, PolicyCommand};
use crate::catalog::row_security::{row_security_state_in_txn, RowSecurityState};
use crate::catalog::visibility_revision::visibility_revisions_in_txn;
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::policy_applicability::{current_policy_role, retain_applicable_for, NotApplicable};
use crate::storage::read_source::ReadSource;

/// 表 1 つの、読み取りの可視性を決める状態。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Stamp {
    state: RowSecurityState,
    /// 状態・ポリシーが変わるたびに進む版。
    revisions: (u64, u64),
    /// 現在のロールの読み取りに効くポリシーの内部 ID（ロールの所属・対象ロールの変更が現れる）。
    applicable: Result<Vec<u64>, NotApplicable>,
}

/// `(テナント, 表)` ごとの、最初に読んだときの状態。
#[derive(Debug, Clone, Default)]
pub(crate) struct PolicyReads(BTreeMap<(String, String), Stamp>);

impl PolicyReads {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn contains(&self, tenant: &str, table: &str) -> bool {
        self.0.keys().any(|(t, name)| t == tenant && name == table)
    }

    pub(crate) fn insert(&mut self, tenant: &str, table: &str, stamp: Stamp) {
        self.0
            .insert((tenant.to_string(), table.to_string()), stamp);
    }

    /// 占有を取った後の確定状態 `src` と照合する。変わっていれば `40001`。
    pub(crate) fn recheck_in_txn<R: ReadSource>(&self, src: &R) -> Result<(), SqlSurfaceError> {
        for ((tenant, table), before) in &self.0 {
            if Self::stamp(src, tenant, table)? != *before {
                return Err(SqlSurfaceError::SerializationFailure);
            }
        }
        Ok(())
    }

    /// `src` の現在の状態。
    pub(crate) fn stamp<R: ReadSource>(
        src: &R,
        tenant: &str,
        table: &str,
    ) -> Result<Stamp, SqlSurfaceError> {
        let unreadable = |_| SqlSurfaceError::Internal {
            detail: "row-level security policy could not be applied".to_string(),
        };
        let state = row_security_state_in_txn(src, tenant, table).map_err(unreadable)?;
        let mut defs = if state.enabled {
            list_policies_in_source(src, tenant, table).map_err(unreadable)?
        } else {
            Vec::new()
        };
        // 書き込みだけに効くポリシーは、読んだ行を変えない。
        defs.retain(|d| matches!(d.command, PolicyCommand::Select | PolicyCommand::All));
        let select = [PolicyCommand::Select];
        Ok(Stamp {
            state,
            revisions: visibility_revisions_in_txn(src, table, tenant).map_err(unreadable)?,
            applicable: retain_applicable_for(src, tenant, current_policy_role(), defs, &select)
                .map(|defs| defs.iter().map(|d| d.id).collect()),
        })
    }
}
