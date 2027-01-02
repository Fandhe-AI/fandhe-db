//! USAGE の無い束縛ロールによる SCHEMA 修飾名の参照を、簡易・拡張クエリの段ごとに wire 越しで固定する
//! （Issue #3532、ポインタ: SQL-40・RLS-12）。
//!
//! 意図的な挙動の根拠は `docs/design/schema-tenant-namespace.md` の「拒否の根拠（Issue #3532）」節。
//! 同一テナント内の実在する SCHEMA は `42501`、不在は `3F000`。存否で応答が変わるのは PostgreSQL 17 と同じだが、
//! PostgreSQL 17 の不在は `42P01` で、`3F000` は同 ADR D4 の既存の差。他テナントの SCHEMA は不在と同じ `3F000` で、
//! 応答本体まで区別できない。拡張クエリは Parse が USAGE を見て `42501` にする（Issue #4532）。Parse の後に取り消された
//! USAGE は、Bind と文の Describe（'D' 'S'。カーソル文の DECLARE を含む）が `42501` にする。どの段でも
//! 行（DataRow）と列メタ（RowDescription）は返らない。カーソル文の Describe(S) は表の SELECT の取り消しも Bind と同じく反映する。
//!
//! 束縛の作り方は `wire_privilege_oracle.rs` と同じ（users ファイルのユーザー `alice` と同名の LOGIN ロールが
//! テナント内にあるため、接続が現在ロールへ束縛される）。engine の単体は `core/schema_acl_tests.rs`。
//! サーバーはポート 0・一意な一時 DB で独立させる。

use crate::common;
use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::storage::{Storage, Visibility};

use common::*;

const OBSERVER_TENANT: &str = "tenant-a";
const FOREIGN_TENANT: &str = "tenant-b";
/// 観測側テナントで SCHEMA `s` を作る所有者ロールの ID（作成順。`alice` が 1）。
const OWNER: u64 = 2;
/// 他テナントで SCHEMA `zz_secret_s` を作るロールの ID。
const FOREIGN_OWNER: u64 = 3;

pub(crate) fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

pub(crate) fn bound_session(id: u64, ddl: bool) -> SessionState {
    let mut s = SessionState::default();
    s.bind_role_ids(id, id);
    if ddl {
        s.allow_ddl();
    }
    s
}

pub(crate) fn setup(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) {
    if let Err(e) = core.execute_sql_in_session(&ctx(tenant), s, sql) {
        panic!("setup {tenant}: {sql}: {e}");
    }
}

/// サーバーを起動する。観測側テナントに `s.t`（alice に SELECT 付与済み）と `s.u`（付与なし）を置き、USAGE は
/// 付与しない。`foreign` なら他テナントに `zz_secret_s.t` を置く（無ければどこにも無い名前の双子になる）。
fn serve(
    label: &str,
    foreign: bool,
) -> (std::net::SocketAddr, temp_db::CleanupGuard, Arc<EngineCore>) {
    let path = temp_db::unique_db_path(label);
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    let mut op_a = SessionState::default();
    op_a.allow_ddl();
    setup(&core, OBSERVER_TENANT, &mut op_a, "CREATE ROLE alice LOGIN");
    setup(&core, OBSERVER_TENANT, &mut op_a, "CREATE ROLE owner_r");
    let mut op_b = SessionState::default();
    op_b.allow_ddl();
    setup(&core, FOREIGN_TENANT, &mut op_b, "CREATE ROLE zz_owner");
    let mut owner = bound_session(OWNER, true);
    for sql in [
        "CREATE SCHEMA s",
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, name TEXT)",
        "INSERT INTO s.t (id, name) VALUES (1, 'x')",
        "CREATE TABLE s.u (id BIGINT PRIMARY KEY)",
        "INSERT INTO s.u (id) VALUES (1)",
        "GRANT SELECT ON s.t TO alice",
    ] {
        setup(&core, OBSERVER_TENANT, &mut owner, sql);
    }
    if foreign {
        let mut fo = bound_session(FOREIGN_OWNER, true);
        for sql in [
            "CREATE SCHEMA zz_secret_s",
            "CREATE TABLE zz_secret_s.t (id BIGINT PRIMARY KEY, name TEXT)",
            "INSERT INTO zz_secret_s.t (id, name) VALUES (1, 'x')",
        ] {
            setup(&core, FOREIGN_TENANT, &mut fo, sql);
        }
    }
    let users_path = write_user_store_file(&[("alice", OBSERVER_TENANT, "pw-alice")]);
    let store =
        Arc::new(wire_server::auth::UserStore::load_from_file(&users_path).expect("user store"));
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let limiter = wire_server::limits::ConnectionLimiter::new(16);
    let served = Arc::clone(&core);
    std::thread::spawn(move || {
        wire_server::server::accept_loop_with_engine(
            listener,
            store,
            served,
            limiter,
            std::time::Duration::from_secs(5),
        );
    });
    (addr, guard, core)
}

/// 応答 1 件（種別バイト・本体）。
pub(crate) type Reply = (u8, Vec<u8>);

/// ReadyForQuery（'Z'）までの応答をすべて読む。
pub(crate) fn read_until_ready(stream: &mut TcpStream) -> Vec<Reply> {
    let mut out = Vec::new();
    loop {
        let reply = read_message(stream);
        let done = reply.0 == b'Z';
        out.push(reply);
        if done {
            return out;
        }
    }
}

