//! カーソル（`DECLARE`/`FETCH`/`CLOSE`。WIRE-15・TASK-218）の wire 経由結合
//! テスト。ポインタ: `docs/spec/05-tasks.md` TASK-218・
//! `docs/spec/04-behavior/wire-protocol.md` WIRE-15・
//! `docs/spec/04-behavior/error-format.md` ERR-6。
//!
//! `wire942_extended_transaction.rs`・`wire16_multi_statement.rs` と同じ流儀
//! （生バイトの wire クライアント＋in-process サーバー）で、簡易クエリ
//! プロトコル経由の `DECLARE`／`FETCH`／`CLOSE` の受理・エラー分類・RLS 分離を
//! 固定する。

use crate::common;

use crate::temp_db;

use std::sync::Arc;

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::row_codec::Value;
use engine::storage::{Storage, Visibility};

use common::*;

const TABLE: &str = "docs";

/// 次に届くメッセージの種別バイトを消費せずに覗き見る（TCP の `peek` を使う。
/// 後続の通常の読み取り〔`read_data_row`／`read_command_complete` 等〕が同じ
/// バイト列を改めて読み取れる）。`FETCH` の 1 ページに含まれる `DataRow` の
/// 件数は事前に分からない（末尾ページは要求件数未満・0 件になりうる）ため、
/// `DataRow`（`'D'`）と `CommandComplete`（`'C'`）のどちらが届いたかを見て
/// 分岐するために使う。
fn peek_message_type(stream: &mut std::net::TcpStream) -> u8 {
    let mut buf = [0u8; 1];
    loop {
        match stream.peek(&mut buf) {
            Ok(0) => panic!("connection closed while peeking message type"),
            Ok(_) => return buf[0],
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(e) => panic!("peek failed: {e}"),
        }
    }
}

/// `docs` テーブル（`embedding VECTOR(3)` + `lang TEXT`）を持つ `EngineCore` を
/// 新設し、決定的な小規模コーパスを `tenant-a` に投入する。
fn new_core_with_rows() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    new_core_with_rows_and_write_lock_wait(None)
}

/// [`new_core_with_rows`] の書き込みゲート待機上限指定版（Issue #1178・#3152。待たされる
/// 退行が入ったときに `55P03` へ早く倒して検出するため、上限を短くする）。
fn new_core_with_rows_and_write_lock_wait(
    wait: Option<std::time::Duration>,
) -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    new_core_with_tables(wait, false)
}

/// `docs` に加えて `notes` 表（`docs` と同じ列構成・行なし）を持つ版（Issue #2411。writer 取得前に
/// 読む表と他接続が書く表を分け、SQL-31 の `40001` を避けるために使う）。
fn new_core_with_docs_and_notes() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    new_core_with_tables(None, true)
}

fn new_core_with_tables(
    wait: Option<std::time::Duration>,
    with_notes: bool,
) -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("wire15-cursor");
    let guard = temp_db::CleanupGuard(path.clone());
    let mut storage = Storage::open(&path).expect("open storage");
    if let Some(wait) = wait {
        storage = storage.with_write_lock_wait(wait);
    }
    storage
        .create_table(&TableSchema::new(
            TABLE,
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(3), false),
                ColumnDef::new("lang", ColumnType::Text, false),
            ],
        ))
        .expect("create table");
    if with_notes {
        storage
            .create_table(&TableSchema::new(
                "notes",
                vec![
                    ColumnDef::new("embedding", ColumnType::Vector(3), false),
                    ColumnDef::new("lang", ColumnType::Text, false),
                ],
            ))
            .expect("create notes table");
    }

    let ctx =
        PolicyContext::with_visibilities("tenant-a", [Visibility::Public, Visibility::Private])
            .expect("valid tenant");
    for id in 1..=5u64 {
        let op_id = engine::recovery::required_op_id::OperationId::parse(&format!("seed-{id}"))
            .expect("valid operation_id");
        engine::tenant::insert_typed_row(
            &storage,
            TABLE,
            &ctx,
            id,
            Visibility::Public,
            &[
                Value::Vector(vec![1.0, 0.0, 0.0]),
                Value::Text("ja".to_string()),
            ],
            &op_id,
        )
        .expect("insert row");
    }

    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    (Arc::new(core), guard)
}

/// `BEGIN` → `DECLARE`（広域取得 `SELECT`）→ 複数回 `FETCH` → `CLOSE` →
/// `COMMIT` の一連が、pg 互換のタグ・`RowDescription`／`DataRow` で応答する
/// ことを固定する。
#[test]
fn wire15_declare_fetch_close_over_simple_query() {
    let (core, _guard) = new_core_with_rows();
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine(&users_path, core);
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");

    send_simple_query(&mut stream, "BEGIN");
    assert_eq!(read_command_complete(&mut stream), "BEGIN");
    read_ready_for_query(&mut stream);

    send_simple_query(
        &mut stream,
        "DECLARE c CURSOR FOR SELECT id FROM docs LIMIT 100",
    );
    assert_eq!(read_command_complete(&mut stream), "DECLARE CURSOR");
    read_ready_for_query(&mut stream);

    let mut fetched_ids: Vec<String> = Vec::new();
    loop {
        send_simple_query(&mut stream, "FETCH 2 FROM c");
        let columns = read_row_description(&mut stream);
        assert_eq!(columns, vec!["id"]);
        let mut page_rows = Vec::new();
        // このページの行数はタグの数値部分から分かるが、先に `CommandComplete`
        // を読むと `DataRow` と混同するため、`DataRow` を上限 2 件まで読み、
        // 3 件目の読み取りを試みる代わりにタグを直接読む（`read_command_complete`
        // は内部で `C` メッセージのみを期待するため、`DataRow` が尽きた時点で
        // 呼び出す）。
        for _ in 0..2 {
            match peek_message_type(&mut stream) {
                b'D' => page_rows.push(read_data_row(&mut stream)),
                b'C' => break,
                other => panic!("unexpected message type: {other}"),
            }
        }
        let tag = read_command_complete(&mut stream);
        read_ready_for_query(&mut stream);
        assert_eq!(tag, format!("FETCH {}", page_rows.len()));
        if page_rows.is_empty() {
            break;
        }
        for row in page_rows {
            fetched_ids.push(row[0].clone().expect("id is not null"));
        }
    }
    fetched_ids.sort();
    assert_eq!(fetched_ids, vec!["1", "2", "3", "4", "5"]);

    send_simple_query(&mut stream, "CLOSE c");
    assert_eq!(read_command_complete(&mut stream), "CLOSE CURSOR");
    read_ready_for_query(&mut stream);

    send_simple_query(&mut stream, "COMMIT");
    assert_eq!(read_command_complete(&mut stream), "COMMIT");
    read_ready_for_query(&mut stream);
}

/// トランザクション外の `DECLARE` は `25P01`、`FETCH`／`CLOSE` は `34000`。
/// エラー後も接続は維持される（簡易クエリのエラー契約）。
#[test]
fn wire15_cursor_statements_outside_transaction_are_rejected() {
    let (core, _guard) = new_core_with_rows();
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine(&users_path, core);
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");

    send_simple_query(
        &mut stream,
        "DECLARE c CURSOR FOR SELECT id FROM docs LIMIT 1",
    );
    expect_error_response_with_sqlstate(&mut stream, "25P01");
    read_ready_for_query(&mut stream);

    send_simple_query(&mut stream, "FETCH 1 FROM c");
    expect_error_response_with_sqlstate(&mut stream, "34000");
    read_ready_for_query(&mut stream);

    send_simple_query(&mut stream, "CLOSE c");
    expect_error_response_with_sqlstate(&mut stream, "34000");
    read_ready_for_query(&mut stream);

    // 接続が維持されていることを確認する（簡易クエリの通常応答が返る）。
    send_simple_query(&mut stream, "SELECT id FROM docs LIMIT 1");
    let _ = read_row_description(&mut stream);
    let _ = read_data_row(&mut stream);
    assert_eq!(read_command_complete(&mut stream), "SELECT 1");
    read_ready_for_query(&mut stream);
}

/// wire 経由: トランザクション外の
/// `DECLARE` は、内側 SELECT が存在しないテーブルを指していても `25P01` を
/// 返す（テーブル存在確認〔`UndefinedTable`〕がトランザクション状態の判定
/// より先に走ってはならない）。
#[test]
fn wire15_declare_outside_transaction_against_missing_table_is_25p01() {
    let (core, _guard) = new_core_with_rows();
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine(&users_path, core);
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");

    send_simple_query(
        &mut stream,
        "DECLARE c CURSOR FOR SELECT id FROM missing_table LIMIT 1",
    );
    expect_error_response_with_sqlstate(&mut stream, "25P01");
    read_ready_for_query(&mut stream);
}

