//! 自作 SQL トークナイザ（TASK-74・SQL-8 参照。docs/spec/05-tasks.md）。
//!
//! `sql::allowlist` の構造検証（呼び出し元）が消費する字句列を作る前段。untrusted な
//! wire 入力を直接扱うため、`unwrap`/`expect`/添字アクセスを使わず（coding-rust.md）
//! 状態機械で線形走査する。再帰を持たないため入力長に対してスタック消費が増えない。
//!
//! 未対応の記号は許可リスト外として [`LexError`] で拒否する（拒否リストではなく、
//! 既知トークンのみを許可リストとして認識する構造）。
//!
//! `--` 行コメントと `/* */` ブロックコメント（PostgreSQL と同じく入れ子可）は空白と
//! 同様に読み飛ばす（WIRE-16・TASK-219。Issue #1346）。二重引用符識別子は、中身が
//! 引用符なしでもそのまま 1 個の [`Token::Ident`] として字句解析できる語（英数字と
//! `_` のみ・先頭は英字か `_`・予約語でない）に限って受理する。ビュー本体・CHECK 式は
//! 識別子を引用符なしで永続 SQL へ描画して再字句解析するため（`render_tokens` 等）、
//! 中身を自由にすると再解析で別の文・別のトークンへ化ける注入経路になる。
//! コメント・引用の終端走査（[`line_comment_end`]・[`block_comment_end`]・
//! [`quoted_identifier_end`]）は `sql::statement_splitter` と共有し、分割器と lexer の
//! 解釈が食い違わないようにしている。

use super::session_word::{Input, SessionWord};

/// 受理しない `OPERATOR()` 構文の固定文言（`0A000`。入力値を含めない）。
pub(crate) const UNSUPPORTED_OPERATOR_SYNTAX: &str =
    "only OPERATOR(pg_catalog.<regular expression match operator>) is supported";

/// pgvector 互換の距離演算子の種別（Issue #1976・SQL-33 ポインタ）。lexer が
/// [`Token::DistanceOp`] に載せ、allowlist・params・content_hash が種別で分岐する。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DistanceKind {
    /// `<=>`（コサイン距離）
    Cosine,
    /// `<->`（L2 距離）
    L2,
    /// `<#>`（負の内積）
    NegativeInnerProduct,
    /// `<+>`（L1 距離）
    L1,
}

impl DistanceKind {
    /// 元の演算子文字列（`render_tokens` の再描画用。固定文字列のみ）。
    pub const fn operator(self) -> &'static str {
        match self {
            DistanceKind::Cosine => "<=>",
            DistanceKind::L2 => "<->",
            DistanceKind::NegativeInnerProduct => "<#>",
            DistanceKind::L1 => "<+>",
        }
    }
}

/// 二値ベクトル（`bit(n)`）用の距離演算子の種別（Issue #2021・TABLE-48 ポインタ）。
///
/// f32 ベクトル用の [`DistanceKind`] とは別の型にしている。`DistanceKind` は opclass 写像・
/// f32 カーネル・content_hash のタグへ網羅的に接続されており、bit 用の種別を足すと偽の
/// 写像か到達不能な腕が要る（fail-open の温床）ため。lexer が [`Token::BitDistanceOp`] に
/// 載せる。`sql::allowlist` は ORDER BY 式キー・投影・WHERE の比較の被演算子でだけ受理し
/// `hamming_distance`／`jaccard_distance` の呼び出しへ脱糖する（Issue #2970）。他の位置は構文段で 42601。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BitDistanceKind {
    /// `<~>`（ハミング距離）
    Hamming,
    /// `<%>`（ジャッカード距離）
    Jaccard,
}

impl BitDistanceKind {
    /// 元の演算子文字列（`render_tokens` の再描画用。固定文字列のみ）。
    pub const fn operator(self) -> &'static str {
        match self {
            BitDistanceKind::Hamming => "<~>",
            BitDistanceKind::Jaccard => "<%>",
        }
    }
}

/// トークナイザが認識する字句の種類。
///
/// キーワードは大文字小文字を区別せず ASCII 大文字へ正規化した上で、
/// 許可リストの文法が直接必要とする最小集合だけを [`Token::Keyword`] として
/// 区別する。それ以外の英字トークンはすべて [`Token::Ident`] として扱い、
/// 文法（許可リスト側）がこれらを期待しない位置に置くことで構造的に拒否させる。
///
/// `USING`・`SET`（TASK-161・SQL-12）は本レイヤでは予約語化しない。カタログ上は
/// 有効な識別子（テーブル名・列名）として従来どおり `Ident` になる語のため、
/// 字句解析の時点で無条件にキーワード化すると、その識別子が使えなくなる
/// 未告知の破壊的変更になる。構文上その語が必須の位置（`LIMIT` 直後の
/// `USING MODE ...`、statement 先頭の `SET search_mode = ...`）でのみ、
/// `allowlist` 側が `Ident` の文字列を大文字小文字を区別せず照合して
/// 文脈的にキーワードとして扱う（`allowlist.rs::parse_using_clause`・
/// `allowlist.rs::validate_sql` 参照）。`LIKE`（TASK-147・EXT-3）も同じ理由・同じ
/// 方式で `Keyword` へ含めない（`like` という列名の等価条件 `WHERE like = 'x'` を
/// 壊さないため。`allowlist.rs::Parser::parse_where` が `WHERE` 句内・`ident` の
/// 直後という位置でのみ文脈的に照合する）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Token {
    Keyword(Keyword),
    Ident(String),
    /// 二重引用符付きで書かれた `true`／`false`（大小無視。Issue #1526）。未引用の
    /// 真偽リテラルと区別するためだけの variant で、WHERE の葉位置では従来どおり
    /// BOOLEAN 列の識別子として扱う（`sql::allowlist` の `try_parse_structural_leaf`）。
    /// それ以外の引用識別子は従来どおり [`Token::Ident`]。
    QuotedBoolWord(String),
    /// 引用識別子で表せない照合名の候補（TABLE-28）。次の 2 つを載せる。
    /// - ハイフンを含む引用付きの名前（`"und-x-icu"` 等。英字始まりで `-` 区切りの英数字語、63 バイト以下）
    /// - 既定の照合 `default`（`COLLATE` 直後の `pg_catalog.default`・`pg_catalog."default"`・`"default"`）
    ///
    /// 受理するのは `COLLATE` 直後の照合名の位置だけで、他の位置では `42601` になる。
    QuotedCollationName(String),
    /// 二重引用符付きのちょうど `"$user"`（TABLE-27・Issue #1715）。`search_path` の特殊要素 `$user`
    /// を表す。引用識別子は `$` を含められない（[`is_plain_identifier`]）ため専用トークンにし、
    /// 受理するのは `SET search_path` の値の位置だけ。他の位置では既存の不一致腕により `42601`
    /// になる（識別子として使えない。fail-closed）。
    QuotedDollarUser,
    StringLiteral(String),
    Number(String),
    /// `(` `)` `,` `*` `=` `;` `+` `-` `/` `>` `<` `[` `]` `%` `#`（`%`・単独 `#` は
    /// SQL-42・Issue #1521 で字句化のみ追加。構文段（`sql::allowlist`）は受理せず
    /// `42601` で拒否する＝fail-closed。TASK-79・SQL-9 で `+ - / > <` を追加。
    /// `:` は配列スライス `arr[lo:hi]`（TABLE-35・Issue #1602）専用。
    /// `[`／`]` は配列型の列宣言 `<型>[N]`（SQL-23・TABLE-14。Issue #1348）と、配列コンストラクタ・添字（Issue #1602）で、
    /// 構文上の受理位置は `sql::ddl_column_type` の型名解析に限る（それ以外の位置に
    /// 現れた場合は各パーサーが `42601` で拒否する）。
    /// `*` は SELECT リストの `*` と式内の乗算の両方を表す。文脈による使い分けは
    /// `allowlist::Parser` の管轄）。
    Punct(char),
    /// `=>`（名前付き引数の区切り。SEARCH-13・Issue #2119）。`=` の直後に空白なしで `>` が続く
    /// 場合だけ 1 トークンに融合する（`= >` は従来どおり 2 つの `Punct`）。構文段
    /// （`sql::allowlist`）は `HYBRID`／`hybrid_rrf` の名前付き調整引数の位置でのみ受理し、
    /// 他の位置では `42601` で拒否する（fail-closed）。
    NamedArgArrow,
    /// `->`（SQL-42・Issue #1520: 多文字演算子の字句化）。構文段（`sql::allowlist`）は
    /// 本トークンを受理せず `42601` で拒否する（fail-closed）。以下 5 つの多文字演算子も同様。
    Arrow,
    /// `->>`（最長一致で `->` より優先。SQL-42・Issue #1520）。
    ArrowText,
    /// `#>`（SQL-42・Issue #1520）。
    HashArrow,
    /// `#>>`（最長一致で `#>` より優先。SQL-42・Issue #1520）。
    HashArrowText,
    /// `#-`（jsonb のパス削除。TABLE-25・Issue #2181）。`#--` は PostgreSQL と同じく
    /// `#` と行コメントに分ける。
    HashMinus,
    /// `@>`（jsonb 包含。TABLE-25・Issue #1598）。単独の `@` は未対応文字のまま。
    JsonContains,
    /// `@?`（jsonpath 存在判定。TABLE-25・Issue #2186）。
    JsonPathExists,
    /// `@@`（jsonpath 述語判定。TABLE-25・Issue #2186）。
    JsonPathMatch,
    /// `<@`（jsonb 被包含。TABLE-25・Issue #1598）。
    JsonContainedBy,
    /// `?`（jsonb キー存在。TABLE-25・Issue #1598）。
    JsonExists,
    /// `?|`（いずれかのキーが存在。最長一致で `?` より優先。TABLE-25・Issue #1598）。
    JsonExistsAny,
    /// `?&`（すべてのキーが存在。最長一致で `?` より優先。TABLE-25・Issue #1598）。
    JsonExistsAll,
    /// `&&`（配列の重なり。TABLE-35・Issue #1603）。単独の `&` は未対応文字のまま。
    ArrayOverlap,
    /// `~`（正規表現マッチ。大文字小文字を区別する。SQL-55・Issue #1787）。
    /// 構文段（`sql::allowlist`）は WHERE の式述語位置でだけ受理し、他の位置では `42601`。
    RegexMatch,
    /// `~*`（正規表現マッチ。ASCII の大文字小文字を区別しない。最長一致で `~` より優先。SQL-55・Issue #1787）。
    RegexMatchCi,
    /// `!~`（正規表現の否定マッチ。SQL-55・Issue #1787）。
    RegexNotMatch,
    /// `!~*`（正規表現の否定マッチ・大文字小文字無視。最長一致で `!~` より優先。SQL-55・Issue #1787）。
    RegexNotMatchCi,
    /// `::`（SQL-42・Issue #1520）。
    TypeCast,
    /// `||`（SQL-42・Issue #1520）。
    Concat,
    /// pgvector の距離演算子 4 種（種別付き。SQL-33・Issue #1976 のポインタ）。kNN の
    /// `ORDER BY`・`$n` のベクトル位置は 4 種とも受理する（Issue #1977）。実行は種別ごとの
    /// カーネル接続 Issue まで `0A000`（`sql::exec` の入口で fail-closed）。
    DistanceOp(DistanceKind),
    /// 二値ベクトルの距離演算子（Issue #2021・TABLE-48 ポインタ）。allowlist は広域取得の ORDER BY 式キー・
    /// 投影・WHERE の比較の被演算子でだけ受理し（Issue #2970）、他は構文段 42601 で fail-closed。
    BitDistanceOp(BitDistanceKind),
    /// `<=`（TASK-79・SQL-9: 式述語の比較演算子）。
    Le,
    /// `>=`（TASK-79・SQL-9: 式述語の比較演算子）。
    Ge,
    /// `<qualifier>.<name>`（SQL-20・TASK-193・Issue #872）。`ON CONFLICT ...
    /// DO UPDATE SET` の右辺 `EXCLUDED.<col>` 専用の 2 語 1 トークン化。
    /// `lex_word` の直後に空白を挟まず `.` ＋識別子開始文字（英字・`_`）が続く
    /// 場合のみこの形になる（`.5`・`1.`・`1..2`・`a.`・`a. b`・`a.b.c` はいずれも
    /// 該当せず、従来どおり許可リスト外の `.` として `LexError` になる——
    /// `qualifier`／`name` の 2 段しか許さないため `a.b.c` は `a.b` の直後に
    /// 孤立した `.c` が続く形になり、`allowlist::Parser` 側でこの `.` が
    /// 未対応のトークン境界として構文的に拒否される）。許可リスト
    /// （`sql::allowlist::Parser`）は `qualifier` を `EXCLUDED` と大小無視で
    /// 照合し、`ON CONFLICT ... SET` の右辺以外の位置に現れた場合は
    /// `expect_ident` 系ヘルパーが受理せず `42601` へ落とす。
    QualifiedIdent {
        qualifier: String,
        name: String,
    },
    /// 修飾ワイルドカード `t.*`（SQL-44 ポインタ、Issue #1536）。空白を挟まず `.` の直後が
    /// `*` の場合のみ生成する（`t .*`・`t. *`・予約語の修飾子・`a.b.*` は従来どおり
    /// `LexError`）。消費するのは `sql::qualified_column` の正規化器だけで、FROM の公開名に
    /// 一致し選択リスト項目の位置にある場合に限り `Punct('*')` へ 1 対 1 で置き換える。
    /// 正規化されなかった `QualifiedStar` は `allowlist::Parser` が知らないトークンとして
    /// `42601` で拒否する（fail-closed）。
    QualifiedStar {
        qualifier: String,
    },
    /// 拡張クエリプロトコルのパラメータプレースホルダ `$n`（1 始まり。
    /// Issue #935・WIRE-12・TASK-217）。既定の [`tokenize`] は本トークンを一切
    /// 生成せず、`$<数字>` を引き続き「未対応文字」として拒否する（ドル引用は常に
    /// 1 個の `StringLiteral`。Issue #2216）
    /// （[`tests::rejects_dollar_parameter_placeholder`] で固定）。生成するのは
    /// [`tokenize_with_params`] のみで、生成した `Param` を消費するのは
    /// `sql::params`（Bind 時に実値の [`Token::StringLiteral`] へ置換する）に
    /// 限られる。`sql::allowlist::Parser`（許可リスト構造検証）はこの variant を
    /// 一切知らない設計（置換後のトークン列のみを見る）。
    Param(u16),
    /// 二重引用符で囲まれた `NULL`（大小無視）。裸の `NULL` と
    /// 区別するための専用トークンで、[`tokenize_marked`]／[`tokenize_with_params`] のみが
    /// 生成する。許可リストの `Parser` は構築時にこれを `Ident` へ戻して識別子位置
    /// （テーブル名・列名等）では受理し、値位置（`expect_literal`）でだけ
    /// NULL 定数として受理せず `42601` で拒否する（`SET lang = "NULL"` が NULL 更新に化けるのを防ぐ）。
    QuotedNull(String),
    /// 値の位置に裸で書かれた `current_user` 等。引用付きの語と名前の位置の語は [`Token::Ident`] のまま。
    /// 分類は [`crate::sql::session_word`] が字句解析の出口で 1 回だけ行い、保存済み本文の読み直しでは作らない。
    SessionValue(SessionWord),
    /// 値の位置に裸で書かれた `current_date` 等の日時の語（中身は書かれた綴り）。引用付きの語と名前の
    /// 位置の語は [`Token::Ident`] のまま。分類は [`crate::sql::session_word`]（SQL-37 のポインタ）。
    TimeValue(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keyword {
    Select,
    From,
    Where,
    And,
    Order,
    By,
    Limit,
}

/// TASK-80・SQL-10 の `INSERT`/`INTO`/`VALUES`/`USING`/`OPERATION_ID` は
/// [`Keyword`] へ含めない。この 5 語を無条件で
/// `Token::Keyword` 化すると、既存の SELECT 許可形状（`sql::allowlist`）が
/// 受理してきた同名のテーブル名・列名（`catalog::validate_identifier` は
/// これらを識別子として許可している）が `expect_ident` を通過できなくなり、
/// 引用識別子の回避策もないまま公開クエリ構文を無告知に破壊してしまう。
/// 代わりに常に [`Token::Ident`] として字句解析し、`sql::allowlist::Parser` が
/// INSERT 許可形状のパーサー位置でのみ文脈的に大文字小文字を無視して照合する
/// （`Parser::expect_contextual_keyword`）。
fn keyword_from_str(s: &str) -> Option<Keyword> {
    // 大文字小文字を区別しない ASCII 大文字比較（SQL 予約語の慣習に合わせる）。
    match s.to_ascii_uppercase().as_str() {
        "SELECT" => Some(Keyword::Select),
        "FROM" => Some(Keyword::From),
        "WHERE" => Some(Keyword::Where),
        "AND" => Some(Keyword::And),
        "ORDER" => Some(Keyword::Order),
        "BY" => Some(Keyword::By),
        "LIMIT" => Some(Keyword::Limit),
        _ => None,
    }
}

/// 検証済みトークン列を、再トークン化で元と同一のトークン列に戻る正規化 SQL
/// テキストへ描画する（TABLE-18・Issue #1192）。`CREATE VIEW` の本文のうち、
/// 集計・`LIMIT`・`ORDER BY`・JOIN を含む形は AST から再描画すると `f64` の
/// 丸めや述語形状の取りこぼしが起きうるため、許可リスト構造検証を通過した
/// トークン列そのものを描画して永続化する（`sql::allowlist::
/// validate_create_view_tokens` が呼ぶ。参照時は `sql::view::resolve_from` が
/// 同じ字句解析・許可リストを再度通す）。
///
/// 規則: トークンを半角スペース 1 つで連結する（隣接する `-` が `--` コメントに、
/// `Punct('-')`＋`Punct('>')` が `->` に（SQL-42）、
/// `<` と `=` が `<=` に化けるのを防ぐ）。`Keyword` は大文字、`StringLiteral` は
/// `'` の二重化で囲む。`Token::Param` は DDL では Parse 時点で拒否済みのため
/// `None`（fail-closed）。
pub(crate) fn render_tokens(tokens: &[Token]) -> Option<String> {
    let mut out = String::new();
    for (i, t) in tokens.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        match t {
            Token::Keyword(k) => out.push_str(match k {
                Keyword::Select => "SELECT",
                Keyword::From => "FROM",
                Keyword::Where => "WHERE",
                Keyword::And => "AND",
                Keyword::Order => "ORDER",
                Keyword::By => "BY",
                Keyword::Limit => "LIMIT",
            }),
            // 内部キー（`#<id>.<name>`）は引用形で描画する（保存済み本文の再読込
            // `tokenize_stored_view_body` だけが受理する。Issue #1717）。
            Token::Ident(s) if s.starts_with('#') => {
                out.push('"');
                out.push_str(s);
                out.push('"');
            }
            // 日時の語と同じ綴りの名前は、裸で書くと値として読み直されるため引用する。
            Token::Ident(s) if is_value_function_keyword(s) => {
                out.push('"');
                out.push_str(s);
                out.push('"');
            }
            Token::Ident(s) | Token::Number(s) | Token::TimeValue(s) => out.push_str(s),
            Token::QuotedBoolWord(s) | Token::QuotedCollationName(s) => {
                out.push('"');
                out.push_str(s);
                out.push('"');
            }
            Token::QuotedDollarUser => out.push_str("\"$user\""),
            Token::StringLiteral(s) => {
                out.push('\'');
                out.push_str(&s.replace('\'', "''"));
                out.push('\'');
            }
            Token::Punct(c) => out.push(*c),
            Token::DistanceOp(kind) => out.push_str(kind.operator()),
            Token::BitDistanceOp(kind) => out.push_str(kind.operator()),
            Token::Le => out.push_str("<="),
            Token::Ge => out.push_str(">="),
            Token::Arrow => out.push_str("->"),
            Token::ArrowText => out.push_str("->>"),
            Token::HashArrow => out.push_str("#>"),
            Token::HashArrowText => out.push_str("#>>"),
            Token::HashMinus => out.push_str("#-"),
            Token::JsonContains => out.push_str("@>"),
            Token::JsonPathExists => out.push_str("@?"),
            Token::JsonPathMatch => out.push_str("@@"),
            Token::JsonContainedBy => out.push_str("<@"),
            Token::JsonExists => out.push('?'),
            Token::JsonExistsAny => out.push_str("?|"),
            Token::JsonExistsAll => out.push_str("?&"),
            Token::ArrayOverlap => out.push_str("&&"),
            Token::RegexMatch => out.push('~'),
            Token::RegexMatchCi => out.push_str("~*"),
            Token::RegexNotMatch => out.push_str("!~"),
            Token::RegexNotMatchCi => out.push_str("!~*"),
            Token::TypeCast => out.push_str("::"),
            Token::Concat => out.push_str("||"),
            Token::NamedArgArrow => out.push_str("=>"),
            Token::QualifiedIdent { qualifier, name } => {
                out.push_str(qualifier);
                out.push('.');
                out.push_str(name);
            }
            Token::QualifiedStar { qualifier } => {
                out.push_str(qualifier);
                out.push_str(".*");
            }
            Token::QuotedNull(s) => {
                out.push('"');
                out.push_str(s);
                out.push('"');
            }
            // 値はセッションごとに変わるため、保存する定義の本文には描画しない。
            Token::Param(_) | Token::SessionValue(_) => return None,
        }
    }
    Some(out)
}

/// [`render_tokens`] の、問い合わせの本文用の版。名前の位置の引用付きの語は字句段で [`Token::Ident`] に
/// なっているため、裸で書くと紛らわしい語を引用形に戻して保存する。
///
/// 戻すのは、隣の字句だけで名前と決まる語に限る。引用の位置はここでは分からず、句の語から推定すると、列 `"join"`
/// などを句の語と取り違えて構文の `CASE`・`NULL` を列名にしてしまう。残した裸の語も、名前の位置では同じ名前として
/// 読み直される。行値の比較の裸の真偽値が以前の版の列と読まれる形なら、[`STORED_BODY_ROW_LITERAL_MARKER`] を付ける。
pub(crate) fn render_query_tokens(tokens: &[Token]) -> Option<String> {
    let word = |i: Option<usize>, w: &str| matches!(i.and_then(|i| tokens.get(i)), Some(Token::Ident(t)) if t.eq_ignore_ascii_case(w));
    let mut out = tokens.to_vec();
    // 括弧ごとに、その中の `FROM` が問い合わせの句か（`substring(a FROM b)` などの引数でないか）。
    let mut query_parens = vec![true];
    for (i, token) in tokens.iter().enumerate() {
        match token {
            Token::Punct('(') => query_parens.push(matches!(
                tokens.get(i.saturating_add(1)),
                Some(Token::Keyword(Keyword::Select))
            )),
            Token::Punct(')') if query_parens.len() > 1 => {
                query_parens.pop();
            }
            Token::Ident(w) => {
                let prev = i.checked_sub(1);
                let after_from = matches!(
                    prev.and_then(|p| tokens.get(p)),
                    Some(Token::Keyword(Keyword::From))
                ) && query_parens.last() == Some(&true)
                    && !word(i.checked_sub(2), "DISTINCT");
                let is_name = ["null", "array", "default", "case"]
                    .iter()
                    .any(|k| w.eq_ignore_ascii_case(k))
                    && (after_from || word(prev, "AS") || word(prev, "JOIN"));
                if let Some(slot) = out.get_mut(i).filter(|_| is_name) {
                    *slot = Token::QuotedNull(w.clone());
                }
            }
            _ => {}
        }
    }
    let mut sql = render_tokens(&out)?;
    if stored_body_needs_row_literal_marker(&out) {
        sql.insert_str(0, STORED_BODY_ROW_LITERAL_MARKER);
    }
    Some(sql)
}

/// 字句解析エラー。位置情報はデバッグ用途に限り、応答メッセージへは
/// `allowlist` 側が長さを切り詰めて含める（security.md「情報漏えい」対応）。
#[derive(Debug, Clone)]
pub struct LexError {
    pub message: String,
    pub byte_offset: usize,
}

/// 字句解析対象のバイト長上限。構造検証自体を線形時間で終わらせるための
/// 防御的上限（security.md「DoS」対応。値レベルの検証は本モジュールの管轄外）。
pub const MAX_INPUT_LEN: usize = 1_048_576;

/// 1 文で許容するトークン数上限。無制限 `Vec` 確保を避けるための防御的上限
/// （security.md「不安全な設計｜無制限リソース確保」対応）。
pub const MAX_TOKEN_COUNT: usize = 20_000;

/// `~~`／`~~*` 系演算子を字句段で写す先の語（`LIKE`／`ILIKE`。Issue #3258・SQL-9 ポインタ）。
fn like_word(case_insensitive: bool) -> &'static str {
    if case_insensitive {
        "ILIKE"
    } else {
        "LIKE"
    }
}

