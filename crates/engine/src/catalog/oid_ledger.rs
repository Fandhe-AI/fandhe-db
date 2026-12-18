//! OID 台帳の正引き・逆引き表と最小の読み書き API（設計記録: `docs/design/system-catalog-tenant-boundary.md` D4、
//! Issue #4374。親 #3344 の I1）。
//!
//! 役割: テナント（スコープ）ごとに「種別・鍵 → OID」（[`OID_LEDGER_FORWARD_TABLE`]）と
//! 「OID → 種別・鍵」（[`OID_LEDGER_REVERSE_TABLE`]）を 1 対 1 で持つ。払い出し（#4375）と DDL への結線
//! （#4376〜#4380）はこの API を使う。
//!
//! 形式: 値は版バイト 1 から始まる。墓標（削除済みの印）は削除の結線（#4376）が版を上げて足す。
//! 本番経路が台帳を書くまでは既存データが無く、版を変えても移行は要らない。`object_key` は呼び出し元が作る
//! 不透明な文字列で、種別の中で一意（単射）にするのは呼び出し元の責務。
//!
//! テナント境界（P0）: キーの先頭は常にサーバー側で導出したスコープ。読み取りは点引きか両端を閉じた範囲だけで、
//! 範囲内に別スコープのキーが現れたら捨てずに内部エラーにする（他テナントの行を読んで捨てる実装をしない）。
//!
//! 遅延作成: 表は最初の書き込みまで作らない。読み取りは表が無ければ「行なし」で、書き込み txn 上でも作らない。
//!
//! fail-closed: 未知の版・種別・長さ・範囲外の OID・不正な UTF-8 は `CorruptSchema`（固定文言。スコープ・鍵・OID
//! を含めない）。2 表は既存の形（`SHAPES` の `acl_init` 型と `sequence_state` 型）を再利用し、変更ログ・
//! スナップショット・整合検査・savepoint は追加の登録なしで運ぶ。

use redb::{ReadableTable, TableDefinition};

use crate::storage::change_log::CaptureWriteTxn as _;
use crate::storage::read_source::ReadSource;

use super::role::validate_tenant;
use super::{CatalogError, Result};

/// 正引き表の名前。
pub(crate) const OID_LEDGER_FORWARD_NAME: &str = "oid_ledger_forward";
/// 逆引き表の名前。
pub(crate) const OID_LEDGER_REVERSE_NAME: &str = "oid_ledger_reverse";

/// 正引き: `(scope, kind, object_key)` → 値。
pub(crate) const OID_LEDGER_FORWARD_TABLE: TableDefinition<(&str, u8, &str), &[u8]> =
    TableDefinition::new(OID_LEDGER_FORWARD_NAME);

/// 逆引き: `(scope, oid)` → 値。OID は `u64` で格納する（既存の形の再利用）。
pub(crate) const OID_LEDGER_REVERSE_TABLE: TableDefinition<(&str, u64), &[u8]> =
    TableDefinition::new(OID_LEDGER_REVERSE_NAME);

/// テナントが使える OID の下端（`2^30`）。
pub(crate) const TENANT_OID_MIN: u32 = 1 << 30;
/// テナントが使える OID の上端（`2^31 − 2^24 − 1`）。
pub(crate) const TENANT_OID_MAX: u32 = (1 << 31) - (1 << 24) - 1;
/// `object_key` の最大バイト長。
pub(crate) const MAX_OBJECT_KEY_LEN: usize = 512;
/// [`scan_reverse_in_txn`] が返せる最大件数。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const MAX_REVERSE_SCAN: usize = 10_000;

/// 値の版。
const VERSION: u8 = 1;
/// 正引きの値の長さ（版 1 + OID 4）。
const FORWARD_LEN: usize = 1 + 4;
/// 逆引きの値の最小長（版 1 + 種別 1）。
const REVERSE_MIN_LEN: usize = 1 + 1;

