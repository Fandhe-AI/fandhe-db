//! 運用者権限つきの束縛ロールが DDL を積んだ明示 Tx で拡張クエリを流す経路を、生バイトのクライアント越しに固定する
//! （SQL-80・WIRE-17 のポインタ、Issue #3744。親 #3696。設計記録: `docs/design/explicit-transaction.md`
//! 「#3744 の実装記録」）。engine 側の `sql3744_owner_equivalent_extended_after_ddl`（in-process）が基準で、本ファイルは
//! 同じ観測を wire 越しに確かめる。
//!
//! 本番どおりに束縛するため、users ファイルのユーザーと同名の LOGIN ロールを各テナントに作ってから起動し、
//! `--ddl-allowed-users` 相当で運用者権限を付ける（接続のロールが束縛され、かつ所有者相当になる）。
//! 比べるのは応答の列（`RowDescription` の有無・`DataRow`・`CommandComplete`・`ErrorResponse` の SQLSTATE と文言・
//! `ReadyForQuery` の状態）。形は psql `\bind` 相当（unnamed の Parse・Bind・Describe(Portal)・Execute・Sync を一括）と、
//! 名前付きの Parse → Describe(Statement) → Bind → Execute。簡易クエリを対照として流す。
//! サーバーはポート 0・一意な一時 DB で独立させる。

use crate::common;
use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

/// 3 テナントの LOGIN ロール（ユーザー名と同名）を作ってから、運用者権限つきで起動する。
fn serve(label: &str, seed: &[(&str, &str)]) -> (std::net::SocketAddr, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path(label);
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    for (tenant, user) in [
        ("tenant-a", "alice"),
        ("tenant-b", "bob"),
        ("tenant-c", "carol"),
    ] {
        run(&core, tenant, &format!("CREATE ROLE {user} LOGIN"));
    }
    for (tenant, sql) in seed {
        run(&core, tenant, sql);
    }
    let users_path = write_user_store_file(&[
        ("alice", "tenant-a", "pw-alice"),
        ("bob", "tenant-b", "pw-bob"),
        ("carol", "tenant-c", "pw-carol"),
    ]);
    let addr = spawn_server_with_engine_ddl_users(&users_path, core, &["alice", "bob", "carol"]);
    (addr, guard)
}

fn run(core: &EngineCore, tenant: &str, sql: &str) {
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
    core.execute_sql_in_session(&ctx, &mut session, sql)
        .unwrap_or_else(|e| panic!("{sql} must succeed: {e}"));
}

fn connect(addr: std::net::SocketAddr, user: &str) -> TcpStream {
    authenticate_to_ready_for_query(addr, user, &format!("pw-{user}"))
}

