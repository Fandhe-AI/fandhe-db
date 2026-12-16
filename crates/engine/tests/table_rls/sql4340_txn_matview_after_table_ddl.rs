//! 表の DDL を積んだ Tx の `CREATE MATERIALIZED VIEW`（SQL-80・TABLE-42・SQL-31 のポインタ、Issue #4340。親: #3533。
//! 設計記録: `docs/design/explicit-transaction.md`）の結合テスト。
//!
//! 受理した形は、同じ DDL を autocommit で先に確定させた世界（オラクル）と、応答・COMMIT 後の各文脈の読み取りが一致する。
//! 閉じたままの形は固定文言の `0A000` で、名前を含まず何も残さない。3 テナントの有無で実行者の応答が変わらず、
//! 未確定の DDL は他セッションから見えない。

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::recovery::required_op_id::OperationId;
use engine::row_codec::Value;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::matview_jobs::drain_materialization_jobs;
use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn public_ctx(tenant: &str) -> PolicyContext {
    PolicyContext::new(tenant).expect("valid tenant")
}

fn ddl_session() -> SessionState {
    let mut session = SessionState::default();
    session.allow_ddl();
    session
}

fn seed_row(storage: &Storage, tenant: &str, id: u64, body: &str) {
    engine::tenant::insert_typed_row(
        storage,
        "docs",
        &ctx(tenant),
        id,
        Visibility::Private,
        &[
            Value::Vector(vec![id as f32, 0.0]),
            Value::Text("ja".to_string()),
            Value::Text(body.to_string()),
        ],
        &OperationId::parse(&format!("seed-{id}")).expect("valid operation id"),
    )
    .expect("seed row");
}

/// `docs` に alice の行 1 件（`others` なら bob・carol の行も多数）を置く。`contexts` を実体化対象に注入する。
fn new_core_with(
    label: &str,
    others: bool,
    contexts: Vec<PolicyContext>,
) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            "docs",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(2), false),
                ColumnDef::new("lang", ColumnType::Text, false),
                ColumnDef::new("body", ColumnType::Text, false),
            ],
        ))
        .expect("create table");
    seed_row(&storage, "alice", 1, "a1");
    if others {
        for i in 0..20u64 {
            seed_row(&storage, "bob", 100 + i, &format!("b{i}"));
            seed_row(&storage, "carol", 200 + i, &format!("c{i}"));
        }
    }
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_materialization_contexts(contexts);
    (core, CleanupGuard(path))
}

/// alice の 2 文脈（Public+Private・Public のみ）だけを注入した core。
fn new_core(label: &str, others: bool) -> (EngineCore, CleanupGuard) {
    new_core_with(label, others, vec![ctx("alice"), public_ctx("alice")])
}

fn run<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx("alice"), session, txn, sql)
}