/// 1 つの text パラメータを持つ Bind 本体（`common::bind_body` はパラメータ無しの固定形のため）。
fn bind_body_one_text_param(value: &str) -> Vec<u8> {
    let mut body = vec![0u8, 0u8]; // 無名 portal・無名文
    body.extend_from_slice(&0i16.to_be_bytes()); // param format code count（text）
    body.extend_from_slice(&1i16.to_be_bytes()); // param count
    let len = i32::try_from(value.len()).expect("short value");
    body.extend_from_slice(&len.to_be_bytes());
    body.extend_from_slice(value.as_bytes());
    body.extend_from_slice(&0i16.to_be_bytes()); // result format code count
    body
}

/// 無名の文・portal で Parse → Bind → Execute → Sync を 1 度に送る。
fn parse_bind_execute(stream: &mut TcpStream, sql: &str, param: Option<&str>) -> Vec<Reply> {
    send_length_prefixed_message(stream, b'P', &parse_body("", sql, 0));
    let bind = match param {
        Some(v) => bind_body_one_text_param(v),
        None => bind_body("", ""),
    };
    send_length_prefixed_message(stream, b'B', &bind);
    send_length_prefixed_message(stream, b'E', &execute_body("", 0));
    send_length_prefixed_message(stream, b'S', &[]);
    read_until_ready(stream)
}

/// 無名の文で Parse → Describe(S) → Sync を送る。
fn parse_describe_statement(stream: &mut TcpStream, sql: &str) -> Vec<Reply> {
    send_length_prefixed_message(stream, b'P', &parse_body("", sql, 0));
    send_length_prefixed_message(stream, b'D', b"S\0");
    send_length_prefixed_message(stream, b'S', &[]);
    read_until_ready(stream)
}

/// 無名の文・portal で Parse → Bind → Describe(P) → Execute → Sync を送る。
fn parse_bind_describe_portal(stream: &mut TcpStream, sql: &str) -> Vec<Reply> {
    send_length_prefixed_message(stream, b'P', &parse_body("", sql, 0));
    send_length_prefixed_message(stream, b'B', &bind_body("", ""));
    send_length_prefixed_message(stream, b'D', b"P\0");
    send_length_prefixed_message(stream, b'E', &execute_body("", 0));
    send_length_prefixed_message(stream, b'S', &[]);
    read_until_ready(stream)
}

pub(crate) fn simple(stream: &mut TcpStream, sql: &str) -> Vec<Reply> {
    send_simple_query(stream, sql);
    read_until_ready(stream)
}

pub(crate) fn kinds(replies: &[Reply]) -> Vec<u8> {
    replies.iter().map(|(k, _)| *k).collect()
}

/// ErrorResponse 本体から指定のフィールド（`C`・`M` など）の値を取り出す。
pub(crate) fn field(body: &[u8], kind: u8) -> String {
    let mut rest = body;
    while let Some((&ty, tail)) = rest.split_first() {
        if ty == 0 {
            break;
        }
        let end = tail.iter().position(|&b| b == 0).expect("nul-terminated");
        if ty == kind {
            return String::from_utf8_lossy(&tail[..end]).into_owned();
        }
        rest = &tail[end + 1..];
    }
    panic!("field {} missing", kind as char);
}

/// 応答列が `expected` の種別列と一致し、その中の ErrorResponse が `sqlstate` であることを確認して、
/// ErrorResponse の文言を返す。行（'D'）・列メタ（'T'）が無いことは種別列の一致で固定される。
pub(crate) fn expect_error_at(
    label: &str,
    replies: &[Reply],
    expected: &[u8],
    sqlstate: &str,
) -> String {
    assert_eq!(
        kinds(replies),
        expected.to_vec(),
        "{label}: message sequence"
    );
    let (_, body) = replies
        .iter()
        .find(|(k, _)| *k == b'E')
        .unwrap_or_else(|| panic!("{label}: ErrorResponse expected"));
    assert_eq!(field(body, b'C'), sqlstate, "{label}: SQLSTATE");
    let message = field(body, b'M');
    assert!(
        !message.contains('#'),
        "{label}: internal key in {message:?}"
    );
    assert!(
        !message.contains("tenant-"),
        "{label}: tenant id in {message:?}"
    );
    message
}

