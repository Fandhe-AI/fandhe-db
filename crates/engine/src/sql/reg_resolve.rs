//! `regtype`・`regproc`・`regnamespace` の入力（名前から OID）と出力（OID から名前）の解決（Issue #4386）。
//!
//! - 解決に使うのは組み込みの固定表（[`crate::builtin_catalog`]）と、文のスコープ（[`RegScope`]）が運ぶ
//!   自テナントの可視集合（[`RegSnapshot`]）だけ。他テナントの名前・OID は不在と同じ応答にする（fail-closed）。
//! - スコープは最上位の FROM なし定数 SELECT の実行だけが張る。スコープの外では束縛が `0A000`。
//! - エラー文に出すのは利用者の入力だけ（内部キー・テナント ID・SCHEMA ID は出さない）。

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::builtin_catalog::{
    builtin_namespace_by_name, builtin_namespace_by_oid, builtin_proc_by_name, builtin_proc_by_oid,
    builtin_type_by_oid, builtin_type_by_typname, is_pg_quoted_keyword, BuiltinType,
};
use crate::oid_value::RegKind;
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::search_path::has_plain_identifier_chars;

/// 入力文字列の長さの上限（バイト。確保前に検査する）。
pub(crate) const MAX_REG_INPUT_BYTES: usize = 1024;

/// スナップショットに載せる自テナントの ENUM 型の件数の上限（超えたら切り詰めず拒否する）。
pub(crate) const MAX_REG_SNAPSHOT_ENUMS: usize = 4096;

/// 共有の `public` の名前を点引きして評価し直す回数の上限（超えたら `54000`）。
/// 点引きが要る名前の解決は必ずエラーで終わるため、通常は 1 回で足りる。
pub(crate) const MAX_REG_PUBLIC_PROBES: usize = 8;

/// ENUM 型 1 件（自テナントの SCHEMA 配下。共有の `public` は解決結果の表現にだけ使う）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EnumEntry {
    pub(crate) schema: String,
    pub(crate) name: String,
    /// 型 OID（台帳に行が無いもの・共有の `public` の型は `None`）。
    pub(crate) oid: Option<u32>,
    /// 配列型の OID。
    pub(crate) array_oid: Option<u32>,
}

/// 自テナントの可視な SCHEMA 1 件（内部 ID は持たない）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SchemaEntry {
    pub(crate) name: String,
    /// SCHEMA の OID（台帳に行が無いものは `None`）。
    pub(crate) oid: Option<u32>,
}

/// 文と同じ読み取り元から作った、自テナントの可視集合。キャッシュ・準備済み文への保存はしない。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RegSnapshot {
    /// 展開済みの `search_path`（SCHEMA 名の並び）。
    pub(crate) search_path: Vec<String>,
    /// 自テナントの可視な SCHEMA（組み込みを含まない）。
    pub(crate) schemas: Vec<SchemaEntry>,
    /// 自テナントの ENUM 型だけ。共有の `public` は他テナントの件数に左右されないよう列挙しない。
    pub(crate) enums: Vec<EnumEntry>,
    /// 点引きで調べた `public` の名前と有無。
    pub(crate) public_types: BTreeMap<String, bool>,
    /// セッションに登録された関数名（小文字）。
    pub(crate) udf_names: Vec<String>,
}

/// スコープのモード。
#[derive(Debug, Clone)]
pub(crate) enum RegMode {
    /// 実行用。
    Values(Arc<RegSnapshot>),
    /// Describe 用（型だけ公告する。カタログを引かない）。
    TypesOnly,
}

