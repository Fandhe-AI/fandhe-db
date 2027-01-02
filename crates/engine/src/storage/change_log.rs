//! 永続変更ログ（増分バックアップ・PITR の土台。RECOVER-14。設計は
//! `docs/design/change-log-pitr.md` の D1・D2・D3・D5・D8）。
//!
//! # 役割と責務境界
//!
//! - 書き込み側の表ハンドルのラッパ [`CapturingTable`] と表単位の [`delete_table`]・[`rename_table`]
//!   が、書き込んだキーと表のライフサイクルを capture frame（[`CaptureFrame`]）へ積む
//! - [`CaptureSession`] は `GatedWriteTxn` が寿命を結び付けて持ち、commit 境界の prepare 段へ
//!   **明示的に渡される**。prepare は frame の after-image を読み、1 commit = 1 レコードを
//!   同じ redb トランザクションの `change_log` 表へ追記する（commit と原子的）
//! - 無効時（[`ChangeLogState`] が `Storage` に無い）は frame・session を確保しない
//!
//! 書き込み側の表操作は [`CaptureWriteTxn`] の `*_logged` を経由する。`redb::WriteTransaction` の
//! `open_table`・`delete_table`・`rename_table`・`open_multimap_table` の直呼びは `clippy.toml`
//! （`disallowed-methods`）で禁止する（D1 の層 1）。素の open を許すのは本ファイル（捕捉つき
//! ハンドルの本体と、記録範囲の例外である本体表・メタ表）と `storage::read_source` だけ。commit 前の
//! 検査（D1 の層 2）は [`CaptureSession::prepare`] の `verify_footprint` が行う。層 3 は [`oracle`]
//! （`cfg(test)` と feature `change-log-oracle` の下だけ。場面集は `oracle_tests`）。
//!
//! 有効化の入口は `Storage::enable_change_log`。一度有効にした DB は、有効にしない起動からの書き込みを
//! `54000` で拒否し、再有効化では記録の連続性を検査する（D8・D11）。アーカイブと保持は [`archive`]、
//! レプリカ側の適用は [`replica_apply`]、同期レプリケーションは [`sync_commit`]。未使用項目の警告は
//! 後続（復元）が使う項目のため抑止している。
//!
//! # 記録範囲の例外
//!
//! [`CHANGE_LOG_TABLE_NAME`] 自身と [`CHANGE_LOG_META_TABLE_NAME`] は記録対象外で、SQL・カタログから
//! 名前解決されない（利用者の表は `user_rows/{表名}` 等の接頭辞つきのため衝突しない。構造テストで固定）。
//!
//! # 資源上限と fail-closed
//!
//! frame のキー数・バイト数、レコードのペイロードには上限（[`CaptureLimits`]）を置き、超過・ロック汚染・
//! 未知の型の表・multimap 表は commit 前に `StorageError::CommitFootprintUnrecordable` で拒否する
//! （durable な書き込みは発生しない）。エラー文言には表名・件数・LSN を含めない。

#![allow(dead_code)]

use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Deref;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use redb::{
    Key, MutInPlaceValue, ReadableTable, ReadableTableMetadata, TableDefinition, TableHandle, Value,
};

pub(crate) mod archive;
pub(crate) mod backlog;
pub(crate) mod disable;
pub(crate) mod fork;
pub(crate) mod incremental;
#[cfg(any(test, feature = "change-log-oracle"))]
pub(crate) mod oracle;
#[cfg(test)]
mod oracle_tests;
pub(crate) mod pitr;
pub(crate) mod promote;
pub(crate) mod replica_apply;
pub(crate) mod replica_base;
pub(crate) mod stream;
pub(crate) mod sync_commit;

use super::table_image::{self, AfterImage, Meter, ReadMode, ReadOutcome};
use super::{Result, StorageError, GENERATION_KEY, GENERATION_TABLE};

/// 変更ログの本体表の redb 名。キーは LSN（`storage_generation` の値）、値は [`encode_record`] の出力。
pub(crate) const CHANGE_LOG_TABLE_NAME: &str = "change_log";
/// DB 識別子・timeline・有効化時の世代・アーカイブ水位（`archive`）を持つ表の redb 名。
pub(crate) const CHANGE_LOG_META_TABLE_NAME: &str = "change_log_meta";

const CHANGE_LOG_TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new(CHANGE_LOG_TABLE_NAME);
const META_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new(CHANGE_LOG_META_TABLE_NAME);
const META_KEY_DB_ID: &str = "db_id";
const META_KEY_TIMELINE: &str = "timeline";
/// 変更ログを初めて有効にした時点の `storage_generation`。これ以前の変更は記録されない（D8）。
/// 再有効化時の連続性検査（最後のレコードの LSN か本値が現在の世代と一致するか）の起点になる。
const META_KEY_BASE_GENERATION: &str = "base_generation";
/// アーカイブ済み水位（LSN の u64 LE）。この LSN 以下のレコードは外部セグメントへ書き出し済みで、
/// 刈り込みの対象になりうる（D6）。無ければ `base_generation` を水位とみなす（まだ何も書き出していない）。
/// 保守 commit だけが更新する。再有効化の連続性検査（[`verify_continuity`]）は、レコードを刈り込んだ後も
/// 最後の LSN を保てるよう、本値を参照する。
const META_KEY_ARCHIVED_LSN: &str = "archived_lsn";

/// timeline の初期値。復元のたびに `max(復元の世代, 旧 timeline + 1)` へ分岐する（Issue #3100・[`fork`]）。
pub(crate) const INITIAL_TIMELINE: u64 = 1;
/// DB 識別子のバイト数。
pub(crate) const DB_ID_LEN: usize = 16;

/// レコードの形式版数。未知の版数はデコードで拒否する。
pub(crate) const RECORD_FORMAT_VERSION: u16 = 1;
/// ストレージ形式の版数（`Storage::open` の移行などで redb の中身の形が変わったときに上げる。
/// 版数が一致しないレコードの再生は fail-closed とする。D2）。
pub(crate) const STORAGE_FORMAT_VERSION: u32 = 1;
const RECORD_MAGIC: [u8; 4] = *b"FCLR";
const CHECKSUM_LEN: usize = 32;
/// マジック 4 + 形式版数 2 + DB 識別子 16 + timeline 8 + LSN 8 + prev LSN 8 + 時刻 8 +
/// ストレージ版数 4 + ペイロード長 4。
const HEADER_LEN: usize = 4 + 2 + DB_ID_LEN + 8 + 8 + 8 + 8 + 4 + 4;

/// 変更ログが記録対象から外す redb 表か（本体表・メタ表と復元の世代の表。D3 の記録範囲の例外）。
pub(crate) fn is_excluded_table(name: &str) -> bool {
    name == CHANGE_LOG_TABLE_NAME
        || name == CHANGE_LOG_META_TABLE_NAME
        // 復元の世代番号の表は復元の完了点の保守 commit だけが書く。記録・再生の対象にせず、
        // 増分・PITR のレコードから書き換え・削除させない（RECOVER-17・Issue #2448）。
        || name == super::restore_generation::RESTORE_GENERATION_TABLE_NAME
        // OID の払い出しの印と下限の表も同じ。適用が印を消すと fail-open になる（Issue #4382）。
        // 下限の値だけは別表 `oid_floor_carried` で運ぶ（Issue #4460）。
        || name == crate::catalog::oid_floor::OID_FLOOR_STATE_NAME
}

// ---------------------------------------------------------------------------
// 拒否の原因（運用者向けの分類）
// ---------------------------------------------------------------------------

/// commit 前拒否の原因。クライアントへ返すエラーは常に `StorageError::CommitFootprintUnrecordable`
/// （`wire_code` は `54000`）に固定し、運用者が原因を区別できるよう、固定文言を stderr へ 1 行出す。
/// 文言に表名・テナント ID・件数・LSN を含めない。同じ秒内の重複は出さない（利用者の連続した
/// 拒否でログを溢れさせない）。専用の `StorageError` の variant を足さない理由は設計書の D11 を参照。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unrecordable {
    /// frame のキー数・バイト数・イベント数の上限超過、ロック汚染、公開表の満杯。
    FrameLimit,
    /// multimap 表が存在する（記録できない型）。
    Multimap,
    /// 層 2 の検査で捕捉を通らない書き込み・表操作を検出した。
    Uncaptured,
    /// after-image を読めない（未知の型の表・読み取り失敗・ペイロード上限超過）。
    AfterImage,
    /// レコードがペイロード・要素数の上限を超える、または符号化できない。
    Record,
    /// 世代の算術・時計の取得に失敗した。
    Clock,
    /// 変更ログを有効にしていない起動が、有効化済みの DB へ書こうとした。
    DisabledOnEnabledDb,
    /// 未アーカイブの変更ログ量が上限に達している（Issue #3091。アーカイブが進めば再開する）。
    UnarchivedLimit,
}

impl Unrecordable {
    fn text(self) -> &'static str {
        match self {
            Self::FrameLimit => "capture limit exceeded (keys, events or table registry)",
            Self::Multimap => "multimap tables cannot be recorded",
            Self::Uncaptured => "a write or table operation bypassed the capture wrappers",
            Self::AfterImage => "after-image unreadable or over the payload limit",
            Self::Record => "record exceeds the payload or element limit",
            Self::Clock => "generation arithmetic or clock failure",
            Self::DisabledOnEnabledDb => {
                "this database has a change log but it is not enabled for this process"
            }
            Self::UnarchivedLimit => {
                "unarchived change log is at its limit; writes resume once the archive catches up"
            }
        }
    }

    /// 原因を stderr へ（同じ秒に 1 回まで）出して、クライアントへ返すエラーを作る。大きさの上限なら、文の中の
    /// 一意キー索引の作り直しを文の外へ回す（Issue #4661）。
    pub(crate) fn refuse(self) -> StorageError {
        // 抑止は原因ごと（ある原因の連続拒否で、別の原因の最初の 1 行が隠れない）。
        const CAUSES: usize = 8;
        static LAST_LOG_SECS: [std::sync::atomic::AtomicU64; CAUSES] =
            [const { std::sync::atomic::AtomicU64::new(0) }; CAUSES];
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let slot = LAST_LOG_SECS.get(self as usize);
        if slot.is_none_or(|l| l.swap(now, Ordering::Relaxed) != now) {
            crate::log_stderr!("engine: change log: commit refused: {}", self.text());
        }
        if matches!(self, Self::FrameLimit | Self::AfterImage | Self::Record) {
            crate::constraint::rebuild::note_commit_refused();
            crate::index_build::note_size_refusal();
        }
        StorageError::CommitFootprintUnrecordable
    }
}

// ---------------------------------------------------------------------------
// 資源上限
// ---------------------------------------------------------------------------

/// 捕捉の資源上限（実装既定値。spec 由来ではない）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CaptureLimits {
    /// 1 commit の frame に積むキーの個数の上限。
    pub(crate) max_keys: usize,
    /// 1 commit の frame に積むキーのバイト数の合計の上限。
    pub(crate) max_key_bytes: usize,
    /// 1 commit の表イベント（DROP・rename）の個数の上限。
    pub(crate) max_events: usize,
    /// レコードのペイロード（after-image の合計）のバイト数の上限。デコードの上限も兼ねる。
    pub(crate) max_payload_bytes: usize,
    /// レコード 1 件の要素数（[`element_count`]）の上限。デコーダの予算と同じ数え方で、既定は
    /// [`MAX_DECODE_ELEMENTS`]。生成側で超えるレコードを commit 前に拒否し、永続化したレコードを
    /// 自分のデコーダが拒否する事態を防ぐ。
    pub(crate) max_record_elements: usize,
}

impl Default for CaptureLimits {
    fn default() -> Self {
        Self {
            max_keys: 4 * 1024 * 1024,
            max_key_bytes: 128 * 1024 * 1024,
            max_events: 65_536,
            max_payload_bytes: 256 * 1024 * 1024,
            max_record_elements: MAX_DECODE_ELEMENTS,
        }
    }
}

// ---------------------------------------------------------------------------
// レコード形式（D3）
// ---------------------------------------------------------------------------

/// レコードのヘッダ（チェックサムとペイロード長はエンコード時に計算する）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RecordHeader {
    pub(crate) db_id: [u8; DB_ID_LEN],
    pub(crate) timeline: u64,
    /// この commit の番号（`storage_generation` の値 `G_c`）。
    pub(crate) lsn: u64,
    /// 直前の commit 番号（`lsn - 1`）。再生側が `prev == 現在の storage_generation` を検査する。
    pub(crate) prev_lsn: u64,
    /// commit 時刻（壁時計 UTC マイクロ秒）。
    pub(crate) commit_time_us: i64,
    pub(crate) storage_format: u32,
}

/// 1 つの表の after-image（`table_image::SHAPES` の番号つき）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TableChange {
    pub(crate) name: String,
    pub(crate) shape: u32,
    pub(crate) upserts: Vec<(Vec<u8>, Vec<u8>)>,
    pub(crate) removes: Vec<Vec<u8>>,
}

/// レコード本体。`dropped` の削除 → `created` の作成 → `tables` の upsert／remove の順で
/// 適用する（`table_image::apply` と同じ順序）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RecordBody {
    pub(crate) dropped: Vec<String>,
    pub(crate) created: Vec<(String, u32)>,
    pub(crate) tables: Vec<TableChange>,
}

/// デコード済みの 1 レコード。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChangeRecord {
    pub(crate) header: RecordHeader,
    pub(crate) body: RecordBody,
}

/// エンコードの失敗（ペイロードが上限超過・長さが `u32` に収まらない）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EncodeError;

/// デコードの失敗。入力（セグメントファイル等）は untrusted として扱う。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DecodeError {
    /// 長さが足りない・余りがある。
    Truncated,
    BadMagic,
    UnsupportedVersion,
    /// ペイロード長が上限を超える。
    TooLarge,
    ChecksumMismatch,
    /// 文字列が UTF-8 でない・入れ子の長さが不整合など。
    Malformed,
}

fn put_u32(out: &mut Vec<u8>, n: usize) -> std::result::Result<(), EncodeError> {
    let n = u32::try_from(n).map_err(|_| EncodeError)?;
    out.extend_from_slice(&n.to_le_bytes());
    Ok(())
}

fn put_bytes(out: &mut Vec<u8>, b: &[u8]) -> std::result::Result<(), EncodeError> {
    put_u32(out, b.len())?;
    out.extend_from_slice(b);
    Ok(())
}

/// 符号化後のバイト数の計算（エンコーダ [`encode_payload`] と共有する唯一の定義）。長さ・件数・shape は
/// 4 バイト（`put_u32`）、可変長の列は 4 バイトの長さ + 内容（`put_bytes`）。記録の組み立て段（`build_body`）が
/// 表現の候補を選ぶとき、`Meter` の生バイトではなく、この符号化後の大きさでペイロード上限への収まりを判定する。
const U32_LEN: usize = std::mem::size_of::<u32>();

/// 長さ前置きつきバイト列（`put_bytes`）の符号化後の大きさ。
fn bytes_len(n: usize) -> usize {
    U32_LEN.saturating_add(n)
}

/// ペイロードの固定費（`dropped`・`created`・`tables` の件数）。
const PAYLOAD_FIXED_LEN: usize = 3 * U32_LEN;

/// `dropped` の 1 件分。
fn dropped_entry_len(name: &str) -> usize {
    bytes_len(name.len())
}

/// `created` の 1 件分（表名と shape）。
fn created_entry_len(name: &str) -> usize {
    bytes_len(name.len()).saturating_add(U32_LEN)
}

/// 書いたキー 1 件に足される長さの欄（キーと値）。
const UPSERT_OVERHEAD: usize = 2 * U32_LEN;
/// 消したキー 1 件に足される長さの欄。
const REMOVE_OVERHEAD: usize = U32_LEN;

/// `tables` の 1 件分（表名・shape・upsert と remove の件数と中身）。
fn table_change_len(t: &TableChange) -> usize {
    let mut n = bytes_len(t.name.len())
        .saturating_add(U32_LEN)
        .saturating_add(U32_LEN);
    for (k, v) in &t.upserts {
        n = n
            .saturating_add(UPSERT_OVERHEAD)
            .saturating_add(k.len())
            .saturating_add(v.len());
    }
    n = n.saturating_add(U32_LEN);
    for k in &t.removes {
        n = n.saturating_add(REMOVE_OVERHEAD).saturating_add(k.len());
    }
    n
}

/// ペイロード全体の符号化後の大きさ。
fn payload_len(body: &RecordBody) -> usize {
    let mut n = PAYLOAD_FIXED_LEN;
    for d in &body.dropped {
        n = n.saturating_add(dropped_entry_len(d));
    }
    for (c, _) in &body.created {
        n = n.saturating_add(created_entry_len(c));
    }
    for t in &body.tables {
        n = n.saturating_add(table_change_len(t));
    }
    n
}

fn encode_payload(body: &RecordBody, max: usize) -> std::result::Result<Vec<u8>, EncodeError> {
    // 共有の大きさ計算で先に弾く（組み立て段の判定と同じ定義。逐次の検査は多層防御として残す）。
    if payload_len(body) > max {
        return Err(EncodeError);
    }
    let mut out = Vec::new();
    put_u32(&mut out, body.dropped.len())?;
    for n in &body.dropped {
        put_bytes(&mut out, n.as_bytes())?;
    }
    put_u32(&mut out, body.created.len())?;
    for (n, shape) in &body.created {
        put_bytes(&mut out, n.as_bytes())?;
        out.extend_from_slice(&shape.to_le_bytes());
    }
    put_u32(&mut out, body.tables.len())?;
    for t in &body.tables {
        put_bytes(&mut out, t.name.as_bytes())?;
        out.extend_from_slice(&t.shape.to_le_bytes());
        put_u32(&mut out, t.upserts.len())?;
        for (k, v) in &t.upserts {
            put_bytes(&mut out, k)?;
            put_bytes(&mut out, v)?;
            if out.len() > max {
                return Err(EncodeError);
            }
        }
        put_u32(&mut out, t.removes.len())?;
        for k in &t.removes {
            put_bytes(&mut out, k)?;
            if out.len() > max {
                return Err(EncodeError);
            }
        }
    }
    if out.len() > max {
        return Err(EncodeError);
    }
    Ok(out)
}

