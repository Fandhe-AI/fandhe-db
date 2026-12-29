//! カーソル（`DECLARE`/`FETCH`/`MOVE`/`CLOSE`。WIRE-15・TASK-218・WIRE-27）の構文受理と
//! セッション内保持状態を提供する。
//!
//! 内側 SELECT（集計・広域取得・JOIN〔CTE 入力を含む〕・集合演算に限る）の構造検証は
//! [`crate::sql::allowlist::validate_cursor_query_tokens`] へ委譲する（第 2 のパーサを作らない）。
//! 本モジュールは (1) `DECLARE`/`FETCH`/`MOVE`/`CLOSE` 自体の規範形トークン検証
//! （`FETCH`/`MOVE` は向きの文法を共有）、(2) カーソル名の識別子検証、(3) 確定済み
//! [`crate::sql::exec::QueryResult`] を保持・払い出す [`CursorRegistry`] を担う。
//!
//! カーソルの実体は `DECLARE` 時点で内側 SELECT を 1 回だけ実行した行集合（INSENSITIVE。
//! 以降の自トランザクションの書き込みで変わらない）で、`FETCH` は位置（`CursorPosition`）を
//! 動かして払い出すだけで再実行しない。寿命はトランザクションと一致し
//! （[`crate::sql::transaction::ActiveTxn`] に埋め込まれ、`COMMIT`／`ROLLBACK`／`fail`／
//! 期限切れ／接続断で `Drop` により消える）、漏れる経路を持たない。
//! 判断記録は `docs/design/sql-cursor.md` 参照。

use crate::sql::allowlist::{SqlSurfaceError, Statement, TableLookup};
use crate::sql::exec::{Cell, QueryResult};
use crate::sql::lexer::{Keyword, Token};

/// 接続（セッション）が同時に開けるカーソル数の上限（実装既定値。
/// `docs/design/sql-cursor.md` 参照。内側 SELECT を実行する**前**に判定する）。
pub const MAX_CURSORS_PER_SESSION: usize = 16;

/// セッション内でカーソルが保持する確定済み行の合計バイト数上限（実装既定値）。
/// `wire-server::limits::MAX_SUSPENDED_PORTAL_BYTES_PER_SESSION` と同じ
/// 16 MiB を採用する（同じ「未読のまま保持され続ける応答データを有界にする」
/// 設計根拠）。
pub const MAX_CURSOR_BYTES_PER_SESSION: usize = 16 * 1024 * 1024;

/// FETCH の件数指定（Issue #3174・WIRE-15）。`ALL` を sentinel の `usize` で
/// 表さず明示的に区別し、上限判定を実行時（[`CursorRegistry::fetch`]）へ寄せる。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchCount {
    /// `validate_search_limit_with` 検証済みの件数（`NEXT` は 1）。
    Rows(usize),
    /// `ALL`／`FORWARD ALL`: 残り全行。上限は実行時に判定する。
    All,
}

/// FETCH の向き（Issue #3335・WIRE-27 (1)(2)）。構文解析段（[`validate_fetch_tokens`]）が
/// 生成し、実行段（`core.rs` の `Fetch` 実行アーム）が [`CursorRegistry::fetch`] へ渡す。
/// 位置の計算・NO SCROLL の拒否判定は [`CursorPosition`] が担う（構文と意味を分離する）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchDirection {
    /// 前方向に進む。`NEXT`・`FETCH n`・`FORWARD [n]`・`FETCH ALL`・`FORWARD ALL`・`BACKWARD -n`。
    Forward(FetchCount),
    /// 逆方向に戻る（降順で返す）。`PRIOR`・`BACKWARD [n]`・`BACKWARD ALL`・`FETCH -n`・`FORWARD -n`。
    Backward(FetchCount),
    /// 件数 0。位置を動かさず現在の行を返す（行の上でなければ 0 行）。`FETCH 0`・`FORWARD 0`・
    /// `RELATIVE 0`（`backward: false`）と `BACKWARD 0`（`backward: true`）。`backward` は
    /// NO SCROLL の判定にだけ使う（`BACKWARD 0` は常に拒否）。
    Current {
        /// `BACKWARD 0` かどうか。
        backward: bool,
    },
    /// 絶対位置。`ABSOLUTE k`・`FIRST`（1）・`LAST`（-1）。負は末尾から数える。0 は先頭の前。
    Absolute(i64),
    /// 相対位置（0 以外）。`RELATIVE k`。途中の行は返さず移動先の 1 行だけを返す。
    Relative(i64),
}

/// `DECLARE` の `SCROLL`／`NO SCROLL` 指定（Issue #3334・WIRE-27 (2)）。指定なしは
/// [`CursorScroll::NoScroll`] と同じ扱い（PG は計画により指定なしでも逆方向を許すが、
/// 本 DB は許さない。意図した差。`docs/design/sql-cursor.md` 参照）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CursorScroll {
    /// 前方向のみ（`NO SCROLL`・指定なし）。逆方向の取得は `55000`。
    #[default]
    NoScroll,
    /// 逆方向の取得を許す（`SCROLL`）。
    Scroll,
}

/// `DECLARE`/`FETCH`/`CLOSE`（許可リスト検証済み。TASK-218・WIRE-15）。
///
/// `Declare` の `query` は集計 `SELECT`（[`Statement::Aggregate`]）・広域取得
/// `SELECT`（[`Statement::Scan`]）・JOIN（[`Statement::Join`]。CTE 入力を含む）・集合演算
/// （[`Statement::SetOperation`]）のいずれかとして構造検証を通ったトークン列に
/// 限る（構造検証段で保証済み。実行時の再検証でも同じ制約を再確認する）。
#[derive(Debug, Clone, PartialEq)]
pub enum CursorStatement {
    Declare {
        name: String,
        /// `FOR` より後ろの内側 SELECT のトークン列（構文解析段では
        /// [`AlwaysExistsLookup`] による構造検証のみを通したもの）。実カタログ
        /// との照合——テーブル存在確認・ビュー展開（TABLE-18・SQL-23）——は
        /// `Active` なトランザクション内で [`validate_declare_inner`] を実
        /// カタログに対して再実行する時点まで遅延する（構造検証段の結果を保持すると、
        /// ビュー名がテーブル名として残り実行時に `UndefinedTable` になるため）。
        query: Vec<Token>,
        /// `SCROLL`／`NO SCROLL` 指定（指定なしは [`CursorScroll::NoScroll`]）。
        scroll: CursorScroll,
        /// `WITH HOLD` 指定（`WITHOUT HOLD`・指定なしは `false`）。BREAKING CHANGE: 公開 enum の
        /// variant へのフィールド追加（構築側の更新が必要。`..` 付きの照合は影響を受けない）。
        hold: bool,
    },
    Fetch {
        name: String,
        /// 向きと件数（Issue #3335）。行数として扱う件数は絶対値が
        /// `1..=max_result_rows` の範囲検証済み（[`crate::sql::parser::validate_search_limit_with`]
        /// を再利用する）。`ALL` は [`FetchCount::All`]。
        direction: FetchDirection,
    },
    /// `MOVE`（Issue #3336・WIRE-27）。向き・件数は `Fetch` と同一の意味で、行を返さず
    /// 位置だけを動かす。BREAKING CHANGE: 公開 enum への variant 追加（網羅 match の更新が必要）。
    Move {
        name: String,
        direction: FetchDirection,
    },
    Close {
        name: String,
    },
    /// `CLOSE ALL`（Issue #4406）。Tx 登録簿と held 登録簿の全カーソルをロールに関わらず閉じる。
    /// 受理は `WITH HOLD` と同じ入口で開く。BREAKING CHANGE: 公開 enum への variant 追加。
    CloseAll,
}

/// `FETCH`／`MOVE` の構文解析を共有するための文の種別（エラー文言の出し分け専用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CursorMotion {
    Fetch,
    Move,
}

impl CursorMotion {
    /// エラー文言に埋め込む文名（英語の固定文言）。
    fn label(self) -> &'static str {
        match self {
            CursorMotion::Fetch => "FETCH",
            CursorMotion::Move => "MOVE",
        }
    }
}

/// カーソル名の識別子検証（テーブル名・列名と同じ [`crate::catalog::
/// validate_identifier`] 規則）。名前としての `ALL` は拒否する——`CLOSE ALL` は
/// [`validate_close_tokens`] が別に受理するため、`ALL` という名前のカーソルを許すと曖昧になる。
fn validate_cursor_name(raw: &str) -> Result<String, SqlSurfaceError> {
    if raw.eq_ignore_ascii_case("ALL") {
        return Err(SqlSurfaceError::unsupported(
            "ALL is not allowed as a cursor name",
        ));
    }
    crate::catalog::validate_identifier(raw)
        .map_err(|_| SqlSurfaceError::unsupported("invalid cursor name"))?;
    Ok(raw.to_string())
}

/// `tokens` の先頭が識別子 `word`（大文字小文字を無視）であることを検証し、
/// 残りのトークン列を返す。
fn expect_contextual_ident<'a>(
    tokens: &'a [Token],
    word: &str,
) -> Result<&'a [Token], SqlSurfaceError> {
    match tokens.split_first() {
        Some((Token::Ident(w), tail)) if w.eq_ignore_ascii_case(word) => Ok(tail),
        _ => Err(SqlSurfaceError::unsupported(format!(
            "malformed cursor statement: expected {word}"
        ))),
    }
}

/// `DECLARE <name> [SCROLL | NO SCROLL | INSENSITIVE | ASENSITIVE | BINARY]...
/// CURSOR [WITH HOLD | WITHOUT HOLD] FOR <SELECT>`（Issue #3334・WIRE-27。PG17 の文法順）。
///
/// 修飾語の扱い: `SCROLL`／`NO SCROLL` は [`CursorScroll`] へ、`INSENSITIVE`／`ASENSITIVE`／
/// `WITHOUT HOLD` は受理して何もしない（もともと INSENSITIVE。同じ修飾語の重複は冪等）。
/// `SCROLL` と `NO SCROLL`、`INSENSITIVE` と `ASENSITIVE` の併記および構文の誤りは `42601`
/// （PG17 の `42P11` との差は `docs/design/sql-cursor.md` 参照）。`BINARY` は `0A000`（未対応。fail-closed）。判定順は 修飾語・hold の構文 → 内側 SELECT の構造検証 →
/// `0A000`（構文が壊れた文は常に構文エラー）。`FOR` より後ろのトークン列は再トークナイズせず
/// [`crate::sql::allowlist::validate_sql_tokens`] へそのまま渡す（`validate_insert_tokens`
/// 等と同じ「トークン列を受け取る本体」の方針）。
///
/// 受理する内側 SELECT は集計 `SELECT`（SQL-13・SQL-14）・広域取得 `SELECT`
/// （SQL-15）のみ（WIRE-15 の確定範囲）。ベクトル順位付けの検索 `SELECT`
/// （`Statement::Select`）・`EXPLAIN`・`SET`／`CREATE FUNCTION` は許可形状に
/// 一致しないものとして `42601` で拒否する。
///
/// 先頭トークンが `DECLARE`（大小無視）であることは呼び出し元
/// （`core.rs::parse_tokens`）が確認済みの前提。
pub(crate) fn validate_declare_tokens(
    tokens: &[Token],
    lookup: &impl TableLookup,
    limits: crate::nesting_limits::NestingLimits,
) -> Result<CursorStatement, SqlSurfaceError> {
    let rest = tokens.split_first().map_or(&[][..], |(_, tail)| tail);
    let (name_token, rest) = rest
        .split_first()
        .ok_or_else(|| SqlSurfaceError::unsupported("malformed DECLARE statement"))?;
    let (Token::Ident(raw_name) | Token::QuotedNull(raw_name)) = name_token else {
        return Err(SqlSurfaceError::unsupported("malformed DECLARE statement"));
    };
    let name = validate_cursor_name(raw_name)?;
    let (options, rest) = parse_declare_options(rest)?;
    let (with_hold, rest) = parse_declare_hold(rest)?;
    let rest = expect_contextual_ident(rest, "FOR")?;
    // 構造検証のみ（結果の `Statement` は保持しない。実カタログでの再検証は
    // `Active` 内の実行時に [`validate_declare_inner`] で行う）。
    validate_declare_inner(rest, lookup, limits)?;
    if options.binary {
        return Err(SqlSurfaceError::feature_not_supported(
            "BINARY cursors are not supported",
        ));
    }
    Ok(CursorStatement::Declare {
        name,
        query: rest.to_vec(),
        scroll: options.scroll.unwrap_or_default(),
        hold: with_hold,
    })
}

/// `CURSOR` の前に並ぶ修飾語の解析結果（[`parse_declare_options`] 用）。
#[derive(Default)]
struct DeclareOptions {
    scroll: Option<CursorScroll>,
    insensitivity: Option<bool>,
    binary: bool,
}

/// `DECLARE <name>` の直後から `CURSOR` までの修飾語を読み、`CURSOR` の次のトークン列を返す
/// （[`validate_declare_tokens`] から呼ばれる）。許可リスト照合のみで、トークンの再結合・
/// 再トークナイズはしない。矛盾指定・未知の語・`CURSOR` 不在は `42601`。
fn parse_declare_options(
    mut rest: &[Token],
) -> Result<(DeclareOptions, &[Token]), SqlSurfaceError> {
    let malformed = || SqlSurfaceError::unsupported("malformed DECLARE statement");
    let conflict = || SqlSurfaceError::unsupported("conflicting DECLARE cursor options");
    let mut opts = DeclareOptions::default();
    loop {
        let Some((Token::Ident(word), tail)) = rest.split_first() else {
            return Err(malformed());
        };
        rest = tail;
        if word.eq_ignore_ascii_case("CURSOR") {
            return Ok((opts, rest));
        }
        if word.eq_ignore_ascii_case("SCROLL") {
            if opts.scroll == Some(CursorScroll::NoScroll) {
                return Err(conflict());
            }
            opts.scroll = Some(CursorScroll::Scroll);
        } else if word.eq_ignore_ascii_case("NO") {
            rest = expect_contextual_ident(rest, "SCROLL")?;
            if opts.scroll == Some(CursorScroll::Scroll) {
                return Err(conflict());
            }
            opts.scroll = Some(CursorScroll::NoScroll);
        } else if word.eq_ignore_ascii_case("INSENSITIVE")
            || word.eq_ignore_ascii_case("ASENSITIVE")
        {
            let insensitive = word.eq_ignore_ascii_case("INSENSITIVE");
            if opts.insensitivity.is_some_and(|prev| prev != insensitive) {
                return Err(conflict());
            }
            opts.insensitivity = Some(insensitive);
        } else if word.eq_ignore_ascii_case("BINARY") {
            opts.binary = true;
        } else {
            return Err(malformed());
        }
    }
}

/// `CURSOR` の直後の `WITH HOLD`／`WITHOUT HOLD`（省略可）を読み、保持指定の有無と残りの
/// トークン列を返す。`WITH`／`WITHOUT` の後に `HOLD` が無い場合は `42601`。
fn parse_declare_hold(rest: &[Token]) -> Result<(bool, &[Token]), SqlSurfaceError> {
    match rest.split_first() {
        Some((Token::Ident(w), tail)) if w.eq_ignore_ascii_case("WITH") => {
            Ok((true, expect_contextual_ident(tail, "HOLD")?))
        }
        Some((Token::Ident(w), tail)) if w.eq_ignore_ascii_case("WITHOUT") => {
            Ok((false, expect_contextual_ident(tail, "HOLD")?))
        }
        _ => Ok((false, rest)),
    }
}

/// `DECLARE` の内側 SELECT（`FOR` より後ろのトークン列）を
/// [`crate::sql::allowlist::validate_cursor_query_tokens`] で検証し、検証済み
/// [`Statement`] を返す（受理は集計・広域取得・JOIN〔CTE 入力を含む〕・集合演算。Issue #3175・#3176）。
///
/// 呼び出し元は 2 つ: (1) [`validate_declare_tokens`]（構文解析段。
/// [`AlwaysExistsLookup`] による構造検証のみ）、(2) `core.rs::EngineCore::
/// execute_cursor_in_active_txn`（`Active` なトランザクション内。実カタログ
/// ＝`catalog::Storage` を `lookup` に渡す）。(2) は通常の広域取得 `SELECT` と
/// 完全に同じ `validate_sql_tokens` の `Statement::Scan` 分岐を通るため、
/// FROM がビューを指す場合は `sql::view::resolve_from` による連鎖の畳み込み
/// （基底テーブル名＋ビュー由来 `WHERE` 述語・列スコープ検査）がそのまま
/// 適用される（第 2 のビュー展開を作らない）。読み取り源は呼び出し元が
/// `SessionTransaction::read_source` の三分岐で選ぶため、基底テーブル名は返さない
/// （JOIN は複数表で単一名を返せない）。
pub(crate) fn validate_declare_inner(
    query: &[Token],
    lookup: &impl TableLookup,
    limits: crate::nesting_limits::NestingLimits,
) -> Result<Statement, SqlSurfaceError> {
    if query.is_empty() {
        return Err(SqlSurfaceError::unsupported(
            "DECLARE requires a query after FOR",
        ));
    }
    let inner = crate::sql::allowlist::validate_cursor_query_tokens(query, lookup, limits)?;
    // 許可リストは `core.rs::execute_cursor_inner_query` の上限付き実行アームと 1 対 1 に対応する
    // （ここへ足す形は必ず実行側にも残容量で縛るアームを足す。無いものは `Internal` で止まる）。
    match &inner {
        Statement::Aggregate(_) | Statement::Scan(_) => {}
        // Issue #3175・#3176: JOIN 形（INNER／OUTER／CROSS／NATURAL／USING・集計形・LIMIT 省略形）。
        // CTE を入力に持つ JOIN（`cte_inputs` あり）も含む。
        Statement::Join(_) => {}
        // Issue #3176: 集合演算（UNION／UNION ALL／INTERSECT／EXCEPT）。
        Statement::SetOperation(_) => {}
        _ => {
            return Err(SqlSurfaceError::unsupported(
                "DECLARE only supports aggregate, wide-retrieval, JOIN or set operation SELECT statements",
            ));
        }
    }
    Ok(inner)
}

/// 構造検証だけを行い、実カタログへは一切問い合わせない
/// [`TableLookup`]（常にテーブルが存在するとみなす）。
/// [`validate_declare_tokens_structure_only`] 専用。
struct AlwaysExistsLookup;

impl TableLookup for AlwaysExistsLookup {
    fn table_exists(&self, _name: &str) -> Result<bool, SqlSurfaceError> {
        Ok(true)
    }
}

/// `core.rs::parse_tokens`（`DECLARE` の唯一の構造検証入口。簡易・拡張
/// クエリ両プロトコルの Parse／実行が共有する）専用。[`validate_declare_tokens`]
/// は内側 SELECT の構造検証に続けてカタログ照会（対象テーブルの存在確認）まで
/// 一度に行うが、`DECLARE` はトランザクション文脈が確定するまで実行され
/// ない・トランザクション外では常に `25P01`（[`SqlSurfaceError::
/// NoActiveSqlTransaction`]）を返すべき契約（`core.rs::execute_parsed_in_session`
/// の `Cursor` 分岐参照）であるため、`parse_tokens` の時点でカタログへ
/// 問い合わせると、存在しないテーブルを指す `DECLARE` がトランザクション
/// 外でも `UndefinedTable` を返してしまう（wire_code の互換性契約違反）。
/// そこで `DropTable`／`CreateTable` と同じく構造検証はカタログを参照せず、
/// [`AlwaysExistsLookup`] で内側 SELECT の構造検証だけを行う。実カタログとの照合
/// （テーブル存在確認・ビュー展開・列解決）は `Active` なトランザクション内で
/// `core.rs::EngineCore::execute_cursor_in_active_txn` が
/// [`validate_declare_inner`] を再実行する時点まで遅延する。
pub(crate) fn validate_declare_tokens_structure_only(
    tokens: &[Token],
    limits: crate::nesting_limits::NestingLimits,
) -> Result<CursorStatement, SqlSurfaceError> {
    validate_declare_tokens(tokens, &AlwaysExistsLookup, limits)
}

/// `FETCH [ <direction> ] [ FROM | IN ] <name>`（Issue #3173・#3174・#3335・WIRE-15・WIRE-27 (1)）。
///
/// - 向き: `NEXT`・`PRIOR`・`FIRST`・`LAST`・`ABSOLUTE <n>`・`RELATIVE <n>`・`<n>`・`ALL`・
///   `FORWARD [<n> | ALL]`・`BACKWARD [<n> | ALL]`（`<n>` は符号付き整数）。省略と件数なしの
///   `FORWARD` は `NEXT`、件数なしの `BACKWARD` は `PRIOR`。負の件数は向きを反転し、件数 0 は
///   現在の行の再取得（[`FetchDirection::Current`]）。
/// - 件数の上限: 行数として扱う件数（`<n>`・`FORWARD <n>`・`BACKWARD <n>`）は絶対値を
///   `validate_search_limit_with` に通す（0 を除く）。`ABSOLUTE`／`RELATIVE` は位置で行数上限は
///   適用せず、`u32` に収まらない値のみ `42601`。
/// - 区切り語: `FROM`／`IN` は任意（Issue #3556）。この関数自体は区切り語必須の文法で読み、
///   省いた形は入口が [`insert_omitted_delimiter`] で
///   `FROM` を補ってから渡す（PL/pgSQL の動的文字列は従来どおり必須）。省いた位置では
///   `IN`・`ALL` は名前にならず、残り 1 トークンだけの形は名前のみで `NEXT` と同じ。
///   区切り語の直後の名前位置では `in` もカーソル名になる（PG17 は `42601` で意図した差）。
/// - 拒否: `PRIOR 1` のような余剰な件数・符号の重複などは `42601` で fail-closed
///   （未知の形を前方向へ読み替えない）。`$n` は `sql::params::validate_param_positions` が拒否する。
///
/// 先頭トークンが `FETCH`（大小無視）であることは呼び出し元
/// （`core.rs::parse_tokens`）が確認済みの前提。
pub(crate) fn validate_fetch_tokens(
    tokens: &[Token],
    result_limits: &crate::result_limits::ResultLimits,
) -> Result<CursorStatement, SqlSurfaceError> {
    let (name, direction) = parse_motion_tokens(tokens, result_limits, CursorMotion::Fetch)?;
    Ok(CursorStatement::Fetch { name, direction })
}

