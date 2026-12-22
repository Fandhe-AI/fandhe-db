//! DDL を積んだ明示 Tx での拡張クエリ（Parse／Bind／Execute）の `COPY`（SQL-80・WIRE-17・WIRE-20・WIRE-21 のポインタ、
//! Issue #3723。親 #3696。設計記録: `docs/design/explicit-transaction.md`「#3723 の実装記録」）の結合テスト。
//!
//! wire-server の `COPY` 委譲経路と同じ呼び出し順（Parse → `refresh_prepared_in_txn` → `bind_refreshed_in_txn` →
//! `require_session_current` → `arm_copy_target`〔Bind 時の準備済み文を渡す〕→ `begin_copy_in_txn_armed` → 投入・確定）で、
//! 簡易クエリ（`begin_copy_in_txn`）と結果・Tx の状態・確定後の行数が一致することを固定する。Bind の後に DDL・`ROLLBACK TO`
//! が入った portal・SCHEMA 配下の関係を作った Tx・束縛ロール・一時表の経路は `0A000` で fail-closed のまま残り、
//! 他テナントの名前は存在の有無で応答が変わらない。

use std::sync::Arc;

use engine::core::{CopyPlan, EngineCore, ParsedSql, PreparedSql};
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

pub(crate) type Portal = (Arc<PreparedSql>, ParsedSql);

fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        CleanupGuard(path),
    )
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

/// DDL 権限を持ち、解決テナントを束縛したセッション（wire-server の接続と同じ）。
fn session_for(tenant: &str) -> SessionState {
    let mut session = SessionState::default();
    session.allow_ddl();
    assert!(session.bind_resolution_tenant(tenant));
    session
}

const CREATE_T: &str = "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT)";

fn auto(core: &EngineCore, tenant: &str, session: &mut SessionState, sql: &str) {
    core.execute_sql_in_session(&ctx(tenant), session, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn tx_ok<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) {
    core.execute_sql_in_txn(&ctx("alice"), session, txn, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn begin<'a>(core: &'a EngineCore, session: &mut SessionState, txn: &mut SessionTransaction<'a>) {
    tx_ok(core, session, txn, "BEGIN");
}

/// 確定済みの行数（別セッション・autocommit）。`Err` は `wire_code`。
fn read_rows(core: &EngineCore, tenant: &str, sql: &str) -> Result<usize, &'static str> {
    match core.execute_sql_in_session(&ctx(tenant), &mut SessionState::default(), sql) {
        Ok(SqlOutcome::Query(result)) => Ok(result.rows.len()),
        Ok(other) => panic!("expected Query, got {other:?}"),
        Err(e) => Err(e.wire_code()),
    }
}

/// Parse → Bind（wire の Bind と同じ順）。portal に相当する `(準備済み文, 束縛済みの文)` を返す。
pub(crate) fn bind_copy<'a>(
    core: &'a EngineCore,
    session: &SessionState,
    txn: &SessionTransaction<'a>,
    sql: &str,
) -> Result<Portal, SqlSurfaceError> {
    let prepared =
        Arc::new(core.parse_sql_prepared_with_declared_in_txn(session, txn, sql, &[])?);
    rebind(core, session, txn, &prepared)
}

/// 準備済み文からの Bind（Parse 済みの文を別の時点で束縛し直す）。
pub(crate) fn rebind<'a>(
    core: &'a EngineCore,
    session: &SessionState,
    txn: &SessionTransaction<'a>,
    prepared: &Arc<PreparedSql>,
) -> Result<Portal, SqlSurfaceError> {
    let refreshed = core.refresh_prepared_in_txn(session, txn, prepared)?;
    let parsed = core.bind_refreshed_in_txn(session, txn, &refreshed, &[])?;
    Ok((refreshed, parsed))
}

/// Execute の入口（wire-server の `COPY` 委譲経路と同じ順）で宛先を照合し、`COPY` 開始までを行う。
/// 失敗は wire-server と同じく Tx を中断状態へ倒す。
pub(crate) fn begin_extended<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    portal: &Portal,
    sql: &str,
    prepared: Option<&PreparedSql>,
) -> Result<CopyPlan, SqlSurfaceError> {
    if let Err(e) = portal.1.require_session_current(session) {
        txn.fail();
        return Err(e);
    }
    if let Err(e) = core.arm_copy_target(session, txn, &portal.1, prepared) {
        session.clear_copy_target_pin();
        txn.fail();
        return Err(e);
    }
    core.begin_copy_in_txn_armed(&ctx(tenant), session, txn, sql)
}

pub(crate) fn finish_from<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    plan: CopyPlan,
    data: &[u8],
) -> Result<u64, SqlSurfaceError> {
    let CopyPlan::From(mut cs) = plan else {
        panic!("expected COPY FROM STDIN plan");
    };
    cs.feed(data)?;
    let batch = cs.finish()?;
    core.commit_copy_in_txn_in_session(&ctx(tenant), session, txn, batch)
        .map(|o| o.rows_affected)
}

/// 拡張クエリの `COPY ... FROM STDIN`（Bind 済みの portal を実行する）。
fn exec_from<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    portal: &Portal,
    sql: &str,
    data: &[u8],
) -> Result<u64, SqlSurfaceError> {
    let plan = begin_extended(core, "alice", session, txn, portal, sql, Some(&portal.0))?;
    finish_from(core, "alice", session, txn, plan, data)
}

/// 拡張クエリの Parse・Bind・Execute を 1 回で行う `COPY ... FROM STDIN`。
fn ext_from<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
    data: &[u8],
) -> Result<u64, SqlSurfaceError> {
    let portal = bind_copy(core, session, txn, sql)?;
    exec_from(core, session, txn, &portal, sql, data)
}