fn checksum(header_bytes: &[u8], payload: &[u8]) -> [u8; CHECKSUM_LEN] {
    let mut h = crate::crypto::sha256::Sha256::new();
    h.update(header_bytes);
    h.update(payload);
    h.finalize()
}

/// レコードを `[ヘッダ | チェックサム | ペイロード]` のバイト列へ符号化する。
/// `max_payload` を超えるペイロードは [`EncodeError`]。
pub(crate) fn encode_record(
    header: &RecordHeader,
    body: &RecordBody,
    max_payload: usize,
) -> std::result::Result<Vec<u8>, EncodeError> {
    encode_record_with(header, body, max_payload, MAX_DECODE_ELEMENTS)
}

/// レコード本体の要素数。デコーダ（[`read_count`]）が予算から引く件数の合計と同じ定義で、
/// 生成側の検査（[`encode_record_with`]）と共有する: 削除表・作成表・変更表の件数と、
/// 変更表ごとの upsert・remove の件数の総和。
pub(crate) fn element_count(body: &RecordBody) -> Option<usize> {
    let mut total = body
        .dropped
        .len()
        .checked_add(body.created.len())?
        .checked_add(body.tables.len())?;
    for t in &body.tables {
        total = total
            .checked_add(t.upserts.len())?
            .checked_add(t.removes.len())?;
    }
    Some(total)
}

/// [`encode_record`] の要素数上限指定版。`max_elements` を超えるレコードは [`EncodeError`]
/// （デコーダが同じ上限で `Malformed` にするレコードを作らない）。
pub(crate) fn encode_record_with(
    header: &RecordHeader,
    body: &RecordBody,
    max_payload: usize,
    max_elements: usize,
) -> std::result::Result<Vec<u8>, EncodeError> {
    if element_count(body).is_none_or(|n| n > max_elements) {
        return Err(EncodeError);
    }
    let payload = encode_payload(body, max_payload)?;
    let payload_len = u32::try_from(payload.len()).map_err(|_| EncodeError)?;
    let mut head = Vec::with_capacity(HEADER_LEN);
    head.extend_from_slice(&RECORD_MAGIC);
    head.extend_from_slice(&RECORD_FORMAT_VERSION.to_le_bytes());
    head.extend_from_slice(&header.db_id);
    head.extend_from_slice(&header.timeline.to_le_bytes());
    head.extend_from_slice(&header.lsn.to_le_bytes());
    head.extend_from_slice(&header.prev_lsn.to_le_bytes());
    head.extend_from_slice(&header.commit_time_us.to_le_bytes());
    head.extend_from_slice(&header.storage_format.to_le_bytes());
    head.extend_from_slice(&payload_len.to_le_bytes());
    let sum = checksum(&head, &payload);
    let total = HEADER_LEN
        .checked_add(CHECKSUM_LEN)
        .and_then(|n| n.checked_add(payload.len()))
        .ok_or(EncodeError)?;
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&head);
    out.extend_from_slice(&sum);
    out.extend_from_slice(&payload);
    Ok(out)
}

/// 長さ検証つきの前方読み取り器（添字アクセスを使わず `get` で境界を検査する）。
struct Reader<'a> {
    buf: &'a [u8],
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> std::result::Result<&'a [u8], DecodeError> {
        if n > self.buf.len() {
            return Err(DecodeError::Truncated);
        }
        let (head, rest) = self.buf.split_at(n);
        self.buf = rest;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> std::result::Result<[u8; N], DecodeError> {
        self.take(N)?.try_into().map_err(|_| DecodeError::Truncated)
    }

    fn u32(&mut self) -> std::result::Result<u32, DecodeError> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    /// 長さ前置きのバイト列。長さは残りのバイト数で検証してから切り出す（確保しない）。
    fn bytes(&mut self) -> std::result::Result<&'a [u8], DecodeError> {
        let n = usize::try_from(self.u32()?).map_err(|_| DecodeError::Truncated)?;
        self.take(n)
    }

    fn string(&mut self) -> std::result::Result<String, DecodeError> {
        let b = self.bytes()?;
        std::str::from_utf8(b)
            .map(str::to_owned)
            .map_err(|_| DecodeError::Malformed)
    }

    fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }
}

/// 1 レコードあたりの要素数（表・キー・値の組の合計）の既定上限。確保量を入力長の定数倍に収める。
pub(crate) const MAX_DECODE_ELEMENTS: usize = 4 * 1024 * 1024;

/// 件数を読み、要素数の予算から引く（合計は [`element_count`] と同じ定義）。各要素は最低 4 バイトを消費するため、残りバイト数で
/// 割った値を超える件数は `Truncated`、予算超過は `Malformed`（件数を事前確保に使わない）。
fn read_count(r: &mut Reader<'_>, left: &mut usize) -> std::result::Result<u32, DecodeError> {
    let n = r.u32()?;
    let n_usize = usize::try_from(n).map_err(|_| DecodeError::Malformed)?;
    if n_usize > r.buf.len() / 4 {
        return Err(DecodeError::Truncated);
    }
    *left = left.checked_sub(n_usize).ok_or(DecodeError::Malformed)?;
    Ok(n)
}

fn decode_payload(
    payload: &[u8],
    max_elements: usize,
) -> std::result::Result<RecordBody, DecodeError> {
    let mut r = Reader { buf: payload };
    let mut left = max_elements;
    let mut body = RecordBody::default();
    for _ in 0..read_count(&mut r, &mut left)? {
        body.dropped.push(r.string()?);
    }
    for _ in 0..read_count(&mut r, &mut left)? {
        let name = r.string()?;
        body.created.push((name, r.u32()?));
    }
    for _ in 0..read_count(&mut r, &mut left)? {
        let name = r.string()?;
        let shape = r.u32()?;
        let mut upserts = Vec::new();
        for _ in 0..read_count(&mut r, &mut left)? {
            let k = r.bytes()?.to_vec();
            let v = r.bytes()?.to_vec();
            upserts.push((k, v));
        }
        let mut removes = Vec::new();
        for _ in 0..read_count(&mut r, &mut left)? {
            removes.push(r.bytes()?.to_vec());
        }
        body.tables.push(TableChange {
            name,
            shape,
            upserts,
            removes,
        });
    }
    if !r.is_empty() {
        return Err(DecodeError::Malformed);
    }
    Ok(body)
}

/// [`encode_record`] の出力を検証して復号する。ペイロード長は確保の前に `max_payload` で検証し、
/// チェックサム・形式版数・余りの有無を検査する。ストレージ形式の版数の一致は再生側の責務
/// （`header.storage_format` を比較する）。
pub(crate) fn decode_record(
    bytes: &[u8],
    max_payload: usize,
) -> std::result::Result<ChangeRecord, DecodeError> {
    decode_record_with(bytes, max_payload, MAX_DECODE_ELEMENTS)
}

/// [`decode_record`] の要素数上限指定版。
pub(crate) fn decode_record_with(
    bytes: &[u8],
    max_payload: usize,
    max_elements: usize,
) -> std::result::Result<ChangeRecord, DecodeError> {
    let (header, payload) = split_record(bytes, max_payload)?;
    Ok(ChangeRecord {
        header,
        body: decode_payload(payload, max_elements)?,
    })
}

/// レコードのヘッダだけを検証して取り出す（本体は復号しない）。マジック・版数・ペイロード長の上限・
/// 余りの有無・チェックサムを [`decode_record`] と同じ基準で検査する。アーカイブのセグメント検証
/// （`archive`）が、本体を復号せずに連続性とチェックサムだけを確かめるために使う。
pub(crate) fn peek_record(
    bytes: &[u8],
    max_payload: usize,
) -> std::result::Result<RecordHeader, DecodeError> {
    split_record(bytes, max_payload).map(|(header, _)| header)
}

/// [`decode_record_with`]・[`peek_record`] の共通部。ヘッダの復号とチェックサムの検査までを行い、
/// ヘッダとペイロードの切り出しを返す。
fn split_record(
    bytes: &[u8],
    max_payload: usize,
) -> std::result::Result<(RecordHeader, &[u8]), DecodeError> {
    let mut r = Reader { buf: bytes };
    let head = r.take(HEADER_LEN)?;
    let sum: [u8; CHECKSUM_LEN] = r.array()?;
    let mut h = Reader { buf: head };
    if h.array::<4>()? != RECORD_MAGIC {
        return Err(DecodeError::BadMagic);
    }
    if u16::from_le_bytes(h.array()?) != RECORD_FORMAT_VERSION {
        return Err(DecodeError::UnsupportedVersion);
    }
    let header = RecordHeader {
        db_id: h.array()?,
        timeline: u64::from_le_bytes(h.array()?),
        lsn: u64::from_le_bytes(h.array()?),
        prev_lsn: u64::from_le_bytes(h.array()?),
        commit_time_us: i64::from_le_bytes(h.array()?),
        storage_format: u32::from_le_bytes(h.array()?),
    };
    let payload_len =
        usize::try_from(u32::from_le_bytes(h.array()?)).map_err(|_| DecodeError::TooLarge)?;
    if payload_len > max_payload {
        return Err(DecodeError::TooLarge);
    }
    let payload = r.take(payload_len)?;
    if !r.is_empty() {
        return Err(DecodeError::Malformed);
    }
    if !crate::crypto::constant_time_eq(&checksum(head, payload), &sum) {
        return Err(DecodeError::ChecksumMismatch);
    }
    Ok((header, payload))
}

// ---------------------------------------------------------------------------
// DB 識別子・有効状態（D5・D8）
// ---------------------------------------------------------------------------

/// アーカイブ周期の直列化用ロック。`ChangeLogState` の導出（比較・複製）に合わせ、比較は常に等しく、
/// 複製は新しいロックを作る。
#[derive(Debug, Default)]
pub(crate) struct ArchiveLock(pub(crate) Mutex<()>);

impl Clone for ArchiveLock {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl PartialEq for ArchiveLock {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for ArchiveLock {}

/// ストリーミングレプリケーションの送信側（Issue #2173・RECOVER-15 ポインタ）が登録する保持位置の
/// 登録簿。接続中のレプリカごとに「確認応答済みの最後の LSN」を持ち、刈り込み（`archive` の保守
/// commit）はその最小値より後のレコードを消さない。接続の切断（[`ReplicaPin`] の `Drop`）で登録が外れる
/// ため、死んだレプリカが刈り込みを止め続けることはない（遅れ過ぎたレプリカの再同期は #2176）。
/// `ChangeLogState` の導出に合わせ、比較は常に等しく、複製は空の登録簿になる。
#[derive(Debug, Default)]
pub(crate) struct ReplicaPins {
    pins: Mutex<std::collections::BTreeMap<u64, u64>>,
    next_id: std::sync::atomic::AtomicU64,
}

impl Clone for ReplicaPins {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl PartialEq for ReplicaPins {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for ReplicaPins {}

impl ReplicaPins {
    /// 登録簿のロックを取る。刈り込みの保守 commit はこれを commit まで保持し、登録する側の
    /// 「登録 → 開始位置の存在確認」と競合しないようにする。汚染は無視する（値は単純な数値のみ）。
    pub(crate) fn lock(&self) -> MutexGuard<'_, std::collections::BTreeMap<u64, u64>> {
        self.pins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// 刈り込める LSN の上限（確認応答済みの最小値。登録が無ければ上限なし）。
    pub(crate) fn floor(pins: &std::collections::BTreeMap<u64, u64>) -> u64 {
        pins.values().copied().min().unwrap_or(u64::MAX)
    }
}

/// 変更ログが有効な `Storage` が持つ不変の設定。無効な `Storage` はこれを持たない（`None`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChangeLogState {
    /// アーカイブの 1 周期（計画 → 公開 → 水位更新）を直列化する（`archive`。D6）。複製は別のロックになる。
    pub(crate) archive_lock: ArchiveLock,
    /// レプリカの保持位置の登録簿（`stream`。Issue #2173）。複製は空の登録簿になる。
    pub(crate) replica_pins: ReplicaPins,
    pub(crate) db_id: [u8; DB_ID_LEN],
    pub(crate) timeline: u64,
    pub(crate) limits: CaptureLimits,
    /// 未アーカイブ量の上限（Issue #3091。既定は無制限）。移行が終わった後に設定する。
    pub(crate) unarchived_limit: backlog::UnarchivedLimit,
    /// 直近の commit が上限で拒否されたことの印（保守 commit のゲートの取り方に使う）。
    pub(crate) rejected: backlog::RejectFlag,
}

/// メタ表から DB 識別子と timeline を読む。無ければ生成して書く（既存 DB は変更ログを初めて
/// 有効にしたときに生成する。D5）。`Ok((state, wrote))` の `wrote` が真なら呼び出し側が
/// 世代を進めない保守 commit で確定する。
///
/// `Storage::enable_change_log` が、有効化前の（capture session を持たない）書き込み
/// トランザクション上で呼ぶ。
pub(crate) fn load_or_init_identity(
    write_txn: &redb::WriteTransaction,
    limits: CaptureLimits,
    current_generation: u64,
) -> Result<(ChangeLogState, bool)> {
    // 許可（clippy::disallowed_methods）: メタ表は記録範囲の例外（D3）で、捕捉の対象外。
    #[allow(clippy::disallowed_methods)]
    let mut meta = write_txn.open_table(META_TABLE)?;
    let invalid = || StorageError::Codec("invalid change log identity".to_string());
    // 読み取りの借用を閉じてから書く（`get` のガードは `meta` を借用する）。
    let stored_id: Option<Vec<u8>> = meta.get(META_KEY_DB_ID)?.map(|v| v.value().to_vec());
    let stored_timeline: Option<Vec<u8>> = meta.get(META_KEY_TIMELINE)?.map(|v| v.value().to_vec());
    let stored_base: Option<Vec<u8>> = meta
        .get(META_KEY_BASE_GENERATION)?
        .map(|v| v.value().to_vec());
    let mut wrote = false;
    let db_id: [u8; DB_ID_LEN] = match stored_id {
        Some(v) => v.as_slice().try_into().map_err(|_| invalid())?,
        None => {
            let random = crate::crypto::random::read_urandom(DB_ID_LEN)
                .map_err(redb::StorageError::Io)
                .map_err(StorageError::from)?;
            let id: [u8; DB_ID_LEN] = random.as_slice().try_into().map_err(|_| invalid())?;
            meta.insert(META_KEY_DB_ID, id.as_slice())?;
            wrote = true;
            id
        }
    };
    let timeline = match stored_timeline {
        Some(v) => u64::from_le_bytes(v.as_slice().try_into().map_err(|_| invalid())?),
        None => {
            meta.insert(META_KEY_TIMELINE, INITIAL_TIMELINE.to_le_bytes().as_slice())?;
            wrote = true;
            INITIAL_TIMELINE
        }
    };
    if stored_base.is_none() {
        // 初めて有効にした時点の世代。識別子だけが先に在って本値が無い DB（不整合）も、現在の世代で
        // 起点を張り直すのではなく連続性検査（[`verify_continuity`]）が拒否する。
        if !wrote {
            return Err(invalid());
        }
        meta.insert(
            META_KEY_BASE_GENERATION,
            current_generation.to_le_bytes().as_slice(),
        )?;
    }
    Ok((
        ChangeLogState {
            archive_lock: ArchiveLock::default(),
            replica_pins: ReplicaPins::default(),
            db_id,
            timeline,
            limits,
            unarchived_limit: backlog::UnarchivedLimit::default(),
            rejected: backlog::RejectFlag::default(),
        },
        wrote,
    ))
}

/// この DB が変更ログを一度でも有効にしたか（メタ表に DB 識別子があるか）。`Storage` の open が
/// 読み取りトランザクションで呼び、真なら有効にしない起動からの書き込みを拒否する（D8。レコードが
/// 欠けたまま世代が進む LSN の欠落を作らない）。
pub(crate) fn identity_present(db: &redb::Database) -> Result<bool> {
    use redb::ReadableDatabase as _;
    let read = db.begin_read()?;
    match read.open_table(META_TABLE) {
        Ok(t) => Ok(t.get(META_KEY_DB_ID)?.is_some()),
        Err(redb::TableError::TableDoesNotExist(_)) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// 連続性の検査。最後の LSN が現在の `storage_generation` と一致しなければ、無効のまま書かれた区間
/// （LSN の欠落）があるため拒否する。最後の LSN は、`change_log` 表の最後のレコード、表が空なら
/// アーカイブ済み水位（刈り込みで表が空になった場合。D6）、水位も無ければ初回有効化時の世代である。
/// 水位は書き出し済みの最後の LSN で、刈り込みは水位以下だけを消すため、水位より後のレコードが在る
/// 限り最後のレコードが優先される。再有効化（`Storage::enable_change_log`）の前に呼ぶ。
pub(crate) fn verify_continuity(db: &redb::Database, current_generation: u64) -> Result<()> {
    use redb::ReadableDatabase as _;
    let broken = || StorageError::Codec("change log continuity broken".to_string());
    let read = db.begin_read()?;
    let (base, archived) = match read.open_table(META_TABLE) {
        Ok(t) => {
            let base = match t.get(META_KEY_BASE_GENERATION)? {
                Some(v) => u64::from_le_bytes(v.value().try_into().map_err(|_| broken())?),
                // 識別子はあるが起点が無い（想定外の不整合）。fail-closed に拒否する。
                None => return Err(broken()),
            };
            let archived = match t.get(META_KEY_ARCHIVED_LSN)? {
                Some(v) => Some(u64::from_le_bytes(
                    v.value().try_into().map_err(|_| broken())?,
                )),
                None => None,
            };
            (base, archived)
        }
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    let last = match read.open_table(CHANGE_LOG_TABLE) {
        Ok(t) => t.last()?.map(|(k, _)| k.value()),
        Err(redb::TableError::TableDoesNotExist(_)) => None,
        Err(e) => return Err(e.into()),
    };
    if last.or(archived).unwrap_or(base) == current_generation {
        Ok(())
    } else {
        Err(broken())
    }
}

// ---------------------------------------------------------------------------
// capture frame（D1）
// ---------------------------------------------------------------------------

/// 表単位のイベント。作成は prepare 段で最終の表集合と基底の表集合の差から導くため積まない。
#[derive(Debug, Clone, PartialEq, Eq)]
enum TableEvent {
    Dropped(Box<str>),
    Renamed { from: Box<str>, to: Box<str> },
}

/// 1 つの表について積んだキー（キー → 最初に積んだときの通番）と、その表で最大の通番。
#[derive(Default)]
struct NotedKeys {
    keys: BTreeMap<Vec<u8>, u64>,
    /// `keys` の通番の最大値（水位より後のキーが無い表を走査せずに飛ばすため）。
    max_seq: u64,
}

/// `SAVEPOINT` が控える変更ログの水位（Issue #3709）。`WriteMarks` が持ち、[`rollback_capture_to`] が戻す。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct CaptureMark {
    /// 表イベントの個数。
    events: usize,
    /// 次に積むキーの通番（これ以上の通番のキーが savepoint より後）。
    key_seq: u64,
    /// savepoint の時点で上限超過（戻せる原因）だったか。そうなら戻しても下ろさない。
    overflowed: bool,
}

#[derive(Default)]
struct FrameState {
    /// redb 表名 → 書いたキーのバイト列と通番（上位集合でよい。`ROLLBACK TO` は水位より後のキーだけを外す）。
    keys: HashMap<Box<str>, NotedKeys>,
    /// 次に積むキーの通番。単調増加で、`ROLLBACK TO` でも巻き戻さない（入れ子・複数回の戻しでも水位の意味を保つ）。
    next_seq: u64,
    key_count: usize,
    key_bytes: usize,
    events: Vec<TableEvent>,
    /// `ROLLBACK TO` が取り消した表イベントに現れた表名（`Dropped` の表・`Renamed` の新旧）。main では全行記録に
    /// なっていた表で、`build_body` は Keys 記録が上限に収まらない・全行記録より大きいとき、同じ表を全行記録で
    /// も評価する（#3639）。
    rolled_back: BTreeSet<Box<str>>,
    /// キー数・キーのバイト数・表イベント数の上限を超えた（戻せる原因。Issue #3709）。立ったら以降は積まず、
    /// prepare が commit 前に拒否する。積んだ分は捨てない（上限内に収まっており、`ROLLBACK TO` が savepoint
    /// 時点へ戻したとき前の内容が残っている必要があるため。メモリの上限は変わらない）。
    limit_overflow: bool,
    /// ロック汚染・公開表の満杯・取り消した表名の上限超過（戻せない原因）。立ったら積んだ分も捨て、
    /// `ROLLBACK TO` でも下ろさない。
    broken: bool,
}

impl FrameState {
    fn is_unrecordable(&self) -> bool {
        self.limit_overflow || self.broken
    }
}

/// 1 つの書き込みトランザクションが書いたキーと表イベントの収集器。
pub(crate) struct CaptureFrame {
    state: Mutex<FrameState>,
    limits: CaptureLimits,
}

impl CaptureFrame {
    fn new(limits: CaptureLimits) -> Self {
        Self {
            state: Mutex::new(FrameState::default()),
            limits,
        }
    }

    /// 汚染されたロックは「積み漏れの可能性」なので戻せない原因として拒否側へ倒す。
    fn lock(&self) -> MutexGuard<'_, FrameState> {
        match self.state.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                let mut g = poisoned.into_inner();
                g.broken = true;
                g
            }
        }
    }

