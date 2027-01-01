//! `RENAME COLUMN` が GIN 索引を作り直さず、マーカーだけを付け替えることの試験（INDEX-8、Issue #4669）。
//!
//! 最も重い誤りは、欠けた索引を有効と判定して検索が行を取りこぼすこと。付け替えた索引が、同じ DB で作り直した
//! 索引とバイト列で一致することで確かめる。

use super::MARKER_SUBKEY;
use crate::core::EngineCore;
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::mode::SessionState;
use crate::storage::change_log::CaptureLimits;
use crate::storage::{
    apply_incremental_segments, chain_point_of, restore_to_point, PitrTarget, Storage, Visibility,
};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard, TempDir};
use redb::ReadableDatabase;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// 名前が前方一致する組（`t1` と `t10`）を含める。テナントの列挙が隣を飛ばさないことの確認。
const TENANTS: [&str; 3] = ["t1", "t10", "t2"];
const ROWS: i32 = 200;
/// 1 行の書き込みは収まり、[`ROWS`] 行分の索引の作り直しは収まらない上限。
const MAX_KEYS: usize = 100;

fn context(tenant: &str) -> (PolicyContext, SessionState) {
    let ctx = PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant");
    let mut session = SessionState::default();
    session.allow_ddl();
    (ctx, session)
}

fn exec(core: &EngineCore, tenant: &str, sql: &str) {
    let (ctx, mut session) = context(tenant);
    core.execute_sql_in_session(&ctx, &mut session, sql)
        .unwrap_or_else(|e| panic!("{tenant}: {sql}: {e}"));
}