fn ext_to<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<usize, SqlSurfaceError> {
    let portal = bind_copy(core, session, txn, sql)?;
    match begin_extended(core, "alice", session, txn, &portal, sql, Some(&portal.0))? {
        CopyPlan::To(_, result, _) => Ok(result.rows.len()),
        CopyPlan::From(_) => panic!("expected COPY TO plan"),
    }
}

/// 簡易クエリの `COPY ... FROM STDIN`。
fn simple_from<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
    data: &[u8],
) -> Result<u64, SqlSurfaceError> {
    let plan = core.begin_copy_in_txn(&ctx("alice"), session, txn, sql)?;
    finish_from(core, "alice", session, txn, plan, data)
}

fn simple_to<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<usize, SqlSurfaceError> {
    match core.begin_copy_in_txn(&ctx("alice"), session, txn, sql)? {
        CopyPlan::To(_, result, _) => Ok(result.rows.len()),
        CopyPlan::From(_) => panic!("expected COPY TO plan"),
    }
}

/// 結果の比較用の文字列（受理は件数、拒否は `wire_code` と文言）。
fn text<T: std::fmt::Display>(r: Result<T, SqlSurfaceError>) -> String {
    match r {
        Ok(n) => format!("ok:{n}"),
        Err(e) => format!("{}:{e}", e.wire_code()),
    }
}

// ---- E1: 簡易クエリとの一致 ----

struct Shape {
    name: &'static str,
    /// Tx の前に autocommit で積む DDL。
    setup: &'static [&'static str],
    /// Tx の中で積む DDL。
    ddl: &'static [&'static str],
    from_sql: &'static str,
    to_sql: &'static str,
    data: &'static [u8],
    /// `COPY FROM` の期待（`text` の形）。
    want_from: &'static str,
}

const SHAPES: &[Shape] = &[
    Shape {
        name: "create_index",
        setup: &[CREATE_T],
        ddl: &["CREATE INDEX t_body ON t (body)"],
        from_sql: "COPY t (id, body) FROM STDIN USING OPERATION_ID 'c3723-idx'",
        to_sql: "COPY t TO STDOUT",
        data: b"1\ta\n2\tb\n",
        want_from: "ok:2",
    },
    Shape {
        name: "add_column",
        setup: &[CREATE_T],
        ddl: &["ALTER TABLE t ADD COLUMN extra INTEGER"],
        from_sql: "COPY t (id, body, extra) FROM STDIN USING OPERATION_ID 'c3723-col'",
        to_sql: "COPY t TO STDOUT",
        data: b"1\ta\t5\n2\tb\t6\n",
        want_from: "ok:2",
    },
    Shape {
        name: "create_table",
        setup: &[],
        ddl: &[CREATE_T],
        from_sql: "COPY t (id, body) FROM STDIN USING OPERATION_ID 'c3723-new'",
        to_sql: "COPY t TO STDOUT",
        data: b"1\ta\n2\tb\n",
        want_from: "ok:2",
    },
    Shape {
        name: "unique_index_duplicate",
        setup: &[CREATE_T],
        ddl: &["CREATE UNIQUE INDEX t_body_u ON t (body)"],
        from_sql: "COPY t (id, body) FROM STDIN USING OPERATION_ID 'c3723-uq'",
        to_sql: "COPY t TO STDOUT",
        data: b"1\ta\n2\ta\n",
        want_from: "23505",
    },
];

/// 1 つの世界（簡易か拡張か・COMMIT か ROLLBACK か）の応答の列。
fn transcript(shape: &Shape, extended: bool, commit: bool) -> Vec<String> {
    let label = format!("sql3723-{}-{extended}-{commit}", shape.name);
    let (core, _guard) = new_core(&label);
    let mut session = session_for("alice");
    for s in shape.setup {
        auto(&core, "alice", &mut session, s);
    }
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    for d in shape.ddl {
        tx_ok(&core, &mut session, &mut txn, d);
    }
    let mut out = Vec::new();
    let from = if extended {
        ext_from(&core, &mut session, &mut txn, shape.from_sql, shape.data)
    } else {
        simple_from(&core, &mut session, &mut txn, shape.from_sql, shape.data)
    };
    out.push(format!("from={}", text(from)));
    out.push(format!("status={:?}", txn.status()));
    let to = if extended {
        ext_to(&core, &mut session, &mut txn, shape.to_sql)
    } else {
        simple_to(&core, &mut session, &mut txn, shape.to_sql)
    };
    out.push(format!("to={}", text(to)));
    out.push(format!("status={:?}", txn.status()));
    let end = if commit && txn.status() != TransactionStatus::Failed {
        "COMMIT"
    } else {
        "ROLLBACK"
    };
    tx_ok(&core, &mut session, &mut txn, end);

    out.push(format!(
        "rows={:?}",
        read_rows(&core, "alice", "SELECT id FROM t")
    ));
    out
}

/// DDL の 3 種（索引・列の追加・同じ Tx で作った表）と一意索引の重複で、拡張クエリの `COPY FROM`／`COPY TO` が
/// 簡易クエリと同じ結果・Tx の状態・確定後の行数になる（COMMIT・ROLLBACK の両方）。
#[test]
fn extended_copy_matches_the_simple_query_after_ddl() {
    for shape in SHAPES {
        for commit in [true, false] {
            let simple = transcript(shape, false, commit);
            let extended = transcript(shape, true, commit);
            assert_eq!(
                simple, extended,
                "{} commit={commit}: simple and extended must agree",
                shape.name
            );
            if shape.want_from == "ok:2" {
                assert_eq!(extended[0], "from=ok:2", "{}", shape.name);
                assert_eq!(extended[1], "status=InTransaction", "{}", shape.name);
                assert_eq!(extended[2], "to=ok:2", "{}", shape.name);
                let want = if commit {
                    "rows=Ok(2)"
                } else if shape.setup.is_empty() {
                    "rows=Err(\"42P01\")"
                } else {
                    "rows=Ok(0)"
                };
                assert_eq!(extended[4], want, "{} commit={commit}", shape.name);
            } else {
                assert!(
                    extended[0].starts_with("from=23505:"),
                    "{}: {}",
                    shape.name,
                    extended[0]
                );
                assert_eq!(extended[1], "status=Failed", "{}", shape.name);
                assert!(extended[2].starts_with("to=25P02:"), "{}", extended[2]);
            }
        }
    }
}

