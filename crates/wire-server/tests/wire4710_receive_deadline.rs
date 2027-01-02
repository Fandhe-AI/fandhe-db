//! トランザクションの時間の上限が、受信のどの位置でも平文と TLS で同じに効くこと
//! （Issue #4710。SQL-31・WIRE-5・WIRE-9 ポインタ）。時間に依存するので単独のファイルに置く。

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
use wire_server::tls::record::{read_record, ContentType, Record, RecordKind};

/// トランザクションの時間の上限。
const LIMIT: Duration = Duration::from_secs(1);
/// 接続が閉じるまでの上限（[`LIMIT`]・猶予 2 秒・応答の後の 1 秒と、環境の遅れの余裕 5 秒）。
const CLOSED_WITHIN: Duration = Duration::from_secs(9);
/// 2 本目の接続がライタを待つ上限。
const LOCK_WAIT: Duration = Duration::from_secs(5);
/// 送信の間隔。送り終えるまでの時間が [`LOCK_WAIT`] を十分に超えるように選ぶ。
const GAP: Duration = Duration::from_millis(30);

fn start() -> (SocketAddr, temp_db::CleanupGuard, common::UserStoreFile) {
    let path = temp_db::unique_db_path("wire4710-receive-deadline");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path)
        .expect("open storage")
        .with_write_lock_wait(LOCK_WAIT);
    storage
        .create_table(&TableSchema::new(
            "documents",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(3), false),
                ColumnDef::new("body", ColumnType::Text, false),
            ],
        ))
        .expect("create table");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_transaction_limits(engine::sql::transaction::TransactionLimits {
            max_duration: LIMIT,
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
    (addr, guard, users)
}

fn insert_sql(id: u32) -> String {
    format!(
        "INSERT INTO documents (id, embedding, body) VALUES ({id}, '[0.1,0.2,0.3]', 'row') \
         USING OPERATION_ID 'op-4710-{id}'"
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

/// `last` の型のメッセージまで読み、受け取った型の列を返す。
fn read_until(stream: &mut impl Read, last: u8) -> Vec<u8> {
    let mut kinds = Vec::new();
    loop {
        let mut head = [0u8; 5];
        stream.read_exact(&mut head).expect("message header");
        let len = i32::from_be_bytes([head[1], head[2], head[3], head[4]]);
        let mut body = vec![0u8; usize::try_from(len - 4).expect("length")];
        stream.read_exact(&mut body).expect("message body");
        kinds.push(head[0]);
        if head[0] == last {
            return kinds;
        }
    }
}

/// StartupMessage から最初の `ReadyForQuery` まで進める。
fn authenticate(stream: &mut (impl Read + Write)) {
    let params = b"user\0alice\0database\0tenant-a\0\0";
    let mut startup = Vec::new();
    startup.extend_from_slice(&(params.len() as i32 + 8).to_be_bytes());
    startup.extend_from_slice(&0x0003_0000i32.to_be_bytes());
    startup.extend_from_slice(params);
    stream.write_all(&startup).expect("startup");
    stream
        .write_all(&message(b'p', b"correct-horse\0"))
        .expect("password");
    read_until(stream, b'Z');
}

/// TLS で接続して認証を終え、トランザクションを開いて 1 行書く。
fn open_write_transaction(addr: SocketAddr, id: u32) -> tls_client::TlsTestChannel {
    let mut socket = TcpStream::connect(addr).expect("connect");
    socket.set_nodelay(true).expect("nodelay");
    socket
        .write_all(&[0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f])
        .expect("SSLRequest");
    let mut answer = [0u8; 1];
    socket.read_exact(&mut answer).expect("SSL answer");
    assert_eq!(&answer, b"S");
    let client = tls_client::drive_client_handshake_over_socket(&mut socket);
    let mut stream = tls_client::TlsTestChannel::new(client, socket);
    authenticate(&mut stream);
    stream.write_all(&query("BEGIN")).expect("BEGIN");
    assert_eq!(read_until(&mut stream, b'Z'), b"CZ");
    stream.write_all(&query(&insert_sql(id))).expect("INSERT");
    assert_eq!(read_until(&mut stream, b'Z'), b"CZ");
    stream
}

fn record_bytes(client: &mut tls_client::TestClient, payload: &[u8]) -> Vec<u8> {
    let records: Vec<Record> = client
        .sealer
        .seal_fragmented(ContentType::ApplicationData, payload)
        .expect("seal");
    let mut out = Vec::new();
    for r in &records {
        r.serialize_into(&mut out, RecordKind::Ciphertext)
            .expect("serialize");
    }
    out
}

/// 1 本目が `whole` と `partial` を送る間に上限を過ぎると、2 本目が書けること。
/// `expect_close` なら、1 本目に `54000` が届いて、送っている途中で接続が閉じることも確かめる。
fn writer_is_released_within_a_record(
    setup: impl FnOnce(&mut tls_client::TlsTestChannel),
    whole: &[u8],
    partial: &[u8],
    expect_close: bool,
) {
    let (addr, _guard, _users) = start();
    let mut other = TcpStream::connect(addr).expect("connect");
    authenticate(&mut other);
    let started = Instant::now();
    let mut stream = open_write_transaction(addr, 1);
    setup(&mut stream);
    let (mut client, mut socket) = stream.into_parts();
    if !whole.is_empty() {
        socket
            .write_all(&record_bytes(&mut client, whole))
            .expect("write");
    }
    let wire = record_bytes(&mut client, partial);
    assert!(GAP * u32::try_from(wire.len()).expect("length") > LOCK_WAIT * 2);
    let mut reader = socket.try_clone().expect("clone");
    // 閉じる前の応答を読み落とさないよう、送る前から読んでおく。
    let reading = expect_close.then(|| {
        std::thread::spawn(move || {
            let mut rest = Vec::new();
            if let Err(e) = reader.read_to_end(&mut rest) {
                assert_eq!(e.kind(), std::io::ErrorKind::ConnectionReset, "{e:?}");
            }
            (rest, Instant::now())
        })
    });
    let (stop, stopped) = mpsc::channel::<()>();
    let writer = std::thread::spawn(move || {
        for b in wire {
            if stopped.recv_timeout(GAP).is_ok() || socket.write_all(&[b]).is_err() {
                return;
            }
        }
    });

    common::send_simple_query(&mut other, &insert_sql(2));
    assert_eq!(common::read_command_complete(&mut other), "INSERT 0 1");
    common::read_ready_for_query(&mut other);

    if let Some(reading) = reading {
        let (rest, closed) = reading.join().expect("join");
        let elapsed = closed.duration_since(started);
        assert!(elapsed < CLOSED_WITHIN, "{elapsed:?}");
        let mut plain = Vec::new();
        let mut raw = rest.as_slice();
        while let Ok(Some(r)) = read_record(&mut raw, RecordKind::Ciphertext) {
            let inner = client.opener.open(&r).expect("valid record");
            if inner.content_type == ContentType::ApplicationData {
                plain.extend(inner.content);
            }
        }
        // 届くのは FATAL の ErrorResponse 1 つだけ。
        assert_eq!(plain.first(), Some(&b'E'), "{plain:?}");
        let length = i32::try_from(plain.len() - 1).expect("length");
        assert_eq!(plain.get(1..5), Some(&length.to_be_bytes()[..]));
        for field in [&b"SFATAL"[..], b"C54000"] {
            assert!(
                plain[5..].split(|b| *b == 0).any(|f| f == field),
                "{plain:?}"
            );
        }
    }
    let _ = stop.send(());
    writer.join().expect("join");

    // 上限を過ぎたトランザクションの行は残らない。
    common::send_simple_query(&mut other, "SELECT id FROM documents LIMIT 10");
    common::read_row_description(&mut other);
    assert_eq!(
        common::read_data_row(&mut other),
        vec![Some("2".to_string())]
    );
    assert_eq!(common::read_command_complete(&mut other), "SELECT 1");
}

/// `kind` のメッセージの先頭（型・長さ）。本文は `body_len` バイト。
fn head(kind: u8, body_len: usize) -> Vec<u8> {
    let mut out = vec![kind];
    out.extend_from_slice(&i32::try_from(body_len + 4).expect("length").to_be_bytes());
    out
}

#[test]
fn limit_applies_while_waiting_for_a_message() {
    let mut partial = head(b'Q', 400);
    partial.extend_from_slice(&[b' '; 400]);
    writer_is_released_within_a_record(|_| {}, &[], &partial, false);
}

#[test]
fn limit_applies_while_receiving_a_simple_query() {
    writer_is_released_within_a_record(|_| {}, &head(b'Q', 400), &[b' '; 400], true);
}

#[test]
fn limit_applies_while_receiving_an_extended_query_message() {
    writer_is_released_within_a_record(|_| {}, &head(b'P', 400), &[b' '; 400], true);
}

/// 拡張クエリの失敗の後、`Sync` まで読み捨てる間にも上限が効く。
#[test]
fn limit_applies_while_skipping_messages_until_sync() {
    let fail = |stream: &mut tls_client::TlsTestChannel| {
        stream.write_all(&query("SAVEPOINT s")).expect("SAVEPOINT");
        assert_eq!(read_until(stream, b'Z'), b"CZ");
        // 無い準備済み文への Bind で、Sync まで読み捨てる状態にする。
        stream
            .write_all(&message(b'B', &common::bind_body("", "missing")))
            .expect("Bind");
        assert_eq!(read_until(stream, b'E'), b"E");
    };
    writer_is_released_within_a_record(fail, &head(b'd', 400), &[b' '; 400], true);
}

#[test]
fn limit_applies_while_receiving_copy_data() {
    let copy = |stream: &mut tls_client::TlsTestChannel| {
        stream
            .write_all(&query(
                "COPY documents (id, embedding, body) FROM STDIN USING OPERATION_ID 'op-4710-copy'",
            ))
            .expect("COPY");
        assert_eq!(read_until(stream, b'G'), b"G");
    };
    writer_is_released_within_a_record(copy, &head(b'd', 400), &[b' '; 400], true);
    writer_is_released_within_a_record(copy, &[], &[b'd'; 400], true);
}
