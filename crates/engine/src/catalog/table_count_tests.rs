//! 表の合計が [`MAX_LIST_TABLES`] を超えても、他テナントの表の数で結果が変わらないことの固定テスト（Issue #4550）。
//! 表が少ない世界と、他テナントの SCHEMA 配下の表が上限を超えた世界で同じ文列を流して応答を比べる。

use super::*;
use crate::core::EngineCore;
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::mode::SessionState;
use crate::storage::Visibility;
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

const OWN: &str = "tenant-a";
const OTHER: &str = "tenant-z";

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn operator() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    s
}

/// 他テナントの SCHEMA `zzbig` 配下に、値 `value` の表を上限より 1 件多くまとめて入れる（10,001 回の
/// `CREATE TABLE` は遅すぎるため、1 つの write txn で直接書く）。
pub(super) fn seed_other_tenant_tables(storage: &Storage, value: &[u8]) {
    let id = storage
        .schema_id(OTHER, "zzbig")
        .expect("schema id")
        .expect("schema zzbig");
    let write_txn = storage.db().begin_write().expect("begin_write");
    {
        let mut table = write_txn.open_table(CATALOG_TABLE).expect("open_table");
        for i in 0..=MAX_LIST_TABLES {
            let key = format!("#{id}.f{i}");
            table.insert(key.as_str(), value).expect("insert seed");
        }
    }
    write_txn.commit().expect("commit");
}

fn plain_seed_value() -> Vec<u8> {
    encode_schema(&TableSchema::new(
        "seed",
        vec![ColumnDef::new("body", ColumnType::Text, false)],
    ))
    .expect("encode seed schema")
}

