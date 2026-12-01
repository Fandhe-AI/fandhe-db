//! 明示トランザクション内の SCHEMA 配下の表への `CREATE [UNIQUE] INDEX`・`DROP INDEX`（SQL-80・TABLE-27 のポインタ、
//! Issue #3725。設計記録: `docs/design/explicit-transaction.md`「#3725 の実装記録」）の結合テスト。
//!
//! 受理の matrix（savepoint の位置 × COMMIT・ROLLBACK）、未修飾の索引名の解決が別の SCHEMA の同名の索引を取り違えない
//! こと（両方向の `search_path`。P0）、一意索引の検査、`IF [NOT] EXISTS` の no-op、後続文を閉じる印、SCHEMA の消失、
//! 3 テナントの越境の差分検査を固定する。REVOKE 後の再判定は所有者相当のセッションでは観測できないため、
//! 単体テスト（`core/txn_ddl/schema_recheck_tests.rs`）が担う。`sql80_txn_schema_table.rs` と同じ流儀。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
            .with_write_lock_wait(std::time::Duration::from_millis(150)),
        CleanupGuard(path),
    )
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn ddl_session() -> SessionState {
    let mut session = SessionState::default();
    session.allow_ddl();
    session
}

fn tx_as<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx(tenant), session, txn, sql)
}

fn tx<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    tx_as(core, "alice", session, txn, sql)
}

fn tx_ok<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> SqlOutcome {
    tx(core, session, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

fn tx_code<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> &'static str {
    tx(core, session, txn, sql).expect_err(sql).wire_code()
}

fn auto_as(core: &EngineCore, tenant: &str, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_session(&ctx(tenant), &mut ddl_session(), sql)
}

fn auto_ok(core: &EngineCore, sql: &str) {
    auto_ok_as(core, "alice", sql);
}

fn auto_ok_as(core: &EngineCore, tenant: &str, sql: &str) {
    auto_as(core, tenant, sql).unwrap_or_else(|e| panic!("{tenant}: {sql}: {e:?}"));
}

fn auto_code(core: &EngineCore, tenant: &str, sql: &str) -> &'static str {
    auto_as(core, tenant, sql).expect_err(sql).wire_code()
}

/// 明示 Tx を開始し、`search_path` を指定されていれば設定する。
fn begin_session<'a>(
    core: &'a EngineCore,
    search_path: Option<&str>,
) -> (SessionState, SessionTransaction<'a>) {
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(core, &mut session, &mut txn, "BEGIN");
    if let Some(p) = search_path {
        tx_ok(
            core,
            &mut session,
            &mut txn,
            &format!("SET search_path TO {p}"),
        );
    }
    (session, txn)
}

/// 索引（修飾名 `idx_qualified`）が確定済みカタログに在るか。同名の `CREATE INDEX` が `42P07` なら在る。
/// 無ければ作れてしまうので直後に消して元へ戻す。
fn index_exists(
    core: &EngineCore,
    table: &str,
    idx_unqualified: &str,
    idx_qualified: &str,
) -> bool {
    match auto_as(
        core,
        "alice",
        &format!("CREATE INDEX {idx_unqualified} ON {table} (body)"),
    ) {
        Ok(_) => {
            auto_ok(core, &format!("DROP INDEX {idx_qualified}"));
            false
        }
        Err(e) => {
            assert_eq!(e.wire_code(), "42P07", "{table}");
            true
        }
    }
}

fn prepare_schema_table(core: &EngineCore) {
    auto_ok(core, "CREATE SCHEMA s");
    auto_ok(core, "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)");
}

fn outcome_line(sql: &str, r: Result<SqlOutcome, SqlSurfaceError>) -> String {
    match r {
        Ok(_) => format!("{sql} => ok"),
        Err(e) => format!("{sql} => {} {e}", e.wire_code()),
    }
}

