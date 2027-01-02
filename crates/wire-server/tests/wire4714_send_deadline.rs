//! トランザクションの時間の上限が、結果の送信中にも効くこと（平文と TLS）
//! （Issue #4714。SQL-31・SQL-38・WIRE-5 ポインタ）。時間に依存するので単独のファイルに置く。

#[path = "common/mod.rs"]
mod common;
#[path = "../../engine/src/test_util/temp_db.rs"]
mod temp_db;
#[path = "common/tls_client.rs"]
mod tls_client;

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;
use wire_server::auth::UserStore;
use wire_server::limits::ConnectionLimiter;
use wire_server::tls::record::{self, ContentType, RecordKind};

/// トランザクションの時間の上限。準備が間に合わない環境では、次の値でやり直す。
const LIMITS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(4),
    Duration::from_secs(12),
];
/// 書き込みロックの待機上限は、時間の上限よりこれだけ長くする。
const LOCK_WAIT_MARGIN: Duration = Duration::from_secs(10);
const GAP: Duration = Duration::from_millis(50);
const CHUNK: usize = 4096;
/// 行より前の応答の合計より大きく、1 行（約 200 KB）より小さい量。
const FIRST: usize = 1024;
/// 約 13 MB の結果を返す問い合わせ。
const LARGE: &str = "SELECT a.body FROM blobs AS a, blobs AS b";
/// [`LARGE`] が使う `blobs` の行数と、結果の行数。
const BLOBS: u32 = 8;
const LARGE_ROWS: u32 = BLOBS * BLOBS;

struct Server {
    addr: SocketAddr,
    _db: temp_db::CleanupGuard,
    _users: common::UserStoreFile,
}

fn start(limit: Duration, lock_wait: Duration, blobs: u32) -> Server {
    let path = temp_db::unique_db_path("wire4714-send-deadline");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path)
        .expect("open storage")
        .with_write_lock_wait(lock_wait);
    for table in ["documents", "blobs"] {
        storage
            .create_table(&TableSchema::new(
                table,
                vec![
                    ColumnDef::new("embedding", ColumnType::Vector(3), false),
                    ColumnDef::new("body", ColumnType::Text, false),
                ],
            ))
            .expect("create table");
    }
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_transaction_limits(engine::sql::transaction::TransactionLimits {
            max_duration: limit,
            max_statements: 1_000,
        });
    let users = common::write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let store = Arc::new(UserStore::load_from_file(&users).expect("valid user store"));
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    std::thread::spawn(move || {
        wire_server::server::accept_loop_with_tls(
            listener,
            store,
            Some(Arc::new(core)),
            Some(tls_client::test_config()),
            ConnectionLimiter::new(8),
            Duration::from_secs(30),
        );
    });
    let server = Server {
        addr,
        _db: guard,
        _users: users,
    };
    let mut seed = Peer::connect(addr, false);
    let body = "x".repeat(200_000);
    for id in 1..=blobs {
        seed.run(&insert_sql("blobs", id, &body));
    }
    seed.run(&insert_sql("documents", 1, "row"));
    server
}

fn insert_sql(table: &str, id: u32, body: &str) -> String {
    format!(
        "INSERT INTO {table} (id, embedding, body) VALUES ({id}, '[0.1,0.2,0.3]', '{body}') \
         USING OPERATION_ID 'op-4714-{table}-{id}'"
    )
}

fn message(kind: u8, body: &[u8]) -> Vec<u8> {
    let len = i32::try_from(body.len() + 4).expect("length");
    let mut out = vec![kind];
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(body);
    out
}

fn query(sql: &str) -> Vec<u8> {
    message(b'Q', format!("{sql}\0").as_bytes())
}

/// 無名の Parse・Bind・Execute（行数の上限なし）。
fn execute(sql: &str) -> Vec<u8> {
    let mut out = message(b'P', format!("\0{sql}\0\0\0").as_bytes());
    out.extend(message(b'B', &[0; 8]));
    out.extend(message(b'E', &[0; 5]));
    out
}

fn sync() -> Vec<u8> {
    message(b'S', &[])
}

/// 先頭から、そろっているメッセージの型と本文を取り出す。
fn messages(mut bytes: &[u8]) -> Vec<(u8, &[u8])> {
    let mut messages = Vec::new();
    while let [kind, a, b, c, d, ..] = *bytes {
        let len = usize::try_from(i32::from_be_bytes([a, b, c, d])).expect("length");
        let (Some(body), Some(rest)) = (bytes.get(5..1 + len), bytes.get(1 + len..)) else {
            break;
        };
        messages.push((kind, body));
        bytes = rest;
    }
    messages
}

