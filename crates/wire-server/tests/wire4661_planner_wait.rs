//! `USING PLAN` の LLM が応答しない間にも、`statement_timeout`・トランザクションの時間の上限・切断が効くことの
//! 結合テスト（SQL-31・SQL-71・PLAN-9 ポインタ、Issue #4661。設計記録: `docs/design/explicit-transaction.md`）。
//!
//! 本物の `OllamaClient` を、接続を受けるだけで何も返さないスタブへ向ける。1 回の読み書きの上限は 1 時間なので、
//! 文が終われば、止めたのは期限・上限・切断のどれか。経過時間は測らない。時間に依存するので束ねない。

#[path = "common/mod.rs"]
mod common;

#[path = "../../engine/src/test_util/temp_db.rs"]
mod temp_db;

use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::time::Duration;

use engine::core::EngineCore;
use engine::embedding::HashingEmbedder;
use engine::kernel::CpuScalarProvider;
use engine::query_planner::{OllamaClient, OllamaConfig};
use engine::sql::transaction::TransactionLimits;
use engine::storage::Storage;

use common::*;

const PASSWORD: &str = "correct-horse";
const SELECT: &str = "SELECT path FROM files USING PLAN('alpha') LIMIT 10";

struct Server {
    _guard: temp_db::CleanupGuard,
    _users: UserStoreFile,
    addr: SocketAddr,
    /// LLM への接続が 1 本来るたびに、その接続を受け取る。持っている間は応答しないまま繋がり続ける。
    asked: Receiver<TcpStream>,
}

fn start(label: &str, max_duration: Duration) -> Server {
    let llm = TcpListener::bind("127.0.0.1:0").expect("bind llm");
    let llm_addr = llm.local_addr().expect("llm addr");
    let (tx, asked) = channel();
    std::thread::spawn(move || {
        while let Ok((socket, _)) = llm.accept() {
            if tx.send(socket).is_err() {
                return;
            }
        }
    });
    let mut config = OllamaConfig::new("silent")
        .with_host(llm_addr.ip().to_string())
        .expect("loopback")
        .with_port(llm_addr.port());
    config.read_timeout = Duration::from_secs(3600);

    let path = temp_db::unique_db_path(label);
    let guard = temp_db::CleanupGuard(path.clone());
    let core = EngineCore::from_storage(
        Storage::open(&path).expect("open storage"),
        Box::new(CpuScalarProvider),
    )
    .with_transaction_limits(TransactionLimits {
        max_duration,
        max_statements: 1_000,
    })
    .with_query_planner(Box::new(OllamaClient::new(config)))
    .with_embedder(Box::new(HashingEmbedder::new(8).expect("dim")));
    let users = write_user_store_file(&[("alice", "tenant-a", PASSWORD)]);
    let addr = spawn_server_with_engine_ddl_users(&users, Arc::new(core), &["alice"]);
    let server = Server {
        _guard: guard,
        _users: users,
        addr,
        asked,
    };
    let mut s = server.connect();
    ok(
        &mut s,
        "CREATE TABLE files (path TEXT PRIMARY KEY, body TEXT NOT NULL, embedding VECTOR(8))",
    );
    write(&mut s, "a.md");
    server
}

impl Server {
    /// LLM への接続が来るまで待って受け取る。文の応答が先に届いていても、受け取りが遅れただけなら待てば来る。
    fn planner_was_asked(&self) -> TcpStream {
        self.asked
            .recv_timeout(Duration::from_secs(60))
            .expect("the planner was asked")
    }

    fn connect(&self) -> TcpStream {
        let s = authenticate_to_ready_for_query(self.addr, "alice", PASSWORD);
        // 混んだ機械でも、応答を待つ側が先に諦めないようにする。
        s.set_read_timeout(Some(Duration::from_secs(120)))
            .expect("read timeout");
        s
    }
}

fn read_until_ready(s: &mut TcpStream) -> Vec<(u8, Vec<u8>)> {
    let mut out = Vec::new();
    loop {
        let msg = read_message(s);
        let done = msg.0 == b'Z';
        out.push(msg);
        if done {
            return out;
        }
    }
}

