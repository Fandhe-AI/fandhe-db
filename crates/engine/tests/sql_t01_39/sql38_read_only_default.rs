//! `SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY` の既定が、明示の `BEGIN` を伴わない文にも効く
//! ことの結合テスト（SQL-38・ERR-6 のポインタ。Issue #4627）。
//!
//! 文種の一覧は、明示の `BEGIN READ ONLY` と既定 READ ONLY の自動コミットを同じ表で確かめる。
//! 期待値は `postgres:17.11` の実測（`scripts/pg17_compare/read_only_default/`）。差は表に注記する。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::recovery::required_op_id::LedgerMode;
use engine::sql::exec::Cell;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

const READ_ONLY: &str = "SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY";
const READ_WRITE: &str = "SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE";

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

struct Conn<'e> {
    core: &'e EngineCore,
    ctx: PolicyContext,
    session: SessionState,
    txn: SessionTransaction<'e>,
}

impl<'e> Conn<'e> {
    fn with_session(core: &'e EngineCore, tenant: &str, mut session: SessionState) -> Self {
        core.load_session_udfs(&ctx(tenant), &mut session)
            .expect("load functions");
        Self {
            core,
            ctx: ctx(tenant),
            session,
            txn: core.new_session_transaction(),
        }
    }

    fn new(core: &'e EngineCore, tenant: &str) -> Self {
        let mut session = SessionState::default();
        session.allow_ddl();
        Self::with_session(core, tenant, session)
    }

    fn read_only(core: &'e EngineCore, tenant: &str) -> Self {
        let mut c = Self::new(core, tenant);
        c.ok(READ_ONLY);
        c
    }

    fn run(&mut self, sql: &str) -> Result<SqlOutcome, String> {
        if engine::sql::copy::is_copy_statement(sql) {
            return self
                .core
                .begin_copy_in_txn(&self.ctx, &self.session, &mut self.txn, sql)
                .map(|_| SqlOutcome::DiscardAll)
                .map_err(|e| e.wire_code().to_string());
        }
        self.core
            .execute_sql_in_txn(&self.ctx, &mut self.session, &mut self.txn, sql)
            .map_err(|e| e.wire_code().to_string())
    }

    fn ok(&mut self, sql: &str) -> SqlOutcome {
        self.run(sql).unwrap_or_else(|e| panic!("{sql}: {e}"))
    }

    fn code(&mut self, sql: &str) -> String {
        self.run(sql).err().unwrap_or_else(|| "ok".to_string())
    }

    fn text(&mut self, sql: &str) -> String {
        match self.ok(sql) {
            SqlOutcome::Query(r) | SqlOutcome::Show(r) => match r.rows[0].cells[0].clone() {
                Cell::Text(s) => s,
                other => panic!("{sql}: {other:?}"),
            },
            other => panic!("{sql}: {other:?}"),
        }
    }
}

fn new_core(label: &str, mode: LedgerMode) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let core = EngineCore::from_storage(
        Storage::open(&path).expect("open storage"),
        Box::new(CpuScalarProvider),
    )
    .with_ledger_mode(mode);
    (core, guard)
}

fn fixture(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, guard) = new_core(label, LedgerMode::CompareOnlyWithoutLedger);
    let mut c = Conn::new(&core, "alice");
    for sql in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY, name TEXT)",
        "CREATE TABLE src (id BIGINT PRIMARY KEY, name TEXT)",
        "CREATE VIEW v AS SELECT id, name FROM t",
        "CREATE SEQUENCE sq",
        "CREATE SCHEMA app",
        "CREATE TABLE app.t (id BIGINT PRIMARY KEY)",
        "CREATE TYPE mood AS ENUM ('a', 'b')",
        "CREATE FUNCTION fr() RETURNS int LANGUAGE sql AS $$ SELECT 7 $$",
        "CREATE FUNCTION fw(x bigint) RETURNS bigint LANGUAGE sql AS \
         $$ INSERT INTO t (id, name) VALUES (x, 'f'); SELECT x $$",
        "CREATE FUNCTION fp(x bigint) RETURNS bigint LANGUAGE plpgsql AS \
         $$ BEGIN DELETE FROM t WHERE id = x; RETURN x; END $$",
        "CREATE TABLE side (id BIGINT PRIMARY KEY, n BIGINT)",
        "CREATE INDEX side_n ON side (n)",
        "CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$",
        "CREATE TRIGGER g BEFORE INSERT ON app.t FOR EACH ROW EXECUTE FUNCTION trg()",
        "CREATE POLICY p ON side USING (n > 0)",
        "CREATE ROLE lim",
        "CREATE ROLE other",
        // 空のまま作る（後の `src` の行は `REFRESH` しない限り見えない）。
        "CREATE MATERIALIZED VIEW mv AS SELECT id FROM src",
        "INSERT INTO t (id, name) VALUES (1, 'a'), (2, 'b')",
        "INSERT INTO src (id, name) VALUES (1, 's'), (3, 'n')",
        "SELECT nextval('sq')",
    ] {
        c.ok(sql);
    }
    drop(c);
    (core, guard)
}

