//! `WITH HOLD` カーソルの 2 層の登録簿（Tx 登録簿・held 登録簿）と COMMIT 時の移動の結合テスト
//! （WIRE-27・TASK-347・TASK-348。設計記録: `docs/design/sql-cursor-with-hold.md`）。
//!
//! 既定の engine で受理する。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::exec::{Cell, ResultRow};
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

const SELECT_ALL: &str = "SELECT id FROM documents LIMIT 100";

fn new_core() -> (EngineCore, std::path::PathBuf) {
    use engine::catalog::{ColumnDef, ColumnType, TableSchema};
    let path = unique_db_path("sql-cursor-with-hold");
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            "documents",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(2), false),
                ColumnDef::new("lang", ColumnType::Text, false),
            ],
        ))
        .expect("create table");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    (core, path)
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn insert_sql(id: u64, op: &str) -> String {
    format!(
        "INSERT INTO documents (id, embedding, lang) VALUES ({id}, '[1.0, 0.0]', 'ja') \
         USING OPERATION_ID '{op}'"
    )
}

fn seed(engine: &EngineCore, caller: &PolicyContext, ids: std::ops::RangeInclusive<u64>) {
    let mut session = SessionState::default();
    for id in ids {
        engine
            .execute_sql_in_session(caller, &mut session, &insert_sql(id, &format!("seed-{id}")))
            .expect("seed");
    }
}

struct Conn<'e> {
    engine: &'e EngineCore,
    caller: PolicyContext,
    session: SessionState,
    txn: SessionTransaction<'e>,
}

impl<'e> Conn<'e> {
    fn new(engine: &'e EngineCore, tenant: &str) -> Self {
        Self {
            engine,
            caller: ctx(tenant),
            session: SessionState::default(),
            txn: engine.new_session_transaction(),
        }
    }

    fn run(&mut self, sql: &str) -> Result<SqlOutcome, engine::sql::allowlist::SqlSurfaceError> {
        self.engine
            .execute_sql_in_txn(&self.caller, &mut self.session, &mut self.txn, sql)
    }

    fn ok(&mut self, sql: &str) {
        self.run(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }

    fn code(&mut self, sql: &str) -> String {
        self.run(sql).expect_err(sql).wire_code().to_string()
    }

    fn fetch(&mut self, sql: &str) -> Vec<u64> {
        match self.run(sql).unwrap_or_else(|e| panic!("{sql}: {e}")) {
            SqlOutcome::Fetch(r) => r.rows.iter().map(|r| r.id).collect(),
            other => panic!("{sql}: {other:?}"),
        }
    }
}

#[test]
fn held_cursor_survives_commit_with_position_and_scroll() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    seed(&engine, &ctx("tenant-a"), 1..=5);
    let mut c = Conn::new(&engine, "tenant-a");
    c.ok("BEGIN");
    c.ok(&format!(
        "DECLARE h SCROLL CURSOR WITH HOLD FOR {SELECT_ALL}"
    ));
    assert_eq!(c.fetch("FETCH 2 FROM h"), vec![1, 2]);
    c.ok("COMMIT");
    assert_eq!(c.txn.status(), TransactionStatus::Idle);
    assert_eq!(c.fetch("FETCH NEXT FROM h"), vec![3]);
    assert_eq!(c.fetch("FETCH PRIOR FROM h"), vec![2]);
    assert_eq!(c.fetch("FETCH ABSOLUTE 5 FROM h"), vec![5]);
    assert_eq!(c.fetch("FETCH BACKWARD 2 FROM h"), vec![4, 3]);
    assert_eq!(c.fetch("FETCH FIRST FROM h"), vec![1]);
    c.ok("CLOSE h");
    assert_eq!(c.code("FETCH 1 FROM h"), "34000");
}