/// 1 文を送り、エラーなら `ErrorResponse` の本体を返す。
fn run(s: &mut TcpStream, sql: &str) -> Option<String> {
    send_simple_query(s, sql);
    error_of(&read_until_ready(s))
}

fn error_of(msgs: &[(u8, Vec<u8>)]) -> Option<String> {
    msgs.iter()
        .find(|(t, _)| *t == b'E')
        .map(|(_, b)| String::from_utf8_lossy(b).to_string())
}

fn ok(s: &mut TcpStream, sql: &str) {
    assert_eq!(run(s, sql), None, "{sql}");
}

fn write(s: &mut TcpStream, path: &str) {
    ok(
        s,
        &format!(
            "INSERT INTO files (path, body, embedding) VALUES ('{path}', 'alpha', '[1,0,0,0,0,0,0,0]')"
        ),
    );
}

/// 拡張クエリで 1 文を送り、エラーなら `ErrorResponse` の本体を返す。
fn run_extended(s: &mut TcpStream, sql: &str) -> Option<String> {
    send_length_prefixed_message(s, b'P', &parse_body("", sql, 0));
    send_length_prefixed_message(s, b'B', &bind_body("", ""));
    send_length_prefixed_message(s, b'E', &execute_body("", 0));
    send_length_prefixed_message(s, b'S', &[]);
    error_of(&read_until_ready(s))
}

fn assert_code(error: Option<String>, code: &str) {
    let e = error.expect("ErrorResponse");
    assert!(e.contains(&format!("C{code}")), "{e:?}");
}

/// 簡易クエリ・拡張クエリ・`EXPLAIN` のどれでも `57014`。接続は使い続けられる。
#[test]
fn statement_timeout_ends_a_statement_waiting_for_a_silent_planner() {
    let server = start("wire4661-statement", Duration::from_secs(600));
    let mut s = server.connect();
    // 混んだ機械でも、LLM へ繋ぐより先に過ぎない長さ。
    ok(&mut s, "SET statement_timeout = '4s'");
    for sql in [SELECT.to_string(), format!("EXPLAIN {SELECT}")] {
        assert_code(run(&mut s, &sql), "57014");
        let _silent = server.planner_was_asked();
    }
    assert_code(run_extended(&mut s, SELECT), "57014");
    let _silent = server.planner_was_asked();
    ok(&mut s, "RESET statement_timeout");
    write(&mut s, "b.md");
}

/// 占有を持つ Tx は、簡易クエリでも拡張クエリでも上限で `54000` になり、LLM が黙ったままでも、ほかの接続が書ける。
#[test]
fn the_transaction_limit_frees_the_writer_while_the_planner_is_silent() {
    let server = start("wire4661-limit", Duration::from_secs(5));
    type Send = fn(&mut TcpStream, &str) -> Option<String>;
    for (path, send) in [("b.md", run as Send), ("c.md", run_extended)] {
        let mut s = server.connect();
        ok(&mut s, "BEGIN");
        write(&mut s, path);
        assert_code(send(&mut s, SELECT), "54000");
        let _silent = server.planner_was_asked();
        let mut other = server.connect();
        write(&mut other, path);
        assert_code(run(&mut s, "COMMIT"), "25P02");
    }
}

/// クライアントが切断したら、LLM が黙ったままでも占有を放す。
#[test]
fn a_disconnected_client_does_not_keep_the_writer_while_the_planner_is_silent() {
    let server = start("wire4661-disconnect", Duration::from_secs(600));
    let mut s = server.connect();
    ok(&mut s, "BEGIN");
    write(&mut s, "b.md");
    send_simple_query(&mut s, SELECT);
    let _silent = server.planner_was_asked();
    drop(s);
    let mut other = server.connect();
    // 待機上限（30 秒）の中で空く。切断した Tx の `b.md` は残っていない。
    write(&mut other, "b.md");
}