/// `QuotedBoolWord` を、WHERE の述語葉位置（直前が `WHERE`／`AND`／`OR`／`NOT`／それらに
/// 続く `(`、直後が述語境界）以外では従来どおり `Ident` へ戻す（Issue #1526・PR #2297 指摘）。
/// 引用付き `"true"`／`"false"` を列名として使う既存の全経路（DDL・投影・値式・INSERT・
/// パラメータ束縛・等価比較）は `Ident` のみを前提にしているため、未引用リテラルとの区別が
/// 必要な葉位置にだけ専用トークンを残し、互換性の影響範囲を最小化する。
/// 境界の判定は `sql::allowlist` の述語境界判定の上位集合（`)` と集合演算子を常に含む）で、
/// 取り違えても葉解析側が引用付き語を列参照として扱うため fail-closed を保つ。
///
/// 葉の外では、値の位置（[`session_word::value_positions`]）の語だけを [`Token::QuotedNull`] にして裸の
/// リテラルと区別する。名前の位置の語は `Ident` へ戻すので、名前を読む走査はこの印を意識しない。
/// `"array"`・`"default"`・`"case"` の印も、同じ分類で名前の位置から外す（印を残すと、
/// 名前を読む走査が表や CTE を見落とし、同名の別の表を読む）。
///
/// [`session_word::value_positions`]: super::session_word::value_positions
fn demote_unneeded_quoted_bool_words(tokens: &mut [Token], quoted: &[usize], input: Input) {
    let mut seen_where = false;
    // ALTER 文かどうかと `USING` 出現済みかを走査中に保持し、再走査（O(n^2)）を避ける。
    let is_alter =
        matches!(tokens.first(), Some(Token::Ident(a)) if a.eq_ignore_ascii_case("ALTER"));
    let mut seen_using = false;
    // `JOIN` 出現済みかも走査中に保持する（毎回の先頭からの再走査を避け O(n) を保つ）。
    let mut seen_join = false;
    // 関数定義は、標準形の本体の描画（[`render_tokens`]）が引用符を保つために印を使う。本体は描画した
    // 本文として解析し直すので、名前の位置の印はそのときに外れる。
    let keeps_marks = is_create_function_head(tokens);
    let candidates: Vec<usize> = quoted
        .iter()
        .copied()
        .filter(|&i| match tokens.get(i) {
            Some(Token::QuotedBoolWord(_)) => true,
            Some(Token::QuotedNull(_)) => !keeps_marks,
            _ => false,
        })
        .collect();
    // 裸の日時の語は、位置の判定ではほかの語と同じに読む。
    let words = time_words_as_names(tokens);
    let values = super::session_word::value_positions(&words, &candidates, quoted, input);
    drop(words);
    // 走査中に `tokens` を書き換えるため、文の頭だけを先に写す。
    let tokens_head = &tokens.get(..5).unwrap_or(tokens).to_vec();
    let demoted = |i: usize, word: String| {
        if values.binary_search(&i).is_ok() || is_setting_value(tokens_head, i) {
            Token::QuotedNull(word)
        } else {
            Token::Ident(word)
        }
    };
    for &i in &candidates {
        if let Some(slot @ Token::QuotedNull(_)) = tokens.get_mut(i) {
            if let Token::QuotedNull(word) = &mut *slot {
                let word = std::mem::take(word);
                *slot = demoted(i, word);
            }
        }
    }
    for i in 0..tokens.len() {
        if matches!(tokens.get(i), Some(Token::Ident(j)) if j.eq_ignore_ascii_case("JOIN")) {
            seen_join = true;
            continue;
        }
        if matches!(tokens.get(i), Some(Token::Keyword(Keyword::Where))) {
            seen_where = true;
            continue;
        }
        if matches!(tokens.get(i), Some(Token::Ident(u)) if u.eq_ignore_ascii_case("USING")) {
            seen_using = true;
            continue;
        }
        if !matches!(tokens.get(i), Some(Token::QuotedBoolWord(_))) {
            continue;
        }
        // 引用付き `"null"` は、述語葉の印の対象ではない。
        if matches!(tokens.get(i), Some(Token::QuotedBoolWord(s)) if s.eq_ignore_ascii_case("null"))
            && !is_quoted_schema_array_argument(tokens, i)
        {
            if let Some(Token::QuotedBoolWord(s)) = tokens.get(i).cloned() {
                if let Some(slot) = tokens.get_mut(i) {
                    *slot = demoted(i, s);
                }
            }
            continue;
        }
        // ALTER 文の `USING` 句以降（ALTER COLUMN TYPE の式。Issue #1635）は、`"true"`／`"false"`
        // を裸のリテラルと区別するため印を残す（`Parser::new` が `Ident` へ戻して列参照にする）。
        let alter_using = is_alter && seen_using;
        if !alter_using
            && !is_quoted_schema_array_argument(tokens, i)
            && !(seen_where && quoted_bool_word_in_leaf_position(tokens, i))
            && !(seen_join && quoted_bool_word_after_join_on(tokens, i))
        {
            if let Some(Token::QuotedBoolWord(s)) = tokens.get(i).cloned() {
                if let Some(slot) = tokens.get_mut(i) {
                    *slot = demoted(i, s);
                }
            }
        }
    }
}

/// `tokens[i]` が `SET [SESSION|LOCAL] {<設定名> {TO|=} | TIME ZONE}` の直後の値か。裸の `NULL`・`DEFAULT`
/// （キーワード）と引用付きの `"null"`・`"default"`（文字列の値）を区別するため印を残す。
fn is_setting_value(tokens: &[Token], i: usize) -> bool {
    let word = |i: usize, w: &str| matches!(tokens.get(i), Some(Token::Ident(t)) if t.eq_ignore_ascii_case(w));
    let name = if word(1, "SESSION") || word(1, "LOCAL") {
        2
    } else {
        1
    };
    word(0, "SET")
        && i == name + 2
        && (word(name + 1, "TO")
            || matches!(tokens.get(name + 1), Some(Token::Punct('=')))
            || (word(name, "TIME") && word(name + 1, "ZONE")))
}

/// 裸で書くとリテラルになる語か（引用付きなら列参照）。
fn is_literal_word(s: &str) -> bool {
    ["true", "false", "null"]
        .iter()
        .any(|w| s.eq_ignore_ascii_case(w))
}

/// `tokens[i]` が `current_schemas(` の引数の全体（任意個の括弧、または直後の `::`）か。同じ字面の表名に
/// 続く列定義（`current_schemas ("true" BOOLEAN, ..)`）は後ろが違うので当たらない。引数の引用付き
/// `"true"` を裸の `true` と区別するため印を残し、`sql::allowlist::Parser::new` が `Ident` へ戻して
/// 引用の位置を記録する（表名の直後の 1 列の列並びは、そこで通常の識別子になる）。
pub(crate) fn is_quoted_schema_array_argument(tokens: &[Token], i: usize) -> bool {
    matches!(
        i.checked_add(1).and_then(|k| tokens.get(k)),
        Some(Token::Punct(')') | Token::TypeCast)
    ) && is_current_schemas_argument(tokens, i)
}

/// `tokens[i]` が `current_schemas(` の呼び出しの直後（任意個の `(` を挟んでよい）か。
/// 直前が表名を取る語（`INSERT INTO current_schemas ("true")` など）のときは列の並びなので偽。
fn is_current_schemas_argument(tokens: &[Token], i: usize) -> bool {
    let mut j = i;
    let mut opened = false;
    while let Some(k) = j.checked_sub(1) {
        match tokens.get(k) {
            Some(Token::Punct('(')) => {
                opened = true;
                j = k;
            }
            Some(Token::Ident(w) | Token::QualifiedIdent { name: w, .. }) => {
                let names_relation = matches!(
                    k.checked_sub(1).and_then(|p| tokens.get(p)),
                    Some(Token::Ident(prev)) if ["INTO", "COPY", "TABLE", "REFERENCES", "ON", "VIEW", "EXISTS", "WITH", "RECURSIVE", "AS"]
                        .iter()
                        .any(|r| prev.eq_ignore_ascii_case(r))
                );
                return opened && !names_relation && w.eq_ignore_ascii_case("current_schemas");
            }
            _ => return false,
        }
    }
    false
}

/// `tokens[i]` が JOIN の `ON` 直後（任意個の `(` を挟んでよい）の真偽語か（引用付き `"true"` を
/// 裸の `true` と区別するため印を残す。構文段は JOIN の ON でのみこの印を読み、列名として扱う）。
/// `JOIN` が先行するかは呼び出し側（`seen_join`）が保証する。直後が `(` の形は対象外。
fn quoted_bool_word_after_join_on(tokens: &[Token], i: usize) -> bool {
    let mut j = i;
    let prev_is_on = loop {
        let Some(k) = j.checked_sub(1) else {
            break false;
        };
        match tokens.get(k) {
            Some(Token::Punct('(')) => j = k,
            Some(Token::Ident(w)) => break w.eq_ignore_ascii_case("ON"),
            _ => break false,
        }
    };
    prev_is_on
        && !matches!(
            i.checked_add(1).and_then(|k| tokens.get(k)),
            Some(Token::Punct('('))
        )
}

/// 新版が書く永続化ビュー本文の先頭マーカー（ブロックコメント。字句解析では空白扱い）。
/// 本文に「WHERE 述語葉位置の未引用 `true`／`false`」が残る場合だけ付与し（Issue #1526・
/// PR #2297 指摘）、旧版が列参照として未引用で保存した本文（マーカーなし）と、新版が
/// 真偽リテラルとして保存した本文（マーカーあり）を保存形式の段階で区別する。
pub(crate) const STORED_BODY_BOOL_LITERAL_MARKER: &str = "/*fandhe:bool-literal*/ ";

/// `CASE` の列名を `ELSE` の式から決める版が保存した本文の印（SQL-26）。印の無い本文は旧名で読む。
/// [`STORED_BODY_BOOL_LITERAL_MARKER`] と併せて付く場合は、その後ろに置く。
pub(crate) const STORED_BODY_CASE_NAME_MARKER: &str = "/*fandhe:case-name*/ ";

/// 行値の比較の裸の `true`・`false` が真偽値リテラルである本文の印。印の無い本文は、リテラルと読むと必ず拒否される
/// 位置の語を以前の版の列と読む（[`super::row_compare::restore_legacy_bool_columns`]）。ビューの本文と標準形の
/// 関数本体が使う。ほかの印と併せて付く場合は、最後に置く。
pub(crate) const STORED_BODY_ROW_LITERAL_MARKER: &str = "/*fandhe:row-literal*/ ";

/// 保存本文が [`STORED_BODY_ROW_LITERAL_MARKER`] を持つか。
fn has_row_literal_marker(input: &str) -> bool {
    let rest = input
        .strip_prefix(STORED_BODY_BOOL_LITERAL_MARKER)
        .unwrap_or(input);
    rest.strip_prefix(STORED_BODY_CASE_NAME_MARKER)
        .unwrap_or(rest)
        .starts_with(STORED_BODY_ROW_LITERAL_MARKER)
}

/// 保存本文の先頭の印を外した文面。印の順は保存する側（`sql::allowlist`）と同じ。
fn strip_stored_body_markers(input: &str) -> &str {
    [
        STORED_BODY_BOOL_LITERAL_MARKER,
        STORED_BODY_CASE_NAME_MARKER,
        STORED_BODY_ROW_LITERAL_MARKER,
    ]
    .iter()
    .fold(input, |rest, m| rest.strip_prefix(m).unwrap_or(rest))
}

/// 論理ダンプに書くマテリアライズド VIEW の本文。復元（`wire_server::dump_file`）はコメントを含む文を拒否するので、
/// 印を外し、`quote`（ダンプが語へ引用を付ける規則）を通す。その文面を `CREATE` し直しても、保存される本文の
/// 字句が元と同じと確かめられなければ `None`（意味の違う定義を復元させない）。印の無い本文は `quote` だけを通す。
/// `quote` を先に通すのは、保存本文の裸の `user` 等は列名だが、`CREATE` ではセッションの値になるため
/// （Issue #4620）。呼び出し元は `catalog::ddl_export`。
pub(crate) fn unmarked_matview_body(
    stored: &str,
    quote: impl Fn(&str) -> String,
) -> Option<String> {
    let bare = strip_stored_body_markers(stored);
    let written = quote(bare);
    if bare.len() == stored.len() {
        return Some(written);
    }
    let statement = format!("CREATE MATERIALIZED VIEW mv AS {written} WITH NO DATA");
    // 本文の表名は内部キーのままなので、利用者の文と同じ読み方で内部キーだけを許す。
    let tokens = tokenize_impl(
        &statement,
        false,
        true,
        true,
        BareWords::Statement,
        Input::Statement,
        None,
    )
    .ok()?;
    let again = super::allowlist::validate_create_materialized_view_tokens(&tokens).ok()?;
    let same = tokenize_stored_view_body(again.body_sql()).ok()?
        == tokenize_stored_view_body(stored).ok()?;
    same.then_some(written)
}

/// 保存する本文に [`STORED_BODY_ROW_LITERAL_MARKER`] が必要か。`tokens` は引用付きの語に印を残した字句。
pub(crate) fn stored_body_needs_row_literal_marker(tokens: &[Token]) -> bool {
    let mut legacy = tokens.to_vec();
    super::row_compare::restore_legacy_bool_columns(&mut legacy, false);
    legacy != tokens
}

/// 保存本文が [`STORED_BODY_CASE_NAME_MARKER`] を持つか。
pub(crate) fn has_case_name_marker(input: &str) -> bool {
    input
        .strip_prefix(STORED_BODY_BOOL_LITERAL_MARKER)
        .unwrap_or(input)
        .starts_with(STORED_BODY_CASE_NAME_MARKER)
}

/// 永続化ビュー本文を再解析用にトークン化する（Issue #1526・PR #2297 指摘）。
/// 旧版は WHERE 述語葉位置の列参照 `"true"`／`"false"` を引用なしで保存した（単純形・
/// 評価後射影形の双方）。マーカーなしの本文はこの旧形式として扱い、述語葉位置の未引用
/// `true`／`false` を `QuotedBoolWord`（列述語）へ戻す。マーカー付きの本文（新版が保存した、
/// 未引用が真偽リテラルを意味する形式）は戻さない。`= true` のような値位置は対象外。
/// 呼び出し元は `sql::view`（参照時）・カタログのビュー本文検査・作成時の自己検証。
/// 名前の無い `CASE` の項目には以前の既定列名を補う（Issue #4608）。
pub(crate) fn tokenize_stored_view_body(input: &str) -> Result<Vec<Token>, LexError> {
    tokenize_stored_view_body_pinned(input).map(|(tokens, _)| tokens)
}

/// [`tokenize_stored_view_body`] が名前を補った本文だけ、補った後の本文テキストを返す
/// （DDL エクスポート用。復元先で列名が変わらないようにする）。
pub(crate) fn repinned_stored_view_body(input: &str) -> Option<String> {
    let (tokens, pinned) = tokenize_stored_view_body_pinned(input).ok()?;
    if !pinned {
        return None;
    }
    let mut sql = render_query_tokens(&tokens)?;
    if input.starts_with(STORED_BODY_BOOL_LITERAL_MARKER) {
        sql.insert_str(0, STORED_BODY_BOOL_LITERAL_MARKER);
    }
    Some(sql)
}

/// 以前の版がビューの本文に引用なしで保存した列 `"true"`・`"false"` を、引用付きの列へ戻す。
fn restore_legacy_view_columns(input: &str, tokens: &mut [Token]) {
    if !input.starts_with(STORED_BODY_BOOL_LITERAL_MARKER) {
        for i in bare_bool_leaf_positions(tokens) {
            if let Some(slot) = tokens.get_mut(i) {
                if let Token::Ident(w) = slot {
                    let word = std::mem::take(w);
                    *slot = Token::QuotedBoolWord(word);
                }
            }
        }
    }
    if !has_row_literal_marker(input) {
        super::row_compare::restore_legacy_bool_columns(tokens, false);
    }
}

/// カタログに保存した SQL の種類。読み直しの字句解析が種類ごとに違う（[`legacy_bool_column_words`]）。
#[derive(Clone, Copy)]
pub(crate) enum StoredText {
    /// ビュー・マテリアライズドビューの本文（[`tokenize_stored_view_body`]）。
    ViewBody,
    /// ポリシーの述語・生成列の式（[`tokenize_stored_expression`]）。
    Expression,
    /// `CHECK` の述語（[`tokenize_stored_check`]）。
    Check,
}

/// 保存した SQL に裸で現れる `true`・`false`（修飾名の一部を除く）のうち、読み直しでは真偽値ではなく、以前の版が
/// 引用なしで保存した列と読むものを、出現順の番号で返す。読み直しと同じ関数を掛ける前後の差で決める。
/// 論理ダンプ（`catalog::ddl_export`）が、裸のまま書いて復元先で真偽値に変えないために使う（Issue #4620）。
pub(crate) fn legacy_bool_column_words(
    stored: &str,
    kind: StoredText,
) -> Result<Vec<usize>, LexError> {
    let (bare_words, input) = match kind {
        StoredText::ViewBody => (BareWords::Names, Input::Statement),
        StoredText::Expression => (BareWords::Expression, Input::Expression),
        StoredText::Check => (BareWords::Names, Input::Expression),
    };
    // 内部キーを受理するのは、読み直しと同じくビューの本文だけ。
    let internal_keys = matches!(kind, StoredText::ViewBody);
    let mut quoted_at = Vec::new();
    let plain = tokenize_impl(
        stored,
        false,
        true,
        internal_keys,
        bare_words,
        input,
        Some(&mut quoted_at),
    )?;
    let mut read = plain.clone();
    match kind {
        StoredText::ViewBody => restore_legacy_view_columns(stored, &mut read),
        StoredText::Expression | StoredText::Check => {
            super::row_compare::restore_legacy_bool_columns(&mut read, true)
        }
    }
    // 名前の位置の引用付きの語は、裸の語と同じ `Ident` になっている。数えると番号がずれるので位置で除く。
    let is_bare = |i: usize, t: &Token| {
        matches!(t, Token::Ident(w) if super::row_compare::is_bool_word(w))
            && quoted_at.binary_search(&i).is_err()
    };
    Ok(plain
        .iter()
        .zip(&read)
        .enumerate()
        .filter(|(i, (p, _))| is_bare(*i, p))
        .map(|(_, pair)| pair)
        .enumerate()
        .filter_map(|(n, (p, r))| (p != r).then_some(n))
        .collect())
}

fn tokenize_stored_view_body_pinned(input: &str) -> Result<(Vec<Token>, bool), LexError> {
    // ビューの本文に値の語は保存されないため、裸の日時の語は以前の版が保存した列参照。
    let mut tokens = tokenize_impl(
        input,
        false,
        true,
        true,
        BareWords::Names,
        Input::Statement,
        None,
    )?;
    restore_legacy_view_columns(input, &mut tokens);
    let pinned = !has_case_name_marker(input)
        && super::case_item_name::pin_legacy_case_item_names(&mut tokens);
    Ok((tokens, pinned))
}

/// 列名 `name` を `AS` の直後へ置くトークン。裸で書くと別の意味になる語は引用形にする。
pub(crate) fn alias_name_token(name: String) -> Token {
    if ["null", "array", "default"]
        .iter()
        .any(|w| name.eq_ignore_ascii_case(w))
    {
        Token::QuotedNull(name)
    } else {
        Token::Ident(name)
    }
}

/// 新版が保存する本文に [`STORED_BODY_BOOL_LITERAL_MARKER`] が必要か（述語葉位置に未引用の
/// `true`／`false` が残るか）。`sql::allowlist` の `CREATE VIEW` 保存本文生成から呼ばれる。
pub(crate) fn stored_body_needs_bool_literal_marker(tokens: &[Token]) -> bool {
    !bare_bool_leaf_positions(tokens).is_empty()
}

/// WHERE 以降で述語葉位置にある未引用 `true`／`false`（`Ident`）のトークン位置を返す。
fn bare_bool_leaf_positions(tokens: &[Token]) -> Vec<usize> {
    let mut out = Vec::new();
    let mut seen_where = false;
    for (i, t) in tokens.iter().enumerate() {
        match t {
            Token::Keyword(Keyword::Where) => seen_where = true,
            Token::Ident(w)
                if seen_where
                    && (w.eq_ignore_ascii_case("true") || w.eq_ignore_ascii_case("false"))
                    && quoted_bool_word_in_leaf_position(tokens, i) =>
            {
                out.push(i);
            }
            _ => {}
        }
    }
    out
}

/// [`demote_unneeded_quoted_bool_words`] の位置判定（`tokens[i]` が真偽語）。
pub(crate) fn quoted_bool_word_in_leaf_position(tokens: &[Token], i: usize) -> bool {
    // 直前: 連続する `(` を数えつつ読み戻し、先頭が WHERE／AND／OR／NOT かを見る。
    // この `(` 群（opens 個）が葉自身を包む述語グループで、直後の最初の opens 個の `)` が
    // それに対応する。それを超える `)` は外側の構造（CTE・サブクエリ）を閉じる境界であり、
    // 葉は位置として有効（PR #2297 指摘: 括弧がグループかクエリ境界かの区別）。
    let mut opens: usize = 0;
    let mut j = i;
    let lead_ok = loop {
        if j == 0 {
            break false;
        }
        j -= 1;
        match tokens.get(j) {
            Some(Token::Punct('(')) => opens = opens.saturating_add(1),
            Some(Token::Keyword(Keyword::Where | Keyword::And)) => break true,
            Some(Token::Ident(w)) => {
                break w.eq_ignore_ascii_case("OR") || w.eq_ignore_ascii_case("NOT");
            }
            _ => break false,
        }
    };
    if !lead_ok {
        return false;
    }
    let mut k = i;
    let mut closed: usize = 0;
    loop {
        k = match k.checked_add(1) {
            Some(n) => n,
            None => return false,
        };
        if !matches!(tokens.get(k), Some(Token::Punct(')'))) {
            break;
        }
        closed = closed.saturating_add(1);
        if closed > opens {
            // 葉のグループを超えて閉じる `)` はクエリ境界（CTE・サブクエリの終端）。
            return true;
        }
    }
    match tokens.get(k) {
        None => true,
        Some(Token::Punct(';')) => true,
        Some(Token::Keyword(Keyword::And | Keyword::Order | Keyword::Limit)) => true,
        Some(Token::Ident(w)) => [
            "USING",
            "HINT",
            "RETURNING",
            "GROUP",
            "HAVING",
            "OFFSET",
            "OR",
            "UNION",
            "INTERSECT",
            "EXCEPT",
        ]
        .iter()
        .any(|k| w.eq_ignore_ascii_case(k)),
        _ => false,
    }
}

/// SQL テキストをトークン列へ変換する。`unwrap`/`expect`/添字アクセスを使わず、
/// `chars()` イテレータの先読み（`Peekable`）のみで走査する。`$n` プレースホルダ
/// （Issue #935・WIRE-12）は常に「未対応文字」として拒否する（[`tokenize_with_params`]
/// のみが受理する。両者は [`tokenize_impl`] を共有し、この関数の既存の受理・拒否
/// 契約は一切変えない）。
pub fn tokenize(input: &str) -> Result<Vec<Token>, LexError> {
    tokenize_impl(
        input,
        false,
        false,
        false,
        BareWords::Statement,
        Input::Statement,
        None,
    )
}

/// 本実装自身が描画した SQL（[`render_tokens`]・ビュー本文の正規化描画）の再字句解析。
/// [`tokenize`] と同一だが、SCHEMA 配下の内部キーの引用形（`"#<id>.<name>"`）を受理する
/// （利用者入力には使わない。Issue #1717）。`kind` は本文が問い合わせか式かで、引用付きの語の位置の判定に使う。
pub(crate) fn tokenize_rendered(input: &str, kind: Input) -> Result<Vec<Token>, LexError> {
    tokenize_impl(input, false, false, true, BareWords::Expression, kind, None)
}

/// 括弧なし SQL 値関数の予約語か（大小無視。SQL-37）。
pub(crate) fn is_value_function_keyword(s: &str) -> bool {
    [
        "current_timestamp",
        "current_date",
        "current_time",
        "localtimestamp",
        "localtime",
    ]
    .iter()
    .any(|k| s.eq_ignore_ascii_case(k))
}

/// [`tokenize`] と同一だが、二重引用符付き `NULL`・`DEFAULT`・`CASE`・`ARRAY` を [`Token::QuotedNull`] として返す版
/// （Issue #1524）。文の構文検証（`core.rs::parse_tokens_in`）が使う。名前の位置の語は字句段が `Ident` へ戻して
/// いる。印を外してよいのは [`demote_quoted_null`] を通す問い合わせだけ（ほかの文で外すと裸の `DEFAULT`・`CASE` と
/// 区別できない）。
pub fn tokenize_marked(input: &str) -> Result<Vec<Token>, LexError> {
    tokenize_impl(
        input,
        false,
        true,
        false,
        BareWords::Statement,
        Input::Statement,
        None,
    )
}