// ---- E2: 従来どおり拒否する形 ----

/// 拡張クエリの `COPY FROM` を流し、`0A000`・Tx が `Failed`・行が残らないことを確かめる。
fn assert_rejected(label: &str, setup: &[&str], ddl: &[&str], sql: &str) {
    let (core, _guard) = new_core(&format!("sql3723-rej-{label}"));
    let mut session = session_for("alice");
    auto(&core, "alice", &mut session, CREATE_T);
    for s in setup {
        auto(&core, "alice", &mut session, s);
    }
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    for d in ddl {
        tx_ok(&core, &mut session, &mut txn, d);
    }
    let r = ext_from(&core, &mut session, &mut txn, sql, b"1\ta\n");
    assert_eq!(
        r.expect_err(label).wire_code(),
        "0A000",
        "{label}: must be rejected"
    );
    assert_eq!(txn.status(), TransactionStatus::Failed, "{label}");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(
        read_rows(&core, "alice", "SELECT id FROM t"),
        Ok(0),
        "{label}: no row may remain"
    );
}

const COPY_T: &str = "COPY t (id, body) FROM STDIN USING OPERATION_ID 'c3723-rej'";

/// 関数の DDL を含む `guarded` の後の拡張 `COPY FROM`（永続の宛先）は受理する（Issue #4350。関数の解決・EXECUTE の拒否集合を
/// write txn から引く）。ROLLBACK で行は残らず、COMMIT で確定する。
#[test]
fn extended_copy_after_guarded_function_ddl_is_accepted() {
    for commit in [false, true] {
        let (core, _guard) = new_core(&format!("sql3723-fn-{commit}"));
        let mut session = session_for("alice");
        auto(&core, "alice", &mut session, CREATE_T);
        auto(
            &core,
            "alice",
            &mut session,
            "CREATE FUNCTION f3723() RETURNS INT LANGUAGE sql AS $$ SELECT 1 $$",
        );
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        for d in ["CREATE ROLE rx", "DROP FUNCTION f3723"] {
            tx_ok(&core, &mut session, &mut txn, d);
        }
        ext_from(&core, &mut session, &mut txn, COPY_T, b"1\ta\n").expect("accepted");
        assert_eq!(txn.status(), TransactionStatus::InTransaction);
        tx_ok(
            &core,
            &mut session,
            &mut txn,
            if commit { "COMMIT" } else { "ROLLBACK" },
        );
        assert_eq!(
            read_rows(&core, "alice", "SELECT id FROM t"),
            Ok(usize::from(commit)),
            "commit={commit}"
        );
    }
}

/// SCHEMA の CASCADE 削除・改名（`schema_reshaped`）の後は拒否のまま。空の SCHEMA を足しただけの Tx は Issue #3748 で受理に変わった
/// （`sql3748_*` が固定する）。
// intentional: docs/design/explicit-transaction.md
#[test]
fn extended_copy_after_schema_ddl_is_still_rejected() {
    assert_rejected(
        "schema",
        &["CREATE SCHEMA sx"],
        &["DROP SCHEMA sx CASCADE"],
        COPY_T,
    );
}

/// SCHEMA 配下の関係を作った Tx の拡張 `COPY FROM` は、Issue #4034 で簡易クエリと同じく受理に変わった（件数・Tx の状態・
/// 確定後の行数が一致する。詳細な行列は `sql4034_*` が固定する）。
#[test]
fn extended_copy_after_creating_a_relation_in_a_schema_matches_the_simple_query() {
    let mut seen = Vec::new();
    for extended in [false, true] {
        let (core, _guard) = new_core(&format!("sql3723-schema-relation-{extended}"));
        let mut session = session_for("alice");
        auto(&core, "alice", &mut session, CREATE_T);
        auto(&core, "alice", &mut session, "CREATE SCHEMA sx");
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        tx_ok(
            &core,
            &mut session,
            &mut txn,
            "CREATE TABLE sx.u (id BIGINT PRIMARY KEY, body TEXT)",
        );
        let sql = "COPY sx.u (id, body) FROM STDIN USING OPERATION_ID 'c3723-sx'";
        let r = if extended {
            ext_from(&core, &mut session, &mut txn, sql, b"1\ta\n")
        } else {
            simple_from(&core, &mut session, &mut txn, sql, b"1\ta\n")
        };
        assert_eq!(text(r), "ok:1", "extended={extended}");
        assert_eq!(txn.status(), TransactionStatus::InTransaction);
        tx_ok(&core, &mut session, &mut txn, "COMMIT");
        seen.push(read_rows(&core, "alice", "SELECT id FROM sx.u"));
    }
    assert_eq!(seen, [Ok(1), Ok(1)]);
}

