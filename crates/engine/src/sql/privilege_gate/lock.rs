//! `LOCK [TABLE]` の権限検査（SQL-38・SQL-40・RLS-12 のポインタ。Issue #4675。設計記録:
//! `docs/design/privilege-check-paths.md` の「`LOCK TABLE` の権限」節）。
//!
//! 呼び出し元は `core/lock_exec.rs` だけで、占有の前（確定済みスナップショット）と後（write txn）の両方から同じ関数を呼ぶ。
//! 判定は `postgres:17.11` の実測に合わせる:
//! - モードごとに決まる権限の**どれか 1 つ**を表単位で持てばよい（[`lock_mode_bits`]）。列単位の付与は数えない。
//! - ビューは、ビュー自身を実行者の権限で、本文が読む表・ビューをそのビューの所有者の権限で判定する。ほかの文と同じ判定
//!   （[`super::view_body`]）を使い、求める権限だけが違う。
//! - 現在ロールが未束縛の主体は、ほかの文と同じくオブジェクト権限を判定しない。
//!
//! 拒否は固定文言の `42501` で、名前・ロールを含めない。

use crate::catalog::privilege::{
    PRIV_DELETE, PRIV_INSERT, PRIV_MAINTAIN, PRIV_SELECT, PRIV_TRUNCATE, PRIV_UPDATE,
};
use crate::catalog::ViewWriteSnapshot;
use crate::sql::allowlist::{SqlSurfaceError, TableLookup};
use crate::sql::lock_table::LockMode;
use crate::sql::mode::SessionState;
use crate::storage::read_source::ReadSource;

use super::view_body::{check_any, require_lockable_body};
use super::Principal;

/// `mode` を許す権限の集合（どれか 1 つでよい）。
fn lock_mode_bits(mode: LockMode) -> u16 {
    let any_mode = PRIV_UPDATE | PRIV_DELETE | PRIV_TRUNCATE | PRIV_MAINTAIN;
    match mode {
        LockMode::AccessShare => any_mode | PRIV_INSERT | PRIV_SELECT,
        LockMode::RowShare | LockMode::RowExclusive => any_mode | PRIV_INSERT,
        LockMode::ShareUpdateExclusive
        | LockMode::Share
        | LockMode::ShareRowExclusive
        | LockMode::Exclusive
        | LockMode::AccessExclusive => any_mode,
    }
}

/// `LOCK` の対象 1 件の判定。`Ok(false)` は表でもビューでもない（不在・種別違い。応答は呼び出し元が分類する）。
pub(crate) fn check_lock_target<R: ReadSource>(
    src: &R,
    tenant: &str,
    session: &SessionState,
    mode: LockMode,
    name: &str,
) -> Result<bool, SqlSurfaceError> {
    let catalog = ViewWriteSnapshot::over(src);
    let any_of = lock_mode_bits(mode);
    let executor = Principal::from_session(session);
    if catalog.table_exists(name)? {
        return check_any(src, tenant, &executor, name, any_of).map(|()| true);
    }
    if catalog.view_definition(name)?.is_none() {
        return Ok(false);
    }
    check_any(src, tenant, &executor, name, any_of)?;
    require_lockable_body(&executor, src, tenant, name, any_of).map(|()| true)
}
