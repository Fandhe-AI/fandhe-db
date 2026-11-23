//! 共有 write txn 上の `RENAME TO`・`RENAME COLUMN`・`ALTER COLUMN TYPE`（Issue #3552）の中断確認点の
//! 固定テスト。各確認点（`interrupt::check_now_reason_at` の名前）を通過ごとに 1 回ずつ期限超過にして、
//! 同じ名前の確認点で `CatalogError::Interrupted` になり、txn を破棄すると何も変わらないことを確かめる。
//! 確認点を消す・別の名前へ付け替える・順序を入れ替えると、較正した通過列が変わって落ちる。
//! 長い走査ループの確認点（間引き付き）は、スコープ内の最初の通過だけが時計を読むため、ここでは最初の通過だけを固定する。

use super::*;
use crate::interrupt::{
    clock_reads, schedule_clock_jump, take_site_log, DeadlineScope, StatementDeadline,
};

const HOUR: std::time::Duration = std::time::Duration::from_secs(3600);

fn tmp_storage(label: &str) -> (Storage, crate::test_util::temp_db::CleanupGuard) {
    let path = crate::test_util::temp_db::unique_db_path(label);
    let guard = crate::test_util::temp_db::CleanupGuard(path.clone());
    (Storage::open(&path).expect("open storage"), guard)
}

fn fixture(storage: &Storage) {
    let schema = TableSchema::new("t", vec![ColumnDef::new("a", ColumnType::Integer, false)]);
    storage.create_table(&schema).expect("create table");
}

fn into_catalog(e: AlterCheckError) -> CatalogError {
    match e {
        AlterCheckError::Catalog(c) => c,
        AlterCheckError::Sql(s) => panic!("unexpected sql error: {s:?}"),
    }
}

/// `run` を較正して時計を読んだ確認点の名前列が `expected` と一致することを確かめ、続いて各通過を
/// 1 回ずつ期限超過にして、その名前の確認点で最初に中断することを確かめる。
fn assert_reading_sites_fire(
    label: &str,
    expected: &[&str],
    run: impl Fn(&redb::WriteTransaction) -> Result<()>,
) {
    let (storage, _g) = tmp_storage(label);
    fixture(&storage);
    let calibrate = {
        let _d = DeadlineScope::install(StatementDeadline::after(std::time::Instant::now(), HOUR));
        let txn = storage.begin_write_txn().expect("begin");
        let _ = take_site_log();
        let base = clock_reads();
        run(&txn).expect("calibration run");
        (base, take_site_log())
    };
    let (base, log) = calibrate;
    let reading: Vec<(&str, u64)> = log
        .iter()
        .filter(|(_, before, after, _)| after > before)
        .map(|(name, before, _, _)| (*name, *before - base))
        .collect();
    let names: Vec<&str> = reading.iter().map(|(n, _)| *n).collect();
    assert_eq!(names, expected, "reading passes: {log:?}");
    for (site, left) in reading {
        let _d = DeadlineScope::install(StatementDeadline::after(std::time::Instant::now(), HOUR));
        let txn = storage.begin_write_txn().expect("begin");
        let _ = take_site_log();
        let _j = schedule_clock_jump(left, HOUR * 2);
        let err = run(&txn).expect_err("the targeted check fires");
        assert!(matches!(err, CatalogError::Interrupted(_)), "{err:?}");
        let fired: Vec<&str> = take_site_log()
            .iter()
            .filter(|r| r.3)
            .map(|r| r.0)
            .collect();
        assert_eq!(fired.first().copied(), Some(site), "{fired:?}");
        // txn は破棄する（commit しない）。何も確定していない。
        drop(txn);
        let schema = storage.get_table_schema("t").expect("t is untouched");
        assert_eq!(schema.columns.len(), 1);
        assert!(storage.get_table_schema("t2").is_err());
    }
}

#[test]
fn rename_table_checkpoints_each_fire_and_leave_nothing() {
    assert_reading_sites_fire(
        "rename-sites",
        &[
            "rename_views",
            "rename_index_defs",
            "rename_triggers",
            // 間引き付きの確認は、スコープ内の最初の通過だけが時計を読む（以降は 1024 回に 1 回）。
            "trigger_sweep",
            "rename_policies",
            "rename_row_security",
            "rename_acl",
            "rename_owners",
            "rename_key_indexes",
            "rename_key_indexes",
            "rename_ledgers",
            "rename_sequences",
            "rename_final",
        ],
        |txn| Storage::alter_table_rename_in_txn(txn, "t", "t2").map_err(into_catalog),
    );
}

#[test]
fn rename_column_checkpoints_each_fire_and_leave_nothing() {
    assert_reading_sites_fire(
        "rename-col-sites",
        &[
            "rename_column_acl",
            "rename_column_sequences",
            "rename_column_final",
        ],
        |txn| Storage::alter_table_rename_column_in_txn(txn, "t", "a", "b").map_err(into_catalog),
    );
}

#[test]
fn alter_column_type_checkpoints_each_fire_and_leave_nothing() {
    assert_reading_sites_fire(
        "alter-type-sites",
        &["alter_type_guards", "alter_type_final"],
        |txn| {
            Storage::alter_table_alter_column_type_collated_in_txn(
                txn,
                "t",
                "a",
                &ColumnType::BigInt,
                None,
                None,
            )
            .map_err(into_catalog)
        },
    );
}