    /// 上限超過（戻せる原因）。印だけを立て、積んだ分は捨てない。
    fn mark_limit_overflow(st: &mut FrameState) {
        st.limit_overflow = true;
    }

    /// 戻せない原因。以降は積まない。メモリを無制限に使わないよう積んだ分も捨てる。
    fn mark_broken(st: &mut FrameState) {
        st.broken = true;
        st.keys.clear();
        st.events.clear();
        st.rolled_back.clear();
        st.key_count = 0;
        st.key_bytes = 0;
    }

    /// `table`（redb 表名）の `key`（`K::as_bytes` のバイト列）を積む。
    pub(crate) fn note_key(&self, table: &str, key: &[u8]) {
        if is_excluded_table(table) {
            return;
        }
        let mut st = self.lock();
        if st.is_unrecordable() {
            return;
        }
        if st
            .keys
            .get(table)
            .is_some_and(|noted| noted.keys.contains_key(key))
        {
            return;
        }
        let new_count = st.key_count.saturating_add(1);
        let new_bytes = st.key_bytes.saturating_add(key.len());
        if new_count > self.limits.max_keys || new_bytes > self.limits.max_key_bytes {
            Self::mark_limit_overflow(&mut st);
            return;
        }
        st.key_count = new_count;
        st.key_bytes = new_bytes;
        let seq = st.next_seq;
        st.next_seq = seq.saturating_add(1);
        let noted = match st.keys.get_mut(table) {
            Some(noted) => noted,
            None => st.keys.entry(table.into()).or_default(),
        };
        noted.keys.insert(key.to_vec(), seq);
        noted.max_seq = noted.max_seq.max(seq);
    }

    fn note_event(&self, event: TableEvent) {
        let mut st = self.lock();
        if st.is_unrecordable() {
            return;
        }
        if st.events.len() >= self.limits.max_events {
            Self::mark_limit_overflow(&mut st);
            return;
        }
        st.events.push(event);
    }
}

/// 1 commit の残り。[`capture_headroom`] が返す。
#[derive(Debug, Clone, Copy)]
pub(crate) struct Headroom {
    keys: usize,
    key_bytes: usize,
    payload_bytes: usize,
    limits: CaptureLimits,
}

/// これから書き足す量の見積もり。
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Size {
    /// 書くキーと消すキーの数。
    pub(crate) keys: usize,
    /// そのうち消す数。
    pub(crate) removes: usize,
    pub(crate) key_bytes: usize,
    /// 書く値のバイト数。
    pub(crate) values: usize,
}

impl Size {
    pub(crate) fn payload(&self) -> usize {
        let upserts = self.keys.saturating_sub(self.removes);
        self.key_bytes
            .saturating_add(self.values)
            .saturating_add(upserts.saturating_mul(UPSERT_OVERHEAD))
            .saturating_add(self.removes.saturating_mul(REMOVE_OVERHEAD))
    }
}

impl Headroom {
    /// ペイロードの残りから `bytes` を引く。
    pub(crate) fn without_payload(mut self, bytes: usize) -> Self {
        self.payload_bytes = self.payload_bytes.saturating_sub(bytes);
        self
    }

    pub(crate) fn fits(&self, size: &Size) -> bool {
        size.keys <= self.keys
            && size.key_bytes <= self.key_bytes
            && size.payload() <= self.payload_bytes
    }

    /// 残りが、[`Self::is_large`] でない索引 1 本分（上限の 4 分の 1）以上あるか。
    pub(crate) fn leaves_small_index_room(&self) -> bool {
        let room = |left: usize, max: usize| left.saturating_mul(4) >= max;
        let max_keys = self.limits.max_keys.min(self.limits.max_record_elements);
        room(self.keys, max_keys)
            && room(self.key_bytes, self.limits.max_key_bytes)
            && room(self.payload_bytes, self.limits.max_payload_bytes)
    }

