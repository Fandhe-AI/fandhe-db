//! DDL 文書き出しで使う識別子・文字列リテラルのクォートと、カタログ内部キーの描画
//! （RECOVER-16 (1)。親モジュール: [`super`]）。
//!
//! 責務境界: 文字列を SQL 文へ連結する唯一の入口。識別子は常にダブルクォートで囲み内部の `"` を
//! 二重化する。文字列リテラルは `'` を二重化する（本リポの字句解析器はバックスラッシュを
//! エスケープとして扱わないため、`''` の二重化だけで閉じる）。NUL 文字は字句解析器が扱えない
//! 値のため、識別子・リテラルのどちらでも書き出せないものとして呼び出し元へ拒否を返す
//! （黙って落とさない）。

use super::super::namespace::RelationKey;
use super::restore_directive::Rel;
use super::{unsupported, SchemaDdlError};
use crate::sql::lexer::{legacy_bool_column_words, StoredText};
use std::collections::BTreeMap;

/// 引用付きで書いた識別子（`"name"`）を、復元側の字句解析が同じ名前 1 個として読むかを確かめる。
/// 読めない名前（予約語・記号入り。引用しても受理されない）は、黙って別の名前にせず拒否する。
/// `"null"`・`"true"` 等は、引用付きなら名前として読まれる（値の位置では印が付く。Issue #4620）。
fn check_name<E>(name: &str) -> Result<(), SchemaDdlError<E>> {
    use crate::sql::lexer::Token;
    match crate::sql::lexer::tokenize(&format!("\"{name}\"")).as_deref() {
        Ok([Token::Ident(n) | Token::QuotedNull(n) | Token::QuotedBoolWord(n)]) if n == name => {
            Ok(())
        }
        _ => Err(unsupported(
            "identifier",
            "name cannot be represented in SQL by this engine",
        )),
    }
}

/// `name` をダブルクォートで囲んだ識別子として `out` へ追記する。内部の `"` は `""` に二重化する
/// （[`check_name`] を通る名前は `"` を含まないため二重化は防御的な処理）。
pub(super) fn push_ident<E>(out: &mut String, name: &str) -> Result<(), SchemaDdlError<E>> {
    check_name(name)?;
    out.push('"');
    out.push_str(&name.replace('"', "\"\""));
    out.push('"');
    Ok(())
}

/// [`push_ident`] の `String` を返す版。
pub(super) fn ident<E>(name: &str) -> Result<String, SchemaDdlError<E>> {
    let mut s = String::new();
    push_ident(&mut s, name)?;
    Ok(s)
}

/// 保存済みの本文に列・別名として残る裸の `user` 等を引用符で囲む。復元の字句解析では裸の語が値に
/// なり、定義として拒否されるため。文字列リテラルと引用識別子の中は触らず、`c.user` の形は字句解析が
/// 常に名前として読むので対象にしない。入力の前提は [`Namer::externalize`] と同じ。
pub(super) fn quote_session_names(sql: &str) -> String {
    quote_bare_words(sql, |w| {
        crate::sql::session_word::SessionWord::from_word(w).is_some()
    })
}

/// 以前の版が引用なしで保存した列 `"true"`・`"false"` を引用して返す。裸のまま書くと、復元先では真偽の定数に
/// なり、ビューやポリシーの条件が黙って変わる（Issue #4620）。いまの版が保存した本文は変わらない。
/// 引用した後も列と読む裸の語が残る本文は、同じ意味で復元できないので `Unsupported`。
pub(super) fn quote_legacy_bool_columns<E>(
    kind: &'static str,
    sql: &str,
    text: StoredText,
) -> Result<String, SchemaDdlError<E>> {
    let refused = || {
        unsupported(
            kind,
            "stored definition cannot be restored with the same meaning",
        )
    };
    let columns = legacy_bool_column_words(sql, text).map_err(|_| refused())?;
    if columns.is_empty() {
        return Ok(sql.to_string());
    }
    let mut seen = 0usize;
    let quoted = quote_bare_words(sql, |w| {
        if !crate::sql::row_compare::is_bool_word(w) {
            return false;
        }
        let at = seen;
        seen = seen.saturating_add(1);
        columns.binary_search(&at).is_ok()
    });
    match legacy_bool_column_words(&quoted, text).as_deref() {
        Ok([]) => Ok(quoted),
        _ => Err(refused()),
    }
}

