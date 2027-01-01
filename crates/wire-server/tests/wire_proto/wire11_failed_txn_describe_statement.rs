//! 失敗した明示トランザクションの中の Describe(Statement) と空文の Bind の契約
//! （WIRE-11・SQL-31・Issue #4583）の結合テスト。応答は PostgreSQL 17 の実測と同じ
//! （`scripts/pg17_compare/failed_txn/`）。あわせて、存在しない列の `42703` を返す段を固定する
//! （PostgreSQL 17 は Parse で返す。揃えない決定は
//! `docs/design/wire-extended-query-bind-execute-sync.md`「PG17 との差（`42703` の段）」）。

use crate::common;
use crate::temp_db;
use crate::wire11_idle_sync_implicit_txn::bind_with_params;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::storage::{Storage, Visibility};

use common::*;

const TENANT: &str = "tenant-a";
/// 管理ロール `adm` の ID（作成順で 1。表の所有者）。
const OWNER: u64 = 1;

/// 行を返す文。
const ROW_STATEMENTS: &[&str] = &[
    "SELECT secret_col FROM secret_tbl",
    "SELECT secret_col FROM secret_tbl WHERE id = $1",
    "INSERT INTO secret_tbl (id, secret_col) VALUES (9, 'x') RETURNING secret_col",
    "UPDATE secret_tbl SET secret_col = 'y' WHERE id = 1 RETURNING secret_col",
    "DELETE FROM secret_tbl WHERE id = 1 RETURNING secret_col",
    "EXPLAIN SELECT secret_col FROM secret_tbl",
    "SHOW search_path",
    "FETCH 1 FROM secret_cur",
];

/// 行を返さない文。
const NO_ROW_STATEMENTS: &[&str] = &[
    "INSERT INTO secret_tbl (id, secret_col) VALUES (9, 'x')",
    "INSERT INTO secret_tbl (id, secret_col) VALUES ($1, $2)",
    "UPDATE secret_tbl SET secret_col = 'y' WHERE id = $1",
    "DELETE FROM secret_tbl WHERE id = $1",
    "SET search_path TO public",
    "SAVEPOINT sp",
    "ROLLBACK",
    "COMMIT",
    "MOVE 1 IN secret_cur",
    "",
    "/* empty */",
];

