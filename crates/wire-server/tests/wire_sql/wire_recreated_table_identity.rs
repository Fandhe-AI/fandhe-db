//! 同じ名前で作り直された表を別の表として識別する拡張クエリの応答を wire 越しで固定する（Issue #3576。
//! ポインタ: SQL-40。設計記録は `docs/design/schema-tenant-namespace.md`「同じ名前の作り直し（Issue #3576）」）。
//!
//! 明示トランザクションで、`BEGIN` の後に別の接続が SELECT の取り消し → 削除 → 同名の作成 → 付与を行うと、
//! Describe(S)・Bind・作り直す前に Bind した portal の Execute は `40001` で拒否され、列・行は返らず後続は
//! `25P02` になる。自動コミットでは、Parse の後に別の列の構成で作り直された表を、Bind の時点の判定と同じ表の
//! 列だけで返す。Bind の内側の競合（判定の後・列の導出の前の DDL）は wire 越しに決定的に起こせないため、
//! engine の単体テスト（`recreated_table_identity_tests`）が wire と同じ呼び出し順で固定する。
//! サーバーはポート 0・一意な一時 DB で独立させる。

use crate::common;
use crate::temp_db;
use crate::wire_schema_usage_extended::{
    bind_named_portal, bound_session, describe_named, execute_portal, expect_error_at, kinds,
    parse_named, read_until_ready, setup, simple,
};

use crate::wire_returning_definition_change::bind_then_flush;

use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::sql::mode::SessionState;
use engine::storage::Storage;

use common::*;

const TENANT: &str = "tenant-a";
/// 表を作る所有者ロールの ID（作成順。`alice` が 1）。
const OWNER: u64 = 2;
const SQL: &str = "SELECT n FROM w";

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
    create_w(&core, &mut owner, "BIGINT");
    setup(&core, TENANT, &mut owner, "GRANT SELECT ON w TO alice");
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

fn create_w(core: &EngineCore, owner: &mut SessionState, ty: &str) {
    setup(
        core,
        TENANT,
        owner,
        &format!("CREATE TABLE w (id BIGINT PRIMARY KEY, n {ty})"),
    );
    setup(core, TENANT, owner, "INSERT INTO w (id, n) VALUES (1, 5)");
}

/// `alice` の SELECT を取り消して表を作り直し、新しい表へ付与し直す。
fn recreate_w(core: &EngineCore, ty: &str, grant: bool) {
    let mut owner = bound_session(OWNER, true);
    setup(core, TENANT, &mut owner, "REVOKE SELECT ON w FROM alice");
    setup(core, TENANT, &mut owner, "DROP TABLE w");
    create_w(core, &mut owner, ty);
    if grant {
        setup(core, TENANT, &mut owner, "GRANT SELECT ON w TO alice");
    }
}

// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 同じ名前の作り直し（Issue #3576）。明示 Tx の `BEGIN` の後の作り直しは 40001（Issue #4726）
#[test]
fn wire_explicit_txn_rejects_table_recreated_after_begin() {
    let (addr, _guard, core) = serve("wire-recreated-explicit");
    let mut a = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
    assert_eq!(kinds(&simple(&mut a, "BEGIN")), b"CZ".to_vec(), "begin");
    assert_eq!(kinds(&parse_named(&mut a, "stmt", SQL)), b"1Z".to_vec());
    // 作り直す前に Bind した portal。
    assert_eq!(
        kinds(&bind_named_portal(&mut a, "old", "stmt")),
        b"2Z".to_vec()
    );
    recreate_w(&core, "DOUBLE PRECISION", true);

    let described = describe_named(&mut a, "stmt");
    expect_error_at("describe", &described, b"EZ", "40001");
    // 失敗した Tx の後続は 25P02。
    let after = execute_portal(&mut a, "old");
    expect_error_at("execute after abort", &after, b"EZ", "25P02");
    let _ = simple(&mut a, "ROLLBACK");

    // 作り直す前に Bind した portal の Execute 自体も拒否する（Describe を挟まない）。
    let (addr, _guard, core) = serve("wire-recreated-explicit-exec");
    let mut a = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
    assert_eq!(kinds(&simple(&mut a, "BEGIN")), b"CZ".to_vec(), "begin");
    assert_eq!(kinds(&parse_named(&mut a, "stmt", SQL)), b"1Z".to_vec());
    assert_eq!(
        kinds(&bind_named_portal(&mut a, "old", "stmt")),
        b"2Z".to_vec()
    );
    recreate_w(&core, "DOUBLE PRECISION", true);
    let executed = execute_portal(&mut a, "old");
    expect_error_at("execute", &executed, b"EZ", "40001");
    let _ = simple(&mut a, "ROLLBACK");

    // Bind も拒否し、BindComplete を返さない。
    let (addr, _guard, core) = serve("wire-recreated-explicit-bind");
    let mut a = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
    assert_eq!(kinds(&simple(&mut a, "BEGIN")), b"CZ".to_vec(), "begin");
    assert_eq!(kinds(&parse_named(&mut a, "stmt", SQL)), b"1Z".to_vec());
    recreate_w(&core, "DOUBLE PRECISION", true);
    let bound = bind_named_portal(&mut a, "p", "stmt");
    expect_error_at("bind", &bound, b"EZ", "40001");
    let _ = simple(&mut a, "ROLLBACK");
}

