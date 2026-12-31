//! 変更ログのオラクル試験の場面集（D1 の層 3・RECOVER-14 のポインタ。Issue #3069）。
//!
//! 変更ログを有効にした `EngineCore`／`Storage` に SQL と公開 API の書き込みを広く流す。
//! 各 commit のレコードは `CaptureSession::prepare` の中で `table_image::capture` の実差分と突き合わせ
//! 済み（不一致は panic。`oracle::verify_record`）。さらに本ファイルの [`finish`] が、有効化した時点の
//! 全表の内容へ、記録されたレコードを LSN 順にすべて適用した結果が最終状態と一致すること
//! （符号化・LSN の連鎖・正規化を通した再生の検証）と、レコードの数が世代の進みと一致すること
//! （commit の取りこぼしがない）を確かめる。刈り込み（#2167）を挟む場面では、刈り込まれた区間を
//! ベースのスナップショットで補う [`finish_from`] を使う（Issue #3095）。

use super::oracle::{self, Model};
use super::{decode_record, ChangeRecord, CHANGE_LOG_TABLE};
use crate::core::EngineCore;
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::mode::SessionState;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use redb::{ReadableDatabase, ReadableTable};

struct Scenario {
    path: std::path::PathBuf,
    _guard: CleanupGuard,
    start: Model,
    start_gen: u64,
}

fn dump(storage: &Storage) -> Model {
    let txn = storage.db.begin_write().expect("begin_write");
    let model = oracle::dump_writer(&txn).expect("dump");
    txn.abort().expect("abort");
    model
}

fn records(storage: &Storage) -> Vec<ChangeRecord> {
    let read = storage.db.begin_read().expect("read");
    let table = match read.open_table(CHANGE_LOG_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Vec::new(),
        Err(e) => panic!("open change_log: {e}"),
    };
    table
        .iter()
        .expect("iter")
        .map(|e| {
            let (_, v) = e.expect("entry");
            decode_record(v.value(), usize::MAX).expect("decode")
        })
        .collect()
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("tenant")
}

/// 変更ログを有効にした `Storage` を開く（`prepare` を通すと oracle が各 commit を検証する）。
fn begin(label: &str) -> (Scenario, Storage) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let mut storage = Storage::open(&path).expect("open");
    storage.enable_change_log().expect("enable");
    let start = dump(&storage);
    let start_gen = storage.current_generation().expect("generation");
    (
        Scenario {
            path,
            _guard: guard,
            start,
            start_gen,
        },
        storage,
    )
}

/// 場面の後始末。再度開いて、レコードの数・連鎖・再生結果を検証する。
fn finish(s: Scenario) -> usize {
    let storage = Storage::open(&s.path).expect("reopen");
    let recs = records(&storage);
    let gen_now = storage.current_generation().expect("generation");
    let lsns: Vec<u64> = recs.iter().map(|r| r.header.lsn).collect();
    assert_eq!(
        u64::try_from(recs.len()).expect("len"),
        gen_now - s.start_gen,
        "one record per generation step: start={} now={gen_now} lsns={lsns:?}",
        s.start_gen
    );
    let replayed = oracle::replay(s.start.clone(), s.start_gen, &recs).expect("replay");
    let actual = dump(&storage);
    if let Some(diff) = oracle::diff_models(&actual, &replayed) {
        panic!("replay differs from the final state: {diff}");
    }
    recs.len()
}

/// LSN B 時点のベース（全表の内容）と B を返す。刈り込み後の再生で、刈り込まれた区間の代わりになる。
fn base_point(storage: &Storage) -> (Model, u64) {
    (
        dump(storage),
        storage.current_generation().expect("generation"),
    )
}

/// 刈り込み後の場面の後始末。再度開いて、ベース以後のレコードだけを再生して実表と突き合わせ、
/// 適用したレコード数を返す（場面が空振りでないことの確認用）。
fn finish_from(s: Scenario, base: Model, base_lsn: u64) -> usize {
    let storage = Storage::open(&s.path).expect("reopen");
    oracle::verify_log_replay_from(&storage, base, base_lsn).expect("replay from base");
    records(&storage)
        .iter()
        .filter(|r| r.header.lsn > base_lsn)
        .count()
}

/// `change_log` 表に残っている行の LSN。
fn row_lsns(storage: &Storage) -> Vec<u64> {
    records(storage).iter().map(|r| r.header.lsn).collect()
}

/// 書き出し先に使える（他者が書けない）一時ディレクトリ。umask に依らず 0755 にする。
fn private_dir(label: &str) -> crate::test_util::temp_db::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let d = crate::test_util::temp_db::TempDir::new(label);
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o755)).expect("chmod");
    d
}

/// SQL を 1 文ずつ流す。すべて成功しなければならない（vacuous な場面にしない）。
fn run_sql(core: &EngineCore, tenant: &str, session: &mut SessionState, steps: &[&str]) {
    let c = ctx(tenant);
    // 明示トランザクションを含む場面だけセッションのトランザクション入口を使う（トリガーなど一部の
    // 文は明示トランザクションの外の入口でだけ実行できる）。
    let explicit = steps.iter().any(|s| s.eq_ignore_ascii_case("BEGIN"));
    let mut txn = core.new_session_transaction();
    for sql in steps {
        let result = if explicit {
            core.execute_sql_in_txn(&c, session, &mut txn, sql)
        } else {
            core.execute_sql_in_session(&c, session, sql)
        };
        result.unwrap_or_else(|e| panic!("{sql}: {:?}", e.wire_code()));
    }
}

fn scenario(label: &str, tenant: &str, steps: &[&str]) -> usize {
    scenario_with(label, |core| {
        let mut session = SessionState::default();
        session.allow_ddl();
        run_sql(core, tenant, &mut session, steps);
    })
}

/// 任意の本体（複数のセッション・テナントを使う場面）を流して検証する。
fn scenario_with(label: &str, body: impl FnOnce(&EngineCore)) -> usize {
    let (s, storage) = begin(label);
    {
        let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
        body(&core);
    }
    finish(s)
}

#[test]
fn ddl_and_dml_lifecycle() {
    let n = scenario(
        "oracle-ddl-dml",
        "tenant-a",
        &[
            "CREATE TABLE ev (id BIGINT PRIMARY KEY, embedding VECTOR(2), note TEXT, n INTEGER)",
            "INSERT INTO ev (id, embedding, note, n) VALUES (1, '[0.1,0.2]', 'a', 1), (2, '[0.3,0.4]', 'b', 2), (3, '[0.5,0.6]', 'c', 3)",
            "UPDATE ev SET note = 'z', n = n + 10 WHERE id = 2",
            "DELETE FROM ev WHERE id = 1",
            "INSERT INTO ev (id, embedding, note, n) VALUES (3, '[0.7,0.8]', 'dup', 9) ON CONFLICT (id) DO UPDATE SET note = EXCLUDED.note",
            "ALTER TABLE ev ADD COLUMN extra TEXT",
            "UPDATE ev SET extra = 'x'",
            "ALTER TABLE ev RENAME COLUMN extra TO extra2",
            "ALTER TABLE ev ALTER COLUMN n TYPE BIGINT",
            "CREATE INDEX ev_note ON ev (note)",
            "CREATE UNIQUE INDEX ev_n ON ev (n)",
            "INSERT INTO ev (id, embedding, note, n) VALUES (10, '[0.1,0.1]', 'q', 100)",
            "DROP INDEX ev_note",
            "ALTER TABLE ev RENAME TO ev2",
            "UPDATE ev2 SET note = 'renamed' WHERE id = 10",
            "ALTER TABLE ev2 RENAME TO ev",
            "TRUNCATE ev",
            "INSERT INTO ev (id, embedding, note, n) VALUES (1, '[0.1,0.2]', 'again', 1)",
            "DROP TABLE ev",
            "CREATE TABLE ev (id BIGINT PRIMARY KEY, embedding VECTOR(3))",
            "INSERT INTO ev (id, embedding) VALUES (1, '[0.1,0.2,0.3]')",
            "DROP TABLE ev",
        ],
    );
    assert!(n >= 15, "records: {n}");
}

/// 一意キーの列の改名（永続一意索引のマーカーの付け替え）と、その `ROLLBACK TO` を記録から再現できる。
#[test]
fn renaming_unique_key_columns_is_replayed() {
    let n = scenario(
        "oracle-rename-unique",
        "tenant-a",
        &[
            "CREATE TABLE uq (id BIGINT PRIMARY KEY, a INTEGER, b TEXT, UNIQUE (a, b))",
            "CREATE UNIQUE INDEX uq_expr ON uq ((lower(b))) WHERE a > 0",
            "INSERT INTO uq (id, a, b) VALUES (1, 1, 'x'), (2, 2, 'y')",
            "ALTER TABLE uq RENAME COLUMN a TO a2",
            "INSERT INTO uq (id, a2, b) VALUES (3, 3, 'z')",
            "BEGIN",
            "INSERT INTO uq (id, a2, b) VALUES (4, 4, 'w')",
            "SAVEPOINT s",
            "ALTER TABLE uq RENAME COLUMN b TO b2",
            "INSERT INTO uq (id, a2, b2) VALUES (5, 5, 'v')",
            "ROLLBACK TO s",
            "ALTER TABLE uq RENAME COLUMN id TO id2",
            "INSERT INTO uq (id2, a2, b) VALUES (5, 5, 'v')",
            "COMMIT",
            "DELETE FROM uq WHERE id2 = 1",
        ],
    );
    assert!(n >= 7, "records: {n}");
}

/// 大きい一意キー索引の分割した作り直しの commit（表の世代を進めない）も、1 件ずつ記録から再現できる。
#[test]
fn a_split_unique_index_rebuild_is_replayed() {
    let mut steps = vec!["CREATE TABLE uq (id BIGINT PRIMARY KEY, a INTEGER)".to_string()];
    for batch in 0..5 {
        let rows: Vec<String> = (batch * 1000 + 1..=(batch + 1) * 1000)
            .map(|i| format!("({i}, {i})"))
            .collect();
        steps.push(format!("INSERT INTO uq (id, a) VALUES {}", rows.join(", ")));
    }
    for sql in [
        "ALTER TABLE uq ADD CONSTRAINT uq_a UNIQUE (a)",
        "INSERT INTO uq (id, a) VALUES (6000, 6000)",
        "DELETE FROM uq WHERE id = 1",
        "INSERT INTO uq (id, a) VALUES (6001, 1)",
    ] {
        steps.push(sql.to_string());
    }
    let steps: Vec<&str> = steps.iter().map(String::as_str).collect();
    let n = scenario("oracle-split-rebuild", "tenant-a", &steps);
    // 文ごとの 10 件に、作り直しの 2 件（4,096 行と残り）が加わる。
    assert_eq!(n, 12);
}

#[test]
fn views_and_materialized_views() {
    scenario(
        "oracle-views",
        "tenant-a",
        &[
            "CREATE TABLE docs (id BIGINT PRIMARY KEY, body TEXT, embedding VECTOR(2))",
            "INSERT INTO docs (id, body, embedding) VALUES (1, 'one', '[0.1,0.2]'), (2, 'two', '[0.3,0.4]')",
            "CREATE VIEW v_docs AS SELECT id, body FROM docs",
            "CREATE MATERIALIZED VIEW mv AS SELECT id, body FROM docs",
            "INSERT INTO docs (id, body, embedding) VALUES (3, 'three', '[0.5,0.6]')",
            "REFRESH MATERIALIZED VIEW mv",
            "DELETE FROM docs WHERE id = 1",
            "REFRESH MATERIALIZED VIEW mv",
            "DROP MATERIALIZED VIEW mv",
            "DROP VIEW v_docs",
            "CREATE MATERIALIZED VIEW mv AS SELECT id FROM docs",
            "DROP MATERIALIZED VIEW mv",
            "CREATE MATERIALIZED VIEW mv3 AS SELECT id FROM docs WITH NO DATA",
            "REFRESH MATERIALIZED VIEW mv3",
            "DROP MATERIALIZED VIEW mv3",
        ],
    );
}

/// 文脈ごとの実体の台帳（`matview_generation_entities`）の件数。
fn matview_entities(storage: &Storage) -> usize {
    let rt = storage.db.begin_read().expect("read");
    let def: redb::TableDefinition<(&str, &[u8]), &[u8]> =
        redb::TableDefinition::new("matview_generation_entities");
    match rt.open_table(def) {
        Ok(t) => t.iter().expect("iter").count(),
        Err(_) => 0,
    }
}

/// 掃除要求の件数。
fn cleanup_request_count(storage: &Storage) -> usize {
    let rt = storage.db.begin_read().expect("read");
    crate::catalog::materialized::cleanup_requests::list_cleanup_requests_page_in(&rt, None, 256)
        .expect("list")
        .entries
        .len()
}

