//! 裸の `current_user` 等と日時の語（`current_date` 等）の位置の分類。
//! 引用付きの `"true"`・`"false"`・`"null"` を列参照として読む位置の判定（`sql::lexer`）にも使う。
//!
//! 字句解析の出口で 1 回だけ走り、値の位置にある語を [`Token::SessionValue`]・[`Token::TimeValue`] へ
//! 置き換える。引用付きの語と名前の位置の語は [`Token::Ident`] のまま残るので、名前を読む処理は意識しない。
//!
//! 誤りの向きは非対称にする。名前とみなすのは値が来られない位置だけで、迷う位置は値に倒す。
//! 値のトークンを読まない構文は拒否になり、同名の列の値を黙って返すことが無い。

use super::lexer::{Keyword, Token};
use super::udf_call::ValueFunctionKind;

/// セッションの識別情報を返す語。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SessionWord {
    CurrentUser,
    SessionUser,
    User,
    CurrentRole,
    CurrentCatalog,
}

impl SessionWord {
    pub(crate) const ALL: [Self; 5] = [
        Self::CurrentUser,
        Self::SessionUser,
        Self::User,
        Self::CurrentRole,
        Self::CurrentCatalog,
    ];

    /// 小文字の綴り（既定の列名と同じ）。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CurrentUser => "current_user",
            Self::SessionUser => "session_user",
            Self::User => "user",
            Self::CurrentRole => "current_role",
            Self::CurrentCatalog => "current_catalog",
        }
    }

    pub(crate) fn from_word(word: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|w| word.eq_ignore_ascii_case(w.as_str()))
    }
}

/// 値の位置で読まれない構文が返す固定文言（入力の値を含めない）。
pub(crate) const NOT_HERE: &str =
    "current_user and similar values are not supported in this context";

/// 分類の対象が文か式か。式の先頭の語は `start`・`comment` などでも名前なので、文の種類として読まない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Input {
    Statement,
    Expression,
    /// 先頭の `SELECT` を省いた問い合わせ（PL/pgSQL の `PERFORM` の後）。
    SelectList,
}

/// `candidates`（分類する裸の語、または引用付きの `"true"` 等の位置。昇順）のうち、値の位置にあるものを返す。
/// `quoted` は二重引用符付き識別子の位置（昇順）で、句の語として読まない。
pub(crate) fn value_positions(
    tokens: &[Token],
    candidates: &[usize],
    quoted: &[usize],
    input: Input,
) -> Vec<usize> {
    if candidates.is_empty() {
        return Vec::new();
    }
    Walker::new(Words { tokens, quoted }, candidates).run(input)
}

/// 値の位置の語を [`Token::SessionValue`]・[`Token::TimeValue`] に置き換える。
pub(crate) fn mark_values(
    tokens: &mut [Token],
    candidates: &[usize],
    quoted: &[usize],
    input: Input,
) {
    for i in value_positions(tokens, candidates, quoted, input) {
        let Some(slot) = tokens.get_mut(i) else {
            continue;
        };
        let Token::Ident(w) = slot else {
            continue;
        };
        *slot = match SessionWord::from_word(w) {
            Some(word) => Token::SessionValue(word),
            None => Token::TimeValue(std::mem::take(w)),
        };
    }
}

/// トークン列に値の位置の語があるか。
pub(crate) fn contains_value(tokens: &[Token]) -> bool {
    tokens.iter().any(|t| matches!(t, Token::SessionValue(_)))
}

/// 引用の有無を区別して語を読む窓。
struct Words<'a> {
    tokens: &'a [Token],
    quoted: &'a [usize],
}

impl<'a> Words<'a> {
    fn get(&self, i: usize) -> Option<&'a Token> {
        self.tokens.get(i)
    }

    /// 引用なしの語（この字句解析が予約語にしない語）。
    fn word(&self, i: usize) -> Option<&'a str> {
        match self.get(i) {
            Some(Token::Ident(w)) if self.quoted.binary_search(&i).is_err() => Some(w),
            _ => None,
        }
    }

    fn is(&self, i: usize, word: &str) -> bool {
        self.word(i).is_some_and(|w| w.eq_ignore_ascii_case(word))
    }

    fn any(&self, i: usize, words: &[&str]) -> bool {
        self.word(i)
            .is_some_and(|w| words.iter().any(|x| w.eq_ignore_ascii_case(x)))
    }

    /// `i` の直前の位置で [`Self::any`]。
    fn prev_any(&self, i: usize, words: &[&str]) -> bool {
        i.checked_sub(1).is_some_and(|p| self.any(p, words))
    }

    fn punct(&self, i: usize, c: char) -> bool {
        matches!(self.get(i), Some(Token::Punct(p)) if *p == c)
    }

    fn keyword(&self, i: usize, k: Keyword) -> bool {
        matches!(self.get(i), Some(Token::Keyword(x)) if *x == k)
    }

    fn is_name_token(&self, i: usize) -> bool {
        matches!(
            self.get(i),
            Some(Token::Ident(_) | Token::QuotedNull(_) | Token::QuotedBoolWord(_))
        )
    }

    /// `i` から `AS (`・`AS [NOT] MATERIALIZED (` が続くか（CTE 名・`WINDOW` の名前の直後）。
    fn as_paren_at(&self, i: usize) -> bool {
        if !self.is(i, "AS") {
            return false;
        }
        let mut j = i.saturating_add(1);
        if self.is(j, "NOT") {
            j = j.saturating_add(1);
        }
        if self.is(j, "MATERIALIZED") {
            j = j.saturating_add(1);
        }
        self.punct(j, '(')
    }

    /// `i` が `WITH [RECURSIVE] <名前> (`／`AS` の頭か（`with` という列名と区別する）。
    fn with_at(&self, i: usize) -> bool {
        if !self.is(i, "WITH") {
            return false;
        }
        let mut j = i.saturating_add(1);
        if self.is(j, "RECURSIVE") && self.is_name_token(j.saturating_add(1)) {
            j = j.saturating_add(1);
        }
        let after = j.saturating_add(1);
        self.is_name_token(j) && (self.punct(after, '(') || self.is(after, "AS"))
    }

    /// `i` が読み取りの問い合わせの頭か。
    fn select_at(&self, i: usize) -> bool {
        self.keyword(i, Keyword::Select)
            || self.with_at(i)
            || (self.is(i, "VALUES") && self.punct(i.saturating_add(1), '('))
    }

    /// `open` の `(` から対応する `)` までが、名前と `,` だけの並びか。
    fn is_name_list(&self, open: usize) -> bool {
        let mut i = open.saturating_add(1);
        loop {
            match self.get(i) {
                Some(Token::Punct(')')) => return true,
                Some(Token::Punct(',')) => {}
                _ if self.is_name_token(i) => {}
                _ => return false,
            }
            i = i.saturating_add(1);
        }
    }
}

