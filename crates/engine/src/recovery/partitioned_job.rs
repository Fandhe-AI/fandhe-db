//! 分割実行 DML のジョブ状態の永続化と、プロセス内の実行中ジョブ登録簿
//! （ADR `docs/design/partitioned-dml.md`、`docs/spec/04-behavior/recovery.md` RECOVER-11・12）。
//!
//! 実行ループ・SQL 構文・照会／取り消し文・同時実行数の上限は範囲外。ここは土台の API と
//! 不変条件だけを提供する。永続化する状態は [`JobRecord`] の 3 状態（`Running`・
//! `Cancelled`・`Completed`）だけで、見かけの状態は [`derive_status`] が「`Running` 記録かつ
//! [`JobRegistry`] に登録あり＝実行中、なし＝中断」と導出する（再起動後は自動再開しない）。
//!
//! # 不変条件
//!
//! 1. キーのテナントはサーバー側導出（[`crate::policy::PolicyContext::tenant_id`]）に限る
//!    （[`JobKey::for_context`]。security.md P0・RLS-9）。他テナントのジョブは「記録なし」と区別できない。
//! 2. 台帳エントリがある ⇔ `Completed` 記録がある（完了は同一 txn で両方を書く）。
//! 3. [`PARTITIONED_JOB_ACTIVE_TABLE`] の索引がある ⇔ `Running` 記録がある（同一 txn で更新。
//!    不整合は [`PartitionedJobError::Corrupted`] で fail-closed）。実行中＋中断の件数を
//!    O(上限) で数えるための索引（ADR §15.3）。
//! 4. 行変更・カーソル・件数・台帳・完了記録への縮小は呼び出し元の同一 write txn で行い、commit は 1 回。
//! 5. 永続値のデコードは fail-closed（未知のバージョン・状態・長さは拒否）。
//! 6. カーソルは行ストアの物理 rowid で、永続形式は生値 8 バイト LE。応答・エラー・EXPLAIN・SHOW には出さない。

use crate::storage::change_log::CaptureWriteTxn as _;
use std::collections::HashMap;
use std::ops::Bound;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use redb::{ReadableTable, TableDefinition, TableHandle};

use crate::policy::PolicyContext;
use crate::recovery::content_hash::ContentHash;
use crate::recovery::ledger::LedgerRecordError;
use crate::recovery::required_op_id::OperationId;
use crate::sql::row_policy::PolicyAriths;
use crate::storage::rowid::{row_key, RowId};
use crate::storage::StorageError;

/// ジョブ表（Issue #1127・A1）。キーは `(tenant_id, table_name, operation_id)`、
/// 値は [`JobRecord`] の符号化（[`encode_record`]）。
///
/// - `tenant_id` は必ずサーバー側導出（[`JobKey::for_context`]）。
/// - 完了・取り消し済みの記録は削除しない（再送の同一視に使う。ADR §15.3）。
pub(crate) const PARTITIONED_JOB_TABLE: TableDefinition<(&str, &str, &str), &[u8]> =
    TableDefinition::new("partitioned_dml_job");

/// カーソルを持つ記録（`Running`）の索引（Issue #1127・A8）。キーは
/// [`PARTITIONED_JOB_TABLE`] と同じ。値は 1 バイトのバージョンのみ（件数カウンタを
/// 持たないため加減算のずれが起きない）。
pub(crate) const PARTITIONED_JOB_ACTIVE_TABLE: TableDefinition<(&str, &str, &str), &[u8]> =
    TableDefinition::new("partitioned_dml_job_active");

/// 索引値のバージョンバイト。
const ACTIVE_INDEX_VALUE: [u8; 1] = [1];

/// 値フォーマットのバージョン（v1）。未知バージョンは fail-closed に拒否する。
const JOB_FORMAT_VERSION_V1: u8 = 1;
/// 値フォーマット v2（Issue #1587・設計 D6）。`Running` 記録だけが、ジョブ開始時に確定した
/// 固定時刻（UTC マイクロ秒。`i64` LE）を末尾に持つ。時刻値関数を含む分割実行だけが書き、
/// 含まない文は従来どおり v1（バイト列不変）。`Cancelled`／`Completed` は再開しないため
/// 時刻を持たず常に v1。
const JOB_FORMAT_VERSION_V2: u8 = 2;
const STATE_RUNNING: u8 = 1;
const STATE_CANCELLED: u8 = 2;
/// `Running` のうちトリガの別表書き込みが commit 済みのもの（本体の並びは `STATE_RUNNING` と同一）。
const STATE_RUNNING_TRIGGER_EFFECTS: u8 = 4;
const STATE_COMPLETED: u8 = 3;

/// [`delete_table_in_txn`] が 1 回の走査・削除で保持するキー数の上限
/// （`ledger::DELETE_BATCH_SIZE` と同じ理由）。
const DELETE_BATCH_SIZE: usize = 1024;

/// 本モジュールのエラー。`pub(crate)` で閉じており、公開 enum を変更しない
/// （エラーコードへの写像は #1129 の担当。本 Issue で外へ出るコードは通常 DML 側の
/// `22023` のみ）。メッセージはテナント・テーブル・`operation_id`・件数を含まない。
#[derive(Debug)]
pub(crate) enum PartitionedJobError {
    /// 永続値の破損・不変条件違反・内部の件数あふれ（`XX000` 相当。fail-closed）。
    Corrupted(StorageError),
    /// カーソルを持つ記録の数が上限に達しており、新規作成できない（`54000` 相当。
    /// 呼び出し元は commit せず txn を drop する）。
    InterruptedRecordLimitReached,
    /// 同じ `(tenant, table, operation_id)` のジョブがこのプロセスで実行中
    /// （`55P03` 相当）。登録簿が poisoned の場合も拒否側に倒す。
    AlreadyRunning,
    /// 同時実行数の上限（テナント単位または全体）に達している（`55P03` 相当）。
    /// どちらの上限でも同じ variant に統一する（超過した上限の種別を外へ出さない）。
    ConcurrencyLimitReached,
    /// 記録のハッシュ不一致、または期待しない状態（`Running` 以外等）に対する更新要求。
    /// TOCTOU 対策として書き込み直前の再読込で検出し、拒否する。
    StateConflict,
    /// 完了時の台帳記録が既存エントリに衝突した（呼び出し元は commit しない）。
    LedgerConflict(LedgerRecordError),
}

impl<E> From<E> for PartitionedJobError
where
    E: Into<redb::Error>,
{
    fn from(e: E) -> Self {
        PartitionedJobError::Corrupted(StorageError::from(e))
    }
}

impl PartitionedJobError {
    /// 固定文言の破損エラーを作る。
    fn corrupt(msg: &'static str) -> Self {
        PartitionedJobError::Corrupted(StorageError::Codec(msg.to_string()))
    }

    /// 台帳側（[`crate::recovery::ledger`]）が `StorageError` で扱うための変換。
    pub(crate) fn into_storage_error(self) -> StorageError {
        match self {
            PartitionedJobError::Corrupted(e) => e,
            _ => StorageError::Codec("partitioned job state conflict".to_string()),
        }
    }
}

/// ジョブ表・登録簿のキー。テナントはサーバー側導出値に限る。
#[derive(Debug, Clone, Copy)]
pub(crate) struct JobKey<'a> {
    tenant: &'a str,
    table: &'a str,
    op_id: &'a OperationId,
}

impl<'a> JobKey<'a> {
    /// 認証済みコンテキストからテナントを取ってキーを作る。クライアントが申告した
    /// テナントを渡す経路は存在しない（security.md P0・RLS-9）。`table` は
    /// `validate_identifier` 通過済みの論理名であること。
    pub(crate) fn for_context(
        ctx: &'a PolicyContext,
        table: &'a str,
        op_id: &'a OperationId,
    ) -> Self {
        Self {
            tenant: ctx.tenant_id(),
            table,
            op_id,
        }
    }

    /// 台帳の記録経路（[`crate::recovery::ledger`]）専用。台帳側は呼び出し元
    /// （`crate::tenant::*_unchecked`）が既にサーバー側導出した `tenant_id` を
    /// 受け取っているため、同じ値でキーを作る。
    pub(super) fn from_ledger_scope(
        tenant: &'a str,
        table: &'a str,
        op_id: &'a OperationId,
    ) -> Self {
        Self {
            tenant,
            table,
            op_id,
        }
    }

    fn tuple(&self) -> (&'a str, &'a str, &'a str) {
        (self.tenant, self.table, self.op_id.as_str())
    }

    fn owned(&self) -> (String, String, String) {
        (
            self.tenant.to_string(),
            self.table.to_string(),
            self.op_id.as_str().to_string(),
        )
    }
}

/// ジョブ表の永続記録（3 状態。値は固定長・リトルエンディアン）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JobRecord {
    /// カーソルを持つ記録（実行中または中断。区別は [`derive_status`]）。
    Running {
        hash: [u8; 32],
        /// 最後に走査した物理 rowid（下端排他で次チャンクを走査する。[`RowId::MAX`] は取らない。
        /// 永続形式は rowid の生値 8 バイト LE で従来から不変。応答・エラー・EXPLAIN・SHOW には
        /// 出さない。TABLE-23・SQL-32 のポインタ）。
        cursor: RowId,
        /// commit 済みの処理済み（変更）件数。
        processed: u64,
        /// 時刻値関数を含む文のジョブ開始時に確定した固定時刻（UTC マイクロ秒。設計 D6）。
        /// 再開時はこの値で束縛し直し、全チャンクで同じ時刻にする。含まない文は `None`
        /// （v1 のバイト列のまま）。
        fixed_time: Option<i64>,
        /// コミット済みチャンクのどれかで、トリガが別表へ書いた（Issue #3283）。件数が 0 でも
        /// 副作用が commit 済みであることを再開時に復元するための印（実行時間の上限による 0 件の
        /// 停止点と区別する）。永続形式は専用の状態バイトで、立っていない記録は従来と同一バイト。
        trigger_effects: bool,
    },
    /// 取り消し済み（カーソルを持たない固定長。削除しない）。
    Cancelled { hash: [u8; 32], committed: u64 },
    /// 完了（累計件数）。台帳エントリと同じ txn で作る。
    Completed { hash: [u8; 32], total: u64 },
}

impl JobRecord {
    fn hash(&self) -> &[u8; 32] {
        match self {
            JobRecord::Running { hash, .. }
            | JobRecord::Cancelled { hash, .. }
            | JobRecord::Completed { hash, .. } => hash,
        }
    }
}

/// 値の符号化（`[ver][state][hash 32][u64 …]`）。
fn encode_record(record: &JobRecord) -> Vec<u8> {
    let mut buf = Vec::with_capacity(2 + 32 + 24);
    buf.push(match record {
        JobRecord::Running {
            fixed_time: Some(_),
            ..
        } => JOB_FORMAT_VERSION_V2,
        _ => JOB_FORMAT_VERSION_V1,
    });
    match record {
        JobRecord::Running {
            hash,
            cursor,
            processed,
            fixed_time,
            trigger_effects,
        } => {
            buf.push(if *trigger_effects {
                STATE_RUNNING_TRIGGER_EFFECTS
            } else {
                STATE_RUNNING
            });
            buf.extend_from_slice(hash);
            buf.extend_from_slice(&cursor.to_job_cursor_raw().to_le_bytes());
            buf.extend_from_slice(&processed.to_le_bytes());
            if let Some(t) = fixed_time {
                buf.extend_from_slice(&t.to_le_bytes());
            }
        }
        JobRecord::Cancelled { hash, committed } => {
            buf.push(STATE_CANCELLED);
            buf.extend_from_slice(hash);
            buf.extend_from_slice(&committed.to_le_bytes());
        }
        JobRecord::Completed { hash, total } => {
            buf.push(STATE_COMPLETED);
            buf.extend_from_slice(hash);
            buf.extend_from_slice(&total.to_le_bytes());
        }
    }
    buf
}