/// matrix: 索引の作成。savepoint の位置（無し・作成前・作成後）× 一意の有無。終わりは COMMIT。
#[test]
fn create_index_in_schema_matrix() {
    for unique in [false, true] {
        for sp in [None, Some("before"), Some("after")] {
            let label = format!("{unique}-{sp:?}");
            let (core, _g) = new_core("sql3725-create");
            prepare_schema_table(&core);
            let (mut session, mut txn) = begin_session(&core, None);
            if sp == Some("before") {
                tx_ok(&core, &mut session, &mut txn, "SAVEPOINT a");
            }
            let kw = if unique { "UNIQUE " } else { "" };
            tx_ok(
                &core,
                &mut session,
                &mut txn,
                &format!("CREATE {kw}INDEX i ON s.t (body)"),
            );
            if sp == Some("after") {
                tx_ok(&core, &mut session, &mut txn, "SAVEPOINT a");
            }
            if sp.is_some() {
                tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO a");
            }
            let survives = sp != Some("before");
            tx_ok(&core, &mut session, &mut txn, "COMMIT");
            assert_eq!(index_exists(&core, "s.t", "i", "s.i"), survives, "{label}");
        }
    }
}

/// ROLLBACK では何も残らない。
#[test]
fn rollback_leaves_no_index() {
    let (core, _g) = new_core("sql3725-rollback");
    prepare_schema_table(&core);
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE INDEX i ON s.t (body)",
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert!(!index_exists(&core, "s.t", "i", "s.i"));
}

/// 同じ Tx の同名の再作成は `42P07`、作成前へ `ROLLBACK TO` すれば作り直せる。
#[test]
fn duplicate_name_and_rollback_to_before_creation() {
    let (core, _g) = new_core("sql3725-dupname");
    prepare_schema_table(&core);
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT a");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE INDEX i ON s.t (body)",
    );
    assert_eq!(
        tx_code(
            &core,
            &mut session,
            &mut txn,
            "CREATE INDEX i ON s.t (body)"
        ),
        "42P07"
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO a");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE INDEX i ON s.t (body)",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert!(index_exists(&core, "s.t", "i", "s.i"));
}

/// 一意索引の強制は同じ Tx から効き、COMMIT 後も残る。
#[test]
fn unique_index_is_enforced_in_and_after_the_transaction() {
    let (core, _g) = new_core("sql3725-unique");
    prepare_schema_table(&core);
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE UNIQUE INDEX u ON s.t (body)",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    auto_ok(&core, "INSERT INTO s.t (id, body) VALUES (1, 'x')");
    assert_eq!(
        auto_code(&core, "alice", "INSERT INTO s.t (id, body) VALUES (2, 'x')"),
        "23505"
    );
}

/// 既存行が重複していれば `23505` で Tx が失敗し、作成前の savepoint へ戻れる。文言に内部キーを含まない。
#[test]
fn unique_index_over_duplicate_rows_fails_and_rolls_back_to_savepoint() {
    let (core, _g) = new_core("sql3725-dup");
    prepare_schema_table(&core);
    auto_ok(
        &core,
        "INSERT INTO s.t (id, body) VALUES (1, 'x'), (2, 'x')",
    );
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT a");
    let err = tx(
        &core,
        &mut session,
        &mut txn,
        "CREATE UNIQUE INDEX u ON s.t (body)",
    )
    .expect_err("duplicate");
    assert_eq!(err.wire_code(), "23505");
    assert!(!format!("{err}").contains('#'), "{err}");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO a");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE INDEX u ON s.t (body)",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert!(index_exists(&core, "s.t", "u", "s.u"));
}

