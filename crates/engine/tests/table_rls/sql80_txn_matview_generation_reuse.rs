//! 明示 Tx 内の `CREATE MATERIALIZED VIEW` を `ROLLBACK`／`ROLLBACK TO` した後に、表単位の世代が再利用されても、
//! 巻き戻した内容（実体の行・列の形・索引の宣言）が同名で作り直したマテビューの読み取りに現れないことの結合テスト
//! （Issue #3634・SQL-80・TABLE-42・TASK-349 のポインタ。親: #3533。設計記録: `docs/design/explicit-transaction.md` V4）。
//!
//! 世代は ROLLBACK で write txn を捨てると次の commit が同じ番号を再び使う。世代を鍵にするキャッシュや宣言に
//! 巻き戻した内容が残ると、作り直した読み取りに古い内容が出て、別の文脈・別テナントへ漏れうる。再利用が実際に
//! 起きること自体は crate 内の単体テスト（`core/txn_matview_ddl/generation_reuse_tests.rs`）が固定する。
//!
//! 読み手は 4 つ: alice（Public+Private）・alice（Public のみ）・bob・carol。値は件数でなく集合の完全一致で照合し、
//! Public 行は全テナント共有のため bp も alice の 2 文脈に出る（private 行は出ない）。実体化の対象外の bob・carol は常に固定の `55000` で、行・巻き戻した値が応答の文言にも現れないことを確かめる。
//! Tx 内の `REFRESH` は未受理のため、`REFRESH` は世代の再利用後の autocommit で固定する（受け皿 #3533）。

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::recovery::required_op_id::OperationId;
use engine::row_codec::Value;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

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

/// alice の 2 文脈（Public+Private・Public のみ）を実体化対象に注入した core。alice は private `a1`（ja）と
/// public `ap`（en）、bob は private `b1`・public `bp`、carol は private `c1` を持つ。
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

fn auto_as(
    core: &EngineCore,
    ctx: &PolicyContext,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    let mut session = ddl_session();
    core.execute_sql_in_session(ctx, &mut session, sql)
}

