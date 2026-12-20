//! `SET CONSTRAINTS { ALL | <name> [, ...] } { DEFERRED | IMMEDIATE }`（TABLE-17・TABLE-21、Issue #4242）。
//!
//! 役割: 構文の検証と、制約名の解決（呼び出し元テナントの範囲だけ）。検査時点の状態は
//! `constraint::ConstraintModes`、適用・切り替え時検査は `sql::transaction::SessionTransaction::set_constraints`。
//!
//! # セキュリティ
//!
//! - 名前解決は `public` と呼び出し元テナント自身の SCHEMA だけを見る（`catalog::find_constraints_by_name_in_txn`
//!   が他テナントの SCHEMA 配下の関係を復号前に捨てる）。存在しない SCHEMA・他テナントの SCHEMA は同じ `3F000`。
//! - 一時表の制約は自セッションの一時カタログだけから引く（未修飾名は最優先、修飾名は `pg_temp`）。
//! - 応答の文言に載せるのは利用者が書いた名前だけ（内部キー・他テナントの情報を含めない）。
//! - 制約名は字句解析済みの識別子としてカタログの値と比較するだけで、SQL 文字列へ連結しない。

use std::collections::{BTreeMap, BTreeSet};

use crate::constraint::ConstraintTarget;
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::lexer::Token;
use crate::sql::mode::SessionState;

/// 名前リストの最大件数（メッセージ長の上限とは別の、解決用の集合・照合のメモリを抑える防御）。
const MAX_CONSTRAINT_NAMES: usize = 1024;

/// 制約名 1 件（`schema` は修飾名の SCHEMA 部）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConstraintName {
    pub(crate) schema: Option<String>,
    pub(crate) name: String,
}

/// 構文検証済みの `SET CONSTRAINTS`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedSetConstraints {
    /// `None` は `ALL`。
    pub(crate) names: Option<Vec<ConstraintName>>,
    pub(crate) deferred: bool,
}

fn ident_is(tok: Option<&Token>, word: &str) -> bool {
    matches!(tok, Some(Token::Ident(n)) if n.eq_ignore_ascii_case(word))
}

/// 先頭が `SET CONSTRAINTS` か（`core.rs` の parse 入口と一時表経路のトークン走査免除が共通で使う）。
pub(crate) fn is_set_constraints_head(tokens: &[Token]) -> bool {
    ident_is(tokens.first(), "SET") && ident_is(tokens.get(1), "CONSTRAINTS")
}

fn malformed() -> SqlSurfaceError {
    SqlSurfaceError::unsupported("malformed SET CONSTRAINTS statement")
}

/// `SET CONSTRAINTS { ALL | <name> [, ...] } { DEFERRED | IMMEDIATE } [;]` を検証する。`ALL` と名前の混在・
/// 空の名前リスト・モードの欠落・余剰トークン・パラメータは `42601`。
pub(crate) fn validate_set_constraints_tokens(
    tokens: &[Token],
) -> Result<ValidatedSetConstraints, SqlSurfaceError> {
    let tokens = crate::sql::lexer::strip_one_trailing_semicolon(tokens);
    let rest = tokens.get(2..).ok_or_else(malformed)?;
    let (mode, body) = rest.split_last().ok_or_else(malformed)?;
    let deferred = if ident_is(Some(mode), "DEFERRED") {
        true
    } else if ident_is(Some(mode), "IMMEDIATE") {
        false
    } else {
        return Err(malformed());
    };
    if body.len() == 1 && ident_is(body.first(), "ALL") {
        return Ok(ValidatedSetConstraints {
            names: None,
            deferred,
        });
    }
    if body.is_empty() {
        return Err(malformed());
    }
    let mut names: Vec<ConstraintName> = Vec::new();
    let mut expect_name = true;
    for t in body {
        if expect_name {
            let n = match t {
                Token::Ident(n) if !n.eq_ignore_ascii_case("ALL") => ConstraintName {
                    schema: None,
                    name: n.clone(),
                },
                Token::QualifiedIdent { qualifier, name } => ConstraintName {
                    schema: Some(qualifier.clone()),
                    name: name.clone(),
                },
                _ => return Err(malformed()),
            };
            if !names.contains(&n) {
                if names.len() >= MAX_CONSTRAINT_NAMES {
                    return Err(malformed());
                }
                names.push(n);
            }
            expect_name = false;
        } else if matches!(t, Token::Punct(',')) {
            expect_name = true;
        } else {
            return Err(malformed());
        }
    }
    if expect_name {
        return Err(malformed());
    }
    Ok(ValidatedSetConstraints {
        names: Some(names),
        deferred,
    })
}