#[test]
fn without_hold_and_default_cursors_vanish_at_commit() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    seed(&engine, &ctx("tenant-a"), 1..=3);
    let mut c = Conn::new(&engine, "tenant-a");
    c.ok("BEGIN");
    c.ok(&format!("DECLARE a CURSOR WITHOUT HOLD FOR {SELECT_ALL}"));
    c.ok(&format!("DECLARE b CURSOR FOR {SELECT_ALL}"));
    c.ok(&format!("DECLARE h CURSOR WITH HOLD FOR {SELECT_ALL}"));
    c.ok("COMMIT");
    assert_eq!(c.code("FETCH 1 FROM a"), "34000");
    assert_eq!(c.code("FETCH 1 FROM b"), "34000");
    assert_eq!(c.fetch("FETCH 1 FROM h"), vec![1]);
}

#[test]
fn declare_outside_txn_goes_to_held_registry() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    seed(&engine, &ctx("tenant-a"), 1..=3);
    let mut c = Conn::new(&engine, "tenant-a");
    c.ok(&format!("DECLARE h CURSOR WITH HOLD FOR {SELECT_ALL}"));
    assert_eq!(c.txn.status(), TransactionStatus::Idle);
    assert_eq!(c.fetch("FETCH 2 FROM h"), vec![1, 2]);
    assert_eq!(
        c.code(&format!("DECLARE c CURSOR FOR {SELECT_ALL}")),
        "25P01"
    );
    assert_eq!(
        c.code(&format!("DECLARE h CURSOR WITH HOLD FOR {SELECT_ALL}")),
        "22000"
    );
    assert_eq!(c.fetch("FETCH ALL FROM h"), vec![3]);
}

#[test]
fn name_clash_with_held_cursor_inside_txn_is_22000() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    seed(&engine, &ctx("tenant-a"), 1..=3);
    let mut c = Conn::new(&engine, "tenant-a");
    c.ok(&format!("DECLARE h CURSOR WITH HOLD FOR {SELECT_ALL}"));
    c.ok("BEGIN");
    assert_eq!(
        c.code(&format!("DECLARE h CURSOR FOR {SELECT_ALL}")),
        "22000"
    );
    assert_eq!(c.txn.status(), TransactionStatus::Failed);
    c.ok("ROLLBACK");
    assert_eq!(c.fetch("FETCH 1 FROM h"), vec![1]);
}

#[test]
fn held_cursor_is_usable_inside_later_txn_alongside_txn_cursors() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    seed(&engine, &ctx("tenant-a"), 1..=4);
    let mut c = Conn::new(&engine, "tenant-a");
    c.ok(&format!(
        "DECLARE h SCROLL CURSOR WITH HOLD FOR {SELECT_ALL}"
    ));
    c.ok("BEGIN");
    c.ok(&format!("DECLARE t CURSOR FOR {SELECT_ALL}"));
    assert_eq!(c.fetch("FETCH 1 FROM h"), vec![1]);
    assert_eq!(c.fetch("FETCH 2 FROM t"), vec![1, 2]);
    match c.run("MOVE FORWARD 1 FROM h").unwrap() {
        SqlOutcome::Move(n) => assert_eq!(n, 1),
        other => panic!("{other:?}"),
    }
    c.ok("CLOSE h");
    c.ok("COMMIT");
    assert_eq!(c.code("FETCH 1 FROM h"), "34000");
    assert_eq!(c.code("FETCH 1 FROM t"), "34000");
}

