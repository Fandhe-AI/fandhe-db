//! 明示トランザクションの読み取りスナップショットの切り替え（Issue #2403。親 #2396・TASK-333）の
//! 結合テスト。ポインタ: SQL-19・SQL-31（設計記録は `docs/design/explicit-transaction.md` 1a-2）。
//!
//! 確認する契約: (1) writer 取得前の読み取りは `BEGIN` 時点のスナップショットを見て、他セッションの
//! commit で変わらない、(2) writer 取得後の述語評価・読み取りは取得時点の最新の確定状態に自分の
//! 未 commit 変更を加えた状態を見る、(3) テナント境界は変わらない。#2405 の `40001` 判定が入っても
//! 壊れないよう、取得前に読む表（`docs`）と他セッションが書く表（`docs2`）を分ける。
//! 同一スレッドで順に実行し、時間計測に依存しない。

use engine::core::{CopyPlan, EngineCore};
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::legacy_table;
use crate::temp_db;
use legacy_table::LegacyExec as _;
use temp_db::{unique_db_path, CleanupGuard};

fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let sys = ctx("sys");
    ok(&core, &sys, "CREATE TABLE docs (n BIGINT)");
    ok(&core, &sys, "CREATE TABLE docs2 (n BIGINT)");
    (core, guard)
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn ok(core: &EngineCore, ctx: &PolicyContext, sql: &str) -> SqlOutcome {
    let mut session = SessionState::default();
    session.allow_ddl();
    core.execute_sql_in_session_legacy(ctx, &mut session, sql)
        .unwrap_or_else(|e| panic!("{sql} must succeed, got {e:?}"))
}

fn rows(outcome: SqlOutcome) -> Vec<String> {
    match outcome {
        SqlOutcome::Query(r) => {
            let mut v: Vec<String> = r
                .rows
                .iter()
                .map(|row| format!("{:?}", row.cells))
                .collect();
            v.sort();
            v
        }
        other => panic!("expected Query outcome, got {other:?}"),
    }
}

struct Tx<'e> {
    core: &'e EngineCore,
    ctx: PolicyContext,
    session: SessionState,
    txn: SessionTransaction<'e>,
}

impl<'e> Tx<'e> {
    fn new(core: &'e EngineCore, tenant: &str) -> Self {
        Self {
            core,
            ctx: ctx(tenant),
            session: SessionState::default(),
            txn: core.new_session_transaction(),
        }
    }

    fn ok(&mut self, sql: &str) -> SqlOutcome {
        self.core
            .execute_sql_in_txn(&self.ctx, &mut self.session, &mut self.txn, sql)
            .unwrap_or_else(|e| panic!("{sql} must succeed in the transaction, got {e:?}"))
    }

    fn rows(&mut self, sql: &str) -> Vec<String> {
        rows(self.ok(sql))
    }
}

fn seed_docs(core: &EngineCore, tenant: &str) {
    ok(
        core,
        &ctx(tenant),
        "INSERT INTO docs (id, n) VALUES (1, 10), (2, 20), (3, 30) USING OPERATION_ID 'seed'",
    );
}

/// AC1: 取得後の述語形 UPDATE／DELETE は、取得前に他セッションが commit した行を対象に含む。
#[test]
fn predicate_dml_after_writer_acquire_sees_rows_committed_before_acquire() {
    let (core, _g) = new_core("sql31-snap-ac1");
    seed_docs(&core, "tenant-a");
    let mut a = Tx::new(&core, "tenant-a");
    a.ok("BEGIN");
    a.rows("SELECT id FROM docs LIMIT 100");
    ok(
        &core,
        &ctx("tenant-a"),
        "INSERT INTO docs2 (id, n) VALUES (7, 1), (8, 5) USING OPERATION_ID 'b1'",
    );
    a.ok("UPDATE docs2 SET n = 2 WHERE n = 1 USING OPERATION_ID 'a-up'");
    a.ok("DELETE FROM docs2 WHERE n = 5 USING OPERATION_ID 'a-del'");
    a.ok("COMMIT");
    let after = rows(ok(&core, &ctx("tenant-a"), "SELECT id, n FROM docs2"));
    assert_eq!(
        after.len(),
        1,
        "DELETE must have removed the concurrently committed row: {after:?}"
    );
    assert!(
        after[0].contains('2'),
        "UPDATE must have changed n to 2: {after:?}"
    );
}