/// 状態の指紋（行・カタログ）。拒否の前後で同一であること。採番・台帳は各試験が別に確かめる。
fn fingerprint(core: &EngineCore) -> String {
    let mut c = Conn::new(core, "alice");
    [
        "SELECT id, name FROM t ORDER BY id LIMIT 100",
        "SELECT id FROM app.t LIMIT 100",
        "SELECT * FROM v LIMIT 100",
        "SELECT * FROM made LIMIT 1",
        "SELECT made()",
        "SELECT fr()",
        "SELECT nextval('made_seq')",
        "SELECT id FROM mv ORDER BY id LIMIT 100",
    ]
    .map(|sql| format!("{:?}", c.run(sql)))
    .join("|")
}

/// `sq` の次の値を払い出す。
fn next_value(core: &EngineCore) -> i64 {
    match Conn::new(core, "alice").ok("SELECT nextval('sq')") {
        SqlOutcome::Query(r) => match r.rows[0].cells[0] {
            Cell::SignedInteger(n) => n,
            ref other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }
}

/// 書き込み系の文。どちらの READ ONLY でも `25006`。
const WRITES: &[&str] = &[
    "INSERT INTO t (id, name) VALUES (10, 'x')",
    "INSERT INTO t (id, name) VALUES (10, 'x'), (11, 'y')",
    "INSERT INTO t (id, name) VALUES (10, 'x') RETURNING id",
    "INSERT INTO t (id, name) VALUES (1, 'x') ON CONFLICT (id) DO UPDATE SET name = 'z'",
    "INSERT INTO t (id, name) VALUES (10, 'x') USING OPERATION_ID 'ro-op-1'",
    "INSERT INTO t (id, name) VALUES (nextval('sq'), 'x')",
    "INSERT INTO t (id, name) SELECT id + 100, name FROM src",
    "INSERT INTO app.t (id) VALUES (1)",
    "UPDATE t SET name = 'u' WHERE id = 1",
    "UPDATE t SET name = 'u' WHERE id = 999",
    "UPDATE t SET name = 'u' WHERE name = 'a' RETURNING id",
    "UPDATE t SET name = 'u' WHERE id IN (SELECT id FROM src)",
    "UPDATE t SET name = src.name FROM src WHERE t.id = src.id",
    "DELETE FROM t WHERE id = 1",
    "DELETE FROM t WHERE name = 'a'",
    "DELETE FROM t WHERE id IN (SELECT id FROM src)",
    "DELETE FROM t USING src WHERE t.id = src.id",
    "MERGE INTO t USING src ON t.id = src.id WHEN MATCHED THEN UPDATE SET name = src.name",
    "TRUNCATE TABLE t",
    "WITH d AS (DELETE FROM t WHERE id = 1 RETURNING id) SELECT id FROM d",
    "INSERT INTO v (id, name) VALUES (10, 'x')",
    "UPDATE v SET name = 'u' WHERE id = 1",
    "DELETE FROM v WHERE id = 1",
    "COPY t (id, name) FROM STDIN",
    // 採番・関数・`DO`（本体の書き込み）。
    "SELECT nextval('sq')",
    "SELECT nextval('sq') FROM src",
    "SELECT setval('sq', 50)",
    "COPY (SELECT nextval('sq') FROM src) TO STDOUT",
    "SELECT fw(20)",
    "SELECT fp(1)",
    "DO $$ BEGIN INSERT INTO t (id, name) VALUES (10, 'x'); END $$",
    "EXPLAIN ANALYZE INSERT INTO t (id, name) VALUES (10, 'x')",
    "EXPLAIN ANALYZE UPDATE t SET name = 'u' WHERE id = 1",
    "EXPLAIN ANALYZE DELETE FROM t WHERE id = 1",
    // 行ロック。
    "SELECT id FROM t WHERE id = 1 FOR UPDATE",
    "SELECT id FROM t WHERE id = 1 FOR SHARE",
    "SELECT id FROM t WHERE id = 1 FOR UPDATE NOWAIT",
    "SELECT id FROM t WHERE id = 1 FOR UPDATE SKIP LOCKED",
    // DDL・権限・ロール。
    "CREATE TABLE made (id BIGINT PRIMARY KEY)",
    "CREATE TABLE made AS SELECT id FROM t",
    "CREATE INDEX made_idx ON t (name)",
    "CREATE SCHEMA made",
    "CREATE SCHEMA made CREATE TABLE made.x (id BIGINT PRIMARY KEY)",
    "CREATE SEQUENCE made_seq",
    "CREATE VIEW made AS SELECT id FROM t",
    "CREATE MATERIALIZED VIEW made AS SELECT id FROM t",
    "CREATE TYPE made AS ENUM ('z')",
    "CREATE FUNCTION made() RETURNS int LANGUAGE sql AS $$ SELECT 1 $$",
    "CREATE ROLE made",
    "ALTER TABLE t ADD COLUMN extra TEXT",
    "ALTER TABLE t RENAME TO made",
    "ALTER SEQUENCE sq RESTART WITH 5",
    "GRANT SELECT ON t TO PUBLIC",
    "DROP TABLE t",
    "DROP VIEW v",
    "DROP SEQUENCE sq",
    "DROP FUNCTION fr()",
    "DROP SCHEMA app CASCADE",
    "DROP TYPE mood",
    "DROP INDEX side_n",
    "REFRESH MATERIALIZED VIEW mv",
    "DROP MATERIALIZED VIEW mv",
    "CREATE TRIGGER made BEFORE INSERT ON app.t FOR EACH ROW EXECUTE FUNCTION trg()",
    "DROP TRIGGER g ON app.t",
    "CREATE POLICY made ON side USING (n > 1)",
    "ALTER POLICY p ON side USING (n > 1)",
    "DROP POLICY p ON side",
    "ALTER ROLE lim NOLOGIN",
    "DROP ROLE lim",
    "GRANT other TO lim",
    "ALTER TABLE t OWNER TO lim",
    "CREATE TEMP TABLE made (id BIGINT PRIMARY KEY)",
];

/// 何も書かない文。どちらの READ ONLY でも成功する。
const READS: &[&str] = &[
    "SELECT id, name FROM t ORDER BY id LIMIT 10",
    "SELECT count(*) FROM t",
    "SELECT t.id FROM t JOIN src ON t.id = src.id",
    "SELECT id FROM t UNION SELECT id FROM src",
    "SELECT 1",
    "SELECT fr()",
    "SELECT id FROM mv ORDER BY id LIMIT 10",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 3) SELECT n FROM r",
    "SELECT * FROM generate_series(1, 3)",
    "SELECT current_schema()",
    "SELECT pg_catalog.current_schema()",
    "SELECT pg_catalog.pg_is_in_recovery()",
    "SELECT lastval()",
    "SELECT currval('sq')",
    "SELECT currval('sq') FROM src",
    "SELECT pg_advisory_lock(4627)",
    "SELECT pg_advisory_unlock(4627)",
    "SELECT set_config('application_name', 'y', false)",
    "COPY t TO STDOUT",
    "EXPLAIN INSERT INTO t (id, name) VALUES (10, 'x')",
    "EXPLAIN DELETE FROM t WHERE id = 1",
    "EXPLAIN ANALYZE SELECT id FROM t",
    "DO $$ BEGIN PERFORM 1; END $$",
    "DECLARE c CURSOR WITH HOLD FOR SELECT id FROM t",
    "FETCH ALL FROM c",
    "CLOSE c",
    "SET application_name = 'x'",
    "RESET application_name",
    "SET TIME ZONE 'UTC'",
    "SHOW TIME ZONE",
    "RESET ROLE",
    "DEALLOCATE ALL",
];