/// 掃除ジョブ（掃除要求の消化）と起動時の掃除の後に、変更ログの欠落が無い（TABLE-42。Issue #4413）。
/// 世代 1 つにつきレコード 1 件の連鎖と、再生結果と実表の一致を `finish` が検査する。
#[test]
fn matview_cleanup_and_startup_sweep_leave_no_gap_in_the_change_log() {
    const MV: &str = "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs";
    fn run1(core: &EngineCore, tenant: &str, sql: &str) {
        let mut session = SessionState::default();
        session.allow_ddl();
        core.execute_sql_in_session(&ctx(tenant), &mut session, sql)
            .unwrap_or_else(|e| panic!("{sql}: {:?}", e.wire_code()));
    }
    let (s, storage) = begin("oracle-mv-cleanup");

    // 1 回目の起動: 3 テナントを注入し、旧世代の掃除要求を作って掃除ジョブで消化する。
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_materialization_contexts(["alice", "bob", "carol"].map(ctx).to_vec());
    run1(
        &core,
        "alice",
        "CREATE TABLE docs (id BIGINT PRIMARY KEY, body TEXT)",
    );
    for (i, t) in ["alice", "bob", "carol"].iter().enumerate() {
        run1(
            &core,
            t,
            &format!("INSERT INTO docs (id, body) VALUES ({}, '{t}-old')", i + 1),
        );
    }
    run1(&core, "alice", MV);
    core.drain_materialization_jobs_for_test(10_000);
    run1(&core, "alice", "DROP MATERIALIZED VIEW mv");
    run1(
        &core,
        "alice",
        "UPDATE docs SET body = 'alice-new' WHERE id = 1",
    );
    run1(&core, "alice", MV);
    core.drain_materialization_jobs_for_test(10_000);
    let storage = core.storage_for_test();
    assert_eq!(
        cleanup_request_count(storage),
        1,
        "an old generation is pending"
    );
    let before = records(storage).len();
    core.set_matview_cleanup_limit_for_test(2);
    core.drain_matview_cleanup_for_test(1000);
    let storage = core.storage_for_test();
    assert_eq!(cleanup_request_count(storage), 0);
    assert!(records(storage).len() > before, "cleanup must be recorded");
    let replayed = oracle::replay(s.start.clone(), s.start_gen, &records(storage)).expect("replay");
    if let Some(diff) = oracle::diff_models(&dump(storage), &replayed) {
        panic!("replay differs after the cleanup job: {diff}");
    }
    let rows_before = matview_entities(storage);
    drop(core);

    // 2 回目の起動: carol を認証構成から外し、起動時の掃除で carol の実体を回収する。
    let mut storage = Storage::open(&s.path).expect("reopen");
    storage.enable_change_log().expect("enable");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_materialization_contexts(["alice", "bob"].map(ctx).to_vec());
    let before = records(core.storage_for_test()).len();
    core.request_matview_startup_sweep();
    core.request_materialization_resume();
    core.drain_materialization_jobs_for_test(10_000);
    core.drain_matview_cleanup_for_test(1000);
    let storage = core.storage_for_test();
    assert!(
        matview_entities(storage) < rows_before,
        "carol is reclaimed"
    );
    assert!(records(storage).len() > before, "sweep must be recorded");
    drop(core);

    finish(s);
}

#[test]
fn sequences_and_identity() {
    scenario(
        "oracle-seq",
        "tenant-a",
        &[
            "CREATE SEQUENCE s",
            "CREATE TABLE t (id BIGINT PRIMARY KEY, k BIGINT DEFAULT nextval('s'), v VECTOR(2))",
            "INSERT INTO t (id, v) VALUES (1, '[0.1,0.2]')",
            "INSERT INTO t (id, v) VALUES (2, '[0.3,0.4]')",
            "SELECT setval('s', 100)",
            "INSERT INTO t (id, v) VALUES (3, '[0.5,0.6]')",
            "TRUNCATE t RESTART IDENTITY",
            "INSERT INTO t (id, v) VALUES (4, '[0.7,0.8]')",
            "DROP TABLE t",
            "DROP SEQUENCE s",
        ],
    );
}

#[test]
fn gin_index_maintenance() {
    scenario(
        "oracle-gin",
        "tenant-a",
        &[
            "CREATE TABLE g (id BIGINT PRIMARY KEY, doc JSONB)",
            "INSERT INTO g (id, doc) VALUES (1, '{\"a\": 1, \"b\": [1,2]}'), (2, '{\"a\": 2}')",
            "CREATE INDEX g_ops ON g USING gin (doc jsonb_ops)",
            "CREATE INDEX g_path ON g USING gin (doc jsonb_path_ops)",
            "INSERT INTO g (id, doc) VALUES (3, '{\"c\": {\"d\": 4}}')",
            "UPDATE g SET doc = '{\"a\": 9}' WHERE id = 1",
            "DELETE FROM g WHERE id = 2",
            "DROP INDEX g_ops",
            "INSERT INTO g (id, doc) VALUES (4, '{\"z\": 1}')",
            "DROP TABLE g",
        ],
    );
}

/// トリガ関数の呼び出し口（本番の結線は未整備のため、SCHEMA `s` の `trg`（内部キー `#1.trg`）への INSERT 発火で `audit` に 1 行書く
/// テスト用の実装を注入する）。トリガ内の書き込みも同じ commit のレコードに載ることを確かめる。
struct AuditInvoker;

impl crate::trigger::call::TriggerFunctionInvoker for AuditInvoker {
    fn invoke(
        &self,
        c: &crate::trigger::call::TriggerCall<'_>,
    ) -> Result<crate::trigger::call::TriggerOutcome, crate::sql::allowlist::SqlSurfaceError> {
        use crate::row_codec::Value;
        if c.table == "#1.trg" {
            c.writes.insert_row(
                "audit",
                None,
                &[
                    Value::Vector(vec![0.0, 0.0]),
                    Value::Text("fired".to_string()),
                    Value::BigInt(1),
                ],
            )?;
        }
        Ok(crate::trigger::call::TriggerOutcome::Proceed(
            c.new_row.to_vec(),
        ))
    }
}

#[test]
fn triggers_and_functions() {
    use crate::catalog::{ColumnDef, ColumnType, RowIdentity, TableSchema};
    let schema = |name: &str| {
        TableSchema::new(
            name,
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(2), false),
                ColumnDef::new("a", ColumnType::Text, true),
                ColumnDef::new("n", ColumnType::BigInt, false),
            ],
        )
    };
    let (s, storage) = begin("oracle-trigger");
    // 共有 public 表へのトリガは定義時に拒否される（Issue #3361）ため、対象表は SCHEMA `s`（新しい DB では ID 1）。
    storage
        .create_schema("tenant-a", "s", false)
        .expect("schema");
    storage.create_table(&schema("#1.trg")).expect("trg");
    storage
        .create_table(&schema("audit").with_row_identity(RowIdentity::Allocated))
        .expect("audit");
    {
        let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
            .with_trigger_invoker_for_test(std::sync::Arc::new(AuditInvoker));
        let mut session = SessionState::default();
        session.allow_ddl();
        run_sql(
            &core,
            "tenant-a",
            &mut session,
            &[
                "CREATE FUNCTION trg_fn() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$",
                "CREATE TRIGGER ta AFTER INSERT ON s.trg FOR EACH ROW EXECUTE FUNCTION trg_fn()",
                "INSERT INTO s.trg (id, embedding, a, n) VALUES (1, '[1.0,0.0]', 'x', 1) USING OPERATION_ID 'tr-0'",
                "INSERT INTO s.trg (id, embedding, a, n) VALUES (2, '[0.0,1.0]', 'y', 2) USING OPERATION_ID 'tr-1'",
                "DROP TRIGGER ta ON s.trg",
                "INSERT INTO s.trg (id, embedding, a, n) VALUES (3, '[0.5,0.5]', 'z', 3) USING OPERATION_ID 'tr-2'",
                "CREATE FUNCTION add1(x int) RETURNS int BEGIN ATOMIC SELECT x + 1; END",
                "DROP FUNCTION add1",
                "DROP FUNCTION trg_fn",
            ],
        );
    }
    finish(s);
}

#[test]
fn explicit_transactions_and_savepoints() {
    scenario(
        "oracle-txn",
        "tenant-a",
        &[
            "CREATE TABLE t (id BIGINT PRIMARY KEY, v VECTOR(2), n INTEGER)",
            "BEGIN",
            "INSERT INTO t (id, v, n) VALUES (1, '[0.1,0.2]', 1)",
            "SAVEPOINT a",
            "INSERT INTO t (id, v, n) VALUES (2, '[0.3,0.4]', 2)",
            "UPDATE t SET n = 50 WHERE id = 1",
            "ROLLBACK TO a",
            "INSERT INTO t (id, v, n) VALUES (3, '[0.5,0.6]', 3)",
            "SAVEPOINT b",
            "DELETE FROM t WHERE id = 1",
            "UPDATE t SET n = 7 WHERE id = 3",
            "ROLLBACK TO b",
            "SAVEPOINT c",
            "DELETE FROM t WHERE id = 3",
            "RELEASE SAVEPOINT c",
            "COMMIT",
            "BEGIN",
            "DELETE FROM t",
            "ROLLBACK",
            "BEGIN",
            "INSERT INTO t (id, v, n) VALUES (8, '[0.8,0.8]', 8)",
            "UPDATE t SET n = n + 1",
            "COMMIT",
        ],
    );
}

/// Issue #3622・#3624: `ROLLBACK TO` が変更ログの表イベント（`Dropped`）を savepoint 時点へ戻す。
/// savepoint の前後・入れ子・同名・同じ savepoint への複数回の `ROLLBACK TO`・DROP 後の再作成を流し、
/// 各 commit の実差分との突き合わせ（oracle）と再生結果の一致で、足跡の戻しすぎ（記録漏れ）が無いことを固定する。
#[test]
fn rollback_to_restores_table_events_to_the_savepoint_watermark() {
    scenario(
        "oracle-rollback-to-events",
        "tenant-a",
        &[
            "CREATE TABLE a (id BIGINT PRIMARY KEY, n INTEGER)",
            "CREATE TABLE b (id BIGINT PRIMARY KEY, n INTEGER)",
            "CREATE TABLE c (id BIGINT PRIMARY KEY, n INTEGER)",
            "CREATE TABLE d (id BIGINT PRIMARY KEY, n INTEGER)",
            "INSERT INTO a (id, n) VALUES (1, 1), (2, 2)",
            "INSERT INTO b (id, n) VALUES (1, 1)",
            "INSERT INTO c (id, n) VALUES (1, 1)",
            "INSERT INTO d (id, n) VALUES (1, 1)",
            // writer 取得前の savepoint（Restorable）。取り消した DROP は記録に残らない。
            "BEGIN",
            "SAVEPOINT s0",
            "DROP TABLE a",
            "ROLLBACK TO s0",
            "INSERT INTO b (id, n) VALUES (2, 2)",
            "COMMIT",
            // 書き込み後の savepoint（Imaged）。savepoint より前の DROP（c）は残り、後の DROP（a・b）は戻る。
            // 同じ savepoint へ複数回 ROLLBACK TO し、同名の savepoint・入れ子・RELEASE を挟む。
            // （DROP の後の INSERT は Tx 内で受理されないため、書き込みは最初の DROP より前に置く。）
            "BEGIN",
            "INSERT INTO a (id, n) VALUES (3, 3)",
            "DROP TABLE c",
            "SAVEPOINT s",
            "DROP TABLE a",
            "ROLLBACK TO s",
            "DROP TABLE b",
            "ROLLBACK TO s",
            "SAVEPOINT s",
            "DROP TABLE d",
            "SAVEPOINT inner_sp",
            "CREATE TABLE a2 (id BIGINT PRIMARY KEY)",
            "ROLLBACK TO inner_sp",
            "RELEASE SAVEPOINT inner_sp",
            "ROLLBACK TO s",
            "COMMIT",
            // DROP 後の再作成を savepoint の前後に跨がせる（書き込みは DROP の前）。
            "BEGIN",
            "INSERT INTO a (id, n) VALUES (4, 4)",
            "DROP TABLE b",
            "CREATE TABLE b (id BIGINT PRIMARY KEY, n INTEGER, extra TEXT)",
            "SAVEPOINT r",
            "DROP TABLE b",
            "CREATE TABLE b (id BIGINT PRIMARY KEY)",
            "DROP TABLE d",
            "ROLLBACK TO r",
            "COMMIT",
        ],
    );
}

/// ペイロード上限（8 KiB）を表全体では超え、1 commit では超えない大きさの表 `big` と、小さい表 `small` を持つ
/// 変更ログ有効な core を作る（Issue #3622・#3624 の再現用）。
fn payload_cap_fixture(label: &str) -> (EngineCore, SessionState, CleanupGuard) {
    use super::CaptureLimits;
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let mut storage = Storage::open(&path).expect("open");
    storage
        .enable_change_log_with(CaptureLimits {
            max_payload_bytes: 8 * 1024,
            ..CaptureLimits::default()
        })
        .expect("enable");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let mut session = SessionState::default();
    session.allow_ddl();
    let c = ctx("tenant-a");
    let mut exec = |sql: &str| {
        core.execute_sql_in_session(&c, &mut session, sql)
            .unwrap_or_else(|e| panic!("{sql}: {:?}", e.wire_code()));
    };
    exec("CREATE TABLE big (id BIGINT PRIMARY KEY, body TEXT)");
    exec("CREATE TABLE small (id BIGINT PRIMARY KEY, n INTEGER)");
    let body = "x".repeat(400);
    for chunk in 0..8 {
        let rows: Vec<String> = (0..4)
            .map(|i| format!("({}, '{body}')", chunk * 4 + i))
            .collect();
        exec(&format!(
            "INSERT INTO big (id, body) VALUES {}",
            rows.join(", ")
        ));
    }
    (core, session, guard)
}