#[test]
fn rollback_to_savepoint_closes_only_cursors_declared_after_it() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    seed(&engine, &ctx("tenant-a"), 1..=5);
    let mut c = Conn::new(&engine, "tenant-a");
    c.ok(&format!("DECLARE a CURSOR WITH HOLD FOR {SELECT_ALL}"));
    c.ok("BEGIN");
    c.ok("SAVEPOINT s");
    assert_eq!(c.fetch("FETCH 1 FROM a"), vec![1]);
    c.ok(&format!("DECLARE b CURSOR WITH HOLD FOR {SELECT_ALL}"));
    c.ok("ROLLBACK TO SAVEPOINT s");
    assert_eq!(c.code("FETCH 1 FROM b"), "34000");
    assert_eq!(c.txn.status(), TransactionStatus::Failed);
    c.ok("ROLLBACK");

    c.ok("BEGIN");
    c.ok("SAVEPOINT s");
    assert_eq!(c.fetch("FETCH 1 FROM a"), vec![2]);
    c.ok(&format!("DECLARE b CURSOR WITH HOLD FOR {SELECT_ALL}"));
    c.ok("ROLLBACK TO SAVEPOINT s");
    assert_eq!(
        c.fetch("FETCH 1 FROM a"),
        vec![3],
        "position is not rewound"
    );
    c.ok("COMMIT");
    assert_eq!(c.code("FETCH 1 FROM b"), "34000");
    assert_eq!(c.fetch("FETCH 1 FROM a"), vec![4]);
}

#[test]
fn rollback_keeps_held_cursors_and_drops_new_ones() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    seed(&engine, &ctx("tenant-a"), 1..=5);
    let mut c = Conn::new(&engine, "tenant-a");
    c.ok(&format!("DECLARE a CURSOR WITH HOLD FOR {SELECT_ALL}"));
    c.ok(&format!("DECLARE z CURSOR WITH HOLD FOR {SELECT_ALL}"));
    c.ok("BEGIN");
    assert_eq!(c.fetch("FETCH 2 FROM a"), vec![1, 2]);
    c.ok("CLOSE z");
    c.ok(&format!("DECLARE n CURSOR WITH HOLD FOR {SELECT_ALL}"));
    c.ok("ROLLBACK");
    assert_eq!(c.code("FETCH 1 FROM n"), "34000");
    assert_eq!(c.code("FETCH 1 FROM z"), "34000", "CLOSE is not undone");
    assert_eq!(
        c.fetch("FETCH 1 FROM a"),
        vec![3],
        "position is not rewound"
    );
}

#[test]
fn uncommitted_rows_are_carried_only_when_commit_succeeds() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    seed(&engine, &ctx("tenant-a"), 1..=2);
    let mut c = Conn::new(&engine, "tenant-a");
    c.ok("BEGIN");
    c.ok(&insert_sql(3, "w3"));
    c.ok(&format!("DECLARE h CURSOR WITH HOLD FOR {SELECT_ALL}"));
    c.ok("COMMIT");
    assert_eq!(c.fetch("FETCH ALL FROM h"), vec![1, 2, 3]);
    c.ok("CLOSE h");

    c.ok("BEGIN");
    c.ok(&insert_sql(4, "w4"));
    c.ok(&format!("DECLARE h CURSOR WITH HOLD FOR {SELECT_ALL}"));
    c.ok("ROLLBACK");
    assert_eq!(c.code("FETCH ALL FROM h"), "34000");
}

#[test]
fn failed_commit_does_not_carry_over_new_cursors_but_keeps_old_ones() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    seed(&engine, &ctx("tenant-a"), 1..=3);
    let mut ddl = SessionState::default();
    ddl.allow_ddl();
    for q in [
        "CREATE TABLE p (id BIGINT PRIMARY KEY)",
        "CREATE TABLE dc (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES p DEFERRABLE INITIALLY DEFERRED)",
    ] {
        engine
            .execute_sql_in_session(&ctx("tenant-a"), &mut ddl, q)
            .unwrap_or_else(|e| panic!("{q}: {e}"));
    }
    let mut c = Conn::new(&engine, "tenant-a");
    c.ok(&format!("DECLARE old CURSOR WITH HOLD FOR {SELECT_ALL}"));
    c.ok("BEGIN");
    c.ok(&format!("DECLARE h CURSOR WITH HOLD FOR {SELECT_ALL}"));
    c.ok("INSERT INTO dc (id, pid) VALUES (1, 99) USING OPERATION_ID 'dc1'");
    assert_eq!(c.code("COMMIT"), "23503");
    assert_eq!(c.txn.status(), TransactionStatus::Idle);
    assert_eq!(c.code("FETCH 1 FROM h"), "34000");
    assert_eq!(c.fetch("FETCH 1 FROM old"), vec![1]);
}

