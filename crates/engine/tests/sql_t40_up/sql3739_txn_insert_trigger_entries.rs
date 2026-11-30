//! DDL を積んだ明示トランザクションで発火する INSERT トリガを、中断（`57014`）・暗黙 Tx（複数文メッセージ）・
//! `COPY FROM` の確定の途中で固定する（SQL-80・TABLE-45 のポインタ、Issue #3739。親 #3692。
//! 設計記録: `docs/design/explicit-transaction.md`「#3739 の実装記録」）。
//!
//! `sql3719_txn_trigger_body_schema` が固定した「本体が write txn の表スキーマを読む」ことを、次の 3 入口で確かめる。
//! - 中断: 確認点を決定的に総当たりし、本体の途中での中断（プローブ・利用者キャンセル・期限切れ）で部分適用が残らない。
//! - 暗黙 Tx: `ALTER ...; INSERT ...` の複数文メッセージが、同じ文列の明示 Tx と一致する。
//! - 越境・不可視: 他テナントの定義・行の有無が alice の応答に出ない。Tx 中の変更は他者に見えない。
//!
//! 各ケースは「DDL を同じ Tx に積む世界（A）」と「同じ DDL を先に autocommit で確定させた世界（B）」を比べ、
//! 一致に加えて絶対値も固定する（両世界が同じ理由で壊れても検出するため）。確認点の通過回数は A と B で異なりうる
//! （重ね見の走査がある）ので比べず、観測結果（応答・行の値・Tx の状態）だけを比べる。
//! 本ファイルはテストのみで、`crates/*/src` を変えない。

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::{CopyPlan, EngineCore};
use engine::interrupt::{
    install_fire_after_checks_counting_immediate, DeadlineGuard, DeadlineScope, InterruptGuard,
    InterruptReason, InterruptScope, StatementDeadline,
};
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::recovery::required_op_id::OperationId;
use engine::row_codec::Value;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

const TIMEOUT_MSG: &str = "canceling statement due to statement timeout";

// ---- 共通ヘルパー（sql3719 と同じ流儀。既存テストファイルは編集しない） ----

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

/// 解決テナントを束縛した DDL 許可セッション（wire-server の接続と同じ）。
fn bound_session(tenant: &str) -> SessionState {
    let mut session = SessionState::default();
    session.allow_ddl();
    assert!(session.bind_resolution_tenant(tenant));
    session
}

fn setup(core: &EngineCore, tenant: &str, sql: &str) {
    let mut session = SessionState::default();
    session.allow_ddl();
    core.execute_sql_in_session(&ctx(tenant), &mut session, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn tx_as<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx(tenant), session, txn, sql)
}

fn must<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) {
    tx_as(core, "alice", session, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

/// `COPY` の開始→投入→終了までを行い、確定直前のバッチを返す（確定は呼び出し側が囲いを張って行う）。
fn copy_batch<'e>(
    core: &'e EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'e>,
    stmt: &str,
    data: &[u8],
) -> Result<engine::sql::copy::CopyInBatch, SqlSurfaceError> {
    let plan = core.begin_copy_in_txn(&ctx(tenant), session, txn, stmt)?;
    let CopyPlan::From(mut cs) = plan else {
        panic!("expected COPY FROM STDIN plan");
    };
    cs.feed(data)?;
    cs.finish()
}

fn copy_commit<'e>(
    core: &'e EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'e>,
    batch: engine::sql::copy::CopyInBatch,
) -> Result<u64, SqlSurfaceError> {
    core.commit_copy_in_txn_in_session(&ctx(tenant), session, txn, batch)
        .map(|o| o.rows_affected)
}

// ---- 世界の定義 ----

/// 既定のトリガ本体。`p.c%TYPE`（A で足した列）を読み、監査表の追加列 `c` へ書く。`id = 2` の行だけ `loops` 回
/// 回る（中断を「1 行目の適用後・2 行目の本体の途中」へ置くため）。
fn default_body(loops: u32) -> String {
    format!(
        "DECLARE v p.c%TYPE := 5; i INTEGER := 0; \
         BEGIN \
           INSERT INTO audit (id, c) VALUES (NEW.id, v); \
           IF NEW.id = 2 THEN WHILE i < {loops} LOOP i := i + 1; END LOOP; END IF; \
           RETURN NEW; \
         END"
    )
}

/// 対象表 `s.tt` と、本体が読む・書く public の表（`p`・`audit`）を持つ core。`after` が真なら AFTER ROW、偽なら
/// BEFORE ROW のトリガ。トリガは SCHEMA 配下の表にしか付けられず本体は SCHEMA 修飾の書き込み先を受けないため、
/// 本体の書き込み先は public の表にする。
fn build_with(label: &str, body: &str, after: bool) -> (EngineCore, CleanupGuard) {
    let (core, guard) = new_core(label);
    setup(
        &core,
        "alice",
        "CREATE TABLE p (id BIGINT PRIMARY KEY, a TEXT)",
    );
    setup(
        &core,
        "alice",
        "CREATE TABLE audit (id BIGINT PRIMARY KEY, note TEXT)",
    );
    setup(&core, "alice", "CREATE SCHEMA s");
    setup(
        &core,
        "alice",
        "CREATE TABLE s.tt (id BIGINT PRIMARY KEY, body TEXT)",
    );
    setup(
        &core,
        "alice",
        &format!("CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $${body}$$"),
    );
    let when = if after { "AFTER" } else { "BEFORE" };
    setup(
        &core,
        "alice",
        &format!("CREATE TRIGGER tt {when} INSERT ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()"),
    );
    (core, guard)
}

fn build(label: &str, loops: u32, after: bool) -> (EngineCore, CleanupGuard) {
    build_with(label, &default_body(loops), after)
}

/// 本体が読む形にする DDL（public の表だけ。SCHEMA 配下の ALTER は Tx 内で `0A000` のため使わない）。
const DDL: &[&str] = &[
    "ALTER TABLE p ADD COLUMN c INTEGER",
    "ALTER TABLE audit ADD COLUMN c INTEGER",
];

/// 世界 B の core（DDL を先に autocommit で確定済み）。
fn build_committed(label: &str, loops: u32, after: bool) -> (EngineCore, CleanupGuard) {
    let (core, g) = build(label, loops, after);
    for d in DDL {
        setup(&core, "alice", d);
    }
    (core, g)
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Entry {
    /// `INSERT ... VALUES` の複数行（id 1, 2）。
    Values,
    /// `COPY FROM STDIN` の複数行（id 1, 2）。
    Copy,
    /// `COPY FROM STDIN` の 1 行（id 2 のみ。単一行経路へ委譲される）。
    CopyOne,
}

const ENTRIES: [Entry; 3] = [Entry::Values, Entry::Copy, Entry::CopyOne];

const VALUES_STMT: &str = "INSERT INTO s.tt (id, body) VALUES (1, 'x'), (2, 'y')";
const COPY_STMT: &str = "COPY s.tt (id, body) FROM STDIN";

fn copy_data(entry: Entry) -> &'static [u8] {
    match entry {
        Entry::CopyOne => b"2\ty\n",
        _ => b"1\tx\n2\ty\n",
    }
}

/// 確定の区間に張る中断の仕掛け。INSERT は文全体、COPY は commit だけに張る（`begin_copy_in_txn` は
/// 張られている期限を COPY セッションへ取り込むため、開始前に張ると `feed` で止まり確定の途中の検証にならない）。
#[derive(Clone)]
enum Hook {
    None,
    /// 確認点を `n` 回通した後の次で期限切れにするプローブ（即時確認点も数える）。
    Fire(u32),
    /// `InterruptScope` の poll。呼び出し回数を `calls` へ数え、`at` 回目（0 は発火しない）で `reason` を返す。
    Poll {
        calls: Rc<Cell<u32>>,
        at: u32,
        reason: InterruptReason,
    },
    /// 既に過ぎた文デッドライン（時間待ちをしない）。
    Expired,
    /// 十分先の文デッドライン（陽性対照）。
    Far,
}

#[allow(dead_code)]
struct Guards {
    deadline: Option<DeadlineGuard>,
    interrupt: Option<InterruptGuard>,
}

impl Hook {
    fn install(&self) -> Guards {
        let mut g = Guards {
            deadline: None,
            interrupt: None,
        };
        match self {
            Hook::None => {}
            Hook::Fire(n) => g.deadline = Some(install_fire_after_checks_counting_immediate(*n)),
            Hook::Poll { calls, at, reason } => {
                let (calls, at, reason) = (Rc::clone(calls), *at, *reason);
                g.interrupt = Some(InterruptScope::install(Box::new(move || {
                    calls.set(calls.get() + 1);
                    (at != 0 && calls.get() == at).then_some(reason)
                })));
            }
            Hook::Expired => {
                g.deadline = Some(DeadlineScope::install(
                    StatementDeadline::at(Instant::now()),
                ));
            }
            Hook::Far => {
                g.deadline = Some(DeadlineScope::install(StatementDeadline::after(
                    Instant::now(),
                    Duration::from_secs(3600),
                )));
            }
        }
        g
    }
}

/// 観測結果の断面。応答（件数か SQLSTATE と文言）、Tx の中から読んだ行の値、Tx の状態。
#[derive(Debug, PartialEq, Clone)]
struct Obs {
    result: Result<u64, (&'static str, String)>,
    tt: String,
    audit: String,
    status: TransactionStatus,
}

fn rows_in<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> String {
    match tx_as(core, "alice", session, txn, sql) {
        Ok(SqlOutcome::Query(r)) => fmt_rows(&r),
        other => panic!("{sql}: {other:?}"),
    }
}

fn fmt_rows(r: &engine::sql::exec::QueryResult) -> String {
    r.rows
        .iter()
        .map(|row| format!("{:?}", row.cells))
        .collect::<Vec<_>>()
        .join("|")
}

/// Tx の中から `s.tt` と `audit`（追加列込み）の行を読む。
fn snapshot<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
) -> (String, String) {
    (
        rows_in(core, session, txn, "SELECT id, body FROM s.tt ORDER BY id"),
        rows_in(core, session, txn, "SELECT id, c FROM audit ORDER BY id"),
    )
}

fn fire<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    entry: Entry,
    hook: &Hook,
) -> Result<u64, SqlSurfaceError> {
    fire_variant(core, session, txn, entry, hook, Variant::Plain)
}

/// 同じ入口で流す入力の違い。
#[derive(Clone, Copy, Debug, PartialEq)]
enum Variant {
    /// id 1, 2（`CopyOne` は id 2 のみ）。
    Plain,
    /// 2 行目（`CopyOne` は唯一の行）が先行文で入れた id 10 と同じキー。文の途中の 23505 で止まる。
    DupKey,
}

