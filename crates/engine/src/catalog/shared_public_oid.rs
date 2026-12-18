//! 共有の `public` のオブジェクトの OID の払い出し方式の判定（Issue #4384。設計記録:
//! `docs/design/system-catalog-tenant-boundary.md` D4 の U1）。
//!
//! 共有の `public` のオブジェクトは全テナントに見える。共有カウンタ 1 本で払い出すと、他テナントの
//! `public` の DDL の有無・回数・従属物の数が欠番と進み幅から観測できる（O1）。案 a（テナントのカウンタ）は
//! 可用性（K4）と作成の所要時間（K1・K5）を満たさず、案 d（作成時に乱数で引く）は時間差の条件（U2）を
//! 満たさず、総枠 T の管理経路と復元・昇格の後の非再利用（U3）の手段も無い。このため現状は採れる方式が
//! 無く、`public` のオブジェクトは OID を持たない。カタログ（段 1 以降）を有効にする判定（I2）は
//! [`system_catalog_may_enable`] を参照する。判定は構成だけで決まり、他テナントの状態・履歴に依存しない。

use crate::core::EngineCore;

/// 採れる払い出し方式が無い理由（固定の識別子）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnavailableReason {
    /// 案 d の総枠 T の管理経路と、復元・昇格の後の非再利用の手段が未整備で、案 a は K1・K4・K5 を満たさない。
    NoQuotaBudgetPath,
}

/// 共有の `public` の払い出し方式。方式を採るときは variant を足す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SharedPublicOidScheme {
    /// 採れる方式が無い構成。
    Unavailable(UnavailableReason),
}

/// 構成から払い出し方式を判定する。現状は常に [`SharedPublicOidScheme::Unavailable`]。
/// 総枠 T の永続化・管理経路・U3 の手段が入ったら、その有無を入力にして方式を返す。
pub(crate) const fn shared_public_oid_scheme() -> SharedPublicOidScheme {
    SharedPublicOidScheme::Unavailable(UnavailableReason::NoQuotaBudgetPath)
}

/// カタログ（段 1 以降）を有効にしてよいか。方式が無ければ偽（fail-closed）。
#[allow(dead_code)] // 段 1 以降（I2）が参照する
pub(crate) const fn system_catalog_may_enable() -> bool {
    !matches!(
        shared_public_oid_scheme(),
        SharedPublicOidScheme::Unavailable(_)
    )
}

/// カタログの可用性（起動時の警告・運用の照会用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SystemCatalogAvailability {
    /// 無効。`reason` は英語の固定文言で、テナント・OID・件数を含まない。
    Disabled { reason: &'static str },
}

/// [`SystemCatalogAvailability::Disabled`] の固定文言。
const DISABLED_REASON: &str =
    "no allocation scheme for shared public object identifiers is available in this configuration";

impl EngineCore {
    /// カタログ（`pg_catalog`・`information_schema`）の可用性を返す。構成だけで決まり、テナントに依存しない。
    pub fn system_catalog_availability(&self) -> SystemCatalogAvailability {
        match shared_public_oid_scheme() {
            SharedPublicOidScheme::Unavailable(_) => SystemCatalogAvailability::Disabled {
                reason: DISABLED_REASON,
            },
        }
    }
}

#[cfg(test)]
mod tests;