fn message_kinds(bytes: &[u8]) -> Vec<u8> {
    messages(bytes).iter().map(|(kind, _)| *kind).collect()
}

fn error_code(bytes: &[u8]) -> Option<String> {
    let messages = messages(bytes);
    let (_, body) = messages.iter().find(|(kind, _)| *kind == b'E')?;
    Some(sqlstate(body).expect("SQLSTATE"))
}

/// ErrorResponse の本文から SQLSTATE を取り出す。
fn sqlstate(body: &[u8]) -> Option<String> {
    body.split(|b| *b == 0)
        .find_map(|field| field.strip_prefix(b"C"))
        .map(|code| String::from_utf8_lossy(code).into_owned())
}

/// 準備が時間の上限に間に合わなかった。
struct TooSlow(String);

/// 時間の上限を延ばしながら、準備が間に合うまで `attempt` を試す。
fn with_limits(attempt: impl Fn(Duration) -> Result<(), TooSlow>) {
    let mut reasons = Vec::new();
    for limit in LIMITS {
        match attempt(limit) {
            Ok(()) => return,
            Err(TooSlow(reason)) => reasons.push(format!("limit {limit:?}: {reason}")),
        }
    }
    panic!("the environment is too slow for every limit: {reasons:?}");
}

/// 認証を終えた接続。
struct Peer {
    socket: TcpStream,
    tls: Option<tls_client::TestClient>,
}

impl Peer {
    fn connect(addr: SocketAddr, tls: bool) -> Self {
        let mut socket = TcpStream::connect(addr).expect("connect");
        socket.set_nodelay(true).expect("nodelay");
        let tls = tls.then(|| {
            socket
                .write_all(&[0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f])
                .expect("SSLRequest");
            let mut answer = [0u8; 1];
            socket.read_exact(&mut answer).expect("SSL answer");
            assert_eq!(&answer, b"S");
            tls_client::drive_client_handshake_over_socket(&mut socket)
        });
        let mut peer = Self { socket, tls };
        let params = b"user\0alice\0database\0tenant-a\0\0";
        let mut startup = (params.len() as i32 + 8).to_be_bytes().to_vec();
        startup.extend_from_slice(&0x0003_0000i32.to_be_bytes());
        startup.extend_from_slice(params);
        startup.extend(message(b'p', b"correct-horse\0"));
        peer.send(&startup);
        peer.read_until_ready();
        peer
    }

    fn send(&mut self, bytes: &[u8]) {
        match &mut self.tls {
            Some(client) => tls_client::send_application_data(client, &mut self.socket, bytes),
            None => self.socket.write_all(bytes).expect("write"),
        }
    }

    /// `ReadyForQuery` まで読み、受け取ったバイト列を返す。
    fn read_until_ready(&mut self) -> Vec<u8> {
        let mut bytes = Vec::new();
        loop {
            match &mut self.tls {
                Some(client) => {
                    bytes.extend(tls_client::read_application_data(client, &mut self.socket));
                }
                None => {
                    let mut buf = vec![0u8; 1 << 16];
                    let n = self.socket.read(&mut buf).expect("read");
                    assert_ne!(n, 0, "connection closed");
                    bytes.extend_from_slice(&buf[..n]);
                }
            }
            if message_kinds(&bytes).last() == Some(&b'Z') {
                return bytes;
            }
        }
    }

    /// 簡易クエリを 1 つ実行し、エラーが無いことを確かめる。
    fn run(&mut self, sql: &str) {
        self.send(&query(sql));
        let code = error_code(&self.read_until_ready());
        assert_eq!(code, None, "{}", sql.get(..80).unwrap_or(sql));
    }

    /// トランザクションの準備の文を実行する。時間の上限（`54000`）だけは [`TooSlow`] にする。
    fn prepare(&mut self, setup: &[&str]) -> Result<(), TooSlow> {
        for sql in setup {
            self.send(&query(sql));
            match error_code(&self.read_until_ready()).as_deref() {
                None => {}
                Some("54000") => return Err(TooSlow(format!("54000 in setup: {sql}"))),
                Some(code) => panic!("{code}: {sql}"),
            }
        }
        Ok(())
    }

