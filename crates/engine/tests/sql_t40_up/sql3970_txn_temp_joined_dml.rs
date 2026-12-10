//! DDL を積んだ明示 Tx の、一時表だけの `UPDATE ... FROM`・`DELETE ... USING` の結合テスト
//! （Issue #3970。SQL-53・SQL-80 のポインタ。設計記録: `docs/design/explicit-transaction.md` の #3970 の実装記録）。
//!
//! 一時表だけの形は一時コアが一時 DB の上で束縛・走査・書き込みをするため、永続カタログの DDL の影響を受けない。
//! オラクルは「同じ DDL を自動コミットで先に確定させた世界の、DDL なしの Tx」で、結果・件数・タグ・SQLSTATE・
//! 事後の状態の一致と絶対値を固定する。永続表との混在・`USING OPERATION_ID`・`removed`・SCHEMA・guarded は拒否のまま。

use std::sync::Arc;

use engine::core::{EngineCore, PreparedSql};
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

const GENERIC: &str = "not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet";
const SCHEMA_MSG: &str =
    "not supported inside an explicit transaction: this statement is not supported after SCHEMA DDL inside a transaction block yet";
const GUARDED_MSG: &str =
    "not supported inside an explicit transaction: this statement is not supported after privilege, policy, role or trigger DDL inside a transaction block yet";
const TEMP_STALE_MSG: &str =
    "not supported inside an explicit transaction: statements using temporary tables are not supported after DDL inside a transaction block yet";

const UPD: &str = "UPDATE tmp1 SET body = tmp2.body FROM tmp2 WHERE tmp1.id = tmp2.id";
const UPD_RET: &str = "UPDATE tmp1 SET body = tmp2.body FROM tmp2 WHERE tmp1.id = tmp2.id RETURNING tmp1.id, tmp1.body";
const UPD_SELF: &str =
    "UPDATE tmp1 SET body = o.body || '!' FROM tmp1 AS o WHERE tmp1.id = o.id AND o.id = 1";
const UPD_ZERO: &str =
    "UPDATE tmp1 SET body = tmp2.body FROM tmp2 WHERE tmp1.id = tmp2.id AND tmp2.id = 99";
const DEL: &str = "DELETE FROM tmp1 USING tmp2 WHERE tmp1.id = tmp2.id";
const DEL_RET: &str =
    "DELETE FROM tmp1 USING tmp2 WHERE tmp1.id = tmp2.id RETURNING tmp1.id, tmp1.body";
const READ1: &str = "SELECT id, body FROM tmp1 ORDER BY id";
const ORIGINAL: &str = "[(1,a),(2,b),(3,c)]";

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

fn ddl_session() -> SessionState {
    let mut session = SessionState::default();
    session.allow_ddl();
    session
}

fn show(r: Result<SqlOutcome, SqlSurfaceError>) -> String {
    match r {
        Ok(o) => format!("{o:?}"),
        Err(e) => format!("ERR {}: {e}", e.wire_code()),
    }
}

fn run<'a>(
    core: &'a EngineCore,
    tenant: &str,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    let mut last = None;
    for part in sql.split(" ;; ") {
        let r = core.execute_sql_in_txn(&ctx(tenant), s, txn, part);
        let failed = r.is_err();
        last = Some(r);
        if failed {
            break;
        }
    }
    last.expect("non-empty sql")
}