    /// 1 commit の上限の 4 分の 1 以上か。これより小さい索引は、拒否の主な原因とみなさない。
    pub(crate) fn is_large(&self, size: &Size) -> bool {
        let big = |n: usize, max: usize| n.saturating_mul(4) >= max;
        let max_keys = self.limits.max_keys.min(self.limits.max_record_elements);
        big(size.keys, max_keys)
            || big(size.key_bytes, self.limits.max_key_bytes)
            || big(size.payload(), self.limits.max_payload_bytes)
    }
}

/// 作る判断の後に、同じ文が書く分（台帳・世代・表の作成など）の余裕。
const MARGIN_KEYS: usize = 16;
const MARGIN_BYTES: usize = 4096;

/// `write_txn` があと書ける量。変更ログが無効なら `None`（大きさの制限は無い）。積み済みのキーの
/// 値の大きさは分からないので、ペイロードはキーの分だけを引く（見積もりが外れた分は commit の拒否が受ける）。
pub(crate) fn capture_headroom(write_txn: &redb::WriteTransaction) -> Option<Headroom> {
    frame_for(write_txn).map(|frame| headroom_of(&frame))
}

fn headroom_of(frame: &CaptureFrame) -> Headroom {
    let st = frame.lock();
    let limits = frame.limits;
    let used = st.key_count.saturating_add(MARGIN_KEYS);
    let used_bytes = st.key_bytes.saturating_add(MARGIN_BYTES);
    Headroom {
        keys: limits
            .max_keys
            .min(limits.max_record_elements)
            .saturating_sub(used),
        key_bytes: limits.max_key_bytes.saturating_sub(used_bytes),
        payload_bytes: limits
            .max_payload_bytes
            .saturating_sub(used_bytes)
            .saturating_sub(st.key_count.saturating_mul(UPSERT_OVERHEAD)),
        limits,
    }
}

/// frame の登録簿。書き込み点は `&redb::WriteTransaction` しか持たないため、`Box` 内の
/// アドレスで frame を引く（`commit_log` の frame と同じ置き場の流儀）。**引くのは書き込み時の
/// ラッパだけ**で、prepare は [`CaptureSession`] 経由で frame を持つ（`split_for_commit` が
/// トランザクションを移動するためアドレスが変わる）。
static CAPTURE_FRAMES: LazyLock<Mutex<HashMap<usize, Arc<CaptureFrame>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// 登録中の frame の個数。0 のとき（変更ログ無効のプロセス）はラッパの open が何も引かずに戻るための印。
static ACTIVE_FRAMES: AtomicUsize = AtomicUsize::new(0);

/// 登録中のトランザクションのアドレスを公開するロックフリーの表（0 は空き）。変更ログが有効な
/// `Storage` と無効な `Storage` が同じプロセスに同居しても、無効な側のトランザクションのアドレスは
/// 登録されないため、ここで外れて登録簿の `Mutex` を取らずに `None` になる。登録は frame を登録簿へ
/// 入れた後に公開し、解除は公開を外してから登録簿を消す（古い frame を引かない）。
const SLOT_COUNT: usize = 64;
static ACTIVE_SLOTS: [AtomicUsize; SLOT_COUNT] = [const { AtomicUsize::new(0) }; SLOT_COUNT];

#[cfg(test)]
thread_local! {
    /// テスト用: このスレッドが登録簿の `Mutex` を取った回数。
    static REGISTRY_LOCKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn frames_lock() -> MutexGuard<'static, HashMap<usize, Arc<CaptureFrame>>> {
    #[cfg(test)]
    REGISTRY_LOCKS.with(|c| c.set(c.get() + 1));
    CAPTURE_FRAMES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn addr_of(write_txn: &redb::WriteTransaction) -> usize {
    std::ptr::from_ref(write_txn) as usize
}

fn slot_publish(addr: usize) -> Option<usize> {
    (0..SLOT_COUNT).find(|&i| {
        ACTIVE_SLOTS[i]
            .compare_exchange(0, addr, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
    })
}

fn slot_present(addr: usize) -> bool {
    ACTIVE_SLOTS
        .iter()
        .any(|s| s.load(Ordering::Acquire) == addr)
}

fn frame_for(write_txn: &redb::WriteTransaction) -> Option<Arc<CaptureFrame>> {
    if ACTIVE_FRAMES.load(Ordering::Relaxed) == 0 {
        return None;
    }
    let addr = addr_of(write_txn);
    if !slot_present(addr) {
        return None;
    }
    frames_lock().get(&addr).cloned()
}

/// frame の登録の RAII。Drop で公開を外してから登録簿から外す。
struct FrameRegistration {
    frame: Arc<CaptureFrame>,
    addr: usize,
    slot: Option<usize>,
}

impl Drop for FrameRegistration {
    fn drop(&mut self) {
        if let Some(i) = self.slot {
            let _ =
                ACTIVE_SLOTS[i].compare_exchange(self.addr, 0, Ordering::AcqRel, Ordering::Relaxed);
        }
        let mut frames = frames_lock();
        // `GatedWriteTxn` は Box の解放前に解除するためアドレスの再利用とは競合しない想定だが、
        // 万一別の登録が同じアドレスにあってもそれを消さない（多層防御）。
        if frames
            .get(&self.addr)
            .is_some_and(|f| Arc::ptr_eq(f, &self.frame))
        {
            frames.remove(&self.addr);
        }
        ACTIVE_FRAMES.fetch_sub(1, Ordering::Relaxed);
    }
}

// ---------------------------------------------------------------------------
// capture session（prepare への明示渡し）
// ---------------------------------------------------------------------------

/// `GatedWriteTxn` が寿命を結び付けて持つ捕捉の付帯物。commit 境界の prepare 段へ渡される。
///
/// 宣言順が drop 順で、登録解除（`registration`）を先に行い、`base` は最後に解放する。
/// `base`（読み取りトランザクション）は書き込みトランザクションの全期間、古いページの回収を止める
/// （有効時のコスト。長い明示トランザクションほど効く）。
pub(crate) struct CaptureSession {
    registration: Option<FrameRegistration>,
    state: Arc<ChangeLogState>,
    frame: Arc<CaptureFrame>,
    /// 書き込みトランザクション開始時点の確定状態（単一ライタなので基底の表集合を与える）。
    base: redb::ReadTransaction,
}

impl CaptureSession {
    /// 積み済みのキーが、小さい索引 1 本分の余裕を残しているか（[`Headroom::leaves_small_index_room`]）。
    /// 記録を作る直前は write txn が移動済みで [`capture_headroom`] が引けないので、session から読む。
    pub(crate) fn leaves_small_index_room(&self) -> bool {
        headroom_of(&self.frame).leaves_small_index_room()
    }

    /// `write_txn`（`Box` に入れて寿命中アドレスが動かないもの）の frame を登録して session を作る。
    /// `Storage::wrap_gated` が、変更ログが有効なときだけ呼ぶ。
    pub(crate) fn begin(
        state: Arc<ChangeLogState>,
        write_txn: &redb::WriteTransaction,
        base: redb::ReadTransaction,
    ) -> Self {
        let frame = Arc::new(CaptureFrame::new(state.limits));
        let addr = addr_of(write_txn);
        ACTIVE_FRAMES.fetch_add(1, Ordering::Relaxed);
        frames_lock().insert(addr, Arc::clone(&frame));
        let slot = slot_publish(addr);
        if slot.is_none() {
            // 公開表が満杯。ラッパが frame を引けず積み漏れるため、prepare で必ず拒否させる（fail-closed）。
            CaptureFrame::mark_broken(&mut frame.lock());
        }
        Self {
            registration: Some(FrameRegistration {
                frame: Arc::clone(&frame),
                addr,
                slot,
            }),
            state,
            frame,
            base,
        }
    }

    /// 登録簿・公開表から外す（`ACTIVE_FRAMES` も 1 回だけ減る。2 回目以降は何もしない）。
    /// `GatedWriteTxn` が `txn` の Box を解放する前に呼ぶ。解放後はアドレスを別の
    /// トランザクションが得うるため、そのアドレスで frame を引けてはならない。prepare は
    /// 登録簿を引かず、この session が持つ frame と基底の読み取りを直接使うので解除後も動く。
    pub(crate) fn release_registration(&mut self) {
        self.registration = None;
    }

    /// 記録対象（非除外表）のキーかイベントが積まれている、または積めなかった（上限超過）か。
    /// 保守 commit が捕捉を黙って捨てないための検査に使う。
    pub(crate) fn has_pending_changes(&self) -> bool {
        let st = self.frame.lock();
        st.is_unrecordable() || !st.keys.is_empty() || !st.events.is_empty()
    }

    /// commit 準備段階（`prepare_generation_bump` の直後・point of no return の前）で、積まれたキーの
    /// after-image を読んでレコードを組み、同じトランザクションの `change_log` 表へ追記する。
    /// `Err` は commit 前の拒否で、durable な書き込みは発生しない。
    ///
    /// `g_c` は `prepare_generation_bump` が採番した世代（= LSN）。`GENERATION_TABLE` の書き込みは
    /// 登録簿に載らないため、ここで固定のエントリとして積む（D1）。
    pub(crate) fn prepare(&self, write_txn: &redb::WriteTransaction, g_c: u64) -> Result<()> {
        // 未アーカイブ量が上限以上なら、after-image を組む前に拒否する（Issue #3091）。
        backlog::admit(write_txn, &self.state, g_c)?;
        self.frame
            .note_key(GENERATION_TABLE.name(), generation_key_bytes());
        let body = self.build_body(write_txn)?;
        let prev_lsn = g_c
            .checked_sub(1)
            .ok_or_else(|| Unrecordable::Clock.refuse())?;
        let commit_time_us =
            crate::sql::time_fn::now_micros().map_err(|_| Unrecordable::Clock.refuse())?;
        let header = RecordHeader {
            db_id: self.state.db_id,
            timeline: self.state.timeline,
            lsn: g_c,
            prev_lsn,
            commit_time_us,
            storage_format: STORAGE_FORMAT_VERSION,
        };
        let bytes = encode_record_with(
            &header,
            &body,
            self.state.limits.max_payload_bytes,
            self.state.limits.max_record_elements,
        )
        .map_err(|_| Unrecordable::Record.refuse())?;
        // 許可（clippy::disallowed_methods）: 本体表は記録範囲の例外（D3）。レコード自身を捕捉しない。
        #[allow(clippy::disallowed_methods)]
        let mut table = write_txn.open_table(CHANGE_LOG_TABLE)?;
        table.insert(g_c, bytes.as_slice())?;
        drop(table);
        backlog::account(write_txn, &self.state, g_c, bytes.len())?;
        // D1 の層 3: テストと oracle feature のビルドでは、追記したレコードを実差分と突き合わせる。
        // 不一致は計装漏れ（fail-open）なので、隠さず panic で落とす（製品ビルドには存在しない）。
        #[cfg(any(test, feature = "change-log-oracle"))]
        if oracle::active() {
            if let Err(msg) = oracle::verify_record(&self.base, write_txn, &bytes) {
                panic!("change log oracle mismatch: {msg}");
            }
        }
        Ok(())
    }

    /// D1 の正規化。基底の表集合と最終の表集合の差から作成・削除を導き、作成・rename を経た表は
    /// 全行、それ以外は積まれたキーの現在値を読む。
    fn build_body(&self, write_txn: &redb::WriteTransaction) -> Result<RecordBody> {
        let overflow = || Unrecordable::FrameLimit.refuse();
        let multimap = || Unrecordable::Multimap.refuse();
        let st = self.frame.lock();
        if st.is_unrecordable() {
            return Err(overflow());
        }
        // multimap 表は再生器が扱えないため、存在するだけで拒否する（`table_image::capture` と同じ扱い）。
        if write_txn.list_multimap_tables()?.next().is_some()
            || self.base.list_multimap_tables()?.next().is_some()
        {
            return Err(multimap());
        }
        let final_names = table_names(write_txn.list_tables()?);
        let base_names = table_names(self.base.list_tables()?);

        // 名前が DROP・rename のイベントに現れた表は、最終に在れば別実体の可能性があるため全行で記録する。
        let mut touched: BTreeSet<&str> = BTreeSet::new();
        for e in &st.events {
            match e {
                TableEvent::Dropped(n) => {
                    touched.insert(n);
                }
                TableEvent::Renamed { from, to } => {
                    touched.insert(from);
                    touched.insert(to);
                }
            }
        }
        // D1 の層 2: 計装漏れ（捕捉を通らない書き込み・表操作）を commit 前に拒否する。
        self.verify_footprint(write_txn, &st, &base_names, &final_names, &touched)?;
        let full: BTreeSet<&str> = final_names
            .iter()
            .filter(|n| !base_names.contains(*n) || touched.contains(n.as_str()))
            .map(String::as_str)
            .collect();
        let dropped: Vec<String> = base_names
            .iter()
            .filter(|n| !final_names.contains(*n) || full.contains(n.as_str()))
            .cloned()
            .collect();

        let mut meter = Meter::new(self.state.limits.max_payload_bytes, None);
        let mut body = RecordBody {
            dropped,
            ..RecordBody::default()
        };
        let mut changes: BTreeMap<&str, TableChange> = BTreeMap::new();
        for name in &full {
            let img = read_image(write_txn, name, ReadMode::All, &mut meter)?;
            body.created.push(((*name).to_string(), shape_no(&img)?));
            changes.insert(name, into_change(name, img)?);
        }
        // 要素数（`element_count` と同じ数え方）とペイロードの符号化後の大きさ（`payload_len` と同じ定義）の累計。
        // Keys 記録は `tables` の 1 + 行の数、全行記録は `dropped` 1・`created` 1・`tables` 1 の 3 + 行の数。
        // 組み立て段で、表ごとに残りの要素数・残りのバイト数（上限 − 累計）に収まるかを判定する。
        let mut elements = body
            .dropped
            .len()
            .saturating_add(body.created.len())
            .saturating_add(changes.len());
        let mut payload = PAYLOAD_FIXED_LEN;
        for d in &body.dropped {
            payload = payload.saturating_add(dropped_entry_len(d));
        }
        for (c, _) in &body.created {
            payload = payload.saturating_add(created_entry_len(c));
        }
        for c in changes.values() {
            elements = elements
                .saturating_add(c.upserts.len())
                .saturating_add(c.removes.len());
            payload = payload.saturating_add(table_change_len(c));
        }
        let max_elements = self.state.limits.max_record_elements;
        let max_payload = self.state.limits.max_payload_bytes;
        let mut deferred: Vec<(&Box<str>, &NotedKeys)> = Vec::new();
        for (name, noted) in &st.keys {
            let keys = &noted.keys;
            // 最終に無い表（削除済み）のキーは読む対象にしない。全行で読む表は上位集合として包含する。
            if !final_names.contains(name.as_ref()) || full.contains(name.as_ref()) {
                continue;
            }
            // `ROLLBACK TO` が取り消した表イベントの表は、他の表の予算を先に確定してから後段で判定する。
            if st.rolled_back.contains(name.as_ref()) {
                deferred.push((name, noted));
                continue;
            }
            // 基底にも最終にも無いキー（取り消した INSERT など）は no-op の remove なので記録・課金しない。
            let img = read_image(
                write_txn,
                name,
                ReadMode::KeysSince(keys, &self.base),
                &mut meter,
            )?;
            elements = elements.saturating_add(keys_elems(&img));
            let change = into_change(name, img)?;
            payload = payload.saturating_add(table_change_len(&change));
            changes.insert(name, change);
        }
        // 取り消した表イベントの表（名前順）。通常の表の消費を引いた残りで、表ごとに表現を選ぶ。複数の表が
        // あって合計が上限ぎりぎりのときは先の表の選択が後の表の余地を減らし得る（拒否側。main が通る組み合わせは
        // 各表で main 以下の表現を選ぶので通る）。
        deferred.sort_by(|a, b| a.0.cmp(b.0));
        for (name, noted) in deferred {
            let keys = &noted.keys;
            // main では全行記録だった表。Keys 記録と全行記録（表の置換。dropped と created に載せる）を、残りの
            // 要素数・符号化後のバイト数に収まるかで評価し、`choose_representation` の規則で選ぶ。
            let left_elems = max_elements.saturating_sub(elements);
            let left_bytes = max_payload.saturating_sub(payload);
            let mut keys_meter = meter.clone();
            let keys_cand = match try_image(
                write_txn,
                name,
                ReadMode::KeysSince(keys, &self.base),
                &mut keys_meter,
            )? {
                Some(img) => {
                    let elems = keys_elems(&img);
                    let change = into_change(name, img)?;
                    let enc = table_change_len(&change);
                    (elems <= left_elems && enc <= left_bytes)
                        .then_some((Candidate { enc, elems }, change))
                }
                None => None,
            };
            // Keys 記録が収まるとき、全行記録は「符号化後の大きさと要素数のどちらかで Keys 記録より小さい」ときしか
            // 採られない。バイトも行数も Keys 記録を超えた時点で試行を打ち切る（採られない試行で予算いっぱいまで読まない）。
            let mut full_meter = meter.clone();
            if let Some((k, _)) = &keys_cand {
                full_meter.set_soft_cap(k.enc, k.elems);
            }
            let full_cand = match try_image(write_txn, name, ReadMode::All, &mut full_meter)? {
                Some(img) => {
                    let elems = full_elems(&img);
                    let change = into_change(name, img)?;
                    let enc = table_change_len(&change)
                        .saturating_add(dropped_entry_len(name))
                        .saturating_add(created_entry_len(name));
                    (elems <= left_elems && enc <= left_bytes)
                        .then_some((Candidate { enc, elems }, change))
                }
                None => None,
            };
            match choose_representation(
                keys_cand.as_ref().map(|c| c.0),
                full_cand.as_ref().map(|c| c.0),
            ) {
                Some(Representation::Keys) => {
                    let Some((cand, change)) = keys_cand else {
                        return Err(Unrecordable::AfterImage.refuse());
                    };
                    meter = keys_meter;
                    elements = elements.saturating_add(cand.elems);
                    payload = payload.saturating_add(cand.enc);
                    changes.insert(name, change);
                }
                Some(Representation::Full) => {
                    let Some((cand, change)) = full_cand else {
                        return Err(Unrecordable::AfterImage.refuse());
                    };
                    meter = full_meter;
                    meter.clear_soft_cap();
                    elements = elements.saturating_add(cand.elems);
                    payload = payload.saturating_add(cand.enc);
                    // 基底に在る表の置換（main が `full` の表に使う表現）。
                    body.dropped.push(name.to_string());
                    body.created.push((name.to_string(), change.shape));
                    changes.insert(name, change);
                }
                None => return Err(Unrecordable::AfterImage.refuse()),
            }
        }
        body.tables = changes.into_values().collect();
        Ok(body)
    }
}

impl CaptureSession {
    /// D1 の層 2（補助的な早期検出。完全性の担保は層 1 の直呼び禁止と層 3 のオラクルが負う）。
    /// `build_body` が表集合の差を求めた直後に呼び、次のいずれかなら
    /// `CommitFootprintUnrecordable` で commit 前に拒否する（fail-closed。durable な書き込みは無い）。
    ///
    /// 1. 基底に在って最終に無い表に `Dropped`／`Renamed` のイベントが無い（捕捉を通らない
    ///    `delete_table`・`rename_table`）
    /// 2. 世代が変化した論理表（[`crate::catalog::changed_table_generations_in_write_txn`]）の
    ///    世代カウンタ表のキーが積まれていない（世代の採番が捕捉を通っていない）
    /// 3. 世代が変化した論理表の行ストア（[`physical_row_store`] の対応）が、基底・最終の双方に在り
    ///    イベントも受けていないのに、行数が変わったのにキーが積まれていない・行数の変化がキー数を
    ///    超える（書き込まれたのにキーが積まれていない）
    ///
    /// 論理→物理の対応が未定義の論理表（行ストアを持たない種類）は 3 を省く（拒否ではなく
    /// 実装時のテストで検出する。ADR D1）。行数は O(1) の読み取りで、全行は走査しない。
    /// 世代カウンタ表の走査は O(世代管理対象の表の数) で、変更ログ有効時の commit だけが負う。
    /// 世代が変わった表ごとの追加費用は行数の読み取り 2 回で、`list_tables` は表集合の取得（2 回）に
    /// 一本化してある。
    fn verify_footprint(
        &self,
        write_txn: &redb::WriteTransaction,
        st: &FrameState,
        base_names: &BTreeSet<String>,
        final_names: &BTreeSet<String>,
        touched: &BTreeSet<&str>,
    ) -> Result<()> {
        let unrecordable = || Unrecordable::Uncaptured.refuse();
        for n in base_names {
            if !final_names.contains(n) && !touched.contains(n.as_str()) {
                return Err(unrecordable());
            }
        }
        let changed = crate::catalog::changed_table_generations_in_write_txn(write_txn, &self.base)
            .map_err(|_| unrecordable())?;
        let generation_table = crate::catalog::TABLE_GENERATION_TABLE.name();
        for logical in &changed {
            let captured = st
                .keys
                .get(generation_table)
                .is_some_and(|noted| noted.keys.contains_key(logical.as_bytes()));
            if !captured {
                return Err(unrecordable());
            }
            let Some(row_store) = physical_row_store(logical) else {
                continue;
            };
            if !base_names.contains(&row_store)
                || !final_names.contains(&row_store)
                || touched.contains(row_store.as_str())
            {
                continue;
            }
            let after = write_row_store_len(write_txn, &row_store)?;
            let before = base_row_store_len(&self.base, &row_store)?;
            let noted = st.keys.get(row_store.as_str()).map_or(0, |n| n.keys.len());
            let delta = after.abs_diff(before);
            if delta > u64::try_from(noted).unwrap_or(u64::MAX) {
                return Err(unrecordable());
            }
        }
        Ok(())
    }
}

/// 論理表名（`table_generation` の登録名）から、その行ストアの物理表名を引く対応関数。
/// 層 2 が物理名を直接比較しないための唯一の経路。行ストアを持たない論理表は `None`。
fn physical_row_store(logical: &str) -> Option<String> {
    if logical.is_empty() || logical.contains('/') {
        return None;
    }
    Some(crate::catalog::user_rows_physical_name(logical))
}

/// 書き込み側の行ストアの行数（O(1)）。呼び出し側が表の存在を表集合で確認済みなので、
/// 読み取り入力源の `open_table` が表ごとに行う `list_tables` を避けて直接開く（読み取りのみ。
/// 表は作らず、ハンドルは行数を読んですぐ捨てる）。
fn write_row_store_len(write_txn: &redb::WriteTransaction, name: &str) -> Result<u64> {
    // 許可（clippy::disallowed_methods）: 存在確認済みの表の行数を読むだけで、書き込まない。
    #[allow(clippy::disallowed_methods)]
    let table = write_txn
        .open_table(crate::catalog::user_rows_table_def(name))
        .map_err(|_| Unrecordable::AfterImage.refuse())?;
    ReadableTableMetadata::len(&table).map_err(|_| Unrecordable::AfterImage.refuse())
}

/// 基底の行ストアの行数（O(1)。存在は表集合で確認済み）。
fn base_row_store_len(base: &redb::ReadTransaction, name: &str) -> Result<u64> {
    let table = base
        .open_table(crate::catalog::user_rows_table_def(name))
        .map_err(|_| Unrecordable::AfterImage.refuse())?;
    ReadableTableMetadata::len(&table).map_err(|_| Unrecordable::AfterImage.refuse())
}

fn generation_key_bytes() -> &'static [u8] {
    // `&str` キーの `Value::as_bytes` は UTF-8 そのもの。
    GENERATION_KEY.as_bytes()
}

fn table_names<H: TableHandle>(handles: impl Iterator<Item = H>) -> BTreeSet<String> {
    handles
        .map(|h| h.name().to_string())
        .filter(|n| !is_excluded_table(n))
        .collect()
}

fn read_image(
    write_txn: &redb::WriteTransaction,
    name: &str,
    mode: ReadMode<'_>,
    meter: &mut Meter,
) -> Result<AfterImage> {
    match table_image::read_after_image(write_txn, name, mode, meter) {
        Ok(ReadOutcome::Image(img)) => Ok(img),
        // 未知の型・上限超過・読み取り失敗はいずれも記録できないので commit 前に拒否する。
        Ok(ReadOutcome::UnknownShape | ReadOutcome::OverLimit) | Err(_) => {
            Err(Unrecordable::AfterImage.refuse())
        }
    }
}

/// 表現の候補の大きさ（符号化後のバイト数と、`element_count` と同じ数え方の要素数）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Candidate {
    enc: usize,
    elems: usize,
}

/// Keys 記録の要素数（`element_count` と同じ数え方: `tables` の 1 + 行の数）。
fn keys_elems(img: &AfterImage) -> usize {
    img.upserts
        .len()
        .saturating_add(img.removes.len())
        .saturating_add(1)
}

/// 全行記録の要素数（`element_count` と同じ数え方: `dropped` 1・`created` 1・`tables` 1 の 3 + 行の数）。
fn full_elems(img: &AfterImage) -> usize {
    img.upserts
        .len()
        .saturating_add(img.removes.len())
        .saturating_add(3)
}

/// 取り消した表の記録に採る表現。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Representation {
    Keys,
    Full,
}

/// 残りの要素数・バイト数に収まる候補（収まらなければ `None`）から表現を選ぶ。両方収まるなら、符号化後の
/// 大きさと要素数の両方で全行記録以下のときだけ Keys 記録、そうでなければ全行記録。片方だけ収まるならそれ。
/// どちらも収まらなければ `None`（記録できない。commit 前に拒否する）。各表で main の表現（全行記録）以下を
/// 選ぶので、main が通る組み合わせは符号化後の大きさでも要素数でも通る。
fn choose_representation(
    keys: Option<Candidate>,
    full: Option<Candidate>,
) -> Option<Representation> {
    match (keys, full) {
        (Some(k), Some(f)) => Some(if k.enc <= f.enc && k.elems <= f.elems {
            Representation::Keys
        } else {
            Representation::Full
        }),
        (Some(_), None) => Some(Representation::Keys),
        (None, Some(_)) => Some(Representation::Full),
        (None, None) => None,
    }
}

/// [`read_image`] と同じだが、上限超過（`OverLimit`）は拒否ではなく `None` で返す（呼び出し側が別の表現を試す）。
/// 未知の型・読み取り失敗は拒否（fail-closed）。
fn try_image(
    write_txn: &redb::WriteTransaction,
    name: &str,
    mode: ReadMode<'_>,
    meter: &mut Meter,
) -> Result<Option<AfterImage>> {
    match table_image::read_after_image(write_txn, name, mode, meter) {
        Ok(ReadOutcome::Image(img)) => Ok(Some(img)),
        Ok(ReadOutcome::OverLimit) => Ok(None),
        Ok(ReadOutcome::UnknownShape) | Err(_) => Err(Unrecordable::AfterImage.refuse()),
    }
}

fn shape_no(img: &AfterImage) -> Result<u32> {
    u32::try_from(img.shape).map_err(|_| Unrecordable::AfterImage.refuse())
}

fn into_change(name: &str, img: AfterImage) -> Result<TableChange> {
    Ok(TableChange {
        name: name.to_string(),
        shape: shape_no(&img)?,
        upserts: img.upserts,
        removes: img.removes,
    })
}

// ---------------------------------------------------------------------------
// 書き込み側の表ハンドルのラッパ
// ---------------------------------------------------------------------------

struct TableCapture {
    frame: Arc<CaptureFrame>,
    name: Box<str>,
}

impl TableCapture {
    fn note<K: Key + 'static>(&self, key: &K::SelfType<'_>) {
        self.frame.note_key(&self.name, K::as_bytes(key).as_ref());
    }
}

