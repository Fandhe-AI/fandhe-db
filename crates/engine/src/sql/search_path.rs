//! セッション変数 `search_path`（未修飾名の解決順と作成先 SCHEMA の決定。TABLE-27）。設計判断は
//! ADR `docs/design/schema-tenant-namespace.md` の D5・D6・D11 と §10。値の型と構文検証（[`SearchPath`]・
//! 要素数と要素長の上限・`$user` と組み込み SCHEMA の正規化）、`SHOW` の表示、参照ゲート
//! （[`check_unqualified_refs`]）、作成先の判定（[`creation_target`]）を担う。呼び出し元は
//! `sql::allowlist` の `SET`／`RESET`／`SHOW` 構文解析、`core::EngineCore` の実行腕と文字列入口、
//! 永続オブジェクトを作る各実行腕、`wire-server` の handshake
//! （[`crate::sql::mode::SessionState::set_session_user`]）。
//!
//! # 解決の挙動
//!
//! - 未修飾名は path の要素順に自テナントの SCHEMA まで含めて解決し、見つかれば内部キー
//!   （`#<schema_id>.<name>`）へ置換して修飾名と同じ経路に乗せる（[`resolve_path_refs`]・
//!   [`resolve_statement_refs`]）。一時表が最優先で、`public` は裸の名前の存在で判定し、USAGE の無い
//!   SCHEMA・不在の SCHEMA・組み込み要素は飛ばす。ENUM 型は表・ビューと別の名前空間（[`NameKind::Type`]）
//!   で引く。拡張クエリは Parse で解決し、Bind・Describe の時点の path・カタログで再解決する。
//! - 作成系 DDL の作成対象名は path の先頭の要素に置く（自テナントの SCHEMA なら内部キー、`public` なら
//!   裸のまま）。作成先の SCHEMA は USAGE が無ければ飛ばさず `42501`。SCHEMA 配置が未対応の作成は、
//!   path 先頭が SCHEMA なら `public` へ黙って作らず `0A000`。
//! - 一時表以外の未修飾名が解決できず実効 path に `public` が無ければ `42P01`、作成先が組み込み SCHEMA・
//!   `pg_temp` になる文は `0A000`、どの要素にも作れなければ `3F000`。自テナントの SCHEMA が path に無い
//!   既定のセッション（username 無し）はカタログを引かない。
//!
//! # セキュリティ
//!
//! - 要素数・要素長はアロケーション前に上限検査する（`22023`）。入力値はエラーへ反射しない。
//! - 解決の照会は `(呼び出し元テナント, 名前)` だけで、他テナントの SCHEMA は存在しない名前と同じに
//!   扱う（`42P01` の文言は利用者が書いた名前だけ）。参照ゲートはカタログを引かない。
//! - 書き換えは権限ゲートより前（`core::EngineCore::parse_tokens_gated` の先頭）に行い、ACL 検査と実行が
//!   同じ対象を見る。免除形（権限の無い DDL・未束縛の `GRANT`／`REVOKE` 等）は `42501` を先に返すため
//!   解決も検出もしない（[`gate_exempt`]）。
//! - `$user` は handshake が認証成功後に確定した username だけから展開する（SQL から変える経路なし）。

use crate::catalog::namespace::{is_builtin_schema_name, RelationKey};
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::lexer::Token;
use crate::sql::mode::SessionState;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// `search_path` の要素数の上限（確保前に検査する。untrusted 入力）。
pub const MAX_SEARCH_PATH_ELEMENTS: usize = 64;

/// 要素 1 件の長さの上限（バイト。PostgreSQL の NAMEDATALEN-1）。PostgreSQL は超過分を切り詰めるが、
/// 本実装は拒否する（意図的な差。ADR §10）。
pub const MAX_SEARCH_PATH_ELEMENT_BYTES: usize = 63;

/// `current_schemas(..)` が返す要素数の上限。path の要素に、暗黙の一時スキーマと `pg_catalog` を足す。
pub(crate) const MAX_CURRENT_SCHEMAS_ITEMS: usize = MAX_SEARCH_PATH_ELEMENTS + 2;

/// 不正な `search_path` 値の固定文言（`22023`。入力を反射しない）。
pub(crate) const INVALID_SEARCH_PATH_DETAIL: &str = "invalid value for parameter \"search_path\"";

/// 既定値と SHOW が使う `public` SCHEMA 名。
const PUBLIC: &str = "public";

/// `search_path` の要素 1 件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchPathElem {
    /// `"$user"`（接続した主体の username と同名の SCHEMA。未設定のセッションでは飛ばす）。
    User,
    /// SCHEMA 名。`public`・`pg_catalog`・`information_schema`・`pg_temp` は小文字に正規化済み、
    /// それ以外は利用者が書いたとおり。
    Name(String),
}

/// `search_path` の値（要素の並び）。既定は `"$user", public`（ADR D5）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchPath {
    elems: Vec<SearchPathElem>,
}

impl Default for SearchPath {
    fn default() -> Self {
        Self {
            elems: vec![
                SearchPathElem::User,
                SearchPathElem::Name(PUBLIC.to_string()),
            ],
        }
    }
}

/// `SET search_path` の右辺（構文解析の結果）。`RESET`・`TO DEFAULT` は [`Self::Default`]。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchPathSetting {
    /// 既定値（`"$user", public`）へ戻す。
    Default,
    /// 要素の並び（[`SearchPath::new`] で検証してからセッションへ代入する）。
    List(Vec<SearchPathElem>),
}

fn invalid_value() -> SqlSurfaceError {
    SqlSurfaceError::InvalidParameterValue {
        detail: INVALID_SEARCH_PATH_DETAIL,
    }
}

/// `[A-Za-z_][A-Za-z0-9_]*`（文字列リテラル要素の中身に許す形）。
fn is_plain_name(s: &str) -> bool {
    let mut it = s.chars();
    let Some(first) = it.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && it.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// 特別扱いする SCHEMA 名（`public` と組み込み）を ASCII 大小無視で照合し小文字へ正規化する。
pub(crate) fn normalize_name(name: &str) -> String {
    for special in [PUBLIC, "pg_catalog", "information_schema", "pg_temp"] {
        if name.eq_ignore_ascii_case(special) {
            return special.to_string();
        }
    }
    name.to_string()
}

impl SearchPathElem {
    /// 識別子トークン由来の要素（長さを検査して正規化する）。
    pub(crate) fn from_ident(name: &str) -> Result<Self, SqlSurfaceError> {
        if name.is_empty() || name.len() > MAX_SEARCH_PATH_ELEMENT_BYTES {
            return Err(invalid_value());
        }
        Ok(Self::Name(normalize_name(name)))
    }

    /// 文字列リテラル由来の要素。中身が plain identifier か `$user` のときだけ受理する
    /// （空文字・カンマ入りなどは `22023`。PostgreSQL のようにカンマ分割はしない）。
    pub(crate) fn from_literal(text: &str) -> Result<Self, SqlSurfaceError> {
        if text == "$user" {
            return Ok(Self::User);
        }
        if !is_plain_name(text) {
            return Err(invalid_value());
        }
        Self::from_ident(text)
    }
}

impl SearchPath {
    /// 要素の並びを検証して値にする。要素数の上限超過は `22023`。`pg_temp` を `public` より後ろに
    /// 置く指定は `0A000`（一時表は常に先頭で探すため、`public` を優先する指定を黙って無視しない。
    /// fail-closed）。他テナントの SCHEMA 名・存在しない名前も受理して保持する（ADR D5）。
    #[cfg(test)]
    pub(crate) fn new(elems: Vec<SearchPathElem>) -> Result<Self, SqlSurfaceError> {
        Self::new_for_user(elems, None)
    }

    /// [`Self::new`] に `session_user` を加えた版。`$user` は `session_user` が ASCII 大小無視で
    /// `public` のとき `public` として展開し、`pg_temp` との順序検査に含める（`"$user", pg_temp` が
    /// `public, pg_temp` に化ける指定を拒否する）。
    pub(crate) fn new_for_user(
        elems: Vec<SearchPathElem>,
        session_user: Option<&str>,
    ) -> Result<Self, SqlSurfaceError> {
        if elems.is_empty() || elems.len() > MAX_SEARCH_PATH_ELEMENTS {
            return Err(invalid_value());
        }
        let mut seen_public = false;
        for e in &elems {
            match e {
                SearchPathElem::Name(n) if n == PUBLIC => seen_public = true,
                SearchPathElem::User
                    if session_user.is_some_and(|u| u.eq_ignore_ascii_case(PUBLIC)) =>
                {
                    seen_public = true
                }
                SearchPathElem::Name(n) if n == "pg_temp" && seen_public => {
                    return Err(SqlSurfaceError::feature_not_supported(
                        "pg_temp after public in search_path is not supported",
                    ));
                }
                _ => {}
            }
        }
        Ok(Self { elems })
    }

    /// 要素の並び。
    pub fn elems(&self) -> &[SearchPathElem] {
        &self.elems
    }

    /// `SHOW search_path` の表示（要素を `, ` で連結。PostgreSQL の `quote_identifier` 相当）。
    pub fn display(&self) -> String {
        let mut out = String::new();
        for (i, e) in self.elems.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            match e {
                SearchPathElem::User => out.push_str("\"$user\""),
                SearchPathElem::Name(n) => out.push_str(&quote_identifier(n)),
            }
        }
        out
    }

    /// 展開後の要素に `public`・`pg_catalog`・`information_schema`・`pg_temp` 以外の名前があるか
    /// （`$user` は `session_user` から展開し、未設定なら飛ばす）。
    pub(crate) fn may_contain_tenant_schema(&self, session_user: Option<&str>) -> bool {
        self.elems.iter().any(|e| {
            let name = match e {
                SearchPathElem::Name(n) => n.clone(),
                SearchPathElem::User => match session_user {
                    Some(u) => normalize_name(u),
                    None => return false,
                },
            };
            name != PUBLIC && !is_builtin_schema_name(&name) && name != "pg_temp"
        })
    }

    /// 実効 path に `public` が含まれないか。`$user` は `session_user` が ASCII 大小無視で `public` の
    /// ときだけ public とみなす。真のセッションだけが参照ゲート・作成先判定の対象になる。
    pub(crate) fn hides_public(&self, session_user: Option<&str>) -> bool {
        !self.elems.iter().any(|e| match e {
            SearchPathElem::Name(n) => n == PUBLIC,
            SearchPathElem::User => session_user.is_some_and(|u| u.eq_ignore_ascii_case(PUBLIC)),
        })
    }
}

