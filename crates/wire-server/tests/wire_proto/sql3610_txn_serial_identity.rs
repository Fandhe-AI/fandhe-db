//! 明示・暗黙トランザクション内の SERIAL・IDENTITY 付き `CREATE TABLE` の wire 層の追加テスト
//! （SQL-80・SQL-31・TABLE-24・WIRE-11・WIRE-16 のポインタ、Issue #3610。親 #3553）。
//!
//! engine 側のオラクルは `crates/engine/tests/sql_t40_up/sql80_txn_serial_columns.rs`。ここでは同じ意味論
//! （採番値・暗黙 SEQUENCE の所有・`ROLLBACK`／`ROLLBACK TO` 後の残骸なし・失敗時の SQLSTATE）が
//! pg wire v3 越しにも同じになることを、生バイトのクライアントで固定する。`sql80_txn_table_ddl.rs`
//! （BIGSERIAL の暗黙 Tx の 2 件を持つ。別 PR が編集中）とは helper も含めて共有せず、重複する場面は置かない。
//!
//! 「暗黙 Tx」の読み方: 本リポの拡張クエリは Sync 単位の暗黙 Tx を持たず、Execute ごとに autocommit する
//! （`docs/design/wire-extended-query-bind-execute-sync.md`・`docs/design/wire-multi-statement.md` の対象外節）。
//! そこで軸を次の 4 つに分ける。
//!
//! - A: 明示 Tx × 簡易クエリ（`BEGIN;` の後に 1 文ずつ）
//! - B: 明示 Tx × 拡張クエリ（Parse／Bind／Execute／Sync）
//! - C: 暗黙 Tx（複数文の簡易クエリ 1 メッセージ。WIRE-16）
//! - D: `BEGIN` 無しの拡張クエリ（Sync 1 周に 1 文＝その場で確定）
//!
//! 1 回の Sync に複数の Execute を並べて後続が失敗する形（PG17 との既知の差分）は固定しない。

use crate::common;
use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("sql3610-txn-serial-identity-wire");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    (
        Arc::new(EngineCore::from_storage(
            storage,
            Box::new(CpuScalarProvider),
        )),
        guard,
    )
}

/// DDL 権限を持つユーザー `alice`（`--ddl-allowed-users` 相当）で接続する。
fn connect(core: Arc<EngineCore>) -> TcpStream {
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine_ddl_users(&users_path, core, &["alice"]);
    authenticate_to_ready_for_query(addr, "alice", "correct-horse")
}

fn expect_tag(stream: &mut TcpStream, sql: &str, tag: &str, status: u8) {
    send_simple_query(stream, sql);
    assert_eq!(read_command_complete(stream), tag, "{sql}");
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
}

fn expect_error(stream: &mut TcpStream, sql: &str, sqlstate: &str, status: u8) {
    send_simple_query(stream, sql);
    expect_error_response_with_sqlstate(stream, sqlstate);
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
}

/// `SELECT <col> FROM <table>` の値を昇順（数値）で返す。
fn column_of(stream: &mut TcpStream, table: &str, col: &str) -> Vec<i64> {
    send_simple_query(
        stream,
        &format!("SELECT {col} FROM {table} ORDER BY {col} LIMIT 100"),
    );
    let _ = read_row_description(stream);
    let mut out = Vec::new();
    loop {
        let (kind, body) = read_message(stream);
        match kind {
            b'D' => {
                // 1 列だけ: field_count(2) + len(4) + text。
                let text = body
                    .get(6..)
                    .map(|b| String::from_utf8_lossy(b).into_owned())
                    .unwrap_or_default();
                out.push(text.parse::<i64>().expect("integer cell"));
            }
            b'C' => {}
            b'Z' => return out,
            other => panic!("unexpected message {}", other as char),
        }
    }
}

fn ids_of(stream: &mut TcpStream, table: &str) -> Vec<i64> {
    column_of(stream, table, "id")
}