/// ベクトル順位付けの検索 `SELECT`（`ORDER BY <=>`）を `DECLARE` の内側として
/// 指定すると `42601`。`Active` なトランザクションは `Failed` へ遷移する。
#[test]
fn wire15_declare_rejects_vector_ranking_select_and_fails_transaction() {
    let (core, _guard) = new_core_with_rows();
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine(&users_path, core);
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");

    send_simple_query(&mut stream, "BEGIN");
    assert_eq!(read_command_complete(&mut stream), "BEGIN");
    read_ready_for_query(&mut stream);

    send_simple_query(
        &mut stream,
        "DECLARE c CURSOR FOR SELECT id FROM docs ORDER BY embedding <=> '[1.0,0.0,0.0]' LIMIT 1",
    );
    expect_error_response_with_sqlstate(&mut stream, "42601");
    // `Failed` へ遷移しているため `ReadyForQuery` の状態バイトは `'E'`。
    assert_eq!(read_ready_for_query_status(&mut stream), b'E');

    send_simple_query(&mut stream, "FETCH 1 FROM c");
    expect_error_response_with_sqlstate(&mut stream, "25P02");
    read_ready_for_query(&mut stream);

    send_simple_query(&mut stream, "ROLLBACK");
    assert_eq!(read_command_complete(&mut stream), "ROLLBACK");
    read_ready_for_query(&mut stream);
}

/// `FETCH NEXT`・`FETCH n IN`・`FETCH FORWARD n`（末尾 `;` 付きの単独送信）が
/// 単純問い合わせで受理され、行が重複・欠落なく進むこと。指定なし（NO SCROLL）のカーソルへの
/// `PRIOR` は `55000` で Tx が `Failed`（`'E'`）になる（Issue #3173・#3335・WIRE-15・WIRE-27）。
#[test]
fn wire15_fetch_next_in_and_forward_over_simple_query() {
    let (core, _guard) = new_core_with_rows();
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine(&users_path, core);
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");

    simple_ok(&mut stream, "BEGIN;", "BEGIN");
    simple_ok(
        &mut stream,
        "DECLARE c CURSOR FOR SELECT id FROM docs LIMIT 100;",
        "DECLARE CURSOR",
    );

    let mut ids: Vec<String> = Vec::new();
    for (sql, expected_tag) in [
        ("FETCH NEXT FROM c;", "FETCH 1"),
        ("FETCH 1 IN c;", "FETCH 1"),
        ("FETCH FORWARD 3 FROM c;", "FETCH 3"),
        ("FETCH NEXT FROM c;", "FETCH 0"),
    ] {
        send_simple_query(&mut stream, sql);
        let (page, tag) = read_fetch_page(&mut stream);
        assert_eq!(tag, expected_tag, "{sql}");
        ids.extend(page);
    }
    let mut sorted = ids.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted, vec!["1", "2", "3", "4", "5"], "no dup or gap");
    assert_eq!(ids.len(), 5);

    send_simple_query(&mut stream, "FETCH PRIOR FROM c;");
    expect_error_response_with_sqlstate(&mut stream, "55000");
    assert_eq!(read_ready_for_query_status(&mut stream), b'E');

    send_simple_query(&mut stream, "ROLLBACK");
    assert_eq!(read_command_complete(&mut stream), "ROLLBACK");
    read_ready_for_query(&mut stream);
}

/// `FETCH ALL`／`FETCH FORWARD ALL`（末尾 `;` 付きの単独送信）が単純問い合わせで受理され、
/// 残り全行がタグ `FETCH n`（実際の行数）で返り、続く `FETCH ALL` は `FETCH 0`
/// （Issue #3174・WIRE-15）。指定なし（NO SCROLL）のカーソルへの `BACKWARD ALL` は `55000` で
/// Tx が `Failed`（`'E'`）になる（Issue #3335・WIRE-27）。
#[test]
fn wire15_fetch_all_over_simple_query() {
    let (core, _guard) = new_core_with_rows();
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine(&users_path, core);
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");

    simple_ok(&mut stream, "BEGIN;", "BEGIN");
    simple_ok(
        &mut stream,
        "DECLARE c CURSOR FOR SELECT id FROM docs LIMIT 100;",
        "DECLARE CURSOR",
    );

    let mut ids: Vec<String> = Vec::new();
    for (sql, expected_tag) in [
        ("FETCH 1 FROM c;", "FETCH 1"),
        ("FETCH ALL FROM c;", "FETCH 4"),
        ("FETCH FORWARD ALL IN c;", "FETCH 0"),
    ] {
        send_simple_query(&mut stream, sql);
        let (page, tag) = read_fetch_page(&mut stream);
        assert_eq!(tag, expected_tag, "{sql}");
        ids.extend(page);
    }
    let mut sorted = ids.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted, vec!["1", "2", "3", "4", "5"], "no dup or gap");
    assert_eq!(ids.len(), 5);

    send_simple_query(&mut stream, "FETCH BACKWARD ALL FROM c;");
    expect_error_response_with_sqlstate(&mut stream, "55000");
    assert_eq!(read_ready_for_query_status(&mut stream), b'E');

    send_simple_query(&mut stream, "ROLLBACK");
    assert_eq!(read_command_complete(&mut stream), "ROLLBACK");
    read_ready_for_query(&mut stream);
}

/// RLS: 他テナントのカーソル名は不在と同一の応答（`34000`）になり、存在情報を
/// 漏らさない。
#[test]
fn wire15_cursor_names_do_not_leak_across_tenants() {
    let (core, _guard) = new_core_with_rows();
    let users_path = write_user_store_file(&[
        ("alice", "tenant-a", "correct-horse"),
        ("bob", "tenant-b", "battery-staple"),
    ]);
    let addr = spawn_server_with_engine(&users_path, Arc::clone(&core));

    let mut alice = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    send_simple_query(&mut alice, "BEGIN");
    assert_eq!(read_command_complete(&mut alice), "BEGIN");
    read_ready_for_query(&mut alice);
    send_simple_query(
        &mut alice,
        "DECLARE c CURSOR FOR SELECT id FROM docs LIMIT 10",
    );
    assert_eq!(read_command_complete(&mut alice), "DECLARE CURSOR");
    read_ready_for_query(&mut alice);

    let mut bob = authenticate_to_ready_for_query(addr, "bob", "battery-staple");
    send_simple_query(&mut bob, "BEGIN");
    assert_eq!(read_command_complete(&mut bob), "BEGIN");
    read_ready_for_query(&mut bob);
    send_simple_query(&mut bob, "FETCH 1 FROM c");
    expect_error_response_with_sqlstate(&mut bob, "34000");
    read_ready_for_query(&mut bob);
    send_simple_query(&mut bob, "ROLLBACK");
    assert_eq!(read_command_complete(&mut bob), "ROLLBACK");
    read_ready_for_query(&mut bob);
}

// ---------------------------------------------------------------------------
// Issue #1178: FETCH 件数の範囲境界（`MAX_SEARCH_K` = 10 000）と、他セッションの
// 書き込みに対する行集合の不変（TABLE-3）。
// ---------------------------------------------------------------------------

fn simple_ok(stream: &mut std::net::TcpStream, sql: &str, expected_tag: &str) {
    send_simple_query(stream, sql);
    assert_eq!(read_command_complete(stream), expected_tag);
    read_ready_for_query(stream);
}

/// `BEGIN` → `DECLARE c`（全行対象）まで進める。
fn begin_and_declare(stream: &mut std::net::TcpStream) {
    simple_ok(stream, "BEGIN", "BEGIN");
    simple_ok(
        stream,
        "DECLARE c CURSOR FOR SELECT id FROM docs LIMIT 100",
        "DECLARE CURSOR",
    );
}

/// `FETCH` の 1 ページ分の行を読み、`(行, タグ)` を返す（`RowDescription` から
/// `CommandComplete`、`ReadyForQuery` まで消費する）。
fn read_fetch_page(stream: &mut std::net::TcpStream) -> (Vec<String>, String) {
    let _ = read_row_description(stream);
    let mut ids = Vec::new();
    while peek_message_type(stream) == b'D' {
        let row = read_data_row(stream);
        ids.push(row[0].clone().expect("id is not null"));
    }
    let tag = read_command_complete(stream);
    let status = read_ready_for_query_status(stream);
    assert_eq!(status, b'T', "transaction must remain Active after FETCH");
    (ids, tag)
}

/// `FETCH n` が範囲外（`22000`）で失敗し、先に行が送られないこと、および
/// トランザクションが `Failed`（`'E'`）へ遷移することを確認して `ROLLBACK` する。
fn assert_fetch_rejected_with_22000(fetch_sql: &str) {
    let (core, _guard) = new_core_with_rows();
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine(&users_path, core);
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    begin_and_declare(&mut stream);

    send_simple_query(&mut stream, fetch_sql);
    // RowDescription／DataRow が先に届かず、最初のメッセージが ErrorResponse。
    assert_eq!(peek_message_type(&mut stream), b'E');
    expect_error_response_with_sqlstate(&mut stream, "22000");
    assert_eq!(read_ready_for_query_status(&mut stream), b'E');

    send_simple_query(&mut stream, "ROLLBACK");
    assert_eq!(read_command_complete(&mut stream), "ROLLBACK");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
}

