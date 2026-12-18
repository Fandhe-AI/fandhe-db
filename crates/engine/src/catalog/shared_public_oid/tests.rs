//! `catalog::shared_public_oid` の試験（Issue #4384）。

use super::*;
use crate::kernel::CpuScalarProvider;
use crate::storage::Storage;
use crate::test_util::temp_db::TempDir;

#[test]
fn no_scheme_is_available_in_the_current_configuration() {
    assert_eq!(
        shared_public_oid_scheme(),
        SharedPublicOidScheme::Unavailable(UnavailableReason::NoQuotaBudgetPath)
    );
    assert!(!system_catalog_may_enable());
}

#[test]
fn core_reports_the_catalog_as_disabled_with_a_fixed_reason() {
    let dir = TempDir::new("shared-public-oid-avail");
    let core = EngineCore::from_storage(
        Storage::open(dir.db_path()).expect("open"),
        Box::new(CpuScalarProvider),
    );
    let SystemCatalogAvailability::Disabled { reason } = core.system_catalog_availability();
    assert_eq!(reason, DISABLED_REASON);
    assert!(reason.is_ascii());
    assert!(!reason.chars().any(|c| c.is_ascii_digit()));
}