/// `FROM` 等の直後の relation の読み進み。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    /// relation 名を待つ。
    Name,
    /// 別名が来てよい。
    Alias,
    /// 別名を読んだ直後（別名の列リストが来てよい）。
    Aliased,
    /// 項目を読み終えた（`ON` の式・後続の句）。
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// 式。語は値。
    Expr,
    /// 名前だけが並ぶ位置。
    Names,
    /// 定義文の中の式。`,` で名前へ戻る。
    DdlExpr,
    /// 問い合わせ・DML の頭を待つ。
    Start,
    /// `WITH` の CTE の並び。
    With,
    /// relation の並び。`column_list` は名前の直後の括弧が挿入先の列リストか。
    Relation { slot: Slot, column_list: bool },
    /// `SET` の代入の並び。`target` は代入先の位置か。
    Set { target: bool },
    /// `OVER (`・`WINDOW w AS (` の直後。先頭の語は窓の名前。
    WindowDef,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dml {
    None,
    Insert,
    Update,
    Delete,
    Merge,
}

/// 定義・制御文の種類。`Query` は問い合わせ・DML。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Query,
    /// 式を持たない文。
    Utility,
    /// 括弧の中だけが式の文（`CALL`・`EXECUTE`）。
    Call,
    Copy,
    Declare,
    Prepare,
    Table,
    View,
    Function,
    Policy,
    Index,
    Alter,
    OtherDdl,
}

#[derive(Debug, Clone, Copy)]
struct Frame {
    state: State,
    kind: Kind,
    dml: Dml,
    has_select: bool,
    /// この段で `WITH`・DML も頭になれるか。
    allow_dml: bool,
    /// `WINDOW` 句の中か。
    in_window: bool,
    /// `ON CONFLICT (...)` の名前だけの並びか。裸の `current_user` 等は式、ほかの語は列の名前として読む。
    conflict_target: bool,
    /// 代入の並びで `CASE WHEN` を読んだ後か。裸の `current_date` 等は、この後ろの代入先でも値の印を付ける
    /// （印は本文のハッシュに入るので、外すと以前の版で実行した文の再送が別の文になる）。
    after_when: bool,
}

impl Frame {
    fn new(state: State, kind: Kind) -> Self {
        Self {
            state,
            kind,
            dml: Dml::None,
            has_select: false,
            allow_dml: false,
            in_window: false,
            conflict_target: false,
            after_when: false,
        }
    }

    fn query(allow_dml: bool) -> Self {
        Self {
            allow_dml,
            ..Self::new(State::Start, Kind::Query)
        }
    }

    fn expr() -> Self {
        Self::new(State::Expr, Kind::Query)
    }

    fn names() -> Self {
        Self::new(State::Names, Kind::Utility)
    }
}

/// 直後に値が来ない語。続く語は必ず名前になる。
const NAME_INTRODUCERS: [&str; 14] = [
    "AS",
    "COLLATE",
    "CONSTRAINT",
    "OVER",
    "WINDOW",
    "RECURSIVE",
    "OVERRIDING",
    "OF",
    "INTO",
    "JOIN",
    "TABLE",
    "ONLY",
    "LATERAL",
    "REFERENCES",
];

/// 直後に被演算子を待つ語。続く `JOIN` は結合の語ではなく列名。
const OPERAND_WORDS: [&str; 14] = [
    "ON", "OR", "NOT", "IS", "LIKE", "ILIKE", "IN", "BETWEEN", "CASE", "WHEN", "THEN", "ELSE",
    "ESCAPE", "ALL",
];

/// relation の並びを終えるか、別名にならない語。
const RELATION_END_WORDS: [&str; 24] = [
    "ON",
    "USING",
    "SET",
    "WINDOW",
    "HAVING",
    "OFFSET",
    "FETCH",
    "FOR",
    "RETURNING",
    "VALUES",
    "DEFAULT",
    "UNION",
    "INTERSECT",
    "EXCEPT",
    "GROUP",
    "LEFT",
    "RIGHT",
    "INNER",
    "CROSS",
    "FULL",
    "NATURAL",
    "OVERRIDING",
    "WHEN",
    "TABLESAMPLE",
];

/// 式を持たない文の先頭の語。
const UTILITY_WORDS: [&str; 34] = [
    "GRANT",
    "REVOKE",
    "DROP",
    "SET",
    "RESET",
    "SHOW",
    "BEGIN",
    "START",
    "COMMIT",
    "ROLLBACK",
    "ABORT",
    "END",
    "SAVEPOINT",
    "RELEASE",
    "FETCH",
    "MOVE",
    "CLOSE",
    "TRUNCATE",
    "ANALYZE",
    "VACUUM",
    "REINDEX",
    "REFRESH",
    "LOCK",
    "COMMENT",
    "DISCARD",
    "LISTEN",
    "UNLISTEN",
    "NOTIFY",
    "DEALLOCATE",
    "CHECKPOINT",
    "CLUSTER",
    "REASSIGN",
    "SECURITY",
    "DO",
];

struct Walker<'a> {
    w: Words<'a>,
    candidates: &'a [usize],
    stack: Vec<Frame>,
    schema: bool,
    values: Vec<usize>,
}

impl<'a> Walker<'a> {
    fn new(w: Words<'a>, candidates: &'a [usize]) -> Self {
        Self {
            w,
            candidates,
            stack: Vec::new(),
            schema: false,
            values: Vec::new(),
        }
    }

    fn run(mut self, input: Input) -> Vec<usize> {
        let (mut i, root) = self.root(input);
        self.stack.push(root);
        let mut next = 0usize;
        // 前置部（`EXPLAIN (...)`）の裸の語は値に倒す。引用付きの語はオプションの名前と値で、`"true"` は
        // 文字列の `'true'` と同じ値になる。
        while let Some(&c) = self.candidates.get(next).filter(|c| **c < i) {
            if self.w.word(c).is_some() {
                self.values.push(c);
            }
            next = next.saturating_add(1);
        }
        let last = self.candidates.last().copied().unwrap_or(0);
        while i <= last {
            if self.candidates.get(next) == Some(&i) {
                next = next.saturating_add(1);
                if !self.is_name(i) {
                    self.values.push(i);
                }
            }
            self.advance(i);
            i = i.saturating_add(1);
        }
        self.values
    }

    /// 文の種類を決め、読み始める位置と最初の段を返す。
    fn root(&mut self, input: Input) -> (usize, Frame) {
        if input == Input::Expression {
            return (0, Frame::expr());
        }
        if input == Input::SelectList {
            return (
                0,
                Frame {
                    has_select: true,
                    ..Frame::expr()
                },
            );
        }
        let mut at = 0usize;
        if self.w.is(at, "EXPLAIN") {
            at = 1;
            while self.w.any(at, &["ANALYZE", "VERBOSE"]) {
                at = at.saturating_add(1);
            }
            if self.w.punct(at, '(') && !self.w.select_at(at.saturating_add(1)) {
                while self.w.get(at).is_some() && !self.w.punct(at, ')') {
                    at = at.saturating_add(1);
                }
                at = at.saturating_add(1);
            }
        }
        let is_dml = self
            .w
            .any(at, &["INSERT", "UPDATE", "DELETE", "MERGE", "TABLE"]);
        if self.w.select_at(at) || self.w.punct(at, '(') || is_dml {
            return (at, Frame::query(true));
        }
        if self.w.any(at, &["CREATE", "ALTER"]) {
            return (at, self.ddl_frame(at));
        }
        let kind = if self.w.any(at, &UTILITY_WORDS) {
            Kind::Utility
        } else if self.w.any(at, &["CALL", "EXECUTE"]) {
            Kind::Call
        } else if self.w.is(at, "COPY") {
            Kind::Copy
        } else if self.w.is(at, "DECLARE") {
            Kind::Declare
        } else if self.w.is(at, "PREPARE") {
            Kind::Prepare
        } else if self.w.get(at.saturating_add(1)).is_none() && self.w.is_name_token(at) {
            // 1 語だけの入力は、名前が引用なしで書けるかの確認に使われる。
            Kind::Utility
        } else {
            return (at, Frame::expr());
        };
        (at, Frame::new(State::Names, kind))
    }

