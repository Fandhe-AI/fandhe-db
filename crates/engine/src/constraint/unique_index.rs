//! 永続一意索引（TABLE-16・TASK-204）。[`super::enforce_unique_keys_in_txn`] の実装本体。
//!
//! 一意性の検査を `user_uniq/{table}`（[`crate::catalog::user_uniq_table_def`]）への点照会で行い、
//! 1 文あたりのコストを書き込み行数・キー数に比例させる（テナントの保有行数には比例しない）。
//!
//! - 索引テーブルの物理レイアウト: キーは `(tenant_id, subkey)`。第 1 要素は常にサーバー側導出テナント（RLS-9・TABLE-12）。`subkey` は先頭 1 バイトで分ける。
//!   - `0x00`（[`MARKER_SUBKEY`]）: 構築済みマーカー。値は `[format_version: u32 BE][signature]`。`signature`（[`schema_signature`]）が宣言済み一意キー構成（列・型・式・部分索引の述語）と食い違えば次回の検査で再構築する。分割した作り直しの途中は、別の版番号の値を置く（[`split`]）。
//!   - `0x01`（[`forward_subkey`]）: `[0x01][ordinal: u16 BE][正準キー]`。値はそのキーを持つ行の rowid（u64 BE）。`ordinal` は [`super::key_specs`] の宣言順（主キー → UNIQUE 制約 → 式一意索引 → 部分 UNIQUE 索引）。
//!   - `0x02`（[`reverse_subkey`]）: `[0x02][id: u64 BE]`。値はその行が所有する正引きサブキー列（[`encode_reverse`]）。古い正引きの後片付けに使う。
//! - 正しさの不変条件（遅延検証）: マーカーが立つテナントでは、生存行の NULL でない各キー K に正引き `(tenant, K) → id` が必ず存在する。削除済み・キー変更済みの行を指す stale な正引きは許す。[`check_and_update`] は指された行を読み戻してキーを再計算し、一致すれば違反、不一致・不在なら stale として上書きする（読み戻しは 1 件あたり高々 1 行）。[`forget_rows_in_txn`] の後片付けは肥大化を防ぐ衛生措置で、判定の正しさには関与しない。
//! - テナント境界（RLS-9・RLS-10 (c)）: 書き込み側の照会・範囲走査・読み戻し・バックフィル・TRUNCATE の掃除は自テナントの `(tenant, ..)` 範囲に閉じ、他テナントの索引・行データには触れない。
//! - 読み取り側: `sql::pk_point` は候補を絞るためだけに他テナントを含む索引（マーカー・正引き）を読み取り専用で参照する（[`marker_valid_read_only`]・[`lookup_forward_read_only`]）。再構築も書き込みもせず、マーカーが無効なテナントは行テーブルの範囲走査へ縮退する。候補行は全走査と同じ可視性・TABLE-12 整合・`WHERE` の再評価を通るため、他テナントの `Private` 行は結果に現れない。
//! - 後方互換: 索引テーブルが無い既存 DB は、テナントの最初の書き込みでマーカー不在を検出し、自テナントの既存行だけを 1 回バックフィルする（その回のみ O(n)）。索引導入前のバイナリへ戻して書き込む運用は非対応（索引と行の不整合を検出する機構が無い）。

use super::{KeySpec, NullPolicy, UniqueKeyPlan};
use crate::catalog::{CatalogError, TableSchema};
use crate::sql::expression_key_index::CompiledIndexExpressions;
use crate::storage::change_log::{CaptureWriteTxn as _, CapturingTable};
use crate::storage::rowid::{row_key, split_row_key, RowId};
use crate::tenant::TenantWriteError;
use redb::{ReadableTable, TableHandle};
use std::collections::{HashMap, HashSet};

mod split;
pub(super) use split::{advance, StepBudget, StepResult, STEP_TIME};

/// 索引エントリの永続フォーマットバージョン。列宣言のシグネチャと合わせて
/// マーカーに書き込み、いずれかが変わった場合に自動再構築させる。
///
/// [`schema_signature`] や序数の構成を変えたら必ず bump する。バイト列の偶然の一致に頼らず、
/// 旧版のマーカーを fail-closed に無効化するため（据え置くと、新しい序数の正引きがバックフィル
/// されないまま「構築済み」と誤認され、強制漏れ＝fail-open になる）。無効化されたテナントは
/// 次回の書き込みで 1 回だけ再構築される。
///
/// 例外は、既存の宣言のシグネチャを 1 バイトも変えずに、これまで現れなかった値だけを足す場合。計算の版が
/// `ExprArith::Typed` の式・述語の印（Issue #4647。`super::UniqueKeyPlan::push_expression_signature`）が
/// これに当たる。版を上げると全テナントの全索引が作り直しになり、作り直しが commit の上限や
/// `statement_timeout` に当たる大きい表は、更新しただけで書き込めなくなる。
const FORMAT_VERSION: u32 = 4;

// [`check_and_update`] が行ストアを読み戻した回数（単体テスト専用の計測
// フック。Issue #1070 受け入れ条件 1「検査コストがテナントの保有行数に
// 比例しない」ことを、テナントの既存行数に依存しない環境非依存の証拠として
// 示すために使う。本番ビルドには含まれない）。`cargo test` はテストごとに
// 別スレッドで並列実行するため、プロセス全体で共有する `static` ではなく
// スレッドローカルにする（他のテストスレッドの呼び出しが計測値へ混入する
// 事故を構造的に防ぐ）。
#[cfg(test)]
thread_local! {
    pub(super) static ROW_TABLE_GET_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// `row_table.get` を呼ぶ直前に計測カウンタを増やす（`#[cfg(test)]` 限定）。
#[cfg(test)]
fn count_row_get() {
    ROW_TABLE_GET_COUNT.with(|c| c.set(c.get() + 1));
}

#[cfg(not(test))]
#[inline(always)]
fn count_row_get() {}

/// マーカーエントリのサブキー（本モジュール固有の名前空間バイト。§モジュール
/// ドキュメント「索引テーブルの物理レイアウト」参照）。
const MARKER_SUBKEY: [u8; 1] = [0x00];

/// 正引きエントリのサブキー先頭バイト。
const FORWARD_TAG: u8 = 0x01;

/// 逆引きエントリのサブキー先頭バイト。
const REVERSE_TAG: u8 = 0x02;

/// TRUNCATE のテナント範囲掃除・マーカー再構築前の索引無効化を 1 回の
/// `write_txn` 内で無制限に確保しないための、1 バッチあたりの収集件数上限
/// （coding-rust.md「長さフィールドは上限を検証してからアロケーションに使う」
/// 対応。上限に達したら一旦適用してから続きを収集する）。
const CLEAR_CHUNK_LIMIT: usize = 4096;

/// 内部矛盾（索引が破損している・呼び出し契約が破られている等、正常系では
/// 到達しないはずの状態）を fail-closed に拒否する固定文言のエラーへ包む。
/// 値・id・テナント名は含めない（他テナントの存在情報を漏らさない。
/// security.md P0）。
fn internal(message: &'static str) -> TenantWriteError {
    TenantWriteError::Catalog(CatalogError::Invalid(message.to_string()))
}

fn table_error(e: redb::TableError) -> TenantWriteError {
    TenantWriteError::Catalog(CatalogError::from(e))
}

fn storage_error(e: redb::StorageError) -> TenantWriteError {
    TenantWriteError::Catalog(CatalogError::from(e))
}

/// 索引テーブル `index_table_name` が write トランザクション内で物理的に
/// 既に存在するかを、**作成を伴わずに**確認する（`clear_tenant_in_txn`・
/// `forget_rows_in_txn` 共用）。
///
/// `redb::WriteTransaction::open_table` は存在しないテーブルを暗黙に作成するため、
/// 削除経路で開くと索引未作成テナントへの DELETE／TRUNCATE のたびに空の
/// `user_uniq/{table}` が永続化され、「初回の一意キー検査（[`ensure_tenant_index`]）
/// まで未作成」という契約に反する。作成しない `list_tables` の列挙で判定する。
fn index_table_exists(
    write_txn: &redb::WriteTransaction,
    index_table_name: &str,
) -> Result<bool, TenantWriteError> {
    let mut tables = write_txn.list_tables().map_err(storage_error)?;
    Ok(tables.any(|handle| handle.name() == index_table_name))
}

/// [`super::key_specs`] が返す一意キー宣言（主キー・UNIQUE 制約の宣言順）から
/// マーカー値の一部となるシグネチャを組み立てる。キー数・NULL の扱い・構成列数・
/// 構成列の**列名**・型タグのいずれかが変わると異なるバイト列になり、
/// [`ensure_tenant_index`] がマーカー不一致として再構築する。
///
/// 列名を含めるのは、型タグだけでは同じ型の別列への付け替え（`UNIQUE (a)` → `UNIQUE (b)`）を
/// 区別できず、旧列の正引きを新しい制約列のものとして流用して重複を見逃す（fail-open）ため。
/// 列名長は [`crate::catalog::validate_identifier`] の上限（63 バイト）以下なので
/// 1 バイトの長さプレフィックスで足りる。
fn schema_signature(
    schema: &TableSchema,
    plan: &UniqueKeyPlan,
    compiled: Option<&CompiledIndexExpressions>,
) -> Result<Vec<u8>, TenantWriteError> {
    let specs: &[KeySpec] = plan.column_specs();
    let mut out = Vec::new();
    out.extend_from_slice(&(specs.len() as u32).to_be_bytes());
    for spec in specs {
        out.push(match spec.null_policy {
            NullPolicy::Reject => 0,
            NullPolicy::Skip => 1,
        });
        out.extend_from_slice(&(spec.indices.len() as u32).to_be_bytes());
        for &idx in &spec.indices {
            let column = schema.columns.get(idx);
            out.push(column.map(|c| c.ty.unique_key_tag()).unwrap_or(0));
            let name_bytes = column.map(|c| c.name.as_bytes()).unwrap_or(&[]);
            // `validate_identifier` が列名を 63 バイト以下に制限しているため
            // u8 の長さプレフィックスで表現できる（超過はここでは起こり得ない
            // 内部不変条件だが、念のため `u8::MAX` で飽和させ panic を避ける）。
            let len = u8::try_from(name_bytes.len()).unwrap_or(u8::MAX);
            out.push(len);
            out.extend_from_slice(&name_bytes[..usize::from(len)]);
        }
    }
    // 一意の式索引（Issue #1651）。式の変更・参照列の型変更でマーカーが不一致になり再構築される。改名でも署名は
    // 変わるが、マーカーを付け替えるので作り直さない（[`reassign_markers_in_txn`]）。
    plan.push_expression_signature(schema, compiled, &mut out)?;
    Ok(out)
}

/// マーカーの値 `value`（`[format_version: u32 BE][signature]`）が、現在の
/// フォーマットバージョンと宣言シグネチャ `signature` に一致するか。書き込み側の
/// 再構築判定（[`ensure_tenant_index`]）・読み取り専用検証・逆引き復元・読み取り側の
/// 候補探査（[`marker_valid_read_only`]）が同じ判定を共有する（判定を 2 系統にしない）。
fn marker_matches(value: &[u8], signature: &[u8]) -> bool {
    value.len() == 4 + signature.len()
        && value.get(0..4) == Some(FORMAT_VERSION.to_be_bytes().as_slice())
        && value.get(4..) == Some(signature)
}

/// 構築済みマーカーの値（[`marker_matches`] が一致とみなすバイト列）。
fn marker_value(signature: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + signature.len());
    out.extend_from_slice(&FORMAT_VERSION.to_be_bytes());
    out.extend_from_slice(signature);
    out
}

