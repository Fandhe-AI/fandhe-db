//! メッセージの受信中にトランザクションの時間の上限を過ぎたときの応答と接続の扱い（平文と TLS）
//! （Issue #4710。SQL-31・WIRE-11・WIRE-17 ポインタ）。時間に依存するので単独のファイルに置く。

#[path = "common/mod.rs"]
mod common;
#[path = "../../engine/src/test_util/temp_db.rs"]
mod temp_db;
#[path = "common/tls_client.rs"]
mod tls_client;

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;
use wire_server::auth::UserStore;
use wire_server::limits::ConnectionLimiter;
use wire_server::tls::record::{self, ContentType, Record, RecordKind};

/// トランザクションの時間の上限。準備や続きの送信が間に合わない環境では、次の値でやり直す。
const LIMITS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(4),
    Duration::from_secs(12),
];
/// 書き込みロックの待機上限は、時間の上限よりこれだけ長くする。
const LOCK_WAIT_MARGIN: Duration = Duration::from_secs(10);
const GAP: Duration = Duration::from_millis(30);
/// 上限の後に受信を続ける時間。
const GRACE: Duration = Duration::from_secs(2);
/// 応答を書いてから接続を閉じるまでの上限。
const DRAIN: Duration = Duration::from_secs(1);
/// 環境の遅れの余裕。
const MARGIN: Duration = Duration::from_secs(5);

struct Server {
    addr: SocketAddr,
    _db: temp_db::CleanupGuard,
    _users: common::UserStoreFile,
}

fn start(limit: Duration) -> Server {
    let path = temp_db::unique_db_path("wire4710-message-grace");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path)
        .expect("open storage")
        .with_write_lock_wait(limit + LOCK_WAIT_MARGIN);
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
    Server {
        addr,
        _db: guard,
        _users: users,
    }
}

/// 準備や続きの送信が、時間の上限か猶予に間に合わなかった。
struct TooSlow(String);

fn insert_sql(id: u32) -> String {
    format!(
        "INSERT INTO documents (id, embedding, body) VALUES ({id}, '[0.1,0.2,0.3]', 'row') \
         USING OPERATION_ID 'op-4710-{id}'"
    )
}

const COPY: &str =
    "COPY documents (id, embedding, body) FROM STDIN USING OPERATION_ID 'op-4710-copy'";

fn message(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut out = head(kind, body.len());
    out.extend_from_slice(body);
    out
}

/// 本文が `len` バイトのメッセージの、型と長さ。
fn head(kind: u8, len: usize) -> Vec<u8> {
    let mut out = vec![kind];
    out.extend_from_slice(&i32::try_from(len + 4).expect("length").to_be_bytes());
    out
}

fn query(sql: &str) -> Vec<u8> {
    message(b'Q', format!("{sql}\0").as_bytes())
}

fn sync() -> Vec<u8> {
    message(b'S', &[])
}

/// 無名の Parse・Bind・Execute。
fn execute(sql: &str, max_rows: i32) -> Vec<u8> {
    [
        message(b'P', &common::parse_body("", sql, 0)),
        message(b'B', &common::bind_body("", "")),
        message(b'E', &common::execute_body("", max_rows)),
    ]
    .concat()
}

fn copy_row() -> Vec<u8> {
    message(b'd', b"11\t[0.1,0.2,0.3]\trow\n")
}