/// 値のデコード。空値・未知のバージョン／状態・長さ不一致・`Running` の
/// `cursor == RowId::MAX`（その範囲は走査し尽くしており `Running` のまま残らない）を
/// すべて拒否する（fail-closed。添字アクセス・`unwrap` は使わない）。
fn decode_record(value: &[u8]) -> Result<JobRecord, PartitionedJobError> {
    let bad = || PartitionedJobError::corrupt("partitioned job record is malformed");
    let (version, rest) = value.split_first().ok_or_else(bad)?;
    if *version != JOB_FORMAT_VERSION_V1 && *version != JOB_FORMAT_VERSION_V2 {
        return Err(bad());
    }
    let (state, body) = rest.split_first().ok_or_else(bad)?;
    // v2 は `Running` 専用（固定時刻付き）。他の状態の v2 は書かないため拒否する。
    let is_running = *state == STATE_RUNNING || *state == STATE_RUNNING_TRIGGER_EFFECTS;
    if *version == JOB_FORMAT_VERSION_V2 && !is_running {
        return Err(bad());
    }
    let (hash, tail) = body.split_first_chunk::<32>().ok_or_else(bad)?;
    let hash = *hash;
    match *state {
        STATE_RUNNING | STATE_RUNNING_TRIGGER_EFFECTS => {
            let (cursor, tail) = tail.split_first_chunk::<8>().ok_or_else(bad)?;
            let (processed, tail) = tail.split_first_chunk::<8>().ok_or_else(bad)?;
            // v1 は `processed` で終わり、v2 は固定時刻 8 バイトで終わる（長さは厳密）。
            let fixed_time = if *version == JOB_FORMAT_VERSION_V2 {
                let t: [u8; 8] = tail.try_into().map_err(|_| bad())?;
                Some(i64::from_le_bytes(t))
            } else if tail.is_empty() {
                None
            } else {
                return Err(bad());
            };
            let cursor = RowId::from_job_cursor_raw(u64::from_le_bytes(*cursor));
            if cursor == RowId::MAX {
                return Err(bad());
            }
            Ok(JobRecord::Running {
                hash,
                cursor,
                processed: u64::from_le_bytes(*processed),
                fixed_time,
                trigger_effects: *state == STATE_RUNNING_TRIGGER_EFFECTS,
            })
        }
        STATE_CANCELLED => {
            let committed: [u8; 8] = tail.try_into().map_err(|_| bad())?;
            Ok(JobRecord::Cancelled {
                hash,
                committed: u64::from_le_bytes(committed),
            })
        }
        STATE_COMPLETED => {
            let total: [u8; 8] = tail.try_into().map_err(|_| bad())?;
            Ok(JobRecord::Completed {
                hash,
                total: u64::from_le_bytes(total),
            })
        }
        _ => Err(bad()),
    }
}

/// [`chunk_range`] の戻り値（行ストアの物理キー `(tenant, rowid の生値)` の範囲。
/// キーの組み立ては [`row_key`] を通す）。
pub(crate) type ChunkRange<'a> = (Bound<(&'a str, u64)>, Bound<(&'a str, u64)>);

/// 次チャンクの走査範囲（行ストアの物理キー `(tenant, rowid)` 用。A3）。
///
/// 下端は `cursor` を**排他**にし、`cursor + 1` の加算はしない（最大 rowid の行を
/// 取りこぼさず、加算あふれも起こさない）。`cursor == None` は先頭から。
/// `Some(RowId::MAX)` は走査済みで `None`（範囲なし）を返す。上端は常に
/// `(tenant, RowId::MAX)` の閉区間でテナント境界の内側に収まる。
pub(crate) fn chunk_range(tenant: &str, cursor: Option<RowId>) -> Option<ChunkRange<'_>> {
    let lower = match cursor {
        None => Bound::Included(row_key(tenant, RowId::MIN)),
        Some(RowId::MAX) => return None,
        Some(c) => Bound::Excluded(row_key(tenant, c)),
    };
    Some((lower, Bound::Included(row_key(tenant, RowId::MAX))))
}

/// 照会用の見かけの状態（[`derive_status`] が導出する。永続化しない）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JobStatus {
    Running { processed: u64 },
    Interrupted { processed: u64, cursor: RowId },
    Cancelled { committed: u64 },
    Completed { total: u64 },
}

/// 永続記録と登録簿から見かけの状態を導出する。記録がなく登録簿にある場合
/// （最初の変更チャンクより前）は「実行中・0 件」。記録も登録もなければ `None`。
pub(crate) fn derive_status(record: Option<&JobRecord>, registered: bool) -> Option<JobStatus> {
    match (record, registered) {
        (None, true) => Some(JobStatus::Running { processed: 0 }),
        (None, false) => None,
        (
            Some(JobRecord::Running {
                cursor, processed, ..
            }),
            registered,
        ) => Some(if registered {
            JobStatus::Running {
                processed: *processed,
            }
        } else {
            JobStatus::Interrupted {
                processed: *processed,
                cursor: *cursor,
            }
        }),
        (Some(JobRecord::Cancelled { committed, .. }), _) => Some(JobStatus::Cancelled {
            committed: *committed,
        }),
        (Some(JobRecord::Completed { total, .. }), _) => {
            Some(JobStatus::Completed { total: *total })
        }
    }
}

/// 再送（同じ `operation_id` での分割実行要求）の判定結果。エラーコードへの写像は
/// #1129 の担当。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResendDecision {
    /// 記録なし。新規ジョブ。
    Fresh,
    /// `Running`（中断）でハッシュ一致。カーソルから再開する。`fixed_time` は記録済みの
    /// 固定時刻（時刻値関数を含まない文は `None`。設計 D6）。
    Resume {
        cursor: RowId,
        processed: u64,
        fixed_time: Option<i64>,
        /// 記録上、トリガの別表書き込みが commit 済みか（件数 0 でも副作用の有無を復元する）。
        trigger_effects: bool,
        /// 中断までのチャンクに適用されたポリシーの計算の版の組（Issue #4647）。
        policy_ariths: PolicyAriths,
    },
    /// 取り消し済み（ハッシュ一致）。`committed` は取り消し時点の commit 済み件数。
    Cancelled { committed: u64 },
    /// 完了済み（ハッシュ一致）。重複。
    Duplicate,
    /// ハッシュ不一致（内容の異なる誤用）。
    ContentMismatch,
    /// このプロセスで実行中。
    AlreadyRunning,
}

/// 再送の判定（純粋関数）。登録簿に載っていれば最優先で `AlreadyRunning`。
///
/// `needs_fixed_time` は文が時刻値関数を含むか（設計 D6）。固定時刻を持たない記録（v1）への
/// 時刻つき再開は、時刻を再現できないため `ContentMismatch`（`22023`。fail-closed）。`current` は現在の定義から求めた
/// ポリシーの計算の版の組（[`ContentHash::recorded_policy_ariths`]）。
pub(crate) fn classify_resend(
    record: Option<&JobRecord>,
    hash: &ContentHash,
    registry_hit: bool,
    needs_fixed_time: bool,
    current: PolicyAriths,
) -> ResendDecision {
    if registry_hit {
        return ResendDecision::AlreadyRunning;
    }
    let Some(record) = record else {
        return ResendDecision::Fresh;
    };
    let Some(policy_ariths) = hash.recorded_policy_ariths(record.hash(), current) else {
        return ResendDecision::ContentMismatch;
    };
    match record {
        JobRecord::Running {
            fixed_time: None, ..
        } if needs_fixed_time => ResendDecision::ContentMismatch,
        JobRecord::Running {
            cursor,
            processed,
            fixed_time,
            trigger_effects,
            ..
        } => ResendDecision::Resume {
            cursor: *cursor,
            processed: *processed,
            fixed_time: *fixed_time,
            trigger_effects: *trigger_effects,
            policy_ariths,
        },
        JobRecord::Cancelled { committed, .. } => ResendDecision::Cancelled {
            committed: *committed,
        },
        JobRecord::Completed { .. } => ResendDecision::Duplicate,
    }
}

/// write txn 内でジョブ記録を引く。テーブルが無ければ（write txn の `open_table`
/// の仕様で）作成される点に注意（台帳あり構成の経路でのみ呼ぶ）。
pub(crate) fn lookup_in_write_txn(
    txn: &redb::WriteTransaction,
    key: &JobKey<'_>,
) -> Result<Option<JobRecord>, PartitionedJobError> {
    let table = txn.open_table_logged(PARTITIONED_JOB_TABLE)?;
    let got = table.get(key.tuple())?;
    got.map(|g| decode_record(g.value())).transpose()
}

/// read txn 内でジョブ記録を引く。テーブルが無ければ `None`（照会用）。
pub(crate) fn lookup_in_read_txn(
    txn: &redb::ReadTransaction,
    key: &JobKey<'_>,
) -> Result<Option<JobRecord>, PartitionedJobError> {
    let table = match txn.open_table(PARTITIONED_JOB_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let got = table.get(key.tuple())?;
    got.map(|g| decode_record(g.value())).transpose()
}

/// `Running` 記録の件数を `(tenant, table)` 単位で数える（索引の範囲走査。
/// `stop_at` 件で打ち切るため計算量は O(上限)）。他テナント・他テーブルは混ざらない。
///
/// 数える各索引エントリについて、索引値のバージョンと、対応する主表記録が `Running`
/// であることを検証する。欠落・不一致は [`PartitionedJobError::Corrupted`]
/// （fail-closed。索引だけを数えて上限を過小・過大評価しない）。
pub(crate) fn count_interrupted_in_txn(
    txn: &redb::WriteTransaction,
    tenant: &str,
    table: &str,
    stop_at: u64,
) -> Result<u64, PartitionedJobError> {
    let active = txn.open_table_logged(PARTITIONED_JOB_ACTIVE_TABLE)?;
    let jobs = txn.open_table_logged(PARTITIONED_JOB_TABLE)?;
    let lower = Bound::Included((tenant, table, ""));
    let iter = active.range::<(&str, &str, &str)>((lower, Bound::Unbounded))?;
    let mut count: u64 = 0;
    for entry in iter {
        let (k, v) = entry?;
        let (t, tb, op) = k.value();
        if t != tenant || tb != table {
            break;
        }
        if v.value() != ACTIVE_INDEX_VALUE.as_slice() {
            return Err(PartitionedJobError::corrupt(
                "partitioned job active index has an unknown value",
            ));
        }
        let record = match jobs.get((t, tb, op))? {
            Some(g) => decode_record(g.value())?,
            None => {
                return Err(PartitionedJobError::corrupt(
                    "partitioned job active index entry has no record",
                ))
            }
        };
        if !matches!(record, JobRecord::Running { .. }) {
            return Err(PartitionedJobError::corrupt(
                "partitioned job active index entry points to a non-running record",
            ));
        }
        count = count
            .checked_add(1)
            .ok_or_else(|| PartitionedJobError::corrupt("partitioned job count overflow"))?;
        if count >= stop_at {
            break;
        }
    }
    Ok(count)
}

/// 既存 `Running` 記録に対応する索引エントリが正しい値で存在することを検証する
/// （欠落・不明な値は `Corrupted`。fail-closed）。
fn verify_active_index_present(
    txn: &redb::WriteTransaction,
    key: &JobKey<'_>,
) -> Result<(), PartitionedJobError> {
    let active = txn.open_table_logged(PARTITIONED_JOB_ACTIVE_TABLE)?;
    let got = active.get(key.tuple())?;
    match got {
        Some(g) if g.value() == ACTIVE_INDEX_VALUE.as_slice() => Ok(()),
        Some(_) => Err(PartitionedJobError::corrupt(
            "partitioned job active index has an unknown value",
        )),
        None => Err(PartitionedJobError::corrupt(
            "partitioned job active index entry is missing",
        )),
    }
}

/// [`record_chunk_progress_in_txn`] の結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChunkCommitOutcome {
    /// 記録がなく変更も 0 件のため何も書かなかった（カーソルはメモリ上だけで進める）。
    NoRecord,
    /// 最初の変更チャンクとして `Running` 記録を作った。
    Created,
    /// 既存の `Running` 記録のカーソルと件数を更新した。
    Updated,
}

/// チャンクの行変更と**同じ write txn** の中で、カーソルと処理済み件数を記録する
/// （A2・A8）。commit は呼び出し元（#1128）が 1 回だけ行う。`last_scanned` はこの
/// チャンクで最後に走査した物理 rowid（[`RowId::MAX`] は走査し尽くした最後のチャンクなので
/// [`complete_in_txn`] を使う）。
///
/// - 記録なしで `rows_changed == 0`: 何も書かない（ジョブ記録は最初に行を変更した
///   チャンクの commit と同時に作る）。
/// - 記録なしで `rows_changed > 0`: 同じ `operation_id` の台帳エントリが既にあれば
///   [`PartitionedJobError::LedgerConflict`]（commit 前に拒否）。なければ索引を数え、`interrupted_limit` 件に達していれば
///   [`PartitionedJobError::InterruptedRecordLimitReached`]（上限は作成と同じ txn 内で
///   再判定する）。達していなければ `Running` を作り索引を追加する。
/// - `Running` あり: カーソルと件数を更新する。書き込み直前の再読込でハッシュ不一致、
///   `Running` 以外、カーソルが前進しない場合は [`PartitionedJobError::StateConflict`]
///   （fail-closed。TOCTOU 対策）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn record_chunk_progress_in_txn(
    txn: &redb::WriteTransaction,
    key: &JobKey<'_>,
    hash: &ContentHash,
    rows_changed: u64,
    last_scanned: RowId,
    interrupted_limit: u64,
    fixed_time: Option<i64>,
    trigger_wrote: bool,
) -> Result<ChunkCommitOutcome, PartitionedJobError> {
    record_chunk_progress_impl(
        txn,
        key,
        hash,
        rows_changed,
        last_scanned,
        interrupted_limit,
        fixed_time,
        trigger_wrote,
        false,
    )
}