/// カタログに保存した式・述語の読み直し。[`tokenize_marked`] と同じだが、裸の `current_user` 等は
/// 以前の版が保存した列・引数の参照なので [`Token::Ident`] のまま返す。日時の語は値。
pub(crate) fn tokenize_stored_expression(input: &str) -> Result<Vec<Token>, LexError> {
    let mut tokens = tokenize_impl(
        input,
        false,
        true,
        false,
        BareWords::Expression,
        Input::Expression,
        None,
    )?;
    super::row_compare::restore_legacy_bool_columns(&mut tokens, true);
    Ok(tokens)
}

/// 保存した標準形の関数本体（`RETURN`・`BEGIN ATOMIC`）が以前の版の形のときだけ、列の引用を戻した本文を返す
/// （[`super::row_compare::restore_legacy_bool_columns`]）。文字列で書いた本体は利用者の文なので渡さない。
/// 呼び出し元は `sql::udf_load`。
pub(crate) fn requoted_standard_body(body: &str) -> Option<String> {
    // 関数の読み込みのたびに通るので、語を含まない本体は字句解析しない。
    let lower = body.to_ascii_lowercase();
    if has_row_literal_marker(body) || (!lower.contains("true") && !lower.contains("false")) {
        return None;
    }
    let (mut tokens, quoted_at) = tokenize_marked_quoted_at(body).ok()?;
    for i in quoted_at {
        if let Some(slot) = tokens.get_mut(i) {
            if let Token::Ident(w) = slot {
                *slot = Token::QuotedNull(std::mem::take(w));
            }
        }
    }
    let before = tokens.clone();
    super::row_compare::restore_legacy_bool_columns(&mut tokens, false);
    (tokens != before).then(|| render_tokens(&tokens)).flatten()
}

/// 保存した CHECK 述語の読み直し。CHECK は値の語を保存しないため、裸の語はすべて列の名前。
/// 呼び出し元は `sql::allowlist::parse_check_predicate_text`。
pub(crate) fn tokenize_stored_check(input: &str) -> Result<Vec<Token>, LexError> {
    let mut tokens = tokenize_impl(
        input,
        false,
        true,
        false,
        BareWords::Names,
        Input::Expression,
        None,
    )?;
    super::row_compare::restore_legacy_bool_columns(&mut tokens, true);
    Ok(tokens)
}

/// 引用付き `NULL` の [`Token::QuotedNull`] を `Token::Ident` へ戻す（引用情報を捨てる。
/// 値の位置の `"true"`／`"false"`／`"null"` は `QuotedNull` のまま残す）。
/// 問い合わせ（SELECT）の検証へ渡す前に使う。列を `Token::Ident` だけで探す走査（`unnest` の引数・LATERAL・JOIN の
/// 窓と式など）が `"default"`・`"case"` を列と認めるため。予約語と区別が要る文には使わない
/// （`sql::allowlist::demote_query_marks`）。
pub fn demote_quoted_null(tokens: Vec<Token>) -> Vec<Token> {
    tokens
        .into_iter()
        .map(|t| match t {
            // 3 語の印は字句段が値の位置だけに付けているので、位置を判定し直さずに残す
            // （ここでは印の無い引用付きの語、列 `"join"` 等が見えない）。
            Token::QuotedNull(s) if !s.eq_ignore_ascii_case("ARRAY") && !is_literal_word(&s) => {
                Token::Ident(s)
            }
            other => other,
        })
        .collect()
}

/// 印つきの字句（[`tokenize_marked`]・[`tokenize_with_params`]）を、[`tokenize`] が返す印だけの字句にする。
/// 拡張クエリの `COPY` の検証が、簡易クエリと同じ字句を読むために使う。
pub(crate) fn demote_to_plain(tokens: Vec<Token>) -> Vec<Token> {
    tokens
        .into_iter()
        .map(|t| match t {
            Token::QuotedNull(s) if !is_literal_word(&s) => Token::Ident(s),
            other => other,
        })
        .collect()
}

/// [`Token::TimeValue`] を `Ident` として見せる写し。`$n` の位置の判定のように語の形だけを調べる解析専用で、
/// 返した列を構文解析へ渡してはならない（値が名前に変わる）。添字は変わらない。
pub(crate) fn time_words_as_names(tokens: &[Token]) -> std::borrow::Cow<'_, [Token]> {
    if !tokens.iter().any(|t| matches!(t, Token::TimeValue(_))) {
        return std::borrow::Cow::Borrowed(tokens);
    }
    std::borrow::Cow::Owned(
        tokens
            .iter()
            .map(|t| match t {
                Token::TimeValue(w) => Token::Ident(w.clone()),
                other => other.clone(),
            })
            .collect(),
    )
}

/// [`tokenize`] の `$n` プレースホルダ対応版（Issue #935・WIRE-12・TASK-217）。
/// 拡張クエリプロトコルの Parse（`sql::params`）だけがこの関数を呼ぶ。簡易クエリ
/// プロトコル・許可リスト構造検証（`sql::allowlist`）は引き続き [`tokenize`]
/// （`$` を拒否する既定の字句解析）を使う。
pub fn tokenize_with_params(input: &str) -> Result<Vec<Token>, LexError> {
    tokenize_impl(
        input,
        true,
        true,
        false,
        BareWords::Statement,
        Input::Statement,
        None,
    )
}

/// [`tokenize_with_params`] と同一の字句解析に、各トークンが二重引用符付き識別子から作られたかを
/// 示す並走配列（`tokens` と同じ長さ）を添えて返す（Issue #2224。`plpgsql::embedded` 用）。
///
/// 引用付き識別子は引用符なしでも 1 個の [`Token::Ident`] になる語は `Ident` に潰れるため
/// （`"into"` と `into` が同じ `Ident("into")`）、句のキーワードと列名・別名を `Token` だけでは
/// 区別できない。PL/pgSQL 層はこの配列で「引用付きは常に識別子」として扱う。`Token` の定義と
/// 既存の字句解析の結果は変えない（既存の呼び出し元は影響を受けない）。
/// 裸の `current_user` 等と日時の語は印を付けない（呼び出し元が断片の種類に合わせて扱う）。
/// `kind` は断片の種類で、引用付きの `"null"` 等が値の位置にあるかの読み始めを決める。
pub(crate) fn tokenize_with_params_quoted(
    input: &str,
    kind: Input,
) -> Result<(Vec<Token>, Vec<bool>), LexError> {
    let mut quoted_at: Vec<usize> = Vec::new();
    let tokens = tokenize_impl(
        input,
        true,
        true,
        false,
        BareWords::Names,
        kind,
        Some(&mut quoted_at),
    )?;
    let mut quoted = vec![false; tokens.len()];
    for i in quoted_at {
        if let Some(q) = quoted.get_mut(i) {
            *q = true;
        }
    }
    Ok((tokens, quoted))
}

/// [`tokenize_marked`] と同一の字句解析に、二重引用符付き識別子から作られたトークンの位置を添えて返す。
/// 位置は昇順で、各値は返したトークン列の長さ未満（引用が無ければ空で、確保も起きない）。
pub(crate) fn tokenize_marked_quoted_at(input: &str) -> Result<(Vec<Token>, Vec<usize>), LexError> {
    let mut quoted_at: Vec<usize> = Vec::new();
    let tokens = tokenize_impl(
        input,
        false,
        true,
        false,
        BareWords::Statement,
        Input::Statement,
        Some(&mut quoted_at),
    )?;
    Ok((tokens, quoted_at))
}

/// [`tokenize_with_params`] と同一の字句解析に、引用付き識別子の位置を添えて返す。
/// 位置の契約は [`tokenize_marked_quoted_at`] と同じ。
pub(crate) fn tokenize_with_params_quoted_at(
    input: &str,
) -> Result<(Vec<Token>, Vec<usize>), LexError> {
    let mut quoted_at: Vec<usize> = Vec::new();
    let tokens = tokenize_impl(
        input,
        true,
        true,
        false,
        BareWords::Statement,
        Input::Statement,
        Some(&mut quoted_at),
    )?;
    Ok((tokens, quoted_at))
}

/// 裸のセッションの語・日時の語の扱い。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BareWords {
    /// 利用者の文。値の位置の語を [`Token::SessionValue`]・[`Token::TimeValue`] にする。
    Statement,
    /// 式（保存式・宣言的な関数の本体など）。日時の語だけを値にする。
    Expression,
    /// 列・変数の名前として [`Token::Ident`] のまま返す。
    Names,
}

#[cfg(test)]
thread_local! {
    static TOKENIZE_IMPL_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// このスレッドでの走査本体の呼び出し回数（テスト専用）。
#[cfg(test)]
pub(crate) fn tokenize_impl_calls() -> usize {
    TOKENIZE_IMPL_CALLS.with(|c| c.get())
}

/// [`tokenize`]／[`tokenize_with_params`] が共有する走査本体。`allow_params` が
/// `false` の場合の受理・拒否契約は本分割の前と完全に同一（`$` は下の「未対応
/// 文字」へフォールスルーする）。
fn tokenize_impl(
    input: &str,
    allow_params: bool,
    mark_quoted_null: bool,
    allow_internal_keys: bool,
    bare_words: BareWords,
    input_kind: Input,
    quoted_out: Option<&mut Vec<usize>>,
) -> Result<Vec<Token>, LexError> {
    #[cfg(test)]
    TOKENIZE_IMPL_CALLS.with(|c| c.set(c.get() + 1));
    if input.len() > MAX_INPUT_LEN {
        return Err(LexError {
            message: format!("input too large: {} bytes", input.len()),
            byte_offset: 0,
        });
    }

    let mut tokens = Vec::new();
    let mut chars = input.char_indices().peekable();
    // 直近の引用なし `COLLATE` を積んだ直後のトークン数。直後の照合名だけを正規化する。
    let mut after_collate_at: Option<usize> = None;
    let mut saw_pg_catalog = false;
    let mut quoted_at: Vec<usize> = Vec::new();
    let mut session_at: Vec<usize> = Vec::new();

    while let Some(&(offset, c)) = chars.peek() {
        // 空白の読み飛ばしはトークンを生成しないため、上限判定より先に処理する。
        // 先に判定すると、ちょうど MAX_TOKEN_COUNT 個のトークンを生成する入力が
        // 末尾の空白 1 文字の有無だけで成否が変わってしまう（読み飛ばしのみで
        // ループが終わる場合と、空白を読む前に上限判定へ触れてしまう場合の非対称）。
        if c.is_whitespace() {
            chars.next();
            continue;
        }

        // コメントもトークンを生成しないため空白と同じ位置（上限判定より前）で
        // 読み飛ばす。`--`／`/*` の検出は `-`／`/` を `Punct` 化する分岐より必ず先に
        // 行う（順序を入れ替えるとコメントが演算子の列に化ける）。
        if c == '-' && input.get(offset..).is_some_and(|r| r.starts_with("--")) {
            advance_to(&mut chars, line_comment_end(input, offset));
            continue;
        }
        if c == '/' && input.get(offset..).is_some_and(|r| r.starts_with("/*")) {
            let Some(end) = block_comment_end(input, offset) else {
                return Err(LexError {
                    message: "unterminated block comment".to_string(),
                    byte_offset: offset,
                });
            };
            advance_to(&mut chars, end);
            continue;
        }

        if tokens.len() >= MAX_TOKEN_COUNT {
            return Err(LexError {
                message: "too many tokens".to_string(),
                byte_offset: offset,
            });
        }

        // 多文字演算子（SQL-42・Issue #1520）。`--` コメントは上で先に消費済みのため
        // ここへ来る `-` は演算子。最長一致は `->>` → `->` → `-`。空白を挟んだ
        // `- >` は従来どおり 2 トークン。`<->` は `<` 分岐が先に
        // 距離演算子（L2）として最長一致で消費するため、ここへは来ない（Issue #1976）。
        if c == '-' {
            let mut lookahead = chars.clone();
            lookahead.next();
            if matches!(lookahead.peek(), Some(&(_, '>'))) {
                lookahead.next();
                if matches!(lookahead.peek(), Some(&(_, '>'))) {
                    lookahead.next();
                    tokens.push(Token::ArrowText);
                } else {
                    tokens.push(Token::Arrow);
                }
                chars = lookahead;
                continue;
            }
            tokens.push(Token::Punct('-'));
            chars.next();
            continue;
        }
        // `#>>` → `#>` → `#`（単独は後段の単一文字 Punct 分岐へ落ちる。SQL-42・Issue #1521）の最長一致。
        if c == '#' {
            let mut lookahead = chars.clone();
            lookahead.next();
            if matches!(lookahead.peek(), Some(&(_, '>'))) {
                lookahead.next();
                if matches!(lookahead.peek(), Some(&(_, '>'))) {
                    lookahead.next();
                    tokens.push(Token::HashArrowText);
                } else {
                    tokens.push(Token::HashArrow);
                }
                chars = lookahead;
                continue;
            }
            // `#-`（Issue #2181）。直後が `-` なら `#--` なので行コメントへ譲る。
            if matches!(lookahead.peek(), Some(&(_, '-'))) {
                lookahead.next();
                if !matches!(lookahead.peek(), Some(&(_, '-'))) {
                    tokens.push(Token::HashMinus);
                    chars = lookahead;
                    continue;
                }
            }
        }
        // `@>`（jsonb 包含。Issue #1598）・`@?`・`@@`（jsonpath 演算子。Issue #2186）。
        // 単独の `@` は未対応文字として拒否する。`@?|` のような続きは `@?` の後に別トークンが
        // 続くだけで、構文段が 42601 で拒否する（fail-closed）。
        if c == '@' {
            let mut lookahead = chars.clone();
            lookahead.next();
            let token = match lookahead.peek() {
                Some(&(_, '>')) => Some(Token::JsonContains),
                Some(&(_, '?')) => Some(Token::JsonPathExists),
                Some(&(_, '@')) => Some(Token::JsonPathMatch),
                _ => None,
            };
            if let Some(token) = token {
                lookahead.next();
                tokens.push(token);
                chars = lookahead;
                continue;
            }
        }
        // `&&`（配列の重なり。TABLE-35・Issue #1603）。単独の `&` は未対応文字として拒否する。
        if c == '&' {
            let mut lookahead = chars.clone();
            lookahead.next();
            if matches!(lookahead.peek(), Some(&(_, '&'))) {
                lookahead.next();
                tokens.push(Token::ArrayOverlap);
                chars = lookahead;
                continue;
            }
        }
        // `?|` → `?&` → `?` の最長一致（jsonb キー存在。Issue #1598）。
        if c == '?' {
            let mut lookahead = chars.clone();
            lookahead.next();
            match lookahead.peek() {
                Some(&(_, '|')) => {
                    lookahead.next();
                    tokens.push(Token::JsonExistsAny);
                }
                Some(&(_, '&')) => {
                    lookahead.next();
                    tokens.push(Token::JsonExistsAll);
                }
                _ => tokens.push(Token::JsonExists),
            }
            chars = lookahead;
            continue;
        }
        // `::`・`||`。単独の `|` は未対応文字として拒否する。単独の `:` は配列スライス
        // `arr[lo:hi]`（TABLE-35・Issue #1602）専用の `Punct(':')` にする。`:` を受理する
        // 位置は構文段（allowlist の添字解析）だけで、他の位置に現れた `:` は各パーサーの
        // 不一致分岐で `42601` になる（fail-closed）。
        if c == ':' || c == '|' {
            let mut lookahead = chars.clone();
            lookahead.next();
            if matches!(lookahead.peek(), Some(&(_, d)) if d == c) {
                lookahead.next();
                tokens.push(if c == ':' {
                    Token::TypeCast
                } else {
                    Token::Concat
                });
                chars = lookahead;
                continue;
            }
            if c == ':' {
                tokens.push(Token::Punct(':'));
                chars.next();
                continue;
            }
        }
        if c == '/' {
            tokens.push(Token::Punct('/'));
            chars.next();
            continue;
        }

        // 二重引用符識別子（Issue #1346）。中身は引用符なしでも 1 個の `Ident` に
        // なる語に限る（モジュールドキュメント参照）。それ以外は fail-closed に拒否。
        if c == '"' {
            // この分岐は成功時にちょうど 1 トークンを積む。積む前の位置を並走配列用に記録する。
            quoted_at.push(tokens.len());
            let Some(end) = quoted_identifier_end(input, offset) else {
                return Err(LexError {
                    message: "unterminated quoted identifier".to_string(),
                    byte_offset: offset,
                });
            };
            let content = input
                .get(offset.saturating_add(1)..end.saturating_sub(1))
                .unwrap_or("");
            if content.is_empty() {
                return Err(LexError {
                    message: "zero-length quoted identifier".to_string(),
                    byte_offset: offset,
                });
            }
            if content == "$user" {
                tokens.push(Token::QuotedDollarUser);
                advance_to(&mut chars, end);
                continue;
            }
            // 描画済みビュー本文の再読込と PostgreSQL の逆コンパイル形 `COLLATE "default"`。
            if after_collate_at == Some(tokens.len()) && content == DEFAULT_COLLATION {
                tokens.push(Token::QuotedCollationName(DEFAULT_COLLATION.to_string()));
                advance_to(&mut chars, end);
                continue;
            }
            if is_hyphenated_collation_name(content) {
                tokens.push(Token::QuotedCollationName(content.to_string()));
                advance_to(&mut chars, end);
                continue;
            }
            // 保存済みビュー本文だけは、解決器が作った SCHEMA 配下の内部キー（`"#<id>.<name>"`。
            // ADR D2・Issue #1717）を引用形の 1 個の `Ident` として受理する。利用者入力の字句解析
            // （`allow_internal_keys == false`）は従来どおり拒否するため、内部キーを作れるのは
            // 名前解決器（`sql::relation_name`）と保存済み本文の再読込だけになる。
            if allow_internal_keys && is_internal_relation_key(content) {
                tokens.push(Token::Ident(content.to_string()));
                advance_to(&mut chars, end);
                continue;
            }
            if !is_plain_identifier(content) {
                return Err(LexError {
                    message: "unsupported quoted identifier".to_string(),
                    byte_offset: offset,
                });
            }
            if content.eq_ignore_ascii_case("true")
                || content.eq_ignore_ascii_case("false")
                // `current_schemas` の引数の引用付き `"null"` も、キーワードと区別する印を同じ形で付ける。
                // 値の位置かを決めるまでは同じ印を持たせ、[`demote_unneeded_quoted_bool_words`] が値の位置だけに
                // 印を残す（引用の位置をすべて知っているのは、この字句段だけ）。
                || content.eq_ignore_ascii_case("null")
            {
                tokens.push(Token::QuotedBoolWord(content.to_string()));
            } else if mark_quoted_null
                && (content.eq_ignore_ascii_case("ARRAY")
                    || content.eq_ignore_ascii_case("DEFAULT")
                    // 引用付き `"case"` は SET 右辺で `CASE WHEN ...` の開始と区別して列参照にする（Issue #3351）。
                    || content.eq_ignore_ascii_case("CASE")
                    || (is_create_function_head(&tokens)
                        && (is_clause_word(content) || is_standard_body_started(&tokens))))
            {
                // 引用付きの `NULL`・`DEFAULT`（`VALUES` 要素の `DEFAULT` キーワードと区別する。
                // SQL-50・Issue #1730）・`ARRAY`（配列コンストラクタと区別する。TABLE-35・Issue #1602）は
                // 裸のキーワードと区別するため専用トークンにする（`Parser::new` が `Ident` へ
                // 戻しつつ位置を記録し、式項では列参照として扱う）。
                tokens.push(Token::QuotedNull(content.to_string()));
            } else {
                tokens.push(Token::Ident(content.to_string()));
            }
            advance_to(&mut chars, end);
            continue;
        }

        if c == '\'' {
            let (literal, next_offset) = lex_string_literal(input, offset)?;
            tokens.push(Token::StringLiteral(literal));
            advance_to(&mut chars, next_offset);
            continue;
        }

        if c == '<' {
            // 最長一致: `<=>`（コサイン距離）→ `<=`（比較）の順、続けて 3 文字の
            // `<->`（L2）・`<#>`（負の内積）・`<+>`（L1）を判定する（Issue #1976・SQL-33
            // ポインタ）。3 文字目の `>` を確認できない限り先読みは確定させず、`<` だけを
            // 出して `-`・`#`・`+` を既存分岐へ再ディスパッチする（`<-1`・`<--` コメント・
            // `<#-`・`<+` は従来どおり）。裸の `<` と `<=` は TASK-79・SQL-9 の比較演算子。
            // `<>` はどの分岐にも一致せず 2 つの `Punct` に分かれ、構文段で拒否される。
            let mut lookahead = chars.clone();
            lookahead.next();
            if matches!(lookahead.peek(), Some(&(_, '='))) {
                lookahead.next();
                if matches!(lookahead.peek(), Some(&(_, '>'))) {
                    lookahead.next();
                    tokens.push(Token::DistanceOp(DistanceKind::Cosine));
                    chars = lookahead;
                    continue;
                }
                tokens.push(Token::Le);
                chars = lookahead;
                continue;
            }
            let kind = match lookahead.peek() {
                Some(&(_, '-')) => Some(DistanceKind::L2),
                Some(&(_, '#')) => Some(DistanceKind::NegativeInnerProduct),
                Some(&(_, '+')) => Some(DistanceKind::L1),
                _ => None,
            };
            if let Some(kind) = kind {
                let mut third = lookahead.clone();
                third.next();
                if matches!(third.peek(), Some(&(_, '>'))) {
                    third.next();
                    tokens.push(Token::DistanceOp(kind));
                    chars = third;
                    continue;
                }
            }
            // `<~>`（ハミング）・`<%>`（ジャッカード）（Issue #2021）。3 文字目の `>` を確認
            // できたときだけ確定する。`<~`・`<~*`・`<%` は従来どおり `<` だけを出して
            // `~`・`~*`・`%` を既存分岐へ戻す（正規表現マッチ・剰余の字句は変えない）。
            let bit_kind = match lookahead.peek() {
                Some(&(_, '~')) => Some(BitDistanceKind::Hamming),
                Some(&(_, '%')) => Some(BitDistanceKind::Jaccard),
                _ => None,
            };
            if let Some(kind) = bit_kind {
                let mut third = lookahead.clone();
                third.next();
                if matches!(third.peek(), Some(&(_, '>'))) {
                    third.next();
                    tokens.push(Token::BitDistanceOp(kind));
                    chars = third;
                    continue;
                }
            }
            // `<@`（jsonb 被包含。Issue #1598）。`<=` の判定より後ろで足りる（2 文字目が異なる）。
            if matches!(lookahead.peek(), Some(&(_, '@'))) {
                lookahead.next();
                tokens.push(Token::JsonContainedBy);
                chars = lookahead;
                continue;
            }
            tokens.push(Token::Punct('<'));
            chars.next();
            continue;
        }

        if c == '!' {
            // `!=` は PostgreSQL では `<>` の別名（Issue #1431・SQL-24 ポインタ）。
            // 字句段で `<>` と同じ 2 つの `Punct` へ写し、構文段の `<>` 文法
            // （`allowlist::Parser`）にそのまま合流させる（新しい `Token` は作らない）。
            // `!` 単独は従来どおり未対応文字として拒否する（fail-closed）。
            // `!~*`→`!~` は正規表現の否定マッチ演算子（SQL-55・Issue #1787。最長一致）。
            let mut lookahead = chars.clone();
            lookahead.next();
            if matches!(lookahead.peek(), Some(&(_, '~'))) {
                lookahead.next();
                // `!~~`／`!~~*` は `NOT LIKE`／`NOT ILIKE` の演算子名（Issue #3258・SQL-9 ポインタ）。
                // 2 トークンを積むため、上限（1 個分は上で検査済み）をもう 1 個分検査する。
                if matches!(lookahead.peek(), Some(&(_, '~'))) {
                    lookahead.next();
                    let ci = if matches!(lookahead.peek(), Some(&(_, '*'))) {
                        lookahead.next();
                        true
                    } else {
                        false
                    };
                    if tokens.len().saturating_add(2) > MAX_TOKEN_COUNT {
                        return Err(LexError {
                            message: "too many tokens".to_string(),
                            byte_offset: offset,
                        });
                    }
                    tokens.push(Token::Ident("NOT".to_string()));
                    tokens.push(Token::Ident(like_word(ci).to_string()));
                    chars = lookahead;
                    continue;
                }
                if matches!(lookahead.peek(), Some(&(_, '*'))) {
                    lookahead.next();
                    tokens.push(Token::RegexNotMatchCi);
                } else {
                    tokens.push(Token::RegexNotMatch);
                }
                chars = lookahead;
                continue;
            }
            if matches!(lookahead.peek(), Some(&(_, '='))) {
                lookahead.next();
                tokens.push(Token::Punct('<'));
                tokens.push(Token::Punct('>'));
                chars = lookahead;
                continue;
            }
            return Err(LexError {
                message: format!("unsupported character: {c:?}"),
                byte_offset: offset,
            });
        }

        if c == '~' {
            // `~*`（大文字小文字無視）→ `~` の最長一致（SQL-55・Issue #1787）。
            // `~~`／`~~*` は `LIKE`／`ILIKE` の演算子名で、字句段で同じ語へ写す
            // （Issue #3258・SQL-9 ポインタ。`!=` と同じく新しい `Token` は作らない）。
            let mut lookahead = chars.clone();
            lookahead.next();
            if matches!(lookahead.peek(), Some(&(_, '~'))) {
                lookahead.next();
                let ci = if matches!(lookahead.peek(), Some(&(_, '*'))) {
                    lookahead.next();
                    true
                } else {
                    false
                };
                tokens.push(Token::Ident(like_word(ci).to_string()));
                chars = lookahead;
                continue;
            }
            if matches!(lookahead.peek(), Some(&(_, '*'))) {
                lookahead.next();
                tokens.push(Token::RegexMatchCi);
            } else {
                tokens.push(Token::RegexMatch);
            }
            chars = lookahead;
            continue;
        }

        if c == '>' {
            // `>=`（比較演算子）→ `>`（比較演算子）の最長一致（TASK-79・SQL-9）。
            let mut lookahead = chars.clone();
            lookahead.next();
            if matches!(lookahead.peek(), Some(&(_, '='))) {
                lookahead.next();
                tokens.push(Token::Ge);
                chars = lookahead;
                continue;
            }
            tokens.push(Token::Punct('>'));
            chars.next();
            continue;
        }

        if c == '=' {
            // `=>`（名前付き引数。SEARCH-13・Issue #2119）。空白なしの `=>` だけを融合する。
            let mut lookahead = chars.clone();
            lookahead.next();
            if matches!(lookahead.peek(), Some(&(_, '>'))) {
                lookahead.next();
                tokens.push(Token::NamedArgArrow);
                chars = lookahead;
                continue;
            }
        }

        if matches!(
            c,
            '(' | ')' | ',' | '*' | '=' | ';' | '+' | '[' | ']' | '%' | '#'
        ) {
            tokens.push(Token::Punct(c));
            chars.next();
            continue;
        }

        if c.is_ascii_digit() {
            let (number, next_offset) = lex_number(input, offset);
            tokens.push(Token::Number(number));
            advance_to(&mut chars, next_offset);
            continue;
        }

        // ドル引用（Issue #2216・SQL-67 (1)）: `allow_params` に関わらず 1 個の
        // `StringLiteral` にする（本文はエスケープを解釈しない）。`$<数字>` は
        // `NotDollarQuote` となり下の `$n` 分岐へ進む。
        if c == '$' {
            match dollar_quote_scan(input, offset) {
                DollarQuoteScan::Quoted {
                    content_start,
                    content_end,
                    end,
                } => {
                    let body = input
                        .get(content_start..content_end)
                        .unwrap_or_default()
                        .to_string();
                    tokens.push(Token::StringLiteral(body));
                    advance_to(&mut chars, end);
                    continue;
                }
                DollarQuoteScan::Unterminated => {
                    return Err(LexError {
                        message: "unterminated dollar-quoted string".to_string(),
                        byte_offset: offset,
                    });
                }
                DollarQuoteScan::AdjacentToWord => {
                    return Err(LexError {
                        message: "dollar quote must be separated from the preceding word"
                            .to_string(),
                        byte_offset: offset,
                    });
                }
                DollarQuoteScan::NotDollarQuote => {}
            }
        }

        // `$n`（Issue #935・WIRE-12）: `allow_params` が `false` のとき（既定の
        // `tokenize`）は何もせずこの if を素通りし、下の「未対応文字」へ
        // フォールスルーする（既存契約を変えない）。
        if c == '$' && allow_params {
            let (index, next_offset) = lex_param(input, offset)?;
            tokens.push(Token::Param(index));
            advance_to(&mut chars, next_offset);
            continue;
        }

        // 先頭 `.` の小数リテラル（`.5` 等。TABLE-13〔検討中〕・TASK-197、Issue #885・
        // D5。`NUMERIC` 列の受理文法 `[+-]?(digits)?(\.digits?)?` が「整数部 0 桁」を
        // 許すため、字句解析でも `.` の直後に数字が続く場合は数値トークンの開始として
        // 扱う。数字が続かない孤立した `.`（`a.b` の `QualifiedIdent` 判定対象外の
        // 位置に現れたもの等）は従来どおり許可リスト外の文字として拒否する）。
        if c == '.' {
            let mut lookahead = chars.clone();
            lookahead.next();
            if matches!(lookahead.peek(), Some(&(_, d)) if d.is_ascii_digit()) {
                let (number, next_offset) = lex_number(input, offset);
                tokens.push(Token::Number(number));
                advance_to(&mut chars, next_offset);
                continue;
            }
            return Err(LexError {
                message: format!("unsupported character: {c:?}"),
                byte_offset: offset,
            });
        }
        if c.is_ascii_alphabetic() || c == '_' {
            let (word, next_offset) = lex_word(input, offset);
            if word.eq_ignore_ascii_case("operator") {
                if let Some((end, token)) = scan_operator_construct(input, next_offset) {
                    let Some(token) = token else {
                        return Err(LexError {
                            message: UNSUPPORTED_OPERATOR_SYNTAX.to_string(),
                            byte_offset: offset,
                        });
                    };
                    tokens.push(token);
                    advance_to(&mut chars, end);
                    continue;
                }
            }
            if after_collate_at == Some(tokens.len()) && word.eq_ignore_ascii_case("pg_catalog") {
                if let Some(end) = scan_default_collation_suffix(input, next_offset) {
                    tokens.push(Token::QuotedCollationName(DEFAULT_COLLATION.to_string()));
                    advance_to(&mut chars, end);
                    continue;
                }
            }
            // `Token::QualifiedIdent`（Issue #872・SQL-20）: 予約語（`Keyword`）は
            // 修飾子として使わせない（`EXCLUDED` はそもそも `Keyword` 化されて
            // いない語であり、予約語直後の `.` を新たに受理対象へ広げる必要が
            // ないため）。空白を挟まず「`.` の直後に識別子開始文字（英字・`_`）」
            // が続く場合のみ 2 語 1 トークンへまとめる（1 文字先読みで確定させ、
            // `a.`（末尾 `.`）・`a. b`（空白を挟む）を誤って飲み込まない。
            // `lex_number` の小数点先読みと同じ設計）。
            if keyword_from_str(&word).is_none() {
                if let Some(rest) = input.get(next_offset..) {
                    let mut dot_lookahead = rest.char_indices();
                    if matches!(dot_lookahead.next(), Some((_, '.'))) {
                        let name_start_in_rest = dot_lookahead.next();
                        if matches!(name_start_in_rest, Some((_, '*'))) {
                            tokens.push(Token::QualifiedStar { qualifier: word });
                            advance_to(&mut chars, next_offset + 2);
                            continue;
                        }
                        if matches!(name_start_in_rest, Some((_, nc)) if nc.is_ascii_alphabetic() || nc == '_')
                        {
                            let name_start = next_offset + 1;
                            let (name, name_end) = lex_word(input, name_start);
                            saw_pg_catalog |= word.eq_ignore_ascii_case("pg_catalog");
                            tokens.push(Token::QualifiedIdent {
                                qualifier: word,
                                name,
                            });
                            advance_to(&mut chars, name_end);
                            continue;
                        }
                    }
                }
            }
            let is_collate = word.eq_ignore_ascii_case("collate");
            let candidate = match bare_words {
                BareWords::Statement => {
                    SessionWord::from_word(&word).is_some() || is_value_function_keyword(&word)
                }
                BareWords::Expression => is_value_function_keyword(&word),
                BareWords::Names => false,
            };
            if candidate {
                session_at.push(tokens.len());
            }
            match keyword_from_str(&word) {
                Some(kw) => tokens.push(Token::Keyword(kw)),
                None => tokens.push(Token::Ident(word)),
            }
            if is_collate {
                after_collate_at = Some(tokens.len());
            }
            advance_to(&mut chars, next_offset);
            continue;
        }

        return Err(LexError {
            message: format!("unsupported character: {c:?}"),
            byte_offset: offset,
        });
    }

    let bare_kind = match bare_words {
        BareWords::Expression => Input::Expression,
        BareWords::Statement | BareWords::Names => Input::Statement,
    };
    crate::sql::session_word::mark_values(&mut tokens, &session_at, &quoted_at, bare_kind);
    demote_unneeded_quoted_bool_words(&mut tokens, &quoted_at, input_kind);
    if let Some(out) = quoted_out {
        *out = quoted_at;
    }
    if saw_pg_catalog {
        crate::sql::pg_catalog_name::resolve_builtin_names(&mut tokens);
    }
    Ok(tokens)
}

/// 既定の照合の名前（[`Token::QuotedCollationName`] に載せて構文段へ渡す）。
const DEFAULT_COLLATION: &str = "default";

/// `COLLATE pg_catalog` の直後が `.default`（大小無視）か `."default"` なら終端位置を返す。
fn scan_default_collation_suffix(input: &str, start: usize) -> Option<usize> {
    let rest = input.get(start..)?.strip_prefix('.')?;
    let name_start = start.saturating_add(1);
    if rest.starts_with('"') {
        let end = quoted_identifier_end(input, name_start)?;
        return (input.get(name_start..end)? == "\"default\"").then_some(end);
    }
    let (name, end) = lex_word(input, name_start);
    name.eq_ignore_ascii_case(DEFAULT_COLLATION).then_some(end)
}

/// 空白とコメントを読み飛ばした位置を返す。閉じていないブロックコメントは読み飛ばさない。
fn skip_trivia(input: &str, mut at: usize) -> usize {
    while let Some(rest) = input.get(at..) {
        let next = if rest.starts_with("--") {
            line_comment_end(input, at)
        } else if rest.starts_with("/*") {
            match block_comment_end(input, at) {
                Some(end) => end,
                None => break,
            }
        } else {
            match rest.chars().next() {
                Some(c) if c.is_whitespace() => at.saturating_add(c.len_utf8()),
                _ => break,
            }
        };
        at = next;
    }
    at
}

/// `OPERATOR` の直後の `( [<修飾>.]... <演算子> )` を先読みする。
/// - 戻り値: 形が一致しなければ `None`（`operator` は通常の識別子のまま）。一致すれば終端位置と、
///   受理する場合（`pg_catalog` 修飾の正規表現マッチ 4 種）の素の演算子トークン
/// - `OPERATOR()` は「その他の演算子」の優先順位になるため、同じ段の演算子だけを畳める
fn scan_operator_construct(input: &str, start: usize) -> Option<(usize, Option<Token>)> {
    const OPERATOR_CHARS: &str = "+-*/<>=~!@#%^&|`?";
    let mut at = skip_trivia(input, start);
    if !input.get(at..)?.starts_with('(') {
        return None;
    }
    at = skip_trivia(input, at.saturating_add(1));
    let mut qualifiers = 0usize;
    let mut is_pg_catalog = false;
    loop {
        let first = input.get(at..)?.chars().next()?;
        let (matches_pg_catalog, end) = if first == '"' {
            let end = quoted_identifier_end(input, at)?;
            (input.get(at..end)? == "\"pg_catalog\"", end)
        } else if first.is_ascii_alphabetic() || first == '_' {
            let (word, end) = lex_word(input, at);
            (word.eq_ignore_ascii_case("pg_catalog"), end)
        } else {
            break;
        };
        at = skip_trivia(input, end);
        if !input.get(at..)?.starts_with('.') {
            return None;
        }
        at = skip_trivia(input, at.saturating_add(1));
        qualifiers = qualifiers.saturating_add(1);
        is_pg_catalog = matches_pg_catalog;
    }
    let op_start = at;
    while let Some(rest) = input.get(at..) {
        if rest.starts_with("--") || rest.starts_with("/*") {
            break;
        }
        match rest.chars().next() {
            Some(c) if OPERATOR_CHARS.contains(c) => at = at.saturating_add(1),
            _ => break,
        }
    }
    let operator = input.get(op_start..at)?;
    if operator.is_empty() {
        return None;
    }
    at = skip_trivia(input, at);
    if !input.get(at..)?.starts_with(')') {
        return None;
    }
    let token = match operator {
        "~" => Some(Token::RegexMatch),
        "~*" => Some(Token::RegexMatchCi),
        "!~" => Some(Token::RegexNotMatch),
        "!~*" => Some(Token::RegexNotMatchCi),
        _ => None,
    };
    let token = token.filter(|_| qualifiers == 1 && is_pg_catalog);
    Some((at.saturating_add(1), token))
}

/// `--` で始まる行コメントの終端（`\n`／`\r` の位置。無ければ入力末尾）を返す。
/// `start` は `--` の先頭。改行自体は含めず、呼び出し側が空白として扱う。
/// lexer の読み飛ばしと `sql::statement_splitter::split_statements` が共有する。
pub(crate) fn line_comment_end(input: &str, start: usize) -> usize {
    let bytes = input.as_bytes();
    let mut j = start.saturating_add(2);
    while let Some(&c) = bytes.get(j) {
        if c == b'\n' || c == b'\r' {
            break;
        }
        j = j.saturating_add(1);
    }
    j.min(bytes.len())
}

/// ドル引用（`$$...$$`・`$tag$...$tag$`）の走査結果。lexer・分割器・PL/pgSQL
/// スキャナが同じ境界判定を共有するための型（SQL-67 (1) のポインタ）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DollarQuoteScan {
    /// ドル引用の開始形ではない（`$<数字>`・単独 `$`・不正なタグ等）。
    NotDollarQuote,
    /// 開始形だが直前が識別子継続文字（`a$$x$$`）。PostgreSQL では識別子の一部に
    /// なる形で、本実装は識別子に `$` を許さないため fail-closed に拒否する。
    AdjacentToWord,
    /// 開始形だが同じ区切りの終端が無い。
    Unterminated,
    /// 完結したドル引用。本文は `content_start..content_end`、直後は `end`。
    Quoted {
        content_start: usize,
        content_end: usize,
        end: usize,
    },
}

