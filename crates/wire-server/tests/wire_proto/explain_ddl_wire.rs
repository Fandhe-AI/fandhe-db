//! `sql3775_txn_explain_verbose.rs`・`sql3778_txn_explain_merge.rs`（Issue #4051）が共有する、DDL 済み Tx の `EXPLAIN` を
//! 生バイトの wire クライアントで観測する補助関数。テストの束ね先 `wire_proto` の中だけで使う。
//!
//! 簡易クエリ・拡張クエリ（Parse・Describe(S)・Bind・Describe(P)・Execute）の応答を同じ形の [`Reply`] へ
//! 落とし、両者の一致を比較できるようにする。拒否は `ErrorResponse` の SQLSTATE・文言と、直後の ReadyForQuery の状態で観測する。

use crate::common;
use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

pub(crate) fn new_core(label: &str) -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path(label);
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

/// alice・bob・carol の 3 テナントが同じ engine へ接続する（`sql3748_txn_schema_added.rs` と同じ流儀）。
pub(crate) fn connect_three(core: Arc<EngineCore>) -> (TcpStream, TcpStream, TcpStream) {
    let users_path = write_user_store_file(&[
        ("alice", "tenant-a", "correct-horse"),
        ("bob", "tenant-b", "battery-staple"),
        ("carol", "tenant-c", "staple-battery"),
    ]);
    let addr = spawn_server_with_engine_ddl_users(&users_path, core, &["alice", "bob", "carol"]);
    (
        authenticate_to_ready_for_query(addr, "alice", "correct-horse"),
        authenticate_to_ready_for_query(addr, "bob", "battery-staple"),
        authenticate_to_ready_for_query(addr, "carol", "staple-battery"),
    )
}

pub(crate) fn expect_tag(stream: &mut TcpStream, sql: &str, tag: &str, status: u8) {
    send_simple_query(stream, sql);
    assert_eq!(read_command_complete(stream), tag, "{sql}");
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
}

/// 簡易クエリの `ErrorResponse` を読み、SQLSTATE を照合して文言を返す。直後の ReadyForQuery の状態も照合する。
pub(crate) fn expect_error(
    stream: &mut TcpStream,
    sql: &str,
    sqlstate: &str,
    status: u8,
) -> String {
    send_simple_query(stream, sql);
    let (kind, body) = read_message(stream);
    assert_eq!(kind, b'E', "{sql}");
    let (code, msg) = error_fields(&body);
    assert_eq!(code, sqlstate, "{sql}: {msg}");
    assert_eq!(read_ready_for_query_status(stream), status, "{sql}");
    msg
}

/// ErrorResponse 本体から SQLSTATE（`C`）と文言（`M`）を取り出す。
pub(crate) fn error_fields(body: &[u8]) -> (String, String) {
    let (mut code, mut msg) = (String::new(), String::new());
    let mut rest = body;
    while let Some((&field, tail)) = rest.split_first() {
        if field == 0 {
            break;
        }
        let end = tail.iter().position(|b| *b == 0).unwrap_or(tail.len());
        let value = String::from_utf8_lossy(&tail[..end]).into_owned();
        match field {
            b'C' => code = value,
            b'M' => msg = value,
            _ => {}
        }
        rest = tail.get(end + 1..).unwrap_or(&[]);
    }
    (code, msg)
}

/// DataRow 本体の全列を文字列で返す（NULL は `<null>`）。
fn data_cells(body: &[u8]) -> Vec<String> {
    let count = body
        .get(0..2)
        .map(|b| i16::from_be_bytes([b[0], b[1]]))
        .unwrap_or(0);
    let mut pos = 2usize;
    let mut out = Vec::new();
    for _ in 0..count {
        let Some(len_bytes) = body.get(pos..pos.saturating_add(4)) else {
            break;
        };
        let len = i32::from_be_bytes([len_bytes[0], len_bytes[1], len_bytes[2], len_bytes[3]]);
        pos += 4;
        if len < 0 {
            out.push("<null>".to_string());
            continue;
        }
        let end = pos.saturating_add(usize::try_from(len).unwrap_or(0));
        out.push(
            body.get(pos..end)
                .map(|b| String::from_utf8_lossy(b).into_owned())
                .unwrap_or_default(),
        );
        pos = end;
    }
    out
}