/// 上限ちょうど（10 000）は受理され、10 001 は `22000`。公開 API の
/// `validate_search_limit` を定数ずれのオラクルとして併用する。
#[test]
fn wire15_fetch_count_boundary_matches_max_search_k() {
    assert!(engine::sql::parser::validate_search_limit(10_000).is_ok());
    let err = engine::sql::parser::validate_search_limit(10_001).expect_err("over limit");
    assert_eq!(err.wire_code(), "22000");

    let (core, _guard) = new_core_with_rows();
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine(&users_path, core);
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    begin_and_declare(&mut stream);

    send_simple_query(&mut stream, "FETCH 10000 FROM c");
    let (ids, tag) = read_fetch_page(&mut stream);
    assert_eq!(ids.len(), 5);
    assert_eq!(tag, "FETCH 5");

    simple_ok(&mut stream, "COMMIT", "COMMIT");
}

#[test]
fn wire15_fetch_count_over_max_search_k_is_22000_and_fails_transaction() {
    assert_fetch_rejected_with_22000("FETCH 10001 FROM c");
}

/// `u32` の最大値でも範囲検証（`22000`）に到達する。
#[test]
fn wire15_fetch_count_u32_max_is_22000() {
    assert_fetch_rejected_with_22000("FETCH 4294967295 FROM c");
}

/// `u32` を超える値の分類は `SELECT ... LIMIT` と同一（SQL-15 との一致）。
/// 具体的な SQLSTATE は固定せず、両者が一致することだけを固定する。
#[test]
fn wire15_fetch_count_beyond_u32_matches_select_limit_parity() {
    fn sqlstate_of_error(stream: &mut std::net::TcpStream) -> String {
        let (ty, body) = read_message(stream);
        assert_eq!(ty, b'E', "expected ErrorResponse");
        // ErrorResponse は `<field type byte><cstring>` の列。`C` が SQLSTATE。
        let mut rest: &[u8] = &body;
        while let Some((&field, tail)) = rest.split_first() {
            if field == 0 {
                break;
            }
            let end = tail.iter().position(|&b| b == 0).expect("nul-terminated");
            let (value, next) = tail.split_at(end);
            if field == b'C' {
                return String::from_utf8_lossy(value).into_owned();
            }
            rest = &next[1..];
        }
        panic!("SQLSTATE field missing");
    }

    let (core, _guard) = new_core_with_rows();
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine(&users_path, core);
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");

    send_simple_query(&mut stream, "SELECT id FROM docs LIMIT 4294967296");
    let select_code = sqlstate_of_error(&mut stream);
    read_ready_for_query(&mut stream);

    begin_and_declare(&mut stream);
    send_simple_query(&mut stream, "FETCH 4294967296 FROM c");
    let fetch_code = sqlstate_of_error(&mut stream);
    assert_eq!(read_ready_for_query_status(&mut stream), b'E');

    assert_eq!(fetch_code, select_code);
}

/// 拡張クエリの Parse 時点でも同じ範囲検証が働く（カーソル不要）。
#[test]
fn wire15_fetch_count_over_max_search_k_via_extended_parse_is_22000() {
    let (core, _guard) = new_core_with_rows();
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine(&users_path, core);
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");

    send_length_prefixed_message(&mut stream, b'P', &parse_body("", "FETCH 10001 FROM c", 0));
    expect_error_response_with_sqlstate(&mut stream, "22000");
    send_length_prefixed_message(&mut stream, b'S', b"");
    let (ty, _) = read_message(&mut stream);
    assert_eq!(ty, b'Z', "ReadyForQuery expected after Sync");
}

fn insert_row_sql(id: u64, op: &str) -> String {
    format!(
        "INSERT INTO docs (id, embedding, lang) VALUES ({id}, '[0.1,0.2,0.3]', 'ja') USING OPERATION_ID '{op}'"
    )
}

/// 読み取りだけの明示トランザクションは単一ライタの permit を取らない（Issue #2400）ため、
/// 他セッション（同一テナント・別テナントとも）の書き込みは待たされず成功する。カーソルの
/// 行集合は DECLARE 時点で確定しており、他接続の commit の影響を受けない。`COMMIT` 後の
/// 新しいトランザクションで初めて他接続の行が見える。待機の有無は実時間の閾値ではなく
/// 「INSERT が `55P03` にならず成功タグで返る」ことで判定する（Issue #3152）。
#[test]
fn wire15_cursor_row_set_is_unaffected_by_other_session_write_during_fetch() {
    let (core, _guard) =
        new_core_with_rows_and_write_lock_wait(Some(std::time::Duration::from_millis(300)));
    let users_path = write_user_store_file(&[
        ("alice", "tenant-a", "correct-horse"),
        ("alice2", "tenant-a", "correct-horse"),
        ("bob", "tenant-b", "battery-staple"),
    ]);
    let addr = spawn_server_with_engine(&users_path, core);

    let mut a = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    begin_and_declare(&mut a);
    send_simple_query(&mut a, "FETCH 2 FROM c");
    let (mut seen, tag) = read_fetch_page(&mut a);
    assert_eq!(tag, "FETCH 2");

    // 同一テナント・別テナントの他接続の書き込みは writer を待たずに成功する（AC1）。
    let mut b = authenticate_to_ready_for_query(addr, "alice2", "correct-horse");
    let mut c = authenticate_to_ready_for_query(addr, "bob", "battery-staple");
    for (stream, id, op) in [(&mut b, 99u64, "op-1178-b"), (&mut c, 98u64, "op-1178-c")] {
        // 待たされたかは実時間ではなく応答の種別で判定する（Issue #3152）。a は idle で
        // permit を手放す契機が無いため、退行時の INSERT は必ず `write_lock_wait` を超えて
        // `55P03` の ErrorResponse になる。空いているゲートは負荷に関係なく即時取得される。
        send_simple_query(stream, &insert_row_sql(id, op));
        assert_eq!(
            peek_message_type(stream),
            b'C',
            "write must not wait for a read-only explicit transaction \
             (an ErrorResponse such as 55P03 means it waited for the writer gate)"
        );
        assert_eq!(read_command_complete(stream), "INSERT 0 1");
        read_ready_for_query(stream);
    }

    // 残りのカーソル行は元の集合の残りだけ（他セッションの行を含まない）。
    send_simple_query(&mut a, "FETCH 100 FROM c");
    let (rest, tag) = read_fetch_page(&mut a);
    assert_eq!(tag, "FETCH 3");
    seen.extend(rest);
    seen.sort();
    assert_eq!(seen, vec!["1", "2", "3", "4", "5"]);

    simple_ok(&mut a, "COMMIT", "COMMIT");

    // 新しい明示トランザクションのスナップショットでは commit 済みの行が見える。
    begin_and_declare(&mut a);
    send_simple_query(&mut a, "FETCH 100 FROM c");
    let (mut all, tag) = read_fetch_page(&mut a);
    // 別テナントの行（98）は RLS で見えない。同一テナントの行（99）だけが見える。
    assert_eq!(tag, "FETCH 6");
    all.sort();
    assert_eq!(all, vec!["1", "2", "3", "4", "5", "99"]);
    simple_ok(&mut a, "COMMIT", "COMMIT");
}

fn insert_into_sql(table: &str, id: u64, op: &str) -> String {
    format!(
        "INSERT INTO {table} (id, embedding, lang) VALUES ({id}, '[0.1,0.2,0.3]', 'ja') USING OPERATION_ID '{op}'"
    )
}

/// `FETCH 100 FROM <cursor>` を発行して、行 ID（整列済み）とタグを返す。
fn fetch_all(stream: &mut std::net::TcpStream, cursor: &str) -> (Vec<String>, String) {
    send_simple_query(stream, &format!("FETCH 100 FROM {cursor}"));
    let (mut ids, tag) = read_fetch_page(stream);
    ids.sort();
    (ids, tag)
}

/// WIRE-15 改訂注記・SQL-19・SQL-31・Issue #2411: 読み取りだけの区間（writer 取得前）に
/// 宣言したカーソルは `BEGIN` 時点の行集合で確定し、`BEGIN` 後・`DECLARE` 前に他接続が commit した
/// 行を含まない。
#[test]
fn wire15_cursor_declared_before_writer_reads_begin_snapshot() {
    let (core, _guard) = new_core_with_rows();
    let users_path = write_user_store_file(&[
        ("alice", "tenant-a", "correct-horse"),
        ("alice2", "tenant-a", "correct-horse"),
    ]);
    let addr = spawn_server_with_engine(&users_path, core);
    let mut a = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    let mut b = authenticate_to_ready_for_query(addr, "alice2", "correct-horse");

    simple_ok(&mut a, "BEGIN", "BEGIN");
    simple_ok(&mut b, &insert_row_sql(99, "op-2411-w1"), "INSERT 0 1");
    simple_ok(
        &mut a,
        "DECLARE c CURSOR FOR SELECT id FROM docs LIMIT 100",
        "DECLARE CURSOR",
    );
    let (ids, tag) = fetch_all(&mut a, "c");
    assert_eq!(tag, "FETCH 5");
    assert_eq!(ids, vec!["1", "2", "3", "4", "5"]);
    simple_ok(&mut a, "COMMIT", "COMMIT");

    begin_and_declare(&mut a);
    let (ids, _) = fetch_all(&mut a, "c");
    assert_eq!(ids, vec!["1", "2", "3", "4", "5", "99"]);
    simple_ok(&mut a, "COMMIT", "COMMIT");
}