/// 台帳が OID を割り当てるオブジェクトの種別。コードは末尾追加のみで、0 は欠番。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OidObjectKind {
    Schema,
    Table,
    View,
    MaterializedView,
    Index,
    Sequence,
    EnumType,
    Function,
    Role,
    Trigger,
    Policy,
    Constraint,
    ColumnDefault,
    RowType,
    ArrayType,
}

impl OidObjectKind {
    pub(crate) fn to_code(self) -> u8 {
        match self {
            Self::Schema => 1,
            Self::Table => 2,
            Self::View => 3,
            Self::MaterializedView => 4,
            Self::Index => 5,
            Self::Sequence => 6,
            Self::EnumType => 7,
            Self::Function => 8,
            Self::Role => 9,
            Self::Trigger => 10,
            Self::Policy => 11,
            Self::Constraint => 12,
            Self::ColumnDefault => 13,
            Self::RowType => 14,
            Self::ArrayType => 15,
        }
    }

    /// 未知のコードは `CorruptSchema`。
    pub(crate) fn from_code(code: u8) -> Result<Self> {
        Ok(match code {
            1 => Self::Schema,
            2 => Self::Table,
            3 => Self::View,
            4 => Self::MaterializedView,
            5 => Self::Index,
            6 => Self::Sequence,
            7 => Self::EnumType,
            8 => Self::Function,
            9 => Self::Role,
            10 => Self::Trigger,
            11 => Self::Policy,
            12 => Self::Constraint,
            13 => Self::ColumnDefault,
            14 => Self::RowType,
            15 => Self::ArrayType,
            _ => return Err(corrupt()),
        })
    }
}

fn corrupt() -> CatalogError {
    CatalogError::CorruptSchema("invalid oid ledger record".to_string())
}

fn invalid(msg: &str) -> CatalogError {
    CatalogError::Invalid(msg.to_string())
}

fn validate_key(key: &str) -> Result<()> {
    if key.is_empty() || key.len() > MAX_OBJECT_KEY_LEN {
        return Err(invalid("invalid oid ledger key"));
    }
    Ok(())
}

fn validate_oid(oid: u32) -> Result<()> {
    if (TENANT_OID_MIN..=TENANT_OID_MAX).contains(&oid) {
        Ok(())
    } else {
        Err(invalid("oid out of tenant range"))
    }
}

fn encode_forward(oid: u32) -> [u8; FORWARD_LEN] {
    let mut out = [0u8; FORWARD_LEN];
    out[0] = VERSION;
    out[1..].copy_from_slice(&oid.to_le_bytes());
    out
}

/// 範囲外の OID は `CorruptSchema`。
fn decode_forward(bytes: &[u8]) -> Result<u32> {
    if bytes.len() != FORWARD_LEN || bytes.first() != Some(&VERSION) {
        return Err(corrupt());
    }
    let raw: [u8; 4] = bytes
        .get(1..)
        .and_then(|b| b.try_into().ok())
        .ok_or_else(corrupt)?;
    let oid = u32::from_le_bytes(raw);
    validate_oid(oid).map_err(|_| corrupt())?;
    Ok(oid)
}

fn encode_reverse(kind: OidObjectKind, key: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(REVERSE_MIN_LEN.saturating_add(key.len()));
    out.push(VERSION);
    out.push(kind.to_code());
    out.extend_from_slice(key.as_bytes());
    out
}

fn decode_reverse(bytes: &[u8]) -> Result<(OidObjectKind, String)> {
    if bytes.len() < REVERSE_MIN_LEN || bytes.first() != Some(&VERSION) {
        return Err(corrupt());
    }
    let kind = OidObjectKind::from_code(*bytes.get(1).ok_or_else(corrupt)?)?;
    let key = std::str::from_utf8(bytes.get(2..).ok_or_else(corrupt)?).map_err(|_| corrupt())?;
    if key.is_empty() || key.len() > MAX_OBJECT_KEY_LEN {
        return Err(corrupt());
    }
    Ok((kind, key.to_string()))
}

