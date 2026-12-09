//! Parse と Execute の間に別セッションが REVOKE・`ALTER ROLE` を流したときの、DDL 済みの Tx の拡張クエリの判定
//! （SQL-80 のポインタ、Issue #3744。親 #3696。設計記録: `docs/design/explicit-transaction.md` の「#3744 の実装記録」）。
//!
//! 時間計測（書き込みロックの待機上限 `with_write_lock_wait` の経過）に依存するため、束ね先へ入れず単独のバイナリにする
//! （`.claude/rules/coding-rust.md`）。判定は SQLSTATE・文言と結果の一致だけで、待機時間の長短では結果が変わらない形
//! （待機上限を過ぎれば必ず `55P03`）にする。
//!
//! 観測する事実:
//! - DDL 済みの Tx は redb の write txn（single-writer）を保持するので、別セッションの REVOKE・`ALTER ROLE` は確定できず、
//!   待機上限の後に `55P03` で拒否される。保持中の Tx の所有者相当の拡張クエリは、簡易クエリと同じ結果を返す。
//! - writer を取る前（DDL の前）に別セッションの REVOKE が確定した場合、ACL の対象の古い準備済み文は DDL の後に通らない。
//!   所有者相当の主体は ACL を引かないので、結果は簡易クエリと同じ。

use std::sync::Arc;
use std::time::Duration;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

#[path = "../src/test_util/temp_db.rs"]
mod temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn ctx() -> PolicyContext {
    PolicyContext::with_visibilities("alice", [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn operator() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    assert!(s.bind_resolution_tenant("alice"));
    s
}

/// 運用者権限つきの束縛ロール `ra`（ID 1。所有者相当）。
fn owner() -> SessionState {
    let mut s = operator();
    s.bind_role_ids(1, 1);
    s
}

/// ACL の対象 `rb`（ID 2）。
fn subject() -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant("alice"));
    s.bind_role_ids(2, 2);
    s
}

fn world(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_write_lock_wait(Duration::from_millis(150));
    let mut op = operator();
    for q in ["CREATE ROLE ra", "CREATE ROLE rb"] {
        core.execute_sql_in_session(&ctx(), &mut op, q)
            .unwrap_or_else(|e| panic!("{q}: {e}"));
    }
    // 表の所有者は `ra`（束縛済みの運用者権限つきセッションで作る）。
    let mut own = owner();
    for q in ["CREATE TABLE tc (n INTEGER)", "GRANT SELECT ON tc TO rb"] {
        core.execute_sql_in_session(&ctx(), &mut own, q)
            .unwrap_or_else(|e| panic!("{q}: {e}"));
    }
    (core, CleanupGuard(path))
}

fn text(r: &Result<SqlOutcome, SqlSurfaceError>) -> String {
    match r {
        Ok(SqlOutcome::Query(q)) => format!("ok SELECT {}", q.rows.len()),
        Ok(other) => {
            let d = format!("{other:?}");
            format!(
                "ok {}",
                d.chars()
                    .take_while(|c| c.is_alphanumeric())
                    .collect::<String>()
            )
        }
        Err(e) => format!("{}: {e}", e.wire_code()),
    }
}

fn simple<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx(), s, t, sql)
}

/// 別セッションの autocommit（Tx と書き込みロックを争う）。
fn other_session(core: &EngineCore, sql: &str) -> String {
    text(&core.execute_sql_in_session(&ctx(), &mut owner(), sql))
}

/// Parse の結果（準備済み文）。
fn parse<'a>(
    core: &'a EngineCore,
    s: &SessionState,
    t: &SessionTransaction<'a>,
    sql: &str,
) -> Result<Arc<engine::core::PreparedSql>, SqlSurfaceError> {
    Ok(Arc::new(core.parse_sql_prepared_with_declared_in_txn(
        s,
        t,
        sql,
        &[],
    )?))
}

/// Bind・再検査・Execute（wire と同じ順）。
fn bind_execute<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    prepared: &Arc<engine::core::PreparedSql>,
) -> Result<SqlOutcome, SqlSurfaceError> {
    let refreshed = core.refresh_prepared_in_txn(s, t, prepared)?;
    let before = core.prepared_relation_identity_in_txn(s, t, &refreshed)?;
    let parsed = core.bind_refreshed_in_txn(s, t, &refreshed, &[])?;
    core.describe_parsed_in_txn(s, t, &parsed)?;
    core.check_prepared_relation_identity(s, t, &refreshed, &before)?;
    core.recheck_prepared_read_privileges_in_txn(s, t, &refreshed, &parsed)?;
    core.execute_prepared_in_txn(&ctx(), s, t, &refreshed, &parsed)
}

