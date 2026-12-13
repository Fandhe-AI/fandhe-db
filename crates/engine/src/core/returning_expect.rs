//! 準備済み文の Execute が、Bind 時に確定した `RETURNING` の結果列と実行時の定義の差を書き込みの前に検出する
//! ための、現スレッドの文単位の期待値（Issue #3564）。
//!
//! 期待値はトップレベルの書き込み文の `RETURNING` 句の識別（アドレス）に結び付ける。トリガ本体・データ変更
//! CTE・一時表の経路が再入して実行する別の文は句のアドレスが異なるため、期待値を消費も照合もしない。
//! アドレスは比較にだけ使い、参照へ戻さない（`unsafe` なし）。

use super::ParsedSql;
use crate::sql::allowlist::{DeleteStatement, SqlSurfaceError, ValidatedUpdateForm};
use crate::sql::exec::ColumnMeta;
use std::cell::RefCell;

thread_local! {
    static EXPECTED: RefCell<Option<(usize, Vec<ColumnMeta>)>> = const { RefCell::new(None) };
}

fn addr<T>(r: Option<&T>) -> Option<usize> {
    r.map(|r| std::ptr::from_ref(r) as usize)
}

/// トップレベルの書き込み文の `RETURNING` 句の識別。`RETURNING` を持たない文・他の文の形は `None`。
fn returning_id(parsed: &ParsedSql) -> Option<usize> {
    match parsed.peel_session_route() {
        ParsedSql::Insert(s) => addr(s.returning.as_ref()),
        ParsedSql::InsertSelect(s) => addr(s.returning.as_ref()),
        ParsedSql::Delete(DeleteStatement::SingleRow(v)) => addr(v.returning.as_ref()),
        ParsedSql::Delete(DeleteStatement::Predicate(v)) => addr(v.returning()),
        ParsedSql::Update(ValidatedUpdateForm::Single(v)) => addr(v.returning.as_ref()),
        ParsedSql::Update(ValidatedUpdateForm::Predicate(v)) => addr(v.returning()),
        _ => None,
    }
}

/// 文の実行区間だけ期待値を張る RAII。drop で張る前の値へ戻す。
pub(super) struct ExpectScope {
    prev: Option<(usize, Vec<ColumnMeta>)>,
    armed: bool,
}

impl ExpectScope {
    /// `expected` が `Some` で、`parsed` が `RETURNING` つきの書き込み 6 形のときだけ張る。
    pub(super) fn enter(parsed: &ParsedSql, expected: Option<&[ColumnMeta]>) -> Self {
        match (expected, returning_id(parsed)) {
            (Some(cols), Some(id)) => Self {
                prev: EXPECTED.with(|e| e.replace(Some((id, cols.to_vec())))),
                armed: true,
            },
            _ => Self {
                prev: None,
                armed: false,
            },
        }
    }
}

impl Drop for ExpectScope {
    fn drop(&mut self) {
        if self.armed {
            EXPECTED.with(|e| *e.borrow_mut() = self.prev.take());
        }
    }
}

/// 書き込みの前に、`returning` 句が張られた期待値の句と同じなら、実行時の列メタ `actual` と比べる。
/// 食い違いは固定文言の `0A000`（Bind 後に定義が変わった）。期待値が無い・別の文なら何もしない。
pub(super) fn verify<T>(
    returning: Option<&T>,
    actual: impl FnOnce() -> Result<Vec<ColumnMeta>, SqlSurfaceError>,
) -> Result<(), SqlSurfaceError> {
    let Some(id) = addr(returning) else {
        return Ok(());
    };
    let matched = EXPECTED.with(|e| {
        e.borrow()
            .as_ref()
            .filter(|(expected_id, _)| *expected_id == id)
            .map(|(_, cols)| cols.clone())
    });
    let Some(expected) = matched else {
        return Ok(());
    };
    if actual()? == expected {
        Ok(())
    } else {
        Err(super::EngineCore::refresh_incompatible())
    }
}