/// 引用なしで出せる文字だけか（`^[a-z_][a-z0-9_]*$`）。キーワードの判定は呼び出し側が行う。
pub(crate) fn has_plain_identifier_chars(name: &str) -> bool {
    let mut it = name.chars();
    it.next()
        .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && it.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// `SHOW search_path` 用の引用。素の文字だけで、字句解析で識別子 1 個になる名前は素のまま出す。
/// `reg*` の出力（`sql/reg_resolve.rs` の `quote_ident`）はキーワードの扱いが異なる。
pub(crate) fn quote_identifier(name: &str) -> String {
    let safe_chars = has_plain_identifier_chars(name);
    let plain_token = matches!(
        crate::sql::lexer::tokenize(name).as_deref(),
        Ok([Token::Ident(n)]) if n == name
    );
    if safe_chars && plain_token {
        name.to_string()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

/// ゲート対象の未修飾名 1 件。
#[derive(Debug, Clone, PartialEq, Eq)]
struct GateRef {
    /// 参照名のトークン添字（`resolve_path_refs` が内部キーへ置換する位置）。
    index: usize,
    name: String,
    /// `DROP INDEX`／`ALTER INDEX` の対象名か（一時表の索引は一時 DB の索引カタログで照会する）。
    is_index: bool,
    /// `DROP TYPE`／`ALTER TYPE` の対象名か（ENUM 型は表・ビューと別の名前空間で、一時版も無い。Issue #3288）。
    is_type: bool,
}

/// 添字 `idx` の識別子が、表名ではなく構文語として置かれているか。名前の一致だけでは判定せず、
/// 構文位置（直後のトークン・直前の句）で区別する。`"temp"` のように構文語と同名の実テーブルは
/// 参照として残す（fail-closed。除外は構文語だと確定できる形だけ）。
fn is_syntax_keyword_here(tokens: &[Token], idx: usize) -> bool {
    let word = |i: usize| match tokens.get(i) {
        Some(Token::Ident(w)) => Some(w.as_str()),
        _ => None,
    };
    let is =
        |i: Option<usize>, k: &str| i.and_then(word).is_some_and(|w| w.eq_ignore_ascii_case(k));
    let prev = idx.checked_sub(1);
    // `FOR UPDATE <NOWAIT|OF|SKIP>`・`DO UPDATE SET`・`ON UPDATE <CASCADE|SET|NO ..>` は句の続き。
    if is(prev, "UPDATE")
        && (is(idx.checked_sub(2), "FOR")
            || is(idx.checked_sub(2), "DO")
            || is(idx.checked_sub(2), "ON"))
    {
        return true;
    }
    let next_is_name = matches!(
        tokens.get(idx.saturating_add(1)),
        Some(t) if crate::sql::relation_name::is_ident_like(t)
    );
    let Some(w) = word(idx) else {
        return false;
    };
    if w.eq_ignore_ascii_case("IF") {
        // `IF [NOT] EXISTS` は DDL（`CREATE`／`DROP`／`ALTER`）の句。SELECT の `FROM "if" exists`（`exists` は
        // 暗黙の別名）のように、それ以外の文では実表 `if` の参照として残す（権限検査から外さない）。
        return ["CREATE", "DROP", "ALTER"].iter().any(|k| is(Some(0), k))
            && (is(Some(idx.saturating_add(1)), "EXISTS")
                || is(Some(idx.saturating_add(1)), "NOT"));
    }
    if w.eq_ignore_ascii_case("ONLY") {
        // `ONLY` を修飾語として受理する文は `TRUNCATE`・`LOCK`・`ALTER`（所有者変更）・DML だけ。SELECT の
        // `FROM` 句などでは構文語ではなく関係名（`FROM "only" AS x` の実表 `only`）であり、字句上は引用の
        // 有無を区別できないため、それ以外の文では常に関係名として残す（権限検査から外さない。fail-closed）。
        return next_is_name
            && ["TRUNCATE", "LOCK", "ALTER", "DELETE", "UPDATE", "INSERT"]
                .iter()
                .any(|k| is(Some(0), k));
    }
    if w.eq_ignore_ascii_case("TABLE") {
        // `LOCK TABLE <表>` の `TABLE` も構文語（Issue #1958。文頭の `LOCK` の直後だけ）。
        return (is(prev, "TRUNCATE") || (is(prev, "LOCK") && idx == 1)) && next_is_name;
    }
    if w.eq_ignore_ascii_case("LATERAL") {
        let after = tokens.get(idx.saturating_add(1));
        return matches!(after, Some(Token::Punct('(')))
            || (next_is_name
                && matches!(tokens.get(idx.saturating_add(2)), Some(Token::Punct('('))));
    }
    false
}

/// 名前解決（`schema.name` の置き換え）済みのトークン列から、テーブル参照位置にある表名だけを集める
/// （出現順・重複なし。内部キー `#<id>.<name>` も含む）。FROM・JOIN・サブクエリの内側を位置で拾い、
/// 列名・別名・構文語・表関数名・CTE 名は含めない。`SKIP LOCKED` の空結果前の RLS 判定
/// （`core::row_lock_exec`・RLS-13）が、実参照表だけへ `policies_apply` を掛けるために使う。
pub(crate) fn resolved_relation_names(tokens: &[Token]) -> Vec<String> {
    // 要素つき `CREATE SCHEMA` は文全体を 1 つの `CREATE TABLE` として走査しない（Issue #3286）。
    if crate::sql::allowlist::is_create_schema_statement(tokens) {
        return Vec::new();
    }
    let walk = crate::sql::relation_name::relation_positions(tokens);
    let ctes = crate::sql::relation_name::collect_cte_scopes(tokens);
    let mut out: Vec<String> = Vec::new();
    for pos in walk.positions {
        if pos.create_name {
            continue;
        }
        let Some(name) = tokens
            .get(pos.index)
            .and_then(crate::sql::relation_name::unqualified_ident_name)
        else {
            continue;
        };
        if is_syntax_keyword_here(tokens, pos.index)
            || ctes
                .iter()
                .any(|c| c.covers(pos.index) && c.name.eq_ignore_ascii_case(name))
        {
            continue;
        }
        let prev = pos.index.checked_sub(1).and_then(|i| tokens.get(i));
        let table_function_slot = matches!(
            prev,
            Some(Token::Keyword(crate::sql::lexer::Keyword::From) | Token::Punct(','))
        ) || matches!(prev, Some(Token::Ident(w)) if w.eq_ignore_ascii_case("JOIN"));
        if table_function_slot
            && matches!(
                tokens.get(pos.index.saturating_add(1)),
                Some(Token::Punct('('))
            )
        {
            continue;
        }
        if !out.iter().any(|n| n == name) {
            out.push(name.to_string());
        }
    }
    out
}

/// 名前解決（[`resolve_path_refs_inner`]）が関係（`NameKind::Relation`）の存在判定を引きうる文か（Issue #3546。
/// DDL 済みの Tx の重ね見が、非表の関係キーの収集を要するかの判定に使う）。解決側と同じ関数を共有する: 未修飾の関係参照
/// （[`relation_refs`]。`Ident`・`QuotedNull`・`QuotedBoolWord` を [`unqualified_ident_name`] で扱い、構文語・CTE 名・表関数を
/// 除く）、作成対象名（`create_name` の位置）、`DROP`／`ALTER`／`REFRESH` のオブジェクト名（[`object_ddl_names`]）。
/// トークン列は解決と同じ字句解析（`tokenize_marked`）の結果を渡すこと。0 件と言い切れる場合だけ偽（走査しない）。
pub(crate) fn may_probe_relation_names(tokens: &[Token]) -> bool {
    if crate::sql::allowlist::is_create_schema_statement(tokens) {
        return false;
    }
    !relation_refs(tokens, &[], false).is_empty()
        || !object_ddl_names(tokens).is_empty()
        || crate::sql::relation_name::relation_positions(tokens)
            .positions
            .iter()
            .any(|p| p.create_name)
}

/// 文が関係（表・ビュー等）を修飾の有無を問わず 1 件でも参照しうるか（Issue #3549。DROP 済みの Tx が、消えたビューを
/// 判定するために非表の関係キーを読む要否に使う）。[`may_probe_relation_names`] が未修飾名だけを見るのに対し、
/// 位置走査（[`crate::sql::relation_name::relation_positions`]）が返す修飾名（`public.v`）の位置も数える。
/// 0 件と言い切れる場合だけ偽。
pub(crate) fn may_reference_relations(tokens: &[Token]) -> bool {
    if crate::sql::allowlist::is_create_schema_statement(tokens) {
        return false;
    }
    may_probe_relation_names(tokens)
        || !crate::sql::relation_name::relation_positions(tokens)
            .positions
            .is_empty()
}

/// 未修飾のテーブル参照の名前集め（参照ゲートの入力）。`skip` はゲート対象外のトークン添字
/// （準備済み文で `public.` 修飾を外した位置）。トークン列は書き換えない。
fn unqualified_relation_refs(tokens: &[Token], skip: &[usize]) -> Vec<GateRef> {
    relation_refs(tokens, skip, false)
}

/// 読み取り系の権限検査（#1967。`sql::privilege_gate::read`）が使う参照先の名前集め。名前解決器で修飾を
/// 解決した後のトークン列を受け取り、解決済みの内部キー（`#<id>.<name>`）も含めて返す（`search_path` の
/// ゲートと同じ位置判定・構文語・CTE 名・表関数の除外規則を共有する。第 2 の走査器は作らない）。
pub(crate) fn resolved_relation_ref_names(tokens: &[Token]) -> Vec<String> {
    relation_refs(tokens, &[], true)
        .into_iter()
        .map(|r| r.name)
        .collect()
}

/// [`unqualified_relation_refs`] と [`resolved_relation_ref_names`] の共通本体。`keep_internal_keys` が
/// 真なら名前解決済みの内部キーを除外しない。
fn relation_refs(tokens: &[Token], skip: &[usize], keep_internal_keys: bool) -> Vec<GateRef> {
    // 要素つき `CREATE SCHEMA` の要素は `core::schema_elements` が要素ごとに名前を解決する。文全体を 1 つの
    // `CREATE TABLE` として走査すると要素の参照・作成名を誤った位置で数えるため、ここでは何も返さない
    // （Issue #3286。設計記録 D8）。
    if crate::sql::allowlist::is_create_schema_statement(tokens) {
        return Vec::new();
    }
    let walk = crate::sql::relation_name::relation_positions(tokens);
    let ctes = crate::sql::relation_name::collect_cte_scopes(tokens);
    // `DROP`／`ALTER`／`REFRESH` のオブジェクト名は `object_ddl_names` が（索引かどうかの区別つきで）
    // 数えるため、位置走査の側では二重に数えない。
    let object_ddl = object_ddl_names(tokens);
    let mut out = Vec::new();
    for pos in walk.positions {
        if pos.create_name
            || skip.contains(&pos.index)
            || object_ddl.iter().any(|(i, _)| *i == pos.index)
        {
            continue;
        }
        let Some(name) = tokens
            .get(pos.index)
            .and_then(crate::sql::relation_name::unqualified_ident_name)
        else {
            continue;
        };
        // 名前解決器が `schema.name` の修飾を解決して置き換えた内部キー（`#<id>.<name>`）は修飾済みの
        // 参照なので、`search_path` による未修飾名の判定対象にしない（キーを作れるのは解決器だけ。
        // 字句解析器は `#` を含む識別子を作らない。Issue #1717）。
        if !keep_internal_keys && name.starts_with('#') {
            continue;
        }
        // 構文語（`IF`・`ONLY`・`LATERAL` 等）は構文位置で判定する。CTE 名はその参照位置から実際に
        // 可視なものだけを除外する（非再帰 CTE は自身の本文から見えない。`sql::cte` の契約）。
        if is_syntax_keyword_here(tokens, pos.index)
            || ctes
                .iter()
                .any(|c| c.covers(pos.index) && c.name.eq_ignore_ascii_case(name))
        {
            continue;
        }
        // 表関数（`FROM generate_series(..)`・`JOIN f(..)`・`, f(..)`）は関係ではない。`INSERT INTO t (..)`・
        // `REFERENCES t (..)`・`ON t (..)` の `(` は列リストなので除外しない。
        let prev = pos.index.checked_sub(1).and_then(|i| tokens.get(i));
        let table_function_slot = matches!(
            prev,
            Some(Token::Keyword(crate::sql::lexer::Keyword::From) | Token::Punct(','))
        ) || matches!(prev, Some(Token::Ident(w)) if w.eq_ignore_ascii_case("JOIN"));
        if table_function_slot
            && matches!(
                tokens.get(pos.index.saturating_add(1)),
                Some(Token::Punct('('))
            )
        {
            continue;
        }
        out.push(GateRef {
            index: pos.index,
            name: name.to_string(),
            is_index: false,
            is_type: false,
        });
    }
    // `DROP`／`ALTER`／`REFRESH` の対象名にも位置走査と同じ除外を掛ける。Bind・Describe は書き換え後の
    // トークンでゲートを再実行するため、`public.` 修飾を外した位置（`skip`）と解決済みの内部キー
    // （`#<id>.<name>`）は修飾済みの参照であり、未修飾名として数えない。
    out.extend(
        object_ddl
            .into_iter()
            .filter(|(i, r)| !skip.contains(i) && (keep_internal_keys || !r.name.starts_with('#')))
            .map(|(_, r)| r),
    );
    out
}

/// 列型の位置（`CREATE TABLE`・`ADD COLUMN`・`ALTER COLUMN .. TYPE`）にある、未修飾の ENUM 型名候補
/// （トークン添字と名前。Issue #3289）。位置判定は `sql::type_name_position` が担う（関係位置には足さない）。
/// 組み込み型名（`sql::ddl_column_type` の型名解決表の語）・解決済みの内部キー（`#` 始まり）・`skip`
/// （`public.` 修飾を外した位置）・要素つき `CREATE SCHEMA` は除く。キャストの位置は対象外（カタログを引かない
/// 従来の契約のまま）。型に一時版は無いので一時表と同名でも除外しない。
fn column_type_refs(tokens: &[Token], skip: &[usize]) -> Vec<(usize, String)> {
    if crate::sql::allowlist::is_create_schema_statement(tokens) {
        return Vec::new();
    }
    crate::sql::type_name_position::type_name_positions(tokens)
        .into_iter()
        .filter(|p| p.column_type && !skip.contains(&p.index))
        .filter_map(|p| {
            let name = tokens
                .get(p.index)
                .and_then(crate::sql::relation_name::unqualified_ident_name)?;
            if name.starts_with('#') || crate::sql::ddl_column_type::is_type_name_head(name) {
                return None;
            }
            Some((p.index, name.to_string()))
        })
        .collect()
}

/// 要素つき `CREATE SCHEMA` の要素 1 件（`CREATE TABLE`／`VIEW`／`SEQUENCE`）に現れる、未修飾の関係参照
/// （トークン添字と名前。作成名・構文語・CTE 名・解決済みの内部キーを除く）。`core::schema_elements` が、
/// 同じ文で先に作られる名前を新しい SCHEMA へ解決するために使う（位置判定は `search_path` の参照ゲートと共有。
/// 第 2 の走査器は作らない。Issue #3286）。`skip` は既に解決済みの位置。
pub(crate) fn element_relation_refs(tokens: &[Token], skip: &[usize]) -> Vec<(usize, String)> {
    relation_refs(tokens, skip, false)
        .into_iter()
        .filter(|r| !r.is_index)
        .map(|r| (r.index, r.name))
        .collect()
}

/// `DROP`／`ALTER`／`REFRESH` の `[MATERIALIZED] VIEW`・`SEQUENCE`・`INDEX`・`TYPE` の対象名。
/// `public` が見えないセッションが共有 `public` のビューなどを取り違えて落とさないよう、
/// 参照として扱う（fail-closed。`IF EXISTS` でも拒否する。ADR §10 の意図的な差）。
fn object_ddl_names(tokens: &[Token]) -> Vec<(usize, GateRef)> {
    let word = |i: usize| match tokens.get(i) {
        Some(Token::Ident(w)) => Some(w.as_str()),
        _ => None,
    };
    let is = |i: usize, k: &str| word(i).is_some_and(|w| w.eq_ignore_ascii_case(k));
    if !(is(0, "DROP") || is(0, "ALTER") || is(0, "REFRESH")) {
        return Vec::new();
    }
    let mut i = 1;
    if is(i, "MATERIALIZED") {
        i += 1;
    }
    if !(is(i, "VIEW") || is(i, "SEQUENCE") || is(i, "INDEX") || is(i, "TYPE")) {
        return Vec::new();
    }
    let is_index = is(i, "INDEX");
    let is_type = is(i, "TYPE");
    i += 1;
    if is(i, "CONCURRENTLY") {
        i += 1;
    }
    if is(i, "IF") && is(i + 1, "EXISTS") {
        i += 2;
    }
    let mut out = Vec::new();
    while let Some(name) = tokens
        .get(i)
        .and_then(crate::sql::relation_name::unqualified_ident_name)
    {
        out.push((
            i,
            GateRef {
                index: i,
                name: name.to_string(),
                is_index,
                is_type,
            },
        ));
        if matches!(tokens.get(i + 1), Some(Token::Punct(','))) {
            i += 2;
        } else {
            break;
        }
    }
    out
}

/// 文が DDL 実行権限ゲート（`42501`）の対象になりうる先頭か。権限の無いセッションが存在判定より
/// 前に `42501` を受け取る契約を保つため、参照ゲートはこの形を飛ばす。
fn is_ddl_head(tokens: &[Token]) -> bool {
    matches!(
        tokens.first(),
        Some(Token::Ident(w)) if ["CREATE", "DROP", "ALTER", "REFRESH"]
            .iter()
            .any(|k| w.eq_ignore_ascii_case(k))
    )
}

/// 文が `GRANT`／`REVOKE` か（[`check_unqualified_refs`] が現在ロール未束縛のセッションで飛ばす）。
fn is_grant_head(tokens: &[Token]) -> bool {
    matches!(
        tokens.first(),
        Some(Token::Ident(w)) if w.eq_ignore_ascii_case("GRANT") || w.eq_ignore_ascii_case("REVOKE")
    )
}

/// 未修飾名の参照ゲート（[`check_unqualified_refs`]）と `search_path` の解決（[`resolve_path_refs`]）が
/// 共有する免除条件。真なら、この文では未修飾名を一切解決も検出もしない。
///
/// 免除するのは、権限の無い主体が `42501` より先に状態依存の応答（名前解決の結果）を受け取らないための形
/// （SQL-40・Issue #2236）と、関係を参照しない文である。
/// - DDL 実行権限の無いセッションの DDL 先頭（`ALTER ... OWNER TO` と `REFRESH MATERIALIZED VIEW`〔Issue #4665〕は
///   束縛ロールが所有者・`MAINTAIN` の経路で実行できるので、運用者権限も束縛ロールも無いセッションだけを免除する。
///   `REFRESH` の解決の失敗は、入口が `42501` に揃える〔`core.rs` の `mask_refresh_name_error`〕）
/// - 現在ロールが未束縛の `GRANT`／`REVOKE`
/// - `SET`／`RESET`／`SHOW`（設定値を文種と誤解釈して関係名として走査しない）
fn gate_exempt(session: &SessionState, tokens: &[Token]) -> bool {
    if is_ddl_head(tokens)
        && crate::sql::ddl::require_ddl_permission(session).is_err()
        && !((crate::sql::allowlist::is_alter_owner_statement(tokens)
            || crate::sql::allowlist::is_refresh_materialized_view_statement(tokens))
            && crate::sql::privilege_gate::bound_principal(session).is_ok())
    {
        return true;
    }
    if is_grant_head(tokens) && crate::sql::privilege_gate::bound_principal(session).is_err() {
        return true;
    }
    matches!(
        tokens.first(),
        Some(Token::Ident(w)) if ["SET", "RESET", "SHOW"].iter().any(|k| w.eq_ignore_ascii_case(k))
    )
}

/// `public` が見えない `search_path` のセッションで、未修飾のテーブル参照が一時表以外なら `42P01` に
/// する参照ゲート。実効 path に `public` が含まれる（既定の）セッションは何もせず、トークン走査もしない。
///
/// 自テナントの SCHEMA に解決される参照は [`resolve_path_refs`] が先に内部キーへ置換する（`#` 始まりの
/// 名前は本ゲートが数えない）ため、ここで `42P01` になるのはどの要素にも無い名前だけ。カタログを引かない
/// ので存在オラクルにならない。エラーは利用者が書いた名前だけを含む。`skip` は準備済み文で `public.` 修飾を
/// 外した位置。
pub(crate) fn check_unqualified_refs(
    session: &SessionState,
    tokens: &[Token],
    skip: &[usize],
) -> Result<(), SqlSurfaceError> {
    if !session.search_path_hides_public() {
        return Ok(());
    }
    if gate_exempt(session, tokens) {
        return Ok(());
    }
    let temp = session.temp_tables();
    for r in unqualified_relation_refs(tokens, skip) {
        // 索引名は一時表名の集合ではなく一時 DB の索引カタログで照会する（一時表の索引に対する
        // `DROP INDEX` を `42P01` で先に拒否しない）。照会に失敗したら存在しない側（fail-closed）。
        // 型に一時版は無いため、一時表と同名でも型の参照は通さない（Issue #3288）。
        let temp_hit = if r.is_type {
            false
        } else if r.is_index {
            temp_index_exists(session, &r.name)
        } else {
            temp.contains(&r.name)
        };
        if temp_hit {
            continue;
        }
        return Err(SqlSurfaceError::undefined_table(r.name));
    }
    // 列型の位置の未修飾の型名（Issue #3289）。自テナントの SCHEMA に解決される型は [`resolve_path_refs`] が先に
    // 内部キーへ置換するため（`#` 始まりは数えない）、ここで残るのは path のどこにも無い名前だけ。`public` が
    // 隠れている以上 public の型へ黙って落とさず `42704` にする（`DROP TYPE` の `42P01` とは異なる。型の
    // 作成・削除は relation と同じ判定、列型は PostgreSQL と同じ型未定義の分類）。カタログは引かない。
    if let Some((_, name)) = column_type_refs(tokens, skip).into_iter().next() {
        return Err(SqlSurfaceError::UndefinedType { name });
    }
    Ok(())
}

/// セッションの一時 DB に同名の索引があるか（未生成・照会失敗は `false`）。
fn temp_index_exists(session: &SessionState, name: &str) -> bool {
    session
        .temp_rows_arc()
        .and_then(|store| store.core().ok().map(|c| c.has_index_named(name)))
        .unwrap_or(false)
}

/// 解決する名前の種別（存在判定の名前空間）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NameKind {
    /// 表・ビュー・matview・SEQUENCE（relation の名前空間）。
    Relation,
    /// 索引（`DROP INDEX`／`ALTER INDEX` の対象名）。
    Index,
    /// `nextval('q')` 等の文字列引数（SEQUENCE だけ）。
    Sequence,
    /// ENUM 型（`DROP TYPE` の対象名。表・ビューとは別の名前空間。Issue #3288）。
    Type,
}

/// 未修飾名の解決（[`resolve_path_refs`]）が使うカタログ照会。呼び出し元（`core::EngineCore`）が
/// 自テナントに束縛して組み立てる。他テナントを引く経路はここに存在しない。
pub(crate) struct PathLookup<'a> {
    /// 自テナントの SCHEMA の内部 ID。USAGE が無い SCHEMA と存在しない名前は `None`（飛ばす）。
    pub schema_id: &'a dyn Fn(&str) -> Result<Option<u64>, SqlSurfaceError>,
    /// 作成先の判定用。自テナントの SCHEMA の内部 ID。USAGE が無い SCHEMA は飛ばさず `42501`、他テナント・
    /// 不在は `None`（作成先は飛ばさない。設計記録 K4。[`creation_target`] の probe と同じ規則）。
    pub creation_schema_id: &'a dyn Fn(&str) -> Result<Option<u64>, SqlSurfaceError>,
    /// `key`（裸の名前または内部キー）が `kind` の名前空間に存在するか。
    pub exists: &'a dyn Fn(&str, NameKind) -> Result<bool, SqlSurfaceError>,
}

/// [`resolve_path_refs`] の結果。
#[derive(Debug, Default)]
pub(crate) struct PathResolution {
    /// 内部キーへ置き換えるトークン（添字, 置換後）。関係位置と SEQUENCE 文字列引数の両方を含む。
    pub rewrites: Vec<(usize, Token)>,
    /// 関係位置の参照が 1 件でもテナント SCHEMA に解決されたか。
    pub relation_in_schema: bool,
    /// 構文エラー `42601` に劣後して返す解決エラー（`public` が隠れた path で見つからない
    /// SEQUENCE 文字列引数。判定順 `42601` → `42P01`）。
    pub deferred_error: Option<SqlSurfaceError>,
}

/// path を展開した 1 要素。
#[derive(Debug, Clone, Copy)]
enum PathSlot {
    Public,
    Schema(u64),
}

/// 未修飾名が解決された先。
enum Placement {
    Public,
    InSchema(String),
    Missing,
}

/// path の要素を先頭から見て `name` の置き場所を決める。`public` は裸の名前、自テナントの SCHEMA は
/// 内部キー（`#<id>.<name>`）で存在を引く。どちらにも無ければ [`Placement::Missing`]（書き換えない）。
fn find_in_slots(
    slots: &[PathSlot],
    name: &str,
    kind: NameKind,
    lookup: &PathLookup<'_>,
) -> Result<Placement, SqlSurfaceError> {
    for slot in slots {
        match slot {
            PathSlot::Public => {
                if (lookup.exists)(name, kind)? {
                    return Ok(Placement::Public);
                }
            }
            PathSlot::Schema(schema_id) => {
                let key = RelationKey::InSchema {
                    schema_id: *schema_id,
                    name: name.to_string(),
                }
                .encode();
                if (lookup.exists)(&key, kind)? {
                    return Ok(Placement::InSchema(key));
                }
            }
        }
    }
    Ok(Placement::Missing)
}

/// 未修飾の読み取り名を `search_path` の要素順に引き、自テナントの SCHEMA に解決される位置を内部キー
/// （`#<schema_id>.<name>`。修飾名 `q1.x` の解決後と同じ形）への置換として返す（TABLE-27・Issue #3195、
/// ADR D5）。トークン列は書き換えない。呼び出し元は `core::EngineCore::parse_tokens_gated` の先頭
/// （権限ゲート・一時表の振り分けより前）と、拡張クエリの Parse・Bind・Describe の検出。
///
/// - 一時表は最優先（暗黙の `pg_temp`）で、一時表に当たる名前は解決しない。
/// - 要素は順に見る。`public` は裸の名前が在れば `public`、自テナントの可視 SCHEMA は内部キーが在れば
///   そこ。`pg_temp`・組み込み SCHEMA・不在・USAGE の無い SCHEMA・`$user` 未設定は飛ばす。
/// - どれにも無い名前は書き換えない。`public` が隠れていれば後段の参照ゲートが固定文言で `42P01` にする。
/// - [`gate_exempt`] の形は解決も検出もしない。
/// - 自テナントの SCHEMA が path に 1 つも無ければ関係名のカタログ照会をしない（既定の path で SCHEMA が
///   無いテナントは、文ごとに `$user` の SCHEMA 1 件の get だけが増える）。
///
/// `skip` は準備済み文で `public.` 修飾を外した位置。存在オラクルにならない: 照会は
/// `(自テナント, 名前)` だけで、エラー文言は利用者が書いた名前だけを含む。
pub(crate) fn resolve_path_refs(
    session: &SessionState,
    tokens: &[Token],
    skip: &[usize],
    lookup: &PathLookup<'_>,
) -> Result<PathResolution, SqlSurfaceError> {
    resolve_path_refs_inner(session, tokens, skip, lookup, false)
}

/// [`resolve_path_refs`] に作成系 DDL の作成対象名の解決（[`resolve_creation_name`]。Issue #3196）を加えた版。
/// 通常（単純クエリ）の 1 文の解析入口（`core::EngineCore::parse_tokens_gated`）と、拡張クエリのセッション対応の
/// Parse・再解決（Issue #3197）が使う。
pub(crate) fn resolve_statement_refs(
    session: &SessionState,
    tokens: &[Token],
    skip: &[usize],
    lookup: &PathLookup<'_>,
) -> Result<PathResolution, SqlSurfaceError> {
    resolve_path_refs_inner(session, tokens, skip, lookup, true)
}

fn resolve_path_refs_inner(
    session: &SessionState,
    tokens: &[Token],
    skip: &[usize],
    lookup: &PathLookup<'_>,
    with_creation: bool,
) -> Result<PathResolution, SqlSurfaceError> {
    let mut out = PathResolution::default();
    let hides_public = session.search_path_hides_public();
    if !(session.search_path_may_hold_tenant_schema() || hides_public)
        || gate_exempt(session, tokens)
        // 要素つき `CREATE SCHEMA`（Issue #3286。設計記録 D8）: 要素の解決は実行腕だけが行う。
        || crate::sql::allowlist::is_create_schema_statement(tokens)
    {
        return Ok(out);
    }
    // 作成対象名の解決。自己参照 `REFERENCES <作成名>` の位置は通常の照会から外し、作成先に合わせる。
    let mut skip_with_self: Vec<usize> = skip.to_vec();
    if with_creation {
        if let Some(c) = resolve_creation_name(session, tokens, lookup)? {
            skip_with_self.extend(c.self_refs.iter().copied());
            if let Some(key) = c.key {
                out.rewrites.push((c.index, Token::Ident(key.clone())));
                for i in c.self_refs {
                    out.rewrites.push((i, Token::Ident(key.clone())));
                }
            }
        }
    }
    let skip: &[usize] = &skip_with_self;
    let mut slots: Vec<PathSlot> = Vec::new();
    for elem in session.search_path().elems() {
        let Some(name) = expand_elem(session, elem) else {
            continue;
        };
        if name == PUBLIC {
            slots.push(PathSlot::Public);
        } else if is_builtin_schema_name(&name) || name == "pg_temp" {
            continue;
        } else if let Some(id) = (lookup.schema_id)(&name)? {
            slots.push(PathSlot::Schema(id));
        }
    }
    let has_schema = slots.iter().any(|s| matches!(s, PathSlot::Schema(_)));
    if has_schema {
        let temp = session.temp_tables();
        // 同じ名前の再照会を避ける（種別ごと）。
        let mut seen: Vec<(String, NameKind, Option<String>)> = Vec::new();
        for r in relation_refs(tokens, skip, false) {
            let kind = if r.is_type {
                NameKind::Type
            } else if r.is_index {
                NameKind::Index
            } else {
                NameKind::Relation
            };
            // 型に一時版は無い（一時表と同名でも型の名前空間で引く）。
            let temp_hit = match kind {
                NameKind::Type => false,
                NameKind::Index => temp_index_exists(session, &r.name),
                _ => temp.contains(&r.name),
            };
            if temp_hit {
                continue;
            }
            let key = match seen.iter().find(|(n, k, _)| *n == r.name && *k == kind) {
                Some((_, _, key)) => key.clone(),
                None => {
                    let key = match find_in_slots(&slots, &r.name, kind, lookup)? {
                        Placement::InSchema(key) => Some(key),
                        Placement::Public | Placement::Missing => None,
                    };
                    seen.push((r.name.clone(), kind, key.clone()));
                    key
                }
            };
            if let Some(key) = key {
                out.rewrites.push((r.index, Token::Ident(key)));
                out.relation_in_schema = true;
            }
        }
    }
    // 列型の位置の未修飾の型名（Issue #3289）。path の順に型の名前空間で引き、自テナントの SCHEMA の型に
    // 当たれば内部キーへ置き換える（`public` の型・不在は書き換えない。不在は実行段が `42704`）。
    if has_schema {
        let mut seen_types: Vec<(String, Option<String>)> = Vec::new();
        for (index, name) in column_type_refs(tokens, skip) {
            let key = match seen_types.iter().find(|(n, _)| *n == name) {
                Some((_, key)) => key.clone(),
                None => {
                    let key = match find_in_slots(&slots, &name, NameKind::Type, lookup)? {
                        Placement::InSchema(key) => Some(key),
                        Placement::Public | Placement::Missing => None,
                    };
                    seen_types.push((name.clone(), key.clone()));
                    key
                }
            };
            if let Some(key) = key {
                out.rewrites.push((index, Token::Ident(key)));
            }
        }
    }
    // `nextval('q')`・`currval('q')`・`setval('q', ..)` の未修飾の文字列引数（regclass 相当）。
    for i in 0..tokens.len() {
        let is_call = matches!(tokens.get(i), Some(Token::Ident(w))
            if ["nextval", "currval", "setval"].iter().any(|k| w.eq_ignore_ascii_case(k)))
            && matches!(tokens.get(i.saturating_add(1)), Some(Token::Punct('(')));
        if !is_call {
            continue;
        }
        let lit_index = i.saturating_add(2);
        let Some(Token::StringLiteral(lit)) = tokens.get(lit_index) else {
            continue;
        };
        // 修飾名・不正な名前は従来の経路（解決器・構文検証）に任せる。
        if lit.contains('.') || crate::catalog::validate_identifier(lit).is_err() {
            continue;
        }
        match find_in_slots(&slots, lit, NameKind::Sequence, lookup)? {
            Placement::InSchema(key) => out.rewrites.push((lit_index, Token::Ident(key))),
            Placement::Public => {}
            Placement::Missing => {
                if hides_public && out.deferred_error.is_none() {
                    out.deferred_error = Some(SqlSurfaceError::undefined_table(lit.clone()));
                }
            }
        }
    }
    Ok(out)
}

/// トークン列へ [`PathResolution::rewrites`] を適用する（1 対 1 の置換だけ。文字列は組み立てない）。
pub(crate) fn apply_rewrites(tokens: &mut [Token], rewrites: Vec<(usize, Token)>) {
    for (i, t) in rewrites {
        if let Some(slot) = tokens.get_mut(i) {
            *slot = t;
        }
    }
}
/// 作成系 DDL の作成先。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CreateTarget {
    /// 共有の `public`（従来どおりの作成）。
    Public,
    /// 自テナントの SCHEMA（内部 ID。USAGE を確認済み。Issue #3196）。
    Schema(u64),
}