/// 索引・表を DROP した Tx（`dropped`）の拡張クエリの `COPY FROM` は、Issue #4046 で簡易クエリと同じく受理に変わった
/// （件数・Tx の状態・確定後の行数が一致する。詳細な行列は `sql4046_txn_dropped_extended_copy` が固定する）。
#[test]
fn extended_copy_after_drop_matches_the_simple_query() {
    for (label, setup, ddl) in [
        (
            "dropped-index",
            "CREATE INDEX t_idx ON t (body)",
            "DROP INDEX t_idx",
        ),
        (
            "dropped-table",
            "CREATE TABLE u (id BIGINT PRIMARY KEY)",
            "DROP TABLE u",
        ),
    ] {
        let mut seen = Vec::new();
        for extended in [false, true] {
            let (core, _guard) = new_core(&format!("sql3723-drop-{label}-{extended}"));
            let mut session = session_for("alice");
            auto(&core, "alice", &mut session, CREATE_T);
            auto(&core, "alice", &mut session, setup);
            let mut txn = core.new_session_transaction();
            begin(&core, &mut session, &mut txn);
            tx_ok(&core, &mut session, &mut txn, ddl);
            let r = if extended {
                ext_from(&core, &mut session, &mut txn, COPY_T, b"1\ta\n")
            } else {
                simple_from(&core, &mut session, &mut txn, COPY_T, b"1\ta\n")
            };
            assert_eq!(text(r), "ok:1", "{label} extended={extended}");
            assert_eq!(txn.status(), TransactionStatus::InTransaction, "{label}");
            tx_ok(&core, &mut session, &mut txn, "COMMIT");
            seen.push(read_rows(&core, "alice", "SELECT id FROM t"));
        }
        assert_eq!(
            seen,
            vec![Ok(1), Ok(1)],
            "{label}: simple and extended agree"
        );
    }
}

/// 運用者権限つきの束縛ロールは ACL を引かない所有者相当なので、拡張クエリの `COPY` を DDL 済みの Tx で受理する
/// （Issue #3744。件数と読み戻しは簡易クエリと一致し、宛先は束縛ロールでも変わらない）。
#[test]
fn extended_copy_with_an_owner_equivalent_bound_role_after_ddl_is_accepted() {
    for extended in [false, true] {
        let (core, _guard) = new_core("sql3723-bound-role");
        let c = ctx("alice");
        let mut op = session_for("alice");
        core.execute_sql_in_session(&c, &mut op, "CREATE ROLE own")
            .expect("role");
        core.execute_sql_in_session(&c, &mut op, CREATE_T)
            .expect("table");
        let mut s = SessionState::default();
        s.bind_role_ids(1, 1);
        assert!(s.bind_resolution_tenant("alice"));
        s.allow_ddl();
        let mut txn = core.new_session_transaction();
        begin(&core, &mut s, &mut txn);
        tx_ok(
            &core,
            &mut s,
            &mut txn,
            "CREATE TABLE tb (n INTEGER, m INTEGER)",
        );
        let n = if extended {
            ext_from(&core, &mut s, &mut txn, COPY_T, b"1\ta\n")
        } else {
            simple_from(&core, &mut s, &mut txn, COPY_T, b"1\ta\n")
        };
        assert_eq!(n.expect("owner-equivalent COPY"), 1, "extended={extended}");
        tx_ok(&core, &mut s, &mut txn, "COMMIT");
        assert_eq!(read_rows(&core, "alice", "SELECT id FROM t"), Ok(1));
    }
}

/// ACL の照会が要る主体の拡張クエリの `COPY` も、DDL 済みの Tx で受理する（Issue #4343。付与のある宛先だけ）。
/// 所有者が DDL を積み、主体が同じ `SessionTransaction` で流す形はテスト上の形で、実接続では起きない。
/// 実接続で ACL の対象が DDL 済みの Tx に到達する形は `sql3818_acl_subject_ddl_reachability` が固定する。
#[test]
fn extended_copy_with_an_acl_subject_after_ddl_is_accepted() {
    let (core, _guard) = new_core("sql3723-acl-subject");
    let c = ctx("alice");
    let mut op = session_for("alice");
    for q in ["CREATE ROLE own", "CREATE ROLE sub"] {
        core.execute_sql_in_session(&c, &mut op, q).expect("role");
    }
    let mut owner = SessionState::default();
    owner.bind_role_ids(1, 1);
    assert!(owner.bind_resolution_tenant("alice"));
    owner.allow_ddl();
    for q in [CREATE_T, "GRANT INSERT ON t TO sub"] {
        core.execute_sql_in_session(&c, &mut owner, q)
            .expect("table and grant");
    }
    let mut subject = SessionState::default();
    subject.bind_role_ids(2, 2);
    assert!(subject.bind_resolution_tenant("alice"));
    let mut txn = core.new_session_transaction();
    begin(&core, &mut owner, &mut txn);
    tx_ok(&core, &mut owner, &mut txn, "CREATE TABLE tb (n INTEGER)");
    let n = ext_from(&core, &mut subject, &mut txn, COPY_T, b"1\ta\n").expect("ACL subject");
    assert_eq!(n, 1);
    tx_ok(&core, &mut owner, &mut txn, "COMMIT");
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM t"), Ok(1));
}

/// 準備済み文を持たない portal は、DDL 済みの Tx では拒否する（fail-closed）。
/// 意図的な拒否（Issue #3817）。wire-server では `Parsed` の portal は常に準備済み文を持ち、`Empty` は `COPY` にならないため
/// 到達せず、engine の公開 API へ `None` を直接渡す経路でだけ起きる。文言は表名・存在を含まない固定文言。
// intentional: docs/design/explicit-transaction.md
// 根拠の節: 「#3817 の実装記録」の (2)
#[test]
fn extended_copy_without_a_prepared_snapshot_after_ddl_is_rejected() {
    let (core, _guard) = new_core("sql3723-no-snapshot");
    let mut session = session_for("alice");
    auto(&core, "alice", &mut session, CREATE_T);
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE INDEX t_body ON t (body)",
    );
    let portal = bind_copy(&core, &session, &txn, COPY_T).expect("bind");
    let Err(err) = begin_extended(
        &core,
        "alice",
        &mut session,
        &mut txn,
        &portal,
        COPY_T,
        None,
    ) else {
        panic!("a portal without a prepared snapshot must be rejected");
    };
    assert_eq!(err.wire_code(), "0A000");
    assert_eq!(
        err.to_string(),
        "not supported inside an explicit transaction: the portal was bound before DDL in this transaction; bind it again"
    );
    assert_eq!(txn.status(), TransactionStatus::Failed);
}