    /// `at` の `CREATE`・`ALTER` から始まる定義文の段。
    fn ddl_frame(&mut self, at: usize) -> Frame {
        if self.w.is(at, "ALTER") {
            // `ALTER DEFAULT PRIVILEGES` の `DEFAULT` は式を導かない。
            let kind = if self.w.is(at.saturating_add(1), "DEFAULT") {
                Kind::Utility
            } else if self.w.is(at.saturating_add(1), "POLICY") {
                Kind::Policy
            } else {
                Kind::Alter
            };
            return Frame::new(State::Names, kind);
        }
        let mut j = at.saturating_add(1);
        while self.w.any(
            j,
            &[
                "OR",
                "REPLACE",
                "TEMP",
                "TEMPORARY",
                "LOCAL",
                "GLOBAL",
                "UNLOGGED",
                "UNIQUE",
                "MATERIALIZED",
                "RECURSIVE",
            ],
        ) {
            j = j.saturating_add(1);
        }
        let kind = match self.w.word(j).map(str::to_ascii_uppercase).as_deref() {
            Some("TABLE") => Kind::Table,
            Some("VIEW") => Kind::View,
            Some("FUNCTION" | "PROCEDURE") => Kind::Function,
            Some("POLICY") => Kind::Policy,
            Some("INDEX") => Kind::Index,
            Some("SCHEMA") => {
                self.schema = true;
                Kind::OtherDdl
            }
            _ => Kind::OtherDdl,
        };
        Frame::new(State::Names, kind)
    }

    fn frame(&self) -> Frame {
        self.stack.last().copied().unwrap_or_else(Frame::expr)
    }

    fn set_state(&mut self, state: State) {
        if let Some(f) = self.stack.last_mut() {
            f.state = state;
        }
    }

    /// `i` の語が `(<数値>)` で精度を取る形か。
    fn precision_at(&self, i: usize) -> bool {
        let takes_precision = self.w.word(i).is_some_and(|w| {
            ValueFunctionKind::from_keyword(&w.to_ascii_lowercase())
                .is_some_and(ValueFunctionKind::accepts_precision)
        });
        takes_precision
            && matches!(self.w.get(i.saturating_add(2)), Some(Token::Number(_)))
            && self.w.punct(i.saturating_add(3), ')')
    }

    /// 位置 `i` の候補の語が名前か。
    fn is_name(&self, i: usize) -> bool {
        let next = i.saturating_add(1);
        // `USING OPERATION_ID <値>`。引用付きの `"null"` を、指定なしを表す裸の `NULL` と区別する。
        if self.w.word(i).is_none()
            && self.w.prev_any(i, &["OPERATION_ID"])
            && i.checked_sub(2).is_some_and(|p| self.w.is(p, "USING"))
        {
            return false;
        }
        let f = self.frame();
        if self.expects_reserved_word(i, f) {
            return false;
        }
        // 関数呼び出しの名前。精度を取る日時の語の `(<数値>)` は値。
        if (self.w.punct(next, '(') && !self.precision_at(i)) || self.w.as_paren_at(next) {
            // 式の中の引用付きの `"array"(...)` は、裸で書くと値の構文になるので引用の印を残す。
            let reads_as_value = matches!(
                f.state,
                State::Expr | State::DdlExpr | State::Set { target: false }
            ) && self.w.punct(next, '(')
                && matches!(self.w.get(i), Some(Token::QuotedNull(_)))
                && !self.w.prev_any(i, &NAME_INTRODUCERS);
            return !reads_as_value;
        }
        if i == 0 {
            return f.state == State::Names;
        }
        let body_as = f.kind == Kind::Function && f.state == State::Expr;
        if matches!(
            i.checked_sub(1).and_then(|p| self.w.get(p)),
            Some(Token::TypeCast)
        ) || (!body_as && self.w.prev_any(i, &NAME_INTRODUCERS))
        {
            return true;
        }
        let bare_time_word = || {
            self.w
                .word(i)
                .is_some_and(|w| SessionWord::from_word(w).is_none())
        };
        match f.state {
            State::Names | State::Set { target: true } if f.after_when && bare_time_word() => false,
            // 裸の `current_user`・`current_date` 等は式で、引用付きの語は列の名前になる。
            State::Expr if f.conflict_target => self.w.word(i).is_none(),
            State::Expr | State::DdlExpr | State::Start => false,
            // 名前は CTE の名前と、`SEARCH`・`CYCLE` 句の列の名前だけ。`CYCLE` 句の `TO <定数> DEFAULT <定数>` は、
            // 定数も `DEFAULT` も名前ではない。
            State::With => {
                self.w
                    .prev_any(i, &["WITH", "RECURSIVE", "CYCLE", "SET", "USING"])
                    || i.checked_sub(1)
                        .is_some_and(|p| self.w.punct(p, ',') || self.w.keyword(p, Keyword::By))
            }
            State::Names | State::WindowDef => true,
            State::Relation { slot, .. } => matches!(slot, Slot::Name | Slot::Alias),
            State::Set { target } => target,
        }
    }

    /// 引用付きの語が、名前ではなく予約語だけを受ける位置にあるか。印を外すと、解析器が裸の `DEFAULT`・`NULL`・
    /// `TRUE` と区別できず、別の文として実行する。隣の語だけで名前でないと決まる位置に限る。
    fn expects_reserved_word(&self, i: usize, f: Frame) -> bool {
        let Some(p) = i.checked_sub(1).filter(|_| self.w.word(i).is_none()) else {
            return false;
        };
        // `INSERT INTO t "default" VALUES`。`INSERT` の別名は `AS` を省けない。
        if let State::Relation {
            slot: Slot::Alias,
            column_list: true,
        } = f.state
        {
            return !self.w.is(p, "AS");
        }
        if f.state != State::Names {
            return false;
        }
        let before = |n: usize, word: &str| p.checked_sub(n).is_some_and(|j| self.w.is(j, word));
        // `NOT NULL`、`ON DELETE SET NULL`・`ALTER COLUMN c SET DEFAULT`、`PASSWORD NULL`。
        self.w.any(p, &["NOT", "PASSWORD"])
            || (p > 0 && self.w.is(p, "SET"))
            // `ALTER [COLUMN] c DROP DEFAULT`。`ALTER TABLE t DROP "default"` は列の名前。
            || (self.w.is(p, "DROP")
                && (before(2, "ALTER") || (before(2, "COLUMN") && before(3, "ALTER"))))
            || (self.w.keyword(p, Keyword::By) && before(1, "GENERATED"))
            // `GRANT r TO s WITH ADMIN TRUE`。
            || (self.w.is(0, "GRANT")
                && self.w.any(p, &["ADMIN", "INHERIT"])
                && (before(1, "WITH")
                    || p.checked_sub(1).is_some_and(|j| self.w.punct(j, ','))))
            // `ALTER DEFAULT PRIVILEGES`。
            || (p == 0 && self.w.is(p, "ALTER"))
            // `COPY t FROM STDIN NULL 'x'`。括弧の中のオプションの名前は引用できる。
            || (f.kind == Kind::Copy
                && self.stack.len() == 1
                && (self.w.is(i.saturating_add(1), "AS")
                    || matches!(
                        self.w.get(i.saturating_add(1)),
                        Some(Token::StringLiteral(_))
                    )))
    }