/// `steps` を 1 つの明示 Tx の入口で流す。すべて成功しなければならない。
fn run_txn_steps(core: &EngineCore, session: &mut SessionState, steps: &[&str]) {
    let c = ctx("tenant-a");
    let mut txn = core.new_session_transaction();
    for sql in steps {
        core.execute_sql_in_txn(&c, session, &mut txn, sql)
            .unwrap_or_else(|e| panic!("{sql}: {:?}", e.wire_code()));
    }
}

/// Issue #3622・#3624: 取り消した `DROP TABLE` の表が、COMMIT 時の全行記録の対象に残らない。大きな表を
/// `DROP` して `ROLLBACK TO` した Tx が、無関係な小さい書き込みを commit できる（ペイロード上限を超えない）。
/// 修正前は `Dropped` イベントが残り、表がペイロード上限を超えて COMMIT が拒否された。writer 取得前の savepoint。
#[test]
fn rolled_back_drop_does_not_force_a_full_table_record_over_the_payload_cap() {
    let (core, mut session, _guard) = payload_cap_fixture("oracle-rollback-to-payload-cap");
    run_txn_steps(
        &core,
        &mut session,
        &[
            "BEGIN",
            "SAVEPOINT s",
            "DROP TABLE big",
            "ROLLBACK TO s",
            "INSERT INTO small (id, n) VALUES (1, 1)",
            "COMMIT",
        ],
    );
}

/// 上と同じ。書き込み後の savepoint（差分の再適用を通る経路）と、同じ savepoint への複数回の `ROLLBACK TO`。
#[test]
fn rolled_back_drop_after_a_write_savepoint_does_not_exceed_the_payload_cap() {
    let (core, mut session, _guard) = payload_cap_fixture("oracle-rollback-to-payload-cap-imaged");
    run_txn_steps(
        &core,
        &mut session,
        &[
            "BEGIN",
            "INSERT INTO small (id, n) VALUES (2, 2)",
            "SAVEPOINT s",
            "DROP TABLE big",
            "ROLLBACK TO s",
            "DROP TABLE big",
            "ROLLBACK TO s",
            "INSERT INTO small (id, n) VALUES (3, 3)",
            "COMMIT",
        ],
    );
}

/// 表 `x`〜`v`・`small` を持つ変更ログ有効な core（表イベントの上限 `max_events`）を作る。
fn event_limit_fixture(label: &str, max_events: usize) -> (EngineCore, SessionState, CleanupGuard) {
    use super::CaptureLimits;
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let mut storage = Storage::open(&path).expect("open");
    storage
        .enable_change_log_with(CaptureLimits {
            max_events,
            ..CaptureLimits::default()
        })
        .expect("enable");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let mut session = SessionState::default();
    session.allow_ddl();
    let c = ctx("tenant-a");
    for t in ["x", "y", "z", "u", "v", "small"] {
        core.execute_sql_in_session(
            &c,
            &mut session,
            &format!("CREATE TABLE {t} (id BIGINT PRIMARY KEY, n INTEGER)"),
        )
        .expect("create");
        // 物理表（行ストア・一意索引）は初回の書き込みで作られる。基底に在る表だけが再適用の削除対象になる。
        core.execute_sql_in_session(
            &c,
            &mut session,
            &format!("INSERT INTO {t} (id, n) VALUES (100, 100)"),
        )
        .expect("seed");
    }
    (core, session, guard)
}

/// `steps` を 1 つの明示 Tx で流し、最初に失敗した文の wire_code を返す（すべて成功なら `None`）。
/// 失敗の理由（どの文が・どのコードで）を呼び出し側が区別して検証できるようにする。
fn txn_first_failure(
    core: &EngineCore,
    session: &mut SessionState,
    steps: &[&str],
) -> Option<(String, &'static str)> {
    let c = ctx("tenant-a");
    let mut txn = core.new_session_transaction();
    steps.iter().find_map(|sql| {
        core.execute_sql_in_txn(&c, session, &mut txn, sql)
            .err()
            .map(|e| ((*sql).to_string(), e.wire_code()))
    })
}

/// 書き込み後の savepoint への `ROLLBACK TO`（差分の再適用が、基底に在って savepoint 時点に無い表を削除する）が、
/// 表イベントを積み直して上限を超えない（#3639 の P1）。修正前は再適用が `Dropped` を積み直して frame が
/// overflow し、上限内の Tx の COMMIT が `CommitFootprintUnrecordable`（`54000`）になった。DROP 1 件あたりの
/// イベント数は実装に依存するため、DROP 2 件が ちょうど収まる最小の上限を実測して境界にする。
/// 本当に上限を超えた Tx（DROP 3 件）は拒否のまま。
#[test]
fn rollback_to_replay_does_not_overflow_the_event_limit_at_the_boundary() {
    const TWO_DROPS: [&str; 5] = [
        "BEGIN",
        "INSERT INTO small (id, n) VALUES (1, 1)",
        "DROP TABLE x",
        "DROP TABLE y",
        "COMMIT",
    ];
    let boundary = (1..=32)
        .find(|&m| {
            let (core, mut session, _g) = event_limit_fixture("oracle-event-boundary-probe", m);
            txn_first_failure(&core, &mut session, &TWO_DROPS).is_none()
        })
        .expect("a limit that fits two drops");
    // ちょうど境界の上限で、DROP 2 件の後の savepoint へ 2 回 ROLLBACK TO して COMMIT できる（失敗なし）。
    let (core, mut session, _g) = event_limit_fixture("oracle-event-boundary", boundary);
    assert_eq!(
        txn_first_failure(
            &core,
            &mut session,
            &[
                "BEGIN",
                "INSERT INTO small (id, n) VALUES (1, 1)",
                "DROP TABLE x",
                "DROP TABLE y",
                "SAVEPOINT s",
                "CREATE TABLE w (id BIGINT PRIMARY KEY)",
                "ROLLBACK TO s",
                "ROLLBACK TO s",
                "COMMIT",
            ],
        ),
        None
    );
    // 上限を本当に超えた Tx（DROP 3 件）は、COMMIT より前の文はすべて成功し、COMMIT だけが
    // `CommitFootprintUnrecordable`（54000）で拒否される。
    let (core, mut session, _g) = event_limit_fixture("oracle-event-over", boundary);
    assert_eq!(
        txn_first_failure(
            &core,
            &mut session,
            &[
                "BEGIN",
                "INSERT INTO small (id, n) VALUES (1, 1)",
                "DROP TABLE x",
                "DROP TABLE y",
                "DROP TABLE z",
                "COMMIT",
            ],
        ),
        Some(("COMMIT".to_string(), "54000"))
    );
}

/// `small` へ新規行を `rows` 件入れる INSERT 文（1 文あたり 250 行）を返す。
fn bulk_inserts(rows: u64) -> Vec<String> {
    (0..rows.div_ceil(250))
        .map(|chunk| {
            let values: Vec<String> = (0..250u64)
                .map(|i| chunk * 250 + i)
                .filter(|id| *id < rows)
                .map(|id| format!("({}, {id})", 10_000 + id))
                .collect();
            format!("INSERT INTO small (id, n) VALUES {}", values.join(", "))
        })
        .collect()
}

/// #3639 の P1: savepoint の後に大量の行を入れた表を DROP して `ROLLBACK TO` した Tx は、別表の少量の書き込みを
/// COMMIT できる。取り消した INSERT のキー（変更ログの書いたキーは戻さない）が、イベントの切り詰め後に
/// 「基底にも最終にも無い remove」としてペイロードを消費してはならない（main は `Dropped` による全行記録で通る）。
#[test]
fn rolled_back_bulk_insert_keys_do_not_consume_the_payload_cap() {
    for imaged in [false, true] {
        let (core, mut session, _guard) = payload_cap_fixture("oracle-rollback-to-bulk-keys");
        let c = ctx("tenant-a");
        core.execute_sql_in_session(&c, &mut session, "INSERT INTO small (id, n) VALUES (1, 1)")
            .expect("seed small");
        let mut steps: Vec<String> = vec!["BEGIN".into()];
        if imaged {
            steps.push("INSERT INTO big (id, body) VALUES (2000, 'a')".into());
        }
        steps.push("SAVEPOINT s".into());
        steps.extend(bulk_inserts(1000));
        steps.push("DROP TABLE small".into());
        steps.push("ROLLBACK TO s".into());
        steps.push("INSERT INTO big (id, body) VALUES (2001, 'b')".into());
        steps.push("COMMIT".into());
        let refs: Vec<&str> = steps.iter().map(String::as_str).collect();
        run_txn_steps(&core, &mut session, &refs);
    }
}

/// #3639 の P1 の回帰（キーは戻さず、イベントだけ水位へ戻す組み合わせ）: savepoint 前に書いた行、savepoint 後の
/// 大量 DELETE・TRUNCATE・INSERT・索引の DROP・表の DROP を、入れ子・同じ savepoint への複数回の `ROLLBACK TO`
/// と組み合わせる。各 commit の記録を実差分と突き合わせ（oracle）、再生結果が最終状態と一致する。
/// 基底に在るキーの remove・値は記録され、基底にも最終にも無いキーの remove だけが落ちる。
#[test]
fn rollback_to_with_surviving_keys_records_the_real_diff() {
    scenario(
        "oracle-rollback-to-surviving-keys",
        "tenant-a",
        &[
            "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT)",
            "INSERT INTO t (id, body) VALUES (1, 'a'), (2, 'b'), (3, 'c'), (4, 'd')",
            "CREATE INDEX t_body ON t (body)",
            "CREATE TABLE o (id BIGINT PRIMARY KEY, body TEXT)",
            "INSERT INTO o (id, body) VALUES (1, 'x')",
            "BEGIN",
            // savepoint 前に書いた行（キーは savepoint の前後どちらでも残る）。
            "UPDATE t SET body = 'pre' WHERE id = 4",
            "INSERT INTO t (id, body) VALUES (5, 'e')",
            "SAVEPOINT a",
            "DELETE FROM t WHERE id < 3",
            "INSERT INTO t (id, body) VALUES (6, 'f'), (7, 'g'), (8, 'h')",
            "SAVEPOINT b",
            "TRUNCATE t",
            "ROLLBACK TO b",
            "DROP INDEX t_body",
            "DROP TABLE t",
            "ROLLBACK TO a",
            "ROLLBACK TO a",
            "UPDATE o SET body = 'y' WHERE id = 1",
            "COMMIT",
            // 取り消した後の最終状態から、さらに書いて commit する。
            "BEGIN",
            "SAVEPOINT c",
            "DELETE FROM t",
            "INSERT INTO t (id, body) VALUES (100, 'n')",
            "DROP TABLE t",
            "ROLLBACK TO c",
            "INSERT INTO o (id, body) VALUES (2, 'z')",
            "COMMIT",
        ],
    );
}

/// #3639 の P2: 基底に在る行を `SAVEPOINT a` より前に DELETE し、`ROLLBACK TO a`（savepoint 後の INSERT・表の DROP の
/// 取り消し）を経て COMMIT した記録の `removes` と再生結果に、その削除が残る。`KeysSince` が「基底に在るキーの remove」を
/// 誤って省くと、記録が実差分から欠けてオラクルが落ちる。
#[test]
fn deletion_before_the_savepoint_survives_rollback_to_in_the_record() {
    scenario(
        "oracle-rollback-to-pre-savepoint-delete",
        "tenant-a",
        &[
            "CREATE TABLE d (id BIGINT PRIMARY KEY, body TEXT)",
            "INSERT INTO d (id, body) VALUES (1, 'a'), (2, 'b'), (3, 'c')",
            "CREATE TABLE o (id BIGINT PRIMARY KEY, body TEXT)",
            "INSERT INTO o (id, body) VALUES (1, 'x')",
            "BEGIN",
            "DELETE FROM d WHERE id = 1",
            "SAVEPOINT a",
            "INSERT INTO d (id, body) VALUES (10, 'n'), (11, 'm')",
            "DROP TABLE d",
            "ROLLBACK TO a",
            "UPDATE o SET body = 'y' WHERE id = 1",
            "COMMIT",
        ],
    );
    // 記録の結果（再生）で、削除した行が無く、残りの行が基底のまま。
    let (s, storage) = begin("oracle-rollback-to-pre-savepoint-delete-state");
    {
        let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
        let mut session = SessionState::default();
        session.allow_ddl();
        run_sql(
            &core,
            "tenant-a",
            &mut session,
            &[
                "CREATE TABLE d (id BIGINT PRIMARY KEY, body TEXT)",
                "INSERT INTO d (id, body) VALUES (1, 'a'), (2, 'b')",
                "CREATE TABLE o (id BIGINT PRIMARY KEY, body TEXT)",
                "INSERT INTO o (id, body) VALUES (1, 'x')",
                "BEGIN",
                "DELETE FROM d WHERE id = 1",
                "SAVEPOINT a",
                "INSERT INTO d (id, body) VALUES (10, 'n')",
                "DROP TABLE d",
                "ROLLBACK TO a",
                "UPDATE o SET body = 'y' WHERE id = 1",
                "COMMIT",
            ],
        );
        let c = ctx("tenant-a");
        match core
            .execute_sql_in_session(&c, &mut SessionState::default(), "SELECT id FROM d")
            .expect("select")
        {
            crate::sql::SqlOutcome::Query(r) => assert_eq!(r.rows.len(), 1),
            other => panic!("expected Query, got {other:?}"),
        }
    }
    finish(s);
}