fn run_ok<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> SqlOutcome {
    run(core, session, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

fn code_of(r: Result<SqlOutcome, SqlSurfaceError>) -> String {
    r.map(|_| "ok".to_string())
        .unwrap_or_else(|e| e.wire_code().to_string())
}

fn auto(core: &EngineCore, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_session(&ctx("alice"), &mut ddl_session(), sql)
}

fn auto_ok(core: &EngineCore, sql: &str) {
    auto(core, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    if sql.starts_with("CREATE MATERIALIZED VIEW") {
        drain_materialization_jobs(core);
    }
}

/// 文脈 `context` から見た `sql` の全セルの文字列表現（整列済み）。読めなければ SQLSTATE。
fn read_with(core: &EngineCore, context: &PolicyContext, sql: &str) -> Result<Vec<String>, String> {
    let mut session = SessionState::default();
    match core.execute_sql_in_session(context, &mut session, sql) {
        Ok(SqlOutcome::Query(result)) => {
            let mut v: Vec<String> = result
                .rows
                .iter()
                .map(|r| format!("{:?}", r.cells))
                .collect();
            v.sort();
            Ok(v)
        }
        Ok(other) => panic!("expected Query for {sql}, got {other:?}"),
        Err(e) => Err(e.wire_code().to_string()),
    }
}

/// alice の 2 文脈から見た読み取り（COMMIT 後・ジョブを流しきった状態）。
fn reads(core: &EngineCore, sql: &str) -> Vec<Result<Vec<String>, String>> {
    vec![
        read_with(core, &ctx("alice"), sql),
        read_with(core, &public_ctx("alice"), sql),
    ]
}

/// 結果の観測値: CREATE の応答・Tx の状態・COMMIT 後の各文脈の読み取り。
#[derive(Debug, PartialEq)]
struct Observed {
    create: String,
    own_rows: Option<u64>,
    reads: Vec<Result<Vec<String>, String>>,
}

/// `tx_ddl` を同じ Tx の中で積んでから `create` を実行し、COMMIT（失敗なら ROLLBACK）後の観測値を返す。
fn observe_in_tx(core: &EngineCore, tx_ddl: &[&str], create: &str, read: &str) -> Observed {
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    run_ok(core, &mut session, &mut txn, "BEGIN");
    for ddl in tx_ddl {
        run_ok(core, &mut session, &mut txn, ddl);
    }
    let r = run(core, &mut session, &mut txn, create);
    let own_rows = match &r {
        Ok(SqlOutcome::CreateMaterializedView(o)) => o.own_rows(),
        _ => None,
    };
    let create_code = code_of(r);
    if txn.status() == TransactionStatus::Failed {
        run_ok(core, &mut session, &mut txn, "ROLLBACK");
    } else {
        run_ok(core, &mut session, &mut txn, "COMMIT");
    }
    drain_materialization_jobs(core);
    Observed {
        create: create_code,
        own_rows,
        reads: reads(core, read),
    }
}

/// 同じ DDL を autocommit で先に確定させた世界の Tx（`create` → COMMIT）の観測値。
fn observe_oracle(core: &EngineCore, ddl: &[&str], create: &str, read: &str) -> Observed {
    for d in ddl {
        auto_ok(core, d);
    }
    observe_in_tx(core, &[], create, read)
}

/// オラクル比較のケース（名前, 先に確定させる共通の準備, Tx 内の DDL, CREATE, 読み取り）。
type OracleCase = (
    &'static str,
    &'static [&'static str],
    &'static [&'static str],
    &'static str,
    &'static str,
);

#[test]
fn accepted_shapes_match_the_autocommit_oracle() {
    let cases: [OracleCase; 12] = [
        (
            "create table then matview over docs",
            &[],
            &["CREATE TABLE side (note TEXT)"],
            "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs",
            "SELECT body FROM mv",
        ),
        (
            "matview over the new table",
            &[],
            &["CREATE TABLE side (note TEXT)"],
            "CREATE MATERIALIZED VIEW mv AS SELECT note FROM side",
            "SELECT note FROM mv",
        ),
        (
            "add column then star",
            &[],
            &["ALTER TABLE docs ADD COLUMN x TEXT"],
            "CREATE MATERIALIZED VIEW mv AS SELECT * FROM docs",
            "SELECT body, x FROM mv",
        ),
        (
            "add column then new column",
            &[],
            &["ALTER TABLE docs ADD COLUMN x TEXT"],
            "CREATE MATERIALIZED VIEW mv AS SELECT x FROM docs",
            "SELECT x FROM mv",
        ),
        (
            "rename table then new name",
            &[],
            &["ALTER TABLE docs RENAME TO docs2"],
            "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs2",
            "SELECT body FROM mv",
        ),
        (
            "rename table then old name",
            &[],
            &["ALTER TABLE docs RENAME TO docs2"],
            "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs",
            "SELECT body FROM mv",
        ),
        (
            "rename column then new name",
            &[],
            &["ALTER TABLE docs RENAME COLUMN body TO body2"],
            "CREATE MATERIALIZED VIEW mv AS SELECT body2 FROM docs",
            "SELECT body2 FROM mv",
        ),
        (
            "drop table then reference",
            &["CREATE TABLE side (note TEXT)"],
            &["DROP TABLE side"],
            "CREATE MATERIALIZED VIEW mv AS SELECT note FROM side",
            "SELECT note FROM mv",
        ),
        (
            "drop column then old column",
            &[],
            &["ALTER TABLE docs DROP COLUMN lang"],
            "CREATE MATERIALIZED VIEW mv AS SELECT lang FROM docs",
            "SELECT lang FROM mv",
        ),
        (
            "drop column then remaining column",
            &[],
            &["ALTER TABLE docs DROP COLUMN lang"],
            "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs",
            "SELECT body FROM mv",
        ),
        (
            "with no data and aliases",
            &[],
            &["CREATE TABLE side (note TEXT)"],
            "CREATE MATERIALIZED VIEW mv (b) AS SELECT body FROM docs WITH NO DATA",
            "SELECT b FROM mv",
        ),
        (
            "if not exists on an existing name",
            &[],
            &["CREATE TABLE side (note TEXT)"],
            "CREATE MATERIALIZED VIEW IF NOT EXISTS side AS SELECT body FROM docs",
            "SELECT note FROM side",
        ),
    ];
    for (n, (label, prep, tx_ddl, create, read)) in cases.iter().enumerate() {
        let (oracle_core, _g1) = new_core(&format!("s4340-oracle-{n}"), false);
        for p in *prep {
            auto_ok(&oracle_core, p);
        }
        let oracle = observe_oracle(&oracle_core, tx_ddl, create, read);
        let (core, _g2) = new_core(&format!("s4340-tx-{n}"), false);
        for p in *prep {
            auto_ok(&core, p);
        }
        let got = observe_in_tx(&core, tx_ddl, create, read);
        assert_eq!(got, oracle, "{label}");
    }
}

#[test]
fn recreated_table_and_a_second_matview_match_the_oracle() {
    let prep = ["CREATE TABLE side (note TEXT)"];
    let tx_ddl = ["DROP TABLE side", "CREATE TABLE side (note TEXT)"];
    let create = "CREATE MATERIALIZED VIEW mv AS SELECT note FROM side";
    let (c1, _g1) = new_core("s4340-recreate-o", false);
    for p in prep {
        auto_ok(&c1, p);
    }
    let oracle = observe_oracle(&c1, &tx_ddl, create, "SELECT note FROM mv");
    let (c2, _g2) = new_core("s4340-recreate-t", false);
    for p in prep {
        auto_ok(&c2, p);
    }
    let got = observe_in_tx(&c2, &tx_ddl, create, "SELECT note FROM mv");
    assert_eq!(got, oracle);

    // 先行する matview を葉にする 2 つ目。
    let first = "CREATE MATERIALIZED VIEW mv1 AS SELECT body FROM docs";
    let second = "CREATE MATERIALIZED VIEW mv2 AS SELECT body FROM mv1";
    let (c3, _g3) = new_core("s4340-second-o", false);
    auto_ok(&c3, first);
    let oracle = observe_in_tx(&c3, &[], second, "SELECT body FROM mv2");
    let (c4, _g4) = new_core("s4340-second-t", false);
    let got = observe_in_tx(&c4, &[first], second, "SELECT body FROM mv2");
    assert_eq!(got, oracle);
    assert_eq!(got.create, "ok");
}

/// 閉じたままの形は固定文言の `0A000` で、名前を含まず、何も残さない。
// tracked: #3533
#[test]
fn closed_shapes_are_rejected_with_a_fixed_message_and_leave_nothing() {
    let create = "CREATE MATERIALIZED VIEW mv_secret AS SELECT body FROM docs";
    let cases: [(&str, &[&str], &str); 4] = [
        (
            "policy ddl",
            &["CREATE POLICY p_secret ON docs USING (true)"],
            create,
        ),
        ("schema ddl", &["CREATE SCHEMA s_secret"], create),
        (
            "retaken dropped name",
            &["DROP TABLE side_secret"],
            "CREATE MATERIALIZED VIEW side_secret AS SELECT body FROM docs",
        ),
        (
            "schema scoped",
            &["CREATE SCHEMA s_secret"],
            "CREATE MATERIALIZED VIEW s_secret.mv_secret AS SELECT body FROM docs",
        ),
    ];
    for (n, (label, ddl, create)) in cases.iter().enumerate() {
        let (core, _g) = new_core(&format!("s4340-closed-{n}"), false);
        // 確定済みの表を、同じ Tx で DROP してから同名の matview で取り直す形のために先に作る。
        auto_ok(&core, "CREATE TABLE side_secret (note TEXT)");
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        run_ok(&core, &mut session, &mut txn, "BEGIN");
        for d in *ddl {
            run_ok(&core, &mut session, &mut txn, d);
        }
        let err = run(&core, &mut session, &mut txn, create).expect_err(label);
        assert_eq!(err.wire_code(), "0A000", "{label}");
        let text = format!("{err}");
        assert!(!text.contains("secret"), "{label}: {text}");
        assert_eq!(txn.status(), TransactionStatus::Failed, "{label}");
        run_ok(&core, &mut session, &mut txn, "ROLLBACK");
        drain_materialization_jobs(&core);
        for name in ["mv_secret"] {
            for r in reads(&core, &format!("SELECT * FROM {name}")) {
                assert!(r.is_err(), "{label}: {name}");
            }
        }
        // 後続の autocommit で同じ名前を作れる（定義・実体・世代・保留中のジョブが残らない）。
        auto_ok(
            &core,
            "CREATE MATERIALIZED VIEW mv_after AS SELECT body FROM docs",
        );
        assert_eq!(
            read_with(&core, &ctx("alice"), "SELECT body FROM mv_after")
                .expect("read")
                .len(),
            1
        );
    }
}

#[test]
fn rollback_and_rollback_to_leave_no_definition_entity_or_pending_job() {
    let (core, _g) = new_core("s4340-rollback", false);
    let mut session = ddl_session();
    let mv = "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs";
    // ROLLBACK TO: DDL は残し、CREATE だけ戻す。
    let mut txn = core.new_session_transaction();
    run_ok(&core, &mut session, &mut txn, "BEGIN");
    run_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE side (note TEXT)",
    );
    run_ok(&core, &mut session, &mut txn, "SAVEPOINT s");
    run_ok(&core, &mut session, &mut txn, mv);
    run_ok(&core, &mut session, &mut txn, "ROLLBACK TO s");
    run_ok(&core, &mut session, &mut txn, "COMMIT");
    drain_materialization_jobs(&core);
    for r in reads(&core, "SELECT body FROM mv") {
        assert_eq!(r, Err("42P01".to_string()));
    }
    assert!(read_with(&core, &ctx("alice"), "SELECT note FROM side").is_ok());
    // 同名で作り直せ、読み取りは新しい内容だけ。
    auto_ok(&core, mv);
    // 行は private のため、Public のみの文脈は 0 件。
    let counts: Vec<usize> = reads(&core, "SELECT body FROM mv")
        .into_iter()
        .map(|r| r.expect("read").len())
        .collect();
    assert_eq!(counts, vec![1, 0]);
    auto_ok(&core, "DROP MATERIALIZED VIEW mv");

    // ROLLBACK: DDL ごと戻る。
    let mut txn = core.new_session_transaction();
    run_ok(&core, &mut session, &mut txn, "BEGIN");
    run_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE docs ADD COLUMN x TEXT",
    );
    run_ok(&core, &mut session, &mut txn, mv);
    run_ok(&core, &mut session, &mut txn, "ROLLBACK");
    drain_materialization_jobs(&core);
    for r in reads(&core, "SELECT body FROM mv") {
        assert_eq!(r, Err("42P01".to_string()));
    }
    for r in reads(&core, "SELECT x FROM docs") {
        assert_eq!(r, Err("42703".to_string()));
    }
    // 世代の再利用: 作り直した matview は新しい内容だけを返す。
    auto_ok(&core, mv);
    // 行は private のため、Public のみの文脈は 0 件。
    let counts: Vec<usize> = reads(&core, "SELECT body FROM mv")
        .into_iter()
        .map(|r| r.expect("read").len())
        .collect();
    assert_eq!(counts, vec![1, 0]);

    // DDL 自体を `ROLLBACK TO` で戻した後の CREATE は、印の無い経路を通って受理される。
    let mut txn = core.new_session_transaction();
    run_ok(&core, &mut session, &mut txn, "BEGIN");
    run_ok(&core, &mut session, &mut txn, "SAVEPOINT s");
    run_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE side2 (note TEXT)",
    );
    run_ok(&core, &mut session, &mut txn, "ROLLBACK TO s");
    run_ok(
        &core,
        &mut session,
        &mut txn,
        "CREATE MATERIALIZED VIEW mv2 AS SELECT body FROM docs",
    );
    run_ok(&core, &mut session, &mut txn, "COMMIT");
    drain_materialization_jobs(&core);
    assert!(read_with(&core, &public_ctx("alice"), "SELECT body FROM mv2").is_ok());
}