/// AC1 補足: 取得後の読み取りは取得時点の最新状態と自分の変更を見る。
#[test]
fn reads_after_writer_acquire_see_latest_committed_and_own_writes() {
    let (core, _g) = new_core("sql31-snap-after");
    seed_docs(&core, "tenant-a");
    let mut a = Tx::new(&core, "tenant-a");
    a.ok("BEGIN");
    assert_eq!(a.rows("SELECT id FROM docs LIMIT 100").len(), 3);
    ok(
        &core,
        &ctx("tenant-a"),
        "INSERT INTO docs2 (id, n) VALUES (7, 1) USING OPERATION_ID 'b1'",
    );
    a.ok("INSERT INTO docs (id, n) VALUES (4, 40) USING OPERATION_ID 'a1'");
    assert_eq!(a.rows("SELECT id FROM docs2 LIMIT 100").len(), 1);
    assert_eq!(a.rows("SELECT id FROM docs LIMIT 100").len(), 4);
    a.ok("COMMIT");
}

/// AC2: 取得前の読み取り（Scan・集計・集合演算・カーソル・COPY TO）は他セッションの
/// commit で変わらず、`COMMIT` の後は最新が見える。
#[test]
fn reads_before_writer_acquire_keep_begin_time_snapshot() {
    let (core, _g) = new_core("sql31-snap-before");
    seed_docs(&core, "tenant-a");
    let mut a = Tx::new(&core, "tenant-a");
    a.ok("BEGIN");
    let scan = a.rows("SELECT id, n FROM docs LIMIT 100");
    assert_eq!(scan.len(), 3);

    let other = ctx("tenant-a");
    ok(
        &core,
        &other,
        "INSERT INTO docs (id, n) VALUES (4, 40) USING OPERATION_ID 'b-ins'",
    );
    ok(
        &core,
        &other,
        "UPDATE docs SET n = 99 WHERE id = 1 USING OPERATION_ID 'b-up'",
    );
    ok(
        &core,
        &other,
        "DELETE FROM docs WHERE id = 2 USING OPERATION_ID 'b-del'",
    );

    assert_eq!(a.rows("SELECT id, n FROM docs LIMIT 100"), scan);
    let count = a.rows("SELECT COUNT(*) FROM docs");
    assert!(count[0].contains('3'), "COUNT must stay at 3: {count:?}");
    assert_eq!(
        a.rows("SELECT id FROM docs UNION ALL SELECT id FROM docs2 LIMIT 100")
            .len(),
        3
    );

    a.ok("DECLARE c CURSOR FOR SELECT id, n FROM docs LIMIT 100");
    match a.ok("FETCH 100 FROM c") {
        SqlOutcome::Fetch(r) => assert_eq!(r.rows.len(), 3),
        other => panic!("unexpected {other:?}"),
    }

    let plan = core
        .begin_copy_in_txn(
            &a.ctx,
            &a.session,
            &mut a.txn,
            "COPY (SELECT id, n FROM docs LIMIT 100) TO STDOUT",
        )
        .expect("copy to");
    match plan {
        CopyPlan::To(_, result, _) => assert_eq!(result.rows.len(), 3),
        other => panic!("unexpected {other:?}"),
    }

    a.ok("COMMIT");
    let latest = rows(ok(&core, &other, "SELECT id, n FROM docs LIMIT 100"));
    assert_ne!(latest, scan);
    assert_eq!(latest.len(), 3);
}