/// 同一テナント内: 実在する SCHEMA は `42501`、不在は `3F000`。拡張クエリは表の SELECT 権限の有無によらず Parse で
/// `42501`（簡易クエリと同じ文言）。行・列メタは返らず、GRANT USAGE の後は同じ手順で行と列メタが返る（陽性対照）。
/// Parse の後の取り消しを後の段が拒否することは `wire_revoke_usage_after_parse_is_reflected_by_describe_and_bind` が固定する。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 拒否の根拠（Issue #3532）
#[test]
fn wire_schema_reference_without_usage_is_rejected_on_every_step() {
    let (addr, _guard, core) = serve("wire-schema-usage-steps", false);
    let mut a = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
    let st = "SELECT id, name FROM s.t";
    let st_param = "SELECT id, name FROM s.t WHERE id = $1";
    let su = "SELECT id FROM s.u";
    let missing = "SELECT id FROM nope.t";

    // 簡易クエリ。
    let simple_denied = expect_error_at(st, &simple(&mut a, st), b"EZ", "42501");
    let simple_su = expect_error_at(su, &simple(&mut a, su), b"EZ", "42501");
    assert_eq!(simple_su, simple_denied, "table privilege must not show");
    expect_error_at(missing, &simple(&mut a, missing), b"EZ", "3F000");

    // 拡張クエリ: どの手順も Parse で `42501`。ParameterDescription・RowDescription・NoData は返らず、文言は簡易クエリと
    // 同じで、表の SELECT 権限の有無（`s.t`・`s.u`）でも変わらない。カーソル文（DECLARE）も同じ。
    let declare = "DECLARE c CURSOR FOR SELECT id FROM s.t";
    for (sql, param) in [
        (st, None),
        (st_param, Some("1")),
        (declare, None),
        (su, None),
    ] {
        for replies in [
            parse_bind_execute(&mut a, sql, param),
            parse_describe_statement(&mut a, sql),
        ] {
            let denied = expect_error_at(sql, &replies, b"EZ", "42501");
            assert_eq!(denied, simple_denied, "{sql}: wording");
        }
    }
    expect_error_at(st, &parse_bind_describe_portal(&mut a, st), b"EZ", "42501");
    // 不在の SCHEMA は Parse で `3F000`。
    expect_error_at(
        missing,
        &parse_bind_execute(&mut a, missing, None),
        b"EZ",
        "3F000",
    );
    expect_error_at(
        missing,
        &parse_describe_statement(&mut a, missing),
        b"EZ",
        "3F000",
    );

    // 陽性対照: USAGE を付与すると同じ接続・同じ手順で列メタと行が返る。
    let mut owner = bound_session(OWNER, true);
    setup(
        &core,
        OBSERVER_TENANT,
        &mut owner,
        "GRANT USAGE ON SCHEMA s TO alice",
    );
    assert_eq!(kinds(&simple(&mut a, st)), b"TDCZ".to_vec(), "simple");
    assert_eq!(
        kinds(&parse_bind_execute(&mut a, st, None)),
        b"12DCZ".to_vec(),
        "extended"
    );
    assert_eq!(
        kinds(&parse_bind_execute(&mut a, st_param, Some("1"))),
        b"12DCZ".to_vec(),
        "extended with a parameter"
    );
    for sql in [st, st_param] {
        assert_eq!(
            kinds(&parse_describe_statement(&mut a, sql)),
            b"1tTZ".to_vec(),
            "{sql}: describe statement"
        );
    }
    assert_eq!(
        kinds(&parse_describe_statement(&mut a, declare)),
        b"1tnZ".to_vec(),
        "declare: describe statement"
    );
    assert_eq!(
        kinds(&parse_bind_describe_portal(&mut a, st)),
        b"12TDCZ".to_vec(),
        "describe portal"
    );
    // USAGE があっても表の SELECT 権限が無ければ Parse で `42501`。
    expect_error_at(su, &parse_bind_execute(&mut a, su, None), b"EZ", "42501");
}

/// 他テナントの SCHEMA は、簡易クエリ・拡張クエリ（Parse・Describe）のどの段でも不在と同じ `3F000` で、
/// 応答（種別列と ErrorResponse 本体）がどこにも無い名前の双子サーバーとバイト一致する。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 拒否の根拠（Issue #3532）
#[test]
fn wire_foreign_schema_is_indistinguishable_from_missing_on_every_step() {
    let sql = "SELECT id, name FROM zz_secret_s.t";
    let observe = |foreign: bool| -> Vec<Vec<Reply>> {
        let (addr, _guard, _core) = serve("wire-schema-usage-foreign", foreign);
        let mut a = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
        vec![
            simple(&mut a, sql),
            parse_bind_execute(&mut a, sql, None),
            parse_describe_statement(&mut a, sql),
            parse_bind_describe_portal(&mut a, sql),
        ]
    };
    let theirs = observe(true);
    let nowhere = observe(false);
    assert_eq!(theirs, nowhere, "foreign schema must look missing");
    for replies in &theirs {
        expect_error_at(sql, replies, b"EZ", "3F000");
    }
}

/// 名前付きの文を Parse だけして Sync する（USAGE が有効な時点の Parse を、後の Describe・Bind と分けるため）。
pub(crate) fn parse_named(stream: &mut TcpStream, name: &str, sql: &str) -> Vec<Reply> {
    send_length_prefixed_message(stream, b'P', &parse_body(name, sql, 0));
    send_length_prefixed_message(stream, b'S', &[]);
    read_until_ready(stream)
}

/// 名前付きの文の Describe(S) だけを送って Sync する。
pub(crate) fn describe_named(stream: &mut TcpStream, name: &str) -> Vec<Reply> {
    let mut body = vec![b'S'];
    body.extend_from_slice(name.as_bytes());
    body.push(0);
    send_length_prefixed_message(stream, b'D', &body);
    send_length_prefixed_message(stream, b'S', &[]);
    read_until_ready(stream)
}