#[test]
fn every_write_form_is_rejected_like_an_explicit_read_only_transaction() {
    let (core, _g) = fixture("sql38-ro-default-writes");
    let baseline = fingerprint(&core);
    for sql in WRITES {
        let mut explicit = Conn::new(&core, "alice");
        explicit.ok("BEGIN READ ONLY");
        assert_eq!(explicit.code(sql), "25006", "explicit: {sql}");
        explicit.ok("ROLLBACK");

        let mut implicit = Conn::read_only(&core, "alice");
        assert_eq!(implicit.code(sql), "25006", "autocommit: {sql}");
        assert_eq!(implicit.txn.status(), TransactionStatus::Idle, "{sql}");
        assert_eq!(fingerprint(&core), baseline, "{sql}");
    }
    // 拒否された採番は値を消費しない（準備で 1 を払い出し済み）。
    assert_eq!(next_value(&core), 2);
    // 指紋に出ない定義は、元の物を消せて `made` を新しく作れることで確かめる。
    let mut c = Conn::new(&core, "alice");
    for sql in [
        "CREATE INDEX made_idx ON t (name)",
        "CREATE TRIGGER made BEFORE INSERT ON app.t FOR EACH ROW EXECUTE FUNCTION trg()",
        "CREATE POLICY made ON side USING (n > 1)",
        "CREATE ROLE made",
        "DROP INDEX side_n",
        "DROP TRIGGER g ON app.t",
        "DROP POLICY p ON side",
        "DROP ROLE lim",
    ] {
        c.ok(sql);
    }
}

