//! アドバイザリロックの 4 関数（Issue #4531）の結合テスト。待ちを伴う振る舞いは
//! `tests/sql4531_advisory_lock_wait.rs`、設計は `docs/design/advisory-lock.md`。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::exec::{Cell, ColumnMeta, QueryResult};
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        CleanupGuard(path),
    )
}

struct Conn<'e> {
    core: &'e EngineCore,
    ctx: PolicyContext,
    session: SessionState,
    txn: SessionTransaction<'e>,
}

impl<'e> Conn<'e> {
    fn new(core: &'e EngineCore, tenant: &str) -> Self {
        let mut session = SessionState::default();
        session.allow_ddl();
        session.bind_resolution_tenant(tenant);
        Conn {
            core,
            ctx: PolicyContext::with_visibilities(
                tenant,
                [Visibility::Public, Visibility::Private],
            )
            .expect("valid tenant"),
            session,
            txn: core.new_session_transaction(),
        }
    }

    fn run(&mut self, sql: &str) -> Result<SqlOutcome, (&'static str, String)> {
        self.core
            .execute_sql_in_txn(&self.ctx, &mut self.session, &mut self.txn, sql)
            .map_err(|e| (e.wire_code(), e.client_message()))
    }

    fn ok(&mut self, sql: &str) -> SqlOutcome {
        self.run(sql)
            .unwrap_or_else(|e| panic!("{sql:?} should succeed: {e:?}"))
    }

    fn query(&mut self, sql: &str) -> QueryResult {
        match self.ok(sql) {
            SqlOutcome::Query(r) => r,
            other => panic!("expected rows for {sql:?}, got {other:?}"),
        }
    }

    fn cell(&mut self, sql: &str) -> Cell {
        let mut r = self.query(sql);
        assert_eq!(r.rows.len(), 1, "{sql}");
        r.rows.remove(0).cells.remove(0)
    }

    fn truth(&mut self, sql: &str) -> bool {
        match self.cell(sql) {
            Cell::Bool(b) => b,
            other => panic!("expected boolean for {sql:?}, got {other:?}"),
        }
    }

    fn lock(&mut self, key: &str) {
        let sql = format!("SELECT pg_advisory_lock({key})");
        assert_eq!(self.cell(&sql), Cell::Text(String::new()), "{sql}");
    }

    fn try_lock(&mut self, key: &str) -> bool {
        self.truth(&format!("SELECT pg_try_advisory_lock({key})"))
    }

    fn unlock(&mut self, key: &str) -> bool {
        self.truth(&format!("SELECT pg_advisory_unlock({key})"))
    }

    fn code(&mut self, sql: &str) -> &'static str {
        match self.run(sql) {
            Ok(o) => panic!("{sql:?} should be rejected, got {o:?}"),
            Err((code, _)) => code,
        }
    }
}

fn column(r: &QueryResult) -> (&str, String) {
    match r.columns.as_slice() {
        [ColumnMeta::Computed { name, ty }] => (name.as_str(), format!("{ty:?}")),
        other => panic!("expected one computed column, got {other:?}"),
    }
}

#[test]
fn columns_values_and_key_spaces() {
    let (core, _g) = new_core("sql4531-forms");
    let mut a = Conn::new(&core, "alice");
    let mut other = Conn::new(&core, "alice");

    for (sql, name, ty) in [
        (
            "SELECT pg_advisory_lock(1)",
            "pg_advisory_lock",
            "Some(Text)",
        ),
        (
            "SELECT pg_try_advisory_lock(1)",
            "pg_try_advisory_lock",
            "Some(Boolean)",
        ),
        (
            "SELECT pg_advisory_unlock(1)",
            "pg_advisory_unlock",
            "Some(Boolean)",
        ),
        (
            "SELECT pg_advisory_unlock_all()",
            "pg_advisory_unlock_all",
            "Some(Text)",
        ),
        (
            "SELECT pg_catalog.pg_advisory_lock(72707369) AS l",
            "l",
            "Some(Text)",
        ),
    ] {
        assert_eq!(column(&a.query(sql)), (name, ty.to_string()), "{sql}");
    }
    a.ok("SELECT pg_advisory_unlock_all()");

    // 1 引数と 2 引数の鍵は別の空間。
    a.lock("1, 2");
    assert!(other.try_lock("4294967298"));
    assert!(!other.try_lock("1, 2"));
    // 2^53 を超えるキーは丸めない。
    a.lock("9007199254740993");
    assert!(other.try_lock("9007199254740992"));
    assert!(!other.try_lock("9007199254740993"));
    a.lock("9223372036854775807");
    a.lock("-9223372036854775808");
    assert!(!other.try_lock("'9223372036854775807'"));
    assert!(!other.try_lock("'-9223372036854775808'"));
    // 定数式・キャスト・型の決まらない文字列は同じ鍵になる。
    a.lock("1 + 2");
    assert!(!other.try_lock("' 3 '"));
    assert!(!other.try_lock("CAST(3 AS bigint)"));
    assert!(!other.try_lock("'1', 2"));
}