#[test]
fn implicit_transaction_commit_moves_held_cursors() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    seed(&engine, &ctx("tenant-a"), 1..=2);
    let mut c = Conn::new(&engine, "tenant-a");
    let declare = format!("DECLARE h CURSOR WITH HOLD FOR {SELECT_ALL}");
    let insert = insert_sql(3, "imp3");
    engine
        .begin_implicit_transaction_for(&mut c.txn, &c.session, &[&insert, &declare, "SELECT 1"])
        .expect("begin implicit");
    c.ok(&insert);
    c.ok(&declare);
    c.txn.commit_implicit(&mut c.session).expect("commit");
    assert_eq!(c.fetch("FETCH ALL FROM h"), vec![1, 2, 3]);
}

#[test]
fn held_rows_stay_within_the_declaring_tenant_and_do_not_follow_later_writes() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    seed(&engine, &ctx("tenant-a"), 1..=2);
    seed(&engine, &ctx("tenant-b"), 11..=13);
    let mut a = Conn::new(&engine, "tenant-a");
    let mut b = Conn::new(&engine, "tenant-b");
    a.ok("BEGIN");
    a.ok(&format!("DECLARE h CURSOR WITH HOLD FOR {SELECT_ALL}"));
    a.ok("COMMIT");
    b.ok(&insert_sql(14, "b14"));
    a.ok(&insert_sql(3, "a3"));
    assert_eq!(a.fetch("FETCH ALL FROM h"), vec![1, 2]);
    assert_eq!(b.code("FETCH 1 FROM h"), "34000");
}

#[test]
fn default_engine_accepts_with_hold_outside_and_inside_txn() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    seed(&engine, &ctx("tenant-a"), 1..=2);
    let mut c = Conn::new(&engine, "tenant-a");
    c.ok(&format!("DECLARE h CURSOR WITH HOLD FOR {SELECT_ALL}"));
    assert_eq!(c.txn.status(), TransactionStatus::Idle);
    assert_eq!(c.fetch("FETCH ALL FROM h"), vec![1, 2]);
    c.ok("BEGIN");
    c.ok(&format!("DECLARE g CURSOR WITH HOLD FOR {SELECT_ALL}"));
    c.ok("COMMIT");
    assert_eq!(c.fetch("FETCH ALL FROM g"), vec![1, 2]);
}

/// 行ロック句つきの `WITH HOLD` は拒否され、カーソルを作らない（Tx の外・中とも）。
// intentional: docs/design/sql-cursor-with-hold.md
#[test]
fn with_hold_with_row_lock_clause_is_rejected() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    seed(&engine, &ctx("tenant-a"), 1..=2);
    for lock in [
        "FOR UPDATE",
        "FOR SHARE",
        "FOR NO KEY UPDATE",
        "FOR KEY SHARE;",
    ] {
        let sql = format!("DECLARE h CURSOR WITH HOLD FOR {SELECT_ALL} {lock}");
        let mut c = Conn::new(&engine, "tenant-a");
        let outside = c.code(&sql);
        assert!(
            matches!(outside.as_str(), "42601" | "0A000"),
            "{sql}: {outside}"
        );
        assert_eq!(c.code("FETCH ALL FROM h"), "34000", "{sql}");
        c.ok("BEGIN");
        let inside = c.code(&sql);
        assert_eq!(inside, outside, "{sql}");
        c.ok("ROLLBACK");
        assert_eq!(c.code("FETCH ALL FROM h"), "34000", "{sql}");
    }
}

// --- 本数・バイト数の上限は Tx 登録簿と held 登録簿の合算（#4400）-----------