/// `MOVE [ <direction> ] [ FROM | IN ] <name>`（Issue #3336・WIRE-27・WIRE-15）。
///
/// 向きと件数の文法・上限検証・拒否集合は `FETCH` と完全に同一（[`validate_fetch_tokens`] と
/// 共通の [`parse_motion_tokens`] を呼ぶ薄い入口）。違いはエラー文言が `MOVE` になることだけ。
/// 先頭トークンが `MOVE`（大小無視）であることは呼び出し元（`core.rs::parse_tokens`）が確認済みの前提。
pub(crate) fn validate_move_tokens(
    tokens: &[Token],
    result_limits: &crate::result_limits::ResultLimits,
) -> Result<CursorStatement, SqlSurfaceError> {
    let (name, direction) = parse_motion_tokens(tokens, result_limits, CursorMotion::Move)?;
    Ok(CursorStatement::Move { name, direction })
}

/// `FETCH`／`MOVE` が共有する構文解析本体。`kind` はエラー文言の出し分けにだけ使う。
///
/// 区切り語（`FROM`／`IN`）が必須の従来（main）の文法で、判定の順序もエラー文言も main と同一に読む。
/// 区切り語を省いた形は、入口で [`insert_omitted_delimiter`] が `FROM` を補ってから渡すため、ここへ届いた
/// 時点で区切り語を伴う。区切り語が無いまま届いた文（PL/pgSQL の動的文字列など）は
/// 従来どおり拒否する（省略形の検出に使う [`parse_motion_lenient`] とは別の経路）。
fn parse_motion_tokens(
    tokens: &[Token],
    result_limits: &crate::result_limits::ResultLimits,
    kind: CursorMotion,
) -> Result<(String, FetchDirection), SqlSurfaceError> {
    // 末尾の単一 `;` を受理する（Issue #3171）。
    let tokens = crate::sql::lexer::strip_one_trailing_semicolon(tokens);
    let rest = tokens.split_first().map_or(&[][..], |(_, tail)| tail);
    let (direction, rest) = parse_fetch_direction(rest, result_limits, kind, false)?;
    let rest = match rest.split_first() {
        Some((Token::Keyword(Keyword::From), tail)) => tail,
        Some((Token::Ident(w), tail)) if w.eq_ignore_ascii_case("IN") => tail,
        _ => return Err(SqlSurfaceError::unsupported("expected FROM or IN")),
    };
    let (name_token, rest) = rest.split_first().ok_or_else(|| {
        SqlSurfaceError::unsupported(format!("malformed {} statement", kind.label()))
    })?;
    let (Token::Ident(raw_name) | Token::QuotedNull(raw_name)) = name_token else {
        return Err(SqlSurfaceError::unsupported(format!(
            "malformed {} statement",
            kind.label()
        )));
    };
    let name = validate_cursor_name(raw_name)?;
    if !rest.is_empty() {
        return Err(SqlSurfaceError::unsupported(format!(
            "unsupported clause after {} statement",
            kind.label()
        )));
    }
    Ok((name, direction))
}

/// 区切り語の省略も読む構文解析（`(名前, 向き, 区切り語を明示したか)`）。[`insert_omitted_delimiter`] が
/// 省略形の検出にだけ使う（区切り語必須の検証 [`parse_motion_tokens`] はここを通らない）。
fn parse_motion_lenient(
    tokens: &[Token],
    result_limits: &crate::result_limits::ResultLimits,
    kind: CursorMotion,
) -> Result<(String, FetchDirection, bool), SqlSurfaceError> {
    // 末尾の単一 `;` を受理する（Issue #3171）。
    let tokens = crate::sql::lexer::strip_one_trailing_semicolon(tokens);
    let rest = tokens.split_first().map_or(&[][..], |(_, tail)| tail);
    // 残りが 1 トークンだけの形は名前だけ（PG17 の `fetch_args: cursor_name`）で NEXT として読む。
    // 単独の向き語（`FETCH next` 等）もカーソル名になる。カーソル名になり得る識別子だけを対象にし、
    // 数値などは従来どおり向きの解析（件数上限の `22000`・区切り語の欠落の `42601`）へ進める。
    if let [only @ Token::Ident(_)] = rest {
        let name = parse_motion_cursor_name(only, kind, false)?;
        let n = crate::sql::parser::validate_search_limit_with(1, result_limits)
            .map(FetchCount::Rows)?;
        return Ok((name, FetchDirection::Forward(n), false));
    }
    parse_motion_rest(rest, result_limits, kind)
}

/// 区切り語を省いた `FETCH`／`MOVE`（`FETCH [ <direction> ] <name>`）に `FROM` を補う（WIRE-27・WIRE-15）。
///
/// `tokens` は字句解析の返り値、`quoted_at` は同じ字句解析が返した「引用付き識別子から作られたトークン」の
/// 位置（昇順・各値は `tokens.len()` 未満。文頭語を含む）。この関数は字句解析を呼ばない（Issue #3617）。
///
/// - 前提: `FETCH`／`MOVE` 以外・補えない文は何も変えない。
/// - 名前: 末尾（末尾の単一 `;` を除く）が引用付き識別子なら常にカーソル名で、区切り語・`ALL`・向き語には読まない。
///   それより前の引用付きの語は、明示形と同じく語として読む。
/// - 補う条件: 区切り語を省いただけで受理され、かつ `FROM` を補った列が区切り語必須の解析
///   （[`parse_motion_tokens`]）でも受理されるときだけ。補わない文は従来と同じ結果になる（fail-closed）。
/// - 挿入するのは `FROM` 1 個だけで、後段は省略形でも `FROM` を補った列（明示形と同じ列）を見る。
///   PL/pgSQL の動的文字列は呼ばない（区切り語必須）。
pub(crate) fn insert_omitted_delimiter(
    tokens: Vec<Token>,
    quoted_at: &[usize],
    result_limits: &crate::result_limits::ResultLimits,
) -> Vec<Token> {
    let kind = match tokens.first() {
        Some(Token::Ident(h)) if h.eq_ignore_ascii_case("FETCH") => CursorMotion::Fetch,
        Some(Token::Ident(h)) if h.eq_ignore_ascii_case("MOVE") => CursorMotion::Move,
        _ => return tokens,
    };
    let end = crate::sql::lexer::strip_one_trailing_semicolon(&tokens).len();
    let Some(at) = end.checked_sub(1).filter(|at| *at > 0) else {
        return tokens;
    };
    // 引用付きの名前候補は、判定用の写しで固定の中立名に置き換える（実名は後段の厳密な解析が検証する）。
    let name_quoted = quoted_at.binary_search(&at).is_ok()
        && matches!(tokens.get(at), Some(Token::Ident(_) | Token::QuotedNull(_)));
    let probe;
    let probe_tokens: &[Token] = if name_quoted {
        let mut copy = tokens.clone();
        if let Some(slot) = copy.get_mut(at) {
            *slot = Token::Ident("fandhe_quoted_cursor_name".to_string());
        }
        probe = copy;
        &probe
    } else {
        &tokens
    };
    let Ok((_, _, false)) = parse_motion_lenient(probe_tokens, result_limits, kind) else {
        return tokens;
    };
    let mut inserted = tokens.clone();
    inserted.insert(at, Token::Keyword(Keyword::From));
    if parse_motion_tokens(&inserted, result_limits, kind).is_err() {
        return tokens;
    }
    inserted
}

/// 簡易クエリ・明示 Tx 用。[`crate::sql::lexer::tokenize_marked`] の直後に区切り語の省略を補う（字句解析は 1 回）。
pub(crate) fn tokenize_marked_motion(
    sql: &str,
    result_limits: &crate::result_limits::ResultLimits,
) -> Result<Vec<Token>, crate::sql::lexer::LexError> {
    let (tokens, quoted_at) = crate::sql::lexer::tokenize_marked_quoted_at(sql)?;
    Ok(insert_omitted_delimiter(tokens, &quoted_at, result_limits))
}

/// 拡張クエリ用。[`crate::sql::lexer::tokenize_with_params`] の直後に区切り語の省略を補う（字句解析は 1 回）。
pub(crate) fn tokenize_with_params_motion(
    sql: &str,
    result_limits: &crate::result_limits::ResultLimits,
) -> Result<Vec<Token>, crate::sql::lexer::LexError> {
    let (tokens, quoted_at) = crate::sql::lexer::tokenize_with_params_quoted_at(sql)?;
    Ok(insert_omitted_delimiter(tokens, &quoted_at, result_limits))
}

/// `[ <direction> ] [ FROM | IN ] <name>` を読み、`(名前, 向き, 区切り語を明示したか)` を返す。
fn parse_motion_rest(
    rest: &[Token],
    result_limits: &crate::result_limits::ResultLimits,
    kind: CursorMotion,
) -> Result<(String, FetchDirection, bool), SqlSurfaceError> {
    let (direction, rest) = parse_fetch_direction(rest, result_limits, kind, true)?;
    // `FROM`／`IN` は PG17 と同じく任意（Issue #3556）。
    let (rest, explicit) = match rest.split_first() {
        Some((Token::Keyword(Keyword::From), tail)) => (tail, true),
        Some((Token::Ident(w), tail)) if w.eq_ignore_ascii_case("IN") => (tail, true),
        _ => (rest, false),
    };
    let (name_token, rest) = rest.split_first().ok_or_else(|| {
        SqlSurfaceError::unsupported(format!("malformed {} statement", kind.label()))
    })?;
    let name = parse_motion_cursor_name(name_token, kind, explicit)?;
    if !rest.is_empty() {
        return Err(SqlSurfaceError::unsupported(format!(
            "unsupported clause after {} statement",
            kind.label()
        )));
    }
    Ok((name, direction, explicit))
}

/// `FETCH`／`MOVE` の名前位置のトークンをカーソル名として検証する。区切り語（`FROM`／`IN`）を
/// 省いた曖昧な位置（`explicit == false`）では引用なしの `IN` を名前にしない。区切り語を
/// 消費済みの位置では従来どおり識別子契約（[`validate_cursor_name`]）に従う（既存の
/// `FETCH FROM in` の互換維持。Issue #3556）。
fn parse_motion_cursor_name(
    token: &Token,
    kind: CursorMotion,
    explicit: bool,
) -> Result<String, SqlSurfaceError> {
    let (Token::Ident(raw_name) | Token::QuotedNull(raw_name)) = token else {
        return Err(SqlSurfaceError::unsupported(format!(
            "malformed {} statement",
            kind.label()
        )));
    };
    if !explicit && matches!(token, Token::Ident(w) if w.eq_ignore_ascii_case("IN")) {
        return Err(SqlSurfaceError::unsupported(format!(
            "malformed {} statement",
            kind.label()
        )));
    }
    validate_cursor_name(raw_name)
}

/// 件数を伴わない向き語（`FORWARD`／`BACKWARD`）の直後かどうか。`FROM`／`IN`、または
/// 名前トークン（`ALL` 以外の識別子）が続くときは件数が無い。
fn at_name_or_from_in(rest: &[Token]) -> bool {
    match rest.first() {
        Some(Token::Ident(w)) => !w.eq_ignore_ascii_case("ALL"),
        _ => at_from_or_in(rest),
    }
}

/// `FROM`／`IN` の直前（向き語の後ろに件数が無い）かどうか。
fn at_from_or_in(rest: &[Token]) -> bool {
    match rest.first() {
        Some(Token::Keyword(Keyword::From)) => true,
        Some(Token::Ident(w)) => w.eq_ignore_ascii_case("IN"),
        _ => false,
    }
}

/// 先頭の `+`／`-` 符号（任意）と `u32` に収まる整数を読み、`(負か, 絶対値, 残り)` を返す。
/// 符号の重複・符号のみ・小数・`u32` 超過はすべて `42601`。
fn parse_signed_u32(
    rest: &[Token],
    kind: CursorMotion,
) -> Result<(bool, u32, &[Token]), SqlSurfaceError> {
    let malformed =
        || SqlSurfaceError::unsupported(format!("malformed {} statement", kind.label()));
    let (negative, rest) = match rest.split_first() {
        Some((Token::Punct('-'), tail)) => (true, tail),
        Some((Token::Punct('+'), tail)) => (false, tail),
        _ => (false, rest),
    };
    let (Token::Number(raw), after) = rest.split_first().ok_or_else(malformed)? else {
        return Err(malformed());
    };
    let magnitude: u32 = raw.parse().map_err(|_| {
        SqlSurfaceError::unsupported(format!("malformed {} count: {raw}", kind.label()))
    })?;
    Ok((negative, magnitude, after))
}

/// 行数として扱う符号付き件数から [`FetchDirection`] を作る。`backward` は語が
/// `BACKWARD` か（負の件数はさらに反転する）。絶対値 0 は [`FetchDirection::Current`]。
fn rows_direction(
    backward: bool,
    negative: bool,
    magnitude: u32,
    result_limits: &crate::result_limits::ResultLimits,
) -> Result<FetchDirection, SqlSurfaceError> {
    if magnitude == 0 {
        // `FETCH -0`／`FORWARD -0` は PG と同じく 0 として前方向扱い。`BACKWARD 0` だけ後ろ向き。
        return Ok(FetchDirection::Current { backward });
    }
    let n = FetchCount::Rows(crate::sql::parser::validate_search_limit_with(
        magnitude,
        result_limits,
    )?);
    Ok(if backward != negative {
        FetchDirection::Backward(n)
    } else {
        FetchDirection::Forward(n)
    })
}

/// FETCH の向き・件数部を読み、[`FetchDirection`] と残りトークンを返す。
/// `validate_fetch_tokens` 専用。語は `Token::Ident`（大小無視）で許可リスト照合し、
/// 文字列の再結合・再トークナイズはしない。
fn parse_fetch_direction<'a>(
    rest: &'a [Token],
    result_limits: &crate::result_limits::ResultLimits,
    kind: CursorMotion,
    lenient: bool,
) -> Result<(FetchDirection, &'a [Token]), SqlSurfaceError> {
    let malformed =
        || SqlSurfaceError::unsupported(format!("malformed {} statement", kind.label()));
    let next_one = || -> Result<FetchCount, SqlSurfaceError> {
        crate::sql::parser::validate_search_limit_with(1, result_limits).map(FetchCount::Rows)
    };
    // 向きの省略（`FETCH FROM c`・`FETCH IN c`）は NEXT。
    if at_from_or_in(rest) {
        return Ok((FetchDirection::Forward(next_one()?), rest));
    }
    let (first, tail) = rest.split_first().ok_or_else(malformed)?;
    // 字句解析後の `Ident` をそのまま照合する（引用の有無はここでは見ない。引用付きの `"next"` も向き語として
    // 読めるため `FETCH "next" FROM c` は受理される）。
    let word = match first {
        Token::Ident(w) => Some(w.as_str()),
        _ => None,
    };
    let is = |kw: &str| word.is_some_and(|w| w.eq_ignore_ascii_case(kw));
    if is("NEXT") {
        return Ok((FetchDirection::Forward(next_one()?), tail));
    }
    if is("PRIOR") {
        return Ok((FetchDirection::Backward(next_one()?), tail));
    }
    if is("FIRST") {
        return Ok((FetchDirection::Absolute(1), tail));
    }
    if is("LAST") {
        return Ok((FetchDirection::Absolute(-1), tail));
    }
    if is("ALL") {
        return Ok((FetchDirection::Forward(FetchCount::All), tail));
    }
    if is("ABSOLUTE") || is("RELATIVE") {
        let absolute = is("ABSOLUTE");
        let (negative, magnitude, after) = parse_signed_u32(tail, kind)?;
        let magnitude = i64::from(magnitude);
        let value = if negative { -magnitude } else { magnitude };
        let direction = if absolute {
            FetchDirection::Absolute(value)
        } else if value == 0 {
            FetchDirection::Current { backward: false }
        } else {
            FetchDirection::Relative(value)
        };
        return Ok((direction, after));
    }
    if is("FORWARD") || is("BACKWARD") {
        let backward = is("BACKWARD");
        // 区切り語を省いた形の検出（`lenient`）では、直後が名前でも件数なしとして読む。区切り語必須の検証では
        // 従来どおり区切り語の直前だけを件数なしとし、名前が来れば件数として読んで main と同じ誤りにする。
        if (lenient && at_name_or_from_in(tail)) || at_from_or_in(tail) {
            let n = next_one()?;
            let direction = if backward {
                FetchDirection::Backward(n)
            } else {
                FetchDirection::Forward(n)
            };
            return Ok((direction, tail));
        }
        if let Some((Token::Ident(w), after)) = tail.split_first() {
            if w.eq_ignore_ascii_case("ALL") {
                let direction = if backward {
                    FetchDirection::Backward(FetchCount::All)
                } else {
                    FetchDirection::Forward(FetchCount::All)
                };
                return Ok((direction, after));
            }
        }
        let (negative, magnitude, after) = parse_signed_u32(tail, kind)?;
        return Ok((
            rows_direction(backward, negative, magnitude, result_limits)?,
            after,
        ));
    }
    // 件数のみ（`FETCH n`・`FETCH -n`・`FETCH +n`）。
    let (negative, magnitude, after) = parse_signed_u32(rest, kind)?;
    Ok((
        rows_direction(false, negative, magnitude, result_limits)?,
        after,
    ))
}

/// `CLOSE <name>`（規範形のみ）と `CLOSE ALL`。先頭トークンが `CLOSE`
/// （大小無視）であることは呼び出し元（`core.rs::parse_tokens`）が確認済みの前提。
/// `ALL` は 1 語だけを受理し、後続があれば従来の経路で `42601`。引用付きの `"ALL"` も字句解析後は
/// 同じ `Ident` になり区別できないため `CLOSE ALL` として読む。
pub(crate) fn validate_close_tokens(tokens: &[Token]) -> Result<CursorStatement, SqlSurfaceError> {
    // 末尾の単一 `;` を受理する（Issue #3171）。
    let tokens = crate::sql::lexer::strip_one_trailing_semicolon(tokens);
    let rest = tokens.split_first().map_or(&[][..], |(_, tail)| tail);
    if let [Token::Ident(w)] = rest {
        if w.eq_ignore_ascii_case("ALL") {
            return Ok(CursorStatement::CloseAll);
        }
    }
    let (name_token, rest) = rest
        .split_first()
        .ok_or_else(|| SqlSurfaceError::unsupported("malformed CLOSE statement"))?;
    let (Token::Ident(raw_name) | Token::QuotedNull(raw_name)) = name_token else {
        return Err(SqlSurfaceError::unsupported("malformed CLOSE statement"));
    };
    let name = validate_cursor_name(raw_name)?;
    if !rest.is_empty() {
        return Err(SqlSurfaceError::unsupported(
            "unsupported clause after CLOSE statement",
        ));
    }
    Ok(CursorStatement::Close { name })
}

/// カーソルの課金値（行の合計）。値の長さに `ResultRow` と `Cell` の構造体を足す。
/// - 対象は登録簿の課金だけ。他の上限は [`estimate_result_value_bytes`] 系を使う
/// - allocator の確保単位・`Vec` の余剰容量・列メタは数えない概算。演算は `saturating_*`
pub(crate) fn estimate_result_bytes(result: &QueryResult) -> usize {
    result.rows.iter().fold(0usize, |acc, row| {
        acc.saturating_add(estimate_row_bytes(row))
    })
}

/// 1 行の課金値。`id`・`score` は `ResultRow` の構造体に含まれる。
fn estimate_row_bytes(row: &crate::sql::exec::ResultRow) -> usize {
    row.cells.iter().fold(
        std::mem::size_of::<crate::sql::exec::ResultRow>(),
        |acc, cell| acc.saturating_add(estimate_cell_bytes(cell)),
    )
}

/// 1 セルの課金値。中身は JOIN の生成予算と同じ [`cell_payload_bytes`] で数える（scan とは一部の型で差がある）。
/// `BIT` はテキスト展開後のビット数（展開して返すメモリ量を上限で縛るため）。
///
/// [`cell_payload_bytes`]: crate::sql::join::cell_payload_bytes
fn estimate_cell_bytes(cell: &Cell) -> usize {
    std::mem::size_of::<Cell>().saturating_add(crate::sql::join::cell_payload_bytes(cell))
}

/// 1 行の値の長さの概算（構造体を含まない。`id`・`score` の固定 16 を含む）。
/// 構造体を別に数える呼び出し元が使う。整数演算は `saturating_*`。
fn estimate_row_value_bytes(row: &crate::sql::exec::ResultRow) -> usize {
    let mut total = 16usize;
    for cell in &row.cells {
        total = total.saturating_add(estimate_cell_value_bytes(cell));
    }
    total
}

/// 1 セルの値の長さの概算（構造体を含まない）。
pub(crate) fn estimate_cell_value_bytes(cell: &Cell) -> usize {
    match cell {
        Cell::Null | Cell::Bool(_) => 1,
        Cell::Integer(_)
        | Cell::SignedInteger(_)
        | Cell::Float(_)
        | Cell::Timestamp(_)
        | Cell::Time(_)
        | Cell::TimestampTz(_) => 8,
        Cell::Date(_) => 4,
        Cell::Interval(_) => 16,
        Cell::Oid(_) => 16,
        Cell::Reg { text, .. } => text.len().saturating_add(16),
        // packed バイト数ではなく、テキスト展開後のビット数で数える。
        Cell::Bit(v) => usize::try_from(v.bit_len())
            .unwrap_or(usize::MAX)
            .saturating_add(8),
        // SPARSEVEC はテキスト整形後のおおよその大きさ（非ゼロ 1 要素あたり 32 バイト）で課金する。
        Cell::SparseVec(v) => v.nnz().saturating_mul(32).saturating_add(16),
        Cell::Text(s) => s.len().saturating_add(8),
        Cell::Bytes(b) => b.len().saturating_add(8),
        Cell::Json(s) => s.len().saturating_add(8),
        Cell::Vector(v) => v.len().saturating_mul(4).saturating_add(8),
        Cell::Array(arr) => estimate_array_value_bytes(arr),
        // `Numeric`／`Uuid` は内部表現の詳細を問わず一律の概算を用いる
        // （厳密なメモリ使用量ではなく DoS 対策の上限判定用途のため）。
        Cell::Numeric(_) => 32,
        Cell::Uuid(_) => 16,
        // SEARCH 順序列（SQL-35・Issue #2213）。経路長に比例して増えるため要素ごとに積み上げる。
        Cell::Record(fields) => fields.iter().fold(8usize, |acc, c| {
            acc.saturating_add(estimate_cell_value_bytes(c))
        }),
        Cell::RecordArray(items) => items.iter().fold(8usize, |acc, rec| {
            rec.iter().fold(acc.saturating_add(8), |a, c| {
                a.saturating_add(estimate_cell_value_bytes(c))
            })
        }),
    }
}