/// 正引きサブキー（`[0x01][ordinal: u16 BE][正準キーバイト列]`）を組み立てる。
fn forward_subkey(ordinal: u16, canonical_key: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(3 + canonical_key.len());
    out.push(FORWARD_TAG);
    out.extend_from_slice(&ordinal.to_be_bytes());
    out.extend_from_slice(canonical_key);
    out
}

/// 逆引きサブキー（`[0x02][id: u64 BE]`）を組み立てる。
fn reverse_subkey(id: RowId) -> Vec<u8> {
    let mut out = Vec::with_capacity(9);
    out.push(REVERSE_TAG);
    out.extend_from_slice(&id.to_index_raw().to_be_bytes());
    out
}

/// 正引きエントリの値（行 id、u64 BE 固定 8 バイト）をデコードする。破損値
/// （長さ不足）は fail-closed に内部エラーとして拒否する（untrusted な
/// wire 入力経路ではないが、ディスク破損を黙って無視しない。coding-rust.md）。
fn decode_row_id(buf: &[u8]) -> Result<RowId, TenantWriteError> {
    let arr: [u8; 8] = buf
        .try_into()
        .map_err(|_| internal("unique index forward entry value has unexpected length"))?;
    Ok(RowId::from_index_raw(u64::from_be_bytes(arr)))
}

/// 逆引きエントリの値（`[count: u16 BE]` + `count` 個の `[len: u32 BE][正引き
/// サブキー]`）をデコードする。件数・長さはすべて読み取り前に境界検査する
/// （`get()`／`try_into`／checked 演算のみを使い、添字・`unwrap` は使わない）。
fn decode_reverse(buf: &[u8]) -> Result<Vec<Vec<u8>>, TenantWriteError> {
    let count_bytes: [u8; 2] = buf
        .get(0..2)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| internal("unique index reverse entry is truncated"))?;
    let count = u16::from_be_bytes(count_bytes) as usize;
    let mut out = Vec::new();
    let mut offset = 2usize;
    for _ in 0..count {
        let len_bytes: [u8; 4] = buf
            .get(
                offset
                    ..offset
                        .checked_add(4)
                        .ok_or_else(|| internal("unique index reverse entry length overflowed"))?,
            )
            .and_then(|s| s.try_into().ok())
            .ok_or_else(|| internal("unique index reverse entry is truncated"))?;
        offset = offset
            .checked_add(4)
            .ok_or_else(|| internal("unique index reverse entry length overflowed"))?;
        let len = u32::from_be_bytes(len_bytes) as usize;
        let end = offset
            .checked_add(len)
            .ok_or_else(|| internal("unique index reverse entry length overflowed"))?;
        let entry = buf
            .get(offset..end)
            .ok_or_else(|| internal("unique index reverse entry is truncated"))?;
        out.push(entry.to_vec());
        offset = end;
    }
    Ok(out)
}

/// [`decode_reverse`] の逆変換。`entries` は正引きサブキー（[`forward_subkey`]
/// の出力）の集合。
fn encode_reverse<'a>(
    entries: impl ExactSizeIterator<Item = &'a Vec<u8>>,
) -> Result<Vec<u8>, TenantWriteError> {
    let count = u16::try_from(entries.len())
        .map_err(|_| internal("unique index row has too many unique key entries"))?;
    let mut out = Vec::new();
    out.extend_from_slice(&count.to_be_bytes());
    for entry in entries {
        let len = u32::try_from(entry.len())
            .map_err(|_| internal("unique index forward subkey is too large"))?;
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(entry);
    }
    Ok(out)
}

/// 索引テーブルの型エイリアス（可変ハンドル）。
type IndexTable<'a> = CapturingTable<'a, (&'static str, &'static [u8]), &'static [u8]>;

/// 変更ログの上限を超えたかを確かめる行の間隔（確認は capture frame のロックを取るため間引く）。
const OVERFLOW_CHECK_INTERVAL: usize = 256;

/// 作り直し・消去のループの確認点。
/// - 前提: commit 前の write トランザクションの中（`Err` なら呼び出し元が破棄する）
/// - エラー: 取り消し・文の期限は `57014`。変更ログの上限の超過は、この commit が必ず拒否されるため
///   残りを処理せずに同じ `54000` で返す
fn check_progress(index_table: &IndexTable<'_>, done: usize) -> Result<(), TenantWriteError> {
    crate::tenant::check_interrupt()?;
    if done.is_multiple_of(OVERFLOW_CHECK_INTERVAL) && index_table.capture_exhausted() {
        return Err(TenantWriteError::Storage(
            crate::storage::change_log::Unrecordable::FrameLimit.refuse(),
        ));
    }
    Ok(())
}

/// [`clear_tenant_chunk`] の結果。
struct Cleared {
    /// 消したキーの数とバイト数。
    keys: usize,
    bytes: usize,
    /// まだ残っている可能性があるか。
    more: bool,
}

/// テナント範囲 `(tenant_id, ..)` の索引エントリを、小さい順に最大 `max_keys` 件・約 `max_bytes` バイト消す。
/// - 呼び出し元は `more` が偽になるまで繰り返す。サブキーの順でマーカーが最初に消える
/// - 範囲走査中は `index_table` へ書けないため、収集と削除を分ける。中断は [`check_progress`]
fn clear_tenant_chunk(
    index_table: &mut IndexTable<'_>,
    tenant_id: &str,
    max_keys: usize,
    max_bytes: usize,
) -> Result<Cleared, TenantWriteError> {
    let mut victims: Vec<Vec<u8>> = Vec::new();
    let mut bytes = 0usize;
    let mut more = false;
    {
        let start = std::ops::Bound::Included((tenant_id, [].as_slice()));
        let end = std::ops::Bound::Excluded((tenant_id, [0xffu8].as_slice()));
        let mut iter = index_table
            .range::<(&str, &[u8])>((start, end))
            .map_err(storage_error)?;
        for entry in &mut iter {
            let (k, _v) = entry.map_err(storage_error)?;
            let (key_tenant, subkey) = k.value();
            if key_tenant != tenant_id {
                // 閉区間の構築上到達しないはずだが defense-in-depth で維持する
                // （`enumerate_dml_candidates` と同じ判断）。
                break;
            }
            bytes = bytes.saturating_add(subkey.len());
            victims.push(subkey.to_vec());
            if victims.len() >= max_keys || bytes >= max_bytes {
                more = true;
                break;
            }
        }
    }
    for (done, subkey) in victims.iter().enumerate() {
        check_progress(index_table, done)?;
        index_table
            .remove((tenant_id, subkey.as_slice()))
            .map_err(storage_error)?;
    }
    Ok(Cleared {
        keys: victims.len(),
        bytes,
        more,
    })
}