fn run_ok<'a>(
    core: &'a EngineCore,
    tenant: &str,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> SqlOutcome {
    run(core, tenant, s, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

fn auto(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) -> String {
    show(core.execute_sql_in_session(&ctx(tenant), s, sql))
}

fn auto_ok(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) {
    core.execute_sql_in_session(&ctx(tenant), s, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn affected(o: SqlOutcome) -> u64 {
    match o {
        SqlOutcome::Update(u) => u.rows_affected,
        SqlOutcome::Delete(d) => d.rows_affected,
        SqlOutcome::Returning(r) => r.rows_affected,
        other => panic!("expected a DML outcome, got {other:?}"),
    }
}

/// 永続表 `t`・`u`・SEQUENCE `q` と、セッションの一時表 `tmp1`・`tmp2` の下ごしらえ。
fn seed(core: &EngineCore, tenant: &str, s: &mut SessionState) {
    for sql in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT)",
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
        "CREATE SEQUENCE q",
        "INSERT INTO t (id, body) VALUES (1, 'pa') USING OPERATION_ID 'seed-t1'",
    ] {
        auto_ok(core, tenant, s, sql);
    }
    seed_temp(core, tenant, s);
}

fn seed_temp(core: &EngineCore, tenant: &str, s: &mut SessionState) {
    for sql in [
        "CREATE TEMP TABLE tmp1 (id BIGINT PRIMARY KEY, body TEXT)",
        "CREATE TEMP TABLE tmp2 (id BIGINT PRIMARY KEY, body TEXT)",
        "INSERT INTO tmp1 (id, body) VALUES (1, 'a'), (2, 'b'), (3, 'c')",
        "INSERT INTO tmp2 (id, body) VALUES (1, 'x'), (2, 'y')",
    ] {
        auto_ok(core, tenant, s, sql);
    }
}

fn parse<'a>(
    core: &'a EngineCore,
    s: &SessionState,
    txn: &SessionTransaction<'a>,
    sql: &str,
) -> Result<Arc<PreparedSql>, SqlSurfaceError> {
    core.parse_sql_prepared_with_declared_in_txn(s, txn, sql, &[])
        .map(Arc::new)
}

/// Describe(S) → Bind → Describe(P) → Execute の順に流す。
fn ext_exec<'a>(
    core: &'a EngineCore,
    tenant: &str,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    prepared: &Arc<PreparedSql>,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.describe_prepared_in_txn(s, txn, prepared)?;
    let r = core.refresh_prepared_in_txn(s, txn, prepared)?;
    let parsed = core.bind_refreshed_in_txn(s, txn, &r, &[])?;
    core.describe_parsed_in_txn(s, txn, &parsed)?;
    core.execute_prepared_in_txn(&ctx(tenant), s, txn, &r, &parsed)
}

/// `SELECT id, body` の Debug 表示から `[(id,body),...]` を取り出す（行の絶対値の固定用）。
fn rows_of(dbg: &str) -> String {
    let mut out = Vec::new();
    let mut rest = dbg;
    while let Some(i) = rest.find("SignedInteger(") {
        rest = &rest[i + 14..];
        let id: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        let body = rest
            .find("Text(\"")
            .map(|j| {
                rest[j + 6..]
                    .chars()
                    .take_while(|c| *c != '"')
                    .collect::<String>()
            })
            .unwrap_or_default();
        out.push(format!("({id},{body})"));
    }
    format!("[{}]", out.join(","))
}

fn rows_in<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
) -> String {
    rows_of(&show(run(core, "alice", s, txn, READ1)))
}

/// 1 つの世界で `stmt` を流した観測（文の結果・Tx 内の一時表・COMMIT・COMMIT 後の一時表）。`committed` が真ならオラクル。
/// `extended` が `Some(parse_before_ddl)` なら拡張クエリで流す。
fn observe(
    label: &str,
    ddl: &str,
    stmt: &str,
    committed: bool,
    extended: Option<bool>,
) -> Vec<String> {
    let (core, _g) = new_core(&format!("sql3970-{label}-{committed}-{extended:?}"));
    let mut s = ddl_session();
    assert!(s.bind_resolution_tenant("alice"));
    seed(&core, "alice", &mut s);
    if committed {
        auto_ok(&core, "alice", &mut s, ddl);
    }
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    let before = extended
        .filter(|b| *b)
        .and_then(|_| parse(&core, &s, &txn, stmt).ok());
    if !committed {
        run_ok(&core, "alice", &mut s, &mut txn, ddl);
    }
    let r = if extended.is_some() {
        let p = match before {
            Some(p) => Ok(p),
            None => parse(&core, &s, &txn, stmt),
        };
        p.and_then(|p| ext_exec(&core, "alice", &mut s, &mut txn, &p))
    } else {
        run(&core, "alice", &mut s, &mut txn, stmt)
    };
    let mut out = vec![show(r)];
    out.push(rows_in(&core, &mut s, &mut txn));
    out.push(show(run(&core, "alice", &mut s, &mut txn, "COMMIT")));
    out.push(rows_of(&auto(&core, "alice", &mut s, READ1)));
    out
}