/// 作成先を `search_path` の先頭から判定する。`probe` は呼び出し元テナントの SCHEMA の照会
/// （自テナントに在り USAGE があれば `Some(内部 ID)`、他テナント・不在は `None`、USAGE が無ければ `42501`）。
///
/// - `public`: 従来どおり作成する。
/// - `pg_catalog`／`information_schema`／`pg_temp`: `0A000`（`pg_temp` は PostgreSQL では一時表になるため、
///   永続側へ黙って作らない）。
/// - 自テナントの既存 SCHEMA: [`CreateTarget::Schema`]（PostgreSQL と同じく `$user` が優先。ADR D5）。
/// - 存在しない名前（他テナントの SCHEMA を含む）・`$user` が未設定: 次の要素へ。
/// - どれも無ければ `3F000`（固定文言）。
pub(crate) fn creation_target(
    session: &SessionState,
    probe: &dyn Fn(&str) -> Result<Option<u64>, SqlSurfaceError>,
) -> Result<CreateTarget, SqlSurfaceError> {
    for elem in session.search_path().elems() {
        let Some(name) = expand_elem(session, elem) else {
            continue;
        };
        if name == PUBLIC {
            return Ok(CreateTarget::Public);
        }
        if is_builtin_schema_name(&name) || name == "pg_temp" {
            return Err(SqlSurfaceError::feature_not_supported(
                "creating relations in this schema is not supported",
            ));
        }
        if let Some(id) = probe(&name)? {
            return Ok(CreateTarget::Schema(id));
        }
    }
    Err(SqlSurfaceError::NoSchemaSelected)
}

