//! OID の払い出しが停止中の DB を起動したときの標準エラーの警告（Issue #4459）を、起動経路ごとに
//! バイナリ子プロセスで外形検証する。
//!
//! 印のある DB では固定文言がちょうど 1 行、印のない DB では 0 行。経路は、サーバー（既定・
//! `--search-engine`・`--durability none`）、`--change-log`、読み取りレプリカ、`replica` サブコマンド。
//! 一意な一時ディレクトリとポート 0 だけを使い、待機の上限以外に時間へ依存しない。

use crate::common;

use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use engine::storage::Storage;
use wire_server::oid_floor_opt::{STATE_UNREADABLE_STARTUP_WARNING, SUSPENDED_STARTUP_WARNING};

use super::replica_cli::{s, write_credentials, ChildGuard};

const BIN: &str = env!("CARGO_BIN_EXE_wire-server");
const WAIT: Duration = Duration::from_secs(15);

/// 新規の DB（印なし）。
fn plain_db(path: &Path) {
    drop(Storage::open(path).expect("open"));
}

/// 印のあるプライマリ側の DB。
fn suspended_db(path: &Path) {
    drop(Storage::open(path).expect("open"));
    let mut st = Storage::open(path).expect("reopen");
    st.advance_restore_generation().expect("advance");
    drop(st);
    assert!(is_suspended(path));
}

/// レプリカのベース（変更ログを一度有効にして、有効にしないまま開いた DB）。`mark` で印を付ける。
fn replica_base(path: &Path, mark: bool) {
    let mut st = Storage::open(path).expect("open");
    st.enable_change_log().expect("enable");
    drop(st);
    let mut st = Storage::open(path).expect("reopen");
    if mark {
        st.advance_restore_generation().expect("advance");
    }
    drop(st);
    assert_eq!(is_suspended(path), mark);
    let core = engine::core::EngineCore::from_storage(
        Storage::open(path).expect("open"),
        Box::new(engine::kernel::CpuScalarProvider),
    );
    core.with_read_replica().expect("replica base");
}

fn is_suspended(path: &Path) -> bool {
    Storage::open(path)
        .expect("open")
        .oid_floor_status()
        .expect("status")
        .suspended
}

/// 警告の件数と、旧文言・他の警告が混ざらないことを確かめる。
fn assert_warning(lines: &[String], expect_suspended: bool, db: &Path) {
    let n = lines
        .iter()
        .filter(|l| *l == SUSPENDED_STARTUP_WARNING)
        .count();
    assert_eq!(n, usize::from(expect_suspended), "{lines:?}");
    assert!(
        !lines.iter().any(|l| l == STATE_UNREADABLE_STARTUP_WARNING),
        "{lines:?}"
    );
    assert!(
        !lines.iter().any(|l| l.contains("assignment skipped")),
        "{lines:?}"
    );
    let db_str = db.to_str().expect("utf-8");
    assert!(!lines.iter().any(|l| l.contains(db_str)), "{lines:?}");
}

/// サーバーを起動し、listening 行（または EOF・上限）までの標準エラーの行を返す。
fn server_lines(db: &Path, users: &str, extra: &[&str]) -> Vec<String> {
    let mut child = Command::new(BIN)
        .args(["--users", users, "--db", s(db), "--bind", "127.0.0.1:0"])
        .args(extra)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn wire-server");
    let mut drain = common::drain_stderr(&mut child);
    let guard = ChildGuard(child);
    let (_, lines) = drain.wait_for_listening(WAIT);
    drop(guard);
    lines
}

/// `replica` サブコマンドを起動し、`started` 行までの標準エラーの行を返す。
fn replica_lines(db: &Path, primary: SocketAddr, cred: &Path) -> Vec<String> {
    let (guard, lines) = super::replica_cli::spawn_replica(db, primary, cred, &[]);
    let deadline = Instant::now() + WAIT;
    loop {
        let snap = lines.snapshot();
        if snap.iter().any(|l| l == "wire-server: replica: started") || Instant::now() > deadline {
            drop(guard);
            return snap;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

struct Fx {
    _fx: common::TempFixtureDir,
    dir: std::path::PathBuf,
    users: String,
}

fn fixture(label: &str) -> Fx {
    let fx = common::TempFixtureDir::new(label);
    let users = fx.users_path_str();
    common::write_empty_user_store(&users);
    let dir = Path::new(&fx.db_path_str())
        .parent()
        .expect("parent")
        .to_path_buf();
    Fx {
        _fx: fx,
        dir,
        users,
    }
}

#[test]
fn server_warns_once_on_every_open_branch_when_suspended() {
    let fx = fixture("oid-startup-primary");
    let db = fx.dir.join("p.redb");
    suspended_db(&db);
    let variants: [&[&str]; 4] = [
        &[],
        &["--search-engine", "hnsw"],
        &["--durability", "none"],
        &["--durability", "none", "--search-engine", "hnsw"],
    ];
    for extra in variants {
        let lines = server_lines(&db, &fx.users, extra);
        assert!(
            lines.iter().any(|l| l.contains("listening on")),
            "{lines:?}"
        );
        assert_warning(&lines, true, &db);
    }
}

#[test]
fn server_is_silent_when_not_suspended() {
    let fx = fixture("oid-startup-primary-clear");
    let db = fx.dir.join("p.redb");
    plain_db(&db);
    let lines = server_lines(&db, &fx.users, &[]);
    assert!(
        lines.iter().any(|l| l.contains("listening on")),
        "{lines:?}"
    );
    assert_warning(&lines, false, &db);
}

#[test]
fn change_log_server_warns_only_when_suspended() {
    let fx = fixture("oid-startup-change-log");
    let marked = fx.dir.join("m.redb");
    suspended_db(&marked);
    let lines = server_lines(&marked, &fx.users, &["--change-log"]);
    assert_warning(&lines, true, &marked);
    let clear = fx.dir.join("c.redb");
    plain_db(&clear);
    let lines = server_lines(&clear, &fx.users, &["--change-log"]);
    assert!(
        lines.iter().any(|l| l.contains("listening on")),
        "{lines:?}"
    );
    assert_warning(&lines, false, &clear);
}

#[test]
fn read_replica_server_warns_only_when_suspended() {
    let fx = fixture("oid-startup-read-replica");
    let dummy = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = dummy.local_addr().expect("addr").to_string();
    let cred = write_credentials(&fx.dir, 0o600);
    for mark in [true, false] {
        let db = fx.dir.join(format!("r-{mark}.redb"));
        replica_base(&db, mark);
        let lines = server_lines(
            &db,
            &fx.users,
            &[
                "--replica-primary",
                &addr,
                "--replica-credentials",
                s(&cred),
            ],
        );
        assert_warning(&lines, mark, &db);
    }
}

#[test]
fn replica_subcommand_warns_only_when_suspended() {
    let fx = fixture("oid-startup-replica-cmd");
    let dummy = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = dummy.local_addr().expect("addr");
    let cred = write_credentials(&fx.dir, 0o600);
    for mark in [true, false] {
        let db = fx.dir.join(format!("s-{mark}.redb"));
        replica_base(&db, mark);
        let lines = replica_lines(&db, addr, &cred);
        assert!(
            lines.iter().any(|l| l == "wire-server: replica: started"),
            "{lines:?}"
        );
        assert_warning(&lines, mark, &db);
    }
}
