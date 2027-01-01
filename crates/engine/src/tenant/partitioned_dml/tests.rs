//! 分割実行器（[`super`]）の単体テスト（Issue #1128）。入口の `pub(crate)` は結合テスト
//! から届かないため、モジュール内に置く。時間に依存する判定は疑似時計で決定的にし、
//! 実時間の閾値だけに頼るアサーションは書かない（#1213 の間欠失敗の再発防止）。
//!
//! 対象ビヘイビア（ポインタ）: RECOVER-11・RECOVER-12・TABLE-3・RLS-9・RLS-10・INDEX-4・
//! ERR-1/2/4。ADR `docs/design/partitioned-dml.md`。

use super::*;
use crate::catalog::{ColumnDef, ColumnType, TableSchema};
use crate::recovery::partitioned_job::JobRecord;
use crate::recovery::required_op_id::OperationId;
use crate::row_codec::Value;
use crate::storage::{RowInput, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use std::cell::Cell;
use std::convert::Infallible;

const TABLE: &str = "notes";

fn schema() -> TableSchema {
    TableSchema::new(TABLE, vec![ColumnDef::new("tag", ColumnType::Text, false)])
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn setup(name: &str) -> (Storage, CleanupGuard) {
    let path = unique_db_path(name);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    storage.create_table(&schema()).expect("create table");
    (storage, guard)
}

fn seed(storage: &Storage, tenant: &str, rows: &[(u64, &str)]) {
    let schema = schema();
    let txn = storage.begin_write_txn().expect("begin seed txn");
    {
        let mut t = txn
            .open_table(user_rows_table_def(&user_rows_table_name(TABLE)))
            .expect("open rows");
        for (id, tag) in rows {
            let metadata =
                crate::row_codec::encode_scalar_columns(&schema, &[Value::Text(tag.to_string())])
                    .expect("encode");
            let encoded = encode_row(&RowInput {
                tenant_id: tenant,
                visibility: Visibility::Private,
                embedding: &[],
                metadata: &metadata,
            })
            .expect("encode row");
            t.insert((tenant, *id), encoded.as_slice()).expect("insert");
            crate::storage::commit_log::note_row(&txn, TABLE, tenant, Visibility::Private);
        }
    }
    crate::catalog::bump_table_generation_in_txn(&txn, TABLE).expect("bump");
    crate::recovery::commit_boundary::commit(txn).expect("commit seed");
}

/// テナントの全行を `(id, tag)` の昇順で返す。
fn rows_of(storage: &Storage, tenant: &str) -> Vec<(u64, String)> {
    use redb::ReadableDatabase;
    let schema = schema();
    let read = storage.db().begin_read().expect("begin read");
    let t = read
        .open_table(user_rows_table_def(&user_rows_table_name(TABLE)))
        .expect("open rows");
    let mut out = Vec::new();
    for entry in t
        .range::<(&str, u64)>((
            std::ops::Bound::Included((tenant, 0u64)),
            std::ops::Bound::Included((tenant, u64::MAX)),
        ))
        .expect("range")
    {
        let (k, v) = entry.expect("entry");
        let (_, id) = k.value();
        let row =
            crate::storage::decode_row(crate::storage::rowid::RowId::from_legacy_id(id), v.value())
                .expect("decode");
        let values = crate::row_codec::decode_scalar_columns(&schema, &row.metadata).expect("cols");
        let tag = match values.first() {
            Some(Value::Text(s)) => s.clone(),
            other => panic!("unexpected value {other:?}"),
        };
        out.push((id, tag));
    }
    out
}

fn tag_of(c: &DmlCandidate<'_>) -> String {
    let schema = schema();
    let cols = crate::row_codec::scan_scalar_columns(&schema, c.metadata).expect("scan");
    cols.first()
        .copied()
        .flatten()
        .and_then(|v| v.as_text())
        .unwrap_or_default()
        .to_string()
}

fn limits(chunk: usize, budget: usize, hold_ms: u64) -> PartitionedDmlLimits {
    PartitionedDmlLimits {
        chunk_rows: NonZeroUsize::new(chunk).expect("non-zero"),
        scan_budget_rows: NonZeroUsize::new(budget).expect("non-zero"),
        max_writer_hold: Duration::from_millis(hold_ms),
        interrupted_record_limit: std::num::NonZeroU64::new(1_000).expect("non-zero"),
        ..PartitionedDmlLimits::default()
    }
}

fn hash(tag: &[u8]) -> content_hash::ContentHash {
    content_hash::ContentHash::for_test(tag)
}

fn job_record(storage: &Storage, tenant: &str, op: &OperationId) -> Option<JobRecord> {
    let txn = storage.begin_write_txn().expect("begin");
    let c = ctx(tenant);
    let key = JobKey::for_context(&c, TABLE, op);
    partitioned_job::lookup_in_write_txn(&txn, &key).expect("lookup")
}

fn ledger_has(storage: &Storage, tenant: &str, op: &OperationId) -> bool {
    let txn = storage.begin_write_txn().expect("begin");
    ledger::lookup_in_write_txn(&txn, tenant, TABLE, op).expect("lookup")
}

fn generation(storage: &Storage) -> u64 {
    storage.table_generation(TABLE).expect("generation")
}

/// 実時間に依存しない疑似時計（呼び出しごとに 1 ms 進む）。
struct TickClock {
    base: Instant,
    ticks: Cell<u64>,
}

impl TickClock {
    fn new() -> Self {
        Self {
            base: Instant::now(),
            ticks: Cell::new(0),
        }
    }
    fn now(&self) -> Instant {
        let t = self.ticks.get();
        self.ticks.set(t + 1);
        self.base + Duration::from_millis(t)
    }
}

type Pred = fn(&DmlCandidate<'_>) -> Result<bool, Infallible>;

fn match_x(c: &DmlCandidate<'_>) -> Result<bool, Infallible> {
    Ok(tag_of(c).starts_with('x'))
}

#[allow(clippy::too_many_arguments)]
fn run_delete(
    storage: &Storage,
    tenant: &str,
    op: &OperationId,
    h: &content_hash::ContentHash,
    lim: &PartitionedDmlLimits,
    max_total: Option<NonZeroUsize>,
    pred: impl FnMut(&DmlCandidate<'_>) -> Result<bool, Infallible>,
    hooks: &mut Hooks<'_>,
) -> Result<PartitionedDmlOutcome, PartitionedDmlFailure<Infallible>> {
    run_partitioned(
        storage,
        &crate::sql::privilege_gate::writer_recheck::StatementRole::unswitched(),
        TABLE,
        &ctx(tenant),
        LedgerWrite::Record(op),
        h,
        None,
        false,
        lim,
        max_total,
        None,
        Kind::Delete,
        None,
        pred,
        hooks,
    )
}

fn real_hooks<'a>(after: Option<&'a mut dyn FnMut(usize)>) -> Hooks<'a> {
    Hooks {
        clock: &Instant::now,
        sleep: &no_sleep,
        after_chunk: after,
        privilege: None,
    }
}

fn op(s: &str) -> OperationId {
    OperationId::parse(s).expect("valid op id")
}

#[test]
fn delete_completes_over_multiple_chunks_and_bumps_generation_per_changed_chunk() {
    let (storage, _g) = setup("pdml-delete-complete");
    let rows: Vec<(u64, &str)> = (1..=10).map(|i| (i, "x")).collect();
    seed(&storage, "t-a", &rows);
    let gen_before = generation(&storage);
    let o = op("op-del-1");
    let outcome = run_delete(
        &storage,
        "t-a",
        &o,
        &hash(b"h1"),
        &limits(3, 1000, 1000),
        None,
        match_x as Pred,
        &mut real_hooks(None),
    )
    .expect("completes");
    assert_eq!(outcome, PartitionedDmlOutcome::Completed { total_rows: 10 });
    assert!(rows_of(&storage, "t-a").is_empty());
    assert!(ledger_has(&storage, "t-a", &o));
    assert!(matches!(
        job_record(&storage, "t-a", &o),
        Some(JobRecord::Completed { total: 10, .. })
    ));
    // 10 行 / 幅 3 = 4 チャンク（3+3+3+1）。影響のあったチャンクごとに世代が進む。
    assert_eq!(generation(&storage), gen_before + 4);
}

#[test]
fn update_completes_and_leaves_non_matching_rows() {
    let (storage, _g) = setup("pdml-update-complete");
    seed(
        &storage,
        "t-a",
        &[(1, "x"), (2, "z"), (3, "x"), (4, "x"), (5, "z"), (6, "x")],
    );
    let o = op("op-upd-1");
    let assignments = [(0usize, Value::Text("y".to_string()))];
    let outcome = run_partitioned(
        &storage,
        &crate::sql::privilege_gate::writer_recheck::StatementRole::unswitched(),
        TABLE,
        &ctx("t-a"),
        LedgerWrite::Record(&o),
        &hash(b"hu"),
        None,
        false,
        &limits(2, 1000, 1000),
        None,
        None,
        Kind::Update {
            assignments: &assignments,
            set_exprs: &[],
        },
        None,
        match_x as Pred,
        &mut real_hooks(None),
    )
    .expect("completes");
    assert_eq!(outcome, PartitionedDmlOutcome::Completed { total_rows: 4 });
    let got = rows_of(&storage, "t-a");
    let tags: Vec<&str> = got.iter().map(|(_, t)| t.as_str()).collect();
    assert_eq!(tags, vec!["y", "z", "y", "y", "z", "y"]);
}

#[test]
fn zero_match_completes_with_ledger_entry_and_completed_record() {
    let (storage, _g) = setup("pdml-zero-match");
    seed(&storage, "t-a", &[(1, "z"), (2, "z")]);
    let o = op("op-zero");
    let outcome = run_delete(
        &storage,
        "t-a",
        &o,
        &hash(b"hz"),
        &limits(10, 1000, 1000),
        None,
        match_x as Pred,
        &mut real_hooks(None),
    )
    .expect("completes");
    assert_eq!(outcome, PartitionedDmlOutcome::Completed { total_rows: 0 });
    assert!(ledger_has(&storage, "t-a", &o));
    assert!(matches!(
        job_record(&storage, "t-a", &o),
        Some(JobRecord::Completed { total: 0, .. })
    ));
    assert_eq!(rows_of(&storage, "t-a").len(), 2);
}

#[test]
fn scan_budget_closes_chunks_without_too_many_rows_scanned() {
    let (storage, _g) = setup("pdml-scan-budget");
    let rows: Vec<(u64, &str)> = (1..=35).map(|i| (i, "z")).collect();
    seed(&storage, "t-a", &rows);
    let o = op("op-budget");
    let mut chunks = 0usize;
    let mut hook = |_: usize| chunks += 1;
    let outcome = run_delete(
        &storage,
        "t-a",
        &o,
        &hash(b"hb"),
        &limits(1000, 10, 1000),
        None,
        match_x as Pred,
        &mut real_hooks(Some(&mut hook)),
    )
    .expect("completes without TooManyRowsScanned");
    assert_eq!(outcome, PartitionedDmlOutcome::Completed { total_rows: 0 });
    // 走査予算 10 で 35 行: 10・10・10 でそれぞれ締め（コミット後フックは 3 回）、最後の 5 行で完了。
    assert_eq!(chunks, 3);
}

#[test]
fn zero_change_chunk_does_not_create_record_until_a_row_changes() {
    let (storage, _g) = setup("pdml-zero-change-no-record");
    let mut rows: Vec<(u64, &str)> = (1..=8).map(|i| (i, "z")).collect();
    rows.push((9, "x"));
    seed(&storage, "t-a", &rows);
    let o = op("op-nr");
    let seen: std::cell::RefCell<Vec<Option<JobRecord>>> = Default::default();
    let mut hook = |_: usize| seen.borrow_mut().push(job_record(&storage, "t-a", &o));
    run_delete(
        &storage,
        "t-a",
        &o,
        &hash(b"hn"),
        &limits(5, 3, 1000),
        None,
        match_x as Pred,
        &mut real_hooks(Some(&mut hook)),
    )
    .expect("completes");
    let seen = seen.into_inner();
    // 走査予算 3: id 1..3・4..6 は変更 0 件で記録を作らない。id 9 を含む第 3 チャンクで
    // 初めて記録（カーソル 9・件数 1）ができ、最後に空の範囲で完了する。
    assert_eq!(seen.len(), 3);
    assert!(seen.first().is_some_and(Option::is_none));
    assert!(seen.get(1).is_some_and(Option::is_none));
    assert!(matches!(
        seen.get(2),
        Some(Some(JobRecord::Running {
            cursor,
            processed: 1,
            ..
        })) if *cursor == RowId::from_legacy_id(9)
    ));
    assert_eq!(rows_of(&storage, "t-a").len(), 8);
}

#[test]
fn zero_change_chunk_with_record_updates_cursor_only() {
    let (storage, _g) = setup("pdml-zero-change-with-record");
    let mut rows: Vec<(u64, &str)> = vec![(1, "x")];
    rows.extend((2..=8).map(|i| (i, "z")));
    rows.push((9, "x"));
    seed(&storage, "t-a", &rows);
    let o = op("op-wr");
    let seen: std::cell::RefCell<Vec<Option<JobRecord>>> = Default::default();
    let mut hook = |_: usize| seen.borrow_mut().push(job_record(&storage, "t-a", &o));
    run_delete(
        &storage,
        "t-a",
        &o,
        &hash(b"hw"),
        &limits(5, 3, 1000),
        None,
        match_x as Pred,
        &mut real_hooks(Some(&mut hook)),
    )
    .expect("completes");
    let seen = seen.into_inner();
    assert!(matches!(
        seen.first(),
        Some(Some(JobRecord::Running {
            cursor,
            processed: 1,
            ..
        })) if *cursor == RowId::from_legacy_id(3)
    ));
    // 第 2 チャンク（id 4..6）は変更 0 件。記録のカーソルだけが進み、件数は据え置き。
    assert!(matches!(
        seen.get(1),
        Some(Some(JobRecord::Running {
            cursor,
            processed: 1,
            ..
        })) if *cursor == RowId::from_legacy_id(6)
    ));
}

#[test]
fn hold_limit_closes_scan_with_fake_clock() {
    let (storage, _g) = setup("pdml-hold-scan");
    let rows: Vec<(u64, &str)> = (1..=30).map(|i| (i, "x")).collect();
    seed(&storage, "t-a", &rows);
    let o = op("op-hold");
    let clock = TickClock::new();
    let now = || clock.now();
    let mut chunks = 0usize;
    let mut hook = |_: usize| chunks += 1;
    let mut hooks = Hooks {
        clock: &now,
        sleep: &no_sleep,
        after_chunk: Some(&mut hook),
        privilege: None,
    };
    // 1 呼び出し 1 ms 進む疑似時計と保持時間 5 ms で、幅（1000）に達する前に締まる。
    let outcome = run_delete(
        &storage,
        "t-a",
        &o,
        &hash(b"hh"),
        &limits(1000, 1000, 5),
        None,
        match_x as Pred,
        &mut hooks,
    )
    .expect("completes");
    assert_eq!(outcome, PartitionedDmlOutcome::Completed { total_rows: 30 });
    assert!(chunks >= 2, "hold limit must split the job: {chunks}");
    assert!(rows_of(&storage, "t-a").is_empty());
}

#[test]
fn hold_limit_cuts_apply_stage_and_cursor_is_last_applied_id() {
    let (storage, _g) = setup("pdml-hold-apply");
    let rows: Vec<(u64, &str)> = (1..=6).map(|i| (i, "x")).collect();
    seed(&storage, "t-a", &rows);
    let o = op("op-hold-apply");
    let jumped = Cell::new(false);
    let base = Instant::now();
    let now = || {
        if jumped.get() {
            base + Duration::from_secs(3600)
        } else {
            base
        }
    };
    // 走査の最後の行を評価した時点で時計を進める（以降の適用段で保持時間超過になる）。
    let pred = |c: &DmlCandidate<'_>| -> Result<bool, Infallible> {
        if c.id == 6 {
            jumped.set(true);
        }
        Ok(true)
    };
    let seen: std::cell::RefCell<Vec<Option<JobRecord>>> = Default::default();
    let mut hook = |_: usize| seen.borrow_mut().push(job_record(&storage, "t-a", &o));
    let mut hooks = Hooks {
        clock: &now,
        sleep: &no_sleep,
        after_chunk: Some(&mut hook),
        privilege: None,
    };
    run_delete(
        &storage,
        "t-a",
        &o,
        &hash(b"hha"),
        &limits(1000, 1000, 100),
        None,
        pred,
        &mut hooks,
    )
    .expect("completes");
    let seen = seen.into_inner();
    // 第 1 チャンクは 1 件だけ適用し、カーソルは最後に適用した id（1）。
    assert!(matches!(
        seen.first(),
        Some(Some(JobRecord::Running {
            cursor,
            processed: 1,
            ..
        })) if *cursor == RowId::from_legacy_id(1)
    ));
    assert!(rows_of(&storage, "t-a").is_empty());
}

#[test]
fn cancel_at_chunk_boundary_writes_cancelled_record_and_resend_is_rejected() {
    let (storage, _g) = setup("pdml-cancel-boundary");
    let rows: Vec<(u64, &str)> = (1..=9).map(|i| (i, "x")).collect();
    seed(&storage, "t-a", &rows);
    let o = op("op-resume");
    let h = hash(b"hr");
    let c = ctx("t-a");
    let registry = std::sync::Arc::clone(storage.partitioned_job_registry());
    let mut hook = |n: usize| {
        if n == 1 {
            let key = JobKey::for_context(&c, TABLE, &o);
            assert!(registry.request_cancel(&key));
        }
    };
    let err = run_delete(
        &storage,
        "t-a",
        &o,
        &h,
        &limits(3, 1000, 1000),
        None,
        match_x as Pred,
        &mut real_hooks(Some(&mut hook)),
    )
    .expect_err("cancelled at boundary");
    assert!(matches!(err.cause, PartitionedStopCause::CancelRequested));
    assert_eq!(err.committed_total, 3);
    assert_eq!(rows_of(&storage, "t-a").len(), 6);

    // 取り消し済み記録が書かれ（件数入り）、再送は `ResendCancelled` で拒否される。
    let key = JobKey::for_context(&c, TABLE, &o);
    let read_txn = storage.db().begin_read().expect("read");
    assert!(matches!(
        partitioned_job::lookup_in_read_txn(&read_txn, &key).expect("lookup"),
        Some(JobRecord::Cancelled { committed: 3, .. })
    ));
    drop(read_txn);
    let err = run_delete(
        &storage,
        "t-a",
        &o,
        &h,
        &limits(3, 1000, 1000),
        None,
        match_x as Pred,
        &mut real_hooks(None),
    )
    .expect_err("resend of cancelled");
    assert!(matches!(
        err.cause,
        PartitionedStopCause::ResendCancelled { committed: 3 }
    ));
    assert_eq!(rows_of(&storage, "t-a").len(), 6);
}

#[test]
fn interrupted_job_resumes_from_cursor_and_skips_rows_before_it() {
    let (storage, _g) = setup("pdml-interrupt-resume");
    let rows: Vec<(u64, &str)> = (1..=9).map(|i| (i, "x")).collect();
    seed(&storage, "t-a", &rows);
    let o = op("op-resume");
    let h = hash(b"hr");
    // 累計上限で 2 チャンク目に止める（1 チャンク目の 3 件は commit 済み）。
    let err = run_delete(
        &storage,
        "t-a",
        &o,
        &h,
        &limits(3, 1000, 1000),
        NonZeroUsize::new(5),
        match_x as Pred,
        &mut real_hooks(None),
    )
    .expect_err("limit exceeded");
    assert!(matches!(
        err.cause,
        PartitionedStopCause::AffectedRowsLimitExceeded { .. }
    ));
    assert_eq!(err.committed_total, 3);
    assert_eq!(rows_of(&storage, "t-a").len(), 6);

    // 再送で再開する。カーソル（3）より前の行は走査しない。
    let min_seen = Cell::new(u64::MAX);
    let pred = |c: &DmlCandidate<'_>| -> Result<bool, Infallible> {
        min_seen.set(min_seen.get().min(c.id));
        Ok(true)
    };
    let outcome = run_delete(
        &storage,
        "t-a",
        &o,
        &h,
        &limits(3, 1000, 1000),
        None,
        pred,
        &mut real_hooks(None),
    )
    .expect("resume completes");
    assert_eq!(outcome, PartitionedDmlOutcome::Completed { total_rows: 9 });
    assert_eq!(min_seen.get(), 4);
    assert!(rows_of(&storage, "t-a").is_empty());
}