/// 同時 DDL: writer 取得前の `DECLARE`・`COPY TO` の検証は `BEGIN` 時点のカタログで解決する。
/// `BEGIN` 後に他セッションが DROP した表は読め（スナップショットに存在する）、`BEGIN` 後に
/// 作られた表は `42P01` になる（実行の読み取り源とカタログの引き先が食い違わない）。
#[test]
fn declare_and_copy_to_validate_against_begin_snapshot_catalog() {
    let (core, _g) = new_core("sql31-snap-ddl");
    let sys = ctx("sys");
    ok(&core, &sys, "CREATE TABLE docs3 (n BIGINT)");
    seed_docs(&core, "tenant-a");
    ok(
        &core,
        &ctx("tenant-a"),
        "INSERT INTO docs3 (id, n) VALUES (1, 10) USING OPERATION_ID 'd3-ins'",
    );
    let mut a = Tx::new(&core, "tenant-a");
    a.ok("BEGIN");

    ok(&core, &sys, "DROP TABLE docs3");
    ok(&core, &sys, "CREATE TABLE docs4 (n BIGINT)");

    a.ok("DECLARE c CURSOR FOR SELECT id, n FROM docs3 LIMIT 100");
    match a.ok("FETCH 100 FROM c") {
        SqlOutcome::Fetch(r) => assert_eq!(r.rows.len(), 1),
        other => panic!("unexpected {other:?}"),
    }
    let plan = core
        .begin_copy_in_txn(
            &a.ctx,
            &a.session,
            &mut a.txn,
            "COPY (SELECT id, n FROM docs3 LIMIT 100) TO STDOUT",
        )
        .expect("copy to of a table dropped after BEGIN");
    match plan {
        CopyPlan::To(_, result, _) => assert_eq!(result.rows.len(), 1),
        other => panic!("unexpected {other:?}"),
    }

    let err = core
        .execute_sql_in_txn(
            &a.ctx,
            &mut a.session,
            &mut a.txn,
            "DECLARE d CURSOR FOR SELECT id, n FROM docs4",
        )
        .expect_err("table created after BEGIN is not in the snapshot");
    assert_eq!(err.wire_code(), "42P01", "{err:?}");
}

/// テナント境界: 取得前の読み取りに他テナントの行は現れず、他テナントの書き込みも待たされない。
#[test]
fn begin_snapshot_reads_do_not_cross_tenants() {
    let (core, _g) = new_core("sql31-snap-tenant");
    seed_docs(&core, "tenant-a");
    ok(
        &core,
        &ctx("tenant-b"),
        "INSERT INTO docs (id, n) VALUES (50, 500) USING OPERATION_ID 'b-seed'",
    );
    let mut a = Tx::new(&core, "tenant-a");
    a.ok("BEGIN");
    let before = a.rows("SELECT id, n FROM docs LIMIT 100");
    assert_eq!(before.len(), 3);
    assert!(before.iter().all(|r| !r.contains("500")));
    ok(
        &core,
        &ctx("tenant-b"),
        "INSERT INTO docs (id, n) VALUES (51, 501) USING OPERATION_ID 'b-more'",
    );
    assert_eq!(a.rows("SELECT id, n FROM docs LIMIT 100"), before);
    a.ok("COMMIT");
}

/// キャッシュ経路: 取得前の SELECT を繰り返しても BEGIN 時点を返し、別セッションは最新を返す。
#[test]
fn begin_snapshot_reads_do_not_poison_or_use_stale_cache() {
    let (core, _g) = new_core("sql31-snap-cache");
    seed_docs(&core, "tenant-a");
    let caller = ctx("tenant-a");
    let q = "SELECT id FROM docs LIMIT 100";
    let mut a = Tx::new(&core, "tenant-a");
    a.ok("BEGIN");
    assert_eq!(a.rows(q).len(), 3);
    assert_eq!(a.rows(q).len(), 3);
    ok(
        &core,
        &caller,
        "INSERT INTO docs (id, n) VALUES (4, 40) USING OPERATION_ID 'b1'",
    );
    assert_eq!(rows(ok(&core, &caller, q)).len(), 4);
    assert_eq!(a.rows(q).len(), 3);
    assert_eq!(rows(ok(&core, &caller, q)).len(), 4);
    a.ok("COMMIT");
}