const CREATE_S: &str = "CREATE TABLE s (id BIGSERIAL PRIMARY KEY, body TEXT);";

fn ins_s(op: &str) -> String {
    format!("INSERT INTO s (body) VALUES ('b') USING OPERATION_ID '{op}';")
}

const CREATE_BAD_FK: &str =
    "CREATE TABLE s (id BIGSERIAL PRIMARY KEY, pid BIGINT REFERENCES no_such_parent);";
const CREATE_ALWAYS: &str =
    "CREATE TABLE g (id BIGINT PRIMARY KEY, n INTEGER GENERATED ALWAYS AS IDENTITY);";
const CREATE_INC0: &str =
    "CREATE TABLE bad (id BIGINT PRIMARY KEY, n INTEGER GENERATED ALWAYS AS IDENTITY (INCREMENT BY 0));";

// ---------------------------------------------------------------------------
// 拡張クエリの helper
// ---------------------------------------------------------------------------

/// 拡張クエリの 1 周（Parse→Bind→Execute→Sync）の観測結果。
#[derive(Debug)]
struct ExtResult {
    parse_complete: bool,
    bind_complete: bool,
    tag: Option<String>,
    sqlstate: Option<String>,
    status: u8,
}

#[derive(Debug, PartialEq, Eq)]
enum Stage {
    Parse,
    Bind,
    Execute,
    None,
}

impl ExtResult {
    /// ErrorResponse が出た段（出ていなければ `Stage::None`）。
    fn failed_at(&self) -> Stage {
        if self.sqlstate.is_none() {
            Stage::None
        } else if !self.parse_complete {
            Stage::Parse
        } else if !self.bind_complete {
            Stage::Bind
        } else {
            Stage::Execute
        }
    }
}

/// ErrorResponse 本体から `'C'`（SQLSTATE）フィールドを取り出す。
fn sqlstate_of(body: &[u8]) -> Option<String> {
    let mut rest = body;
    while let Some((&code, tail)) = rest.split_first() {
        if code == 0 {
            return None;
        }
        let end = tail.iter().position(|&b| b == 0)?;
        let value = tail.get(..end)?;
        if code == b'C' {
            return Some(String::from_utf8_lossy(value).into_owned());
        }
        rest = tail.get(end + 1..)?;
    }
    None
}

/// Parse・Bind・Execute・Sync を続けて送り、`ReadyForQuery` まで読む（エラー後は Sync まで読み捨てられる）。
fn ext_pipeline(stream: &mut TcpStream, sql: &str, values: &[&str]) -> ExtResult {
    send_length_prefixed_message(stream, b'P', &parse_body("", sql, 0));
    let mut bind = Vec::new();
    bind.extend_from_slice(b"\0\0"); // portal・statement（無名）
    bind.extend_from_slice(&0i16.to_be_bytes());
    bind.extend_from_slice(&(values.len() as i16).to_be_bytes());
    for v in values {
        bind.extend_from_slice(&(v.len() as i32).to_be_bytes());
        bind.extend_from_slice(v.as_bytes());
    }
    bind.extend_from_slice(&0i16.to_be_bytes());
    send_length_prefixed_message(stream, b'B', &bind);
    send_length_prefixed_message(stream, b'E', &execute_body("", 0));
    send_length_prefixed_message(stream, b'S', b"");
    let mut r = ExtResult {
        parse_complete: false,
        bind_complete: false,
        tag: None,
        sqlstate: None,
        status: 0,
    };
    loop {
        let (kind, body) = read_message(stream);
        match kind {
            b'1' => r.parse_complete = true,
            b'2' => r.bind_complete = true,
            b'C' => {
                let text = body.split(|&b| b == 0).next().unwrap_or_default();
                r.tag = Some(String::from_utf8_lossy(text).into_owned());
            }
            b'E' => r.sqlstate = sqlstate_of(&body),
            b'Z' => {
                r.status = body.first().copied().unwrap_or(0);
                return r;
            }
            _ => {}
        }
    }
}