/// alice の応答と、COMMIT 後の読み取りは、bob・carol の行の有無で変わらない。開いた Tx の間、別セッションから
/// 未確定の表・matview は見えない。
#[test]
fn executor_response_is_identical_with_and_without_other_tenants() {
    let mut seen: Vec<Observed> = Vec::new();
    for (world, others) in [("without", false), ("with", true)] {
        let (core, _g) = new_core(&format!("s4340-tenants-{world}"), others);
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        run_ok(&core, &mut session, &mut txn, "BEGIN");
        run_ok(
            &core,
            &mut session,
            &mut txn,
            "CREATE TABLE side (note TEXT)",
        );
        let r = run(
            &core,
            &mut session,
            &mut txn,
            "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs",
        );
        let own_rows = match &r {
            Ok(SqlOutcome::CreateMaterializedView(o)) => o.own_rows(),
            other => panic!("unexpected {other:?}"),
        };
        // 未確定の DDL は他テナント・他セッションから見えない。
        for tenant in ["bob", "carol", "alice"] {
            for sql in ["SELECT note FROM side", "SELECT body FROM mv"] {
                assert_eq!(
                    read_with(&core, &ctx(tenant), sql),
                    Err("42P01".to_string()),
                    "{world}: {tenant}: {sql}"
                );
            }
        }
        run_ok(&core, &mut session, &mut txn, "COMMIT");
        drain_materialization_jobs(&core);
        seen.push(Observed {
            create: "ok".to_string(),
            own_rows,
            reads: reads(&core, "SELECT body FROM mv"),
        });
        // 他テナントは自分の行だけ（実体化の対象外の文脈は 55000）か、読めない。alice の件数は他の行に依存しない。
        assert_eq!(seen.last().expect("last").own_rows, Some(1), "{world}");
    }
    assert_eq!(seen[0], seen[1]);
}