/// テナントの索引エントリを、1 つの write トランザクションの中で全部消す。
fn clear_tenant_entries(
    index_table: &mut IndexTable<'_>,
    tenant_id: &str,
) -> Result<(), TenantWriteError> {
    while clear_tenant_chunk(index_table, tenant_id, CLEAR_CHUNK_LIMIT, usize::MAX)?.more {}
    Ok(())
}

/// テナント `tenant_id` の索引エントリ（マーカー含む）をすべて削除する。
/// [`crate::tenant::truncate_tables_unchecked`]（TRUNCATE）から、行ストアの
/// `retain_in` 後・`row_table` を drop した後の同一 write トランザクション
/// 内で呼ぶ。索引テーブルが未作成（[`ensure_tenant_index`] による初回検査前）なら
/// 開かず何もしない。`open_table` は存在しないテーブルを作成してしまうため、
/// [`index_table_exists`] で先に確認し、空の索引テーブルの永続化を防ぐ。
/// 他テナントの範囲には触れない（範囲は `(tenant_id, ..)` に閉じる。RLS-9）。
pub(super) fn clear_tenant_in_txn(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    schema: &TableSchema,
    tenant_id: &str,
) -> Result<(), TenantWriteError> {
    // 主キー・UNIQUE 制約が無い表でも、一意の式索引（Issue #1651）の永続索引が物理的に存在し得る。
    // スキーマ側の有無では判定せず、作成を伴わない存在確認だけで読み飛ばす。
    let _ = schema;
    let index_table_name = crate::catalog::user_uniq_table_name(table_name);
    if !index_table_exists(write_txn, &index_table_name)? {
        return Ok(());
    }
    let mut index_table = write_txn
        .open_table_logged(crate::catalog::user_uniq_table_def(&index_table_name))
        .map_err(table_error)?;
    clear_tenant_entries(&mut index_table, tenant_id)
}

/// 削除された行 `ids`（同一テナント）が所有していた正引きエントリを後片付け
/// する（衛生措置。§モジュールドキュメント「正しさの不変条件」参照——本関数
/// の呼び出し漏れは偽陽性・偽陰性を起こさない）。呼び出し元
/// （[`crate::tenant`] の削除系経路）は行ストアの可変ハンドルを保持したまま
/// 呼んでよい契約とする——本関数は索引テーブルのみを開き、行ストアには
/// 一切触れない（`TableAlreadyOpen` を避けるための構造的な保証）。
///
/// 索引テーブルが未作成なら何もしない（[`index_table_exists`] は作成を伴わない。
/// `open_table` で確認すると DELETE のたびに空の索引テーブルが永続化される）。
pub(super) fn forget_rows_in_txn(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    schema: &TableSchema,
    tenant_id: &str,
    ids: &[RowId],
) -> Result<(), TenantWriteError> {
    if ids.is_empty() {
        return Ok(());
    }
    // `clear_tenant_in_txn` と同じ理由でスキーマ側の有無では読み飛ばさない（Issue #1651）。
    let _ = schema;
    let index_table_name = crate::catalog::user_uniq_table_name(table_name);
    if !index_table_exists(write_txn, &index_table_name)? {
        return Ok(());
    }
    let mut index_table = write_txn
        .open_table_logged(crate::catalog::user_uniq_table_def(&index_table_name))
        .map_err(table_error)?;
    for &id in ids {
        let rev_sub = reverse_subkey(id);
        let old_entries = match index_table
            .get((tenant_id, rev_sub.as_slice()))
            .map_err(storage_error)?
        {
            Some(guard) => decode_reverse(guard.value())?,
            None => continue,
        };
        for forward_sub in &old_entries {
            let owner = match index_table
                .get((tenant_id, forward_sub.as_slice()))
                .map_err(storage_error)?
            {
                Some(guard) => Some(decode_row_id(guard.value())?),
                None => None,
            };
            if owner == Some(id) {
                index_table
                    .remove((tenant_id, forward_sub.as_slice()))
                    .map_err(storage_error)?;
            }
        }
        index_table
            .remove((tenant_id, rev_sub.as_slice()))
            .map_err(storage_error)?;
    }
    Ok(())
}

