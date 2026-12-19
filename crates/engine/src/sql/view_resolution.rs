//! 保存するビュー本文の LATERAL の外側参照を、作成時の解決（修飾形）へ書き換える（SQL-62 (7)・TABLE-18）。
//!
//! 非修飾の外側参照は参照のたびに現カタログで束縛し直されるため、基表への `ADD COLUMN` で結果が
//! 変わりうる。作成時に `<左側の別名>.<列>` へ書き換えて保存すれば、本文を読み直す経路すべてが
//! 同じ解決を見る。書き換えは自己検証し、一致しなければ元の本文を保存する（fail-closed。
//! 元の本文は `AddColumnViewGuard` が守る）。

use crate::nesting_limits::NestingLimits;
use crate::sql::allowlist::{
    classify_view_body, lateral_binding_signature, strip_trailing_semicolons, SqlSurfaceError,
    TableLookup, ViewBodyCheck, ViewBodyKind,
};
use crate::sql::lexer::{Keyword, Token};

/// 実カタログで束縛した結果で書き換えた本文トークン列。書き換える参照が無い、または自己検証が
/// 一致しないときは `None`（呼び出し側は元の本文を保存する）。
pub(crate) fn qualify_stored_body(
    tokens: &[Token],
    lookup: &impl TableLookup,
) -> Result<Option<Vec<Token>>, SqlSurfaceError> {
    let body = strip_trailing_semicolons(tokens);
    if !matches!(body.first(), Some(Token::Keyword(Keyword::Select)))
        || !crate::sql::derived_table::contains_lateral(body)
    {
        return Ok(None);
    }
    let replacements =
        crate::sql::derived_table::gate_qualified(body, lookup, NestingLimits::default())?;
    if replacements.is_empty() {
        return Ok(None);
    }
    let mut out = body.to_vec();
    for (start, repl) in replacements {
        for (k, tok) in repl.into_iter().enumerate() {
            let Some(slot) = start.checked_add(k).and_then(|i| out.get_mut(i)) else {
                return Ok(None);
            };
            *slot = tok;
        }
    }
    if out == body {
        return Ok(None);
    }
    let before = classify_view_body(body, lookup, ViewBodyCheck::Resolved)?;
    let Ok(after) = classify_view_body(&out, lookup, ViewBodyCheck::Resolved) else {
        return Ok(None);
    };
    match (before, after) {
        (
            ViewBodyKind::Buffered {
                stmt: a,
                relations: ra,
            },
            ViewBodyKind::Buffered {
                stmt: b,
                relations: rb,
            },
        ) if a == b
            && ra == rb
            && lateral_binding_signature(&a) == lateral_binding_signature(&b) =>
        {
            Ok(Some(out))
        }
        _ => Ok(None),
    }
}