fn fire_variant<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    entry: Entry,
    hook: &Hook,
    variant: Variant,
) -> Result<u64, SqlSurfaceError> {
    match entry {
        Entry::Values => {
            let _g = hook.install();
            let stmt = match variant {
                Variant::Plain => VALUES_STMT,
                Variant::DupKey => "INSERT INTO s.tt (id, body) VALUES (1, 'x'), (10, 'dup')",
            };
            tx_as(core, "alice", session, txn, stmt).map(|o| match o {
                SqlOutcome::Insert(i) => i.rows_affected,
                other => panic!("insert outcome: {other:?}"),
            })
        }
        Entry::Copy | Entry::CopyOne => {
            let data: &[u8] = match (entry, variant) {
                (Entry::CopyOne, Variant::DupKey) => b"10\tdup\n",
                (_, Variant::DupKey) => b"1\tx\n10\tdup\n",
                _ => copy_data(entry),
            };
            let batch = copy_batch(core, "alice", session, txn, COPY_STMT, data)?;
            let _g = hook.install();
            copy_commit(core, "alice", session, txn, batch)
        }
    }
}

fn err_obs(e: &SqlSurfaceError) -> (&'static str, String) {
    (e.wire_code(), e.to_string())
}

/// 世界 A（`in_tx` が真: DDL を同じ Tx に積む）か B（偽: DDL を先に確定する）で 1 回発火し、断面を返す。
/// 失敗したら断面は空文字（Tx は `Failed`）。最後に `ROLLBACK` する。
fn run_world(core: &EngineCore, entry: Entry, in_tx: bool, hook: &Hook) -> Obs {
    let mut session = bound_session("alice");
    let mut txn = core.new_session_transaction();
    must(core, &mut session, &mut txn, "BEGIN");
    if in_tx {
        for d in DDL {
            must(core, &mut session, &mut txn, d);
        }
    }
    let r = fire(core, &mut session, &mut txn, entry, hook);
    let status = txn.status();
    let (tt, audit) = if r.is_ok() {
        snapshot(core, &mut session, &mut txn)
    } else {
        (String::new(), String::new())
    };
    must(core, &mut session, &mut txn, "ROLLBACK");
    Obs {
        result: r.map_err(|e| err_obs(&e)),
        tt,
        audit,
        status,
    }
}

/// 成功時の絶対値（A・B 共通）。本体が追加列 `c` へ 5 を書き、`s.tt` に行が入る。
fn expected_ok(entry: Entry) -> Obs {
    let (n, tt, audit) = match entry {
        Entry::CopyOne => (
            1,
            "[SignedInteger(2), Text(\"y\")]",
            "[SignedInteger(2), SignedInteger(5)]",
        ),
        _ => (
            2,
            "[SignedInteger(1), Text(\"x\")]|[SignedInteger(2), Text(\"y\")]",
            "[SignedInteger(1), SignedInteger(5)]|[SignedInteger(2), SignedInteger(5)]",
        ),
    };
    Obs {
        result: Ok(n),
        tt: tt.to_string(),
        audit: audit.to_string(),
        status: TransactionStatus::InTransaction,
    }
}

fn expected_interrupted(msg: &str) -> Obs {
    Obs {
        result: Err(("57014", msg.to_string())),
        tt: String::new(),
        audit: String::new(),
        status: TransactionStatus::Failed,
    }
}

/// 確定済みの内容を autocommit の別セッションから `tenant` として読む。成功は行、失敗は SQLSTATE。
fn peek_as(core: &EngineCore, tenant: &str, sql: &str) -> String {
    match core.execute_sql_in_session(&ctx(tenant), &mut SessionState::default(), sql) {
        Ok(SqlOutcome::Query(r)) => fmt_rows(&r),
        Ok(_) => "ok".to_string(),
        Err(e) => e.wire_code().to_string(),
    }
}

fn peek(core: &EngineCore, sql: &str) -> String {
    peek_as(core, "alice", sql)
}

/// 確定済みカタログの `p`・`audit` に追加列が無い（`ddl_committed` が偽）か有る（真）こと、
/// `s.tt`・`audit` に行が無いこと（中断・巻き戻しの痕跡が無い）。
fn assert_pristine(core: &EngineCore, ddl_committed: bool, ctxt: &str) {
    for sql in ["SELECT c FROM p", "SELECT c FROM audit"] {
        let want = if ddl_committed { "" } else { "42703" };
        assert_eq!(peek(core, sql), want, "{ctxt}: {sql}");
    }
    assert_eq!(peek(core, "SELECT id FROM s.tt"), "", "{ctxt}: s.tt");
    assert_eq!(peek(core, "SELECT id FROM audit"), "", "{ctxt}: audit");
}

/// 総当たりの上限（超えたら確認点が数え切れない異常として panic する）。
const SWEEP_CAP: u32 = 20_000;

/// 確認点を 0 から順に起こす。`n < T` は `57014`・Tx `Failed`・痕跡なし、`n = T` で初めて成功する。T を返す。
/// 中断後は `ROLLBACK TO` で DDL 後（B は BEGIN 直後）の SAVEPOINT へ戻り、行が中断前と同一であることを Tx の中で確かめる。
/// `n` ごとに Tx を作り直す（Tx の文数・持続時間の上限に当てない）。
fn sweep(core: &EngineCore, entry: Entry, in_tx: bool, on_interrupt: impl FnMut(u32)) -> u32 {
    sweep_with(core, entry, in_tx, &[], on_interrupt)
}

/// [`sweep`] の前置き付き版。`prefix`（成功する先行文。発火する INSERT など）を DDL の後・SAVEPOINT の前に流す。
/// 先行文の有無で確認点の数（重ね見の走査）が変わりうるので、前置き付きの Tx で使う `T` は同じ前置きで測る。
fn sweep_with(
    core: &EngineCore,
    entry: Entry,
    in_tx: bool,
    prefix: &[&str],
    mut on_interrupt: impl FnMut(u32),
) -> u32 {
    for n in 0..SWEEP_CAP {
        let mut session = bound_session("alice");
        let mut txn = core.new_session_transaction();
        must(core, &mut session, &mut txn, "BEGIN");
        if in_tx {
            for d in DDL {
                must(core, &mut session, &mut txn, d);
            }
        }
        for p in prefix {
            must(core, &mut session, &mut txn, p);
        }
        must(core, &mut session, &mut txn, "SAVEPOINT sp");
        let before = snapshot(core, &mut session, &mut txn);
        match fire(core, &mut session, &mut txn, entry, &Hook::Fire(n)) {
            Ok(_) => {
                must(core, &mut session, &mut txn, "ROLLBACK");
                return n;
            }
            Err(e) => {
                assert_eq!(e.wire_code(), "57014", "{entry:?} n={n}: {e:?}");
                assert_eq!(txn.status(), TransactionStatus::Failed, "{entry:?} n={n}");
                let blocked =
                    tx_as(core, "alice", &mut session, &mut txn, "SELECT 1").expect_err("failed");
                assert_eq!(blocked.wire_code(), "25P02", "{entry:?} n={n}");
                must(core, &mut session, &mut txn, "ROLLBACK TO sp");
                assert_eq!(txn.status(), TransactionStatus::InTransaction);
                assert_eq!(
                    snapshot(core, &mut session, &mut txn),
                    before,
                    "{entry:?} n={n}: rows must equal the state before the interrupted statement"
                );
                on_interrupt(n);
                must(core, &mut session, &mut txn, "ROLLBACK");
            }
        }
        assert_pristine(core, !in_tx, &format!("{entry:?} n={n}"));
    }
    panic!("{entry:?}: the statement never passed every check point");
}

/// ループ回数。`T(N) > 2 * T(0)` になる大きさ（ループ 1 周が確認点を 2 回通る）。
const LOOPS: u32 = 32;

/// 本体の途中（ループの内側）に当たる確認点の範囲と、その中央を返す。ループの外の確認点は合計 `T(0)` 以下なので、
/// `T(0) <= n < T(N) - T(0)` の `n` は必ずループ内になる。
fn in_loop_range(t0: u32, tn: u32) -> (u32, u32, u32) {
    assert!(tn > 2 * t0, "T(N)={tn} must exceed 2 * T(0)={t0}");
    let (lo, hi) = (t0, tn - t0);
    (lo, hi, lo + (hi - lo) / 2)
}

#[test]
fn interrupt_at_every_check_point_leaves_nothing() {
    for after in [false, true] {
        for entry in ENTRIES {
            let tag = format!("after={after} {entry:?}");
            let mut worlds = Vec::new();
            for in_tx in [true, false] {
                let mk = |label: &str, loops| {
                    if in_tx {
                        build(label, loops, after)
                    } else {
                        build_committed(label, loops, after)
                    }
                };
                let (c0, _g0) = mk("sql3739-sweep0", 0);
                let (cn, _gn) = mk("sql3739-sweepn", LOOPS);
                let (c2, _g2) = mk("sql3739-sweep2n", 2 * LOOPS);
                let t0 = sweep(&c0, entry, in_tx, |_| {});
                let tn = sweep(&cn, entry, in_tx, |_| {});
                let t2n = sweep(&c2, entry, in_tx, |_| {});
                let (_, _, mid) = in_loop_range(t0, tn);
                // 追加の確認点はループの回数に比例する（1 周あたり一定）。比例していれば `T(0) <= n < T(N) - T(0)` の
                // 区間は本体のループの内側だと言える（ループが確認点を通らなければ T(N) = T(0) になる）。
                let per_loop = (tn - t0) / LOOPS;
                assert!(
                    per_loop >= 1,
                    "{tag} in_tx={in_tx}: loop must pass check points"
                );
                assert_eq!(
                    (tn - t0, t2n - tn),
                    (per_loop * LOOPS, per_loop * LOOPS),
                    "{tag} in_tx={in_tx}: check points grow linearly with the loop count"
                );
                // 成功は T で初めて起き、絶対値と一致する。
                assert_eq!(
                    run_world(&cn, entry, in_tx, &Hook::Fire(tn)),
                    expected_ok(entry),
                    "{tag} in_tx={in_tx}: success at T"
                );
                // 本体の途中（1 行目の適用後・2 行目の本体の途中）の中断。
                let mid_obs = run_world(&cn, entry, in_tx, &Hook::Fire(mid));
                assert_eq!(
                    mid_obs,
                    expected_interrupted(TIMEOUT_MSG),
                    "{tag} in_tx={in_tx}: mid-body interrupt"
                );
                worlds.push(mid_obs);
            }
            assert_eq!(worlds[0], worlds[1], "{tag}: A and B must agree");
        }
    }
}

