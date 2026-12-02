//! ブートストラップ済みテナントの永続 DDL フラグ（`--ddl-allowed-users` の列挙 ∧ カタログの `ddl_flag`）を通した
//! 束縛ロールが、DDL を積んだ明示 Tx で拡張クエリ（`COPY` を含む）を流す経路を、生バイトのクライアント越しに固定する
//! （SQL-80・WIRE-17 のポインタ、Issue #3816。親 #3696。設計記録: `docs/design/explicit-transaction.md`
//! 「#3816 の実装記録」）。
//!
//! `wire_sql3744_owner_equivalent_extended_after_ddl.rs` は `CREATE ROLE` で先にロールを作って `bootstrap_users_file`
//! を通さずに起動するため、`handshake.rs` の `catalog_role.bootstrapped == false`（列挙だけで判定する腕）しか通らない。
//! 本ファイルは `main.rs` と同じ順序（列挙の適用 → `sync_login_names` → `bootstrap_users_file` → 同じ `UserStore` で listen）で
//! 起動し、`bootstrapped == true`（列挙 ∧ 永続フラグ）の腕を実接続で通す。永続フラグは 1 回目の起動の列挙だけで決まり、
//! 2 回目以降の起動の列挙は合成条件の片側だけを動かす。
//!
//! 比べるのは応答の列（`RowDescription` の有無・`DataRow`・`CommandComplete`・`ErrorResponse` の SQLSTATE と文言・
//! `ReadyForQuery` の状態）。サーバーはポート 0・一意な一時 DB で独立させる。

use crate::common;
use crate::temp_db;

use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;
use wire_server::auth::bootstrap::BootstrapSummary;
use wire_server::auth::UserStore;
use wire_server::limits::ConnectionLimiter;

use common::*;

/// 1 つの DB（`EngineCore`）と users ファイル。`boot` を複数回呼んで「再起動」を再現する。
struct World {
    core: Arc<EngineCore>,
    users: UserStoreFile,
    _db: temp_db::CleanupGuard,
}

impl World {
    /// users ファイルは alice・dave（tenant-a）、bob（tenant-b）、carol（tenant-c）の 4 行（行番号 1〜4）。
    /// `CREATE ROLE` は発行しない（先にロール表を作ると legacy 扱いでブートストラップが見送られる）。
    fn new(label: &str) -> Self {
        let path = temp_db::unique_db_path(label);
        let guard = temp_db::CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        let core = Arc::new(EngineCore::from_storage(
            storage,
            Box::new(CpuScalarProvider),
        ));
        let users = write_user_store_file(&[
            ("alice", "tenant-a", "pw-alice"),
            ("dave", "tenant-a", "pw-dave"),
            ("bob", "tenant-b", "pw-bob"),
            ("carol", "tenant-c", "pw-carol"),
        ]);
        Self {
            core,
            users,
            _db: guard,
        }
    }

    /// `main.rs` と同じ順序で 1 回の「起動」を行い、接続先とブートストラップの結果を返す。
    fn boot(&self, cli: &[&str]) -> (SocketAddr, BootstrapSummary) {
        let mut store = UserStore::load_from_file(&self.users).expect("valid user store");
        if !cli.is_empty() {
            let names: Vec<String> = cli.iter().map(|s| s.to_string()).collect();
            store = store
                .with_ddl_allowed_users(&names)
                .expect("ddl principals must reference known users");
        }
        let store = Arc::new(store);
        self.core.sync_login_names().expect("sync login names");
        let summary = wire_server::auth::bootstrap::bootstrap_users_file(&store, &self.core)
            .expect("bootstrap");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local addr");
        let (core, limiter) = (Arc::clone(&self.core), ConnectionLimiter::new(16));
        std::thread::spawn(move || {
            wire_server::server::accept_loop_with_engine(
                listener,
                store,
                core,
                limiter,
                Duration::from_secs(5),
            );
        });
        (addr, summary)
    }

    /// 確定済みの状態を in-process で入れる。必ず 1 回目の `boot` の後に呼ぶ。
    fn seed(&self, tenant: &str, sql: &str) {
        let ctx = engine::policy::PolicyContext::with_visibilities(
            tenant,
            [
                engine::storage::Visibility::Public,
                engine::storage::Visibility::Private,
            ],
        )
        .expect("ctx");
        let mut session = engine::sql::mode::SessionState::default();
        session.allow_ddl();
        self.core
            .execute_sql_in_session(&ctx, &mut session, sql)
            .unwrap_or_else(|e| panic!("{sql} must succeed: {e}"));
    }
}