/// 実行者が注入された全文脈を包含しない構成では、DDL を積んだ後も固定の `42501` で、世界によらず同一。何も残らない。
#[test]
fn non_covering_executor_is_rejected_identically_and_leaves_nothing() {
    let mut codes: Vec<(String, String)> = Vec::new();
    for (world, others) in [("without", false), ("with", true)] {
        let (core, _g) = new_core_with(
            &format!("s4340-nocover-{world}"),
            others,
            vec![ctx("alice"), ctx("bob"), ctx("carol")],
        );
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        run_ok(&core, &mut session, &mut txn, "BEGIN");
        run_ok(
            &core,
            &mut session,
            &mut txn,
            "CREATE TABLE side (note TEXT)",
        );
        let err = run(
            &core,
            &mut session,
            &mut txn,
            "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs",
        )
        .expect_err("not covered");
        codes.push((err.wire_code().to_string(), format!("{err}")));
        assert_eq!(txn.status(), TransactionStatus::Failed);
        run_ok(&core, &mut session, &mut txn, "ROLLBACK");
        drain_materialization_jobs(&core);
        assert_eq!(
            read_with(&core, &ctx("alice"), "SELECT body FROM mv"),
            Err("42P01".to_string())
        );
        assert_eq!(
            read_with(&core, &ctx("alice"), "SELECT note FROM side"),
            Err("42P01".to_string())
        );
    }
    assert_eq!(codes[0], codes[1]);
    assert_eq!(codes[0].0, "42501");
}

