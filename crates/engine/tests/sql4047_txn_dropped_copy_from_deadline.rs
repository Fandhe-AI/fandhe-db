//! `dropped` の Tx（表を DROP した明示 Tx）の簡易クエリ `COPY ... FROM STDIN` の取り込み中の期限切れ（`57014`）の固定
//! （SQL-80 のポインタ、Issue #4047。設計記録: `docs/design/explicit-transaction.md` の「#4047 の実装記録」）。
//!
//! 取り込みの確認点（`feed`・`finish`）は、開始時に写し取った文の期限を実時間と比べるだけで、回数で決めるプローブでは
//! 発火させられない。取り込み中に期限を過ぎさせるには実時間で待つしかないため、sleep に依存するこのテストは束ねている
//! `sql_t40_up` に入れず単独のバイナリに置く（`.claude/rules/coding-rust.md`）。回数で決められる開始段・確定段の確認点の掃引は
//! `sql_t40_up` の `sql4047_cancel.rs` が担う。
//!
//! wire-server と同じく、文の区間全体に期限（`DeadlineScope`）を張る。どの段（開始後・取り込みの途中・終了の前・確定の前）で
//! 期限に当たっても、負荷で段がずれても同じ判定になるよう、`57014` と「何も残らない」だけを判定する。基準は同じ DDL を
//! autocommit で先に確定させた世界。

use std::time::{Duration, Instant};

use engine::core::{CopyPlan, EngineCore};
use engine::interrupt::{DeadlineScope, StatementDeadline};
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

#[path = "../src/test_util/temp_db.rs"]
mod temp_db;
use temp_db::{unique_db_path, CleanupGuard};

/// 文の期限までの余裕と、期限を確実に越える待ち時間。差を大きく取り、時間の揺らぎで段が入れ替わっても判定が変わらない形にする。
const MARGIN: Duration = Duration::from_millis(300);
const OVERSLEEP: Duration = Duration::from_millis(900);

const SETUP: [&str; 6] = [
    "CREATE SCHEMA s",
    "CREATE TABLE audit (tg TEXT, op TEXT, n INTEGER)",
    "CREATE TABLE s.t (id BIGINT PRIMARY KEY, v INTEGER, w INTEGER)",
    "CREATE TABLE dx (k INTEGER)",
    "CREATE FUNCTION recins() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, n) VALUES (TG_NAME, TG_OP, NEW.v); RETURN NEW; END $$",
    "CREATE TRIGGER tb AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION recins()",
];

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn session(tenant: &str) -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    assert!(s.bind_resolution_tenant(tenant));
    s
}

fn go<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    sql: &str,
) -> String {
    match core.execute_sql_in_txn(&ctx("alice"), s, t, sql) {
        Ok(SqlOutcome::Query(q)) => q
            .rows
            .iter()
            .map(|r| format!("{:?}", r.cells))
            .collect::<Vec<_>>()
            .join(";"),
        Ok(other) => format!("{other:?}"),
        Err(e) => format!("ERR {}: {e}", e.wire_code()),
    }
}

/// `COPY` を止める段。
#[derive(Clone, Copy, Debug)]
enum Stage {
    /// 開始の直後（最初の `feed` の前）。
    BeforeFeed,
    /// 取り込みの途中（データを 2 回に分けて投入する間）。
    MidFeed,
    /// 終了（`finish`）の前。
    BeforeFinish,
    /// 確定（`commit_copy_in_txn_in_session`）の前。
    BeforeCommit,
}