fn ctx() -> PolicyContext {
    PolicyContext::with_visibilities(TENANT, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn owner_session() -> SessionState {
    let mut s = SessionState::default();
    s.bind_role_ids(OWNER, OWNER);
    s.grant_bootstrap_all_privileges();
    s.allow_ddl();
    s
}

fn run(core: &EngineCore, s: &mut SessionState, sql: &str) {
    if let Err(e) = core.execute_sql_in_session(&ctx(), s, sql) {
        panic!("{sql}: {e}");
    }
}

/// `alice` に `secret_tbl` の権限を付与したサーバーを起動する。
fn serve() -> (TcpStream, Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("wire11-failed-txn-describe");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    let mut op = SessionState::default();
    op.allow_ddl();
    for sql in ["CREATE ROLE adm", "CREATE ROLE alice LOGIN"] {
        run(&core, &mut op, sql);
    }
    let mut owner = owner_session();
    for sql in [
        "CREATE TABLE secret_tbl (id BIGINT PRIMARY KEY, secret_col TEXT)",
        "INSERT INTO secret_tbl (id, secret_col) VALUES (1, 'a')",
        "GRANT SELECT, INSERT, UPDATE, DELETE ON secret_tbl TO alice",
    ] {
        run(&core, &mut owner, sql);
    }
    let users = write_user_store_file(&[("alice", TENANT, "pw-alice")]);
    let addr = spawn_server_with_engine(&users, Arc::clone(&core));
    let stream = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
    (stream, core, guard)
}

/// `ReadyForQuery` までの応答。
struct Reply {
    kinds: Vec<u8>,
    bodies: Vec<Vec<u8>>,
    status: u8,
}

impl Reply {
    fn kinds(&self) -> String {
        self.kinds.iter().map(|&k| k as char).collect()
    }

    /// 最初の ErrorResponse の本文。
    fn error(&self) -> Option<String> {
        let i = self.kinds.iter().position(|&k| k == b'E')?;
        Some(String::from_utf8_lossy(&self.bodies[i]).into_owned())
    }

    fn body_of(&self, kind: u8) -> Option<&[u8]> {
        let i = self.kinds.iter().position(|&k| k == kind)?;
        Some(&self.bodies[i])
    }
}

fn drain(s: &mut TcpStream) -> Reply {
    let (mut kinds, mut bodies) = (Vec::new(), Vec::new());
    loop {
        let (kind, body) = read_message(s);
        if kind == b'Z' {
            let status = body.first().copied().expect("status byte");
            return Reply {
                kinds,
                bodies,
                status,
            };
        }
        kinds.push(kind);
        bodies.push(body);
    }
}

fn sync(s: &mut TcpStream) -> Reply {
    send_length_prefixed_message(s, b'S', b"");
    drain(s)
}

fn simple(s: &mut TcpStream, sql: &str) {
    send_simple_query(s, sql);
    let r = drain(s);
    assert!(r.error().is_none(), "{sql}: {:?}", r.error());
}

fn parse(s: &mut TcpStream, name: &str, sql: &str) {
    send_length_prefixed_message(s, b'P', &parse_body(name, sql, 0));
    let r = sync(s);
    assert_eq!(r.kinds(), "1", "{sql}: {:?}", r.error());
}

fn describe(s: &mut TcpStream, name: &str) -> Reply {
    let mut body = vec![b'S'];
    body.extend_from_slice(name.as_bytes());
    body.push(0);
    send_length_prefixed_message(s, b'D', &body);
    sync(s)
}

fn bind(s: &mut TcpStream, name: &str) -> Reply {
    send_length_prefixed_message(s, b'B', &bind_body("", name));
    sync(s)
}

/// 無名 portal へ Bind して Execute する。
fn bind_execute(s: &mut TcpStream, name: &str) -> Reply {
    send_length_prefixed_message(s, b'B', &bind_body("", name));
    send_length_prefixed_message(s, b'E', &execute_body("", 0));
    sync(s)
}

/// 明示トランザクションを開いて失敗させる。
fn fail_txn(s: &mut TcpStream) {
    simple(s, "BEGIN");
    send_simple_query(s, "SELECT nope FROM secret_tbl");
    assert_eq!(drain(s).status, b'E');
}

/// 文を `s0`, `s1`, ... の名前で Parse し、トランザクションの外の `ParameterDescription` を返す。
fn parse_all(s: &mut TcpStream, prefix: &str, sqls: &[&str]) -> Vec<Vec<u8>> {
    sqls.iter()
        .enumerate()
        .map(|(i, sql)| {
            let name = format!("{prefix}{i}");
            parse(s, &name, sql);
            let r = describe(s, &name);
            r.body_of(b't')
                .unwrap_or_else(|| panic!("{sql}: {:?}", r.error()))
                .to_vec()
        })
        .collect()
}

fn assert_rows_rejected(s: &mut TcpStream) {
    for (i, sql) in ROW_STATEMENTS.iter().enumerate() {
        let r = describe(s, &format!("r{i}"));
        assert_eq!(r.kinds(), "E", "{sql}");
        assert_eq!(r.status, b'E', "{sql}");
        let e = r.error().expect("error body");
        assert!(e.contains("C25P02"), "{sql}: {e}");
        for leaked in ["secret_tbl", "secret_col", "secret_cur"] {
            assert!(!e.contains(leaked), "{sql}: {e}");
        }
    }
}

fn assert_no_rows_described(s: &mut TcpStream, params: &[Vec<u8>]) {
    for (i, sql) in NO_ROW_STATEMENTS.iter().enumerate() {
        let r = describe(s, &format!("n{i}"));
        assert_eq!(r.kinds(), "tn", "{sql}: {:?}", r.error());
        assert_eq!(r.status, b'E', "{sql}");
        assert_eq!(r.body_of(b't'), Some(params[i].as_slice()), "{sql}");
    }
}

/// 全文を Parse し、行を返さない文の公告 OID を返す。
fn prepare_world(s: &mut TcpStream) -> Vec<Vec<u8>> {
    simple(
        s,
        "DECLARE secret_cur CURSOR WITH HOLD FOR SELECT id FROM secret_tbl ORDER BY id",
    );
    parse_all(s, "r", ROW_STATEMENTS);
    parse_all(s, "n", NO_ROW_STATEMENTS)
}

#[test]
fn describe_statement_in_failed_txn_rejects_only_row_returning_statements() {
    let (mut s, _core, _g) = serve();
    let params = prepare_world(&mut s);
    fail_txn(&mut s);
    assert_rows_rejected(&mut s);
    assert_no_rows_described(&mut s, &params);
    simple(&mut s, "ROLLBACK");
}

#[test]
fn describe_statement_in_failed_txn_does_not_reflect_revoke() {
    let (mut s, core, _g) = serve();
    let params = prepare_world(&mut s);
    fail_txn(&mut s);
    run(
        &core,
        &mut owner_session(),
        "REVOKE SELECT, INSERT, UPDATE, DELETE ON secret_tbl FROM alice",
    );
    assert_rows_rejected(&mut s);
    assert_no_rows_described(&mut s, &params);
}

#[test]
fn describe_statement_in_failed_txn_does_not_reflect_drop() {
    let (mut s, core, _g) = serve();
    let params = prepare_world(&mut s);
    fail_txn(&mut s);
    run(&core, &mut owner_session(), "DROP TABLE secret_tbl");
    assert_rows_rejected(&mut s);
    assert_no_rows_described(&mut s, &params);
}

#[test]
fn empty_statement_parses_but_does_not_bind_in_failed_txn() {
    let (mut s, _core, _g) = serve();
    for (i, sql) in ["", "/* empty */"].iter().enumerate() {
        let (before, after) = (format!("before{i}"), format!("after{i}"));
        parse(&mut s, &before, sql);
        fail_txn(&mut s);
        parse(&mut s, &after, sql);
        for name in [&before, &after] {
            let r = bind(&mut s, name);
            assert_eq!(r.kinds(), "E", "{sql}");
            assert_eq!(r.status, b'E', "{sql}");
            let e = r.error().expect("error body");
            assert!(e.contains("C25P02"), "{sql}: {e}");
        }
        simple(&mut s, "ROLLBACK");
        assert_eq!(bind_execute(&mut s, &before).kinds(), "2I", "{sql}");
    }
}

#[test]
fn describe_and_bind_work_again_after_recovery() {
    let (mut s, _core, _g) = serve();
    parse(&mut s, "sel", "SELECT secret_col FROM secret_tbl");
    let check = |s: &mut TcpStream, label: &str| {
        let r = describe(s, "sel");
        assert_eq!(r.kinds(), "tT", "{label}: {:?}", r.error());
        let r = bind_execute(s, "sel");
        assert_eq!(r.kinds(), "2DC", "{label}: {:?}", r.error());
    };
    check(&mut s, "outside a transaction");
    simple(&mut s, "BEGIN");
    check(&mut s, "healthy transaction");
    simple(&mut s, "ROLLBACK");

    fail_txn(&mut s);
    simple(&mut s, "ROLLBACK");
    check(&mut s, "after ROLLBACK");

    simple(&mut s, "BEGIN");
    simple(&mut s, "SAVEPOINT sp");
    send_simple_query(&mut s, "SELECT nope FROM secret_tbl");
    assert_eq!(drain(&mut s).status, b'E');
    simple(&mut s, "ROLLBACK TO SAVEPOINT sp");
    check(&mut s, "after ROLLBACK TO");
    simple(&mut s, "ROLLBACK");
}

#[test]
fn rollback_leaves_failed_txn_through_describe_bind_execute() {
    let (mut s, _core, _g) = serve();
    fail_txn(&mut s);
    parse(&mut s, "rb", "ROLLBACK");
    assert_eq!(describe(&mut s, "rb").kinds(), "tn");
    let r = bind_execute(&mut s, "rb");
    assert_eq!(r.kinds(), "2C", "{:?}", r.error());
    assert_eq!(r.status, b'I');
}

/// 明示トランザクションの中で `GRANT USAGE` より前の時点を読む状態を作り、`names_and_sqls` を Parse する。
///
/// Parse は最新の USAGE で判定し、Describe は `BEGIN` 時点と最新の両方で判定する。`BEGIN` の後に確定した `GRANT USAGE` の
/// 後の Parse は通るが、Describe はできない（USAGE の無い主体の文は Parse で拒否されるため、この形で作る）。
fn parse_without_usage_at_begin(
    s: &mut TcpStream,
    core: &EngineCore,
    owner: &mut SessionState,
    names_and_sqls: &[(&str, &str)],
) {
    simple(s, "BEGIN");
    run(core, owner, "GRANT USAGE ON SCHEMA s TO alice");
    for (name, sql) in names_and_sqls {
        parse(s, name, sql);
    }
}

/// Parse が SCHEMA の USAGE の不足で拒否され、文が登録されないことを確かめる。
fn assert_parse_denied(s: &mut TcpStream, name: &str, sql: &str) {
    send_length_prefixed_message(s, b'P', &parse_body(name, sql, 0));
    let r = sync(s);
    assert_eq!(r.kinds(), "E", "{sql}");
    let e = r.error().expect("error body");
    assert!(e.contains("C42501"), "{sql}: {e}");
    let e = describe(s, name).error().expect("unknown statement");
    assert!(e.contains("no such prepared statement"), "{sql}: {e}");
}

/// SCHEMA の USAGE が無い主体には、表の権限があっても公告 OID（列型）を返さない（SQL-40・RLS-12）。USAGE の無い時点の
/// Parse は拒否され、Describe できない時点に Parse した文は、失敗した Tx の Describe が `25P02` になる。
#[test]
fn describe_statement_in_failed_txn_hides_param_types_without_schema_usage() {
    const SQLS: &[&str] = &[
        "INSERT INTO s.t (id, name) VALUES ($1, $2)",
        "UPDATE s.t SET name = $1 WHERE id = $2",
        "DELETE FROM s.t WHERE id = $1",
    ];
    let (mut s, core, _g) = serve();
    let mut owner = owner_session();
    for sql in [
        "CREATE SCHEMA s",
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, name TEXT)",
        "GRANT INSERT, UPDATE, DELETE, SELECT ON s.t TO alice",
    ] {
        run(&core, &mut owner, sql);
    }
    for sql in SQLS {
        assert_parse_denied(&mut s, "denied", sql);
    }
    // 正常な Tx の Describe は `42501` で Tx を失敗させるので、文ごとに Tx を分ける。
    for (i, sql) in SQLS.iter().enumerate() {
        let name = format!("u{i}");
        parse_without_usage_at_begin(&mut s, &core, &mut owner, &[(name.as_str(), sql)]);
        for code in ["C42501", "C25P02"] {
            let r = describe(&mut s, &name);
            assert_eq!(r.kinds(), "E", "{sql}");
            assert_eq!(r.status, b'E', "{sql}");
            let e = r.error().expect("error body");
            assert!(e.contains(code), "{sql}: {e}");
        }
        simple(&mut s, "ROLLBACK");
        run(&core, &mut owner, "REVOKE USAGE ON SCHEMA s FROM alice");
    }

    // USAGE を持つ状態で Parse した文は、失敗した Tx でも公告 OID と `NoData` を返す。
    run(&core, &mut owner, "GRANT USAGE ON SCHEMA s TO alice");
    let params = parse_all(&mut s, "g", SQLS);
    fail_txn(&mut s);
    for (i, sql) in SQLS.iter().enumerate() {
        let r = describe(&mut s, &format!("g{i}"));
        assert_eq!(r.kinds(), "tn", "{sql}: {:?}", r.error());
        assert_eq!(r.body_of(b't'), Some(params[i].as_slice()), "{sql}");
    }
}

/// Parse の後に `SET ROLE` で Describe できないロールへ切り替えた場合も、公告 OID を返さない。
#[test]
fn describe_statement_in_failed_txn_hides_param_types_after_set_role() {
    const SQL: &str = "INSERT INTO s.t (id, name) VALUES ($1, $2)";
    let (mut s, core, _g) = serve();
    let mut op = SessionState::default();
    op.allow_ddl();
    run(&core, &mut op, "CREATE ROLE bob");
    let mut owner = owner_session();
    for sql in [
        "GRANT bob TO alice",
        "CREATE SCHEMA s",
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, name TEXT)",
        "GRANT USAGE ON SCHEMA s TO alice",
        "GRANT INSERT ON s.t TO alice",
        "GRANT INSERT ON s.t TO bob",
    ] {
        run(&core, &mut owner, sql);
    }
    parse(&mut s, "ins", SQL);
    assert_eq!(describe(&mut s, "ins").kinds(), "tn");
    simple(&mut s, "SET ROLE bob");
    let e = describe(&mut s, "ins").error().expect("denied");
    assert!(e.contains("C42501"), "{e}");
    fail_txn_without_read(&mut s);
    let r = describe(&mut s, "ins");
    assert_eq!(r.kinds(), "E");
    assert_eq!(r.status, b'E');
    let e = r.error().expect("error body");
    assert!(e.contains("C25P02"), "{e}");
}