/// 1 行あたり約 3 MiB の `TEXT` を持つ 3 行（`LIMIT 3` で約 9 MiB）を投入した engine。
fn new_large_text_core() -> (EngineCore, std::path::PathBuf) {
    use engine::catalog::{ColumnDef, ColumnType, TableSchema};
    let path = unique_db_path("sql-cursor-with-hold-big");
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            "documents",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(2), false),
                ColumnDef::new("lang", ColumnType::Text, false),
            ],
        ))
        .expect("create table");
    let big = "x".repeat(3 * 1024 * 1024);
    for id in 1..=3u64 {
        engine::tenant::insert_typed_row(
            &storage,
            "documents",
            &ctx("tenant-a"),
            id,
            Visibility::Public,
            &[
                engine::row_codec::Value::Vector(vec![1.0, 0.0]),
                engine::row_codec::Value::Text(big.clone()),
            ],
            &engine::recovery::required_op_id::OperationId::parse(&format!("big-{id}"))
                .expect("valid operation id"),
        )
        .expect("seed large row");
    }
    let engine = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    (engine, path)
}

fn big_select(limit: u32) -> String {
    format!("SELECT id, lang FROM documents LIMIT {limit}")
}

#[test]
fn count_limit_is_shared_between_held_and_txn_registries() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    seed(&engine, &ctx("tenant-a"), 1..=3);
    let mut c = Conn::new(&engine, "tenant-a");
    for i in 0..6 {
        c.ok(&format!("DECLARE o{i} CURSOR WITH HOLD FOR {SELECT_ALL}"));
    }
    c.ok("BEGIN");
    for i in 0..10 {
        let hold = if i % 2 == 0 {
            "WITH HOLD"
        } else {
            "WITHOUT HOLD"
        };
        c.ok(&format!("DECLARE t{i} CURSOR {hold} FOR {SELECT_ALL}"));
    }
    assert_eq!(
        c.code(&format!("DECLARE t10 CURSOR FOR {SELECT_ALL}")),
        "54000"
    );
    assert_eq!(c.txn.status(), TransactionStatus::Failed);
    c.ok("ROLLBACK");
    // 持ち越していた 6 本だけが残るので、Tx の外でも 10 本まで宣言できる。
    for i in 0..10 {
        c.ok(&format!("DECLARE n{i} CURSOR WITH HOLD FOR {SELECT_ALL}"));
    }
    assert_eq!(
        c.code(&format!("DECLARE n10 CURSOR WITH HOLD FOR {SELECT_ALL}")),
        "54000"
    );
    assert_eq!(c.txn.status(), TransactionStatus::Idle);
}

#[test]
fn commit_at_exact_count_limit_succeeds_and_does_not_recharge() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    seed(&engine, &ctx("tenant-a"), 1..=3);
    let mut c = Conn::new(&engine, "tenant-a");
    for i in 0..6 {
        c.ok(&format!("DECLARE o{i} CURSOR WITH HOLD FOR {SELECT_ALL}"));
    }
    c.ok("BEGIN");
    for i in 0..10 {
        c.ok(&format!("DECLARE t{i} CURSOR WITH HOLD FOR {SELECT_ALL}"));
    }
    c.ok("COMMIT");
    assert_eq!(c.txn.status(), TransactionStatus::Idle);
    for i in 0..6 {
        assert_eq!(c.fetch(&format!("FETCH 1 FROM o{i}")), vec![1]);
    }
    for i in 0..10 {
        assert_eq!(c.fetch(&format!("FETCH 1 FROM t{i}")), vec![1]);
    }
    let sql = format!("DECLARE extra CURSOR WITH HOLD FOR {SELECT_ALL}");
    assert_eq!(c.code(&sql), "54000");
    c.ok("CLOSE t0");
    c.ok(&sql);
}