/// 通常の SELECT のビュー展開も `BEGIN` 時点のカタログで行う（Issue #2403）。`BEGIN` 後に他セッションが
/// `CREATE OR REPLACE VIEW` で述語だけを変えても、writer 取得前の同一トランザクション内の結果は変わらず、
/// BEGIN 後に作られたビューは見えない（`42P01`）。
#[test]
fn plain_select_expands_view_against_begin_snapshot_catalog() {
    let (core, _g) = new_core("sql31-snap-view");
    let sys = ctx("sys");
    ok(&core, &sys, "CREATE TABLE tagged (tag TEXT)");
    ok(
        &core,
        &ctx("tenant-a"),
        "INSERT INTO tagged (id, tag) VALUES (1, 'a'), (2, 'b'), (3, 'c') USING OPERATION_ID 'tg'",
    );
    ok(
        &core,
        &sys,
        "CREATE VIEW docs_v AS SELECT id FROM tagged WHERE tag = 'a'",
    );
    let before = rows(ok(&core, &ctx("tenant-a"), "SELECT id FROM docs_v"));
    assert_eq!(before.len(), 1);
    let mut a = Tx::new(&core, "tenant-a");
    a.ok("BEGIN");

    ok(
        &core,
        &sys,
        "CREATE OR REPLACE VIEW docs_v AS SELECT id FROM tagged WHERE tag = 'b'",
    );
    ok(
        &core,
        &sys,
        "CREATE VIEW docs_v2 AS SELECT id FROM tagged WHERE tag = 'c'",
    );

    assert_eq!(a.rows("SELECT id FROM docs_v LIMIT 100"), before);
    let err = core
        .execute_sql_in_txn(&a.ctx, &mut a.session, &mut a.txn, "SELECT id FROM docs_v2")
        .expect_err("view created after BEGIN is not in the snapshot");
    assert_eq!(err.wire_code(), "42P01", "{err:?}");
}

/// PL/pgSQL 本体内の SELECT も `BEGIN` 時点のカタログでビューを展開する（Issue #2403）。`BEGIN` 後に
/// 他セッションが述語を変えても、関数内 SELECT は直接 SELECT と同じ結果（旧定義 × 旧行）になる。
/// 文が使ったビューの定義が変わっていれば `40001` を返し、Tx を再実行すれば変わった後の定義で動く（Issue #4675）。
#[test]
fn plpgsql_body_select_expands_view_against_begin_snapshot_catalog() {
    let (core, _g) = new_core("sql31-snap-plpgsql-view");
    let sys = ctx("sys");
    ok(&core, &sys, "CREATE TABLE tagged (tag TEXT)");
    ok(
        &core,
        &ctx("tenant-a"),
        "INSERT INTO tagged (id, tag) VALUES (1, 'a'), (2, 'b'), (3, 'b') USING OPERATION_ID 'tg'",
    );
    ok(
        &core,
        &sys,
        "CREATE VIEW docs_v AS SELECT id FROM tagged WHERE tag = 'a'",
    );
    ok(&core, &sys, "CREATE TABLE probe (n BIGINT)");
    let mut a = Tx::new(&core, "tenant-a");
    a.ok("BEGIN");

    ok(
        &core,
        &sys,
        "CREATE OR REPLACE VIEW docs_v AS SELECT id FROM tagged WHERE tag = 'b'",
    );

    // 本体の SELECT の結果は、`DO` の中で件数を照合して確かめる（本体内の読み取りは writer 取得前）。
    // `BEGIN` 時点の旧定義（tag = 'a'）× 旧行 = 1 行。新定義 × 旧行なら 2 行になり、例外で失敗する。
    a.ok(
        "DO $$ DECLARE c bigint; BEGIN SELECT count(*) INTO c FROM docs_v; \
         IF c <> 1 THEN RAISE EXCEPTION 'unexpected row count %', c; END IF; END $$",
    );
    a.ok("COMMIT");

    // 文が使ったビューの定義が変わっていれば `40001` を返す（Issue #4675）。
    let writing = "DO $$ DECLARE c bigint; BEGIN SELECT count(*) INTO c FROM docs_v; \
                   INSERT INTO probe (id, n) VALUES (1, c); END $$";
    let mut b = Tx::new(&core, "tenant-a");
    b.ok("BEGIN");
    ok(
        &core,
        &sys,
        "CREATE OR REPLACE VIEW docs_v AS SELECT id FROM tagged WHERE tag = 'a'",
    );
    let err = core
        .execute_sql_in_txn(&b.ctx, &mut b.session, &mut b.txn, writing)
        .expect_err("the view definition used by the body has changed");
    assert_eq!(err.wire_code(), "40001", "{err:?}");
    b.ok("ROLLBACK");
    // 読み取りと書き込みを別々の文に分けた Tx は成功する。
    let mut c = Tx::new(&core, "tenant-a");
    c.ok("BEGIN");
    ok(
        &core,
        &sys,
        "CREATE OR REPLACE VIEW docs_v AS SELECT id FROM tagged WHERE tag = 'b'",
    );
    c.ok("SELECT count(*) FROM docs_v");
    c.ok("INSERT INTO probe (id, n) VALUES (2, 0)");
    c.ok("COMMIT");
    ok(
        &core,
        &sys,
        "CREATE OR REPLACE VIEW docs_v AS SELECT id FROM tagged WHERE tag = 'a'",
    );
    // Tx を再実行すれば、変わった後の定義で動く。
    b.ok("BEGIN");
    b.ok(writing);
    b.ok("COMMIT");
    let probe = rows(ok(
        &core,
        &ctx("tenant-a"),
        "SELECT n FROM probe WHERE id = 1",
    ));
    assert_eq!(probe.len(), 1, "{probe:?}");
    assert!(
        probe[0].contains("1") && !probe[0].contains("2"),
        "{probe:?}"
    );
}