fn ext_ok(stream: &mut TcpStream, sql: &str, values: &[&str], tag: &str, status: u8) {
    let r = ext_pipeline(stream, sql, values);
    assert_eq!(r.sqlstate, None, "{sql}: {r:?}");
    assert!(r.parse_complete && r.bind_complete, "{sql}: {r:?}");
    assert_eq!(r.tag.as_deref(), Some(tag), "{sql}");
    assert_eq!(r.status, status, "{sql}");
}

fn ext_err(stream: &mut TcpStream, sql: &str, sqlstate: &str, stage: Stage, status: u8) {
    let r = ext_pipeline(stream, sql, &[]);
    assert_eq!(r.sqlstate.as_deref(), Some(sqlstate), "{sql}: {r:?}");
    assert_eq!(r.failed_at(), stage, "{sql}: {r:?}");
    assert_eq!(r.status, status, "{sql}: {r:?}");
}

// ---------------------------------------------------------------------------
// 軸 A: 明示 Tx × 簡易クエリ
// ---------------------------------------------------------------------------

#[test]
fn explicit_simple_serial_and_identity_kinds_commit_and_number_rows() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    for sql in [
        "CREATE TABLE k1 (id BIGINT PRIMARY KEY, n SMALLSERIAL);",
        "CREATE TABLE k2 (id BIGINT PRIMARY KEY, n SERIAL);",
        "CREATE TABLE k3 (id BIGINT PRIMARY KEY, n INTEGER GENERATED ALWAYS AS IDENTITY);",
        "CREATE TABLE k4 (id BIGINT PRIMARY KEY, n BIGINT GENERATED BY DEFAULT AS IDENTITY (START WITH 100 INCREMENT BY 10));",
    ] {
        expect_tag(&mut stream, sql, "CREATE TABLE", b'T');
    }
    for (i, t) in ["k1", "k2", "k3", "k4"].iter().enumerate() {
        for id in 1..=2 {
            expect_tag(
                &mut stream,
                &format!("INSERT INTO {t} (id) VALUES ({id}) USING OPERATION_ID 'op-{i}-{id}';"),
                "INSERT 0 1",
                b'T',
            );
        }
    }
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    assert_eq!(column_of(&mut stream, "k1", "n"), vec![1, 2]);
    assert_eq!(column_of(&mut stream, "k2", "n"), vec![1, 2]);
    assert_eq!(column_of(&mut stream, "k3", "n"), vec![1, 2]);
    assert_eq!(column_of(&mut stream, "k4", "n"), vec![100, 110]);
    // 確定後の autocommit が続きから採番する。
    expect_tag(
        &mut stream,
        "INSERT INTO k1 (id) VALUES (3) USING OPERATION_ID 'op-after';",
        "INSERT 0 1",
        b'I',
    );
    assert_eq!(column_of(&mut stream, "k1", "n"), vec![1, 2, 3]);
    // 暗黙 SEQUENCE は表が所有している（単独の DROP は依存で `2BP01`）。
    expect_error(&mut stream, "DROP SEQUENCE k1_n_seq;", "2BP01", b'I');
}

#[test]
fn explicit_simple_identity_always_explicit_value_is_428c9_and_needs_rollback() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, CREATE_ALWAYS, "CREATE TABLE", b'T');
    expect_error(
        &mut stream,
        "INSERT INTO g (id, n) VALUES (1, 5) USING OPERATION_ID 'g-1';",
        "428C9",
        b'E',
    );
    expect_error(
        &mut stream,
        "INSERT INTO g (id) VALUES (2) USING OPERATION_ID 'g-2';",
        "25P02",
        b'E',
    );
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    expect_error(&mut stream, "SELECT id FROM g LIMIT 1;", "42P01", b'I');
    expect_error(&mut stream, "DROP SEQUENCE g_n_seq;", "42P01", b'I');
}