/// 1 つの明示 Tx で `steps` を順に実行する。
fn exec_txn(core: &EngineCore, steps: &[&str]) {
    let (ctx, mut session) = context("t1");
    let mut txn = core.new_session_transaction();
    for sql in steps {
        core.execute_sql_in_txn(&ctx, &mut session, &mut txn, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

fn open(path: &Path, max_keys: Option<usize>) -> EngineCore {
    let mut storage = Storage::open(path).expect("open");
    let mut limits = CaptureLimits::default();
    limits.max_keys = max_keys.unwrap_or(limits.max_keys);
    storage.enable_change_log_with(limits).expect("enable");
    EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
}

/// jsonb 列 `a`（`jsonb_ops`・`jsonb_path_ops` の 2 索引）と `b`（1 索引）を持つ表を、全テナントに作る。
fn seed(core: &EngineCore, rows: i32) {
    for sql in [
        "CREATE TABLE g (id INT PRIMARY KEY, a JSONB, b JSONB, note INT)",
        "CREATE INDEX g_ops ON g USING gin (a)",
        "CREATE INDEX g_path ON g USING gin (a jsonb_path_ops)",
        "CREATE INDEX g_b ON g USING gin (b)",
    ] {
        exec(core, "t1", sql);
    }
    for tenant in TENANTS {
        let values: Vec<String> = (1..=rows)
            .map(|i| format!("({i}, '{{\"k\": {i}}}', '{{\"v\": \"{tenant}-{i}\"}}', 0)"))
            .collect();
        let sql = format!(
            "INSERT INTO g (id, a, b, note) VALUES {}",
            values.join(", ")
        );
        exec(core, tenant, &sql);
    }
}

type Entry = (String, Vec<u8>, Vec<u8>);

/// 3 つの索引の全テナント分の中身。
fn dump(core: &EngineCore) -> Vec<Vec<Entry>> {
    let txn = core.storage_handle().db().begin_read().expect("read");
    ["g_ops", "g_path", "g_b"]
        .iter()
        .map(|index| {
            let name = crate::catalog::user_gin_table_name(index);
            let table = txn
                .open_table(crate::catalog::user_gin_table_def(&name))
                .expect("index table");
            redb::ReadableTable::iter(&table)
                .expect("iter")
                .map(|e| {
                    let (k, v) = e.expect("entry");
                    let (tenant, subkey) = k.value();
                    (tenant.to_string(), subkey.to_vec(), v.value().to_vec())
                })
                .collect()
        })
        .collect()
}

fn dump_file(path: &Path) -> Vec<Vec<Entry>> {
    dump(&open(path, None))
}

/// 索引を消して作り直したものと一致すること。列の今の名前を `a`・`b` の順に受け取る。
fn assert_matches_rebuilt(core: &EngineCore, a: &str, b: &str) {
    let carried = dump(core);
    for (index, column, opclass) in [
        ("g_ops", a, ""),
        ("g_path", a, " jsonb_path_ops"),
        ("g_b", b, ""),
    ] {
        exec(core, "t1", &format!("DROP INDEX {index}"));
        let sql = format!("CREATE INDEX {index} ON g USING gin ({column}{opclass})");
        exec(core, "t1", &sql);
    }
    assert_eq!(carried, dump(core));
}

#[test]
fn writes_continue_after_renaming_a_gin_column() {
    let path = unique_db_path("gin-rename-writes");
    let _g = CleanupGuard(path.clone());
    seed(&open(&path, None), ROWS);
    let core = open(&path, Some(MAX_KEYS));
    exec(&core, "t1", "UPDATE g SET note = 1 WHERE id = 2");
    exec(&core, "t1", "ALTER TABLE g RENAME COLUMN a TO a2");
    for tenant in TENANTS {
        for sql in [
            "INSERT INTO g (id, a2, b, note) VALUES (900, '{}', '{}', 0)",
            "UPDATE g SET a2 = '{\"k\": 0}' WHERE id = 1",
            "UPDATE g SET note = 1 WHERE id = 1",
            "DELETE FROM g WHERE id = 3",
        ] {
            exec(&core, tenant, sql);
        }
    }
}

#[test]
fn carried_indexes_match_rebuilt_ones() {
    let path = unique_db_path("gin-rename-same");
    let _g = CleanupGuard(path.clone());
    let core = open(&path, None);
    seed(&core, 5);
    let before = dump(&core);
    exec(&core, "t1", "ALTER TABLE g RENAME COLUMN a TO a2");
    let after = dump(&core);
    assert_ne!(before[0], after[0], "the markers must name the new column");
    assert_eq!(
        before[2], after[2],
        "the index on the other column is untouched"
    );
    assert_matches_rebuilt(&core, "a2", "b");
}

#[test]
fn swapping_column_names_keeps_every_index_with_its_rows() {
    let path = unique_db_path("gin-rename-swap");
    let _g = CleanupGuard(path.clone());
    let core = open(&path, None);
    seed(&core, 5);
    for (from, to) in [("a", "tmp"), ("b", "a"), ("tmp", "b")] {
        exec(
            &core,
            "t1",
            &format!("ALTER TABLE g RENAME COLUMN {from} TO {to}"),
        );
    }
    assert_matches_rebuilt(&core, "b", "a");
}

#[test]
fn rolled_back_renames_leave_the_markers_as_they_were() {
    let path = unique_db_path("gin-rename-rollback");
    let _g = CleanupGuard(path.clone());
    let core = open(&path, None);
    seed(&core, 5);
    let before = dump(&core);
    let rename = "ALTER TABLE g RENAME COLUMN a TO a2";
    exec_txn(&core, &["BEGIN", rename, "ROLLBACK"]);
    assert_eq!(dump(&core), before);
    exec_txn(
        &core,
        &["BEGIN", "SAVEPOINT s", rename, "ROLLBACK TO s", "COMMIT"],
    );
    assert_eq!(dump(&core), before);
    exec_txn(&core, &["BEGIN", rename, "COMMIT"]);
    assert_matches_rebuilt(&core, "a2", "b");
}

/// `g_ops` の `tenant` のマーカーを `value` に置き換える。
fn set_marker(core: &EngineCore, tenant: &str, value: &[u8]) {
    let name = crate::catalog::user_gin_table_name("g_ops");
    let txn = core.storage_handle().db().begin_write().expect("write");
    {
        let mut table = txn
            .open_table(crate::catalog::user_gin_table_def(&name))
            .expect("index table");
        table
            .insert((tenant, MARKER_SUBKEY.as_slice()), value)
            .expect("insert");
    }
    txn.commit().expect("commit");
}

/// `g_ops` にマーカーを持つテナント。
fn marker_tenants(core: &EngineCore) -> Vec<String> {
    dump(core)[0]
        .iter()
        .filter(|(_, subkey, _)| subkey.as_slice() == MARKER_SUBKEY.as_slice())
        .map(|(tenant, _, _)| tenant.clone())
        .collect()
}

/// 改名前の宣言と合わないマーカーは、付け替えずに消す。
#[test]
fn a_marker_that_does_not_match_the_old_declaration_is_removed() {
    let path = unique_db_path("gin-rename-stale");
    let _g = CleanupGuard(path.clone());
    let core = open(&path, None);
    seed(&core, 5);
    set_marker(&core, "t10", &[0u8; 4]);
    exec(&core, "t1", "ALTER TABLE g RENAME COLUMN a TO a2");
    assert_eq!(marker_tenants(&core), ["t1", "t2"]);
}

#[test]
fn a_rename_between_writes_of_one_transaction_keeps_every_row() {
    let path = unique_db_path("gin-rename-mixed");
    let _g = CleanupGuard(path.clone());
    let core = open(&path, None);
    seed(&core, 5);
    exec_txn(
        &core,
        &[
            "BEGIN",
            "INSERT INTO g (id, a, b, note) VALUES (100, '{\"k\": 100}', '{}', 0)",
            "ALTER TABLE g RENAME COLUMN a TO a2",
            "INSERT INTO g (id, a2, b, note) VALUES (101, '{\"k\": 101}', '{}', 0)",
            "COMMIT",
        ],
    );
    assert_matches_rebuilt(&core, "a2", "b");
}

/// 改名先の名前を持つ古いマーカーは、中身がその間の行を含まないかもしれないので消す。
#[test]
fn an_old_marker_naming_the_new_column_is_removed() {
    let path = unique_db_path("gin-rename-new-name");
    let _g = CleanupGuard(path.clone());
    let core = open(&path, None);
    seed(&core, 5);
    let signature = super::signature_of(crate::catalog::GinOpClass::JsonbOps, "a2");
    let value = super::marker_value(&signature.expect("signature"));
    set_marker(&core, "t10", &value);
    exec(&core, "t1", "ALTER TABLE g RENAME COLUMN a TO a2");
    assert_eq!(marker_tenants(&core), ["t1", "t2"]);
}

#[test]
fn a_transaction_refused_for_too_many_markers_keeps_the_old_name() {
    let path = unique_db_path("gin-rename-tenants-txn");
    let _g = CleanupGuard(path.clone());
    seed_many_tenants(&path);
    let before = dump_file(&path);
    let core = open(&path, Some(MAX_KEYS));
    let (ctx, mut session) = context("t1");
    let mut txn = core.new_session_transaction();
    for sql in ["BEGIN", "ALTER TABLE g RENAME COLUMN a TO a2"] {
        core.execute_sql_in_txn(&ctx, &mut session, &mut txn, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let refused = core
        .execute_sql_in_txn(&ctx, &mut session, &mut txn, "COMMIT")
        .expect_err("too many markers");
    assert_eq!(refused.wire_code(), "54000");
    assert_eq!(dump(&core), before);
    exec(&core, "t1", "UPDATE g SET a = '{\"k\": 2}' WHERE id = 1");
}

/// 付け替えは、増分の適用と時点の復元でも同じ中身になる。
#[test]
fn incremental_apply_and_point_in_time_recovery_reproduce_the_carried_markers() {
    let path = unique_db_path("gin-rename-backup");
    let _g = CleanupGuard(path.clone());
    let out = TempDir::new("gin-rename-backup-out");
    std::fs::set_permissions(out.path(), std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let backup = out.path().join("base");
    let segment = out.path().join("increment");
    let (point, lsn) = {
        let core = open(&path, None);
        seed(&core, 5);
        let storage = core.storage_handle();
        storage.export_snapshot(&backup).expect("backup");
        let point = chain_point_of(&backup).expect("point");
        exec(&core, "t1", "ALTER TABLE g RENAME COLUMN a TO a2");
        let lsn = storage.current_generation().expect("lsn");
        core.export_incremental(&point, &segment).expect("export");
        (point, lsn)
    };
    assert!(point.end_lsn < lsn);
    let expected = dump_file(&path);
    let applied = out.path().join("applied");
    std::fs::copy(&backup, &applied).expect("copy");
    apply_incremental_segments(&applied, std::slice::from_ref(&segment)).expect("apply");
    assert_eq!(dump_file(&applied), expected);
    let restored = out.path().join("restored");
    std::fs::copy(&backup, &restored).expect("copy");
    assert_ne!(
        dump_file(&restored),
        expected,
        "the rename changes the markers"
    );
    restore_to_point(&restored, &[segment], None, PitrTarget::Lsn(lsn)).expect("restore");
    assert_eq!(dump_file(&restored), expected);
}

/// [`MAX_KEYS`] を超える数のテナントが 1 行ずつ持つ DB を作る。
fn seed_many_tenants(path: &Path) {
    let core = open(path, None);
    seed(&core, 1);
    for i in 0..MAX_KEYS {
        let sql = "INSERT INTO g (id, a, b, note) VALUES (1, '{}', '{}', 0)";
        exec(&core, &format!("more{i}"), sql);
    }
}

/// 付け替えはテナントごとに 1 キーを書く。1 commit の上限を超える改名は全体が拒否され、元の名前のまま使える。
#[test]
fn a_rename_with_more_markers_than_one_commit_holds_is_refused_as_a_whole() {
    let path = unique_db_path("gin-rename-tenants");
    let _g = CleanupGuard(path.clone());
    seed_many_tenants(&path);
    let before = dump_file(&path);
    let core = open(&path, Some(MAX_KEYS));
    // 索引の無い列の改名は、同じ上限でも通る。
    exec(&core, "t1", "ALTER TABLE g RENAME COLUMN note TO memo");
    let (ctx, mut session) = context("t1");
    let refused = core
        .execute_sql_in_session(&ctx, &mut session, "ALTER TABLE g RENAME COLUMN a TO a2")
        .expect_err("too many markers");
    assert_eq!(refused.wire_code(), "54000");
    assert_eq!(dump(&core), before);
    exec(&core, "t1", "UPDATE g SET a = '{\"k\": 2}' WHERE id = 1");
}