    /// 最初の行が届き始めるまで受け取る。行より前に時間の上限で終わったら [`TooSlow`]。
    fn read_first_row(&mut self, limit: Duration) -> Result<Vec<u8>, TooSlow> {
        let until = Instant::now() + limit + Duration::from_secs(5);
        let mut raw = Vec::new();
        while raw.len() < FIRST {
            let rest = until.saturating_duration_since(Instant::now());
            let wait = rest.max(Duration::from_millis(1));
            self.socket.set_read_timeout(Some(wait)).expect("timeout");
            let mut buf = vec![0u8; FIRST - raw.len()];
            match self.socket.read(&mut buf) {
                Ok(n) if n > 0 => raw.extend_from_slice(&buf[..n]),
                other => {
                    let code = error_code(&self.decode(&raw));
                    let reason = format!("no row arrived ({other:?}, SQLSTATE {code:?})");
                    assert_eq!(code.as_deref(), Some("54000"), "{reason}");
                    return Err(TooSlow(reason));
                }
            }
        }
        self.socket.set_read_timeout(None).expect("timeout");
        Ok(raw)
    }

    /// 生のバイト列を、平文のメッセージの並びにする。
    fn decode(&mut self, raw: &[u8]) -> Vec<u8> {
        let Some(client) = &mut self.tls else {
            return raw.to_vec();
        };
        let mut rest = raw;
        let mut plain = Vec::new();
        while let Ok(Some(r)) = record::read_record(&mut rest, RecordKind::Ciphertext) {
            let inner = client.opener.open(&r).expect("valid record");
            if inner.content_type == ContentType::ApplicationData {
                plain.extend(inner.content);
            }
        }
        plain
    }
}

/// 結果の送信中に上限を過ぎたら、結果が完了しないまま接続が閉じ、次の書き込みが通る。
fn limit_applies_while_sending(tls: bool, setup: &[&str], request: &[u8]) {
    limit_applies_for_blobs(BLOBS, tls, setup, request);
}

fn limit_applies_for_blobs(blobs: u32, tls: bool, setup: &[&str], request: &[u8]) {
    std::thread::scope(|scope| {
        for gap in [Some(GAP), None] {
            scope.spawn(move || {
                with_limits(|limit| check_limit(limit, blobs, tls, setup, request, gap));
            });
        }
    });
}

fn check_limit(
    limit: Duration,
    blobs: u32,
    tls: bool,
    setup: &[&str],
    request: &[u8],
    gap: Option<Duration>,
) -> Result<(), TooSlow> {
    let server = start(limit, limit + LOCK_WAIT_MARGIN, blobs);
    let mut other = Peer::connect(server.addr, false);
    let mut peer = Peer::connect(server.addr, tls);
    peer.prepare(setup)?;
    peer.send(request);
    let mut raw = peer.read_first_row(limit)?;

    let mut socket = peer.socket.try_clone().expect("clone");
    let (stop, stopped) = mpsc::channel::<()>();
    let reader = std::thread::spawn(move || {
        let mut buf = vec![0u8; CHUNK];
        match gap {
            Some(gap) => {
                while stopped.recv_timeout(gap).is_err() {
                    match socket.read(&mut buf) {
                        Ok(n) if n > 0 => raw.extend_from_slice(&buf[..n]),
                        _ => break,
                    }
                }
            }
            None => drop(stopped.recv()),
        }
        if let Err(e) = socket.read_to_end(&mut raw) {
            assert_eq!(e.kind(), std::io::ErrorKind::ConnectionReset, "{e:?}");
        }
        raw
    });
    other.run(&insert_sql("documents", 2, "row"));
    let _ = stop.send(());
    let raw = reader.join().expect("join");
    let bytes = peer.decode(&raw);
    assert_eq!(error_code(&bytes), None);
    let kinds = message_kinds(&bytes);
    assert!(matches!(kinds.last(), Some(b'D' | b'd')), "{kinds:?}");
    Ok(())
}

const WRITE: [&str; 2] = [
    "BEGIN",
    "INSERT INTO documents (id, embedding, body) VALUES (10, '[0.1,0.2,0.3]', 'row') \
     USING OPERATION_ID 'op-4714-first'",
];

fn extended_request() -> Vec<u8> {
    [execute(LARGE), sync()].concat()
}

fn copy_is_limited(tls: bool) {
    limit_applies_for_blobs(
        LARGE_ROWS,
        tls,
        &WRITE,
        &query("COPY blobs (body) TO STDOUT"),
    );
}