/// 期限切れは全確認点で `57014` になり、何も確定しない。
#[test]
fn expiry_at_every_check_point_after_ddl_never_succeeds_and_leaves_nothing() {
    let (core, _g) = new_core("s4340-expiry", false);
    let mut passed = None;
    for fire_after in 0..200u32 {
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        run_ok(&core, &mut session, &mut txn, "BEGIN");
        run_ok(
            &core,
            &mut session,
            &mut txn,
            "CREATE TABLE side (note TEXT)",
        );
        let code = {
            let _probe = engine::interrupt::install_fire_after_checks(fire_after);
            code_of(run(
                &core,
                &mut session,
                &mut txn,
                "CREATE MATERIALIZED VIEW mv_x AS SELECT body FROM docs",
            ))
        };
        if code != "ok" {
            assert_eq!(code, "57014", "fire_after={fire_after}");
            assert_eq!(txn.status(), TransactionStatus::Failed);
        }
        run_ok(&core, &mut session, &mut txn, "ROLLBACK");
        drain_materialization_jobs(&core);
        assert_eq!(
            read_with(&core, &ctx("alice"), "SELECT body FROM mv_x"),
            Err("42P01".to_string()),
            "fire_after={fire_after}"
        );
        assert_eq!(
            read_with(&core, &ctx("alice"), "SELECT note FROM side"),
            Err("42P01".to_string()),
            "fire_after={fire_after}"
        );
        if code == "ok" {
            passed = Some(fire_after);
            break;
        }
    }
    assert!(passed.expect("the statement must pass every check point") >= 1);
}