/// 拡張クエリの Bind も `BEGIN` 時点のカタログでビューを展開する（Issue #2403）。Parse が `BEGIN` 後の
/// 最新カタログで行われても、`bind_prepared_in_txn` は簡易クエリ経路と同じ結果になる。
#[test]
fn extended_bind_expands_view_against_begin_snapshot_catalog() {
    let (core, _g) = new_core("sql31-snap-ext");
    let sys = ctx("sys");
    ok(&core, &sys, "CREATE TABLE tagged (tag TEXT)");
    ok(
        &core,
        &ctx("tenant-a"),
        "INSERT INTO tagged (id, tag) VALUES (1, 'a'), (2, 'b') USING OPERATION_ID 'tg'",
    );
    ok(
        &core,
        &sys,
        "CREATE VIEW docs_v AS SELECT id FROM tagged WHERE tag = 'a'",
    );
    let mut a = Tx::new(&core, "tenant-a");
    let simple_before = rows(ok(&core, &ctx("tenant-a"), "SELECT id FROM docs_v"));
    a.ok("BEGIN");
    ok(
        &core,
        &sys,
        "CREATE OR REPLACE VIEW docs_v AS SELECT id FROM tagged WHERE tag = 'b'",
    );
    let prepared = core
        .parse_sql_prepared("SELECT id FROM docs_v LIMIT 100")
        .expect("prepare");
    let bound = core
        .bind_prepared_in_txn(&a.session, &a.txn, &prepared, &[])
        .expect("bind");
    let out = core
        .execute_parsed_in_txn(&a.ctx, &mut a.session, &mut a.txn, &bound)
        .expect("execute");
    assert_eq!(rows(out), simple_before);
}

/// `EXPLAIN` は writer 取得前でも最新の確定カタログで実行されるため、検証も最新カタログで行う
/// （`BEGIN` 後に作られた表でも `42P01` にならない。Issue #2403）。
#[test]
fn explain_validates_against_latest_catalog_not_begin_snapshot() {
    let (core, _g) = new_core("sql31-snap-explain");
    let sys = ctx("sys");
    let mut a = Tx::new(&core, "tenant-a");
    a.ok("BEGIN");
    ok(&core, &sys, "CREATE TABLE late_t (n BIGINT)");
    a.ok("EXPLAIN SELECT id FROM late_t");
}