/// ドル引用のタグの最大バイト長（PostgreSQL の識別子長上限 63 に揃える）。
const MAX_DOLLAR_TAG_LEN: usize = 63;

/// `start`（`$` の位置）がドル引用の開始形なら終端まで走査する。タグは ASCII の
/// `[A-Za-z_][A-Za-z0-9_]*`（空も可）。終端は開始と完全に同じ区切り（大小区別）の
/// 最初の出現位置で、`str::find` による線形走査。確保はしない。
pub(crate) fn dollar_quote_scan(input: &str, start: usize) -> DollarQuoteScan {
    let bytes = input.as_bytes();
    if bytes.get(start) != Some(&b'$') {
        return DollarQuoteScan::NotDollarQuote;
    }
    let tag_start = start.saturating_add(1);
    let mut j = tag_start;
    match bytes.get(j) {
        Some(b'$') => {}
        Some(c) if c.is_ascii_alphabetic() || *c == b'_' => {
            while bytes
                .get(j)
                .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
            {
                j = j.saturating_add(1);
            }
            if bytes.get(j) != Some(&b'$') || j.saturating_sub(tag_start) > MAX_DOLLAR_TAG_LEN {
                return DollarQuoteScan::NotDollarQuote;
            }
        }
        _ => return DollarQuoteScan::NotDollarQuote,
    }
    // `j` は閉じ `$` の位置。
    let content_start = j.saturating_add(1);
    if let Some(prev) = start.checked_sub(1).and_then(|p| bytes.get(p)) {
        if prev.is_ascii_alphanumeric() || *prev == b'_' {
            return DollarQuoteScan::AdjacentToWord;
        }
    }
    let Some(delim) = input.get(start..content_start) else {
        return DollarQuoteScan::NotDollarQuote;
    };
    let Some(rest) = input.get(content_start..) else {
        return DollarQuoteScan::Unterminated;
    };
    match rest.find(delim) {
        Some(pos) => {
            let content_end = content_start.saturating_add(pos);
            DollarQuoteScan::Quoted {
                content_start,
                content_end,
                end: content_end.saturating_add(delim.len()),
            }
        }
        None => DollarQuoteScan::Unterminated,
    }
}

/// `/*` で始まるブロックコメントの終端の直後の位置を返す。PostgreSQL と同じく
/// 入れ子を数える（再帰ではなく深さカウンタ。追加の確保なし）。未終端なら `None`。
/// `start` は `/*` の先頭。lexer と分割器が共有する。
pub(crate) fn block_comment_end(input: &str, start: usize) -> Option<usize> {
    let bytes = input.as_bytes();
    let mut j = start.saturating_add(2);
    let mut depth: usize = 1;
    loop {
        let c = *bytes.get(j)?;
        let n = bytes.get(j.saturating_add(1)).copied();
        if c == b'/' && n == Some(b'*') {
            depth = depth.saturating_add(1);
            j = j.saturating_add(2);
        } else if c == b'*' && n == Some(b'/') {
            depth = depth.saturating_sub(1);
            j = j.saturating_add(2);
            if depth == 0 {
                return Some(j);
            }
        } else {
            j = j.saturating_add(1);
        }
    }
}

/// `"` で始まる二重引用符識別子の閉じ `"` の直後の位置を返す。連続 2 個の `"` は
/// エスケープとして継続する（領域の境界を PostgreSQL と一致させる）。未終端なら
/// `None`。中身の妥当性は検証しない（lexer の `is_plain_identifier` が担う）。
/// `start` は開き `"` の位置。lexer と分割器が共有する。
pub(crate) fn quoted_identifier_end(input: &str, start: usize) -> Option<usize> {
    let bytes = input.as_bytes();
    let mut j = start.saturating_add(1);
    loop {
        let c = *bytes.get(j)?;
        if c == b'"' {
            if bytes.get(j.saturating_add(1)) == Some(&b'"') {
                j = j.saturating_add(2);
                continue;
            }
            return Some(j.saturating_add(1));
        }
        j = j.saturating_add(1);
    }
}

/// 二重引用符の中身が、ハイフンを含む照合名の形（先頭は英字、`[A-Za-z0-9_]+` の語を単一の `-` で
/// 連結した形で `-` を 1 個以上含む・63 バイト以下）か（Issue #2190）。文字種と長さを字句段で制限し、解決は構文段の固定許可リスト
/// （`Collation::resolve_name`）が行う。
fn is_hyphenated_collation_name(content: &str) -> bool {
    const MAX_COLLATION_NAME_BYTES: usize = 63;
    if content.len() > MAX_COLLATION_NAME_BYTES || !content.contains('-') {
        return false;
    }
    if !content
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic())
    {
        return false;
    }
    // ハイフンは英数字・`_` の語の間の区切りとしてだけ許す（先頭・末尾・連続は不可。`--` は
    // コメント開始と紛れるため特に許さない）。
    content
        .split('-')
        .all(|seg| !seg.is_empty() && seg.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
}

/// 内部キー（`#<10 進>.<識別子>`。[`crate::catalog::namespace::RelationKey`] の SCHEMA 配下形）の
/// 文字列か。保存済み本文の引用形 `"#12.t"` を受理する判定にだけ使う。
fn is_internal_relation_key(content: &str) -> bool {
    content.starts_with('#')
        && matches!(
            crate::catalog::namespace::RelationKey::parse(content),
            Ok(crate::catalog::namespace::RelationKey::InSchema { .. })
        )
}

/// 二重引用符識別子の中身が、引用符なしで字句解析しても同じ 1 個の `Ident` に
/// なる語か（空でない・`[A-Za-z_][A-Za-z0-9_]*`・予約語でない）。
fn is_plain_identifier(content: &str) -> bool {
    let mut it = content.chars();
    let Some(first) = it.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && it.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && keyword_from_str(content).is_none()
}

/// 走査済みのトークン列が `CREATE [OR REPLACE] FUNCTION` の頭か（Issue #2219）。
/// 標準形の関数本体の引用識別子を描画で保つために使う（[`is_clause_word`]）。
fn is_create_function_head(tokens: &[Token]) -> bool {
    let word = |i: usize, w: &str| matches!(tokens.get(i), Some(Token::Ident(x)) if x.eq_ignore_ascii_case(w));
    word(0, "CREATE")
        && (word(1, "FUNCTION") || (word(1, "OR") && word(2, "REPLACE") && word(3, "FUNCTION")))
}

/// 走査済みのトークン列が、標準形の本体（`RETURN <式>`・`BEGIN ATOMIC ...`）に入っているか
/// （Issue #2219）。本体では、再解析が特別扱いする語（`PARTITIONED`・`OPERATION_ID`・各種の句の語など）を
/// 個別に列挙せず、引用識別子をすべて [`Token::QuotedNull`] で印を残して描画で引用符を保つ。
/// 引用なしの `RETURN`・`ATOMIC` は予約的な語で、本体の前（引数名・関数名）には現れない。
fn is_standard_body_started(tokens: &[Token]) -> bool {
    tokens.iter().any(|t| {
        matches!(t, Token::Ident(x)
            if x.eq_ignore_ascii_case("RETURN") || x.eq_ignore_ascii_case("ATOMIC"))
    })
}

/// 引用なしで書くと SQL の句・構文の語として読まれる語か（大小無視。Issue #2219）。
/// `CREATE FUNCTION` の標準形の本体では `"into"`・`"end"`・`"case"` 等の引用識別子が
/// [`Token::Ident`] に潰れて描画（[`render_tokens`]）で引用符を失うと、保存した本体の再解析で
/// 句の語に化けるため、これらだけ [`Token::QuotedNull`] で印を残す（`Parser::new` が `Ident` へ
/// 戻しつつ位置を記録する。識別子位置では従来どおり受理される）。
fn is_clause_word(content: &str) -> bool {
    [
        "AS",
        "GROUP",
        "HAVING",
        "UNION",
        "INTERSECT",
        "EXCEPT",
        "INTO",
        "OFFSET",
        "FETCH",
        "WINDOW",
        "FOR",
        "CASE",
        "END",
        "BEGIN",
        "ATOMIC",
        "RETURN",
        "RETURNING",
        "VALUES",
        "WITH",
        "ON",
        "USING",
        "SET",
        "JOIN",
        "WHEN",
        "THEN",
        "ELSE",
        "DISTINCT",
        "OVER",
        "FILTER",
        "LEFT",
        "RIGHT",
        "INNER",
        "OUTER",
        "CROSS",
        "FULL",
        "NATURAL",
        "ASC",
        "DESC",
        "NULLS",
        "IN",
        "IS",
        "NOT",
        "OR",
        "LIKE",
        "BETWEEN",
        "EXISTS",
        "ANY",
        "ALL",
    ]
    .iter()
    .any(|k| content.eq_ignore_ascii_case(k))
}

/// 字句解析するとトークンが 1 つも残らない（空白・コメントのみ）SQL か。字句解析に
/// 失敗する入力は `false`（通常の parse 経路でエラーにする。fail-closed）。
/// `wire-server::extended_query` の Parse が、コメントだけの文を空文
/// （EmptyQueryResponse）として扱う判定に使う。`$n` を含み得るため
/// [`tokenize_with_params`] で判定する。
pub fn is_effectively_empty(sql: &str) -> bool {
    matches!(tokenize_with_params(sql), Ok(t) if t.is_empty())
}

/// `chars` イテレータを `byte_offset` の直前まで読み飛ばす。文字列リテラル・数値・
/// 識別子の走査を個別のバイトオフセットベース関数（`lex_string_literal` 等）で
/// 行った後、メインループの `Peekable<CharIndices>` を同じ位置まで同期させるために使う。
fn advance_to(chars: &mut std::iter::Peekable<std::str::CharIndices<'_>>, byte_offset: usize) {
    while let Some(&(offset, _)) = chars.peek() {
        if offset >= byte_offset {
            break;
        }
        chars.next();
    }
}

/// `'...'` 文字列リテラルを読む。`''` を単一の `'` へのエスケープとして扱う。
/// 閉じ引用符が見つからない場合は `Err`。リテラルの内容自体の意味論的妥当性は
/// 検証しない（本レイヤは文字列として正しく閉じているかのみを構造的に見る）。
///
/// `pub(crate)`: `plpgsql::lexer`（Issue #2224）が PL/pgSQL 本体の走査で文字列の区切りを
/// SQL 字句解析器と一致させるために再利用する（`''` のみがエスケープで、バックスラッシュは
/// エスケープではない。独自実装すると埋め込み SQL との境界が食い違う）。
pub(crate) fn lex_string_literal(input: &str, start: usize) -> Result<(String, usize), LexError> {
    let bytes = input.as_bytes();
    // start は呼び出し元で確認済みの `'` の位置。
    let mut idx = start + 1;
    let mut content = String::new();
    loop {
        let Some(&b) = bytes.get(idx) else {
            return Err(LexError {
                message: "unterminated string literal".to_string(),
                byte_offset: start,
            });
        };
        if b == b'\'' {
            // 直後がもう 1 つの `'` ならエスケープ（リテラル内の `'` 1 文字）。
            if bytes.get(idx + 1) == Some(&b'\'') {
                content.push('\'');
                idx += 2;
                continue;
            }
            return Ok((content, idx + 1));
        }
        // マルチバイト文字を安全に取り出す（添字直接アクセスをせず char_indices 経由）。
        let rest = input.get(idx..).ok_or_else(|| LexError {
            message: "invalid string literal encoding".to_string(),
            byte_offset: idx,
        })?;
        let ch = rest.chars().next().ok_or_else(|| LexError {
            message: "invalid string literal encoding".to_string(),
            byte_offset: idx,
        })?;
        content.push(ch);
        idx += ch.len_utf8();
    }
}