// ---- E3: Bind の後に版が変わった portal ----

/// Bind の後に同じ Tx で DDL が入った portal・`ROLLBACK TO` が入った portal・DDL の前に Bind した portal は
/// `0A000`（Bind し直しを促す）で、宛先に行が残らない。
// intentional: docs/design/explicit-transaction.md
// 意図的な差の記録は同ファイルの「#3822 の実装記録」。
#[test]
fn extended_copy_portal_bound_at_another_version_is_rejected() {
    /// (ラベル, Bind 前の DDL, Bind 後の操作の種類, Bind 後の SQL, Bind を DDL の前に行うか)
    type StaleCase<'a> = (&'a str, &'a [&'a str], &'a str, &'a [&'a str], bool);
    let cases: [StaleCase; 3] = [
        // (ラベル, Bind 前の DDL, Bind 後の操作の種類, Bind 後の SQL, Bind を DDL の前に行うか)
        (
            "ddl-after-bind",
            &["CREATE INDEX t_a ON t (body)"],
            "ddl",
            &["CREATE INDEX t_b ON t (id, body)"],
            false,
        ),
        (
            "rollback-to",
            &["CREATE INDEX t_a ON t (body)"],
            "rollback_to",
            &[],
            false,
        ),
        (
            "bind-before-ddl",
            &[],
            "ddl",
            &["CREATE INDEX t_a ON t (body)"],
            true,
        ),
    ];
    for (label, pre, kind, post, bind_first) in cases {
        let (core, _guard) = new_core(&format!("sql3723-stale-{label}"));
        let mut session = session_for("alice");
        auto(&core, "alice", &mut session, CREATE_T);
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        if bind_first {
            // DDL の前に Bind する（DDL を積む前の Tx には刻印の版が無い）。
            let portal = bind_copy(&core, &session, &txn, COPY_T).expect("bind");
            for d in post {
                tx_ok(&core, &mut session, &mut txn, d);
            }
            let r = exec_from(&core, &mut session, &mut txn, &portal, COPY_T, b"1\ta\n");
            let e = r.expect_err(label);
            assert_eq!(e.wire_code(), "0A000", "{label}");
            assert!(e.to_string().contains("bind it again"), "{label}: {e}");
        } else {
            for d in pre {
                tx_ok(&core, &mut session, &mut txn, d);
            }
            if kind == "rollback_to" {
                tx_ok(&core, &mut session, &mut txn, "SAVEPOINT sp");
            }
            let portal = bind_copy(&core, &session, &txn, COPY_T).expect("bind");
            if kind == "rollback_to" {
                tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO sp");
            }
            for d in post {
                tx_ok(&core, &mut session, &mut txn, d);
            }
            let r = exec_from(&core, &mut session, &mut txn, &portal, COPY_T, b"1\ta\n");
            let e = r.expect_err(label);
            assert_eq!(e.wire_code(), "0A000", "{label}");
            assert!(e.to_string().contains("bind it again"), "{label}: {e}");
        }
        assert_eq!(txn.status(), TransactionStatus::Failed, "{label}");
        tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
        assert_eq!(read_rows(&core, "alice", "SELECT id FROM t"), Ok(0));
    }
}

/// Bind の後に `search_path` の先順位の SCHEMA へ同名の表を作っても、別の表へ書かず `0A000`。
// intentional: docs/design/explicit-transaction.md
// 意図的な差の記録は同ファイルの「#3822 の実装記録」。
// 根拠は fail-closed の安全弁（別の SCHEMA の同名の表へ書かない）。
#[test]
fn extended_copy_never_writes_to_a_same_named_table_created_after_bind() {
    let (core, _guard) = new_core("sql3723-shadow");
    let mut session = session_for("alice");
    auto(&core, "alice", &mut session, "CREATE SCHEMA q2");
    auto(&core, "alice", &mut session, CREATE_T);
    auto(
        &core,
        "alice",
        &mut session,
        "SET search_path TO q2, public",
    );
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE INDEX t_body ON t (body)",
    );
    let portal = bind_copy(&core, &session, &txn, COPY_T).expect("bind");
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE q2.t (id BIGINT PRIMARY KEY, body TEXT)",
    );
    let r = exec_from(&core, &mut session, &mut txn, &portal, COPY_T, b"1\ta\n");
    assert_eq!(r.expect_err("shadowed").wire_code(), "0A000");
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM public.t"), Ok(0));
    assert_eq!(
        read_rows(&core, "alice", "SELECT id FROM q2.t"),
        Err("42P01")
    );
}

// ---- E4: 陽性対照 ----

/// DDL の後で Bind し直した portal は受理する。続けて DDL を足した後に Bind し直した portal も受理する。
#[test]
fn extended_copy_bound_again_after_ddl_is_accepted() {
    let (core, _guard) = new_core("sql3723-rebind");
    let mut session = session_for("alice");
    auto(&core, "alice", &mut session, CREATE_T);
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE INDEX t_a ON t (body)",
    );
    let prepared = Arc::new(
        core.parse_sql_prepared_with_declared_in_txn(&session, &txn, COPY_T, &[])
            .expect("parse"),
    );
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE INDEX t_b ON t (id, body)",
    );
    // Parse の後に DDL があっても、Bind し直した portal は現在の版を刻む。
    let portal = rebind(&core, &session, &txn, &prepared).expect("rebind");
    let n = exec_from(
        &core,
        &mut session,
        &mut txn,
        &portal,
        COPY_T,
        b"1\ta\n2\tb\n",
    )
    .expect("COPY after rebind");
    assert_eq!(n, 2);
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM t"), Ok(2));
}