/// READ ONLY でなくても受理しない形は、READ ONLY でも同じ SQLSTATE のままで、採番も行も残さない。
///
/// カーソルの問い合わせの採番・SQL／PL 関数の呼び出しと、カタログの表の読み取りは既存の未対応。
///
/// tracked: #4587, #3534, #3562
#[test]
fn forms_unsupported_everywhere_keep_their_sqlstate_and_have_no_effect() {
    let (core, _g) = fixture("sql38-ro-default-unsupported");
    let baseline = fingerprint(&core);
    for (sql, expected) in [
        (
            "DECLARE c CURSOR WITH HOLD FOR SELECT nextval('sq')",
            "42601",
        ),
        (
            "DECLARE c CURSOR WITH HOLD FOR SELECT nextval('sq') FROM src",
            "0A000",
        ),
        ("DECLARE c CURSOR WITH HOLD FOR SELECT fw(20)", "42601"),
        (
            "DECLARE c CURSOR WITH HOLD FOR SELECT fw(id) FROM src",
            "0A000",
        ),
        ("SELECT relname FROM pg_catalog.pg_class", "0A000"),
        ("SELECT table_name FROM information_schema.tables", "0A000"),
    ] {
        for before in [READ_WRITE, "BEGIN READ ONLY", READ_ONLY] {
            let mut c = Conn::new(&core, "alice");
            c.ok(before);
            assert_eq!(c.code(sql), expected, "{before}: {sql}");
        }
    }
    assert_eq!(fingerprint(&core), baseline);
    assert_eq!(next_value(&core), 2);
}

#[test]
fn read_and_session_statements_are_accepted_like_an_explicit_read_only_transaction() {
    let (core, _g) = fixture("sql38-ro-default-reads");
    let mut explicit = Conn::new(&core, "alice");
    let mut implicit = Conn::new(&core, "alice");
    for c in [&mut explicit, &mut implicit] {
        // `currval`・`lastval` はセッションで採番した後だけ読める。
        c.ok("SELECT nextval('sq')");
    }
    let baseline = fingerprint(&core);
    explicit.ok("BEGIN READ ONLY");
    implicit.ok(READ_ONLY);
    for (label, c) in [("explicit", &mut explicit), ("autocommit", &mut implicit)] {
        for sql in READS {
            assert_eq!(c.code(sql), "ok", "{label}: {sql}");
        }
    }
    explicit.ok("COMMIT");
    assert_eq!(fingerprint(&core), baseline);
    assert_eq!(next_value(&core), 4);
}

