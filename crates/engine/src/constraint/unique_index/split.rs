//! 一意キー索引の作り直しを、小さい commit に分けて進める（TABLE-16、Issue #4661。設計記録:
//! `docs/design/unique-index-split-rebuild.md`）。
//!
//! 1 回の [`advance`] が 1 commit 分を進める。途中の状態は、マーカーの位置に置く「作りかけ」の値だけで表す。
//! - 不変条件: 作りかけの値 `(次に読む rowid, 署名)` があるとき、その rowid より前の生存行のキーは全部ある。
//!   完成時の条件を行の範囲で限ったものなので、行を書く経路は完成した索引と同じ規則のままで保たれる
//! - 安全性: 作りかけは [`super::marker_matches`] を満たさない（版番号が違う）。以前のバイナリを含め、
//!   作りかけの索引を一意性の判定や検索に使う経路は無い
//! - テナント境界: 読むのも書くのも `tenant_id` の範囲だけ

use super::*;
use std::time::{Duration, Instant};

/// 作りかけの値の版番号。[`FORMAT_VERSION`] を上げれば、古い作りかけも一致しなくなる。
const PARTIAL_FORMAT_VERSION: u32 = 0x8000_0000 | FORMAT_VERSION;

/// 作りかけの値の、署名より前の長さ（版番号 4 + rowid 8）。
const PARTIAL_HEADER_LEN: usize = 12;

/// 1 commit で読む行・書くキーのバイト数・writer を持つ時間の目安。
const STEP_ROWS: usize = 4096;
const STEP_KEY_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const STEP_TIME: Duration = Duration::from_secs(1);

/// 変更ログの上限に対する 1 commit の割合の逆数。記録には表の名前や長さの欄も入るため余裕を取る。
const CAPTURE_SHARE: usize = 4;

/// テナントの索引の状態。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum IndexState {
    Complete,
    /// 作りかけ。この rowid より前の生存行のキーは全部ある。
    Partial(RowId),
    /// 無い・宣言か版が違う。残っているキーは信用できない。
    Invalid,
}

pub(super) fn index_state(
    index_table: &IndexTable<'_>,
    tenant_id: &str,
    signature: &[u8],
) -> Result<IndexState, TenantWriteError> {
    let Some(guard) = index_table
        .get((tenant_id, MARKER_SUBKEY.as_slice()))
        .map_err(storage_error)?
    else {
        return Ok(IndexState::Invalid);
    };
    let value = guard.value();
    if marker_matches(value, signature) {
        return Ok(IndexState::Complete);
    }
    Ok(parse_partial(value, signature).map_or(IndexState::Invalid, IndexState::Partial))
}

fn partial_marker(next: RowId, signature: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(PARTIAL_HEADER_LEN.saturating_add(signature.len()));
    out.extend_from_slice(&PARTIAL_FORMAT_VERSION.to_be_bytes());
    out.extend_from_slice(&next.to_index_raw().to_be_bytes());
    out.extend_from_slice(signature);
    out
}

fn parse_partial(value: &[u8], signature: &[u8]) -> Option<RowId> {
    if value.get(..4)? != PARTIAL_FORMAT_VERSION.to_be_bytes().as_slice()
        || value.get(PARTIAL_HEADER_LEN..)? != signature
    {
        return None;
    }
    let next: [u8; 8] = value.get(4..PARTIAL_HEADER_LEN)?.try_into().ok()?;
    Some(RowId::from_index_raw(u64::from_be_bytes(next)))
}

/// 1 commit で進める量。
#[derive(Debug, Clone, Copy)]
pub(crate) struct StepBudget {
    rows: usize,
    keys: usize,
    bytes: usize,
    time: Duration,
}

