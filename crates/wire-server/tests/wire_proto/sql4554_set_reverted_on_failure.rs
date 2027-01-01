//! 同じ区間（簡易クエリの 1 通・拡張クエリの Sync まで）の後の文が失敗したら、区間内の `SET`／`RESET` が
//! 区間の開始前へ戻り、自動コミット済みの DDL・一時表は残る契約の固定（SQL-71・TASK-356・WIRE-11・
//! WIRE-16 のポインタ、Issue #4554）。区間の途中で `COMMIT`／`ROLLBACK` した後の
//! `SET` も後の失敗で戻る。Sync の前に割り込んだ簡易クエリの失敗も同じ。`BEGIN` の形は現状の固定。

use crate::common;
use crate::temp_db;

use std::collections::BTreeMap;
use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::storage::{Storage, Visibility};

use common::*;

const TENANT: &str = "tenant-a";
/// 管理ロール `adm` の ID（作成順で 1。表の所有者。`alice` は 2、切替先 `other_r` は 3）。
const OWNER: u64 = 1;
/// DDL 権限のある接続でも必ず失敗する読み取り。
const MISSING_READ: &str = "SELECT id FROM no_such_table LIMIT 1";
/// 拡張クエリ・簡易クエリのどちらでも実行時に失敗する読み取り（DDL 権限の無い `alice` に権限が無い）。
const FAILING_READ: &str = "SELECT id FROM public.secret LIMIT 1";

struct Server {
    s: TcpStream,
    addr: std::net::SocketAddr,
    core: Arc<EngineCore>,
    _guard: temp_db::CleanupGuard,
}

