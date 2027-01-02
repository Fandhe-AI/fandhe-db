//! reg 型の可視集合（`reg_scope`）の単体テスト。非公開の可視集合の中身も確かめるため crate 内に置く。

use super::*;
use crate::kernel::CpuScalarProvider;
use crate::sql::exec::Cell;
use crate::sql::reg_resolve::MAX_REG_SNAPSHOT_ENUMS;
use crate::sql::SqlOutcome;
use crate::storage::{Storage, Visibility};

struct TempDb(std::path::PathBuf);

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn world(label: &str) -> (EngineCore, TempDb) {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "reg-scope-{label}-{}-{nanos}.redb",
        std::process::id()
    ));
    let guard = TempDb(path.clone());
    let core = EngineCore::from_storage(
        Storage::open(&path).expect("open storage"),
        Box::new(CpuScalarProvider),
    );
    (core, guard)
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn run(core: &EngineCore, tenant: &str, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    let mut s = SessionState::default();
    s.allow_ddl();
    core.execute_sql_in_session(&ctx(tenant), &mut s, sql)
}

fn text(core: &EngineCore, sql: &str) -> String {
    match run(core, "alice", sql) {
        Ok(SqlOutcome::Query(q)) => match q.rows.first().and_then(|r| r.cells.first()) {
            Some(Cell::Reg { text, .. }) => text.clone(),
            other => format!("cell {other:?}"),
        },
        Ok(_) => "ok".to_string(),
        Err(e) => e.wire_code().to_string(),
    }
}

/// `prefix`＋連番の ENUM 型を `count` 件作る（commit を減らすため明示 Tx にまとめる。件数は Tx の文数上限内）。
fn create_enums(core: &EngineCore, prefix: &str, count: usize) {
    let mut s = SessionState::default();
    s.allow_ddl();
    let names: Vec<usize> = (0..count).collect();
    for chunk in names.chunks(900) {
        let mut txn = core.new_session_transaction();
        let mut exec = |sql: &str| {
            core.execute_sql_in_txn(&ctx("alice"), &mut s, &mut txn, sql)
                .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        };
        exec("BEGIN");
        for i in chunk {
            exec(&format!("CREATE TYPE {prefix}{i} AS ENUM ('a')"));
        }
        exec("COMMIT");
    }
}

fn schema_prefix(core: &EngineCore, tenant: &str, schema: &str) -> String {
    let id = core
        .storage
        .schema_id(tenant, schema)
        .expect("schema id")
        .expect("schema exists");
    format!("#{id}.")
}

/// 共有の `public` に上限を超える ENUM があっても、解決も可視集合の中身も変わらない。
// tracked: #3562
#[test]
fn shared_public_enums_are_neither_counted_nor_listed() {
    let (core, _g) = world("public");
    run(&core, "alice", "CREATE SCHEMA app").expect("schema");
    run(&core, "alice", "CREATE TYPE app.mood AS ENUM ('a')").expect("type");
    create_enums(&core, "shared", MAX_REG_SNAPSHOT_ENUMS + 1);

    assert_eq!(text(&core, "SELECT 'int4'::regtype"), "integer");
    assert_eq!(text(&core, "SELECT 'app.mood'::regtype"), "app.mood");
    assert_eq!(text(&core, "SELECT 'shared7'::regtype"), "0A000");
    assert_eq!(text(&core, "SELECT 'public.shared4096'::regtype"), "0A000");
    assert_eq!(text(&core, "SELECT 'nosuch'::regtype"), "42704");

    let rt = core.storage.begin_read().expect("read txn");
    let snap = core
        .build_reg_snapshot(rt.raw_txn(), "alice", &SessionState::default(), false)
        .expect("snapshot");
    assert_eq!(snap.enums.len(), 1);
    assert_eq!(snap.public_types.len(), 1, "only the own name is probed");
}

/// 上限は自テナント分の件数だけで決まる。
#[test]
fn own_enums_over_the_limit_are_rejected() {
    let (core, _g) = world("own");
    run(&core, "alice", "CREATE SCHEMA app").expect("schema");
    create_enums(&core, "app.t", MAX_REG_SNAPSHOT_ENUMS + 1);
    assert_eq!(text(&core, "SELECT 'int4'::regtype"), "54000");
}

/// `#` 始まりの入力を裸キーとして点引きすると他テナントの型に当たるので、不在として扱う。
#[test]
fn internal_keys_given_as_names_stay_absent() {
    let (core, _g) = world("hash");
    run(&core, "bob", "CREATE SCHEMA tb").expect("schema");
    run(&core, "bob", "CREATE TYPE tb.secret AS ENUM ('x')").expect("type");
    let key = format!("{}secret", schema_prefix(&core, "bob", "tb"));
    for sql in [
        format!("SELECT '\"{key}\"'::regtype"),
        format!("SELECT 'public.\"{key}\"'::regtype"),
    ] {
        assert_eq!(text(&core, &sql), "42704", "{sql}");
    }
}

/// 台帳に行の無い SCHEMA の名前は、OID を推測せず `0A000` にする。
// intentional: docs/design/cast-conversion-rules.md
#[test]
fn schema_without_a_ledger_row_is_rejected_not_guessed() {
    let (core, _g) = world("noledger");
    run(&core, "alice", "CREATE SCHEMA app").expect("schema");
    let id = core
        .storage
        .schema_id("alice", "app")
        .expect("schema id")
        .expect("schema exists");
    let round_tripped = text(&core, "SELECT 'app'::regnamespace::oid::regnamespace");
    assert_eq!(round_tripped, "app");

    let key = crate::catalog::oid_ddl::schema_ledger_key(id).expect("key");
    let wt = core.storage.begin_write_txn().expect("write txn");
    crate::catalog::oid_ledger::remove_in_txn(&wt, "alice", OidObjectKind::Schema, &key)
        .expect("remove")
        .expect("row existed");
    wt.commit_raw_for_test().expect("commit");

    assert_eq!(text(&core, "SELECT 'app'::regnamespace"), "0A000");
}

/// 台帳の内部キー（`#<内部 ID>`）を名前として渡しても不在と同じになる。
#[test]
fn schema_ledger_keys_given_as_names_stay_absent() {
    let (core, _g) = world("schema-key");
    run(&core, "bob", "CREATE SCHEMA tb").expect("schema");
    let id = core
        .storage
        .schema_id("bob", "tb")
        .expect("schema id")
        .expect("schema exists");
    let sql = format!("SELECT '\"#{id}\"'::regnamespace");
    assert_eq!(text(&core, &sql), "3F000");
}