/// PG17 は一時表の `INSERT`・`UPDATE`・`DELETE` を READ ONLY でも許すが、明示の READ ONLY と同じく拒否する
/// （docs/design/explicit-transaction.md「READ ONLY での書き込み拒否」）。
#[test]
fn temp_table_writes_follow_the_explicit_read_only_decision() {
    let (core, _g) = fixture("sql38-ro-default-temp");
    let mut c = Conn::new(&core, "alice");
    c.ok("CREATE TEMP TABLE tt (id BIGINT PRIMARY KEY)");
    c.ok("INSERT INTO tt (id) VALUES (1)");
    c.ok("CREATE TEMP TABLE od (id BIGINT PRIMARY KEY) ON COMMIT DELETE ROWS");
    for begin in ["BEGIN READ ONLY", READ_ONLY] {
        for sql in [
            "INSERT INTO tt (id) VALUES (2)",
            "UPDATE tt SET id = 5 WHERE id = 1",
            "DELETE FROM tt WHERE id = 1",
            "TRUNCATE tt",
            "DROP TABLE tt",
            "CREATE TEMP TABLE tt2 (id BIGINT PRIMARY KEY)",
            "COPY tt (id) FROM STDIN",
            // 永続表の書き込みは、一時表があるセッションの振り分けを通っても拒否する。
            "INSERT INTO public.t (id, name) VALUES (9, 'x')",
            "DELETE FROM t WHERE id = 1",
        ] {
            c.ok(begin);
            assert_eq!(c.code(sql), "25006", "{begin}: {sql}");
            if begin == "BEGIN READ ONLY" {
                c.ok("ROLLBACK");
            }
        }
    }
    // 読み取りは通り、自動コミットの `ON COMMIT` の適用（一時 DB への書き込み）も妨げない。
    assert_eq!(c.code("SELECT id FROM od"), "ok");
    assert_eq!(c.code("SELECT id FROM tt"), "ok");
    c.ok(READ_WRITE);
    c.ok("INSERT INTO tt (id) VALUES (2)");
}

/// トランザクションの外で常に拒否される文は、PG17 と同じくその拒否のまま。
#[test]
fn statements_that_need_a_transaction_block_keep_25p01() {
    let (core, _g) = fixture("sql38-ro-default-25p01");
    let mut c = Conn::read_only(&core, "alice");
    for sql in [
        "LOCK TABLE t",
        "LOCK TABLE t IN ACCESS SHARE MODE",
        "DECLARE c CURSOR FOR SELECT id FROM t",
        "SET TRANSACTION READ WRITE",
    ] {
        assert_eq!(c.code(sql), "25P01", "{sql}");
        if sql.starts_with("LOCK") {
            // 準備済み文の実行（拡張クエリの Execute）も同じ。
            let prepared = core
                .parse_sql_prepared_with_declared_in_session(&c.session, sql, &[])
                .expect("parse");
            let parsed = core
                .bind_prepared_in_session(&c.session, &prepared, &[])
                .expect("bind");
            let e = core
                .execute_prepared_in_txn(&c.ctx, &mut c.session, &mut c.txn, &prepared, &parsed)
                .expect_err("rejected");
            assert_eq!(e.wire_code(), "25P01", "prepared: {sql}");
        }
    }
}

/// 分割実行の DML は独立に commit する文なので、自動コミットでも拒否する。
#[test]
fn partitioned_dml_is_rejected_in_autocommit() {
    let (core, _g) = new_core("sql38-ro-default-partitioned", LedgerMode::default());
    let mut c = Conn::new(&core, "alice");
    c.ok("CREATE TABLE t (id BIGINT PRIMARY KEY, name TEXT)");
    c.ok("INSERT INTO t (id, name) VALUES (1, 'a') USING OPERATION_ID 'seed'");
    c.ok(READ_ONLY);
    for sql in [
        "UPDATE t SET name = 'u' WHERE id > 0 USING OPERATION_ID 'p1' PARTITIONED CHUNK 1",
        "DELETE FROM t WHERE id > 0 USING OPERATION_ID 'p2' PARTITIONED CHUNK 1",
        "CANCEL PARTITIONED DML 'p1' ON t",
    ] {
        assert_eq!(c.code(sql), "25006", "{sql}");
    }
    c.ok(READ_WRITE);
    c.ok("UPDATE t SET name = 'u' WHERE id > 0 USING OPERATION_ID 'p1' PARTITIONED CHUNK 1");
}

/// 拒否した文の `operation_id` は台帳に残らず、同じ ID の再実行が新規として成功する。
#[test]
fn rejected_operation_id_leaves_no_ledger_entry() {
    let (core, _g) = new_core("sql38-ro-default-ledger", LedgerMode::default());
    let mut c = Conn::new(&core, "alice");
    c.ok("CREATE TABLE t (id BIGINT PRIMARY KEY, name TEXT)");
    c.ok(READ_ONLY);
    let insert = "INSERT INTO t (id, name) VALUES (10, 'x') USING OPERATION_ID 'ro-1'";
    assert_eq!(c.code(insert), "25006");
    c.ok(READ_WRITE);
    c.ok(insert);
    assert_eq!(c.code(insert), "23505");
}