/// 確定済みの `s.i` の DROP は COMMIT で確定し、ROLLBACK・ROLLBACK TO で戻る。
#[test]
fn drop_index_in_schema_matrix() {
    for (rollback_to, commit) in [(false, true), (false, false), (true, true), (true, false)] {
        let label = format!("{rollback_to}-{commit}");
        let (core, _g) = new_core("sql3725-drop");
        prepare_schema_table(&core);
        auto_ok(&core, "CREATE INDEX i ON s.t (body)");
        let (mut session, mut txn) = begin_session(&core, None);
        if rollback_to {
            tx_ok(&core, &mut session, &mut txn, "SAVEPOINT a");
        }
        tx_ok(&core, &mut session, &mut txn, "DROP INDEX s.i");
        if rollback_to {
            tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO a");
        }
        let dropped = !rollback_to && commit;
        tx_ok(
            &core,
            &mut session,
            &mut txn,
            if commit { "COMMIT" } else { "ROLLBACK" },
        );
        assert_eq!(index_exists(&core, "s.t", "i", "s.i"), !dropped, "{label}");
    }
}

/// `IF [NOT] EXISTS` の no-op は印を立てず、後の非 DDL 文が通る。
#[test]
fn if_exists_noops_do_not_close_the_transaction() {
    let (core, _g) = new_core("sql3725-noop");
    prepare_schema_table(&core);
    auto_ok(&core, "CREATE INDEX i ON s.t (body)");
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE INDEX IF NOT EXISTS i ON s.t (body)",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "DROP INDEX IF EXISTS s.nothing",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "INSERT INTO s.t (id, body) VALUES (1, 'x')",
    );
    tx_ok(&core, &mut session, &mut txn, "SELECT id FROM s.t");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
}

/// 閉じる側の印: SCHEMA 配下の `DROP INDEX` の後の非 DDL 文は `0A000`（`removed`）。
// intentional: docs/design/explicit-transaction.md
#[test]
fn drop_index_closes_later_statements() {
    let (core, _g) = new_core("sql3725-marks");
    prepare_schema_table(&core);
    auto_ok(&core, "CREATE INDEX i ON s.t (body)");
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(&core, &mut session, &mut txn, "DROP INDEX s.i");
    assert_eq!(
        tx_code(&core, &mut session, &mut txn, "SELECT id FROM s.t"),
        "0A000"
    );
}

/// 名前解決 (a): `search_path = s, public`。同じ Tx で作った `s.i` を未修飾の `DROP INDEX i` が消し、`public.i` を残す。
#[test]
fn unqualified_drop_resolves_to_the_schema_index_created_in_the_transaction() {
    let (core, _g) = new_core("sql3725-path-a");
    prepare_schema_table(&core);
    auto_ok(
        &core,
        "CREATE TABLE public.t (id BIGINT PRIMARY KEY, body TEXT)",
    );
    auto_ok(&core, "CREATE INDEX i ON public.t (body)");
    let (mut session, mut txn) = begin_session(&core, Some("s, public"));
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE INDEX i ON s.t (body)",
    );
    tx_ok(&core, &mut session, &mut txn, "DROP INDEX i");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert!(
        index_exists(&core, "public.t", "i", "public.i"),
        "public.i must survive"
    );
    assert!(!index_exists(&core, "s.t", "i", "s.i"), "s.i must be gone");
}

/// 名前解決 (b): `search_path = public, s`。確定済みの `s.i` があっても、同じ Tx で作った `public.i` が先順位で、
/// 未修飾の `DROP INDEX i` は `public.i` を消し `s.i` を残す。
#[test]
fn unqualified_drop_resolves_to_the_public_index_created_in_the_transaction() {
    let (core, _g) = new_core("sql3725-path-b");
    prepare_schema_table(&core);
    auto_ok(
        &core,
        "CREATE TABLE public.t (id BIGINT PRIMARY KEY, body TEXT)",
    );
    auto_ok(&core, "CREATE INDEX i ON s.t (body)");
    let (mut session, mut txn) = begin_session(&core, Some("public, s"));
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE INDEX i ON public.t (body)",
    );
    tx_ok(&core, &mut session, &mut txn, "DROP INDEX i");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert!(index_exists(&core, "s.t", "i", "s.i"), "s.i must survive");
    assert!(
        !index_exists(&core, "public.t", "i", "public.i"),
        "public.i must be gone"
    );
}