#[test]
fn explicit_simple_rollback_leaves_neither_table_nor_sequence_and_recreate_restarts() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, CREATE_S, "CREATE TABLE", b'T');
    expect_tag(&mut stream, &ins_s("r-1"), "INSERT 0 1", b'T');
    expect_tag(&mut stream, &ins_s("r-2"), "INSERT 0 1", b'T');
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    expect_error(&mut stream, "SELECT id FROM s LIMIT 1;", "42P01", b'I');
    expect_error(&mut stream, "DROP SEQUENCE s_id_seq;", "42P01", b'I');
    // autocommit で作り直すと 1 から始まり、衝突番号付きの名前にならない。
    expect_tag(&mut stream, CREATE_S, "CREATE TABLE", b'I');
    expect_tag(&mut stream, &ins_s("r-3"), "INSERT 0 1", b'I');
    assert_eq!(ids_of(&mut stream, "s"), vec![1]);
    expect_error(&mut stream, "DROP SEQUENCE s_id_seq1;", "42P01", b'I');
}

#[test]
fn explicit_rollback_to_savepoint_before_create_discards_table_and_sequence() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "SAVEPOINT a;", "SAVEPOINT", b'T');
    expect_tag(&mut stream, CREATE_S, "CREATE TABLE", b'T');
    expect_tag(&mut stream, &ins_s("sp-1"), "INSERT 0 1", b'T');
    expect_tag(&mut stream, &ins_s("sp-2"), "INSERT 0 1", b'T');
    expect_tag(&mut stream, "ROLLBACK TO a;", "ROLLBACK", b'T');
    expect_tag(&mut stream, CREATE_S, "CREATE TABLE", b'T');
    expect_tag(&mut stream, &ins_s("sp-3"), "INSERT 0 1", b'T');
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    assert_eq!(ids_of(&mut stream, "s"), vec![1]);
    // 巻き戻した作成は名前を占有しない。
    expect_error(&mut stream, "DROP SEQUENCE s_id_seq1;", "42P01", b'I');
    expect_error(&mut stream, "DROP SEQUENCE s_id_seq;", "2BP01", b'I');
}

#[test]
fn explicit_rollback_to_savepoint_after_create_keeps_table_and_numbering() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, CREATE_S, "CREATE TABLE", b'T');
    expect_tag(&mut stream, "SAVEPOINT a;", "SAVEPOINT", b'T');
    expect_tag(&mut stream, &ins_s("sa-1"), "INSERT 0 1", b'T');
    expect_tag(&mut stream, "ROLLBACK TO a;", "ROLLBACK", b'T');
    expect_tag(&mut stream, &ins_s("sa-2"), "INSERT 0 1", b'T');
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    // 採番は巻き戻らない（非トランザクショナル）。
    assert_eq!(ids_of(&mut stream, "s"), vec![2]);
    expect_error(&mut stream, "DROP SEQUENCE s_id_seq;", "2BP01", b'I');
}

#[test]
fn explicit_failed_create_recovers_with_rollback_to() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "SAVEPOINT sp;", "SAVEPOINT", b'T');
    expect_error(&mut stream, CREATE_BAD_FK, "42P01", b'E');
    expect_tag(&mut stream, "ROLLBACK TO sp;", "ROLLBACK", b'T');
    expect_tag(&mut stream, CREATE_S, "CREATE TABLE", b'T');
    expect_tag(&mut stream, &ins_s("fk-1"), "INSERT 0 1", b'T');
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    assert_eq!(ids_of(&mut stream, "s"), vec![1]);
    expect_error(&mut stream, "DROP SEQUENCE s_id_seq1;", "42P01", b'I');
}

#[test]
fn explicit_precheck_failure_recovers_with_rollback_to() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "SAVEPOINT sp;", "SAVEPOINT", b'T');
    expect_error(&mut stream, CREATE_INC0, "22023", b'E');
    expect_tag(&mut stream, "ROLLBACK TO sp;", "ROLLBACK", b'T');
    expect_tag(&mut stream, CREATE_S, "CREATE TABLE", b'T');
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    expect_error(&mut stream, "SELECT id FROM bad LIMIT 1;", "42P01", b'I');
}

