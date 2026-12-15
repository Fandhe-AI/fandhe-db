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
//!
//! Issue #3704 で残りの形へ広げた。T5 は Tx 内の INSERT の後の CREATE（基底表と matview の世代が両方戻る）、
//! T6 は別テナントを含む注入構成（Tx 内の CREATE は固定の `42501` で拒否されるため、基底表の INSERT と
//! 確定済み matview への索引 DDL の世代で再利用を固定する）、T7 は集計形（行全体で照合する）。
//! T8 は Tx 内の REFRESH の ROLLBACK／`ROLLBACK TO` 後の形（Issue #3703）。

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

/// alice の 2 文脈（Public+Private・Public のみ）を実体化対象に注入した core。alice は private `a1`（ja）と
/// public `ap`（en）、bob は private `b1`・public `bp`、carol は private `c1` を持つ。
fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    new_core_with(label, vec![full("alice"), public_only("alice")])
}

/// 実体化対象の文脈を引数で取る `new_core`（別テナントを含む注入構成の T6 が使う）。
fn new_core_with(label: &str, contexts: Vec<PolicyContext>) -> (EngineCore, CleanupGuard) {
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
        .with_materialization_contexts(contexts);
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

/// 成功を要求して実行する。`CREATE MATERIALIZED VIEW` の後は、commit 後に積まれた他文脈の実体化ジョブを
/// 流しきってから返す（Issue #3944。autocommit の同期範囲は実行者の文脈だけで、他文脈の実体は後続のジョブが書く）。
fn auto_ok(core: &EngineCore, sql: &str) {
    auto_as(core, &full("alice"), sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    if sql.starts_with("CREATE MATERIALIZED VIEW") {
        drain_materialization_jobs(core);
    }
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

/// 全列を含む行の集合（整列済みの文字列）。先頭列だけの `cells` では集計形の件数の列を検査できない。
fn rows(outcome: SqlOutcome, sql: &str) -> Vec<String> {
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

/// 4 つの読み手（alice_full・alice_public・bob・carol）が autocommit で `sql` を読んだ結果。
/// bob・carol の失敗応答の文言に、巻き戻した値・他テナント名が含まれないことも確かめる。
fn observe(core: &EngineCore, sql: &str) -> [Observed; 4] {
    observe_with(core, sql, cells)
}

/// 全列を照合する `observe`。
fn observe_rows(core: &EngineCore, sql: &str) -> [Observed; 4] {
    observe_with(core, sql, rows)
}

fn observe_with(
    core: &EngineCore,
    sql: &str,
    render: fn(SqlOutcome, &str) -> Vec<String>,
) -> [Observed; 4] {
    let readers = [
        full("alice"),
        public_only("alice"),
        full("bob"),
        full("carol"),
    ];
    readers.map(|ctx| match auto_as(core, &ctx, sql) {
        Ok(o) => Ok(render(o, sql)),
        Err(e) => {
            let text = format!("{e} {e:?}");
            for leaked in [
                "a1", "a2", "a3", "a9", "ap", "b1", "bp", "c1", "alice", "bob", "carol",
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

/// 実行者（alice_full）の実体は COMMIT の時点で確定し、他文脈（alice_public）の実体は COMMIT 後のジョブが書く
/// （Issue #3945）。ジョブを流しきってから 4 読み手を照合する。
fn expect(core: &EngineCore, sql: &str, alice_full: Observed, alice_public: Observed) {
    drain_materialization_jobs(core);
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
    // alice の Public のみの文脈は実行者とは別の文脈で、実体は commit 後のジョブが書く（#3943）。
    // 流しきるまでは、現行の世代に旧実体が無い（WITH NO DATA の後）ので固定の 55000。
    assert_eq!(
        observe(&core, "SELECT body FROM mv")[1],
        Err("55000"),
        "the pending context has no old entity yet"
    );
    drain_materialization_jobs(&core);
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

/// 全列の期待値（`Some(Text(..))` の組）。`lang`・`n` のように型の違う列を行ごとに並べる。
fn row(cols: &[&str]) -> String {
    let cells: Vec<String> = cols
        .iter()
        .map(|c| match c.parse::<i64>() {
            Ok(n) => format!("SignedInteger({n})"),
            Err(_) => format!("Text({c:?})"),
        })
        .collect();
    format!("[{}]", cells.join(", "))
}

fn rows_of(list: &[&[&str]]) -> Observed {
    let mut v: Vec<String> = list.iter().map(|r| row(r)).collect();
    v.sort();
    Ok(v)
}

/// 失敗を許す Tx。`stmts` を順に流し、`expected_code` を返した文で止めて ROLLBACK で閉じる。
fn run_tx_until(core: &EngineCore, ctx: &PolicyContext, stmts: &[&str], expected_code: &str) {
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    for sql in stmts {
        if let Err(e) = core.execute_sql_in_txn(ctx, &mut session, &mut txn, sql) {
            assert_eq!(e.wire_code(), expected_code, "{sql}");
            let text = format!("{e} {e:?}");
            for leaked in ["bob", "carol", "a9", "b1", "c1", "mv"] {
                assert!(
                    !text.contains(leaked),
                    "{sql}: error text leaks {leaked}: {text}"
                );
            }
            core.execute_sql_in_txn(ctx, &mut session, &mut txn, "ROLLBACK")
                .expect("rollback closes a failed transaction");
            return;
        }
    }
    panic!("expected {expected_code} from one of {stmts:?}");
}

/// T5: Tx 内の INSERT の後の CREATE を ROLLBACK すると、基底表と matview の世代がどちらも再利用される。
/// 巻き戻した行（a9）は基底表の読み取りにも作り直した matview にも出ない。
#[test]
fn insert_then_create_rolled_back_then_recreated_reads_only_committed_content() {
    let (core, _g) = new_core("s80-mv-genreuse-t5");
    warm(&core);
    let a9 = insert_sql(20, "a9");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    for sql in [
        "BEGIN",
        a9.as_str(),
        "CREATE MATERIALIZED VIEW mv (note, l) AS SELECT body, lang FROM docs",
        "CREATE UNIQUE INDEX mv_u ON mv (note)",
    ] {
        core.execute_sql_in_txn(&full("alice"), &mut session, &mut txn, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    // Tx の中の基底表の読み取りには自分の INSERT が見える。
    let mid = core
        .execute_sql_in_txn(
            &full("alice"),
            &mut session,
            &mut txn,
            "SELECT body FROM docs",
        )
        .expect("read docs in tx");
    assert!(cells(mid, "mid").contains(&"Some(Text(\"a9\"))".to_string()));
    core.execute_sql_in_txn(&full("alice"), &mut session, &mut txn, "ROLLBACK")
        .expect("rollback");

    let gone = observe(&core, "SELECT note FROM mv");
    assert!(gone.iter().all(|o| *o == Err("42P01")), "{gone:?}");
    // 基底表の読み取りは warm と同じ（a9 が出ない）。
    warm(&core);
    assert_recreated_content_only(&core);
}

/// T5 の変形: INSERT の後に SAVEPOINT を置き、CREATE だけを ROLLBACK TO で巻き戻して COMMIT する。
/// a9 は確定し、作り直した matview は a9 を含み、巻き戻した列別名は出ない。
#[test]
fn insert_then_savepoint_create_rolled_back_to_then_committed() {
    let (core, _g) = new_core("s80-mv-genreuse-t5b");
    warm(&core);
    run_tx(
        &core,
        &[
            "BEGIN",
            &insert_sql(20, "a9"),
            "SAVEPOINT s",
            "CREATE MATERIALIZED VIEW mv (note) AS SELECT body FROM docs",
            "CREATE UNIQUE INDEX mv_u ON mv (note)",
            "ROLLBACK TO s",
            "CREATE MATERIALIZED VIEW mv AS SELECT body, lang FROM docs",
            "COMMIT",
        ],
    );
    // 流す前: 実行者は読め、Public のみの文脈はジョブが書くまで未実体化（55000。設計記録 3.6 の表）。
    let before_jobs = observe(&core, "SELECT body FROM mv");
    assert_eq!(before_jobs[1], Err("55000"));
    expect(
        &core,
        "SELECT body FROM mv",
        t(&["a1", "a9", "ap", "bp"]),
        t(&["ap", "bp"]),
    );
    assert_eq!(auto_code(&core, "SELECT note FROM mv"), "42703");
    assert_eq!(
        auto_code(&core, "REFRESH MATERIALIZED VIEW CONCURRENTLY mv"),
        "55000"
    );
}

/// T6: 別テナントを含む注入構成。Tx 内の CREATE は固定の `42501` で拒否される（#3629・書き込み口を取る前）。
/// ROLLBACK の後、基底表の世代の再利用で巻き戻した行が出ず、autocommit の作り直しは各テナントが自分の行だけを読む。
#[test]
fn cross_tenant_injection_rollback_then_recreate_reads_only_each_tenants_rows() {
    let (core, _g) = new_core_with(
        "s80-mv-genreuse-t6",
        vec![
            full("alice"),
            public_only("alice"),
            full("bob"),
            full("carol"),
        ],
    );
    warm(&core);
    run_tx_until(
        &core,
        &full("alice"),
        &[
            "BEGIN",
            &insert_sql(20, "a9"),
            "CREATE MATERIALIZED VIEW mv (note) AS SELECT body FROM docs",
        ],
        "42501",
    );
    warm(&core);
    let gone = observe(&core, "SELECT note FROM mv");
    assert!(gone.iter().all(|o| *o == Err("42P01")), "{gone:?}");

    auto_ok(&core, &insert_sql(10, "a2"));
    auto_ok(
        &core,
        "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs",
    );
    let got = observe(&core, "SELECT body FROM mv");
    assert_eq!(
        got,
        [
            t(&["a1", "a2", "ap", "bp"]),
            t(&["ap", "bp"]),
            t(&["ap", "b1", "bp"]),
            t(&["ap", "bp", "c1"]),
        ]
    );
    assert_eq!(auto_code(&core, "SELECT note FROM mv"), "42703");

    // 確定済み matview への Tx 内の索引 DDL を巻き戻した後も、宣言は残らない（matview の世代の再利用）。
    run_tx(
        &core,
        &["BEGIN", "CREATE UNIQUE INDEX mv_u ON mv (body)", "ROLLBACK"],
    );
    assert_eq!(
        auto_code(&core, "REFRESH MATERIALIZED VIEW CONCURRENTLY mv"),
        "55000"
    );
    auto_ok(&core, &insert_sql(12, "a3"));
    auto_ok(&core, "REFRESH MATERIALIZED VIEW mv");
    let got = observe(&core, "SELECT body FROM mv");
    assert_eq!(
        got,
        [
            t(&["a1", "a2", "a3", "ap", "bp"]),
            t(&["ap", "bp"]),
            t(&["ap", "b1", "bp"]),
            t(&["ap", "bp", "c1"]),
        ]
    );
}

/// T7: 集計形の matview。Tx 内の CREATE を ROLLBACK した後、別の述語で作り直した集計の行全体（件数の列を含む）を照合する。
#[test]
fn aggregate_matview_rolled_back_then_recreated_reads_only_the_new_counts() {
    let (core, _g) = new_core("s80-mv-genreuse-t7");
    warm(&core);
    run_tx(
        &core,
        &[
            "BEGIN",
            "CREATE MATERIALIZED VIEW mv (l, cnt) AS SELECT lang, count(*) AS n FROM docs GROUP BY lang",
            "ROLLBACK",
        ],
    );
    auto_ok(&core, &insert_sql(10, "a2"));
    auto_ok(
        &core,
        "CREATE MATERIALIZED VIEW mv AS SELECT lang, count(*) AS n FROM docs WHERE body <> 'a1' GROUP BY lang",
    );
    let got = observe_rows(&core, "SELECT lang, n FROM mv");
    assert_eq!(
        got,
        [
            rows_of(&[&["en", "2"], &["ja", "1"]]),
            rows_of(&[&["en", "2"]]),
            Err("55000"),
            Err("55000"),
        ]
    );
    assert_eq!(auto_code(&core, "SELECT cnt FROM mv"), "42703");
    let sums = observe_rows(&core, "SELECT sum(n) FROM mv");
    assert_eq!(
        sums[0],
        Ok(vec![
            "[Numeric(Decimal { unscaled: 3, scale: 0 })]".to_string()
        ]),
        "{sums:?}"
    );
    assert_eq!(
        sums[1],
        Ok(vec![
            "[Numeric(Decimal { unscaled: 2, scale: 0 })]".to_string()
        ]),
        "{sums:?}"
    );
}

/// T8: Tx 内の REFRESH を ROLLBACK／`ROLLBACK TO` した後、世代の番号が再利用されても、巻き戻した REFRESH の内容
/// （同じ Tx の INSERT の行 a9・a8）が 4 つの読み手のどれにも現れない。続く autocommit の REFRESH は新しい内容だけを読む。
#[test]
fn refresh_rolled_back_then_reads_only_committed_content() {
    let (core, _g) = new_core("s80-mv-genreuse-t8");
    auto_ok(
        &core,
        "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs",
    );
    let base = (t(&["a1", "ap", "bp"]), t(&["ap", "bp"]));
    expect(&core, "SELECT body FROM mv", base.0.clone(), base.1.clone());

    run_tx(
        &core,
        &[
            "BEGIN",
            &insert_sql(20, "a9"),
            "REFRESH MATERIALIZED VIEW mv",
            "ROLLBACK",
        ],
    );
    expect(&core, "SELECT body FROM mv", base.0.clone(), base.1.clone());
    warm(&core);

    // 巻き戻した番号が再利用される commit の後の REFRESH は、新しい内容だけを読む。
    auto_ok(&core, &insert_sql(10, "a2"));
    auto_ok(&core, "REFRESH MATERIALIZED VIEW mv");
    let now = (t(&["a1", "a2", "ap", "bp"]), t(&["ap", "bp"]));
    expect(&core, "SELECT body FROM mv", now.0.clone(), now.1.clone());

    run_tx(
        &core,
        &[
            "BEGIN",
            &insert_sql(21, "a8"),
            "SAVEPOINT s",
            "REFRESH MATERIALIZED VIEW mv",
            "ROLLBACK TO s",
            "COMMIT",
        ],
    );
    expect(&core, "SELECT body FROM mv", now.0.clone(), now.1.clone());
    auto_ok(&core, "REFRESH MATERIALIZED VIEW mv");
    expect(
        &core,
        "SELECT body FROM mv",
        t(&["a1", "a2", "a8", "ap", "bp"]),
        t(&["ap", "bp"]),
    );
}