/// `stage` で `OVERSLEEP` だけ待ちながら `COPY` を流す。簡約表示（`COPY <n>`・`<SQLSTATE>: <文言>`）を返し、失敗は Tx を
/// `Failed` にする（wire と同じ）。
fn copy_slow<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    data: &str,
    stage: Option<Stage>,
) -> String {
    // 期限を待たせる段が無い呼び出し（再送）は長い期限を張る（負荷で誤って期限に当たらない）。
    let margin = if stage.is_some() {
        MARGIN
    } else {
        Duration::from_secs(60)
    };
    let _scope = DeadlineScope::install(StatementDeadline::at(Instant::now() + margin));
    let pause = |at: Stage| {
        if matches!((stage, at), (Some(a), b) if std::mem::discriminant(&a) == std::mem::discriminant(&b))
        {
            std::thread::sleep(OVERSLEEP);
        }
    };
    let r = (|| -> Result<String, engine::sql::allowlist::SqlSurfaceError> {
        let policy = ctx("alice");
        let plan = core.begin_copy_in_txn(
            &policy,
            s,
            t,
            "COPY s.t (id, v, w) FROM STDIN USING OPERATION_ID 'cp-4047'",
        )?;
        let CopyPlan::From(mut cs) = plan else {
            panic!("COPY FROM must plan as an import");
        };
        pause(Stage::BeforeFeed);
        let (head, tail) = data.split_at(data.len() / 2);
        // 行の途中で切らないよう、先頭側を最後の改行までに丸める。
        let cut = head.rfind('\n').map_or(0, |i| i + 1);
        let (head, tail) = if cut == 0 {
            (head, tail)
        } else {
            data.split_at(cut)
        };
        cs.feed(head.as_bytes())?;
        pause(Stage::MidFeed);
        cs.feed(tail.as_bytes())?;
        pause(Stage::BeforeFinish);
        let batch = cs.finish()?;
        pause(Stage::BeforeCommit);
        core.commit_copy_in_txn_in_session(&policy, s, t, batch)
            .map(|o| format!("COPY {}", o.rows_affected))
    })();
    match r {
        Ok(shown) => shown,
        Err(e) => {
            t.fail();
            format!("{}: {e}", e.wire_code())
        }
    }
}

/// 確定済みの観測（別セッションの autocommit）: 行・監査行・他テナントの行。
fn committed_view(core: &EngineCore) -> Vec<String> {
    let q = |tenant: &str, sql: &str| -> String {
        let mut s = session(tenant);
        match core.execute_sql_in_session(&ctx(tenant), &mut s, sql) {
            Ok(SqlOutcome::Query(q)) => q
                .rows
                .iter()
                .map(|r| format!("{:?}", r.cells))
                .collect::<Vec<_>>()
                .join(";"),
            Ok(other) => format!("{other:?}"),
            Err(e) => format!("{}: {e}", e.wire_code()),
        }
    };
    vec![
        q("alice", "SELECT id FROM s.t ORDER BY id"),
        q("alice", "SELECT id FROM s.t WHERE w = 70 ORDER BY id"),
        q("alice", "SELECT n FROM audit ORDER BY n"),
        q("bob", "SELECT count(*) FROM audit"),
        q("carol", "SELECT count(*) FROM audit"),
    ]
}