impl StepBudget {
    /// `time` は行を読む時間（[`STEP_TIME`] 以下）。変更ログの上限が小さく設定されていれば、その中に収まる量まで
    /// 縮める。
    pub(crate) fn for_table(index_table: &IndexTable<'_>, time: Duration) -> Self {
        let mut out = Self {
            rows: STEP_ROWS,
            keys: usize::MAX,
            bytes: STEP_KEY_BYTES,
            time: time.min(STEP_TIME),
        };
        if let Some(limits) = index_table.capture_limits() {
            let share = |n: usize| (n / CAPTURE_SHARE).max(1);
            out.keys = share(limits.max_keys.min(limits.max_record_elements));
            out.bytes = out
                .bytes
                .min(share(limits.max_key_bytes.min(limits.max_payload_bytes)));
        }
        out
    }

    /// 1 回に消すキーの数。消す間は時計を読まないので、時間が短ければ同じ割合で減らす。
    fn clear_keys(&self) -> usize {
        let scaled = (CLEAR_CHUNK_LIMIT as u128).saturating_mul(self.time.as_micros())
            / STEP_TIME.as_micros().max(1);
        usize::try_from(scaled)
            .unwrap_or(CLEAR_CHUNK_LIMIT)
            .clamp(1, CLEAR_CHUNK_LIMIT)
            .min(self.keys)
    }

    fn is_spent(&self, rows: usize, keys: usize, bytes: usize) -> bool {
        rows >= self.rows || keys >= self.keys || bytes >= self.bytes
    }
}

/// [`advance`] の結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StepResult {
    /// 始めから完成していて、何も書いていない。
    AlreadyComplete,
    /// 進めた（commit が要る）。`complete` なら完成のマーカーまで書いた。
    Advanced { complete: bool },
}

/// 作り直しを 1 commit 分だけ進める。
/// - 前提: ほかに何も書いていない write トランザクションの中。呼び出し元が `Advanced` のときだけ commit する
/// - 進み方: 無効なら残りのキーを消し、空になったら位置 0 から行を読む。行の終わりで完成のマーカーに替える
/// - 1 回で少なくとも 1 件のキーか 1 行は進むので、繰り返せば必ず終わる
pub(crate) fn advance<R>(
    row_table: &R,
    index_table: &mut IndexTable<'_>,
    schema: &TableSchema,
    plan: &UniqueKeyPlan,
    compiled: Option<&CompiledIndexExpressions>,
    tenant_id: &str,
    budget: StepBudget,
) -> Result<StepResult, TenantWriteError>
where
    R: ReadableTable<(&'static str, u64), &'static [u8]>,
{
    let started = Instant::now();
    let signature = schema_signature(schema, plan, compiled)?;
    let (mut keys, mut bytes) = (0usize, 0usize);
    let mut next = match index_state(index_table, tenant_id, &signature)? {
        IndexState::Complete => return Ok(StepResult::AlreadyComplete),
        IndexState::Partial(next) => next,
        IndexState::Invalid => {
            let max_keys = budget.clear_keys();
            let cleared = clear_tenant_chunk(index_table, tenant_id, max_keys, budget.bytes)?;
            if cleared.more {
                return Ok(StepResult::Advanced { complete: false });
            }
            (keys, bytes) = (cleared.keys, cleared.bytes);
            RowId::from_index_raw(0)
        }
    };

    let mut complete = true;
    for (done, entry) in rows_from(row_table, tenant_id, next)?.enumerate() {
        let (k, v) = entry.map_err(storage_error)?;
        let (key_tenant, id) = split_row_key(k.value());
        if key_tenant != tenant_id {
            break;
        }
        // 1 行目は必ず読む（消したキーで予算を使い切っていても、位置を進める）。
        if done > 0 && (budget.is_spent(done, keys, bytes) || started.elapsed() >= budget.time) {
            next = id;
            complete = false;
            break;
        }
        check_progress(index_table, done)?;
        let (k, b) = index_row(
            row_table,
            index_table,
            schema,
            plan,
            compiled,
            tenant_id,
            id,
            v.value(),
        )?;
        keys = keys.saturating_add(k);
        bytes = bytes.saturating_add(b);
    }
    let marker = if complete {
        marker_value(&signature)
    } else {
        partial_marker(next, &signature)
    };
    put_marker(index_table, tenant_id, &marker)?;
    Ok(StepResult::Advanced { complete })
}

/// 今の文が書いた行のほかに残っている作り直しの量。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Remaining {
    /// 消すキーも読む行も無い（新しい表など）。
    Nothing,
    /// 文の中で作り終えてよい。
    Inline,
    /// 文の外で分けて作る。
    Split,
}