    fn advance(&mut self, i: usize) {
        match self.w.get(i) {
            Some(Token::Punct('(')) => self.open(i),
            Some(Token::Punct('[')) => {
                let frame = match self.frame().state {
                    State::Names => Frame::names(),
                    _ => Frame::expr(),
                };
                self.stack.push(frame);
            }
            Some(Token::Punct(')' | ']')) => self.close(),
            Some(Token::Punct(',')) => self.comma(),
            Some(Token::Punct(';')) => self.semicolon(),
            _ if self.frame().kind == Kind::Query => self.query_token(i),
            _ => self.ddl_token(i),
        }
    }

    fn close(&mut self) {
        if self.stack.len() > 1 {
            self.stack.pop();
        }
        if let State::Relation { slot, column_list } = self.frame().state {
            let slot = match slot {
                Slot::Name | Slot::Alias => Slot::Alias,
                Slot::Aliased | Slot::Done => Slot::Done,
            };
            self.set_state(State::Relation { slot, column_list });
        }
    }

    fn comma(&mut self) {
        let f = self.frame();
        match f.state {
            State::Relation {
                column_list: false, ..
            } => self.set_state(State::Relation {
                slot: Slot::Name,
                column_list: false,
            }),
            State::Set { .. } => self.set_state(State::Set { target: true }),
            State::DdlExpr => self.set_state(State::Names),
            _ => {}
        }
    }

    /// `BEGIN ATOMIC` の本体は `;` ごとに文が始まる。
    fn semicolon(&mut self) {
        let f = self.frame();
        if self.stack.len() == 1 && f.kind == Kind::Query && f.allow_dml {
            if let Some(root) = self.stack.last_mut() {
                *root = Frame::query(true);
            }
        }
    }

    fn open(&mut self, i: usize) {
        let inner = i.saturating_add(1);
        let f = self.frame();
        let frame = if f.kind == Kind::Query {
            self.open_in_query(i, inner, f)
        } else {
            self.open_in_ddl(i, inner, f)
        };
        self.stack.push(frame);
    }