#[test]
fn literal_keys_follow_the_integer_input_syntax() {
    let (core, _g) = new_core("sql4531-literal");
    let mut a = Conn::new(&core, "alice");
    let mut other = Conn::new(&core, "alice");
    for (literal, value) in [
        ("'0x1A'", "26"),
        ("'-0o17'", "-15"),
        ("'+0b101'", "5"),
        ("'1_000'", "1000"),
        ("'\x0b7\x0b'", "7"),
        ("'0x7fff_ffff_ffff_ffff'", "9223372036854775807"),
        ("'-0x8000000000000000'", "-9223372036854775808"),
    ] {
        a.lock(literal);
        assert!(!other.try_lock(value), "{literal:?}");
        assert!(a.unlock(value), "{literal:?}");
    }
    a.lock("'0x1A', '1_000'");
    assert!(!other.try_lock("26, 1000"));
    assert!(a.unlock("26, 1000"));

    for (args, code) in [
        ("'1__000'", "22P02"),
        ("'_1'", "22P02"),
        ("'0x'", "22P02"),
        ("1, '1_'", "22P02"),
        ("'0x8000000000000000'", "22003"),
        ("'0x80000000', 1", "22003"),
        ("1, '-2_147_483_649'", "22003"),
    ] {
        let sql = format!("SELECT pg_advisory_lock({args})");
        assert_eq!(a.code(&sql), code, "{sql}");
    }
}

#[test]
fn null_arguments_return_null_without_touching_locks() {
    let (core, _g) = new_core("sql4531-null");
    let mut a = Conn::new(&core, "alice");
    for sql in [
        "SELECT pg_advisory_lock(NULL)",
        "SELECT pg_try_advisory_lock(NULL)",
        "SELECT pg_advisory_unlock(NULL)",
        "SELECT pg_advisory_lock(NULL, 1)",
        "SELECT pg_advisory_unlock(1, NULL)",
    ] {
        assert_eq!(a.cell(sql), Cell::Null, "{sql}");
    }
}

#[test]
fn reentrant_locks_are_released_one_at_a_time() {
    let (core, _g) = new_core("sql4531-count");
    let mut a = Conn::new(&core, "alice");
    let mut other = Conn::new(&core, "alice");
    a.lock("10");
    a.lock("10");
    assert!(a.try_lock("10"));
    assert!(a.unlock("10"));
    assert!(a.unlock("10"));
    assert!(!other.try_lock("10"));
    assert!(a.unlock("10"));
    assert!(!a.unlock("10"));
    assert!(other.try_lock("10"));
    // 他セッションの保持分は解放できない。
    assert!(!a.unlock("10"));

    a.lock("11");
    a.lock("11");
    a.ok("SELECT pg_advisory_unlock_all()");
    assert!(other.try_lock("11"));
}

