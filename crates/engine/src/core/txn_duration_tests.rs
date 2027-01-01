//! 書き込みの占有を持つ Tx の時間の上限が、文の実行中にも効くことの単体テスト（SQL-31・SQL-46 ポインタ、Issue #4661。
//! 設計記録: `docs/design/explicit-transaction.md`）。
//!
//! 期限は実時間で待たず、確認点が読む時計（[`crate::interrupt::schedule_clock_jump`]）を進めて作る。上限を過ぎた文は
//! どれも `54000` になり、占有をその場で放し、何も残さない。占有を持たない Tx には効かない。

use super::*;
use crate::interrupt::{clock_reads, schedule_clock_jump, DeadlineScope, StatementDeadline};
use crate::kernel::CpuScalarProvider;
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::mode::SessionState;
use crate::sql::transaction::{
    transaction_limit_exceeded_error, SessionTransaction, TransactionStatus,
};
use crate::storage::Visibility;
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use std::time::{Duration, Instant};

/// 上限（既定 20 秒）を確実に過ぎる進み幅。
const JUMP: Duration = Duration::from_secs(3600);
const FIRST_WRITE: &str = "INSERT INTO other (id) VALUES (1)";

struct Conn<'a> {
    core: &'a EngineCore,
    ctx: PolicyContext,
    session: SessionState,
    txn: SessionTransaction<'a>,
}

impl<'a> Conn<'a> {
    fn new(core: &'a EngineCore) -> Self {
        let ctx = PolicyContext::with_visibilities("t1", [Visibility::Public, Visibility::Private])
            .expect("valid tenant");
        let mut session = SessionState::default();
        session.allow_ddl();
        core.load_session_udfs(&ctx, &mut session)
            .expect("load functions");
        Self {
            core,
            ctx,
            session,
            txn: core.new_session_transaction(),
        }
    }

    fn run(&mut self, sql: &str) -> Result<crate::sql::SqlOutcome, SqlSurfaceError> {
        self.core
            .execute_sql_in_txn(&self.ctx, &mut self.session, &mut self.txn, sql)
    }

    fn ok(&mut self, sql: &str) {
        self.run(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }

    /// `COPY ... FROM STDIN` の開始から確定まで。
    fn copy_from(&mut self, sql: &str, data: &[u8]) -> Result<(), SqlSurfaceError> {
        let batch = self.received(sql, data)?;
        self.commit_copy(batch)
    }

    /// データを受け取り終えた、確定の前の `COPY`。
    fn received(
        &mut self,
        sql: &str,
        data: &[u8],
    ) -> Result<crate::sql::copy::CopyInBatch, SqlSurfaceError> {
        let plan = self
            .core
            .begin_copy_in_txn(&self.ctx, &self.session, &mut self.txn, sql)?;
        let CopyPlan::From(mut copy) = plan else {
            panic!("expected COPY FROM");
        };
        copy.feed(data)?;
        copy.finish()
    }

    fn commit_copy(&mut self, batch: crate::sql::copy::CopyInBatch) -> Result<(), SqlSurfaceError> {
        self.core
            .commit_copy_in_txn_in_session(&self.ctx, &mut self.session, &mut self.txn, batch)
            .map(|_| ())
    }

    fn copy_to(&mut self, sql: &str) -> Result<(), SqlSurfaceError> {
        self.core
            .begin_copy_in_txn(&self.ctx, &self.session, &mut self.txn, sql)
            .map(|_| ())
    }
}

fn open(label: &str) -> (CleanupGuard, EngineCore) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let core = EngineCore::open(&path).expect("open");
    let mut c = Conn::new(&core);
    for sql in [
        "CREATE TABLE t (id INT PRIMARY KEY, a INT)",
        "CREATE TABLE other (id INT PRIMARY KEY)",
        "CREATE TABLE child (id INT PRIMARY KEY, p INT \
         REFERENCES t (id) DEFERRABLE INITIALLY DEFERRED)",
        "INSERT INTO t (id, a) VALUES (1, 1), (2, 2), (3, 3)",
        "CREATE FUNCTION spin(n INT) RETURNS INT LANGUAGE plpgsql AS \
         $$ DECLARE i INT := 0; BEGIN WHILE i < n LOOP i := i + 1; END LOOP; RETURN i; END $$",
    ] {
        c.ok(sql);
    }
    drop(c);
    (guard, core)
}