/// 拡張クエリの Describe も `BEGIN` 時点のカタログで結果列を決める（Issue #2403）。BEGIN 後に別セッションが
/// 列型を変えても、Describe の列と Bind 後の Describe・Execute の列が一致する（`ResultTypeChanged` にならない）。
/// パラメータ付き（`describe_prepared_in_txn`）と、Bind 済みの文（`describe_parsed_in_txn`）の両方を確かめる。
#[test]
fn extended_describe_uses_begin_snapshot_column_types() {
    let (core, _g) = new_core("sql31-snap-describe");
    let sys = ctx("sys");
    ok(&core, &sys, "CREATE TABLE typed (qty BIGINT)");
    ok(
        &core,
        &ctx("tenant-a"),
        "INSERT INTO typed (id, qty) VALUES (1, 5) USING OPERATION_ID 'dt'",
    );
    let mut a = Tx::new(&core, "tenant-a");
    a.ok("BEGIN");
    // 別セッションが列型を変更して commit する（A の読み取りは writer 取得前）。
    ok(&core, &sys, "ALTER TABLE typed ALTER COLUMN qty TYPE TEXT");

    // パラメータなし: Parse（最新カタログ）→ Bind（BEGIN 時点で再検証）→ Describe → Execute。
    let prepared = core
        .parse_sql_prepared("SELECT qty FROM typed LIMIT 100")
        .expect("prepare");
    let bound = core
        .bind_prepared_in_txn(&a.session, &a.txn, &prepared, &[])
        .expect("bind");
    let described = core
        .describe_parsed_in_txn(&a.session, &a.txn, &bound)
        .expect("describe")
        .expect("columns");
    let SqlOutcome::Query(result) = core
        .execute_parsed_in_txn(&a.ctx, &mut a.session, &mut a.txn, &bound)
        .expect("execute")
    else {
        panic!("expected Query outcome");
    };
    assert_eq!(
        format!("{described:?}"),
        format!("{:?}", result.columns),
        "Describe の列は Execute の列（BEGIN 時点の BIGINT）と一致する"
    );
    assert!(format!("{described:?}").contains("BigInt"), "{described:?}");

    // パラメータ付き: 文の Describe（'S'）・Bind 後の Describe・Execute がすべて同じ列型になる。
    let prepared = core
        .parse_sql_prepared("SELECT qty FROM typed WHERE qty = $1 LIMIT 100")
        .expect("prepare with param");
    let stmt_cols = core
        .describe_prepared_in_txn(&a.session, &a.txn, &prepared)
        .expect("describe prepared")
        .expect("columns");
    let bound = core
        .bind_prepared_in_txn(&a.session, &a.txn, &prepared, &[Some(b"5".to_vec())])
        .expect("bind with param");
    let portal_cols = core
        .describe_parsed_in_txn(&a.session, &a.txn, &bound)
        .expect("describe bound")
        .expect("columns");
    let SqlOutcome::Query(result) = core
        .execute_parsed_in_txn(&a.ctx, &mut a.session, &mut a.txn, &bound)
        .expect("execute with param")
    else {
        panic!("expected Query outcome");
    };
    assert_eq!(result.rows.len(), 1);
    assert_eq!(format!("{stmt_cols:?}"), format!("{:?}", result.columns));
    assert_eq!(format!("{portal_cols:?}"), format!("{:?}", result.columns));
    a.ok("COMMIT");
}

/// 拡張クエリの文 Describe・Bind 後の portal Describe・Execute の結果列が一致することを確かめる
/// （Issue #2403）。`params` が空でなければ `$n` つきの文として扱う。
fn assert_extended_columns_agree(a: &mut Tx<'_>, sql: &str, params: &[Option<Vec<u8>>]) {
    let core = a.core;
    let prepared = core
        .parse_sql_prepared(sql)
        .unwrap_or_else(|e| panic!("prepare {sql}: {e:?}"));
    let stmt_cols = core
        .describe_prepared_in_txn(&a.session, &a.txn, &prepared)
        .unwrap_or_else(|e| panic!("describe statement {sql}: {e:?}"))
        .expect("columns");
    let bound = core
        .bind_prepared_in_txn(&a.session, &a.txn, &prepared, params)
        .unwrap_or_else(|e| panic!("bind {sql}: {e:?}"));
    let portal_cols = core
        .describe_parsed_in_txn(&a.session, &a.txn, &bound)
        .unwrap_or_else(|e| panic!("describe portal {sql}: {e:?}"))
        .expect("columns");
    let SqlOutcome::Query(result) = core
        .execute_parsed_in_txn(&a.ctx, &mut a.session, &mut a.txn, &bound)
        .unwrap_or_else(|e| panic!("execute {sql}: {e:?}"))
    else {
        panic!("expected Query outcome for {sql}");
    };
    let executed = format!("{:?}", result.columns);
    assert!(executed.contains("BigInt"), "{sql}: {executed}");
    assert_eq!(
        format!("{stmt_cols:?}"),
        executed,
        "statement describe: {sql}"
    );
    assert_eq!(
        format!("{portal_cols:?}"),
        executed,
        "portal describe: {sql}"
    );
}