/// 逆引きのキーの OID（`u64`）を台帳の範囲の `u32` に戻す。範囲外は `CorruptSchema`。
fn oid_from_key(raw: u64) -> Result<u32> {
    let oid = u32::try_from(raw).map_err(|_| corrupt())?;
    validate_oid(oid).map_err(|_| corrupt())?;
    Ok(oid)
}

/// `(scope, kind, key)` の OID を正引きの 1 回の get で返す。表が無ければ `None`（表は作らない）。
pub(crate) fn lookup_oid_in_txn<R: ReadSource>(
    src: &R,
    scope: &str,
    kind: OidObjectKind,
    key: &str,
) -> Result<Option<u32>> {
    validate_tenant(scope)?;
    validate_key(key)?;
    let table = match src.open_table(OID_LEDGER_FORWARD_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let found = table.get((scope, kind.to_code(), key))?;
    found.map(|v| decode_forward(v.value())).transpose()
}

/// `(scope, oid)` の種別・鍵を逆引きの 1 回の get で返す。表が無ければ `None`（表は作らない）。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn lookup_object_in_txn<R: ReadSource>(
    src: &R,
    scope: &str,
    oid: u32,
) -> Result<Option<(OidObjectKind, String)>> {
    validate_tenant(scope)?;
    let table = match src.open_table(OID_LEDGER_REVERSE_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let found = table.get((scope, u64::from(oid)))?;
    match found {
        Some(v) => {
            // 走査と同じく、行のキーの OID が台帳の範囲外なら破損として拒否する。
            oid_from_key(u64::from(oid))?;
            decode_reverse(v.value()).map(Some)
        }
        None => Ok(None),
    }
}

/// `scope`・`kind` の正引きのうち、鍵が `start..end`（終端は排他の半開区間。`remove_range_in_txn` と同じ）の行を鍵の昇順で返す。範囲内に別スコープ・
/// 別種別のキーが現れたら内部エラー、件数が `limit`（上限 [`MAX_REVERSE_SCAN`]）を超えたら切り詰めずに拒否する。
/// 表が無ければ空（表は作らない）。
pub(crate) fn scan_forward_range_in_txn<R: ReadSource>(
    src: &R,
    scope: &str,
    kind: OidObjectKind,
    start: &str,
    end: &str,
    limit: usize,
) -> Result<Vec<(String, u32)>> {
    validate_tenant(scope)?;
    validate_key(start)?;
    validate_key(end)?;
    if limit > MAX_REVERSE_SCAN {
        return Err(invalid("oid ledger scan limit too large"));
    }
    if start >= end {
        return Ok(Vec::new());
    }
    let table = match src.open_table(OID_LEDGER_FORWARD_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let code = kind.to_code();
    let mut out = Vec::new();
    for entry in table.range((scope, code, start)..(scope, code, end))? {
        let (k, v) = entry?;
        let (s, c, key) = k.value();
        if s != scope || c != code {
            return Err(CatalogError::CorruptSchema(
                "oid ledger scan left its scope".to_string(),
            ));
        }
        if out.len() >= limit {
            return Err(invalid("oid ledger scan exceeds limit"));
        }
        out.push((key.to_string(), decode_forward(v.value())?));
    }
    Ok(out)
}

#[cfg(test)]
thread_local! {
    /// 試験専用: [`scan_reverse_in_txn`] が実際に訪問したキー数（スレッドごと。R5 の走査コスト固定に使う）。
    pub(crate) static REVERSE_SCAN_VISITED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// `scope` の逆引きを OID の昇順で `lo..=hi` の範囲だけ返す。範囲は `(scope, lo)..=(scope, hi)` の両端を
/// 閉じた形で、他スコープのキーを読まない。範囲内に別スコープのキーが現れたら内部エラー、件数が `limit`
/// （上限 [`MAX_REVERSE_SCAN`]）を超えたら切り詰めずに拒否する。`lo > hi` は空。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn scan_reverse_in_txn<R: ReadSource>(
    src: &R,
    scope: &str,
    lo: u32,
    hi: u32,
    limit: usize,
) -> Result<Vec<(u32, OidObjectKind, String)>> {
    validate_tenant(scope)?;
    if limit > MAX_REVERSE_SCAN {
        return Err(invalid("oid ledger scan limit too large"));
    }
    if lo > hi {
        return Ok(Vec::new());
    }
    let table = match src.open_table(OID_LEDGER_REVERSE_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut out = Vec::new();
    for entry in table.range((scope, u64::from(lo))..=(scope, u64::from(hi)))? {
        let (k, v) = entry?;
        #[cfg(test)]
        REVERSE_SCAN_VISITED.with(|c| c.set(c.get() + 1));
        let (s, raw_oid) = k.value();
        if s != scope {
            return Err(CatalogError::CorruptSchema(
                "oid ledger scan left its scope".to_string(),
            ));
        }
        if out.len() >= limit {
            return Err(invalid("oid ledger scan exceeds limit"));
        }
        let (kind, key) = decode_reverse(v.value())?;
        out.push((oid_from_key(raw_oid)?, kind, key));
    }
    Ok(out)
}

/// `(scope, kind, key)` と `oid` の対を、正引きと逆引きの両方へ同じ txn で書く（表は遅延作成）。
/// 正引きが別の OID、または逆引きが別の対象を指しているとき、片側の行しか無いときは何も書かず拒否する。同一内容の再挿入は冪等。
/// OID はテナントの範囲（[`TENANT_OID_MIN`]..=[`TENANT_OID_MAX`]）だけ受け付ける。
pub(crate) fn insert_in_txn(
    write_txn: &redb::WriteTransaction,
    scope: &str,
    kind: OidObjectKind,
    key: &str,
    oid: u32,
) -> Result<()> {
    validate_tenant(scope)?;
    validate_key(key)?;
    validate_oid(oid)?;
    let reverse_value = encode_reverse(kind, key);
    let forward_value = encode_forward(oid);
    let mut forward = write_txn.open_table_logged(OID_LEDGER_FORWARD_TABLE)?;
    let mut reverse = write_txn.open_table_logged(OID_LEDGER_REVERSE_TABLE)?;
    let fwd_key = (scope, kind.to_code(), key);
    let rev_key = (scope, u64::from(oid));
    // 既存行は復号して健全性を確かめ、同一内容かどうかだけを取り出す。
    let fwd_state = match forward.get(fwd_key)? {
        Some(v) => {
            decode_forward(v.value())?;
            Some(v.value() == forward_value.as_slice())
        }
        None => None,
    };
    let rev_state = match reverse.get(rev_key)? {
        Some(v) => {
            decode_reverse(v.value())?;
            Some(v.value() == reverse_value.as_slice())
        }
        None => None,
    };
    if fwd_state == Some(false) || rev_state == Some(false) {
        return Err(invalid("oid ledger conflict"));
    }
    // 片側だけの行は台帳の破損。黙って補完せず拒否する。
    if fwd_state.is_some() != rev_state.is_some() {
        return Err(corrupt());
    }
    if fwd_state.is_some() {
        return Ok(());
    }
    forward.insert(fwd_key, forward_value.as_slice())?;
    reverse.insert(rev_key, reverse_value.as_slice())?;
    Ok(())
}

/// `(scope, kind, key)` の正引きと逆引きを同じ txn で消し、消した OID を返す。行が無ければ `None`。
/// 逆引きが同じ対象を指さない・片側しか無いときは何も消さず `CorruptSchema`。カウンタは戻さない。
pub(crate) fn remove_in_txn(
    write_txn: &redb::WriteTransaction,
    scope: &str,
    kind: OidObjectKind,
    key: &str,
) -> Result<Option<u32>> {
    validate_tenant(scope)?;
    validate_key(key)?;
    // 行が無いときに空の表を作らないよう、先に作らない読み取りで確かめる。
    if lookup_oid_in_txn(write_txn, scope, kind, key)?.is_none() {
        return Ok(None);
    }
    let mut forward = write_txn.open_table_logged(OID_LEDGER_FORWARD_TABLE)?;
    let fwd_key = (scope, kind.to_code(), key);
    let oid = match forward.get(fwd_key)? {
        Some(v) => decode_forward(v.value())?,
        None => return Ok(None),
    };
    let mut reverse = write_txn.open_table_logged(OID_LEDGER_REVERSE_TABLE)?;
    let rev_key = (scope, u64::from(oid));
    let matches = match reverse.get(rev_key)? {
        Some(v) => {
            let (k, kk) = decode_reverse(v.value())?;
            k == kind && kk == key
        }
        None => false,
    };
    if !matches {
        return Err(corrupt());
    }
    forward.remove(fwd_key)?;
    reverse.remove(rev_key)?;
    Ok(Some(oid))
}

/// `scope` の種別 `kind` の正引きのうち、鍵が `start..end`（終端は排他）の範囲の行を、正引き・逆引きとも
/// 最大 `limit` 件消して件数を返す。範囲は `(scope, kind, start)..(scope, kind, end)` の閉じた形で、他スコープ・
/// 他種別のキーを読まない。範囲内に別スコープ・別種別のキーが現れたら内部エラー。`limit` に達したときは
/// 呼び出し元が残りを再度呼ぶ。
pub(crate) fn remove_range_in_txn(
    write_txn: &redb::WriteTransaction,
    scope: &str,
    kind: OidObjectKind,
    start: &str,
    end: &str,
    limit: usize,
) -> Result<usize> {
    Ok(remove_range_collect_in_txn(write_txn, scope, kind, start, end, limit)?.len())
}

/// [`remove_range_in_txn`] と同じ削除をして、消した行の OID を返す（従属物の連鎖削除が親の OID を使う）。
pub(crate) fn remove_range_collect_in_txn(
    write_txn: &redb::WriteTransaction,
    scope: &str,
    kind: OidObjectKind,
    start: &str,
    end: &str,
    limit: usize,
) -> Result<Vec<u32>> {
    validate_tenant(scope)?;
    validate_key(start)?;
    validate_key(end)?;
    if limit == 0 || limit > MAX_REVERSE_SCAN {
        return Err(invalid("oid ledger scan limit too large"));
    }
    if start >= end {
        return Ok(Vec::new());
    }
    match ReadSource::open_table(write_txn, OID_LEDGER_FORWARD_TABLE) {
        Ok(_) => {}
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    }
    let mut forward = write_txn.open_table_logged(OID_LEDGER_FORWARD_TABLE)?;
    let code = kind.to_code();
    let mut found: Vec<(String, u32)> = Vec::new();
    for entry in forward.range((scope, code, start)..(scope, code, end))? {
        let (k, v) = entry?;
        let (s, c, key) = k.value();
        if s != scope || c != code {
            return Err(CatalogError::CorruptSchema(
                "oid ledger scan left its scope".to_string(),
            ));
        }
        found.push((key.to_string(), decode_forward(v.value())?));
        if found.len() >= limit {
            break;
        }
    }
    let mut reverse = write_txn.open_table_logged(OID_LEDGER_REVERSE_TABLE)?;
    for (key, oid) in &found {
        let rev_key = (scope, u64::from(*oid));
        let matches = match reverse.get(rev_key)? {
            Some(v) => {
                let (k, kk) = decode_reverse(v.value())?;
                k == kind && kk == *key
            }
            None => false,
        };
        if !matches {
            return Err(corrupt());
        }
        reverse.remove(rev_key)?;
        forward.remove((scope, code, key.as_str()))?;
    }
    Ok(found.into_iter().map(|(_, oid)| oid).collect())
}

#[cfg(test)]
mod tests;