/// [`resolve_creation_name`] の結果。
struct CreationResolution {
    /// 作成対象名のトークン添字。
    index: usize,
    /// 作成先が自テナントの SCHEMA のときの内部キー（`public` なら `None` で、名前は裸のまま）。
    key: Option<String>,
    /// 自己参照 `REFERENCES <作成名>` の位置（作成先に合わせて扱う。PostgreSQL では新しい表が path 上で先に見つかる）。
    self_refs: Vec<usize>,
}

/// 作成系 DDL（`CREATE TABLE`／`VIEW`／`SEQUENCE`／`TYPE`・CTAS）の未修飾の作成対象名を、`search_path` の先頭が
/// 自テナントの SCHEMA なら内部キー（`#<schema_id>.<name>`）へ置き換える対象として返す（Issue #3196）。
/// 修飾名 `q1.t` の解決後と同じトークン列になるので、以降の ACL・実行は修飾形と同じ経路に乗る。
///
/// 解決しない（`None`）形: 作成名が未修飾の `Ident` ではない・構文語と
/// 衝突する名前・作成先の判定が `42501`／`3F000`／`0A000` になる形。最後の 3 つは解析時には返さず、実行腕の
/// `require_creation_target` が同じエラーを（権限ゲート `42501` の後に）再現する。他の照会エラーは伝播する。
fn resolve_creation_name(
    session: &SessionState,
    tokens: &[Token],
    lookup: &PathLookup<'_>,
) -> Result<Option<CreationResolution>, SqlSurfaceError> {
    if !session.search_path_may_hold_tenant_schema()
        || !matches!(tokens.first(), Some(Token::Ident(w)) if w.eq_ignore_ascii_case("CREATE"))
    {
        return Ok(None);
    }
    // `CREATE TYPE <名> AS ENUM (..)`（Issue #3288）。型名は relation の位置走査に載らないため、3 語目を
    // 作成名として直接扱う。作成先の判定・書き換えは表・SEQUENCE と同じ（自己参照は無い）。
    if crate::sql::allowlist::is_create_type_statement(tokens) {
        let Some(Token::Ident(name)) = tokens.get(2) else {
            return Ok(None);
        };
        if name.starts_with('#') || crate::sql::relation_name::collides_with_syntax_word(name) {
            return Ok(None);
        }
        let target = match creation_target(session, lookup.creation_schema_id) {
            Ok(t) => t,
            Err(e) if ["42501", "3F000", "0A000"].contains(&e.wire_code()) => return Ok(None),
            Err(e) => return Err(e),
        };
        let key = match target {
            CreateTarget::Public => None,
            CreateTarget::Schema(schema_id) => Some(
                RelationKey::InSchema {
                    schema_id,
                    name: name.clone(),
                }
                .encode(),
            ),
        };
        return Ok(Some(CreationResolution {
            index: 2,
            key,
            self_refs: Vec::new(),
        }));
    }
    let walk = crate::sql::relation_name::relation_positions(tokens);
    // `IF NOT EXISTS` の `IF` も作成名の位置として数えられるため、構文語の `IF`（直後が `NOT`）は飛ばす。
    let is_if_clause = |i: usize| {
        matches!(tokens.get(i), Some(Token::Ident(w)) if w.eq_ignore_ascii_case("IF"))
            && matches!(tokens.get(i.saturating_add(1)),
                Some(Token::Ident(w)) if w.eq_ignore_ascii_case("NOT"))
    };
    let Some(pos) = walk
        .positions
        .iter()
        .find(|p| p.create_name && !is_if_clause(p.index))
    else {
        return Ok(None);
    };
    let Some(Token::Ident(name)) = tokens.get(pos.index) else {
        return Ok(None);
    };
    if name.starts_with('#') || crate::sql::relation_name::collides_with_syntax_word(name) {
        return Ok(None);
    }
    // 一時表の作成は pg_temp に作るので作成名は書き換えない（`key: None`）。ただし自己参照
    // `REFERENCES <同名>` は新しい一時表を指すため、path 前方の同名の永続表へ解決しないよう位置を返す。
    let is_temp = crate::sql::allowlist::is_create_temp_table_statement(tokens);
    let key = if is_temp {
        None
    } else {
        let target = match creation_target(session, lookup.creation_schema_id) {
            Ok(t) => t,
            Err(e) if ["42501", "3F000", "0A000"].contains(&e.wire_code()) => return Ok(None),
            Err(e) => return Err(e),
        };
        match target {
            CreateTarget::Public => None,
            CreateTarget::Schema(schema_id) => Some(
                RelationKey::InSchema {
                    schema_id,
                    name: name.clone(),
                }
                .encode(),
            ),
        }
    };
    // 自己参照 FK は `CREATE TABLE` の `REFERENCES <作成名>` だけ（ビュー・SEQUENCE には無い）。
    let create_table = tokens
        .iter()
        .take(4)
        .any(|t| matches!(t, Token::Ident(w) if w.eq_ignore_ascii_case("TABLE")));
    let mut self_refs = Vec::new();
    if create_table {
        for p in &walk.positions {
            if p.create_name || p.index == pos.index {
                continue;
            }
            let after_references = p
                .index
                .checked_sub(1)
                .and_then(|i| tokens.get(i))
                .is_some_and(
                    |t| matches!(t, Token::Ident(w) if w.eq_ignore_ascii_case("REFERENCES")),
                );
            if after_references && matches!(tokens.get(p.index), Some(Token::Ident(n)) if n == name)
            {
                self_refs.push(p.index);
            }
        }
    }
    Ok(Some(CreationResolution {
        index: pos.index,
        key,
        self_refs,
    }))
}