/// 名前付きの文を無名 portal へ Bind → Execute → Sync する（`param` があれば text で 1 つ渡す）。
fn bind_execute_named(stream: &mut TcpStream, name: &str, param: Option<&str>) -> Vec<Reply> {
    let mut body = vec![0u8]; // 無名 portal
    body.extend_from_slice(name.as_bytes());
    body.push(0);
    body.extend_from_slice(&0i16.to_be_bytes()); // param format code count（text）
    match param {
        Some(v) => {
            body.extend_from_slice(&1i16.to_be_bytes());
            let len = i32::try_from(v.len()).expect("short value");
            body.extend_from_slice(&len.to_be_bytes());
            body.extend_from_slice(v.as_bytes());
        }
        None => body.extend_from_slice(&0i16.to_be_bytes()),
    }
    body.extend_from_slice(&0i16.to_be_bytes()); // result format code count
    send_length_prefixed_message(stream, b'B', &body);
    send_length_prefixed_message(stream, b'E', &execute_body("", 0));
    send_length_prefixed_message(stream, b'S', &[]);
    read_until_ready(stream)
}

/// USAGE がある時点で Parse した名前付きの文は、その後の `REVOKE USAGE` を Describe(S)・Bind の時点で反映する
/// （Parse 時の USAGE を使い回さない）。REVOKE 前の Describe(S) は成功し（陰性対照）、REVOKE 後は Bind と同じ
/// `42501`・同じ文言で、ParameterDescription・RowDescription を返さない。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 拒否の根拠（Issue #3532）
#[test]
fn wire_revoke_usage_after_parse_is_reflected_by_describe_and_bind() {
    let (addr, _guard, core) = serve("wire-schema-usage-revoke", false);
    let mut owner = bound_session(OWNER, true);
    setup(
        &core,
        OBSERVER_TENANT,
        &mut owner,
        "GRANT USAGE ON SCHEMA s TO alice",
    );
    let mut a = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
    let cases = [
        ("stmt_plain", "SELECT id, name FROM s.t", None),
        (
            "stmt_param",
            "SELECT id, name FROM s.t WHERE id = $1",
            Some("1"),
        ),
        // 解決結果を使い回す分岐を通る文。結果列は無い（`NoData`）。
        (
            "stmt_declare",
            "DECLARE c CURSOR FOR SELECT id FROM s.t",
            None,
        ),
    ];
    for (name, sql, _) in cases {
        assert_eq!(
            kinds(&parse_named(&mut a, name, sql)),
            b"1Z".to_vec(),
            "{name}: parse"
        );
        // 陰性対照: REVOKE 前の Describe(S) は成功する。
        let described = if name == "stmt_declare" {
            b"tnZ"
        } else {
            b"tTZ"
        };
        assert_eq!(
            kinds(&describe_named(&mut a, name)),
            described.to_vec(),
            "{name}: describe before revoke"
        );
    }

    setup(
        &core,
        OBSERVER_TENANT,
        &mut owner,
        "REVOKE USAGE ON SCHEMA s FROM alice",
    );

    let plain = "SELECT id FROM s.t";
    let simple_denied = expect_error_at(plain, &simple(&mut a, plain), b"EZ", "42501");
    for (name, _, param) in cases {
        let described = expect_error_at(name, &describe_named(&mut a, name), b"EZ", "42501");
        assert_eq!(described, simple_denied, "{name}: simple query wording");
        let bound = expect_error_at(
            name,
            &bind_execute_named(&mut a, name, param),
            b"EZ",
            "42501",
        );
        assert_eq!(described, bound, "{name}: describe and bind wording");
    }
}

/// カーソル文（`DECLARE ... CURSOR FOR SELECT`）は Parse の後に表の SELECT だけを取り消すと、Describe(S) も
/// Bind と同じ `42501`・同じ文言で拒否する（Issue #3568）。取り消し前は ParameterDescription・NoData を返す
/// （自動コミットと、`BEGIN` の後に取り消す明示トランザクションの両方）。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 判定の時点（Issue #3561）
#[test]
fn wire_cursor_describe_rechecks_table_select_like_bind() {
    for in_txn in [false, true] {
        let (addr, _guard, core) = serve(&format!("wire-cursor-describe-{in_txn}"), false);
        let mut owner = bound_session(OWNER, true);
        setup(
            &core,
            OBSERVER_TENANT,
            &mut owner,
            "GRANT USAGE ON SCHEMA s TO alice",
        );
        let mut a = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
        let sql = "DECLARE c CURSOR FOR SELECT id, name FROM s.t";
        assert_eq!(kinds(&parse_named(&mut a, "cur", sql)), b"1Z".to_vec());
        // 陰性対照: 取り消し前は ParameterDescription・NoData。
        assert_eq!(
            kinds(&describe_named(&mut a, "cur")),
            b"tnZ".to_vec(),
            "in_txn={in_txn}: before revoke"
        );
        if in_txn {
            assert_eq!(kinds(&simple(&mut a, "BEGIN")), b"CZ".to_vec());
        }
        setup(
            &core,
            OBSERVER_TENANT,
            &mut owner,
            "REVOKE SELECT ON s.t FROM alice",
        );
        let described = expect_error_at("describe", &describe_named(&mut a, "cur"), b"EZ", "42501");
        if in_txn {
            // 拒否で中断した Tx を畳み、Bind を新しい Tx で試す。
            assert_eq!(kinds(&simple(&mut a, "ROLLBACK")), b"CZ".to_vec());
            assert_eq!(kinds(&simple(&mut a, "BEGIN")), b"CZ".to_vec());
        }
        let bound = expect_error_at(
            "bind",
            &bind_execute_named(&mut a, "cur", None),
            b"EZ",
            "42501",
        );
        assert_eq!(described, bound, "in_txn={in_txn}: wording");
        if in_txn {
            let _ = simple(&mut a, "ROLLBACK");
        }
    }
}

