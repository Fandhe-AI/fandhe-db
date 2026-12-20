//! 行セキュリティ・ポリシーの「可視性の版」（Issue #4503。設計記録: `docs/design/sql-cursor-with-hold.md` D4。
//! ビヘイビアは WIRE-27・RLS-7 のポインタ）。
//!
//! 役割: 持ち越したカーソルの再検査が、宣言時と照合時の間の「元に戻す変更」（`ENABLE` → `DISABLE` → `ENABLE`、
//! 同じ定義での `DROP POLICY` → `CREATE POLICY` 等）を検知できるよう、可視性に効く変更のたびに進む版を
//! `(table_key, scope)` と種別ごとの 2 表に持つ。種別は [`KIND_STATE`]（`ENABLE`／`FORCE` のビットが実際に変わった）と
//! [`KIND_POLICY`]（`SELECT`／`ALL` ポリシーの読み取りに効く変更）。書き込みは同じ write txn の中で行う
//! （`ROLLBACK`・savepoint で一緒に戻る）。
//!
//! `relation_revision` と分ける理由: ポリシー・RLS の状態はテナントごとに独立する。relation のキーだけの版を
//! 使い回すと、共有 `public` 表への他テナントの変更が自テナントのカーソルを閉じる（活動の有無が漏れる）。
//!
//! 不変条件: 払い出しは全体で 1 つの単調カウンタ（1 始まり・`checked_add`・再利用しない。溢れは DDL を失敗させる）。
//! 値は利用者へ返さない。照合は自テナントのキーの値だけを比べる。表・行が無ければ 0 と読み（遅延作成）、
//! 読み取りの失敗は `Err` で返して呼び出し側が閉じる（fail-closed）。

use redb::{ReadableTable, TableDefinition};

use crate::storage::change_log::CaptureWriteTxn as _;
use crate::storage::read_source::ReadSource;

use super::{validate_relation_key, CatalogError, Result};

/// 状態の版の表。キーは `(table_key, scope)`。
pub(crate) const STATE_REVISION_TABLE: TableDefinition<(&str, &str), u64> =
    TableDefinition::new("row_security_state_revision");

/// ポリシーの版の表。キーは `(table_key, scope)`。
pub(crate) const POLICY_REVISION_TABLE: TableDefinition<(&str, &str), u64> =
    TableDefinition::new("row_security_policy_revision");

/// 払い出しカウンタ表（1 行だけ）。
pub(crate) const VISIBILITY_REVISION_COUNTER_TABLE: TableDefinition<&str, u64> =
    TableDefinition::new("row_security_revision_counter");

const COUNTER_KEY: &str = "next_revision";

/// `ENABLE`／`FORCE` の状態が実際に変わったときに進む版の種別。
pub(crate) const KIND_STATE: u8 = 0;
/// 読み取りの可視性に効くポリシーの変更で進む版の種別。
pub(crate) const KIND_POLICY: u8 = 1;

fn table_of(kind: u8) -> TableDefinition<'static, (&'static str, &'static str), u64> {
    if kind == KIND_STATE {
        STATE_REVISION_TABLE
    } else {
        POLICY_REVISION_TABLE
    }
}

/// 版 2 つ（状態・ポリシー）を指紋へ含めるときの保持バイト数（固定値）。
pub(crate) const VISIBILITY_REVISIONS_RETAINED_BYTES: usize = 16;

/// 1 バッチの件数（表の DROP・RENAME の範囲走査）。
const SWEEP_BATCH: usize = 256;

fn invalid_scope() -> CatalogError {
    CatalogError::Invalid("invalid row security scope".to_string())
}

/// `(table_key, scope, kind)` の版を新しく払い出して保存する。
pub(crate) fn stamp_visibility_revision_in_txn(
    write_txn: &redb::WriteTransaction,
    table_key: &str,
    scope: &str,
    kind: u8,
) -> Result<()> {
    validate_relation_key(table_key)?;
    if scope.is_empty() {
        return Err(invalid_scope());
    }
    let revision = {
        let mut counter = write_txn.open_table_logged(VISIBILITY_REVISION_COUNTER_TABLE)?;
        let current = counter.get(COUNTER_KEY)?.map(|v| v.value()).unwrap_or(1);
        let next = current
            .checked_add(1)
            .ok_or(CatalogError::TableGenerationCounterOverflow)?;
        counter.insert(COUNTER_KEY, next)?;
        current
    };
    let mut table = write_txn.open_table_logged(table_of(kind))?;
    table.insert((table_key, scope), revision)?;
    Ok(())
}

/// 1 種別の版を引く。表・行が無ければ 0。
fn revision_of<R: ReadSource>(src: &R, table_key: &str, scope: &str, kind: u8) -> Result<u64> {
    let table = match src.open_table(table_of(kind)) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(0),
        Err(e) => return Err(e.into()),
    };
    let value = table.get((table_key, scope))?.map(|v| v.value());
    Ok(value.unwrap_or(0))
}

/// `scope` の表 `table_key` の `(状態の版, ポリシーの版)` を引く。表・行が無ければ 0。
pub(crate) fn visibility_revisions_in_txn<R: ReadSource>(
    src: &R,
    table_key: &str,
    scope: &str,
) -> Result<(u64, u64)> {
    Ok((
        revision_of(src, table_key, scope, KIND_STATE)?,
        revision_of(src, table_key, scope, KIND_POLICY)?,
    ))
}

/// 全テナント分の `table_key` 配下の行を最大 `limit` 件集める。
fn collect_table_rows<R: ReadSource>(
    src: &R,
    kind: u8,
    table_key: &str,
    limit: usize,
) -> Result<Vec<(String, u64)>> {
    let table = match src.open_table(table_of(kind)) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut out = Vec::new();
    for entry in table.range((table_key, "")..)? {
        let (k, v) = entry?;
        let (t, s) = k.value();
        if t != table_key || out.len() >= limit {
            break;
        }
        out.push((s.to_string(), v.value()));
    }
    Ok(out)
}

/// 表 `table_key` の全テナント分の版を削除する（`DROP TABLE` と同じ write txn で呼ぶ）。
pub(crate) fn remove_visibility_revisions_for_table(
    write_txn: &redb::WriteTransaction,
    table_key: &str,
) -> Result<()> {
    for kind in [KIND_STATE, KIND_POLICY] {
        loop {
            let batch = collect_table_rows(write_txn, kind, table_key, SWEEP_BATCH)?;
            if batch.is_empty() {
                break;
            }
            let mut table = write_txn.open_table_logged(table_of(kind))?;
            for (scope, _) in &batch {
                table.remove((table_key, scope.as_str()))?;
            }
        }
    }
    Ok(())
}

/// 表の改名に追随して全テナント分の版を新しい表キーへ移す（改名先の孤児は先に掃除する）。
pub(crate) fn rename_visibility_revisions_in_txn(
    write_txn: &redb::WriteTransaction,
    old_key: &str,
    new_key: &str,
) -> Result<()> {
    remove_visibility_revisions_for_table(write_txn, new_key)?;
    for kind in [KIND_STATE, KIND_POLICY] {
        loop {
            let batch = collect_table_rows(write_txn, kind, old_key, SWEEP_BATCH)?;
            if batch.is_empty() {
                break;
            }
            let mut table = write_txn.open_table_logged(table_of(kind))?;
            for (scope, value) in &batch {
                table.remove((old_key, scope.as_str()))?;
                table.insert((new_key, scope.as_str()), *value)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