/// 表を読まないエラーで明示トランザクションを失敗させる。
fn fail_txn_without_read(s: &mut TcpStream) {
    simple(s, "BEGIN");
    send_simple_query(s, "SELECT nope FROM missing_tbl");
    assert_eq!(drain(s).status, b'E');
}

/// `ROLLBACK TO` で回復できる失敗状態（`SAVEPOINT` あり）でも、Describe と空文の Bind は同じ応答になる。
#[test]
fn recoverable_failed_txn_describes_and_binds_like_failed_txn() {
    let (mut s, _core, _g) = serve();
    let params = prepare_world(&mut s);
    parse(&mut s, "empty", "");
    simple(&mut s, "BEGIN");
    simple(&mut s, "SAVEPOINT sp");
    send_simple_query(&mut s, "SELECT nope FROM secret_tbl");
    assert_eq!(drain(&mut s).status, b'E');

    assert_rows_rejected(&mut s);
    assert_no_rows_described(&mut s, &params);
    let r = bind(&mut s, "empty");
    assert_eq!(r.kinds(), "E");
    assert_eq!(r.status, b'E');
    let e = r.error().expect("error body");
    assert!(e.contains("C25P02"), "{e}");

    simple(&mut s, "ROLLBACK TO SAVEPOINT sp");
    assert_eq!(bind_execute(&mut s, "empty").kinds(), "2I");
    simple(&mut s, "ROLLBACK");
}