/// `pop_first`／`pop_last` が返す取り除いた行（キーと値のガード）。
type Popped<'a, K, V> = Option<(redb::AccessGuard<'a, K>, redb::AccessGuard<'a, V>)>;

/// `redb::Table` の書き込み側ラッパ。書いた（書く）キーを capture frame へ積んでから redb へ
/// 委譲する。変更ログが無効なトランザクションでは `capture` が `None` で、素の `Table` と同じ動作。
///
/// 読み取りは `Deref` で素の `Table` の `ReadableTable` 系メソッドをそのまま使える。書き込みは
/// `&mut self` を要する素のメソッドが `Deref` 越しには呼べないため、このラッパのメソッドを
/// 経由するしかない（計装漏れを型で防ぐ。D1 の層 1）。未提供の変更系（`extract_if`・`entry`・
/// カーソル）が要る書き込み点は、削除・更新したキーを積む実装をここへ足してから移行する。
pub(crate) struct CapturingTable<'txn, K: Key + 'static, V: Value + 'static> {
    table: redb::Table<'txn, K, V>,
    capture: Option<TableCapture>,
}

impl<'txn, K: Key + 'static, V: Value + 'static> Deref for CapturingTable<'txn, K, V> {
    type Target = redb::Table<'txn, K, V>;
    fn deref(&self) -> &Self::Target {
        &self.table
    }
}

impl<'txn, K: Key + 'static, V: Value + 'static> CapturingTable<'txn, K, V> {
    /// `write_txn` の `def` を開く。frame が登録されたトランザクション（変更ログ有効）なら
    /// 以降の書き込みを積む。
    pub(crate) fn open(
        write_txn: &'txn redb::WriteTransaction,
        def: TableDefinition<'_, K, V>,
    ) -> std::result::Result<Self, redb::TableError> {
        // 許可（clippy::disallowed_methods）: 捕捉つきハンドルを作る本体（素の open を許すのは本ファイルの数か所のみ）。
        #[allow(clippy::disallowed_methods)]
        let table = write_txn.open_table(def)?;
        let capture = frame_for(write_txn).map(|frame| TableCapture {
            frame,
            name: def.name().into(),
        });
        Ok(Self { table, capture })
    }

    /// 変更ログの捕捉が有効か（テスト用の観測）。
    pub(crate) fn is_capturing(&self) -> bool {
        self.capture.is_some()
    }

    /// このトランザクションの捕捉が上限を超えた・壊れたか（真なら、savepoint へ戻さない限り commit は必ず
    /// 拒否される）。長い書き込みのループが、無駄な残りを打ち切るために見る。
    pub(crate) fn capture_exhausted(&self) -> bool {
        self.capture
            .as_ref()
            .is_some_and(|c| c.frame.lock().is_unrecordable())
    }

    /// このトランザクションの捕捉の上限（捕捉が無ければ `None`）。1 commit に収まる量を先に決める処理が使う。
    pub(crate) fn capture_limits(&self) -> Option<CaptureLimits> {
        self.capture.as_ref().map(|c| c.frame.limits)
    }

    pub(crate) fn insert<'k, 'v>(
        &mut self,
        key: impl Borrow<K::SelfType<'k>>,
        value: impl Borrow<V::SelfType<'v>>,
    ) -> std::result::Result<Option<redb::AccessGuard<'_, V>>, redb::StorageError> {
        if let Some(c) = &self.capture {
            c.note::<K>(key.borrow());
        }
        self.table.insert(key, value)
    }

    pub(crate) fn remove<'a>(
        &mut self,
        key: impl Borrow<K::SelfType<'a>>,
    ) -> std::result::Result<Option<redb::AccessGuard<'_, V>>, redb::StorageError> {
        if let Some(c) = &self.capture {
            c.note::<K>(key.borrow());
        }
        self.table.remove(key)
    }

    /// 最小キーの行を取り除く。取り除いたキーを積む。
    pub(crate) fn pop_first(
        &mut self,
    ) -> std::result::Result<Popped<'_, K, V>, redb::StorageError> {
        let popped = self.table.pop_first()?;
        if let (Some(c), Some((k, _))) = (&self.capture, &popped) {
            c.note::<K>(&k.value());
        }
        Ok(popped)
    }

    /// 最大キーの行を取り除く。取り除いたキーを積む。
    pub(crate) fn pop_last(&mut self) -> std::result::Result<Popped<'_, K, V>, redb::StorageError> {
        let popped = self.table.pop_last()?;
        if let (Some(c), Some((k, _))) = (&self.capture, &popped) {
            c.note::<K>(&k.value());
        }
        Ok(popped)
    }

    /// `predicate` が `false` を返した行を取り除く。取り除いたキーだけを積む（`predicate` は
    /// panic しないこと。redb の契約）。
    pub(crate) fn retain<F>(
        &mut self,
        mut predicate: F,
    ) -> std::result::Result<(), redb::StorageError>
    where
        F: for<'f> FnMut(K::SelfType<'f>, V::SelfType<'f>) -> bool,
    {
        let Some(c) = &self.capture else {
            return self.table.retain(predicate);
        };
        // 行ごとの確保を避けるため、キーのバイト列は使い回しの緩衝へ写す。
        let mut buf: Vec<u8> = Vec::new();
        self.table.retain(|k, v| {
            buf.clear();
            buf.extend_from_slice(K::as_bytes(&k).as_ref());
            let keep = predicate(k, v);
            if !keep {
                c.frame.note_key(&c.name, &buf);
            }
            keep
        })
    }

    /// `range` の行のうち `predicate` が `false` を返したものを取り除く。取り除いたキーだけを積む
    /// ([`Self::retain`] の範囲指定版。`predicate` は panic しないこと。redb の契約)。
    pub(crate) fn retain_in<'a, KR, F>(
        &mut self,
        range: impl std::ops::RangeBounds<KR> + 'a,
        mut predicate: F,
    ) -> std::result::Result<(), redb::StorageError>
    where
        KR: Borrow<K::SelfType<'a>> + 'a,
        F: for<'f> FnMut(K::SelfType<'f>, V::SelfType<'f>) -> bool,
    {
        let Some(c) = &self.capture else {
            return self.table.retain_in(range, predicate);
        };
        let mut buf: Vec<u8> = Vec::new();
        self.table.retain_in(range, |k, v| {
            buf.clear();
            buf.extend_from_slice(K::as_bytes(&k).as_ref());
            let keep = predicate(k, v);
            if !keep {
                c.frame.note_key(&c.name, &buf);
            }
            keep
        })
    }
}

/// 読み取り系の境界（`&impl ReadableTable<K, V>` を取る関数）へ渡せるよう、素の `Table` の
/// 読み取りへそのまま委譲する。変更系の入口は増やさない（読み取りのみ）。
impl<K: Key + 'static, V: Value + 'static> ReadableTableMetadata for CapturingTable<'_, K, V> {
    fn stats(&self) -> std::result::Result<redb::TableStats, redb::StorageError> {
        self.table.stats()
    }

    fn len(&self) -> std::result::Result<u64, redb::StorageError> {
        self.table.len()
    }
}

impl<K: Key + 'static, V: Value + 'static> ReadableTable<K, V> for CapturingTable<'_, K, V> {
    fn get<'a>(
        &self,
        key: impl Borrow<K::SelfType<'a>>,
    ) -> std::result::Result<Option<redb::AccessGuard<'_, V>>, redb::StorageError> {
        ReadableTable::get(&self.table, key)
    }

    fn range<'a, KR>(
        &self,
        range: impl std::ops::RangeBounds<KR> + 'a,
    ) -> std::result::Result<redb::Range<'_, K, V>, redb::StorageError>
    where
        KR: Borrow<K::SelfType<'a>> + 'a,
    {
        ReadableTable::range(&self.table, range)
    }

    fn first(&self) -> std::result::Result<Popped<'_, K, V>, redb::StorageError> {
        ReadableTable::first(&self.table)
    }

    fn last(&self) -> std::result::Result<Popped<'_, K, V>, redb::StorageError> {
        ReadableTable::last(&self.table)
    }
}

impl<K: Key + 'static, V: MutInPlaceValue + 'static> CapturingTable<'_, K, V> {
    /// 値の領域を確保して返す（ゼロコピー書き込み）。値は prepare で読むため記録は正しい。
    pub(crate) fn insert_reserve<'a>(
        &mut self,
        key: impl Borrow<K::SelfType<'a>>,
        value_length: usize,
    ) -> std::result::Result<redb::AccessGuardMutInPlace<'_, V>, redb::StorageError> {
        if let Some(c) = &self.capture {
            c.note::<K>(key.borrow());
        }
        self.table.insert_reserve(key, value_length)
    }
}

/// 現在の変更ログの水位。frame が無い（変更ログ無効・writer 未取得）なら default（0・0・false）。
/// `SAVEPOINT` が `WriteMarks` へ控える（Issue #3624・#3709）。
pub(crate) fn capture_mark(write_txn: &redb::WriteTransaction) -> CaptureMark {
    frame_for(write_txn).map_or_else(CaptureMark::default, |f| f.mark())
}

/// `ROLLBACK TO` が呼ぶ。変更ログを `mark` の時点へ戻す（Issue #3709）。
///
/// - 表イベントを `mark.events` 個まで切り詰め、取り消した DROP・rename の表が COMMIT 時に全行記録の対象に
///   ならないようにする（`rolled_back` へ控える。これは戻さない上位集合）。
/// - 水位より後に初めて積まれたキーを外し、件数・バイト数を減らす。外しても記録は欠けない: 復元後の redb は
///   savepoint 時点の状態で、水位より後に初めて積まれたキーの値は savepoint 時点の値に戻っている。それが基底と
///   異なるのは、そのキーを savepoint より前に捕捉つきで書いた（前の通番で残る）・表を savepoint より前に
///   DROP・rename した（イベントが水位より前に残る）・Tx 内で作った表（全行記録）のいずれかである
///   （#3644）。呼び出し側は、この関数を復元・再適用の成功後に 1 回だけ、かつ復元の途中で捕捉つきの書き込みを
///   していない前提で呼ぶ。
/// - 上限超過（戻せる原因）は savepoint の時点で超過済みでなければ下ろす。ロック汚染・公開表の満杯・
///   取り消した表名の上限超過（`broken`）は戻さない。
pub(crate) fn rollback_capture_to(write_txn: &redb::WriteTransaction, mark: CaptureMark) {
    if let Some(frame) = frame_for(write_txn) {
        frame.rollback_to(mark);
    }
}

impl CaptureFrame {
    fn mark(&self) -> CaptureMark {
        let st = self.lock();
        CaptureMark {
            events: st.events.len(),
            key_seq: st.next_seq,
            overflowed: st.limit_overflow,
        }
    }

    fn rollback_to(&self, mark: CaptureMark) {
        let frame = self;
        let mut st = frame.lock();
        if st.events.len() > mark.events {
            let undone: Vec<TableEvent> = st.events.drain(mark.events..).collect();
            for e in undone {
                let (a, b) = match e {
                    TableEvent::Dropped(n) => (n, None),
                    TableEvent::Renamed { from, to } => (from, Some(to)),
                };
                for n in std::iter::once(a).chain(b) {
                    // 取り消した表名の保持にも `max_events` を上限にする（超えたら戻せない原因として、その Tx の
                    // COMMIT を commit 前に拒否する。fail-closed）。
                    if !st.rolled_back.contains(&n)
                        && st.rolled_back.len() >= frame.limits.max_events
                    {
                        CaptureFrame::mark_broken(&mut st);
                        return;
                    }
                    st.rolled_back.insert(n);
                }
            }
        }
        if st.next_seq > mark.key_seq {
            let FrameState {
                keys,
                key_count,
                key_bytes,
                ..
            } = &mut *st;
            let mut consistent = true;
            keys.retain(|_, noted| {
                if noted.max_seq < mark.key_seq {
                    return true;
                }
                let mut removed = 0usize;
                let mut removed_bytes = 0usize;
                noted.keys.retain(|k, seq| {
                    if *seq >= mark.key_seq {
                        removed += 1;
                        removed_bytes = removed_bytes.saturating_add(k.len());
                        false
                    } else {
                        true
                    }
                });
                noted.max_seq = noted.keys.values().copied().max().unwrap_or(0);
                match (
                    key_count.checked_sub(removed),
                    key_bytes.checked_sub(removed_bytes),
                ) {
                    (Some(c), Some(b)) => {
                        *key_count = c;
                        *key_bytes = b;
                    }
                    _ => consistent = false,
                }
                !noted.keys.is_empty()
            });
            if !consistent {
                // 計数の不整合は戻せない原因として拒否側へ倒す。
                CaptureFrame::mark_broken(&mut st);
                return;
            }
        }
        st.limit_overflow = st.limit_overflow && mark.overflowed;
    }
}

/// 表を削除する。`Dropped` イベントを積んでから redb へ委譲する（`write_txn.delete_table` の直呼びを置き換える）。
pub(crate) fn delete_table(
    write_txn: &redb::WriteTransaction,
    table: impl TableHandle,
) -> std::result::Result<bool, redb::TableError> {
    if !is_excluded_table(table.name()) {
        if let Some(frame) = frame_for(write_txn) {
            frame.note_event(TableEvent::Dropped(table.name().into()));
        }
    }
    // 許可（clippy::disallowed_methods）: イベントを積んだ後の委譲先。
    #[allow(clippy::disallowed_methods)]
    let deleted = write_txn.delete_table(table);
    deleted
}

/// 表の名前を付け替える。`Renamed` イベントを積んでから redb へ委譲する（`write_txn.rename_table` の直呼びを置き換える）。
pub(crate) fn rename_table(
    write_txn: &redb::WriteTransaction,
    from: impl TableHandle,
    to: impl TableHandle,
) -> std::result::Result<(), redb::TableError> {
    if !is_excluded_table(from.name()) && !is_excluded_table(to.name()) {
        if let Some(frame) = frame_for(write_txn) {
            frame.note_event(TableEvent::Renamed {
                from: from.name().into(),
                to: to.name().into(),
            });
        }
    }
    // 許可（clippy::disallowed_methods）: イベントを積んだ後の委譲先。
    #[allow(clippy::disallowed_methods)]
    let renamed = write_txn.rename_table(from, to);
    renamed
}

/// 書き込みトランザクションの表操作を、変更ログの捕捉つきで行う拡張メソッド群。
///
/// engine の書き込み点は `redb::WriteTransaction` の `open_table`・`delete_table`・
/// `rename_table` を直接呼ばず、本 trait の `*_logged` を経由する（直呼びは `clippy.toml` の
/// `disallowed-methods` で禁止。D1 の層 1）。`*_logged` は本ファイルの [`CapturingTable::open`]・
/// [`delete_table`]・[`rename_table`] へ委譲するだけで、無効時（frame なし）の挙動は素の redb と同じ。
pub(crate) trait CaptureWriteTxn {
    /// `def` を開き、書き込みを capture frame へ積むハンドルを返す。
    fn open_table_logged<'txn, K: Key + 'static, V: Value + 'static>(
        &'txn self,
        def: TableDefinition<'_, K, V>,
    ) -> std::result::Result<CapturingTable<'txn, K, V>, redb::TableError>;

    /// 表を削除し、`Dropped` イベントを積む。
    fn delete_table_logged(
        &self,
        table: impl TableHandle,
    ) -> std::result::Result<bool, redb::TableError>;

    /// 表の名前を付け替え、`Renamed` イベントを積む。
    fn rename_table_logged(
        &self,
        from: impl TableHandle,
        to: impl TableHandle,
    ) -> std::result::Result<(), redb::TableError>;
}