/// 未修飾の表名（同じ Tx で作った `s.t`）への `CREATE INDEX` は `s.t` に付き、`public.t` に付かない。
#[test]
fn unqualified_create_index_targets_the_schema_table_created_in_the_transaction() {
    let (core, _g) = new_core("sql3725-unq-create");
    auto_ok(&core, "CREATE SCHEMA s");
    auto_ok(
        &core,
        "CREATE TABLE public.t (id BIGINT PRIMARY KEY, body TEXT)",
    );
    let (mut session, mut txn) = begin_session(&core, Some("s, public"));
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
    );
    tx_ok(&core, &mut session, &mut txn, "CREATE INDEX i ON t (body)");
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert!(index_exists(&core, "s.t", "i", "s.i"));
    assert!(!index_exists(&core, "public.t", "i", "public.i"));
}

/// 同じ Tx で作った SCHEMA 配下の表への索引、確定済みの `public.i` と同名の索引を `s` に作れること。
#[test]
fn index_on_table_created_in_the_same_transaction_and_same_name_in_another_schema() {
    let (core, _g) = new_core("sql3725-same-tx");
    auto_ok(&core, "CREATE SCHEMA s");
    auto_ok(
        &core,
        "CREATE TABLE public.t (id BIGINT PRIMARY KEY, body TEXT)",
    );
    auto_ok(&core, "CREATE INDEX i ON public.t (body)");
    let (mut session, mut txn) = begin_session(&core, None);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE s.t2 (id BIGINT PRIMARY KEY, body TEXT)",
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE INDEX i ON s.t2 (body)",
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert!(index_exists(&core, "s.t2", "i", "s.i"));
    assert!(index_exists(&core, "public.t", "i", "public.i"));
}

/// SCHEMA を消した後の索引 DDL は拒否される。
#[test]
fn index_ddl_against_a_dropped_schema_is_refused() {
    let (core, _g) = new_core("sql3725-dropped-schema");
    prepare_schema_table(&core);
    auto_ok(&core, "DROP SCHEMA s CASCADE");
    let (mut session, mut txn) = begin_session(&core, None);
    let code = tx_code(
        &core,
        &mut session,
        &mut txn,
        "CREATE INDEX j ON s.t (body)",
    );
    assert!(["3F000", "42P01"].contains(&code), "{code}");
}

/// COMMIT した SCHEMA 配下の索引は再オープン後も残り、強制される。
#[test]
fn committed_schema_index_survives_reopen() {
    let path = unique_db_path("sql3725-reopen");
    let _g = CleanupGuard(path.clone());
    {
        let storage = Storage::open(&path).expect("open");
        let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
        prepare_schema_table(&core);
        let (mut session, mut txn) = begin_session(&core, None);
        tx_ok(
            &core,
            &mut session,
            &mut txn,
            "CREATE UNIQUE INDEX u ON s.t (body)",
        );
        tx_ok(&core, &mut session, &mut txn, "COMMIT");
    }
    let storage = Storage::open(&path).expect("reopen");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    auto_ok(&core, "INSERT INTO s.t (id, body) VALUES (1, 'x')");
    assert_eq!(
        auto_code(&core, "alice", "INSERT INTO s.t (id, body) VALUES (2, 'x')"),
        "23505"
    );
}