/// `small` へ行を `rows` 件、1 commit あたり 50 行で入れる（表全体はペイロード上限を超え、1 commit は収まる）。
fn seed_small(core: &EngineCore, session: &mut SessionState, rows: u64) {
    let c = ctx("tenant-a");
    for chunk in 0..rows.div_ceil(50) {
        let values: Vec<String> = (0..50u64)
            .map(|i| chunk * 50 + i)
            .filter(|id| *id < rows)
            .map(|id| format!("({id}, {id})"))
            .collect();
        core.execute_sql_in_session(
            &c,
            session,
            &format!("INSERT INTO small (id, n) VALUES {}", values.join(", ")),
        )
        .expect("seed small");
    }
}

/// `steps` を変更ログ有効な fixture（`small` に `seed_rows` 行・ペイロード上限 8 KiB・要素数上限 `max_elements`）で
/// 1 つの明示 Tx として流す。失敗した文と wire_code（成功なら `None`）と、成功時の最後のレコードを返す。
fn run_scenario(
    label: &str,
    max_elements: usize,
    seed_rows: u64,
    setup: &[&str],
    steps: &[String],
) -> (Option<(String, &'static str)>, Option<ChangeRecord>) {
    run_scenario_with(label, max_elements, 8 * 1024, seed_rows, setup, steps)
}

/// [`run_scenario`] にペイロード上限 `max_payload` を指定する版。成功したときは、記録を基底（準備が済んだ時点の
/// 全表の内容）へ実際に適用した結果が最終状態と一致することを、`base_point`・`finish_from`（記録の再生）で照合する。
fn run_scenario_with(
    label: &str,
    max_elements: usize,
    max_payload: usize,
    seed_rows: u64,
    setup: &[&str],
    steps: &[String],
) -> (Option<(String, &'static str)>, Option<ChangeRecord>) {
    // 準備（表の作成・行の投入）は `payload_cap_fixture` の上限（ペイロード 8 KiB・要素数は既定）のまま行い、
    // 同じファイルを `max_payload`・`max_elements` の上限つきで開き直して手順を流す（引数の上限が効くのは開き直した後だけ）。
    let (core, mut session, guard) = payload_cap_fixture(label);
    seed_small(&core, &mut session, seed_rows);
    for sql in setup {
        core.execute_sql_in_session(&ctx("tenant-a"), &mut session, sql)
            .unwrap_or_else(|e| panic!("{sql}: {:?}", e.wire_code()));
    }
    drop(core);
    let mut storage = Storage::open(&guard.0).expect("reopen with limits");
    storage
        .enable_change_log_with(super::CaptureLimits {
            max_payload_bytes: max_payload,
            max_record_elements: max_elements,
            ..super::CaptureLimits::default()
        })
        .expect("enable with limits");
    let (base, base_lsn) = base_point(&storage);
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let refs: Vec<&str> = steps.iter().map(String::as_str).collect();
    let failure = txn_first_failure(&core, &mut session, &refs);
    drop(core);
    let record = if failure.is_none() {
        let storage = Storage::open(&guard.0).expect("reopen");
        let rec = records(&storage).pop().expect("record");
        drop(storage);
        let scenario = Scenario {
            path: guard.0.clone(),
            _guard: guard,
            start: base.clone(),
            start_gen: base_lsn,
        };
        assert!(
            finish_from(scenario, base, base_lsn) >= 1,
            "the record is replayed onto the base and matches the final state"
        );
        Some(rec)
    } else {
        None
    };
    (failure, record)
}

/// 表 `small` を DROP して `ROLLBACK TO` し、別表（`big`）へ書いて COMMIT する手順。`before` は savepoint 前の文。
fn drop_rollback_steps(table: &str, before: &[&str]) -> Vec<String> {
    let mut steps: Vec<String> = vec!["BEGIN".into()];
    steps.extend(before.iter().map(|s| (*s).to_string()));
    steps.extend([
        "SAVEPOINT s".to_string(),
        format!("DROP TABLE {table}"),
        "ROLLBACK TO s".to_string(),
        "INSERT INTO big (id, body) VALUES (2001, 'b')".to_string(),
        "COMMIT".to_string(),
    ]);
    steps
}

/// レコードが行ストア `user_rows/<table>` を全行記録（`dropped` と `created` に載る表の置換）にしているか。
fn is_full_record(rec: &ChangeRecord, table: &str) -> bool {
    let n = format!("user_rows/{table}");
    let dropped = rec.body.dropped.contains(&n);
    let created = rec.body.created.iter().any(|(c, _)| *c == n);
    assert_eq!(dropped, created, "dropped and created agree");
    dropped
}

/// #3639 の P1（型ごと）: 表を DROP して `ROLLBACK TO` した表は、main では全行記録（表の置換）だった。Keys 記録が
/// 上限に収まらないとき（savepoint 前の大量 DELETE の基底キーが `removes` になる）は、同じ表を全行記録でも評価して
/// 収まる方を採る。全行 DELETE 後と、大半を DELETE して少数が残る場合。全行記録が選ばれたこと
/// （`dropped`・`created` に載る）と、記録と再生の一致（オラクル）を確認する。
#[test]
fn rolled_back_drop_after_bulk_delete_falls_back_to_the_full_table_record() {
    for keep in [0u64, 10] {
        let steps =
            drop_rollback_steps("small", &[&format!("DELETE FROM small WHERE id >= {keep}")]);
        let (failure, rec) = run_scenario(
            "oracle-rollback-to-bulk-delete",
            super::CaptureLimits::default().max_record_elements,
            600,
            &[],
            &steps,
        );
        assert_eq!(failure, None);
        assert!(
            is_full_record(&rec.expect("record"), "small"),
            "keep={keep}"
        );
    }
}

/// 要素数上限（`max_record_elements`）の経路 1: 全行記録がちょうど残りに収まる上限では全行記録で通り、1 つ少ない
/// 上限では収まらず（Keys 記録も収まらない）COMMIT が `54000` で拒否される。全行記録の要素数は
/// `dropped` 1・`created` 1・`tables` 1 と行の数（`element_count` と同じ）。
#[test]
fn full_table_record_is_chosen_at_the_exact_element_limit_and_refused_one_below() {
    let steps = drop_rollback_steps("small", &["DELETE FROM small"]);
    let unlimited = super::CaptureLimits::default().max_record_elements;
    let (failure, rec) = run_scenario("oracle-elem-full-probe", unlimited, 600, &[], &steps);
    assert_eq!(failure, None);
    let rec = rec.expect("record");
    assert!(is_full_record(&rec, "small"));
    let total = super::element_count(&rec.body).expect("count");
    let (failure, rec) = run_scenario("oracle-elem-full-exact", total, 600, &[], &steps);
    assert_eq!(failure, None);
    assert!(is_full_record(&rec.expect("record"), "small"));
    let (failure, _) = run_scenario("oracle-elem-full-below", total - 1, 600, &[], &steps);
    assert_eq!(failure, Some(("COMMIT".to_string(), "54000")));
}

/// 主キー・UNIQUE を持たない表 `nk`（3 行）。一意索引の物理表が付随せず、行ストアだけで要素数を数えられる。
const NK_SETUP: &[&str] = &[
    "CREATE TABLE nk (id BIGINT, n INTEGER)",
    "INSERT INTO nk (id, n) VALUES (0, 0), (1, 1), (2, 2)",
];

/// 要素数上限の経路 2: 取り消した表の Keys 記録（行 2 件の upsert と 1 件の remove）は、全行記録より要素数が 1 少なく、
/// 符号化後も小さいので、余裕のある上限でも Keys 記録が選ばれる。COMMIT が通る最小の要素数の上限でも Keys 記録で通る
/// （全行記録の要素数は `dropped` 1・`created` 1・`tables` 1 の 3 + 行の数）。記録の再生は照合される。
#[test]
fn keys_record_is_chosen_at_the_minimal_element_limit() {
    let steps = drop_rollback_steps(
        "nk",
        &[
            "UPDATE nk SET n = 99 WHERE id < 2",
            "DELETE FROM nk WHERE id = 2",
        ],
    );
    let unlimited = super::CaptureLimits::default().max_record_elements;
    let (failure, rec) = run_scenario("oracle-elem-keys-probe", unlimited, 0, NK_SETUP, &steps);
    assert_eq!(failure, None);
    assert!(!is_full_record(&rec.expect("record"), "nk"));
    let minimal = first_true(1, 256, |limit| {
        run_scenario("oracle-elem-keys-min", limit, 0, NK_SETUP, &steps)
            .0
            .is_none()
    });
    let (failure, rec) = run_scenario("oracle-elem-keys-fit", minimal, 0, NK_SETUP, &steps);
    assert_eq!(failure, None);
    assert!(!is_full_record(&rec.expect("record"), "nk"));
}

/// Keys 記録が全行記録以下（バイト・要素数とも）なら Keys 記録を採る: savepoint 前に一部の行だけ更新した場合。
#[test]
fn keys_record_is_chosen_when_it_is_not_larger_than_the_full_record() {
    let steps = drop_rollback_steps("nk", &["UPDATE nk SET n = 99 WHERE id < 2"]);
    let (failure, rec) = run_scenario(
        "oracle-keys-smaller",
        super::CaptureLimits::default().max_record_elements,
        0,
        NK_SETUP,
        &steps,
    );
    assert_eq!(failure, None);
    assert!(!is_full_record(&rec.expect("record"), "nk"));
}

/// `lo..=hi` で `pred` が最初に真になる値（`pred` は単調: 偽…偽 真…真。`hi` で真であること）を二分探索で求める。
fn first_true(lo: usize, hi: usize, pred: impl Fn(usize) -> bool) -> usize {
    assert!(pred(hi), "the predicate holds at the upper bound");
    let (mut lo, mut hi) = (lo, hi);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if pred(mid) {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    lo
}

/// 符号化後のペイロード上限（#3639 の P1）: 取り消した表の Keys 記録と全行記録の選択は、`Meter` の生バイトではなく
/// 符号化後の大きさ（長さ・表名・shape・件数を含む）で行う。savepoint 前に 1 行を更新し別の 1 行を削除した表は、
/// 生バイトでは Keys 記録（削除キー分）が大きいが、符号化後は全行記録（`dropped`・`created` の表名分）が大きい。
/// COMMIT が通る最小のペイロード上限では、符号化後に小さい Keys 記録が選ばれる（生バイトで選ぶと全行記録を選んで
/// 符号化時に超過し、より大きな上限まで拒否される）。記録の再生は `run_scenario_with` が照合する。
#[test]
fn smaller_encoded_keys_record_is_chosen_at_the_minimal_payload_limit() {
    let setup = [
        "CREATE TABLE nk (id BIGINT, n INTEGER)",
        "INSERT INTO nk (id, n) VALUES (0, 0), (1, 1)",
    ];
    let steps = drop_rollback_steps(
        "nk",
        &[
            "UPDATE nk SET n = 99 WHERE id = 0",
            "DELETE FROM nk WHERE id = 1",
        ],
    );
    let elems = super::CaptureLimits::default().max_record_elements;
    let ok = |limit: usize| {
        run_scenario_with("oracle-enc-keys-probe", elems, limit, 0, &setup, &steps)
            .0
            .is_none()
    };
    let minimal = first_true(64, 8 * 1024, ok);
    let (failure, rec) = run_scenario_with("oracle-enc-keys", elems, minimal, 0, &setup, &steps);
    assert_eq!(failure, None);
    assert!(
        !is_full_record(&rec.expect("record"), "nk"),
        "the keys record is smaller once encoded"
    );
}

/// 符号化後のペイロード上限（#3639 の P1・もう一方）: savepoint 前に多数の短いキーを削除し、長い値の行が少数残る表は、
/// Keys 記録が要素数では多く、符号化後は全行記録より小さい。余裕のある上限では要素数の少ない全行記録が選ばれ、
/// 全行記録の符号化後の大きさより 1 小さい上限では、収まる Keys 記録が選ばれて COMMIT が通る（生バイトが収まる
/// 全行記録を要素数で選ぶと、符号化時に超過して `54000` になる）。
#[test]
fn keys_record_is_chosen_one_byte_below_the_encoded_full_record() {
    let mut setup: Vec<String> = vec!["CREATE TABLE nk (id BIGINT, body TEXT)".to_string()];
    let long = "y".repeat(300);
    let values: Vec<String> = (100..105).map(|i| format!("({i}, '{long}')")).collect();
    setup.push(format!(
        "INSERT INTO nk (id, body) VALUES {}",
        values.join(", ")
    ));
    let short: Vec<String> = (0..20).map(|i| format!("({i}, 'x')")).collect();
    setup.push(format!(
        "INSERT INTO nk (id, body) VALUES {}",
        short.join(", ")
    ));
    let setup_refs: Vec<&str> = setup.iter().map(String::as_str).collect();
    let steps = drop_rollback_steps("nk", &["DELETE FROM nk WHERE id < 20"]);
    let elems = super::CaptureLimits::default().max_record_elements;
    let is_full_at = |limit: usize| {
        let (failure, rec) = run_scenario_with(
            "oracle-enc-full-probe",
            elems,
            limit,
            0,
            &setup_refs,
            &steps,
        );
        failure.is_none() && rec.is_some_and(|r| is_full_record(&r, "nk"))
    };
    let full_enc = first_true(64, 8 * 1024, is_full_at);
    let (failure, rec) = run_scenario_with(
        "oracle-enc-full-below",
        elems,
        full_enc - 1,
        0,
        &setup_refs,
        &steps,
    );
    assert_eq!(failure, None);
    assert!(!is_full_record(&rec.expect("record"), "nk"));
}

/// 軟らかい打ち切り（`build_body` の経路）: Keys 記録（更新した 1 行）が収まり、全行記録（行の多い表）は Keys 記録より
/// 大きい表では、全行記録の試行が採られないと分かった時点で打ち切られ、Keys 記録が選ばれる。記録の再生は一致する。
/// 打ち切りの条件を緩める（バイトまたは行数のどちらかで打ち切る）と、`keys_record_is_chosen_one_byte_below_the_encoded_full_record`
/// の「要素数の少ない全行記録が選ばれる」側が落ちる（要素数で全行記録が採られる場面を打ち切ってしまうため）。
#[test]
fn full_record_trial_is_cut_off_and_the_keys_record_is_chosen() {
    let long = "z".repeat(100);
    let values: Vec<String> = (0..40).map(|i| format!("({i}, '{long}')")).collect();
    let setup = [
        "CREATE TABLE nk (id BIGINT, body TEXT)".to_string(),
        format!("INSERT INTO nk (id, body) VALUES {}", values.join(", ")),
    ];
    let setup_refs: Vec<&str> = setup.iter().map(String::as_str).collect();
    let steps = drop_rollback_steps("nk", &["UPDATE nk SET body = 'u' WHERE id = 0"]);
    let (failure, rec) = run_scenario(
        "oracle-soft-cap",
        super::CaptureLimits::default().max_record_elements,
        0,
        &setup_refs,
        &steps,
    );
    assert_eq!(failure, None);
    assert!(!is_full_record(&rec.expect("record"), "nk"));
}

/// 取り消した表名の保持にも `max_events` の上限がある（#3639）: 異なる表の DROP と `ROLLBACK TO` を繰り返して名前の数が
/// 上限を超えると、その Tx の COMMIT は拒否される（overflow と同じ扱い。fail-closed）。上限ちょうどは通る。
#[test]
fn rolled_back_table_names_are_bounded_by_the_event_limit() {
    const TWO_DROPS: [&str; 5] = [
        "BEGIN",
        "INSERT INTO small (id, n) VALUES (1, 1)",
        "DROP TABLE x",
        "DROP TABLE y",
        "COMMIT",
    ];
    let boundary = (1..=32)
        .find(|&m| {
            let (core, mut session, _g) = event_limit_fixture("oracle-names-probe", m);
            txn_first_failure(&core, &mut session, &TWO_DROPS).is_none()
        })
        .expect("a limit that fits two drops");
    let rounds = |tables: &[&str]| -> Vec<String> {
        let mut steps = vec![
            "BEGIN".to_string(),
            "INSERT INTO small (id, n) VALUES (1, 1)".to_string(),
            "SAVEPOINT s".to_string(),
        ];
        for t in tables {
            steps.push(format!("DROP TABLE {t}"));
            steps.push("ROLLBACK TO s".to_string());
        }
        steps.push("COMMIT".to_string());
        steps
    };
    let run = |label: &str, tables: &[&str]| {
        let (core, mut session, _g) = event_limit_fixture(label, boundary);
        let steps = rounds(tables);
        let refs: Vec<&str> = steps.iter().map(String::as_str).collect();
        txn_first_failure(&core, &mut session, &refs)
    };
    // 名前の数が上限ちょうど（DROP 2 件分）なら通る。
    assert_eq!(run("oracle-names-exact", &["x", "y"]), None);
    // 上限を超える（3 件目の取り消しで超える）と COMMIT が拒否される。
    assert_eq!(
        run("oracle-names-over", &["x", "y", "z"]),
        Some(("COMMIT".to_string(), "54000"))
    );
}

/// 両方の表現（Keys 記録・全行記録）が上限を超える Tx は、これまでどおり COMMIT が `54000` で拒否される。
#[test]
fn rolled_back_drop_over_the_limit_in_both_representations_is_still_refused() {
    let (core, mut session, _guard) = payload_cap_fixture("oracle-rollback-to-both-over");
    seed_small(&core, &mut session, 600);
    let c = ctx("tenant-a");
    let mut txn = core.new_session_transaction();
    let mut failure = None;
    for sql in [
        "BEGIN",
        "UPDATE small SET n = n + 1",
        "SAVEPOINT s",
        "DROP TABLE small",
        "ROLLBACK TO s",
        "INSERT INTO big (id, body) VALUES (2001, 'b')",
        "COMMIT",
    ] {
        if let Err(e) = core.execute_sql_in_txn(&c, &mut session, &mut txn, sql) {
            failure = Some((sql, e.wire_code()));
            break;
        }
    }
    assert_eq!(failure, Some(("COMMIT", "54000")));
}

/// 取り消していない `DROP` は従来どおり commit できる（表が最終に無いので全行は読まない）。
#[test]
fn kept_drop_still_commits_under_the_payload_cap() {
    let (core, mut session, _guard) = payload_cap_fixture("oracle-kept-drop-payload-cap");
    run_txn_steps(
        &core,
        &mut session,
        &["BEGIN", "SAVEPOINT s", "DROP TABLE big", "COMMIT"],
    );
}

#[test]
fn temp_tables_do_not_leak_into_the_log() {
    scenario(
        "oracle-temp",
        "tenant-a",
        &[
            "CREATE TABLE p (id BIGINT PRIMARY KEY, v VECTOR(2))",
            "CREATE TEMP TABLE tt (id BIGINT PRIMARY KEY, n INTEGER)",
            "INSERT INTO tt (id, n) VALUES (1, 1), (2, 2)",
            "INSERT INTO p (id, v) VALUES (1, '[0.1,0.2]')",
            "UPDATE tt SET n = 5",
            "DROP TABLE tt",
            "CREATE TEMP TABLE d (id BIGINT PRIMARY KEY, a TEXT) ON COMMIT DELETE ROWS",
            "INSERT INTO d (id, a) VALUES (1, 'x')",
        ],
    );
}

#[test]
fn schemas_roles_policies_and_types() {
    scenario_with("oracle-catalog", |core| {
        let mut op = SessionState::default();
        op.allow_ddl();
        assert!(op.bind_resolution_tenant("tenant-a"));
        run_sql(core, "tenant-a", &mut op, &["CREATE ROLE obs"]);
        let mut owner = SessionState::default();
        owner.bind_role_ids(1, 1);
        assert!(owner.bind_resolution_tenant("tenant-a"));
        owner.allow_ddl();
        run_sql(
            core,
            "tenant-a",
            &mut owner,
            &[
                "CREATE SCHEMA sa",
                "CREATE TABLE sa.t (id BIGINT PRIMARY KEY, v VECTOR(2), owner TEXT)",
                "INSERT INTO sa.t (id, v, owner) VALUES (1, '[0.1,0.2]', 'a')",
                "CREATE TYPE mood AS ENUM ('sad', 'ok')",
                "CREATE POLICY p ON sa.t FOR SELECT USING (owner = 'a')",
                "ALTER TABLE sa.t ENABLE ROW LEVEL SECURITY",
                "CREATE TABLE mine (id BIGINT PRIMARY KEY, n INTEGER)",
                "GRANT SELECT ON mine TO obs",
                "REVOKE SELECT ON mine FROM obs",
                "DROP POLICY p ON sa.t",
                "DROP TYPE mood",
                "DROP TABLE sa.t",
                "DROP SCHEMA sa",
                "DROP TABLE mine",
            ],
        );
        run_sql(core, "tenant-a", &mut op, &["DROP ROLE obs"]);
    });
}

#[test]
fn partitioned_dml_commits_per_chunk() {
    scenario(
        "oracle-partitioned",
        "tenant-a",
        &[
            "CREATE TABLE docs (id BIGINT PRIMARY KEY, n INTEGER, v VECTOR(2))",
            "INSERT INTO docs (id, n, v) VALUES (1, 1, '[0.1,0.2]'), (2, 2, '[0.3,0.4]'), (3, 3, '[0.5,0.6]')",
            "UPDATE docs SET n = 0 WHERE n > 0 USING OPERATION_ID 'pp1' PARTITIONED CHUNK 1",
            "DELETE FROM docs WHERE n = 0 USING OPERATION_ID 'pp2' PARTITIONED CHUNK 2",
        ],
    );
}

#[test]
fn operation_ledger_and_multiple_tenants() {
    let (s, storage) = begin("oracle-tenants");
    {
        let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
        let mut session = SessionState::default();
        session.allow_ddl();
        run_sql(
            &core,
            "tenant-a",
            &mut session,
            &[
                "CREATE TABLE t (id BIGINT PRIMARY KEY, v VECTOR(2))",
                "INSERT INTO t (id, v) VALUES (1, '[0.1,0.2]') USING OPERATION_ID 'op-1'",
                "UPDATE t SET v = '[0.5,0.5]' WHERE id = 1 USING OPERATION_ID 'op-2'",
            ],
        );
        run_sql(
            &core,
            "tenant-b",
            &mut session,
            &[
                "INSERT INTO t (id, v) VALUES (2, '[0.3,0.4]') USING OPERATION_ID 'op-1'",
                "DELETE FROM t WHERE id = 2 USING OPERATION_ID 'op-3'",
            ],
        );
    }
    finish(s);
}

#[test]
fn storage_api_put_batch_and_batch_write_txn() {
    use crate::storage::RowInput;
    let (s, storage) = begin("oracle-storage-api");
    let row = |tenant: &'static str, e: &'static [f32]| RowInput {
        tenant_id: tenant,
        visibility: Visibility::Public,
        embedding: e,
        metadata: &[],
    };
    storage.put(1, &row("tenant-a", &[0.1, 0.2])).expect("put");
    storage
        .put_batch(&[
            (2, row("tenant-a", &[0.3, 0.4])),
            (3, row("tenant-b", &[0.5, 0.6])),
        ])
        .expect("put_batch");
    storage
        .put(1, &row("tenant-a", &[0.9, 0.9]))
        .expect("overwrite");
    {
        let mut batch = storage.begin_batch_write().expect("begin batch");
        batch.put(10, &row("tenant-a", &[0.1, 0.1])).expect("put");
        batch.put(11, &row("tenant-a", &[0.2, 0.2])).expect("put");
        batch.log_batch(1).expect("log batch");
        batch.put(12, &row("tenant-a", &[0.3, 0.3])).expect("put");
        batch.log_batch(2).expect("log batch");
        batch.commit().expect("commit");
    }
    {
        let mut txn = storage.begin_write().expect("begin");
        txn.put(20, &row("tenant-a", &[0.4, 0.4])).expect("put");
        txn.commit().expect("commit");
    }
    drop(storage);
    finish(s);
}

// ---- オラクル自身の検出力（層 2 が見逃す書き込みを層 3 が捕まえる）----

/// 行数が変わらない更新を捕捉なしで行うと、層 2（行数の増減）は検出できないが、オラクルは
/// 実差分とレコードの不一致として panic する。
#[test]
fn the_oracle_catches_an_uncaptured_in_place_update_that_layer_two_misses() {
    use super::CapturingTable;
    use crate::storage::commit_log;
    let (_s, storage) = begin("oracle-negative");
    let physical = crate::catalog::user_rows_physical_name("ev");
    let def = crate::catalog::user_rows_table_def(&physical);
    let write = |raw_update: bool| {
        let txn = storage.begin_write_txn().expect("txn");
        crate::catalog::bump_table_generation_in_txn(&txn, "ev").expect("bump");
        commit_log::note_table(&txn, "ev");
        {
            let mut t = CapturingTable::open(&txn, def).expect("open");
            t.insert(("tenant", 3u64), b"new".as_slice())
                .expect("insert");
        }
        if raw_update {
            // 捕捉を通さない更新（行数は変わらない）。
            let mut t = txn.open_table(def).expect("raw open");
            t.insert(("tenant", 1u64), b"sneaky".as_slice())
                .expect("update");
        }
        crate::recovery::commit_boundary::commit(txn)
    };
    // 基底に 2 行置く（捕捉つき）。
    let txn = storage.begin_write_txn().expect("txn");
    crate::catalog::bump_table_generation_in_txn(&txn, "ev").expect("bump");
    commit_log::note_table(&txn, "ev");
    {
        let mut t = CapturingTable::open(&txn, def).expect("open");
        t.insert(("tenant", 1u64), b"a".as_slice()).expect("insert");
        t.insert(("tenant", 2u64), b"b".as_slice()).expect("insert");
    }
    crate::recovery::commit_boundary::commit(txn).expect("seed");
    write(false).expect("captured write passes the oracle");

    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| write(true)));
    let payload = outcome.expect_err("the oracle must reject the uncaptured update");
    let msg = payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_string()))
        .unwrap_or_default();
    assert!(msg.contains("change log oracle mismatch"), "{msg}");
}