#[test]
fn byte_budget_is_shared_between_held_and_txn_registries() {
    let (engine, path) = new_large_text_core();
    let _cleanup = CleanupGuard(path);
    let mut c = Conn::new(&engine, "tenant-a");
    c.ok(&format!(
        "DECLARE h1 CURSOR WITH HOLD FOR {}",
        big_select(3)
    ));
    c.ok("BEGIN");
    assert_eq!(
        c.code(&format!("DECLARE t CURSOR FOR {}", big_select(3))),
        "54000"
    );
    c.ok("ROLLBACK");
    let outside = format!("DECLARE h2 CURSOR WITH HOLD FOR {}", big_select(3));
    assert_eq!(c.code(&outside), "54000");
    c.ok("CLOSE h1");
    c.ok(&outside);
}

#[test]
fn commit_within_byte_budget_succeeds_without_recharge() {
    let (engine, path) = new_large_text_core();
    let _cleanup = CleanupGuard(path);
    let mut c = Conn::new(&engine, "tenant-a");
    c.ok(&format!(
        "DECLARE h1 CURSOR WITH HOLD FOR {}",
        big_select(2)
    ));
    c.ok("BEGIN");
    c.ok(&format!(
        "DECLARE h2 CURSOR WITH HOLD FOR {}",
        big_select(2)
    ));
    c.ok("COMMIT");
    assert_eq!(c.txn.status(), TransactionStatus::Idle);
    assert_eq!(c.fetch("FETCH 1 FROM h1"), vec![1]);
    assert_eq!(c.fetch("FETCH 1 FROM h2"), vec![1]);
    // 約 12 MiB が課金済みのまま（増えも減りもしない）。
    assert_eq!(
        c.code(&format!(
            "DECLARE h3 CURSOR WITH HOLD FOR {}",
            big_select(2)
        )),
        "54000"
    );
    c.ok(&format!(
        "DECLARE h4 CURSOR WITH HOLD FOR {}",
        big_select(1)
    ));
}

// --- 課金値は行とセルの構造体を含む（#4535）-----------

const WIDE_COLUMNS: usize = 200;

/// 1 本の課金値（構造体だけ）がセッション上限の約 2/5 になる行数。2 本は収まり 3 本目は収まらない。
fn wide_rows() -> u64 {
    let row = std::mem::size_of::<ResultRow>() + WIDE_COLUMNS * std::mem::size_of::<Cell>();
    (engine::sql::cursor::MAX_CURSOR_BYTES_PER_SESSION * 2 / 5 / row) as u64
}

/// 全列 `NULL` の行を、テナントごとに [`wide_rows`] 行（Private）持つ engine。
fn new_wide_core(tenants: &[&str]) -> (EngineCore, std::path::PathBuf) {
    use engine::catalog::{ColumnDef, ColumnType, TableSchema};
    let path = unique_db_path("sql-cursor-with-hold-wide");
    let storage = Storage::open(&path).expect("open storage");
    let columns = (0..WIDE_COLUMNS)
        .map(|i| ColumnDef::new(format!("c{i}"), ColumnType::Text, true))
        .collect();
    storage
        .create_table(&TableSchema::new("wide", columns))
        .expect("create table");
    let engine = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    for (t, tenant) in (0u64..).zip(tenants) {
        let base = tenant_base(tenant);
        let values: Vec<String> = (1..=wide_rows())
            .map(|n| format!("({}, NULL)", base + n))
            .collect();
        let sql = format!(
            "INSERT INTO wide (id, c0) VALUES {} USING OPERATION_ID 'wide-{t}'",
            values.join(", ")
        );
        engine
            .execute_sql_in_session(&ctx(tenant), &mut SessionState::default(), &sql)
            .expect("seed wide rows");
    }
    (engine, path)
}

fn tenant_base(tenant: &str) -> u64 {
    match tenant {
        "alice" => 0,
        "bob" => 100_000,
        _ => 200_000,
    }
}