/// 1 回の問い合わせに対する応答の全体（`ReadyForQuery` まで）。
#[derive(Debug, PartialEq, Clone, Default)]
struct Resp {
    tags: Vec<String>,
    /// `RowDescription` を受けたか。
    described: bool,
    rows: Vec<String>,
    /// 最初の ErrorResponse の SQLSTATE とメッセージ。
    err: Option<(String, String)>,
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

fn read_resp(s: &mut TcpStream) -> Resp {
    let mut r = Resp::default();
    loop {
        let (kind, body) = read_message(s);
        match kind {
            b'C' => r
                .tags
                .push(String::from_utf8_lossy(&body[..body.len() - 1]).to_string()),
            b'E' => {
                r.err.get_or_insert_with(|| error_fields(&body));
            }
            b'T' => r.described = true,
            b'D' => r.rows.push(data_row(&body)),
            b'Z' => {
                r.status = *body.last().expect("status");
                return r;
            }
            _ => {}
        }
    }
}

fn simple(s: &mut TcpStream, sql: &str) -> Resp {
    send_simple_query(s, sql);
    read_resp(s)
}

fn describe_body(kind: u8, name: &str) -> Vec<u8> {
    let mut b = vec![kind];
    b.extend_from_slice(name.as_bytes());
    b.push(0);
    b
}

/// psql `\bind` 相当: unnamed の Parse・Bind・Describe(Portal)・Execute・Sync を一括で送る。
fn bind_shape(s: &mut TcpStream, sql: &str) -> Resp {
    send_length_prefixed_message(s, b'P', &parse_body("", sql, 0));
    send_length_prefixed_message(s, b'B', &bind_body("", ""));
    send_length_prefixed_message(s, b'D', &describe_body(b'P', ""));
    send_length_prefixed_message(s, b'E', &execute_body("", 0));
    send_length_prefixed_message(s, b'S', b"");
    read_resp(s)
}

/// 名前付き: Parse → Describe(Statement) → Bind → Execute → Sync。
fn named_shape(s: &mut TcpStream, sql: &str) -> Resp {
    // 接続内で名前を使い回さない（同名の準備済み文は `08P01`）。
    static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let name = format!(
        "st3744_{}",
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let name = name.as_str();
    send_length_prefixed_message(s, b'P', &parse_body(name, sql, 0));
    send_length_prefixed_message(s, b'D', &describe_body(b'S', name));
    send_length_prefixed_message(s, b'B', &bind_body("", name));
    send_length_prefixed_message(s, b'E', &execute_body("", 0));
    send_length_prefixed_message(s, b'S', b"");
    read_resp(s)
}

const IN_TX: u8 = b'T';

fn ok(s: &mut TcpStream, sql: &str, tag: &str) {
    let r = simple(s, sql);
    assert_eq!(r.err, None, "{sql}");
    assert_eq!(r.tags, [tag], "{sql}");
}

/// 同じ Tx で作った表への INSERT・SELECT を、`\bind` 形・名前付き・簡易クエリで流した応答が一致し、絶対値も固定する。
#[test]
fn created_table_statements_match_the_simple_query_over_the_wire() {
    let (addr, _g) = serve("wire-sql3744-created", &[]);
    let mut s = connect(addr, "alice");
    // Tx の外の観測者（同じテナントの別セッション・別テナント）。
    let mut other_session = connect(addr, "alice");
    let mut bob = connect(addr, "bob");
    let mut carol = connect(addr, "carol");
    ok(&mut s, "BEGIN", "BEGIN");
    ok(
        &mut s,
        "CREATE TABLE tb (n INTEGER, m INTEGER)",
        "CREATE TABLE",
    );
    let ins = "INSERT INTO tb (n, m) VALUES (1, 1) USING OPERATION_ID 'w3744-1'";
    let r = bind_shape(&mut s, ins);
    assert_eq!(r.err, None);
    assert_eq!(r.tags, ["INSERT 0 1"]);
    assert_eq!(r.status, IN_TX);
    let sel = "SELECT n, m FROM tb";
    let simple_r = simple(&mut s, sel);
    assert_eq!(simple_r.rows, ["1,1"]);
    assert_eq!(simple_r.tags, ["SELECT 1"]);
    for r in [bind_shape(&mut s, sel), named_shape(&mut s, sel)] {
        assert_eq!(r, simple_r);
        assert!(r.described);
    }
    let upd = named_shape(&mut s, "UPDATE tb SET m = 2 WHERE n = 1");
    assert_eq!(
        (upd.err.clone(), upd.tags.clone()),
        (None, vec!["UPDATE 1".to_string()])
    );
    let after = bind_shape(&mut s, sel);
    assert_eq!(after.rows, ["1,2"]);
    // 未コミットの間は、同じテナントの別セッションにも別テナントにも表そのものが見えない（固定の SQLSTATE・文言）。
    let undefined = Some(("42P01".to_string(), "undefined table: tb".to_string()));
    for (who, conn) in [
        ("alice-other", &mut other_session),
        ("bob", &mut bob),
        ("carol", &mut carol),
    ] {
        let r = simple(conn, sel);
        assert_eq!(r.err, undefined, "{who} must not see the uncommitted table");
        assert_eq!(r.rows, Vec::<String>::new(), "{who}");
        assert_eq!(r.status, b'I', "{who}");
    }
    ok(&mut s, "COMMIT", "COMMIT");
    // COMMIT の後は別接続の同じテナントにだけ行が見える。他テナントには表の定義だけが見え、行は見えない。
    let committed = simple(&mut other_session, sel);
    assert_eq!(committed.rows, ["1,2"]);
    assert_eq!(committed.tags, ["SELECT 1"]);
    for (who, conn) in [("bob", &mut bob), ("carol", &mut carol)] {
        let r = simple(conn, sel);
        assert_eq!(r.err, None, "{who}");
        assert_eq!(r.rows, Vec::<String>::new(), "{who}");
        assert_eq!(r.tags, ["SELECT 0"], "{who}");
    }
}

/// 同じ Tx で DROP した表は `42P01`。拡張クエリの応答は簡易クエリ（別の Tx で同じ文を流した応答）と同じ SQLSTATE・文言。
#[test]
fn dropped_table_is_undefined_over_the_wire() {
    let (addr, _g) = serve("wire-sql3744-dropped", &[]);
    let mut s = connect(addr, "alice");
    ok(&mut s, "BEGIN", "BEGIN");
    ok(&mut s, "CREATE TABLE tb (n INTEGER)", "CREATE TABLE");
    ok(&mut s, "DROP TABLE tb", "DROP TABLE");
    let e = bind_shape(&mut s, "SELECT n FROM tb");
    let (code, msg) = e.err.clone().expect("error");
    assert_eq!(code, "42P01");
    ok(&mut s, "ROLLBACK", "ROLLBACK");
    // 表が元から無い世界の拡張クエリと一致する。
    ok(&mut s, "BEGIN", "BEGIN");
    let baseline = bind_shape(&mut s, "SELECT n FROM tb");
    assert_eq!(baseline.err, Some((code, msg)));
}

/// 他テナントの SCHEMA を指す文の応答は、bob が SCHEMA を持つ世界と誰も持たない世界で同じ（存在オラクルにならない）。
#[test]
fn other_tenants_schema_does_not_change_alices_responses() {
    let mut seen = Vec::new();
    for with_bob in [false, true] {
        let seed: Vec<(&str, &str)> = if with_bob {
            vec![
                ("tenant-b", "CREATE SCHEMA bs"),
                ("tenant-b", "CREATE TABLE bs.t (n INTEGER)"),
            ]
        } else {
            vec![]
        };
        let (addr, _g) = serve(&format!("wire-sql3744-tenants-{with_bob}"), &seed);
        let mut s = connect(addr, "alice");
        ok(&mut s, "BEGIN", "BEGIN");
        ok(&mut s, "CREATE TABLE tb (n INTEGER)", "CREATE TABLE");
        let r = bind_shape(&mut s, "SELECT n FROM bs.t");
        seen.push(r);
    }
    // 誰も持たない世界と bob が持つ世界で応答が完全に一致し、SQLSTATE・文言も固定する。
    assert_eq!(seen[0], seen[1]);
    assert_eq!(
        seen[0].err,
        Some(("3F000".to_string(), "schema does not exist: bs".to_string()))
    );
}