thread_local! {
    static REG_SCOPE: std::cell::RefCell<Option<RegMode>> = const { std::cell::RefCell::new(None) };
    /// 解決が必要とした未調査の `public` の名前。[`RegScope`] ごとに退避・復元する。
    static PUBLIC_MISS: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// スナップショットを現スレッドへ渡す RAII ガード。drop で直前の値へ戻す。
pub(crate) struct RegScope {
    prev: Option<RegMode>,
    prev_miss: Option<String>,
}

impl RegScope {
    pub(crate) fn enter(mode: RegMode) -> Self {
        let prev = REG_SCOPE.with(|c| c.replace(Some(mode)));
        let prev_miss = PUBLIC_MISS.with(|c| c.take());
        RegScope { prev, prev_miss }
    }

    /// このスコープの評価が必要とした未調査の `public` の名前を取り出す。
    pub(crate) fn take_public_miss(&self) -> Option<String> {
        PUBLIC_MISS.with(|c| c.take())
    }
}

impl Drop for RegScope {
    fn drop(&mut self) {
        let prev = self.prev.take();
        REG_SCOPE.with(|c| c.replace(prev));
        let prev_miss = self.prev_miss.take();
        PUBLIC_MISS.with(|c| c.replace(prev_miss));
    }
}

thread_local! {
    static BLOCK_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// 生きている間、現スレッドのスコープを無効にする RAII ガード（D2。ルーチン・`DO` の本体と CTAS の実行中）。
/// 外側のスコープも内側で張るスコープも使えず、OID 別名型の入出力は `0A000` になる。
pub(crate) struct RegBlock(());

impl RegBlock {
    pub(crate) fn enter() -> Self {
        BLOCK_DEPTH.with(|c| c.set(c.get().saturating_add(1)));
        RegBlock(())
    }
}

impl Drop for RegBlock {
    fn drop(&mut self) {
        BLOCK_DEPTH.with(|c| c.set(c.get().saturating_sub(1)));
    }
}

/// [`RegBlock`] の内側か。
pub(crate) fn reg_blocked() -> bool {
    BLOCK_DEPTH.with(std::cell::Cell::get) > 0
}

/// OID 別名型の入出力を許さない文脈の拒否（固定文言。入力を反射しない）。
pub(crate) fn not_supported_here() -> SqlSurfaceError {
    SqlSurfaceError::feature_not_supported(
        "reg type input and output are not supported in this context",
    )
}

fn current_mode() -> Option<RegMode> {
    if reg_blocked() {
        return None;
    }
    REG_SCOPE.with(|c| c.borrow().clone())
}

/// スコープの外で OID 別名型の入出力に当たったときの拒否（固定文言。入力を反射しない）。
pub(crate) fn require_scope() -> Result<(), SqlSurfaceError> {
    match current_mode() {
        Some(_) => Ok(()),
        None => Err(not_supported_here()),
    }
}

fn echo(s: &str) -> String {
    s.chars().take(64).collect()
}

fn unsupported_name(what: &str) -> SqlSurfaceError {
    SqlSurfaceError::feature_not_supported(format!("{what} is not supported yet"))
}

fn invalid_name_syntax() -> SqlSurfaceError {
    SqlSurfaceError::unsupported("invalid name syntax")
}

fn too_long() -> SqlSurfaceError {
    SqlSurfaceError::payload_too_large("reg type input is too long")
}

fn schema_missing(name: &str) -> SqlSurfaceError {
    SqlSurfaceError::invalid_schema_name(echo(name))
}

/// 数字だけの入力（`regtypein` 等の `strspn` 判定）。存在を確かめずに OID にする。
fn parse_numeric_input(s: &str) -> Option<Result<u32, SqlSurfaceError>> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut acc: u64 = 0;
    for b in s.bytes() {
        acc = acc
            .saturating_mul(10)
            .saturating_add(u64::from(b.saturating_sub(b'0')));
        if acc > u64::from(u32::MAX) {
            break;
        }
    }
    Some(u32::try_from(acc).map_err(|_| {
        SqlSurfaceError::numeric_out_of_range(format!(
            "value \"{}\" is out of range for type oid",
            echo(s)
        ))
    }))
}

/// 識別子 1 語（引用の有無つき）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct Word {
    text: String,
    quoted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Piece {
    Word(Word),
    Dot,
    /// 修飾子の引数（整数）。
    Typmod(Vec<i64>),
    Array,
}

fn is_ident_start(c: char) -> bool {
    c.is_alphabetic() || c == '_' || !c.is_ascii()
}

fn is_ident_cont(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$' || !c.is_ascii()
}

/// 名前の構文を字句に分ける。`allow_decor` が偽なら `(..)`・`[..]` を許さない。
fn lex(s: &str, allow_decor: bool) -> Result<Vec<Piece>, ()> {
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0usize;
    let mut out = Vec::new();
    while let Some(&c) = chars.get(i) {
        if c.is_whitespace() {
            i += 1;
        } else if c == '.' {
            out.push(Piece::Dot);
            i += 1;
        } else if c == '"' {
            i += 1;
            let mut text = String::new();
            loop {
                match chars.get(i) {
                    None => return Err(()),
                    Some('"') => {
                        if chars.get(i + 1) == Some(&'"') {
                            text.push('"');
                            i += 2;
                        } else {
                            i += 1;
                            break;
                        }
                    }
                    Some(&ch) => {
                        text.push(ch);
                        i += 1;
                    }
                }
            }
            if text.is_empty() {
                return Err(());
            }
            out.push(Piece::Word(Word { text, quoted: true }));
        } else if is_ident_start(c) {
            let mut text = String::new();
            while let Some(&ch) = chars.get(i) {
                if !is_ident_cont(ch) {
                    break;
                }
                text.push(ch.to_ascii_lowercase());
                i += 1;
            }
            out.push(Piece::Word(Word {
                text,
                quoted: false,
            }));
        } else if allow_decor && c == '(' {
            // 引数は符号つき整数のカンマ区切り（空・空の要素・数字間の空白・重複符号は構文エラー）。
            i += 1;
            let mut args: Vec<i64> = Vec::new();
            loop {
                while chars.get(i) == Some(&' ') {
                    i += 1;
                }
                let mut neg = false;
                if let Some(&sg) = chars.get(i) {
                    if sg == '+' || sg == '-' {
                        neg = sg == '-';
                        i += 1;
                        while chars.get(i) == Some(&' ') {
                            i += 1;
                        }
                    }
                }
                let mut val: i64 = 0;
                let mut digits = 0usize;
                while let Some(d) = chars.get(i).and_then(|ch| ch.to_digit(10)) {
                    val = val
                        .checked_mul(10)
                        .and_then(|v| v.checked_add(i64::from(d)))
                        .ok_or(())?;
                    digits += 1;
                    i += 1;
                }
                if digits == 0 {
                    return Err(());
                }
                args.push(if neg { -val } else { val });
                while chars.get(i) == Some(&' ') {
                    i += 1;
                }
                match chars.get(i) {
                    Some(',') => i += 1,
                    Some(')') => {
                        i += 1;
                        break;
                    }
                    _ => return Err(()),
                }
            }
            out.push(Piece::Typmod(args));
        } else if allow_decor && c == '[' {
            i += 1;
            while chars.get(i).is_some_and(char::is_ascii_digit) {
                i += 1;
            }
            if chars.get(i) != Some(&']') {
                return Err(());
            }
            i += 1;
            out.push(Piece::Array);
        } else {
            return Err(());
        }
    }
    Ok(out)
}

/// 点で区切った名前（先頭から空白区切りの語を持たない）を取り出す。
fn qualified_words(pieces: &[Piece]) -> Result<Vec<Word>, ()> {
    let mut out = Vec::new();
    let mut expect_word = true;
    for p in pieces {
        match (p, expect_word) {
            (Piece::Word(w), true) => {
                out.push(w.clone());
                expect_word = false;
            }
            (Piece::Dot, false) => expect_word = true,
            _ => return Err(()),
        }
    }
    if expect_word {
        return Err(());
    }
    Ok(out)
}

/// 型名の別名（予約語形）から `typname` を引く。引用された語には使わない。
fn alias_typname(words: &[&str]) -> Option<&'static str> {
    Some(match words {
        ["int" | "integer" | "int4"] => "int4",
        ["smallint" | "int2"] => "int2",
        ["bigint" | "int8"] => "int8",
        ["real" | "float4"] => "float4",
        ["float" | "float8"] | ["double", "precision"] => "float8",
        ["boolean" | "bool"] => "bool",
        ["decimal" | "dec" | "numeric"] => "numeric",
        ["varchar"] | ["character", "varying"] | ["char", "varying"] => "varchar",
        ["char" | "character" | "bpchar"] => "bpchar",
        ["timestamp", "with", "time", "zone"] | ["timestamptz"] => "timestamptz",
        ["timestamp"] | ["timestamp", "without", "time", "zone"] => "timestamp",
        ["time"] | ["time", "without", "time", "zone"] => "time",
        ["time", "with", "time", "zone"] | ["timetz"] => "timetz",
        ["bit", "varying"] | ["varbit"] => "varbit",
        _ => return None,
    })
}