/// 利用者キャンセル・切断の `InterruptScope` を本体の途中で発火させる。poll は最初の確認点と以降 1024 回に 1 回しか
/// 呼ばれないため、`N = 0` の poll 回数 `P0`（本体の外の合計）を測り、`N = 1024 * (P0 + 4)` で `P0 + 2` 回目に発火させる。
/// 本体の外の poll は `P0` 回以下なので、必ずループ内で発火する。文言は理由ごとの固定文言（件数・テナント情報なし）。
#[test]
fn user_cancel_and_client_gone_inside_the_row_body_are_57014() {
    for entry in ENTRIES {
        let (c0, _g0) = build("sql3739-poll0", 0, false);
        let calls = Rc::new(Cell::new(0));
        let observed = run_world(
            &c0,
            entry,
            true,
            &Hook::Poll {
                calls: Rc::clone(&calls),
                at: 0,
                reason: InterruptReason::UserCancel,
            },
        );
        assert_eq!(
            observed,
            expected_ok(entry),
            "{entry:?}: poll must not change a pass"
        );
        let p0 = calls.get();
        assert!(p0 >= 1, "{entry:?}: the first check point must poll");

        let (cn, _gn) = build_committed("sql3739-pollb", 1024 * (p0 + 4), false);
        let (ca, _ga) = build("sql3739-polla", 1024 * (p0 + 4), false);
        for reason in [InterruptReason::UserCancel, InterruptReason::ClientGone] {
            let mut seen = Vec::new();
            for (core, in_tx) in [(&ca, true), (&cn, false)] {
                let calls = Rc::new(Cell::new(0));
                let obs = run_world(
                    core,
                    entry,
                    in_tx,
                    &Hook::Poll {
                        calls: Rc::clone(&calls),
                        at: p0 + 2,
                        reason,
                    },
                );
                assert_eq!(
                    calls.get(),
                    p0 + 2,
                    "{entry:?} {reason:?}: fired inside the loop"
                );
                assert_eq!(obs.result.as_ref().expect_err("cancel").0, "57014");
                assert_eq!(obs.status, TransactionStatus::Failed);
                seen.push(obs);
            }
            assert_eq!(seen[0], seen[1], "{entry:?} {reason:?}: A and B must agree");
            // 取り消した後に痕跡は無い（A の DDL も Tx ごと巻き戻る）。
            assert_pristine(&ca, false, &format!("{entry:?} {reason:?}"));
            assert_pristine(&cn, true, &format!("{entry:?} {reason:?} (B)"));
        }
    }
}

/// 期限切れ（時間待ちなし）。INSERT は文の区間、COPY は commit の区間に張ると `57014`・Tx `Failed`・痕跡なし。
/// 十分先の期限なら期限なしと同じ結果になる（陽性対照）。
#[test]
fn expired_deadline_is_57014_and_far_deadline_changes_nothing() {
    for entry in ENTRIES {
        let (ca, _ga) = build("sql3739-dla", LOOPS, false);
        let (cb, _gb) = build_committed("sql3739-dlb", LOOPS, false);
        let a = run_world(&ca, entry, true, &Hook::Expired);
        let b = run_world(&cb, entry, false, &Hook::Expired);
        assert_eq!(a, expected_interrupted(TIMEOUT_MSG), "{entry:?} A");
        assert_eq!(a, b, "{entry:?}: A and B must agree");
        assert_pristine(&ca, false, &format!("{entry:?} A"));
        assert_pristine(&cb, true, &format!("{entry:?} B"));
        let far_a = run_world(&ca, entry, true, &Hook::Far);
        let far_b = run_world(&cb, entry, false, &Hook::Far);
        assert_eq!(far_a, expected_ok(entry), "{entry:?} far A");
        assert_eq!(far_a, far_b, "{entry:?} far");
    }
}

/// COPY の開始から張った期限（`feed` が取り込む期限）が切れた場合は、`feed` が `57014` で止まり、何も書かれない。
/// （この形の Tx の状態遷移は wire 層の CopyFail・データ不正の経路が担う。wire 側のテストで固定する。）
#[test]
fn expired_deadline_during_copy_feed_writes_nothing() {
    for entry in [Entry::Copy, Entry::CopyOne] {
        let (core, _g) = build("sql3739-feed", LOOPS, false);
        let mut session = bound_session("alice");
        let mut txn = core.new_session_transaction();
        must(&core, &mut session, &mut txn, "BEGIN");
        for d in DDL {
            must(&core, &mut session, &mut txn, d);
        }
        let err = {
            let _g = Hook::Expired.install();
            copy_batch(
                &core,
                "alice",
                &mut session,
                &mut txn,
                COPY_STMT,
                copy_data(entry),
            )
            .map(|_| ())
            .expect_err("feed under an expired deadline")
        };
        assert_eq!(
            err_obs(&err),
            ("57014", TIMEOUT_MSG.to_string()),
            "{entry:?}"
        );
        // 続けて期限なしで同じ COPY をやり直すと、本体が DDL 済みの形を読んで通る（部分適用が無い）。
        let batch = copy_batch(
            &core,
            "alice",
            &mut session,
            &mut txn,
            COPY_STMT,
            copy_data(entry),
        )
        .expect("copy again");
        copy_commit(&core, "alice", &mut session, &mut txn, batch).expect("commit");
        let (tt, audit) = snapshot(&core, &mut session, &mut txn);
        let want = expected_ok(entry);
        assert_eq!((tt, audit), (want.tt, want.audit), "{entry:?}");
        must(&core, &mut session, &mut txn, "ROLLBACK");
        assert_pristine(&core, false, &format!("{entry:?}"));
    }
}

/// 巻き戻し 5 形。中断で失敗した INSERT・COPY の確定を起点に、Tx の中と Tx 後の autocommit の両方で、本体が
/// 読む形（成功か `42703`）と行の値を確かめる。
/// 1. `COMMIT`（`Failed` のまま）  2. `ROLLBACK`  3. DDL の前の SAVEPOINT へ `ROLLBACK TO`
/// 4. DDL の後の SAVEPOINT へ `ROLLBACK TO`  5. 戻した後に別の DDL（不完全）を積み直す（世代の再利用）
/// 6. 戻した後に完全な DDL を積み直して発火・COMMIT し、その後の autocommit の発火まで通る。
#[test]
fn rollback_forms_for_interrupt_and_copy() {
    const AUTO_FIRE: &str = "INSERT INTO s.tt (id, body) VALUES (9, 'z')";
    for entry in [Entry::Values, Entry::Copy] {
        let (probe_core, _gp) = build("sql3739-form-probe", LOOPS, false);
        let (c0, _g0) = build("sql3739-form-probe0", 0, false);
        let t0 = sweep(&c0, entry, true, |_| {});
        let tn = sweep(&probe_core, entry, true, |_| {});
        let mid = in_loop_range(t0, tn).2;
        let hook = Hook::Fire(mid);

        for form in 1..=6 {
            let (core, _g) = build("sql3739-form", LOOPS, false);
            let tag = format!("{entry:?} form {form}");
            let mut session = bound_session("alice");
            let mut txn = core.new_session_transaction();
            must(&core, &mut session, &mut txn, "BEGIN");
            must(&core, &mut session, &mut txn, "SAVEPOINT before_ddl");
            for d in DDL {
                must(&core, &mut session, &mut txn, d);
            }
            must(&core, &mut session, &mut txn, "SAVEPOINT after_ddl");
            let e = fire(&core, &mut session, &mut txn, entry, &hook).expect_err(&tag);
            assert_eq!(e.wire_code(), "57014", "{tag}");
            assert_eq!(txn.status(), TransactionStatus::Failed, "{tag}");
            match form {
                1 => {
                    // `Failed` の Tx への COMMIT は確定できない（`25P02`）。
                    let c =
                        tx_as(&core, "alice", &mut session, &mut txn, "COMMIT").expect_err(&tag);
                    assert_eq!(c.wire_code(), "25P02", "{tag}");
                    assert_eq!(txn.status(), TransactionStatus::Failed, "{tag}");
                    must(&core, &mut session, &mut txn, "ROLLBACK");
                    assert_pristine(&core, false, &tag);
                    assert_eq!(peek(&core, AUTO_FIRE), "42703", "{tag}: autocommit after");
                }
                2 => {
                    must(&core, &mut session, &mut txn, "ROLLBACK");
                    assert_pristine(&core, false, &tag);
                    assert_eq!(peek(&core, AUTO_FIRE), "42703", "{tag}: autocommit after");
                    assert_eq!(peek(&core, "SELECT id FROM s.tt"), "", "{tag}");
                }
                3 => {
                    must(&core, &mut session, &mut txn, "ROLLBACK TO before_ddl");
                    // DDL ごと戻った Tx の中では、本体が追加列を読めず `42703`（Tx は再び `Failed`）。
                    let again =
                        fire(&core, &mut session, &mut txn, entry, &Hook::None).expect_err(&tag);
                    assert_eq!(again.wire_code(), "42703", "{tag}");
                    must(&core, &mut session, &mut txn, "ROLLBACK TO before_ddl");
                    must(&core, &mut session, &mut txn, "ROLLBACK");
                    assert_pristine(&core, false, &tag);
                    assert_eq!(peek(&core, AUTO_FIRE), "42703", "{tag}: autocommit after");
                }
                4 => {
                    must(&core, &mut session, &mut txn, "ROLLBACK TO after_ddl");
                    // DDL は残っているので、同じ文を中断なしで流すと本体が追加列を読んで通る。
                    let n = fire(&core, &mut session, &mut txn, entry, &Hook::None)
                        .unwrap_or_else(|e| panic!("{tag}: {e:?}"));
                    assert_eq!(n, expected_ok(entry).result.unwrap(), "{tag}");
                    let (tt, audit) = snapshot(&core, &mut session, &mut txn);
                    assert_eq!(
                        (tt, audit),
                        (expected_ok(entry).tt, expected_ok(entry).audit),
                        "{tag}"
                    );
                    must(&core, &mut session, &mut txn, "COMMIT");
                    assert_eq!(peek(&core, "SELECT c FROM p"), "", "{tag}");
                    assert_eq!(peek(&core, "SELECT id FROM s.tt ORDER BY id"), {
                        if entry == Entry::CopyOne {
                            "[SignedInteger(2)]"
                        } else {
                            "[SignedInteger(1)]|[SignedInteger(2)]"
                        }
                    });
                    assert_eq!(
                        peek(&core, AUTO_FIRE.replace('9', "19").as_str()),
                        "ok",
                        "{tag}"
                    );
                }
                5 => {
                    must(&core, &mut session, &mut txn, "ROLLBACK TO before_ddl");
                    // 別の DDL を積み直す。`p.c` だけ足し、`audit.c` は足さない（古い DDL が見えれば成功してしまう）。
                    must(
                        &core,
                        &mut session,
                        &mut txn,
                        "ALTER TABLE p ADD COLUMN c INTEGER",
                    );
                    let again =
                        fire(&core, &mut session, &mut txn, entry, &Hook::None).expect_err(&tag);
                    assert_eq!(
                        again.wire_code(),
                        "42703",
                        "{tag}: stale audit.c must not be visible"
                    );
                    must(&core, &mut session, &mut txn, "ROLLBACK");
                    assert_pristine(&core, false, &tag);
                    // 失敗版の積み直しの後も、確定済みは DDL 前の形で autocommit の発火は `42703`。
                    assert_eq!(peek(&core, AUTO_FIRE), "42703", "{tag}: autocommit after");
                }
                _ => {
                    must(&core, &mut session, &mut txn, "ROLLBACK TO before_ddl");
                    // 完全な DDL を積み直す。発火して COMMIT でき、確定後の autocommit の発火も DDL 後の形で通る。
                    for d in DDL {
                        must(&core, &mut session, &mut txn, d);
                    }
                    let n = fire(&core, &mut session, &mut txn, entry, &Hook::None)
                        .unwrap_or_else(|e| panic!("{tag}: {e:?}"));
                    assert_eq!(n, expected_ok(entry).result.unwrap(), "{tag}");
                    assert_eq!(
                        snapshot(&core, &mut session, &mut txn),
                        (expected_ok(entry).tt, expected_ok(entry).audit),
                        "{tag}"
                    );
                    must(&core, &mut session, &mut txn, "COMMIT");
                    assert_eq!(peek(&core, "SELECT c FROM p"), "", "{tag}");
                    assert_eq!(
                        peek(&core, "SELECT id, c FROM audit ORDER BY id"),
                        expected_ok(entry).audit,
                        "{tag}: committed audit"
                    );
                    assert_eq!(peek(&core, AUTO_FIRE), "ok", "{tag}: autocommit after");
                    assert_eq!(
                        peek(&core, "SELECT id, c FROM audit WHERE id = 9"),
                        "[SignedInteger(9), SignedInteger(5)]",
                        "{tag}: autocommit fire writes the body value"
                    );
                }
            }
        }
    }
}