#[test]
fn resend_after_completion_is_duplicate_or_content_mismatch() {
    let (storage, _g) = setup("pdml-resend");
    seed(&storage, "t-a", &[(1, "x")]);
    let o = op("op-resend");
    let h = hash(b"h-resend");
    run_delete(
        &storage,
        "t-a",
        &o,
        &h,
        &limits(5, 100, 1000),
        None,
        match_x as Pred,
        &mut real_hooks(None),
    )
    .expect("first run");
    let dup = run_delete(
        &storage,
        "t-a",
        &o,
        &h,
        &limits(5, 100, 1000),
        None,
        match_x as Pred,
        &mut real_hooks(None),
    )
    .expect_err("duplicate");
    assert!(matches!(
        dup.cause,
        PartitionedStopCause::Write(TenantWriteError::DuplicateOperationId)
    ));
    let mismatch = run_delete(
        &storage,
        "t-a",
        &o,
        &hash(b"other"),
        &limits(5, 100, 1000),
        None,
        match_x as Pred,
        &mut real_hooks(None),
    )
    .expect_err("mismatch");
    assert!(matches!(
        mismatch.cause,
        PartitionedStopCause::Write(TenantWriteError::OperationIdContentMismatch)
    ));
}

#[test]
fn resend_of_cancelled_job_is_rejected() {
    let (storage, _g) = setup("pdml-resend-cancelled");
    let rows: Vec<(u64, &str)> = (1..=6).map(|i| (i, "x")).collect();
    seed(&storage, "t-a", &rows);
    let o = op("op-cancelled");
    let h = hash(b"h-cancelled");
    let c = ctx("t-a");
    let registry = std::sync::Arc::clone(storage.partitioned_job_registry());
    let mut hook = |n: usize| {
        if n == 1 {
            registry.request_cancel(&JobKey::for_context(&c, TABLE, &o));
        }
    };
    run_delete(
        &storage,
        "t-a",
        &o,
        &h,
        &limits(2, 100, 1000),
        None,
        match_x as Pred,
        &mut real_hooks(Some(&mut hook)),
    )
    .expect_err("cancelled");
    let err = run_delete(
        &storage,
        "t-a",
        &o,
        &h,
        &limits(2, 100, 1000),
        None,
        match_x as Pred,
        &mut real_hooks(None),
    )
    .expect_err("cancelled resend");
    assert!(matches!(
        err.cause,
        PartitionedStopCause::ResendCancelled { committed: 2 }
    ));
}