/// 文の途中で上限を過ぎた結果: `54000`・固定文言・復帰できない失敗状態・占有の解放。
fn assert_stopped(core: &EngineCore, c: &Conn<'_>, error: &SqlSurfaceError, what: &str) {
    assert_eq!(error.wire_code(), "54000", "{what}: {error:?}");
    assert_eq!(
        error.to_string(),
        transaction_limit_exceeded_error().to_string(),
        "{what}"
    );
    assert_eq!(c.txn.status(), TransactionStatus::Failed, "{what}");
    assert!(c.txn.write_txn().is_none(), "{what}");
    assert!(
        core.storage.begin_explicit_write_txn_nowait().is_ok(),
        "{what}: the writer is still held"
    );
}

type Step = fn(&mut Conn<'_>) -> Result<(), SqlSurfaceError>;

/// 占有を持つ Tx の、すべての種類の文。
const STATEMENTS: &[(&str, Step)] = &[
    ("scan", |c| c.run("SELECT id FROM t").map(drop)),
    ("aggregate", |c| c.run("SELECT COUNT(*) FROM t").map(drop)),
    ("function", |c| c.run("SELECT spin(100)").map(drop)),
    ("DO", |c| {
        c.run("DO $$ DECLARE i INT := 0; BEGIN WHILE i < 100 LOOP i := i + 1; END LOOP; END $$")
            .map(drop)
    }),
    ("INSERT", |c| {
        c.run("INSERT INTO t (id, a) VALUES (10, 10)").map(drop)
    }),
    ("INSERT SELECT", |c| {
        c.run("INSERT INTO t (id, a) SELECT id + 100, a FROM t")
            .map(drop)
    }),
    ("UPDATE", |c| {
        c.run("UPDATE t SET a = 9 WHERE a > 0").map(drop)
    }),
    ("DELETE", |c| c.run("DELETE FROM t WHERE a > 0").map(drop)),
    ("CREATE INDEX", |c| {
        c.run("CREATE UNIQUE INDEX t_a ON t (a)").map(drop)
    }),
    ("SET CONSTRAINTS", |c| {
        c.run("SET CONSTRAINTS ALL IMMEDIATE").map(drop)
    }),
    ("COPY FROM", |c| {
        c.copy_from("COPY t (id, a) FROM STDIN", b"10\t10\n11\t11\n")
    }),
    ("COPY TO", |c| c.copy_to("COPY t (id, a) TO STDOUT")),
];

#[test]
fn every_statement_stops_when_the_limit_passes_while_the_writer_is_held() {
    let (_g, core) = open("txn-duration-statements");
    for (what, step) in STATEMENTS {
        let mut c = Conn::new(&core);
        c.ok("BEGIN");
        c.ok("SAVEPOINT a");
        c.ok(FIRST_WRITE);
        if *what == "SET CONSTRAINTS" {
            c.ok("INSERT INTO child (id, p) VALUES (1, 1)");
        }
        let jump = schedule_clock_jump(0, JUMP);
        let error = step(&mut c).expect_err(what);
        drop(jump);
        assert_stopped(&core, &c, &error, what);
        let back = c.run("ROLLBACK TO SAVEPOINT a").expect_err(what);
        assert_eq!(back.wire_code(), "25P02", "{what}");
        c.ok("ROLLBACK");
        assert_eq!(rows(&core, "other"), 0, "{what}");
        assert_eq!(rows(&core, "t"), 3, "{what}");
    }
}

fn rows(core: &EngineCore, table: &str) -> usize {
    let mut c = Conn::new(core);
    match c.run(&format!("SELECT id FROM {table}")) {
        Ok(crate::sql::SqlOutcome::Query(result)) => result.rows.len(),
        other => panic!("{other:?}"),
    }
}

/// 占有を持たない Tx（読み取り専用・まだ書いていない・上限を過ぎた後の自動コミット）には効かず、時計も読まない。
#[test]
fn a_transaction_without_the_writer_is_not_affected() {
    let (_g, core) = open("txn-duration-reader");
    for begin in ["BEGIN READ ONLY", "BEGIN"] {
        for (what, step) in &STATEMENTS[..3] {
            let mut c = Conn::new(&core);
            c.ok(begin);
            let jump = schedule_clock_jump(0, JUMP);
            let before = clock_reads();
            step(&mut c).unwrap_or_else(|e| panic!("{begin} {what}: {e:?}"));
            assert_eq!(clock_reads(), before, "{begin} {what}");
            drop(jump);
            c.ok("COMMIT");
        }
    }
    let mut c = Conn::new(&core);
    let _jump = schedule_clock_jump(0, JUMP);
    c.ok("UPDATE t SET a = 9 WHERE a > 0");
}

/// 文の途中で占有を取ったら、そこから効く。時計をどの読み取りで進めても、結果は `54000` か、期限の前に終わった成功。
#[test]
fn a_writer_taken_in_the_middle_of_a_statement_is_covered() {
    let (_g, core) = open("txn-duration-midway");
    const BODY: &str = "DO $$ DECLARE i INT := 0; BEGIN \
        INSERT INTO other (id) VALUES (1); \
        WHILE i < 5000 LOOP i := i + 1; END LOOP; END $$";
    let mut c = Conn::new(&core);
    c.ok("BEGIN");
    let before = clock_reads();
    c.ok(BODY);
    let total = clock_reads() - before;
    c.ok("ROLLBACK");
    drop(c);
    assert!(total >= 4, "{total}");
    for after in 0..total {
        let mut c = Conn::new(&core);
        c.ok("BEGIN");
        let jump = schedule_clock_jump(after, JUMP);
        let error = c.run(BODY).expect_err("the limit passed");
        drop(jump);
        assert_stopped(&core, &c, &error, &format!("read {after}"));
        c.ok("ROLLBACK");
        assert_eq!(rows(&core, "other"), 0);
    }
}

/// 上限を過ぎた後に取れなかった占有は、待つ取得なら `54000`、待たない取得（`NOWAIT`・`SKIP LOCKED`）なら今までどおり。
#[test]
fn only_a_waiting_acquisition_reports_the_limit() {
    let (_g, core) = open("txn-duration-nowait");
    let mut holder = Conn::new(&core);
    holder.ok("BEGIN");
    holder.ok(FIRST_WRITE);
    let mut c = Conn::new(&core);
    c.ok("BEGIN");
    let _late = crate::interrupt::advance_clock(JUMP);
    assert_eq!(c.txn.try_ensure_writer(&c.ctx).ok(), Some(false));
    let code = |r: Result<(), SqlSurfaceError>| r.map_err(|e| e.wire_code());
    assert_eq!(code(c.txn.ensure_writer_with(&c.ctx, true)), Err("55P03"));
    assert_eq!(code(c.txn.ensure_writer_with(&c.ctx, false)), Err("54000"));
}

/// 走査が確認点の間隔（1,024 行）より長い文を、上限をどの時計の読み取りで過ぎても `54000` で止める。制約の検査・
/// 索引の作成・連鎖の途中で止まっても、別のエラー（`XX000` など）に化けない。
#[test]
fn long_scans_stop_with_the_same_error_wherever_the_limit_passes() {
    let (_g, core) = open("txn-duration-sweep");
    let values = |f: fn(usize) -> String| (0..2500).map(f).collect::<Vec<_>>().join(", ");
    let ids = values(|i| format!("({i}, {i})"));
    let fresh = values(|i| format!("({}, {i})", i + 10_000));
    let mut c = Conn::new(&core);
    for sql in [
        "CREATE TABLE p (id INT PRIMARY KEY, k INT UNIQUE)",
        "CREATE TABLE f (id INT PRIMARY KEY, k INT REFERENCES p (k))",
        "CREATE TABLE d (id INT PRIMARY KEY, \
         k INT REFERENCES p (k) ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED)",
        "CREATE TABLE n (id INT PRIMARY KEY, k INT)",
        &format!("INSERT INTO p (id, k) VALUES {ids}"),
        &format!("INSERT INTO d (id, k) VALUES {ids}"),
        &format!("INSERT INTO n (id, k) VALUES {ids}"),
    ] {
        c.ok(sql);
    }
    drop(c);
    let insert = format!("INSERT INTO f (id, k) VALUES {fresh}");
    let copy: String = (0..2500)
        .map(|i| format!("{}\t{i}\n", i + 10_000))
        .collect();
    let statements = [
        insert.as_str(),
        "INSERT INTO f (id, k) SELECT id, k FROM n",
        "UPDATE p SET k = k + 100000 WHERE id >= 0",
        "UPDATE d SET k = k WHERE id >= 0",
        "DELETE FROM p WHERE id >= 0",
        "TRUNCATE d",
        "MERGE INTO f USING n ON f.id = n.id WHEN NOT MATCHED THEN INSERT (id, k) VALUES (n.id, n.k)",
        "ALTER TABLE n ADD FOREIGN KEY (k) REFERENCES p (k)",
        "ALTER TABLE n ADD CONSTRAINT positive CHECK (k >= 0)",
        "ALTER TABLE n ADD CONSTRAINT one UNIQUE (k)",
        "CREATE UNIQUE INDEX n_k ON n (k)",
        "COPY",
        "COMMIT",
    ];
    for sql in statements {
        let step = |c: &mut Conn<'_>| match sql {
            "COPY" => c.copy_from("COPY f (id, k) FROM STDIN", copy.as_bytes()),
            _ => c.run(sql).map(drop),
        };
        let what: String = sql.chars().take(60).collect();
        let mut after = 0;
        loop {
            let mut c = Conn::new(&core);
            c.ok("BEGIN");
            c.ok(FIRST_WRITE);
            if sql == "COMMIT" {
                c.ok("UPDATE d SET k = k WHERE id = 1");
            }
            let before = clock_reads();
            let jump = schedule_clock_jump(after, JUMP);
            let result = step(&mut c);
            let passed = clock_reads() - before > after;
            drop(jump);
            match result {
                Err(e) => assert_stopped(&core, &c, &e, &format!("{what}, read {after}")),
                Ok(()) => {
                    // 期限の読み取りに届く前に終わった。ここまでの全部の位置で止まっている。
                    assert!(!passed, "{what}: succeeded after the limit, read {after}");
                    break;
                }
            }
            after += 1;
        }
        assert!(after > 1, "{what}: only {after} reads");
    }
}