/// 名前付き portal へ Bind して Sync する（明示トランザクションの中では Sync の後も portal が残る）。
pub(crate) fn bind_named_portal(
    stream: &mut TcpStream,
    portal: &str,
    statement: &str,
) -> Vec<Reply> {
    let mut body = Vec::new();
    body.extend_from_slice(portal.as_bytes());
    body.push(0);
    body.extend_from_slice(statement.as_bytes());
    body.push(0);
    body.extend_from_slice(&0i16.to_be_bytes()); // param format code count
    body.extend_from_slice(&0i16.to_be_bytes()); // param count
    body.extend_from_slice(&0i16.to_be_bytes()); // result format code count
    send_length_prefixed_message(stream, b'B', &body);
    send_length_prefixed_message(stream, b'S', &[]);
    read_until_ready(stream)
}

pub(crate) fn execute_portal(stream: &mut TcpStream, portal: &str) -> Vec<Reply> {
    send_length_prefixed_message(stream, b'E', &execute_body(portal, 0));
    send_length_prefixed_message(stream, b'S', &[]);
    read_until_ready(stream)
}

/// 取り消しより前に Bind した portal も、Execute の直前に SCHEMA の USAGE を判定し直し、取り消しの後は `42501` で
/// 行（DataRow）を返さない（Issue #3561。明示トランザクションの中で Sync を跨いで残る portal）。陰性対照として、
/// 取り消しの前に Bind・Execute した portal は行を返す。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 拒否の根拠（Issue #3532）
#[test]
fn wire_portal_bound_before_revoke_usage_is_rejected_at_execute() {
    let (addr, _guard, core) = serve("wire-schema-usage-portal", false);
    let mut owner = bound_session(OWNER, true);
    setup(
        &core,
        OBSERVER_TENANT,
        &mut owner,
        "GRANT USAGE ON SCHEMA s TO alice",
    );
    let mut a = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
    assert_eq!(kinds(&simple(&mut a, "BEGIN")), b"CZ".to_vec(), "begin");
    assert_eq!(
        kinds(&parse_named(&mut a, "stmt", "SELECT id, name FROM s.t")),
        b"1Z".to_vec(),
        "parse"
    );
    assert_eq!(
        kinds(&bind_named_portal(&mut a, "p_ok", "stmt")),
        b"2Z".to_vec(),
        "bind control"
    );
    assert_eq!(
        kinds(&execute_portal(&mut a, "p_ok")),
        b"DCZ".to_vec(),
        "execute control"
    );
    assert_eq!(
        kinds(&bind_named_portal(&mut a, "p_revoked", "stmt")),
        b"2Z".to_vec(),
        "bind before revoke"
    );
    setup(
        &core,
        OBSERVER_TENANT,
        &mut owner,
        "REVOKE USAGE ON SCHEMA s FROM alice",
    );
    expect_error_at(
        "execute after revoke",
        &execute_portal(&mut a, "p_revoked"),
        b"EZ",
        "42501",
    );
    assert_eq!(
        kinds(&simple(&mut a, "ROLLBACK")),
        b"CZ".to_vec(),
        "rollback"
    );
}

/// 最新のカタログで判定する文（`USING PLAN` の SELECT・静的な `EXPLAIN`）の Describe(S) は、Parse の後に
/// `search_path` の前方へ現れた表へ解決し直し、互換なら列（int8）を、公告と食い違えば `0A000` を返す
/// （互換性を確かめていない列を返さない。Issue #3565）。静的な `EXPLAIN` は `QUERY PLAN` の 1 列のまま通る。
/// 判定と列の導出の間の競合は wire 越しに決定的に起こせないため engine 側のテストが固定し、本テストは再解決後の応答の確認に留める。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 判定の時点（Issue #3561）
#[test]
fn wire_latest_catalog_statements_describe_after_reresolution() {
    let (addr, _guard, core) = serve("wire-latest-catalog-describe", false);
    let mut owner = bound_session(OWNER, true);
    for sql in [
        "GRANT USAGE ON SCHEMA s TO alice",
        "CREATE TABLE public.v (embedding VECTOR(2), n BIGINT)",
        "GRANT SELECT ON public.v TO alice",
    ] {
        setup(&core, OBSERVER_TENANT, &mut owner, sql);
    }
    let mut a = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
    assert_eq!(
        kinds(&simple(&mut a, "SET search_path = s, public")),
        b"CZ".to_vec(),
        "set search_path"
    );
    let plan = "SELECT n FROM v USING PLAN('q') LIMIT 5";
    let explain = "EXPLAIN SELECT n FROM v";
    for (name, sql) in [("stmt_plan", plan), ("stmt_explain", explain)] {
        assert_eq!(
            kinds(&parse_named(&mut a, name, sql)),
            b"1Z".to_vec(),
            "{name}: parse"
        );
        // 陰性対照: 解決が変わる前の Describe(S) は成功する。
        assert_eq!(
            kinds(&describe_named(&mut a, name)),
            b"tTZ".to_vec(),
            "{name}: describe before"
        );
    }
    // 互換（BIGINT）な `s.v` が前方に現れる: 公告どおり int8 の列を返す。
    for sql in [
        "CREATE TABLE s.v (embedding VECTOR(2), n BIGINT)",
        "GRANT SELECT ON s.v TO alice",
    ] {
        setup(&core, OBSERVER_TENANT, &mut owner, sql);
    }
    let replies = describe_named(&mut a, "stmt_plan");
    assert_eq!(kinds(&replies), b"tTZ".to_vec(), "plan: compatible");
    let row_description = replies
        .iter()
        .find(|(k, _)| *k == b'T')
        .map(|(_, body)| body.clone())
        .expect("row description");
    // 列数 (2) + 列名 `n\0` (2) + 表 OID (4) + 列番号 (2) の後に型 OID (4)。
    let type_oid = row_description
        .get(10..14)
        .and_then(|b| <[u8; 4]>::try_from(b).ok())
        .map(i32::from_be_bytes);
    assert_eq!(type_oid, Some(20), "plan: int8 column");
    assert_eq!(
        kinds(&describe_named(&mut a, "stmt_explain")),
        b"tTZ".to_vec(),
        "explain: compatible"
    );
    // 互換でない（TEXT）`s.v` へ作り直されると、`USING PLAN` は `0A000`。静的な `EXPLAIN` は列が変わらず通る。
    for sql in [
        "DROP TABLE s.v",
        "CREATE TABLE s.v (embedding VECTOR(2), n TEXT)",
        "GRANT SELECT ON s.v TO alice",
    ] {
        setup(&core, OBSERVER_TENANT, &mut owner, sql);
    }
    expect_error_at(
        "plan: incompatible",
        &describe_named(&mut a, "stmt_plan"),
        b"EZ",
        "0A000",
    );
    assert_eq!(
        kinds(&describe_named(&mut a, "stmt_explain")),
        b"tTZ".to_vec(),
        "explain: still describable"
    );
}