// ---------------------------------------------------------------------------
// 軸 B: 明示 Tx × 拡張クエリ
// ---------------------------------------------------------------------------

#[test]
fn extended_create_serial_and_identity_tables_in_tx_commit() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    ext_ok(&mut stream, CREATE_S, &[], "CREATE TABLE", b'T');
    ext_ok(
        &mut stream,
        "CREATE TABLE k (id BIGINT PRIMARY KEY, n BIGINT GENERATED BY DEFAULT AS IDENTITY (START WITH 100 INCREMENT BY 10));",
        &[],
        "CREATE TABLE",
        b'T',
    );
    // `$1` 付きの INSERT（版の刻印の経路）。採番列は省く。
    ext_ok(
        &mut stream,
        "INSERT INTO s (body) VALUES ($1) USING OPERATION_ID 'e-1';",
        &["x"],
        "INSERT 0 1",
        b'T',
    );
    ext_ok(
        &mut stream,
        "INSERT INTO k (id) VALUES ($1) USING OPERATION_ID 'e-2';",
        &["1"],
        "INSERT 0 1",
        b'T',
    );
    ext_ok(&mut stream, "COMMIT", &[], "COMMIT", b'I');
    assert_eq!(ids_of(&mut stream, "s"), vec![1]);
    assert_eq!(column_of(&mut stream, "k", "n"), vec![100]);
    expect_error(&mut stream, "DROP SEQUENCE s_id_seq;", "2BP01", b'I');
}

#[test]
fn extended_identity_always_explicit_value_reports_428c9_and_rolls_back() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    ext_ok(&mut stream, CREATE_ALWAYS, &[], "CREATE TABLE", b'T');
    ext_err(
        &mut stream,
        "INSERT INTO g (id, n) VALUES (1, 5) USING OPERATION_ID 'eg-1';",
        "428C9",
        Stage::Execute,
        b'E',
    );
    ext_ok(&mut stream, "ROLLBACK", &[], "ROLLBACK", b'I');
    expect_error(&mut stream, "SELECT id FROM g LIMIT 1;", "42P01", b'I');
    expect_error(&mut stream, "DROP SEQUENCE g_n_seq;", "42P01", b'I');
}

#[test]
fn extended_failed_create_and_rollback_to_via_extended_path() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    ext_ok(&mut stream, "SAVEPOINT sp", &[], "SAVEPOINT", b'T');
    ext_err(&mut stream, CREATE_BAD_FK, "42P01", Stage::Execute, b'E');
    // 失敗中でも Tx 制御は許可される。
    ext_ok(&mut stream, "ROLLBACK TO sp", &[], "ROLLBACK", b'T');
    ext_ok(&mut stream, CREATE_S, &[], "CREATE TABLE", b'T');
    ext_ok(&mut stream, "COMMIT", &[], "COMMIT", b'I');
    expect_error(&mut stream, "DROP SEQUENCE s_id_seq1;", "42P01", b'I');
    expect_error(&mut stream, "DROP SEQUENCE s_id_seq;", "2BP01", b'I');
}

#[test]
fn extended_precheck_failure_reports_22023_and_recovers() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    ext_err(&mut stream, CREATE_INC0, "22023", Stage::Execute, b'E');
    ext_ok(&mut stream, "ROLLBACK", &[], "ROLLBACK", b'I');
    expect_error(&mut stream, "SELECT id FROM bad LIMIT 1;", "42P01", b'I');
}