fn wide_declare(name: &str, hold: &str) -> String {
    let columns: Vec<String> = (0..WIDE_COLUMNS).map(|i| format!("c{i}")).collect();
    format!(
        "DECLARE {name} CURSOR {hold} FOR SELECT {} FROM wide LIMIT {}",
        columns.join(", "),
        wide_rows()
    )
}

/// `NULL` だけの行でも持ち越し分の構造体が予算を使う。2 本まで持ち越せて 3 本目は `54000`。
// intentional: docs/design/sql-cursor-with-hold.md
#[test]
fn held_null_rows_are_charged_for_row_and_cell_structs() {
    let (engine, path) = new_wide_core(&["alice"]);
    let _cleanup = CleanupGuard(path);
    let mut c = Conn::new(&engine, "alice");
    c.ok(&wide_declare("a", "WITH HOLD"));
    c.ok(&wide_declare("b", "WITH HOLD"));
    assert_eq!(c.code(&wide_declare("x", "WITH HOLD")), "54000");

    // Tx の中でも持ち越し分と合算され、`ROLLBACK` 後も持ち越し済みの 2 本は読める。
    c.ok("BEGIN");
    assert_eq!(c.code(&wide_declare("x", "WITHOUT HOLD")), "54000");
    c.ok("ROLLBACK");
    assert_eq!(c.fetch("FETCH 1 FROM a"), vec![1]);
    assert_eq!(c.fetch("FETCH 1 FROM b"), vec![1]);

    c.ok("CLOSE a");
    c.ok(&wide_declare("x", "WITH HOLD"));
}

/// 1 テナント分の操作列の応答（取得した行 id か、`wire_code` と文言）。
fn budget_transcript(c: &mut Conn<'_>) -> Vec<Result<Vec<u64>, (String, String)>> {
    let statements = [
        wide_declare("a", "WITH HOLD"),
        wide_declare("b", "WITH HOLD"),
        wide_declare("x", "WITH HOLD"),
        "FETCH 2 FROM a".to_string(),
        "BEGIN".to_string(),
        wide_declare("y", "WITHOUT HOLD"),
        "ROLLBACK".to_string(),
        "FETCH ALL FROM b".to_string(),
        "CLOSE a".to_string(),
        wide_declare("x", "WITH HOLD"),
    ];
    statements
        .iter()
        .map(|sql| match c.run(sql) {
            Ok(SqlOutcome::Fetch(r)) => Ok(r.rows.iter().map(|r| r.id).collect()),
            Ok(_) => Ok(Vec::new()),
            Err(e) => Err((e.wire_code().to_string(), e.to_string())),
        })
        .collect()
}

/// 課金と `54000` の位置は、他テナントの Private 行や他セッションの持ち越しに依存しない。
// intentional: docs/design/sql-cursor-with-hold.md
#[test]
fn cursor_budget_does_not_observe_other_tenants() {
    let tenants = ["alice", "bob", "carol"];
    let (shared, shared_path) = new_wide_core(&tenants);
    let _shared_cleanup = CleanupGuard(shared_path);
    for tenant in tenants {
        let (alone, alone_path) = new_wide_core(&[tenant]);
        let _alone_cleanup = CleanupGuard(alone_path);
        let expected = budget_transcript(&mut Conn::new(&alone, tenant));

        let mut others: Vec<Conn<'_>> = tenants
            .iter()
            .filter(|t| **t != tenant)
            .map(|t| Conn::new(&shared, t))
            .collect();
        for other in &mut others {
            other.ok(&wide_declare("a", "WITH HOLD"));
            other.ok(&wide_declare("b", "WITH HOLD"));
        }
        assert_eq!(
            budget_transcript(&mut Conn::new(&shared, tenant)),
            expected,
            "{tenant}"
        );

        let codes: Vec<usize> = (0..expected.len())
            .filter(|&i| matches!(&expected[i], Err((code, _)) if code == "54000"))
            .collect();
        assert_eq!(codes, vec![2, 5], "{tenant}");
        assert_eq!(
            expected[3],
            Ok(vec![tenant_base(tenant) + 1, tenant_base(tenant) + 2])
        );
    }
}