/// 再試行の 1 ケース: 名前・ループ回数・期待する文言・中断の仕掛けの生成。
type RetryCase<'a> = (&'a str, u32, String, Box<dyn Fn() -> Hook>);

/// 利用者キャンセル・切断・期限切れ・本体の途中の中断・1 行 COPY の確定の中断で失敗した後、DDL の後の SAVEPOINT へ
/// `ROLLBACK TO` で戻すと、行は空に戻り、同じ文が（中断なしで）通って絶対値が出る。COMMIT の後の autocommit と
/// その後の発火も絶対値で確かめ、DDL を先に確定させた世界（B）と応答の列が一致する。
#[test]
fn an_interrupted_statement_passes_after_rollback_to_the_savepoint() {
    for entry in ENTRIES {
        // 本体の外の poll 回数 `P0` と、確認点の中央（本体の途中）を較正する。
        let (c0, _g0) = build("sql3739-retry-p0", 0, false);
        let calls = Rc::new(Cell::new(0));
        run_world(
            &c0,
            entry,
            true,
            &Hook::Poll {
                calls: Rc::clone(&calls),
                at: 0,
                reason: InterruptReason::UserCancel,
            },
        );
        let p0 = calls.get();
        assert!(p0 >= 1, "{entry:?}");
        let (probe_n, _gn) = build("sql3739-retry-n", LOOPS, false);
        let (probe_0, _gz) = build("sql3739-retry-z", 0, false);
        let (t0, tn) = (
            sweep(&probe_0, entry, true, |_| {}),
            sweep(&probe_n, entry, true, |_| {}),
        );
        let mid = in_loop_range(t0, tn).2;
        let big = 1024 * (p0 + 4);

        let cases: Vec<RetryCase> = vec![
            (
                "user_cancel",
                big,
                "canceling statement due to user request".to_string(),
                Box::new(move || Hook::Poll {
                    calls: Rc::new(Cell::new(0)),
                    at: p0 + 2,
                    reason: InterruptReason::UserCancel,
                }),
            ),
            (
                "client_gone",
                big,
                "canceling statement due to user request".to_string(),
                Box::new(move || Hook::Poll {
                    calls: Rc::new(Cell::new(0)),
                    at: p0 + 2,
                    reason: InterruptReason::ClientGone,
                }),
            ),
            (
                "expired",
                LOOPS,
                TIMEOUT_MSG.to_string(),
                Box::new(|| Hook::Expired),
            ),
            (
                "probe",
                LOOPS,
                TIMEOUT_MSG.to_string(),
                Box::new(move || Hook::Fire(mid)),
            ),
        ];
        for (name, loops, msg, mk) in cases {
            let tag = format!("{entry:?} {name}");
            let mut seen = Vec::new();
            for in_tx in [true, false] {
                let (core, _g) = if in_tx {
                    build("sql3739-retry", loops, false)
                } else {
                    build_committed("sql3739-retry", loops, false)
                };
                let mut session = bound_session("alice");
                let mut txn = core.new_session_transaction();
                must(&core, &mut session, &mut txn, "BEGIN");
                if in_tx {
                    for d in DDL {
                        must(&core, &mut session, &mut txn, d);
                    }
                }
                must(&core, &mut session, &mut txn, "SAVEPOINT after_ddl");
                let e = fire(&core, &mut session, &mut txn, entry, &mk()).expect_err(&tag);
                let interrupted = err_obs(&e);
                assert_eq!(txn.status(), TransactionStatus::Failed, "{tag}");
                must(&core, &mut session, &mut txn, "ROLLBACK TO after_ddl");
                let emptied = snapshot(&core, &mut session, &mut txn);
                let again = fire(&core, &mut session, &mut txn, entry, &Hook::None)
                    .unwrap_or_else(|e| panic!("{tag}: retry must pass: {e:?}"));
                let retried = snapshot(&core, &mut session, &mut txn);
                must(&core, &mut session, &mut txn, "COMMIT");
                let committed = (
                    peek(&core, "SELECT id, body FROM s.tt ORDER BY id"),
                    peek(&core, "SELECT id, c FROM audit ORDER BY id"),
                );
                let fired = peek(&core, AUTO_FIRE);
                seen.push((
                    interrupted,
                    emptied,
                    again,
                    retried,
                    committed,
                    fired,
                    peek(&core, "SELECT id, c FROM audit WHERE id = 9"),
                ));
            }
            assert_eq!(seen[0], seen[1], "{tag}: A and B must agree");
            let ok = expected_ok(entry);
            let want = (
                ("57014", msg),
                (String::new(), String::new()),
                ok.result.clone().expect("ok"),
                (ok.tt.clone(), ok.audit.clone()),
                (ok.tt, ok.audit),
                "ok".to_string(),
                "[SignedInteger(9), SignedInteger(5)]".to_string(),
            );
            let got = &seen[0];
            assert_eq!(
                (
                    (got.0 .0, got.0 .1.clone()),
                    got.1.clone(),
                    got.2,
                    got.3.clone(),
                    got.4.clone(),
                    got.5.clone(),
                    got.6.clone()
                ),
                want,
                "{tag}: absolute"
            );
        }
    }
}

// ---- 部分適用（文の途中で止まる形） ----

/// 文の途中で止まる原因。
#[derive(Clone, Copy, Debug, PartialEq)]
enum Stop {
    /// 本体の途中（2 行目のループ内）の期限切れ。
    Interrupt,
    /// 2 行目（`CopyOne` は唯一の行）が先行文のキーと重複（`23505`）。1 行目は適用済みの位置で止まる。
    DupKey,
    /// 2 行目の本体の書き込み（`audit` の同じキー。事前に 1 行置いてある）が `23505`。
    BodyDup,
}

const STOPS: [Stop; 3] = [Stop::Interrupt, Stop::DupKey, Stop::BodyDup];
const PRIOR: &str = "INSERT INTO s.tt (id, body) VALUES (10, 'pre')";

/// 部分適用の検証用の世界。`seed` が真なら `audit` に id 2 の行を DDL の前に置く（`BodyDup` の衝突相手）。
/// `committed` が真なら DDL を autocommit で確定済み（世界 B）。
fn partial_world(label: &str, seed: bool, committed: bool) -> (EngineCore, CleanupGuard) {
    let (core, g) = build(label, LOOPS, false);
    if seed {
        setup(
            &core,
            "alice",
            "INSERT INTO audit (id, note) VALUES (2, 'seed')",
        );
    }
    if committed {
        for d in DDL {
            setup(&core, "alice", d);
        }
    }
    (core, g)
}

/// 文の途中で止まる確認点（`Stop::Interrupt`）を、先行文つきの同じ前置きで測って中央を返す。
fn mid_with_prior(entry: Entry, in_tx: bool) -> u32 {
    let (c0, _g0) = build_with("sql3739-pmid0", &default_body(0), false);
    let (cn, _gn) = build("sql3739-pmidn", LOOPS, false);
    let prefix = [PRIOR];
    if !in_tx {
        for c in [&c0, &cn] {
            for d in DDL {
                setup(c, "alice", d);
            }
        }
    }
    let t0 = sweep_with(&c0, entry, in_tx, &prefix, |_| {});
    let tn = sweep_with(&cn, entry, in_tx, &prefix, |_| {});
    in_loop_range(t0, tn).2
}

/// 先行文（発火して成功）の後の SAVEPOINT から、途中で止まる文を流して `ROLLBACK TO` で戻した断面。
#[derive(Debug, PartialEq, Clone)]
struct PartialObs {
    code: &'static str,
    failed: bool,
    /// `ROLLBACK TO` の後の Tx 内の行（先行文の値だけが残る）。
    in_tx: (String, String),
    /// COMMIT の後に別セッションの autocommit から読んだ行。
    committed: (String, String),
    /// COMMIT 後の autocommit の発火の応答と、その後の `audit`。
    after_fire: (String, String),
}