/// 通常の DML が同じ `operation_id` を確定した状況を、別ハッシュの台帳エントリで再現する。
fn inject_normal_ledger_entry(storage: &Storage, tenant: &str, o: &OperationId) {
    let txn = storage.begin_write_txn().expect("begin");
    ledger::record_in_txn(
        &txn,
        tenant,
        TABLE,
        LedgerWrite::Record(o),
        &hash(b"normal"),
    )
    .expect("record");
    crate::storage::commit_log::note_table(&txn, TABLE);
    crate::catalog::bump_table_generation_in_txn(&txn, TABLE).expect("bump");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
}

#[test]
fn ledger_entry_between_chunks_stops_with_22023_when_no_job_record_exists() {
    // 記録あり（`Running` 記録がある間）は、通常の DML 側が台帳照合でジョブ表を引いて
    // 同じ `operation_id` を拒否するため、台帳エントリはそもそも作れない（#1127 の契約）。
    let (storage, _g) = setup("pdml-ledger-between-with");
    let rows: Vec<(u64, &str)> = (1..=6).map(|i| (i, "x")).collect();
    seed(&storage, "t-a", &rows);
    let o = op("op-led-1");
    let mut hook = |n: usize| {
        if n == 1 {
            let txn = storage.begin_write_txn().expect("begin");
            let res = ledger::record_in_txn(
                &txn,
                "t-a",
                TABLE,
                LedgerWrite::Record(&o),
                &hash(b"normal"),
            );
            assert!(res.is_err(), "normal DML must be refused while Running");
        }
    };
    run_delete(
        &storage,
        "t-a",
        &o,
        &hash(b"h-led"),
        &limits(2, 100, 1000),
        None,
        match_x as Pred,
        &mut real_hooks(Some(&mut hook)),
    )
    .expect("job still completes");

    // 記録なし（第 1 チャンクが変更 0 件）。
    let (storage, _g2) = setup("pdml-ledger-between-without");
    let mut rows: Vec<(u64, &str)> = (1..=8).map(|i| (i, "z")).collect();
    rows.push((9, "x"));
    seed(&storage, "t-a", &rows);
    let o = op("op-led-2");
    let mut hook = |n: usize| {
        if n == 1 {
            inject_normal_ledger_entry(&storage, "t-a", &o);
        }
    };
    let err = run_delete(
        &storage,
        "t-a",
        &o,
        &hash(b"h-led2"),
        &limits(5, 3, 1000),
        None,
        match_x as Pred,
        &mut real_hooks(Some(&mut hook)),
    )
    .expect_err("stopped");
    assert!(matches!(
        err.cause,
        PartitionedStopCause::Write(TenantWriteError::OperationIdContentMismatch)
    ));
    assert_eq!(err.committed_total, 0);
    assert_eq!(rows_of(&storage, "t-a").len(), 9);
}

#[test]
fn pre_existing_ledger_entry_stops_first_chunk_with_zero_side_effects() {
    let (storage, _g) = setup("pdml-ledger-first");
    seed(&storage, "t-a", &[(1, "x"), (2, "x")]);
    let o = op("op-led-first");
    inject_normal_ledger_entry(&storage, "t-a", &o);
    let gen_before = generation(&storage);
    let err = run_delete(
        &storage,
        "t-a",
        &o,
        &hash(b"h-first"),
        &limits(5, 100, 1000),
        None,
        match_x as Pred,
        &mut real_hooks(None),
    )
    .expect_err("stopped");
    assert!(matches!(
        err.cause,
        PartitionedStopCause::Write(TenantWriteError::OperationIdContentMismatch)
    ));
    assert_eq!(err.committed_total, 0);
    assert_eq!(rows_of(&storage, "t-a").len(), 2);
    assert_eq!(generation(&storage), gen_before);
    assert!(job_record(&storage, "t-a", &o).is_none());
}