/// Parse の時点で Describe できない主体（`BEGIN` 時点に SCHEMA の USAGE が無い）には、`$n` が無くても Parse 時に
/// セッション TimeZone を読んだ文の Describe を `25P02` にする（`$n` を持つ文と同じ扱い）。ゾーンを明示した文は
/// `NoData` のまま。
#[test]
fn describe_statement_in_failed_txn_treats_time_zone_dependent_statement_as_parameterized() {
    const LOCAL: &str = "INSERT INTO s.t (id, at) VALUES (1, TIMESTAMPTZ '2020-01-01 00:00:00')";
    const ZONED: &str = "INSERT INTO s.t (id, at) VALUES (1, TIMESTAMPTZ '2020-01-01 00:00:00+09')";
    let (mut s, core, _g) = serve();
    let mut owner = owner_session();
    for sql in [
        "CREATE SCHEMA s",
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, at TIMESTAMPTZ)",
        "GRANT INSERT ON s.t TO alice",
    ] {
        run(&core, &mut owner, sql);
    }
    assert_parse_denied(&mut s, "denied", LOCAL);
    parse_without_usage_at_begin(
        &mut s,
        &core,
        &mut owner,
        &[("local", LOCAL), ("zoned", ZONED)],
    );
    send_simple_query(&mut s, "SELECT nope FROM secret_tbl");
    assert_eq!(drain(&mut s).status, b'E');
    let r = describe(&mut s, "local");
    assert_eq!(r.kinds(), "E");
    assert_eq!(r.status, b'E');
    let e = r.error().expect("error body");
    assert!(e.contains("C25P02"), "{e}");
    assert_eq!(describe(&mut s, "zoned").kinds(), "tn");
    simple(&mut s, "ROLLBACK");

    parse(&mut s, "allowed", LOCAL);
    fail_txn(&mut s);
    let r = describe(&mut s, "allowed");
    assert_eq!(r.kinds(), "tn", "{:?}", r.error());
    assert_eq!(r.status, b'E');
    assert_eq!(r.body_of(b't'), Some([0u8, 0].as_slice()));
    simple(&mut s, "ROLLBACK");
}