    fn open_in_query(&mut self, i: usize, inner: usize, f: Frame) -> Frame {
        if f.state == State::With {
            return if self.w.prev_any(i, &["AS", "MATERIALIZED"]) {
                Frame::query(true)
            } else {
                Frame::names()
            };
        }
        if self.w.select_at(inner) {
            return Frame::query(false);
        }
        let listed = |w: &Words<'_>| {
            if w.is_name_list(i) {
                Frame::names()
            } else {
                Frame::expr()
            }
        };
        match f.state {
            State::Start => {
                self.set_state(State::Expr);
                Frame::query(false)
            }
            State::Relation {
                slot: Slot::Name, ..
            } => Frame::new(
                State::Relation {
                    slot: Slot::Name,
                    column_list: false,
                },
                Kind::Query,
            ),
            State::Relation {
                slot: Slot::Alias, ..
            } if self.w.prev_any(i, &["AS"]) => Frame::names(),
            State::Relation {
                slot: Slot::Alias,
                column_list: true,
            }
            | State::Relation {
                slot: Slot::Aliased,
                ..
            } => listed(&self.w),
            State::Relation { .. } if self.w.prev_any(i, &["USING"]) => listed(&self.w),
            State::Set { target: true } => Frame {
                after_when: f.after_when,
                ..listed(&self.w)
            },
            _ if f.dml == Dml::Merge && self.w.prev_any(i, &["INSERT"]) => listed(&self.w),
            _ if f.dml == Dml::Insert && self.w.prev_any(i, &["CONFLICT"]) => Frame {
                conflict_target: self.w.is_name_list(i),
                ..Frame::expr()
            },
            _ if self.w.prev_any(i, &["OVER"]) || (f.in_window && self.w.prev_any(i, &["AS"])) => {
                Frame::new(State::WindowDef, Kind::Query)
            }
            _ => Frame::expr(),
        }
    }

    fn open_in_ddl(&self, i: usize, inner: usize, f: Frame) -> Frame {
        if f.kind == Kind::Utility {
            return Frame::names();
        }
        let depth_zero = self.stack.len() == 1;
        let is_expr = f.state != State::Names
            || f.kind == Kind::Call
            || self.w.select_at(inner)
            || self
                .w
                .prev_any(i, &["CHECK", "WHEN", "IN", "TO", "RANGE", "LIST", "HASH"])
            || i.checked_sub(1)
                .is_some_and(|p| self.w.keyword(p, Keyword::From))
            || (self.w.prev_any(i, &["AS"]) && matches!(f.kind, Kind::Table | Kind::Alter))
            || (self.w.prev_any(i, &["USING"]) && f.kind == Kind::Policy)
            || (f.kind == Kind::Index && depth_zero && !self.w.prev_any(i, &["WITH"]))
            || (f.kind == Kind::Copy && i == 1);
        if is_expr {
            if self.w.select_at(inner) || (f.kind == Kind::Copy && i == 1) {
                return Frame::query(f.kind == Kind::Copy);
            }
            return Frame::expr();
        }
        Frame::new(State::Names, f.kind)
    }

    /// 問い合わせ・DML の頭の語を読む。頭でなければ偽。
    fn start_token(&mut self, i: usize) -> bool {
        let allow_dml = self.frame().allow_dml;
        let relation = |column_list| State::Relation {
            slot: Slot::Name,
            column_list,
        };
        let (state, dml) = if self.w.keyword(i, Keyword::Select) {
            (State::Expr, Dml::None)
        } else if self.w.with_at(i) {
            (State::With, Dml::None)
        } else if self.w.is(i, "VALUES") {
            (State::Expr, Dml::None)
        } else if !allow_dml {
            return false;
        } else if self.w.is(i, "TABLE") {
            (relation(false), Dml::None)
        } else if self.w.is(i, "INSERT") {
            (State::Expr, Dml::Insert)
        } else if self.w.is(i, "MERGE") {
            (State::Expr, Dml::Merge)
        } else if self.w.is(i, "DELETE") {
            (State::Expr, Dml::Delete)
        } else if self.w.is(i, "UPDATE") {
            (relation(false), Dml::Update)
        } else {
            return false;
        };
        if let Some(f) = self.stack.last_mut() {
            f.state = state;
            f.dml = dml;
            f.has_select = self.w.keyword(i, Keyword::Select);
        }
        true
    }

    fn query_token(&mut self, i: usize) {
        let f = self.frame();
        if f.state == State::Start {
            if !self.start_token(i) {
                self.set_state(State::Expr);
            }
            return;
        }
        if f.state == State::With {
            self.with_token(i);
            return;
        }
        if self.schema && self.stack.len() == 1 && self.schema_element(i) {
            return;
        }
        match self.w.get(i) {
            Some(Token::Keyword(k)) => self.query_keyword(i, *k, f),
            _ => self.query_word(i, f),
        }
    }

    /// CTE の並びの後の、主文の頭を探す（CTE 名の位置にある同じ綴りは除く）。
    fn with_token(&mut self, i: usize) {
        let at_cte_name = i.checked_sub(1).is_some_and(|p| self.w.punct(p, ','))
            || self.w.prev_any(i, &["WITH", "RECURSIVE"]);
        let heads = ["INSERT", "UPDATE", "DELETE", "MERGE", "VALUES", "TABLE"];
        if self.w.keyword(i, Keyword::Select) || (!at_cte_name && self.w.any(i, &heads)) {
            self.start_token(i);
        }
    }

    fn query_keyword(&mut self, i: usize, keyword: Keyword, f: Frame) {
        match keyword {
            Keyword::Select => {
                if let Some(top) = self.stack.last_mut() {
                    top.state = State::Expr;
                    top.has_select = true;
                    top.in_window = false;
                }
            }
            Keyword::From => {
                let distinct_from = self.w.prev_any(i, &["DISTINCT"])
                    && i.checked_sub(2)
                        .is_some_and(|p| self.w.any(p, &["IS", "NOT"]));
                // 自分の `SELECT` を持たない括弧の `FROM`（`EXTRACT`・`SUBSTRING`・`TRIM`）は式を導く。
                let is_clause = f.has_select || matches!(f.dml, Dml::Delete | Dml::Update);
                if is_clause && !distinct_from {
                    self.set_state(State::Relation {
                        slot: Slot::Name,
                        column_list: false,
                    });
                }
            }
            Keyword::Where | Keyword::Limit | Keyword::By => self.set_state(State::Expr),
            Keyword::And | Keyword::Order => self.consume(f),
        }
    }

    fn query_word(&mut self, i: usize, f: Frame) {
        if self.w.is(i, "SET") && self.w.prev_any(i, &["UPDATE"]) && i > 1 {
            self.set_state(State::Set { target: true });
            if let Some(f) = self.stack.last_mut() {
                f.after_when = false;
            }
            return;
        }
        if self.w.is(i, "INTO") && self.w.prev_any(i, &["INSERT", "MERGE"]) {
            self.set_state(State::Relation {
                slot: Slot::Name,
                column_list: f.dml == Dml::Insert,
            });
            return;
        }
        if self.w.is(i, "WINDOW")
            && self.w.as_paren_at(i.saturating_add(2))
            && !matches!(
                f.state,
                State::Relation {
                    slot: Slot::Name,
                    ..
                }
            )
        {
            if let Some(top) = self.stack.last_mut() {
                top.in_window = true;
                top.state = State::Expr;
            }
            return;
        }
        if let State::Relation { slot, column_list } = f.state {
            self.relation_word(i, slot, column_list, f.dml);
            return;
        }
        // `WHEN` が代入の並びを終えるのは `MERGE` の次の動作だけ。`CASE WHEN` の後の `,` には代入先が続く。
        let next_action = f.dml == Dml::Merge
            && self.w.is(i, "WHEN")
            && (self.w.is(i.saturating_add(1), "MATCHED")
                || (self.w.is(i.saturating_add(1), "NOT")
                    && self.w.is(i.saturating_add(2), "MATCHED")));
        if matches!(f.state, State::Set { .. }) && (self.w.is(i, "RETURNING") || next_action) {
            self.set_state(State::Expr);
            return;
        }
        if matches!(f.state, State::Set { .. }) && self.w.is(i, "WHEN") {
            if let Some(f) = self.stack.last_mut() {
                f.after_when = true;
            }
        }
        self.consume(f);
    }

    /// 語でないトークン・句を変えない語を読んだ後の状態。
    fn consume(&mut self, f: Frame) {
        match f.state {
            State::Set { .. } => self.set_state(State::Set { target: false }),
            State::WindowDef => self.set_state(State::Expr),
            State::Relation { column_list, .. } => self.set_state(State::Relation {
                slot: Slot::Done,
                column_list,
            }),
            _ => {}
        }
    }

    fn relation_word(&mut self, i: usize, slot: Slot, column_list: bool, dml: Dml) {
        let name = State::Relation {
            slot: Slot::Name,
            column_list: false,
        };
        let is_name_token =
            self.w.is_name_token(i) || matches!(self.w.get(i), Some(Token::QualifiedIdent { .. }));
        let state = if slot == Slot::Name {
            if self.w.any(i, &["ONLY", "LATERAL"]) {
                return;
            }
            let slot = if is_name_token {
                Slot::Alias
            } else {
                Slot::Done
            };
            State::Relation { slot, column_list }
        } else if self.w.is(i, "JOIN") && !self.w.prev_any(i, &OPERAND_WORDS) {
            name
        } else if self.w.is(i, "SET") && dml == Dml::Update {
            State::Set { target: true }
        } else if self.w.any(i, &["RETURNING", "VALUES"]) {
            State::Expr
        } else if self.w.is(i, "USING")
            && matches!(dml, Dml::Delete | Dml::Merge)
            && !(self.w.punct(i.saturating_add(1), '(') && self.w.is_name_list(i.saturating_add(1)))
        {
            name
        } else if self.w.is(i, "AS") && slot == Slot::Alias {
            return;
        } else {
            let slot =
                if slot == Slot::Alias && is_name_token && !self.w.any(i, &RELATION_END_WORDS) {
                    Slot::Aliased
                } else {
                    Slot::Done
                };
            State::Relation { slot, column_list }
        };
        self.set_state(state);
    }

    /// `CREATE SCHEMA` の要素の頭なら、その定義文の段から読み直す。
    fn schema_element(&mut self, i: usize) -> bool {
        let next = i.saturating_add(1);
        let frame = if self.w.is(i, "CREATE")
            && self.w.any(
                next,
                &[
                    "TABLE",
                    "VIEW",
                    "INDEX",
                    "UNIQUE",
                    "SEQUENCE",
                    "TRIGGER",
                    "OR",
                    "TEMP",
                    "TEMPORARY",
                ],
            ) {
            self.ddl_frame(i)
        } else if self.w.is(i, "GRANT") && i > 0 && !self.w.punct(next, ',') {
            Frame::new(State::Names, Kind::Utility)
        } else {
            return false;
        };
        if let Some(root) = self.stack.last_mut() {
            *root = frame;
        }
        true
    }

    fn ddl_token(&mut self, i: usize) {
        let f = self.frame();
        let depth_zero = self.stack.len() == 1;
        if self.schema && depth_zero && i > 0 && self.schema_element(i) {
            return;
        }
        if f.kind == Kind::Utility {
            return;
        }
        if self.w.keyword(i, Keyword::Where) {
            self.set_state(State::DdlExpr);
            return;
        }
        let starts_query = depth_zero
            && match f.kind {
                Kind::Table | Kind::View | Kind::Prepare => self.w.is(i, "AS"),
                Kind::Declare => self.w.is(i, "FOR"),
                Kind::Function => self.w.is(i, "ATOMIC") && self.w.prev_any(i, &["BEGIN"]),
                _ => false,
            };
        if starts_query {
            if let Some(root) = self.stack.last_mut() {
                *root = Frame::query(true);
            }
            return;
        }
        // `DEFAULT` の式の後に続く列制約。名前が続く形だけを制約とみなす（式の中の同名の列と区別する）。
        let starts_constraint = f.state == State::DdlExpr
            && matches!(f.kind, Kind::Table | Kind::Alter)
            && self.w.any(i, &["REFERENCES", "CONSTRAINT"])
            && (self.w.is_name_token(i.saturating_add(1))
                || matches!(
                    self.w.get(i.saturating_add(1)),
                    Some(Token::QualifiedIdent { .. })
                ));
        if starts_constraint {
            self.set_state(State::Names);
            return;
        }
        let state = if self.w.is(i, "DEFAULT")
            || (f.kind == Kind::Alter
                && depth_zero
                && self.w.is(i, "USING")
                && !self.w.is(i.saturating_add(1), "INDEX"))
        {
            State::DdlExpr
        } else if f.kind == Kind::Function
            && depth_zero
            && f.state == State::Names
            && self.w.any(i, &["AS", "RETURN"])
        {
            State::Expr
        } else {
            return;
        };
        self.set_state(state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::lexer::tokenize;

    /// `sql` の裸の `user` を順に、値なら `V`、名前なら `N` で並べる。
    fn classify(sql: &str) -> String {
        tokenize(sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
            .iter()
            .filter_map(|t| match t {
                Token::SessionValue(_) => Some('V'),
                Token::Ident(w) if w.eq_ignore_ascii_case("user") => Some('N'),
                _ => None,
            })
            .collect()
    }

    fn check(cases: &[(&str, &str)]) {
        for (sql, want) in cases {
            for word in SessionWord::ALL {
                let text = sql.replace("user", word.as_str());
                let got: String = tokenize(&text)
                    .unwrap_or_else(|e| panic!("{text}: {e:?}"))
                    .iter()
                    .filter_map(|t| match t {
                        Token::SessionValue(w) if *w == word => Some('V'),
                        Token::Ident(w) if w == word.as_str() => Some('N'),
                        _ => None,
                    })
                    .collect();
                assert_eq!(got, *want, "{text}");
            }
            // 引用付きの `"true"` 等も同じ位置で値になる（`"user"` を含む文は二重の引用になるので除く）。
            if sql.contains("\"user\"") {
                continue;
            }
            // `ON CONFLICT` の対象だけは、裸の語が式で、引用付きの語は列の名前になる。
            let want = if sql.contains("ON CONFLICT (user") {
                want.replacen('V', "N", 1)
            } else {
                want.to_string()
            };
            for word in ["true", "false", "null"] {
                // `ON true` のように裸の同じ語も含む文は、引用付きの語だけを数えられないので除く。
                if sql.contains(word) {
                    continue;
                }
                let text = sql.replace("user", &format!("\"{word}\""));
                // 修飾名の片側だけを引用する形は受理しない字句なので除く。
                let Ok(tokens) = tokenize(&text) else {
                    continue;
                };
                let got: String = tokens
                    .iter()
                    .filter_map(|t| match t {
                        Token::QuotedNull(w) if w == word => Some('V'),
                        // 述語葉の印は値の位置にだけ付く（付く位置は `leaf_marks_are_fixed` が固定する）。
                        Token::QuotedBoolWord(w) if w == word => Some('V'),
                        Token::Ident(w) if w == word => Some('N'),
                        _ => None,
                    })
                    .collect();
                assert_eq!(got, want, "{text}");
            }
        }
    }

    /// 引用付きの `"true"`・`"false"` の印の種類を位置ごとに固定する。`B` は述語葉の印
    /// （[`Token::QuotedBoolWord`]）、`V` は値の印（[`Token::QuotedNull`]）、`N` は印なし。
    #[test]
    fn leaf_marks_are_fixed() {
        for (sql, want) in [
            ("SELECT 1 FROM t WHERE {w}", "B"),
            ("SELECT 1 FROM t WHERE NOT ({w}) OR {w} ORDER BY {w}", "BBV"),
            (
                "SELECT {w} FROM {w} {w} WHERE a = 1 AND {w} GROUP BY {w}",
                "VNNBV",
            ),
            ("SELECT 1 FROM t WHERE {w} = 'a' AND {w} IS NULL", "VV"),
            ("SELECT 1 FROM t WHERE (a, {w}) = ({w}, 1)", "VV"),
            ("SELECT 1 FROM t WHERE coalesce({w}, a) = 'a'", "V"),
            (
                "SELECT 1 AS {w} FROM (SELECT 1 FROM t WHERE {w}) {w}",
                "NBN",
            ),
            ("SELECT 1 FROM t JOIN {w} ON {w} JOIN u USING ({w})", "NBN"),
            ("SELECT 1 FROM t JOIN u ON {w} = 'a' WHERE ({w})", "BB"),
            ("DELETE FROM {w} WHERE {w} RETURNING {w}", "NBV"),
            ("UPDATE {w} SET {w} = {w} WHERE {w}", "NNVB"),
            ("CREATE POLICY {w} ON {w} USING ({w})", "NNV"),
            ("CREATE TABLE {w} ({w} boolean, CHECK ({w}))", "NNV"),
            ("ALTER TABLE {w} ALTER COLUMN {w} TYPE int USING {w}", "NNB"),
            ("ALTER TABLE {w} RENAME COLUMN {w} TO {w}", "NNN"),
            ("SELECT current_schemas({w})", "B"),
            ("INSERT INTO current_schemas ({w}) VALUES ({w})", "NV"),
        ] {
            for word in ["true", "false"] {
                let text = sql.replace("{w}", &format!("\"{word}\""));
                let got: String = tokenize(&text)
                    .unwrap_or_else(|e| panic!("{text}: {e:?}"))
                    .iter()
                    .filter_map(|t| match t {
                        Token::QuotedBoolWord(w) if w == word => Some('B'),
                        Token::QuotedNull(w) if w == word => Some('V'),
                        Token::Ident(w) if w == word => Some('N'),
                        _ => None,
                    })
                    .collect();
                assert_eq!(got, want, "{text}");
            }
        }
    }

    /// 日時の語は、値・名前・精度つき・呼び出しの形で分類が決まる（SQL-37 のポインタ）。
    #[test]
    fn time_words_follow_the_position() {
        let classify = |tokens: Vec<Token>| -> String {
            tokens
                .iter()
                .filter_map(|t| match t {
                    Token::TimeValue(_) => Some('V'),
                    Token::Ident(w) if w.eq_ignore_ascii_case("localtime") => Some('N'),
                    _ => None,
                })
                .collect()
        };
        for (sql, want) in [
            ("SELECT localtime", "V"),
            ("SELECT LOCALTIME(3)", "V"),
            ("SELECT localtime(99)", "V"),
            ("SELECT localtime()", "N"),
            ("SELECT localtime(a) FROM t", "N"),
            ("SELECT \"localtime\", localtime FROM t", "NV"),
            ("SELECT x AS localtime FROM localtime", "NN"),
            ("UPDATE localtime SET localtime = localtime", "NNV"),
            // `CASE WHEN` の後ろの代入先の印は、以前の版の本文のハッシュと同じにする。
            (
                "UPDATE t SET a = CASE WHEN b = 1 THEN 2 END, localtime = 1, (a, localtime) = (1, localtime)",
                "VVV",
            ),
            (
                "MERGE INTO t USING u ON a = b WHEN MATCHED THEN UPDATE SET a = CASE WHEN b = 1 THEN 2 END, \
                 localtime = 1 WHEN MATCHED THEN UPDATE SET localtime = localtime",
                "VNV",
            ),
            (
                "UPDATE t SET a = CASE WHEN b = 1 THEN 2 END, \"localtime\" = 1",
                "N",
            ),
            ("localtime", "N"),
        ] {
            assert_eq!(classify(tokenize(sql).expect("tokenize")), want, "{sql}");
        }
        // 保存式は先頭の 1 語でも値。
        let rendered =
            crate::sql::lexer::tokenize_rendered("localtime", Input::Expression).expect("tokenize");
        assert_eq!(classify(rendered), "V");
    }

    #[test]
    fn expressions_are_values() {
        check(&[
            ("SELECT user", "V"),
            ("SELECT id, user, upper(user) FROM t", "VV"),
            ("SELECT DISTINCT user FROM t", "V"),
            ("SELECT DISTINCT ON (user) id FROM t", "V"),
            (
                "SELECT CASE user WHEN user THEN user ELSE user END FROM t",
                "VVVV",
            ),
            (
                "SELECT id FROM t WHERE user = 'a' AND b IN (user, 'c')",
                "VV",
            ),
            ("SELECT id FROM t WHERE a IS DISTINCT FROM user", "V"),
            ("SELECT id FROM t WHERE a IS NOT DISTINCT FROM user", "V"),
            ("SELECT CASE WHEN a IS DISTINCT FROM user THEN 1 END FROM t", "V"),
            ("SELECT (a IS NOT DISTINCT FROM user) FROM t", "V"),
            ("SELECT a IS DISTINCT FROM user, b FROM user", "VN"),
            ("SELECT count(*) FROM t HAVING max(a) IS DISTINCT FROM user", "V"),
            ("SELECT 1 FROM t JOIN u ON t.a IS DISTINCT FROM user JOIN user ON true", "VN"),
            ("SELECT 1 FROM t ORDER BY a IS DISTINCT FROM user", "V"),
            ("SELECT 1 FROM t WHERE EXISTS (SELECT 1 FROM user WHERE a IS DISTINCT FROM user)", "NV"),
            ("UPDATE t SET b = (a IS DISTINCT FROM user), c = a IS DISTINCT FROM user FROM user", "VVN"),
            ("UPDATE t SET b = 1 RETURNING a IS DISTINCT FROM user", "V"),
            ("MERGE INTO t USING u ON t.a IS DISTINCT FROM user WHEN MATCHED AND a IS DISTINCT FROM user THEN DELETE", "VV"),
            ("CREATE VIEW v AS SELECT id FROM t WHERE x IN (SELECT y FROM u JOIN w ON u.a IS DISTINCT FROM user)", "V"),
            (
                "SELECT extract(year FROM user), substring(user FROM 1)",
                "VV",
            ),
            ("SELECT substring('a' FROM user FOR user)", "VV"),
            ("SELECT trim(BOTH 'x' FROM user)", "V"),
            (
                "SELECT id FROM t GROUP BY user HAVING user = 'a' ORDER BY user",
                "VVV",
            ),
            ("SELECT id FROM t LIMIT user", "V"),
            ("SELECT count(*) FILTER (WHERE user = 'a') FROM t", "V"),
            (
                "SELECT rank() OVER (PARTITION BY user ORDER BY user) FROM t",
                "VV",
            ),
            (
                "SELECT rank() OVER w FROM t WINDOW w AS (ORDER BY user)",
                "V",
            ),
            (
                "SELECT id FROM t JOIN u ON t.a = user WHERE user = 'a'",
                "VV",
            ),
            ("SELECT id FROM t, unnest(ARRAY[user]) x", "V"),
            ("SELECT id FROM (SELECT user FROM t) q", "V"),
            ("WITH q AS (SELECT user) SELECT user FROM q", "VV"),
            ("SELECT user UNION SELECT user", "VV"),
            ("SELECT ROW(user), (user, 1), a[user]", "VVV"),
            ("EXPLAIN ANALYZE SELECT user", "V"),
            ("EXPLAIN (ANALYZE) SELECT user", "V"),
            ("COPY (SELECT user FROM t) TO STDOUT", "V"),
            ("DECLARE c CURSOR FOR SELECT user FROM t", "V"),
        ]);
    }

    #[test]
    fn relation_and_alias_positions_are_names() {
        check(&[
            ("SELECT a AS user FROM t", "N"),
            ("SELECT user AS user FROM user AS user", "VNNN"),
            ("SELECT user FROM user user, user", "VNNN"),
            ("SELECT id FROM ONLY user", "N"),
            (
                "SELECT id FROM t JOIN user ON true JOIN x USING (user)",
                "NN",
            ),
            ("SELECT id FROM t LEFT JOIN user user ON user = 'a'", "NNV"),
            ("SELECT id FROM (SELECT 1) user", "N"),
            ("SELECT id FROM (SELECT 1) AS q(user, b)", "N"),
            ("SELECT id FROM (SELECT 1) q(user)", "N"),
            ("SELECT id FROM (t JOIN user ON true)", "N"),
            ("SELECT user(1), user(user)", "NNV"),
            ("SELECT id FROM user(1)", "N"),
            ("WITH user AS (SELECT 1) SELECT user FROM user", "NVN"),
            ("WITH user AS MATERIALIZED (SELECT 1) SELECT 1", "N"),
            (
                "WITH RECURSIVE user (user) AS (SELECT user) SELECT 1",
                "NNV",
            ),
            (
                "SELECT rank() OVER user FROM t WINDOW user AS (ORDER BY user)",
                "NNV",
            ),
            ("SELECT rank() OVER (user ORDER BY user) FROM t", "NV"),
            ("SELECT a::user, CAST(user AS user)", "NVN"),
            ("SELECT id FROM t FOR UPDATE OF user", "N"),
            ("SELECT a COLLATE user", "N"),
            ("SELECT \"user\"", "N"),
            ("SELECT \"user\", user FROM \"user\"", "NVN"),
        ]);
    }

    #[test]
    fn writes_split_targets_from_values() {
        check(&[
            (
                "UPDATE user SET user = user WHERE user = 'a' RETURNING user",
                "NNVVV",
            ),
            ("UPDATE user AS user SET a = 1", "NN"),
            ("UPDATE t user SET a = 1, user = upper(user)", "NNV"),
            ("UPDATE t SET (a, user) = (user, 1)", "NV"),
            (
                "UPDATE t SET a = CASE WHEN b = user THEN 1 END, user = user",
                "VNV",
            ),
            (
                "MERGE INTO t USING u ON a = b WHEN MATCHED THEN UPDATE SET a = CASE WHEN b = 1 THEN 2 END, user = 1 \
                 WHEN NOT MATCHED AND user = 'a' THEN INSERT (user) VALUES (user)",
                "NVNV",
            ),
            ("UPDATE t SET a = user FROM user WHERE user = 'a'", "VNV"),
            ("INSERT INTO user (id, user) VALUES (1, user)", "NNV"),
            ("INSERT INTO t AS user (user) SELECT user FROM user", "NNVN"),
            (
                "INSERT INTO t (a) VALUES (1) ON CONFLICT (user) DO UPDATE SET user = user",
                "VNV",
            ),
            (
                "INSERT INTO t (a) VALUES (1) ON CONFLICT ON CONSTRAINT user DO NOTHING",
                "N",
            ),
            ("DELETE FROM user user USING user WHERE a = user", "NNNV"),
            (
                "MERGE INTO user AS user USING user ON a = user \
                 WHEN MATCHED AND user = 'a' THEN UPDATE SET user = user \
                 WHEN NOT MATCHED THEN INSERT (user) VALUES (user)",
                "NNNVVNVNV",
            ),
            ("TRUNCATE user", "N"),
            ("COPY t (user) TO STDOUT", "N"),
        ]);
    }

    #[test]
    fn definitions_split_names_from_expressions() {
        check(&[
            (
                "CREATE TABLE user (user TEXT, a TEXT DEFAULT user CHECK (user <> 'a'), UNIQUE (user))",
                "NNVVN",
            ),
            (
                "CREATE TABLE t (user INT REFERENCES user (user), PRIMARY KEY (user), \
                 FOREIGN KEY (user) REFERENCES u (user))",
                "NNNNNN",
            ),
            (
                "CREATE TABLE t (a TEXT GENERATED ALWAYS AS (upper(user)) STORED)",
                "V",
            ),
            (
                "CREATE TABLE t (a TEXT DEFAULT user REFERENCES user (user) CHECK (user <> 'a'), user TEXT)",
                "VNNVN",
            ),
            (
                "CREATE TABLE t (a TEXT DEFAULT 'x' CONSTRAINT user REFERENCES s.u (user), \
                 b TEXT DEFAULT (user))",
                "NNV",
            ),
            (
                "ALTER TABLE t ADD COLUMN a TEXT DEFAULT 'x' REFERENCES u (user)",
                "N",
            ),
            (
                "ALTER TABLE t ALTER COLUMN a TYPE TEXT USING references || user",
                "V",
            ),
            ("CREATE TABLE t (user) AS SELECT user FROM user", "NVN"),
            ("CREATE VIEW user (user) AS SELECT user FROM user", "NNVN"),
            ("CREATE INDEX user ON user (user) WHERE user = 'a'", "NNVV"),
            ("ALTER TABLE user RENAME COLUMN user TO user", "NNN"),
            ("ALTER TABLE t ADD COLUMN user TEXT DEFAULT user", "NV"),
            ("ALTER TABLE t ALTER COLUMN user TYPE TEXT USING user", "NV"),
            ("ALTER TABLE t ALTER COLUMN user SET DEFAULT user", "NV"),
            ("ALTER TABLE t ADD CONSTRAINT user CHECK (user = 'a')", "NV"),
            ("CREATE POLICY user ON user TO user USING (user = 'a')", "NNNV"),
            ("CREATE FUNCTION user(user TEXT) RETURNS user AS user", "NNNV"),
            ("CREATE FUNCTION f(a TEXT DEFAULT user) RETURNS TEXT RETURN user", "VV"),
            (
                "CREATE TRIGGER user BEFORE UPDATE OF user ON user FOR EACH ROW \
                 WHEN (user = 'a') EXECUTE FUNCTION user()",
                "NNNVN",
            ),
            ("CREATE SCHEMA user CREATE TABLE user (user TEXT)", "NNN"),
            ("GRANT SELECT (user) ON user TO user", "NNN"),
            ("DROP TABLE user, user", "NN"),
            ("SET ROLE user", "N"),
            ("SAVEPOINT user", "N"),
        ]);
    }

    /// 1 語の入力は、名前を引用なしで書けるかの確認に使われる。
    #[test]
    fn a_lone_word_is_a_name() {
        assert_eq!(classify("user"), "N");
        assert_eq!(classify("USER"), "N");
    }

    /// 深い入れ子・閉じ括弧の過剰・途中で終わる文でも、すべての語をどちらかに決めて終わる。
    #[test]
    fn malformed_input_terminates() {
        let deep = format!("SELECT {}user{}", "(".repeat(5_000), ")".repeat(5_000));
        assert_eq!(classify(&deep), "V");
        for sql in [
            "SELECT user )))) user",
            "UPDATE user SET user",
            "WITH user",
            "CREATE TABLE user (user",
            "SELECT a FROM (user",
            ") user",
        ] {
            let n = sql.matches("user").count();
            assert_eq!(classify(sql).len(), n, "{sql}");
        }
    }

    /// 文の先頭になれる語で始まる式でも、裸の語は値になる。
    #[test]
    fn expressions_do_not_read_the_first_word_as_a_statement() {
        let heads = [
            "EXPLAIN", "SELECT", "WITH", "VALUES", "INSERT", "UPDATE", "DELETE", "MERGE", "TABLE",
            "CREATE", "ALTER", "CALL", "EXECUTE", "COPY", "DECLARE", "PREPARE",
        ];
        for head in UTILITY_WORDS.into_iter().chain(heads) {
            for (tail, values) in [
                (" = user", 1),
                (" || user", 1),
                (" || 'a', user, coalesce(x, user)", 2),
                (" IS DISTINCT FROM user", 1),
                (" = (SELECT max(a) FROM user WHERE b = user)", 1),
                (" || user(1) || x::user", 0),
            ] {
                for sql in [format!("{head}{tail}"), format!("({head}{tail})")] {
                    let (tokens, _) =
                        crate::sql::lexer::tokenize_with_params_quoted(&sql, Input::Expression)
                            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
                    let candidates: Vec<usize> = (0..tokens.len())
                        .filter(|i| matches!(tokens.get(*i), Some(Token::Ident(w)) if w == "user"))
                        .collect();
                    let got = value_positions(&tokens, &candidates, &[], Input::Expression);
                    assert_eq!(got.len(), values, "{sql}");
                }
            }
        }
    }
}