/// 作り直しの残りの量を測る。`limit` は文の中で作り終えてよい行数・消すキーの数（[`inline_limit`]）。
/// - 作りかけの索引は、少しでも残っていれば分けて作る（文の中で作ると、短い上限の下で同じ所を繰り返しうる）
/// - 書くキーのバイト数は行を読むまで分からないので、作りながら測る（[`exceeds_inline`]）
/// - `written_ids`（今の文が書いた行）は、作り直しの対象ではないので数えない
pub(super) fn remaining<R>(
    row_table: &R,
    index_table: &IndexTable<'_>,
    tenant_id: &str,
    state: IndexState,
    written_ids: &HashSet<RowId>,
    limit: usize,
) -> Result<Remaining, TenantWriteError>
where
    R: ReadableTable<(&'static str, u64), &'static [u8]>,
{
    let mut out = Remaining::Nothing;
    let (from, limit) = match state {
        IndexState::Complete => return Ok(Remaining::Nothing),
        IndexState::Partial(next) => (next, 0),
        IndexState::Invalid => {
            let start = std::ops::Bound::Included((tenant_id, [].as_slice()));
            let end = std::ops::Bound::Excluded((tenant_id, [0xffu8].as_slice()));
            let (mut keys, mut bytes) = (0usize, 0usize);
            for entry in index_table
                .range::<(&str, &[u8])>((start, end))
                .map_err(storage_error)?
            {
                let (k, v) = entry.map_err(storage_error)?;
                keys = keys.saturating_add(1);
                bytes = bytes
                    .saturating_add(k.value().1.len())
                    .saturating_add(v.value().len());
                if keys > limit || exceeds_inline(index_table, bytes) {
                    return Ok(Remaining::Split);
                }
                out = Remaining::Inline;
            }
            (RowId::from_index_raw(0), limit)
        }
    };
    let mut rows = 0usize;
    for entry in rows_from(row_table, tenant_id, from)? {
        let (k, _) = entry.map_err(storage_error)?;
        let (key_tenant, id) = split_row_key(k.value());
        if key_tenant != tenant_id {
            break;
        }
        if !written_ids.contains(&id) {
            rows = rows.saturating_add(1);
            if rows > limit {
                return Ok(Remaining::Split);
            }
            out = Remaining::Inline;
        }
    }
    Ok(out)
}

/// 文の中の作り直しで書く（消す）キーのバイト数が、1 commit の目安を超えたか。
pub(super) fn exceeds_inline(index_table: &IndexTable<'_>, bytes: usize) -> bool {
    bytes >= StepBudget::for_table(index_table, STEP_TIME).bytes
}

/// 文の中で作り終えてよい残りの行数・キー数。
const INLINE_LIMIT: usize = 1024;

/// [`remaining`] に渡す上限。変更ログの上限が小さければ、文の書き込みの分を残して縮める。
pub(super) fn inline_limit(index_table: &IndexTable<'_>, plan: &UniqueKeyPlan) -> usize {
    let keys_per_row = plan.ordinal_count().saturating_add(1);
    INLINE_LIMIT.min(StepBudget::for_table(index_table, STEP_TIME).keys / keys_per_row)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_partial_marker_round_trips_and_is_never_complete() {
        let sig = b"signature".as_slice();
        for raw in [0, 1, u64::MAX] {
            let next = RowId::from_index_raw(raw);
            let value = partial_marker(next, sig);
            assert_eq!(parse_partial(&value, sig), Some(next));
            assert!(!marker_matches(&value, sig));
            assert_eq!(parse_partial(&value, b"signaturf"), None);
        }
        // 切り詰め・完成の値は、作りかけとして読まない。
        let value = partial_marker(RowId::from_index_raw(9), sig);
        for len in 0..value.len() {
            assert_eq!(parse_partial(&value[..len], sig), None, "{len}");
        }
        assert_eq!(parse_partial(&marker_value(sig), sig), None);
    }
}