/// 保存した CHECK 述語の書き出し用。CHECK は値の語を保存できないので、裸の日時の語も以前の版が
/// 引用を落として保存した列名であり、引用して出す（裸のままでは復元で値になる。SQL-37 ポインタ）。
/// 裸の語が値になる本文（関数の本体・ポリシー・索引の述語）には使わない。
pub(super) fn quote_check_names(sql: &str) -> String {
    quote_bare_words(sql, |w| {
        crate::sql::session_word::SessionWord::from_word(w).is_some()
            || crate::sql::lexer::is_value_function_keyword(w)
    })
}

/// `is_target` が真の裸の語を引用符で囲む。文字列リテラルと引用識別子の中と、`.` に隣り合う語は触らない。
fn quote_bare_words(sql: &str, mut is_target: impl FnMut(&str) -> bool) -> String {
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut out = String::with_capacity(sql.len());
    let mut quote: Option<char> = None;
    let mut rest = sql;
    while let Some(c) = rest.chars().next() {
        if quote.is_none() && is_word(c) {
            let end = rest.find(|c| !is_word(c)).unwrap_or(rest.len());
            let (word, tail) = rest.split_at(end);
            let is_name = !out.ends_with('.') && !tail.starts_with('.') && is_target(word);
            if is_name {
                out.push('"');
            }
            out.push_str(word);
            if is_name {
                out.push('"');
            }
            rest = tail;
            continue;
        }
        if matches!(c, '\'' | '"') {
            quote = match quote {
                None => Some(c),
                Some(q) if q == c => None,
                open => open,
            };
        }
        out.push(c);
        rest = rest.get(c.len_utf8()..).unwrap_or("");
    }
    out
}

/// 照合名を `"名前"` の形で `out` へ追記する。照合名は本リポの固定の許可リスト（`Collation`）の値だけで、
/// ハイフン入りの名前（`und-x-icu`）は識別子の検査（[`check_name`]）を通らないため別の入口にする。
pub(super) fn push_collation(out: &mut String, c: crate::collation::Collation) {
    out.push('"');
    out.push_str(c.sql_name());
    out.push('"');
}

/// SCHEMA 修飾名を引用符なしの `schema.name` で返す（引用符付きの修飾名は構文解析器が受理しない）。
/// 復元側の字句解析が同じ 2 つの名前の 1 個の修飾名として読むときだけ返す。構文語と同じ名前は、改名でだけ作れ、
/// 復元の `CREATE` が拒否するので、復元できないダンプを書かずに拒否する（Issue #4620）。
pub(super) fn bare_qualified<E>(schema: &str, name: &str) -> Result<String, SchemaDdlError<E>> {
    check_name(schema)?;
    check_name(name)?;
    if let Some(reason) = crate::sql::relation_name::syntax_word_dump_refusal(name) {
        return Err(unsupported("schema-scoped name", reason));
    }
    let text = format!("{schema}.{name}");
    match crate::sql::lexer::tokenize(&text).as_deref() {
        Ok([crate::sql::lexer::Token::QualifiedIdent { qualifier, name: n }])
            if qualifier == schema && n == name =>
        {
            Ok(text)
        }
        _ => Err(unsupported(
            "identifier",
            "name cannot be represented in SQL by this engine",
        )),
    }
}

/// `value` を文字列リテラル（`'...'`）として `out` へ追記する。内部の `'` は `''` に二重化する。
pub(super) fn push_literal<E>(out: &mut String, value: &str) -> Result<(), SchemaDdlError<E>> {
    if value.contains('\0') {
        return Err(unsupported("literal", "contains a NUL character"));
    }
    out.push('\'');
    out.push_str(&value.replace('\'', "''"));
    out.push('\'');
    Ok(())
}