/// 1 つの応答の観測値。RowDescription の列名・DataRow（各行の全列を `|` で連結）・完了タグ・ReadyForQuery の状態。
#[derive(Debug, PartialEq)]
pub(crate) struct Reply {
    pub cols: Vec<String>,
    pub rows: Vec<String>,
    pub tag: String,
    pub status: u8,
}

impl Reply {
    pub(crate) fn has(&self, needle: &str) -> bool {
        self.rows.iter().any(|l| l.contains(needle))
    }
}

/// RowDescription から ReadyForQuery までを読む。
pub(crate) fn read_reply_from_row_description(stream: &mut TcpStream) -> Reply {
    let cols = read_row_description(stream);
    read_reply_rows(stream, cols)
}

fn read_reply_rows(stream: &mut TcpStream, cols: Vec<String>) -> Reply {
    let mut rows = Vec::new();
    let mut tag = String::new();
    loop {
        let (kind, body) = read_message(stream);
        match kind {
            b'D' => rows.push(data_cells(&body).join("|")),
            b'C' => {
                let end = body.iter().position(|b| *b == 0).unwrap_or(body.len());
                tag = String::from_utf8_lossy(&body[..end]).into_owned();
            }
            b'Z' => {
                return Reply {
                    cols,
                    rows,
                    tag,
                    status: body.first().copied().unwrap_or(0),
                }
            }
            other => panic!("unexpected message {}: {:?}", other as char, body),
        }
    }
}

/// 簡易クエリで 1 文を流し、列・行・タグ・状態を返す。
pub(crate) fn simple(stream: &mut TcpStream, sql: &str) -> Reply {
    send_simple_query(stream, sql);
    read_reply_from_row_description(stream)
}

pub(crate) fn send_extended(stream: &mut TcpStream, sql: &str) {
    send_length_prefixed_message(stream, b'P', &parse_body("", sql, 0));
    send_length_prefixed_message(stream, b'D', b"S\0");
    send_length_prefixed_message(stream, b'B', &bind_body("", ""));
    send_length_prefixed_message(stream, b'D', b"P\0");
    send_length_prefixed_message(stream, b'E', &execute_body("", 0));
    send_length_prefixed_message(stream, b'S', b"");
}

/// 拡張クエリ（無名の文・無名 portal）で流し、Describe(S)・Describe(P) の列が一致することも確かめる。
/// Parse は呼び出し側が DDL の後に行う前提（DDL の前に Bind した portal の版ゲートは本テストの対象外）。
pub(crate) fn extended(stream: &mut TcpStream, sql: &str) -> Reply {
    send_extended(stream, sql);
    let (kind, body) = read_message(stream);
    assert_eq!(
        kind,
        b'1',
        "ParseComplete {sql}: {}",
        String::from_utf8_lossy(&body)
    );
    let (kind, _) = read_message(stream);
    assert_eq!(kind, b't', "ParameterDescription {sql}");
    let cols_s = read_row_description(stream);
    let (kind, body) = read_message(stream);
    assert_eq!(
        kind,
        b'2',
        "BindComplete {sql}: {}",
        String::from_utf8_lossy(&body)
    );
    let cols_p = read_row_description(stream);
    assert_eq!(cols_s, cols_p, "{sql}");
    read_reply_rows(stream, cols_p)
}

/// 拡張クエリが `ErrorResponse` で終わる形を流し、`(エラーまでに読んだメッセージ種別の並び（段）, SQLSTATE, 文言,
/// 直後の ReadyForQuery の状態)` を返す。
pub(crate) fn extended_error(stream: &mut TcpStream, sql: &str) -> (String, String, String, u8) {
    send_extended(stream, sql);
    let mut stage = String::new();
    let (mut code, mut msg) = (String::new(), String::new());
    loop {
        let (kind, body) = read_message(stream);
        match kind {
            b'E' => (code, msg) = error_fields(&body),
            b'Z' => return (stage, code, msg, body.first().copied().unwrap_or(0)),
            other => {
                if code.is_empty() {
                    stage.push(other as char);
                }
            }
        }
    }
}

pub(crate) fn assert_no_leak(text: &str, needles: &[&str]) {
    for n in needles {
        assert!(!text.contains(n), "leak of {n}: {text}");
    }
}