const DDLS: &[(&str, &str)] = &[
    ("alter-add", "ALTER TABLE t ADD COLUMN extra TEXT"),
    ("create-table", "CREATE TABLE n (id BIGINT PRIMARY KEY)"),
    ("create-index", "CREATE INDEX t_body ON t (body)"),
    ("drop-table", "DROP TABLE u"),
    ("create-view", "CREATE VIEW v AS SELECT id FROM t"),
    ("create-seq", "CREATE SEQUENCE q2"),
    ("create-type", "CREATE TYPE mood AS ENUM ('a', 'b')"),
];

// 簡易クエリ・拡張クエリ（DDL の前・後に Parse）とも、オラクルと結果・件数・タグ・事後の状態が一致する。
// 絶対値: 件数は期待どおり（UPDATE ... FROM 2 件・自己結合 1 件・0 件・DELETE ... USING 2 件）。
#[test]
fn temp_only_joined_dml_after_ddl_matches_the_committed_ddl_oracle() {
    let stmts: &[(&str, &str, u64)] = &[
        ("upd", UPD, 2),
        ("upd-ret", UPD_RET, 2),
        ("upd-self", UPD_SELF, 1),
        ("upd-zero", UPD_ZERO, 0),
        ("del", DEL, 2),
        ("del-ret", DEL_RET, 2),
    ];
    for (dl, ddl) in DDLS {
        for (sl, stmt, n) in stmts {
            let label = format!("{dl}-{sl}");
            let oracle = observe(&label, ddl, stmt, true, None);
            assert!(!oracle[0].starts_with("ERR"), "{label}: {}", oracle[0]);
            assert_eq!(
                observe(&label, ddl, stmt, false, None),
                oracle,
                "{label} (simple)"
            );
            for before in [false, true] {
                assert_eq!(
                    observe(&label, ddl, stmt, false, Some(before)),
                    oracle,
                    "{label} (extended before={before})"
                );
            }
            let (core, _g) = new_core(&format!("sql3970-abs-{label}"));
            let mut s = ddl_session();
            seed(&core, "alice", &mut s);
            let mut txn = core.new_session_transaction();
            run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            run_ok(&core, "alice", &mut s, &mut txn, ddl);
            assert_eq!(
                affected(run_ok(&core, "alice", &mut s, &mut txn, stmt)),
                *n,
                "{label}"
            );
            run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        }
    }
}

// 絶対値: 更新・削除後の一時表の行（Tx の中と COMMIT 後）。
#[test]
fn temp_only_joined_dml_after_ddl_changes_the_expected_rows() {
    for (stmt, want) in [(UPD, "[(1,x),(2,y),(3,c)]"), (DEL, "[(3,c)]")] {
        let (core, _g) = new_core("sql3970-rows");
        let mut s = ddl_session();
        seed(&core, "alice", &mut s);
        let mut txn = core.new_session_transaction();
        run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        run_ok(
            &core,
            "alice",
            &mut s,
            &mut txn,
            "ALTER TABLE t ADD COLUMN extra TEXT",
        );
        run_ok(&core, "alice", &mut s, &mut txn, stmt);
        assert_eq!(rows_in(&core, &mut s, &mut txn), want);
        run_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
        assert_eq!(rows_of(&auto(&core, "alice", &mut s, READ1)), want);
    }
}

// 同名の永続表を Tx 内で作っても、一時表の文は一時表の列だけで束縛される（オラクルと同じ結果）。
#[test]
fn same_named_persistent_table_is_never_used_for_binding() {
    let mut results = Vec::new();
    for committed in [true, false] {
        let (core, _g) = new_core(&format!("sql3970-same-{committed}"));
        let mut s = ddl_session();
        seed(&core, "alice", &mut s);
        // 永続側の `tmp2` は `body` を持たない。一時表側 `tmp2.body` で束縛できなければ失敗する。
        let ddl = "CREATE TABLE tmp2 (id BIGINT PRIMARY KEY, other TEXT)";
        if committed {
            auto_ok(&core, "alice", &mut s, ddl);
        }
        let mut txn = core.new_session_transaction();
        run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        if !committed {
            run_ok(&core, "alice", &mut s, &mut txn, ddl);
        }
        let r = show(run(&core, "alice", &mut s, &mut txn, UPD));
        let rows = rows_in(&core, &mut s, &mut txn);
        results.push((r, rows));
    }
    assert_eq!(results[0], results[1]);
}