/// `SHOW`・`current_setting` は、書き込みを拒否する状態と一致する。
#[test]
fn transaction_read_only_reports_the_mode_in_force() {
    let (core, _g) = fixture("sql38-ro-default-show");
    let mut c = Conn::new(&core, "alice");
    let observe = |c: &mut Conn<'_>, expected: &str, label: &str| {
        assert_eq!(c.text("SHOW transaction_read_only"), expected, "{label}");
        assert_eq!(
            c.text("SELECT current_setting('transaction_read_only')"),
            expected,
            "{label}"
        );
        let insert = c.code("INSERT INTO t (id, name) VALUES (30, 'x')");
        assert_eq!(insert == "25006", expected == "on", "{label}: {insert}");
        if expected == "off" {
            c.ok("DELETE FROM t WHERE id = 30");
        }
    };
    observe(&mut c, "off", "initial");
    c.ok(READ_ONLY);
    observe(&mut c, "on", "default read only");
    c.ok("BEGIN READ WRITE");
    observe(&mut c, "off", "explicit read write");
    c.ok("COMMIT");
    observe(&mut c, "on", "after commit");
    c.ok(READ_WRITE);
    observe(&mut c, "off", "default read write");
    c.ok(READ_ONLY);
    c.ok("RESET ALL");
    observe(&mut c, "off", "after RESET ALL");
    c.ok(READ_ONLY);
    c.ok("DISCARD ALL");
    observe(&mut c, "off", "after DISCARD ALL");
    // 失敗した Tx の中で変えた既定は残らない。
    c.ok(READ_ONLY);
    c.ok("BEGIN READ WRITE");
    c.ok(READ_WRITE);
    c.ok("ROLLBACK");
    observe(&mut c, "on", "default changed in a rolled back transaction");
}

/// 束縛済みの書き込みを直接受け取る入口も、既定 READ ONLY のセッションでは束縛の前に拒否する。
#[test]
fn bound_write_entries_are_rejected_before_binding() {
    let (core, _g) = fixture("sql38-ro-default-bound");
    let c = Conn::read_only(&core, "alice");
    let (ctx, s) = (&c.ctx, &c.session);
    let codes = [
        core.execute_bound_insert_in_session(ctx, s, "t", 1, None, |_| panic!("bound"))
            .map(|_| ()),
        core.execute_bound_upsert_in_session(ctx, s, "t", 1, None, |_| panic!("bound"))
            .map(|_| ()),
        core.execute_bound_update_in_session(ctx, s, "t", &["name"], None, |_| panic!("bound"))
            .map(|_| ()),
        core.execute_bound_predicate_update_in_session(ctx, s, "t", None, |_| panic!("bound"))
            .map(|_| ()),
        core.execute_bound_predicate_delete_in_session(ctx, s, "t", None, |_| panic!("bound"))
            .map(|_| ()),
        core.execute_bound_partitioned_delete_in_session(ctx, s, "t", None, None, |_| {
            panic!("bound")
        })
        .map(|_| ()),
    ]
    .map(|r| r.expect_err("rejected").wire_code().to_string());
    assert_eq!(codes, ["25006"; 6].map(String::from));
}

/// 応答は対象の有無・持ち主に依らない。DML は通常の権限・存在の検査が先（明示の READ ONLY と同じ順）、
/// 修飾名の解決も先に終わる。
#[test]
fn errors_do_not_depend_on_other_tenants_objects() {
    let (core, _g) = fixture("sql38-ro-default-tenant");
    // `app` は alice の SCHEMA。bob には存在しない名前と区別が付かない。
    let mut bob = Conn::read_only(&core, "bob");
    for (foreign, missing) in [
        (
            "INSERT INTO app.t (id) VALUES (1)",
            "INSERT INTO nosuch.t (id) VALUES (1)",
        ),
        ("DROP TABLE app.t", "DROP TABLE nosuch.t"),
        ("TRUNCATE app.t", "TRUNCATE nosuch.t"),
        ("SELECT nextval('app.sq')", "SELECT nextval('nosuch.sq')"),
        ("COPY app.t FROM STDIN", "COPY nosuch.t FROM STDIN"),
    ] {
        let explicit = |sql: &str| {
            let mut c = Conn::new(&core, "bob");
            c.ok("BEGIN READ ONLY");
            c.code(sql)
        };
        let expected = explicit(missing);
        assert_eq!(bob.code(missing), expected, "{missing}");
        assert_eq!(bob.code(foreign), expected, "{foreign}");
        assert_eq!(explicit(foreign), expected, "{foreign}");
    }
}