/// `42703` が返る段。どの段でも Parse は成功する。
#[derive(Clone, Copy)]
enum UndefinedColumnStage {
    /// Bind が失敗する。
    Bind,
    /// Bind は成功し（Describe(Portal) は `NoData`）、Execute が失敗する。
    Execute,
}

#[test]
fn undefined_column_is_reported_at_bind_or_execute() {
    use UndefinedColumnStage::{Bind, Execute};
    const CASES: &[(&str, &[&str], UndefinedColumnStage)] = &[
        // SELECT の結果列・WHERE の列。
        ("SELECT nope FROM secret_tbl", &[], Bind),
        ("SELECT id FROM secret_tbl WHERE nope = 1", &[], Bind),
        ("SELECT id FROM secret_tbl WHERE nope = $1", &["1"], Bind),
        ("SELECT id FROM secret_tbl WHERE nope > $1", &["1"], Bind),
        // RETURNING の列。
        (
            "INSERT INTO secret_tbl (id, secret_col) VALUES (8, 'x') RETURNING nope",
            &[],
            Bind,
        ),
        (
            "UPDATE secret_tbl SET secret_col = 'y' WHERE id = 1 RETURNING nope",
            &[],
            Bind,
        ),
        (
            "DELETE FROM secret_tbl WHERE id = 1 RETURNING nope",
            &[],
            Bind,
        ),
        // INSERT の列指定・UPDATE の SET 句。
        ("INSERT INTO secret_tbl (nope) VALUES (1)", &[], Execute),
        (
            "INSERT INTO secret_tbl (id, nope) VALUES (7, 1)",
            &[],
            Execute,
        ),
        (
            "INSERT INTO secret_tbl (id, nope) VALUES ($1, 1)",
            &["7"],
            Execute,
        ),
        ("UPDATE secret_tbl SET nope = 1", &[], Execute),
        ("UPDATE secret_tbl SET nope = $1", &["1"], Execute),
        // RETURNING の無い UPDATE・DELETE の WHERE の列。
        (
            "UPDATE secret_tbl SET secret_col = 'y' WHERE nope = 1",
            &[],
            Execute,
        ),
        (
            "UPDATE secret_tbl SET secret_col = 'y' WHERE nope = $1",
            &["1"],
            Execute,
        ),
        ("DELETE FROM secret_tbl WHERE nope = 1", &[], Execute),
        ("DELETE FROM secret_tbl WHERE nope = $1", &["1"], Execute),
    ];
    let (mut s, _core, _g) = serve();
    for (i, (sql, values, stage)) in CASES.iter().enumerate() {
        let (statement, portal) = (format!("c{i}"), format!("p{i}"));
        parse(&mut s, &statement, sql);
        send_length_prefixed_message(&mut s, b'B', &bind_with_params(&portal, &statement, values));
        let mut target = vec![b'P'];
        target.extend_from_slice(portal.as_bytes());
        target.push(0);
        send_length_prefixed_message(&mut s, b'D', &target);
        send_length_prefixed_message(&mut s, b'E', &execute_body(&portal, 0));
        let r = sync(&mut s);
        let expected = match stage {
            Bind => "E",
            Execute => "2nE",
        };
        assert_eq!(r.kinds(), expected, "{sql}: {:?}", r.error());
        assert_eq!(r.status, b'I', "{sql}");
        let e = r.error().expect("error body");
        assert!(e.contains("C42703"), "{sql}: {e}");
    }

    // どの形も行を書く前に失敗する（初期の 1 行のまま）。
    send_simple_query(&mut s, "SELECT id, secret_col FROM secret_tbl");
    let r = drain(&mut s);
    assert_eq!(r.kinds(), "TDC", "{:?}", r.error());
    assert_eq!(
        r.body_of(b'D'),
        Some(b"\0\x02\0\0\0\x011\0\0\0\x01a".as_slice())
    );
}