fn run_partial(core: &EngineCore, entry: Entry, stop: Stop, in_tx: bool, mid: u32) -> PartialObs {
    let mut session = bound_session("alice");
    let mut txn = core.new_session_transaction();
    must(core, &mut session, &mut txn, "BEGIN");
    if in_tx {
        for d in DDL {
            must(core, &mut session, &mut txn, d);
        }
    }
    must(core, &mut session, &mut txn, PRIOR);
    must(core, &mut session, &mut txn, "SAVEPOINT sp");
    let (hook, variant) = match stop {
        Stop::Interrupt => (Hook::Fire(mid), Variant::Plain),
        Stop::DupKey => (Hook::None, Variant::DupKey),
        Stop::BodyDup => (Hook::None, Variant::Plain),
    };
    let e = fire_variant(core, &mut session, &mut txn, entry, &hook, variant)
        .expect_err("the statement must stop");
    let failed = txn.status() == TransactionStatus::Failed;
    must(core, &mut session, &mut txn, "ROLLBACK TO sp");
    let in_tx_rows = (
        rows_in(
            core,
            &mut session,
            &mut txn,
            "SELECT id, body FROM s.tt ORDER BY id",
        ),
        rows_in(
            core,
            &mut session,
            &mut txn,
            "SELECT id, c FROM audit ORDER BY id",
        ),
    );
    must(core, &mut session, &mut txn, "COMMIT");
    let committed = (
        peek(core, "SELECT id, body FROM s.tt ORDER BY id"),
        peek(core, "SELECT id, c FROM audit ORDER BY id"),
    );
    let fired = peek(core, AUTO_FIRE);
    PartialObs {
        code: e.wire_code(),
        failed,
        in_tx: in_tx_rows,
        committed,
        after_fire: (fired, peek(core, "SELECT id, c FROM audit ORDER BY id")),
    }
}

/// 文の途中で止まる形（本体の途中の中断・2 行目の重複・2 行目の本体の書き込みの重複）で、先行する成功文の値だけが残る
/// ことを、Tx の中（`ROLLBACK TO` の後）・COMMIT の後の別セッション・その後の autocommit の発火のすべてで絶対値で確かめる。
/// 失敗した文の行は `Failed` の間は読めないため、戻した後の値で部分適用の有無を見る（1 行目が適用済みの位置で止まる形）。
#[test]
fn a_statement_stopped_midway_leaves_only_the_prior_statement() {
    for entry in ENTRIES {
        for stop in STOPS {
            let tag = format!("{entry:?} {stop:?}");
            let mut seen = Vec::new();
            for in_tx in [true, false] {
                let mid = if stop == Stop::Interrupt {
                    mid_with_prior(entry, in_tx)
                } else {
                    0
                };
                let (core, _g) = partial_world("sql3739-partial", stop == Stop::BodyDup, !in_tx);
                seen.push(run_partial(&core, entry, stop, in_tx, mid));
            }
            assert_eq!(seen[0], seen[1], "{tag}: A and B must agree");
            let seed_audit = if stop == Stop::BodyDup {
                "[SignedInteger(2), Null]|"
            } else {
                ""
            };
            let tt = "[SignedInteger(10), Text(\"pre\")]";
            let audit = format!("{seed_audit}[SignedInteger(10), SignedInteger(5)]");
            let code = if stop == Stop::Interrupt {
                "57014"
            } else {
                "23505"
            };
            // 後続の autocommit の発火（id 9）は id 順で先行文の行（id 10）の前に並ぶ。
            let fired_audit = format!(
                "{seed_audit}[SignedInteger(9), SignedInteger(5)]|[SignedInteger(10), SignedInteger(5)]"
            );
            let want = PartialObs {
                code,
                failed: true,
                in_tx: (tt.to_string(), audit.clone()),
                committed: (tt.to_string(), audit),
                after_fire: ("ok".to_string(), fired_audit),
            };
            assert_eq!(seen[0], want, "{tag}: absolute");
        }
    }
}

// ---- 暗黙 Tx（複数文メッセージ） ----

type MsgResult = Result<(), (&'static str, String)>;

/// 暗黙 Tx で `stmts` を順に実行し、末尾に `copy` があれば `COPY s.tt` を確定する（wire-server の複数文メッセージと
/// 同じ呼び出し順）。途中で失敗したら暗黙 Tx を破棄してセッションを受信前へ戻す。
fn run_implicit(core: &EngineCore, stmts: &[&str], copy: Option<&[u8]>) -> MsgResult {
    run_implicit_with_path(core, None, stmts, copy)
}

/// 末尾の COPY 文を `COPY_STMT` 以外（他テナントの SCHEMA を指す形など）にできる版。
type CopyTail<'a> = Option<(&'a str, &'a [u8])>;

/// [`run_implicit`] の初期セッションへ `search_path`（`<sp>, public`）を設定してから流す版。暗黙 Tx の入口でも
/// 他テナントの SCHEMA を探索させ、越境しないことを確かめるために使う。
fn run_implicit_with_path(
    core: &EngineCore,
    search_path: Option<&str>,
    stmts: &[&str],
    copy: Option<&[u8]>,
) -> MsgResult {
    run_implicit_tail(core, search_path, stmts, copy.map(|d| (COPY_STMT, d)))
}

/// 暗黙 Tx の本体。末尾の COPY は文と入力を呼び出し側が決める。
fn run_implicit_tail(
    core: &EngineCore,
    search_path: Option<&str>,
    stmts: &[&str],
    copy: CopyTail<'_>,
) -> MsgResult {
    let mut session = bound_session("alice");
    if let Some(sp) = search_path {
        core.execute_sql_in_session(
            &ctx("alice"),
            &mut session,
            &format!("SET search_path = {sp}, public"),
        )
        .expect("set search_path");
    }
    let before = session.clone();
    let mut txn = core.new_session_transaction();
    let fail =
        |txn: &mut SessionTransaction<'_>, session: &mut SessionState, e: SqlSurfaceError| {
            txn.abort_implicit();
            *session = before.clone();
            err_obs(&e)
        };
    core.begin_implicit_transaction_for(&mut txn, &session, stmts)
        .map_err(|e| err_obs(&e))?;
    for sql in stmts {
        if let Err(e) = tx_as(core, "alice", &mut session, &mut txn, sql) {
            return Err(fail(&mut txn, &mut session, e));
        }
    }
    if let Some((stmt, data)) = copy {
        let r = copy_batch(core, "alice", &mut session, &mut txn, stmt, data)
            .and_then(|b| copy_commit(core, "alice", &mut session, &mut txn, b));
        if let Err(e) = r {
            return Err(fail(&mut txn, &mut session, e));
        }
    }
    match txn.commit_implicit(&mut session) {
        Ok(()) => Ok(()),
        Err(e) => Err(fail(&mut txn, &mut session, e)),
    }
}

/// 同じ文列を明示 Tx（`BEGIN` ... `COMMIT`）で流す。失敗は `ROLLBACK`。
fn run_explicit(core: &EngineCore, stmts: &[&str], copy: Option<&[u8]>) -> MsgResult {
    let mut session = bound_session("alice");
    let mut txn = core.new_session_transaction();
    must(core, &mut session, &mut txn, "BEGIN");
    let mut r: Result<(), SqlSurfaceError> = Ok(());
    for sql in stmts {
        r = tx_as(core, "alice", &mut session, &mut txn, sql).map(|_| ());
        if r.is_err() {
            break;
        }
    }
    if r.is_ok() {
        if let Some(data) = copy {
            r = copy_batch(core, "alice", &mut session, &mut txn, COPY_STMT, data)
                .and_then(|b| copy_commit(core, "alice", &mut session, &mut txn, b))
                .map(|_| ());
        }
    }
    match r {
        Ok(()) => {
            must(core, &mut session, &mut txn, "COMMIT");
            Ok(())
        }
        Err(e) => {
            must(core, &mut session, &mut txn, "ROLLBACK");
            Err(err_obs(&e))
        }
    }
}

const AUTO_FIRE: &str = "INSERT INTO s.tt (id, body) VALUES (9, 'z')";

/// 確定済みの状態の断面。最後に autocommit の発火を試す（本体が読む形の確認）。
fn post_state(core: &EngineCore, q_probe: &str) -> Vec<String> {
    vec![
        peek(core, "SELECT id, body FROM s.tt ORDER BY id"),
        peek(core, "SELECT id FROM audit ORDER BY id"),
        peek(core, "SELECT c FROM p"),
        peek(core, q_probe),
        peek(core, AUTO_FIRE),
    ]
}

struct Shape {
    name: &'static str,
    ddl: &'static [&'static str],
    body: &'static str,
    /// DDL の後に流す文（`COPY` を末尾に付けるときは `copy`）。
    stmts: &'static [&'static str],
    copy: Option<&'static [u8]>,
    /// 絶対値: 成功なら `None`、失敗なら SQLSTATE。
    code: Option<&'static str>,
    /// 絶対値: メッセージ後の確定済み状態の断面（`post_state` の並び）。
    post: [&'static str; 5],
    q_probe: &'static str,
}

const INS: &str = "INSERT INTO s.tt (id, body) VALUES (1, 'x'), (2, 'y')";
const TT_OK: &str = "[SignedInteger(1), Text(\"x\")]|[SignedInteger(2), Text(\"y\")]";
const AUDIT_OK: &str = "[SignedInteger(1)]|[SignedInteger(2)]";
const BODY_Q: &str = "BEGIN INSERT INTO q (x) VALUES (NEW.id); RETURN NEW; END";
const BODY_A: &str = "DECLARE v p.a%TYPE; BEGIN RETURN NEW; END";
const BODY_CLASH: &str =
    "DECLARE c INTEGER := 1; BEGIN PERFORM 1 FROM p WHERE c = 1; RETURN NEW; END";
const ADD_C: &[&str] = &["ALTER TABLE p ADD COLUMN c INTEGER"];