/// テナントの索引が完全に構築済みであることを確認し、そうでなければ自テナントの既存行から作り終える。
/// - `written_ids`（今回書いた行）は除く。[`check_and_update`] が続けて処理する
/// - 作りかけ（[`split`]）なら続きから、無効なら残りのキーを消して先頭から作る
/// - 残りが大きければ、`(write_txn, 表名)` で区間の持ち主へ渡して `54000` を返す（[`super::rebuild`]）
/// - エラー: 既存行どうしの重複は内部矛盾として拒否する（既存行は一意性が保証済み）
#[allow(clippy::too_many_arguments)]
pub(super) fn ensure_tenant_index<R>(
    (write_txn, table_name): (&redb::WriteTransaction, &str),
    row_table: &R,
    index_table: &mut IndexTable<'_>,
    schema: &TableSchema,
    plan: &UniqueKeyPlan,
    compiled: Option<&CompiledIndexExpressions>,
    tenant_id: &str,
    written_ids: &HashSet<RowId>,
) -> Result<(), TenantWriteError>
where
    R: ReadableTable<(&'static str, u64), &'static [u8]>,
{
    let signature = schema_signature(schema, plan, compiled)?;
    let state = split::index_state(index_table, tenant_id, &signature)?;
    if state != split::IndexState::Complete {
        let limit = split::inline_limit(index_table, plan);
        let remaining =
            split::remaining(row_table, index_table, tenant_id, state, written_ids, limit)?;
        if remaining != split::Remaining::Nothing {
            let large = remaining == split::Remaining::Split;
            if super::rebuild::request(write_txn, tenant_id, table_name, large) {
                return Err(super::rebuild::deferred());
            }
        }
    }
    let from = match state {
        split::IndexState::Complete => return Ok(()),
        split::IndexState::Partial(next) => next,
        split::IndexState::Invalid => {
            clear_tenant_entries(index_table, tenant_id)?;
            RowId::from_index_raw(0)
        }
    };

    // 書いたキーのバイト数。目安を超えたら、残りの行数が少なくても大きい作り直しとして文の外へ回す。
    let mut bytes = 0usize;
    // 行を走査しながら逐次書き込み、保持するのは 1 行分に限る（全行分を溜めると行数に比例して増える）。
    for (done, entry) in rows_from(row_table, tenant_id, from)?.enumerate() {
        let (k, v) = entry.map_err(storage_error)?;
        let (key_tenant, id) = split_row_key(k.value());
        if key_tenant != tenant_id {
            break;
        }
        check_progress(index_table, done)?;
        if !written_ids.contains(&id) {
            let was_within = !split::exceeds_inline(index_table, bytes);
            let (_, written) = index_row(
                row_table,
                index_table,
                schema,
                plan,
                compiled,
                tenant_id,
                id,
                v.value(),
            )?;
            bytes = bytes.saturating_add(written);
            if was_within
                && split::exceeds_inline(index_table, bytes)
                && super::rebuild::request(write_txn, tenant_id, table_name, true)
            {
                return Err(super::rebuild::deferred());
            }
        }
    }
    put_marker(index_table, tenant_id, &marker_value(&signature))
}

/// テナントの索引が完成しているか。偽なら、続く [`ensure_tenant_index`] が作り直しを始めうる。
pub(super) fn is_tenant_index_complete(
    index_table: &IndexTable<'_>,
    schema: &TableSchema,
    plan: &UniqueKeyPlan,
    compiled: Option<&CompiledIndexExpressions>,
    tenant_id: &str,
) -> Result<bool, TenantWriteError> {
    let signature = schema_signature(schema, plan, compiled)?;
    Ok(split::index_state(index_table, tenant_id, &signature)? == split::IndexState::Complete)
}

/// テナントの行を、`from` から rowid の昇順に走査する。
fn rows_from<'t, R>(
    row_table: &'t R,
    tenant_id: &'t str,
    from: RowId,
) -> Result<redb::Range<'t, (&'static str, u64), &'static [u8]>, TenantWriteError>
where
    R: ReadableTable<(&'static str, u64), &'static [u8]>,
{
    let start = std::ops::Bound::Included(row_key(tenant_id, from));
    let end = std::ops::Bound::Included(row_key(tenant_id, RowId::from_index_raw(u64::MAX)));
    row_table
        .range::<(&str, u64)>((start, end))
        .map_err(storage_error)
}

fn put_marker(
    index_table: &mut IndexTable<'_>,
    tenant_id: &str,
    value: &[u8],
) -> Result<(), TenantWriteError> {
    index_table
        .insert((tenant_id, MARKER_SUBKEY.as_slice()), value)
        .map_err(storage_error)?;
    Ok(())
}

#[cfg(test)]
thread_local! {
    /// 作り直しの 1 行にかかる時間（時間の上限の試験用）。
    static ROW_DELAY: std::cell::Cell<std::time::Duration> =
        const { std::cell::Cell::new(std::time::Duration::ZERO) };
    /// 作り直しがあと何行を読んだら、中断を確認させるか（中断の位置を固定する試験用）。
    static ROWS_BEFORE_POLL: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// 行 1 つのキーを索引へ足し、書いた `(件数, バイト数)` を返す。
///
/// 別の行が同じキーを指していれば、その行を読み戻して確かめる。今もそのキーを持つなら重複（内部矛盾）で、
/// 持たない・行が無いなら古い項目なので上書きする（作りかけの索引には、消えた行の項目が残りうる）。
#[allow(clippy::too_many_arguments)]
fn index_row<R>(
    row_table: &R,
    index_table: &mut IndexTable<'_>,
    schema: &TableSchema,
    plan: &UniqueKeyPlan,
    compiled: Option<&CompiledIndexExpressions>,
    tenant_id: &str,
    id: RowId,
    row: &[u8],
) -> Result<(usize, usize), TenantWriteError>
where
    R: ReadableTable<(&'static str, u64), &'static [u8]>,
{
    #[cfg(test)]
    {
        std::thread::sleep(ROW_DELAY.with(std::cell::Cell::get));
        if let Some(rows) = ROWS_BEFORE_POLL.with(std::cell::Cell::get) {
            ROWS_BEFORE_POLL.with(|c| c.set(rows.checked_sub(1)));
            if rows == 0 {
                // 理由は区間に残り、次の確認点が返す。
                let _ = crate::interrupt::check_now();
            }
        }
    }
    let mut forward_subs: Vec<Vec<u8>> = Vec::new();
    let mut bytes = 0usize;
    for (ordinal, key) in plan
        .row_keys(schema, compiled, id.legacy_id(), row)?
        .into_iter()
        .enumerate()
    {
        let Some(canonical) = key else {
            continue;
        };
        let ordinal_u16 =
            u16::try_from(ordinal).map_err(|_| internal("unique key ordinal exceeds u16 range"))?;
        let sub = forward_subkey(ordinal_u16, &canonical);
        let owner = match index_table
            .get((tenant_id, sub.as_slice()))
            .map_err(storage_error)?
        {
            Some(guard) => Some(decode_row_id(guard.value())?),
            None => None,
        };
        if let Some(owner) = owner.filter(|o| *o != id) {
            let current = match row_table
                .get(row_key(tenant_id, owner))
                .map_err(storage_error)?
            {
                Some(guard) => plan
                    .row_keys(schema, compiled, owner.legacy_id(), guard.value())?
                    .into_iter()
                    .nth(ordinal)
                    .flatten(),
                None => None,
            };
            if current.as_deref() == Some(canonical.as_slice()) {
                return Err(internal(
                    "internal: duplicate unique key found while backfilling persistent index",
                ));
            }
        }
        index_table
            .insert(
                (tenant_id, sub.as_slice()),
                id.to_index_raw().to_be_bytes().as_slice(),
            )
            .map_err(storage_error)?;
        bytes = bytes.saturating_add(sub.len()).saturating_add(8);
        forward_subs.push(sub);
    }
    if forward_subs.is_empty() {
        return Ok((0, 0));
    }
    let rev_value = encode_reverse(forward_subs.iter())?;
    let rev_sub = reverse_subkey(id);
    index_table
        .insert((tenant_id, rev_sub.as_slice()), rev_value.as_slice())
        .map_err(storage_error)?;
    bytes = bytes
        .saturating_add(rev_sub.len())
        .saturating_add(rev_value.len());
    Ok((forward_subs.len().saturating_add(1), bytes))
}

/// 列の改名で、全テナントの構築済みマーカーを署名 `old` から `new` へ付け替える（キーには触れない）。
/// - 前提: `old` と `new` の宣言が、どの行からも同じ序数・同じキーを作る（呼び出し元の
///   [`super::carry_unique_index_over_rename`] が確かめる）。索引テーブルは作成済み
/// - `old` と完全に一致するマーカーだけを付け替える。一致しないものは消し、そのテナントは次の書き込みで
///   作り直す（古いマーカーを残すと、後の改名で偶然一致し、不完全な索引を有効と誤認しうる）
/// - DDL の中でだけ呼ぶ。中断は [`CatalogError::Interrupted`]
pub(super) fn reassign_markers_in_txn(
    write_txn: &redb::WriteTransaction,
    index_table_name: &str,
    old: &[u8],
    new: &[u8],
) -> Result<(), CatalogError> {
    let mut index_table =
        write_txn.open_table_logged(crate::catalog::user_uniq_table_def(index_table_name))?;
    let new_marker = marker_value(new);
    let mut after = String::new();
    loop {
        crate::interrupt::check_reason_at("rename_column_unique_markers")
            .map_err(CatalogError::Interrupted)?;
        let start = std::ops::Bound::Included((after.as_str(), [].as_slice()));
        let tenant = match index_table
            .range::<(&str, &[u8])>((start, std::ops::Bound::Unbounded))?
            .next()
        {
            Some(entry) => entry?.0.value().0.to_string(),
            None => return Ok(()),
        };
        let key = (tenant.as_str(), MARKER_SUBKEY.as_slice());
        let matched = index_table
            .get(key)?
            .map(|guard| marker_matches(guard.value(), old));
        match matched {
            Some(true) => {
                index_table.insert(key, new_marker.as_slice())?;
            }
            Some(false) => {
                index_table.remove(key)?;
            }
            None => {}
        }
        // `tenant` より大きい最小の文字列から、次のテナントを引く。
        after = tenant;
        after.push('\0');
    }
}

/// テナントの索引が「完全に構築済み」という不変条件を**読み取り専用**で検証する
/// （クラッシュ耐性検証専用の診断 API。§モジュールドキュメント「正しさの不変
/// 条件」参照。Issue #1070・PR #1123 レビュー対応）。[`ensure_tenant_index`] と
/// 異なり、マーカー不在・不一致・正引きエントリ欠落を検出しても**絶対に
/// 再構築・書き込みをしない**——`examples/crash_tool_unique_index.rs` の
/// `verify` は重複 INSERT が `23505` で拒否されることを索引永続性の証拠として
/// いたが、その INSERT プローブ自体が `enforce_unique_keys_in_txn` 経由で
/// `ensure_tenant_index` を呼び、索引テーブル・マーカーの欠落を検出次第
/// 静かに再構築してから判定してしまうため、クラッシュ後の索引欠落そのものを
/// 検出できない（プローブは常に拒否される）。本関数はプローブより前に、
/// マーカーと各生存行の正引きエントリの存在を読み取るだけで検証し、1 件でも
/// 欠落・不一致があれば `Err` を返す。
pub(super) fn verify_tenant_index_read_only<R, I>(
    row_table: &R,
    index_table: &I,
    schema: &TableSchema,
    plan: &UniqueKeyPlan,
    compiled: Option<&CompiledIndexExpressions>,
    tenant_id: &str,
) -> Result<(), TenantWriteError>
where
    R: ReadableTable<(&'static str, u64), &'static [u8]>,
    I: ReadableTable<(&'static str, &'static [u8]), &'static [u8]>,
{
    let signature = schema_signature(schema, plan, compiled)?;
    let marker_key = (tenant_id, MARKER_SUBKEY.as_slice());
    let up_to_date = match index_table.get(marker_key).map_err(storage_error)? {
        Some(guard) => marker_matches(guard.value(), &signature),
        None => false,
    };
    if !up_to_date {
        return Err(internal(
            "unique index marker is missing or stale (read-only verification)",
        ));
    }

    let start = std::ops::Bound::Included(row_key(tenant_id, RowId::from_index_raw(0)));
    let end = std::ops::Bound::Included(row_key(tenant_id, RowId::from_index_raw(u64::MAX)));
    let iter = row_table
        .range::<(&str, u64)>((start, end))
        .map_err(storage_error)?;
    for entry in iter {
        let (k, v) = entry.map_err(storage_error)?;
        let (key_tenant, id) = split_row_key(k.value());
        if key_tenant != tenant_id {
            // 閉区間の構築上到達しないはずだが defense-in-depth で維持する
            // （`ensure_tenant_index` と同じ判断）。
            break;
        }
        let keys = plan.row_keys(schema, compiled, id.legacy_id(), v.value())?;
        for (ordinal, key) in keys.into_iter().enumerate() {
            let Some(canonical) = key else {
                continue;
            };
            let ordinal_u16 = u16::try_from(ordinal)
                .map_err(|_| internal("unique key ordinal exceeds u16 range"))?;
            let sub = forward_subkey(ordinal_u16, &canonical);
            let owner = index_table
                .get((tenant_id, sub.as_slice()))
                .map_err(storage_error)?
                .map(|guard| decode_row_id(guard.value()))
                .transpose()?;
            if owner != Some(id) {
                return Err(internal(
                    "unique index forward entry missing for a live row (read-only verification)",
                ));
            }
        }
    }
    Ok(())
}

/// [`audit_tenant_streaming`] の結果（件数だけ。キー値・行 id・テナントは含めない）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct UniqueAudit {
    /// テナントのマーカーが現在の宣言・形式版に一致するか。`false` のときは遅延再構築の待ちで、
    /// 以下の件数は 0（索引は読まれず、次の書き込みで再構築される設計のため矛盾ではない）。
    pub(super) marker_valid: bool,
    /// 生存行のキーに対応する正引きエントリが無い、または別の行を指している件数（不変条件違反）。
    pub(super) missing: u64,
    /// 正引きエントリのうち、指す行が存在しない・行のキーと一致しない件数（衛生指標。正しさには影響しない）。
    pub(super) dangling: u64,
    /// 行のキーを計算できず突き合わせられなかった行・エントリの件数。
    pub(super) unevaluable: u64,
}

/// 整合検査（`storage::integrity`。RECOVER-13 のポインタ）向けの、テナント 1 つ分の永続一意索引の
/// 読み取り専用監査。[`verify_tenant_index_read_only`] と異なり最初の矛盾で止まらず件数を返し、
/// 行→索引（欠落）と索引→行（宙に浮いたエントリ）の両方向を点照会だけで確かめるため、メモリは
/// テナントの行数に比例しない。書き込み・遅延再構築は行わない。逆引き（`0x02`）は衛生用で正しさに
/// 関与しないため対象外。
pub(super) fn audit_tenant_streaming<R, I>(
    row_table: &R,
    index_table: &I,
    schema: &TableSchema,
    plan: &UniqueKeyPlan,
    compiled: Option<&CompiledIndexExpressions>,
    tenant_id: &str,
) -> Result<UniqueAudit, TenantWriteError>
where
    R: ReadableTable<(&'static str, u64), &'static [u8]>,
    I: ReadableTable<(&'static str, &'static [u8]), &'static [u8]>,
{
    let signature = schema_signature(schema, plan, compiled)?;
    let mut audit = UniqueAudit::default();
    if !marker_valid_read_only(index_table, tenant_id, &signature)? {
        return Ok(audit);
    }
    audit.marker_valid = true;

    let start = std::ops::Bound::Included(row_key(tenant_id, RowId::from_index_raw(0)));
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
        let Ok(keys) = plan.row_keys(schema, compiled, id.legacy_id(), v.value()) else {
            audit.unevaluable = audit.unevaluable.saturating_add(1);
            continue;
        };
        for (ordinal, key) in keys.into_iter().enumerate() {
            let Some(canonical) = key else {
                continue;
            };
            let Ok(ordinal_u16) = u16::try_from(ordinal) else {
                audit.unevaluable = audit.unevaluable.saturating_add(1);
                continue;
            };
            // 読み取り・復号の失敗は「索引に無い」ではなく突き合わせられなかった件数に数える。
            let owner =
                match lookup_forward_read_only(index_table, tenant_id, ordinal_u16, &canonical) {
                    Ok(owner) => owner,
                    Err(_) => {
                        audit.unevaluable = audit.unevaluable.saturating_add(1);
                        continue;
                    }
                };
            if owner != Some(id) {
                audit.missing = audit.missing.saturating_add(1);
            }
        }
    }

    let lo = std::ops::Bound::Included((tenant_id, [FORWARD_TAG].as_slice()));
    let hi = std::ops::Bound::Excluded((tenant_id, [REVERSE_TAG].as_slice()));
    for entry in index_table
        .range::<(&str, &[u8])>((lo, hi))
        .map_err(storage_error)?
    {
        let (k, v) = entry.map_err(storage_error)?;
        let (key_tenant, subkey) = k.value();
        if key_tenant != tenant_id {
            break;
        }
        let parsed = subkey
            .get(1..3)
            .and_then(|b| <[u8; 2]>::try_from(b).ok())
            .map(u16::from_be_bytes)
            .zip(subkey.get(3..));
        let (Some((ordinal, canonical)), Ok(owner)) = (parsed, decode_row_id(v.value())) else {
            audit.unevaluable = audit.unevaluable.saturating_add(1);
            continue;
        };
        let live = match row_table
            .get(row_key(tenant_id, owner))
            .map_err(storage_error)?
        {
            Some(guard) => plan
                .row_keys(schema, compiled, owner.legacy_id(), guard.value())
                .ok()
                .map(|keys| {
                    keys.get(usize::from(ordinal))
                        .and_then(|k| k.as_deref())
                        .is_some_and(|k| k == canonical)
                }),
            None => Some(false),
        };
        match live {
            Some(true) => {}
            Some(false) => audit.dangling = audit.dangling.saturating_add(1),
            None => audit.unevaluable = audit.unevaluable.saturating_add(1),
        }
    }
    Ok(audit)
}

/// 読み取り側（`sql::pk_point` の候補探査）がマーカー照合に使うシグネチャを組み立てる
/// （[`schema_signature`] の `pub(super)` 入口。書き込み側と同じバイト列を返す）。
pub(super) fn signature_for_read(
    schema: &TableSchema,
    plan: &UniqueKeyPlan,
    compiled: Option<&CompiledIndexExpressions>,
) -> Result<Vec<u8>, TenantWriteError> {
    schema_signature(schema, plan, compiled)
}

/// テナント `tenant_id` の索引が現在の宣言（`signature`）で完全に構築済みか、**読み取り専用**で
/// 判定する。マーカー不在・不一致は `Ok(false)`（呼び出し側は範囲走査へ縮退する。書き込み側の
/// 遅延再構築〔[`ensure_tenant_index`]〕は読み取りでは行わない）。他テナントの索引エントリには触れない。
pub(super) fn marker_valid_read_only<I>(
    index_table: &I,
    tenant_id: &str,
    signature: &[u8],
) -> Result<bool, TenantWriteError>
where
    I: ReadableTable<(&'static str, &'static [u8]), &'static [u8]>,
{
    Ok(
        match index_table
            .get((tenant_id, MARKER_SUBKEY.as_slice()))
            .map_err(storage_error)?
        {
            Some(guard) => marker_matches(guard.value(), signature),
            None => false,
        },
    )
}

/// 正引き `(tenant_id, [0x01][ordinal][canonical])` を**読み取り専用**で点照会し、行の locator
/// （現状は行 `id`）を返す。stale な正引き（削除済み・キーが変わった行を指す）も返りうるため、
/// 呼び出し側は行を読み戻して述語を再評価する契約（モジュールドキュメント「正しさの不変条件」）。
/// 値が壊れている場合は固定文言の内部エラー（値・id・テナントを含めない）。
pub(super) fn lookup_forward_read_only<I>(
    index_table: &I,
    tenant_id: &str,
    ordinal: u16,
    canonical_key: &[u8],
) -> Result<Option<RowId>, TenantWriteError>
where
    I: ReadableTable<(&'static str, &'static [u8]), &'static [u8]>,
{
    let sub = forward_subkey(ordinal, canonical_key);
    index_table
        .get((tenant_id, sub.as_slice()))
        .map_err(storage_error)?
        .map(|guard| decode_row_id(guard.value()))
        .transpose()
}

/// キー列が復元できない（破損した）不可視行の一意キーを、永続索引の逆引き
/// エントリから復元する（Issue #1254・RLS-10・RLS-11。`tenant::upsert_typed_rows_impl`
/// の UNIQUE 対象事前走査が [`super::scan_tenant_rows_by_unique_key`] で除外した
/// 行向け）。`indices` に一致する一意キー宣言の正準キー（`(id, 正準キー)` の組）
/// だけを返す。行本体には一切触れない。索引テーブルが未作成、または該当行の
/// 逆引きエントリが無い場合は何も返さない（索引を作成・更新しない読み取り専用）。
#[allow(clippy::too_many_arguments)] // plan と compiled（式一意索引の評価器）を加えて 8 引数。既存の hnsw.rs と同じ方針で許容する。
pub(super) fn recover_forward_keys_for_rows(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    schema: &TableSchema,
    plan: &UniqueKeyPlan,
    compiled: Option<&CompiledIndexExpressions>,
    indices: &[usize],
    tenant_id: &str,
    ids: &[RowId],
) -> Result<Vec<(RowId, Vec<u8>)>, TenantWriteError> {
    let index_table_name = crate::catalog::user_uniq_table_name(table_name);
    if !index_table_exists(write_txn, &index_table_name)? {
        return Ok(Vec::new());
    }
    let Some(ordinal) = plan
        .column_specs()
        .iter()
        .position(|s| s.indices == indices)
    else {
        return Ok(Vec::new());
    };
    let ordinal_u16 =
        u16::try_from(ordinal).map_err(|_| internal("unique key ordinal exceeds u16 range"))?;
    let index_table = write_txn
        .open_table_logged(crate::catalog::user_uniq_table_def(&index_table_name))
        .map_err(table_error)?;
    // 索引が現在のスキーマ・形式のものでなければ、逆引きは旧キーを指しうるため
    // 全行を復元不能として扱う（呼び出し側が一様に fail-closed に倒す）。
    let signature = schema_signature(schema, plan, compiled)?;
    let marker_ok = match index_table
        .get((tenant_id, MARKER_SUBKEY.as_slice()))
        .map_err(storage_error)?
    {
        Some(guard) => marker_matches(guard.value(), &signature),
        None => false,
    };
    if !marker_ok {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for &id in ids {
        let rev_sub = reverse_subkey(id);
        let Some(guard) = index_table
            .get((tenant_id, rev_sub.as_slice()))
            .map_err(storage_error)?
        else {
            continue;
        };
        for sub in decode_reverse(guard.value())? {
            let is_target = sub.first() == Some(&FORWARD_TAG)
                && sub.get(1..3) == Some(ordinal_u16.to_be_bytes().as_slice());
            if !is_target {
                continue;
            }
            let Some(key) = sub.get(3..) else {
                continue;
            };
            // 正引きが同じ行 id を指すことを確認する（古い索引の旧キーを採用しない）。
            let owner = index_table
                .get((tenant_id, sub.as_slice()))
                .map_err(storage_error)?
                .map(|g| decode_row_id(g.value()))
                .transpose()?;
            if owner == Some(id) {
                out.push((id, key.to_vec()));
            }
        }
    }
    Ok(out)
}

/// [`super::enforce_unique_keys_in_txn`] の実処理本体（[`ensure_tenant_index`]
/// の後に呼ぶ）。`written_ids` が今回書き込んだ・上書きした行の一意キー値を
/// 索引に反映しつつ、他の生存行との衝突を検出する。手順は本モジュールの
/// ドキュメント「正しさの不変条件」参照。
pub(super) fn check_and_update<R>(
    row_table: &R,
    index_table: &mut IndexTable<'_>,
    schema: &TableSchema,
    plan: &UniqueKeyPlan,
    compiled: Option<&CompiledIndexExpressions>,
    tenant_id: &str,
    written_ids: &HashSet<RowId>,
) -> Result<(), TenantWriteError>
where
    R: ReadableTable<(&'static str, u64), &'static [u8]>,
{
    // 1. 今回書き込んだ行同士のキー値衝突を検出しつつ、各行が持つ新しい
    //    正引きエントリ集合を組み立てる。
    let mut written_keys: Vec<HashMap<Vec<u8>, RowId>> =
        (0..plan.ordinal_count()).map(|_| HashMap::new()).collect();
    let mut new_entries: HashMap<RowId, Vec<(u16, Vec<u8>)>> = HashMap::new();
    for &id in written_ids {
        count_row_get();
        let Some(guard) = row_table
            .get(row_key(tenant_id, id))
            .map_err(storage_error)?
        else {
            // 呼び出し元は必ず同一 txn 内で先に書き込み済みのはずだが、内部
            // 不変条件の欠落があっても判定対象から除外するに留める。
            continue;
        };
        let keys = plan.row_keys(schema, compiled, id.legacy_id(), guard.value())?;
        let mut entries: Vec<(u16, Vec<u8>)> = Vec::new();
        for (ordinal, key) in keys.into_iter().enumerate() {
            let Some(key) = key else {
                continue;
            };
            let ordinal_u16 = u16::try_from(ordinal)
                .map_err(|_| internal("unique key ordinal exceeds u16 range"))?;
            let bucket = written_keys
                .get_mut(ordinal)
                .ok_or_else(|| internal("unique key ordinal out of range"))?;
            if let Some(existing_id) = bucket.insert(key.clone(), id) {
                if existing_id != id {
                    return Err(TenantWriteError::UniqueViolation);
                }
            }
            entries.push((ordinal_u16, key));
        }
        new_entries.insert(id, entries);
    }
    // 全書き込み対象行のキーが空でも早期 return しない。更新で一意キーが全て NULL に
    // なった行の旧エントリは段 3 の逆引き差分削除でしか後片付けされず、ここで
    // 戻ると stale な正引き・逆引きが索引に残り続ける。

    // 2. 各新エントリを索引に照会し、書き込み対象でない別行が同じキーを
    //    現に保持していないか確認する（stale なエントリは読み戻しで判別）。
    for (&id, entries) in &new_entries {
        for (ordinal, key) in entries {
            let subkey = forward_subkey(*ordinal, key);
            let owner = match index_table
                .get((tenant_id, subkey.as_slice()))
                .map_err(storage_error)?
            {
                Some(guard) => decode_row_id(guard.value())?,
                None => continue,
            };
            if owner == id || written_ids.contains(&owner) {
                // 自分自身、または今回の書き込み対象どうしの衝突は段 1 で
                // 既に判定済み（同じ (ordinal, key) を持つ別の書き込み対象が
                // あれば `written_keys` の `insert` が既に検出している）。
                continue;
            }
            count_row_get();
            match row_table
                .get(row_key(tenant_id, owner))
                .map_err(storage_error)?
            {
                Some(guard) => {
                    let owner_keys =
                        plan.row_keys(schema, compiled, owner.legacy_id(), guard.value())?;
                    let recomputed = owner_keys
                        .get(usize::from(*ordinal))
                        .ok_or_else(|| internal("unique key ordinal out of range"))?;
                    if recomputed.as_deref() == Some(key.as_slice()) {
                        return Err(TenantWriteError::UniqueViolation);
                    }
                    // 別テナントへの再割当て・別キーへの更新等でキーが変わって
                    // いた場合は stale。段 3 で上書きする。
                }
                None => {
                    // 参照先行が既に存在しない stale エントリ。段 3 で上書きする。
                }
            }
        }
    }

    // 3. 逆引きの旧エントリのうち新集合に含まれないものを後片付けしてから、
    //    新しい正引き・逆引きエントリを書き込む。
    for (&id, entries) in &new_entries {
        let rev_sub = reverse_subkey(id);
        let new_forward_subs: Vec<Vec<u8>> = entries
            .iter()
            .map(|(ordinal, key)| forward_subkey(*ordinal, key))
            .collect();
        let new_set: HashSet<&[u8]> = new_forward_subs.iter().map(|v| v.as_slice()).collect();

        let old_entries = match index_table
            .get((tenant_id, rev_sub.as_slice()))
            .map_err(storage_error)?
        {
            Some(guard) => decode_reverse(guard.value())?,
            None => Vec::new(),
        };
        for old_sub in &old_entries {
            if new_set.contains(old_sub.as_slice()) {
                continue;
            }
            let still_ours = match index_table
                .get((tenant_id, old_sub.as_slice()))
                .map_err(storage_error)?
            {
                Some(guard) => decode_row_id(guard.value())? == id,
                None => false,
            };
            if still_ours {
                index_table
                    .remove((tenant_id, old_sub.as_slice()))
                    .map_err(storage_error)?;
            }
        }

        for sub in &new_forward_subs {
            index_table
                .insert(
                    (tenant_id, sub.as_slice()),
                    id.to_index_raw().to_be_bytes().as_slice(),
                )
                .map_err(storage_error)?;
        }
        if new_forward_subs.is_empty() {
            index_table
                .remove((tenant_id, rev_sub.as_slice()))
                .map_err(storage_error)?;
        } else {
            let rev_value = encode_reverse(new_forward_subs.iter())?;
            index_table
                .insert((tenant_id, rev_sub.as_slice()), rev_value.as_slice())
                .map_err(storage_error)?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod rebuild_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forward_and_reverse_subkey_roundtrip() {
        let key = vec![1u8, 2, 3];
        let sub = forward_subkey(7, &key);
        assert_eq!(sub[0], FORWARD_TAG);
        assert_eq!(&sub[1..3], &7u16.to_be_bytes());
        assert_eq!(&sub[3..], key.as_slice());

        let rsub = reverse_subkey(RowId::from_legacy_id(42));
        assert_eq!(rsub[0], REVERSE_TAG);
        assert_eq!(&rsub[1..], &42u64.to_be_bytes());
    }

    /// 永続バイト列は rowid 化の前後で不変（`FORMAT_VERSION` を据え置く根拠。Issue #2194）:
    /// 逆引きサブキーは `[0x02][u64 BE]`、正引き値は u64 BE の 8 バイト。
    #[test]
    fn persisted_row_reference_bytes_are_unchanged_golden() {
        assert_eq!(FORMAT_VERSION, 4);
        assert_eq!(
            reverse_subkey(RowId::from_legacy_id(0x0102_0304_0506_0708)),
            vec![REVERSE_TAG, 1, 2, 3, 4, 5, 6, 7, 8]
        );
        let decoded = decode_row_id(&[0, 0, 0, 0, 0, 0, 0x03, 0xE8]).expect("decode");
        assert_eq!(decoded, RowId::from_allocated(1000));
        assert_eq!(
            decoded.to_index_raw().to_be_bytes(),
            [0, 0, 0, 0, 0, 0, 0x03, 0xE8]
        );
    }

    #[test]
    fn decode_row_id_rejects_short_buffer() {
        assert!(decode_row_id(&[1, 2, 3]).is_err());
        assert!(decode_row_id(&7u64.to_be_bytes()).is_ok());
    }

    #[test]
    fn reverse_entry_roundtrip() {
        let subs = vec![forward_subkey(0, b"a"), forward_subkey(1, b"bb")];
        let encoded = encode_reverse(subs.iter()).unwrap();
        let decoded = decode_reverse(&encoded).unwrap();
        assert_eq!(decoded, subs);
    }

    #[test]
    fn decode_reverse_rejects_truncated_buffer() {
        // count = 1 だが本体が無い。
        let bad = 1u16.to_be_bytes().to_vec();
        assert!(decode_reverse(&bad).is_err());
    }

    #[test]
    fn decode_reverse_rejects_length_overflow() {
        let mut bad = 1u16.to_be_bytes().to_vec();
        bad.extend_from_slice(&u32::MAX.to_be_bytes());
        assert!(decode_reverse(&bad).is_err());
    }

    /// 受け入れ条件 1（Issue #1070）の環境非依存の構造的証拠: 1 行 INSERT の
    /// 検査コスト（行ストアの読み戻し回数）が、テナントの既存行数 N に対して
    /// 線形に増えないことを、共有 CI 環境のノイズに左右されない形で示す。
    /// N=100 と N=3,000 のそれぞれで、既存行が索引済みの状態を作った上で
    /// 1 行追加した際の [`ROW_TABLE_GET_COUNT`] の増分を比較し、両者が同じ
    /// 小さな定数に収まる（N に依存して増えない）ことを確認する。
    #[test]
    fn single_insert_read_cost_does_not_scale_with_existing_row_count() {
        let small = measure_single_insert_read_cost(100);
        let large = measure_single_insert_read_cost(3_000);
        assert!(
            small <= 4,
            "read cost for a small tenant must stay tiny (bounded by key count), got {small}"
        );
        assert_eq!(
            small, large,
            "read cost for a single 1-key INSERT must not scale with the tenant's existing row count (N=100 got {small}, N=3000 got {large})"
        );
    }

    /// `measure_single_insert_read_cost` 用のヘルパ: 主キー 1 列のテーブルを
    /// 作り、`existing_rows` 件を先に committed で挿入して索引を構築した後、
    /// 1 行だけ追加で INSERT し、その 1 文が [`enforce_unique_keys_in_txn`]
    /// （実際には [`check_and_update`]）で行った行ストア読み戻し回数を返す。
    fn measure_single_insert_read_cost(existing_rows: u64) -> usize {
        use crate::catalog::{ColumnDef, ColumnType, TableSchema};
        use crate::policy::PolicyContext;
        use crate::row_codec::Value;
        use crate::storage::{Storage, Visibility};
        use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

        let path = unique_db_path(&format!("unique-index-read-cost-{existing_rows}"));
        let _guard = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        let schema = TableSchema::new(
            "docs",
            vec![ColumnDef::new("code", ColumnType::Text, false)],
        )
        .with_primary_key(vec!["code".to_string()]);
        storage.create_table(&schema).expect("create table");
        let ctx = PolicyContext::new("tenant-a").expect("valid tenant id");

        for id in 0..existing_rows {
            crate::tenant::insert_typed_row(
                &storage,
                "docs",
                &ctx,
                id,
                Visibility::Public,
                &[Value::Text(format!("code-{id}"))],
                &crate::recovery::required_op_id::OperationId::parse(&format!("op-{id}"))
                    .expect("op id"),
            )
            .expect("seed insert must succeed");
        }

        ROW_TABLE_GET_COUNT.with(|c| c.set(0));
        crate::tenant::insert_typed_row(
            &storage,
            "docs",
            &ctx,
            existing_rows,
            Visibility::Public,
            &[Value::Text(format!("code-{existing_rows}"))],
            &crate::recovery::required_op_id::OperationId::parse("op-final").expect("op id"),
        )
        .expect("final insert must succeed");
        ROW_TABLE_GET_COUNT.with(|c| c.get())
    }

    /// [`check_and_update`] は、書き込み対象行の一意キーが（更新により）すべて NULL に
    /// なった場合でも段 3（逆引き差分削除）まで到達し、旧索引エントリ（正引き・逆引き）を
    /// 後片付けする（`written_keys` が空でも早期 return しない）。漏れると参照先を失った
    /// 正引きが残り、後続の別行が読み戻し（stale 判定）でしか同じ値を再利用できなくなる。
    #[test]
    fn update_that_nulls_out_the_only_key_removes_the_stale_reverse_entry() {
        use crate::catalog::{ColumnDef, ColumnType, TableSchema, UniqueConstraint};
        use crate::policy::PolicyContext;
        use crate::recovery::required_op_id::{LedgerMode, OperationId};
        use crate::row_codec::Value;
        use crate::storage::{Storage, Visibility};
        use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

        let path = unique_db_path("unique-index-null-update-cleanup");
        let _guard = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        let schema = TableSchema::new("docs", vec![ColumnDef::new("a", ColumnType::Text, true)])
            .with_unique_constraints(vec![UniqueConstraint::new(vec!["a".to_string()])]);
        storage.create_table(&schema).expect("create table");
        let ctx = PolicyContext::new("tenant-a").expect("valid tenant id");

        crate::tenant::insert_typed_row(
            &storage,
            "docs",
            &ctx,
            1,
            Visibility::Public,
            &[Value::Text("x".to_string())],
            &OperationId::parse("op-1").expect("op id"),
        )
        .expect("seed insert must succeed");

        let null_op_id = OperationId::parse("op-null").expect("op id");
        let ledger_write = LedgerMode::Ledgered
            .resolve(Some(&null_op_id))
            .expect("ledger resolve");
        crate::tenant::update_row_columns_unchecked(
            crate::tenant::WriteTarget::Autocommit(&storage),
            "docs",
            &ctx,
            1,
            &[(0, Value::Null)],
            &[],
            ledger_write,
            None,
        )
        .expect("update that nulls out the unique key must succeed");

        // 索引テーブルを直接開いて、id=1 の逆引きエントリが残っていないことを
        // 確認する（段 3 まで到達していれば `remove` 済みのはず）。
        let index_table_name = crate::catalog::user_uniq_table_name("docs");
        let write_txn = storage.begin_write_txn().expect("open txn for inspection");
        let index_table = write_txn
            .open_table(crate::catalog::user_uniq_table_def(&index_table_name))
            .expect("open index table");
        let rev_sub = reverse_subkey(RowId::from_legacy_id(1));
        let leftover = index_table
            .get(("tenant-a", rev_sub.as_slice()))
            .expect("index table get")
            .is_some();
        assert!(
            !leftover,
            "reverse entry for id=1 must be cleaned up once its unique key became NULL"
        );
    }

    /// [`schema_signature`] は、同じ型・同じ制約数・同じ NULL ポリシーであっても
    /// 参照する列が異なれば異なるバイト列を返さなければならない。一致してしまうと、
    /// `UNIQUE (a)` から `UNIQUE (b)`（`a`・`b` が同じ型）への付け替えを
    /// [`ensure_tenant_index`] が「構築済み」と誤判定し、旧列の正引きを流用して
    /// `b` の重複を見逃す（fail-open）。
    #[test]
    fn schema_signature_differs_for_same_type_different_columns() {
        use crate::catalog::{ColumnDef, ColumnType, TableSchema, UniqueConstraint};

        let schema = TableSchema::new(
            "docs",
            vec![
                ColumnDef::new("a", ColumnType::Text, true),
                ColumnDef::new("b", ColumnType::Text, true),
            ],
        );

        let schema_unique_on_a = schema
            .clone()
            .with_unique_constraints(vec![UniqueConstraint::new(vec!["a".to_string()])]);
        let schema_unique_on_b =
            schema.with_unique_constraints(vec![UniqueConstraint::new(vec!["b".to_string()])]);

        let no_decls = crate::catalog::TableExpressionDecls::default();
        let plan_a = UniqueKeyPlan::build(&schema_unique_on_a, &no_decls).expect("plan for a");
        let plan_b = UniqueKeyPlan::build(&schema_unique_on_b, &no_decls).expect("plan for b");

        let sig_a = schema_signature(&schema_unique_on_a, &plan_a, None).expect("signature a");
        let sig_b = schema_signature(&schema_unique_on_b, &plan_b, None).expect("signature b");
        assert_ne!(
            sig_a, sig_b,
            "signatures for UNIQUE(a) and UNIQUE(b) must differ even though \
             a and b share the same column type (same tag, same spec shape)"
        );
    }

    /// 上記 `schema_signature` の差分が、実際の索引維持ロジック
    /// （[`crate::constraint::enforce_unique_keys_in_txn`]）で観測可能な違いに
    /// つながることを確認する end-to-end 回帰。
    ///
    /// 手順: `UNIQUE (a)` のテーブルで行 1（a='x', b='dup'）を通常の INSERT で
    /// 挿入し、列 `a` を対象にした索引を正しく構築させる。その後、**同じ物理
    /// テーブル・索引テーブルに対して**「制約の対象列が `a` → `b`（同じ TEXT
    /// 型）へ変わった」状況を模した `TableSchema`（`schema_unique_on_b`）で
    /// 行 2（a='y', b='dup'。列 `b` の値が行 1 と重複）を書き込む。
    ///
    /// 修正前は、`schema_unique_on_b` に対しても「索引は構築済み」と誤判定
    /// され、列 `b` の値は一度も索引化されていないため重複が検出されず
    /// INSERT が誤って成功してしまう。修正後は signature 不一致で自テナントの
    /// 索引が `b` を対象に再構築され、行 1 の `b='dup'` が正しく索引化された
    /// 結果、行 2 の重複が `TenantWriteError::UniqueViolation`（wire_code
    /// 23505 に写像される）として拒否される。
    #[test]
    fn unique_constraint_column_swap_to_a_same_typed_column_is_detected_as_a_duplicate() {
        use crate::catalog::{ColumnDef, ColumnType, TableSchema, UniqueConstraint};
        use crate::policy::PolicyContext;
        use crate::recovery::required_op_id::OperationId;
        use crate::row_codec::Value;
        use crate::storage::{RowInput, Storage, Visibility};
        use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

        let path = unique_db_path("unique-index-schema-signature-column-swap");
        let _guard = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");

        let schema_unique_on_a = TableSchema::new(
            "docs",
            vec![
                ColumnDef::new("a", ColumnType::Text, true),
                ColumnDef::new("b", ColumnType::Text, true),
            ],
        )
        .with_unique_constraints(vec![UniqueConstraint::new(vec!["a".to_string()])]);
        storage
            .create_table(&schema_unique_on_a)
            .expect("create table");

        let ctx = PolicyContext::new("tenant-a").expect("valid tenant id");

        // 行 1: a='x'（現行制約の一意キー値）、b='dup'（この時点では制約対象外）。
        // 通常の INSERT 経路を通すため、列 `a` を対象にした索引が正しく構築
        // される。
        crate::tenant::insert_typed_row(
            &storage,
            "docs",
            &ctx,
            1,
            Visibility::Public,
            &[Value::Text("x".to_string()), Value::Text("dup".to_string())],
            &OperationId::parse("op-1").expect("op id"),
        )
        .expect("seed insert must succeed and build the index for column a");

        // 「UNIQUE 制約の対象列が a → b（同じ TEXT 型）へ変わった」状況を
        // 模した仮のスキーマ（本 DB のカタログ自体は更新しない——`unique_index`
        // モジュール単体の索引維持ロジックを検証する white-box テスト）。
        let schema_unique_on_b = TableSchema::new(
            "docs",
            vec![
                ColumnDef::new("a", ColumnType::Text, true),
                ColumnDef::new("b", ColumnType::Text, true),
            ],
        )
        .with_unique_constraints(vec![UniqueConstraint::new(vec!["b".to_string()])]);

        // 行 2 を行ストアへ直接書き込む（a='y', b='dup'。列 b の値が行 1 と
        // 重複）。カタログの `docs` は引き続き `schema_unique_on_a` を宣言した
        // ままなので、通常の `insert_typed_row` は列 `a` の重複しか検査
        // できない——この後 `schema_unique_on_b` を渡して
        // `enforce_unique_keys_in_txn` を直接呼び、「列 b を対象にした検査」を
        // 明示的に再現する。
        let write_txn = storage.begin_write_txn().expect("begin write txn");
        {
            let row_table_name = crate::catalog::user_rows_table_name("docs");
            let mut row_table = write_txn
                .open_table(crate::catalog::user_rows_table_def(&row_table_name))
                .expect("open row table");
            let metadata = crate::row_codec::encode_scalar_columns(
                &schema_unique_on_b,
                &[Value::Text("y".to_string()), Value::Text("dup".to_string())],
            )
            .expect("encode row 2 columns");
            let encoded = crate::storage::encode_row(&RowInput {
                tenant_id: "tenant-a",
                visibility: Visibility::Public,
                embedding: &[],
                metadata: &metadata,
            })
            .expect("encode row 2 for raw insert");
            row_table
                .insert(("tenant-a", 2u64), encoded.as_slice())
                .expect("insert row 2 raw");
        }

        let err = crate::constraint::enforce_unique_keys_in_txn(
            &write_txn,
            "docs",
            &schema_unique_on_b,
            "tenant-a",
            &[RowId::from_legacy_id(2)],
        )
        .expect_err(
            "row 2's value in column b duplicates row 1's column-b value; this must be \
             rejected once the index rebuilds for the new constraint column instead of \
             reusing the stale column-a index (Codex P1 regression, PR #1123)",
        );
        assert!(
            matches!(err, TenantWriteError::UniqueViolation),
            "expected UniqueViolation (wire_code 23505), got {err:?}"
        );
        // 重複と判定されたため write_txn は commit せず破棄する（行 2 を
        // 反映しない）。
        drop(write_txn);
    }

    /// [`ensure_tenant_index`] は、既存マーカーの `format_version` が現行の
    /// [`FORMAT_VERSION`] と異なれば、シグネチャのバイト列を精査するまでもなく
    /// 「未構築」として扱い、テナントの索引を再構築しなければならない
    /// （偶然のバイト列一致に頼らず fail-closed に無効化する）。再構築後は、
    /// マーカーが現行の `FORMAT_VERSION` で書き直されていることを直接確認する。
    #[test]
    fn ensure_tenant_index_rebuilds_when_marker_format_version_is_outdated() {
        use crate::catalog::{ColumnDef, ColumnType, TableSchema, UniqueConstraint};
        use crate::policy::PolicyContext;
        use crate::recovery::required_op_id::OperationId;
        use crate::row_codec::Value;
        use crate::storage::Storage;
        use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

        let path = unique_db_path("unique-index-outdated-format-version");
        let _guard = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");

        let schema = TableSchema::new("docs", vec![ColumnDef::new("a", ColumnType::Text, true)])
            .with_unique_constraints(vec![UniqueConstraint::new(vec!["a".to_string()])]);
        storage.create_table(&schema).expect("create table");

        let ctx = PolicyContext::new("tenant-a").expect("valid tenant id");
        crate::tenant::insert_typed_row(
            &storage,
            "docs",
            &ctx,
            1,
            crate::storage::Visibility::Public,
            &[Value::Text("x".to_string())],
            &OperationId::parse("op-1").expect("op id"),
        )
        .expect("seed insert must succeed");

        // マーカーを「旧フォーマット版（format_version=1）」の値へ直接書き換える
        // （signature 本体のバイト列は現行のものを流用しても構わない——
        // version 自体の不一致だけで再構築されることを確認したいため）。
        let index_table_name = crate::catalog::user_uniq_table_name("docs");
        {
            let write_txn = storage.begin_write_txn().expect("begin write txn");
            {
                let mut index_table = write_txn
                    .open_table(crate::catalog::user_uniq_table_def(&index_table_name))
                    .expect("open index table");
                let no_decls = crate::catalog::TableExpressionDecls::default();
                let plan = UniqueKeyPlan::build(&schema, &no_decls).expect("plan");
                let signature = schema_signature(&schema, &plan, None).expect("signature");
                let mut stale_marker = Vec::with_capacity(4 + signature.len());
                stale_marker.extend_from_slice(&1u32.to_be_bytes()); // 旧 format_version
                stale_marker.extend_from_slice(&signature);
                index_table
                    .insert(
                        ("tenant-a", MARKER_SUBKEY.as_slice()),
                        stale_marker.as_slice(),
                    )
                    .expect("overwrite marker with outdated format_version");
            }
            write_txn
                .commit_raw_for_test()
                .expect("commit stale marker");
        }

        // 重複しない新規行の INSERT（マーカーが「構築済み」と誤って信頼されて
        // いても成功してしまうため、この呼び出し自体は再構築の有無を直接
        // 証明しない。マーカーが実際に書き直されたかを別途確認する）。
        crate::tenant::insert_typed_row(
            &storage,
            "docs",
            &ctx,
            2,
            crate::storage::Visibility::Public,
            &[Value::Text("y".to_string())],
            &OperationId::parse("op-2").expect("op id"),
        )
        .expect("a genuinely distinct value must still be accepted");

        let write_txn = storage.begin_write_txn().expect("open txn for inspection");
        let index_table = write_txn
            .open_table(crate::catalog::user_uniq_table_def(&index_table_name))
            .expect("open index table");
        let marker = index_table
            .get(("tenant-a", MARKER_SUBKEY.as_slice()))
            .expect("marker get")
            .expect("marker must exist after ensure_tenant_index ran");
        assert_eq!(
            marker.value().get(0..4),
            Some(FORMAT_VERSION.to_be_bytes().as_slice()),
            "the outdated format_version marker must have been rebuilt and rewritten \
             with the current FORMAT_VERSION, not left as-is"
        );
    }
}