fn estimate_array_value_bytes(arr: &crate::row_codec::ArrayValue) -> usize {
    arr.approx_heap_bytes().saturating_add(8)
}

/// 行の値の長さの合計（構造体を含まない）。
pub(crate) fn estimate_result_value_bytes(result: &QueryResult) -> usize {
    result.rows.iter().fold(0usize, |acc, row| {
        acc.saturating_add(estimate_row_value_bytes(row))
    })
}

/// カーソルの位置（Issue #3334・WIRE-27 (5)(6)）。行数 `len`（N）に対し `0..=len+1` の値を取り、
/// `0` は先頭の前、`k`（1..=N）は k 行目の上、`N+1` は末尾の後を表す。
///
/// 不変条件: `pos <= len + 1`。すべての遷移は `saturating_*`・`min` で行い、範囲外へ出ない。
/// [`CursorRegistry`] の `fetch` 系が使う内部状態で、行集合の複製を持たない（O(1)）。
#[derive(Debug, Clone, Copy)]
struct CursorPosition {
    pos: usize,
    len: usize,
}

impl CursorPosition {
    /// 先頭の前（位置 0）から始める。
    fn new(len: usize) -> Self {
        Self { pos: 0, len }
    }

    /// 現在位置（`0..=len+1`）。
    fn get(&self) -> usize {
        self.pos
    }

    /// 前方向に最大 `n` 行進み、返す行の添字範囲（0 始まり）を返す。`p+n <= N` なら位置は
    /// `p+n`、それ以外（末尾を越える要求）は `N+1`。
    fn forward(&mut self, n: usize) -> std::ops::Range<usize> {
        let start = self.pos.min(self.len);
        let want = self.pos.saturating_add(n);
        let end = want.min(self.len);
        self.pos = if want <= self.len {
            want
        } else {
            self.len.saturating_add(1)
        };
        start..end
    }

    /// 残り全行を返し、位置を `N+1` へ進める。
    fn forward_all(&mut self) -> std::ops::Range<usize> {
        let start = self.pos.min(self.len);
        self.pos = self.len.saturating_add(1);
        start..self.len
    }

    /// 逆方向に最大 `n` 行戻り、返す行の添字範囲（0 始まり・昇順。呼び出し側が降順に並べる）を
    /// 返す。新しい位置は `p.saturating_sub(n)`。`p` が 0 または 1 なら 0 行。
    /// `N+1` からは N 行目から返す。
    fn backward(&mut self, n: usize) -> std::ops::Range<usize> {
        let old = self.pos.min(self.len.saturating_add(1));
        let new = old.saturating_sub(n);
        self.pos = new;
        // 位置 p は「p 行目の上」なので、戻って返す行は p-1 行目（添字 p-2）から
        // max(new,1) 行目（添字 max(new,1)-1）まで。添字範囲は [max(new,1)-1, p-1)。
        let hi = old.saturating_sub(1).min(self.len);
        let lo = new.max(1).saturating_sub(1).min(hi);
        lo..hi
    }

    /// 状態を変えずに `dir` の移動結果（新位置・返す行の添字範囲・降順か）を計算する。
    /// 行の切り出しと位置の計算を分けるための純粋関数で、`MOVE`（#3336）も再利用する。
    /// 返す行は常に 0 または 1 行（`Absolute`／`Relative`／`Current`）か、`Forward`／`Backward` の
    /// 件数分。`ABSOLUTE`／`RELATIVE` の巨大な値は O(1) の clamp で処理する（走査しない）。
    fn plan(&self, dir: FetchDirection) -> PlannedMove {
        let n = self.len;
        let end = n.saturating_add(1);
        // 位置 `t` の 1 行（`1 <= t <= N` のときだけ）。範囲外は空。
        let single = |t: usize| {
            if (1..=n).contains(&t) {
                t - 1..t
            } else {
                0..0
            }
        };
        let mut sim = *self;
        match dir {
            FetchDirection::Forward(FetchCount::Rows(k)) => {
                let range = sim.forward(k);
                PlannedMove {
                    new_pos: sim.pos,
                    range,
                    descending: false,
                }
            }
            FetchDirection::Forward(FetchCount::All) => {
                let range = sim.forward_all();
                PlannedMove {
                    new_pos: sim.pos,
                    range,
                    descending: false,
                }
            }
            FetchDirection::Backward(count) => {
                let k = match count {
                    FetchCount::Rows(k) => k,
                    FetchCount::All => usize::MAX,
                };
                let range = sim.backward(k);
                PlannedMove {
                    new_pos: sim.pos,
                    range,
                    descending: true,
                }
            }
            FetchDirection::Current { .. } => PlannedMove {
                new_pos: self.pos,
                range: single(self.pos),
                descending: false,
            },
            FetchDirection::Absolute(k) => {
                let mag = usize::try_from(k.unsigned_abs()).unwrap_or(usize::MAX);
                let t = if k > 0 {
                    mag.min(end)
                } else if k == 0 {
                    0
                } else if mag <= n {
                    end - mag
                } else {
                    0
                };
                PlannedMove {
                    new_pos: t,
                    range: single(t),
                    descending: false,
                }
            }
            FetchDirection::Relative(k) => {
                let mag = usize::try_from(k.unsigned_abs()).unwrap_or(usize::MAX);
                let t = if k > 0 {
                    self.pos.saturating_add(mag).min(end)
                } else {
                    self.pos.saturating_sub(mag)
                };
                PlannedMove {
                    new_pos: t,
                    range: single(t),
                    descending: false,
                }
            }
        }
    }

    /// [`Self::plan`] の結果を確定する（不変条件 `pos <= len + 1` を再確認して頭打ちにする）。
    fn apply(&mut self, planned: &PlannedMove) {
        self.pos = planned.new_pos.min(self.len.saturating_add(1));
    }

    /// NO SCROLL カーソルで `dir` が「後ろへ戻る走査」を要するか（要するなら `55000`）。
    /// PG17 の portal 実行の挙動から導いた判定で、PostgreSQL 17.11 の実測と一致を確認済み
    /// （Issue #3337。`tests/data/cursor_directions_pg17.tsv`・`docs/design/sql-cursor.md` §9）。
    /// `ABSOLUTE k`（k>0）は k が現在位置以前なら後退走査（末尾の後 `pos = len + 1` を含む）、
    /// より先なら前方向で済む。
    fn requires_backward_scan(&self, dir: FetchDirection) -> bool {
        let on_row = (1..=self.len).contains(&self.pos);
        match dir {
            FetchDirection::Forward(_) => false,
            FetchDirection::Backward(_) => true,
            FetchDirection::Current { backward } => backward || on_row,
            FetchDirection::Absolute(k) => {
                if k < 0 {
                    true
                } else if k == 0 {
                    self.pos != 0
                } else {
                    // 現在位置より先へ進む場合だけ前方向で済む（PG17 実測。末尾の後からでも
                    // k >= len + 2 は受理される）。
                    let target = usize::try_from(k).unwrap_or(usize::MAX);
                    target <= self.pos
                }
            }
            FetchDirection::Relative(k) => k < 0,
        }
    }
}

/// [`CursorPosition::plan`] の結果（状態を変えない移動の計画）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct PlannedMove {
    /// 移動後の位置（`0..=len+1`）。
    new_pos: usize,
    /// 返す行の添字範囲（0 始まり・昇順）。
    range: std::ops::Range<usize>,
    /// `true` なら降順（逆方向の取得）で返す。
    descending: bool,
}

/// `cursor` の払い出し範囲 `range`（行の添字）を複製して返す。範囲外は空。
/// [`CursorRegistry::fetch`] の切り出し処理。
fn take_rows(cursor: &OpenCursor, range: std::ops::Range<usize>) -> QueryResult {
    let rows = cursor.result.rows.get(range).unwrap_or(&[]).to_vec();
    QueryResult {
        columns: cursor.result.columns.clone(),
        rows,
    }
}

/// 1 本の開いているカーソル（確定済み [`QueryResult`] と払い出し済み位置）。
#[derive(Debug)]
struct OpenCursor {
    result: QueryResult,
    /// 0〜N+1 の位置（[`CursorPosition`]）。末尾の後（N+1）以降の前方向 `FETCH` は常に 0 行。
    position: CursorPosition,
    /// `SCROLL` 指定（逆方向の取得の可否。バイト課金には影響しない。WIRE-27 (5)）。
    scroll: CursorScroll,
    /// [`estimate_result_bytes`] によるこのカーソルの課金値
    /// （`CursorRegistry::total_bytes` から差し引くために保持する）。
    bytes: usize,
    /// この `DECLARE` インスタンス固有の識別子（接続単位の単調増加値。
    /// `SessionTransaction` が払い出す）。`CLOSE` 後に同じ名前で再 `DECLARE` した
    /// 別インスタンスと区別するために使う
    /// （`docs/design/sql-cursor.md`「wire-server 拡張クエリの portal 束縛」節参照）。
    id: u64,
    /// `WITH HOLD` の個体か（commit 成功時に held 登録簿へ移る。ADR `sql-cursor-with-hold.md` D1・D2）。
    hold: bool,
    /// 宣言時に取った再検査の記録（`WITH HOLD` のときだけ `Some`。ADR D4）。保持量は `bytes` に算入済み
    /// （`Box` の中身は `retained_bytes` が数え、ポインタ分は `bytes` 側で足す）。
    premise: Option<Box<crate::sql::cursor_recheck::HeldCursorPremise>>,
    /// 未送信の行を wire 層の中断 portal に残している間 `true`（`WITH HOLD` の個体のみ。ADR D2）。
    /// `true` の間の別の取得は `55000`。COMMIT による移動を越えて残る。
    pending_portal_rows: bool,
    /// 宣言時の Tx の表・索引の見え方の版（DDL を積んでいない間は `None`）。DDL 済みの Tx の `FETCH`／`MOVE` が照合する。
    declared_view: Option<crate::sql::transaction::TxnCatalogView>,
}

/// 記録 1 件の課金量（保持バイト数に `Box` のポインタ分を足した値。ADR D5）。登録時の課金と、行の生成前の
/// 予算の差し引き（[`rows_budget_after_premise`]）が同じ値を使う。
pub(crate) fn premise_charge_bytes(
    premise: &crate::sql::cursor_recheck::HeldCursorPremise,
) -> usize {
    premise
        .retained_bytes()
        .saturating_add(std::mem::size_of::<usize>())
}

/// 記録 `premise_bytes` を差し引いた、行の生成予算（ADR D5）。記録だけで `remaining` を超えるなら `54000`。
pub(crate) fn rows_budget_after_premise(
    remaining: usize,
    premise_bytes: usize,
) -> Result<usize, SqlSurfaceError> {
    remaining
        .checked_sub(premise_bytes)
        .ok_or_else(byte_budget_exceeded)
}

/// セッションのカーソル合計バイト上限の超過（`54000`）。
fn byte_budget_exceeded() -> SqlSurfaceError {
    SqlSurfaceError::payload_too_large(format!(
        "cursor byte budget exceeds limit {MAX_CURSOR_BYTES_PER_SESSION}"
    ))
}

/// 明示トランザクション（[`crate::sql::transaction::ActiveTxn`]）が保持する
/// カーソルの集合。トランザクションの終了（`COMMIT`／`ROLLBACK`／`fail`／
/// 期限切れ／接続断）とともに `Drop` され、開いていたカーソルはすべて自動的に
/// 消える（`sql::exec::QueryResult` 自体の寿命はこれで尽きる設計。ただし
/// wire-server 拡張クエリプロトコルの portal は既に送出済みフレームを別途
/// バッファするため、この `Drop` だけでは portal 側の残存を防げない——
/// portal 側は [`crate::sql::transaction::SessionTransaction::cursor_id`] で
/// 個体識別子を突き合わせて無効化する。`docs/design/sql-cursor.md` 参照）。
#[derive(Debug, Default)]
pub(crate) struct CursorRegistry {
    cursors: std::collections::BTreeMap<String, OpenCursor>,
    total_bytes: usize,
}

impl CursorRegistry {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 本数（[`Self::len`]）。
    pub(crate) fn len(&self) -> usize {
        self.cursors.len()
    }

    /// 課金済みバイト数（登録済みカーソルの保持量の合計）。
    pub(crate) fn charged_bytes(&self) -> usize {
        self.total_bytes
    }

    /// `DECLARE` 実行前チェック（内側 SELECT を実行する**前**に呼ぶ）。
    /// 重複名（`22000`）・同時カーソル数の上限超過（`54000`）を、内側 SELECT の
    /// 実行コストをかける前に検出する。`other` は接続の相手側の登録簿で、
    /// 名前と本数は自登録簿との合算で判定する。
    fn check_can_declare(
        &self,
        name: &str,
        other: Option<&CursorRegistry>,
    ) -> Result<(), SqlSurfaceError> {
        if self.cursors.contains_key(name) || other.is_some_and(|o| o.contains(name)) {
            return Err(SqlSurfaceError::invalid_input(format!(
                "cursor \"{name}\" already exists"
            )));
        }
        let count = self.len().saturating_add(other.map_or(0, Self::len));
        if count >= MAX_CURSORS_PER_SESSION {
            return Err(SqlSurfaceError::payload_too_large(format!(
                "cursor count exceeds limit {MAX_CURSORS_PER_SESSION}"
            )));
        }
        Ok(())
    }

    /// [`Self::check_can_declare`] と同じ判定を、内側 SELECT を実行する前に
    /// `core.rs` から呼べるよう公開する（`pub(crate)`）。
    pub(crate) fn ensure_capacity_for_declare(
        &self,
        name: &str,
        other: Option<&CursorRegistry>,
    ) -> Result<(), SqlSurfaceError> {
        self.check_can_declare(name, other)
    }

    /// セッションのカーソル合計バイト上限（[`MAX_CURSOR_BYTES_PER_SESSION`]）から
    /// 自登録簿と `other` の保持量を差し引いた残容量（`DECLARE` の内側 SELECT の生成
    /// 予算。`core.rs::EngineCore::execute_cursor_in_active_txn` が実行前に呼ぶ）。
    pub(crate) fn remaining_bytes(&self, other: Option<&CursorRegistry>) -> usize {
        MAX_CURSOR_BYTES_PER_SESSION.saturating_sub(
            self.total_bytes
                .saturating_add(other.map_or(0, Self::charged_bytes)),
        )
    }

    /// 名前のカーソルの再検査の記録。外側の `None` は不在、内側の `None` は記録なし。
    pub(crate) fn premise_of(
        &self,
        name: &str,
    ) -> Option<Option<&crate::sql::cursor_recheck::HeldCursorPremise>> {
        self.cursors.get(name).map(|c| c.premise.as_deref())
    }

    /// 名前のカーソルが `WITH HOLD` か（不在は `None`）。
    pub(crate) fn is_hold(&self, name: &str) -> Option<bool> {
        self.cursors.get(name).map(|c| c.hold)
    }

    /// 名前のカーソルが登録済みか。
    pub(crate) fn contains(&self, name: &str) -> bool {
        self.cursors.contains_key(name)
    }

    /// 内側 SELECT の実行結果を確定済みカーソルとして登録する。
    /// - 前提: 直前に [`Self::ensure_capacity_for_declare`] を呼び済み。`id` は接続単位で未使用
    /// - 本数・バイト数は `other`（相手側の登録簿）との合算で判定する。課金は行の概算 + 記録の保持量（ADR D5）
    /// - `premise` は `hold == true` のときだけ渡す（`false` で `Some` は `Internal`）
    /// - エラー: 重複名 `22000`・本数・バイト数の上限超過 `54000`（登録されない）
    // 登録の入力（名前・行・スクロール・hold・id・相手側登録簿・記録）をそのまま受ける。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn declare_with_hold(
        &mut self,
        name: String,
        result: QueryResult,
        scroll: CursorScroll,
        hold: bool,
        id: u64,
        other: Option<&CursorRegistry>,
        premise: Option<crate::sql::cursor_recheck::HeldCursorPremise>,
    ) -> Result<(), SqlSurfaceError> {
        if premise.is_some() && !hold {
            return Err(SqlSurfaceError::Internal {
                detail: "internal error".to_string(),
            });
        }
        self.check_can_declare(&name, other)?;
        let premise_bytes = premise.as_ref().map_or(0, premise_charge_bytes);
        let bytes = estimate_result_bytes(&result).saturating_add(premise_bytes);
        let total = self.total_bytes.saturating_add(bytes);
        let combined = total.saturating_add(other.map_or(0, Self::charged_bytes));
        if combined > MAX_CURSOR_BYTES_PER_SESSION {
            return Err(byte_budget_exceeded());
        }
        self.total_bytes = total;
        self.cursors.insert(
            name,
            OpenCursor {
                position: CursorPosition::new(result.rows.len()),
                result,
                scroll,
                bytes,
                id,
                hold,
                premise: premise.map(Box::new),
                pending_portal_rows: false,
                declared_view: None,
            },
        );
        Ok(())
    }

    /// 宣言直後の個体に、宣言時の Tx の版を刻む（不在なら何もしない）。
    pub(crate) fn stamp_declared_view(
        &mut self,
        name: &str,
        view: Option<crate::sql::transaction::TxnCatalogView>,
    ) {
        if let Some(c) = self.cursors.get_mut(name) {
            c.declared_view = view;
        }
    }

    /// 名前のカーソルの宣言時の版。外側の `None` は不在、内側の `None` は DDL を積む前の宣言。
    pub(crate) fn declared_view_of(
        &self,
        name: &str,
    ) -> Option<Option<crate::sql::transaction::TxnCatalogView>> {
        self.cursors.get(name).map(|c| c.declared_view)
    }

    /// 不在（`34000`）→ 中断 portal に未送信の行がある個体（`55000`）→ NO SCROLL での後退走査（`55000`）の共通前段。`fetch`／`move_cursor` が
    /// 同一の判定順を共有する（拒否時は位置を変えない）。
    fn checked_cursor_mut(
        &mut self,
        name: &str,
        direction: FetchDirection,
        check_scroll: bool,
    ) -> Result<&mut OpenCursor, SqlSurfaceError> {
        let cursor = self
            .cursors
            .get_mut(name)
            .ok_or_else(SqlSurfaceError::invalid_cursor_name)?;
        if cursor.hold && cursor.pending_portal_rows {
            return Err(SqlSurfaceError::CursorPendingInSuspendedPortal);
        }
        if check_scroll
            && cursor.scroll != CursorScroll::Scroll
            && cursor.position.requires_backward_scan(direction)
        {
            return Err(SqlSurfaceError::CursorCanOnlyScanForward);
        }
        Ok(cursor)
    }

    /// `MOVE`（Issue #3336・WIRE-27）。`fetch` と同じ前段検査・位置計算で位置だけを動かし、
    /// 同じ向きの `FETCH` が返す行数（`MOVE n` の n）を返す。行は複製しないため `ALL` の
    /// 行数上限（`54000`）は適用しない（結果メモリが増えない）。拒否時は位置不変。
    pub(crate) fn move_cursor(
        &mut self,
        name: &str,
        direction: FetchDirection,
    ) -> Result<u64, SqlSurfaceError> {
        // 件数 0 の MOVE は走査せず現在位置の行の有無だけを数えるため、NO SCROLL でも受理する。
        // `MOVE BACKWARD ALL` は先頭の前（位置 0）では巻き戻す行が無く、同様に受理される。
        // いずれも PG17 17.11 の実測（`FETCH` 側は同じ形でも `55000` のまま）。不在 `34000` の検査は保つ。
        let at_start = self
            .cursors
            .get(name)
            .is_some_and(|c| c.position.get() == 0);
        let check_scroll = !(matches!(direction, FetchDirection::Current { .. })
            || (at_start && direction == FetchDirection::Backward(FetchCount::All)));
        let cursor = self.checked_cursor_mut(name, direction, check_scroll)?;
        let planned = cursor.position.plan(direction);
        cursor.position.apply(&planned);
        Ok(u64::try_from(planned.range.len()).unwrap_or(u64::MAX))
    }

    /// `name` のカーソルから `direction` の向きに行を払い出し、位置を動かす
    /// （Issue #3335・WIRE-27 (1)(2)。検索本体は再実行しない）。判定順は
    /// (1) 不在は `34000`（他セッション所有・不在を区別しない固定文言。security.md
    /// 「存在情報を漏らさない」対応）→ (2) NO SCROLL で後ろへ戻る取得は `55000`（位置不変）→
    /// (3) `ALL` の行数が `max_rows` 超なら部分払い出しをせず `54000`（位置不変。行集合は
    /// `DECLARE` 時点で `max_result_rows` により cap 済みのため SQL 経路からは通常到達しない
    /// 多層防御）→ (4) 位置の更新と行の切り出し。エラー文言は固定で名前・件数を含めない。
    ///
    /// 取得位置はエンジン実行の成功時点で進む（応答の送出確定を待たない）。応答を届けられなかった
    /// 個体は、wire 側が `SessionTransaction::close_cursor_by_id` で id を指定して閉じる（hold を問わない）。
    pub(crate) fn fetch(
        &mut self,
        name: &str,
        direction: FetchDirection,
        max_rows: usize,
    ) -> Result<QueryResult, SqlSurfaceError> {
        let cursor = self.checked_cursor_mut(name, direction, true)?;
        let total_rows = cursor.result.rows.len();
        let over_cap = match direction {
            FetchDirection::Forward(FetchCount::All) => {
                total_rows.saturating_sub(cursor.position.get().min(total_rows)) > max_rows
            }
            FetchDirection::Backward(FetchCount::All) => {
                cursor.position.get().saturating_sub(1).min(total_rows) > max_rows
            }
            _ => false,
        };
        if over_cap {
            return Err(SqlSurfaceError::payload_too_large(
                "result exceeds the row limit",
            ));
        }
        let planned = cursor.position.plan(direction);
        cursor.position.apply(&planned);
        let mut out = take_rows(cursor, planned.range);
        if planned.descending {
            out.rows.reverse();
        }
        Ok(out)
    }

    /// `name` のカーソルが存在すれば、その結果列メタデータを返す（Describe
    /// 専用の読み取り専用アクセサ。取得位置には一切触れない）。
    pub(crate) fn columns(&self, name: &str) -> Option<Vec<crate::sql::exec::ColumnMeta>> {
        self.cursors.get(name).map(|c| c.result.columns.clone())
    }

    /// `name` のカーソルが存在すれば、その `DECLARE` インスタンス固有の
    /// 識別子を返す（読み取り専用アクセサ。取得位置には一切触れない）。
    /// wire-server 拡張クエリの portal が、`FETCH` 実行時に束縛したカーソルが
    /// その後 `CLOSE`／再 `DECLARE` されていないか突き合わせるために使う
    /// （[`crate::sql::transaction::SessionTransaction::cursor_id`] 参照）。
    pub(crate) fn cursor_id(&self, name: &str) -> Option<u64> {
        self.cursors.get(name).map(|c| c.id)
    }

    /// 識別子が `watermark` 以上のカーソル（その時点より後に宣言されたもの）をすべて閉じる。
    /// `ROLLBACK TO SAVEPOINT` が、取り消した書き込みを具体化済みのカーソルを残さないために使う
    /// （`transaction.rs::restore_to_savepoint` から呼ばれる。Issue #1946・SQL-69 (5)）。
    ///
    /// 不変条件: 接続単位の `next_cursor_id` は戻さない（portal 束縛の `cursor_id` が再利用されず、閉じた
    /// カーソルを指す portal は照合で必ず拒否される）。残るカーソルの位置も戻さない
    /// （行集合は `DECLARE` 時点で確定済みで、巻き戻しの影響を受けない）。
    pub(crate) fn close_declared_since(&mut self, watermark: u64) {
        self.cursors.retain(|_, c| c.id < watermark);
        self.total_bytes = self.cursors.values().map(|c| c.bytes).sum();
    }

    /// `name` のカーソルを閉じる。不在は `34000`（[`Self::fetch`] と同じ
    /// 固定文言・同じ fail-closed 契約）。
    pub(crate) fn close(&mut self, name: &str) -> Result<(), SqlSurfaceError> {
        let removed = self
            .cursors
            .remove(name)
            .ok_or_else(SqlSurfaceError::invalid_cursor_name)?;
        self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
        Ok(())
    }

    /// 全カーソルを閉じて課金を 0 に戻す（`CLOSE ALL`）。失敗しない。
    pub(crate) fn close_all(&mut self) {
        self.cursors.clear();
        self.total_bytes = 0;
    }

    /// commit 成功時の移動（ADR D1・D2）。`hold` の個体だけを `held` へ移し、`WITHOUT HOLD` は残す。
    /// 行集合は複製せず、id・位置・`scroll`・バイト課金を保つ。失敗しない。
    ///
    /// 不変条件: 名前は宣言時に一意（#3340）。万一衝突したら held 側の既存を残し、移す側を捨てる（fail-closed）。
    pub(crate) fn move_held_into(&mut self, held: &mut CursorRegistry) {
        let names: Vec<String> = self
            .cursors
            .iter()
            .filter(|(_, c)| c.hold)
            .map(|(n, _)| n.clone())
            .collect();
        for name in names {
            let Some(cursor) = self.cursors.remove(&name) else {
                continue;
            };
            self.total_bytes = self.total_bytes.saturating_sub(cursor.bytes);
            if held.cursors.contains_key(&name) {
                continue;
            }
            held.total_bytes = held.total_bytes.saturating_add(cursor.bytes);
            held.cursors.insert(name, cursor);
        }
    }

    /// 識別子 `id` の `WITH HOLD` の個体に、中断 portal の未送信行の印を付け外しする。
    /// `WITHOUT HOLD` と不在の `id` は何もしない。
    pub(crate) fn set_pending_by_id(&mut self, id: u64, pending: bool) {
        if let Some(c) = self.cursors.values_mut().find(|c| c.hold && c.id == id) {
            c.pending_portal_rows = pending;
        }
    }

    /// 識別子 `id` の `WITH HOLD` の個体を閉じる。閉じたら `true`。
    /// `WITHOUT HOLD` と不在の `id` は何もせず `false`（同名の別個体も巻き込まない）。
    pub(crate) fn close_held_by_id(&mut self, id: u64) -> bool {
        let Some(name) = self
            .cursors
            .iter()
            .find(|(_, c)| c.hold && c.id == id)
            .map(|(n, _)| n.clone())
        else {
            return false;
        };
        if let Some(removed) = self.cursors.remove(&name) {
            self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
        }
        true
    }

    /// 識別子 `id` の個体を hold を問わず閉じる。閉じたら `true`、不在は `false`（同名の別個体は巻き込まない）。
    pub(crate) fn close_by_id(&mut self, id: u64) -> bool {
        let Some(name) = self
            .cursors
            .iter()
            .find(|(_, c)| c.id == id)
            .map(|(n, _)| n.clone())
        else {
            return false;
        };
        if let Some(removed) = self.cursors.remove(&name) {
            self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
        }
        true
    }
}