fn typed_core(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    let sys = ctx("sys");
    ok(&core, &sys, "CREATE TABLE typed (k BIGINT, qty BIGINT)");
    ok(
        &core,
        &ctx("tenant-a"),
        "INSERT INTO typed (id, k, qty) VALUES (1, 1, 5) USING OPERATION_ID 'dt'",
    );
    ok(
        &core,
        &ctx("tenant-a"),
        "INSERT INTO docs (id, n) VALUES (1, 7) USING OPERATION_ID 'dd'",
    );
    (core, g)
}

/// CTE 入力つき JOIN の Describe（`describe_cte_slot`。WITH 文は `$n` 非対応のためパラメータなしのみ）も `BEGIN` 時点のカタログで基底表の列型を決める。
#[test]
fn extended_describe_cte_join_uses_begin_snapshot() {
    let (core, _g) = typed_core("sql31-snap-describe-cte");
    let mut a = Tx::new(&core, "tenant-a");
    a.ok("BEGIN");
    ok(
        &core,
        &ctx("sys"),
        "ALTER TABLE typed ALTER COLUMN qty TYPE TEXT",
    );
    let sql = "WITH c AS (SELECT id, qty FROM typed) \
               SELECT c.qty FROM c JOIN docs d ON c.id = d.id LIMIT 100";
    assert_extended_columns_agree(&mut a, sql, &[]);
    a.ok("COMMIT");
}

/// `WITH RECURSIVE` の Describe と Execute 前の静的検証も `BEGIN` 時点のカタログで基底表を引く。
#[test]
fn extended_describe_recursive_cte_uses_begin_snapshot() {
    let (core, _g) = typed_core("sql31-snap-describe-rec");
    let mut a = Tx::new(&core, "tenant-a");
    a.ok("BEGIN");
    ok(
        &core,
        &ctx("sys"),
        "ALTER TABLE typed ALTER COLUMN qty TYPE TEXT",
    );
    let sql = "WITH RECURSIVE t(k, qty) AS (SELECT k, qty FROM typed \
               UNION ALL SELECT k + 1, qty FROM t WHERE k < 3) SELECT qty FROM t LIMIT 100";
    assert_extended_columns_agree(&mut a, sql, &[]);
    a.ok("COMMIT");
}

/// 文の Describe は、Parse 時（最新カタログ）に展開したビューではなく `BEGIN` 時点の定義で再展開した文から
/// 列を導く（ビューの参照先が BEGIN 後に別の型の表へ置き換わっても Bind・Execute と一致する）。
#[test]
fn extended_describe_reexpands_view_against_begin_snapshot() {
    let (core, _g) = typed_core("sql31-snap-describe-view");
    let sys = ctx("sys");
    ok(&core, &sys, "CREATE TABLE typed2 (qty TEXT)");
    ok(&core, &sys, "CREATE VIEW v_t AS SELECT qty FROM typed");
    let mut a = Tx::new(&core, "tenant-a");
    a.ok("BEGIN");
    ok(&core, &sys, "DROP VIEW v_t");
    ok(&core, &sys, "CREATE VIEW v_t AS SELECT qty FROM typed2");
    assert_extended_columns_agree(&mut a, "SELECT qty FROM v_t LIMIT 100", &[]);
    assert_extended_columns_agree(
        &mut a,
        "SELECT qty FROM v_t WHERE qty = $1 LIMIT 100",
        &[Some(b"5".to_vec())],
    );
    a.ok("COMMIT");
}

/// `FETCH` の結果行を、先頭列（id）を含む表示文字列の整列済み一覧で返す。
fn fetch_rows(a: &mut Tx<'_>, sql: &str) -> Vec<String> {
    match a.ok(sql) {
        SqlOutcome::Fetch(r) => {
            let mut v: Vec<String> = r
                .rows
                .iter()
                .map(|row| format!("{:?}", row.cells))
                .collect();
            v.sort();
            v
        }
        other => panic!("expected Fetch outcome for {sql}, got {other:?}"),
    }
}