/// 自セッションの一時表が持つ制約のうち `wanted` に当たるもの（`relation_key` は一時表名、`schema_id` は `None`）。
/// 一時表は `FOREIGN KEY` を持てないので、`fk_deferrable` は常に `None`（`DEFERRED` は `42809`、`IMMEDIATE` は受理）。
fn temp_constraint_hits(
    session: &SessionState,
    wanted: &BTreeSet<String>,
) -> Vec<crate::catalog::NamedConstraintHit> {
    let mut hits = Vec::new();
    for table in session.temp_tables().names() {
        let Some(entry) = session.temp_tables().get(table) else {
            continue;
        };
        let schema = &entry.schema;
        let mut push = |name: &str| {
            if wanted.contains(name) {
                hits.push(crate::catalog::NamedConstraintHit {
                    schema_id: None,
                    name: name.to_string(),
                    relation_key: table.to_string(),
                    fk_deferrable: None,
                });
            }
        };
        if let Some(pk) = schema.primary_key_constraint_name_effective() {
            push(&pk);
        }
        for u in schema.unique_constraints() {
            push(u.name());
        }
        for c in schema.checks() {
            push(&c.name);
        }
    }
    hits
}

/// 名前を `tenant_id` の範囲で解決して適用対象にする。`ALL` はカタログを読まない。名前は入力順に判定し、
/// 最初の問題で止める（`42704`・`DEFERRED` が `NOT DEFERRABLE` を指すと `42809`・存在しない SCHEMA は `3F000`）。
/// `IMMEDIATE` が `NOT DEFERRABLE` に当たった分は何も変えない。結果は DEFERRABLE な外部キーだけ。
pub(crate) fn resolve_target(
    src: &impl crate::storage::read_source::ReadSource,
    session: &SessionState,
    tenant_id: &str,
    v: &ValidatedSetConstraints,
    check_usage: &dyn Fn(u64) -> Result<(), SqlSurfaceError>,
) -> Result<ConstraintTarget, SqlSurfaceError> {
    let Some(names) = &v.names else {
        return Ok(ConstraintTarget::All);
    };
    let wanted: BTreeSet<String> = names.iter().map(|n| n.name.clone()).collect();
    let hits = crate::catalog::find_constraints_by_name_in_txn(src, tenant_id, &wanted)
        .map_err(crate::catalog::table_lookup_error)?;
    // 未修飾名の探索順（search_path の SCHEMA。`public` は `None`）。点照会は要素数（上限 64）以下。
    let mut path: Vec<Option<u64>> = Vec::new();
    let mut by_schema_name: BTreeMap<String, Option<u64>> = BTreeMap::new();
    let mut lookup_schema = |name: &str| -> Result<Option<Option<u64>>, SqlSurfaceError> {
        let name = crate::sql::search_path::normalize_name(name);
        if let Some(found) = by_schema_name.get(&name) {
            return Ok(Some(*found));
        }
        let id = if name == "public" {
            Some(None)
        } else if crate::catalog::namespace::is_builtin_schema_name(&name) {
            None
        } else {
            crate::catalog::namespace::schema_id_in_txn(src, tenant_id, &name)
                .map_err(crate::catalog::table_lookup_error)?
                .map(Some)
        };
        // 解決した SCHEMA の USAGE（自テナント内の解決の後で見る。不在・他テナントは先に `None`）。
        if let Some(Some(sid)) = id {
            check_usage(sid)?;
        }
        if let Some(found) = id {
            by_schema_name.insert(name, found);
        }
        Ok(id)
    };
    for elem in session.search_path().elems() {
        if let Some(n) = crate::sql::search_path::expand_elem(session, elem) {
            // USAGE の無い SCHEMA は探索から黙って飛ばす（修飾名の指定だけが `42501`）。
            match lookup_schema(&n) {
                Ok(Some(id)) => {
                    if !path.contains(&id) {
                        path.push(id);
                    }
                }
                Ok(None) | Err(SqlSurfaceError::InsufficientPrivilege) => {}
                Err(e) => return Err(e),
            }
        }
    }
    let temp_hits = temp_constraint_hits(session, &wanted);
    let mut keys: BTreeSet<(String, String)> = BTreeSet::new();
    for n in names {
        let matches_in = |schema: Option<u64>| -> Vec<&crate::catalog::NamedConstraintHit> {
            hits.iter()
                .filter(|h| h.name == n.name && h.schema_id == schema)
                .collect()
        };
        let temp_matches = || -> Vec<&crate::catalog::NamedConstraintHit> {
            temp_hits.iter().filter(|h| h.name == n.name).collect()
        };
        let chosen: Vec<&crate::catalog::NamedConstraintHit> = match &n.schema {
            Some(q) if crate::sql::search_path::normalize_name(q) == "pg_temp" => temp_matches(),
            Some(q) => match lookup_schema(q)? {
                Some(id) => matches_in(id),
                None if crate::catalog::namespace::is_builtin_schema_name(
                    &crate::sql::search_path::normalize_name(q),
                ) =>
                {
                    Vec::new()
                }
                None => return Err(SqlSurfaceError::invalid_schema_name(q.clone())),
            },
            // 一時表は暗黙の `pg_temp` として `search_path` より先に見る。
            None => {
                let temp = temp_matches();
                if temp.is_empty() {
                    path.iter()
                        .map(|id| matches_in(*id))
                        .find(|m| !m.is_empty())
                        .unwrap_or_default()
                } else {
                    temp
                }
            }
        };
        if chosen.is_empty() {
            return Err(SqlSurfaceError::UndefinedConstraint {
                name: n.name.clone(),
            });
        }
        for h in chosen {
            match h.fk_deferrable {
                Some(true) => {
                    keys.insert((h.relation_key.clone(), h.name.clone()));
                }
                _ if v.deferred => {
                    return Err(SqlSurfaceError::ConstraintNotDeferrable {
                        name: n.name.clone(),
                    });
                }
                _ => {}
            }
        }
    }
    Ok(ConstraintTarget::Fks(keys))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(sql: &str) -> Result<ValidatedSetConstraints, SqlSurfaceError> {
        let tokens = crate::sql::lexer::tokenize(sql).expect("lex");
        assert!(is_set_constraints_head(&tokens));
        validate_set_constraints_tokens(&tokens)
    }

    #[test]
    fn accepts_all_and_names() {
        let v = parse("SET CONSTRAINTS ALL DEFERRED").expect("all");
        assert!(v.names.is_none() && v.deferred);
        let v = parse("set constraints a, s.b immediate;").expect("names");
        assert!(!v.deferred);
        let names = v.names.expect("names");
        assert_eq!(names.len(), 2);
        assert_eq!(names[1].schema.as_deref(), Some("s"));
    }

    #[test]
    fn deduplicates_names_keeping_order() {
        let v = parse("SET CONSTRAINTS b, a, b DEFERRED").expect("dup");
        let names: Vec<_> = v
            .names
            .expect("names")
            .into_iter()
            .map(|n| n.name)
            .collect();
        assert_eq!(names, ["b", "a"]);
    }

    #[test]
    fn rejects_malformed_forms() {
        for sql in [
            "SET CONSTRAINTS DEFERRED",
            "SET CONSTRAINTS ALL",
            "SET CONSTRAINTS a",
            "SET CONSTRAINTS ALL, a DEFERRED",
            "SET CONSTRAINTS a, ALL DEFERRED",
            "SET CONSTRAINTS a, DEFERRED",
            "SET CONSTRAINTS ,a DEFERRED",
            "SET CONSTRAINTS a b DEFERRED",
            "SET CONSTRAINTS a DEFERRED extra",
            "SET CONSTRAINTS ALL DEFERRED;;",
            "SET CONSTRAINTS",
        ] {
            let e = parse(sql).expect_err(sql);
            assert_eq!(e.wire_code(), "42601", "{sql}");
        }
    }

    #[test]
    fn parameter_placeholder_is_rejected() {
        let tokens = crate::sql::lexer::tokenize("SET CONSTRAINTS $1 DEFERRED");
        if let Ok(tokens) = tokens {
            assert!(validate_set_constraints_tokens(&tokens).is_err());
        }
    }
}