// ---- E5: 重ね見の区間での宛先の照合 ----

/// `search_path = q2, public` で q2 に同名の表が無いとき、同じ Tx で `public.t` を作った後の拡張クエリの
/// `COPY t` は `public.t` へ入る（簡易クエリと一致。重ね見の区間が無いと偽の `0A000`・`42P01` になる）。
#[test]
fn extended_copy_resolves_a_table_created_in_the_tx_through_the_path() {
    for extended in [false, true] {
        let (core, _guard) = new_core(&format!("sql3723-overlay-{extended}"));
        let mut session = session_for("alice");
        auto(&core, "alice", &mut session, "CREATE SCHEMA q2");
        auto(
            &core,
            "alice",
            &mut session,
            "SET search_path TO q2, public",
        );
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        tx_ok(
            &core,
            &mut session,
            &mut txn,
            "CREATE TABLE public.t (id BIGINT PRIMARY KEY, body TEXT)",
        );
        let r = if extended {
            ext_from(&core, &mut session, &mut txn, COPY_T, b"1\ta\n2\tb\n")
        } else {
            simple_from(&core, &mut session, &mut txn, COPY_T, b"1\ta\n2\tb\n")
        };
        assert_eq!(text(r), "ok:2", "extended={extended}");
        tx_ok(&core, &mut session, &mut txn, "COMMIT");
        assert_eq!(read_rows(&core, "alice", "SELECT id FROM public.t"), Ok(2));
    }
}

// ---- E6: テナント境界 ----

/// bob だけが SCHEMA `hidden`・表 `hidden.secret` を持つ世界と誰も持たない世界で、alice の DDL 済みの Tx の拡張クエリの
/// `COPY hidden.secret` の応答（`42P01`・文言・Tx の状態）が一致する（存在を漏らさない）。
#[test]
fn extended_copy_naming_another_tenants_table_looks_missing() {
    let sql = "COPY hidden.secret (x, id) FROM STDIN USING OPERATION_ID 'c3723-x'";
    let mut transcripts = Vec::new();
    for bob_has_it in [true, false] {
        let (core, _guard) = new_core(&format!("sql3723-tenant-{bob_has_it}"));
        if bob_has_it {
            let mut bob = session_for("bob");
            auto(&core, "bob", &mut bob, "CREATE SCHEMA hidden");
            auto(
                &core,
                "bob",
                &mut bob,
                "CREATE TABLE hidden.secret (x INTEGER, id BIGINT)",
            );
        }
        let mut session = session_for("alice");
        let mut txn = core.new_session_transaction();
        begin(&core, &mut session, &mut txn);
        tx_ok(&core, &mut session, &mut txn, CREATE_T);
        let r = ext_from(&core, &mut session, &mut txn, sql, b"1\t2\n");
        transcripts.push((text(r), format!("{:?}", txn.status())));
    }
    assert_eq!(
        transcripts[0], transcripts[1],
        "response must not depend on bob"
    );
    assert!(
        transcripts[0].0.starts_with("3F000:"),
        "{:?}",
        transcripts[0]
    );
}

/// 行の中身（`ORDER BY` 済みの SELECT）。`Err` は `wire_code`。
fn read_cells(core: &EngineCore, tenant: &str, sql: &str) -> Result<String, &'static str> {
    match core.execute_sql_in_session(&ctx(tenant), &mut SessionState::default(), sql) {
        Ok(SqlOutcome::Query(result)) => Ok(format!("{:?}", result.rows)),
        Ok(other) => panic!("expected Query, got {other:?}"),
        Err(e) => Err(e.wire_code()),
    }
}

/// bob（SCHEMA `bsch` の `secret_b`）・carol（SCHEMA `csch` の `secret_c`）が 1 行ずつ持つ世界を作る。
fn seed_other_schemas(core: &EngineCore) {
    for (tenant, schema, table) in [("bob", "bsch", "secret_b"), ("carol", "csch", "secret_c")] {
        let mut s = session_for(tenant);
        auto(core, tenant, &mut s, &format!("CREATE SCHEMA {schema}"));
        auto(
            core,
            tenant,
            &mut s,
            &format!("CREATE TABLE {schema}.{table} (x INTEGER, id BIGINT)"),
        );
        auto(
            core,
            tenant,
            &mut s,
            &format!("INSERT INTO {schema}.{table} VALUES (7, 7)"),
        );
    }
}

/// bob・carol の SCHEMA 配下の表の行が 1 行（`[7, 7]`）のまま変わらない。
fn assert_other_schemas_untouched(core: &EngineCore, ctxt: &str) {
    for (tenant, qualified) in [("bob", "bsch.secret_b"), ("carol", "csch.secret_c")] {
        let sql = format!("SELECT x, id FROM {qualified}");
        assert_eq!(read_rows(core, tenant, &sql), Ok(1), "{ctxt}: {qualified}");
        // alice からは SCHEMA ごと存在しない。
        assert_eq!(
            read_rows(core, "alice", &sql),
            Err("3F000"),
            "{ctxt}: {qualified}"
        );
    }
}

