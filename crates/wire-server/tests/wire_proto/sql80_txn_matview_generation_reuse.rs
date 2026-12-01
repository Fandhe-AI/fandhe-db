//! Tx 内の `CREATE MATERIALIZED VIEW` を `ROLLBACK`／`ROLLBACK TO` した後、同名で作り直した matview の
//! 拡張クエリ（Parse・Describe(S/P)・Bind・Execute）の応答に、巻き戻した列別名・型・行が現れないことを、
//! 生バイトの wire クライアント越しに固定する結合テスト（Issue #3704。SQL-80・WIRE-11・TABLE-42 のポインタ。
//! 親: #3533。設計記録: `docs/design/explicit-transaction.md` V4）。
//!
//! engine 側の同名の結合テスト（`crates/engine/tests/table_rls/sql80_txn_matview_generation_reuse.rs`）は、世代の
//! 再利用の下で行の内容を固定する。ここでは、wire-server の拡張クエリの経路が engine の列の形（RowDescription の
//! 列名・型 OID）を世代を鍵にする状態から取り出す形を固定する。認証構成は単一テナント（`main.rs` と同じ導出で
//! 実体化対象の文脈を注入）にする。複数テナントでは Tx 内の CREATE が固定の `42501` になり、巻き戻す対象が無い。
//! 各応答は ParameterDescription・RowDescription・DataRow・ErrorResponse・ReadyForQuery を要約した文字列の列で照合する。

use crate::common;
use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;
use wire_server::auth::UserStore;
use wire_server::limits::ConnectionLimiter;

use common::*;

const CREATE_T: &str = "CREATE TABLE t (id BIGINT PRIMARY KEY, lang TEXT, body TEXT);";

/// 単一テナントの認証構成（alice は DDL 権限あり）で起動し、alice として認証済みの接続を返す。
fn connect(label: &str) -> (TcpStream, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path(label);
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let users_path = write_user_store_file(&[
        ("alice", "tenant-a", "correct-horse"),
        ("alice-ro", "tenant-a", "battery-staple"),
    ]);
    let store = UserStore::load_from_file(&users_path)
        .expect("valid user store")
        .with_ddl_allowed_users(&["alice".to_string()])
        .expect("known user");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_materialization_contexts(store.materialization_contexts().expect("contexts"));
    let core = Arc::new(core);
    let store = Arc::new(store);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");
    let limiter = ConnectionLimiter::new(16);
    std::thread::spawn(move || {
        wire_server::server::accept_loop_with_engine(
            listener,
            store,
            core,
            limiter,
            Duration::from_secs(5),
        );
    });
    (
        authenticate_to_ready_for_query(addr, "alice", "correct-horse"),
        guard,
    )
}

/// 簡易クエリを流し、`CommandComplete` のタグと ReadyForQuery の状態を確かめる。
fn expect_tag(stream: &mut TcpStream, sql: &str, tag: &str, status: u8) {
    send_simple_query(stream, sql);
    assert_eq!(read_command_complete(stream), tag, "{sql}");
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
}

/// 簡易クエリが `sqlstate` で失敗し、ReadyForQuery の状態が `status` であることを確かめる。
fn expect_failure(stream: &mut TcpStream, sql: &str, sqlstate: &str, status: u8) {
    send_simple_query(stream, sql);
    expect_error_response_with_sqlstate(stream, sqlstate);
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
}

fn insert(stream: &mut TcpStream, id: u64, lang: &str, body: &str) {
    insert_with_status(stream, id, lang, body, b'I');
}

fn insert_with_status(stream: &mut TcpStream, id: u64, lang: &str, body: &str, status: u8) {
    expect_tag(
        stream,
        &format!(
            "INSERT INTO t (id, lang, body) VALUES ({id}, '{lang}', '{body}') \
             USING OPERATION_ID 'op-genreuse-{id}';"
        ),
        "INSERT 0 1",
        status,
    );
}

fn send_sync(stream: &mut TcpStream) {
    send_length_prefixed_message(stream, b'S', b"");
}

fn send_describe(stream: &mut TcpStream, kind: u8, name: &str) {
    let mut body = vec![kind];
    body.extend_from_slice(name.as_bytes());
    body.push(0);
    send_length_prefixed_message(stream, b'D', &body);
}

