//! libpq の `target_session_attrs` の接続先判定（SQL-43・Issue #4529）。実プロセスのプライマリと
//! 読み取りレプリカへ接続直後の問い合わせを送り、値から求めた受理・拒否を期待表と突き合わせる。
//! 実物の libpq との照合は `scripts/target_session_attrs_compare.sh`（手動）。

use std::net::{SocketAddr, TcpStream};
use std::process::{Command, Stdio};
use std::time::Duration;

use super::common;
use super::replica_cli::{phc_for, run, s, write_credentials, ChildGuard, Primary};

const BIN: &str = env!("CARGO_BIN_EXE_wire-server");

/// 認証して ReadyForQuery まで読み、起動時の ParameterStatus の名前を返す。
fn connect(addr: SocketAddr) -> (TcpStream, Vec<String>) {
    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .expect("timeout");
    common::send_ssl_request_and_startup(&mut stream, "alice", "db");
    assert_eq!(common::read_auth_request_type(&mut stream), 3);
    common::send_password_message(&mut stream, "pw-alice");
    let mut names = Vec::new();
    loop {
        let (ty, body) = common::read_message(&mut stream);
        match ty {
            b'S' => names.push(
                String::from_utf8_lossy(body.split(|b| *b == 0).next().unwrap_or(&[])).into_owned(),
            ),
            b'Z' => return (stream, names),
            b'E' => panic!("startup failed: {body:?}"),
            _ => {}
        }
    }
}

/// 1 行 1 列の結果の（型 OID, テキスト値）。
fn scalar(stream: &mut TcpStream, sql: &str) -> (i32, String) {
    common::send_simple_query(stream, sql);
    let (mut oid, mut values) = (0, Vec::new());
    loop {
        let (ty, body) = common::read_message(stream);
        match ty {
            b'T' => {
                let end = 2 + body[2..].iter().position(|b| *b == 0).expect("nul");
                oid = i32::from_be_bytes(body[end + 7..end + 11].try_into().expect("oid"));
            }
            b'D' => values.push(String::from_utf8_lossy(&body[6..]).into_owned()),
            b'E' => panic!("{sql}: {}", String::from_utf8_lossy(&body)),
            b'Z' => break,
            _ => {}
        }
    }
    assert_eq!(values.len(), 1, "{sql}");
    (oid, values.remove(0))
}

/// libpq の判定を値から再現し、（read-write, read-only, primary, standby）の受理を返す。
fn accepted(addr: SocketAddr) -> [bool; 4] {
    let (mut stream, parameters) = connect(addr);
    for name in ["default_transaction_read_only", "in_hot_standby"] {
        assert!(!parameters.iter().any(|p| p == name), "{name} is reported");
    }
    let (oid, read_only) = scalar(&mut stream, "SHOW transaction_read_only");
    assert_eq!(oid, 25);
    let (oid, in_recovery) = scalar(&mut stream, "SELECT pg_catalog.pg_is_in_recovery()");
    assert_eq!(oid, 16);
    let (read_only, standby) = (read_only == "on", in_recovery == "t");
    [!read_only, read_only, !standby, standby]
}

#[test]
fn target_session_attrs_choose_between_primary_and_read_replica() {
    let primary = Primary::start("target-session-attrs");
    let base = primary.dir.join("base.redb");
    let o = run(&["backup", "--socket", s(&primary.sock), "--out", s(&base)]);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    let rdir = primary.dir.join("replica");
    std::fs::create_dir(&rdir).expect("replica dir");
    let rdb = rdir.join("replica.redb");
    std::fs::copy(&base, &rdb).expect("copy base");
    let cred = write_credentials(&rdir, 0o600);
    let users = rdir.join("users.txt");
    std::fs::write(&users, format!("alice:tenant-a:{}\n", phc_for("pw-alice"))).expect("users");
    let mut child = Command::new(BIN)
        .args([
            "--users",
            s(&users),
            "--db",
            s(&rdb),
            "--bind",
            "127.0.0.1:0",
        ])
        .args(["--replica-primary", &primary.repl.to_string()])
        .args(["--replica-credentials", s(&cred)])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn read replica");
    let (replica, _lines) =
        common::wait_for_listening_addr_and_lines(&mut child, Duration::from_secs(15));
    let _guard = ChildGuard(child);

    assert_eq!(accepted(primary.tenant), [true, false, true, false]);
    assert_eq!(accepted(replica), [false, true, false, true]);
}