/// 権限の無い主体の SQLSTATE。判定の順は明示の READ ONLY と同じで、自テナントに無い物と他テナントの物は
/// 区別できない。
#[test]
fn unprivileged_principal_gets_the_same_errors_as_in_an_explicit_read_only_transaction() {
    let (core, _g) = fixture("sql38-ro-default-privileges");
    let mut bob = Conn::new(&core, "bob");
    bob.ok("CREATE SCHEMA bobs");
    bob.ok("CREATE TABLE bobs.t (id BIGINT PRIMARY KEY)");
    bob.ok("CREATE SEQUENCE bobs.sq");
    drop(bob);
    // `lim`（ロール ID 1）は権限を何も持たない。
    let limited = || {
        let mut session = SessionState::default();
        assert!(session.bind_resolution_tenant("alice"));
        session.bind_role_ids(1, 1);
        Conn::with_session(&core, "alice", session)
    };
    let before = fingerprint(&core);
    // (文の雛形, 権限の無い自テナントの物, その応答, 無い物・他テナントの物, その応答)
    let cases = [
        (
            "INSERT INTO {} (id) VALUES (50)",
            "t",
            "42501",
            "nosuch.t",
            "bobs.t",
            "3F000",
        ),
        (
            "SELECT nextval('{}')",
            "sq",
            "25006",
            "nosuch.t",
            "bobs.sq",
            "3F000",
        ),
        (
            "SELECT setval('{}', 50)",
            "sq",
            "25006",
            "nosuch.t",
            "bobs.sq",
            "3F000",
        ),
        (
            "COPY {} (id) FROM STDIN",
            "t",
            "42501",
            "nosuch.t",
            "bobs.t",
            "3F000",
        ),
        ("DROP TABLE {}", "t", "25006", "nosuch.t", "bobs.t", "3F000"),
        (
            "ALTER TABLE {} ADD COLUMN extra TEXT",
            "t",
            "25006",
            "nosuch.t",
            "bobs.t",
            "3F000",
        ),
        (
            "TRUNCATE TABLE {}",
            "t",
            "42501",
            "nosuch.t",
            "bobs.t",
            "3F000",
        ),
        (
            "CREATE INDEX made_idx ON {} (id)",
            "t",
            "25006",
            "nosuch.t",
            "bobs.t",
            "3F000",
        ),
    ];
    let mut bad = Vec::new();
    for (template, own, own_code, missing, foreign, absent_code) in cases {
        for (name, expected) in [
            (own, own_code),
            (missing, absent_code),
            (foreign, absent_code),
        ] {
            let sql = template.replace("{}", name);
            let mut explicit = limited();
            explicit.ok("BEGIN READ ONLY");
            let mut implicit = limited();
            implicit.ok(READ_ONLY);
            let got = (explicit.code(&sql), implicit.code(&sql));
            if got != (expected.to_string(), expected.to_string()) {
                bad.push(format!("{sql}: want {expected}, got {got:?}"));
            }
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
    assert_eq!(fingerprint(&core), before);
    assert_eq!(next_value(&core), 2);
}

/// 既定 READ ONLY の接続は writer を取らず、他の接続の書き込みを待たせも待ちもしない。
#[test]
fn read_only_default_never_takes_the_writer() {
    let (core, _g) = fixture("sql38-ro-default-writer");
    let mut holder = Conn::new(&core, "alice");
    holder.ok("BEGIN");
    holder.ok("INSERT INTO t (id, name) VALUES (40, 'h')");
    let mut c = Conn::read_only(&core, "alice");
    // writer の待ち（`55P03`）にならず、拒否・読み取りともすぐ返る。
    for sql in [
        "INSERT INTO t (id, name) VALUES (41, 'x')",
        "SELECT fw(41)",
        "SELECT nextval('sq') FROM src",
        "SELECT id FROM t FOR UPDATE",
        "CREATE TABLE app.made (id BIGINT PRIMARY KEY)",
    ] {
        assert_eq!(c.code(sql), "25006", "{sql}");
    }
    c.ok("SELECT fr()");
    c.ok("DO $$ BEGIN PERFORM 1; END $$");
    holder.ok("COMMIT");
}