#[test]
fn cumulative_affected_rows_limit_in_first_chunk_has_zero_side_effects() {
    let (storage, _g) = setup("pdml-limit-first");
    let rows: Vec<(u64, &str)> = (1..=10).map(|i| (i, "x")).collect();
    seed(&storage, "t-a", &rows);
    let o = op("op-lim-first");
    let gen_before = generation(&storage);
    let err = run_delete(
        &storage,
        "t-a",
        &o,
        &hash(b"h-lf"),
        &limits(10, 100, 1000),
        NonZeroUsize::new(2),
        match_x as Pred,
        &mut real_hooks(None),
    )
    .expect_err("limit");
    assert!(matches!(
        err.cause,
        PartitionedStopCause::AffectedRowsLimitExceeded { .. }
    ));
    assert_eq!(err.committed_total, 0);
    assert_eq!(rows_of(&storage, "t-a").len(), 10);
    assert_eq!(generation(&storage), gen_before);
    assert!(!ledger_has(&storage, "t-a", &o));
    assert!(job_record(&storage, "t-a", &o).is_none());
}

#[test]
fn cumulative_affected_rows_limit_mid_job_leaves_committed_chunks_only() {
    let (storage, _g) = setup("pdml-limit-mid");
    let rows: Vec<(u64, &str)> = (1..=10).map(|i| (i, "x")).collect();
    seed(&storage, "t-a", &rows);
    let o = op("op-lim-mid");
    let err = run_delete(
        &storage,
        "t-a",
        &o,
        &hash(b"h-lm"),
        &limits(3, 100, 1000),
        NonZeroUsize::new(5),
        match_x as Pred,
        &mut real_hooks(None),
    )
    .expect_err("limit");
    assert!(matches!(
        err.cause,
        PartitionedStopCause::AffectedRowsLimitExceeded { .. }
    ));
    // 第 1 チャンク（3 件）だけ commit 済み。超過する第 2 チャンクは適用しない。
    assert_eq!(err.committed_total, 3);
    assert_eq!(rows_of(&storage, "t-a").len(), 7);
}

#[test]
fn stale_expected_schema_is_rejected_before_any_change() {
    let (storage, _g) = setup("pdml-schema");
    seed(&storage, "t-a", &[(1, "x")]);
    let stale = TableSchema::new(
        TABLE,
        vec![ColumnDef::new("other", ColumnType::Text, false)],
    );
    let o = op("op-schema");
    let err = run_partitioned(
        &storage,
        &crate::sql::privilege_gate::writer_recheck::StatementRole::unswitched(),
        TABLE,
        &ctx("t-a"),
        LedgerWrite::Record(&o),
        &hash(b"h-s"),
        Some(&stale),
        false,
        &limits(5, 100, 1000),
        None,
        None,
        Kind::Delete,
        None,
        match_x as Pred,
        &mut real_hooks(None),
    )
    .expect_err("schema changed");
    assert!(matches!(
        err.cause,
        PartitionedStopCause::Write(TenantWriteError::Catalog(_))
    ));
    assert_eq!(rows_of(&storage, "t-a").len(), 1);
}

#[test]
fn early_failure_on_resumed_first_chunk_still_reports_committed_total() {
    let (storage, _g) = setup("pdml-resume-early-fail");
    let rows: Vec<(u64, &str)> = (1..=9).map(|i| (i, "x")).collect();
    seed(&storage, "t-a", &rows);
    let o = op("op-resume-early");
    let h = hash(b"h-re");
    let err = run_delete(
        &storage,
        "t-a",
        &o,
        &h,
        &limits(3, 1000, 1000),
        NonZeroUsize::new(5),
        match_x as Pred,
        &mut real_hooks(None),
    )
    .expect_err("interrupted by total limit");
    assert_eq!(err.committed_total, 3);

    // 再送の最初のチャンクがスキーマ検査で止まっても、commit 済みの 3 件を報告する。
    let stale = TableSchema::new(
        TABLE,
        vec![ColumnDef::new("other", ColumnType::Text, false)],
    );
    let err = run_partitioned(
        &storage,
        &crate::sql::privilege_gate::writer_recheck::StatementRole::unswitched(),
        TABLE,
        &ctx("t-a"),
        LedgerWrite::Record(&o),
        &h,
        Some(&stale),
        false,
        &limits(3, 1000, 1000),
        None,
        None,
        Kind::Delete,
        None,
        match_x as Pred,
        &mut real_hooks(None),
    )
    .expect_err("schema changed");
    assert!(matches!(
        err.cause,
        PartitionedStopCause::Write(TenantWriteError::Catalog(_))
    ));
    assert_eq!(err.committed_total, 3);
    assert_eq!(rows_of(&storage, "t-a").len(), 6);
}

#[test]
fn alter_table_between_chunks_stops_the_job() {
    let (storage, _g) = setup("pdml-alter-between");
    let rows: Vec<(u64, &str)> = (1..=6).map(|i| (i, "x")).collect();
    seed(&storage, "t-a", &rows);
    let bound = storage.get_table_schema(TABLE).expect("schema");
    let o = op("op-alter");
    let mut hook = |n: usize| {
        if n == 1 {
            storage
                .alter_table_add_column(TABLE, ColumnDef::new("extra", ColumnType::Text, true))
                .expect("alter");
        }
    };
    let err = run_partitioned(
        &storage,
        &crate::sql::privilege_gate::writer_recheck::StatementRole::unswitched(),
        TABLE,
        &ctx("t-a"),
        LedgerWrite::Record(&o),
        &hash(b"h-alt"),
        Some(&bound),
        false,
        &limits(2, 100, 1000),
        None,
        None,
        Kind::Delete,
        None,
        match_x as Pred,
        &mut real_hooks(Some(&mut hook)),
    )
    .expect_err("stopped by schema change");
    assert!(matches!(
        err.cause,
        PartitionedStopCause::Write(TenantWriteError::Catalog(_))
    ));
    assert_eq!(err.committed_total, 2);
    assert_eq!(rows_of(&storage, "t-a").len(), 4);
}

#[test]
fn disabled_ledger_is_rejected_without_touching_anything() {
    let (storage, _g) = setup("pdml-no-ledger");
    seed(&storage, "t-a", &[(1, "x")]);
    let gen_before = generation(&storage);
    let err = run_partitioned(
        &storage,
        &crate::sql::privilege_gate::writer_recheck::StatementRole::unswitched(),
        TABLE,
        &ctx("t-a"),
        LedgerWrite::Disabled,
        &hash(b"h-d"),
        None,
        false,
        &limits(5, 100, 1000),
        None,
        None,
        Kind::Delete,
        None,
        match_x as Pred,
        &mut real_hooks(None),
    )
    .expect_err("ledger required");
    assert!(matches!(err.cause, PartitionedStopCause::LedgerRequired));
    assert_eq!(err.committed_total, 0);
    assert_eq!(rows_of(&storage, "t-a").len(), 1);
    assert_eq!(generation(&storage), gen_before);
}

#[test]
fn already_registered_job_is_rejected() {
    let (storage, _g) = setup("pdml-already-running");
    seed(&storage, "t-a", &[(1, "x")]);
    let o = op("op-running");
    let c = ctx("t-a");
    let key = JobKey::for_context(&c, TABLE, &o);
    let _guard = storage
        .partitioned_job_registry()
        .try_register(&key)
        .expect("register");
    let err = run_delete(
        &storage,
        "t-a",
        &o,
        &hash(b"h-run"),
        &limits(5, 100, 1000),
        None,
        match_x as Pred,
        &mut real_hooks(None),
    )
    .expect_err("already running");
    assert!(matches!(err.cause, PartitionedStopCause::AlreadyRunning));
    assert_eq!(rows_of(&storage, "t-a").len(), 1);
}

#[test]
fn other_tenant_rows_and_jobs_are_untouched() {
    let (storage, _g) = setup("pdml-tenant-isolation");
    seed(&storage, "t-a", &[(1, "x"), (2, "x"), (3, "x")]);
    seed(&storage, "t-b", &[(1, "x"), (2, "x"), (3, "x")]);
    let o = op("op-iso");
    run_delete(
        &storage,
        "t-a",
        &o,
        &hash(b"h-iso"),
        &limits(2, 100, 1000),
        None,
        match_x as Pred,
        &mut real_hooks(None),
    )
    .expect("completes");
    assert!(rows_of(&storage, "t-a").is_empty());
    assert_eq!(rows_of(&storage, "t-b").len(), 3);
    assert!(job_record(&storage, "t-b", &o).is_none());
    assert!(!ledger_has(&storage, "t-b", &o));
}

#[test]
fn unique_violation_rolls_back_only_the_failing_chunk() {
    let (storage, _g) = setup("pdml-unique");
    storage
        .alter_table_add_unique_constraint(TABLE, &["tag"])
        .expect("add unique");
    seed(&storage, "t-a", &[(1, "x1"), (2, "x2"), (3, "x3")]);
    let o = op("op-uniq");
    let assignments = [(0usize, Value::Text("k".to_string()))];
    let err = run_partitioned(
        &storage,
        &crate::sql::privilege_gate::writer_recheck::StatementRole::unswitched(),
        TABLE,
        &ctx("t-a"),
        LedgerWrite::Record(&o),
        &hash(b"h-u"),
        None,
        false,
        &limits(1, 100, 1000),
        None,
        None,
        Kind::Update {
            assignments: &assignments,
            set_exprs: &[],
        },
        None,
        match_x as Pred,
        &mut real_hooks(None),
    )
    .expect_err("unique violation");
    assert!(matches!(
        err.cause,
        PartitionedStopCause::Write(TenantWriteError::UniqueViolation)
    ));
    assert_eq!(err.committed_total, 1);
    let got = rows_of(&storage, "t-a");
    let tags: Vec<&str> = got.iter().map(|(_, t)| t.as_str()).collect();
    assert_eq!(tags, vec!["k", "x2", "x3"]);
}