/// 1 つの世界で `stage` ごとに期限を越えさせ、判定の材料を返す。
fn world(label: &str, ddl_in_tx: bool, data: &str) -> Vec<String> {
    let path = unique_db_path(label);
    let _guard = CleanupGuard(path.clone());
    let core = EngineCore::from_storage(
        Storage::open(&path).expect("open"),
        Box::new(CpuScalarProvider),
    );
    let mut s = session("alice");
    for q in SETUP {
        core.execute_sql_in_session(&ctx("alice"), &mut s, q)
            .unwrap_or_else(|e| panic!("{q}: {e:?}"));
    }
    // 他テナントも同名の SCHEMA・表・監査表を持つ（越境の観測）。
    for tenant in ["bob", "carol"] {
        let mut o = session(tenant);
        for q in [
            "CREATE SCHEMA s",
            "CREATE TABLE s.t (id BIGINT PRIMARY KEY, v INTEGER, w INTEGER)",
        ] {
            core.execute_sql_in_session(&ctx(tenant), &mut o, q)
                .unwrap_or_else(|e| panic!("{q}: {e:?}"));
        }
    }
    if !ddl_in_tx {
        core.execute_sql_in_session(&ctx("alice"), &mut s, "DROP TABLE dx")
            .expect("drop");
    }
    let mut t = core.new_session_transaction();
    assert!(!go(&core, &mut s, &mut t, "BEGIN").starts_with("ERR"));
    if ddl_in_tx {
        let r = go(&core, &mut s, &mut t, "DROP TABLE dx");
        assert!(!r.starts_with("ERR"), "{r}");
    }
    assert!(!go(
        &core,
        &mut s,
        &mut t,
        "INSERT INTO s.t (id, v, w) VALUES (1, 1, 10) USING OPERATION_ID 'pre'"
    )
    .starts_with("ERR"));
    assert!(!go(&core, &mut s, &mut t, "SAVEPOINT sp").starts_with("ERR"));
    let baseline = go(&core, &mut s, &mut t, "SELECT id FROM s.t ORDER BY id");
    let audit_baseline = go(&core, &mut s, &mut t, "SELECT n FROM audit");
    let mut out = Vec::new();
    for stage in [
        Stage::BeforeFeed,
        Stage::MidFeed,
        Stage::BeforeFinish,
        Stage::BeforeCommit,
    ] {
        let r = copy_slow(&core, &mut s, &mut t, data, Some(stage));
        // どの段で期限に当たっても（負荷で前の段に当たっても）、`57014` で Tx が `Failed` になる。
        assert!(r.starts_with("57014"), "{stage:?}: {r}");
        assert_eq!(t.status(), TransactionStatus::Failed, "{stage:?}");
        assert!(!go(&core, &mut s, &mut t, "ROLLBACK TO sp").starts_with("ERR"));
        assert_eq!(t.status(), TransactionStatus::InTransaction, "{stage:?}");
        // 部分適用（行・索引・監査行）が無い。
        assert_eq!(
            go(&core, &mut s, &mut t, "SELECT id FROM s.t ORDER BY id"),
            baseline,
            "{stage:?}: rows"
        );
        assert_eq!(
            go(&core, &mut s, &mut t, "SELECT id FROM s.t WHERE w = 70"),
            "",
            "{stage:?}: index"
        );
        assert_eq!(
            go(&core, &mut s, &mut t, "SELECT n FROM audit"),
            audit_baseline,
            "{stage:?}: audit"
        );
        out.push(r);
    }
    // 台帳に残骸が無い: 同じ operation id の再送が（期限なしで）通常どおり適用される。
    let ok = copy_slow(&core, &mut s, &mut t, data, None);
    assert!(ok.starts_with("COPY "), "resend: {ok}");
    assert!(!go(&core, &mut s, &mut t, "ROLLBACK").starts_with("ERR"));
    // 終端（ROLLBACK）の後は、alice の別セッションにも他テナントにも行・監査行が残らない。
    let view = committed_view(&core);
    let empty = ["", "", "", "[Integer(0)]", "[Integer(0)]"].map(String::from);
    assert_eq!(view, empty, "rows, index entries and audit rows remain");
    out.push(ok);
    out
}

#[test]
fn copy_from_deadline_in_every_stage_leaves_nothing_and_matches_oracle() {
    let small = "10\t7\t70\n11\t8\t70\n";
    let mut big = String::new();
    for i in 0..2100u32 {
        big.push_str(&format!("{}\t1\t70\n", 1000 + i));
    }
    for (name, data) in [("small", small.to_string()), ("big", big)] {
        let a = world(&format!("sql4047-dl-a-{name}"), true, &data);
        let b = world(&format!("sql4047-dl-b-{name}"), false, &data);
        // SQLSTATE・文言・再送の結果が基準の世界と一致する（実測時間の大小は比べない）。
        assert_eq!(a.len(), 5);
        assert_eq!(
            a.last().map(String::as_str),
            Some(if name == "small" {
                "COPY 2"
            } else {
                "COPY 2100"
            })
        );
        assert_eq!(a, b, "{name}: dropped Tx vs committed-DDL oracle");
    }
}