fn fetch_setup() -> Vec<String> {
    let mut setup: Vec<String> = WRITE.iter().map(|s| s.to_string()).collect();
    setup.push(format!("DECLARE c CURSOR FOR {LARGE}"));
    setup
}

#[test]
fn limit_applies_while_sending_simple_query_results() {
    limit_applies_while_sending(false, &WRITE, &query(LARGE));
}

#[test]
fn limit_applies_while_sending_simple_query_results_over_tls() {
    limit_applies_while_sending(true, &WRITE, &query(LARGE));
}

#[test]
fn limit_applies_while_sending_extended_query_results() {
    limit_applies_while_sending(false, &WRITE, &extended_request());
}

#[test]
fn limit_applies_while_sending_extended_query_results_over_tls() {
    limit_applies_while_sending(true, &WRITE, &extended_request());
}

#[test]
fn limit_applies_while_sending_copy_data() {
    copy_is_limited(false);
}

#[test]
fn limit_applies_while_sending_copy_data_over_tls() {
    copy_is_limited(true);
}

#[test]
fn limit_applies_while_sending_fetched_rows() {
    let setup = fetch_setup();
    let setup: Vec<&str> = setup.iter().map(String::as_str).collect();
    limit_applies_while_sending(false, &setup, &query("FETCH ALL FROM c"));
}

#[test]
fn limit_applies_while_sending_fetched_rows_over_tls() {
    let setup = fetch_setup();
    let setup: Vec<&str> = setup.iter().map(String::as_str).collect();
    limit_applies_while_sending(true, &setup, &query("FETCH ALL FROM c"));
}

/// 1 通の複数文の、途中の文の結果。
#[test]
fn limit_applies_within_a_multi_statement_message() {
    let request = query(&format!("{}; {LARGE}; SELECT 1", WRITE[1]));
    limit_applies_while_sending(false, &[], &request);
}

/// `Sync` の前の結果。
#[test]
fn limit_applies_before_sync() {
    let request = [execute(WRITE[1]), execute(LARGE), sync()].concat();
    limit_applies_while_sending(false, &[], &request);
}

/// 行ロックだけを持つトランザクション。
#[test]
fn limit_applies_with_row_locks_only() {
    let setup = ["BEGIN", "SELECT id FROM documents WHERE id = 1 FOR UPDATE"];
    limit_applies_while_sending(false, &setup, &query(LARGE));
}

/// 読み取りだけの結果は、上限を過ぎた後も最後まで届く。
fn result_completes_after_the_limit(tls: bool, setup: &[&str]) {
    with_limits(|limit| {
        let server = start(limit, limit + LOCK_WAIT_MARGIN, BLOBS);
        let mut peer = Peer::connect(server.addr, tls);
        peer.prepare(setup)?;
        peer.send(&query(LARGE));
        std::thread::sleep(limit + limit / 2);
        let bytes = peer.read_until_ready();
        if error_code(&bytes).as_deref() == Some("54000") {
            return Err(TooSlow("54000 before the first row".to_string()));
        }
        let kinds = message_kinds(&bytes);
        let rows = kinds.iter().filter(|k| **k == b'D').count();
        assert_eq!(rows, LARGE_ROWS as usize);
        assert!(kinds.ends_with(b"CZ"));
        Ok(())
    });
}

#[test]
fn limit_does_not_apply_to_read_only_transactions() {
    result_completes_after_the_limit(false, &["BEGIN", "SELECT id FROM documents LIMIT 1"]);
}

#[test]
fn limit_does_not_apply_outside_transactions_over_tls() {
    result_completes_after_the_limit(true, &[]);
}

/// 受け付けないメッセージで接続が閉じた後に、次の書き込みが通る。
#[test]
fn next_write_succeeds_after_a_rejected_message() {
    // Parse の本文が最小の長さに足りない・対応していない型。
    for request in [message(b'P', &[]), message(b'F', &[0; 8])] {
        let server = start(Duration::from_secs(60), Duration::from_millis(500), 1);
        let mut other = Peer::connect(server.addr, false);
        let mut peer = Peer::connect(server.addr, false);
        for sql in WRITE {
            peer.run(sql);
        }
        peer.send(&request);
        let mut head = [0u8; 1];
        peer.socket.read_exact(&mut head).expect("response");
        assert_eq!(&head, b"E");
        other.run(&insert_sql("documents", 2, "row"));
    }
}
