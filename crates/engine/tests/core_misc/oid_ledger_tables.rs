//! OID 台帳の 2 表（`oid_ledger_forward`・`oid_ledger_reverse`）が、整合検査・スナップショット・
//! 論理ダンプで未知の表として拒否されないことと、台帳を使わない DB に表を作らないことの結合テスト
//! （Issue #4374。親 #3344。設計記録: `docs/design/system-catalog-tenant-boundary.md` D4）。
//!
//! 表は engine の書き込み経路が後続の子 Issue まで無いため、DB を閉じて redb で直接書く。

// 許可（clippy::disallowed_methods）: 外部クレートとして redb を直接開き、台帳の表を生で作る。
#![allow(clippy::disallowed_methods)]

use engine::catalog::ddl_export::SchemaDdlScope;
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::storage::{FindingKind, IntegrityOptions, Storage, Visibility};
use redb::{Database, ReadableDatabase, TableDefinition};

use crate::temp_db::{unique_db_path, CleanupGuard};

const TENANT: &str = "tenant-ledger";
const OID: u32 = 1 << 30;

const FORWARD: TableDefinition<(&str, u8, &str), &[u8]> =
    TableDefinition::new("oid_ledger_forward");
const REVERSE: TableDefinition<(&str, u64), &[u8]> = TableDefinition::new("oid_ledger_reverse");

fn table_names(path: &std::path::Path) -> Vec<String> {
    let db = Database::open(path).expect("open redb");
    let w = db.begin_write().expect("write");
    let names = w
        .list_tables()
        .expect("list")
        .map(|h| redb::TableHandle::name(&h).to_string())
        .collect();
    w.abort().expect("abort");
    names
}

fn write_ledger(path: &std::path::Path) {
    let db = Database::create(path).expect("redb");
    let w = db.begin_write().expect("begin");
    {
        let mut f = w.open_table(FORWARD).expect("fwd");
        f.insert((TENANT, 2u8, "t"), [1u8, 0, 0, 0, 0x40].as_slice())
            .expect("insert");
        let mut r = w.open_table(REVERSE).expect("rev");
        r.insert((TENANT, u64::from(OID)), [1u8, 2, b't'].as_slice())
            .expect("insert");
    }
    w.commit().expect("commit");
}

// 拒否の消失（未知の形として拒否されないこと）を確かめるテスト。
// intentional: docs/design/rejection-pin-annotation.md
#[test]
fn ledger_tables_pass_integrity_snapshot_and_dump() {
    let path = unique_db_path("oid-ledger-ints");
    let _g = CleanupGuard(path.clone());
    drop(Storage::open(&path).expect("create"));
    write_ledger(&path);
    // 出力先の親は共有でない（0700）ディレクトリにする。
    let out_dir = crate::temp_db::TempDir::new("oid-ledger-ints-out");
    let copy = out_dir.path().join("out.redb");
    let storage = Storage::open(&path).expect("reopen");
    let report = storage
        .verify_integrity(&IntegrityOptions::default())
        .expect("verify");
    assert_eq!(report.total(FindingKind::UnsupportedTableType), 0);
    assert_eq!(report.total(FindingKind::TableUnreadable), 0);
    assert!(report.is_consistent());
    storage.export_snapshot(&copy).expect("snapshot");
    drop(storage);
    let names = table_names(&copy);
    assert!(names.iter().any(|n| n == "oid_ledger_forward"));
    assert!(names.iter().any(|n| n == "oid_ledger_reverse"));
    let rt = Database::open(&copy).expect("open copy");
    let rt = rt.begin_read().expect("read");
    let rev = rt.open_table(REVERSE).expect("rev");
    assert!(redb::ReadableTable::get(&rev, (TENANT, u64::from(OID)))
        .expect("get")
        .is_some());
    drop(rev);
    drop(rt);

    let core = EngineCore::from_storage(
        Storage::open(&path).expect("reopen"),
        Box::new(CpuScalarProvider),
    );
    core.export_schema_ddl(&SchemaDdlScope::shared_and_tenant(TENANT), |_| {
        Ok::<(), std::convert::Infallible>(())
    })
    .unwrap_or_else(|_| panic!("ledger tables must be classified, not rejected"));
}

#[test]
fn db_without_ledger_never_gets_ledger_tables() {
    let path = unique_db_path("oid-ledger-absent");
    let _g = CleanupGuard(path.clone());
    {
        let core = EngineCore::from_storage(
            Storage::open(&path).expect("open"),
            Box::new(CpuScalarProvider),
        );
        let ctx =
            PolicyContext::with_visibilities(TENANT, [Visibility::Public, Visibility::Private])
                .expect("tenant");
        let mut session = SessionState::default();
        session.allow_ddl();
        for sql in [
            "CREATE TABLE t (id BIGINT PRIMARY KEY, v VECTOR(2))",
            "INSERT INTO t (id, v) VALUES (1, '[0.1,0.2]')",
            "SELECT id FROM t",
        ] {
            core.execute_sql_in_session(&ctx, &mut session, sql)
                .unwrap_or_else(|e| panic!("{sql}: {}", e.wire_code()));
        }
    }
    let names = table_names(&path);
    assert!(!names.is_empty());
    assert!(
        !names.iter().any(|n| n.starts_with("oid_ledger_")),
        "{names:?}"
    );
}