/// 同じ SQL 列を簡易クエリと拡張クエリで別接続・別 core に流し、最終状態が一致する（パリティ）。
#[test]
fn extended_and_simple_paths_agree_on_serial_create() {
    let (core_a, _ga) = new_core();
    let (core_b, _gb) = new_core();
    let mut simple = connect(core_a);
    let mut ext = connect(core_b);

    expect_tag(&mut simple, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut simple, "SAVEPOINT a;", "SAVEPOINT", b'T');
    expect_tag(&mut simple, CREATE_S, "CREATE TABLE", b'T');
    expect_tag(&mut simple, &ins_s("p-1"), "INSERT 0 1", b'T');
    expect_tag(&mut simple, "ROLLBACK TO a;", "ROLLBACK", b'T');
    expect_tag(&mut simple, CREATE_S, "CREATE TABLE", b'T');
    expect_tag(&mut simple, &ins_s("p-2"), "INSERT 0 1", b'T');
    expect_tag(&mut simple, "COMMIT;", "COMMIT", b'I');

    ext_ok(&mut ext, "BEGIN", &[], "BEGIN", b'T');
    ext_ok(&mut ext, "SAVEPOINT a", &[], "SAVEPOINT", b'T');
    ext_ok(&mut ext, CREATE_S, &[], "CREATE TABLE", b'T');
    ext_ok(&mut ext, &ins_s("p-1"), &[], "INSERT 0 1", b'T');
    ext_ok(&mut ext, "ROLLBACK TO a", &[], "ROLLBACK", b'T');
    ext_ok(&mut ext, CREATE_S, &[], "CREATE TABLE", b'T');
    ext_ok(&mut ext, &ins_s("p-2"), &[], "INSERT 0 1", b'T');
    ext_ok(&mut ext, "COMMIT", &[], "COMMIT", b'I');

    for stream in [&mut simple, &mut ext] {
        assert_eq!(ids_of(stream, "s"), vec![1]);
        expect_error(stream, "DROP SEQUENCE s_id_seq1;", "42P01", b'I');
        expect_error(stream, "DROP SEQUENCE s_id_seq;", "2BP01", b'I');
    }
}

// ---------------------------------------------------------------------------
// 軸 C: 暗黙 Tx（複数文の簡易クエリ）
// ---------------------------------------------------------------------------

#[test]
fn implicit_message_with_identity_tables_commits_as_a_whole() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    send_simple_query(
        &mut stream,
        "CREATE TABLE a (id BIGINT PRIMARY KEY, n INTEGER GENERATED ALWAYS AS IDENTITY); \
         CREATE TABLE d (id BIGINT PRIMARY KEY, n BIGINT GENERATED BY DEFAULT AS IDENTITY (START WITH 100 INCREMENT BY 10)); \
         INSERT INTO a (id) VALUES (1) USING OPERATION_ID 'ia-1'; \
         INSERT INTO d (id) VALUES (1) USING OPERATION_ID 'id-1'",
    );
    assert_eq!(read_command_complete(&mut stream), "CREATE TABLE");
    assert_eq!(read_command_complete(&mut stream), "CREATE TABLE");
    assert_eq!(read_command_complete(&mut stream), "INSERT 0 1");
    assert_eq!(read_command_complete(&mut stream), "INSERT 0 1");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    assert_eq!(column_of(&mut stream, "a", "n"), vec![1]);
    assert_eq!(column_of(&mut stream, "d", "n"), vec![100]);
}

#[test]
fn implicit_message_identity_always_explicit_value_rolls_back_everything() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    send_simple_query(
        &mut stream,
        "CREATE TABLE g (id BIGINT PRIMARY KEY, n INTEGER GENERATED ALWAYS AS IDENTITY); \
         INSERT INTO g (id, n) VALUES (1, 5) USING OPERATION_ID 'ig-1'",
    );
    assert_eq!(read_command_complete(&mut stream), "CREATE TABLE");
    expect_error_response_with_sqlstate(&mut stream, "428C9");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    expect_error(&mut stream, "SELECT id FROM g LIMIT 1;", "42P01", b'I');
    expect_error(&mut stream, "DROP SEQUENCE g_n_seq;", "42P01", b'I');
}