fn connect(addr: SocketAddr, user: &str) -> TcpStream {
    authenticate_to_ready_for_query(addr, user, &format!("pw-{user}"))
}

/// 1 回の問い合わせに対する応答の全体（`ReadyForQuery` まで）。
#[derive(Debug, PartialEq, Clone, Default)]
struct Resp {
    tags: Vec<String>,
    /// `RowDescription` を受けたか。
    described: bool,
    rows: Vec<String>,
    /// `COPY TO` のデータ行（`CopyData` の本文）。
    out_rows: Vec<String>,
    /// 最初の ErrorResponse の SQLSTATE とメッセージ。
    err: Option<(String, String)>,
    copy_in: bool,
    copy_out: bool,
    status: u8,
}

fn error_fields(body: &[u8]) -> (String, String) {
    let (mut code, mut msg) = (String::new(), String::new());
    let mut rest = body;
    while let Some((&kind, tail)) = rest.split_first() {
        if kind == 0 {
            break;
        }
        let end = tail.iter().position(|b| *b == 0).expect("terminated field");
        let value = String::from_utf8_lossy(&tail[..end]).to_string();
        match kind {
            b'C' => code = value,
            b'M' => msg = value,
            _ => {}
        }
        rest = &tail[end + 1..];
    }
    (code, msg)
}

/// `DataRow` の本文（Int16 列数・(Int32 長さ・本文)*）を `,` 区切りの文字列にする。
fn data_row(body: &[u8]) -> String {
    let n = i16::from_be_bytes([body[0], body[1]]) as usize;
    let mut pos = 2;
    let mut cells = Vec::new();
    for _ in 0..n {
        let len = i32::from_be_bytes([body[pos], body[pos + 1], body[pos + 2], body[pos + 3]]);
        pos += 4;
        if len < 0 {
            cells.push("NULL".to_string());
        } else {
            let end = pos + len as usize;
            cells.push(String::from_utf8_lossy(&body[pos..end]).to_string());
            pos = end;
        }
    }
    cells.join(",")
}

/// `ReadyForQuery` まで読む。`CopyInResponse` を受けたら `data` を送って `CopyDone`。copy-in の完了後に
/// `resync` なら Sync をもう 1 つ送る（copy-in 中に届いた最初の Sync は無視されるため）。
fn read_resp(s: &mut TcpStream, data: Option<&[u8]>, resync: bool) -> Resp {
    let mut r = Resp::default();
    loop {
        let (kind, body) = read_message(s);
        match kind {
            b'C' => {
                r.tags
                    .push(String::from_utf8_lossy(&body[..body.len() - 1]).to_string());
                if r.copy_in && resync {
                    send_length_prefixed_message(s, b'S', b"");
                }
            }
            b'E' => {
                r.err.get_or_insert_with(|| error_fields(&body));
            }
            b'T' => r.described = true,
            b'D' => r.rows.push(data_row(&body)),
            b'G' => {
                r.copy_in = true;
                let d = data.expect("CopyInResponse must not be sent");
                send_length_prefixed_message(s, b'd', d);
                send_length_prefixed_message(s, b'c', b"");
            }
            b'H' => r.copy_out = true,
            b'd' => r
                .out_rows
                .push(String::from_utf8_lossy(&body).trim_end().replace('\t', "|")),
            b'Z' => {
                r.status = *body.last().expect("status");
                return r;
            }
            _ => {}
        }
    }
}

fn simple(s: &mut TcpStream, sql: &str) -> Resp {
    simple_with(s, sql, None)
}

fn simple_with(s: &mut TcpStream, sql: &str, data: Option<&[u8]>) -> Resp {
    send_simple_query(s, sql);
    read_resp(s, data, false)
}

fn describe_body(kind: u8, name: &str) -> Vec<u8> {
    let mut b = vec![kind];
    b.extend_from_slice(name.as_bytes());
    b.push(0);
    b
}

/// psql `\bind` 相当: unnamed の Parse・Bind・Describe(Portal)・Execute・Sync を一括で送る。
fn bind_shape(s: &mut TcpStream, sql: &str) -> Resp {
    bind_shape_with(s, sql, None)
}