/// fandhe 固有の型と、組み込みの表に行を持たない PostgreSQL の別名（解決はせず `0A000`）。
fn is_known_but_unmapped(typname: &str) -> bool {
    matches!(
        typname,
        "vector" | "halfvec" | "sparsevec" | "int8vec" | "timetz" | "varbit"
    )
}

fn typmod_allowed(typname: &str) -> bool {
    matches!(
        typname,
        "varchar"
            | "bpchar"
            | "numeric"
            | "timestamp"
            | "timestamptz"
            | "time"
            | "interval"
            | "bit"
    )
}

fn type_not_found(display: &str) -> SqlSurfaceError {
    SqlSurfaceError::UndefinedType {
        name: echo(display),
    }
}

enum TypeHit {
    Builtin(&'static BuiltinType),
    Enum(EnumEntry),
}

/// `regtype` の入力を OID にする。
fn parse_regtype(snap: &RegSnapshot, s: &str) -> Result<u32, SqlSurfaceError> {
    let trimmed = s.trim();
    if let Some(n) = parse_numeric_input(trimmed) {
        return n;
    }
    if trimmed == "-" {
        return Ok(0);
    }
    if trimmed.is_empty() {
        return Err(SqlSurfaceError::unsupported(format!(
            "invalid type name \"{}\"",
            echo(s)
        )));
    }
    let syntax = || SqlSurfaceError::unsupported(format!("invalid type name \"{}\"", echo(s)));
    let pieces = lex(trimmed, true).map_err(|()| syntax())?;
    // 修飾子 `(..)` は語の直後にだけ、配列記号 `[]` は語・修飾子・配列記号の直後にだけ置ける。
    // 配列記号の後ろには配列記号しか続けられない（`[]int4`・`(3)int4`・`varchar(10)(5)`・`int4[](3)` は構文エラー）。
    let mut prev: Option<&Piece> = None;
    for p in &pieces {
        let ok = match (prev, p) {
            (Some(Piece::Array), Piece::Array) => true,
            (Some(Piece::Array), _) => false,
            (Some(Piece::Typmod(_)), Piece::Dot) => false,
            (Some(Piece::Word(_)), Piece::Typmod(_)) => true,
            (Some(Piece::Word(_) | Piece::Typmod(_)), Piece::Array) => true,
            (_, Piece::Typmod(_) | Piece::Array) => false,
            _ => true,
        };
        if !ok {
            return Err(syntax());
        }
        prev = Some(p);
    }
    // 修飾子は 1 回まで。後ろに語が続けられるのは `timestamp(3) with time zone` 形（直前が `timestamp`/`time` の 1 語）だけ。
    let typmods = pieces
        .iter()
        .filter(|p| matches!(p, Piece::Typmod(_)))
        .count();
    if typmods > 1 {
        return Err(syntax());
    }
    if let Some(i) = pieces.iter().position(|p| matches!(p, Piece::Typmod(_))) {
        if matches!(pieces.get(i + 1), Some(Piece::Word(_))) {
            let head_ok = i == 1
                && matches!(pieces.first(), Some(Piece::Word(w))
                    if !w.quoted && matches!(w.text.to_ascii_lowercase().as_str(), "timestamp" | "time"));
            if !head_ok {
                return Err(syntax());
            }
        }
    }
    let typmod_args = pieces.iter().find_map(|p| match p {
        Piece::Typmod(n) => Some(n.clone()),
        _ => None,
    });
    let has_typmod = typmod_args.is_some();
    let is_array = pieces.contains(&Piece::Array);
    // 修飾子・配列記号は語の並びの後ろにだけ置ける（途中の `(..)` は複数語型の `timestamp(3) with ...`）。
    let core: Vec<Piece> = pieces
        .into_iter()
        .filter(|p| !matches!(p, Piece::Typmod(_) | Piece::Array))
        .collect();
    let has_dot = core.contains(&Piece::Dot);
    let hit = if has_dot {
        let words = qualified_words(&core).map_err(|()| syntax())?;
        match words.as_slice() {
            [schema, name] => resolve_qualified_type(snap, schema, name)?,
            [_, _, _] => {
                return Err(SqlSurfaceError::feature_not_supported(format!(
                    "cross-database references are not implemented: {}",
                    echo(trimmed)
                )))
            }
            _ => {
                return Err(SqlSurfaceError::unsupported(format!(
                    "improper qualified name (too many dotted names): {}",
                    echo(trimmed)
                )))
            }
        }
    } else {
        let mut words = Vec::new();
        for p in &core {
            match p {
                Piece::Word(w) => words.push(w.clone()),
                _ => return Err(syntax()),
            }
        }
        resolve_unqualified_type(snap, &words)?
    };
    let typname_for_mod = match &hit {
        TypeHit::Builtin(t) => t.typname,
        TypeHit::Enum(e) => e.name.as_str(),
    };
    if has_typmod && !matches!(&hit, TypeHit::Builtin(t) if typmod_allowed(t.typname)) {
        return Err(SqlSurfaceError::unsupported(format!(
            "type modifier is not allowed for type \"{}\"",
            echo(typname_for_mod)
        )));
    }
    // 引数の個数と範囲（numeric は精度 1..=1000・位取り -1000..=1000、
    // 時刻系は精度 0 以上、長さ指定の型は 1 以上かつ型ごとの上限以下）。
    if let (Some(args), TypeHit::Builtin(t)) = (&typmod_args, &hit) {
        let ok = match (t.typname, args.as_slice()) {
            ("numeric", [p]) => (1..=1000).contains(p),
            ("numeric", [p, sc]) => (1..=1000).contains(p) && (-1000..=1000).contains(sc),
            ("timestamp" | "timestamptz" | "time" | "interval", [p]) => *p >= 0,
            ("varchar" | "bpchar", [n]) => (1..=10_485_760).contains(n),
            ("bit", [n]) => (1..=83_886_080).contains(n),
            _ => false,
        };
        if !ok {
            return Err(syntax());
        }
    }
    match (hit, is_array) {
        (TypeHit::Builtin(t), false) => Ok(t.oid),
        (TypeHit::Builtin(t), true) => {
            if t.array == 0 {
                Err(unsupported_name("array type of this type"))
            } else {
                Ok(t.array)
            }
        }
        (TypeHit::Enum(e), false) => e
            .oid
            .ok_or_else(|| unsupported_name("regtype of a shared type")),
        (TypeHit::Enum(e), true) => e
            .array_oid
            .ok_or_else(|| unsupported_name("regtype of an array of this type")),
    }
}

/// 共有の `public` に `name` の ENUM 型があるか。未調査なら名前を記録して内部エラーを返す
/// （呼び出し元の `execute_with_reg_scope` が点引きして評価し直すので、利用者へは出ない）。
fn public_type_exists(snap: &RegSnapshot, name: &str) -> Result<bool, SqlSurfaceError> {
    // `#` 始まりは SCHEMA 配下の内部キー。裸キーとして引くと他テナントの行に当たる。
    if name.starts_with('#') {
        return Ok(false);
    }
    if let Some(found) = snap.public_types.get(name) {
        return Ok(*found);
    }
    PUBLIC_MISS.with(|c| c.replace(Some(name.to_string())));
    Err(SqlSurfaceError::Internal {
        detail: "internal error".to_string(),
    })
}

/// 共有の `public` の型（OID を持たない）。
fn shared_enum(name: &str) -> TypeHit {
    TypeHit::Enum(EnumEntry {
        schema: "public".to_string(),
        name: name.to_string(),
        oid: None,
        array_oid: None,
    })
}

fn resolve_unqualified_type(
    snap: &RegSnapshot,
    words: &[Word],
) -> Result<TypeHit, SqlSurfaceError> {
    let display = words
        .iter()
        .map(|w| w.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    // 引用された語は別名として扱わず、`typname` だけで引く。
    let typname: Option<&str> = if words.iter().all(|w| !w.quoted) {
        let lowered: Vec<&str> = words.iter().map(|w| w.text.as_str()).collect();
        match alias_typname(&lowered) {
            Some(t) => Some(t),
            None if lowered.len() == 1 => lowered.first().copied(),
            None => {
                return Err(SqlSurfaceError::unsupported(format!(
                    "invalid type name \"{}\"",
                    echo(&display)
                )))
            }
        }
    } else if words.len() == 1 {
        words.first().map(|w| w.text.as_str())
    } else {
        return Err(SqlSurfaceError::unsupported(format!(
            "invalid type name \"{}\"",
            echo(&display)
        )));
    };
    let Some(typname) = typname else {
        return Err(type_not_found(&display));
    };
    if let Some(t) = builtin_type_by_typname(typname) {
        // 配列型の内部名（`_int4`）も `typname` で引ける（PostgreSQL と同じ）。
        return Ok(TypeHit::Builtin(t));
    }
    if is_known_but_unmapped(typname) {
        return Err(unsupported_name("regtype of this type"));
    }
    for schema in &snap.search_path {
        if schema == "pg_catalog" {
            continue;
        }
        if schema == "public" {
            if public_type_exists(snap, typname)? {
                return Ok(shared_enum(typname));
            }
            continue;
        }
        if let Some(e) = snap
            .enums
            .iter()
            .find(|e| &e.schema == schema && e.name == typname)
        {
            return Ok(TypeHit::Enum(e.clone()));
        }
    }
    Err(type_not_found(&display))
}

fn resolve_qualified_type(
    snap: &RegSnapshot,
    schema: &Word,
    name: &Word,
) -> Result<TypeHit, SqlSurfaceError> {
    let display = format!("{}.{}", schema.text, name.text);
    let schema_known = matches!(
        schema.text.as_str(),
        "pg_catalog" | "public" | "information_schema"
    ) || snap.schemas.iter().any(|s| s.name == schema.text);
    if schema.text == "pg_temp" {
        return Err(unsupported_name("regtype in the temporary schema"));
    }
    if !schema_known {
        return Err(schema_missing(&schema.text));
    }
    if schema.text == "pg_catalog" {
        if let Some(t) = builtin_type_by_typname(&name.text) {
            return Ok(TypeHit::Builtin(t));
        }
        if is_known_but_unmapped(&name.text) {
            return Err(unsupported_name("regtype of this type"));
        }
        return Err(type_not_found(&display));
    }
    if schema.text == "public" {
        return if public_type_exists(snap, &name.text)? {
            Ok(shared_enum(&name.text))
        } else {
            Err(type_not_found(&display))
        };
    }
    snap.enums
        .iter()
        .find(|e| e.schema == schema.text && e.name == name.text)
        .cloned()
        .map(TypeHit::Enum)
        .ok_or_else(|| type_not_found(&display))
}

fn split_names(s: &str) -> Result<Vec<Word>, ()> {
    let pieces = lex(s.trim(), false)?;
    qualified_words(&pieces)
}

fn parse_regproc(snap: &RegSnapshot, s: &str) -> Result<u32, SqlSurfaceError> {
    let trimmed = s.trim();
    if let Some(n) = parse_numeric_input(trimmed) {
        return n;
    }
    if trimmed == "-" {
        return Ok(0);
    }
    if trimmed.is_empty() {
        return Err(invalid_name_syntax());
    }
    let not_found =
        || SqlSurfaceError::undefined_function(format!("function \"{}\" does not exist", echo(s)));
    let Ok(words) = split_names(trimmed) else {
        return Err(not_found());
    };
    match words.as_slice() {
        [w] => {
            if let Some(oid) = builtin_proc_by_name(&w.text) {
                return Ok(oid);
            }
            if snap.udf_names.iter().any(|n| n == &w.text) {
                return Err(unsupported_name("regproc of a user-defined function"));
            }
            Err(not_found())
        }
        [schema, w] if schema.text == "pg_catalog" => {
            builtin_proc_by_name(&w.text).ok_or_else(not_found)
        }
        _ => Err(not_found()),
    }
}

fn parse_regnamespace(snap: &RegSnapshot, s: &str) -> Result<u32, SqlSurfaceError> {
    let trimmed = s.trim();
    if let Some(n) = parse_numeric_input(trimmed) {
        return n;
    }
    if trimmed == "-" {
        return Ok(0);
    }
    let Ok(words) = split_names(trimmed) else {
        return Err(invalid_name_syntax());
    };
    let [w] = words.as_slice() else {
        return Err(invalid_name_syntax());
    };
    if let Some(oid) = builtin_namespace_by_name(&w.text) {
        return Ok(oid);
    }
    if w.text == "pg_temp" {
        return Err(unsupported_name("regnamespace of the temporary schema"));
    }
    match snap.schemas.iter().find(|s| s.name == w.text) {
        Some(s) => s
            .oid
            .ok_or_else(|| unsupported_name("regnamespace of a schema without an OID")),
        None => Err(schema_missing(&w.text)),
    }
}

/// `s` を `kind` の入力形式として OID にする（`'int4'::regtype` 等）。
/// - 前提: [`RegScope`] が張られていること（無ければ `0A000`）
/// - エラー: 不在・構文不正・範囲外・未対応（PostgreSQL 17 の SQLSTATE に合わせる。差は設計書に記録）
pub(crate) fn parse_reg(kind: RegKind, s: &str) -> Result<u32, SqlSurfaceError> {
    if s.len() > MAX_REG_INPUT_BYTES {
        return Err(too_long());
    }
    let snap = match current_mode() {
        None => return require_scope().map(|()| 0),
        Some(RegMode::TypesOnly) => return Ok(0),
        Some(RegMode::Values(snap)) => snap,
    };
    match kind {
        RegKind::Type => parse_regtype(&snap, s),
        RegKind::Proc => parse_regproc(&snap, s),
        RegKind::Namespace => parse_regnamespace(&snap, s),
    }
}

/// PostgreSQL の `quote_identifier` と同じ規則（素の文字だけで、非予約以外のキーワードでない
/// 名前だけ素のまま）。`SHOW search_path` 用の `search_path::quote_identifier` は
/// PostgreSQL のキーワード表ではなく本エンジンの字句解析で判定する。
fn quote_ident(name: &str) -> String {
    if has_plain_identifier_chars(name) && !is_pg_quoted_keyword(name) {
        name.to_string()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

fn format_regnamespace(snap: &RegSnapshot, oid: u32) -> String {
    if let Some(name) = builtin_namespace_by_oid(oid) {
        return name.to_string();
    }
    snap.schemas
        .iter()
        .find(|s| s.oid == Some(oid))
        .map_or_else(|| oid.to_string(), |s| quote_ident(&s.name))
}

/// 裸の名前を `search_path` で解決したとき同じ ENUM 型になるか（`format_type` の修飾の要否）。
fn visible_unqualified(snap: &RegSnapshot, e: &EnumEntry) -> bool {
    if builtin_type_by_typname(&e.name).is_some() || is_known_but_unmapped(&e.name) {
        return false;
    }
    for schema in &snap.search_path {
        if schema == "pg_catalog" {
            continue;
        }
        // 表示する型の名前は、スナップショット作成時に全て点引き済み。
        if schema == "public" && snap.public_types.get(&e.name) == Some(&true) {
            return false;
        }
        if snap
            .enums
            .iter()
            .any(|x| &x.schema == schema && x.name == e.name)
        {
            return schema == &e.schema;
        }
    }
    false
}

fn format_regtype(snap: &RegSnapshot, oid: u32) -> String {
    if oid == 0 {
        return "-".to_string();
    }
    if let Some(t) = builtin_type_by_oid(oid) {
        return t.display.to_string();
    }
    for e in &snap.enums {
        let array = match (e.oid, e.array_oid) {
            (Some(o), _) if o == oid => false,
            (_, Some(a)) if a == oid => true,
            _ => continue,
        };
        let base = if visible_unqualified(snap, e) {
            quote_ident(&e.name)
        } else {
            format!("{}.{}", quote_ident(&e.schema), quote_ident(&e.name))
        };
        return if array { format!("{base}[]") } else { base };
    }
    oid.to_string()
}

/// 評価結果を投影セルにする。スコープの外では `0A000`（文字列を作れない値を出さない）。
pub(crate) fn reg_cell(kind: RegKind, oid: u32) -> Result<crate::sql::exec::Cell, SqlSurfaceError> {
    Ok(crate::sql::exec::Cell::Reg {
        kind,
        oid,
        text: format_reg(kind, oid)?,
    })
}

/// OID を `kind` の出力形式の文字列にする（解決できない OID は 10 進）。0 は `-`。
/// - 前提: [`RegScope`] が張られていること（無ければ `0A000`）
pub(crate) fn format_reg(kind: RegKind, oid: u32) -> Result<String, SqlSurfaceError> {
    let snap = match current_mode() {
        None => return require_scope().map(|()| String::new()),
        Some(RegMode::TypesOnly) => return Ok(String::new()),
        Some(RegMode::Values(snap)) => snap,
    };
    if oid == 0 {
        return Ok("-".to_string());
    }
    Ok(match kind {
        RegKind::Type => format_regtype(&snap, oid),
        RegKind::Proc => builtin_proc_by_oid(oid).map_or_else(|| oid.to_string(), str::to_string),
        RegKind::Namespace => format_regnamespace(&snap, oid),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 共有予算下で先に照らす余裕が、最長の `reg*` 名（引用で二重になる文字だけの 63 バイトの
    /// スキーマと型の配列）を超える。
    #[test]
    fn longest_reg_name_fits_the_small_string_room() {
        let name = "\"".repeat(63);
        let snap = RegSnapshot {
            enums: vec![EnumEntry {
                schema: name.clone(),
                name,
                oid: Some(16500),
                array_oid: Some(16501),
            }],
            ..snap()
        };
        let text = format_regtype(&snap, 16501);
        assert!(text.len() > 4 * 63, "{}", text.len());
        assert!(text.len() <= crate::sql::window::SMALL_STRING_ROOM);
    }

    fn snap() -> RegSnapshot {
        RegSnapshot {
            search_path: vec!["app".into(), "public".into()],
            schemas: [
                ("app", Some(17000)),
                ("other", None),
                ("user", Some(17001)),
                ("Upper", Some(17002)),
                ("schema", Some(17003)),
            ]
            .into_iter()
            .map(|(name, oid)| SchemaEntry {
                name: name.to_string(),
                oid,
            })
            .collect(),
            enums: vec![
                EnumEntry {
                    schema: "app".into(),
                    name: "mood".into(),
                    oid: Some(16500),
                    array_oid: Some(16501),
                },
                EnumEntry {
                    schema: "other".into(),
                    name: "mood".into(),
                    oid: Some(16600),
                    array_oid: Some(16601),
                },
                EnumEntry {
                    schema: "other".into(),
                    name: "solo".into(),
                    oid: Some(16610),
                    array_oid: None,
                },
            ],
            // 実行時は点引きで埋まる。ここではテストが引く `public` の名前を先に与える。
            public_types: ["mood", "solo", "nosuch", "INT4", "int4", "shared"]
                .into_iter()
                .map(|n| (n.to_string(), n == "shared"))
                .collect(),
            udf_names: vec!["my_fn".into()],
        }
    }

    fn with<T>(f: impl FnOnce() -> T) -> T {
        let _g = RegScope::enter(RegMode::Values(Arc::new(snap())));
        f()
    }

    fn code(e: &SqlSurfaceError) -> &'static str {
        e.wire_code()
    }

    #[test]
    fn regtype_rejects_malformed_modifiers() {
        with(|| {
            for input in [
                "varchar()",
                "varchar(,)",
                "varchar(1,2)",
                "varchar(1,)",
                "numeric(1,2,3)",
                "pg_catalog(10).varchar",
                "varchar(10485761)",
                "character(10485761)",
                "timestamp(3) with time(-1) zone",
                "timestamp(3) with time(4) zone",
                "character(10) varying",
                "numeric(5)(6)",
            ] {
                assert!(parse_reg(RegKind::Type, input).is_err(), "{input}");
            }
            assert_eq!(parse_reg(RegKind::Type, "numeric(10, 2)").unwrap(), 1700);
            assert_eq!(parse_reg(RegKind::Type, "numeric(5,6)").unwrap(), 1700);
            assert_eq!(parse_reg(RegKind::Type, "varchar(10485760)").unwrap(), 1043);
            assert!(parse_reg(RegKind::Type, "timestamp(3) with time zone").is_ok());
        });
    }

    #[test]
    fn regtype_builtin_forms() {
        with(|| {
            for (input, want) in [
                ("int4", 23),
                ("integer", 23),
                (" INT4 ", 23),
                ("pg_catalog.int4", 23),
                ("\"int4\"", 23),
                ("int4[]", 1007),
                ("integer[][]", 1007),
                ("varchar(10)", 1043),
                ("character varying", 1043),
                ("double precision", 701),
                ("timestamp with time zone", 1184),
                ("timestamp(3) with time zone", 1184),
                ("23", 23),
                ("0", 0),
                ("-", 0),
                ("4294967295", 4_294_967_295),
                ("regtype", 2206),
            ] {
                assert_eq!(parse_reg(RegKind::Type, input).unwrap(), want, "{input}");
            }
        });
    }

    #[test]
    // intentional: docs/design/system-catalog-tenant-boundary.md
    fn regtype_errors_match_pg_codes() {
        with(|| {
            for (input, c) in [
                ("nosuch", "42704"),
                ("\"INT4\"", "42704"),
                ("pg_catalog.integer", "42704"),
                ("public.int4", "42704"),
                ("nosuch.int4", "3F000"),
                ("pg_catalog.nosuch", "42704"),
                ("", "42601"),
                ("int4 int4", "42601"),
                ("int4(3)", "42601"),
                ("[]int4", "42601"),
                ("(3)int4", "42601"),
                ("varchar(10)(5)", "42601"),
                ("int4[](3)", "42601"),
                ("int4[]int4", "42601"),
                ("a.b.c.int4", "42601"),
                ("x.y.z", "0A000"),
                ("4294967296", "22003"),
                ("-5", "42601"),
                ("vector", "0A000"),
                ("shared", "0A000"),
                ("pg_temp.x", "0A000"),
            ] {
                let e = parse_reg(RegKind::Type, input).unwrap_err();
                assert_eq!(code(&e), c, "{input}: {e}");
            }
        });
    }

    #[test]
    // intentional: docs/design/system-catalog-tenant-boundary.md
    fn regtype_enum_resolution_follows_search_path_and_qualification() {
        with(|| {
            assert_eq!(parse_reg(RegKind::Type, "mood").unwrap(), 16500);
            assert_eq!(parse_reg(RegKind::Type, "app.mood").unwrap(), 16500);
            assert_eq!(parse_reg(RegKind::Type, "other.mood").unwrap(), 16600);
            assert_eq!(parse_reg(RegKind::Type, "mood[]").unwrap(), 16501);
            assert!(parse_reg(RegKind::Type, "solo").is_err());
            assert_eq!(parse_reg(RegKind::Type, "other.solo").unwrap(), 16610);
            assert_eq!(
                code(&parse_reg(RegKind::Type, "other.solo[]").unwrap_err()),
                "0A000"
            );
        });
    }

    #[test]
    fn foreign_and_missing_schema_responses_are_identical() {
        with(|| {
            let a = parse_reg(RegKind::Type, "tenant_b_schema.t").unwrap_err();
            let b = parse_reg(RegKind::Type, "tenant_b_schema.t").unwrap_err();
            assert_eq!(a.to_string(), b.to_string());
            assert_eq!(code(&a), "3F000");
            let n = parse_reg(RegKind::Namespace, "tenant_b_schema").unwrap_err();
            assert_eq!(code(&n), "3F000");
        });
    }

    #[test]
    fn regtype_output() {
        with(|| {
            for (oid, want) in [
                (0, "-"),
                (23, "integer"),
                (1007, "integer[]"),
                (1043, "character varying"),
                (1184, "timestamp with time zone"),
                (16500, "mood"),
                (16501, "mood[]"),
                (16600, "other.mood"),
                (16610, "other.solo"),
                (99999, "99999"),
                (4_294_967_295, "4294967295"),
            ] {
                assert_eq!(format_reg(RegKind::Type, oid).unwrap(), want, "{oid}");
            }
        });
    }

    #[test]
    // intentional: docs/design/system-catalog-tenant-boundary.md
    fn regproc_and_regnamespace() {
        with(|| {
            assert_eq!(parse_reg(RegKind::Proc, "array_in").unwrap(), 750);
            assert_eq!(
                parse_reg(RegKind::Proc, "pg_catalog.array_in").unwrap(),
                750
            );
            for (input, c) in [
                ("nosuch", "42883"),
                ("public.array_in", "42883"),
                ("array_in(int4)", "42883"),
                ("", "42601"),
                ("my_fn", "0A000"),
            ] {
                let e = parse_reg(RegKind::Proc, input).unwrap_err();
                assert_eq!(code(&e), c, "{input}");
            }
            assert_eq!(format_reg(RegKind::Proc, 750).unwrap(), "array_in");
            assert_eq!(format_reg(RegKind::Proc, 1).unwrap(), "1");
            assert_eq!(parse_reg(RegKind::Namespace, "pg_catalog").unwrap(), 11);
            assert_eq!(parse_reg(RegKind::Namespace, "PUBLIC").unwrap(), 2200);
            assert_eq!(
                parse_reg(RegKind::Namespace, "information_schema").unwrap(),
                13283
            );
            for (input, c) in [
                ("nosuch", "3F000"),
                ("pg_temp", "0A000"),
                ("other", "0A000"),
                ("upper", "3F000"),
                ("", "42601"),
                ("a.b", "42601"),
            ] {
                let e = parse_reg(RegKind::Namespace, input).unwrap_err();
                assert_eq!(code(&e), c, "{input}");
            }
            assert_eq!(format_reg(RegKind::Namespace, 2200).unwrap(), "public");
            assert_eq!(format_reg(RegKind::Namespace, 12345).unwrap(), "12345");
            for (input, want) in [
                ("app", 17000),
                ("APP", 17000),
                (" app ", 17000),
                ("\"Upper\"", 17002),
            ] {
                assert_eq!(
                    parse_reg(RegKind::Namespace, input).unwrap(),
                    want,
                    "{input}"
                );
            }
            for (oid, want) in [
                (17000, "app"),
                (17001, "\"user\""),
                (17002, "\"Upper\""),
                (17003, "schema"),
            ] {
                assert_eq!(format_reg(RegKind::Namespace, oid).unwrap(), want, "{oid}");
            }
        });
    }

    #[test]
    // intentional: docs/design/system-catalog-tenant-boundary.md
    fn outside_scope_is_rejected_and_types_only_skips_the_catalog() {
        assert_eq!(
            code(&parse_reg(RegKind::Type, "int4").unwrap_err()),
            "0A000"
        );
        assert_eq!(code(&format_reg(RegKind::Type, 23).unwrap_err()), "0A000");
        let _g = RegScope::enter(RegMode::TypesOnly);
        assert_eq!(parse_reg(RegKind::Type, "nosuch").unwrap(), 0);
        assert_eq!(format_reg(RegKind::Type, 23).unwrap(), "");
    }

    #[test]
    fn oversized_input_is_rejected_before_parsing() {
        with(|| {
            let big = "a".repeat(MAX_REG_INPUT_BYTES + 1);
            let e = parse_reg(RegKind::Type, &big).unwrap_err();
            assert_eq!(code(&e), "54000");
        });
    }
}
