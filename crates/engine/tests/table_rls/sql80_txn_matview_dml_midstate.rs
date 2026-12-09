//! matview の CREATE を積んだ明示 Tx の DML の途中状態が、DDL を積まない Tx と同じ見え方になることの結合テスト
//! （Issue #3704・SQL-80・TABLE-42 のポインタ。親: #3533。設計記録: `docs/design/explicit-transaction.md` V4）。
//!
//! 同じ種を置いた core を 2 つ作り、A は Tx の先頭で `CREATE MATERIALIZED VIEW` を積み、B は DDL を積まない。
//! 同じ DML の列を流し、各段で基底表の読み取り（Tx 内の自分・別セッションの bob・carol・alice の Public のみ）を
//! 突き合わせる。未確定の変更が別セッションに出ないこと、COMMIT 後は両者の基底表が一致し、matview は実行者の文脈が
//! CREATE 時点の内容を、他文脈が COMMIT 後のジョブ時点の内容を持つこと（Issue #3945）、ROLLBACK 後は両者が種に戻り matview が残らないことを固定する。同じ Tx の matview の読み取りが
//! `42P01` になる差分は比較から外して別に固定する。

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::recovery::required_op_id::OperationId;
use engine::row_codec::Value;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::matview_jobs::drain_materialization_jobs;
use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn full(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn public_only(tenant: &str) -> PolicyContext {
    PolicyContext::new(tenant).expect("valid tenant")
}

fn seed_row(storage: &Storage, tenant: &str, id: u64, vis: Visibility, lang: &str, body: &str) {
    engine::tenant::insert_typed_row(
        storage,
        "docs",
        &full(tenant),
        id,
        vis,
        &[
            Value::Vector(vec![id as f32, 0.0]),
            Value::Text(lang.to_string()),
            Value::Text(body.to_string()),
        ],
        &OperationId::parse(&format!("seed-{id}")).expect("valid operation id"),
    )
    .expect("seed row");
}

/// 種は alice の private `a1`（ja）・public `ap`（en）、bob の private `b1`・public `bp`、carol の private `c1`。
fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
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
    seed_row(&storage, "alice", 1, Visibility::Private, "ja", "a1");
    seed_row(&storage, "alice", 2, Visibility::Public, "en", "ap");
    seed_row(&storage, "bob", 3, Visibility::Private, "ja", "b1");
    seed_row(&storage, "bob", 4, Visibility::Public, "en", "bp");
    seed_row(&storage, "carol", 5, Visibility::Private, "ja", "c1");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_materialization_contexts(vec![full("alice"), public_only("alice")]);
    (core, CleanupGuard(path))
}

fn ddl_session() -> SessionState {
    let mut session = SessionState::default();
    session.allow_ddl();
    session
}

/// 成否（失敗は wire_code）と、全列の行の整列済み集合。
type Observed = Result<Vec<String>, &'static str>;

fn render(outcome: SqlOutcome, sql: &str) -> Vec<String> {
    match outcome {
        SqlOutcome::Query(result) => {
            let mut v: Vec<String> = result
                .rows
                .iter()
                .map(|r| format!("{:?}", r.cells))
                .collect();
            v.sort();
            v
        }
        other => panic!("expected Query for {sql}, got {other:?}"),
    }
}

fn observe_result(r: Result<SqlOutcome, SqlSurfaceError>, sql: &str) -> Observed {
    match r {
        Ok(o) => Ok(render(o, sql)),
        Err(e) => Err(e.wire_code()),
    }
}

fn auto(core: &EngineCore, ctx: &PolicyContext, sql: &str) -> Observed {
    let mut session = ddl_session();
    observe_result(core.execute_sql_in_session(ctx, &mut session, sql), sql)
}

/// 開いた Tx（alice・Public+Private）。
struct Tx<'a> {
    core: &'a EngineCore,
    session: SessionState,
    txn: SessionTransaction<'a>,
}

impl<'a> Tx<'a> {
    fn begin(core: &'a EngineCore) -> Self {
        let mut tx = Tx {
            core,
            session: ddl_session(),
            txn: core.new_session_transaction(),
        };
        tx.exec("BEGIN").expect("begin");
        tx
    }

    fn exec(&mut self, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
        self.core
            .execute_sql_in_txn(&full("alice"), &mut self.session, &mut self.txn, sql)
    }

    fn read(&mut self, sql: &str) -> Observed {
        let r = self.exec(sql);
        observe_result(r, sql)
    }
}

const READS: [&str; 2] = [
    "SELECT body FROM docs",
    "SELECT lang, count(*) FROM docs GROUP BY lang",
];

const INSERT: &str =
    "INSERT INTO docs (id, embedding, lang, body) VALUES (20, '[1.0, 0.0]', 'ja', 'ap2') \
     USING OPERATION_ID 'op-midstate-20'";

const DML: [&str; 4] = [
    INSERT,
    "UPDATE docs SET body = 'a1u' WHERE lang = 'ja'",
    "DELETE FROM docs WHERE body = 'ap2'",
    "TRUNCATE docs",
];

/// 別セッションの 3 読み手（bob・carol・alice の Public のみ）が基底表の読み取りで見る値。
fn outsiders(core: &EngineCore) -> Vec<Observed> {
    let mut v = Vec::new();
    for ctx in [full("bob"), full("carol"), public_only("alice")] {
        for sql in READS {
            v.push(auto(core, &ctx, sql));
        }
    }
    v
}

/// 各段の見え方（Tx 内の自分の読み取り 2 本 + 別セッションの読み手）。
fn snapshot(tx: &mut Tx<'_>) -> Vec<Observed> {
    let mut v: Vec<Observed> = READS.iter().map(|s| tx.read(s)).collect();
    v.extend(outsiders(tx.core));
    v
}

