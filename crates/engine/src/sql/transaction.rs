//! 明示トランザクション `BEGIN`/`COMMIT`/`ROLLBACK`（SQL-31・TASK-221）の構文受理と、
//! セッション単位の状態機械 [`SessionTransaction`]。詳細は `docs/design/explicit-transaction.md`。
//!
//! `wire-server` の両クエリ経路が接続ごとに 1 つの [`SessionTransaction`] を保持し、
//! `core::EngineCore::execute_sql_in_txn`／`execute_parsed_in_txn` へ `&mut` で渡す。`Idle` の間は
//! autocommit 経路（[`crate::core::EngineCore::execute_sql_in_session`]）とビット同一、`Active` の間は
//! `BEGIN` 時点の読み取りスナップショットと共有 `redb::WriteTransaction`
//! （[`crate::storage::Storage::begin_explicit_write_txn`]）を保持し、複数の書き込み文を 1 回の commit にまとめる。
//!
//! commit 成功境界（`RECOVER-5`・`RECOVER-6`）: point of no return は `COMMIT` 文が呼ぶ
//! [`crate::recovery::commit_boundary::commit`] の 1 回のみ。台帳（`RECOVER-12`）は共有 `write_txn`
//! 内に記録され、`ROLLBACK`・接続断（drop）で行とともに消える。
//!
//! 暗黙トランザクション（Issue #1175・WIRE-16）: 書き込みが最後以外にある複数文メッセージは、wire 層が
//! [`SessionTransaction::begin_implicit`] で全体を 1 つの Tx にして原子的に実行する。起源（`TxnOrigin`）が
//! `Implicit` の `Active` は、`ROLLBACK` を発行できないためエラー・上限超過で `Failed` ではなく `Idle` へ戻る。
//! 拡張クエリの Sync 区間（Issue #4321）は範囲 `SyncSection` の暗黙 Tx で、メッセージをまたぐ。区間内の
//! `COMMIT`／`ROLLBACK` は区間を確定／破棄し、`BEGIN` は writer を保持したまま明示 Tx へ昇格する。
//!
//! 読み取り源（Issue #1179・#2403）は [`SessionTransaction::read_source`] が選ぶ。未 commit の変更が
//! 無い間は確定状態（キャッシュ利用可）、変更を持つ間（[`SessionTransaction::dirty_tables`] が非空）は
//! 共有書き込みトランザクションから読む（世代キーのキャッシュは使わない）。

use std::collections::HashSet;
use std::time::{Duration, Instant};

use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::lexer::{Keyword, Token};
use crate::sql::mode::SessionState;
use crate::storage::writer_use::WriterUse;

/// `BEGIN`/`COMMIT`/`ROLLBACK`（別名 `START TRANSACTION`/`END`/`ABORT`。Issue #1930）の
/// 種別（構造検証のみ。実行は [`SessionTransaction`] が担う）。契約は SQL-69・SQL-31 の
/// ポインタ先に従う。`END` は `Commit`、`ABORT` は `Rollback` へ写像する。
///
/// **BREAKING CHANGE**（Issue #1930）: variant `StartTransaction` を追加した。
/// **BREAKING CHANGE**（Issue #1942）: savepoint 系の 3 variant（`Savepoint`・
/// `RollbackToSavepoint`・`ReleaseSavepoint`）を追加した。名前は
/// [`ValidatedTxnControl::savepoint_name`] が持つ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxnControl {
    Begin,
    StartTransaction,
    Commit,
    Rollback,
    /// `SAVEPOINT <name>`（SQL-69・Issue #1942）。
    Savepoint,
    /// `ROLLBACK [WORK|TRANSACTION] TO [SAVEPOINT] <name>`（SQL-69・Issue #1942）。
    RollbackToSavepoint,
    /// `RELEASE [SAVEPOINT] <name>`（SQL-69・Issue #1942）。
    ReleaseSavepoint,
}

fn ident_is(tok: Option<&Token>, word: &str) -> bool {
    matches!(tok, Some(Token::Ident(n)) if n.eq_ignore_ascii_case(word))
}

/// 先頭トークン列がトランザクション制御文（別名・`PREPARE TRANSACTION` を含む）かどうか。
/// `core.rs` の parse 入口・一時表経路のトークン走査免除が共通で使う（SQL-31・SQL-69 (1)）。
/// 受理可否の検証は [`validate_transaction_control_tokens`] が担う。
pub(crate) fn is_transaction_control_head(tokens: &[Token]) -> bool {
    let first = tokens.first();
    [
        "BEGIN",
        "COMMIT",
        "ROLLBACK",
        "END",
        "ABORT",
        "SAVEPOINT",
        "RELEASE",
    ]
    .iter()
    .any(|w| ident_is(first, w))
        || ((ident_is(first, "START") || ident_is(first, "PREPARE"))
            && ident_is(tokens.get(1), "TRANSACTION"))
}

/// トランザクションのアクセスモード（SQL-38・Issue #1932）。`BEGIN READ ONLY`／
/// `BEGIN READ WRITE` の修飾子を表し、[`ActiveTxn`] が保持する。読み取り専用
/// は、`ReadOnly` の Tx が writer を一度も取らないことで成立する。書き込み系の文は
/// `core.rs` の許可リスト判定（Issue #1934）が、取りこぼした経路は
/// [`SessionTransaction::ensure_writer_with`] が `25006` で拒否する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxnAccessMode {
    ReadWrite,
    ReadOnly,
}

/// `BEGIN ISOLATION LEVEL ...` でクライアントが要求した分離レベル（SQL-38 (1) ポインタ・Issue #1938）。
/// 要求を記録するだけで書き込みの保証は変えない（実行は単一ライタの直列化のまま。アドバイザリロック取得後の
/// 読み取り起点の開き直しだけがこの値を見る。
/// `crate::txn::IsolationLevel` 参照）。後続の `SET TRANSACTION` 系・表示系が読む口として
/// [`SessionTransaction::isolation_level`] から取り出せる。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestedIsolationLevel {
    ReadUncommitted,
    ReadCommitted,
    RepeatableRead,
    Serializable,
}

/// [`validate_transaction_control_tokens`] の検証結果。`access_mode` は `BEGIN` で
/// 明示されたときだけ `Some`（`COMMIT`／`ROLLBACK` は常に `None`）。`None` のときは
/// セッションの既定（`SET SESSION CHARACTERISTICS`。Issue #1939）が適用される。`core.rs` の
/// `ParsedSql::Transaction` が保持し、実行時に `begin_with_mode` へ渡される。
///
/// **BREAKING CHANGE**（Issue #1942）: `savepoint_name` を追加し、`String` を持つため `Copy` を外した。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedTxnControl {
    pub control: TxnControl,
    pub access_mode: Option<TxnAccessMode>,
    /// `BEGIN ISOLATION LEVEL` で明示されたときだけ `Some`（Issue #1938）。
    pub isolation_level: Option<RequestedIsolationLevel>,
    /// savepoint 系 3 種（Issue #1942）のときだけ `Some`。照合は大文字小文字を区別する完全一致。
    pub savepoint_name: Option<String>,
}

/// `SAVEPOINT`／`RELEASE`／`ROLLBACK TO` の名前部分を解析する（SQL-69・Issue #1942）。
/// 残りが `<name>` 1 トークン、または `SAVEPOINT <name>` の 2 トークンのときだけ受理する。
/// 名前は識別子（`Ident`・引用付き `NULL`）に限り `validate_identifier` で検証する。それ以外
/// （キーワード・数値・余分な後続トークン）は `42601`。受信トークンのため添字は使わない。
fn parse_savepoint_name(
    rest: &[Token],
    allow_savepoint_kw: bool,
) -> Result<String, SqlSurfaceError> {
    let bad = || SqlSurfaceError::unsupported("malformed savepoint statement");
    let (first, tail) = rest.split_first().ok_or_else(bad)?;
    let name_tok = if allow_savepoint_kw && !tail.is_empty() && ident_is(Some(first), "SAVEPOINT") {
        match tail.split_first() {
            Some((n, [])) => n,
            _ => return Err(bad()),
        }
    } else if tail.is_empty() {
        first
    } else {
        return Err(bad());
    };
    let (Token::Ident(raw) | Token::QuotedNull(raw)) = name_tok else {
        return Err(bad());
    };
    crate::catalog::validate_identifier(raw).map_err(|_| bad())?;
    Ok(raw.clone())
}

fn savepoint_control(control: TxnControl, name: String) -> ValidatedTxnControl {
    ValidatedTxnControl {
        control,
        access_mode: None,
        isolation_level: None,
        savepoint_name: Some(name),
    }
}

fn unsupported_txn_mode() -> SqlSurfaceError {
    SqlSurfaceError::unsupported("unsupported transaction mode")
}

/// `BEGIN` のモード句 1 項目。アクセスモードか分離レベルのどちらか。
enum TxnModeItem {
    Access(TxnAccessMode),
    Isolation(RequestedIsolationLevel),
}

/// `ISOLATION LEVEL <レベル>` 項目を 1 つ消費する（先頭が `ISOLATION` の前提）。
/// 不完全・未知のレベルは `42601`（fail-closed。入力語はメッセージへ含めない）。
fn parse_isolation_level_item(
    rest: &[Token],
) -> Result<(RequestedIsolationLevel, &[Token]), SqlSurfaceError> {
    fn word<'a>(rest: &'a [Token], kw: &str) -> Option<&'a [Token]> {
        match rest.split_first() {
            Some((Token::Ident(w), tail)) if w.eq_ignore_ascii_case(kw) => Some(tail),
            _ => None,
        }
    }
    let rest = word(rest, "ISOLATION").ok_or_else(unsupported_txn_mode)?;
    let rest = word(rest, "LEVEL").ok_or_else(unsupported_txn_mode)?;
    if let Some(t) = word(rest, "SERIALIZABLE") {
        return Ok((RequestedIsolationLevel::Serializable, t));
    }
    if let Some(t) = word(rest, "REPEATABLE") {
        let t = word(t, "READ").ok_or_else(unsupported_txn_mode)?;
        return Ok((RequestedIsolationLevel::RepeatableRead, t));
    }
    if let Some(t) = word(rest, "READ") {
        if let Some(t) = word(t, "COMMITTED") {
            return Ok((RequestedIsolationLevel::ReadCommitted, t));
        }
        if let Some(t) = word(t, "UNCOMMITTED") {
            return Ok((RequestedIsolationLevel::ReadUncommitted, t));
        }
    }
    Err(unsupported_txn_mode())
}

/// `BEGIN` のモード句 1 項目（`READ ONLY`／`READ WRITE`／`ISOLATION LEVEL ...`）を読み、
/// 残りのトークンを返す。未知の語・単独の `READ` は `42601`（fail-closed）。
fn parse_txn_mode_item(rest: &[Token]) -> Result<(TxnModeItem, &[Token]), SqlSurfaceError> {
    if matches!(rest.first(), Some(Token::Ident(x)) if x.eq_ignore_ascii_case("ISOLATION")) {
        let (level, tail) = parse_isolation_level_item(rest)?;
        return Ok((TxnModeItem::Isolation(level), tail));
    }
    let word = |t: Option<&Token>, w: &str| matches!(t, Some(Token::Ident(x)) if x.eq_ignore_ascii_case(w));
    if !word(rest.first(), "READ") {
        return Err(unsupported_txn_mode());
    }
    let after_read = rest.split_first().map_or(&[][..], |(_, t)| t);
    let mode = if word(after_read.first(), "ONLY") {
        TxnAccessMode::ReadOnly
    } else if word(after_read.first(), "WRITE") {
        TxnAccessMode::ReadWrite
    } else {
        return Err(unsupported_txn_mode());
    };
    let tail = after_read.split_first().map_or(&[][..], |(_, t)| t);
    Ok((TxnModeItem::Access(mode), tail))
}

/// トランザクションのモード列（`READ ONLY`／`READ WRITE`／`ISOLATION LEVEL ...`。区切りは任意の `,`
/// か空白）を読み切る。`BEGIN`・`SET TRANSACTION`・`SET SESSION CHARACTERISTICS AS TRANSACTION`
/// が共有する語彙の唯一の実装（面ごとの受理範囲のずれを防ぐ）。空列は `(None, None)`。同種項目の
/// 重複・未知の語・末尾の `,` は `42601`（fail-closed）。受信 SQL 由来のため添字は使わず、
/// ループはトークン数で有界。
fn parse_txn_mode_list(
    mut rest: &[Token],
) -> Result<(Option<TxnAccessMode>, Option<RequestedIsolationLevel>), SqlSurfaceError> {
    let mut access_mode = None;
    let mut isolation_level = None;
    let mut first = true;
    while !rest.is_empty() {
        if !first {
            if let Some((Token::Punct(','), tail)) = rest.split_first() {
                rest = tail;
            }
        }
        first = false;
        let (item, tail) = parse_txn_mode_item(rest)?;
        let duplicated = match item {
            TxnModeItem::Access(m) => access_mode.replace(m).is_some(),
            TxnModeItem::Isolation(l) => isolation_level.replace(l).is_some(),
        };
        if duplicated {
            return Err(unsupported_txn_mode());
        }
        rest = tail;
    }
    Ok((access_mode, isolation_level))
}

/// `SET TRANSACTION ...`／`SET SESSION CHARACTERISTICS AS TRANSACTION ...` の適用範囲。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetTxnScope {
    /// `SET TRANSACTION`: 実行中の明示トランザクションだけに効く。
    Transaction,
    /// `SET SESSION CHARACTERISTICS AS TRANSACTION`: 以後の `BEGIN`／`START TRANSACTION` の既定。
    SessionDefault,
}

/// [`validate_set_transaction_tokens`] の検証結果（Issue #1939。SQL-38 (7)(a) のポインタ先に従う）。
/// `None` の項目は文で指定されなかったもの（既存値を変えない）。`core.rs` の
/// `ParsedSql::SetTransaction` が保持する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ValidatedSetTransaction {
    pub scope: SetTxnScope,
    pub access_mode: Option<TxnAccessMode>,
    pub isolation_level: Option<RequestedIsolationLevel>,
}

/// 先頭が `SET TRANSACTION` または `SET SESSION CHARACTERISTICS` か。`core.rs` の parse 入口と
/// 一時表経路のトークン走査免除が共通で使う。受理可否は [`validate_set_transaction_tokens`] が決める。
pub(crate) fn is_set_transaction_head(tokens: &[Token]) -> bool {
    ident_is(tokens.first(), "SET")
        && (ident_is(tokens.get(1), "TRANSACTION")
            || (ident_is(tokens.get(1), "SESSION") && ident_is(tokens.get(2), "CHARACTERISTICS")))
}

/// `SET TRANSACTION <モード列>` と `SET SESSION CHARACTERISTICS AS TRANSACTION <モード列>` を
/// 検証する。モード列は `BEGIN` と同じ語彙で、空列は `42601`。`[NOT] DEFERRABLE`・`SNAPSHOT`
/// などは `BEGIN` と揃えて `42601`（どれか 1 つの面だけで受理しない）。
pub(crate) fn validate_set_transaction_tokens(
    tokens: &[Token],
) -> Result<ValidatedSetTransaction, SqlSurfaceError> {
    // 末尾の単一 `;` を受理する（Issue #3171）。
    let tokens = crate::sql::lexer::strip_one_trailing_semicolon(tokens);
    let rest = match tokens.split_first() {
        Some((first, tail)) if ident_is(Some(first), "SET") => tail,
        _ => return Err(unsupported_txn_mode()),
    };
    let (scope, rest) = match rest.split_first() {
        Some((t, tail)) if ident_is(Some(t), "TRANSACTION") => (SetTxnScope::Transaction, tail),
        Some((t, tail)) if ident_is(Some(t), "SESSION") => {
            let tail = match tail.split_first() {
                Some((c, t)) if ident_is(Some(c), "CHARACTERISTICS") => t,
                _ => return Err(unsupported_txn_mode()),
            };
            let tail = match tail.split_first() {
                Some((a, t)) if ident_is(Some(a), "AS") => t,
                _ => return Err(unsupported_txn_mode()),
            };
            match tail.split_first() {
                Some((t, tail)) if ident_is(Some(t), "TRANSACTION") => {
                    (SetTxnScope::SessionDefault, tail)
                }
                _ => return Err(unsupported_txn_mode()),
            }
        }
        _ => return Err(unsupported_txn_mode()),
    };
    if rest.is_empty() {
        return Err(unsupported_txn_mode());
    }
    let (access_mode, isolation_level) = parse_txn_mode_list(rest)?;
    Ok(ValidatedSetTransaction {
        scope,
        access_mode,
        isolation_level,
    })
}

/// トランザクション制御文の規範形を受理する。`BEGIN`/`START TRANSACTION`/`COMMIT`/`END`/
/// `ROLLBACK`/`ABORT`（`START TRANSACTION` 以外は `[WORK|TRANSACTION]` 修飾語を許容し、
/// `BEGIN` に限りアクセスモード `READ ONLY`／`READ WRITE` を受理）。
/// 未対応・不正な後続句は拒否する（fail-closed。エラー契約は SQL-69・SQL-38 のポインタ先に従う）。先頭が制御文の語で
/// あることは呼び出し元（[`is_transaction_control_head`]）が確認済みの前提。
pub(crate) fn validate_transaction_control_tokens(
    tokens: &[Token],
) -> Result<ValidatedTxnControl, SqlSurfaceError> {
    // 末尾の単一 `;` を受理する（Issue #3171）。`;;`・途中の `;` は従来どおり 42601。
    let tokens = crate::sql::lexer::strip_one_trailing_semicolon(tokens);
    let Some((Token::Ident(head), tail)) = tokens.split_first() else {
        return Err(SqlSurfaceError::unsupported(
            "malformed transaction control statement",
        ));
    };
    if head.eq_ignore_ascii_case("PREPARE") {
        return Err(SqlSurfaceError::feature_not_supported(
            "PREPARE TRANSACTION is not supported",
        ));
    }
    // 受信 SQL 由来のトークン列のため添字スライスを使わず `split_first` で進める。
    if head.eq_ignore_ascii_case("START") {
        return match tail.split_first() {
            Some((Token::Ident(kw), rest)) if kw.eq_ignore_ascii_case("TRANSACTION") => {
                if rest.is_empty() {
                    Ok(ValidatedTxnControl {
                        control: TxnControl::StartTransaction,
                        access_mode: None,
                        isolation_level: None,
                        savepoint_name: None,
                    })
                } else {
                    Err(SqlSurfaceError::unsupported(
                        "unsupported clause after transaction control statement",
                    ))
                }
            }
            _ => Err(SqlSurfaceError::unsupported(
                "malformed transaction control statement",
            )),
        };
    }
    if head.eq_ignore_ascii_case("SAVEPOINT") {
        return Ok(savepoint_control(
            TxnControl::Savepoint,
            parse_savepoint_name(tail, false)?,
        ));
    }
    if head.eq_ignore_ascii_case("RELEASE") {
        return Ok(savepoint_control(
            TxnControl::ReleaseSavepoint,
            parse_savepoint_name(tail, true)?,
        ));
    }
    let ctrl = if head.eq_ignore_ascii_case("BEGIN") {
        TxnControl::Begin
    } else if head.eq_ignore_ascii_case("COMMIT") || head.eq_ignore_ascii_case("END") {
        TxnControl::Commit
    } else if head.eq_ignore_ascii_case("ROLLBACK") || head.eq_ignore_ascii_case("ABORT") {
        TxnControl::Rollback
    } else {
        return Err(SqlSurfaceError::unsupported(
            "malformed transaction control statement",
        ));
    };

    let mut rest = match tail.split_first() {
        Some((Token::Ident(kw), t))
            if kw.eq_ignore_ascii_case("WORK") || kw.eq_ignore_ascii_case("TRANSACTION") =>
        {
            t
        }
        _ => tail,
    };
    // `ROLLBACK [WORK|TRANSACTION] TO [SAVEPOINT] <name>`（SQL-69・Issue #1942）。`ABORT TO` は
    // PostgreSQL の文法にも無いため従来どおり後続句として拒否する。
    if ctrl == TxnControl::Rollback && head.eq_ignore_ascii_case("ROLLBACK") {
        if let Some((Token::Ident(to), after)) = rest.split_first() {
            if to.eq_ignore_ascii_case("TO") {
                return Ok(savepoint_control(
                    TxnControl::RollbackToSavepoint,
                    parse_savepoint_name(after, true)?,
                ));
            }
        }
    }
    if ctrl != TxnControl::Begin && matches!(rest.first(), Some(Token::Keyword(Keyword::And))) {
        let after = rest.get(1);
        let chain =
            ident_is(after, "CHAIN") || (ident_is(after, "NO") && ident_is(rest.get(2), "CHAIN"));
        if chain {
            return Err(SqlSurfaceError::feature_not_supported(
                "AND CHAIN is not supported",
            ));
        }
    }
    let mut access_mode = None;
    let mut isolation_level = None;
    if ctrl == TxnControl::Begin {
        (access_mode, isolation_level) = parse_txn_mode_list(rest)?;
        rest = &[];
    }
    if !rest.is_empty() {
        return Err(SqlSurfaceError::unsupported(
            "unsupported clause after transaction control statement",
        ));
    }
    Ok(ValidatedTxnControl {
        control: ctrl,
        access_mode,
        isolation_level,
        savepoint_name: None,
    })
}

/// Tx の外の `COMMIT`・`ROLLBACK` の警告を積む（PostgreSQL と同じ固定文言。入力値を含めない。Issue #4540）。
fn warn_no_transaction_in_progress() {
    crate::notice::push_notice(crate::notice::Notice {
        level: crate::notice::NoticeLevel::Warning,
        sqlstate: "25P01".to_string(),
        message: "there is no transaction in progress".to_string(),
        detail: None,
        hint: None,
    });
}

/// SQL テキストの先頭トークンが `ROLLBACK`／`ABORT`（大小無視）かどうか。明示トランザクションが
/// `Failed` の間に受理してよい文かを parse 前に判定するために使う（SQL-31・TASK-221。
/// `core::EngineCore::execute_sql_in_txn`、wire-server の拡張クエリ Parse が呼ぶ）。
/// `END`・`COMMIT` は false（失敗状態では受理しない）。規範形の検証は通常どおり
/// parse に任せる。字句解析に失敗した入力は `false`（fail-closed）。
///
/// `ROLLBACK [WORK|TRANSACTION] TO ...`（Issue #1942）は Tx 全体の `ROLLBACK` ではないため
/// `false`。Failed 中に `ROLLBACK TO` も通す判定は [`is_allowed_while_failed`]（Issue #1947）。
pub fn is_rollback_statement(sql: &str) -> bool {
    let Some(tokens) = crate::sql::lexer::tokenize(sql).ok() else {
        return false;
    };
    let Some((Token::Ident(name), tail)) = tokens.split_first() else {
        return false;
    };
    if !(name.eq_ignore_ascii_case("ROLLBACK") || name.eq_ignore_ascii_case("ABORT")) {
        return false;
    }
    let rest = match tail.split_first() {
        Some((Token::Ident(kw), t))
            if kw.eq_ignore_ascii_case("WORK") || kw.eq_ignore_ascii_case("TRANSACTION") =>
        {
            t
        }
        _ => tail,
    };
    !ident_is(rest.first(), "TO")
}

/// 構文検証まで通る Tx 全体の `ROLLBACK`／`ABORT` か（Issue #4540）。[`is_rollback_statement`] は先頭の語と
/// `TO` の有無しか見ないため、`ROLLBACK AND CHAIN` や不正な後続句を除く必要がある呼び出し元が使う。
pub fn is_plain_rollback_statement(sql: &str) -> bool {
    crate::sql::lexer::tokenize(sql)
        .ok()
        .and_then(|tokens| validate_transaction_control_tokens(&tokens).ok())
        .is_some_and(|v| v.control == TxnControl::Rollback)
}

/// PL/pgSQL の内部 savepoint の名前（Issue #2227）。NUL を含むため、SQL 字句解析器を通る利用者の
/// `SAVEPOINT`／`RELEASE`／`ROLLBACK TO` の名前とは決して一致しない。
const PL_INTERNAL_SAVEPOINT_NAME: &str = "\0plpgsql-exception-block";

/// 明示トランザクションが `Failed` の間に受理してよい文かを parse 前に判定する（Issue #1947・
/// SQL-31・SQL-69 のポインタ）。真になるのは [`is_rollback_statement`] が真の `ROLLBACK`／`ABORT` と、
/// `ROLLBACK [WORK|TRANSACTION] TO ...`（savepoint への復帰）だけ。`ABORT TO` は構文上受理しない
/// ため偽。字句解析に失敗した入力は偽（fail-closed）。`core::EngineCore::execute_sql_in_txn` と
/// wire-server の拡張クエリ Parse が呼ぶ。名前の妥当性・復帰の可否は通常どおり parse と
/// [`SessionTransaction::rollback_to_savepoint`] が判定する。
pub fn is_allowed_while_failed(sql: &str) -> bool {
    if is_rollback_statement(sql) {
        return true;
    }
    let Some(tokens) = crate::sql::lexer::tokenize(sql).ok() else {
        return false;
    };
    let Some((Token::Ident(name), tail)) = tokens.split_first() else {
        return false;
    };
    if !name.eq_ignore_ascii_case("ROLLBACK") {
        return false;
    }
    let rest = match tail.split_first() {
        Some((Token::Ident(kw), t))
            if kw.eq_ignore_ascii_case("WORK") || kw.eq_ignore_ascii_case("TRANSACTION") =>
        {
            t
        }
        _ => tail,
    };
    ident_is(rest.first(), "TO")
}

/// [`SessionTransaction`] の対外的な状態（WIRE-19。`wire-server::result_encoder::
/// encode_ready_for_query` が `ReadyForQuery` の状態バイト `'I'`／`'T'`／`'E'`へ
/// 写像する入口。簡易・拡張クエリ両プロトコルへ結線済み）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionStatus {
    Idle,
    InTransaction,
    Failed,
}

/// `Active` なトランザクションの起源（Issue #1175）。`Explicit` はクライアントの
/// `BEGIN` で始まり、エラーで `Failed` へ遷移して `ROLLBACK` を待つ。`Implicit` は
/// `BEGIN` を含まない複数文メッセージ、または拡張クエリの Sync 区間を原子的に実行するために
/// wire 層が開始するもの（範囲は [`ImplicitScope`]）。成功なら [`SessionTransaction::commit_implicit`]、
/// エラーなら [`SessionTransaction::fail`] 等が `Idle` へ戻す。クライアントが発行していない
/// `ROLLBACK` を待つ `Failed` に接続が固まることは無い。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TxnOrigin {
    Explicit,
    Implicit,
}

/// 暗黙 Tx の範囲。`Message` は 1 メッセージ内で閉じる複数文、`SyncSection` は拡張クエリの
/// Sync 区間（最初の書き込み Execute から Sync まで。Issue #4321）。`SyncSection` だけが
/// 区間内の `COMMIT`／`ROLLBACK`／`BEGIN`（明示 Tx への昇格）を受理する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImplicitScope {
    Message,
    SyncSection,
}

/// Tx 内で登録済みの `operation_id` の登録順ログと照合用集合（Issue #1944）。
///
/// `ActiveTxn` が保持し、`check_statement_limits` が重複を `25000` で拒否する。`SAVEPOINT` は
/// ログ長を水位として記録し、`ROLLBACK TO` が [`Self::truncate_to`] で水位より後を取り消す。
/// ログ長は文数上限で有界になる。
#[derive(Debug, Default)]
struct SeenOperationIds {
    order: Vec<String>,
    set: HashSet<String>,
}

impl SeenOperationIds {
    /// 新規なら登録して `true`、登録済みなら `false`。
    fn insert(&mut self, id: &str) -> bool {
        if self.set.insert(id.to_string()) {
            self.order.push(id.to_string());
            true
        } else {
            false
        }
    }

    /// 現在のログ長（savepoint の水位）。
    fn len(&self) -> usize {
        self.order.len()
    }

    /// 水位 `wm` より後に登録された ID を取り消す。
    fn truncate_to(&mut self, wm: usize) {
        if wm >= self.order.len() {
            return;
        }
        for id in self.order.drain(wm..) {
            self.set.remove(&id);
        }
    }
}

/// 明示・暗黙 Tx の共有 write txn へ表・索引の DDL を積んだ印と、commit 成功後にだけ行う副作用
/// （SQL-80・Issue #3313。設計記録は `docs/design/explicit-transaction.md`）。
///
/// DDL 本体は autocommit と同じ `_in_txn` 本体へ共有 write txn を渡して実行する（カタログの書き込みは
/// redb の txn に載るため ROLLBACK で行・索引と一緒に消える）。一方で、メモリ上の状態（採番器の現在値）は
/// commit 成功後にだけ変える（書き込み中に共有のインメモリ状態を変えない。#1179 と同じ監査観点）。
/// `ActiveTxn` と一緒に捨てるため、ROLLBACK・失敗・期限切れ・drop では何も実行されない。
#[derive(Default)]
struct TxnDdlState {
    /// DDL を 1 度でも積み始めたか。途中で失敗しても立てたままにし、読み取り源を常に writer にする
    /// 判定に使う。失敗した DDL は、それより前の savepoint への `ROLLBACK TO` でだけ取り消せる
    /// （差分は redb の実内容から取るので部分的な書き込みも時点へ戻る。印も `WriteMarks` の水位で戻る。
    /// Issue #3317）。
    started: bool,
    /// 後続の参照を受理しない形（SCHEMA 配下の `DROP MATERIALIZED VIEW`・`RENAME COLUMN`・取り直し・ビューの置換、
    /// 改名先が確定済みの `RENAME TO`・`SET SCHEMA`）の DDL を積んだか。改名の 3 形は旧名の ACL・ポリシーが
    /// 別の表へ効く経路を断つ意図的な拒否で、列挙は `docs/design/explicit-transaction.md`「#4335 の実装記録」。
    /// この間は DDL 以外の文を `0A000` にする。
    removed: bool,
    /// 表・索引・ビュー・SEQUENCE（Issue #3779）・所有 SEQUENCE を道連れにした `DROP TABLE`（Issue #3780）を DROP し、後続の参照を結線済みの形（Issue #3549・#3720）で積んだか。`removed` と違い許可リストは
    /// 閉じず、解析は重ね見（`sql::txn_overlay`）が消えた表・ビューを「無い」とする。本印の間の同名の作成は作り直し
    /// （`recreated`。`classify_retake`。SCHEMA 配下だけ `removed`）。INSERT トリガは実行本体の発火に任せる（Issue #3771）。
    dropped: bool,
    /// 結線済みの形（public の表・SEQUENCE の単独 `RENAME TO`。改名先が確定済みカタログに無い）で改名したか（Issue #3782）。
    /// 常に `dropped` と同時に立てる（旧名の再作成の検出を `dropped` に任せるため）。立っている間は ACL の判定を write txn で行い、
    /// CTAS・ビュー系の DDL は閉じたままにする。
    renamed: bool,
    /// 結線済みの `RENAME COLUMN`（public の表）を積んだか（Issue #3783）。`dropped` は立てない。立っている間は
    /// ACL・列の形の判定を write txn で行う（本体〔関数・トリガ〕の解析ゲートも write txn を読む）。CTAS・ビュー系の DDL は閉じたままにする。
    column_renamed: bool,
    /// 結線済みの `DROP COLUMN`（SCHEMA 配下の表を含む。複数アクションの子を含む）を積んだか（Issue #4208）。確定済みカタログには旧列の ACL が
    /// 残る一方、write txn の ACL は DROP が消しているため、立っている間は ACL の判定を write txn で行う（同名の列を `ADD COLUMN` し直しても
    /// 旧付与が効かない）。`column_renamed` と違い、列の名前は消えるだけで表・ビューの名前解決は変えないため、CTAS・ビュー系の DDL は閉じない。
    column_dropped: bool,
    /// 作り直し（確定済みカタログに在る名前を同じ Tx の DROP・改名で空けて作った。種類は問わない）か、ビューの置換を
    /// 積んだか。置換だけの形は `dropped` を伴わない。立っている間は ACL・所有者・解決の判定を write txn で行い
    /// （旧オブジェクトの ACL を引き継がない）、CTAS と要素つき `CREATE SCHEMA` は閉じたままにする。
    recreated: bool,
    /// 権限・ポリシー・行セキュリティ・ロール・トリガ・関数の削除の DDL を積んだか（SQL-80・Issue #3316）。
    /// これらを読む判定（権限ゲート・ポリシー適用・トリガの発火・関数の解決）は確定済みのカタログを引くため、
    /// この間の後続の読み書き・`SET ROLE`・ルーチン呼び出しは古い判定で通さず `0A000` にする（fail-closed。
    /// 結線までの暫定の規則。受け皿は #3311）。`started` も同時に立てる。
    /// 種別ごとの集合で持つ（[`GuardedMarks`]）。後続文ゲートは結線済みの種別の部分集合かで判定し（`txn_ddl.rs` の `WIRED_GUARDED_KINDS`）、
    /// ほかの読み手は和（[`SessionTransaction::has_guarded_ddl`]）を見る。
    guarded: GuardedMarks,
    /// 表・索引の DDL を積んだか（SQL-80・Issue #3316）。同じ Tx で作った public 表が、確定済みカタログで
    /// `search_path` により SCHEMA 配下の同名の表へ解決された名前を隠す。そのため、この間は SCHEMA 配下の内部キーへ
    /// 解決された対象を持つ本種別の DDL を `0A000` にする（別の表の権限・ポリシーを変える fail-open を防ぐ。受け皿は #3315）。
    relations_changed: bool,
    /// commit 成功後にメモリ上の現在値を捨てる SEQUENCE の内部 ID（DROP TABLE・DROP COLUMN・DROP SEQUENCE が
    /// 削除した SEQUENCE）。内部 ID は ROLLBACK で再利用されうるが、払い出しのたびにその ID のカーソルを
    /// 捨てる（`catalog::sequence::create_sequence_in_txn_evicting`）ため、commit の後に捨てても害はない。
    evict_sequences: Vec<u64>,
    /// 要素なしの `CREATE SCHEMA` で空の SCHEMA を新しく足したか（Issue #3726。#3315 の `schema_changed` の片割れ）。
    /// 後続文の `search_path` の解決と作成先の選択は確定済みカタログを読むため、立てた後は 2 つの印の和
    /// （[`SessionTransaction::ddl_schema_changed`]）で SCHEMA の DDL・セッション変数の `SET`/`SHOW` 以外を
    /// `0A000` にする（暫定。受け皿は #3311）。空の SCHEMA の追加は既存の関係の解決を変えないため、
    /// 後続で緩める対象はこちらだけ。Issue #3748 で、この印だけの Tx は列挙した形（SELECT・DML・EXPLAIN・COPY）を受理する
    /// （`core/txn_ddl.rs` の `schema_added_allows`。読み手の一覧は `docs/design/explicit-transaction.md` の「#3748 の実装記録」）。`ROLLBACK TO` でも戻さない（安全側。後続文の拒否が増えるだけで
    /// 部分的な DDL を通す経路は作らない。`WriteMarks`・`DdlMarkSnapshot` にも入れない）。
    /// Issue #3749・#4036 で、この印だけの Tx は `CREATE TABLE`・`CREATE TYPE`・データ変更 CTE・`setval`・CTAS も受理する（作成後の拡張クエリの受理は #4033）。
    schema_added: bool,
    /// SCHEMA を削除・改名したか、または要素つきの `CREATE SCHEMA` を積んだか（Issue #3726）。名前が消える・変わる、
    /// または SCHEMA 配下に関係・ビュー・SEQUENCE が作られるため、後続文の名前解決が食い違いうる。要素つき作成は
    /// SCHEMA の追加でもあるが配下の関係を作るので、空の SCHEMA を前提に緩める後続（#3748）の対象に入れないよう
    /// こちらへ分類する。立てた後の拒否の範囲は `schema_added` と同じ（和で判定）。`schema_added` とは独立に
    /// 単調に立ち、`ROLLBACK TO` でも戻さない。
    schema_reshaped: bool,
    /// この Tx で空の SCHEMA を `DROP SCHEMA`（`RESTRICT`）で消したか（Issue #4338）。既存の関係の解決を変えないため、
    /// `schema_added` と同じ範囲の後続文を受理する（[`SessionTransaction::ddl_schema_empty_changes_only`]）。
    /// `schema_added` と同じく `ROLLBACK TO` でも戻さない。
    schema_dropped_empty: bool,
    /// Tx 内の表・索引の見え方（カタログの版）を表す単調増加の番号（Issue #3551）。DDL を積み始めるたびと
    /// `ROLLBACK TO` のたびに進める。`WriteMarks` には含めず、`ROLLBACK TO` で値を戻さない（戻すと、取り消した
    /// DDL の後に Parse した準備済み文が「現在の版」と一致してしまう）。進める回数は Tx の文数の上限で抑えられ
    /// `u64` を使い切れないが、念のため飽和で止める（飽和しても版を戻す経路は無い）。
    view_epoch: u64,
    /// この Tx で SCHEMA 配下の関係（内部キー `#<id>.<name>`）を作ったか（Issue #3607）。立てた後の閉鎖は、
    /// SEQUENCE の関数を呼ぶ拡張 Execute・照合の根拠が無い経路（stale の portal・生の `ParsedSql`）に限る（意図的な拒否）。それ以外の拡張クエリは簡易クエリと同じ範囲で受理する。
    /// `schema_added`・`schema_reshaped` と同じく `ROLLBACK TO` でも戻さない（安全側。後続文の拒否が増えるだけ）。
    schema_relations_created: bool,
    /// この Tx で SCHEMA 配下の ENUM 型（内部キー `#<id>.<name>`）を作ったか（Issue #3609）。
    /// 立てた後は、照合の根拠が無い経路（生の `ParsedSql`・版が食い違う portal）の ENUM 型つき `ALTER TABLE` を
    /// 固定文言の `0A000` で閉じる（確定済みカタログで書き換えた型名が同名の別の型を指しうるため。fail-closed）。
    /// 簡易クエリと刻印つきの準備済み文は型名を共有 write txn で解決するため対象外。`ROLLBACK TO` でも戻さない。
    schema_types_created: bool,
    /// この Tx で SCHEMA 配下の関係の名前を消した・変えたか（DROP・`RENAME TO`・`SET SCHEMA`。`DROP INDEX` は除く）。
    /// DDL の前に Bind した portal は古い解決（`public` の同名など）を指しうるため、この印がある Tx では Tx 制御と
    /// `SET`/`SHOW` 以外を固定文言の `0A000` にする。`ROLLBACK TO` で戻す（`WriteMarks` に入れる）。
    schema_relation_names_changed: bool,
    /// `schema_added` の後に、この Tx で作った SCHEMA の配下（内部キー `#<id>.<name>`）へ表・ENUM 型を作ったか
    /// （Issue #3749・#4032。SQL-80・TABLE-27 のポインタ）。簡易クエリの解決は `schema_added` のみの Tx なら共有
    /// write txn から引くため、この印には依らない。拡張クエリの Parse・Bind・Describe も同じ読み取り源（Issue #4033）。
    /// 印が閉じるのは SEQUENCE の関数を呼ぶ拡張 Execute（意図的な拒否）。単調に立ち、`ROLLBACK TO`
    /// でも戻さない（安全側。閉じる範囲が増えるだけ。`WriteMarks`・`DdlMarkSnapshot` にも入れない）。
    schema_added_then_populated: bool,
}

/// Tx の表・索引の見え方の版（Issue #3551）。DDL を積んだ Tx（write txn 上のカタログが確定済みカタログと
/// 食い違いうる間）だけ値を持ち、拡張クエリの準備済み文が Parse・再 Parse の時点の版を刻む。Execute・Bind が
/// 現在の版と照合し、食い違う文は再 Parse して公告済みの内容と照合する（照合できなければ fail-closed）。
/// セッション内の Tx の世代（`generation`）と、`SessionTransaction` のプロセス内一意な識別子（`instance_id`）を
/// 含めるため、別の Tx・別のセッションの版と一致しない（`generation` は `new` ごとに 0 へ戻るため、
/// 識別子が無いと別インスタンスの最初の Tx で同数の DDL を積んだ版と一致してしまう）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TxnCatalogView {
    instance_id: u64,
    generation: u64,
    epoch: u64,
}

/// Tx の COMMIT が成功した後にだけ、実体化待ちの印を持つ matview をジョブへ積む先（Issue #3945。設計記録
/// `docs/design/matview-materialization-boundary.md` の 3.7）。`core::EngineCore` が実装し、sql 層は core を
/// 直接参照しない。呼び出しは O(1)・失敗しない契約（`enqueue_materialization` と同じ）。
pub(crate) trait PostCommitMaterialization: Sync {
    /// commit 成功後に呼ばれ、`name` の `lineage` の待ち印を実体化ジョブへ積む。
    fn enqueue_after_commit(
        &self,
        name: &str,
        lineage: crate::catalog::materialized::lineage::MatviewLineage,
    );
}

/// COMMIT の成功後に積む matview の保留 1 件（[`ActiveTxn::matview_enqueues`]）。ROLLBACK・`fail`・期限切れ・drop・
/// commit 失敗では `ActiveTxn` と一緒に捨てるだけで積まれない（印は write txn と一緒に消える）。
struct PendingMatviewEnqueue<'e> {
    sink: &'e dyn PostCommitMaterialization,
    name: String,
    lineage: crate::catalog::materialized::lineage::MatviewLineage,
}

/// トランザクション中の状態。`BEGIN` 時点の読み取りスナップショット（`read_snapshot`）と、
/// 取得済み／未取得を表せる共有書き込みトランザクション（`writer`）、およびその付随状態を持つ
/// （SQL-31・PERSIST-4・TASK-333、Issue #2399。設計記録は `docs/design/explicit-transaction.md`）。
/// `writer` の中身（[`crate::storage::GatedWriteTxn`]）は書き込みゲートの permit を内包し、
/// drop 時は abort してから permit を解放する。フィールドの宣言順が drop 順で、`writer` を
/// `read_snapshot` より先に置いて permit の解放を遅らせない。
struct ActiveTxn<'e> {
    origin: TxnOrigin,
    /// `origin == Implicit` のときの範囲（明示 Tx では `Message` 固定で意味を持たない）。
    scope: ImplicitScope,
    /// アクセスモード（SQL-38・Issue #1932）。`ReadOnly` は writer を取らず、書き込み系の文を
    /// `25006` で拒否する判定（Issue #1934。`core.rs` の許可リスト）に使う。
    access_mode: TxnAccessMode,
    /// `BEGIN ISOLATION LEVEL` で明示された要求レベル（記録のみ。暗黙・未指定は `None`。Issue #1938）。
    isolation_level: Option<RequestedIsolationLevel>,
    /// 共有書き込みトランザクション。`None` は writer 未取得。明示 Tx は `BEGIN` では取らず
    /// 最初の書き込み文が [`SessionTransaction::ensure_writer`] で取得する（Issue #2400）。
    /// 暗黙 Tx は、開始で取る形と最初の書き込みで取る形がある（[`WriterTiming`]。Issue #4675）。
    /// `has_writes`／dirty なら必ず `Some`。
    writer: Option<crate::storage::GatedWriteTxn>,
    /// `writer` を持っている印。`writer` を入れる場所で必ず一緒に入れる。
    hold: Option<crate::sql::writer_hold::WriterHoldMark>,
    /// 占有を持たない間、文ごとに `read_snapshot` を開き直す暗黙 Tx の印（Issue #4675）。
    per_statement_snapshot: bool,
    /// `BEGIN` 時点の確定済み読み取りスナップショット。明示 Tx では `BEGIN` で先に開き、
    /// 暗黙 Tx では writer 取得の後に開く。writer 取得前の読み取り経路が
    /// [`SessionTransaction::read_source`] 経由で使う（Issue #2403）。`ActiveTxn` を捨てる全経路で自動的に解放される。
    read_snapshot: redb::ReadTransaction,
    /// 明示 Tx が `BEGIN` で `Storage` の commit 記録の登録簿へ登録した `G_s` のハンドル（SQL-38・
    /// Issue #2404）。writer 未取得の間だけ保持し、writer 取得（[`SessionTransaction::ensure_writer`]）・
    /// `COMMIT`・`ROLLBACK`・`fail`・期限切れ・drop のどの経路でも外れる。暗黙 Tx・一時表用ストレージは `None`。
    registration: Option<crate::storage::commit_log::SnapshotRegistration>,
    /// `read_snapshot` の世代 `G_s`（登録時に読んだ値。登録を外した後も #2405 の判定が使う。暗黙 Tx は 0）。
    snapshot_generation: u64,
    /// writer 取得前に読んだ基底表の集合（SQL-38・Issue #2404。`sql::read_set`）。writer 取得後は増えない。
    read_set: crate::sql::read_set::ReadSet,
    /// 一時表（TABLE-44・Issue #1684）の書き込みトランザクション。最初の一時表の文で遅延して開く。
    /// `ActiveTxn` を取り出して drop する全経路（`rollback`／`fail`／`release_if_expired`／
    /// 暗黙の abort／`SessionTransaction` の drop）で自動的に abort する。commit は
    /// [`commit_active`] が永続側の commit 成功後にだけ行う。
    temp: Option<TempTxn>,
    /// COMMIT の成功後にだけ実体化ジョブへ積む matview（Issue #3945）。`ROLLBACK TO` が savepoint の水位
    /// （[`crate::sql::savepoint::WriteMarks::ddl_matview_enqueue_len`]）まで切り詰める。件数は Tx の文数で有界。
    matview_enqueues: Vec<PendingMatviewEnqueue<'e>>,
    started_at: Instant,
    /// トランザクション開始時刻（UTC マイクロ秒の壁時計。SQL-37・Issue #1586）。`now()` 系の
    /// 値で、トランザクション内の全文で固定する（`started_at` は壁時計でないため別に持つ）。
    txn_start_micros: i64,
    statements: u32,
    /// `check_and_register_statement` を通った文が 1 つでもあるか（Issue #1939）。`SET TRANSACTION` は
    /// 最初の問い合わせの前でだけ受理するため、その判定に使う（`SET TRANSACTION` 自身は立てない）。
    queried: bool,
    /// この Tx 内で登録済みの `operation_id`。登録順ログと照合用集合を持ち、`ROLLBACK TO` が
    /// savepoint の水位より後の分を取り消す（Issue #1944）。
    seen_operation_ids: SeenOperationIds,
    written_tables: HashSet<String>,
    /// このトランザクション内で書き込んだ `(tenant_id, table)` の組の集合
    /// （TABLE-17・TASK-205、Issue #1077）。COMMIT 時の遅延 `FOREIGN KEY` 検査
    /// （[`crate::constraint::enforce_deferred_foreign_keys_in_txn`]）が対象範囲を
    /// 導出する唯一の情報源——`written_tables`（テーブル名のみ）と違い、書き込みは
    /// 常にサーバー側導出テナントに紐づくため、ここでもテナントを明示的に持つ。
    /// [`Self::written_tables`] と異なる集合を分けて持つ理由: 前者は「読み取りを
    /// 拒否するテーブル名」の判定にしか使わず、テナントを持たないため COMMIT 時
    /// 検査の走査範囲（テナント別の物理キー範囲）を復元できない。記録漏れは
    /// 検査漏れ＝fail-open のバグになるため、書き込みのたびに
    /// [`Self::mark_written`] を必ず呼ぶ契約とする（呼び出し元は `core.rs` の
    /// INSERT／TRUNCATE の 2 箇所のみ）。
    written_by_tenant: std::collections::BTreeSet<(String, String)>,
    /// 一意キー索引の作り直しが終わらずに失敗した文の `(tenant_id, table)`（Issue #4661）。writer を放すときに
    /// 作り直しを進める（[`SessionTransaction::release_and_advance_rebuild`]・[`SessionTransaction::commit`]）。
    /// `ROLLBACK TO` では消さない（取り消した作り直しは残っている）。
    unfinished_rebuilds: std::collections::BTreeSet<(String, String)>,
    has_writes: bool,
    /// `SET CONSTRAINTS` の指定（Issue #4242。この Tx の権威。writer があれば frame へ写しを置く）。
    /// Tx と一緒に捨てられるため、COMMIT・ROLLBACK 後は宣言どおりに戻る。
    constraint_modes: crate::constraint::ConstraintModes,
    /// 暗黙トランザクション内で UDF カタログ（`CREATE [OR REPLACE] FUNCTION`。Issue #2882）へ書いた
    /// テナント scope の集合。カタログの世代は commit 成功後にだけ進める必要があるため、書いた時点
    /// ではなく [`commit_active`] が永続側の commit 成功の直後にこの集合へ対して bump する
    /// （失敗・abort では bump せず、他セッションから途中の状態を見せない）。
    function_scopes: std::collections::BTreeSet<String>,
    /// 表・索引の DDL をこの Tx の共有 write txn へ積んだ状態（SQL-80・Issue #3313。設計記録は
    /// `docs/design/explicit-transaction.md`「明示トランザクション内の DDL の方式」）。
    ddl: TxnDdlState,
    session_at_begin: SessionState,
    /// `DECLARE`/`FETCH`/`CLOSE`（WIRE-15・TASK-218）が開いたカーソルの集合。
    /// `ActiveTxn` に埋め込まれているため、トランザクションの終了（`commit`／
    /// `rollback`／`fail`。いずれも `ActiveTxn` を `mem::replace` で取り出して
    /// drop する）とともに保持していたカーソルもすべて自動的に消える
    /// （カーソルの寿命がトランザクションの寿命に一致する設計。
    /// `sql::cursor` モジュールドキュメント参照）。
    cursors: crate::sql::cursor::CursorRegistry,
    /// 名前付き savepoint スタック（SQL-69・Issue #1942）。`ActiveTxn` と寿命を共にする。
    savepoints: crate::sql::savepoint::SavepointStack,
    /// 永続側の巻き戻し先となる redb の ephemeral savepoint（Issue #1943）。writer が最初に
    /// テーブルを開く前の状態を指す。`Restorable` な savepoint が 1 つ以上ある間だけ保持し、
    /// 無くなれば drop する（生存中は redb のページ解放が遅れるため寿命を最小にする）。
    /// 同一 savepoint へ何度でも復元できる。`ActiveTxn` を捨てる全経路で自動的に drop される。
    savepoint_base: Option<redb::Savepoint>,
    /// writer を取る前に、登録された一意キー索引の作り直しを 1 回進めた印（Issue #4661）。
    carried_rebuild: Option<crate::constraint::rebuild::CarriedRebuild>,
    /// dirty テーブル判定（[`SessionTransaction::dirty_tables`]）が確定済み世代を
    /// 読むための参照。`Active` の間だけ保持する（`begin` が渡す）。
    storage: &'e crate::storage::Storage,
}

/// 開いている一時側の書き込みトランザクションと、その実体ストア（TABLE-44・Issue #1684）。
/// フィールドの宣言順が drop 順で、トランザクションをストアより先に破棄する。
pub(crate) struct TempTxn {
    txn: crate::storage::GatedWriteTxn,
    /// 一時側の巻き戻し先となる redb の ephemeral savepoint（Issue #2879）。一時の書き込み
    /// トランザクションを開いた直後（テーブルを開く前）に明示 Tx でだけ取る。`txn` の後に宣言して
    /// いるため、abort 時は `txn` が先に drop される。commit では確定処理の前に破棄する。
    base: Option<redb::Savepoint>,
    store: std::sync::Arc<crate::sql::temp_rows::TempRowStore>,
}

impl TempTxn {
    /// 一時側を確定する。永続側の commit 成功後にだけ呼ぶ。
    fn commit(self) -> Result<(), SqlSurfaceError> {
        let Self { txn, base, store } = self;
        // COMMIT が始まった後は巻き戻さない。redb のページ解放を妨げないよう先に破棄する。
        drop(base);
        store.commit(txn)
    }
}

/// guarded な DDL の種別（どの判定のカタログを書き換えたか）。後続文を種別ごとに受理するための区分で、
/// 受理・拒否は現状すべて和で決まる（SQL-80）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GuardedKind {
    /// オブジェクトの権限（`GRANT`／`REVOKE` の対象オブジェクト、`ALTER DEFAULT PRIVILEGES`）。
    Privilege,
    /// ロール（作成・変更・削除、ロールのメンバーシップの `GRANT`／`REVOKE`）。
    Role,
    /// 所有者の変更（`ALTER ... OWNER TO`）。
    Owner,
    /// ポリシーと行セキュリティの設定。
    Policy,
    /// トリガの作成・削除。
    Trigger,
    /// 関数の削除。
    Function,
    /// SCHEMA の USAGE だけの `GRANT`／`REVOKE`（`Privilege` へ含めない。Issue #4039）。
    SchemaUsage,
}

impl GuardedKind {
    const fn bit(self) -> u8 {
        1 << (self as u8)
    }
}

/// ACL・ロールの閉包・所有者を読む後続文を write txn で判定してよい種別（[`SessionTransaction::ddl_acl_catalog_only`]）。
pub(crate) const ACL_CATALOG_KINDS: GuardedMarks = GuardedMarks::of(GuardedKind::Privilege)
    .with(GuardedKind::Role)
    .with(GuardedKind::Owner);

/// [`GuardedKind`] の集合。巻き戻しは集合ごと写すので、種別を足しても写し漏れで印が消えない。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct GuardedMarks(u8);

impl GuardedMarks {
    /// 空集合（`Default` と同値。const の文脈で使う）。
    #[cfg(test)]
    pub(crate) const EMPTY: GuardedMarks = GuardedMarks(0);

    pub(crate) fn insert(&mut self, kind: GuardedKind) {
        self.0 |= kind.bit();
    }

    /// ちょうど `{kind}` の集合（const の文脈で使う）。
    pub(crate) const fn of(kind: GuardedKind) -> GuardedMarks {
        GuardedMarks(kind.bit())
    }

    /// `self` に `kind` を足した集合（const の文脈で使う）。
    pub(crate) const fn with(self, kind: GuardedKind) -> GuardedMarks {
        GuardedMarks(self.0 | kind.bit())
    }

    /// 2 つの集合の和（const の文脈で定義を 1 か所から導くために使う）。
    pub(crate) const fn union(self, other: GuardedMarks) -> GuardedMarks {
        GuardedMarks(self.0 | other.0)
    }

    pub(crate) fn contains(self, kind: GuardedKind) -> bool {
        self.0 & kind.bit() != 0
    }

    pub(crate) fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// 2 つの集合が共通の種別を持つか。
    pub(crate) const fn intersects(self, other: GuardedMarks) -> bool {
        self.0 & other.0 != 0
    }

    /// `self` の種別がすべて `other` に含まれるか（空集合はどの集合の部分集合でもある）。
    pub(crate) const fn is_subset_of(self, other: GuardedMarks) -> bool {
        self.0 & !other.0 == 0
    }

    /// 非空で、全種別が `wired` に含まれるか。未結線の種別が 1 つでも入れば偽（fail-closed）。
    pub(crate) const fn within(self, wired: GuardedMarks) -> bool {
        self.0 != 0 && self.is_subset_of(wired)
    }
}

/// guarded の印を後続文の判定へ結線する単位。単位ごとの能力をここ 1 か所の表で持つ。
/// どの単位の [`Self::kinds`] にも入れない種別は、[`SessionTransaction::guarded_wiring`] が `None` を返し閉じる。
/// 単位・kinds の追加は、和を見る読み手の監査表（`docs/design/explicit-transaction.md`）の見直しを伴う。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GuardedUnit {
    /// SCHEMA の USAGE だけの `GRANT`／`REVOKE`。
    SchemaUsage,
    /// 権限・ロール・所有者（ACL・ロールの閉包・所有者を変える種別）。
    AclCatalog,
    /// ポリシーと行セキュリティの設定。
    Policy,
    /// トリガの作成・削除。
    Trigger,
    /// 関数の削除（`DROP FUNCTION`）。レジストリと関数 EXECUTE の拒否集合は write txn から引く。
    Function,
}

/// 結線済みの単位の一覧。各単位の [`GuardedUnit::kinds`] は互いに素でなければならない。
pub(crate) const GUARDED_UNITS: [GuardedUnit; 5] = [
    GuardedUnit::SchemaUsage,
    GuardedUnit::AclCatalog,
    GuardedUnit::Policy,
    GuardedUnit::Trigger,
    GuardedUnit::Function,
];

impl GuardedUnit {
    /// この単位が受け持つ種別の集合。
    pub(crate) const fn kinds(self) -> GuardedMarks {
        match self {
            Self::SchemaUsage => GuardedMarks::of(GuardedKind::SchemaUsage),
            Self::AclCatalog => ACL_CATALOG_KINDS,
            Self::Policy => GuardedMarks::of(GuardedKind::Policy),
            Self::Trigger => GuardedMarks::of(GuardedKind::Trigger),
            Self::Function => GuardedMarks::of(GuardedKind::Function),
        }
    }

    /// 解決器・ACL・COPY の宛先の読み取り元を共有 write txn へそろえる単位か。
    pub(crate) const fn acl_reads_writer(self) -> bool {
        matches!(self, Self::SchemaUsage | Self::AclCatalog)
    }

    /// 宛先を判別できない `COPY` を閉じる単位か。
    pub(crate) const fn copy_needs_classified_target(self) -> bool {
        matches!(self, Self::AclCatalog | Self::Trigger | Self::Function)
    }
}

/// 印の和が収まる結線単位の集合と、その状態の能力（[`SessionTransaction::guarded_wiring`] が返す）。
/// 能力は単位ごとの表（[`GuardedUnit`]）から合成する。許可リストと読み取り元の述語はこの 1 つを共有する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GuardedWiring {
    units: u8,
    clean: bool,
    open: bool,
}

impl GuardedWiring {
    fn has(self, unit: GuardedUnit) -> bool {
        GUARDED_UNITS
            .iter()
            .position(|u| *u == unit)
            .is_some_and(|i| self.units & (1 << i) != 0)
    }

    /// 和に含まれる単位が 1 つだけで、それが `unit` か。
    pub(crate) fn is_only(self, unit: GuardedUnit) -> bool {
        self.has(unit) && self.units.count_ones() == 1
    }

    /// 他の DDL（関係・SCHEMA・改名・DROP 等）を積んでいないか。
    pub(crate) const fn is_clean(self) -> bool {
        self.clean
    }

    /// 読み取り元を共有 write txn へそろえてよい混在か（除外する状態を積んでいない）。
    /// `Policy` だけの和は従来どおり結線するが、`open` ではない状態がありうる。
    pub(crate) const fn is_open(self) -> bool {
        self.open
    }

    /// 解決器・ACL・COPY の宛先の読み取り元を共有 write txn へそろえる単位を含むか。
    pub(crate) fn acl_reads_writer(self) -> bool {
        GUARDED_UNITS
            .iter()
            .any(|u| self.has(*u) && u.acl_reads_writer())
    }

    /// 宛先を判別できない `COPY` を閉じる単位を含むか（制限の強い側に合成する）。
    pub(crate) fn copy_needs_classified_target(self) -> bool {
        GUARDED_UNITS
            .iter()
            .any(|u| self.has(*u) && u.copy_needs_classified_target())
    }
}

/// [`SessionTransaction::mark_ddl_started`] 直前の状態（no-op の DDL で巻き戻す用）。
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct DdlMarkSnapshot {
    has_writes: bool,
    started: bool,
    guarded: GuardedMarks,
    relations_changed: bool,
}

enum TxnState<'e> {
    Idle,
    Active(Box<ActiveTxn<'e>>),
    /// 文エラー後も `ROLLBACK TO` で復帰できるよう `ActiveTxn`（writer・基底 savepoint・
    /// savepoint スタックを含む）を保持した失敗状態（Issue #1947・SQL-31・SQL-69 のポインタ）。
    /// 外部からは [`TransactionStatus::Failed`] に見え、`Active` 専用のアクセサ（`write_txn`・
    /// `read_source` 等）は `Active` だけを照合するため、この状態の `ActiveTxn` は文の実行に
    /// 使われない（fail-closed）。保持条件は [`SessionTransaction::fail`] を参照。
    FailedRecoverable(Box<ActiveTxn<'e>>),
    /// `expired` は、持続時間の上限超過（[`SessionTransaction::release_if_expired`]）
    /// で `Failed` へ遷移し、まだ `54000` をクライアントへ報告していないことを表す。
    Failed {
        /// 巻き戻し用の `BEGIN` 時点のセッション。`SessionState` が育ったため `Active` と同程度の大きさに
        /// 揃えるよう `Box` で持つ（enum の variant 間のサイズ差を抑える）。
        session_at_begin: Box<SessionState>,
        expired: bool,
    },
}

/// Sync 区間 Tx の writer 待機方針（行ロック句に由来。`core/row_lock_exec.rs` と同じ分岐）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SectionWriterWait {
    Block,
    NoWait,
    SkipLocked,
}

/// 持続時間・文数の上限超過時のエラー文言（`54000`）。
const LIMIT_EXCEEDED_MESSAGE: &str = "transaction exceeded duration or statement limit";

/// 上限超過（`54000`）のエラー。明示 Tx と暗黙の Sync 区間 Tx で文言を共有する。
pub fn transaction_limit_exceeded_error() -> SqlSurfaceError {
    SqlSurfaceError::payload_too_large(LIMIT_EXCEEDED_MESSAGE)
}

/// 文の途中で Tx の時間の上限を過ぎたエラー。文言・SQLSTATE は [`transaction_limit_exceeded_error`] と同じ。
fn duration_timeout_error() -> SqlSurfaceError {
    SqlSurfaceError::QueryCanceled {
        reason: crate::interrupt::InterruptReason::TransactionTimeout,
    }
}

/// 文の境目で Tx の時間の上限超過と判定したら、writer を破棄する前に呼ぶ。確認点を通らない超過を、
/// この Tx が作った索引の覚え（`index_build`）へ伝える。
fn note_expired(writer: Option<&crate::storage::GatedWriteTxn>) {
    if let Some(write_txn) = writer {
        crate::index_build::note_txn_expired(write_txn);
    }
}

/// 文・`COMMIT` の途中で Tx の時間の上限を過ぎて止まったか。
pub(crate) fn is_duration_timeout(e: &SqlSurfaceError) -> bool {
    matches!(
        e,
        SqlSurfaceError::QueryCanceled {
            reason: crate::interrupt::InterruptReason::TransactionTimeout
        }
    )
}

/// 暗黙 Tx の占有を取る時点。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriterTiming {
    /// 開始で取る。1 つの書き込みの文を自動コミットで実行する内部の経路が使い、開始の直後から共有 write txn を読む。
    AtBegin,
    /// 最初の書き込みで取る。複数の文を順に実行する Tx が使う。
    AtFirstWrite,
}

/// 暗黙 Tx が占有を最初の書き込みの文まで遅らせるか。
fn defers_writer(timing: WriterTiming, session: &SessionState) -> bool {
    timing == WriterTiming::AtFirstWrite
        && !matches!(
            session.default_isolation_level(),
            Some(RequestedIsolationLevel::RepeatableRead | RequestedIsolationLevel::Serializable)
        )
}

/// Tx の時間の上限の時刻。時刻で表せないほど長い上限（`Duration::MAX` など）は、過ぎることが無いので `None`。
fn duration_end(started_at: Instant, max_duration: Duration) -> Option<Instant> {
    started_at.checked_add(max_duration)
}

/// 書き込みの占有を取る前の待ちを Tx の残り時間で切る（占有を取っても、書く前に `54000` になるため）。
/// - 切れた待ちは、待機上限で切れたときと同じ `55P03`・同じ文言（ERR-7 の再試行できるコード。残り時間は見せない）
/// - 文の期限（`statement_timeout`）のほうが早ければ、待機上限のときと同じく `57014` のまま
/// - 待たない取得（`NOWAIT`・`SKIP LOCKED`）の結果は変えない
fn wait_within_duration<T>(
    until: Option<Instant>,
    acquire: WriterAcquire,
    f: impl FnOnce() -> Result<T, SqlSurfaceError>,
) -> Result<T, SqlSurfaceError> {
    let Some(until) = until.filter(|_| !acquire.is_nowait()) else {
        return f();
    };
    let limit =
        crate::interrupt::DeadlineScope::install(crate::interrupt::StatementDeadline::at(until));
    let result = f();
    drop(limit);
    result.map_err(|e| match e {
        SqlSurfaceError::QueryCanceled {
            reason: crate::interrupt::InterruptReason::StatementTimeout,
        } if crate::interrupt::clock_now() >= until
            && !crate::interrupt::current_deadline().is_expired_at(until) =>
        {
            SqlSurfaceError::LockNotAvailable
        }
        other => other,
    })
}

/// 明示トランザクションの最大持続時間（ミリ秒）の下限（Issue #1553・SQL-46 のポインタ）。
pub const MIN_TRANSACTION_DURATION_MS: u64 = 100;
/// 最大持続時間（ミリ秒）の既定値（`TransactionLimits::default()` と同値）。
pub const DEFAULT_TRANSACTION_DURATION_MS: u64 = 20_000;
/// 最大持続時間（ミリ秒）のハード上限。単一ライタを握る時間の上限として、書き込みロック
/// 待ち上限の既定（30 秒）の 2 倍を暫定採用する（オーナー確認待ち。
/// `docs/design/transaction-limits-cli.md`）。
pub const MAX_TRANSACTION_DURATION_MS: u64 = 60_000;

/// 最大文数の下限。
pub const MIN_TRANSACTION_STATEMENTS: u32 = 1;
/// 最大文数の既定値（`TransactionLimits::default()` と同値）。
pub const DEFAULT_TRANSACTION_STATEMENTS: u32 = 1_000;
/// 最大文数のハード上限（既定の 10 倍。暫定・オーナー確認待ち）。
pub const MAX_TRANSACTION_STATEMENTS: u32 = 10_000;

/// トランザクション上限設定値が範囲外であることを表すエラー（Issue #1553）。
/// 文言は項目名・入力値・範囲だけを含む（テナントやデータの情報は含めない）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransactionLimitOutOfRange {
    pub item: &'static str,
    pub value: u64,
    pub min: u64,
    pub max: u64,
}

impl std::fmt::Display for TransactionLimitOutOfRange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} value {} is out of range {}..={}",
            self.item, self.value, self.min, self.max
        )
    }
}

impl std::error::Error for TransactionLimitOutOfRange {}

/// 最大持続時間（ミリ秒）を検証して [`Duration`] にする。範囲検証の単一情報源
/// （wire-server の `transaction_limits_opt` が CLI 文字列を厳密パースして呼ぶ）。
pub fn validate_max_transaction_duration_ms(
    value: u64,
) -> Result<Duration, TransactionLimitOutOfRange> {
    if (MIN_TRANSACTION_DURATION_MS..=MAX_TRANSACTION_DURATION_MS).contains(&value) {
        Ok(Duration::from_millis(value))
    } else {
        Err(TransactionLimitOutOfRange {
            item: "max transaction duration (ms)",
            value,
            min: MIN_TRANSACTION_DURATION_MS,
            max: MAX_TRANSACTION_DURATION_MS,
        })
    }
}

/// 最大文数を検証して `u32` にする（範囲検証の単一情報源。`u32` に収まらない値も範囲外）。
pub fn validate_max_transaction_statements(value: u64) -> Result<u32, TransactionLimitOutOfRange> {
    let out_of_range = || TransactionLimitOutOfRange {
        item: "max transaction statements",
        value,
        min: u64::from(MIN_TRANSACTION_STATEMENTS),
        max: u64::from(MAX_TRANSACTION_STATEMENTS),
    };
    let v = u32::try_from(value).map_err(|_| out_of_range())?;
    if (MIN_TRANSACTION_STATEMENTS..=MAX_TRANSACTION_STATEMENTS).contains(&v) {
        Ok(v)
    } else {
        Err(out_of_range())
    }
}

/// トランザクションの持続時間・文数の上限（実装既定値。spec 由来の数値ではない。
/// `docs/design/explicit-transaction.md` 参照）。明示・暗黙（WIRE-16）の両方に効く。
/// 起動時 CLI（Issue #1553）からの設定は `validate_*` を通した値だけを
/// `EngineCore::with_transaction_limits` で注入する。
#[derive(Debug, Clone, Copy)]
pub struct TransactionLimits {
    pub max_duration: Duration,
    pub max_statements: u32,
}

impl Default for TransactionLimits {
    fn default() -> Self {
        Self {
            max_duration: Duration::from_millis(DEFAULT_TRANSACTION_DURATION_MS),
            max_statements: DEFAULT_TRANSACTION_STATEMENTS,
        }
    }
}

/// [`SessionTransaction::held_cursor_lookup`] の結果。
pub(crate) enum HeldLookup<'a> {
    /// held 登録簿に無い（Tx 登録簿の個体、または不在）。
    NotHeld,
    /// held 登録簿の個体と、その再検査の記録。
    Held(&'a crate::sql::cursor_recheck::HeldCursorPremise),
    /// held 登録簿の個体だが記録が無い（fail-closed で閉じる）。
    HeldWithoutPremise,
}

/// 接続（セッション）ごとに 1 つ保持する明示トランザクションの状態機械。
pub struct SessionTransaction<'e> {
    state: TxnState<'e>,
    limits: TransactionLimits,
    /// `BEGIN`（`Idle` → `Active`）が成功するたびに 1 つ進む世代カウンタ
    /// （`TxnState` を跨いでセッション全体で単調増加。`COMMIT`／`ROLLBACK`で
    /// `ActiveTxn` が捨てられても値自体は保持し続ける）。wire-server 拡張
    /// クエリの portal が、カーソル `FETCH` の中断保持分を後から再送出して
    /// よいか（同一トランザクション内のままか）を突き合わせるために使う
    /// （[`Self::active_generation`] 参照）。
    generation: u64,
    /// `SessionTransaction::new` ごとに採番するプロセス内一意の識別子（[`TxnCatalogView`] に含める）。
    instance_id: u64,
    /// クライアントへ最後に通知した TimeZone の表示値（wire-server の ParameterStatus 重複抑止の
    /// 記録。TABLE-33・Issue #1575）。`SessionState` ではなくここに置くのは、`ROLLBACK`／abort が
    /// `SessionState` ごと巻き戻す一方、「通知済みの値」は巻き戻してはならない（巻き戻すと
    /// 取り消しで戻った値が通知されなくなる）ため。トランザクション状態機械とは無関係な、
    /// 接続単位の記録を `txn`（全応答経路が既に受け取る接続単位の値）に相乗りさせている。
    reported_time_zone: Option<String>,
    /// COMMIT を越えて持ち越した `WITH HOLD` カーソルの登録簿（接続単位。ADR `sql-cursor-with-hold.md` D1）。
    /// Tx 登録簿（`ActiveTxn::cursors`）と合わせて 2 層になる。`ROLLBACK`・失敗・期限切れでは残る。
    held_cursors: crate::sql::cursor::CursorRegistry,
    /// 次に払い出すカーソル識別子（接続単位・単調増加。2 層の登録簿で共有し、再利用しない）。
    next_cursor_id: u64,
    /// 直近の `FETCH`／`MOVE` が成功して動かした個体の識別子（[`Self::take_cursor_motion`] で取り出す）。
    /// 応答を届けられなかった個体を wire 層が id で閉じるための記録。
    last_cursor_motion: Option<u64>,
    /// `DISCARD ALL` が成功した印（[`Self::take_discard_all`] で取り出す）。接続の外側の状態
    /// （wire 層の準備済み文・portal）を初期化させる合図。
    discard_all_requested: bool,
    /// `DEALLOCATE ALL` が成功した印（[`Self::take_deallocate_all`] で取り出す）。Tx の状態の外に置くため
    /// `ROLLBACK`・失敗では消えない（PG17 と同じ）。
    deallocate_all_requested: bool,
    /// 実行中の文の OID 先取りの分類（`None` は文脈なしで、writer 取得時に常に先取りする）。
    oid_prefetch_class: Option<crate::catalog::oid_ddl::OidPrefetchClass>,
    /// 暗黙 Tx が [`Self::release_if_expired`] で破棄されたことの印（[`Self::take_implicit_expired`]）。
    implicit_expired: bool,
    /// [`Self::advanced_rebuild`]。次の Tx の開始で偽に戻す。
    advanced_rebuild: bool,
    /// 実行中の簡易クエリ 1 通・Sync 区間の記録（無ければ `None`）。`SessionState` ではなくここに置くのは、
    /// 巻き戻しが使うセッションの写しに、終わった通の記録を残さないため。
    autocommit_block: Option<AutocommitBlock>,
    /// [`Self::writer_hold`]。
    writer_hold: crate::sql::writer_hold::WriterHold,
}

/// 明示の `BEGIN` を伴わない文が属する 1 通・1 区間の記録（Issue #4627）。
/// [`SessionTransaction::enter_autocommit_block`] が作り、`leave_autocommit_block` が捨てる。
#[derive(Debug, Clone, Copy)]
struct AutocommitBlock {
    access_mode: TxnAccessMode,
    /// 問い合わせを実行したか（[`SessionTransaction::begin_with_modes`] が読む）。
    queried: bool,
}

/// 既定のアクセスモード。未指定は読み書き。
pub(crate) fn session_access_mode(session: &SessionState) -> TxnAccessMode {
    session
        .default_access_mode()
        .unwrap_or(TxnAccessMode::ReadWrite)
}

impl<'e> SessionTransaction<'e> {
    pub fn new(limits: TransactionLimits) -> Self {
        // プロセス内の単調増加カウンタ。`fetch_add` は 2^64 で折り返す（飽和しない）が、毎秒 10 億回生成しても到達に
        // 約 584 年かかり、現実のプロセス寿命では折り返さない。折り返せば別の Tx と識別子が衝突しうる点は認識したうえで許容する。
        static NEXT_INSTANCE_ID: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(1);
        Self {
            state: TxnState::Idle,
            limits,
            generation: 0,
            instance_id: NEXT_INSTANCE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            reported_time_zone: None,
            held_cursors: crate::sql::cursor::CursorRegistry::new(),
            next_cursor_id: 0,
            last_cursor_motion: None,
            discard_all_requested: false,
            deallocate_all_requested: false,
            oid_prefetch_class: None,
            implicit_expired: false,
            advanced_rebuild: false,
            autocommit_block: None,
            writer_hold: crate::sql::writer_hold::WriterHold::default(),
        }
    }

    /// 書き込みの占有を持つ間の、時間の上限の時刻を読む窓。このトランザクションの状態が変わるたびに追従する。
    pub fn writer_hold(&self) -> crate::sql::writer_hold::WriterHold {
        self.writer_hold.clone()
    }

    /// 簡易クエリ 1 通・Sync 区間の始まりに呼び、`session` の既定のアクセスモードを記録する。
    /// 記録は [`Self::autocommit_access_mode`] が読み、[`Self::leave_autocommit_block`] まで有効。
    pub fn enter_autocommit_block(&mut self, session: &SessionState) {
        self.enter_autocommit_block_with(session_access_mode(session));
    }

    /// [`Self::enter_autocommit_block`] のモード指定版（文単位の暗黙 Tx が、属する通のモードを継ぐ）。
    pub(crate) fn enter_autocommit_block_with(&mut self, access_mode: TxnAccessMode) {
        self.autocommit_block = Some(AutocommitBlock {
            access_mode,
            queried: false,
        });
    }

    /// 簡易クエリ 1 通・Sync 区間の終わりに呼び、記録を捨てる。
    pub fn leave_autocommit_block(&mut self) {
        self.autocommit_block = None;
    }

    /// 明示 Tx の外の文のアクセスモード。通・区間の記録があればその値、無ければ `session` の既定。
    pub(crate) fn autocommit_access_mode(&self, session: &SessionState) -> TxnAccessMode {
        self.autocommit_block
            .map_or_else(|| session_access_mode(session), |b| b.access_mode)
    }

    /// 次の文のアクセスモード。`Active` なら Tx のモード、それ以外は [`Self::autocommit_access_mode`]。
    pub(crate) fn statement_access_mode(&self, session: &SessionState) -> TxnAccessMode {
        self.access_mode()
            .unwrap_or_else(|| self.autocommit_access_mode(session))
    }

    /// 自動コミットの文が問い合わせを実行したことを、通・区間に記録する。
    pub(crate) fn mark_autocommit_queried(&mut self) {
        if let Some(block) = &mut self.autocommit_block {
            block.queried = true;
        }
    }

    /// 通・区間の記録を `session` の既定で作り直す（[`Self::commit`]・[`Self::rollback`] の終わりに呼ぶ）。
    fn restart_autocommit_block(&mut self, session: &SessionState) {
        if self.autocommit_block.is_some() {
            self.enter_autocommit_block(session);
        }
    }

    /// 実行中の文の先取りの分類を差し替え、直前の値を返す（呼び出し側が文の後に戻す）。
    /// 外側が `Always` なら入れ子の文で格下げしない。
    pub(crate) fn replace_oid_prefetch_class(
        &mut self,
        class: Option<crate::catalog::oid_ddl::OidPrefetchClass>,
    ) -> Option<crate::catalog::oid_ddl::OidPrefetchClass> {
        use crate::catalog::oid_ddl::OidPrefetchClass::Always;
        let prev = self.oid_prefetch_class;
        self.oid_prefetch_class = if prev == Some(Always) {
            Some(Always)
        } else {
            class
        };
        prev
    }

    /// [`Self::replace_oid_prefetch_class`] の直前の値へ戻す。
    pub(crate) fn restore_oid_prefetch_class(
        &mut self,
        prev: Option<crate::catalog::oid_ddl::OidPrefetchClass>,
    ) {
        self.oid_prefetch_class = prev;
    }

    /// 最後にクライアントへ通知した TimeZone の表示値（未通知なら `None`）。
    pub fn reported_time_zone(&self) -> Option<&str> {
        self.reported_time_zone.as_deref()
    }

    /// `display` を通知済みとして記録する（wire-server が ParameterStatus を書いた直後に呼ぶ）。
    pub fn set_reported_time_zone(&mut self, display: &str) {
        self.reported_time_zone = Some(display.to_string());
    }

    /// 現在の状態（#943 が `ReadyForQuery` の状態バイトへ写像する想定の照会 API）。
    pub fn status(&self) -> TransactionStatus {
        match &self.state {
            TxnState::Idle => TransactionStatus::Idle,
            TxnState::Active(_) => TransactionStatus::InTransaction,
            TxnState::Failed { .. } | TxnState::FailedRecoverable(_) => TransactionStatus::Failed,
        }
    }

    /// `Active` のときのトランザクション開始時刻（UTC マイクロ秒。`now()` 系の値。
    /// SQL-37・Issue #1586。`core.rs` の `Active` 中の読み取り文が時刻を確定するために呼ぶ）。
    pub(crate) fn txn_start_micros(&self) -> Option<i64> {
        match &self.state {
            TxnState::Active(active) => Some(active.txn_start_micros),
            _ => None,
        }
    }

    /// `Active` なら true（`core.rs` の文実行前チェック用）。
    pub fn is_active(&self) -> bool {
        matches!(self.state, TxnState::Active(_))
    }

    /// `Active` の間だけ、現在のトランザクションの世代番号を返す。wire-server 拡張クエリの portal が、カーソル
    /// `FETCH` の中断保持分（`PortalState::Suspended`）を束縛した時点の
    /// 世代と、再送出しようとしている時点の世代を突き合わせ、その間に
    /// `COMMIT`／`ROLLBACK`（→ `Idle`）や新しい `BEGIN` を挟んでいないかを
    /// 検証するために使う。`None`（`Idle`／`Failed`）はトランザクションが
    /// 既に終了しており、束縛が生きていた世代とは一致し得ないことを表す。
    pub fn active_generation(&self) -> Option<u64> {
        self.is_active().then_some(self.generation)
    }

    /// 明示トランザクションの中（`Active` または失敗状態）にいる間だけ、そのトランザクションの世代番号を返す。
    /// [`Self::active_generation`] は失敗状態で `None` を返すため、失敗状態も同じ Tx の中として扱う用途
    /// （wire-server の portal の期限切れ後の破棄）にはこちらを使う。
    /// `Idle` は `None`。
    pub fn in_transaction_generation(&self) -> Option<u64> {
        (!matches!(self.state, TxnState::Idle)).then_some(self.generation)
    }

    /// 開始中のトランザクションのアクセスモード（SQL-38・Issue #1932）。`Active` のときだけ
    /// `Some`。#1934 が書き込み文の `25006` 判定に使う。
    pub fn access_mode(&self) -> Option<TxnAccessMode> {
        match &self.state {
            TxnState::Active(active) => Some(active.access_mode),
            _ => None,
        }
    }

    /// `BEGIN`。`Idle` から `Active` へ遷移する。読み取りスナップショットだけを開き、
    /// 単一ライタの permit（`writer_gate` モジュールドキュメント参照）は取らない。
    /// 最初の書き込み文が [`Self::ensure_writer`] で取得し、待機上限超過の `55P03` は
    /// そこで起きる（Issue #2400）。
    pub fn begin(
        &mut self,
        storage: &'e crate::storage::Storage,
        session: &SessionState,
    ) -> Result<(), SqlSurfaceError> {
        self.begin_with_mode(storage, session, TxnAccessMode::ReadWrite)
    }

    /// `Active` なトランザクションが `BEGIN` で明示された分離レベル（Issue #1938）。
    /// 未指定・暗黙・`Active` 以外は `None`。
    pub fn isolation_level(&self) -> Option<RequestedIsolationLevel> {
        match &self.state {
            TxnState::Active(a) => a.isolation_level,
            _ => None,
        }
    }

    /// アクセスモード付きの `BEGIN`（SQL-38・Issue #1932。`core.rs` の実行分岐が呼ぶ）。
    /// `ReadOnly` の Tx は writer を取らず、書き込み系の文は `25006` で拒否される（Issue #1934）。
    pub fn begin_with_mode(
        &mut self,
        storage: &'e crate::storage::Storage,
        session: &SessionState,
        access_mode: TxnAccessMode,
    ) -> Result<(), SqlSurfaceError> {
        self.begin_with_modes(storage, session, access_mode, None)
    }

    /// アクセスモードと要求分離レベル付きの `BEGIN`（Issue #1938。`core.rs` の実行分岐が呼ぶ）。
    /// レベルは記録のみで実行は [`Self::begin_with_mode`] と同一。
    pub fn begin_with_modes(
        &mut self,
        storage: &'e crate::storage::Storage,
        session: &SessionState,
        access_mode: TxnAccessMode,
        isolation_level: Option<RequestedIsolationLevel>,
    ) -> Result<(), SqlSurfaceError> {
        // Sync 区間の暗黙 Tx は `BEGIN` で明示 Tx へ昇格する。
        if self.is_sync_section_active() {
            return self.promote_sync_section(isolation_level, access_mode);
        }
        // `postgres:17.11` の実測（`read_only_default/begin_after_query.scn`）に合わせる。
        if matches!(self.state, TxnState::Idle)
            && access_mode == TxnAccessMode::ReadWrite
            && self
                .autocommit_block
                .is_some_and(|b| b.queried && b.access_mode == TxnAccessMode::ReadOnly)
        {
            return Err(SqlSurfaceError::SetTransactionAfterQuery);
        }
        // メッセージ内で完結する暗黙 Tx に `BEGIN` が届くのは呼び出し側の不変条件違反なので、
        // abort して `Idle` へ戻し、内部エラーで拒否する。
        if self.abort_if_implicit() {
            return Err(internal_error());
        }
        self.begin_with_origin(
            storage,
            session,
            TxnOrigin::Explicit,
            access_mode,
            isolation_level,
            WriterAcquire::Wait,
            WriterTiming::AtBegin,
        )
        .map(|_| ())
    }

    /// 暗黙トランザクション（Issue #1175）を開始する。`BEGIN` を含まない複数文
    /// メッセージのうち、トランザクション外の書き込みが最後以外にある形を
    /// 原子的に実行するため、wire 層がメッセージの先頭で 1 回だけ呼ぶ
    /// （`EngineCore::begin_implicit_transaction` 経由）。
    ///
    /// `Idle` からだけ遷移できる。それ以外の状態は呼び出し側の不変条件違反
    /// （`Failed` のセッションは暗黙にせず個々の文で `25P02` を返す設計）なので
    /// `Internal`（`XX000`）で拒否し、状態は変えない。書き込みゲートの待機上限を
    /// 超えたら `55P03`。アクセスモードは [`Self::autocommit_access_mode`]（READ ONLY なら writer を取らない）。
    pub fn begin_implicit(
        &mut self,
        storage: &'e crate::storage::Storage,
        session: &SessionState,
    ) -> Result<(), SqlSurfaceError> {
        self.begin_implicit_with(storage, session, false)
    }

    /// [`Self::begin_implicit`] の `nowait` 指定版（autocommit の `SELECT ... FOR UPDATE NOWAIT`・
    /// Issue #2230 の入口）。`nowait` なら writer を待たずに取得を試み、他者が保持していれば即時に
    /// `55P03`（状態は `Idle` のまま）。待機方針は暗黙 Tx の開始時点（writer 取得時点）で決まる。
    pub(crate) fn begin_implicit_with(
        &mut self,
        storage: &'e crate::storage::Storage,
        session: &SessionState,
        nowait: bool,
    ) -> Result<(), SqlSurfaceError> {
        if !matches!(self.state, TxnState::Idle) {
            return Err(internal_error());
        }
        let access_mode = self.autocommit_access_mode(session);
        self.begin_with_origin(
            storage,
            session,
            TxnOrigin::Implicit,
            access_mode,
            None,
            if nowait {
                WriterAcquire::NoWait
            } else {
                WriterAcquire::Wait
            },
            WriterTiming::AtBegin,
        )
        .map(|_| ())
    }

    /// [`Self::begin_implicit_with`] の、占有を最初の書き込みの文で取る版（Issue #4675）。複数文メッセージが使う。
    /// 既定の分離レベルが `REPEATABLE READ` 以上のセッションは変えない。
    pub(crate) fn begin_implicit_deferred(
        &mut self,
        storage: &'e crate::storage::Storage,
        session: &SessionState,
        nowait: bool,
    ) -> Result<(), SqlSurfaceError> {
        if !matches!(self.state, TxnState::Idle) {
            return Err(internal_error());
        }
        let access_mode = self.autocommit_access_mode(session);
        self.begin_with_origin(
            storage,
            session,
            TxnOrigin::Implicit,
            access_mode,
            None,
            if nowait {
                WriterAcquire::NoWait
            } else {
                WriterAcquire::Wait
            },
            WriterTiming::AtFirstWrite,
        )
        .map(|_| ())
    }

    /// [`Self::begin_implicit_with`] の `SKIP LOCKED` 版（autocommit の `SELECT ... FOR UPDATE
    /// SKIP LOCKED`・Issue #2231 の入口）。取得結果を `Ok(bool)` で返し、取得失敗の分類は
    /// [`is_write_lock_unavailable`] に集約する（SQL-38 (4)(5)。契約は spec 側を参照）。
    pub(crate) fn try_begin_implicit(
        &mut self,
        storage: &'e crate::storage::Storage,
        session: &SessionState,
    ) -> Result<bool, SqlSurfaceError> {
        if !matches!(self.state, TxnState::Idle) {
            return Err(internal_error());
        }
        let access_mode = self.autocommit_access_mode(session);
        self.begin_with_origin(
            storage,
            session,
            TxnOrigin::Implicit,
            access_mode,
            None,
            WriterAcquire::Try,
            WriterTiming::AtBegin,
        )
    }

    /// Sync 区間の暗黙 Tx（Issue #4321）を開始する。`Idle` からだけ遷移し、`section_session`
    /// （Tx 開始直前の写し）を巻き戻し先 `session_at_begin` として持つ。
    ///
    /// - 戻り値: `Ok(true)` は開始、`Ok(false)` は `skip_locked` で writer を取れず Tx を作らなかった。
    /// - エラー: `Idle` 以外は `XX000`、writer の待機上限超過は `55P03`（明示 Tx と同じ契約）。
    pub(crate) fn begin_sync_section(
        &mut self,
        storage: &'e crate::storage::Storage,
        section_session: &SessionState,
        wait: SectionWriterWait,
    ) -> Result<bool, SqlSurfaceError> {
        if !matches!(self.state, TxnState::Idle) {
            return Err(internal_error());
        }
        let acquire = match wait {
            SectionWriterWait::Block => WriterAcquire::Wait,
            SectionWriterWait::NoWait => WriterAcquire::NoWait,
            SectionWriterWait::SkipLocked => WriterAcquire::Try,
        };
        self.implicit_expired = false;
        let access_mode = self.autocommit_access_mode(section_session);
        let started = self.begin_with_origin(
            storage,
            section_session,
            TxnOrigin::Implicit,
            access_mode,
            None,
            acquire,
            WriterTiming::AtBegin,
        )?;
        if started {
            if let TxnState::Active(active) = &mut self.state {
                active.scope = ImplicitScope::SyncSection;
            }
        }
        Ok(started)
    }

    /// 登録された作り直しを進めた印を、無事に終わったものとして外す（[`crate::constraint::rebuild::CarriedRebuild`]）。
    pub(crate) fn finish_carried_rebuild(&mut self) {
        if let TxnState::Active(active) | TxnState::FailedRecoverable(active) = &mut self.state {
            if let Some(carried) = active.carried_rebuild.take() {
                carried.finish();
            }
        }
    }

    /// 読み書きの暗黙 Tx が、占有を最初の書き込みの文まで遅らせていて、まだ取っていなければ true（Issue #4675）。
    /// 文の実行の前の占有の取得（`core.rs`）が読む。
    pub(crate) fn writer_is_deferred(&self) -> bool {
        matches!(
            &self.state,
            TxnState::Active(a) if a.per_statement_snapshot
                && a.writer.is_none()
                && a.access_mode == TxnAccessMode::ReadWrite
        )
    }

    /// DDL を積んでいない暗黙 `Active` なら true。索引の作り直しを Tx の外へ出せるかの判定に使う（DDL を積んだ Tx の
    /// 定義は外から見えない）。
    pub(crate) fn is_implicit_without_ddl(&self) -> bool {
        self.is_implicit_active() && !self.has_ddl()
    }

    /// まだ 1 文も実行していない Sync 区間の暗黙 Tx なら、その世代。[`Self::restart_sync_section`] へ渡す。
    pub(crate) fn unused_sync_section(&self) -> Option<u64> {
        match &self.state {
            TxnState::Active(a)
                if a.origin == TxnOrigin::Implicit
                    && a.scope == ImplicitScope::SyncSection
                    && a.statements == 0 =>
            {
                Some(self.generation)
            }
            _ => None,
        }
    }

    /// 最初の文が失敗して終わった Sync 区間の Tx を、同じ世代で開き直す（一意キー索引の作り直しの後のやり直し）。
    /// - 前提: `generation` は同じ文の実行の直前に [`Self::unused_sync_section`] が返した値。間に別の Tx は無く、
    ///   portal が結び付いた世代を変えずに済む
    pub(crate) fn restart_sync_section(
        &mut self,
        storage: &'e crate::storage::Storage,
        session: &SessionState,
        generation: u64,
    ) -> Result<(), SqlSurfaceError> {
        self.begin_sync_section(storage, session, SectionWriterWait::Block)?;
        self.generation = generation;
        Ok(())
    }

    /// 暗黙 `Active` が書き込み（表・採番・UDF カタログ）を持つなら true。行ロックだけの区間は false。
    /// commit 前に読む（commit 後は状態が `Idle` へ戻る）。暗黙 `Active` 以外は false。
    pub fn implicit_has_writes(&self) -> bool {
        matches!(
            &self.state,
            TxnState::Active(a) if a.origin == TxnOrigin::Implicit && a.has_writes
        )
    }

    /// Sync 区間の暗黙 `Active` なら true。
    pub fn is_sync_section_active(&self) -> bool {
        matches!(
            &self.state,
            TxnState::Active(a) if a.origin == TxnOrigin::Implicit && a.scope == ImplicitScope::SyncSection
        )
    }

    /// 区間 Tx を明示 Tx へ昇格する（`BEGIN`）。writer は保持したまま。開始時に permit を持った状態で
    /// スナップショットを開いているため、登録簿への登録が無くても他者の commit は挟まらない。
    /// `READ ONLY` の指定は昇格後の書き込みを `25006` にする（PG17 と同じ。writer は commit まで保持する）。
    /// 読み取り専用の区間 Tx は `40001` 判定用の登録を持たないため、読み書きへは昇格させない。
    fn promote_sync_section(
        &mut self,
        isolation_level: Option<RequestedIsolationLevel>,
        access_mode: TxnAccessMode,
    ) -> Result<(), SqlSurfaceError> {
        if self.access_mode() == Some(TxnAccessMode::ReadOnly)
            && access_mode == TxnAccessMode::ReadWrite
        {
            self.fail();
            return Err(SqlSurfaceError::SetTransactionAfterQuery);
        }
        if let TxnState::Active(active) = &mut self.state {
            active.origin = TxnOrigin::Explicit;
            active.scope = ImplicitScope::Message;
            active.isolation_level = isolation_level;
            active.access_mode = access_mode;
        }
        Ok(())
    }

    /// 占有を持たない暗黙 Tx の読み取りスナップショットを、確定済みの最新で開き直す（Issue #4675）。1 つの文（拡張クエリの
    /// 1 つのメッセージ）の解析・判定・実行の前に呼び出し元が 1 回呼ぶ。ほかの Tx では何もしない。開き直せなければ、
    /// 復帰不可の `XX000`。
    pub(crate) fn refresh_statement_snapshot(&mut self) -> Result<(), SqlSurfaceError> {
        let TxnState::Active(active) = &mut self.state else {
            return Ok(());
        };
        if !active.per_statement_snapshot || active.writer.is_some() {
            return Ok(());
        }
        match open_read_snapshot(active.storage) {
            Ok(snap) => {
                active.read_snapshot = snap;
                Ok(())
            }
            Err(e) => {
                self.fail_unrecoverable();
                Err(e)
            }
        }
    }

    /// [`Self::release_if_expired`] が暗黙 Tx を破棄していたら true を 1 回だけ返す。
    pub fn take_implicit_expired(&mut self) -> bool {
        std::mem::take(&mut self.implicit_expired)
    }

    /// 暗黙トランザクションの commit（Issue #1175）。最後の文の実行に成功した
    /// 直後に wire 層が呼ぶ。書き込みがあれば遅延 `FOREIGN KEY` の検査と
    /// [`crate::recovery::commit_boundary::commit`]（point of no return）を行い、
    /// 無ければ drop（abort）する。
    ///
    /// 成功・失敗のどちらでも `Idle` へ戻る（明示版の [`Self::commit`] は上限超過で
    /// `Failed` へ遷移するが、暗黙版はクライアントが `ROLLBACK` を発行できないため
    /// 遷移しない）。持続時間の上限超過は `54000`、commit・遅延制約違反の失敗は
    /// [`Self::commit`] と同じエラーで、いずれも `session` を開始時点へ復元する。
    /// 暗黙の `Active` 以外で呼ばれた場合は `Internal`（状態は変えない）。
    pub fn commit_implicit(&mut self, session: &mut SessionState) -> Result<(), SqlSurfaceError> {
        match std::mem::replace(&mut self.state, TxnState::Idle) {
            TxnState::Active(active) if active.origin == TxnOrigin::Implicit => {
                let ActiveTxn {
                    writer,
                    hold,
                    temp,
                    matview_enqueues,
                    started_at,
                    has_writes,
                    constraint_modes,
                    function_scopes,
                    ddl,
                    session_at_begin,
                    written_by_tenant,
                    written_tables,
                    storage,
                    read_snapshot,
                    registration,
                    mut cursors,
                    ..
                } = *active;
                if started_at.elapsed() > self.limits.max_duration {
                    note_expired(writer.as_ref());
                    drop((writer, hold));
                    drop((read_snapshot, registration, cursors));
                    self.advance_unless_done(storage, &written_by_tenant);
                    *session = session_at_begin;
                    return Err(SqlSurfaceError::payload_too_large(LIMIT_EXCEEDED_MESSAGE));
                }
                let committed = commit_active(
                    storage,
                    writer,
                    temp,
                    matview_enqueues,
                    has_writes,
                    &constraint_modes,
                    &written_by_tenant,
                    &written_tables,
                    &function_scopes,
                    &ddl,
                    duration_end(started_at, self.limits.max_duration),
                    session_at_begin,
                    session,
                );
                drop(hold);
                // 移すのは commit の成功後だけ（失敗時は `cursors` ごと破棄。`WITHOUT HOLD` も同じ）。
                match &committed {
                    Ok(()) => {
                        cursors.move_held_into(&mut self.held_cursors);
                        // 拡張クエリの自動コミットはここで確定する。writer を放した後に GIN の分割を 1 回進める。
                        crate::constraint::rebuild::advance_deferred_gin(storage);
                    }
                    // 上限で取り消された作り直しを、次の再試行のために writer の外で進める（Issue #4661）。
                    Err(e) if discards_rebuild(e) => {
                        drop((read_snapshot, registration, cursors));
                        self.advance_unless_done(storage, &written_by_tenant);
                    }
                    Err(_) => {}
                }
                committed
            }
            other => {
                self.state = other;
                Err(internal_error())
            }
        }
    }

    /// 暗黙トランザクションを破棄して `Idle` へ戻す（Issue #1175）。wire 層が
    /// 暗黙トランザクションを実行し終えた全経路の最後に呼ぶ後始末で、暗黙の
    /// `Active` 以外では何もしない（冪等。明示トランザクションには触れない）。
    pub fn abort_implicit(&mut self) {
        self.abort_if_implicit();
    }

    /// 暗黙トランザクションの `Active` なら true（Issue #1175）。wire 層が、各文の
    /// 実行後にトランザクションがまだ暗黙のまま生きているか（後続の書き込みが
    /// autocommit で実行されないか）を確認するために使う。
    pub fn is_implicit_active(&self) -> bool {
        matches!(&self.state, TxnState::Active(a) if a.origin == TxnOrigin::Implicit)
    }

    /// 暗黙の `Active` なら write txn を abort して `Idle` へ戻し true を返す。
    fn abort_if_implicit(&mut self) -> bool {
        if !self.is_implicit_active() {
            return false;
        }
        // `writer` は drop（abort）され、内包する permit はその後に解放される。
        self.state = TxnState::Idle;
        true
    }

    /// 時間の上限で終わる暗黙の `Active` の [`Self::abort_if_implicit`]。writer を放した後、書いた表に登録済みの一意キー索引の
    /// 作り直しがあれば 1 回だけ進める（取り消した作り直しを再試行が繰り返さないため。Issue #4661）。
    fn abort_implicit_over_limit(&mut self) -> bool {
        if !self.is_implicit_active() {
            return false;
        }
        if let TxnState::Active(active) = std::mem::replace(&mut self.state, TxnState::Idle) {
            note_expired(active.writer.as_ref());
            self.release_and_advance_rebuild(*active, true);
        }
        true
    }

    /// Tx の占有とスナップショットを放し、時間切れ・作り直しのために失敗した文が残した作り直しを 1 回だけ進める（Issue #4661）。
    /// `over_limit`（時間の上限）なら、書いた表に登録済みのものも対象にする。`BEGIN` 時点のセッション状態を返す。
    /// 次の Tx の開始で進める経路は残り時間と休みに頼るので、上限の後半に書く Tx だけの表では、ここで進めないと再試行が終わらない。
    fn release_and_advance_rebuild(
        &mut self,
        mut active: ActiveTxn<'e>,
        over_limit: bool,
    ) -> SessionState {
        active.savepoint_base = None;
        let storage = active.storage;
        let session_at_begin = std::mem::take(&mut active.session_at_begin);
        let mut unfinished_rebuilds = std::mem::take(&mut active.unfinished_rebuilds);
        if over_limit {
            unfinished_rebuilds.append(&mut active.written_by_tenant);
        }
        drop(active);
        self.advance_unless_done(storage, &unfinished_rebuilds);
        session_at_begin
    }

    /// 書いた表の登録済みの作り直しを 1 回だけ進める。この Tx の開始か終わりで進めていれば何もしない。
    fn advance_unless_done(
        &mut self,
        storage: &crate::storage::Storage,
        written: &std::collections::BTreeSet<(String, String)>,
    ) {
        if !self.advanced_rebuild {
            self.advanced_rebuild = crate::constraint::rebuild::advance_written(storage, written);
        }
    }

    /// この Tx が、登録済みの一意キー索引の作り直しを開始で進めたか、終わりに試したか。
    pub(crate) fn advanced_rebuild(&self) -> bool {
        self.advanced_rebuild
    }

    /// 作り直しが終わらずに失敗した文の表を記録する。writer を持つ明示 Tx が無ければ何もせず偽を返す。
    pub(crate) fn note_unfinished_rebuild(&mut self, tenant: String, table: String) -> bool {
        match &mut self.state {
            TxnState::Active(active) | TxnState::FailedRecoverable(active)
                if active.origin == TxnOrigin::Explicit && active.writer.is_some() =>
            {
                active.unfinished_rebuilds.insert((tenant, table));
                true
            }
            _ => false,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn begin_with_origin(
        &mut self,
        storage: &'e crate::storage::Storage,
        session: &SessionState,
        origin: TxnOrigin,
        access_mode: TxnAccessMode,
        isolation_level: Option<RequestedIsolationLevel>,
        acquire: WriterAcquire,
        timing: WriterTiming,
    ) -> Result<bool, SqlSurfaceError> {
        // 読み取りレプリカ（RECOVER-15・Issue #2175）では、修飾子の有無・起点を問わず常に READ ONLY で
        // 始める。既存の READ ONLY 機構（writer を取らない・書き込み文は `25006`）をそのまま再利用し、
        // 利用者経路が writer を取得できない状態を構造で保つ。
        let access_mode = if storage.is_read_replica() {
            TxnAccessMode::ReadOnly
        } else {
            access_mode
        };
        match &self.state {
            TxnState::Idle => {
                self.advanced_rebuild = false;
                // 壁時計の読み取り失敗（範囲外）は writer を開く前に fail-closed で返す
                // （状態は `Idle` のまま）。
                let txn_start_micros = crate::sql::time_fn::now_micros()?;
                // 世代番号を先に判定してから `Active` へ遷移する。
                // オーバーフロー目前で頭打ちにし、万一到達しても既存の世代番号を使い回して
                // 衝突させることはない。到達し得ない前提の防御的縮退のため専用の
                // `wire_code` は設けず `Internal` として拒否する）。writer を取る前に判定して
                // 失敗時に解放するものを持たない。
                let next_generation = match self.generation.checked_add(1) {
                    Some(g) => g,
                    None => {
                        return Err(SqlSurfaceError::Internal {
                            detail: "internal error".to_string(),
                        });
                    }
                };
                let (write_txn, read_snapshot, registration) = match origin {
                    // 明示トランザクション（Issue #2400）: `BEGIN` では writer を取らず、
                    // 読み取りスナップショットだけを開く。writer は最初の書き込み文が
                    // [`Self::ensure_writer`] で取得するため、読み取りだけの Tx は他セッションの
                    // 書き込みを待たせず、書き込みロック待ち（`55P03`）も `BEGIN` では生じない。
                    // 書き込み時直列化検査（SQL-38・Issue #2404）のため、`G_s` を commit 記録の登録簿へ
                    // 登録する（登録順序は `Storage::open_registered_snapshot`）。
                    // READ ONLY（Issue #1933・SQL-38）は writer を取れず `40001` の判定に到達しないため、
                    // 登録を伴わない素の読み取りトランザクションで開く。他セッションの commit に
                    // 足跡の計算・commit 記録の保持を強いない。
                    TxnOrigin::Explicit if access_mode == TxnAccessMode::ReadOnly => {
                        (None, open_read_snapshot(storage)?, None)
                    }
                    TxnOrigin::Explicit => {
                        let (snap, reg) = storage
                            .open_registered_snapshot()
                            .map_err(|_| internal_error())?;
                        (None, snap, reg)
                    }
                    // 読み取り専用の暗黙 Tx（レプリカ・既定 READ ONLY）は writer を取らず、読み取りスナップショットだけを開く
                    // （書き込み文は `25006`。`SKIP LOCKED` でも「取得せず」ではなく常に開始できる）。
                    TxnOrigin::Implicit if access_mode == TxnAccessMode::ReadOnly => {
                        (None, open_read_snapshot(storage)?, None)
                    }
                    // 既定の分離レベルが `REPEATABLE READ` より弱い暗黙 Tx（Issue #4675）は、明示 Tx と同じく最初の
                    // 書き込みで writer を取る。待機方針は、書く文が自分の指定で反映する。
                    TxnOrigin::Implicit if defers_writer(timing, session) => {
                        (None, open_read_snapshot(storage)?, None)
                    }
                    // それ以外の暗黙トランザクション（WIRE-16・Issue #1175）は開始時に writer を
                    // 取る。スナップショットは permit 保持中に開けば文ごとの
                    // `begin_read_txn()` と同じ確定状態になる（writer の前に開くとゲート待ちの間の
                    // 他者の commit を跨ぎうる）。失敗時は writer を解放して固定文言の `XX000`。
                    TxnOrigin::Implicit => {
                        // OID の払い出しの先取り（Issue #4376）。束縛済みのテナントだけが対象。
                        // 待たない取得は待たない先取りにする。
                        if let Some(tenant) = session.resolution_tenant() {
                            if acquire.is_nowait() {
                                crate::catalog::oid_ddl::prefetch_oid_headroom_nowait(
                                    storage,
                                    tenant,
                                    crate::catalog::oid_ddl::PREFETCH_WANT,
                                )?;
                            } else {
                                crate::catalog::oid_ddl::prefetch_oid_headroom(
                                    storage,
                                    tenant,
                                    crate::catalog::oid_ddl::PREFETCH_WANT,
                                )?;
                            }
                        }
                        let acquired = if acquire.is_nowait() {
                            storage.begin_explicit_write_txn_nowait_for(WriterUse::Statement)
                        } else {
                            storage.begin_explicit_write_txn_for(WriterUse::Statement)
                        };
                        let w = match acquired {
                            Ok(w) => w,
                            // `SKIP LOCKED`（#2231）: 他者保持中だけを「取得せず」として返す。
                            Err(e)
                                if acquire == WriterAcquire::Try
                                    && is_write_lock_unavailable(&e) =>
                            {
                                return Ok(false);
                            }
                            Err(e) => return Err(map_write_lock_err(e)),
                        };
                        let snap = match open_read_snapshot(storage) {
                            Ok(snap) => snap,
                            Err(e) => {
                                drop(w);
                                return Err(e);
                            }
                        };
                        (Some(w), snap, None)
                    }
                };
                let snapshot_generation =
                    registration.as_ref().map_or(0, |r| r.snapshot_generation());
                let per_statement_snapshot =
                    origin == TxnOrigin::Implicit && defers_writer(timing, session);
                self.generation = next_generation;
                let started_at = Instant::now();
                let hold = write_txn.is_some().then(|| {
                    self.writer_hold
                        .mark(duration_end(started_at, self.limits.max_duration))
                });
                self.state = TxnState::Active(Box::new(ActiveTxn {
                    origin,
                    scope: ImplicitScope::Message,
                    access_mode,
                    isolation_level,
                    writer: write_txn,
                    hold,
                    per_statement_snapshot,
                    read_snapshot,
                    registration,
                    snapshot_generation,
                    read_set: crate::sql::read_set::ReadSet::default(),
                    temp: None,
                    matview_enqueues: Vec::new(),
                    started_at,
                    txn_start_micros,
                    statements: 0,
                    queried: false,
                    seen_operation_ids: SeenOperationIds::default(),
                    written_tables: HashSet::new(),
                    written_by_tenant: std::collections::BTreeSet::new(),
                    unfinished_rebuilds: std::collections::BTreeSet::new(),
                    has_writes: false,
                    constraint_modes: crate::constraint::ConstraintModes::default(),
                    function_scopes: std::collections::BTreeSet::new(),
                    ddl: TxnDdlState::default(),
                    session_at_begin: session.clone(),
                    cursors: crate::sql::cursor::CursorRegistry::new(),
                    savepoints: crate::sql::savepoint::SavepointStack::new(),
                    savepoint_base: None,
                    carried_rebuild: None,
                    storage,
                }));
                Ok(true)
            }
            TxnState::Active(_) => {
                // 入れ子の BEGIN はトランザクションを Failed へ遷移させる
                // （PostgreSQL の "WARNING" 相当ではなく fail-closed に倒す。
                // `docs/design/explicit-transaction.md` 参照）。
                self.fail();
                Err(SqlSurfaceError::ActiveSqlTransaction)
            }
            TxnState::Failed { .. } | TxnState::FailedRecoverable(_) => {
                Err(self.take_failed_error())
            }
        }
    }

    /// `COMMIT`。`Active` なら書き込みの有無に応じて commit／abort し `Idle` へ
    /// 遷移する。`Idle` は何もせず、`25P01` の警告を積んで成功する（Issue #4540）。`Failed` は
    /// `25P02` を返す（`Failed` のままにし、`ROLLBACK` のみを受理し続ける）。
    ///
    /// - 持続時間の上限を超えている場合は確定させず、abort して `Failed` へ遷移し
    ///   `54000` を返す（文実行時の上限超過と同じ契約）。
    /// - 書き込みがあれば、commit の**前**に `written_by_tenant`（このトランザクション
    ///   内で書き込んだ `(tenant, table)` の集合）の各要素について、文単位検査から
    ///   先送りしていた `INITIALLY DEFERRED` の `FOREIGN KEY` を検査する
    ///   （[`crate::constraint::enforce_deferred_foreign_keys_in_txn`]。TABLE-17・
    ///   TASK-205、Issue #1077）。違反すれば abort し、`session` を `BEGIN` 時点の
    ///   状態へ復元してから `Idle` へ戻り `23503` を返す（PostgreSQL と同じく
    ///   ロールバック扱い。commit 自体の失敗〔下記〕とは別の分岐として扱う）。
    /// - commit 自体が失敗した場合は、PostgreSQL と同じくロールバック扱いとし、
    ///   `session` を `BEGIN` 時点の状態へ復元してから `Idle` へ戻る。
    pub fn commit(&mut self, session: &mut SessionState) -> Result<(), SqlSurfaceError> {
        let result = self.commit_inner(session);
        self.restart_autocommit_block(session);
        result
    }

    fn commit_inner(&mut self, session: &mut SessionState) -> Result<(), SqlSurfaceError> {
        // 区間内の `COMMIT` は区間 Tx を確定する（`Idle` へ戻る）。
        if self.is_sync_section_active() {
            return self.commit_implicit(session);
        }
        if self.abort_if_implicit() {
            return Err(internal_error());
        }
        match std::mem::replace(&mut self.state, TxnState::Idle) {
            TxnState::Idle => {
                warn_no_transaction_in_progress();
                Ok(())
            }
            TxnState::Active(active) => {
                let ActiveTxn {
                    writer,
                    hold,
                    temp,
                    matview_enqueues,
                    started_at,
                    has_writes,
                    constraint_modes,
                    function_scopes,
                    ddl,
                    session_at_begin,
                    written_by_tenant,
                    mut unfinished_rebuilds,
                    written_tables,
                    storage,
                    savepoint_base,
                    carried_rebuild,
                    read_snapshot,
                    registration,
                    mut cursors,
                    ..
                } = *active;
                // COMMIT が始まった後は巻き戻さない。commit 中の redb のページ解放を
                // 妨げないよう、基底 savepoint は確定処理の前に破棄する（Issue #1943）。
                drop(savepoint_base);
                if started_at.elapsed() > self.limits.max_duration {
                    note_expired(writer.as_ref());
                    // `writer` を drop（abort）し、内包する permit を解放する。
                    drop((writer, hold));
                    drop((read_snapshot, registration, cursors, carried_rebuild));
                    unfinished_rebuilds.extend(written_by_tenant);
                    self.advance_unless_done(storage, &unfinished_rebuilds);
                    self.state = TxnState::Failed {
                        session_at_begin: Box::new(session_at_begin),
                        expired: false,
                    };
                    return Err(SqlSurfaceError::payload_too_large(LIMIT_EXCEEDED_MESSAGE));
                }
                // 状態は冒頭の `mem::replace` で既に `Idle`。成否によらず `Idle`。
                let committed = commit_active(
                    storage,
                    writer,
                    temp,
                    matview_enqueues,
                    has_writes,
                    &constraint_modes,
                    &written_by_tenant,
                    &written_tables,
                    &function_scopes,
                    &ddl,
                    duration_end(started_at, self.limits.max_duration),
                    session_at_begin,
                    session,
                );
                drop(hold);
                // 移すのは commit の成功後だけ（失敗時は `cursors` ごと破棄。`WITHOUT HOLD` も同じ）。
                match &committed {
                    Ok(()) => {
                        cursors.move_held_into(&mut self.held_cursors);
                        if let Some(carried) = carried_rebuild {
                            carried.finish();
                        }
                    }
                    Err(e) => {
                        // 確定の検査の途中で時間の上限を過ぎたら、上の上限超過と同じ失敗状態にする（`session` は
                        // 開始時点へ復元済み）。
                        if is_duration_timeout(e) {
                            self.state = TxnState::Failed {
                                session_at_begin: Box::new(session.clone()),
                                expired: false,
                            };
                        }
                        if discards_rebuild(e) {
                            unfinished_rebuilds.extend(written_by_tenant);
                        }
                        drop(carried_rebuild);
                    }
                }
                // 待つ間に `BEGIN` 時点のスナップショットと commit 記録を引き留めない。
                drop((read_snapshot, registration, cursors));
                // writer は放してある。成功していても、`ROLLBACK TO` で復帰した文の作り直しは残る。
                // 結果は変えない。応答の遅れの上限は `docs/design/unique-index-split-rebuild.md` 2 節。
                self.advance_unless_done(storage, &unfinished_rebuilds);
                committed
            }
            TxnState::Failed {
                session_at_begin,
                expired,
            } => {
                // `Failed` のまま据え置く。`BEGIN` 時点の `SessionState` は後続の
                // `ROLLBACK` が復元に使うため、取り出したものをそのまま戻す
                // （既定値で上書きすると `SET search_mode`・`CREATE FUNCTION` 等の
                // BEGIN 前のセッション状態が失われる）。
                self.state = TxnState::Failed {
                    session_at_begin,
                    expired,
                };
                Err(self.take_failed_error())
            }
            TxnState::FailedRecoverable(active) => {
                // 復帰の余地（`ROLLBACK TO`）を残すため、保持中の `ActiveTxn` を戻して `25P02`。
                self.state = TxnState::FailedRecoverable(active);
                Err(self.take_failed_error())
            }
        }
    }

    /// `ROLLBACK`。`Active`/`Failed` いずれからも `Idle` へ戻り、`BEGIN` 時点の
    /// `SessionState`（`SET search_mode`・`CREATE FUNCTION` 等）を復元する。
    /// `Idle` からの `ROLLBACK` は何もせず、`25P01` の警告を積んで成功する（Issue #4540）。
    pub fn rollback(&mut self, session: &mut SessionState) -> Result<(), SqlSurfaceError> {
        let result = self.rollback_inner(session);
        self.restart_autocommit_block(session);
        result
    }

    fn rollback_inner(&mut self, session: &mut SessionState) -> Result<(), SqlSurfaceError> {
        // 区間内の `ROLLBACK` は区間 Tx を破棄して区間開始時点へ戻す。
        if let TxnState::Active(active) = &self.state {
            if active.origin == TxnOrigin::Implicit && active.scope == ImplicitScope::SyncSection {
                if let TxnState::Active(active) = std::mem::replace(&mut self.state, TxnState::Idle)
                {
                    *session = active.session_at_begin;
                }
                return Ok(());
            }
        }
        if self.abort_if_implicit() {
            return Err(internal_error());
        }
        match std::mem::replace(&mut self.state, TxnState::Idle) {
            TxnState::Idle => {
                warn_no_transaction_in_progress();
                Ok(())
            }
            TxnState::Active(mut active) => {
                if let Some(carried) = active.carried_rebuild.take() {
                    carried.finish();
                }
                // `writer` は先に drop（abort）してから `permit` を解放する
                // （構造体のフィールド宣言順どおりの drop 順序。writer_gate
                // モジュールドキュメント参照）。
                *session = self.release_and_advance_rebuild(*active, false);
                self.state = TxnState::Idle;
                Ok(())
            }
            TxnState::Failed {
                session_at_begin, ..
            } => {
                *session = *session_at_begin;
                self.state = TxnState::Idle;
                Ok(())
            }
            TxnState::FailedRecoverable(active) => {
                // 保持していた writer は drop（abort）され、permit が解放される（Issue #1947）。
                *session = self.release_and_advance_rebuild(*active, false);
                self.state = TxnState::Idle;
                Ok(())
            }
        }
    }

    /// `SAVEPOINT name`（SQL-69・Issue #1942・#1943・#2879）。明示 Tx の `Active` でだけ受理して push する。
    /// `Idle` は `25P01`（状態不変）、暗黙 Tx は abort して `25P01`、`Failed` は `25P02`。
    /// 文数・持続時間の上限に計上する（スタック長を文数上限で有界にする）。
    ///
    /// 巻き戻し方は [`Self::plan_savepoint`] が決める。writer が未取得・未書き込み（redb の
    /// `ephemeral_savepoint` が成功）なら `Restorable`、書き込み済みなら確定済み状態との行単位差分を
    /// 保存した `Imaged`、差分を取れない（未知の型のテーブル・上限超過）なら `Unrestorable`。
    /// engine 側の書き込み記録には頼らない（記録漏れで巻き戻し過ぎ・過少にならない）。
    /// `SAVEPOINT` 文自体は `Unrestorable` でも成功する（PostgreSQL と同じ）。
    pub fn savepoint(&mut self, name: &str, session: &SessionState) -> Result<(), SqlSurfaceError> {
        self.check_savepoint_state()?;
        self.check_and_register_statement(None)?;
        let max_duration = self.limits.max_duration;
        let plan = match &mut self.state {
            TxnState::Active(active) => Self::plan_savepoint(active, max_duration),
            _ => Err(internal_error()),
        };
        match plan {
            Ok(plan) => {
                let wm = self.next_cursor_id;
                if let TxnState::Active(active) = &mut self.state {
                    use crate::sql::savepoint::SavepointKind;
                    let op_wm = active.seen_operation_ids.len();
                    // 巻き戻せる savepoint だけ書き込み記録を複製する（ROLLBACK TO で復元。Issue #1945）。
                    let marks = Self::capture_write_marks(active);
                    match plan {
                        SavepointPlan::Restorable => active.savepoints.push(
                            name,
                            SavepointKind::Restorable,
                            session,
                            wm,
                            op_wm,
                            Some(marks),
                        ),
                        SavepointPlan::Imaged(image) => active
                            .savepoints
                            .push_imaged(name, session, wm, op_wm, marks, *image),
                        SavepointPlan::Unrestorable => active.savepoints.push(
                            name,
                            SavepointKind::Unrestorable,
                            session,
                            wm,
                            op_wm,
                            None,
                        ),
                    }
                }
                Ok(())
            }
            Err(e) => {
                // 基底の取得失敗・差分の読み取り失敗は不変条件違反。復帰の余地を残さない（Issue #1947）。
                self.fail_unrecoverable();
                Err(e)
            }
        }
    }

    /// `SAVEPOINT` 時点の書き込み記録と DDL 状態の水位を複製する（`ROLLBACK TO` が復元する。
    /// Issue #1945・SQL-80・Issue #3317）。
    fn capture_write_marks(active: &ActiveTxn<'_>) -> crate::sql::savepoint::WriteMarks {
        crate::sql::savepoint::WriteMarks {
            has_writes: active.has_writes,
            written_tables: active.written_tables.clone(),
            written_by_tenant: active.written_by_tenant.clone(),
            constraint_modes: active.constraint_modes.savepoint_copy(),
            ddl_started: active.ddl.started,
            ddl_removed: active.ddl.removed,
            ddl_dropped: active.ddl.dropped,
            ddl_renamed: active.ddl.renamed,
            ddl_column_renamed: active.ddl.column_renamed,
            ddl_column_dropped: active.ddl.column_dropped,
            ddl_recreated: active.ddl.recreated,
            ddl_guarded: active.ddl.guarded,
            ddl_relations: active.ddl.relations_changed,
            ddl_schema_relation_names_changed: active.ddl.schema_relation_names_changed,
            ddl_evict_len: active.ddl.evict_sequences.len(),
            ddl_matview_enqueue_len: active.matview_enqueues.len(),
            // RESTART した SEQUENCE の Tx カーソルは write txn の frame が持つ（Issue #3702）。writer が無ければ
            // RESTART も無い（水位 0）。
            ddl_restart_len: active
                .writer
                .as_deref()
                .map_or(0, crate::storage::commit_log::sequence_restart_mark),
            // writer が無ければ frame も無く、後から取得される writer の足跡は全部 savepoint より後
            // （水位 0 へ戻すのが正しい）。
            change_log: active
                .writer
                .as_deref()
                .map_or_else(Default::default, crate::storage::change_log::capture_mark),
            commit_log: active
                .writer
                .as_deref()
                .map_or_else(Default::default, crate::storage::commit_log::footprint_mark),
        }
    }

    /// `SAVEPOINT` 時点の巻き戻し方を決める（Issue #2879）。永続側（writer）と一時側（TABLE-44）の
    /// 両方を調べ、どちらかが書き込み済みなら確定済み状態との差分を [`StateImage`] に保存する。
    /// 差分は redb の実内容から取る（`storage::table_image`）。上限（savepoint 1 個・Tx 全体）と
    /// Tx の持続時間の期限を超える・未知の型のテーブルがある場合は `Unrestorable`
    /// （`ROLLBACK TO` が `0A000` で fail-closed）。redb の読み取り失敗は固定文言の `XX000`。
    fn plan_savepoint(
        active: &mut ActiveTxn<'_>,
        max_duration: Duration,
    ) -> Result<SavepointPlan, SqlSurfaceError> {
        use crate::storage::table_image::{
            capture, Capture, Meter, MAX_IMAGE_BYTES_PER_SAVEPOINT, MAX_IMAGE_BYTES_PER_TXN,
        };
        // DDL を積んだ後でも、カタログは redb の表なので行と同じ差分方式で捕捉する（SQL-80・Issue #3317）。
        // 差分を取れない場合（未知の型・上限超過・期限超過）は下で `Unrestorable` になり fail-closed。
        let limit = MAX_IMAGE_BYTES_PER_SAVEPOINT
            .min(MAX_IMAGE_BYTES_PER_TXN.saturating_sub(active.savepoints.image_bytes_total()));
        let mut meter = Meter::new(limit, active.started_at.checked_add(max_duration));
        let mut image = crate::sql::savepoint::StateImage::default();
        let mut needs_image = false;
        if let Some(writer) = active.writer.as_deref() {
            match writer.ephemeral_savepoint() {
                Ok(sp) => {
                    // permit を持つ間は確定状態が変わらないため、後続の probe は同じ root を指す。
                    // 基底が既にあれば新しい方は捨てる（drop）。
                    if active.savepoint_base.is_none() {
                        active.savepoint_base = Some(sp);
                    }
                }
                Err(redb::SavepointError::InvalidSavepoint) => {
                    // 書き込み済み（dirty）。基底が無ければ戻し先が無い。
                    if active.savepoint_base.is_none() {
                        return Ok(SavepointPlan::Unrestorable);
                    }
                    let committed = open_read_snapshot(active.storage)?;
                    match capture(writer, &committed, &mut meter).map_err(|_| internal_error())? {
                        Capture::Gate => return Ok(SavepointPlan::Unrestorable),
                        Capture::Image(img) => {
                            if !img.is_empty() {
                                image.dirty_tables =
                                    collect_dirty_tables(active.storage, writer, &HashSet::new())?;
                                image.persistent = Some(img);
                                needs_image = true;
                            }
                        }
                    }
                }
                Err(_) => return Err(internal_error()),
            }
        }
        if let Some(t) = active.temp.as_ref() {
            if t.base.is_none() {
                return Ok(SavepointPlan::Unrestorable);
            }
            let committed = t.store.committed_read()?;
            match capture(&t.txn, &committed, &mut meter).map_err(|_| internal_error())? {
                Capture::Gate => return Ok(SavepointPlan::Unrestorable),
                Capture::Image(img) => {
                    if !img.is_empty() {
                        image.temp = Some(img);
                        needs_image = true;
                    }
                }
            }
        }
        if needs_image {
            Ok(SavepointPlan::Imaged(Box::new(image)))
        } else {
            Ok(SavepointPlan::Restorable)
        }
    }

    /// `SAVEPOINT` 時点で巻き戻せるかを redb に問い合わせる。writer 未取得なら常に `Restorable`
    /// （writer 取得時に基底を取る）。redb のエラー詳細は返さず内部エラーに写す。
    fn probe_savepoint_kind(
        active: &mut ActiveTxn<'_>,
    ) -> Result<crate::sql::savepoint::SavepointKind, SqlSurfaceError> {
        use crate::sql::savepoint::SavepointKind;
        let Some(writer) = active.writer.as_deref() else {
            return Ok(SavepointKind::Restorable);
        };
        match writer.ephemeral_savepoint() {
            Ok(sp) => {
                // permit を持つ間は確定状態が変わらないため、後続の probe は同じ root を指す。
                // 基底が既にあれば新しい方は捨てる（drop）。
                if active.savepoint_base.is_none() {
                    active.savepoint_base = Some(sp);
                }
                Ok(SavepointKind::Restorable)
            }
            Err(redb::SavepointError::InvalidSavepoint) => Ok(SavepointKind::Unrestorable),
            Err(_) => Err(internal_error()),
        }
    }

    /// `RELEASE [SAVEPOINT] name`（SQL-69・Issue #1942）。無い名前は Tx を `Failed` にして `3B001`。
    /// `Restorable` が 1 つも残らなくなれば基底 savepoint を解放する（Issue #1943）。
    pub fn release_savepoint(&mut self, name: &str) -> Result<(), SqlSurfaceError> {
        self.check_savepoint_state()?;
        self.check_and_register_statement(None)?;
        let result = match &mut self.state {
            TxnState::Active(active) => {
                let r = active.savepoints.release(name);
                // 明示 Tx の基底は COMMIT／ROLLBACK まで保持する（Issue #2879。後の SAVEPOINT が
                // 書き込み済みの状態を基底 + 差分で巻き戻すため）。
                if r.is_ok()
                    && active.origin != TxnOrigin::Explicit
                    && !active.savepoints.has_rollbackable()
                {
                    active.savepoint_base = None;
                }
                r
            }
            _ => return Err(internal_error()),
        };
        if result.is_err() {
            self.fail();
        }
        result
    }

    /// `ROLLBACK TO [SAVEPOINT] name`（SQL-69・Issue #1942・#1943）。永続データ表の書き込みを
    /// redb の `restore_savepoint` で巻き戻す。対象より新しい savepoint は取り除き、対象自身は
    /// 残す。writer は Tx の終了まで保持する（SQL-69 (3)）。
    ///
    /// - エラー（いずれも Tx を `Failed` へ倒す fail-closed。取り消した書き込みが後続の `COMMIT` で
    ///   確定する fail-open を作らない）: 無い名前は `3B001`、差分を取れなかった（`Unrestorable`）
    ///   savepoint は `0A000`、基底欠落・redb エラー・復元後の世代の不一致は `XX000`。
    /// - 不変条件: `restore_savepoint` は開いているテーブルのハンドルがあると panic する。本関数は
    ///   文の境界（`core.rs` の `ParsedSql::Transaction` 分岐）でだけ呼ばれ、その時点でハンドルは開いていない。
    /// - 戻すもの: セッション状態と Tx 内の書き込み記録（`has_writes`・`written_tables`・
    ///   `written_by_tenant`。Issue #1945）・`operation_id` の登録（#1944）・変更ログと commit 記録の
    ///   足跡（#3622・#3709。取り消した分で `COMMIT` が `54000` にならない）。記録を縮める前に表世代が
    ///   確定状態と一致すること（世代差分ゼロ）を突き合わせ、不一致は `XX000`。savepoint より前に
    ///   上限を超過していた Tx、ロック汚染・公開表の満杯・足跡を取れない書き込みは戻さない。
    ///   書き込み後の savepoint と一時表を使った Tx は、基底へ復元後に保存済みの差分を再適用する（#2879）。
    /// - 戻さないもの: 変更ログの `rolled_back`、採番状態（`SequenceAllocator`・`currval`。PostgreSQL と
    ///   同じく非トランザクショナル）。
    pub fn rollback_to_savepoint(
        &mut self,
        name: &str,
        session: &mut SessionState,
    ) -> Result<(), SqlSurfaceError> {
        if matches!(self.state, TxnState::FailedRecoverable(_)) {
            return self.rollback_to_savepoint_from_failed(name, session);
        }
        self.check_savepoint_state()?;
        self.check_and_register_statement(None)?;
        let result = match &mut self.state {
            TxnState::Active(active) => Self::restore_to_savepoint(active, name, session),
            _ => return Err(internal_error()),
        };
        if let Err(e) = &result {
            self.fail_for(e);
        }
        result
    }

    /// 失敗状態（[`TxnState::FailedRecoverable`]）からの `ROLLBACK TO`（Issue #1947・SQL-31・SQL-69 の
    /// ポインタ）。保持中の `ActiveTxn` に対して文数・持続時間の上限を検査・計上してから、`Active`
    /// 中と同じ [`Self::restore_to_savepoint`] で巻き戻す（巻き戻しの本体は 1 つに保つ）。
    ///
    /// - 成功: `Active` へ戻る（writer・読み取りスナップショットは保持したまま継続できる）。
    /// - `3B001`・`0A000`: 状態を `FailedRecoverable` に据え置く（別の savepoint で再試行できる）。
    /// - `XX000`・上限超過（`54000`）: 保持中の `ActiveTxn` を破棄して `Failed`（復帰不可）。
    ///
    /// 全分岐で状態を書き戻し、`ActiveTxn` を取りこぼして `Idle` へ落ちる経路を作らない。
    ///
    /// 不変条件: `restore_savepoint` は開いているテーブルのハンドルがあると panic する。失敗した
    /// 文の redb ハンドルは RAII で解放済みで、`ActiveTxn` はハンドルを保持しない。
    fn rollback_to_savepoint_from_failed(
        &mut self,
        name: &str,
        session: &mut SessionState,
    ) -> Result<(), SqlSurfaceError> {
        let TxnState::FailedRecoverable(mut active) =
            std::mem::replace(&mut self.state, TxnState::Idle)
        else {
            return Err(internal_error());
        };
        let over_time = active.started_at.elapsed() > self.limits.max_duration;
        if over_time || active.statements >= self.limits.max_statements {
            self.state = TxnState::FailedRecoverable(active);
            self.expire_explicit(false, over_time);
            return Err(SqlSurfaceError::payload_too_large(LIMIT_EXCEEDED_MESSAGE));
        }
        active.statements = active.statements.saturating_add(1);
        match Self::restore_to_savepoint(&mut active, name, session) {
            Ok(()) => {
                active.queried = true;
                self.state = TxnState::Active(active);
                Ok(())
            }
            Err(e) => {
                if Self::is_unrecoverable_error(&e) {
                    self.state = TxnState::Failed {
                        session_at_begin: Box::new(active.session_at_begin),
                        expired: false,
                    };
                } else {
                    self.state = TxnState::FailedRecoverable(active);
                }
                Err(e)
            }
        }
    }

    /// [`Self::rollback_to_savepoint`] の本体。失敗時の `fail()` は呼び出し側が行う。
    fn restore_to_savepoint(
        active: &mut ActiveTxn<'_>,
        name: &str,
        session: &mut SessionState,
    ) -> Result<(), SqlSurfaceError> {
        let pos = active
            .savepoints
            .position(name)
            .ok_or(SqlSurfaceError::InvalidSavepointSpecification)?;
        Self::restore_at(active, pos, session)
    }

    /// 位置 `pos` の savepoint まで巻き戻す本体（名前で引く [`Self::restore_to_savepoint`] と、位置を
    /// 直接持つ PL/pgSQL の内部 savepoint〔[`Self::pl_rollback_to`]〕が共有する）。
    fn restore_at(
        active: &mut ActiveTxn<'_>,
        pos: usize,
        session: &mut SessionState,
    ) -> Result<(), SqlSurfaceError> {
        use crate::sql::savepoint::SavepointKind;
        match active.savepoints.kind_at(pos) {
            Some(SavepointKind::Restorable | SavepointKind::Imaged) => {}
            Some(SavepointKind::Unrestorable) => {
                return Err(SqlSurfaceError::feature_not_supported(
                    "ROLLBACK TO SAVEPOINT is not supported for this savepoint because its \
                     state could not be captured after writes in the transaction",
                ));
            }
            None => return Err(internal_error()),
        }
        // 変更前に、永続側・一時側の戻し先がそろっていることを全部検査する（片側だけ巻き戻る
        // fail-open を作らない）。
        if active.writer.is_some() && active.savepoint_base.is_none() {
            return Err(internal_error());
        }
        if active.temp.as_ref().is_some_and(|t| t.base.is_none()) {
            return Err(internal_error());
        }
        let ActiveTxn {
            writer,
            temp,
            savepoint_base,
            savepoints,
            storage,
            ..
        } = &mut *active;
        let image = savepoints.image_at(pos);
        if let Some(writer) = writer.as_deref_mut() {
            let Some(base) = savepoint_base.as_ref() else {
                return Err(internal_error());
            };
            writer
                .restore_savepoint(base)
                .map_err(|_| internal_error())?;
            // 書き込み後の savepoint は、基底へ戻した後に保存した差分を再適用する（Issue #2879）。
            if let Some(img) = image.and_then(|i| i.persistent.as_ref()) {
                crate::storage::table_image::apply(writer, img).map_err(|_| internal_error())?;
            }
            // 突き合わせ（fail-closed）: 復元後の表世代は savepoint 時点（`Restorable` は確定状態）と
            // 一致するはず。差分が残る・世代の読み取りに失敗する場合は不変条件違反なので、記録を
            // 縮める前に拒否する。
            let residual = collect_dirty_tables(storage, writer, &HashSet::new())?;
            let expected_empty = HashSet::new();
            let expected = image.map_or(&expected_empty, |i| &i.dirty_tables);
            if &residual != expected {
                return Err(internal_error());
            }
        }
        // 一時側（TABLE-44）も基底へ戻して差分を再適用する。savepoint より後に初めて一時表を使った
        // 場合は、差分なし = 基底（空）へ戻す。永続側の適用後に失敗しても `XX000` は復帰不可の
        // `Failed` になり、COMMIT できない。
        if let Some(t) = temp.as_mut() {
            let Some(base) = t.base.as_ref() else {
                return Err(internal_error());
            };
            t.txn
                .restore_savepoint(base)
                .map_err(|_| internal_error())?;
            if let Some(img) = image.and_then(|i| i.temp.as_ref()) {
                crate::storage::table_image::apply(&t.txn, img).map_err(|_| internal_error())?;
            }
        }
        // セッション状態（TimeZone・search_path・セッション UDF 等）も savepoint 時点へ戻す。
        // redb の巻き戻し後に行い、失敗経路ではセッションを変更しない。
        let Some(saved) = active.savepoints.session_at(pos) else {
            return Err(internal_error());
        };
        *session = saved.clone();
        // savepoint より後に宣言されたカーソルは取り消した書き込みを具体化済みのため閉じる
        // （PostgreSQL と同じ。FETCH は 34000 になる）。
        let Some(wm) = active.savepoints.cursor_watermark_at(pos) else {
            return Err(internal_error());
        };
        active.cursors.close_declared_since(wm);
        // 書き込み記録を savepoint 時点へ戻す（Issue #1945）。`truncate_after` の前に読む。
        let Some(marks) = active.savepoints.write_marks_at(pos).cloned() else {
            return Err(internal_error());
        };
        active.has_writes = marks.has_writes;
        active.written_tables = marks.written_tables;
        active.written_by_tenant = marks.written_by_tenant;
        // `SET CONSTRAINTS` の指定も savepoint 時点へ戻す（`deferred_ever` は戻さない。Issue #4242）。
        active
            .constraint_modes
            .restore_from(&marks.constraint_modes);
        Self::sync_constraint_modes(active);
        // DDL 状態の印も savepoint 時点へ戻す（SQL-80・Issue #3317）。取り消した DROP TABLE が道連れにした
        // 所有 SEQUENCE を commit 後に捨てると採番が重複するため、列も水位まで切り詰める。
        active.ddl.started = marks.ddl_started;
        active.ddl.removed = marks.ddl_removed;
        active.ddl.dropped = marks.ddl_dropped;
        active.ddl.renamed = marks.ddl_renamed;
        active.ddl.column_renamed = marks.ddl_column_renamed;
        active.ddl.column_dropped = marks.ddl_column_dropped;
        active.ddl.recreated = marks.ddl_recreated;
        active.ddl.guarded = marks.ddl_guarded;
        active.ddl.relations_changed = marks.ddl_relations;
        active.ddl.schema_relation_names_changed = marks.ddl_schema_relation_names_changed;
        // 版は戻さず進める（取り消した DDL の後に Parse した準備済み文を現在の版と一致させない。Issue #3551）。
        active.ddl.view_epoch = active.ddl.view_epoch.saturating_add(1);
        active.ddl.evict_sequences.truncate(marks.ddl_evict_len);
        // 取り消した CREATE MATERIALIZED VIEW のジョブも残さない（Issue #3945）。
        active
            .matview_enqueues
            .truncate(marks.ddl_matview_enqueue_len);
        // 変更ログ（表イベント・キー・上限超過）と commit 記録の足跡（要素・DDL 印・上限超過）も savepoint 時点へ
        // 戻す（Issue #3622・#3709）。基底への復元と差分の再適用の後に、成功した場合だけ 1 回行う。
        // 前提: この復元の中（`table_image::apply`）は捕捉つきの書き込み（キーを積む書き込み）をせず、
        // `Dropped` も積まない。積むと、水位の適用がその分のキーを捨てすぎる。
        if let Some(writer) = active.writer.as_deref() {
            crate::storage::change_log::rollback_capture_to(writer, marks.change_log);
            crate::storage::commit_log::rollback_footprint_to(writer, marks.commit_log);
            // 取り消した RESTART の時代を捨てる。残った時代のカーソルは戻さない（Issue #3702）。
            crate::storage::commit_log::rollback_sequence_restarts_to(
                writer,
                marks.ddl_restart_len,
            );
        }
        // 巻き戻した範囲の operation_id を取り消し、同一 Tx 内で再利用できるようにする。
        // 水位は truncate_after の前に読む（Issue #1944）。
        let Some(op_wm) = active.savepoints.op_id_watermark_at(pos) else {
            return Err(internal_error());
        };
        active.seen_operation_ids.truncate_to(op_wm);
        active.savepoints.truncate_after(pos);
        Ok(())
    }

    /// PL/pgSQL の `EXCEPTION` 節つきブロック用の内部 savepoint を積み、その位置を返す
    /// （Issue #2227・SQL-70。`plpgsql_host::CorePlHost::block_savepoint` が呼ぶ）。
    ///
    /// 利用者の `SAVEPOINT` 文と違い、明示・暗黙どちらの `Active` でも受理し（暗黙 Tx の `DO` でも
    /// 使える）、文数・持続時間に計上せず、`queried` も立てない。名前は NUL を含み利用者が書けない
    /// 内部名のため、利用者の `RELEASE`／`ROLLBACK TO` の名前検索には決して一致しない。巻き戻し可否は
    /// 既存の [`Self::probe_savepoint_kind`] が決める（書き込み後なら `Unrestorable`。詳細は
    /// `docs/design/explicit-transaction.md`）。`Active` 以外は呼び出し側の不変条件違反で `XX000`。
    pub(crate) fn pl_savepoint_push(
        &mut self,
        session: &SessionState,
    ) -> Result<usize, SqlSurfaceError> {
        let next_cursor_id = self.next_cursor_id;
        let TxnState::Active(active) = &mut self.state else {
            return Err(internal_error());
        };
        let kind = match Self::probe_savepoint_kind(active) {
            Ok(k) => k,
            Err(e) => {
                self.fail_unrecoverable();
                return Err(e);
            }
        };
        let TxnState::Active(active) = &mut self.state else {
            return Err(internal_error());
        };
        let wm = next_cursor_id;
        let marks = (kind == crate::sql::savepoint::SavepointKind::Restorable)
            .then(|| Self::capture_write_marks(active));
        let op_wm = active.seen_operation_ids.len();
        active
            .savepoints
            .push(PL_INTERNAL_SAVEPOINT_NAME, kind, session, wm, op_wm, marks);
        active.savepoints.top_position().ok_or_else(internal_error)
    }

    /// [`Self::pl_savepoint_push`] が返した位置まで巻き戻す（位置自身は残す。除去は
    /// [`Self::pl_release`]）。巻き戻せない（`Unrestorable`・一時表を使用中）場合は固定文言の
    /// `0A000`、基底欠落等は `XX000` で、いずれも [`Self::fail_for`] で Tx を失敗状態へ倒す
    /// （取り消したつもりの書き込みが `COMMIT` で確定する fail-open を作らない）。
    ///
    /// 不変条件: `restore_savepoint` は開いているテーブルのハンドルがあると panic する。
    /// 「ハンドルが開いている」ならその writer は dirty で、その時点以降に積んだ savepoint は
    /// `Unrestorable` になり、本関数は復元を試みる前に `0A000` で返す。つまり `Restorable` の復元は
    /// 構造上ハンドルを持たない文の境界でだけ起きる。
    pub(crate) fn pl_rollback_to(
        &mut self,
        pos: usize,
        session: &mut SessionState,
    ) -> Result<(), SqlSurfaceError> {
        let result = match &mut self.state {
            TxnState::Active(active) => {
                if active.ddl.started {
                    // DO・PL/pgSQL 内の DDL は対応しない（設計 D6）。内部 savepoint は差分方式の対象外
                    // （SQL-80・Issue #3317）。構造上は dirty のため `Unrestorable` で先に弾かれる保険。
                    Err(SqlSurfaceError::feature_not_supported(
                        "an EXCEPTION block cannot catch errors after DDL in the transaction",
                    ))
                } else if active.savepoints.kind_at(pos)
                    == Some(crate::sql::savepoint::SavepointKind::Unrestorable)
                {
                    Err(SqlSurfaceError::feature_not_supported(
                        "an EXCEPTION block cannot catch errors after the transaction has \
                         written data",
                    ))
                } else if active.temp.is_some() {
                    Err(SqlSurfaceError::feature_not_supported(
                        "an EXCEPTION block cannot catch errors in a transaction that used \
                         temporary tables",
                    ))
                } else {
                    Self::restore_at(active, pos, session)
                }
            }
            _ => Err(internal_error()),
        };
        if let Err(e) = &result {
            self.fail_for(e);
        }
        result
    }

    /// [`Self::pl_savepoint_push`] の savepoint（と、それより新しい内部 savepoint）を取り除く。
    /// 失敗状態へ倒れた後（`FailedRecoverable`）でも内部エントリを残さない（利用者の
    /// `ROLLBACK TO` から見えるスタックを汚さない）。`Restorable` が 1 つも残らなければ基底
    /// savepoint を解放する。`Idle`・`Failed`（`ActiveTxn` が既に無い）では何もしない。
    pub(crate) fn pl_release(&mut self, pos: usize) {
        let active = match &mut self.state {
            TxnState::Active(a) | TxnState::FailedRecoverable(a) => a,
            _ => return,
        };
        active.savepoints.truncate_from(pos);
        if active.origin != TxnOrigin::Explicit && !active.savepoints.has_rollbackable() {
            active.savepoint_base = None;
        }
    }

    /// savepoint 文の共通の状態検査。明示 Tx の `Active` なら `Ok`。
    fn check_savepoint_state(&mut self) -> Result<(), SqlSurfaceError> {
        if self.abort_if_implicit() {
            return Err(SqlSurfaceError::NoActiveSqlTransaction);
        }
        match &self.state {
            TxnState::Active(_) => Ok(()),
            TxnState::Idle => Err(SqlSurfaceError::NoActiveSqlTransaction),
            TxnState::Failed { .. } | TxnState::FailedRecoverable(_) => {
                Err(self.take_failed_error())
            }
        }
    }

    /// 文実行前チェック（`Active` のときのみ意味を持つ）。上限超過・
    /// `operation_id` の同一トランザクション内再利用を検出し、検出時は
    /// トランザクションを `Failed` へ遷移させる。
    pub(crate) fn check_and_register_statement(
        &mut self,
        operation_id: Option<&str>,
    ) -> Result<(), SqlSurfaceError> {
        self.check_statement_limits(operation_id)?;
        if let TxnState::Active(active) = &mut self.state {
            active.queried = true;
        }
        Ok(())
    }

    /// [`Self::check_and_register_statement`] の上限検査と文数の計上（`queried` は立てない）。
    /// `SET TRANSACTION` が「最初の問い合わせ」を消費せずに、文数・持続時間の上限（DoS 対策）だけ
    /// 受けるために分けてある（Issue #1939）。
    fn check_statement_limits(
        &mut self,
        operation_id: Option<&str>,
    ) -> Result<(), SqlSurfaceError> {
        let active = match &mut self.state {
            TxnState::Active(active) => active,
            _ => return Ok(()),
        };
        let over_time = active.started_at.elapsed() > self.limits.max_duration;
        if over_time || active.statements >= self.limits.max_statements {
            // 上限超過は復帰させない（DoS 対策。writer を即時に解放する。Issue #1947）。文数の上限は作り直しと関係が
            // 無いので、書いた表の作り直しを進めるのは時間の上限のときだけ（Issue #4661）。
            let ended = if over_time {
                self.abort_implicit_over_limit()
            } else {
                self.abort_if_implicit()
            };
            if !ended {
                self.expire_explicit(false, over_time);
            }
            return Err(SqlSurfaceError::payload_too_large(LIMIT_EXCEEDED_MESSAGE));
        }
        if let Some(id) = operation_id {
            if !active.seen_operation_ids.insert(id) {
                self.fail();
                return Err(SqlSurfaceError::InvalidTransactionState);
            }
        }
        active.statements = active.statements.saturating_add(1);
        Ok(())
    }

    /// 文単位の FK 検査が読む `SET CONSTRAINTS` の指定の写しを、writer の frame へ置く（Issue #4242）。
    /// 権威は `ActiveTxn::constraint_modes`。writer が無ければ何もしない（取得時に置く）。
    fn sync_constraint_modes(active: &ActiveTxn<'_>) {
        if let Some(w) = active.writer.as_deref() {
            crate::storage::commit_log::set_constraint_modes(w, &active.constraint_modes);
        }
    }

    /// 表の改名（`RENAME TO`）で子表の内部キーが変わったとき、`SET CONSTRAINTS` の個別指定を新しいキーへ移す。
    pub(crate) fn rename_constraint_mode_keys(&mut self, old_key: &str, new_key: &str) {
        if let TxnState::Active(active) = &mut self.state {
            active.constraint_modes.rename_child_key(old_key, new_key);
            Self::sync_constraint_modes(active);
        }
    }

    /// `SET CONSTRAINTS` の文数・持続時間の上限検査（名前解決のカタログ走査より先に呼ぶ。1 文として計上する）。
    pub(crate) fn check_set_constraints_limits(&mut self) -> Result<(), SqlSurfaceError> {
        self.check_statement_limits(None)
    }

    /// `SET CONSTRAINTS` の適用（TABLE-17・TABLE-21、Issue #4242）。`target` は呼び出し元テナントの範囲で
    /// 解決済み（`sql::set_constraints::resolve_target`）。
    ///
    /// - 文数・持続時間の上限だけを計上する。`queried` は立てず、後続の `SET TRANSACTION` を妨げない。
    /// - `IMMEDIATE` への切り替えは、溜まっている違反を**この文の中で**検査する。違反は `23503` で、
    ///   モードは変えない（呼び出し元が `fail_for` で `Failed`／`FailedRecoverable` へ遷移させる）。
    ///   writer が無ければ書き込みも無いので走査せず、writer も取得しない。
    /// - 暗黙トランザクションでも `abort` せずそのまま適用する。
    pub(crate) fn set_constraints(
        &mut self,
        target: &crate::constraint::ConstraintTarget,
        deferred: bool,
    ) -> Result<(), SqlSurfaceError> {
        let TxnState::Active(active) = &mut self.state else {
            return Err(internal_error());
        };
        let next = active.constraint_modes.with_applied(target, deferred);
        if !deferred && active.has_writes {
            if let Some(write_txn) = active.writer.as_deref() {
                enforce_deferred_in_dirty_tables(
                    active.storage,
                    write_txn,
                    &active.written_tables,
                    &active.written_by_tenant,
                    &active.ddl,
                    &crate::constraint::DeferredScope::NowImmediate(&next),
                    "set constraints",
                )?;
            }
        }
        active.constraint_modes = next;
        Self::sync_constraint_modes(active);
        Ok(())
    }

    /// `SET TRANSACTION <モード>`（Issue #1939。SQL-38 (7)(a) のポインタ先が契約）。`core.rs` の
    /// 実行分岐が呼ぶ。明示トランザクションの最初の問い合わせの前だけ受理する。
    ///
    /// - `Idle`・暗黙トランザクションは `25P01`（PG の警告ではなく拒否。NoticeResponse の送出経路が
    ///   無いための fail-closed。暗黙は abort して `Idle` へ戻る）。状態・既定は変えない。
    /// - 最初の問い合わせより後は `25001`（`Failed` へ遷移）。
    /// - `Failed` は元のエラー（`25P02` 等）。
    /// - `READ ONLY` から `READ WRITE` への変更は、まだ何も読んでいない（`queried` が偽・読み取り集合が
    ///   空・writer 未取得）ことを条件に、`40001` 判定用の登録済みスナップショットで開き直す。
    ///   開き直さずにモードだけ変えると直列化の検査を素通りするため必須。失敗は `XX000`（`Failed`）。
    pub fn set_transaction_modes(
        &mut self,
        access_mode: Option<TxnAccessMode>,
        isolation_level: Option<RequestedIsolationLevel>,
    ) -> Result<(), SqlSurfaceError> {
        if self.abort_if_implicit() {
            return Err(SqlSurfaceError::NoActiveSqlTransaction);
        }
        match &self.state {
            TxnState::Idle => return Err(SqlSurfaceError::NoActiveSqlTransaction),
            TxnState::Failed { .. } | TxnState::FailedRecoverable(_) => {
                return Err(self.take_failed_error())
            }
            TxnState::Active(active) if active.queried => {
                self.fail();
                return Err(SqlSurfaceError::SetTransactionAfterQuery);
            }
            TxnState::Active(_) => {}
        }
        self.check_statement_limits(None)?;
        // 読み取りレプリカでは READ WRITE への変更を `25006` で拒否する（`Failed` へ遷移。fail-closed）。
        let replica_rw = access_mode == Some(TxnAccessMode::ReadWrite)
            && matches!(&self.state, TxnState::Active(a) if a.storage.is_read_replica());
        if replica_rw {
            self.fail();
            return Err(SqlSurfaceError::ReadOnlySqlTransaction);
        }
        let mut reopen_failed = false;
        if let TxnState::Active(active) = &mut self.state {
            if let Some(mode) = access_mode {
                if mode != active.access_mode {
                    if mode == TxnAccessMode::ReadWrite {
                        reopen_failed = !(Self::snapshot_is_replaceable(active)
                            && Self::reopen_snapshot(active, mode).is_ok());
                    } else {
                        active.registration = None;
                    }
                    if !reopen_failed {
                        active.access_mode = mode;
                    }
                }
            }
            if !reopen_failed {
                if let Some(level) = isolation_level {
                    active.isolation_level = Some(level);
                }
            }
        }
        if reopen_failed {
            self.fail_unrecoverable();
            return Err(internal_error());
        }
        Ok(())
    }

    /// 読み取りの起点を後ろへ動かしてよい状態か（writer・読み取り集合・書き込み・一時表がいずれも無い）。
    fn snapshot_is_replaceable(active: &ActiveTxn<'_>) -> bool {
        active.writer.is_none()
            && active.temp.is_none()
            && active.read_set.is_empty()
            && !active.has_writes
    }

    /// 読み取りスナップショットを最新の確定状態で開き直す。`mode` が `ReadWrite` なら `40001` 判定用の
    /// 登録も差し替え、`ReadOnly` は登録を持たない（[`Self::begin_with_origin`] と同じ組）。
    fn reopen_snapshot(
        active: &mut ActiveTxn<'_>,
        mode: TxnAccessMode,
    ) -> Result<(), SqlSurfaceError> {
        let (snap, reg) = match mode {
            TxnAccessMode::ReadOnly => (open_read_snapshot(active.storage)?, None),
            TxnAccessMode::ReadWrite => active
                .storage
                .open_registered_snapshot()
                .map_err(|_| internal_error())?,
        };
        active.snapshot_generation = reg.as_ref().map_or(0, |r| r.snapshot_generation());
        active.read_snapshot = snap;
        active.registration = reg;
        Ok(())
    }

    /// アドバイザリロックを取得した直後に `core.rs` が呼ぶ（Issue #4531）。READ COMMITTED 相当の Tx が
    /// まだ何にも依存していなければ、待っている間の commit が後続の文から読めるように起点を開き直す。
    /// REPEATABLE READ 以上は PostgreSQL 17 と同じく開き直さない。条件に当たらない Tx はそのまま
    /// （差は `docs/design/advisory-lock.md` の D8）。開き直しの失敗は復帰不可の `XX000`。
    pub(crate) fn refresh_snapshot_after_advisory_lock(&mut self) -> Result<(), SqlSurfaceError> {
        let TxnState::Active(active) = &mut self.state else {
            return Ok(());
        };
        let fixed = matches!(
            active.isolation_level,
            Some(RequestedIsolationLevel::RepeatableRead | RequestedIsolationLevel::Serializable)
        );
        // 暗黙 Tx は登録（`40001` の判定の起点）を持たないまま開き直す（Issue #4675）。
        if active.per_statement_snapshot {
            return self.refresh_statement_snapshot();
        }
        if fixed || !Self::snapshot_is_replaceable(active) {
            return Ok(());
        }
        let mode = active.access_mode;
        if let Err(e) = Self::reopen_snapshot(active, mode) {
            self.fail_unrecoverable();
            return Err(e);
        }
        Ok(())
    }

    /// 表を書かない永続状態の書き込み（`setval` の採番状態行。TABLE-24・Issue #1691）を記録する。
    /// `has_writes` だけを立てる（立てないと COMMIT が書き込み txn を破棄して永続化が落ちる）。
    /// `written_tables`・`written_by_tenant` には偽の名前を入れない（遅延 FK 検査の対象は増えない）。
    pub(crate) fn mark_sequence_written(&mut self) {
        if let TxnState::Active(active) = &mut self.state {
            active.has_writes = true;
        }
    }

    /// 共有 write txn へ UDF カタログを書いたこと（`CREATE [OR REPLACE] FUNCTION`・`DROP FUNCTION`・
    /// `DROP SCHEMA ... CASCADE`。Issue #2882）を記録する。関数行を書く経路は、この直後に
    /// `EngineCore::reload_udfs_after_function_written` でレジストリを入れ直すこと。`has_writes` を立て（立てないと COMMIT が書き込み txn を
    /// 破棄してカタログの書き込みが落ちる）、commit 成功後に世代を進める scope を覚える。表は書かない
    /// ため `written_tables`・`written_by_tenant` には入れない（遅延 FK 検査の対象は増えない）。
    pub(crate) fn mark_function_written(&mut self, tenant_id: &str) {
        if let TxnState::Active(active) = &mut self.state {
            active.has_writes = true;
            active.function_scopes.insert(tenant_id.to_string());
            // 関数の版: 見え方の版を進める（`ddl.started` が立つ Tx の準備済み文は版の食い違いで再 Parse へ乗る）。
            active.ddl.view_epoch = active.ddl.view_epoch.saturating_add(1);
        }
    }

    /// 表・索引の DDL を共有 write txn へ積み始めることを記録する（SQL-80・Issue #3313）。writer を取った後、
    /// DDL 本体を実行する**前**に呼ぶ（本体が途中で失敗しても印を残す。取り消せるのは `ROLLBACK TO` だけ）。
    /// `has_writes` も立てる（立てないと COMMIT が書き込み txn を破棄してカタログの書き込みが落ちる）。
    ///
    /// 戻り値は印を立てる前の状態（[`Self::restore_ddl_started`] へ渡す）。本体が「何も変えない成功」
    /// （`IF EXISTS` / `IF NOT EXISTS` の no-op）だったときに印を巻き戻すために使う。
    pub(crate) fn mark_ddl_started(&mut self) -> DdlMarkSnapshot {
        self.mark_ddl_started_inner(true)
    }

    /// [`Self::mark_ddl_started`] の本体。`relations` は表・索引の DDL（関係の集合を変えうる）か。
    fn mark_ddl_started_inner(&mut self, relations: bool) -> DdlMarkSnapshot {
        if let TxnState::Active(active) = &mut self.state {
            let snap = DdlMarkSnapshot {
                has_writes: active.has_writes,
                started: active.ddl.started,
                guarded: active.ddl.guarded,
                relations_changed: active.ddl.relations_changed,
            };
            active.has_writes = true;
            active.ddl.started = true;
            active.ddl.relations_changed |= relations;
            active.ddl.view_epoch = active.ddl.view_epoch.saturating_add(1);
            snap
        } else {
            DdlMarkSnapshot::default()
        }
    }

    /// [`Self::mark_ddl_started`] の印を巻き戻す。DDL 本体がカタログを変えずに成功した場合だけ呼ぶ
    /// （no-op の DDL で後続文の拒否・savepoint の復元不能を起こさない。失敗時は巻き戻さない）。
    pub(crate) fn restore_ddl_started(&mut self, snap: DdlMarkSnapshot) {
        if let TxnState::Active(active) = &mut self.state {
            active.has_writes = snap.has_writes;
            active.ddl.started = snap.started;
            active.ddl.guarded = snap.guarded;
            active.ddl.relations_changed = snap.relations_changed;
            // 印を戻しても版は戻さない（準備済み文の版と一致させない。Issue #3551）。
            active.ddl.view_epoch = active.ddl.view_epoch.saturating_add(1);
        }
    }

    /// この Tx が関数の DDL（作成・置換・削除）を積み済みか。`ROLLBACK TO` では戻さないため、取り消した後も
    /// `true` のまま残りうる（安全側。SQL-80・Issue #3316）。`Active` 以外では `false`。
    pub(crate) fn has_function_ddl(&self) -> bool {
        matches!(&self.state, TxnState::Active(a) if !a.function_scopes.is_empty())
    }

    /// この Tx が表・索引の DDL を積み済みか（[`TxnDdlState::relations_changed`]）。`Active` 以外では `false`。
    /// 本種別の DDL が、確定済みカタログで SCHEMA 配下の内部キーへ解決された対象に当たるかの判定に使う。
    pub(crate) fn has_relation_ddl(&self) -> bool {
        matches!(&self.state, TxnState::Active(a) if a.ddl.relations_changed)
    }

    /// 権限・ポリシー・ロール・トリガ等の DDL を積み始めることを記録する（SQL-80・Issue #3316）。
    /// `started` に加えて `kind` の `guarded` を立てる（`relations_changed` は立てない）。戻り値の扱いは
    /// `mark_ddl_started` と同じ（no-op の成功は [`Self::restore_ddl_started`] で `guarded` ごと巻き戻る）。
    pub(crate) fn mark_ddl_guarded(&mut self, kind: GuardedKind) -> DdlMarkSnapshot {
        let snap = self.mark_ddl_started_inner(false);
        if let TxnState::Active(active) = &mut self.state {
            active.ddl.guarded.insert(kind);
        }
        snap
    }

    /// 立っている guarded の印の集合（[`TxnDdlState::guarded`]）。`Active` 以外では空。
    pub(crate) fn guarded_marks(&self) -> GuardedMarks {
        match &self.state {
            TxnState::Active(a) => a.ddl.guarded,
            _ => GuardedMarks::default(),
        }
    }

    /// この Tx が権限・ポリシー等の DDL を積み済みか（印が 1 種別でも立っているか）。`Active` 以外では `false`。
    pub(crate) fn has_guarded_ddl(&self) -> bool {
        !self.guarded_marks().is_empty()
    }

    /// 印の和が結線単位の和に収まるとき、その能力を返す（それ以外は `None`＝fail-closed）。
    /// - 該当しない: 印が空・どの単位にも入らない種別を含む・混在で除外する状態
    ///   （`removed`・SCHEMA の改名／削除／要素つき作成・SCHEMA 配下の作成／DROP・追加後の作成）を積んでいる。
    /// - `Policy` だけの和は従来どおり、他の DDL を積んでいても結線する（ポリシーの適用点が write txn を読むため）。
    /// - 許可リストと読み取り元の述語はこの判定を共有する。片方だけ緩めない。
    pub(crate) fn guarded_wiring(&self) -> Option<GuardedWiring> {
        let marks = self.guarded_marks();
        if marks.is_empty() || !matches!(&self.state, TxnState::Active(_)) {
            return None;
        }
        let mut units = 0u8;
        let mut covered = GuardedMarks::default();
        for (i, u) in GUARDED_UNITS.iter().enumerate() {
            if marks.intersects(u.kinds()) {
                units |= 1 << i;
                covered = covered.union(u.kinds());
            }
        }
        if !marks.is_subset_of(covered) {
            return None;
        }
        let open = self.ddl_guarded_mixable();
        let policy_only = marks.within(GuardedUnit::Policy.kinds());
        (open || policy_only).then(|| GuardedWiring {
            units,
            clean: self.ddl_guarded_clean(),
            open,
        })
    }

    /// 印が空、または結線の混在として開いてよい Tx か（読み取り元を write txn へそろえる述語の共通部分）。
    pub(crate) fn guarded_marks_open(&self) -> bool {
        !self.has_guarded_ddl() || self.guarded_wiring().is_some_and(GuardedWiring::is_open)
    }

    /// 積んだ DDL が SCHEMA の USAGE の `GRANT`／`REVOKE` だけの Tx か（Issue #4039）。
    pub(crate) fn ddl_schema_usage_only(&self) -> bool {
        self.guarded_wiring()
            .is_some_and(|w| w.is_clean() && w.is_only(GuardedUnit::SchemaUsage))
    }

    /// 積んだ DDL が権限・ロール・所有者の 1 つ以上だけの Tx か（Issue #4151・#4154）。
    #[cfg(test)]
    pub(crate) fn ddl_acl_catalog_only(&self) -> bool {
        self.guarded_wiring()
            .is_some_and(|w| w.is_clean() && w.is_only(GuardedUnit::AclCatalog))
    }

    /// 積んだ DDL がトリガ（`CREATE`／`DROP TRIGGER`）だけの Tx か（Issue #4153）。
    #[cfg(test)]
    pub(crate) fn ddl_trigger_only(&self) -> bool {
        self.guarded_wiring()
            .is_some_and(|w| w.is_clean() && w.is_only(GuardedUnit::Trigger))
    }

    /// 解決器・`search_path`・ACL・COPY の宛先の読み取り元を共有 write txn へそろえてよい Tx か。
    /// 読み取り元の選択点はすべてこの述語を使う。
    pub(crate) fn ddl_acl_writer_wired(&self) -> bool {
        self.guarded_wiring()
            .is_some_and(|w| w.is_open() && w.acl_reads_writer())
    }

    /// 混在で write txn へそろえられない状態（`removed`・SCHEMA の改名／削除／要素つき作成・
    /// SCHEMA 配下の作成／DROP・追加後の作成）を積んでいない `Active` の Tx か。
    fn ddl_guarded_mixable(&self) -> bool {
        matches!(&self.state, TxnState::Active(_))
            && !self.ddl_removed()
            && !self.ddl_schema_reshaped()
            && !self.ddl_schema_relations_created()
            && !self.ddl_schema_types_created()
            && !self.ddl_schema_added_then_populated()
    }

    /// `Active` で、印の種別以外の DDL（関係・SCHEMA・型・関数・改名・DROP）を積んでいない Tx か。
    fn ddl_guarded_clean(&self) -> bool {
        matches!(&self.state, TxnState::Active(_))
            && !self.has_relation_ddl()
            && !self.ddl_schema_changed()
            && !self.ddl_removed()
            && !self.ddl_dropped()
            && !self.ddl_renamed()
            && !self.ddl_column_renamed()
            && !self.ddl_column_dropped()
            && !self.ddl_recreated()
            && !self.ddl_schema_relations_created()
            && !self.ddl_schema_types_created()
            && !self.ddl_schema_added_then_populated()
            && !self.has_function_ddl()
    }

    /// DDL 本体の成功を記録する（[`Self::mark_ddl_started`] の後に呼ぶ）。`removed` は後続の参照を
    /// 結線していない形の DDL を積んだこと、`evict_sequences` は commit 成功後に採番器から捨てる SEQUENCE の内部 ID
    /// （[`TxnDdlState::evict_sequences`]）。
    pub(crate) fn mark_ddl_done(&mut self, removed: bool, evict_sequences: Vec<u64>) {
        if let TxnState::Active(active) = &mut self.state {
            active.ddl.removed |= removed;
            active.ddl.evict_sequences.extend(evict_sequences);
        }
    }

    /// COMMIT の成功後にだけ `name` の実体化ジョブを積むよう保留する（Issue #3945）。`Active` 以外では何もしない。
    /// `core/txn_matview_ddl.rs` の CREATE MATERIALIZED VIEW の入口が、他文脈へ印を立てたときだけ呼ぶ。
    pub(crate) fn defer_matview_enqueue(
        &mut self,
        sink: &'e dyn PostCommitMaterialization,
        name: &str,
        lineage: crate::catalog::materialized::lineage::MatviewLineage,
    ) {
        if let TxnState::Active(active) = &mut self.state {
            active.matview_enqueues.push(PendingMatviewEnqueue {
                sink,
                name: name.to_string(),
                lineage,
            });
        }
    }

    /// 表・索引・ビューの DROP のうち、後続の参照を結線済みの形を記録する（[`TxnDdlState::dropped`]。Issue #3549・#3720）。
    pub(crate) fn mark_ddl_dropped(&mut self) {
        if let TxnState::Active(active) = &mut self.state {
            active.ddl.dropped = true;
        }
    }

    /// この Tx が結線済みの形で表・索引・ビューを DROP 済みか（[`TxnDdlState::dropped`]）。`Active` 以外では `false`。
    pub(crate) fn ddl_dropped(&self) -> bool {
        matches!(&self.state, TxnState::Active(a) if a.ddl.dropped)
    }

    /// 結線済みの `RENAME TO` を記録する（[`TxnDdlState::renamed`]。`dropped` も同時に立てる。Issue #3782）。
    pub(crate) fn mark_ddl_renamed(&mut self) {
        if let TxnState::Active(active) = &mut self.state {
            active.ddl.renamed = true;
            active.ddl.dropped = true;
        }
    }

    /// この Tx が結線済みの `RENAME TO` を積んだか（[`TxnDdlState::renamed`]）。`Active` 以外では `false`。
    pub(crate) fn ddl_renamed(&self) -> bool {
        matches!(&self.state, TxnState::Active(a) if a.ddl.renamed)
    }

    /// 結線済みの `RENAME COLUMN` を記録する（[`TxnDdlState::column_renamed`]。Issue #3783）。
    pub(crate) fn mark_ddl_column_renamed(&mut self) {
        if let TxnState::Active(active) = &mut self.state {
            active.ddl.column_renamed = true;
        }
    }

    /// この Tx が結線済みの `RENAME COLUMN` を積んだか。`Active` 以外では `false`。
    pub(crate) fn ddl_column_renamed(&self) -> bool {
        matches!(&self.state, TxnState::Active(a) if a.ddl.column_renamed)
    }

    /// 結線済みの `DROP COLUMN` を記録する（[`TxnDdlState::column_dropped`]。Issue #4208）。
    pub(crate) fn mark_ddl_column_dropped(&mut self) {
        if let TxnState::Active(active) = &mut self.state {
            active.ddl.column_dropped = true;
        }
    }

    /// この Tx が結線済みの `DROP COLUMN` を積んだか。`Active` 以外では `false`。
    pub(crate) fn ddl_column_dropped(&self) -> bool {
        matches!(&self.state, TxnState::Active(a) if a.ddl.column_dropped)
    }

    /// 結線済みの作り直しを記録する（[`TxnDdlState::recreated`]。Issue #3784）。
    pub(crate) fn mark_ddl_recreated(&mut self) {
        if let TxnState::Active(active) = &mut self.state {
            active.ddl.recreated = true;
        }
    }

    /// この Tx が結線済みの作り直しを積んだか。`Active` 以外では `false`。
    pub(crate) fn ddl_recreated(&self) -> bool {
        matches!(&self.state, TxnState::Active(a) if a.ddl.recreated)
    }

    /// この Tx が表・索引の DDL を積み始めているか（SQL-80・Issue #3313）。`core.rs` の DDL 後の許可リストの
    /// ゲートと INSERT のスキーマの読み取り源の切り替えが使う。`Active` 以外では `false`。
    pub(crate) fn has_ddl(&self) -> bool {
        matches!(&self.state, TxnState::Active(a) if a.ddl.started)
    }

    /// この Tx の表・索引の見え方の版（Issue #3551）。DDL を積んでいる間（[`Self::has_ddl`]）だけ `Some`。
    /// `None` は確定済みカタログ（または `BEGIN` 時点）と同じ見え方を表す。拡張クエリの準備済み文が Parse の時点で
    /// 刻み、Bind・Execute が現在の版と照合する。
    pub(crate) fn catalog_view(&self) -> Option<TxnCatalogView> {
        match &self.state {
            TxnState::Active(a) if a.ddl.started => Some(TxnCatalogView {
                instance_id: self.instance_id,
                generation: self.generation,
                epoch: a.ddl.view_epoch,
            }),
            _ => None,
        }
    }

    /// 空の SCHEMA を足した印を立てる（[`TxnDdlState::schema_added`]。Issue #3726）。
    pub(crate) fn mark_schema_added(&mut self) {
        if let TxnState::Active(active) = &mut self.state {
            active.ddl.schema_added = true;
        }
    }

    /// SCHEMA の削除・改名・要素つき作成の印を立てる（[`TxnDdlState::schema_reshaped`]。Issue #3726）。
    pub(crate) fn mark_schema_reshaped(&mut self) {
        if let TxnState::Active(active) = &mut self.state {
            active.ddl.schema_reshaped = true;
        }
    }

    /// 空の SCHEMA を足したか（[`TxnDdlState::schema_added`]）。`Active` 以外では `false`。
    pub(crate) fn ddl_schema_added(&self) -> bool {
        matches!(&self.state, TxnState::Active(a) if a.ddl.schema_added)
    }

    /// 空の SCHEMA を `RESTRICT` で消した印を立てる（[`TxnDdlState::schema_dropped_empty`]）。
    pub(crate) fn mark_schema_dropped_empty(&mut self) {
        if let TxnState::Active(active) = &mut self.state {
            active.ddl.schema_dropped_empty = true;
        }
    }

    /// 空の SCHEMA を消したか。`Active` 以外では `false`。
    pub(crate) fn ddl_schema_dropped_empty(&self) -> bool {
        matches!(&self.state, TxnState::Active(a) if a.ddl.schema_dropped_empty)
    }

    /// SCHEMA の集合が、空の SCHEMA の追加・削除だけで変わった Tx か（`schema_reshaped`・名前を消す DDL を伴わない）。
    /// 共有 write txn を修飾名の解決へ公開してよいのはこの形だけ（それ以外は許可ゲートが固定の `0A000` で閉じる文脈のため、
    /// 解決で別の SQLSTATE を返さない）。
    pub(crate) fn ddl_schema_empty_changes_only(&self) -> bool {
        self.ddl_schema_changed()
            && !self.ddl_schema_reshaped()
            && self.guarded_marks_open()
            && !self.ddl_removed()
            && !self.ddl_renamed()
            && !self.ddl_column_renamed()
            && !self.ddl_column_dropped()
            && !self.ddl_recreated()
    }

    /// SCHEMA を削除・改名・要素つきで作った Tx のうち、CTAS・`ALTER TABLE`・SCHEMA 配下の `CREATE OR REPLACE VIEW` を
    /// 共有 write txn で解決してよい状態か（Issue #4339）。
    /// 名前を消す DDL（`removed`）・改名・列の削除・作り直し・guarded を伴う Tx は `false`。
    pub(crate) fn ddl_reshaped_resolution_open(&self) -> bool {
        self.ddl_schema_reshaped()
            && !self.has_guarded_ddl()
            && !self.ddl_removed()
            && !self.ddl_renamed()
            && !self.ddl_column_renamed()
            && !self.ddl_column_dropped()
            && !self.ddl_recreated()
    }

    /// SCHEMA を削除・改名したか、要素つきで作ったか（[`TxnDdlState::schema_reshaped`]）。`Active` 以外では `false`。
    pub(crate) fn ddl_schema_reshaped(&self) -> bool {
        matches!(&self.state, TxnState::Active(a) if a.ddl.schema_reshaped)
    }

    /// この Tx が SCHEMA の DDL を積んだか。2 つの印（`schema_added`・`schema_reshaped`）の和（Issue #3315・#3726）。
    /// 読み手がどちらを見るかは `docs/design/explicit-transaction.md` の「#3726 の実装記録」の表に従い、
    /// 現状はすべて和を見る。
    pub(crate) fn ddl_schema_changed(&self) -> bool {
        self.ddl_schema_added() || self.ddl_schema_reshaped() || self.ddl_schema_dropped_empty()
    }

    /// 追加した SCHEMA の配下へ作成した印を立てる（[`TxnDdlState::schema_added_then_populated`]。Issue #3749）。
    pub(crate) fn mark_schema_added_then_populated(&mut self) {
        if let TxnState::Active(active) = &mut self.state {
            active.ddl.schema_added_then_populated = true;
        }
    }

    /// 追加した SCHEMA の配下へ作成したか（[`TxnDdlState::schema_added_then_populated`]）。`Active` 以外では `false`。
    pub(crate) fn ddl_schema_added_then_populated(&self) -> bool {
        matches!(&self.state, TxnState::Active(a) if a.ddl.schema_added_then_populated)
    }

    /// SCHEMA 配下の関係を作った印を立てる（[`TxnDdlState::schema_relations_created`]。Issue #3607）。
    pub(crate) fn mark_schema_relation_created(&mut self) {
        if let TxnState::Active(active) = &mut self.state {
            active.ddl.schema_relations_created = true;
        }
    }

    /// この Tx が SCHEMA 配下の関係を作ったか（[`TxnDdlState::schema_relations_created`]）。`Active` 以外では `false`。
    pub(crate) fn ddl_schema_relations_created(&self) -> bool {
        matches!(&self.state, TxnState::Active(a) if a.ddl.schema_relations_created)
    }

    /// SCHEMA 配下の関係の名前を消した・変えた印を立てる（[`TxnDdlState::schema_relation_names_changed`]）。
    pub(crate) fn mark_schema_relation_names_changed(&mut self) {
        if let TxnState::Active(active) = &mut self.state {
            active.ddl.schema_relation_names_changed = true;
        }
    }

    /// この Tx が SCHEMA 配下の関係の名前を消した・変えたか（[`TxnDdlState::schema_relation_names_changed`]）。`Active` 以外では `false`。
    pub(crate) fn ddl_schema_relation_names_changed(&self) -> bool {
        matches!(&self.state, TxnState::Active(a) if a.ddl.schema_relation_names_changed)
    }

    /// SCHEMA 配下の ENUM 型を作った印を立てる（[`TxnDdlState::schema_types_created`]。Issue #3609）。
    pub(crate) fn mark_schema_type_created(&mut self) {
        if let TxnState::Active(active) = &mut self.state {
            active.ddl.schema_types_created = true;
        }
    }

    /// この Tx が SCHEMA 配下の ENUM 型を作ったか（[`TxnDdlState::schema_types_created`]）。`Active` 以外では `false`。
    pub(crate) fn ddl_schema_types_created(&self) -> bool {
        matches!(&self.state, TxnState::Active(a) if a.ddl.schema_types_created)
    }

    /// この Tx が後続の参照を結線していない形の DDL を積んだか（[`TxnDdlState::removed`]）。`Active` 以外では `false`。
    /// ACL を write txn で引く結線済みの印（[`Self::ddl_acl_writer_marks`]）と関数 DDL が同居した Tx も真にする（Issue #4208）。
    /// ACL の読み取り元の切り替え（`renamed_acl_writer`）は関数 DDL と同居すると `None`（確定済みカタログ）を返し、旧オブジェクト・
    /// 旧列の ACL が新しいものへ効くため、この組は後続の非 DDL 文を固定文言の `0A000` で閉じる。関数 DDL は `ROLLBACK TO` で
    /// 戻らず、印と関数 DDL のどちらが先でも真になる（安全側）。
    pub(crate) fn ddl_removed(&self) -> bool {
        matches!(&self.state, TxnState::Active(a) if a.ddl.removed)
    }

    /// ACL を write txn で引く結線済みの印（`RENAME TO`・`RENAME COLUMN`・`DROP COLUMN`・作り直し）のどれかが立っているか。
    /// `renamed_acl_writer` の受理条件・関数 DDL と同居したときに閉じる条件・[`Self::ddl_removed`] が同じ式を使う（1 か所）。
    pub(crate) fn ddl_acl_writer_marks(&self) -> bool {
        self.ddl_renamed()
            || self.ddl_column_renamed()
            || self.ddl_column_dropped()
            || self.ddl_recreated()
    }

    /// 対象テーブルへの書き込みを記録する（読み取りの `written_tables` 判定用に
    /// 加え、`tenant_id` を伴う `written_by_tenant` へも記録する。TABLE-17・
    /// TASK-205、Issue #1077。COMMIT 時の遅延 `FOREIGN KEY` 検査の走査範囲は
    /// この記録だけから導出するため、呼び出し元（`core.rs` の INSERT・
    /// TRUNCATE）は書き込みのたびに必ず呼ぶこと——省くと fail-open になる）。
    pub(crate) fn mark_written(&mut self, tenant_id: &str, table: &str) {
        if let TxnState::Active(active) = &mut self.state {
            active.written_tables.insert(table.to_string());
            active
                .written_by_tenant
                .insert((tenant_id.to_string(), table.to_string()));
            active.has_writes = true;
        }
    }

    /// `table` の内容が同一トランザクション内で変わっている（dirty）かどうか
    /// （`sql::relation::ensure_relations_not_written` が使う）。文が直接書き込んだ
    /// テーブルに加え、参照アクションの連鎖で書き換わった子テーブルも含む
    /// （[`Self::dirty_tables`]。連鎖先を取りこぼすと、確定済みスナップショットの
    /// 古い内容を黙って返してしまう）。dirty 集合の取得に失敗した場合は
    /// fail-closed に「dirty」として扱う。
    pub(crate) fn table_already_written(&self, table: &str) -> bool {
        match &self.state {
            TxnState::Active(_) => self
                .dirty_tables()
                .map_or(true, |dirty| dirty.contains(table)),
            _ => false,
        }
    }

    /// このトランザクションで内容が変わりうるテーブル名の集合（Issue #1179）。
    /// 文が直接書き込んだテーブル（`mark_written`）と、テーブル世代が確定済み
    /// スナップショットから変化したテーブル（参照アクションの連鎖で書き込まれた
    /// 子テーブルを含む）の和。読み取りの経路選択（未 commit 変更を読む必要が
    /// あるか）と COMMIT 時の遅延 FK 検査対象の決定に使う。`Active` 以外では空。
    /// 世代の読み取りに失敗した場合は fail-closed に `Err`（呼び出し元は文を
    /// 失敗させる）。書き込みが 1 件も無い間（`has_writes == false`）は世代の
    /// 走査を省き空集合を返す（連鎖書き込みは直接の書き込みが起点のため
    /// 取りこぼさない）。
    pub(crate) fn dirty_tables(&self) -> Result<HashSet<String>, SqlSurfaceError> {
        match &self.state {
            TxnState::Active(active) if !active.has_writes => Ok(HashSet::new()),
            // writer 未取得で書き込み記録がある状態は不変条件違反。`Ok(empty)` にせず `Err` を返し、
            // 呼び出し元（`table_already_written` 等）が fail-closed に dirty とみなす。
            TxnState::Active(active) => match active.writer.as_deref() {
                Some(w) => collect_dirty_tables(active.storage, w, &active.written_tables),
                None => Err(internal_error()),
            },
            _ => Ok(HashSet::new()),
        }
    }

    /// 一時側の書き込みトランザクションが未開始なら開く（`Active` のときのみ。TABLE-44・
    /// Issue #1684）。一時表の最初の文（読み取りを含む。自分の書き込みを読めるようにするため）で
    /// 呼ぶ。一時 DB の単一ライタを既に保持している場合は待たずに `55P03`（再入しない）。
    pub(crate) fn ensure_temp_txn(
        &mut self,
        store: &std::sync::Arc<crate::sql::temp_rows::TempRowStore>,
    ) -> Result<(), SqlSurfaceError> {
        let TxnState::Active(active) = &mut self.state else {
            return Err(internal_error());
        };
        if active.temp.is_none() {
            let txn = store.begin_write()?;
            // 明示 Tx では巻き戻し先の基底 savepoint を、テーブルを開く前のここで取る
            // （Issue #2879。redb は dirty な writer からは作れない）。暗黙 Tx は `SAVEPOINT` を
            // 受理しないため取らない（一時ストアのページ解放を遅らせない）。
            let base = if active.origin == TxnOrigin::Explicit {
                Some(txn.ephemeral_savepoint().map_err(|_| internal_error())?)
            } else {
                None
            };
            active.temp = Some(TempTxn {
                txn,
                base,
                store: std::sync::Arc::clone(store),
            });
        }
        Ok(())
    }

    /// 開いている一時側の書き込みトランザクション（無ければ `None`）。
    pub(crate) fn temp_write_txn(&self) -> Option<&crate::storage::GatedWriteTxn> {
        match &self.state {
            TxnState::Active(active) => active.temp.as_ref().map(|t| &t.txn),
            _ => None,
        }
    }

    /// 現在保持している共有 `redb::WriteTransaction`（`Active` かつ writer 取得済みの
    /// ときのみ `Some`）。書き込み系の実行本体が [`crate::tenant::WriteTarget::InTxn`]
    /// を構築するために使う。
    pub(crate) fn write_txn(&self) -> Option<&redb::WriteTransaction> {
        match &self.state {
            TxnState::Active(active) => active.writer.as_deref(),
            _ => None,
        }
    }

    /// ロールの実在確認が読む write txn。この Tx がロールの定義を変えたとき（`ROLLBACK TO` で戻る印）だけ `Some`。
    /// それ以外は確定済みを読む（write txn で表を開くと変更ありになり、以後の `SAVEPOINT` へ戻れない）。
    pub(crate) fn role_catalog_writer(&self) -> Option<&redb::WriteTransaction> {
        match &self.state {
            TxnState::Active(a) if a.ddl.guarded.contains(GuardedKind::Role) => a.writer.as_deref(),
            _ => None,
        }
    }

    /// writer が未取得なら取得する（Issue #2400。明示 Tx の最初の書き込み文の入口）。
    /// `core.rs` の各書き込み経路が `write_txn()` を取る直前に呼ぶ。取得済みなら何もしない
    /// （冪等。2 文目以降や PL/pgSQL 本体の入れ子の書き込みで再取得しない）。
    ///
    /// - 待機上限超過は `55P03`。呼び出し側は既存契約どおり `fail()` で `Failed` へ遷移させる。
    ///   取得前は何も書いていないので副作用は無い。
    /// - `Idle`／`Failed` は呼び出し側の不変条件違反として `XX000`（fail-closed）。
    /// - READ ONLY は `25006`（Issue #1934）。`core.rs` の許可リストが取りこぼした書き込み経路の保険で、
    ///   writer を取らないので行・カタログ・台帳へ副作用は無い。
    /// - gate 取得後、permit を保持したまま読み取り集合と後続 commit の書き込みを突き合わせ、
    ///   衝突なら `40001`（#2405。[`Self::ensure_writer_with`]）。`ctx` は書き込み文を実行する
    ///   接続の `PolicyContext` で、可視性の判定に使う。
    pub(crate) fn ensure_writer(
        &mut self,
        ctx: &crate::policy::PolicyContext,
    ) -> Result<(), SqlSurfaceError> {
        self.ensure_writer_with(ctx, false)
    }

    /// [`Self::ensure_writer`] の `nowait` 指定版（`LOCK TABLE ... NOWAIT`・Issue #1958 の入口）。
    /// `nowait` なら待機せず即時に取得を試み、失敗は `55P03`。取得済みならゲートに触れず `Ok`
    /// （同一スレッドでの permit 再取得は必ず `55P03` になるためこの短絡は必須）。
    /// 取得経路を 1 本に保つため、`40001` 判定もここで行う（#2405）。
    ///
    /// 判定は行・台帳・カタログ・世代へ何も書く前に、permit を保持したまま行う。読み取り集合が
    /// 空なら判定しない。`G_s` と取得時点の世代の間の commit 記録が得られない（記録なし・
    /// 床より古い・欠け・汚染）場合と、世代の読み取り失敗（`XX000`）は拒否側に倒す。
    /// 衝突なら `ActiveTxn` を drop（write txn の abort → permit 解放）して `Failed` へ遷移する。
    pub(crate) fn ensure_writer_with(
        &mut self,
        ctx: &crate::policy::PolicyContext,
        nowait: bool,
    ) -> Result<(), SqlSurfaceError> {
        self.acquire_writer(
            ctx,
            if nowait {
                WriterAcquire::NoWait
            } else {
                WriterAcquire::Wait
            },
        )
        .map(|_| ())
    }

    /// [`Self::ensure_writer_with`] の `SKIP LOCKED` 版（明示 Tx の `SELECT ... FOR UPDATE SKIP LOCKED`・
    /// Issue #2231 の入口）。取得結果を `Ok(bool)` で返し、それ以外の失敗は
    /// [`Self::ensure_writer_with`] と同じエラーのまま返す（SQL-38 (4)(5)。契約は spec 側を参照）。
    pub(crate) fn try_ensure_writer(
        &mut self,
        ctx: &crate::policy::PolicyContext,
    ) -> Result<bool, SqlSurfaceError> {
        self.acquire_writer(ctx, WriterAcquire::Try)
    }

    /// [`Self::ensure_writer_with`]・[`Self::try_ensure_writer`] 共通の取得本体（取得経路を 1 本に保つ）。
    fn acquire_writer(
        &mut self,
        ctx: &crate::policy::PolicyContext,
        acquire: WriterAcquire,
    ) -> Result<bool, SqlSurfaceError> {
        let mut base_failed = false;
        let conflict = match &mut self.state {
            TxnState::Active(active) => {
                if active.writer.is_some() {
                    return Ok(true);
                }
                if active.access_mode == TxnAccessMode::ReadOnly {
                    return Err(SqlSurfaceError::ReadOnlySqlTransaction);
                }
                // OID の払い出しの先取り（Issue #4376）。writer を取る前の独立した commit で確保する。
                // 待たない取得（`NOWAIT`・`SKIP LOCKED`）は待たない先取りにする。DML・ロックだけの文は、
                // SCHEMA を持たないテナントで省く（Issue #4462）。
                let until = duration_end(active.started_at, self.limits.max_duration);
                // 暗黙 Tx は、占有を待った時間だけ上限の起点を後ろへずらす（Issue #4675。待ちは書き込みの待機上限で切る）。
                // 起点と同じ実時間で測る。
                // 占有は 1 回しか取らないので、ずらすのも 1 回だけ。
                let shifts_origin = active.origin == TxnOrigin::Implicit;
                let wait_until = until.filter(|_| !shifts_origin);
                let mut waited = Duration::ZERO;
                // 待つ前から上限を過ぎていれば（1 つの文の中で長く読んだ後の最初の書き込み）、待たずに `54000`。
                if !acquire.is_nowait()
                    && until.is_some_and(|at| crate::interrupt::clock_now() >= at)
                {
                    return Err(duration_timeout_error());
                }
                let since = Instant::now();
                wait_within_duration(wait_until, acquire, || {
                    crate::catalog::oid_ddl::prefetch_oid_headroom_for_writer(
                        active.storage,
                        ctx.tenant_id(),
                        self.oid_prefetch_class,
                        crate::catalog::oid_ddl::PREFETCH_WANT,
                        !acquire.is_nowait(),
                    )
                })?;
                waited += since.elapsed();
                // 前の Tx が残した一意キー索引の作り直しを 1 commit 分だけ進める（Issue #4661）。占有の後で拒否される
                // 文（`INSERT ... SELECT` の中の `nextval` など）では、拒否の前に進むことがある。
                // 暗黙 Tx は進めない（commit が引き取らない）。
                if !acquire.is_nowait() && !shifts_origin {
                    active.carried_rebuild = crate::constraint::rebuild::advance_registered(
                        active.storage,
                        ctx.tenant_id(),
                        until,
                    );
                    let carried = active.carried_rebuild.as_ref();
                    self.advanced_rebuild |= carried.is_some_and(|c| c.advanced());
                }
                let since = Instant::now();
                let acquired = wait_within_duration(wait_until, acquire, || {
                    let begun = if acquire.is_nowait() {
                        active
                            .storage
                            .begin_explicit_write_txn_nowait_for(WriterUse::Statement)
                    } else {
                        active
                            .storage
                            .begin_explicit_write_txn_for(WriterUse::Statement)
                    };
                    match begun {
                        Ok(w) => Ok(Some(w)),
                        Err(e)
                            if acquire == WriterAcquire::Try && is_write_lock_unavailable(&e) =>
                        {
                            Ok(None)
                        }
                        Err(e) => Err(map_write_lock_err(e)),
                    }
                })?;
                let Some(w) = acquired else {
                    return Ok(false);
                };
                active.writer = Some(w);
                if shifts_origin {
                    waited += since.elapsed();
                    if let Some(at) = active.started_at.checked_add(waited) {
                        active.started_at = at;
                    }
                }
                let until = duration_end(active.started_at, self.limits.max_duration);
                active.hold = Some(self.writer_hold.mark(until));
                crate::interrupt::txn_deadline::arm(until);
                // `SET CONSTRAINTS` を writer 取得前に受理していたら、文単位検査が読む写しを置く（Issue #4242）。
                if active.constraint_modes != crate::constraint::ConstraintModes::default() {
                    Self::sync_constraint_modes(active);
                }
                // 巻き戻し先の基底 savepoint を、writer がまだテーブルを開く前のここで取る
                // （Issue #1943。redb は dirty な writer からは作れない）。明示 Tx では、後の
                // `SAVEPOINT` が書き込み済みの状態を基底 + 差分で巻き戻せるよう（Issue #2879）、
                // 常に取る。暗黙 Tx は巻き戻せる savepoint があるときだけ取る。
                if active.origin == TxnOrigin::Explicit || active.savepoints.has_rollbackable() {
                    match active.writer.as_deref().map(|w| w.ephemeral_savepoint()) {
                        Some(Ok(sp)) => active.savepoint_base = Some(sp),
                        _ => base_failed = true,
                    }
                }
                // 読み取り集合を確定する（SQL-38・Issue #2404）。同じ文の取得後の読み取り
                // （`INSERT ... SELECT` の元表など）は集合へ入れない。
                if let Some(set) = crate::sql::read_set::disarm_current() {
                    active.read_set.merge(set);
                }
                // `40001` 判定（#2405）。登録は判定が必要とする記録を刈り込ませないため、
                // 判定が済むまで外さない。
                if base_failed {
                    false
                } else {
                    Self::detect_serialization_conflict(active, ctx)?
                }
            }
            _ => return Err(internal_error()),
        };
        if base_failed {
            // 新しい writer で基底を取れないのは不変条件違反。復帰不可の `Failed` に倒す。
            self.fail_unrecoverable();
            return Err(internal_error());
        }
        if conflict {
            return Err(self.fail_with_serialization_failure());
        }
        if let TxnState::Active(active) = &mut self.state {
            active.registration = None;
        }
        // 待つ間に上限を過ぎていたら、何も書かずに放す。
        if self.duration_exceeded() {
            self.fail_unrecoverable();
            return Err(duration_timeout_error());
        }
        Ok(true)
    }

    /// writer 取得直後（permit 保持中）に、読み取り集合と `G_s` 以降の commit 記録の衝突を判定する。
    /// 衝突（または判定不能）なら `Ok(true)`。
    fn detect_serialization_conflict(
        active: &ActiveTxn<'_>,
        ctx: &crate::policy::PolicyContext,
    ) -> Result<bool, SqlSurfaceError> {
        if active.read_set.is_empty() {
            return Ok(false);
        }
        let g_now = active
            .storage
            .current_generation()
            .map_err(|_| internal_error())?;
        if g_now <= active.snapshot_generation {
            return Ok(false);
        }
        let Some(log) = active.storage.commit_log() else {
            return Ok(true);
        };
        match log.records_between(active.snapshot_generation, g_now) {
            Ok(records) => Ok(crate::storage::commit_log::conflicts_with(
                &active.read_set,
                &records,
                ctx,
            )),
            Err(_) => Ok(true),
        }
    }

    /// 読み取り文が使う読み取り源を選ぶ（SQL-19・SQL-31・Issue #2403。設計記録 1a-2）。
    /// `core.rs` の `read_only_in_active_txn`・`DECLARE`・`COPY TO` が呼び、判断を 1 か所に集約する。
    ///
    /// - writer 未取得: [`TxnReadSource::BeginSnapshot`]。#2404 が読み取り集合を記録する差し込み点。
    /// - writer 取得済みで dirty あり: [`TxnReadSource::Writer`]。
    /// - writer 取得済みで dirty なし: [`TxnReadSource::Committed`]。
    ///
    /// 占有を最初の書き込みまで遅らせる暗黙 Tx は、取得前は `StatementSnapshot`（文ごとに開き直す。Issue #4675）。`Active` 以外、および
    /// writer 未取得なのに書き込み記録がある不変条件違反は fail-closed に `XX000`。
    pub(crate) fn read_source(&self) -> Result<TxnReadSource<'_>, SqlSurfaceError> {
        let TxnState::Active(active) = &self.state else {
            return Err(internal_error());
        };
        match active.writer.as_deref() {
            None if active.has_writes => Err(internal_error()),
            // `BeginSnapshot` を読む文は、開始時点の状態に加えて文の開始時点の権限と定義の版でも判定する。占有を最初の
            // 書き込みまで遅らせる暗黙 Tx は、文の開始時点のスナップショット 1 つで判定して読む（`StatementSnapshot`）。
            None if active.per_statement_snapshot => {
                Ok(TxnReadSource::StatementSnapshot(&active.read_snapshot))
            }
            None => Ok(match (active.origin, active.access_mode) {
                (TxnOrigin::Explicit, _) | (TxnOrigin::Implicit, TxnAccessMode::ReadOnly) => {
                    TxnReadSource::BeginSnapshot(&active.read_snapshot)
                }
                // 占有を持たない読み書きの暗黙 Tx は占有を遅らせる形だけ（上の腕）。ほかは届かないので拒否する。
                (TxnOrigin::Implicit, TxnAccessMode::ReadWrite) => return Err(internal_error()),
            }),
            Some(w) => {
                // DDL を積んだ Tx は、確定済みカタログと内容が食い違いうるため常に writer から読む
                // （SQL-80・Issue #3313。表世代を進めない経路があっても取りこぼさない）。
                if !active.ddl.started && self.dirty_tables()?.is_empty() {
                    Ok(TxnReadSource::Committed)
                } else {
                    Ok(TxnReadSource::Writer(w))
                }
            }
        }
    }

    /// 文の実行区間で読み取り集合を記録する区間を張る。明示トランザクションかつ writer 未取得の
    /// ときだけ `Some`（SQL-38・Issue #2404）。READ ONLY は writer を取れず `40001` 判定に到達しないため
    /// 記録しない（Issue #1933）。暗黙トランザクション・取得後・`Active` 以外は `None`。
    pub(crate) fn read_set_scope(&self) -> Option<crate::sql::read_set::ReadSetScope> {
        match &self.state {
            TxnState::Active(active)
                if active.origin == TxnOrigin::Explicit
                    && active.access_mode == TxnAccessMode::ReadWrite
                    && active.writer.is_none() =>
            {
                Some(crate::sql::read_set::ReadSetScope::enter())
            }
            _ => None,
        }
    }

    /// 文の区間で記録した読み取りを `Active` の集合へ取り込む。
    pub(crate) fn absorb_read_set(&mut self, set: crate::sql::read_set::ReadSet) {
        if let TxnState::Active(active) = &mut self.state {
            active.read_set.merge(set);
        }
    }

    /// writer 取得前に読んだ基底表の集合（`Active` のときのみ `Some`。判定本体は `ActiveTxn` を直接読むため、テストの観測用）。
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn read_set(&self) -> Option<&crate::sql::read_set::ReadSet> {
        match &self.state {
            TxnState::Active(active) => Some(&active.read_set),
            _ => None,
        }
    }

    /// `BEGIN` の読み取りスナップショットの世代 `G_s`（`Active` のときのみ `Some`。暗黙 Tx は 0）。
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn snapshot_generation(&self) -> Option<u64> {
        match &self.state {
            TxnState::Active(active) => Some(active.snapshot_generation),
            _ => None,
        }
    }

    /// `BEGIN` 時点の確定済み読み取りスナップショット（`Active` のときのみ `Some`。
    /// Issue #2399）。読み取り経路は [`Self::read_source`] を使い、本関数は状態の観測用。
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn read_snapshot(&self) -> Option<&redb::ReadTransaction> {
        match &self.state {
            TxnState::Active(active) => Some(&active.read_snapshot),
            _ => None,
        }
    }

    /// `DECLARE` の事前検査（内側 SELECT の実行前）。同名は `22000`、本数の上限は `54000`。
    /// `Active` は Tx 登録簿と held 登録簿の合計、`Idle` は held 登録簿で判定する。
    /// `Active`・`Idle` 以外は `XX000`。
    pub(crate) fn ensure_cursor_declarable(&self, name: &str) -> Result<(), SqlSurfaceError> {
        match &self.state {
            TxnState::Active(active) => active
                .cursors
                .ensure_capacity_for_declare(name, Some(&self.held_cursors)),
            TxnState::Idle => self.held_cursors.ensure_capacity_for_declare(name, None),
            _ => Err(internal_error()),
        }
    }

    /// 接続の残バイト数（`DECLARE` の内側 SELECT の生成予算）。`Active` は Tx 登録簿と
    /// held 登録簿の合計を差し引く。
    pub(crate) fn cursor_remaining_bytes(&self) -> Result<usize, SqlSurfaceError> {
        match &self.state {
            TxnState::Active(active) => {
                Ok(active.cursors.remaining_bytes(Some(&self.held_cursors)))
            }
            TxnState::Idle => Ok(self.held_cursors.remaining_bytes(None)),
            _ => Err(internal_error()),
        }
    }

    /// 確定した行集合をカーソルとして登録する。`Active` は Tx 登録簿、`Idle` の `WITH HOLD` は
    /// held 登録簿へ直接入れる（`Idle` の `WITHOUT HOLD` は `25P01`）。id は登録に成功したときだけ進める。
    pub(crate) fn declare_cursor(
        &mut self,
        name: String,
        result: crate::sql::exec::QueryResult,
        scroll: crate::sql::cursor::CursorScroll,
        hold: bool,
        premise: Option<crate::sql::cursor_recheck::HeldCursorPremise>,
    ) -> Result<(), SqlSurfaceError> {
        let id = self.next_cursor_id;
        let next = id.checked_add(1).ok_or_else(|| {
            SqlSurfaceError::payload_too_large("cursor identifier space exhausted".to_string())
        })?;
        let name_for_stamp = name.clone();
        match &mut self.state {
            TxnState::Active(active) => {
                active.cursors.declare_with_hold(
                    name,
                    result,
                    scroll,
                    hold,
                    id,
                    Some(&self.held_cursors),
                    premise,
                )?;
            }
            TxnState::Idle if hold => {
                self.held_cursors
                    .declare_with_hold(name, result, scroll, true, id, None, premise)?;
            }
            TxnState::Idle => return Err(SqlSurfaceError::NoActiveSqlTransaction),
            _ => return Err(internal_error()),
        }
        self.next_cursor_id = next;
        let view = self.catalog_view();
        if let TxnState::Active(active) = &mut self.state {
            active.cursors.stamp_declared_view(&name_for_stamp, view);
        }
        Ok(())
    }

    /// DDL 済みの Tx の `FETCH`／`MOVE` の前の照合。宣言の後に DDL・`ROLLBACK TO` で Tx の版が進んだ個体と、
    /// held 登録簿の個体（再検査は確定済みの読み取り Tx を開くため）は固定文言の `0A000` で拒否する（fail-closed）。
    /// - 前提: 不在の名前は素通し（後続が `34000` を返す）
    pub(crate) fn check_cursor_catalog_view(&self, name: &str) -> Result<(), SqlSurfaceError> {
        let TxnState::Active(active) = &self.state else {
            return Ok(());
        };
        let reject = || {
            SqlSurfaceError::transaction_feature_not_supported(
                "this statement is not supported after DDL inside a transaction block yet",
            )
        };
        match active.cursors.declared_view_of(name) {
            Some(declared) if declared != self.catalog_view() => Err(reject()),
            Some(_) => Ok(()),
            None if self.has_ddl() && self.held_cursors.contains(name) => Err(reject()),
            None => Ok(()),
        }
    }

    /// 課金済みバイト数（Tx 登録簿, held 登録簿）。試験専用。
    #[cfg(test)]
    pub(crate) fn cursor_charged_bytes_for_test(&self) -> (usize, usize) {
        let tx = match &self.state {
            TxnState::Active(a) => a.cursors.charged_bytes(),
            _ => 0,
        };
        (tx, self.held_cursors.charged_bytes())
    }

    /// 課金済みバイト数（Tx 登録簿, held 登録簿）の実測ベンチ向け読み取り口。
    /// 返すのは件数のバイト合計だけで、行・テナント・カーソル名は返さず、RLS・権限・
    /// fail-closed の経路に触れない。非既定 feature `bench-internals` 限定。
    #[cfg(feature = "bench-internals")]
    pub fn cursor_charged_bytes(&self) -> (usize, usize) {
        let tx = match &self.state {
            TxnState::Active(a) => a.cursors.charged_bytes(),
            _ => 0,
        };
        (tx, self.held_cursors.charged_bytes())
    }

    /// `name` を持つ登録簿（`Active` は Tx 登録簿、無ければ held 登録簿。`Idle` は held 登録簿）。
    /// 名前の有無で決めるため、後退走査の拒否など登録簿内のエラーを握りつぶさない。
    fn cursor_registry_for(
        &mut self,
        name: &str,
    ) -> Result<&mut crate::sql::cursor::CursorRegistry, SqlSurfaceError> {
        match &mut self.state {
            TxnState::Active(active) if active.cursors.contains(name) => Ok(&mut active.cursors),
            TxnState::Active(_) | TxnState::Idle => Ok(&mut self.held_cursors),
            _ => Err(internal_error()),
        }
    }

    /// held 登録簿の個体の有無と再検査の記録（D4。`FETCH`／`MOVE` の再検査の入口）。
    /// 登録簿の選び方は [`Self::cursor_registry_for`] と同じで、Tx 登録簿の個体は `NotHeld`。
    pub(crate) fn held_cursor_lookup(&self, name: &str) -> Result<HeldLookup<'_>, SqlSurfaceError> {
        match &self.state {
            TxnState::Active(active) if active.cursors.contains(name) => Ok(HeldLookup::NotHeld),
            TxnState::Active(_) | TxnState::Idle => Ok(match self.held_cursors.premise_of(name) {
                None => HeldLookup::NotHeld,
                Some(None) => HeldLookup::HeldWithoutPremise,
                Some(Some(p)) => HeldLookup::Held(p),
            }),
            _ => Err(internal_error()),
        }
    }

    /// 再検査に失敗した held 個体を閉じる（held 登録簿だけ。`ROLLBACK` でも戻らない）。不在なら何もしない。
    pub(crate) fn close_held_cursor(&mut self, name: &str) {
        let _ = self.held_cursors.close(name);
    }

    /// `FETCH`（`34000`・`55000`・`54000` は登録簿の契約どおり）。
    pub(crate) fn fetch_cursor(
        &mut self,
        name: &str,
        direction: crate::sql::cursor::FetchDirection,
        max_rows: usize,
    ) -> Result<crate::sql::exec::QueryResult, SqlSurfaceError> {
        let registry = self.cursor_registry_for(name)?;
        let id = registry.cursor_id(name);
        let result = registry.fetch(name, direction, max_rows)?;
        self.last_cursor_motion = id;
        Ok(result)
    }

    /// `MOVE`。
    pub(crate) fn move_cursor(
        &mut self,
        name: &str,
        direction: crate::sql::cursor::FetchDirection,
    ) -> Result<u64, SqlSurfaceError> {
        let registry = self.cursor_registry_for(name)?;
        let id = registry.cursor_id(name);
        let moved = registry.move_cursor(name, direction)?;
        self.last_cursor_motion = id;
        Ok(moved)
    }

    /// 直近の成功した `FETCH`／`MOVE` が動かした個体の識別子を取り出して消す（失敗した操作では記録されない）。
    /// wire 層は文の実行の直前に 1 回呼んで古い値を捨て、直後にもう 1 回呼んで使う。
    pub fn take_cursor_motion(&mut self) -> Option<u64> {
        self.last_cursor_motion.take()
    }

    /// `DISCARD ALL` のカーソル側の初期化（`Idle` のときだけ。held 登録簿を空にし、直近の動きの記録を消し、
    /// 呼び出し元の wire 層へ向けた合図を立てる）。`Idle` 以外は何も変えず内部エラー（呼び出し元が先に拒否する）。
    pub(crate) fn discard_all_cursors(&mut self) -> Result<(), SqlSurfaceError> {
        if !matches!(self.state, TxnState::Idle) {
            return Err(internal_error());
        }
        self.held_cursors.close_all();
        self.last_cursor_motion = None;
        self.discard_all_requested = true;
        Ok(())
    }

    /// `DISCARD ALL` が成功していれば真を返して印を下ろす。wire 層が接続ループの各メッセージの処理の前に
    /// 1 回呼び、真なら準備済み文・portal を初期化する。
    pub fn take_discard_all(&mut self) -> bool {
        std::mem::take(&mut self.discard_all_requested)
    }

    /// `DEALLOCATE ALL` の成功を記録する。
    pub(crate) fn request_deallocate_all(&mut self) {
        self.deallocate_all_requested = true;
    }

    /// `DEALLOCATE ALL` が成功していれば真を返して印を下ろす。wire 層が接続ループの各メッセージの処理の前に
    /// 1 回呼び、真なら名前付きの準備済み文を外す（portal は残す）。
    pub fn take_deallocate_all(&mut self) -> bool {
        std::mem::take(&mut self.deallocate_all_requested)
    }

    /// 識別子 `id` の `WITH HOLD` の個体を、Tx 登録簿と held 登録簿の両方から閉じる（ADR D2・D6）。
    /// どの状態でも held 登録簿に効き、`ROLLBACK` でも戻らない。`WITHOUT HOLD`・不在の `id` は何もしない。
    pub fn close_abandoned_cursor(&mut self, id: u64) -> bool {
        let txn_registry = match &mut self.state {
            TxnState::Active(a) | TxnState::FailedRecoverable(a) => Some(&mut a.cursors),
            _ => None,
        };
        crate::sql::cursor::close_abandoned_cursor(txn_registry, &mut self.held_cursors, id)
    }

    /// 識別子 `id` の個体を hold を問わず、Tx 登録簿と held 登録簿の両方から閉じる。
    /// 応答を届けられなかった取得、または失敗中の Tx で保持行を未送信のまま捨てた portal の個体に使う
    /// （`ROLLBACK TO` で Tx が続いても、位置だけが進んだ個体を残さない）。`ROLLBACK`／`ROLLBACK TO` でも戻らない。
    /// 不在の `id` は何もしない。
    pub fn close_cursor_by_id(&mut self, id: u64) -> bool {
        let txn_registry = match &mut self.state {
            TxnState::Active(a) | TxnState::FailedRecoverable(a) => Some(&mut a.cursors),
            _ => None,
        };
        crate::sql::cursor::close_cursor_by_id(txn_registry, &mut self.held_cursors, id)
    }

    /// 識別子 `id` の `WITH HOLD` の個体に、中断 portal の未送信行の印を付け外しする（`true` の間、
    /// 別の取得は `55000`）。両登録簿を引き、`WITHOUT HOLD`・不在の `id` は何もしない。
    pub fn set_cursor_rows_pending(&mut self, id: u64, pending: bool) {
        if let TxnState::Active(a) | TxnState::FailedRecoverable(a) = &mut self.state {
            a.cursors.set_pending_by_id(id, pending);
        }
        self.held_cursors.set_pending_by_id(id, pending);
    }

    /// `CLOSE`。登録簿から外すだけで、`ROLLBACK` でも戻らない。
    pub(crate) fn close_cursor(&mut self, name: &str) -> Result<(), SqlSurfaceError> {
        self.cursor_registry_for(name)?.close(name)
    }

    /// `CLOSE ALL`。`Active` は Tx 登録簿と held 登録簿、`Idle` は held 登録簿を空にする。
    /// ロールの照合・D4 の再検査はしない。`ROLLBACK`／`ROLLBACK TO` でも戻らない。
    pub(crate) fn close_all_cursors(&mut self) -> Result<(), SqlSurfaceError> {
        match &mut self.state {
            TxnState::Active(active) => {
                active.cursors.close_all();
                self.held_cursors.close_all();
                Ok(())
            }
            TxnState::Idle => {
                self.held_cursors.close_all();
                Ok(())
            }
            _ => Err(internal_error()),
        }
    }

    /// `name` の登録簿（`Active` は Tx 登録簿 → held 登録簿、`Idle` は held 登録簿。他の状態は `None`）。
    /// 戻り値の `bool` は held 登録簿か。
    fn cursor_registry_ref(
        &self,
        name: &str,
    ) -> Option<(&crate::sql::cursor::CursorRegistry, bool)> {
        match &self.state {
            TxnState::Active(active) if active.cursors.contains(name) => {
                Some((&active.cursors, false))
            }
            TxnState::Active(_) | TxnState::Idle => Some((&self.held_cursors, true)),
            _ => None,
        }
    }

    /// `name` のカーソルの結果列メタデータ（Describe 専用の読み取り専用アクセサ。取得位置に触れない）。
    /// held 登録簿の個体は、宣言時のロールと `session` が一致しなければ `None`（他ロールの列を返さない）。
    pub(crate) fn cursor_columns(
        &self,
        name: &str,
        session: &crate::sql::mode::SessionState,
    ) -> Option<Vec<crate::sql::exec::ColumnMeta>> {
        let (registry, held) = self.cursor_registry_ref(name)?;
        if held {
            match registry.premise_of(name)? {
                Some(p) if crate::sql::cursor_recheck::role_matches(p, session) => {}
                _ => return None,
            }
        }
        registry.columns(name)
    }

    /// `name` のカーソルの `DECLARE` インスタンス固有の識別子（`Active` は Tx 登録簿 → held 登録簿、`Idle` は
    /// held 登録簿）。`pub` — `wire-server::extended_query` が portal 束縛の照合に使う。
    /// `Failed`・不在・`CLOSE` 済み・再 `DECLARE` された別インスタンスは `None`／不一致で、
    /// 呼び出し元は中断保持分の再送出を拒否する契約（`docs/design/sql-cursor.md`「portal 束縛」節）。
    pub fn cursor_id(&self, name: &str) -> Option<u64> {
        self.cursor_registry_ref(name)?.0.cursor_id(name)
    }

    /// [`Self::cursor_id`] と、その個体が `WITH HOLD` か。wire の Bind が束縛の記録に使う。
    pub fn cursor_identity(&self, name: &str) -> Option<(u64, bool)> {
        let (registry, _) = self.cursor_registry_ref(name)?;
        let id = registry.cursor_id(name)?;
        Some((id, registry.is_hold(name)?))
    }

    /// `name` が held 登録簿（`Idle`・`Active` で Tx 登録簿に無い名前）に在るか。`Failed`・不在は `false`。
    pub fn cursor_in_held_registry(&self, name: &str) -> bool {
        matches!(self.cursor_registry_ref(name), Some((reg, true)) if reg.contains(name))
    }

    /// writer の取得時に直列化の失敗（`40001`）を検出したとき、`Active` を `Failed` へ
    /// 遷移させ、呼び出し元が返すべきエラーを返す（TASK-333・ERR-7・SQL-38・Issue #2398）。
    ///
    /// 遷移の規則は [`Self::fail`] に委ねる（`Active` 以外では状態を変えない冪等動作、
    /// 暗黙トランザクションは `Idle` へ戻る）。`write_txn` は drop（abort）されるため
    /// 行・台帳・カタログに副作用は残らない。以降は `Failed` ゲートが `ROLLBACK` 以外を
    /// `25P02` で拒否する。`ensure_writer_with` の判定（#2405）が呼ぶ。
    pub(crate) fn fail_with_serialization_failure(&mut self) -> SqlSurfaceError {
        // writer 保持のまま復帰させると以降の衝突判定を素通りするため、復帰不可で倒す（Issue #1947）。
        self.fail_unrecoverable();
        SqlSurfaceError::SerializationFailure
    }

    /// 任意のエラーで `Active` → `Failed` へ強制遷移させる（文実行中に
    /// エラーが起きた場合、`core.rs` の実行ディスパッチが呼ぶ）。
    ///
    /// `Active` 以外（`Idle`・`Failed`）では状態を一切変えない（冪等）。wire 層は
    /// エラー応答のたびに状態を問わず呼ぶため、`Failed` を `Idle` へ戻したり
    /// `session_at_begin` を失ったりしてはならない。
    pub fn fail(&mut self) {
        if !matches!(self.state, TxnState::Active(_)) {
            return;
        }
        // 暗黙トランザクション（Issue #1175）は `Failed` を経由せず `Idle` へ戻す
        // （クライアントが `ROLLBACK` を発行できないため）。セッション状態の復元は
        // wire 層がメッセージ開始時のスナップショットで行う。
        if self.abort_if_implicit() {
            return;
        }
        if let TxnState::Active(active) = std::mem::replace(&mut self.state, TxnState::Idle) {
            if Self::is_recoverable(&active) {
                // `ROLLBACK TO` で復帰できるよう `ActiveTxn`（writer 含む）を保持する。解放は
                // `ROLLBACK`・持続時間上限（`release_if_expired`）・復帰不可の失敗で行う。
                self.state = TxnState::FailedRecoverable(active);
                return;
            }
            // `write_txn` は drop（abort）され、`permit` はその後に解放される。
            self.state = TxnState::Failed {
                session_at_begin: Box::new(active.session_at_begin),
                expired: false,
            };
        }
    }

    /// 失敗した `Active` を `ROLLBACK TO` 復帰用に保持してよいか（Issue #1947）。明示 Tx で、
    /// 巻き戻せる savepoint があり、巻き戻し先（writer 未取得、または基底 savepoint。一時側も
    /// 同様。Issue #2879）が存在するときだけ真。それ以外は
    /// 従来どおり即時に writer を解放する。
    fn is_recoverable(active: &ActiveTxn<'_>) -> bool {
        active.origin == TxnOrigin::Explicit
            && active.savepoints.has_rollbackable()
            && (active.writer.is_none() || active.savepoint_base.is_some())
            && active.temp.as_ref().is_none_or(|t| t.base.is_some())
    }

    /// 復帰させてはならない失敗（内部エラー・直列化失敗・文の途中で過ぎた時間の上限）か。ルーチンの `EXCEPTION` 節も
    /// これらを捕まえない。
    pub(crate) fn is_unrecoverable_error(e: &SqlSurfaceError) -> bool {
        matches!(
            e,
            SqlSurfaceError::Internal { .. } | SqlSurfaceError::SerializationFailure
        ) || is_duration_timeout(e)
    }

    /// `f`（1 つの文）の実行中も、書き込みの占有を持つ間は Tx の時間の上限を効かせる。
    /// - 効くのは確認点（[`crate::interrupt::check`]）だけ。超過は [`Self::fail_for`] で占有を放す失敗になる
    /// - `f` の中で一意キー索引の作り直しを Tx の外へ出す部分には効かない（`constraint::rebuild`）
    pub(crate) fn with_duration_limit<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        let _limit = match &self.state {
            TxnState::Active(active) => duration_end(active.started_at, self.limits.max_duration)
                .map(|at| crate::interrupt::txn_deadline::install(at, active.writer.is_some())),
            _ => None,
        };
        f(self)
    }

    /// エラーの種類に応じて [`Self::fail`]（復帰可）か [`Self::fail_unrecoverable`] を選ぶ。
    /// `core.rs` の文実行ディスパッチが、文のエラー（`XX000`・`40001` は復帰不可）で呼ぶ。
    pub(crate) fn fail_for(&mut self, e: &SqlSurfaceError) {
        if is_duration_timeout(e) {
            // 文の開始時の上限超過と同じ後始末。今の文が依頼を残していれば、この後で区間の持ち主が 1 回進めるので、
            // ここでは重ねて進めない。
            let requested = crate::constraint::rebuild::has_request();
            let ended = if requested {
                self.abort_if_implicit()
            } else {
                self.abort_implicit_over_limit()
            };
            if !ended {
                self.expire_explicit(false, !requested);
            }
        } else if Self::is_unrecoverable_error(e) {
            self.fail_unrecoverable();
        } else {
            self.fail();
        }
    }

    /// `ROLLBACK TO` での復帰を許さない失敗遷移（Issue #1947）。`Active`・`FailedRecoverable` の
    /// `ActiveTxn` を破棄（writer を abort して permit を解放）して `Failed` へ。暗黙 Tx は
    /// `Idle`。`Idle`・`Failed` では何もしない（冪等）。
    pub fn fail_unrecoverable(&mut self) {
        if self.abort_if_implicit() {
            return;
        }
        match std::mem::replace(&mut self.state, TxnState::Idle) {
            TxnState::Active(active) | TxnState::FailedRecoverable(active) => {
                self.state = TxnState::Failed {
                    session_at_begin: Box::new(active.session_at_begin),
                    expired: false,
                };
            }
            other => self.state = other,
        }
    }

    /// 試験が実時間を待たずに、Tx の開始を `by` だけ前にする。
    #[cfg(test)]
    pub(crate) fn age_for_test(&mut self, by: Duration) {
        if let TxnState::Active(active) | TxnState::FailedRecoverable(active) = &mut self.state {
            active.started_at = active.started_at.checked_sub(by).expect("clock range");
        }
    }

    /// 持続時間の上限を過ぎた `Active` なトランザクションを `Failed` へ遷移させ、
    /// 共有書き込みトランザクションを abort してライタを解放する（遷移したら
    /// `true`）。wire 層が要求を受け取るたびに文の種類を問わず呼ぶ（Sync・Flush 等
    /// SQL を伴わない要求だけを送り続けてライタを保持し続けることを防ぐ）。遷移後の最初の文／`COMMIT` には、文実行時の上限超過と同じ
    /// `54000` を返す（[`Self::take_failed_error`]）。
    pub fn release_if_expired(&mut self) -> bool {
        let expired = match &self.state {
            TxnState::Active(active) | TxnState::FailedRecoverable(active) => {
                active.started_at.elapsed() > self.limits.max_duration
            }
            _ => false,
        };
        if !expired {
            return false;
        }
        // 暗黙 Tx は `Failed` にせず abort して `Idle` へ戻す。Sync 区間の Tx はメッセージをまたぐため、
        // 破棄したことを印に残し、wire 層が次の要求で `54000` として報告する。
        if self.abort_implicit_over_limit() {
            self.implicit_expired = true;
            return true;
        }
        self.expire_explicit(true, true);
        true
    }

    /// 上限を過ぎた明示 Tx を、`ROLLBACK TO` で戻れない `Failed` にして writer を放す。`expired` は、次の文へ
    /// まだ `54000` を返していないか。`over_time` は、時間の上限か（偽は文数の上限）。
    fn expire_explicit(&mut self, expired: bool, over_time: bool) {
        match std::mem::replace(&mut self.state, TxnState::Idle) {
            TxnState::Active(active) | TxnState::FailedRecoverable(active) => {
                if over_time {
                    note_expired(active.writer.as_ref());
                }
                let session_at_begin =
                    Box::new(self.release_and_advance_rebuild(*active, over_time));
                self.state = TxnState::Failed {
                    session_at_begin,
                    expired,
                };
            }
            other => self.state = other,
        }
    }

    /// `Failed` 中に `ROLLBACK` 以外の文を受け取ったときに返すエラー。
    /// [`Self::release_if_expired`] による遷移をまだ報告していなければ `54000`
    /// （上限超過）を 1 回だけ返し、それ以外は `25P02` を返す。
    pub fn take_failed_error(&mut self) -> SqlSurfaceError {
        if let TxnState::Failed { expired, .. } = &mut self.state {
            if *expired {
                *expired = false;
                return SqlSurfaceError::payload_too_large(LIMIT_EXCEEDED_MESSAGE);
            }
        }
        SqlSurfaceError::InFailedSqlTransaction
    }

    /// `Active` なトランザクションが持続時間の上限に達するまでの残り時間
    /// （`Active` 以外は `None`。上限を過ぎていれば `Some(Duration::ZERO)`）。
    ///
    /// wire 層（`wire-server::handshake::post_auth_loop`）が、次の要求を待つ
    /// 読み取りタイムアウトをこの残り時間で切り詰めるために使う（無通信のまま上限を過ぎても
    /// ライタを占有し続けないよう、期限到達時点で [`Self::release_if_expired`] を呼べるようにする。writer 未取得の
    /// `Active` でも `BEGIN` 起点で効き、`BEGIN` 時点のスナップショットを保持し続けない。
    /// Issue #2409 のテストで固定）。
    /// `Failed` は [`Self::fail_unrecoverable`]／[`Self::release_if_expired`] の時点で共有
    /// 書き込みトランザクション（書き込みゲートの permit を内包）を既に drop
    /// 済みでライタを保持しないため、対象外（`None`）とする。一方、復帰可能な失敗状態
    /// （`FailedRecoverable`。Issue #1947）は writer を保持しうるため `Active` と同じく
    /// 残り時間を返し、期限到達時に [`Self::release_if_expired`] で解放できるようにする。
    pub fn remaining_duration(&self) -> Option<Duration> {
        match &self.state {
            TxnState::Active(active) | TxnState::FailedRecoverable(active) => Some(
                self.limits
                    .max_duration
                    .saturating_sub(active.started_at.elapsed()),
            ),
            _ => None,
        }
    }

    /// DDL の文が占有を待つうちに Tx の上限が来た失敗を `54000` で返す（DDL の以前からの応答。ほかの文は
    /// [`wait_within_duration`] の `55P03`）。占有を取った後の失敗と、待機上限で切れた待ちには触れない。
    /// 暗黙 Tx は変えない。占有の待ちを上限に数えないため（Issue #4675）、待ち切れは `55P03` のままにする。
    pub(crate) fn report_ddl_wait<T>(
        &self,
        result: Result<T, SqlSurfaceError>,
    ) -> Result<T, SqlSurfaceError> {
        match result {
            Err(SqlSurfaceError::LockNotAvailable)
                if !self.is_implicit_active()
                    && self.write_txn().is_none()
                    && self.duration_exceeded() =>
            {
                Err(duration_timeout_error())
            }
            other => other,
        }
    }

    /// 持続時間の上限を過ぎているか（`Active`・`FailedRecoverable` のみ。それ以外は `false`）。
    pub(crate) fn duration_exceeded(&self) -> bool {
        match &self.state {
            TxnState::Active(active) | TxnState::FailedRecoverable(active) => {
                // 期限（`started_at + max_duration`）の時計判定は `>=` で起きるため、同じ向きに揃える。
                active.started_at.elapsed() >= self.limits.max_duration
            }
            _ => false,
        }
    }
}

/// トランザクション内の読み取り文が使う読み取り源（SQL-19・SQL-31・Issue #2403）。
/// [`SessionTransaction::read_source`] が返し、`core.rs` の読み取り経路が分岐する。
pub(crate) enum TxnReadSource<'a> {
    /// writer 未取得の明示 Tx（と、開始の時点を読む暗黙 Tx）: `BEGIN` 時点の確定済みスナップショット。
    BeginSnapshot(&'a redb::ReadTransaction),
    /// 占有を遅らせる暗黙 Tx の、占有を取る前: 文の開始時点の確定済みスナップショット。表の権限の判定と行の読み取りは
    /// この 1 つで行い、
    /// `BEGIN` の時点との 2 重の判定・定義の版の照合はしない（`AclSource::Snapshot`。Issue #4675）。
    StatementSnapshot(&'a redb::ReadTransaction),
    /// writer 取得済みで未 commit 変更あり: 共有 write txn（取得時点＋自分の変更）。
    Writer(&'a redb::WriteTransaction),
    /// writer 取得済みで変更なし: 文ごとの確定状態（permit 保持中は取得時点と一致）。
    Committed,
}

/// [`SessionTransaction::dirty_tables`] の実体。`written` に、書き込みトランザクション
/// 内の世代が `storage` の確定済み世代から変化したテーブルを加えて返す。
///
/// 比較基準は最新の確定状態で、writer 保持中は permit により write txn の基底（取得時点）と
/// 一致する。`BEGIN` 時点のスナップショットを基準にすると、`BEGIN` から取得までに他セッションが
/// 書いた表まで dirty になりキャッシュ回避と遅延 FK 検査の範囲が不要に広がるため使わない。
fn collect_dirty_tables(
    storage: &crate::storage::Storage,
    write_txn: &redb::WriteTransaction,
    written: &HashSet<String>,
) -> Result<HashSet<String>, SqlSurfaceError> {
    let internal = || SqlSurfaceError::Internal {
        detail: "internal error".to_string(),
    };
    use redb::ReadableDatabase;
    let committed = storage.db().begin_read().map_err(|_| internal())?;
    let changed = crate::catalog::changed_table_generations_in_write_txn(write_txn, &committed)
        .map_err(|_| internal())?;
    let mut dirty = written.clone();
    dirty.extend(changed);
    Ok(dirty)
}

/// 確定済み状態の読み取りスナップショットを開く。失敗は固定文言の `XX000`（fail-closed）。
fn open_read_snapshot(
    storage: &crate::storage::Storage,
) -> Result<redb::ReadTransaction, SqlSurfaceError> {
    use redb::ReadableDatabase;
    storage.db().begin_read().map_err(|_| internal_error())
}

/// [`SessionTransaction::plan_savepoint`] の結果（`SAVEPOINT` 時点の巻き戻し方）。
enum SavepointPlan {
    Restorable,
    Imaged(Box<crate::sql::savepoint::StateImage>),
    Unrestorable,
}

/// 内部エラー（`XX000`）。他テナントの情報を含まない固定文言。
fn internal_error() -> SqlSurfaceError {
    SqlSurfaceError::Internal {
        detail: "internal error".to_string(),
    }
}

/// 「書き込んだテナント × dirty テーブル」の各組について `scope` の遅延 `FOREIGN KEY` を検査する
/// （COMMIT と `SET CONSTRAINTS ... IMMEDIATE` の切り替え時が共有する）。`mark_written` が記録するのは文が
/// 直接対象にしたテーブルだけで、参照アクションの連鎖で書き換わった子テーブルは含まれない。連鎖先は別の
/// 遅延 FK を持ちうるため、テーブル世代由来の dirty 集合との和を取り、テナント集合は上位集合
/// （全書き込みテナント）を使う（fail-closed）。writer の破棄・セッションの復元は呼び出し元の責務。
fn enforce_deferred_in_dirty_tables(
    storage: &crate::storage::Storage,
    write_txn: &redb::WriteTransaction,
    written_tables: &HashSet<String>,
    written_by_tenant: &std::collections::BTreeSet<(String, String)>,
    ddl: &TxnDdlState,
    scope: &crate::constraint::DeferredScope<'_>,
    op: &'static str,
) -> Result<(), SqlSurfaceError> {
    let dirty = collect_dirty_tables(storage, write_txn, written_tables)?;
    let tenants: std::collections::BTreeSet<&String> =
        written_by_tenant.iter().map(|(tenant, _)| tenant).collect();
    let pairs = tenants
        .iter()
        .flat_map(|tenant| dirty.iter().map(move |table| (*tenant, table)));
    for (tenant_id, table) in pairs {
        // 同じ Tx で DROP した表は検査の対象にならない（スキーマが無く `TableNotFound` で落ちるのを防ぐ。
        // SQL-80・Issue #3313）。DDL を積んでいない Tx の挙動は従来どおり。
        if ddl.started {
            match crate::catalog::get_table_schema_in_txn_impl(write_txn, table, false) {
                Ok(_) => {}
                Err(crate::catalog::CatalogError::TableNotFound(_)) => continue,
                Err(_) => return Err(internal_error()),
            }
        }
        crate::constraint::enforce_deferred_foreign_keys_in_txn(write_txn, tenant_id, table, scope)
            .map_err(|e| crate::sql::exec::map_write_error(e, op))?;
    }
    Ok(())
}

/// 確定が、1 commit に記録できる量の上限か、検査の途中の Tx の時間の上限（どちらも `54000`）で終わったか。
/// 取り消した作り直しを同じ再試行が繰り返すのはこの 2 つだけで、`23503`・内部エラーは含まない。どの書き込みが
/// 超えさせたかは区別しない（進むのは、作り直しが登録されている表だけ）。時間の上限で、今の文が依頼を残していれば
/// 偽（区間の持ち主が進める）。
fn discards_rebuild(e: &SqlSurfaceError) -> bool {
    matches!(e, SqlSurfaceError::PayloadTooLarge { .. })
        || (is_duration_timeout(e) && !crate::constraint::rebuild::has_request())
}

/// `Active` から取り出した共有書き込みトランザクションを確定する共通本体
/// （明示 [`SessionTransaction::commit`]・暗黙 [`SessionTransaction::commit_implicit`]
/// が共有する。遅延制約検査と commit の順序・ロールバック扱いの契約を 1 箇所に保つ）。
///
/// 書き込みがあれば、commit の**前**に `written_by_tenant` の各要素について遅延
/// `FOREIGN KEY` を検査し（TABLE-17・TASK-205、Issue #1077）、違反すれば abort して
/// `session` を開始時点へ復元し `23503` を返す。commit 自体の失敗も同様にロールバック
/// 扱いで `XX000`。検査の途中で `until`（Tx の時間の上限）を過ぎれば `54000`。成功時は `ON COMMIT` を適用する。
/// 呼び出し元は事前に `state` を `Idle` にすること。
// 引数は `ActiveTxn` を分解して渡す 2 つの呼び出し元（明示・暗黙の commit）専用で、構造体に
// まとめ直しても取り出し・再構築が増えるだけのため、個別の引数のままにする。
#[allow(clippy::too_many_arguments)]
fn commit_active(
    storage: &crate::storage::Storage,
    writer: Option<crate::storage::GatedWriteTxn>,
    temp: Option<TempTxn>,
    matview_enqueues: Vec<PendingMatviewEnqueue<'_>>,
    has_writes: bool,
    constraint_modes: &crate::constraint::ConstraintModes,
    written_by_tenant: &std::collections::BTreeSet<(String, String)>,
    written_tables: &HashSet<String>,
    function_scopes: &std::collections::BTreeSet<String>,
    ddl: &TxnDdlState,
    until: Option<Instant>,
    session_at_begin: SessionState,
    session: &mut SessionState,
) -> Result<(), SqlSurfaceError> {
    // writer 未取得で書き込み記録がある状態は不変条件違反（未 commit 変更の取りこぼしを
    // 黙認しない）。fail-closed に開始時点へ復元して `XX000`。
    if has_writes && writer.is_none() {
        *session = session_at_begin;
        return Err(internal_error());
    }
    if let (true, Some(write_txn)) = (has_writes, writer.as_deref()) {
        // 遅延 FK 検査の対象は「書き込んだテナント × dirty テーブル」の直積（Issue #1179。
        // [`enforce_deferred_in_dirty_tables`]）。DEFERRED の指定を 1 度でも受理した Tx は、個別指定の鍵
        // （子表の内部キー・FK 名）が同じ Tx の RENAME・DROP/再作成でずれても素通りしないよう、
        // `NOT DEFERRABLE` 以外のすべての FK を検査する（Issue #4242。fail-closed）。
        let scope = if constraint_modes.deferred_ever() {
            crate::constraint::DeferredScope::AllDeferrable
        } else {
            crate::constraint::DeferredScope::Declared
        };
        // Tx の時間の上限は検査の間だけ効かせ、確定の途中では止めない。
        let limit = until.map(|at| crate::interrupt::txn_deadline::install(at, true));
        let checked = enforce_deferred_in_dirty_tables(
            storage,
            write_txn,
            written_tables,
            written_by_tenant,
            ddl,
            &scope,
            "commit",
        );
        drop(limit);
        if let Err(e) = checked {
            // `writer` を drop（abort）し permit を解放したうえで開始時点のセッション状態を復元する
            // （commit 自体の失敗と同じロールバック扱い）。
            drop(writer);
            *session = session_at_begin;
            return Err(e);
        }
    }
    // 一時側の commit・`ON COMMIT` は書き込みの有無によらず実行するため、writer が無くても
    // ここで早期 return しない。
    // RESTART した SEQUENCE の Tx カーソルを commit の前に永続の状態行へ書き戻し、COMMIT 後に捨てる ID を控える
    // （Issue #3702。`ROLLBACK TO` で状態行だけが戻っても、払い出し済みの値を COMMIT 後に再発行しない）。
    // 書き戻しの失敗は他の commit 前の失敗と同じく writer を drop（abort）して `XX000`。frame は writer を
    // 消費する前にしか引けないため、ID はここで取り出す。
    let restarted_ids = match (has_writes, writer.as_deref()) {
        (true, Some(w)) => match crate::catalog::sequence::flush_restart_cursors_in_txn(w) {
            Ok(ids) => ids,
            Err(_) => {
                drop(writer);
                *session = session_at_begin;
                return Err(internal_error());
            }
        },
        _ => Vec::new(),
    };
    let result = match writer {
        // RESTART した SEQUENCE のメモリ上の現在値は、commit 直後に writer permit を保持したまま捨てる
        // （Issue #3554。autocommit の `Storage::alter_sequence` と同じ順序）。
        Some(w) if has_writes => crate::recovery::commit_boundary::commit_and_finish(w, (), |()| {
            for id in &restarted_ids {
                storage.sequence_allocator().evict(*id);
            }
            crate::recovery::commit_boundary::PostCommitResult::Ok
        })
        .map(|((), _)| ()),
        other => {
            drop(other);
            Ok(())
        }
    };
    result.map_err(|e| {
        // commit 失敗はロールバック扱い（writer は消費済みで、permit も解放されている）。
        *session = session_at_begin;
        match e {
            // 足跡を記録できない書き込みは redb の commit 前に拒否される（Issue #2404）。
            // 文実行時の上限超過と同じ `54000`・固定文言で返す（`internal_error` へ丸めない）。
            crate::storage::StorageError::CommitFootprintUnrecordable => {
                SqlSurfaceError::PayloadTooLarge {
                    detail: "commit footprint limit exceeded".to_string(),
                }
            }
            _ => internal_error(),
        }
    })?;
    // 永続側の commit 成功後にだけ UDF カタログの世代を進める（Issue #2882。他セッションの refresh が
    // 確定済みの定義を読み直す。ここへ来るのは commit 成功時だけで、失敗・ROLLBACK では bump しない）。
    for scope in function_scopes {
        storage.bump_function_generation(scope);
    }
    // write txn から読んだ登録（未確定の定義を含みうる）は、確定済みカタログと突き合わせ直すまで
    // 世代の fast path に乗せない（次の refresh が必ず読み直す）。
    if session.udfs_mut().catalog_is_txn_bound() {
        session.udfs_mut().mark_catalog_stale();
    }
    // DROP TABLE・DROP COLUMN が道連れに削除した所有 SEQUENCE のメモリ上の現在値を、commit 成功後にだけ
    // 捨てる（SQL-80・Issue #3313。失敗・ROLLBACK では何も変えない。内部 ID は再利用しないため、
    // permit の解放後に捨てても同じ ID の別の SEQUENCE の状態を壊さない）。
    for id in &ddl.evict_sequences {
        storage.sequence_allocator().evict_dropped(*id);
    }
    // 永続側の commit 成功後にだけ、他文脈の実体化待ちの印を持つ matview をジョブへ積む（Issue #3945。設計記録 3.7）。
    // 一時側の commit が後で失敗しても永続側の印は確定済みのため、`temp.commit()` より前に積む。commit 前の失敗・
    // ROLLBACK では呼ばない（印は定義と一緒に消える）。積み損ねても印は耐久的に残り、起動時の再開が回収する。
    for pending in matview_enqueues {
        pending
            .sink
            .enqueue_after_commit(&pending.name, pending.lineage);
    }
    // COMMIT 成功: `SET LOCAL hnsw.*` を LOCAL 直前の値へ戻す。
    session.leave_txn_block_on_commit();
    // 永続側の commit 成功後にだけ、一時側を確定し、続けて一時表の `ON COMMIT` 動作を適用する
    // （TABLE-44・Issue #1683・#1684。ROLLBACK・永続側の commit 失敗では `temp` を drop（abort）
    // するだけで呼ばない）。順序は「永続 commit → 一時 commit → ON COMMIT」で、一時 DB の単一ライタを
    // `ON COMMIT` が取り直せるよう、一時側を先に確定して書き込みトランザクションを手放す。
    // 永続側は既に commit 済みのため、一時側の commit・`ON COMMIT` が失敗すると、クライアントには
    // 失敗（`XX000`）が返るが永続側は commit 済み、という食い違いが起こりうる（2 つの DB の commit は
    // 原子的でない。一時表は in-memory redb で発生確率は極めて低い既知の制約。docs/design/temp-table.md）。
    if let Some(temp) = temp {
        temp.commit()?;
    }
    session.apply_temp_on_commit()
}

/// [`crate::storage::StorageError::WriteLockTimeout`]／
/// [`crate::storage::StorageError::WriteTxnHeldByCurrentSession`] を
/// `SqlSurfaceError::LockNotAvailable`（`55P03`）へ写像する。それ以外は
/// 内部事象として `XX000` に丸める（他テナントの情報を含まない）。
fn map_write_lock_err(e: crate::storage::StorageError) -> SqlSurfaceError {
    if is_write_lock_unavailable(&e) {
        // 待機中に文の期限が来ていたら `55P03` ではなく `57014`（#1953）。
        return crate::interrupt::lock_wait_error();
    }
    // 占有の後の権限の再判定（Issue #4675）の拒否は、`ROLLBACK TO` で戻れる元のエラーのまま返す。
    if let Some(refusal) = crate::sql::privilege_gate::writer_recheck::take_refusal(&e) {
        return refusal;
    }
    SqlSurfaceError::Internal {
        detail: "internal error".to_string(),
    }
}

/// writer の取得方針（`begin_with_origin`・`acquire_writer` の内部引数。Issue #2231）。
/// 呼び出し元の公開入口が `bool` で表す待機／`NOWAIT` に、`SKIP LOCKED` 用の `Try` を加えたもの（SQL-38 (4)）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriterAcquire {
    /// 待機する。
    Wait,
    /// `NOWAIT` 用。
    NoWait,
    /// `SKIP LOCKED` 用（取得結果を `Ok(bool)` で返す）。
    Try,
}

impl WriterAcquire {
    /// 待たずに取得を試みる方針か（`NoWait`・`Try`）。
    fn is_nowait(self) -> bool {
        !matches!(self, Self::Wait)
    }
}

/// writer を他者が保持していて取得できなかったエラーか（`map_write_lock_err` と同じ集合）。
/// `SKIP LOCKED`（#2231）が取得失敗の種別を区別する唯一の判定。
fn is_write_lock_unavailable(e: &crate::storage::StorageError) -> bool {
    matches!(
        e,
        crate::storage::StorageError::WriteLockTimeout
            | crate::storage::StorageError::WriteTxnHeldByCurrentSession
    )
}

#[cfg(test)]
mod tests {
    /// `ensure_writer` に渡す書き込み接続の文脈（テスト用）。
    fn test_ctx() -> crate::policy::PolicyContext {
        crate::policy::PolicyContext::new("alice").expect("ctx")
    }

    #[test]
    fn limit_exceeded_error_is_54000_with_fixed_message() {
        let e = transaction_limit_exceeded_error();
        assert_eq!(e.wire_code(), "54000");
        assert!(e.to_string().contains(LIMIT_EXCEEDED_MESSAGE));
    }

    #[test]
    fn limits_default_matches_constants() {
        let d = TransactionLimits::default();
        assert_eq!(d.max_duration, Duration::from_secs(20));
        assert_eq!(d.max_statements, 1_000);
    }

    #[test]
    fn validate_duration_boundaries() {
        assert_eq!(
            validate_max_transaction_duration_ms(100),
            Ok(Duration::from_millis(100))
        );
        assert_eq!(
            validate_max_transaction_duration_ms(60_000),
            Ok(Duration::from_secs(60))
        );
        for bad in [0, 99, 60_001, u64::MAX] {
            assert!(validate_max_transaction_duration_ms(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn validate_statements_boundaries() {
        assert_eq!(validate_max_transaction_statements(1), Ok(1));
        assert_eq!(validate_max_transaction_statements(10_000), Ok(10_000));
        for bad in [0, 10_001, u64::from(u32::MAX) + 1, u64::MAX] {
            assert!(validate_max_transaction_statements(bad).is_err(), "{bad}");
        }
        let e = validate_max_transaction_statements(0).expect_err("zero");
        assert_eq!(
            e.to_string(),
            "max transaction statements value 0 is out of range 1..=10000"
        );
    }
    use super::*;

    fn tokens_of(sql: &str) -> Vec<Token> {
        crate::sql::lexer::tokenize(sql).expect("tokenize")
    }

    fn validated(sql: &str) -> Result<ValidatedTxnControl, SqlSurfaceError> {
        validate_transaction_control_tokens(&tokens_of(sql))
    }

    #[test]
    fn begin_variants_are_accepted_without_access_mode() {
        for sql in ["BEGIN", "BEGIN WORK", "BEGIN TRANSACTION", "begin"] {
            let v = validated(sql).expect("accepted");
            assert_eq!(v.control, TxnControl::Begin);
            assert_eq!(v.access_mode, None);
        }
    }

    #[test]
    fn begin_access_mode_is_accepted() {
        for (sql, mode) in [
            ("BEGIN READ ONLY", TxnAccessMode::ReadOnly),
            ("BEGIN READ WRITE", TxnAccessMode::ReadWrite),
            ("BEGIN WORK READ ONLY", TxnAccessMode::ReadOnly),
            ("BEGIN TRANSACTION READ WRITE", TxnAccessMode::ReadWrite),
            ("begin read only", TxnAccessMode::ReadOnly),
        ] {
            let v = validated(sql).expect("accepted");
            assert_eq!(v.control, TxnControl::Begin, "{sql}");
            assert_eq!(v.access_mode, Some(mode), "{sql}");
        }
    }

    #[test]
    fn commit_and_rollback_variants_are_accepted() {
        for (sql, ctrl) in [
            ("COMMIT", TxnControl::Commit),
            ("COMMIT WORK", TxnControl::Commit),
            ("ROLLBACK", TxnControl::Rollback),
            ("ROLLBACK TRANSACTION", TxnControl::Rollback),
        ] {
            let v = validated(sql).unwrap();
            assert_eq!(v.control, ctrl);
            assert_eq!(v.access_mode, None);
        }
    }

    #[test]
    fn trailing_clauses_are_rejected() {
        for sql in [
            "BEGIN READ",
            "BEGIN ONLY",
            "BEGIN WRITE",
            "BEGIN READ ONLY READ WRITE",
            "BEGIN READ ONLY, READ ONLY",
            "BEGIN READ ONLY,",
            "BEGIN , READ ONLY",
            "BEGIN READ ONLY DEFERRABLE",
            "COMMIT READ ONLY",
            "ROLLBACK READ WRITE",
            "START",
            "START WORK",
            "START TRANSACTION READ ONLY",
            "START TRANSACTION ISOLATION LEVEL SERIALIZABLE",
            "END foo",
            "ABORT TO SAVEPOINT x",
            "BEGIN AND CHAIN",
        ] {
            let err = validated(sql).unwrap_err();
            assert_eq!(err.wire_code(), "42601", "{sql}");
        }
    }

    /// SQL-69 (1)・Issue #1930: 別名が対応する制御種別へ写像される。
    #[test]
    fn aliases_are_accepted() {
        for (sql, want) in [
            ("START TRANSACTION", TxnControl::StartTransaction),
            ("start transaction", TxnControl::StartTransaction),
            ("END", TxnControl::Commit),
            ("END WORK", TxnControl::Commit),
            ("END TRANSACTION", TxnControl::Commit),
            ("ABORT", TxnControl::Rollback),
            ("ABORT WORK", TxnControl::Rollback),
            ("abort transaction", TxnControl::Rollback),
        ] {
            let ctrl = validated(sql).unwrap().control;
            assert_eq!(ctrl, want, "{sql}");
            assert!(is_transaction_control_head(&tokens_of(sql)), "{sql}");
        }
        assert!(!is_transaction_control_head(&tokens_of("START foo")));
    }

    /// Issue #1930: 未対応の `AND [NO] CHAIN`・`PREPARE TRANSACTION` は `0A000`。
    #[test]
    fn chain_and_prepare_are_feature_not_supported() {
        for sql in [
            "COMMIT AND CHAIN",
            "ROLLBACK AND CHAIN",
            "END AND CHAIN",
            "ABORT AND NO CHAIN",
            "COMMIT WORK AND CHAIN",
            "PREPARE TRANSACTION 'x'",
        ] {
            let err = validate_transaction_control_tokens(&tokens_of(sql)).unwrap_err();
            assert_eq!(err.wire_code(), "0A000", "{sql}");
        }
    }

    #[test]
    fn rollback_statement_detection_includes_abort() {
        assert!(is_rollback_statement("ABORT"));
        assert!(is_rollback_statement("abort work"));
        assert!(is_rollback_statement("ROLLBACK"));
        assert!(!is_rollback_statement("END"));
        assert!(!is_rollback_statement("COMMIT"));
        // Issue #1942: `ROLLBACK TO` は Tx 全体の ROLLBACK ではない。
        assert!(!is_rollback_statement("ROLLBACK TO a"));
        assert!(is_allowed_while_failed("ROLLBACK TO a"));
        assert!(is_allowed_while_failed("rollback work to savepoint a"));
        assert!(is_allowed_while_failed(
            "ROLLBACK TRANSACTION TO SAVEPOINT a"
        ));
        assert!(is_allowed_while_failed("ROLLBACK"));
        assert!(is_allowed_while_failed("ABORT"));
        assert!(!is_allowed_while_failed("ABORT TO a"));
        assert!(!is_allowed_while_failed("COMMIT"));
        assert!(!is_allowed_while_failed("END"));
        assert!(!is_allowed_while_failed("SAVEPOINT a"));
        assert!(!is_allowed_while_failed("RELEASE a"));
        assert!(!is_allowed_while_failed("ROLLBACK 'unterminated"));
        assert!(!is_rollback_statement("rollback work to savepoint a"));
        assert!(!is_rollback_statement(
            "ROLLBACK TRANSACTION TO SAVEPOINT a"
        ));
    }

    /// Issue #1942（SQL-69）: savepoint 系 3 文の受理形と名前の抽出。
    #[test]
    fn savepoint_statements_are_accepted_with_name() {
        for (sql, ctrl, name) in [
            ("SAVEPOINT a", TxnControl::Savepoint, "a"),
            ("savepoint Sp_1", TxnControl::Savepoint, "Sp_1"),
            ("RELEASE a", TxnControl::ReleaseSavepoint, "a"),
            ("RELEASE SAVEPOINT a", TxnControl::ReleaseSavepoint, "a"),
            ("ROLLBACK TO a", TxnControl::RollbackToSavepoint, "a"),
            (
                "ROLLBACK TO SAVEPOINT a",
                TxnControl::RollbackToSavepoint,
                "a",
            ),
            ("ROLLBACK WORK TO a", TxnControl::RollbackToSavepoint, "a"),
            (
                "ROLLBACK TRANSACTION TO SAVEPOINT a",
                TxnControl::RollbackToSavepoint,
                "a",
            ),
            // `savepoint` という名前の savepoint（残りが 1 トークンなら名前）。
            (
                "RELEASE savepoint",
                TxnControl::ReleaseSavepoint,
                "savepoint",
            ),
            (
                "ROLLBACK TO savepoint",
                TxnControl::RollbackToSavepoint,
                "savepoint",
            ),
        ] {
            let v = validated(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
            assert_eq!(v.control, ctrl, "{sql}");
            assert_eq!(v.savepoint_name.as_deref(), Some(name), "{sql}");
        }
    }

    #[test]
    fn malformed_savepoint_statements_are_rejected_with_42601() {
        for sql in [
            "SAVEPOINT",
            "SAVEPOINT a b",
            "SAVEPOINT SAVEPOINT a",
            "SAVEPOINT select",
            "SAVEPOINT 1",
            "RELEASE",
            "RELEASE SAVEPOINT a b",
            "ROLLBACK TO",
            "ROLLBACK TO a AND CHAIN",
            "ABORT TO a",
        ] {
            let err = validated(sql).unwrap_err();
            assert_eq!(err.wire_code(), "42601", "{sql}");
        }
    }

    fn explicit_txn(storage: &crate::storage::Storage) -> (SessionTransaction<'_>, SessionState) {
        let mut txn = SessionTransaction::new(TransactionLimits::default());
        let session = SessionState::default();
        txn.begin(storage, &session).unwrap();
        (txn, session)
    }

    #[test]
    fn savepoint_state_machine_idle_active_failed() {
        let (storage, _guard) = open_test_storage("savepoint-state");
        let mut txn = SessionTransaction::new(TransactionLimits::default());
        // Idle: 25P01・状態不変。
        for r in [
            txn.savepoint("a", &SessionState::default()),
            txn.release_savepoint("a"),
            txn.rollback_to_savepoint("a", &mut SessionState::default()),
        ] {
            assert_eq!(r.unwrap_err().wire_code(), "25P01");
            assert_eq!(txn.status(), TransactionStatus::Idle);
        }
        // Active: push・release、無い名前は 3B001 で Failed。
        let (mut txn, _s) = explicit_txn(&storage);
        txn.savepoint("a", &SessionState::default()).unwrap();
        txn.release_savepoint("a").unwrap();
        assert_eq!(txn.status(), TransactionStatus::InTransaction);
        assert_eq!(txn.release_savepoint("a").unwrap_err().wire_code(), "3B001");
        assert_eq!(txn.status(), TransactionStatus::Failed);
        // Failed: 25P02。
        assert_eq!(
            txn.savepoint("a", &SessionState::default())
                .unwrap_err()
                .wire_code(),
            "25P02"
        );
        assert_eq!(
            txn.rollback_to_savepoint("a", &mut SessionState::default())
                .unwrap_err()
                .wire_code(),
            "25P02"
        );
    }

    /// Issue #3551: 表・索引の見え方の版は DDL・`ROLLBACK TO` で進み、戻らない。DDL を積んでいない間と
    /// COMMIT の後は `None`。別の Tx の版とは一致しない。
    #[test]
    fn catalog_view_advances_and_never_returns_to_a_previous_value() {
        let (storage, _guard) = open_test_storage("catalog-view");
        let (mut txn, _s) = explicit_txn(&storage);
        let mut ss = SessionState::default();
        assert_eq!(txn.catalog_view(), None);
        txn.ensure_writer(&test_ctx()).unwrap();
        txn.mark_ddl_started();
        let v1 = txn.catalog_view().expect("ddl view");
        txn.mark_ddl_started();
        let v2 = txn.catalog_view().expect("ddl view");
        assert_ne!(v1, v2);
        txn.savepoint("a", &ss).unwrap();
        txn.mark_ddl_started();
        let v3 = txn.catalog_view().expect("ddl view");
        txn.rollback_to_savepoint("a", &mut ss).unwrap();
        let v4 = txn.catalog_view().expect("ddl view");
        assert!(
            v4 != v1 && v4 != v2 && v4 != v3,
            "rollback must not reuse a view"
        );
        txn.rollback(&mut ss).unwrap();
        assert_eq!(txn.catalog_view(), None);
        // 同じ接続の次の Tx の版とも一致しない（世代が違う）。
        txn.begin(&storage, &ss).unwrap();
        txn.ensure_writer(&test_ctx()).unwrap();
        txn.mark_ddl_started();
        let next = txn.catalog_view().expect("ddl view");
        assert!(next != v1 && next != v2 && next != v3 && next != v4);
    }

    /// 別の `SessionTransaction` が同数の DDL を積んでも版が一致しない
    /// （`generation` は `new` ごとに 0 から始まるため、インスタンス識別子で区別する）。
    #[test]
    fn catalog_view_differs_across_session_transaction_instances() {
        let (storage, _guard) = open_test_storage("catalog-view-instances");
        let (mut a, _sa) = explicit_txn(&storage);
        a.ensure_writer(&test_ctx()).unwrap();
        a.mark_ddl_started();
        let va = a.catalog_view().expect("ddl view");
        let mut ss = SessionState::default();
        // 書き込みゲートは 1 つなので、a を閉じてから b で同数の DDL を積む。
        a.rollback(&mut ss).unwrap();
        let mut b = SessionTransaction::new(TransactionLimits::default());
        b.begin(&storage, &ss).unwrap();
        b.ensure_writer(&test_ctx()).unwrap();
        b.mark_ddl_started();
        let vb = b.catalog_view().expect("ddl view");
        assert_ne!(va, vb);
    }

    /// Issue #1944: 巻き戻した operation_id は再利用でき、巻き戻していない ID は従来どおり拒否する。
    #[test]
    fn rollback_to_savepoint_releases_operation_ids_after_watermark() {
        let (storage, _guard) = open_test_storage("savepoint-opid");
        let (mut txn, _s) = explicit_txn(&storage);
        let mut ss = SessionState::default();
        txn.check_and_register_statement(Some("op-0")).unwrap();
        txn.savepoint("a", &ss).unwrap();
        txn.check_and_register_statement(Some("op-1")).unwrap();
        txn.rollback_to_savepoint("a", &mut ss).unwrap();
        txn.check_and_register_statement(Some("op-1")).unwrap();
        txn.rollback_to_savepoint("a", &mut ss).unwrap();
        txn.check_and_register_statement(Some("op-1")).unwrap();
        // savepoint より前の ID は巻き戻していないので拒否され、Tx は Failed になる。
        let e = txn.check_and_register_statement(Some("op-0")).unwrap_err();
        assert_eq!(e.wire_code(), "25000");
        assert_eq!(txn.status(), TransactionStatus::Failed);
    }

    /// Issue #1944: RELEASE は登録済み ID を変えない。
    #[test]
    fn release_savepoint_keeps_operation_ids() {
        let (storage, _guard) = open_test_storage("savepoint-opid-release");
        let (mut txn, _s) = explicit_txn(&storage);
        txn.savepoint("a", &SessionState::default()).unwrap();
        txn.check_and_register_statement(Some("op-1")).unwrap();
        txn.release_savepoint("a").unwrap();
        let e = txn.check_and_register_statement(Some("op-1")).unwrap_err();
        assert_eq!(e.wire_code(), "25000");
    }

    /// Issue #1943: writer 取得前の savepoint は成功し、対象は残り新しい側は消える。
    #[test]
    fn rollback_to_restorable_savepoint_succeeds_and_truncates_newer() {
        let (storage, _guard) = open_test_storage("savepoint-rollback-to-ok");
        let (mut txn, _s) = explicit_txn(&storage);
        txn.savepoint("a", &SessionState::default()).unwrap();
        txn.savepoint("b", &SessionState::default()).unwrap();
        txn.rollback_to_savepoint("a", &mut SessionState::default())
            .unwrap();
        assert_eq!(txn.status(), TransactionStatus::InTransaction);
        // 対象自身は残り（2 回目も成功）、新しい側は除かれている。
        txn.rollback_to_savepoint("a", &mut SessionState::default())
            .unwrap();
        assert_eq!(txn.release_savepoint("b").unwrap_err().wire_code(), "3B001");
    }

    /// Issue #2879: 差分を取れない（未知の型のテーブルがある）書き込み後の savepoint は
    /// `Unrestorable` に落ち、`ROLLBACK TO` は `0A000` で Tx を `Failed` にする（fail-closed）。
    /// `SAVEPOINT` 文自体は成功する。失敗後の `COMMIT` は何も確定させない。
    #[test]
    fn post_write_savepoint_with_unknown_table_shape_fails_closed() {
        const UNKNOWN: redb::TableDefinition<u8, u8> = redb::TableDefinition::new("gate_probe");
        let (storage, _guard) = open_test_storage("savepoint-unknown-shape");
        let (mut txn, mut session) = explicit_txn(&storage);
        txn.ensure_writer(&test_ctx()).unwrap();
        {
            let w = txn.write_txn().expect("writer");
            w.open_table(UNKNOWN).unwrap().insert(1, 1).unwrap();
        }
        txn.savepoint("a", &session).unwrap();
        let err = txn.rollback_to_savepoint("a", &mut session).unwrap_err();
        assert_eq!(err.wire_code(), "0A000");
        assert_eq!(txn.status(), TransactionStatus::Failed);
        assert_eq!(txn.commit(&mut session).unwrap_err().wire_code(), "25P02");
        txn.rollback(&mut session).unwrap();
        // 何も確定していない。
        use redb::ReadableDatabase;
        let r = storage.db().begin_read().unwrap();
        assert!(r.open_table(UNKNOWN).is_err());
    }

    /// Issue #2879: 書き込み済みの writer の savepoint は差分を保存し、`ROLLBACK TO` で戻る。
    #[test]
    fn post_write_savepoint_restores_via_image() {
        const PROBE: redb::TableDefinition<&str, u64> =
            redb::TableDefinition::new("table_generation");
        let (storage, _guard) = open_test_storage("savepoint-image");
        let (mut txn, mut session) = explicit_txn(&storage);
        txn.ensure_writer(&test_ctx()).unwrap();
        {
            let w = txn.write_txn().expect("writer");
            w.open_table(PROBE).unwrap().insert("x", 1).unwrap();
        }
        txn.savepoint("a", &session).unwrap();
        {
            let w = txn.write_txn().expect("writer");
            let mut t = w.open_table(PROBE).unwrap();
            t.insert("x", 2).unwrap();
            t.insert("y", 3).unwrap();
        }
        txn.rollback_to_savepoint("a", &mut session).unwrap();
        assert_eq!(txn.status(), TransactionStatus::InTransaction);
        let w = txn.write_txn().expect("writer");
        use redb::ReadableTable;
        let t = w.open_table(PROBE).unwrap();
        assert_eq!(t.get("x").unwrap().unwrap().value(), 1);
        assert!(t.get("y").unwrap().is_none());
    }

    /// 無い名前は `3B001` で Tx を `Failed` にする。
    #[test]
    fn rollback_to_unknown_savepoint_fails_transaction() {
        let (storage, _guard) = open_test_storage("savepoint-rollback-to-unknown");
        let (mut txn, _s) = explicit_txn(&storage);
        assert_eq!(
            txn.rollback_to_savepoint("zz", &mut SessionState::default())
                .unwrap_err()
                .wire_code(),
            "3B001"
        );
        assert_eq!(txn.status(), TransactionStatus::Failed);
    }

    #[test]
    fn savepoints_count_toward_statement_limit() {
        let (storage, _guard) = open_test_storage("savepoint-limit");
        let mut txn = SessionTransaction::new(TransactionLimits {
            max_duration: Duration::from_secs(20),
            max_statements: 2,
        });
        txn.begin(&storage, &SessionState::default()).unwrap();
        txn.savepoint("a", &SessionState::default()).unwrap();
        txn.savepoint("a", &SessionState::default()).unwrap();
        assert_eq!(
            txn.savepoint("a", &SessionState::default())
                .unwrap_err()
                .wire_code(),
            "54000"
        );
        assert_eq!(txn.status(), TransactionStatus::Failed);
    }

    /// SQL-38 (1)・Issue #1938: 4 レベルすべてを `BEGIN`／`BEGIN WORK`／`BEGIN TRANSACTION` で
    /// 受理し、要求レベルを記録する（大小無視）。アクセスモードとの併記も受理する。
    #[test]
    fn begin_isolation_levels_are_accepted() {
        let levels = [
            ("SERIALIZABLE", RequestedIsolationLevel::Serializable),
            ("REPEATABLE READ", RequestedIsolationLevel::RepeatableRead),
            ("read committed", RequestedIsolationLevel::ReadCommitted),
            ("Read Uncommitted", RequestedIsolationLevel::ReadUncommitted),
        ];
        for head in ["BEGIN", "BEGIN WORK", "BEGIN TRANSACTION", "begin"] {
            for (text, expected) in levels {
                let sql = format!("{head} ISOLATION LEVEL {text}");
                let v = validated(&sql).expect(&sql);
                assert_eq!(v.control, TxnControl::Begin, "{sql}");
                assert_eq!(v.isolation_level, Some(expected), "{sql}");
                assert_eq!(v.access_mode, None, "{sql}");
            }
        }
        for sql in [
            "BEGIN ISOLATION LEVEL SERIALIZABLE READ ONLY",
            "BEGIN READ ONLY, ISOLATION LEVEL SERIALIZABLE",
            "BEGIN READ ONLY ISOLATION LEVEL SERIALIZABLE",
        ] {
            let v = validated(sql).expect(sql);
            assert_eq!(
                v.isolation_level,
                Some(RequestedIsolationLevel::Serializable),
                "{sql}"
            );
            assert_eq!(v.access_mode, Some(TxnAccessMode::ReadOnly), "{sql}");
        }
    }

    fn set_txn(sql: &str) -> Result<ValidatedSetTransaction, SqlSurfaceError> {
        validate_set_transaction_tokens(&tokens_of(sql))
    }

    /// `SET TRANSACTION`／`SET SESSION CHARACTERISTICS AS TRANSACTION` の受理形（Issue #1939）。
    #[test]
    fn set_transaction_forms_are_accepted() {
        let v = set_txn("SET TRANSACTION ISOLATION LEVEL SERIALIZABLE, READ ONLY").expect("ok");
        assert_eq!(v.scope, SetTxnScope::Transaction);
        assert_eq!(v.access_mode, Some(TxnAccessMode::ReadOnly));
        assert_eq!(
            v.isolation_level,
            Some(RequestedIsolationLevel::Serializable)
        );
        let v = set_txn("set session characteristics as transaction read write").expect("ok");
        assert_eq!(v.scope, SetTxnScope::SessionDefault);
        assert_eq!(v.access_mode, Some(TxnAccessMode::ReadWrite));
        assert_eq!(v.isolation_level, None);
        assert!(is_set_transaction_head(&tokens_of(
            "SET TRANSACTION READ ONLY"
        )));
        assert!(is_set_transaction_head(&tokens_of(
            "SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY"
        )));
        assert!(!is_set_transaction_head(&tokens_of("SET TIME ZONE 'UTC'")));
        assert!(!is_set_transaction_head(&tokens_of(
            "SET SESSION AUTHORIZATION x"
        )));
    }

    /// 空のモード列・重複・DEFERRABLE・SNAPSHOT・`LOCAL` 付き・`AS` 欠落・末尾の語は `42601`。
    #[test]
    fn set_transaction_malformed_forms_are_rejected() {
        for sql in [
            "SET TRANSACTION",
            "SET TRANSACTION READ ONLY READ WRITE",
            "SET TRANSACTION DEFERRABLE",
            "SET TRANSACTION SNAPSHOT 'x'",
            "SET TRANSACTION READ ONLY foo",
            "SET LOCAL TRANSACTION READ ONLY",
            "SET SESSION CHARACTERISTICS AS TRANSACTION",
            "SET SESSION CHARACTERISTICS TRANSACTION READ ONLY",
            "SET SESSION CHARACTERISTICS AS READ ONLY",
        ] {
            let e = set_txn(sql).expect_err(sql);
            assert_eq!(e.wire_code(), "42601", "{sql}");
        }
    }

    /// 不完全・未知・重複・区切り誤り・未対応の併記・`COMMIT`／`ROLLBACK` への指定は `42601`。
    #[test]
    fn malformed_isolation_level_clauses_are_rejected() {
        for sql in [
            "BEGIN ISOLATION",
            "BEGIN ISOLATION LEVEL",
            "BEGIN ISOLATION LEVEL READ",
            "BEGIN ISOLATION LEVEL REPEATABLE",
            "BEGIN ISOLATION LEVEL FOO",
            "BEGIN ISOLATION SERIALIZABLE",
            "BEGIN LEVEL SERIALIZABLE",
            "BEGIN ISOLATION LEVEL READ WRITE",
            "BEGIN ISOLATION LEVEL SERIALIZABLE ISOLATION LEVEL READ COMMITTED",
            "BEGIN ISOLATION LEVEL SERIALIZABLE ISOLATION LEVEL SERIALIZABLE",
            "BEGIN , ISOLATION LEVEL SERIALIZABLE",
            "BEGIN ISOLATION LEVEL SERIALIZABLE,",
            "BEGIN ISOLATION LEVEL SERIALIZABLE DEFERRABLE",
            "BEGIN ISOLATION LEVEL SERIALIZABLE NOT DEFERRABLE",
            "COMMIT ISOLATION LEVEL SERIALIZABLE",
            "ROLLBACK ISOLATION LEVEL READ COMMITTED",
        ] {
            let err = validated(sql).unwrap_err();
            assert_eq!(err.wire_code(), "42601", "{sql}");
        }
    }

    /// `COMMIT` の commit 自体が失敗した場合は PostgreSQL と同じくロールバック
    /// 扱いとし、`BEGIN` 時点の `SessionState` を復元してから `Idle` へ戻る
    /// 全体世代カウンタを上限値にしておき、commit 直前の
    /// 世代加算（`storage::prepare_generation_bump`）をオーバーフローで失敗させる。
    #[test]
    fn commit_failure_restores_session_state_at_begin_and_returns_to_idle() {
        use crate::catalog::{ColumnDef, ColumnType, TableSchema};
        use crate::sql::mode::SearchMode;
        use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

        let path = unique_db_path("sql31-commit-failure");
        let _cleanup = CleanupGuard(path.clone());
        let storage = crate::storage::Storage::open(&path).expect("open storage");
        storage
            .create_table(&TableSchema::new(
                "documents",
                vec![ColumnDef::new("embedding", ColumnType::Vector(2), false)],
            ))
            .expect("create table");
        {
            let write_txn = storage.db().begin_write().expect("begin_write");
            {
                let mut table = write_txn
                    .open_table(crate::storage::GENERATION_TABLE)
                    .expect("open generation table");
                table
                    .insert("generation", u64::MAX)
                    .expect("set generation");
            }
            write_txn.commit().expect("commit generation");
        }
        let engine = crate::core::EngineCore::from_storage(
            storage,
            Box::new(crate::kernel::CpuScalarProvider),
        );
        let caller = crate::policy::PolicyContext::with_visibilities(
            "tenant-a",
            [
                crate::storage::Visibility::Public,
                crate::storage::Visibility::Private,
            ],
        )
        .expect("valid tenant");
        let mut session = SessionState::default();
        let mut txn = engine.new_session_transaction();

        engine
            .execute_sql_in_txn(
                &caller,
                &mut session,
                &mut txn,
                "SET search_mode = 'precision'",
            )
            .expect("set search_mode before begin");
        engine
            .execute_sql_in_txn(&caller, &mut session, &mut txn, "BEGIN")
            .expect("begin");
        engine
            .execute_sql_in_txn(
                &caller,
                &mut session,
                &mut txn,
                "SET search_mode = 'recall'",
            )
            .expect("set search_mode inside transaction");
        engine
            .execute_sql_in_txn(
                &caller,
                &mut session,
                &mut txn,
                "INSERT INTO documents (id, embedding) VALUES (1, '[1.0, 0.0]') \
                 USING OPERATION_ID 'op-commit-failure'",
            )
            .expect("insert");
        assert_eq!(session.search_mode(), Some(SearchMode::Recall));

        engine
            .execute_sql_in_txn(&caller, &mut session, &mut txn, "COMMIT")
            .expect_err("commit fails on generation overflow");
        assert_eq!(txn.status(), TransactionStatus::Idle);
        assert_eq!(
            session.search_mode(),
            Some(SearchMode::Precision),
            "a failed COMMIT must behave as ROLLBACK and restore the session state"
        );
    }

    /// ERR-7・SQL-38・TASK-333（Issue #2398）: `40001` で `Failed` へ遷移し、
    /// `ROLLBACK` 以外は `25P02`、`ROLLBACK` で復帰でき、副作用が残らない。
    #[test]
    fn serialization_failure_fails_transaction_and_rollback_recovers() {
        use crate::catalog::{ColumnDef, ColumnType, TableSchema};
        use crate::sql::mode::SearchMode;
        use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

        let path = unique_db_path("task333-40001");
        let _cleanup = CleanupGuard(path.clone());
        let storage = crate::storage::Storage::open(&path).expect("open storage");
        storage
            .create_table(&TableSchema::new(
                "documents",
                vec![ColumnDef::new("embedding", ColumnType::Vector(2), false)],
            ))
            .expect("create table");
        let engine = crate::core::EngineCore::from_storage(
            storage,
            Box::new(crate::kernel::CpuScalarProvider),
        );
        let caller = crate::policy::PolicyContext::with_visibilities(
            "tenant-a",
            [
                crate::storage::Visibility::Public,
                crate::storage::Visibility::Private,
            ],
        )
        .expect("valid tenant");
        let mut session = SessionState::default();
        let mut txn = engine.new_session_transaction();
        let insert = "INSERT INTO documents (id, embedding) VALUES (1, '[1.0, 0.0]') \
                      USING OPERATION_ID 'op-40001'";

        // Idle で呼んでも状態は変わらない（エラー値だけ返る）。
        let e = txn.fail_with_serialization_failure();
        assert_eq!(e.wire_code(), "40001");
        assert_eq!(txn.status(), TransactionStatus::Idle);

        engine
            .execute_sql_in_txn(
                &caller,
                &mut session,
                &mut txn,
                "SET search_mode = 'precision'",
            )
            .expect("set before begin");
        engine
            .execute_sql_in_txn(&caller, &mut session, &mut txn, "BEGIN")
            .expect("begin");
        engine
            .execute_sql_in_txn(
                &caller,
                &mut session,
                &mut txn,
                "SET search_mode = 'recall'",
            )
            .expect("set inside");
        engine
            .execute_sql_in_txn(&caller, &mut session, &mut txn, insert)
            .expect("insert");

        let e = txn.fail_with_serialization_failure();
        assert_eq!(e.wire_code(), "40001");
        assert_eq!(
            e.to_string(),
            "could not serialize access due to read/write dependencies among transactions"
        );
        assert_eq!(txn.status(), TransactionStatus::Failed);

        // 冪等: Failed で再度呼んでも Failed のまま。
        let _ = txn.fail_with_serialization_failure();
        assert_eq!(txn.status(), TransactionStatus::Failed);

        for sql in ["SELECT 1", insert, "COMMIT", "not a valid statement"] {
            let err = engine
                .execute_sql_in_txn(&caller, &mut session, &mut txn, sql)
                .expect_err("rejected while failed");
            assert_eq!(err.wire_code(), "25P02", "sql: {sql}");
        }
        assert_eq!(txn.status(), TransactionStatus::Failed);

        engine
            .execute_sql_in_txn(&caller, &mut session, &mut txn, "ROLLBACK")
            .expect("rollback recovers");
        assert_eq!(txn.status(), TransactionStatus::Idle);
        assert_eq!(session.search_mode(), Some(SearchMode::Precision));

        // 副作用なし: 同じ operation_id・同内容の再送が成功する（台帳に記録が無い）。
        engine
            .execute_sql_in_txn(&caller, &mut session, &mut txn, insert)
            .expect("retry with same operation_id succeeds");
        // 次の BEGIN から再開できる。
        engine
            .execute_sql_in_txn(&caller, &mut session, &mut txn, "BEGIN")
            .expect("begin again");
        engine
            .execute_sql_in_txn(&caller, &mut session, &mut txn, "ROLLBACK")
            .expect("rollback");
    }

    #[test]
    fn begin_then_commit_round_trips_through_idle() {
        let limits = TransactionLimits::default();
        let mut txn: SessionTransaction<'static> = SessionTransaction::new(limits);
        assert_eq!(txn.status(), TransactionStatus::Idle);
        // `begin`/`commit`/`rollback` 自体の redb 結線は `core.rs`・wire-server
        // 側の結合テストで検証する（本テストは構文受理のみを対象とする）。
        let _ = &mut txn;
    }

    /// 一時 DB に表を 1 つ作った `Storage` を返すテスト補助（Issue #2399 の単体テスト用）。
    fn open_test_storage(
        tag: &str,
    ) -> (
        crate::storage::Storage,
        crate::test_util::temp_db::CleanupGuard,
    ) {
        use crate::catalog::{ColumnDef, ColumnType, TableSchema};
        use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
        let path = unique_db_path(tag);
        let guard = CleanupGuard(path.clone());
        let storage = crate::storage::Storage::open(&path).expect("open storage");
        storage
            .create_table(&TableSchema::new(
                "documents",
                vec![ColumnDef::new("embedding", ColumnType::Vector(2), false)],
            ))
            .expect("create table");
        (storage, guard)
    }

    /// writer を持つ間だけ、窓に時間の上限の時刻が見える（Issue #4714）。
    #[test]
    fn writer_hold_follows_the_writer() {
        let (storage, _g) = open_test_storage("txn-4714-hold");
        let mut session = SessionState::default();
        let limits = TransactionLimits::default();
        let mut txn = SessionTransaction::new(limits);
        let hold = txn.writer_hold();
        let begin_write = |txn: &mut SessionTransaction<'_>| {
            assert!(hold.deadline().is_none());
            let before = Instant::now();
            txn.ensure_writer(&test_ctx()).expect("ensure writer");
            let deadline = hold.deadline().expect("held");
            assert!(deadline <= Instant::now() + limits.max_duration);
            assert!(deadline + Duration::from_secs(10) > before + limits.max_duration);
        };

        txn.begin(&storage, &session).expect("begin");
        begin_write(&mut txn);
        txn.commit(&mut session).expect("commit");
        assert!(hold.deadline().is_none());

        // `ROLLBACK TO` で戻れる失敗の後も writer を持ち続ける。
        txn.begin(&storage, &session).expect("begin");
        begin_write(&mut txn);
        txn.savepoint("a", &session).expect("savepoint");
        txn.fail();
        assert_eq!(txn.status(), TransactionStatus::Failed);
        assert!(matches!(txn.state, TxnState::FailedRecoverable(_)));
        assert!(hold.deadline().is_some());
        txn.rollback_to_savepoint("a", &mut session).expect("back");
        assert!(hold.deadline().is_some());
        txn.rollback(&mut session).expect("rollback");
        assert!(hold.deadline().is_none());

        txn.begin(&storage, &session).expect("begin");
        begin_write(&mut txn);
        txn.age_for_test(limits.max_duration + Duration::from_secs(1));
        assert!(txn.release_if_expired());
        assert!(hold.deadline().is_none());
        txn.rollback(&mut session).expect("rollback");

        // 暗黙 Tx は開始時から持つ。
        txn.begin_implicit(&storage, &session).expect("begin");
        assert!(hold.deadline().is_some());
        txn.fail();
        assert!(hold.deadline().is_none());

        txn.begin(&storage, &session).expect("begin");
        begin_write(&mut txn);
        drop(txn);
        assert!(hold.deadline().is_none());
    }

    /// 明示 `BEGIN` は読み取りスナップショットだけを保持し writer は取らない。暗黙 Tx は
    /// 開始時に両方を保持する。終了経路の後はどちらも手放す（SQL-31・PERSIST-4・TASK-333、
    /// Issue #2399・#2400）。
    #[test]
    fn begin_holds_snapshot_and_defers_writer() {
        let (storage, _g) = open_test_storage("txn-2400-holds");
        let mut session = SessionState::default();
        let mut txn = SessionTransaction::new(TransactionLimits::default());

        txn.begin(&storage, &session).expect("begin");
        assert!(txn.write_txn().is_none());
        assert!(txn.read_snapshot().is_some());
        txn.commit(&mut session).expect("commit");
        assert!(txn.write_txn().is_none() && txn.read_snapshot().is_none());

        txn.begin(&storage, &session).expect("begin");
        txn.rollback(&mut session).expect("rollback");
        assert!(txn.write_txn().is_none() && txn.read_snapshot().is_none());

        txn.begin(&storage, &session).expect("begin");
        txn.ensure_writer(&test_ctx()).expect("ensure writer");
        assert!(txn.write_txn().is_some() && txn.read_snapshot().is_some());
        txn.fail();
        assert_eq!(txn.status(), TransactionStatus::Failed);
        assert!(txn.write_txn().is_none() && txn.read_snapshot().is_none());
        txn.rollback(&mut session).expect("rollback");

        txn.begin_implicit(&storage, &session)
            .expect("begin_implicit");
        assert!(txn.write_txn().is_some() && txn.read_snapshot().is_some());
        txn.abort_implicit();
        assert!(txn.write_txn().is_none() && txn.read_snapshot().is_none());
    }

    /// `ensure_writer` は冪等で、`Idle`／`Failed` では `XX000` で拒否する（Issue #2400）。
    #[test]
    fn ensure_writer_is_idempotent_and_fail_closed() {
        let (storage, _g) = open_test_storage("txn-2400-ensure");
        let mut session = SessionState::default();
        let mut txn = SessionTransaction::new(TransactionLimits::default());
        assert!(matches!(
            txn.ensure_writer(&test_ctx()),
            Err(SqlSurfaceError::Internal { .. })
        ));
        txn.begin(&storage, &session).expect("begin");
        let before = storage.write_txn_creations();
        txn.ensure_writer(&test_ctx()).expect("first");
        txn.ensure_writer(&test_ctx()).expect("second");
        // 先取りの独立した commit（OID の払い出し）と writer の取得。
        assert_eq!(storage.write_txn_creations(), before + 2);
        // 書き込みなしの COMMIT は成功する。
        txn.commit(&mut session).expect("commit");
        txn.begin(&storage, &session).expect("begin");
        txn.fail();
        assert!(matches!(
            txn.ensure_writer(&test_ctx()),
            Err(SqlSurfaceError::Internal { .. })
        ));
    }

    /// READ ONLY の Tx は `ensure_writer` が `25006` で拒否し、writer を一度も作らない（Issue #1934）。
    #[test]
    fn ensure_writer_in_read_only_txn_is_25006_and_creates_no_writer() {
        let (storage, _g) = open_test_storage("txn-1934-ro-ensure");
        let mut session = SessionState::default();
        let mut txn = SessionTransaction::new(TransactionLimits::default());
        txn.begin_with_mode(&storage, &session, TxnAccessMode::ReadOnly)
            .expect("begin read only");
        assert_eq!(txn.access_mode(), Some(TxnAccessMode::ReadOnly));
        let before = storage.write_txn_creations();
        for nowait in [false, true] {
            assert!(matches!(
                txn.ensure_writer_with(&test_ctx(), nowait),
                Err(SqlSurfaceError::ReadOnlySqlTransaction)
            ));
        }
        assert_eq!(storage.write_txn_creations(), before);
        txn.commit(&mut session).expect("commit");
    }

    /// 別スレッドが gate を持つ間、`ensure_writer` は待機上限超過で `55P03` になり
    /// writer は `None` のまま（`BEGIN` 自体は待たない。Issue #2400）。
    #[test]
    fn ensure_writer_times_out_with_55p03_and_stays_deferred() {
        let (mut storage, _g) = open_test_storage("txn-2400-timeout");
        storage.set_write_lock_wait(Duration::from_millis(50));
        let session = SessionState::default();
        let mut txn = SessionTransaction::new(TransactionLimits::default());
        let holder = storage.begin_write_txn().expect("holder");
        let (tx_done, rx_done) = std::sync::mpsc::channel::<()>();
        std::thread::scope(|scope| {
            let storage = &storage;
            let handle = scope.spawn(move || {
                let mut other = SessionTransaction::new(TransactionLimits::default());
                other.begin(storage, &session).expect("begin does not wait");
                let err = other.ensure_writer(&test_ctx()).expect_err("timeout");
                assert!(matches!(err, SqlSurfaceError::LockNotAvailable));
                assert!(other.write_txn().is_none());
                tx_done.send(()).expect("send");
            });
            rx_done.recv().expect("recv");
            handle.join().expect("join");
        });
        drop(holder);
        txn.begin(&storage, &SessionState::default())
            .expect("begin");
        txn.ensure_writer(&test_ctx())
            .expect("acquire after release");
    }

    /// 暗黙 Tx の `nowait` 開始は、他者が writer を保持していれば待たずに `55P03` になり `Idle` のまま、
    /// 解放後は取得できる（autocommit の `FOR UPDATE NOWAIT`・Issue #2230）。
    #[test]
    fn begin_implicit_nowait_reports_55p03_while_held() {
        let (mut storage, _g) = open_test_storage("txn-2230-nowait");
        // 待機が起きれば上限（長め）まで待つので、即時失敗かどうかを経過時間で区別できる。
        storage.set_write_lock_wait(Duration::from_secs(5));
        let session = SessionState::default();
        let holder = storage.begin_write_txn().expect("holder");
        let started = Instant::now();
        let mut txn = SessionTransaction::new(TransactionLimits::default());
        let err = txn
            .begin_implicit_with(&storage, &session, true)
            .expect_err("nowait");
        assert!(matches!(err, SqlSurfaceError::LockNotAvailable));
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(matches!(txn.status(), TransactionStatus::Idle));
        drop(holder);
        txn.begin_implicit_with(&storage, &session, true)
            .expect("acquire after release");
        assert!(txn.is_implicit_active());
    }

    /// `SKIP LOCKED` の入口（Issue #2231）の取得結果と状態を固定する（SQL-38 (4)）。
    #[test]
    fn try_acquire_returns_false_while_held_without_changing_state() {
        let (mut storage, _g) = open_test_storage("txn-2231-skip");
        storage.set_write_lock_wait(Duration::from_secs(5));
        let session = SessionState::default();
        let holder = storage.begin_write_txn().expect("holder");
        let started = Instant::now();
        // 暗黙 Tx。
        let mut implicit = SessionTransaction::new(TransactionLimits::default());
        assert!(!implicit
            .try_begin_implicit(&storage, &session)
            .expect("try"));
        assert!(matches!(implicit.status(), TransactionStatus::Idle));
        // 明示 Tx。
        let mut txn = SessionTransaction::new(TransactionLimits::default());
        txn.begin(&storage, &session).expect("begin");
        assert!(!txn.try_ensure_writer(&test_ctx()).expect("try"));
        assert!(matches!(txn.status(), TransactionStatus::InTransaction));
        assert!(txn.write_txn().is_none());
        assert!(started.elapsed() < Duration::from_secs(2));
        drop(holder);
        assert!(implicit
            .try_begin_implicit(&storage, &session)
            .expect("try"));
        assert!(implicit.is_implicit_active());
        drop(implicit);
        assert!(txn.try_ensure_writer(&test_ctx()).expect("try"));
        assert!(txn.write_txn().is_some());
        // 取得済みなら再取得せず `Ok(true)`。
        assert!(txn.try_ensure_writer(&test_ctx()).expect("try again"));
    }

    /// `BEGIN` 直後のスナップショットは、新たに開いた確定済み読み取りと同じ世代を指す
    /// （明示 Tx は `BEGIN` で開くため、その時点の確定状態と一致する。Issue #2399・#2400）。
    #[test]
    fn snapshot_matches_committed_state_at_begin() {
        use redb::ReadableDatabase;
        let (storage, _g) = open_test_storage("txn-2399-gen");
        let session = SessionState::default();
        let mut txn = SessionTransaction::new(TransactionLimits::default());
        txn.begin(&storage, &session).expect("begin");
        let read_gen = |r: &redb::ReadTransaction| {
            r.open_table(crate::storage::GENERATION_TABLE)
                .expect("open generation table")
                .get("generation")
                .expect("get")
                .map(|v| v.value())
        };
        let fresh = storage.db().begin_read().expect("begin_read");
        let snapshot = txn.read_snapshot().expect("snapshot");
        assert_eq!(read_gen(snapshot), read_gen(&fresh));
    }

    /// Issue #1945: writer 取得後に記録した書き込みは `ROLLBACK TO` で savepoint 時点へ戻り、
    /// 読み取りは確定スナップショットへ復帰し、全巻き戻し後の `COMMIT` はグローバル世代を進めない。
    #[test]
    fn rollback_to_restores_write_marks_and_commit_keeps_generation() {
        let (storage, _g) = open_test_storage("txn-1945-marks");
        let (mut txn, mut session) = explicit_txn(&storage);
        txn.savepoint("a", &session).unwrap();
        txn.ensure_writer(&test_ctx()).unwrap();
        txn.mark_written("tenant-a", "documents");
        assert!(txn.table_already_written("documents"));
        let before = storage.current_generation().unwrap();
        txn.rollback_to_savepoint("a", &mut session).unwrap();
        assert_eq!(txn.status(), TransactionStatus::InTransaction);
        assert!(txn.dirty_tables().unwrap().is_empty());
        assert!(!txn.table_already_written("documents"));
        // 対象自身は残り、2 回目の巻き戻しも成功する（ハンドルが残っていない）。
        txn.rollback_to_savepoint("a", &mut session).unwrap();
        txn.commit(&mut session).unwrap();
        assert_eq!(storage.current_generation().unwrap(), before);
    }

    /// Issue #1945: 復元後に書き直せば記録が立て直され、`release` は記録を変えない。
    #[test]
    fn release_keeps_write_marks_and_rewrite_after_rollback_marks_again() {
        let (storage, _g) = open_test_storage("txn-1945-release");
        let (mut txn, mut session) = explicit_txn(&storage);
        txn.ensure_writer(&test_ctx()).unwrap();
        txn.mark_written("tenant-a", "documents");
        txn.savepoint("a", &session).unwrap();
        assert!(txn.table_already_written("documents"));
        txn.release_savepoint("a").unwrap();
        assert!(txn.table_already_written("documents"));
        txn.rollback(&mut session).unwrap();

        let (mut txn, mut session) = explicit_txn(&storage);
        txn.savepoint("a", &session).unwrap();
        txn.ensure_writer(&test_ctx()).unwrap();
        txn.mark_written("tenant-a", "documents");
        txn.rollback_to_savepoint("a", &mut session).unwrap();
        txn.mark_written("tenant-a", "documents");
        assert!(txn.table_already_written("documents"));
    }

    /// writer 未取得のまま書き込み記録がある状態は不変条件違反で、COMMIT・dirty 判定とも
    /// fail-closed に倒れ、`session` は `BEGIN` 時点へ復元される（Issue #2399）。
    #[test]
    fn commit_without_writer_but_with_writes_is_fail_closed() {
        use crate::sql::mode::SearchMode;
        let (storage, _g) = open_test_storage("txn-2399-failclosed");
        let mut session = SessionState::default();
        let mut txn = SessionTransaction::new(TransactionLimits::default());
        txn.begin(&storage, &session).expect("begin");
        session.set_search_mode(SearchMode::Recall);
        if let TxnState::Active(active) = &mut txn.state {
            active.has_writes = true;
        }
        assert!(txn.dirty_tables().is_err());
        assert!(txn.table_already_written("documents"));
        let err = txn.commit(&mut session).expect_err("fail-closed");
        assert!(matches!(err, SqlSurfaceError::Internal { .. }));
        assert_eq!(txn.status(), TransactionStatus::Idle);
        assert_eq!(session.search_mode(), None);
    }

    /// writer 未取得で書き込みも無ければ COMMIT は成功して `Idle` へ戻る
    /// （後続 #2400 の「読み取りだけのトランザクション」の形。Issue #2399）。
    #[test]
    fn commit_without_writer_and_without_writes_is_ok() {
        let (storage, _g) = open_test_storage("txn-2399-readonly");
        let mut session = SessionState::default();
        let mut txn = SessionTransaction::new(TransactionLimits::default());
        txn.begin(&storage, &session).expect("begin");
        txn.commit(&mut session).expect("commit");
        assert_eq!(txn.status(), TransactionStatus::Idle);
    }

    /// `ensure_writer` は取得済みなら（NOWAIT でも）ゲートに触れず成功する（SQL-38・Issue #1958）。
    #[test]
    fn ensure_writer_is_noop_when_already_held() {
        let (storage, _g) = open_test_storage("txn-1958-noop");
        let session = SessionState::default();
        let mut txn = SessionTransaction::new(TransactionLimits::default());
        txn.begin(&storage, &session).expect("begin");
        txn.ensure_writer_with(&test_ctx(), false).expect("acquire");
        let created = storage.write_txn_creations();
        txn.ensure_writer_with(&test_ctx(), false)
            .expect("blocking");
        txn.ensure_writer_with(&test_ctx(), true).expect("nowait");
        assert_eq!(storage.write_txn_creations(), created);
        assert!(txn.write_txn().is_some());
    }

    /// writer 未取得なら取得して保持する（待機あり・NOWAIT とも。Issue #1958）。
    #[test]
    fn ensure_writer_acquires_when_absent() {
        for nowait in [false, true] {
            let (storage, _g) = open_test_storage("txn-1958-acquire");
            let session = SessionState::default();
            let mut txn = SessionTransaction::new(TransactionLimits::default());
            txn.begin(&storage, &session).expect("begin");
            if let TxnState::Active(active) = &mut txn.state {
                drop(active.writer.take());
            }
            assert!(txn.write_txn().is_none());
            txn.ensure_writer_with(&test_ctx(), nowait)
                .expect("acquire");
            assert!(txn.write_txn().is_some());
        }
    }

    /// 他のセッションが writer を保持していれば、NOWAIT は即座に、待機ありは上限超過で `55P03`
    /// （Issue #1958）。同期はチャネルで行い時間の大小は表明しない。
    #[test]
    fn ensure_writer_reports_lock_not_available_when_held_elsewhere() {
        let (storage, _g) = open_test_storage("txn-1958-held");
        let storage = storage.with_write_lock_wait(std::time::Duration::from_millis(20));
        let session = SessionState::default();
        let mut txn = SessionTransaction::new(TransactionLimits::default());
        txn.begin(&storage, &session).expect("begin");
        if let TxnState::Active(active) = &mut txn.state {
            drop(active.writer.take());
        }
        let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        std::thread::scope(|scope| {
            let storage_ref = &storage;
            scope.spawn(move || {
                let _held = storage_ref.begin_explicit_write_txn().expect("holder");
                held_tx.send(()).expect("signal");
                let _ = done_rx.recv();
            });
            held_rx.recv().expect("held");
            for nowait in [true, false] {
                let err = txn
                    .ensure_writer_with(&test_ctx(), nowait)
                    .expect_err("held elsewhere");
                assert!(matches!(err, SqlSurfaceError::LockNotAvailable), "{nowait}");
                assert!(txn.write_txn().is_none());
            }
            done_tx.send(()).expect("release");
        });
        txn.ensure_writer_with(&test_ctx(), true)
            .expect("free after release");
    }

    /// `Active` 以外で呼ぶと `XX000`（fail-closed。Issue #1958）。
    #[test]
    fn ensure_writer_outside_transaction_is_internal_error() {
        let mut txn = SessionTransaction::new(TransactionLimits::default());
        assert!(matches!(
            txn.ensure_writer_with(&test_ctx(), false),
            Err(SqlSurfaceError::Internal { .. })
        ));
    }

    /// `redb::ReadTransaction` を持たせても `SessionTransaction` が `Send` のままであること
    /// （wire-server が接続スレッドで保持するため。Issue #2399）。
    #[test]
    fn session_transaction_stays_send() {
        fn assert_send<T: Send>() {}
        assert_send::<SessionTransaction<'static>>();
    }

    /// Issue #3171: psql 由来の末尾 `;` 付き Tx 制御文を受理する。
    #[test]
    fn trailing_semicolon_is_accepted_for_txn_control() {
        for (sql, control) in [
            ("BEGIN;", TxnControl::Begin),
            ("begin ;", TxnControl::Begin),
            ("BEGIN; -- c", TxnControl::Begin),
            ("BEGIN WORK;", TxnControl::Begin),
            ("BEGIN READ ONLY;", TxnControl::Begin),
            ("BEGIN ISOLATION LEVEL SERIALIZABLE;", TxnControl::Begin),
            ("COMMIT;", TxnControl::Commit),
            ("END;", TxnControl::Commit),
            ("ROLLBACK;", TxnControl::Rollback),
            ("ABORT;", TxnControl::Rollback),
            ("START TRANSACTION;", TxnControl::StartTransaction),
            ("SAVEPOINT s1;", TxnControl::Savepoint),
            ("RELEASE s1;", TxnControl::ReleaseSavepoint),
            ("RELEASE SAVEPOINT s1;", TxnControl::ReleaseSavepoint),
            ("ROLLBACK TO s1;", TxnControl::RollbackToSavepoint),
            ("ROLLBACK TO SAVEPOINT s1;", TxnControl::RollbackToSavepoint),
        ] {
            let v = validated(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
            assert_eq!(v.control, control, "{sql}");
        }
        let v = validated("SAVEPOINT s1;").expect("accepted");
        assert_eq!(v.savepoint_name.as_deref(), Some("s1"));
    }

    #[test]
    fn trailing_semicolon_rejects_multiple_or_embedded() {
        for sql in [
            "BEGIN;;",
            "BEGIN; ;",
            "COMMIT;;",
            "SAVEPOINT s1;;",
            "BEGIN; COMMIT",
            "SAVEPOINT;",
            "SAVEPOINT s1 s2;",
            "START TRANSACTION READ ONLY;",
            "BEGIN READ ONLY,;",
        ] {
            let err = validated(sql).expect_err(sql);
            assert_eq!(err.wire_code(), "42601", "{sql}");
        }
    }

    #[test]
    // intentional: docs/design/explicit-transaction.md
    // 根拠: 「末尾 `;` の扱い（Issue #3171）」節。`;` を外したあとも未対応の句は従来どおり 0A000。
    fn trailing_semicolon_keeps_unsupported_forms_rejected() {
        for sql in ["COMMIT AND CHAIN;", "PREPARE TRANSACTION 'x';"] {
            let err = validated(sql).expect_err(sql);
            assert_eq!(err.wire_code(), "0A000", "{sql}");
        }
    }

    #[test]
    fn trailing_semicolon_is_accepted_for_set_transaction() {
        for sql in [
            "SET TRANSACTION READ ONLY;",
            "SET TRANSACTION ISOLATION LEVEL READ COMMITTED;",
            "SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY;",
        ] {
            validate_set_transaction_tokens(&tokens_of(sql))
                .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        }
        for sql in ["SET TRANSACTION;", "SET TRANSACTION READ ONLY;;"] {
            let err = validate_set_transaction_tokens(&tokens_of(sql)).expect_err(sql);
            assert_eq!(err.wire_code(), "42601", "{sql}");
        }
    }

    #[test]
    fn rollback_with_trailing_semicolon_is_allowed_while_failed() {
        assert!(is_rollback_statement("ROLLBACK;"));
        assert!(is_rollback_statement("ABORT;"));
        assert!(is_allowed_while_failed("ROLLBACK TO s1;"));
        assert!(!is_rollback_statement("COMMIT;"));
        for sql in [
            "ROLLBACK",
            "ROLLBACK;",
            "abort work",
            "ROLLBACK TRANSACTION",
        ] {
            assert!(is_plain_rollback_statement(sql), "{sql}");
        }
        for sql in [
            "ROLLBACK AND CHAIN",
            "ROLLBACK foo",
            "ROLLBACK TO a",
            "COMMIT",
            "SELECT 1",
        ] {
            assert!(!is_plain_rollback_statement(sql), "{sql}");
        }
    }

    /// Issue #3726: SCHEMA の DDL の印（`schema_added`・`schema_reshaped`）の立て方。`added` を立てる関数・
    /// `reshaped` を立てる関数を引数で受け、印ごとに同じ検査を回す。
    type SchemaMarkCase = (
        &'static str,
        fn(&mut SessionTransaction<'_>),
        fn(&SessionTransaction<'_>) -> (bool, bool),
    );

    fn schema_mark_cases() -> [SchemaMarkCase; 2] {
        [
            (
                "added",
                |t| t.mark_schema_added(),
                |t| (t.ddl_schema_added(), t.ddl_schema_reshaped()),
            ),
            (
                "reshaped",
                |t| t.mark_schema_reshaped(),
                |t| (t.ddl_schema_reshaped(), t.ddl_schema_added()),
            ),
        ]
    }

    /// 立てた印は `ROLLBACK TO` で戻らない（savepoint が印の前でも後でも）。もう片方の印は立たない。
    #[test]
    fn schema_marks_survive_rollback_to() {
        for (name, mark, read) in schema_mark_cases() {
            for savepoint_after_mark in [false, true] {
                let (storage, _guard) = open_test_storage("schema-mark-rollback-to");
                let (mut txn, _s) = explicit_txn(&storage);
                let mut ss = SessionState::default();
                if savepoint_after_mark {
                    mark(&mut txn);
                    txn.savepoint("a", &ss).unwrap();
                } else {
                    txn.savepoint("a", &ss).unwrap();
                    mark(&mut txn);
                }
                txn.rollback_to_savepoint("a", &mut ss).unwrap();
                assert_eq!(read(&txn), (true, false), "{name} {savepoint_after_mark}");
                assert!(txn.ddl_schema_changed(), "{name} {savepoint_after_mark}");
            }
        }
    }

    /// 2 つの印は独立で、互いを打ち消さず、no-op の巻き戻し（`restore_ddl_started`）でも消えない。
    #[test]
    fn schema_marks_are_independent_and_monotonic() {
        let (storage, _guard) = open_test_storage("schema-mark-independent");
        let (mut txn, _s) = explicit_txn(&storage);
        assert!(!txn.ddl_schema_changed());
        txn.mark_schema_added();
        txn.mark_schema_reshaped();
        let snap = txn.mark_ddl_started();
        txn.restore_ddl_started(snap);
        assert!(txn.ddl_schema_added());
        assert!(txn.ddl_schema_reshaped());
        assert!(txn.ddl_schema_changed());
    }

    /// Issue #4339: SCHEMA を作り変えた Tx の文を write txn で解決する状態は、SCHEMA の作り変えだけを積んだ Tx に限る。
    #[test]
    fn reshaped_resolution_state_closes_on_name_removing_and_guarded_marks() {
        type Mark = fn(&mut SessionTransaction<'_>);
        let (storage, _guard) = open_test_storage("reshaped-resolution-none");
        let (mut txn, _s) = explicit_txn(&storage);
        txn.mark_schema_added();
        assert!(!txn.ddl_reshaped_resolution_open(), "added only");
        txn.mark_schema_reshaped();
        assert!(txn.ddl_reshaped_resolution_open());
        let closing: [(&str, Mark); 6] = [
            ("renamed", |t| t.mark_ddl_renamed()),
            ("column_renamed", |t| t.mark_ddl_column_renamed()),
            ("column_dropped", |t| t.mark_ddl_column_dropped()),
            ("recreated", |t| t.mark_ddl_recreated()),
            ("removed", |t| t.mark_ddl_done(true, Vec::new())),
            ("guarded", |t| {
                t.mark_ddl_guarded(GuardedKind::Trigger);
            }),
        ];
        for (name, mark) in closing {
            let (storage, _guard) = open_test_storage("reshaped-resolution-closed");
            let (mut txn, _s) = explicit_txn(&storage);
            txn.mark_schema_reshaped();
            mark(&mut txn);
            assert!(!txn.ddl_reshaped_resolution_open(), "{name}");
        }
    }

    /// Issue #3749: 「追加した SCHEMA の配下へ作成した」印は単調で、`ROLLBACK TO` でも no-op の巻き戻しでも戻らず、
    /// 他の SCHEMA の印を立てない。
    #[test]
    fn schema_added_then_populated_mark_is_monotonic() {
        let (storage, _guard) = open_test_storage("schema-populated-mark");
        let (mut txn, _s) = explicit_txn(&storage);
        let mut ss = SessionState::default();
        assert!(!txn.ddl_schema_added_then_populated());
        txn.savepoint("a", &ss).unwrap();
        txn.mark_schema_added_then_populated();
        txn.rollback_to_savepoint("a", &mut ss).unwrap();
        let snap = txn.mark_ddl_started();
        txn.restore_ddl_started(snap);
        assert!(txn.ddl_schema_added_then_populated());
        assert!(!txn.ddl_schema_changed());
    }

    /// `ddl_trigger_only` は `{Trigger}` だけのときに真で、他の印・DDL が混ざると偽。
    #[test]
    fn trigger_only_requires_exactly_that_mark() {
        let (storage, _guard) = open_test_storage("trigger-only");
        let (mut txn, mut ss) = explicit_txn(&storage);
        assert!(!txn.ddl_trigger_only());
        txn.savepoint("a", &ss).unwrap();
        txn.mark_ddl_guarded(GuardedKind::Trigger);
        assert!(txn.ddl_trigger_only());
        assert!(!txn.ddl_acl_writer_wired());
        txn.rollback_to_savepoint("a", &mut ss).unwrap();
        assert!(!txn.ddl_trigger_only());
        for other in ALL_KINDS.iter().filter(|k| **k != GuardedKind::Trigger) {
            txn.mark_ddl_guarded(GuardedKind::Trigger);
            txn.mark_ddl_guarded(*other);
            assert!(!txn.ddl_trigger_only(), "{other:?}");
            txn.rollback_to_savepoint("a", &mut ss).unwrap();
        }
        txn.mark_ddl_guarded(GuardedKind::Trigger);
        txn.mark_ddl_started();
        assert!(!txn.ddl_trigger_only());
        txn.rollback_to_savepoint("a", &mut ss).unwrap();
    }

    /// 印の集合と DDL の状態から、単位の表を使わずに期待値を求める独立の参照モデル。
    /// 返り値は `Option<(clean, open, acl_reads_writer, copy_needs_classified_target)>`（`None` は結線しない）。
    fn wiring_reference(kinds: &[GuardedKind], state: &str) -> Option<(bool, bool, bool, bool)> {
        use GuardedKind::*;
        if kinds.is_empty() {
            return None;
        }
        let open = state != "removed";
        let policy_only = kinds.iter().all(|k| *k == Policy);
        if !open && !policy_only {
            return None;
        }
        let acl = kinds.iter().any(|k| matches!(k, Privilege | Role | Owner));
        let usage = kinds.contains(&SchemaUsage);
        let trig = kinds.contains(&Trigger);
        let func = kinds.contains(&Function);
        Some((
            state == "clean",
            open,
            open && (acl || usage),
            acl || trig || func,
        ))
    }

    /// 全 128 の印の集合 × DDL の状態で、結線の有無と能力が参照モデルと一致する。
    /// `Policy` だけの和は従来どおり、`removed` でも結線する（回帰なし）。
    #[test]
    fn guarded_wiring_matches_reference_for_every_set() {
        let (storage, _guard) = open_test_storage("guarded-wiring-reference");
        type Dirty = (&'static str, fn(&mut SessionTransaction<'_>));
        let dirty: [Dirty; 6] = [
            ("clean", |_| {}),
            ("relations", |t| {
                t.mark_ddl_started();
            }),
            ("schema_added", |t| t.mark_schema_added()),
            ("removed", |t| {
                t.mark_ddl_started();
                t.mark_ddl_done(true, Vec::new());
            }),
            ("dropped", |t| t.mark_ddl_dropped()),
            ("renamed", |t| t.mark_ddl_renamed()),
        ];
        for (name, dirty_fn) in dirty {
            for bits in 0u8..128 {
                let (mut txn, _ss) = explicit_txn(&storage);
                let kinds: Vec<GuardedKind> = ALL_KINDS
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| bits >> i & 1 == 1)
                    .map(|(_, k)| *k)
                    .collect();
                for k in &kinds {
                    txn.mark_ddl_guarded(*k);
                }
                dirty_fn(&mut txn);
                let ctx = format!("{name} {kinds:?}");
                let got = txn.guarded_wiring();
                let want = wiring_reference(&kinds, name);
                assert_eq!(got.is_some(), want.is_some(), "{ctx}");
                if let (Some(g), Some((clean, open, reads, copy))) = (got, want) {
                    assert_eq!(g.is_clean(), clean, "{ctx}");
                    assert_eq!(g.is_open(), open, "{ctx}");
                    assert_eq!(g.copy_needs_classified_target(), copy, "{ctx}");
                    assert_eq!(txn.ddl_acl_writer_wired(), reads, "{ctx}");
                }
                if want.is_none() {
                    assert!(!txn.ddl_acl_writer_wired(), "{ctx}");
                }
                let only = |k: fn(GuardedKind) -> bool| {
                    !kinds.is_empty() && kinds.iter().all(|x| k(*x)) && name == "clean"
                };
                assert_eq!(
                    txn.ddl_schema_usage_only(),
                    only(|k| k == GuardedKind::SchemaUsage),
                    "{ctx}"
                );
                assert_eq!(
                    txn.ddl_acl_catalog_only(),
                    only(|k| matches!(
                        k,
                        GuardedKind::Privilege | GuardedKind::Role | GuardedKind::Owner
                    )),
                    "{ctx}"
                );
                assert_eq!(
                    txn.ddl_trigger_only(),
                    only(|k| k == GuardedKind::Trigger),
                    "{ctx}"
                );
            }
        }
    }

    /// 名前付きの組が期待どおり開閉する（混在は結線・未結線の `Function` は閉じる）。
    #[test]
    fn guarded_wiring_named_combinations() {
        use GuardedKind::*;
        let (storage, _guard) = open_test_storage("guarded-wiring-named");
        let cases: [(&[GuardedKind], bool, bool); 14] = [
            (&[Privilege], true, true),
            (&[Policy], true, false),
            (&[Trigger], true, false),
            (&[SchemaUsage], true, true),
            (&[Privilege, Policy], true, true),
            (&[Trigger, Role], true, true),
            (&[SchemaUsage, Privilege], true, true),
            (&[SchemaUsage, Trigger, Policy], true, true),
            (&[Function], true, false),
            (&[Privilege, Function], true, true),
            (&[Policy, Function], true, false),
            (&[Trigger, Function], true, false),
            (&[SchemaUsage, Function], true, true),
            (
                &[Privilege, Role, Owner, Policy, Trigger, SchemaUsage],
                true,
                true,
            ),
        ];
        for (kinds, wired, writer) in cases {
            let (mut txn, _ss) = explicit_txn(&storage);
            for k in kinds {
                txn.mark_ddl_guarded(*k);
            }
            assert_eq!(txn.guarded_wiring().is_some(), wired, "{kinds:?}");
            assert_eq!(txn.ddl_acl_writer_wired(), writer, "{kinds:?}");
        }
        // 関数 DDL と同居する混在も結線する（レジストリと関数 EXECUTE の拒否集合は write txn から引く）。
        for (kind, wired) in [(Policy, true), (Privilege, true), (Trigger, true)] {
            let (mut txn, _ss) = explicit_txn(&storage);
            txn.mark_ddl_guarded(kind);
            txn.mark_function_written("t");
            assert_eq!(txn.guarded_wiring().is_some(), wired, "{kind:?}");
        }
        // `ROLLBACK TO` で後の印を戻すと和も戻る。
        let (mut txn, mut ss) = explicit_txn(&storage);
        txn.mark_ddl_guarded(Privilege);
        txn.savepoint("a", &ss).unwrap();
        txn.mark_ddl_guarded(Function);
        assert!(txn
            .guarded_wiring()
            .is_some_and(|w| w.copy_needs_classified_target()));
        txn.rollback_to_savepoint("a", &mut ss).unwrap();
        assert!(txn
            .guarded_wiring()
            .is_some_and(|w| w.copy_needs_classified_target()));
    }

    /// 各単位の kinds は互いに素（単位が高々 1 つに定まる前提）。
    #[test]
    fn guarded_unit_kinds_are_disjoint() {
        for (i, a) in GUARDED_UNITS.iter().enumerate() {
            for b in GUARDED_UNITS.iter().skip(i + 1) {
                assert!(!a.kinds().within(b.kinds()), "{a:?} {b:?}");
                assert_eq!(
                    a.kinds().union(b.kinds()).0.count_ones(),
                    a.kinds().0.count_ones() + b.kinds().0.count_ones()
                );
            }
        }
    }

    /// 印は `ActiveTxn` と寿命を共にし、COMMIT・ROLLBACK の後の次の Tx には持ち越されない。
    #[test]
    fn schema_marks_clear_with_the_transaction() {
        for (name, mark, _read) in schema_mark_cases() {
            let (storage, _guard) = open_test_storage("schema-mark-lifetime");
            let (mut txn, mut session) = explicit_txn(&storage);
            mark(&mut txn);
            assert!(txn.ddl_schema_changed(), "{name}");
            txn.rollback(&mut session).unwrap();
            assert!(!txn.ddl_schema_changed(), "{name} after rollback");
            txn.begin(&storage, &session).unwrap();
            assert!(!txn.ddl_schema_changed(), "{name} fresh txn");
            mark(&mut txn);
            txn.commit(&mut session).unwrap();
            assert!(!txn.ddl_schema_changed(), "{name} after commit");
        }
    }

    const ALL_KINDS: [GuardedKind; 7] = [
        GuardedKind::SchemaUsage,
        GuardedKind::Privilege,
        GuardedKind::Role,
        GuardedKind::Owner,
        GuardedKind::Policy,
        GuardedKind::Trigger,
        GuardedKind::Function,
    ];

    fn marks_of(txn: &SessionTransaction<'_>) -> Vec<GuardedKind> {
        let marks = txn.guarded_marks();
        ALL_KINDS
            .into_iter()
            .filter(|k| marks.contains(*k))
            .collect()
    }

    /// `is_subset_of` が、全 128 集合の組で素朴な定義（各種別の包含）と一致する。
    #[test]
    fn guarded_marks_subset_matches_naive_definition() {
        let set = |bits: u8| {
            let mut m = GuardedMarks::EMPTY;
            for (i, k) in ALL_KINDS.into_iter().enumerate() {
                if bits >> i & 1 == 1 {
                    m.insert(k);
                }
            }
            m
        };
        for a in 0u8..128 {
            assert!(GuardedMarks::EMPTY.is_subset_of(set(a)));
            for b in 0u8..128 {
                let naive = ALL_KINDS
                    .into_iter()
                    .all(|k| !set(a).contains(k) || set(b).contains(k));
                assert_eq!(set(a).is_subset_of(set(b)), naive, "{a:#b} {b:#b}");
            }
        }
        assert_eq!(GuardedMarks::EMPTY, GuardedMarks::default());
    }

    /// 種別ごとに、その種別だけが立ち、和（`has_guarded_ddl`）が真になる。
    #[test]
    fn guarded_kinds_are_marked_independently() {
        for kind in ALL_KINDS {
            let (storage, _guard) = open_test_storage("guarded-kind-single");
            let (mut txn, _s) = explicit_txn(&storage);
            assert!(!txn.has_guarded_ddl());
            txn.mark_ddl_guarded(kind);
            assert_eq!(marks_of(&txn), vec![kind]);
            assert!(txn.has_guarded_ddl());
        }
    }

    /// `ROLLBACK TO` は savepoint の時点の集合へ戻す（前に立てた種別は残り、後に立てた種別は消える）。
    #[test]
    fn guarded_marks_return_to_the_savepoint_set() {
        let cases: [(&[GuardedKind], &[GuardedKind]); 3] = [
            (&[GuardedKind::Role], &[]),
            (&[], &[GuardedKind::Role]),
            (&[GuardedKind::Role], &[GuardedKind::Policy]),
        ];
        for (before, after) in cases {
            let (storage, _guard) = open_test_storage("guarded-rollback-to");
            let (mut txn, _s) = explicit_txn(&storage);
            let mut ss = SessionState::default();
            for k in before {
                txn.mark_ddl_guarded(*k);
            }
            txn.savepoint("a", &ss).unwrap();
            for k in after {
                txn.mark_ddl_guarded(*k);
            }
            txn.rollback_to_savepoint("a", &mut ss).unwrap();
            assert_eq!(marks_of(&txn), before.to_vec(), "{before:?} {after:?}");
        }
    }

    /// no-op の巻き戻しは集合ごと戻る（先に立てた種別は消えず、no-op の種別は残らない）。
    #[test]
    fn guarded_noop_restore_returns_the_whole_set() {
        let (storage, _guard) = open_test_storage("guarded-noop-restore");
        let (mut txn, _s) = explicit_txn(&storage);
        txn.mark_ddl_guarded(GuardedKind::Policy);
        let snap = txn.mark_ddl_guarded(GuardedKind::Role);
        assert_eq!(marks_of(&txn).len(), 2);
        txn.restore_ddl_started(snap);
        assert_eq!(marks_of(&txn), vec![GuardedKind::Policy]);
    }

    /// `ddl_schema_usage_only` は `{SchemaUsage}` だけのときに真で、他の印・DDL が 1 つでも混ざると偽。
    #[test]
    fn schema_usage_only_requires_exactly_that_mark() {
        let (storage, _guard) = open_test_storage("usage-only");
        let (mut txn, mut ss) = explicit_txn(&storage);
        assert!(!txn.ddl_schema_usage_only());
        txn.savepoint("a", &ss).unwrap();
        txn.mark_ddl_guarded(GuardedKind::SchemaUsage);
        assert!(txn.ddl_schema_usage_only());
        txn.rollback_to_savepoint("a", &mut ss).unwrap();
        assert!(!txn.ddl_schema_usage_only());
        for other in ALL_KINDS.iter().filter(|k| **k != GuardedKind::SchemaUsage) {
            txn.mark_ddl_guarded(GuardedKind::SchemaUsage);
            txn.mark_ddl_guarded(*other);
            assert!(!txn.ddl_schema_usage_only(), "{other:?}");
            txn.rollback_to_savepoint("a", &mut ss).unwrap();
        }
        txn.mark_ddl_guarded(GuardedKind::SchemaUsage);
        txn.mark_ddl_started();
        assert!(!txn.ddl_schema_usage_only());
        txn.mark_schema_added();
        txn.rollback_to_savepoint("a", &mut ss).unwrap();
    }

    /// `ddl_acl_catalog_only` は `{Privilege, Role, Owner}` の非空の部分集合のときだけ真で、他の印・DDL が混ざると偽。
    /// `ddl_acl_writer_wired` は USAGE だけの形との和。
    #[test]
    fn acl_catalog_only_requires_subset_of_acl_kinds() {
        let (storage, _guard) = open_test_storage("acl-catalog-only");
        let (mut txn, mut ss) = explicit_txn(&storage);
        assert!(!txn.ddl_acl_catalog_only());
        assert!(!txn.ddl_acl_writer_wired());
        txn.savepoint("a", &ss).unwrap();
        for mask in 1u32..(1 << ALL_KINDS.len()) {
            let kinds: Vec<GuardedKind> = ALL_KINDS
                .iter()
                .enumerate()
                .filter(|(i, _)| mask & (1 << i) != 0)
                .map(|(_, k)| *k)
                .collect();
            for k in &kinds {
                txn.mark_ddl_guarded(*k);
            }
            let expected = kinds.iter().all(|k| {
                matches!(
                    k,
                    GuardedKind::Privilege | GuardedKind::Role | GuardedKind::Owner
                )
            });
            assert_eq!(txn.ddl_acl_catalog_only(), expected, "{kinds:?}");
            txn.rollback_to_savepoint("a", &mut ss).unwrap();
        }
        txn.mark_ddl_guarded(GuardedKind::Privilege);
        txn.mark_ddl_guarded(GuardedKind::Role);
        assert!(txn.ddl_acl_catalog_only());
        txn.mark_ddl_started();
        assert!(!txn.ddl_acl_catalog_only());
        txn.rollback_to_savepoint("a", &mut ss).unwrap();
        txn.mark_ddl_guarded(GuardedKind::SchemaUsage);
        assert!(txn.ddl_acl_writer_wired());
    }

    /// 印は `ActiveTxn` と寿命を共にし、ROLLBACK の後の次の Tx には持ち越されない（COMMIT は writer が要るため結合側）。
    #[test]
    fn guarded_marks_clear_with_the_transaction() {
        let (storage, _guard) = open_test_storage("guarded-lifetime");
        let (mut txn, mut session) = explicit_txn(&storage);
        txn.mark_ddl_guarded(GuardedKind::Trigger);
        txn.rollback(&mut session).unwrap();
        assert!(!txn.has_guarded_ddl());
        txn.begin(&storage, &session).unwrap();
        assert!(!txn.has_guarded_ddl());
    }

    fn section_txn(
        storage: &crate::storage::Storage,
        limits: TransactionLimits,
    ) -> (SessionTransaction<'_>, SessionState) {
        let mut txn = SessionTransaction::new(limits);
        let session = SessionState::default();
        assert!(txn
            .begin_sync_section(storage, &session, SectionWriterWait::Block)
            .expect("begin section"));
        (txn, session)
    }

    /// 区間 Tx は `Idle` からだけ始まり、writer を保持し、`Message` の範囲では受理しない制御文を受理する。
    #[test]
    fn sync_section_begin_commit_and_rollback() {
        let (storage, _g) = open_test_storage("txn-4321-basic");
        let (mut txn, mut session) = section_txn(&storage, TransactionLimits::default());
        assert!(txn.is_sync_section_active() && txn.is_implicit_active());
        assert!(txn.write_txn().is_some(), "writer is held from the start");
        // 二重開始は `XX000`（状態は変えない）。
        let again = txn.begin_sync_section(&storage, &session, SectionWriterWait::Block);
        assert!(matches!(again, Err(SqlSurfaceError::Internal { .. })));
        assert!(txn.is_sync_section_active());
        txn.commit(&mut session).expect("COMMIT in section");
        assert_eq!(txn.status(), TransactionStatus::Idle);

        // ROLLBACK は区間開始時点のセッションへ戻る。
        let (mut txn, mut session) = section_txn(&storage, TransactionLimits::default());
        txn.rollback(&mut session).expect("ROLLBACK in section");
        assert_eq!(txn.status(), TransactionStatus::Idle);
        assert!(txn.write_txn().is_none());
    }

    /// `BEGIN` は writer を保持したまま明示 Tx へ昇格し、`READ ONLY` は昇格後の書き込みを禁じるだけで区間を保つ。
    #[test]
    fn sync_section_begin_promotes_keeping_the_writer() {
        let (storage, _g) = open_test_storage("txn-4321-promote");
        let (mut txn, session) = section_txn(&storage, TransactionLimits::default());
        txn.begin_with_modes(&storage, &session, TxnAccessMode::ReadWrite, None)
            .expect("promote");
        assert_eq!(txn.status(), TransactionStatus::InTransaction);
        assert!(!txn.is_implicit_active() && !txn.is_sync_section_active());
        assert!(txn.write_txn().is_some(), "writer survives promotion");
        let mut session = session;
        txn.commit(&mut session).expect("explicit commit");
        assert_eq!(txn.status(), TransactionStatus::Idle);

        let (mut txn, session) = section_txn(&storage, TransactionLimits::default());
        txn.begin_with_modes(&storage, &session, TxnAccessMode::ReadOnly, None)
            .expect("promote read only");
        assert_eq!(txn.access_mode(), Some(TxnAccessMode::ReadOnly));
        assert!(txn.write_txn().is_some());
    }

    /// `Message` の範囲の暗黙 Tx は従来どおり `BEGIN`・`COMMIT`・`ROLLBACK` を `XX000` で拒否する。
    #[test]
    fn message_scope_implicit_still_rejects_control_statements() {
        let (storage, _g) = open_test_storage("txn-4321-message");
        let session = SessionState::default();
        for which in 0..3 {
            let mut txn = SessionTransaction::new(TransactionLimits::default());
            let mut s = session.clone();
            txn.begin_implicit(&storage, &session).expect("implicit");
            let err = match which {
                0 => txn
                    .begin_with_modes(&storage, &session, TxnAccessMode::ReadWrite, None)
                    .expect_err("begin"),
                1 => txn.commit(&mut s).expect_err("commit"),
                _ => txn.rollback(&mut s).expect_err("rollback"),
            };
            assert!(matches!(err, SqlSurfaceError::Internal { .. }), "{which}");
            assert_eq!(txn.status(), TransactionStatus::Idle);
        }
    }

    /// 持続時間の上限を過ぎた区間 Tx は `Idle` へ戻り、期限切れの印が 1 回だけ立つ。印は次の開始で下りる。
    #[test]
    fn sync_section_expiry_sets_a_one_shot_mark() {
        let (storage, _g) = open_test_storage("txn-4321-expired");
        let limits = TransactionLimits {
            max_duration: Duration::from_millis(1),
            ..TransactionLimits::default()
        };
        let (mut txn, session) = section_txn(&storage, limits);
        std::thread::sleep(Duration::from_millis(20));
        assert!(txn.release_if_expired());
        assert_eq!(txn.status(), TransactionStatus::Idle);
        assert!(txn.write_txn().is_none(), "writer released");
        assert!(txn.take_implicit_expired());
        assert!(!txn.take_implicit_expired());

        assert!(txn
            .begin_sync_section(&storage, &session, SectionWriterWait::Block)
            .expect("begin"));
        std::thread::sleep(Duration::from_millis(20));
        assert!(txn.release_if_expired());
        txn.begin_sync_section(&storage, &session, SectionWriterWait::Block)
            .expect("begin again");
        assert!(!txn.take_implicit_expired(), "mark cleared on begin");
    }

    /// 区間 Tx の `SKIP LOCKED` は他者が writer を保持していれば Tx を作らず、`NOWAIT` は `55P03`。
    #[test]
    fn sync_section_honors_row_lock_wait_policies() {
        let (mut storage, _g) = open_test_storage("txn-4321-wait");
        storage.set_write_lock_wait(Duration::from_secs(5));
        let session = SessionState::default();
        let holder = storage.begin_write_txn().expect("holder");
        let mut txn = SessionTransaction::new(TransactionLimits::default());
        assert!(!txn
            .begin_sync_section(&storage, &session, SectionWriterWait::SkipLocked)
            .expect("skip locked"));
        assert_eq!(txn.status(), TransactionStatus::Idle);
        let err = txn
            .begin_sync_section(&storage, &session, SectionWriterWait::NoWait)
            .expect_err("nowait");
        assert!(matches!(err, SqlSurfaceError::LockNotAvailable));
        drop(holder);
        assert!(txn
            .begin_sync_section(&storage, &session, SectionWriterWait::NoWait)
            .expect("after release"));
    }
}