fn ctx_of(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn admin(core: &EngineCore, tenant: &str, sql: &str) {
    let mut s = SessionState::default();
    // ロール `OWNER` は `TENANT` にだけあるので、他のテナントは束縛しない。
    if tenant == TENANT {
        s.bind_role_ids(OWNER, OWNER);
    }
    s.grant_bootstrap_all_privileges();
    s.allow_ddl();
    if let Err(e) = core.execute_sql_in_session(&ctx_of(tenant), &mut s, sql) {
        panic!("{sql}: {e}");
    }
}

fn serve() -> Server {
    serve_with(false)
}

/// `ddl` が真なら `alice` に DDL 権限を付ける（オブジェクト権限の拒否は観測できなくなる）。
fn serve_with(ddl: bool) -> Server {
    let path = temp_db::unique_db_path("sql4554-set-reverted");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    let mut op = SessionState::default();
    op.allow_ddl();
    for sql in [
        "CREATE ROLE adm",
        "CREATE ROLE alice LOGIN NOINHERIT",
        "CREATE ROLE other_r",
    ] {
        core.execute_sql_in_session(&ctx_of(TENANT), &mut op, sql)
            .expect(sql);
    }
    for sql in [
        "GRANT other_r TO alice",
        "CREATE TABLE t (id BIGINT PRIMARY KEY)",
        "CREATE TABLE secret (id BIGINT PRIMARY KEY)",
        "CREATE TABLE own (id BIGINT PRIMARY KEY)",
        "CREATE TABLE p (id BIGINT PRIMARY KEY)",
        "CREATE TABLE c (id BIGINT PRIMARY KEY, pid BIGINT, \
         CONSTRAINT c_fk FOREIGN KEY (pid) REFERENCES p DEFERRABLE INITIALLY DEFERRED)",
        "CREATE TABLE docs (id BIGINT PRIMARY KEY, embedding VECTOR(3))",
        "CREATE TABLE other_only (id BIGINT PRIMARY KEY)",
        "INSERT INTO t (id) VALUES (1)",
        "INSERT INTO own (id) VALUES (1)",
        "INSERT INTO docs (id, embedding) VALUES (1, '[1.0,0.0,0.0]')",
        "INSERT INTO docs (id, embedding) VALUES (2, '[0.0,1.0,0.0]')",
        "INSERT INTO docs (id, embedding) VALUES (3, '[0.0,0.0,1.0]')",
        "GRANT SELECT ON t TO other_r",
        "GRANT SELECT ON other_only TO other_r",
        "GRANT SELECT ON own TO alice",
        "GRANT INSERT ON own TO alice",
        "GRANT SELECT ON docs TO alice",
        "GRANT INSERT ON c TO alice",
    ] {
        admin(&core, TENANT, sql);
    }
    admin(&core, "tenant-b", "INSERT INTO own (id) VALUES (2)");
    let users = write_user_store_file(&[("alice", TENANT, "pw-alice")]);
    let addr = if ddl {
        spawn_server_with_engine_ddl_users(&users, Arc::clone(&core), &["alice"])
    } else {
        spawn_server_with_engine(&users, Arc::clone(&core))
    };
    Server {
        s: authenticate_to_ready_for_query(addr, "alice", "pw-alice"),
        addr,
        core,
        _guard: guard,
    }
}

fn fields(body: &[u8]) -> BTreeMap<u8, String> {
    body.split(|b| *b == 0)
        .filter_map(|f| f.split_first())
        .map(|(tag, v)| (*tag, String::from_utf8_lossy(v).into_owned()))
        .collect()
}

/// `ReadyForQuery` まで読み、`C:タグ`・`D:先頭セル`・`E:SQLSTATE`・`S:名前=値`・`Z:状態` の列にする。
fn cycle(s: &mut TcpStream) -> Vec<String> {
    let mut out = Vec::new();
    loop {
        let (kind, body) = read_message(s);
        match kind {
            b'E' => out.push(format!("E:{}", fields(&body)[&b'C'])),
            b'C' => out.push(format!(
                "C:{}",
                String::from_utf8_lossy(&body).trim_end_matches('\0')
            )),
            b'D' => out.push(format!(
                "D:{}",
                String::from_utf8_lossy(body.get(6..).unwrap_or_default())
            )),
            b'S' => {
                let mut parts = body.split(|b| *b == 0).map(String::from_utf8_lossy);
                let name = parts.next().unwrap_or_default();
                out.push(format!("S:{name}={}", parts.next().unwrap_or_default()));
            }
            b'Z' => {
                out.push(format!("Z:{}", body[0] as char));
                return out;
            }
            b'1' | b'2' | b'T' | b'n' | b'N' | b'I' => {}
            other => panic!("unexpected message {}", other as char),
        }
    }
}

fn simple(s: &mut TcpStream, sql: &str) -> Vec<String> {
    send_simple_query(s, sql);
    cycle(s)
}

fn parse_bind_execute(s: &mut TcpStream, sql: &str) {
    send_length_prefixed_message(s, b'P', &parse_body("", sql, 0));
    send_length_prefixed_message(s, b'B', &[0u8; 8]);
    send_length_prefixed_message(s, b'E', &execute_body("", 0));
}

fn sync(s: &mut TcpStream) -> Vec<String> {
    send_length_prefixed_message(s, b'S', b"");
    cycle(s)
}

fn extended(s: &mut TcpStream, sqls: &[&str]) -> Vec<String> {
    for sql in sqls {
        parse_bind_execute(s, sql);
    }
    sync(s)
}

/// 同じ文の列を、簡易クエリ 1 通または Sync 1 区間として実行する。
fn run(s: &mut TcpStream, is_extended: bool, sqls: &[&str]) -> Vec<String> {
    if is_extended {
        extended(s, sqls)
    } else {
        simple(s, &sqls.join("; "))
    }
}

fn errored(got: &[String], code: &str) {
    assert!(got.contains(&format!("E:{code}")), "{code}: {got:?}");
}

fn succeeded(got: &[String]) {
    assert!(got.iter().all(|m| !m.starts_with("E:")), "{got:?}");
}

fn data(got: Vec<String>) -> Vec<String> {
    got.into_iter().filter(|m| m.starts_with("D:")).collect()
}

fn show(s: &mut TcpStream, name: &str) -> Vec<String> {
    data(simple(s, &format!("SHOW {name}")))
}

/// `SHOW` で観測できる設定（名前・変更する文・`RESET` 系の文）。
const SHOWN: [(&str, &str, &str); 7] = [
    (
        "statement_timeout",
        "SET statement_timeout = 1111",
        "RESET statement_timeout",
    ),
    (
        "TimeZone",
        "SET TIME ZONE 'Asia/Tokyo'",
        "SET TIME ZONE DEFAULT",
    ),
    (
        "search_path",
        "SET search_path TO pg_temp",
        "RESET search_path",
    ),
    (
        "row_security",
        "SET row_security = off",
        "RESET row_security",
    ),
    (
        "hnsw.ef_search",
        "SET hnsw.ef_search = 77",
        "RESET hnsw.ef_search",
    ),
    (
        "hnsw.iterative_scan",
        "SET hnsw.iterative_scan = 'relaxed_order'",
        "RESET hnsw.iterative_scan",
    ),
    (
        "hnsw.max_scan_tuples",
        "SET hnsw.max_scan_tuples = 123",
        "RESET hnsw.max_scan_tuples",
    ),
];

#[test]
fn set_and_reset_are_reverted_on_failure_and_kept_on_success() {
    let mut sv = serve();
    let s = &mut sv.s;
    for is_extended in [false, true] {
        for (name, set, reset) in SHOWN {
            let label = format!("extended={is_extended} {name}");
            let initial = show(s, name);
            errored(&run(s, is_extended, &[set, FAILING_READ]), "42501");
            assert_eq!(show(s, name), initial, "{label}: SET");
            succeeded(&run(s, is_extended, &[set]));
            let changed = show(s, name);
            assert_ne!(changed, initial, "{label}");
            errored(&run(s, is_extended, &[reset, FAILING_READ]), "42501");
            assert_eq!(show(s, name), changed, "{label}: RESET");
            succeeded(&run(s, is_extended, &[reset]));
            assert_eq!(show(s, name), initial, "{label}: cleanup");
        }
    }
}

#[test]
fn settings_and_rows_are_reverted_when_the_section_has_a_transaction() {
    let mut sv = serve();
    let s = &mut sv.s;
    for (is_extended, id) in [(false, 10), (true, 11)] {
        let (timeout, ef) = (show(s, "statement_timeout"), show(s, "hnsw.ef_search"));
        let insert = format!("INSERT INTO own (id) VALUES ({id})");
        let got = run(
            s,
            is_extended,
            &[
                "SET statement_timeout = 1111",
                &insert,
                "SET hnsw.ef_search = 77",
                FAILING_READ,
            ],
        );
        errored(&got, "42501");
        assert_eq!(show(s, "statement_timeout"), timeout, "{is_extended}");
        assert_eq!(show(s, "hnsw.ef_search"), ef, "{is_extended}");
        assert_eq!(
            data(simple(s, "SELECT id FROM own ORDER BY id LIMIT 10")),
            ["D:1"],
            "{is_extended}"
        );
    }
}

#[test]
fn parse_bind_and_commit_failures_revert_settings() {
    let mut sv = serve();
    let s = &mut sv.s;
    let initial = show(s, "statement_timeout");

    errored(
        &extended(s, &["SET statement_timeout = 1111", "SELEC 1"]),
        "42601",
    );
    assert_eq!(show(s, "statement_timeout"), initial, "parse");

    parse_bind_execute(s, "SET statement_timeout = 1111");
    let param = "SELECT id FROM own WHERE id = $1 LIMIT 1";
    send_length_prefixed_message(s, b'P', &parse_body("", param, 0));
    send_length_prefixed_message(s, b'B', &[0u8; 8]);
    errored(&sync(s), "08P01");
    assert_eq!(show(s, "statement_timeout"), initial, "bind");

    let got = extended(
        s,
        &[
            "SET statement_timeout = 1111",
            "INSERT INTO c (id, pid) VALUES (1, 99)",
        ],
    );
    assert_eq!(got, ["C:SET", "C:INSERT 0 1", "E:23503", "Z:I"]);
    assert_eq!(show(s, "statement_timeout"), initial, "deferred commit");
}

/// 閾値を持つ `precision` では低確信の問い合わせの行数が減ることで `search_mode` を観測する。
fn knn_rows(s: &mut TcpStream) -> usize {
    data(simple(
        s,
        "SELECT id FROM docs ORDER BY embedding <=> '[1.0,0.0,0.0]' LIMIT 3",
    ))
    .len()
}

/// 既定のアクセスモードが `READ ONLY` なら、明示 Tx の書き込みは `25006`。
fn default_is_read_only(s: &mut TcpStream) -> bool {
    succeeded(&simple(s, "BEGIN"));
    let got = simple(s, "INSERT INTO own (id) VALUES (500)");
    succeeded(&simple(s, "ROLLBACK"));
    got.contains(&"E:25006".to_string())
}

#[test]
fn search_mode_and_session_characteristics_are_reverted() {
    let mut sv = serve();
    let s = &mut sv.s;
    for is_extended in [false, true] {
        assert_eq!(knn_rows(s), 3);
        let got = run(
            s,
            is_extended,
            &[
                "SET search_mode = 'precision'",
                "SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY",
                FAILING_READ,
            ],
        );
        errored(&got, "42501");
        assert_eq!(knn_rows(s), 3, "extended={is_extended}");
        assert!(!default_is_read_only(s), "extended={is_extended}");
    }
}

fn can_read_t(s: &mut TcpStream) -> bool {
    !simple(s, "SELECT id FROM t LIMIT 1").contains(&"E:42501".to_string())
}

#[test]
fn set_role_and_reset_role_are_reverted() {
    let mut sv = serve();
    let s = &mut sv.s;
    for is_extended in [false, true] {
        errored(
            &run(s, is_extended, &["SET ROLE other_r", FAILING_READ]),
            "42501",
        );
        assert!(!can_read_t(s), "extended={is_extended}: SET ROLE");

        succeeded(&run(s, is_extended, &["SET ROLE other_r"]));
        errored(&run(s, is_extended, &["RESET ROLE", FAILING_READ]), "42501");
        assert!(can_read_t(s), "extended={is_extended}: RESET ROLE");
        succeeded(&run(s, is_extended, &["RESET ROLE"]));

        // 弱いロールから始めた区間は、失敗後も弱いまま。
        assert!(!can_read_t(s), "extended={is_extended}");
    }
}

/// 区間の途中で別接続が元のロールの権限を取り消した場合、戻した後に読めるようにはならない。
#[test]
fn restored_role_uses_the_current_privileges() {
    let mut sv = serve();
    succeeded(&simple(&mut sv.s, "SET ROLE other_r"));
    parse_bind_execute(&mut sv.s, "RESET ROLE");
    send_length_prefixed_message(&mut sv.s, b'H', b"");
    for expected in *b"12C" {
        assert_eq!(read_message(&mut sv.s).0, expected);
    }
    admin(&sv.core, TENANT, "REVOKE SELECT ON t FROM other_r");
    errored(&extended(&mut sv.s, &[FAILING_READ]), "42501");
    assert!(!can_read_t(&mut sv.s));
    // ロール自体は区間の開始時点（`other_r`）へ戻っている。
    succeeded(&simple(&mut sv.s, "SELECT id FROM other_only LIMIT 1"));
}

#[test]
fn reverted_row_security_and_search_path_keep_the_tenant_boundary() {
    let mut sv = serve();
    let s = &mut sv.s;
    for is_extended in [false, true] {
        let got = run(
            s,
            is_extended,
            &[
                "SET row_security = off",
                "SET search_path TO pg_temp",
                FAILING_READ,
            ],
        );
        errored(&got, "42501");
        assert_eq!(show(s, "row_security"), ["D:on"]);
        assert_eq!(
            data(simple(s, "SELECT id FROM own ORDER BY id LIMIT 10")),
            ["D:1"]
        );
    }
}

/// 区間内で変えた `search_path` の下で解析した名前付きの文は、戻した後は現在の path の関係を読む。
#[test]
fn statement_parsed_under_a_reverted_search_path_reads_the_current_relation() {
    let mut sv = serve_with(true);
    for sql in [
        "CREATE SCHEMA s1",
        "CREATE TABLE s1.own (id BIGINT PRIMARY KEY)",
        "INSERT INTO s1.own (id) VALUES (900)",
    ] {
        admin(&sv.core, TENANT, sql);
    }
    let s = &mut sv.s;

    parse_bind_execute(s, "SET search_path TO s1, public");
    send_length_prefixed_message(s, b'P', &parse_body("q", "SELECT id FROM own LIMIT 10", 0));
    parse_bind_execute(s, MISSING_READ);
    errored(&sync(s), "42P01");

    let mut bind = b"\0q\0".to_vec();
    bind.extend_from_slice(&[0; 6]);
    send_length_prefixed_message(s, b'B', &bind);
    send_length_prefixed_message(s, b'E', &execute_body("", 0));
    assert_eq!(sync(s), ["D:1", "C:SELECT 1", "Z:I"]);
    assert_eq!(data(simple(s, "SELECT id FROM own LIMIT 10")), ["D:1"]);
}

#[test]
fn only_settings_are_reverted_after_autocommitted_statements() {
    let mut sv = serve_with(true);
    let s = &mut sv.s;
    let cases = [
        (
            "CREATE TEMP TABLE tmp (id BIGINT)",
            "SELECT id FROM tmp LIMIT 1",
        ),
        (
            "CREATE TABLE kept (id BIGINT PRIMARY KEY)",
            "INSERT INTO kept (id) VALUES (1)",
        ),
        (
            "CREATE FUNCTION double_it(v) AS v * 2.0",
            "DROP FUNCTION double_it",
        ),
    ];
    for (create, probe) in cases {
        let initial = show(s, "statement_timeout");
        let got = extended(s, &["SET statement_timeout = 1111", create, MISSING_READ]);
        errored(&got, "42P01");
        assert_eq!(show(s, "statement_timeout"), initial, "{create}");
        succeeded(&simple(s, probe));
    }
}

/// 取り消せない効果があって拒否された `ROLLBACK` も失敗した区間で、設定は区間の開始前へ戻る。
#[test]
fn rejected_rollback_fails_the_section_and_reverts_settings() {
    let mut sv = serve_with(true);
    let s = &mut sv.s;
    let initial = show(s, "statement_timeout");
    let got = extended(
        s,
        &[
            "SET statement_timeout = 1111",
            "CREATE TABLE kept (id BIGINT PRIMARY KEY)",
            "ROLLBACK",
        ],
    );
    assert_eq!(got, ["C:SET", "C:CREATE TABLE", "E:25P01", "Z:I"]);
    assert_eq!(show(s, "statement_timeout"), initial);
    succeeded(&simple(s, "INSERT INTO kept (id) VALUES (1)"));
}

/// 先頭の `DISCARD ALL` は自動コミット済みのため、後の失敗で前のロール・設定へは戻らない。
#[test]
fn failure_after_discard_all_does_not_restore_the_previous_role() {
    let mut sv = serve();
    let s = &mut sv.s;
    let initial = show(s, "statement_timeout");
    succeeded(&simple(s, "SET ROLE other_r"));
    succeeded(&simple(s, "SET statement_timeout = 1111"));
    let got = extended(s, &["DISCARD ALL", "SELECT id FROM t LIMIT 1"]);
    assert_eq!(got, ["C:DISCARD ALL", "E:42501", "Z:I"]);
    assert!(!can_read_t(s));
    assert_eq!(show(s, "statement_timeout"), initial);
}

#[test]
fn time_zone_is_reported_only_when_the_section_succeeds() {
    let mut sv = serve();
    let s = &mut sv.s;
    for is_extended in [false, true] {
        let got = run(
            s,
            is_extended,
            &["SET TIME ZONE 'Asia/Tokyo'", FAILING_READ],
        );
        assert!(got.iter().all(|m| !m.starts_with("S:")), "{got:?}");
        let got = run(s, is_extended, &["SET TIME ZONE 'Asia/Tokyo'"]);
        assert_eq!(got, ["C:SET", "S:TimeZone=Asia/Tokyo", "Z:I"]);
        succeeded(&run(s, is_extended, &["SET TIME ZONE DEFAULT"]));
    }
}

#[test]
fn revert_does_not_cross_section_boundaries() {
    let mut sv = serve();
    let s = &mut sv.s;
    for is_extended in [false, true] {
        succeeded(&run(s, is_extended, &["SET statement_timeout = 1111"]));
        let kept = show(s, "statement_timeout");
        errored(&run(s, is_extended, &[FAILING_READ]), "42501");
        assert_eq!(show(s, "statement_timeout"), kept);
        succeeded(&run(s, is_extended, &["SET statement_timeout = 2222"]));
        assert_ne!(show(s, "statement_timeout"), kept);
        succeeded(&run(s, is_extended, &["RESET statement_timeout"]));
    }
}

/// 区間の途中の Tx 制御文をまたぐ形。`COMMIT`／`ROLLBACK` の後の区間は、その直後の設定へ戻る。
/// `BEGIN` の形と割り込んだ簡易クエリは現状の固定（PostgreSQL 17 との差は設計記録）。
// intentional: docs/design/wire-extended-query-bind-execute-sync.md
#[test]
fn sections_containing_transaction_control_revert_to_their_targets() {
    let mut sv = serve();
    let s = &mut sv.s;
    let (a, b) = ("SET statement_timeout = 1111", "SET hnsw.ef_search = 77");
    let initial = (show(s, "statement_timeout"), show(s, "hnsw.ef_search"));
    let values = |s: &mut TcpStream| (show(s, "statement_timeout"), show(s, "hnsw.ef_search"));
    succeeded(&simple(s, a));
    succeeded(&simple(s, b));
    let changed = values(s);
    let reset = |s: &mut TcpStream| {
        succeeded(&simple(s, "RESET statement_timeout"));
        succeeded(&simple(s, "RESET hnsw.ef_search"));
    };
    reset(s);

    // `COMMIT` より前の `SET` は確定し、後の `SET` だけが戻る。
    errored(&extended(s, &[a, "COMMIT", b, FAILING_READ]), "42501");
    assert_eq!(values(s), (changed.0.clone(), initial.1.clone()), "commit");
    reset(s);

    errored(&extended(s, &[a, "ROLLBACK", b, FAILING_READ]), "42501");
    assert_eq!(values(s), initial, "rollback");

    // 前の Sync から続く明示 Tx を終えた区間も同じ。
    succeeded(&extended(s, &["BEGIN"]));
    errored(&extended(s, &["COMMIT", b, FAILING_READ]), "42501");
    assert_eq!(values(s), initial, "carried");

    // 権限・可視範囲に関わる設定も同じく戻る。
    for control in ["COMMIT", "ROLLBACK"] {
        let got = extended(
            s,
            &[
                control,
                "SET row_security = off",
                "SET ROLE other_r",
                FAILING_READ,
            ],
        );
        errored(&got, "42501");
        assert_eq!(show(s, "row_security"), ["D:on"], "{control}");
        assert!(!can_read_t(s), "{control}");
    }

    // 区間内の `BEGIN` は明示 Tx へ昇格し、`ROLLBACK` は `BEGIN` の時点へ戻す。
    errored(&extended(s, &[a, "BEGIN", FAILING_READ]), "42501");
    succeeded(&simple(s, "ROLLBACK"));
    assert_eq!(values(s), (changed.0.clone(), initial.1.clone()), "begin");
    reset(s);

    // Sync の前に割り込んだ簡易クエリの失敗。
    parse_bind_execute(s, a);
    send_length_prefixed_message(s, b'H', b"");
    for expected in *b"12C" {
        assert_eq!(read_message(s).0, expected);
    }
    errored(&simple(s, FAILING_READ), "42501");
    succeeded(&sync(s));
    assert_eq!(values(s), initial, "interrupted");
}

/// 明示 Tx の無い区間の `ROLLBACK` は、区間 Tx が始まった後なら Tx 開始時点まで戻す（現状の固定）。
#[test]
fn rollback_of_a_started_section_keeps_its_current_target() {
    let mut sv = serve();
    let s = &mut sv.s;
    let initial = show(s, "statement_timeout");
    let got = extended(
        s,
        &[
            "SET statement_timeout = 1111",
            "INSERT INTO own (id) VALUES (20)",
            "ROLLBACK",
        ],
    );
    succeeded(&got);
    let after = show(s, "statement_timeout");
    assert_ne!(after, initial);
}

/// `SKIP LOCKED` で writer を取れなかった文は区間 Tx を始めず、行ロックの文は取り消せない効果ありと
/// 扱うため、続く `ROLLBACK` は `25P01` になる。失敗した区間として `SET` は区間の開始前へ戻る。
#[test]
fn skip_locked_without_writer_then_failure_reverts_settings() {
    let mut sv = serve();
    admin(&sv.core, TENANT, "GRANT UPDATE ON own TO alice");
    let mut holder = authenticate_to_ready_for_query(sv.addr, "alice", "pw-alice");
    succeeded(&simple(&mut holder, "BEGIN"));
    succeeded(&simple(&mut holder, "INSERT INTO own (id) VALUES (30)"));
    let s = &mut sv.s;
    let (a, b) = ("SET statement_timeout = 1111", "SET hnsw.ef_search = 77");
    let lock = "SELECT id FROM own ORDER BY id LIMIT 10 FOR UPDATE SKIP LOCKED";
    let initial = (show(s, "statement_timeout"), show(s, "hnsw.ef_search"));
    let values = |s: &mut TcpStream| (show(s, "statement_timeout"), show(s, "hnsw.ef_search"));

    // `SELECT 0` は writer を取れなかった印。
    let got = extended(s, &[a, lock, b, "ROLLBACK"]);
    assert_eq!(got, ["C:SET", "C:SELECT 0", "C:SET", "E:25P01", "Z:I"]);
    assert_eq!(values(s), initial, "rejected rollback");

    let got = extended(s, &[a, lock, FAILING_READ]);
    assert_eq!(got, ["C:SET", "C:SELECT 0", "E:42501", "Z:I"]);
    assert_eq!(values(s), initial, "failure");
}

#[test]
fn copy_failure_reverts_settings() {
    let mut sv = serve();
    let s = &mut sv.s;
    let initial = show(s, "statement_timeout");
    parse_bind_execute(s, "SET statement_timeout = 1111");
    parse_bind_execute(s, "COPY own FROM STDIN");
    assert_eq!(read_message(s).0, b'1');
    assert_eq!(read_message(s).0, b'2');
    assert_eq!(read_message(s).0, b'C');
    assert_eq!(read_message(s).0, b'1');
    assert_eq!(read_message(s).0, b'2');
    assert_eq!(read_message(s).0, b'G');
    send_length_prefixed_message(s, b'f', b"abort\0");
    errored(&sync(s), "22000");
    assert_eq!(show(s, "statement_timeout"), initial);
}

/// 区間 Tx が生きている間の簡易クエリは `0A000` で区間全体を巻き戻す。
// intentional: docs/design/wire-extended-query-bind-execute-sync.md
#[test]
fn simple_query_rejected_during_a_section_transaction_reverts_settings() {
    let mut sv = serve();
    let s = &mut sv.s;
    let initial = (show(s, "statement_timeout"), show(s, "hnsw.ef_search"));
    parse_bind_execute(s, "SET statement_timeout = 1111");
    parse_bind_execute(s, "INSERT INTO own (id) VALUES (40)");
    parse_bind_execute(s, "SET hnsw.ef_search = 77");
    send_length_prefixed_message(s, b'H', b"");
    for expected in *b"12C12C12C" {
        assert_eq!(read_message(s).0, expected);
    }
    errored(&simple(s, "SELECT id FROM own LIMIT 1"), "0A000");
    succeeded(&sync(s));
    assert_eq!(
        (show(s, "statement_timeout"), show(s, "hnsw.ef_search")),
        initial
    );
}

/// Sync せずに Execute し、応答を Flush で受け取る（直後の簡易クエリが区間へ割り込む）。
fn execute_without_sync(s: &mut TcpStream, sqls: &[&str]) {
    for sql in sqls {
        parse_bind_execute(s, sql);
    }
    send_length_prefixed_message(s, b'H', b"");
    for _ in sqls {
        for expected in *b"12C" {
            assert_eq!(read_message(s).0, expected, "{sqls:?}");
        }
    }
}

/// 簡易クエリの `COPY FROM STDIN` を `CopyFail` で失敗させ、残りの応答を返す。
fn simple_copy_fail(s: &mut TcpStream, sql: &str) -> Vec<String> {
    send_simple_query(s, sql);
    loop {
        // 前の文の応答を読み飛ばして `CopyInResponse` を待つ。
        let (kind, _) = read_message(s);
        assert_ne!(kind, b'Z', "{sql}");
        if kind == b'G' {
            break;
        }
    }
    send_length_prefixed_message(s, b'f', b"abort\0");
    cycle(s)
}

fn timeout_and_ef(s: &mut TcpStream) -> (Vec<String>, Vec<String>) {
    (show(s, "statement_timeout"), show(s, "hnsw.ef_search"))
}

const SECTION_SETS: [&str; 2] = ["SET statement_timeout = 1111", "SET hnsw.ef_search = 77"];

/// [`SECTION_SETS`] が残ったときの表示。設定は既定へ戻して返す。
fn section_set_values(s: &mut TcpStream) -> (Vec<String>, Vec<String>) {
    let initial = timeout_and_ef(s);
    for set in SECTION_SETS {
        succeeded(&simple(s, set));
    }
    let changed = timeout_and_ef(s);
    assert!(changed.0 != initial.0 && changed.1 != initial.1);
    reset_section_sets(s);
    assert_eq!(timeout_and_ef(s), initial);
    changed
}

fn reset_section_sets(s: &mut TcpStream) {
    succeeded(&simple(s, "RESET statement_timeout"));
    succeeded(&simple(s, "RESET hnsw.ef_search"));
}

/// 割り込んだ簡易クエリのどの失敗経路でも、区間の `SET` は区間の開始前へ戻る。
// intentional: docs/design/wire-extended-query-bind-execute-sync.md
#[test]
fn interrupting_query_failure_reverts_section_settings_on_every_path() {
    let mut sv = serve();
    let s = &mut sv.s;
    let initial = timeout_and_ef(s);
    let read = "SELECT id FROM own LIMIT 1";
    let insert = "INSERT INTO own (id) VALUES (50)";
    let skip = "SELECT id FROM own ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED";
    let cases: [(String, &str); 9] = [
        // 単一文。
        ("SELEC 1".into(), "42601"),
        ("BEGIN ISOLATION LEVEL bogus".into(), "42601"),
        // 分割・位置検証の拒否。
        (format!("{read}; SELECT 'open"), "42601"),
        (format!("{read}; COMMIT; {read}"), "0A000"),
        // 逐次実行。
        (format!("{read}; {FAILING_READ}"), "42501"),
        (format!("{read}; ROLLBACK; {FAILING_READ}"), "42501"),
        (
            format!("SET statement_timeout = 2222; {FAILING_READ}"),
            "42501",
        ),
        // 暗黙トランザクション（開始の失敗を含む）。
        (format!("{insert}; {FAILING_READ}"), "42501"),
        (format!("{insert}; {skip}"), "0A000"),
    ];
    for (query, code) in cases {
        execute_without_sync(s, &SECTION_SETS);
        errored(&simple(s, &query), code);
        assert_eq!(sync(s), ["Z:I"], "{query}");
        assert_eq!(timeout_and_ef(s), initial, "{query}");
    }
    assert_eq!(
        data(simple(s, "SELECT id FROM own ORDER BY id LIMIT 10")),
        ["D:1"]
    );
}

#[test]
fn interrupting_copy_failure_reverts_section_settings() {
    let mut sv = serve();
    let s = &mut sv.s;
    let initial = timeout_and_ef(s);
    let read = "SELECT id FROM own LIMIT 1";
    for query in [
        "COPY own FROM STDIN".to_string(),
        format!("{read}; COPY own FROM STDIN"),
        format!("COPY own FROM STDIN; {read}"),
    ] {
        execute_without_sync(s, &SECTION_SETS);
        errored(&simple_copy_fail(s, &query), "22000");
        assert_eq!(sync(s), ["Z:I"], "{query}");
        assert_eq!(timeout_and_ef(s), initial, "{query}");
    }
}

/// 取り消せない効果があって拒否された `ROLLBACK` も失敗で、区間の設定は戻る。
// intentional: docs/design/wire-extended-query-bind-execute-sync.md
#[test]
fn rejected_interrupting_rollback_reverts_section_settings() {
    let mut sv = serve_with(true);
    let s = &mut sv.s;
    let initial = timeout_and_ef(s);
    for (i, query) in ["ROLLBACK", "SELECT id FROM own LIMIT 1; ROLLBACK"]
        .into_iter()
        .enumerate()
    {
        let table = format!("kept{i}");
        let create = format!("CREATE TABLE {table} (id BIGINT PRIMARY KEY)");
        execute_without_sync(s, &[SECTION_SETS[0], &create, SECTION_SETS[1]]);
        errored(&simple(s, query), "25P01");
        assert_eq!(sync(s), ["Z:I"], "{query}");
        assert_eq!(timeout_and_ef(s), initial, "{query}");
        succeeded(&simple(s, &format!("INSERT INTO {table} (id) VALUES (1)")));
    }
}

/// 簡易クエリが成功（空を含む）すれば区間の `SET` は確定し、後の失敗でも戻らない。
#[test]
fn successful_interrupting_query_keeps_section_settings() {
    let mut sv = serve();
    let s = &mut sv.s;
    let changed = section_set_values(s);
    for query in ["SELECT id FROM own LIMIT 1", "", ";"] {
        execute_without_sync(s, &SECTION_SETS);
        succeeded(&simple(s, query));
        errored(&extended(s, &[FAILING_READ]), "42501");
        assert_eq!(timeout_and_ef(s), changed, "{query:?}");
        reset_section_sets(s);
    }
}

/// 割り込んだ `BEGIN` は明示 Tx の契約のまま（`ROLLBACK` は `BEGIN` の時点へ戻す）。
#[test]
fn interrupting_begin_keeps_the_explicit_transaction_contract() {
    let mut sv = serve();
    let s = &mut sv.s;
    let changed = section_set_values(s);
    let failing = format!("BEGIN; {FAILING_READ}");
    let cases: [(&str, &[&str], &str); 2] = [
        ("BEGIN", &["C:BEGIN", "Z:T"], "Z:T"),
        (&failing, &["C:BEGIN", "E:42501", "Z:E"], "Z:E"),
    ];
    for (query, response, status) in cases {
        execute_without_sync(s, &SECTION_SETS);
        assert_eq!(simple(s, query), response, "{query}");
        assert_eq!(sync(s), [status], "{query}");
        succeeded(&simple(s, "ROLLBACK"));
        assert_eq!(timeout_and_ef(s), changed, "{query}");
        reset_section_sets(s);
    }
}

/// 戻した後のロール・行セキュリティ・`search_path` は区間の開始時点より広くならない。
#[test]
fn interrupting_failure_restores_role_and_visibility_settings_of_the_section_start() {
    let mut sv = serve();
    let s = &mut sv.s;
    let path = show(s, "search_path");
    let sets = [
        "SET row_security = off",
        "SET search_path TO pg_temp",
        "SET ROLE other_r",
    ];
    execute_without_sync(s, &sets);
    errored(&simple(s, FAILING_READ), "42501");
    succeeded(&sync(s));
    assert_eq!(show(s, "row_security"), ["D:on"]);
    assert_eq!(show(s, "search_path"), path);
    assert!(!can_read_t(s));

    // 区間内の `RESET ROLE` の後に失敗すると、区間の開始時点のロールへ戻る。
    succeeded(&simple(s, "SET ROLE other_r"));
    execute_without_sync(s, &["RESET ROLE"]);
    errored(&simple(s, FAILING_READ), "42501");
    succeeded(&sync(s));
    assert!(can_read_t(s));
    succeeded(&simple(s, "RESET ROLE"));
    assert!(!can_read_t(s));
}

/// 区間の先頭の `DISCARD ALL` は確定済みで、割り込んだ失敗で前のロール・設定へは戻らない。
#[test]
fn interrupting_failure_after_discard_all_does_not_restore_the_previous_role() {
    let mut sv = serve();
    let s = &mut sv.s;
    let initial = show(s, "statement_timeout");
    succeeded(&simple(s, "SET ROLE other_r"));
    succeeded(&simple(s, "SET statement_timeout = 1111"));
    assert!(can_read_t(s));
    execute_without_sync(s, &["DISCARD ALL"]);
    errored(&simple(s, "SELECT id FROM t LIMIT 1"), "42501");
    succeeded(&sync(s));
    assert!(!can_read_t(s));
    assert_eq!(show(s, "statement_timeout"), initial);
}

/// 先行 Execute のある区間へ割り込んだ `DISCARD ALL` は `25001` で、設定とロールは区間の開始時点へ戻る
/// （Issue #4575）。
#[test]
fn interrupting_discard_all_is_rejected_and_reverts_the_section() {
    let mut sv = serve();
    let s = &mut sv.s;
    let initial = timeout_and_ef(s);
    succeeded(&simple(s, "SET ROLE other_r"));
    execute_without_sync(s, &SECTION_SETS);
    errored(&simple(s, "DISCARD ALL"), "25001");
    succeeded(&sync(s));
    assert!(can_read_t(s));
    assert_eq!(timeout_and_ef(s), initial);
}

/// 戻す前の `TimeZone` は通知せず、成功した簡易クエリだけが通知する。
#[test]
fn interrupting_query_reports_time_zone_only_on_success() {
    let mut sv = serve();
    let s = &mut sv.s;
    let initial = show(s, "TimeZone");
    for query in [
        FAILING_READ.to_string(),
        format!("SELECT id FROM own LIMIT 1; {FAILING_READ}"),
        format!("INSERT INTO own (id) VALUES (60); {FAILING_READ}"),
        "SELEC 1".to_string(),
    ] {
        execute_without_sync(s, &["SET TIME ZONE 'Asia/Tokyo'"]);
        let mut got = simple(s, &query);
        got.extend(sync(s));
        assert!(got.iter().all(|m| !m.starts_with("S:")), "{query}: {got:?}");
        assert_eq!(show(s, "TimeZone"), initial, "{query}");
    }
    execute_without_sync(s, &["SET TIME ZONE 'Asia/Tokyo'"]);
    let got = simple(s, "SELECT id FROM own LIMIT 1");
    assert!(
        got.contains(&"S:TimeZone=Asia/Tokyo".to_string()),
        "{got:?}"
    );
    succeeded(&sync(s));
}