const LOCK_TIMEOUT: &str = "55P03: write lock not available: timed out waiting for writer";

/// DDL 済みの Tx が writer を保持する間、別セッションの REVOKE・`ALTER ROLE` は待機上限の後に `55P03`。
/// Parse の後・Execute の前にそれらが流れても、所有者相当の拡張クエリの結果は簡易クエリと同じ。
#[test]
fn ddl_txn_holds_the_writer_so_acl_changes_wait_and_time_out() {
    let (core, _g) = world("sql3744-interrupt-writer");
    let mut own = owner();
    let mut t = core.new_session_transaction();
    simple(&core, &mut own, &mut t, "BEGIN").expect("begin");
    simple(&core, &mut own, &mut t, "CREATE TABLE tb (n INTEGER)").expect("ddl");
    let prepared = parse(&core, &own, &t, "SELECT n FROM tc").expect("parse");
    // Parse の後・Execute の前の別セッションの変更は、確定できない。
    for q in [
        "REVOKE SELECT ON tc FROM rb",
        "ALTER ROLE ra NOINHERIT",
        "ALTER ROLE rb NOINHERIT",
    ] {
        assert_eq!(other_session(&core, q), LOCK_TIMEOUT, "{q}");
    }
    let ext = bind_execute(&core, &mut own, &mut t, &prepared);
    let sim = simple(&core, &mut own, &mut t, "SELECT n FROM tc");
    assert_eq!(text(&ext), "ok SELECT 0");
    assert_eq!(text(&ext), text(&sim));
    simple(&core, &mut own, &mut t, "ROLLBACK").expect("rollback");
    // Tx を閉じた後は確定できる（待機は Tx の writer が理由）。
    assert_eq!(
        other_session(&core, "REVOKE SELECT ON tc FROM rb"),
        "ok GrantRevoke"
    );
    assert_eq!(
        other_session(&core, "ALTER ROLE ra NOINHERIT"),
        "ok AlterRole"
    );
}

/// writer を取る前（DDL の前）に別セッションの REVOKE が確定した場合: ACL の対象の古い準備済み文は DDL の後に通らず
/// （固定文言の `0A000`）、所有者相当の古い準備済み文は ACL を引かないので簡易クエリと同じ結果。
// intentional: docs/design/explicit-transaction.md
// 根拠の節: 「#3818 の実装記録」
#[test]
fn revoke_committed_before_ddl_does_not_let_stale_acl_subject_through() {
    let (core, _g) = world("sql3744-interrupt-revoke");
    let mut own = owner();
    let mut sub = subject();
    let mut t = core.new_session_transaction();
    simple(&core, &mut own, &mut t, "BEGIN").expect("begin");
    // 付与済みの間に、所有者・ACL の対象の双方が Parse する（DDL の前なので ACL の対象も Parse を通る）。
    let owner_stmt = parse(&core, &own, &t, "SELECT n FROM tc").expect("owner parse");
    let subject_stmt = parse(&core, &sub, &t, "SELECT n FROM tc").expect("subject parse");
    // Tx は writer を持たないので、別セッションの REVOKE が確定する。
    assert_eq!(
        other_session(&core, "REVOKE SELECT ON tc FROM rb"),
        "ok GrantRevoke"
    );
    simple(&core, &mut own, &mut t, "CREATE TABLE tb (n INTEGER)").expect("ddl");
    let sub_ext = bind_execute(&core, &mut sub, &mut t, &subject_stmt);
    assert_eq!(text(&sub_ext), "0A000: not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet");
    let own_ext = bind_execute(&core, &mut own, &mut t, &owner_stmt);
    let own_simple = simple(&core, &mut own, &mut t, "SELECT n FROM tc");
    assert_eq!(text(&own_ext), "ok SELECT 0");
    assert_eq!(text(&own_ext), text(&own_simple));
    simple(&core, &mut own, &mut t, "ROLLBACK").expect("rollback");
}