// ---- 有効化の境界（D8）----

/// 有効にした DB を有効にしないまま開くと書き込みを拒否し（読み取りは通す）、有効にして開き直すと
/// 記録が連続して続く。拒否は世代もレコードも動かさない。
#[test]
fn a_database_with_a_change_log_refuses_writes_unless_it_is_enabled() {
    use crate::storage::RowInput;
    let (s, storage) = begin("oracle-sticky");
    let row = |e: &'static [f32]| RowInput {
        tenant_id: "tenant-a",
        visibility: Visibility::Public,
        embedding: e,
        metadata: &[],
    };
    storage.put(1, &row(&[0.1, 0.2])).expect("put");
    drop(storage);

    // 有効にしない起動: 読めるが書けない。
    let plain = Storage::open(&s.path).expect("reopen");
    assert!(plain.change_log_required());
    assert!(plain.get("tenant-a", 1).is_ok(), "reads are unaffected");
    let before = plain.current_generation().expect("gen");
    let err = plain.put(2, &row(&[0.3, 0.4])).expect_err("write refused");
    assert!(matches!(
        err,
        crate::storage::StorageError::CommitFootprintUnrecordable
    ));
    assert_eq!(plain.current_generation().expect("gen"), before);
    drop(plain);

    // 有効にした起動: 記録が続く。
    let mut again = Storage::open(&s.path).expect("reopen");
    again.enable_change_log().expect("re-enable");
    assert!(!again.change_log_required());
    again.put(2, &row(&[0.3, 0.4])).expect("put");
    drop(again);
    assert_eq!(finish(s), 2);
}