/// Tx の上限と文の期限を同時に過ぎたら、どの確認点が先に気付いても Tx の上限として終わる。巻き戻せる `SAVEPOINT` が
/// あっても、文の期限（`57014`）として復帰できる失敗にはしない。
#[test]
fn the_limit_wins_over_the_statement_deadline_at_every_check_point() {
    const COPIES: [&str; 2] = [
        "COPY t (id, a) FROM STDIN",
        "COPY made_temp (id, a) FROM STDIN",
    ];
    let vector = |i: usize| format!("[{}.0, {}.0, 1.0]", i % 71, i % 53);
    let rows = |ids: std::ops::Range<usize>| {
        ids.map(|i| format!("({i}, '{}', 'word{}', {})", vector(i), i % 7, i % 100))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let near = "embedding <=> '[1.0, 2.0, 1.0]'";
    // 総当たりの全走査は 4,096 行ごとに確かめるので、それより多い行を入れる。索引と再順位付けは少なくてよい。
    let exact = [
        format!("SELECT id FROM docs ORDER BY {near} LIMIT 5"),
        format!("SELECT id FROM docs ORDER BY {near} DESC LIMIT 5"),
        format!("CREATE TABLE made AS SELECT id FROM docs ORDER BY {near} LIMIT 5"),
        format!("CREATE TABLE made AS SELECT id FROM docs ORDER BY {near} DESC LIMIT 5"),
        COPIES[0].to_string(),
        COPIES[1].to_string(),
    ];
    let iterative = [
        format!("SELECT id FROM docs WHERE n < 3 ORDER BY {near} LIMIT 5 HINT ORDER(DISTANCE, SCALAR, RLS)"),
        format!("CREATE TABLE made AS SELECT id FROM docs WHERE n < 3 ORDER BY {near} LIMIT 5 HINT ORDER(DISTANCE, SCALAR, RLS)"),
    ];
    let hybrid = "ORDER BY HYBRID(embedding, '[1.0, 2.0, 1.0]', body, 'word3') LIMIT 5";
    let reranked = [
        format!("SELECT id FROM docs {hybrid}"),
        format!("CREATE TABLE made AS SELECT id FROM docs {hybrid}"),
    ];
    type Open = fn(Storage) -> EngineCore;
    let shapes: [(&str, Open, usize, &[String]); 3] = [
        (
            "exact",
            |storage| EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
            5000,
            &exact,
        ),
        (
            "hnsw",
            |storage| {
                let kind = crate::search_engine::hnsw_kind(crate::hnsw::HnswParams::default());
                EngineCore::from_storage_with_engine(storage, kind.expect("params"))
                    .with_hnsw_scope(crate::search_engine::HnswScope::All)
            },
            600,
            &iterative,
        ),
        (
            "rerank",
            |storage| {
                let method = crate::rerank::RerankMethod::Lexical(Default::default());
                let settings = crate::rerank::RerankSettings::new(method, 20).expect("settings");
                EngineCore::from_storage(storage, Box::new(CpuScalarProvider)).with_rerank(settings)
            },
            200,
            &reranked,
        ),
    ];
    for (shape, open_as, count, statements) in shapes {
        let (guard, core) = open("txn-duration-both");
        drop(core);
        let core = open_as(Storage::open(&guard.0).expect("reopen"));
        let mut c = Conn::new(&core);
        c.ok("CREATE TABLE docs (id INT PRIMARY KEY, embedding VECTOR(3), body TEXT, n INT)");
        for start in (0..count).step_by(1000) {
            let ids = rows(start..count.min(start + 1000));
            c.ok(&format!(
                "INSERT INTO docs (id, embedding, body, n) VALUES {ids}"
            ));
        }
        // 索引とキャッシュを先に作り、位置ごとの繰り返しを短くする。
        for sql in statements.iter().filter(|sql| sql.starts_with("SELECT")) {
            c.ok(sql);
        }
        drop(c);
        for sql in statements {
            let mut after = 0;
            loop {
                let mut c = Conn::new(&core);
                c.ok("CREATE TEMP TABLE made_temp (id INT PRIMARY KEY, a INT)");
                if shape == "hnsw" {
                    c.ok("SET hnsw.iterative_scan = 'strict_order'");
                }
                c.ok("BEGIN");
                c.ok("SAVEPOINT a");
                // 書くと HNSW を使わなくなるので、占有だけを取る。
                c.ok("LOCK TABLE other");
                let late = StatementDeadline::after(Instant::now(), JUMP / 2);
                let _statement = DeadlineScope::install(late);
                let batch = COPIES
                    .contains(&sql.as_str())
                    .then(|| c.received(sql, b"10\t10\n11\t11\n"));
                let before = clock_reads();
                let jump = schedule_clock_jump(after, JUMP);
                let reranked_before = core.rerank_stats().applied;
                let observed = crate::sql::hnsw_observe::enter();
                let result = match batch {
                    Some(batch) => c.commit_copy(batch.expect(sql)),
                    None => c.run(sql).map(drop),
                };
                let passed = clock_reads() - before > after;
                drop(jump);
                let what = format!("{shape}: {sql}, read {after}");
                match result {
                    Err(e) => assert_stopped(&core, &c, &e, &what),
                    // 確認点に届く前に終わった。ここまでの全部の位置で止まっている。
                    Ok(()) => {
                        assert!(!passed, "{what}: succeeded after the limit");
                        // 位置を全部試した経路が、狙った経路だったこと。CTAS の検索は索引を使わない。
                        let rounds = observed.finish().iterative.map_or(0, |i| i.rounds);
                        let reranked = core.rerank_stats().applied - reranked_before;
                        if shape == "hnsw" && sql.starts_with("SELECT") {
                            assert!(rounds > 1, "{what}: {rounds} rounds");
                        } else {
                            assert_eq!(rounds, 0, "{what}");
                        }
                        assert_eq!(reranked, u64::from(shape == "rerank"), "{what}");
                        break;
                    }
                }
                after += 1;
            }
            assert!(after > 2, "{shape}: {sql}: only {after} reads");
        }
    }
}

/// 表現できないほど長い上限は、上限なしとして扱う（すでに過ぎたとは扱わない）。
#[test]
fn an_unrepresentable_limit_never_expires() {
    let (_g, core) = open("txn-duration-max");
    let core = core.with_transaction_limits(crate::sql::transaction::TransactionLimits {
        max_duration: Duration::MAX,
        ..Default::default()
    });
    let mut c = Conn::new(&core);
    let _late = crate::interrupt::advance_clock(JUMP);
    for sql in [
        "BEGIN",
        FIRST_WRITE,
        "UPDATE t SET a = 9 WHERE a > 0",
        "CREATE TABLE made AS SELECT id FROM t",
        "INSERT INTO child (id, p) VALUES (1, 1)",
        "COMMIT",
    ] {
        c.ok(sql);
    }
    c.txn = core.new_session_transaction();
    core.begin_implicit_transaction(&mut c.txn, &c.session)
        .expect("implicit");
    c.ok("INSERT INTO other (id) VALUES (2)");
    c.txn.commit_implicit(&mut c.session).expect("commit");
    assert_eq!(rows(&core, "other"), 2);
    assert_eq!(rows(&core, "made"), 3);
}

/// 上限の迂回を防ぐため、`EXCEPTION` 節はどの条件名でも捕まえない。
#[test]
fn an_exception_handler_cannot_catch_the_limit() {
    let (_g, core) = open("txn-duration-exception");
    for condition in [
        "OTHERS",
        "program_limit_exceeded",
        "query_canceled",
        "SQLSTATE '54000'",
    ] {
        let mut c = Conn::new(&core);
        c.ok("BEGIN");
        c.ok("LOCK TABLE other");
        let sql = format!(
            "DO $$ DECLARE i INT := 0; BEGIN \
               BEGIN WHILE i < 100 LOOP i := i + 1; END LOOP; \
               EXCEPTION WHEN {condition} THEN i := 0; END; \
             END $$"
        );
        c.ok(&sql);
        let jump = schedule_clock_jump(0, JUMP);
        let error = c.run(&sql).expect_err(condition);
        drop(jump);
        assert_stopped(&core, &c, &error, condition);
    }
}

/// `COMMIT` の中の遅延 `FOREIGN KEY` の検査にも効き、確定そのものには効かない。
#[test]
fn commit_stops_during_the_deferred_checks_only() {
    let (_g, core) = open("txn-duration-commit");
    let mut c = Conn::new(&core);
    c.ok("BEGIN");
    c.ok("INSERT INTO child (id, p) VALUES (1, 1)");
    let jump = schedule_clock_jump(0, JUMP);
    let error = c.run("COMMIT").expect_err("deferred check");
    drop(jump);
    assert_stopped(&core, &c, &error, "COMMIT");
    c.ok("ROLLBACK");
    assert_eq!(rows(&core, "child"), 0);

    c.ok("BEGIN");
    c.ok(FIRST_WRITE);
    let _jump = schedule_clock_jump(0, JUMP);
    c.ok("COMMIT");
    assert_eq!(rows(&core, "other"), 1);
}

/// 上限で終わった Tx の中の切り替えは、`ROLLBACK`（失敗した `COMMIT` の後を含む）で開始前の現在ロールに戻る（Issue #4354）。
#[test]
fn the_role_is_restored_after_a_transaction_ends_at_the_limit() {
    let (_g, core) = open("txn-duration-role");
    let role = |name: &str| {
        let def = crate::catalog::role::RoleDef {
            id: 0,
            name: name.to_string(),
            attributes: Default::default(),
            connection_limit: -1,
            valid_until: None,
            scram_verifier: Vec::new(),
            legacy_phc: Vec::new(),
        };
        core.storage.create_role("t1", &def).expect("role")
    };
    let (login, other, op) = (role("ra"), role("grp"), role("op"));
    let mut admin = Conn::new(&core);
    assert!(admin.session.bind_resolution_tenant("t1"));
    admin.session.bind_role_ids(op, op);
    admin.ok("GRANT grp TO ra");
    admin.ok("GRANT INSERT ON other TO grp");
    drop(admin);
    for commit_first in [false, true] {
        let mut c = Conn::new(&core);
        assert!(c.session.bind_resolution_tenant("t1"));
        c.session.bind_role_ids(login, login);
        c.ok("BEGIN");
        c.ok("SET ROLE grp");
        assert_eq!(c.session.current_role_id(), Some(other));
        c.ok(FIRST_WRITE);
        let jump = schedule_clock_jump(0, JUMP);
        let error = c
            .run("INSERT INTO other (id) VALUES (2)")
            .expect_err("the limit passed");
        drop(jump);
        assert_stopped(&core, &c, &error, "SET ROLE");
        if commit_first {
            let refused = c.run("COMMIT").expect_err("the transaction has failed");
            assert_eq!(refused.wire_code(), "25P02");
        }
        c.ok("ROLLBACK");
        assert_eq!(c.session.current_role_id(), Some(login), "{commit_first}");
    }
}
