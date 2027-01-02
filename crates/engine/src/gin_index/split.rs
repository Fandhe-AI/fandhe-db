//! GIN 索引を、書き込みとは別の commit で分けて作る（Issue #4669。設計記録: `docs/design/key-gin-index-rebuild.md`）。
//!
//! 途中の状態はマーカーの位置に置く「作りかけ」の値 `(次に読む rowid, 署名)` だけで表す。
//! - 不変条件: rowid がその位置より前の生存行は、エントリが全部ある。位置以降の行は後で読むので、書き手は保たない
//! - 安全性: 作りかけは版番号が違うので [`super::marker_matches`] を満たさない。読み取りは行の走査になる
//! - テナント境界: 読むのも書くのも、そのテナントの物理キーの範囲だけ

use super::*;
use crate::storage::change_log::Size;
use std::time::{Duration, Instant};

/// 作りかけの値の版番号。[`FORMAT_VERSION`] を上げれば、古い作りかけも一致しなくなる。
const PARTIAL_FORMAT_VERSION: u32 = 0x8000_0000 | FORMAT_VERSION;
/// 作りかけの値の、署名より前の長さ（版番号 4 + rowid 8）。
const PARTIAL_HEADER_LEN: usize = 12;
/// 1 commit の記録の大きさの目安。
const STEP_BYTES: usize = 4 * 1024 * 1024;
/// 変更ログの上限に対する 1 commit の割合の逆数。
const CAPTURE_SHARE: usize = 4;

pub(super) fn partial_marker(next: RowId, signature: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(PARTIAL_HEADER_LEN.saturating_add(signature.len()));
    out.extend_from_slice(&PARTIAL_FORMAT_VERSION.to_be_bytes());
    out.extend_from_slice(&next.to_index_raw().to_be_bytes());
    out.extend_from_slice(signature);
    out
}

pub(super) fn parse_partial(value: &[u8], signature: &[u8]) -> Option<RowId> {
    if value.get(..4)? != PARTIAL_FORMAT_VERSION.to_be_bytes().as_slice()
        || value.get(PARTIAL_HEADER_LEN..)? != signature
    {
        return None;
    }
    let next: [u8; 8] = value.get(4..PARTIAL_HEADER_LEN)?.try_into().ok()?;
    Some(RowId::from_index_raw(u64::from_be_bytes(next)))
}

fn key_len(tenant_id: &str, sub: &[u8]) -> usize {
    <(&str, &[u8]) as redb::Value>::as_bytes(&(tenant_id, sub)).len()
}

fn add(total: &mut Size, other: Size) {
    total.keys = total.keys.saturating_add(other.keys);
    total.removes = total.removes.saturating_add(other.removes);
    total.key_bytes = total.key_bytes.saturating_add(other.key_bytes);
    total.values = total.values.saturating_add(other.values);
}

/// 行 `id` のエントリを `new` にするときに [`apply_row`] が書く量。
fn change_size(
    index_table: &IndexTable<'_>,
    tenant_id: &str,
    id: RowId,
    new: &BTreeSet<Vec<u8>>,
) -> Result<Size, TenantWriteError> {
    let rev_sub = reverse_subkey(id);
    let old = match index_table
        .get((tenant_id, rev_sub.as_slice()))
        .map_err(storage_error)?
    {
        Some(guard) => Some(decode_reverse(guard.value())?),
        None => None,
    };
    let mut size = Size::default();
    if old.as_ref() == Some(new) || (old.is_none() && new.is_empty()) {
        return Ok(size);
    }
    let empty = BTreeSet::new();
    let old = old.as_ref().unwrap_or(&empty);
    let mut count = |sub: &[u8], remove: bool, value: usize| {
        let one = Size {
            keys: 1,
            removes: usize::from(remove),
            key_bytes: key_len(tenant_id, sub),
            values: value,
        };
        add(&mut size, one);
    };
    for entry in old.difference(new) {
        count(&posting_subkey(entry, id)?, true, 0);
    }
    for entry in new.difference(old) {
        count(&posting_subkey(entry, id)?, false, 0);
    }
    if new.is_empty() {
        count(&rev_sub, true, 0);
    } else {
        count(&rev_sub, false, encode_reverse(new)?.len());
    }
    Ok(size)
}