/// WIRE-15・SQL-19・SQL-31・Issue #2411: writer 取得後に宣言したカーソルは取得時点の最新の確定状態
/// （他接続の commit）に自トランザクションの未 commit 変更を加えた行集合で確定し、他テナントの
/// 行は含まない。
#[test]
fn wire15_cursor_declared_after_writer_reads_acquire_time_snapshot() {
    let (core, _guard) = new_core_with_rows();
    let users_path = write_user_store_file(&[
        ("alice", "tenant-a", "correct-horse"),
        ("alice2", "tenant-a", "correct-horse"),
        ("bob", "tenant-b", "battery-staple"),
    ]);
    let addr = spawn_server_with_engine(&users_path, core);
    let mut a = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    let mut b = authenticate_to_ready_for_query(addr, "alice2", "correct-horse");
    let mut c = authenticate_to_ready_for_query(addr, "bob", "battery-staple");

    simple_ok(&mut a, "BEGIN", "BEGIN");
    simple_ok(&mut b, &insert_row_sql(99, "op-2411-w2-b"), "INSERT 0 1");
    simple_ok(&mut c, &insert_row_sql(98, "op-2411-w2-c"), "INSERT 0 1");
    // 取得前に docs を読んでいないため 40001 にならない。
    send_simple_query(&mut a, &insert_row_sql(50, "op-2411-w2-a"));
    assert_eq!(read_command_complete(&mut a), "INSERT 0 1");
    assert_eq!(read_ready_for_query_status(&mut a), b'T');
    simple_ok(
        &mut a,
        "DECLARE c CURSOR FOR SELECT id FROM docs LIMIT 100",
        "DECLARE CURSOR",
    );
    let (ids, tag) = fetch_all(&mut a, "c");
    assert_eq!(tag, "FETCH 7");
    assert_eq!(ids, vec!["1", "2", "3", "4", "5", "50", "99"]);
    simple_ok(&mut a, "COMMIT", "COMMIT");
}

/// WIRE-15・SQL-19・SQL-31・Issue #2411: 同一トランザクション内で、writer 取得前のカーソルは
/// `BEGIN` 時点のまま、取得後のカーソルは取得時点の状態を払い出す。
#[test]
fn wire15_cursors_split_around_writer_acquire_in_one_transaction() {
    let (core, _guard) = new_core_with_docs_and_notes();
    let users_path = write_user_store_file(&[
        ("alice", "tenant-a", "correct-horse"),
        ("alice2", "tenant-a", "correct-horse"),
    ]);
    let addr = spawn_server_with_engine(&users_path, core);
    let mut a = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    let mut b = authenticate_to_ready_for_query(addr, "alice2", "correct-horse");

    simple_ok(&mut a, "BEGIN", "BEGIN");
    simple_ok(
        &mut a,
        "DECLARE before CURSOR FOR SELECT id FROM docs LIMIT 100",
        "DECLARE CURSOR",
    );
    send_simple_query(&mut a, "FETCH 2 FROM before");
    let (mut seen, tag) = read_fetch_page(&mut a);
    assert_eq!(tag, "FETCH 2");

    simple_ok(
        &mut b,
        &insert_into_sql("notes", 77, "op-2411-w3-b"),
        "INSERT 0 1",
    );
    // writer を取得する（読み取り済みの docs には他接続の commit が無いので衝突しない）。
    simple_ok(&mut a, &insert_row_sql(50, "op-2411-w3-a"), "INSERT 0 1");

    let (rest, tag) = fetch_all(&mut a, "before");
    assert_eq!(tag, "FETCH 3");
    seen.extend(rest);
    seen.sort();
    assert_eq!(seen, vec!["1", "2", "3", "4", "5"]);

    simple_ok(
        &mut a,
        "DECLARE after_notes CURSOR FOR SELECT id FROM notes LIMIT 100",
        "DECLARE CURSOR",
    );
    simple_ok(
        &mut a,
        "DECLARE after_docs CURSOR FOR SELECT id FROM docs LIMIT 100",
        "DECLARE CURSOR",
    );
    assert_eq!(fetch_all(&mut a, "after_notes").0, vec!["77"]);
    assert_eq!(
        fetch_all(&mut a, "after_docs").0,
        vec!["1", "2", "3", "4", "5", "50"]
    );
    simple_ok(&mut a, "COMMIT", "COMMIT");
}
// --- DECLARE の内側 SELECT への JOIN（Issue #3175） ------------------------------

/// `docs`（tenant-a の id 1..=5）と `notes`（tenant-a の id 1..=2・tenant-b の id 1..=5。
/// 結合キーが衝突する他テナント行）を持つ `EngineCore`。
fn new_core_with_join_rows() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("wire15-cursor-join");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    for name in [TABLE, "notes"] {
        storage
            .create_table(&TableSchema::new(
                name,
                vec![
                    ColumnDef::new("embedding", ColumnType::Vector(3), false),
                    ColumnDef::new("lang", ColumnType::Text, false),
                ],
            ))
            .expect("create table");
    }
    // `Public` 行は全テナントから見える設計のため、他テナント分は `Private`（所有テナントのみ可視）で入れる。
    let seed =
        |tenant: &str, table: &str, ids: std::ops::RangeInclusive<u64>, visibility: Visibility| {
            let ctx =
                PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
                    .expect("valid tenant");
            for id in ids {
                let op_id = engine::recovery::required_op_id::OperationId::parse(&format!(
                    "seed-{tenant}-{table}-{id}"
                ))
                .expect("valid operation_id");
                engine::tenant::insert_typed_row(
                    &storage,
                    table,
                    &ctx,
                    id,
                    visibility,
                    &[
                        Value::Vector(vec![1.0, 0.0, 0.0]),
                        Value::Text(format!("{tenant}-{table}")),
                    ],
                    &op_id,
                )
                .expect("insert row");
            }
        };
    seed("tenant-a", TABLE, 1..=5, Visibility::Private);
    seed("tenant-a", "notes", 1..=2, Visibility::Private);
    seed("tenant-b", "notes", 1..=5, Visibility::Private);
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    (Arc::new(core), guard)
}

/// 簡易クエリで `DECLARE ... FOR SELECT ... JOIN ...;`（末尾 `;` 付きの単独送信）→ `FETCH NEXT IN`／
/// `FETCH FORWARD n`／`FETCH n` → `CLOSE` が通り、他テナントの行は結果に現れない。
#[test]
fn wire15_declare_join_fetch_close_over_simple_query_isolates_tenants() {
    let (core, _guard) = new_core_with_join_rows();
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine(&users_path, core);
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");

    send_simple_query(&mut stream, "BEGIN");
    assert_eq!(read_command_complete(&mut stream), "BEGIN");
    read_ready_for_query(&mut stream);

    send_simple_query(
        &mut stream,
        "DECLARE c CURSOR FOR SELECT d.id, n.lang FROM docs d JOIN notes n ON d.id = n.id LIMIT 100;",
    );
    assert_eq!(read_command_complete(&mut stream), "DECLARE CURSOR");
    read_ready_for_query(&mut stream);

    let mut rows: Vec<Vec<Option<String>>> = Vec::new();
    for (fetch, expect_rows) in [
        ("FETCH NEXT IN c;", 1usize),
        ("FETCH FORWARD 1 FROM c", 1),
        ("FETCH 10 FROM c", 0),
    ] {
        send_simple_query(&mut stream, fetch);
        let columns = read_row_description(&mut stream);
        assert_eq!(columns, vec!["id", "lang"]);
        let mut page = Vec::new();
        while peek_message_type(&mut stream) == b'D' {
            page.push(read_data_row(&mut stream));
        }
        let tag = read_command_complete(&mut stream);
        read_ready_for_query(&mut stream);
        assert_eq!(page.len(), expect_rows, "{fetch}");
        assert_eq!(tag, format!("FETCH {}", page.len()));
        rows.extend(page);
    }
    assert_eq!(rows.len(), 2);
    for row in &rows {
        assert_eq!(row[1].as_deref(), Some("tenant-a-notes"));
    }

    send_simple_query(&mut stream, "CLOSE c");
    assert_eq!(read_command_complete(&mut stream), "CLOSE CURSOR");
    read_ready_for_query(&mut stream);
    send_simple_query(&mut stream, "COMMIT");
    assert_eq!(read_command_complete(&mut stream), "COMMIT");
    read_ready_for_query(&mut stream);
}

// --- DECLARE の内側 SELECT への集合演算・CTE 入力の JOIN（Issue #3176） ----------