fn run_setup(core: &EngineCore, tenant: &str, session: &mut SessionState, sql: &str) {
    core.execute_sql_in_session(&ctx(tenant), session, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

/// `tenant-a` の fixture と、他テナントの空の SCHEMA `zzbig` を持つ core を作る。
fn new_world(label: &str, setup: &[&str]) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let core = EngineCore::from_storage(
        Storage::open(&path).expect("open storage"),
        Box::new(CpuScalarProvider),
    );
    core.storage_for_test()
        .create_schema(OTHER, "zzbig", false)
        .expect("create other schema");
    let mut session = operator();
    for sql in setup {
        run_setup(&core, OWN, &mut session, sql);
    }
    (core, guard)
}

/// `script`（文と期待する結果。`OK` か SQLSTATE）を 1 セッションで順に流し、期待を確かめて応答全体を返す。
fn run_script(core: &EngineCore, script: &[(&str, &str)]) -> Vec<String> {
    let mut session = operator();
    let mut txn = core.new_session_transaction();
    script
        .iter()
        .map(|(sql, expected)| {
            let (code, full) = match core.execute_sql_in_txn(&ctx(OWN), &mut session, &mut txn, sql)
            {
                Ok(_) => ("OK", "OK".to_string()),
                Err(e) => (e.wire_code(), format!("{}: {e}", e.wire_code())),
            };
            assert_eq!(code, *expected, "{sql}: {full}");
            assert!(!full.contains('#'), "{sql}: {full}");
            full
        })
        .collect()
}

/// 表が少ない世界と、他テナントの表が上限を超えた世界で、応答が一致することを確かめる。
fn assert_same_in_both_worlds(
    label: &str,
    setup: &[&str],
    script: &[(&str, &str)],
    seed: impl Fn(&EngineCore) -> Vec<u8>,
) {
    let (small, _g1) = new_world(&format!("{label}-small"), setup);
    let baseline = run_script(&small, script);
    let (big, _g2) = new_world(&format!("{label}-big"), setup);
    let value = seed(&big);
    seed_other_tenant_tables(big.storage_for_test(), &value);
    assert_eq!(run_script(&big, script), baseline);
}

#[test]
fn set_constraints_ignores_other_tenants_table_count() {
    assert_same_in_both_worlds(
        "table-count-set-constraints",
        &[
            "CREATE TABLE p (id BIGINT PRIMARY KEY)",
            "CREATE TABLE cd (id BIGINT PRIMARY KEY, pid BIGINT, CONSTRAINT cd_fk FOREIGN KEY (pid) REFERENCES p DEFERRABLE INITIALLY DEFERRED)",
            "CREATE TABLE cn (id BIGINT PRIMARY KEY, pid BIGINT, CONSTRAINT cn_fk FOREIGN KEY (pid) REFERENCES p)",
            "CREATE TYPE color AS ENUM ('red')",
            "CREATE TABLE tinted (id BIGINT PRIMARY KEY, c color)",
        ],
        &[
            ("SET CONSTRAINTS cd_fk DEFERRED", "OK"),
            ("SET CONSTRAINTS nope DEFERRED", "42704"),
            ("SET CONSTRAINTS cn_fk DEFERRED", "42809"),
            ("SET CONSTRAINTS zzbig.cd_fk DEFERRED", "3F000"),
            ("BEGIN", "OK"),
            ("SET CONSTRAINTS cd_fk DEFERRED", "OK"),
            ("SET CONSTRAINTS nope DEFERRED", "42704"),
            ("ROLLBACK", "OK"),
            // DDL の後は共有 write txn から名前を解決する。
            ("BEGIN", "OK"),
            ("CREATE TABLE tx_t (id BIGINT PRIMARY KEY)", "OK"),
            ("SET CONSTRAINTS cd_fk IMMEDIATE", "OK"),
            ("SET CONSTRAINTS cn_fk DEFERRED", "42809"),
            ("ROLLBACK", "OK"),
        ],
        |_| plain_seed_value(),
    );
}

// intentional: docs/design/sequence-namespace-and-ledger.md
// 9.2 節: DEFAULT から参照される SEQUENCE の RENAME は `0A000`（fail-closed）。
#[test]
fn sequence_ddl_ignores_other_tenants_table_count() {
    assert_same_in_both_worlds(
        "table-count-sequence",
        &[
            "CREATE TYPE color AS ENUM ('red')",
            "CREATE TABLE tinted (id BIGINT PRIMARY KEY, c color)",
            "CREATE SEQUENCE free_s",
            "CREATE SEQUENCE used_s",
            "CREATE SEQUENCE ren_s",
            // 依存する表は `public` の名前なので、走査順で他テナントの表（`#...`）より後ろに来る。
            "CREATE TABLE zzz_user (id BIGINT PRIMARY KEY, n INT DEFAULT nextval('used_s'))",
            "CREATE TABLE ser (id BIGINT PRIMARY KEY, n SERIAL)",
            "CREATE SCHEMA s1",
            "CREATE SCHEMA s2",
            "CREATE TABLE s1.moved (id BIGINT PRIMARY KEY, n SERIAL)",
            "CREATE TABLE s1.pinned (id BIGINT PRIMARY KEY, n SERIAL)",
            "CREATE TABLE s1.zzz_pin (id BIGINT PRIMARY KEY, n INT DEFAULT nextval('s1.pinned_n_seq'))",
        ],
        &[
            ("BEGIN", "OK"),
            ("DROP SEQUENCE used_s", "2BP01"),
            ("ROLLBACK", "OK"),
            ("DROP SEQUENCE used_s", "2BP01"),
            ("ALTER SEQUENCE used_s RENAME TO used_t", "0A000"),
            ("BEGIN", "OK"),
            ("DROP SEQUENCE free_s", "OK"),
            ("ROLLBACK", "OK"),
            ("DROP SEQUENCE free_s", "OK"),
            ("ALTER SEQUENCE ren_s RENAME TO ren_t", "OK"),
            ("ALTER TABLE ser DROP COLUMN n", "OK"),
            ("ALTER TABLE s1.pinned SET SCHEMA s2", "2BP01"),
            ("ALTER TABLE s1.moved SET SCHEMA s2", "OK"),
            ("INSERT INTO s2.moved (id) VALUES (1) USING OPERATION_ID 'op-1'", "OK"),
        ],
        |_| plain_seed_value(),
    );
}

#[test]
fn list_tables_counts_only_public_tables() {
    let (core, _g) = new_world(
        "table-count-list",
        &["CREATE TABLE mine (id BIGINT PRIMARY KEY)"],
    );
    seed_other_tenant_tables(core.storage_for_test(), &plain_seed_value());
    assert_eq!(
        core.storage_for_test().list_tables().expect("list_tables"),
        vec!["mine".to_string()]
    );
}

/// 他テナントに外部キーを持つ表を作り、その保存値を返す（走査の候補になる版の値であること、写した先のキーで
/// 復号できることを先に確かめる）。
fn foreign_key_seed_value(core: &EngineCore) -> Vec<u8> {
    let mut session = operator();
    for sql in [
        "CREATE TABLE zzbig.zp (id BIGINT PRIMARY KEY)",
        "CREATE TABLE zzbig.zc (id BIGINT PRIMARY KEY, pid BIGINT, FOREIGN KEY (pid) REFERENCES zzbig.zp)",
    ] {
        run_setup(core, OTHER, &mut session, sql);
    }
    let storage = core.storage_for_test();
    let id = storage
        .schema_id(OTHER, "zzbig")
        .expect("schema id")
        .expect("schema zzbig");
    let read_txn = storage.db().begin_read().expect("begin_read");
    let table = read_txn.open_table(CATALOG_TABLE).expect("open_table");
    let value = table
        .get(format!("#{id}.zc").as_str())
        .expect("get")
        .expect("zc")
        .value()
        .to_vec();
    assert!(FK_BEARING_FORMAT_VERSIONS
        .iter()
        .any(|v| value.starts_with(format!("{v}\n").as_bytes())));
    decode_schema_with_resolver(&format!("#{id}.f0"), &value, &mut |name| {
        Err(CatalogError::TypeNotFound(name.to_string()))
    })
    .expect("seed value decodes under the seeded key");
    value
}

#[test]
fn foreign_key_lookups_ignore_other_tenants_table_count() {
    assert_same_in_both_worlds(
        "table-count-foreign-key",
        &[
            "CREATE TABLE par (id BIGINT PRIMARY KEY)",
            // ENUM 列を持つ子表で、カタログを開いたままの型解決が通ることも固定する。
            "CREATE TYPE color AS ENUM ('red')",
            "CREATE TABLE chi (id BIGINT PRIMARY KEY, pid BIGINT, c color, FOREIGN KEY (pid) REFERENCES par)",
            "CREATE TABLE lonely (id BIGINT PRIMARY KEY)",
            "INSERT INTO par (id) VALUES (1), (2) USING OPERATION_ID 'op-par'",
            "INSERT INTO chi (id, pid) VALUES (1, 1) USING OPERATION_ID 'op-chi'",
        ],
        &[
            ("DELETE FROM par WHERE id = 1 USING OPERATION_ID 'op-d1'", "23503"),
            ("DELETE FROM par WHERE id = 2 USING OPERATION_ID 'op-d2'", "OK"),
            ("BEGIN", "OK"),
            ("DROP TABLE par", "2BP01"),
            ("ROLLBACK", "OK"),
            ("DROP TABLE par", "2BP01"),
            ("DROP TABLE lonely", "OK"),
            ("DROP TABLE chi", "OK"),
            ("DROP TABLE par", "OK"),
        ],
        foreign_key_seed_value,
    );
}