/// 走査中（commit 前）に届いた取り消しは、最終チャンクでも完了として返さず、
/// そのチャンクを破棄して行・ジョブ記録・世代を変えない。
#[test]
fn cancel_during_scan_of_only_chunk_discards_chunk_and_leaves_no_record() {
    let (storage, _g) = setup("pdml-cancel-mid-chunk");
    let rows: Vec<(u64, &str)> = (1..=3).map(|i| (i, "x")).collect();
    seed(&storage, "t-a", &rows);
    let o = op("op-cancel-mid");
    let h = hash(b"h-cm");
    let c = ctx("t-a");
    let gen_before = generation(&storage);
    let registry = std::sync::Arc::clone(storage.partitioned_job_registry());
    let pred = |cand: &DmlCandidate<'_>| -> Result<bool, Infallible> {
        if cand.id == 2 {
            let key = JobKey::for_context(&c, TABLE, &o);
            assert!(registry.request_cancel(&key));
        }
        Ok(true)
    };
    let err = run_delete(
        &storage,
        "t-a",
        &o,
        &h,
        &limits(100, 1000, 1000),
        None,
        pred,
        &mut real_hooks(None),
    )
    .expect_err("cancelled before commit");
    assert!(matches!(err.cause, PartitionedStopCause::CancelRequested));
    assert_eq!(err.committed_total, 0);
    assert_eq!(rows_of(&storage, "t-a").len(), 3);
    assert_eq!(generation(&storage), gen_before);
    assert!(!ledger_has(&storage, "t-a", &o));
    let key = JobKey::for_context(&c, TABLE, &o);
    let read_txn = storage.db().begin_read().expect("read");
    assert!(partitioned_job::lookup_in_read_txn(&read_txn, &key)
        .expect("lookup")
        .is_none());
}

/// 同時実行数の上限（テナント単位）は、同じ文言で拒否され副作用がない。
#[test]
fn concurrency_limit_per_tenant_rejects_without_side_effects() {
    let (storage, _g) = setup("pdml-conc-tenant");
    seed(&storage, "t-a", &[(1, "x")]);
    let other = op("op-other");
    let c = ctx("t-a");
    let _guard = storage
        .partitioned_job_registry()
        .try_register(&JobKey::for_context(&c, TABLE, &other))
        .expect("register");
    let gen_before = generation(&storage);
    let err = run_delete(
        &storage,
        "t-a",
        &op("op-new"),
        &hash(b"h-new"),
        &limits(5, 100, 1000),
        None,
        match_x as Pred,
        &mut real_hooks(None),
    )
    .expect_err("tenant limit");
    assert!(matches!(
        err.cause,
        PartitionedStopCause::ConcurrencyLimitReached
    ));
    assert_eq!(err.committed_total, 0);
    assert_eq!(rows_of(&storage, "t-a").len(), 1);
    assert_eq!(generation(&storage), gen_before);
}

/// 全体の上限も同じ停止原因になる（別テナントのジョブで枠が埋まっている場合）。
#[test]
fn concurrency_limit_total_rejects_with_same_cause() {
    let (storage, _g) = setup("pdml-conc-total");
    seed(&storage, "t-a", &[(1, "x")]);
    let other = op("op-other");
    let cb = ctx("t-b");
    let _guard = storage
        .partitioned_job_registry()
        .try_register(&JobKey::for_context(&cb, TABLE, &other))
        .expect("register");
    let mut lim = limits(5, 100, 1000);
    lim.max_jobs_total = NonZeroUsize::MIN;
    let err = run_delete(
        &storage,
        "t-a",
        &op("op-new"),
        &hash(b"h-new"),
        &lim,
        None,
        match_x as Pred,
        &mut real_hooks(None),
    )
    .expect_err("total limit");
    assert!(matches!(
        err.cause,
        PartitionedStopCause::ConcurrencyLimitReached
    ));
}

/// 新規ジョブの開始時に中断記録数の上限へ達していれば、副作用なしで `54000` 相当で止まる。
/// 既存の中断ジョブの再送（`Resume`）は上限の対象外。
#[test]
fn interrupted_record_limit_blocks_fresh_job_but_not_resume() {
    let (storage, _g) = setup("pdml-interrupted-limit");
    let rows: Vec<(u64, &str)> = (1..=9).map(|i| (i, "x")).collect();
    seed(&storage, "t-a", &rows);
    let mut lim = limits(3, 1000, 1000);
    lim.interrupted_record_limit = std::num::NonZeroU64::MIN;
    // 中断ジョブを 1 件作る（2 チャンク目で累計上限に達して止まる）。
    let o1 = op("op-int-1");
    let h1 = hash(b"h-int-1");
    run_delete(
        &storage,
        "t-a",
        &o1,
        &h1,
        &lim,
        NonZeroUsize::new(5),
        match_x as Pred,
        &mut real_hooks(None),
    )
    .expect_err("interrupted");
    let gen_before = generation(&storage);
    let err = run_delete(
        &storage,
        "t-a",
        &op("op-int-2"),
        &hash(b"h-int-2"),
        &lim,
        None,
        match_x as Pred,
        &mut real_hooks(None),
    )
    .expect_err("limit reached");
    assert!(matches!(
        err.cause,
        PartitionedStopCause::InterruptedRecordLimitReached
    ));
    assert_eq!(err.committed_total, 0);
    assert_eq!(generation(&storage), gen_before);
    // 既存ジョブの再送は上限の対象外で、再開して完了する。
    let outcome = run_delete(
        &storage,
        "t-a",
        &o1,
        &h1,
        &lim,
        None,
        match_x as Pred,
        &mut real_hooks(None),
    )
    .expect("resume");
    assert_eq!(outcome, PartitionedDmlOutcome::Completed { total_rows: 9 });
}

/// 再開ジョブがループ先頭で取り消されても、永続記録に基づき取り消し済み記録が書かれる。
#[test]
fn cancel_before_first_chunk_of_resumed_job_writes_cancelled_record() {
    let (storage, _g) = setup("pdml-cancel-resumed");
    let rows: Vec<(u64, &str)> = (1..=9).map(|i| (i, "x")).collect();
    seed(&storage, "t-a", &rows);
    let o = op("op-cr");
    let h = hash(b"h-cr");
    run_delete(
        &storage,
        "t-a",
        &o,
        &h,
        &limits(3, 1000, 1000),
        NonZeroUsize::new(5),
        match_x as Pred,
        &mut real_hooks(None),
    )
    .expect_err("interrupted");
    // 取り消し要求は登録後にしか立てられないため、述語内（1 行目の評価時）で要求する。
    let c = ctx("t-a");
    let registry = std::sync::Arc::clone(storage.partitioned_job_registry());
    let pred = |_: &DmlCandidate<'_>| -> Result<bool, Infallible> {
        registry.request_cancel(&JobKey::for_context(&c, TABLE, &o));
        Ok(true)
    };
    let err = run_delete(
        &storage,
        "t-a",
        &o,
        &h,
        &limits(3, 1000, 1000),
        None,
        pred,
        &mut real_hooks(None),
    )
    .expect_err("cancelled");
    assert!(matches!(err.cause, PartitionedStopCause::CancelRequested));
    let key = JobKey::for_context(&c, TABLE, &o);
    let read_txn = storage.db().begin_read().expect("read");
    assert!(matches!(
        partitioned_job::lookup_in_read_txn(&read_txn, &key).expect("lookup"),
        Some(JobRecord::Cancelled { committed: 3, .. })
    ));
}
// --- 文の期限（Issue #1953。SQL-71 (4)・SQL-32 のポインタ） ---
//
// 分割実行は `interrupt::suppressed` の下で動くため、期限は `chunk_loop` が注入時計で明示評価する。
// 実時間の期限は 1 時間先に置いて実時間の確認点（共有の適用段の `check`）を発火させず、疑似時計だけで
// 超過を作る。

/// 疑似時計: `jump_after` 回目以降の読み出しは `base + 2h`（実期限 `base + 1h` を超える）を返す。
struct JumpClock {
    base: Instant,
    reads: Cell<u32>,
    jump_after: Cell<u32>,
}

impl JumpClock {
    fn new(jump_after: u32) -> Self {
        Self {
            base: Instant::now(),
            reads: Cell::new(0),
            jump_after: Cell::new(jump_after),
        }
    }
    fn now(&self) -> Instant {
        let n = self.reads.get();
        self.reads.set(n + 1);
        if n >= self.jump_after.get() {
            self.base + Duration::from_secs(7200)
        } else {
            self.base
        }
    }
    fn deadline(&self) -> crate::interrupt::StatementDeadline {
        crate::interrupt::StatementDeadline::at(self.base + Duration::from_secs(3600))
    }
}