/// 簡易クエリで末尾 `;` 付きの `UNION ALL` と `WITH` ＋ JOIN の DECLARE を単独送信し、
/// `FETCH` → `CLOSE` が通る。他テナントの行（`notes` の tenant-b）は結果に現れない。
#[test]
fn wire15_declare_set_operation_and_cte_join_over_simple_query_isolates_tenants() {
    let (core, _guard) = new_core_with_join_rows();
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine(&users_path, core);
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");

    // (カーソル名, DECLARE 文, 期待行数)。tenant-a は docs 5 行・notes 2 行（tenant-b の notes 5 行は不可視）。
    let cases = [
        (
            "u",
            "DECLARE u CURSOR FOR SELECT id FROM docs UNION ALL SELECT id FROM notes;",
            7usize,
        ),
        (
            "j",
            "DECLARE j CURSOR FOR WITH w AS (SELECT id FROM docs LIMIT 10) \
             SELECT w.id, n.lang FROM w JOIN notes n ON w.id = n.id LIMIT 100;",
            2,
        ),
    ];
    for (name, declare, expect_rows) in cases {
        send_simple_query(&mut stream, "BEGIN");
        assert_eq!(read_command_complete(&mut stream), "BEGIN");
        read_ready_for_query(&mut stream);

        send_simple_query(&mut stream, declare);
        assert_eq!(
            read_command_complete(&mut stream),
            "DECLARE CURSOR",
            "{declare}"
        );
        read_ready_for_query(&mut stream);

        send_simple_query(&mut stream, &format!("FETCH 20 FROM {name}"));
        let columns = read_row_description(&mut stream);
        assert!(!columns.is_empty());
        let mut page = Vec::new();
        while peek_message_type(&mut stream) == b'D' {
            page.push(read_data_row(&mut stream));
        }
        let tag = read_command_complete(&mut stream);
        read_ready_for_query(&mut stream);
        assert_eq!(page.len(), expect_rows, "{declare}");
        assert_eq!(tag, format!("FETCH {}", page.len()));
        for row in &page {
            assert!(
                row.iter().flatten().all(|cell| !cell.contains("tenant-b")),
                "other tenant row leaked: {row:?}"
            );
        }

        send_simple_query(&mut stream, &format!("CLOSE {name}"));
        assert_eq!(read_command_complete(&mut stream), "CLOSE CURSOR");
        read_ready_for_query(&mut stream);
        send_simple_query(&mut stream, "COMMIT");
        assert_eq!(read_command_complete(&mut stream), "COMMIT");
        read_ready_for_query(&mut stream);
    }
}

// --- DECLARE の SCROLL／NO SCROLL・末尾 `;` の単独送信（Issue #3334・WIRE-27） ----

/// psql と同じく末尾 `;` 付きで 1 文ずつ送る `DECLARE c SCROLL CURSOR ...;` → `FETCH`
/// → `CLOSE` が通り、同じ形の `WITH HOLD` も受理されて COMMIT の後に `FETCH` できる。
#[test]
fn wire15_declare_scroll_cursor_with_trailing_semicolon_over_simple_query() {
    let (core, _guard) = new_core_with_rows();
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine(&users_path, core);
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");

    simple_ok(&mut stream, "BEGIN;", "BEGIN");
    simple_ok(
        &mut stream,
        "DECLARE c SCROLL CURSOR FOR SELECT id FROM docs LIMIT 100;",
        "DECLARE CURSOR",
    );
    send_simple_query(&mut stream, "FETCH 2 FROM c;");
    let (page, tag) = read_fetch_page(&mut stream);
    assert_eq!(page.len(), 2);
    assert_eq!(tag, "FETCH 2");
    simple_ok(&mut stream, "CLOSE c;", "CLOSE CURSOR");

    simple_ok(
        &mut stream,
        "DECLARE h CURSOR WITH HOLD FOR SELECT id FROM docs LIMIT 100;",
        "DECLARE CURSOR",
    );
    simple_ok(&mut stream, "COMMIT;", "COMMIT");
    send_simple_query(&mut stream, "FETCH 2 FROM h;");
    assert_eq!(read_idle_fetch_rows(&mut stream), 2);
}

// --- FETCH の向き（Issue #3335・WIRE-27） ----------------------------------------------

/// psql と同じく末尾 `;` 付きで単独送信した SCROLL カーソルの各向きが、PG と同じ行・
/// CommandComplete タグ（`FETCH n`。n は返した行数）で返る。
#[test]
fn wire27_fetch_directions_over_simple_query_on_scroll_cursor() {
    let (core, _guard) = new_core_with_rows();
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine(&users_path, core);
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");

    simple_ok(&mut stream, "BEGIN;", "BEGIN");
    simple_ok(
        &mut stream,
        "DECLARE c SCROLL CURSOR FOR SELECT id FROM docs LIMIT 100;",
        "DECLARE CURSOR",
    );
    // (文, 期待する id, 期待するタグ)。位置は先頭の前から始まる。
    let script: &[(&str, &[&str], &str)] = &[
        ("FETCH FIRST FROM c;", &["1"], "FETCH 1"),
        ("FETCH LAST FROM c;", &["5"], "FETCH 1"),
        ("FETCH PRIOR FROM c;", &["4"], "FETCH 1"),
        ("FETCH ABSOLUTE 2 FROM c;", &["2"], "FETCH 1"),
        ("FETCH RELATIVE 2 FROM c;", &["4"], "FETCH 1"),
        ("FETCH RELATIVE -3 FROM c;", &["1"], "FETCH 1"),
        ("FETCH 0 FROM c;", &["1"], "FETCH 1"),
        ("FETCH ABSOLUTE -2 FROM c;", &["4"], "FETCH 1"),
        ("FETCH BACKWARD 3 FROM c;", &["3", "2", "1"], "FETCH 3"),
        ("FETCH PRIOR FROM c;", &[], "FETCH 0"),
        ("FETCH NEXT FROM c;", &["1"], "FETCH 1"),
        ("FETCH BACKWARD ALL FROM c;", &[], "FETCH 0"),
        (
            "FETCH FORWARD ALL FROM c;",
            &["1", "2", "3", "4", "5"],
            "FETCH 5",
        ),
        (
            "FETCH BACKWARD ALL FROM c;",
            &["5", "4", "3", "2", "1"],
            "FETCH 5",
        ),
        ("FETCH ABSOLUTE 9 FROM c;", &[], "FETCH 0"),
        ("FETCH PRIOR FROM c;", &["5"], "FETCH 1"),
    ];
    for (sql, expect_ids, expect_tag) in script {
        send_simple_query(&mut stream, sql);
        let (page, tag) = read_fetch_page(&mut stream);
        assert_eq!(&tag, expect_tag, "{sql}");
        let want: Vec<String> = expect_ids.iter().map(|s| s.to_string()).collect();
        assert_eq!(page, want, "{sql}");
    }
    simple_ok(&mut stream, "CLOSE c;", "CLOSE CURSOR");
    simple_ok(&mut stream, "ROLLBACK;", "ROLLBACK");
}

/// NO SCROLL の逆方向は `55000`（Tx は `Failed`）、不在名は `34000`。
#[test]
fn wire27_fetch_backward_on_no_scroll_is_55000_and_unknown_name_is_34000() {
    let (core, _guard) = new_core_with_rows();
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine(&users_path, core);
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");

    simple_ok(&mut stream, "BEGIN;", "BEGIN");
    simple_ok(
        &mut stream,
        "DECLARE c NO SCROLL CURSOR FOR SELECT id FROM docs LIMIT 100;",
        "DECLARE CURSOR",
    );
    send_simple_query(&mut stream, "FETCH 2 FROM c;");
    let (_, tag) = read_fetch_page(&mut stream);
    assert_eq!(tag, "FETCH 2");
    send_simple_query(&mut stream, "FETCH PRIOR FROM c;");
    expect_error_response_with_sqlstate(&mut stream, "55000");
    assert_eq!(read_ready_for_query_status(&mut stream), b'E');
    simple_ok(&mut stream, "ROLLBACK;", "ROLLBACK");

    simple_ok(&mut stream, "BEGIN;", "BEGIN");
    send_simple_query(&mut stream, "FETCH LAST FROM missing_cursor;");
    expect_error_response_with_sqlstate(&mut stream, "34000");
    assert_eq!(read_ready_for_query_status(&mut stream), b'E');
    simple_ok(&mut stream, "ROLLBACK;", "ROLLBACK");
}
// --- MOVE（Issue #3336・WIRE-27） ----------------------------------------------------

/// psql と同じ末尾 `;` 付きの単独送信で、`MOVE` は行なしの CommandComplete `MOVE n` だけを返し
/// （`simple_ok` が RowDescription の不在も確かめる）、後続 `FETCH` が移動先の次から始まる。
/// 複数文メッセージ内でも `0A000` にならない（ReadOnly 分類の回帰）。
#[test]
fn wire27_move_over_simple_query_returns_tag_only_and_moves_position() {
    let (core, _guard) = new_core_with_rows();
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine(&users_path, core);
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");

    simple_ok(&mut stream, "BEGIN;", "BEGIN");
    simple_ok(
        &mut stream,
        "DECLARE c SCROLL CURSOR FOR SELECT id FROM docs LIMIT 100;",
        "DECLARE CURSOR",
    );
    simple_ok(&mut stream, "MOVE FORWARD 2 IN c;", "MOVE 2");
    send_simple_query(&mut stream, "FETCH NEXT FROM c;");
    let (page, tag) = read_fetch_page(&mut stream);
    assert_eq!((page, tag), (vec!["3".to_string()], "FETCH 1".to_string()));
    simple_ok(&mut stream, "MOVE BACKWARD 1 FROM c;", "MOVE 1");
    send_simple_query(&mut stream, "FETCH NEXT FROM c;");
    let (page, _) = read_fetch_page(&mut stream);
    assert_eq!(page, vec!["3".to_string()]);
    simple_ok(&mut stream, "MOVE ABSOLUTE 0 IN c;", "MOVE 0");
    send_simple_query(&mut stream, "FETCH NEXT FROM c;");
    let (page, _) = read_fetch_page(&mut stream);
    assert_eq!(page, vec!["1".to_string()]);

    // 複数文メッセージ（MOVE の後に MOVE）。2 つの CommandComplete が続く。
    send_simple_query(&mut stream, "MOVE ABSOLUTE 0 IN c; MOVE FORWARD 1 IN c;");
    assert_eq!(read_command_complete(&mut stream), "MOVE 0");
    assert_eq!(read_command_complete(&mut stream), "MOVE 1");
    read_ready_for_query(&mut stream);
    simple_ok(&mut stream, "ROLLBACK;", "ROLLBACK");
}