/// [`push_literal`] の `String` を返す版。
pub(super) fn literal<E>(value: &str) -> Result<String, SchemaDdlError<E>> {
    let mut s = String::new();
    push_literal(&mut s, value)?;
    Ok(s)
}

/// 保存済みの正規化 SQL 本文（VIEW 本文・CHECK 述語・式索引・ポリシー式）に、SCHEMA 配下の
/// relation 内部キー（`"#<id>.<name>"` の引用形）が混ざっていないことを確かめる。混ざる本文は
/// 利用者向けの名前へ戻す手段が無いため、書き出さず全体を失敗させる（fail-closed）。
pub(super) fn ensure_no_internal_key<E>(
    kind: &'static str,
    sql: &str,
) -> Result<(), SchemaDdlError<E>> {
    if sql.contains("\"#") {
        return Err(unsupported(
            kind,
            "stored body references a schema-scoped relation key",
        ));
    }
    Ok(())
}

/// relation 内部キーの所属判定の結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum KeyScope {
    /// DB 全体で共有される `public` の relation（裸の名前）。
    Shared,
    /// 選択したテナントの SCHEMA 配下（SCHEMA 名と relation 名）。
    Tenant { schema: String, name: String },
    /// 選択したテナントの SCHEMA に属さない `#` 付きのキー（他テナントのもの）。存在を示す
    /// 出力・エラーを一切作らず、呼び出し元は黙って対象外にする。
    Foreign,
}

/// テナントの SCHEMA 一覧（内部 ID → 名前）を持ち、relation 内部キーを描画する。
#[derive(Debug, Clone, Default)]
pub(super) struct Namer {
    pub(super) schemas: BTreeMap<u64, String>,
}

impl Namer {
    /// 内部キーの所属を判定する。キー形式が不正なら `Catalog` 系エラー（破損）として返す。
    pub(super) fn scope<E>(&self, key: &str) -> Result<KeyScope, SchemaDdlError<E>> {
        match RelationKey::parse(key).map_err(SchemaDdlError::Catalog)? {
            RelationKey::Public(_) => Ok(KeyScope::Shared),
            RelationKey::InSchema { schema_id, name } => match self.schemas.get(&schema_id) {
                Some(schema) => Ok(KeyScope::Tenant {
                    schema: schema.clone(),
                    name,
                }),
                None => Ok(KeyScope::Foreign),
            },
        }
    }

    /// relation の SQL 上の参照名。`public` は `"name"`、SCHEMA 配下は `"schema"."name"`。
    /// 他テナントのキーは `Ok(None)`。
    pub(super) fn qualified<E>(&self, key: &str) -> Result<Option<String>, SchemaDdlError<E>> {
        match self.scope(key)? {
            KeyScope::Shared => Ok(Some(ident(key)?)),
            // SCHEMA 修飾名は引用符なし（`schema.name`）でしか受理されない。
            KeyScope::Tenant { schema, name } => Ok(Some(bare_qualified(&schema, &name)?)),
            KeyScope::Foreign => Ok(None),
        }
    }

    /// 自テナントまたは共有の relation だけを描画する。他テナントのキーは「参照できない」ので
    /// 呼び出し元が整合しない参照として扱えるよう `Unsupported` にする。
    pub(super) fn qualified_required<E>(&self, key: &str) -> Result<String, SchemaDdlError<E>> {
        self.qualified(key)?.ok_or_else(|| {
            unsupported("relation", "reference to a relation outside the dump scope")
        })
    }

    /// 計算の版の指示（`RESTORE ARITHMETIC`）に書く relation 名。範囲の扱いは [`Self::qualified_required`] と同じ。
    pub(super) fn rel<E>(&self, key: &str) -> Result<Rel, SchemaDdlError<E>> {
        match self.scope(key)? {
            KeyScope::Shared => Ok(Rel {
                schema: None,
                name: key.to_string(),
            }),
            KeyScope::Tenant { schema, name } => Ok(Rel {
                schema: Some(schema),
                name,
            }),
            KeyScope::Foreign => Err(unsupported(
                "relation",
                "reference to a relation outside the dump scope",
            )),
        }
    }