#[test]
fn implicit_message_precheck_failure_rejects_the_whole_message() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    send_simple_query(
        &mut stream,
        "CREATE TABLE ok (id BIGINT PRIMARY KEY, n SERIAL); \
         CREATE TABLE bad (id BIGINT PRIMARY KEY, n INTEGER GENERATED ALWAYS AS IDENTITY (INCREMENT BY 0))",
    );
    // 先頭の CREATE の完了タグが先に返るかは固定せず、SQLSTATE と最終状態で固定する。
    let mut sqlstate = None;
    loop {
        let (kind, body) = read_message(&mut stream);
        match kind {
            b'E' => sqlstate = sqlstate_of(&body),
            b'Z' => {
                assert_eq!(body.first().copied(), Some(b'I'));
                break;
            }
            _ => {}
        }
    }
    assert_eq!(sqlstate.as_deref(), Some("22023"));
    expect_error(&mut stream, "SELECT id FROM ok LIMIT 1;", "42P01", b'I');
    expect_error(&mut stream, "DROP SEQUENCE ok_n_seq;", "42P01", b'I');
}

#[test]
fn implicit_message_failed_create_after_sequence_is_written_leaves_nothing() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    send_simple_query(&mut stream, CREATE_BAD_FK);
    expect_error_response_with_sqlstate(&mut stream, "42P01");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
    expect_error(&mut stream, "SELECT id FROM s LIMIT 1;", "42P01", b'I');
    expect_error(&mut stream, "DROP SEQUENCE s_id_seq;", "42P01", b'I');
}

// ---------------------------------------------------------------------------
// 軸 D: BEGIN 無しの拡張クエリ（Sync 1 周に 1 文）
// ---------------------------------------------------------------------------

#[test]
fn extended_without_begin_creates_serial_table_per_sync_cycle() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    ext_ok(&mut stream, CREATE_S, &[], "CREATE TABLE", b'I');
    ext_ok(
        &mut stream,
        "INSERT INTO s (body) VALUES ($1) USING OPERATION_ID 'd-1';",
        &["x"],
        "INSERT 0 1",
        b'I',
    );
    assert_eq!(ids_of(&mut stream, "s"), vec![1]);
    ext_ok(&mut stream, CREATE_ALWAYS, &[], "CREATE TABLE", b'I');
    ext_err(
        &mut stream,
        "INSERT INTO g (id, n) VALUES (1, 5) USING OPERATION_ID 'd-2';",
        "428C9",
        Stage::Execute,
        b'I',
    );
    // 表は残り、行は増えない。
    assert_eq!(ids_of(&mut stream, "g"), Vec::<i64>::new());
}

// ---------------------------------------------------------------------------
// 拒否の固定・テナント境界・接続断
// ---------------------------------------------------------------------------