fn field_names_and_oids(body: &[u8]) -> String {
    let count = i16::from_be_bytes([body[0], body[1]]) as usize;
    let mut pos = 2usize;
    let mut out = Vec::new();
    for _ in 0..count {
        let nul = body[pos..].iter().position(|&b| b == 0).expect("nul");
        let name = String::from_utf8_lossy(&body[pos..pos + nul]).to_string();
        pos += nul + 1 + 4 + 2;
        let oid = i32::from_be_bytes([body[pos], body[pos + 1], body[pos + 2], body[pos + 3]]);
        pos += 4 + 2 + 4 + 2;
        out.push(format!("{name}:{oid}"));
    }
    format!("T[{}]", out.join(","))
}

fn data_row_cells(body: &[u8]) -> String {
    let count = i16::from_be_bytes([body[0], body[1]]) as usize;
    let mut pos = 2usize;
    let mut cells = Vec::new();
    for _ in 0..count {
        let len = i32::from_be_bytes([body[pos], body[pos + 1], body[pos + 2], body[pos + 3]]);
        pos += 4;
        if len < 0 {
            cells.push("NULL".to_string());
            continue;
        }
        let len = len as usize;
        cells.push(String::from_utf8_lossy(&body[pos..pos + len]).to_string());
        pos += len;
    }
    format!("D[{}]", cells.join("|"))
}

fn error_sqlstate(body: &[u8]) -> String {
    for field in body.split(|&b| b == 0) {
        if let Some((b'C', rest)) = field.split_first() {
            return format!("E:{}", String::from_utf8_lossy(rest));
        }
    }
    "E:?".to_string()
}

/// ReadyForQuery まで読み、応答を要約した文字列の列にする。DataRow は整列して並べる（行の順序に依存しない）。
fn summarize(stream: &mut TcpStream) -> Vec<String> {
    let mut out = Vec::new();
    let mut rows = Vec::new();
    loop {
        let (kind, body) = read_message(stream);
        match kind {
            b'1' => out.push("ParseComplete".to_string()),
            b'2' => out.push("BindComplete".to_string()),
            b't' => out.push(format!(
                "ParameterDescription({})",
                i16::from_be_bytes([body[0], body[1]])
            )),
            b'n' => out.push("NoData".to_string()),
            b'T' => out.push(field_names_and_oids(&body)),
            b'D' => rows.push(data_row_cells(&body)),
            b'C' => {
                rows.sort();
                out.append(&mut rows);
                out.push(format!(
                    "C:{}",
                    String::from_utf8_lossy(&body).trim_end_matches('\0')
                ));
            }
            b'E' => out.push(error_sqlstate(&body)),
            b'Z' => {
                out.push(format!(
                    "Z:{}",
                    body.first().copied().unwrap_or(b'?') as char
                ));
                return out;
            }
            other => panic!("unexpected message {}", other as char),
        }
    }
}

/// Parse・Describe(S)・Bind・Describe(P)・Execute・Sync を 1 回で流して応答を要約する。
fn ext_all(stream: &mut TcpStream, statement: &str, sql: &str) -> Vec<String> {
    send_length_prefixed_message(stream, b'P', &parse_body(statement, sql, 0));
    send_describe(stream, b'S', statement);
    send_length_prefixed_message(stream, b'B', &bind_body("", statement));
    send_describe(stream, b'P', "");
    send_length_prefixed_message(stream, b'E', &execute_body("", 0));
    send_sync(stream);
    summarize(stream)
}

/// 名前付き文を Parse だけして Sync する。
fn ext_parse_only(stream: &mut TcpStream, statement: &str, sql: &str) -> Vec<String> {
    send_length_prefixed_message(stream, b'P', &parse_body(statement, sql, 0));
    send_sync(stream);
    summarize(stream)
}

/// 既に Parse 済みの名前付き文を、Describe(S)・Bind・Describe(P)・Execute・Sync で流す。
fn ext_reuse(stream: &mut TcpStream, statement: &str) -> Vec<String> {
    send_describe(stream, b'S', statement);
    send_length_prefixed_message(stream, b'B', &bind_body("", statement));
    send_describe(stream, b'P', "");
    send_length_prefixed_message(stream, b'E', &execute_body("", 0));
    send_sync(stream);
    summarize(stream)
}

const INT8: i32 = 20;
const TEXT: i32 = 25;