    /// `nextval('...')`・`setval('...')` の文字列内に書く SEQUENCE 名。これらは引用符付きの名前を
    /// 受理しないため、共有（`public`）は素の名前（`name`）、SCHEMA 配下は引用符なしの修飾名
    /// （`schema.name`。SQL 表層が文字列引数を内部キーへ解決する。Issue #1717）で返す。
    /// 他テナントのキーは `Ok(None)`。
    pub(super) fn sequence_arg<E>(&self, key: &str) -> Result<Option<String>, SchemaDdlError<E>> {
        match self.scope(key)? {
            KeyScope::Shared => {
                check_name(key)?;
                Ok(Some(key.to_string()))
            }
            KeyScope::Tenant { schema, name } => Ok(Some(bare_qualified(&schema, &name)?)),
            KeyScope::Foreign => Ok(None),
        }
    }

    /// 保存済みの正規化 SQL 本文に現れる SCHEMA 配下の relation 内部キー（引用形 `"#<id>.<name>"`）を、
    /// 利用者向けの修飾名（`schema.name`）へ戻す。文字列リテラル（`'...'`）の中は書き換えない。
    /// 選択したテナントの SCHEMA に解決できないキー（他テナントのもの・破損）が現れる本文は、
    /// 戻す手段が無いので `Unsupported`（存在を示す情報は含めない）。
    ///
    /// 前提: 入力はエンジン自身が描画した正規化済みの本文で、文字列リテラルは `'...'`（`''` が
    /// エスケープ）だけ、引用識別子は `"..."` だけである。ドル引用・コメント・`E'..'` を含む生の SQL には
    /// 使えない（それらの中の `"#` を取り違える）。生の関数本体にはこの変換を掛けない。
    pub(super) fn externalize<E>(
        &self,
        kind: &'static str,
        sql: &str,
    ) -> Result<String, SchemaDdlError<E>> {
        let sql = quote_session_names(sql);
        let mut out = String::with_capacity(sql.len());
        let mut in_literal = false;
        let mut rest = sql.as_str();
        while let Some(c) = rest.chars().next() {
            if c == '\'' {
                in_literal = !in_literal;
            }
            if !in_literal && rest.starts_with("\"#") {
                let body = rest.get(1..).unwrap_or("");
                let Some(end) = body.find('"') else {
                    return Err(unsupported(kind, "unterminated internal relation key"));
                };
                let key = body.get(..end).unwrap_or("");
                match self.qualified::<E>(key)? {
                    Some(q) if key.starts_with('#') => out.push_str(&q),
                    _ => {
                        return Err(unsupported(
                            kind,
                            "stored body references a relation outside the dump scope",
                        ));
                    }
                }
                rest = rest.get(end + 2..).unwrap_or("");
                continue;
            }
            out.push(c);
            rest = rest.get(c.len_utf8()..).unwrap_or("");
        }
        Ok(out)
    }

    /// 出力順のための並べ替えキー `(SCHEMA 名, 名前部)`。共有の relation は SCHEMA 名が空で先に並ぶ。
    /// 内部キーの並び（`#<schema_id>.` の ID 順）は復元先で付け直される ID に依存して変わるため、
    /// 出力順には使わない（往復で同じ DDL 列になるように、描画名で決める）。他テナントのキーは
    /// 出力しないので、並べ替えに使う前に除外済みであること（`Foreign` は `Unsupported`）。
    pub(super) fn sort_key<E>(&self, key: &str) -> Result<(String, String), SchemaDdlError<E>> {
        match self.scope(key)? {
            KeyScope::Shared => Ok((String::new(), key.to_string())),
            KeyScope::Tenant { schema, name } => Ok((schema, name)),
            KeyScope::Foreign => Err(unsupported(
                "relation",
                "reference to a relation outside the dump scope",
            )),
        }
    }
}