/// NO SCROLL の逆方向は `55000`（Tx は `Failed`）、不在名は `34000`。
#[test]
fn wire27_move_backward_on_no_scroll_is_55000_and_unknown_name_is_34000() {
    let (core, _guard) = new_core_with_rows();
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine(&users_path, core);
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");

    simple_ok(&mut stream, "BEGIN;", "BEGIN");
    simple_ok(
        &mut stream,
        "DECLARE c NO SCROLL CURSOR FOR SELECT id FROM docs LIMIT 100;",
        "DECLARE CURSOR",
    );
    simple_ok(&mut stream, "MOVE 2 FROM c;", "MOVE 2");
    send_simple_query(&mut stream, "MOVE BACKWARD 1 FROM c;");
    expect_error_response_with_sqlstate(&mut stream, "55000");
    assert_eq!(read_ready_for_query_status(&mut stream), b'E');
    simple_ok(&mut stream, "ROLLBACK;", "ROLLBACK");

    simple_ok(&mut stream, "BEGIN;", "BEGIN");
    send_simple_query(&mut stream, "MOVE NEXT FROM missing_cursor;");
    expect_error_response_with_sqlstate(&mut stream, "34000");
    assert_eq!(read_ready_for_query_status(&mut stream), b'E');
    simple_ok(&mut stream, "ROLLBACK;", "ROLLBACK");
}
// --- FROM／IN を省いた FETCH／MOVE（Issue #3556・WIRE-27・WIRE-15） -----------------------

/// psql と同じ末尾 `;` 付きの単独送信で、`FROM`／`IN` を省いた各形が `FROM` 付きと同じ行・タグで返る。
/// 構文として拒否する形は `42601`（ReadyForQuery は `E`）、不在名は `34000`。
#[test]
fn wire27_fetch_and_move_without_from_or_in_over_simple_query() {
    let (core, _guard) = new_core_with_rows();
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine(&users_path, core);
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");

    simple_ok(&mut stream, "BEGIN;", "BEGIN");
    simple_ok(
        &mut stream,
        "DECLARE c SCROLL CURSOR FOR SELECT id FROM docs LIMIT 100;",
        "DECLARE CURSOR",
    );
    let script: &[(&str, &[&str], &str)] = &[
        ("FETCH c;", &["1"], "FETCH 1"),
        ("FETCH NEXT c;", &["2"], "FETCH 1"),
        ("FETCH 2 c;", &["3", "4"], "FETCH 2"),
        ("FETCH PRIOR c;", &["3"], "FETCH 1"),
        ("FETCH FORWARD 1 c;", &["4"], "FETCH 1"),
        ("FETCH BACKWARD c;", &["3"], "FETCH 1"),
        ("FETCH FIRST c;", &["1"], "FETCH 1"),
        ("FETCH LAST c;", &["5"], "FETCH 1"),
        ("FETCH ABSOLUTE 2 c;", &["2"], "FETCH 1"),
        ("FETCH RELATIVE 1 c;", &["3"], "FETCH 1"),
        ("FETCH BACKWARD ALL c;", &["2", "1"], "FETCH 2"),
        ("FETCH ALL c;", &["1", "2", "3", "4", "5"], "FETCH 5"),
    ];
    for (sql, expect_ids, expect_tag) in script {
        send_simple_query(&mut stream, sql);
        let (page, tag) = read_fetch_page(&mut stream);
        assert_eq!(&tag, expect_tag, "{sql}");
        let want: Vec<String> = expect_ids.iter().map(|s| s.to_string()).collect();
        assert_eq!(page, want, "{sql}");
    }
    simple_ok(&mut stream, "MOVE ABSOLUTE 0 c;", "MOVE 0");
    simple_ok(&mut stream, "MOVE c;", "MOVE 1");
    simple_ok(&mut stream, "MOVE ALL c;", "MOVE 4");
    simple_ok(&mut stream, "ROLLBACK;", "ROLLBACK");

    for (sql, code) in [
        ("FETCH ALL;", "42601"),
        ("FETCH NEXT IN;", "42601"),
        ("FETCH missing_cursor;", "34000"),
        ("MOVE missing_cursor;", "34000"),
    ] {
        simple_ok(&mut stream, "BEGIN;", "BEGIN");
        send_simple_query(&mut stream, sql);
        expect_error_response_with_sqlstate(&mut stream, code);
        assert_eq!(read_ready_for_query_status(&mut stream), b'E', "{sql}");
        simple_ok(&mut stream, "ROLLBACK;", "ROLLBACK");
    }
}

/// 省略形でも他テナントのカーソルは見えず、不在名と同じ `34000` になる。
#[test]
fn wire27_fetch_and_move_without_from_or_in_do_not_cross_tenants() {
    let (core, _guard) = new_core_with_rows();
    let users_path = write_user_store_file(&[
        ("alice", "tenant-a", "correct-horse"),
        ("bob", "tenant-b", "battery-staple"),
    ]);
    let addr = spawn_server_with_engine(&users_path, Arc::clone(&core));
    let mut alice = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    simple_ok(&mut alice, "BEGIN;", "BEGIN");
    simple_ok(
        &mut alice,
        "DECLARE c SCROLL CURSOR FOR SELECT id FROM docs LIMIT 100;",
        "DECLARE CURSOR",
    );
    let mut bob = authenticate_to_ready_for_query(addr, "bob", "battery-staple");
    for sql in ["FETCH c;", "FETCH LAST c;", "MOVE c;", "MOVE ALL c;"] {
        simple_ok(&mut bob, "BEGIN;", "BEGIN");
        send_simple_query(&mut bob, sql);
        expect_error_response_with_sqlstate(&mut bob, "34000");
        assert_eq!(read_ready_for_query_status(&mut bob), b'E', "{sql}");
        simple_ok(&mut bob, "ROLLBACK;", "ROLLBACK");
    }
    simple_ok(&mut alice, "ROLLBACK;", "ROLLBACK");
}

// --- 3 テナントの越境・NO SCROLL の境界・savepoint（Issue #3337・WIRE-27・WIRE-15） --------

/// 3 テナントの行（id の範囲・`lang` の印・行数を分ける）。他テナントへ見えない可視性で入れる。
const THREE_TENANTS: [(&str, &[u64], &str); 3] = [
    ("tenant-a", &[1, 2, 3], "ta"),
    ("tenant-b", &[101, 102, 103, 104, 105], "tb"),
    ("tenant-c", &[201, 202, 203, 204, 205, 206, 207], "tc"),
];

fn new_core_with_three_tenants() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("wire15-cursor-3tenants");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            TABLE,
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(3), false),
                ColumnDef::new("lang", ColumnType::Text, false),
            ],
        ))
        .expect("create table");
    for (tenant, ids, mark) in THREE_TENANTS {
        let ctx =
            PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
                .expect("valid tenant");
        for id in ids {
            let op_id =
                engine::recovery::required_op_id::OperationId::parse(&format!("seed-{mark}-{id}"))
                    .expect("valid operation_id");
            engine::tenant::insert_typed_row(
                &storage,
                TABLE,
                &ctx,
                *id,
                Visibility::Private,
                &[
                    Value::Vector(vec![1.0, 0.0, 0.0]),
                    Value::Text(mark.to_string()),
                ],
                &op_id,
            )
            .expect("insert row");
        }
    }
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    (Arc::new(core), guard)
}

/// `(id, lang)` の 2 列を読む `FETCH` の 1 ページ（`RowDescription` から `ReadyForQuery` まで）。
fn read_id_lang_page(stream: &mut std::net::TcpStream) -> (Vec<(String, String)>, String) {
    let _ = read_row_description(stream);
    let mut rows = Vec::new();
    while peek_message_type(stream) == b'D' {
        let row = read_data_row(stream);
        rows.push((
            row[0].clone().expect("id is not null"),
            row[1].clone().expect("lang is not null"),
        ));
    }
    let tag = read_command_complete(stream);
    assert_eq!(read_ready_for_query_status(stream), b'T');
    (rows, tag)
}