/// path の要素 1 件を正規化した SCHEMA 名へ展開する。`$user` は handshake が確定した username
/// だけから展開し（D6）、未設定なら `None`（飛ばす）。[`creation_target`] と
/// [`resolve_schema_functions`] が共有し、未修飾の作成先と `current_schema()` が別の展開規則で
/// ずれないようにする。
pub(crate) fn expand_elem(session: &SessionState, elem: &SearchPathElem) -> Option<String> {
    match elem {
        SearchPathElem::User => session.session_user().map(normalize_name),
        SearchPathElem::Name(n) => Some(n.clone()),
    }
}

/// `current_schema()`・`current_schemas()` の元になる、セッションのテナントで解決できる SCHEMA の
/// 並び（TABLE-27 (7)・Issue #1718）。内部キー・内部 ID は持たない（利用者が書いた名前を正規化した
/// ものだけ。D2）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SchemaFnValues {
    /// 実在する path 要素（重複除去済み。path の順）。
    explicit: Vec<String>,
    /// セッションに一時表があるか（暗黙の一時スキーマを `current_schemas(true)` に含める条件）。
    temp_visible: bool,
    /// `current_user` 等の値。未解決なら `None` で、束縛が当たると `identity_miss` に印が付く。
    identity: Option<SessionIdentity>,
    identity_miss: Rc<Cell<bool>>,
}

/// 文の束縛が要する、セッションから 1 回だけ解決する値。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SessionCalls {
    /// `current_schema()`・`current_schemas()`。
    pub(crate) schema: bool,
    /// 裸の `current_user` 等。
    pub(crate) identity: bool,
}

impl SessionCalls {
    pub(crate) fn any(self) -> bool {
        self.schema || self.identity
    }
}

impl std::ops::BitOr for SessionCalls {
    type Output = Self;
    fn bitor(self, other: Self) -> Self {
        Self {
            schema: self.schema || other.schema,
            identity: self.identity || other.identity,
        }
    }
}

impl std::iter::Sum for SessionCalls {
    fn sum<I: Iterator<Item = Self>>(iter: I) -> Self {
        iter.fold(Self::default(), |a, b| a | b)
    }
}

/// ロール名・ユーザー名の解決結果。解決できない理由は、値を束縛した文だけがエラーにする。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum IdentityName {
    Known(String),
    /// 束縛中のロール ID の行が無い（削除済み）。ユーザー名へは代替しない。
    RoleMissing,
    /// セッションに名前が無い、または値を固定できない文（`DECLARE`）。
    #[default]
    Unavailable,
}

/// 1 文の間だけ有効な、セッションの識別情報。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SessionIdentity {
    pub(crate) current_user: IdentityName,
    pub(crate) session_user: IdentityName,
    pub(crate) catalog: Option<String>,
}

impl SessionIdentity {
    /// `kind` の値。削除済みロールは `42501`、名前が無い・固定できない文脈は `0A000`。
    pub(crate) fn value(
        &self,
        kind: crate::sql::udf_call::ValueFunctionKind,
    ) -> Result<String, SqlSurfaceError> {
        use crate::sql::udf_call::ValueFunctionKind as K;
        let unsupported = || SqlSurfaceError::FeatureNotSupported {
            detail: format!("{} is not supported in this context", kind.as_sql()),
        };
        let name = match kind {
            K::CurrentUser | K::User | K::CurrentRole => &self.current_user,
            K::SessionUser => &self.session_user,
            K::CurrentCatalog => return self.catalog.clone().ok_or_else(unsupported),
            K::CurrentTimestamp
            | K::CurrentDate
            | K::CurrentTime
            | K::LocalTimestamp
            | K::LocalTime => return Err(unsupported()),
        };
        match name {
            IdentityName::Known(n) => Ok(n.clone()),
            IdentityName::RoleMissing => Err(SqlSurfaceError::InsufficientPrivilege),
            IdentityName::Unavailable => Err(unsupported()),
        }
    }
}

impl SchemaFnValues {
    /// 裸の `current_user` 等の値。解決していなければ印を付けて `None`。
    pub(crate) fn identity(&self) -> Option<&SessionIdentity> {
        if self.identity.is_none() {
            self.identity_miss.set(true);
        }
        self.identity.as_ref()
    }

    pub(crate) fn with_identity(mut self, identity: SessionIdentity) -> Self {
        self.identity = Some(identity);
        self
    }

    /// [`Self::identity`] が未解決の値に当たったかの印。
    pub(crate) fn identity_miss(&self) -> Rc<Cell<bool>> {
        Rc::clone(&self.identity_miss)
    }

    /// `current_schema()` の値（明示リストの先頭。無ければ `None`）。
    pub(crate) fn current(&self) -> Option<&str> {
        self.explicit.first().map(String::as_str)
    }

    /// `current_schemas(include_implicit)` の値。`true` は暗黙の要素を PostgreSQL と同じ規則で前置する。
    /// 暗黙の一時スキーマ（一時表があるとき）と `pg_catalog` は、明示リストに無い場合だけ
    /// 一時 → `pg_catalog` の順で先頭へ置き、明示されている場合は利用者が書いた位置を保持する。
    pub(crate) fn schemas(&self, include_implicit: bool) -> Vec<String> {
        let mut out = Vec::with_capacity(self.explicit.len().saturating_add(2));
        if include_implicit {
            let has = |n: &str| self.explicit.iter().any(|e| e == n);
            // 明示リストの `pg_temp` は一時表があるときだけ残る（resolve 側で判定済み）ため、
            // `has("pg_temp")` が真なら暗黙前置は不要（重複させず明示位置を保つ）。
            if self.temp_visible && !has("pg_temp") {
                out.push("pg_temp".to_string());
            }
            if !has("pg_catalog") {
                out.push("pg_catalog".to_string());
            }
        }
        out.extend(self.explicit.iter().cloned());
        out
    }
}

/// path を先頭から見て、セッションのテナントで実在する SCHEMA を集める。`probe` は
/// 呼び出し元テナントの SCHEMA 存在照会（`(テナント, 名前)` の 1 回の get。他テナントの SCHEMA は
/// 不在と同じく飛ばす。D4）。照会回数は path の要素数（上限 [`MAX_SEARCH_PATH_ELEMENTS`]）以下。
pub(crate) fn resolve_schema_functions(
    session: &SessionState,
    probe: &dyn Fn(&str) -> Result<bool, SqlSurfaceError>,
) -> Result<SchemaFnValues, SqlSurfaceError> {
    let temp_visible = !session.temp_tables().is_empty();
    let mut explicit: Vec<String> = Vec::new();
    for elem in session.search_path().elems() {
        let Some(name) = expand_elem(session, elem) else {
            continue;
        };
        if explicit.contains(&name) {
            continue;
        }
        let exists = match name.as_str() {
            PUBLIC | "pg_catalog" | "information_schema" => true,
            "pg_temp" => temp_visible,
            _ => probe(&name)?,
        };
        if exists {
            explicit.push(name);
        }
    }
    Ok(SchemaFnValues {
        explicit,
        temp_visible,
        identity: None,
        identity_miss: Rc::default(),
    })
}

/// `current_schema` 系の束縛へ値を渡すモード。
#[derive(Debug, Clone)]
pub(crate) enum SchemaFnMode {
    /// 実行用（probe 済みの値）。
    Values(SchemaFnValues),
    /// Describe 用（型だけ公告する。カタログを引かない）。
    TypesOnly,
    /// 値が未解決。束縛が 2 関数か `current_user` 等に当たったら印を付けて拒否し、呼び出し元が解決してやり直す。
    Unresolved(Rc<Cell<SessionCalls>>),
}