impl CaptureWriteTxn for redb::WriteTransaction {
    fn open_table_logged<'txn, K: Key + 'static, V: Value + 'static>(
        &'txn self,
        def: TableDefinition<'_, K, V>,
    ) -> std::result::Result<CapturingTable<'txn, K, V>, redb::TableError> {
        CapturingTable::open(self, def)
    }

    fn delete_table_logged(
        &self,
        table: impl TableHandle,
    ) -> std::result::Result<bool, redb::TableError> {
        delete_table(self, table)
    }

    fn rename_table_logged(
        &self,
        from: impl TableHandle,
        to: impl TableHandle,
    ) -> std::result::Result<(), redb::TableError> {
        rename_table(self, from, to)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
    use redb::ReadableDatabase;

    const USERS: TableDefinition<&str, &[u8]> = TableDefinition::new("t_users");
    const OTHER: TableDefinition<&str, &[u8]> = TableDefinition::new("t_other");
    const NEWER: TableDefinition<&str, &[u8]> = TableDefinition::new("t_new");
    const RENAMED: TableDefinition<&str, &[u8]> = TableDefinition::new("t_renamed");
    const SHAPE_STR_BYTES: u32 = 1;

    fn enabled(label: &str) -> (CleanupGuard, super::super::Storage) {
        let path = unique_db_path(label);
        let guard = CleanupGuard(path.clone());
        let mut storage = super::super::Storage::open(&path).expect("open");
        storage.enable_change_log().expect("enable");
        (guard, storage)
    }

    fn records(storage: &super::super::Storage) -> Vec<ChangeRecord> {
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

    fn change<'a>(rec: &'a ChangeRecord, name: &str) -> &'a TableChange {
        rec.body
            .tables
            .iter()
            .find(|t| t.name == name)
            .unwrap_or_else(|| panic!("no change for {name}"))
    }

    /// テストの commit 入口（`commit_boundary` の呼び出し箇所を 1 つに保つ。
    /// `table_generation_bump_coverage` の許可リストを増やさないため）。
    fn commit_result(txn: super::super::GatedWriteTxn) -> Result<()> {
        crate::recovery::commit_boundary::commit(txn)
    }

    fn do_commit(txn: super::super::GatedWriteTxn) {
        commit_result(txn).expect("commit");
    }

    fn commit_maint(txn: super::super::GatedWriteTxn) -> Result<()> {
        crate::recovery::commit_boundary::commit_maintenance(txn)
    }

    fn header() -> RecordHeader {
        RecordHeader {
            db_id: [7; DB_ID_LEN],
            timeline: 3,
            lsn: 9,
            prev_lsn: 8,
            commit_time_us: 1_700_000_000_000_000,
            storage_format: STORAGE_FORMAT_VERSION,
        }
    }

    fn body() -> RecordBody {
        RecordBody {
            dropped: vec!["gone".into()],
            created: vec![("fresh".into(), 2)],
            tables: vec![TableChange {
                name: "t".into(),
                shape: 1,
                upserts: vec![(b"k".to_vec(), b"v".to_vec())],
                removes: vec![b"x".to_vec()],
            }],
        }
    }

    // ---- レコード形式（D3）----

    #[test]
    fn record_round_trips() {
        let bytes = encode_record(&header(), &body(), usize::MAX).expect("encode");
        let rec = decode_record(&bytes, usize::MAX).expect("decode");
        assert_eq!(rec.header, header());
        assert_eq!(rec.body, body());
    }

    #[test]
    fn decode_rejects_tampering_truncation_and_unknown_versions() {
        let good = encode_record(&header(), &body(), usize::MAX).expect("encode");
        // ペイロード 1 バイトの改ざん。
        let mut bad = good.clone();
        let last = bad.len() - 1;
        bad[last] ^= 1;
        assert_eq!(
            decode_record(&bad, usize::MAX),
            Err(DecodeError::ChecksumMismatch)
        );
        // ヘッダの改ざん（LSN）もチェックサムで検出する。
        let mut bad = good.clone();
        bad[4 + 2 + DB_ID_LEN + 8] ^= 1;
        assert_eq!(
            decode_record(&bad, usize::MAX),
            Err(DecodeError::ChecksumMismatch)
        );
        // 途中で切れている・余りがある。
        for cut in [0, 10, HEADER_LEN, good.len() - 1] {
            assert_eq!(
                decode_record(&good[..cut], usize::MAX),
                Err(DecodeError::Truncated)
            );
        }
        let mut long = good.clone();
        long.push(0);
        assert_eq!(
            decode_record(&long, usize::MAX),
            Err(DecodeError::Malformed)
        );
        // マジック・形式版数。
        let mut bad = good.clone();
        bad[0] ^= 1;
        assert_eq!(decode_record(&bad, usize::MAX), Err(DecodeError::BadMagic));
        let mut bad = good.clone();
        bad[4] = 99;
        assert_eq!(
            decode_record(&bad, usize::MAX),
            Err(DecodeError::UnsupportedVersion)
        );
        // ペイロード長の上限は確保の前に検証する。
        assert_eq!(decode_record(&good, 4), Err(DecodeError::TooLarge));
    }

    #[test]
    fn decode_rejects_forged_counts_without_allocating() {
        // 件数だけ巨大でデータが無いペイロード（チェックサムは正しく計算し直す）。
        let payload = u32::MAX.to_le_bytes().to_vec();
        let mut head = Vec::new();
        head.extend_from_slice(&RECORD_MAGIC);
        head.extend_from_slice(&RECORD_FORMAT_VERSION.to_le_bytes());
        head.extend_from_slice(&[0; DB_ID_LEN]);
        head.extend_from_slice(&[0; 8 * 4]);
        head.extend_from_slice(&STORAGE_FORMAT_VERSION.to_le_bytes());
        head.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        let sum = checksum(&head, &payload);
        let mut bytes = head;
        bytes.extend_from_slice(&sum);
        bytes.extend_from_slice(&payload);
        assert_eq!(
            decode_record(&bytes, usize::MAX),
            Err(DecodeError::Truncated)
        );
    }

    #[test]
    fn encode_enforces_the_payload_limit() {
        assert_eq!(encode_record(&header(), &body(), 8), Err(EncodeError));
    }

    // ---- DB 識別子（D5）----

    #[test]
    fn identity_is_generated_once_and_survives_reopen_without_bumping_the_generation() {
        let path = unique_db_path("change-log-identity");
        let _guard = CleanupGuard(path.clone());
        let first = {
            let mut s = super::super::Storage::open(&path).expect("open");
            assert!(s.change_log_identity().is_none());
            let before = s.current_generation().expect("gen");
            s.enable_change_log().expect("enable");
            assert_eq!(s.current_generation().expect("gen"), before);
            s.change_log_identity().expect("identity")
        };
        assert_eq!(first.1, INITIAL_TIMELINE);
        let mut s = super::super::Storage::open(&path).expect("reopen");
        s.enable_change_log().expect("enable again");
        assert_eq!(s.change_log_identity(), Some(first));
        assert!(records(&s).is_empty(), "enabling must not emit a record");
    }

    #[test]
    fn temporary_storage_cannot_enable_the_change_log() {
        let mut s = super::super::Storage::open_with_backend(
            redb::backends::InMemoryBackend::new(),
            1 << 20,
        )
        .expect("temp storage");
        assert!(s.enable_change_log().is_err());
    }

    // ---- 捕捉とレコード生成（D1・D3）----

    #[test]
    fn commit_appends_one_record_with_after_images_in_the_same_transaction() {
        let (_g, storage) = enabled("change-log-basic");
        let (db_id, timeline) = storage.change_log_identity().expect("identity");

        // 1 回目: 2 行を挿入する。
        let txn = storage.begin_write_txn().expect("txn");
        {
            let mut t = CapturingTable::open(&txn, USERS).expect("open");
            assert!(t.is_capturing());
            t.insert("a", b"1".as_slice()).expect("insert");
            t.insert("b", b"2".as_slice()).expect("insert");
        }
        do_commit(txn);
        let g1 = storage.current_generation().expect("gen");

        // 2 回目: a を更新し b を消し、c を入れる。
        let txn = storage.begin_write_txn().expect("txn");
        {
            let mut t = CapturingTable::open(&txn, USERS).expect("open");
            t.insert("a", b"11".as_slice()).expect("insert");
            t.remove("b").expect("remove");
            t.insert("c", b"3".as_slice()).expect("insert");
        }
        do_commit(txn);
        let g2 = storage.current_generation().expect("gen");
        assert_eq!(g2, g1 + 1);

        let recs = records(&storage);
        assert_eq!(recs.len(), 2);
        // 1 レコード = 1 commit。LSN は世代、prev は 1 つ前。
        assert_eq!(recs[0].header.lsn, g1);
        assert_eq!(recs[1].header.lsn, g2);
        assert_eq!(recs[1].header.prev_lsn, g1);
        assert_eq!(recs[1].header.db_id, db_id);
        assert_eq!(recs[1].header.timeline, timeline);
        assert!(recs[1].header.commit_time_us > 0);

        // 1 回目は表が新規なので作成 + 全行。
        assert!(recs[0]
            .body
            .created
            .contains(&("t_users".to_string(), SHAPE_STR_BYTES)));
        let c0 = change(&recs[0], "t_users");
        assert_eq!(c0.upserts.len(), 2);

        // 2 回目はキー差分だけ（作成は無い）。値は prepare 時点の最終内容。
        assert!(recs[1].body.created.is_empty());
        assert!(recs[1].body.dropped.is_empty());
        let c1 = change(&recs[1], "t_users");
        assert_eq!(
            c1.upserts,
            vec![
                (b"a".to_vec(), b"11".to_vec()),
                (b"c".to_vec(), b"3".to_vec())
            ]
        );
        assert_eq!(c1.removes, vec![b"b".to_vec()]);
        // 世代カウンタの after-image が必ず入る（次の prev 検査の材料）。
        let gen = change(&recs[1], GENERATION_TABLE.name());
        assert_eq!(
            gen.upserts,
            vec![(
                GENERATION_KEY.as_bytes().to_vec(),
                g2.to_le_bytes().to_vec()
            )]
        );
        // 本体表とメタ表は記録対象外。
        for r in &recs {
            assert!(r.body.tables.iter().all(|t| !is_excluded_table(&t.name)));
            assert!(r.body.created.iter().all(|(n, _)| !is_excluded_table(n)));
        }
    }

    #[test]
    fn rolled_back_and_rewritten_keys_record_the_final_content() {
        let (_g, storage) = enabled("change-log-final-content");
        let txn = storage.begin_write_txn().expect("txn");
        {
            let mut t = CapturingTable::open(&txn, USERS).expect("open");
            t.insert("k", b"1".as_slice()).expect("insert");
        }
        do_commit(txn);
        let txn = storage.begin_write_txn().expect("txn");
        {
            let mut t = CapturingTable::open(&txn, USERS).expect("open");
            // 書いてから戻す・書いてから消す（収集したキーの最終値を記録する。基底と同じ値へ戻した `k` の upsert は載り、
            // 基底にも最終にも無いキー `tmp` の remove は省く）。
            t.insert("k", b"2".as_slice()).expect("insert");
            t.insert("k", b"1".as_slice()).expect("insert");
            t.insert("tmp", b"x".as_slice()).expect("insert");
            t.remove("tmp").expect("remove");
        }
        do_commit(txn);
        let recs = records(&storage);
        let c = change(&recs[1], "t_users");
        assert_eq!(c.upserts, vec![(b"k".to_vec(), b"1".to_vec())]);
        // 基底に無いキー（`tmp`）の remove は no-op なので記録しない（#3639）。
        assert!(c.removes.is_empty());
    }

    #[test]
    fn retain_pop_and_reserve_capture_their_keys() {
        let (_g, storage) = enabled("change-log-retain");
        let txn = storage.begin_write_txn().expect("txn");
        {
            let mut t = CapturingTable::open(&txn, USERS).expect("open");
            for k in ["a", "b", "c", "d"] {
                t.insert(k, b"v".as_slice()).expect("insert");
            }
        }
        do_commit(txn);
        let txn = storage.begin_write_txn().expect("txn");
        {
            let mut t = CapturingTable::open(&txn, USERS).expect("open");
            t.retain(|k, _| k != "b").expect("retain");
            assert!(t.pop_first().expect("pop").is_some());
            assert!(t.pop_last().expect("pop").is_some());
            // ゼロコピー書き込み（値は prepare で読む）。
            let mut g = t.insert_reserve("z", 2).expect("reserve");
            g.as_mut().copy_from_slice(b"zz");
        }
        do_commit(txn);
        let recs = records(&storage);
        let c = change(&recs[1], "t_users");
        assert_eq!(c.removes, vec![b"a".to_vec(), b"b".to_vec(), b"d".to_vec()]);
        assert_eq!(c.upserts, vec![(b"z".to_vec(), b"zz".to_vec())]);
    }

    #[test]
    fn table_lifecycle_is_normalized_to_created_and_dropped() {
        let (_g, storage) = enabled("change-log-lifecycle");
        let txn = storage.begin_write_txn().expect("txn");
        {
            let mut t = CapturingTable::open(&txn, USERS).expect("open");
            t.insert("a", b"1".as_slice()).expect("insert");
            let mut o = CapturingTable::open(&txn, OTHER).expect("open");
            o.insert("x", b"1".as_slice()).expect("insert");
        }
        do_commit(txn);

        let txn = storage.begin_write_txn().expect("txn");
        {
            // 作成して消した表は記録に現れない。
            let mut n = CapturingTable::open(&txn, NEWER).expect("open");
            n.insert("tmp", b"1".as_slice()).expect("insert");
        }
        assert!(delete_table(&txn, NEWER).expect("delete"));
        // 既存の表を削除する。
        assert!(delete_table(&txn, OTHER).expect("delete"));
        // 既存の表を rename し、改名後の表を更新してから元の名前へ戻す（A→B→A）。
        rename_table(&txn, USERS, RENAMED).expect("rename");
        {
            let mut r = CapturingTable::open(&txn, RENAMED).expect("open");
            r.insert("b", b"2".as_slice()).expect("insert");
        }
        rename_table(&txn, RENAMED, USERS).expect("rename back");
        do_commit(txn);

        let rec = records(&storage).pop().expect("record");
        assert!(rec.body.dropped.contains(&"t_other".to_string()));
        // A→B→A は全行の after-image（基底に同名があるので dropped と created を併載）。
        assert!(rec.body.dropped.contains(&"t_users".to_string()));
        assert!(rec.body.created.iter().any(|(n, _)| n == "t_users"));
        let users = change(&rec, "t_users");
        assert_eq!(
            users.upserts,
            vec![
                (b"a".to_vec(), b"1".to_vec()),
                (b"b".to_vec(), b"2".to_vec())
            ]
        );
        assert!(rec.body.tables.iter().all(|t| t.name != "t_new"));
        assert!(!rec.body.dropped.contains(&"t_new".to_string()));
        assert!(rec.body.created.iter().all(|(n, _)| n != "t_new"));
    }

    /// Issue #3624: 表イベントの水位への切り詰め。`Renamed` の連鎖（a→b→c）と `Dropped` の混在で、
    /// 水位より前のイベントが順序どおり残り、後のイベントだけが落ちる。水位以上の指定は何も落とさない。
    /// 索引を作る前の見積もり（[`Size`]）は、記録の符号化と同じ長さの欄を数える。
    #[test]
    fn the_size_estimate_counts_the_same_bytes_as_the_record() {
        let change = TableChange {
            name: "t".to_string(),
            shape: 0,
            upserts: vec![(vec![0; 3], vec![0; 5]), (vec![0; 2], Vec::new())],
            removes: vec![vec![0; 7]],
        };
        let empty = TableChange {
            name: "t".to_string(),
            shape: 0,
            upserts: Vec::new(),
            removes: Vec::new(),
        };
        let size = Size {
            keys: 3,
            removes: 1,
            key_bytes: 12,
            values: 5,
        };
        assert_eq!(
            table_change_len(&change) - table_change_len(&empty),
            size.payload()
        );
    }

    #[test]
    fn rollback_capture_to_keeps_events_before_the_mark_in_order() {
        let (_g, storage) = enabled("change-log-event-mark");
        let txn = storage.begin_write_txn().expect("txn");
        {
            let mut t = CapturingTable::open(&txn, USERS).expect("open");
            t.insert("a", b"1".as_slice()).expect("insert");
        }
        assert_eq!(capture_mark(&txn).events, 0);
        rename_table(&txn, USERS, RENAMED).expect("rename a->b");
        let mark = capture_mark(&txn);
        assert_eq!(mark.events, 1);
        rename_table(&txn, RENAMED, OTHER).expect("rename b->c");
        delete_table(&txn, OTHER).expect("drop c");
        let latest = capture_mark(&txn);
        assert_eq!(latest.events, 3);
        rollback_capture_to(&txn, latest);
        assert_eq!(capture_mark(&txn).events, 3);
        rollback_capture_to(&txn, mark);
        let events = frame_for(&txn).expect("frame").lock().events.clone();
        assert_eq!(
            events,
            vec![TableEvent::Renamed {
                from: USERS.name().into(),
                to: RENAMED.name().into()
            }]
        );
        txn.abort().expect("abort");
    }

    fn limited_frame(max_keys: usize, max_key_bytes: usize, max_events: usize) -> CaptureFrame {
        CaptureFrame::new(CaptureLimits {
            max_keys,
            max_key_bytes,
            max_events,
            ..CaptureLimits::default()
        })
    }

    fn noted(f: &CaptureFrame, table: &str) -> Vec<Vec<u8>> {
        f.lock()
            .keys
            .get(table)
            .map_or_else(Vec::new, |n| n.keys.keys().cloned().collect())
    }

    /// Issue #3709: 水位より後に初めて積まれたキーだけが外れ、件数とバイト数が正確に戻る。
    /// savepoint の前後で同じキーを書いた場合は前の通番で残る。同じ水位への複数回の戻しは冪等。
    #[test]
    fn rollback_capture_to_removes_only_keys_first_noted_after_the_mark() {
        let f = limited_frame(100, 1000, 100);
        f.note_key("a", b"k1");
        f.note_key("b", b"kk1");
        let mark = f.mark();
        f.note_key("a", b"k1");
        f.note_key("a", b"k2");
        f.note_key("c", b"zzzz");
        {
            let st = f.lock();
            assert_eq!((st.key_count, st.key_bytes), (4, 11));
        }
        for _ in 0..2 {
            f.rollback_to(mark);
            assert_eq!(noted(&f, "a"), vec![b"k1".to_vec()]);
            assert_eq!(noted(&f, "b"), vec![b"kk1".to_vec()]);
            assert!(!f.lock().keys.contains_key("c"));
            let st = f.lock();
            assert_eq!((st.key_count, st.key_bytes), (2, 5));
        }
        // 戻した後に同じキーを書き直すと、また水位より後として数える。
        f.note_key("a", b"k2");
        f.rollback_to(mark);
        assert_eq!(noted(&f, "a"), vec![b"k1".to_vec()]);
        // 水位 0 は全消去。
        f.rollback_to(CaptureMark::default());
        let st = f.lock();
        assert!(st.keys.is_empty());
        assert_eq!((st.key_count, st.key_bytes), (0, 0));
    }

    /// Issue #3709: キー数・キーのバイト数・イベント数の上限超過は、水位の後なら下り、戻した後の境界
    /// （上限ちょうどは通り、1 つ超えると超過）が保たれる。上限超過でも積んだ内容は捨てない。
    #[test]
    fn rollback_capture_to_lowers_limit_overflow_raised_after_the_mark() {
        type Fill = fn(&CaptureFrame, usize);
        let cases: [(CaptureFrame, Fill); 3] = [
            (limited_frame(3, 1000, 100), |f, i| {
                f.note_key("t", format!("{i:02}").as_bytes())
            }),
            (limited_frame(100, 6, 100), |f, i| {
                f.note_key("t", format!("{i:02}").as_bytes())
            }),
            (limited_frame(100, 1000, 3), |f, i| {
                f.note_event(TableEvent::Dropped(format!("d{i}").into()))
            }),
        ];
        for (f, fill) in cases {
            fill(&f, 0);
            let mark = f.mark();
            // 前の内容が残るまま、水位の後で上限を超える。
            for i in 1..10 {
                fill(&f, i);
            }
            assert!(f.lock().limit_overflow);
            f.rollback_to(mark);
            assert!(!f.lock().limit_overflow);
            let (count, events) = {
                let st = f.lock();
                (st.key_count, st.events.len())
            };
            assert_eq!(count + events, 1, "the content before the mark remains");
            // 上限ちょうどまで積める。
            fill(&f, 50);
            fill(&f, 51);
            assert!(!f.lock().limit_overflow);
            // 1 つ超えると超過。
            fill(&f, 52);
            assert!(f.lock().limit_overflow);
        }
    }

    /// Issue #3709: savepoint の時点で超過済みなら戻しても超過のまま。戻せない原因（`broken`）も下りない。
    #[test]
    fn rollback_capture_to_keeps_overflow_from_before_the_mark_and_broken() {
        let f = limited_frame(2, 1000, 100);
        for k in [b"a", b"b", b"c"] {
            f.note_key("t", k);
        }
        let mark = f.mark();
        assert!(mark.overflowed);
        f.rollback_to(mark);
        assert!(f.lock().limit_overflow);

        let g = limited_frame(100, 1000, 100);
        let mark = g.mark();
        g.note_key("t", b"a");
        CaptureFrame::mark_broken(&mut g.lock());
        g.rollback_to(mark);
        assert!(g.lock().broken);
        // 汚染されたロックも戻せない原因として扱う。
        let h = Arc::new(limited_frame(100, 1000, 100));
        let h2 = Arc::clone(&h);
        let _ = std::thread::spawn(move || {
            let _g = h2.state.lock().unwrap();
            panic!("poison");
        })
        .join();
        let mark = CaptureMark::default();
        h.rollback_to(mark);
        assert!(h.lock().broken);
    }

    /// 組み立て段の大きさ計算（`payload_len`）が、エンコーダの出力と一致する（2 重管理にしない）。
    #[test]
    fn payload_len_matches_the_encoder_output() {
        let body = RecordBody {
            dropped: vec!["t_a".to_string(), "t_long_name".to_string()],
            created: vec![("t_c".to_string(), 3)],
            tables: vec![
                TableChange {
                    name: "t_x".to_string(),
                    shape: 1,
                    upserts: vec![(b"k1".to_vec(), b"value".to_vec()), (b"k".to_vec(), vec![])],
                    removes: vec![b"gone".to_vec(), vec![]],
                },
                TableChange {
                    name: "t_y".to_string(),
                    shape: 0,
                    upserts: vec![],
                    removes: vec![],
                },
            ],
        };
        let encoded = encode_payload(&body, usize::MAX).expect("encode");
        assert_eq!(payload_len(&body), encoded.len());
        assert_eq!(payload_len(&RecordBody::default()), PAYLOAD_FIXED_LEN);
        // 上限ちょうどは符号化でき、1 小さい上限は拒否される。
        assert!(encode_payload(&body, encoded.len()).is_ok());
        assert!(encode_payload(&body, encoded.len() - 1).is_err());
    }

    /// 候補の要素数の数え方が `element_count`（レコード全体の数え方）と一致する。
    #[test]
    fn candidate_element_counts_match_element_count() {
        let img = AfterImage {
            shape: 1,
            upserts: vec![
                (b"a".to_vec(), b"1".to_vec()),
                (b"b".to_vec(), b"2".to_vec()),
            ],
            removes: vec![b"c".to_vec()],
        };
        let keys_body = RecordBody {
            tables: vec![into_change("t", img.clone()).expect("change")],
            ..RecordBody::default()
        };
        assert_eq!(keys_elems(&img), element_count(&keys_body).expect("count"));
        let full_body = RecordBody {
            dropped: vec!["t".to_string()],
            created: vec![("t".to_string(), 1)],
            tables: vec![into_change("t", img.clone()).expect("change")],
        };
        assert_eq!(full_elems(&img), element_count(&full_body).expect("count"));
    }

    /// 表現の選択規則: 両方収まるなら符号化後の大きさと要素数の両方で全行記録以下のときだけ Keys 記録。
    /// 片方だけ収まるならそれ。どちらも収まらなければ `None`。
    #[test]
    fn choose_representation_follows_the_rule() {
        let c = |enc, elems| Some(Candidate { enc, elems });
        use Representation::{Full, Keys};
        assert_eq!(choose_representation(c(10, 5), c(20, 8)), Some(Keys));
        assert_eq!(choose_representation(c(20, 5), c(10, 8)), Some(Full));
        assert_eq!(choose_representation(c(10, 9), c(20, 8)), Some(Full));
        assert_eq!(choose_representation(c(10, 8), c(10, 8)), Some(Keys));
        assert_eq!(choose_representation(c(10, 5), None), Some(Keys));
        assert_eq!(choose_representation(None, c(10, 5)), Some(Full));
        assert_eq!(choose_representation(None, None), None);
    }

    #[test]
    fn rename_to_a_new_name_becomes_drop_plus_full_create() {
        let (_g, storage) = enabled("change-log-rename");
        let txn = storage.begin_write_txn().expect("txn");
        {
            let mut t = CapturingTable::open(&txn, USERS).expect("open");
            t.insert("a", b"1".as_slice()).expect("insert");
        }
        do_commit(txn);
        let txn = storage.begin_write_txn().expect("txn");
        rename_table(&txn, USERS, RENAMED).expect("rename");
        do_commit(txn);
        let rec = records(&storage).pop().expect("record");
        assert_eq!(rec.body.dropped, vec!["t_users".to_string()]);
        assert_eq!(
            rec.body.created,
            vec![("t_renamed".to_string(), SHAPE_STR_BYTES)]
        );
        assert_eq!(
            change(&rec, "t_renamed").upserts,
            vec![(b"a".to_vec(), b"1".to_vec())]
        );
    }

    // ---- コミットの原子性・fail-closed ----

    #[test]
    fn rejected_prepare_leaves_no_record_no_data_and_no_generation_change() {
        let path = unique_db_path("change-log-atomic");
        let _guard = CleanupGuard(path.clone());
        let mut storage = super::super::Storage::open(&path).expect("open");
        storage
            .enable_change_log_with(CaptureLimits {
                max_keys: 2,
                ..CaptureLimits::default()
            })
            .expect("enable");
        let before = storage.current_generation().expect("gen");
        let txn = storage.begin_write_txn().expect("txn");
        {
            let mut t = CapturingTable::open(&txn, USERS).expect("open");
            for k in ["a", "b", "c"] {
                t.insert(k, b"v".as_slice()).expect("insert");
            }
        }
        // frame の上限超過は commit 前に拒否される（durable な書き込みは無い）。
        let err = commit_result(txn).expect_err("must reject");
        assert!(matches!(err, StorageError::CommitFootprintUnrecordable));
        assert_eq!(storage.current_generation().expect("gen"), before);
        assert!(records(&storage).is_empty());
        let read = storage.db.begin_read().expect("read");
        assert!(matches!(
            read.open_table(USERS),
            Err(redb::TableError::TableDoesNotExist(_))
        ));
        // 拒否の後も次の commit は成功し、LSN は連続する。
        drop(read);
        let txn = storage.begin_write_txn().expect("txn");
        {
            let mut t = CapturingTable::open(&txn, USERS).expect("open");
            t.insert("a", b"v".as_slice()).expect("insert");
        }
        do_commit(txn);
        let recs = records(&storage);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].header.lsn, before + 1);
    }

    #[test]
    fn aborted_transaction_leaves_no_record() {
        let (_g, storage) = enabled("change-log-abort");
        let txn = storage.begin_write_txn().expect("txn");
        {
            let mut t = CapturingTable::open(&txn, USERS).expect("open");
            t.insert("a", b"v".as_slice()).expect("insert");
        }
        txn.abort().expect("abort");
        assert!(records(&storage).is_empty());
    }

    #[test]
    fn bump_generation_and_commit_path_also_appends_the_record() {
        let (_g, storage) = enabled("change-log-bump-path");
        let txn = storage.begin_write_txn().expect("txn");
        {
            let mut t = CapturingTable::open(&txn, USERS).expect("open");
            t.insert("a", b"v".as_slice()).expect("insert");
        }
        super::super::bump_generation_and_commit(txn).expect("commit");
        let recs = records(&storage);
        assert_eq!(recs.len(), 1);
        assert_eq!(
            recs[0].header.lsn,
            storage.current_generation().expect("gen")
        );
        assert_eq!(change(&recs[0], "t_users").upserts.len(), 1);
    }

    #[test]
    fn maintenance_commit_does_not_advance_the_generation_or_emit_a_record() {
        let (_g, storage) = enabled("change-log-maintenance");
        let before = storage.current_generation().expect("gen");
        let txn = storage.begin_write_txn().expect("txn");
        {
            let mut meta = txn.open_table(META_TABLE).expect("meta");
            meta.insert("probe", b"1".as_slice()).expect("insert");
        }
        commit_maint(txn).expect("commit");
        assert_eq!(storage.current_generation().expect("gen"), before);
        assert!(records(&storage).is_empty());
    }

    #[test]
    fn oversized_after_images_are_rejected_before_commit() {
        let path = unique_db_path("change-log-payload-cap");
        let _guard = CleanupGuard(path.clone());
        let mut storage = super::super::Storage::open(&path).expect("open");
        storage
            .enable_change_log_with(CaptureLimits {
                max_payload_bytes: 64,
                ..CaptureLimits::default()
            })
            .expect("enable");
        let txn = storage.begin_write_txn().expect("txn");
        {
            let mut t = CapturingTable::open(&txn, USERS).expect("open");
            t.insert("a", vec![0u8; 256].as_slice()).expect("insert");
        }
        assert!(matches!(
            commit_result(txn),
            Err(StorageError::CommitFootprintUnrecordable)
        ));
        assert!(records(&storage).is_empty());
    }

    // ---- 無効時 ----

    #[test]
    fn disabled_storage_allocates_no_frame_and_writes_no_log_table() {
        let path = unique_db_path("change-log-disabled");
        let _guard = CleanupGuard(path.clone());
        let storage = super::super::Storage::open(&path).expect("open");
        assert!(storage.change_log_identity().is_none());
        let txn = storage.begin_write_txn().expect("txn");
        assert!(txn.capture.is_none());
        {
            let mut t = CapturingTable::open(&txn, USERS).expect("open");
            assert!(!t.is_capturing());
            t.insert("a", b"v".as_slice()).expect("insert");
        }
        do_commit(txn);
        // 変更ログの表（本体・メタ）は作られない。
        let read = storage.db.begin_read().expect("read");
        let names: Vec<String> = read
            .list_tables()
            .expect("list")
            .map(|h| h.name().to_string())
            .collect();
        assert!(names.iter().all(|n| !is_excluded_table(n)), "{names:?}");
    }

    // ---- SQL・カタログからの名前解決 ----

    #[test]
    fn change_log_tables_are_not_resolvable_from_sql_or_the_catalog() {
        use crate::core::EngineCore;
        use crate::policy::PolicyContext;
        use crate::sql::mode::SessionState;
        use crate::storage::Visibility;

        let path = unique_db_path("change-log-name-resolution");
        let _guard = CleanupGuard(path.clone());
        let mut storage = super::super::Storage::open(&path).expect("open");
        storage.enable_change_log().expect("enable");
        let core = EngineCore::from_storage(storage, Box::new(crate::kernel::CpuScalarProvider));
        let ctx =
            PolicyContext::with_visibilities("alice", [Visibility::Public, Visibility::Private])
                .expect("ctx");

        // 本体表・メタ表は SQL の relation として解決されない（未定義の表として拒否される）。
        for name in [CHANGE_LOG_TABLE_NAME, CHANGE_LOG_META_TABLE_NAME] {
            for sql in [
                format!("SELECT * FROM {name} LIMIT 1"),
                format!("SELECT * FROM public.{name} LIMIT 1"),
            ] {
                let err = core
                    .execute_sql(&ctx, &sql)
                    .expect_err("must not resolve a change log table");
                assert_eq!(err.wire_code(), "42P01", "{sql}");
            }
        }
        // カタログの一覧にも現れない。
        let listed = core.storage_for_test().list_tables().expect("list");
        assert!(listed.iter().all(|n| !is_excluded_table(n)), "{listed:?}");
        let _ = SessionState::default();
    }

    #[test]
    fn user_tables_named_like_the_log_tables_do_not_collide_with_them() {
        use crate::core::EngineCore;
        use crate::policy::PolicyContext;
        use crate::sql::mode::SessionState;
        use crate::storage::Visibility;

        let path = unique_db_path("change-log-name-collision");
        let _guard = CleanupGuard(path.clone());
        let mut storage = super::super::Storage::open(&path).expect("open");
        storage.enable_change_log().expect("enable");
        let core = EngineCore::from_storage(storage, Box::new(crate::kernel::CpuScalarProvider));
        let ctx =
            PolicyContext::with_visibilities("alice", [Visibility::Public, Visibility::Private])
                .expect("ctx");
        let mut session = SessionState::default();
        session.allow_ddl();
        for name in [CHANGE_LOG_TABLE_NAME, CHANGE_LOG_META_TABLE_NAME] {
            core.execute_sql_in_session(
                &ctx,
                &mut session,
                &format!(
                    "CREATE TABLE {name} (id BIGINT PRIMARY KEY, embedding VECTOR(2) NOT NULL)"
                ),
            )
            .expect("a user table may use the name");
        }
        for (i, name) in [CHANGE_LOG_TABLE_NAME, CHANGE_LOG_META_TABLE_NAME]
            .iter()
            .enumerate()
        {
            core.execute_sql_in_session(
                &ctx,
                &mut session,
                &format!(
                    "INSERT INTO {name} (id, embedding) VALUES (1, '[0.1,0.2]') \
                     USING OPERATION_ID 'op-collision-{i}'"
                ),
            )
            .expect("insert into the user table");
        }
        // 利用者の表は redb 上では別名（接頭辞つき）で、本体表の内容を汚さない。
        let recs = records(core.storage_for_test());
        assert!(!recs.is_empty());
        for r in &recs {
            for (n, _) in &r.body.created {
                assert!(!is_excluded_table(n), "{n}");
            }
            for t in &r.body.tables {
                assert!(!is_excluded_table(&t.name), "{}", t.name);
            }
        }
        let user_physical: Vec<String> = recs
            .iter()
            .flat_map(|r| r.body.created.iter().map(|(n, _)| n.clone()))
            .filter(|n| n.contains(CHANGE_LOG_TABLE_NAME) || n.contains(CHANGE_LOG_META_TABLE_NAME))
            .collect();
        assert!(
            !user_physical.is_empty(),
            "the user tables must be recorded under their own names"
        );
    }

    // ---- 追加の検証（レビュー対応）----

    #[test]
    fn decode_enforces_the_element_budget() {
        let bytes = encode_record(&header(), &body(), usize::MAX).expect("encode");
        // body() の要素数は 5（dropped・created・tables・upserts・removes が各 1）。
        assert!(decode_record_with(&bytes, usize::MAX, 5).is_ok());
        assert_eq!(
            decode_record_with(&bytes, usize::MAX, 4),
            Err(DecodeError::Malformed)
        );
        assert_eq!(
            decode_record_with(&bytes, usize::MAX, 0),
            Err(DecodeError::Malformed)
        );
    }

    #[test]
    fn savepoint_capture_ignores_the_log_tables() {
        use super::super::table_image::{capture, Capture, Meter};
        let (_g, storage) = enabled("change-log-savepoint-capture");
        let txn = storage.begin_write_txn().expect("txn");
        {
            let mut t = CapturingTable::open(&txn, USERS).expect("open");
            t.insert("a", b"1".as_slice()).expect("insert");
        }
        do_commit(txn);
        // 書き込み Tx の中でログ表・メタ表を直接書き換えても、savepoint の差分には現れない
        // （ログの行数・内容に依存しない）。
        let txn = storage.begin_write_txn().expect("txn");
        {
            let mut log = txn.open_table(CHANGE_LOG_TABLE).expect("log");
            for lsn in 1_000_000..1_000_050u64 {
                log.insert(lsn, b"x".as_slice()).expect("insert");
            }
            let mut meta = txn.open_table(META_TABLE).expect("meta");
            meta.insert("probe", b"1".as_slice()).expect("insert");
        }
        let committed = storage.db.begin_read().expect("read");
        let mut meter = Meter::new(usize::MAX, None);
        match capture(&txn, &committed, &mut meter).expect("capture") {
            Capture::Image(img) => assert!(img.is_empty()),
            Capture::Gate => panic!("unexpected gate"),
        }
    }

    #[test]
    fn export_snapshot_keeps_the_db_identity() {
        let (_g, storage) = enabled("change-log-snapshot-identity");
        let txn = storage.begin_write_txn().expect("txn");
        {
            let mut t = CapturingTable::open(&txn, USERS).expect("open");
            t.insert("a", b"1".as_slice()).expect("insert");
        }
        do_commit(txn);
        // 出力先の親は共有でない（0700）ディレクトリにする（Issue #3135）。
        let dest_dir = crate::test_util::temp_db::TempDir::new("change-log-snapshot-copy");
        let dest = dest_dir.path().join("copy.redb");
        storage.export_snapshot(&dest).expect("export");
        let mut copy = super::super::Storage::open(&dest).expect("open copy");
        copy.enable_change_log().expect("enable on copy");
        // 同じ DB 識別子と timeline が残る（base backup とログを結びつける）。
        assert_eq!(copy.change_log_identity(), storage.change_log_identity());
        assert_eq!(records(&copy).len(), records(&storage).len());
    }

    #[test]
    fn disabled_storage_never_touches_the_registry_or_picks_a_foreign_frame() {
        let (_g, enabled_storage) = enabled("change-log-mixed-enabled");
        let path = unique_db_path("change-log-mixed-disabled");
        let _g2 = CleanupGuard(path.clone());
        let disabled_storage = super::super::Storage::open(&path).expect("open");

        let txn_e = enabled_storage.begin_write_txn().expect("txn e");
        let txn_d = disabled_storage.begin_write_txn().expect("txn d");
        let mut te = CapturingTable::open(&txn_e, USERS).expect("open e");
        assert!(te.is_capturing());
        te.insert("a", b"1".as_slice()).expect("insert");

        // 有効な Storage の frame が登録されている間も、無効な側は登録簿の Mutex を取らず None。
        let before = REGISTRY_LOCKS.with(|c| c.get());
        let mut td = CapturingTable::open(&txn_d, USERS).expect("open d");
        td.insert("b", b"2".as_slice()).expect("insert");
        assert!(!td.is_capturing());
        assert_eq!(REGISTRY_LOCKS.with(|c| c.get()), before);
        drop(td);
        drop(te);

        do_commit(txn_d);
        do_commit(txn_e);
        // 無効側のキーは有効側のレコードに混ざらない。
        let recs = records(&enabled_storage);
        let c = change(&recs[0], "t_users");
        assert_eq!(c.upserts, vec![(b"a".to_vec(), b"1".to_vec())]);
        assert!(records(&disabled_storage).is_empty());
    }

    fn registered(addr: usize) -> bool {
        slot_present(addr) || frames_lock().contains_key(&addr)
    }

    #[test]
    fn registration_is_released_before_the_box_is_freed() {
        use super::super::CommitTxn;
        let (_g, storage) = enabled("change-log-release-order");

        // split_for_commit の直後（Box 解放済み）には、元のアドレスは引けない。
        let txn = storage.begin_write_txn().expect("txn");
        let addr = addr_of(&txn);
        assert!(registered(addr));
        let parts = txn.split_for_commit();
        assert!(!slot_present(addr));
        assert!(!frames_lock().contains_key(&addr));
        // 登録解除後でも prepare（session 直接）は動く。
        let capture = parts.capture.as_ref().expect("capture");
        assert!(!capture.has_pending_changes());
        drop(parts);
        assert!(!registered(addr));

        // commit せず drop（abort 経路・通常 drop）でも外れる。
        let txn = storage.begin_write_txn().expect("txn");
        let addr = addr_of(&txn);
        assert!(registered(addr));
        txn.abort().expect("abort");
        assert!(!registered(addr));
        let txn = storage.begin_write_txn().expect("txn");
        let addr = addr_of(&txn);
        drop(txn);
        assert!(!registered(addr));

        // 解除は冪等で、カウンタを二重に減らさない（他テストと並行するため絶対値ではなく、
        // 引き算の下回り＝巨大値になっていないことと、解除後の新規登録が引けることで判定する）。
        let mut txn = storage.begin_write_txn().expect("txn");
        let addr = addr_of(&txn);
        if let Some(c) = txn.capture.as_mut() {
            c.release_registration();
            c.release_registration();
        }
        assert!(!registered(addr));
        assert!(ACTIVE_FRAMES.load(Ordering::Relaxed) < usize::MAX / 2);
        drop(txn);
        let txn = storage.begin_write_txn().expect("txn");
        assert!(registered(addr_of(&txn)));
        drop(txn);
        assert!(ACTIVE_FRAMES.load(Ordering::Relaxed) < usize::MAX / 2);
    }

    #[test]
    fn maintenance_commit_refuses_to_drop_pending_captures() {
        let (_g, storage) = enabled("change-log-maintenance-pending");
        let before = storage.current_generation().expect("gen");
        let txn = storage.begin_write_txn().expect("txn");
        {
            let mut t = CapturingTable::open(&txn, USERS).expect("open");
            t.insert("a", b"1".as_slice()).expect("insert");
        }
        assert!(matches!(
            commit_maint(txn),
            Err(StorageError::CommitFootprintUnrecordable)
        ));
        // 拒否は commit 前で、データも世代も動かない。
        assert_eq!(storage.current_generation().expect("gen"), before);
        let read = storage.db.begin_read().expect("read");
        assert!(matches!(
            read.open_table(USERS),
            Err(redb::TableError::TableDoesNotExist(_))
        ));
        // 表の削除イベントだけでも拒否する。
        drop(read);
        let txn = storage.begin_write_txn().expect("txn");
        delete_table(&txn, USERS).expect("delete");
        assert!(matches!(
            commit_maint(txn),
            Err(StorageError::CommitFootprintUnrecordable)
        ));
    }

    #[test]
    fn record_at_the_element_limit_round_trips_and_one_over_is_refused() {
        let b = body();
        let n = element_count(&b).expect("count");
        assert_eq!(n, 5);
        let bytes = encode_record_with(&header(), &b, usize::MAX, n).expect("at the limit");
        assert!(decode_record_with(&bytes, usize::MAX, n).is_ok());
        assert_eq!(
            encode_record_with(&header(), &b, usize::MAX, n - 1),
            Err(EncodeError)
        );
        assert_eq!(
            decode_record_with(&bytes, usize::MAX, n - 1),
            Err(DecodeError::Malformed)
        );
    }

    #[test]
    fn prepare_refuses_records_over_the_element_limit_and_accepts_the_exact_limit() {
        let write = |storage: &super::super::Storage| {
            let txn = storage.begin_write_txn().expect("txn");
            {
                let mut t = CapturingTable::open(&txn, USERS).expect("open");
                t.insert("a", b"1".as_slice()).expect("insert");
            }
            commit_result(txn)
        };
        // 最初の commit のレコードは、作成 2・変更表 2・upsert 2 の 6 要素。
        let path = unique_db_path("change-log-element-limit");
        let _guard = CleanupGuard(path.clone());
        let mut storage = super::super::Storage::open(&path).expect("open");
        storage
            .enable_change_log_with(CaptureLimits {
                max_record_elements: 5,
                ..CaptureLimits::default()
            })
            .expect("enable");
        let before = storage.current_generation().expect("gen");
        assert!(matches!(
            write(&storage),
            Err(StorageError::CommitFootprintUnrecordable)
        ));
        assert_eq!(storage.current_generation().expect("gen"), before);
        assert!(records(&storage).is_empty());
        let read = storage.db.begin_read().expect("read");
        assert!(matches!(
            read.open_table(USERS),
            Err(redb::TableError::TableDoesNotExist(_))
        ));
        drop(read);

        let path2 = unique_db_path("change-log-element-limit-exact");
        let _guard2 = CleanupGuard(path2.clone());
        let mut exact = super::super::Storage::open(&path2).expect("open");
        exact
            .enable_change_log_with(CaptureLimits {
                max_record_elements: 6,
                ..CaptureLimits::default()
            })
            .expect("enable");
        write(&exact).expect("exact limit commits");
        let bytes = {
            let read = exact.db.begin_read().expect("read");
            let table = read.open_table(CHANGE_LOG_TABLE).expect("log");
            let v = table
                .iter()
                .expect("iter")
                .next()
                .expect("row")
                .expect("e")
                .1;
            v.value().to_vec()
        };
        assert!(decode_record_with(&bytes, usize::MAX, 6).is_ok());
    }

    /// 無効時のハンドルは素の `Table` に捕捉の保持枠（`Option<TableCapture>`）が足されただけで、
    /// open は frame を引かず（`capture` が `None`）、書き込みごとの追加コストは分岐 1 つ。
    #[test]
    fn disabled_handle_only_adds_the_capture_slot() {
        let extra = std::mem::size_of::<CapturingTable<'static, &str, &[u8]>>()
            - std::mem::size_of::<redb::Table<'static, &str, &[u8]>>();
        assert!(extra >= std::mem::size_of::<Option<TableCapture>>());
        assert!(extra <= 32, "capture slot must stay small, got {extra}");

        let path = unique_db_path("change-log-disabled-handle");
        let _guard = CleanupGuard(path.clone());
        let storage = super::super::Storage::open(&path).expect("open");
        let txn = storage.begin_write_txn().expect("txn");
        let t = CapturingTable::open(&txn, USERS).expect("open");
        assert!(!t.is_capturing());
    }

    // ---- 層 2: commit 前の検査（D1）----

    fn gen_table_def() -> TableDefinition<'static, &'static str, u64> {
        crate::catalog::TABLE_GENERATION_TABLE
    }

    /// 捕捉を通らない `delete_table`・`rename_table` は、イベントが無いので commit 前に拒否される。
    #[test]
    fn uncaptured_drop_or_rename_is_rejected_before_commit() {
        for rename in [false, true] {
            let (_g, storage) = enabled("change-log-l2-bypass-table-op");
            let txn = storage.begin_write_txn().expect("txn");
            {
                let mut t = CapturingTable::open(&txn, USERS).expect("open");
                t.insert("a", b"1".as_slice()).expect("insert");
            }
            do_commit(txn);
            let before = storage.current_generation().expect("gen");

            let txn = storage.begin_write_txn().expect("txn");
            if rename {
                txn.rename_table(USERS, RENAMED).expect("raw rename");
            } else {
                txn.delete_table(USERS).expect("raw delete");
            }
            let err = commit_result(txn).expect_err("must reject");
            assert!(matches!(err, StorageError::CommitFootprintUnrecordable));
            assert_eq!(storage.current_generation().expect("gen"), before);
            assert_eq!(records(&storage).len(), 1);
        }
    }

    /// 世代が進んだ論理表の行ストアが、キーの積まれないまま行数を変えていれば拒否される。
    #[test]
    fn uncaptured_row_write_to_a_bumped_table_is_rejected() {
        let (_g, storage) = enabled("change-log-l2-bypass-rows");
        let physical = crate::catalog::user_rows_physical_name("ev");
        let def = crate::catalog::user_rows_table_def(&physical);
        let write_rows = |raw: bool| {
            let txn = storage.begin_write_txn().expect("txn");
            crate::catalog::bump_table_generation_in_txn(&txn, "ev").expect("bump");
            // SQL-38 の commit 記録（別機構）の足跡。本テストは変更ログの層 2 だけを切り出して見る。
            crate::storage::commit_log::note_table(&txn, "ev");
            if raw {
                let mut t = txn.open_table(def).expect("raw open");
                t.insert(("tenant", 9u64), b"x".as_slice()).expect("insert");
            } else {
                let mut t = CapturingTable::open(&txn, def).expect("open");
                t.insert(("tenant", 1u64), b"x".as_slice()).expect("insert");
            }
            commit_result(txn)
        };
        // 1 回目は捕捉つきで成功する（行ストアが基底に載る）。
        write_rows(false).expect("captured write commits");
        let before = storage.current_generation().expect("gen");
        let recs = records(&storage);
        assert_eq!(recs.len(), 1);
        assert_eq!(change(&recs[0], &physical).upserts.len(), 1);
        assert!(change(&recs[0], "table_generation")
            .upserts
            .iter()
            .any(|(k, _)| k == b"ev"));
        // 2 回目は素の open で行を足すので、キーが積まれず拒否される。
        let err = write_rows(true).expect_err("must reject");
        assert!(matches!(err, StorageError::CommitFootprintUnrecordable));
        assert_eq!(storage.current_generation().expect("gen"), before);
        assert_eq!(records(&storage).len(), 1);
        // 同じ手順でも捕捉を通せば通る（拒否の理由が層 2 の検査であることの対照）。
        write_rows(false).expect("captured write commits again");
        assert_eq!(records(&storage).len(), 2);
    }

    /// 世代カウンタの書き込みが捕捉を通っていなければ拒否される（捕捉を通せば同じ書き込みは通る）。
    #[test]
    fn uncaptured_generation_bump_is_rejected() {
        let (_g, storage) = enabled("change-log-l2-bypass-gen");
        let write = |raw: bool| {
            let txn = storage.begin_write_txn().expect("txn");
            if raw {
                let mut t = txn.open_table(gen_table_def()).expect("raw open");
                t.insert("ev", 1u64).expect("insert");
            } else {
                let mut t = CapturingTable::open(&txn, gen_table_def()).expect("open");
                t.insert("ev", 1u64).expect("insert");
            }
            // SQL-38 の commit 記録（別機構）の足跡。本テストは変更ログの層 2 だけを切り出して見る。
            crate::storage::commit_log::note_table(&txn, "ev");
            commit_result(txn)
        };
        let err = write(true).expect_err("must reject");
        assert!(matches!(err, StorageError::CommitFootprintUnrecordable));
        assert!(records(&storage).is_empty());
        write(false).expect("captured write commits");
        assert_eq!(records(&storage).len(), 1);
    }

    // ---- 書き込み点の移行（SQL 操作がレコードに載る）----

    /// 製品経路の SQL 操作（DDL・INSERT・UPDATE・DELETE・RENAME・DROP）が、ラッパ経由で 1 commit = 1 レコードに載り、
    /// LSN が連続し、層 2 の検査で誤って拒否されない。全面のオラクル試験は #3069。
    #[test]
    fn sql_operations_are_recorded_through_the_wrappers() {
        use crate::core::EngineCore;
        use crate::kernel::CpuScalarProvider;
        use crate::policy::PolicyContext;
        use crate::sql::mode::SessionState;
        use crate::storage::Visibility;

        let path = unique_db_path("change-log-sql");
        let _guard = CleanupGuard(path.clone());
        let ctx =
            PolicyContext::with_visibilities("tenant-a", [Visibility::Public, Visibility::Private])
                .expect("tenant");
        {
            let mut storage = super::super::Storage::open(&path).expect("open");
            storage.enable_change_log().expect("enable");
            let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
            let mut session = SessionState::default();
            session.allow_ddl();
            for sql in [
                "CREATE TABLE ev (id BIGINT PRIMARY KEY, embedding VECTOR(2))",
                "INSERT INTO ev (id, embedding) VALUES (1, '[0.1,0.2]') USING OPERATION_ID 'o-1'",
                "UPDATE ev SET embedding = '[0.3,0.4]' WHERE id = 1 USING OPERATION_ID 'o-2'",
                "DELETE FROM ev WHERE id = 1 USING OPERATION_ID 'o-3'",
                "ALTER TABLE ev RENAME TO ev2",
                "DROP TABLE ev2",
            ] {
                core.execute_sql_in_session(&ctx, &mut session, sql)
                    .unwrap_or_else(|e| panic!("{sql}: {:?}", e.wire_code()));
            }
        }
        let storage = super::super::Storage::open(&path).expect("reopen");
        let recs = records(&storage);
        assert!(recs.len() >= 6, "each write statement commits a record");
        for pair in recs.windows(2) {
            assert_eq!(pair[1].header.prev_lsn, pair[0].header.lsn, "LSN chain");
            assert_eq!(pair[1].header.lsn, pair[0].header.lsn + 1);
        }
        let rows_ev = crate::catalog::user_rows_physical_name("ev");
        let rows_ev2 = crate::catalog::user_rows_physical_name("ev2");
        let touches = |r: &ChangeRecord, name: &str| r.body.tables.iter().any(|t| t.name == name);
        // 行の挿入・更新・削除が行ストアの after-image に載る。
        let inserts: Vec<_> = recs.iter().filter(|r| touches(r, &rows_ev)).collect();
        assert!(inserts.len() >= 3, "insert, update and delete are recorded");
        assert!(inserts
            .iter()
            .any(|r| change(r, &rows_ev).upserts.len() == 1));
        assert!(inserts
            .iter()
            .any(|r| !change(r, &rows_ev).removes.is_empty()));
        // 世代の採番と表世代の bump が載る。
        assert!(recs.iter().all(|r| touches(r, GENERATION_TABLE.name())));
        // rename は旧名の dropped + 新名の created に分解され、DROP は dropped に載る。
        assert!(recs.iter().any(|r| {
            r.body.dropped.contains(&rows_ev) && r.body.created.iter().any(|(n, _)| *n == rows_ev2)
        }));
        assert!(recs.iter().any(|r| r.body.dropped.contains(&rows_ev2)));
    }
}