/// 無効のまま世代が進んだ区間（LSN の欠落）がある DB は、有効化を拒否し、書き込みも拒否されたまま。
#[test]
fn re_enabling_refuses_a_gap_in_the_log() {
    use crate::storage::RowInput;
    let (s, storage) = begin("oracle-gap");
    let row = RowInput {
        tenant_id: "tenant-a",
        visibility: Visibility::Public,
        embedding: &[0.1, 0.2],
        metadata: &[],
    };
    storage.put(1, &row).expect("put");
    drop(storage);

    // 変更ログを知らない書き手（旧版・別ツール）が世代を進めた状況を、素の redb で再現する。
    {
        let raw = Storage::open(&s.path).expect("open");
        let txn = raw.db.begin_write().expect("begin");
        crate::storage::prepare_generation_bump(&txn).expect("bump");
        txn.commit().expect("commit");
    }

    let mut again = Storage::open(&s.path).expect("reopen");
    assert!(again.enable_change_log().is_err(), "the gap is refused");
    assert!(again.change_log_required(), "writes stay refused");
    assert!(again.put(2, &row).is_err());
}

/// 初回の有効化は現在の世代を起点にし、レコードを生まない。旧形式の表の移行は、有効にした DB では
/// open ではなく有効化の直後（記録される状態）で行われ、LSN の欠落を作らない。
#[test]
fn legacy_table_migration_is_recorded_when_the_log_is_enabled() {
    use crate::catalog::{ColumnDef, ColumnType, TableSchema};
    let (s, storage) = begin("oracle-migration");
    storage
        .create_table(&TableSchema::new(
            "legacy",
            vec![ColumnDef::new("embedding", ColumnType::Vector(2), false)],
        ))
        .expect("legacy-format table");
    let gen_after_create = storage.current_generation().expect("gen");
    drop(storage);

    let plain = Storage::open(&s.path).expect("reopen");
    assert_eq!(
        plain.current_generation().expect("gen"),
        gen_after_create,
        "open must not commit on a database with a change log"
    );
    drop(plain);

    let mut again = Storage::open(&s.path).expect("reopen");
    again.enable_change_log().expect("enable");
    assert!(
        again.current_generation().expect("gen") > gen_after_create,
        "the deferred migration commits once the log is enabled"
    );
    drop(again);
    // 作成とその後の移行がどちらもレコードになり、再生結果が一致する。
    assert!(finish(s) >= 2);
}

// ---- 層 2 が呼ぶ世代の差分検出（突き合わせ実装が点引きと同じ結果を返す）----

/// 確定側の世代表と書き込み側を整列して突き合わせる実装が、表ごとの点引きと同じ集合を返す
/// （更新・新規・変化なし・確定側にだけ在る表・世代表が未作成の確定側）。
#[test]
fn changed_table_generations_matches_the_per_table_lookup() {
    use super::CaptureWriteTxn as _;
    use crate::catalog::{bump_table_generation_in_txn, table_generation_in_txn};
    let reference = |txn: &redb::WriteTransaction, base: &redb::ReadTransaction| {
        let names = ["a", "b", "c", "d", "e", "zz", "A", "ab"];
        let mut out: Vec<String> = names
            .iter()
            .filter(|n| {
                table_generation_in_txn(txn, n).expect("write side")
                    != table_generation_in_txn(base, n).expect("base side")
            })
            .map(|n| (*n).to_string())
            .collect();
        out.sort();
        out
    };
    // SQL-38 の commit 記録（別機構）の足跡も組にして積む。
    let bump = |txn: &crate::storage::GatedWriteTxn, n: &str| {
        bump_table_generation_in_txn(txn, n).expect("bump");
        crate::storage::commit_log::note_table(txn, n);
    };
    let (_s, storage) = begin("oracle-changed-gens");

    // 確定側に世代表が無い状態。
    {
        let base = storage.db.begin_read().expect("base");
        let txn = storage.begin_write_txn().expect("txn");
        bump(&txn, "b");
        bump(&txn, "a");
        let mut got =
            crate::catalog::changed_table_generations_in_write_txn(&txn, &base).expect("changed");
        got.sort();
        assert_eq!(got, reference(&txn, &base));
        assert_eq!(got, vec!["a".to_string(), "b".to_string()]);
        crate::recovery::commit_boundary::commit(txn).expect("commit");
    }
    // 確定側に a・b・c・e が在る状態から、b を更新・d を新規・c を削除・a と e は変えない。
    {
        let txn = storage.begin_write_txn().expect("txn");
        for n in ["c", "e", "zz"] {
            bump(&txn, n);
        }
        crate::recovery::commit_boundary::commit(txn).expect("commit");
    }
    let base = storage.db.begin_read().expect("base");
    let txn = storage.begin_write_txn().expect("txn");
    bump(&txn, "b");
    bump(&txn, "d");
    bump(&txn, "ab");
    {
        let mut t = (*txn)
            .open_table_logged(crate::catalog::TABLE_GENERATION_TABLE)
            .expect("open");
        t.remove("c").expect("remove");
    }
    let mut got =
        crate::catalog::changed_table_generations_in_write_txn(&txn, &base).expect("changed");
    got.sort();
    // 削除された表（確定側にだけ在る）は書き込み側の走査に現れない: 従来の点引きの意味と同じ。
    let mut expected = reference(&txn, &base);
    expected.retain(|n| n != "c");
    assert_eq!(got, expected);
    assert_eq!(
        got,
        vec!["ab".to_string(), "b".to_string(), "d".to_string()]
    );
    drop(txn);
}

// ---- 有効にした DB をフラグなしで開いたときの拒否の経路 ----

/// SQL の INSERT・DDL と `put_batch` は `54000` 系で拒否され（durable な書き込みも世代の進みも無い）、
/// SELECT と一貫スナップショットの書き出し（`backup` の本体）は通る。
#[test]
fn every_write_path_is_refused_without_the_flag_but_reads_and_snapshots_pass() {
    use crate::storage::RowInput;
    let (s, storage) = begin("oracle-refusal");
    {
        let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
        let mut session = SessionState::default();
        session.allow_ddl();
        run_sql(
            &core,
            "tenant-a",
            &mut session,
            &[
                "CREATE TABLE t (id BIGINT PRIMARY KEY, v VECTOR(2))",
                "INSERT INTO t (id, v) VALUES (1, '[0.1,0.2]')",
            ],
        );
    }

    // 有効にしない起動: put_batch は拒否される。
    let plain = Storage::open(&s.path).expect("reopen");
    let before = plain.current_generation().expect("gen");
    let row = RowInput {
        tenant_id: "tenant-a",
        visibility: Visibility::Public,
        embedding: &[0.1, 0.2],
        metadata: &[],
    };
    let err = plain.put_batch(&[(5, row)]).expect_err("put_batch refused");
    assert!(matches!(
        err,
        crate::storage::StorageError::CommitFootprintUnrecordable
    ));
    // 出力先の親は共有でない（0700）ディレクトリにする（Issue #3135）。
    let snap_dir = private_dir("oracle-refusal-snapshot");
    let snap = snap_dir.path().join("snap.redb");
    plain.export_snapshot(&snap).expect("snapshot is a read");
    drop(plain);

    // SQL: INSERT と DDL は 54000、SELECT は通る。
    let core = EngineCore::from_storage(
        Storage::open(&s.path).expect("reopen"),
        Box::new(CpuScalarProvider),
    );
    let c = ctx("tenant-a");
    let mut session = SessionState::default();
    session.allow_ddl();
    for sql in [
        "INSERT INTO t (id, v) VALUES (2, '[0.3,0.4]')",
        "CREATE TABLE u (id BIGINT PRIMARY KEY, v VECTOR(2))",
    ] {
        let err = core
            .execute_sql_in_session(&c, &mut session, sql)
            .expect_err("refused");
        assert_eq!(err.wire_code(), "54000", "{sql}");
    }
    core.execute_sql_in_session(&c, &mut session, "SELECT id FROM t")
        .expect("reads are unaffected");
    drop(core);
    let storage = Storage::open(&s.path).expect("reopen");
    assert_eq!(storage.current_generation().expect("gen"), before);
    drop(storage);
    assert_eq!(finish(s) as u64, before);
}

// ---- shape の符号化そのものの検査（記録・突き合わせ・再生と別の読み方）----

/// 記録・突き合わせ・再生は同じ `table_image` の読み取り（shape）を共有するため、符号化そのものの誤りは
/// 3 つとも同じ向きにずれて見逃しうる。行ストアの実体を素の redb で直接読み、キーと値のバイト列が
/// 再生結果と一致することを確かめる。
#[test]
fn replayed_row_store_matches_a_direct_raw_redb_read() {
    let (s, storage) = begin("oracle-raw-bytes");
    {
        let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
        let mut session = SessionState::default();
        session.allow_ddl();
        run_sql(
            &core,
            "tenant-a",
            &mut session,
            &[
                "CREATE TABLE ev (id BIGINT PRIMARY KEY, v VECTOR(2), note TEXT)",
                "INSERT INTO ev (id, v, note) VALUES (1, '[0.1,0.2]', 'a'), (2, '[0.3,0.4]', 'b')",
                "UPDATE ev SET note = 'z' WHERE id = 2",
                "DELETE FROM ev WHERE id = 1",
                "INSERT INTO ev (id, v, note) VALUES (3, '[0.5,0.6]', 'c')",
            ],
        );
    }
    let storage = Storage::open(&s.path).expect("reopen");
    let recs = records(&storage);
    drop(storage);
    let replayed = oracle::replay(s.start.clone(), s.start_gen, &recs).expect("replay");
    let physical = crate::catalog::user_rows_physical_name("ev");
    let (_, model_rows) = replayed.get(&physical).expect("row store replayed");

    let db = redb::Database::open(&s.path).expect("raw open");
    let read = db.begin_read().expect("read");
    let table = read
        .open_table(crate::catalog::user_rows_table_def(&physical))
        .expect("raw typed open");
    let mut raw: std::collections::BTreeMap<Vec<u8>, Vec<u8>> = std::collections::BTreeMap::new();
    for entry in table.iter().expect("iter") {
        let (k, v) = entry.expect("entry");
        let key = <(&str, u64) as redb::Value>::as_bytes(&k.value()).to_vec();
        raw.insert(key, v.value().to_vec());
    }
    assert_eq!(raw.len(), 2, "rows 2 and 3 remain");
    assert_eq!(&raw, model_rows, "the replayed bytes equal the raw bytes");
    drop(table);
    drop(read);
    drop(db);
    finish(s);
}
// ---- 刈り込みを挟む場面（Issue #3095。ベースのスナップショットから再生する） ----

