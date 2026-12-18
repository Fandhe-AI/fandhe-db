//! カタログが無効のまま起動することの警告（Issue #4384。設計記録:
//! `docs/design/system-catalog-tenant-boundary.md` D4 の U1）。
//!
//! 判定は構成だけで決まり、プライマリ・レプリカの両方で同じ。文言は英語の固定文言で、
//! テナント・OID・件数を含まない。

use engine::catalog::shared_public_oid::SystemCatalogAvailability;
use engine::core::EngineCore;

/// 起動時の警告文。カタログを有効にできる構成なら `None`。
pub fn system_catalog_startup_warning(core: &EngineCore) -> Option<&'static str> {
    match core.system_catalog_availability() {
        SystemCatalogAvailability::Disabled { .. } => Some(DISABLED_WARNING),
        // 将来の variant は、有効化の手順が整うまで警告側（fail-closed）に倒す。
        _ => Some(DISABLED_WARNING),
    }
}

/// 警告の固定文言。
pub const DISABLED_WARNING: &str = "wire-server: system catalog stays disabled: no allocation scheme for shared public object identifiers is available in this configuration";

#[cfg(test)]
mod tests {
    use super::*;
    use engine::kernel::CpuScalarProvider;
    use engine::storage::Storage;

    #[test]
    fn warns_with_a_fixed_message_without_tenant_or_counts() {
        let path = crate::test_util::unique_temp_path("sc-warn", ".redb");
        let core = EngineCore::from_storage(
            Storage::open(&path).expect("open"),
            Box::new(CpuScalarProvider),
        );
        let w = system_catalog_startup_warning(&core).expect("warning");
        assert_eq!(w, DISABLED_WARNING);
        assert!(!w.chars().any(|c| c.is_ascii_digit()));
        drop(core);
        let _ = std::fs::remove_file(&path);
    }
}