/// `input.get(start..)` が `None` を返す（`start` が文字境界でない・範囲外）ことは
/// 呼び出し元がメインループで先読みした ASCII 文字境界の直後からしか呼ばないため
/// 通常あり得ないが、untrusted 入力経路では添字直接アクセス（`input[start..]`）を
/// 使わず `get()` で明示的に処理する（coding-rust.md）。
/// TASK-79・SQL-9: 整数に加え `<digits>.<digits>` の小数リテラルを 1 トークンとして
/// 認識する。TABLE-13〔検討中〕・TASK-197、Issue #885・D5 で `NUMERIC` 列の受理文法
/// `[+-]?(digits)?(\.digits?)?` に合わせ、先頭 `.`（`.5`。呼び出し元のメインループが
/// `.` の直後に数字が続く場合にこの関数を呼ぶ）・末尾 `.`（`1.`。整数部を 1 桁以上
/// 消費済みなら小数部が空でも `.` を消費する）も 1 トークンとして受理するよう拡張した。
/// 2 個目以降の `.`（`1..2`）は本関数が最初の `.` を消費した時点で走査を止めるため
/// 対象外のまま（残った `.` は新たな数値トークンの開始、または「未対応文字」として
/// `tokenize` のメインループが扱う）。
/// Issue #1187 で指数部（`e`／`E`・任意の符号・1 桁以上の数字）も同じ数値トークンとして
/// 読むよう拡張した（`REAL`／`DOUBLE PRECISION` 列の `1.5e3` 受理と揃える）。
/// 指数部に数字が無い `1e`／`1e+` は指数部を消費せず、残った `e` を後続トークンとして
/// 扱わせる（数値の直後に識別子が続く形は構文エラーになり PostgreSQL の拒否と一致する）。
fn lex_number(input: &str, start: usize) -> (String, usize) {
    let Some(rest) = input.get(start..) else {
        return (String::new(), start);
    };
    let mut chars = rest.char_indices().peekable();
    let mut end = 0usize;
    while let Some(&(_, c)) = chars.peek() {
        if c.is_ascii_digit() {
            end += c.len_utf8();
            chars.next();
        } else {
            break;
        }
    }
    // 小数点は「直前に整数部の桁を 1 桁以上消費済み（`1.` 形）」または
    // 「直後に少なくとも 1 桁の数字が続く（`1.5`／`.5` 形）」場合のみ消費する
    // （1 文字先読みで確定させ、孤立した `.`〔`1..2` の 2 個目〕を誤って
    // 飲み込まない）。
    if let Some(&(_, '.')) = chars.peek() {
        let mut lookahead = chars.clone();
        lookahead.next();
        let next_is_digit = matches!(lookahead.peek(), Some(&(_, d)) if d.is_ascii_digit());
        if end > 0 || next_is_digit {
            end += '.'.len_utf8();
            chars.next();
            while let Some(&(_, c)) = chars.peek() {
                if c.is_ascii_digit() {
                    end += c.len_utf8();
                    chars.next();
                } else {
                    break;
                }
            }
        }
    }
    // 指数部: `e`／`E` + 任意の `+`／`-` + 1 桁以上の数字が揃った場合のみ消費する
    // （仮読みで確定させ、揃わない場合は `end` を進めない）。整数部・小数部が共に空
    // （`e5` 等）はメインループが識別子として扱うためここには来ない。
    if end > 0 && matches!(chars.peek(), Some(&(_, 'e' | 'E'))) {
        let mut probe = chars.clone();
        let mut exp_len = 'e'.len_utf8();
        probe.next();
        if let Some(&(_, sign @ ('+' | '-'))) = probe.peek() {
            exp_len += sign.len_utf8();
            probe.next();
        }
        let mut digits = 0usize;
        while let Some(&(_, c)) = probe.peek() {
            if c.is_ascii_digit() {
                exp_len += c.len_utf8();
                digits += 1;
                probe.next();
            } else {
                break;
            }
        }
        if digits > 0 {
            end += exp_len;
        }
    }
    let word = rest.get(..end).unwrap_or_default().to_string();
    (word, start + end)
}

/// `s` 全体が字句解析器の数値トークン 1 個（符号なし）と完全に一致するかを返す
/// （Issue #1406。`sql::params` の REAL／DOUBLE 型付き束縛が、値をリテラルで書いた
/// SQL と同一の `Token::Number` だけを受理するために使う。第 2 の数値文法を作らず
/// `lex_number` の規則を再利用する）。メインループの進入条件（先頭が数字、または
/// `.` の直後が数字）を満たし、かつ `lex_number` が `s` を丸ごと消費する場合のみ真。
pub(crate) fn is_single_number_literal(s: &str) -> bool {
    let mut chars = s.chars();
    let starts_number = match chars.next() {
        Some(c) if c.is_ascii_digit() => true,
        Some('.') => matches!(chars.next(), Some(d) if d.is_ascii_digit()),
        _ => false,
    };
    if !starts_number {
        return false;
    }
    let (_, end) = lex_number(s, 0);
    end == s.len()
}

/// `$<digits>`（Issue #935・WIRE-12）を読み取り、1 始まりのパラメータ番号を返す。
/// 呼び出し元は `$` の位置（`start`）を確認済み。`sql::allowlist::Parser` は
/// この形状を一切知らず、`sql::params` が Bind 時に置換するトークンとしてのみ
/// 消費する。
///
/// - 数字が 1 桁も続かない（`$`・`$a`・`$$`）／先頭ゼロ（`$01`）／`$0` 自体は
///   いずれも `LexError`（呼び出し元 `sql::allowlist` 経由で `42601`）。
/// - 数字の直後に識別子継続文字（英数字・`_`）が続く形（`$1a`）も曖昧な形として
///   `LexError` にする（1 文字先読みで確定させる。`lex_word` の `.` 先読みと同じ
///   設計）。
/// - 桁数字が `u16::MAX` を超える場合は `u16::MAX` へ飽和させる（未定義動作にせず
///   `sql::params::MAX_PARAMS`（64）超過は呼び出し元が別途 `54000` で拒否するため、
///   ここでの飽和は安全側に倒すだけでよい）。
fn lex_param(input: &str, start: usize) -> Result<(u16, usize), LexError> {
    let Some(rest) = input.get(start + 1..) else {
        return Err(LexError {
            message: "malformed parameter placeholder".to_string(),
            byte_offset: start,
        });
    };
    let mut chars = rest.char_indices().peekable();
    let mut digits_end = 0usize;
    while let Some(&(_, c)) = chars.peek() {
        if c.is_ascii_digit() {
            digits_end += c.len_utf8();
            chars.next();
        } else {
            break;
        }
    }
    if digits_end == 0 {
        return Err(LexError {
            message: "expected digits after $".to_string(),
            byte_offset: start,
        });
    }
    let digits = rest.get(..digits_end).unwrap_or_default();
    if digits.len() > 1 && digits.starts_with('0') {
        return Err(LexError {
            message: "parameter placeholder must not have a leading zero".to_string(),
            byte_offset: start,
        });
    }
    if let Some(&(_, c)) = chars.peek() {
        if c.is_ascii_alphanumeric() || c == '_' {
            return Err(LexError {
                message: "malformed parameter placeholder".to_string(),
                byte_offset: start,
            });
        }
    }
    let mut value: u32 = 0;
    for b in digits.bytes() {
        // `digits` は上のループで ASCII 数字のみを集めたバイト列のため
        // `b - b'0'` は必ず 0..=9 に収まる。
        let d = u32::from(b.saturating_sub(b'0'));
        value = value.saturating_mul(10).saturating_add(d);
        if value > u32::from(u16::MAX) {
            value = u32::from(u16::MAX);
        }
    }
    if value == 0 {
        return Err(LexError {
            message: "$0 is not a valid parameter placeholder".to_string(),
            byte_offset: start,
        });
    }
    let end = start + 1 + digits_end;
    Ok((value as u16, end))
}

fn lex_word(input: &str, start: usize) -> (String, usize) {
    let Some(rest) = input.get(start..) else {
        return (String::new(), start);
    };
    let mut end = 0usize;
    for c in rest.chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            end += c.len_utf8();
        } else {
            break;
        }
    }
    let word = rest.get(..end).unwrap_or_default().to_string();
    (word, start + end)
}

/// 末尾の単一 `;`（`Token::Punct(';')`）を 1 個だけ外したスライスを返す。
///
/// Tx 制御文・`SET TRANSACTION`・`FETCH`・`CLOSE` の専用検証器（`sql/transaction.rs`・`sql/cursor.rs`）が
/// 入口で呼ぶ。psql は文末に `;` を付けて 1 文ずつ送るため、検証器が余剰トークンとして 42601 にしないよう
/// 吸収する（Issue #3171）。外すのは 1 個だけで、`;;` や途中の `;` は残るので従来どおり fail-closed で拒否される。
/// `allowlist::strip_trailing_semicolons`（連続分を外すビュー本文の正規化用）とは意味が異なるため流用しない。
pub(crate) fn strip_one_trailing_semicolon(tokens: &[Token]) -> &[Token] {
    match tokens.split_last() {
        Some((Token::Punct(';'), head)) => head,
        _ => tokens,
    }
}

#[cfg(test)]
mod tests {
    /// ダンプに書く本文は、内部の印を外しても `CREATE` し直した本文と同じ意味のときだけ得られる。
    #[test]
    fn unmarked_matview_body_keeps_the_meaning_or_refuses() {
        let bool_mark = STORED_BODY_BOOL_LITERAL_MARKER;
        let row_mark = STORED_BODY_ROW_LITERAL_MARKER;
        for bare in [
            "SELECT id FROM t WHERE a = 1",
            // 印の無い本文はそのまま。
            "SELECT id FROM t WHERE (a, true) = (1, 2)",
        ] {
            assert_eq!(
                unmarked_matview_body(bare, str::to_string).as_deref(),
                Some(bare)
            );
        }
        for (marks, bare) in [
            (bool_mark.to_string(), "SELECT id FROM t WHERE FALSE"),
            (
                bool_mark.to_string(),
                "SELECT id FROM \"#3.t\" WHERE (a = 1 OR FALSE)",
            ),
            (
                row_mark.to_string(),
                "SELECT id FROM t WHERE ((true), a) = ((true), 1)",
            ),
            (
                format!("{bool_mark}{row_mark}"),
                "SELECT id FROM t WHERE (((true), a) = ((true), 1) OR FALSE)",
            ),
        ] {
            let stored = format!("{marks}{bare}");
            let body = unmarked_matview_body(&stored, str::to_string);
            assert_eq!(body.as_deref(), Some(bare), "{stored}");
        }
        // 裸の `user` は保存本文では列名。引用を付けた文面なら同じ意味で、裸のままなら拒否する。
        let stored = format!("{bool_mark}SELECT user FROM t WHERE (a = 1 OR FALSE)");
        let quoted = "SELECT \"user\" FROM t WHERE (a = 1 OR FALSE)";
        let quote = |sql: &str| sql.replace("user", "\"user\"");
        assert_eq!(
            unmarked_matview_body(&stored, quote).as_deref(),
            Some(quoted)
        );
        assert_eq!(unmarked_matview_body(&stored, str::to_string), None);
        // 引用の付け方で意味が変わる文面も拒否する。
        let other = |sql: &str| sql.replace("user", "\"uid\"");
        assert_eq!(unmarked_matview_body(&stored, other), None);
        for stored in [
            // 行値の印が無いので `true` は列。作り直すと真偽値になる。
            format!("{bool_mark}SELECT id FROM t WHERE ((a, true) < (1, 2) OR FALSE)"),
            format!("{bool_mark}SELECT id FROM t WHERE (((true), a) = ((true), 1) OR FALSE)"),
            // 作り直せない本文。
            format!("{bool_mark}SELECT id FROM"),
        ] {
            assert_eq!(
                unmarked_matview_body(&stored, str::to_string),
                None,
                "{stored}"
            );
        }
    }