/// [`record_chunk_progress_in_txn`] の停止点用版（SQL-77 (3)、Issue #2072）。実行時間の上限で
/// 止める境界では、記録なしで `rows_changed == 0` でも再開用の `Running`（件数 0・カーソル）を
/// 作る（「記録は最初の変更チャンクで作る」規則の唯一の例外）。台帳衝突の検査と中断記録数の
/// 再判定は通常の作成経路と同じに行い、[`ChunkCommitOutcome::NoRecord`] は返さない。
#[allow(clippy::too_many_arguments)]
pub(crate) fn record_stop_point_in_txn(
    txn: &redb::WriteTransaction,
    key: &JobKey<'_>,
    hash: &ContentHash,
    rows_changed: u64,
    last_scanned: RowId,
    interrupted_limit: u64,
    fixed_time: Option<i64>,
    trigger_wrote: bool,
) -> Result<ChunkCommitOutcome, PartitionedJobError> {
    record_chunk_progress_impl(
        txn,
        key,
        hash,
        rows_changed,
        last_scanned,
        interrupted_limit,
        fixed_time,
        trigger_wrote,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn record_chunk_progress_impl(
    txn: &redb::WriteTransaction,
    key: &JobKey<'_>,
    hash: &ContentHash,
    rows_changed: u64,
    last_scanned: RowId,
    interrupted_limit: u64,
    fixed_time: Option<i64>,
    trigger_wrote: bool,
    persist_without_changes: bool,
) -> Result<ChunkCommitOutcome, PartitionedJobError> {
    if last_scanned == RowId::MAX {
        // この範囲は走査し尽くしており、`Running` には縮約できない。
        return Err(PartitionedJobError::StateConflict);
    }
    let prior = lookup_in_write_txn(txn, key)?;
    match prior {
        None => {
            if rows_changed == 0 && !persist_without_changes {
                return Ok(ChunkCommitOutcome::NoRecord);
            }
            // 通常 DML が同じ operation_id を既に確定済みなら、行変更を commit する前に
            // 拒否する（完了時の台帳衝突で初めて気づくと二重適用になる。fail-closed）。
            if ledger_entry_exists_in_txn(txn, key)? {
                return Err(PartitionedJobError::LedgerConflict(
                    LedgerRecordError::ContentMismatch,
                ));
            }
            let existing = count_interrupted_in_txn(txn, key.tenant, key.table, interrupted_limit)?;
            if existing >= interrupted_limit {
                return Err(PartitionedJobError::InterruptedRecordLimitReached);
            }
            let record = JobRecord::Running {
                hash: *hash.as_bytes(),
                cursor: last_scanned,
                processed: rows_changed,
                fixed_time,
                trigger_effects: trigger_wrote,
            };
            write_record(txn, key, &record)?;
            let mut active = txn.open_table_logged(PARTITIONED_JOB_ACTIVE_TABLE)?;
            if active
                .insert(key.tuple(), ACTIVE_INDEX_VALUE.as_slice())?
                .is_some()
            {
                return Err(PartitionedJobError::corrupt(
                    "partitioned job active index has a stray entry",
                ));
            }
            Ok(ChunkCommitOutcome::Created)
        }
        Some(JobRecord::Running {
            hash: stored,
            cursor,
            processed,
            fixed_time: stored_time,
            trigger_effects,
        }) => {
            // 固定時刻は作成時に永続化した値から変えない（再開時に別の時刻で書かせない。設計 D6）。
            if !hash.matches(&stored) || last_scanned <= cursor || stored_time != fixed_time {
                return Err(PartitionedJobError::StateConflict);
            }
            verify_active_index_present(txn, key)?;
            let processed = processed
                .checked_add(rows_changed)
                .ok_or_else(|| PartitionedJobError::corrupt("partitioned job count overflow"))?;
            let record = JobRecord::Running {
                hash: stored,
                cursor: last_scanned,
                processed,
                fixed_time: stored_time,
                trigger_effects: trigger_effects || trigger_wrote,
            };
            write_record(txn, key, &record)?;
            Ok(ChunkCommitOutcome::Updated)
        }
        Some(_) => Err(PartitionedJobError::StateConflict),
    }
}

/// `Running` の記録のハッシュを `from` から `to` へ差し替える（同じ文の、ポリシーの計算の版の組だけが違うハッシュ。
/// Issue #4647）。分割実行が、組の変わったチャンクと、文のハッシュで台帳へ書く完了の直前に使う。記録が無い・`from` と
/// 一致しないときは拒否する。
pub(crate) fn rehash_running_in_txn(
    txn: &redb::WriteTransaction,
    key: &JobKey<'_>,
    from: &ContentHash,
    to: &ContentHash,
) -> Result<(), PartitionedJobError> {
    if from == to {
        return Ok(());
    }
    match lookup_in_write_txn(txn, key)? {
        Some(JobRecord::Running {
            hash,
            cursor,
            processed,
            fixed_time,
            trigger_effects,
        }) if from.matches(&hash) => write_record(
            txn,
            key,
            &JobRecord::Running {
                hash: *to.as_bytes(),
                cursor,
                processed,
                fixed_time,
                trigger_effects,
            },
        ),
        _ => Err(PartitionedJobError::StateConflict),
    }
}

/// 最後のチャンク（範囲を走査し尽くした）の txn で、台帳エントリを記録し、ジョブ記録を
/// `Completed`（ハッシュ・累計件数）へ縮める（A4）。一致 0 件で走査し尽くした場合も、
/// 記録がない状態から台帳エントリと `Completed`（0 件）を直接作る。戻り値は累計件数。
///
/// 台帳に既存エントリがあれば [`PartitionedJobError::LedgerConflict`]（呼び出し元は
/// commit しない）。`Running` の索引は同じ txn で削除する。
pub(crate) fn complete_in_txn(
    txn: &redb::WriteTransaction,
    key: &JobKey<'_>,
    hash: &ContentHash,
    rows_changed_in_final_chunk: u64,
) -> Result<u64, PartitionedJobError> {
    complete_with_fixed_time_in_txn(txn, key, hash, rows_changed_in_final_chunk, None)
}

/// [`complete_in_txn`] の固定時刻つき版。文が時刻値関数を含む場合に呼び出し元が渡す
/// 固定時刻（ジョブ開始時に確定した値）を、台帳 v3 の評価時刻として記録する（Issue #2188）。
/// 一括で完了する（`Running` 記録を作らない）場合でも評価時刻を残すために、`Running`
/// 記録の固定時刻より引数を優先する（両者が存在すれば同値であることは呼び出し元が検証済み）。
pub(crate) fn complete_with_fixed_time_in_txn(
    txn: &redb::WriteTransaction,
    key: &JobKey<'_>,
    hash: &ContentHash,
    rows_changed_in_final_chunk: u64,
    explicit_fixed_time: Option<i64>,
) -> Result<u64, PartitionedJobError> {
    let prior = lookup_in_write_txn(txn, key)?;
    let (prior_processed, was_running, fixed_time) = match prior {
        None => (0, false, None),
        Some(JobRecord::Running {
            hash: stored,
            processed,
            fixed_time,
            ..
        }) if hash.matches(&stored) => (processed, true, fixed_time),
        Some(_) => return Err(PartitionedJobError::StateConflict),
    };
    let total = prior_processed
        .checked_add(rows_changed_in_final_chunk)
        .ok_or_else(|| PartitionedJobError::corrupt("partitioned job count overflow"))?;
    crate::recovery::ledger::record_partitioned_completion_in_txn(
        txn,
        key.tenant,
        key.table,
        key.op_id,
        hash,
        explicit_fixed_time.or(fixed_time),
    )
    .map_err(|e| match e {
        LedgerRecordError::Corrupted(se) => PartitionedJobError::Corrupted(se),
        other => PartitionedJobError::LedgerConflict(other),
    })?;
    write_record(
        txn,
        key,
        &JobRecord::Completed {
            hash: *hash.as_bytes(),
            total,
        },
    )?;
    if was_running {
        remove_active_index(txn, key)?;
    }
    Ok(total)
}

/// `Running` を `Cancelled { committed }`（固定長）へ縮め、索引を削除する。記録なし・
/// `Completed`・`Cancelled` のときは何も変更せず `None`。#1129 の取り消し文が使う
/// （本 Issue では API のみ）。取り消し済み記録は削除しない。
pub(crate) fn cancel_in_txn(
    txn: &redb::WriteTransaction,
    key: &JobKey<'_>,
) -> Result<Option<u64>, PartitionedJobError> {
    match lookup_in_write_txn(txn, key)? {
        Some(JobRecord::Running {
            hash, processed, ..
        }) => {
            write_record(
                txn,
                key,
                &JobRecord::Cancelled {
                    hash,
                    committed: processed,
                },
            )?;
            remove_active_index(txn, key)?;
            Ok(Some(processed))
        }
        _ => Ok(None),
    }
}

fn write_record(
    txn: &redb::WriteTransaction,
    key: &JobKey<'_>,
    record: &JobRecord,
) -> Result<(), PartitionedJobError> {
    let mut table = txn.open_table_logged(PARTITIONED_JOB_TABLE)?;
    table.insert(key.tuple(), encode_record(record).as_slice())?;
    Ok(())
}

fn remove_active_index(
    txn: &redb::WriteTransaction,
    key: &JobKey<'_>,
) -> Result<(), PartitionedJobError> {
    let mut active = txn.open_table_logged(PARTITIONED_JOB_ACTIVE_TABLE)?;
    let removed_ok = match active.remove(key.tuple())? {
        None => {
            return Err(PartitionedJobError::corrupt(
                "partitioned job active index entry is missing",
            ))
        }
        Some(g) => g.value() == ACTIVE_INDEX_VALUE.as_slice(),
    };
    if !removed_ok {
        // 不明な索引バージョンは破損として扱い、呼び出し元は commit しない。
        return Err(PartitionedJobError::corrupt(
            "partitioned job active index entry has unknown version",
        ));
    }
    Ok(())
}

/// 同じ `(tenant, table, operation_id)` の台帳エントリが write txn 内に存在するか。
fn ledger_entry_exists_in_txn(
    txn: &redb::WriteTransaction,
    key: &JobKey<'_>,
) -> Result<bool, PartitionedJobError> {
    let ledger = txn.open_table_logged(crate::recovery::ledger::OP_LEDGER_TABLE)?;
    let found = ledger.get(key.tuple())?.is_some();
    Ok(found)
}

/// `DROP TABLE`（[`crate::catalog::Storage::drop_table`]）と同一 write txn で、対象
/// テーブル名のジョブ記録・索引を全テナント分削除する（同名再作成での旧ジョブ記録の
/// 引き継ぎ防止。`ledger::delete_table_in_txn` と同じ設計判断）。テーブル未作成なら
/// no-op（`list_tables` で存在確認し、`open_table` の自動作成を避ける）。
pub(crate) fn delete_table_in_txn(
    write_txn: &redb::WriteTransaction,
    table: &str,
) -> Result<(), StorageError> {
    let mut interrupted = None;
    delete_table_in_txn_inner(write_txn, table, false, &mut interrupted)
}

/// [`delete_table_in_txn`] の中断確認つき版（Issue #3552。共有 write txn 上の `RENAME TO` が
/// 新名側の孤児ジョブ記録を掃除するときに catalog から呼ぶ）。走査中に文の期限・切断検出が
/// 成立したら `Err(Err(reason))` を返し、呼び出し元は txn を破棄する（commit 前の `Err`）。
pub(crate) fn delete_table_in_txn_interruptible(
    write_txn: &redb::WriteTransaction,
    table: &str,
) -> Result<(), Result<StorageError, crate::interrupt::InterruptReason>> {
    let mut interrupted = None;
    let result = delete_table_in_txn_inner(write_txn, table, true, &mut interrupted);
    crate::recovery::ledger::split_interrupt(result, interrupted)
}

fn delete_table_in_txn_inner(
    write_txn: &redb::WriteTransaction,
    table: &str,
    interruptible: bool,
    interrupted: &mut Option<crate::interrupt::InterruptReason>,
) -> Result<(), StorageError> {
    let existing = crate::recovery::ledger::listed_table_names(
        write_txn,
        interruptible.then_some("table_listing_job"),
        interrupted,
    )?;
    for def in [PARTITIONED_JOB_TABLE, PARTITIONED_JOB_ACTIVE_TABLE] {
        if existing.contains(def.name()) {
            purge_table_rows(write_txn, def, table, interruptible, interrupted)?;
        }
    }
    Ok(())
}

/// `ALTER TABLE ... RENAME TO`（[`crate::catalog::Storage::alter_table_rename`]、TABLE-38 の
/// ポインタ、Issue #1625）と同一 write txn で、ジョブ記録と active 索引の表名を `old` から
/// `new` へ付け替える。両表を同じ txn で同じように移すため、不変条件「active 索引がある ⇔
/// `Running` 記録がある」は保たれる。値は無加工でコピーする。テーブル未作成なら no-op。
/// 移送先に同じキーが既にあれば fail-closed で `Codec` エラー（呼び出し元が直前に新名分を
/// 掃除するため通常は到達しない）。
#[cfg(test)]
pub(crate) fn rename_table_in_txn(
    write_txn: &redb::WriteTransaction,
    old: &str,
    new: &str,
) -> Result<(), StorageError> {
    let mut interrupted = None;
    rename_table_in_txn_inner(write_txn, old, new, false, &mut interrupted)
}

/// [`rename_table_in_txn`] の中断確認つき版（Issue #3552。共有 write txn 上の `RENAME TO` が
/// catalog から呼ぶ）。走査中に中断が成立したら `Err(Err(reason))`（commit 前の `Err`）。
pub(crate) fn rename_table_in_txn_interruptible(
    write_txn: &redb::WriteTransaction,
    old: &str,
    new: &str,
) -> Result<(), Result<StorageError, crate::interrupt::InterruptReason>> {
    let mut interrupted = None;
    let result = rename_table_in_txn_inner(write_txn, old, new, true, &mut interrupted);
    crate::recovery::ledger::split_interrupt(result, interrupted)
}

fn rename_table_in_txn_inner(
    write_txn: &redb::WriteTransaction,
    old: &str,
    new: &str,
    interruptible: bool,
    interrupted: &mut Option<crate::interrupt::InterruptReason>,
) -> Result<(), StorageError> {
    let existing = crate::recovery::ledger::listed_table_names(
        write_txn,
        interruptible.then_some("table_listing_job"),
        interrupted,
    )?;
    for def in [PARTITIONED_JOB_TABLE, PARTITIONED_JOB_ACTIVE_TABLE] {
        if existing.contains(def.name()) {
            move_table_rows(write_txn, def, old, new, interruptible, interrupted)?;
        }
    }
    Ok(())
}

/// 3 要素キーの表で `table_name == old` のエントリを `new` へ有界バッチで移す
/// （[`purge_table_rows`] と対になる前方一方向走査）。
fn move_table_rows(
    write_txn: &redb::WriteTransaction,
    def: TableDefinition<(&str, &str, &str), &[u8]>,
    old: &str,
    new: &str,
    interruptible: bool,
    interrupted: &mut Option<crate::interrupt::InterruptReason>,
) -> Result<(), StorageError> {
    let mut handle = write_txn.open_table_logged(def)?;
    let mut resume_after: Option<(String, String, String)> = None;
    loop {
        let mut batch: Vec<(String, String, Vec<u8>)> = Vec::new();
        let mut reached_limit = false;
        {
            let lower = match resume_after.as_ref() {
                Some((t, tb, op)) => Bound::Excluded((t.as_str(), tb.as_str(), op.as_str())),
                None => Bound::Unbounded,
            };
            let iter = handle.range::<(&str, &str, &str)>((lower, Bound::Unbounded))?;
            for entry in iter {
                if interruptible {
                    if let Err(reason) = crate::interrupt::check_reason_at("job_scan_1") {
                        *interrupted = Some(reason);
                        return Err(StorageError::Codec("job table scan interrupted".into()));
                    }
                }
                let (k, v) = entry?;
                let (t, tb, op) = k.value();
                if tb == old {
                    batch.push((t.to_string(), op.to_string(), v.value().to_vec()));
                    if batch.len() >= DELETE_BATCH_SIZE {
                        reached_limit = true;
                        break;
                    }
                }
            }
        }
        resume_after = batch
            .last()
            .map(|(t, op, _)| (t.clone(), old.to_string(), op.clone()));
        for (t, op, value) in &batch {
            // 書き戻し側も間引き付きで確認する（Issue #3552）。
            if interruptible {
                if let Err(reason) = crate::interrupt::check_reason_at("job_write_1") {
                    *interrupted = Some(reason);
                    return Err(StorageError::Codec("job table scan interrupted".into()));
                }
            }
            let occupied = handle
                .insert((t.as_str(), new, op.as_str()), value.as_slice())?
                .is_some();
            if occupied {
                return Err(StorageError::Codec(
                    "partitioned job rename target already has entries".into(),
                ));
            }
            handle.remove((t.as_str(), old, op.as_str()))?;
        }
        if !reached_limit {
            return Ok(());
        }
    }
}

/// 3 要素キーの表から `table_name == table` のキーを有界バッチで前方一方向に削除する。
fn purge_table_rows(
    write_txn: &redb::WriteTransaction,
    def: TableDefinition<(&str, &str, &str), &[u8]>,
    table: &str,
    interruptible: bool,
    interrupted: &mut Option<crate::interrupt::InterruptReason>,
) -> Result<(), StorageError> {
    let mut handle = write_txn.open_table_logged(def)?;
    let mut resume_after: Option<(String, String, String)> = None;
    loop {
        let mut keys: Vec<(String, String, String)> = Vec::new();
        let mut reached_limit = false;
        {
            let lower = match resume_after.as_ref() {
                Some((t, tb, op)) => Bound::Excluded((t.as_str(), tb.as_str(), op.as_str())),
                None => Bound::Unbounded,
            };
            let iter = handle.range::<(&str, &str, &str)>((lower, Bound::Unbounded))?;
            for entry in iter {
                if interruptible {
                    if let Err(reason) = crate::interrupt::check_reason_at("job_scan_2") {
                        *interrupted = Some(reason);
                        return Err(StorageError::Codec("job table scan interrupted".into()));
                    }
                }
                let (k, _v) = entry?;
                let (t, tb, op) = k.value();
                if tb == table {
                    keys.push((t.to_string(), tb.to_string(), op.to_string()));
                    if keys.len() >= DELETE_BATCH_SIZE {
                        reached_limit = true;
                        break;
                    }
                }
            }
        }
        resume_after = keys.last().cloned();
        for (t, tb, op) in &keys {
            if interruptible {
                if let Err(reason) = crate::interrupt::check_reason_at("job_write_2") {
                    *interrupted = Some(reason);
                    return Err(StorageError::Codec("job table scan interrupted".into()));
                }
            }
            handle.remove((t.as_str(), tb.as_str(), op.as_str()))?;
        }
        if !reached_limit {
            return Ok(());
        }
    }
}

/// 登録簿の 1 エントリ（取り消し要求フラグ）。#1129 の取り消しが登録簿経由で
/// 実行中のジョブへ伝える受け口。
#[derive(Debug, Default)]
struct JobSlot {
    cancel_requested: AtomicBool,
}

/// プロセス内の実行中ジョブ登録簿（A7）。[`crate::storage::Storage`] が 1 DB ファイル
/// につき 1 つ保持する（writer gate と同じ単位の choke point）。永続化しない（再起動で
/// 空になる。これが [`derive_status`] の「中断」導出の根拠）。同時実行数の上限の
/// 判定は #1129 の担当で、本体は集計 API（[`Self::count_for_tenant`]・[`Self::total`]）
/// だけを提供する。
#[derive(Debug, Default)]
pub(crate) struct JobRegistry {
    inner: Mutex<HashMap<(String, String, String), Arc<JobSlot>>>,
}

impl JobRegistry {
    /// 登録する。既にあれば [`PartitionedJobError::AlreadyRunning`]。mutex が poisoned
    /// の場合も拒否側（fail-closed）に倒す。返す [`JobGuard`] の drop で登録が外れる。
    #[cfg(test)]
    pub(crate) fn try_register(
        self: &Arc<Self>,
        key: &JobKey<'_>,
    ) -> Result<JobGuard, PartitionedJobError> {
        let mut map = self
            .inner
            .lock()
            .map_err(|_| PartitionedJobError::AlreadyRunning)?;
        let owned = key.owned();
        if map.contains_key(&owned) {
            return Err(PartitionedJobError::AlreadyRunning);
        }
        let slot = Arc::new(JobSlot::default());
        map.insert(owned.clone(), Arc::clone(&slot));
        Ok(JobGuard {
            registry: Arc::clone(self),
            key: owned,
            slot,
        })
    }

    /// 同時実行数の上限を判定してから登録する。同じキー・テナント単位の件数・全体の件数を
    /// 1 つのロックの中で判定して挿入するため、並行起動でも上限を超えない（TOCTOU 防止）。
    /// 判定順は「同じキーの登録済み（`AlreadyRunning`）→ テナント単位 → 全体」。
    /// テナント単位・全体のどちらの超過も [`PartitionedJobError::ConcurrencyLimitReached`]
    /// に統一する。mutex が poisoned の場合は拒否側に倒す。
    pub(crate) fn try_register_with_limits(
        self: &Arc<Self>,
        key: &JobKey<'_>,
        per_tenant: usize,
        total: usize,
    ) -> Result<JobGuard, PartitionedJobError> {
        let mut map = self
            .inner
            .lock()
            .map_err(|_| PartitionedJobError::AlreadyRunning)?;
        let owned = key.owned();
        if map.contains_key(&owned) {
            return Err(PartitionedJobError::AlreadyRunning);
        }
        let tenant_count = map.keys().filter(|(t, _, _)| t == &owned.0).count();
        if tenant_count >= per_tenant || map.len() >= total {
            return Err(PartitionedJobError::ConcurrencyLimitReached);
        }
        let slot = Arc::new(JobSlot::default());
        map.insert(owned.clone(), Arc::clone(&slot));
        Ok(JobGuard {
            registry: Arc::clone(self),
            key: owned,
            slot,
        })
    }

    /// 登録済みか（照会用）。poisoned の場合は fail-closed に「登録あり」とする。
    pub(crate) fn is_registered(&self, key: &JobKey<'_>) -> bool {
        match self.inner.lock() {
            Ok(map) => map.contains_key(&key.owned()),
            Err(_) => true,
        }
    }

    /// 実行中ジョブへ取り消しを要求する。登録があれば `true`。
    pub(crate) fn request_cancel(&self, key: &JobKey<'_>) -> bool {
        match self.inner.lock() {
            Ok(map) => match map.get(&key.owned()) {
                Some(slot) => {
                    slot.cancel_requested.store(true, Ordering::SeqCst);
                    true
                }
                None => false,
            },
            Err(_) => false,
        }
    }

    /// テナント単位の実行中ジョブ数（poisoned の場合は `usize::MAX` で上限判定を拒否側へ）。
    pub(crate) fn count_for_tenant(&self, tenant: &str) -> usize {
        match self.inner.lock() {
            Ok(map) => map.keys().filter(|(t, _, _)| t == tenant).count(),
            Err(_) => usize::MAX,
        }
    }

    /// 全体の実行中ジョブ数（poisoned の場合は `usize::MAX`）。
    pub(crate) fn total(&self) -> usize {
        match self.inner.lock() {
            Ok(map) => map.len(),
            Err(_) => usize::MAX,
        }
    }
}

/// 登録の RAII ガード。drop（正常終了・エラー・panic・接続断のいずれでも）で登録が外れる。
#[derive(Debug)]
pub(crate) struct JobGuard {
    registry: Arc<JobRegistry>,
    key: (String, String, String),
    slot: Arc<JobSlot>,
}

impl JobGuard {
    /// 取り消しが要求されているか（実行器がチャンク境界で確認する）。
    pub(crate) fn cancel_requested(&self) -> bool {
        self.slot.cancel_requested.load(Ordering::SeqCst)
    }
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        // poisoned でも解除は安全（エントリを外す側）なので inner を取り出して行う。
        let mut map = match self.registry.inner.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        map.remove(&self.key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recovery::ledger::{self, LedgerWrite};
    use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
    use redb::ReadableDatabase;

    fn op(id: &str) -> OperationId {
        OperationId::parse(id).expect("valid operation_id")
    }

    fn rid(n: u64) -> RowId {
        RowId::from_legacy_id(n)
    }

    const CURSOR: RowId = RowId::from_job_cursor_raw(0x0102_0304_0506_0708);

    fn hash(seed: &str) -> ContentHash {
        ContentHash::for_test(seed.as_bytes())
    }

    fn open_db(tag: &str) -> (redb::Database, CleanupGuard) {
        let path = unique_db_path(tag);
        let guard = CleanupGuard(path.clone());
        (redb::Database::create(&path).expect("create db"), guard)
    }

    fn key<'a>(tenant: &'a str, table: &'a str, op_id: &'a OperationId) -> JobKey<'a> {
        JobKey::from_ledger_scope(tenant, table, op_id)
    }

    const ROWS: TableDefinition<(&str, u64), &[u8]> = TableDefinition::new("test_rows");

    fn read_job(db: &redb::Database, k: &JobKey<'_>) -> Option<JobRecord> {
        let rt = db.begin_read().expect("read");
        lookup_in_read_txn(&rt, k).expect("lookup")
    }

    fn active_count(db: &redb::Database) -> usize {
        let rt = db.begin_read().expect("read");
        match rt.open_table(PARTITIONED_JOB_ACTIVE_TABLE) {
            Ok(t) => t.iter().expect("iter").count(),
            Err(_) => 0,
        }
    }

    fn running_count(db: &redb::Database) -> usize {
        let rt = db.begin_read().expect("read");
        match rt.open_table(PARTITIONED_JOB_TABLE) {
            Ok(t) => t
                .iter()
                .expect("iter")
                .filter(|e| {
                    let (_, v) = e.as_ref().expect("entry");
                    matches!(
                        decode_record(v.value()).expect("decode"),
                        JobRecord::Running { .. }
                    )
                })
                .count(),
            Err(_) => 0,
        }
    }

    fn rows_count(db: &redb::Database) -> usize {
        let rt = db.begin_read().expect("read");
        match rt.open_table(ROWS) {
            Ok(t) => t.iter().expect("iter").count(),
            Err(_) => 0,
        }
    }

    // --- 符号化 -------------------------------------------------------------

    #[test]
    fn record_roundtrips_for_every_state() {
        let h = [7u8; 32];
        for r in [
            JobRecord::Running {
                trigger_effects: false,
                hash: h,
                cursor: rid(42),
                processed: 9,
                fixed_time: None,
            },
            JobRecord::Cancelled {
                hash: h,
                committed: 3,
            },
            JobRecord::Completed { hash: h, total: 11 },
        ] {
            assert_eq!(decode_record(&encode_record(&r)).expect("decode"), r);
        }
    }

    /// 固定時刻つき `Running`（設計 D6・Issue #1587）は v2 で往復し、固定時刻なしは従来どおり
    /// v1（バイト列・長さ不変）のまま。
    #[test]
    fn running_record_with_fixed_time_uses_v2_and_roundtrips() {
        let h = [7u8; 32];
        let with_time = JobRecord::Running {
            trigger_effects: false,
            hash: h,
            cursor: rid(42),
            processed: 9,
            fixed_time: Some(-5),
        };
        let bytes = encode_record(&with_time);
        assert_eq!(bytes.first().copied(), Some(JOB_FORMAT_VERSION_V2));
        assert_eq!(bytes.len(), 2 + 32 + 8 + 8 + 8);
        assert_eq!(decode_record(&bytes).expect("decode v2"), with_time);

        let without = JobRecord::Running {
            trigger_effects: false,
            hash: h,
            cursor: rid(42),
            processed: 9,
            fixed_time: None,
        };
        let v1 = encode_record(&without);
        assert_eq!(v1.first().copied(), Some(JOB_FORMAT_VERSION_V1));
        assert_eq!(v1.len(), 2 + 32 + 8 + 8);
        assert_eq!(decode_record(&v1).expect("decode v1"), without);
    }

    /// v2 の長さ不正・`Running` 以外の v2・v1 への余剰バイトは fail-closed（`Corrupted`）。
    #[test]
    fn v2_decode_is_strict_about_length_and_state() {
        let h = [1u8; 32];
        let good = encode_record(&JobRecord::Running {
            trigger_effects: false,
            hash: h,
            cursor: rid(1),
            processed: 1,
            fixed_time: Some(7),
        });
        assert!(decode_record(&good).is_ok());
        // 固定時刻の欠け・余剰。
        assert!(decode_record(&good[..good.len() - 1]).is_err());
        let mut extra = good.clone();
        extra.push(0);
        assert!(decode_record(&extra).is_err());
        // v1 `Running` に余剰バイト（固定時刻相当）が付いた値は拒否する。
        let mut v1_extra = encode_record(&JobRecord::Running {
            trigger_effects: false,
            hash: h,
            cursor: rid(1),
            processed: 1,
            fixed_time: None,
        });
        v1_extra.extend_from_slice(&7i64.to_le_bytes());
        assert!(decode_record(&v1_extra).is_err());
        // `Running` 以外の v2 は書かないため拒否する。
        let mut cancelled = encode_record(&JobRecord::Cancelled {
            hash: h,
            committed: 3,
        });
        cancelled[0] = JOB_FORMAT_VERSION_V2;
        assert!(decode_record(&cancelled).is_err());
        // 未知のバージョン。
        let mut v3 = good.clone();
        v3[0] = 3;
        assert!(decode_record(&v3).is_err());
    }

    /// 時刻値関数を含む文の再送判定（設計 D6）。固定時刻を持つ記録は `Resume` で時刻を返し、
    /// 固定時刻を持たない記録（v1）への時刻つき再開は `ContentMismatch`（`22023`）。
    #[test]
    fn classify_resend_handles_fixed_time_records() {
        let h = hash("h");
        let timed = JobRecord::Running {
            trigger_effects: false,
            hash: *h.as_bytes(),
            cursor: rid(5),
            processed: 2,
            fixed_time: Some(123),
        };
        let untimed = JobRecord::Running {
            trigger_effects: false,
            hash: *h.as_bytes(),
            cursor: rid(5),
            processed: 2,
            fixed_time: None,
        };
        assert_eq!(
            classify_resend(Some(&timed), &h, false, true, PolicyAriths::None),
            ResendDecision::Resume {
                trigger_effects: false,
                cursor: rid(5),
                processed: 2,
                fixed_time: Some(123),
                policy_ariths: PolicyAriths::Float,
            }
        );
        assert_eq!(
            classify_resend(Some(&untimed), &h, false, true, PolicyAriths::None),
            ResendDecision::ContentMismatch
        );
        // 時刻を使わない文は固定時刻なしの記録から従来どおり再開する。
        assert_eq!(
            classify_resend(Some(&untimed), &h, false, false, PolicyAriths::None),
            ResendDecision::Resume {
                trigger_effects: false,
                cursor: rid(5),
                processed: 2,
                fixed_time: None,
                policy_ariths: PolicyAriths::Float,
            }
        );
    }

    #[test]
    fn decode_rejects_unknown_version_state_and_length() {
        let good = encode_record(&JobRecord::Running {
            trigger_effects: false,
            hash: [1; 32],
            cursor: rid(1),
            processed: 1,
            fixed_time: None,
        });
        assert!(decode_record(&[]).is_err());
        let mut bad_ver = good.clone();
        bad_ver[0] = 9;
        assert!(decode_record(&bad_ver).is_err());
        let mut bad_state = good.clone();
        bad_state[1] = 9;
        assert!(decode_record(&bad_state).is_err());
        assert!(decode_record(&good[..good.len() - 1]).is_err());
        let mut long = good.clone();
        long.push(0);
        assert!(decode_record(&long).is_err());
        let cancelled = encode_record(&JobRecord::Cancelled {
            hash: [1; 32],
            committed: 1,
        });
        assert!(decode_record(&cancelled[..cancelled.len() - 1]).is_err());
        // Running で cursor == u64::MAX は拒否する。
        let mut max_cursor = good.clone();
        max_cursor[2 + 32..2 + 32 + 8].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(decode_record(&max_cursor).is_err());
    }

    /// golden 固定（Issue #2196・TABLE-23 (5)・RECOVER-12 のポインタ）: カーソルを物理 rowid 型へ
    /// 移した前後で、ジョブ記録の永続バイト列（v1／v2／Cancelled／Completed）が不変である
    /// ことを固定する。期待値は移行前のレイアウト（`[ver][state][hash 32][u64 LE …]`）を
    /// 手で組み立てたもので、更新しない。旧バイナリが書いた記録がそのまま読めることの根拠。
    #[test]
    fn persisted_job_record_bytes_are_golden() {
        let h = [7u8; 32];
        let cur = 0x0102_0304_0506_0708_u64;
        let mut v1 = vec![1u8, 1];
        v1.extend_from_slice(&h);
        v1.extend_from_slice(&cur.to_le_bytes());
        v1.extend_from_slice(&9u64.to_le_bytes());
        let r1 = JobRecord::Running {
            trigger_effects: false,
            hash: h,
            cursor: CURSOR,
            processed: 9,
            fixed_time: None,
        };
        assert_eq!(encode_record(&r1), v1);
        assert_eq!(decode_record(&v1).expect("decode"), r1);

        let mut v2 = vec![2u8, 1];
        v2.extend_from_slice(&h);
        v2.extend_from_slice(&cur.to_le_bytes());
        v2.extend_from_slice(&9u64.to_le_bytes());
        v2.extend_from_slice(&(-5i64).to_le_bytes());
        let r2 = JobRecord::Running {
            trigger_effects: false,
            hash: h,
            cursor: CURSOR,
            processed: 9,
            fixed_time: Some(-5),
        };
        assert_eq!(encode_record(&r2), v2);
        assert_eq!(decode_record(&v2).expect("decode"), r2);

        let mut cancelled = vec![1u8, 2];
        cancelled.extend_from_slice(&h);
        cancelled.extend_from_slice(&3u64.to_le_bytes());
        let r3 = JobRecord::Cancelled {
            hash: h,
            committed: 3,
        };
        assert_eq!(encode_record(&r3), cancelled);
        assert_eq!(decode_record(&cancelled).expect("decode"), r3);

        let mut completed = vec![1u8, 3];
        completed.extend_from_slice(&h);
        completed.extend_from_slice(&11u64.to_le_bytes());
        let r4 = JobRecord::Completed { hash: h, total: 11 };
        assert_eq!(encode_record(&r4), completed);
        assert_eq!(decode_record(&completed).expect("decode"), r4);
    }

    // --- カーソル範囲 -------------------------------------------------------

    #[test]
    fn chunk_range_excludes_cursor_and_never_adds() {
        let (lo, hi) = chunk_range("t", Some(rid(5))).expect("range");
        assert_eq!(lo, Bound::Excluded(("t", 5)));
        assert_eq!(hi, Bound::Included(("t", u64::MAX)));
        let (lo, _) = chunk_range("t", None).expect("range");
        assert_eq!(lo, Bound::Included(("t", 0)));
        let (lo, _) = chunk_range("t", Some(rid(u64::MAX - 1))).expect("range");
        assert_eq!(lo, Bound::Excluded(("t", u64::MAX - 1)));
    }

    #[test]
    fn chunk_range_at_u64_max_is_exhausted() {
        assert!(chunk_range("t", Some(RowId::MAX)).is_none());
    }

    #[test]
    fn chunk_range_scans_row_with_max_id_and_stays_in_tenant() {
        let (db, _g) = open_db("pj-range");
        let wt = db.begin_write().expect("w");
        {
            let mut t = wt.open_table(ROWS).expect("open");
            for (tenant, id) in [("a", 1u64), ("a", u64::MAX), ("b", 0), ("b", 7)] {
                t.insert((tenant, id), b"x".as_slice()).expect("ins");
            }
        }
        wt.commit().expect("commit");
        let rt = db.begin_read().expect("r");
        let t = rt.open_table(ROWS).expect("open");
        let ids = |cursor: Option<RowId>| -> Vec<u64> {
            match chunk_range("a", cursor) {
                None => vec![],
                Some(r) => t
                    .range::<(&str, u64)>(r)
                    .expect("range")
                    .map(|e| e.expect("e").0.value().1)
                    .collect(),
            }
        };
        assert_eq!(ids(None), vec![1, u64::MAX]);
        assert_eq!(ids(Some(rid(1))), vec![u64::MAX]);
        assert_eq!(ids(Some(RowId::MAX)), Vec::<u64>::new());
    }

    // --- 原子性・カーソル ---------------------------------------------------

    #[test]
    fn chunk_progress_and_rows_roll_back_together_when_txn_dropped() {
        let (db, _g) = open_db("pj-atomic");
        let id = op("op-1");
        let k = key("t1", "docs", &id);
        {
            let wt = db.begin_write().expect("w");
            {
                let mut t = wt.open_table(ROWS).expect("open");
                t.insert(("t1", 1u64), b"x".as_slice()).expect("ins");
            }
            let out = record_chunk_progress_in_txn(&wt, &k, &hash("h"), 1, rid(1), 10, None, false)
                .expect("p");
            assert_eq!(out, ChunkCommitOutcome::Created);
            // commit せず drop。
        }
        assert_eq!(rows_count(&db), 0);
        assert!(read_job(&db, &k).is_none());
        assert_eq!(active_count(&db), 0);

        let wt = db.begin_write().expect("w");
        {
            let mut t = wt.open_table(ROWS).expect("open");
            t.insert(("t1", 1u64), b"x".as_slice()).expect("ins");
        }
        record_chunk_progress_in_txn(&wt, &k, &hash("h"), 1, rid(1), 10, None, false).expect("p");
        wt.commit().expect("commit");
        assert_eq!(rows_count(&db), 1);
        assert!(matches!(
            read_job(&db, &k),
            Some(JobRecord::Running {
                cursor,
                processed: 1,
                ..
            }) if cursor == rid(1)
        ));
    }

    #[test]
    fn chunk_progress_updates_cursor_and_processed_monotonically() {
        let (db, _g) = open_db("pj-cursor");
        let id = op("op-1");
        let k = key("t1", "docs", &id);
        for (changed, last) in [(3u64, 10u64), (0, 20), (4, 30)] {
            let wt = db.begin_write().expect("w");
            record_chunk_progress_in_txn(&wt, &k, &hash("h"), changed, rid(last), 10, None, false)
                .expect("p");
            wt.commit().expect("c");
        }
        assert!(matches!(
            read_job(&db, &k),
            Some(JobRecord::Running {
                cursor,
                processed: 7,
                ..
            }) if cursor == rid(30)
        ));
        // カーソルが前進しない・ハッシュ不一致は fail-closed。
        let wt = db.begin_write().expect("w");
        assert!(matches!(
            record_chunk_progress_in_txn(&wt, &k, &hash("h"), 1, rid(30), 10, None, false),
            Err(PartitionedJobError::StateConflict)
        ));
        assert!(matches!(
            record_chunk_progress_in_txn(&wt, &k, &hash("other"), 1, rid(40), 10, None, false),
            Err(PartitionedJobError::StateConflict)
        ));
        assert!(matches!(
            record_chunk_progress_in_txn(&wt, &k, &hash("h"), 1, rid(u64::MAX), 10, None, false),
            Err(PartitionedJobError::StateConflict)
        ));
    }

    #[test]
    fn no_record_until_first_changing_chunk() {
        let (db, _g) = open_db("pj-first");
        let id = op("op-1");
        let k = key("t1", "docs", &id);
        let wt = db.begin_write().expect("w");
        assert_eq!(
            record_chunk_progress_in_txn(&wt, &k, &hash("h"), 0, rid(5), 10, None, false)
                .expect("p"),
            ChunkCommitOutcome::NoRecord
        );
        wt.commit().expect("c");
        assert!(read_job(&db, &k).is_none());
        let wt = db.begin_write().expect("w");
        assert_eq!(
            record_chunk_progress_in_txn(&wt, &k, &hash("h"), 2, rid(9), 10, None, false)
                .expect("p"),
            ChunkCommitOutcome::Created
        );
        wt.commit().expect("c");
        assert!(matches!(
            read_job(&db, &k),
            Some(JobRecord::Running {
                cursor,
                processed: 2,
                ..
            }) if cursor == rid(9)
        ));
    }

    // --- 完了 ---------------------------------------------------------------

    #[test]
    fn complete_shrinks_running_to_completed_and_records_ledger() {
        let (db, _g) = open_db("pj-complete");
        let id = op("op-1");
        let k = key("t1", "docs", &id);
        let h = hash("h");
        let wt = db.begin_write().expect("w");
        record_chunk_progress_in_txn(&wt, &k, &h, 3, rid(10), 10, None, false).expect("p");
        wt.commit().expect("c");
        assert_eq!(active_count(&db), 1);

        let wt = db.begin_write().expect("w");
        assert_eq!(complete_in_txn(&wt, &k, &h, 2).expect("complete"), 5);
        wt.commit().expect("c");

        assert!(matches!(
            read_job(&db, &k),
            Some(JobRecord::Completed { total: 5, .. })
        ));
        assert_eq!(active_count(&db), 0);
        let rt = db.begin_read().expect("r");
        assert!(ledger::contains_in_read_txn(&rt, "t1", "docs", &id).expect("contains"));
        assert_eq!(
            ledger::last_operation_in_read_txn(&rt, "t1", "docs").expect("last"),
            ledger::LastOperationRaw::Found(id.clone())
        );
    }

    #[test]
    fn zero_match_exhaustion_creates_ledger_and_completed_record_directly() {
        let (db, _g) = open_db("pj-zero");
        let id = op("op-1");
        let k = key("t1", "docs", &id);
        let wt = db.begin_write().expect("w");
        assert_eq!(complete_in_txn(&wt, &k, &hash("h"), 0).expect("c"), 0);
        wt.commit().expect("c");
        assert!(matches!(
            read_job(&db, &k),
            Some(JobRecord::Completed { total: 0, .. })
        ));
        let rt = db.begin_read().expect("r");
        assert!(ledger::contains_in_read_txn(&rt, "t1", "docs", &id).expect("contains"));
    }

    #[test]
    fn complete_fails_closed_when_ledger_has_foreign_entry() {
        let (db, _g) = open_db("pj-conflict");
        let id = op("op-1");
        let k = key("t1", "docs", &id);
        let wt = db.begin_write().expect("w");
        record_chunk_progress_in_txn(&wt, &k, &hash("h"), 1, rid(3), 10, None, false).expect("p");
        wt.commit().expect("c");
        // 通常 DML 相当が先に同じ operation_id を台帳へ記録していた状況を作る。
        // （Running を通常 DML が拒否する不変条件の外側にある破損状態の再現。）
        let wt = db.begin_write().expect("w");
        ledger::record_partitioned_completion_in_txn(
            &wt,
            "t1",
            "docs",
            &id,
            &hash("foreign"),
            None,
        )
        .expect("seed");
        wt.commit().expect("c");

        let wt = db.begin_write().expect("w");
        assert!(matches!(
            complete_in_txn(&wt, &k, &hash("h"), 1),
            Err(PartitionedJobError::LedgerConflict(
                LedgerRecordError::ContentMismatch
            ))
        ));
        drop(wt);
        assert!(matches!(read_job(&db, &k), Some(JobRecord::Running { .. })));
    }

    // --- 停止点の強制記録（SQL-77 (3)、Issue #2072） ----------------------------

    #[test]
    fn stop_point_creates_running_record_even_with_zero_changes() {
        let (db, _g) = open_db("pj-stop-point");
        let id = op("op-1");
        let k = key("t1", "docs", &id);
        // 通常の記録は 0 件・記録なしなら何も書かない。
        let wt = db.begin_write().expect("w");
        assert_eq!(
            record_chunk_progress_in_txn(&wt, &k, &hash("h"), 0, rid(5), 10, None, false)
                .expect("p"),
            ChunkCommitOutcome::NoRecord
        );
        drop(wt);
        assert!(read_job(&db, &k).is_none());
        // 停止点用は 0 件でも Running を作り、active 索引も張る。
        let wt = db.begin_write().expect("w");
        assert_eq!(
            record_stop_point_in_txn(&wt, &k, &hash("h"), 0, rid(5), 10, None, false).expect("p"),
            ChunkCommitOutcome::Created
        );
        wt.commit().expect("c");
        assert!(matches!(
            read_job(&db, &k),
            Some(JobRecord::Running {
                cursor,
                processed: 0,
                ..
            }) if cursor == rid(5)
        ));
        assert_eq!(active_count(&db), 1);
        // 記録があれば通常どおり更新する。
        let wt = db.begin_write().expect("w");
        assert_eq!(
            record_stop_point_in_txn(&wt, &k, &hash("h"), 0, rid(9), 10, None, false).expect("p"),
            ChunkCommitOutcome::Updated
        );
        wt.commit().expect("c");
    }

    /// Issue #3283: 件数 0 の停止点（トリガの書き込みなし）は印を持たず、トリガが別表へ書いた
    /// 0 件のチャンクは印を持つ。印は後続の停止点で消えず、再開判定へ引き継がれる。
    #[test]
    fn trigger_effects_mark_distinguishes_zero_row_records_and_is_sticky() {
        let (db, _g) = open_db("pj-trigger-effects");
        let id = op("op-1");
        let k = key("t1", "docs", &id);
        let wt = db.begin_write().expect("w");
        record_stop_point_in_txn(&wt, &k, &hash("h"), 0, rid(5), 10, None, false).expect("p");
        wt.commit().expect("c");
        let rec = read_job(&db, &k).expect("record");
        assert!(matches!(
            rec,
            JobRecord::Running {
                processed: 0,
                trigger_effects: false,
                ..
            }
        ));
        assert!(matches!(
            classify_resend(Some(&rec), &hash("h"), false, false, PolicyAriths::None),
            ResendDecision::Resume {
                trigger_effects: false,
                ..
            }
        ));
        // トリガの別表書き込みを伴う 0 件のチャンク。
        let wt = db.begin_write().expect("w");
        record_stop_point_in_txn(&wt, &k, &hash("h"), 0, rid(9), 10, None, true).expect("p");
        wt.commit().expect("c");
        // 後続の（トリガなしの）停止点でも印は残る。
        let wt = db.begin_write().expect("w");
        record_stop_point_in_txn(&wt, &k, &hash("h"), 0, rid(12), 10, None, false).expect("p");
        wt.commit().expect("c");
        let rec = read_job(&db, &k).expect("record");
        assert!(matches!(
            rec,
            JobRecord::Running {
                processed: 0,
                trigger_effects: true,
                ..
            }
        ));
        // 永続形式の往復（専用の状態バイト）。
        assert_eq!(decode_record(&encode_record(&rec)).expect("decode"), rec);
    }

    #[test]
    fn stop_point_rejects_ledger_conflict_and_interrupted_limit() {
        let (db, _g) = open_db("pj-stop-point-guard");
        let id = op("op-1");
        let k = key("t1", "docs", &id);
        let wt = db.begin_write().expect("w");
        ledger::record_partitioned_completion_in_txn(&wt, "t1", "docs", &id, &hash("x"), None)
            .expect("seed");
        wt.commit().expect("c");
        let wt = db.begin_write().expect("w");
        assert!(matches!(
            record_stop_point_in_txn(&wt, &k, &hash("h"), 0, rid(5), 10, None, false),
            Err(PartitionedJobError::LedgerConflict(_))
        ));
        drop(wt);
        assert!(read_job(&db, &k).is_none());

        let id2 = op("op-2");
        let wt = db.begin_write().expect("w");
        record_stop_point_in_txn(
            &wt,
            &key("t1", "docs", &id2),
            &hash("h"),
            0,
            rid(5),
            1,
            None,
            false,
        )
        .expect("first");
        wt.commit().expect("c");
        let id3 = op("op-3");
        let wt = db.begin_write().expect("w");
        assert!(matches!(
            record_stop_point_in_txn(
                &wt,
                &key("t1", "docs", &id3),
                &hash("h"),
                0,
                rid(5),
                1,
                None,
                false
            ),
            Err(PartitionedJobError::InterruptedRecordLimitReached)
        ));
    }

    // --- 取り消し・数え方・上限 ---------------------------------------------

    #[test]
    fn cancel_shrinks_to_fixed_record_and_excludes_from_count() {
        let (db, _g) = open_db("pj-cancel");
        let id = op("op-1");
        let k = key("t1", "docs", &id);
        let wt = db.begin_write().expect("w");
        record_chunk_progress_in_txn(&wt, &k, &hash("h"), 4, rid(8), 10, None, false).expect("p");
        wt.commit().expect("c");
        let wt = db.begin_write().expect("w");
        assert_eq!(
            count_interrupted_in_txn(&wt, "t1", "docs", 100).expect("n"),
            1
        );
        assert_eq!(cancel_in_txn(&wt, &k).expect("cancel"), Some(4));
        assert_eq!(
            count_interrupted_in_txn(&wt, "t1", "docs", 100).expect("n"),
            0
        );
        // 2 回目は変更なし。
        assert_eq!(cancel_in_txn(&wt, &k).expect("cancel"), None);
        wt.commit().expect("c");
        let rec = read_job(&db, &k).expect("kept");
        assert!(matches!(rec, JobRecord::Cancelled { committed: 4, .. }));
        assert_eq!(encode_record(&rec).len(), 2 + 32 + 8);
        assert_eq!(active_count(&db), 0);
    }

    #[test]
    fn interrupted_limit_is_rechecked_inside_creating_txn() {
        let (db, _g) = open_db("pj-limit");
        let ids: Vec<OperationId> = (0..3).map(|i| op(&format!("op-{i}"))).collect();
        for id in ids.iter().take(2) {
            let wt = db.begin_write().expect("w");
            record_chunk_progress_in_txn(
                &wt,
                &key("t1", "docs", id),
                &hash("h"),
                1,
                rid(1),
                2,
                None,
                false,
            )
            .expect("p");
            wt.commit().expect("c");
        }
        let wt = db.begin_write().expect("w");
        {
            let mut t = wt.open_table(ROWS).expect("open");
            t.insert(("t1", 9u64), b"x".as_slice()).expect("ins");
        }
        assert!(matches!(
            record_chunk_progress_in_txn(
                &wt,
                &key("t1", "docs", &ids[2]),
                &hash("h"),
                1,
                rid(9),
                2,
                None,
                false
            ),
            Err(PartitionedJobError::InterruptedRecordLimitReached)
        ));
        drop(wt);
        assert_eq!(rows_count(&db), 0);
        assert!(read_job(&db, &key("t1", "docs", &ids[2])).is_none());
        // 別テーブル・別テナントは数えない。
        let wt = db.begin_write().expect("w");
        record_chunk_progress_in_txn(
            &wt,
            &key("t1", "other", &ids[2]),
            &hash("h"),
            1,
            rid(1),
            2,
            None,
            false,
        )
        .expect("other table is independent");
        record_chunk_progress_in_txn(
            &wt,
            &key("t2", "docs", &ids[2]),
            &hash("h"),
            1,
            rid(1),
            2,
            None,
            false,
        )
        .expect("other tenant is independent");
    }

    #[test]
    fn active_index_count_matches_running_records() {
        let (db, _g) = open_db("pj-index");
        let ids: Vec<OperationId> = (0..5).map(|i| op(&format!("op-{i}"))).collect();
        for id in &ids {
            let wt = db.begin_write().expect("w");
            record_chunk_progress_in_txn(
                &wt,
                &key("t1", "docs", id),
                &hash("h"),
                1,
                rid(1),
                100,
                None,
                false,
            )
            .expect("p");
            wt.commit().expect("c");
        }
        let wt = db.begin_write().expect("w");
        complete_in_txn(&wt, &key("t1", "docs", &ids[0]), &hash("h"), 1).expect("complete");
        cancel_in_txn(&wt, &key("t1", "docs", &ids[1])).expect("cancel");
        wt.commit().expect("c");
        assert_eq!(active_count(&db), 3);
        assert_eq!(running_count(&db), 3);
    }

    #[test]
    fn count_interrupted_fails_closed_on_index_record_mismatch() {
        let (db, _g) = open_db("pj-index-mismatch");
        let id = op("op-1");
        let k = key("t1", "docs", &id);
        // 主表に記録が無い索引（余分な索引）。
        let wt = db.begin_write().expect("w");
        {
            let mut a = wt.open_table(PARTITIONED_JOB_ACTIVE_TABLE).expect("a");
            a.insert(k.tuple(), ACTIVE_INDEX_VALUE.as_slice())
                .expect("i");
            wt.open_table(PARTITIONED_JOB_TABLE).expect("j");
        }
        assert!(matches!(
            count_interrupted_in_txn(&wt, "t1", "docs", 100),
            Err(PartitionedJobError::Corrupted(_))
        ));
        drop(wt);
        // 索引値が不明なバージョン。
        let wt = db.begin_write().expect("w");
        record_chunk_progress_in_txn(&wt, &k, &hash("h"), 1, rid(1), 100, None, false).expect("p");
        {
            let mut a = wt.open_table(PARTITIONED_JOB_ACTIVE_TABLE).expect("a");
            a.insert(k.tuple(), [9u8].as_slice()).expect("i");
        }
        assert!(matches!(
            count_interrupted_in_txn(&wt, "t1", "docs", 100),
            Err(PartitionedJobError::Corrupted(_))
        ));
        drop(wt);
        // 索引が指す記録が Running 以外。
        let wt = db.begin_write().expect("w");
        record_chunk_progress_in_txn(&wt, &k, &hash("h"), 1, rid(1), 100, None, false).expect("p");
        write_record(
            &wt,
            &k,
            &JobRecord::Cancelled {
                hash: *hash("h").as_bytes(),
                committed: 1,
            },
        )
        .expect("w");
        assert!(matches!(
            count_interrupted_in_txn(&wt, "t1", "docs", 100),
            Err(PartitionedJobError::Corrupted(_))
        ));
    }

    #[test]
    fn running_update_fails_closed_when_active_index_is_missing() {
        let (db, _g) = open_db("pj-index-missing");
        let id = op("op-1");
        let k = key("t1", "docs", &id);
        let wt = db.begin_write().expect("w");
        record_chunk_progress_in_txn(&wt, &k, &hash("h"), 1, rid(1), 100, None, false).expect("p");
        wt.commit().expect("c");
        let wt = db.begin_write().expect("w");
        {
            let mut a = wt.open_table(PARTITIONED_JOB_ACTIVE_TABLE).expect("a");
            a.remove(k.tuple()).expect("rm");
        }
        assert!(matches!(
            record_chunk_progress_in_txn(&wt, &k, &hash("h"), 1, rid(5), 100, None, false),
            Err(PartitionedJobError::Corrupted(_))
        ));
    }

    /// 固定時刻は作成時に永続化し、以降のチャンクでは同じ値でのみ更新できる（設計 D6・
    /// Issue #1587）。値が変わる更新・固定時刻の有無が変わる更新は `StateConflict`。
    #[test]
    fn fixed_time_is_persisted_at_creation_and_cannot_change() {
        let (db, _g) = open_db("pj-fixed-time");
        let id = op("op-1");
        let k = key("t1", "docs", &id);
        let wt = db.begin_write().expect("w");
        record_chunk_progress_in_txn(&wt, &k, &hash("h"), 1, rid(1), 100, Some(1_000), false)
            .expect("create");
        wt.commit().expect("c");
        assert!(matches!(
            read_job(&db, &k),
            Some(JobRecord::Running {
                fixed_time: Some(1_000),
                ..
            })
        ));
        for bad in [Some(2_000), None] {
            let wt = db.begin_write().expect("w");
            assert!(matches!(
                record_chunk_progress_in_txn(&wt, &k, &hash("h"), 1, rid(5), 100, bad, false),
                Err(PartitionedJobError::StateConflict)
            ));
        }
        let wt = db.begin_write().expect("w");
        record_chunk_progress_in_txn(&wt, &k, &hash("h"), 1, rid(5), 100, Some(1_000), false)
            .expect("update");
        wt.commit().expect("c");
        assert!(matches!(
            read_job(&db, &k),
            Some(JobRecord::Running {
                cursor,
                processed: 2,
                fixed_time: Some(1_000),
                ..
            }) if cursor == rid(5)
        ));
    }

    #[test]
    fn first_chunk_is_rejected_when_ledger_entry_exists() {
        let (db, _g) = open_db("pj-ledger-first");
        let id = op("op-1");
        let k = key("t1", "docs", &id);
        let wt = db.begin_write().expect("w");
        ledger::record_partitioned_completion_in_txn(&wt, "t1", "docs", &id, &hash("h"), None)
            .expect("ledger");
        wt.commit().expect("c");
        let wt = db.begin_write().expect("w");
        assert!(matches!(
            record_chunk_progress_in_txn(&wt, &k, &hash("h"), 1, rid(1), 100, None, false),
            Err(PartitionedJobError::LedgerConflict(_))
        ));
        assert!(lookup_in_write_txn(&wt, &k).expect("l").is_none());
    }

    #[test]
    fn complete_and_cancel_fail_closed_on_unknown_active_index_version() {
        let (db, _g) = open_db("pj-index-version");
        let id = op("op-1");
        let k = key("t1", "docs", &id);
        for cancel in [false, true] {
            let wt = db.begin_write().expect("w");
            record_chunk_progress_in_txn(&wt, &k, &hash("h"), 1, rid(1), 100, None, false)
                .expect("p");
            {
                let mut a = wt.open_table(PARTITIONED_JOB_ACTIVE_TABLE).expect("a");
                a.insert(k.tuple(), [9u8].as_slice()).expect("i");
            }
            let r = if cancel {
                cancel_in_txn(&wt, &k).map(|_| ())
            } else {
                complete_in_txn(&wt, &k, &hash("h"), 1).map(|_| ())
            };
            assert!(matches!(r, Err(PartitionedJobError::Corrupted(_))));
            drop(wt);
        }
    }

    #[test]
    fn count_interrupted_is_scoped_to_tenant_and_table() {
        let (db, _g) = open_db("pj-scope");
        let id = op("op-1");
        let wt = db.begin_write().expect("w");
        for (t, tb) in [("t1", "docs"), ("t1", "other"), ("t2", "docs")] {
            record_chunk_progress_in_txn(
                &wt,
                &key(t, tb, &id),
                &hash("h"),
                1,
                rid(1),
                100,
                None,
                false,
            )
            .expect("p");
        }
        assert_eq!(
            count_interrupted_in_txn(&wt, "t1", "docs", 100).expect("n"),
            1
        );
        assert_eq!(
            count_interrupted_in_txn(&wt, "t2", "docs", 100).expect("n"),
            1
        );
        assert_eq!(
            count_interrupted_in_txn(&wt, "t3", "docs", 100).expect("n"),
            0
        );
    }

    #[test]
    fn other_tenant_lookup_is_indistinguishable_from_absent() {
        let (db, _g) = open_db("pj-tenant");
        let id = op("op-1");
        let wt = db.begin_write().expect("w");
        record_chunk_progress_in_txn(
            &wt,
            &key("t1", "docs", &id),
            &hash("h"),
            1,
            rid(1),
            100,
            None,
            false,
        )
        .expect("p");
        wt.commit().expect("c");
        assert!(read_job(&db, &key("t1", "docs", &id)).is_some());
        assert_eq!(read_job(&db, &key("t2", "docs", &id)), None);
        assert_eq!(read_job(&db, &key("t1", "docs2", &id)), None);
    }

    // --- 再送判定・状態導出 -------------------------------------------------

    #[test]
    fn try_register_with_limits_enforces_tenant_and_total_atomically() {
        let reg = Arc::new(JobRegistry::default());
        let (a, b, c) = (op("a"), op("b"), op("c"));
        let g1 = reg
            .try_register_with_limits(&key("t1", "docs", &a), 1, 2)
            .expect("first");
        // 同じキーは AlreadyRunning（上限判定より先）。
        assert!(matches!(
            reg.try_register_with_limits(&key("t1", "docs", &a), 1, 2),
            Err(PartitionedJobError::AlreadyRunning)
        ));
        // テナント単位の上限（1）。
        assert!(matches!(
            reg.try_register_with_limits(&key("t1", "docs", &b), 1, 2),
            Err(PartitionedJobError::ConcurrencyLimitReached)
        ));
        // 別テナントは通る。全体の上限（2）に達する。
        let _g2 = reg
            .try_register_with_limits(&key("t2", "docs", &b), 1, 2)
            .expect("other tenant");
        assert!(matches!(
            reg.try_register_with_limits(&key("t3", "docs", &c), 1, 2),
            Err(PartitionedJobError::ConcurrencyLimitReached)
        ));
        drop(g1);
        let _g3 = reg
            .try_register_with_limits(&key("t3", "docs", &c), 1, 2)
            .expect("after release");
    }

    #[test]
    fn try_register_with_limits_lets_only_one_of_racing_threads_win() {
        let reg = Arc::new(JobRegistry::default());
        let wins = std::sync::atomic::AtomicUsize::new(0);
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|s| {
            for i in 0..8 {
                let (reg, wins, barrier) = (&reg, &wins, &barrier);
                s.spawn(move || {
                    let id = op(&format!("op-{i}"));
                    barrier.wait();
                    let g = reg.try_register_with_limits(&key("t1", "docs", &id), 1, 8);
                    if let Ok(g) = g {
                        wins.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        // 他スレッドの判定が終わるまで保持する。
                        std::thread::sleep(std::time::Duration::from_millis(100));
                        drop(g);
                    }
                });
            }
        });
        assert_eq!(wins.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn classify_resend_covers_every_branch() {
        let h = hash("h");
        let other = hash("o");
        let running = JobRecord::Running {
            trigger_effects: false,
            hash: *h.as_bytes(),
            cursor: rid(5),
            processed: 2,
            fixed_time: None,
        };
        let cancelled = JobRecord::Cancelled {
            hash: *h.as_bytes(),
            committed: 2,
        };
        let completed = JobRecord::Completed {
            hash: *h.as_bytes(),
            total: 2,
        };
        assert_eq!(
            classify_resend(None, &h, false, false, PolicyAriths::None),
            ResendDecision::Fresh
        );
        assert_eq!(
            classify_resend(Some(&running), &h, true, false, PolicyAriths::None),
            ResendDecision::AlreadyRunning
        );
        assert_eq!(
            classify_resend(Some(&running), &h, false, false, PolicyAriths::None),
            ResendDecision::Resume {
                trigger_effects: false,
                cursor: rid(5),
                processed: 2,
                fixed_time: None,
                policy_ariths: PolicyAriths::Float,
            }
        );
        assert_eq!(
            classify_resend(Some(&running), &other, false, false, PolicyAriths::None),
            ResendDecision::ContentMismatch
        );
        assert_eq!(
            classify_resend(Some(&cancelled), &h, false, false, PolicyAriths::None),
            ResendDecision::Cancelled { committed: 2 }
        );
        assert_eq!(
            classify_resend(Some(&cancelled), &other, false, false, PolicyAriths::None),
            ResendDecision::ContentMismatch
        );
        assert_eq!(
            classify_resend(Some(&completed), &h, false, false, PolicyAriths::None),
            ResendDecision::Duplicate
        );
        assert_eq!(
            classify_resend(Some(&completed), &other, false, false, PolicyAriths::None),
            ResendDecision::ContentMismatch
        );
    }

    #[test]
    fn derive_status_uses_registry_for_running_records() {
        let running = JobRecord::Running {
            trigger_effects: false,
            hash: [0; 32],
            cursor: rid(5),
            processed: 2,
            fixed_time: None,
        };
        assert_eq!(
            derive_status(Some(&running), true),
            Some(JobStatus::Running { processed: 2 })
        );
        assert_eq!(
            derive_status(Some(&running), false),
            Some(JobStatus::Interrupted {
                processed: 2,
                cursor: rid(5)
            })
        );
        assert_eq!(
            derive_status(None, true),
            Some(JobStatus::Running { processed: 0 })
        );
        assert_eq!(derive_status(None, false), None);
    }

    #[test]
    fn persisted_running_is_reported_interrupted_after_reopen() {
        let path = unique_db_path("pj-reopen");
        let _g = CleanupGuard(path.clone());
        let id = op("op-1");
        {
            let db = redb::Database::create(&path).expect("create");
            let wt = db.begin_write().expect("w");
            record_chunk_progress_in_txn(
                &wt,
                &key("t1", "docs", &id),
                &hash("h"),
                2,
                rid(6),
                10,
                None,
                false,
            )
            .expect("p");
            wt.commit().expect("c");
        }
        let db = redb::Database::create(&path).expect("reopen");
        let registry = Arc::new(JobRegistry::default());
        let k = key("t1", "docs", &id);
        let rec = read_job(&db, &k).expect("record");
        assert_eq!(
            derive_status(Some(&rec), registry.is_registered(&k)),
            Some(JobStatus::Interrupted {
                processed: 2,
                cursor: rid(6)
            })
        );
        // 自動では何も書かれない（記録は Running のまま）。
        assert!(matches!(read_job(&db, &k), Some(JobRecord::Running { .. })));
    }

    // --- 登録簿 -------------------------------------------------------------

    #[test]
    fn registry_rejects_duplicate_registration() {
        let reg = Arc::new(JobRegistry::default());
        let id = op("op-1");
        let k = key("t1", "docs", &id);
        let _guard = reg.try_register(&k).expect("first");
        assert!(matches!(
            reg.try_register(&k),
            Err(PartitionedJobError::AlreadyRunning)
        ));
        assert!(reg.is_registered(&k));
        assert_eq!(reg.count_for_tenant("t1"), 1);
        assert_eq!(reg.count_for_tenant("t2"), 0);
        assert_eq!(reg.total(), 1);
        // 別テナントの同名は独立。
        let k2 = key("t2", "docs", &id);
        let _g2 = reg.try_register(&k2).expect("other tenant");
    }

    #[test]
    fn registry_guard_unregisters_on_drop() {
        let reg = Arc::new(JobRegistry::default());
        let id = op("op-1");
        let k = key("t1", "docs", &id);
        let guard = reg.try_register(&k).expect("first");
        assert!(!guard.cancel_requested());
        assert!(reg.request_cancel(&k));
        assert!(guard.cancel_requested());
        drop(guard);
        assert!(!reg.is_registered(&k));
        assert!(!reg.request_cancel(&k));
        let _again = reg.try_register(&k).expect("re-register after drop");
    }

    #[test]
    fn registry_guard_unregisters_on_panic() {
        let reg = Arc::new(JobRegistry::default());
        let id = op("op-1");
        let k = key("t1", "docs", &id);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = reg.try_register(&k).expect("register");
            panic!("simulated executor panic");
        }));
        assert!(r.is_err());
        assert!(!reg.is_registered(&k));
    }

    // --- DROP TABLE ---------------------------------------------------------

    #[test]
    fn drop_table_removes_job_records_for_all_tenants_and_keeps_other_tables() {
        let (db, _g) = open_db("pj-drop");
        let id = op("op-1");
        let wt = db.begin_write().expect("w");
        for (t, tb) in [("t1", "docs"), ("t2", "docs"), ("t1", "keep")] {
            record_chunk_progress_in_txn(
                &wt,
                &key(t, tb, &id),
                &hash("h"),
                1,
                rid(1),
                100,
                None,
                false,
            )
            .expect("p");
        }
        wt.commit().expect("c");
        let wt = db.begin_write().expect("w");
        delete_table_in_txn(&wt, "docs").expect("purge");
        wt.commit().expect("c");
        assert_eq!(read_job(&db, &key("t1", "docs", &id)), None);
        assert_eq!(read_job(&db, &key("t2", "docs", &id)), None);
        assert!(read_job(&db, &key("t1", "keep", &id)).is_some());
        assert_eq!(active_count(&db), 1);
    }

    #[test]
    fn delete_table_does_not_create_job_tables() {
        let (db, _g) = open_db("pj-drop-noop");
        let wt = db.begin_write().expect("w");
        delete_table_in_txn(&wt, "docs").expect("noop");
        let names: Vec<String> = wt
            .list_tables()
            .expect("list")
            .map(|h| h.name().to_string())
            .collect();
        assert!(names.is_empty());
    }

    // --- 台帳との接続 -------------------------------------------------------

    fn seed_running(db: &redb::Database, id: &OperationId) {
        let wt = db.begin_write().expect("w");
        record_chunk_progress_in_txn(
            &wt,
            &key("t1", "docs", id),
            &hash("job"),
            1,
            rid(1),
            10,
            None,
            false,
        )
        .expect("p");
        wt.commit().expect("c");
    }

    #[test]
    fn normal_record_rejects_operation_id_of_running_and_cancelled_job() {
        let (db, _g) = open_db("pj-ledger-reject");
        let id = op("op-1");
        seed_running(&db, &id);
        for round in 0..2 {
            let wt = db.begin_write().expect("w");
            let r =
                ledger::record_in_txn(&wt, "t1", "docs", LedgerWrite::Record(&id), &hash("normal"));
            assert!(matches!(r, Err(LedgerRecordError::ContentMismatch)));
            // 台帳エントリは残らない。
            drop(wt);
            let rt = db.begin_read().expect("r");
            assert!(!ledger::contains_in_read_txn(&rt, "t1", "docs", &id).expect("c"));
            if round == 0 {
                let wt = db.begin_write().expect("w");
                cancel_in_txn(&wt, &key("t1", "docs", &id)).expect("cancel");
                wt.commit().expect("c");
            }
        }
        // 別 operation_id・別テーブルは通る。
        let wt = db.begin_write().expect("w");
        let other = op("op-2");
        ledger::record_in_txn(&wt, "t1", "docs", LedgerWrite::Record(&other), &hash("n"))
            .expect("other id");
        ledger::record_in_txn(&wt, "t1", "other", LedgerWrite::Record(&id), &hash("n"))
            .expect("other table");
        ledger::record_in_txn(&wt, "t2", "docs", LedgerWrite::Record(&id), &hash("n"))
            .expect("other tenant");
    }

    #[test]
    fn normal_record_against_completed_job_is_content_mismatch_via_ledger() {
        let (db, _g) = open_db("pj-ledger-completed");
        let id = op("op-1");
        let wt = db.begin_write().expect("w");
        complete_in_txn(&wt, &key("t1", "docs", &id), &hash("job"), 0).expect("complete");
        wt.commit().expect("c");
        let wt = db.begin_write().expect("w");
        let r = ledger::record_in_txn(&wt, "t1", "docs", LedgerWrite::Record(&id), &hash("normal"));
        assert!(matches!(r, Err(LedgerRecordError::ContentMismatch)));
    }

    #[test]
    fn completed_job_without_ledger_entry_is_corrupted() {
        let (db, _g) = open_db("pj-ledger-corrupt");
        let id = op("op-1");
        let wt = db.begin_write().expect("w");
        write_record(
            &wt,
            &key("t1", "docs", &id),
            &JobRecord::Completed {
                hash: [0; 32],
                total: 1,
            },
        )
        .expect("seed");
        wt.commit().expect("c");
        let wt = db.begin_write().expect("w");
        let r = ledger::record_in_txn(&wt, "t1", "docs", LedgerWrite::Record(&id), &hash("n"));
        assert!(matches!(r, Err(LedgerRecordError::Corrupted(_))));
    }

    #[test]
    fn disabled_ledger_does_not_create_job_table() {
        let (db, _g) = open_db("pj-ledger-disabled");
        let wt = db.begin_write().expect("w");
        let out = ledger::record_in_txn(&wt, "t1", "docs", LedgerWrite::Disabled, &hash("n"))
            .expect("skip");
        assert_eq!(out, ledger::RecordOutcome::Skipped);
        let names: Vec<String> = wt
            .list_tables()
            .expect("list")
            .map(|h| h.name().to_string())
            .collect();
        assert!(!names.iter().any(|n| n == PARTITIONED_JOB_TABLE.name()));
    }

    #[test]
    fn ledger_lookup_in_write_txn_reports_presence() {
        let (db, _g) = open_db("pj-ledger-lookup");
        let id = op("op-1");
        let wt = db.begin_write().expect("w");
        assert!(!ledger::lookup_in_write_txn(&wt, "t1", "docs", &id).expect("l"));
        ledger::record_in_txn(&wt, "t1", "docs", LedgerWrite::Record(&id), &hash("n")).expect("r");
        assert!(ledger::lookup_in_write_txn(&wt, "t1", "docs", &id).expect("l"));
        assert!(!ledger::lookup_in_write_txn(&wt, "t2", "docs", &id).expect("l"));
    }

    // --- RENAME TABLE -------------------------------------------------------

    #[test]
    fn rename_table_moves_job_records_and_active_index() {
        let (db, _g) = open_db("pj-rename");
        let id = op("op-1");
        let wt = db.begin_write().expect("w");
        for (t, tb) in [("t1", "docs"), ("t2", "docs"), ("t1", "keep")] {
            record_chunk_progress_in_txn(
                &wt,
                &key(t, tb, &id),
                &hash("h"),
                1,
                rid(1),
                100,
                None,
                false,
            )
            .expect("p");
        }
        wt.commit().expect("c");
        let wt = db.begin_write().expect("w");
        rename_table_in_txn(&wt, "docs", "docs2").expect("rename");
        wt.commit().expect("c");
        assert_eq!(read_job(&db, &key("t1", "docs", &id)), None);
        assert!(read_job(&db, &key("t1", "docs2", &id)).is_some());
        assert!(read_job(&db, &key("t2", "docs2", &id)).is_some());
        assert!(read_job(&db, &key("t1", "keep", &id)).is_some());
        // active 索引も同数のまま移る（不変条件: active 索引 ⇔ Running）。
        assert_eq!(active_count(&db), 3);
    }

    #[test]
    fn rename_table_does_not_create_job_tables() {
        let (db, _g) = open_db("pj-rename-noop");
        let wt = db.begin_write().expect("w");
        rename_table_in_txn(&wt, "docs", "docs2").expect("noop");
        assert_eq!(wt.list_tables().expect("list").count(), 0);
    }

    /// 改名の掃除・移送の走査（Issue #3552）の確認点が、それぞれ名前付きで発火し、txn を破棄すれば何も
    /// 変わらない。確認点を消す・付け替えると、発火した名前が変わって落ちる。
    #[test]
    fn interruptible_job_scans_fire_their_named_sites() {
        use crate::interrupt::{install_fire_at_nth_check, take_site_log};
        let (db, _g) = open_db("pj-interrupt-sites");
        let id = op("op-1");
        let wt = db.begin_write().expect("w");
        for (t, tb) in [("t1", "docs"), ("t2", "docs2")] {
            record_chunk_progress_in_txn(
                &wt,
                &key(t, tb, &id),
                &hash("h"),
                1,
                rid(1),
                100,
                None,
                false,
            )
            .expect("p");
        }
        wt.commit().expect("c");
        type Run = fn(
            &redb::WriteTransaction,
        )
            -> Result<(), Result<StorageError, crate::interrupt::InterruptReason>>;
        let cases: [(&str, Run); 4] = [
            ("table_listing_job", |wt| {
                delete_table_in_txn_interruptible(wt, "docs2")
            }),
            ("table_listing_job", |wt| {
                rename_table_in_txn_interruptible(wt, "docs", "docs3")
            }),
            ("job_scan_2", |wt| {
                delete_table_in_txn_interruptible(wt, "docs2")
            }),
            ("job_scan_1", |wt| {
                rename_table_in_txn_interruptible(wt, "docs", "docs3")
            }),
        ];
        for (site, run) in cases {
            // 発火させない実行で、その確認点が初めて通過する位置を求める（列挙の確認点が先に通るため、
            // 最初の通過とは限らない）。
            let wt = db.begin_write().expect("w");
            let _ = take_site_log();
            let g = install_fire_at_nth_check(u32::MAX);
            run(&wt).expect("calibration run");
            drop(g);
            let nth = take_site_log()
                .iter()
                .position(|rec| rec.0 == site)
                .unwrap_or_else(|| panic!("{site} was never passed"));
            drop(wt);
            let wt = db.begin_write().expect("w");
            let _ = take_site_log();
            let g = install_fire_at_nth_check(u32::try_from(nth).expect("small"));
            let r = run(&wt);
            drop(g);
            assert!(matches!(r, Err(Err(_))), "{site}: {r:?}");
            let fired: Vec<&str> = take_site_log()
                .iter()
                .filter(|rec| rec.3)
                .map(|rec| rec.0)
                .collect();
            assert_eq!(fired.first().copied(), Some(site), "{fired:?}");
            drop(wt);
            // 破棄したので、記録は元の表名のまま。
            assert!(read_job(&db, &key("t1", "docs", &id)).is_some());
            assert!(read_job(&db, &key("t2", "docs2", &id)).is_some());
        }
    }

    /// 書き戻し側のループ（`job_write_1`・`job_write_2`）の確認点が、読み取り側とは別に名前付きで発火する。
    /// 通過位置は、発火させない実行の通過列から求める。txn を破棄すれば何も変わらない。
    #[test]
    fn interruptible_job_write_back_fires_its_named_sites() {
        use crate::interrupt::{install_fire_at_nth_check, take_site_log};
        let (db, _g) = open_db("pj-interrupt-write-sites");
        let id = op("op-1");
        let wt = db.begin_write().expect("w");
        for (t, tb) in [("t1", "docs"), ("t2", "docs2")] {
            record_chunk_progress_in_txn(
                &wt,
                &key(t, tb, &id),
                &hash("h"),
                1,
                rid(1),
                100,
                None,
                false,
            )
            .expect("p");
        }
        wt.commit().expect("c");
        type Run = fn(
            &redb::WriteTransaction,
        )
            -> Result<(), Result<StorageError, crate::interrupt::InterruptReason>>;
        let cases: [(&str, Run); 2] = [
            ("job_write_2", |wt| {
                delete_table_in_txn_interruptible(wt, "docs2")
            }),
            ("job_write_1", |wt| {
                rename_table_in_txn_interruptible(wt, "docs", "docs3")
            }),
        ];
        for (site, run) in cases {
            let wt = db.begin_write().expect("w");
            let _ = take_site_log();
            let g = install_fire_at_nth_check(u32::MAX);
            run(&wt).expect("calibration run");
            drop(g);
            let nth = take_site_log()
                .iter()
                .position(|rec| rec.0 == site)
                .unwrap_or_else(|| panic!("{site} was never passed"));
            drop(wt);
            let wt = db.begin_write().expect("w");
            let _ = take_site_log();
            let g = install_fire_at_nth_check(u32::try_from(nth).expect("small"));
            let r = run(&wt);
            drop(g);
            assert!(matches!(r, Err(Err(_))), "{site}: {r:?}");
            let fired: Vec<&str> = take_site_log()
                .iter()
                .filter(|rec| rec.3)
                .map(|rec| rec.0)
                .collect();
            assert_eq!(fired.first().copied(), Some(site), "{fired:?}");
            drop(wt);
            assert!(read_job(&db, &key("t1", "docs", &id)).is_some());
            assert!(read_job(&db, &key("t2", "docs2", &id)).is_some());
        }
    }
}