/// 3 テナントが同名 `c` の SCROLL カーソルを同時に持ち、psql と同じ末尾 `;` 付きの単独送信で
/// 逆方向・`MOVE` を流しても、行・件数は自テナントの行だけで決まる（越境 0 件）。別接続は不在名と同じ `34000`。
#[test]
fn wire27_three_tenants_scroll_and_move_stay_inside_their_own_rows() {
    let (core, _guard) = new_core_with_three_tenants();
    let users_path = write_user_store_file(&[
        ("alice", "tenant-a", "correct-horse"),
        ("bob", "tenant-b", "battery-staple"),
        ("carol", "tenant-c", "purple-monkey"),
    ]);
    let addr = spawn_server_with_engine(&users_path, Arc::clone(&core));
    let creds = [
        ("alice", "correct-horse"),
        ("bob", "battery-staple"),
        ("carol", "purple-monkey"),
    ];
    let mut streams: Vec<std::net::TcpStream> = creds
        .iter()
        .map(|(u, p)| authenticate_to_ready_for_query(addr, u, p))
        .collect();
    for stream in &mut streams {
        simple_ok(stream, "BEGIN;", "BEGIN");
        simple_ok(
            stream,
            "DECLARE c SCROLL CURSOR FOR SELECT id, lang FROM docs LIMIT 100;",
            "DECLARE CURSOR",
        );
    }
    // 3 接続を交互に進める。
    for (i, (_, ids, mark)) in THREE_TENANTS.iter().enumerate() {
        let n = ids.len();
        let last = ids[n - 1].to_string();
        let stream = &mut streams[i];
        send_simple_query(stream, "FETCH LAST FROM c;");
        let (rows, tag) = read_id_lang_page(stream);
        assert_eq!(rows, vec![(last, mark.to_string())], "tenant {i}");
        assert_eq!(tag, "FETCH 1");
        simple_ok(
            stream,
            "MOVE BACKWARD ALL IN c;",
            &format!("MOVE {}", n - 1),
        );
        send_simple_query(stream, "FETCH FORWARD ALL FROM c;");
        let (rows, tag) = read_id_lang_page(stream);
        assert_eq!(tag, format!("FETCH {n}"), "tenant {i}");
        let got: Vec<String> = rows.iter().map(|r| r.0.clone()).collect();
        let want: Vec<String> = ids.iter().map(u64::to_string).collect();
        assert_eq!(got, want, "tenant {i}");
        assert!(
            rows.iter().all(|r| r.1 == *mark),
            "tenant {i} saw a foreign mark"
        );
    }
    // カーソルを持たない別接続（alice の 2 本目）は不在名と同じ 34000（存在情報を漏らさない）。
    let mut other = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    simple_ok(&mut other, "BEGIN;", "BEGIN");
    send_simple_query(&mut other, "FETCH LAST FROM c;");
    expect_error_response_with_sqlstate(&mut other, "34000");
    assert_eq!(read_ready_for_query_status(&mut other), b'E');
    simple_ok(&mut other, "ROLLBACK;", "ROLLBACK");
    for stream in &mut streams {
        simple_ok(stream, "ROLLBACK;", "ROLLBACK");
    }
}

/// PG17 実測に合わせて新たに受理される NO SCROLL の形（psql の末尾 `;` 付き単独送信）。
/// 行の上の `MOVE 0`／`MOVE BACKWARD 0` は `MOVE 1` で位置は不変、末尾の後からの `ABSOLUTE N+2` 以上は
/// 0 行で受理され Tx は `T` のまま。`ABSOLUTE N+1` 以下は `55000`（`E`）。
#[test]
fn wire27_no_scroll_boundary_forms_follow_pg17_over_simple_query() {
    let (core, _guard) = new_core_with_rows();
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine(&users_path, core);
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");

    simple_ok(&mut stream, "BEGIN;", "BEGIN");
    simple_ok(
        &mut stream,
        "DECLARE c NO SCROLL CURSOR FOR SELECT id FROM docs LIMIT 100;",
        "DECLARE CURSOR",
    );
    send_simple_query(&mut stream, "FETCH 2 FROM c;");
    let (_, tag) = read_fetch_page(&mut stream);
    assert_eq!(tag, "FETCH 2");
    simple_ok(&mut stream, "MOVE 0 IN c;", "MOVE 1");
    simple_ok(&mut stream, "MOVE BACKWARD 0 IN c;", "MOVE 1");
    send_simple_query(&mut stream, "FETCH NEXT FROM c;");
    let (page, _) = read_fetch_page(&mut stream);
    assert_eq!(page, vec!["3".to_string()]);

    send_simple_query(&mut stream, "FETCH ALL FROM c;");
    let (_, tag) = read_fetch_page(&mut stream);
    assert_eq!(tag, "FETCH 2");
    send_simple_query(&mut stream, "FETCH ABSOLUTE 7 FROM c;");
    let (page, tag) = read_fetch_page(&mut stream);
    assert_eq!((page.len(), tag.as_str()), (0, "FETCH 0"));
    simple_ok(&mut stream, "MOVE ABSOLUTE 7 IN c;", "MOVE 0");

    send_simple_query(&mut stream, "FETCH ABSOLUTE 6 FROM c;");
    expect_error_response_with_sqlstate(&mut stream, "55000");
    assert_eq!(read_ready_for_query_status(&mut stream), b'E');
    simple_ok(&mut stream, "ROLLBACK;", "ROLLBACK");
}

/// savepoint の整合（SQL-69 (5)・WIRE-27 (3) のポインタ）。前に宣言したカーソルの位置は `ROLLBACK TO` で
/// 戻らず、後に宣言したカーソルは閉じて `MOVE` が `34000`。
#[test]
fn wire27_rollback_to_keeps_older_scroll_cursor_and_closes_newer_one() {
    let (core, _guard) = new_core_with_rows();
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine(&users_path, core);
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");

    simple_ok(&mut stream, "BEGIN;", "BEGIN");
    simple_ok(
        &mut stream,
        "DECLARE c SCROLL CURSOR FOR SELECT id FROM docs LIMIT 100;",
        "DECLARE CURSOR",
    );
    simple_ok(&mut stream, "MOVE FORWARD 2 IN c;", "MOVE 2");
    simple_ok(&mut stream, "SAVEPOINT s;", "SAVEPOINT");
    send_simple_query(&mut stream, "FETCH LAST FROM c;");
    let (page, _) = read_fetch_page(&mut stream);
    assert_eq!(page, vec!["5".to_string()]);
    simple_ok(
        &mut stream,
        "DECLARE d SCROLL CURSOR FOR SELECT id FROM docs LIMIT 100;",
        "DECLARE CURSOR",
    );
    simple_ok(&mut stream, "ROLLBACK TO s;", "ROLLBACK");
    send_simple_query(&mut stream, "FETCH PRIOR FROM c;");
    let (page, _) = read_fetch_page(&mut stream);
    assert_eq!(page, vec!["4".to_string()]);
    send_simple_query(&mut stream, "MOVE FORWARD 1 IN d;");
    expect_error_response_with_sqlstate(&mut stream, "34000");
    assert_eq!(read_ready_for_query_status(&mut stream), b'E');
    simple_ok(&mut stream, "ROLLBACK;", "ROLLBACK");
}

/// 区切り語必須の拒否の ErrorResponse のメッセージは main と同じ（Issue #3556）。区切り語を省いても
/// 受理されない形（`ALL` の名前・余剰トークン）の文言が main と同じ。
#[test]
fn wire27_rejected_delimiter_forms_keep_main_error_messages() {
    let (core, _guard) = new_core_with_rows();
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine(&users_path, core);
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    for (sql, message) in [
        ("FETCH NEXT \"all\";", "expected FROM or IN"),
        ("MOVE FORWARD \"all\";", "expected FROM or IN"),
        ("FETCH NEXT c d;", "expected FROM or IN"),
    ] {
        simple_ok(&mut stream, "BEGIN;", "BEGIN");
        send_simple_query(&mut stream, sql);
        expect_error_response_with_sqlstate_and_message(&mut stream, "42601", message);
        assert_eq!(read_ready_for_query_status(&mut stream), b'E', "{sql}");
        simple_ok(&mut stream, "ROLLBACK;", "ROLLBACK");
    }
}

/// 二重引用符付きの語を含む区切り語なしの形が受理される（`FROM` を補った形と同じ結果）。
/// 存在しないカーソル名は `34000` で、他のカーソルの存在情報を漏らさない。
#[test]
fn wire27_quoted_omitted_delimiter_forms_are_accepted() {
    let (core, _guard) = new_core_with_rows();
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine(&users_path, core);
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    simple_ok(&mut stream, "BEGIN;", "BEGIN");
    simple_ok(
        &mut stream,
        "DECLARE c SCROLL CURSOR FOR SELECT id FROM docs LIMIT 100;",
        "DECLARE CURSOR",
    );
    simple_ok(&mut stream, "MOVE FORWARD \"c\";", "MOVE 1");
    send_simple_query(&mut stream, "FETCH \"next\" c;");
    read_row_description(&mut stream);
    assert_eq!(peek_message_type(&mut stream), b'D');
    read_data_row(&mut stream);
    assert_eq!(read_command_complete(&mut stream), "FETCH 1");
    read_ready_for_query(&mut stream);
    send_simple_query(&mut stream, "FETCH NEXT \"nope\";");
    expect_error_response_with_sqlstate(&mut stream, "34000");
    assert_eq!(read_ready_for_query_status(&mut stream), b'E');
}

