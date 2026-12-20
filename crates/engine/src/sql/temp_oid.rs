//! 一時表とその従属物へ払い出すセッション内の OID（Issue #4381。
//! `docs/design/system-catalog-tenant-boundary.md` の D4・U4、`docs/design/temp-table.md`）。
//!
//! - 範囲は `2^31−2^24` 〜 `2^31−1`。永続の台帳の範囲とは重ならない。
//! - 払い出し器 [`SessionOidAllocator`] は [`crate::sql::temp_catalog::SessionTempCatalog`] が
//!   持つ（1 接続に 1 つ）。他セッション・他テナントの状態を読まず、永続化もしない。
//! - 払い出しは非トランザクション。`Clone` は同じカウンタを共有するため、ROLLBACK で一時
//!   カタログを復元しても、DROP・失敗の後も、払い出した値は戻らず再利用されない。
//! - 範囲が尽きたら固定文言の `54000` で拒否する。判定は自セッションのカウンタだけで決まる。
//! - 一時表の行型・配列型は作らないため、払い出す対象に含めない。

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use crate::sql::allowlist::SqlSurfaceError;

/// セッション内 OID の下端（`2^31−2^24`）。
pub(crate) const SESSION_OID_MIN: u32 = (1 << 31) - (1 << 24);

/// セッション内 OID の上端（`2^31−1`）。
pub(crate) const SESSION_OID_MAX: u32 = i32::MAX as u32;

/// 範囲に含まれる値の個数（`2^24`）。
const SESSION_OID_COUNT: u32 = SESSION_OID_MAX - SESSION_OID_MIN + 1;

/// 範囲が尽きたときの固定文言（数値・他セッションの情報を含めない）。
pub(crate) const SESSION_OID_EXHAUSTED: &str =
    "object identifier space for temporary objects in this session is exhausted";

/// セッション内の OID 払い出し器。中身は範囲の下端からの使用済みの数で、既定値（0）でも
/// 組み込みの範囲を払い出さない。
#[derive(Debug, Clone, Default)]
pub(crate) struct SessionOidAllocator {
    used: Arc<AtomicU32>,
}

impl SessionOidAllocator {
    /// 連続した `n` 個の値をまとめて確保する。上端を超える場合は何も確保せず `54000`。
    pub(crate) fn reserve(&self, n: u32) -> Result<OidBlock, SqlSurfaceError> {
        let exhausted = || SqlSurfaceError::payload_too_large(SESSION_OID_EXHAUSTED);
        let prev = self
            .used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(n).filter(|end| *end <= SESSION_OID_COUNT)
            })
            .map_err(|_| exhausted())?;
        Ok(OidBlock {
            next: SESSION_OID_MIN.checked_add(prev).ok_or_else(exhausted)?,
            remaining: n,
        })
    }

    /// 使用済みの数（試験用）。
    #[cfg(test)]
    pub(crate) fn used(&self) -> u32 {
        self.used.load(Ordering::Relaxed)
    }

    /// 使用済みの数を指定して作る（枯渇の試験用）。
    #[cfg(test)]
    pub(crate) fn with_used_for_test(used: u32) -> Self {
        Self {
            used: Arc::new(AtomicU32::new(used)),
        }
    }
}

/// [`SessionOidAllocator::reserve`] が確保した連続区間。先頭から順に渡す。
#[derive(Debug)]
pub(crate) struct OidBlock {
    next: u32,
    remaining: u32,
}

impl OidBlock {
    /// 次の値を返す。確保した数を超えて取り出すと `Internal`（到達しない想定。fail-closed）。
    pub(crate) fn take(&mut self) -> Result<u32, SqlSurfaceError> {
        if self.remaining == 0 {
            return Err(SqlSurfaceError::Internal {
                detail: "temporary oid block overrun".to_string(),
            });
        }
        let v = self.next;
        self.next = self.next.saturating_add(1);
        self.remaining -= 1;
        Ok(v)
    }
}
