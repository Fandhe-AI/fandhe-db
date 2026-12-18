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
        let dir = std::env::temp_dir().join(format!("sc-warn-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let core = EngineCore::from_storage(
            Storage::open(dir.join("a.redb")).expect("open"),
            Box::new(CpuScalarProvider),
        );
        let w = system_catalog_startup_warning(&core).expect("warning");
        assert_eq!(w, DISABLED_WARNING);
        assert!(!w.chars().any(|c| c.is_ascii_digit()));
        drop(core);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}