/// 刈り込み場面の結果。
struct Pruned {
    applied: usize,
    pruned: u64,
    first_lsn: Option<u64>,
    base_lsn: u64,
    old_path_replay_failed: bool,
}

/// W1（作成と INSERT）→ ベース B → W2（4 件）→ アーカイブ（保持 `retain` 件）→ W3（4 件）→ 後始末。
fn pruned_scenario(label: &str, retain: u64) -> Pruned {
    let (s, storage) = begin(label);
    let archive = private_dir("oracle-prune-arc");
    let mut session = SessionState::default();
    session.allow_ddl();
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    run_sql(
        &core,
        "tenant-a",
        &mut session,
        &[
            "CREATE TABLE ev (id BIGINT PRIMARY KEY, v VECTOR(2), note TEXT)",
            "INSERT INTO ev (id, v, note) VALUES (1, '[0.1,0.2]', 'a')",
            "INSERT INTO ev (id, v, note) VALUES (2, '[0.3,0.4]', 'b')",
        ],
    );
    let (base, base_lsn) = base_point(core.storage_for_test());
    run_sql(
        &core,
        "tenant-a",
        &mut session,
        &[
            "UPDATE ev SET note = 'u' WHERE id = 1",
            "DELETE FROM ev WHERE id = 2",
            "INSERT INTO ev (id, v, note) VALUES (3, '[0.5,0.6]', 'c')",
            "INSERT INTO ev (id, v, note) VALUES (4, '[0.7,0.8]', 'd')",
        ],
    );
    let mut opts = crate::storage::ArchiveOptions::new(archive.path());
    opts.retain_records = Some(retain);
    let report = core
        .storage_for_test()
        .archive_change_log(&opts)
        .expect("archive");
    let first_lsn = row_lsns(core.storage_for_test()).first().copied();
    run_sql(
        &core,
        "tenant-a",
        &mut session,
        &[
            "ALTER TABLE ev ADD COLUMN extra TEXT",
            "CREATE TABLE tmp2 (id BIGINT PRIMARY KEY)",
            "INSERT INTO tmp2 (id) VALUES (1)",
            "DROP TABLE tmp2",
        ],
    );
    let old_path_replay_failed = oracle::replay(
        s.start.clone(),
        s.start_gen,
        &records(core.storage_for_test()),
    )
    .is_err();
    drop(core);
    let applied = finish_from(s, base, base_lsn);
    Pruned {
        applied,
        pruned: report.pruned_records,
        first_lsn,
        base_lsn,
        old_path_replay_failed,
    }
}

/// 保持 6 件でベースと保持行が重なる場面。従来の全行再生は成り立たず、ベースからの再生が通る。
#[test]
fn replay_from_base_after_pruning_with_overlap() {
    let p = pruned_scenario("oracle-prune-overlap", 6);
    assert!(p.pruned > 0, "something was pruned");
    assert!(p.first_lsn.is_some_and(|l| l <= p.base_lsn));
    assert!(
        p.old_path_replay_failed,
        "the full-log replay no longer holds"
    );
    assert_eq!(p.applied, 4 + 4, "W2 (4) and W3 (4) after the base");
}

/// 検出力の負例。刈り込みがベースを越えると、ベースからの再生は拒否される（黙って通さない）。
#[test]
fn replay_from_base_rejects_pruning_beyond_the_base() {
    let (s, storage) = begin("oracle-prune-beyond");
    let archive = private_dir("oracle-prune-beyond-arc");
    let mut session = SessionState::default();
    session.allow_ddl();
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    run_sql(
        &core,
        "tenant-a",
        &mut session,
        &[
            "CREATE TABLE ev (id BIGINT PRIMARY KEY, v VECTOR(2))",
            "INSERT INTO ev (id, v) VALUES (1, '[0.1,0.2]')",
        ],
    );
    let (base, base_lsn) = base_point(core.storage_for_test());
    run_sql(
        &core,
        "tenant-a",
        &mut session,
        &[
            "INSERT INTO ev (id, v) VALUES (2, '[0.3,0.4]')",
            "INSERT INTO ev (id, v) VALUES (3, '[0.5,0.6]')",
        ],
    );
    let mut opts = crate::storage::ArchiveOptions::new(archive.path());
    // 保持 1 件: B + 1 も刈り込まれ、先頭は B + 2 になる。
    opts.retain_records = Some(1);
    core.storage_for_test()
        .archive_change_log(&opts)
        .expect("archive");
    assert_eq!(row_lsns(core.storage_for_test()), vec![base_lsn + 2]);
    let err = oracle::verify_log_replay_from(core.storage_for_test(), base.clone(), base_lsn)
        .expect_err("a gap after the base must be rejected");
    assert!(err.contains("pruned beyond the base"), "{err}");
    // ベースの内容が B と食い違う場合も一致しない。
    let mut wrong = base;
    for (_, rows) in wrong.values_mut() {
        rows.clear();
    }
    assert!(
        oracle::verify_log_replay_from(core.storage_for_test(), wrong, base_lsn + 1).is_err(),
        "a wrong base must not pass"
    );
    drop(core);
    drop(s);
}

/// 全件刈り込み（保持 0 件）と利用者の commit を交互に 2 往復挟んでも通る。
#[test]
fn replay_from_base_after_full_pruning_repeated() {
    let (s, storage) = begin("oracle-prune-full");
    let archive = private_dir("oracle-prune-full-arc");
    let mut session = SessionState::default();
    session.allow_ddl();
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    run_sql(
        &core,
        "tenant-a",
        &mut session,
        &[
            "CREATE TABLE ev (id BIGINT PRIMARY KEY, v VECTOR(2), note TEXT)",
            "INSERT INTO ev (id, v, note) VALUES (1, '[0.1,0.2]', 'a')",
            "UPDATE ev SET note = 'u' WHERE id = 1",
        ],
    );
    let (base, base_lsn) = base_point(core.storage_for_test());
    let mut opts = crate::storage::ArchiveOptions::new(archive.path());
    opts.retain_records = Some(0);
    let r = core
        .storage_for_test()
        .archive_change_log(&opts)
        .expect("archive");
    assert!(r.pruned_records > 0);
    assert!(row_lsns(core.storage_for_test()).is_empty());
    oracle::verify_log_replay_from(core.storage_for_test(), base.clone(), base_lsn)
        .expect("an empty log replays to the base");
    // 刈り込みのたびに、刈り込む直前の状態を新しいベースにする（古いベースだと間の区間が欠ける）。
    let (mut base, mut base_lsn) = (base, base_lsn);
    for i in 0..2 {
        let sql = format!(
            "INSERT INTO ev (id, v, note) VALUES ({}, '[0.5,0.6]', 'w')",
            10 + i
        );
        run_sql(&core, "tenant-a", &mut session, &[&sql]);
        (base, base_lsn) = base_point(core.storage_for_test());
        core.storage_for_test()
            .archive_change_log(&opts)
            .expect("archive again");
    }
    run_sql(
        &core,
        "tenant-a",
        &mut session,
        &["INSERT INTO ev (id, v, note) VALUES (99, '[0.1,0.1]', 'z')"],
    );
    drop(core);
    let applied = finish_from(s, base, base_lsn);
    assert!(applied >= 1, "records after the base: {applied}");
}

/// 変更ログ有効な fixture（`setup` を流した後）を、frame のキー数上限 `max_keys` つきで開き直し、`steps` を
/// 1 つの明示 Tx として流す。失敗した文と wire_code（成功なら `None`）を返す。成功時は記録の再生と最終状態の
/// 一致を `finish_from` で照合する（欠落があれば `prepare` の oracle も panic する）。
fn run_with_key_limit(
    label: &str,
    max_keys: usize,
    setup: &[String],
    steps: &[&str],
) -> Option<(String, &'static str)> {
    run_with_limits(
        label,
        super::CaptureLimits {
            max_keys,
            max_payload_bytes: 64 * 1024,
            ..super::CaptureLimits::default()
        },
        setup,
        steps,
    )
}

/// [`run_with_key_limit`] の一般形（frame の上限を丸ごと注入する）。`!` で始まる文はエラーになることを期待して
/// 流し（`FailedRecoverable` からの復帰の検査用）、エラーにならなければ panic する。
fn run_with_limits(
    label: &str,
    limits: super::CaptureLimits,
    setup: &[String],
    steps: &[&str],
) -> Option<(String, &'static str)> {
    // 準備は変更ログを有効にせず流す（行の投入が上限を超えないように）。
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let core = EngineCore::from_storage(
        Storage::open(&path).expect("open"),
        Box::new(CpuScalarProvider),
    );
    let mut session = SessionState::default();
    session.allow_ddl();
    for sql in setup {
        core.execute_sql_in_session(&ctx("tenant-a"), &mut session, sql)
            .unwrap_or_else(|e| panic!("{sql}: {:?}", e.wire_code()));
    }
    drop(core);
    let mut storage = Storage::open(&guard.0).expect("reopen with limits");
    storage
        .enable_change_log_with(limits)
        .expect("enable with limits");
    let (base, base_lsn) = base_point(&storage);
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let failure = {
        let c = ctx("tenant-a");
        let mut txn = core.new_session_transaction();
        steps.iter().find_map(|sql| {
            let result =
                core.execute_sql_in_txn(&c, &mut session, &mut txn, sql.trim_start_matches('!'));
            if sql.starts_with('!') {
                assert!(result.is_err(), "{sql} must fail");
                return None;
            }
            result.err().map(|e| ((*sql).to_string(), e.wire_code()))
        })
    };
    drop(core);
    if failure.is_none() {
        let scenario = Scenario {
            path: guard.0.clone(),
            _guard: guard,
            start: base.clone(),
            start_gen: base_lsn,
        };
        assert!(finish_from(scenario, base, base_lsn) >= 1);
    }
    failure
}

/// Issue #3644: 同名の GIN 索引を別の列で作り直した Tx の、savepoint への `ROLLBACK TO` の差分の再適用が、
/// 変更ログのキーを積まない。作り直した索引の物理表は savepoint 時点に在り、基底にだけ在る旧索引のキーが
/// 再適用の `removes` に入る。frame へ積むと `max_keys` を超え、上限内の Tx の COMMIT が `54000` で拒否された。
/// `ROLLBACK TO` を含まない同じ手順が通る最小の上限 `M0` で、`ROLLBACK TO` を含む手順も通り（`M0` が旧索引のキー数
/// より小さく、修正前なら必ず溢れる fixture）、`M0 - 1` では両方とも COMMIT が `54000` になる。
#[test]
fn rollback_to_replay_of_a_recreated_gin_index_does_not_push_keys_over_the_key_limit() {
    const DOCS: u64 = 300;
    let mut setup = vec![
        "CREATE TABLE big (id BIGINT PRIMARY KEY, body TEXT)".to_string(),
        "CREATE TABLE g (id BIGINT PRIMARY KEY, doc_a JSONB, doc_b JSONB)".to_string(),
    ];
    for chunk in 0..DOCS.div_ceil(50) {
        let values: Vec<String> = (0..50u64)
            .map(|i| chunk * 50 + i)
            .map(|id| format!("({id}, '{{\"k{id}\": {id}}}', NULL)"))
            .collect();
        setup.push(format!(
            "INSERT INTO g (id, doc_a, doc_b) VALUES {}",
            values.join(", ")
        ));
    }
    setup.push("CREATE INDEX g_i ON g USING gin (doc_a)".to_string());
    // DROP 済みの Tx は後続の DML を受理しないことがあるため、書き込み（writer の取得）を索引の作り直しの前に置く。
    let head = [
        "BEGIN",
        "INSERT INTO big (id, body) VALUES (1002, 'z')",
        "DROP INDEX g_i",
        "CREATE INDEX g_i ON g USING gin (doc_b)",
    ];
    let reference: Vec<&str> = head.iter().copied().chain(["COMMIT"]).collect();
    let with_rollback: Vec<&str> = head
        .iter()
        .copied()
        .chain(["SAVEPOINT s", "ROLLBACK TO s", "COMMIT"])
        .collect();
    let m0 = first_true(1, 4000, |m| {
        run_with_key_limit("oracle-gin-keys-ref-probe", m, &setup, &reference).is_none()
    });
    assert!(
        m0 < usize::try_from(DOCS).expect("docs"),
        "the fixture must overflow if the replay pushed the old index keys: m0={m0}"
    );
    assert_eq!(
        run_with_key_limit("oracle-gin-keys-rollback-at", m0, &setup, &with_rollback),
        None,
        "ROLLBACK TO fits at the same limit as the reference"
    );
    assert_eq!(
        run_with_key_limit(
            "oracle-gin-keys-rollback-below",
            m0 - 1,
            &setup,
            &with_rollback
        ),
        Some(("COMMIT".to_string(), "54000")),
    );
}
// ---- Issue #3709: ROLLBACK TO が変更ログのキー・上限超過の状態を savepoint 時点へ戻す ----