/// 送出されずに捨てられた中断 portal が束縛していた `WITH HOLD` の個体を閉じる（ADR D2・D6）。
/// commit による移動の前後どちらでも漏れないよう、Tx 登録簿と held 登録簿の両方に効かせる。
///
/// 前提: `id` は接続単位で一意（D1）。どちらかで閉じれば `true`。
pub(crate) fn close_abandoned_cursor(
    txn: Option<&mut CursorRegistry>,
    held: &mut CursorRegistry,
    id: u64,
) -> bool {
    let in_txn = txn.is_some_and(|t| t.close_held_by_id(id));
    let in_held = held.close_held_by_id(id);
    in_txn || in_held
}

/// 識別子 `id` の個体を hold を問わず、Tx 登録簿と held 登録簿の両方から閉じる。どちらかで閉じれば `true`。
pub(crate) fn close_cursor_by_id(
    txn: Option<&mut CursorRegistry>,
    held: &mut CursorRegistry,
    id: u64,
) -> bool {
    let in_txn = txn.is_some_and(|t| t.close_by_id(id));
    let in_held = held.close_by_id(id);
    in_txn || in_held
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::allowlist::SqlSurfaceError;

    /// テスト用の接続単位 id 採番（並列実行でも一意・単調）。
    static TEST_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    fn peek_test_id() -> u64 {
        TEST_ID.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// 旧 API 相当の薄いテスト用ヘルパー（`fetch` の向きを前方向／逆方向へ固定して呼ぶ）。
    impl CursorRegistry {
        fn declare(
            &mut self,
            name: String,
            result: QueryResult,
            scroll: CursorScroll,
        ) -> Result<(), SqlSurfaceError> {
            self.declare_h(name, result, scroll, false)
        }
        fn declare_h(
            &mut self,
            name: String,
            result: QueryResult,
            scroll: CursorScroll,
            hold: bool,
        ) -> Result<(), SqlSurfaceError> {
            let id = TEST_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.declare_with_hold(name, result, scroll, hold, id, None, None)
        }
        fn fwd(&mut self, name: &str, n: usize) -> Result<QueryResult, SqlSurfaceError> {
            self.fetch(name, FetchDirection::Forward(FetchCount::Rows(n)), 100)
        }
        fn fwd_all(&mut self, name: &str, max: usize) -> Result<QueryResult, SqlSurfaceError> {
            self.fetch(name, FetchDirection::Forward(FetchCount::All), max)
        }
        fn back(
            &mut self,
            name: &str,
            count: FetchCount,
            max: usize,
        ) -> Result<QueryResult, SqlSurfaceError> {
            self.fetch(name, FetchDirection::Backward(count), max)
        }
    }

    struct FakeCatalog;
    impl TableLookup for FakeCatalog {
        fn table_exists(&self, name: &str) -> Result<bool, SqlSurfaceError> {
            Ok(name == "documents")
        }
    }

    /// BIT はテキスト展開後（ビット数）で数える。最大長 BIT は保持上限（16 MiB）を超える
    /// （意図した拒否）。
    #[test]
    fn estimate_cell_value_bytes_charges_bit_by_text_length() {
        let v = crate::bit_string::BitString::parse_text(&"1".repeat(64), 64).expect("parse");
        assert_eq!(estimate_cell_value_bytes(&Cell::Bit(v)), 72);
        let big = vec![
            0u8;
            crate::bit_string::byte_len_for_bits(crate::bit_string::MAX_BIT_LENGTH)
                .expect("len")
        ];
        let v = crate::bit_string::BitString::from_parts(crate::bit_string::MAX_BIT_LENGTH, big)
            .expect("max bit");
        assert!(estimate_cell_value_bytes(&Cell::Bit(v)) > MAX_CURSOR_BYTES_PER_SESSION);
    }

    /// 本番の入口と同じく、字句解析の直後に区切り語の省略を補ってから構文検証へ渡す。
    fn tokens_of(sql: &str) -> Vec<Token> {
        crate::sql::lexer::demote_quoted_null(
            tokenize_marked_motion(sql, &Default::default()).expect("tokenize"),
        )
    }

    #[test]
    fn declare_accepts_scan_and_aggregate_inner_select() {
        let stmt = validate_declare_tokens(
            &tokens_of("DECLARE c CURSOR FOR SELECT id FROM documents LIMIT 10"),
            &FakeCatalog,
            Default::default(),
        )
        .expect("scan form accepted");
        match stmt {
            CursorStatement::Declare { name, query, .. } => {
                assert_eq!(name, "c");
                let inner = validate_declare_inner(&query, &FakeCatalog, Default::default())
                    .expect("inner revalidates");
                assert!(matches!(inner, Statement::Scan(_)));
            }
            _ => panic!("expected Declare"),
        }

        let stmt = validate_declare_tokens(
            &tokens_of("DECLARE c2 CURSOR FOR SELECT COUNT(*) AS n FROM documents"),
            &FakeCatalog,
            Default::default(),
        )
        .expect("aggregate form accepted");
        assert!(matches!(stmt, CursorStatement::Declare { .. }));
    }

    /// Issue #3175: JOIN 形の内側を受理する。
    #[test]
    fn declare_accepts_join_inner_select() {
        let stmt = validate_declare_tokens(
            &tokens_of(
                "DECLARE c CURSOR FOR SELECT a.id FROM documents a JOIN documents b ON a.id = b.id LIMIT 5",
            ),
            &FakeCatalog,
            Default::default(),
        )
        .expect("join form accepted");
        let CursorStatement::Declare { query, .. } = stmt else {
            panic!("expected Declare");
        };
        let inner = validate_declare_inner(&query, &FakeCatalog, Default::default())
            .expect("inner revalidates");
        assert!(matches!(inner, Statement::Join(_)));
    }

    fn inner_of(sql: &str) -> Result<Statement, SqlSurfaceError> {
        validate_declare_inner(&tokens_of(sql), &FakeCatalog, Default::default())
    }

    /// Issue #3176: CTE 入力の JOIN を受理し、`cte_inputs` を保持する。
    #[test]
    fn declare_accepts_cte_join_inner_select() {
        let inner = inner_of(
            "WITH w AS (SELECT id FROM documents LIMIT 5) SELECT w.id FROM w JOIN documents b ON w.id = b.id LIMIT 5",
        )
        .expect("cte join accepted");
        match inner {
            Statement::Join(v) => assert!(v.cte_inputs.is_some()),
            other => panic!("expected Join, got {other:?}"),
        }
    }

    /// Issue #3176: 集合演算（UNION／UNION ALL／INTERSECT／EXCEPT）を受理する。
    #[test]
    fn declare_accepts_set_operation_inner_select() {
        for op in [
            "UNION",
            "UNION ALL",
            "UNION DISTINCT",
            "INTERSECT",
            "INTERSECT ALL",
            "INTERSECT DISTINCT",
            "EXCEPT",
            "EXCEPT ALL",
            "EXCEPT DISTINCT",
        ] {
            let sql = format!("SELECT id FROM documents {op} SELECT id FROM documents LIMIT 5");
            let inner = inner_of(&sql).unwrap_or_else(|e| panic!("{op} rejected: {e:?}"));
            assert!(matches!(inner, Statement::SetOperation(_)), "{op}");
        }
    }

    /// Issue #3176: 受理範囲外の形は fail-closed。JOIN を枝に持つ集合演算・`WITH` ＋ 集合演算・
    /// `WITH RECURSIVE`・FROM の派生表は従来どおり拒否する（通常の SELECT でも同じ判定）。
    #[test]
    fn declare_rejects_unsupported_forms() {
        for sql in [
            "SELECT a.id FROM documents a JOIN documents b ON a.id = b.id UNION SELECT id FROM documents",
            "WITH w AS (SELECT id FROM documents LIMIT 5) SELECT id FROM w UNION SELECT id FROM documents",
            "SELECT id FROM (SELECT id FROM documents) AS d",
        ] {
            let err = inner_of(sql).expect_err(sql);
            assert_eq!(err.wire_code(), "42601", "{sql}");
        }
        let err = inner_of(
            "WITH RECURSIVE r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 3) SELECT n FROM r",
        )
        .expect_err("recursive rejected");
        assert_eq!(err.wire_code(), "0A000");
    }

    #[test]
    fn declare_rejects_vector_ranking_select() {
        let err = validate_declare_tokens(
            &tokens_of(
                "DECLARE c CURSOR FOR SELECT id FROM documents ORDER BY embedding <=> '[1.0]' LIMIT 10",
            ),
            &FakeCatalog,
            Default::default(),
        )
        .expect_err("vector ranking SELECT must be rejected");
        assert_eq!(err.wire_code(), "42601");
    }

    fn declare_scroll_of(sql: &str) -> CursorScroll {
        match validate_declare_tokens(&tokens_of(sql), &FakeCatalog, Default::default())
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
        {
            CursorStatement::Declare { scroll, .. } => scroll,
            _ => panic!("expected Declare"),
        }
    }

    #[test]
    fn declare_accepts_scroll_and_sensitivity_options() {
        const Q: &str = "FOR SELECT id FROM documents LIMIT 1";
        for (head, expected) in [
            ("DECLARE c CURSOR", CursorScroll::NoScroll),
            ("DECLARE c SCROLL CURSOR", CursorScroll::Scroll),
            ("DECLARE c NO SCROLL CURSOR", CursorScroll::NoScroll),
            ("declare c scroll cursor", CursorScroll::Scroll),
            ("DECLARE c INSENSITIVE CURSOR", CursorScroll::NoScroll),
            ("DECLARE c ASENSITIVE CURSOR", CursorScroll::NoScroll),
            ("DECLARE c INSENSITIVE SCROLL CURSOR", CursorScroll::Scroll),
            ("DECLARE c SCROLL ASENSITIVE CURSOR", CursorScroll::Scroll),
            (
                "DECLARE c NO SCROLL INSENSITIVE CURSOR",
                CursorScroll::NoScroll,
            ),
            ("DECLARE c SCROLL SCROLL CURSOR", CursorScroll::Scroll),
            (
                "DECLARE c NO SCROLL NO SCROLL CURSOR",
                CursorScroll::NoScroll,
            ),
            (
                "DECLARE c INSENSITIVE INSENSITIVE CURSOR",
                CursorScroll::NoScroll,
            ),
            ("DECLARE c CURSOR WITHOUT HOLD", CursorScroll::NoScroll),
            ("DECLARE c SCROLL CURSOR WITHOUT HOLD", CursorScroll::Scroll),
        ] {
            assert_eq!(
                declare_scroll_of(&format!("{head} {Q}")),
                expected,
                "{head}"
            );
            assert_eq!(
                declare_scroll_of(&format!("{head} {Q};")),
                expected,
                "{head};"
            );
        }
        // カーソル名が修飾語と同じ綴りでも名前の位置が先なので曖昧にならない。
        assert_eq!(
            declare_scroll_of(&format!("DECLARE scroll SCROLL CURSOR {Q}")),
            CursorScroll::Scroll
        );
    }

    // intentional: docs/design/sql-cursor.md
    #[test]
    fn declare_rejects_binary_with_0a000() {
        for sql in [
            "DECLARE c BINARY CURSOR FOR SELECT id FROM documents LIMIT 1",
            "DECLARE c BINARY SCROLL CURSOR FOR SELECT id FROM documents LIMIT 1",
            "DECLARE c BINARY CURSOR WITH HOLD FOR SELECT id FROM documents LIMIT 1",
            "DECLARE c BINARY SCROLL CURSOR WITH HOLD FOR SELECT id FROM documents LIMIT 1;",
        ] {
            let err = validate_declare_tokens(&tokens_of(sql), &FakeCatalog, Default::default())
                .expect_err(sql);
            assert_eq!(err.wire_code(), "0A000", "{sql}");
        }
        // 構文が壊れた文は 0A000 より先に構文エラーになる。
        let err = validate_declare_tokens(
            &tokens_of("DECLARE c CURSOR WITH HOLD FOR SELECT nope"),
            &FakeCatalog,
            Default::default(),
        )
        .expect_err("malformed inner");
        assert_eq!(err.wire_code(), "42601");
    }

    /// `WITH HOLD` は `hold: true`、`WITHOUT HOLD` と指定なしは `hold: false` で受理する。
    #[test]
    fn declare_with_hold_is_accepted() {
        for (sql, hold) in [
            (
                "DECLARE c CURSOR WITH HOLD FOR SELECT id FROM documents LIMIT 1",
                true,
            ),
            (
                "DECLARE c SCROLL CURSOR WITH HOLD FOR SELECT id FROM documents LIMIT 1;",
                true,
            ),
            (
                "DECLARE c CURSOR WITHOUT HOLD FOR SELECT id FROM documents LIMIT 1",
                false,
            ),
            (
                "DECLARE c CURSOR FOR SELECT id FROM documents LIMIT 1",
                false,
            ),
        ] {
            let Ok(CursorStatement::Declare { hold: got, .. }) =
                validate_declare_tokens(&tokens_of(sql), &FakeCatalog, Default::default())
            else {
                panic!("{sql}");
            };
            assert_eq!(got, hold, "{sql}");
        }
    }

    #[test]
    fn declare_rejects_malformed_or_conflicting_options_with_42601() {
        for sql in [
            "DECLARE c NO CURSOR FOR SELECT id FROM documents LIMIT 1",
            "DECLARE c NO FOR SELECT id FROM documents LIMIT 1",
            "DECLARE c SCROLL NO SCROLL CURSOR FOR SELECT id FROM documents LIMIT 1",
            "DECLARE c NO SCROLL SCROLL CURSOR FOR SELECT id FROM documents LIMIT 1",
            "DECLARE c INSENSITIVE ASENSITIVE CURSOR FOR SELECT id FROM documents LIMIT 1",
            "DECLARE c WITH HOLD CURSOR FOR SELECT id FROM documents LIMIT 1",
            "DECLARE c CURSOR SCROLL FOR SELECT id FROM documents LIMIT 1",
            "DECLARE c CURSOR WITH FOR SELECT id FROM documents LIMIT 1",
            "DECLARE c CURSOR WITHOUT FOR SELECT id FROM documents LIMIT 1",
            "DECLARE c CURSOR WITH HOLD WITHOUT HOLD FOR SELECT id FROM documents LIMIT 1",
            "DECLARE c CURSOR WITH HOLD WITH HOLD FOR SELECT id FROM documents LIMIT 1",
            "DECLARE c SCROLL FOR SELECT id FROM documents LIMIT 1",
            "DECLARE c SCROLL CURSOR SELECT id FROM documents LIMIT 1",
            "DECLARE c SCROLL",
            "DECLARE c FOO CURSOR FOR SELECT id FROM documents LIMIT 1",
        ] {
            let err = validate_declare_tokens(&tokens_of(sql), &FakeCatalog, Default::default())
                .expect_err(sql);
            assert_eq!(err.wire_code(), "42601", "{sql}");
        }
    }

    fn fetch_dir(sql: &str) -> Result<FetchDirection, SqlSurfaceError> {
        match validate_fetch_tokens(&tokens_of(sql), &Default::default())? {
            CursorStatement::Fetch { name, direction } => {
                // 名前は文の最後の語（省略形では単独の向き語が名前になる。Issue #3556）。
                let last = sql.trim_end_matches(';').split_whitespace().last();
                assert_eq!(Some(name.as_str()), last, "{sql}");
                Ok(direction)
            }
            other => panic!("not a FETCH: {other:?}"),
        }
    }

    #[test]
    fn fetch_accepts_all_directions() {
        use FetchCount::{All, Rows};
        use FetchDirection::{Absolute, Backward, Current, Forward, Relative};
        for (sql, expect) in [
            ("FETCH 10 FROM c", Forward(Rows(10))),
            ("FETCH FORWARD 10 FROM c", Forward(Rows(10))),
            ("FETCH NEXT FROM c", Forward(Rows(1))),
            ("FETCH NEXT IN c", Forward(Rows(1))),
            ("fetch next in c", Forward(Rows(1))),
            ("FETCH ALL FROM c", Forward(All)),
            ("FETCH ALL IN c", Forward(All)),
            ("fetch all from c", Forward(All)),
            ("FETCH FORWARD ALL FROM c", Forward(All)),
            ("FETCH FORWARD ALL IN c", Forward(All)),
            ("FETCH 1 IN c", Forward(Rows(1))),
            ("FETCH FORWARD 3 FROM c", Forward(Rows(3))),
            ("FETCH FORWARD 3 IN c", Forward(Rows(3))),
            ("FETCH PRIOR FROM c", Backward(Rows(1))),
            ("fetch prior in c", Backward(Rows(1))),
            ("FETCH FIRST FROM c", Absolute(1)),
            ("FETCH LAST FROM c", Absolute(-1)),
            ("FETCH ABSOLUTE 3 FROM c", Absolute(3)),
            ("FETCH ABSOLUTE -2 FROM c", Absolute(-2)),
            ("FETCH ABSOLUTE 0 FROM c", Absolute(0)),
            ("FETCH ABSOLUTE +1 FROM c", Absolute(1)),
            ("FETCH RELATIVE 2 FROM c", Relative(2)),
            ("FETCH RELATIVE -1 FROM c", Relative(-1)),
            ("FETCH RELATIVE 0 FROM c", Current { backward: false }),
            ("FETCH FORWARD FROM c", Forward(Rows(1))),
            ("FETCH FORWARD 0 FROM c", Current { backward: false }),
            ("FETCH FORWARD -2 FROM c", Backward(Rows(2))),
            ("FETCH FORWARD ALL FROM c", Forward(All)),
            ("FETCH BACKWARD FROM c", Backward(Rows(1))),
            ("FETCH BACKWARD 2 FROM c", Backward(Rows(2))),
            ("FETCH BACKWARD -2 FROM c", Forward(Rows(2))),
            ("FETCH BACKWARD 0 FROM c", Current { backward: true }),
            ("FETCH BACKWARD ALL FROM c", Backward(All)),
            ("FETCH -3 FROM c", Backward(Rows(3))),
            ("FETCH +3 FROM c", Forward(Rows(3))),
            // 件数 0 は現在の行の再取得（WIRE-27 (1)。従来の 22000 から受理へ変更）。
            ("FETCH 0 FROM c", Current { backward: false }),
            ("FETCH FROM c", Forward(Rows(1))),
            ("FETCH IN c", Forward(Rows(1))),
            // FROM／IN 省略形（Issue #3556）。
            ("FETCH c", Forward(Rows(1))),
            ("FETCH next", Forward(Rows(1))),
            ("FETCH forward", Forward(Rows(1))),
            ("FETCH NEXT c", Forward(Rows(1))),
            ("FETCH NEXT next", Forward(Rows(1))),
            ("FETCH FORWARD forward", Forward(Rows(1))),
            ("FETCH FORWARD c", Forward(Rows(1))),
            ("FETCH BACKWARD next", Backward(Rows(1))),
            ("FETCH PRIOR c;", Backward(Rows(1))),
            ("FETCH FIRST next", Absolute(1)),
            ("FETCH LAST c", Absolute(-1)),
            ("FETCH ALL c", Forward(All)),
            ("FETCH 1 c", Forward(Rows(1))),
            ("FETCH -1 c", Backward(Rows(1))),
            ("FETCH 0 c", Current { backward: false }),
            ("FETCH ABSOLUTE 2 c", Absolute(2)),
            ("FETCH RELATIVE 2 c", Relative(2)),
            ("FETCH RELATIVE 0 c", Current { backward: false }),
            ("FETCH FORWARD 2 c", Forward(Rows(2))),
            ("FETCH BACKWARD ALL c", Backward(All)),
            ("FETCH FROM next", Forward(Rows(1))),
            // 区切り語の後ろでは従来どおり `in` もカーソル名。
            ("FETCH FROM in", Forward(Rows(1))),
            ("FETCH IN in", Forward(Rows(1))),
            ("FETCH NEXT FROM in", Forward(Rows(1))),
            ("FETCH LAST FROM c;", Absolute(-1)),
            ("FETCH BACKWARD ALL IN c;", Backward(All)),
        ] {
            assert_eq!(fetch_dir(sql).expect(sql), expect, "{sql}");
        }
    }

    #[test]
    fn fetch_rejects_malformed_forms_with_42601() {
        for sql in [
            "FETCH ALL",
            "FETCH FORWARD ALL",
            "FETCH in",
            "FETCH NEXT in",
            "FETCH NEXT FROM",
            "FETCH 5",
            "FETCH ABSOLUTE c",
            "FETCH PRIOR 1 c",
            "FETCH NEXT c d",
            "FETCH FIRST 2 ROWS ONLY",
            "FETCH ALL 3 FROM c",
            "FETCH ALL ALL FROM c",
            "FETCH FORWARD ALL ALL FROM c",
            "FETCH NEXT ALL FROM c",
            "FETCH ALL FROM c extra",
            "FETCH ALL FROM ALL",
            "FETCH PRIOR 1 FROM c",
            "FETCH FIRST 1 FROM c",
            "FETCH LAST 1 FROM c",
            "FETCH ABSOLUTE FROM c",
            "FETCH ABSOLUTE ALL FROM c",
            "FETCH RELATIVE FROM c",
            "FETCH - FROM c",
            "FETCH - - 1 FROM c",
            "FETCH + - 1 FROM c",
            "FETCH ABSOLUTE 1.5 FROM c",
            "FETCH ABSOLUTE 4294967296 FROM c",
            "FETCH RELATIVE -4294967296 FROM c",
            "FETCH 4294967296 FROM c",
            "FETCH BACKWARD BACKWARD 1 FROM c",
            "FETCH FORWARD NEXT FROM c",
            "FETCH FORWARD FORWARD 1 FROM c",
            "FETCH NEXT 3 FROM c",
            "FETCH 1 IN FROM c",
            "FETCH 1 FROM IN c",
            "FETCH 1 FROM c extra",
            "FETCH FROM",
            "FETCH",
        ] {
            let err = fetch_dir(sql).expect_err(sql);
            assert_eq!(err.wire_code(), "42601", "{sql}");
        }
        for sql in ["FETCH 1 FROM c;;", "FETCH LAST FROM c;;"] {
            let err = fetch_dir(sql).expect_err(sql);
            assert_eq!(err.wire_code(), "42601", "{sql}");
        }
    }

    #[test]
    fn fetch_row_count_limit_applies_to_absolute_value() {
        // 行数として扱う件数は絶対値が上限（既定 10000）を超えると 22000（従来どおり）。
        for sql in [
            "FETCH 10001 FROM c",
            "FETCH 10001 c",
            "FETCH -10001 FROM c",
            "FETCH FORWARD 10001 FROM c",
            "FETCH FORWARD -10001 FROM c",
            "FETCH BACKWARD 10001 FROM c",
            "FETCH BACKWARD -10001 FROM c",
            "FETCH 4294967295 FROM c",
        ] {
            let err = fetch_dir(sql).expect_err(sql);
            assert_eq!(err.wire_code(), "22000", "{sql}");
        }
        // ABSOLUTE／RELATIVE は位置であり行数上限の対象外（u32 に収まれば受理）。
        assert_eq!(
            fetch_dir("FETCH ABSOLUTE 4294967295 FROM c").expect("abs"),
            FetchDirection::Absolute(4_294_967_295)
        );
        assert_eq!(
            fetch_dir("FETCH RELATIVE -4294967295 FROM c").expect("rel"),
            FetchDirection::Relative(-4_294_967_295)
        );
    }

    #[test]
    fn quoted_value_function_names_are_accepted_as_cursor_names() {
        // 引用付きの値関数予約語は demote_quoted_null 後も QuotedNull で残るため、
        // カーソル名位置でも受理する（識別子としての従来挙動の維持）。
        let toks = |sql: &str| {
            crate::sql::lexer::demote_quoted_null(
                crate::sql::lexer::tokenize_marked(sql).expect("tokenize"),
            )
        };
        let stmt = validate_close_tokens(&toks("CLOSE \"current_date\"")).expect("close");
        assert_eq!(
            stmt,
            CursorStatement::Close {
                name: "current_date".to_string()
            }
        );
        assert!(
            validate_fetch_tokens(&toks("FETCH 1 FROM \"current_date\""), &Default::default())
                .is_ok()
        );
        let declare = validate_declare_tokens(
            &toks("DECLARE \"current_date\" CURSOR FOR SELECT COUNT(*) FROM documents"),
            &FakeCatalog,
            Default::default(),
        );
        assert!(declare.is_ok(), "{declare:?}");
    }

    #[test]
    fn close_all_is_accepted() {
        for sql in ["CLOSE ALL", "close all", "CLOSE ALL;"] {
            let stmt = validate_close_tokens(&tokens_of(sql)).expect(sql);
            assert_eq!(stmt, CursorStatement::CloseAll, "{sql}");
        }
        for sql in ["CLOSE ALL;;", "CLOSE ALL x", "CLOSE ALL ALL", "CLOSE"] {
            let err = validate_close_tokens(&tokens_of(sql)).expect_err(sql);
            assert_eq!(err.wire_code(), "42601", "{sql}");
        }
        let stmt = validate_close_tokens(&tokens_of("CLOSE c")).expect("accepted");
        assert_eq!(
            stmt,
            CursorStatement::Close {
                name: "c".to_string()
            }
        );
    }

    #[test]
    fn registry_close_all_resets_count_and_charge() {
        let mut registry = CursorRegistry::new();
        let empty = QueryResult {
            columns: vec![],
            rows: vec![],
        };
        for i in 0..MAX_CURSORS_PER_SESSION {
            registry
                .declare(format!("c{i}"), empty.clone(), CursorScroll::NoScroll)
                .expect("within limit");
        }
        registry.close_all();
        assert_eq!(registry.charged_bytes(), 0);
        assert!(!registry.contains("c0"));
        for i in 0..MAX_CURSORS_PER_SESSION {
            registry
                .declare(format!("n{i}"), empty.clone(), CursorScroll::NoScroll)
                .expect("slots freed");
        }
    }

    #[test]
    fn cursor_registry_enforces_count_and_byte_limits() {
        let mut registry = CursorRegistry::new();
        let empty = QueryResult {
            columns: vec![],
            rows: vec![],
        };
        for i in 0..MAX_CURSORS_PER_SESSION {
            registry
                .declare(format!("c{i}"), empty.clone(), CursorScroll::NoScroll)
                .expect("within limit");
        }
        let err = registry
            .declare(
                "overflow".to_string(),
                empty.clone(),
                CursorScroll::NoScroll,
            )
            .expect_err("count limit exceeded");
        assert_eq!(err.wire_code(), "54000");

        registry.close("c0").expect("close existing");
        registry
            .declare("c0".to_string(), empty, CursorScroll::NoScroll)
            .expect("slot freed after close");
    }

    /// `close_declared_since` は水位以上のカーソルだけを閉じ、残りの位置・バイト合計を保ち、
    /// `next_id` を戻さない（Issue #1946）。
    #[test]
    fn close_declared_since_closes_only_newer_cursors() {
        let row = |id: u64| crate::sql::exec::ResultRow {
            id,
            score: 0.0,
            cells: vec![],
        };
        let result = |ids: &[u64]| QueryResult {
            columns: vec![],
            rows: ids.iter().map(|i| row(*i)).collect(),
        };
        let mut registry = CursorRegistry::new();
        registry
            .declare(
                "old".to_string(),
                result(&[1, 2, 3]),
                CursorScroll::NoScroll,
            )
            .unwrap();
        registry.fwd("old", 1).unwrap();
        let old_bytes = registry.total_bytes;
        let watermark = peek_test_id();
        registry
            .declare("new1".to_string(), result(&[4, 5]), CursorScroll::NoScroll)
            .unwrap();
        registry
            .declare("new2".to_string(), result(&[6]), CursorScroll::NoScroll)
            .unwrap();

        registry.close_declared_since(watermark);

        assert_eq!(registry.fwd("new1", 1).unwrap_err().wire_code(), "34000");
        assert_eq!(registry.close("new2").unwrap_err().wire_code(), "34000");
        assert_eq!(registry.total_bytes, old_bytes);
        // 位置は保たれ、続きの 2 件が返る。
        let rest = registry.fwd("old", 10).unwrap();
        assert_eq!(
            rest.rows.iter().map(|r| r.id).collect::<Vec<_>>(),
            vec![2, 3]
        );
    }

    #[test]
    fn cursor_registry_rejects_duplicate_name() {
        let mut registry = CursorRegistry::new();
        let empty = QueryResult {
            columns: vec![],
            rows: vec![],
        };
        registry
            .declare("c".to_string(), empty.clone(), CursorScroll::NoScroll)
            .expect("first declare");
        let err = registry
            .declare("c".to_string(), empty, CursorScroll::NoScroll)
            .expect_err("duplicate name rejected");
        assert_eq!(err.wire_code(), "22000");
    }

    /// `CLOSE` 後に同名で再 `DECLARE` すると、`cursor_id` は必ず前のインスタンス
    /// と異なる値になる（単調増加。wire-server 拡張クエリの portal 束縛検証が
    /// 名前だけでなくこの識別子で「別インスタンス」を判別できることの前提）。
    #[test]
    fn cursor_id_is_monotonic_across_close_and_redeclare_with_same_name() {
        let mut registry = CursorRegistry::new();
        let empty = QueryResult {
            columns: vec![],
            rows: vec![],
        };
        registry
            .declare("c".to_string(), empty.clone(), CursorScroll::NoScroll)
            .expect("first declare");
        let first_id = registry.cursor_id("c").expect("cursor exists");

        registry.close("c").expect("close succeeds");
        assert_eq!(
            registry.cursor_id("c"),
            None,
            "closed cursor must not resolve an id"
        );

        registry
            .declare("c".to_string(), empty, CursorScroll::NoScroll)
            .expect("redeclare succeeds after close");
        let second_id = registry.cursor_id("c").expect("cursor exists again");

        assert_ne!(
            first_id, second_id,
            "redeclare with the same name must yield a distinct instance id"
        );
        assert!(
            second_id > first_id,
            "cursor id must increase monotonically"
        );
    }

    fn rows_result(n: u64) -> QueryResult {
        QueryResult {
            columns: vec![],
            rows: (1..=n)
                .map(|id| crate::sql::exec::ResultRow {
                    id,
                    score: 0.0,
                    cells: vec![],
                })
                .collect(),
        }
    }

    fn declare_with_other(
        reg: &mut CursorRegistry,
        name: &str,
        result: QueryResult,
        hold: bool,
        other: Option<&CursorRegistry>,
    ) -> Result<(), SqlSurfaceError> {
        let id = TEST_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        reg.declare_with_hold(
            name.into(),
            result,
            CursorScroll::NoScroll,
            hold,
            id,
            other,
            None,
        )
    }

    fn cells_result(rows: usize, cells: Vec<Cell>) -> QueryResult {
        QueryResult {
            columns: vec![],
            rows: (0..rows)
                .map(|id| crate::sql::exec::ResultRow {
                    id: id as u64,
                    score: 0.0,
                    cells: cells.clone(),
                })
                .collect(),
        }
    }

    const ROW_STRUCT: usize = std::mem::size_of::<crate::sql::exec::ResultRow>();
    const CELL_STRUCT: usize = std::mem::size_of::<Cell>();

    /// 代表的な列型の課金値は「行の構造体 + セルの構造体 + 中身」と一致する（二重に数えない）。
    #[test]
    fn cursor_charge_is_row_struct_plus_cell_struct_plus_payload() {
        let bit = crate::bit_string::BitString::parse_text(&"1".repeat(64), 64).expect("parse");
        let texts = crate::row_codec::ArrayValue::Text(vec![Some("ab".into()), None]);
        let array_payload = 2 + 2 * std::mem::size_of::<Option<String>>();
        let record = vec![Cell::SignedInteger(1), Cell::Text("abc".into())];
        let record_payload = 2 * CELL_STRUCT + 3;
        let cases: Vec<(Cell, usize)> = vec![
            (Cell::Null, 0),
            (Cell::Bool(true), 0),
            (Cell::SignedInteger(1), 0),
            (Cell::Float(1.0), 0),
            (Cell::Date(1), 0),
            (Cell::Timestamp(1), 0),
            (Cell::TimestampTz(1), 0),
            (Cell::Text("abc".into()), 3),
            (Cell::Vector(vec![0.0; 8]), 32),
            (Cell::Bit(bit), 64),
            (Cell::Array(texts), array_payload),
            (Cell::Record(record.clone()), record_payload),
            (
                Cell::RecordArray(vec![record]),
                std::mem::size_of::<Vec<Cell>>() + record_payload,
            ),
        ];
        for (cell, payload) in cases {
            let result = cells_result(3, vec![cell.clone(), cell.clone()]);
            assert_eq!(
                estimate_result_bytes(&result),
                3 * (ROW_STRUCT + 2 * (CELL_STRUCT + payload)),
                "{cell:?}"
            );
        }
    }

    /// どの variant も課金値が値の長さの見積り以上（上限が緩む経路が無い）。
    #[test]
    fn cursor_charge_is_never_below_the_value_length_estimate() {
        use crate::row_codec::ArrayValue;
        let bit = crate::bit_string::BitString::parse_text("1010", 4).expect("bit");
        let sparse =
            crate::sparse_vector::SparseVector::parse_text("{1:1,3:2}/5", 5, 8).expect("sparsevec");
        let numeric = crate::numeric::Decimal::from_parts(1, 0).expect("numeric");
        let record = vec![Cell::Numeric(numeric); 100];
        let samples = vec![
            Cell::Null,
            Cell::Integer(1),
            Cell::Text("x".repeat(1000)),
            Cell::Vector(vec![0.0; 1000]),
            Cell::Float(1.0),
            Cell::Bool(false),
            Cell::SignedInteger(-1),
            Cell::Date(0),
            Cell::Timestamp(0),
            Cell::Time(0),
            Cell::TimestampTz(0),
            Cell::Interval(crate::datetime::Interval {
                months: 1,
                days: 1,
                micros: 1,
            }),
            Cell::Bit(bit),
            Cell::Oid(1),
            Cell::SparseVec(sparse),
            Cell::Array(ArrayValue::Numeric(vec![Some(numeric); 100])),
            Cell::Array(ArrayValue::Bool(vec![None; 100])),
            Cell::Bytes(vec![0; 1000]),
            Cell::Json("{}".into()),
            Cell::Numeric(numeric),
            Cell::Uuid(
                crate::uuid::parse_uuid_text("00000000-0000-0000-0000-000000000000").expect("uuid"),
            ),
            Cell::Record(record.clone()),
            Cell::RecordArray(vec![record; 10]),
            Cell::RecordArray(vec![Vec::new(); 10]),
        ];
        for cell in samples {
            assert!(
                estimate_cell_bytes(&cell) >= estimate_cell_value_bytes(&cell),
                "{cell:?}"
            );
        }
        let empty = cells_result(1, vec![]);
        assert!(estimate_result_bytes(&empty) >= estimate_result_value_bytes(&empty));
    }

    #[test]
    fn cursor_charge_counts_bit_by_text_length() {
        let v = crate::bit_string::BitString::parse_text(&"1".repeat(64), 64).expect("parse");
        assert_eq!(estimate_cell_bytes(&Cell::Bit(v)), CELL_STRUCT + 64);
        let big = vec![
            0u8;
            crate::bit_string::byte_len_for_bits(crate::bit_string::MAX_BIT_LENGTH)
                .expect("len")
        ];
        let v = crate::bit_string::BitString::from_parts(crate::bit_string::MAX_BIT_LENGTH, big)
            .expect("max bit");
        assert!(estimate_cell_bytes(&Cell::Bit(v)) > MAX_CURSOR_BYTES_PER_SESSION);
    }

    /// `NULL` 主体の持ち越しは 1 本ごとに構造体の分だけ生成予算を減らす。`CLOSE` で全部戻り、
    /// COMMIT の移動では再課金しない。
    #[test]
    fn held_null_cursors_consume_the_struct_bytes_of_the_generation_budget() {
        let one = 1000 * (ROW_STRUCT + 10 * CELL_STRUCT);
        let mut held = CursorRegistry::new();
        let mut tx = CursorRegistry::new();
        for name in ["a", "b", "c"] {
            let before = tx.remaining_bytes(Some(&held));
            declare_with_other(
                &mut tx,
                name,
                cells_result(1000, vec![Cell::Null; 10]),
                true,
                Some(&held),
            )
            .unwrap();
            assert_eq!(before - tx.remaining_bytes(Some(&held)), one);
            tx.move_held_into(&mut held);
            assert_eq!(before - tx.remaining_bytes(Some(&held)), one);
        }
        assert_eq!(held.charged_bytes(), 3 * one);
        for name in ["a", "b", "c"] {
            held.close(name).unwrap();
        }
        assert_eq!(held.charged_bytes(), 0);
    }

    /// 登録時の境界: 合計がちょうど上限なら登録し、1 バイト超過は `54000` で何も変えない。
    #[test]
    fn cursor_charge_at_the_session_limit_is_accepted_and_one_over_is_rejected() {
        let overhead = ROW_STRUCT + CELL_STRUCT;
        let exact = |extra: usize| {
            cells_result(
                1,
                vec![Cell::Text(
                    "x".repeat(MAX_CURSOR_BYTES_PER_SESSION - overhead + extra),
                )],
            )
        };
        let mut reg = CursorRegistry::new();
        let err = declare_with_other(&mut reg, "over", exact(1), false, None).unwrap_err();
        assert_eq!(err.wire_code(), "54000");
        assert_eq!((reg.len(), reg.charged_bytes()), (0, 0));
        declare_with_other(&mut reg, "exact", exact(0), false, None).unwrap();
        assert_eq!(reg.charged_bytes(), MAX_CURSOR_BYTES_PER_SESSION);
    }

    #[test]
    fn count_limit_is_combined_with_other_registry() {
        let mut held = CursorRegistry::new();
        for i in 0..6 {
            held.declare_h(
                format!("h{i}"),
                rows_result(1),
                CursorScroll::NoScroll,
                true,
            )
            .unwrap();
        }
        let mut tx = CursorRegistry::new();
        for i in 0..(MAX_CURSORS_PER_SESSION - 6) {
            declare_with_other(
                &mut tx,
                &format!("t{i}"),
                rows_result(1),
                false,
                Some(&held),
            )
            .unwrap();
        }
        let err = tx
            .ensure_capacity_for_declare("x", Some(&held))
            .unwrap_err();
        assert_eq!(err.wire_code(), "54000");
        let err = declare_with_other(&mut tx, "x", rows_result(1), false, Some(&held)).unwrap_err();
        assert_eq!(err.wire_code(), "54000");
        // 相手側なしなら自登録簿の本数だけで判定する。
        tx.ensure_capacity_for_declare("x", None).unwrap();
    }

    #[test]
    fn held_only_count_limit_and_duplicate_in_other() {
        let mut held = CursorRegistry::new();
        for i in 0..MAX_CURSORS_PER_SESSION {
            held.declare_h(
                format!("h{i}"),
                rows_result(1),
                CursorScroll::NoScroll,
                true,
            )
            .unwrap();
        }
        assert_eq!(
            held.ensure_capacity_for_declare("x", None)
                .unwrap_err()
                .wire_code(),
            "54000"
        );
        let mut held2 = CursorRegistry::new();
        held2
            .declare_h("a".into(), rows_result(1), CursorScroll::NoScroll, true)
            .unwrap();
        let tx = CursorRegistry::new();
        assert_eq!(
            tx.ensure_capacity_for_declare("a", Some(&held2))
                .unwrap_err()
                .wire_code(),
            "22000"
        );
    }

    #[test]
    fn remaining_bytes_and_registration_are_combined() {
        let mut held = CursorRegistry::new();
        held.declare_h("h".into(), rows_result(3), CursorScroll::NoScroll, true)
            .unwrap();
        let tx = CursorRegistry::new();
        assert_eq!(
            tx.remaining_bytes(Some(&held)),
            MAX_CURSOR_BYTES_PER_SESSION - held.charged_bytes()
        );
        held.total_bytes = MAX_CURSOR_BYTES_PER_SESSION;
        assert_eq!(tx.remaining_bytes(Some(&held)), 0);
        assert_eq!(tx.remaining_bytes(None), MAX_CURSOR_BYTES_PER_SESSION);

        // 登録時の最後の検査: 合計が上限を超えると登録されない。
        held.total_bytes = MAX_CURSOR_BYTES_PER_SESSION - 1;
        let mut tx = CursorRegistry::new();
        let err = declare_with_other(&mut tx, "t", rows_result(2), false, Some(&held)).unwrap_err();
        assert_eq!(err.wire_code(), "54000");
        assert_eq!(tx.len(), 0);
        assert_eq!(tx.charged_bytes(), 0);
    }

    #[test]
    fn move_held_into_transfers_charge_without_recharging() {
        let mut held = CursorRegistry::new();
        held.declare_h("h0".into(), rows_result(2), CursorScroll::NoScroll, true)
            .unwrap();
        let mut tx = CursorRegistry::new();
        declare_with_other(&mut tx, "a", rows_result(3), true, Some(&held)).unwrap();
        declare_with_other(&mut tx, "b", rows_result(4), false, Some(&held)).unwrap();
        let before_total = held.charged_bytes() + tx.charged_bytes();
        let held_before = held.charged_bytes();
        let a_bytes = estimate_result_bytes(&rows_result(3));
        let b_bytes = estimate_result_bytes(&rows_result(4));
        tx.move_held_into(&mut held);
        assert_eq!(held.charged_bytes(), held_before + a_bytes);
        assert_eq!(tx.charged_bytes(), b_bytes);
        assert_eq!(held.len(), 2);
        assert_eq!(held.charged_bytes() + tx.charged_bytes(), before_total);
    }

    /// Tx 登録簿に 5 行の `WITH HOLD` を宣言し 3 行進めた状態（FETCH portal が中断した状況）。
    fn suspended_hold() -> (CursorRegistry, u64) {
        let mut tx = CursorRegistry::new();
        tx.declare_h("h".into(), rows_result(5), CursorScroll::Scroll, true)
            .unwrap();
        tx.fwd("h", 3).unwrap();
        let id = tx.cursor_id("h").unwrap();
        (tx, id)
    }

    #[test]
    fn abandoned_close_before_move_is_not_carried_over() {
        let (mut tx, id) = suspended_hold();
        let mut held = CursorRegistry::new();
        assert!(close_abandoned_cursor(Some(&mut tx), &mut held, id));
        tx.move_held_into(&mut held);
        assert_eq!(held.fwd("h", 1).unwrap_err().wire_code(), "34000");
        assert_eq!(tx.total_bytes, 0);
        assert_eq!(held.total_bytes, 0);
    }

    #[test]
    fn abandoned_close_after_move_closes_held_instance() {
        let (mut tx, id) = suspended_hold();
        let mut held = CursorRegistry::new();
        tx.move_held_into(&mut held);
        assert!(close_abandoned_cursor(Some(&mut tx), &mut held, id));
        assert_eq!(held.fwd("h", 1).unwrap_err().wire_code(), "34000");
        assert_eq!(held.total_bytes, 0);
        assert_eq!(tx.total_bytes, 0);
    }

    #[test]
    fn abandoned_close_reaches_previously_held_instance() {
        let (mut tx, id) = suspended_hold();
        let mut held = CursorRegistry::new();
        tx.move_held_into(&mut held);
        let mut next_tx = CursorRegistry::new();
        next_tx
            .declare_h("other".into(), rows_result(2), CursorScroll::NoScroll, true)
            .unwrap();
        assert!(close_abandoned_cursor(Some(&mut next_tx), &mut held, id));
        assert_eq!(held.fwd("h", 1).unwrap_err().wire_code(), "34000");
        assert_eq!(next_tx.fwd("other", 1).unwrap().rows.len(), 1);
    }

    #[test]
    fn move_without_abandoned_portal_keeps_position() {
        let (mut tx, id) = suspended_hold();
        let mut held = CursorRegistry::new();
        tx.move_held_into(&mut held);
        assert_eq!(held.cursor_id("h"), Some(id));
        let next = held.fwd("h", 1).unwrap();
        assert_eq!(next.rows.iter().map(|r| r.id).collect::<Vec<_>>(), vec![4]);
        assert!(
            held.back("h", FetchCount::Rows(1), 100).is_ok(),
            "scroll is preserved"
        );
        assert!(tx.cursor_id("h").is_none());
    }

    #[test]
    fn close_held_by_id_ignores_without_hold() {
        let mut tx = CursorRegistry::new();
        tx.declare("w".into(), rows_result(2), CursorScroll::NoScroll)
            .unwrap();
        let id = tx.cursor_id("w").unwrap();
        let mut held = CursorRegistry::new();
        assert!(!close_abandoned_cursor(Some(&mut tx), &mut held, id));
        assert!(tx.cursor_id("w").is_some());
        tx.move_held_into(&mut held);
        assert!(tx.cursor_id("w").is_some());
        assert!(held.cursor_id("w").is_none());
        assert!(!tx.close_held_by_id(u64::MAX));
    }

    #[test]
    fn close_by_id_closes_without_hold_and_releases_bytes() {
        let mut tx = CursorRegistry::new();
        tx.declare("w".into(), rows_result(2), CursorScroll::NoScroll)
            .unwrap();
        let id = tx.cursor_id("w").unwrap();
        assert!(tx.total_bytes > 0);
        assert!(tx.close_by_id(id));
        assert_eq!(tx.fwd("w", 1).unwrap_err().wire_code(), "34000");
        assert_eq!(tx.total_bytes, 0);
        assert!(!tx.close_by_id(id));
    }

    #[test]
    fn close_by_id_does_not_touch_same_name_other_instance() {
        let mut tx = CursorRegistry::new();
        tx.declare("w".into(), rows_result(2), CursorScroll::NoScroll)
            .unwrap();
        let old_id = tx.cursor_id("w").unwrap();
        tx.close("w").unwrap();
        tx.declare("w".into(), rows_result(2), CursorScroll::NoScroll)
            .unwrap();
        assert!(!tx.close_by_id(old_id));
        assert_eq!(tx.fwd("w", 1).unwrap().rows.len(), 1);
    }

    #[test]
    fn pending_mark_rejects_fetch_with_55000_and_keeps_position() {
        let (mut tx, id) = suspended_hold();
        tx.set_pending_by_id(id, true);
        let err = tx.fwd("h", 1).unwrap_err();
        assert_eq!(err.wire_code(), "55000");
        assert!(matches!(
            err,
            SqlSurfaceError::CursorPendingInSuspendedPortal
        ));
        assert_eq!(tx.fwd("missing", 1).unwrap_err().wire_code(), "34000");
        tx.set_pending_by_id(id, false);
        let next = tx.fwd("h", 1).unwrap();
        assert_eq!(next.rows.iter().map(|r| r.id).collect::<Vec<_>>(), vec![4]);
    }

    #[test]
    fn pending_mark_survives_move_and_ignores_without_hold() {
        let (mut tx, id) = suspended_hold();
        tx.declare("w".into(), rows_result(2), CursorScroll::NoScroll)
            .unwrap();
        let wid = tx.cursor_id("w").unwrap();
        tx.set_pending_by_id(id, true);
        tx.set_pending_by_id(wid, true);
        let mut held = CursorRegistry::new();
        tx.move_held_into(&mut held);
        assert_eq!(held.fwd("h", 1).unwrap_err().wire_code(), "55000");
        assert_eq!(tx.fwd("w", 1).unwrap().rows.len(), 1);
        assert!(held.close("h").is_ok(), "CLOSE ignores the mark");
    }

    #[test]
    fn close_held_by_id_does_not_touch_same_name_other_instance() {
        let (mut tx, old_id) = suspended_hold();
        assert!(tx.close_held_by_id(old_id));
        tx.declare_h("h".into(), rows_result(2), CursorScroll::NoScroll, true)
            .unwrap();
        assert!(!tx.close_held_by_id(old_id));
        assert_eq!(tx.fwd("h", 1).unwrap().rows.len(), 1);
    }

    #[test]
    fn fetch_paginates_and_stops_at_end() {
        let mut registry = CursorRegistry::new();
        let rows: Vec<crate::sql::exec::ResultRow> = (0..5)
            .map(|i| crate::sql::exec::ResultRow {
                id: i,
                score: 0.0,
                cells: vec![],
            })
            .collect();
        registry
            .declare(
                "c".to_string(),
                QueryResult {
                    columns: vec![],
                    rows,
                },
                CursorScroll::NoScroll,
            )
            .expect("declare");

        let page1 = registry.fwd("c", 2).expect("fetch page 1");
        assert_eq!(
            page1.rows.iter().map(|r| r.id).collect::<Vec<_>>(),
            vec![0, 1]
        );
        let page2 = registry.fwd("c", 2).expect("fetch page 2");
        assert_eq!(
            page2.rows.iter().map(|r| r.id).collect::<Vec<_>>(),
            vec![2, 3]
        );
        let page3 = registry.fwd("c", 2).expect("fetch page 3");
        assert_eq!(page3.rows.iter().map(|r| r.id).collect::<Vec<_>>(), vec![4]);
        let page4 = registry.fwd("c", 2).expect("fetch page 4 (empty)");
        assert!(page4.rows.is_empty());
    }

    fn registry_with_rows(n: i64) -> CursorRegistry {
        let mut registry = CursorRegistry::new();
        let rows: Vec<crate::sql::exec::ResultRow> = (0..n)
            .map(|i| crate::sql::exec::ResultRow {
                id: i as _,
                score: 0.0,
                cells: vec![],
            })
            .collect();
        registry
            .declare(
                "c".to_string(),
                QueryResult {
                    columns: vec![],
                    rows,
                },
                CursorScroll::NoScroll,
            )
            .expect("declare");
        registry
    }

    /// Issue #3174: FETCH ALL は残り全行を返して末尾へ進み、以降は 0 行。
    #[test]
    fn fetch_all_returns_remaining_rows_and_moves_to_end() {
        let mut registry = registry_with_rows(5);
        registry.fwd("c", 2).expect("fetch 2");
        let rest = registry.fwd_all("c", 10).expect("fetch all");
        assert_eq!(
            rest.rows.iter().map(|r| r.id).collect::<Vec<_>>(),
            vec![2, 3, 4]
        );
        assert!(registry.fwd_all("c", 10).expect("again").rows.is_empty());
        assert!(registry.fwd("c", 1).expect("next").rows.is_empty());
    }

    /// Issue #3174: cap 超過は 54000 で部分払い出しも位置変更もしない。
    #[test]
    fn fetch_all_over_row_cap_is_54000_without_advancing() {
        let mut registry = registry_with_rows(5);
        let err = registry.fwd_all("c", 4).expect_err("over cap");
        assert_eq!(err.wire_code(), "54000");
        let page = registry.fwd("c", 2).expect("fetch 2");
        assert_eq!(
            page.rows.iter().map(|r| r.id).collect::<Vec<_>>(),
            vec![0, 1]
        );
        let rest = registry.fwd_all("c", 3).expect("exactly cap");
        assert_eq!(rest.rows.len(), 3);
    }

    #[test]
    fn fetch_all_rejects_unknown_name_with_34000() {
        let mut registry = CursorRegistry::new();
        let err = registry.fwd_all("missing", 10).expect_err("not found");
        assert_eq!(err.wire_code(), "34000");
    }

    #[test]
    fn fetch_and_close_reject_unknown_name_with_34000() {
        let mut registry = CursorRegistry::new();
        let err = registry.fwd("missing", 1).expect_err("not found");
        assert_eq!(err.wire_code(), "34000");
        let err = registry.close("missing").expect_err("not found");
        assert_eq!(err.wire_code(), "34000");
    }

    /// Issue #3171: 末尾の単一 `;` を受理し、`;;` は 42601 のまま。
    #[test]
    fn trailing_semicolon_is_accepted_for_cursor_statements() {
        assert_eq!(
            validate_fetch_tokens(&tokens_of("FETCH 1 FROM c;"), &Default::default())
                .expect("fetch"),
            CursorStatement::Fetch {
                name: "c".to_string(),
                direction: FetchDirection::Forward(FetchCount::Rows(1))
            }
        );
        assert!(
            validate_fetch_tokens(&tokens_of("FETCH FORWARD 1 FROM c;"), &Default::default())
                .is_ok()
        );
        for sql in [
            "FETCH NEXT FROM c;",
            "FETCH 1 IN c;",
            "FETCH ALL FROM c;",
            "FETCH FORWARD ALL IN c;",
        ] {
            assert!(
                validate_fetch_tokens(&tokens_of(sql), &Default::default()).is_ok(),
                "{sql}"
            );
        }
        assert_eq!(
            validate_close_tokens(&tokens_of("CLOSE c;")).expect("close"),
            CursorStatement::Close {
                name: "c".to_string()
            }
        );
        let declare = validate_declare_tokens(
            &tokens_of("DECLARE c CURSOR FOR SELECT COUNT(*) FROM documents;"),
            &FakeCatalog,
            Default::default(),
        );
        assert!(declare.is_ok(), "{declare:?}");
        for sql in ["CLOSE c;;", "CLOSE ALL;;"] {
            let err = validate_close_tokens(&tokens_of(sql)).expect_err(sql);
            assert_eq!(err.wire_code(), "42601", "{sql}");
        }
        for sql in ["FETCH 1 FROM c;;", "FETCH ALL FROM c;;"] {
            let err = validate_fetch_tokens(&tokens_of(sql), &Default::default()).expect_err(sql);
            assert_eq!(err.wire_code(), "42601", "{sql}");
        }
    }

    fn rows_of(r: &QueryResult) -> Vec<u64> {
        r.rows.iter().map(|x| x.id).collect()
    }

    /// 位置 1 始まりの素朴な参照モデル（PG の portal 位置の式。WIRE-27 (5)(6)）。
    #[derive(Clone, Copy)]
    enum Op {
        Fwd(usize),
        FwdAll,
        Back(usize),
    }

    fn reference_step(pos: usize, len: usize, op: Op) -> (usize, Vec<usize>) {
        // 戻り値は新しい位置と返す行番号（1 始まり・払い出し順）。
        match op {
            Op::Fwd(n) => {
                let rows: Vec<usize> = (pos + 1..=(pos + n).min(len)).collect();
                (if pos + n <= len { pos + n } else { len + 1 }, rows)
            }
            Op::FwdAll => ((len + 1), (pos + 1..=len).collect()),
            Op::Back(n) => {
                let new = pos.saturating_sub(n);
                let mut rows = Vec::new();
                let mut r = pos.saturating_sub(1);
                while r >= new.max(1) && r >= 1 {
                    rows.push(r);
                    r -= 1;
                }
                (new, rows)
            }
        }
    }

    #[test]
    fn cursor_position_stays_within_bounds_and_matches_reference_model() {
        let ops: Vec<Op> = (0..=7)
            .map(Op::Fwd)
            .chain(std::iter::once(Op::FwdAll))
            .chain((0..=7).map(Op::Back))
            .collect();
        for len in 0..=5usize {
            // 長さ 3 の全操作列を列挙する。
            for a in &ops {
                for b in &ops {
                    for c in &ops {
                        let mut p = CursorPosition::new(len);
                        let mut model = 0usize;
                        for op in [*a, *b, *c] {
                            let (new_model, expect_rows) = reference_step(model, len, op);
                            let range = match op {
                                Op::Fwd(n) => p.forward(n),
                                Op::FwdAll => p.forward_all(),
                                Op::Back(n) => p.backward(n),
                            };
                            assert!(p.get() <= len + 1, "pos bound");
                            assert!(range.start <= range.end && range.end <= len, "range");
                            let mut got: Vec<usize> = range.map(|i| i + 1).collect();
                            if matches!(op, Op::Back(_)) {
                                got.reverse();
                            }
                            assert_eq!(got, expect_rows, "len={len}");
                            assert_eq!(p.get(), new_model, "len={len}");
                            model = new_model;
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn cursor_position_boundary_examples() {
        // N 行ちょうど取得した後は位置 N、続く FETCH は 0 行で位置 N+1。
        let mut p = CursorPosition::new(3);
        assert_eq!(p.forward(3), 0..3);
        assert_eq!(p.get(), 3);
        assert_eq!(p.forward(1), 3..3);
        assert_eq!(p.get(), 4);
        // N+1 からの backward(1) は N 行目（添字 2）。
        assert_eq!(p.backward(1), 2..3);
        assert_eq!(p.get(), 3);
        // N=0 の forward は位置 1（= N+1）で 0 行。
        let mut e = CursorPosition::new(0);
        assert_eq!(e.forward(1), 0..0);
        assert_eq!(e.get(), 1);
        assert_eq!(e.backward(5), 0..0);
        assert_eq!(e.get(), 0);
    }

    fn registry_with_scroll(n: i64, scroll: CursorScroll) -> CursorRegistry {
        let mut registry = CursorRegistry::new();
        let rows: Vec<crate::sql::exec::ResultRow> = (0..n)
            .map(|i| crate::sql::exec::ResultRow {
                id: i as _,
                score: 0.0,
                cells: vec![],
            })
            .collect();
        registry
            .declare(
                "c".to_string(),
                QueryResult {
                    columns: vec![],
                    rows,
                },
                scroll,
            )
            .expect("declare");
        registry
    }

    #[test]
    fn fetch_backward_on_no_scroll_is_55000_and_keeps_position() {
        for scroll in [CursorScroll::NoScroll, CursorScroll::default()] {
            let mut registry = registry_with_scroll(5, scroll);
            registry.fwd("c", 2).expect("fetch");
            for count in [FetchCount::Rows(1), FetchCount::All] {
                let err = registry.back("c", count, 100).expect_err("no scroll");
                assert_eq!(err.wire_code(), "55000");
                assert_eq!(err.to_string(), "cursor can only scan forward");
            }
            assert_eq!(rows_of(&registry.fwd("c", 2).expect("next")), vec![2, 3]);
        }
    }

    #[test]
    fn fetch_backward_on_scroll_returns_rows_in_reverse() {
        let mut registry = registry_with_scroll(5, CursorScroll::Scroll);
        registry.fwd("c", 4).expect("fetch");
        let back = registry
            .back("c", FetchCount::Rows(2), 100)
            .expect("backward");
        // 4 行取得後は 4 行目の上（位置 4）。戻ると 3 行目・2 行目（id 2・1）。
        assert_eq!(rows_of(&back), vec![2, 1]);
        let all = registry
            .back("c", FetchCount::All, 100)
            .expect("backward all");
        assert_eq!(rows_of(&all), vec![0]);
        assert!(registry
            .back("c", FetchCount::Rows(1), 100)
            .expect("at start")
            .rows
            .is_empty());
        assert_eq!(rows_of(&registry.fwd("c", 1).expect("fwd")), vec![0]);
    }

    #[test]
    fn fetch_backward_unknown_name_is_34000_before_55000() {
        let mut registry = registry_with_scroll(1, CursorScroll::NoScroll);
        let err = registry
            .back("nope", FetchCount::Rows(1), 10)
            .expect_err("missing");
        assert_eq!(err.wire_code(), "34000");
    }

    #[test]
    fn fetch_backward_all_over_row_cap_is_54000_without_moving() {
        let mut registry = registry_with_scroll(5, CursorScroll::Scroll);
        registry.fwd_all("c", 10).expect("to end");
        let err = registry
            .back("c", FetchCount::All, 2)
            .expect_err("over cap");
        assert_eq!(err.wire_code(), "54000");
        let back = registry
            .back("c", FetchCount::Rows(1), 2)
            .expect("still at end");
        assert_eq!(rows_of(&back), vec![4]);
    }

    #[test]
    fn scroll_and_no_scroll_charge_the_same_bytes() {
        let a = registry_with_scroll(4, CursorScroll::Scroll);
        let b = registry_with_scroll(4, CursorScroll::NoScroll);
        assert_eq!(a.total_bytes, b.total_bytes);
        assert_eq!(a.remaining_bytes(None), b.remaining_bytes(None));
    }

    /// `Absolute`／`Relative`／`Current` の参照モデル（1 始まり。PG の定義どおり
    /// ABSOLUTE は先頭へ戻してから進む／末尾から戻る、RELATIVE は |k| 歩進めてから 1 行）。
    fn reference_move(pos: usize, len: usize, dir: FetchDirection) -> (usize, Vec<usize>) {
        let row = |t: usize| {
            if (1..=len).contains(&t) {
                vec![t]
            } else {
                vec![]
            }
        };
        let step_fwd = |mut p: usize, k: usize| {
            for _ in 0..k {
                if p <= len {
                    p += 1;
                }
            }
            p
        };
        let step_back = |mut p: usize, k: usize| {
            for _ in 0..k {
                p = p.saturating_sub(1);
            }
            p
        };
        match dir {
            FetchDirection::Absolute(k) if k > 0 => {
                let t = step_fwd(0, k as usize);
                (t, row(t))
            }
            FetchDirection::Absolute(k) if k < 0 => {
                let t = step_back(len + 1, k.unsigned_abs() as usize);
                (t, row(t))
            }
            FetchDirection::Absolute(_) => (0, vec![]),
            FetchDirection::Relative(k) if k > 0 => {
                let t = step_fwd(pos, k as usize);
                (t, row(t))
            }
            FetchDirection::Relative(k) => {
                let t = step_back(pos, k.unsigned_abs() as usize);
                (t, row(t))
            }
            FetchDirection::Current { .. } => (pos, row(pos)),
            _ => unreachable!("covered by reference_step"),
        }
    }

    #[test]
    fn plan_absolute_relative_current_match_reference_model() {
        let mut dirs = vec![FetchDirection::Current { backward: false }];
        for k in -7i64..=7 {
            dirs.push(FetchDirection::Absolute(k));
            if k != 0 {
                dirs.push(FetchDirection::Relative(k));
            }
        }
        for len in 0..=5usize {
            for start in 0..=len + 1 {
                for a in &dirs {
                    for b in &dirs {
                        let mut p = CursorPosition::new(len);
                        p.pos = start;
                        let mut model = start;
                        for dir in [*a, *b] {
                            let (new_model, expect_rows) = reference_move(model, len, dir);
                            let planned = p.plan(dir);
                            // plan は状態を変えない。
                            assert_eq!(p.get(), model, "plan must be pure");
                            p.apply(&planned);
                            assert!(p.get() <= len + 1, "pos bound");
                            assert!(!planned.descending);
                            let got: Vec<usize> = planned.range.map(|i| i + 1).collect();
                            assert_eq!(got, expect_rows, "len={len} start={start} {dir:?}");
                            assert_eq!(p.get(), new_model, "len={len} start={start} {dir:?}");
                            model = new_model;
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn plan_handles_huge_absolute_and_relative_without_overflow() {
        let mut p = CursorPosition::new(3);
        for k in [i64::MAX, i64::MIN, i64::MAX - 1, i64::MIN + 1] {
            for dir in [FetchDirection::Absolute(k), FetchDirection::Relative(k)] {
                let planned = p.plan(dir);
                p.apply(&planned);
                assert!(p.get() <= 4, "{dir:?}");
                assert!(planned.range.len() <= 1, "{dir:?}");
            }
        }
    }

    /// 位置 `p`（0..=N+1）での NO SCROLL 判定の期待値（PG17 の portal 実行からの導出を表にしたもの。
    /// PostgreSQL 17.11 の実測と一致を確認済み。Issue #3337）。
    fn expect_requires_backward(p: usize, n: usize, dir: FetchDirection) -> bool {
        let on_row = (1..=n).contains(&p);
        match dir {
            FetchDirection::Forward(_) => false,
            FetchDirection::Backward(_) => true,
            FetchDirection::Current { backward: true } => true,
            FetchDirection::Current { backward: false } => on_row,
            FetchDirection::Relative(k) => k < 0,
            FetchDirection::Absolute(k) if k < 0 => true,
            FetchDirection::Absolute(0) => p != 0,
            FetchDirection::Absolute(k) => (k as usize) <= p,
        }
    }

    #[test]
    fn requires_backward_scan_matches_table_for_every_position() {
        let mut dirs = vec![
            FetchDirection::Forward(FetchCount::Rows(1)),
            FetchDirection::Forward(FetchCount::All),
            FetchDirection::Backward(FetchCount::Rows(1)),
            FetchDirection::Backward(FetchCount::All),
            FetchDirection::Current { backward: false },
            FetchDirection::Current { backward: true },
        ];
        for k in -7i64..=7 {
            dirs.push(FetchDirection::Absolute(k));
            if k != 0 {
                dirs.push(FetchDirection::Relative(k));
            }
        }
        for n in 0..=5usize {
            for p in 0..=n + 1 {
                for dir in &dirs {
                    let mut pos = CursorPosition::new(n);
                    pos.pos = p;
                    assert_eq!(
                        pos.requires_backward_scan(*dir),
                        expect_requires_backward(p, n, *dir),
                        "n={n} p={p} {dir:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn no_scroll_rejection_keeps_position_for_every_direction() {
        let dirs = [
            FetchDirection::Backward(FetchCount::Rows(1)),
            FetchDirection::Backward(FetchCount::All),
            FetchDirection::Current { backward: false },
            FetchDirection::Current { backward: true },
            FetchDirection::Absolute(-1),
            FetchDirection::Absolute(2),
            FetchDirection::Absolute(0),
            FetchDirection::Relative(-1),
        ];
        for dir in dirs {
            let mut registry = registry_with_scroll(5, CursorScroll::NoScroll);
            registry.fwd("c", 2).expect("move to 2");
            let err = registry.fetch("c", dir, 100).expect_err("rejected");
            assert_eq!(err.wire_code(), "55000", "{dir:?}");
            assert_eq!(
                rows_of(&registry.fwd("c", 1).expect("next")),
                vec![2],
                "{dir:?}"
            );
        }
    }

    #[test]
    fn no_scroll_accepts_forward_moves_and_scroll_accepts_all() {
        let mut registry = registry_with_scroll(5, CursorScroll::NoScroll);
        // 先頭の前: FIRST・ABSOLUTE 0・FETCH 0 はいずれも前方向で済む。
        assert!(registry
            .fetch("c", FetchDirection::Current { backward: false }, 100)
            .expect("cur")
            .rows
            .is_empty());
        assert!(registry
            .fetch("c", FetchDirection::Absolute(0), 100)
            .expect("abs0")
            .rows
            .is_empty());
        assert_eq!(
            rows_of(
                &registry
                    .fetch("c", FetchDirection::Absolute(1), 100)
                    .expect("first")
            ),
            vec![0]
        );
        assert_eq!(
            rows_of(
                &registry
                    .fetch("c", FetchDirection::Relative(2), 100)
                    .expect("rel")
            ),
            vec![2]
        );
        assert_eq!(
            rows_of(
                &registry
                    .fetch("c", FetchDirection::Absolute(5), 100)
                    .expect("abs")
            ),
            vec![4]
        );
        let err = registry
            .fetch("c", FetchDirection::Absolute(5), 100)
            .expect_err("same pos");
        assert_eq!(err.wire_code(), "55000");

        let mut scroll = registry_with_scroll(5, CursorScroll::Scroll);
        assert_eq!(
            rows_of(
                &scroll
                    .fetch("c", FetchDirection::Absolute(-1), 100)
                    .expect("last")
            ),
            vec![4]
        );
        assert_eq!(
            rows_of(
                &scroll
                    .fetch("c", FetchDirection::Absolute(1), 100)
                    .expect("first")
            ),
            vec![0]
        );
        assert_eq!(
            rows_of(
                &scroll
                    .fetch("c", FetchDirection::Current { backward: true }, 100)
                    .expect("cur")
            ),
            vec![0]
        );
    }

    #[test]
    fn scroll_positions_beyond_the_ends_behave_like_pg() {
        let mut registry = registry_with_scroll(3, CursorScroll::Scroll);
        // ABSOLUTE N+5 は末尾の後（0 行）。続く PRIOR は N 行目。
        assert!(registry
            .fetch("c", FetchDirection::Absolute(8), 100)
            .expect("beyond")
            .rows
            .is_empty());
        let prior = FetchDirection::Backward(FetchCount::Rows(1));
        assert_eq!(
            rows_of(&registry.fetch("c", prior, 100).expect("prior")),
            vec![2]
        );
        // ABSOLUTE -(N+1) は先頭の前（0 行）。続く NEXT は 1 行目。
        assert!(registry
            .fetch("c", FetchDirection::Absolute(-4), 100)
            .expect("before")
            .rows
            .is_empty());
        assert_eq!(rows_of(&registry.fwd("c", 1).expect("next")), vec![0]);
        // RELATIVE は途中の行を返さない。
        assert_eq!(
            rows_of(
                &registry
                    .fetch("c", FetchDirection::Relative(2), 100)
                    .expect("rel")
            ),
            vec![2]
        );
        // 末尾の後からの BACKWARD ALL は N 行すべて（降順）。
        registry
            .fetch("c", FetchDirection::Absolute(9), 100)
            .expect("end");
        let all = registry
            .fetch("c", FetchDirection::Backward(FetchCount::All), 100)
            .expect("all");
        assert_eq!(rows_of(&all), vec![2, 1, 0]);
    }

    #[test]
    fn fetch_unknown_name_is_34000_for_every_direction() {
        let mut registry = registry_with_scroll(1, CursorScroll::NoScroll);
        for dir in [
            FetchDirection::Backward(FetchCount::All),
            FetchDirection::Absolute(-1),
            FetchDirection::Relative(1),
            FetchDirection::Current { backward: false },
        ] {
            let err = registry.fetch("nope", dir, 10).expect_err("missing");
            assert_eq!(err.wire_code(), "34000", "{dir:?}");
        }
    }

    /// Issue #3336: `MOVE` の構文は `FETCH` と同じ向き集合を受理し、同じ [`FetchDirection`] になる。
    #[test]
    fn move_accepts_same_directions_as_fetch() {
        for dir in [
            "",
            "NEXT ",
            "PRIOR ",
            "FIRST ",
            "LAST ",
            "ABSOLUTE 3 ",
            "ABSOLUTE -1 ",
            "RELATIVE -2 ",
            "RELATIVE 0 ",
            "2 ",
            "-2 ",
            "0 ",
            "ALL ",
            "FORWARD ",
            "FORWARD 2 ",
            "FORWARD ALL ",
            "BACKWARD ",
            "BACKWARD 2 ",
            "BACKWARD ALL ",
        ] {
            for kw in ["FROM", "IN"] {
                let fetch = validate_fetch_tokens(
                    &tokens_of(&format!("FETCH {dir}{kw} c")),
                    &Default::default(),
                )
                .expect("fetch");
                let mv = validate_move_tokens(
                    &tokens_of(&format!("MOVE {dir}{kw} c;")),
                    &Default::default(),
                )
                .expect("move");
                let (
                    CursorStatement::Fetch { direction: f, .. },
                    CursorStatement::Move { name, direction: m },
                ) = (fetch, mv)
                else {
                    panic!("unexpected statement kind");
                };
                assert_eq!(f, m, "{dir}{kw}");
                assert_eq!(name, "c");
            }
        }
    }

    /// Issue #3336: 拒否集合も `FETCH` と同じ（`42601`）で、文言だけ `MOVE` になる。
    #[test]
    fn move_rejects_malformed_forms_with_42601() {
        for sql in [
            "MOVE",
            "MOVE ALL",
            "MOVE in",
            "MOVE FROM",
            "MOVE FROM c extra",
            "MOVE PRIOR 1 IN c",
            "MOVE FORWARD - - 1 IN c",
            "MOVE 4294967296 IN c",
            "MOVE ABSOLUTE 4294967296 IN c",
            "MOVE FROM ALL",
            "MOVE FROM c; MOVE FROM c",
        ] {
            let err = validate_move_tokens(&tokens_of(sql), &Default::default()).expect_err(sql);
            assert_eq!(err.wire_code(), "42601", "{sql}");
            assert!(!err.to_string().contains("FETCH"), "{sql}: {err}");
        }
    }

    #[test]
    fn move_row_count_limit_matches_fetch_22000() {
        let limits = crate::result_limits::ResultLimits::default();
        let over = limits.max_result_rows().saturating_add(1);
        let f = validate_fetch_tokens(&tokens_of(&format!("FETCH {over} FROM c")), &limits)
            .expect_err("fetch");
        let m = validate_move_tokens(&tokens_of(&format!("MOVE {over} FROM c")), &limits)
            .expect_err("move");
        assert_eq!(f.wire_code(), m.wire_code());
    }

    fn mv(registry: &mut CursorRegistry, dir: FetchDirection) -> u64 {
        registry.move_cursor("c", dir).expect("move")
    }

    /// Issue #3336: タグ件数は同じ向きの FETCH が返す行数で、後続 FETCH が移動先から始まる。
    #[test]
    fn move_counts_and_following_fetch_start_after_target() {
        let rows = |r: Result<QueryResult, SqlSurfaceError>| rows_of(&r.expect("fetch"));
        let mut r = registry_with_scroll(5, CursorScroll::Scroll);
        assert_eq!(mv(&mut r, FetchDirection::Forward(FetchCount::Rows(2))), 2);
        assert_eq!(
            rows(r.fetch("c", FetchDirection::Forward(FetchCount::Rows(1)), 100)),
            vec![2]
        );
        assert_eq!(mv(&mut r, FetchDirection::Backward(FetchCount::Rows(1))), 1);
        assert_eq!(mv(&mut r, FetchDirection::Absolute(0)), 0);
        assert_eq!(
            rows(r.fetch("c", FetchDirection::Forward(FetchCount::Rows(1)), 100)),
            vec![0]
        );
        let mut r = registry_with_scroll(5, CursorScroll::Scroll);
        assert_eq!(mv(&mut r, FetchDirection::Forward(FetchCount::Rows(10))), 5);
        assert_eq!(mv(&mut r, FetchDirection::Backward(FetchCount::All)), 5);
        assert_eq!(mv(&mut r, FetchDirection::Absolute(3)), 1);
        assert_eq!(mv(&mut r, FetchDirection::Absolute(10)), 0);
        assert_eq!(mv(&mut r, FetchDirection::Absolute(0)), 0);
        assert_eq!(mv(&mut r, FetchDirection::Absolute(1)), 1);
        assert_eq!(mv(&mut r, FetchDirection::Relative(0)), 1);
    }

    /// Issue #3336: `MOVE ALL` は行を返さないので `max_rows` 超でも `54000` にならない。
    #[test]
    fn move_all_is_not_limited_by_row_cap() {
        let mut r = registry_with_rows(5);
        assert_eq!(mv(&mut r, FetchDirection::Forward(FetchCount::All)), 5);
        assert!(r.fwd("c", 1).expect("next").rows.is_empty());
    }

    /// Issue #3336: 不在は `34000`、NO SCROLL の逆方向は `55000`。いずれも位置不変。
    #[test]
    fn move_rejections_keep_position() {
        let mut r = registry_with_scroll(5, CursorScroll::NoScroll);
        mv(&mut r, FetchDirection::Forward(FetchCount::Rows(2)));
        let err = r
            .move_cursor("c", FetchDirection::Backward(FetchCount::Rows(1)))
            .expect_err("no scroll");
        assert_eq!(err.wire_code(), "55000");
        let err = r
            .move_cursor("nope", FetchDirection::Backward(FetchCount::All))
            .expect_err("missing");
        assert_eq!(err.wire_code(), "34000");
        assert_eq!(rows_of(&r.fwd("c", 1).expect("next")), vec![2]);
    }

    /// Issue #3337: 件数 0 の MOVE は NO SCROLL でも受理され、件数は行の上なら 1・それ以外は 0、
    /// 位置は不変（PG17 17.11 実測）。不在は `34000` のまま。
    #[test]
    fn no_scroll_move_count_zero_is_accepted_and_keeps_position() {
        let zero_dirs = [
            FetchDirection::Current { backward: false },
            FetchDirection::Current { backward: true },
        ];
        for dir in zero_dirs {
            let mut r = registry_with_scroll(5, CursorScroll::NoScroll);
            assert_eq!(mv(&mut r, dir), 0, "before first {dir:?}");
            mv(&mut r, FetchDirection::Forward(FetchCount::Rows(3)));
            assert_eq!(mv(&mut r, dir), 1, "on row {dir:?}");
            assert_eq!(rows_of(&r.fwd("c", 1).expect("next")), vec![3], "{dir:?}");
            mv(&mut r, FetchDirection::Forward(FetchCount::All));
            assert_eq!(mv(&mut r, dir), 0, "after last {dir:?}");
        }
        let mut r = registry_with_scroll(5, CursorScroll::NoScroll);
        // 先頭の前の `MOVE BACKWARD ALL` は受理（0 件）、行の上では `55000`。
        assert_eq!(mv(&mut r, FetchDirection::Backward(FetchCount::All)), 0);
        mv(&mut r, FetchDirection::Forward(FetchCount::Rows(1)));
        assert_eq!(
            r.move_cursor("c", FetchDirection::Backward(FetchCount::All))
                .expect_err("on row")
                .wire_code(),
            "55000"
        );
        let mut r = registry_with_scroll(5, CursorScroll::NoScroll);
        let err = r
            .move_cursor("nope", FetchDirection::Current { backward: true })
            .expect_err("missing");
        assert_eq!(err.wire_code(), "34000");
        // FETCH 側は行の上で従来どおり 55000。
        mv(&mut r, FetchDirection::Forward(FetchCount::Rows(2)));
        let err = r
            .fetch("c", FetchDirection::Current { backward: true }, 100)
            .expect_err("fetch 0");
        assert_eq!(err.wire_code(), "55000");
    }

    /// Issue #3337: NO SCROLL で末尾の後からの `ABSOLUTE k` は k <= N+1 が `55000`、k >= N+2 が受理。
    #[test]
    fn no_scroll_absolute_after_last_matches_pg17() {
        for k in [1i64, 3, 5, 6] {
            let mut r = registry_with_scroll(5, CursorScroll::NoScroll);
            mv(&mut r, FetchDirection::Forward(FetchCount::All));
            let err = r
                .fetch("c", FetchDirection::Absolute(k), 100)
                .expect_err("rejected");
            assert_eq!(err.wire_code(), "55000", "k={k}");
        }
        for k in [7i64, 100] {
            let mut r = registry_with_scroll(5, CursorScroll::NoScroll);
            mv(&mut r, FetchDirection::Forward(FetchCount::All));
            assert!(r
                .fetch("c", FetchDirection::Absolute(k), 100)
                .expect("accepted")
                .rows
                .is_empty());
            assert_eq!(mv(&mut r, FetchDirection::Absolute(k)), 0);
        }
    }
}

/// `FETCH`／`MOVE` の構文解析を、区切り語が必須だった従来（main）の結果と突き合わせる表駆動テスト
/// （Issue #3556）。文頭語の引用・大小、文の形（名前の省略・トークン 1 個・余分な末尾）、件数の値
/// （0・上限・上限超過・境界超え・小数・`$1`）、向き語・`ALL`・`IN` の引用、区切り、名前、末尾の `;`・
/// コメント・空白の掛け合わせを機械的に作り、期待値は `testdata/fetch_move_main_parity.tsv`
/// （列: 文・main の結果・本実装の結果）に固定する。区切り語の省略を受理する以外は main と変えない
/// 契約と、省略形の結果が「同じ文に `FROM` を補った形の main の結果」と一致することを守る。
/// 表の再生成手順: 「main の結果」列は 4fe153f7（本機能を入れる前の main）をビルドして採取し、
/// 現在のコードの `outcome_of_tokens` からは作らない（区切り語必須の検証が省略形の検出と部品を共有し、
/// 回帰が基準列に写るため）。採取手順と照合記録は `testdata/fetch_move_main_parity.md`。
/// 「本実装の結果」は [`outcome`] で求める。本実装の結果が main と食い違ってよいのは、
/// 区切り語を省いただけの形の受理（main が `42601`。引用付き識別子を含む形を含む）だけで、エラー文言を含む他の全行は
/// main と完全に一致する。
#[cfg(test)]
mod motion_parity {
    use super::*;

    /// 向き語の並び。各要素は（語, 引用付きにできるか）。
    fn base_directions() -> Vec<Vec<(String, bool)>> {
        let w = |s: &str, q: bool| (s.to_string(), q);
        vec![
            vec![],
            vec![w("NEXT", true)],
            vec![w("PRIOR", true)],
            vec![w("FIRST", true)],
            vec![w("LAST", true)],
            vec![w("ALL", true)],
            vec![w("FORWARD", true)],
            vec![w("FORWARD", true), w("ALL", true)],
            vec![w("BACKWARD", true)],
            vec![w("BACKWARD", true), w("ALL", true)],
            vec![w("NEXT", true), w("NEXT", true)],
            vec![w("PRIOR", true), w("1", false)],
        ]
    }

    /// 件数を伴う向き（0・1・-1・+1・上限ちょうど・上限+1・u32/i64 の境界超え・小数・桁あふれ）。
    fn count_directions() -> Vec<Vec<(String, bool)>> {
        let w = |s: &str, q: bool| (s.to_string(), q);
        let mut out: Vec<Vec<(String, bool)>> = Vec::new();
        let counts = [
            "0",
            "1",
            "-1",
            "+1",
            "3",
            "10000",
            "10001",
            "4294967296",
            "9223372036854775807",
            "9223372036854775808",
            "99999999999999999999",
            "1.5",
        ];
        for n in counts {
            out.push(vec![w(n, false)]);
            for kw in ["FORWARD", "BACKWARD", "ABSOLUTE", "RELATIVE"] {
                out.push(vec![w(kw, true), w(n, false)]);
            }
        }
        out
    }

    /// 区切り（語, 引用付きにできるか）。空は省略。
    const DELIMS: [(&str, bool); 3] = [("", false), ("FROM", false), ("IN", true)];
    /// 名前（語, 引用付きにできるか）。`"c"` は通常の引用識別子（`FETCH`／`MOVE` 文では字句解析が印を付ける）。
    const NAMES: [(&str, bool); 5] = [
        ("c", false),
        ("\"c\"", false),
        ("in", true),
        ("next", true),
        ("all", true),
    ];
    /// 文頭語（引用の有無・大小）。
    const HEADS: [&str; 4] = ["FETCH", "fetch", "\"FETCH\"", "\"fetch\""];

    fn quote(w: &str) -> String {
        format!("\"{w}\"")
    }

    /// 並び（語, 引用付きにできるか）の引用の有無の全組み合わせを文字列の並びへ展開する。
    fn expand(slots: &[(String, bool)]) -> Vec<(Vec<String>, bool)> {
        let n = slots.len();
        let mut out = Vec::new();
        for mask in 0..(1u32 << n) {
            let mut parts = Vec::new();
            let mut ok = true;
            let mut any_quoted = false;
            for (i, (w, q)) in slots.iter().enumerate() {
                let quoted = mask & (1 << i) != 0;
                if quoted && !*q {
                    ok = false;
                    break;
                }
                any_quoted |= quoted || w.starts_with('"');
                parts.push(if quoted { quote(w) } else { w.clone() });
            }
            if ok {
                out.push((parts, any_quoted));
            }
        }
        out
    }

    /// 入力の文だけ（順序は表と同じ）。
    fn cases() -> Vec<String> {
        labeled_cases().into_iter().map(|(sql, _)| sql).collect()
    }

    /// 入力の掛け合わせ。FETCH／MOVE の別は先頭語を差し替えて作る。各文には、生成時に決めた
    /// 「引用付き識別子を入れたか」のラベルを付ける（文字列から再判定しない。字句解析の判定との突き合わせに使う）。
    fn labeled_cases() -> Vec<(String, bool)> {
        let mut out: Vec<(String, bool)> = Vec::new();
        let heads_of = |base: &str| -> Vec<String> {
            HEADS
                .iter()
                .map(|h| {
                    h.replace("FETCH", base)
                        .replace("fetch", &base.to_lowercase())
                })
                .collect()
        };
        // A: 文頭語が通常の形での 向き語 × 区切り × 名前（引用の全組み合わせ）。
        for base in ["FETCH", "MOVE"] {
            for dir in base_directions() {
                for (delim, dq) in DELIMS {
                    for (name, nq) in NAMES {
                        let mut slots = dir.clone();
                        if !delim.is_empty() {
                            slots.push((delim.to_string(), dq));
                        }
                        slots.push((name.to_string(), nq));
                        for (parts, quoted) in expand(&slots) {
                            out.push((format!("{base} {}", parts.join(" ")), quoted));
                        }
                    }
                }
            }
        }
        // D: 件数を伴う向き × 区切り（名前は通常名のみ）。
        for base in ["FETCH", "MOVE"] {
            for dir in count_directions() {
                for (delim, dq) in DELIMS {
                    let mut slots = dir.clone();
                    if !delim.is_empty() {
                        slots.push((delim.to_string(), dq));
                    }
                    slots.push(("c".to_string(), false));
                    for (parts, quoted) in expand(&slots) {
                        out.push((format!("{base} {}", parts.join(" ")), quoted));
                    }
                }
            }
        }
        // B: 文頭語の引用・大小 × 文の形（名前の省略・トークン 1 個・余分な末尾）。
        let shapes = [
            "",
            "c",
            "5",
            "0",
            "10001",
            "-1",
            "NEXT",
            "in",
            "FROM",
            "NEXT c",
            "NEXT FROM c",
            "FROM c",
            "IN c",
            "5 c",
            "5 FROM c",
            "10001 c",
            "10001 FROM c",
            "NEXT FROM",
            "NEXT c d",
            "c d",
            "FROM c d",
            "\"c\"",
            "FROM \"c\"",
            "\"next\" c",
            "NEXT \"in\" c",
            "$1",
            "NEXT $1",
            "NEXT FROM $1",
            "$1 c",
            "ALL",
            "ALL c",
            "FORWARD",
            "FORWARD c",
            "FORWARD FROM c",
        ];
        for base in ["FETCH", "MOVE"] {
            for head in heads_of(base) {
                for shape in shapes {
                    let quoted = head.contains('"') || shape.contains('"');
                    out.push((format!("{head} {shape}").trim_end().to_string(), quoted));
                }
            }
        }
        // C: 末尾の `;`・コメント・空白の挿入。
        let bases = [
            "NEXT FROM c",
            "NEXT c",
            "c",
            "5 c",
            "10001",
            "10001 c",
            "NEXT",
            "FROM c",
            "\"next\" FROM c",
            "NEXT \"c\"",
        ];
        for base in ["FETCH", "MOVE"] {
            for b in bases {
                for stmt in [
                    format!("{base} {b};"),
                    format!("{base} {b} ;"),
                    format!("{base} {b};;"),
                    format!("{base} {b}; x"),
                    format!("{base} /* k */ {b}"),
                    format!("{base} {b} /* k */"),
                    format!("{base} -- k\n{b}"),
                    format!("{base}\t{b}"),
                    format!("{base}\n{b}"),
                    format!("{base}  {b}  "),
                    format!("  {base} {b}"),
                    format!("/* k */ {base} {b}"),
                ] {
                    out.push((stmt, b.contains('"')));
                }
            }
        }
        // E: コメントの中の `"`・`'` は引用ではない（字句解析でコメントは除去され、トークン列は
        // コメントの無い文と同じになる）。コメントは文頭・文頭語の後・名前の前・名前の後・末尾に置く。
        // 入れ子のブロックコメント・行コメント中の `'` も含む。`U&"..."` は字句解析が受けない形
        // （字句エラー）で、main と同じ結果のまま。
        for base in ["FETCH", "MOVE"] {
            for b in [
                "c",
                "NEXT c",
                "FROM c",
                "NEXT FROM c",
                "5 c",
                "10001 c",
                "NEXT in",
            ] {
                for c in ["\"", "'", "' \" '", "\"'", "/* \" */", "/* ' */"] {
                    let mut v = vec![
                        format!("{base} {b} /* {c} */"),
                        format!("{base} /* {c} */ {b}"),
                        format!("/* {c} */ {base} {b}"),
                        format!("{base} {b} -- {c}\n"),
                        format!("{base} {b} /* {c} */;"),
                    ];
                    if let Some((pre, last)) = b.rsplit_once(' ') {
                        v.push(format!("{base} {pre} /* {c} */ {last}"));
                    }
                    out.extend(v.into_iter().map(|stmt| (stmt, false)));
                }
            }
            for b in ["U&\"c\"", "NEXT U&\"c\"", "FROM U&\"c\"", "U&\"c\" FROM c"] {
                out.push((format!("{base} {b}"), true));
            }
        }
        // H: 手書きの期待ラベル付き（生成軸と独立。文字列リテラル・`E'..'`・`""`・入れ子コメントなど）。
        for (stmt, quoted) in [
            ("FETCH c /* \" */", false),
            ("FETCH c -- \"\n", false),
            ("FETCH c /* ' */", false),
            ("FETCH c /* /* \" */ */", false),
            ("FETCH c 'a\"b'", false),
            ("FETCH c E'a\"b'", false),
            ("MOVE c /* \" */", false),
            ("MOVE NEXT c -- ' \"\n", false),
            ("FETCH \"\" c", true),
            ("FETCH NEXT \"c\"", true),
            ("FETCH \"next\" c", true),
            ("\"FETCH\" c", true),
            ("FETCH c \"x\"", true),
            ("FETCH \"current_date\"", true),
            ("FETCH NEXT \"null\"", true),
            ("FETCH FORWARD \"null\"", true),
            ("MOVE \"current_date\"", true),
            ("FETCH 10001 \"c\"", true),
            ("FETCH \"in\"", true),
            ("MOVE NEXT \"in\"", true),
            ("FETCH NEXT \"all\"", true),
            ("FETCH c /* \" */ \"x\"", true),
        ] {
            out.push((stmt.to_string(), quoted));
        }
        out.sort();
        // 同じ文が複数の軸から出ても、引用のラベルは一致する。
        for pair in out.windows(2) {
            if pair[0].0 == pair[1].0 {
                assert_eq!(pair[0].1, pair[1].1, "ラベルの不一致: {}", pair[0].0);
            }
        }
        out.dedup_by(|a, b| a.0 == b.0);
        out
    }

    /// 公開の字句解析（main と同じ返り値）。`$n` を含む文は拡張クエリ用の経路で読む。
    fn lex(sql: &str) -> Result<Vec<Token>, crate::sql::lexer::LexError> {
        if sql.contains('$') {
            crate::sql::lexer::tokenize_with_params(sql)
        } else {
            crate::sql::lexer::tokenize_marked(sql)
        }
    }

    /// 本番の入口と同じ経路（字句解析と区切り語の補完を 1 組で行う）。
    fn lex_motion(sql: &str) -> Result<Vec<Token>, crate::sql::lexer::LexError> {
        let limits = crate::result_limits::ResultLimits::default();
        if sql.contains('$') {
            tokenize_with_params_motion(sql, &limits)
        } else {
            tokenize_marked_motion(sql, &limits)
        }
    }

    /// 生成時に決めた「引用付き識別子を入れたか」のラベル（文字列から再判定しない独立した基準）。
    fn quoted_label(sql: &str) -> bool {
        static LABELS: std::sync::OnceLock<std::collections::HashMap<String, bool>> =
            std::sync::OnceLock::new();
        *LABELS
            .get_or_init(|| labeled_cases().into_iter().collect())
            .get(sql)
            .expect("生成した文")
    }

    /// 字句解析の判定（本番と同じ副経路）。生成時のラベルとの突き合わせに使う。
    /// 引用付き識別子から作られたトークンを含むか（コメント・文字列リテラル中の `"` は含まない）。
    fn has_quoted_identifier(sql: &str) -> bool {
        crate::sql::lexer::tokenize_with_params_quoted(
            sql,
            crate::sql::session_word::Input::Statement,
        )
        .map(|(_, quoted)| quoted.iter().any(|q| *q))
        .unwrap_or(false)
    }

    fn outcome(sql: &str) -> String {
        match lex_motion(sql) {
            Ok(t) => outcome_of_tokens(&t),
            Err(_) => "LEXERR".to_string(),
        }
    }

    /// 構文検証（区切り語必須の従来の文法）へ渡したときの結果。先頭語が FETCH／MOVE（大小無視）の文だけを
    /// 本番の `parse_tokens` と同じく検証へ渡す。
    fn outcome_of_tokens(tokens: &[Token]) -> String {
        let limits = crate::result_limits::ResultLimits::default();
        let r = match tokens.first() {
            Some(Token::Ident(h)) if h.eq_ignore_ascii_case("FETCH") => {
                validate_fetch_tokens(tokens, &limits)
            }
            Some(Token::Ident(h)) if h.eq_ignore_ascii_case("MOVE") => {
                validate_move_tokens(tokens, &limits)
            }
            _ => return "NOTMOTION".to_string(),
        };
        match r {
            Ok(CursorStatement::Fetch { name, direction })
            | Ok(CursorStatement::Move { name, direction }) => format!("OK {name} {direction:?}"),
            Ok(other) => format!("OTHER {other:?}"),
            Err(e) => format!("ERR {} {}", e.wire_code(), e),
        }
    }

    /// 区切り語も無い `FETCH`／`MOVE` のトークン列に、名前の直前へ `FROM` を補った列
    /// （と、名前が引用なしの `IN` か）。省略形の「あるべき結果」を求めるための逆向きの基準。
    /// 引用の有無は字句解析の位置情報（生成ラベルとの一致は別テストで確認）で見る。
    fn omitted_twin(sql: &str, tokens: &[Token]) -> Option<(Vec<Token>, bool)> {
        let is_motion = matches!(tokens.first(), Some(Token::Ident(h))
            if h.eq_ignore_ascii_case("FETCH") || h.eq_ignore_ascii_case("MOVE"));
        if !is_motion {
            return None;
        }
        let (_, quoted) = crate::sql::lexer::tokenize_with_params_quoted(
            sql,
            crate::sql::session_word::Input::Statement,
        )
        .ok()?;
        if quoted.len() != tokens.len() {
            return None;
        }
        let end = crate::sql::lexer::strip_one_trailing_semicolon(tokens).len();
        if end < 2 {
            return None;
        }
        // 区切り語の検出は名前候補（末尾の 1 トークン）の直前までに絞る。末尾の `IN` は名前候補で、
        // 区切り語ではない（`FETCH NEXT in` は省略形で、名前 `in` は拒否される）。
        let has_delimiter = tokens.get(1..end - 1).is_some_and(|mid| {
            mid.iter().any(|t| {
                matches!(t, Token::Keyword(Keyword::From))
                    || matches!(t, Token::Ident(w) if w.eq_ignore_ascii_case("IN"))
            })
        });
        if has_delimiter {
            return None;
        }
        let name_is_in = matches!(tokens.get(end - 1), Some(Token::Ident(w)) if w.eq_ignore_ascii_case("IN"))
            && !quoted.get(end - 1).copied().unwrap_or(false);
        let mut twin = tokens.to_vec();
        twin.insert(end - 1, Token::Keyword(Keyword::From));
        Some((twin, name_is_in))
    }

    /// 字句解析が「引用付き識別子から作った」と判定するトークンの有無が、生成時に決めたラベルと
    /// 全入力で一致する（コメント・文字列リテラル・`E'..'` 中の `"` は引用ではない）。
    #[test]
    fn lexer_quoted_identifier_detection_matches_generation_labels() {
        for (sql, label) in labeled_cases() {
            if lex(&sql).is_ok() {
                assert_eq!(has_quoted_identifier(&sql), label, "{sql}");
            }
        }
    }

    #[test]
    fn omitted_delimiter_lexes_once_per_entry() {
        use crate::sql::lexer::tokenize_impl_calls;
        let limits = crate::result_limits::ResultLimits::default();
        let from = Token::Keyword(Keyword::From);
        // (文, FROM が補われるか)
        let cases = [
            ("FETCH c", true),
            ("FETCH NEXT c", true),
            ("MOVE 5 c", true),
            ("fetch c;", true),
            ("FETCH $1 c", false),
            ("FETCH \"c\"", true),
            ("FETCH \"next\" c", true),
            ("FETCH \"next\" FROM c", false),
            ("\"FETCH\" c", true),
            ("FETCH NEXT FROM c", false),
            ("FETCH ALL", false),
        ];
        for (sql, inserted) in cases {
            let before = tokenize_impl_calls();
            let t = if sql.contains('$') {
                tokenize_with_params_motion(sql, &limits)
            } else {
                tokenize_marked_motion(sql, &limits)
            }
            .expect("lex");
            assert_eq!(tokenize_impl_calls() - before, 1, "{sql}");
            let plain = lex(sql).expect("lex");
            assert_eq!(t.len(), plain.len() + usize::from(inserted), "{sql}");
            assert_eq!(
                t.contains(&from),
                plain.contains(&from) || inserted,
                "{sql}"
            );
            // 補完単独は字句解析を呼ばない。
            let before = tokenize_impl_calls();
            let _ = insert_omitted_delimiter(plain, &[], &limits);
            assert_eq!(tokenize_impl_calls() - before, 0, "{sql}");
        }
        // 末尾の引用付きトークンは名前として補う。名前になれない形（`"all"`）は補わない。
        let (t, q) = crate::sql::lexer::tokenize_marked_quoted_at("FETCH \"c\"").expect("lex");
        assert_eq!(q, vec![1]);
        let inserted = insert_omitted_delimiter(t.clone(), &q, &limits);
        assert_eq!(inserted.len(), t.len() + 1);
        let (t, q) =
            crate::sql::lexer::tokenize_marked_quoted_at("FETCH NEXT \"all\"").expect("lex");
        assert_eq!(insert_omitted_delimiter(t.clone(), &q, &limits), t);
    }

    #[test]
    fn token_stream_differs_from_main_only_by_one_inserted_from() {
        let golden = include_str!("testdata/fetch_move_main_parity.tsv");
        let rows: Vec<Vec<&str>> = golden.lines().map(|l| l.split('\t').collect()).collect();
        for row in rows {
            let [key, main, now] = row[..] else {
                panic!("不正な行: {row:?}");
            };
            let sql = key.replace("\\n", "\n").replace("\\t", "\t");
            let Ok(public) = lex(&sql) else {
                continue;
            };
            let normalized = lex_motion(&sql).expect("同じ入力で字句解析は成功する");
            let changed = normalized != public;
            assert_eq!(changed, main != now, "挿入は省略形の受理と一致する: {sql}");
            if changed {
                assert!(main.starts_with("ERR 42601 "), "{sql}");
                let at = normalized
                    .iter()
                    .position(|t| *t == Token::Keyword(Keyword::From))
                    .expect("inserted FROM");
                let end = crate::sql::lexer::strip_one_trailing_semicolon(&public).len();
                assert_eq!(at + 1, end, "FROM は名前の直前: {sql}");
                assert!(
                    outcome_of_tokens(&normalized).starts_with("OK "),
                    "補った列は区切り語必須の解析で受理される: {sql}"
                );
                assert_eq!(normalized.len(), public.len() + 1, "{sql}");
                let from_at = normalized
                    .iter()
                    .enumerate()
                    .find(|(i, t)| {
                        **t == Token::Keyword(Keyword::From) && public.get(*i) != Some(*t)
                    })
                    .map(|(i, _)| i)
                    .expect("inserted FROM");
                let mut removed = normalized.clone();
                removed.remove(from_at);
                assert_eq!(
                    removed, public,
                    "FROM を除くと公開の字句解析の返り値: {sql}"
                );
            }
        }
    }

    #[test]
    fn outcomes_match_main_except_omitted_delimiter() {
        let golden = include_str!("testdata/fetch_move_main_parity.tsv");
        let cases = cases();
        let rows: Vec<Vec<&str>> = golden.lines().map(|l| l.split('\t').collect()).collect();
        assert_eq!(rows.len(), cases.len(), "表の行数");
        let main_of: std::collections::HashMap<&str, &str> =
            rows.iter().map(|r| (r[0], r[1])).collect();
        let mut mismatches = Vec::new();
        let mut checked_in_name_rows = 0usize;
        let mut checked_quoted_rows = 0usize;
        for (case, row) in cases.iter().zip(&rows) {
            let [key, main, now] = row[..] else {
                panic!("不正な行: {row:?}");
            };
            let sql = key.replace("\\n", "\n").replace("\\t", "\t");
            assert_eq!(&sql, case, "表の並び");
            let got = outcome(&sql);
            if got != now {
                mismatches.push(format!("{sql}: got {got} want {now}"));
            }
            // 逆向きの基準: 区切り語を省いた形（引用付き識別子を含む形も含む）は、`FROM` を補った形の
            // 結果と必ず一致する。補った形が受理されるのに本実装が拒否してよいのは、名前が引用なしの
            // `IN` のとき（区切り語を省いた位置では `IN` は名前にならない）だけ。
            if let Ok(public) = lex(&sql) {
                if let Some((twin, name_is_in)) = omitted_twin(&sql, &public) {
                    let want = outcome_of_tokens(&twin);
                    if want.starts_with("OK ") {
                        if quoted_label(&sql) && now.starts_with("OK ") {
                            checked_quoted_rows += 1;
                        }
                        if name_is_in {
                            // 末尾が `IN` の形: 明示形（`FROM in`）は受理され、省略形は拒否される。
                            assert!(!now.starts_with("OK "), "省略形は拒否: {sql}");
                            checked_in_name_rows += 1;
                        }
                        if now.starts_with("OK ") {
                            assert_eq!(want, now, "FROM を補った形と一致: {sql}");
                        } else {
                            assert!(
                                name_is_in,
                                "省略形が拒否されるのは名前が IN のときだけ: {sql}"
                            );
                        }
                    }
                }
            }
            // 区切り語を省けない経路（公開の字句解析の返り値をそのまま区切り語必須の検証へ渡す）は、
            // 全行で main の結果（文言を含む）と一致する。省略形の受理行でも、補わない経路は main と同じ。
            if let Ok(public) = lex(&sql) {
                assert_eq!(
                    outcome_of_tokens(&public),
                    main,
                    "補わない経路は main と一致: {sql}"
                );
            }
            if main != now {
                // main との差は、区切り語を省いただけの形の受理（引用の有無は問わない）。
                let tokens = lex(&sql).expect("tokenize");
                let end = crate::sql::lexer::strip_one_trailing_semicolon(&tokens).len();
                let has_delimiter = tokens.get(1..end.saturating_sub(1)).is_some_and(|mid| {
                    mid.iter().any(|t| {
                        matches!(t, Token::Keyword(Keyword::From))
                            || matches!(t, Token::Ident(w) if w.eq_ignore_ascii_case("IN"))
                    })
                });
                assert!(
                    !has_delimiter,
                    "main との差は区切り語を省いた形に限る: {sql}"
                );
                assert!(main.starts_with("ERR 42601 "), "{sql}");
                assert!(now.starts_with("OK "), "{sql}");
            }
            // 省略形の結果 = 同じ文に FROM を補った形の main の結果（件数上限の 22000 も同じ）。
            let plain = !sql.contains([';', '/', '-', '\n', '\t', '$']) && !sql.starts_with(' ');
            if plain && (now.starts_with("OK ") || now.starts_with("ERR 22000 ")) {
                if let Some((prefix, last)) = sql.rsplit_once(' ') {
                    let with_from = format!("{prefix} FROM {last}");
                    let toks: Vec<&str> = sql.split(' ').collect();
                    let omitted = !toks.iter().skip(1).any(|t| {
                        let t = t.trim_matches('"');
                        t.eq_ignore_ascii_case("FROM") || t.eq_ignore_ascii_case("IN")
                    });
                    if omitted && toks.len() >= 2 {
                        if let Some(m) = main_of.get(with_from.as_str()) {
                            if now.starts_with("OK ") || m.starts_with("ERR 22000 ") {
                                assert_eq!(*m, now, "FROM を補った形の main と一致: {sql}");
                            }
                        }
                    }
                }
            }
        }
        assert!(
            checked_in_name_rows > 0,
            "末尾が IN の形を実際に確認している"
        );
        assert!(
            checked_quoted_rows > 0,
            "引用付きの省略形を実際に確認している"
        );
        assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    }
}