/// 3 テナントの越境（SCHEMA 修飾）。bob・carol の SCHEMA 配下の表を `schema.table` で指す alice の DDL 済みの Tx の
/// 拡張クエリの `COPY` は `3F000` で、誰も持たない世界・DDL を先に確定させた autocommit の世界の応答と一致し、
/// bob・carol の表の行は変わらない。
#[test]
fn extended_copy_naming_other_tenants_schema_qualified_is_3f000() {
    for qualified in ["bsch.secret_b", "csch.secret_c"] {
        let sql = format!("COPY {qualified} (x, id) FROM STDIN USING OPERATION_ID 'c3723-q'");
        let mut transcripts = Vec::new();
        for world in 0..3 {
            let (core, _guard) = new_core(&format!("sql3723-qual-{world}"));
            if world != 1 {
                seed_other_schemas(&core);
            }
            let mut session = session_for("alice");
            if world == 2 {
                auto(&core, "alice", &mut session, CREATE_T);
                let r = core.begin_copy(&ctx("alice"), &session, &sql).map(|_| 0u64);
                transcripts.push((text(r), String::new()));
            } else {
                let mut txn = core.new_session_transaction();
                begin(&core, &mut session, &mut txn);
                tx_ok(&core, &mut session, &mut txn, CREATE_T);
                let r = ext_from(&core, &mut session, &mut txn, &sql, b"1\t2\n");
                transcripts.push((text(r), format!("{:?}", txn.status())));
            }
            if world != 1 {
                assert_other_schemas_untouched(&core, &format!("{qualified} world {world}"));
            }
        }
        assert!(
            transcripts[0].0.starts_with("3F000:"),
            "{qualified}: {:?}",
            transcripts[0]
        );
        assert_eq!(
            transcripts[0], transcripts[1],
            "{qualified}: bob/carol leak"
        );
        assert_eq!(
            transcripts[0].0, transcripts[2].0,
            "{qualified}: autocommit"
        );
    }
}

/// 3 テナントの越境（search_path）。alice が `search_path` を他テナントの SCHEMA 名にして、修飾なしの表名を指す
/// DDL 済みの Tx の拡張クエリの `COPY` は `42P01`。誰も持たない世界・autocommit の世界と応答が一致し、
/// bob・carol の SCHEMA 配下の表の行は変わらない。
#[test]
fn extended_copy_through_another_tenants_search_path_is_42p01() {
    for (schema, table) in [("bsch", "secret_b"), ("csch", "secret_c")] {
        let sql = format!("COPY {table} (x, id) FROM STDIN USING OPERATION_ID 'c3723-sp'");
        let mut transcripts = Vec::new();
        for world in 0..3 {
            let (core, _guard) = new_core(&format!("sql3723-sp-{world}"));
            if world != 1 {
                seed_other_schemas(&core);
            }
            let mut session = session_for("alice");
            let set = core.execute_sql_in_session(
                &ctx("alice"),
                &mut session,
                &format!("SET search_path TO {schema}"),
            );
            let set_code = set.map(|_| ()).map_err(|e| e.wire_code());
            if world == 2 {
                auto(
                    &core,
                    "alice",
                    &mut session,
                    "CREATE TABLE public.t (id BIGINT PRIMARY KEY, body TEXT)",
                );
                let r = core.begin_copy(&ctx("alice"), &session, &sql).map(|_| 0u64);
                transcripts.push((format!("{set_code:?}"), text(r), String::new()));
            } else {
                let mut txn = core.new_session_transaction();
                begin(&core, &mut session, &mut txn);
                tx_ok(
                    &core,
                    &mut session,
                    &mut txn,
                    "CREATE TABLE public.t (id BIGINT PRIMARY KEY, body TEXT)",
                );
                let r = ext_from(&core, &mut session, &mut txn, &sql, b"1\t2\n");
                transcripts.push((
                    format!("{set_code:?}"),
                    text(r),
                    format!("{:?}", txn.status()),
                ));
            }
            if world != 1 {
                assert_other_schemas_untouched(&core, &format!("{schema} world {world}"));
            }
        }
        assert!(
            transcripts[0].1.starts_with("42P01:"),
            "{schema}: {:?}",
            transcripts[0]
        );
        assert_eq!(transcripts[0], transcripts[1], "{schema}: bob/carol leak");
        assert_eq!(transcripts[0].1, transcripts[2].1, "{schema}: autocommit");
    }
}

/// 共有 public 表（bob の `pub_b`・carol の `pub_c`）への alice の DDL 済みの Tx の拡張クエリの `COPY` は受理される
/// （表は全テナント共有・行だけがテナント単位）。alice の行は alice にだけ見え、bob・carol から見た各表の件数・内容は
/// COPY の前後で変わらない。
#[test]
fn extended_copy_into_a_shared_public_table_keeps_rows_per_tenant() {
    let (core, _guard) = new_core("sql3723-shared");
    for (tenant, table, v) in [("bob", "pub_b", 100), ("carol", "pub_c", 200)] {
        let mut s = session_for(tenant);
        auto(
            &core,
            tenant,
            &mut s,
            &format!("CREATE TABLE {table} (id BIGINT PRIMARY KEY, body TEXT)"),
        );
        auto(
            &core,
            tenant,
            &mut s,
            &format!("INSERT INTO {table} VALUES ({v}, 'mine')"),
        );
    }
    let snapshot = |core: &EngineCore| {
        let mut out = Vec::new();
        for tenant in ["bob", "carol"] {
            for table in ["pub_b", "pub_c"] {
                out.push(read_cells(
                    core,
                    tenant,
                    &format!("SELECT id, body FROM {table} ORDER BY id"),
                ));
            }
        }
        out
    };
    let before = snapshot(&core);
    assert_eq!(before[0].as_ref().map(|c| c.contains("100")), Ok(true));
    assert_eq!(
        before[1],
        read_cells(&core, "bob", "SELECT id, body FROM pub_c ORDER BY id")
    );
    assert_eq!(read_rows(&core, "bob", "SELECT id FROM pub_b"), Ok(1));
    assert_eq!(read_rows(&core, "bob", "SELECT id FROM pub_c"), Ok(0));
    assert_eq!(read_rows(&core, "carol", "SELECT id FROM pub_b"), Ok(0));
    assert_eq!(read_rows(&core, "carol", "SELECT id FROM pub_c"), Ok(1));

    let mut session = session_for("alice");
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_T);
    for (table, ids) in [("pub_b", (1, 2)), ("pub_c", (3, 4))] {
        let sql =
            format!("COPY {table} (id, body) FROM STDIN USING OPERATION_ID 'c3723-sh-{table}'");
        let data = format!("{}\ta\n{}\tb\n", ids.0, ids.1);
        let n = ext_from(&core, &mut session, &mut txn, &sql, data.as_bytes()).expect("COPY");
        assert_eq!(n, 2, "{table}");
    }
    tx_ok(&core, &mut session, &mut txn, "COMMIT");

    // alice の行は alice にだけ見える。bob・carol の見え方は不変。
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM pub_b"), Ok(2));
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM pub_c"), Ok(2));
    assert_eq!(snapshot(&core), before);
    assert_eq!(read_rows(&core, "bob", "SELECT id FROM pub_b"), Ok(1));
    assert_eq!(read_rows(&core, "bob", "SELECT id FROM pub_c"), Ok(0));
    assert_eq!(read_rows(&core, "carol", "SELECT id FROM pub_b"), Ok(0));
    assert_eq!(read_rows(&core, "carol", "SELECT id FROM pub_c"), Ok(1));
}