/// 陰性対照: 作り直しが無い場合と行の書き込みだけの場合は、行と CommandComplete を返す。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 同じ名前の作り直し（Issue #3576）。明示 Tx の `BEGIN` の後の作り直しは 40001（Issue #4726）
#[test]
fn wire_explicit_txn_without_recreation_returns_rows() {
    let (addr, _guard, core) = serve("wire-recreated-control");
    let mut a = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
    assert_eq!(kinds(&simple(&mut a, "BEGIN")), b"CZ".to_vec(), "begin");
    assert_eq!(kinds(&parse_named(&mut a, "stmt", SQL)), b"1Z".to_vec());
    let mut owner = bound_session(OWNER, true);
    setup(
        &core,
        TENANT,
        &mut owner,
        "INSERT INTO w (id, n) VALUES (2, 6)",
    );
    assert_eq!(
        kinds(&bind_named_portal(&mut a, "p", "stmt")),
        b"2Z".to_vec()
    );
    assert_eq!(kinds(&execute_portal(&mut a, "p")), b"DCZ".to_vec());
    assert_eq!(kinds(&simple(&mut a, "COMMIT")), b"CZ".to_vec(), "commit");
}

/// 自動コミット: Parse の後に別の列の型で作り直された表は、付与があれば新しい表の列で通り、付与が無ければ
/// `42501` で RowDescription を返さない。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 同じ名前の作り直し（Issue #3576）。明示 Tx の `BEGIN` の後の作り直しは 40001（Issue #4726）
#[test]
fn wire_autocommit_describe_follows_the_checked_table() {
    let (addr, _guard, core) = serve("wire-recreated-auto-grant");
    let mut a = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
    assert_eq!(kinds(&parse_named(&mut a, "stmt", SQL)), b"1Z".to_vec());
    recreate_w(&core, "DOUBLE PRECISION", true);
    let described = describe_named(&mut a, "stmt");
    let (_, row_desc) = described
        .iter()
        .find(|(k, _)| *k == b'T')
        .expect("RowDescription");
    assert!(
        row_desc.windows(4).any(|w| w == 701i32.to_be_bytes()),
        "new table's float8 column: {row_desc:?}"
    );

    let (addr, _guard, core) = serve("wire-recreated-auto-nogrant");
    let mut a = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
    assert_eq!(kinds(&parse_named(&mut a, "stmt", SQL)), b"1Z".to_vec());
    recreate_w(&core, "DOUBLE PRECISION", false);
    let described = describe_named(&mut a, "stmt");
    expect_error_at("describe without grant", &described, b"EZ", "42501");
}

/// 行ロック句つき SELECT も作り直しを拒否する。権限は SELECT に加えて UPDATE を付け直す。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 同じ名前の作り直し（Issue #3576）。明示 Tx の `BEGIN` の後の作り直しは 40001（Issue #4726）
#[test]
fn wire_explicit_txn_rejects_recreated_table_for_locking_select() {
    for (label, sql) in [
        ("update", "SELECT n FROM w FOR UPDATE"),
        ("share", "SELECT n FROM w FOR SHARE SKIP LOCKED"),
    ] {
        for step in ["describe", "bind", "execute"] {
            let (addr, _guard, core) = serve(&format!("wire-recreated-lock-{label}-{step}"));
            let mut owner = bound_session(OWNER, true);
            setup(&core, TENANT, &mut owner, "GRANT UPDATE ON w TO alice");
            let mut a = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
            assert_eq!(kinds(&simple(&mut a, "BEGIN")), b"CZ".to_vec(), "begin");
            assert_eq!(kinds(&parse_named(&mut a, "stmt", sql)), b"1Z".to_vec());
            if step == "execute" {
                assert_eq!(
                    kinds(&bind_named_portal(&mut a, "old", "stmt")),
                    b"2Z".to_vec()
                );
            }
            setup(&core, TENANT, &mut owner, "REVOKE UPDATE ON w FROM alice");
            recreate_w(&core, "DOUBLE PRECISION", true);
            setup(&core, TENANT, &mut owner, "GRANT UPDATE ON w TO alice");
            let replies = match step {
                "describe" => describe_named(&mut a, "stmt"),
                "bind" => bind_named_portal(&mut a, "p", "stmt"),
                _ => execute_portal(&mut a, "old"),
            };
            expect_error_at(step, &replies, b"EZ", "40001");
            let _ = simple(&mut a, "ROLLBACK");
        }
    }
}