/// 3 テナントの差分検査: bob・carol に同名の SCHEMA・表・索引・重複行がある世界と無い世界で、alice の応答が同一。
#[test]
fn other_tenants_objects_never_change_alices_responses() {
    fn run(with_others: bool) -> Vec<String> {
        let (core, _g) = new_core("sql3725-tenants");
        for t in ["alice", "bob", "carol"] {
            if t != "alice" && !with_others {
                continue;
            }
            auto_ok_as(&core, t, "CREATE SCHEMA s");
            auto_ok_as(
                &core,
                t,
                "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
            );
            auto_ok_as(&core, t, "CREATE INDEX i ON s.t (body)");
            if t != "alice" {
                auto_ok_as(
                    &core,
                    t,
                    "INSERT INTO s.t (id, body) VALUES (1, 'dup'), (2, 'dup')",
                );
            }
        }
        auto_ok_as(&core, "alice", "INSERT INTO s.t (id, body) VALUES (1, 'a')");
        let mut out = Vec::new();
        let (mut session, mut txn) = begin_session(&core, Some("s, public"));
        for sql in [
            "CREATE UNIQUE INDEX u ON s.t (body)",
            "CREATE INDEX u ON s.t (body)",
        ] {
            out.push(outline(&core, &mut session, &mut txn, sql));
        }
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
        let (mut session, mut txn) = begin_session(&core, Some("s, public"));
        for sql in [
            "DROP INDEX s.missing",
            "CREATE UNIQUE INDEX v ON t (body)",
            "DROP INDEX i",
        ] {
            out.push(outline(&core, &mut session, &mut txn, sql));
        }
        out
    }
    fn outline<'a>(
        core: &'a EngineCore,
        session: &mut SessionState,
        txn: &mut SessionTransaction<'a>,
        sql: &str,
    ) -> String {
        outcome_line(sql, tx(core, session, txn, sql))
    }
    let with = run(true);
    let without = run(false);
    assert_eq!(with, without);
    // 比較だけでは両方の世界が同じ向きに誤っても通るため、絶対値（Ok・SQLSTATE・固定文言・Tx 状態）も固定する。
    // 他テナントの重複行（bob・carol の `dup`）は一意索引の判定に混ざらず、`23505` にならない。
    // 2 本目の Tx は `DROP INDEX s.missing` の `42704` で中断状態になり、後続は `25P02`。
    let expected = [
        "CREATE UNIQUE INDEX u ON s.t (body) => ok",
        "CREATE INDEX u ON s.t (body) => 42P07 relation already exists: s.u",
        "DROP INDEX s.missing => 42704 index does not exist: s.missing",
        "CREATE UNIQUE INDEX v ON t (body) => 25P02 current transaction is aborted, commands ignored until end of transaction block",
        "DROP INDEX i => 25P02 current transaction is aborted, commands ignored until end of transaction block",
    ];
    assert_eq!(with, expected);
    for line in &with {
        assert!(!line.contains('#'), "{line}");
    }
}

/// bob が alice の SCHEMA を指す試行は、SCHEMA が存在しない世界と同一の応答（存在オラクルにしない）。
#[test]
fn cross_tenant_schema_reference_looks_like_a_missing_schema() {
    fn probe(core: &EngineCore) -> Vec<String> {
        let mut out = Vec::new();
        for sql in [
            "CREATE INDEX i ON s.t (body)",
            "DROP INDEX s.i",
            "DROP INDEX IF EXISTS s.i",
        ] {
            let mut session = ddl_session();
            let mut txn = core.new_session_transaction();
            tx_as(core, "bob", &mut session, &mut txn, "BEGIN").expect("begin");
            out.push(outcome_line(
                sql,
                tx_as(core, "bob", &mut session, &mut txn, sql),
            ));
        }
        out
    }
    let (core, _g) = new_core("sql3725-cross");
    auto_ok_as(&core, "alice", "CREATE SCHEMA s");
    auto_ok_as(
        &core,
        "alice",
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
    );
    auto_ok_as(&core, "alice", "CREATE INDEX i ON s.t (body)");
    let (core2, _g2) = new_core("sql3725-cross-none");
    let expected = [
        "CREATE INDEX i ON s.t (body) => 3F000 schema does not exist: s",
        "DROP INDEX s.i => 3F000 schema does not exist: s",
        "DROP INDEX IF EXISTS s.i => 3F000 schema does not exist: s",
    ];
    // 比較に加え、SCHEMA 不在の世界の絶対値（3F000 と固定文言。他テナントの存在を示す応答でない）を固定する。
    assert_eq!(probe(&core2), expected);
    assert_eq!(probe(&core), expected);
}