/// `BEGIN` 時点で USAGE があり SELECT が無い主体（`SET ROLE` 先）に、`BEGIN` の後に SELECT を付与して Parse し SCHEMA を
/// 削除しても、Describe(S)・Bind・Execute は最新の `42P01` ではなく `BEGIN` 時点の表の権限の `42501`（Parse 時の拒否と同じ
/// 文言）を返す（時点ごとに生存 → USAGE → 表の権限。Issue #3566）。行・列メタは返らない。段ごとに別のサーバーで試す
/// （エラーの後のトランザクションは中断状態になるため）。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 判定の時点（Issue #3561）
#[test]
fn wire_begin_point_table_privilege_precedes_latest_liveness() {
    for step in ["describe", "bind", "execute"] {
        let (addr, _guard, core) = serve(&format!("wire-schema-by-point-{step}"), false);
        let mut op = SessionState::default();
        op.allow_ddl();
        setup(&core, OBSERVER_TENANT, &mut op, "CREATE ROLE rr");
        let mut owner = bound_session(OWNER, true);
        for sql in [
            "GRANT USAGE ON SCHEMA s TO alice",
            "GRANT USAGE ON SCHEMA s TO rr",
            "GRANT rr TO alice",
        ] {
            setup(&core, OBSERVER_TENANT, &mut owner, sql);
        }
        let sql = "SELECT id, name FROM s.t";
        // 参照の文言: 同じ主体（USAGE あり・SELECT なし）の Parse の拒否。
        let mut c = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
        assert_eq!(kinds(&simple(&mut c, "SET ROLE rr")), b"CZ".to_vec());
        let table = expect_error_at(
            "reference",
            &parse_named(&mut c, "ref", sql),
            b"EZ",
            "42501",
        );

        let mut a = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
        assert_eq!(
            kinds(&simple(&mut a, "BEGIN")),
            b"CZ".to_vec(),
            "{step}: begin"
        );
        if step == "execute" {
            // alice（USAGE・SELECT あり）で Bind した portal を、`SET ROLE rr` の後に Execute する。
            assert_eq!(kinds(&parse_named(&mut a, "st", sql)), b"1Z".to_vec());
            assert_eq!(kinds(&bind_named_portal(&mut a, "p", "st")), b"2Z".to_vec());
            assert_eq!(kinds(&simple(&mut a, "SET ROLE rr")), b"CZ".to_vec());
        } else {
            assert_eq!(kinds(&simple(&mut a, "SET ROLE rr")), b"CZ".to_vec());
        }
        setup(
            &core,
            OBSERVER_TENANT,
            &mut owner,
            "GRANT SELECT ON s.t TO rr",
        );
        if step != "execute" {
            assert_eq!(kinds(&parse_named(&mut a, "st", sql)), b"1Z".to_vec());
        }
        setup(&core, OBSERVER_TENANT, &mut owner, "DROP SCHEMA s CASCADE");
        let replies = match step {
            "describe" => describe_named(&mut a, "st"),
            "bind" => bind_execute_named(&mut a, "st", None),
            _ => execute_portal(&mut a, "p"),
        };
        let message = expect_error_at(step, &replies, b"EZ", "42501");
        assert_eq!(message, table, "{step}: wording");
    }
}