// --- WITH HOLD の受理（Issue #4399・WIRE-27） ---------------------------------------------

/// 既定のサーバーは、Tx 外の `DECLARE ... WITH HOLD` を受理し、`FETCH` が行を返して状態は `I` のまま。
#[test]
fn wire27_declare_with_hold_outside_txn_on_default_server() {
    let (core, _guard) = new_core_with_rows();
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine(&users_path, core);
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");

    simple_ok(
        &mut stream,
        "DECLARE h CURSOR WITH HOLD FOR SELECT id FROM docs LIMIT 100;",
        "DECLARE CURSOR",
    );
    send_simple_query(&mut stream, "FETCH 2 FROM h;");
    assert_eq!(read_idle_fetch_rows(&mut stream), 2);
}

/// 既定のサーバーでは、psql と同じ形（末尾 `;` の単独送信）の
/// `BEGIN` → `DECLARE ... WITH HOLD` → `COMMIT` の後も `FETCH` が通り、状態は `I`。
#[test]
fn wire27_with_hold_cursor_survives_commit_on_default_server() {
    let (core, _guard) = new_core_with_rows();
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine(&users_path, core);
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");

    simple_ok(&mut stream, "BEGIN;", "BEGIN");
    simple_ok(
        &mut stream,
        "DECLARE h SCROLL CURSOR WITH HOLD FOR SELECT id FROM docs LIMIT 100;",
        "DECLARE CURSOR",
    );
    simple_ok(&mut stream, "COMMIT;", "COMMIT");
    send_simple_query(&mut stream, "FETCH 2 FROM h;");
    let _ = read_row_description(&mut stream);
    let mut rows = 0;
    while peek_message_type(&mut stream) == b'D' {
        let _ = read_data_row(&mut stream);
        rows += 1;
    }
    assert_eq!(rows, 2);
    assert_eq!(read_command_complete(&mut stream), "FETCH 2");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
}

// --- CLOSE ALL（Issue #4406・WIRE-27） ----------------------------------------------------

/// 既定のサーバーでは `CLOSE ALL;` がタグ `CLOSE CURSOR` で通り、状態は `I` のまま。
#[test]
fn wire27_close_all_on_default_server() {
    let (core, _guard) = new_core_with_rows();
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine(&users_path, core);
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");

    send_simple_query(&mut stream, "CLOSE ALL;");
    assert_eq!(read_command_complete(&mut stream), "CLOSE CURSOR");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');
}

/// psql と同じ形の `CLOSE ALL;` が Tx の外・中の両方でタグ `CLOSE CURSOR` を返し、
/// 持ち越したカーソルは以後 `34000` になる。
#[test]
fn wire27_close_all_returns_close_cursor_tag_and_closes_held_cursors() {
    let (core, _guard) = new_core_with_rows();
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine(&users_path, core);
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");

    simple_ok(&mut stream, "BEGIN;", "BEGIN");
    simple_ok(
        &mut stream,
        "DECLARE h CURSOR WITH HOLD FOR SELECT id FROM docs LIMIT 100;",
        "DECLARE CURSOR",
    );
    simple_ok(&mut stream, "COMMIT;", "COMMIT");
    simple_ok(&mut stream, "CLOSE ALL;", "CLOSE CURSOR");
    expect_simple_error(&mut stream, "FETCH 1 FROM h;", "34000", b'I');

    simple_ok(&mut stream, "BEGIN;", "BEGIN");
    simple_ok(
        &mut stream,
        "DECLARE t CURSOR FOR SELECT id FROM docs LIMIT 100;",
        "DECLARE CURSOR",
    );
    simple_ok(&mut stream, "CLOSE ALL;", "CLOSE CURSOR");
    expect_simple_error(&mut stream, "FETCH 1 FROM t;", "34000", b'E');
}

/// 未対応の形（`BINARY`・行ロック句）の `WITH HOLD` は既定のサーバーでも fail-closed で、カーソルを作らない。
// intentional: docs/design/sql-cursor.md, docs/design/sql-cursor-with-hold.md
#[test]
fn wire27_unsupported_with_hold_forms_stay_fail_closed_on_default_server() {
    let (core, _guard) = new_core_with_rows();
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine(&users_path, core);
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");

    for (sql, sqlstate) in [
        (
            "DECLARE h BINARY CURSOR WITH HOLD FOR SELECT id FROM docs LIMIT 100;",
            "0A000",
        ),
        (
            "DECLARE h CURSOR WITH HOLD FOR SELECT id FROM docs LIMIT 100 FOR UPDATE;",
            "42601",
        ),
    ] {
        expect_simple_error(&mut stream, sql, sqlstate, b'I');
        expect_simple_error(&mut stream, "FETCH 1 FROM h;", "34000", b'I');
    }
}

/// Tx の外の `FETCH` 応答（RowDescription・DataRow・CommandComplete・状態 `I`）を読み、行数を返す。
fn read_idle_fetch_rows(stream: &mut std::net::TcpStream) -> usize {
    let _ = read_row_description(stream);
    let mut rows = 0;
    while peek_message_type(stream) == b'D' {
        let _ = read_data_row(stream);
        rows += 1;
    }
    let _ = read_command_complete(stream);
    assert_eq!(read_ready_for_query_status(stream), b'I');
    rows
}

/// 送った文が ErrorResponse（`sqlstate`）になり、ReadyForQuery の状態が `status` であること。
fn expect_simple_error(stream: &mut std::net::TcpStream, sql: &str, sqlstate: &str, status: u8) {
    send_simple_query(stream, sql);
    expect_error_response_with_sqlstate(stream, sqlstate);
    assert_eq!(read_ready_for_query_status(stream), status);
}

/// 簡易クエリ・末尾 `;` で、Tx 登録簿と held 登録簿の合算の本数上限（`54000`）が
/// Tx の外・Tx の中の両方で効き、COMMIT が上限ちょうどで成功すること。
#[test]
fn wire27_with_hold_combined_cursor_count_limit_over_simple_query() {
    let (core, _guard) = new_core_with_rows();
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine(&users_path, core);
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");

    simple_ok(&mut stream, "BEGIN;", "BEGIN");
    for i in 0..16 {
        simple_ok(
            &mut stream,
            &format!("DECLARE h{i} CURSOR WITH HOLD FOR SELECT id FROM docs LIMIT 100;"),
            "DECLARE CURSOR",
        );
    }
    send_simple_query(&mut stream, "COMMIT;");
    assert_eq!(read_command_complete(&mut stream), "COMMIT");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');

    expect_simple_error(
        &mut stream,
        "DECLARE x CURSOR WITH HOLD FOR SELECT id FROM docs LIMIT 100;",
        "54000",
        b'I',
    );
    simple_ok(&mut stream, "BEGIN;", "BEGIN");
    expect_simple_error(
        &mut stream,
        "DECLARE t CURSOR FOR SELECT id FROM docs LIMIT 100;",
        "54000",
        b'E',
    );
    simple_ok(&mut stream, "ROLLBACK;", "ROLLBACK");
    send_simple_query(&mut stream, "FETCH 1 FROM h0;");
    assert_eq!(read_idle_fetch_rows(&mut stream), 1);
}

/// `54000` で Failed になった Tx は、前に `SAVEPOINT` があれば `ROLLBACK TO` で `T` へ戻り、
/// `COMMIT` では savepoint より前の `WITH HOLD` だけが持ち越される。
#[test]
fn wire27_with_hold_savepoint_recovery_after_54000_over_simple_query() {
    let (core, _guard) = new_core_with_rows();
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine(&users_path, core);
    let mut stream = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    let decl =
        |name: &str| format!("DECLARE {name} CURSOR WITH HOLD FOR SELECT id FROM docs LIMIT 100;");

    for i in 0..8 {
        simple_ok(&mut stream, &decl(&format!("o{i}")), "DECLARE CURSOR");
    }
    simple_ok(&mut stream, "BEGIN;", "BEGIN");
    simple_ok(&mut stream, &decl("a"), "DECLARE CURSOR");
    simple_ok(&mut stream, "SAVEPOINT s;", "SAVEPOINT");
    for i in 0..7 {
        simple_ok(&mut stream, &decl(&format!("b{i}")), "DECLARE CURSOR");
    }
    expect_simple_error(&mut stream, &decl("z"), "54000", b'E');
    expect_simple_error(&mut stream, "COMMIT;", "25P02", b'E');
    send_simple_query(&mut stream, "ROLLBACK TO SAVEPOINT s;");
    assert_eq!(read_command_complete(&mut stream), "ROLLBACK");
    assert_eq!(read_ready_for_query_status(&mut stream), b'T');
    send_simple_query(&mut stream, "COMMIT;");
    assert_eq!(read_command_complete(&mut stream), "COMMIT");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I');

    send_simple_query(&mut stream, "FETCH 1 FROM a;");
    assert_eq!(read_idle_fetch_rows(&mut stream), 1);
    send_simple_query(&mut stream, "FETCH 1 FROM o0;");
    assert_eq!(read_idle_fetch_rows(&mut stream), 1);
    expect_simple_error(&mut stream, "FETCH 1 FROM b0;", "34000", b'I');
}