/// 作り直し（`id`・`body` の 2 列、`id > 1`）の期待応答。`status` は Sync 後の ReadyForQuery。
fn recreated_shape(status: char) -> Vec<String> {
    let t = format!("T[id:{INT8},body:{TEXT}]");
    vec![
        "ParseComplete".to_string(),
        "ParameterDescription(0)".to_string(),
        t.clone(),
        "BindComplete".to_string(),
        t,
        "D[2|x2]".to_string(),
        "D[3|x3]".to_string(),
        "C:SELECT 2".to_string(),
        format!("Z:{status}"),
    ]
}

/// 巻き戻した列別名・型が応答のどこにも現れないことの検査。
fn assert_no_rolled_back_shape(transcript: &[String]) {
    for line in transcript {
        assert!(
            !line.contains("note") && !line.contains("n:"),
            "rolled-back shape leaked: {transcript:?}"
        );
    }
}

/// 巻き戻す Tx の前に、基底表と作り直しの形を温めておく共通の準備。
fn prepare(stream: &mut TcpStream) {
    expect_tag(stream, CREATE_T, "CREATE TABLE", b'I');
    insert(stream, 1, "ja", "x1");
    insert(stream, 2, "en", "x2");
    let warm = ext_all(stream, "", "SELECT id, body FROM t");
    assert!(warm.contains(&"C:SELECT 2".to_string()), "{warm:?}");
}

const ROLLED_BACK_CREATE: &str = "CREATE MATERIALIZED VIEW mv (note, n) AS SELECT body, id FROM t;";
const RECREATE: &str = "CREATE MATERIALIZED VIEW mv AS SELECT id, body FROM t WHERE id > 1;";

/// W1: 巻き戻した CREATE の後に形を変えて作り直すと、Idle の Parse・Describe・Bind・Execute は新しい形と行だけを返す。
#[test]
fn extended_describe_after_rollback_shows_only_the_recreated_shape() {
    let (mut stream, _guard) = connect("sql80-genreuse-w1");
    prepare(&mut stream);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, ROLLED_BACK_CREATE, "SELECT 2", b'T');
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    insert(&mut stream, 3, "ja", "x3");
    expect_tag(&mut stream, RECREATE, "SELECT 2", b'I');

    let got = ext_all(&mut stream, "s", "SELECT * FROM mv");
    assert_no_rolled_back_shape(&got);
    assert_eq!(got, recreated_shape('I'));

    // 巻き戻した列別名は存在しない。Sync の後は Idle に戻る。
    let bad = ext_all(&mut stream, "s2", "SELECT note FROM mv");
    assert_no_rolled_back_shape(
        &bad[..bad.len().saturating_sub(1)]
            .iter()
            .filter(|l| !l.starts_with("E:"))
            .cloned()
            .collect::<Vec<_>>(),
    );
    assert!(bad.contains(&"E:42703".to_string()), "{bad:?}");
    assert_eq!(bad.last().map(String::as_str), Some("Z:I"), "{bad:?}");
}

/// W2: DDL を積まない Tx の中の Parse・Describe も Idle と同じ形を返し、Sync の後は `T` のまま。
#[test]
fn extended_describe_inside_a_plain_transaction_matches_idle() {
    let (mut stream, _guard) = connect("sql80-genreuse-w2");
    prepare(&mut stream);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, ROLLED_BACK_CREATE, "SELECT 2", b'T');
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    insert(&mut stream, 3, "ja", "x3");
    expect_tag(&mut stream, RECREATE, "SELECT 2", b'I');

    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    let got = ext_all(&mut stream, "s", "SELECT * FROM mv");
    assert_no_rolled_back_shape(&got);
    assert_eq!(got, recreated_shape('T'));
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
}