/// 名前付きの文を名前付き portal へ Sync なしで Bind する（応答は読まない）。
fn send_bind_named_portal_no_sync(stream: &mut TcpStream, portal: &str, statement: &str) {
    let mut body = Vec::new();
    body.extend_from_slice(portal.as_bytes());
    body.push(0);
    body.extend_from_slice(statement.as_bytes());
    body.push(0);
    body.extend_from_slice(&[0u8; 6]); // param format・param・result format の各 count
    send_length_prefixed_message(stream, b'B', &body);
}

/// 応答を `until` の種別が現れるまで読む。
fn read_until_kind(stream: &mut TcpStream, until: u8) -> Vec<Reply> {
    let mut out = Vec::new();
    loop {
        let reply = read_message(stream);
        let done = reply.0 == until;
        out.push(reply);
        if done {
            return out;
        }
    }
}

/// Execute を `max_rows` 付きで送り Sync する。
fn execute_with_limit(stream: &mut TcpStream, portal: &str, max_rows: i32) -> Vec<Reply> {
    send_length_prefixed_message(stream, b'E', &execute_body(portal, max_rows));
    send_length_prefixed_message(stream, b'S', &[]);
    read_until_ready(stream)
}

/// 3 行の `s.t` を読む名前付き portal `p` を max_rows=1 で中断させるところまで進める。
/// 自動コミットは Sync を挟まず（Sync で portal が破棄されるため）、明示 Tx は `BEGIN` の後に進める。
fn suspend_portal(
    addr: std::net::SocketAddr,
    core: &EngineCore,
    explicit_tx: bool,
    sql: &str,
) -> TcpStream {
    let mut owner = bound_session(OWNER, true);
    for s in [
        "INSERT INTO s.t (id, name) VALUES (2, 'y'), (3, 'z')",
        "GRANT USAGE ON SCHEMA s TO alice",
        "GRANT INSERT ON s.t TO alice",
    ] {
        setup(core, OBSERVER_TENANT, &mut owner, s);
    }
    let mut a = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
    if explicit_tx {
        assert_eq!(kinds(&simple(&mut a, "BEGIN")), b"CZ".to_vec(), "begin");
        assert_eq!(kinds(&parse_named(&mut a, "st", sql)), b"1Z".to_vec());
        assert_eq!(kinds(&bind_named_portal(&mut a, "p", "st")), b"2Z".to_vec());
        assert_eq!(
            kinds(&execute_with_limit(&mut a, "p", 1)),
            b"DsZ".to_vec(),
            "first execute"
        );
    } else {
        send_length_prefixed_message(&mut a, b'P', &parse_body("st", sql, 0));
        send_bind_named_portal_no_sync(&mut a, "p", "st");
        send_length_prefixed_message(&mut a, b'E', &execute_body("p", 1));
        let first = read_until_kind(&mut a, b's');
        assert_eq!(kinds(&first), b"12Ds".to_vec(), "first execute");
    }
    a
}

/// 行数上限で中断した portal の続きの Execute は、取り消し（USAGE・表の SELECT）の後に `42501` で行を返さず、
/// 保持行を手放す（Issue #3567。自動コミット・明示トランザクションの両方）。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 判定の時点（Issue #3561）
#[test]
fn wire_suspended_portal_resume_rechecks_after_revoke() {
    let sql = "SELECT id, name FROM s.t ORDER BY id";
    for revoke in [
        "REVOKE USAGE ON SCHEMA s FROM alice",
        "REVOKE SELECT ON s.t FROM alice",
    ] {
        for explicit_tx in [false, true] {
            let label = format!("{revoke} explicit={explicit_tx}");
            let (addr, _guard, core) = serve("wire-resume-recheck", false);
            let mut a = suspend_portal(addr, &core, explicit_tx, sql);
            let mut owner = bound_session(OWNER, true);
            setup(&core, OBSERVER_TENANT, &mut owner, revoke);
            if explicit_tx {
                expect_error_at(&label, &execute_with_limit(&mut a, "p", 0), b"EZ", "42501");
                expect_error_at(
                    &format!("{label} again"),
                    &execute_with_limit(&mut a, "p", 0),
                    b"EZ",
                    "25P02",
                );
                assert_eq!(kinds(&simple(&mut a, "ROLLBACK")), b"CZ".to_vec());
                let after = execute_with_limit(&mut a, "p", 0);
                assert!(!kinds(&after).contains(&b'D'), "{label}: no rows after");
            } else {
                // 2 つ目の Execute はエラー後の読み捨てで無応答になる。
                send_length_prefixed_message(&mut a, b'E', &execute_body("p", 0));
                send_length_prefixed_message(&mut a, b'E', &execute_body("p", 0));
                send_length_prefixed_message(&mut a, b'S', &[]);
                expect_error_at(&label, &read_until_ready(&mut a), b"EZ", "42501");
                let after = execute_with_limit(&mut a, "p", 0);
                assert!(!kinds(&after).contains(&b'D'), "{label}: no rows after");
            }
        }
    }
}

/// 陰性対照: 取り消しが無ければ、続きの Execute は残りの行と `CommandComplete` を返す。
#[test]
fn wire_suspended_portal_resume_without_revoke_returns_remaining_rows() {
    let sql = "SELECT id, name FROM s.t ORDER BY id";
    for explicit_tx in [false, true] {
        let (addr, _guard, core) = serve("wire-resume-control", false);
        let mut a = suspend_portal(addr, &core, explicit_tx, sql);
        send_length_prefixed_message(&mut a, b'E', &execute_body("p", 0));
        send_length_prefixed_message(&mut a, b'S', &[]);
        assert_eq!(
            kinds(&read_until_ready(&mut a)),
            b"DDCZ".to_vec(),
            "explicit={explicit_tx}"
        );
    }
}