#[test]
fn locks_ignore_transaction_outcome_and_follow_the_session() {
    let (core, _g) = new_core("sql4531-txn");
    let mut a = Conn::new(&core, "alice");
    let mut other = Conn::new(&core, "alice");

    a.ok("BEGIN");
    a.ok("SAVEPOINT s");
    a.lock("20");
    a.ok("ROLLBACK TO SAVEPOINT s");
    a.ok("ROLLBACK");
    assert!(!other.try_lock("20"));
    assert!(a.unlock("20"));

    a.ok("BEGIN READ ONLY");
    a.lock("21");
    assert!(a.unlock("21"));
    a.ok("COMMIT");

    // DDL を積んだ Tx でも受理する。
    a.ok("BEGIN");
    a.ok("CREATE TABLE t4531 (id INTEGER)");
    a.lock("22");
    a.ok("COMMIT");
    assert!(!other.try_lock("22"));

    a.ok("BEGIN");
    assert_eq!(a.code("SELECT 1/0"), "22012");
    assert_eq!(a.code("SELECT pg_advisory_unlock_all()"), "25P02");
    a.ok("ROLLBACK");
    assert!(!other.try_lock("22"));

    a.ok("RESET ALL");
    a.ok("DEALLOCATE ALL");
    assert!(!other.try_lock("22"));
    a.ok("DISCARD ALL");
    assert!(other.try_lock("22"));
}

#[test]
fn dropping_the_session_releases_its_locks() {
    let (core, _g) = new_core("sql4531-drop");
    let mut other = Conn::new(&core, "alice");
    {
        let mut a = Conn::new(&core, "alice");
        a.ok("BEGIN");
        a.lock("30");
        assert!(!other.try_lock("30"));
    }
    assert!(other.try_lock("30"));
}

