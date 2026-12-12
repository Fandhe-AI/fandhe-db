//! 準備済みの書き込み文の `RETURNING` の列が、Bind 後の表の作り直しで食い違うときの拡張クエリの応答を wire 越しで
//! 固定する（Issue #3564。ポインタ: SQL-21・SQL-31。設計記録は `docs/design/schema-tenant-namespace.md`
//! 「判定の時点（Issue #3561）」・`docs/design/sql-returning.md`）。
//!
//! Bind 時の結果列と実行時の表定義が食い違う Execute は、書き込みの前に `0A000` で拒否される（commit 後の
//! `may_be_committed` にならず、行は書かれない）。明示トランザクションで `BEGIN` の後に作り直された表は、
//! Describe(S)・Bind・Execute がそろって新しい定義の列で通る。束縛の作り方は `wire_schema_usage_extended.rs` と同じ。
//! サーバーはポート 0・一意な一時 DB で独立させる。

use crate::common;
use crate::temp_db;
use crate::wire_schema_usage_extended::{
    bound_session, ctx, execute_portal, expect_error_at, kinds, parse_named, read_until_ready,
    setup, simple, Reply,
};

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::sql::mode::SessionState;
use engine::storage::Storage;

use common::*;

const TENANT: &str = "tenant-a";
/// SCHEMA `s` を作る所有者ロールの ID（作成順。`alice` が 1）。
const OWNER: u64 = 2;
/// float8 の型 OID。
const FLOAT8_OID: i32 = 701;

fn serve(label: &str) -> (std::net::SocketAddr, temp_db::CleanupGuard, Arc<EngineCore>) {
    let path = temp_db::unique_db_path(label);
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    let mut op = SessionState::default();
    op.allow_ddl();
    setup(&core, TENANT, &mut op, "CREATE ROLE alice LOGIN");
    setup(&core, TENANT, &mut op, "CREATE ROLE owner_r");
    let mut owner = bound_session(OWNER, true);
    setup(&core, TENANT, &mut owner, "CREATE SCHEMA s");
    setup(
        &core,
        TENANT,
        &mut owner,
        "GRANT USAGE ON SCHEMA s TO alice",
    );
    create_w(&core, &mut owner, "BIGINT");
    let users_path = write_user_store_file(&[("alice", TENANT, "pw-alice")]);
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

/// 列 `n` の型を指定して `s.w` を作り、行 1 件と alice への付与を入れる。
fn create_w(core: &EngineCore, owner: &mut SessionState, ty: &str) {
    for sql in [
        format!("CREATE TABLE s.w (id BIGINT PRIMARY KEY, n {ty})"),
        "INSERT INTO s.w (id, n) VALUES (1, 5)".to_string(),
        "GRANT SELECT, INSERT, UPDATE, DELETE ON s.w TO alice".to_string(),
    ] {
        setup(core, TENANT, owner, &sql);
    }
}

fn recreate_w(core: &EngineCore) {
    let mut owner = bound_session(OWNER, true);
    setup(core, TENANT, &mut owner, "DROP TABLE s.w");
    create_w(core, &mut owner, "DOUBLE PRECISION");
}

/// 名前付き portal へ Bind して Flush し、BindComplete だけを読む（Sync しない）。
fn bind_then_flush(stream: &mut TcpStream, portal: &str, statement: &str) {
    let mut body = Vec::new();
    body.extend_from_slice(portal.as_bytes());
    body.push(0);
    body.extend_from_slice(statement.as_bytes());
    body.push(0);
    body.extend_from_slice(&0i16.to_be_bytes());
    body.extend_from_slice(&0i16.to_be_bytes());
    body.extend_from_slice(&0i16.to_be_bytes());
    send_length_prefixed_message(stream, b'B', &body);
    send_length_prefixed_message(stream, b'H', &[]);
    assert_eq!(read_message(stream).0, b'2', "BindComplete");
}

fn execute_then_sync(stream: &mut TcpStream, portal: &str) -> Vec<Reply> {
    execute_portal(stream, portal)
}

const WRITES: &[&str] = &[
    "INSERT INTO s.w (id, n) VALUES (2, 7) RETURNING n",
    "DELETE FROM s.w WHERE id = 1 RETURNING n",
    "UPDATE s.w SET n = 7 WHERE id = 1 RETURNING n",
];

// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 判定の時点（Issue #3561）。Bind 後の定義変更は書き込みの前に固定文言の 0A000 で拒否する
#[test]
fn wire_definition_change_after_bind_is_rejected_before_write() {
    for (i, sql) in WRITES.iter().enumerate() {
        for explicit in [false, true] {
            let (addr, _guard, core) = serve(&format!("wire-returning-def-{i}-{explicit}"));
            let mut a = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
            if explicit {
                assert_eq!(kinds(&simple(&mut a, "BEGIN")), b"CZ".to_vec(), "begin");
            }
            assert_eq!(kinds(&parse_named(&mut a, "stmt", sql)), b"1Z".to_vec());
            bind_then_flush(&mut a, "p", "stmt");
            recreate_w(&core);
            let replies = execute_then_sync(&mut a, "p");
            let label = format!("{sql} explicit={explicit}");
            let message = expect_error_at(&label, &replies, b"EZ", "0A000");
            assert!(message.contains("re-prepare the statement"), "{message}");
            let (_, body) = replies.iter().find(|(k, _)| *k == b'E').expect("error");
            assert!(
                !String::from_utf8_lossy(body).contains("may_be_committed"),
                "{label}: rejected before commit"
            );
            if explicit {
                let _ = simple(&mut a, "ROLLBACK");
            }
            // 書き込みは起きていない（再作成後の 1 行のまま）。
            let rows = simple(&mut a, "SELECT id, n FROM s.w");
            assert_eq!(kinds(&rows), b"TDCZ".to_vec(), "{label}: rows unchanged");
        }
    }
}

/// `BEGIN` の後に作り直された表への書き込み文は、Describe(S)・Bind・Execute がそろって新しい定義の列で通る。
#[test]
fn wire_explicit_txn_recreated_table_columns_agree() {
    let (addr, _guard, core) = serve("wire-returning-def-agree");
    let mut a = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
    assert_eq!(kinds(&simple(&mut a, "BEGIN")), b"CZ".to_vec(), "begin");
    recreate_w(&core);
    let sql = "INSERT INTO s.w (id, n) VALUES (2, 7) RETURNING n";
    assert_eq!(kinds(&parse_named(&mut a, "stmt", sql)), b"1Z".to_vec());
    let described = crate::wire_schema_usage_extended::describe_named(&mut a, "stmt");
    let (_, row_desc) = described
        .iter()
        .find(|(k, _)| *k == b'T')
        .expect("RowDescription");
    assert!(
        row_desc.windows(4).any(|w| w == FLOAT8_OID.to_be_bytes()),
        "new definition's type: {row_desc:?}"
    );
    bind_then_flush(&mut a, "p", "stmt");
    assert_eq!(kinds(&execute_then_sync(&mut a, "p")), b"DCZ".to_vec());
    assert_eq!(kinds(&simple(&mut a, "COMMIT")), b"CZ".to_vec(), "commit");
}