    /// 引用付きの `"true"`・`"false"`・`"null"` は値の位置でだけ印を持ち、名前の位置では [`Token::Ident`] になる
    /// （名前を読む走査へ印を見せない。Issue #4620）。どの字句解析の経路でも同じ。
    #[test]
    fn quoted_keywords_are_marked_only_at_value_positions() {
        let paths: [fn(&str) -> Vec<Token>; 3] = [
            |sql| tokenize(sql).expect("tokenize"),
            |sql| demote_to_plain(tokenize_marked(sql).expect("tokenize")),
            |sql| demote_to_plain(tokenize_with_params(sql).expect("tokenize")),
        ];
        let marked = |tokens: Vec<Token>| -> Vec<String> {
            tokens
                .into_iter()
                .filter_map(|t| match t {
                    Token::QuotedNull(s) => Some(s),
                    _ => None,
                })
                .collect()
        };
        for tokens_of in paths {
            for (sql, want) in [
                (
                    r#"SELECT coalesce("null", "true") AS "false" FROM "true" "null" ORDER BY "false""#,
                    vec!["null", "true", "false"],
                ),
                (
                    r#"SELECT DISTINCT ON (("null" || 'x')) a FROM t JOIN u USING ("null") ORDER BY "true""#,
                    vec!["null", "true"],
                ),
                (
                    r#"SELECT pg_catalog.current_setting("null", (("true"))) || "set_config"("false")"#,
                    vec!["null", "true", "false"],
                ),
                (
                    r#"SELECT 1 IS DISTINCT FROM "null", (SELECT "true" FROM "true") FROM "false""#,
                    vec!["null", "true"],
                ),
                (
                    r#"SELECT a FROM t WHERE current_setting("null") = 'x'"#,
                    vec!["null"],
                ),
                (
                    r#"CREATE TABLE set_config (id INT, "null" TEXT, "true" TEXT)"#,
                    vec![],
                ),
                (
                    r#"INSERT INTO set_config (id, "null", "false") VALUES (1, 'a', 'b')"#,
                    vec![],
                ),
                (r#"CREATE TABLE c ("true", "null") AS SELECT 1"#, vec![]),
                (
                    r#"CREATE SCHEMA s CREATE TABLE "true" (id INT) CREATE SEQUENCE "false""#,
                    vec![],
                ),
                (r#"ALTER TABLE "true" OWNER TO r"#, vec![]),
                (r#"UPDATE t SET "true" = 1"#, vec![]),
                (r#"GRANT SELECT ("true", "null") ON "false" TO r"#, vec![]),
                (
                    r#"CREATE VIEW current_setting (a, "true") AS SELECT 1"#,
                    vec![],
                ),
                (
                    r#"WITH q AS (SELECT 1), "true" (a, "null") AS (SELECT 1) SELECT 1"#,
                    vec![],
                ),
                (
                    r#"SELECT 1 FROM (SELECT 1) set_config (b, "false")"#,
                    vec![],
                ),
                (
                    r#"CREATE TABLE c (a INT REFERENCES set_config (id, "true"))"#,
                    vec![],
                ),
                (r#"COPY current_setting (id, "true") FROM STDIN"#, vec![]),
                (r#"SAVEPOINT "true""#, vec![]),
                (r#"CLOSE "null""#, vec![]),
                // 設定の値は、裸の `NULL` と区別するため印を残す。
                (r#"SET SESSION application_name TO "null""#, vec!["null"]),
                (r#"SET application_name = "null""#, vec!["null"]),
            ] {
                assert_eq!(marked(tokens_of(sql)), want, "{sql}");
            }
        }
    }

    /// 引用付きのどの語も、名前の位置では普通の [`Token::Ident`] になり、値の位置では印を持つ。名前を読む走査が
    /// 表や CTE を見落として、同名の別の表を読まないための契約。どの字句解析の経路でも同じ（Issue #4620）。
    #[test]
    fn every_quoted_word_is_a_plain_name_at_name_positions() {
        // `(文, 値の位置の数)`。`{w}` のうち値の位置の語だけが印を持つ。
        let cases = [
            (r#"SELECT n FROM {w}"#, 0),
            (r#"SELECT n FROM u AS {w} WHERE n = 1"#, 0),
            (r#"SELECT n FROM u {w} WHERE {w} = 1"#, 1),
            (r#"SELECT n FROM u, {w}, d x"#, 0),
            (r#"SELECT x.n AS {w} FROM u x JOIN {w} y ON x.n = y.n"#, 0),
            (r#"SELECT 1 FROM u WHERE n IN (SELECT {w} FROM {w})"#, 1),
            (r#"WITH {w} AS (SELECT n FROM {w}) SELECT n FROM {w}"#, 0),
            (
                r#"WITH RECURSIVE {w}(n) AS (SELECT n FROM {w}) SELECT n FROM {w}"#,
                0,
            ),
            (
                r#"WITH RECURSIVE {w}({w}) AS (SELECT 1 UNION ALL SELECT {w} + 1 FROM {w}) SELECT 1"#,
                1,
            ),
            (
                r#"WITH q AS (DELETE FROM {w} USING u WHERE {w} = 1 RETURNING n) SELECT n FROM q"#,
                1,
            ),
            (
                r#"SELECT sum(n) OVER {w} FROM u WINDOW {w} AS (ORDER BY {w})"#,
                1,
            ),
            (
                r#"SELECT {w} FROM (SELECT 1) x ({w}) UNION SELECT n FROM {w}"#,
                1,
            ),
            (r#"INSERT INTO {w} (n, {w}) VALUES (1, {w})"#, 1),
            (
                r#"INSERT INTO {w} (n) VALUES (1) ON CONFLICT ({w}) DO UPDATE SET {w} = {w}"#,
                1,
            ),
            (r#"UPDATE {w} SET {w} = {w} + 1 FROM u, {w} x"#, 1),
            (r#"DELETE FROM {w} USING {w} AS x WHERE {w} = 1"#, 1),
            (
                r#"MERGE INTO {w} USING {w} y ON {w} = 1 WHEN MATCHED THEN UPDATE SET {w} = {w} WHEN NOT MATCHED THEN INSERT ({w}) VALUES ({w})"#,
                3,
            ),
            (
                r#"CREATE TABLE {w} ({w} int, CHECK ({w} > 0), UNIQUE ({w}))"#,
                1,
            ),
            (r#"CREATE TABLE {w} AS SELECT {w} FROM {w}"#, 1),
            (r#"CREATE VIEW {w} ({w}) AS SELECT {w} FROM {w}"#, 1),
            (r#"DECLARE {w} CURSOR FOR SELECT {w} FROM {w}"#, 1),
            (r#"ALTER TABLE {w} RENAME COLUMN {w} TO q"#, 0),
            (r#"GRANT SELECT ({w}) ON {w} TO {w}"#, 0),
            (r#"SAVEPOINT {w}"#, 0),
            // 式の中の関数呼び出しは、裸の `array(...)` と区別する。
            (r#"SELECT {w}(1) FROM {w}"#, 1),
            (r#"DELETE FROM t USING OPERATION_ID {w}"#, 1),
            // 予約語だけを受ける位置。印が無いと裸の `DEFAULT`・`NULL`・`TRUE` として実行する。
            (r#"INSERT INTO t {w} VALUES"#, 1),
            (r#"INSERT INTO t AS {w} VALUES (1)"#, 0),
            (r#"INSERT INTO t AS {w} ({w}) VALUES (1)"#, 0),
            (
                r#"CREATE TABLE t (a int NOT {w}, b int REFERENCES p ON DELETE SET {w}, {w} int)"#,
                2,
            ),
            (r#"CREATE TABLE t (a int GENERATED BY {w} AS IDENTITY)"#, 1),
            (r#"ALTER TABLE t DROP {w}"#, 0),
            (r#"ALTER TABLE t ALTER COLUMN {w} DROP {w}"#, 1),
            (r#"ALTER TABLE t ALTER c SET {w} 1"#, 1),
            (r#"ALTER {w} PRIVILEGES GRANT SELECT ON TABLES TO {w}"#, 1),
            (r#"CREATE ROLE {w} PASSWORD {w}"#, 1),
            (r#"CREATE ROLE r ADMIN {w}"#, 0),
            (r#"GRANT r TO {w} WITH ADMIN {w}, INHERIT {w}, SET {w}"#, 3),
            (r#"SET SESSION TIME ZONE {w}"#, 1),
            (r#"SET role TO {w}"#, 1),
            (r#"COPY t FROM STDIN {w} 'x'"#, 1),
            (r#"COPY t FROM STDIN ({w} 'x')"#, 0),
            (
                r#"WITH RECURSIVE r (a) AS (SELECT 1) CYCLE {w} SET {w} TO 1 {w} 2 USING {w} SELECT 1"#,
                1,
            ),
            // `EXPLAIN` のオプションの値は、引用付きの `"true"` と裸の `true` が同じ値になる。
            (r#"EXPLAIN (ANALYZE {w}) SELECT 1"#, 0),
            // `CASE WHEN` の後の `,` にも代入先が続く。
            (r#"UPDATE t SET n = CASE WHEN n = 1 THEN 2 END, {w} = 4"#, 0),
            (
                r#"INSERT INTO t VALUES (1) ON CONFLICT (n) DO UPDATE SET n = CASE t.n WHEN 1 THEN {w} END, {w} = 4"#,
                1,
            ),
            (
                r#"MERGE INTO t USING u ON t.n = u.n WHEN MATCHED THEN UPDATE SET n = CASE WHEN t.n = 1 THEN 2 END, {w} = 4 WHEN NOT MATCHED THEN INSERT ({w}) VALUES ({w})"#,
                1,
            ),
        ];
        let paths: [fn(&str) -> Vec<Token>; 3] = [
            |sql| tokenize(sql).expect("tokenize"),
            |sql| tokenize_marked(sql).expect("tokenize"),
            |sql| tokenize_with_params(sql).expect("tokenize"),
        ];
        for word in [
            "null",
            "true",
            "false",
            "array",
            "default",
            "case",
            "current_date",
            "current_time",
            "current_timestamp",
            "localtime",
            "localtimestamp",
        ] {
            for (template, want) in cases {
                // 引用付きの `"true"(1)` は裸でも値の構文にならないので、印が無くてよい。
                let is_literal = is_literal_word(word);
                if template.contains("{w}(1)") && is_literal {
                    continue;
                }
                let sql = template.replace("{w}", &format!("\"{word}\""));
                for (path, tokens_of) in paths.iter().enumerate() {
                    // 引用付きの日時の語は常に普通の名前。印を付けない字句解析では、`"array"`・`"default"`・`"case"` も。
                    let unmarked = path == 0 && ["array", "default", "case"].contains(&word);
                    let want = if unmarked || is_value_function_keyword(word) {
                        0
                    } else {
                        want
                    };
                    let marked = tokens_of(&sql)
                        .iter()
                        .filter(|t| matches!(t, Token::QuotedNull(_) | Token::QuotedBoolWord(_)))
                        .count();
                    assert_eq!(marked, want, "path {path}: {sql}");
                }
            }
        }
    }

    /// 保存する問い合わせの本文では、名前と決まる位置の予約語を引用付きのまま描画する。構文の語は、列 `"join"` などが
    /// 同じ文にあっても引用しない。
    #[test]
    fn query_bodies_quote_reserved_names_and_never_syntax() {
        for word in [
            "null",
            "array",
            "default",
            "case",
            "current_date",
            "localtime",
        ] {
            for template in [
                "SELECT {w} FROM {w} WHERE {w} = 1",
                "SELECT n AS {w} FROM u AS {w}",
                "SELECT n FROM u UNION ALL SELECT n FROM {w}",
                "SELECT x.n FROM u x JOIN {w} y ON x.n = y.n",
                "SELECT n FROM u WHERE n IN ( SELECT n FROM {w} ORDER BY {w} )",
            ] {
                let sql = template.replace("{w}", &format!("\"{word}\""));
                let tokens = tokenize_marked(&sql).expect("tokenize");
                assert_eq!(render_query_tokens(&tokens).as_deref(), Some(&*sql));
            }
        }
        for sql in [
            "SELECT CASE WHEN a = 1 THEN NULL ELSE b END AS c FROM t",
            "SELECT CASE ( n ) WHEN 1 THEN 10 ELSE NULL END , NULL FROM t",
            "SELECT ARRAY [ 1 , 2 ] , ARRAY ( SELECT a FROM t ) FROM t JOIN u ON CASE WHEN a = 1 THEN 1 END = 1",
            "SELECT a FROM t WHERE a IS DISTINCT FROM NULL OR a IS DISTINCT FROM CASE WHEN b = 1 THEN 1 END",
            "SELECT substring ( a FROM CASE WHEN b = 1 THEN 1 ELSE 2 END ) , extract ( year FROM NULL ) FROM t",
        ] {
            // 句の語と同じ綴りの引用付きの列が前にあっても変わらない。
            for column in ["a", "join", "as", "set", "using", "union", "distinct"] {
                let sql = sql.replacen("SELECT ", &format!("SELECT \"{column}\" , "), 1);
                let want = tokenize_marked(&sql).expect("tokenize");
                let rendered = render_query_tokens(&want).expect("render");
                assert!(!rendered.contains("\"CASE\""), "{rendered}");
                assert!(!rendered.contains("\"NULL\""), "{rendered}");
                assert!(!rendered.contains("\"ARRAY\""), "{rendered}");
            }
        }
    }

    /// 印つきの字句を後から読み直しても、値の位置の引用付きの語が [`tokenize`] と同じ印を持つ。引用付きの句の語
    /// （列 `"join"` 等）が印を持たないことで、後ろの語の位置を取り違えない（Issue #4620）。
    #[test]
    fn marks_do_not_depend_on_other_quoted_words() {
        let words = [
            "join",
            "set",
            "returning",
            "using",
            "window",
            "when",
            "as",
            "over",
            "into",
            "on",
            "or",
            "not",
            "values",
            "union",
            "group",
            "having",
            "offset",
            "fetch",
            "for",
            "left",
            "right",
            "inner",
            "cross",
            "full",
            "natural",
            "default",
            "array",
            "case",
            "end",
            "with",
            "table",
            "only",
            "lateral",
            "insert",
            "update",
            "delete",
            "merge",
            "distinct",
            "is",
            "in",
            "check",
            "references",
            "constraint",
            "atomic",
            "begin",
            "user",
            "zz",
            "like",
            "between",
            "then",
            "else",
            "create",
            "grant",
            "recursive",
            "materialized",
            "rows",
            "partition",
            "except",
            "intersect",
            "tablesample",
            "overriding",
            "collate",
            "of",
            "all",
            "any",
            "exists",
        ];
        for template in [
            r#"SELECT t.n FROM t JOIN u ON t.x = {w} OR coalesce("null", y) = 'N'"#,
            r#"SELECT t.n FROM t JOIN u ON {w} = t.x OR coalesce("null", y) = 'N'"#,
            r#"SELECT t.n FROM t JOIN u ON {w} OR coalesce("null", y) = 'N'"#,
            r#"SELECT t.n FROM t JOIN u ON t.x || {w} = "null""#,
            r#"SELECT t.n FROM t JOIN u ON t.x = {w} AND coalesce("null", y) = 'N'"#,
            r#"SELECT t.n FROM t JOIN u ON t.x = {w} AND x = "null""#,
            r#"SELECT t.n FROM t JOIN u ON t.x < {w} OR "null" = 'N'"#,
            r#"SELECT t.n FROM t JOIN u ON t.x = {w}, v WHERE "null" = 'N'"#,
            r#"MERGE INTO t USING u ON t.x = {w} OR coalesce("null", y) = 'N' WHEN MATCHED THEN DELETE"#,
            r#"MERGE INTO t USING u ON t.x = {w} AND coalesce("null", y) = 'N' WHEN MATCHED THEN DELETE"#,
            r#"MERGE INTO t USING u ON t.n = u.n WHEN MATCHED AND t.x = {w} OR coalesce("null", y) = 'N' THEN DELETE"#,
            r#"MERGE INTO t USING u ON t.n = u.n WHEN MATCHED AND t.x = {w} THEN UPDATE SET x = coalesce("null", y)"#,
            r#"MERGE INTO t USING u ON t.n = u.n WHEN MATCHED THEN UPDATE SET x = {w}, y = coalesce("null", y)"#,
            r#"UPDATE t SET x = {w}, y = coalesce("null", y)"#,
            r#"UPDATE t SET {w} = 1, y = coalesce("null", y)"#,
            r#"UPDATE t SET x = {w} || coalesce("null", y) WHERE "null" = 'a' RETURNING "null""#,
            r#"UPDATE t SET x = 1 FROM u WHERE t.x = {w} RETURNING coalesce("null", y)"#,
            r#"UPDATE t SET x = 1 RETURNING {w}, coalesce("null", y)"#,
            r#"UPDATE {w} SET x = coalesce("null", y)"#,
            r#"DELETE FROM t WHERE x = {w} OR coalesce("null", y) = 'N' RETURNING "null""#,
            r#"DELETE FROM t USING u WHERE x = {w} OR coalesce("null", y) = 'N'"#,
            r#"DELETE FROM {w} WHERE coalesce("null", y) = 'N'"#,
            r#"INSERT INTO t (n, {w}) VALUES (1, "null")"#,
            r#"INSERT INTO t ({w}) SELECT coalesce("null", y) FROM u"#,
            r#"INSERT INTO t VALUES ({w}, "null") RETURNING "null""#,
            r#"INSERT INTO t VALUES (1) ON CONFLICT (n) DO UPDATE SET x = {w}, y = coalesce("null", y) WHERE "null" = 'a'"#,
            r#"INSERT INTO {w} VALUES ("null")"#,
            r#"SELECT {w}, coalesce("null", y), "null" FROM t"#,
            r#"SELECT {w} FROM t WHERE coalesce("null", y) = 'a' AND "null" = 'b'"#,
            r#"SELECT n AS {w}, coalesce("null", y) FROM t"#,
            r#"SELECT n {w}, coalesce("null", y) FROM t"#,
            r#"SELECT DISTINCT {w}, coalesce("null", y) FROM t"#,
            r#"SELECT DISTINCT ON ({w}) coalesce("null", y) FROM t"#,
            r#"SELECT DISTINCT ON ({w}, "null") n FROM t"#,
            r#"SELECT 1 FROM {w} WHERE coalesce("null", y) = 'a'"#,
            r#"SELECT 1 FROM t {w} WHERE coalesce("null", y) = 'a'"#,
            r#"SELECT 1 FROM t AS {w} JOIN u ON coalesce("null", y) = 'a'"#,
            r#"SELECT 1 FROM t {w} JOIN u ON coalesce("null", y) = 'a'"#,
            r#"SELECT 1 FROM {w} JOIN u ON coalesce("null", y) = 'a'"#,
            r#"SELECT 1 FROM t, {w}, f("null", y) g"#,
            r#"SELECT 1 FROM f({w}, "null") g"#,
            r#"SELECT 1 FROM t JOIN u USING ({w}) WHERE coalesce("null", y) = 'a'"#,
            r#"SELECT x IS DISTINCT FROM {w}, coalesce("null", y) FROM t"#,
            r#"SELECT x IS DISTINCT FROM {w} OR coalesce("null", y) = 'a' FROM t"#,
            r#"SELECT x FROM t WHERE x BETWEEN {w} AND coalesce("null", y)"#,
            r#"SELECT x FROM t WHERE x LIKE {w} OR x = "null""#,
            r#"SELECT x FROM t WHERE x IN ({w}, "null")"#,
            r#"SELECT CASE {w} WHEN "null" THEN "null" ELSE "null" END FROM t"#,
            r#"SELECT rank() OVER (PARTITION BY {w} ORDER BY coalesce("null", y)) FROM t"#,
            r#"SELECT rank() OVER ({w} ORDER BY coalesce("null", y)) FROM t WINDOW {w} AS (ORDER BY "null")"#,
            r#"SELECT rank() OVER {w}, coalesce("null", y) FROM t WINDOW {w} AS (PARTITION BY "null")"#,
            r#"SELECT x FROM t GROUP BY {w}, coalesce("null", y) HAVING "null" = 'a' ORDER BY {w}, "null""#,
            r#"SELECT x FROM t ORDER BY {w} DESC, coalesce("null", y)"#,
            r#"WITH {w} AS (SELECT coalesce("null", y) FROM t) SELECT "null" FROM {w}"#,
            r#"WITH {w} ({w}, b) AS (SELECT "null", 1) SELECT coalesce("null", {w}) FROM {w}"#,
            r#"WITH RECURSIVE {w} (a) AS (SELECT "null" UNION ALL SELECT coalesce("null", {w}) FROM {w}) SELECT "null" FROM {w}"#,
            r#"CREATE TABLE c (n int DEFAULT 1, {w} text DEFAULT "null", CHECK ({w} = "null"))"#,
            r#"CREATE TABLE c AS SELECT {w}, coalesce("null", y) FROM t"#,
            r#"CREATE VIEW {w} AS SELECT coalesce("null", y) FROM t WHERE x = {w}"#,
            r#"CREATE INDEX i ON t ({w}) WHERE "null" = 'a'"#,
            r#"CREATE POLICY {w} ON t USING ("null" = {w})"#,
            r#"COPY (SELECT {w}, coalesce("null", y) FROM t) TO STDOUT"#,
            r#"COPY {w} ("null") TO STDOUT"#,
            r#"SELECT x FROM t WHERE x = {w} UNION SELECT coalesce("null", y) FROM u"#,
            r#"SELECT x FROM t LIMIT {w} OFFSET "null""#,
        ] {
            for word in words {
                for literal in ["null", "current_date"] {
                    let sql = template
                        .replace("\"null\"", &format!("\"{literal}\""))
                        .replace("{w}", &format!("\"{word}\""));
                    // SCHEMA の中の名前などで受理しない字句は、どちらの経路でも同じ。
                    let Ok(want) = tokenize(&sql) else {
                        assert!(tokenize_marked(&sql).is_err(), "{sql}");
                        continue;
                    };
                    for marked in [tokenize_marked(&sql), tokenize_with_params(&sql)] {
                        let got = demote_to_plain(marked.expect("tokenize"));
                        assert_eq!(got, want, "{sql}");
                    }
                }
            }
        }
    }

    #[test]
    fn dollar_quote_lexes_as_single_string_literal() {
        let lit = |s: &str| vec![Token::StringLiteral(s.to_string())];
        let cases: [(&str, &str); 10] = [
            ("$$abc$$", "abc"),
            ("$tag$abc$tag$", "abc"),
            ("$$$$", ""),
            ("$_$x$_$", "x"),
            ("$a1$x$a1$", "x"),
            (
                "$$it's ''x'' \\ ; -- /* \" $1 $b$\n$$",
                "it's ''x'' \\ ; -- /* \" $1 $b$\n",
            ),
            ("$a$ x $b$a$", " x $b"),
            ("$$a$$ ", "a"),
            ("$A$x$a$ y$A$", "x$a$ y"),
            ("$t$$$$t$", "$$"),
        ];
        for (input, body) in cases {
            assert_eq!(tokenize(input).expect(input), lit(body), "{input}");
            assert_eq!(
                tokenize_with_params(input).expect(input),
                lit(body),
                "{input}"
            );
        }
    }

    #[test]
    fn dollar_quote_body_is_not_a_parameter() {
        let t = tokenize_with_params("SELECT $$ $1 $$, $1").expect("tokenize");
        let params = t.iter().filter(|t| matches!(t, Token::Param(_))).count();
        assert_eq!(params, 1);
    }

    #[test]
    fn dollar_quote_rejects_malformed_forms() {
        let long_tag = format!("${}$x${}$", "a".repeat(64), "a".repeat(64));
        for input in [
            "$$abc",
            "$t$abc$T$",
            "$$",
            "a$$x$$",
            "1$$x$$",
            "$é$x$é$",
            "$1a$",
            long_tag.as_str(),
        ] {
            assert!(tokenize(input).is_err(), "{input}");
            assert!(tokenize_with_params(input).is_err(), "{input}");
        }
    }

    #[test]
    fn dollar_quote_render_round_trips_through_single_quotes() {
        let t = tokenize("SELECT $$it's$$").expect("tokenize");
        let rendered = render_tokens(&t).expect("render");
        assert_eq!(rendered, "SELECT 'it''s'");
        assert_eq!(tokenize(&rendered).expect("re-tokenize"), t);
        assert_eq!(t, tokenize("SELECT 'it''s'").expect("tokenize"));
    }

    #[test]
    fn unterminated_long_dollar_quote_fails_fast() {
        let input = format!("$$ {}", "x".repeat(MAX_INPUT_LEN - 8));
        assert!(tokenize(&input).is_err());
    }

    #[test]
    fn bang_equal_lexes_as_not_equal_punct_pair() {
        // Issue #1431: `!=` は `<>` と同じトークン列。`!` 単独・文字列内の `!` は影響しない。
        let ne = tokenize("a != 'x'").expect("tokenize");
        assert_eq!(ne, tokenize("a <> 'x'").expect("tokenize"));
        assert!(tokenize("a ! 'x'").is_err());
        assert!(tokenize("a !").is_err());
        assert_eq!(
            tokenize("'a!=b'").expect("tokenize"),
            vec![Token::StringLiteral("a!=b".to_string())]
        );
    }

    use super::is_single_number_literal;

    #[test]
    fn single_number_literal_accepts_and_rejects() {
        for ok in ["1", "1.5", ".5", "1.", "1.5e3", "1E-3", "3.e+4", "0"] {
            assert!(is_single_number_literal(ok), "{ok}");
        }
        for ng in [
            "",
            "+1",
            " 1",
            "1 ",
            "-1",
            "1e",
            "1e+",
            "1.5.3",
            "NaN",
            "Infinity",
            ".",
            "e5",
            "1a",
            "0x10",
            "1.5 OR 1=1",
        ] {
            assert!(!is_single_number_literal(ng), "{ng}");
        }
    }

    /// TABLE-18・Issue #1192: 描画 → 再トークン化で同一トークン列に戻る。
    /// Issue #1717（ADR D2）: SCHEMA 配下の relation の内部キー `#<id>.<name>` は、利用者入力の字句解析では
    /// 引用形でも作れない。保存済みビュー本文の再読込（`tokenize_stored_view_body`）と本実装自身の描画の
    /// 再読込（`tokenize_rendered`）だけが、正規形の引用形を 1 個の `Ident` として受理する。
    #[test]
    fn internal_relation_keys_are_only_readable_from_stored_text() {
        for user in [
            "SELECT * FROM \"#1.t\"",
            "SELECT * FROM #1.t",
            "SELECT \"#1.t\"",
        ] {
            assert!(
                tokenize(user).is_err() || !tokenize(user).expect("lex").contains(&ident("#1.t"))
            );
            assert!(
                tokenize_marked(user).map_or(true, |t| !t.contains(&ident("#1.t"))),
                "{user}"
            );
            assert!(
                tokenize_with_params(user).map_or(true, |t| !t.contains(&ident("#1.t"))),
                "{user}"
            );
        }
        let stored = tokenize_stored_view_body("SELECT id FROM \"#12.t\"").expect("stored");
        assert!(stored.contains(&ident("#12.t")));
        // 非正規形（先頭ゼロ・`#0`・名前部が不正・`.` なし）は保存済み本文でも拒否する。
        for bad in [
            "\"#01.t\"",
            "\"#0.t\"",
            "\"#1.1t\"",
            "\"#1\"",
            "\"#1.\"",
            "\"#.t\"",
        ] {
            assert!(
                tokenize_stored_view_body(&format!("SELECT id FROM {bad}")).is_err(),
                "{bad}"
            );
        }
        // 描画 → 再読込で同じトークン列に戻る。
        let rendered = render_tokens(&stored).expect("render");
        assert!(rendered.contains("\"#12.t\""), "{rendered}");
        assert_eq!(
            tokenize_rendered(&rendered, Input::Statement).expect("rendered"),
            stored
        );
        assert!(tokenize(&rendered).is_err());
    }

    #[test]
    fn render_tokens_round_trips() {
        let cases = [
            "SELECT lang, COUNT(*), SUM(n) FROM docs WHERE a = 'it''s' GROUP BY lang HAVING COUNT(*) >= 1.5 ORDER BY lang DESC LIMIT 10 OFFSET 5",
            "select * from a inner join b on a.id = b.doc_id where a.x < 3 and b.y <= 4 limit 7",
            "SELECT x FROM t WHERE n > - 1 AND m = - - 2 LIMIT 3",
            "SELECT x FROM t WHERE v <=> '[1,2]' LIMIT 3",
            "SELECT x FROM t WHERE a < = 1 LIMIT 3",
            "SELECT x FROM t WHERE a = '' LIMIT 3",
        ];
        for sql in cases {
            let tokens = tokenize(sql).expect("tokenize");
            let rendered = render_tokens(&tokens).expect("render");
            let again = tokenize(&rendered).expect("re-tokenize");
            assert_eq!(tokens, again, "round trip failed for {sql}");
            assert!(!rendered.contains("--"));
        }
    }

    #[test]
    fn render_tokens_rejects_param() {
        assert!(render_tokens(&[Token::Param(1)]).is_none());
    }

    use super::*;

    #[test]
    fn tokenizes_simple_select() {
        let tokens = tokenize("SELECT * FROM docs LIMIT 10").expect("tokenize should succeed");
        assert_eq!(
            tokens,
            vec![
                Token::Keyword(Keyword::Select),
                Token::Punct('*'),
                Token::Keyword(Keyword::From),
                Token::Ident("docs".to_string()),
                Token::Keyword(Keyword::Limit),
                Token::Number("10".to_string()),
            ]
        );
    }

    #[test]
    fn qualified_ident_lexes_excluded_dot_column() {
        // Issue #872・SQL-20: `ON CONFLICT ... DO UPDATE SET` の右辺
        // `EXCLUDED.<col>` の規範形。大小混在（`excluded`）も同様に扱う
        // （照合自体は `allowlist::Parser` 側で大小無視する）。
        let tokens = tokenize("EXCLUDED.embedding").expect("tokenize should succeed");
        assert_eq!(
            tokens,
            vec![Token::QualifiedIdent {
                qualifier: "EXCLUDED".to_string(),
                name: "embedding".to_string(),
            }]
        );
        let tokens = tokenize("excluded.lang").expect("tokenize should succeed");
        assert_eq!(
            tokens,
            vec![Token::QualifiedIdent {
                qualifier: "excluded".to_string(),
                name: "lang".to_string(),
            }]
        );
    }

    #[test]
    fn qualified_ident_rejects_malformed_dot_forms() {
        // 識別子側の拒否形状: `a.`（末尾 `.`）・`a. b`（空白を挟む）・
        // `a.b.c`（3 段。`a.b` を `QualifiedIdent` 化した直後に孤立した `.c` が
        // 残り「未対応文字」として拒否される）はいずれも既存契約のまま。
        assert!(tokenize("a.").is_err());
        assert!(tokenize("a. b").is_err());
        assert!(tokenize("a.b.c").is_err());
    }

    #[test]
    fn qualified_star_lexes_and_rejects_malformed_forms() {
        // Issue #1536・SQL-44: 空白を挟まない `t.*` のみ受理する。
        let q = |s: &str| Token::QualifiedStar {
            qualifier: s.to_string(),
        };
        assert_eq!(tokenize("t.*").expect("lex"), vec![q("t")]);
        assert_eq!(
            tokenize("SELECT t.* FROM t").expect("lex"),
            vec![
                Token::Keyword(Keyword::Select),
                q("t"),
                Token::Keyword(Keyword::From),
                Token::Ident("t".to_string()),
            ]
        );
        assert!(tokenize("a.b.*").is_err());
        assert!(tokenize("t .*").is_err());
        assert!(tokenize("t. *").is_err());
        assert!(tokenize("select.*").is_err());
        assert_eq!(
            tokenize("t.**").expect("lex"),
            vec![q("t"), Token::Punct('*')]
        );
        assert_eq!(tokenize("t.*/* c */").expect("lex"), vec![q("t")]);
        // render_tokens の往復で同じトークン列に戻る。
        let toks = tokenize("SELECT t.* FROM t").expect("lex");
        assert_eq!(
            tokenize(&render_tokens(&toks).expect("render")).expect("lex"),
            toks
        );
    }

    #[test]
    fn dot_digit_after_ident_lexes_as_separate_number_token() {
        // `a.5`（Issue #885・D5 での数値側拡張の副作用）: `.` の直後が数字の
        // ため `QualifiedIdent` の条件（`.` の直後が英字・`_`）には合致せず、
        // `a` は独立した `Ident` になる。続く `.5` は本 Issue で新たに受理する
        // 先頭 `.` の数値リテラルとして字句解析されるため、`tokenize` 自体は
        // エラーにならない（`Ident` の直後に `Number` が続く並びを許可リストの
        // 文法が受理するかどうかは `sql::allowlist::Parser` 側の管轄）。
        let tokens = tokenize("a.5").expect("tokenize should succeed");
        assert_eq!(
            tokens,
            vec![
                Token::Ident("a".to_string()),
                Token::Number(".5".to_string())
            ]
        );
    }

    #[test]
    fn insert_operation_id_words_lex_as_plain_idents() {
        // INSERT 許可形状・USING OPERATION_ID
        // 文末句が使う 5 語は Token::Keyword 化せず、常に Token::Ident として
        // 字句解析されることを固定する（文脈的キーワード化は
        // `sql::allowlist::Parser` 側の責務）。
        let tokens =
            tokenize("INSERT INTO t VALUES USING OPERATION_ID").expect("tokenize should succeed");
        assert_eq!(
            tokens,
            vec![
                Token::Ident("INSERT".to_string()),
                Token::Ident("INTO".to_string()),
                Token::Ident("t".to_string()),
                Token::Ident("VALUES".to_string()),
                Token::Ident("USING".to_string()),
                Token::Ident("OPERATION_ID".to_string()),
            ]
        );
    }

    #[test]
    fn tokenizes_using_and_set_as_plain_idents() {
        // TASK-161（SQL-12）: `USING`／`SET` は字句解析の時点ではキーワード化しない
        // （`allowlist` 側が LIMIT 直後／statement 先頭という文脈でのみキーワードとして
        // 扱う。カタログ上有効な識別子としての `using`／`set` を字句解析段階で
        // 破壊的に奪わないための設計）。
        let tokens = tokenize("using MODE 'recall'").expect("tokenize should succeed");
        assert_eq!(
            tokens,
            vec![
                Token::Ident("using".to_string()),
                Token::Ident("MODE".to_string()),
                Token::StringLiteral("recall".to_string()),
            ]
        );
        let tokens = tokenize("SET search_mode = 'precision'").expect("tokenize should succeed");
        assert_eq!(
            tokens,
            vec![
                Token::Ident("SET".to_string()),
                Token::Ident("search_mode".to_string()),
                Token::Punct('='),
                Token::StringLiteral("precision".to_string()),
            ]
        );
    }

    #[test]
    fn insert_operation_id_words_remain_usable_as_ordinary_identifiers() {
        // `catalog::validate_identifier` が許可する同名のテーブル名・列名（例: `values`）が、
        // SELECT 許可形状の `expect_ident` 位置で受理できることを固定する
        // （`SELECT values FROM documents` が構文破壊しない回帰テスト）。
        let tokens = tokenize("SELECT values FROM documents").expect("tokenize should succeed");
        assert_eq!(
            tokens,
            vec![
                Token::Keyword(Keyword::Select),
                Token::Ident("values".to_string()),
                Token::Keyword(Keyword::From),
                Token::Ident("documents".to_string()),
            ]
        );
    }

    #[test]
    fn using_and_set_remain_valid_identifiers_outside_their_keyword_positions() {
        // P1 修正の回帰: `using`／`set` はテーブル名・列名としての `Ident` 位置
        // （`FROM`・投影・`ORDER BY` 等）で従来どおり使用できる。
        let tokens = tokenize("SELECT using FROM set").expect("tokenize should succeed");
        assert_eq!(
            tokens,
            vec![
                Token::Keyword(Keyword::Select),
                Token::Ident("using".to_string()),
                Token::Keyword(Keyword::From),
                Token::Ident("set".to_string()),
            ]
        );
    }

    #[test]
    fn keyword_matching_is_case_insensitive() {
        let tokens = tokenize("select * from docs limit 1").expect("tokenize should succeed");
        assert_eq!(tokens[0], Token::Keyword(Keyword::Select));
        assert_eq!(tokens[2], Token::Keyword(Keyword::From));
        assert_eq!(tokens[4], Token::Keyword(Keyword::Limit));
    }

    #[test]
    fn hint_is_a_context_dependent_ident_not_a_reserved_keyword() {
        // HINT ORDER(...) は LIMIT 直後の所定位置でのみ allowlist 側が文脈依存で
        // 認識する語であり、字句解析の時点では常に通常の識別子として扱う
        // （後方互換性: `hint` を列名・テーブル名として使う既存 SQL を拒否しない）。
        let tokens = tokenize("HINT ORDER(RLS)").expect("tokenize should succeed");
        assert_eq!(tokens[0], Token::Ident("HINT".to_string()));
        assert_eq!(tokens[1], Token::Keyword(Keyword::Order));

        let tokens = tokenize("hint order(rls)").expect("tokenize should succeed");
        assert_eq!(tokens[0], Token::Ident("hint".to_string()));
    }

    #[test]
    fn tokenizes_distance_operator() {
        let tokens = tokenize("embedding <=> 'x'").expect("tokenize should succeed");
        assert_eq!(
            tokens,
            vec![
                Token::Ident("embedding".to_string()),
                Token::DistanceOp(DistanceKind::Cosine),
                Token::StringLiteral("x".to_string()),
            ]
        );
    }

    #[test]
    fn string_literal_handles_escaped_quote() {
        let tokens = tokenize("'it''s'").expect("tokenize should succeed");
        assert_eq!(tokens, vec![Token::StringLiteral("it's".to_string())]);
    }

    #[test]
    fn rejects_unterminated_string_literal() {
        assert!(tokenize("'abc").is_err());
    }

    /// TABLE-25・Issue #2181: `#-` の字句化。`#--` は `#` と行コメントに分かれる。
    #[test]
    fn hash_minus_operator_lexes_with_comment_boundary() {
        use Token::*;
        assert_eq!(toks("a #- b"), vec![ident("a"), HashMinus, ident("b")]);
        assert_eq!(toks("a#-b"), vec![ident("a"), HashMinus, ident("b")]);
        assert_eq!(toks("a #-- b"), vec![ident("a"), Punct('#')]);
        assert_eq!(toks("a || b")[1], Concat);
        assert!(render_tokens(&toks("a #- b")).unwrap().contains("#-"));
    }

    /// `OPERATOR(pg_catalog.<op>)` は素の演算子と同じ 1 トークンになる。
    #[test]
    fn operator_construct_folds_into_bare_regex_tokens() {
        for op in ["~", "~*", "!~", "!~*"] {
            for form in [
                format!("a OPERATOR(pg_catalog.{op}) b"),
                format!("a operator /*x*/ ( PG_CATALOG . {op} -- y\n ) b"),
                format!("a OPERATOR(\"pg_catalog\".{op}) b"),
            ] {
                assert_eq!(toks(&form), toks(&format!("a {op} b")), "{form}");
            }
        }
    }

    /// 形が一致して受理しないものは固定文言で、形が一致しない `operator` は識別子のまま。
    // intentional: docs/design/regex-matcher.md
    #[test]
    fn operator_construct_rejects_or_leaves_identifiers() {
        for bad in [
            "OPERATOR(~)",
            "OPERATOR(public.~)",
            "OPERATOR(pg_catalog.=)",
            "OPERATOR(pg_catalog.~~)",
            "OPERATOR(a.pg_catalog.~)",
            "OPERATOR(\"PG_CATALOG\".~)",
        ] {
            assert_eq!(
                tokenize(bad).unwrap_err().message,
                UNSUPPORTED_OPERATOR_SYNTAX,
                "{bad}"
            );
        }
        for plain in [
            "operator",
            "operator ()",
            "operator (a, b)",
            "operator(a)",
            "operator(-1)",
            "\"operator\" (pg_catalog)",
        ] {
            assert_eq!(toks(plain).first(), Some(&ident("operator")), "{plain}");
        }
        // 閉じ括弧が無ければ畳まず、続く `.` が従来どおり字句エラーになる。
        assert!(tokenize("OPERATOR(pg_catalog.~").is_err());
    }

    #[test]
    fn operator_construct_respects_token_limit() {
        let head = "a ".repeat(MAX_TOKEN_COUNT);
        let err = tokenize(&format!("{head}OPERATOR(pg_catalog.~)")).unwrap_err();
        assert_eq!(err.message, "too many tokens");
    }

    /// 引用なしの `COLLATE` の直後だけ、既定の照合名を照合名トークンへ正規化する。
    #[test]
    fn default_collation_name_is_normalized_only_after_collate() {
        let folded = Token::QuotedCollationName("default".to_string());
        for name in [
            "pg_catalog.default",
            "PG_CATALOG.DEFAULT",
            "pg_catalog.\"default\"",
            "\"default\"",
        ] {
            let sql = format!("a COLLATE {name}");
            assert_eq!(toks(&sql).last(), Some(&folded), "{sql}");
            assert_eq!(toks(&sql).len(), 3, "{sql}");
        }
        for other in [
            "a COLLATE default",
            "a COLLATE \"DEFAULT\"",
            "a COLLATE pg_catalog.\"C\"",
            "a COLLATE pg_catalog.nosuch",
            "a \"collate\" \"default\"",
            "a pg_catalog.default",
        ] {
            assert!(
                !tokenize(other).is_ok_and(|t| t.contains(&folded)),
                "{other}"
            );
        }
    }

    /// SQL-55・Issue #1787: 正規表現マッチ演算子の字句化（最長一致・境界・描画の往復）。
    #[test]
    fn regex_match_operators_lex_with_longest_match() {
        use Token::*;
        let a = || ident("a");
        let b = || ident("b");
        assert_eq!(toks("a~b"), vec![a(), RegexMatch, b()]);
        assert_eq!(toks("a ~* b"), vec![a(), RegexMatchCi, b()]);
        assert_eq!(toks("a!~b"), vec![a(), RegexNotMatch, b()]);
        assert_eq!(toks("a !~* b"), vec![a(), RegexNotMatchCi, b()]);
        // `~` と `*` の間に空白があれば別トークン。
        assert_eq!(toks("a ~ *"), vec![a(), RegexMatch, Punct('*')]);
        // リテラル内は不変。
        assert_eq!(
            toks("'~' '!~*'"),
            vec![StringLiteral("~".into()), StringLiteral("!~*".into())]
        );
        // `!=` は従来どおり `<>` 相当、`!` 単独は拒否のまま。
        assert_eq!(toks("a != b"), vec![a(), Punct('<'), Punct('>'), b()]);
        assert!(tokenize("a ! b").is_err());
        assert!(tokenize("a !").is_err());
        // 描画→再字句化で同じトークン列に戻る。
        let t = toks("a ~ 'x' b ~* 'y' c !~ 'z' d !~* 'w'");
        assert_eq!(toks(&render_tokens(&t).unwrap()), t);
    }

    /// SQL-9・Issue #3258: `~~` 系は LIKE の語列へ字句段で写す（既存の正規表現演算子は不変）。
    #[test]
    fn like_operator_names_desugar_to_like_words() {
        use Token::*;
        assert_eq!(toks("a~~b"), toks("a LIKE b"));
        assert_eq!(toks("a ~~* b"), toks("a ILIKE b"));
        assert_eq!(toks("a!~~b"), toks("a NOT LIKE b"));
        assert_eq!(toks("a !~~* b"), toks("a NOT ILIKE b"));
        assert_eq!(toks("a ~~ ANY(b)"), toks("a LIKE ANY(b)"));
        // 不変: 空白を挟んだ `~ ~`・単独の正規表現演算子・`!=`・文字列リテラル内。
        assert_eq!(
            toks("a ~ ~ b"),
            vec![ident("a"), RegexMatch, RegexMatch, ident("b")]
        );
        assert_eq!(toks("a ~* b")[1], RegexMatchCi);
        assert_eq!(toks("a !~ b")[1], RegexNotMatch);
        assert_eq!(toks("a !~* b")[1], RegexNotMatchCi);
        assert_eq!(toks("'~~'"), vec![StringLiteral("~~".into())]);
        // 描画→再字句化で同じトークン列に戻る。
        let t = toks("a ~~ 'x' b !~~* 'y'");
        assert_eq!(toks(&render_tokens(&t).unwrap()), t);
    }

    /// Issue #3258: 2 トークンを積む `!~~` は上限を 1 個も超えない（fail-closed）。
    #[test]
    fn not_like_operator_respects_token_limit() {
        let base = "*".repeat(MAX_TOKEN_COUNT - 1);
        let err = tokenize(&format!("{base}!~~")).expect_err("over limit");
        assert_eq!(err.message, "too many tokens");
        let base = "*".repeat(MAX_TOKEN_COUNT - 2);
        assert_eq!(
            tokenize(&format!("{base}!~~")).expect("at limit").len(),
            MAX_TOKEN_COUNT
        );
    }

    /// TABLE-25・Issue #1598: jsonb 包含・存在演算子の字句化（最長一致・境界）。
    #[test]
    fn jsonb_containment_operators_lex_with_longest_match() {
        use Token::*;
        let a = || ident("a");
        let b = || ident("b");
        assert_eq!(toks("a @> b"), vec![a(), JsonContains, b()]);
        assert_eq!(toks("a<@b"), vec![a(), JsonContainedBy, b()]);
        assert_eq!(toks("a ? b"), vec![a(), JsonExists, b()]);
        assert_eq!(toks("a ?| b"), vec![a(), JsonExistsAny, b()]);
        assert_eq!(toks("a ?& b"), vec![a(), JsonExistsAll, b()]);
        // Issue #1603（TABLE-35）: `&&` は配列の重なり。単独の `&` は字句エラーのまま。
        assert_eq!(toks("a&&b"), vec![a(), ArrayOverlap, b()]);
        assert_eq!(toks("a && b"), vec![a(), ArrayOverlap, b()]);
        assert!(tokenize("a & b").is_err());
        assert_eq!(toks("a ?& b"), vec![a(), JsonExistsAll, b()]);
        // 既存の `<` 系の最長一致は不変。
        assert_eq!(toks("a <=> b")[1], DistanceOp(DistanceKind::Cosine));
        assert_eq!(toks("a <= b")[1], Le);
        assert_eq!(toks("a < b")[1], Punct('<'));
        // `?||` は `?|` の後に単独の `|`（未対応）で拒否される。
        assert!(tokenize("a ?|| b").is_err());
        // 単独の `@`・`&` は拒否のまま（`@@`・`@?` は受理される）。
        assert!(tokenize("a @ b").is_err());
        assert_eq!(toks("a @? b"), vec![a(), JsonPathExists, b()]);
        assert_eq!(toks("a@@b"), vec![a(), JsonPathMatch, b()]);
        // 最長一致の後に残る単独の `@` は従来どおり拒否する。
        assert!(tokenize("a @@@ b").is_err());
        assert!(tokenize("a & b").is_err());
    }

    /// SQL-42・Issue #1520: 多文字演算子の字句化（最長一致・境界）。
    #[test]
    fn multichar_operators_lex_as_single_tokens() {
        use Token::*;
        let a = || ident("a");
        let b = || ident("b");
        assert_eq!(toks("a -> b"), vec![a(), Arrow, b()]);
        assert_eq!(toks("a ->> b"), vec![a(), ArrowText, b()]);
        assert_eq!(toks("a #> b"), vec![a(), HashArrow, b()]);
        assert_eq!(toks("a #>> b"), vec![a(), HashArrowText, b()]);
        assert_eq!(toks("a::b"), vec![a(), TypeCast, b()]);
        assert_eq!(toks("a || b"), vec![a(), Concat, b()]);
        assert_eq!(toks("a->>b"), vec![a(), ArrowText, b()]);
        assert_eq!(toks("a->b"), vec![a(), Arrow, b()]);
        assert_eq!(toks("a#>>b"), vec![a(), HashArrowText, b()]);
        assert_eq!(toks("a#>b"), vec![a(), HashArrow, b()]);
        assert_eq!(toks("->>>"), vec![ArrowText, Punct('>')]);
        assert_eq!(toks("#>>>"), vec![HashArrowText, Punct('>')]);
        assert_eq!(toks("a<->b"), vec![a(), DistanceOp(DistanceKind::L2), b()]);
        assert_eq!(toks("a < -> b"), vec![a(), Punct('<'), Arrow, b()]);
        assert_eq!(
            toks("1::int"),
            vec![Number("1".into()), TypeCast, ident("int")]
        );
        assert_eq!(
            tokenize_with_params("$1::int").expect("tokenize"),
            vec![Param(1), TypeCast, ident("int")]
        );
    }

    /// SQL-42・Issue #1520: 空白・コメント・文字列・単独文字の境界は従来どおり。
    #[test]
    fn multichar_operator_boundaries_keep_legacy_behavior() {
        use Token::*;
        let a = || ident("a");
        let b = || ident("b");
        assert_eq!(toks("a - > b"), vec![a(), Punct('-'), Punct('>'), b()]);
        assert_eq!(toks("a - >b"), vec![a(), Punct('-'), Punct('>'), b()]);
        assert_eq!(toks("a - -> b"), vec![a(), Punct('-'), Arrow, b()]);
        assert_eq!(toks("a-->b"), vec![a()]);
        assert_eq!(toks("a /*->*/ b"), vec![a(), b()]);
        assert_eq!(toks("a->/*c*/>b"), vec![a(), Arrow, Punct('>'), b()]);
        for lit in ["a->b", "x||y", "::", "#>>"] {
            assert_eq!(toks(&format!("'{lit}'")), vec![StringLiteral(lit.into())]);
        }
        assert_eq!(toks("a # b"), vec![a(), Punct('#'), b()]);
        for bad in ["a | b", "a|||b"] {
            assert!(tokenize(bad).is_err(), "{bad} should be rejected");
        }
        // 単独 `:` は配列スライス専用の `Punct(':')`（TABLE-35・Issue #1602）。字句段では受理し、
        // 添字の外に現れた `:` は各パーサーが `42601` で拒否する（結合テストで固定）。
        assert_eq!(toks("a : b"), vec![a(), Punct(':'), b()]);
        assert_eq!(toks("a:::b"), vec![a(), TypeCast, Punct(':'), b()]);
    }

    /// SQL-42・Issue #1520: 新トークンの描画 → 再字句化で同一列に戻る（最小ケース）。
    #[test]
    fn render_tokens_round_trips_multichar_operators() {
        let sql = "a -> b ->> c #> d #>> e :: f || g - > h @? i @@ j";
        let tokens = tokenize(sql).expect("tokenize");
        let rendered = render_tokens(&tokens).expect("render");
        assert_eq!(tokenize(&rendered).expect("re-tokenize"), tokens);
    }

    /// SQL-42・Issue #1521: `%`・単独 `#` は `Punct` として字句化し、`#>`／`#>>` の
    /// 最長一致・コメント境界・リテラル内は従来どおり。
    #[test]
    fn percent_and_lone_hash_lex_as_punct() {
        use Token::*;
        let a = || ident("a");
        let b = || ident("b");
        assert_eq!(toks("a % b"), vec![a(), Punct('%'), b()]);
        assert_eq!(toks("a%b"), vec![a(), Punct('%'), b()]);
        assert_eq!(
            toks("5%2"),
            vec![Number("5".into()), Punct('%'), Number("2".into())]
        );
        assert_eq!(toks("%%"), vec![Punct('%'), Punct('%')]);
        assert_eq!(toks("#"), vec![Punct('#')]);
        assert_eq!(toks("# >"), vec![Punct('#'), Punct('>')]);
        assert_eq!(toks("#>"), vec![HashArrow]);
        assert_eq!(toks("#>>"), vec![HashArrowText]);
        assert_eq!(toks("a %-- x"), vec![a(), Punct('%')]);
        assert_eq!(toks("a % /* % */ b"), vec![a(), Punct('%'), b()]);
        for lit in ["%", "a%b", "#"] {
            assert_eq!(toks(&format!("'{lit}'")), vec![StringLiteral(lit.into())]);
        }
        assert_eq!(
            tokenize_with_params("$1 % 2").expect("tokenize"),
            vec![Param(1), Punct('%'), Number("2".into())]
        );
    }

    /// SQL-42・Issue #1521: `%`・`#` を含む列の描画 → 再字句化の往復。`#` + `>` の
    /// 2 Punct が `#>` に化けない（空白区切り）ことも固定する。
    #[test]
    fn render_tokens_round_trips_percent_and_hash() {
        for sql in [
            "a % b",
            "a%b",
            "a % - 1",
            "a # b",
            "# >",
            "#>",
            "#>>",
            "%%",
            "a % 'x%y'",
            "a % -- c\n b",
        ] {
            let tokens = tokenize(sql).expect("tokenize");
            let rendered = render_tokens(&tokens).expect("render");
            assert_eq!(tokenize(&rendered).expect("re-tokenize"), tokens, "{sql}");
        }
        let split = tokenize("# >").expect("tokenize");
        assert_eq!(split, vec![Token::Punct('#'), Token::Punct('>')]);
        assert_ne!(
            tokenize(&render_tokens(&split).expect("render")).expect("re-tokenize"),
            vec![Token::HashArrow]
        );
    }

    fn toks(sql: &str) -> Vec<Token> {
        tokenize(sql).expect("tokenize should succeed")
    }

    fn ident(s: &str) -> Token {
        Token::Ident(s.to_string())
    }

    #[test]
    fn skips_line_comment() {
        assert_eq!(
            toks("SELECT * FROM docs -- comment"),
            toks("SELECT * FROM docs")
        );
        assert_eq!(toks("SELECT -- c\n 1"), toks("SELECT 1"));
        assert_eq!(toks("SELECT -- c\r 1"), toks("SELECT 1"));
        assert_eq!(toks("-- only"), vec![]);
    }

    #[test]
    fn skips_nested_block_comment() {
        assert_eq!(
            toks("SELECT /* c */ * FROM docs"),
            toks("SELECT * FROM docs")
        );
        assert_eq!(toks("SELECT /* a /* b */ c */ 1"), toks("SELECT 1"));
        assert_eq!(toks("/* a ; b */"), vec![]);
    }

    #[test]
    fn rejects_unterminated_block_comment() {
        assert!(tokenize("SELECT /* c").is_err());
        assert!(tokenize("SELECT /* a /* b */ c").is_err());
        assert!(tokenize("/*/").is_err());
    }

    #[test]
    fn comment_detection_precedes_operator_tokens() {
        assert_eq!(toks("1--1"), vec![Token::Number("1".to_string())]);
        assert_eq!(toks("1 - -1").len(), 4);
        assert_eq!(
            toks("a */ b"),
            vec![ident("a"), Token::Punct('*'), Token::Punct('/'), ident("b")]
        );
    }

    #[test]
    fn comment_contents_are_ignored() {
        assert_eq!(toks("SELECT 1 -- ' \" $1"), toks("SELECT 1"));
        assert_eq!(
            tokenize_with_params("SELECT 1 -- $1").expect("ok"),
            toks("SELECT 1")
        );
        assert_eq!(toks("SELECT /* ' \" */ 1"), toks("SELECT 1"));
    }

    #[test]
    fn comment_markers_inside_string_literal_are_content() {
        assert_eq!(
            toks("'a -- b /* c'"),
            vec![Token::StringLiteral("a -- b /* c".to_string())]
        );
    }

    #[test]
    fn comments_do_not_count_toward_token_limit() {
        let base = "*".repeat(MAX_TOKEN_COUNT);
        assert!(tokenize(&format!("{base}/* c */")).is_ok());
        assert!(tokenize(&format!("{base}-- c")).is_ok());
    }

    /// 引用付き `NULL` は裸の `NULL`（`Ident`）と区別される専用トークンになる。
    #[test]
    fn quoted_null_is_distinct_from_bare_null() {
        assert_eq!(
            tokenize_marked("\"NULL\" \"null\" NULL").expect("tokenize"),
            vec![
                Token::QuotedNull("NULL".to_string()),
                Token::QuotedNull("null".to_string()),
                Token::Ident("NULL".to_string()),
            ]
        );
        // 既定の `tokenize` と降格は、値の位置だけ印を残し、名前の位置は `Ident` にする。
        let sql = "SELECT \"NULL\", NULL AS \"null\" FROM \"NULL\"";
        let want = vec![
            Token::Keyword(Keyword::Select),
            Token::QuotedNull("NULL".to_string()),
            Token::Punct(','),
            Token::Ident("NULL".to_string()),
            Token::Ident("AS".to_string()),
            Token::Ident("null".to_string()),
            Token::Keyword(Keyword::From),
            Token::Ident("NULL".to_string()),
        ];
        assert_eq!(tokenize(sql).expect("tokenize"), want);
        assert_eq!(
            demote_to_plain(tokenize_marked(sql).expect("tokenize")),
            want
        );
    }

    /// 引用付き `"DEFAULT"` は `VALUES` 要素の `DEFAULT` キーワード（`Ident`）と区別される
    /// 専用トークンになる（SQL-50・Issue #1730）。
    #[test]
    fn quoted_default_is_distinct_from_bare_default() {
        assert_eq!(
            tokenize_marked("\"DEFAULT\" default").expect("tokenize"),
            vec![
                Token::QuotedNull("DEFAULT".to_string()),
                Token::Ident("default".to_string()),
            ]
        );
        assert_eq!(
            demote_to_plain(tokenize_marked("\"DEFAULT\"").expect("tokenize")),
            vec![Token::Ident("DEFAULT".to_string())]
        );
    }

    #[test]
    fn accepts_plain_quoted_identifier() {
        assert_eq!(toks("SELECT * FROM \"docs\""), toks("SELECT * FROM docs"));
        assert_eq!(toks("\"Docs\""), vec![ident("Docs")]);
        assert_eq!(toks("\"_a1\""), vec![ident("_a1")]);
    }

    #[test]
    fn rejects_unsafe_quoted_identifiers() {
        for sql in [
            "\"\"",
            "\"a b\"",
            "\"a\"\"b\"",
            "\"\u{e9}\"",
            "\"1a\"",
            "\"select\"",
            "\"SELECT\"",
            "\"Limit\"",
            "\"abc",
            "\"a.b\"",
            "\"a;b\"",
            "\"a--\"",
        ] {
            assert!(tokenize(sql).is_err(), "should reject: {sql}");
        }
    }

    #[test]
    fn quoted_identifier_error_does_not_leak_content() {
        let err = tokenize("\"a b\"").expect_err("rejected");
        assert!(!err.message.contains('a'));
    }

    #[test]
    fn is_effectively_empty_cases() {
        assert!(is_effectively_empty(""));
        assert!(is_effectively_empty("  -- c"));
        assert!(is_effectively_empty("/* c */ -- d"));
        assert!(!is_effectively_empty("SELECT 1"));
        assert!(!is_effectively_empty("/* unterminated"));
        assert!(!is_effectively_empty("'x"));
    }

    #[test]
    fn rejects_dollar_parameter_placeholder() {
        assert!(tokenize("embedding <=> $1").is_err());
    }

    // --- tokenize_with_params（Issue #935・WIRE-12）---------------------------

    #[test]
    fn quoted_at_returns_positions_and_same_tokens() {
        let sql = "SELECT \"a\", b, \"c\" -- \"x\"";
        let (t, q) = tokenize_marked_quoted_at(sql).expect("lex");
        assert_eq!(t, tokenize_marked(sql).expect("lex"));
        assert_eq!(q, vec![1, 5]);
        let sql = "FETCH $1 \"c\"";
        let (t, q) = tokenize_with_params_quoted_at(sql).expect("lex");
        assert_eq!(t, tokenize_with_params(sql).expect("lex"));
        assert_eq!(q, vec![2]);
        let (_, q) = tokenize_marked_quoted_at("FETCH c").expect("lex");
        assert!(q.is_empty());
        assert!(tokenize_marked_quoted_at("FETCH $1 c").is_err());
    }

    #[test]
    fn tokenize_with_params_accepts_placeholder() {
        let tokens =
            tokenize_with_params("embedding <=> $1").expect("tokenize_with_params should succeed");
        assert_eq!(
            tokens,
            vec![
                Token::Ident("embedding".to_string()),
                Token::DistanceOp(DistanceKind::Cosine),
                Token::Param(1),
            ]
        );
    }

    #[test]
    fn tokenize_with_params_parses_max_and_saturates_beyond_u16_max() {
        let tokens = tokenize_with_params("$64").expect("tokenize should succeed");
        assert_eq!(tokens, vec![Token::Param(64)]);

        let tokens = tokenize_with_params("$65").expect("tokenize should succeed");
        assert_eq!(tokens, vec![Token::Param(65)]);

        // 桁数字が u16::MAX を超える巨大な入力でも panic せず飽和する
        // （オーバーフローを未定義動作にしない。coding-rust.md）。
        let huge = format!("${}", "9".repeat(30));
        let tokens = tokenize_with_params(&huge).expect("tokenize should saturate, not panic");
        assert_eq!(tokens, vec![Token::Param(u16::MAX)]);
    }

    #[test]
    fn tokenize_with_params_rejects_malformed_placeholders() {
        assert!(tokenize_with_params("$").is_err());
        assert!(tokenize_with_params("$$").is_err());
        assert!(tokenize_with_params("$a").is_err());
        assert!(tokenize_with_params("$0").is_err());
        assert!(tokenize_with_params("$01").is_err());
        assert!(tokenize_with_params("$1a").is_err());
    }

    #[test]
    fn tokenize_with_params_treats_dollar_digit_inside_string_literal_as_literal_text() {
        let tokens =
            tokenize_with_params("'$1'").expect("string literal content is not a placeholder");
        assert_eq!(tokens, vec![Token::StringLiteral("$1".to_string())]);
    }

    #[test]
    fn tokenize_without_params_still_rejects_dollar_even_via_shared_impl() {
        // `tokenize`（`allow_params = false`）は `tokenize_impl` 分割の前後で
        // 挙動が完全に不変であることを固定する（既存
        // `rejects_dollar_parameter_placeholder` の重複確認）。
        assert!(tokenize("$1").is_err());
    }

    #[test]
    fn accepts_lone_less_than_as_comparison_operator() {
        // TASK-79・SQL-9: 式述語の比較演算子として単独の `<` を受理するようになった
        // （旧 `rejects_lone_less_than` の置き換え。構文上その位置を受理するかどうかは
        // `allowlist::Parser` の管轄で、本テストは字句解析段階の受理のみを確認する）。
        let tokens = tokenize("a < b").expect("tokenize should succeed");
        assert_eq!(
            tokens,
            vec![
                Token::Ident("a".to_string()),
                Token::Punct('<'),
                Token::Ident("b".to_string()),
            ]
        );
    }

    #[test]
    fn tokenizes_arithmetic_and_comparison_operators() {
        // TASK-79・SQL-9: `+ - / > < >= <=` を式演算子として追加。`<=>`（距離演算子）
        // との最長一致・`*`（乗算と SELECT * の両方に使う既存トークン）を確認する。
        let tokens = tokenize("1.5 + 2 - 3 * 4 / 5 > 6 >= 7 < 8 <= 9 <=> 10")
            .expect("tokenize should succeed");
        assert_eq!(
            tokens,
            vec![
                Token::Number("1.5".to_string()),
                Token::Punct('+'),
                Token::Number("2".to_string()),
                Token::Punct('-'),
                Token::Number("3".to_string()),
                Token::Punct('*'),
                Token::Number("4".to_string()),
                Token::Punct('/'),
                Token::Number("5".to_string()),
                Token::Punct('>'),
                Token::Number("6".to_string()),
                Token::Ge,
                Token::Number("7".to_string()),
                Token::Punct('<'),
                Token::Number("8".to_string()),
                Token::Le,
                Token::Number("9".to_string()),
                Token::DistanceOp(DistanceKind::Cosine),
                Token::Number("10".to_string()),
            ]
        );
    }

    #[test]
    fn tokenizes_decimal_number_literal() {
        let tokens = tokenize("2.0").expect("tokenize should succeed");
        assert_eq!(tokens, vec![Token::Number("2.0".to_string())]);
    }

    #[test]
    fn accepts_trailing_dot_number_literal() {
        // TABLE-13〔検討中〕・TASK-197、Issue #885・D5: `NUMERIC` 列の受理文法
        // `[+-]?(digits)?(\.digits?)?` に合わせ、`1.` は整数部 `1` と小数部 0 桁の
        // 1 トークン `Number("1.")` として受理する。
        let tokens = tokenize("1. ").expect("tokenize should succeed");
        assert_eq!(tokens, vec![Token::Number("1.".to_string())]);
    }

    #[test]
    fn accepts_leading_dot_number_literal() {
        // 同上（D5）: `.5` は整数部 0 桁・小数部 `5` の 1 トークン
        // `Number(".5")` として受理する。
        let tokens = tokenize(".5").expect("tokenize should succeed");
        assert_eq!(tokens, vec![Token::Number(".5".to_string())]);
    }

    #[test]
    fn double_dot_number_literal_splits_into_two_number_tokens() {
        // `1..2` は字句解析エラーにはならない（`lex_number` は最初の `.` を
        // 消費した時点で走査を止めるため）。`Number("1.")` と `Number(".2")` の
        // 2 トークンに分かれ、複数の `.` を持つ単一の数値リテラルとしては
        // 構造的に組み立たない。VALUES リストの 1 要素は 1 リテラルのみを
        // 期待するため、この 2 トークン形は許可リスト（`sql::allowlist::Parser`）
        // 側で構文エラーとして拒否される（字句解析層の担当外）。
        let tokens = tokenize("1..2").expect("tokenize should succeed");
        assert_eq!(
            tokens,
            vec![
                Token::Number("1.".to_string()),
                Token::Number(".2".to_string())
            ]
        );
    }

    #[test]
    fn rejects_input_exceeding_max_len() {
        let huge = "a".repeat(MAX_INPUT_LEN + 1);
        assert!(tokenize(&huge).is_err());
    }

    #[test]
    fn accepts_exactly_max_token_count_without_trailing_whitespace() {
        let input = "*".repeat(MAX_TOKEN_COUNT);
        let tokens = tokenize(&input).expect("exactly MAX_TOKEN_COUNT tokens should be accepted");
        assert_eq!(tokens.len(), MAX_TOKEN_COUNT);
    }

    #[test]
    fn accepts_exactly_max_token_count_with_trailing_whitespace() {
        // 上限判定は空白の読み飛ばしより後に行うため、ちょうど MAX_TOKEN_COUNT 個の
        // トークンを生成する入力は末尾空白の有無に関係なく同じ結果になる。
        let input = format!("{} ", "*".repeat(MAX_TOKEN_COUNT));
        let tokens = tokenize(&input).expect("trailing whitespace must not affect the boundary");
        assert_eq!(tokens.len(), MAX_TOKEN_COUNT);
    }

    #[test]
    fn rejects_more_than_max_token_count() {
        let input = "*".repeat(MAX_TOKEN_COUNT + 1);
        assert!(tokenize(&input).is_err());
    }

    #[test]
    fn handles_multibyte_characters_in_string_literal_without_panicking() {
        let tokens = tokenize("'日本語データ'").expect("tokenize should succeed");
        assert_eq!(
            tokens,
            vec![Token::StringLiteral("日本語データ".to_string())]
        );
    }

    #[test]
    fn does_not_panic_on_truncated_utf8_like_input() {
        // 不正なバイト列を意図的に含む入力でも panic せず Err を返すことを確認する
        // （String は常に有効な UTF-8 のため、ここでは実用上あり得るケースとして
        // 閉じられない文字列リテラル中に非 ASCII 文字を混在させる形で検証する）。
        let input = "'\u{e9}\u{e9}";
        assert!(tokenize(input).is_err());
    }

    #[test]
    fn tokenize_reads_exponent_as_part_of_number() {
        // Issue #1187: 指数部（e/E・任意の符号・数字）を同じ数値トークンとして読む。
        for lit in ["1.5e3", "1E3", "2e-2", "3.e+4", ".5e1", "10e0"] {
            let tokens = tokenize(lit).expect("tokenize should succeed");
            assert_eq!(tokens, vec![Token::Number(lit.to_string())], "{lit}");
        }
        let tokens = tokenize("1.5e3, 2").expect("tokenize should succeed");
        assert_eq!(
            tokens,
            vec![
                Token::Number("1.5e3".to_string()),
                Token::Punct(','),
                Token::Number("2".to_string())
            ]
        );
    }

    #[test]
    fn tokenize_does_not_consume_incomplete_exponent() {
        // 指数部に数字が無い `1e`／`1e+` は指数部を消費せず、`e` は識別子として残る
        // （後段のパーサが構文エラーとして拒否する）。
        let tokens = tokenize("1e").expect("tokenize should succeed");
        assert_eq!(tokens.first(), Some(&Token::Number("1".to_string())));
        assert_eq!(tokens.len(), 2);
        let tokens = tokenize("1e+").expect("tokenize should succeed");
        assert_eq!(tokens.first(), Some(&Token::Number("1".to_string())));
        assert!(tokens.len() >= 2);
    }

    #[test]
    fn tokenize_reads_a_lone_colon_as_punct_for_array_slices() {
        // Issue #1602（TABLE-35）: 配列スライス `arr[lo:hi]` のため単独 `:` を `Punct(':')` にする。
        // `::` は従来どおり最長一致で `TypeCast`。
        let n = |s: &str| Token::Number(s.to_string());
        let id = |s: &str| Token::Ident(s.to_string());
        assert_eq!(
            tokenize("a[1:2]").expect("tokenize"),
            vec![
                id("a"),
                Token::Punct('['),
                n("1"),
                Token::Punct(':'),
                n("2"),
                Token::Punct(']')
            ]
        );
        assert_eq!(
            tokenize("a[:2]").expect("tokenize"),
            vec![
                id("a"),
                Token::Punct('['),
                Token::Punct(':'),
                n("2"),
                Token::Punct(']')
            ]
        );
        assert_eq!(
            tokenize("a[1::int]").expect("tokenize"),
            vec![
                id("a"),
                Token::Punct('['),
                n("1"),
                Token::TypeCast,
                id("int"),
                Token::Punct(']')
            ]
        );
        assert_eq!(
            tokenize("a[1:2::int]").expect("tokenize"),
            vec![
                id("a"),
                Token::Punct('['),
                n("1"),
                Token::Punct(':'),
                n("2"),
                Token::TypeCast,
                id("int"),
                Token::Punct(']')
            ]
        );
    }

    #[test]
    fn tokenize_reads_square_brackets_as_punct() {
        // Issue #1348: 配列型 `<型>[N]` の宣言用に `[`／`]` を `Punct` として字句化する。
        let tokens = tokenize("INTEGER[]").expect("tokenize should succeed");
        assert_eq!(
            tokens,
            vec![
                Token::Ident("INTEGER".to_string()),
                Token::Punct('['),
                Token::Punct(']')
            ]
        );
        let tokens = tokenize("TEXT[3]").expect("tokenize should succeed");
        assert_eq!(
            tokens,
            vec![
                Token::Ident("TEXT".to_string()),
                Token::Punct('['),
                Token::Number("3".to_string()),
                Token::Punct(']')
            ]
        );
    }

    /// Issue #1976（SQL-33 ポインタ）: `<->`・`<#>`・`<+>` が最長一致で種別付きの
    /// 1 トークンになること、および `<` 始まりの既存字句が変わらないこと。
    #[test]
    fn distance_operators_lex_with_kind_and_longest_match() {
        use Token::*;
        let a = || ident("a");
        let b = || ident("b");
        let l2 = DistanceOp(DistanceKind::L2);
        let ip = DistanceOp(DistanceKind::NegativeInnerProduct);
        let l1 = DistanceOp(DistanceKind::L1);
        let cos = DistanceOp(DistanceKind::Cosine);
        assert_eq!(toks("a <-> b"), vec![a(), l2.clone(), b()]);
        assert_eq!(toks("a<->b"), vec![a(), l2.clone(), b()]);
        assert_eq!(toks("a <#> b"), vec![a(), ip.clone(), b()]);
        assert_eq!(toks("a<+>b"), vec![a(), l1.clone(), b()]);
        assert_eq!(toks("a <=> b"), vec![a(), cos.clone(), b()]);
        // 距離トークンの後ろの余り `>` は別トークン（構文段で拒否される）。
        assert_eq!(toks("<->>"), vec![l2.clone(), Punct('>')]);
        assert_eq!(toks("<#>>"), vec![ip.clone(), Punct('>')]);
        assert_eq!(toks("<+>>"), vec![l1.clone(), Punct('>')]);
        // 文字列リテラル内は不変。
        assert_eq!(toks("'<->'"), vec![StringLiteral("<->".to_string())]);
    }

    /// Issue #1976: 3 文字目が `>` でない `<-`・`<#`・`<+` は `<` 単独と後続の既存分岐へ戻る。
    #[test]
    fn distance_operator_prefixes_fall_back_to_existing_tokens() {
        use Token::*;
        let a = || ident("a");
        let b = || ident("b");
        let n1 = || Number("1".to_string());
        assert_eq!(toks("a<-1"), vec![a(), Punct('<'), Punct('-'), n1()]);
        assert_eq!(toks("a < -1"), vec![a(), Punct('<'), Punct('-'), n1()]);
        assert_eq!(
            toks("a <- > b"),
            vec![a(), Punct('<'), Punct('-'), Punct('>'), b()]
        );
        // `<--` の後ろは行コメント。
        assert_eq!(toks("a <-- x"), vec![a(), Punct('<')]);
        assert_eq!(toks("a<#-b"), vec![a(), Punct('<'), HashMinus, b()]);
        assert_eq!(toks("a <#-- b"), vec![a(), Punct('<'), Punct('#')]);
        assert_eq!(toks("a<+b"), vec![a(), Punct('<'), Punct('+'), b()]);
        assert_eq!(toks("a<+1"), vec![a(), Punct('<'), Punct('+'), n1()]);
        assert_eq!(toks("a <# b"), vec![a(), Punct('<'), Punct('#'), b()]);
        // 既存の `<` 系は不変。
        assert_eq!(toks("a <= b")[1], Le);
        assert_eq!(toks("a <> b"), vec![a(), Punct('<'), Punct('>'), b()]);
        assert_eq!(toks("a <@ b")[1], JsonContainedBy);
        assert_eq!(toks("a < b")[1], Punct('<'));
    }

    /// Issue #1976: `render_tokens` → `tokenize` の往復で 4 種すべてが同じトークン列に戻る。
    #[test]
    fn distance_operators_round_trip_through_render_tokens() {
        let toks = |sql: &str| tokenize(sql).expect("tokenize should succeed");
        for sql in ["a <=> b", "a <-> b", "a <#> b", "a <+> b"] {
            let tokens = toks(sql);
            let rendered = render_tokens(&tokens).expect("render");
            assert_eq!(toks(&rendered), tokens, "round trip failed: {sql}");
        }
    }
}

#[cfg(test)]
mod quoted_bool_word_tests {
    use super::*;

    /// PR #2297 指摘: 旧版が未引用で保存した葉位置の `true`／`false` は列参照へ戻し、
    /// 値位置（`= true`）は戻さない。
    #[test]
    fn stored_view_body_restores_legacy_bare_bool_columns() {
        let kinds = |sql: &str| -> Vec<bool> {
            tokenize_stored_view_body(sql)
                .expect("tokenize")
                .iter()
                .filter(|t| matches!(t, Token::QuotedBoolWord(_) | Token::Ident(_)))
                .map(|t| matches!(t, Token::QuotedBoolWord(_)))
                .collect()
        };
        for word in ["true", "false", "TRUE"] {
            let toks = tokenize_stored_view_body(&format!("SELECT id FROM t WHERE {word}"))
                .expect("tokenize");
            assert!(
                matches!(toks.last(), Some(Token::QuotedBoolWord(_))),
                "{word}"
            );
        }
        // `flag = true` の `true` は値位置のため Ident のまま。
        assert!(!kinds("SELECT id FROM t WHERE flag = true")
            .iter()
            .any(|q| *q));
    }

    fn quoted_count(sql: &str) -> usize {
        tokenize(sql)
            .expect("tokenize")
            .iter()
            .filter(|t| matches!(t, Token::QuotedBoolWord(_)))
            .count()
    }

    /// Issue #1526・PR #2297: WHERE の葉位置以外の引用付き `"true"` は従来どおり `Ident`。
    #[test]
    fn quoted_bool_word_is_ident_outside_where_leaf() {
        assert_eq!(quoted_count("CREATE TABLE t (\"true\" BOOLEAN)"), 0);
        assert_eq!(quoted_count("SELECT \"true\" FROM t"), 0);
        assert_eq!(quoted_count("SELECT id FROM t WHERE \"true\" = true"), 0);
        assert_eq!(quoted_count("SELECT id FROM t WHERE f(\"true\")"), 0);
        assert_eq!(
            quoted_count("SELECT id FROM t WHERE a = 1 ORDER BY \"true\""),
            0
        );
        assert_eq!(quoted_count("SELECT id FROM t WHERE \"true\""), 1);
        assert_eq!(
            quoted_count("SELECT id FROM t WHERE a = 'x' AND (\"false\") OR x"),
            1
        );
        // CTE・サブクエリ本文末尾の述語葉は、閉じ括弧の外側が `SELECT` 等でも葉位置のまま。
        assert_eq!(
            quoted_count("WITH q AS (SELECT id FROM t WHERE \"true\") SELECT id FROM q LIMIT 10"),
            1
        );
        // 葉自身を包む括弧グループの外側が比較演算子なら値式。
        assert_eq!(quoted_count("SELECT id FROM t WHERE (\"true\") > 0"), 0);
    }

    /// マーカー付き本文は未引用語を昇格しない（新版の真偽リテラル）。マーカーなしは旧列述語。
    #[test]
    fn stored_body_marker_distinguishes_literal_from_legacy_column() {
        let body = "SELECT id FROM t WHERE false";
        let legacy = tokenize_stored_view_body(body).expect("tokenize");
        assert!(matches!(legacy.last(), Some(Token::QuotedBoolWord(_))));
        let marked = format!("{STORED_BODY_BOOL_LITERAL_MARKER}{body}");
        let new = tokenize_stored_view_body(&marked).expect("tokenize");
        assert!(matches!(new.last(), Some(Token::Ident(_))));
        assert!(stored_body_needs_bool_literal_marker(&new));
        assert!(!stored_body_needs_bool_literal_marker(
            &tokenize("SELECT id FROM t WHERE flag = true").expect("tokenize")
        ));
    }
    /// TABLE-27・Issue #1715: 二重引用符付きのちょうど `"$user"` だけが専用トークンになる。
    /// 他の `$` を含む引用識別子は従来どおり拒否し、パラメータ走査・引用の終端判定と干渉しない。
    #[test]
    fn quoted_dollar_user_token_is_exact_and_isolated() {
        assert_eq!(
            tokenize("SET search_path TO \"$user\", public").expect("tokenize"),
            vec![
                Token::Ident("SET".to_string()),
                Token::Ident("search_path".to_string()),
                Token::Ident("TO".to_string()),
                Token::QuotedDollarUser,
                Token::Punct(','),
                Token::Ident("public".to_string()),
            ]
        );
        for bad in ["\"$User\"", "\"$user1\"", "\"a$user\"", "\"$\"", "\"$1\""] {
            assert!(tokenize(bad).is_err(), "{bad}");
        }
        // `$n` のプレースホルダ走査は引用内の `$` に反応しない。
        let toks = tokenize_with_params("SELECT \"$user\" FROM t WHERE a = $1").expect("tokenize");
        assert!(toks.contains(&Token::QuotedDollarUser));
        assert!(toks.iter().any(|t| matches!(t, Token::Param(1))));
        // 往復表示。
        assert_eq!(
            render_tokens(&[Token::QuotedDollarUser]).as_deref(),
            Some("\"$user\"")
        );
    }

    /// TABLE-28・Issue #2190: ハイフンを含む二重引用符付きの照合名候補だけが専用トークンになる。
    /// 文字種（先頭は英字、以降は英数字・`_`・`-`）と長さ（63 バイト以下）を字句段で制限する。
    #[test]
    fn hyphenated_quoted_collation_name_token() {
        let toks = tokenize("COLLATE \"und-x-icu\"").expect("tokenize");
        assert_eq!(
            toks.last(),
            Some(&Token::QuotedCollationName("und-x-icu".to_string()))
        );
        // ハイフンなしの引用識別子は従来どおり `Ident`。
        assert_eq!(
            tokenize("\"C\"").expect("tokenize"),
            vec![Token::Ident("C".to_string())]
        );
        // 先頭が英字でない・不正な文字・長すぎる語は従来どおり拒否（fail-closed）。
        for bad in [
            "\"1a-b\"",
            "\"-ab\"",
            "\"ab-\"",
            "\"a--b\"",
            "\"a b-c\"",
            "\"a.b-c\"",
            "\"\u{e9}-x\"",
        ] {
            assert!(tokenize(bad).is_err(), "{bad}");
        }
        let long = format!("\"a-{}\"", "x".repeat(62));
        assert!(tokenize(&long).is_err(), "64 bytes must be rejected");
        let max = format!("\"a-{}\"", "x".repeat(61));
        assert!(tokenize(&max).is_ok(), "63 bytes is the limit");
        // 描画は引用付きで往復する。
        let rendered = render_tokens(&toks).expect("render");
        assert_eq!(tokenize(&rendered).expect("retokenize"), toks);
    }
}
/// Issue #2021（TABLE-48 ポインタ）: `<~>`・`<%>` の字句化と既存字句の不変性。
#[cfg(test)]
mod bit_distance_op_tests {
    use super::*;

    fn toks(sql: &str) -> Vec<Token> {
        tokenize(sql).expect("tokenize should succeed")
    }

    fn id(s: &str) -> Token {
        Token::Ident(s.to_string())
    }

    #[test]
    fn bit_distance_ops_are_single_tokens() {
        let ham = Token::BitDistanceOp(BitDistanceKind::Hamming);
        let jac = Token::BitDistanceOp(BitDistanceKind::Jaccard);
        assert_eq!(toks("a <~> b"), vec![id("a"), ham.clone(), id("b")]);
        assert_eq!(toks("a<~>b"), vec![id("a"), ham, id("b")]);
        assert_eq!(toks("a <%> b"), vec![id("a"), jac.clone(), id("b")]);
        assert_eq!(toks("a<%>b"), vec![id("a"), jac.clone(), id("b")]);
        assert_eq!(
            toks("5<%>3"),
            vec![Token::Number("5".into()), jac, Token::Number("3".into())]
        );
    }

    #[test]
    fn partial_matches_keep_legacy_tokens() {
        let p = Token::Punct;
        assert_eq!(
            toks("a <~ b"),
            vec![id("a"), p('<'), Token::RegexMatch, id("b")]
        );
        assert_eq!(
            toks("a<~*b"),
            vec![id("a"), p('<'), Token::RegexMatchCi, id("b")]
        );
        assert_eq!(toks("a <% b"), vec![id("a"), p('<'), p('%'), id("b")]);
        assert_eq!(toks("a % b"), vec![id("a"), p('%'), id("b")]);
        assert_eq!(toks("a%b"), vec![id("a"), p('%'), id("b")]);
        assert_eq!(toks("%%"), vec![p('%'), p('%')]);
        // `--` は行コメントとして読み飛ばす。
        assert_eq!(toks("a <%-- x"), vec![id("a"), p('<'), p('%')]);
        assert_eq!(toks("a <-> b")[1], Token::DistanceOp(DistanceKind::L2));
        assert_eq!(toks("a <=> b")[1], Token::DistanceOp(DistanceKind::Cosine));
        assert_eq!(toks("a <= b")[1], Token::Le);
        assert_eq!(toks("a <@ b")[1], Token::JsonContainedBy);
        assert_eq!(toks("a < b")[1], p('<'));
        assert_eq!(toks("a ~ 'x'")[1], Token::RegexMatch);
        assert_eq!(toks("a !~ 'x'")[1], Token::RegexNotMatch);
    }

    /// SEARCH-13・Issue #2119: `=>` は空白なしの `=` `>` だけを 1 トークンに融合する。
    #[test]
    fn named_arg_arrow_fuses_only_without_whitespace() {
        let id = |s: &str| Token::Ident(s.to_string());
        let n = |s: &str| Token::Number(s.to_string());
        assert_eq!(toks("a => 1"), vec![id("a"), Token::NamedArgArrow, n("1")]);
        assert_eq!(toks("a=>1"), vec![id("a"), Token::NamedArgArrow, n("1")]);
        assert_eq!(
            toks("a = > 1"),
            vec![id("a"), Token::Punct('='), Token::Punct('>'), n("1")]
        );
        assert_eq!(toks("a >= 1")[1], Token::Ge);
        assert_eq!(toks("a <= 1")[1], Token::Le);
        assert_eq!(toks("a <=> b")[1], Token::DistanceOp(DistanceKind::Cosine));
        assert_eq!(toks("a = 1")[1], Token::Punct('='));
        let tokens = toks("f(a => 1)");
        let rendered = render_tokens(&tokens).expect("render");
        assert_eq!(toks(&rendered), tokens);
    }

    #[test]
    fn render_round_trips_bit_distance_ops() {
        for sql in [
            "a <~> b", "a <%> b", "a < ~ b", "a < % b", "a <~ b", "a <% b",
        ] {
            let tokens = toks(sql);
            let rendered = render_tokens(&tokens).expect("render");
            assert_eq!(toks(&rendered), tokens, "{sql}");
        }
    }

    #[test]
    fn strip_one_trailing_semicolon_removes_only_one() {
        let one = tokenize("BEGIN;").unwrap();
        assert_eq!(strip_one_trailing_semicolon(&one).len(), one.len() - 1);
        let two = tokenize("BEGIN;;").unwrap();
        assert_eq!(strip_one_trailing_semicolon(&two).len(), two.len() - 1);
        assert_eq!(
            strip_one_trailing_semicolon(&two).last(),
            Some(&Token::Punct(';'))
        );
        let none = tokenize("BEGIN").unwrap();
        assert_eq!(strip_one_trailing_semicolon(&none).len(), none.len());
        assert!(strip_one_trailing_semicolon(&[]).is_empty());
        assert!(strip_one_trailing_semicolon(&[Token::Punct(';')]).is_empty());
    }
}