fn shapes() -> Vec<Shape> {
    vec![
        Shape {
            name: "add_column_then_insert",
            ddl: DDL,
            body: "",
            stmts: &[INS],
            copy: None,
            code: None,
            post: [
                TT_OK,
                AUDIT_OK,
                "",
                "[SignedInteger(5)]|[SignedInteger(5)]",
                "ok",
            ],
            q_probe: "SELECT c FROM audit ORDER BY id",
        },
        Shape {
            name: "create_table_then_insert",
            ddl: &["CREATE TABLE q (x INTEGER)"],
            body: BODY_Q,
            stmts: &[INS],
            copy: None,
            code: None,
            post: [
                TT_OK,
                "",
                "42703",
                "[SignedInteger(1)]|[SignedInteger(2)]",
                "ok",
            ],
            q_probe: "SELECT x FROM q ORDER BY x",
        },
        Shape {
            name: "drop_column_then_insert",
            ddl: &["ALTER TABLE p DROP COLUMN a"],
            body: BODY_A,
            stmts: &[INS],
            copy: None,
            code: Some("42703"),
            // 巻き戻るので `p.a` は残り、後の autocommit の発火は通る。
            post: ["", "", "42703", "", "ok"],
            q_probe: "SELECT a FROM p",
        },
        Shape {
            name: "added_column_clashes_with_variable",
            ddl: ADD_C,
            body: BODY_CLASH,
            stmts: &[INS],
            copy: None,
            code: Some("42702"),
            post: ["", "", "42703", "42703", "ok"],
            q_probe: "SELECT c FROM p",
        },
        Shape {
            name: "duplicate_key_rolls_back_everything",
            ddl: DDL,
            body: "",
            stmts: &[INS, "INSERT INTO s.tt (id, body) VALUES (1, 'dup')"],
            copy: None,
            code: Some("23505"),
            post: ["", "", "42703", "42703", "42703"],
            q_probe: "SELECT c FROM audit",
        },
        Shape {
            name: "unknown_column_after_a_fired_insert",
            ddl: DDL,
            body: "",
            stmts: &[INS, "INSERT INTO s.tt (id, nope) VALUES (9, 'z')"],
            copy: None,
            code: Some("42703"),
            post: ["", "", "42703", "42703", "42703"],
            q_probe: "SELECT c FROM audit",
        },
        Shape {
            name: "trailing_copy",
            ddl: DDL,
            body: "",
            stmts: &[],
            copy: Some(b"1\tx\n2\ty\n"),
            code: None,
            post: [
                TT_OK,
                AUDIT_OK,
                "",
                "[SignedInteger(5)]|[SignedInteger(5)]",
                "ok",
            ],
            q_probe: "SELECT c FROM audit ORDER BY id",
        },
        Shape {
            name: "trailing_copy_conflicts_with_an_earlier_insert",
            ddl: DDL,
            body: "",
            stmts: &["INSERT INTO s.tt (id, body) VALUES (1, 'x')"],
            copy: Some(b"1\tdup\n"),
            code: Some("23505"),
            post: ["", "", "42703", "42703", "42703"],
            q_probe: "SELECT c FROM audit",
        },
    ]
}

/// 暗黙 Tx の `ALTER ...; INSERT ...` が、同じ文列の明示 Tx と、DDL を先に確定した世界の同じ文と一致する。
/// 失敗した形は、DDL・行・監査がすべて消え、次の autocommit の発火が DDL 前の形になる。
#[test]
fn implicit_message_matches_explicit_tx() {
    for (i, shape) in shapes().iter().enumerate() {
        let body = if shape.body.is_empty() {
            default_body(0)
        } else {
            shape.body.to_string()
        };
        let stmts_a: Vec<&str> = shape
            .ddl
            .iter()
            .chain(shape.stmts.iter())
            .copied()
            .collect();

        let (ci, _gi) = build_with(&format!("sql3739-impl-{i}"), &body, false);
        let implicit = run_implicit(&ci, &stmts_a, shape.copy);
        let (ce, _ge) = build_with(&format!("sql3739-expl-{i}"), &body, false);
        let explicit = run_explicit(&ce, &stmts_a, shape.copy);
        let (cb, _gb) = build_with(&format!("sql3739-base-{i}"), &body, false);
        for d in shape.ddl {
            setup(&cb, "alice", d);
        }
        let committed = run_implicit(&cb, shape.stmts, shape.copy);

        assert_eq!(implicit, explicit, "{}: implicit vs explicit", shape.name);
        assert_eq!(
            implicit, committed,
            "{}: implicit vs ddl committed first",
            shape.name
        );
        assert_eq!(
            implicit.as_ref().err().map(|e| e.0),
            shape.code,
            "{}: absolute code",
            shape.name
        );
        let post_i = post_state(&ci, shape.q_probe);
        let post_e = post_state(&ce, shape.q_probe);
        assert_eq!(post_i, post_e, "{}: state after the message", shape.name);
        assert_eq!(post_i, shape.post, "{}: absolute state", shape.name);
    }
}

// ---- 3 テナント・未コミットの不可視 ----

/// alice の世界に加え、`present` なら bob・carol が同名の SCHEMA `s`・表 `s.tt`・public の `audit` の同じキーの行を
/// 持つ。bob・carol の行は alice の DDL より前に入れる（追加列は NULL になる）。
fn tenant_world(label: &str, body: &str, present: bool) -> (EngineCore, CleanupGuard) {
    let (core, g) = build_with(label, body, false);
    if present {
        for (t, tag) in [("bob", "b"), ("carol", "c")] {
            setup(&core, t, "CREATE SCHEMA s");
            setup(
                &core,
                t,
                "CREATE TABLE s.tt (id BIGINT PRIMARY KEY, body TEXT)",
            );
            setup(
                &core,
                t,
                &format!("INSERT INTO s.tt (id, body) VALUES (1, '{tag}1'), (2, '{tag}2')"),
            );
            setup(
                &core,
                t,
                &format!("INSERT INTO audit (id, note) VALUES (1, '{tag}1'), (2, '{tag}2')"),
            );
        }
    }
    (core, g)
}

fn others(core: &EngineCore) -> Vec<String> {
    let mut v = Vec::new();
    for t in ["bob", "carol"] {
        v.push(peek_as(core, t, "SELECT id, body FROM s.tt ORDER BY id"));
        v.push(peek_as(core, t, "SELECT id, note FROM audit ORDER BY id"));
    }
    v
}

/// alice の中断・暗黙 Tx・COPY の応答は、bob・carol が同名の SCHEMA・表・同じキーの行を持つ世界と、誰も持たない世界で
/// 同一（件数・文言・Tx 内の行）で、bob・carol の行は前後で不変。
#[test]
fn tenants_do_not_leak_into_interrupt_implicit_and_copy() {
    let (present, _gp) = tenant_world("sql3739-ten-present", &default_body(LOOPS), true);
    let (absent, _ga) = tenant_world("sql3739-ten-absent", &default_body(LOOPS), false);
    let others_before = others(&present);
    assert_eq!(
        others_before,
        [
            "[SignedInteger(1), Text(\"b1\")]|[SignedInteger(2), Text(\"b2\")]",
            "[SignedInteger(1), Text(\"b1\")]|[SignedInteger(2), Text(\"b2\")]",
            "[SignedInteger(1), Text(\"c1\")]|[SignedInteger(2), Text(\"c2\")]",
            "[SignedInteger(1), Text(\"c1\")]|[SignedInteger(2), Text(\"c2\")]",
        ]
    );
    for entry in ENTRIES {
        for hook in [Hook::None, Hook::Fire(40), Hook::Expired] {
            let a = run_world(&present, entry, true, &hook);
            let b = run_world(&absent, entry, true, &hook);
            assert_eq!(a, b, "{entry:?}");
            match hook {
                Hook::None => assert_eq!(a, expected_ok(entry), "{entry:?}"),
                _ => assert_eq!(a, expected_interrupted(TIMEOUT_MSG), "{entry:?}"),
            }
        }
    }
    // 暗黙 Tx（成功と失敗）。DDL を確定してしまうため、メッセージごとに新しい世界で流す。
    let ok: Vec<&str> = DDL.iter().copied().chain([INS]).collect();
    let dup: Vec<&str> = ok.iter().copied().chain([INS]).collect();
    for (stmts, want) in [(&ok, Ok(())), (&dup, Err("23505"))] {
        let (p, _gp) = tenant_world("sql3739-ten-msg-p", &default_body(0), true);
        let (a, _ga) = tenant_world("sql3739-ten-msg-a", &default_body(0), false);
        let (rp, ra) = (run_implicit(&p, stmts, None), run_implicit(&a, stmts, None));
        assert_eq!(rp, ra, "{stmts:?}");
        assert_eq!(rp.map_err(|e| e.0), want, "{stmts:?}");
        assert_eq!(
            others(&p),
            others_before,
            "other tenants must not change: {stmts:?}"
        );
    }
    assert_eq!(
        others(&present),
        others_before,
        "other tenants must not change"
    );
}

/// alice が DDL を積んだ Tx で発火して COMMIT しても、bob・carol の行は不変で、alice の行も彼らから見えない。
#[test]
fn committed_effects_stay_inside_alice() {
    let (core, _g) = tenant_world("sql3739-ten-commit", &default_body(0), true);
    let before = others(&core);
    let mut session = bound_session("alice");
    let mut txn = core.new_session_transaction();
    must(&core, &mut session, &mut txn, "BEGIN");
    for d in DDL {
        must(&core, &mut session, &mut txn, d);
    }
    fire(&core, &mut session, &mut txn, Entry::Copy, &Hook::None).expect("fire");
    must(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(others(&core), before);
    assert_eq!(
        peek(&core, "SELECT id, c FROM audit ORDER BY id"),
        "[SignedInteger(1), SignedInteger(5)]|[SignedInteger(2), SignedInteger(5)]"
    );
    // 定義は全テナント共有（public）で、行はテナントに閉じる。bob の監査行の追加列は NULL のまま。
    assert_eq!(
        peek_as(&core, "bob", "SELECT id, c FROM audit ORDER BY id"),
        "[SignedInteger(1), Null]|[SignedInteger(2), Null]"
    );
}

/// bob・carol が SCHEMA `hidden`（bob）・`vault`（carol）に表を持つ世界（`present`）、誰も持たない世界（`absent`）、
/// alice 自身が同形の SCHEMA・表を持つ世界（`own`。陽性対照）を作る。
fn foreign_world(label: &str, body: &str, kind: &str) -> (EngineCore, CleanupGuard) {
    let (core, g) = build_with(label, body, false);
    let create = |tenant: &str| {
        setup(&core, tenant, "CREATE SCHEMA hidden");
        setup(
            &core,
            tenant,
            "CREATE TABLE hidden.secret (x INTEGER, id BIGINT)",
        );
        setup(&core, tenant, "CREATE SCHEMA vault");
        setup(&core, tenant, "CREATE TABLE vault.keep (y INTEGER)");
    };
    match kind {
        "present" => {
            // bob は hidden、carol は vault を持つ（互いの SCHEMA は持たない）。
            setup(&core, "bob", "CREATE SCHEMA hidden");
            setup(
                &core,
                "bob",
                "CREATE TABLE hidden.secret (x INTEGER, id BIGINT)",
            );
            setup(&core, "carol", "CREATE SCHEMA vault");
            setup(&core, "carol", "CREATE TABLE vault.keep (y INTEGER)");
        }
        "own" => create("alice"),
        _ => {}
    }
    (core, g)
}

/// 越境の 1 形: 名前・search_path・本体・不在の表の応答（SQLSTATE・文言）。
type ForeignShape<'a> = (&'a str, Option<&'a str>, &'a str, (&'a str, &'a str));