const CREATE_MV: &str = "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs";

/// A（matview を積む）と B（積まない）で DML の各段の見え方が一致し、別セッションには何も出ない。
/// 終端（COMMIT／ROLLBACK）まで進めた 2 つの core を返す。
fn run_pair(terminal: &str) -> (EngineCore, CleanupGuard, EngineCore, CleanupGuard) {
    let tag = terminal.to_lowercase();
    let (a, ga) = new_core(&format!("s80-mv-mid-a-{tag}"));
    let (b, gb) = new_core(&format!("s80-mv-mid-b-{tag}"));
    let seed_outsiders = outsiders(&a);
    {
        let mut ta = Tx::begin(&a);
        let mut tb = Tx::begin(&b);
        ta.exec(CREATE_MV).expect("create matview in A");
        for sql in DML {
            let (xa, xb) = (ta.exec(sql), tb.exec(sql));
            assert_eq!(
                xa.as_ref().err().map(|e| e.wire_code()),
                xb.as_ref().err().map(|e| e.wire_code()),
                "{sql}: A and B must accept or reject alike"
            );
            xa.unwrap_or_else(|e| panic!("{sql}: {}", e.wire_code()));
            let (sa, sb) = (snapshot(&mut ta), snapshot(&mut tb));
            assert_eq!(sa, sb, "after {sql}");
            // 別セッションの読み手は、未確定の変更を何も見ない。
            assert_eq!(
                outsiders(ta.core),
                seed_outsiders,
                "uncommitted leak after {sql}"
            );
        }
        ta.exec(terminal).expect("terminal on A");
        tb.exec(terminal).expect("terminal on B");
    }
    (a, ga, b, gb)
}

const READERS: fn() -> [PolicyContext; 4] = || {
    [
        full("alice"),
        public_only("alice"),
        full("bob"),
        full("carol"),
    ]
};

/// COMMIT: 両 core の基底表が 4 読み手で一致し、A の matview は、実行者の文脈が CREATE 時点の内容を、他文脈
/// （Public のみの alice）が COMMIT 後のジョブ時点の基底表の内容（最後の DML 後）を持つ（Issue #3945。設計記録 3.2・3.7）。
// intentional: docs/design/matview-materialization-boundary.md
#[test]
fn commit_makes_both_base_tables_equal_and_the_executors_matview_keeps_the_create_time_content() {
    let (a, _ga, b, _gb) = run_pair("COMMIT");
    for ctx in READERS() {
        for sql in READS {
            assert_eq!(auto(&a, &ctx, sql), auto(&b, &ctx, sql), "{sql}");
        }
    }
    assert_eq!(
        auto(&a, &full("alice"), "SELECT body FROM mv"),
        Ok(vec![
            "[Text(\"a1\")]".to_string(),
            "[Text(\"ap\")]".to_string(),
            "[Text(\"bp\")]".to_string(),
        ])
    );
    // 他文脈は COMMIT 後のジョブが書くまで未実体化（固定文言の 55000）。
    assert_eq!(
        auto(&a, &public_only("alice"), "SELECT body FROM mv"),
        Err("55000")
    );
    drain_materialization_jobs(&a);
    // ジョブ時点の基底表（Tx の最後の DML を含む）を Public のみの文脈から評価した内容。
    // 最後の DML は alice の `TRUNCATE docs`（実行者のテナントの行だけを消す）のため、ジョブ時点の内容は bob の public `bp` だけ（CREATE 時点の `ap`・`bp` ではない）。
    assert_eq!(
        auto(&a, &public_only("alice"), "SELECT body FROM mv"),
        Ok(vec!["[Text(\"bp\")]".to_string()])
    );
    assert_eq!(auto(&a, &full("bob"), "SELECT body FROM mv"), Err("55000"));
    assert_eq!(
        auto(&a, &full("carol"), "SELECT body FROM mv"),
        Err("55000")
    );
}

/// ROLLBACK: 両 core が種へ戻り、A の matview は残らない。
#[test]
fn rollback_returns_both_to_the_seed_and_leaves_no_matview() {
    let (a, _ga, b, _gb) = run_pair("ROLLBACK");
    let (seed, _gs) = new_core("s80-mv-mid-seed");
    for ctx in READERS() {
        for sql in READS {
            let want = auto(&seed, &ctx, sql);
            assert_eq!(auto(&a, &ctx, sql), want, "{sql}");
            assert_eq!(auto(&b, &ctx, sql), want, "{sql}");
        }
        assert_eq!(auto(&a, &ctx, "SELECT body FROM mv"), Err("42P01"));
    }
}

/// 比較から外す差分: 同じ Tx で作った matview の読み取りは作成時点の実体（INSERT の行を含まない）を返し、ROLLBACK で残らない。
#[test]
fn reading_the_matview_created_in_the_same_transaction_returns_its_materialization() {
    let (a, _ga) = new_core("s80-mv-mid-self");
    let mut ta = Tx::begin(&a);
    ta.exec(CREATE_MV).expect("create matview");
    ta.exec(INSERT).expect("insert");
    assert_eq!(
        ta.read("SELECT body FROM mv"),
        Ok(vec![
            "[Text(\"a1\")]".to_string(),
            "[Text(\"ap\")]".to_string(),
            "[Text(\"bp\")]".to_string()
        ])
    );
    ta.exec("ROLLBACK").expect("rollback");
    for ctx in READERS() {
        assert_eq!(auto(&a, &ctx, "SELECT body FROM mv"), Err("42P01"));
    }
}