#[test]
fn replica_accepts_locks_within_its_own_process() {
    let path = unique_db_path("sql4531-replica");
    let mut storage = Storage::open(&path).expect("open storage");
    storage.enable_change_log().expect("enable change log");
    drop(storage);
    let storage = Storage::open(&path).expect("reopen storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_read_replica()
        .expect("replica");
    let _g = CleanupGuard(path);
    let mut a = Conn::new(&core, "alice");
    a.lock("1");
    assert!(a.unlock("1"));
}

/// 3 テナント。bob が同じ鍵の保持・上限到達のどの状態でも、alice の応答は何も無い場合と一致する。
#[test]
fn other_tenants_state_is_not_observable() {
    fn alice_script(core: &EngineCore) -> Vec<String> {
        let mut a = Conn::new(core, "alice");
        let mut a2 = Conn::new(core, "alice");
        let mut out = Vec::new();
        for (who, sql) in [
            (0, "SELECT pg_advisory_unlock(1)"),
            (0, "SELECT pg_try_advisory_lock(1)"),
            (0, "SELECT pg_advisory_lock(1)"),
            (1, "SELECT pg_try_advisory_lock(1)"),
            (1, "SELECT pg_try_advisory_lock(2)"),
            (0, "SELECT pg_advisory_lock(100, 1)"),
            (0, "SELECT pg_advisory_unlock(1)"),
            (0, "SELECT pg_advisory_unlock_all()"),
            (1, "SELECT pg_advisory_lock(1)"),
        ] {
            let conn = if who == 0 { &mut a } else { &mut a2 };
            out.push(format!("{:?}", conn.run(sql)));
        }
        out
    }

    let (empty, _g1) = new_core("sql4531-empty");
    let expected = alice_script(&empty);

    let (busy, _g2) = new_core("sql4531-busy");
    let mut bobs: Vec<Conn> = (0..16).map(|_| Conn::new(&busy, "bob")).collect();
    let mut key = 0;
    for bob in &mut bobs {
        for _ in 0..16 {
            key += 1;
            bob.lock(&key.to_string());
        }
    }
    let mut carol = Conn::new(&busy, "carol");
    carol.lock("1");
    carol.lock("100, 1");
    assert_eq!(alice_script(&busy), expected);
}

#[test]
fn holding_limits_reject_with_a_fixed_message() {
    let (core, _g) = new_core("sql4531-limits");
    let mut conns: Vec<Conn> = (0..17).map(|_| Conn::new(&core, "alice")).collect();
    let mut key = 0;
    for conn in conns.iter_mut().take(16) {
        for _ in 0..16 {
            key += 1;
            conn.lock(&key.to_string());
        }
    }
    let expected = (
        "54000",
        "payload too large: too many advisory locks".to_string(),
    );
    // セッションの上限と、テナントの上限。
    for (i, sql) in [
        (0, "SELECT pg_advisory_lock(1000)"),
        (0, "SELECT pg_try_advisory_lock(1000)"),
        (16, "SELECT pg_advisory_lock(1000)"),
        (16, "SELECT pg_try_advisory_lock(1000)"),
    ] {
        assert_eq!(conns[i].run(sql).unwrap_err(), expected, "{i} {sql}");
    }
    assert!(Conn::new(&core, "bob").try_lock("1000"));
}

#[test]
fn argument_types_and_counts_are_checked() {
    let (core, _g) = new_core("sql4531-types");
    let mut a = Conn::new(&core, "alice");
    for sql in [
        "SELECT pg_advisory_lock()",
        "SELECT pg_advisory_lock(1, 2, 3)",
        "SELECT pg_advisory_lock(1.5)",
        "SELECT pg_advisory_lock(true)",
        "SELECT pg_advisory_lock(9223372036854775808)",
        "SELECT pg_advisory_lock(1, 5000000000)",
        "SELECT pg_advisory_lock(5000000000, 1)",
        "SELECT pg_advisory_lock(NULL, 1.5)",
        "SELECT pg_advisory_unlock_all(1)",
    ] {
        assert_eq!(a.code(sql), "42883", "{sql}");
    }
    assert_eq!(a.code("SELECT pg_advisory_lock('abc')"), "22P02");
    assert_eq!(
        a.code("SELECT pg_advisory_lock('99999999999999999999')"),
        "22003"
    );
    assert_eq!(a.code("SELECT pg_advisory_lock(1, '5000000000')"), "22003");
}

/// 専用形以外の位置と、提供しない形。
///
/// tracked: #3562
/// intentional: docs/design/advisory-lock.md
#[test]
fn other_positions_and_unprovided_functions_are_feature_not_supported() {
    let (core, _g) = new_core("sql4531-reject");
    let mut a = Conn::new(&core, "alice");
    a.ok("CREATE TABLE t (id INTEGER)");
    // 本体の定義は通るが、呼び出しは拒否される。
    a.ok("CREATE FUNCTION f() RETURNS text AS $$ SELECT pg_advisory_lock(1) $$ LANGUAGE sql");
    for sql in [
        "SELECT pg_advisory_lock(1), 1",
        "SELECT pg_advisory_lock(1), pg_advisory_lock(2)",
        "SELECT pg_advisory_lock(1) FROM t",
        "SELECT pg_advisory_lock(id) FROM t",
        "SELECT id FROM t WHERE id = pg_advisory_lock(1)",
        "SELECT pg_try_advisory_lock(1) WHERE false",
        "SELECT pg_try_advisory_lock(1) LIMIT 0",
        "SELECT 1 WHERE pg_try_advisory_lock(1)",
        "SELECT coalesce(pg_try_advisory_lock(1), true)",
        "SELECT pg_advisory_lock_shared(1)",
        "SELECT pg_try_advisory_lock_shared(1)",
        "SELECT pg_advisory_unlock_shared(1)",
        "SELECT pg_advisory_xact_lock(1)",
        "SELECT pg_advisory_xact_lock_shared(1)",
        "SELECT pg_try_advisory_xact_lock(1)",
        "SELECT pg_catalog.pg_try_advisory_xact_lock_shared(1)",
        "CREATE TABLE ct AS SELECT pg_advisory_lock(1)",
        "DO $$ BEGIN PERFORM pg_advisory_lock(1); END $$",
        "WITH RECURSIVE r(n) AS (SELECT pg_advisory_lock(1) UNION ALL SELECT n FROM r) SELECT * FROM r",
        "SELECT f()",
    ] {
        assert_eq!(a.code(sql), "0A000", "{sql}");
    }
    // 索引式・生成列は、PostgreSQL 17 と同じく不変でない関数として拒否する。
    for sql in [
        "CREATE INDEX ix ON t ((pg_try_advisory_lock(id)))",
        "CREATE TABLE g (id INTEGER, x BOOLEAN GENERATED ALWAYS AS (pg_try_advisory_lock(id)) STORED)",
    ] {
        assert_eq!(a.code(sql), "42P17", "{sql}");
    }
    // 拒否された形はロックを残さない。
    let mut other = Conn::new(&core, "alice");
    assert!(other.try_lock("1"));
}

/// 関数呼び出しを文法として受けない位置は、他の関数と同じ構文の拒否になる。
#[test]
fn positions_without_function_calls_stay_syntax_errors() {
    let (core, _g) = new_core("sql4531-syntax");
    let mut a = Conn::new(&core, "alice");
    for sql in [
        "SELECT NOT pg_try_advisory_lock(1)",
        "EXPLAIN SELECT pg_advisory_lock(1)",
        "CREATE VIEW v AS SELECT pg_try_advisory_lock(1)",
        "CREATE TABLE c (id INTEGER CHECK (pg_try_advisory_lock(1)))",
        "CREATE TABLE d (id INTEGER, x BOOLEAN DEFAULT pg_try_advisory_lock(1))",
    ] {
        assert_eq!(a.code(sql), "42601", "{sql}");
    }
    assert!(Conn::new(&core, "alice").try_lock("1"));
}

#[test]
fn names_are_reserved_and_calls_are_not_classified_as_writes() {
    let (core, _g) = new_core("sql4531-reserved");
    let mut a = Conn::new(&core, "alice");
    for name in ["pg_advisory_lock", "pg_advisory_xact_lock"] {
        assert_eq!(a.code(&format!("CREATE FUNCTION {name}(a) AS a")), "42723");
    }
    assert_eq!(
        engine::sql::statement_splitter::classify_statement("SELECT pg_advisory_lock(1)"),
        engine::sql::statement_splitter::StatementEffect::ReadOnly
    );
}

/// writer を持つ暗黙トランザクションの中で待たないよう、本体の動的 SQL からは実行しない。
///
/// intentional: docs/design/advisory-lock.md
#[test]
fn dynamic_sql_in_a_body_is_feature_not_supported_and_never_waits() {
    let (core, _g) = new_core("sql4531-dynamic");
    let mut holder = Conn::new(&core, "alice");
    holder.lock("1");
    let mut a = Conn::new(&core, "alice");
    a.ok(
        "CREATE FUNCTION g() RETURNS integer AS $$ BEGIN EXECUTE 'SELECT pg_advisory_lock(1)'; \
          RETURN 1; END $$ LANGUAGE plpgsql",
    );
    for sql in [
        "DO $$ BEGIN EXECUTE 'SELECT pg_advisory_lock(1)'; END $$",
        "SELECT g()",
    ] {
        assert_eq!(a.code(sql), "0A000", "{sql}");
    }
    assert_eq!(core.advisory_lock_waiters("alice"), 0);
}

/// `t4531r` の行数。
fn count(c: &mut Conn<'_>) -> usize {
    c.query("SELECT v FROM t4531r").rows.len()
}

fn add_row(c: &mut Conn<'_>, id: i64) {
    c.ok(&format!("INSERT INTO t4531r (id, v) VALUES ({id}, {id})"));
}

fn refresh_setup(core: &EngineCore) -> (Conn<'_>, Conn<'_>) {
    let mut a = Conn::new(core, "alice");
    a.ok("CREATE TABLE t4531r (id BIGINT PRIMARY KEY, v BIGINT)");
    add_row(&mut a, 1);
    (a, Conn::new(core, "alice"))
}

#[test]
fn an_unused_transaction_reads_the_state_at_the_time_of_the_lock() {
    for (i, begin) in [
        "BEGIN",
        "BEGIN ISOLATION LEVEL READ COMMITTED",
        "BEGIN ISOLATION LEVEL READ UNCOMMITTED",
        "BEGIN READ ONLY",
    ]
    .iter()
    .enumerate()
    {
        for function in ["pg_advisory_lock", "pg_try_advisory_lock"] {
            let (core, _g) = new_core(&format!("sql4531-fresh-{i}-{function}"));
            let (mut a, mut b) = refresh_setup(&core);
            b.ok(begin);
            // 設定文と savepoint は行を読まない。
            b.ok("SET statement_timeout = 0");
            b.ok("SAVEPOINT s");
            add_row(&mut a, 2);
            b.ok(&format!("SELECT {function}(1)"));
            assert_eq!(count(&mut b), 2, "{begin} {function}");
            // PostgreSQL 17 と同じく、ロックの文は「問い合わせ」に数える。
            assert_eq!(
                b.code("SET TRANSACTION ISOLATION LEVEL SERIALIZABLE"),
                "25001"
            );
        }
    }
}

/// 開き直した後も、読んだ表を後続の commit が書き換えれば `40001` になる。
#[test]
fn the_reopened_snapshot_keeps_the_serialization_check() {
    let (core, _g) = new_core("sql4531-fresh-conflict");
    let (mut a, mut b) = refresh_setup(&core);
    b.ok("BEGIN");
    add_row(&mut a, 2);
    b.lock("1");
    assert_eq!(count(&mut b), 2);
    add_row(&mut a, 3);
    assert_eq!(b.code("INSERT INTO t4531r (id, v) VALUES (4, 4)"), "40001");
    b.ok("ROLLBACK");

    // 衝突が無ければ、読んだ後でも書ける（開き直す前の commit は衝突に数えない）。
    b.ok("BEGIN");
    add_row(&mut a, 5);
    b.lock("1");
    assert_eq!(count(&mut b), 4);
    add_row(&mut b, 6);
    b.ok("COMMIT");
}

/// REPEATABLE READ 以上は起点を開き直さず、`BEGIN` とロックの文の間の commit も読まない。
/// PostgreSQL 17 は最初の文でスナップショットを取るのでこの commit を読む（ロックに限らない既存の差）。
/// 待っている間の commit を読まない点（PostgreSQL 17 と同じ）は `sql4531_advisory_lock_wait.rs`。
///
/// intentional: docs/design/advisory-lock.md
#[test]
fn repeatable_read_and_serializable_keep_the_snapshot() {
    for (i, level) in ["REPEATABLE READ", "SERIALIZABLE"].iter().enumerate() {
        let (core, _g) = new_core(&format!("sql4531-rr-{i}"));
        let (mut a, mut b) = refresh_setup(&core);
        b.ok(&format!("BEGIN ISOLATION LEVEL {level}"));
        add_row(&mut a, 2);
        b.lock("1");
        assert_eq!(count(&mut b), 1, "{level}");
        // 新しいキーの `INSERT` の `40001` は、表単位の衝突判定による（PostgreSQL 17 は受理する）。
        assert_eq!(b.code("INSERT INTO t4531r (id, v) VALUES (3, 3)"), "40001");
    }
}

/// 表を読んだ後の Tx はスナップショットを開き直さない（PostgreSQL 17 の READ COMMITTED との差）。
///
/// intentional: docs/design/advisory-lock.md
#[test]
fn a_transaction_that_already_read_keeps_its_snapshot() {
    let (core, _g) = new_core("sql4531-read-first");
    let (mut a, mut b) = refresh_setup(&core);
    b.ok("BEGIN");
    assert_eq!(count(&mut b), 1);
    add_row(&mut a, 2);
    b.lock("1");
    assert_eq!(count(&mut b), 1);
    assert_eq!(b.code("INSERT INTO t4531r (id, v) VALUES (3, 3)"), "40001");
}

/// `READ ONLY` の `READ COMMITTED` は、表を読んだ後でもロックの取得時点から読み直す。
#[test]
fn a_read_only_transaction_is_refreshed_even_after_reading() {
    let (core, _g) = new_core("sql4531-read-only-after-read");
    let (mut a, mut b) = refresh_setup(&core);
    b.ok("BEGIN READ ONLY");
    assert_eq!(count(&mut b), 1);
    add_row(&mut a, 2);
    assert_eq!(count(&mut b), 1);
    b.lock("1");
    assert_eq!(count(&mut b), 2);
    b.ok("COMMIT");
}

/// `DECLARE` も表を読んだことになり、起点は開き直さない。
///
/// intentional: docs/design/advisory-lock.md
#[test]
fn declaring_a_cursor_keeps_the_snapshot() {
    let (core, _g) = new_core("sql4531-declare-first");
    let (mut a, mut b) = refresh_setup(&core);
    b.ok("BEGIN");
    b.ok("DECLARE c CURSOR FOR SELECT v FROM t4531r");
    add_row(&mut a, 2);
    b.lock("1");
    assert_eq!(count(&mut b), 1);
}