#[test]
fn deadline_before_first_chunk_leaves_no_trace() {
    let (storage, _g) = setup("pdml-deadline-first");
    let rows: Vec<(u64, &str)> = (1..=9).map(|i| (i, "x")).collect();
    seed(&storage, "t-a", &rows);
    let o = op("op-dl-first");
    let clock = JumpClock::new(0);
    let now = || clock.now();
    let _scope = crate::interrupt::DeadlineScope::install(clock.deadline());
    let mut hooks = Hooks {
        clock: &now,
        sleep: &no_sleep,
        after_chunk: None,
        privilege: None,
    };
    let err = run_delete(
        &storage,
        "t-a",
        &o,
        &hash(b"h-dl1"),
        &limits(3, 1000, 1000),
        None,
        match_x as Pred,
        &mut hooks,
    )
    .expect_err("deadline");
    assert!(matches!(err.cause, PartitionedStopCause::DeadlineExceeded));
    assert_eq!(err.committed_total, 0);
    assert_eq!(rows_of(&storage, "t-a").len(), 9);
    assert!(job_record(&storage, "t-a", &o).is_none());
    assert!(!ledger_has(&storage, "t-a", &o));
}

#[test]
fn deadline_after_first_chunk_keeps_committed_chunk_and_resend_resumes() {
    let (storage, _g) = setup("pdml-deadline-resume");
    let rows: Vec<(u64, &str)> = (1..=9).map(|i| (i, "x")).collect();
    seed(&storage, "t-a", &rows);
    let o = op("op-dl-resume");
    let h = hash(b"h-dl2");
    let clock = JumpClock::new(u32::MAX);
    let now = || clock.now();
    {
        let _scope = crate::interrupt::DeadlineScope::install(clock.deadline());
        // 第 1 チャンクの commit 後（after_chunk）に時計を期限の先へ進める。
        let mut hook = |n: usize| {
            if n == 1 {
                clock.jump_after.set(0);
            }
        };
        let mut hooks = Hooks {
            clock: &now,
            sleep: &no_sleep,
            after_chunk: Some(&mut hook),
            privilege: None,
        };
        let err = run_delete(
            &storage,
            "t-a",
            &o,
            &h,
            &limits(3, 1000, 1000),
            None,
            match_x as Pred,
            &mut hooks,
        )
        .expect_err("deadline");
        assert!(matches!(err.cause, PartitionedStopCause::DeadlineExceeded));
        // commit 済みのチャンクは残り、実行中だったチャンクは巻き戻る。
        assert_eq!(err.committed_total, 3);
        assert_eq!(rows_of(&storage, "t-a").len(), 6);
        assert!(matches!(
            job_record(&storage, "t-a", &o),
            Some(JobRecord::Running { processed: 3, .. })
        ));
    }
    // 同じ operation_id を期限なしで再送すると続きから完走し、累計が正しい。
    let outcome = run_delete(
        &storage,
        "t-a",
        &o,
        &h,
        &limits(3, 1000, 1000),
        None,
        match_x as Pred,
        &mut real_hooks(None),
    )
    .expect("resume completes");
    assert_eq!(outcome, PartitionedDmlOutcome::Completed { total_rows: 9 });
    assert!(rows_of(&storage, "t-a").is_empty());
}

#[test]
fn deadline_during_scan_discards_the_running_chunk() {
    let (storage, _g) = setup("pdml-deadline-scan");
    let rows: Vec<(u64, &str)> = (1..=6).map(|i| (i, "x")).collect();
    seed(&storage, "t-a", &rows);
    let o = op("op-dl-scan");
    let clock = JumpClock::new(u32::MAX);
    let now = || clock.now();
    let _scope = crate::interrupt::DeadlineScope::install(clock.deadline());
    // 3 行目の評価で時計を期限の先へ進める（走査の行ごとの確認点で検出される）。
    let pred = |c: &DmlCandidate<'_>| -> Result<bool, Infallible> {
        if c.id == 3 {
            clock.jump_after.set(0);
        }
        Ok(true)
    };
    let mut hooks = Hooks {
        clock: &now,
        sleep: &no_sleep,
        after_chunk: None,
        privilege: None,
    };
    let err = run_delete(
        &storage,
        "t-a",
        &o,
        &hash(b"h-dl3"),
        &limits(1000, 1000, 1000),
        None,
        pred,
        &mut hooks,
    )
    .expect_err("deadline");
    assert!(matches!(err.cause, PartitionedStopCause::DeadlineExceeded));
    assert_eq!(err.committed_total, 0);
    assert_eq!(rows_of(&storage, "t-a").len(), 6);
    assert!(job_record(&storage, "t-a", &o).is_none());
    assert!(!ledger_has(&storage, "t-a", &o));
}

#[test]
fn deadline_during_apply_discards_the_running_chunk_instead_of_committing_partially() {
    let (storage, _g) = setup("pdml-deadline-apply");
    let rows: Vec<(u64, &str)> = (1..=6).map(|i| (i, "x")).collect();
    seed(&storage, "t-a", &rows);
    let o = op("op-dl-apply");
    let clock = JumpClock::new(u32::MAX);
    let now = || clock.now();
    let _scope = crate::interrupt::DeadlineScope::install(clock.deadline());
    // 走査の最後の行を評価した時点では期限内のままにし、走査を終えた直後（適用段の最初の時計読み出し）
    // から期限超過にする。走査の行ごとの確認は「評価の後」に 1 回時計を読むため、最後の行の読み出しは
    // 適用段より前に済んでいる。
    let evaluated = Cell::new(0u32);
    let pred = |_: &DmlCandidate<'_>| -> Result<bool, Infallible> {
        evaluated.set(evaluated.get() + 1);
        if evaluated.get() == 6 {
            // この行の確認（1 回）の後から超過させる。
            clock.jump_after.set(clock.reads.get() + 1);
        }
        Ok(true)
    };
    let mut hooks = Hooks {
        clock: &now,
        sleep: &no_sleep,
        after_chunk: None,
        privilege: None,
    };
    let err = run_delete(
        &storage,
        "t-a",
        &o,
        &hash(b"h-dl4"),
        &limits(1000, 1000, 1000),
        None,
        pred,
        &mut hooks,
    )
    .expect_err("deadline");
    assert!(matches!(err.cause, PartitionedStopCause::DeadlineExceeded));
    assert_eq!(evaluated.get(), 6, "the scan stage must have completed");
    // 1 件目の適用後に期限を検出しても、そのチャンクは commit されない（部分 commit にしない）。
    assert_eq!(err.committed_total, 0);
    assert_eq!(rows_of(&storage, "t-a").len(), 6);
    assert!(job_record(&storage, "t-a", &o).is_none());
    assert!(!ledger_has(&storage, "t-a", &o));
}

// --- チャンク間隔の待機（Issue #2071。SQL-77 のポインタ。疑似 sleep で決定的に検証する） ---

fn interval_limits(chunk: usize, interval_ms: u64) -> PartitionedDmlLimits {
    PartitionedDmlLimits {
        chunk_interval: Duration::from_millis(interval_ms),
        ..limits(chunk, 1000, 1000)
    }
}

#[test]
fn zero_chunk_interval_never_sleeps_and_keeps_existing_behavior() {
    let (storage, _g) = setup("pdml-interval-zero");
    let rows: Vec<(u64, &str)> = (1..=9).map(|i| (i, "x")).collect();
    seed(&storage, "t-a", &rows);
    // `real_hooks` の sleep は呼ばれたら panic する（既定 0 では一度も呼ばれない）。
    let outcome = run_delete(
        &storage,
        "t-a",
        &op("op-iv-zero"),
        &hash(b"h-iv0"),
        &limits(3, 1000, 1000),
        None,
        match_x as Pred,
        &mut real_hooks(None),
    )
    .expect("completes");
    assert_eq!(outcome, PartitionedDmlOutcome::Completed { total_rows: 9 });
    assert!(rows_of(&storage, "t-a").is_empty());
}

#[test]
fn chunk_interval_sleeps_between_chunks_in_slices() {
    let (storage, _g) = setup("pdml-interval-slices");
    let rows: Vec<(u64, &str)> = (1..=9).map(|i| (i, "x")).collect();
    seed(&storage, "t-a", &rows);
    let slept: std::cell::RefCell<Vec<u64>> = Default::default();
    let sleep = |d: Duration| slept.borrow_mut().push(d.as_millis() as u64);
    let mut hooks = Hooks {
        clock: &Instant::now,
        sleep: &sleep,
        after_chunk: None,
        privilege: None,
    };
    let outcome = run_delete(
        &storage,
        "t-a",
        &op("op-iv-slices"),
        &hash(b"h-iv1"),
        &interval_limits(3, 35),
        None,
        match_x as Pred,
        &mut hooks,
    )
    .expect("completes");
    assert_eq!(outcome, PartitionedDmlOutcome::Completed { total_rows: 9 });
    // 3 チャンクの各 commit 後に待つ（最初の前では待たず、完了を確かめる 4 回目の空走査の後も待たない）。
    assert_eq!(
        *slept.borrow(),
        vec![10, 10, 10, 5, 10, 10, 10, 5, 10, 10, 10, 5],
        "slices of 10 ms with the remainder last, once per chunk boundary"
    );
}