// 変えない拒否: 一時表と永続表・ビューの混在、`USING OPERATION_ID` つきは autocommit と同じ `0A000`。
// intentional: docs/design/update-from-delete-using.md
#[test]
fn mixed_and_operation_id_forms_stay_rejected_like_autocommit() {
    for stmt in [
        "UPDATE tmp1 SET body = t.body FROM t WHERE tmp1.id = t.id",
        "UPDATE t SET body = tmp1.body FROM tmp1 WHERE t.id = tmp1.id",
        "UPDATE tmp1 SET body = v.body FROM v WHERE tmp1.id = v.id",
        "DELETE FROM tmp1 USING t WHERE tmp1.id = t.id",
        "DELETE FROM t USING tmp1 WHERE t.id = tmp1.id",
        "DELETE FROM tmp1 USING v WHERE tmp1.id = v.id",
        "UPDATE tmp1 SET body = tmp2.body FROM tmp2 WHERE tmp1.id = tmp2.id USING OPERATION_ID 'op-1'",
        "DELETE FROM tmp1 USING tmp2 WHERE tmp1.id = tmp2.id USING OPERATION_ID 'op-2'",
    ] {
        let (core, _g) = new_core("sql3970-mixed");
        let mut s = ddl_session();
        seed(&core, "alice", &mut s);
        auto_ok(&core, "alice", &mut s, "CREATE VIEW v AS SELECT id, body FROM t");
        let auto_r = auto(&core, "alice", &mut s, stmt);
        assert!(auto_r.starts_with("ERR 0A000"), "{stmt}: {auto_r}");
        let mut txn = core.new_session_transaction();
        run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        run_ok(&core, "alice", &mut s, &mut txn, "ALTER TABLE u ADD COLUMN extra TEXT");
        let e = run(&core, "alice", &mut s, &mut txn, stmt).expect_err(stmt);
        assert_eq!(e.wire_code(), "0A000", "{stmt}: {e}");
        assert_eq!(txn.status(), TransactionStatus::Failed, "{stmt}");
        let _ = run(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        assert_eq!(rows_of(&auto(&core, "alice", &mut s, READ1)), ORIGINAL, "{stmt}");
    }
}

// 閉じたままの Tx: removed・schema_changed・guarded の後は、一時表だけの形も固定文言の `0A000`。
// tracked: #3784, #3533
// intentional: docs/design/explicit-transaction.md
#[test]
fn closed_transactions_keep_rejecting_temp_only_forms() {
    for (label, ddl, msg) in [
        (
            "removed",
            "ALTER TABLE t RENAME TO t_rn ;; ALTER TABLE t_rn RENAME TO t",
            GENERIC,
        ),
        (
            "schema",
            "CREATE SCHEMA s1 CREATE TABLE s1t (k INTEGER)",
            SCHEMA_MSG,
        ),
        ("guarded", "CREATE ROLE rx", GUARDED_MSG),
    ] {
        for stmt in [UPD, DEL] {
            for extended in [false, true] {
                let (core, _g) = new_core(&format!("sql3970-closed-{label}"));
                let mut s = ddl_session();
                assert!(s.bind_resolution_tenant("alice"));
                seed(&core, "alice", &mut s);
                let mut txn = core.new_session_transaction();
                run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
                run_ok(&core, "alice", &mut s, &mut txn, ddl);
                let r = if extended {
                    parse(&core, &s, &txn, stmt)
                        .and_then(|p| ext_exec(&core, "alice", &mut s, &mut txn, &p))
                } else {
                    run(&core, "alice", &mut s, &mut txn, stmt)
                };
                let e = r.expect_err(label);
                assert_eq!(e.wire_code(), "0A000", "{label}: {e}");
                if !extended {
                    assert_eq!(e.to_string(), msg, "{label}");
                }
                let _ = run(&core, "alice", &mut s, &mut txn, "ROLLBACK");
                assert_eq!(
                    rows_of(&auto(&core, "alice", &mut s, READ1)),
                    ORIGINAL,
                    "{label}"
                );
            }
        }
    }
}

// 到達不能の確認: 明示 Tx の中の一時表の DDL は `0A000` で Tx を `Failed` にするため、Tx の間は一時カタログが変わらない。
// intentional: docs/design/temp-table.md
#[test]
fn temp_ddl_inside_a_transaction_is_rejected_so_the_temp_catalog_is_stable() {
    for ddl in [
        "CREATE TEMP TABLE tmp9 (id BIGINT PRIMARY KEY)",
        "CREATE INDEX tmp1_body ON tmp1 (body)",
        "DROP TABLE tmp2",
    ] {
        let (core, _g) = new_core("sql3970-tempddl");
        let mut s = ddl_session();
        seed(&core, "alice", &mut s);
        let mut txn = core.new_session_transaction();
        run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        let e = run(&core, "alice", &mut s, &mut txn, ddl).expect_err(ddl);
        assert_eq!(e.wire_code(), "0A000", "{ddl}: {e}");
        assert_eq!(txn.status(), TransactionStatus::Failed, "{ddl}");
        let _ = run(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        let o = core
            .execute_sql_in_session(&ctx("alice"), &mut s, UPD)
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(affected(o), 2, "{ddl}");
    }
}

fn has_extra(core: &EngineCore, s: &mut SessionState) -> bool {
    !auto(core, "alice", s, "SELECT extra FROM t").starts_with("ERR")
}

// Tx の終端・巻き戻し: COMMIT・ROLLBACK・SAVEPOINT への ROLLBACK TO の後で、一時表の行と永続側の DDL の効果の両方を固定する。
#[test]
fn commit_rollback_and_savepoints_keep_temp_rows_and_ddl_consistent() {
    const ADD: &str = "ALTER TABLE t ADD COLUMN extra TEXT";
    // ROLLBACK: 一時表の書き込みも DDL も戻る。
    let (core, _g) = new_core("sql3970-rb");
    let mut s = ddl_session();
    seed(&core, "alice", &mut s);
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    run_ok(&core, "alice", &mut s, &mut txn, ADD);
    assert_eq!(affected(run_ok(&core, "alice", &mut s, &mut txn, UPD)), 2);
    assert_eq!(rows_in(&core, &mut s, &mut txn), "[(1,x),(2,y),(3,c)]");
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    assert_eq!(rows_of(&auto(&core, "alice", &mut s, READ1)), ORIGINAL);
    assert!(!has_extra(&core, &mut s));

    // COMMIT: 両方が残る。
    let (core, _g) = new_core("sql3970-cm");
    let mut s = ddl_session();
    seed(&core, "alice", &mut s);
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    run_ok(&core, "alice", &mut s, &mut txn, ADD);
    run_ok(&core, "alice", &mut s, &mut txn, DEL);
    run_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    assert_eq!(rows_of(&auto(&core, "alice", &mut s, READ1)), "[(3,c)]");
    assert!(has_extra(&core, &mut s));

    // SAVEPOINT: b への ROLLBACK TO は一時の書き込みだけ戻し、a への ROLLBACK TO は DDL も戻す。
    let (core, _g) = new_core("sql3970-sp");
    let mut s = ddl_session();
    seed(&core, "alice", &mut s);
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    run_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT a");
    run_ok(&core, "alice", &mut s, &mut txn, ADD);
    run_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT b");
    assert_eq!(affected(run_ok(&core, "alice", &mut s, &mut txn, UPD)), 2);
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO b");
    assert_eq!(rows_in(&core, &mut s, &mut txn), ORIGINAL);
    assert_eq!(affected(run_ok(&core, "alice", &mut s, &mut txn, DEL)), 2);
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO a");
    assert_eq!(rows_in(&core, &mut s, &mut txn), ORIGINAL);
    assert_eq!(affected(run_ok(&core, "alice", &mut s, &mut txn, UPD)), 2);
    run_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    assert_eq!(
        rows_of(&auto(&core, "alice", &mut s, READ1)),
        "[(1,x),(2,y),(3,c)]"
    );
    assert!(!has_extra(&core, &mut s));

    // DDL の前に一時表の文を流してから savepoint を取る順序。
    let (core, _g) = new_core("sql3970-pre");
    let mut s = ddl_session();
    seed(&core, "alice", &mut s);
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    assert_eq!(affected(run_ok(&core, "alice", &mut s, &mut txn, UPD)), 2);
    run_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT a");
    run_ok(&core, "alice", &mut s, &mut txn, ADD);
    assert_eq!(affected(run_ok(&core, "alice", &mut s, &mut txn, DEL)), 2);
    run_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO a");
    assert_eq!(rows_in(&core, &mut s, &mut txn), "[(1,x),(2,y),(3,c)]");
    run_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    assert!(!has_extra(&core, &mut s));
}

// 拡張クエリの版ゲートの除外はこの 2 形だけ。同じ状況の一時表の SELECT・素の UPDATE は #3817 の文言の `0A000` のまま。
// tracked: #3691
// intentional: docs/design/explicit-transaction.md
#[test]
fn version_gate_exemption_is_limited_to_the_two_joined_forms() {
    for stmt in [
        "SELECT id, body FROM tmp1",
        "UPDATE tmp1 SET body = 'z' WHERE id = 1",
    ] {
        let (core, _g) = new_core("sql3970-gate");
        let mut s = ddl_session();
        assert!(s.bind_resolution_tenant("alice"));
        seed(&core, "alice", &mut s);
        let mut txn = core.new_session_transaction();
        run_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        let p = parse(&core, &s, &txn, stmt).expect("parse");
        run_ok(
            &core,
            "alice",
            &mut s,
            &mut txn,
            "ALTER TABLE t ADD COLUMN extra TEXT",
        );
        let r = core.execute_prepared_in_txn(
            &ctx("alice"),
            &mut s,
            &mut txn,
            &p,
            p.parsed_if_unparameterized().expect("no params"),
        );
        assert_eq!(show(r), format!("ERR 0A000: {TEMP_STALE_MSG}"), "{stmt}");
    }
}

// 3 テナント: 他テナントの同名の一時表・永続表が、結果・件数・エラーに現れない。
#[test]
fn three_tenants_do_not_cross_through_temp_joined_dml() {
    let (core, _g) = new_core("sql3970-tenants");
    let mut sessions: Vec<(&str, SessionState)> = Vec::new();
    for t in ["alice", "bob", "carol"] {
        let mut s = ddl_session();
        assert!(s.bind_resolution_tenant(t));
        if t == "alice" {
            auto_ok(
                &core,
                t,
                &mut s,
                "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT)",
            );
        }
        auto_ok(
            &core,
            t,
            &mut s,
            &format!("INSERT INTO t (id, body) VALUES (1, 'perm-{t}') USING OPERATION_ID 'p-{t}'"),
        );
        seed_temp(&core, t, &mut s);
        sessions.push((t, s));
    }
    let (_, mut a) = sessions.remove(0);
    for (stmt, want) in [(UPD, "[(1,x),(2,y),(3,c)]"), (DEL, "[(3,c)]")] {
        let mut txn = core.new_session_transaction();
        run_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
        run_ok(
            &core,
            "alice",
            &mut a,
            &mut txn,
            "ALTER TABLE t ADD COLUMN extra TEXT",
        );
        assert_eq!(affected(run_ok(&core, "alice", &mut a, &mut txn, stmt)), 2);
        run_ok(&core, "alice", &mut a, &mut txn, "COMMIT");
        assert_eq!(rows_of(&auto(&core, "alice", &mut a, READ1)), want);
        // 他テナントの一時表・永続表は変わらない。
        for (t, s) in sessions.iter_mut() {
            assert_eq!(rows_of(&auto(&core, t, s, READ1)), ORIGINAL, "{t}");
            let perm = auto(&core, t, s, "SELECT id, body FROM t ORDER BY id");
            assert_eq!(rows_of(&perm), format!("[(1,perm-{t})]"), "{t}");
        }
        // 次の周回のために alice の一時表を作り直す。
        auto_ok(&core, "alice", &mut a, "DROP TABLE tmp1");
        auto_ok(&core, "alice", &mut a, "DROP TABLE tmp2");
        auto_ok(&core, "alice", &mut a, "ALTER TABLE t DROP COLUMN extra");
        seed_temp(&core, "alice", &mut a);
    }
    // 閉じる Tx のエラー文言に他テナントの名前が出ない（拡張クエリも）。
    let mut txn = core.new_session_transaction();
    run_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
    run_ok(
        &core,
        "alice",
        &mut a,
        &mut txn,
        "CREATE SCHEMA s1 CREATE TABLE s1t (k INTEGER)",
    );
    let e = run(&core, "alice", &mut a, &mut txn, UPD).expect_err("closed");
    for needle in ["bob", "carol"] {
        assert!(!e.to_string().contains(needle), "{e}");
    }
    let _ = run(&core, "alice", &mut a, &mut txn, "ROLLBACK");
}