fn auto_ok(core: &EngineCore, sql: &str) {
    auto_as(core, &full("alice"), sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn auto_code(core: &EngineCore, sql: &str) -> &'static str {
    auto_as(core, &full("alice"), sql)
        .expect_err(sql)
        .wire_code()
}

/// alice（Public+Private）の明示 Tx で `stmts` を順に実行する。途中で失敗したら panic。
fn run_tx(core: &EngineCore, stmts: &[&str]) {
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    for sql in stmts {
        core.execute_sql_in_txn(&full("alice"), &mut session, &mut txn, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
}

/// 先頭列の値（整列済みの文字列）。
type Observed = Result<Vec<String>, &'static str>;

fn cells(outcome: SqlOutcome, sql: &str) -> Vec<String> {
    match outcome {
        SqlOutcome::Query(result) => {
            let mut v: Vec<String> = result
                .rows
                .iter()
                .map(|r| format!("{:?}", r.cells.first()))
                .collect();
            v.sort();
            v
        }
        other => panic!("expected Query for {sql}, got {other:?}"),
    }
}

/// 4 つの読み手（alice_full・alice_public・bob・carol）が autocommit で `sql` を読んだ結果。
/// bob・carol の失敗応答の文言に、巻き戻した値・他テナント名が含まれないことも確かめる。
fn observe(core: &EngineCore, sql: &str) -> [Observed; 4] {
    let readers = [
        full("alice"),
        public_only("alice"),
        full("bob"),
        full("carol"),
    ];
    readers.map(|ctx| match auto_as(core, &ctx, sql) {
        Ok(o) => Ok(cells(o, sql)),
        Err(e) => {
            let text = format!("{e} {e:?}");
            for leaked in [
                "a1", "a2", "a3", "ap", "b1", "bp", "c1", "alice", "bob", "carol",
            ] {
                assert!(
                    !text.contains(&format!("\"{leaked}\""))
                        && !text.contains(&format!("'{leaked}'")),
                    "{sql}: error text leaks {leaked}: {text}"
                );
            }
            Err(e.wire_code())
        }
    })
}

fn t(values: &[&str]) -> Observed {
    let mut v: Vec<String> = values
        .iter()
        .map(|s| format!("Some(Text({s:?}))"))
        .collect();
    v.sort();
    Ok(v)
}

fn expect(core: &EngineCore, sql: &str, alice_full: Observed, alice_public: Observed) {
    let got = observe(core, sql);
    let want = [alice_full, alice_public, Err("55000"), Err("55000")];
    assert_eq!(got, want, "{sql}");
}

/// 新しい明示 Tx（DDL を積まない）の中で `sql` を読み、結果を ROLLBACK で閉じる。
fn read_in_tx(core: &EngineCore, ctx: &PolicyContext, sql: &str) -> Vec<String> {
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    core.execute_sql_in_txn(ctx, &mut session, &mut txn, "BEGIN")
        .expect("begin");
    let out = core
        .execute_sql_in_txn(ctx, &mut session, &mut txn, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    let v = cells(out, sql);
    core.execute_sql_in_txn(ctx, &mut session, &mut txn, "ROLLBACK")
        .expect("rollback");
    v
}

fn insert_sql(id: u64, body: &str) -> String {
    format!(
        "INSERT INTO docs (id, embedding, lang, body) VALUES ({id}, '[1.0, 0.0]', 'ja', '{body}') \
         USING OPERATION_ID 'op-reuse-{id}'"
    )
}

/// ROLLBACK の前に、確定済みの基底表を各読み手で読んでキャッシュを温める。
fn warm(core: &EngineCore) {
    let got = observe(core, "SELECT body FROM docs");
    assert_eq!(got[0], t(&["a1", "ap", "bp"]));
    assert_eq!(got[1], t(&["ap", "bp"]));
    assert_eq!(got[2], t(&["ap", "b1", "bp"]));
    assert_eq!(got[3], t(&["ap", "bp", "c1"]));
}

/// 作り直した matview に巻き戻した内容が出ないことと、索引宣言の残骸が無いことを固定する共通の検査（T1・T4）。
fn assert_recreated_content_only(core: &EngineCore) {
    auto_ok(core, &insert_sql(10, "a2"));
    auto_ok(
        core,
        "CREATE MATERIALIZED VIEW mv AS SELECT body, lang FROM docs WHERE body <> 'a1'",
    );
    expect(
        core,
        "SELECT body FROM mv",
        t(&["a2", "ap", "bp"]),
        t(&["ap", "bp"]),
    );
    expect(
        core,
        "SELECT body FROM mv WHERE lang = 'ja'",
        t(&["a2"]),
        t(&[]),
    );
    // 巻き戻した列別名は現れない。
    assert_eq!(auto_code(core, "SELECT note FROM mv"), "42703");
    // 巻き戻した UNIQUE 索引の名前は空いており、宣言として数えられない。
    auto_ok(core, "CREATE INDEX mv_u ON mv (body)");
    assert_eq!(
        auto_code(core, "REFRESH MATERIALIZED VIEW CONCURRENTLY mv"),
        "55000"
    );
    auto_ok(core, "DROP INDEX mv_u");
    auto_ok(core, "CREATE UNIQUE INDEX mv_u2 ON mv (body)");
    auto_ok(core, "REFRESH MATERIALIZED VIEW CONCURRENTLY mv");
    auto_ok(core, &insert_sql(11, "a3"));
    auto_ok(core, "REFRESH MATERIALIZED VIEW mv");
    expect(
        core,
        "SELECT body FROM mv",
        t(&["a2", "a3", "ap", "bp"]),
        t(&["ap", "bp"]),
    );
    // DDL を積まない新しい明示 Tx の読み取りも autocommit と同じ集合になる。
    assert_eq!(
        read_in_tx(core, &full("alice"), "SELECT body FROM mv"),
        t(&["a2", "a3", "ap", "bp"]).expect("ok")
    );
    assert_eq!(
        read_in_tx(core, &public_only("alice"), "SELECT body FROM mv"),
        t(&["ap", "bp"]).expect("ok")
    );
}

/// Tx 内の CREATE（別名・索引付き）を ROLLBACK した後、世代を再利用して作り直した matview は新しい内容だけを返す。
#[test]
fn create_rolled_back_then_recreated_reads_only_the_new_content() {
    let (core, _g) = new_core("s80-mv-genreuse-t1");
    warm(&core);
    run_tx(
        &core,
        &[
            "BEGIN",
            "CREATE MATERIALIZED VIEW mv (note, l) AS SELECT body, lang FROM docs",
            "CREATE UNIQUE INDEX mv_u ON mv (note)",
            "ROLLBACK",
        ],
    );
    let gone = observe(&core, "SELECT note FROM mv");
    assert!(gone.iter().all(|o| *o == Err("42P01")), "{gone:?}");
    assert_recreated_content_only(&core);
}

/// WITH DATA で巻き戻した後に WITH NO DATA で作り直すと未実体化になり、逆向きでは実体化済みの新しい内容だけが出る。
#[test]
fn with_no_data_and_with_data_recreated_under_the_reused_generation() {
    let (core, _g) = new_core("s80-mv-genreuse-t2");
    warm(&core);
    run_tx(
        &core,
        &[
            "BEGIN",
            "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs",
            "ROLLBACK",
        ],
    );
    auto_ok(
        &core,
        "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs WITH NO DATA",
    );
    let got = observe(&core, "SELECT body FROM mv");
    assert!(got.iter().all(|o| *o == Err("55000")), "{got:?}");
    auto_ok(&core, &insert_sql(10, "a2"));
    auto_ok(&core, "REFRESH MATERIALIZED VIEW mv");
    expect(
        &core,
        "SELECT body FROM mv",
        t(&["a1", "a2", "ap", "bp"]),
        t(&["ap", "bp"]),
    );

    // 逆向き: WITH NO DATA を巻き戻して WITH DATA で作り直す。
    auto_ok(&core, "DROP MATERIALIZED VIEW mv");
    run_tx(
        &core,
        &[
            "BEGIN",
            "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs WITH NO DATA",
            "ROLLBACK",
        ],
    );
    auto_ok(
        &core,
        "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs WHERE lang = 'en'",
    );
    expect(
        &core,
        "SELECT body FROM mv",
        t(&["ap", "bp"]),
        t(&["ap", "bp"]),
    );
}

/// ROLLBACK TO で巻き戻した CREATE の後、同じ Tx で作り直して COMMIT すると、確定するのは作り直した内容だけ。
#[test]
fn rollback_to_savepoint_then_recreate_in_the_same_transaction() {
    let (core, _g) = new_core("s80-mv-genreuse-t3");
    warm(&core);
    run_tx(
        &core,
        &[
            "BEGIN",
            "SAVEPOINT s",
            "CREATE MATERIALIZED VIEW mv (note) AS SELECT body FROM docs",
            "CREATE UNIQUE INDEX mv_u ON mv (note)",
            "ROLLBACK TO s",
            "CREATE MATERIALIZED VIEW mv AS SELECT body, lang FROM docs WHERE lang = 'en'",
            "COMMIT",
        ],
    );
    expect(
        &core,
        "SELECT body FROM mv",
        t(&["ap", "bp"]),
        t(&["ap", "bp"]),
    );
    assert_eq!(auto_code(&core, "SELECT note FROM mv"), "42703");
    assert_eq!(
        auto_code(&core, "REFRESH MATERIALIZED VIEW CONCURRENTLY mv"),
        "55000"
    );
    auto_ok(&core, "CREATE INDEX mv_u ON mv (body)");
}

/// ROLLBACK TO の後に何も作らず COMMIT しても痕跡は無く、その後に autocommit で作り直した内容だけが出る。
#[test]
fn rollback_to_savepoint_then_commit_and_recreate_in_autocommit() {
    let (core, _g) = new_core("s80-mv-genreuse-t4");
    warm(&core);
    run_tx(
        &core,
        &[
            "BEGIN",
            "SAVEPOINT s",
            "CREATE MATERIALIZED VIEW mv (note, l) AS SELECT body, lang FROM docs",
            "CREATE UNIQUE INDEX mv_u ON mv (note)",
            "ROLLBACK TO s",
            "COMMIT",
        ],
    );
    let gone = observe(&core, "SELECT note FROM mv");
    assert!(gone.iter().all(|o| *o == Err("42P01")), "{gone:?}");
    assert_recreated_content_only(&core);
}