fn bind_shape_with(s: &mut TcpStream, sql: &str, data: Option<&[u8]>) -> Resp {
    send_length_prefixed_message(s, b'P', &parse_body("", sql, 0));
    send_length_prefixed_message(s, b'B', &bind_body("", ""));
    send_length_prefixed_message(s, b'D', &describe_body(b'P', ""));
    send_length_prefixed_message(s, b'E', &execute_body("", 0));
    send_length_prefixed_message(s, b'S', b"");
    read_resp(s, data, true)
}

/// 名前付き: Parse → Describe(Statement) → Bind → Execute → Sync。
fn named_shape(s: &mut TcpStream, sql: &str) -> Resp {
    // 接続内で名前を使い回さない（同名の準備済み文は `08P01`）。
    static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let name = format!(
        "st3816_{}",
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let name = name.as_str();
    send_length_prefixed_message(s, b'P', &parse_body(name, sql, 0));
    send_length_prefixed_message(s, b'D', &describe_body(b'S', name));
    send_length_prefixed_message(s, b'B', &bind_body("", name));
    send_length_prefixed_message(s, b'E', &execute_body("", 0));
    send_length_prefixed_message(s, b'S', b"");
    read_resp(s, None, true)
}

/// Describe を挟まない拡張クエリ（`COPY` 用。Parse・Bind・Execute・Sync）。
fn extended_copy(s: &mut TcpStream, sql: &str, data: Option<&[u8]>) -> Resp {
    send_length_prefixed_message(s, b'P', &parse_body("", sql, 0));
    send_length_prefixed_message(s, b'B', &bind_body("", ""));
    send_length_prefixed_message(s, b'E', &execute_body("", 0));
    send_length_prefixed_message(s, b'S', b"");
    read_resp(s, data, true)
}

const IN_TX: u8 = b'T';
const IN_ERR: u8 = b'E';
const IDLE: u8 = b'I';

fn ok(s: &mut TcpStream, sql: &str, tag: &str, status: u8) {
    let r = simple(s, sql);
    assert_eq!(r.err, None, "{sql}");
    assert_eq!(r.tags, [tag], "{sql}");
    assert_eq!(r.status, status, "{sql}");
}

/// 表の DDL（`tb` の作成と列追加）を積む。
const DDL: [(&str, &str); 2] = [
    ("CREATE TABLE tb (n INTEGER, m INTEGER)", "CREATE TABLE"),
    ("ALTER TABLE tb ADD COLUMN k INTEGER", "ALTER TABLE"),
];

fn apply_ddl(s: &mut TcpStream, status: u8) {
    for (sql, tag) in DDL {
        ok(s, sql, tag, status);
    }
}

/// DDL 済みの接続で、`\bind` 形・名前付き形・簡易クエリ・拡張クエリの `COPY` を流した応答の列を返す。
/// 各形の SELECT・COPY TO は簡易クエリと一致することをその場で確かめる。
fn dml_script(s: &mut TcpStream) -> Vec<Resp> {
    let mut out = Vec::new();
    let ins1 = bind_shape(
        s,
        "INSERT INTO tb (n, m, k) VALUES (1, 1, 1) USING OPERATION_ID 'w3816-1'",
    );
    assert_eq!(
        (ins1.err.clone(), ins1.tags.clone()),
        (None, vec!["INSERT 0 1".to_string()])
    );
    assert_eq!(ins1.status, IN_TX);
    let ins2 = named_shape(
        s,
        "INSERT INTO tb (n, m, k) VALUES (2, 2, 2) USING OPERATION_ID 'w3816-2'",
    );
    assert_eq!(ins2.tags, ["INSERT 0 1"]);
    let ins3 = simple(
        s,
        "INSERT INTO tb (n, m, k) VALUES (3, 3, 3) USING OPERATION_ID 'w3816-3'",
    );
    assert_eq!(ins3.tags, ["INSERT 0 1"]);
    out.extend([ins1, ins2, ins3]);

    let sel = "SELECT n, m, k FROM tb ORDER BY n";
    let simple_sel = simple(s, sel);
    assert_eq!(simple_sel.rows, ["1,1,1", "2,2,2", "3,3,3"]);
    assert_eq!(simple_sel.tags, ["SELECT 3"]);
    for r in [bind_shape(s, sel), named_shape(s, sel)] {
        assert_eq!(r, simple_sel);
        assert!(r.described);
    }
    out.push(simple_sel);

    let upd = bind_shape(s, "UPDATE tb SET m = 9 WHERE n = 1");
    assert_eq!(
        (upd.err.clone(), upd.tags.clone()),
        (None, vec!["UPDATE 1".to_string()])
    );
    let del = named_shape(s, "DELETE FROM tb WHERE n = 3");
    assert_eq!(
        (del.err.clone(), del.tags.clone()),
        (None, vec!["DELETE 1".to_string()])
    );
    out.extend([upd, del]);

    let from_ext = extended_copy(
        s,
        "COPY tb (n, m, k) FROM STDIN USING OPERATION_ID 'w3816-4'",
        Some(b"4\t4\t4\n5\t5\t5\n"),
    );
    assert!(from_ext.copy_in && from_ext.err.is_none(), "{from_ext:?}");
    assert_eq!(from_ext.tags, ["COPY 2"]);
    assert_eq!(from_ext.status, IN_TX);
    let from_simple = simple_with(
        s,
        "COPY tb (n, m, k) FROM STDIN USING OPERATION_ID 'w3816-5'",
        Some(b"6\t6\t6\n"),
    );
    assert!(
        from_simple.copy_in && from_simple.err.is_none(),
        "{from_simple:?}"
    );
    assert_eq!(from_simple.tags, ["COPY 1"]);
    out.extend([from_ext, from_simple]);

    let to_simple = simple(s, "COPY tb TO STDOUT");
    let to_ext = extended_copy(s, "COPY tb TO STDOUT", None);
    assert!(to_ext.copy_out, "{to_ext:?}");
    assert_eq!(to_ext.err, None);
    assert_eq!(to_ext.tags, ["COPY 5"]);
    assert_eq!(to_ext, to_simple);
    assert_eq!(to_ext.status, IN_TX);
    out.push(to_ext);

    let fin = bind_shape(s, sel);
    assert_eq!(fin.rows, ["1,9,1", "2,2,2", "4,4,4", "5,5,5", "6,6,6"]);
    out.push(fin);
    out
}

/// 1 回目の列挙が永続フラグを決め、2 回目の列挙が合成条件の片側だけを動かす既定構成。
/// alice=(真・列挙あり)、dave=(偽・後から列挙)、bob=(偽・後から列挙)、carol=(真・列挙から外す)。
fn standard_world(label: &str) -> (World, SocketAddr) {
    let w = World::new(label);
    let (_, first) = w.boot(&["alice", "carol"]);
    assert_eq!(first.tenants_bootstrapped, 3);
    assert_eq!(first.warnings, Vec::<String>::new());
    let (addr, second) = w.boot(&["alice", "bob", "dave"]);
    // 合成条件の腕（`bootstrapped == true`）を通っていることの確認。dave（2 行目）・bob（3 行目）は列挙だけで永続フラグが無く、
    // carol（4 行目）は永続フラグだけで列挙に無い。tenant_id・PHC は警告に含まれない。
    let mut warnings = second.warnings.clone();
    warnings.sort();
    let mut want = vec![
        "wire-server: users file line 2 is listed in --ddl-allowed-users but the role has no DDL grant; DDL is not granted".to_string(),
        "wire-server: users file line 3 is listed in --ddl-allowed-users but the role has no DDL grant; DDL is not granted".to_string(),
        "wire-server: users file line 4 has a DDL grant but is not listed in --ddl-allowed-users; DDL is not granted".to_string(),
    ];
    want.sort();
    assert_eq!(warnings, want);
    for w in &second.warnings {
        assert!(!w.contains("tenant-") && !w.contains("argon2"), "{w}");
    }
    (w, addr)
}

/// 受理側: 列挙に含まれ永続フラグが真の alice は、DDL を積んだ Tx で拡張クエリ（`COPY` を含む）が簡易クエリ・基準の世界と一致する。
/// 未コミットの間は他のロール・他テナントに表が見えず、COMMIT の後は同じテナントにだけ行が見える。
#[test]
fn bootstrapped_flagged_role_extended_after_ddl_matches_simple_and_baseline() {
    let (_w, addr) = standard_world("wire-sql3816-accept");
    let mut s = connect(addr, "alice");
    let mut alice2 = connect(addr, "alice");
    let mut dave = connect(addr, "dave");
    let mut bob = connect(addr, "bob");
    let mut carol = connect(addr, "carol");
    ok(&mut s, "BEGIN", "BEGIN", IN_TX);
    apply_ddl(&mut s, IN_TX);
    let in_tx = dml_script(&mut s);

    let undefined = Some(("42P01".to_string(), "undefined table: tb".to_string()));
    for (who, conn) in [
        ("alice-other", &mut alice2),
        ("dave", &mut dave),
        ("bob", &mut bob),
        ("carol", &mut carol),
    ] {
        let r = simple(conn, "SELECT n FROM tb");
        assert_eq!(r.err, undefined, "{who} must not see the uncommitted table");
        assert_eq!(r.rows, Vec::<String>::new(), "{who}");
        assert_eq!(r.status, IDLE, "{who}");
    }
    ok(&mut s, "COMMIT", "COMMIT", IDLE);
    let committed = ["1,9,1", "2,2,2", "4,4,4", "5,5,5", "6,6,6"];
    for (who, conn) in [("alice-other", &mut alice2), ("dave", &mut dave)] {
        let r = simple(conn, "SELECT n, m, k FROM tb ORDER BY n");
        assert_eq!(r.rows, committed, "{who}");
    }
    for (who, conn) in [("bob", &mut bob), ("carol", &mut carol)] {
        let r = simple(conn, "SELECT n FROM tb");
        assert_eq!(
            (r.err.clone(), r.tags.clone()),
            (None, vec!["SELECT 0".to_string()]),
            "{who}"
        );
        assert_eq!(r.rows, Vec::<String>::new(), "{who}");
    }

    // 基準の世界: 同じ起動の列で、DDL を autocommit で確定させてから Tx で同じ文を流す。
    let (_bw, baddr) = standard_world("wire-sql3816-baseline");
    let mut b = connect(baddr, "alice");
    apply_ddl(&mut b, IDLE);
    ok(&mut b, "BEGIN", "BEGIN", IN_TX);
    let baseline = dml_script(&mut b);
    assert_eq!(in_tx, baseline);
}

/// 拒否側: 永続フラグが偽（dave・bob）または列挙に無い（carol）ロールは、表の DDL が `42501`（固定文言）で、
/// DDL 済みの Tx に到達できない。欠けているのが列挙かフラグかで応答は変わらない。
// intentional: docs/design/role-privilege-model.md
#[test]
fn roles_without_effective_ddl_cannot_reach_a_ddl_tx() {
    let (w, addr) = standard_world("wire-sql3816-deny");
    for tenant in ["tenant-a", "tenant-b", "tenant-c"] {
        w.seed(tenant, "CREATE TABLE IF NOT EXISTS t0 (n INTEGER)");
    }
    let ddls = [
        "CREATE TABLE x (n INTEGER)",
        "ALTER TABLE t0 ADD COLUMN k INTEGER",
        "CREATE INDEX i0 ON t0 (n)",
        "DROP TABLE t0",
    ];
    let mut per_role: Vec<Vec<Resp>> = Vec::new();
    for user in ["dave", "bob", "carol"] {
        let mut s = connect(addr, user);
        let mut seen = Vec::new();
        for ddl in ddls {
            for form in 0..3 {
                ok(&mut s, "BEGIN", "BEGIN", IN_TX);
                let r = match form {
                    0 => simple(&mut s, ddl),
                    1 => bind_shape(&mut s, ddl),
                    _ => named_shape(&mut s, ddl),
                };
                assert_eq!(
                    r.err,
                    Some(("42501".to_string(), "permission denied".to_string())),
                    "{user}: {ddl} form {form}"
                );
                assert_eq!(r.tags, Vec::<String>::new(), "{user}: {ddl}");
                assert_eq!(r.status, IN_ERR, "{user}: {ddl}");
                // 失敗した Tx は `25P02` で止まる。
                let after = bind_shape(&mut s, "SELECT n FROM t0");
                assert_eq!(
                    after.err.as_ref().map(|e| e.0.as_str()),
                    Some("25P02"),
                    "{user}"
                );
                assert_eq!(after.status, IN_ERR);
                seen.push(r);
                seen.push(after);
                ok(&mut s, "ROLLBACK", "ROLLBACK", IDLE);
            }
        }
        // SAVEPOINT の内側で拒否されても、ROLLBACK TO の後は DDL を試さない Tx（基準）と応答が一致し、DDL 済みの印は立たない。
        ok(&mut s, "BEGIN", "BEGIN", IN_TX);
        let base_ins = bind_shape(
            &mut s,
            "INSERT INTO t0 (n) VALUES (7) USING OPERATION_ID 'w3816-b'",
        );
        let base_sel = bind_shape(&mut s, "SELECT n FROM t0");
        ok(&mut s, "ROLLBACK", "ROLLBACK", IDLE);
        ok(&mut s, "BEGIN", "BEGIN", IN_TX);
        ok(&mut s, "SAVEPOINT s", "SAVEPOINT", IN_TX);
        let denied = simple(&mut s, "CREATE TABLE x (n INTEGER)");
        assert_eq!(denied.err.as_ref().map(|e| e.0.as_str()), Some("42501"));
        ok(&mut s, "ROLLBACK TO s", "ROLLBACK", IN_TX);
        let ins = bind_shape(
            &mut s,
            "INSERT INTO t0 (n) VALUES (7) USING OPERATION_ID 'w3816-b'",
        );
        let sel = bind_shape(&mut s, "SELECT n FROM t0");
        assert_eq!((&ins, &sel), (&base_ins, &base_sel), "{user}");
        assert_eq!(ins.err, None, "{user}: full-privilege write must pass");
        let x = bind_shape(&mut s, "SELECT n FROM x");
        assert_eq!(
            x.err.as_ref().map(|e| e.0.as_str()),
            Some("42P01"),
            "{user}"
        );
        seen.extend([ins, sel, x]);
        ok(&mut s, "ROLLBACK", "ROLLBACK", IDLE);
        per_role.push(seen);
    }
    assert_eq!(per_role[0], per_role[1]);
    assert_eq!(per_role[1], per_role[2]);
}

/// 後からの列挙では広がらず（フラグが無い）、列挙から外すと狭まる。再び列挙に入れれば、フラグが残る carol は DDL 済みの Tx の拡張クエリが通る。
// intentional: docs/design/role-privilege-model.md
#[test]
fn later_listing_does_not_widen_and_unlisting_narrows() {
    let (w, addr) = standard_world("wire-sql3816-later");
    // carol は列挙から外れているので DDL できない（狭まる）。
    let mut carol = connect(addr, "carol");
    ok(&mut carol, "BEGIN", "BEGIN", IN_TX);
    let r = simple(&mut carol, "CREATE TABLE tc (n INTEGER)");
    assert_eq!(
        r.err,
        Some(("42501".to_string(), "permission denied".to_string()))
    );
    ok(&mut carol, "ROLLBACK", "ROLLBACK", IDLE);

    let (addr, third) = w.boot(&["alice", "bob", "carol", "dave"]);
    // 警告は bob（3 行目）・dave（2 行目）の列挙だけ。carol は列挙に戻ったので警告が消える。
    let mut warnings = third.warnings.clone();
    warnings.sort();
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(warnings.iter().all(|m| m.contains("has no DDL grant")));
    for user in ["bob", "dave"] {
        let mut s = connect(addr, user);
        ok(&mut s, "BEGIN", "BEGIN", IN_TX);
        let r = bind_shape(&mut s, "CREATE TABLE tc (n INTEGER)");
        assert_eq!(
            r.err,
            Some(("42501".to_string(), "permission denied".to_string())),
            "{user}"
        );
        assert_eq!(r.status, IN_ERR, "{user}");
        ok(&mut s, "ROLLBACK", "ROLLBACK", IDLE);
    }
    let mut carol = connect(addr, "carol");
    ok(&mut carol, "BEGIN", "BEGIN", IN_TX);
    ok(
        &mut carol,
        "CREATE TABLE tc (n INTEGER)",
        "CREATE TABLE",
        IN_TX,
    );
    let ins = bind_shape(
        &mut carol,
        "INSERT INTO tc (n) VALUES (1) USING OPERATION_ID 'w3816-c'",
    );
    assert_eq!(
        (ins.err.clone(), ins.tags.clone()),
        (None, vec!["INSERT 0 1".to_string()])
    );
    let simple_sel = simple(&mut carol, "SELECT n FROM tc");
    assert_eq!(simple_sel.rows, ["1"]);
    assert_eq!(bind_shape(&mut carol, "SELECT n FROM tc"), simple_sel);
    ok(&mut carol, "ROLLBACK", "ROLLBACK", IDLE);
}

/// 他テナントの永続フラグは自分のセッションに影響しない。alice の応答の列は、他ロールのフラグが真の世界と偽の世界で一致し、
/// bob・dave は自分のフラグだけで決まる（同じテナントの alice のフラグも dave へ広がらない）。
// intentional: docs/design/role-privilege-model.md
#[test]
fn other_tenants_flags_do_not_change_own_session() {
    let all = ["alice", "bob", "carol", "dave"];
    let mut alice_runs = Vec::new();
    let mut ddl_by_world = Vec::new();
    for (label, first) in [
        ("wire-sql3816-flags-w1", &["alice"][..]),
        ("wire-sql3816-flags-w2", &all[..]),
    ] {
        let w = World::new(label);
        w.boot(first);
        let (addr, _) = w.boot(&all);
        let mut a = connect(addr, "alice");
        ok(&mut a, "BEGIN", "BEGIN", IN_TX);
        apply_ddl(&mut a, IN_TX);
        alice_runs.push(dml_script(&mut a));
        ok(&mut a, "ROLLBACK", "ROLLBACK", IDLE);
        let mut seen = Vec::new();
        for user in ["bob", "dave"] {
            let mut s = connect(addr, user);
            ok(&mut s, "BEGIN", "BEGIN", IN_TX);
            seen.push(bind_shape(
                &mut s,
                &format!("CREATE TABLE z{user} (n INTEGER)"),
            ));
            let _ = simple(&mut s, "ROLLBACK");
        }
        ddl_by_world.push(seen);
    }
    assert_eq!(alice_runs[0], alice_runs[1]);
    let denied = Resp {
        err: Some(("42501".to_string(), "permission denied".to_string())),
        described: false,
        status: IN_ERR,
        ..Resp::default()
    };
    assert_eq!(ddl_by_world[0], [denied.clone(), denied]);
    for r in &ddl_by_world[1] {
        assert_eq!(r.err, None);
        assert_eq!(r.tags, ["CREATE TABLE"]);
        assert_eq!(r.status, IN_TX);
    }
}

/// 他テナントの SCHEMA・表の有無は、alice の拡張クエリの応答にも、DDL 権限の無いロールの拒否の応答にも影響しない（存在のオラクルにならない）。
// intentional: docs/design/role-privilege-model.md
#[test]
fn cross_tenant_objects_do_not_change_responses() {
    let mut alice_seen = Vec::new();
    let mut denied_seen = Vec::new();
    for with_carol_objects in [false, true] {
        let (w, addr) = standard_world(&format!("wire-sql3816-cross-{with_carol_objects}"));
        if with_carol_objects {
            w.seed("tenant-c", "CREATE SCHEMA bs");
            w.seed("tenant-c", "CREATE TABLE bs.t (n INTEGER)");
            w.seed("tenant-c", "CREATE TABLE ct (n INTEGER)");
        }
        let mut a = connect(addr, "alice");
        ok(&mut a, "BEGIN", "BEGIN", IN_TX);
        apply_ddl(&mut a, IN_TX);
        alice_seen.push(bind_shape(&mut a, "SELECT n FROM bs.t"));
        ok(&mut a, "ROLLBACK", "ROLLBACK", IDLE);
        let mut round = Vec::new();
        for user in ["bob", "dave"] {
            let mut s = connect(addr, user);
            for sql in [
                "DROP TABLE ct",
                "CREATE TABLE ct (n INTEGER)",
                "CREATE SCHEMA bs",
            ] {
                ok(&mut s, "BEGIN", "BEGIN", IN_TX);
                round.push(simple(&mut s, sql));
                let _ = simple(&mut s, "ROLLBACK");
            }
        }
        denied_seen.push(round);
    }
    assert_eq!(alice_seen[0], alice_seen[1]);
    assert_eq!(
        alice_seen[0].err,
        Some(("3F000".to_string(), "schema does not exist: bs".to_string()))
    );
    assert_eq!(denied_seen[0], denied_seen[1]);
    for r in &denied_seen[0] {
        assert_eq!(
            r.err,
            Some(("42501".to_string(), "permission denied".to_string()))
        );
        assert_eq!(r.status, IN_ERR);
    }
}