/// `ALTER TABLE ... ADD COLUMN` の SERIAL・IDENTITY（Issue #3605）は、明示 Tx（簡易・拡張クエリ）と暗黙 Tx
/// （複数文メッセージ）で受理され、既存行へ採番が埋め戻される。ROLLBACK では列も暗黙 SEQUENCE も残らない。
#[test]
fn alter_table_add_column_serial_and_identity_in_tx_are_accepted() {
    let (core, _guard) = new_core();
    let mut stream = connect(core);
    expect_tag(&mut stream, CREATE_S, "CREATE TABLE", b'I');
    expect_tag(&mut stream, &ins_s("a-1"), "INSERT 0 1", b'I');
    expect_tag(&mut stream, &ins_s("a-2"), "INSERT 0 1", b'I');

    // 明示 Tx（簡易クエリ）: 受理して ROLLBACK すると列も SEQUENCE も残らない。
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "ALTER TABLE s ADD COLUMN n SERIAL;",
        "ALTER TABLE",
        b'T',
    );
    assert_eq!(column_of(&mut stream, "s", "n"), vec![1, 2]);
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    expect_error(&mut stream, "SELECT n FROM s;", "42703", b'I');
    expect_error(&mut stream, "DROP SEQUENCE s_n_seq;", "42P01", b'I');

    // 明示 Tx（拡張クエリ）: Parse・Bind・Execute とも受理され、COMMIT で確定する。
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    ext_ok(
        &mut stream,
        "ALTER TABLE s ADD COLUMN m BIGINT GENERATED ALWAYS AS IDENTITY",
        &[],
        "ALTER TABLE",
        b'T',
    );
    expect_tag(&mut stream, &ins_s("a-3"), "INSERT 0 1", b'T');
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    assert_eq!(column_of(&mut stream, "s", "m"), vec![1, 2, 3]);

    // 暗黙 Tx（複数文メッセージ）: 途中で失敗すると ADD COLUMN も残らない。
    send_simple_query(
        &mut stream,
        "ALTER TABLE s ADD COLUMN n SERIAL; SELECT no_such_col FROM s",
    );
    let mut sqlstate = None;
    loop {
        let (kind, body) = read_message(&mut stream);
        match kind {
            b'E' => sqlstate = sqlstate_of(&body),
            b'Z' => {
                assert_eq!(body.first().copied(), Some(b'I'));
                break;
            }
            _ => {}
        }
    }
    assert_eq!(sqlstate.as_deref(), Some("42703"));
    expect_error(&mut stream, "SELECT n FROM s;", "42703", b'I');
    expect_error(&mut stream, "DROP SEQUENCE s_n_seq;", "42P01", b'I');
}

#[test]
fn serial_table_in_alice_tx_is_invisible_to_bob_and_commits_without_leaking_rows() {
    let (core, _guard) = new_core();
    let users_path = write_user_store_file(&[
        ("alice", "tenant-a", "correct-horse"),
        ("bob", "tenant-b", "battery-staple"),
    ]);
    let addr = spawn_server_with_engine_ddl_users(&users_path, core, &["alice", "bob"]);
    let mut alice = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    let mut bob = authenticate_to_ready_for_query(addr, "bob", "battery-staple");
    expect_tag(&mut alice, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut alice, CREATE_S, "CREATE TABLE", b'T');
    expect_tag(&mut alice, &ins_s("t-1"), "INSERT 0 1", b'T');
    // COMMIT 前の表は bob から存在も見えない。
    expect_error(&mut bob, "SELECT id FROM s LIMIT 1;", "42P01", b'I');
    expect_tag(&mut alice, "COMMIT;", "COMMIT", b'I');
    // COMMIT 後は表（カタログ）は共有されるが、alice の行は bob から見えない。
    assert_eq!(ids_of(&mut bob, "s"), Vec::<i64>::new());
    assert_eq!(ids_of(&mut alice, "s"), vec![1]);
}

#[test]
fn connection_drop_inside_serial_tx_leaves_nothing_and_frees_the_writer() {
    let (core, _guard) = new_core();
    {
        let mut first = connect(core.clone());
        expect_tag(&mut first, "BEGIN;", "BEGIN", b'T');
        expect_tag(&mut first, CREATE_S, "CREATE TABLE", b'T');
        expect_tag(&mut first, &ins_s("c-1"), "INSERT 0 1", b'T');
    }
    let mut second = connect(core);
    // writer の解放は非同期のため短く再試行する（待ち時間そのものは検証しない）。
    let mut created = false;
    for _ in 0..50 {
        send_simple_query(&mut second, CREATE_S);
        let (kind, _) = read_message(&mut second);
        let _ = read_ready_for_query_status(&mut second);
        if kind == b'C' {
            created = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(created, "writer was not released after the connection drop");
    expect_tag(&mut second, &ins_s("c-2"), "INSERT 0 1", b'I');
    assert_eq!(ids_of(&mut second, "s"), vec![1]);
    expect_error(&mut second, "DROP SEQUENCE s_id_seq1;", "42P01", b'I');
}