thread_local! {
    static SCHEMA_FN: RefCell<Option<(SchemaFnMode, bool)>> = const { RefCell::new(None) };
}

/// `current_schema` 系の値を現スレッドの束縛へ渡す RAII ガード。読み取り文と書き込み文の入口が張り、
/// スコープの無い文脈（DEFAULT・CHECK・索引・定義の本文等）は束縛が `0A000` で拒否する
/// （fail-closed）。drop で直前の値へ戻す（panic でも他文脈へ漏れない）。
pub(crate) struct SchemaFnScope {
    prev: Option<(SchemaFnMode, bool)>,
}

impl SchemaFnScope {
    fn replace(next: Option<(SchemaFnMode, bool)>) -> Self {
        let prev = SCHEMA_FN.with(|c| c.replace(next));
        SchemaFnScope { prev }
    }

    /// FROM のある文用。裸の `current_schema` は列参照のまま。
    pub(crate) fn enter(mode: SchemaFnMode) -> Self {
        Self::replace(Some((mode, false)))
    }

    /// FROM なし `SELECT` 用。裸の `current_schema` も値関数にする。
    pub(crate) fn enter_fromless(mode: SchemaFnMode) -> Self {
        Self::replace(Some((mode, true)))
    }

    /// 値が未解決のスコープと、束縛が当たったかの印。
    pub(crate) fn unresolved() -> (Self, Rc<Cell<SessionCalls>>) {
        let miss = Rc::new(Cell::new(SessionCalls::default()));
        let scope = Self::enter(SchemaFnMode::Unresolved(Rc::clone(&miss)));
        (scope, miss)
    }

    /// 外側の文の値を内側（ルーチン本体の文）へ漏らさないための区間。
    pub(crate) fn mask() -> Self {
        Self::replace(None)
    }
}

impl Drop for SchemaFnScope {
    fn drop(&mut self) {
        let prev = self.prev.take();
        SCHEMA_FN.with(|c| c.replace(prev));
    }
}

/// 現スレッドのスコープのモード（無ければ `None`）。
pub(crate) fn current_schema_fn_mode() -> Option<SchemaFnMode> {
    SCHEMA_FN.with(|c| c.borrow().as_ref().map(|(m, _)| m.clone()))
}

