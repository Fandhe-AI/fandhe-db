//! 準備済み文の権限を判定する時点の選択（SQL-40 のポインタ）。拡張クエリの解決し直し・Describe・Bind が、成功した文の判定
//! （`core::temp_route` の `check_prepared_acl_by_point`）と、失敗した文の判定（`core::failed_parse_gate` の
//! `mask_failed_rebind`）の両方へ同じ値を渡す。解析に失敗した簡易クエリの時点もここで選ぶ。

use super::{EngineCore, ParsedSql};
use crate::sql::lexer::{Keyword, Token};
use crate::sql::privilege_gate::read::AclSource;

/// 明示 Tx の途中（占有を取る前）の読み取りの文を検証する入力。`parse_tokens_in_impl` が、両方の時点で検証に失敗した文の
/// どちらの誤りを返すかを決めるのに使う。
#[derive(Clone, Copy)]
pub(super) struct ReadStatementPoint<'a> {
    /// `BEGIN` の時点のスナップショット。無ければ最新だけで検証する。
    pub(super) snap: Option<&'a redb::ReadTransaction>,
    /// 文が、実行する `EXPLAIN`（`ANALYZE` の指定）か。実行しない `EXPLAIN` は、権限を最新だけで判定するので誤りも最新側を返す。
    pub(super) explain_runs: bool,
}

/// 権限を判定する読み取り元の並び。先頭から順に判定し、すべてで満たすときだけ通す。
#[derive(Clone, Copy)]
pub(crate) struct AclPoints<'a> {
    first: AclSource<'a>,
    then: Option<AclSource<'a>>,
}

impl<'a> From<AclSource<'a>> for AclPoints<'a> {
    /// 1 つの時点だけで判定する文（Parse・簡易クエリ・自動コミット）。
    fn from(first: AclSource<'a>) -> Self {
        Self { first, then: None }
    }
}

impl<'a> AclPoints<'a> {
    /// 準備済み文 `parsed` を判定する時点を選ぶ。
    /// - `writer`: DDL 済みの Tx の読み取り元。あればこれだけで判定する（確定済みとの両立は求めない）。
    /// - `begin`: 占有を取る前の明示 Tx の `BEGIN` の時点。`latest` と合わせて両方で判定する。最新のカタログで実行する文
    ///   （[`EngineCore::acl_snapshot_for`]）では使わない。
    /// - `latest`: 最新の確定済みの状態（呼び出し元が開いていれば、そのスナップショット）。
    pub(super) fn of_statement(
        parsed: &ParsedSql,
        writer: Option<AclSource<'a>>,
        begin: Option<&'a redb::ReadTransaction>,
        latest: AclSource<'a>,
    ) -> Self {
        if let Some(writer) = writer {
            return writer.into();
        }
        match EngineCore::acl_snapshot_for(parsed, begin) {
            Some(begin) => Self {
                first: AclSource::Snapshot(begin),
                then: Some(latest),
            },
            None => latest.into(),
        }
    }

    /// 明示 Tx（占有を取る前）の簡易クエリで、解析に失敗した文を判定する時点を字句から選ぶ。成功した場合と同じ時点にする。
    /// - 実行しない `EXPLAIN`: 最新のカタログで判定する。
    /// - 読み取りの文（実行する `EXPLAIN ANALYZE` を含む）: `BEGIN` の時点。
    /// - 書き込みの文: `BEGIN` の時点と、占有を取った後に判定し直す最新の状態。字句で見分けられない文もこちらにする
    ///   （拒否が増える側）。
    pub(super) fn of_failed_simple(tokens: &[Token], begin: &'a redb::ReadTransaction) -> Self {
        let word = |t: Option<&Token>, w: &str| matches!(t, Some(Token::Ident(s)) if s.eq_ignore_ascii_case(w));
        let has = |w: &str| tokens.iter().any(|t| word(Some(t), w));
        let first = tokens.first();
        let begin = AclSource::Snapshot(begin);
        // `SHARE` は行ロック句（`FOR SHARE`・`FOR KEY SHARE`）。`FOR UPDATE` と同じく占有を取るので、両方の時点で判定する。
        if !["INSERT", "UPDATE", "DELETE", "MERGE", "PLAN", "SHARE"]
            .iter()
            .any(|w| has(w))
        {
            // 2 つの綴りはどちらも文を実行する（`sql::explain_options`）。
            let analyze = ["ANALYZE", "ANALYSE"];
            if word(first, "EXPLAIN") && !analyze.iter().any(|w| has(w)) {
                return AclSource::Latest.into();
            }
            if (word(first, "EXPLAIN") && analyze.iter().any(|w| word(tokens.get(1), w)))
                || matches!(first, Some(Token::Keyword(Keyword::Select)))
                || ["WITH", "DECLARE"].iter().any(|w| word(first, w))
            {
                return begin.into();
            }
        }
        Self {
            first: begin,
            then: Some(AclSource::Latest),
        }
    }

    /// `begin` の時点に続けて、最新の状態でも判定する。
    pub(super) fn with_latest(begin: AclSource<'a>) -> Self {
        Self {
            first: begin,
            then: Some(AclSource::Latest),
        }
    }

    pub(super) fn first(self) -> AclSource<'a> {
        self.first
    }

    /// `BEGIN` の時点に続けて判定する最新の状態。1 つの時点だけで判定する文では `None`。
    pub(super) fn then(self) -> Option<AclSource<'a>> {
        self.then
    }

    pub(super) fn iter(self) -> impl Iterator<Item = AclSource<'a>> {
        std::iter::once(self.first).chain(self.then)
    }
}