/// 変更ログ（#3709）の境界テスト用の準備。`t`（行 100 を 1 件）と、DROP 用の `x`〜`u`（同）を作る。
fn rollback_limit_setup() -> Vec<String> {
    let mut setup = Vec::new();
    for t in ["t", "x", "y", "z", "u"] {
        setup.push(format!(
            "CREATE TABLE {t} (id BIGINT PRIMARY KEY, n INTEGER)"
        ));
        setup.push(format!("INSERT INTO {t} (id, n) VALUES (100, 100)"));
    }
    setup
}

/// `t` へ新規行を `from..to` の id で入れる 1 文。
fn insert_range(from: u64, to: u64) -> String {
    let values: Vec<String> = (from..to).map(|id| format!("({id}, {id})")).collect();
    format!("INSERT INTO t (id, n) VALUES {}", values.join(", "))
}

const BOUNDARY_LABEL: &str = "oracle-rollback-limit";

/// `limits_at(m)` で `reference` が通る最小の `m`（`M0`）を実測する。
fn minimal_limit(
    setup: &[String],
    reference: &[&str],
    limits_at: impl Fn(usize) -> super::CaptureLimits,
) -> usize {
    first_true(1, 20_000, |m| {
        run_with_limits(BOUNDARY_LABEL, limits_at(m), setup, reference).is_none()
    })
}

/// `with_rollback`（`ROLLBACK TO` で取り消した文を含む手順）が `reference`（その区間なし）と同じ上限 `M0` で通り、
/// `M0 - 1` では COMMIT が `54000` になることを固定する。`without_rollback`（取り消さずに残す手順）は `M0` で
/// COMMIT が `54000` になる（fixture が修正前なら必ず溢れる大きさであることの確認）。
fn assert_boundary(
    setup: &[String],
    reference: &[&str],
    with_rollback: &[&str],
    without_rollback: &[&str],
    limits_at: impl Fn(usize) -> super::CaptureLimits + Copy,
) {
    let m0 = minimal_limit(setup, reference, limits_at);
    assert!(m0 >= 2, "m0={m0}");
    assert_eq!(
        run_with_limits(BOUNDARY_LABEL, limits_at(m0), setup, without_rollback),
        Some(("COMMIT".to_string(), "54000")),
        "the fixture must overflow at m0={m0} without ROLLBACK TO"
    );
    assert_eq!(
        run_with_limits(BOUNDARY_LABEL, limits_at(m0), setup, with_rollback),
        None,
        "ROLLBACK TO fits at the same limit as the reference (m0={m0})"
    );
    assert_eq!(
        run_with_limits(BOUNDARY_LABEL, limits_at(m0 - 1), setup, with_rollback),
        Some(("COMMIT".to_string(), "54000")),
        "one below m0 is still refused"
    );
}

fn keys_limit(m: usize) -> super::CaptureLimits {
    super::CaptureLimits {
        max_keys: m,
        ..super::CaptureLimits::default()
    }
}

fn key_bytes_limit(m: usize) -> super::CaptureLimits {
    super::CaptureLimits {
        max_key_bytes: m,
        ..super::CaptureLimits::default()
    }
}

fn events_limit(m: usize) -> super::CaptureLimits {
    super::CaptureLimits {
        max_events: m,
        ..super::CaptureLimits::default()
    }
}

/// savepoint の前に 1 行・後に大量の行を書いて `ROLLBACK TO` した Tx の手順の組（参照・取り消しあり・取り消しなし）。
fn bulk_rollback_steps(bulk: &str) -> (Vec<String>, Vec<String>, Vec<String>) {
    let head = ["BEGIN", "INSERT INTO t (id, n) VALUES (1, 1)"];
    let build = |mid: &[&str]| -> Vec<String> {
        head.iter()
            .chain(mid)
            .chain(&["COMMIT"])
            .map(|s| s.to_string())
            .collect()
    };
    (
        build(&[]),
        build(&["SAVEPOINT s", bulk, "ROLLBACK TO s"]),
        build(&["SAVEPOINT s", bulk]),
    )
}

fn as_strs(v: &[String]) -> Vec<&str> {
    v.iter().map(String::as_str).collect()
}

/// キー数の上限（`max_keys`）。取り消した文の分のキーは `ROLLBACK TO` で外れ、COMMIT が `54000` にならない。
#[test]
fn rollback_to_releases_the_key_count_overflow_of_the_undone_statement() {
    let bulk = insert_range(1000, 1060);
    let (reference, with_rollback, without_rollback) = bulk_rollback_steps(&bulk);
    assert_boundary(
        &rollback_limit_setup(),
        &as_strs(&reference),
        &as_strs(&with_rollback),
        &as_strs(&without_rollback),
        keys_limit,
    );
}

/// キーのバイト数の上限（`max_key_bytes`）。
#[test]
fn rollback_to_releases_the_key_bytes_overflow_of_the_undone_statement() {
    let bulk = insert_range(1000, 1060);
    let (reference, with_rollback, without_rollback) = bulk_rollback_steps(&bulk);
    assert_boundary(
        &rollback_limit_setup(),
        &as_strs(&reference),
        &as_strs(&with_rollback),
        &as_strs(&without_rollback),
        key_bytes_limit,
    );
}

/// 表イベントの上限（`max_events`）。savepoint より前の DROP 1 件のイベントは残り、後の DROP 3 件は外れる。
#[test]
fn rollback_to_releases_the_event_overflow_of_the_undone_drops() {
    let head: [&'static str; 3] = [
        "BEGIN",
        "INSERT INTO t (id, n) VALUES (1, 1)",
        "DROP TABLE x",
    ];
    let drops: [&'static str; 3] = ["DROP TABLE y", "DROP TABLE z", "DROP TABLE u"];
    let build = |mid: &[&'static str]| -> Vec<&'static str> {
        head.iter()
            .copied()
            .chain(mid.iter().copied())
            .chain(["COMMIT"])
            .collect()
    };
    let reference = build(&[]);
    let with_rollback = build(&[&["SAVEPOINT s"], &drops[..], &["ROLLBACK TO s"]].concat());
    let without_rollback = build(&[&["SAVEPOINT s"], &drops[..]].concat());
    assert_boundary(
        &rollback_limit_setup(),
        &reference,
        &with_rollback,
        &without_rollback,
        events_limit,
    );
}

/// 上限超過で積んだ内容を捨てない（fail-open の回避）。savepoint より前の同名の DROP と再作成の記録は、
/// 後の上限超過を `ROLLBACK TO` した後も残り、記録の再生が最終状態と一致する（`run_with_limits` が照合する）。
#[test]
fn rollback_to_keeps_events_before_the_savepoint_when_the_limit_was_exceeded_after_it() {
    let head = [
        "BEGIN",
        "INSERT INTO t (id, n) VALUES (1, 1)",
        "DROP TABLE x",
        "CREATE TABLE x (id BIGINT PRIMARY KEY, n INTEGER)",
    ];
    let drops = ["DROP TABLE y", "DROP TABLE z", "DROP TABLE u"];
    let reference: Vec<&str> = head.iter().copied().chain(["COMMIT"]).collect();
    let with_rollback: Vec<&str> = head
        .iter()
        .copied()
        .chain(["SAVEPOINT s"])
        .chain(drops)
        .chain(["ROLLBACK TO s", "COMMIT"])
        .collect();
    let setup = rollback_limit_setup();
    let m0 = minimal_limit(&setup, &reference, events_limit);
    assert_eq!(
        run_with_limits(BOUNDARY_LABEL, events_limit(m0), &setup, &with_rollback),
        None
    );
}

/// savepoint より前に上限を超えた Tx は、`ROLLBACK TO` の後も COMMIT が `54000`（下ろさない）。
#[test]
fn rollback_to_keeps_an_overflow_raised_before_the_savepoint() {
    let bulk = insert_range(1000, 1060);
    let steps = [
        "BEGIN",
        "INSERT INTO t (id, n) VALUES (1, 1)",
        bulk.as_str(),
        "SAVEPOINT s",
        "INSERT INTO t (id, n) VALUES (2, 2)",
        "ROLLBACK TO s",
        "COMMIT",
    ];
    assert_eq!(
        run_with_limits(
            BOUNDARY_LABEL,
            keys_limit(10),
            &rollback_limit_setup(),
            &steps
        ),
        Some(("COMMIT".to_string(), "54000"))
    );
}

/// 入れ子。外側の savepoint の後に上限を超えた後で作った内側の savepoint への `ROLLBACK TO` では下りず、
/// 外側への `ROLLBACK TO` で下りて COMMIT が通る。
#[test]
fn rollback_to_nested_savepoints_lower_the_overflow_only_at_the_outer_one() {
    let bulk = insert_range(1000, 1060);
    let setup = rollback_limit_setup();
    let (reference, _, _) = bulk_rollback_steps(&bulk);
    let m0 = minimal_limit(&setup, &as_strs(&reference), keys_limit);
    let head = [
        "BEGIN",
        "INSERT INTO t (id, n) VALUES (1, 1)",
        "SAVEPOINT outer_s",
        bulk.as_str(),
        "SAVEPOINT inner_s",
        "ROLLBACK TO inner_s",
    ];
    let inner_only: Vec<&str> = head.iter().copied().chain(["COMMIT"]).collect();
    assert_eq!(
        run_with_limits(BOUNDARY_LABEL, keys_limit(m0), &setup, &inner_only),
        Some(("COMMIT".to_string(), "54000"))
    );
    let outer: Vec<&str> = head
        .iter()
        .copied()
        .chain(["ROLLBACK TO outer_s", "COMMIT"])
        .collect();
    assert_eq!(
        run_with_limits(BOUNDARY_LABEL, keys_limit(m0), &setup, &outer),
        None
    );
}

/// writer を取る前の savepoint（水位 0）への `ROLLBACK TO` でも、後に積んだキーが外れて COMMIT が通る。
#[test]
fn rollback_to_a_savepoint_before_the_writer_releases_the_overflow() {
    let bulk = insert_range(1000, 1060);
    let setup = rollback_limit_setup();
    let (reference, _, _) = bulk_rollback_steps(&bulk);
    let m0 = minimal_limit(&setup, &as_strs(&reference), keys_limit);
    let steps = [
        "BEGIN",
        "SAVEPOINT s",
        bulk.as_str(),
        "ROLLBACK TO s",
        "INSERT INTO t (id, n) VALUES (1, 1)",
        "COMMIT",
    ];
    assert_eq!(
        run_with_limits(BOUNDARY_LABEL, keys_limit(m0), &setup, &steps),
        None
    );
}

/// `FailedRecoverable` からの復帰。上限を超えた後に別の文がエラーになっても、`ROLLBACK TO` で復帰して COMMIT が通る。
#[test]
fn rollback_to_recovers_from_a_failed_statement_after_the_overflow() {
    let bulk = insert_range(1000, 1060);
    let setup = rollback_limit_setup();
    let (reference, _, _) = bulk_rollback_steps(&bulk);
    let m0 = minimal_limit(&setup, &as_strs(&reference), keys_limit);
    let steps = [
        "BEGIN",
        "INSERT INTO t (id, n) VALUES (1, 1)",
        "SAVEPOINT s",
        bulk.as_str(),
        "!INSERT INTO t (id, n) VALUES (1, 1)",
        "ROLLBACK TO s",
        "COMMIT",
    ];
    assert_eq!(
        run_with_limits(BOUNDARY_LABEL, keys_limit(m0), &setup, &steps),
        None
    );
}

/// 戻した後に上限ちょうどまで書き直すと通り、1 つ超えると `54000`。
#[test]
fn rollback_to_then_rewriting_up_to_the_limit_fits_and_one_more_is_refused() {
    let bulk = insert_range(1000, 1060);
    let setup = rollback_limit_setup();
    let two_rows = [
        "BEGIN",
        "INSERT INTO t (id, n) VALUES (1, 1)",
        "INSERT INTO t (id, n) VALUES (2, 2)",
        "COMMIT",
    ];
    let with_rollback = [
        "BEGIN",
        "INSERT INTO t (id, n) VALUES (1, 1)",
        "SAVEPOINT s",
        bulk.as_str(),
        "ROLLBACK TO s",
        "INSERT INTO t (id, n) VALUES (2, 2)",
        "COMMIT",
    ];
    let without_rollback = [
        "BEGIN",
        "INSERT INTO t (id, n) VALUES (1, 1)",
        "SAVEPOINT s",
        bulk.as_str(),
        "INSERT INTO t (id, n) VALUES (2, 2)",
        "COMMIT",
    ];
    assert_boundary(
        &setup,
        &two_rows,
        &with_rollback,
        &without_rollback,
        keys_limit,
    );
}