/// 作りかけの索引で、書いた行のうち位置より前の分を保つ量が 1 commit の残りに収まるか。偽なら、呼び出し元は
/// マーカーを消して無効へ戻す（索引が原因で書けない状態を残さない）。
#[allow(clippy::too_many_arguments)]
pub(super) fn can_maintain<R>(
    write_txn: &redb::WriteTransaction,
    row_table: &R,
    index_table: &IndexTable<'_>,
    schema: &TableSchema,
    target: &Target,
    id: &IndexId,
    written_ids: &[RowId],
    next: RowId,
    limits: &GinLimits,
) -> Result<bool, TenantWriteError>
where
    R: ReadableTable<(&'static str, u64), &'static [u8]>,
{
    let Some(room) = crate::index_build::headroom(write_txn, id) else {
        return Ok(true);
    };
    let tenant_id = id.tenant.as_str();
    let mut total = Size::default();
    for &row_id in written_ids {
        if row_id.to_index_raw() >= next.to_index_raw() {
            continue;
        }
        let entries = match row_table
            .get(row_key(tenant_id, row_id))
            .map_err(crate::catalog::CatalogError::from)?
        {
            Some(guard) => row_entries(schema, target, guard.value(), limits)?,
            None => BTreeSet::new(),
        };
        add(
            &mut total,
            change_size(index_table, tenant_id, row_id, &entries)?,
        );
    }
    if total.keys == 0 {
        return Ok(true);
    }
    if !room.fits(&total) || crate::index_build::was_refused_at(write_txn, id, total.keys) {
        return Ok(false);
    }
    if room.is_large(&total) {
        crate::index_build::maintained(write_txn, id.clone(), total.keys, total.values);
    }
    Ok(true)
}

/// [`advance`] の結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GinStep {
    /// 完成しているか、対象（表・索引の宣言）がもう無い。何も書いていない。
    Done,
    /// 進めた（commit が要る）。`complete` なら完成のマーカーまで書いた。
    Advanced { complete: bool },
}