#[test]
fn declare_54000_with_savepoint_recovers_and_carries_only_earlier_holds() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    seed(&engine, &ctx("tenant-a"), 1..=3);
    let mut c = Conn::new(&engine, "tenant-a");
    for i in 0..8 {
        c.ok(&format!("DECLARE o{i} CURSOR WITH HOLD FOR {SELECT_ALL}"));
    }
    c.ok("BEGIN");
    c.ok(&format!("DECLARE a CURSOR WITH HOLD FOR {SELECT_ALL}"));
    c.ok("SAVEPOINT s");
    for i in 0..7 {
        c.ok(&format!("DECLARE b{i} CURSOR WITH HOLD FOR {SELECT_ALL}"));
    }
    assert_eq!(
        c.code(&format!("DECLARE z CURSOR WITH HOLD FOR {SELECT_ALL}")),
        "54000"
    );
    assert_eq!(c.txn.status(), TransactionStatus::Failed);
    assert_eq!(c.code("COMMIT"), "25P02");
    assert_eq!(c.txn.status(), TransactionStatus::Failed);
    c.ok("ROLLBACK TO SAVEPOINT s");
    assert_eq!(c.txn.status(), TransactionStatus::InTransaction);
    c.ok("COMMIT");
    assert_eq!(c.txn.status(), TransactionStatus::Idle);
    assert_eq!(c.fetch("FETCH 1 FROM a"), vec![1]);
    for i in 0..8 {
        assert_eq!(c.fetch(&format!("FETCH 1 FROM o{i}")), vec![1]);
    }
    for i in 0..7 {
        assert_eq!(c.code(&format!("FETCH 1 FROM b{i}")), "34000");
    }
}

#[test]
fn declare_54000_without_savepoint_keeps_state_until_rollback() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    seed(&engine, &ctx("tenant-a"), 1..=3);
    let mut c = Conn::new(&engine, "tenant-a");
    for i in 0..15 {
        c.ok(&format!("DECLARE o{i} CURSOR WITH HOLD FOR {SELECT_ALL}"));
    }
    c.ok("BEGIN");
    c.ok(&format!("DECLARE x CURSOR WITH HOLD FOR {SELECT_ALL}"));
    assert_eq!(
        c.code(&format!("DECLARE y CURSOR WITH HOLD FOR {SELECT_ALL}")),
        "54000"
    );
    assert_eq!(c.txn.status(), TransactionStatus::Failed);
    assert_eq!(c.code("COMMIT"), "25P02");
    assert_eq!(c.txn.status(), TransactionStatus::Failed);
    c.ok("ROLLBACK");
    assert_eq!(c.txn.status(), TransactionStatus::Idle);
    assert_eq!(c.code("FETCH 1 FROM x"), "34000");
    for i in 0..15 {
        assert_eq!(c.fetch(&format!("FETCH 1 FROM o{i}")), vec![1]);
    }
}

#[test]
fn psql_shaped_statements_with_trailing_semicolon() {
    let (engine, path) = new_core();
    let _cleanup = CleanupGuard(path);
    seed(&engine, &ctx("tenant-a"), 1..=5);
    let mut c = Conn::new(&engine, "tenant-a");
    c.ok("BEGIN;");
    c.ok(&format!(
        "DECLARE h SCROLL CURSOR WITH HOLD FOR {SELECT_ALL};"
    ));
    c.ok("COMMIT;");
    assert_eq!(c.fetch("FETCH 2 FROM h;"), vec![1, 2]);
    for i in 1..MAX_HELD {
        c.ok(&format!("DECLARE h{i} CURSOR WITH HOLD FOR {SELECT_ALL};"));
    }
    assert_eq!(
        c.code(&format!("DECLARE hx CURSOR WITH HOLD FOR {SELECT_ALL};")),
        "54000"
    );
}

const MAX_HELD: usize = 16;