enum Channel {
    Plain(TcpStream),
    Tls(Box<tls_client::TlsTestChannel>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Transport {
    Plain,
    Tls,
    /// TLS で、上限をまたぐ位置が 1 つのレコードの途中になる。
    TlsInsideRecord,
}

/// 認証を終えた接続。
struct Peer(Channel);

impl Peer {
    fn connect(addr: SocketAddr, tls: bool) -> Self {
        let mut socket = TcpStream::connect(addr).expect("connect");
        socket.set_nodelay(true).expect("nodelay");
        let channel = if tls {
            socket
                .write_all(&[0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f])
                .expect("SSLRequest");
            let mut answer = [0u8; 1];
            socket.read_exact(&mut answer).expect("SSL answer");
            assert_eq!(&answer, b"S");
            let client = tls_client::drive_client_handshake_over_socket(&mut socket);
            Channel::Tls(Box::new(tls_client::TlsTestChannel::new(client, socket)))
        } else {
            Channel::Plain(socket)
        };
        let mut peer = Self(channel);
        let params = b"user\0alice\0database\0tenant-a\0\0";
        let mut startup = (params.len() as i32 + 8).to_be_bytes().to_vec();
        startup.extend_from_slice(&0x0003_0000i32.to_be_bytes());
        startup.extend_from_slice(params);
        startup.extend(message(b'p', b"correct-horse\0"));
        peer.send(&startup);
        peer.read_until(b'Z');
        peer
    }

    fn send(&mut self, bytes: &[u8]) {
        match &mut self.0 {
            Channel::Plain(s) => s.write_all(bytes),
            Channel::Tls(s) => s.write_all(bytes),
        }
        .expect("write");
    }

    /// TLS の接続で、`bytes` のレコードの前半だけを送り、残りのバイト列を返す。
    fn send_half_record(&mut self, bytes: &[u8]) -> Vec<u8> {
        let Channel::Tls(s) = &mut self.0 else {
            panic!("a TLS connection is required");
        };
        let mut sealed = seal(s.client_mut(), bytes);
        let rest = sealed.split_off(sealed.len() / 2);
        self.send_raw(&sealed);
        rest
    }

    /// 暗号化せずに、そのままソケットへ書く。
    fn send_raw(&mut self, bytes: &[u8]) {
        match &mut self.0 {
            Channel::Plain(s) => s.write_all(bytes),
            Channel::Tls(s) => s.socket_mut().write_all(bytes),
        }
        .expect("write");
    }

    fn read_exact(&mut self, buf: &mut [u8]) -> std::io::Result<()> {
        match &mut self.0 {
            Channel::Plain(s) => s.read_exact(buf),
            Channel::Tls(s) => s.read_exact(buf),
        }
    }

    fn read_message(&mut self) -> std::io::Result<(u8, Vec<u8>)> {
        let mut head = [0u8; 5];
        self.read_exact(&mut head)?;
        let len = i32::from_be_bytes([head[1], head[2], head[3], head[4]]);
        let mut body = vec![0u8; usize::try_from(len - 4).expect("length")];
        self.read_exact(&mut body)?;
        Ok((head[0], body))
    }

    /// `last` の型か、接続を閉じるエラーまで読む。
    fn read_until(&mut self, last: u8) -> Vec<(u8, Vec<u8>)> {
        let mut messages = Vec::new();
        loop {
            let message = self.read_message().expect("message");
            let done = message.0 == last || is_fatal(&message);
            messages.push(message);
            if done {
                return messages;
            }
        }
    }

    /// 簡易クエリを 1 つ実行し、エラーの SQLSTATE を返す。
    fn run(&mut self, sql: &str) -> Option<String> {
        self.send(&query(sql));
        sqlstate(&self.read_until(b'Z'))
    }

    /// トランザクションの準備。`last` の型の応答まで進める。
    fn prepare(&mut self, bytes: &[u8], last: u8) -> Result<(), TooSlow> {
        self.send(bytes);
        loop {
            let message = self.read_message().expect("message");
            match message.0 {
                b'E' => {
                    let code = sqlstate(&[message]);
                    assert_eq!(code.as_deref(), Some("54000"), "setup failed");
                    return Err(TooSlow("54000 in setup".to_string()));
                }
                kind if kind == last => return Ok(()),
                _ => {}
            }
        }
    }
}

fn has_field(body: &[u8], field: &[u8]) -> bool {
    body.split(|b| *b == 0).any(|f| f == field)
}

fn is_fatal((kind, body): &(u8, Vec<u8>)) -> bool {
    *kind == b'E' && has_field(body, b"SFATAL")
}

fn sqlstate(messages: &[(u8, Vec<u8>)]) -> Option<String> {
    let (_, body) = messages.iter().find(|(kind, _)| *kind == b'E')?;
    body.split(|b| *b == 0)
        .find_map(|f| f.strip_prefix(b"C"))
        .map(|code| String::from_utf8_lossy(code).into_owned())
}

fn kinds(messages: &[(u8, Vec<u8>)]) -> Vec<u8> {
    messages.iter().map(|(kind, _)| *kind).collect()
}

/// `transports` のそれぞれで、時間の上限を延ばしながら、間に合うまで `attempt` を試す。
fn with_limits(
    transports: &[Transport],
    attempt: impl Fn(Duration, Transport) -> Result<(), TooSlow> + Sync,
) {
    std::thread::scope(|scope| {
        for &transport in transports {
            let attempt = &attempt;
            scope.spawn(move || {
                let mut reasons = Vec::new();
                for limit in LIMITS {
                    match attempt(limit, transport) {
                        Ok(()) => return,
                        Err(TooSlow(reason)) => reasons.push(format!("limit {limit:?}: {reason}")),
                    }
                }
                panic!("{transport:?}: {reasons:?}");
            });
        }
    });
}

/// `setup`（送る列と、待つ応答の型）の後、`first` と `rest` の間に上限を過ぎると、`54000` と
/// `ReadyForQuery`（状態は `status`）が返り、接続を続けて使えること。
fn connection_continues(setup: &[(Vec<u8>, u8)], first: &[u8], rest: &[u8], status: u8) {
    use Transport::{Plain, Tls, TlsInsideRecord};
    with_limits(&[Plain, Tls, TlsInsideRecord], |limit, transport| {
        let server = start(limit);
        let mut other = Peer::connect(server.addr, false);
        assert_eq!(other.run(&insert_sql(1)), None);
        assert_eq!(other.run(&insert_sql(2)), None);
        let mut peer = Peer::connect(server.addr, transport != Plain);
        let started = Instant::now();
        for (bytes, last) in setup {
            peer.prepare(bytes, *last)?;
        }
        if !first.is_empty() {
            peer.send(first);
        }
        let rest = match transport {
            TlsInsideRecord => peer.send_half_record(rest),
            _ => rest.to_vec(),
        };
        // 書き込みは、1 本目の上限まで待つ。
        assert_eq!(other.run(&insert_sql(3)), None);
        match transport {
            TlsInsideRecord => peer.send_raw(&rest),
            _ => peer.send(&rest),
        }
        let sent = started.elapsed();

        let messages = peer.read_until(b'Z');
        if messages.iter().any(is_fatal) {
            // 上限は `started` より後に数え始めるので、ここまでに送っていれば猶予の内に届いている。
            assert!(
                sent >= limit + GRACE / 2,
                "closed although sent at {sent:?}"
            );
            return Err(TooSlow(format!("the rest was sent at {sent:?}")));
        }
        assert_eq!(sqlstate(&messages).as_deref(), Some("54000"));
        assert_eq!(kinds(&messages), b"EZ");
        assert_eq!(messages.last().map(|m| m.1.clone()), Some(vec![status]));
        if status == b'E' {
            assert_eq!(peer.run("SELECT 1").as_deref(), Some("25P02"));
            assert_eq!(peer.run("ROLLBACK"), None);
        }
        assert_eq!(peer.run(&insert_sql(4)), None);

        // 上限を過ぎたトランザクションの行は残らない。
        peer.send(&query("SELECT id FROM documents LIMIT 20"));
        let mut ids: Vec<String> = peer
            .read_until(b'Z')
            .iter()
            .filter(|(kind, _)| *kind == b'D')
            .map(|(_, body)| String::from_utf8_lossy(&body[6..]).into_owned())
            .collect();
        ids.sort();
        assert_eq!(ids, ["1", "2", "3", "4"]);
        Ok(())
    });
}

fn split(bytes: &[u8]) -> (&[u8], &[u8]) {
    bytes.split_at(bytes.len() / 2)
}

/// 明示トランザクションを開いて 1 行書き、`more` を続ける。
fn in_transaction(more: &[(Vec<u8>, u8)]) -> Vec<(Vec<u8>, u8)> {
    let mut setup = vec![(query("BEGIN"), b'Z'), (query(&insert_sql(10)), b'Z')];
    setup.extend_from_slice(more);
    setup
}

/// `Sync` の前に 1 行書く。
fn in_section(more: &[(Vec<u8>, u8)]) -> Vec<(Vec<u8>, u8)> {
    let mut setup = vec![(execute(&insert_sql(10), 0), b'C')];
    setup.extend_from_slice(more);
    setup
}

#[test]
fn simple_query_reports_the_limit() {
    let request = query("SELECT id FROM documents LIMIT 5");
    let (first, rest) = split(&request);
    connection_continues(&in_transaction(&[]), first, rest, b'E');
}

#[test]
fn extended_query_reports_the_limit() {
    let parse = message(
        b'P',
        &common::parse_body("", "SELECT id FROM documents LIMIT 5", 0),
    );
    let (first, rest) = split(&parse);
    let rest = [rest, &sync()].concat();
    connection_continues(&in_transaction(&[]), first, &rest, b'E');
}

/// 実行を始めた portal の続きは返さない。
#[test]
fn started_portal_reports_the_limit() {
    let setup = in_transaction(&[(execute("SELECT id FROM documents LIMIT 5", 1), b's')]);
    let request = message(b'E', &common::execute_body("", 1));
    let (first, rest) = split(&request);
    let rest = [rest, &sync()].concat();
    connection_continues(&setup, first, &rest, b'E');
}

/// `Sync` の区間は、区間の全体が取り消される。
#[test]
fn sync_section_reports_the_limit() {
    let bind = message(b'B', &common::bind_body("", ""));
    let (first, rest) = split(&bind);
    let rest = [rest, &sync()].concat();
    connection_continues(&in_section(&[]), first, &rest, b'I');
    let sync = sync();
    let (first, rest) = split(&sync);
    connection_continues(&in_section(&[]), first, rest, b'I');
}

/// 区間が失われた後の `COPY` のメッセージは、`Sync` まで読み捨てる（WIRE-21 ポインタ）。
#[test]
fn copy_messages_after_a_lost_section_are_skipped() {
    let row = copy_row();
    for end in [message(b'c', &[]), message(b'f', b"stop\0")] {
        let whole = [&row[..], &end, &sync()].concat();
        connection_continues(&in_section(&[]), &[], &whole, b'I');
        connection_continues(&in_section(&[]), &[], &[end, sync()].concat(), b'I');
        // 長さの途中で上限を過ぎる。
        connection_continues(&in_section(&[]), &whole[..3], &whole[3..], b'I');
    }
}

#[test]
fn copy_reports_the_limit() {
    let setup = in_transaction(&[(query(COPY), b'G')]);
    let row = copy_row();
    let (first, rest) = split(&row);
    let done = [rest, &message(b'c', &[])].concat();
    connection_continues(&setup, first, &done, b'E');
    let fail = [rest, &message(b'f', b"stop\0")].concat();
    connection_continues(&setup, first, &fail, b'E');
}

/// 暗黙のトランザクションの `COPY` も、上限の後の `CopyDone` では確定しない。
#[test]
fn copy_in_an_implicit_transaction_reports_the_limit() {
    let message_setup = [(query(&format!("{}; {COPY}", insert_sql(10))), b'G')];
    connection_continues(&message_setup, &copy_row(), &message(b'c', &[]), b'I');
    let section = in_section(&[(execute(COPY, 0), b'G')]);
    let done = [message(b'c', &[]), sync()].concat();
    connection_continues(&section, &copy_row(), &done, b'I');
}

/// 上限の後の猶予の間に受信が終わらなければ、`54000` の後に接続が閉じること。
fn connection_closes(setup: &[(Vec<u8>, u8)], first: &[u8], repeated: &[u8]) {
    with_limits(&[Transport::Plain, Transport::Tls], |limit, transport| {
        let server = start(limit);
        let mut other = Peer::connect(server.addr, false);
        let mut peer = Peer::connect(server.addr, transport != Transport::Plain);
        let started = Instant::now();
        for (bytes, last) in setup {
            peer.prepare(bytes, *last)?;
        }
        let (mut client, mut socket) = match peer.0 {
            Channel::Plain(s) => (None, s),
            Channel::Tls(s) => {
                let (client, socket) = s.into_parts();
                (Some(client), socket)
            }
        };
        let mut wire = |bytes: &[u8]| match &mut client {
            Some(client) => seal(client, bytes),
            None => bytes.to_vec(),
        };
        let mut writer = socket.try_clone().expect("clone");
        // 閉じる前の応答を読み落とさないよう、送る前から読んでおく。
        let reading = std::thread::spawn(move || {
            let mut raw = Vec::new();
            if let Err(e) = socket.read_to_end(&mut raw) {
                assert_eq!(e.kind(), std::io::ErrorKind::ConnectionReset, "{e:?}");
            }
            (raw, Instant::now())
        });
        writer.write_all(&wire(first)).expect("write");
        let sent = started.elapsed();
        if sent >= limit {
            writer.shutdown(std::net::Shutdown::Both).expect("shutdown");
            reading.join().expect("join");
            return Err(TooSlow(format!("the message started at {sent:?}")));
        }
        let count = (limit + LOCK_WAIT_MARGIN).as_millis() / GAP.as_millis();
        let chunks: Vec<Vec<u8>> = (0..count).map(|_| wire(repeated)).collect();
        let (stop, stopped) = mpsc::channel::<()>();
        let sending = std::thread::spawn(move || {
            for chunk in chunks {
                if writer.write_all(&chunk).is_err() || stopped.recv_timeout(GAP).is_ok() {
                    return;
                }
            }
        });
        assert_eq!(other.run(&insert_sql(3)), None);
        let (raw, closed) = reading.join().expect("join");
        let _ = stop.send(());
        sending.join().expect("join");

        let elapsed = closed.duration_since(started);
        assert!(elapsed < limit + GRACE + DRAIN + MARGIN, "{elapsed:?}");
        let plain = match &mut client {
            Some(client) => open(client, &raw),
            None => raw,
        };
        let messages = messages(&plain);
        assert_eq!(kinds(&messages), b"E");
        assert!(messages.iter().all(is_fatal), "{messages:?}");
        assert_eq!(sqlstate(&messages).as_deref(), Some("54000"));
        Ok(())
    });
}

fn seal(client: &mut tls_client::TestClient, payload: &[u8]) -> Vec<u8> {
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

/// 届いた TLS のレコードを復号し、アプリケーションデータだけをつなげる。
fn open(client: &mut tls_client::TestClient, mut raw: &[u8]) -> Vec<u8> {
    let mut plain = Vec::new();
    while let Ok(Some(r)) = record::read_record(&mut raw, RecordKind::Ciphertext) {
        let inner = client.opener.open(&r).expect("valid record");
        if inner.content_type == ContentType::ApplicationData {
            plain.extend(inner.content);
        }
    }
    plain
}

/// 先頭から、そろっているメッセージの型と本文を取り出す。
fn messages(mut bytes: &[u8]) -> Vec<(u8, Vec<u8>)> {
    let mut messages = Vec::new();
    while let [kind, a, b, c, d, ..] = *bytes {
        let len = usize::try_from(i32::from_be_bytes([a, b, c, d])).expect("length");
        let (Some(body), Some(rest)) = (bytes.get(5..1 + len), bytes.get(1 + len..)) else {
            break;
        };
        messages.push((kind, body.to_vec()));
        bytes = rest;
    }
    messages
}

#[test]
fn connection_closes_when_a_simple_query_does_not_complete() {
    connection_closes(&in_transaction(&[]), &head(b'Q', 4_000), b" ");
}

#[test]
fn connection_closes_when_an_extended_query_message_does_not_complete() {
    connection_closes(&in_transaction(&[]), &head(b'P', 4_000), b" ");
}

/// `COPY` の猶予は、残りの全体で 1 回だけ。
#[test]
fn connection_closes_when_copy_does_not_complete() {
    let setup = in_transaction(&[(query(COPY), b'G')]);
    connection_closes(&setup, &head(b'd', 4_000), b" ");
    connection_closes(&setup, &copy_row(), &message(b'd', b""));
}