/// 作り直しを 1 commit 分だけ進める。`constraint::rebuild` が、ほかに何も書いていない write txn で呼ぶ。
/// - 進み方: 無効なら残りのキーを消し、空になったら位置 0 から行を読む。行の終わりで完成のマーカーに替える
/// - 1 回の量はキー数と記録の大きさで切り、少なくとも 1 件のキーか 1 行は進む（位置が進むか残りのキーが減る）
/// - エラー: 1 件も進められない行（抽出の上限超え）は返し、呼び出し元がしばらく試さない
pub(crate) fn advance(
    write_txn: &redb::WriteTransaction,
    tenant_id: &str,
    table_name: &str,
    index_name: &str,
    time: Duration,
) -> Result<GinStep, TenantWriteError> {
    let started = Instant::now();
    let schema =
        match crate::catalog::require_table_schema_write_any_identity(write_txn, table_name) {
            Ok(schema) => schema,
            Err(CatalogError::TableNotFound(_)) => return Ok(GinStep::Done),
            Err(e) => return Err(e.into()),
        };
    let decls = crate::catalog::table_expression_decls_in_txn(write_txn, table_name)?;
    let Some(decl) = decls.gins.iter().find(|d| d.index_name == index_name) else {
        return Ok(GinStep::Done);
    };
    let target = resolve_target(&schema, decl)?;
    let sig = signature(&target)?;
    let row_table_name = user_rows_table_name(table_name);
    let row_table = write_txn
        .open_table_logged(user_rows_table_def(&row_table_name))
        .map_err(crate::catalog::map_row_table_error)?;
    let gin_table_name = user_gin_table_name(index_name);
    let mut index_table = write_txn
        .open_table_logged(user_gin_table_def(&gin_table_name))
        .map_err(table_error)?;

    let (mut max_keys, mut max_bytes) = (usize::MAX, STEP_BYTES);
    if let Some(limits) = index_table.capture_limits() {
        let share = |n: usize| (n / CAPTURE_SHARE).max(1);
        max_keys = share(limits.max_keys.min(limits.max_record_elements));
        max_bytes = max_bytes.min(share(limits.max_key_bytes.min(limits.max_payload_bytes)));
    }
    let over = |used: &Size| used.keys > max_keys || used.payload() > max_bytes;

    let mut used = Size::default();
    let state = match index_table
        .get((tenant_id, MARKER_SUBKEY.as_slice()))
        .map_err(storage_error)?
    {
        Some(guard) if marker_matches(guard.value(), &sig) => return Ok(GinStep::Done),
        Some(guard) => parse_partial(guard.value(), &sig),
        None => None,
    };
    let mut next = match state {
        Some(next) => next,
        None => {
            // 消し残しがある間は作りかけを置かない（古いエントリを完成の索引に混ぜない）。
            let mut victims: Vec<Vec<u8>> = Vec::new();
            let mut more = false;
            let start = std::ops::Bound::Included((tenant_id, [].as_slice()));
            let end = std::ops::Bound::Excluded((tenant_id, [0xffu8].as_slice()));
            for entry in index_table
                .range::<(&str, &[u8])>((start, end))
                .map_err(storage_error)?
            {
                let (k, _) = entry.map_err(storage_error)?;
                if !victims.is_empty() && (over(&used) || started.elapsed() >= time) {
                    more = true;
                    break;
                }
                let sub = k.value().1.to_vec();
                let one = Size {
                    keys: 1,
                    removes: 1,
                    key_bytes: key_len(tenant_id, &sub),
                    values: 0,
                };
                add(&mut used, one);
                victims.push(sub);
            }
            for sub in &victims {
                index_table
                    .remove((tenant_id, sub.as_slice()))
                    .map_err(storage_error)?;
            }
            if more {
                return Ok(GinStep::Advanced { complete: false });
            }
            RowId::from_index_raw(0)
        }
    };

    let limits = GinLimits::default();
    let mut complete = true;
    let mut done = 0usize;
    let start = std::ops::Bound::Included(row_key(tenant_id, next));
    let end = std::ops::Bound::Included(row_key(tenant_id, RowId::from_index_raw(u64::MAX)));
    for entry in row_table
        .range::<(&str, u64)>((start, end))
        .map_err(storage_error)?
    {
        let (k, v) = entry.map_err(storage_error)?;
        let (key_tenant, id) = split_row_key(k.value());
        if key_tenant != tenant_id {
            break;
        }
        // 位置は「まだ読んでいない行の rowid」なので、最大値の行でも桁あふれしない。
        let stop = |next: &mut RowId, complete: &mut bool| {
            *next = id;
            *complete = false;
        };
        if done > 0 && started.elapsed() >= time {
            stop(&mut next, &mut complete);
            break;
        }
        let entries = match row_entries(&schema, &target, v.value(), &limits) {
            Ok(entries) => entries,
            Err(e) if done == 0 && used.keys == 0 => return Err(e),
            Err(_) => {
                stop(&mut next, &mut complete);
                break;
            }
        };
        let mut with_row = used;
        add(
            &mut with_row,
            change_size(&index_table, tenant_id, id, &entries)?,
        );
        // 消し残しを消した後の 1 行目も数える（合わせて上限を超えると、消した分ごと取り消される）。
        if (done > 0 || used.keys > 0) && over(&with_row) {
            stop(&mut next, &mut complete);
            break;
        }
        apply_row(&mut index_table, tenant_id, id, &entries)?;
        used = with_row;
        done = done.saturating_add(1);
    }
    let marker = if complete {
        marker_value(&sig)
    } else {
        partial_marker(next, &sig)
    };
    index_table
        .insert((tenant_id, MARKER_SUBKEY.as_slice()), marker.as_slice())
        .map_err(storage_error)?;
    Ok(GinStep::Advanced { complete })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 作りかけの値は、完成の判定に一致しない（以前のバイナリも同じ判定なので、作り直すかマーカーを消す）。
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
        let value = partial_marker(RowId::from_index_raw(9), sig);
        for len in 0..value.len() {
            assert_eq!(parse_partial(&value[..len], sig), None, "{len}");
        }
        assert_eq!(parse_partial(&marker_value(sig), sig), None);
    }
}