/// 他テナントの SCHEMA の表を本体が `%TYPE`・`%ROWTYPE`・`search_path` 経由の FROM で指しても、誰も持たない世界と
/// 応答（SQLSTATE・文言）が同一（`42P01`）。明示 Tx の INSERT・COPY・1 行 COPY、中断、暗黙 Tx、暗黙 Tx の末尾 COPY の各入口で
/// 確かめ、入口ごとの絶対値（`57014` か `42P01` と文言）も固定する。陽性対照として、alice 自身が同形の表を持つ世界では
/// 全形・全入口で通り、`search_path` を外すと（`from_bob`）通らない（暗黙 Tx・末尾 COPY の入口が `search_path` で
/// SCHEMA を探していることの証明）。
#[test]
fn foreign_schema_tables_look_missing_at_interrupt_implicit_and_copy() {
    // (名前, search_path, 本体, 不在の表の応答)。
    let shapes: [ForeignShape; 3] = [
        (
            "type_bob",
            None,
            "DECLARE v hidden.secret.x%TYPE; BEGIN RETURN NEW; END",
            ("42P01", "undefined table: relation"),
        ),
        (
            "rowtype_carol",
            None,
            "DECLARE r vault.keep%ROWTYPE; BEGIN RETURN NEW; END",
            ("42P01", "undefined table: relation"),
        ),
        (
            "from_bob",
            Some("hidden"),
            "DECLARE x INTEGER := 1; BEGIN PERFORM 1 FROM secret WHERE x = 1; RETURN NEW; END",
            ("42P01", "undefined table: secret"),
        ),
    ];
    let observe = |core: &EngineCore, search_path: Option<&str>| -> Vec<(String, MsgResult)> {
        let mut seen = Vec::new();
        let sp = |session: &mut SessionState| {
            if let Some(sp) = search_path {
                core.execute_sql_in_session(
                    &ctx("alice"),
                    session,
                    &format!("SET search_path = {sp}, public"),
                )
                .expect("set search_path");
            }
        };
        // 明示 Tx の 3 入口（中断なし）と、確認点の総当たりの先頭の一部。
        let mut hooks: Vec<(String, Entry, Hook)> = ENTRIES
            .iter()
            .map(|e| (format!("{e:?} none"), *e, Hook::None))
            .collect();
        for n in [0u32, 4, 8, 16, 64] {
            hooks.push((format!("interrupt {n}"), Entry::Values, Hook::Fire(n)));
        }
        for (what, entry, hook) in hooks {
            let mut session = bound_session("alice");
            sp(&mut session);
            let mut txn = core.new_session_transaction();
            must(core, &mut session, &mut txn, "BEGIN");
            must(core, &mut session, &mut txn, "CREATE TABLE q (x INTEGER)");
            let r = fire(core, &mut session, &mut txn, entry, &hook)
                .map(|_| ())
                .map_err(|e| err_obs(&e));
            must(core, &mut session, &mut txn, "ROLLBACK");
            seen.push((what, r));
        }
        // 暗黙 Tx と末尾 COPY。
        seen.push((
            "implicit".into(),
            run_implicit_with_path(
                core,
                search_path,
                &["CREATE TABLE q (x INTEGER)", INS],
                None,
            ),
        ));
        seen.push((
            "implicit_copy".into(),
            run_implicit_with_path(
                core,
                search_path,
                // 直前の `implicit` が確定する自分の世界でも衝突しないよう、表名とキーを変える。
                &["CREATE TABLE q2 (x INTEGER)"],
                Some(b"5\tx\n"),
            ),
        ));
        seen
    };
    let timeout: MsgResult = Err(("57014", TIMEOUT_MSG.to_string()));
    for (name, search_path, body, (code, msg)) in shapes {
        let missing: MsgResult = Err((code, msg.to_string()));
        let (present, _gp) = foreign_world("sql3739-for-present", body, "present");
        let (absent, _gq) = foreign_world("sql3739-for-absent", body, "absent");
        let (own, _go) = foreign_world("sql3739-for-own", body, "own");
        let a = observe(&present, search_path);
        let b = observe(&absent, search_path);
        assert_eq!(a, b, "{name}: indistinguishable from a missing table");
        // 入口ごとの絶対値。最初の確認点（`interrupt 0`）だけは本体に届く前に `57014`、それ以外は本体で `42P01`。
        for (what, r) in &a {
            let want = if what == "interrupt 0" {
                &timeout
            } else {
                &missing
            };
            assert_eq!(r, want, "{name}/{what}");
        }
        assert_eq!(a.len(), 10, "{name}: every entry is observed");
        // 陽性対照: alice 自身の同形の表なら全入口で通る（`interrupt N` は本体の途中で中断しうるので `57014` も許す）。
        for (what, r) in observe(&own, search_path) {
            if what.starts_with("interrupt") {
                assert!(
                    r == Ok(()) || r == timeout,
                    "{name}/{what} (own): {r:?} must pass or time out"
                );
            } else {
                assert_eq!(r, Ok(()), "{name}/{what} (own): own table must resolve");
            }
        }
        // `search_path` を外すと同じ本体が解決できない: 暗黙 Tx・末尾 COPY の入口が `search_path` を引き継ぐ証明。
        if search_path.is_some() {
            // 先の観測が確定した行・表を引き継がないよう、新しい世界で確かめる。
            let (fresh, _gf) = foreign_world("sql3739-for-own-nopath", body, "own");
            let no_path = observe(&fresh, None);
            for (what, r) in &no_path {
                let want = if what == "interrupt 0" {
                    &timeout
                } else {
                    &missing
                };
                assert_eq!(r, want, "{name}/{what} (own, no search_path)");
            }
        }
    }
}

/// 他テナントの SCHEMA を指す文（INSERT・COPY・ALTER TABLE）は、DDL 済みの明示 Tx・暗黙 Tx のどちらでも、誰も持たない
/// 世界と SQLSTATE・文言・Tx の状態が一致し（`3F000 schema does not exist`）、bob の行・定義は変わらず、alice の
/// DDL も残らない。alice 自身が持つ世界（陽性対照）では INSERT・COPY は通り、ALTER は既知の拒否（Tx 内の SCHEMA 配下の DDL）。
// tracked: #3533
#[test]
fn statements_naming_a_foreign_schema_look_missing_in_every_entry() {
    const BOB_ROWS: &str = "[SignedInteger(7), SignedInteger(1)]";
    let stmts: [(&str, &str, bool); 3] = [
        (
            "insert",
            "INSERT INTO hidden.secret (x, id) VALUES (1, 1)",
            false,
        ),
        (
            "alter",
            "ALTER TABLE hidden.secret ADD COLUMN z INTEGER",
            false,
        ),
        ("copy", "COPY hidden.secret (x, id) FROM STDIN", true),
    ];
    let world = |kind: &str| {
        let (core, g) = build_with("sql3739-fstmt", &default_body(0), false);
        match kind {
            "present" => {
                setup(&core, "bob", "CREATE SCHEMA hidden");
                setup(
                    &core,
                    "bob",
                    "CREATE TABLE hidden.secret (x INTEGER, id BIGINT)",
                );
                setup(
                    &core,
                    "bob",
                    "INSERT INTO hidden.secret (x, id) VALUES (7, 1)",
                );
            }
            "own" => {
                setup(&core, "alice", "CREATE SCHEMA hidden");
                setup(
                    &core,
                    "alice",
                    "CREATE TABLE hidden.secret (x INTEGER, id BIGINT)",
                );
            }
            _ => {}
        }
        (core, g)
    };
    let missing: MsgResult = Err(("3F000", "schema does not exist: hidden".to_string()));
    // 1 つの入口で流した結果: (応答, 明示 Tx の最終状態。暗黙 Tx は None)。
    let run = |core: &EngineCore, stmt: &str, is_copy: bool, explicit: bool| {
        let data: &[u8] = b"1\t1\n";
        if explicit {
            let mut session = bound_session("alice");
            let mut txn = core.new_session_transaction();
            must(core, &mut session, &mut txn, "BEGIN");
            for d in DDL {
                must(core, &mut session, &mut txn, d);
            }
            let r = if is_copy {
                copy_batch(core, "alice", &mut session, &mut txn, stmt, data)
                    .and_then(|b| copy_commit(core, "alice", &mut session, &mut txn, b))
                    .map(|_| ())
            } else {
                tx_as(core, "alice", &mut session, &mut txn, stmt).map(|_| ())
            };
            let status = txn.status();
            must(core, &mut session, &mut txn, "ROLLBACK");
            (r.map_err(|e| err_obs(&e)), Some(status))
        } else {
            let mut list: Vec<&str> = DDL.to_vec();
            let r = if is_copy {
                run_implicit_tail(core, None, &list, Some((stmt, data)))
            } else {
                list.push(stmt);
                run_implicit_tail(core, None, &list, None)
            };
            (r, None)
        }
    };
    for (name, stmt, is_copy) in stmts {
        for explicit in [true, false] {
            let tag = format!("{name} explicit={explicit}");
            let (present, _gp) = world("present");
            let (absent, _ga) = world("absent");
            let a = run(&present, stmt, is_copy, explicit);
            let b = run(&absent, stmt, is_copy, explicit);
            assert_eq!(a, b, "{tag}: indistinguishable from a missing SCHEMA");
            let status = explicit.then_some(TransactionStatus::Failed);
            assert_eq!(a, (missing.clone(), status), "{tag}: absolute");
            // 失敗した文は何も残さない: alice の DDL は消え、bob の行・定義は不変。
            assert_pristine(&present, false, &tag);
            assert_eq!(
                peek_as(&present, "bob", "SELECT x, id FROM hidden.secret"),
                BOB_ROWS,
                "{tag}: bob rows"
            );
            assert_eq!(
                peek_as(&present, "bob", "SELECT z FROM hidden.secret"),
                "42703",
                "{tag}: bob definition"
            );
            // 失敗の後の autocommit の発火は DDL 前の形（`42703`）で、応答も不在の世界と同じ。
            assert_eq!(peek(&present, AUTO_FIRE), peek(&absent, AUTO_FIRE), "{tag}");
            assert_eq!(peek(&present, AUTO_FIRE), "42703", "{tag}");
        }
        // 自分の autocommit 経路（COPY は autocommit では流せないので除く）。
        if !is_copy {
            let (present, _gp) = world("present");
            let (absent, _ga) = world("absent");
            let go = |core: &EngineCore| {
                core.execute_sql_in_session(&ctx("alice"), &mut bound_session("alice"), stmt)
                    .map(|_| ())
                    .map_err(|e| err_obs(&e))
            };
            assert_eq!(go(&present), go(&absent), "{name}: autocommit");
            assert_eq!(go(&present), missing, "{name}: autocommit absolute");
        }
        // 陽性対照: alice 自身が持つ世界。INSERT・COPY は通って行が入り、ALTER は Tx 内なら既知の拒否・autocommit なら通る。
        for explicit in [true, false] {
            let (own, _go) = world("own");
            let (r, status) = run(&own, stmt, is_copy, explicit);
            if name == "alter" {
                let (code, msg) = r.expect_err("schema DDL inside a transaction is rejected");
                assert_eq!(code, "0A000", "{name} explicit={explicit} (own)");
                assert!(
                    msg.contains("DDL on relations inside a schema"),
                    "{name}: {msg}"
                );
                assert_eq!(status.is_some(), explicit);
            } else {
                assert_eq!(r, Ok(()), "{name} explicit={explicit} (own)");
            }
        }
    }
    // 陽性対照（autocommit の ALTER は通る）。
    let (own, _go) = world("own");
    own.execute_sql_in_session(
        &ctx("alice"),
        &mut bound_session("alice"),
        "ALTER TABLE hidden.secret ADD COLUMN z INTEGER",
    )
    .expect("own alter in autocommit");
    assert_eq!(peek(&own, "SELECT z FROM hidden.secret"), "");
}