/// WIRE-15・SQL-19・SQL-31: writer 取得後に宣言したカーソルは
/// 取得時点の最新の確定状態に自分の未 commit 変更を加えた行集合で確定し、他テナントの行は入らない。
#[test]
fn cursor_declared_after_writer_acquire_sees_acquire_time_snapshot_and_own_writes() {
    let (core, _g) = new_core("sql31-cur-after");
    seed_docs(&core, "tenant-a");
    let mut a = Tx::new(&core, "tenant-a");
    a.ok("BEGIN");
    ok(
        &core,
        &ctx("tenant-a"),
        "INSERT INTO docs2 (id, n) VALUES (7, 1) USING OPERATION_ID 'b-a'",
    );
    ok(
        &core,
        &ctx("tenant-b"),
        "INSERT INTO docs2 (id, n) VALUES (8, 1) USING OPERATION_ID 'b-b'",
    );
    a.ok("INSERT INTO docs (id, n) VALUES (4, 40) USING OPERATION_ID 'a-w'");
    a.ok("DECLARE c2 CURSOR FOR SELECT id FROM docs2 LIMIT 100");
    let c2 = fetch_rows(&mut a, "FETCH 100 FROM c2");
    assert_eq!(c2.len(), 1, "own-tenant commit only: {c2:?}");
    assert!(c2[0].contains('7'), "must see tenant-a row 7: {c2:?}");
    a.ok("DECLARE c3 CURSOR FOR SELECT id FROM docs LIMIT 100");
    assert_eq!(fetch_rows(&mut a, "FETCH 100 FROM c3").len(), 4);
    a.ok("COMMIT");
}

/// WIRE-15・SQL-19・SQL-31・Issue #2411: writer 取得前に宣言したカーソルは取得の後も `BEGIN` 時点の
/// 行集合のまま払い出され、同じトランザクションの取得後に宣言したカーソルは取得時点の状態を見る。
#[test]
fn cursor_declared_before_writer_acquire_keeps_begin_snapshot_after_acquire() {
    let (core, _g) = new_core("sql31-cur-before");
    seed_docs(&core, "tenant-a");
    let mut a = Tx::new(&core, "tenant-a");
    a.ok("BEGIN");
    a.ok("DECLARE c1 CURSOR FOR SELECT id, n FROM docs LIMIT 100");
    assert_eq!(fetch_rows(&mut a, "FETCH 1 FROM c1").len(), 1);
    ok(
        &core,
        &ctx("tenant-a"),
        "INSERT INTO docs2 (id, n) VALUES (7, 1) USING OPERATION_ID 'b1'",
    );
    a.ok("INSERT INTO docs (id, n) VALUES (4, 40) USING OPERATION_ID 'a-w'");
    let rest = fetch_rows(&mut a, "FETCH 100 FROM c1");
    assert_eq!(
        rest.len(),
        2,
        "BEGIN-time snapshot has 3 rows in total: {rest:?}"
    );
    assert!(
        rest.iter().all(|r| !r.contains("40")),
        "own insert must not leak into an earlier cursor: {rest:?}"
    );
    a.ok("DECLARE c2 CURSOR FOR SELECT id FROM docs2 LIMIT 100");
    assert_eq!(fetch_rows(&mut a, "FETCH 100 FROM c2").len(), 1);
    a.ok("COMMIT");
}

/// WIRE-15・SQL-19・SQL-31・Issue #2411: 書き込みを伴わない writer 取得（`LOCK TABLE`）の後に
/// 宣言したカーソルも、取得時点の最新の確定状態を見る（dirty なしの読み取り源）。
#[test]
fn cursor_declared_after_lock_table_sees_acquire_time_snapshot() {
    let (core, _g) = new_core("sql31-cur-lock");
    seed_docs(&core, "tenant-a");
    let mut a = Tx::new(&core, "tenant-a");
    a.ok("BEGIN");
    ok(
        &core,
        &ctx("tenant-a"),
        "INSERT INTO docs (id, n) VALUES (9, 90) USING OPERATION_ID 'b1'",
    );
    a.ok("LOCK TABLE docs2");
    a.ok("DECLARE c CURSOR FOR SELECT id FROM docs LIMIT 100");
    assert_eq!(fetch_rows(&mut a, "FETCH 100 FROM c").len(), 4);
    a.ok("COMMIT");
}