#[test]
fn cancel_during_interval_stops_without_waiting_for_the_rest() {
    let (storage, _g) = setup("pdml-interval-cancel");
    let rows: Vec<(u64, &str)> = (1..=9).map(|i| (i, "x")).collect();
    seed(&storage, "t-a", &rows);
    let o = op("op-iv-cancel");
    let h = hash(b"h-iv2");
    let c = ctx("t-a");
    let registry = std::sync::Arc::clone(storage.partitioned_job_registry());
    let calls = Cell::new(0u32);
    let sleep = |_: Duration| {
        calls.set(calls.get() + 1);
        if calls.get() == 1 {
            assert!(registry.request_cancel(&JobKey::for_context(&c, TABLE, &o)));
        }
    };
    let mut hooks = Hooks {
        clock: &Instant::now,
        sleep: &sleep,
        after_chunk: None,
        privilege: None,
    };
    let err = run_delete(
        &storage,
        "t-a",
        &o,
        &h,
        &interval_limits(3, 60_000),
        None,
        match_x as Pred,
        &mut hooks,
    )
    .expect_err("cancelled during interval");
    assert!(matches!(err.cause, PartitionedStopCause::CancelRequested));
    assert_eq!(err.committed_total, 3);
    // 取り消し要求は次の刻みの前に検出され、残りの待機は行われない。
    assert_eq!(calls.get(), 1);
    assert_eq!(rows_of(&storage, "t-a").len(), 6);
    let key = JobKey::for_context(&c, TABLE, &o);
    let read_txn = storage.db().begin_read().expect("read");
    assert!(matches!(
        partitioned_job::lookup_in_read_txn(&read_txn, &key).expect("lookup"),
        Some(JobRecord::Cancelled { committed: 3, .. })
    ));
    drop(read_txn);
    let err = run_delete(
        &storage,
        "t-a",
        &o,
        &h,
        &limits(3, 1000, 1000),
        None,
        match_x as Pred,
        &mut real_hooks(None),
    )
    .expect_err("resend of cancelled");
    assert!(matches!(
        err.cause,
        PartitionedStopCause::ResendCancelled { committed: 3 }
    ));
}

#[test]
fn deadline_during_interval_stops_with_committed_chunks_and_resend_resumes() {
    let (storage, _g) = setup("pdml-interval-deadline");
    let rows: Vec<(u64, &str)> = (1..=9).map(|i| (i, "x")).collect();
    seed(&storage, "t-a", &rows);
    let o = op("op-iv-deadline");
    let h = hash(b"h-iv3");
    let base = Instant::now();
    let offset = Cell::new(Duration::ZERO);
    let now = || base + offset.get();
    let slept: std::cell::RefCell<Vec<u64>> = Default::default();
    let sleep = |d: Duration| {
        slept.borrow_mut().push(d.as_millis() as u64);
        offset.set(offset.get() + d);
        // 2 回目の刻みの後に、期限（1 時間先）の 5 ms 手前まで疑似時計を進める。
        if slept.borrow().len() == 2 {
            offset.set(Duration::from_secs(3600) - Duration::from_millis(5));
        }
    };
    {
        let _scope = crate::interrupt::DeadlineScope::install(
            crate::interrupt::StatementDeadline::at(base + Duration::from_secs(3600)),
        );
        let mut hooks = Hooks {
            clock: &now,
            sleep: &sleep,
            after_chunk: None,
            privilege: None,
        };
        let err = run_delete(
            &storage,
            "t-a",
            &o,
            &h,
            &interval_limits(3, 100),
            None,
            match_x as Pred,
            &mut hooks,
        )
        .expect_err("deadline during interval");
        assert!(matches!(err.cause, PartitionedStopCause::DeadlineExceeded));
        // 待機中は実行中のチャンクがなく、commit 済みの第 1 チャンクだけが残る。
        assert_eq!(err.committed_total, 3);
        assert_eq!(rows_of(&storage, "t-a").len(), 6);
    }
    // 最後の刻みは期限の残り（5 ms）へ縮められる。
    assert_eq!(*slept.borrow(), vec![10, 10, 5]);
    let outcome = run_delete(
        &storage,
        "t-a",
        &o,
        &h,
        &limits(3, 1000, 1000),
        None,
        match_x as Pred,
        &mut real_hooks(None),
    )
    .expect("resume completes");
    assert_eq!(outcome, PartitionedDmlOutcome::Completed { total_rows: 9 });
    assert!(rows_of(&storage, "t-a").is_empty());
}

#[test]
fn writer_gate_is_free_during_interval() {
    let (storage, _g) = setup("pdml-interval-gate");
    let rows: Vec<(u64, &str)> = (1..=6).map(|i| (i, "x")).collect();
    seed(&storage, "t-a", &rows);
    let acquired = Cell::new(0u32);
    let sleep = |_: Duration| {
        // 待機中に writer gate が保持されていれば、同一スレッドの再入として失敗する。
        let txn = storage
            .begin_explicit_write_txn_nowait()
            .expect("writer gate must be free during the interval");
        drop(txn);
        acquired.set(acquired.get() + 1);
    };
    let mut hooks = Hooks {
        clock: &Instant::now,
        sleep: &sleep,
        after_chunk: None,
        privilege: None,
    };
    let outcome = run_delete(
        &storage,
        "t-a",
        &op("op-iv-gate"),
        &hash(b"h-iv4"),
        &interval_limits(3, 10),
        None,
        match_x as Pred,
        &mut hooks,
    )
    .expect("completes");
    assert_eq!(outcome, PartitionedDmlOutcome::Completed { total_rows: 6 });
    assert_eq!(acquired.get(), 2);
}

#[test]
fn disabled_deadline_does_not_affect_the_job() {
    let (storage, _g) = setup("pdml-deadline-disabled");
    let rows: Vec<(u64, &str)> = (1..=9).map(|i| (i, "x")).collect();
    seed(&storage, "t-a", &rows);
    let clock = JumpClock::new(0);
    let now = || clock.now();
    // 期限を入れなければ、時計がどれだけ進んでも期限超過では止まらない。
    let mut hooks = Hooks {
        clock: &now,
        sleep: &no_sleep,
        after_chunk: None,
        privilege: None,
    };
    let outcome = run_delete(
        &storage,
        "t-a",
        &op("op-dl-off"),
        &hash(b"h-dl5"),
        &limits(3, 1000, 1_000_000_000),
        None,
        match_x as Pred,
        &mut hooks,
    )
    .expect("completes");
    assert_eq!(outcome, PartitionedDmlOutcome::Completed { total_rows: 9 });
}
// --- 1 回の実行の時間上限（Issue #2072。SQL-77 (3) のポインタ。疑似時計で決定的に検証する） ---

fn run_time_limits(
    chunk: usize,
    budget: usize,
    run_ms: u64,
    interval_ms: u64,
) -> PartitionedDmlLimits {
    PartitionedDmlLimits {
        max_run_time: Duration::from_millis(run_ms),
        chunk_interval: Duration::from_millis(interval_ms),
        ..limits(chunk, budget, 5000)
    }
}

/// 疑似時計（`base + offset`）。述語の評価回数に応じて `offset` を進める用途で使う。
struct OffsetClock {
    base: Instant,
    offset: Cell<Duration>,
}

impl OffsetClock {
    fn new() -> Self {
        Self {
            base: Instant::now(),
            offset: Cell::new(Duration::ZERO),
        }
    }
    fn now(&self) -> Instant {
        self.base + self.offset.get()
    }
    fn advance(&self, d: Duration) {
        self.offset.set(self.offset.get() + d);
    }
}

#[test]
fn disabled_run_time_limit_never_stops_even_if_the_clock_jumps() {
    let (storage, _g) = setup("pdml-run-off");
    let rows: Vec<(u64, &str)> = (1..=9).map(|i| (i, "x")).collect();
    seed(&storage, "t-a", &rows);
    let clock = OffsetClock::new();
    let now = || clock.now();
    let mut hooks = Hooks {
        clock: &now,
        sleep: &no_sleep,
        after_chunk: None,
        privilege: None,
    };
    let pred = |c: &DmlCandidate<'_>| -> Result<bool, Infallible> {
        clock.advance(Duration::from_secs(3600));
        match_x(c)
    };
    let outcome = run_delete(
        &storage,
        "t-a",
        &op("op-rt-off"),
        &hash(b"h-rt0"),
        &run_time_limits(3, 1000, 0, 0),
        None,
        pred,
        &mut hooks,
    )
    .expect("completes");
    assert_eq!(outcome, PartitionedDmlOutcome::Completed { total_rows: 9 });
}