/// 裸の `current_schema` を値関数として扱うスコープか。
pub(crate) fn schema_fn_bare_allowed() -> bool {
    SCHEMA_FN.with(|c| c.borrow().as_ref().is_some_and(|(_, bare)| *bare))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::lexer::tokenize;

    fn names(sql: &str) -> Vec<String> {
        unqualified_relation_refs(&tokenize(sql).expect("lex"), &[])
            .into_iter()
            .map(|r| r.name)
            .collect()
    }

    /// path の要素がすべて実在し一時表があるときも、要素数は上限を超えない。
    #[test]
    fn current_schemas_length_is_bounded() {
        let values = SchemaFnValues {
            explicit: (0..MAX_SEARCH_PATH_ELEMENTS)
                .map(|i| format!("s{i}"))
                .collect(),
            temp_visible: true,
            identity: None,
            identity_miss: Rc::default(),
        };
        assert_eq!(values.schemas(true).len(), MAX_CURRENT_SCHEMAS_ITEMS);
    }

    #[test]
    fn recursive_cte_self_reference_is_not_a_relation_ref() {
        let sql = "WITH RECURSIVE docs(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM docs WHERE n<3) \
                   SELECT n FROM docs";
        assert!(names(sql).is_empty());
        // 非再帰 CTE の本文の同名参照は実テーブルのまま数える。
        let sql = "WITH docs AS (SELECT 1 FROM docs) SELECT * FROM docs";
        assert_eq!(names(sql), vec!["docs".to_string()]);
    }

    #[test]
    fn default_value_displays_as_user_then_public() {
        assert_eq!(SearchPath::default().display(), "\"$user\", public");
    }

    #[test]
    fn elements_are_normalized_and_quoted_for_display() {
        let p = SearchPath::new(vec![
            SearchPathElem::from_ident("PUBLIC").unwrap(),
            SearchPathElem::from_ident("MySchema").unwrap(),
            SearchPathElem::from_literal("a_b").unwrap(),
            SearchPathElem::from_literal("$user").unwrap(),
        ])
        .unwrap();
        assert_eq!(p.display(), "public, \"MySchema\", a_b, \"$user\"");
    }

    #[test]
    fn literal_elements_must_be_plain_names() {
        for bad in ["", "a,b", "a b", "1x", "a-b"] {
            assert!(SearchPathElem::from_literal(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn limits_are_enforced_before_allocation() {
        let long = "x".repeat(MAX_SEARCH_PATH_ELEMENT_BYTES + 1);
        assert!(SearchPathElem::from_ident(&long).is_err());
        assert!(SearchPathElem::from_ident(&"x".repeat(MAX_SEARCH_PATH_ELEMENT_BYTES)).is_ok());
        let many = vec![SearchPathElem::Name("a".to_string()); MAX_SEARCH_PATH_ELEMENTS + 1];
        assert!(SearchPath::new(many).is_err());
        assert!(SearchPath::new(Vec::new()).is_err());
    }

    #[test]
    fn pg_temp_after_public_is_rejected_but_before_is_accepted() {
        let temp = SearchPathElem::from_ident("pg_temp").unwrap();
        let public = SearchPathElem::from_ident("public").unwrap();
        assert!(SearchPath::new(vec![temp.clone(), public.clone()]).is_ok());
        assert!(SearchPath::new(vec![public, temp]).is_err());
    }

    #[test]
    fn pg_temp_after_expanded_user_public_is_rejected() {
        let temp = SearchPathElem::from_ident("pg_temp").unwrap();
        let elems = vec![SearchPathElem::User, temp];
        assert!(SearchPath::new_for_user(elems.clone(), Some("public")).is_err());
        assert!(SearchPath::new_for_user(elems.clone(), Some("alice")).is_ok());
        assert!(SearchPath::new_for_user(elems, None).is_ok());
    }

    #[test]
    fn hides_public_depends_on_user_expansion() {
        let p = SearchPath::new(vec![SearchPathElem::User]).unwrap();
        assert!(p.hides_public(None));
        assert!(p.hides_public(Some("alice")));
        assert!(!p.hides_public(Some("Public")));
        assert!(!SearchPath::default().hides_public(None));
    }

    #[test]
    fn refs_cover_relation_positions_and_skip_syntax_words_and_functions() {
        assert_eq!(names("SELECT * FROM t"), vec!["t"]);
        assert_eq!(
            names("SELECT * FROM a JOIN b ON a.id = b.id"),
            vec!["a", "b"]
        );
        assert_eq!(names("DROP TABLE IF EXISTS t"), vec!["t"]);
        assert_eq!(names("INSERT INTO t (a) VALUES (1)"), vec!["t"]);
        assert_eq!(
            names("SELECT * FROM generate_series(1, 3)"),
            Vec::<String>::new()
        );
        assert_eq!(names("SELECT 1"), Vec::<String>::new());
        assert_eq!(
            names("WITH c AS (SELECT * FROM t) SELECT * FROM c"),
            vec!["t"]
        );
        assert_eq!(names("CREATE TABLE u (id INT)"), Vec::<String>::new());
        assert_eq!(names("DROP VIEW IF EXISTS v"), vec!["v"]);
        assert_eq!(names("REFRESH MATERIALIZED VIEW m"), vec!["m"]);
    }

    #[test]
    fn cte_name_hides_only_where_visible() {
        // 非再帰 CTE は自身の本文から見えない（同名の実リレーションを読む）。
        assert_eq!(
            names("WITH t AS (SELECT id FROM t) SELECT id FROM t"),
            vec!["t"]
        );
        // 先行する CTE は後続の本文から見える。後続は先行の本文から見えない。
        assert_eq!(
            names("WITH a AS (SELECT 1 FROM b), b AS (SELECT 1 FROM a) SELECT * FROM b"),
            vec!["b"]
        );
        // CTE の外側（サブクエリの WITH の外）では見えない。
        assert_eq!(
            names("SELECT * FROM (WITH c AS (SELECT 1 FROM x) SELECT * FROM c) s, c"),
            vec!["x", "c"]
        );
    }

    #[test]
    fn syntax_word_named_tables_are_gated_but_keywords_are_not() {
        assert_eq!(names("SELECT * FROM temp"), vec!["temp"]);
        assert_eq!(names("SELECT * FROM \"values\""), vec!["values"]);
        assert_eq!(names("INSERT INTO if (a) VALUES (1)"), vec!["if"]);
        assert_eq!(names("DROP TABLE IF EXISTS t"), vec!["t"]);
        assert_eq!(names("DELETE FROM ONLY t"), vec!["t"]);
        assert_eq!(names("TRUNCATE TABLE ONLY t"), vec!["t"]);
        // `LOCK TABLE` の `TABLE` は構文語（Issue #1958）。
        assert_eq!(names("LOCK TABLE t"), vec!["t"]);
        assert_eq!(names("LOCK TABLE ONLY a, b IN SHARE MODE"), vec!["a", "b"]);
        assert_eq!(names("LOCK t"), vec!["t"]);
        assert_eq!(names("SELECT * FROM a, LATERAL f(a.x)"), vec!["a"]);
        assert_eq!(
            names("INSERT INTO t (a) VALUES (1) ON CONFLICT (a) DO UPDATE SET a = 2"),
            vec!["t"]
        );
    }

    fn marked_names(sql: &str) -> Vec<String> {
        let toks = crate::sql::lexer::tokenize_marked(sql).expect("lex");
        unqualified_relation_refs(&toks, &[])
            .into_iter()
            .map(|r| r.name)
            .collect()
    }

    #[test]
    fn quoted_identifier_tokens_are_gated() {
        assert_eq!(marked_names("DROP TABLE \"null\""), vec!["null"]);
        assert_eq!(marked_names("SELECT * FROM \"true\""), vec!["true"]);
        assert_eq!(marked_names("DROP VIEW \"null\""), vec!["null"]);
    }

    #[test]
    fn syntax_word_alias_does_not_open_a_relation_list() {
        assert_eq!(
            names("SELECT 1 AS truncate, id FROM public.t LIMIT 5"),
            Vec::<String>::new()
        );
        assert_eq!(names("SELECT 1 AS truncate, id FROM a, b"), vec!["a", "b"]);
        assert_eq!(names("TRUNCATE a, b"), vec!["a", "b"]);
    }

    #[test]
    fn syntax_word_named_column_does_not_open_a_relation() {
        assert_eq!(
            names("SELECT \"update\" AS x FROM public.t LIMIT 5"),
            Vec::<String>::new()
        );
        assert_eq!(names("SELECT \"join\" AS x, \"only\" y FROM a"), vec!["a"]);
    }

    #[test]
    fn introducer_words_after_quoted_expression_words_still_open_a_relation() {
        // カンマの直後でも表参照リストの中の `ONLY` は構文語（対象表は参照）。
        assert_eq!(names("TRUNCATE a, ONLY b"), vec!["a", "b"]);
        assert_eq!(names("TRUNCATE public.a, ONLY b"), vec!["b"]);
        assert_eq!(names("TRUNCATE a, ONLY b, ONLY c"), vec!["a", "b", "c"]);
        // SELECT の `FROM` 句では `ONLY` は構文語ではなく関係名（実表 `only` の可能性を残す）。
        assert_eq!(
            names("SELECT id FROM a, ONLY b LIMIT 5"),
            vec!["a", "ONLY", "b"]
        );
        // 直前が式の語に見える引用付き識別子（表名・索引名・別名）でも、導入語の後の表名は残る。
        assert_eq!(names("CREATE INDEX \"is\" ON t (a)"), vec!["t"]);
        assert_eq!(names("CREATE INDEX \"in\" ON t (a)"), vec!["t"]);
        assert_eq!(
            names("SELECT id FROM \"in\" JOIN b ON x.id = b.id"),
            vec!["in", "b"]
        );
        assert_eq!(
            names("SELECT id FROM a \"is\" JOIN b ON x.id = b.id"),
            vec!["a", "b"]
        );
        // 式の位置の引用付き構文語列名は従来どおり関係を導かない。
        assert_eq!(
            names("SELECT id FROM a WHERE \"join\" IS NULL AND \"only\" IS NULL LIMIT 5"),
            vec!["a"]
        );
        assert_eq!(
            names("SELECT id FROM a ORDER BY b, \"only\" DESC LIMIT 5"),
            vec!["a"]
        );
    }

    #[test]
    fn quoted_cte_names_are_excluded() {
        assert_eq!(
            marked_names("WITH \"null\" AS (SELECT 1) SELECT * FROM \"null\""),
            Vec::<String>::new()
        );
        assert_eq!(
            marked_names("WITH \"true\" AS (SELECT 1) SELECT * FROM \"true\", u"),
            vec!["u"]
        );
    }

    /// SQL-40・Issue #1965: `GRANT`／`REVOKE` の参照ゲートは現在ロール未束縛のセッションでは飛ばす
    /// （`42501` が `42P01` より先）。束縛済みなら表名だけを対象にし、ロール名は走査しない。
    #[test]
    fn grant_revoke_gate_is_skipped_only_for_unbound_sessions() {
        let hidden = || {
            let mut s = SessionState::default();
            s.set_search_path(
                SearchPath::new(vec![SearchPathElem::from_ident("elsewhere").unwrap()]).unwrap(),
            )
            .expect("path");
            s
        };
        let toks = tokenize("GRANT SELECT ON t TO alice").expect("lex");
        let unbound = hidden();
        assert!(check_unqualified_refs(&unbound, &toks, &[]).is_ok());
        let mut bound = hidden();
        bound.bind_role_ids(1, 1);
        let err = check_unqualified_refs(&bound, &toks, &[]).expect_err("hidden public");
        assert_eq!(err.wire_code(), "42P01");
        assert_eq!(
            names("REVOKE SELECT (a) ON t, u FROM alice, bob"),
            vec!["t", "u"]
        );
        assert_eq!(names("GRANT r1 TO r2"), Vec::<String>::new());
    }

    /// モック lookup: SCHEMA 名 → ID と、存在するキーの集合。照会回数を数える。
    struct Mock {
        schemas: Vec<(&'static str, u64)>,
        keys: Vec<&'static str>,
        calls: std::cell::Cell<usize>,
    }

    impl Mock {
        fn new(schemas: &[(&'static str, u64)], keys: &[&'static str]) -> Self {
            Self {
                schemas: schemas.to_vec(),
                keys: keys.to_vec(),
                calls: std::cell::Cell::new(0),
            }
        }

        fn run(
            &self,
            session: &SessionState,
            sql: &str,
        ) -> Result<PathResolution, SqlSurfaceError> {
            let toks = tokenize(sql).expect("lex");
            let schema_id = |n: &str| {
                self.calls.set(self.calls.get() + 1);
                Ok(self.schemas.iter().find(|(s, _)| *s == n).map(|(_, i)| *i))
            };
            let exists = |k: &str, _kind: NameKind| {
                self.calls.set(self.calls.get() + 1);
                Ok(self.keys.contains(&k))
            };
            resolve_path_refs(
                session,
                &toks,
                &[],
                &PathLookup {
                    schema_id: &schema_id,
                    creation_schema_id: &schema_id,
                    exists: &exists,
                },
            )
        }
    }

    fn session_with(path: &[&str]) -> SessionState {
        let mut s = SessionState::default();
        let elems = path
            .iter()
            .map(|n| SearchPathElem::from_ident(n).unwrap())
            .collect();
        s.set_search_path(SearchPath::new(elems).unwrap())
            .expect("path");
        s
    }

    fn rewritten(r: &PathResolution) -> Vec<(usize, String)> {
        r.rewrites
            .iter()
            .map(|(i, t)| match t {
                Token::Ident(k) => (*i, k.clone()),
                other => panic!("unexpected token {other:?}"),
            })
            .collect()
    }

    /// Issue #3195: path の要素順に解決し、先に見つかった SCHEMA（または public）が勝つ。
    #[test]
    fn resolves_in_path_order() {
        let m = Mock::new(&[("q1", 7)], &["t", "#7.t", "u"]);
        let r = m
            .run(&session_with(&["q1", "public"]), "SELECT id FROM t")
            .unwrap();
        assert_eq!(rewritten(&r), vec![(3, "#7.t".to_string())]);
        assert!(r.relation_in_schema);
        // public が先なら public（書き換えない）。
        let r = m
            .run(&session_with(&["public", "q1"]), "SELECT id FROM t")
            .unwrap();
        assert!(r.rewrites.is_empty());
        // public に無い名前は後ろの SCHEMA。
        let m2 = Mock::new(&[("q1", 7)], &["#7.u"]);
        let r = m2
            .run(&session_with(&["public", "q1"]), "SELECT id FROM u")
            .unwrap();
        assert_eq!(rewritten(&r), vec![(3, "#7.u".to_string())]);
    }

    /// どこにも無い名前・不在の SCHEMA・組み込み要素は書き換えない（後段のゲートが `42P01`）。
    #[test]
    fn missing_names_and_builtin_elements_are_left_alone() {
        let m = Mock::new(&[("q1", 7)], &["#7.t"]);
        let r = m
            .run(
                &session_with(&["pg_catalog", "nosuch", "q1"]),
                "SELECT id FROM t, zzz",
            )
            .unwrap();
        assert_eq!(rewritten(&r).len(), 1);
        // 自テナントの SCHEMA が 1 つも無い path は関係名のカタログを引かない。
        let m = Mock::new(&[], &["t"]);
        let r = m
            .run(&session_with(&["nosuch", "public"]), "SELECT id FROM t")
            .unwrap();
        assert!(r.rewrites.is_empty());
        assert_eq!(m.calls.get(), 1, "only the schema probe for `nosuch`");
        // 既定の path で username 未設定、または組み込みだけなら一切引かない。
        let m = Mock::new(&[("q1", 7)], &["#7.t"]);
        let _ = m.run(&SessionState::default(), "SELECT id FROM t").unwrap();
        let _ = m
            .run(&session_with(&["pg_catalog", "public"]), "SELECT id FROM t")
            .unwrap();
        assert_eq!(m.calls.get(), 0);
    }

    /// CTE 名・解決済みの内部キー・一時表は解決の対象にしない。
    #[test]
    fn cte_internal_keys_and_temp_tables_are_not_resolved() {
        let m = Mock::new(&[("q1", 7)], &["#7.c", "#7.t"]);
        let s = session_with(&["q1"]);
        let r = m.run(&s, "WITH c AS (SELECT 1) SELECT id FROM c").unwrap();
        assert!(r.rewrites.is_empty());
        let mut toks = tokenize("SELECT id FROM t").expect("lex");
        if let Some(slot) = toks.get_mut(3) {
            *slot = Token::Ident("#7.t".to_string());
        }
        let r = resolve_path_refs(
            &s,
            &toks,
            &[],
            &PathLookup {
                schema_id: &|_| Ok(Some(7)),
                creation_schema_id: &|_| Ok(Some(7)),
                exists: &|_, _| Ok(true),
            },
        )
        .unwrap();
        assert!(r.rewrites.is_empty());
    }

    /// 権限の無い主体への `42501` を状態依存の応答より先に返す契約（免除）と、SET／SHOW の免除。
    #[test]
    fn exempt_statements_are_not_resolved() {
        let m = Mock::new(&[("q1", 7)], &["#7.t"]);
        // DDL 権限の無いセッションの DDL 先頭。
        let s = session_with(&["q1", "public"]);
        let r = m.run(&s, "DROP TABLE t").unwrap();
        assert!(r.rewrites.is_empty());
        let r = m.run(&s, "SET search_path TO truncate").unwrap();
        assert!(r.rewrites.is_empty());
        assert_eq!(m.calls.get(), 0);
    }

    /// SEQUENCE の未修飾文字列引数: SCHEMA に解決されれば内部キーへ。public が隠れて見つからなければ
    /// 解決エラー（`42601` に劣後して返す）。
    #[test]
    fn sequence_literals_are_resolved_or_deferred() {
        let m = Mock::new(&[("q1", 7)], &["#7.q"]);
        let r = m
            .run(&session_with(&["q1", "public"]), "SELECT nextval('q')")
            .unwrap();
        assert_eq!(rewritten(&r), vec![(3, "#7.q".to_string())]);
        assert!(!r.relation_in_schema);
        let r = m
            .run(&session_with(&["q1"]), "SELECT nextval('nosuch')")
            .unwrap();
        assert_eq!(r.deferred_error.map(|e| e.wire_code()), Some("42P01"));
        // 修飾名は触らない。
        let r = m
            .run(&session_with(&["q1"]), "SELECT nextval('q1.q')")
            .unwrap();
        assert!(r.rewrites.is_empty() && r.deferred_error.is_none());
    }

    #[test]
    fn index_ddl_names_are_marked_as_index() {
        let toks = tokenize("DROP INDEX i").expect("lex");
        let refs = unqualified_relation_refs(&toks, &[]);
        assert_eq!(
            refs,
            vec![GateRef {
                index: 2,
                name: "i".to_string(),
                is_index: true,
                is_type: false,
            }]
        );
        let toks = tokenize("DROP VIEW v").expect("lex");
        assert!(!unqualified_relation_refs(&toks, &[])[0].is_index);
    }

    /// 作成系 DDL の解決（Issue #3196）用の lookup。`schemas` は USAGE のある自テナントの SCHEMA、
    /// `denied` は USAGE の無い SCHEMA（作成先の照会は `42501`）。
    fn run_stmt(
        session: &SessionState,
        sql: &str,
        schemas: &[(&'static str, u64)],
        denied: &[&'static str],
        keys: &[&'static str],
    ) -> Result<PathResolution, SqlSurfaceError> {
        let toks = tokenize(sql).expect("lex");
        let schema_id = |n: &str| Ok(schemas.iter().find(|(s, _)| *s == n).map(|(_, i)| *i));
        let creation = |n: &str| {
            if denied.contains(&n) {
                return Err(SqlSurfaceError::InsufficientPrivilege);
            }
            Ok(schemas.iter().find(|(s, _)| *s == n).map(|(_, i)| *i))
        };
        let exists = |k: &str, _kind: NameKind| Ok(keys.contains(&k));
        resolve_statement_refs(
            session,
            &toks,
            &[],
            &PathLookup {
                schema_id: &schema_id,
                creation_schema_id: &creation,
                exists: &exists,
            },
        )
    }

    /// 型の名前空間でだけ存在する名前（`kind` を見て答える `exists`）で解決する。
    fn run_stmt_kinded(
        session: &SessionState,
        sql: &str,
        schemas: &[(&'static str, u64)],
        exists_in: &[(&'static str, NameKind)],
    ) -> Result<PathResolution, SqlSurfaceError> {
        let toks = tokenize(sql).expect("lex");
        let schema_id = |n: &str| Ok(schemas.iter().find(|(s, _)| *s == n).map(|(_, i)| *i));
        let exists =
            |k: &str, kind: NameKind| Ok(exists_in.iter().any(|(n, x)| *n == k && *x == kind));
        resolve_statement_refs(
            session,
            &toks,
            &[],
            &PathLookup {
                schema_id: &schema_id,
                creation_schema_id: &schema_id,
                exists: &exists,
            },
        )
    }

    /// 未修飾の `DROP TYPE` は型の名前空間で path を引く（Issue #3288）。SCHEMA に同名の表しか無いときは
    /// 型として解決せず（共有 `public` の型を落とす PostgreSQL と同じ解決）、型が在れば内部キーへ書き換える。
    #[test]
    fn drop_type_resolves_in_the_type_namespace_only() {
        let s = ddl_session_with(&["q1", "public"]);
        let r = run_stmt_kinded(
            &s,
            "DROP TYPE mood",
            &[("q1", 7)],
            &[("#7.mood", NameKind::Type), ("mood", NameKind::Type)],
        )
        .unwrap();
        assert_eq!(rewritten(&r), vec![(2, "#7.mood".to_string())]);
        let r = run_stmt_kinded(
            &s,
            "DROP TYPE IF EXISTS mood",
            &[("q1", 7)],
            &[("#7.mood", NameKind::Type)],
        )
        .unwrap();
        assert_eq!(rewritten(&r), vec![(4, "#7.mood".to_string())]);
        // 同名の表だけが SCHEMA にある: 型としては解決しない。
        let r = run_stmt_kinded(
            &s,
            "DROP TYPE mood",
            &[("q1", 7)],
            &[("#7.mood", NameKind::Relation), ("mood", NameKind::Type)],
        )
        .unwrap();
        assert!(r.rewrites.is_empty());
    }

    /// 列型の位置の未修飾の型名は、型の名前空間で path を引き内部キーへ書き換える（Issue #3289）。組み込み型名・
    /// キャストの位置は引かない。SCHEMA が path に無い既定の path ではカタログを引かない。
    #[test]
    fn column_type_names_resolve_in_the_type_namespace() {
        let s = ddl_session_with(&["q1", "public"]);
        let both = [("#7.mood", NameKind::Type), ("mood", NameKind::Type)];
        let r = run_stmt_kinded(
            &s,
            "CREATE TABLE t (id BIGINT, m mood, ms mood[])",
            &[("q1", 7)],
            &both,
        )
        .unwrap();
        let types: Vec<_> = rewritten(&r)
            .into_iter()
            .filter(|(_, k)| k == "#7.mood")
            .collect();
        assert_eq!(types.len(), 2, "{r:?}");
        // 組み込み型名は引かない（SCHEMA に同名の型があっても書き換えない）。
        let r = run_stmt_kinded(
            &s,
            "ALTER TABLE t ADD COLUMN c integer",
            &[("q1", 7)],
            &[("#7.integer", NameKind::Type)],
        )
        .unwrap();
        assert!(!rewritten(&r).iter().any(|(_, k)| k == "#7.integer"));
        // キャストの未修飾の型名は引かない（従来どおりカタログ非参照）。
        let r = run_stmt_kinded(&s, "SELECT 'a'::mood", &[("q1", 7)], &both).unwrap();
        assert!(r.rewrites.is_empty());
        // public が先なら public の型（書き換えない）。
        let s = ddl_session_with(&["public", "q1"]);
        let r =
            run_stmt_kinded(&s, "ALTER TABLE t ADD COLUMN m mood", &[("q1", 7)], &both).unwrap();
        assert!(!rewritten(&r).iter().any(|(_, k)| k == "#7.mood"));
        // 型の名前空間以外（表）にしか無い名前は型として解決しない。
        let s = ddl_session_with(&["q1", "public"]);
        let r = run_stmt_kinded(
            &s,
            "ALTER TABLE t ADD COLUMN m mood",
            &[("q1", 7)],
            &[("#7.mood", NameKind::Relation)],
        )
        .unwrap();
        assert!(!rewritten(&r).iter().any(|(_, k)| k == "#7.mood"));
    }

    /// `public` が隠れた path のゲートは、列型の位置の解決されない未修飾の型名を `42704` にする。DDL 権限の無い
    /// セッションは飛ばす（`42501` を維持）。構文語・組み込み型名・解決済みの内部キーは数えない。
    #[test]
    fn gate_reports_unresolved_column_type_as_undefined_type() {
        let toks = |sql: &str| tokenize(sql).expect("lex");
        let hidden = ddl_session_with(&["q1"]);
        let e =
            check_unqualified_refs(&hidden, &toks("CREATE TABLE q1.t (id BIGINT, m mood)"), &[])
                .expect_err("hidden public");
        assert_eq!(e.wire_code(), "42704");
        assert!(check_unqualified_refs(
            &hidden,
            &toks("CREATE TABLE q1.t (id BIGINT, m INTEGER, n TEXT[])"),
            &[]
        )
        .is_ok());
        // 解決済みの内部キーと `public.` を外した位置（skip）は数えない。
        let mut t = toks("CREATE TABLE q1.t (id BIGINT, m mood)");
        let idx = t
            .iter()
            .position(|x| matches!(x, Token::Ident(n) if n == "mood"))
            .expect("mood");
        t[idx] = Token::Ident("#7.mood".to_string());
        assert!(check_unqualified_refs(&hidden, &t, &[]).is_ok());
        let t = toks("CREATE TABLE q1.t (id BIGINT, m mood)");
        assert!(check_unqualified_refs(&hidden, &t, &[idx]).is_ok());
        // DDL 権限の無いセッションは存在判定より先に `42501` を返すため、ゲートは飛ばす。
        let denied = session_with(&["q1"]);
        assert!(check_unqualified_refs(
            &denied,
            &toks("CREATE TABLE q1.t (id BIGINT, m mood)"),
            &[]
        )
        .is_ok());
        // 既定の path（public が見える）は何もしない。
        let visible = ddl_session_with(&["q1", "public"]);
        assert!(check_unqualified_refs(
            &visible,
            &toks("CREATE TABLE q1.t (id BIGINT, m mood)"),
            &[]
        )
        .is_ok());
    }

    fn ddl_session_with(path: &[&str]) -> SessionState {
        let mut s = session_with(path);
        s.allow_ddl();
        s
    }

    /// 作成対象名は path の先頭が自テナントの SCHEMA なら内部キーへ、`public` が先なら書き換えない。
    #[test]
    fn creation_name_follows_the_first_path_element() {
        let s = ddl_session_with(&["q1", "public"]);
        for (sql, idx) in [
            ("CREATE TABLE t (id BIGINT PRIMARY KEY)", 2),
            ("CREATE TABLE IF NOT EXISTS t (id BIGINT PRIMARY KEY)", 5),
            ("CREATE SEQUENCE t", 2),
            ("CREATE TYPE t AS ENUM ('a')", 2),
            ("CREATE VIEW t AS SELECT 1", 2),
            ("CREATE MATERIALIZED VIEW t AS SELECT 1", 3),
            ("CREATE MATERIALIZED VIEW IF NOT EXISTS t AS SELECT 1", 6),
            ("CREATE OR REPLACE VIEW t AS SELECT 1", 4),
        ] {
            let r = run_stmt(&s, sql, &[("q1", 7)], &[], &[]).unwrap();
            assert_eq!(rewritten(&r), vec![(idx, "#7.t".to_string())], "{sql}");
        }
        let s = ddl_session_with(&["public", "q1"]);
        let r = run_stmt(&s, "CREATE TABLE t (id BIGINT)", &[("q1", 7)], &[], &[]).unwrap();
        assert!(r.rewrites.is_empty());
        // 他テナント・不在の SCHEMA は次の要素へ飛ばし、最後は public。
        let s = ddl_session_with(&["nosuch", "public"]);
        let r = run_stmt(&s, "CREATE TABLE t (id BIGINT)", &[], &[], &[]).unwrap();
        assert!(r.rewrites.is_empty());
    }

    /// 解決しない形: 一時表・修飾名・作成先のエラー（実行腕が同じエラーを再現する）。
    // intentional: docs/design/schema-tenant-namespace.md
    #[test]
    fn creation_name_is_left_alone_for_unsupported_forms() {
        let s = ddl_session_with(&["q1", "public"]);
        for sql in [
            "CREATE TEMP TABLE t (id BIGINT)",
            "CREATE TABLE q1.t (id BIGINT)",
        ] {
            let r = run_stmt(&s, sql, &[("q1", 7)], &[], &[]).unwrap();
            assert!(r.rewrites.is_empty(), "{sql}");
        }
        // USAGE の無い SCHEMA は飛ばさない: 解析時は書き換えず（`public` へ向けない）、実行腕が `42501`。
        let r = run_stmt(&s, "CREATE TABLE t (id BIGINT)", &[("q1", 7)], &["q1"], &[]).unwrap();
        assert!(r.rewrites.is_empty());
        // 組み込み SCHEMA が先頭の path・`public` の無い path で SCHEMA も無い場合も同じ。
        let s = ddl_session_with(&["pg_catalog", "q1"]);
        let r = run_stmt(&s, "CREATE TABLE t (id BIGINT)", &[("q1", 7)], &[], &[]).unwrap();
        assert!(r.rewrites.is_empty());
        // DDL 権限の無いセッションは解決しない（`42501` を先に返す契約）。
        let s = session_with(&["q1", "public"]);
        let r = run_stmt(&s, "CREATE TABLE t (id BIGINT)", &[("q1", 7)], &[], &[]).unwrap();
        assert!(r.rewrites.is_empty());
    }

    /// 作成と同時に参照する本文（ビューの参照先・CTAS の元表）も path で解決する。
    #[test]
    fn create_view_and_ctas_resolve_their_sources_too() {
        let s = ddl_session_with(&["q1", "public"]);
        let r = run_stmt(
            &s,
            "CREATE VIEW v AS SELECT id FROM src",
            &[("q1", 7)],
            &[],
            &["#7.src"],
        )
        .unwrap();
        assert_eq!(
            rewritten(&r),
            vec![(2, "#7.v".to_string()), (7, "#7.src".to_string())]
        );
    }

    /// 自己参照 `REFERENCES <作成名>` は作成先に合わせる（Schema なら同じキー、Public なら裸のまま）。
    #[test]
    fn self_reference_follows_the_creation_target() {
        let sql = "CREATE TABLE t (id BIGINT PRIMARY KEY, p BIGINT REFERENCES t (id))";
        let s = ddl_session_with(&["q1", "public"]);
        // public に同名の表があっても、作成先の q1 の自己参照になる。
        let r = run_stmt(&s, sql, &[("q1", 7)], &[], &["t"]).unwrap();
        let rw = rewritten(&r);
        assert_eq!(rw.len(), 2, "{rw:?}");
        assert!(rw.iter().all(|(_, k)| k == "#7.t"));
        // 作成先が public なら、q1 に同名の表があっても裸のまま（q1.t への FK にしない）。
        let s = ddl_session_with(&["public", "q1"]);
        let r = run_stmt(&s, sql, &[("q1", 7)], &[], &["#7.t"]).unwrap();
        assert!(r.rewrites.is_empty(), "{:?}", r.rewrites);
        // 別の表への参照は通常どおり path で解決する。
        let s = ddl_session_with(&["q1", "public"]);
        let r = run_stmt(
            &s,
            "CREATE TABLE t (id BIGINT PRIMARY KEY, p BIGINT REFERENCES u (id))",
            &[("q1", 7)],
            &[],
            &["#7.u"],
        )
        .unwrap();
        assert_eq!(rewritten(&r).len(), 2);
    }

    /// 既定の path（username 無し）は作成でもカタログを引かない。
    #[test]
    fn default_path_does_not_probe_for_creation() {
        let calls = std::cell::Cell::new(0usize);
        let s = {
            let mut s = SessionState::default();
            s.allow_ddl();
            s
        };
        let toks = tokenize("CREATE TABLE t (id BIGINT)").expect("lex");
        let probe = |_: &str| {
            calls.set(calls.get() + 1);
            Ok(None)
        };
        let r = resolve_statement_refs(
            &s,
            &toks,
            &[],
            &PathLookup {
                schema_id: &probe,
                creation_schema_id: &probe,
                exists: &|_, _| {
                    calls.set(calls.get() + 1);
                    Ok(false)
                },
            },
        )
        .unwrap();
        assert!(r.rewrites.is_empty());
        assert_eq!(calls.get(), 0);
    }
}