/// W3: `ROLLBACK TO` の変形と、複数文メッセージの暗黙 Tx のロールバック。どちらも作り直した形だけが出る。
#[test]
fn rollback_to_and_implicit_transaction_rollback_then_recreate_show_only_the_new_shape() {
    let (mut stream, _guard) = connect("sql80-genreuse-w3");
    prepare(&mut stream);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, "SAVEPOINT s;", "SAVEPOINT", b'T');
    expect_tag(&mut stream, ROLLED_BACK_CREATE, "SELECT 2", b'T');
    expect_tag(&mut stream, "ROLLBACK TO s;", "ROLLBACK", b'T');
    insert_with_status(&mut stream, 3, "ja", "x3", b'T');
    expect_tag(&mut stream, RECREATE, "SELECT 2", b'T');
    expect_tag(&mut stream, "COMMIT;", "COMMIT", b'I');
    let got = ext_all(&mut stream, "s", "SELECT * FROM mv");
    assert_no_rolled_back_shape(&got);
    assert_eq!(got, recreated_shape('I'));

    // 暗黙 Tx: 複数文メッセージの 2 文目が失敗すると、1 文目の CREATE も巻き戻る。
    expect_tag(
        &mut stream,
        "DROP MATERIALIZED VIEW mv;",
        "DROP MATERIALIZED VIEW",
        b'I',
    );
    send_simple_query(
        &mut stream,
        "CREATE MATERIALIZED VIEW mv (note, n) AS SELECT body, id FROM t; SELECT id FROM no_such_table;",
    );
    let multi = summarize(&mut stream);
    assert_eq!(
        multi,
        vec![
            "C:SELECT 3".to_string(),
            "E:42P01".to_string(),
            "Z:I".to_string()
        ]
    );
    expect_failure(&mut stream, "SELECT note FROM mv;", "42P01", b'I');
    expect_tag(&mut stream, RECREATE, "SELECT 2", b'I');
    let got = ext_all(&mut stream, "s3", "SELECT * FROM mv");
    assert_no_rolled_back_shape(&got);
    assert_eq!(got, recreated_shape('I'));
}

/// W4: 巻き戻す Tx の中で同じ Tx の matview を参照する名前付き文を Parse する。ROLLBACK と作り直しの後に
/// その文を流しても、巻き戻した列別名を含む RowDescription は返らない。
#[test]
fn named_statement_parsed_inside_the_rolled_back_transaction_never_shows_the_rolled_back_shape() {
    let (mut stream, _guard) = connect("sql80-genreuse-w4");
    prepare(&mut stream);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(&mut stream, ROLLED_BACK_CREATE, "SELECT 2", b'T');
    // 同じ Tx の matview は Parse の時点で `42P01`。Sync の後は `E` になり、ROLLBACK だけが通る。
    let inside = ext_parse_only(&mut stream, "named", "SELECT note FROM mv");
    assert_eq!(inside, vec!["E:42P01".to_string(), "Z:E".to_string()]);
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    insert(&mut stream, 3, "ja", "x3");
    expect_tag(&mut stream, RECREATE, "SELECT 2", b'I');
    // Parse が通っていないため名前付き文は存在せず、巻き戻した列別名の RowDescription は返らない。
    let after = ext_reuse(&mut stream, "named");
    assert_no_rolled_back_shape(&after);
    assert_eq!(after, vec!["E:08P01".to_string(), "Z:I".to_string()]);
}

/// W5: 集計形の matview を Tx で作って ROLLBACK し、別の形で作り直した後の Describe と Execute。
#[test]
fn aggregate_matview_rolled_back_then_recreated_describes_the_new_columns() {
    let (mut stream, _guard) = connect("sql80-genreuse-w5");
    prepare(&mut stream);
    expect_tag(&mut stream, "BEGIN;", "BEGIN", b'T');
    expect_tag(
        &mut stream,
        "CREATE MATERIALIZED VIEW mv (l, cnt) AS SELECT lang, count(*) AS n FROM t GROUP BY lang;",
        "SELECT 2",
        b'T',
    );
    expect_tag(&mut stream, "ROLLBACK;", "ROLLBACK", b'I');
    insert(&mut stream, 3, "ja", "x3");
    expect_tag(
        &mut stream,
        "CREATE MATERIALIZED VIEW mv AS SELECT lang, count(*) AS n FROM t WHERE id > 1 GROUP BY lang;",
        "SELECT 2",
        b'I',
    );
    let got = ext_all(&mut stream, "s", "SELECT lang, n FROM mv");
    let t = format!("T[lang:{TEXT},n:{INT8}]");
    assert_eq!(
        got,
        vec![
            "ParseComplete".to_string(),
            "ParameterDescription(0)".to_string(),
            t.clone(),
            "BindComplete".to_string(),
            t,
            "D[en|1]".to_string(),
            "D[ja|1]".to_string(),
            "C:SELECT 2".to_string(),
            "Z:I".to_string(),
        ]
    );
    let bad = ext_all(&mut stream, "s2", "SELECT cnt FROM mv");
    assert!(bad.contains(&"E:42703".to_string()), "{bad:?}");
    assert_eq!(bad.last().map(String::as_str), Some("Z:I"), "{bad:?}");
}