#[test]
fn run_time_limit_stops_after_a_changed_chunk_and_resend_counts_from_zero() {
    let (storage, _g) = setup("pdml-run-changed");
    let rows: Vec<(u64, &str)> = (1..=9).map(|i| (i, "x")).collect();
    seed(&storage, "t-a", &rows);
    let o = op("op-rt-changed");
    let h = hash(b"h-rt1");
    let clock = OffsetClock::new();
    let now = || clock.now();
    let evaluated = Cell::new(0u32);
    let pred = |c: &DmlCandidate<'_>| -> Result<bool, Infallible> {
        evaluated.set(evaluated.get() + 1);
        if evaluated.get() == 3 {
            // 第 1 チャンクの走査を終える時点で、上限（1 秒）を超えるまで時計を進める。
            clock.advance(Duration::from_secs(2));
        }
        match_x(c)
    };
    let lim = run_time_limits(3, 1000, 1000, 0);
    let mut hooks = Hooks {
        clock: &now,
        sleep: &no_sleep,
        after_chunk: None,
        privilege: None,
    };
    let err = run_delete(&storage, "t-a", &o, &h, &lim, None, pred, &mut hooks)
        .expect_err("run time limit");
    assert!(matches!(
        err.cause,
        PartitionedStopCause::RunTimeLimitReached
    ));
    assert_eq!(err.committed_total, 3);
    assert_eq!(rows_of(&storage, "t-a").len(), 6);
    assert!(matches!(
        job_record(&storage, "t-a", &o),
        Some(JobRecord::Running { processed: 3, .. })
    ));
    assert!(!ledger_has(&storage, "t-a", &o));
    // 再送は経過時間を 0 から数え直す（時計は進んだままでも最初のチャンクで止まらず完了する）。
    let mut hooks = Hooks {
        clock: &now,
        sleep: &no_sleep,
        after_chunk: None,
        privilege: None,
    };
    let outcome = run_delete(&storage, "t-a", &o, &h, &lim, None, pred, &mut hooks)
        .expect("resume completes");
    assert_eq!(outcome, PartitionedDmlOutcome::Completed { total_rows: 9 });
    assert!(rows_of(&storage, "t-a").is_empty());
}

#[test]
fn run_time_limit_persists_a_resume_record_even_when_no_row_changed() {
    let (storage, _g) = setup("pdml-run-zero");
    seed(&storage, "t-a", &[(1, "y"), (2, "x"), (3, "x")]);
    let o = op("op-rt-zero");
    let h = hash(b"h-rt2");
    let clock = OffsetClock::new();
    let now = || clock.now();
    let evaluated = Cell::new(0u32);
    let pred = |c: &DmlCandidate<'_>| -> Result<bool, Infallible> {
        evaluated.set(evaluated.get() + 1);
        if evaluated.get() == 1 {
            clock.advance(Duration::from_secs(2));
        }
        match_x(c)
    };
    // 走査予算 1: 第 1 チャンクは不一致の行 1 を走査するだけで 0 件。
    let lim = run_time_limits(3, 1, 1000, 0);
    let mut hooks = Hooks {
        clock: &now,
        sleep: &no_sleep,
        after_chunk: None,
        privilege: None,
    };
    let err = run_delete(&storage, "t-a", &o, &h, &lim, None, pred, &mut hooks)
        .expect_err("run time limit");
    assert!(matches!(
        err.cause,
        PartitionedStopCause::RunTimeLimitReached
    ));
    assert_eq!(err.committed_total, 0);
    assert!(matches!(
        job_record(&storage, "t-a", &o),
        Some(JobRecord::Running { processed: 0, .. })
    ));
    assert_eq!(rows_of(&storage, "t-a").len(), 3);
    let mut hooks = Hooks {
        clock: &now,
        sleep: &no_sleep,
        after_chunk: None,
        privilege: None,
    };
    let outcome = run_delete(&storage, "t-a", &o, &h, &lim, None, pred, &mut hooks)
        .expect("resume completes");
    assert_eq!(outcome, PartitionedDmlOutcome::Completed { total_rows: 2 });
    assert_eq!(rows_of(&storage, "t-a").len(), 1);
}

#[test]
fn exhausted_chunk_completes_instead_of_stopping_by_run_time() {
    let (storage, _g) = setup("pdml-run-exhausted");
    let rows: Vec<(u64, &str)> = (1..=7).map(|i| (i, "x")).collect();
    seed(&storage, "t-a", &rows);
    let clock = OffsetClock::new();
    let now = || clock.now();
    let evaluated = Cell::new(0u32);
    let pred = |c: &DmlCandidate<'_>| -> Result<bool, Infallible> {
        evaluated.set(evaluated.get() + 1);
        if evaluated.get() == 7 {
            // 走査し尽くす最終チャンクの中で上限を超える。
            clock.advance(Duration::from_secs(2));
        }
        match_x(c)
    };
    let mut hooks = Hooks {
        clock: &now,
        sleep: &no_sleep,
        after_chunk: None,
        privilege: None,
    };
    let outcome = run_delete(
        &storage,
        "t-a",
        &op("op-rt-exh"),
        &hash(b"h-rt3"),
        &run_time_limits(3, 1000, 1000, 0),
        None,
        pred,
        &mut hooks,
    )
    .expect("completion wins");
    assert_eq!(outcome, PartitionedDmlOutcome::Completed { total_rows: 7 });
}

#[test]
fn run_time_limit_counts_the_interval_lookahead_and_does_not_wait_when_stopping() {
    let (storage, _g) = setup("pdml-run-lookahead");
    let rows: Vec<(u64, &str)> = (1..=9).map(|i| (i, "x")).collect();
    seed(&storage, "t-a", &rows);
    let clock = OffsetClock::new();
    let now = || clock.now();
    let slept: std::cell::RefCell<Vec<u64>> = Default::default();
    let sleep = |d: Duration| {
        slept.borrow_mut().push(d.as_millis() as u64);
        clock.advance(d);
    };
    let mut hooks = Hooks {
        clock: &now,
        sleep: &sleep,
        after_chunk: None,
        privilege: None,
    };
    // 間隔 100 ms・上限 150 ms: 第 1 チャンク後は 0+100 < 150 で待つ。第 2 チャンク後は
    // 100+100 >= 150 なので待たずに止める。
    let err = run_delete(
        &storage,
        "t-a",
        &op("op-rt-look"),
        &hash(b"h-rt4"),
        &run_time_limits(3, 1000, 150, 100),
        None,
        match_x as Pred,
        &mut hooks,
    )
    .expect_err("run time limit");
    assert!(matches!(
        err.cause,
        PartitionedStopCause::RunTimeLimitReached
    ));
    assert_eq!(err.committed_total, 6);
    assert_eq!(
        *slept.borrow(),
        vec![10; 10],
        "only the first boundary waits"
    );
}

#[test]
fn deadline_and_cancel_win_over_run_time_limit_at_the_same_boundary() {
    // 文の期限が先に来る: チャンクは破棄され、記録は残らない。
    let (storage, _g) = setup("pdml-run-deadline");
    let rows: Vec<(u64, &str)> = (1..=9).map(|i| (i, "x")).collect();
    seed(&storage, "t-a", &rows);
    let o = op("op-rt-dl");
    let clock = OffsetClock::new();
    let now = || clock.now();
    let evaluated = Cell::new(0u32);
    let pred = |c: &DmlCandidate<'_>| -> Result<bool, Infallible> {
        evaluated.set(evaluated.get() + 1);
        if evaluated.get() == 3 {
            clock.advance(Duration::from_secs(2));
        }
        match_x(c)
    };
    {
        let _scope = crate::interrupt::DeadlineScope::install(
            crate::interrupt::StatementDeadline::at(clock.base + Duration::from_millis(500)),
        );
        let mut hooks = Hooks {
            clock: &now,
            sleep: &no_sleep,
            after_chunk: None,
            privilege: None,
        };
        let err = run_delete(
            &storage,
            "t-a",
            &o,
            &hash(b"h-rt5"),
            &run_time_limits(3, 1000, 1000, 0),
            None,
            pred,
            &mut hooks,
        )
        .expect_err("deadline");
        assert!(matches!(err.cause, PartitionedStopCause::DeadlineExceeded));
        assert_eq!(err.committed_total, 0);
    }
    assert!(job_record(&storage, "t-a", &o).is_none());
    assert_eq!(rows_of(&storage, "t-a").len(), 9);

    // 取り消し要求が先に届いている: 取り消しとして止まる。
    let o2 = op("op-rt-cancel");
    let c = ctx("t-a");
    let registry = std::sync::Arc::clone(storage.partitioned_job_registry());
    let evaluated = Cell::new(0u32);
    let pred = |c2: &DmlCandidate<'_>| -> Result<bool, Infallible> {
        evaluated.set(evaluated.get() + 1);
        if evaluated.get() == 3 {
            clock.advance(Duration::from_secs(2));
            assert!(registry.request_cancel(&JobKey::for_context(&c, TABLE, &o2)));
        }
        match_x(c2)
    };
    let mut hooks = Hooks {
        clock: &now,
        sleep: &no_sleep,
        after_chunk: None,
        privilege: None,
    };
    let err = run_delete(
        &storage,
        "t-a",
        &o2,
        &hash(b"h-rt6"),
        &run_time_limits(3, 1000, 1000, 0),
        None,
        pred,
        &mut hooks,
    )
    .expect_err("cancel");
    assert!(matches!(err.cause, PartitionedStopCause::CancelRequested));
    assert_eq!(err.committed_total, 0);
}