/// Idle の `INSERT ... RETURNING` を中断した portal は Sync 区間の暗黙 Tx（writer 保持）の中にあり、別セッションの
/// `REVOKE` は Sync の commit まで待たされる（Issue #4321）。Sync で portal は破棄され、`REVOKE` は commit の後に
/// 反映されて以後の書き込みは `42501` になる。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 判定の時点（Issue #3561）
#[test]
fn wire_suspended_write_portal_holds_the_writer_until_sync() {
    let (addr, _guard, core) = serve("wire-resume-write", false);
    let sql = "INSERT INTO s.t (id, name) VALUES (10, 'a'), (11, 'b') RETURNING id";
    let mut a = suspend_portal(addr, &core, false, sql);
    let mut owner = bound_session(OWNER, true);
    std::thread::scope(|scope| {
        let revoke = scope.spawn(|| {
            setup(
                &core,
                OBSERVER_TENANT,
                &mut owner,
                "REVOKE USAGE ON SCHEMA s FROM alice",
            );
        });
        // REVOKE が writer を待っている間に Sync で commit する。
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(!revoke.is_finished(), "REVOKE must wait for the section");
        send_length_prefixed_message(&mut a, b'S', &[]);
        let replies = read_until_ready(&mut a);
        assert_eq!(kinds(&replies).last().copied(), Some(b'Z'));
        revoke.join().expect("revoke completes after the commit");
    });
    // 以後の書き込みは USAGE の取り消しで拒否される。取り消しの前に Parse した文 `st` は Bind で、新しい文は Parse で止まる。
    expect_error_at(
        "bind after revoke",
        &bind_execute_named(&mut a, "st", None),
        b"EZ",
        "42501",
    );
    send_length_prefixed_message(&mut a, b'P', &parse_body("st2", sql, 0));
    send_bind_named_portal_no_sync(&mut a, "p2", "st2");
    send_length_prefixed_message(&mut a, b'E', &execute_body("p2", 0));
    send_length_prefixed_message(&mut a, b'S', &[]);
    let replies = read_until_ready(&mut a);
    expect_error_at("write after revoke", &replies, b"EZ", "42501");
}

/// 行数上限で中断した portal の続きの Execute は、参照先のビューが作り直された後に権限を付け直しても
/// 行を返さず、保持行を手放す。自動コミットは Execute の同一性の照合（定義の本文・版の差）で `0A000`、
/// 明示トランザクションは `BEGIN` 時点と最新の定義の版の照合で `40001`。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 判定の時点（Issue #3561）。作り直されたビューは別の関係として続きの Execute でも拒否する
#[test]
fn wire_suspended_portal_resume_rejects_recreated_view() {
    let sql = "SELECT id, name FROM s.v ORDER BY id";
    let view = "SELECT id, name FROM s.t";
    for (shape, recreated) in [
        ("same body", view.to_string()),
        ("changed body", format!("{view} WHERE id > 0")),
    ] {
        for explicit_tx in [false, true] {
            let label = format!("{shape} explicit={explicit_tx}");
            let (addr, _guard, core) = serve("wire-resume-recreated-view", false);
            let mut owner = bound_session(OWNER, true);
            for s in [
                format!("CREATE VIEW s.v AS {view}"),
                "GRANT SELECT ON s.v TO alice".to_string(),
            ] {
                setup(&core, OBSERVER_TENANT, &mut owner, &s);
            }
            let mut a = suspend_portal(addr, &core, explicit_tx, sql);
            for s in [
                "DROP VIEW s.v".to_string(),
                format!("CREATE VIEW s.v AS {recreated}"),
                "GRANT SELECT ON s.v TO alice".to_string(),
            ] {
                setup(&core, OBSERVER_TENANT, &mut owner, &s);
            }
            let message = if explicit_tx {
                let m =
                    expect_error_at(&label, &execute_with_limit(&mut a, "p", 0), b"EZ", "40001");
                expect_error_at(
                    &format!("{label} again"),
                    &execute_with_limit(&mut a, "p", 0),
                    b"EZ",
                    "25P02",
                );
                assert_eq!(kinds(&simple(&mut a, "ROLLBACK")), b"CZ".to_vec());
                m
            } else {
                // 2 つ目の Execute はエラー後の読み捨てで無応答になる。
                send_length_prefixed_message(&mut a, b'E', &execute_body("p", 0));
                send_length_prefixed_message(&mut a, b'E', &execute_body("p", 0));
                send_length_prefixed_message(&mut a, b'S', &[]);
                expect_error_at(&label, &read_until_ready(&mut a), b"EZ", "0A000")
            };
            // 明示 Tx は `BEGIN` の後の定義の変化として `40001`（Issue #4726）。
            let wording = if explicit_tx {
                "could not serialize access due to read/write dependencies among transactions"
            } else {
                "the relations referenced by this portal changed since it was bound"
            };
            assert!(message.ends_with(wording), "{label}: wording {message:?}");
            let after = execute_with_limit(&mut a, "p", 0);
            assert!(!kinds(&after).contains(&b'D'), "{label}: no rows after");
        }
    }
}