/// alice が Tx で作った表への拡張クエリの `COPY` は alice の行だけを書き、bob・carol からは行が見えない。
#[test]
fn extended_copy_into_a_table_created_in_the_tx_stays_within_the_tenant() {
    let (core, _guard) = new_core("sql3723-own-rows");
    let mut session = session_for("alice");
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_T);
    let n = ext_from(&core, &mut session, &mut txn, COPY_T, b"1\ta\n2\tb\n").expect("COPY");
    assert_eq!(n, 2);
    assert_eq!(read_rows(&core, "bob", "SELECT id FROM t"), Err("42P01"));
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM t"), Ok(2));
    assert_eq!(read_rows(&core, "bob", "SELECT id FROM t"), Ok(0));
    assert_eq!(read_rows(&core, "carol", "SELECT id FROM t"), Ok(0));
}

/// DDL の後に Bind した `COPY` の portal は、文の失敗で Tx が `Failed` になった後の Execute でも、
/// 簡易クエリと同じ `25P02`（固定文言）を返す。版の食い違いの `0A000`（bind it again）へ化けない
/// （`arm_copy_target` が Tx の失敗を版の判定より先に見る。fail-closed のまま）。
#[test]
fn extended_copy_portal_in_a_failed_tx_returns_25p02_not_stale_portal() {
    let (core, _guard) = new_core("sql3723-failed-portal");
    let mut session = session_for("alice");
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(&core, &mut session, &mut txn, CREATE_T);
    let portal = bind_copy(&core, &session, &txn, COPY_T).expect("bind after DDL");
    let failed = core
        .execute_sql_in_txn(&ctx("alice"), &mut session, &mut txn, "SELECT id FROM nope")
        .expect_err("statement must fail");
    assert_eq!(failed.wire_code(), "42P01");
    assert_eq!(txn.status(), TransactionStatus::Failed);

    let Err(simple) = core.begin_copy_in_txn(&ctx("alice"), &session, &mut txn, COPY_T) else {
        panic!("simple COPY in a failed tx must be rejected");
    };
    let extended = exec_from(&core, &mut session, &mut txn, &portal, COPY_T, b"1\ta\n")
        .expect_err("extended COPY in a failed tx");
    assert_eq!(simple.wire_code(), "25P02");
    assert_eq!(extended.wire_code(), "25P02");
    assert_eq!(extended.to_string(), simple.to_string());
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(read_rows(&core, "alice", "SELECT id FROM t"), Err("42P01"));
}

/// `search_path = q2, public` で同じ Tx に `public.t` を作って `COPY t` を Bind し、文の失敗で Tx を `Failed` にした後の
/// Execute は、宛先の照合より先に簡易クエリと同じ `25P02`（固定文言）を返す（`0A000`・`42P01` へ化けない）。受理せず、
/// 行は残らず、Tx は `Failed` のまま。
#[test]
fn extended_copy_portal_in_a_failed_tx_with_a_search_path_returns_25p02() {
    let (core, _guard) = new_core("sql3723-failed-path");
    let mut session = session_for("alice");
    auto(&core, "alice", &mut session, "CREATE SCHEMA q2");
    auto(
        &core,
        "alice",
        &mut session,
        "SET search_path TO q2, public",
    );
    let mut txn = core.new_session_transaction();
    begin(&core, &mut session, &mut txn);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE public.t (id BIGINT PRIMARY KEY, body TEXT)",
    );
    let portal = bind_copy(&core, &session, &txn, COPY_T).expect("bind after DDL");
    let failed = core
        .execute_sql_in_txn(&ctx("alice"), &mut session, &mut txn, "SELECT id FROM nope")
        .expect_err("statement must fail");
    assert_eq!(failed.wire_code(), "42P01");
    assert_eq!(txn.status(), TransactionStatus::Failed);

    let Err(simple) = core.begin_copy_in_txn(&ctx("alice"), &session, &mut txn, COPY_T) else {
        panic!("simple COPY in a failed tx must be rejected");
    };
    let extended = exec_from(&core, &mut session, &mut txn, &portal, COPY_T, b"1\ta\n")
        .expect_err("extended COPY in a failed tx");
    assert_eq!(simple.wire_code(), "25P02");
    assert_eq!(extended.wire_code(), "25P02");
    assert_eq!(extended.to_string(), simple.to_string());
    assert!(
        extended.to_string().contains(
            "current transaction is aborted, commands ignored until end of transaction block"
        ),
        "{extended}"
    );
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(
        read_rows(&core, "alice", "SELECT id FROM public.t"),
        Err("42P01")
    );
}