/// Bind の結果形式の指定が列数と合わなくても、作り直しの検出（40001）が先に返る。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 同じ名前の作り直し（Issue #3576）。明示 Tx の `BEGIN` の後の作り直しは 40001（Issue #4726）
#[test]
fn wire_bind_reports_recreation_before_result_format_errors() {
    let (addr, _guard, core) = serve("wire-recreated-bind-formats");
    let mut a = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
    assert_eq!(kinds(&simple(&mut a, "BEGIN")), b"CZ".to_vec(), "begin");
    assert_eq!(kinds(&parse_named(&mut a, "stmt", SQL)), b"1Z".to_vec());
    recreate_w(&core, "DOUBLE PRECISION", true);
    let mut body = Vec::new();
    body.extend_from_slice(b"p\0stmt\0");
    body.extend_from_slice(&0i16.to_be_bytes());
    body.extend_from_slice(&0i16.to_be_bytes());
    body.extend_from_slice(&2i16.to_be_bytes());
    body.extend_from_slice(&1i16.to_be_bytes());
    body.extend_from_slice(&1i16.to_be_bytes());
    send_length_prefixed_message(&mut a, b'B', &body);
    send_length_prefixed_message(&mut a, b'S', &[]);
    let replies = read_until_ready(&mut a);
    expect_error_at("bind formats", &replies, b"EZ", "40001");
    let _ = simple(&mut a, "ROLLBACK");
}

/// 自動コミットで Bind の後に表が別の列の型で作り直されると、続きの Execute は portal の列と実行時の列の
/// 食い違いとして固定文言の `0A000` で拒否し、列メタも行も返さない。列が同一の作り直しは新しい表の行を返す。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 判定の時点（Issue #3561）。Bind の後の列の食い違いは Execute で固定文言の 0A000 で拒否する
#[test]
fn wire_autocommit_column_type_change_after_bind_is_rejected_at_execute() {
    let (addr, _guard, core) = serve("wire-recreated-auto-exec-type");
    let mut a = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
    assert_eq!(kinds(&parse_named(&mut a, "stmt", SQL)), b"1Z".to_vec());
    bind_then_flush(&mut a, "p", "stmt");
    recreate_w(&core, "DOUBLE PRECISION", true);
    let message = expect_error_at("execute", &execute_portal(&mut a, "p"), b"EZ", "0A000");
    assert_eq!(message, "cached plan must not change result type");

    // 陰性対照: 列が同一の作り直しは、最新の判定を通った新しい表から読む。
    let (addr, _guard, core) = serve("wire-recreated-auto-exec-same");
    let mut a = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
    assert_eq!(kinds(&parse_named(&mut a, "stmt", SQL)), b"1Z".to_vec());
    bind_then_flush(&mut a, "p", "stmt");
    recreate_w(&core, "BIGINT", true);
    assert_eq!(kinds(&execute_portal(&mut a, "p")), b"DCZ".to_vec());
}

/// 明示 Tx の読み取りは、`BEGIN` の後に取り消された権限では通らない（簡易クエリと拡張クエリ。Issue #4726）。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn wire_explicit_txn_requires_the_privileges_committed_at_statement_start() {
    let (addr, _guard, core) = serve("wire-txn-read-privilege-time");
    let mut a = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
    let mut owner = bound_session(OWNER, true);
    for extended in [false, true] {
        setup(&core, TENANT, &mut owner, "GRANT SELECT ON w TO alice");
        assert_eq!(kinds(&simple(&mut a, "BEGIN")), b"CZ".to_vec(), "begin");
        assert_eq!(kinds(&simple(&mut a, SQL)), b"TDCZ".to_vec(), "before");
        setup(&core, TENANT, &mut owner, "REVOKE SELECT ON w FROM alice");
        if extended {
            let parsed = parse_named(&mut a, "", SQL);
            expect_error_at("parse", &parsed, b"EZ", "42501");
        } else {
            expect_error_at("query", &simple(&mut a, SQL), b"EZ", "42501");
        }
        let _ = simple(&mut a, "ROLLBACK");
    }
}