/// alice の Tx 中の変更（追加列・作った表・行）は、同テナントの別セッション・bob・carol から見えない。COMMIT 後だけ
/// alice の別セッションから見える（public の定義は全テナント共有、行はテナントに閉じる）。単一 writer のため、alice の
/// Tx 中に別セッションから書かず、読み取りだけで確かめる。
#[test]
fn uncommitted_effects_are_invisible_until_commit() {
    let (core, _g) = tenant_world("sql3739-invisible", &default_body(0), true);
    let mut session = bound_session("alice");
    let mut txn = core.new_session_transaction();
    must(&core, &mut session, &mut txn, "BEGIN");
    for d in DDL {
        must(&core, &mut session, &mut txn, d);
    }
    must(&core, &mut session, &mut txn, "CREATE TABLE q (x INTEGER)");
    fire(&core, &mut session, &mut txn, Entry::Values, &Hook::None).expect("fire");
    let (tt, audit) = snapshot(&core, &mut session, &mut txn);
    assert_eq!(tt, expected_ok(Entry::Values).tt);
    assert_eq!(audit, expected_ok(Entry::Values).audit);

    let bob_rows = "[SignedInteger(1), Text(\"b1\")]|[SignedInteger(2), Text(\"b2\")]";
    for tenant in ["alice", "bob", "carol"] {
        assert_eq!(
            peek_as(&core, tenant, "SELECT c FROM p"),
            "42703",
            "{tenant}"
        );
        assert_eq!(
            peek_as(&core, tenant, "SELECT c FROM audit"),
            "42703",
            "{tenant}"
        );
        assert_eq!(
            peek_as(&core, tenant, "SELECT x FROM q"),
            "42P01",
            "{tenant}"
        );
    }
    assert_eq!(peek_as(&core, "alice", "SELECT id FROM s.tt"), "");
    assert_eq!(peek_as(&core, "alice", "SELECT id FROM audit"), "");
    assert_eq!(
        peek_as(&core, "bob", "SELECT id, body FROM s.tt ORDER BY id"),
        bob_rows
    );

    must(&core, &mut session, &mut txn, "COMMIT");
    assert_eq!(
        peek(&core, "SELECT id, body FROM s.tt ORDER BY id"),
        expected_ok(Entry::Values).tt
    );
    assert_eq!(peek(&core, "SELECT x FROM q"), "");
    // COMMIT 後も bob の SCHEMA の行は alice の行を含まず、定義だけが共有される。
    assert_eq!(
        peek_as(&core, "bob", "SELECT id, body FROM s.tt ORDER BY id"),
        bob_rows
    );
    assert_eq!(peek_as(&core, "bob", "SELECT c FROM p"), "");
}
/// 従来方式の public 表 `led`（利用者指定の行 id で Public・Private の行を持てる表）に、bob・carol が Public 行・Private 行を
/// 持つ。SQL の INSERT は常に Private を書くため、Public 行は公開 API の `insert_typed_row` で作る
/// （SCHEMA 配下の表の Public 行は公開 API で作れないため、この形は `led` に限る）。
fn legacy_world(label: &str, body: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            "led",
            vec![ColumnDef::new("note", ColumnType::Text, false)],
        ))
        .expect("create table");
    for (tenant, id, vis, note) in [
        ("bob", 1u64, Visibility::Public, "pub-b"),
        ("bob", 2, Visibility::Private, "prv-b"),
        ("carol", 3, Visibility::Public, "pub-c"),
        ("carol", 4, Visibility::Private, "prv-c"),
        ("alice", 10, Visibility::Private, "mine"),
    ] {
        engine::tenant::insert_typed_row(
            &storage,
            "led",
            &ctx(tenant),
            id,
            vis,
            &[Value::Text(note.to_string())],
            &OperationId::parse(&format!("seed-led-{id}")).expect("operation id"),
        )
        .expect("insert row");
    }
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    setup(&core, "alice", "CREATE SCHEMA s");
    setup(
        &core,
        "alice",
        "CREATE TABLE s.tt (id BIGINT PRIMARY KEY, body TEXT)",
    );
    setup(
        &core,
        "alice",
        &format!("CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $${body}$$"),
    );
    setup(
        &core,
        "alice",
        "CREATE TRIGGER tt AFTER INSERT ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
    );
    (core, guard)
}

/// alice の本体が従来方式の public 表を更新・削除しても、bob・carol の Public 行・Private 行は書き換わらず消えない
/// （Public 行は全テナントから読めるが、他テナントは書けない・消せない）。COMMIT・ROLLBACK のどちらでも、
/// INSERT・COPY の各入口で確かめる。alice 自身の Private 行は COMMIT でだけ書き換わる。
#[test]
fn public_and_private_rows_of_other_tenants_survive_the_body_writes() {
    let body = "BEGIN UPDATE led SET note = 'hacked'; DELETE FROM led WHERE note = 'pub-b'; RETURN NEW; END";
    let read = |core: &EngineCore, t: &str| peek_as(core, t, "SELECT note FROM led ORDER BY note");
    let text = |n: &str| format!("[Text(\"{n}\")]");
    for entry in ENTRIES {
        for commit in [false, true] {
            let tag = format!("{entry:?} commit={commit}");
            let (core, _g) = legacy_world("sql3739-legacy", body);
            let before: Vec<String> = ["alice", "bob", "carol"]
                .iter()
                .map(|t| read(&core, t))
                .collect();
            assert_eq!(
                before[1],
                [text("prv-b"), text("pub-b"), text("pub-c")].join("|"),
                "{tag}"
            );
            let mut session = bound_session("alice");
            let mut txn = core.new_session_transaction();
            must(&core, &mut session, &mut txn, "BEGIN");
            must(&core, &mut session, &mut txn, "CREATE TABLE q (x INTEGER)");
            fire(&core, &mut session, &mut txn, entry, &Hook::None).expect("fire");
            must(
                &core,
                &mut session,
                &mut txn,
                if commit { "COMMIT" } else { "ROLLBACK" },
            );
            let after: Vec<String> = ["alice", "bob", "carol"]
                .iter()
                .map(|t| read(&core, t))
                .collect();
            assert_eq!(after[1], before[1], "{tag}: bob");
            assert_eq!(after[2], before[2], "{tag}: carol");
            let want_alice = if commit {
                [text("hacked"), text("pub-b"), text("pub-c")].join("|")
            } else {
                [text("mine"), text("pub-b"), text("pub-c")].join("|")
            };
            assert_eq!(after[0], want_alice, "{tag}: alice");
        }
    }
}
/// 1 つの形（DDL と本体）を、1 つの入口で、世界 A（DDL を同じ Tx に積む）か B（先に確定）で発火して ROLLBACK した結果。
fn run_shape(label: &str, shape: &Shape, entry: Entry, in_tx: bool) -> MsgResult {
    let body = if shape.body.is_empty() {
        default_body(0)
    } else {
        shape.body.to_string()
    };
    let (core, _g) = build_with(label, &body, false);
    if !in_tx {
        for d in shape.ddl {
            setup(&core, "alice", d);
        }
    }
    let mut session = bound_session("alice");
    let mut txn = core.new_session_transaction();
    must(&core, &mut session, &mut txn, "BEGIN");
    if in_tx {
        for d in shape.ddl {
            must(&core, &mut session, &mut txn, d);
        }
    }
    let r = fire(&core, &mut session, &mut txn, entry, &Hook::None)
        .map(|_| ())
        .map_err(|e| err_obs(&e));
    must(&core, &mut session, &mut txn, "ROLLBACK");
    r
}

/// 本体が読む形ごと（追加列・作った表・落とした列・変数との衝突）の INSERT・COPY・1 行 COPY の応答が、DDL を先に確定
/// した世界と一致し、絶対値（成功か SQLSTATE）とも一致する。COPY の確定の重ね見を外すと、落とした列・衝突の形が
/// 古いカタログを読んで食い違う。
#[test]
fn every_body_shape_agrees_with_committed_ddl_at_every_entry() {
    for (i, shape) in shapes().iter().take(4).enumerate() {
        for (j, entry) in ENTRIES.into_iter().enumerate() {
            let a = run_shape(&format!("sql3739-shape-a-{i}-{j}"), shape, entry, true);
            let b = run_shape(&format!("sql3739-shape-b-{i}-{j}"), shape, entry, false);
            assert_eq!(a, b, "{} {entry:?}: A and B must agree", shape.name);
            assert_eq!(
                a.as_ref().err().map(|e| e.0),
                shape.code,
                "{} {entry:?}: absolute",
                shape.name
            );
        }
    }
}
