//! 宣言的 UDF 呼び出しの式層（TASK-79、対象ビヘイビア: SQL-9。ポインタ:
//! `docs/spec/05-tasks.md` TASK-79・`docs/spec/04-behavior/sql-surface.md` SQL-9）。
//!
//! `CREATE FUNCTION <name>(<params>) AS <expr>` で定義した宣言的 UDF を、`SELECT` の結果列・`WHERE` 条件の
//! いずれの位置からも単一文で呼び出せるようにする。式 AST（[`Expr`]）、セッション単位のレジストリ
//! （[`UdfRegistry`]）、束縛・インライン展開（[`bind_expr`]）、行コンテキストでの評価（[`eval`]）を提供する。
//!
//! - 構文（`Expr`）は `sql::allowlist::Parser` が組み立て、列名・関数名の意味論的な妥当性は検証しない。
//! - 束縛（[`bind_expr`]）は `sql::parser` の束縛段から呼ばれ、列参照の解決・関数名の解決（組み込み／
//!   登録済み UDF）・静的型検査・UDF 本体のインライン展開を行う。展開後は [`BoundExpr`]
//!   （レジストリを参照しない自己完結した木）になる。
//! - 評価（[`eval`]）は `sql::exec` の RLS→SCALAR 段のフック・投影段から呼ばれる。可視行（RLS-8 の
//!   暗黙適用を通過した行）にしか到達しない前提を [`eval`] 自体は検査しない（呼び出し元の契約）。
//!
//! untrusted な SQL 入力を扱うため `unwrap`/`expect`/添字アクセス `[]` を使わない
//! （`.claude/rules/coding-rust.md`）。0 除算・非有限値（NaN/∞）の生成は行単位で fail-closed に
//! 拒否し、黙って 0 や NULL へ丸めない（security.md「不安全な設計」）。

use std::borrow::Cow;
use std::sync::Arc;

use crate::catalog;
use crate::catalog::{ColumnType, TableSchema};
use crate::row_codec::ScalarRef;
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::datetime_fn::{self, DatePartField, DateTruncUnit};
use crate::sql::interval_arith;
use crate::sql::string_fn;
use crate::sql::time_fn::{self, StatementClock};
use crate::wasm_udf::{
    check_signature_against_abi, SandboxLimits, TrapKind, WasmUdfBackend, WasmUdfError,
    WasmUdfSignature,
};

/// UDF 定義が持てるパラメータ数の上限（`54000` で拒否）。
pub const MAX_UDF_PARAMS: usize = 32;
/// `COALESCE` と SQL/JSON の `PASSING` が持てる要素数の上限（`54000`）。
/// 関数呼び出しの引数上限は [`MAX_FUNCTION_CALL_ARGS`]（Issue #1910）であり、
/// この定数とは別物（値・意味ともに変えない）。
pub const MAX_CALL_ARGS: usize = 32;
/// 関数呼び出し（組み込み・UDF 問わず）1 回あたりの引数数上限（100 個。超過は `54023`）。
/// SQL-65 (3)・Issue #1910。構文段（`allowlist`）と束縛段（`bind_call`・
/// `validate_closed_expr`）の双方で、関数名の解決より先に判定する。
pub const MAX_FUNCTION_CALL_ARGS: usize = 100;
/// [`MAX_FUNCTION_CALL_ARGS`] 超過時の固定文言（利用者の入力は埋め込まない）。
pub(crate) const TOO_MANY_FUNCTION_ARGS_DETAIL: &str =
    "cannot pass more than 100 arguments to a function";
/// 式の構文解析時の再帰深さ上限（スタック消費の上限。`54000`）。
pub const MAX_EXPR_DEPTH: usize = 32;
/// UDF インライン展開後の式ノード数上限（多段呼び出しによる指数的膨張への歯止め）。
/// `sql::allowlist::Parser` はこれと同一の値を構文解析時のノード数予算
/// （`Parser::expr_node_budget`）としても共有し、左結合ループが `MAX_EXPR_DEPTH`
/// をすり抜けて木を積み続ける入力（"1+1+...+1" 等）を頭打ちにする（`54000`）。
pub const MAX_EXPR_NODES: usize = 1024;
/// `CASE` 式 1 個が持てる `WHEN` 分岐数の上限（対象ビヘイビア: SQL-26。Issue #921）。
/// `sql::allowlist::Parser::parse_case_expr` が構文段で、[`bind_case`] が
/// 束縛段（UDF インライン展開後）で独立に検査する（`54000`）。
pub const MAX_CASE_BRANCHES: usize = 64;
/// `CASE`／`COALESCE`／`NULLIF` の入れ子段数上限（対象ビヘイビア: SQL-26。
/// Issue #921）。構文段（`sql::allowlist::Parser`）では字面上のネストを、
/// 束縛段（[`BindEnv::case_nesting`]）では UDF 本体インライン展開後の実際の
/// ネストを、それぞれ独立に検査する（構文段の計測値だけでは UDF 呼び出しの
/// 展開によって実際のネストがすり抜けうるため。`54000`）。
pub const MAX_CASE_NESTING: usize = 8;
/// セッション限定（UDF カタログ由来でない）の宣言的 UDF・WASM UDF・ルーチンの合計上限（`54000`）。
/// カタログ由来の関数は別バケット（上限は `catalog::function::MAX_FUNCTIONS`）で数え、
/// 互いの枠を奪わない（Issue #2883。SQL-66 (5) ポインタ）。
pub const MAX_SESSION_UDFS: usize = 64;
/// 1 セッションのレジストリ全体の上限（セッション限定 + カタログ由来。定数でメモリ上限を抑える）。
pub const MAX_REGISTRY_UDFS: usize = MAX_SESSION_UDFS + crate::catalog::function::MAX_FUNCTIONS;

/// 関数登録時に上限を数えるバケット（Issue #2883）。`commit_function_definition` が
/// `mark_catalog_origin` より前に呼ばれるため、検証時点で登録先を指定する必要がある。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UdfCapacity {
    /// セッション限定バケット（`MAX_SESSION_UDFS`）。
    SessionLocal,
    /// カタログ由来バケット（`MAX_FUNCTIONS`）。
    Catalog,
    /// 判定しない（置換の probe 用）。
    Unchecked,
}
/// WASM UDF 呼び出しの引数数（TASK-149。ABI 固定シグネチャ
/// `(Vector, Scalar) -> Scalar` のため常に 2）。
const WASM_CALL_ARITY: usize = 2;
/// `f64` の 52 bit 仮数部で整数値を正確に表現できる上限（`2^53`）。行 `id`
/// （[`id_as_finite_scalar`]）・整数の数値リテラル（[`bind_expr_in`] の
/// `Expr::Number` 束縛）の双方で同一の正確表現境界として共有する。
const MAX_EXACT_F64_INT: u64 = 1u64 << 53;

/// 数値リテラルの生文字列（符号なし。`-` は呼び出し元が別トークンとして処理する）を
/// `f64` へ束縛する（TASK-79・SQL-9 の `Expr::Number` 束縛から TASK-167・SQL-14
/// （`sql::group_by` の HAVING/LIMIT リテラル束縛）が共有できるよう切り出した）。
/// 整数リテラル（桁のみ、または `NUMERIC` 列の受理文法に合わせた末尾ドット付き
/// 整数〔`1.` 形〕。いずれも数学的には整数）は `f64::from_str` が黙って最近接値へ
/// 丸めうる（`raw.parse::<f64>()` はエラーにならない）。`2^53` を超える整数は
/// `f64` で正確に表現できないという境界を、丸め変換の *前* に整数として検査する
/// ことで、大きな整数リテラルが精度欠落によって別の値と黙って同一視されるのを
/// 防ぐ（fail-closed。security.md「不安全な設計」対応）。
pub(crate) fn parse_number_literal(raw: &str) -> Result<f64, SqlSurfaceError> {
    // 末尾ドット付き整数（`1.` 形。`sql::lexer::lex_number`・Issue #885）も数学的には整数で、
    // 桁だけを見る判定ではドットの分だけ弾かれ、2^53 超の値が exactness ガードを素通りして
    // 下の `raw.parse::<f64>()` で無音に丸められる。末尾ドットを除いた残りが 1 桁以上の
    // 数字のみなら整数として判定する。NoSQL `filter` の負数の生テキスト（Issue #1183。
    // 構文段は負の数値リテラルを `-n` の文字列へ畳んで渡す。Issue #1430）は先頭の `-` を除いた絶対値で判定する。
    let abs_raw = match raw.strip_prefix('-') {
        Some(unsigned) if !unsigned.is_empty() => unsigned,
        _ => raw,
    };
    let integer_digits: Option<&str> = if !abs_raw.is_empty()
        && abs_raw.bytes().all(|b| b.is_ascii_digit())
    {
        Some(abs_raw)
    } else if let Some(stripped) = abs_raw.strip_suffix('.') {
        (!stripped.is_empty() && stripped.bytes().all(|b| b.is_ascii_digit())).then_some(stripped)
    } else {
        None
    };
    if let Some(digits) = integer_digits {
        let as_int: u64 = digits.parse().map_err(|_| {
            // 桁数が多すぎて `u64` にも収まらない（`u64::MAX` 超）場合も、
            // `f64` で正確に表現できないことに変わりはない。
            SqlSurfaceError::numeric_out_of_range(
                "integer literal exceeds the range that can be exactly represented",
            )
        })?;
        if as_int > MAX_EXACT_F64_INT {
            return Err(SqlSurfaceError::numeric_out_of_range(
                "integer literal exceeds the range that can be exactly represented",
            ));
        }
    }
    // 小数表記（`9007199254740993.0`）・指数表記（`9.007199254740993e15`）でも、値が
    // 数学的に整数なら同じ exactness 判定を丸め変換の前に適用する（NoSQL `filter` が
    // JSON の生数値を渡すため到達する。Issue #1183）。
    if integral_decimal_exceeds_exact_f64(abs_raw) {
        return Err(SqlSurfaceError::numeric_out_of_range(
            "integer literal exceeds the range that can be exactly represented",
        ));
    }
    let v: f64 = raw
        .parse()
        .map_err(|_| SqlSurfaceError::unsupported(format!("malformed number: {raw}")))?;
    if !v.is_finite() {
        return Err(SqlSurfaceError::invalid_input(
            "numeric literal is not finite",
        ));
    }
    Ok(v)
}

/// 符号なしの 10 進表記（`d+[.d*][e[+-]d+]`）が数学的に整数値で、かつ `2^53` を超える
/// か（`f64` で正確に表現できないか）を、`f64` への丸め変換を介さず判定する。
/// 非整数値（小数部が 0 でない）・不正形式は `false`（後段の通常経路に任せる）。
/// 整数の字面・末尾ドット形は [`parse_number_literal`] が別途検査済みだが、
/// 本関数はそれらも同じ結果を返す。
fn integral_decimal_exceeds_exact_f64(abs_raw: &str) -> bool {
    let (mantissa, exp_part) = match abs_raw.find(['e', 'E']) {
        Some(i) => (&abs_raw[..i], Some(&abs_raw[i + 1..])),
        None => (abs_raw, None),
    };
    let exp: i64 = match exp_part {
        None => 0,
        Some(e) => match e.parse() {
            Ok(v) => v,
            // 符号付き 10 進数字列だが i64 に収まらない指数は表現範囲外として拒否側へ倒す
            // （fail-closed）。それ以外の不正形式は後段の通常経路（malformed）に任せる。
            Err(_) => {
                let digits = e.strip_prefix(['+', '-']).unwrap_or(e);
                return !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
            }
        },
    };
    let (int_part, frac_part) = match mantissa.split_once('.') {
        Some((i, f)) => (i, f),
        None => (mantissa, ""),
    };
    if int_part.is_empty() && frac_part.is_empty() {
        return false;
    }
    if !int_part
        .bytes()
        .chain(frac_part.bytes())
        .all(|b| b.is_ascii_digit())
    {
        return false;
    }
    let digits: String = int_part.chars().chain(frac_part.chars()).collect();
    let trimmed = digits.trim_start_matches('0');
    if trimmed.is_empty() {
        return false; // 0
    }
    let trimmed = trimmed.trim_end_matches('0');
    let trailing_zeros = (digits.trim_start_matches('0').len() - trimmed.len()) as i64;
    // 値 = trimmed × 10^exp10（trimmed は末尾 0 なし）。
    // 指数は未信頼入力（NoSQL `filter` の JSON 数値）由来のため、加減算はすべて
    // checked で行い、i64 に収まらない指数は表現範囲外として拒否側（`true`）へ倒す
    // （panic・折り返しによる誤判定を作らない。fail-closed）。
    let Some(exp10) = i64::try_from(frac_part.len())
        .ok()
        .and_then(|frac_len| exp.checked_sub(frac_len))
        .and_then(|e| e.checked_add(trailing_zeros))
    else {
        return true;
    };
    if exp10 < 0 {
        return false; // 小数部が 0 でない（非整数）。
    }
    let Some(total_digits) = i64::try_from(trimmed.len())
        .ok()
        .and_then(|len| len.checked_add(exp10))
    else {
        return true;
    };
    if total_digits > 20 {
        return true; // `u64` 上限（20 桁）超は 2^53 を確実に超える。
    }
    let mut value: u128 = match trimmed.parse() {
        Ok(v) => v,
        Err(_) => return true,
    };
    for _ in 0..exp10 {
        value = match value.checked_mul(10) {
            Some(v) => v,
            None => return true,
        };
    }
    value > u128::from(MAX_EXACT_F64_INT)
}

/// 式の二項演算子。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    /// 剰余（`%`。`* /` と同じ優先度・左結合。Issue #3273・SQL-42 ポインタ）。
    Rem,
    Gt,
    Lt,
    Ge,
    Le,
    Eq,
}

/// 構文段の式 AST（`allowlist::Parser` が構築する。列名・関数名の意味論的妥当性は
/// 未検証）。`CREATE FUNCTION` の本体・`SELECT` の式項目・`WHERE` の式述語が共通で使う。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expr {
    /// 数値リテラル（`lexer::Token::Number` の生文字列。小数を許容）。
    Number(String),
    /// 文字列リテラル（Issue #919・SQL-26。値は字句段でクォート解除済み）。
    /// 単独では TEXT 型として束縛する。比較演算子（`> < >= <= =`）の片側だけが
    /// 文字列リテラルで、反対側が数値のときに限り、PostgreSQL の unknown 型リテラルと
    /// 同様に反対側の型として解釈する（Issue #1408。`bind_unknown_literal_against`）。
    String(String),
    /// 識別子（列参照・UDF パラメータ参照のいずれかは束縛段で解決する）。
    Ident(String),
    /// 関数呼び出し（組み込みまたは登録済み UDF のいずれかは束縛段で解決する）。
    Call { name: String, args: Vec<Expr> },
    Binary {
        op: BinOp,
        lhs: Box<Expr>,
        rhs: Box<Expr>,
    },
    /// `NULL` リテラル（対象ビヘイビア: SQL-26。Issue #921）。束縛段
    /// （[`bind_expr_in`]）は `CASE` の THEN／ELSE・`COALESCE`／`NULLIF` の
    /// 引数の 3 箇所でのみこの variant を受理し、型を兄弟枝から単一化する。
    /// それ以外の位置（`id + NULL` 等）は型を決められない形として
    /// `FeatureNotSupported`（`0A000`）で拒否する。
    Null,
    /// `CASE` 式（対象ビヘイビア: SQL-26。単純形は Issue #3279）。
    ///
    /// - `operand == None`（検索形 `CASE WHEN <cond> THEN <result> ... [ELSE <result>] END`）:
    ///   `whens[i].0` は条件で、`cond` 中の論理演算（`AND`/`OR`/`IS NULL` 等）は許可リスト
    ///   （`sql::allowlist::Parser`）が構文段で拒否するため、常に比較の [`Expr::Binary`] になる。
    /// - `operand == Some(x)`（単純形 `CASE x WHEN v THEN <result> ... END`）: `whens[i].0` は
    ///   条件ではなく比較値 `v_i` で、意味は各分岐 `x = v_i`（NULL は一致しない）。被演算子 `x` は
    ///   構文段で複製せず AST に 1 回だけ保持する（`routine_fold` が副作用を持つ呼び出しを
    ///   1 回だけ起動できるようにするため）。条件を解釈する箇所は
    ///   [`simple_case_conditions`] で検索形の条件列へ下げてから処理する。
    Case {
        operand: Option<Box<Expr>>,
        whens: Vec<(Expr, Expr)>,
        else_result: Option<Box<Expr>>,
    },
    /// `COALESCE(<arg>, ...)`（対象ビヘイビア: SQL-26）。最初の非 NULL 引数を返す。
    Coalesce(Vec<Expr>),
    /// `NULLIF(<lhs>, <rhs>)`（対象ビヘイビア: SQL-26）。両辺が等しければ NULL、
    /// 異なれば `lhs` を返す。
    NullIf(Box<Expr>, Box<Expr>),
    /// `<lhs> IS [NOT] DISTINCT FROM <rhs>`（対象ビヘイビア: SQL-54。Issue #1783）。
    /// NULL 安全な等価比較で、結果は常に真偽値（NULL を返さない）。`negated` が真なら
    /// `IS NOT DISTINCT FROM`。構文段（`allowlist::Parser::parse_expression_predicate`）が
    /// 生成し、`where_negation` が前置 `NOT` を `negated` の反転へ押し下げる。
    /// 変更履歴: 本 variant の追加は `Expr` の網羅的 match を持つ外部コードへの破壊的変更。
    IsDistinctFrom {
        negated: bool,
        lhs: Box<Expr>,
        rhs: Box<Expr>,
    },
    /// `<lhs> ~ | ~* | !~ | !~* <pattern>`（正規表現マッチ。対象ビヘイビア: SQL-55。Issue #1787）。
    /// `pattern` は [`Expr::String`] か [`Expr::Null`]（後置 `COLLATE` があれば [`Expr::Collate`] で
    /// 包む）で、構文段（`allowlist::Parser::parse_regex_rest`）が保証する（`$n` は Bind で置換済み）。`negated` は `!~`／`!~*` と前置 `NOT` の合成結果で、
    /// `where_negation` が反転する。左辺・パターンが NULL なら否定の有無に関わらず NULL。
    RegexMatch {
        negated: bool,
        case_insensitive: bool,
        lhs: Box<Expr>,
        pattern: Box<Expr>,
        /// `SIMILAR TO` 由来のとき、変換前の生パターンのバイト長（Issue #1788）。`pattern` は変換後の
        /// ARE（ラッパー付き・ESCAPE 除去済み）で長さが生パターンとずれるため、設定済みの
        /// パターン長上限は束縛時にこの値へ適用する（`regex-limits-cli.md` D2）。`~` 系は `None`。
        raw_pattern_len: Option<usize>,
    },
    /// `DATE '<literal>'`（型付きリテラル。対象ビヘイビア: SQL-26。Issue #920）。
    /// 構文段（`allowlist::Parser::parse_primary_expr`）で
    /// `crate::datetime::parse_date` を即座に解析済みの値を保持する（生文字列を
    /// 保持しないのは、CHECK・ビューの render→再パース往復で区切り文字の表記
    /// 揺れ〔`T` 区切り／空白区切り〕が食い違って壊れるのを避けるため）。
    DateLiteral(i32),
    /// `TIMESTAMP '<literal>'`（[`Expr::DateLiteral`] と同じ理由。値は
    /// `crate::datetime::parse_timestamp` の解析結果＝マイクロ秒）。
    TimestampLiteral(i64),
    /// `TIME '<literal>'`（[`Expr::DateLiteral`] と同じ理由。値は
    /// `crate::datetime::parse_time` の解析結果＝0 時起点のマイクロ秒。Issue #1570）。
    TimeLiteral(i64),
    /// `TIMESTAMPTZ '<literal>'`／`TIMESTAMP WITH TIME ZONE '<literal>'`（Issue #1576・TABLE-33）。
    /// 構文段はセッション TimeZone を知らない（セッション TZ の束縛は実行段）ため、ゾーン指定
    /// （`Z`・数値 offset・IANA 名）を持つ入力は UTC マイクロ秒へ解決済みで保持し、持たない入力は
    /// 壁時計のまま保持して束縛時にセッション TZ で UTC へ確定する（`session_local = true`）。
    TimestampTzLiteral { micros: i64, session_local: bool },
    /// `INTERVAL '<literal>'`（型付きリテラル。対象ビヘイビア: TABLE-34。Issue #1581）。
    /// 構文段が `crate::datetime::parse_interval` で解析済みの三要素を保持する
    /// （[`Expr::DateLiteral`] と同じ理由で生文字列は保持しない）。
    IntervalLiteral(crate::datetime::Interval),
    /// jsonb の演算子（パス取得 `->` `->>` `#>` `#>>`・包含 `@>` `<@`・存在 `?` `?|` `?&`。
    /// 対象ビヘイビア: TABLE-25。Issue #1596・#1598）。構文段（`allowlist::Parser::parse_json_access_expr`）が
    /// PostgreSQL と同じ優先順位（加減算より弱く比較より強い）・左結合で生成する。
    /// [`BinOp`] とは別 variant にして、索引計画・宣言的述語・CHECK 等が
    /// 算術・比較の網羅 match へ誤って流し込まないようにする。
    JsonAccess {
        op: JsonAccessOp,
        lhs: Box<Expr>,
        rhs: Box<Expr>,
    },
    /// ベクトルの距離式 `<lhs> <距離演算子> <rhs>`（対象ビヘイビア: SQL-74 (1)・Issue #2035）。
    /// WHERE の比較・`BETWEEN` の被演算子としてだけ構文段が生成する
    /// （`allowlist::Parser::parse_json_access_rest`。優先順位は JSON 演算子と同じ
    /// 「その他の演算子」の段で左結合）。算術・比較の網羅 match へ流れ込まないよう
    /// [`Expr::JsonAccess`] と同じく [`BinOp`] とは別 variant にしている。
    /// 束縛段（`bind_vector_distance_operands`）が被演算子を検証し、評価が結線されるまで
    /// （Issue #2036）は fail-closed の `0A000` で止める。
    ///
    /// 変更履歴: 本 variant の追加は `Expr` の網羅的 match を持つ外部コードへの破壊的変更。
    VectorDistance {
        kind: crate::sql::lexer::DistanceKind,
        lhs: Box<Expr>,
        rhs: Box<Expr>,
    },
    /// 括弧なしの SQL 値関数（`CURRENT_TIMESTAMP`・`CURRENT_DATE`・`LOCALTIMESTAMP` 等。
    /// 対象ビヘイビア: SQL-37・Issue #1586）。構文段（`allowlist::Parser::parse_primary_expr`）が
    /// **引用されていない**識別子の予約語一致でだけ生成する（引用識別子は列参照のまま）。
    /// `precision` は `CURRENT_TIMESTAMP(p)` の小数秒桁数（括弧内が整数リテラル 1 個のとき）。
    /// 関数形の `now()` 等は従来どおり [`Expr::Call`]。
    ValueFunction {
        kind: ValueFunctionKind,
        precision: Option<u8>,
    },
    /// 式の照合指定 `<expr> COLLATE "<名前>"`（対象ビヘイビア: TABLE-28。Issue #1609・#2190）。
    /// 構文段（`allowlist::Parser`）が照合名を許可リスト（[`crate::collation::Collation`]）で
    /// 解決済みで、未知の名前は `42704` で拒否されている。束縛後の `BoundExpr` は内側の式と
    /// 同じで（束縛段は内側が文字列系であることだけを検査する）、照合は比較演算子の腕
    /// （葉同士の比較）と ORDER BY・MIN/MAX のキー束縛が AST から導出して運ぶ。それ以外の位置の
    /// 非バイト列順の照合は `0A000`。
    Collate {
        expr: Box<Expr>,
        collation: crate::collation::Collation,
    },
    /// SQL/JSON 問い合わせ関数 `JSON_EXISTS`・`JSON_VALUE`・`JSON_QUERY`（対象ビヘイビア:
    /// TABLE-25・TASK-273。Issue #2187）。構文段（`allowlist::Parser::parse_sql_json_query`）が
    /// 専用の句（`PASSING`・`RETURNING`・ラッパー・引用符・`ON EMPTY`／`ON ERROR`）を構造のまま
    /// 保持する。位置引数へ脱糖しないのは、句を引数の並びで正直に表せないことと、内部名が既定の
    /// 列名・利用者の呼び出しへ漏れることを避けるため。束縛・評価は `sql::jsonpath_fn`。
    SqlJsonQuery(Box<SqlJsonQueryExpr>),
    /// `CAST(<expr> AS <type>)` と `<type> '<literal>'`（対象ビヘイビア: SQL-47。Issue #1590）。
    /// 構文段（`allowlist::Parser::parse_cast_expr`）が変換先を [`crate::sql::cast::CastType`]
    /// へ解決済みで保持する（未知の型名は `42704`、`vector` は `0A000` で構文段が拒否する）。
    /// 束縛・規則表の判定は `sql::cast::bind_cast`。`NULL` は被演算子の位置でのみ受理する。
    Cast {
        expr: Box<Expr>,
        ty: crate::sql::cast::CastType,
    },
    /// 配列コンストラクタ `ARRAY[<expr>, ...]`（対象ビヘイビア: TABLE-35。Issue #1602）。
    /// 要素型の統一は束縛段（`sql::array_expr`）が行う。多次元・`ARRAY(<subquery>)` は構文段が拒否する。
    ArrayConstructor(Vec<Expr>),
    /// 配列の添字 `<base>[<i>]`・スライス `<base>[<lo>:<hi>]`（TABLE-35。Issue #1602）。
    /// 基底は列参照または括弧式に限る（PG の `c_expr opt_indirection` と同じ）。
    Subscript {
        base: Box<Expr>,
        subscript: ArraySubscript,
    },
    /// 量化比較 `<lhs> <op> ANY|SOME|ALL (<array>)`（対象ビヘイビア: TABLE-35。Issue #1603）。
    /// 構文段（`allowlist::Parser::parse_expression_predicate`）が WHERE の式述語の頂点としてだけ生成し、
    /// `SOME` は `ANY` に正規化する。束縛・評価は `sql::array_ops`。サブクエリ形は構文段が `0A000` で拒否する。
    Quantified {
        op: QuantifiedOp,
        quantifier: Quantifier,
        lhs: Box<Expr>,
        rhs: Box<Expr>,
    },
}

/// 量化比較・配列どうしの比較で使う比較演算子（[`Expr::Quantified`]・[`BoundExpr::ArrayCompare`]）。
/// [`BinOp`] には `<>` が無く、`BinOp` を拡張すると算術・比較の網羅 match が広範に崩れるため、
/// 配列系の述語専用に別の列挙にしている（TABLE-35。Issue #1603）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArrayCmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl ArrayCmpOp {
    /// 演算子の否定（`NOT (a = b)` ↔ `a <> b`、`<` ↔ `>=`）。量化子の反転と組で
    /// `where_negation` が使う。三値論理でも `NOT (x op y)` は `x (!op) y` と等価（NULL は NULL のまま）。
    pub fn negated(self) -> Self {
        match self {
            ArrayCmpOp::Eq => ArrayCmpOp::Ne,
            ArrayCmpOp::Ne => ArrayCmpOp::Eq,
            ArrayCmpOp::Lt => ArrayCmpOp::Ge,
            ArrayCmpOp::Le => ArrayCmpOp::Gt,
            ArrayCmpOp::Gt => ArrayCmpOp::Le,
            ArrayCmpOp::Ge => ArrayCmpOp::Lt,
        }
    }

    /// `content_hash` 用の安定した 1 バイト識別子（変更禁止）。
    pub(crate) fn hash_tag(self) -> u8 {
        match self {
            ArrayCmpOp::Eq => 1,
            ArrayCmpOp::Ne => 2,
            ArrayCmpOp::Lt => 3,
            ArrayCmpOp::Le => 4,
            ArrayCmpOp::Gt => 5,
            ArrayCmpOp::Ge => 6,
        }
    }

    /// SQL 表記（CHECK／ビューの描画用）。
    pub fn as_sql(self) -> &'static str {
        match self {
            ArrayCmpOp::Eq => "=",
            ArrayCmpOp::Ne => "<>",
            ArrayCmpOp::Lt => "<",
            ArrayCmpOp::Le => "<=",
            ArrayCmpOp::Gt => ">",
            ArrayCmpOp::Ge => ">=",
        }
    }
}

/// 量化比較 `<lhs> <op> ANY|SOME|ALL (<array>)` の演算子（[`Expr::Quantified`]・
/// [`BoundExpr::ArrayQuantified`]）。比較演算子 [`ArrayCmpOp`] に加え、`LIKE`／`ILIKE`／
/// `NOT LIKE`／`NOT ILIKE`（`~~` 系の演算子名を含む）を持つ。`ArrayCmpOp` は配列どうしの比較とも
/// 共有するため LIKE は足さず、量化専用の本列挙に分ける（SQL-9・Issue #3258）。
///
/// 破壊的変更（Issue #3258）: `Expr::Quantified.op`・`BoundExpr::ArrayQuantified.op` の型を
/// `ArrayCmpOp` から本列挙へ変更した。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuantifiedOp {
    /// 比較演算子（`=` `<>` `<` `<=` `>` `>=`）。
    Cmp(ArrayCmpOp),
    /// `[NOT] LIKE|ILIKE`。`negated` は `x NOT LIKE ANY (a)`（一致しない要素が 1 つでもある）の
    /// 後置 NOT で、量化子の反転（外側の前置 NOT）とは別物。
    Like {
        negated: bool,
        case_insensitive: bool,
    },
}

impl QuantifiedOp {
    /// 演算子の否定。量化子の反転と組で `where_negation` が使う（`NOT (x LIKE ANY a)` =
    /// `x NOT LIKE ALL a`。三値論理でも成り立つ）。
    pub fn negated(self) -> Self {
        match self {
            QuantifiedOp::Cmp(c) => QuantifiedOp::Cmp(c.negated()),
            QuantifiedOp::Like {
                negated,
                case_insensitive,
            } => QuantifiedOp::Like {
                negated: !negated,
                case_insensitive,
            },
        }
    }

    /// `content_hash` 用の安定した 1 バイト識別子（変更禁止）。比較演算子は
    /// [`ArrayCmpOp::hash_tag`]（1〜6）をそのまま使い、既存の内容ハッシュを変えない。
    pub(crate) fn hash_tag(self) -> u8 {
        match self {
            QuantifiedOp::Cmp(c) => c.hash_tag(),
            QuantifiedOp::Like {
                negated: false,
                case_insensitive: false,
            } => 7,
            QuantifiedOp::Like {
                negated: false,
                case_insensitive: true,
            } => 8,
            QuantifiedOp::Like {
                negated: true,
                case_insensitive: false,
            } => 9,
            QuantifiedOp::Like {
                negated: true,
                case_insensitive: true,
            } => 10,
        }
    }

    /// SQL 表記（CHECK／ポリシー式の再解析可能な描画用）。
    pub fn as_sql(self) -> &'static str {
        match self {
            QuantifiedOp::Cmp(c) => c.as_sql(),
            QuantifiedOp::Like {
                negated: false,
                case_insensitive: false,
            } => "LIKE",
            QuantifiedOp::Like {
                negated: false,
                case_insensitive: true,
            } => "ILIKE",
            QuantifiedOp::Like {
                negated: true,
                case_insensitive: false,
            } => "NOT LIKE",
            QuantifiedOp::Like {
                negated: true,
                case_insensitive: true,
            } => "NOT ILIKE",
        }
    }
}

/// 量化子（[`Expr::Quantified`]）。`SOME` は構文段で `Any` に正規化される。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quantifier {
    Any,
    All,
}

impl Quantifier {
    /// 量化子の反転（ANY ↔ ALL）。量化の De Morgan（`NOT (x op ANY a)` = `x !op ALL a`）に使う。
    pub fn flipped(self) -> Self {
        match self {
            Quantifier::Any => Quantifier::All,
            Quantifier::All => Quantifier::Any,
        }
    }
}

/// 配列の包含・被包含・重なり（[`BoundExpr::ArrayContainment`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArrayContainOp {
    /// `@>`（左が右を含む）。
    Contains,
    /// `<@`（左が右に含まれる）。
    ContainedBy,
    /// `&&`（共通要素がある）。
    Overlap,
}

impl BoundExpr {
    /// 配列コンストラクタ・添字・スライスの子の束縛式を出現順に返す（それ以外は `None`）。
    /// 子を再帰で辿るだけの網羅 match が同じ分解を共有するための補助（TABLE-35・Issue #1602）。
    pub(crate) fn array_children(&self) -> Option<Vec<&BoundExpr>> {
        match self {
            BoundExpr::ArrayConstructor { items, .. } => Some(items.iter().collect()),
            BoundExpr::ArrayIndex { base, index, .. } => Some(vec![base.as_ref(), index.as_ref()]),
            BoundExpr::ArraySlice { base, lo, hi, .. } => {
                let mut out: Vec<&BoundExpr> = vec![base.as_ref()];
                out.extend([lo, hi].into_iter().flatten().map(|b| b.as_ref()));
                Some(out)
            }
            // 配列述語（TABLE-35・Issue #1603）の子も同じ補助で辿る。
            BoundExpr::ArrayCompare { lhs, rhs, .. }
            | BoundExpr::ArrayContainment { lhs, rhs, .. } => {
                Some(vec![lhs.as_ref(), rhs.as_ref()])
            }
            BoundExpr::ArrayQuantified { lhs, array, .. } => {
                Some(vec![lhs.as_ref(), array.as_ref()])
            }
            _ => None,
        }
    }
}

impl Expr {
    /// 裸の列参照（`Expr::Ident`）のときだけ列名を返す。LIKE／ILIKE 述語の左辺
    /// （`WherePredicate::Prefix.lhs`、SQL-54・Issue #1781）が「従来経路（宣言的フィルタ・
    /// スカラー索引・content_hash）に乗る裸の列か、式左辺か」を判定する唯一の入口。
    pub fn as_bare_column(&self) -> Option<&str> {
        match self {
            Expr::Ident(name) => Some(name.as_str()),
            _ => None,
        }
    }

    /// 配列コンストラクタ・添字の子式を出現順に返す（それ以外の variant は `None`）。
    /// 子を再帰で辿るだけの網羅 match（ビューの参照列収集・名前収集・CHECK 描画等）が
    /// 同じ分解を共有するための補助（TABLE-35。Issue #1602）。
    pub(crate) fn array_expr_children(&self) -> Option<Vec<&Expr>> {
        match self {
            Expr::ArrayConstructor(items) => Some(items.iter().collect()),
            Expr::Subscript { base, subscript } => {
                let mut out: Vec<&Expr> = vec![base.as_ref()];
                match subscript {
                    ArraySubscript::Index(i) => out.push(i.as_ref()),
                    ArraySubscript::Slice { lo, hi } => {
                        out.extend([lo, hi].into_iter().flatten().map(|b| b.as_ref()));
                    }
                }
                Some(out)
            }
            // 量化比較（TABLE-35・Issue #1603）も子（左辺・配列式）を再帰で辿るだけの走査と共有する。
            Expr::Quantified { lhs, rhs, .. } => Some(vec![lhs.as_ref(), rhs.as_ref()]),
            _ => None,
        }
    }

    /// 配列コンストラクタ・添字の子式を `f` で写した新しい式を返す（それ以外は `None`）。
    /// 識別子の書き換えなど、構造を保ったまま子を置換する走査が共有する補助。
    pub(crate) fn try_map_array_children<E>(
        &self,
        f: &mut dyn FnMut(&Expr) -> Result<Expr, E>,
    ) -> Option<Result<Expr, E>> {
        match self {
            Expr::ArrayConstructor(items) => Some(
                items
                    .iter()
                    .map(&mut *f)
                    .collect::<Result<Vec<_>, E>>()
                    .map(Expr::ArrayConstructor),
            ),
            Expr::Subscript { base, subscript } => Some((|| {
                let base = Box::new(f(base)?);
                let subscript = match subscript {
                    ArraySubscript::Index(i) => ArraySubscript::Index(Box::new(f(i)?)),
                    ArraySubscript::Slice { lo, hi } => ArraySubscript::Slice {
                        lo: lo.as_deref().map(|e| f(e).map(Box::new)).transpose()?,
                        hi: hi.as_deref().map(|e| f(e).map(Box::new)).transpose()?,
                    },
                };
                Ok(Expr::Subscript { base, subscript })
            })()),
            Expr::Quantified {
                op,
                quantifier,
                lhs,
                rhs,
            } => Some((|| {
                Ok(Expr::Quantified {
                    op: *op,
                    quantifier: *quantifier,
                    lhs: Box::new(f(lhs)?),
                    rhs: Box::new(f(rhs)?),
                })
            })()),
            _ => None,
        }
    }
}

/// 添字の種別（[`Expr::Subscript`]）。スライスの境界は片側省略を `None` で表す。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArraySubscript {
    /// `[i]`。
    Index(Box<Expr>),
    /// `[lo:hi]`・`[:hi]`・`[lo:]`・`[:]`。
    Slice {
        lo: Option<Box<Expr>>,
        hi: Option<Box<Expr>>,
    },
}

/// SQL/JSON 問い合わせ関数の種別（[`Expr::SqlJsonQuery`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqlJsonQueryKind {
    Exists,
    Value,
    Query,
}

impl SqlJsonQueryKind {
    /// 既定の列名・エラー文に使う関数名（PostgreSQL と同じ小文字）。
    pub fn as_str(self) -> &'static str {
        match self {
            SqlJsonQueryKind::Exists => "json_exists",
            SqlJsonQueryKind::Value => "json_value",
            SqlJsonQueryKind::Query => "json_query",
        }
    }

    /// 内容ハッシュ用の変更禁止タグ（`recovery::content_hash`）。
    pub(crate) fn hash_tag(self) -> u8 {
        match self {
            SqlJsonQueryKind::Exists => 1,
            SqlJsonQueryKind::Value => 2,
            SqlJsonQueryKind::Query => 3,
        }
    }
}

/// `ON EMPTY`／`ON ERROR` の挙動（[`SqlJsonQueryExpr`]）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SqlJsonBehavior {
    Error,
    Null,
    True,
    False,
    Unknown,
    /// `EMPTY [ARRAY]`（`[]`）。
    EmptyArray,
    /// `EMPTY OBJECT`（`{}`）。
    EmptyObject,
    /// `DEFAULT <式>`（構文段は式をそのまま保持し、束縛段が受理形を検査する）。
    Default(Box<Expr>),
}

impl SqlJsonBehavior {
    /// 内容ハッシュ用の変更禁止タグ（`recovery::content_hash`。`Default` は 8）。
    pub(crate) fn hash_tag(&self) -> u8 {
        match self {
            SqlJsonBehavior::Error => 1,
            SqlJsonBehavior::Null => 2,
            SqlJsonBehavior::True => 3,
            SqlJsonBehavior::False => 4,
            SqlJsonBehavior::Unknown => 5,
            SqlJsonBehavior::EmptyArray => 6,
            SqlJsonBehavior::EmptyObject => 7,
            SqlJsonBehavior::Default(_) => 8,
        }
    }
}

/// [`Expr::SqlJsonQuery`] の中身。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlJsonQueryExpr {
    pub kind: SqlJsonQueryKind,
    /// 第 1 引数（context item）。
    pub context: Expr,
    /// 第 2 引数（path。束縛段が型なし文字列リテラル・`NULL` だけを受理する）。
    pub path: Expr,
    /// `PASSING <式> AS <名前>` の並び（名前は引用なし識別子として小文字へ畳み済み）。
    pub passing: Vec<(String, Expr)>,
    /// `RETURNING <型名>`（小文字・空白 1 個区切りに正規化した文字列。束縛段が受理形を検査する）。
    pub returning: Option<String>,
    /// `WITH [UNCONDITIONAL] [ARRAY] WRAPPER` が指定されたか（`WITHOUT` と省略は偽）。
    pub with_wrapper: bool,
    /// `KEEP QUOTES`（`Some(true)`）・`OMIT QUOTES`（`Some(false)`）・省略（`None`）。
    pub keep_quotes: Option<bool>,
    pub on_empty: Option<SqlJsonBehavior>,
    pub on_error: Option<SqlJsonBehavior>,
}

impl SqlJsonQueryExpr {
    /// 部分式（context・path・PASSING の値・DEFAULT 式）を出現順に返す。走査系の網羅 match が
    /// 部分式の取りこぼし（列参照・UDF 呼び出し・式ノード数）を起こさないよう共有する。
    pub fn children(&self) -> Vec<&Expr> {
        let mut v: Vec<&Expr> = vec![&self.context, &self.path];
        v.extend(self.passing.iter().map(|(_, e)| e));
        for b in [&self.on_empty, &self.on_error].into_iter().flatten() {
            if let SqlJsonBehavior::Default(e) = b {
                v.push(e);
            }
        }
        v
    }

    /// 全部分式を `f` で写した複製を返す（列名の書き換え等）。
    pub fn try_map_children<E>(
        &self,
        f: &mut dyn FnMut(&Expr) -> Result<Expr, E>,
    ) -> Result<SqlJsonQueryExpr, E> {
        let map_beh = |b: &Option<SqlJsonBehavior>,
                       f: &mut dyn FnMut(&Expr) -> Result<Expr, E>|
         -> Result<Option<SqlJsonBehavior>, E> {
            Ok(match b {
                Some(SqlJsonBehavior::Default(e)) => {
                    Some(SqlJsonBehavior::Default(Box::new(f(e)?)))
                }
                other => other.clone(),
            })
        };
        Ok(SqlJsonQueryExpr {
            kind: self.kind,
            context: f(&self.context)?,
            path: f(&self.path)?,
            passing: self
                .passing
                .iter()
                .map(|(n, e)| Ok((n.clone(), f(e)?)))
                .collect::<Result<_, E>>()?,
            returning: self.returning.clone(),
            with_wrapper: self.with_wrapper,
            keep_quotes: self.keep_quotes,
            on_empty: map_beh(&self.on_empty, f)?,
            on_error: map_beh(&self.on_error, f)?,
        })
    }
}

/// 括弧なし SQL 値関数の種別（[`Expr::ValueFunction`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueFunctionKind {
    CurrentTimestamp,
    CurrentDate,
    CurrentTime,
    LocalTimestamp,
    LocalTime,
    CurrentUser,
    SessionUser,
    User,
    CurrentRole,
    CurrentCatalog,
}

impl From<crate::sql::session_word::SessionWord> for ValueFunctionKind {
    fn from(word: crate::sql::session_word::SessionWord) -> Self {
        use crate::sql::session_word::SessionWord as W;
        match word {
            W::CurrentUser => Self::CurrentUser,
            W::SessionUser => Self::SessionUser,
            W::User => Self::User,
            W::CurrentRole => Self::CurrentRole,
            W::CurrentCatalog => Self::CurrentCatalog,
        }
    }
}

impl ValueFunctionKind {
    /// 予約語（大文字小文字不問）から種別を引く。
    pub fn from_keyword(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "current_timestamp" => Some(Self::CurrentTimestamp),
            "current_date" => Some(Self::CurrentDate),
            "current_time" => Some(Self::CurrentTime),
            "localtimestamp" => Some(Self::LocalTimestamp),
            "localtime" => Some(Self::LocalTime),
            _ => None,
        }
    }

    /// 小文字のキーワード表記（結果列名・CHECK／ビューの render 用。PostgreSQL の既定列名と同じ）。
    pub fn as_sql(self) -> &'static str {
        match self {
            Self::CurrentTimestamp => "current_timestamp",
            Self::CurrentDate => "current_date",
            Self::CurrentTime => "current_time",
            Self::LocalTimestamp => "localtimestamp",
            Self::LocalTime => "localtime",
            Self::CurrentUser => "current_user",
            Self::SessionUser => "session_user",
            Self::User => "user",
            Self::CurrentRole => "current_role",
            Self::CurrentCatalog => "current_catalog",
        }
    }

    /// 精度指定（`(p)`）を取りうる種別か（`CURRENT_DATE` は取らない）。
    pub fn accepts_precision(self) -> bool {
        !matches!(self, Self::CurrentDate) && !self.is_session_identity()
    }

    /// セッションの識別情報を返す種別か（時刻の値関数とは受理する文脈が異なる）。
    pub fn is_session_identity(self) -> bool {
        matches!(
            self,
            Self::CurrentUser
                | Self::SessionUser
                | Self::User
                | Self::CurrentRole
                | Self::CurrentCatalog
        )
    }

    /// `content_hash` 用の安定した 1 バイト識別子（変更禁止）。
    pub(crate) fn hash_tag(self) -> u8 {
        match self {
            Self::CurrentTimestamp => 1,
            Self::CurrentDate => 2,
            Self::CurrentTime => 3,
            Self::LocalTimestamp => 4,
            Self::LocalTime => 5,
            Self::CurrentUser => 6,
            Self::SessionUser => 7,
            Self::User => 8,
            Self::CurrentRole => 9,
            Self::CurrentCatalog => 10,
        }
    }
}

/// jsonb 演算子の種別（[`Expr::JsonAccess`]。パス取得・包含・存在）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonAccessOp {
    /// `->`（右辺はキーまたは添字。結果は jsonb）。
    Get,
    /// `->>`（右辺はキーまたは添字。結果は text）。
    GetText,
    /// `#>`（右辺は text[] リテラル。結果は jsonb）。
    Path,
    /// `#>>`（右辺は text[] リテラル。結果は text）。
    PathText,
    /// `@>`（両辺 jsonb。結果は bool。Issue #1598）。
    Contains,
    /// `<@`（両辺 jsonb。結果は bool。Issue #1598）。
    ContainedBy,
    /// `?`（右辺は text。結果は bool。Issue #1598）。
    Exists,
    /// `?|`（右辺は text[] リテラル。結果は bool。Issue #1598）。
    ExistsAny,
    /// `?&`（右辺は text[] リテラル。結果は bool。Issue #1598）。
    ExistsAll,
    /// `||`（連結・浅いマージ。結果は jsonb。Issue #2181）。
    Concat,
    /// `#-`（右辺は text[] リテラル。結果は jsonb。Issue #2181）。`jsonb - x` は
    /// 加減算の段の [`BinOp::Sub`] のまま構文段が生成し、束縛段が左辺の型で振り分ける。
    DeletePath,
    /// `@?`（右辺は jsonpath 文字列リテラル。結果は bool。`jsonb_path_exists(l, r, '{}', true)`
    /// と同値。Issue #2186）。
    PathExists,
    /// `@@`（右辺は jsonpath 文字列リテラル。結果は bool。`jsonb_path_match(l, r, '{}', true)`
    /// と同値。Issue #2186）。
    PathMatch,
    /// `&&`（配列の重なり。結果は bool。配列専用で、jsonb オペランドは `42883`。
    /// TABLE-35・Issue #1603）。
    Overlap,
}

impl JsonAccessOp {
    /// 演算子の SQL 表記（CHECK／ビューの render・エラーメッセージ用）。
    pub fn as_sql(self) -> &'static str {
        match self {
            JsonAccessOp::Get => "->",
            JsonAccessOp::GetText => "->>",
            JsonAccessOp::Path => "#>",
            JsonAccessOp::PathText => "#>>",
            JsonAccessOp::Contains => "@>",
            JsonAccessOp::ContainedBy => "<@",
            JsonAccessOp::Exists => "?",
            JsonAccessOp::ExistsAny => "?|",
            JsonAccessOp::ExistsAll => "?&",
            JsonAccessOp::Concat => "||",
            JsonAccessOp::DeletePath => "#-",
            JsonAccessOp::PathExists => "@?",
            JsonAccessOp::PathMatch => "@@",
            JsonAccessOp::Overlap => "&&",
        }
    }

    /// bool を返す演算子（包含・存在）かどうか。WHERE の裸の述語として受理できる
    /// （`allowlist::Parser::parse_expression_predicate`）。
    pub fn is_predicate(self) -> bool {
        matches!(
            self,
            JsonAccessOp::Contains
                | JsonAccessOp::ContainedBy
                | JsonAccessOp::Exists
                | JsonAccessOp::ExistsAny
                | JsonAccessOp::ExistsAll
                | JsonAccessOp::PathExists
                | JsonAccessOp::PathMatch
                | JsonAccessOp::Overlap
        )
    }
}

/// `GREATEST`／`LEAST` の向き（[`BoundExpr::MinMax`]。対象ビヘイビア: SQL-65 ポインタ。
/// Issue #1909）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MinMaxOp {
    Greatest,
    Least,
}

/// 束縛済み（列参照・関数呼び出しの解決、UDF 本体のインライン展開が完了した）式。
/// レジストリを参照せずに単独で評価できる（`eval` の入力）。
///
/// `PartialEq` は手動実装する（[`WasmCall`](BoundExpr::WasmCall) が保持する
/// `Arc<dyn WasmUdfBackend>` は `dyn` 型のため構造的な `derive(PartialEq)` を
/// 導出できない。バックエンドの同一性は `Arc::ptr_eq` で判定する）。
#[derive(Debug, Clone)]
pub enum BoundExpr {
    Number(f64),
    /// 文字列リテラル（束縛済み。Issue #919・SQL-26）。
    Text(String),
    /// nullable TEXT 列の参照（Issue #919・SQL-26）。`index` は `schema.columns`
    /// と同じ論理列インデックス（`ScalarRef` を返す既存の走査 API・
    /// `AggregateInput::TextColumn` 等と同じ添字系列）。評価時は呼び出し元が
    /// 渡す行スカラー値（`eval_with_scalars` の `row_scalars`）から解決する。
    /// マスク外参照（呼び出し元がこの列をデコード対象に含め忘れた場合）は
    /// 実 NULL と取り違えず `Internal` として fail-closed に拒否する
    /// （[`eval_with_scalars`] のドキュメント参照）。
    TextColumnRef {
        index: usize,
    },
    /// 疑似列 `id`（行 `id` を `f64` として扱う）。
    IdRef,
    /// 疑似列 `id` と整数 `value` の厳密比較（Issue #1352）。`IdRef` は行 `id` を
    /// `f64` へ写すため `2^53` 超で `22003` になるが、本ノードは `u64` の行 `id` を
    /// `i128` へ無損失拡大して整数のまま比較する（`id` は NULL にならないため結果は
    /// 常に `Bool`）。`sql::subquery` が生成する `WherePredicate::IdCompare` の束縛
    /// 結果としてのみ作られる。`op` は `Eq`／`Lt`／`Le`／`Gt`／`Ge` のみ。
    IdCompare {
        op: BinOp,
        value: i128,
    },
    /// 相関 `EXISTS` の外側の行ごとの判定（Issue #1842・SQL-61 ポインタ）。`sql::subquery` が生成する
    /// `WherePredicate::CorrelatedExists` の束縛結果としてのみ作られる。内側は 1 回だけ実体化済みの
    /// プローブ（`sql::join::semi`）で、外側の行スカラーと `id` から常に `Bool` を返す。
    /// `NOT EXISTS`（Issue #1843）の否定はプローブ内で適用済み。
    CorrelatedExists(crate::sql::join::semi::CorrelatedProbeRef),
    /// 式の内側へ埋め込む相関スカラーサブクエリの値（Issue #1848・SQL-61 ポインタ）。`sql::subquery` が
    /// 内側を 1 回だけ実行して作る値プローブを葉として運び、外側の行スカラーと `id` から値
    /// （該当なしは NULL、2 件以上は `21000`）を返す。束縛段が予約内部名の識別子からのみ作る。
    CorrelatedScalar(crate::sql::correlated_scalar::CorrelatedScalarRef),
    /// テーブルの `VECTOR` 列参照（1 テーブルにつき高々 1 本、TABLE-1。
    /// `catalog::encode_schema` が内部で呼ぶ `validate_schema` により
    /// `CREATE TABLE`・`ALTER TABLE ADD COLUMN` の双方で fail-closed に強制される
    /// ため列インデックスを保持する必要はないが、束縛側（`bind_expr_in`）でも
    /// 参照先がスキーマ中最初の VECTOR 列と一致することを重ねて検査し、
    /// この不変条件が崩れた場合に誤った列の値で黙って評価しないようにする）。
    VectorRef,
    /// 距離式 `<VECTOR 列> <距離演算子> <ベクトルリテラル>`（SQL-74 (1)・Issue #2036）。
    /// 評価は行の embedding とクエリの距離を float8 相当の `Scalar` で返す（embedding が空
    /// ＝ VECTOR 列が NULL の行は NULL）。embedding を参照するので [`references_embedding`] は真。
    ///
    /// 変更履歴: 公開 enum への variant 追加（外部の網羅 match への破壊的変更。#2035 の `Expr` と同様）。
    VectorDistance {
        kind: crate::sql::lexer::DistanceKind,
        query: std::sync::Arc<[f32]>,
    },
    /// 距離式 `<INT8VEC 列> <距離演算子> <整数ベクトルリテラル>`（TABLE-49 (1)(4)・Issue #2953）。
    /// 行の INT8VEC 値（`index` 列の行スカラー）とクエリの距離を、整数のまま厳密に計算する
    /// `kernel::int8_*` で求めて float8 相当の `Scalar` で返す（列が NULL の行は NULL）。
    /// VECTOR 用の [`BoundExpr::VectorDistance`] と違い embedding を参照しない
    /// （[`references_embedding`] は偽）。代わりに列 `index` を行スカラービューから読むので、
    /// 走査段が当該列をデコードするよう [`mark_referenced_scalar_columns`] が `index` を報告する。
    /// `kind` は `L1` を取らない（束縛段が `0A000` で拒否する。int8 の L1 カーネルは無い）。
    ///
    /// 変更履歴: 公開 enum への variant 追加（外部の網羅 match への破壊的変更。#2036 の
    /// [`BoundExpr::VectorDistance`] と同様）。
    Int8VecDistance {
        kind: crate::sql::lexer::DistanceKind,
        index: usize,
        query: std::sync::Arc<[i8]>,
    },
    /// ベクトルリテラル（距離関数の引数。SQL-72 (1)・Issue #2011）。評価結果は `ExprValue::Vector`。
    /// 行の embedding を参照しない。
    ///
    /// 変更履歴: 公開 enum への variant 追加（外部の網羅 match への破壊的変更）。
    VectorLiteral(std::sync::Arc<[f32]>),
    /// nullable `HALFVEC` 列の参照（Issue #2015・TABLE-46）。距離関数の引数の位置でだけ
    /// （[`bind_vector_distance_fn`] が識別子を直接見たときに）生成する。評価は行スカラーの f16 を
    /// f32 へ広げた `ExprValue::Vector`（NULL は `Null`）。`VectorRef`（embedding スロットを読む契約）
    /// とは別物で、汎用の列参照の腕は HALFVEC を従来どおり拒否する。
    ///
    /// 変更履歴: 公開 enum への variant 追加（外部の網羅 match への破壊的変更）。
    HalfVecColumnRef {
        index: usize,
    },
    /// nullable `BIT(n)` 列の参照（Issue #2970・TABLE-48）。`hamming_distance`／`jaccard_distance`
    /// （と `<~>`／`<%>`）の引数の位置でだけ（[`bind_bit_distance_fn`] が識別子を直接見たときに）
    /// 生成する。評価は行スカラーの bit 列を所有形へ複製した `ExprValue::Bit`（NULL は `Null`）。
    /// 汎用の列参照の腕は BIT 列を従来どおり拒否する。
    ///
    /// 変更履歴: 公開 enum への variant 追加（外部の網羅 match への破壊的変更）。
    BitColumnRef {
        index: usize,
    },
    /// bit 文字列リテラル（Issue #2970・TABLE-48）。bit 距離関数の引数の位置でだけ生成し、
    /// 長さは任意（もう一方の被演算子との長さ照合は束縛時または評価時に `22000`）。
    ///
    /// 変更履歴: 公開 enum への variant 追加（外部の網羅 match への破壊的変更）。
    BitLiteral(crate::bit_string::BitString),
    /// 距離式 `<HALFVEC 列> <距離演算子> <ベクトルリテラル>`（Issue #2015・TABLE-46。SQL-74 のポインタ）。
    /// `query` は束縛時に f16 へ丸めた値（pgvector と同じく問い合わせ側も halfvec に解決される）。
    /// 評価は行の f16 を f32 へ広げて [`crate::sql::vector_distance::distance`] で求める（NULL は NULL）。
    ///
    /// 変更履歴: 公開 enum への variant 追加（外部の網羅 match への破壊的変更）。
    HalfVecDistance {
        kind: crate::sql::lexer::DistanceKind,
        index: usize,
        query: std::sync::Arc<[f32]>,
    },
    Builtin {
        f: BuiltinFn,
        args: Vec<BoundExpr>,
    },
    Binary {
        op: BinOp,
        lhs: Box<BoundExpr>,
        rhs: Box<BoundExpr>,
    },
    /// WASM UDF 呼び出し（TASK-149、対象ビヘイビア: EXT-5）。ABI は
    /// `crate::wasm_udf` が固定する `(Vector, Scalar) -> Scalar` の 1 種類のみ
    /// （`args` は常に長さ 2）。`registry` を実行時に参照しないという `BoundExpr`
    /// の設計を維持するため、束縛済みバックエンドを `Arc` で直接保持する。
    WasmCall {
        name: String,
        backend: Arc<dyn WasmUdfBackend>,
        args: Vec<BoundExpr>,
    },
    /// `NULL`（対象ビヘイビア: SQL-26。Issue #921）。[`Expr::Null`] の束縛結果。
    /// [`bind_case`]・[`bind_coalesce`]・[`bind_nullif`] の 3 箇所からのみ生成される。
    Null,
    /// 検索形 `CASE`（対象ビヘイビア: SQL-26）。`else_result` は構文上の `ELSE` 省略時
    /// にも [`BoundExpr::Null`] を補って正規化済みのため常に存在する
    /// （[`bind_case`] 参照）。
    Case {
        whens: Vec<(BoundExpr, BoundExpr)>,
        else_result: Box<BoundExpr>,
    },
    /// `COALESCE`（対象ビヘイビア: SQL-26）。
    Coalesce(Vec<BoundExpr>),
    /// `GREATEST`／`LEAST`（対象ビヘイビア: SQL-65 ポインタ。Issue #1909）。引数は
    /// [`bind_min_max`] が統一した型へそろえてあり、NULL は評価時に無視する
    /// （全引数 NULL なら NULL）。
    MinMax {
        op: MinMaxOp,
        args: Vec<BoundExpr>,
    },
    /// `NULLIF`（対象ビヘイビア: SQL-26）。両辺は常に `Scalar` 型（[`bind_nullif`]
    /// が検査済み）。
    NullIf {
        lhs: Box<BoundExpr>,
        rhs: Box<BoundExpr>,
    },
    /// `IS [NOT] DISTINCT FROM`（対象ビヘイビア: SQL-54。Issue #1783）。束縛段は
    /// `=` と同じ束縛（[`bind_expr_any`] へ `Binary{Eq}` を通す）が `BinOp::Eq` を
    /// 返した場合だけ、その両辺を本ノードへ載せ替える。評価は NULL 判定を先に行う
    /// ため結果は常に `Bool`。スカラー索引・宣言的レーンの対象外（常に残余述語）。
    IsDistinctFrom {
        negated: bool,
        lhs: Box<BoundExpr>,
        rhs: Box<BoundExpr>,
    },
    /// `~`／`~*`／`!~`／`!~*`（対象ビヘイビア: SQL-55。Issue #1787）。束縛段
    /// （[`bind_regex_match`]）が左辺を TEXT 型として検査し、パターンを束縛時に 1 回だけ
    /// コンパイルして保持する（行ごとの再コンパイルはしない）。パターンが NULL のときは
    /// `pattern`／`compiled` とも `None` で、評価結果は常に NULL。左辺 NULL も否定の有無に
    /// 関わらず NULL（三値論理）。スカラー索引・宣言的レーンの対象外（常に残余述語）。
    /// 変更履歴: 本 variant の追加は `BoundExpr` の網羅的 match を持つ外部コードへの破壊的変更。
    RegexMatch {
        negated: bool,
        case_insensitive: bool,
        lhs: Box<BoundExpr>,
        pattern: Option<String>,
        compiled: Option<crate::regex_match::CompiledRegex>,
    },
    /// 式左辺の `<lhs> [NOT] LIKE|ILIKE '<pattern>'`（対象ビヘイビア: SQL-54 (3)。Issue #1782）。
    /// 束縛段（[`bind_like_predicate`]）が `lhs` を TEXT 型として検査し、パターンを
    /// [`crate::declarative_filter::LikePattern`] へコンパイル済みで保持する（`ILIKE` の畳み込みは
    /// パターン側の `fold_ascii` が持つため別フィールドは無い）。左辺が NULL の行は否定の
    /// 有無に関わらず `NULL`（三値論理。WHERE は真の行だけ通すので `NOT LIKE` でも除外される）。
    /// スカラー索引・宣言的レーンの対象外（常に残余述語で全行評価。SQL-54 (5)）。
    /// 変更履歴: 本 variant の追加は `BoundExpr` の網羅的 match を持つ外部コードへの破壊的変更。
    Like {
        lhs: Box<BoundExpr>,
        pattern: crate::declarative_filter::LikePattern,
        negated: bool,
    },
    /// `DATE` 定数（対象ビヘイビア: SQL-26。Issue #920）。内部表現は
    /// 1970-01-01 起点の日数（`crate::datetime` 参照）。
    Date(i32),
    /// `TIMESTAMP` 定数（マイクロ秒。[`BoundExpr::Date`] 参照）。
    Timestamp(i64),
    /// `TIME` 定数（0 時起点のマイクロ秒。Issue #1570）。
    Time(i64),
    /// `TIMESTAMPTZ` 定数（UTC の 1970-01-01 起点マイクロ秒。Issue #1576）。
    TimestampTz(i64),
    /// `INTERVAL` 定数（Issue #1581・TABLE-34）。
    Interval(crate::datetime::Interval),
    /// nullable `INTERVAL` 列の参照（[`BoundExpr::DateColumnRef`] 参照。Issue #1581）。
    IntervalColumnRef {
        index: usize,
    },
    /// nullable `DATE` 列の参照。`index` は `TextColumnRef` と同じ論理列
    /// インデックス系列（`schema.columns` 添字）。値は行スカラー値
    /// （[`eval_with_scalars`] の `row_scalars`）から解決する。
    DateColumnRef {
        index: usize,
    },
    /// nullable `TIMESTAMP` 列の参照（[`BoundExpr::DateColumnRef`] 参照）。
    TimestampColumnRef {
        index: usize,
    },
    /// nullable `TIME` 列の参照（[`BoundExpr::DateColumnRef`] 参照。Issue #1570）。
    TimeColumnRef {
        index: usize,
    },
    /// nullable `TIMESTAMPTZ` 列の参照（[`BoundExpr::DateColumnRef`] 参照。Issue #1576）。
    TimestampTzColumnRef {
        index: usize,
    },
    /// nullable な数値列（INTEGER/BIGINT/REAL/DOUBLE）の参照（Issue #1075・
    /// TABLE-16 ポインタ）。`index` は `TextColumnRef` と同じ論理列インデックス
    /// 系列（`schema.columns` 添字）。`WHERE`／投影／`CHECK` の
    /// 式束縛（Issue #1183・SQL-24・SQL-26）で共通に生成される。値の変換規則は `numeric_scalar_from_ref` 参照。
    ColumnRef {
        index: usize,
    },
    /// nullable `jsonb` 列の参照（Issue #1596・TABLE-25）。パス演算子の左辺・比較・
    /// ORDER BY（Issue #1597）で生成され、jsonb を受け付けない位置へ流れた参照は
    /// `reject_json_operand` が `0A000` で拒否する。`index` は `TextColumnRef` と同じ論理列
    /// インデックス系列。マスク外参照は実 NULL と取り違えず `Internal` で拒否する。
    JsonbColumnRef {
        index: usize,
    },
    /// nullable `json`（原文保存）列の参照（Issue #2180・TABLE-25）。値は
    /// [`ExprValue::JsonText`]（格納テキストの借用。空白・キー順・重複キーを保持）で、
    /// 消費できるのはパス演算子の左辺・`json_*` 関数の引数・投影だけ（それ以外は
    /// `reject_json_operand`／比較系の `42883` で拒否する）。
    JsonColumnRef {
        index: usize,
    },
    /// `NUMERIC` 定数（Issue #1591・SQL-47）。`CAST` の被演算子になる小数リテラルを f64 へ
    /// 落とさず正確に運ぶ。
    Numeric(crate::numeric::Decimal),
    /// nullable `NUMERIC` 列の参照（Issue #1591・SQL-47）。`CAST` の被演算子の位置でだけ
    /// 生成する（それ以外の位置は従来どおり束縛段が拒否する）。
    DecimalColumnRef {
        index: usize,
    },
    /// nullable `BOOLEAN` 列の参照（Issue #1591・SQL-47）。`CAST` の被演算子の位置でだけ生成する。
    BoolColumnRef {
        index: usize,
    },
    /// nullable `UUID` 列の参照（Issue #1592・SQL-47）。`CAST` の被演算子の位置でだけ生成する。
    UuidColumnRef {
        index: usize,
    },
    /// nullable `BYTEA` 列の参照（Issue #1592・SQL-47）。`CAST` の被演算子の位置でだけ生成する。
    ByteaColumnRef {
        index: usize,
    },
    /// nullable 配列列の参照（Issue #1592・SQL-47）。`CAST` の被演算子の位置でだけ生成する。
    ArrayColumnRef {
        index: usize,
    },
    /// 配列コンストラクタ `ARRAY[...]`（TABLE-35・Issue #1602。束縛・評価は `sql::array_expr`）。
    /// 各要素は統一後の要素型 `elem` へ変換済みの束縛式で、評価は要素値を `elem` の配列へ詰める。
    ArrayConstructor {
        elem: crate::catalog::ArrayElemType,
        items: Vec<BoundExpr>,
    },
    /// 配列の添字 `base[index]`（1 始まり。範囲外・NULL は NULL。`index` は int4 へ変換済み）。
    /// `elem` は基底配列の要素型。
    ArrayIndex {
        elem: crate::catalog::ArrayElemType,
        base: Box<BoundExpr>,
        index: Box<BoundExpr>,
    },
    /// 配列のスライス `base[lo:hi]`（境界は int4 へ変換済み。省略は `None`。結果は同じ要素型の配列）。
    ArraySlice {
        elem: crate::catalog::ArrayElemType,
        base: Box<BoundExpr>,
        lo: Option<Box<BoundExpr>>,
        hi: Option<Box<BoundExpr>>,
    },
    /// 配列どうしの比較（`=` `<>` `<` `<=` `>` `>=`。TABLE-35・Issue #1603。束縛・評価は
    /// `sql::array_ops`）。両辺は同じ要素型 `elem` の配列。結果は bool（配列が NULL なら NULL）。
    ArrayCompare {
        op: ArrayCmpOp,
        elem: crate::catalog::ArrayElemType,
        lhs: Box<BoundExpr>,
        rhs: Box<BoundExpr>,
    },
    /// 配列の包含・被包含・重なり（`@>` `<@` `&&`。TABLE-35・Issue #1603）。結果は bool。
    ArrayContainment {
        op: ArrayContainOp,
        elem: crate::catalog::ArrayElemType,
        lhs: Box<BoundExpr>,
        rhs: Box<BoundExpr>,
    },
    /// 量化比較 `lhs op ANY|ALL (array)`（TABLE-35・Issue #1603）。`lhs` は要素型 `elem` と
    /// 比較できる型へ束縛済み。`all` が真なら ALL、偽なら ANY。
    ArrayQuantified {
        op: QuantifiedOp,
        all: bool,
        elem: crate::catalog::ArrayElemType,
        lhs: Box<BoundExpr>,
        array: Box<BoundExpr>,
    },
    /// `json_*` 関数・`to_json`・`json_build_*` の束縛結果（Issue #2180。束縛・評価は
    /// `sql::json_fn`）。
    JsonTextFn(Box<crate::sql::json_fn::BoundJsonFn>),
    /// 配列関数（`array_length`／`array_upper`／`cardinality`／`array_append`／`array_prepend`／`array_cat`／
    /// `array_position`／`array_remove`／`array_to_string`）の束縛結果（TABLE-35・Issue #1604。
    /// 束縛・評価は `sql::array_fn`）。
    ArrayFn(Box<crate::sql::array_fn::BoundArrayFn>),
    /// `jsonb_path_*` の束縛結果（Issue #2185・TABLE-25。束縛・評価は `sql::jsonpath_fn`）。
    /// 解析済みの jsonpath を保持するため `JsonFn { f, args }` とは別 variant にしている。
    JsonPathFn(Box<crate::sql::jsonpath_fn::BoundJsonPathFn>),
    /// jsonb として解釈済みの文字列リテラル（Issue #1597・TABLE-25）。jsonb 式と比較される
    /// 型なし文字列リテラル（PostgreSQL の unknown 型）を [`bind_jsonb_literal`] が
    /// 解析・正規化した結果で、正規化済み JSON テキストを保持する。
    JsonbLiteral(String),
    /// パス取得演算子の束縛結果（Issue #1596・TABLE-25）。`lhs` は jsonb を返す式
    /// （[`BoundExpr::JsonbColumnRef`] または入れ子の `JsonAccess`）。右辺の種別
    /// （キー／添字／パス）は束縛時に確定している。`as_text` が真なら `->>`／`#>>`。
    JsonAccess {
        lhs: Box<BoundExpr>,
        rhs: JsonAccessRhs,
        as_text: bool,
    },
    /// jsonb の包含・存在演算子の束縛結果（Issue #1598・TABLE-25）。結果は bool
    /// （[`ExprType::Bool`]）。`lhs` は jsonb を返す式。`<@` は評価時に左右を入れ替えて
    /// `@>` として判定する。左右いずれかが SQL の NULL なら結果も NULL（strict）。
    JsonPredicate {
        op: JsonPredicateOp,
        lhs: Box<BoundExpr>,
        rhs: JsonPredicateRhs,
    },
    /// jsonb の連結・削除演算子の束縛結果（Issue #2181・TABLE-25）。結果は jsonb
    /// （[`ExprType::Json`]）。左右いずれかが SQL の NULL なら結果も NULL（strict）。
    JsonModify {
        op: JsonModifyOp,
        lhs: Box<BoundExpr>,
        rhs: JsonModifyRhs,
    },
    /// jsonb 関数（`jsonb_typeof`・`jsonb_array_length`・`jsonb_extract_path(_text)`・
    /// `jsonb_build_object`・`jsonb_build_array`・`to_jsonb`。Issue #1599・TABLE-25）の束縛結果。
    /// 引数は多相・可変長・jsonb 値を取るため [`BuiltinFn`] では表せず専用 variant とする。
    /// 引数の型規則は束縛時（[`bind_json_fn`]）に確定済みで、評価（`eval_json_fn`）は値を
    /// 順に評価して関数ごとの NULL 規則に従う。
    JsonFn {
        f: JsonFnKind,
        args: Vec<BoundExpr>,
    },
}

/// [`BoundExpr::JsonModify`] の演算子（Issue #2181）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonModifyOp {
    /// `||`
    Concat,
    /// `jsonb - text`
    DeleteKey,
    /// `jsonb - integer`
    DeleteIndex,
    /// `#-`
    DeletePath,
}

/// [`BoundExpr::JsonModify`] の右辺（束縛時に種別を確定済み）。
#[derive(Debug, Clone, PartialEq)]
pub enum JsonModifyRhs {
    /// `||` の jsonb 式。
    Jsonb(Box<BoundExpr>),
    /// `- text` のキー（text を返す式）。
    Key(Box<BoundExpr>),
    /// `- integer` の添字（int4 を返す式）。
    Index(Box<BoundExpr>),
    /// `#-` のパス（束縛時に解析済み。NULL 要素は束縛段で拒否済みのため持たない）。
    Path(Vec<String>),
}

impl JsonModifyRhs {
    /// 右辺が評価する式（`Path` は式を持たない）。列参照・ノード数の走査用。
    fn expr(&self) -> Option<&BoundExpr> {
        match self {
            JsonModifyRhs::Jsonb(e) | JsonModifyRhs::Key(e) | JsonModifyRhs::Index(e) => Some(e),
            JsonModifyRhs::Path(_) => None,
        }
    }
}

/// [`BoundExpr::JsonFn`] の関数種別（Issue #1599）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonFnKind {
    /// `jsonb_typeof(jsonb) -> text`
    Typeof,
    /// `jsonb_array_length(jsonb) -> int4`
    ArrayLength,
    /// `jsonb_extract_path(jsonb, text...) -> jsonb`
    ExtractPath,
    /// `jsonb_extract_path_text(jsonb, text...) -> text`
    ExtractPathText,
    /// `jsonb_build_object(any...) -> jsonb`
    BuildObject,
    /// `jsonb_build_array(any...) -> jsonb`
    BuildArray,
    /// `to_jsonb(anyelement) -> jsonb`
    ToJsonb,
}

/// [`BoundExpr::JsonPredicate`] の演算子（Issue #1598）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonPredicateOp {
    /// `@>`
    Contains,
    /// `<@`
    ContainedBy,
    /// `?`
    Exists,
    /// `?|`
    ExistsAny,
    /// `?&`
    ExistsAll,
}

/// [`BoundExpr::JsonPredicate`] の右辺（束縛時に種別を確定済み）。
#[derive(Debug, Clone, PartialEq)]
pub enum JsonPredicateRhs {
    /// `@>`／`<@` の jsonb 式。
    Jsonb(Box<BoundExpr>),
    /// `?` のキー（text を返す式）。
    Key(Box<BoundExpr>),
    /// `?|`／`?&` のキー集合（束縛時に解析済みの text[] リテラル。`None` は NULL 要素）。
    Keys(Vec<Option<String>>),
}

impl JsonPredicateRhs {
    /// 右辺が評価する式（`Keys` は式を持たない）。列参照・ノード数の走査用。
    fn expr(&self) -> Option<&BoundExpr> {
        match self {
            JsonPredicateRhs::Jsonb(e) | JsonPredicateRhs::Key(e) => Some(e),
            JsonPredicateRhs::Keys(_) => None,
        }
    }
}

/// [`BoundExpr::JsonAccess`] の右辺（束縛時に種別を確定済み）。
#[derive(Debug, Clone, PartialEq)]
pub enum JsonAccessRhs {
    /// `->`／`->>` のキー（text を返す式）。
    Key(Box<BoundExpr>),
    /// `->`／`->>` の添字（int4 を返す式。負値は末尾から数える）。
    Index(Box<BoundExpr>),
    /// `#>`／`#>>` のパス（束縛時に解析・検証済みの text[] リテラル。`None` は NULL 要素）。
    Path(Vec<Option<String>>),
}

impl PartialEq for BoundExpr {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (BoundExpr::Number(a), BoundExpr::Number(b)) => a == b,
            (BoundExpr::Text(a), BoundExpr::Text(b)) => a == b,
            (BoundExpr::TextColumnRef { index: a }, BoundExpr::TextColumnRef { index: b }) => {
                a == b
            }
            (BoundExpr::Date(a), BoundExpr::Date(b)) => a == b,
            (BoundExpr::Timestamp(a), BoundExpr::Timestamp(b)) => a == b,
            (BoundExpr::Time(a), BoundExpr::Time(b)) => a == b,
            (BoundExpr::TimestampTz(a), BoundExpr::TimestampTz(b)) => a == b,
            (
                BoundExpr::TimestampTzColumnRef { index: a },
                BoundExpr::TimestampTzColumnRef { index: b },
            ) => a == b,
            (BoundExpr::Interval(a), BoundExpr::Interval(b)) => a == b,
            (
                BoundExpr::IntervalColumnRef { index: a },
                BoundExpr::IntervalColumnRef { index: b },
            ) => a == b,
            (BoundExpr::TimeColumnRef { index: a }, BoundExpr::TimeColumnRef { index: b }) => {
                a == b
            }
            (BoundExpr::DateColumnRef { index: a }, BoundExpr::DateColumnRef { index: b }) => {
                a == b
            }
            (
                BoundExpr::TimestampColumnRef { index: a },
                BoundExpr::TimestampColumnRef { index: b },
            ) => a == b,
            (BoundExpr::ColumnRef { index: a }, BoundExpr::ColumnRef { index: b }) => a == b,
            (BoundExpr::JsonbColumnRef { index: a }, BoundExpr::JsonbColumnRef { index: b }) => {
                a == b
            }
            (BoundExpr::JsonColumnRef { index: a }, BoundExpr::JsonColumnRef { index: b }) => {
                a == b
            }
            (BoundExpr::Numeric(a), BoundExpr::Numeric(b)) => a == b,
            (
                BoundExpr::DecimalColumnRef { index: a },
                BoundExpr::DecimalColumnRef { index: b },
            ) => a == b,
            (BoundExpr::BoolColumnRef { index: a }, BoundExpr::BoolColumnRef { index: b }) => {
                a == b
            }
            (BoundExpr::UuidColumnRef { index: a }, BoundExpr::UuidColumnRef { index: b }) => {
                a == b
            }
            (BoundExpr::ByteaColumnRef { index: a }, BoundExpr::ByteaColumnRef { index: b }) => {
                a == b
            }
            (BoundExpr::ArrayColumnRef { index: a }, BoundExpr::ArrayColumnRef { index: b }) => {
                a == b
            }
            (
                BoundExpr::ArrayConstructor {
                    elem: ea,
                    items: ia,
                },
                BoundExpr::ArrayConstructor {
                    elem: eb,
                    items: ib,
                },
            ) => ea == eb && ia == ib,
            (
                BoundExpr::ArrayIndex {
                    elem: ea,
                    base: ba,
                    index: xa,
                },
                BoundExpr::ArrayIndex {
                    elem: eb,
                    base: bb,
                    index: xb,
                },
            ) => ea == eb && ba == bb && xa == xb,
            (
                BoundExpr::ArraySlice {
                    elem: ea,
                    base: ba,
                    lo: la,
                    hi: ha,
                },
                BoundExpr::ArraySlice {
                    elem: eb,
                    base: bb,
                    lo: lb,
                    hi: hb,
                },
            ) => ea == eb && ba == bb && la == lb && ha == hb,
            (
                BoundExpr::ArrayCompare {
                    op: oa,
                    elem: ea,
                    lhs: la,
                    rhs: ra,
                },
                BoundExpr::ArrayCompare {
                    op: ob,
                    elem: eb,
                    lhs: lb,
                    rhs: rb,
                },
            ) => oa == ob && ea == eb && la == lb && ra == rb,
            (
                BoundExpr::ArrayContainment {
                    op: oa,
                    elem: ea,
                    lhs: la,
                    rhs: ra,
                },
                BoundExpr::ArrayContainment {
                    op: ob,
                    elem: eb,
                    lhs: lb,
                    rhs: rb,
                },
            ) => oa == ob && ea == eb && la == lb && ra == rb,
            (
                BoundExpr::ArrayQuantified {
                    op: oa,
                    all: aa,
                    elem: ea,
                    lhs: la,
                    array: ya,
                },
                BoundExpr::ArrayQuantified {
                    op: ob,
                    all: ab,
                    elem: eb,
                    lhs: lb,
                    array: yb,
                },
            ) => oa == ob && aa == ab && ea == eb && la == lb && ya == yb,
            (BoundExpr::JsonTextFn(a), BoundExpr::JsonTextFn(b)) => a == b,
            (BoundExpr::ArrayFn(a), BoundExpr::ArrayFn(b)) => a == b,
            (BoundExpr::JsonPathFn(a), BoundExpr::JsonPathFn(b)) => a == b,
            (
                BoundExpr::JsonAccess {
                    lhs: la,
                    rhs: ra,
                    as_text: ta,
                },
                BoundExpr::JsonAccess {
                    lhs: lb,
                    rhs: rb,
                    as_text: tb,
                },
            ) => la == lb && ra == rb && ta == tb,
            (
                BoundExpr::JsonPredicate {
                    op: oa,
                    lhs: la,
                    rhs: ra,
                },
                BoundExpr::JsonPredicate {
                    op: ob,
                    lhs: lb,
                    rhs: rb,
                },
            ) => oa == ob && la == lb && ra == rb,
            (
                BoundExpr::JsonModify {
                    op: oa,
                    lhs: la,
                    rhs: ra,
                },
                BoundExpr::JsonModify {
                    op: ob,
                    lhs: lb,
                    rhs: rb,
                },
            ) => oa == ob && la == lb && ra == rb,
            (BoundExpr::JsonbLiteral(a), BoundExpr::JsonbLiteral(b)) => a == b,
            (BoundExpr::JsonFn { f: fa, args: aa }, BoundExpr::JsonFn { f: fb, args: ab }) => {
                fa == fb && aa == ab
            }
            (BoundExpr::IdRef, BoundExpr::IdRef) => true,
            (
                BoundExpr::IdCompare { op: oa, value: va },
                BoundExpr::IdCompare { op: ob, value: vb },
            ) => oa == ob && va == vb,
            (BoundExpr::CorrelatedExists(a), BoundExpr::CorrelatedExists(b)) => a == b,
            (BoundExpr::CorrelatedScalar(a), BoundExpr::CorrelatedScalar(b)) => a == b,
            (BoundExpr::VectorRef, BoundExpr::VectorRef) => true,
            (BoundExpr::VectorLiteral(a), BoundExpr::VectorLiteral(b)) => {
                a.len() == b.len()
                    && a.iter()
                        .zip(b.iter())
                        .all(|(x, y)| x.to_bits() == y.to_bits())
            }
            (
                BoundExpr::VectorDistance {
                    kind: ka,
                    query: qa,
                },
                BoundExpr::VectorDistance {
                    kind: kb,
                    query: qb,
                },
            ) => {
                ka == kb
                    && qa.len() == qb.len()
                    && qa
                        .iter()
                        .zip(qb.iter())
                        .all(|(a, b)| a.to_bits() == b.to_bits())
            }
            (
                BoundExpr::Int8VecDistance {
                    kind: ka,
                    index: ia,
                    query: qa,
                },
                BoundExpr::Int8VecDistance {
                    kind: kb,
                    index: ib,
                    query: qb,
                },
            ) => ka == kb && ia == ib && qa == qb,
            (
                BoundExpr::HalfVecColumnRef { index: a },
                BoundExpr::HalfVecColumnRef { index: b },
            ) => a == b,
            (
                BoundExpr::HalfVecDistance {
                    kind: ka,
                    index: ia,
                    query: qa,
                },
                BoundExpr::HalfVecDistance {
                    kind: kb,
                    index: ib,
                    query: qb,
                },
            ) => {
                ka == kb
                    && ia == ib
                    && qa.len() == qb.len()
                    && qa
                        .iter()
                        .zip(qb.iter())
                        .all(|(a, b)| a.to_bits() == b.to_bits())
            }
            (BoundExpr::BitColumnRef { index: a }, BoundExpr::BitColumnRef { index: b }) => a == b,
            (BoundExpr::BitLiteral(a), BoundExpr::BitLiteral(b)) => a == b,
            (BoundExpr::Null, BoundExpr::Null) => true,
            (BoundExpr::Builtin { f: fa, args: aa }, BoundExpr::Builtin { f: fb, args: ab }) => {
                fa == fb && aa == ab
            }
            (
                BoundExpr::Binary {
                    op: opa,
                    lhs: la,
                    rhs: ra,
                },
                BoundExpr::Binary {
                    op: opb,
                    lhs: lb,
                    rhs: rb,
                },
            ) => opa == opb && la == lb && ra == rb,
            (
                BoundExpr::Case {
                    whens: wa,
                    else_result: ea,
                },
                BoundExpr::Case {
                    whens: wb,
                    else_result: eb,
                },
            ) => wa == wb && ea == eb,
            (BoundExpr::Coalesce(a), BoundExpr::Coalesce(b)) => a == b,
            (BoundExpr::MinMax { op: oa, args: a }, BoundExpr::MinMax { op: ob, args: b }) => {
                oa == ob && a == b
            }
            (BoundExpr::NullIf { lhs: la, rhs: ra }, BoundExpr::NullIf { lhs: lb, rhs: rb }) => {
                la == lb && ra == rb
            }
            (
                BoundExpr::IsDistinctFrom {
                    negated: na,
                    lhs: la,
                    rhs: ra,
                },
                BoundExpr::IsDistinctFrom {
                    negated: nb,
                    lhs: lb,
                    rhs: rb,
                },
            ) => na == nb && la == lb && ra == rb,
            // `CompiledRegex` は比較できないため、コンパイル元の `pattern`・大小指定で比べる
            // （同じ入力から常に同じコンパイル結果になる）。
            (
                BoundExpr::RegexMatch {
                    negated: na,
                    case_insensitive: ca,
                    lhs: la,
                    pattern: pa,
                    ..
                },
                BoundExpr::RegexMatch {
                    negated: nb,
                    case_insensitive: cb,
                    lhs: lb,
                    pattern: pb,
                    ..
                },
            ) => na == nb && ca == cb && la == lb && pa == pb,
            (
                BoundExpr::Like {
                    lhs: la,
                    pattern: pa,
                    negated: na,
                },
                BoundExpr::Like {
                    lhs: lb,
                    pattern: pb,
                    negated: nb,
                },
            ) => na == nb && la == lb && pa == pb,
            (
                BoundExpr::WasmCall {
                    name: na,
                    backend: ba,
                    args: aa,
                },
                BoundExpr::WasmCall {
                    name: nb,
                    backend: bb,
                    args: ab,
                },
            ) => na == nb && Arc::ptr_eq(ba, bb) && aa == ab,
            _ => false,
        }
    }
}

/// 束縛済み式の静的型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExprType {
    Scalar,
    Vector,
    Bool,
    /// TEXT 値（Issue #919・SQL-26）。
    Text,
    /// `DATE` 値（対象ビヘイビア: SQL-26。Issue #920）。
    Date,
    /// `TIMESTAMP` 値（[`ExprType::Date`] 参照）。
    Timestamp,
    /// `TIME` 値（0 時起点のマイクロ秒。Issue #1570）。
    Time,
    /// `TIMESTAMPTZ` 値（UTC のマイクロ秒。比較・並べ替えは時点で行う。Issue #1576）。
    TimestampTz,
    /// `INTERVAL` 値（月・日・マイクロ秒の三要素。Issue #1581・TABLE-34）。
    Interval,
    /// jsonb 値（Issue #1596・TABLE-25）。消費できるのは投影・比較・ORDER BY・JSON 演算子の
    /// オペランド・jsonb 関数（Issue #1599）の引数だけで、算術・集計・関数引数・`CASE` 等・代入は `0A000` で拒否する（Issue #1597）。
    Json,
    /// `json`（原文保存）値（Issue #2180・TABLE-25）。値は入力の部分テキストをそのまま
    /// 保持する。比較・並べ替え・グループ化には演算子が無い（`42883`）。算術・集計・
    /// `CASE` 等・代入は `0A000` で拒否する。
    JsonText,
    /// `NUMERIC` 値（Issue #1591・SQL-47）。`CAST(.. AS numeric[(p,s)])` の結果と、`CAST` の
    /// 被演算子としての NUMERIC 列だけが生成する。消費できるのは投影と `CAST` の被演算子だけで、
    /// 比較・算術・関数引数・`CASE` 等・集計・代入は `0A000` で拒否する（f64 を経由すると
    /// 丸めが狂うため、正確な [`crate::numeric::Decimal`] のまま運ぶ）。
    Numeric,
    /// `UUID` 値（Issue #1592・SQL-47）。`CAST` の結果と、`CAST` の被演算子としての UUID 列だけが
    /// 生成する。消費できるのは投影と `CAST` の被演算子だけで、比較・算術・関数引数・`CASE` 等・
    /// 集計・代入は `0A000` で拒否する。
    Uuid,
    /// `BYTEA` 値（Issue #1592・SQL-47。[`ExprType::Uuid`] と同じ消費規則）。
    Bytea,
    /// 配列値（Issue #1592・SQL-47。[`ExprType::Uuid`] と同じ消費規則）。要素型は式の型では持たず、
    /// `CAST` の変換先・列のスキーマから導く（`ExprType` を `Copy` に保つため）。
    Array,
    /// `BIT(n)` 値（Issue #2023・TABLE-48 (3)。`binary_quantize` の結果だけが生成する）。長さ `n` は
    /// 式の型では持たず（`ExprType` を `Copy` に保つため）、結果列の型は `expr_result_column_type`
    /// が引数の `VECTOR` 列の次元から決める。消費できるのは投影と BIT 列への `UPDATE ... SET`
    /// 代入だけで、比較・算術・関数引数・`CASE` 等・集計・並べ替え・`CAST` は `0A000` で拒否する。
    Bit,
    /// `oid` 値（符号なし 32 ビット。Issue #4385）。`CAST` の結果・整数／文字列リテラルとの比較・
    /// 投影だけを受け付け、算術・集計・並べ替え・関数引数・`CASE` 等・代入は拒否する（fail-closed）。
    Oid,
    /// `regtype`・`regproc`・`regnamespace` 値（Issue #4386）。`Oid` と同じ制限に加え、
    /// 解決・整形は文のスコープ（`sql::reg_resolve`）の中だけで行う。
    Reg(crate::oid_value::RegKind),
}

/// 評価結果の値。
///
/// `Vector` は `Cow<'a, [f32]>`（Issue #352）で保持する。`VectorRef`（テーブルの
/// `VECTOR` 列をそのまま参照する式）の評価は行データを複製せず `Cow::Borrowed` を
/// 返し、`vec_div`・vector×scalar 演算のように新しいベクトルを構築する評価だけが
/// `Cow::Owned` で `try_reserve_exact`（fail-closed）による確保を行う。呼び出し元が
/// 所有データを必要とする場合（投影段で応答セルへ変換する等）は
/// [`into_owned_vector`] を使う。
#[derive(Debug, Clone, PartialEq)]
pub enum ExprValue<'a> {
    Scalar(f64),
    Vector(Cow<'a, [f32]>),
    Bool(bool),
    /// TEXT 値（Issue #919・SQL-26、AC1）。列参照は借用（`Cow::Borrowed`）、
    /// 関数結果（`LOWER`/`CONCAT` 等）は新規構築のため所有（`Cow::Owned`）で返す
    /// （`Vector` と同じ借用/所有の使い分け方針）。
    Text(Cow<'a, str>),
    /// `DATE` 値（1970-01-01 起点の日数。対象ビヘイビア: SQL-26。Issue #920）。
    Date(i32),
    /// `TIMESTAMP` 値（マイクロ秒。[`ExprValue::Date`] 参照）。
    Timestamp(i64),
    /// `TIME` 値（0 時起点のマイクロ秒。`0..=86_400_000_000`。Issue #1570）。
    Time(i64),
    /// `TIMESTAMPTZ` 値（UTC のマイクロ秒。Issue #1576）。
    TimestampTz(i64),
    /// `INTERVAL` 値（Issue #1581・TABLE-34）。
    Interval(crate::datetime::Interval),
    /// jsonb 値の正規化テキスト（Issue #1596・TABLE-25。`write_canonical` 済み）。
    /// 列参照は借用、パス演算子の結果は所有。
    Json(Cow<'a, str>),
    /// `json`（原文保存）値の原文テキスト（Issue #2180・TABLE-25）。列参照は借用、
    /// 取り出し・`json_build_*` の結果は所有。[`ExprValue::Json`]（jsonb の正規化テキスト）
    /// とは別 variant にして、型の取り違え（原文と正規形）を型で防ぐ。
    JsonText(Cow<'a, str>),
    /// `NUMERIC` 値（Issue #1591・SQL-47。[`ExprType::Numeric`] 参照）。
    Numeric(crate::numeric::Decimal),
    /// `UUID` 値（Issue #1592・SQL-47。[`ExprType::Uuid`] 参照）。
    Uuid(crate::uuid::Uuid),
    /// `BYTEA` 値（Issue #1592・SQL-47。[`ExprType::Bytea`] 参照）。列参照は借用、変換結果は所有。
    Bytes(Cow<'a, [u8]>),
    /// 配列値（Issue #1592・SQL-47。[`ExprType::Array`] 参照）。
    Array(crate::row_codec::ArrayValue),
    /// `BIT(n)` 値（Issue #2023。[`ExprType::Bit`] 参照）。
    Bit(crate::bit_string::BitString),
    /// `oid` 値（[`ExprType::Oid`] 参照）。
    Oid(u32),
    /// OID 別名型の値（[`ExprType::Reg`] 参照）。
    Reg(crate::oid_value::RegKind, u32),
    /// SQL の NULL（Issue #919・SQL-26、AC2 と Issue #921・SQL-26 の共有
    /// variant）。nullable TEXT 列参照・strict な関数への NULL 入力、および
    /// `CASE`／`COALESCE`／`NULLIF` の評価結果から生じる。呼び出し元
    /// （`sql::exec`/`sql::scan`/`sql::aggregate`/`sql::group_by`/
    /// `sql::check_constraint`）は PostgreSQL の 3 値論理に基づく UNKNOWN として
    /// 扱う: `WHERE`/`CHECK` では非該当・充足、投影では `Cell::Null`、
    /// `SUM`/`AVG`/`MIN`/`MAX`/`COUNT(expr)` では当該行をスキップする。
    Null,
}

impl ExprValue<'_> {
    /// 式の評価結果が出力セルとして保持するバイト数の見積り（ヒープを持つ variant はその長さ、
    /// それ以外は固定の 8 バイト）。投影段（`sql::exec`・`sql::group_by`・単一行集計）が、生成した
    /// 全セルを型ごとの例外なく結果バイト予算へ計上するために共有する（Issue #1592。
    /// `sql::cursor::estimate_cell_value_bytes` と同じ規約）。セルへ変換・複製する前に呼ぶ。
    pub(crate) fn estimated_cell_bytes(&self) -> usize {
        let heap = match self {
            ExprValue::Text(t) | ExprValue::Json(t) | ExprValue::JsonText(t) => t.len(),
            ExprValue::Bytes(b) => b.len(),
            ExprValue::Vector(v) => v.len().saturating_mul(4),
            ExprValue::Array(a) => a.approx_heap_bytes(),
            // 出力テキスト（`0`/`1` の並び）の長さ。`cursor::estimate_cell_value_bytes` と同じ規約。
            ExprValue::Bit(b) => usize::try_from(b.bit_len()).unwrap_or(usize::MAX),
            ExprValue::Numeric(_) => 32,
            ExprValue::Oid(_)
            | ExprValue::Reg(..)
            | ExprValue::Scalar(_)
            | ExprValue::Bool(_)
            | ExprValue::Date(_)
            | ExprValue::Timestamp(_)
            | ExprValue::Time(_)
            | ExprValue::TimestampTz(_)
            | ExprValue::Interval(_)
            | ExprValue::Uuid(_)
            | ExprValue::Null => 0,
        };
        heap.saturating_add(8)
    }
}

/// [`ExprValue::Vector`] を所有 `Vec<f32>` へ変換する（投影段など、評価結果を
/// 行データより長く保持する必要がある呼び出し元向け）。`Cow::Owned` はそのまま
/// move するため確保が発生しない（`vec_div` 等、評価内で既に新規構築済みの場合）。
/// `Cow::Borrowed`（`VectorRef` の借用評価）は `Vec::to_vec()`（内部で infallible
/// alloc を使い OOM 時にプロセスを abort しうる）ではなく `try_reserve_exact` で
/// 確保成否を確認してから複製する（同一ファイル内の `vec_div`・
/// `apply_vector_scalar_op` と同じ fail-closed 方針。確保失敗は `54000` へ写像し、
/// abort させない）。
pub fn into_owned_vector(v: Cow<'_, [f32]>) -> Result<Vec<f32>, SqlSurfaceError> {
    match v {
        Cow::Owned(v) => Ok(v),
        Cow::Borrowed(s) => {
            let mut out: Vec<f32> = Vec::new();
            out.try_reserve_exact(s.len()).map_err(|_| {
                SqlSurfaceError::payload_too_large("vector value exceeds available memory")
            })?;
            out.extend_from_slice(s);
            Ok(out)
        }
    }
}

/// [`BuiltinFn::NumericFn`] の種類。`*1` は桁数なし、`*2` は桁数 `n` つき。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NumericFnKind {
    Abs,
    Floor,
    Ceil,
    Round1,
    Round2,
    Trunc1,
    Trunc2,
}

/// 組み込み関数（対象ビヘイビア SQL-9・SQL-26。ポインタ:
/// `docs/spec/05-tasks.md` TASK-210・`docs/spec/04-behavior/sql-surface.md`
/// SQL-26）。数値スカラー関数群（`Abs`〜`Sqrt`）の値レベルの計算は
/// `sql::numeric_fn` へ委譲し、本 enum は解決済み関数の識別子のみを保持する。
/// 日時スカラー関数群（`EXTRACT`/`date_part`/`date_trunc`・`DATE`/`TIMESTAMP`
/// 算術）は本 Issue の対象外（後続課題。Issue #920 実装ノート参照）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuiltinFn {
    /// `l2_distance(a: Vector, b: Vector) -> Scalar`（SQL-72 (1)・Issue #2011。`<->` と同値）。
    L2Distance,
    /// `cosine_distance(a: Vector, b: Vector) -> Scalar`（`<=>` と同値。ゼロノルムは NaN）。
    CosineDistance,
    /// `inner_product(a: Vector, b: Vector) -> Scalar`（`<#>` の符号を反転した正の内積）。
    InnerProduct,
    /// `l1_distance(a: Vector, b: Vector) -> Scalar`（`<+>` と同値）。
    L1Distance,
    /// `vec_norm(v: Vector) -> Scalar`（L2 ノルム）。
    VecNorm,
    /// `vec_sum(v: Vector) -> Scalar`（成分和）。
    VecSum,
    /// `vec_div(v: Vector, s: Scalar) -> Vector`（成分ごとの除算）。
    VecDiv,
    /// `vector_dims(v: Vector) -> Scalar`（要素数。Issue #2012・SQL-72）。
    VectorDims,
    /// `binary_quantize(v: Vector) -> Bit`（正の成分を 1・それ以外を 0 とするビット列。
    /// Issue #2023・TABLE-48 (3)。引数は表の `VECTOR` 列そのものに限る）。
    BinaryQuantize,
    /// `l2_normalize(v: Vector) -> Vector`（L2 正規化。Issue #2012・SQL-72）。
    L2Normalize,
    /// `hamming_distance(a: Bit, b: Bit) -> Scalar`（差のあるビット数。`<~>` の脱糖先。
    /// Issue #2970・TABLE-48）。
    HammingDistance,
    /// `jaccard_distance(a: Bit, b: Bit) -> Scalar`（`<%>` の脱糖先。Issue #2970・TABLE-48）。
    JaccardDistance,
    /// `subvector(v: Vector, start: Scalar, count: Scalar) -> Vector`（1 始まりの部分ベクトル。
    /// Issue #2012・SQL-72）。
    Subvector,
    /// `lower(s: Text) -> Text`（Issue #919・SQL-26）。
    Lower,
    /// `upper(s: Text) -> Text`。
    Upper,
    /// `md5(s: Text) -> Text`（Issue #1905・SQL-65。32 文字の小文字 16 進。`md5(bytea)` は未対応）。
    Md5,
    /// `length(s: Text) -> Scalar`（文字数。Unicode スカラー値単位）。
    Length,
    /// `substr(s: Text, start: Scalar) -> Text`（`len` 省略形）。
    Substr2,
    /// `substr(s: Text, start: Scalar, len: Scalar) -> Text`。
    Substr3,
    /// `lpad(s: Text, len: Scalar) -> Text`（`fill` 省略形・半角空白で埋める。Issue #1904・SQL-65）。
    Lpad2,
    /// `lpad(s: Text, len: Scalar, fill: Text) -> Text`。
    Lpad3,
    /// `ts_headline(doc: Text, query: Text) -> Text`（Issue #2125・SEARCH-14 ポインタ）。
    /// ペイロードは束縛時に焼き込んだ出力バイト長・断片数の上限（評価時にスコープへ依存しない）。
    TsHeadline2(crate::headline_limits::HeadlineLimits),
    /// `ts_headline(doc: Text, query: Text, options: Text) -> Text`。
    TsHeadline3(crate::headline_limits::HeadlineLimits),
    /// `rpad(s: Text, len: Scalar) -> Text`（Issue #1904・SQL-65）。
    Rpad2,
    /// `rpad(s: Text, len: Scalar, fill: Text) -> Text`。
    Rpad3,
    /// `split_part(s: Text, delim: Text, n: Scalar) -> Text`（Issue #1904・SQL-65）。
    SplitPart,
    /// `concat(a: Text, b: Text) -> Text`。可変長 `CONCAT` は束縛段
    /// （[`bind_call`]）でこの 2 引数版の左畳み込みへ展開する。
    Concat2,
    /// `a || b`（text 連結演算子。Issue #3276・SQL-42）。`concat` と違い strict
    /// （NULL が 1 つでもあれば NULL）。演算子専用で関数名からは呼べない
    /// （`builtin_from_name` は返さない）。結果長は確保前に検査する。
    TextConcat,
    /// `trim(s: Text) -> Text`（半角空白のみ除去。PostgreSQL 既定）。
    Trim,
    /// `replace(s: Text, from: Text, to: Text) -> Text`。
    Replace,
    /// `position(haystack: Text, needle: Text) -> Scalar`（`POSITION(needle IN
    /// haystack)` 構文。`sql::allowlist::Parser` が引数順を並べ替えてこの順で
    /// `Expr::Call` を組み立てる）。
    Position,
    /// `left(s: Text, n: Scalar) -> Text`（Issue #1902・SQL-65）。
    Left,
    /// `right(s: Text, n: Scalar) -> Text`（Issue #1902・SQL-65）。
    Right,
    /// `reverse(s: Text) -> Text`（Issue #1902・SQL-65）。
    Reverse,
    /// `initcap(s: Text) -> Text`（Issue #1902・SQL-65）。
    Initcap,
    /// `abs(x: Scalar) -> Scalar`。
    Abs,
    /// `round(x: Scalar) -> Scalar`（1 引数形。`round` は arity で `Round1`／
    /// `Round2` へオーバーロード解決される。[`bind_call`] 参照）。
    Round1,
    /// `round(x: Scalar, n: Scalar) -> Scalar`（2 引数形。小数点以下 `n` 桁）。
    Round2,
    /// `trunc(x: Scalar) -> Scalar`（1 引数形。`trunc` は `round` と同じく arity で
    /// `Trunc1`／`Trunc2` へオーバーロード解決される。Issue #1908・SQL-65）。
    Trunc1,
    /// `trunc(x: Scalar, n: Scalar) -> Scalar`（2 引数形。小数点以下 `n` 桁での切り捨て）。
    Trunc2,
    /// `floor(x: Scalar) -> Scalar`。
    Floor,
    /// `ceil(x: Scalar) -> Scalar`（`ceiling` はこの variant の別名として解決
    /// される）。
    Ceil,
    /// `mod(x: Scalar, y: Scalar) -> Scalar`（剰余。符号は被除数に従う）。
    Mod,
    /// `power(x: Scalar, y: Scalar) -> Scalar`。
    Power,
    /// `sqrt(x: Scalar) -> Scalar`。
    Sqrt,
    /// `ln(x: Scalar) -> Scalar`（自然対数。0・負は `2201E`。Issue #1907・SQL-65）。
    Ln,
    /// `log(x: Scalar) -> Scalar`（1 引数形。**底 10** の常用対数であり、自然対数ではない。
    /// `log` は arity で `Log1`／`Log2` へオーバーロード解決される。[`bind_call`] 参照）。
    Log1,
    /// `log(b: Scalar, x: Scalar) -> Scalar`（2 引数形。底 `b` の対数）。
    Log2,
    /// `exp(x: Scalar) -> Scalar`（あふれ・アンダーフローは `22003`）。
    Exp,
    /// `sign(x: Scalar) -> Scalar`（-1／0／1）。
    Sign,
    /// `date_part(field: Text, src: Timestamp) -> Scalar`／`EXTRACT(field FROM
    /// src)`（対象ビヘイビア: SQL-26。Issue #920）。`field` は束縛時に解決済み
    /// （`bind_call` 参照。実行時の引数は `src` 1 個のみ）。
    DatePart(DatePartField),
    /// `date_part(field: Text, src: Time) -> Scalar`／`EXTRACT(field FROM time)`（Issue #1570）。
    /// `date_part` は暦計算で `24:00:00` が日付境界へ折り返すため別 variant にする。`field` は
    /// 束縛時に `datetime_fn::time_supports_field` で検証済み。
    TimePart(DatePartField),
    /// `date_part(field, src: Interval) -> Scalar`／`EXTRACT(field FROM interval)`（Issue #1582・
    /// TABLE-34）。`field` は束縛時に `datetime_fn::interval_supports_field` で検証済み。
    IntervalPart(DatePartField),
    /// `date_trunc(unit, src: Interval) -> Interval`（Issue #1582）。`week` は束縛時に `0A000`。
    IntervalTrunc(DateTruncUnit),
    /// `justify_hours(interval) -> interval`（Issue #1582）。
    JustifyHours,
    /// `justify_days(interval) -> interval`（Issue #1582）。
    JustifyDays,
    /// `justify_interval(interval) -> interval`（Issue #1582）。
    JustifyInterval,
    /// `date_trunc(unit: Text, src: Timestamp) -> Timestamp`（`field` と同じく
    /// `unit` は束縛時に解決済み）。
    DateTrunc(DateTruncUnit),
    /// `date_part(field, src: TimestampTz) -> Scalar`（Issue #1576）。暦の計算はセッション TZ、
    /// `epoch` は UTC の絶対値、`timezone*` は offset。実行時の引数は `src` 1 個。
    DatePartTz(DatePartField),
    /// `date_trunc(unit, src: TimestampTz) -> TimestampTz`（セッション TZ。Issue #1576）。
    DateTruncTz(DateTruncUnit),
    /// `date_trunc(unit, src: TimestampTz, zone: Text) -> TimestampTz`（第 3 引数の TZ。Issue #1576）。
    DateTruncTzZone(DateTruncUnit),
    /// `TIMESTAMP` → `TIMESTAMPTZ`（セッション TZ の壁時計として解釈。暗黙の変換と代入時の変換。
    /// 内部専用。Issue #1576）。
    TimestampToTstz,
    /// `TIMESTAMPTZ` → `TIMESTAMP`（セッション TZ の壁時計。内部専用。Issue #1576）。
    TstzToTimestamp,
    /// `DATE` → `TIMESTAMPTZ`（局所の 0 時。内部専用。Issue #1576）。
    DateToTstz,
    /// `TIMESTAMPTZ` → `DATE`（局所の日付。内部専用。Issue #1576）。
    TstzToDate,
    /// `timezone(zone: Text, ts: Timestamp) -> TimestampTz`／`ts AT TIME ZONE zone`（Issue #1576）。
    AtZoneToTstz,
    /// `timezone(zone: Text, tstz: TimestampTz) -> Timestamp`／`tstz AT TIME ZONE zone`。
    AtZoneToTimestamp,
    /// `timezone(ts: Timestamp) -> TimestampTz`／`ts AT LOCAL`（セッション TZ。Issue #1576）。
    AtLocalToTstz,
    /// `DATE` を深夜 0 時の `TIMESTAMP` へ昇格する内部専用関数（名前では
    /// 解決できない。`bind_call`／`bind_binary` が `date_part`／`date_trunc` の
    /// `DATE` 引数、および `DATE`／`TIMESTAMP` 比較の `DATE` 側に挿入する）。
    DateToTimestamp,
    /// `CHAR(n)` 列参照を TEXT として扱うための内部専用関数（名前では解決できない）。
    /// 保存形（n 文字へ空白詰め）から末尾の半角空白（U+0020 のみ）を除く。PostgreSQL の
    /// bpchar→text 変換と同じで、`length`／`lower`／`||`／TEXT 列との比較が末尾空白を
    /// 無視した値で動く。`bind_expr_in` の列参照腕だけが挿入する（TABLE-31・Issue #1566）。
    BpcharToText,
    /// 投影位置の整数／単精度の型付き算術（`+ - * /`）を表す内部専用関数（名前では
    /// 解決できない。Issue #1539・SQL-42。`bind_expr_in` の `Expr::Binary` 腕が
    /// 投影モード〔[`BindEnv::typed_arith`]〕のときだけ挿入する）。整数除算の切り捨て
    /// と checked オーバーフロー（`22003`）をノード単位で行うため、f64 一括計算では
    /// なく専用の演算ノードにしている（`(7/2)*2` が PostgreSQL と同じく 6 になる）。
    TypedArith(BinOp, NumericKind),
    /// 文の条件・集計の引数の `bigint` の `+ - * /`（Issue #4647）。[`BuiltinFn::TypedArith`] の `Int8` との
    /// 違いは、2^53 を超える値を `22003` にせず f64 の近似で返す点だけ（倍精度で計算していたときに
    /// 受理していた条件をエラーにしない）。`bigint` の範囲外は `22003`。`exact` は親が同じ演算のときだけ
    /// 真で、2^53 を超える中間値を丸めずに `Numeric` の運び手で渡す（`b * b / b` の切り捨てを誤らない）。
    ConditionInt8Arith { op: BinOp, exact: bool },
    /// 定数式の畳み込み（`sql::const_expr`）専用の整数算術（`+ - * /`。Issue #2881・SQL-45 ポインタ）。
    /// [`BuiltinFn::TypedArith`] と同じ意味論だが、被演算子を f64 でなく i128 で読み、2^53 を超える
    /// 整数（`Scalar` は 2^53 以内、超える値は scale 0 の `Numeric` の運び手）を丸めずに計算する。
    /// 結果は種別ごとの範囲（int2／int4／int8）で検査し、範囲外は `22003`。[`BindEnv::exact_int`]
    /// のときだけ束縛段が挿入する（投影・`WHERE`・`CHECK` 等の経路には現れない）。
    ExactIntArith(BinOp, NumericKind),
    /// 定数式の畳み込み専用の整数比較（`> < >= <= =`。Issue #2881）。[`BuiltinFn::ExactIntArith`]
    /// と同じ被演算子の運び手を i128 で比較して `Bool` を返す。[`BindEnv::exact_int`] のときだけ挿入する。
    ExactIntCompare(BinOp),
    /// 集計式項目の NUMERIC 算術（`+ - * /`。Issue #1812・SQL-42 ポインタ）を表す内部専用関数。
    /// 引数 2 個は NUMERIC 値か 2^53 以内の整数（`Scalar`）で、`numeric::decimal_arith` が
    /// 近似なしで計算する（桁あふれは `22003`、0 除算は `22012`）。`bind_expr_any` の
    /// `Expr::Binary` 腕が [`BindEnv::numeric_arith`] のときだけ挿入する。
    NumericArith(BinOp),
    /// 小数リテラルの `%` の結果（NUMERIC）との比較（`> < >= <= =`。Issue #3559）。
    /// 引数 2 個は NUMERIC 値か 2^53 以内の整数で、`numeric::cmp_exact` で丸めなく比較する。
    NumericCompare(BinOp),
    /// `oid` どうしの比較（`= < <= > >=`。Issue #4385）。引数 2 個はどちらも `oid` で、符号なし 32 ビットで比較する。
    OidCompare(BinOp),
    /// numeric 値を正確に扱う関数（rem スコープの `abs`・`round`・`trunc`・`floor`・`ceil`）。
    /// 第 1 引数は NUMERIC、2 引数形の第 2 引数は桁数 `n`（整数の `Scalar`）。結果は NUMERIC。
    NumericFn(NumericFnKind),
    /// `clock_timestamp() -> Timestamp`（呼び出しごとに壁時計を読む。SQL-37・Issue #1586）。
    /// 他の時刻関数と違い束縛時に定数化せず、評価のたびに `sql::time_fn::now_micros` を呼ぶ。
    /// 畳み込み・共通部分式の 1 回化の対象外（[`is_foldable_builtin`]）。
    ClockTimestamp,
    /// 照合付きの TEXT 比較（`> < >= <= =`。Issue #2190・TABLE-28）。実効照合がバイト列順
    /// でないとき（ICU）だけ束縛段が作り、バイト列順なら従来の [`BoundExpr::Binary`] のまま
    /// にして既定照合の経路をバイト単位で不変に保つ。引数は TEXT 2 個で、NULL を含めば NULL。
    /// `BoundExpr::Binary` ではないためスカラー二次索引の分類（`sql::scalar_plan`）に乗らず、
    /// 全走査へ縮退する（EXPLAIN の縮退理由は `sql::explain::expr_text_equality` が `=` 比較に
    /// ついて検出する。照合込みの索引は #2191）。
    TextCompare(BinOp, crate::collation::Collation),
    /// `CAST`／`<type> '<literal>'` の値変換（数値・文字列・BOOLEAN の 10 型どうし。
    /// Issue #1591・SQL-47）。名前では解決できない内部専用関数で、`sql::cast::bind_cast` だけが
    /// 規則表に沿って組み立てる。引数は 1 個で、NULL は strict ガードにより NULL のまま通る。
    /// 評価は `sql::cast_value::apply_cast`。
    Cast(crate::sql::cast_value::CastFn),
}

/// 型付き算術（[`BuiltinFn::TypedArith`]）の結果種別。`float8` は既存の
/// [`BoundExpr::Binary`] で表すためここには含めない（Issue #1539・SQL-42）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NumericKind {
    /// `smallint`（`int2`。OID 21。Issue #1560。整数リテラルは分類されず、列参照どうしの
    /// 算術の結果としてのみ現れる）。
    Int2,
    /// `integer`（`int4`。OID 23）。
    Int4,
    /// `bigint`（`int8`。OID 20）。
    Int8,
    /// `real`（`float4`。OID 700）。
    Float4,
}

impl NumericKind {
    /// 列型の数値種別。倍精度と数値以外は `None`（f64 意味論）。列参照・相関スカラーの種別の判定
    /// （[`scalar_numeric_kind`]）が使う。
    fn from_column_type(ty: &ColumnType) -> Option<Self> {
        match ty {
            ColumnType::SmallInt => Some(NumericKind::Int2),
            ColumnType::Integer => Some(NumericKind::Int4),
            ColumnType::BigInt => Some(NumericKind::Int8),
            ColumnType::Real => Some(NumericKind::Float4),
            _ => None,
        }
    }
}

/// 式の中の整数どうし・単精度どうしの算術の計算の仕方（Issue #4647・SQL-42 ポインタ）。
/// [`bind_expr_with_arith`] と `sql::parser` の述語の束縛が受け取る。
///
/// 保存される定義（`CHECK`・索引・ポリシー・関数）では、定義 1 件ごとの「計算の版」でもある。カタログの
/// 復号が定義と一緒に運び、束縛のたびに渡す。定義の版を [`Self::Typed`] にすると保存済みのキー・検査済みの
/// 行・見える行の範囲と食い違いうるため、版は定義を作った時のものを使い続ける（設計記録:
/// `docs/design/stored-definition-arithmetic.md`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExprArith {
    /// PostgreSQL と同じ型付きの算術（整数の除算は整数。投影と同じ計算）。文の条件・集計の引数が使う。
    /// 投影との違いは [`ExprPlace`]。
    Typed,
    /// 倍精度のまま。版の記録が無い保存される定義と、疑似列 `id` の集計を読む式が使う。
    Float,
}

impl ExprArith {
    /// 新しく作る保存される定義に付ける計算の版。作成の入口（`CREATE TABLE`・`ADD CHECK`・`CREATE INDEX`・
    /// `CREATE POLICY`・`CREATE FUNCTION`）だけが使い、保存済みの定義の再束縛・書き直しは定義の版を使う。
    /// `Typed` の記録を読む側（各カタログの復号）が拒否する間は `Float` から変えない。
    pub(crate) const NEW_STORED_DEFINITION: Self = Self::Float;

    /// 永続の一意キー索引の署名（[`crate::constraint`]）に入れる値。版が違う定義のキーを取り違えない。
    pub(crate) fn signature_tag(self) -> u8 {
        match self {
            Self::Float => 0,
            Self::Typed => 1,
        }
    }
}

/// 束縛している式の位置（[`BindEnv::place`]。Issue #4647）。条件・集計の引数はこれまで倍精度で計算して
/// いたので、型付きの算術（[`BindEnv::typed_arith`]）を投影より狭め、整数と確実に決まる計算だけを
/// 整数にする。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ExprPlace {
    /// 文の条件・集計の引数の中か。`bigint` の演算は 2^53 を超えても `22003` にしない
    /// （[`BuiltinFn::ConditionInt8Arith`]）。
    condition: bool,
    /// 値の種別が算術の計算を決める部分（算術の被演算子と、数値の集計の引数そのもの）か。UDF の結果を
    /// 宣言型、宣言が無ければ倍精度とみなす（[`with_declared_result_kind`]）。`CAST` や関数の引数では
    /// 展開後の種別をそのまま使う（倍精度とみなすと、受理していた変換を拒否するため）。
    operand: bool,
    /// `%` の内側か。中間値を正確に計算する従来の検査に合わせ、`bigint` の演算も 2^53 で止める。
    remainder: bool,
}

impl ExprPlace {
    /// 投影など、文の条件・集計の引数以外。
    const PROJECTION: Self = Self {
        condition: false,
        operand: false,
        remainder: false,
    };
    /// 文の条件。
    const CONDITION: Self = Self {
        condition: true,
        ..Self::PROJECTION
    };
    /// 数値の集計の引数。
    const AGGREGATE_ARGUMENT: Self = Self {
        operand: true,
        ..Self::CONDITION
    };

    /// 計算の仕方が `arith` の条件の位置。
    fn condition(arith: ExprArith) -> Self {
        match arith {
            ExprArith::Typed => Self::CONDITION,
            ExprArith::Float => Self::PROJECTION,
        }
    }

    /// この位置にある式 `expr` の、部分式の位置。
    fn of_children(self, expr: &Expr) -> Self {
        if !self.condition {
            return self;
        }
        let (operand, remainder) = match expr {
            Expr::Binary { op, .. } => (
                matches!(op, BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div),
                *op == BinOp::Rem,
            ),
            // 部分式の種別がそのまま式の種別になる形。
            Expr::Case { .. } | Expr::Coalesce(_) | Expr::NullIf(..) => (self.operand, false),
            Expr::Call { name, .. } => {
                let keeps_kind = ["abs", "greatest", "least"]
                    .iter()
                    .any(|f| name.eq_ignore_ascii_case(f));
                (self.operand && keeps_kind, false)
            }
            _ => (false, false),
        };
        Self {
            operand,
            remainder: self.remainder || remainder,
            ..self
        }
    }
}

/// `name` が組み込み関数（[`BuiltinFn`]）の名前かどうかを判定する。`pub(crate)`:
/// `sql::check_constraint`（TABLE-16・TASK-204、Issue #906）が `CHECK` 述語中の
/// `Expr::Call` を束縛より**前**に検査し、組み込み関数以外（セッション UDF・
/// WASM UDF・未知関数）の呼び出しを `42601` として拒否するために使う
/// （空の [`UdfRegistry`] で束縛すると「未知の関数」として `42883` へ丸まって
/// しまい、CHECK の禁止要素として区別できないため）。`round` は arity で
/// `Round1`／`Round2` へオーバーロード解決されるため [`builtin_from_name`] の
/// 対象外だが、名前としては組み込み扱いにする必要があるためここで別途判定する。
pub(crate) fn is_builtin_function_name(name: &str) -> bool {
    typed_value_cast_type(name).is_some()
        || is_typed_numeric_name(name)
        || builtin_from_name(name).is_some()
        || is_variadic_or_overloaded_builtin_name(name)
        || is_current_time_function_name(name)
        || crate::sql::json_fn::is_json_fn_name(&name.to_ascii_lowercase())
        || crate::sql::array_fn::is_array_fn_name(&name.to_ascii_lowercase())
        || json_fn_from_name(name).is_some()
        || is_deferred_json_srf_name(name)
        || crate::sql::jsonpath_fn::is_jsonpath_fn_name(&name.to_ascii_lowercase())
}

/// 内部専用の型付き値の合成識別子の接頭辞。`$` で始まる識別子は字句化できない（引用識別子も `$` を
/// 含められない）ため、利用者の SQL からは書けない。`Token`・公開 enum [`Expr`] の形を変えずに、
/// 定数式へ宣言型を持ち込む（#2779 の合成識別子 `$k` と同じ考え方）。トークン列では
/// `Ident("$typed:<型>")` の直後に数値トークン 1 個が続く。
pub(crate) const TYPED_VALUE_PREFIX: &str = "$typed:";

/// 内部専用の型付き値の式（`$typed:<型>(<数値リテラル>)`。`allowlist` の一次式が上記トークン列から
/// 作る）。束縛は `bind_call` が `CAST(<数値> AS <型>)` と同一に行い、利用者の `CAST` は定数式で
/// 拒否される（`const_expr::prescan`）ままになる。
pub(crate) fn typed_value_expr(ident: &str, raw: String) -> Expr {
    Expr::Call {
        name: ident.to_string(),
        args: vec![Expr::Number(raw)],
    }
}

/// 内部専用の型付き値（整数・浮動小数。NUMERIC は含まない）の呼び出し名か（Issue #2881）。
pub(crate) fn is_typed_value_name(name: &str) -> bool {
    typed_value_cast_type(name).is_some()
}

/// 内部専用の型付き浮動小数（`$typed:float8`／`$typed:float4`）の呼び出し名か（Issue #2881）。
pub(crate) fn is_typed_float_name(name: &str) -> bool {
    use crate::sql::cast::CastType;
    matches!(
        typed_value_cast_type(name),
        Some(CastType::Float4 | CastType::Float8)
    )
}

/// 内部専用の型付き NUMERIC 値（`$typed:numeric <数値>`。Issue #2799）の呼び出し名か。
/// PL/pgSQL の numeric 変数を定数式（INSERT VALUES・DEFAULT）の中へ持ち込む入口で、
/// `plpgsql::subst` だけが生成する。束縛は `CAST` を経由せず変数自身の scale を保つ
/// （`bind_call` 参照）。
pub(crate) fn is_typed_numeric_name(name: &str) -> bool {
    name.strip_prefix(TYPED_VALUE_PREFIX) == Some("numeric")
}

/// 式木に内部専用の型付き NUMERIC 値（[`is_typed_numeric_name`]）が含まれるか
/// （Issue #2799）。含まれるときだけ `const_expr` が NUMERIC 算術の束縛モードで畳み込むため、
/// 含まない式の束縛経路は従来と同一に保たれる。`Expr` の全 variant を網羅する。
pub(crate) fn contains_typed_numeric(expr: &Expr) -> bool {
    match expr {
        Expr::Call { name, args } => {
            is_typed_numeric_name(name) || args.iter().any(contains_typed_numeric)
        }
        Expr::Binary { lhs, rhs, .. }
        | Expr::NullIf(lhs, rhs)
        | Expr::IsDistinctFrom { lhs, rhs, .. }
        | Expr::RegexMatch {
            lhs, pattern: rhs, ..
        }
        | Expr::JsonAccess { lhs, rhs, .. }
        | Expr::VectorDistance { lhs, rhs, .. } => {
            contains_typed_numeric(lhs) || contains_typed_numeric(rhs)
        }
        Expr::Case {
            operand,
            whens,
            else_result,
        } => {
            operand.as_deref().is_some_and(contains_typed_numeric)
                || whens
                    .iter()
                    .any(|(c, r)| contains_typed_numeric(c) || contains_typed_numeric(r))
                || else_result.as_deref().is_some_and(contains_typed_numeric)
        }
        Expr::Coalesce(args) => args.iter().any(contains_typed_numeric),
        Expr::Collate { expr, .. } | Expr::Cast { expr, .. } => contains_typed_numeric(expr),
        Expr::ArrayConstructor(_) | Expr::Subscript { .. } | Expr::Quantified { .. } => expr
            .array_expr_children()
            .into_iter()
            .flatten()
            .any(contains_typed_numeric),
        Expr::Number(_)
        | Expr::String(_)
        | Expr::Null
        | Expr::Ident(_)
        | Expr::DateLiteral(_)
        | Expr::TimestampLiteral(_)
        | Expr::IntervalLiteral(_)
        | Expr::TimeLiteral(_)
        | Expr::TimestampTzLiteral { .. }
        | Expr::ValueFunction { .. }
        | Expr::SqlJsonQuery(_) => false,
    }
}

/// `%` の被演算子が numeric になる形か（小数リテラル・numeric への `CAST`・NUMERIC 列の参照）。
fn is_numeric_rem_operand(e: &Expr, schema: Option<&TableSchema>) -> bool {
    match e {
        Expr::Number(_) => rem_decimal_literal(e),
        Expr::Cast {
            ty: crate::sql::cast::CastType::Numeric(_),
            ..
        } => true,
        Expr::Ident(name) => schema.is_some_and(|s| {
            s.columns
                .iter()
                .any(|c| c.name == *name && matches!(c.ty, ColumnType::Numeric { .. }))
        }),
        _ => false,
    }
}

/// 式木に numeric の剰余（[`is_numeric_rem_operand`] を被演算子に持つ `%`）が含まれるか。
/// 真の部分式だけが、numeric の結果を算術・`CASE`・関数引数で消費できる（rem スコープ。
/// 束縛器が [`BindEnv::numeric_arith`] を一時的に立てる）。構文だけで決まり、`Expr` の全 variant を網羅する。
pub(crate) fn contains_numeric_rem(expr: &Expr, schema: Option<&TableSchema>) -> bool {
    let rec = |e: &Expr| contains_numeric_rem(e, schema);
    match expr {
        Expr::Binary { op, lhs, rhs } => {
            (*op == BinOp::Rem
                && (is_numeric_rem_operand(lhs, schema) || is_numeric_rem_operand(rhs, schema)))
                || rec(lhs)
                || rec(rhs)
        }
        Expr::Call { args, .. } => args.iter().any(rec),
        Expr::NullIf(lhs, rhs)
        | Expr::IsDistinctFrom { lhs, rhs, .. }
        | Expr::RegexMatch {
            lhs, pattern: rhs, ..
        }
        | Expr::JsonAccess { lhs, rhs, .. }
        | Expr::VectorDistance { lhs, rhs, .. } => rec(lhs) || rec(rhs),
        Expr::Case {
            operand,
            whens,
            else_result,
        } => {
            operand.as_deref().is_some_and(rec)
                || whens.iter().any(|(c, r)| rec(c) || rec(r))
                || else_result.as_deref().is_some_and(rec)
        }
        Expr::Coalesce(args) => args.iter().any(rec),
        Expr::Collate { expr, .. } | Expr::Cast { expr, .. } => rec(expr),
        Expr::ArrayConstructor(_) | Expr::Subscript { .. } | Expr::Quantified { .. } => {
            expr.array_expr_children().into_iter().flatten().any(rec)
        }
        Expr::Number(_)
        | Expr::String(_)
        | Expr::Null
        | Expr::Ident(_)
        | Expr::DateLiteral(_)
        | Expr::TimestampLiteral(_)
        | Expr::IntervalLiteral(_)
        | Expr::TimeLiteral(_)
        | Expr::TimestampTzLiteral { .. }
        | Expr::ValueFunction { .. }
        | Expr::SqlJsonQuery(_) => false,
    }
}

/// 内部専用の型付き値の呼び出し名なら、その変換先の型。
fn typed_value_cast_type(name: &str) -> Option<crate::sql::cast::CastType> {
    use crate::sql::cast::CastType;
    Some(match name.strip_prefix(TYPED_VALUE_PREFIX)? {
        "int2" => CastType::Int2,
        "int4" => CastType::Int4,
        "int8" => CastType::Int8,
        "float4" => CastType::Float4,
        "float8" => CastType::Float8,
        _ => return None,
    })
}

/// jsonb 関数（[`JsonFnKind`]）の名前解決（Issue #1599）。大小は無視する。
pub(crate) fn json_fn_from_name(name: &str) -> Option<JsonFnKind> {
    match name.to_ascii_lowercase().as_str() {
        "jsonb_typeof" => Some(JsonFnKind::Typeof),
        "jsonb_array_length" => Some(JsonFnKind::ArrayLength),
        "jsonb_extract_path" => Some(JsonFnKind::ExtractPath),
        "jsonb_extract_path_text" => Some(JsonFnKind::ExtractPathText),
        "jsonb_build_object" => Some(JsonFnKind::BuildObject),
        "jsonb_build_array" => Some(JsonFnKind::BuildArray),
        "to_jsonb" => Some(JsonFnKind::ToJsonb),
        _ => None,
    }
}

/// 集合返却関数（SRF）である jsonb 関数の名前（Issue #1599）。SRF の基盤が無いため実行は
/// せず、名前だけ予約して束縛時に `0A000` で拒否する（スカラー関数として実装すると
/// PostgreSQL と意味が食い違うため。従来の「未知の関数」`42883` から変わる）。
pub(crate) fn is_deferred_json_srf_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "jsonb_object_keys"
            | "jsonb_path_query"
            | "jsonb_array_elements"
            | "jsonb_array_elements_text"
            | "jsonb_each"
            | "jsonb_each_text"
    )
}

/// 現在時刻関数（関数形）の名前か（SQL-37・Issue #1586）。`now`・`transaction_timestamp`・
/// `statement_timestamp`・`clock_timestamp`。CHECK・定数式（INSERT VALUES）・連鎖ビュー本文が
/// 受理しない文脈で拒否判定に使う。
pub(crate) fn is_current_time_function_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "now" | "transaction_timestamp" | "statement_timestamp" | "clock_timestamp"
    )
}

/// 式木の中で最初に見つかった「組み込み関数以外の呼び出し」の関数名を返す
/// （無ければ `None`）。呼び出し元は 2 つ: `sql::check_constraint`（`CHECK` 述語の
/// 禁止要素検査。TABLE-16）と `sql::allowlist` の連鎖ビュー本文の `WHERE` 式述語検査
/// （TABLE-18・Issue #1436）。組み込み関数は [`bind_call`] でレジストリより先に
/// 解決され、同名 UDF は登録できない（`42723`）ため、組み込み関数だけの式は
/// 参照セッションの UDF レジストリに依存せず意味が一定になる。`Expr` の全 variant を
/// 網羅し `_ =>` を置かない（variant 追加時にコンパイルエラーで検査漏れに気づく。
/// fail-closed）。再帰の深さは構文段の式ネスト上限で抑えられる。
pub(crate) fn first_non_builtin_call(expr: &Expr) -> Option<&str> {
    first_non_builtin_call_with(expr, false, false, false)
}

/// [`first_non_builtin_call`] の本体。`allow_current_time` が真のときだけ現在時刻関数
/// （`now()` 等・括弧なし値関数）を禁止要素として報告しない。分割実行 DML の `SET` 右辺が、
/// トランザクション固定の時刻だけを受理するスコープ（[`time_fn::ClockPolicy::TxnFixedOnly`]）の
/// 中でのみ真にする（`sql::set_expr`。SQL-37・Issue #1587）。`statement_timestamp()`・
/// `clock_timestamp()` はここでは通し、束縛段（`reject_non_txn_fixed_clock`）が `0A000` にする。
/// `allow_schema_fns` は `current_schema` 系の値のスコープが開いている書き込み文だけが真にする。
pub(crate) fn first_non_builtin_call_with(
    expr: &Expr,
    allow_current_time: bool,
    allow_json_fns: bool,
    allow_schema_fns: bool,
) -> Option<&str> {
    match expr {
        Expr::Number(_)
        | Expr::Ident(_)
        | Expr::String(_)
        | Expr::Null
        | Expr::DateLiteral(_)
        | Expr::TimestampLiteral(_)
        | Expr::IntervalLiteral(_)
        | Expr::TimeLiteral(_)
        | Expr::TimestampTzLiteral { .. } => None,
        Expr::Call { name, args } => {
            // `json_*`／`to_json`（Issue #2180）は json 型の式を要し、CHECK 本体・連鎖ビュー本文には
            // json 列参照を置けないため、時刻関数と同じく禁止要素として報告する（`42601`）。
            if (!is_builtin_function_name(name)
                && !(allow_schema_fns && is_schema_fn_name(&name.to_ascii_lowercase())))
                || (!allow_current_time && is_current_time_function_name(name))
                || (!allow_json_fns
                    && crate::sql::json_fn::is_json_fn_name(&name.to_ascii_lowercase()))
            {
                return Some(name.as_str());
            }
            args.iter().find_map(|a| {
                first_non_builtin_call_with(a, allow_current_time, allow_json_fns, allow_schema_fns)
            })
        }
        Expr::Binary { lhs, rhs, .. }
        | Expr::NullIf(lhs, rhs)
        | Expr::IsDistinctFrom { lhs, rhs, .. }
        | Expr::RegexMatch {
            lhs, pattern: rhs, ..
        }
        | Expr::JsonAccess { lhs, rhs, .. }
        | Expr::VectorDistance { lhs, rhs, .. } => {
            first_non_builtin_call_with(lhs, allow_current_time, allow_json_fns, allow_schema_fns)
                .or_else(|| {
                    first_non_builtin_call_with(
                        rhs,
                        allow_current_time,
                        allow_json_fns,
                        allow_schema_fns,
                    )
                })
        }
        // 照合指定（TABLE-28・Issue #1609）は内側の式を検査するだけ。
        Expr::Collate { expr, .. } | Expr::Cast { expr, .. } => {
            first_non_builtin_call_with(expr, allow_current_time, allow_json_fns, allow_schema_fns)
        }
        // 配列コンストラクタ・添字（TABLE-35・Issue #1602）は子を検査するだけ。
        Expr::ArrayConstructor(_) | Expr::Subscript { .. } | Expr::Quantified { .. } => expr
            .array_expr_children()
            .into_iter()
            .flatten()
            .find_map(|c| {
                first_non_builtin_call_with(c, allow_current_time, allow_json_fns, allow_schema_fns)
            }),
        // SQL/JSON 問い合わせ関数（TABLE-25・Issue #2187）は jsonb 関数と同じ扱い（CHECK 本体・
        // 連鎖ビュー本文では禁止要素として報告し、許可される文脈では部分式を検査する）。
        Expr::SqlJsonQuery(q) => {
            if !allow_json_fns {
                return Some(q.kind.as_str());
            }
            q.children().into_iter().find_map(|c| {
                first_non_builtin_call_with(c, allow_current_time, allow_json_fns, allow_schema_fns)
            })
        }
        Expr::Case {
            operand,
            whens,
            else_result,
        } => operand
            .as_deref()
            .and_then(|o| {
                first_non_builtin_call_with(o, allow_current_time, allow_json_fns, allow_schema_fns)
            })
            .or_else(|| {
                whens.iter().find_map(|(c, r)| {
                    first_non_builtin_call_with(
                        c,
                        allow_current_time,
                        allow_json_fns,
                        allow_schema_fns,
                    )
                    .or_else(|| {
                        first_non_builtin_call_with(
                            r,
                            allow_current_time,
                            allow_json_fns,
                            allow_schema_fns,
                        )
                    })
                })
            })
            .or_else(|| {
                else_result.as_deref().and_then(|e| {
                    first_non_builtin_call_with(
                        e,
                        allow_current_time,
                        allow_json_fns,
                        allow_schema_fns,
                    )
                })
            }),
        Expr::Coalesce(args) => args.iter().find_map(|a| {
            first_non_builtin_call_with(a, allow_current_time, allow_json_fns, allow_schema_fns)
        }),
        // 現在時刻関数（SQL-37・Issue #1586）は組み込みだが、CHECK（TABLE-16）・連鎖ビュー本文
        // （TABLE-18）では決定的でないため禁止要素として報告する（`42601`）。
        // セッションの識別情報は、値のスコープが開いている書き込み文だけが許す。
        Expr::ValueFunction { kind, .. } => {
            let allowed = if kind.is_session_identity() {
                allow_schema_fns
            } else {
                allow_current_time
            };
            if allowed {
                None
            } else {
                Some(kind.as_sql())
            }
        }
    }
}

/// `substr`／`concat` は arity に応じて `BuiltinFn` variant（`Substr2`/`Substr3`）
/// を選ぶか可変長を左畳み込みへ展開する必要があるため、この一意な名前解決には
/// 含めない（[`bind_call`]・[`validate_closed_expr`] が個別に扱う）。予約名判定
/// （[`is_reserved_function_name`]・[`is_builtin_function_name`]）はこの関数とは
/// 別に `substr`／`concat` を明示的に含める。
fn builtin_from_name(name: &str) -> Option<BuiltinFn> {
    match name.to_ascii_lowercase().as_str() {
        "l2_distance" => Some(BuiltinFn::L2Distance),
        "cosine_distance" => Some(BuiltinFn::CosineDistance),
        "inner_product" => Some(BuiltinFn::InnerProduct),
        "l1_distance" => Some(BuiltinFn::L1Distance),
        // `vector_norm` は pgvector 互換名（計算は `vec_norm` と同一。Issue #2012・SQL-72）。
        "vec_norm" | "vector_norm" => Some(BuiltinFn::VecNorm),
        "vector_dims" => Some(BuiltinFn::VectorDims),
        "binary_quantize" => Some(BuiltinFn::BinaryQuantize),
        "hamming_distance" => Some(BuiltinFn::HammingDistance),
        "jaccard_distance" => Some(BuiltinFn::JaccardDistance),
        "l2_normalize" => Some(BuiltinFn::L2Normalize),
        "subvector" => Some(BuiltinFn::Subvector),
        "vec_sum" => Some(BuiltinFn::VecSum),
        "vec_div" => Some(BuiltinFn::VecDiv),
        "lower" => Some(BuiltinFn::Lower),
        "upper" => Some(BuiltinFn::Upper),
        "md5" => Some(BuiltinFn::Md5),
        "length" => Some(BuiltinFn::Length),
        "trim" => Some(BuiltinFn::Trim),
        "replace" => Some(BuiltinFn::Replace),
        "position" => Some(BuiltinFn::Position),
        "left" => Some(BuiltinFn::Left),
        "right" => Some(BuiltinFn::Right),
        "reverse" => Some(BuiltinFn::Reverse),
        "initcap" => Some(BuiltinFn::Initcap),
        // Issue #1904・SQL-65: 引数 3 個固定。`lpad`／`rpad` は 2／3 引数の
        // オーバーロードのためここには含めない（`bind_pad` が個数で解決する）。
        "split_part" => Some(BuiltinFn::SplitPart),
        "abs" => Some(BuiltinFn::Abs),
        "floor" => Some(BuiltinFn::Floor),
        "ceil" | "ceiling" => Some(BuiltinFn::Ceil),
        "mod" => Some(BuiltinFn::Mod),
        "power" => Some(BuiltinFn::Power),
        "sqrt" => Some(BuiltinFn::Sqrt),
        "ln" => Some(BuiltinFn::Ln),
        "exp" => Some(BuiltinFn::Exp),
        "sign" => Some(BuiltinFn::Sign),
        "clock_timestamp" => Some(BuiltinFn::ClockTimestamp),
        // Issue #1582・TABLE-34: INTERVAL の正規化関数（引数 1 個固定。予約名になる）。
        "justify_hours" => Some(BuiltinFn::JustifyHours),
        "justify_days" => Some(BuiltinFn::JustifyDays),
        "justify_interval" => Some(BuiltinFn::JustifyInterval),
        // `round` は arity オーバーロード（1 引数／2 引数）のため、名前だけでは
        // 一意に variant を決定できない。呼び出し元（`bind_call`・
        // `validate_closed_expr`）が引数個数を見て `Round1`／`Round2` を
        // 個別に解決する（[`is_builtin_function_name`] 参照）。
        _ => None,
    }
}

/// `name` が `substr`／`concat`／`round`（arity 依存で個別解決する組み込み
/// 関数名。`builtin_from_name` 単体では variant が一意に定まらない）かを
/// 判定する（大小無視）。main の数値スカラー関数群（Issue #920）マージ時に
/// `round` の追加漏れがあると `is_builtin_function_name` が `round` を予約名
/// として認識せず、`CREATE FUNCTION round(...)` の再定義を許してしまう
/// （`defining_a_udf_named_round_is_rejected_as_reserved` の回帰）。
fn is_variadic_or_overloaded_builtin_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        // `date_part`／`date_trunc`（対象ビヘイビア: SQL-26。Issue #920）は
        // field／unit の解決結果を `BuiltinFn` のペイロードとして持つため、
        // 名前だけでは variant が一意に定まらない（`round` と同じ理由。§2-4）。
        "substr"
            | "substring"
            | "concat"
            | "round"
            | "log"
            | "trunc"
            | "date_part"
            | "date_trunc"
            | "timezone"
            | "lpad"
            | "rpad"
            // `ts_headline`（Issue #2125）は 2／3 引数のオーバーロードで、束縛時に上限を
            // 焼き込むため名前だけでは variant が定まらない。
            | "ts_headline"
            // `greatest`／`least`（SQL-65・Issue #1909）は引数型を統一する可変長関数で、
            // `BuiltinFn` では表せないため専用ノード（`BoundExpr::MinMax`）へ束縛する。
            | "greatest"
            | "least"
    )
}

/// 組み込み関数の引数個数・型シグネチャ（束縛時の検査に使う）。
/// `sql::expr_program::ExprStep::Builtin` の実行時（明示スタックからの pop 数決定）
/// でも束縛時と同じ arity 判定を使うため `pub(crate)` で共有する
/// （Issue #353・式評価のステップ列コンパイル化）。
pub(crate) fn builtin_signature(f: BuiltinFn) -> (&'static [ExprType], ExprType) {
    match f {
        BuiltinFn::L2Distance
        | BuiltinFn::CosineDistance
        | BuiltinFn::InnerProduct
        | BuiltinFn::L1Distance => (&[ExprType::Vector, ExprType::Vector], ExprType::Scalar),
        BuiltinFn::VecNorm => (&[ExprType::Vector], ExprType::Scalar),
        BuiltinFn::VecSum => (&[ExprType::Vector], ExprType::Scalar),
        BuiltinFn::VecDiv => (&[ExprType::Vector, ExprType::Scalar], ExprType::Vector),
        BuiltinFn::VectorDims => (&[ExprType::Vector], ExprType::Scalar),
        BuiltinFn::L2Normalize => (&[ExprType::Vector], ExprType::Vector),
        BuiltinFn::BinaryQuantize => (&[ExprType::Vector], ExprType::Bit),
        BuiltinFn::HammingDistance | BuiltinFn::JaccardDistance => {
            (&[ExprType::Bit, ExprType::Bit], ExprType::Scalar)
        }
        BuiltinFn::Subvector => (
            &[ExprType::Vector, ExprType::Scalar, ExprType::Scalar],
            ExprType::Vector,
        ),
        BuiltinFn::Lower => (&[ExprType::Text], ExprType::Text),
        BuiltinFn::Upper => (&[ExprType::Text], ExprType::Text),
        BuiltinFn::Md5 => (&[ExprType::Text], ExprType::Text),
        BuiltinFn::Length => (&[ExprType::Text], ExprType::Scalar),
        BuiltinFn::Substr2 => (&[ExprType::Text, ExprType::Scalar], ExprType::Text),
        BuiltinFn::Substr3 => (
            &[ExprType::Text, ExprType::Scalar, ExprType::Scalar],
            ExprType::Text,
        ),
        BuiltinFn::Lpad2 | BuiltinFn::Rpad2 => {
            (&[ExprType::Text, ExprType::Scalar], ExprType::Text)
        }
        BuiltinFn::Lpad3 | BuiltinFn::Rpad3 => (
            &[ExprType::Text, ExprType::Scalar, ExprType::Text],
            ExprType::Text,
        ),
        BuiltinFn::TsHeadline2(_) => (&[ExprType::Text, ExprType::Text], ExprType::Text),
        BuiltinFn::TsHeadline3(_) => (
            &[ExprType::Text, ExprType::Text, ExprType::Text],
            ExprType::Text,
        ),
        BuiltinFn::SplitPart => (
            &[ExprType::Text, ExprType::Text, ExprType::Scalar],
            ExprType::Text,
        ),
        BuiltinFn::Concat2 | BuiltinFn::TextConcat => {
            (&[ExprType::Text, ExprType::Text], ExprType::Text)
        }
        BuiltinFn::Trim => (&[ExprType::Text], ExprType::Text),
        BuiltinFn::Replace => (
            &[ExprType::Text, ExprType::Text, ExprType::Text],
            ExprType::Text,
        ),
        BuiltinFn::Position => (&[ExprType::Text, ExprType::Text], ExprType::Scalar),
        BuiltinFn::Left | BuiltinFn::Right => (&[ExprType::Text, ExprType::Scalar], ExprType::Text),
        BuiltinFn::Reverse | BuiltinFn::Initcap => (&[ExprType::Text], ExprType::Text),
        BuiltinFn::Abs => (&[ExprType::Scalar], ExprType::Scalar),
        BuiltinFn::Round1 => (&[ExprType::Scalar], ExprType::Scalar),
        BuiltinFn::Round2 => (&[ExprType::Scalar, ExprType::Scalar], ExprType::Scalar),
        BuiltinFn::Trunc1 => (&[ExprType::Scalar], ExprType::Scalar),
        BuiltinFn::Trunc2 => (&[ExprType::Scalar, ExprType::Scalar], ExprType::Scalar),
        BuiltinFn::Floor => (&[ExprType::Scalar], ExprType::Scalar),
        BuiltinFn::Ceil => (&[ExprType::Scalar], ExprType::Scalar),
        BuiltinFn::Mod => (&[ExprType::Scalar, ExprType::Scalar], ExprType::Scalar),
        BuiltinFn::Power => (&[ExprType::Scalar, ExprType::Scalar], ExprType::Scalar),
        BuiltinFn::Sqrt => (&[ExprType::Scalar], ExprType::Scalar),
        BuiltinFn::Ln | BuiltinFn::Log1 | BuiltinFn::Exp | BuiltinFn::Sign => {
            (&[ExprType::Scalar], ExprType::Scalar)
        }
        BuiltinFn::Log2 => (&[ExprType::Scalar, ExprType::Scalar], ExprType::Scalar),
        // `date_part`／`date_trunc` の実行時引数は `src`（`Timestamp`。`DATE`
        // 入力は束縛時に `DateToTimestamp` で昇格済み）1 個のみ。field／unit は
        // `BuiltinFn` のペイロードとして束縛時に解決済みのため実行時引数には
        // 含まれない（§2-4）。
        BuiltinFn::DatePart(_) => (&[ExprType::Timestamp], ExprType::Scalar),
        BuiltinFn::TimePart(_) => (&[ExprType::Time], ExprType::Scalar),
        BuiltinFn::IntervalPart(_) => (&[ExprType::Interval], ExprType::Scalar),
        BuiltinFn::IntervalTrunc(_)
        | BuiltinFn::JustifyHours
        | BuiltinFn::JustifyDays
        | BuiltinFn::JustifyInterval => (&[ExprType::Interval], ExprType::Interval),
        BuiltinFn::DatePartTz(_) => (&[ExprType::TimestampTz], ExprType::Scalar),
        BuiltinFn::DateTruncTz(_) => (&[ExprType::TimestampTz], ExprType::TimestampTz),
        BuiltinFn::DateTruncTzZone(_) => (
            &[ExprType::TimestampTz, ExprType::Text],
            ExprType::TimestampTz,
        ),
        BuiltinFn::TimestampToTstz | BuiltinFn::AtLocalToTstz => {
            (&[ExprType::Timestamp], ExprType::TimestampTz)
        }
        BuiltinFn::TstzToTimestamp => (&[ExprType::TimestampTz], ExprType::Timestamp),
        BuiltinFn::DateToTstz => (&[ExprType::Date], ExprType::TimestampTz),
        BuiltinFn::TstzToDate => (&[ExprType::TimestampTz], ExprType::Date),
        BuiltinFn::AtZoneToTstz => (
            &[ExprType::Text, ExprType::Timestamp],
            ExprType::TimestampTz,
        ),
        BuiltinFn::AtZoneToTimestamp => (
            &[ExprType::Text, ExprType::TimestampTz],
            ExprType::Timestamp,
        ),
        BuiltinFn::DateTrunc(_) => (&[ExprType::Timestamp], ExprType::Timestamp),
        BuiltinFn::DateToTimestamp => (&[ExprType::Date], ExprType::Timestamp),
        BuiltinFn::BpcharToText => (&[ExprType::Text], ExprType::Text),
        BuiltinFn::TypedArith(_, _)
        | BuiltinFn::ConditionInt8Arith { .. }
        | BuiltinFn::ExactIntArith(_, _) => {
            (&[ExprType::Scalar, ExprType::Scalar], ExprType::Scalar)
        }
        BuiltinFn::ExactIntCompare(_) => (&[ExprType::Scalar, ExprType::Scalar], ExprType::Bool),
        BuiltinFn::NumericArith(_) => (&[ExprType::Numeric, ExprType::Numeric], ExprType::Numeric),
        BuiltinFn::NumericCompare(_) => (&[ExprType::Numeric, ExprType::Numeric], ExprType::Bool),
        BuiltinFn::OidCompare(_) => (&[ExprType::Oid, ExprType::Oid], ExprType::Bool),
        BuiltinFn::NumericFn(NumericFnKind::Round2 | NumericFnKind::Trunc2) => {
            (&[ExprType::Numeric, ExprType::Scalar], ExprType::Numeric)
        }
        BuiltinFn::NumericFn(_) => (&[ExprType::Numeric], ExprType::Numeric),
        // 戻り値型は TIMESTAMP（D8 の暫定。TIMESTAMPTZ 型の実装時に切り替える）。
        BuiltinFn::ClockTimestamp => (&[], ExprType::Timestamp),
        BuiltinFn::TextCompare(_, _) => (&[ExprType::Text, ExprType::Text], ExprType::Bool),
        BuiltinFn::Cast(c) => {
            use crate::sql::cast_value::{CastDst, CastSrc};
            let args: &'static [ExprType] = match c.from {
                CastSrc::Int2
                | CastSrc::Int4
                | CastSrc::Int8
                | CastSrc::Float4
                | CastSrc::Float8 => &[ExprType::Scalar],
                CastSrc::Numeric => &[ExprType::Numeric],
                CastSrc::Bool => &[ExprType::Bool],
                CastSrc::Text => &[ExprType::Text],
                CastSrc::Date => &[ExprType::Date],
                CastSrc::Time => &[ExprType::Time],
                CastSrc::Timestamp => &[ExprType::Timestamp],
                CastSrc::TimestampTz => &[ExprType::TimestampTz],
                CastSrc::Interval => &[ExprType::Interval],
                CastSrc::Json => &[ExprType::JsonText],
                CastSrc::Jsonb => &[ExprType::Json],
                CastSrc::Uuid => &[ExprType::Uuid],
                CastSrc::Bytea => &[ExprType::Bytea],
                CastSrc::Oid => &[ExprType::Oid],
                CastSrc::Reg(k) => match k {
                    crate::oid_value::RegKind::Type => {
                        &[ExprType::Reg(crate::oid_value::RegKind::Type)]
                    }
                    crate::oid_value::RegKind::Proc => {
                        &[ExprType::Reg(crate::oid_value::RegKind::Proc)]
                    }
                    crate::oid_value::RegKind::Namespace => {
                        &[ExprType::Reg(crate::oid_value::RegKind::Namespace)]
                    }
                },
                CastSrc::Array(_) => &[ExprType::Array],
            };
            let ret = match c.to {
                CastDst::Int2
                | CastDst::Int4
                | CastDst::Int8
                | CastDst::Float4
                | CastDst::Float8 => ExprType::Scalar,
                CastDst::Numeric(_) => ExprType::Numeric,
                CastDst::Bool => ExprType::Bool,
                CastDst::Text | CastDst::Varchar(_) | CastDst::Bpchar(_) => ExprType::Text,
                CastDst::Date => ExprType::Date,
                CastDst::Time => ExprType::Time,
                CastDst::Timestamp => ExprType::Timestamp,
                CastDst::TimestampTz => ExprType::TimestampTz,
                CastDst::Interval => ExprType::Interval,
                CastDst::Json => ExprType::JsonText,
                CastDst::Jsonb => ExprType::Json,
                CastDst::Uuid => ExprType::Uuid,
                CastDst::Bytea => ExprType::Bytea,
                CastDst::Oid => ExprType::Oid,
                CastDst::Reg(k) => ExprType::Reg(k),
                CastDst::Array(_) => ExprType::Array,
            };
            (args, ret)
        }
    }
}

/// [`BuiltinFn`] が定数畳み込み（`sql::expr_program::try_fold_scalar`）の対象に
/// なりうるかを判定する。行依存（`VectorRef`・行 `id`）を引数に取りうる・
/// 非決定的な関数は対象外にする。`_ =>` を使わない網羅 `match` にすることで、
/// 将来 `BuiltinFn` に variant を追加した際にここへの追随漏れをコンパイル
/// エラーとして検出できるようにする（AC3・security.md「不安全な設計」対応の
/// ための明示化）。
pub(crate) fn is_foldable_builtin(f: BuiltinFn) -> bool {
    match f {
        // Vector を引数に取る組み込みは、実引数が定数（`Number`）になることが
        // 実務上ない（`vec_norm` 等は常に `VectorRef` を受け取る）ため、
        // 畳み込み対象に含める意味がない。
        BuiltinFn::VecNorm
        | BuiltinFn::VecSum
        | BuiltinFn::VecDiv
        | BuiltinFn::VectorDims
        | BuiltinFn::BinaryQuantize
        | BuiltinFn::HammingDistance
        | BuiltinFn::JaccardDistance
        | BuiltinFn::L2Normalize
        | BuiltinFn::Subvector
        | BuiltinFn::L2Distance
        | BuiltinFn::CosineDistance
        | BuiltinFn::InnerProduct
        | BuiltinFn::L1Distance => false,
        BuiltinFn::Abs
        | BuiltinFn::Round1
        | BuiltinFn::Round2
        | BuiltinFn::Trunc1
        | BuiltinFn::Trunc2
        | BuiltinFn::Floor
        | BuiltinFn::Ceil
        | BuiltinFn::Mod
        | BuiltinFn::Power
        | BuiltinFn::Sqrt
        | BuiltinFn::Ln
        | BuiltinFn::Log1
        | BuiltinFn::Log2
        | BuiltinFn::Exp
        | BuiltinFn::Sign => true,
        // Issue #919・SQL-26: 文字列組み込みは `try_fold_scalar`
        // （`FoldedConst::Scalar`/`Bool` のみを表現できる型）の畳み込み対象に
        // 含めない。正しさには影響しない（§3-8 は対象外事項）。
        BuiltinFn::Lower
        | BuiltinFn::Upper
        | BuiltinFn::Md5
        | BuiltinFn::Length
        | BuiltinFn::Substr2
        | BuiltinFn::Substr3
        | BuiltinFn::Lpad2
        | BuiltinFn::Lpad3
        | BuiltinFn::TsHeadline2(_)
        | BuiltinFn::TsHeadline3(_)
        | BuiltinFn::Rpad2
        | BuiltinFn::Rpad3
        | BuiltinFn::SplitPart
        | BuiltinFn::Concat2
        | BuiltinFn::TextConcat
        | BuiltinFn::Trim
        | BuiltinFn::Replace
        | BuiltinFn::Position
        | BuiltinFn::Left
        | BuiltinFn::Right
        | BuiltinFn::Reverse
        | BuiltinFn::Initcap => false,
        // 対象ビヘイビア: SQL-26（Issue #920）。`sql::expr_program::FoldedConst`
        // は `Scalar`／`Bool` のみを表現できる型（文字列組み込みと同じ制約。
        // 上記コメント参照）で `DATE`／`TIMESTAMP` 値を持てないため、
        // `date_trunc`／`DateToTimestamp`（戻り値が `Timestamp`／`Date`）は
        // 畳み込み対象に含めない。`date_part`（戻り値は `Scalar`）も対称性の
        // ため同様に対象外とする。正しさには影響しない（defer-on-error で
        // 実行時に評価される。対象外事項として `docs/design/
        // datetime-scalar-functions.md` に記録）。
        BuiltinFn::DatePart(_)
        | BuiltinFn::TimePart(_)
        | BuiltinFn::IntervalPart(_)
        | BuiltinFn::IntervalTrunc(_)
        | BuiltinFn::JustifyHours
        | BuiltinFn::JustifyDays
        | BuiltinFn::JustifyInterval
        | BuiltinFn::DatePartTz(_)
        | BuiltinFn::DateTruncTz(_)
        | BuiltinFn::DateTruncTzZone(_)
        | BuiltinFn::TimestampToTstz
        | BuiltinFn::TstzToTimestamp
        | BuiltinFn::DateToTstz
        | BuiltinFn::TstzToDate
        | BuiltinFn::AtZoneToTstz
        | BuiltinFn::AtZoneToTimestamp
        | BuiltinFn::AtLocalToTstz
        | BuiltinFn::DateTrunc(_)
        | BuiltinFn::DateToTimestamp
        | BuiltinFn::BpcharToText => false,
        // 非決定的（呼び出しごとに値が変わる）ため畳み込まない（SQL-37・Issue #1586）。
        BuiltinFn::ClockTimestamp => false,
        // 引数が TEXT のため畳み込み表現（`Scalar`／`Bool` のみ）に載らない。
        BuiltinFn::TextCompare(_, _) => false,
        // 値変換（Issue #1591）は `FoldedConst`（`Scalar`／`Bool` のみ）で表せない結果も返し、
        // 範囲外・形式不正は評価時のエラーで defer-on-error にする必要があるため畳み込まない。
        BuiltinFn::Cast(_) => false,
        // Issue #1539・SQL-42: 型付き算術は `Binary` と同じく `Scalar` を返す純関数で、
        // 0 除算・オーバーフローは defer-on-error（畳み込み失敗時は実行時に評価）。
        BuiltinFn::TypedArith(_, _) => true,
        // 正確な中間値は運び手（`Numeric`）になりうる。
        BuiltinFn::ConditionInt8Arith { exact, .. } => !exact,
        // Issue #2881: 運び手（`Numeric`）を返しうるため `FoldedConst`（`Scalar`／`Bool` のみ）で表せない。
        BuiltinFn::ExactIntArith(_, _) | BuiltinFn::ExactIntCompare(_) => false,
        // NUMERIC を `FoldedConst`（`Scalar`／`Bool` のみ）で表せないため畳み込まない。
        BuiltinFn::NumericArith(_) | BuiltinFn::NumericCompare(_) | BuiltinFn::NumericFn(_) => {
            false
        }
        // `FoldedConst` に `oid` が無いため畳み込まない。
        BuiltinFn::OidCompare(_) => false,
    }
}

/// 組み込み関数の arity（[`builtin_signature`] が返す引数個数）の上限。
/// 固定引数の実行時バッファの大きさであり、利用者に見える引数上限ではない
/// （それは [`builtin_call_arity`] の表と [`MAX_FUNCTION_CALL_ARGS`] が決める。
/// 可変長の `concat` は `Concat2` の左畳み込みに展開されるのでこのバッファを使わない）。
/// `sql::expr_program::ExprStep::Builtin` の実行時、この上限個数の固定配列
/// （ヒープ確保なし）へ引数を積んでから [`apply_builtin`] を呼ぶために使う
/// （追加 `Vec` 確保の排除）。新しい組み込み関数を
/// 追加してこの上限を超える arity になる場合はここも合わせて引き上げる
/// （`builtin_arities_fit_max_arity` で全 [`BuiltinFn`] 網羅的に検証する）。
pub(crate) const MAX_BUILTIN_ARITY: usize = 3;

/// 組み込み関数 1 つの引数個数の範囲（`min..=max`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BuiltinArity {
    pub min: usize,
    pub max: usize,
}

/// 組み込み関数ごとの引数個数表（SQL-65 (3)・Issue #1910）。大小は無視する。
/// `bind_call`・`validate_closed_expr` が個数照合の唯一の判定元として引く。
/// jsonb・json・配列・jsonpath 関数とスキーマ関数は各モジュールが個数を検査するため
/// 表に載せず `None` を返す（後段へ回す。黙って通すのではなく各モジュールが fail-closed）。
pub(crate) fn builtin_call_arity(name: &str) -> Option<BuiltinArity> {
    let fixed = |min, max| Some(BuiltinArity { min, max });
    match name.to_ascii_lowercase().as_str() {
        "concat" => fixed(1, MAX_FUNCTION_CALL_ARGS),
        "greatest" | "least" => fixed(1, MAX_FUNCTION_CALL_ARGS),
        "substr" => fixed(2, 3),
        "lpad" | "rpad" => fixed(2, 3),
        "ts_headline" => fixed(2, 3),
        "round" => fixed(1, 2),
        "log" => fixed(1, 2),
        "trunc" => fixed(1, 2),
        "date_part" => fixed(2, 2),
        "date_trunc" => fixed(2, 3),
        "timezone" => fixed(1, 2),
        "now" | "transaction_timestamp" | "statement_timestamp" => fixed(0, 0),
        _ => {
            let f = builtin_from_name(name)?;
            let n = builtin_signature(f).0.len();
            fixed(n, n)
        }
    }
}

/// 表を引いて引数個数を照合する。表にない名前は `Ok(())`（後段が判定する）、
/// 範囲外は `42883`。
fn check_builtin_arity(name: &str, n: usize) -> Result<(), SqlSurfaceError> {
    if let Some(a) = builtin_call_arity(name) {
        if n < a.min || n > a.max {
            return Err(SqlSurfaceError::undefined_function(format!(
                "function {name} has wrong number of arguments: got {n}"
            )));
        }
    }
    Ok(())
}

/// `WHERE`・`ORDER BY` の既存許可名（`allowlist::is_allowed_where_predicate_name`
/// 等）・組み込み関数名・集計関数名（`allowlist::is_aggregate_function_name`。
/// TASK-166・SQL-13）と衝突する UDF 名を拒否するための一覧。名前空間を一本化する
/// ことで「同じ字面が場所により異なる意味を持つ」曖昧さを構造的に排除する
/// （集計関数名を含めないと `CREATE FUNCTION min(...)` が成功したまま
/// `SELECT min(id)` が集計として実行され、当該 UDF が呼び出し不能になる）。
/// 組み込み関数を足すときは `sql::pg_catalog_name` の許可表も見る。
pub(crate) fn is_reserved_function_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    // `CASE`／`COALESCE`／`NULLIF`（SQL-26・Issue #921）は式文法の専用ノードとして解析されるため、
    // 同名の UDF を許すと呼び出し不能な定義が登録できてしまう（`CASE` は `'('` の有無を見ず文脈的
    // キーワードとして消費され、`case(...)` は `42601` になる。上の `min`/集計と同じ理由）。
    //
    // `ANY`／`SOME`／`ALL`（Issue #1603・TABLE-35）は量化比較の量化子として構文解析され、量化子の位置以外の
    // 関数呼び出し形は `42601` で拒否される。同名の UDF を許すと呼び出せない定義が登録でき、既存の
    // 同名 UDF の呼び出しも壊れるため予約する（`docs/design/implementation-status.md` の Issue #1603 節）。
    matches!(
        upper.as_str(),
        "VISIBLE"
            | "HYBRID_RRF"
            | "HYBRID"
            | "CASE"
            | "COALESCE"
            | "NULLIF"
            | "CAST"
            | "ANY"
            | "SOME"
            | "ALL"
            // `nextval`／`currval`（TABLE-24・Issue #1690）は INSERT の VALUES・列 DEFAULT の
            // 構文形としてだけ解釈される。同名の UDF を許すと呼び出せない定義が登録できてしまう。
            | "NEXTVAL"
            | "CURRVAL"
            // `setval`／`lastval`（TABLE-24・Issue #1691）は単独の `SELECT` 形としてだけ解釈される。
            | "SETVAL"
            | "LASTVAL"
            // `current_schema`／`current_schemas`（TABLE-27 (7)・Issue #1718）は `SELECT` の専用束縛
            // （FROM の有無を問わない）。同名の UDF を許すと呼び出せない定義が登録できる（互換性変更）。
            | "CURRENT_SCHEMA"
            | "CURRENT_SCHEMAS"
            // 接続情報・設定の関数（Issue #4528）。同じ理由で予約する（互換性変更）。
            | "VERSION"
            | "CURRENT_DATABASE"
            | "CURRENT_SETTING"
            | "SET_CONFIG"
            // 接続先の判定に使う関数（Issue #4529。互換性変更）。
            | "PG_IS_IN_RECOVERY"
    ) || is_builtin_function_name(name)
        // アドバイザリロック（Issue #4531。提供しない形も予約する。互換性変更）。
        || crate::sql::advisory_lock_fn::is_function_name(name)
        || crate::sql::allowlist::is_aggregate_function_name(name)
}

/// セッション内で登録された宣言的 UDF 1 件。本体は構文段の [`Expr`]（パラメータ参照は
/// [`Expr::Ident`] のまま。呼び出し側で束縛するたびインライン展開する）。
#[derive(Debug, Clone, PartialEq)]
pub struct UdfDefinition {
    pub params: Vec<String>,
    /// パラメータごとの型注釈（SQL-66 (1)・TASK-309・Issue #1915）。`params` と同じ長さで、
    /// `None` は型なし宣言（SQL-9 の従来形。呼び出し時に型検査・変換をしない）。型修飾子は
    /// 関数シグネチャでは意味を持たないため構文段で正規化済み（`varchar(n)` → `varchar` 等）。
    ///
    /// **Issue #1915 で追加した破壊的変更（BREAKING CHANGE）**: pub フィールド追加。
    pub param_types: Vec<Option<crate::sql::cast::CastType>>,
    /// `RETURNS <型>` で宣言された戻り値型（SQL-66 (1)・TASK-309・Issue #1916）。`None` は句なし
    /// （従来形。本体の結果をそのまま返す）。`Some` のときは定義時に本体の型が代入変換できることを
    /// 検査済みで、呼び出し時は本体の結果をこの型へ変換して返す。型修飾子は構文段で正規化済み。
    ///
    /// **Issue #1916 で追加した破壊的変更（BREAKING CHANGE）**: pub フィールド追加。
    pub return_type: Option<crate::sql::cast::CastType>,
    pub body: Expr,
    /// 本体の算術の計算の版（Issue #4647）。呼び出しの展開（[`bind_call`]）が本体の束縛に使う。
    ///
    /// **Issue #4647 で追加した破壊的変更（BREAKING CHANGE）**: pub フィールド追加。
    pub arith: ExprArith,
}

/// セッション単位の UDF レジストリ（`sql::mode::SessionState` が保持する）。
/// `CREATE FUNCTION` による同名の再定義は許可しない（`42723`）。置換は `CREATE OR REPLACE FUNCTION`
/// （Issue #1917。シグネチャ・引数名・戻り値型が同じ場合だけ。[`prepare_function_replacement`]）、
/// 削除は `DROP FUNCTION`（#1920）だけが [`Self::remove`] で行う。
/// 永続化（#1920）後も、レジストリは RLS-8 と同じ「認証済みテナントの接続単位」の外へ漏れない構造を
/// 保つ（カタログは自テナントの scope でしか引けず、セッションへのロードは #1921 が担う）。
///
/// `PartialEq` は手動実装する（`wasm` マップの値 `Arc<dyn WasmUdfBackend>` が
/// `dyn` 型のため構造的な `derive` を導出できない。宣言的 UDF 定義は構造等価、
/// WASM UDF は名前一致かつ `Arc::ptr_eq` で判定する）。
#[derive(Debug, Clone, Default)]
pub struct UdfRegistry {
    defs: std::collections::BTreeMap<String, UdfDefinition>,
    /// TASK-149（EXT-5, EXT-6）: WASM UDF のセッション単位レジストリ。宣言的 UDF
    /// （`defs`）とは別の名前空間ではなく同一の名前空間を共有する（衝突検査は
    /// [`define_wasm_function`]・[`define_function`] の双方が
    /// [`is_name_taken`] を通して行う）。
    wasm: std::collections::BTreeMap<String, Arc<dyn WasmUdfBackend>>,
    /// SQL-66（Issue #1921）: UDF カタログからロードした宣言的 UDF の名前（小文字化済みのキー）。
    /// セッション内で作った定義と区別するための出所（provenance）で、ロード時の衝突判定と
    /// refresh 時の入れ替え（カタログ由来だけを消して入れ直す）に使う。
    catalog_names: std::collections::BTreeSet<String>,
    /// カタログ由来の登録を束縛したテナント（scope）。refresh で ctx のテナントが異なれば
    /// 何もロードせずカタログ由来を全部消す（他テナントの定義を見せない。P0）。
    catalog_scope: Option<Box<str>>,
    /// ロード時に読んだ UDF カタログの世代（`Storage` のテナント単位の世代）。
    catalog_binding: CatalogBinding,
    /// `LANGUAGE sql|plpgsql` の関数（Issue #2218・SQL-67）。宣言的 UDF（`defs`）・WASM UDF と同じ
    /// 名前空間を共有し、出所管理（`catalog_names`）も共通。式のインライン展開はせず、呼び出し時に
    /// `core::routine_call` が本体を実行する。
    routines: std::collections::BTreeMap<String, Arc<RoutineDefinition>>,
}

/// `LANGUAGE sql|plpgsql` の関数の戻り値の形（Issue #2220）。スカラー位置の呼び出し
/// （`sql::routine_fold`）は `Scalar` だけを起動し、`Set` は `FROM` 句の呼び出し
/// （`core::function_scan_exec`）だけが起動する。形を enum にして、集合返却をスカラーとして
/// 起動する経路をコンパイル時に作れなくする。
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum RoutineReturn {
    /// `RETURNS <型>`。
    Scalar(crate::sql::cast::CastType),
    /// `RETURNS trigger`（通常の関数としては呼べない）。
    Trigger,
    /// `RETURNS SETOF <スカラー>`（名前なし 1 列）または `RETURNS TABLE (...)`（名前付き列）。
    Set(Vec<(Option<String>, crate::sql::cast::CastType)>),
}

/// `LANGUAGE sql|plpgsql` の関数 1 件の呼び出しに必要な定義（Issue #2218）。UDF カタログの行から
/// 復元し、本体は原文のまま保持する（解析は呼び出し時。設計記録 `plpgsql-subset.md` の D2）。
/// 引数は全て名前付き・型付きで、型修飾子は構文段で正規化済み。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RoutineDefinition {
    pub(crate) params: Vec<String>,
    pub(crate) param_types: Vec<crate::sql::cast::CastType>,
    pub(crate) ret: RoutineReturn,
    pub(crate) language: crate::catalog::function::FunctionLanguage,
    pub(crate) attrs: crate::catalog::function::FunctionAttributes,
    pub(crate) body_source: String,
}

/// カタログ由来の登録の出所。`Txn` は write txn から読んだ状態で、確定済みカタログの世代を持たない
/// （確定済みの refresh は `Txn` の間は何も読まない）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum CatalogBinding {
    /// 確定済みカタログの世代 `generation` で読んだ。
    Committed { generation: u64 },
    /// write txn から読んだ（未確定の関数 DDL を含みうる）。
    Txn,
    /// 未完了。次の確定済みカタログの refresh が必ず読み直す。
    #[default]
    Stale,
}

impl PartialEq for UdfRegistry {
    fn eq(&self, other: &Self) -> bool {
        if self.defs != other.defs
            || self.wasm.len() != other.wasm.len()
            || self.routines != other.routines
            || self.catalog_names != other.catalog_names
            || self.catalog_scope != other.catalog_scope
            || self.catalog_binding != other.catalog_binding
        {
            return false;
        }
        self.wasm.iter().all(|(name, backend)| {
            other
                .wasm
                .get(name)
                .is_some_and(|other_backend| Arc::ptr_eq(backend, other_backend))
        })
    }
}

impl UdfRegistry {
    pub fn get(&self, name: &str) -> Option<&UdfDefinition> {
        self.defs.get(&name.to_ascii_lowercase())
    }

    /// 登録済みの WASM UDF バックエンドを名前で引く（`bind_call` の解決経路から
    /// 呼ばれる。存在しない場合は `None`）。
    pub fn get_wasm(&self, name: &str) -> Option<&Arc<dyn WasmUdfBackend>> {
        self.wasm.get(&name.to_ascii_lowercase())
    }

    pub fn len(&self) -> usize {
        self.defs.len() + self.wasm.len() + self.routines.len()
    }

    pub fn is_empty(&self) -> bool {
        self.defs.is_empty() && self.wasm.is_empty() && self.routines.is_empty()
    }

    /// 登録済みの関数名（小文字）。OID 別名型の解決が「UDF 名は未対応」と「不在」を分けるために使う。
    pub(crate) fn lowercase_names(&self) -> Vec<String> {
        self.defs
            .keys()
            .chain(self.wasm.keys())
            .chain(self.routines.keys())
            .cloned()
            .collect()
    }

    /// `LANGUAGE sql|plpgsql` の関数を名前で引く（Issue #2218。`core::routine_call` と
    /// `sql::const_select` の呼び出し位置の畳み込みが使う）。
    pub(crate) fn get_routine(&self, name: &str) -> Option<&Arc<RoutineDefinition>> {
        self.routines.get(&name.to_ascii_lowercase())
    }

    /// ルーチンを 1 件登録する（呼び出し側が名前の衝突を検査済み。`sql::udf_load`・
    /// `sql::udf_ddl` が使う）。
    pub(crate) fn insert_routine(&mut self, name: &str, def: RoutineDefinition) {
        self.routines
            .insert(name.to_ascii_lowercase(), Arc::new(def));
    }

    /// 宣言的 UDF・WASM UDF を名前（大文字小文字を区別しない）で削除し、削除したら `true`
    /// （`DROP FUNCTION` から呼ばれる。同じ名前空間を共有するため両方の表から外す）。
    pub(crate) fn remove(&mut self, name: &str) -> bool {
        let lower = name.to_ascii_lowercase();
        self.catalog_names.remove(&lower);
        let a = self.defs.remove(&lower).is_some();
        let b = self.wasm.remove(&lower).is_some();
        let c = self.routines.remove(&lower).is_some();
        a || b || c
    }

    /// `name` の登録が UDF カタログ由来か（永続定義の依存検査・ロード時の衝突判定に使う）。
    pub(crate) fn is_catalog_origin(&self, name: &str) -> bool {
        self.catalog_names.contains(&name.to_ascii_lowercase())
    }

    /// カタログバケットの件数（カタログ由来として登録されている件数。上限は
    /// `catalog::function::MAX_FUNCTIONS`）。
    pub(crate) fn catalog_entry_count(&self) -> usize {
        self.catalog_names.len()
    }

    /// セッション限定バケットの件数（カタログ由来でない宣言的・WASM・ルーチンの合計。上限は
    /// [`MAX_SESSION_UDFS`]）。`catalog_names` ⊆ 登録キーの不変条件に基づく差分で、
    /// 念のため `saturating_sub` でアンダーフローを避ける。
    pub(crate) fn session_local_count(&self) -> usize {
        self.len().saturating_sub(self.catalog_names.len())
    }

    /// 既に登録済みの `name` をカタログ由来として印付けする（`sql::udf_load`・
    /// `sql::udf_ddl::execute_create_function_persistent` から。未登録の名前は無視する）。
    pub(crate) fn mark_catalog_origin(&mut self, name: &str) {
        let lower = name.to_ascii_lowercase();
        if self.defs.contains_key(&lower) || self.routines.contains_key(&lower) {
            self.catalog_names.insert(lower);
        }
    }

    /// カタログ由来の登録を全部消す（リロード・refresh 失敗時・テナント不一致時）。
    /// セッション内由来・WASM UDF は残す。束縛した scope と世代は呼び出し側が管理する。
    pub(crate) fn remove_catalog_entries(&mut self) {
        for name in std::mem::take(&mut self.catalog_names) {
            self.defs.remove(&name);
            self.routines.remove(&name);
        }
    }

    /// セッション内で作った宣言的 UDF・ルーチンを消す（`DISCARD ALL`。Issue #3545）。カタログ由来
    /// （永続オブジェクトで `refresh` が入れ直す）とホストが登録した WASM UDF は残す。
    pub(crate) fn discard_session_defined(&mut self) {
        let keep = &self.catalog_names;
        self.defs.retain(|name, _| keep.contains(name));
        self.routines.retain(|name, _| keep.contains(name));
    }

    /// カタログ由来の登録を束縛した scope（未ロードなら `None`）。
    pub(crate) fn catalog_scope(&self) -> Option<&str> {
        self.catalog_scope.as_deref()
    }

    /// カタログ由来の登録の出所（確定済みの世代・write txn・未完了）。
    pub(crate) fn catalog_binding(&self) -> CatalogBinding {
        self.catalog_binding
    }

    /// カタログ由来の登録を束縛する scope と出所を記録する。
    pub(crate) fn set_catalog_binding(&mut self, scope: Option<&str>, binding: CatalogBinding) {
        self.catalog_scope = scope.map(Into::into);
        self.catalog_binding = binding;
    }

    /// 出所を「未完了」にする（次の確定済みカタログの refresh が必ず読み直す）。
    pub(crate) fn mark_catalog_stale(&mut self) {
        self.catalog_binding = CatalogBinding::Stale;
    }

    /// 登録が write txn（未確定の変更を含む）から読まれたものか。
    pub(crate) fn catalog_is_txn_bound(&self) -> bool {
        self.catalog_binding == CatalogBinding::Txn
    }

    /// 名前空間（組み込み・宣言的 UDF・WASM UDF を横断した名前）が既に使われて
    /// いるかを判定する（[`define_function`]・[`define_wasm_function`] が共有する
    /// 衝突検査）。
    pub(crate) fn is_name_taken(&self, lower: &str) -> bool {
        self.defs.contains_key(lower)
            || self.wasm.contains_key(lower)
            || self.routines.contains_key(lower)
    }
}

/// `CREATE FUNCTION <name>(<params>) AS <body>` を検証してセッションのレジストリへ
/// 登録する（`core.rs::EngineCore::execute_sql_in_session` の `CreateFunction` 分岐から
/// 呼ばれる）。検証→登録の順を守り、失敗時は `registry` を一切変更しない
/// （部分更新＝黙った既定化を防ぐ。`sql::mode::SessionState::set_search_mode` と
/// 同方針）。
///
/// 検証項目: 名前・パラメータ名が `catalog::validate_identifier` に適合、パラメータ
/// 重複なし、パラメータ数が [`MAX_UDF_PARAMS`] 以内、名前が組み込み・既存許可名と
/// 非衝突、同名の再定義でないこと、セッション限定の UDF 数が [`MAX_SESSION_UDFS`] 未満、
/// 本体式がパラメータ参照・数値リテラル・算術/比較演算子・組み込み関数・登録済み
/// UDF 呼び出しのみで構成される（列参照は拒否＝閉じた関数。束縛は `schema: None`
/// で行うため、列名を参照すると `bind_expr` が `22000` を返す）。
pub fn define_function(
    registry: &mut UdfRegistry,
    name: &str,
    params: &[String],
    body: &Expr,
) -> Result<(), SqlSurfaceError> {
    let untyped = vec![None; params.len()];
    define_function_with_types(registry, name, params, &untyped, body)
}

/// [`define_function`] の型注釈つき版（SQL-66 (1)・TASK-309・Issue #1915）。
/// 公開の登録 API（SQL の `CREATE FUNCTION` は `sql::udf_ddl` がカタログへ永続化するため通らない）。
/// `param_types` は `params` と同じ長さでなければならず（不一致は `42601`）、型を持つ
/// パラメータは式の型を持つ型（[`crate::sql::cast::CastType::expr_type`] が `Some`）に
/// 限る（対応する要素型の無い配列は定義時に `0A000`。呼び出しまで遅らせない）。
/// 本体の型検査は行わない（RETURNS と併せて別 Issue の担当）。検証→登録の順は
/// [`define_function`] と同じで、失敗時は `registry` を変更しない。
pub fn define_function_with_types(
    registry: &mut UdfRegistry,
    name: &str,
    params: &[String],
    param_types: &[Option<crate::sql::cast::CastType>],
    body: &Expr,
) -> Result<(), SqlSurfaceError> {
    define_function_with_signature(registry, name, params, param_types, None, body)
}

/// [`define_function_with_types`] の `RETURNS` つき版（SQL-66 (1)・TASK-309・Issue #1916）。
/// `return_type` が `Some` のとき、定義の時点で本体の式の型を RETURNS の型へ代入変換できるかを
/// 検査し、できなければ `42P13`、静的に決められない組み合わせは `0A000`（fail-closed）で拒否する。
/// RETURNS は本体の型を静的に決める必要があるため、引数が 1 個以上あって型なしの関数には付けられない
/// （`0A000`。構文段でも拒否済みの二重防御）。検査はレジストリを変更せず、失敗時は何も登録しない。
/// `core.rs::EngineCore::execute_sql_in_session` の `CreateFunction` 分岐が呼ぶ。
pub fn define_function_with_signature(
    registry: &mut UdfRegistry,
    name: &str,
    params: &[String],
    param_types: &[Option<crate::sql::cast::CastType>],
    return_type: Option<&crate::sql::cast::CastType>,
    body: &Expr,
) -> Result<(), SqlSurfaceError> {
    let prepared = prepare_function_with_signature(
        registry,
        name,
        params,
        param_types,
        return_type,
        body,
        ExprArith::NEW_STORED_DEFINITION,
    )?;
    commit_function_definition(registry, prepared);
    Ok(())
}

/// [`define_function_with_signature`] の検証部（レジストリは変更しない）。`CREATE FUNCTION` と
/// `CREATE OR REPLACE FUNCTION`（[`prepare_function_replacement`]）が共有する。`arith` は本体の計算の版
/// （新しい定義は [`ExprArith::NEW_STORED_DEFINITION`]、保存済みの定義は記録の版）。
pub(crate) fn prepare_function_with_signature(
    registry: &UdfRegistry,
    name: &str,
    params: &[String],
    param_types: &[Option<crate::sql::cast::CastType>],
    return_type: Option<&crate::sql::cast::CastType>,
    body: &Expr,
    arith: ExprArith,
) -> Result<PreparedUdf, SqlSurfaceError> {
    prepare_function_with_signature_inner(
        registry,
        name,
        params,
        param_types,
        return_type,
        body,
        arith,
        UdfCapacity::SessionLocal,
        None,
    )
}

/// [`prepare_function_with_signature`] のカタログバケット版（UDF カタログのロード
/// `sql::udf_load` から。カタログ由来の件数を `MAX_FUNCTIONS` で数える）。
pub(crate) fn prepare_function_for_catalog_load(
    registry: &UdfRegistry,
    name: &str,
    params: &[String],
    param_types: &[Option<crate::sql::cast::CastType>],
    return_type: Option<&crate::sql::cast::CastType>,
    body: &Expr,
    arith: ExprArith,
) -> Result<PreparedUdf, SqlSurfaceError> {
    prepare_function_with_signature_inner(
        registry,
        name,
        params,
        param_types,
        return_type,
        body,
        arith,
        UdfCapacity::Catalog,
        None,
    )
}

/// [`prepare_function_with_signature`] に、セッション内の重複判定の直後（容量・引数数・本体の検証より
/// 前）で走る先行検査 `precheck` を足した版。永続 DDL（`sql::udf_ddl`）がカタログ側の重複・件数上限を
/// 判定順どおりに差し込むために使う。`precheck` の失敗はそのまま返り、レジストリは変更しない。
#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_function_with_signature_prechecked(
    registry: &UdfRegistry,
    name: &str,
    params: &[String],
    param_types: &[Option<crate::sql::cast::CastType>],
    return_type: Option<&crate::sql::cast::CastType>,
    body: &Expr,
    arith: ExprArith,
    precheck: &dyn Fn() -> Result<(), SqlSurfaceError>,
) -> Result<PreparedUdf, SqlSurfaceError> {
    prepare_function_with_signature_inner(
        registry,
        name,
        params,
        param_types,
        return_type,
        body,
        arith,
        UdfCapacity::Catalog,
        Some(precheck),
    )
}

/// [`prepare_function_with_signature`] からレジストリ容量の上限だけを無視した版。
/// `CREATE OR REPLACE` の置換（件数が増えない）の probe に使う。
pub(crate) fn prepare_function_with_signature_ignoring_capacity(
    registry: &UdfRegistry,
    name: &str,
    params: &[String],
    param_types: &[Option<crate::sql::cast::CastType>],
    return_type: Option<&crate::sql::cast::CastType>,
    body: &Expr,
    arith: ExprArith,
) -> Result<PreparedUdf, SqlSurfaceError> {
    prepare_function_with_signature_inner(
        registry,
        name,
        params,
        param_types,
        return_type,
        body,
        arith,
        UdfCapacity::Unchecked,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn prepare_function_with_signature_inner(
    registry: &UdfRegistry,
    name: &str,
    params: &[String],
    param_types: &[Option<crate::sql::cast::CastType>],
    return_type: Option<&crate::sql::cast::CastType>,
    body: &Expr,
    arith: ExprArith,
    capacity: UdfCapacity,
    precheck: Option<&dyn Fn() -> Result<(), SqlSurfaceError>>,
) -> Result<PreparedUdf, SqlSurfaceError> {
    if param_types.len() != params.len() {
        return Err(SqlSurfaceError::unsupported(
            "function parameter type list does not match the parameter list",
        ));
    }
    for ty in param_types.iter().flatten() {
        if ty.expr_type().is_none() {
            return Err(SqlSurfaceError::feature_not_supported(format!(
                "function parameter of type {} is not supported",
                ty.pg_label()
            )));
        }
    }
    let mut prepared =
        prepare_function_definition_inner(registry, name, params, body, arith, capacity, precheck)?;
    prepared.param_types = param_types.to_vec();
    if let Some(ret) = return_type {
        if ret.expr_type().is_none() {
            return Err(SqlSurfaceError::feature_not_supported(format!(
                "function return type {} is not supported",
                ret.pg_label()
            )));
        }
        if !params.is_empty() && param_types.iter().any(Option::is_none) {
            return Err(SqlSurfaceError::feature_not_supported(
                "RETURNS requires typed function parameters",
            ));
        }
        check_function_return_type(registry, &prepared, ret)?;
        prepared.return_type = Some(ret.clone());
    }
    Ok(prepared)
}

/// `CREATE OR REPLACE FUNCTION` の検証部（レジストリは変更しない。SQL-66 (2)・Issue #1917）。
/// 呼び出し元は `sql::udf_ddl`（DDL 権限のあるセッションの永続化経路）。
///
/// 判定順: 予約・組み込み名 `42723` → WASM UDF と同名 `42723` → 先行判定（カタログに行が無ければ新規扱いで件数 `54000`。レジストリ上の有無に依らない）→ 同名の宣言的 UDF が無ければ新規作成と
/// 同じ検証（容量上限を含む）→ 引数の数・型注釈が違えば `42723`（多重定義は未対応）→ 引数名・戻り値型
/// （`None` と `Some` の違いを含む）が違えば `42P13` → 置換対象を除いたレジストリで本体を検証 → 本体が置換対象へ推移的に到達すれば `0A000`。
///
/// 最後の検査が循環の防止（DoS 対策）: `CREATE` は追記専用で循環しないが、置換は `f -> g -> f` を作れ、
/// [`bind_call`] のインライン展開と `recovery::content_hash::collect_referenced_udfs` は非巡回を
/// 前提にする。既存定義の置換は件数を増やさないため、容量の検査は新規作成のときだけ行う（設定上限を
/// 下げて再起動した DB でも既存関数の置換は通る）。戻り値は検証済みの定義（[`commit_function_definition`] が同名を上書きする）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_function_replacement(
    registry: &UdfRegistry,
    name: &str,
    params: &[String],
    param_types: &[Option<crate::sql::cast::CastType>],
    return_type: Option<&crate::sql::cast::CastType>,
    body: &Expr,
    arith: ExprArith,
    precheck: &dyn Fn() -> Result<(), SqlSurfaceError>,
) -> Result<PreparedUdf, SqlSurfaceError> {
    catalog::validate_relation_key(name)
        .map_err(|_| SqlSurfaceError::invalid_input(format!("invalid function name: {name}")))?;
    let lower = name.to_ascii_lowercase();
    if is_reserved_function_name(name) {
        return Err(SqlSurfaceError::duplicate_function(format!(
            "function name {name} collides with a built-in or reserved name"
        )));
    }
    if registry.wasm.contains_key(&lower) {
        return Err(SqlSurfaceError::duplicate_function(format!(
            "function {name} is already defined in this session"
        )));
    }
    let Some(old) = registry.defs.get(&lower) else {
        return prepare_function_with_signature_prechecked(
            registry,
            name,
            params,
            param_types,
            return_type,
            body,
            arith,
            precheck,
        );
    };
    // 置換か新規かはセッションのレジストリではなく書き込み先のカタログの行で決まる（セッション限定の
    // 同名定義・別接続が DROP した後の古いセッションでは、実際の書き込みは新規挿入になる）。先行判定は
    // カタログに行が無いときだけ件数を見るため、ここで本体検証より前に必ず呼ぶ。
    precheck()?;
    let normalized: Vec<String> = params.iter().map(|p| p.to_ascii_lowercase()).collect();
    if old.params.len() != normalized.len() || old.param_types.as_slice() != param_types {
        return Err(SqlSurfaceError::duplicate_function(format!(
            "function {name} is already defined with a different signature"
        )));
    }
    if old.params != normalized {
        return Err(SqlSurfaceError::invalid_function_definition(
            "cannot change name of input parameter",
        ));
    }
    if old.return_type.as_ref() != return_type {
        return Err(SqlSurfaceError::invalid_function_definition(
            "cannot change return type of existing function",
        ));
    }
    // 循環検査は本体の名前解決より先に行う（自己再帰は probe から自身を除くため後段では 42883 に
    // なり、契約の 0A000 とずれる）。元のレジストリと新しい本体で判定する。
    let mut visited = std::collections::BTreeSet::new();
    if expr_reaches_function(body, &lower, registry, &mut visited) {
        return Err(SqlSurfaceError::feature_not_supported(
            "recursive function definitions are not supported",
        ));
    }
    let mut probe = registry.clone();
    probe.remove(&lower);
    // 既存定義の置換は件数を増やさないため、容量の検査は省略する。
    prepare_function_with_signature_ignoring_capacity(
        &probe,
        name,
        params,
        param_types,
        return_type,
        body,
        arith,
    )
}

/// 関数名（小文字）から宣言的 UDF の本体式を引く抽象。セッションのレジストリと、カタログの最新定義
/// （`replace_function` の write txn 内の循環検査）の両方で同じ到達判定を使うための境界。
pub(crate) trait BodyLookup {
    fn body_of(&self, lower_name: &str) -> Option<&Expr>;
}

impl BodyLookup for UdfRegistry {
    fn body_of(&self, lower_name: &str) -> Option<&Expr> {
        self.defs.get(lower_name).map(|d| &d.body)
    }
}

impl BodyLookup for std::collections::BTreeMap<String, Expr> {
    fn body_of(&self, lower_name: &str) -> Option<&Expr> {
        self.get(lower_name)
    }
}

/// `body` が `defs`（小文字名 → 本体）を推移的にたどって関数 `target`（小文字）へ到達するか。
/// カタログの最新定義に対する循環検査（`sql::udf_ddl`）が呼ぶ。
pub(crate) fn body_reaches_function(body: &Expr, target: &str, defs: &dyn BodyLookup) -> bool {
    let mut visited = std::collections::BTreeSet::new();
    expr_reaches_function(body, target, defs, &mut visited)
}

/// `expr` の呼び出しが（宣言的 UDF の本体を推移的にたどって）関数 `target`（小文字）へ到達するか。
/// [`prepare_function_replacement`] の循環検査。`visited` が再訪を止めるため、レジストリ内の既存の
/// 巡回があっても必ず停止する。`Expr` の全 variant を網羅し `_ =>` を置かない（variant 追加時に
/// コンパイルエラーで検査漏れに気づく。fail-closed）。
fn expr_reaches_function(
    expr: &Expr,
    target: &str,
    registry: &dyn BodyLookup,
    visited: &mut std::collections::BTreeSet<String>,
) -> bool {
    match expr {
        Expr::Number(_)
        | Expr::Ident(_)
        | Expr::String(_)
        | Expr::Null
        | Expr::DateLiteral(_)
        | Expr::TimestampLiteral(_)
        | Expr::IntervalLiteral(_)
        | Expr::TimeLiteral(_)
        | Expr::TimestampTzLiteral { .. }
        | Expr::ValueFunction { .. } => false,
        Expr::Call { name, args } => {
            let lower = name.to_ascii_lowercase();
            if lower == target {
                return true;
            }
            if let Some(body) = registry.body_of(&lower) {
                if visited.insert(lower) && expr_reaches_function(body, target, registry, visited) {
                    return true;
                }
            }
            args.iter()
                .any(|a| expr_reaches_function(a, target, registry, visited))
        }
        Expr::Binary { lhs, rhs, .. }
        | Expr::NullIf(lhs, rhs)
        | Expr::IsDistinctFrom { lhs, rhs, .. }
        | Expr::RegexMatch {
            lhs, pattern: rhs, ..
        }
        | Expr::JsonAccess { lhs, rhs, .. }
        | Expr::VectorDistance { lhs, rhs, .. } => {
            expr_reaches_function(lhs, target, registry, visited)
                || expr_reaches_function(rhs, target, registry, visited)
        }
        Expr::Collate { expr, .. } | Expr::Cast { expr, .. } => {
            expr_reaches_function(expr, target, registry, visited)
        }
        Expr::ArrayConstructor(_) | Expr::Subscript { .. } | Expr::Quantified { .. } => expr
            .array_expr_children()
            .into_iter()
            .flatten()
            .any(|c| expr_reaches_function(c, target, registry, visited)),
        Expr::SqlJsonQuery(q) => q
            .children()
            .into_iter()
            .any(|c| expr_reaches_function(c, target, registry, visited)),
        Expr::Case {
            operand,
            whens,
            else_result,
        } => {
            operand
                .as_deref()
                .is_some_and(|o| expr_reaches_function(o, target, registry, visited))
                || whens.iter().any(|(c, r)| {
                    expr_reaches_function(c, target, registry, visited)
                        || expr_reaches_function(r, target, registry, visited)
                })
                || else_result
                    .as_deref()
                    .is_some_and(|e| expr_reaches_function(e, target, registry, visited))
        }
        Expr::Coalesce(args) => args
            .iter()
            .any(|a| expr_reaches_function(a, target, registry, visited)),
    }
}

/// `body` が（宣言的 UDF の本体を推移的にたどって）セッション限定の関数へ依存するか。セッション限定とは
/// カタログ由来でない宣言的 UDF と WASM UDF で、永続定義が依存すると別接続・再起動後に呼び出し先が
/// 無く `udf_load` が読み飛ばす。永続化経路（`sql::udf_ddl`）が書き込み前に呼んで拒否する
/// （Issue #1922。逆向き = セッション限定がカタログ関数を呼ぶのは問題ない）。
pub(crate) fn body_depends_on_session_local(body: &Expr, registry: &UdfRegistry) -> bool {
    let mut names = Vec::new();
    collect_call_names(body, &mut names);
    let mut visited = std::collections::BTreeSet::new();
    while let Some(lower) = names.pop() {
        if !visited.insert(lower.clone()) {
            continue;
        }
        // 呼び出し時（`bind_call`）と同じ `get_wasm`・`get` で名前を引く。SCHEMA 修飾の呼び出しは名前解決器が
        // 内部キー（`#<id>.<name>`）へ置き換え済みで、未修飾名は `search_path` では解決されないため、
        // 呼び出し時に解決される先と依存検査が見る先が一致する。
        if registry.get_wasm(&lower).is_some() {
            return true;
        }
        if let Some(def) = registry.get(&lower) {
            if !registry.is_catalog_origin(&lower) {
                return true;
            }
            collect_call_names(&def.body, &mut names);
        }
    }
    false
}

/// `expr` 内の関数呼び出し名（小文字）を `out` へ集める（UDF 本体は展開しない）。`Expr` の全 variant を
/// 網羅し `_ =>` を置かない（variant 追加時にコンパイルエラーで検査漏れに気づく。fail-closed）。
fn collect_call_names(expr: &Expr, out: &mut Vec<String>) {
    match expr {
        Expr::Number(_)
        | Expr::Ident(_)
        | Expr::String(_)
        | Expr::Null
        | Expr::DateLiteral(_)
        | Expr::TimestampLiteral(_)
        | Expr::IntervalLiteral(_)
        | Expr::TimeLiteral(_)
        | Expr::TimestampTzLiteral { .. }
        | Expr::ValueFunction { .. } => {}
        Expr::Call { name, args } => {
            out.push(name.to_ascii_lowercase());
            for a in args {
                collect_call_names(a, out);
            }
        }
        Expr::Binary { lhs, rhs, .. }
        | Expr::NullIf(lhs, rhs)
        | Expr::IsDistinctFrom { lhs, rhs, .. }
        | Expr::RegexMatch {
            lhs, pattern: rhs, ..
        }
        | Expr::JsonAccess { lhs, rhs, .. }
        | Expr::VectorDistance { lhs, rhs, .. } => {
            collect_call_names(lhs, out);
            collect_call_names(rhs, out);
        }
        Expr::Collate { expr, .. } | Expr::Cast { expr, .. } => collect_call_names(expr, out),
        Expr::ArrayConstructor(_) | Expr::Subscript { .. } | Expr::Quantified { .. } => {
            for c in expr.array_expr_children().into_iter().flatten() {
                collect_call_names(c, out);
            }
        }
        Expr::SqlJsonQuery(q) => {
            for c in q.children() {
                collect_call_names(c, out);
            }
        }
        Expr::Case {
            operand,
            whens,
            else_result,
        } => {
            if let Some(o) = operand.as_deref() {
                collect_call_names(o, out);
            }
            for (c, r) in whens {
                collect_call_names(c, out);
                collect_call_names(r, out);
            }
            if let Some(e) = else_result.as_deref() {
                collect_call_names(e, out);
            }
        }
        Expr::Coalesce(args) => {
            for a in args {
                collect_call_names(a, out);
            }
        }
    }
}

/// 定義の時点で、本体の式の型が RETURNS の型へ代入変換できることを検査する
/// （[`define_function_with_signature`] から呼ばれる。SQL-66 (1)・Issue #1916）。
/// 引数は宣言型の仮束縛（値は持たない。束縛だけに使い評価しない）で本体を束縛し、
/// 呼び出し時と同じ [`bind_udf_return`] を通すため、定義が通れば呼び出し時に型で失敗しない。
/// 本体の束縛エラー（未知の関数・型不一致など）はそのまま返す。
fn check_function_return_type(
    registry: &UdfRegistry,
    prepared: &PreparedUdf,
    ret: &crate::sql::cast::CastType,
) -> Result<(), SqlSurfaceError> {
    let mut params = std::collections::HashMap::new();
    let mut param_decl = std::collections::HashMap::new();
    for (pname, declared) in prepared.params.iter().zip(prepared.param_types.iter()) {
        if let Some(declared) = declared {
            let Some(ety) = declared.expr_type() else {
                return Err(SqlSurfaceError::feature_not_supported(format!(
                    "function parameter of type {} is not supported",
                    declared.pg_label()
                )));
            };
            params.insert(pname.clone(), (BoundExpr::Null, ety));
            param_decl.insert(pname.clone(), declared.clone());
        }
    }
    let mut env = BindEnv {
        schema: None,
        params,
        param_decl,
        registry,
        case_nesting: 0,
        typed_arith: prepared.arith == ExprArith::Typed,
        place: ExprPlace::condition(prepared.arith),
        clock: time_fn::current_clock(),
        collation_leaf: false,
        numeric_arith: false,
        exact_int: false,
    };
    let mut node_budget = MAX_EXPR_NODES;
    bind_udf_return(&prepared.body, ret, &mut env, &mut node_budget).map(|_| ())
}

/// 静的な型 `ty` を規則表の変換元の種別へ写す（配列は要素型つき）。
fn source_kind_of_cast_type(ty: &crate::sql::cast::CastType) -> crate::sql::cast::SourceKind {
    use crate::sql::cast::{CastType, SourceKind};
    match ty {
        CastType::Array(elem) => SourceKind::Array(Some(elem.as_ref().clone())),
        other => SourceKind::Known(other.kind()),
    }
}

/// UDF 本体 `body`（束縛結果 `bound`・型 `ty`）の変換元の静的な種別を導く。引数参照は宣言型、
/// RETURNS 付き UDF の呼び出しはその RETURNS 型、それ以外は `cast::source_cast_kind` の既存の導出。
fn udf_body_source_kind(
    body: &Expr,
    bound: &BoundExpr,
    ty: ExprType,
    env: &BindEnv<'_>,
) -> crate::sql::cast::SourceKind {
    match crate::sql::cast::strip_collate(body) {
        Expr::Ident(pn) => {
            if let Some(declared) = env.param_decl.get(pn.to_ascii_lowercase().as_str()) {
                return source_kind_of_cast_type(declared);
            }
        }
        Expr::Call { name, .. } => {
            if let Some(ret) = env.registry.get(name).and_then(|d| d.return_type.as_ref()) {
                return source_kind_of_cast_type(ret);
            }
        }
        _ => {}
    }
    crate::sql::cast::source_cast_kind(body, bound, ty, None)
}

/// RETURNS 付き UDF の本体を束縛し、戻り値型 `ret` へ代入変換して返す（定義時の型検査
/// [`check_function_return_type`] と呼び出し時の展開 [`bind_call`] が共有する唯一の経路）。
///
/// - 文字列リテラル・NULL の本体は型なしリテラルとして `ret` の入力関数で解釈する
///   （引数の [`bind_typed_udf_arg`] と同じ。形式不正は `22P02` 等）。
/// - それ以外は本体を束縛して変換元の種別を導き、代入の規則（恒等・暗黙・代入・文字列型への
///   I/O 代入）を満たさなければ `42P13`。種別を決められない数値は数値型へ Float8 として代入し、
///   文字列型・要素型不明の配列は `0A000`（描画の種別を決められないため fail-closed）。
fn bind_udf_return(
    body: &Expr,
    ret: &crate::sql::cast::CastType,
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    use crate::sql::cast::{self, CastKind, SourceKind};
    if matches!(cast::strip_collate(body), Expr::String(_) | Expr::Null) {
        return cast::bind_cast(cast::strip_collate(body), ret, env, node_budget);
    }
    let mismatch = || {
        SqlSurfaceError::invalid_function_definition(format!(
            "return type mismatch in function declared to return {}",
            ret.pg_label()
        ))
    };
    // 数値リテラルは `bind_expr_in` が Scalar で束縛する一方 `source_cast_kind` は Numeric と
    // 判定し `cast_bound_from` で対応が取れないため、引数（`bind_typed_udf_arg`）と同じく
    // リテラルの種別で代入規則を見て `bind_cast` で変換する。
    if let Expr::Number(raw) = cast::strip_collate(body) {
        let from = cast::number_literal_kind(raw);
        if !cast::is_assignment_rule(cast::cast_rule(from, ret.kind())) {
            return Err(mismatch());
        }
        return cast::bind_cast(cast::strip_collate(body), ret, env, node_budget);
    }
    let (bound, ty) = bind_expr_in(body, env, node_budget)?;
    let source = match udf_body_source_kind(body, &bound, ty, env) {
        SourceKind::Known(k) => {
            if !cast::is_assignment_rule(cast::cast_rule(k, ret.kind())) {
                return Err(mismatch());
            }
            SourceKind::Known(k)
        }
        SourceKind::Array(Some(elem)) => {
            if !cast::cast_type_assignable(&cast::CastType::Array(Box::new(elem.clone())), ret) {
                return Err(mismatch());
            }
            SourceKind::Array(Some(elem))
        }
        SourceKind::Array(None) => {
            return Err(SqlSurfaceError::feature_not_supported(
                "function body of an array type with an unknown element type is not supported",
            ))
        }
        SourceKind::UnknownNumeric => match ret.kind() {
            CastKind::Int2
            | CastKind::Int4
            | CastKind::Int8
            | CastKind::Float4
            | CastKind::Float8
            | CastKind::Numeric => SourceKind::Known(CastKind::Float8),
            CastKind::Text | CastKind::Varchar | CastKind::Bpchar => {
                return Err(SqlSurfaceError::feature_not_supported(format!(
                    "function body of a numeric type cannot be converted to {} yet",
                    ret.pg_label()
                )))
            }
            _ => return Err(mismatch()),
        },
        SourceKind::Outside | SourceKind::Bit => return Err(mismatch()),
    };
    cast::cast_bound_from(source, body, bound, ty, ret, node_budget)
}

/// 投影位置の呼び出し `f(...)` が RETURNS 付き UDF なら、その戻り値型を結果列型として返す
/// （RowDescription の型の元。[`expr_result_column_type`] が先に参照する。Issue #1916）。
fn udf_return_column_type(expr: &Expr, registry: &UdfRegistry) -> Option<ColumnType> {
    let Expr::Call { name, .. } = expr else {
        return None;
    };
    registry
        .get(name)?
        .return_type
        .as_ref()?
        .result_column_type()
}

/// [`prepare_function_definition`] が返す検証済みの定義（レジストリへ入れる直前の値。
/// `CREATE FUNCTION` の永続化経路（`sql::udf_ddl`）がカタログへ書く値の元にもなる）。
#[derive(Debug, Clone)]
pub(crate) struct PreparedUdf {
    /// 小文字化済みの関数キー（裸の名前または `#<id>.<name>`）。
    pub(crate) key: String,
    /// 小文字化済みの引数名。
    pub(crate) params: Vec<String>,
    /// 型注釈（`params` と同じ長さ。`prepare_*` は全要素 `None` で返し、型注釈つき定義だけが上書きする）。
    pub(crate) param_types: Vec<Option<crate::sql::cast::CastType>>,
    /// `RETURNS` の型（`prepare_*` は `None` で返し、[`define_function_with_signature`] だけが設定する）。
    pub(crate) return_type: Option<crate::sql::cast::CastType>,
    pub(crate) body: Expr,
    /// 本体の算術の計算の版。
    pub(crate) arith: ExprArith,
}

/// [`define_function`] の検証部（レジストリは変更しない。型なし専用。本番経路は
/// [`prepare_function_with_signature`] に統一済みで、単体テストの補助として残す）。永続化経路が「検証 → カタログ書き込み →
/// 登録」の順を守れるよう、検証と登録（[`commit_function_definition`]）を分けている。
#[cfg(test)]
pub(crate) fn prepare_function_definition(
    registry: &UdfRegistry,
    name: &str,
    params: &[String],
    body: &Expr,
    arith: ExprArith,
) -> Result<PreparedUdf, SqlSurfaceError> {
    prepare_function_definition_inner(
        registry,
        name,
        params,
        body,
        arith,
        UdfCapacity::SessionLocal,
        None,
    )
}

fn prepare_function_definition_inner(
    registry: &UdfRegistry,
    name: &str,
    params: &[String],
    body: &Expr,
    arith: ExprArith,
    capacity: UdfCapacity,
    precheck: Option<&dyn Fn() -> Result<(), SqlSurfaceError>>,
) -> Result<PreparedUdf, SqlSurfaceError> {
    // 関数名は relation キー（裸の名前、または SCHEMA 配下の内部キー `#<id>.<name>`。
    // 名前解決器が `CREATE FUNCTION s.f(` を解決した出力。TABLE-27・Issue #1717）を受理する。
    catalog::validate_relation_key(name)
        .map_err(|_| SqlSurfaceError::invalid_input(format!("invalid function name: {name}")))?;
    let lower = name.to_ascii_lowercase();
    if is_reserved_function_name(name) {
        return Err(SqlSurfaceError::duplicate_function(format!(
            "function name {name} collides with a built-in or reserved name"
        )));
    }
    if registry.is_name_taken(&lower) {
        return Err(SqlSurfaceError::duplicate_function(format!(
            "function {name} is already defined in this session"
        )));
    }
    // 呼び出し元が差し込む先行検査（カタログ側の重複・件数上限）。判定順は
    // 重複 → 件数 → 引数数 → 本体のため、引数数・本体の検証より前に置く。
    if let Some(precheck) = precheck {
        precheck()?;
    }
    match capacity {
        UdfCapacity::SessionLocal if registry.session_local_count() >= MAX_SESSION_UDFS => {
            return Err(SqlSurfaceError::payload_too_large(
                "too many functions defined in this session",
            ));
        }
        UdfCapacity::Catalog
            if registry.catalog_entry_count() >= crate::catalog::function::MAX_FUNCTIONS =>
        {
            return Err(SqlSurfaceError::payload_too_large("too many functions"));
        }
        _ => {}
    }
    if params.len() > MAX_UDF_PARAMS {
        return Err(SqlSurfaceError::payload_too_large(
            "too many function parameters",
        ));
    }
    // パラメータ名は SQL 識別子として大文字小文字を区別しない扱いに正規化する
    // （引用なし識別子の大文字小文字はどちらで書いても同一パラメータを指す）。
    // 重複検査・本体の参照検証（`validate_closed_expr`）・呼び出し時の `BindEnv`
    // キー・参照解決（`bind_expr_in`）の全経路でこの正規形（小文字）に統一する
    // ことで、`CREATE FUNCTION f(V) AS v` のような引用なし識別子の大文字小文字が
    // 経路ごとに食い違い、本体参照が誤って undefined reference 判定される不整合
    // を構造的に防ぐ。
    let mut seen = std::collections::HashSet::new();
    let mut normalized_params = Vec::with_capacity(params.len());
    for p in params {
        catalog::validate_identifier(p)
            .map_err(|_| SqlSurfaceError::invalid_input(format!("invalid parameter name: {p}")))?;
        let normalized = p.to_ascii_lowercase();
        if !seen.insert(normalized.clone()) {
            return Err(SqlSurfaceError::invalid_input(format!(
                "duplicate parameter name: {p}"
            )));
        }
        normalized_params.push(normalized);
    }

    // 本体式は列参照を持たない閉じた関数であること（`schema: None`）を確認するため
    // 束縛を試みる。パラメータは全て `Scalar` として仮束縛して型検査する
    // （呼び出し位置により実際は `Vector` を渡す UDF もありうるため、定義時点の
    // 型検査は「構造的に閉じているか（列参照・未知名の不在）」の確認に留め、
    // 型の厳密な検査は呼び出し（インライン展開）時に呼び出し元の引数型で行う）。
    let mut node_budget = MAX_EXPR_NODES;
    validate_closed_expr(body, &normalized_params, registry, &mut node_budget)?;

    Ok(PreparedUdf {
        key: lower,
        param_types: vec![None; normalized_params.len()],
        return_type: None,
        params: normalized_params,
        body: body.clone(),
        arith,
    })
}

/// 検証済みの定義をレジストリへ登録する（BTreeMap への挿入だけで失敗しない）。永続化経路では
/// カタログの commit 成功後にだけ呼ぶ（カタログで失敗したらセッションは変わらない）。
pub(crate) fn commit_function_definition(registry: &mut UdfRegistry, prepared: PreparedUdf) {
    registry.defs.insert(
        prepared.key,
        UdfDefinition {
            params: prepared.params,
            param_types: prepared.param_types,
            return_type: prepared.return_type,
            body: prepared.body,
            arith: prepared.arith,
        },
    );
}

/// 型注釈つき宣言的 UDF のパラメータへ渡す実引数 1 つを束縛し、宣言型へ変換する
/// （`bind_call` の宣言的 UDF 分岐から呼ばれる。SQL-66 (1)・TASK-309・Issue #1915）。
///
/// PostgreSQL の関数解決と同じく、型の決まった実引数は暗黙変換（規則表の `=`・`i`）だけで
/// 受理し、それ以外は `42883`。型なしリテラル（文字列・NULL）は宣言型の入力関数で解釈する
/// （形式不正は `22P02` 等）。静的に種別を決められない数値・vector は `cast_bound` の既存の
/// 判定に任せて `0A000`（fail-closed）。エラー文言は静的な型名だけを使う。
fn bind_typed_udf_arg(
    name: &str,
    arg: &Expr,
    declared: &crate::sql::cast::CastType,
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    use crate::sql::cast::{self, CastRule, SourceKind};
    let mismatch = |from: &str| {
        SqlSurfaceError::undefined_function(format!(
            "function {name} argument of type {from} cannot be implicitly converted to {}",
            declared.pg_label()
        ))
    };
    let implicit_ok = |rule: CastRule| matches!(rule, CastRule::Identity | CastRule::Implicit);
    // 型どうしの暗黙変換可否。配列どうしは `Element`（要素型の規則に従う）を返すため要素の組で見る。
    let types_implicit = |from: &cast::CastType, to: &cast::CastType| match (from, to) {
        (cast::CastType::Array(a), cast::CastType::Array(b)) => {
            implicit_ok(cast::cast_rule_types(a, b))
        }
        _ => implicit_ok(cast::cast_rule_types(from, to)),
    };
    match arg {
        Expr::String(_) | Expr::Null => cast::bind_cast(arg, declared, env, node_budget),
        Expr::Number(raw) => {
            let from = cast::number_literal_kind(raw);
            if !implicit_ok(cast::cast_rule(from, declared.kind())) {
                return Err(mismatch(from.label()));
            }
            cast::bind_cast(arg, declared, env, node_budget)
        }
        _ => {
            // 裸の識別子は BOOLEAN 列など `bind_expr_in` が拒否する列も葉として束縛できる
            // `bind_operand`（CAST の被演算子と同じ規則）で読み、暗黙変換の判定へ進める。
            let (bound, ty) = if matches!(arg, Expr::Ident(_)) {
                cast::bind_operand(arg, env, node_budget)?
            } else {
                bind_expr_in(arg, env, node_budget)?
            };
            // 型注釈つきパラメータ参照は宣言型が分かっている（束縛済み式からは数値種別を復元できない）。
            // 宣言型が同一ならそのまま渡し、異なるときは暗黙変換の可否だけ宣言型で判定して
            // 変換自体は `cast_bound` に任せる（種別不明の数値は `0A000` のまま fail-closed）。
            if let Expr::Ident(pn) = arg {
                if let Some(src) = env.param_decl.get(pn.to_ascii_lowercase().as_str()) {
                    if src == declared {
                        return Ok((bound, ty));
                    }
                    if !types_implicit(src, declared) {
                        return Err(mismatch(&src.pg_label()));
                    }
                    // 宣言型は既知なので、束縛済み定数から再推論せず宣言型を変換元として渡す。
                    let known = match src {
                        cast::CastType::Array(elem) => {
                            SourceKind::Array(Some(elem.as_ref().clone()))
                        }
                        other => SourceKind::Known(other.kind()),
                    };
                    return cast::cast_bound_from(known, arg, bound, ty, declared, node_budget);
                }
            }
            // RETURNS 付き UDF の呼び出しは、結果の型が戻り値型で静的に決まる（Issue #1916）。
            let nested_ret = match cast::strip_collate(arg) {
                Expr::Call { name: callee, .. } => {
                    env.registry.get(callee).and_then(|d| d.return_type.clone())
                }
                _ => None,
            };
            let source = match &nested_ret {
                Some(rt) => source_kind_of_cast_type(rt),
                None => cast::source_cast_kind(arg, &bound, ty, env.schema()),
            };
            match source.clone() {
                SourceKind::Known(k) => {
                    if !implicit_ok(cast::cast_rule(k, declared.kind())) {
                        return Err(mismatch(k.label()));
                    }
                }
                SourceKind::Array(Some(elem)) => {
                    let from = cast::CastType::Array(Box::new(elem));
                    if !types_implicit(&from, declared) {
                        return Err(mismatch(&from.pg_label()));
                    }
                }
                // 種別を決められない数値・要素型不明の配列・vector は `cast_bound` が判定する。
                SourceKind::Array(None)
                | SourceKind::UnknownNumeric
                | SourceKind::Outside
                | SourceKind::Bit => {}
            }
            cast::cast_bound_from(source, arg, bound, ty, declared, node_budget)
        }
    }
}

/// テスト専用: `define_function` のパラメータ名正規化（小文字化）を経由せず、
/// 呼び出し側が指定した綴りのまま `UdfDefinition` をレジストリへ直接登録する。
/// `recovery::content_hash` の直列化（`push_dml_where_predicates` の UDF 定義
/// セクション）が、`define_function` による正規化に依存せずそれ自体で大文字
/// 小文字を畳み込む契約を検証するための入口（`defs` フィールドが private のため
/// 同一モジュール内に置く）。production 経路（`define_function` 一択）はこの
/// ヘルパーを経由しない。
#[cfg(test)]
pub(crate) fn insert_raw_definition_for_test(
    registry: &mut UdfRegistry,
    name: &str,
    def: UdfDefinition,
) {
    registry.defs.insert(name.to_ascii_lowercase(), def);
}

/// 検証済みの `Arc<dyn WasmUdfBackend>` をセッションのレジストリへ登録する
/// （TASK-149、対象ビヘイビア: EXT-5, EXT-6。`sql::mode::SessionState::register_wasm_udf`
/// から呼ばれる）。名前空間・上限は宣言的 UDF（[`define_function`]）と共有する。
/// モジュールのバイト列からの登録は [`define_wasm_function_from_module`]（Issue #1926）
/// を使う。SQL 文からの定義（`CREATE FUNCTION ... LANGUAGE wasm`）は永続化設計が
/// 未確定のため範囲外（`0A000`）。
pub fn define_wasm_function(
    registry: &mut UdfRegistry,
    name: &str,
    backend: Arc<dyn WasmUdfBackend>,
) -> Result<(), SqlSurfaceError> {
    let lower = precheck_wasm_registration(registry, name)?;
    registry.wasm.insert(lower, backend);
    Ok(())
}

/// WASM 登録の前段検査（名前・予約名・同名衝突・件数上限）。成功時は小文字化した名前を返す。
/// コンパイルより前に置くことで、失敗が確定している登録で Cranelift のコンパイルを
/// 走らせない（DoS 抑制）。[`define_wasm_function`]・[`define_wasm_function_from_module`]
/// が共有する。レジストリは変更しない。
fn precheck_wasm_registration(
    registry: &UdfRegistry,
    name: &str,
) -> Result<String, SqlSurfaceError> {
    catalog::validate_identifier(name)
        .map_err(|_| SqlSurfaceError::invalid_input(format!("invalid function name: {name}")))?;
    let lower = name.to_ascii_lowercase();
    if is_reserved_function_name(name) {
        return Err(SqlSurfaceError::duplicate_function(format!(
            "function name {name} collides with a built-in or reserved name"
        )));
    }
    if registry.is_name_taken(&lower) {
        return Err(SqlSurfaceError::duplicate_function(format!(
            "function {name} is already defined in this session"
        )));
    }
    if registry.session_local_count() >= MAX_SESSION_UDFS {
        return Err(SqlSurfaceError::payload_too_large(
            "too many functions defined in this session",
        ));
    }
    Ok(lower)
}

/// 定義時点の [`WasmUdfError`] を SQLSTATE へ写像する（Issue #1926）。エラー文言は
/// `WasmUdfError` の固定英語文言のみで、モジュール内容・entry 名を含めない。
/// variant 追加をコンパイルエラーで検知できるよう `_ =>` は置かない。
fn map_wasm_define_error(err: WasmUdfError) -> SqlSurfaceError {
    match err {
        WasmUdfError::ModuleTooLarge => SqlSurfaceError::payload_too_large(err.to_string()),
        WasmUdfError::InvalidModule
        | WasmUdfError::ImportsNotAllowed
        | WasmUdfError::MissingMemoryExport
        | WasmUdfError::MissingEntryExport
        | WasmUdfError::SignatureMismatch
        | WasmUdfError::MemoryLimitExceeded => {
            SqlSurfaceError::invalid_function_definition(err.to_string())
        }
        // 定義時点では到達しない防御的経路。
        WasmUdfError::Trap(_) | WasmUdfError::Poisoned => SqlSurfaceError::Internal {
            detail: "wasm udf: unexpected error while defining function".to_string(),
        },
    }
}

/// feature 無効ビルド: モジュールを扱う経路を持たない（fail-closed。ADR 第 4 節 1）。
#[cfg(not(feature = "wasm-udf"))]
fn build_wasm_backend(
    _module_bytes: &[u8],
    _entry: &str,
    _limits: SandboxLimits,
) -> Result<Arc<dyn WasmUdfBackend>, SqlSurfaceError> {
    Err(SqlSurfaceError::feature_not_supported(
        "WASM functions are not supported in this build",
    ))
}

/// feature 有効ビルド: 検証・コンパイルは [`crate::wasm_udf::compile_wasm_udf_backend`]。
#[cfg(feature = "wasm-udf")]
fn build_wasm_backend(
    module_bytes: &[u8],
    entry: &str,
    limits: SandboxLimits,
) -> Result<Arc<dyn WasmUdfBackend>, SqlSurfaceError> {
    crate::wasm_udf::compile_wasm_udf_backend(module_bytes, entry, limits)
        .map_err(map_wasm_define_error)
}

/// WASM モジュールのバイト列を検証・コンパイルしてセッションのレジストリへ登録する
/// （Issue #1926・EXT-9 ポインタ。`SessionState::register_wasm_udf_from_module` から
/// 呼ばれる）。判定順は、feature 無効なら即 `0A000` → 名前・件数の前段検査 →
/// 宣言シグネチャの ABI 照合（`42P13`）→ コンパイル → 登録。登録だけが状態変更で、
/// それ以前の失敗はレジストリを変えない。Rust の呼び出し元からのみ到達でき、
/// SQL・wire からの登録経路は無い。
pub fn define_wasm_function_from_module(
    registry: &mut UdfRegistry,
    name: &str,
    signature: &WasmUdfSignature,
    module_bytes: &[u8],
    entry: &str,
    limits: SandboxLimits,
) -> Result<(), SqlSurfaceError> {
    if !cfg!(feature = "wasm-udf") {
        return Err(SqlSurfaceError::feature_not_supported(
            "WASM functions are not supported in this build",
        ));
    }
    let lower = precheck_wasm_registration(registry, name)?;
    check_signature_against_abi(signature).map_err(map_wasm_define_error)?;
    let backend = build_wasm_backend(module_bytes, entry, limits)?;
    registry.wasm.insert(lower, backend);
    Ok(())
}

/// UDF 本体式が「パラメータ参照・数値リテラル・演算子・組み込み関数・登録済み UDF
/// 呼び出しのみ」で構成されているかを構造的に検査する（列参照禁止＝閉じた関数）。
/// 未登録の呼び出し名・引数個数の不整合はここで拒否する（`42883`。Issue #1349）。自己参照・
/// 前方参照は、レジストリが「検証成功後にのみ挿入する」追記専用のため構造上
/// 発生し得ない（本関数の時点で `registry` に現在定義中の名前はまだ存在しない）。
fn validate_closed_expr(
    expr: &Expr,
    params: &[String],
    registry: &UdfRegistry,
    node_budget: &mut usize,
) -> Result<(), SqlSurfaceError> {
    *node_budget = node_budget.checked_sub(1).ok_or_else(|| {
        SqlSurfaceError::payload_too_large("function body expression is too large")
    })?;
    match expr {
        Expr::Number(_) => Ok(()),
        Expr::String(_) => Ok(()),
        // 照合指定（TABLE-28・Issue #1609）は内側の式を検査する（束縛段が文字列系か検査する）。
        Expr::Collate { expr, .. } => validate_closed_expr(expr, params, registry, node_budget),
        // `CAST`（SQL-47・Issue #1590）は被演算子を検査する（変換先の型名は構文段で解決済み）。
        Expr::Cast { expr, .. } => validate_closed_expr(expr, params, registry, node_budget),
        // 配列コンストラクタ・添字は UDF 本体（スキーマが無く要素型を決められない閉じた式）では
        // 受理しない（TABLE-35・Issue #1602。`0A000`）。
        Expr::ArrayConstructor(_) | Expr::Subscript { .. } | Expr::Quantified { .. } => {
            Err(SqlSurfaceError::FeatureNotSupported {
                detail: "array constructors and subscripts are not supported in a function body"
                    .to_string(),
            })
        }
        // SQL/JSON 問い合わせ関数は UDF 本体（閉じた式）では受理しない（jsonb 関数と同じ `0A000`）。
        Expr::SqlJsonQuery(_) => Err(SqlSurfaceError::FeatureNotSupported {
            detail: "SQL/JSON query functions are not supported in a function body".to_string(),
        }),
        // jsonb パス演算子は列参照を要するため、列参照を持てない関数本体では常に未対応
        // （Issue #1596。jsonb 値を受け取る関数引数型も存在しない）。
        Expr::JsonAccess { .. } => Err(SqlSurfaceError::FeatureNotSupported {
            detail: "JSON operators are not supported in a function body".to_string(),
        }),
        Expr::VectorDistance { .. } => Err(SqlSurfaceError::FeatureNotSupported {
            detail: "distance operators are not supported in a function body".to_string(),
        }),
        Expr::Ident(name) => {
            // `params` は `define_function` で正規化済み（小文字）。本体側の参照は
            // 引用なし識別子として書かれた原文字列のままなので、比較のたびに同じ
            // 正規形へそろえる（呼び出し時の `bind_expr_in` の参照解決と一貫させる）。
            if params.iter().any(|p| *p == name.to_ascii_lowercase()) {
                Ok(())
            } else {
                Err(SqlSurfaceError::invalid_input(format!(
                    "undefined reference in function body: {name}"
                )))
            }
        }
        Expr::Call { name, args } => {
            if args.len() > MAX_FUNCTION_CALL_ARGS {
                return Err(SqlSurfaceError::TooManyArguments {
                    detail: TOO_MANY_FUNCTION_ARGS_DETAIL,
                });
            }
            check_builtin_arity(name, args.len())?;
            // 呼び出し先の存在だけでなく、引数個数（組み込みは `builtin_signature`、
            // 登録済み UDF は `UdfDefinition::params.len()`）も定義時に照合する。
            // ここを素通りすると `CREATE FUNCTION f() AS vec_norm()` のような
            // 引数数不一致の関数本体が「定義時検証」という公開契約に反して登録
            // されてしまう（呼び出し時の `bind_call` 側の検査だけでは間に合わない）。
            if matches!(
                name.to_ascii_lowercase().as_str(),
                "now" | "transaction_timestamp" | "statement_timestamp"
            ) {
                // 現在時刻関数（SQL-37・Issue #1586）は 0 引数の組み込み。`clock_timestamp` は
                // 下の `builtin_from_name` 分岐で解決される。
                if !args.is_empty() {
                    return Err(SqlSurfaceError::undefined_function(format!(
                        "function {name} expects 0 argument(s), got {}",
                        args.len()
                    )));
                }
            } else if crate::sql::array_fn::is_array_fn_name(&name.to_ascii_lowercase()) {
                // 配列関数（TABLE-35・Issue #1604）。関数本体は列参照も配列コンストラクタも
                // 持てず配列型の引数も存在しないため、定義時に fail-closed で拒否する。
                return Err(SqlSurfaceError::FeatureNotSupported {
                    detail: "array functions are not supported in a function body".to_string(),
                });
            } else if crate::sql::json_fn::is_json_fn_name(&name.to_ascii_lowercase()) {
                // json 型の式を要する関数（Issue #2180）。関数本体は列参照を持てず json 型の
                // 引数も存在しないため、定義時に fail-closed で拒否する。
                return Err(SqlSurfaceError::FeatureNotSupported {
                    detail: "JSON functions are not supported in a function body".to_string(),
                });
            } else if name.eq_ignore_ascii_case("concat") {
                if args.is_empty() {
                    return Err(SqlSurfaceError::undefined_function(
                        "function concat expects at least 1 argument, got 0",
                    ));
                }
            } else if name.eq_ignore_ascii_case("substr")
                || name.eq_ignore_ascii_case("substring")
                || name.eq_ignore_ascii_case("lpad")
                || name.eq_ignore_ascii_case("rpad")
                || name.eq_ignore_ascii_case("ts_headline")
            {
                if !matches!(args.len(), 2 | 3) {
                    return Err(SqlSurfaceError::undefined_function(format!(
                        "function {name} expects 2 or 3 arguments, got {}",
                        args.len()
                    )));
                }
            } else if name.eq_ignore_ascii_case("date_part")
                || name.eq_ignore_ascii_case("date_trunc")
            {
                // 対象ビヘイビア: SQL-26（Issue #920）。field／unit の解決は
                // 呼び出し時（`bind_call`）に第 1 引数が Text リテラルか検査する
                // ため、定義時はここで arity（常に 2）のみ検査する。
                let max = if name.eq_ignore_ascii_case("date_trunc") {
                    3
                } else {
                    2
                };
                if !(2..=max).contains(&args.len()) {
                    return Err(SqlSurfaceError::undefined_function(format!(
                        "function {name} expects 2 argument(s), got {}",
                        args.len()
                    )));
                }
            } else if name.eq_ignore_ascii_case("timezone") {
                // `timezone(zone, x)`／`timezone(x)`（Issue #1576）。型の検査は呼び出し時に行う。
                if !(1..=2).contains(&args.len()) {
                    return Err(SqlSurfaceError::undefined_function(format!(
                        "function {name} expects 1 or 2 argument(s), got {}",
                        args.len()
                    )));
                }
            } else if name.eq_ignore_ascii_case("greatest") || name.eq_ignore_ascii_case("least") {
                // `greatest`／`least`（SQL-65・Issue #1909）。個数は上の `check_builtin_arity` が
                // 照合済みで、型の統一検査は呼び出し時（`bind_min_max`）が行う。
            } else if name.eq_ignore_ascii_case("round")
                || name.eq_ignore_ascii_case("trunc")
                || name.eq_ignore_ascii_case("log")
            {
                // `round`／`trunc`／`log`（Issue #1907・#1908）は arity オーバーロード（1／2 引数）。他の組み込みと
                // 異なり単一の `BuiltinFn` に定まらないため、ここでは引数個数の
                // 妥当性のみ検査する（実際の variant 解決は呼び出し時の
                // `bind_call` が行う）。
                if !(1..=2).contains(&args.len()) {
                    return Err(SqlSurfaceError::undefined_function(format!(
                        "function {name} expects 1 or 2 argument(s), got {}",
                        args.len()
                    )));
                }
            } else if json_fn_from_name(name).is_some()
                || is_deferred_json_srf_name(name)
                || crate::sql::jsonpath_fn::is_jsonpath_fn_name(&name.to_ascii_lowercase())
            {
                // jsonb 関数（Issue #1599）は jsonb 値を取るため、列参照を持てない関数本体では
                // 常に未対応（jsonb パス演算子と同じ扱い）。
                return Err(SqlSurfaceError::FeatureNotSupported {
                    detail: "jsonb functions are not supported in a function body".to_string(),
                });
            } else if crate::sql::vector_distance::distance_fn_from_name(&name.to_ascii_lowercase())
                .is_some()
            {
                // 距離関数（SQL-72 (1)・Issue #2011）は VECTOR 型の引数を要する。関数本体は列参照も
                // VECTOR 型のパラメータも持てないため、距離演算子と同じく定義時に `0A000` で拒否する。
                return Err(SqlSurfaceError::FeatureNotSupported {
                    detail: "distance functions are not supported in a function body".to_string(),
                });
            } else if let Some(builtin) = builtin_from_name(name) {
                let (param_types, _ret) = builtin_signature(builtin);
                if args.len() != param_types.len() {
                    return Err(SqlSurfaceError::undefined_function(format!(
                        "function {name} expects {} argument(s), got {}",
                        param_types.len(),
                        args.len()
                    )));
                }
            } else if let Some(def) = registry.get(name) {
                if args.len() != def.params.len() {
                    return Err(SqlSurfaceError::undefined_function(format!(
                        "function {name} expects {} argument(s), got {}",
                        def.params.len(),
                        args.len()
                    )));
                }
            } else if registry.get_wasm(name).is_some() {
                // WASM UDF（TASK-149）は ABI 固定シグネチャ
                // `(Vector, Scalar) -> Scalar` のみのため、常に 2 引数固定。
                if args.len() != WASM_CALL_ARITY {
                    return Err(SqlSurfaceError::undefined_function(format!(
                        "function {name} expects {WASM_CALL_ARITY} argument(s), got {}",
                        args.len()
                    )));
                }
            } else {
                return Err(SqlSurfaceError::undefined_function(format!(
                    "function {name} does not exist"
                )));
            }
            for a in args {
                validate_closed_expr(a, params, registry, node_budget)?;
            }
            Ok(())
        }
        Expr::Binary { lhs, rhs, .. } => {
            validate_closed_expr(lhs, params, registry, node_budget)?;
            validate_closed_expr(rhs, params, registry, node_budget)
        }
        Expr::Null => Ok(()),
        Expr::Case {
            operand,
            whens,
            else_result,
        } => {
            if let Some(operand) = operand {
                validate_closed_expr(operand, params, registry, node_budget)?;
            }
            for (cond, result) in whens {
                validate_closed_expr(cond, params, registry, node_budget)?;
                validate_closed_expr(result, params, registry, node_budget)?;
            }
            if let Some(else_result) = else_result {
                validate_closed_expr(else_result, params, registry, node_budget)?;
            }
            Ok(())
        }
        Expr::Coalesce(args) => {
            for a in args {
                validate_closed_expr(a, params, registry, node_budget)?;
            }
            Ok(())
        }
        Expr::NullIf(lhs, rhs) => {
            validate_closed_expr(lhs, params, registry, node_budget)?;
            validate_closed_expr(rhs, params, registry, node_budget)
        }
        // UDF 本体では `IS [NOT] DISTINCT FROM` を受理しない（SQL-54・Issue #1783。fail-closed）。
        Expr::IsDistinctFrom { .. } => Err(SqlSurfaceError::FeatureNotSupported {
            detail: "IS DISTINCT FROM is not supported in a function body".to_string(),
        }),
        // 同様に UDF 本体では正規表現演算子を受理しない（SQL-55・Issue #1787。fail-closed）。
        Expr::RegexMatch { .. } => Err(SqlSurfaceError::FeatureNotSupported {
            detail: "regular expression operators are not supported in a function body".to_string(),
        }),
        Expr::DateLiteral(_)
        | Expr::TimestampLiteral(_)
        | Expr::IntervalLiteral(_)
        | Expr::TimeLiteral(_)
        | Expr::TimestampTzLiteral { .. } => Ok(()),
        // 本体にセッションの識別情報は書けない（定義時点のセッションに依存させない）。
        Expr::ValueFunction { kind, .. } if kind.is_session_identity() => {
            Err(SqlSurfaceError::FeatureNotSupported {
                detail: format!("{} is not supported in a function body", kind.as_sql()),
            })
        }
        // 時刻の値関数は呼び出し側の文脈（読み取り文）の時刻へ展開時に束縛される。
        Expr::ValueFunction { .. } => Ok(()),
    }
}

/// INT8VEC 行とクエリの距離（TABLE-49 (1)(4)・Issue #2953）。[`eval_with_scalars`] の
/// `BoundExpr::Int8VecDistance` 腕から行ごとに呼ばれ、整数のまま厳密に計算する
/// `kernel::int8_*` を距離種別で振り分ける（ISA によらず同じ結果）。`L1` は int8 のカーネルが
/// 無く束縛段が拒否済みなので、届いた場合は不変条件違反として `Internal`（fail-closed）。
fn int8vec_distance(
    kind: crate::sql::lexer::DistanceKind,
    row: &[i8],
    query: &[i8],
) -> Result<f64, SqlSurfaceError> {
    use crate::sql::lexer::DistanceKind;
    let internal = || SqlSurfaceError::Internal {
        detail: "int8vec distance evaluation failed".to_string(),
    };
    match kind {
        DistanceKind::L2 => crate::kernel::int8_l2_distance(row, query).map_err(|_| internal()),
        DistanceKind::NegativeInnerProduct => {
            crate::kernel::int8_negative_inner_product(row, query).map_err(|_| internal())
        }
        DistanceKind::Cosine => {
            crate::kernel::int8_cosine_distance(row, query).map_err(|_| internal())
        }
        DistanceKind::L1 => Err(internal()),
    }
}

thread_local! {
    /// Prepared Describe が `$n` 由来のダミーリテラルの解析を省く区間でだけ真（[`DistancePlaceholderGuard`]）。
    static DISTANCE_PLACEHOLDER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// [`DISTANCE_PLACEHOLDER`] を区間限定で立てる RAII ガード（`sql::parser::bind_projection_with_literals`
/// が Describe 専用の縮退束縛の間だけ保持する。drop で必ず元へ戻す）。
pub(crate) struct DistancePlaceholderGuard(bool);

impl DistancePlaceholderGuard {
    pub(crate) fn enter() -> Self {
        Self(DISTANCE_PLACEHOLDER.with(|c| c.replace(true)))
    }
}

impl Drop for DistancePlaceholderGuard {
    fn drop(&mut self) {
        DISTANCE_PLACEHOLDER.with(|c| c.set(self.0));
    }
}

/// 距離式の被演算子を検証した結果（SQL-74 (1)・Issue #2035）。[`bind_expr_any`] が
/// `BoundExpr::VectorDistance` の構築に使う（Issue #2036）。
pub(super) struct BoundVectorDistance {
    pub(crate) kind: crate::sql::lexer::DistanceKind,
    pub(crate) query: Vec<f32>,
    /// 列側が `HALFVEC` 列のときの列インデックス（Issue #2015）。`query` は f16 へ丸め済み。
    pub(crate) halfvec_index: Option<usize>,
}

/// 識別子が `HALFVEC` 列を指すなら `(列インデックス, 宣言次元)` を返す（Issue #2015・TABLE-46）。
/// 距離関数の引数と距離演算子の被演算子の位置でだけ呼ぶ（汎用の列参照の腕は HALFVEC を拒否したまま）。
/// UDF の仮引数名は列より優先されるため `None`（通常の束縛順序と同じ）。
fn halfvec_column_operand(expr: &Expr, env: &BindEnv<'_>) -> Option<(usize, u32)> {
    let Expr::Ident(name) = expr else {
        return None;
    };
    if env.params.contains_key(name) {
        return None;
    }
    let schema = env.schema?;
    schema
        .columns
        .iter()
        .enumerate()
        .find(|(_, c)| &c.name == name)
        .and_then(|(i, c)| match c.ty {
            ColumnType::HalfVec(d) => Some((i, d)),
            _ => None,
        })
}

/// 距離式 `<VECTOR 列> <距離演算子> <ベクトルリテラル>` の被演算子を検証する
/// （SQL-74 (1)・Issue #2035。[`bind_expr_any`] の `Expr::VectorDistance` 腕から呼ばれる）。
///
/// 距離は 4 種別とも対称なので `'[..]' <-> embedding` も受理し、(列, リテラル) に正規化する。
/// 検証順序（fail-closed）: (1) 列側を通常の識別子束縛で解決（未知の列は `42703`、2 本目以降の
/// VECTOR 列は `22000`）、(2) VECTOR 型でなければ `42883`、(3) リテラルを
/// [`crate::sql::parser::parse_vector_literal`] で解析（長さ超過 `54000`・不正／次元不一致 `22000`）。
/// 列×列・NULL・ベクトルを返す式・リテラル同士は `0A000`。エラーにリテラルの値を含めない。
pub(super) fn bind_vector_distance_operands(
    kind: crate::sql::lexer::DistanceKind,
    lhs: &Expr,
    rhs: &Expr,
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<BoundDistanceOperands, SqlSurfaceError> {
    let unsupported = || SqlSurfaceError::FeatureNotSupported {
        detail: "distance operands must be a VECTOR column and a vector literal".to_string(),
    };
    let (column, literal) = match (lhs, rhs) {
        (Expr::Ident(_), Expr::String(s)) => (lhs, s),
        (Expr::String(s), Expr::Ident(_)) => (rhs, s),
        _ => return Err(unsupported()),
    };
    // INT8VEC 列（TABLE-49・Issue #2953）は通常の識別子束縛（式内参照を持たない列型として
    // `22000` で拒否する）より前に列として解決する。UDF 仮引数名が優先する点は識別子束縛と同じ。
    if let Some((index, dim)) = int8vec_column_operand(column, env) {
        return bind_int8vec_distance_operands(kind, index, dim, literal, node_budget);
    }
    // HALFVEC 列（Issue #2015・TABLE-46）: リテラルを検証して f16 へ丸め、行側は評価時に広げる。
    if let Some((index, dim)) = halfvec_column_operand(column, env) {
        *node_budget = node_budget
            .checked_sub(1)
            .ok_or_else(|| SqlSurfaceError::payload_too_large("expression is too large"))?;
        let query = if DISTANCE_PLACEHOLDER.with(std::cell::Cell::get) {
            Vec::new()
        } else {
            let raw = crate::sql::parser::parse_vector_literal(literal, dim)?;
            crate::sql::exec::round_to_halfvec_f32(&raw)?
        };
        return Ok(BoundDistanceOperands::Vector(BoundVectorDistance {
            kind,
            query,
            halfvec_index: Some(index),
        }));
    }
    let (_, ty) = bind_expr_any(column, env, node_budget)?;
    if ty != ExprType::Vector {
        return Err(SqlSurfaceError::undefined_function(
            "operator does not exist for the given operand types",
        ));
    }
    let dim = env
        .schema
        .and_then(|sc| {
            sc.columns.iter().find_map(|c| match c.ty {
                ColumnType::Vector(d) => Some(d),
                _ => None,
            })
        })
        .ok_or_else(unsupported)?;
    // Prepared Describe の `$n` 由来ダミー（Issue #2007）はリテラルの解析・上限検査を省く。
    // 結果列メタしか使わないため問い合わせベクトルは空でよい（実行経路ではこの印は立たない）。
    if DISTANCE_PLACEHOLDER.with(std::cell::Cell::get) {
        return Ok(BoundDistanceOperands::Vector(BoundVectorDistance {
            kind,
            query: Vec::new(),
            halfvec_index: None,
        }));
    }
    let query = crate::sql::parser::parse_vector_literal(literal, dim)?;
    Ok(BoundDistanceOperands::Vector(BoundVectorDistance {
        kind,
        query,
        halfvec_index: None,
    }))
}

/// 距離式の被演算子の検証結果（[`bind_vector_distance_operands`] の戻り値）。VECTOR 列は従来の
/// f32 クエリ、INT8VEC 列（Issue #2953）は列の添字と i8 クエリを運ぶ。
pub(super) enum BoundDistanceOperands {
    Vector(BoundVectorDistance),
    Int8Vec {
        kind: crate::sql::lexer::DistanceKind,
        index: usize,
        query: Vec<i8>,
    },
}

/// 距離式の列側 `column`（識別子）が INT8VEC 列なら `(列の添字, 宣言次元)` を返す
/// （TABLE-49・Issue #2953）。UDF 仮引数名は列より優先して解決されるため（識別子束縛と同じ）、
/// 仮引数と同名の識別子は列として扱わない。
fn int8vec_column_operand(column: &Expr, env: &BindEnv<'_>) -> Option<(usize, u32)> {
    let Expr::Ident(name) = column else {
        return None;
    };
    if env.has_param(name) {
        return None;
    }
    env.schema()?
        .columns
        .iter()
        .enumerate()
        .find(|(_, c)| &c.name == name)
        .and_then(|(i, c)| match c.ty {
            ColumnType::Int8Vec(dim) => Some((i, dim)),
            _ => None,
        })
}

/// INT8VEC 列の距離式の被演算子を検証する（TABLE-49 (1)(4)・Issue #2953）。`<+>`（L1）は
/// int8 の L1 カーネルが無いため `0A000`。リテラルは [`crate::sql::parser::parse_int8vec_literal`]
/// で検証する（整数でなければ `22P02`・範囲外 `22003`・次元不一致 `22000`・長さ超過 `54000`）。
/// エラーにリテラルの値を含めない（Describe の `$n` 由来ダミーは呼び出し側で置換済み）。
fn bind_int8vec_distance_operands(
    kind: crate::sql::lexer::DistanceKind,
    index: usize,
    dim: u32,
    literal: &str,
    node_budget: &mut usize,
) -> Result<BoundDistanceOperands, SqlSurfaceError> {
    *node_budget = node_budget
        .checked_sub(1)
        .ok_or_else(|| SqlSurfaceError::payload_too_large("expression is too large"))?;
    if kind == crate::sql::lexer::DistanceKind::L1 {
        return Err(SqlSurfaceError::feature_not_supported(
            "distance operator <+> is not supported on int8vec columns",
        ));
    }
    // `$n` 由来のダミー値は呼び出し側（`int8vec_select_as_scan`）が有効なゼロベクトルへ置換済みの
    // ため、ここでは常に実リテラルとして検証する（Describe でも 22P02／22003／22000 を返す）。
    let query = crate::sql::parser::parse_int8vec_literal(literal, dim)?;
    Ok(BoundDistanceOperands::Int8Vec { kind, index, query })
}

/// 距離関数 `l2_distance`／`cosine_distance`／`inner_product`／`l1_distance` の呼び出しを束縛する
/// （SQL-72 (1)・Issue #2011。[`bind_call`] が名前で振り分ける）。
///
/// 引数 2 個はそれぞれ (1) `NULL`（型未確定のまま受理し、評価時の strict ガードで NULL）、
/// (2) 文字列リテラル（ベクトルリテラルとして次元任意で解析し [`BoundExpr::VectorLiteral`]）、
/// (3) それ以外の式（束縛して VECTOR 型でなければ `42883`）。VECTOR 型の引数が 1 つも無い形
/// （リテラル同士・NULL とリテラル・NULL 同士）は演算子形と揃えて `0A000`。もう一方が VECTOR 列
/// の参照なら宣言次元とリテラルの次元を束縛時に照合し（不一致 `22000`）、式の引数は評価時に
/// `distance_fn` が照合する。エラーにリテラルの値は含めない。距離の計算自体は
/// [`crate::sql::vector_distance::distance_fn`]（演算子と同じカーネル）が担う。
fn bind_vector_distance_fn(
    f: BuiltinFn,
    args: &[Expr],
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    let unsupported = || SqlSurfaceError::FeatureNotSupported {
        detail: "distance function requires at least one VECTOR argument".to_string(),
    };
    let [a0, a1] = args else {
        return Err(SqlSurfaceError::undefined_function(
            "distance function expects 2 argument(s)",
        ));
    };
    // 引数ごとに (束縛済み, VECTOR 型の式か) を求める。
    let mut bound: Vec<(BoundExpr, bool)> = Vec::with_capacity(2);
    let mut half_dim: Option<u32> = None;
    for a in [a0, a1] {
        match a {
            Expr::Null => {
                let (b, _) = bind_null_aware(a, env, node_budget)?;
                bound.push((b, false));
            }
            Expr::String(lit) => {
                *node_budget = node_budget
                    .checked_sub(1)
                    .ok_or_else(|| SqlSurfaceError::payload_too_large("expression is too large"))?;
                let v = crate::sql::parser::parse_vector_literal_any_dim(lit)?;
                if v.is_empty() {
                    return Err(SqlSurfaceError::invalid_input(
                        "vector literal must have at least 1 dimension",
                    ));
                }
                bound.push((BoundExpr::VectorLiteral(std::sync::Arc::from(v)), false));
            }
            _ => {
                // HALFVEC 列（Issue #2015・TABLE-46）は識別子を直接見たときだけ解決する。
                if let Some((index, dim)) = halfvec_column_operand(a, env) {
                    *node_budget = node_budget.checked_sub(1).ok_or_else(|| {
                        SqlSurfaceError::payload_too_large("expression is too large")
                    })?;
                    half_dim = Some(dim);
                    bound.push((BoundExpr::HalfVecColumnRef { index }, true));
                    continue;
                }
                let (b, ty) = bind_expr_in(a, env, node_budget)?;
                if ty != ExprType::Vector {
                    return Err(SqlSurfaceError::undefined_function(
                        "function does not exist for the given argument types",
                    ));
                }
                bound.push((b, true));
            }
        }
    }
    if !bound.iter().any(|(_, is_vec)| *is_vec) {
        return Err(unsupported());
    }
    if let Some(dim) = half_dim {
        // VECTOR 列との混在は暗黙変換を持たないため拒否する（pgvector との既知の差）。
        if bound.iter().any(|(b, _)| matches!(b, BoundExpr::VectorRef)) {
            return Err(SqlSurfaceError::undefined_function(
                "function does not exist for the given argument types",
            ));
        }
        // 相手のリテラルは halfvec に解決される: 次元を照合して f16 へ丸める。
        for (b, _) in &mut bound {
            if let BoundExpr::VectorLiteral(lit) = b {
                if u32::try_from(lit.len()).ok() != Some(dim) {
                    return Err(SqlSurfaceError::invalid_input(format!(
                        "vector literal dimension mismatch: expected {dim}, got {}",
                        lit.len()
                    )));
                }
                let rounded = crate::sql::exec::round_to_halfvec_f32(lit)?;
                *lit = std::sync::Arc::from(rounded);
            }
        }
    }
    // 列参照 × リテラルは束縛時に次元を照合する（演算子の束縛と同じタイミング。SQL-33 (4)）。
    let column_dim = env.schema.and_then(|sc| {
        sc.columns.iter().find_map(|c| match c.ty {
            ColumnType::Vector(d) => Some(d),
            _ => None,
        })
    });
    for (i, other) in [(0usize, 1usize), (1, 0)] {
        if let (Some((BoundExpr::VectorRef, _)), Some((BoundExpr::VectorLiteral(lit), _))) =
            (bound.get(i), bound.get(other))
        {
            if let Some(d) = column_dim {
                if u32::try_from(lit.len()).ok() != Some(d) {
                    return Err(SqlSurfaceError::invalid_input(format!(
                        "vector literal dimension mismatch: expected {d}, got {}",
                        lit.len()
                    )));
                }
            }
        }
    }
    DISTANCE_BINDS.with(|c| c.set(c.get().wrapping_add(1)));
    Ok((
        BoundExpr::Builtin {
            f,
            args: bound.into_iter().map(|(b, _)| b).collect(),
        },
        ExprType::Scalar,
    ))
}

/// 識別子が `BIT(n)` 列を指すなら `(列インデックス, 宣言長)` を返す（Issue #2970・TABLE-48）。
/// bit 距離関数の引数の位置でだけ呼ぶ（汎用の列参照の腕は BIT 列を拒否したまま）。
/// UDF の仮引数名は列より優先されるため `None`（[`halfvec_column_operand`] と同じ順序）。
fn bit_column_operand(expr: &Expr, env: &BindEnv<'_>) -> Option<(usize, u32)> {
    let Expr::Ident(name) = expr else {
        return None;
    };
    if env.params.contains_key(name) {
        return None;
    }
    let schema = env.schema?;
    schema
        .columns
        .iter()
        .enumerate()
        .find(|(_, c)| &c.name == name)
        .and_then(|(i, c)| match c.ty {
            ColumnType::Bit(d) => Some((i, d)),
            _ => None,
        })
}

/// bit 距離関数 `hamming_distance`／`jaccard_distance`（と脱糖された `<~>`／`<%>`）の呼び出しを束縛する
/// （Issue #2970・TABLE-48 (2)。[`bind_call`] が名前で振り分ける）。
///
/// 引数 2 個はそれぞれ (1) 裸の `NULL`（評価時の strict ガードで NULL）、(2) 文字列リテラル
/// （長さ任意の bit 値として解析。長さ上限 `54000`・文字種 `22P02`）、(3) BIT 列の参照、
/// (4) `ExprType::Bit` を返す式（`binary_quantize(<VECTOR 列>)`）。bit 型の引数が 1 つも無い形
/// （リテラル同士・NULL とリテラル・NULL 同士）は `0A000`、bit 以外の型の式は `42883`。
/// 長さが静的に分かる側（列の宣言長・`binary_quantize` の引数の次元）とリテラルの長さが違えば束縛時に
/// `22000`。静的に分からない組は評価時に [`crate::sql::bit_distance::bit_distance_fn`] が照合する。
/// エラー文言にリテラルの値は含めない。
fn bind_bit_distance_fn(
    f: BuiltinFn,
    args: &[Expr],
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    let [a0, a1] = args else {
        return Err(SqlSurfaceError::undefined_function(
            "bit distance function expects 2 argument(s)",
        ));
    };
    // 引数ごとに (束縛済み, bit 型の式か, 静的に分かる長さ, リテラルの長さ)。
    let mut bound: Vec<(BoundExpr, bool, Option<u32>, Option<u32>)> = Vec::with_capacity(2);
    for a in [a0, a1] {
        match a {
            Expr::Null => {
                let (b, _) = bind_null_aware(a, env, node_budget)?;
                bound.push((b, false, None, None));
            }
            Expr::String(lit) => {
                *node_budget = node_budget
                    .checked_sub(1)
                    .ok_or_else(|| SqlSurfaceError::payload_too_large("expression is too large"))?;
                let v = crate::sql::bit_distance::parse_bit_operand_literal(lit)?;
                let len = v.bit_len();
                bound.push((BoundExpr::BitLiteral(v), false, None, Some(len)));
            }
            _ => {
                if let Some((index, len)) = bit_column_operand(a, env) {
                    *node_budget = node_budget.checked_sub(1).ok_or_else(|| {
                        SqlSurfaceError::payload_too_large("expression is too large")
                    })?;
                    bound.push((BoundExpr::BitColumnRef { index }, true, Some(len), None));
                    continue;
                }
                let (b, ty) = bind_expr_any(a, env, node_budget)?;
                if ty != ExprType::Bit {
                    return Err(SqlSurfaceError::undefined_function(
                        "function does not exist for the given argument types",
                    ));
                }
                // `binary_quantize(<VECTOR 列>)` の結果長は引数の列の次元（束縛段が列そのものに限定済み）。
                let static_len = match &b {
                    BoundExpr::Builtin {
                        f: BuiltinFn::BinaryQuantize,
                        args,
                    } if matches!(args.first(), Some(BoundExpr::VectorRef)) => {
                        env.schema.and_then(|sc| {
                            sc.columns.iter().find_map(|c| match c.ty {
                                ColumnType::Vector(d) => Some(d),
                                _ => None,
                            })
                        })
                    }
                    _ => None,
                };
                bound.push((b, true, static_len, None));
            }
        }
    }
    if !bound.iter().any(|(_, is_bit, _, _)| *is_bit) {
        return Err(SqlSurfaceError::FeatureNotSupported {
            detail: "bit distance function requires at least one BIT argument".to_string(),
        });
    }
    // 静的に長さが分かる組は束縛時に照合する（VECTOR 列とリテラルの次元不一致と同じタイミング）。
    let static_lens: Vec<u32> = bound
        .iter()
        .filter_map(|(_, _, st, lit)| st.or(*lit))
        .collect();
    if let [x, y] = static_lens.as_slice() {
        if x != y {
            return Err(crate::sql::bit_distance::length_mismatch_error());
        }
    }
    Ok((
        BoundExpr::Builtin {
            f,
            args: bound.into_iter().map(|(b, _, _, _)| b).collect(),
        },
        ExprType::Scalar,
    ))
}

/// 束縛環境: 列参照の解決元（`SELECT`/`WHERE` の式では `Some(schema)`、UDF 本体の
/// 展開中は `None` に切り替わりパラメータ参照だけを解決する）と、パラメータ名 →
/// 既に束縛済みの実引数式（インライン展開用）の対応表。
pub(super) struct BindEnv<'a> {
    schema: Option<&'a TableSchema>,
    params: std::collections::HashMap<String, (BoundExpr, ExprType)>,
    /// 型注釈つき UDF の本体展開中に限り、パラメータ名（小文字）→ 宣言型。入れ子の UDF 呼び出しで
    /// パラメータ参照を実引数にしたとき、束縛済み式からは決められない数値種別を復元する
    /// （[`bind_typed_udf_arg`]・Issue #1915）。型なしパラメータは載らない。
    param_decl: std::collections::HashMap<String, crate::sql::cast::CastType>,
    registry: &'a UdfRegistry,
    /// `CASE`／`COALESCE`／`NULLIF` の現在の入れ子段数（対象ビヘイビア: SQL-26。
    /// Issue #921）。構文段（`sql::allowlist::Parser`）のネストカウンタとは別に
    /// 束縛段でも独立に検査する: UDF 本体をインライン展開すると、呼び出し元の
    /// ネストと呼び出し先本体のネストが合算され、構文段の計測値（各文が個別に
    /// 見た字面上のネスト）をすり抜けうるため（[`enter_case_nesting`] 参照）。
    case_nesting: usize,
    /// 型付きの算術（Issue #1539・SQL-42）。`true` のとき、`+ - * / %` の両オペランドが
    /// 整数／単精度と判定できれば [`BuiltinFn::TypedArith`] で束縛し、結果型を
    /// PostgreSQL に揃える。投影・`FROM` なし SELECT・式キー（[`bind_projection_expr`]・
    /// [`bind_const_expr`]）と、[`ExprArith::Typed`] で束縛する式（文の条件・集計の引数など。Issue #4647）が
    /// 立てる。[`ExprArith::Float`] の式は f64 意味論のまま（`false`）: 保存される定義（`CHECK`・索引・
    /// ポリシー・UDF 本体）は定義の版で決まり、文の中では、整数の算術を有効にしない形の集計
    /// （`sql::allowlist` の `aggregate_arith` が `Float` の文）と、疑似列 `id` の集計を読む `HAVING` の式が使う。
    typed_arith: bool,
    /// 束縛している式の位置（Issue #4647）。[`bind_expr_any`] が部分式ごとに更新する。
    place: ExprPlace,
    /// 読み取り文の入口が確定した時刻（SQL-37・Issue #1586。[`time_fn::current_clock`]）。
    /// `None` の文脈では時刻関数を `0A000` で拒否する。UDF 本体の展開（`inner_env`）は
    /// 呼び出し側の値を継承する。
    clock: Option<StatementClock>,
    /// 次に束縛する式 1 個だけ、ICU など非バイト列順の照合に対する `require_wired_collation`
    /// ガードを外す印（Issue #2190）。照合を導出して比較ノードへ運ぶ比較演算子の腕
    /// （[`bind_collated_comparison`]）だけが立て、[`bind_expr_any`] が入口で消費して下げる。
    collation_leaf: bool,
    /// 集計式項目の投影モード（Issue #1812・SQL-42 ポインタ）。`true` のとき、NUMERIC 値
    /// （`sum(bigint)`・整数の `avg` 等の行ビュー列）を `+ - * /` の被演算子と
    /// `CASE`／`COALESCE` の分岐に使え、結果は [`BuiltinFn::NumericArith`] で正確に計算する
    /// （f64 へ近似しない）。集計式項目の入口（[`bind_aggregate_projection_expr_top`]）だけが立てる。
    numeric_arith: bool,
    /// 定数式の畳み込みの整数モード（Issue #2881・SQL-45 ポインタ）。`true` のとき、2^53 を超える
    /// 整数（|v| <= 2^63）を scale 0 の `Numeric` の運び手で束縛し、整数どうしの `+ - * /` と比較を
    /// [`BuiltinFn::ExactIntArith`]／[`BuiltinFn::ExactIntCompare`] で丸めなく評価する。
    /// `bind_const_expr_mode`／`bind_const_expr_array_top_mode` の `numeric = false`
    /// （`sql::const_expr` の畳み込みと `sql::sequence_fn` の `setval` の引数）だけが立て、
    /// 投影・`WHERE`・`CHECK`・UDF 本体・`FROM` なし SELECT の束縛経路は `false` のまま不変。
    exact_int: bool,
}

impl BindEnv<'_> {
    /// 名前 `name` の UDF が RETURNS 句で宣言した戻り値型（`sql::cast` が `f()::型` の
    /// 変換元の種別に使う。Issue #1916）。登録が無い・RETURNS 句なしは `None`。
    pub(super) fn udf_return_type(&self, name: &str) -> Option<crate::sql::cast::CastType> {
        self.registry.get(name).and_then(|d| d.return_type.clone())
    }

    /// 列参照の解決元スキーマ（UDF 本体の展開中は `None`）。`sql::cast` が変換元の静的な型を
    /// 列参照から導くために使う。
    pub(super) fn schema(&self) -> Option<&TableSchema> {
        self.schema
    }

    /// `name` が現在の束縛環境で解決できる識別子（スキーマの列名または UDF 仮引数名。
    /// 大小無視）か。`jsonb_path_*` の `silent` 位置で、真偽リテラル（字句段で識別子に戻る）と
    /// boolean 列の参照を区別するために使う（Issue #2185）。
    pub(super) fn has_identifier(&self, name: &str) -> bool {
        self.params.contains_key(name.to_ascii_lowercase().as_str())
            || self
                .schema
                .is_some_and(|sc| sc.columns.iter().any(|c| c.name.eq_ignore_ascii_case(name)))
    }

    /// `name` が UDF 仮引数か（大小無視。仮引数は列より優先して解決される）。`sql::cast` が
    /// CAST の被演算子の列参照を葉にする前に、仮引数との衝突を除くために使う。
    pub(super) fn has_param(&self, name: &str) -> bool {
        self.params.contains_key(name.to_ascii_lowercase().as_str())
    }
}

/// 展開済み [`BoundExpr`] のノード数を数える。UDF 連鎖のパラメータ参照展開時に
/// クローンする部分木のサイズを `node_budget` へ課金するために使う
/// （`bind_expr_in` の `Expr::Ident` 分岐を参照）。木の深さは束縛段で既に
/// `node_budget` により上限が掛かっているため、単純な再帰で数え上げてよい。
/// 行 `id`（`u64`）と整数 `value` を `i128` で厳密比較する（`BoundExpr::IdCompare` の
/// 評価本体。`udf_call::eval` と `sql::expr_program` の両評価器が共有する）。比較
/// 演算子以外（算術等）は束縛段が生成しないため、到達しても偽（fail-closed）とする。
pub(crate) fn id_compare(op: BinOp, id: u64, value: i128) -> bool {
    let id = i128::from(id);
    match op {
        BinOp::Eq => id == value,
        BinOp::Lt => id < value,
        BinOp::Le => id <= value,
        BinOp::Gt => id > value,
        BinOp::Ge => id >= value,
        _ => false,
    }
}

fn count_bound_nodes(expr: &BoundExpr) -> usize {
    match expr {
        BoundExpr::Number(_)
        | BoundExpr::Text(_)
        | BoundExpr::TextColumnRef { .. }
        | BoundExpr::Date(_)
        | BoundExpr::Timestamp(_)
        | BoundExpr::Time(_)
        | BoundExpr::TimestampTz(_)
        | BoundExpr::Interval(_)
        | BoundExpr::DateColumnRef { .. }
        | BoundExpr::TimestampColumnRef { .. }
        | BoundExpr::TimeColumnRef { .. }
        | BoundExpr::TimestampTzColumnRef { .. }
        | BoundExpr::IntervalColumnRef { .. }
        | BoundExpr::ColumnRef { .. }
        | BoundExpr::IdRef
        | BoundExpr::IdCompare { .. }
        | BoundExpr::CorrelatedExists(_)
        | BoundExpr::CorrelatedScalar(_)
        | BoundExpr::VectorRef
        | BoundExpr::VectorDistance { .. }
        | BoundExpr::Int8VecDistance { .. }
        | BoundExpr::VectorLiteral(_)
        | BoundExpr::HalfVecColumnRef { .. }
        | BoundExpr::HalfVecDistance { .. }
        | BoundExpr::BitColumnRef { .. }
        | BoundExpr::BitLiteral(_)
        | BoundExpr::JsonbColumnRef { .. }
        | BoundExpr::JsonColumnRef { .. }
        | BoundExpr::Numeric(_)
        | BoundExpr::DecimalColumnRef { .. }
        | BoundExpr::UuidColumnRef { .. }
        | BoundExpr::ByteaColumnRef { .. }
        | BoundExpr::ArrayColumnRef { .. }
        | BoundExpr::BoolColumnRef { .. }
        | BoundExpr::JsonbLiteral(_)
        | BoundExpr::Null => 1,
        BoundExpr::ArrayConstructor { .. }
        | BoundExpr::ArrayIndex { .. }
        | BoundExpr::ArraySlice { .. }
        | BoundExpr::ArrayCompare { .. }
        | BoundExpr::ArrayContainment { .. }
        | BoundExpr::ArrayQuantified { .. } => expr
            .array_children()
            .into_iter()
            .flatten()
            .fold(1usize, |acc, c| acc.saturating_add(count_bound_nodes(c))),
        BoundExpr::JsonAccess { lhs, rhs, .. } => {
            1 + count_bound_nodes(lhs)
                + match rhs {
                    JsonAccessRhs::Key(e) | JsonAccessRhs::Index(e) => count_bound_nodes(e),
                    JsonAccessRhs::Path(p) => p.len(),
                }
        }
        BoundExpr::JsonPredicate { lhs, rhs, .. } => {
            1 + count_bound_nodes(lhs)
                + match rhs {
                    JsonPredicateRhs::Keys(k) => k.len(),
                    other => other.expr().map_or(0, count_bound_nodes),
                }
        }
        BoundExpr::JsonTextFn(f) => 1 + f.args.iter().map(count_bound_nodes).sum::<usize>(),
        BoundExpr::ArrayFn(f) => 1 + f.args.iter().map(count_bound_nodes).sum::<usize>(),
        BoundExpr::JsonPathFn(f) => {
            // path は解析済み AST（1 ノード扱い）。target・vars・PASSING の部分木を数える。
            2 + count_bound_nodes(&f.target)
                + f.vars.as_ref().map_or(0, count_bound_nodes)
                + f.passing_exprs().map(count_bound_nodes).sum::<usize>()
        }
        BoundExpr::JsonModify { lhs, rhs, .. } => {
            1 + count_bound_nodes(lhs)
                + match rhs {
                    JsonModifyRhs::Path(p) => p.len(),
                    other => other.expr().map_or(0, count_bound_nodes),
                }
        }
        BoundExpr::Builtin { args, .. } => 1 + args.iter().map(count_bound_nodes).sum::<usize>(),
        BoundExpr::Binary { lhs, rhs, .. } => 1 + count_bound_nodes(lhs) + count_bound_nodes(rhs),
        BoundExpr::WasmCall { args, .. } | BoundExpr::JsonFn { args, .. } => {
            1 + args.iter().map(count_bound_nodes).sum::<usize>()
        }
        BoundExpr::Case { whens, else_result } => {
            1 + whens
                .iter()
                .map(|(c, r)| count_bound_nodes(c) + count_bound_nodes(r))
                .sum::<usize>()
                + count_bound_nodes(else_result)
        }
        BoundExpr::Coalesce(args) => 1 + args.iter().map(count_bound_nodes).sum::<usize>(),
        BoundExpr::MinMax { args, .. } => 1 + args.iter().map(count_bound_nodes).sum::<usize>(),
        BoundExpr::Like { lhs, .. } | BoundExpr::RegexMatch { lhs, .. } => {
            1 + count_bound_nodes(lhs)
        }
        BoundExpr::NullIf { lhs, rhs } | BoundExpr::IsDistinctFrom { lhs, rhs, .. } => {
            1 + count_bound_nodes(lhs) + count_bound_nodes(rhs)
        }
    }
}

/// 既に束縛済みの `BoundExpr` 部分木が内部に持つ `CASE`／`COALESCE`／`NULLIF` の
/// 最大入れ子段数を数える（対象ビヘイビア: SQL-26。Issue #921）。
///
/// `BindEnv::case_nesting` は束縛中の構文木を辿る間だけ有効で、UDF 呼び出しの実引数は束縛し終えた
/// 時点で呼び出し前の段数へ戻る（[`bind_with_case_nesting`]）。実引数を束縛済み `BoundExpr` として
/// `env.params` へ格納し、UDF 本体の `Expr::Ident` で展開すると、実引数単体の入れ子と展開先の現在段数が
/// 合算されず `MAX_CASE_NESTING` を超えてすり抜けうる。この関数が求める最大追加段数を `bind_expr_in` の
/// `Expr::Ident` 分岐で `env.case_nesting` に加えた和を検査し、展開後の実効ネストを直接検査する。
fn max_bound_case_nesting(expr: &BoundExpr) -> usize {
    match expr {
        BoundExpr::Number(_)
        | BoundExpr::Text(_)
        | BoundExpr::TextColumnRef { .. }
        | BoundExpr::Date(_)
        | BoundExpr::Timestamp(_)
        | BoundExpr::Time(_)
        | BoundExpr::TimestampTz(_)
        | BoundExpr::Interval(_)
        | BoundExpr::DateColumnRef { .. }
        | BoundExpr::TimestampColumnRef { .. }
        | BoundExpr::TimeColumnRef { .. }
        | BoundExpr::TimestampTzColumnRef { .. }
        | BoundExpr::IntervalColumnRef { .. }
        | BoundExpr::ColumnRef { .. }
        | BoundExpr::IdRef
        | BoundExpr::IdCompare { .. }
        | BoundExpr::CorrelatedExists(_)
        | BoundExpr::CorrelatedScalar(_)
        | BoundExpr::VectorRef
        | BoundExpr::VectorDistance { .. }
        | BoundExpr::Int8VecDistance { .. }
        | BoundExpr::VectorLiteral(_)
        | BoundExpr::HalfVecColumnRef { .. }
        | BoundExpr::HalfVecDistance { .. }
        | BoundExpr::BitColumnRef { .. }
        | BoundExpr::BitLiteral(_)
        | BoundExpr::JsonbColumnRef { .. }
        | BoundExpr::JsonColumnRef { .. }
        | BoundExpr::Numeric(_)
        | BoundExpr::DecimalColumnRef { .. }
        | BoundExpr::UuidColumnRef { .. }
        | BoundExpr::ByteaColumnRef { .. }
        | BoundExpr::ArrayColumnRef { .. }
        | BoundExpr::BoolColumnRef { .. }
        | BoundExpr::JsonbLiteral(_)
        | BoundExpr::Null => 0,
        BoundExpr::ArrayConstructor { .. }
        | BoundExpr::ArrayIndex { .. }
        | BoundExpr::ArraySlice { .. }
        | BoundExpr::ArrayCompare { .. }
        | BoundExpr::ArrayContainment { .. }
        | BoundExpr::ArrayQuantified { .. } => expr
            .array_children()
            .into_iter()
            .flatten()
            .map(max_bound_case_nesting)
            .max()
            .unwrap_or(0),
        BoundExpr::JsonAccess { lhs, rhs, .. } => {
            let r = match rhs {
                JsonAccessRhs::Key(e) | JsonAccessRhs::Index(e) => max_bound_case_nesting(e),
                JsonAccessRhs::Path(_) => 0,
            };
            max_bound_case_nesting(lhs).max(r)
        }
        BoundExpr::JsonPredicate { lhs, rhs, .. } => {
            max_bound_case_nesting(lhs).max(rhs.expr().map_or(0, max_bound_case_nesting))
        }
        BoundExpr::JsonTextFn(f) => f.args.iter().map(max_bound_case_nesting).max().unwrap_or(0),
        BoundExpr::ArrayFn(f) => f.args.iter().map(max_bound_case_nesting).max().unwrap_or(0),
        BoundExpr::JsonPathFn(f) => max_bound_case_nesting(&f.target)
            .max(f.vars.as_ref().map_or(0, max_bound_case_nesting))
            .max(
                f.passing_exprs()
                    .map(max_bound_case_nesting)
                    .max()
                    .unwrap_or(0),
            ),
        BoundExpr::JsonModify { lhs, rhs, .. } => {
            max_bound_case_nesting(lhs).max(rhs.expr().map_or(0, max_bound_case_nesting))
        }
        BoundExpr::Builtin { args, .. } => {
            args.iter().map(max_bound_case_nesting).max().unwrap_or(0)
        }
        BoundExpr::Binary { lhs, rhs, .. } => {
            max_bound_case_nesting(lhs).max(max_bound_case_nesting(rhs))
        }
        BoundExpr::WasmCall { args, .. } | BoundExpr::JsonFn { args, .. } => {
            args.iter().map(max_bound_case_nesting).max().unwrap_or(0)
        }
        BoundExpr::Case { whens, else_result } => {
            let branches_max = whens
                .iter()
                .map(|(c, r)| max_bound_case_nesting(c).max(max_bound_case_nesting(r)))
                .max()
                .unwrap_or(0);
            1 + branches_max.max(max_bound_case_nesting(else_result))
        }
        BoundExpr::Coalesce(args) => 1 + args.iter().map(max_bound_case_nesting).max().unwrap_or(0),
        BoundExpr::MinMax { args, .. } => {
            1 + args.iter().map(max_bound_case_nesting).max().unwrap_or(0)
        }
        BoundExpr::Like { lhs, .. } | BoundExpr::RegexMatch { lhs, .. } => {
            max_bound_case_nesting(lhs)
        }
        BoundExpr::NullIf { lhs, rhs } | BoundExpr::IsDistinctFrom { lhs, rhs, .. } => {
            1 + max_bound_case_nesting(lhs).max(max_bound_case_nesting(rhs))
        }
    }
}

/// 式木が `VECTOR` 列（[`BoundExpr::VectorRef`]）へ到達するかを判定する
/// （Issue #350: 集計経路が `embedding` を実際にデコードすべきかの判定基盤）。
/// `embedding` アクセスは束縛段で `VectorRef` に一元化されている（本モジュールの
/// [`eval`] 参照。`Builtin`/`Binary`/`WasmCall` は自身では embedding を持たず
/// 引数式の評価結果のみを使う）ため、全 variant を網羅する `match`（`_` 禁止）で
/// 判定すれば過小評価が起きない。呼び出し元
/// （`sql::aggregate.rs`／`sql::group_by.rs`）はこの判定結果に基づき embedding の
/// デコードそのものをスキップするため、将来 `BoundExpr` に新 variant が
/// 追加された際にここへの追随漏れがあれば早期にコンパイルエラーとして検出できる
/// ことを意図して非網羅を許さない。
pub(crate) fn references_embedding(expr: &BoundExpr) -> bool {
    match expr {
        BoundExpr::VectorRef | BoundExpr::VectorDistance { .. } => true,
        BoundExpr::VectorLiteral(_)
        | BoundExpr::Int8VecDistance { .. }
        | BoundExpr::HalfVecColumnRef { .. }
        | BoundExpr::HalfVecDistance { .. }
        | BoundExpr::BitColumnRef { .. }
        | BoundExpr::BitLiteral(_) => false,
        BoundExpr::Number(_)
        | BoundExpr::Text(_)
        | BoundExpr::TextColumnRef { .. }
        | BoundExpr::Date(_)
        | BoundExpr::Timestamp(_)
        | BoundExpr::Time(_)
        | BoundExpr::TimestampTz(_)
        | BoundExpr::Interval(_)
        | BoundExpr::DateColumnRef { .. }
        | BoundExpr::TimestampColumnRef { .. }
        | BoundExpr::TimeColumnRef { .. }
        | BoundExpr::TimestampTzColumnRef { .. }
        | BoundExpr::IntervalColumnRef { .. }
        | BoundExpr::ColumnRef { .. }
        | BoundExpr::IdRef
        | BoundExpr::IdCompare { .. }
        | BoundExpr::CorrelatedExists(_)
        | BoundExpr::CorrelatedScalar(_)
        | BoundExpr::JsonbColumnRef { .. }
        | BoundExpr::JsonColumnRef { .. }
        | BoundExpr::Numeric(_)
        | BoundExpr::DecimalColumnRef { .. }
        | BoundExpr::UuidColumnRef { .. }
        | BoundExpr::ByteaColumnRef { .. }
        | BoundExpr::ArrayColumnRef { .. }
        | BoundExpr::BoolColumnRef { .. }
        | BoundExpr::JsonbLiteral(_)
        | BoundExpr::Null => false,
        BoundExpr::ArrayConstructor { .. }
        | BoundExpr::ArrayIndex { .. }
        | BoundExpr::ArraySlice { .. }
        | BoundExpr::ArrayCompare { .. }
        | BoundExpr::ArrayContainment { .. }
        | BoundExpr::ArrayQuantified { .. } => expr
            .array_children()
            .into_iter()
            .flatten()
            .any(references_embedding),
        BoundExpr::JsonAccess { lhs, rhs, .. } => {
            references_embedding(lhs)
                || match rhs {
                    JsonAccessRhs::Key(e) | JsonAccessRhs::Index(e) => references_embedding(e),
                    JsonAccessRhs::Path(_) => false,
                }
        }
        BoundExpr::JsonPredicate { lhs, rhs, .. } => {
            references_embedding(lhs) || rhs.expr().is_some_and(references_embedding)
        }
        BoundExpr::JsonTextFn(f) => f.args.iter().any(references_embedding),
        BoundExpr::ArrayFn(f) => f.args.iter().any(references_embedding),
        BoundExpr::JsonPathFn(f) => {
            references_embedding(&f.target)
                || f.vars.as_ref().is_some_and(references_embedding)
                || f.passing_exprs().any(references_embedding)
        }
        BoundExpr::JsonModify { lhs, rhs, .. } => {
            references_embedding(lhs) || rhs.expr().is_some_and(references_embedding)
        }
        BoundExpr::Builtin { args, .. } => args.iter().any(references_embedding),
        BoundExpr::Binary { lhs, rhs, .. } => {
            references_embedding(lhs) || references_embedding(rhs)
        }
        BoundExpr::WasmCall { args, .. } | BoundExpr::JsonFn { args, .. } => {
            args.iter().any(references_embedding)
        }
        BoundExpr::Case { whens, else_result } => {
            whens
                .iter()
                .any(|(c, r)| references_embedding(c) || references_embedding(r))
                || references_embedding(else_result)
        }
        BoundExpr::Coalesce(args) => args.iter().any(references_embedding),
        BoundExpr::MinMax { args, .. } => args.iter().any(references_embedding),
        BoundExpr::Like { lhs, .. } | BoundExpr::RegexMatch { lhs, .. } => {
            references_embedding(lhs)
        }
        BoundExpr::NullIf { lhs, rhs } | BoundExpr::IsDistinctFrom { lhs, rhs, .. } => {
            references_embedding(lhs) || references_embedding(rhs)
        }
    }
}

/// [`mark_referenced_scalar_columns`] のクロージャ版（`sql::where_tree` の
/// `BoundOrGroup::visit_column_indices` のように、事前に `schema.columns.len()`
/// を知らずマスク配列を確保できない呼び出し元向け）。式木が参照する `TEXT` 列
/// インデックスをすべて `visit` へ渡す。
pub(crate) fn visit_referenced_scalar_columns(expr: &BoundExpr, visit: &mut dyn FnMut(usize)) {
    match expr {
        BoundExpr::TextColumnRef { index }
        | BoundExpr::DateColumnRef { index }
        | BoundExpr::TimestampColumnRef { index }
        | BoundExpr::TimeColumnRef { index }
        | BoundExpr::TimestampTzColumnRef { index }
        | BoundExpr::IntervalColumnRef { index }
        | BoundExpr::JsonbColumnRef { index }
        | BoundExpr::JsonColumnRef { index }
        | BoundExpr::DecimalColumnRef { index }
        | BoundExpr::UuidColumnRef { index }
        | BoundExpr::ByteaColumnRef { index }
        | BoundExpr::ArrayColumnRef { index }
        | BoundExpr::BoolColumnRef { index }
        | BoundExpr::Int8VecDistance { index, .. }
        | BoundExpr::HalfVecColumnRef { index }
        | BoundExpr::HalfVecDistance { index, .. }
        | BoundExpr::BitColumnRef { index }
        | BoundExpr::ColumnRef { index } => visit(*index),
        BoundExpr::ArrayConstructor { .. }
        | BoundExpr::ArrayIndex { .. }
        | BoundExpr::ArraySlice { .. }
        | BoundExpr::ArrayCompare { .. }
        | BoundExpr::ArrayContainment { .. }
        | BoundExpr::ArrayQuantified { .. } => {
            for c in expr.array_children().into_iter().flatten() {
                visit_referenced_scalar_columns(c, visit);
            }
        }
        BoundExpr::JsonAccess { lhs, rhs, .. } => {
            visit_referenced_scalar_columns(lhs, visit);
            if let JsonAccessRhs::Key(e) | JsonAccessRhs::Index(e) = rhs {
                visit_referenced_scalar_columns(e, visit);
            }
        }
        BoundExpr::JsonPredicate { lhs, rhs, .. } => {
            visit_referenced_scalar_columns(lhs, visit);
            if let Some(e) = rhs.expr() {
                visit_referenced_scalar_columns(e, visit);
            }
        }
        BoundExpr::JsonModify { lhs, rhs, .. } => {
            visit_referenced_scalar_columns(lhs, visit);
            if let Some(e) = rhs.expr() {
                visit_referenced_scalar_columns(e, visit);
            }
        }
        // 相関 `EXISTS`（Issue #1842）: 外側のキー・残余が参照する外側列をデコード対象へ含める
        // （欠けるとマスク外参照＝全行 NULL 扱いで偽になる）。
        BoundExpr::CorrelatedExists(probe) => {
            for index in probe.probe().outer_columns() {
                visit(*index);
            }
        }
        // 式の内側の相関スカラー（Issue #1848）も同じ理由で外側のキー・残余の列を含める。
        BoundExpr::CorrelatedScalar(leaf) => {
            for index in leaf.outer_columns() {
                visit(*index);
            }
        }
        BoundExpr::Number(_)
        | BoundExpr::Text(_)
        | BoundExpr::Date(_)
        | BoundExpr::Timestamp(_)
        | BoundExpr::Time(_)
        | BoundExpr::TimestampTz(_)
        | BoundExpr::Interval(_)
        | BoundExpr::IdRef
        | BoundExpr::IdCompare { .. }
        | BoundExpr::VectorRef
        | BoundExpr::VectorDistance { .. }
        | BoundExpr::VectorLiteral(_)
        | BoundExpr::BitLiteral(_)
        | BoundExpr::Numeric(_)
        | BoundExpr::JsonbLiteral(_)
        | BoundExpr::Null => {}
        BoundExpr::JsonTextFn(f) => {
            for a in &f.args {
                visit_referenced_scalar_columns(a, visit);
            }
        }
        BoundExpr::ArrayFn(f) => {
            for a in &f.args {
                visit_referenced_scalar_columns(a, visit);
            }
        }
        BoundExpr::JsonPathFn(f) => {
            visit_referenced_scalar_columns(&f.target, visit);
            if let Some(v) = &f.vars {
                visit_referenced_scalar_columns(v, visit);
            }
            for e in f.passing_exprs() {
                visit_referenced_scalar_columns(e, visit);
            }
        }
        BoundExpr::Builtin { args, .. }
        | BoundExpr::WasmCall { args, .. }
        | BoundExpr::JsonFn { args, .. } => {
            for a in args {
                visit_referenced_scalar_columns(a, visit);
            }
        }
        BoundExpr::Binary { lhs, rhs, .. } => {
            visit_referenced_scalar_columns(lhs, visit);
            visit_referenced_scalar_columns(rhs, visit);
        }
        // Issue #919・SQL-26 と Issue #921・SQL-26 の合流点: `CASE`／`COALESCE`／
        // `NULLIF` の分岐にも `TEXT` 列参照（`COALESCE(LOWER(text_col), 'x')` 等）が
        // 現れうるため、各分岐へ再帰する（取りこぼすとマスク外参照＝実 NULL の
        // 誤判定になる fail-closed 違反。§3-7 の他 variant と同じ契約）。
        BoundExpr::Case { whens, else_result } => {
            for (c, r) in whens {
                visit_referenced_scalar_columns(c, visit);
                visit_referenced_scalar_columns(r, visit);
            }
            visit_referenced_scalar_columns(else_result, visit);
        }
        BoundExpr::Coalesce(args) | BoundExpr::MinMax { args, .. } => {
            for a in args {
                visit_referenced_scalar_columns(a, visit);
            }
        }
        BoundExpr::Like { lhs, .. } | BoundExpr::RegexMatch { lhs, .. } => {
            visit_referenced_scalar_columns(lhs, visit)
        }
        BoundExpr::NullIf { lhs, rhs } | BoundExpr::IsDistinctFrom { lhs, rhs, .. } => {
            visit_referenced_scalar_columns(lhs, visit);
            visit_referenced_scalar_columns(rhs, visit);
        }
    }
}

/// 式木が参照する `TEXT` 列（[`BoundExpr::TextColumnRef`]）を `mask` へ反映する
/// （Issue #919・§3-7。`sql::aggregate::ReferencedColumns::derive`・`sql::scan`
/// の `decode_tier_for`・`sql::exec` の `needed_column_indices` 計算・
/// `sql::check_constraint` の列マスクが共有する）。戻り値は 1 つでも `TEXT` 列を
/// 参照すれば `true`（[`references_embedding`] と同じ「呼び出し元がデコード
/// tier・延期投影の判定に使う直接シグナル」の位置づけ）。`mask` への反映が
/// `get_mut` の範囲外判定で無視された場合でも、この戻り値を別途
/// `has_scalar_reference` 相当のフラグへ反映することで `DecodeTier::Fast` の
/// 誤選択・`defer_projection` の誤った真化を防ぐ（呼び出し元の責務。
/// security.md「不安全な設計」対応）。`BoundExpr` の全 variant を網羅する
/// `match`（`_` 禁止）とし、新 variant 追加時にここへの追随漏れを
/// コンパイルエラーとして検出する（`references_embedding` と同じ設計意図）。
pub(crate) fn mark_referenced_scalar_columns(expr: &BoundExpr, mask: &mut [bool]) -> bool {
    match expr {
        BoundExpr::TextColumnRef { index }
        | BoundExpr::DateColumnRef { index }
        | BoundExpr::TimestampColumnRef { index }
        | BoundExpr::TimeColumnRef { index }
        | BoundExpr::TimestampTzColumnRef { index }
        | BoundExpr::IntervalColumnRef { index }
        | BoundExpr::JsonbColumnRef { index }
        | BoundExpr::JsonColumnRef { index }
        | BoundExpr::DecimalColumnRef { index }
        | BoundExpr::UuidColumnRef { index }
        | BoundExpr::ByteaColumnRef { index }
        | BoundExpr::ArrayColumnRef { index }
        | BoundExpr::BoolColumnRef { index }
        | BoundExpr::Int8VecDistance { index, .. }
        | BoundExpr::HalfVecColumnRef { index }
        | BoundExpr::HalfVecDistance { index, .. }
        | BoundExpr::BitColumnRef { index }
        | BoundExpr::ColumnRef { index } => {
            if let Some(slot) = mask.get_mut(*index) {
                *slot = true;
            }
            true
        }
        BoundExpr::CorrelatedExists(probe) => {
            for index in probe.probe().outer_columns() {
                if let Some(slot) = mask.get_mut(*index) {
                    *slot = true;
                }
            }
            true
        }
        BoundExpr::CorrelatedScalar(leaf) => {
            for index in leaf.outer_columns() {
                if let Some(slot) = mask.get_mut(*index) {
                    *slot = true;
                }
            }
            true
        }
        BoundExpr::Number(_)
        | BoundExpr::Text(_)
        | BoundExpr::Date(_)
        | BoundExpr::Timestamp(_)
        | BoundExpr::Time(_)
        | BoundExpr::TimestampTz(_)
        | BoundExpr::Interval(_)
        | BoundExpr::IdRef
        | BoundExpr::IdCompare { .. }
        | BoundExpr::VectorRef
        | BoundExpr::VectorDistance { .. }
        | BoundExpr::VectorLiteral(_)
        | BoundExpr::BitLiteral(_)
        | BoundExpr::Numeric(_)
        | BoundExpr::JsonbLiteral(_)
        | BoundExpr::Null => false,
        // 左辺の jsonb 列と、キー／添字の式が参照する列を両方マスクへ反映する
        // （取りこぼすとマスク外参照＝実 NULL の誤判定になるため全て走査する）。
        BoundExpr::ArrayConstructor { .. }
        | BoundExpr::ArrayIndex { .. }
        | BoundExpr::ArraySlice { .. }
        | BoundExpr::ArrayCompare { .. }
        | BoundExpr::ArrayContainment { .. }
        | BoundExpr::ArrayQuantified { .. } => {
            let mut any = false;
            for c in expr.array_children().into_iter().flatten() {
                if mark_referenced_scalar_columns(c, mask) {
                    any = true;
                }
            }
            any
        }
        BoundExpr::JsonAccess { lhs, rhs, .. } => {
            let mut any = mark_referenced_scalar_columns(lhs, mask);
            if let JsonAccessRhs::Key(e) | JsonAccessRhs::Index(e) = rhs {
                if mark_referenced_scalar_columns(e, mask) {
                    any = true;
                }
            }
            any
        }
        // 包含・存在演算子（Issue #1598）。左辺・右辺の式が参照する列を両方反映する。
        BoundExpr::JsonPredicate { lhs, rhs, .. } => {
            let mut any = mark_referenced_scalar_columns(lhs, mask);
            if let Some(e) = rhs.expr() {
                if mark_referenced_scalar_columns(e, mask) {
                    any = true;
                }
            }
            any
        }
        // 連結・削除演算子（Issue #2181）。左辺・右辺の式が参照する列を両方反映する。
        BoundExpr::JsonModify { lhs, rhs, .. } => {
            let mut any = mark_referenced_scalar_columns(lhs, mask);
            if let Some(e) = rhs.expr() {
                if mark_referenced_scalar_columns(e, mask) {
                    any = true;
                }
            }
            any
        }
        // `any`/`fold` は短絡評価となり、先頭の一致以降の引数をマークし損ねる
        // （複数引数が別々の TEXT 列を参照しうる。例: `concat(a, b)`）ため、
        // 明示ループで全引数を必ず走査する（`references_embedding` の `any`
        // 使用とは異なり、ここでは「1 つでも該当するか」だけでなく「該当する
        // 添字をすべて `mask` へ反映する」副作用が主目的）。
        BoundExpr::JsonTextFn(f) => {
            let mut any = false;
            for a in &f.args {
                if mark_referenced_scalar_columns(a, mask) {
                    any = true;
                }
            }
            any
        }
        BoundExpr::ArrayFn(f) => {
            // 短絡させず全引数をマークする（配列列がマスク外になると評価時に `Internal` になる）。
            let mut any = false;
            for a in &f.args {
                if mark_referenced_scalar_columns(a, mask) {
                    any = true;
                }
            }
            any
        }
        BoundExpr::JsonPathFn(f) => {
            // 短絡させず target・vars の両方を必ずマークする。
            let a = mark_referenced_scalar_columns(&f.target, mask);
            let b = f
                .vars
                .as_ref()
                .is_some_and(|v| mark_referenced_scalar_columns(v, mask));
            // PASSING の値式も必ずマークする（取りこぼすと行のマスク外参照が評価時に `Internal` になる）。
            let mut c = false;
            for e in f.passing_exprs() {
                c |= mark_referenced_scalar_columns(e, mask);
            }
            a || b || c
        }
        BoundExpr::Builtin { args, .. }
        | BoundExpr::WasmCall { args, .. }
        | BoundExpr::JsonFn { args, .. } => {
            let mut any = false;
            for a in args {
                if mark_referenced_scalar_columns(a, mask) {
                    any = true;
                }
            }
            any
        }
        BoundExpr::Binary { lhs, rhs, .. } => {
            let l = mark_referenced_scalar_columns(lhs, mask);
            let r = mark_referenced_scalar_columns(rhs, mask);
            l || r
        }
        // Issue #919・SQL-26 と Issue #921・SQL-26 の合流点（`visit_referenced_
        // scalar_columns` と同じ理由。`COALESCE(LOWER(text_col), 'x')` 等）。
        BoundExpr::Case { whens, else_result } => {
            let mut any = false;
            for (c, r) in whens {
                if mark_referenced_scalar_columns(c, mask) {
                    any = true;
                }
                if mark_referenced_scalar_columns(r, mask) {
                    any = true;
                }
            }
            if mark_referenced_scalar_columns(else_result, mask) {
                any = true;
            }
            any
        }
        BoundExpr::Coalesce(args) | BoundExpr::MinMax { args, .. } => {
            let mut any = false;
            for a in args {
                if mark_referenced_scalar_columns(a, mask) {
                    any = true;
                }
            }
            any
        }
        BoundExpr::Like { lhs, .. } | BoundExpr::RegexMatch { lhs, .. } => {
            mark_referenced_scalar_columns(lhs, mask)
        }
        BoundExpr::NullIf { lhs, rhs } | BoundExpr::IsDistinctFrom { lhs, rhs, .. } => {
            let l = mark_referenced_scalar_columns(lhs, mask);
            let r = mark_referenced_scalar_columns(rhs, mask);
            l || r
        }
    }
}

thread_local! {
    /// 距離式（[`BoundExpr::VectorDistance`]）を束縛した累計回数（SQL-74・Issue #2036）。
    /// `sql::parser::bind_in_session_with_limits` が WHERE の束縛の前後で差を取り、距離述語を
    /// 含む文かどうかを判定する（束縛 API の署名を変えずに、`BoundExpr` の全 variant を辿る
    /// 走査を増やさないための経路。束縛は同期で同一スレッド内に完結する）。
    static DISTANCE_BINDS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// 距離式の累計束縛回数を返す（差分の取得専用。折り返しは `wrapping_sub` で扱う）。
pub(crate) fn distance_bind_count() -> u64 {
    DISTANCE_BINDS.with(std::cell::Cell::get)
}

thread_local! {
    /// CHECK 述語の束縛中（[`CheckBindingGuard`] が生きている間）だけ `true`。構文段が型を知らず
    /// 拒否できない jsonb の `-`（[`bind_json_delete`]）を CHECK 本体で `0A000` にするために使う。
    static CHECK_BINDING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

thread_local! {
    /// 式の内側のスカラーサブクエリ（Issue #1848）の解決済みの葉（内部名の添字順）。広域取得の束縛
    /// （`sql::parser::bind_scan_with_dummy_flags`）が [`EmbeddedScalarGuard`] で束縛区間だけ設定し、
    /// `bind_expr_any` の内部名の解決が参照する。束縛 API の署名（`bind_expr` ほか多数）を変えずに
    /// 表を運ぶための経路で、区間外では常に空（解決済みの葉が無い文脈は束縛が `0A000` で拒否する）。
    static EMBEDDED_SCALARS: std::cell::RefCell<Vec<crate::sql::correlated_scalar::CorrelatedScalarRef>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// 式の内側のスカラーサブクエリの葉の表を束縛区間だけ設定する RAII ガード（drop で直前の表へ戻す）。
pub(crate) struct EmbeddedScalarGuard(Vec<crate::sql::correlated_scalar::CorrelatedScalarRef>);

impl EmbeddedScalarGuard {
    pub(crate) fn enter(leaves: Vec<crate::sql::correlated_scalar::CorrelatedScalarRef>) -> Self {
        Self(EMBEDDED_SCALARS.with(|c| c.replace(leaves)))
    }
}

impl Drop for EmbeddedScalarGuard {
    fn drop(&mut self) {
        let prev = std::mem::take(&mut self.0);
        EMBEDDED_SCALARS.with(|c| {
            c.replace(prev);
        });
    }
}

/// 内部名 `name` の埋め込みスカラーサブクエリを葉へ束縛する（[`bind_expr_any`] の `Expr::Ident` 腕）。
fn bind_embedded_scalar_leaf(name: &str) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    let leaf = crate::sql::allowlist::scalar_subquery_placeholder_index(name)
        .and_then(|j| EMBEDDED_SCALARS.with(|c| c.borrow().get(j).cloned()));
    let Some(leaf) = leaf else {
        return Err(SqlSurfaceError::feature_not_supported(
            "scalar subquery inside an expression is not allowed in this context",
        ));
    };
    let ty = leaf.expr_type()?;
    Ok((BoundExpr::CorrelatedScalar(leaf), ty))
}

/// CHECK 述語の束縛区間を示す RAII ガード（`sql::parser::bind_check_predicates` が張る）。
/// drop（panic 時を含む）で直前の値へ戻す。
pub(crate) struct CheckBindingGuard(bool);

impl CheckBindingGuard {
    pub(crate) fn enter() -> Self {
        Self(CHECK_BINDING.with(|c| c.replace(true)))
    }
}

impl Drop for CheckBindingGuard {
    fn drop(&mut self) {
        CHECK_BINDING.with(|c| c.set(self.0));
    }
}

/// [`Expr`] を意味論的に束縛する（`sql::parser::bind_in_session` から呼ばれる公開 API）。
/// 列参照は `schema` から、UDF 呼び出しは `registry` から解決し、UDF はインライン
/// 展開して自己完結した [`BoundExpr`] を返す。`node_budget` は展開後のノード数上限
/// （[`MAX_EXPR_NODES`]）を、呼び出し全体（1 つの `SELECT`/`WHERE` 式項目）で共有する。
/// 整数どうしの算術は投影と同じく整数で計算する（[`ExprArith::Typed`]）。
pub fn bind_expr(
    expr: &Expr,
    schema: &TableSchema,
    registry: &UdfRegistry,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    bind_expr_with_arith(expr, schema, registry, node_budget, ExprArith::Typed)
}

/// 算術の計算の仕方を選べる [`bind_expr`]。`sql::parser` の述語の束縛が、文の条件か保存される定義かに
/// 応じて `arith` を渡す。
pub(crate) fn bind_expr_with_arith(
    expr: &Expr,
    schema: &TableSchema,
    registry: &UdfRegistry,
    node_budget: &mut usize,
    arith: ExprArith,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    let mut env = BindEnv {
        schema: Some(schema),
        params: std::collections::HashMap::new(),
        param_decl: std::collections::HashMap::new(),
        registry,
        case_nesting: 0,
        typed_arith: arith == ExprArith::Typed,
        place: ExprPlace::condition(arith),
        clock: time_fn::current_clock(),
        collation_leaf: false,
        numeric_arith: false,
        exact_int: false,
    };
    bind_expr_in(expr, &mut env, node_budget)
}

/// `array_agg(<式>)` の引数を `ARRAY[<式>]` の 1 要素と同じ型規則で束縛し、結果配列の要素型を返す
/// （SQL-57・Issue #1801。`sql::parser::resolve_array_agg_input` の式経路から呼ばれる。
/// 束縛環境の組み立ては [`bind_expr`] と同じ）。
pub(crate) fn bind_array_agg_element(
    expr: &Expr,
    schema: &TableSchema,
    registry: &UdfRegistry,
    node_budget: &mut usize,
    arith: ExprArith,
) -> Result<(BoundExpr, crate::catalog::ArrayElemType), SqlSurfaceError> {
    let mut env = BindEnv {
        schema: Some(schema),
        params: std::collections::HashMap::new(),
        param_decl: std::collections::HashMap::new(),
        registry,
        case_nesting: 0,
        typed_arith: arith == ExprArith::Typed,
        place: ExprPlace::condition(arith),
        clock: time_fn::current_clock(),
        collation_leaf: false,
        numeric_arith: false,
        exact_int: false,
    };
    crate::sql::array_expr::bind_single_array_element(expr, &mut env, node_budget)
}

/// 式左辺の `<lhs> [NOT] LIKE|ILIKE '<pattern>'` を束縛する（対象ビヘイビア: SQL-54 (3)。
/// Issue #1782）。`sql::parser::bind_where_predicates_recursive` が、左辺が裸の列でない
/// [`WherePredicate::Prefix`](crate::sql::allowlist::WherePredicate::Prefix) に対して呼ぶ。
/// 左辺は [`bind_expr_with_arith`] で束縛し（ICU 照合の列・非バイト列順の `COLLATE` は式の内側として
/// `0A000` で拒否される）、TEXT 以外は `42883`（undefined_function。SQL-54 (3)）で拒否する。
/// パターンは `ILIKE` なら ASCII 畳み込み付き、`LIKE` なら一般形でコンパイルする（長さ超過は
/// `54000`・末尾の孤立エスケープは `22025`）。Like ノード 1 個分を `node_budget` へ課金する。
/// エラー文言は固定の英語で、値・列名を含めない。
#[allow(clippy::too_many_arguments)]
pub(crate) fn bind_like_predicate(
    lhs: &Expr,
    pattern: &str,
    case_insensitive: bool,
    negated: bool,
    schema: &TableSchema,
    registry: &UdfRegistry,
    node_budget: &mut usize,
    arith: ExprArith,
) -> Result<BoundExpr, SqlSurfaceError> {
    *node_budget = node_budget
        .checked_sub(1)
        .ok_or_else(|| SqlSurfaceError::payload_too_large("WHERE expression is too large"))?;
    let (bound, ty) = bind_expr_with_arith(lhs, schema, registry, node_budget, arith)?;
    if ty != ExprType::Text {
        return Err(SqlSurfaceError::undefined_function(
            "operator does not exist: LIKE/ILIKE on a non-text operand",
        ));
    }
    let pattern = if case_insensitive {
        crate::declarative_filter::compile_ilike_pattern(pattern)?
    } else {
        crate::declarative_filter::compile_like_pattern(pattern)?
    };
    Ok(BoundExpr::Like {
        lhs: Box::new(bound),
        pattern,
        negated,
    })
}

/// 投影項目の式を束縛し、結果の列型も返す（Issue #1539・SQL-42。`sql::parser::
/// bind_projection` の `SelectItem::Expr` 分岐から呼ばれる）。[`bind_expr`] との違いは
/// 投影モード（[`BindEnv::typed_arith`]）で束縛する点と、第 3 要素として RowDescription
/// に載せる結果列型（`None` は型を公告できない VECTOR）を返す点。
pub(crate) fn bind_projection_expr(
    expr: &Expr,
    schema: &TableSchema,
    registry: &UdfRegistry,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType, Option<ColumnType>), SqlSurfaceError> {
    let r = bind_projection_expr_json_ok(expr, schema, registry, node_budget)?;
    reject_json_operand(r.1)?;
    Ok(r)
}

/// NoSQL `search` の `highlight`（SEARCH-14 ポインタ・Issue #3056）用に、SQL の
/// `ts_headline(<column>, '<query_text>'[, '<options>']) AS <output_name>` と**同じ束縛結果**の
/// 投影列を得る入口。wire-server の `search` binder から呼ばれる。
///
/// SQL テキストを組み立てず `Expr` の AST を直接構築して [`bind_projection_expr`] へ渡す
/// （第 2 の評価器を作らない。列型検査〔`42804`〕・NULL 伝播・評価時のエラー写像は SQL と同一経路）。
/// `options` が `None` なら 2 引数形、`Some` なら 3 引数形（空文字列で代用しない）。
///
/// `limits` を**明示引数**で受ける理由: NoSQL の bound 検索入口は文実行の束縛スコープ
/// （`sparsevec_limits_scope`）を張らないため、スレッドローカルに頼ると CLI で下げた上限が効かず
/// ハード上限へ戻る（fail-open）。ここで一時的にスコープを張り、渡された上限をペイロードへ焼き込む。
pub fn bind_ts_headline_projection(
    schema: &TableSchema,
    registry: &UdfRegistry,
    column: &str,
    query_text: &str,
    options: Option<&str>,
    limits: crate::headline_limits::HeadlineLimits,
    output_name: &str,
) -> Result<crate::sql::parser::ProjectedColumn, SqlSurfaceError> {
    let mut args = vec![
        Expr::Ident(column.to_string()),
        Expr::String(query_text.to_string()),
    ];
    if let Some(opts) = options {
        args.push(Expr::String(opts.to_string()));
    }
    let expr = Expr::Call {
        name: "ts_headline".to_string(),
        args,
    };
    let _scope = crate::headline_limits::HeadlineLimitsScope::enter(limits);
    let mut node_budget = MAX_EXPR_NODES;
    let (bound, ty, result_ty) = bind_projection_expr(&expr, schema, registry, &mut node_budget)?;
    Ok(crate::sql::parser::ProjectedColumn::Computed {
        name: output_name.to_string(),
        expr: bound,
        ty,
        result_ty,
    })
}

/// 集計後の投影項目（`sql::parser::bind_aggregate_projection_expr`）用の束縛（Issue #1592）。
/// [`bind_projection_expr`] と同じだが、式の最上位が CAST の結果型（numeric・uuid・bytea・配列）
/// の場合は許可する（集計行の出力セルとして投影される位置。結果バイト予算は `sql::group_by` の
/// 投影段が計上する）。jsonb／json の結果は従来どおり `0A000`。式の内側（演算の被演算子・
/// 関数引数・`CASE` 等）の拒否は [`bind_expr_any`] 側の規則のまま維持される。
pub(crate) fn bind_aggregate_projection_expr_top(
    expr: &Expr,
    schema: &TableSchema,
    registry: &UdfRegistry,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType, Option<ColumnType>), SqlSurfaceError> {
    let r = bind_projection_expr_inner(
        expr,
        schema,
        registry,
        node_budget,
        true,
        ExprPlace::PROJECTION,
    )?;
    if !is_cast_only_type(r.1) {
        reject_json_operand(r.1)?;
    }
    Ok(r)
}

/// [`bind_projection_expr`] の jsonb 結果許容版。jsonb の値を扱える呼び出し元（投影項目・
/// 走査と `GROUP BY` の式キー）が使い、それ以外は jsonb 結果を `0A000` で拒否する
/// [`bind_projection_expr`] を使う。
pub(crate) fn bind_projection_expr_json_ok(
    expr: &Expr,
    schema: &TableSchema,
    registry: &UdfRegistry,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType, Option<ColumnType>), SqlSurfaceError> {
    bind_projection_expr_inner(
        expr,
        schema,
        registry,
        node_budget,
        false,
        ExprPlace::PROJECTION,
    )
}

/// 集計の引数と、集計の内側の `ORDER BY` の式を束縛する（Issue #4647。`sql::parser` が使う）。
/// [`bind_projection_expr_json_ok`] との違いは [`ExprPlace::AGGREGATE_ARGUMENT`] で束縛する点だけ。
/// 倍精度で計算する集計（[`ExprArith::Float`]）には使わない。
pub(crate) fn bind_aggregate_input_expr(
    expr: &Expr,
    schema: &TableSchema,
    registry: &UdfRegistry,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType, Option<ColumnType>), SqlSurfaceError> {
    bind_projection_expr_inner(
        expr,
        schema,
        registry,
        node_budget,
        false,
        ExprPlace::AGGREGATE_ARGUMENT,
    )
}

/// [`bind_projection_expr_json_ok`] の本体。`numeric_arith` は集計式項目（Issue #1812）だけ、
/// `place` は [`bind_aggregate_input_expr`] 以外は [`ExprPlace::PROJECTION`]。
fn bind_projection_expr_inner(
    expr: &Expr,
    schema: &TableSchema,
    registry: &UdfRegistry,
    node_budget: &mut usize,
    numeric_arith: bool,
    place: ExprPlace,
) -> Result<(BoundExpr, ExprType, Option<ColumnType>), SqlSurfaceError> {
    let mut env = BindEnv {
        schema: Some(schema),
        params: std::collections::HashMap::new(),
        param_decl: std::collections::HashMap::new(),
        registry,
        case_nesting: 0,
        typed_arith: true,
        place,
        clock: time_fn::current_clock(),
        collation_leaf: false,
        numeric_arith,
        exact_int: false,
    };
    let (bound, ty) = bind_expr_any(expr, &mut env, node_budget)?;
    let col = expr_result_column_type(expr, &bound, ty, Some(schema), registry, false);
    Ok((bound, ty, col))
}

/// `LAG`／`LEAD` の値式と既定値式を束縛し、型を統一する（SQL-64 (1)・Issue #1880。
/// `sql::parser::bind_window_item` から呼ばれる）。型統一の規則は `COALESCE` と同じ
/// （第 2 の型検査を作らない）ため、両式を `COALESCE(<値>, <既定値>)` として束縛し、
/// 統一・変換済みの 2 引数と結果列型を取り出す。この束縛結果は型検査のためだけに使い、
/// 評価では `COALESCE` として実行しない（値が NULL のときに既定値へ落ちてしまうため）。
/// 型が食い違えば `42804`（固定文言）。戻り値は (変換済みの値, 変換済みの既定値,
/// 統一後の式型, 統一後の結果列型)。
pub(crate) fn bind_value_with_default(
    value: &Expr,
    default: &Expr,
    schema: &TableSchema,
    registry: &UdfRegistry,
    node_budget: &mut usize,
) -> Result<(BoundExpr, BoundExpr, ExprType, Option<ColumnType>), SqlSurfaceError> {
    let pair = Expr::Coalesce(vec![value.clone(), default.clone()]);
    let (bound, ty, col) =
        bind_projection_expr(&pair, schema, registry, node_budget).map_err(|e| match e {
            SqlSurfaceError::DatatypeMismatch { .. } => SqlSurfaceError::DatatypeMismatch {
                detail: "LAG/LEAD default value must have the same type as the value".to_string(),
            },
            SqlSurfaceError::FeatureNotSupported { .. } => SqlSurfaceError::FeatureNotSupported {
                detail: "this value type is not supported with a LAG/LEAD default".to_string(),
            },
            other => other,
        })?;
    match bound {
        BoundExpr::Coalesce(args) => {
            let mut it = args.into_iter();
            match (it.next(), it.next(), it.next()) {
                (Some(v), Some(d), None) => Ok((v, d, ty, col)),
                _ => Err(SqlSurfaceError::Internal {
                    detail: "LAG/LEAD value and default pair lost its shape".to_string(),
                }),
            }
        }
        _ => Err(SqlSurfaceError::Internal {
            detail: "LAG/LEAD value and default pair did not bind as COALESCE".to_string(),
        }),
    }
}

/// BIT 列への `UPDATE ... SET` 右辺を束縛する（TABLE-48 (3)・Issue #2023。`sql::set_expr` から呼ばれる）。
///
/// 通常の投影束縛と同じだが、式の最上位が bit 値（`binary_quantize` の結果）であることを許す。
/// それ以外の cast-only 型・jsonb は投影束縛と同じく `0A000` で拒否する。
pub(crate) fn bind_bit_assignment_source(
    expr: &Expr,
    schema: &TableSchema,
    registry: &UdfRegistry,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType, Option<ColumnType>), SqlSurfaceError> {
    let r = bind_projection_expr_inner(
        expr,
        schema,
        registry,
        node_budget,
        false,
        ExprPlace::PROJECTION,
    )?;
    if r.1 != ExprType::Bit {
        reject_json_operand(r.1)?;
    }
    Ok(r)
}

/// 配列列への `UPDATE ... SET` 右辺を束縛する（TABLE-35・Issue #1602。`sql::set_expr` から呼ばれる）。
///
/// 通常の投影束縛と同じだが、右辺が裸の列名のときは CAST の被演算子と同じ規則（配列列を
/// `ArrayColumnRef` の葉として受理）で解決する。これで `SET nums = other_nums` が到達できる。
pub(crate) fn bind_array_assignment_source(
    expr: &Expr,
    schema: &TableSchema,
    registry: &UdfRegistry,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType, Option<ColumnType>), SqlSurfaceError> {
    let mut env = BindEnv {
        schema: Some(schema),
        params: std::collections::HashMap::new(),
        param_decl: std::collections::HashMap::new(),
        registry,
        case_nesting: 0,
        typed_arith: true,
        place: ExprPlace::PROJECTION,
        clock: time_fn::current_clock(),
        collation_leaf: false,
        numeric_arith: false,
        exact_int: false,
    };
    let (bound, ty) = crate::sql::cast::bind_operand(expr, &mut env, node_budget)?;
    let col = expr_result_column_type(expr, &bound, ty, Some(schema), registry, false);
    Ok((bound, ty, col))
}

/// 式内の TEXT 系列参照が持つ照合（列定義の `collation`）を引く。範囲外・スキーマなしは
/// `None`（照合指定なし＝既定）として扱う。
fn column_collation(
    schema: Option<&TableSchema>,
    index: usize,
) -> Option<crate::collation::Collation> {
    schema
        .and_then(|s| s.columns.get(index))
        .and_then(|c| c.collation)
}

/// 照合の比較が結線済みの経路でしか使えないことを保証するガード（TABLE-28・Issue #1610）。
/// 式の比較・JOIN・ウィンドウ・集合演算などは照合を運ばず既定のバイト列順で比較するため、
/// バイト列順でない照合が来たら黙って誤順序にせず `0A000` で拒否する（fail-closed）。
/// バイト列順の照合（`C`／`POSIX`）は常に通る。ICU の照合（Issue #2190）は、比較演算子の葉・
/// ORDER BY・GROUP BY・DISTINCT・MIN/MAX のように照合を運ぶ経路だけがこのガードを経由せず
/// 結線し、それ以外（JOIN・ウィンドウ・式の内側・集計結果の並べ替え等）はここで拒否する。
/// 文言は固定の英語で、テーブル名・列名・値を含めない。
pub(crate) fn require_wired_collation(
    collation: Option<crate::collation::Collation>,
) -> Result<(), SqlSurfaceError> {
    match collation {
        Some(c) if !c.is_byte_order() => Err(SqlSurfaceError::FeatureNotSupported {
            detail: "this collation is not supported in this expression".to_string(),
        }),
        Some(_) | None => Ok(()),
    }
}

/// 式キーを束縛する（式索引と、倍精度で計算する集計の内側の `ORDER BY` が使う。TABLE-25）。
/// [`bind_expr_with_arith`] との違いは jsonb 結果（パス演算子・jsonb 列）を許す点だけ。式索引は定義の版を
/// `arith` に渡し、文の条件に書いた同じ式と同じ木になるようにする（索引を使う判定が木の一致で決まるため）。
/// 文の式キー（`ORDER BY` など）は投影と同じ [`bind_projection_expr_json_ok`] を使う。
pub(crate) fn bind_order_expr(
    expr: &Expr,
    schema: &TableSchema,
    registry: &UdfRegistry,
    node_budget: &mut usize,
    arith: ExprArith,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    let mut env = BindEnv {
        schema: Some(schema),
        params: std::collections::HashMap::new(),
        param_decl: std::collections::HashMap::new(),
        registry,
        case_nesting: 0,
        typed_arith: arith == ExprArith::Typed,
        place: ExprPlace::condition(arith),
        clock: time_fn::current_clock(),
        collation_leaf: false,
        numeric_arith: false,
        exact_int: false,
    };
    bind_expr_any(expr, &mut env, node_budget)
}

/// 束縛済み式の結果列型（RowDescription の型 OID の元）を決める唯一の場所
/// （Issue #1539・SQL-42）。型付き算術の根は `Integer`／`BigInt`／`Real`、整数リテラル
/// 単独は `Integer`／`BigInt`、それ以外は [`ExprType`] の既存写像
/// （`Scalar` → `Double`、`Bool` → `Boolean`、`Text` → `Text`、`Date`、`Timestamp`、
/// `Vector` → `None`）。
pub(crate) fn expr_result_column_type(
    expr: &Expr,
    bound: &BoundExpr,
    ty: ExprType,
    schema: Option<&TableSchema>,
    registry: &UdfRegistry,
    exact_int: bool,
) -> Option<ColumnType> {
    // RETURNS 付き UDF の呼び出しは宣言された戻り値型（Issue #1916）。
    if let Some(col) = udf_return_column_type(expr, registry) {
        return Some(col);
    }
    // `CAST`／`<type> '<literal>'` の結果列の型は変換先の型で決める（SQL-47・Issue #1590）。
    // 値を変えない変換は被演算子の束縛結果をそのまま返す（Issue #1591）ため、型付き算術など
    // 内側の束縛結果より先に判定する。これを欠くと `CAST(NULL AS integer)` が double precision、
    // `CAST(i4 + 1 AS bigint)` が integer として公告される。
    if let Expr::Cast { ty, .. } = expr {
        return ty.result_column_type();
    }
    // `binary_quantize(<VECTOR 列>)` は引数の列の次元をそのまま長さにした `bit(n)`（Issue #2023）。
    // 引数が裸の `NULL` の場合は長さ不明のため、無関係な VECTOR 列の次元を採らず公告しない（text 扱い）。
    if let BoundExpr::Builtin {
        f: BuiltinFn::BinaryQuantize,
        args,
    } = bound
    {
        if !matches!(args.first(), Some(BoundExpr::VectorRef)) {
            return None;
        }
        return schema.and_then(|s| {
            s.columns.iter().find_map(|c| match c.ty {
                ColumnType::Vector(d) => Some(ColumnType::Bit(d)),
                _ => None,
            })
        });
    }
    // `current_schemas(..)` は NULL でも `text[]` を公告する（TABLE-27 (7)・Issue #1718）。
    if matches!(expr, Expr::Call { name, .. } if name.eq_ignore_ascii_case("current_schemas")) {
        return crate::catalog::ArrayType::new(
            crate::catalog::ArrayElemType::Text,
            crate::catalog::MAX_ARRAY_ELEMENTS,
        )
        .ok()
        .map(ColumnType::Array);
    }
    // `jsonb_array_length` は int4（PostgreSQL と同じ。Issue #1599）。
    if matches!(
        bound,
        BoundExpr::JsonFn {
            f: JsonFnKind::ArrayLength,
            ..
        }
    ) {
        return Some(ColumnType::Integer);
    }
    let kind_column = |kind: NumericKind| match kind {
        NumericKind::Int2 => ColumnType::SmallInt,
        NumericKind::Int4 => ColumnType::Integer,
        NumericKind::Int8 => ColumnType::BigInt,
        NumericKind::Float4 => ColumnType::Real,
    };
    if let BoundExpr::Builtin {
        f: BuiltinFn::TypedArith(_, kind) | BuiltinFn::ExactIntArith(_, kind),
        ..
    } = bound
    {
        return Some(kind_column(*kind));
    }
    // `CASE`／`COALESCE`／`NULLIF`／`abs` は分岐・引数の型を透過した PostgreSQL の結果型
    // （整数・real）を公告する（Issue #1812）。
    if ty == ExprType::Scalar
        && matches!(
            expr,
            Expr::Case { .. } | Expr::Coalesce(_) | Expr::NullIf(..) | Expr::Call { .. }
        )
    {
        if let ProjKind::Num(kind) = proj_kind_in_mode(expr, bound, schema, exact_int) {
            return Some(kind_column(kind));
        }
    }
    if let Expr::Number(raw) = expr {
        if let Some(kind) = literal_kind(raw, exact_int) {
            return Some(match kind {
                NumericKind::Int8 => ColumnType::BigInt,
                _ => ColumnType::Integer,
            });
        }
    }
    // `json_array_length` は int4（Issue #2180）。
    if let BoundExpr::JsonTextFn(f) = bound {
        if f.result_is_int4() {
            return Some(ColumnType::Integer);
        }
    }
    // 配列関数（TABLE-35・Issue #1604）。長さ・位置は int4、配列を返す関数は要素型つきの配列。
    if let BoundExpr::ArrayFn(f) = bound {
        if f.result_is_int4() {
            return Some(ColumnType::Integer);
        }
        if let Some(elem) = f.elem {
            if ty == ExprType::Array {
                return crate::catalog::ArrayType::new(elem, crate::catalog::MAX_ARRAY_ELEMENTS)
                    .ok()
                    .map(ColumnType::Array);
            }
        }
    }
    // 配列コンストラクタ・スライスの結果は要素型つきの配列、添字の結果は要素型そのもの
    // （TABLE-35・Issue #1602。整数要素は倍精度ではなく元の整数型を公告する）。
    match bound {
        BoundExpr::ArrayConstructor { elem, .. } | BoundExpr::ArraySlice { elem, .. } => {
            return crate::catalog::ArrayType::new(*elem, crate::catalog::MAX_ARRAY_ELEMENTS)
                .ok()
                .map(ColumnType::Array);
        }
        // `BIT(n)[]` の添字の結果は `bit(n)`（Issue #3235。`n` は要素型が持つ宣言長）。
        BoundExpr::ArrayIndex {
            elem: crate::catalog::ArrayElemType::Bit(n),
            ..
        } => return Some(ColumnType::Bit(*n)),
        BoundExpr::ArrayIndex { elem, .. } => {
            return crate::sql::cast::elem_cast_type(*elem)
                .and_then(|t| t.result_column_type())
                .or_else(|| column_type_for_expr_type(ty));
        }
        _ => {}
    }
    column_type_for_expr_type(ty)
}

/// [`bind_const_expr`] の投影項目版（Issue #1599）。`FROM` なし SELECT の投影項目は jsonb
/// 結果（`jsonb_build_object` 等）を返せるため、jsonb を拒否しない束縛を使う。集計の引数・
/// `WHERE`・`INSERT ... VALUES`（`sql::const_expr`）は従来どおり [`bind_const_expr`]
/// （jsonb を `0A000` で拒否）を使う。
pub(crate) fn bind_const_projection_expr(
    expr: &Expr,
    registry: &UdfRegistry,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType, Option<ColumnType>), SqlSurfaceError> {
    let mut env = BindEnv {
        schema: None,
        params: std::collections::HashMap::new(),
        param_decl: std::collections::HashMap::new(),
        registry,
        case_nesting: 0,
        typed_arith: true,
        place: ExprPlace::PROJECTION,
        clock: time_fn::current_clock(),
        collation_leaf: false,
        numeric_arith: false,
        exact_int: false,
    };
    let (bound, ty) = bind_expr_any(expr, &mut env, node_budget)?;
    let col = expr_result_column_type(expr, &bound, ty, None, registry, false);
    Ok((bound, ty, col))
}

/// [`ExprType`] から結果列型への既存写像（`sql::exec::computed_column_meta` と共有）。
pub(crate) fn column_type_for_expr_type(ty: ExprType) -> Option<ColumnType> {
    match ty {
        ExprType::Scalar => Some(ColumnType::Double),
        ExprType::Bool => Some(ColumnType::Boolean),
        ExprType::Text => Some(ColumnType::Text),
        ExprType::Date => Some(ColumnType::Date),
        ExprType::Timestamp => Some(ColumnType::Timestamp),
        ExprType::Time => Some(ColumnType::Time),
        ExprType::TimestampTz => Some(ColumnType::TimestampTz),
        ExprType::Interval => Some(ColumnType::Interval),
        ExprType::Json => Some(ColumnType::Jsonb),
        ExprType::JsonText => Some(ColumnType::Json),
        ExprType::Numeric => Some(crate::sql::cast::CAST_NUMERIC_RESULT_TYPE),
        ExprType::Uuid => Some(ColumnType::Uuid),
        ExprType::Bytea => Some(ColumnType::Bytea),
        // 配列の要素型は式の型から分からない。`CAST` の結果は `expr_result_column_type` が
        // 変換先の型から決める。
        ExprType::Array => None,
        // 長さ `n` は引数の `VECTOR` 列の次元から `expr_result_column_type` が決める。
        ExprType::Bit => None,
        ExprType::Oid => Some(ColumnType::Oid),
        ExprType::Reg(k) => Some(ColumnType::Reg(k)),
        ExprType::Vector => None,
    }
}

/// 整数形の数値リテラル（先頭 `-` 任意＋数字のみ）を i64 と最小の整数型
/// （i32 に収まれば `Int4`、そうでなければ `Int8`）へ分類する。整数形でない・
/// i64 を超える場合は `None`。`sql::const_select` のリテラル型付けと投影の
/// 型付き算術が同じ判定を共有する（第 2 の実装を作らない。Issue #1539）。
pub(crate) fn classify_integer_literal(raw: &str) -> Option<(i64, NumericKind)> {
    let digits = raw.strip_prefix('-').unwrap_or(raw);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let v = raw.parse::<i64>().ok()?;
    let kind = if i32::try_from(v).is_ok() {
        NumericKind::Int4
    } else {
        NumericKind::Int8
    };
    Some((v, kind))
}

/// 投影の型付き算術・結果型で使う整数リテラル分類。[`classify_integer_literal`] に加え、
/// 投影の評価値は f64 で運ばれ 2^53 を超える整数を厳密に保てないため、|v| > 2^53 の
/// リテラルは整数扱いにせず従来どおり倍精度（`None`）へ落とす（丸めて誤値を返さない。
/// 既知の PG 差分として文書化。Issue #1539）。
fn classify_projection_integer_literal(raw: &str) -> Option<(i64, NumericKind)> {
    let (v, kind) = classify_integer_literal(raw)?;
    (v.unsigned_abs() <= TYPED_INT_EXACT_MAX as u64).then_some((v, kind))
}

/// 整数モード（[`BindEnv::exact_int`]）の整数リテラル分類。先頭 `-` 任意＋桁のみで |v| <= 2^63 のものを i128 と最小の整数型
/// （i32 に収まれば `Int4`、そうでなければ `Int8`）へ分類する。2^63 は `0 - 9223372036854775808` で i64::MIN を作るために許す葉の上限で、
/// 単独で残る値は呼び出し元が i64 範囲で検査する。範囲外・整数形でない場合は `None`（従来の経路）。
pub(crate) fn classify_exact_int_literal(raw: &str) -> Option<(i128, NumericKind)> {
    // パーサは負の整数リテラルを `Expr::Number("-n")` の 1 ノードへ畳むため、先頭 `-` を受理する
    // （負側は -2^63 = i64::MIN まで。大きさの上限は正負で同じ 2^63）。
    let (negative, digits) = match raw.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, raw),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mag = digits.parse::<u64>().ok()?;
    if mag > EXACT_INT_LEAF_MAX {
        return None;
    }
    let v = if negative {
        -i128::from(mag)
    } else {
        i128::from(mag)
    };
    let kind = if i32::try_from(v).is_ok() {
        NumericKind::Int4
    } else {
        NumericKind::Int8
    };
    Some((v, kind))
}

/// 整数モードで葉として許す整数の大きさの上限（2^63）。
const EXACT_INT_LEAF_MAX: u64 = 1 << 63;

/// `i64::MIN` を作る字面 `0 - 9223372036854775808` かどうか。
/// 値ではなく構文で判定する。
pub(crate) fn is_int_min_desugar(op: BinOp, lhs: &Expr, rhs: &Expr) -> bool {
    op == BinOp::Sub
        && matches!(lhs, Expr::Number(l) if l == "0")
        && matches!(rhs, Expr::Number(r) if r == "9223372036854775808")
}

/// 整数モードの整数値を束縛式にする。|v| <= 2^53 は従来どおり `Number`、超える値は scale 0 の
/// `Numeric`（運び手。整数算術・比較・`abs`・`NULLIF`・json 型への変換・畳み込み結果が受け取り、
/// 倍精度だけを扱う位置では `22003`）。
fn exact_int_bound(v: i128) -> Result<BoundExpr, SqlSurfaceError> {
    if v.unsigned_abs() <= TYPED_INT_EXACT_MAX as u128 {
        return Ok(BoundExpr::Number(v as f64));
    }
    crate::numeric::Decimal::from_parts(v, 0)
        .map(BoundExpr::Numeric)
        .map_err(|_| SqlSurfaceError::numeric_out_of_range("integer out of range"))
}

/// 列参照を持たない文脈（`FROM` なし定数式 SELECT。SQL-43・Issue #1531）で式を束縛する。
/// スキーマなしの [`BindEnv`] で [`bind_expr_in`] を呼ぶ薄いラッパーで、`sql::const_select`
/// から呼ばれる。列参照は呼び出し元が事前に拒否する前提だが、万一残っても
/// スキーマ未解決として束縛段が拒否する（fail-closed）。
pub(crate) fn bind_const_expr(
    expr: &Expr,
    registry: &UdfRegistry,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType, Option<ColumnType>), SqlSurfaceError> {
    bind_const_expr_inner(expr, registry, node_budget, false, false)
}

/// [`bind_const_expr`] に NUMERIC 算術モード（[`BindEnv::numeric_arith`]）の指定を足した版
/// （Issue #2799。`const_expr` が内部専用の型付き NUMERIC 値を含む式の畳み込みでだけ `true`）。
pub(crate) fn bind_const_expr_mode(
    expr: &Expr,
    registry: &UdfRegistry,
    node_budget: &mut usize,
    numeric: bool,
) -> Result<(BoundExpr, ExprType, Option<ColumnType>), SqlSurfaceError> {
    // `numeric = false` は定数式の畳み込みの整数モード（Issue #2881。`exact_int`）。
    // 既定モードで束縛する `FROM` なし SELECT は [`bind_const_expr`] を使う。
    bind_const_expr_inner(expr, registry, node_budget, numeric, !numeric)
}

fn bind_const_expr_inner(
    expr: &Expr,
    registry: &UdfRegistry,
    node_budget: &mut usize,
    numeric: bool,
    exact_int: bool,
) -> Result<(BoundExpr, ExprType, Option<ColumnType>), SqlSurfaceError> {
    // Issue #1539・SQL-42: `FROM` なし SELECT も投影と同じ型規則（整数算術は int4／int8）。
    let mut env = BindEnv {
        schema: None,
        params: std::collections::HashMap::new(),
        param_decl: std::collections::HashMap::new(),
        registry,
        case_nesting: 0,
        typed_arith: true,
        place: ExprPlace::PROJECTION,
        clock: time_fn::current_clock(),
        collation_leaf: false,
        numeric_arith: numeric,
        exact_int,
    };
    let (bound, ty) = if numeric {
        // Issue #2799: NUMERIC 算術モードの最上位 NUMERIC 値は受理する（NULL 候補の探索・
        // 短絡判定のプローブが Numeric 型の式を束縛できるようにする）。
        let (b, t) = bind_expr_any(expr, &mut env, node_budget)?;
        if t != ExprType::Numeric {
            reject_json_operand(t)?;
        }
        (b, t)
    } else {
        bind_expr_in(expr, &mut env, node_budget)?
    };
    let col = expr_result_column_type(expr, &bound, ty, None, registry, exact_int);
    Ok((bound, ty, col))
}

/// [`bind_const_expr_mode`] の最上位だけ配列値を許す版（`INSERT ... VALUES` の定数式の畳み込み用。
/// 配列は評価後に PG 配列テキストへ畳まれ、列側の入力関数が列の要素型で解釈し直す。
/// TABLE-35・Issue #1602）。式の内側（演算の被演算子・関数引数・`CASE` 等）の拒否規則は
/// [`bind_expr_any`] 側のまま維持される。
pub(crate) fn bind_const_expr_array_top_mode(
    expr: &Expr,
    registry: &UdfRegistry,
    node_budget: &mut usize,
    numeric: bool,
) -> Result<(BoundExpr, ExprType, Option<ColumnType>), SqlSurfaceError> {
    let exact_int = !numeric;
    let mut env = BindEnv {
        schema: None,
        params: std::collections::HashMap::new(),
        param_decl: std::collections::HashMap::new(),
        registry,
        case_nesting: 0,
        typed_arith: true,
        place: ExprPlace::PROJECTION,
        clock: time_fn::current_clock(),
        collation_leaf: false,
        numeric_arith: numeric,
        exact_int,
    };
    let (bound, ty) = bind_expr_any(expr, &mut env, node_budget)?;
    // Issue #2799: NUMERIC 算術モードの最上位 NUMERIC 値は呼び出し元（`const_expr`）が数値リテラルへ
    // 戻して列側へ渡すため受理する。それ以外の cast-only 型・jsonb は従来どおり拒否する。
    if ty != ExprType::Array && !(numeric && ty == ExprType::Numeric) {
        reject_json_operand(ty)?;
    }
    let col = expr_result_column_type(expr, &bound, ty, None, registry, exact_int);
    Ok((bound, ty, col))
}

/// [`BindEnv::case_nesting`] を 1 段進め、[`MAX_CASE_NESTING`] を超えないか検査する
/// （`bind_case`／`bind_coalesce`／`bind_nullif` が共有する。対象ビヘイビア:
/// SQL-26。Issue #921）。呼び出し元は対応する `exit_case_nesting` を必ず対で呼ぶ
/// （[`bind_with_case_nesting`] 参照）。
fn enter_case_nesting(env: &mut BindEnv<'_>) -> Result<(), SqlSurfaceError> {
    let next = env.case_nesting.checked_add(1).ok_or_else(|| {
        SqlSurfaceError::payload_too_large("CASE/COALESCE/NULLIF nesting exceeds the allowed depth")
    })?;
    if next > MAX_CASE_NESTING {
        return Err(SqlSurfaceError::payload_too_large(
            "CASE/COALESCE/NULLIF nesting exceeds the allowed depth",
        ));
    }
    env.case_nesting = next;
    Ok(())
}

/// `f` を [`BindEnv::case_nesting`] を 1 段進めた状態で実行し、成否によらず
/// 呼び出し前の段数へ戻す（`bind_case`／`bind_coalesce`／`bind_nullif` が共有する）。
fn bind_with_case_nesting<F>(
    env: &mut BindEnv<'_>,
    f: F,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError>
where
    F: FnOnce(&mut BindEnv<'_>) -> Result<(BoundExpr, ExprType), SqlSurfaceError>,
{
    enter_case_nesting(env)?;
    let result = f(env);
    env.case_nesting = env.case_nesting.saturating_sub(1);
    result
}

/// `CASE` の THEN／ELSE・`COALESCE` の引数を束縛する（対象ビヘイビア: SQL-26）。
/// `Expr::Null` はここでのみ特別扱いし、型が未確定のまま [`BoundExpr::Null`] を
/// 返す（`Ok` 側の `None` が「型未確定」を表す）。呼び出し元がすべての兄弟枝の
/// 型を突き合わせて単一化する。
pub(super) fn bind_null_aware(
    expr: &Expr,
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<(BoundExpr, Option<ExprType>), SqlSurfaceError> {
    if matches!(expr, Expr::Null) {
        *node_budget = node_budget
            .checked_sub(1)
            .ok_or_else(|| SqlSurfaceError::payload_too_large("expression is too large"))?;
        return Ok((BoundExpr::Null, None));
    }
    // Issue #1812: 集計式項目では NUMERIC 値を分岐に使える（整数との混在は
    // [`unify_branch_type_numeric`]・[`validate_numeric_branches`] が検査する）。
    if env.numeric_arith {
        let (bound, ty) = bind_expr_any_exact_literal(expr, env, node_budget)?;
        if ty != ExprType::Numeric {
            reject_json_operand(ty)?;
        }
        return Ok((bound, Some(ty)));
    }
    let (bound, ty) = bind_expr_in(expr, env, node_budget)?;
    Ok((bound, Some(ty)))
}

/// [`bind_expr_any`] の数値リテラル版。f64 の検証（2^53・有限性）で束縛できないリテラルは、
/// 正確に表現できる限り `Decimal` として束縛する（numeric 文脈の分岐・関数引数用）。
fn bind_expr_any_exact_literal(
    expr: &Expr,
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    if let Expr::Number(raw) = expr {
        let mut probe = *node_budget;
        if let Err(e) = bind_expr_any(expr, env, &mut probe) {
            return match crate::numeric::parse_literal_exact(raw) {
                Ok(d) => {
                    *node_budget = node_budget.checked_sub(1).ok_or_else(|| {
                        SqlSurfaceError::payload_too_large("expression is too large")
                    })?;
                    Ok((BoundExpr::Numeric(d), ExprType::Numeric))
                }
                Err(_) => Err(e),
            };
        }
    }
    bind_expr_any(expr, env, node_budget)
}

/// 兄弟枝（`CASE` の THEN/ELSE・`COALESCE` の引数）の型を単一化する。NULL 由来の
/// `None` は無視し、非 NULL 同士の型が食い違えば `42804`（`DatatypeMismatch`）で
/// 拒否する（対象ビヘイビア: SQL-26）。
fn unify_branch_type(
    unified: &mut Option<ExprType>,
    ty: Option<ExprType>,
    mismatch_detail: &str,
) -> Result<(), SqlSurfaceError> {
    let Some(t) = ty else { return Ok(()) };
    match *unified {
        None => *unified = Some(t),
        Some(existing) if existing == t => {}
        Some(_) => {
            return Err(SqlSurfaceError::DatatypeMismatch {
                detail: mismatch_detail.to_string(),
            })
        }
    }
    Ok(())
}

/// 単純 CASE（`CASE x WHEN v_i ...`。Issue #3279）の各分岐を検索形の条件 `x = v_i` へ下げる
/// （対象ビヘイビア: SQL-26）。被演算子の構文木は分岐ごとに複製されるため、呼び出し側は
/// 複製前に [`expr_node_count`](crate::sql::where_negation::expr_node_count) を自分のノード予算から
/// 差し引くこと（束縛段 [`bind_case`] は束縛自体の `node_budget` 課金で有界にする）。
/// 被演算子か比較値が裸の `NULL` の分岐は PostgreSQL の `x = NULL`（常に不明）と同じく一致しない
/// ため、条件を `None`（決して真にならない）として返す。
pub(crate) fn simple_case_conditions(operand: &Expr, whens: &[(Expr, Expr)]) -> Vec<Option<Expr>> {
    whens
        .iter()
        .map(|(v, _)| {
            if matches!(operand, Expr::Null) || matches!(v, Expr::Null) {
                None
            } else {
                Some(Expr::Binary {
                    op: BinOp::Eq,
                    lhs: Box::new(operand.clone()),
                    rhs: Box::new(v.clone()),
                })
            }
        })
        .collect()
}

/// `CASE` の各分岐の条件を検索形の式として取り出す（検索形はそのまま借用し、単純形は
/// [`simple_case_conditions`] で `operand = v_i`（NULL を含む分岐は常に不明な `NULL`）へ下げる。
/// Issue #3279）。定数畳み込み・型推論など、条件の意味を解釈する箇所が共有する。
pub(crate) fn case_condition_exprs<'a>(
    operand: Option<&Expr>,
    whens: &'a [(Expr, Expr)],
) -> Vec<std::borrow::Cow<'a, Expr>> {
    match operand {
        None => whens.iter().map(|(c, _)| Cow::Borrowed(c)).collect(),
        Some(op) => simple_case_conditions(op, whens)
            .into_iter()
            .map(|c| Cow::Owned(c.unwrap_or(Expr::Null)))
            .collect(),
    }
}

thread_local! {
    /// `clock_timestamp()` を束縛した累計回数（Issue #3279）。単純 CASE の被演算子が（宣言的 UDF の
    /// 本体経由を含め）壁時計を読むかを、束縛の前後の差で判定する。束縛は同期・同一スレッド内で完結する。
    static CLOCK_TIMESTAMP_BINDS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// 展開中の UDF 本体で、`clock_timestamp()` を含む実引数に束縛されたパラメータ名（小文字。
    /// Issue #3279）。束縛済み実引数は本体のパラメータ参照で複製されるだけで
    /// `clock_timestamp()` の束縛を通らないため、参照時に [`CLOCK_TIMESTAMP_BINDS`] を加算して
    /// 単純 CASE の被演算子判定へ伝える。UDF 呼び出しごとに差し替え・復元する（字句スコープ）。
    static CLOCK_PARAMS: std::cell::RefCell<std::collections::HashSet<String>> =
        std::cell::RefCell::new(std::collections::HashSet::new());
}

/// 単純 CASE の一致しない分岐の片側を束縛する（裸の `NULL` は [`BoundExpr::Null`]。1 ノード課金）。
fn bind_null_side(
    e: &Expr,
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<BoundExpr, SqlSurfaceError> {
    if matches!(e, Expr::Null) {
        *node_budget = node_budget
            .checked_sub(1)
            .ok_or_else(|| SqlSurfaceError::payload_too_large("expression is too large"))?;
        Ok(BoundExpr::Null)
    } else {
        Ok(bind_expr_in(e, env, node_budget)?.0)
    }
}

/// 束縛段で `CASE` を束縛する（対象ビヘイビア: SQL-26）。`sql::allowlist::Parser` が構文段で
/// WHEN 内の論理演算を拒否済みのため、検索形の `cond` は常に比較の [`Expr::Binary`] である。
/// 単純形（`operand` が `Some`。Issue #3279）は各分岐を [`simple_case_conditions`] の規則で
/// `operand = v_i` として束縛する（NULL を含む分岐は一致しない条件 [`BoundExpr::Null`]）。
fn bind_case(
    operand: Option<&Expr>,
    whens: &[(Expr, Expr)],
    else_result: &Option<Box<Expr>>,
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    if whens.len() > MAX_CASE_BRANCHES {
        return Err(SqlSurfaceError::payload_too_large(
            "CASE has too many WHEN branches",
        ));
    }
    if let Some(op) = operand {
        // 被演算子は分岐ごとに束縛し直す。壁時計を読む被演算子（宣言的 UDF の本体経由を含む）は
        // 1 回評価の契約と食い違うため、束縛を 1 度試行して `clock_timestamp()` の束縛有無で判定する。
        if whens.len() > 1 && !matches!(op, Expr::Null) {
            let before = CLOCK_TIMESTAMP_BINDS.with(std::cell::Cell::get);
            let mut probe_budget = *node_budget;
            bind_expr_in(op, env, &mut probe_budget)?;
            if CLOCK_TIMESTAMP_BINDS.with(std::cell::Cell::get) != before {
                return Err(SqlSurfaceError::FeatureNotSupported {
                    detail: "clock_timestamp() as a simple CASE operand with multiple WHEN branches is not supported".to_string(),
                });
            }
        }
    }
    bind_with_case_nesting(env, |env| {
        let mut bound_whens = Vec::with_capacity(whens.len());
        let mut unified: Option<ExprType> = None;
        let mut branch_tys: Vec<Option<ExprType>> = Vec::new();
        let simple_conds = operand.map(|op| simple_case_conditions(op, whens));
        for (idx, (cond, result)) in whens.iter().enumerate() {
            let (cond_bound, cond_ty) = match (&simple_conds, operand) {
                (Some(conds), Some(op)) => match conds.get(idx).and_then(Option::as_ref) {
                    Some(lowered) => {
                        // 被演算子が文字列リテラル（unknown）で比較値が文字列リテラルでない場合、
                        // PostgreSQL は被演算子を先に text へ確定して比較するため、比較値の型が
                        // text でなければ拒否する（分岐ごとに比較相手の型へ再解釈しない）。
                        if matches!(op, Expr::String(_)) && !matches!(cond, Expr::String(_)) {
                            let mut probe_budget = *node_budget;
                            let (_, vty) = bind_expr_in(cond, env, &mut probe_budget)?;
                            if vty != ExprType::Text {
                                return Err(SqlSurfaceError::DatatypeMismatch {
                                    detail: "simple CASE operand of unknown type is resolved as text and cannot be compared with a non-text value".to_string(),
                                });
                            }
                        }
                        bind_expr_in(lowered, env, node_budget)?
                    }
                    None => {
                        // 一致しない分岐（NULL を含む）でも、NULL でない側を束縛して列の存在・型・
                        // 権限を検査し、評価時も `x = NULL`／`NULL = v` として両辺を評価する
                        // （`eval_binary` は両辺の評価後に NULL を伝播するため、被演算子の実行時
                        // エラー〔22012 等〕を検索形と同じく保つ）。
                        let l = bind_null_side(op, env, node_budget)?;
                        let r = bind_null_side(cond, env, node_budget)?;
                        *node_budget = node_budget.checked_sub(1).ok_or_else(|| {
                            SqlSurfaceError::payload_too_large("expression is too large")
                        })?;
                        (
                            BoundExpr::Binary {
                                op: BinOp::Eq,
                                lhs: Box::new(l),
                                rhs: Box::new(r),
                            },
                            ExprType::Bool,
                        )
                    }
                },
                _ => bind_expr_in(cond, env, node_budget)?,
            };
            if cond_ty != ExprType::Bool {
                return Err(SqlSurfaceError::DatatypeMismatch {
                    detail: "CASE WHEN condition must be a boolean comparison".to_string(),
                });
            }
            let (result_bound, result_ty) = bind_null_aware(result, env, node_budget)?;
            unify_branch_type_numeric(
                env,
                &mut unified,
                result_ty,
                "CASE branches must have the same type",
            )?;
            branch_tys.push(result_ty);
            bound_whens.push((cond_bound, result_bound));
        }
        let mut else_ty = None;
        let else_bound = match else_result {
            Some(expr) => {
                let (b, t) = bind_null_aware(expr, env, node_budget)?;
                unify_branch_type_numeric(
                    env,
                    &mut unified,
                    t,
                    "CASE branches must have the same type",
                )?;
                else_ty = t;
                b
            }
            None => BoundExpr::Null,
        };
        let final_ty = unified.ok_or_else(|| SqlSurfaceError::FeatureNotSupported {
            detail: "CASE expression with only NULL results has no determinable type".to_string(),
        })?;
        let mut branches: Vec<(&Expr, &BoundExpr, Option<ExprType>)> = whens
            .iter()
            .zip(bound_whens.iter())
            .zip(branch_tys.iter())
            .map(|(((_, r), (_, br)), t)| (r, br, *t))
            .collect();
        if let Some(e) = else_result {
            branches.push((e, &else_bound, else_ty));
        }
        if final_ty == ExprType::Numeric && env.numeric_arith {
            validate_numeric_branches(
                &branches,
                env.schema,
                "CASE branches must have the same type",
            )?;
        }
        // 統一後の結果型へ各分岐の値を実際に変換する（NUMERIC・real。評価値の型と結果型を一致させる）。
        let coercion = branch_coercion(env, final_ty, &branches);
        let schema = env.schema;
        let bound_whens: Vec<(BoundExpr, BoundExpr)> = bound_whens
            .into_iter()
            .zip(whens.iter())
            .zip(branch_tys.iter())
            .map(|(((c, r), (_, re)), t)| (c, coerce_branch(coercion, re, r, *t, schema)))
            .collect();
        let else_bound = match else_result {
            Some(e) => coerce_branch(coercion, e, else_bound, else_ty, schema),
            None => else_bound,
        };
        Ok((
            BoundExpr::Case {
                whens: bound_whens,
                else_result: Box::new(else_bound),
            },
            final_ty,
        ))
    })
}

/// `COALESCE(<arg>, ...)` を束縛する（対象ビヘイビア: SQL-26）。
fn bind_coalesce(
    args: &[Expr],
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    if args.len() > MAX_CALL_ARGS {
        return Err(SqlSurfaceError::payload_too_large(
            "too many call arguments",
        ));
    }
    bind_with_case_nesting(env, |env| {
        let mut bound_args = Vec::with_capacity(args.len());
        let mut unified: Option<ExprType> = None;
        let mut arg_tys: Vec<Option<ExprType>> = Vec::with_capacity(args.len());
        for a in args {
            let (b, t) = bind_null_aware(a, env, node_budget)?;
            unify_branch_type_numeric(
                env,
                &mut unified,
                t,
                "COALESCE arguments must have the same type",
            )?;
            arg_tys.push(t);
            bound_args.push(b);
        }
        let final_ty = unified.ok_or_else(|| SqlSurfaceError::FeatureNotSupported {
            detail: "COALESCE with only NULL arguments has no determinable type".to_string(),
        })?;
        let branches: Vec<(&Expr, &BoundExpr, Option<ExprType>)> = args
            .iter()
            .zip(bound_args.iter())
            .zip(arg_tys.iter())
            .map(|((a, b), t)| (a, b, *t))
            .collect();
        if final_ty == ExprType::Numeric && env.numeric_arith {
            validate_numeric_branches(
                &branches,
                env.schema,
                "COALESCE arguments must have the same type",
            )?;
        }
        let coercion = branch_coercion(env, final_ty, &branches);
        let schema = env.schema;
        let bound_args: Vec<BoundExpr> = bound_args
            .into_iter()
            .zip(args.iter())
            .zip(arg_tys.iter())
            .map(|((b, a), t)| coerce_branch(coercion, a, b, *t, schema))
            .collect();
        Ok((BoundExpr::Coalesce(bound_args), final_ty))
    })
}

/// `GREATEST(<arg>, ...)`／`LEAST(<arg>, ...)` を束縛する（対象ビヘイビア: SQL-65 ポインタ。
/// Issue #1909）。引数型の統一は `COALESCE` と同じ規則（[`unify_branch_type_numeric`]）で、
/// 統一できなければ `42804`。統一後の型が比較器を持たない場合は fail-closed で拒否する
/// （`Vector` は比較演算子が無いため `42883`、その他の未対応型は `0A000`）。引数個数の
/// 上限は `bind_call` 入口（[`MAX_FUNCTION_CALL_ARGS`]・`54023`）が検査済み。
fn bind_min_max(
    op: MinMaxOp,
    args: &[Expr],
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    bind_with_case_nesting(env, |env| {
        let mut bound_args = Vec::with_capacity(args.len());
        let mut unified: Option<ExprType> = None;
        let mut arg_tys: Vec<Option<ExprType>> = Vec::with_capacity(args.len());
        for a in args {
            let (b, t) = bind_null_aware(a, env, node_budget)?;
            unify_branch_type_numeric(
                env,
                &mut unified,
                t,
                "GREATEST/LEAST arguments must have the same type",
            )?;
            arg_tys.push(t);
            bound_args.push(b);
        }
        let final_ty = unified.ok_or_else(|| SqlSurfaceError::FeatureNotSupported {
            detail: "GREATEST/LEAST with only NULL arguments has no determinable type".to_string(),
        })?;
        match final_ty {
            ExprType::Scalar
            | ExprType::Text
            | ExprType::Date
            | ExprType::Timestamp
            | ExprType::Time
            | ExprType::TimestampTz => {}
            ExprType::Vector => {
                return Err(SqlSurfaceError::undefined_function(
                    "GREATEST/LEAST does not support vector arguments",
                ));
            }
            _ => {
                return Err(SqlSurfaceError::FeatureNotSupported {
                    detail: "GREATEST/LEAST does not support this argument type".to_string(),
                });
            }
        }
        let branches: Vec<(&Expr, &BoundExpr, Option<ExprType>)> = args
            .iter()
            .zip(bound_args.iter())
            .zip(arg_tys.iter())
            .map(|((a, b), t)| (a, b, *t))
            .collect();
        let coercion = branch_coercion(env, final_ty, &branches);
        let schema = env.schema;
        let bound_args: Vec<BoundExpr> = bound_args
            .into_iter()
            .zip(args.iter())
            .zip(arg_tys.iter())
            .map(|((b, a), t)| coerce_branch(coercion, a, b, *t, schema))
            .collect();
        Ok((
            BoundExpr::MinMax {
                op,
                args: bound_args,
            },
            final_ty,
        ))
    })
}

/// `NULLIF(<lhs>, <rhs>)` を束縛する（対象ビヘイビア: SQL-26）。両辺は既存の `=`
/// 演算子と同じ型集合（`Scalar`／`Text`／`DATE`／`TIMESTAMP`）を受理する
/// （`Vector`/`Bool` の等価比較は式層に存在しない）。
fn bind_nullif(
    lhs: &Expr,
    rhs: &Expr,
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    // `NULLIF(a, b)` は `a = b` と等価な意味論（PostgreSQL 互換。`docs/spec/04-behavior/
    // sql-surface.md` SQL-26）を持つため、`=` 演算子（`bind_binary`）と同じ型の組
    // （`(Text, Text)`・`(Date/Timestamp, Date/Timestamp)`）を受理する。`unify_branch_type` は
    // 完全一致の型統一（`CASE` と共通）しか扱えないため、`DATE`⋈`TIMESTAMP` の昇格
    // （`DATE` 側を深夜 0 時の `TIMESTAMP` へ）は `bind_binary` の Eq 分岐と同じ規則をここで適用する。
    bind_with_case_nesting(env, |env| {
        let (lhs_b, lhs_t) = bind_null_aware(lhs, env, node_budget)?;
        let (rhs_b, rhs_t) = bind_null_aware(rhs, env, node_budget)?;
        for t in [lhs_t, rhs_t].into_iter().flatten() {
            if !matches!(
                t,
                ExprType::Scalar
                    | ExprType::Text
                    | ExprType::Date
                    | ExprType::Timestamp
                    | ExprType::Time
                    | ExprType::TimestampTz
            ) {
                return Err(SqlSurfaceError::DatatypeMismatch {
                    detail: "NULLIF arguments must be scalar, text, date, timestamp, or time"
                        .to_string(),
                });
            }
        }
        let (lhs_b, rhs_b, result_ty) = match (lhs_t, rhs_t) {
            (Some(ExprType::Date), Some(ExprType::Timestamp)) => {
                (wrap_date_to_timestamp(lhs_b), rhs_b, ExprType::Timestamp)
            }
            (Some(ExprType::Timestamp), Some(ExprType::Date)) => {
                (lhs_b, wrap_date_to_timestamp(rhs_b), ExprType::Timestamp)
            }
            _ => {
                let mut unified: Option<ExprType> = None;
                unify_branch_type(
                    &mut unified,
                    lhs_t,
                    "NULLIF arguments must have the same type",
                )?;
                unify_branch_type(
                    &mut unified,
                    rhs_t,
                    "NULLIF arguments must have the same type",
                )?;
                let ty = unified.ok_or_else(|| SqlSurfaceError::FeatureNotSupported {
                    detail: "NULLIF(NULL, NULL) has no determinable type".to_string(),
                })?;
                (lhs_b, rhs_b, ty)
            }
        };
        Ok((
            BoundExpr::NullIf {
                lhs: Box::new(lhs_b),
                rhs: Box::new(rhs_b),
            },
            result_ty,
        ))
    })
}

/// 型なし文字列リテラルを、比較相手の型（DATE／TIMESTAMP／TIME／TIMESTAMPTZ）の型付きリテラル
/// 式へ解釈する（[`bind_is_distinct_from`] 専用。INTERVAL は式経路の `=` が未対応のため対象外）。
/// 相手がそれ以外の型なら `None`。返す [`Expr`] は呼び出し側が [`bind_expr_any`] で束縛する
/// （TIMESTAMPTZ のゾーン無し入力は束縛時のセッション TZ で確定する）。解析失敗の SQLSTATE と
/// メッセージは型付きリテラル（`sql::allowlist::Parser::parse_primary_expr`）と同じ写像で、
/// エラーにリテラル本文は含めない。
fn bind_datetime_text_literal(
    s: &str,
    other_ty: ExprType,
) -> Option<Result<Expr, SqlSurfaceError>> {
    use crate::datetime::DateTimeLiteralError;
    let map_dt = |e: DateTimeLiteralError| match e {
        DateTimeLiteralError::Format(d) => SqlSurfaceError::invalid_datetime_format(d),
        DateTimeLiteralError::Overflow(d) => SqlSurfaceError::datetime_field_overflow(d),
    };
    match other_ty {
        ExprType::Date => Some(
            crate::datetime::parse_date(s)
                .map(Expr::DateLiteral)
                .map_err(map_dt),
        ),
        ExprType::Timestamp => Some(
            crate::datetime::parse_timestamp(s)
                .map(Expr::TimestampLiteral)
                .map_err(map_dt),
        ),
        ExprType::Time => Some(
            crate::datetime::parse_time(s)
                .map(Expr::TimeLiteral)
                .map_err(map_dt),
        ),
        ExprType::TimestampTz => Some(crate::sql::allowlist::parse_timestamptz_expr_literal(s)),
        _ => None,
    }
}

/// `<lhs> IS [NOT] DISTINCT FROM <rhs>` を束縛する（対象ビヘイビア: SQL-54。Issue #1783）。
///
/// `sql::allowlist::Parser::parse_regex_rest` が作る [`Expr::RegexMatch`] を束縛する
/// （対象ビヘイビア: SQL-55。Issue #1787）。左辺は通常の式束縛（ICU 照合の列・非バイト列順の
/// `COLLATE` は式の内側として `0A000`）で、TEXT 以外は `42883`。パターンは文字列リテラルなら
/// 現在の上限（`sql::regex_op`）で 1 回だけコンパイルし（不正は `2201B`・非対応は `0A000`・
/// 上限超過は `54000`）、`NULL` なら結果が常に NULL の形で保持する。PG と違い行が 0 件でも
/// 不正パターンを拒否する（fail-closed）。結果型は [`ExprType::Bool`]。
fn bind_regex_match(
    negated: bool,
    case_insensitive: bool,
    lhs: &Expr,
    pattern: &Expr,
    raw_pattern_len: Option<usize>,
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    *node_budget = node_budget
        .checked_sub(1)
        .ok_or_else(|| SqlSurfaceError::payload_too_large("WHERE expression is too large"))?;
    let (bound, ty) = bind_expr_in(lhs, env, node_budget)?;
    if ty != ExprType::Text {
        return Err(SqlSurfaceError::undefined_function(
            "operator does not exist: regular expression match on a non-text operand",
        ));
    }
    // パターン側の `COLLATE` を剥がす。最も外側が実効で、剥がす段数も予算へ課金する。
    let mut pattern = pattern;
    let mut collation = None;
    while let Expr::Collate {
        expr,
        collation: applied,
    } = pattern
    {
        *node_budget = node_budget
            .checked_sub(1)
            .ok_or_else(|| SqlSurfaceError::payload_too_large("WHERE expression is too large"))?;
        collation.get_or_insert(*applied);
        pattern = expr;
    }
    if let Some(collation) = collation {
        // 左辺の明示照合との食い違いは `42P21`。未結線（非バイト列順）の照合は `0A000`。
        if let Some(derived) = derive_leaf_collation(lhs, env) {
            derived.merge(CollDerivation::Explicit(collation))?;
        }
        require_wired_collation(Some(collation))?;
    }
    let (pattern, compiled) = match pattern {
        Expr::Null => (None, None),
        Expr::String(p) => {
            let c =
                crate::sql::regex_op::compile_regex_pattern(p, case_insensitive, raw_pattern_len)?;
            (Some(p.clone()), Some(c))
        }
        // 構文段が来させない形。多層防御として fail-closed。
        _ => {
            return Err(SqlSurfaceError::Internal {
                detail: "regular expression pattern must be a string literal".to_string(),
            })
        }
    };
    Ok((
        BoundExpr::RegexMatch {
            negated,
            case_insensitive,
            lhs: Box::new(bound),
            pattern,
            compiled,
        },
        ExprType::Bool,
    ))
}

/// `sql::allowlist::Parser::parse_expression_predicate` が作る [`Expr::IsDistinctFrom`] を
/// 受け、結果型は常に [`ExprType::Bool`]（NULL を返さない）。両辺が非 NULL リテラルでない
/// 通常の組は `=` と完全に同じ束縛（未知型リテラルの解釈・float リテラル・照合導出・型不一致の
/// SQLSTATE）を共有するため、`Binary { Eq }` を [`bind_expr_any`] へ通し、結果が素の
/// `BoundExpr::Binary { op: Eq }` のときだけ両辺を載せ替える。それ以外（ICU 照合・配列どうし等）
/// は v1 の対象外として `0A000` で fail-closed に拒否する。裸の `NULL` 側は型を決められないため
/// 反対側だけを束縛し、`=` が存在しない型（`json`・vector 等）は拒否する（jsonb は
/// 非 NULL 経路の等価と同じく受理する）。
fn bind_is_distinct_from(
    negated: bool,
    lhs: &Expr,
    rhs: &Expr,
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    let mk = |l: BoundExpr, r: BoundExpr| {
        (
            BoundExpr::IsDistinctFrom {
                negated,
                lhs: Box::new(l),
                rhs: Box::new(r),
            },
            ExprType::Bool,
        )
    };
    let unsupported_operand = || SqlSurfaceError::FeatureNotSupported {
        detail: "IS DISTINCT FROM is not supported for this operand type".to_string(),
    };
    match (matches!(lhs, Expr::Null), matches!(rhs, Expr::Null)) {
        (true, true) => {
            *node_budget = node_budget
                .checked_sub(2)
                .ok_or_else(|| SqlSurfaceError::payload_too_large("expression is too large"))?;
            Ok(mk(BoundExpr::Null, BoundExpr::Null))
        }
        (true, false) | (false, true) => {
            *node_budget = node_budget
                .checked_sub(1)
                .ok_or_else(|| SqlSurfaceError::payload_too_large("expression is too large"))?;
            let other = if matches!(lhs, Expr::Null) { rhs } else { lhs };
            let (bound, ty) = bind_expr_any(other, env, node_budget)?;
            if !matches!(
                ty,
                ExprType::Scalar
                    | ExprType::Text
                    | ExprType::Date
                    | ExprType::Timestamp
                    | ExprType::Time
                    | ExprType::TimestampTz
                    | ExprType::Interval
                    | ExprType::Bool
                    | ExprType::Oid
                    | ExprType::Reg(_)
                    | ExprType::Json
            ) {
                return Err(unsupported_operand());
            }
            Ok(if matches!(lhs, Expr::Null) {
                mk(BoundExpr::Null, bound)
            } else {
                mk(bound, BoundExpr::Null)
            })
        }
        (false, false) => {
            // 日付時刻系の列・式と型なし文字列リテラルの比較。`=` の列×リテラルは宣言的レーン
            // （`Compare`）が担うが、式経路の `=` は文字列を TEXT と見て `42883` になるため、
            // ここでは反対側の型（DATE／TIMESTAMP）でリテラルを解釈する（PostgreSQL の
            // unknown 型リテラルの解決と同じ。解析失敗の SQLSTATE は型付きリテラルと同じ）。
            let literal_side = match (lhs, rhs) {
                (Expr::String(s), other) if !matches!(other, Expr::String(_)) => {
                    Some((true, s, other))
                }
                (other, Expr::String(s)) if !matches!(other, Expr::String(_)) => {
                    Some((false, s, other))
                }
                _ => None,
            };
            if let Some((literal_on_left, s, other)) = literal_side {
                // 事前束縛は日時型の判定専用。日時型でなければ結果を捨てて下の `=` 経路で
                // 再束縛するため、予算を巻き戻して同じ部分木を二重に課金しない。
                let budget_before = *node_budget;
                let (other_b, other_t) = bind_expr_any(other, env, node_budget)?;
                if let Some(lit) = bind_datetime_text_literal(s, other_t) {
                    // リテラル 1 ノード分の課金は `bind_expr_any` が行う。
                    let (lit, _) = bind_expr_any(&lit?, env, node_budget)?;
                    return Ok(if literal_on_left {
                        mk(lit, other_b)
                    } else {
                        mk(other_b, lit)
                    });
                }
                *node_budget = budget_before;
            }
            let eq = Expr::Binary {
                op: BinOp::Eq,
                lhs: Box::new(lhs.clone()),
                rhs: Box::new(rhs.clone()),
            };
            match bind_expr_any(&eq, env, node_budget)? {
                (
                    BoundExpr::Binary {
                        op: BinOp::Eq,
                        lhs,
                        rhs,
                    },
                    ExprType::Bool,
                ) => Ok(mk(*lhs, *rhs)),
                _ => Err(unsupported_operand()),
            }
        }
    }
}

fn bind_expr_in(
    expr: &Expr,
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    let (bound, ty) = bind_expr_any(expr, env, node_budget)?;
    reject_json_operand(ty)?;
    Ok((bound, ty))
}

/// CHECK 述語の束縛中か（`sql::cast::bind_cast` が、全テナントを走査する検証経路へ値の変換を
/// 持ち込まないために参照する。Issue #1591）。
pub(super) fn in_check_binding() -> bool {
    CHECK_BINDING.with(std::cell::Cell::get)
}

/// 投影と `CAST` の被演算子だけが消費できる式の型（Issue #1591・#1592）か。比較・算術・関数引数・
/// `CASE` 等・集計・代入へ流れた場合は [`numeric_operand_unsupported`] で拒否する。
pub(super) fn is_cast_only_type(ty: ExprType) -> bool {
    matches!(
        ty,
        ExprType::Numeric
            | ExprType::Uuid
            | ExprType::Bytea
            | ExprType::Array
            | ExprType::Bit
            | ExprType::Oid
            | ExprType::Reg(_)
    )
}

/// numeric／uuid／bytea／配列の値（[`ExprType::Numeric`]・[`ExprType::Uuid`]・[`ExprType::Bytea`]・
/// [`ExprType::Array`]）を消費できない位置へ流れた場合の `0A000`（Issue #1591・#1592）。
pub(super) fn numeric_operand_unsupported() -> SqlSurfaceError {
    SqlSurfaceError::FeatureNotSupported {
        detail: "a value produced by CAST can only be projected or cast again".to_string(),
    }
}

/// [`is_cast_only_type`] の型 `ty` を消費できない位置へ流れた場合の `0A000`。bit 値（Issue #2023）は
/// `CAST` の被演算子にもなれないため、「CAST が作った値」の文言を使わず専用の固定文言にする。
pub(super) fn cast_only_unsupported(ty: ExprType) -> SqlSurfaceError {
    if ty == ExprType::Bit {
        return SqlSurfaceError::FeatureNotSupported {
            detail: "a bit value can only be projected or assigned to a BIT column".to_string(),
        };
    }
    numeric_operand_unsupported()
}

/// jsonb 値（[`ExprType::Json`]）を消費できない位置（算術・関数引数・`CASE`／
/// `COALESCE`／`NULLIF`・集計・代入）へ流れた場合の `0A000`（Issue #1596。比較・ORDER BY・
/// 投影・パス演算子の左辺は Issue #1597 までに対応済みで、それ以外は fail-closed に拒否する）。
pub(crate) fn reject_json_operand(ty: ExprType) -> Result<(), SqlSurfaceError> {
    // numeric 値（Issue #1591）は投影と CAST の被演算子だけが消費できる。
    if is_cast_only_type(ty) {
        return Err(cast_only_unsupported(ty));
    }
    if ty == ExprType::Json {
        return Err(SqlSurfaceError::FeatureNotSupported {
            detail: "a jsonb value can only be projected, compared, ordered, or used as an operand of a JSON operator or jsonb function"
                .to_string(),
        });
    }
    // `json` 値（Issue #2180）は比較・並べ替えの演算子を持たない（`42883` は比較・
    // ORDER BY・GROUP BY の各束縛が返す）。それ以外の位置は fail-closed に `0A000`。
    if ty == ExprType::JsonText {
        return Err(SqlSurfaceError::FeatureNotSupported {
            detail: "a json value can only be projected or used with a JSON path operator or json function"
                .to_string(),
        });
    }
    Ok(())
}

/// [`bind_expr_in`] の本体。jsonb 型の結果を返しうる（投影・パス演算子の左辺は
/// この関数を直接呼び、それ以外の消費側は [`bind_expr_in`] 経由で jsonb を拒否する）。
pub(super) fn bind_expr_any(
    expr: &Expr,
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    let place = env.place;
    if !place.condition {
        return bind_expr_any_scoped(expr, env, node_budget);
    }
    let remainder = match expr {
        Expr::Binary { op, .. } => *op == BinOp::Rem,
        Expr::Call { name, .. } => name.eq_ignore_ascii_case("mod"),
        _ => false,
    };
    if remainder && calls_non_integer_udf(expr, env.registry) {
        return with_float_arith(env, |env| bind_expr_any_scoped(expr, env, node_budget));
    }
    env.place = place.of_children(expr);
    let result = bind_expr_any_scoped(expr, env, node_budget);
    env.place = place;
    match expr {
        Expr::Call { name, .. } if place.operand => {
            Ok(with_declared_result_kind(expr, name, result?, env))
        }
        _ => result,
    }
}

/// `f` を、以前の計算（倍精度の算術）の束縛で実行する（Issue #4647）。整数の種別が要る文を新しく受理しない
/// ために、条件・集計の引数の一部だけを戻す。
fn with_float_arith<T>(env: &mut BindEnv<'_>, f: impl FnOnce(&mut BindEnv<'_>) -> T) -> T {
    let saved = (env.typed_arith, env.place);
    (env.typed_arith, env.place) = (false, ExprPlace::PROJECTION);
    let result = f(env);
    (env.typed_arith, env.place) = saved;
    result
}

/// 結果が整数と宣言されていない UDF の呼び出しを含むか（Issue #4647）。結果の種別は展開後の本体から
/// 整数に見えることがあるため、整数だけを受理する演算（`%` など）の束縛が調べる。
pub(crate) fn calls_non_integer_udf(expr: &Expr, registry: &UdfRegistry) -> bool {
    let mut stack = vec![expr];
    while let Some(e) = stack.pop() {
        if let Expr::Call { name, .. } = e {
            let kind = registry
                .get(name)
                .filter(|_| !is_builtin_function_name(name))
                .map(|def| def.return_type.as_ref().and_then(|t| t.numeric_kind()));
            if matches!(kind, Some(None | Some(NumericKind::Float4))) {
                return true;
            }
        }
        crate::sql::allowlist::push_expr_children(e, &mut stack);
    }
    false
}

/// `+ - * /`・比較・条件式と、`abs`・`GREATEST`・`LEAST`・UDF の呼び出しだけの式か（Issue #4647。
/// `HAVING` の束縛が、整数の種別で受理が変わる演算や関数を含まないことを確かめる）。
pub(crate) fn is_plain_arithmetic(expr: &Expr) -> bool {
    let mut stack = vec![expr];
    while let Some(e) = stack.pop() {
        let plain = match e {
            Expr::Binary { op, .. } => *op != BinOp::Rem,
            Expr::Call { name, .. } => {
                !is_builtin_function_name(name)
                    || ["abs", "greatest", "least"]
                        .iter()
                        .any(|f| name.eq_ignore_ascii_case(f))
            }
            Expr::Ident(_)
            | Expr::Number(_)
            | Expr::String(_)
            | Expr::Null
            | Expr::Case { .. }
            | Expr::Coalesce(_)
            | Expr::NullIf(..)
            | Expr::IsDistinctFrom { .. } => true,
            _ => false,
        };
        if !plain {
            return false;
        }
        crate::sql::allowlist::push_expr_children(e, &mut stack);
    }
    true
}

/// [`bind_expr_any`] の本体（位置の更新を除く）。
fn bind_expr_any_scoped(
    expr: &Expr,
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    // rem スコープ: numeric の `%` を含む式（算術・`CASE`・関数呼び出し）の部分木だけ、NUMERIC 値を
    // 被演算子・分岐・関数引数に使える束縛モードにする。スコープ外の式の挙動は変えない。
    if !env.numeric_arith
        && matches!(
            expr,
            Expr::Binary { .. }
                | Expr::Case { .. }
                | Expr::Coalesce(_)
                | Expr::NullIf(..)
                | Expr::Call { .. }
        )
        && contains_numeric_rem(expr, env.schema)
    {
        env.numeric_arith = true;
        let r = bind_expr_any_inner(expr, env, node_budget);
        env.numeric_arith = false;
        return r;
    }
    bind_expr_any_inner(expr, env, node_budget)
}

fn bind_expr_any_inner(
    expr: &Expr,
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    *node_budget = node_budget
        .checked_sub(1)
        .ok_or_else(|| SqlSurfaceError::payload_too_large("expression is too large"))?;
    // 比較演算子の腕が立てた「ガードを外す」印はこの 1 式だけに効かせる（子へは伝播しない）。
    let collation_leaf = std::mem::take(&mut env.collation_leaf);
    match expr {
        // 照合指定（TABLE-28・Issue #1609・#2190）。照合名は構文段で許可リストに解決済み。
        // 束縛後の `BoundExpr` は内側の式と同じで、照合は比較演算子の腕
        // （[`bind_collated_comparison`]）と ORDER BY のキー束縛が AST から導出して運ぶ。
        // それ以外の位置でバイト列順でない照合が来たら [`require_wired_collation`] が
        // `0A000` で拒否する（照合が黙って落ちる意味論の fail-open を作らない）。内側が
        // 文字列系でなければ `42804`。
        Expr::Collate {
            expr: inner,
            collation,
        } => {
            if !collation_leaf {
                require_wired_collation(Some(*collation))?;
            }
            // 比較演算子の腕が許した場合のみ、葉（列・文字列リテラル・入れ子の `COLLATE`）
            // の内側へもガード解除を伝える。
            env.collation_leaf = collation_leaf && is_collation_leaf_shape(inner);
            let (bound, ty) = bind_expr_any(inner, env, node_budget)?;
            if ty != ExprType::Text {
                return Err(SqlSurfaceError::datatype_mismatch(
                    "collations are not supported by this expression type",
                ));
            }
            Ok((bound, ty))
        }
        Expr::Number(raw) => {
            // Issue #2881: 整数モードは 2^53 を超える整数（|v| <= 2^63）を丸めず運び手で束縛する。
            if env.exact_int {
                if let Some((v, _)) = classify_exact_int_literal(raw) {
                    return Ok((exact_int_bound(v)?, ExprType::Scalar));
                }
            }
            let v = parse_number_literal(raw)?;
            Ok((BoundExpr::Number(v), ExprType::Scalar))
        }
        Expr::String(s) => {
            // 字句段は既に上限内の長さで 1 トークン化しているが、束縛時にも
            // 行の `TEXT` 列と同じ上限（`MAX_TEXT_FIELD_LEN`）で重ねて検査する
            // （fail-closed。`.claude/rules/security.md`「不安全な設計」対応）。
            if s.len() > crate::row_codec::MAX_TEXT_FIELD_LEN as usize {
                return Err(SqlSurfaceError::payload_too_large(
                    "string literal exceeds the maximum TEXT field length",
                ));
            }
            Ok((BoundExpr::Text(s.clone()), ExprType::Text))
        }
        Expr::Ident(name) => {
            // 式の内側のスカラーサブクエリの内部名（Issue #1848）は列・UDF 仮引数より先に解決する
            // （利用者の識別子は字句段で制御文字を生成できないため衝突しない）。解決済みの葉が無い文脈
            // （`sql::subquery` を経ない束縛）は静的な文言の `0A000` で拒否する（内部名・未知の列名の
            // エラーへ流さない）。
            if crate::sql::allowlist::is_scalar_subquery_placeholder_name(name) {
                return bind_embedded_scalar_leaf(name);
            }
            // `env.params`（UDF 本体束縛時のみ非空）のキーは `define_function` で
            // 正規化済み（小文字）。本体の参照側も同じ正規形へそろえて引く
            // （`validate_closed_expr` の参照検証と一貫させる。外側コンテキストでは
            // `env.params` が常に空のため、列名の大文字小文字扱いには影響しない）。
            if let Some((bound, ty)) = env.params.get(name.to_ascii_lowercase().as_str()) {
                // 壁時計を含む実引数のパラメータ参照は、複製のたびに束縛カウンタを進める。
                if CLOCK_PARAMS.with(|c| c.borrow().contains(name.to_ascii_lowercase().as_str())) {
                    CLOCK_TIMESTAMP_BINDS.with(|c| c.set(c.get().wrapping_add(1)));
                }
                // パラメータ参照の展開は、構文上は 1 ノードでも実際には既に展開済みの
                // `BoundExpr` 部分木をまるごとクローンする（UDF 連鎖・多重参照時に
                // 展開結果が指数的に膨張しうる経路）。構文ノード数（直前の
                // `checked_sub(1)`）だけでなく、クローンされる展開後ノード数も
                // `node_budget` へ課金し、`MAX_EXPR_NODES` の「展開後の式ノード数上限」
                // という契約をこの経路でも成立させる（security.md「不安全な設計｜
                // 無制限リソース確保（DoS）」対応）。
                let expanded_size = count_bound_nodes(bound);
                *node_budget = node_budget
                    .checked_sub(expanded_size)
                    .ok_or_else(|| SqlSurfaceError::payload_too_large("expression is too large"))?;
                // 実引数（`bound`）は呼び出し元コンテキストで既に単体の入れ子段数
                // 検査を通過済みだが、その段数は展開先（ここに到達した時点の
                // `env.case_nesting`。本体側で既に CASE/COALESCE/NULLIF の内側に
                // いれば正）とは独立に計測されたものであり、単純な `bound.clone()`
                // ではこの 2 つの段数が合算されずすり抜ける（`max_bound_case_nesting`
                // のドキュメンテーションコメント参照。Issue #921）。
                // 展開後の実効ネストを `env.case_nesting + 実引数内部の最大段数` として
                // 直接検査し、`MAX_CASE_NESTING` 超過を fail-closed に拒否する。
                let expanded_nesting = max_bound_case_nesting(bound);
                let effective_nesting =
                    env.case_nesting
                        .checked_add(expanded_nesting)
                        .ok_or_else(|| {
                            SqlSurfaceError::payload_too_large(
                                "CASE/COALESCE/NULLIF nesting exceeds the allowed depth",
                            )
                        })?;
                if effective_nesting > MAX_CASE_NESTING {
                    return Err(SqlSurfaceError::payload_too_large(
                        "CASE/COALESCE/NULLIF nesting exceeds the allowed depth",
                    ));
                }
                return Ok((bound.clone(), *ty));
            }
            // 裸の `current_schema`（Rails 等が送る括弧なし形）。列を持たない FROM なし SELECT の
            // 束縛（`env.schema` なし、または FROM なし HAVING の合成 schema のように同名列を
            // 持たない場合）かつスコープがあるときだけ関数呼び出しと同じに扱う。
            if env
                .schema
                .is_none_or(|s| !s.columns.iter().any(|c| &c.name == name))
                && name.eq_ignore_ascii_case("current_schema")
                && crate::sql::search_path::schema_fn_bare_allowed()
            {
                return bind_schema_fn("current_schema", &[]);
            }
            let schema = env.schema.ok_or_else(|| {
                SqlSurfaceError::invalid_input(format!(
                    "column reference is not allowed in a function body: {name}"
                ))
            })?;
            // カタログ上の実カラムを疑似列 `id` より優先して照合する（`parser.rs` の
            // 投影束縛（`Projection::Columns`/`Items` の `SelectItem::Column`
            // 分岐、Issue #56）と同じ優先順位に揃える（`SELECT id` と `SELECT id + 1` で
            // 参照対象が食い違わないよう、実カラム `id` を行キー疑似列より先に判定する）。
            if let Some((index, column)) = schema
                .columns
                .iter()
                .enumerate()
                .find(|(_, c)| &c.name == name)
            {
                return match &column.ty {
                    ColumnType::Vector(_) => {
                        // `BoundExpr::VectorRef` は「1 テーブルにつき `VECTOR` 列は
                        // 高々 1 本」（TABLE-1、`catalog::encode_schema` が
                        // `validate_schema` 経由で CREATE TABLE・ALTER TABLE ADD
                        // COLUMN の双方について fail-closed に強制する）という
                        // 不変条件に依存し、実行時は常に検索対象 embedding スロット
                        // （`arena.vector(slot)`）の値を返す。その不変条件が
                        // 何らかの理由で崩れていた場合に誤った列の値で
                        // 黙って評価するのを防ぐため、ここでも重ねて検査し、
                        // スキーマ中の最初の VECTOR 列以外を参照する式は
                        // fail-closed に拒否する（security.md「不安全な設計」対応）。
                        let first_vector_index = schema
                            .columns
                            .iter()
                            .position(|c| matches!(c.ty, ColumnType::Vector(_)));
                        if first_vector_index != Some(index) {
                            return Err(SqlSurfaceError::invalid_input(format!(
                                "column {name:?} is not the table's VECTOR column"
                            )));
                        }
                        Ok((BoundExpr::VectorRef, ExprType::Vector))
                    }
                    // Issue #919・SQL-26（検討中）: TEXT 列参照を解禁し、文字列
                    // スカラー関数（`LOWER`/`UPPER`/`SUBSTR` 等）・TEXT 同士の比較で
                    // 使えるようにする。値は行コンテキスト（`eval_with_scalars` の
                    // `row_scalars`）から解決し、nullable 列の実 NULL は
                    // `ExprValue::Null` として伝播する（AC1・AC2）。
                    ColumnType::Text | ColumnType::Varchar(_) => {
                        if !collation_leaf {
                            require_wired_collation(column_collation(env.schema, index))?;
                        }
                        Ok((BoundExpr::TextColumnRef { index }, ExprType::Text))
                    }
                    // Issue #1183・SQL-24・SQL-26・TABLE-13 ポインタ: 数値 4 型
                    // （INTEGER／BIGINT／REAL／DOUBLE）の列参照を `WHERE`／投影／
                    // `CHECK` で共通に解禁する（#1075 の CHECK 専用 opt-in を撤廃）。
                    // 値は行スカラービュー（`row_scalars`）から解決し、評価時の
                    // 精度超過（BIGINT の |v| > 2^53）は `22003` で fail-closed。
                    // SMALLINT は INTEGER と値表現が同一（`ScalarRef::Integer`）のため同じ腕で
                    // 解禁する（Issue #1559・TABLE-30 ポインタ）。
                    ColumnType::SmallInt
                    | ColumnType::Integer
                    | ColumnType::BigInt
                    | ColumnType::Real
                    | ColumnType::Double => Ok((BoundExpr::ColumnRef { index }, ExprType::Scalar)),
                    // `CHAR(n)` の式内参照は TEXT へ変換した値（末尾の半角空白を除く）として
                    // 扱う（PostgreSQL の bpchar→text 変換と同じ。TABLE-31・Issue #1566）。
                    ColumnType::Bpchar(_) => {
                        if !collation_leaf {
                            require_wired_collation(column_collation(env.schema, index))?;
                        }
                        Ok((
                            BoundExpr::Builtin {
                                f: BuiltinFn::BpcharToText,
                                args: vec![BoundExpr::TextColumnRef { index }],
                            },
                            ExprType::Text,
                        ))
                    }
                    ColumnType::Boolean => Err(SqlSurfaceError::invalid_input(format!(
                        "column {name:?} cannot be used in an expression (BOOLEAN columns are not supported)"
                    ))),
                    // 対象ビヘイビア: SQL-26（Issue #920）。`DATE`／`TIMESTAMP`
                    // 列参照を解禁する（TABLE-13・TASK-197、Issue #884 で列型を
                    // 導入して以来、式内参照は本 Issue まで拒否してきた）。値は
                    // 行コンテキスト（`eval_with_scalars` の `row_scalars`）から
                    // 解決し、nullable 列の実 NULL は `ExprValue::Null` として
                    // 伝播する（TEXT 列と同じ契約）。
                    ColumnType::Date => Ok((BoundExpr::DateColumnRef { index }, ExprType::Date)),
                    ColumnType::Timestamp => Ok((
                        BoundExpr::TimestampColumnRef { index },
                        ExprType::Timestamp,
                    )),
                    // `TIME` 列の式内参照（Issue #1570。EXTRACT／date_part・比較の前提）。
                    // 値は行スカラービューから解決し、実 NULL は `ExprValue::Null` として伝播する。
                    ColumnType::Time => Ok((BoundExpr::TimeColumnRef { index }, ExprType::Time)),
                    // `TIMESTAMPTZ` 列の式内参照（Issue #1576）。値は UTC マイクロ秒で、比較・
                    // 並べ替えは時点で行い、暦の計算はセッション TZ で行う。
                    ColumnType::TimestampTz => Ok((
                        BoundExpr::TimestampTzColumnRef { index },
                        ExprType::TimestampTz,
                    )),
                    // `INTERVAL` 列の式内参照（Issue #1581・TABLE-34）。値は行スカラービューから
                    // 解決し、実 NULL は `ExprValue::Null` として伝播する。
                    ColumnType::Interval => Ok((
                        BoundExpr::IntervalColumnRef { index },
                        ExprType::Interval,
                    )),
                    // BIT(n) 列は式内参照を持たない（ビット列の演算子・関数は後続 Issue。Issue #2021）。
                    // HALFVEC 列も式内参照を持たない（距離計算・`::halfvec` は兄弟 Issue #2015。Issue #2014）。
                    ColumnType::HalfVec(_) => Err(SqlSurfaceError::invalid_input(format!(
                        "column {name:?} cannot be used in an expression (HALFVEC columns are not supported)"
                    ))),
                    // INT8VEC 列の裸の参照は式内で持たない（距離式の被演算子だけが列として解決する。Issue #2953）。
                    ColumnType::Int8Vec(_) => Err(SqlSurfaceError::invalid_input(format!(
                        "column {name:?} cannot be used in an expression (INT8VEC columns are not supported)"
                    ))),
                    // SPARSEVEC 列も式内参照を持たない（距離計算は兄弟 Issue #2026。Issue #2025）。
                    ColumnType::SparseVec(_) => Err(SqlSurfaceError::invalid_input(format!(
                        "column {name:?} cannot be used in an expression (SPARSEVEC columns are not supported)"
                    ))),
                    ColumnType::Oid | ColumnType::Reg(_) => Err(SqlSurfaceError::invalid_input(format!(
                        "column {name:?} cannot be used in an expression (OID columns are not supported)"
                    ))),
                    ColumnType::Bit(_) => Err(SqlSurfaceError::invalid_input(format!(
                        "column {name:?} cannot be used in an expression (BIT columns are not supported)"
                    ))),
                    ColumnType::Array(_) => Err(SqlSurfaceError::invalid_input(format!(
                        "column {name:?} cannot be used in an expression (ARRAY columns are not supported)"
                    ))),
                    ColumnType::Bytea => Err(SqlSurfaceError::invalid_input(format!(
                        "column {name:?} cannot be used in an expression (BYTEA columns are not supported)"
                    ))),
                    // Issue #1597・TABLE-25: jsonb 列の裸の参照は式の中で受理する（値は
                    // `ExprType::Json`。比較・ORDER BY・投影以外の位置へ流れた場合は
                    // `reject_json_operand` が `0A000` で拒否する）。`json`（原文保存）列は
                    // 意味論が別 Issue のため従来どおり拒否する。
                    ColumnType::Jsonb => Ok((BoundExpr::JsonbColumnRef { index }, ExprType::Json)),
                    // Issue #2180・TABLE-25: `json`（原文保存）列は `ExprType::JsonText` として
                    // 受理する。消費できるのはパス演算子の左辺・`json_*` 関数・投影だけで、
                    // 比較等は `42883`、算術・CASE 等は `0A000` で拒否する。
                    ColumnType::Json => Ok((BoundExpr::JsonColumnRef { index }, ExprType::JsonText)),
                    ColumnType::Enum(_) => Err(SqlSurfaceError::invalid_input(format!(
                        "column {name:?} cannot be used in an expression (ENUM columns are not supported)"
                    ))),
                    // 集計式項目の行ビューの NUMERIC 列（`sum(bigint)` 等の結果）は、算術・条件式の
                    // 被演算子として受理する（Issue #1812。`BindEnv::numeric_arith`）。
                    ColumnType::Numeric { .. } if env.numeric_arith => {
                        Ok((BoundExpr::DecimalColumnRef { index }, ExprType::Numeric))
                    }
                    // 式中の NUMERIC 列参照は対象外（TABLE-13〔検討中〕・
                    // TASK-197、Issue #885。別 Issue #891 の担当）。
                    ColumnType::Numeric { .. } => Err(SqlSurfaceError::invalid_input(format!(
                        "column {name:?} cannot be used in an expression (NUMERIC columns are not supported)"
                    ))),
                    // 式中の UUID 列参照は対象外（TABLE-13〔検討中〕・
                    // TASK-197、Issue #887・U9。別 Issue #891 の担当）。
                    ColumnType::Uuid => Err(SqlSurfaceError::invalid_input(format!(
                        "column {name:?} cannot be used in an expression (UUID columns are not supported)"
                    ))),
                };
            }
            if name == "id" && schema.has_pseudo_id() {
                return Ok((BoundExpr::IdRef, ExprType::Scalar));
            }
            Err(SqlSurfaceError::undefined_column(name))
        }
        Expr::Call { name, args } => bind_call(name, args, env, node_budget),
        Expr::Binary { op, lhs, rhs } => {
            // Issue #2181: 左辺が jsonb の `-` は削除演算子（キー・添字）。それ以外の左辺は
            // 従来の算術経路のまま（既存の算術の挙動を変えない）。
            // AST 形で判定できる左辺（jsonb／json 列・パス／連結／削除演算子）は先に振り分ける。
            // 関数呼び出し（`jsonb_build_object(..)` 等）の左辺は AST からは型が分からないため、
            // 左辺を 1 度だけ束縛して得た [`ExprType`] で振り分ける（`||` の `bind_expr_any` と同方式。
            // jsonb 以外は束縛済みの左辺を算術経路へ引き継ぎ、従来の挙動と fail-closed を保つ）。
            let mut prebound_lhs: Option<(BoundExpr, ExprType)> = None;
            if *op == BinOp::Sub {
                if is_json_expr(lhs, env) {
                    return bind_json_delete(lhs, rhs, env, node_budget);
                }
                let (l, lt) = if env.numeric_arith {
                    bind_expr_any_exact_literal(lhs, env, node_budget)?
                } else {
                    bind_expr_any(lhs, env, node_budget)?
                };
                if lt == ExprType::Json {
                    return bind_json_delete_bound(l, rhs, env, node_budget);
                }
                // json（原文保存）の結果（`json_build_object(..)` 等）に `-` は無い。json 列・
                // パス演算子の左辺（`is_json_expr` 側）と同じく 42883 に揃え、算術経路の
                // 42804 へ落とさない。
                if lt == ExprType::JsonText {
                    return Err(SqlSurfaceError::undefined_function(
                        "operator does not exist: the operand types do not match the - operator",
                    ));
                }
                prebound_lhs = Some((l, lt));
            }
            if matches!(
                op,
                BinOp::Gt | BinOp::Lt | BinOp::Ge | BinOp::Le | BinOp::Eq
            ) {
                // TABLE-35・Issue #1603: どちらかが配列式の比較は配列どうしの比較（要素型が同じ
                // 配列のみ。反対側が型なしリテラルなら配列として解釈）。照合の導出より前に振り分ける。
                if is_array_expr(lhs, env) || is_array_expr(rhs, env) {
                    return crate::sql::array_ops::bind_array_comparison(
                        *op,
                        lhs,
                        rhs,
                        env,
                        node_budget,
                    );
                }
                // Issue #2190・TABLE-28: 列・文字列リテラル・`COLLATE` 同士の比較は照合を導出
                // する（衝突は `42P21`／`42P22`）。ICU など非バイト列順の照合が絡むときだけ
                // 専用の束縛へ分岐し、バイト列順だけの比較は従来の経路のまま（バイト単位で不変）。
                // CHECK 本体は照合に依存する述語を永続化しない（照合データの版に結果が依存するため）。
                // 分岐せず、ICU 列の参照を既存のガードが `0A000` で拒否する。
                if !CHECK_BINDING.with(std::cell::Cell::get) {
                    if let Some(eff) = derive_comparison_collation(lhs, rhs, env)? {
                        return bind_collated_comparison(*op, lhs, rhs, eff, env, node_budget);
                    }
                }
                reject_numeric_literal_vs_operatorless_column(lhs, rhs, env)?;
                // Issue #1408・SQL-24: 片側だけが文字列リテラル（PostgreSQL の unknown 型）の
                // 比較は、反対側の型としてリテラルを解釈する。
                match (lhs.as_ref(), rhs.as_ref()) {
                    (other, Expr::String(s)) if !matches!(other, Expr::String(_)) => {
                        let (l, lt) = bind_expr_any(other, env, node_budget)?;
                        let (r, rt) = bind_unknown_literal_against(s, &l, lt, env, node_budget)?;
                        return bind_binary(*op, l, lt, r, rt);
                    }
                    (Expr::String(s), other) if !matches!(other, Expr::String(_)) => {
                        let (r, rt) = bind_expr_any(other, env, node_budget)?;
                        let (l, lt) = bind_unknown_literal_against(s, &r, rt, env, node_budget)?;
                        return bind_binary(*op, l, lt, r, rt);
                    }
                    // Issue #1438・SQL-24: REAL／DOUBLE 列と数値リテラルの比較は float8 同士の
                    // 比較なので 2^53 exactness 判定をかけない（整数列・`id` は従来どおり）。
                    (col, Expr::Number(raw)) if float_column_ident(col, env) => {
                        let (l, lt) = bind_expr_in(col, env, node_budget)?;
                        let (r, rt) = bind_float_number_literal(raw, node_budget)?;
                        return bind_binary(*op, l, lt, r, rt);
                    }
                    (Expr::Number(raw), col) if float_column_ident(col, env) => {
                        let (l, lt) = bind_float_number_literal(raw, node_budget)?;
                        let (r, rt) = bind_expr_in(col, env, node_budget)?;
                        return bind_binary(*op, l, lt, r, rt);
                    }
                    _ => {}
                }
            }
            // Issue #1597: 比較だけは jsonb 結果のオペランドを受理する（算術は
            // 従来どおり `bind_expr_in` が `0A000` で拒否する）。
            let is_comparison = matches!(
                op,
                BinOp::Gt | BinOp::Lt | BinOp::Ge | BinOp::Le | BinOp::Eq
            );
            // Issue #1812: 集計式項目では NUMERIC 値を算術の被演算子に使える。ゲート
            // （`reject_json_operand`）を被演算子の束縛後へ遅らせ、NUMERIC を含まない組は従来どおり拒否する。
            let numeric_mode = env.numeric_arith
                && matches!(
                    op,
                    BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem
                );
            // NUMERIC 算術の数値リテラルは（Issue #1812）、相手が NUMERIC
            // 式なら `f64` 経由（`parse_number_literal` の 2^53 検証）を通さず `Decimal` へ直接
            // 束縛する（`sum(b) + 9007199254740993`）。そのため非リテラル側を先に束縛する。
            let literal_exact = |e: &Expr| -> Option<BoundExpr> {
                match e {
                    Expr::Number(raw) => crate::numeric::parse_literal_exact(raw)
                        .ok()
                        .map(BoundExpr::Numeric),
                    _ => None,
                }
            };
            let defer_lhs = numeric_mode
                && prebound_lhs.is_none()
                && matches!(&**lhs, Expr::Number(_))
                && !matches!(&**rhs, Expr::Number(_));
            // Issue #3559: 数値リテラルと `%` 式の比較では、リテラルの束縛を `%` 側の束縛後へ遅らせる
            // （`%` が numeric 剰余なら、リテラルは f64 検証を通さず正確な `Decimal` で比較する）。
            let rem_schema = env.schema;
            let cmp_rem_other = |e: &Expr| {
                matches!(e, Expr::Binary { op: BinOp::Rem, .. })
                    || contains_numeric_rem(e, rem_schema)
            };
            // 束縛結果が numeric で、小数リテラル由来の剰余（または rem スコープの算術）か。
            let rem_numeric_side = |e: &Expr, b: &BoundExpr| {
                is_decimal_literal_rem(e, b) || contains_numeric_rem(e, rem_schema)
            };
            let cmp_defer_lhs = is_comparison
                && prebound_lhs.is_none()
                && matches!(&**lhs, Expr::Number(_))
                && cmp_rem_other(rhs);
            let cmp_defer_rhs =
                is_comparison && matches!(&**rhs, Expr::Number(_)) && cmp_rem_other(lhs);
            // Issue #3559: `%` の小数リテラル被演算子（小数・指数表記・int8 超の整数）は
            // `rem_numeric_operand` が生の文字列から正確な `Decimal` を作る。f64 経由の
            // `parse_number_literal`（2^53・有限性の検証）を通さないよう、束縛はプレースホルダに置き換える。
            let rem_literal_slot = |e: &Expr| -> Option<(BoundExpr, ExprType)> {
                (*op == BinOp::Rem && rem_decimal_literal(e))
                    .then(|| (BoundExpr::Number(0.5), ExprType::Scalar))
            };
            let lhs_first = if let Some(pre) = prebound_lhs {
                Some(pre)
            } else if let Some(slot) = rem_literal_slot(lhs) {
                Some(slot)
            } else if defer_lhs || cmp_defer_lhs {
                None
            } else if is_comparison || numeric_mode {
                Some(bind_expr_any(lhs, env, node_budget)?)
            } else {
                Some(bind_expr_in(lhs, env, node_budget)?)
            };
            let lhs_is_numeric = lhs_first
                .as_ref()
                .is_some_and(|(_, t)| *t == ExprType::Numeric);
            let exact_rhs = if numeric_mode && lhs_is_numeric {
                literal_exact(rhs)
            } else {
                None
            };
            let (r, rt) = if let Some(b) = exact_rhs {
                (b, ExprType::Numeric)
            } else if cmp_defer_rhs
                && lhs_first
                    .as_ref()
                    .is_some_and(|(b, t)| *t == ExprType::Numeric && rem_numeric_side(lhs, b))
            {
                (BoundExpr::Number(0.5), ExprType::Scalar)
            } else if let Some(slot) = rem_literal_slot(rhs) {
                slot
            } else if is_comparison || numeric_mode {
                bind_expr_any(rhs, env, node_budget)?
            } else {
                bind_expr_in(rhs, env, node_budget)?
            };
            let (l, lt) = match lhs_first {
                Some(x) => x,
                None => match (rt == ExprType::Numeric, literal_exact(lhs)) {
                    (true, Some(b)) if !cmp_defer_lhs => (b, ExprType::Numeric),
                    _ if cmp_defer_lhs && rt == ExprType::Numeric && rem_numeric_side(rhs, &r) => {
                        (BoundExpr::Number(0.5), ExprType::Scalar)
                    }
                    _ => bind_expr_any(lhs, env, node_budget)?,
                },
            };
            if is_comparison
                && (lt == ExprType::Numeric || rt == ExprType::Numeric)
                && (rem_numeric_side(lhs, &l) || rem_numeric_side(rhs, &r))
            {
                // Issue #3559: 小数リテラルの `%` の結果は、numeric 式・数値リテラル・整数式とだけ
                // 正確に比較する。それ以外の組は従来どおり cast-only の拒否へ任せる。
                let side = |e: &Expr,
                            b: &BoundExpr,
                            t: ExprType|
                 -> Result<Option<BoundExpr>, SqlSurfaceError> {
                    if t == ExprType::Numeric {
                        return Ok(rem_numeric_side(e, b).then(|| b.clone()));
                    }
                    if let Expr::Number(raw) = e {
                        // 表現できないリテラル（38 桁超・scale 超過）は近似せず 0A000。
                        return crate::numeric::parse_literal_exact(raw)
                            .map(|d| Some(BoundExpr::Numeric(d)))
                            .map_err(|_| SqlSurfaceError::FeatureNotSupported {
                                detail: "numeric comparison literal is out of supported range"
                                    .to_string(),
                            });
                    }
                    Ok(rem_integer_operand(e, b, env)
                        .then(|| rem_harden_operand(Some(e), b.clone(), env)))
                };
                if let (Some(nl), Some(nr)) = (side(lhs, &l, lt)?, side(rhs, &r, rt)?) {
                    return Ok((
                        BoundExpr::Builtin {
                            f: BuiltinFn::NumericCompare(*op),
                            args: vec![nl, nr],
                        },
                        ExprType::Bool,
                    ));
                }
            }
            if numeric_mode {
                if lt == ExprType::Numeric || rt == ExprType::Numeric {
                    let l = numeric_operand(lhs, l, lt, env)?;
                    let r = numeric_operand(rhs, r, rt, env)?;
                    return Ok((
                        BoundExpr::Builtin {
                            f: BuiltinFn::NumericArith(*op),
                            args: vec![l, r],
                        },
                        ExprType::Numeric,
                    ));
                }
                reject_json_operand(lt)?;
                reject_json_operand(rt)?;
            }
            // Issue #3273・SQL-42: `%` の f64 レーンは、両被演算子が整数値と判定できる組だけを
            // 受理する。PG の `%` は整数・numeric のみで、小数リテラル（`0.3 % 0.1` は numeric で 0）を
            // f64 の fmod へ流すと値が変わり、float8 の式（CASE／COALESCE／NULLIF 経由を含む）は
            // `42883` になるべきなので、束縛後の判定で整数と証明できない組は fail-closed で拒否する。
            if *op == BinOp::Rem
                && lt == ExprType::Scalar
                && rt == ExprType::Scalar
                && (rem_decimal_literal(lhs)
                    || rem_decimal_literal(rhs)
                    || !(rem_integer_operand(lhs, &l, env) && rem_integer_operand(rhs, &r, env)))
            {
                // Issue #3559: 小数リテラルを含む組は PG と同じく numeric の剰余で評価する
                // （f64 の fmod は経由しない）。非リテラル側は整数と証明できるものだけを通す。
                if rem_decimal_literal(lhs) || rem_decimal_literal(rhs) {
                    let l = rem_numeric_operand(lhs, l, env)?;
                    let r = rem_numeric_operand(rhs, r, env)?;
                    return Ok((
                        BoundExpr::Builtin {
                            f: BuiltinFn::NumericArith(BinOp::Rem),
                            args: vec![l, r],
                        },
                        ExprType::Numeric,
                    ));
                }
                return Err(rem_operator_error());
            }
            // `%` の被演算子の中間演算（`+ - * / %`）は f64 の丸めを剰余へ持ち込まないため、
            // 各演算を整数の checked 演算（|v| <= 2^53 を超えれば 22003）へ置き換える。
            let (l, r) = if *op == BinOp::Rem && lt == ExprType::Scalar && rt == ExprType::Scalar {
                (
                    rem_harden_operand(Some(lhs), l, env),
                    rem_harden_operand(Some(rhs), r, env),
                )
            } else {
                (l, r)
            };
            // Issue #1539・SQL-42: 投影モードの `Scalar` 同士の算術は、オペランドの数値
            // 種別（整数／単精度／倍精度）から結果型を PostgreSQL に揃える。
            // Issue #2881: 整数モードの整数どうしの比較は i128 で丸めなく比較する。
            if env.exact_int && is_comparison && lt == ExprType::Scalar && rt == ExprType::Scalar {
                let is_int = |k: Option<NumericKind>| {
                    matches!(
                        k,
                        Some(NumericKind::Int2 | NumericKind::Int4 | NumericKind::Int8)
                    )
                };
                if is_int(numeric_kind(lhs, &l, env)) && is_int(numeric_kind(rhs, &r, env)) {
                    return Ok((
                        BoundExpr::Builtin {
                            f: BuiltinFn::ExactIntCompare(*op),
                            args: vec![l, r],
                        },
                        ExprType::Bool,
                    ));
                }
            }
            if env.typed_arith
                && matches!(
                    op,
                    BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem
                )
                && lt == ExprType::Scalar
                && rt == ExprType::Scalar
            {
                let lk = numeric_kind(lhs, &l, env);
                let rk = numeric_kind(rhs, &r, env);
                let kind = combine_numeric_kind(lk, rk);
                if env.place.condition && !env.place.remainder && kind == Some(NumericKind::Int8) {
                    // 丸めた値を整数で割ると商が 1 ずれうるので、倍精度の除算のままにする。
                    if *op != BinOp::Div || !(may_be_rounded(&l) || may_be_rounded(&r)) {
                        return Ok((
                            BoundExpr::Builtin {
                                f: BuiltinFn::ConditionInt8Arith {
                                    op: *op,
                                    exact: false,
                                },
                                args: vec![keep_exact(l), keep_exact(r)],
                            },
                            ExprType::Scalar,
                        ));
                    }
                } else if let Some(kind) = kind {
                    let exact = env.exact_int
                        && matches!(
                            kind,
                            NumericKind::Int2 | NumericKind::Int4 | NumericKind::Int8
                        );
                    // `0 - 9223372036854775808` の字面だけは `i64::MIN - 0` として束縛する。
                    // 評価側は +2^63 の被演算子を常に拒否するため、値が同じ他の形は通らない。
                    let args = if exact && is_int_min_desugar(*op, lhs, rhs) {
                        vec![exact_int_bound(i128::from(i64::MIN))?, l]
                    } else {
                        vec![l, r]
                    };
                    return Ok((
                        BoundExpr::Builtin {
                            f: if exact {
                                BuiltinFn::ExactIntArith(*op, kind)
                            } else {
                                BuiltinFn::TypedArith(*op, kind)
                            },
                            args,
                        },
                        ExprType::Scalar,
                    ));
                }
            }
            if is_oid_like(lt) || is_oid_like(rt) {
                if let (ExprType::Reg(a), ExprType::Reg(b)) = (lt, rt) {
                    if a != b {
                        return Err(oid_operator_missing());
                    }
                }
                let l = coerce_to_oid(lhs, l, lt, env)?;
                let r = coerce_to_oid(rhs, r, rt, env)?;
                return bind_oid_binary(*op, l.0, l.1, r.0, r.1);
            }
            bind_binary(*op, l, lt, r, rt)
        }
        // `Expr::Null` は `CASE` の THEN/ELSE・`COALESCE`／`NULLIF` の引数の 3 箇所
        // でのみ [`bind_null_aware`] 経由で受理する。それ以外の位置（ここに直接
        // 到達する裸の `NULL`）は型を決められない形として `0A000` で拒否する
        // （対象ビヘイビア: SQL-26）。
        Expr::Null => Err(SqlSurfaceError::FeatureNotSupported {
            detail: "NULL is only allowed as a CASE/COALESCE/NULLIF operand".to_string(),
        }),
        Expr::Case {
            operand,
            whens,
            else_result,
        } => bind_case(operand.as_deref(), whens, else_result, env, node_budget),
        Expr::Coalesce(args) => bind_coalesce(args, env, node_budget),
        Expr::NullIf(lhs, rhs) => bind_nullif(lhs, rhs, env, node_budget),
        Expr::IsDistinctFrom { negated, lhs, rhs } => {
            bind_is_distinct_from(*negated, lhs, rhs, env, node_budget)
        }
        Expr::RegexMatch {
            negated,
            case_insensitive,
            lhs,
            pattern,
            raw_pattern_len,
        } => bind_regex_match(
            *negated,
            *case_insensitive,
            lhs,
            pattern,
            *raw_pattern_len,
            env,
            node_budget,
        ),
        // `DATE`／`TIMESTAMP` 型付きリテラル（対象ビヘイビア: SQL-26。Issue #920）。
        // 構文段（`allowlist::Parser::parse_primary_expr`）が既に
        // `crate::datetime::parse_date`／`parse_timestamp` で解析・範囲検証済みの
        // 値を保持しているため、束縛段では単に値を引き継ぐだけでよい。
        Expr::DateLiteral(days) => Ok((BoundExpr::Date(*days), ExprType::Date)),
        Expr::TimestampLiteral(micros) => Ok((BoundExpr::Timestamp(*micros), ExprType::Timestamp)),
        Expr::TimeLiteral(micros) => Ok((BoundExpr::Time(*micros), ExprType::Time)),
        Expr::IntervalLiteral(v) => Ok((BoundExpr::Interval(*v), ExprType::Interval)),
        // `TIMESTAMPTZ '…'`（Issue #1576）。ゾーン指定の無い入力は束縛時のセッション TZ で
        // UTC へ確定する（PG と同じく parse analysis 時点の TZ）。
        Expr::TimestampTzLiteral {
            micros,
            session_local,
        } => {
            if *session_local {
                let utc = crate::datetime::with_current_session_time_zone(|tz| {
                    tz.timestamp_to_timestamptz(*micros)
                })
                .ok_or_else(datetime_fn::tz_out_of_range)?;
                Ok((BoundExpr::TimestampTz(utc), ExprType::TimestampTz))
            } else {
                Ok((BoundExpr::TimestampTz(*micros), ExprType::TimestampTz))
            }
        }
        Expr::JsonAccess { op, lhs, rhs } => bind_json_access(*op, lhs, rhs, env, node_budget),
        // 距離式（SQL-74 (1)・Issue #2035 で構文と束縛、Issue #2036 で評価）。被演算子の検証後に
        // `BoundExpr::VectorDistance`（float8 相当の Scalar）を返す。すべての束縛経路
        // （投影の CASE・ビュー・DML の WHERE 等）がここを通る。
        Expr::VectorDistance { kind, lhs, rhs } => {
            let b = bind_vector_distance_operands(*kind, lhs, rhs, env, node_budget)?;
            DISTANCE_BINDS.with(|c| c.set(c.get().wrapping_add(1)));
            let bound = match b {
                BoundDistanceOperands::Vector(v) => {
                    let query: std::sync::Arc<[f32]> = std::sync::Arc::from(v.query);
                    match v.halfvec_index {
                        Some(index) => BoundExpr::HalfVecDistance {
                            kind: v.kind,
                            index,
                            query,
                        },
                        None => BoundExpr::VectorDistance {
                            kind: v.kind,
                            query,
                        },
                    }
                }
                BoundDistanceOperands::Int8Vec { kind, index, query } => {
                    BoundExpr::Int8VecDistance {
                        kind,
                        index,
                        query: std::sync::Arc::from(query),
                    }
                }
            };
            Ok((bound, ExprType::Scalar))
        }
        Expr::ValueFunction { kind, precision } => bind_value_function(*kind, *precision, env),
        Expr::SqlJsonQuery(q) => crate::sql::jsonpath_fn::bind_sql_json_query(q, env, node_budget),
        // `CAST`／`<type> '<literal>'`（SQL-47・Issue #1590）。規則表の判定と束縛は `sql::cast`。
        Expr::Cast { expr: inner, ty } => crate::sql::cast::bind_cast(inner, ty, env, node_budget),
        // 配列コンストラクタ・添字・スライス（TABLE-35・Issue #1602）。束縛は `sql::array_expr`。
        Expr::ArrayConstructor(items) => {
            crate::sql::array_expr::bind_array_constructor(items, env, node_budget)
        }
        Expr::Subscript { base, subscript } => {
            crate::sql::array_expr::bind_subscript(base, subscript, env, node_budget)
        }
        // 量化比較 `lhs op ANY|ALL (array)`（TABLE-35・Issue #1603）。束縛は `sql::array_ops`。
        Expr::Quantified {
            op,
            quantifier,
            lhs,
            rhs,
        } => crate::sql::array_ops::bind_quantified(*op, *quantifier, lhs, rhs, env, node_budget),
    }
}

/// 式の照合の導出状態（TABLE-28・Issue #2190。PostgreSQL の照合導出の部分集合）。
/// 列・文字列リテラル・`COLLATE` だけが葉として値を持つ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CollDerivation {
    /// 照合を持たない型（非 TEXT）または未導出。併合の単位元。
    NotCollatable,
    /// 文字列リテラル・照合指定なしの列（DB 既定 = `C` 相当。最も弱い）。
    Default,
    /// 照合を明示した列の暗黙の照合。
    Implicit(crate::collation::Collation),
    /// `COLLATE` による明示の照合。
    Explicit(crate::collation::Collation),
    /// 異なる暗黙の照合同士の衝突。照合を要する演算が消費したら `42P22`。
    Conflict,
}

impl CollDerivation {
    /// 2 つの導出を併合する。明示は暗黙・既定に勝ち、異なる明示同士は `42P21`、暗黙は既定に
    /// 勝ち、異なる暗黙同士は [`CollDerivation::Conflict`]（その時点ではエラーにしない）。
    pub(crate) fn merge(self, other: Self) -> Result<Self, SqlSurfaceError> {
        use CollDerivation::{Conflict, Default, Explicit, Implicit, NotCollatable};
        Ok(match (self, other) {
            (NotCollatable, x) | (x, NotCollatable) => x,
            (Default, x) | (x, Default) => x,
            (Explicit(a), Explicit(b)) => {
                if a == b {
                    Explicit(a)
                } else {
                    return Err(SqlSurfaceError::CollationMismatch);
                }
            }
            (Explicit(a), _) | (_, Explicit(a)) => Explicit(a),
            (Implicit(a), Implicit(b)) => {
                if a == b {
                    Implicit(a)
                } else {
                    Conflict
                }
            }
            (Conflict, _) | (_, Conflict) => Conflict,
        })
    }

    /// 照合を要する演算が消費したときの実効照合。衝突は `42P22`、照合なし・既定は
    /// [`crate::collation::Collation::DEFAULT`]。
    pub(crate) fn consume(self) -> Result<crate::collation::Collation, SqlSurfaceError> {
        match self {
            CollDerivation::Conflict => Err(SqlSurfaceError::IndeterminateCollation),
            CollDerivation::Implicit(c) | CollDerivation::Explicit(c) => Ok(c),
            CollDerivation::NotCollatable | CollDerivation::Default => {
                Ok(crate::collation::Collation::DEFAULT)
            }
        }
    }

    /// 非バイト列順の照合を含むか（比較専用の束縛へ分岐する判定）。
    fn mentions_non_byte_order(self) -> bool {
        match self {
            CollDerivation::Implicit(c) | CollDerivation::Explicit(c) => !c.is_byte_order(),
            CollDerivation::NotCollatable | CollDerivation::Default | CollDerivation::Conflict => {
                false
            }
        }
    }
}

/// 照合の導出対象にする葉の形か（列参照・文字列リテラル・`COLLATE`）。それ以外の式は
/// 導出せず、非バイト列順の列が混じれば従来どおり [`require_wired_collation`] が拒否する。
fn is_collation_leaf_shape(expr: &Expr) -> bool {
    matches!(
        expr,
        Expr::Ident(_) | Expr::String(_) | Expr::Collate { .. }
    )
}

/// 葉の式の照合の導出。葉でない式（関数呼び出し等）や UDF パラメータ参照は `None`。
fn derive_leaf_collation(expr: &Expr, env: &BindEnv<'_>) -> Option<CollDerivation> {
    match expr {
        Expr::String(_) => Some(CollDerivation::Default),
        Expr::Collate { collation, .. } => Some(CollDerivation::Explicit(*collation)),
        Expr::Ident(name) => {
            if env.params.contains_key(name.to_ascii_lowercase().as_str()) {
                return None;
            }
            let column = env.schema?.columns.iter().find(|c| &c.name == name);
            Some(match column {
                Some(c) if c.ty.is_text_like() || matches!(c.ty, ColumnType::Bpchar(_)) => {
                    match c.collation {
                        Some(coll) => CollDerivation::Implicit(coll),
                        None => CollDerivation::Default,
                    }
                }
                _ => CollDerivation::NotCollatable,
            })
        }
        _ => None,
    }
}

/// 葉の式（`COLLATE` の入れ子を含む）が非バイト列順の照合を含むか。`iu COLLATE "C" < 'b'` の
/// ように実効照合がバイト列順でも、ICU 列の参照を含む葉は専用の束縛（ガード解除）で扱う。
fn leaf_mentions_icu(expr: &Expr, env: &BindEnv<'_>) -> bool {
    match expr {
        Expr::Collate {
            expr: inner,
            collation,
        } => !collation.is_byte_order() || leaf_mentions_icu(inner, env),
        other => {
            derive_leaf_collation(other, env).is_some_and(CollDerivation::mentions_non_byte_order)
        }
    }
}

/// 比較演算子の両辺（葉）から実効照合を導出する。分岐が不要（葉でない・非バイト列順の
/// 照合が絡まない）なら `Ok(None)`。明示同士の不一致は `42P21`、暗黙同士の衝突は `42P22`
/// （PostgreSQL は行の比較時に返すが、本実装は束縛時に返す＝データに依存しない fail-closed）。
fn derive_comparison_collation(
    lhs: &Expr,
    rhs: &Expr,
    env: &BindEnv<'_>,
) -> Result<Option<crate::collation::Collation>, SqlSurfaceError> {
    let (Some(dl), Some(dr)) = (
        derive_leaf_collation(lhs, env),
        derive_leaf_collation(rhs, env),
    ) else {
        return Ok(None);
    };
    let merged = dl.merge(dr)?;
    let eff = merged.consume()?;
    if leaf_mentions_icu(lhs, env) || leaf_mentions_icu(rhs, env) || !eff.is_byte_order() {
        eff.ensure_available()?;
        Ok(Some(eff))
    } else {
        Ok(None)
    }
}

/// 照合の導出結果 `eff` を持つ比較（`> < >= <= =`）の束縛。両辺はガード解除付きで束縛し、
/// TEXT 同士で実効照合が非バイト列順なら [`BuiltinFn::TextCompare`] にする（バイト列順なら
/// 従来の `Binary`）。片側が文字列リテラルのときの型解釈は従来の腕と同じ。
fn bind_collated_comparison(
    op: BinOp,
    lhs: &Expr,
    rhs: &Expr,
    eff: crate::collation::Collation,
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    let (l, lt, r, rt) = match (lhs, rhs) {
        (other, Expr::String(s)) if !matches!(other, Expr::String(_)) => {
            env.collation_leaf = true;
            let (l, lt) = bind_expr_any(other, env, node_budget)?;
            let (r, rt) = bind_unknown_literal_against(s, &l, lt, env, node_budget)?;
            (l, lt, r, rt)
        }
        (Expr::String(s), other) if !matches!(other, Expr::String(_)) => {
            env.collation_leaf = true;
            let (r, rt) = bind_expr_any(other, env, node_budget)?;
            let (l, lt) = bind_unknown_literal_against(s, &r, rt, env, node_budget)?;
            (l, lt, r, rt)
        }
        _ => {
            env.collation_leaf = true;
            let (l, lt) = bind_expr_any(lhs, env, node_budget)?;
            env.collation_leaf = true;
            let (r, rt) = bind_expr_any(rhs, env, node_budget)?;
            (l, lt, r, rt)
        }
    };
    if lt == ExprType::Text && rt == ExprType::Text && !eff.is_byte_order() {
        return Ok((
            BoundExpr::Builtin {
                f: BuiltinFn::TextCompare(op, eff),
                args: vec![l, r],
            },
            ExprType::Bool,
        ));
    }
    bind_binary(op, l, lt, r, rt)
}
/// 時刻関数を束縛する文脈の確定時刻を取り出す。`None`（読み取り文の入口が時計を確定していない
/// 文脈。INSERT／UPDATE／DELETE／COPY／CHECK／DEFAULT／VIEW 本文等）は `0A000` で拒否する
/// （SQL-37・Issue #1586。許可リスト型の fail-closed）。
fn require_clock(env: &BindEnv<'_>) -> Result<StatementClock, SqlSurfaceError> {
    // 分割実行 DML が「時刻値関数を含む文か」を判定するための印（`time_fn::ClockScope::was_used`）。
    time_fn::mark_clock_used();
    env.clock
        .ok_or_else(|| SqlSurfaceError::FeatureNotSupported {
            detail: "current time functions are not supported in this context".to_string(),
        })
}

/// 「トランザクション固定のみ」スコープ（分割実行 DML。[`time_fn::ClockPolicy::TxnFixedOnly`]）で
/// `statement_timestamp()`・`clock_timestamp()` を `0A000` にする（再開時に値を再現できないため
/// fail-closed。SQL-37・RECOVER-11・Issue #1587・#2188）。原子版の書き込み文は
/// [`time_fn::ClockPolicy::All`] のためここでは拒否しない。
fn reject_non_txn_fixed_clock(name: &str) -> Result<(), SqlSurfaceError> {
    if time_fn::current_clock_policy() == time_fn::ClockPolicy::TxnFixedOnly {
        return Err(SqlSurfaceError::FeatureNotSupported {
            detail: format!("{name}() is not supported in a partitioned statement"),
        });
    }
    Ok(())
}

/// 括弧なし値関数（`CURRENT_TIMESTAMP`・`CURRENT_DATE`・`LOCALTIMESTAMP`）を束縛時に確定した
/// 定数へ解決する。`CURRENT_TIME`・`LOCALTIME` は TIME 型が未実装のため `0A000`。
fn bind_value_function(
    kind: ValueFunctionKind,
    precision: Option<u8>,
    env: &BindEnv<'_>,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    match kind {
        ValueFunctionKind::CurrentUser
        | ValueFunctionKind::SessionUser
        | ValueFunctionKind::User
        | ValueFunctionKind::CurrentRole
        | ValueFunctionKind::CurrentCatalog => bind_session_identity(kind),
        // `CURRENT_TIME` は戻り値が timetz（TIMETZ 未実装）のため `0A000` のまま。
        ValueFunctionKind::CurrentTime => Err(SqlSurfaceError::FeatureNotSupported {
            detail: "TIME WITH TIME ZONE values are not supported".to_string(),
        }),
        // `LOCALTIME[(p)]` はトランザクション開始時刻の時刻部（TimeZone 未実装の間は UTC。
        // 設計 D8。Issue #2188）。
        ValueFunctionKind::LocalTime => {
            let clock = require_clock(env)?;
            let micros = match precision {
                None => clock.txn_start_micros,
                Some(p) => time_fn::round_to_precision(clock.txn_start_micros, p).ok_or(
                    SqlSurfaceError::InvalidParameterValue {
                        detail: "time precision must be between 0 and 6",
                    },
                )?,
            };
            Ok((
                BoundExpr::Time(time_fn::micros_to_time_of_day(micros)),
                ExprType::Time,
            ))
        }
        ValueFunctionKind::CurrentDate => {
            let clock = require_clock(env)?;
            let days = time_fn::micros_to_days(clock.txn_start_micros).ok_or_else(|| {
                SqlSurfaceError::datetime_field_overflow("current date is out of range")
            })?;
            Ok((BoundExpr::Date(days), ExprType::Date))
        }
        ValueFunctionKind::CurrentTimestamp | ValueFunctionKind::LocalTimestamp => {
            let clock = require_clock(env)?;
            let micros = match precision {
                None => clock.txn_start_micros,
                Some(p) => time_fn::round_to_precision(clock.txn_start_micros, p).ok_or(
                    SqlSurfaceError::InvalidParameterValue {
                        detail: "timestamp precision must be between 0 and 6",
                    },
                )?,
            };
            Ok((BoundExpr::Timestamp(micros), ExprType::Timestamp))
        }
    }
}

/// 裸の `current_user` 等を束縛時に確定した `text` の定数へ解決する。
fn bind_session_identity(
    kind: ValueFunctionKind,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    Ok((
        BoundExpr::Text(session_identity_text(kind)?),
        ExprType::Text,
    ))
}

/// 裸の `current_user` 等の値。[`crate::sql::search_path::SchemaFnScope`] から読み、スコープが無い
/// 文脈は `0A000`（fail-closed）。型の公告だけの文脈では空文字を返す。
pub(crate) fn session_identity_text(kind: ValueFunctionKind) -> Result<String, SqlSurfaceError> {
    use crate::sql::search_path::{current_schema_fn_mode, SchemaFnMode};
    let unsupported = || SqlSurfaceError::FeatureNotSupported {
        detail: format!("{} is not supported in this context", kind.as_sql()),
    };
    let text = match current_schema_fn_mode().ok_or_else(unsupported)? {
        SchemaFnMode::Unresolved(miss) => {
            miss.set(crate::sql::search_path::SessionCalls {
                schema: false,
                identity: true,
            });
            return Err(unsupported());
        }
        SchemaFnMode::TypesOnly => String::new(),
        SchemaFnMode::Values(v) => v.identity().ok_or_else(unsupported)?.value(kind)?,
    };
    Ok(text)
}

/// `expr` が PostgreSQL の int4 になる式（int4 範囲の整数リテラル・INTEGER 列・
/// それらの四則演算）かを AST から判定する（`->`／`->>` の添字右辺の型規則。D6）。
fn is_int4_expr(expr: &Expr, env: &BindEnv<'_>) -> bool {
    match expr {
        Expr::Number(raw) => matches!(
            classify_projection_integer_literal(raw),
            Some((_, NumericKind::Int4))
        ),
        Expr::Ident(name) => env.schema.is_some_and(|sc| {
            sc.columns
                .iter()
                .find(|c| &c.name == name)
                .is_some_and(|c| matches!(c.ty, ColumnType::Integer))
        }),
        Expr::Binary {
            op: BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem,
            lhs,
            rhs,
        } => is_int4_expr(lhs, env) && is_int4_expr(rhs, env),
        // `json_array_length` の戻り型は int4（Issue #2180）。
        Expr::Call { name, .. } => name.eq_ignore_ascii_case("json_array_length"),
        _ => false,
    }
}

/// jsonb パス取得演算子（`->` `->>` `#>` `#>>`。対象ビヘイビア: TABLE-25。Issue #1596）
/// の束縛。左辺は jsonb 列の参照または入れ子のパス演算子のみ（それ以外は `42883`、
/// `json` 列は原文保持の意味論が別 Issue のため `0A000`）。右辺は演算子ごとに型規則で
/// キー・添字・パスへ確定させ、評価時に型を再判定しない。
fn bind_json_access(
    op: JsonAccessOp,
    lhs: &Expr,
    rhs: &Expr,
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    // TABLE-35・Issue #1603: `&&` と、配列オペランドを持つ `@>`／`<@` は配列の述語（jsonb の述語とは
    // 別の束縛）。`&&` に配列でないオペランドが来た場合も配列側の束縛が `42883` で拒否する。
    if op == JsonAccessOp::Overlap
        || (matches!(op, JsonAccessOp::Contains | JsonAccessOp::ContainedBy)
            && (is_array_expr(lhs, env) || is_array_expr(rhs, env)))
    {
        return crate::sql::array_ops::bind_array_containment(op, lhs, rhs, env, node_budget);
    }
    if matches!(op, JsonAccessOp::PathExists | JsonAccessOp::PathMatch) {
        return crate::sql::jsonpath_fn::bind_jsonpath_operator(op, lhs, rhs, env, node_budget);
    }
    if op.is_predicate() {
        return bind_json_predicate(op, lhs, rhs, env, node_budget);
    }
    if matches!(op, JsonAccessOp::Concat | JsonAccessOp::DeletePath) {
        return bind_json_modify(op, lhs, rhs, env, node_budget);
    }
    let operator_missing = || {
        SqlSurfaceError::undefined_function(format!(
            "operator does not exist: the operand types do not match the {} operator",
            op.as_sql()
        ))
    };
    // 左辺。jsonb 列は裸の識別子のときだけここで束縛する（それ以外の位置での jsonb 列参照は
    // 従来どおり束縛段が 22000 で拒否する）。
    let (l_bound, l_ty) = match lhs {
        Expr::Ident(name) if !env.params.contains_key(name.to_ascii_lowercase().as_str()) => {
            let column = env
                .schema
                .and_then(|sc| sc.columns.iter().enumerate().find(|(_, c)| &c.name == name));
            match column {
                Some((index, c)) if matches!(c.ty, ColumnType::Jsonb) => {
                    *node_budget = node_budget.checked_sub(1).ok_or_else(|| {
                        SqlSurfaceError::payload_too_large("expression is too large")
                    })?;
                    (BoundExpr::JsonbColumnRef { index }, ExprType::Json)
                }
                Some((index, c)) if matches!(c.ty, ColumnType::Json) => {
                    *node_budget = node_budget.checked_sub(1).ok_or_else(|| {
                        SqlSurfaceError::payload_too_large("expression is too large")
                    })?;
                    (BoundExpr::JsonColumnRef { index }, ExprType::JsonText)
                }
                _ => bind_expr_in(lhs, env, node_budget)?,
            }
        }
        _ => bind_expr_any(lhs, env, node_budget)?,
    };
    if l_ty != ExprType::Json && l_ty != ExprType::JsonText {
        return Err(operator_missing());
    }
    let as_text = matches!(op, JsonAccessOp::GetText | JsonAccessOp::PathText);
    // `->`／`#>` の結果型は左辺と同じ（jsonb は正規化値、json は原文の部分テキスト）。
    let result_ty = if as_text { ExprType::Text } else { l_ty };
    let rhs_bound = match op {
        JsonAccessOp::Get | JsonAccessOp::GetText => {
            // 添字が int4 式なら、WHERE／UPDATE／DELETE 等の非投影経路でも投影経路と同じ
            // 型付き整数演算（中間 int4 あふれは 22003・整数除算は切り捨て）で束縛し、
            // 経路間で評価結果が食い違わないようにする（f64 評価だと中間あふれを見逃す）。
            let subscript_is_int4 = is_int4_expr(rhs, env);
            let saved_typed_arith = env.typed_arith;
            if subscript_is_int4 {
                env.typed_arith = true;
            }
            let bound = bind_expr_in(rhs, env, node_budget);
            env.typed_arith = saved_typed_arith;
            let (r_bound, r_ty) = bound?;
            match r_ty {
                ExprType::Text => JsonAccessRhs::Key(Box::new(r_bound)),
                ExprType::Scalar if subscript_is_int4 => JsonAccessRhs::Index(Box::new(r_bound)),
                _ => return Err(operator_missing()),
            }
        }
        JsonAccessOp::Contains
        | JsonAccessOp::ContainedBy
        | JsonAccessOp::Exists
        | JsonAccessOp::ExistsAny
        | JsonAccessOp::ExistsAll
        | JsonAccessOp::Concat
        | JsonAccessOp::DeletePath
        | JsonAccessOp::PathExists
        | JsonAccessOp::PathMatch
        | JsonAccessOp::Overlap => {
            return Err(SqlSurfaceError::Internal {
                detail: "JSON predicate or modify operator reached the path operator binder"
                    .to_string(),
            })
        }
        JsonAccessOp::Path | JsonAccessOp::PathText => {
            let Expr::String(literal) = rhs else {
                return Err(SqlSurfaceError::FeatureNotSupported {
                    detail: "the right operand of #> and #>> must be a text[] literal".to_string(),
                });
            };
            *node_budget = node_budget
                .checked_sub(1)
                .ok_or_else(|| SqlSurfaceError::payload_too_large("expression is too large"))?;
            let array_ty = crate::catalog::ArrayType::new(
                crate::catalog::ArrayElemType::Text,
                crate::catalog::MAX_ARRAY_ELEMENTS,
            )
            .map_err(|_| SqlSurfaceError::Internal {
                detail: "text[] type construction failed".to_string(),
            })?;
            match crate::sql::parser::parse_array_literal(literal, array_ty)? {
                crate::row_codec::ArrayValue::Text(items) => JsonAccessRhs::Path(items),
                _ => {
                    return Err(SqlSurfaceError::Internal {
                        detail: "text[] literal parsed to a non-text array".to_string(),
                    })
                }
            }
        }
    };
    Ok((
        BoundExpr::JsonAccess {
            lhs: Box::new(l_bound),
            rhs: rhs_bound,
            as_text,
        },
        result_ty,
    ))
}

/// `||` のオペランドを通常の式として束縛する（`json` 列・json 値も拒否せず型を返す）。
/// 型の組の可否は束縛後に [`reject_concat_pair`] が静的な型だけで決める。ここで json を先に
/// 弾くと、反対側の束縛エラー（`42703` 等）より前に `0A000` が出て、PG の演算子解決順
/// （被演算子の解決 → 演算子の有無）とずれる（Issue #3277・SQL-42）。
fn bind_json_concat_operand(
    expr: &Expr,
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    bind_expr_any(expr, env, node_budget)
}

/// `||` の被演算子の分類（Issue #3277・SQL-42）。[`reject_concat_pair`] の入力。
#[derive(Clone, Copy, PartialEq, Eq)]
enum ConcatClass {
    /// text／varchar／bpchar・型なし文字列リテラル・裸の NULL。
    Text,
    /// jsonb。
    Jsonb,
    /// json（原文保持）。
    JsonText,
    /// 配列。
    Array,
    /// bytea。
    Bytea,
    /// vector。
    Vector,
    /// bit。
    Bit,
    /// 上記以外のスカラー（数値・bool・日時・interval・uuid 等）。
    Other,
}

/// 束縛済みの式型を `||` の被演算子の分類へ写す。`ExprType` に variant が増えたら
/// コンパイルエラーにして、未知の型を通す側へ倒さない。
fn concat_class(ty: ExprType) -> ConcatClass {
    match ty {
        ExprType::Text => ConcatClass::Text,
        ExprType::Json => ConcatClass::Jsonb,
        ExprType::JsonText => ConcatClass::JsonText,
        ExprType::Array => ConcatClass::Array,
        ExprType::Bytea => ConcatClass::Bytea,
        ExprType::Vector => ConcatClass::Vector,
        ExprType::Bit => ConcatClass::Bit,
        ExprType::Scalar
        | ExprType::Bool
        | ExprType::Date
        | ExprType::Timestamp
        | ExprType::Time
        | ExprType::TimestampTz
        | ExprType::Interval
        | ExprType::Numeric
        | ExprType::Oid
        | ExprType::Reg(_)
        | ExprType::Uuid => ConcatClass::Other,
    }
}

/// `||` で連結に束縛できなかった型の組の拒否 SQLSTATE を 1 箇所で決める
/// （Issue #3277・SQL-42。分類表は `docs/design/json-expr-type-mapping.md`）。
/// PG が受理するが本実装が未実装の組は `0A000`、PG に演算子が無い組は `42883`。
/// 判定は束縛時の静的な型だけで行い、行の値・他テナントの有無で結果を変えない。
/// 非 text の暗黙連結（Issue #3278）は [`try_bind_text_concat`] が先に連結へ束縛するため、
/// ここへ届く `Text × 非 Text` は配列・bytea・vector・bit・jsonb の組だけ。
/// `array_compatible` は、配列を含む組で配列の要素型と反対側の型が PG の演算子解決で
/// 成立し得るか（[`concat_array_pair_compatible`]）。成立しない組（`integer[] || boolean[]` 等）は `42883`。
fn reject_concat_pair(l: ConcatClass, r: ConcatClass, array_compatible: bool) -> SqlSurfaceError {
    use ConcatClass::*;
    let unimplemented_pair = match (l, r) {
        // PG の配列の `||`（TABLE-35）。解決できる組だけ未実装（`0A000`）。
        (Array, _) | (_, Array) => array_compatible,
        // PG の `anynonarray || text`（非 text の暗黙連結。#3278）。
        (Text, other) | (other, Text) => other != Text,
        // bytea／vector／bit 同士の連結演算子は PG／pgvector にあるが未実装。
        (Bytea, Bytea) | (Vector, Vector) | (Bit, Bit) => true,
        _ => false,
    };
    if unimplemented_pair {
        SqlSurfaceError::FeatureNotSupported {
            detail: "the || operator is not supported for these operand types".to_string(),
        }
    } else {
        SqlSurfaceError::undefined_function(
            "operator does not exist: the operand types do not match the || operator".to_string(),
        )
    }
}

/// 配列を含む `||` の組で、配列の要素型と反対側（配列なら要素型、スカラーならその型）が
/// PG の演算子解決で成立し得るかを静的な型だけで判定する（Issue #3277 の PR 指摘）。
/// 型なしリテラル・裸の NULL（`None`）と、型を表せない要素（ENUM 等）は成立し得る側（`0A000`）へ倒す。
/// json・jsonb・bytea・bit のスカラーは、反対側が同じ要素型の配列（`jsonb[] || jsonb` 等）のときだけ
/// 成立し得る。vector は配列要素型にならないので常に成立しない。
/// 日付・時刻系の要素型（date／timestamp／timestamptz）は PG の暗黙変換で互いに成立し得る。
fn concat_array_pair_compatible(
    lhs: &Expr,
    l: &Option<(BoundExpr, ExprType)>,
    rhs: &Expr,
    r: &Option<(BoundExpr, ExprType)>,
    env: &BindEnv<'_>,
) -> bool {
    use crate::sql::cast::{source_cast_kind, CastKind, SourceKind};
    let is_special = |ty: &ExprType| {
        matches!(
            ty,
            ExprType::Json | ExprType::JsonText | ExprType::Bytea | ExprType::Bit
        )
    };
    let mut kinds: Vec<CastKind> = Vec::new();
    let sides = [(lhs, l, r), (rhs, r, l)];
    for (expr, side, other) in sides {
        let Some((bound, ty)) = side else { continue };
        if matches!(ty, ExprType::Vector) {
            return false;
        }
        let other_expr = if std::ptr::eq(expr, lhs) { rhs } else { lhs };
        // `BIT(n)[]` はスカラー BIT と同じ `SourceKind::Bit` になるため、`ExprType` で配列側を区別する
        // （Issue #3277 の PR 指摘）。BIT 配列は反対側が BIT スカラー・BIT 配列のときだけ成立し得る。
        let is_bit_array = |e: &Expr, b: &BoundExpr, t: &ExprType| {
            *t == ExprType::Array
                && matches!(source_cast_kind(e, b, *t, env.schema()), SourceKind::Bit)
        };
        if is_bit_array(expr, bound, ty) {
            return match other {
                None => true,
                Some((ob, oty)) => *oty == ExprType::Bit || is_bit_array(other_expr, ob, oty),
            };
        }
        if is_special(ty) {
            // 反対側が同じ要素型の配列のときだけ成立し得る（`bytea[] || bytea` 等）。
            let Some((other_bound, other_ty)) = other else {
                return false;
            };
            if is_bit_array(other_expr, other_bound, other_ty) {
                return *ty == ExprType::Bit;
            }
            return match source_cast_kind(other_expr, other_bound, *other_ty, env.schema()) {
                SourceKind::Array(None) => true,
                SourceKind::Array(Some(t)) => {
                    match source_cast_kind(expr, bound, *ty, env.schema()) {
                        SourceKind::Known(k) => k == t.kind(),
                        _ => false,
                    }
                }
                _ => false,
            };
        }
        match source_cast_kind(expr, bound, *ty, env.schema()) {
            SourceKind::Known(k) => kinds.push(k),
            SourceKind::Array(Some(t)) => kinds.push(t.kind()),
            SourceKind::UnknownNumeric => kinds.push(CastKind::Int4),
            SourceKind::Array(None) | SourceKind::Outside | SourceKind::Bit => return true,
        }
    }
    // date／timestamp／timestamptz は PG が暗黙変換で成立させる。ARRAY 構築の共通型判定
    // （`common_element_type`）は timestamp と timestamptz を不一致にするため別に判定する。
    let all_datetime = !kinds.is_empty()
        && kinds.iter().all(|k| {
            matches!(
                k,
                CastKind::Date | CastKind::Timestamp | CastKind::TimestampTz
            )
        });
    all_datetime
        || !matches!(
            crate::sql::array_expr::common_element_type(&kinds),
            Err(SqlSurfaceError::DatatypeMismatch { .. })
        )
}

/// [`try_bind_text_concat`] の結果。text 連結に束縛できたか、従来経路へ流すかを表す。
enum TextConcatBind {
    /// text 連結として束縛済み。
    Done((BoundExpr, ExprType)),
    /// text 連結ではない。葉（リテラル・識別子・数値リテラル）以外の束縛済みオペランドを
    /// 従来の jsonb 経路へ引き渡す（再束縛しない）。葉は `None`（従来経路が束縛し直す。葉なので
    /// 束縛時間は増えない）。
    Fallback {
        lhs: Option<(BoundExpr, ExprType)>,
        rhs: Option<(BoundExpr, ExprType)>,
    },
}

/// `||` のオペランドの束縛結果（[`try_bind_text_concat`] の内部表現）。
enum ConcatOperand {
    /// 型なし文字列リテラル・裸の NULL（束縛は text 判明後）。
    Literal,
    /// 数値リテラル（葉。`bind_cast` で正確な numeric 定数として text へ変換する）。
    Number,
    /// 束縛済みの式。`leaf` は識別子（従来経路へ戻すとき再束縛する）。
    Bound {
        bound: BoundExpr,
        ty: ExprType,
        leaf: bool,
    },
}

/// `||` のオペランドを 1 回だけ束縛して [`ConcatOperand`] にする。
fn classify_concat_operand(
    e: &Expr,
    env: &mut BindEnv<'_>,
    budget: &mut usize,
) -> Result<ConcatOperand, SqlSurfaceError> {
    match e {
        Expr::String(_) | Expr::Null => Ok(ConcatOperand::Literal),
        Expr::Number(_) => Ok(ConcatOperand::Number),
        Expr::Ident(name) => {
            if let Some((bound, ty)) = crate::sql::cast::bind_cast_operand_column(name, env) {
                crate::sql::cast::charge_node(budget)?;
                return Ok(ConcatOperand::Bound {
                    bound,
                    ty,
                    leaf: true,
                });
            }
            let (bound, ty) = bind_expr_any(e, env, budget)?;
            Ok(ConcatOperand::Bound {
                bound,
                ty,
                leaf: true,
            })
        }
        _ => {
            let (bound, ty) = bind_expr_any(e, env, budget)?;
            Ok(ConcatOperand::Bound {
                bound,
                ty,
                leaf: false,
            })
        }
    }
}

/// `||` の text 連結束縛（Issue #3276・#3278・SQL-42）。片側が text（型なしリテラル・裸の NULL を
/// 含む）で、他方が text か `CAST(.. AS text)` で変換できる型（数値・boolean・日時・interval・uuid・
/// json）のときだけ [`BuiltinFn::TextConcat`] に束縛して返す。変換は `sql::cast` の規則に従い、
/// 種別を静的に決められない数値と CHECK 本体は `CAST` と同じく `0A000`。jsonb が絡む組は
/// 従来経路（[`TextConcatBind::Fallback`]）、text と配列・bytea・vector・bit の組も同じく
/// 従来経路へ流し、拒否 SQLSTATE は [`reject_concat_pair`] が決める（Issue #3277）。葉でないオペランドは必ず 1 回だけ束縛する
/// （左結合の `||` 連鎖で部分木を二重に束縛すると束縛時間が指数的になるため）。
fn try_bind_text_concat(
    lhs: &Expr,
    rhs: &Expr,
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<TextConcatBind, SqlSurfaceError> {
    let l = classify_concat_operand(lhs, env, node_budget)?;
    let r = classify_concat_operand(rhs, env, node_budget)?;
    let is_text = |o: &ConcatOperand| match o {
        ConcatOperand::Literal => true,
        ConcatOperand::Bound { ty, .. } => *ty == ExprType::Text,
        ConcatOperand::Number => false,
    };
    // 0: text 相当 / 1: text へ変換できる / 2: jsonb / 3: 自前の `||` を持つ型（拒否）。
    let kind_of = |o: &ConcatOperand| match o {
        ConcatOperand::Literal => 0u8,
        ConcatOperand::Number => 1,
        ConcatOperand::Bound { ty, .. } => match ty {
            ExprType::Text => 0,
            ExprType::Json => 2,
            ExprType::Array | ExprType::Bytea | ExprType::Vector | ExprType::Bit => 3,
            _ => 1,
        },
    };
    let (lk, rk) = (kind_of(&l), kind_of(&r));
    let text_pair = lk == 0 && rk == 0;
    let convert_pair = (is_text(&l) && rk == 1) || (is_text(&r) && lk == 1);
    if !(text_pair || convert_pair) {
        let into_fallback = |o: ConcatOperand| match o {
            ConcatOperand::Bound {
                bound,
                ty,
                leaf: false,
            } => Some((bound, ty)),
            _ => None,
        };
        return Ok(TextConcatBind::Fallback {
            lhs: into_fallback(l),
            rhs: into_fallback(r),
        });
    }
    let finish = |o: ConcatOperand,
                  expr: &Expr,
                  env: &mut BindEnv<'_>,
                  budget: &mut usize|
     -> Result<BoundExpr, SqlSurfaceError> {
        let text = crate::sql::cast::CastType::Text;
        match o {
            ConcatOperand::Literal => Ok(bind_null_aware(expr, env, budget)?.0),
            ConcatOperand::Number => Ok(crate::sql::cast::bind_cast(expr, &text, env, budget)?.0),
            ConcatOperand::Bound {
                bound,
                ty: ExprType::Text,
                ..
            } => Ok(bound),
            ConcatOperand::Bound { bound, ty, .. } => {
                Ok(crate::sql::cast::cast_bound(expr, bound, ty, &text, env, budget)?.0)
            }
        }
    };
    let lb = finish(l, lhs, env, node_budget)?;
    let rb = finish(r, rhs, env, node_budget)?;
    *node_budget = node_budget
        .checked_sub(1)
        .ok_or_else(|| SqlSurfaceError::payload_too_large("expression is too large"))?;
    Ok(TextConcatBind::Done((
        BoundExpr::Builtin {
            f: BuiltinFn::TextConcat,
            args: vec![lb, rb],
        },
        ExprType::Text,
    )))
}

/// jsonb の連結・パス削除演算子（`||` `#-`。Issue #2181・TABLE-25）の束縛。
/// `||` は text 連結（Issue #3276）、両辺 jsonb（型なしリテラルは反対側が jsonb のとき jsonb として
/// 解釈）のみ受理し、拒否する組の SQLSTATE は [`reject_concat_pair`] が決める（Issue #3277）。`#-` は左辺 jsonb（`json` 列は
/// `42883`）・右辺 text[] リテラル（NULL 要素は `22004` の分類が未実装のため `0A000`）。
fn bind_json_modify(
    op: JsonAccessOp,
    lhs: &Expr,
    rhs: &Expr,
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    let operator_missing = || {
        SqlSurfaceError::undefined_function(format!(
            "operator does not exist: the operand types do not match the {} operator",
            op.as_sql()
        ))
    };
    if op == JsonAccessOp::DeletePath {
        let (l, l_ty) = bind_json_predicate_operand(lhs, env, node_budget)?;
        if l_ty != ExprType::Json {
            return Err(operator_missing());
        }
        let Expr::String(literal) = rhs else {
            return Err(SqlSurfaceError::FeatureNotSupported {
                detail: "the right operand of #- must be a text[] literal".to_string(),
            });
        };
        *node_budget = node_budget
            .checked_sub(1)
            .ok_or_else(|| SqlSurfaceError::payload_too_large("expression is too large"))?;
        let array_ty = crate::catalog::ArrayType::new(
            crate::catalog::ArrayElemType::Text,
            crate::catalog::MAX_ARRAY_ELEMENTS,
        )
        .map_err(|_| SqlSurfaceError::Internal {
            detail: "text[] type construction failed".to_string(),
        })?;
        let items = match crate::sql::parser::parse_array_literal(literal, array_ty)? {
            crate::row_codec::ArrayValue::Text(items) => items,
            _ => {
                return Err(SqlSurfaceError::Internal {
                    detail: "text[] literal parsed to a non-text array".to_string(),
                })
            }
        };
        let path = items
            .into_iter()
            .map(|e| {
                e.ok_or_else(|| SqlSurfaceError::FeatureNotSupported {
                    detail: "a NULL element in the #- path is not supported".to_string(),
                })
            })
            .collect::<Result<Vec<String>, _>>()?;
        return Ok((
            BoundExpr::JsonModify {
                op: JsonModifyOp::DeletePath,
                lhs: Box::new(l),
                rhs: JsonModifyRhs::Path(path),
            },
            ExprType::Json,
        ));
    }
    // `||`。text／varchar／型なしリテラル／NULL だけの組は strict な text 連結
    // （Issue #3276・SQL-42）。jsonb が絡む組・非 text の組は従来の jsonb 経路へ流す。
    let (pre_l, pre_r) = match try_bind_text_concat(lhs, rhs, env, node_budget)? {
        TextConcatBind::Done(done) => return Ok(done),
        TextConcatBind::Fallback { lhs, rhs } => (lhs, rhs),
    };
    // `||`（text 連結に束縛できなかった組）。jsonb 同士・jsonb と型なしリテラルだけが jsonb 連結で、
    // それ以外は静的な型の組から [`reject_concat_pair`] が拒否の SQLSTATE を決める。
    // 束縛済みのオペランドは再束縛しない。型なしリテラルは葉として扱い、jsonb 側が確定してから束縛する。
    let is_str = |e: &Expr| matches!(e, Expr::String(_));
    let l = match pre_l {
        Some(done) => Some(done),
        None if is_str(lhs) => None,
        None => Some(bind_json_concat_operand(lhs, env, node_budget)?),
    };
    let r = match pre_r {
        Some(done) => Some(done),
        None if is_str(rhs) => None,
        None => Some(bind_json_concat_operand(rhs, env, node_budget)?),
    };
    let (l_bound, r_bound) = match (l, r) {
        (Some((lb, ExprType::Json)), Some((rb, ExprType::Json))) => (lb, rb),
        (Some((ob, ExprType::Json)), None) => (ob, bind_json_predicate_literal(rhs, node_budget)?),
        (None, Some((ob, ExprType::Json))) => (bind_json_predicate_literal(lhs, node_budget)?, ob),
        (l, r) => {
            let class_of = |o: &Option<(BoundExpr, ExprType)>| {
                o.as_ref()
                    .map_or(ConcatClass::Text, |(_, ty)| concat_class(*ty))
            };
            let array_compatible = concat_array_pair_compatible(lhs, &l, rhs, &r, env);
            return Err(reject_concat_pair(
                class_of(&l),
                class_of(&r),
                array_compatible,
            ));
        }
    };
    Ok((
        BoundExpr::JsonModify {
            op: JsonModifyOp::Concat,
            lhs: Box::new(l_bound),
            rhs: JsonModifyRhs::Jsonb(Box::new(r_bound)),
        },
        ExprType::Json,
    ))
}

/// 加減算の段の `-` の左辺が jsonb を返しうる式かを AST から静的に判定する
/// （[`bind_json_delete`] へ振り分けるか、従来の算術へ流すかの分岐。Issue #2181）。
/// jsonb／json 列の識別子・jsonb を返すパス／連結／削除演算子・それらを左辺とする `-`。
fn is_json_expr(expr: &Expr, env: &BindEnv<'_>) -> bool {
    match expr {
        Expr::Ident(name) => {
            !env.params.contains_key(name.to_ascii_lowercase().as_str())
                && env.schema.is_some_and(|sc| {
                    sc.columns.iter().any(|c| {
                        &c.name == name && matches!(c.ty, ColumnType::Jsonb | ColumnType::Json)
                    })
                })
        }
        Expr::JsonAccess { op, .. } => matches!(
            op,
            JsonAccessOp::Get
                | JsonAccessOp::Path
                | JsonAccessOp::Concat
                | JsonAccessOp::DeletePath
        ),
        Expr::Binary {
            op: BinOp::Sub,
            lhs,
            ..
        } => is_json_expr(lhs, env),
        _ => false,
    }
}

/// `expr` が配列値の式かを AST の形から判定する（`sql::array_ops` が比較・包含・量化比較の
/// 配列オペランドを見分けるために使う。構文段はスキーマを知らないため束縛段で判定する）。
/// 配列列（UDF 仮引数を優先）・`ARRAY[...]`・スライス・配列型への CAST が対象で、`COLLATE` は
/// 剥がして見る。配列を返す関数が増えたら（Issue #1604）ここに足す。
pub(super) fn is_array_expr(expr: &Expr, env: &BindEnv<'_>) -> bool {
    match expr {
        Expr::Ident(name) => {
            !env.has_param(name)
                && env.schema.is_some_and(|sc| {
                    sc.columns
                        .iter()
                        .any(|c| &c.name == name && matches!(c.ty, ColumnType::Array(_)))
                })
        }
        Expr::ArrayConstructor(_) => true,
        // `current_schemas` は UDF 名に使えない予約名で、常に `text[]` を返す。
        Expr::Call { name, .. } if name.eq_ignore_ascii_case("current_schemas") => true,
        Expr::Subscript {
            subscript: ArraySubscript::Slice { .. },
            ..
        } => true,
        Expr::Cast {
            ty: crate::sql::cast::CastType::Array(_),
            ..
        } => true,
        Expr::Collate { expr, .. } => is_array_expr(expr, env),
        _ => false,
    }
}

/// `jsonb - text`／`jsonb - integer` の束縛（Issue #2181・TABLE-25）。`-` は加減算の段に
/// あるため構文段は [`BinOp::Sub`] を生成し、左辺が jsonb のときだけここへ来る。
/// `json` 列は `42883`（jsonb 専用の演算子）。右辺は text（キー削除）か int4 式（添字削除）、
/// それ以外は `42883`。`jsonb - text[]` は text[] を書く手段（キャスト・`ARRAY[...]`）が
/// 無いため対象外。
fn bind_json_delete(
    lhs: &Expr,
    rhs: &Expr,
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    // CHECK 本体では `||`・`#-` と同じく拒否する（構文段は型を知らないため `-` だけは
    // 束縛段で判定する。fail-closed）。
    if CHECK_BINDING.with(std::cell::Cell::get) {
        return Err(SqlSurfaceError::FeatureNotSupported {
            detail: "JSON operators are not supported in a CHECK constraint".to_string(),
        });
    }
    let operator_missing = || {
        SqlSurfaceError::undefined_function(
            "operator does not exist: the operand types do not match the - operator",
        )
    };
    let (l, l_ty) = bind_json_predicate_operand(lhs, env, node_budget)?;
    if l_ty != ExprType::Json {
        return Err(operator_missing());
    }
    bind_json_delete_rhs(l, rhs, env, node_budget)
}

/// 左辺を束縛済みの `jsonb - ...`（関数呼び出し等 AST 形で判定できない左辺。Issue #2181）。
fn bind_json_delete_bound(
    l: BoundExpr,
    rhs: &Expr,
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    if CHECK_BINDING.with(std::cell::Cell::get) {
        return Err(SqlSurfaceError::FeatureNotSupported {
            detail: "JSON operators are not supported in a CHECK constraint".to_string(),
        });
    }
    bind_json_delete_rhs(l, rhs, env, node_budget)
}

/// `jsonb - text`／`jsonb - integer` の右辺の束縛と型振り分け（[`bind_json_delete`] の後半）。
fn bind_json_delete_rhs(
    l: BoundExpr,
    rhs: &Expr,
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    let operator_missing = || {
        SqlSurfaceError::undefined_function(
            "operator does not exist: the operand types do not match the - operator",
        )
    };
    let subscript_is_int4 = is_int4_expr(rhs, env);
    let saved_typed_arith = env.typed_arith;
    if subscript_is_int4 {
        env.typed_arith = true;
    }
    let bound = bind_expr_in(rhs, env, node_budget);
    env.typed_arith = saved_typed_arith;
    let (r, r_ty) = bound?;
    let (op, rhs_bound) = match r_ty {
        ExprType::Text => (JsonModifyOp::DeleteKey, JsonModifyRhs::Key(Box::new(r))),
        ExprType::Scalar if subscript_is_int4 => {
            (JsonModifyOp::DeleteIndex, JsonModifyRhs::Index(Box::new(r)))
        }
        _ => return Err(operator_missing()),
    };
    Ok((
        BoundExpr::JsonModify {
            op,
            lhs: Box::new(l),
            rhs: rhs_bound,
        },
        ExprType::Json,
    ))
}
/// jsonb 述語（`@>` `<@` `?` `?|` `?&`。Issue #1598・TABLE-25）の jsonb オペランドを束縛する。
/// `json` 列は `42883`（PostgreSQL に json 用の演算子は無い。パス演算子の `0A000` とは
/// 異なる）、それ以外は通常の式として束縛する（jsonb 以外の型は呼び出し元が `42883` にする）。
fn bind_json_predicate_operand(
    expr: &Expr,
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    if let Expr::Ident(name) = expr {
        if !env.params.contains_key(name.to_ascii_lowercase().as_str()) {
            let is_json_column = env.schema.is_some_and(|sc| {
                sc.columns
                    .iter()
                    .any(|c| &c.name == name && matches!(c.ty, ColumnType::Json))
            });
            if is_json_column {
                return Err(SqlSurfaceError::undefined_function(
                    "operator does not exist: a json column cannot be used with a jsonb containment or existence operator",
                ));
            }
        }
    }
    bind_expr_any(expr, env, node_budget)
}

/// 型なし文字列リテラルを jsonb 述語のオペランドとして解釈する（1 ノード課金）。
fn bind_json_predicate_literal(
    expr: &Expr,
    node_budget: &mut usize,
) -> Result<BoundExpr, SqlSurfaceError> {
    let Expr::String(s) = expr else {
        return Err(SqlSurfaceError::Internal {
            detail: "jsonb literal operand is not a string literal".to_string(),
        });
    };
    *node_budget = node_budget
        .checked_sub(1)
        .ok_or_else(|| SqlSurfaceError::payload_too_large("expression is too large"))?;
    bind_jsonb_literal(s).map(|(b, _)| b)
}

/// jsonb の包含・存在演算子の束縛（Issue #1598・TABLE-25）。型規則は PostgreSQL に合わせ、
/// 合わない組は `42883`、`?|`／`?&` の右辺が text[] リテラルでない場合は `0A000`
/// （`#>` の前例。配列式は TABLE-35 の担当）。型なし文字列リテラルは反対側が jsonb のとき
/// jsonb として解釈する（不正な JSON は `22P02`、長さ超過は `54000`。左右どちらでも同じ）。
fn bind_json_predicate(
    op: JsonAccessOp,
    lhs: &Expr,
    rhs: &Expr,
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    let operator_missing = || {
        SqlSurfaceError::undefined_function(format!(
            "operator does not exist: the operand types do not match the {} operator",
            op.as_sql()
        ))
    };
    let pred_op = match op {
        JsonAccessOp::Contains => JsonPredicateOp::Contains,
        JsonAccessOp::ContainedBy => JsonPredicateOp::ContainedBy,
        JsonAccessOp::Exists => JsonPredicateOp::Exists,
        JsonAccessOp::ExistsAny => JsonPredicateOp::ExistsAny,
        JsonAccessOp::ExistsAll => JsonPredicateOp::ExistsAll,
        _ => {
            return Err(SqlSurfaceError::Internal {
                detail: "non-predicate JSON operator reached the predicate binder".to_string(),
            })
        }
    };
    let (l_bound, rhs_bound) = match pred_op {
        JsonPredicateOp::Contains | JsonPredicateOp::ContainedBy => {
            let lhs_is_literal = matches!(lhs, Expr::String(_));
            let rhs_is_literal = matches!(rhs, Expr::String(_));
            // 文字列リテラル同士は PostgreSQL では解決できるが、本実装は #1596 と同じ
            // `42883` に統一する（SQLSTATE 差は対象外）。
            if lhs_is_literal && rhs_is_literal {
                return Err(operator_missing());
            }
            // 非リテラル側を先に束縛して jsonb であることを確認し、その後にリテラル側を
            // jsonb として解釈する（左右どちらにリテラルを置いても同じ結果・同じ SQLSTATE）。
            let (l_bound, r_bound) = if lhs_is_literal {
                let (r, r_ty) = bind_json_predicate_operand(rhs, env, node_budget)?;
                if r_ty != ExprType::Json {
                    return Err(operator_missing());
                }
                (bind_json_predicate_literal(lhs, node_budget)?, r)
            } else {
                let (l, l_ty) = bind_json_predicate_operand(lhs, env, node_budget)?;
                if l_ty != ExprType::Json {
                    return Err(operator_missing());
                }
                if rhs_is_literal {
                    (l, bind_json_predicate_literal(rhs, node_budget)?)
                } else {
                    let (r, r_ty) = bind_json_predicate_operand(rhs, env, node_budget)?;
                    if r_ty != ExprType::Json {
                        return Err(operator_missing());
                    }
                    (l, r)
                }
            };
            (l_bound, JsonPredicateRhs::Jsonb(Box::new(r_bound)))
        }
        JsonPredicateOp::Exists => {
            let (l, l_ty) = bind_json_predicate_operand(lhs, env, node_budget)?;
            if l_ty != ExprType::Json {
                return Err(operator_missing());
            }
            let (r, r_ty) = bind_expr_in(rhs, env, node_budget)?;
            if r_ty != ExprType::Text {
                return Err(operator_missing());
            }
            (l, JsonPredicateRhs::Key(Box::new(r)))
        }
        JsonPredicateOp::ExistsAny | JsonPredicateOp::ExistsAll => {
            let (l, l_ty) = bind_json_predicate_operand(lhs, env, node_budget)?;
            if l_ty != ExprType::Json {
                return Err(operator_missing());
            }
            let Expr::String(literal) = rhs else {
                return Err(SqlSurfaceError::FeatureNotSupported {
                    detail: "the right operand of ?| and ?& must be a text[] literal".to_string(),
                });
            };
            *node_budget = node_budget
                .checked_sub(1)
                .ok_or_else(|| SqlSurfaceError::payload_too_large("expression is too large"))?;
            let array_ty = crate::catalog::ArrayType::new(
                crate::catalog::ArrayElemType::Text,
                crate::catalog::MAX_ARRAY_ELEMENTS,
            )
            .map_err(|_| SqlSurfaceError::Internal {
                detail: "text[] type construction failed".to_string(),
            })?;
            match crate::sql::parser::parse_array_literal(literal, array_ty)? {
                crate::row_codec::ArrayValue::Text(items) => (l, JsonPredicateRhs::Keys(items)),
                _ => {
                    return Err(SqlSurfaceError::Internal {
                        detail: "text[] literal parsed to a non-text array".to_string(),
                    })
                }
            }
        }
    };
    Ok((
        BoundExpr::JsonPredicate {
            op: pred_op,
            lhs: Box::new(l_bound),
            rhs: rhs_bound,
        },
        ExprType::Bool,
    ))
}

/// 型付き算術のオペランドの数値種別（Issue #1539・SQL-42）。`None` は倍精度扱い
/// （小数リテラル・疑似列 `id`・関数・`CASE` など。現状の f64 意味論のまま = フェイル
/// セーフ）。整数リテラルは `expr`（字面）から、列参照は束縛済みの `ColumnRef` と
/// スキーマから、入れ子の型付き算術はそのノードの種別から決める。O(1)。
pub(super) fn numeric_kind(
    expr: &Expr,
    bound: &BoundExpr,
    env: &BindEnv<'_>,
) -> Option<NumericKind> {
    match proj_kind_in_mode(expr, bound, env.schema, env.exact_int) {
        ProjKind::Num(k) => Some(k),
        ProjKind::Null | ProjKind::Other => None,
    }
}

/// 整数リテラルの数値種別。整数モードでは 2^53 を超える値も整数型、投影では倍精度（`None`）。
fn literal_kind(raw: &str, exact_int: bool) -> Option<NumericKind> {
    if exact_int {
        classify_exact_int_literal(raw).map(|(_, k)| k)
    } else {
        classify_projection_integer_literal(raw).map(|(_, k)| k)
    }
}

/// 投影式の数値種別の三値（Issue #1812）。`Null` は型を持たない `NULL`（条件式の分岐では中立）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProjKind {
    Null,
    Num(NumericKind),
    /// 倍精度・不明（従来どおり f64 意味論のまま）。
    Other,
}

/// `CASE`／`COALESCE` の分岐型の統一（PostgreSQL の UNION 型解決。`smallint < integer < bigint <
/// real`。`real` と整数が混ざれば `real` で、二項算術の [`combine_numeric_kind`] とは別規則）。
/// `NULL` は中立、`Other`（倍精度など）が混ざれば `Other`。
fn common_proj_kind(a: ProjKind, b: ProjKind) -> ProjKind {
    use NumericKind::{Float4, Int2, Int4, Int8};
    let rank = |k: NumericKind| match k {
        Int2 => 0,
        Int4 => 1,
        Int8 => 2,
        Float4 => 3,
    };
    match (a, b) {
        (ProjKind::Null, x) | (x, ProjKind::Null) => x,
        (ProjKind::Other, _) | (_, ProjKind::Other) => ProjKind::Other,
        (ProjKind::Num(x), ProjKind::Num(y)) => {
            ProjKind::Num(if rank(x) >= rank(y) { x } else { y })
        }
    }
}

/// 投影の束縛での数値種別（[`proj_kind_in_mode`] の投影版）。
pub(crate) fn projection_kind(
    expr: &Expr,
    bound: &BoundExpr,
    schema: Option<&TableSchema>,
) -> ProjKind {
    proj_kind_in_mode(expr, bound, schema, false)
}

/// 束縛済みの式（`expr` と `bound` は同形）の数値種別。条件式・`abs` は分岐・引数の種別を
/// 透過する（結果列型と演算解決の唯一の導出元。SQL-42 ポインタ）。`exact_int` は
/// [`BindEnv::exact_int`]（整数リテラルの分類だけが変わる）。
fn proj_kind_in_mode(
    expr: &Expr,
    bound: &BoundExpr,
    schema: Option<&TableSchema>,
    exact_int: bool,
) -> ProjKind {
    let recur = |e: &Expr, b: &BoundExpr| proj_kind_in_mode(e, b, schema, exact_int);
    match (expr, bound) {
        (Expr::Null, _) => return ProjKind::Null,
        (
            Expr::Case {
                whens, else_result, ..
            },
            BoundExpr::Case {
                whens: bound_whens,
                else_result: bound_else,
            },
        ) if whens.len() == bound_whens.len() => {
            let mut acc = ProjKind::Null;
            for ((_, r), (_, br)) in whens.iter().zip(bound_whens.iter()) {
                acc = common_proj_kind(acc, recur(r, br));
            }
            if let Some(e) = else_result {
                acc = common_proj_kind(acc, recur(e, bound_else));
            }
            return acc;
        }
        (
            Expr::Call { name, args },
            BoundExpr::MinMax {
                args: bound_args, ..
            },
        ) if args.len() == bound_args.len() => {
            let is_udf = !is_builtin_function_name(name);
            let mut acc = ProjKind::Null;
            for (a, b) in args.iter().zip(bound_args.iter()) {
                if is_udf && !is_bound_from(a, b, schema) {
                    return ProjKind::Other;
                }
                acc = common_proj_kind(acc, recur(a, b));
            }
            return acc;
        }
        (Expr::Coalesce(args), BoundExpr::Coalesce(bound_args))
            if args.len() == bound_args.len() =>
        {
            let mut acc = ProjKind::Null;
            for (a, b) in args.iter().zip(bound_args.iter()) {
                acc = common_proj_kind(acc, recur(a, b));
            }
            return acc;
        }
        // 結果型は比較演算子の解決と同じ昇格規則。整数同士は広い方、
        // 同種の `real` 同士は `real`、整数と `real`・倍精度・不明が混ざれば倍精度（`Other`）。
        (Expr::NullIf(l, r), BoundExpr::NullIf { lhs, rhs }) => {
            let a = recur(l, lhs);
            let b = recur(r, rhs);
            return match (a, b) {
                (ProjKind::Null, x) | (x, ProjKind::Null) => x,
                (ProjKind::Num(NumericKind::Float4), ProjKind::Num(NumericKind::Float4)) => a,
                (ProjKind::Num(NumericKind::Float4), _)
                | (_, ProjKind::Num(NumericKind::Float4)) => ProjKind::Other,
                (ProjKind::Num(_), ProjKind::Num(_)) => common_proj_kind(a, b),
                _ => ProjKind::Other,
            };
        }
        (
            Expr::Call { name, args },
            BoundExpr::Builtin {
                f: BuiltinFn::Abs,
                args: bound_args,
            },
        ) => {
            if let (Some(a), Some(b)) = (args.first(), bound_args.first()) {
                if is_builtin_function_name(name) || is_bound_from(a, b, schema) {
                    return recur(a, b);
                }
            }
            return ProjKind::Other;
        }
        _ => {}
    }
    match scalar_numeric_kind(expr, bound, schema, exact_int) {
        Some(k) => ProjKind::Num(k),
        None => ProjKind::Other,
    }
}

/// 本体の最上位が `abs`・`GREATEST`・`LEAST` の UDF の呼び出しで、実引数 `arg` の構文から決めた種別を、
/// 本体の引数 `bound` の種別として使ってよいか（Issue #4647）。`abs(y - x)` のように本体の引数が実引数
/// そのものでないと、別の引数の種別を結果の種別と取り違える。構文だけから種別が決まる葉（リテラルと
/// `CAST`）を照らし合わせる。ほかの葉の種別は `bound` から決まるので取り違えない。
fn is_bound_from(arg: &Expr, bound: &BoundExpr, schema: Option<&TableSchema>) -> bool {
    let all = |args: &[Expr], bounds: &[BoundExpr]| {
        args.len() == bounds.len()
            && args
                .iter()
                .zip(bounds)
                .all(|(a, b)| is_bound_from(a, b, schema))
    };
    let has_kind_of = |ty: &crate::sql::cast::CastType| match ty.numeric_kind() {
        None => true,
        Some(kind) => holds_kind(bound, kind == NumericKind::Float4, schema),
    };
    match (arg, bound) {
        (Expr::Number(raw), _) => match literal_kind(raw, false) {
            None => true,
            Some(kind) => holds_kind(bound, kind == NumericKind::Float4, schema),
        },
        (Expr::Cast { ty, .. }, _) => has_kind_of(ty),
        (Expr::Coalesce(args), BoundExpr::Coalesce(bounds)) => all(args, bounds),
        (Expr::NullIf(l, r), BoundExpr::NullIf { lhs, rhs }) => {
            is_bound_from(l, lhs, schema) && is_bound_from(r, rhs, schema)
        }
        (
            Expr::Case {
                whens, else_result, ..
            },
            BoundExpr::Case {
                whens: bound_whens,
                else_result: bound_else,
            },
        ) => {
            whens.len() == bound_whens.len()
                && whens
                    .iter()
                    .zip(bound_whens)
                    .all(|((_, r), (_, b))| is_bound_from(r, b, schema))
                && else_result
                    .as_ref()
                    .is_none_or(|e| is_bound_from(e, bound_else, schema))
        }
        (Expr::Call { args, .. }, BoundExpr::MinMax { args: bounds, .. })
        | (
            Expr::Call { args, .. },
            BoundExpr::Builtin {
                f: BuiltinFn::Abs,
                args: bounds,
            },
        ) => all(args, bounds),
        (Expr::Call { name, .. }, _) => {
            typed_value_cast_type(name).is_none_or(|ty| has_kind_of(&ty))
        }
        _ => true,
    }
}

/// 束縛済みの式 `bound` の値が整数（`real` なら整数か単精度）と分かるか（[`is_bound_from`] が使う）。
/// UDF 本体の算術は種別を持たないので、被演算子から決める。
fn holds_kind(bound: &BoundExpr, real: bool, schema: Option<&TableSchema>) -> bool {
    let holds = |b: &BoundExpr| holds_kind(b, real, schema);
    match bound {
        BoundExpr::Null => true,
        BoundExpr::Number(v) => real || v.fract() == 0.0,
        BoundExpr::Binary {
            op: BinOp::Add | BinOp::Sub | BinOp::Mul,
            lhs,
            rhs,
        } => holds(lhs) && holds(rhs),
        BoundExpr::Coalesce(args)
        | BoundExpr::MinMax { args, .. }
        | BoundExpr::Builtin {
            f: BuiltinFn::Abs,
            args,
        } => args.iter().all(holds),
        BoundExpr::NullIf { lhs, .. } => holds(lhs),
        BoundExpr::Case { whens, else_result } => {
            whens.iter().all(|(_, r)| holds(r)) && holds(else_result)
        }
        // `Expr::Null` は、束縛済みの式だけから種別を決めるための仮の構文木。
        _ => match scalar_numeric_kind(&Expr::Null, bound, schema, false) {
            Some(NumericKind::Float4) => real,
            Some(_) => true,
            None => false,
        },
    }
}

/// `bigint` の演算の被演算子が同じ演算なら、丸めない中間値を返す形にする
/// （[`BuiltinFn::ConditionInt8Arith`] の束縛だけが使う）。
fn keep_exact(mut bound: BoundExpr) -> BoundExpr {
    if let BoundExpr::Builtin {
        f: BuiltinFn::ConditionInt8Arith { exact, .. },
        ..
    } = &mut bound
    {
        *exact = true;
    }
    bound
}

/// `bigint` の被演算子が、2^53 を超えて丸めた値になりうるか（[`BuiltinFn::ConditionInt8Arith`] の束縛が
/// 除算の前に調べる）。[`keep_exact`] で正確に渡せる直接の入れ子は、その被演算子だけを調べる。
fn may_be_rounded(bound: &BoundExpr) -> bool {
    fn contains_rounded(b: &BoundExpr) -> bool {
        match b {
            BoundExpr::Number(v) => v.abs() > TYPED_INT_EXACT_MAX as f64,
            BoundExpr::Builtin {
                f: BuiltinFn::ConditionInt8Arith { .. },
                ..
            } => true,
            // 種別を持たない算術（UDF の本体）。
            BoundExpr::Binary { op, lhs, rhs } => {
                *op == BinOp::Mul || contains_rounded(lhs) || contains_rounded(rhs)
            }
            BoundExpr::Coalesce(args)
            | BoundExpr::MinMax { args, .. }
            | BoundExpr::Builtin {
                f: BuiltinFn::Abs | BuiltinFn::Cast(_),
                args,
            } => args.iter().any(contains_rounded),
            BoundExpr::NullIf { lhs, .. } => contains_rounded(lhs),
            BoundExpr::Case { whens, else_result } => {
                whens.iter().any(|(_, r)| contains_rounded(r)) || contains_rounded(else_result)
            }
            _ => false,
        }
    }
    match bound {
        BoundExpr::Builtin {
            f: BuiltinFn::ConditionInt8Arith { .. },
            args,
        } => args.iter().any(may_be_rounded),
        other => contains_rounded(other),
    }
}

/// [`ExprPlace::operand`] の位置で、UDF の結果の数値種別を宣言型にそろえる（[`bind_expr_any`] が使う。
/// Issue #4647）。引数・戻り値の値を変えない型変換は束縛済みの式に残らないため、展開後の式の列の型は
/// 結果の型と一致しない。`RETURNS` があれば宣言型、無ければ倍精度にする（整数とみなすと、倍精度の結果を
/// 整数で割ってしまう）。種別が既に合っていれば何も足さない。
fn with_declared_result_kind(
    expr: &Expr,
    name: &str,
    (bound, ty): (BoundExpr, ExprType),
    env: &BindEnv<'_>,
) -> (BoundExpr, ExprType) {
    use crate::sql::cast_value::{CastDst, CastFn, CastSrc};
    if ty != ExprType::Scalar || is_builtin_function_name(name) {
        return (bound, ty);
    }
    let Some(def) = env.registry.get(name) else {
        return (bound, ty);
    };
    let declared = def.return_type.as_ref().and_then(|t| t.numeric_kind());
    let current = match proj_kind_in_mode(expr, &bound, env.schema, env.exact_int) {
        ProjKind::Num(k) => Some(k),
        ProjKind::Null | ProjKind::Other => None,
    };
    if current == declared {
        return (bound, ty);
    }
    let (from, to) = match declared {
        Some(NumericKind::Int2) => (CastSrc::Int8, CastDst::Int2),
        Some(NumericKind::Int4) => (CastSrc::Int8, CastDst::Int4),
        Some(NumericKind::Int8) => (CastSrc::Int8, CastDst::Int8),
        Some(NumericKind::Float4) => (CastSrc::Float8, CastDst::Float4),
        None => (CastSrc::Float8, CastDst::Float8),
    };
    (crate::sql::cast::cast_node(CastFn { from, to }, bound), ty)
}

/// [`numeric_kind`] の葉の判定（条件式・`abs` の透過を含まない）。
fn scalar_numeric_kind(
    expr: &Expr,
    bound: &BoundExpr,
    schema: Option<&TableSchema>,
    exact_int: bool,
) -> Option<NumericKind> {
    if let Expr::Number(raw) = expr {
        return literal_kind(raw, exact_int);
    }
    // `CAST` の結果の数値種別は変換先の型（倍精度は既存の慣例どおり `None`。SQL-47・Issue #1590）。
    if let Expr::Cast { ty, .. } = expr {
        return ty.numeric_kind();
    }
    // 内部専用の型付き値（`$typed:<型>`。Issue #2779・#2799）も宣言型どおり（`$typed:int4 2` は int4）。
    if let Expr::Call { name, .. } = expr {
        if let Some(ty) = typed_value_cast_type(name) {
            return ty.numeric_kind();
        }
    }
    match bound {
        BoundExpr::ColumnRef { index } => {
            let column = schema?.columns.get(*index)?;
            NumericKind::from_column_type(&column.ty)
        }
        BoundExpr::Builtin {
            f: BuiltinFn::TypedArith(_, k) | BuiltinFn::ExactIntArith(_, k),
            ..
        } => Some(*k),
        BoundExpr::Builtin {
            f: BuiltinFn::ConditionInt8Arith { .. },
            ..
        } => Some(NumericKind::Int8),
        // 式の内側の相関スカラー（Issue #1848）は内側の結果列の型どおり（`count` は bigint、
        // `max(int4)` は int4、`real` は real）。倍精度・その他は `None`（f64 意味論）。
        BoundExpr::CorrelatedScalar(leaf) => NumericKind::from_column_type(leaf.column_type()),
        // 分岐の値変換・整数 `abs` の範囲検査が挿入する変換ノードは変換先の種別を持つ。
        BoundExpr::Builtin {
            f: BuiltinFn::Cast(c),
            ..
        } => match c.to {
            crate::sql::cast_value::CastDst::Int2 => Some(NumericKind::Int2),
            crate::sql::cast_value::CastDst::Int4 => Some(NumericKind::Int4),
            crate::sql::cast_value::CastDst::Int8 => Some(NumericKind::Int8),
            crate::sql::cast_value::CastDst::Float4 => Some(NumericKind::Float4),
            _ => None,
        },
        // `vector_dims` は int4（Issue #2012・SQL-72）。
        BoundExpr::Builtin {
            f: BuiltinFn::VectorDims,
            ..
        } => Some(NumericKind::Int4),
        // `json_array_length` は int4（Issue #2180）。整数除算・添字の型解決に反映する。
        BoundExpr::JsonTextFn(f) if f.result_is_int4() => Some(NumericKind::Int4),
        // 配列関数の長さ・位置は int4（TABLE-35・Issue #1604）。
        BoundExpr::ArrayFn(f) if f.result_is_int4() => Some(NumericKind::Int4),
        // 整数・real 要素の添字は要素型どおりの整数演算にする（TABLE-35・Issue #1602）。
        BoundExpr::ArrayIndex { elem, .. } => match elem {
            crate::catalog::ArrayElemType::SmallInt => Some(NumericKind::Int2),
            crate::catalog::ArrayElemType::Integer => Some(NumericKind::Int4),
            crate::catalog::ArrayElemType::BigInt => Some(NumericKind::Int8),
            crate::catalog::ArrayElemType::Real => Some(NumericKind::Float4),
            // 残りは静的な数値種別を持たない（要素型の追加時にここで判断を強制する。Issue #3229）。
            crate::catalog::ArrayElemType::Text
            | crate::catalog::ArrayElemType::Varchar(_)
            | crate::catalog::ArrayElemType::Bpchar(_)
            | crate::catalog::ArrayElemType::Bool
            | crate::catalog::ArrayElemType::Double
            | crate::catalog::ArrayElemType::Date
            | crate::catalog::ArrayElemType::Timestamp
            | crate::catalog::ArrayElemType::Time
            | crate::catalog::ArrayElemType::Interval
            | crate::catalog::ArrayElemType::TimestampTz
            | crate::catalog::ArrayElemType::Uuid
            | crate::catalog::ArrayElemType::Numeric { .. }
            | crate::catalog::ArrayElemType::Bytea
            | crate::catalog::ArrayElemType::Json
            | crate::catalog::ArrayElemType::Jsonb
            | crate::catalog::ArrayElemType::Bit(_)
            | crate::catalog::ArrayElemType::Enum => None,
        },
        // `jsonb_array_length` は int4 なので、算術でも整数演算に解決する（Issue #1599）。
        BoundExpr::JsonFn {
            f: JsonFnKind::ArrayLength,
            ..
        } => Some(NumericKind::Int4),
        _ => None,
    }
}

/// NUMERIC 算術（[`BuiltinFn::NumericArith`]）の被演算子を検査する。NUMERIC 値はそのまま、
/// 数値リテラルは正確な `Decimal` へ、整数種別の式（`Scalar` で運ばれる 2^53 以内の整数）は
/// そのまま通す。倍精度・単精度などの浮動小数との混在は近似を避けて `0A000` で拒否する
/// （PostgreSQL は double precision へ寄せるが、本実装は NUMERIC を f64 へ落とさない。fail-closed）。
fn numeric_operand(
    expr: &Expr,
    bound: BoundExpr,
    ty: ExprType,
    env: &BindEnv<'_>,
) -> Result<BoundExpr, SqlSurfaceError> {
    let unsupported = || SqlSurfaceError::FeatureNotSupported {
        detail: "NUMERIC arithmetic supports only NUMERIC and integer operands".to_string(),
    };
    match ty {
        ExprType::Numeric => Ok(bound),
        ExprType::Scalar => {
            if let Expr::Number(raw) = expr {
                return crate::numeric::parse_literal_exact(raw)
                    .map(BoundExpr::Numeric)
                    .map_err(|_| unsupported());
            }
            match projection_kind(expr, &bound, env.schema) {
                ProjKind::Num(NumericKind::Int2 | NumericKind::Int4 | NumericKind::Int8) => {
                    Ok(bound)
                }
                _ => Err(unsupported()),
            }
        }
        _ => Err(unsupported()),
    }
}

/// `CASE`／`COALESCE` の分岐に NUMERIC と `Scalar` が混在するとき、`Scalar` 側がすべて整数種別
/// （整数リテラル・整数型の式。評価値は 2^53 以内の整数）であることを確かめる。満たさなければ
/// 従来と同じ `42804`（分岐型の不一致）で拒否する（浮動小数が NUMERIC 列へ黙って混ざらない）。
fn validate_numeric_branches(
    branches: &[(&Expr, &BoundExpr, Option<ExprType>)],
    schema: Option<&TableSchema>,
    mismatch_detail: &str,
) -> Result<(), SqlSurfaceError> {
    for (expr, bound, ty) in branches {
        if *ty != Some(ExprType::Scalar) {
            continue;
        }
        let integer = match expr {
            // 小数リテラルも numeric の分岐として正確な `Decimal` へ寄せられる（PG と同じ）。
            Expr::Number(raw) => crate::numeric::parse_literal_exact(raw).is_ok(),
            _ => matches!(
                projection_kind(expr, bound, schema),
                ProjKind::Num(NumericKind::Int2 | NumericKind::Int4 | NumericKind::Int8)
            ),
        };
        if !integer {
            return Err(SqlSurfaceError::DatatypeMismatch {
                detail: mismatch_detail.to_string(),
            });
        }
    }
    Ok(())
}

/// 投影モードの `abs(<整数型>)` を、引数の整数種別への checked な変換で包む（Issue #1812）。
/// `Abs` の評価は f64 の絶対値だけなので、int2／int4 の最小値の `abs` が範囲外のまま通らないよう、
/// 結果を引数と同じ整数種別へ `CAST` 相当で戻して `22003` を発生させる（int8 は 2^53 以内の
/// 不変条件で運ばれるため対象外）。`abs` 以外・非投影モード・整数以外の引数は素通し。
fn wrap_integer_abs_range_check(
    builtin: BuiltinFn,
    args: &[Expr],
    node: BoundExpr,
    env: &BindEnv<'_>,
) -> BoundExpr {
    use crate::sql::cast_value::{CastDst, CastFn, CastSrc};
    if builtin != BuiltinFn::Abs || !env.typed_arith {
        return node;
    }
    let (Some(arg), BoundExpr::Builtin { args: bound, .. }) = (args.first(), &node) else {
        return node;
    };
    let Some(b) = bound.first() else {
        return node;
    };
    let to = match numeric_kind(arg, b, env) {
        Some(NumericKind::Int2) => CastDst::Int2,
        Some(NumericKind::Int4) => CastDst::Int4,
        _ => return node,
    };
    BoundExpr::Builtin {
        f: BuiltinFn::Cast(CastFn {
            from: CastSrc::Int8,
            to,
        }),
        args: vec![node],
    }
}

/// `CASE`／`COALESCE` の統一済み結果型へ分岐の値を揃える変換の種類。
#[derive(Clone, Copy, PartialEq, Eq)]
enum BranchCoercion {
    None,
    /// 結果型が NUMERIC。`Scalar` で運ばれる整数分岐を `Decimal` に変える。
    Numeric,
    /// 結果が `real`。整数分岐を単精度へ丸める。
    Float4,
}

/// 統一後の分岐に必要な値変換を決める。`exprs`／`bounds`／`tys` は分岐ごとに同順。
fn branch_coercion(
    env: &BindEnv<'_>,
    final_ty: ExprType,
    branches: &[(&Expr, &BoundExpr, Option<ExprType>)],
) -> BranchCoercion {
    if final_ty == ExprType::Numeric && env.numeric_arith {
        return BranchCoercion::Numeric;
    }
    if final_ty == ExprType::Scalar && (env.typed_arith || env.numeric_arith) {
        let mut acc = ProjKind::Null;
        for (e, b, _) in branches {
            acc = common_proj_kind(acc, projection_kind(e, b, env.schema));
        }
        if acc == ProjKind::Num(NumericKind::Float4) {
            return BranchCoercion::Float4;
        }
    }
    BranchCoercion::None
}

/// 分岐 1 つの値を [`BranchCoercion`] に従って変換する。変換対象は整数種別の `Scalar` 分岐だけ
/// （NUMERIC・単精度・NULL 分岐はそのまま）。
fn coerce_branch(
    coercion: BranchCoercion,
    expr: &Expr,
    bound: BoundExpr,
    ty: Option<ExprType>,
    schema: Option<&TableSchema>,
) -> BoundExpr {
    use crate::sql::cast_value::{CastDst, CastFn, CastSrc};
    if coercion == BranchCoercion::None || ty != Some(ExprType::Scalar) {
        return bound;
    }
    let is_int = matches!(expr, Expr::Number(raw) if classify_projection_integer_literal(raw).is_some())
        || (coercion == BranchCoercion::Numeric
            && matches!(expr, Expr::Number(raw) if crate::numeric::parse_literal_exact(raw).is_ok()))
        || matches!(
            projection_kind(expr, &bound, schema),
            ProjKind::Num(NumericKind::Int2 | NumericKind::Int4 | NumericKind::Int8)
        );
    if !is_int {
        return bound;
    }
    if coercion == BranchCoercion::Numeric {
        if let Expr::Number(raw) = expr {
            if let Ok(d) = crate::numeric::parse_literal_exact(raw) {
                return BoundExpr::Numeric(d);
            }
        }
    }
    let to = match coercion {
        BranchCoercion::Numeric => CastDst::Numeric(None),
        _ => CastDst::Float4,
    };
    BoundExpr::Builtin {
        f: BuiltinFn::Cast(CastFn {
            from: CastSrc::Int8,
            to,
        }),
        args: vec![bound],
    }
}

/// 分岐型の単一化（[`unify_branch_type`]）に、集計式項目の `NUMERIC` と整数の混在
/// （`coalesce(sum(bigint), 0)`）を足したもの。混在は NUMERIC に統一する。
fn unify_branch_type_numeric(
    env: &BindEnv<'_>,
    unified: &mut Option<ExprType>,
    ty: Option<ExprType>,
    mismatch_detail: &str,
) -> Result<(), SqlSurfaceError> {
    if env.numeric_arith {
        match (*unified, ty) {
            (Some(ExprType::Numeric), Some(ExprType::Scalar))
            | (Some(ExprType::Scalar), Some(ExprType::Numeric)) => {
                *unified = Some(ExprType::Numeric);
                return Ok(());
            }
            _ => {}
        }
    }
    unify_branch_type(unified, ty, mismatch_detail)
}

/// 二項算術の結果種別（PostgreSQL の演算子解決に合わせる）。`None` は倍精度
/// （既存の [`BoundExpr::Binary`] で束縛する）。`real + integer` は PostgreSQL でも
/// 暗黙キャスト候補のうち numeric カテゴリの優先型 float8 が選ばれ
/// `double precision` になるため、`(Float4, Int*)` は意図的に `None`（倍精度）とする。
fn combine_numeric_kind(l: Option<NumericKind>, r: Option<NumericKind>) -> Option<NumericKind> {
    use NumericKind::{Float4, Int2, Int4, Int8};
    match (l?, r?) {
        // PostgreSQL の演算子解決: smallint 同士は smallint、int4 が混ざれば integer、
        // bigint が混ざれば bigint（Issue #1560）。
        (Int2, Int2) => Some(Int2),
        (Int2 | Int4, Int2 | Int4) => Some(Int4),
        (Int2 | Int4 | Int8, Int2 | Int4 | Int8) => Some(Int8),
        (Float4, Float4) => Some(Float4),
        _ => None,
    }
}

/// 列の型名（エラーメッセージ用。リテラル本文は含めない）。
fn column_type_label(ty: &ColumnType) -> &'static str {
    match ty {
        ColumnType::Text => "text",
        ColumnType::Varchar(_) => "character varying",
        ColumnType::Bpchar(_) => "character",
        ColumnType::Vector(_) => "vector",
        ColumnType::SmallInt => "smallint",
        ColumnType::Integer => "integer",
        ColumnType::BigInt => "bigint",
        ColumnType::Real => "real",
        ColumnType::Double => "double precision",
        ColumnType::Boolean => "boolean",
        ColumnType::Date => "date",
        ColumnType::Timestamp => "timestamp",
        ColumnType::Time => "time",
        ColumnType::TimestampTz => "timestamp with time zone",
        ColumnType::Interval => "interval",
        ColumnType::Bit(_) => "bit",
        ColumnType::Oid => "oid",
        ColumnType::Reg(k) => k.type_name(),
        ColumnType::HalfVec(_) => "halfvec",
        ColumnType::Int8Vec(_) => "int8vec",
        ColumnType::SparseVec(_) => "sparsevec",
        ColumnType::Array(_) => "array",
        ColumnType::Bytea => "bytea",
        ColumnType::Json => "json",
        ColumnType::Jsonb => "jsonb",
        ColumnType::Enum(_) => "enum",
        ColumnType::Numeric { .. } => "numeric",
        ColumnType::Uuid => "uuid",
    }
}

/// 比較の片側が数値リテラル、もう片側が「式中参照を持たない列型」（BOOLEAN／UUID／
/// BYTEA／ARRAY／JSON／JSONB／ENUM）の列である場合に、列参照の拒否（`22000`）より先に
/// `42883`（演算子が存在しない。PostgreSQL の `operator does not exist` 相当）を返す
/// （Issue #1408・SQL-24・ERR-2）。NUMERIC 列は PostgreSQL に演算子があるため対象外で、
/// 従来の拒否のまま据え置く。`bind_expr_in` の比較腕のみから呼ばれる。
fn reject_numeric_literal_vs_operatorless_column(
    lhs: &Expr,
    rhs: &Expr,
    env: &BindEnv<'_>,
) -> Result<(), SqlSurfaceError> {
    let ident = match (lhs, rhs) {
        (Expr::Ident(n), Expr::Number(_)) | (Expr::Number(_), Expr::Ident(n)) => n,
        _ => return Ok(()),
    };
    let Some(schema) = env.schema else {
        return Ok(());
    };
    if env.params.contains_key(ident.to_ascii_lowercase().as_str()) {
        return Ok(());
    }
    let Some(column) = schema.columns.iter().find(|c| &c.name == ident) else {
        return Ok(());
    };
    match column.ty {
        ColumnType::Boolean
        | ColumnType::Uuid
        | ColumnType::Bytea
        | ColumnType::Array(_)
        | ColumnType::Json
        | ColumnType::Jsonb
        | ColumnType::Enum(_) => Err(SqlSurfaceError::undefined_function(format!(
            "operator does not exist: {} and numeric",
            column_type_label(&column.ty)
        ))),
        _ => Ok(()),
    }
}

/// 浮動小数の文字列／数値リテラルを `scalar_float::parse_double` の閉じた文法へ正規化する
/// （前後空白除去・符号は高々 1 つ・末尾ドット `1.` と先頭ドット `.5` の補完・指数部保持）。
/// 不正形は `None`（呼び出し側が `22P02` にする）。`bind_unknown_literal_against` と
/// [`parse_float_operand_literal`] が共有する（Issue #1408・#1438・SQL-24）。
fn normalize_float_literal_text(s: &str) -> Option<String> {
    let trimmed = s.trim_matches(|c: char| c.is_ascii_whitespace());
    // 符号は高々 1 つ（`+-1`・`-+1` は不正形）
    let (neg, body) = match trimmed.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", trimmed.strip_prefix('+').unwrap_or(trimmed)),
    };
    if body.starts_with(['+', '-']) {
        return None;
    }
    let (mantissa, exp) = match body.find(['e', 'E']) {
        Some(i) => (body.get(..i).unwrap_or(""), body.get(i..).unwrap_or("")),
        None => (body, ""),
    };
    let (int_part, frac_part) = match mantissa.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (mantissa, None),
    };
    let frac_norm = frac_part.filter(|f| !f.is_empty());
    let int_norm = if int_part.is_empty() && frac_norm.is_some() {
        "0"
    } else {
        int_part
    };
    Some(match frac_norm {
        Some(f) => format!("{neg}{int_norm}.{f}{exp}"),
        None => format!("{neg}{int_norm}{exp}"),
    })
}

/// REAL／DOUBLE 列と比較される数値リテラル（数値形・文字列形の双方）を `f64` へ解釈する
/// （Issue #1438・SQL-24・TABLE-13・ERR-2・ERR-4 ポインタ）。PostgreSQL は
/// `float 列 <op> リテラル` を float8 同士の比較として解決するため、整数列・疑似列 `id` 用の
/// 2^53 exactness 判定（[`parse_number_literal`]）はかけない。書式不正は `22P02`、
/// オーバーフロー・非ゼロのアンダーフローは `22003`。`-0` は `+0` へ正規化される。
/// エラーにリテラル本文は含めない。`bind_expr_in` の比較腕と
/// `bind_unknown_literal_against` から呼ばれる。
fn parse_float_operand_literal(raw: &str) -> Result<f64, SqlSurfaceError> {
    let malformed = || {
        SqlSurfaceError::invalid_text_representation("invalid input syntax for a numeric operand")
    };
    let normalized = normalize_float_literal_text(raw).ok_or_else(malformed)?;
    crate::scalar_float::parse_double(&normalized).map_err(|e| match e {
        crate::scalar_float::ParseFloatError::Malformed => malformed(),
        crate::scalar_float::ParseFloatError::OutOfRange => SqlSurfaceError::numeric_out_of_range(
            "numeric literal is out of range for type double precision",
        ),
    })
}

/// `expr` が UDF 仮引数に遮られない REAL／DOUBLE 実列の参照かを構文的に判定する
/// （Ident 束縛の優先順〔仮引数 > 実列〕と一致させる。Issue #1438）。
fn float_column_ident(expr: &Expr, env: &BindEnv<'_>) -> bool {
    let Expr::Ident(name) = expr else {
        return false;
    };
    let Some(schema) = env.schema else {
        return false;
    };
    if env.params.contains_key(name.to_ascii_lowercase().as_str()) {
        return false;
    }
    schema
        .columns
        .iter()
        .find(|c| &c.name == name)
        .is_some_and(|c| matches!(c.ty, ColumnType::Real | ColumnType::Double))
}

/// 浮動小数列相手の数値リテラルを束縛する（1 ノード課金。[`parse_float_operand_literal`] 経由）。
fn bind_float_number_literal(
    raw: &str,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    *node_budget = node_budget
        .checked_sub(1)
        .ok_or_else(|| SqlSurfaceError::payload_too_large("expression is too large"))?;
    Ok((
        BoundExpr::Number(parse_float_operand_literal(raw)?),
        ExprType::Scalar,
    ))
}

/// 比較の相手側が文字列リテラル（PostgreSQL の unknown 型）のとき、反対側 `other` の型に
/// 合わせてリテラルを束縛する（Issue #1408・SQL-24・ERR-2・ERR-6）。反対側が数値
/// （`ExprType::Scalar`）なら数値として解釈する: INTEGER／BIGINT 列は整数文法
/// （前後空白除去・任意の符号・1 桁以上の数字。`1.5` 等は `22P02`、列の範囲外は `22003`）、
/// それ以外（REAL／DOUBLE・式結果）は [`crate::scalar_float::parse_double`]。最終的に
/// [`parse_number_literal`] を通すため、数値リテラル形と同じ 2^53 の exactness 判定を共有する。
/// 反対側が数値以外のときは通常の文字列リテラル束縛（TEXT）へ委ね、型不一致は
/// [`bind_binary`] が `42883` にする。エラーにリテラル本文は含めない。
fn bind_unknown_literal_against(
    s: &str,
    other: &BoundExpr,
    other_ty: ExprType,
    env: &BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    *node_budget = node_budget
        .checked_sub(1)
        .ok_or_else(|| SqlSurfaceError::payload_too_large("expression is too large"))?;
    if other_ty == ExprType::Oid {
        return bind_oid_text_literal(s);
    }
    if let ExprType::Reg(k) = other_ty {
        return bind_reg_text_literal(k, s);
    }
    if is_cast_only_type(other_ty) {
        return Err(cast_only_unsupported(other_ty));
    }
    if s.len() > crate::row_codec::MAX_TEXT_FIELD_LEN as usize {
        return Err(SqlSurfaceError::payload_too_large(
            "string literal exceeds the maximum TEXT field length",
        ));
    }
    // Issue #1597・TABLE-25: jsonb 式と比較される型なし文字列リテラルは jsonb として
    // 解析する（PostgreSQL の `docb -> 'k' = '1'` と同じ解決）。
    if other_ty == ExprType::Json {
        return bind_jsonb_literal(s);
    }
    // `TIMESTAMPTZ` 式と比較される型なし文字列リテラルは timestamptz として束縛時のセッション TZ で
    // 解析する（PostgreSQL と同じ解決。Issue #1576）。
    if other_ty == ExprType::TimestampTz {
        reject_session_tz_in_check()?;
        let bound = bind_timestamptz_text_literal(s)?;
        return Ok((bound, ExprType::TimestampTz));
    }
    // `TIME` 式と比較される型なし文字列リテラルは TIME として解析する（PostgreSQL と同じ
    // 解決。Issue #1570）。エラーにリテラル本文は含めない（`bind_datetime_literal` と同じ写像）。
    if other_ty == ExprType::Time {
        return match crate::datetime::parse_time(s) {
            Ok(micros) => Ok((BoundExpr::Time(micros), ExprType::Time)),
            Err(crate::datetime::DateTimeLiteralError::Format(_)) => Err(
                SqlSurfaceError::invalid_datetime_format("invalid input syntax for type time"),
            ),
            Err(crate::datetime::DateTimeLiteralError::Overflow(_)) => Err(
                SqlSurfaceError::datetime_field_overflow("time field value out of range"),
            ),
        };
    }
    if other_ty != ExprType::Scalar {
        // 相手が `CHAR(n)` 列参照（`BpcharToText`）なら、型なし文字列リテラルは bpchar として
        // 解決され末尾の半角空白が比較に影響しない（TABLE-31・Issue #1566）。
        if matches!(
            other,
            BoundExpr::Builtin {
                f: BuiltinFn::BpcharToText,
                ..
            }
        ) {
            return Ok((
                BoundExpr::Text(s.trim_end_matches(' ').to_string()),
                ExprType::Text,
            ));
        }
        return Ok((BoundExpr::Text(s.to_string()), ExprType::Text));
    }
    let column_ty = match other {
        BoundExpr::ColumnRef { index } => env
            .schema
            .and_then(|sc| sc.columns.get(*index))
            .map(|c| &c.ty),
        _ => None,
    };
    let invalid = || {
        SqlSurfaceError::invalid_text_representation("invalid input syntax for a numeric operand")
    };
    let out_of_range =
        || SqlSurfaceError::numeric_out_of_range("numeric literal is out of range for the operand");
    let text = match column_ty {
        Some(ColumnType::SmallInt) | Some(ColumnType::Integer) | Some(ColumnType::BigInt) => {
            let trimmed = s.trim_matches(|c: char| c.is_ascii_whitespace());
            let v: i64 = trimmed.parse().map_err(|e: std::num::ParseIntError| {
                use std::num::IntErrorKind::{NegOverflow, PosOverflow};
                match e.kind() {
                    PosOverflow | NegOverflow => out_of_range(),
                    _ => invalid(),
                }
            })?;
            if matches!(column_ty, Some(ColumnType::Integer)) && i32::try_from(v).is_err() {
                return Err(out_of_range());
            }
            if matches!(column_ty, Some(ColumnType::SmallInt)) && i16::try_from(v).is_err() {
                return Err(out_of_range());
            }
            v.to_string()
        }
        _ => {
            // 文字列からの変換文法は数値リテラル形に揃える（正規化・検証は
            // [`parse_float_operand_literal`] と共有）。REAL／DOUBLE 列相手の比較は
            // 浮動小数同士の比較なので、2^53 の exactness 判定（整数列・疑似列 `id` 用）は
            // かけない（Issue #1438）。式結果相手（`column_ty == None`）だけは従来どおり
            // 下の `parse_number_literal` を通す。
            if matches!(column_ty, Some(ColumnType::Real) | Some(ColumnType::Double)) {
                return Ok((
                    BoundExpr::Number(parse_float_operand_literal(s)?),
                    ExprType::Scalar,
                ));
            }
            let normalized = normalize_float_literal_text(s).ok_or_else(invalid)?;
            crate::scalar_float::parse_double(&normalized).map_err(|e| match e {
                crate::scalar_float::ParseFloatError::Malformed => invalid(),
                crate::scalar_float::ParseFloatError::OutOfRange => out_of_range(),
            })?;
            normalized
        }
    };
    let mut n = parse_number_literal(&text)?;
    if n == 0.0 {
        // `-0` 字面も `+0.0` へ正規化する（`parse_double` の canonicalize と同じ F4 契約）。
        n = 0.0;
    }
    Ok((BoundExpr::Number(n), ExprType::Scalar))
}
/// 型なし文字列リテラルを jsonb として解析・正規化して束縛する（Issue #1597・TABLE-25）。
/// 比較の相手が jsonb のときの暗黙解釈で使い、後続の `::jsonb` キャスト（#1593）からも
/// 再利用できる唯一の解析経路。不正な JSON は `22P02`、長さ超過は `54000`。エラーに
/// リテラル本文は含めない。
pub(crate) fn bind_jsonb_literal(s: &str) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    match crate::json::canonicalize_jsonb_text(s) {
        Ok(text) => Ok((BoundExpr::JsonbLiteral(text), ExprType::Json)),
        Err(crate::json::JsonColumnError::TooLong) => Err(SqlSurfaceError::payload_too_large(
            "jsonb literal exceeds the maximum JSON field length",
        )),
        Err(crate::json::JsonColumnError::Invalid) => Err(
            SqlSurfaceError::invalid_text_representation("invalid input syntax for type jsonb"),
        ),
    }
}

/// jsonb 関数（[`JsonFnKind`]。Issue #1599・TABLE-25）の束縛。引数の型規則はここで確定し、
/// 評価時に再判定しない。
///
/// - jsonb 位置: 型なし文字列リテラルは jsonb として解釈（不正は `22P02`、長さ超過は
///   `54000`）、裸の `NULL` は jsonb の NULL、jsonb 以外の型・`json` 列は `42883`。
/// - パス要素: text 式（裸の `NULL` 可）。非 text は `42883`。
/// - 「any」位置（`jsonb_build_*`・`to_jsonb`）: 型なし文字列リテラルは text、裸の `NULL` は
///   JSON の `null`。vector・`json` 列は `0A000`。`to_jsonb` だけは型なしリテラル・裸の
///   `NULL` を多相型が決まらないものとして `42804` にする。
fn bind_json_fn(
    name: &str,
    kind: JsonFnKind,
    args: &[Expr],
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    let arity_error = |expect: &str| {
        SqlSurfaceError::undefined_function(format!(
            "function {name} expects {expect}, got {}",
            args.len()
        ))
    };
    let mut bound_args = Vec::with_capacity(args.len());
    let result_ty = match kind {
        JsonFnKind::Typeof | JsonFnKind::ArrayLength => {
            let [first] = args else {
                return Err(arity_error("1 argument(s)"));
            };
            bound_args.push(bind_json_jsonb_arg(name, first, env, node_budget)?);
            if kind == JsonFnKind::Typeof {
                ExprType::Text
            } else {
                ExprType::Scalar
            }
        }
        JsonFnKind::ExtractPath | JsonFnKind::ExtractPathText => {
            let Some((first, rest)) = args.split_first().filter(|(_, r)| !r.is_empty()) else {
                return Err(arity_error("at least 2 arguments"));
            };
            bound_args.push(bind_json_jsonb_arg(name, first, env, node_budget)?);
            for a in rest {
                bound_args.push(bind_json_text_arg(name, a, env, node_budget)?);
            }
            if kind == JsonFnKind::ExtractPath {
                ExprType::Json
            } else {
                ExprType::Text
            }
        }
        JsonFnKind::BuildObject | JsonFnKind::BuildArray => {
            for a in args {
                bound_args.push(bind_json_any_arg(a, env, node_budget)?);
            }
            ExprType::Json
        }
        JsonFnKind::ToJsonb => {
            let [first] = args else {
                return Err(arity_error("1 argument(s)"));
            };
            if matches!(first, Expr::Null | Expr::String(_)) {
                return Err(SqlSurfaceError::datatype_mismatch(
                    "could not determine polymorphic type because input has type unknown",
                ));
            }
            bound_args.push(bind_json_any_arg(first, env, node_budget)?);
            ExprType::Json
        }
    };
    Ok((
        BoundExpr::JsonFn {
            f: kind,
            args: bound_args,
        },
        result_ty,
    ))
}

/// 1 ノードぶんを式ノード予算へ課金する（裸の `NULL`・文字列リテラルの引数用）。
fn charge_one_node(node_budget: &mut usize) -> Result<(), SqlSurfaceError> {
    *node_budget = node_budget
        .checked_sub(1)
        .ok_or_else(|| SqlSurfaceError::payload_too_large("expression is too large"))?;
    Ok(())
}

/// jsonb 位置の引数を束縛する（[`bind_json_fn`] 参照）。
pub(super) fn bind_json_jsonb_arg(
    name: &str,
    expr: &Expr,
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<BoundExpr, SqlSurfaceError> {
    bind_json_jsonb_operand(expr, env, node_budget, || {
        SqlSurfaceError::undefined_function(format!("function {name} requires a jsonb argument"))
    })
}

/// [`bind_json_jsonb_arg`] の本体。jsonb 以外の型のときの 42883 文言だけを呼び出し側
/// （関数形は `function … requires`、演算子形は `operator does not exist`）が決める。
pub(super) fn bind_json_jsonb_operand(
    expr: &Expr,
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
    type_mismatch: impl FnOnce() -> SqlSurfaceError,
) -> Result<BoundExpr, SqlSurfaceError> {
    match expr {
        Expr::Null => {
            charge_one_node(node_budget)?;
            Ok(BoundExpr::Null)
        }
        Expr::String(_) => bind_json_predicate_literal(expr, node_budget),
        _ => {
            let (bound, ty) = bind_json_predicate_operand(expr, env, node_budget)?;
            if ty != ExprType::Json {
                return Err(type_mismatch());
            }
            Ok(bound)
        }
    }
}

/// text 位置（パス要素）の引数を束縛する（[`bind_json_fn`] 参照）。
fn bind_json_text_arg(
    name: &str,
    expr: &Expr,
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<BoundExpr, SqlSurfaceError> {
    if matches!(expr, Expr::Null) {
        charge_one_node(node_budget)?;
        return Ok(BoundExpr::Null);
    }
    let (bound, ty) = bind_expr_in(expr, env, node_budget)?;
    if ty != ExprType::Text {
        return Err(SqlSurfaceError::undefined_function(format!(
            "function {name} requires text path arguments"
        )));
    }
    Ok(bound)
}

/// 「any」位置の引数を束縛する（[`bind_json_fn`] 参照）。
fn bind_json_any_arg(
    expr: &Expr,
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<BoundExpr, SqlSurfaceError> {
    if matches!(expr, Expr::Null) {
        charge_one_node(node_budget)?;
        return Ok(BoundExpr::Null);
    }
    if let Expr::Ident(name) = expr {
        let is_json_column = !env.params.contains_key(name.to_ascii_lowercase().as_str())
            && env.schema.is_some_and(|sc| {
                sc.columns
                    .iter()
                    .any(|c| &c.name == name && matches!(c.ty, ColumnType::Json))
            });
        if is_json_column {
            return Err(SqlSurfaceError::FeatureNotSupported {
                detail: "a json column cannot be converted to jsonb here; use a jsonb column"
                    .to_string(),
            });
        }
    }
    let (bound, ty) = bind_expr_any(expr, env, node_budget)?;
    if ty == ExprType::Vector {
        return Err(SqlSurfaceError::FeatureNotSupported {
            detail: "a vector value cannot be converted to jsonb".to_string(),
        });
    }
    // json 型の式全般（演算子結果・`json_*` 結果を含む）は評価時に内部エラーになるため、
    // 束縛時にクライアント向けの `0A000` で拒否する。
    if ty == ExprType::JsonText {
        return Err(SqlSurfaceError::FeatureNotSupported {
            detail: "a json value cannot be converted to jsonb here; use a jsonb value".to_string(),
        });
    }
    Ok(bound)
}
/// 型なし文字列リテラルを `oid` として束縛する（束縛時に `parse_oid_text` を通し、形式不正・範囲外を早期に報告する）。
fn bind_oid_text_literal(s: &str) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    use crate::sql::cast_value::{apply_cast, CastDst, CastFn, CastSrc};
    if s.len() > crate::row_codec::MAX_TEXT_FIELD_LEN as usize {
        return Err(SqlSurfaceError::payload_too_large(
            "string literal exceeds the maximum TEXT field length",
        ));
    }
    let f = CastFn {
        from: CastSrc::Text,
        to: CastDst::Oid,
    };
    apply_cast(f, ExprValue::Text(Cow::Borrowed(s)))?;
    Ok((
        crate::sql::cast::cast_node(f, BoundExpr::Text(s.to_string())),
        ExprType::Oid,
    ))
}

/// `oid` と OID 別名型の式型か（比較は `oid` へ落として行う）。
fn is_oid_like(ty: ExprType) -> bool {
    matches!(ty, ExprType::Oid | ExprType::Reg(_))
}

/// 型なし文字列リテラルを OID 別名型として束縛する（文のスコープで解決し、不在・構文不正を早期に報告する）。
fn bind_reg_text_literal(
    kind: crate::oid_value::RegKind,
    s: &str,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    use crate::sql::cast_value::{apply_cast, CastDst, CastFn, CastSrc};
    crate::sql::reg_resolve::require_scope()?;
    if s.len() > crate::row_codec::MAX_TEXT_FIELD_LEN as usize {
        return Err(SqlSurfaceError::payload_too_large(
            "string literal exceeds the maximum TEXT field length",
        ));
    }
    let f = CastFn {
        from: CastSrc::Text,
        to: CastDst::Reg(kind),
    };
    apply_cast(f, ExprValue::Text(Cow::Borrowed(s)))?;
    Ok((
        crate::sql::cast::cast_node(f, BoundExpr::Text(s.to_string())),
        ExprType::Reg(kind),
    ))
}

/// `oid` との比較の相手を `oid` へ暗黙に変換する（PostgreSQL 17 は `int2`・`int4`・`int8` と
/// 型なし文字列リテラルだけを暗黙変換する）。他の型は演算子が無い（`42883`）。
fn coerce_to_oid(
    expr: &Expr,
    bound: BoundExpr,
    ty: ExprType,
    env: &BindEnv<'_>,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    use crate::sql::cast_value::{CastDst, CastFn, CastSrc};
    match ty {
        ExprType::Oid => Ok((bound, ty)),
        ExprType::Reg(k) => {
            crate::sql::reg_resolve::require_scope()?;
            let f = CastFn {
                from: CastSrc::Reg(k),
                to: CastDst::Oid,
            };
            Ok((crate::sql::cast::cast_node(f, bound), ExprType::Oid))
        }
        ExprType::Scalar => {
            let from = match numeric_kind(expr, &bound, env) {
                Some(NumericKind::Int2 | NumericKind::Int4) => CastSrc::Int4,
                Some(NumericKind::Int8) => CastSrc::Int8,
                _ => return Err(oid_operator_missing()),
            };
            let f = CastFn {
                from,
                to: CastDst::Oid,
            };
            Ok((crate::sql::cast::cast_node(f, bound), ExprType::Oid))
        }
        _ => Err(oid_operator_missing()),
    }
}

fn oid_operator_missing() -> SqlSurfaceError {
    SqlSurfaceError::undefined_function(
        "operator does not exist: the operand types do not match an oid operator",
    )
}

/// `oid` を含む二項演算の束縛。比較は `oid` どうしだけ（`OidCompare`）、算術は演算子が無い（`42883`）。
fn bind_oid_binary(
    op: BinOp,
    l: BoundExpr,
    lt: ExprType,
    r: BoundExpr,
    rt: ExprType,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    use crate::sql::cast_value::{CastDst, CastFn, CastSrc};
    if let (ExprType::Reg(a), ExprType::Reg(b)) = (lt, rt) {
        if a != b {
            return Err(oid_operator_missing());
        }
    }
    // OID 別名型は `oid` へ落として比較する（`oid` との比較・同種どうしの比較）。
    let to_oid = |bound: BoundExpr, ty: ExprType| match ty {
        ExprType::Reg(k) => crate::sql::cast::cast_node(
            CastFn {
                from: CastSrc::Reg(k),
                to: CastDst::Oid,
            },
            bound,
        ),
        _ => bound,
    };
    let (l, lt) = (
        to_oid(l, lt),
        if is_oid_like(lt) { ExprType::Oid } else { lt },
    );
    let (r, rt) = (
        to_oid(r, rt),
        if is_oid_like(rt) { ExprType::Oid } else { rt },
    );
    let is_comparison = matches!(
        op,
        BinOp::Gt | BinOp::Lt | BinOp::Ge | BinOp::Le | BinOp::Eq
    );
    if is_comparison && lt == ExprType::Oid && rt == ExprType::Oid {
        return Ok((
            BoundExpr::Builtin {
                f: BuiltinFn::OidCompare(op),
                args: vec![l, r],
            },
            ExprType::Bool,
        ));
    }
    Err(oid_operator_missing())
}

fn bind_binary(
    op: BinOp,
    l: BoundExpr,
    lt: ExprType,
    r: BoundExpr,
    rt: ExprType,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    // numeric 式（CAST の結果。Issue #1591）は比較・算術の演算子を持たない。型の取り違え
    // （42804）ではなく、未対応であることを `0A000` で fail-closed に示す。
    if is_oid_like(lt) || is_oid_like(rt) {
        return bind_oid_binary(op, l, lt, r, rt);
    }
    if is_cast_only_type(lt) || is_cast_only_type(rt) {
        return Err(cast_only_unsupported(if is_cast_only_type(lt) {
            lt
        } else {
            rt
        }));
    }
    let mk = |op, l, r| BoundExpr::Binary {
        op,
        lhs: Box::new(l),
        rhs: Box::new(r),
    };
    match op {
        BinOp::Add | BinOp::Sub => match (lt, rt) {
            (ExprType::Scalar, ExprType::Scalar) => Ok((mk(op, l, r), ExprType::Scalar)),
            // `DATE + n`／`DATE - n`（対象ビヘイビア: SQL-26。Issue #920）。
            // `n` は日数。`n - DATE`（`Sub` の左右反転）は PostgreSQL でも
            // 未定義のため受理しない。
            (ExprType::Date, ExprType::Scalar) => Ok((mk(op, l, r), ExprType::Date)),
            // `n + DATE`（`Add` のみ左右対称に受理。`n - DATE` は意味が
            // 定まらないため `Sub` では受理しない）。
            (ExprType::Scalar, ExprType::Date) if op == BinOp::Add => {
                Ok((mk(op, l, r), ExprType::Date))
            }
            // `DATE - DATE` は日数差（`Scalar`）を返す。`DATE + DATE` は
            // PostgreSQL でも未定義のため `Add` では受理しない。
            (ExprType::Date, ExprType::Date) if op == BinOp::Sub => {
                Ok((mk(op, l, r), ExprType::Scalar))
            }
            // 日付時刻と INTERVAL の算術（Issue #1581・TABLE-34。PostgreSQL 17 準拠）。
            // `DATE ± INTERVAL` は深夜 0 時の `TIMESTAMP` へ昇格して `TIMESTAMP` を返す。
            (ExprType::Timestamp, ExprType::Interval) => {
                Ok((mk(op, l, r), ExprType::Timestamp))
            }
            (ExprType::Interval, ExprType::Timestamp) if op == BinOp::Add => {
                Ok((mk(op, l, r), ExprType::Timestamp))
            }
            (ExprType::Date, ExprType::Interval) => {
                Ok((mk(op, wrap_date_to_timestamp(l), r), ExprType::Timestamp))
            }
            (ExprType::Interval, ExprType::Date) if op == BinOp::Add => {
                Ok((mk(op, l, wrap_date_to_timestamp(r)), ExprType::Timestamp))
            }
            // `TIMESTAMPTZ ± INTERVAL` は月・日をセッション TZ の壁時計で加算するため、
            // セッション TZ に依存する（CHECK 制約では `0A000`）。
            (ExprType::TimestampTz, ExprType::Interval) => {
                reject_session_tz_in_check()?;
                Ok((mk(op, l, r), ExprType::TimestampTz))
            }
            (ExprType::Interval, ExprType::TimestampTz) if op == BinOp::Add => {
                reject_session_tz_in_check()?;
                Ok((mk(op, l, r), ExprType::TimestampTz))
            }
            (ExprType::Interval, ExprType::Interval) => Ok((mk(op, l, r), ExprType::Interval)),
            // 時点どうしの差は INTERVAL（`TIMESTAMPTZ` 同士は UTC の差で TZ 非依存）。
            (ExprType::Timestamp, ExprType::Timestamp) if op == BinOp::Sub => {
                Ok((mk(op, l, r), ExprType::Interval))
            }
            (ExprType::TimestampTz, ExprType::TimestampTz) if op == BinOp::Sub => {
                Ok((mk(op, l, r), ExprType::Interval))
            }
            (ExprType::Date, ExprType::Timestamp) if op == BinOp::Sub => Ok((
                mk(op, wrap_date_to_timestamp(l), r),
                ExprType::Interval,
            )),
            (ExprType::Timestamp, ExprType::Date) if op == BinOp::Sub => Ok((
                mk(op, l, wrap_date_to_timestamp(r)),
                ExprType::Interval,
            )),
            (ExprType::TimestampTz, ExprType::Timestamp) if op == BinOp::Sub => {
                reject_session_tz_in_check()?;
                Ok((mk(op, l, tstz_from_timestamp(r)), ExprType::Interval))
            }
            (ExprType::Timestamp, ExprType::TimestampTz) if op == BinOp::Sub => {
                reject_session_tz_in_check()?;
                Ok((mk(op, tstz_from_timestamp(l), r), ExprType::Interval))
            }
            (ExprType::TimestampTz, ExprType::Date) if op == BinOp::Sub => {
                reject_session_tz_in_check()?;
                Ok((mk(op, l, tstz_from_date(r)), ExprType::Interval))
            }
            (ExprType::Date, ExprType::TimestampTz) if op == BinOp::Sub => {
                reject_session_tz_in_check()?;
                Ok((mk(op, tstz_from_date(l), r), ExprType::Interval))
            }
            (ExprType::Text, _) | (_, ExprType::Text) => Err(text_arithmetic_error()),
            // INTERVAL が絡む上記以外の組（`INTERVAL - TIMESTAMP`・`INTERVAL + 1`・`TIME ± INTERVAL`
            // など）は PostgreSQL の `operator does not exist` と同じ `42883`。
            (ExprType::Interval, _) | (_, ExprType::Interval) => Err(interval_operator_error()),
            _ => Err(SqlSurfaceError::datatype_mismatch(
                "'+'/'-' require both operands to be scalar, or a DATE combined with a day-count scalar",
            )),
        },
        BinOp::Mul => match (lt, rt) {
            (ExprType::Scalar, ExprType::Scalar) => Ok((mk(op, l, r), ExprType::Scalar)),
            (ExprType::Vector, ExprType::Scalar) | (ExprType::Scalar, ExprType::Vector) => {
                Ok((mk(op, l, r), ExprType::Vector))
            }
            // `INTERVAL * 数値`・`数値 * INTERVAL`（Issue #1581）。
            (ExprType::Interval, ExprType::Scalar) | (ExprType::Scalar, ExprType::Interval) => {
                Ok((mk(op, l, r), ExprType::Interval))
            }
            (ExprType::Text, _) | (_, ExprType::Text) => Err(text_arithmetic_error()),
            (ExprType::Interval, _) | (_, ExprType::Interval) => Err(interval_operator_error()),
            _ => Err(SqlSurfaceError::datatype_mismatch(
                "'*' requires scalar operands, or one vector and one scalar operand",
            )),
        },
        BinOp::Div => match (lt, rt) {
            (ExprType::Scalar, ExprType::Scalar) => Ok((mk(op, l, r), ExprType::Scalar)),
            (ExprType::Vector, ExprType::Scalar) => Ok((mk(op, l, r), ExprType::Vector)),
            // `INTERVAL / 数値`（Issue #1581。0 除算は評価時に `22012`）。
            (ExprType::Interval, ExprType::Scalar) => Ok((mk(op, l, r), ExprType::Interval)),
            (ExprType::Text, _) | (_, ExprType::Text) => Err(text_arithmetic_error()),
            (ExprType::Interval, _) | (_, ExprType::Interval) => Err(interval_operator_error()),
            _ => Err(SqlSurfaceError::datatype_mismatch(
                "'/' requires scalar operands, or a vector divided by a scalar",
            )),
        },
        // 剰余（Issue #3273・SQL-42 ポインタ）。PostgreSQL の `%` は整数・numeric だけで、
        // Scalar 以外の組は `operator does not exist`（42883）。値・列名は含めない固定文言。
        BinOp::Rem => match (lt, rt) {
            (ExprType::Scalar, ExprType::Scalar) => Ok((mk(op, l, r), ExprType::Scalar)),
            (ExprType::Text, _) | (_, ExprType::Text) => Err(text_arithmetic_error()),
            (ExprType::Interval, _) | (_, ExprType::Interval) => Err(interval_operator_error()),
            _ => Err(rem_operator_error()),
        },
        BinOp::Gt | BinOp::Lt | BinOp::Ge | BinOp::Le | BinOp::Eq => match (lt, rt) {
            (ExprType::Scalar, ExprType::Scalar) => Ok((mk(op, l, r), ExprType::Bool)),
            // Issue #919・SQL-26: TEXT 同士の比較（バイト順＝UTF-8 コードポイント順。
            // PostgreSQL の `"C"` 照合相当）。TEXT と Scalar の混在は許可しない。
            (ExprType::Text, ExprType::Text) => Ok((mk(op, l, r), ExprType::Bool)),
            // 対象ビヘイビア: SQL-26（Issue #920）。`DATE`／`TIMESTAMP` 同士の
            // 比較は内部表現（日数／マイクロ秒）の全順序で行う。
            (ExprType::Date, ExprType::Date) | (ExprType::Timestamp, ExprType::Timestamp) => {
                Ok((mk(op, l, r), ExprType::Bool))
            }
            // `TIME` 同士の比較（0 時起点のマイクロ秒の全順序。Issue #1570）。PostgreSQL に
            // `TIME`⋈`TIMESTAMP`／`DATE` の暗黙変換は無いため、混在は下の腕で `42883`。
            (ExprType::Time, ExprType::Time) => Ok((mk(op, l, r), ExprType::Bool)),
            // `TIMESTAMPTZ` 同士は UTC の時点で比較する（Issue #1576）。TIMESTAMP・DATE との混在は
            // 後者をセッション TZ で `TIMESTAMPTZ` へ変換してから比較する（PG の暗黙の変換。
            // 評価時のセッション TZ を使うため束縛には TZ を焼き込まない）。
            (ExprType::TimestampTz, ExprType::TimestampTz) => Ok((mk(op, l, r), ExprType::Bool)),
            (ExprType::TimestampTz, ExprType::Timestamp) => {
                reject_session_tz_in_check()?;
                Ok((mk(op, l, tstz_from_timestamp(r)), ExprType::Bool))
            }
            (ExprType::Timestamp, ExprType::TimestampTz) => {
                reject_session_tz_in_check()?;
                Ok((mk(op, tstz_from_timestamp(l), r), ExprType::Bool))
            }
            (ExprType::TimestampTz, ExprType::Date) => {
                reject_session_tz_in_check()?;
                Ok((mk(op, l, tstz_from_date(r)), ExprType::Bool))
            }
            (ExprType::Date, ExprType::TimestampTz) => {
                reject_session_tz_in_check()?;
                Ok((mk(op, tstz_from_date(l), r), ExprType::Bool))
            }
            // `DATE` ⋈ `TIMESTAMP` は `DATE` 側を深夜 0 時の `TIMESTAMP` へ
            // 暗黙昇格してから比較する（PostgreSQL 互換。§2-3）。
            (ExprType::Date, ExprType::Timestamp) => {
                Ok((mk(op, wrap_date_to_timestamp(l), r), ExprType::Bool))
            }
            (ExprType::Timestamp, ExprType::Date) => {
                Ok((mk(op, l, wrap_date_to_timestamp(r)), ExprType::Bool))
            }
            // Issue #1597・TABLE-25: jsonb 同士の比較（PostgreSQL の jsonb btree 順序。
            // `json::jsonb_sort_key` が唯一の順序定義）。
            (ExprType::Json, ExprType::Json) => Ok((mk(op, l, r), ExprType::Bool)),
            // Issue #1408・SQL-24・ERR-2: 比較演算子が存在しない型の組（PostgreSQL の
            // `operator does not exist`）は `42883`。
            _ => Err(SqlSurfaceError::undefined_function(
                "operator does not exist: comparison operands must be both scalar, both text, both date/timestamp/timestamptz, both time, or both jsonb",
            )),
        },
    }
}

/// TEXT を算術オペランドに取ったときのエラー（Issue #1539・SQL-42。PostgreSQL の
/// `operator does not exist` 相当で `42883`。値・列名は含めない固定文言）。
fn text_arithmetic_error() -> SqlSurfaceError {
    SqlSurfaceError::undefined_function("operator does not exist: arithmetic on text operand")
}

/// `%` の被演算子が numeric になる数値リテラルか（小数・指数表記・int8 を超える整数。Issue #3559）。
fn rem_decimal_literal(expr: &Expr) -> bool {
    matches!(expr, Expr::Number(raw) if classify_integer_literal(raw).is_none())
}

/// 小数リテラルを含む `%` の被演算子を numeric レーンへ載せる。リテラルは正確な `Decimal`、
/// 非リテラルは整数と証明できるものだけを通す（float 等は PG 同様 `42883`）。
/// 表現できないリテラル（38 桁・scale 超過）は近似せず `0A000`。
fn rem_numeric_operand(
    expr: &Expr,
    bound: BoundExpr,
    env: &BindEnv<'_>,
) -> Result<BoundExpr, SqlSurfaceError> {
    if let Expr::Number(raw) = expr {
        if classify_integer_literal(raw).is_none() {
            return crate::numeric::parse_literal_exact(raw)
                .map(BoundExpr::Numeric)
                .map_err(|_| SqlSurfaceError::FeatureNotSupported {
                    detail: "remainder with a non-integer literal requires a numeric operand"
                        .to_string(),
                });
        }
    }
    if rem_integer_operand(expr, &bound, env) {
        Ok(rem_harden_operand(Some(expr), bound, env))
    } else {
        Err(rem_operator_error())
    }
}

/// 束縛結果が numeric の剰余（`NumericArith(Rem)`）になる `%` の構文か。小数リテラル由来に限らず、
/// 集計式項目の numeric_mode（`sum(a) % sum(b)`）が作る numeric の剰余も一致する。いずれも
/// 比較は正確な numeric 比較（`NumericCompare`）で、結果は変わらない。
fn is_decimal_literal_rem(expr: &Expr, bound: &BoundExpr) -> bool {
    matches!(
        (expr, bound),
        (
            Expr::Binary { op: BinOp::Rem, .. },
            BoundExpr::Builtin {
                f: BuiltinFn::NumericArith(BinOp::Rem),
                ..
            }
        )
    )
}

/// `%` の未対応の被演算子型の組（VECTOR・DATE・BOOL 等）のエラー。PostgreSQL の
/// `operator does not exist` と同じ `42883`。値・列名は含めない固定文言（Issue #3273）。
fn rem_operator_error() -> SqlSurfaceError {
    SqlSurfaceError::undefined_function("operator does not exist: unsupported operand types for %")
}

/// `%` の f64 レーンの被演算子が整数値と証明できるか（Issue #3273）。束縛済みの数値種別
/// （[`projection_kind`]。CASE／COALESCE／NULLIF の分岐型を透過する）が整数なら真。それ以外は
/// 構文で、整数リテラル・整数列・疑似列 `id`・整数型への CAST と、それらの `+ - * %` だけを真とする
/// （`/` は f64 の真の除算になりうるため含めない）。float8・小数リテラル・不明な型は偽（fail-closed）。
fn rem_integer_operand(expr: &Expr, bound: &BoundExpr, env: &BindEnv<'_>) -> bool {
    // 整数モードの束縛でも投影の分類を使う（`%` の受理範囲を `INSERT` の値などで広げない）。
    if matches!(
        projection_kind(expr, bound, env.schema),
        ProjKind::Num(NumericKind::Int2 | NumericKind::Int4 | NumericKind::Int8)
    ) {
        return true;
    }
    rem_integer_syntax(expr, env)
}

/// `%` の被演算子に含まれる `+ - * / %` の [`BoundExpr::Binary`] を、整数の checked 演算
/// （[`BuiltinFn::TypedArith`] の `Int8`。各演算の結果が 2^53 を超えれば `22003`）へ再帰的に
/// 置き換える（Issue #3273）。f64 レーンでは `((b*b+1)-(b*b)) % 2` のように、最終値だけを見ても
/// 中間の丸めを検出できないため、各中間演算で精度を保証する。葉（列・リテラル・CAST 等）は不変。
fn rem_harden_operand(expr: Option<&Expr>, e: BoundExpr, env: &BindEnv<'_>) -> BoundExpr {
    match e {
        BoundExpr::Binary {
            op: op @ (BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem),
            lhs,
            rhs,
        } => {
            let (le, re) = match expr {
                Some(Expr::Binary { lhs: a, rhs: b, .. }) => (Some(&**a), Some(&**b)),
                _ => (None, None),
            };
            BoundExpr::Builtin {
                f: BuiltinFn::TypedArith(op, NumericKind::Int8),
                args: vec![
                    rem_harden_operand(le, *lhs, env),
                    rem_harden_operand(re, *rhs, env),
                ],
            }
        }
        // 整数型への CAST の内部の整数算術も f64 の丸めを持ち込むため再帰的に硬化する。
        // 内側が整数と証明できない CAST（float8 から整数への丸め等）は CAST 自身の意味論に任せる。
        BoundExpr::Builtin {
            f: f @ BuiltinFn::Cast(_),
            mut args,
        } => {
            if let (Some(Expr::Cast { expr: inner, .. }), 1) = (expr, args.len()) {
                if rem_integer_syntax(inner, env) {
                    let a = args.remove(0);
                    args.push(rem_harden_operand(Some(inner), a, env));
                }
            }
            BoundExpr::Builtin { f, args }
        }
        // CASE／COALESCE／NULLIF／abs の内部も同様に硬化する（整数と証明できる枝・引数だけ。
        // 丸めを持つ中間 f64 が最終値だけ小さくなって誤一致するのを防ぐ。CASE の条件部は値に
        // ならないため対象外）。構文木と束縛木の形が対応しない場合は硬化せず `Cast` と同じ扱い。
        BoundExpr::Case { whens, else_result } => {
            let (ws, els) = match expr {
                Some(Expr::Case {
                    whens: ws,
                    else_result: els,
                    ..
                }) if ws.len() == whens.len() => (Some(ws), els.as_deref()),
                _ => (None, None),
            };
            let whens = whens
                .into_iter()
                .enumerate()
                .map(|(i, (c, r))| {
                    let r = rem_harden_checked(ws.map(|w| &w[i].1), r, env);
                    (c, r)
                })
                .collect();
            let else_result = Box::new(rem_harden_checked(els, *else_result, env));
            BoundExpr::Case { whens, else_result }
        }
        BoundExpr::Coalesce(args) => {
            let src = match expr {
                Some(Expr::Coalesce(a)) if a.len() == args.len() => Some(a),
                _ => None,
            };
            BoundExpr::Coalesce(
                args.into_iter()
                    .enumerate()
                    .map(|(i, a)| rem_harden_checked(src.map(|s| &s[i]), a, env))
                    .collect(),
            )
        }
        BoundExpr::NullIf { lhs, rhs } => {
            let (le, re) = match expr {
                Some(Expr::NullIf(a, b)) => (Some(&**a), Some(&**b)),
                _ => (None, None),
            };
            BoundExpr::NullIf {
                lhs: Box::new(rem_harden_checked(le, *lhs, env)),
                rhs: Box::new(rem_harden_checked(re, *rhs, env)),
            }
        }
        BoundExpr::Builtin {
            f: BuiltinFn::Abs,
            mut args,
        } => {
            if let (Some(Expr::Call { args: src, .. }), 1) = (expr, args.len()) {
                if src.len() == 1 {
                    let a = args.remove(0);
                    args.push(rem_harden_checked(src.first(), a, env));
                }
            }
            BoundExpr::Builtin {
                f: BuiltinFn::Abs,
                args,
            }
        }
        // GREATEST／LEAST の各引数も同様に硬化する（整数と証明できる引数だけ。構文木と束縛木の
        // 引数個数が対応しない場合は硬化せず、そのまま返す）。
        BoundExpr::MinMax { op, args } => {
            let src = match expr {
                Some(Expr::Call { args: a, .. }) if a.len() == args.len() => Some(a),
                _ => None,
            };
            BoundExpr::MinMax {
                op,
                args: args
                    .into_iter()
                    .enumerate()
                    .map(|(i, a)| rem_harden_checked(src.and_then(|s| s.get(i)), a, env))
                    .collect(),
            }
        }
        other => other,
    }
}

/// ラッパー内部の枝・引数用: 整数と証明できる場合だけ [`rem_harden_operand`] を適用する。
fn rem_harden_checked(expr: Option<&Expr>, e: BoundExpr, env: &BindEnv<'_>) -> BoundExpr {
    match expr {
        Some(x) if rem_integer_operand(x, &e, env) => rem_harden_operand(Some(x), e, env),
        _ => e,
    }
}

fn rem_integer_syntax(expr: &Expr, env: &BindEnv<'_>) -> bool {
    use crate::sql::cast::CastType;
    match expr {
        Expr::Number(raw) => classify_exact_int_literal(raw).is_some(),
        Expr::Ident(name) => {
            // UDF 引数は宣言型（`param_decl`）が整数型のときだけ整数と証明する。型なし引数は
            // 偽（fail-closed）。型付き引数は呼び出し時に宣言型へ代入変換済みで整数値になる。
            let lower = name.to_ascii_lowercase();
            if env.params.contains_key(lower.as_str()) {
                return matches!(
                    env.param_decl.get(lower.as_str()),
                    Some(CastType::Int2 | CastType::Int4 | CastType::Int8)
                );
            }
            match env
                .schema
                .and_then(|s| s.columns.iter().find(|c| &c.name == name))
            {
                Some(c) => matches!(
                    c.ty,
                    ColumnType::SmallInt | ColumnType::Integer | ColumnType::BigInt
                ),
                None => name.eq_ignore_ascii_case("id"),
            }
        }
        Expr::Cast { ty, .. } => matches!(ty, CastType::Int2 | CastType::Int4 | CastType::Int8),
        Expr::Binary {
            op: BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Rem,
            lhs,
            rhs,
        } => rem_integer_syntax(lhs, env) && rem_integer_syntax(rhs, env),
        _ => false,
    }
}

/// INTERVAL を含む未対応の算術の組のエラー（PostgreSQL の `operator does not exist` 相当で
/// `42883`。値・列名は含めない固定文言。Issue #1581）。
fn interval_operator_error() -> SqlSurfaceError {
    SqlSurfaceError::undefined_function(
        "operator does not exist: unsupported operand types for INTERVAL arithmetic",
    )
}

/// `DATE` 値を深夜 0 時の `TIMESTAMP` へ暗黙昇格する（`BuiltinFn::DateToTimestamp`
/// で包む）。`bind_binary`（`DATE`／`TIMESTAMP` 比較）・`bind_call`
/// （`date_part`／`date_trunc` の `DATE` 引数）が共有する（§2-4）。
fn wrap_date_to_timestamp(e: BoundExpr) -> BoundExpr {
    BoundExpr::Builtin {
        f: BuiltinFn::DateToTimestamp,
        args: vec![e],
    }
}

/// `current_schema`／`current_schemas`（TABLE-27 (7)・Issue #1718）の名前か（小文字化済みの名前）。
pub(crate) fn is_schema_fn_name(lower: &str) -> bool {
    matches!(lower, "current_schema" | "current_schemas")
}

/// `current_schema` 系の固定拒否文言（スコープの無い文脈。入力を反射しない）。
pub(crate) fn schema_fn_unsupported() -> SqlSurfaceError {
    SqlSurfaceError::FeatureNotSupported {
        detail: "current_schema() is not supported in this context".to_string(),
    }
}

/// `current_schemas` の引数（真偽の定数）を束縛時に評価する。`Ok(None)` は `NULL`（strict で
/// 結果も `NULL`）。真偽以外の型は `42883`、定数でない式は `0A000`（固定文言）。
fn schema_fn_bool_arg(arg: &Expr) -> Result<Option<bool>, SqlSurfaceError> {
    let no_such = || SqlSurfaceError::undefined_function("function current_schemas does not exist");
    let parse = |s: &str| match s.to_ascii_lowercase().as_str() {
        "true" | "t" => Some(true),
        "false" | "f" => Some(false),
        _ => None,
    };
    match arg {
        Expr::Null => Ok(None),
        // 裸の真偽語・`NULL`（拡張クエリの `$n` を含む）は構文段が `Cast`／`Null` へ直す。
        // ここへ残る `Ident` は列参照なので、名前を真偽値として読まない（`t`・`f` という列を含む）。
        Expr::Ident(_) => Err(schema_fn_unsupported()),
        Expr::Cast {
            expr,
            ty: crate::sql::cast::CastType::Bool,
        } => match &**expr {
            Expr::String(s) => parse(s).map(Some).ok_or_else(no_such),
            Expr::Null => Ok(None),
            _ => Err(schema_fn_unsupported()),
        },
        Expr::Number(_) | Expr::String(_) => Err(no_such()),
        _ => Err(schema_fn_unsupported()),
    }
}

/// `expr` が、引数が定数でない `current_schemas` の呼び出しか。列参照を行の値のリテラルへ置き換える
/// 経路（採番項目）が、置き換え前の式を束縛と同じ基準で調べる。引数の個数の違反と型の違う定数
/// （`42883`）は束縛（採番前の事前検証）に任せる。
pub(crate) fn is_non_constant_schema_fn_call(expr: &Expr) -> bool {
    matches!(expr, Expr::Call { name, args }
    if name.eq_ignore_ascii_case("current_schemas")
        && matches!(
            args.as_slice(),
            [arg] if matches!(
                schema_fn_bool_arg(arg),
                Err(SqlSurfaceError::FeatureNotSupported { .. })
            )
        ))
}

/// `current_schema()`／`current_schemas(bool)` を束縛時に確定した定数へ解決する。値は
/// [`crate::sql::search_path::SchemaFnScope`]（読み取り文と書き込み文の入口が張る）から読み、スコープが無い文脈は `0A000` で拒否する（fail-closed）。Describe 用の
/// `TypesOnly` は型だけを公告する（値は実行されない）。
fn bind_schema_fn(
    lower_name: &str,
    args: &[Expr],
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    use crate::sql::search_path::{current_schema_fn_mode, SchemaFnMode};
    let is_one = lower_name == "current_schemas";
    if args.len() != usize::from(is_one) {
        return Err(SqlSurfaceError::undefined_function(format!(
            "function {lower_name} expects {} argument(s), got {}",
            usize::from(is_one),
            args.len()
        )));
    }
    let mode = current_schema_fn_mode().ok_or_else(schema_fn_unsupported)?;
    if let SchemaFnMode::Unresolved(miss) = &mode {
        miss.set(crate::sql::search_path::SessionCalls {
            schema: true,
            identity: false,
        });
        return Err(schema_fn_unsupported());
    }
    if !is_one {
        return Ok(match mode {
            SchemaFnMode::Unresolved(_) => return Err(schema_fn_unsupported()),
            SchemaFnMode::TypesOnly => (BoundExpr::Text(String::new()), ExprType::Text),
            SchemaFnMode::Values(v) => match v.current() {
                Some(n) => (BoundExpr::Text(n.to_string()), ExprType::Text),
                None => (BoundExpr::Null, ExprType::Text),
            },
        });
    }
    let include_implicit = match args.first() {
        Some(a) => schema_fn_bool_arg(a)?,
        None => None,
    };
    let items = match (mode, include_implicit) {
        (_, None) => return Ok((BoundExpr::Null, ExprType::Array)),
        (SchemaFnMode::Unresolved(_), Some(_)) => return Err(schema_fn_unsupported()),
        (SchemaFnMode::TypesOnly, Some(_)) => Vec::new(),
        (SchemaFnMode::Values(v), Some(b)) => {
            v.schemas(b).into_iter().map(BoundExpr::Text).collect()
        }
    };
    Ok((
        BoundExpr::ArrayConstructor {
            elem: crate::catalog::ArrayElemType::Text,
            items,
        },
        ExprType::Array,
    ))
}

/// 整数モード（[`BindEnv::exact_int`]）の内部専用の型付き値（`$typed:<型> <数値>`）の束縛
/// （Issue #2881）。整数型は桁のみの値を型の範囲（int8 は葉の上限 2^63）で検査して丸めず束縛し、
/// 浮動小数型は値が定義上 f64 のため 2^53 の検査を通さず有限性だけを検査して束縛する。
/// 形が合わないときは `None`（従来の `CAST` 経由の束縛へ）。
fn bind_exact_typed_value(
    name: &str,
    raw: &str,
    node_budget: &mut usize,
) -> Result<Option<(BoundExpr, ExprType)>, SqlSurfaceError> {
    use crate::sql::cast::CastType;
    let Some(ty) = typed_value_cast_type(name) else {
        return Ok(None);
    };
    let out_of_range = || SqlSurfaceError::numeric_out_of_range("value out of range for its type");
    let bound = match ty {
        CastType::Int2 | CastType::Int4 | CastType::Int8 => {
            // 負値は構文段が `-` を数値の前置として畳む（`-<数値>`）。
            let (negative, digits) = match raw.strip_prefix('-') {
                Some(rest) => (true, rest),
                None => (false, raw),
            };
            let Some((mag, _)) = classify_exact_int_literal(digits) else {
                return Ok(None);
            };
            let max: i128 = match ty {
                CastType::Int2 => i128::from(i16::MAX),
                CastType::Int4 => i128::from(i32::MAX),
                _ => i128::from(i64::MAX),
            };
            if mag > if negative { max + 1 } else { max } {
                return Err(out_of_range());
            }
            exact_int_bound(if negative { -mag } else { mag })?
        }
        CastType::Float4 | CastType::Float8 => {
            let v: f64 = raw.parse().map_err(|_| SqlSurfaceError::Internal {
                detail: "malformed internal typed value".to_string(),
            })?;
            let v = if matches!(ty, CastType::Float4) {
                f64::from(v as f32)
            } else {
                v
            };
            if !v.is_finite() {
                return Err(out_of_range());
            }
            BoundExpr::Number(v)
        }
        _ => return Ok(None),
    };
    *node_budget = node_budget
        .checked_sub(1)
        .ok_or_else(|| SqlSurfaceError::payload_too_large("expression is too large"))?;
    Ok(Some((bound, ExprType::Scalar)))
}

/// rem スコープの numeric を引数に取る `abs`・`round`・`trunc`・`floor`・`ceil`・`mod` を正確な
/// numeric 関数へ束縛する。対象外の関数名・個数は `None`（従来の束縛へ進み、numeric 引数は
/// cast-only の `0A000` で拒否される。f64 へは落とさない）。
fn bind_numeric_fn(
    lower_name: &str,
    args: &[Expr],
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<Option<(BoundExpr, ExprType)>, SqlSurfaceError> {
    let kind = match (lower_name, args.len()) {
        ("abs", 1) => Some(NumericFnKind::Abs),
        ("floor", 1) => Some(NumericFnKind::Floor),
        ("ceil" | "ceiling", 1) => Some(NumericFnKind::Ceil),
        ("round", 1) => Some(NumericFnKind::Round1),
        ("round", 2) => Some(NumericFnKind::Round2),
        ("trunc", 1) => Some(NumericFnKind::Trunc1),
        ("trunc", 2) => Some(NumericFnKind::Trunc2),
        ("mod", 2) => None,
        _ => return Ok(None),
    };
    let prev = std::mem::replace(&mut env.numeric_arith, true);
    // 試行束縛の課金は戻さない。非 numeric 引数は通常経路で再束縛されるため二重に課金され、
    // 入れ子の深さに対する指数的な束縛量が `node_budget` で頭打ちになる（DoS 防止）。
    let r = bind_numeric_fn_args(lower_name, kind, args, env, node_budget);
    env.numeric_arith = prev;
    r
}

fn bind_numeric_fn_args(
    lower_name: &str,
    kind: Option<NumericFnKind>,
    args: &[Expr],
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<Option<(BoundExpr, ExprType)>, SqlSurfaceError> {
    let mut typed = Vec::with_capacity(args.len());
    let mut has_numeric = false;
    for (i, a) in args.iter().enumerate() {
        let is_digits = kind.is_some() && i == 1;
        let (b, t) = if is_digits {
            bind_expr_any(a, env, node_budget)?
        } else {
            bind_expr_any_exact_literal(a, env, node_budget)?
        };
        has_numeric |= !is_digits && t == ExprType::Numeric;
        typed.push((b, t));
    }
    // 束縛後の型に numeric が無ければ通常の組み込み関数の束縛へ戻す。
    if !has_numeric {
        return Ok(None);
    }
    let mut bound = Vec::with_capacity(args.len());
    for (i, (a, (b, t))) in args.iter().zip(typed).enumerate() {
        if kind.is_some() && i == 1 {
            // 桁数 `n` は整数と証明できる式だけを通す。
            let integer = t == ExprType::Scalar
                && match a {
                    Expr::Number(raw) => classify_integer_literal(raw).is_some(),
                    _ => rem_integer_operand(a, &b, env),
                };
            if !integer {
                return Err(SqlSurfaceError::FeatureNotSupported {
                    detail: format!("function {lower_name} requires an integer digits argument"),
                });
            }
            bound.push(rem_harden_operand(Some(a), b, env));
        } else {
            bound.push(numeric_operand(a, b, t, env)?);
        }
    }
    Ok(Some(match kind {
        Some(k) => (
            BoundExpr::Builtin {
                f: BuiltinFn::NumericFn(k),
                args: bound,
            },
            ExprType::Numeric,
        ),
        None => (
            BoundExpr::Builtin {
                f: BuiltinFn::NumericArith(BinOp::Rem),
                args: bound,
            },
            ExprType::Numeric,
        ),
    }))
}

fn bind_call(
    name: &str,
    args: &[Expr],
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    // SEARCH-17・Issue #2137: ハイブリッド検索の投影最上位以外（WHERE・入れ子の式・ORDER BY 式・
    // CHECK・DEFAULT 等、この束縛器へ届くすべての位置）での使用は未定義関数（`42883`）に化けさせず
    // `42601` で拒否する（検索 SELECT の最上位項目は `sql::parser` がこの束縛器より前に処理する）。
    // 引数付きの同名呼び出しは既存 UDF として解決する（予約するのは引数なしの特別形のみ）。
    if args.is_empty() && crate::sql::hybrid_detail::is_hybrid_detail_function_name(name) {
        return Err(crate::sql::hybrid_detail::misuse_error());
    }
    if is_typed_numeric_name(name) {
        // Issue #2799: 変数自身の scale を保つため `CAST ... AS numeric`（scale 16 へ固定）を
        // 通さず、リテラルを正確な Decimal として直接束縛する。raw は subst が Decimal の
        // 正規テキストから作るため、解釈できなければ内部不変条件違反。
        *node_budget = node_budget
            .checked_sub(1)
            .ok_or_else(|| SqlSurfaceError::payload_too_large("expression is too large"))?;
        return match args {
            [Expr::Number(raw)] => crate::numeric::parse_literal_exact(raw)
                .map(|d| (BoundExpr::Numeric(d), ExprType::Numeric))
                .map_err(|_| SqlSurfaceError::Internal {
                    detail: "malformed internal typed numeric value".to_string(),
                }),
            _ => Err(SqlSurfaceError::Internal {
                detail: "malformed internal typed value".to_string(),
            }),
        };
    }
    if let Some(ty) = typed_value_cast_type(name) {
        if env.exact_int {
            if let [Expr::Number(raw)] = args {
                if let Some(bound) = bind_exact_typed_value(name, raw, node_budget)? {
                    return Ok(bound);
                }
            }
        }
        return match args {
            [inner] => crate::sql::cast::bind_cast(inner, &ty, env, node_budget),
            _ => Err(SqlSurfaceError::Internal {
                detail: "malformed internal typed value".to_string(),
            }),
        };
    }
    // `LANGUAGE sql|plpgsql` の関数（Issue #2218）は、`FROM` の無い `SELECT` の投影・`WHERE` で畳み込まれる
    // （`sql::routine_fold`）。畳み込みを経ないこの束縛器へ届いた呼び出し（表を読む `SELECT`・`INSERT`・
    // `CHECK`・`DEFAULT`・宣言的 UDF の本体等）は、未定義（`42883`）に化けさせず `0A000` で拒否する。
    if env.registry.get_routine(name).is_some() {
        return Err(SqlSurfaceError::FeatureNotSupported {
            detail: "calling a LANGUAGE sql or plpgsql function is not supported in this context"
                .to_string(),
        });
    }
    if args.len() > MAX_FUNCTION_CALL_ARGS {
        return Err(SqlSurfaceError::TooManyArguments {
            detail: TOO_MANY_FUNCTION_ARGS_DETAIL,
        });
    }
    check_builtin_arity(name, args.len())?;
    let lower_name = name.to_ascii_lowercase();
    if args.iter().any(|a| contains_numeric_rem(a, env.schema)) {
        if let Some(r) = bind_numeric_fn(&lower_name, args, env, node_budget)? {
            return Ok(r);
        }
    }
    if let Some(f) = crate::sql::vector_distance::distance_fn_from_name(&lower_name) {
        return bind_vector_distance_fn(f, args, env, node_budget);
    }
    // bit 列の距離関数（Issue #2970・TABLE-48）。演算子形 `<~>`／`<%>` も構文段でこの 2 関数へ脱糖される。
    match lower_name.as_str() {
        "hamming_distance" => {
            return bind_bit_distance_fn(BuiltinFn::HammingDistance, args, env, node_budget)
        }
        "jaccard_distance" => {
            return bind_bit_distance_fn(BuiltinFn::JaccardDistance, args, env, node_budget)
        }
        _ => {}
    }
    // `nextval`／`currval` は INSERT の VALUES 要素・列 DEFAULT の単独形でだけ使える
    // （TABLE-24・Issue #1690）。SELECT 投影・WHERE・UPDATE SET・ビュー本文などの式位置は
    // 書き込み txn を伴う評価経路が無いため、`42883` へ落とさず `0A000` で拒否する（固定文言）。
    if lower_name == "nextval" || lower_name == "currval" {
        return Err(SqlSurfaceError::FeatureNotSupported {
            detail: "nextval and currval are not supported in this context".to_string(),
        });
    }
    // `setval`／`lastval`（TABLE-24・Issue #1691）は単独の `SELECT` 形だけ。式位置は書き込み txn を
    // 伴う評価経路が無いため `0A000` で拒否する（固定文言。副作用は起こさない）。
    if lower_name == "setval" || lower_name == "lastval" {
        return Err(SqlSurfaceError::FeatureNotSupported {
            detail: "setval and lastval are not supported in this context".to_string(),
        });
    }
    if crate::sql::advisory_lock_fn::is_function_name(&lower_name) {
        return Err(crate::sql::advisory_lock_fn::unsupported_context());
    }
    if is_schema_fn_name(&lower_name) {
        return bind_schema_fn(&lower_name, args);
    }
    if crate::sql::session_settings::is_session_info_fn_name(&lower_name) {
        return crate::sql::session_settings::bind_session_info_fn(&lower_name, args);
    }
    if crate::sql::json_fn::is_json_fn_name(&lower_name) {
        return crate::sql::json_fn::bind_json_fn(&lower_name, args, env, node_budget);
    }
    if crate::sql::array_fn::is_array_fn_name(&lower_name) {
        return crate::sql::array_fn::bind_array_fn(&lower_name, args, env, node_budget);
    }
    if crate::sql::jsonpath_fn::is_jsonpath_fn_name(&lower_name) {
        return crate::sql::jsonpath_fn::bind_jsonpath_fn(&lower_name, args, env, node_budget);
    }
    if lower_name == "concat" {
        return bind_concat(args, env, node_budget);
    }
    if lower_name == "greatest" || lower_name == "least" {
        let op = if lower_name == "greatest" {
            MinMaxOp::Greatest
        } else {
            MinMaxOp::Least
        };
        return bind_min_max(op, args, env, node_budget);
    }
    if let Some(kind) = json_fn_from_name(&lower_name) {
        return bind_json_fn(name, kind, args, env, node_budget);
    }
    if is_deferred_json_srf_name(&lower_name) {
        // 集合返却関数（SRF）の基盤が無いため実行しない（`is_deferred_json_srf_name` 参照）。
        return Err(SqlSurfaceError::FeatureNotSupported {
            detail: "set-returning functions are not supported".to_string(),
        });
    }
    if lower_name == "substr" || lower_name == "substring" {
        return bind_substr(name, args, env, node_budget);
    }
    if name.eq_ignore_ascii_case("log") {
        // `log` は arity オーバーロード（Issue #1907・SQL-65）: 1 引数形は底 10 の
        // `BuiltinFn::Log1`、2 引数形（底, 真数）は `BuiltinFn::Log2` へ解決する。
        let builtin = match args.len() {
            1 => BuiltinFn::Log1,
            2 => BuiltinFn::Log2,
            n => {
                return Err(SqlSurfaceError::undefined_function(format!(
                    "function log expects 1 or 2 argument(s), got {n}"
                )));
            }
        };
        let (param_types, ret) = builtin_signature(builtin);
        let mut bound_args = Vec::with_capacity(args.len());
        for (a, expected) in args.iter().zip(param_types.iter()) {
            let (b, ty) = bind_expr_in(a, env, node_budget)?;
            if ty != *expected {
                return Err(SqlSurfaceError::datatype_mismatch(
                    "function log argument type mismatch",
                ));
            }
            bound_args.push(b);
        }
        return Ok((
            BoundExpr::Builtin {
                f: builtin,
                args: bound_args,
            },
            ret,
        ));
    }
    if lower_name == "lpad" || lower_name == "rpad" {
        return bind_pad(name, &lower_name, args, env, node_budget);
    }
    if lower_name == "ts_headline" {
        return bind_ts_headline(name, args, env, node_budget);
    }
    if lower_name == "round" || lower_name == "trunc" {
        // `round`（SQL-26）／`trunc`（Issue #1908・SQL-65）は arity オーバーロード:
        // 1 引数形は `Round1`／`Trunc1`、2 引数形（小数点以下 `n` 桁）は
        // `Round2`／`Trunc2` へ解決する。他の組み込みのように `builtin_from_name` 1 個には
        // 定まらないため、ここで名前を先に見て arity から variant を選ぶ。
        let is_round = lower_name == "round";
        let builtin = match (args.len(), is_round) {
            (1, true) => BuiltinFn::Round1,
            (2, true) => BuiltinFn::Round2,
            (1, false) => BuiltinFn::Trunc1,
            (2, false) => BuiltinFn::Trunc2,
            (n, _) => {
                return Err(SqlSurfaceError::undefined_function(format!(
                    "function {lower_name} expects 1 or 2 argument(s), got {n}"
                )));
            }
        };
        let (param_types, ret) = builtin_signature(builtin);
        let mut bound_args = Vec::with_capacity(args.len());
        for (a, expected) in args.iter().zip(param_types.iter()) {
            let (b, ty) = bind_expr_in(a, env, node_budget)?;
            if ty != *expected {
                return Err(SqlSurfaceError::datatype_mismatch(format!(
                    "function {lower_name} argument type mismatch"
                )));
            }
            bound_args.push(b);
        }
        return Ok((
            BoundExpr::Builtin {
                f: builtin,
                args: bound_args,
            },
            ret,
        ));
    }

    if lower_name == "date_part" || lower_name == "date_trunc" {
        return bind_date_part_or_trunc(&lower_name, args, env, node_budget);
    }
    if lower_name == "timezone" {
        return bind_timezone_call(args, env, node_budget);
    }

    // 現在時刻関数（SQL-37・Issue #1586）。引数を取らない（`now(1)` は arity 違反の `42883`）。
    // `now`・`transaction_timestamp` は txn 開始時刻、`statement_timestamp` は文の開始時刻を
    // 束縛時の定数にする。`clock_timestamp` は下の組み込み解決で `BuiltinFn::ClockTimestamp`
    // （評価のたび壁時計を読む）になるが、時計の確定していない文脈では同じく拒否する。
    if is_current_time_function_name(&lower_name) {
        if !args.is_empty() {
            return Err(SqlSurfaceError::undefined_function(format!(
                "function {name} expects 0 argument(s), got {}",
                args.len()
            )));
        }
        let clock = require_clock(env)?;
        match lower_name.as_str() {
            "now" | "transaction_timestamp" => {
                return Ok((
                    BoundExpr::Timestamp(clock.txn_start_micros),
                    ExprType::Timestamp,
                ));
            }
            "statement_timestamp" => {
                reject_non_txn_fixed_clock(&lower_name)?;
                return Ok((
                    BoundExpr::Timestamp(clock.stmt_start_micros),
                    ExprType::Timestamp,
                ));
            }
            _ => {
                reject_non_txn_fixed_clock(&lower_name)?;
            }
        }
    }

    if let Some(builtin) = builtin_from_name(name) {
        if matches!(builtin, BuiltinFn::ClockTimestamp) {
            CLOCK_TIMESTAMP_BINDS.with(|c| c.set(c.get().wrapping_add(1)));
        }
        let (param_types, ret) = builtin_signature(builtin);
        if args.len() != param_types.len() {
            return Err(SqlSurfaceError::undefined_function(format!(
                "function {name} expects {} argument(s), got {}",
                param_types.len(),
                args.len()
            )));
        }
        // `vector_dims`／`l2_normalize`／`subvector`（Issue #2012・SQL-72）も strict:
        // 裸の `NULL` 引数は評価時の NULL 伝播に委ねる（`vec_norm` 系の既存挙動は変えない）。
        if matches!(
            builtin,
            BuiltinFn::SplitPart
                | BuiltinFn::VectorDims
                | BuiltinFn::L2Normalize
                | BuiltinFn::Subvector
        ) {
            return bind_strict_text_fn(name, builtin, args, param_types, ret, env, node_budget);
        }
        // `binary_quantize`（Issue #2023・TABLE-48 (3)）も strict。結果の長さ `n` を静的に公告する
        // ため、引数は表の `VECTOR` 列そのもの（または裸の `NULL`）に限り、加工したベクトル式は
        // 結果長を決められないので `0A000` で拒否する（公告型を偽らない fail-closed）。
        if builtin == BuiltinFn::BinaryQuantize {
            let (node, ty) =
                bind_strict_text_fn(name, builtin, args, param_types, ret, env, node_budget)?;
            if let BoundExpr::Builtin { args: bound, .. } = &node {
                if !matches!(bound.first(), Some(BoundExpr::VectorRef | BoundExpr::Null)) {
                    return Err(SqlSurfaceError::FeatureNotSupported {
                        detail: "binary_quantize accepts only a VECTOR column as its argument"
                            .to_string(),
                    });
                }
            }
            return Ok((node, ty));
        }
        // `justify_*`（Issue #1582）は strict 関数: 裸の `NULL` 引数は型検査で
        // 弾かず、結果型 `Interval` の `NULL` として伝播させる（`date_part` 等と同方針）。
        if matches!(
            builtin,
            BuiltinFn::JustifyHours | BuiltinFn::JustifyDays | BuiltinFn::JustifyInterval
        ) {
            if let Some(a) = args.first() {
                let (b, ty) = bind_null_aware(a, env, node_budget)?;
                return match ty {
                    None => Ok((BoundExpr::Null, ret)),
                    Some(ExprType::Interval) => Ok((
                        BoundExpr::Builtin {
                            f: builtin,
                            args: vec![b],
                        },
                        ret,
                    )),
                    Some(_) => Err(SqlSurfaceError::datatype_mismatch(format!(
                        "function {name} argument type mismatch"
                    ))),
                };
            }
        }
        let mut bound_args = Vec::with_capacity(args.len());
        for (a, expected) in args.iter().zip(param_types.iter()) {
            let (b, ty) = bind_expr_in(a, env, node_budget)?;
            if ty != *expected {
                return Err(SqlSurfaceError::datatype_mismatch(format!(
                    "function {name} argument type mismatch"
                )));
            }
            bound_args.push(b);
        }
        let node = BoundExpr::Builtin {
            f: builtin,
            args: bound_args,
        };
        return Ok((wrap_integer_abs_range_check(builtin, args, node, env), ret));
    }

    // 解決順（組み込み → 宣言的 UDF → WASM UDF）。組み込みは上で既に処理済みなので
    // ここでは宣言的 UDF を先に試し、次に WASM UDF を試す。
    if let Some(def) = env.registry.get(name).cloned() {
        // 登録済み宣言的 UDF 呼び出し: 実引数を呼び出し元の文脈（`env.schema`・
        // 現在の `env.params`）で先に束縛してから、UDF 本体をパラメータ名 →
        // 束縛済み実引数の対応表で束縛し直す（インライン展開。呼び出し元は
        // 展開後の `BoundExpr` のみを受け取り、`registry` を実行時に参照しない）。
        if args.len() != def.params.len() {
            return Err(SqlSurfaceError::undefined_function(format!(
                "function {name} expects {} argument(s), got {}",
                def.params.len(),
                args.len()
            )));
        }
        // EXECUTE 権限（Issue #2235。拒否集合は `core.rs` が文の実行区間の頭で張る。入れ子の展開もここを
        // 通るので呼び出し元ロールで判定される）。引数個数による解決（不一致は `42883`）の後・展開の前に
        // 検査し、拒否は副作用の前に返る。ACL 対象はカタログ由来の関数だけで、同名のセッションローカル
        // 関数は免除する。
        if env.registry.is_catalog_origin(name) {
            crate::sql::object_privilege::check_execute(name)?;
        }
        // 型注釈つきパラメータ（SQL-66 (1)）は実引数を宣言型へ暗黙変換する。型なしは従来どおり。
        // `param_types.len() == params.len()` は `define_function_with_types` が確立する不変条件。
        let mut bound_args = Vec::with_capacity(args.len());
        let mut clock_flags = Vec::with_capacity(args.len());
        // 結果の型の宣言が無い UDF は、条件・集計の引数でも呼び出しごと以前の計算のままにする（Issue #4647）。
        // 実引数だけを整数で計算すると、型が決まらず拒否していた呼び出しを新しく受理してしまう。
        let float_args = env.place.condition && def.return_type.is_none();
        for (i, a) in args.iter().enumerate() {
            let before = CLOCK_TIMESTAMP_BINDS.with(std::cell::Cell::get);
            let mut bind = |env: &mut BindEnv<'_>| match def.param_types.get(i) {
                Some(Some(declared)) => bind_typed_udf_arg(name, a, declared, env, node_budget),
                _ => bind_expr_in(a, env, node_budget),
            };
            bound_args.push(if float_args {
                with_float_arith(env, bind)?
            } else {
                bind(env)?
            });
            clock_flags.push(CLOCK_TIMESTAMP_BINDS.with(std::cell::Cell::get) != before);
        }
        let inner_clock_params: std::collections::HashSet<String> = def
            .params
            .iter()
            .zip(&clock_flags)
            .filter(|(_, f)| **f)
            .map(|(p, _)| p.to_ascii_lowercase())
            .collect();
        let mut inner_params = std::collections::HashMap::new();
        let mut inner_decl = std::collections::HashMap::new();
        for (i, (pname, bound)) in def.params.iter().zip(bound_args).enumerate() {
            inner_params.insert(pname.clone(), bound);
            if let Some(declared) = def.param_types.get(i).and_then(Option::as_ref) {
                inner_decl.insert(pname.clone(), declared.clone());
            }
        }
        let mut inner_env = BindEnv {
            // UDF 本体は列参照を持たない閉じた関数であるべき契約（`define_function`
            // が定義時に検査済み）だが、束縛段でも `schema: None` にして構造的に
            // 強制する（定義時検査のバイパス・実装バグの双方に対する fail-closed
            // な多重防御）。
            schema: None,
            params: inner_params,
            param_decl: inner_decl,
            registry: env.registry,
            // 呼び出し元の現在のネスト段数を引き継ぐ（UDF 本体のインライン展開
            // 後、呼び出し元の CASE/COALESCE/NULLIF と本体側のそれが合算される
            // ことを構造的に保証する。`enter_case_nesting` docs 参照）。
            case_nesting: env.case_nesting,
            // 呼び出し側の計算の仕方は本体へ伝播しない。本体は定義の版で計算する（Issue #1539・#4647）。
            typed_arith: def.arith == ExprArith::Typed,
            place: ExprPlace::condition(def.arith),
            // 呼び出し側の確定時刻を継承する（本体中の時刻関数は呼び出し文の時刻で束縛される）。
            clock: env.clock,
            collation_leaf: false,
            numeric_arith: false,
            exact_int: false,
        };
        // RETURNS 付きは本体の結果を戻り値型へ変換して返す（定義時に型検査済み。Issue #1916）。
        let saved_clock_params = CLOCK_PARAMS.with(|c| c.replace(inner_clock_params));
        let result = match &def.return_type {
            Some(ret) => bind_udf_return(&def.body, ret, &mut inner_env, node_budget),
            None => bind_expr_in(&def.body, &mut inner_env, node_budget),
        };
        CLOCK_PARAMS.with(|c| c.replace(saved_clock_params));
        return result;
    }

    if let Some(backend) = env.registry.get_wasm(name).cloned() {
        // WASM UDF（TASK-149）: ABI 固定シグネチャ `(Vector, Scalar) -> Scalar`
        // のため引数個数・型は常にこの形で検査する（組み込み `vec_div` と同じ
        // 引数検査の流儀）。
        if args.len() != WASM_CALL_ARITY {
            return Err(SqlSurfaceError::undefined_function(format!(
                "function {name} expects {WASM_CALL_ARITY} argument(s), got {}",
                args.len()
            )));
        }
        let mut bound_args = Vec::with_capacity(args.len());
        for (a, expected) in args.iter().zip([ExprType::Vector, ExprType::Scalar].iter()) {
            let (b, ty) = bind_expr_in(a, env, node_budget)?;
            if ty != *expected {
                return Err(SqlSurfaceError::datatype_mismatch(format!(
                    "function {name} argument type mismatch"
                )));
            }
            bound_args.push(b);
        }
        return Ok((
            BoundExpr::WasmCall {
                name: name.to_string(),
                backend,
                args: bound_args,
            },
            ExprType::Scalar,
        ));
    }

    Err(SqlSurfaceError::undefined_function(format!(
        "function {name} does not exist"
    )))
}

/// `CONCAT(a, b, c, ...)`（可変長・1〜[`MAX_FUNCTION_CALL_ARGS`] 引数）を束縛する
/// （Issue #919・SQL-26）。引数はすべて `TEXT` 型に限定する（数値等の暗黙
/// 文字列化は PostgreSQL の表現と一致しない恐れがあるため対象外とし `22000` で
/// 拒否する。既知の制約として `docs/design/implementation-status.md` に記す）。
/// 2 引数以上は [`BuiltinFn::Concat2`] の左畳み込み
/// （`concat2(concat2(a,b),c)`）へ展開し、1 引数は `concat2(a, "")` 相当にする
/// （CONCAT は NULL を空文字として扱い常に非 NULL を返す契約と整合する）。
fn bind_concat(
    args: &[Expr],
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    if args.is_empty() {
        return Err(SqlSurfaceError::undefined_function(
            "function concat expects at least 1 argument, got 0",
        ));
    }
    // `CONCAT` は NULL 引数を空文字として扱い常に非 NULL を返す契約（`BuiltinFn::Concat2`・
    // `take_text_or_null_arg`）だが、素の `bind_expr_in` は裸の `Expr::Null` を `0A000` で拒否する
    // （`CASE`/`COALESCE`/`NULLIF` 以外の位置では型を決められない）。そのため `CASE`/`COALESCE` と同じ
    // [`bind_null_aware`] で `Expr::Null` を型未確定の `BoundExpr::Null` として受理する
    // （実行時は `ExprStep::ConstNull` → `take_text_or_null_arg` の NULL 分岐が空文字として扱う）。
    let mut bound_args = Vec::with_capacity(args.len());
    for a in args {
        let (b, ty) = bind_null_aware(a, env, node_budget)?;
        if let Some(ty) = ty {
            if ty != ExprType::Text {
                return Err(SqlSurfaceError::datatype_mismatch(
                    "function concat arguments must be text",
                ));
            }
        }
        bound_args.push(b);
    }
    let mut iter = bound_args.into_iter();
    // `args.is_empty()` を上で拒否済みのため必ず 1 要素目が存在する。
    let Some(first) = iter.next() else {
        return Err(SqlSurfaceError::Internal {
            detail: "concat argument list unexpectedly empty after validation".to_string(),
        });
    };
    // 左畳み込みは引数 1 個につき最大 1 個の `BoundExpr::Builtin { f: Concat2, .. }` ラッパーノードを
    // 生成するが、各引数の束縛は引数自身のノード数しか `node_budget` へ課金しない。ラッパー分を
    // 課金しないと、多数の引数の `CONCAT(a, b, c, ...)` が `MAX_EXPR_NODES` を超えても検査をすり抜ける
    // （security.md「不安全な設計｜無制限リソース確保（DoS）」）。ラッパーを生成するたびに確保前に
    // 差し引き、超過は `payload_too_large`（`54000`）で fail-closed に拒否する。
    let mut charge_one_node = || -> Result<(), SqlSurfaceError> {
        *node_budget = node_budget
            .checked_sub(1)
            .ok_or_else(|| SqlSurfaceError::payload_too_large("expression is too large"))?;
        Ok(())
    };
    let result = match iter.next() {
        None => {
            // 1 引数の CONCAT は空文字との結合として扱う（NULL を返さない契約と
            // 一貫させる）。ラッパーノードを 1 個生成する。
            charge_one_node()?;
            BoundExpr::Builtin {
                f: BuiltinFn::Concat2,
                args: vec![first, BoundExpr::Text(String::new())],
            }
        }
        Some(second) => {
            // `first` はここで 1 回だけ最初のラッパーノードへ move する（複製しない）。
            charge_one_node()?;
            let mut acc = BoundExpr::Builtin {
                f: BuiltinFn::Concat2,
                args: vec![first, second],
            };
            for next in iter {
                charge_one_node()?;
                acc = BoundExpr::Builtin {
                    f: BuiltinFn::Concat2,
                    args: vec![acc, next],
                };
            }
            acc
        }
    };
    Ok((result, ExprType::Text))
}

/// `date_part(field, src)`／`date_trunc(unit, src)`（対象ビヘイビア: SQL-26。
/// Issue #920。`EXTRACT(field FROM src)` は構文段でこの形へ脱糖しないため
/// 本 Issue の対象外——`docs/design/datetime-scalar-functions.md` 参照）。
/// `field`／`unit` は束縛後の第 1 引数が [`BoundExpr::Text`] リテラルである
/// 場合のみ解決する（UDF パラメータ経由でも、展開後に Text リテラルであれば
/// 受理する。§2-4）。`src`（第 2 引数）は `DATE` または `TIMESTAMP` を受理し、
/// `DATE` は [`wrap_date_to_timestamp`] で昇格する。
fn bind_date_part_or_trunc(
    lower_name: &str,
    args: &[Expr],
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    // `date_trunc(unit, timestamptz, zone)` の 3 引数形だけは第 3 引数（zone）を持つ（Issue #1576）。
    let has_zone_arg = lower_name == "date_trunc" && args.len() == 3;
    if args.len() != 2 && !has_zone_arg {
        return Err(SqlSurfaceError::undefined_function(format!(
            "function {lower_name} expects 2 argument(s), got {}",
            args.len()
        )));
    }
    // 添字アクセスを避け get() で取得する（coding-rust.md: 受信 SQL 経路での [] 禁止）。
    // 直前の args.len() != 2 検査により両方 Some になるが、兄弟実装（bind_substr・
    // bind_concat）の様式に合わせ、ここでも fail-closed な Err 経路を明示する。
    let field_arg = args.first().ok_or_else(|| {
        SqlSurfaceError::undefined_function(format!(
            "function {lower_name} expects 2 argument(s), got 0"
        ))
    })?;
    let src_arg = args.get(1).ok_or_else(|| {
        SqlSurfaceError::undefined_function(format!(
            "function {lower_name} expects 2 argument(s), got 1"
        ))
    })?;
    // 「NULL 入力はすべて strict」契約（`docs/design/datetime-scalar-functions.md`）は第 1 引数
    // （field/unit）にも適用される。`bind_null_aware` で裸の NULL を型未確定の `BoundExpr::Null` として
    // 受理し、`field_ty` が `None` なら field 名解決を行わず（ペイロードを構築できない）、結果型を
    // 固定したまま `BoundExpr::Null` を返す。第 2 引数（src）は型検査のため引き続き束縛する。
    let (field_bound, field_ty) = bind_null_aware(field_arg, env, node_budget)?;
    let result_ty = if lower_name == "date_part" {
        ExprType::Scalar
    } else {
        ExprType::Timestamp
    };
    let field_name = match field_ty {
        None => None,
        Some(ExprType::Text) => {
            let BoundExpr::Text(name) = field_bound else {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "function {lower_name} requires its first argument to be a literal (not a column reference or expression)"
                )));
            };
            Some(name)
        }
        Some(_) => {
            return Err(SqlSurfaceError::datatype_mismatch(format!(
                "function {lower_name} expects a text literal as its first argument"
            )));
        }
    };
    let (src_bound, src_ty) = bind_null_aware(src_arg, env, node_budget)?;
    let zone_bound = if has_zone_arg {
        let zone_arg = args.get(2).ok_or_else(|| {
            SqlSurfaceError::undefined_function("function date_trunc expects 3 argument(s)")
        })?;
        Some(bind_zone_argument(zone_arg, env, node_budget)?)
    } else {
        None
    };
    // `TIMESTAMPTZ` 入力（Issue #1576）。暦の計算はセッション TZ（`date_trunc` の第 3 引数があれば
    // その TZ）。`timezone*` field は `TIMESTAMPTZ` だけが持つ。
    if src_ty == Some(ExprType::TimestampTz) {
        let Some(field_name) = field_name else {
            return Ok((BoundExpr::Null, result_ty_tz(lower_name)));
        };
        if lower_name == "date_part" {
            reject_session_tz_in_check()?;
            let field = DatePartField::from_name(&field_name).ok_or_else(|| {
                SqlSurfaceError::invalid_input(format!("unknown date_part field: {field_name}"))
            })?;
            return Ok((
                BoundExpr::Builtin {
                    f: BuiltinFn::DatePartTz(field),
                    args: vec![src_bound],
                },
                ExprType::Scalar,
            ));
        }
        let unit = DateTruncUnit::from_name(&field_name).ok_or_else(|| {
            SqlSurfaceError::invalid_input(format!("unknown date_trunc unit: {field_name}"))
        })?;
        if zone_bound.is_none() {
            reject_session_tz_in_check()?;
        }
        return Ok(match zone_bound {
            Some(zone) => (
                BoundExpr::Builtin {
                    f: BuiltinFn::DateTruncTzZone(unit),
                    args: vec![src_bound, zone],
                },
                ExprType::TimestampTz,
            ),
            None => (
                BoundExpr::Builtin {
                    f: BuiltinFn::DateTruncTz(unit),
                    args: vec![src_bound],
                },
                ExprType::TimestampTz,
            ),
        });
    }
    // `date_trunc(text, interval, text)` は PostgreSQL に存在しないため `42883`（Issue #1582）。
    // zone 付きの暗黙変換経路（下）は INTERVAL を `42804` で拒否してしまうので先に判定する。
    if has_zone_arg && src_ty == Some(ExprType::Interval) {
        return Err(SqlSurfaceError::undefined_function(
            "function date_trunc(text, interval, text) does not exist",
        ));
    }
    // `date_trunc(unit, timestamp, zone)` は timestamp を timestamptz へ暗黙変換して第 3 引数の
    // TZ で切り捨てる（PG 17）。`date_trunc(unit, date)` の戻り型は従来どおり timestamp。
    if let Some(zone) = zone_bound {
        // timestamp／date → timestamptz の暗黙変換はセッション TZ に依存するため、CHECK 本体では拒否する。
        reject_session_tz_in_check()?;
        let src = match src_ty {
            Some(ExprType::Timestamp) | None => src_bound,
            Some(ExprType::Date) => wrap_date_to_timestamp(src_bound),
            _ => {
                return Err(SqlSurfaceError::datatype_mismatch(
                    "function date_trunc expects a DATE, TIMESTAMP or TIMESTAMPTZ as its second argument",
                ))
            }
        };
        let Some(field_name) = field_name else {
            return Ok((BoundExpr::Null, ExprType::TimestampTz));
        };
        let unit = DateTruncUnit::from_name(&field_name).ok_or_else(|| {
            SqlSurfaceError::invalid_input(format!("unknown date_trunc unit: {field_name}"))
        })?;
        return Ok((
            BoundExpr::Builtin {
                f: BuiltinFn::DateTruncTzZone(unit),
                args: vec![tstz_from_timestamp(src), zone],
            },
            ExprType::TimestampTz,
        ));
    }
    // `INTERVAL` 入力（Issue #1582・TABLE-34）。セッション TZ に依存しないため CHECK 本体でも使える。
    if src_ty == Some(ExprType::Interval) {
        let interval_result_ty = if lower_name == "date_part" {
            ExprType::Scalar
        } else {
            ExprType::Interval
        };
        let Some(field_name) = field_name else {
            return Ok((BoundExpr::Null, interval_result_ty));
        };
        if lower_name == "date_part" {
            let field = DatePartField::from_name(&field_name).ok_or_else(|| {
                SqlSurfaceError::invalid_input(format!("unknown date_part field: {field_name}"))
            })?;
            if !datetime_fn::interval_supports_field(field) {
                return Err(SqlSurfaceError::FeatureNotSupported {
                    detail: format!(
                        "date_part unit {field_name:?} is not supported for type interval"
                    ),
                });
            }
            return Ok((
                BoundExpr::Builtin {
                    f: BuiltinFn::IntervalPart(field),
                    args: vec![src_bound],
                },
                ExprType::Scalar,
            ));
        }
        let unit = DateTruncUnit::from_name(&field_name).ok_or_else(|| {
            SqlSurfaceError::invalid_input(format!("unknown date_trunc unit: {field_name}"))
        })?;
        if unit == DateTruncUnit::Week {
            return Err(SqlSurfaceError::FeatureNotSupported {
                detail: "date_trunc unit \"week\" is not supported for type interval. \
                         Months usually have fractional weeks."
                    .to_string(),
            });
        }
        return Ok((
            BoundExpr::Builtin {
                f: BuiltinFn::IntervalTrunc(unit),
                args: vec![src_bound],
            },
            ExprType::Interval,
        ));
    }
    // `TIME` 入力（Issue #1570）。`date_part` は時刻成分と `epoch` だけを `TimePart` で受理し、
    // 日付由来の field は PostgreSQL と同じく `0A000`（束縛時に拒否して行ごとの評価へ持ち込まない）。
    // `date_trunc(text, time)` は PostgreSQL に存在しないため `42883`。
    if src_ty == Some(ExprType::Time) {
        if lower_name != "date_part" {
            return Err(SqlSurfaceError::undefined_function(
                "function date_trunc(text, time) does not exist",
            ));
        }
        let Some(field_name) = field_name else {
            return Ok((BoundExpr::Null, result_ty));
        };
        let field = DatePartField::from_name(&field_name).ok_or_else(|| {
            SqlSurfaceError::invalid_input(format!("unknown date_part field: {field_name}"))
        })?;
        if !datetime_fn::time_supports_field(field) {
            return Err(SqlSurfaceError::FeatureNotSupported {
                detail: format!("date_part unit {field_name:?} is not supported for type time"),
            });
        }
        return Ok((
            BoundExpr::Builtin {
                f: BuiltinFn::TimePart(field),
                args: vec![src_bound],
            },
            result_ty,
        ));
    }
    let src = match src_ty {
        Some(ExprType::Timestamp) => src_bound,
        Some(ExprType::Date) => wrap_date_to_timestamp(src_bound),
        None => src_bound,
        _ => {
            return Err(SqlSurfaceError::datatype_mismatch(format!(
                "function {lower_name} expects a DATE or TIMESTAMP as its second argument"
            )))
        }
    };
    let Some(field_name) = field_name else {
        // 第 1 引数が裸の NULL: field/unit が定まらないため、第 2 引数の値に
        // 関わらず無条件で NULL を返す（strict NULL 伝播）。
        return Ok((BoundExpr::Null, result_ty));
    };
    if lower_name == "date_part" {
        let field = DatePartField::from_name(&field_name).ok_or_else(|| {
            SqlSurfaceError::invalid_input(format!("unknown date_part field: {field_name}"))
        })?;
        if matches!(
            field,
            DatePartField::Timezone | DatePartField::TimezoneHour | DatePartField::TimezoneMinute
        ) {
            return Err(SqlSurfaceError::FeatureNotSupported {
                detail: format!(
                    "date_part unit {field_name:?} is not supported for type timestamp without time zone"
                ),
            });
        }
        Ok((
            BoundExpr::Builtin {
                f: BuiltinFn::DatePart(field),
                args: vec![src],
            },
            result_ty,
        ))
    } else {
        let unit = DateTruncUnit::from_name(&field_name).ok_or_else(|| {
            SqlSurfaceError::invalid_input(format!("unknown date_trunc unit: {field_name}"))
        })?;
        Ok((
            BoundExpr::Builtin {
                f: BuiltinFn::DateTrunc(unit),
                args: vec![src],
            },
            result_ty,
        ))
    }
}

/// セッション TimeZone に依存する式を CHECK 制約の本体へ置くことを `0A000` で拒否する
/// （Issue #1576。CHECK は式テキストを永続化して INSERT／UPDATE ごとに再評価するため、定義時と
/// 別の TZ で結果が変わる述語を fail-closed で作らせない）。
pub(crate) fn reject_session_tz_in_check() -> Result<(), SqlSurfaceError> {
    if CHECK_BINDING.with(std::cell::Cell::get) {
        return Err(SqlSurfaceError::FeatureNotSupported {
            detail:
                "a session TimeZone dependent expression is not supported in a CHECK constraint"
                    .to_string(),
        });
    }
    Ok(())
}

/// `TIMESTAMPTZ` 入力の `date_part`／`date_trunc` の結果型（Issue #1576）。
fn result_ty_tz(lower_name: &str) -> ExprType {
    if lower_name == "date_part" {
        ExprType::Scalar
    } else {
        ExprType::TimestampTz
    }
}

/// `TIMESTAMP` 式をセッション TZ の壁時計として `TIMESTAMPTZ` へ変換するノードで包む
/// （暗黙の変換。Issue #1576）。
pub(crate) fn tstz_from_timestamp(e: BoundExpr) -> BoundExpr {
    BoundExpr::Builtin {
        f: BuiltinFn::TimestampToTstz,
        args: vec![e],
    }
}

/// `DATE` 式を局所の 0 時の `TIMESTAMPTZ` へ変換するノードで包む（Issue #1576）。
pub(crate) fn tstz_from_date(e: BoundExpr) -> BoundExpr {
    BoundExpr::Builtin {
        f: BuiltinFn::DateToTstz,
        args: vec![e],
    }
}

/// `AT TIME ZONE`・`timezone()`・`date_trunc` 第 3 引数の zone 引数を束縛する（Issue #1576）。
/// TEXT 式だけを受理する。定数リテラルは束縛時に解決を試し、不正なら `22023`（固定文言）で
/// 早期に拒否する。式（列・パラメータ）の zone は評価時に解決する。
fn bind_zone_argument(
    zone: &Expr,
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<BoundExpr, SqlSurfaceError> {
    // 裸の NULL は型未確定の NULL として受理し、評価時の strict 伝播で NULL にする
    // （`date_part`／`date_trunc` と同じ。Issue #1576）。
    let (bound, ty) = bind_null_aware(zone, env, node_budget)?;
    let Some(ty) = ty else { return Ok(bound) };
    if ty != ExprType::Text {
        return Err(SqlSurfaceError::FeatureNotSupported {
            detail:
                "a time zone must be a text value (interval and timetz zones are not supported)"
                    .to_string(),
        });
    }
    if let BoundExpr::Text(name) = &bound {
        crate::datetime::SessionTimeZone::resolve_zone_argument(name).map_err(|_| {
            SqlSurfaceError::InvalidParameterValue {
                detail: crate::datetime::UNRECOGNIZED_TIME_ZONE_DETAIL,
            }
        })?;
    }
    Ok(bound)
}

/// `timezone(zone, x)`／`timezone(x)`（`x AT TIME ZONE zone`／`x AT LOCAL` の脱糖先。Issue #1576）。
/// `x` が TIMESTAMP（または DATE）なら TIMESTAMPTZ を、TIMESTAMPTZ（型なし文字列を含む）なら
/// TIMESTAMP を返す。TIME・INTERVAL を伴う形は未実装のため `0A000`。
fn bind_timezone_call(
    args: &[Expr],
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    let (zone_arg, value_arg) = match args {
        [value] => (None, value),
        [zone, value] => (Some(zone), value),
        _ => {
            return Err(SqlSurfaceError::undefined_function(format!(
                "function timezone expects 1 or 2 argument(s), got {}",
                args.len()
            )))
        }
    };
    // 型なし文字列リテラルは timestamptz として解決される（PG）。それ以外は式の型に従う。
    let (value, value_ty) = match value_arg {
        Expr::String(text) => {
            reject_session_tz_in_check()?;
            (bind_timestamptz_text_literal(text)?, ExprType::TimestampTz)
        }
        // 裸の NULL は timestamptz として扱い（PG の候補解決と同じ）、strict 伝播で NULL を返す。
        other => {
            let (b, t) = bind_null_aware(other, env, node_budget)?;
            (b, t.unwrap_or(ExprType::TimestampTz))
        }
    };
    let zone = match zone_arg {
        Some(z) => Some(bind_zone_argument(z, env, node_budget)?),
        None => None,
    };
    let with_zone = |f: BuiltinFn, value: BoundExpr| -> BoundExpr {
        BoundExpr::Builtin {
            f,
            args: match &zone {
                Some(z) => vec![z.clone(), value],
                None => vec![value],
            },
        }
    };
    if zone.is_none() || matches!(value_ty, ExprType::Date) {
        reject_session_tz_in_check()?;
    }
    match (value_ty, zone.is_some()) {
        (ExprType::Timestamp, true) => Ok((
            with_zone(BuiltinFn::AtZoneToTstz, value),
            ExprType::TimestampTz,
        )),
        (ExprType::Timestamp, false) => Ok((
            with_zone(BuiltinFn::AtLocalToTstz, value),
            ExprType::TimestampTz,
        )),
        // date は局所（セッション）の 0 時の timestamptz へ変換してから timestamptz → timestamp。
        (ExprType::Date, true) => Ok((
            with_zone(BuiltinFn::AtZoneToTimestamp, tstz_from_date(value)),
            ExprType::Timestamp,
        )),
        (ExprType::Date, false) => Ok((
            BoundExpr::Builtin {
                f: BuiltinFn::TstzToTimestamp,
                args: vec![tstz_from_date(value)],
            },
            ExprType::Timestamp,
        )),
        (ExprType::TimestampTz, true) => Ok((
            with_zone(BuiltinFn::AtZoneToTimestamp, value),
            ExprType::Timestamp,
        )),
        (ExprType::TimestampTz, false) => Ok((
            BoundExpr::Builtin {
                f: BuiltinFn::TstzToTimestamp,
                args: vec![value],
            },
            ExprType::Timestamp,
        )),
        (ExprType::Time, _) => Err(SqlSurfaceError::FeatureNotSupported {
            detail: "AT TIME ZONE on a time value (timetz) is not supported".to_string(),
        }),
        _ => Err(SqlSurfaceError::undefined_function(
            "function timezone requires a timestamp, timestamptz or date value",
        )),
    }
}

/// 型なし文字列リテラルを `TIMESTAMPTZ` として束縛時のセッション TZ で確定する（PG と同じく
/// parse analysis 時点の TZ。Issue #1576）。エラーにリテラル本文は含めない。
fn bind_timestamptz_text_literal(text: &str) -> Result<BoundExpr, SqlSurfaceError> {
    use crate::datetime::{DateTimeLiteralError, TimestampTzLiteralError};
    match crate::datetime::parse_timestamptz(text, &crate::datetime::current_session_time_zone()) {
        Ok(micros) => Ok(BoundExpr::TimestampTz(micros)),
        Err(TimestampTzLiteralError::Literal(DateTimeLiteralError::Format(_))) => Err(
            SqlSurfaceError::invalid_datetime_format("invalid input syntax for type timestamptz"),
        ),
        Err(TimestampTzLiteralError::Literal(DateTimeLiteralError::Overflow(_))) => Err(
            SqlSurfaceError::datetime_field_overflow("timestamptz out of range"),
        ),
        Err(TimestampTzLiteralError::UnknownTimeZone) => {
            Err(SqlSurfaceError::InvalidParameterValue {
                detail: crate::datetime::UNRECOGNIZED_TIME_ZONE_DETAIL,
            })
        }
    }
}

/// `SUBSTR(s, start[, len])`（Issue #919・SQL-26）。引数 2 個は
/// [`BuiltinFn::Substr2`]、3 個は [`BuiltinFn::Substr3`] へ束縛する。
fn bind_substr(
    name: &str,
    args: &[Expr],
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    let builtin = match args.len() {
        2 => BuiltinFn::Substr2,
        3 => BuiltinFn::Substr3,
        got => {
            return Err(SqlSurfaceError::undefined_function(format!(
                "function {name} expects 2 or 3 arguments, got {got}"
            )))
        }
    };
    let (param_types, ret) = builtin_signature(builtin);
    let mut bound_args = Vec::with_capacity(args.len());
    for (a, expected) in args.iter().zip(param_types.iter()) {
        let (b, ty) = bind_expr_in(a, env, node_budget)?;
        // Issue #1903・SQL-65: `substring(s, 'pattern')` のように第 2 引数が文字列の形は
        // 正規表現形（SQL-55 管轄）。型不一致（`42804`）へ落とさず `0A000` で拒否する。
        if name.eq_ignore_ascii_case("substring") && bound_args.len() == 1 && ty == ExprType::Text {
            return Err(SqlSurfaceError::FeatureNotSupported {
                detail: "regular expression form of substring is not supported".to_string(),
            });
        }
        if ty != *expected {
            return Err(SqlSurfaceError::datatype_mismatch(format!(
                "function {name} argument type mismatch"
            )));
        }
        bound_args.push(b);
    }
    Ok((
        BoundExpr::Builtin {
            f: builtin,
            args: bound_args,
        },
        ret,
    ))
}

/// `LPAD`／`RPAD(s, len[, fill])`（Issue #1904・SQL-65）。引数 2 個は `*2`、3 個は `*3`
/// variant へ束縛する。型不一致は `42804`、個数不一致は `42883`。
fn bind_pad(
    name: &str,
    lower_name: &str,
    args: &[Expr],
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    let is_lpad = lower_name == "lpad";
    let builtin = match (args.len(), is_lpad) {
        (2, true) => BuiltinFn::Lpad2,
        (3, true) => BuiltinFn::Lpad3,
        (2, false) => BuiltinFn::Rpad2,
        (3, false) => BuiltinFn::Rpad3,
        (got, _) => {
            return Err(SqlSurfaceError::undefined_function(format!(
                "function {name} expects 2 or 3 arguments, got {got}"
            )))
        }
    };
    let (param_types, ret) = builtin_signature(builtin);
    bind_strict_text_fn(name, builtin, args, param_types, ret, env, node_budget)
}

/// `TS_HEADLINE(doc, query[, options])`（Issue #2125・SEARCH-14 ポインタ）。引数 2 個は
/// `TsHeadline2`、3 個は `TsHeadline3` へ束縛し、現在の束縛スコープの上限
/// （`headline_limits`。CLI で下げた値）をペイロードに焼き込む。型不一致は `42804`、
/// 個数不一致は `42883`。
fn bind_ts_headline(
    name: &str,
    args: &[Expr],
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    let limits = crate::headline_limits::current_headline_limits();
    let builtin = match args.len() {
        2 => BuiltinFn::TsHeadline2(limits),
        3 => BuiltinFn::TsHeadline3(limits),
        got => {
            return Err(SqlSurfaceError::undefined_function(format!(
                "function {name} expects 2 or 3 arguments, got {got}"
            )))
        }
    };
    let (param_types, ret) = builtin_signature(builtin);
    bind_strict_text_fn(name, builtin, args, param_types, ret, env, node_budget)
}

/// strict 組み込み（`lpad`／`rpad`／`split_part`。Issue #1904・SQL-65）の引数束縛。
/// 裸の `NULL` 引数は [`bind_null_aware`] で型未確定のまま受理し、非 NULL 引数のみ
/// 宣言型と照合する。いずれかが `NULL` なら結果型 `ret` の `NULL` として伝播させる。
fn bind_strict_text_fn(
    name: &str,
    builtin: BuiltinFn,
    args: &[Expr],
    param_types: &[ExprType],
    ret: ExprType,
    env: &mut BindEnv<'_>,
    node_budget: &mut usize,
) -> Result<(BoundExpr, ExprType), SqlSurfaceError> {
    let mut bound_args = Vec::with_capacity(args.len());
    for (a, expected) in args.iter().zip(param_types.iter()) {
        let (b, ty) = bind_null_aware(a, env, node_budget)?;
        match ty {
            // NULL リテラルは束縛時に呼び出し全体を NULL へ畳まず、評価時の strict な NULL 伝播に
            // 委ねる（兄弟引数の評価時エラー、例えば 1/0 を握りつぶさないため）。
            None => {}
            Some(t) if t != *expected => {
                return Err(SqlSurfaceError::datatype_mismatch(format!(
                    "function {name} argument type mismatch"
                )));
            }
            Some(_) => {}
        }
        bound_args.push(b);
    }
    Ok((
        BoundExpr::Builtin {
            f: builtin,
            args: bound_args,
        },
        ret,
    ))
}

/// 行コンテキスト（行 `id`・その行の `VECTOR` 列の embedding）で束縛済み式を評価する。
/// `sql::exec` の RLS→SCALAR 段のフック（`WHERE` の式述語）・投影段（結果列の式）の
/// 両方から呼ばれる。呼び出し元は、可視行（RLS-8 の暗黙適用を通過した行）にのみ
/// 到達させる契約を守ること（本関数自体はその契約を検査しない）。
///
/// fail-closed: 0 除算・非有限値（NaN/∞）の生成は黙って 0 や NULL に丸めず、行単位で
/// `Err` として伝播する（0 除算は `22012`、あふれ・`f64` 正確表現域外は `22003`、その他は `22000`）。
/// 行 `id`（`u64`）を `ExprValue::Scalar`（`f64`）へ変換する前に、`f64` の 52 bit
/// 仮数部で正確に表現できる範囲（`2^53` 以下）かを確認する。これを超える `id` を
/// 無条件に `as f64` で丸めると、`WHERE id = <literal>` のような等価述語が精度欠落
/// により別 ID の行にも一致しうる（fail-closed: 黙って丸めず `22003`（`NumericOutOfRange`）で拒否する。TABLE-16・ERR-2・Issue #1336）。
pub(crate) fn id_as_finite_scalar(id: u64) -> Result<f64, SqlSurfaceError> {
    if id > MAX_EXACT_F64_INT {
        return Err(SqlSurfaceError::numeric_out_of_range(
            "row id exceeds the range that can be exactly represented for comparison",
        ));
    }
    Ok(id as f64)
}

/// [`ScalarRef`] の数値 variant（`Integer`／`BigInt`／`Real`／`Double`）を
/// `BoundExpr::ColumnRef` の評価値として `f64` へ変換する（Issue #1075・
/// TABLE-16 ポインタ）。`id_as_finite_scalar` と同じ「`f64` で正確に表現できる
/// 範囲か」の境界（`2^53`）を `BIGINT` にも適用し、黙って丸めない
/// （fail-closed。security.md「不安全な設計」対応）。`Integer`／`Real` は
/// `f64` の 52 bit 仮数部で常に正確に表現できるため境界検査は不要。
/// `Real`／`Double` の非有限値（NaN/±∞）は `row_codec` が encode/decode の
/// いずれでも拒否するため通常到達しないが、防御的に拒否する。数値以外の
/// `ScalarRef` variant は束縛段の不変条件が崩れた場合の保険として `Internal`
/// にする（型不一致。行の値・テナント情報を含めない固定文言）。
pub(crate) fn numeric_scalar_from_ref(v: &ScalarRef<'_>) -> Result<f64, SqlSurfaceError> {
    match v {
        ScalarRef::Integer(i) => Ok(f64::from(*i)),
        ScalarRef::Real(r) => {
            let d = f64::from(*r);
            if d.is_finite() {
                Ok(d)
            } else {
                Err(SqlSurfaceError::invalid_input(
                    "numeric column value is not finite",
                ))
            }
        }
        ScalarRef::Double(d) => {
            if d.is_finite() {
                Ok(*d)
            } else {
                Err(SqlSurfaceError::invalid_input(
                    "numeric column value is not finite",
                ))
            }
        }
        ScalarRef::BigInt(b) => {
            if b.unsigned_abs() > MAX_EXACT_F64_INT {
                Err(SqlSurfaceError::numeric_out_of_range(
                    "BIGINT column value exceeds the range that can be exactly represented",
                ))
            } else {
                Ok(*b as f64)
            }
        }
        _ => Err(SqlSurfaceError::Internal {
            detail: "numeric column reference resolved to a non-numeric row scalar value"
                .to_string(),
        }),
    }
}

/// パス取得演算子の評価（Issue #1596・TABLE-25）。左辺・キー・添字のいずれかが NULL なら
/// 結果は NULL。キー不在・範囲外・容器の型不一致も NULL（`json::jsonb_access*`）。
/// 格納値のパース失敗は格納契約違反のため固定文言の `Internal`（行の値は含めない）。
fn eval_json_access<'a>(
    lhs: &BoundExpr,
    rhs: &JsonAccessRhs,
    as_text: bool,
    id: u64,
    embedding: &'a [f32],
    row_scalars: &'a [Option<ScalarRef<'a>>],
) -> Result<ExprValue<'a>, SqlSurfaceError> {
    let (stored, original_text) = match eval_with_scalars(lhs, id, embedding, row_scalars)? {
        ExprValue::Json(j) => (j, false),
        ExprValue::JsonText(j) => (j, true),
        ExprValue::Null => return Ok(ExprValue::Null),
        _ => {
            return Err(SqlSurfaceError::Internal {
                detail: "JSON path operator left operand is not a json or jsonb value".to_string(),
            })
        }
    };
    let step = match rhs {
        JsonAccessRhs::Key(e) => match eval_with_scalars(e, id, embedding, row_scalars)? {
            ExprValue::Text(k) => Some(crate::json::JsonAccessStep::Key(k.into_owned())),
            ExprValue::Null => None,
            _ => {
                return Err(SqlSurfaceError::Internal {
                    detail: "JSON path operator key is not a text value".to_string(),
                })
            }
        },
        JsonAccessRhs::Index(e) => match eval_with_scalars(e, id, embedding, row_scalars)? {
            ExprValue::Scalar(v) => {
                if v.fract() != 0.0 || v < f64::from(i32::MIN) || v > f64::from(i32::MAX) {
                    return Err(SqlSurfaceError::numeric_out_of_range(
                        "JSON array subscript is out of range for integer",
                    ));
                }
                Some(crate::json::JsonAccessStep::Index(v as i32))
            }
            ExprValue::Null => None,
            _ => {
                return Err(SqlSurfaceError::Internal {
                    detail: "JSON path operator subscript is not a numeric value".to_string(),
                })
            }
        },
        JsonAccessRhs::Path(_) => None,
    };
    if original_text {
        // `json`（原文保存）: 部分テキストを原文のまま返す（Issue #2180）。
        let found = match rhs {
            JsonAccessRhs::Path(path) => crate::json_text::json_text_get_path(&stored, path),
            _ => match &step {
                Some(crate::json::JsonAccessStep::Key(k)) => {
                    crate::json_text::json_text_get_field(&stored, k)
                }
                Some(crate::json::JsonAccessStep::Index(i)) => {
                    crate::json_text::json_text_get_index(&stored, *i)
                }
                None => return Ok(ExprValue::Null),
            },
        }
        .map_err(|_| SqlSurfaceError::Internal {
            detail: "stored json value could not be parsed".to_string(),
        })?;
        let Some(span) = found else {
            return Ok(ExprValue::Null);
        };
        if as_text {
            return Ok(
                match crate::json_text::json_text_as_text(span).map_err(|_| {
                    SqlSurfaceError::Internal {
                        detail: "stored json value could not be parsed".to_string(),
                    }
                })? {
                    Some(t) => ExprValue::Text(Cow::Owned(t)),
                    None => ExprValue::Null,
                },
            );
        }
        return Ok(ExprValue::JsonText(Cow::Owned(span.to_string())));
    }
    let result = match rhs {
        JsonAccessRhs::Path(path) => crate::json::jsonb_access_path(&stored, path, as_text),
        _ => match step {
            Some(step) => crate::json::jsonb_access(&stored, &step, as_text),
            None => return Ok(ExprValue::Null),
        },
    }
    .map_err(|_| SqlSurfaceError::Internal {
        detail: "stored jsonb value could not be parsed".to_string(),
    })?;
    Ok(match result {
        None => ExprValue::Null,
        Some(text) if as_text => ExprValue::Text(Cow::Owned(text)),
        Some(text) => ExprValue::Json(Cow::Owned(text)),
    })
}

/// [`crate::json::JsonColumnError`] を SQL 表層のエラーへ写す（評価時。上限超過は `54000`、
/// 格納値の破損は格納契約違反として固定文言の `Internal`。行の値・リテラル本文は含めない）。
fn json_predicate_error(e: crate::json::JsonColumnError) -> SqlSurfaceError {
    match e {
        crate::json::JsonColumnError::TooLong => SqlSurfaceError::payload_too_large(
            "jsonb containment evaluation exceeds the allowed size",
        ),
        crate::json::JsonColumnError::Invalid => SqlSurfaceError::Internal {
            detail: "stored jsonb value could not be parsed".to_string(),
        },
    }
}

/// 包含・存在演算子の評価（Issue #1598・TABLE-25）。左辺・右辺（jsonb 式・キー式）の
/// いずれかが NULL なら結果は NULL。`?|`／`?&` のキー集合の NULL 要素は読み飛ばす
/// （PostgreSQL の `jsonb_exists_any`／`jsonb_exists_all` と同じ。`#>` の NULL 伝播とは異なる）。
fn eval_json_predicate<'a>(
    op: JsonPredicateOp,
    lhs: &BoundExpr,
    rhs: &JsonPredicateRhs,
    id: u64,
    embedding: &'a [f32],
    row_scalars: &'a [Option<ScalarRef<'a>>],
) -> Result<ExprValue<'a>, SqlSurfaceError> {
    let stored = match eval_with_scalars(lhs, id, embedding, row_scalars)? {
        ExprValue::Json(j) => j,
        ExprValue::Null => return Ok(ExprValue::Null),
        _ => {
            return Err(SqlSurfaceError::Internal {
                detail: "JSON predicate left operand is not a jsonb value".to_string(),
            })
        }
    };
    let result = match rhs {
        JsonPredicateRhs::Jsonb(e) => {
            let other = match eval_with_scalars(e, id, embedding, row_scalars)? {
                ExprValue::Json(j) => j,
                ExprValue::Null => return Ok(ExprValue::Null),
                _ => {
                    return Err(SqlSurfaceError::Internal {
                        detail: "JSON predicate right operand is not a jsonb value".to_string(),
                    })
                }
            };
            match op {
                JsonPredicateOp::ContainedBy => crate::json::jsonb_contains(&other, &stored),
                _ => crate::json::jsonb_contains(&stored, &other),
            }
        }
        JsonPredicateRhs::Key(e) => match eval_with_scalars(e, id, embedding, row_scalars)? {
            ExprValue::Text(k) => crate::json::jsonb_exists(&stored, &k),
            ExprValue::Null => return Ok(ExprValue::Null),
            _ => {
                return Err(SqlSurfaceError::Internal {
                    detail: "JSON predicate key is not a text value".to_string(),
                })
            }
        },
        JsonPredicateRhs::Keys(keys) => match op {
            JsonPredicateOp::ExistsAll => crate::json::jsonb_exists_all(&stored, keys),
            _ => crate::json::jsonb_exists_any(&stored, keys),
        },
    };
    result.map(ExprValue::Bool).map_err(json_predicate_error)
}

/// [`crate::json::JsonModifyError`] を SQL 表層のエラーへ写す（評価時。固定の英語文言のみで、
/// 行の値・リテラル本文・他テナントの情報は含めない）。
fn json_modify_error(e: crate::json::JsonModifyError) -> SqlSurfaceError {
    use crate::json::JsonModifyError as E;
    match e {
        E::TooLong => {
            SqlSurfaceError::payload_too_large("jsonb modification result exceeds the allowed size")
        }
        E::InvalidStored => SqlSurfaceError::Internal {
            detail: "stored jsonb value could not be parsed".to_string(),
        },
        E::DeleteFromScalar => SqlSurfaceError::InvalidParameterValue {
            detail: "cannot delete from scalar",
        },
        E::DeleteFromObjectByIndex => SqlSurfaceError::InvalidParameterValue {
            detail: "cannot delete from object using integer index",
        },
        E::DeletePathInScalar => SqlSurfaceError::InvalidParameterValue {
            detail: "cannot delete path in scalar",
        },
        E::PathElementNotInteger => SqlSurfaceError::InvalidParameterValue {
            detail: "path element is not an integer",
        },
    }
}

/// 連結・削除演算子の評価（Issue #2181・TABLE-25）。左辺・右辺の式のいずれかが NULL なら
/// 結果は NULL（strict）。添字は `eval_json_access` と同じ検査（小数部なし・`i32` 範囲内）を行う。
fn eval_json_modify<'a>(
    op: JsonModifyOp,
    lhs: &BoundExpr,
    rhs: &JsonModifyRhs,
    id: u64,
    embedding: &'a [f32],
    row_scalars: &'a [Option<ScalarRef<'a>>],
) -> Result<ExprValue<'a>, SqlSurfaceError> {
    let stored = match eval_with_scalars(lhs, id, embedding, row_scalars)? {
        ExprValue::Json(j) => j,
        ExprValue::Null => return Ok(ExprValue::Null),
        _ => {
            return Err(SqlSurfaceError::Internal {
                detail: "JSON modify operator left operand is not a jsonb value".to_string(),
            })
        }
    };
    let result = match (op, rhs) {
        (JsonModifyOp::Concat, JsonModifyRhs::Jsonb(e)) => {
            match eval_with_scalars(e, id, embedding, row_scalars)? {
                ExprValue::Json(other) => crate::json::jsonb_concat(&stored, &other),
                ExprValue::Null => return Ok(ExprValue::Null),
                _ => {
                    return Err(SqlSurfaceError::Internal {
                        detail: "JSON modify operator right operand is not a jsonb value"
                            .to_string(),
                    })
                }
            }
        }
        (JsonModifyOp::DeleteKey, JsonModifyRhs::Key(e)) => {
            match eval_with_scalars(e, id, embedding, row_scalars)? {
                ExprValue::Text(k) => crate::json::jsonb_delete_keys(&stored, &[k.as_ref()]),
                ExprValue::Null => return Ok(ExprValue::Null),
                _ => {
                    return Err(SqlSurfaceError::Internal {
                        detail: "JSON modify operator key is not a text value".to_string(),
                    })
                }
            }
        }
        (JsonModifyOp::DeleteIndex, JsonModifyRhs::Index(e)) => {
            match eval_with_scalars(e, id, embedding, row_scalars)? {
                ExprValue::Scalar(v) => {
                    if v.fract() != 0.0 || v < f64::from(i32::MIN) || v > f64::from(i32::MAX) {
                        return Err(SqlSurfaceError::numeric_out_of_range(
                            "JSON array subscript is out of range for integer",
                        ));
                    }
                    crate::json::jsonb_delete_index(&stored, v as i32)
                }
                ExprValue::Null => return Ok(ExprValue::Null),
                _ => {
                    return Err(SqlSurfaceError::Internal {
                        detail: "JSON modify operator subscript is not a numeric value".to_string(),
                    })
                }
            }
        }
        (JsonModifyOp::DeletePath, JsonModifyRhs::Path(path)) => {
            let refs: Vec<&str> = path.iter().map(String::as_str).collect();
            crate::json::jsonb_delete_path(&stored, &refs)
        }
        _ => {
            return Err(SqlSurfaceError::Internal {
                detail: "JSON modify operator and operand kind do not match".to_string(),
            })
        }
    };
    result
        .map(|text| ExprValue::Json(Cow::Owned(text)))
        .map_err(json_modify_error)
}

/// jsonb 構築・変換で起きた [`crate::json::JsonColumnError`] を SQL 表層のエラーへ写す
/// （上限超過は `54000`、入力 jsonb のパース失敗は格納契約違反として固定文言の `Internal`）。
pub(super) fn json_build_error(e: crate::json::JsonColumnError) -> SqlSurfaceError {
    match e {
        crate::json::JsonColumnError::TooLong => {
            SqlSurfaceError::payload_too_large("jsonb result exceeds the allowed size")
        }
        crate::json::JsonColumnError::Invalid => SqlSurfaceError::Internal {
            detail: "stored jsonb value could not be parsed".to_string(),
        },
    }
}

/// 評価済みの値を JSON 値へ変換する（`to_jsonb`・`jsonb_build_*` の値側。Issue #1599）。
/// SQL の NULL は JSON の `null`（`to_jsonb` は呼び出し側が先に NULL を返す）。
pub(crate) fn json_value_from_expr_value(
    v: &ExprValue<'_>,
) -> Result<crate::json::JsonValue, SqlSurfaceError> {
    use crate::json::JsonValue;
    Ok(match v {
        ExprValue::Null => JsonValue::Null,
        ExprValue::Bool(b) => JsonValue::Bool(*b),
        ExprValue::Scalar(n) => crate::json::json_value_from_f64(*n),
        ExprValue::Text(t) => JsonValue::String(t.to_string()),
        ExprValue::Date(d) => crate::json::json_value_from_date(*d),
        ExprValue::Timestamp(t) => crate::json::json_value_from_timestamp(*t),
        ExprValue::Time(t) => JsonValue::String(crate::datetime::format_time(*t)),
        // `TIMESTAMPTZ` の json 化は未対応（Issue #1576 の対象外。fail-closed）。
        ExprValue::TimestampTz(_) => {
            return Err(SqlSurfaceError::FeatureNotSupported {
                detail: "a timestamptz value cannot be converted to json yet".to_string(),
            })
        }
        // `INTERVAL` の json 化は未対応（Issue #1581 の対象外。fail-closed）。
        ExprValue::Interval(_) => {
            return Err(SqlSurfaceError::FeatureNotSupported {
                detail: "an interval value cannot be converted to json yet".to_string(),
            })
        }
        ExprValue::Json(j) => crate::json::parse_jsonb_for_build(j).map_err(json_build_error)?,
        ExprValue::Vector(_) => {
            return Err(SqlSurfaceError::FeatureNotSupported {
                detail: "a vector value cannot be converted to jsonb".to_string(),
            })
        }
        // json（原文保存型）は束縛段で jsonb 関数の引数から弾かれる（42883）ため到達しない。
        ExprValue::JsonText(_) => {
            return Err(SqlSurfaceError::Internal {
                detail: "json text value reached a jsonb function".to_string(),
            })
        }
        // numeric／uuid／bytea／配列の値は束縛段が jsonb 関数の引数から弾く（0A000）ため到達しない
        // （Issue #1591・#1592）。
        ExprValue::Numeric(_)
        | ExprValue::Uuid(_)
        | ExprValue::Bytes(_)
        | ExprValue::Array(_)
        | ExprValue::Oid(_)
        | ExprValue::Reg(..)
        | ExprValue::Bit(_) => {
            return Err(SqlSurfaceError::FeatureNotSupported {
                detail: "a value produced by CAST cannot be converted to json yet".to_string(),
            })
        }
    })
}

/// `jsonb_build_object` のキーとして値を文字列化する。NULL は `22004`、jsonb（容器・
/// スカラーとも）は `22023`（キーはスカラーのみ）。
fn json_object_key(v: &ExprValue<'_>) -> Result<String, SqlSurfaceError> {
    match v {
        ExprValue::Null => Err(SqlSurfaceError::NullValueNotAllowed {
            detail: "argument of jsonb_build_object key position cannot be null",
        }),
        ExprValue::Text(t) => Ok(t.to_string()),
        ExprValue::Bool(b) => Ok(if *b { "true" } else { "false" }.to_string()),
        ExprValue::Scalar(n) => Ok(crate::json::json_number_key_text(*n)),
        ExprValue::Date(d) => Ok(crate::datetime::format_date(*d)),
        ExprValue::Timestamp(t) => Ok(crate::json::json_timestamp_text(*t)),
        ExprValue::Time(t) => Ok(crate::datetime::format_time(*t)),
        ExprValue::TimestampTz(_) => Err(SqlSurfaceError::FeatureNotSupported {
            detail: "a timestamptz value cannot be converted to json yet".to_string(),
        }),
        ExprValue::Interval(_) => Err(SqlSurfaceError::FeatureNotSupported {
            detail: "an interval value cannot be converted to json yet".to_string(),
        }),
        ExprValue::Numeric(_)
        | ExprValue::Uuid(_)
        | ExprValue::Bytes(_)
        | ExprValue::Array(_)
        | ExprValue::Oid(_)
        | ExprValue::Reg(..)
        | ExprValue::Bit(_) => Err(SqlSurfaceError::FeatureNotSupported {
            detail: "a value produced by CAST cannot be converted to json yet".to_string(),
        }),
        ExprValue::Json(_) | ExprValue::JsonText(_) | ExprValue::Vector(_) => {
            Err(SqlSurfaceError::InvalidParameterValue {
                detail: "key value must be scalar, not array, composite, or json",
            })
        }
    }
}

/// jsonb 関数（[`BoundExpr::JsonFn`]。Issue #1599・TABLE-25）の評価。`typeof`・`array_length`・
/// `extract_path(_text)`・`to_jsonb` は strict（NULL 入力は NULL。`extract_path` はパス要素の
/// NULL も NULL）、`build_*` は値の NULL を JSON の `null` にする。エラーの文言は固定の英語で、
/// 行の値・キーは含めない。
fn eval_json_fn<'a>(
    f: JsonFnKind,
    args: &[BoundExpr],
    id: u64,
    embedding: &'a [f32],
    row_scalars: &'a [Option<ScalarRef<'a>>],
) -> Result<ExprValue<'a>, SqlSurfaceError> {
    let internal = |detail: &str| SqlSurfaceError::Internal {
        detail: detail.to_string(),
    };
    let mut values: Vec<ExprValue<'a>> = Vec::with_capacity(args.len());
    for a in args {
        values.push(eval_with_scalars(a, id, embedding, row_scalars)?);
    }
    match f {
        JsonFnKind::Typeof | JsonFnKind::ArrayLength | JsonFnKind::ToJsonb => {
            let Some(v) = values.first() else {
                return Err(internal("missing function argument at evaluation time"));
            };
            if matches!(v, ExprValue::Null) {
                return Ok(ExprValue::Null);
            }
            match f {
                JsonFnKind::Typeof => {
                    let ExprValue::Json(j) = v else {
                        return Err(internal("jsonb_typeof argument is not a jsonb value"));
                    };
                    let t = crate::json::jsonb_typeof(j).map_err(json_build_error)?;
                    Ok(ExprValue::Text(Cow::Borrowed(t)))
                }
                JsonFnKind::ArrayLength => {
                    let ExprValue::Json(j) = v else {
                        return Err(internal("jsonb_array_length argument is not a jsonb value"));
                    };
                    match crate::json::jsonb_array_length(j) {
                        Ok(n) => Ok(ExprValue::Scalar(n as f64)),
                        Err(crate::json::JsonArrayLengthError::Scalar) => {
                            Err(SqlSurfaceError::InvalidParameterValue {
                                detail: "cannot get array length of a scalar",
                            })
                        }
                        Err(crate::json::JsonArrayLengthError::NotArray) => {
                            Err(SqlSurfaceError::InvalidParameterValue {
                                detail: "cannot get array length of a non-array",
                            })
                        }
                        Err(crate::json::JsonArrayLengthError::Stored(e)) => {
                            Err(json_build_error(e))
                        }
                    }
                }
                _ => {
                    check_json_build_input_size(&values)?;
                    let jv = json_value_from_expr_value(v)?;
                    let text =
                        crate::json::serialize_jsonb_bounded(&jv).map_err(json_build_error)?;
                    Ok(ExprValue::Json(Cow::Owned(text)))
                }
            }
        }
        JsonFnKind::ExtractPath | JsonFnKind::ExtractPathText => {
            let mut iter = values.iter();
            let stored = match iter.next() {
                Some(ExprValue::Json(j)) => j,
                Some(ExprValue::Null) => return Ok(ExprValue::Null),
                _ => return Err(internal("jsonb_extract_path argument is not a jsonb value")),
            };
            let mut path: Vec<Option<String>> = Vec::with_capacity(values.len());
            for v in iter {
                match v {
                    ExprValue::Text(t) => path.push(Some(t.to_string())),
                    ExprValue::Null => return Ok(ExprValue::Null),
                    _ => return Err(internal("jsonb_extract_path path element is not text")),
                }
            }
            let as_text = f == JsonFnKind::ExtractPathText;
            let result =
                crate::json::jsonb_access_path(stored, &path, as_text).map_err(json_build_error)?;
            Ok(match result {
                None => ExprValue::Null,
                Some(t) if as_text => ExprValue::Text(Cow::Owned(t)),
                Some(t) => ExprValue::Json(Cow::Owned(t)),
            })
        }
        JsonFnKind::BuildArray => {
            check_json_build_input_size(&values)?;
            let mut items = Vec::with_capacity(values.len());
            for v in &values {
                items.push(json_value_from_expr_value(v)?);
            }
            let text = crate::json::serialize_jsonb_bounded(&crate::json::JsonValue::Array(items))
                .map_err(json_build_error)?;
            Ok(ExprValue::Json(Cow::Owned(text)))
        }
        JsonFnKind::BuildObject => {
            // 引数個数の検査は PostgreSQL と同じく実行時（空の表では評価されず成功する）。
            if !values.len().is_multiple_of(2) {
                return Err(SqlSurfaceError::InvalidParameterValue {
                    detail: "argument list must have even number of elements",
                });
            }
            // 重複キーは後の値が勝つため、入力総量は出力サイズの下限にならない。先に全キーを
            // 評価して「キー → 最後の値の位置」を確定し（NULL／非スカラーのキーは上書きされる
            // ペアでも拒否する）、最終的に残るエントリだけをサイズ検査・パースする。
            let pairs = values.as_chunks::<2>().0;
            let mut last: std::collections::BTreeMap<String, usize> =
                std::collections::BTreeMap::new();
            for (i, [k, v]) in pairs.iter().enumerate() {
                if matches!(v, ExprValue::Vector(_)) {
                    return Err(SqlSurfaceError::FeatureNotSupported {
                        detail: "a vector value cannot be converted to jsonb".to_string(),
                    });
                }
                last.insert(json_object_key(k)?, i);
            }
            let mut map = std::collections::BTreeMap::new();
            let mut retained = 0usize;
            for (key, i) in last {
                let Some([_, v]) = pairs.get(i) else {
                    return Err(internal("object entry index out of range"));
                };
                let vlen = match v {
                    ExprValue::Text(t) => t.len(),
                    ExprValue::Json(j) => j.len(),
                    _ => 0,
                };
                let entry_len = key.len().saturating_add(vlen);
                retained = retained.saturating_add(entry_len);
                // 最終エントリの総量が上限超過なら、パース前に拒否する。
                if retained > crate::json::MAX_JSON_FIELD_LEN {
                    return Err(SqlSurfaceError::payload_too_large(
                        "jsonb result exceeds the allowed size",
                    ));
                }
                let parsed = json_value_from_expr_value(v)?;
                map.insert(key, (parsed, entry_len));
            }
            let map = map.into_iter().map(|(k, (v, _))| (k, v)).collect();
            let text = crate::json::serialize_jsonb_bounded(&crate::json::JsonValue::Object(map))
                .map_err(json_build_error)?;
            Ok(ExprValue::Json(Cow::Owned(text)))
        }
    }
}

/// 構築系の入力（text・jsonb 引数）のバイト長の総和が jsonb の上限を超えるときは、
/// パース・複製の前に `54000` で拒否する。出力は入力の正規化テキストを含むため総和未満には
/// ならず、正常な結果を誤って拒否することはない（DoS 対策: 引数 32 個ぶんの巨大値の
/// 同時展開を防ぐ）。
fn check_json_build_input_size(values: &[ExprValue<'_>]) -> Result<(), SqlSurfaceError> {
    let mut total = 0usize;
    for v in values {
        let len = match v {
            ExprValue::Text(t) => t.len(),
            ExprValue::Json(j) => j.len(),
            _ => 0,
        };
        total = total.saturating_add(len);
    }
    if total > crate::json::MAX_JSON_FIELD_LEN {
        return Err(SqlSurfaceError::payload_too_large(
            "jsonb result exceeds the allowed size",
        ));
    }
    Ok(())
}
pub fn eval<'a>(
    expr: &BoundExpr,
    id: u64,
    embedding: &'a [f32],
) -> Result<ExprValue<'a>, SqlSurfaceError> {
    eval_with_scalars(expr, id, embedding, &[])
}

/// [`eval`] の行スカラー対応版（Issue #919・SQL-26、§3-7。`DATE`／`TIMESTAMP`
/// 対応は対象ビヘイビア: SQL-26、Issue #920）。`row_scalars` は `schema.columns`
/// と同じ論理列インデックスを持つ行スカラー値（`TEXT`／`DATE`／`TIMESTAMP`）の
/// ビューで、`BoundExpr::TextColumnRef`／`DateColumnRef`／`TimestampColumnRef`
/// の解決に使う。要素は「その行のその列値」を表し、`None` は実 NULL を意味する。
/// 呼び出し元は、式が参照しうる列を事前に `mark_referenced_scalar_columns` で
/// マスクへ反映してから正しくデコードする責務を負う（`sql::scan`／
/// `sql::aggregate`／`sql::group_by`／`sql::exec`／`sql::check_constraint`
/// それぞれの呼び出し元を参照）。`row_scalars` の長さが参照インデックスに
/// 満たない場合（呼び出し元の配線不備）は、実 NULL と取り違えず `Internal` として
/// fail-closed に拒否する。列の型と参照 variant が食い違う場合（束縛段の
/// 不変条件が崩れた場合の保険）も同様に `Internal` とする。[`eval`]（引数 3 個版）
/// は `row_scalars` を空スライスで呼ぶ薄いラッパーとして残す（差分テスト・
/// 列参照を含まない式のみを評価する既存呼び出し元向け）。
pub(crate) fn eval_with_scalars<'a>(
    expr: &BoundExpr,
    id: u64,
    embedding: &'a [f32],
    row_scalars: &'a [Option<ScalarRef<'a>>],
) -> Result<ExprValue<'a>, SqlSurfaceError> {
    match expr {
        BoundExpr::Number(v) => Ok(ExprValue::Scalar(*v)),
        // リテラルの寿命は `expr`（呼び出し元が指定する任意の借用）に紐付き、
        // 戻り値のライフタイム `'a`（`embedding`/`row_scalars` と共有）より
        // 短い場合がありうるため、常に複製して返す（`VectorRef`／列参照の
        // 借用最適化とは異なる）。
        BoundExpr::Text(s) => Ok(ExprValue::Text(Cow::Owned(s.clone()))),
        BoundExpr::Date(d) => Ok(ExprValue::Date(*d)),
        BoundExpr::Timestamp(t) => Ok(ExprValue::Timestamp(*t)),
        BoundExpr::Time(t) => Ok(ExprValue::Time(*t)),
        BoundExpr::TimestampTz(t) => Ok(ExprValue::TimestampTz(*t)),
        BoundExpr::Interval(v) => Ok(ExprValue::Interval(*v)),
        BoundExpr::IntervalColumnRef { index } => match row_scalars.get(*index) {
            None => Err(SqlSurfaceError::Internal {
                detail: "INTERVAL column reference is outside the decoded row scalar view"
                    .to_string(),
            }),
            Some(None) => Ok(ExprValue::Null),
            Some(Some(ScalarRef::Interval(v))) => Ok(ExprValue::Interval(*v)),
            Some(Some(_)) => Err(SqlSurfaceError::Internal {
                detail: "INTERVAL column reference resolved to a non-INTERVAL row scalar value"
                    .to_string(),
            }),
        },
        BoundExpr::TimestampTzColumnRef { index } => match row_scalars.get(*index) {
            None => Err(SqlSurfaceError::Internal {
                detail: "TIMESTAMPTZ column reference is outside the decoded row scalar view"
                    .to_string(),
            }),
            Some(None) => Ok(ExprValue::Null),
            Some(Some(ScalarRef::TimestampTz(t))) => Ok(ExprValue::TimestampTz(*t)),
            Some(Some(_)) => Err(SqlSurfaceError::Internal {
                detail:
                    "TIMESTAMPTZ column reference resolved to a non-TIMESTAMPTZ row scalar value"
                        .to_string(),
            }),
        },
        BoundExpr::TextColumnRef { index } => match row_scalars.get(*index) {
            None => Err(SqlSurfaceError::Internal {
                detail: "TEXT column reference is outside the decoded row scalar view".to_string(),
            }),
            Some(None) => Ok(ExprValue::Null),
            Some(Some(v)) => match v.as_text() {
                Some(s) => Ok(ExprValue::Text(Cow::Borrowed(s))),
                None => Err(SqlSurfaceError::Internal {
                    detail: "TEXT column reference resolved to a non-TEXT row scalar value"
                        .to_string(),
                }),
            },
        },
        BoundExpr::DateColumnRef { index } => match row_scalars.get(*index) {
            None => Err(SqlSurfaceError::Internal {
                detail: "DATE column reference is outside the decoded row scalar view".to_string(),
            }),
            Some(None) => Ok(ExprValue::Null),
            Some(Some(ScalarRef::Date(d))) => Ok(ExprValue::Date(*d)),
            Some(Some(_)) => Err(SqlSurfaceError::Internal {
                detail: "DATE column reference resolved to a non-DATE row scalar value".to_string(),
            }),
        },
        BoundExpr::TimestampColumnRef { index } => match row_scalars.get(*index) {
            None => Err(SqlSurfaceError::Internal {
                detail: "TIMESTAMP column reference is outside the decoded row scalar view"
                    .to_string(),
            }),
            Some(None) => Ok(ExprValue::Null),
            Some(Some(ScalarRef::Timestamp(t))) => Ok(ExprValue::Timestamp(*t)),
            Some(Some(_)) => Err(SqlSurfaceError::Internal {
                detail: "TIMESTAMP column reference resolved to a non-TIMESTAMP row scalar value"
                    .to_string(),
            }),
        },
        BoundExpr::TimeColumnRef { index } => match row_scalars.get(*index) {
            None => Err(SqlSurfaceError::Internal {
                detail: "TIME column reference is outside the decoded row scalar view".to_string(),
            }),
            Some(None) => Ok(ExprValue::Null),
            Some(Some(ScalarRef::Time(t))) => Ok(ExprValue::Time(*t)),
            Some(Some(_)) => Err(SqlSurfaceError::Internal {
                detail: "TIME column reference resolved to a non-TIME row scalar value".to_string(),
            }),
        },
        BoundExpr::ColumnRef { index } => match row_scalars.get(*index) {
            None => Err(SqlSurfaceError::Internal {
                detail: "NUMERIC column reference is outside the decoded row scalar view"
                    .to_string(),
            }),
            Some(None) => Ok(ExprValue::Null),
            Some(Some(v)) => numeric_scalar_from_ref(v).map(ExprValue::Scalar),
        },
        BoundExpr::JsonbColumnRef { index } => match row_scalars.get(*index) {
            None => Err(SqlSurfaceError::Internal {
                detail: "JSONB column reference is outside the decoded row scalar view".to_string(),
            }),
            Some(None) => Ok(ExprValue::Null),
            Some(Some(ScalarRef::Json(text))) => Ok(ExprValue::Json(Cow::Borrowed(text))),
            Some(Some(_)) => Err(SqlSurfaceError::Internal {
                detail: "JSONB column reference resolved to a non-JSON row scalar value"
                    .to_string(),
            }),
        },
        BoundExpr::JsonColumnRef { index } => match row_scalars.get(*index) {
            None => Err(SqlSurfaceError::Internal {
                detail: "JSON column reference is outside the decoded row scalar view".to_string(),
            }),
            Some(None) => Ok(ExprValue::Null),
            Some(Some(ScalarRef::Json(text))) => Ok(ExprValue::JsonText(Cow::Borrowed(text))),
            Some(Some(_)) => Err(SqlSurfaceError::Internal {
                detail: "JSON column reference resolved to a non-JSON row scalar value".to_string(),
            }),
        },
        BoundExpr::Numeric(d) => Ok(ExprValue::Numeric(*d)),
        BoundExpr::DecimalColumnRef { index } => match row_scalars.get(*index) {
            None => Err(SqlSurfaceError::Internal {
                detail: "NUMERIC column reference is outside the decoded row scalar view"
                    .to_string(),
            }),
            Some(None) => Ok(ExprValue::Null),
            Some(Some(ScalarRef::Numeric(d))) => Ok(ExprValue::Numeric(*d)),
            Some(Some(_)) => Err(SqlSurfaceError::Internal {
                detail: "NUMERIC column reference resolved to a non-NUMERIC row scalar value"
                    .to_string(),
            }),
        },
        BoundExpr::BitLiteral(v) => Ok(ExprValue::Bit(v.clone())),
        // BIT 列の参照（Issue #2970・TABLE-48）。所有形へ複製して運ぶ。型の食い違いは fail-closed。
        BoundExpr::BitColumnRef { index } => match row_scalars.get(*index) {
            None => Err(SqlSurfaceError::Internal {
                detail: "BIT column reference is outside the decoded row scalar view".to_string(),
            }),
            Some(None) => Ok(ExprValue::Null),
            Some(Some(ScalarRef::Bit(r))) => {
                r.to_owned_value()
                    .map(ExprValue::Bit)
                    .map_err(|_| SqlSurfaceError::Internal {
                        detail: "BIT column value has an invalid representation".to_string(),
                    })
            }
            Some(Some(_)) => Err(SqlSurfaceError::Internal {
                detail: "BIT column reference resolved to a non-BIT row scalar value".to_string(),
            }),
        },
        // HALFVEC 列の参照（Issue #2015・TABLE-46）。f16 を f32 へ広げて運ぶ。型の食い違いは fail-closed。
        BoundExpr::HalfVecColumnRef { index } => match row_scalars.get(*index) {
            None => Err(SqlSurfaceError::Internal {
                detail: "HALFVEC column reference is outside the decoded row scalar view"
                    .to_string(),
            }),
            Some(None) => Ok(ExprValue::Null),
            Some(Some(ScalarRef::HalfVec(body))) => Ok(ExprValue::Vector(Cow::Owned(
                crate::sql::exec::expand_halfvec_bytes(body)?,
            ))),
            Some(Some(_)) => Err(SqlSurfaceError::Internal {
                detail: "HALFVEC column reference resolved to a non-HALFVEC row scalar value"
                    .to_string(),
            }),
        },
        BoundExpr::HalfVecDistance { kind, index, query } => match row_scalars.get(*index) {
            None => Err(SqlSurfaceError::Internal {
                detail: "HALFVEC column reference is outside the decoded row scalar view"
                    .to_string(),
            }),
            Some(None) => Ok(ExprValue::Null),
            Some(Some(ScalarRef::HalfVec(body))) => {
                let row = crate::sql::exec::expand_halfvec_bytes(body)?;
                crate::sql::vector_distance::distance(*kind, &row, query).map(ExprValue::Scalar)
            }
            Some(Some(_)) => Err(SqlSurfaceError::Internal {
                detail: "HALFVEC column reference resolved to a non-HALFVEC row scalar value"
                    .to_string(),
            }),
        },
        BoundExpr::UuidColumnRef { index } => match row_scalars.get(*index) {
            None => Err(SqlSurfaceError::Internal {
                detail: "UUID column reference is outside the decoded row scalar view".to_string(),
            }),
            Some(None) => Ok(ExprValue::Null),
            Some(Some(ScalarRef::Uuid(u))) => Ok(ExprValue::Uuid(*u)),
            Some(Some(_)) => Err(SqlSurfaceError::Internal {
                detail: "UUID column reference resolved to a non-UUID row scalar value".to_string(),
            }),
        },
        BoundExpr::ByteaColumnRef { index } => match row_scalars.get(*index) {
            None => Err(SqlSurfaceError::Internal {
                detail: "BYTEA column reference is outside the decoded row scalar view".to_string(),
            }),
            Some(None) => Ok(ExprValue::Null),
            Some(Some(ScalarRef::Bytes(b))) => Ok(ExprValue::Bytes(Cow::Borrowed(b))),
            Some(Some(_)) => Err(SqlSurfaceError::Internal {
                detail: "BYTEA column reference resolved to a non-BYTEA row scalar value"
                    .to_string(),
            }),
        },
        BoundExpr::ArrayColumnRef { index } => match row_scalars.get(*index) {
            None => Err(SqlSurfaceError::Internal {
                detail: "ARRAY column reference is outside the decoded row scalar view".to_string(),
            }),
            Some(None) => Ok(ExprValue::Null),
            Some(Some(ScalarRef::Array(a))) => {
                a.to_value()
                    .map(ExprValue::Array)
                    .map_err(|_| SqlSurfaceError::Internal {
                        detail: "ARRAY column value could not be decoded".to_string(),
                    })
            }
            Some(Some(_)) => Err(SqlSurfaceError::Internal {
                detail: "ARRAY column reference resolved to a non-ARRAY row scalar value"
                    .to_string(),
            }),
        },
        BoundExpr::BoolColumnRef { index } => match row_scalars.get(*index) {
            None => Err(SqlSurfaceError::Internal {
                detail: "BOOLEAN column reference is outside the decoded row scalar view"
                    .to_string(),
            }),
            Some(None) => Ok(ExprValue::Null),
            Some(Some(ScalarRef::Bool(b))) => Ok(ExprValue::Bool(*b)),
            Some(Some(_)) => Err(SqlSurfaceError::Internal {
                detail: "BOOLEAN column reference resolved to a non-BOOLEAN row scalar value"
                    .to_string(),
            }),
        },
        // 配列コンストラクタ・添字・スライス（TABLE-35・Issue #1602）。評価は `sql::array_expr`。
        BoundExpr::ArrayConstructor { elem, items } => {
            crate::sql::array_expr::eval_array_constructor(*elem, items, id, embedding, row_scalars)
        }
        BoundExpr::ArrayIndex { base, index, .. } => {
            crate::sql::array_expr::eval_array_index(base, index, id, embedding, row_scalars)
        }
        BoundExpr::ArraySlice { base, lo, hi, .. } => crate::sql::array_expr::eval_array_slice(
            base,
            lo.as_deref(),
            hi.as_deref(),
            id,
            embedding,
            row_scalars,
        ),
        // 配列の比較・包含・量化比較（TABLE-35・Issue #1603）。評価は `sql::array_ops`。
        BoundExpr::ArrayCompare { op, lhs, rhs, .. } => {
            crate::sql::array_ops::eval_array_compare(*op, lhs, rhs, id, embedding, row_scalars)
        }
        BoundExpr::ArrayContainment { op, lhs, rhs, .. } => {
            crate::sql::array_ops::eval_array_containment(*op, lhs, rhs, id, embedding, row_scalars)
        }
        BoundExpr::ArrayQuantified {
            op,
            all,
            lhs,
            array,
            ..
        } => crate::sql::array_ops::eval_array_quantified(
            *op,
            *all,
            lhs,
            array,
            id,
            embedding,
            row_scalars,
        ),
        BoundExpr::JsonTextFn(f) => {
            crate::sql::json_fn::eval_json_fn(f, id, embedding, row_scalars)
        }
        BoundExpr::ArrayFn(f) => crate::sql::array_fn::eval_array_fn(f, id, embedding, row_scalars),
        BoundExpr::JsonPathFn(f) => {
            crate::sql::jsonpath_fn::eval_jsonpath_fn(f, id, embedding, row_scalars)
        }
        BoundExpr::JsonbLiteral(text) => Ok(ExprValue::Json(Cow::Owned(text.clone()))),
        BoundExpr::JsonAccess { lhs, rhs, as_text } => {
            eval_json_access(lhs, rhs, *as_text, id, embedding, row_scalars)
        }
        BoundExpr::JsonModify { op, lhs, rhs } => {
            eval_json_modify(*op, lhs, rhs, id, embedding, row_scalars)
        }
        BoundExpr::JsonPredicate { op, lhs, rhs } => {
            eval_json_predicate(*op, lhs, rhs, id, embedding, row_scalars)
        }
        BoundExpr::JsonFn { f, args } => eval_json_fn(*f, args, id, embedding, row_scalars),
        BoundExpr::IdRef => id_as_finite_scalar(id).map(ExprValue::Scalar),
        BoundExpr::IdCompare { op, value } => Ok(ExprValue::Bool(id_compare(*op, id, *value))),
        // 相関 `EXISTS`（Issue #1842）。常に真偽（UNKNOWN にならない）。
        BoundExpr::CorrelatedExists(probe) => {
            probe.probe().eval(row_scalars, id).map(ExprValue::Bool)
        }
        // 式の内側の相関スカラー（Issue #1848）。値は所有（プローブ内のセルからの複製）で返す。
        BoundExpr::CorrelatedScalar(leaf) => leaf.eval(row_scalars, id),
        // ベクトルリテラル（SQL-72 (1)・Issue #2011）。束縛時に検証済みの値（長さ上限 64 KiB 以内）を複製して返す。
        BoundExpr::VectorLiteral(v) => Ok(ExprValue::Vector(Cow::Owned(v.to_vec()))),
        BoundExpr::VectorRef => {
            // Issue #352: 行の embedding をそのまま借用する。テーブル `VECTOR` 列の
            // 素通し参照（`WHERE vec_norm(embedding) > x` 等の読み取り経路）では
            // 確保・複製が一切発生しない。新しいベクトルを構築する評価
            // （`vec_div`・vector×scalar 演算）だけが `try_reserve_exact` による
            // fail-closed な確保を行う（下記 `eval_builtin`・`apply_vector_scalar_op`
            // 参照）。呼び出し元が所有データを要する場合は [`into_owned_vector`] で
            // 変換する（確保は投影段など必要な箇所のみへ限定される）。
            //
            // `embedding` が空スライスの行は `VECTOR` 列が NULL（`dim == 0`。
            // 呼び出し元は常に「非 NULL なら実データ・NULL なら空スライス」で
            // 揃えて渡す契約。`sql::scan`・`sql::where_tree`・
            // `sql::check_constraint`・`sql::exec` 参照）であるため、ここで NULL
            // として評価する。`CASE`／`COALESCE` は選ばれない分岐を評価しない
            // （このモジュールの `Case`／`Coalesce` 分岐が短絡する）ため、
            // 実際に選択された枝が `VectorRef` を含む場合にのみ NULL が伝播する
            // （呼び出し元の事前 `references_embedding && dim == 0` ゲートは静的な式木走査で
            // 選択されない分岐まで拾うため置かず、この評価時点の判定に一本化している）。
            if embedding.is_empty() {
                Ok(ExprValue::Null)
            } else {
                Ok(ExprValue::Vector(Cow::Borrowed(embedding)))
            }
        }
        // 距離式（SQL-74 (1)・Issue #2036）。VECTOR 列が NULL の行（embedding が空）は NULL。
        BoundExpr::VectorDistance { kind, query } => {
            if embedding.is_empty() {
                Ok(ExprValue::Null)
            } else {
                crate::sql::vector_distance::distance(*kind, embedding, query)
                    .map(ExprValue::Scalar)
            }
        }
        // INT8VEC 距離式（TABLE-49 (1)(4)・Issue #2953）。行スカラービューの INT8VEC 列を i8 へ戻し、
        // 整数のまま厳密な `kernel::int8_*` で距離を求める。NULL 列は NULL。型の食い違い・範囲外の
        // 列・カーネルエラーは束縛と評価の不変条件違反として `Internal`（値は含めない。fail-closed）。
        BoundExpr::Int8VecDistance { kind, index, query } => match row_scalars.get(*index) {
            None => Err(SqlSurfaceError::Internal {
                detail: "INT8VEC column reference is outside the decoded row scalar view"
                    .to_string(),
            }),
            Some(None) => Ok(ExprValue::Null),
            Some(Some(ScalarRef::Int8Vec(body))) => {
                let row = crate::row_codec::int8vec_bytes_to_values(body);
                int8vec_distance(*kind, &row, query).map(ExprValue::Scalar)
            }
            Some(Some(_)) => Err(SqlSurfaceError::Internal {
                detail: "INT8VEC column reference resolved to a non-INT8VEC row scalar value"
                    .to_string(),
            }),
        },
        BoundExpr::Builtin { f, args } => eval_builtin(*f, args, id, embedding, row_scalars),
        BoundExpr::Binary { op, lhs, rhs } => {
            let l = eval_with_scalars(lhs, id, embedding, row_scalars)?;
            let r = eval_with_scalars(rhs, id, embedding, row_scalars)?;
            eval_binary(*op, l, r)
        }
        BoundExpr::WasmCall { backend, args, .. } => {
            // ABI 固定シグネチャ（bind_call が保証）: args[0] = Vector, args[1] = Scalar。
            // どちらも `TEXT` 型を取らないため `row_scalars` はこの階層では
            // 未使用だが、更に内側の入れ子式（例: `wasm_fn(embedding,
            // length(label))`）が `TextColumnRef` を含みうるため下位呼び出しへは
            // 引き続き渡す（Issue #919・SQL-26）。
            let v_val = match args.first() {
                Some(e) => eval_with_scalars(e, id, embedding, row_scalars)?,
                None => {
                    return Err(SqlSurfaceError::Internal {
                        detail: "missing function argument at evaluation time".to_string(),
                    })
                }
            };
            let s_val = match args.get(1) {
                Some(e) => eval_with_scalars(e, id, embedding, row_scalars)?,
                None => {
                    return Err(SqlSurfaceError::Internal {
                        detail: "missing function argument at evaluation time".to_string(),
                    })
                }
            };
            // WASM UDF は RETURNS NULL ON NULL INPUT として扱う（対象ビヘイビア:
            // SQL-26。Issue #921）: いずれかの引数が NULL ならバックエンドを一切
            // 呼ばず NULL を返す。ABI（`(Vector, Scalar) -> Scalar`）に NULL を
            // 表現する値が無いため、NULL をバックエンド越しに送らない判断。
            if matches!(v_val, ExprValue::Null) || matches!(s_val, ExprValue::Null) {
                return Ok(ExprValue::Null);
            }
            let v = match v_val {
                ExprValue::Vector(v) => v,
                _ => {
                    return Err(SqlSurfaceError::Internal {
                        detail: "function argument type mismatch at evaluation time".to_string(),
                    })
                }
            };
            let s = match s_val {
                ExprValue::Scalar(s) => s,
                _ => {
                    return Err(SqlSurfaceError::Internal {
                        detail: "function argument type mismatch at evaluation time".to_string(),
                    })
                }
            };
            // バックエンドの失敗は `map_wasm_call_error` で SQLSTATE へ写像する
            // （上限超過は `54000`、それ以外のトラップは `22000`。行値・テナント情報を
            // 含まない固定文言。EXT-6／EXT-9 の強制中断は文単位のエラーへ収束し、
            // プロセスは生存する）。
            let result = backend
                .call_vector_scalar(&v, s)
                .map_err(map_wasm_call_error)?;
            finite_scalar(result, "wasm udf")
        }
        BoundExpr::Null => Ok(ExprValue::Null),
        // Issue #919・SQL-26 と Issue #921・SQL-26 の合流点: `CASE`／
        // `COALESCE`／`NULLIF` の分岐は `row_scalars` を持つ `eval_with_scalars`
        // で再帰する（引数 3 個版の `eval` は `row_scalars` を常に空スライスへ
        // 縮退させるため、`COALESCE(LOWER(text_col), 'x')` のように分岐が
        // `TextColumnRef` を含む式で誤った `Internal` 拒否になっていた）。
        BoundExpr::Case { whens, else_result } => {
            for (cond, result) in whens {
                match eval_with_scalars(cond, id, embedding, row_scalars)? {
                    ExprValue::Bool(true) => {
                        return eval_with_scalars(result, id, embedding, row_scalars)
                    }
                    ExprValue::Bool(false) | ExprValue::Null => continue,
                    _ => {
                        return Err(SqlSurfaceError::Internal {
                            detail: "CASE condition did not evaluate to boolean".to_string(),
                        })
                    }
                }
            }
            eval_with_scalars(else_result, id, embedding, row_scalars)
        }
        BoundExpr::Coalesce(args) => {
            for a in args {
                match eval_with_scalars(a, id, embedding, row_scalars)? {
                    ExprValue::Null => continue,
                    other => return Ok(other),
                }
            }
            Ok(ExprValue::Null)
        }
        BoundExpr::MinMax { op, args } => {
            // PostgreSQL と同じく短絡せず全引数を評価する（評価エラーは伝播する）。
            let mut values = Vec::with_capacity(args.len());
            for a in args {
                values.push(eval_with_scalars(a, id, embedding, row_scalars)?);
            }
            fold_min_max(*op, values)
        }
        BoundExpr::NullIf { lhs, rhs } => {
            let l = eval_with_scalars(lhs, id, embedding, row_scalars)?;
            let r = eval_with_scalars(rhs, id, embedding, row_scalars)?;
            eval_nullif(l, r)
        }
        BoundExpr::IsDistinctFrom { negated, lhs, rhs } => {
            let l = eval_with_scalars(lhs, id, embedding, row_scalars)?;
            let r = eval_with_scalars(rhs, id, embedding, row_scalars)?;
            eval_is_distinct_from(*negated, l, r)
        }
        BoundExpr::RegexMatch {
            negated,
            lhs,
            compiled,
            ..
        } => {
            let l = eval_with_scalars(lhs, id, embedding, row_scalars)?;
            match (l, compiled) {
                // 左辺 NULL・パターン NULL は否定の有無に関わらず NULL（三値論理）。
                (ExprValue::Null, _) | (_, None) => Ok(ExprValue::Null),
                (ExprValue::Text(s), Some(re)) => {
                    let m = re.is_match(&s).map_err(SqlSurfaceError::Regex)?;
                    Ok(ExprValue::Bool(m != *negated))
                }
                // 束縛段が TEXT 型を保証するため到達しない。fail-closed。
                _ => Err(SqlSurfaceError::Internal {
                    detail: "regular expression operand did not evaluate to text".to_string(),
                }),
            }
        }
        BoundExpr::Like {
            lhs,
            pattern,
            negated,
        } => match eval_with_scalars(lhs, id, embedding, row_scalars)? {
            // 左辺 NULL は否定の有無に関わらず NULL（三値論理。WHERE は真の行だけ通す）。
            ExprValue::Null => Ok(ExprValue::Null),
            ExprValue::Text(s) => Ok(ExprValue::Bool(pattern.matches(&s) != *negated)),
            // 束縛段が TEXT 型を保証するため到達しない。fail-closed。
            _ => Err(SqlSurfaceError::Internal {
                detail: "LIKE operand did not evaluate to text".to_string(),
            }),
        },
    }
}

/// `IS [NOT] DISTINCT FROM` を値ベースで評価する（対象ビヘイビア: SQL-54。Issue #1783）。
/// 両辺とも NULL なら「区別なし」、片側だけ NULL なら「区別あり」、両辺とも非 NULL なら
/// `=` の否定。結果は常に `Bool`（NULL を返さない）。`eval_binary` は入口で NULL を伝播する
/// ため、NULL 判定は必ずその呼び出しの前に行う。
pub(crate) fn eval_is_distinct_from<'a>(
    negated: bool,
    l: ExprValue<'a>,
    r: ExprValue<'a>,
) -> Result<ExprValue<'a>, SqlSurfaceError> {
    let distinct = match (matches!(l, ExprValue::Null), matches!(r, ExprValue::Null)) {
        (true, true) => false,
        (true, false) | (false, true) => true,
        (false, false) => match eval_binary(BinOp::Eq, l, r)? {
            ExprValue::Bool(eq) => !eq,
            _ => {
                return Err(SqlSurfaceError::Internal {
                    detail: "IS DISTINCT FROM comparison did not yield a boolean".to_string(),
                })
            }
        },
    };
    Ok(ExprValue::Bool(distinct != negated))
}

/// `GREATEST`／`LEAST` の畳み込み評価（対象ビヘイビア: SQL-65 ポインタ。Issue #1909）。
/// `eval_with_scalars` の `BoundExpr::MinMax` 腕から呼ばれる（バイトコード経路は部分木ごと
/// 木評価へ委ねるため実装は 1 箇所）。NULL は無視し、全引数 NULL なら NULL を返す。
/// 比較は既存の比較演算（[`eval_binary`]）に任せ、同値のときは先に現れた値を残す。
/// 比較結果が真偽値で返らないのは束縛段の不変条件が崩れた場合だけで、`Internal` で拒否する。
fn fold_min_max<'a>(
    op: MinMaxOp,
    values: Vec<ExprValue<'a>>,
) -> Result<ExprValue<'a>, SqlSurfaceError> {
    let cmp = match op {
        MinMaxOp::Greatest => BinOp::Gt,
        MinMaxOp::Least => BinOp::Lt,
    };
    let mut acc: Option<ExprValue<'a>> = None;
    for cand in values {
        if matches!(cand, ExprValue::Null) {
            continue;
        }
        acc = Some(match acc {
            None => cand,
            // 浮動小数（REAL／DOUBLE は `Scalar`）は集約 MIN/MAX と同じ `total_cmp` の全順序で
            // 比較する。`>`／`<` は NaN を含むと常に偽で結果が引数順に依存するため使わない。
            Some(ExprValue::Scalar(cur)) if matches!(cand, ExprValue::Scalar(_)) => {
                let ExprValue::Scalar(c) = cand else {
                    unreachable!("guarded by matches!")
                };
                let better = match op {
                    MinMaxOp::Greatest => c.total_cmp(&cur).is_gt(),
                    MinMaxOp::Least => c.total_cmp(&cur).is_lt(),
                };
                ExprValue::Scalar(if better { c } else { cur })
            }
            Some(cur) => match eval_binary(cmp, cand.clone(), cur.clone())? {
                ExprValue::Bool(true) => cand,
                ExprValue::Bool(false) => cur,
                _ => {
                    return Err(SqlSurfaceError::Internal {
                        detail: "GREATEST/LEAST comparison did not evaluate to boolean".to_string(),
                    })
                }
            },
        });
    }
    Ok(acc.unwrap_or(ExprValue::Null))
}

/// `NULLIF(lhs, rhs)` を値ベースで評価する（`CASE WHEN lhs = rhs THEN NULL ELSE lhs END` と同じ。
/// SQL-26）。再帰 `eval` と `sql::expr_program` のステップ列が共有する。
///
/// - 前提: 束縛段（[`bind_nullif`]）が両辺の型を揃えている。整数の運び手は i128 で比べる。
/// - エラー: 型の食い違いは不変条件違反として `Internal`。運び手を正確に比べられなければ `22003`。
pub(crate) fn eval_nullif<'a>(
    l: ExprValue<'a>,
    r: ExprValue<'a>,
) -> Result<ExprValue<'a>, SqlSurfaceError> {
    match (l, r) {
        (ExprValue::Null, _) => Ok(ExprValue::Null),
        (l, ExprValue::Null) => Ok(l),
        (l, r) if is_int_carrier(&l) || is_int_carrier(&r) => {
            let equal = carrier_compare_operand(&l)? == carrier_compare_operand(&r)?;
            Ok(if equal { ExprValue::Null } else { l })
        }
        (ExprValue::Scalar(a), ExprValue::Scalar(b)) => {
            if a == b {
                Ok(ExprValue::Null)
            } else {
                Ok(ExprValue::Scalar(a))
            }
        }
        // `=` 演算子と同じく TEXT 同士の組を受理する（PostgreSQL 互換。`bind_nullif` 参照）。
        (ExprValue::Text(a), ExprValue::Text(b)) => {
            if a == b {
                Ok(ExprValue::Null)
            } else {
                Ok(ExprValue::Text(a))
            }
        }
        // `=` 演算子と同じく `DATE`／`TIMESTAMP` 同士の組を受理する（`bind_nullif` 参照。
        // `DATE`⋈`TIMESTAMP` は束縛時に昇格済みのためここでは同種同士のみを扱う）。
        (ExprValue::Date(a), ExprValue::Date(b)) => {
            if a == b {
                Ok(ExprValue::Null)
            } else {
                Ok(ExprValue::Date(a))
            }
        }
        (ExprValue::Timestamp(a), ExprValue::Timestamp(b)) => {
            if a == b {
                Ok(ExprValue::Null)
            } else {
                Ok(ExprValue::Timestamp(a))
            }
        }
        (ExprValue::Time(a), ExprValue::Time(b)) => {
            if a == b {
                Ok(ExprValue::Null)
            } else {
                Ok(ExprValue::Time(a))
            }
        }
        // Issue #1576: TIMESTAMPTZ は UTC の時点で比べる（`NULLIF(tstz, tstz)`）。
        (ExprValue::TimestampTz(a), ExprValue::TimestampTz(b)) => {
            if a == b {
                Ok(ExprValue::Null)
            } else {
                Ok(ExprValue::TimestampTz(a))
            }
        }
        _ => Err(SqlSurfaceError::Internal {
            detail: "NULLIF operand type mismatch at evaluation time".to_string(),
        }),
    }
}

/// 組み込み関数を木の再帰評価から呼ぶ経路（引数式を左から順に評価してから
/// [`apply_builtin`] へ委譲する）。`args` の評価順は元の実装（`eval_vector_arg`／
/// `eval_scalar_arg` を順に呼ぶ）と同じ左→右を保つ（評価順に依存するエラー発生
/// 順序を変えないため。`sql_evaluation_order` 等の既存契約に対応）。
fn eval_builtin<'a>(
    f: BuiltinFn,
    args: &[BoundExpr],
    id: u64,
    embedding: &'a [f32],
    row_scalars: &'a [Option<ScalarRef<'a>>],
) -> Result<ExprValue<'a>, SqlSurfaceError> {
    // 参照実装（再帰 `eval`）専用の非ホットパス。ステップ列実行
    // （`sql::expr_program::ExprProgram::eval`）は固定長スタック配列を使う別経路
    // （下記 `apply_builtin` のシグネチャ参照）を通るため、ここでの `Vec` 確保は
    // 行ごとのホットパスには影響しない。
    let mut values: Vec<Option<ExprValue<'a>>> = Vec::with_capacity(args.len());
    for a in args {
        values.push(Some(eval_with_scalars(a, id, embedding, row_scalars)?));
    }
    apply_builtin(f, &mut values)
}

/// 組み込み関数を値ベースで評価する（引数はすでに評価済みの [`ExprValue`] を
/// `&mut [Option<ExprValue>]` スライスで受け取り、式木を再帰評価しない）。
/// [`eval_builtin`]（再帰 `eval` 経由）と `sql::expr_program::ExprProgram::eval`
/// （`ExprStep::Builtin`。明示スタックから arity 分 pop した値を、行ループの外で
/// 確保済みの固定長配列へ積んで渡す。追加 `Vec`
/// 確保の排除）の両方が本関数を共有することで、0 除算・非有限値（`f64`/`f32`
/// 双方）の fail-closed 契約（`22000`）と `try_reserve_exact` による確保失敗時の
/// `54000` 写像を 1 箇所に保つ（Issue #353）。引数はスライスの `Option::take`
/// で所有権を抜き取る（[`take_vector_arg`]・[`take_scalar_arg`]）ため、呼び出し元
/// が `Vec` を所有している必要はない。`args` の要素数が [`builtin_signature`] の
/// arity と不一致な場合（束縛段の不変条件が崩れた場合の保険）は `Internal` として
/// 拒否する。
pub(crate) fn apply_builtin<'a>(
    f: BuiltinFn,
    args: &mut [Option<ExprValue<'a>>],
) -> Result<ExprValue<'a>, SqlSurfaceError> {
    // 組み込み関数は strict 関数として扱う（対象ビヘイビア: SQL-26。Issue #921）:
    // いずれかの引数が NULL なら NULL を返す。残りの引数のスロットは未使用のまま
    // 破棄してよい（呼び出し元はこの 1 回の呼び出し後にスロットを再利用しない）。
    // `CONCAT`（Issue #919・SQL-26、AC2）だけは例外で、NULL を空文字として扱い
    // 常に非 NULL を返す唯一の組み込み関数のため、この一律 strict ガードでは
    // なく後段の `BuiltinFn::Concat2` 自身の分岐（`take_text_or_null_arg` の
    // `unwrap_or(Cow::Borrowed(""))`）に NULL 処理を委ねる（origin/main（Issue
    // #921）取り込み時、この一律ガードが先に働き `CONCAT` の非 strict 契約を
    // 踏みつぶしていたため是正）。
    if f != BuiltinFn::Concat2 && args.iter().any(|a| matches!(a, Some(ExprValue::Null))) {
        return Ok(ExprValue::Null);
    }
    match f {
        // 距離関数（SQL-72 (1)・Issue #2011）。NULL は上の strict ガードで返済み。
        BuiltinFn::L2Distance
        | BuiltinFn::CosineDistance
        | BuiltinFn::InnerProduct
        | BuiltinFn::L1Distance => {
            let a = take_vector_arg(args, 0)?;
            let b = take_vector_arg(args, 1)?;
            crate::sql::vector_distance::distance_fn(f, &a, &b).map(ExprValue::Scalar)
        }
        BuiltinFn::VecNorm => {
            let v = take_vector_arg(args, 0)?;
            let sum_sq: f64 = v.iter().map(|&x| (x as f64) * (x as f64)).sum();
            let norm = sum_sq.sqrt();
            finite_scalar(norm, "vec_norm")
        }
        BuiltinFn::VectorDims => {
            let v = take_vector_arg(args, 0)?;
            Ok(ExprValue::Scalar(crate::sql::vector_shape_fn::dims(&v)))
        }
        BuiltinFn::BinaryQuantize => {
            let v = take_vector_arg(args, 0)?;
            crate::sql::vector_shape_fn::binary_quantize(&v).map(ExprValue::Bit)
        }
        BuiltinFn::HammingDistance | BuiltinFn::JaccardDistance => {
            crate::sql::bit_distance::bit_distance_fn(f, args).map(ExprValue::Scalar)
        }
        BuiltinFn::L2Normalize => {
            let v = take_vector_arg(args, 0)?;
            Ok(ExprValue::Vector(Cow::Owned(
                crate::sql::vector_shape_fn::l2_normalize(&v)?,
            )))
        }
        BuiltinFn::Subvector => {
            let v = take_vector_arg(args, 0)?;
            let start = take_scalar_arg(args, 1)?;
            let count = take_scalar_arg(args, 2)?;
            Ok(ExprValue::Vector(Cow::Owned(
                crate::sql::vector_shape_fn::subvector(&v, start, count)?,
            )))
        }
        BuiltinFn::VecSum => {
            let v = take_vector_arg(args, 0)?;
            let sum: f64 = v.iter().map(|&x| x as f64).sum();
            finite_scalar(sum, "vec_sum")
        }
        BuiltinFn::VecDiv => {
            let v = take_vector_arg(args, 0)?;
            let s = take_scalar_arg(args, 1)?;
            if s == 0.0 {
                return Err(SqlSurfaceError::division_by_zero("vec_div"));
            }
            // `vec_div` は成分ごとに新しい値を作る（借用元をそのまま流用できない）
            // ため、ここでは Issue #352 の限定どおり `try_reserve_exact` による
            // fail-closed な新規確保を維持する。
            let mut out: Vec<f32> = Vec::new();
            out.try_reserve_exact(v.len()).map_err(|_| {
                SqlSurfaceError::payload_too_large("vec_div result exceeds available memory")
            })?;
            for x in v.iter() {
                let r = (*x as f64) / s;
                if !r.is_finite() {
                    return Err(SqlSurfaceError::numeric_out_of_range(
                        "vec_div: result is not finite",
                    ));
                }
                // f64 では有限でも `f32` へキャストした結果が `f32::MAX` を超えて
                // Infinity 化しうる。「非有限値は 22003 で fail-closed」の契約を
                // キャスト後の値にも適用し、結果へ Infinity を流出させない。
                let r32 = r as f32;
                if !r32.is_finite() {
                    return Err(SqlSurfaceError::numeric_out_of_range(
                        "vec_div: result is not finite",
                    ));
                }
                out.push(r32);
            }
            Ok(ExprValue::Vector(Cow::Owned(out)))
        }
        // Issue #919・SQL-26: 文字列スカラー関数群。NULL 伝播規約（AC2）:
        // `CONCAT` 以外は strict（引数のいずれかが NULL なら NULL を返し、
        // `crate::sql::string_fn` の純粋関数を呼び出さない）。`CONCAT` は NULL を
        // 空文字として扱い常に非 NULL を返す。
        BuiltinFn::Lower
        | BuiltinFn::Upper
        | BuiltinFn::Trim
        | BuiltinFn::Reverse
        | BuiltinFn::Initcap => match take_text_or_null_arg(args, 0)? {
            None => Ok(ExprValue::Null),
            Some(s) => {
                let out = match f {
                    BuiltinFn::Lower => string_fn::lower(&s)?,
                    BuiltinFn::Upper => string_fn::upper(&s)?,
                    BuiltinFn::Trim => string_fn::trim(&s)?,
                    BuiltinFn::Reverse => string_fn::reverse(&s)?,
                    BuiltinFn::Initcap => string_fn::initcap(&s)?,
                    _ => unreachable!("guarded by outer match arm"),
                };
                Ok(ExprValue::Text(Cow::Owned(out)))
            }
        },
        // Issue #1905・SQL-65: strict（NULL 入力は NULL）。
        BuiltinFn::Md5 => match take_text_or_null_arg(args, 0)? {
            None => Ok(ExprValue::Null),
            Some(s) => Ok(ExprValue::Text(Cow::Owned(string_fn::md5(&s)))),
        },
        BuiltinFn::Length => match take_text_or_null_arg(args, 0)? {
            None => Ok(ExprValue::Null),
            Some(s) => finite_scalar(string_fn::length(&s), "length"),
        },
        BuiltinFn::Left | BuiltinFn::Right => {
            match (
                take_text_or_null_arg(args, 0)?,
                take_scalar_or_null_arg(args, 1)?,
            ) {
                (Some(s), Some(n)) => {
                    let out = if matches!(f, BuiltinFn::Left) {
                        string_fn::left(&s, n)?
                    } else {
                        string_fn::right(&s, n)?
                    };
                    Ok(ExprValue::Text(Cow::Owned(out)))
                }
                _ => Ok(ExprValue::Null),
            }
        }
        BuiltinFn::Substr2 => {
            match (
                take_text_or_null_arg(args, 0)?,
                take_scalar_or_null_arg(args, 1)?,
            ) {
                (Some(s), Some(start)) => {
                    let out = string_fn::substr(&s, start, None)?;
                    Ok(ExprValue::Text(Cow::Owned(out)))
                }
                _ => Ok(ExprValue::Null),
            }
        }
        BuiltinFn::Substr3 => {
            match (
                take_text_or_null_arg(args, 0)?,
                take_scalar_or_null_arg(args, 1)?,
                take_scalar_or_null_arg(args, 2)?,
            ) {
                (Some(s), Some(start), Some(len)) => {
                    let out = string_fn::substr(&s, start, Some(len))?;
                    Ok(ExprValue::Text(Cow::Owned(out)))
                }
                _ => Ok(ExprValue::Null),
            }
        }
        BuiltinFn::Lpad2 | BuiltinFn::Rpad2 => {
            match (
                take_text_or_null_arg(args, 0)?,
                take_scalar_or_null_arg(args, 1)?,
            ) {
                (Some(s), Some(len)) => {
                    let out = if matches!(f, BuiltinFn::Lpad2) {
                        string_fn::lpad(&s, len, " ")?
                    } else {
                        string_fn::rpad(&s, len, " ")?
                    };
                    Ok(ExprValue::Text(Cow::Owned(out)))
                }
                _ => Ok(ExprValue::Null),
            }
        }
        BuiltinFn::Lpad3 | BuiltinFn::Rpad3 => {
            match (
                take_text_or_null_arg(args, 0)?,
                take_scalar_or_null_arg(args, 1)?,
                take_text_or_null_arg(args, 2)?,
            ) {
                (Some(s), Some(len), Some(fill)) => {
                    let out = if matches!(f, BuiltinFn::Lpad3) {
                        string_fn::lpad(&s, len, &fill)?
                    } else {
                        string_fn::rpad(&s, len, &fill)?
                    };
                    Ok(ExprValue::Text(Cow::Owned(out)))
                }
                _ => Ok(ExprValue::Null),
            }
        }
        BuiltinFn::TsHeadline2(limits) | BuiltinFn::TsHeadline3(limits) => {
            let doc = take_text_or_null_arg(args, 0)?;
            let query = take_text_or_null_arg(args, 1)?;
            let options = if matches!(f, BuiltinFn::TsHeadline3(_)) {
                take_text_or_null_arg(args, 2)?
            } else {
                None
            };
            let has_options_arg = matches!(f, BuiltinFn::TsHeadline3(_));
            match (doc, query) {
                (Some(doc), Some(query)) if !has_options_arg || options.is_some() => {
                    let out = string_fn::ts_headline(&doc, &query, options.as_deref(), limits)?;
                    Ok(ExprValue::Text(Cow::Owned(out)))
                }
                _ => Ok(ExprValue::Null),
            }
        }
        BuiltinFn::SplitPart => {
            match (
                take_text_or_null_arg(args, 0)?,
                take_text_or_null_arg(args, 1)?,
                take_scalar_or_null_arg(args, 2)?,
            ) {
                (Some(s), Some(delim), Some(n)) => {
                    let out = string_fn::split_part(&s, &delim, n)?;
                    Ok(ExprValue::Text(Cow::Owned(out)))
                }
                _ => Ok(ExprValue::Null),
            }
        }
        BuiltinFn::TextConcat => {
            // strict: NULL は冒頭の一律ガードで返済み。長さは確保前に検査する（#3276）。
            match (
                take_text_or_null_arg(args, 0)?,
                take_text_or_null_arg(args, 1)?,
            ) {
                (Some(a), Some(b)) => {
                    let out = string_fn::concat_strict(&a, &b)?;
                    Ok(ExprValue::Text(Cow::Owned(out)))
                }
                _ => Ok(ExprValue::Null),
            }
        }
        BuiltinFn::Concat2 => {
            let a = take_text_or_null_arg(args, 0)?.unwrap_or(Cow::Borrowed(""));
            let b = take_text_or_null_arg(args, 1)?.unwrap_or(Cow::Borrowed(""));
            let out = string_fn::concat2(&a, &b)?;
            Ok(ExprValue::Text(Cow::Owned(out)))
        }
        BuiltinFn::Replace => {
            match (
                take_text_or_null_arg(args, 0)?,
                take_text_or_null_arg(args, 1)?,
                take_text_or_null_arg(args, 2)?,
            ) {
                (Some(s), Some(from), Some(to)) => {
                    let out = string_fn::replace(&s, &from, &to)?;
                    Ok(ExprValue::Text(Cow::Owned(out)))
                }
                _ => Ok(ExprValue::Null),
            }
        }
        BuiltinFn::Position => {
            match (
                take_text_or_null_arg(args, 0)?,
                take_text_or_null_arg(args, 1)?,
            ) {
                (Some(haystack), Some(needle)) => {
                    finite_scalar(string_fn::position(&haystack, &needle), "position")
                }
                _ => Ok(ExprValue::Null),
            }
        }
        BuiltinFn::Abs => {
            if let Some(Some(ExprValue::Numeric(d))) = args.first() {
                if d.scale() == 0 {
                    return exact_int_abs(d.unscaled());
                }
            }
            let x = take_scalar_arg(args, 0)?;
            crate::sql::numeric_fn::abs(x).map(ExprValue::Scalar)
        }
        BuiltinFn::Round1 => {
            let x = take_scalar_arg(args, 0)?;
            crate::sql::numeric_fn::round1(x).map(ExprValue::Scalar)
        }
        BuiltinFn::Round2 => {
            let x = take_scalar_arg(args, 0)?;
            let n = take_scalar_arg(args, 1)?;
            crate::sql::numeric_fn::round2(x, n).map(ExprValue::Scalar)
        }
        BuiltinFn::Trunc1 => {
            let x = take_scalar_arg(args, 0)?;
            crate::sql::numeric_fn::trunc1(x).map(ExprValue::Scalar)
        }
        BuiltinFn::Trunc2 => {
            let x = take_scalar_arg(args, 0)?;
            let n = take_scalar_arg(args, 1)?;
            crate::sql::numeric_fn::trunc2(x, n).map(ExprValue::Scalar)
        }
        BuiltinFn::Floor => {
            let x = take_scalar_arg(args, 0)?;
            crate::sql::numeric_fn::floor(x).map(ExprValue::Scalar)
        }
        BuiltinFn::Ceil => {
            let x = take_scalar_arg(args, 0)?;
            crate::sql::numeric_fn::ceil(x).map(ExprValue::Scalar)
        }
        BuiltinFn::Mod => {
            let x = take_scalar_arg(args, 0)?;
            let y = take_scalar_arg(args, 1)?;
            crate::sql::numeric_fn::modulo(x, y).map(ExprValue::Scalar)
        }
        BuiltinFn::Power => {
            let x = take_scalar_arg(args, 0)?;
            let y = take_scalar_arg(args, 1)?;
            crate::sql::numeric_fn::power(x, y).map(ExprValue::Scalar)
        }
        BuiltinFn::Sqrt => {
            let x = take_scalar_arg(args, 0)?;
            crate::sql::numeric_fn::sqrt(x).map(ExprValue::Scalar)
        }
        // Issue #1907・SQL-65: 対数・指数・符号。定義域外は numeric_fn が fail-closed に拒否する。
        BuiltinFn::Ln => {
            let x = take_scalar_arg(args, 0)?;
            crate::sql::numeric_fn::ln(x).map(ExprValue::Scalar)
        }
        BuiltinFn::Log1 => {
            let x = take_scalar_arg(args, 0)?;
            crate::sql::numeric_fn::log10(x).map(ExprValue::Scalar)
        }
        BuiltinFn::Log2 => {
            let b = take_scalar_arg(args, 0)?;
            let x = take_scalar_arg(args, 1)?;
            crate::sql::numeric_fn::log_base(b, x).map(ExprValue::Scalar)
        }
        BuiltinFn::Exp => {
            let x = take_scalar_arg(args, 0)?;
            crate::sql::numeric_fn::exp(x).map(ExprValue::Scalar)
        }
        BuiltinFn::Sign => {
            let x = take_scalar_arg(args, 0)?;
            crate::sql::numeric_fn::sign(x).map(ExprValue::Scalar)
        }
        // 対象ビヘイビア: SQL-26（Issue #920）。`date_part`／`date_trunc` の
        // 実行時引数は `src`（`Timestamp`）1 個のみ（field／unit は束縛済みの
        // `BuiltinFn` ペイロード。§2-4）。
        BuiltinFn::DatePart(field) => {
            let t = take_timestamp_arg(args, 0)?;
            finite_scalar(datetime_fn::date_part(field, t), "date_part")
        }
        BuiltinFn::TimePart(field) => {
            let t = take_time_arg(args, 0)?;
            let v = datetime_fn::time_part(field, t).ok_or_else(|| SqlSurfaceError::Internal {
                detail: "date_part field is not supported for TIME at evaluation time".to_string(),
            })?;
            finite_scalar(v, "date_part")
        }
        BuiltinFn::IntervalPart(field) => {
            let iv = take_interval_arg(args, 0)?;
            let v = datetime_fn::interval_part(field, &iv).ok_or_else(|| {
                SqlSurfaceError::Internal {
                    detail: "date_part field is not supported for INTERVAL at evaluation time"
                        .to_string(),
                }
            })?;
            finite_scalar(v, "date_part")
        }
        BuiltinFn::IntervalTrunc(unit) => {
            let iv = take_interval_arg(args, 0)?;
            datetime_fn::interval_trunc(unit, &iv).map(ExprValue::Interval)
        }
        BuiltinFn::JustifyHours => {
            let iv = take_interval_arg(args, 0)?;
            interval_arith::justify_hours(&iv).map(ExprValue::Interval)
        }
        BuiltinFn::JustifyDays => {
            let iv = take_interval_arg(args, 0)?;
            interval_arith::justify_days(&iv).map(ExprValue::Interval)
        }
        BuiltinFn::JustifyInterval => {
            let iv = take_interval_arg(args, 0)?;
            interval_arith::justify_interval(&iv).map(ExprValue::Interval)
        }
        BuiltinFn::DateTrunc(unit) => {
            let t = take_timestamp_arg(args, 0)?;
            datetime_fn::date_trunc(unit, t).map(ExprValue::Timestamp)
        }
        // Issue #1576・TABLE-33: TIMESTAMPTZ。暦の計算は評価時のセッション TZ で行う。
        BuiltinFn::DatePartTz(field) => {
            let t = take_timestamptz_arg(args, 0)?;
            let v = crate::datetime::with_current_session_time_zone(|tz| {
                datetime_fn::timestamptz_part(field, t, tz)
            })?;
            finite_scalar(v, "date_part")
        }
        BuiltinFn::DateTruncTz(unit) => {
            let t = take_timestamptz_arg(args, 0)?;
            crate::datetime::with_current_session_time_zone(|tz| {
                datetime_fn::timestamptz_trunc(unit, t, tz)
            })
            .map(ExprValue::TimestampTz)
        }
        BuiltinFn::DateTruncTzZone(unit) => {
            let t = take_timestamptz_arg(args, 0)?;
            let zone = resolve_zone_value(args, 1)?;
            datetime_fn::timestamptz_trunc(unit, t, &zone).map(ExprValue::TimestampTz)
        }
        BuiltinFn::TimestampToTstz | BuiltinFn::AtLocalToTstz => {
            let t = take_timestamp_arg(args, 0)?;
            crate::datetime::with_current_session_time_zone(|tz| tz.timestamp_to_timestamptz(t))
                .map(ExprValue::TimestampTz)
                .ok_or_else(datetime_fn::tz_out_of_range)
        }
        BuiltinFn::TstzToTimestamp => {
            let t = take_timestamptz_arg(args, 0)?;
            crate::datetime::with_current_session_time_zone(|tz| tz.timestamptz_to_timestamp(t))
                .map(ExprValue::Timestamp)
                .ok_or_else(datetime_fn::tz_out_of_range)
        }
        BuiltinFn::DateToTstz => {
            let d = take_date_arg(args, 0)?;
            crate::datetime::with_current_session_time_zone(|tz| tz.date_to_timestamptz(d))
                .map(ExprValue::TimestampTz)
                .ok_or_else(datetime_fn::tz_out_of_range)
        }
        BuiltinFn::TstzToDate => {
            let t = take_timestamptz_arg(args, 0)?;
            crate::datetime::with_current_session_time_zone(|tz| tz.timestamptz_to_date(t))
                .map(ExprValue::Date)
                .ok_or_else(datetime_fn::tz_out_of_range)
        }
        BuiltinFn::AtZoneToTstz => {
            let zone = resolve_zone_value(args, 0)?;
            let t = take_timestamp_arg(args, 1)?;
            zone.timestamp_to_timestamptz(t)
                .map(ExprValue::TimestampTz)
                .ok_or_else(datetime_fn::tz_out_of_range)
        }
        BuiltinFn::AtZoneToTimestamp => {
            let zone = resolve_zone_value(args, 0)?;
            let t = take_timestamptz_arg(args, 1)?;
            zone.timestamptz_to_timestamp(t)
                .map(ExprValue::Timestamp)
                .ok_or_else(datetime_fn::tz_out_of_range)
        }
        BuiltinFn::DateToTimestamp => {
            let d = take_date_arg(args, 0)?;
            Ok(ExprValue::Timestamp(datetime_fn::date_to_timestamp(d)))
        }
        BuiltinFn::BpcharToText => match take_text_or_null_arg(args, 0)? {
            None => Ok(ExprValue::Null),
            Some(Cow::Borrowed(s)) => Ok(ExprValue::Text(Cow::Borrowed(s.trim_end_matches(' ')))),
            Some(Cow::Owned(mut s)) => {
                s.truncate(s.trim_end_matches(' ').len());
                Ok(ExprValue::Text(Cow::Owned(s)))
            }
        },
        BuiltinFn::Cast(c) => match args.get_mut(0).and_then(Option::take) {
            Some(v) => crate::sql::cast_value::apply_cast(c, v),
            None => Err(SqlSurfaceError::Internal {
                detail: "missing function argument at evaluation time".to_string(),
            }),
        },
        BuiltinFn::TypedArith(op, kind) => {
            let a = take_scalar_arg(args, 0)?;
            let b = take_scalar_arg(args, 1)?;
            typed_arith(op, kind, a, b).map(ExprValue::Scalar)
        }
        BuiltinFn::ConditionInt8Arith { op, exact } => {
            let a = take_condition_int8_arg(args, 0)?;
            let b = take_condition_int8_arg(args, 1)?;
            let r = int_arith_checked(op, NumericKind::Int8, a, b)?;
            if exact {
                int8_carrier(r)
            } else {
                Ok(ExprValue::Scalar(r as f64))
            }
        }
        BuiltinFn::ExactIntArith(op, kind) => {
            let a = take_exact_int_arg(args, 0)?;
            let b = take_exact_int_arg(args, 1)?;
            exact_int_arith(op, kind, a, b)
        }
        BuiltinFn::ExactIntCompare(op) => {
            let a = take_exact_int_arg(args, 0)?;
            let b = take_exact_int_arg(args, 1)?;
            let result = match op {
                BinOp::Gt => a > b,
                BinOp::Lt => a < b,
                BinOp::Ge => a >= b,
                BinOp::Le => a <= b,
                BinOp::Eq => a == b,
                BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem => {
                    return Err(SqlSurfaceError::Internal {
                        detail: "arithmetic operator in exact integer comparison".to_string(),
                    });
                }
            };
            Ok(ExprValue::Bool(result))
        }
        BuiltinFn::NumericCompare(op) => {
            use std::cmp::Ordering;
            let a = take_decimal_arg(args, 0)?;
            let b = take_decimal_arg(args, 1)?;
            let ord = crate::numeric::cmp_exact(&a, &b);
            let result = match op {
                BinOp::Gt => ord == Ordering::Greater,
                BinOp::Lt => ord == Ordering::Less,
                BinOp::Ge => ord != Ordering::Less,
                BinOp::Le => ord != Ordering::Greater,
                BinOp::Eq => ord == Ordering::Equal,
                BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem => {
                    return Err(SqlSurfaceError::Internal {
                        detail: "arithmetic operator in numeric comparison".to_string(),
                    });
                }
            };
            Ok(ExprValue::Bool(result))
        }
        BuiltinFn::OidCompare(op) => {
            let (Some(Some(ExprValue::Oid(a))), Some(Some(ExprValue::Oid(b)))) =
                (args.first(), args.get(1))
            else {
                return Err(SqlSurfaceError::Internal {
                    detail: "oid comparison argument type mismatch".to_string(),
                });
            };
            let ord = a.cmp(b);
            let result = match op {
                BinOp::Gt => ord.is_gt(),
                BinOp::Lt => ord.is_lt(),
                BinOp::Ge => ord.is_ge(),
                BinOp::Le => ord.is_le(),
                BinOp::Eq => ord.is_eq(),
                BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem => {
                    return Err(SqlSurfaceError::Internal {
                        detail: "arithmetic operator in oid comparison".to_string(),
                    });
                }
            };
            Ok(ExprValue::Bool(result))
        }
        BuiltinFn::NumericArith(op) => {
            let a = take_decimal_arg(args, 0)?;
            let b = take_decimal_arg(args, 1)?;
            numeric_arith_eval(op, &a, &b).map(ExprValue::Numeric)
        }
        BuiltinFn::NumericFn(kind) => {
            let x = take_decimal_arg(args, 0)?;
            numeric_fn_eval(kind, &x, args).map(ExprValue::Numeric)
        }
        // SQL-37（Issue #1586）: 評価のたびに壁時計を読む（束縛時に定数化しない）。
        BuiltinFn::ClockTimestamp => time_fn::now_micros().map(ExprValue::Timestamp),
        // Issue #2190: 照合付きの TEXT 比較。等値は deterministic な照合でバイト列の等値と
        // 一致するためそのまま比較し、順序比較だけ照合の比較器を使う。
        BuiltinFn::TextCompare(op, collation) => {
            let a = take_text_or_null_arg(args, 0)?;
            let b = take_text_or_null_arg(args, 1)?;
            match (a, b) {
                (Some(a), Some(b)) => {
                    let ord = collation.compare(a.as_bytes(), b.as_bytes());
                    let result = match op {
                        BinOp::Gt => ord.is_gt(),
                        BinOp::Lt => ord.is_lt(),
                        BinOp::Ge => ord.is_ge(),
                        BinOp::Le => ord.is_le(),
                        BinOp::Eq => a == b,
                        BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem => {
                            return Err(SqlSurfaceError::Internal {
                                detail: "non-comparison operator in collated comparison"
                                    .to_string(),
                            });
                        }
                    };
                    Ok(ExprValue::Bool(result))
                }
                _ => Ok(ExprValue::Null),
            }
        }
    }
}

/// f64 で運ばれる整数値の厳密性の上限（2^53）。
const TYPED_INT_EXACT_MAX: i64 = 1 << 53;

/// [`BuiltinFn::TypedArith`] の評価本体（Issue #1539・SQL-42）。`Int4`／`Int8` は
/// オペランドを i64 へ戻して `checked_*` で計算し、溢れは `22003`、0 除算は `22012`。
/// 整数除算は 0 方向への切り捨て（PostgreSQL と同じ）。`Float4` は f64 で 1 演算して
/// から f32 へ丸め、非有限・アンダーフローを `22003` にする。オペランドが整数でない・
/// 2^53 を超える場合は束縛段の不変条件違反として `Internal`（fail-closed。panic しない）。
fn typed_arith(op: BinOp, kind: NumericKind, a: f64, b: f64) -> Result<f64, SqlSurfaceError> {
    match kind {
        NumericKind::Int2 | NumericKind::Int4 | NumericKind::Int8 => {
            let (x, y) = (exact_int(a)?, exact_int(b)?);
            let r = int_arith_checked(op, kind, i128::from(x), i128::from(y))?;
            // f64 で運ぶ投影経路は 2^53 を超える結果を正確に保てないため bigint も 2^53 で打ち切る。
            if kind == NumericKind::Int8 && r.unsigned_abs() > TYPED_INT_EXACT_MAX as u128 {
                return Err(SqlSurfaceError::numeric_out_of_range("bigint out of range"));
            }
            Ok(r as f64)
        }
        NumericKind::Float4 => {
            let r = match op {
                BinOp::Add => a + b,
                BinOp::Sub => a - b,
                BinOp::Mul => a * b,
                BinOp::Div => {
                    if b == 0.0 {
                        return Err(SqlSurfaceError::division_by_zero("/"));
                    }
                    a / b
                }
                // PG の `%` は float4 を受け付けない。束縛段（`rem_operator_error`）が 42883 で
                // 拒否するため到達しない不変条件（fail-closed）。
                BinOp::Rem => {
                    return Err(SqlSurfaceError::Internal {
                        detail: "remainder operator on a float kind in typed arithmetic"
                            .to_string(),
                    });
                }
                BinOp::Gt | BinOp::Lt | BinOp::Ge | BinOp::Le | BinOp::Eq => {
                    return Err(SqlSurfaceError::Internal {
                        detail: "comparison operator in typed arithmetic evaluation".to_string(),
                    });
                }
            };
            let r32 = r as f32;
            let underflow = r32 == 0.0 && r != 0.0 && matches!(op, BinOp::Mul | BinOp::Div);
            if !r32.is_finite() || underflow {
                return Err(SqlSurfaceError::numeric_out_of_range("real out of range"));
            }
            Ok(f64::from(r32))
        }
    }
}

/// [`BuiltinFn::ConditionInt8Arith`] の被演算子を取り出す。`Numeric` は入れ子の同じ演算の正確な中間値、
/// `Scalar` は f64 で運ばれた整数（2^53 を超えて近似になった値を含む）。整数でない・`bigint` の範囲を
/// 大きく超える値は束縛段の不変条件違反として `Internal`。
fn take_condition_int8_arg(
    args: &mut [Option<ExprValue<'_>>],
    idx: usize,
) -> Result<i128, SqlSurfaceError> {
    match args.get_mut(idx).and_then(Option::take) {
        Some(ExprValue::Numeric(d)) if d.scale() == 0 => Ok(d.unscaled()),
        Some(ExprValue::Scalar(v))
            if v.is_finite() && v.fract() == 0.0 && v.abs() <= 18_446_744_073_709_551_616.0 =>
        {
            Ok(v as i128)
        }
        _ => Err(SqlSurfaceError::Internal {
            detail: "bigint arithmetic received a non-integer operand".to_string(),
        }),
    }
}

/// 整数算術の共有コア（Issue #2881。[`typed_arith`] と [`exact_int_arith`] が共有し意味論を分岐させない）。
/// 0 除算は `22012`、整数除算は 0 方向の切り捨て、結果が種別の範囲（int2／int4／int8）外なら `22003`。
fn int_arith_checked(
    op: BinOp,
    kind: NumericKind,
    x: i128,
    y: i128,
) -> Result<i128, SqlSurfaceError> {
    let label = match kind {
        NumericKind::Int2 => "smallint out of range",
        NumericKind::Int4 => "integer out of range",
        _ => "bigint out of range",
    };
    let out_of_range = || SqlSurfaceError::numeric_out_of_range(label);
    let r = match op {
        BinOp::Add => x.checked_add(y),
        BinOp::Sub => x.checked_sub(y),
        BinOp::Mul => x.checked_mul(y),
        BinOp::Div => {
            if y == 0 {
                return Err(SqlSurfaceError::division_by_zero("/"));
            }
            x.checked_div(y)
        }
        // 符号は被除数に従う。`i64::MIN % -1` は i128 で計算するため 0（PG も 0）。
        BinOp::Rem => {
            if y == 0 {
                return Err(SqlSurfaceError::division_by_zero("%"));
            }
            x.checked_rem(y)
        }
        BinOp::Gt | BinOp::Lt | BinOp::Ge | BinOp::Le | BinOp::Eq => {
            return Err(SqlSurfaceError::Internal {
                detail: "comparison operator in typed arithmetic evaluation".to_string(),
            });
        }
    }
    .ok_or_else(out_of_range)?;
    let in_range = match kind {
        NumericKind::Int2 => i16::try_from(r).is_ok(),
        NumericKind::Int4 => i32::try_from(r).is_ok(),
        _ => i64::try_from(r).is_ok(),
    };
    if in_range {
        Ok(r)
    } else {
        Err(out_of_range())
    }
}

/// [`BuiltinFn::ExactIntArith`] の評価本体（Issue #2881）。結果が 2^53 以内なら `Scalar`、超えれば
/// scale 0 の `Numeric`（運び手）で返す。浮動小数の種別は束縛段が挿入しない（不変条件違反は `Internal`）。
fn exact_int_arith(
    op: BinOp,
    kind: NumericKind,
    a: i128,
    b: i128,
) -> Result<ExprValue<'static>, SqlSurfaceError> {
    if kind == NumericKind::Float4 {
        return Err(SqlSurfaceError::Internal {
            detail: "exact integer arithmetic received a float kind".to_string(),
        });
    }
    // +2^63 は `bigint` に無いため、切り捨てて別の整数にしない。`0 - 9223372036854775808` は
    // 束縛段が置き換えるのでここへ届かない。
    let leaf_max = i128::from(EXACT_INT_LEAF_MAX);
    if a == leaf_max || b == leaf_max {
        return Err(SqlSurfaceError::numeric_out_of_range("bigint out of range"));
    }
    int8_carrier(int_arith_checked(op, kind, a, b)?)
}

/// 整数を、2^53 以内なら `Scalar`、超えれば scale 0 の `Numeric`（運び手）にする。
fn int8_carrier(r: i128) -> Result<ExprValue<'static>, SqlSurfaceError> {
    if r.unsigned_abs() <= TYPED_INT_EXACT_MAX as u128 {
        Ok(ExprValue::Scalar(r as f64))
    } else {
        crate::numeric::Decimal::from_parts(r, 0)
            .map(ExprValue::Numeric)
            .map_err(|_| SqlSurfaceError::numeric_out_of_range("bigint out of range"))
    }
}

/// 整数モードの運び手（scale 0 の `Numeric`。2^53 を超える整数）かどうか。
pub(crate) fn is_int_carrier(v: &ExprValue<'_>) -> bool {
    matches!(v, ExprValue::Numeric(d) if d.scale() == 0)
}

/// 型の食い違いのエラー。整数の運び手が f64 前提の位置に届いた場合は、丸めず `22003`。
/// それ以外は束縛段の不変条件違反（`Internal`）。
fn operand_mismatch(carrier: bool, detail: &str) -> SqlSurfaceError {
    if carrier {
        SqlSurfaceError::numeric_out_of_range("constant expression loses integer precision")
    } else {
        SqlSurfaceError::Internal {
            detail: detail.to_string(),
        }
    }
}

/// 整数の運び手の `abs`。`i64::MIN` は `22003`。`bigint` を超える値（2^63 の葉）は
/// そのまま通し、呼び出し元の値域検査に任せる。
fn exact_int_abs(v: i128) -> Result<ExprValue<'static>, SqlSurfaceError> {
    let out_of_range = || SqlSurfaceError::numeric_out_of_range("bigint out of range");
    if v == i128::from(i64::MIN) {
        return Err(out_of_range());
    }
    let abs = v.checked_abs().ok_or_else(out_of_range)?;
    crate::numeric::Decimal::from_parts(abs, 0)
        .map(ExprValue::Numeric)
        .map_err(|_| out_of_range())
}

/// 運び手を含む比較の被演算子を i128 にする。小数・2^53 超の f64 は正確に比べられないため
/// `22003`。
fn carrier_compare_operand(v: &ExprValue<'_>) -> Result<i128, SqlSurfaceError> {
    match v {
        ExprValue::Numeric(d) if d.scale() == 0 => Ok(d.unscaled()),
        ExprValue::Scalar(x) if x.fract() == 0.0 && x.abs() <= TYPED_INT_EXACT_MAX as f64 => {
            Ok(*x as i128)
        }
        ExprValue::Scalar(_) => Err(operand_mismatch(true, "")),
        _ => Err(operand_mismatch(
            false,
            "operand type mismatch at evaluation time",
        )),
    }
}

/// `args[idx]` を整数の運び手として i128 で取り出す。`Scalar` は 2^53 以内の整数、`Numeric` は
/// scale 0 の値に限る（束縛段が整数種別の被演算子だけを通す不変条件。破れたら `Internal`）。
fn take_exact_int_arg(
    args: &mut [Option<ExprValue<'_>>],
    idx: usize,
) -> Result<i128, SqlSurfaceError> {
    let mismatch = || SqlSurfaceError::Internal {
        detail: "exact integer operand type mismatch at evaluation time".to_string(),
    };
    match args.get_mut(idx).and_then(Option::take) {
        Some(ExprValue::Scalar(v)) => exact_int(v).map(i128::from),
        Some(ExprValue::Numeric(d)) if d.scale() == 0 => Ok(d.unscaled()),
        Some(_) | None => Err(mismatch()),
    }
}

/// `args[idx]` を `Decimal` として取り出す。`Numeric` はそのまま、`Scalar` は 2^53 以内の整数に限り
/// scale 0 の `Decimal` にする（束縛段が整数種別の被演算子だけを通す不変条件。破れたら `Internal`）。
fn take_decimal_arg(
    args: &mut [Option<ExprValue<'_>>],
    idx: usize,
) -> Result<crate::numeric::Decimal, SqlSurfaceError> {
    match args.get_mut(idx).and_then(Option::take) {
        Some(ExprValue::Numeric(d)) => Ok(d),
        Some(ExprValue::Scalar(v)) => scalar_to_decimal(v),
        Some(_) => Err(SqlSurfaceError::Internal {
            detail: "function argument type mismatch at evaluation time".to_string(),
        }),
        None => Err(SqlSurfaceError::Internal {
            detail: "missing function argument at evaluation time".to_string(),
        }),
    }
}

/// 整数として f64 で運ばれた値（|v| <= 2^53）を scale 0 の `Decimal` へ正確に変換する。
pub(crate) fn scalar_to_decimal(v: f64) -> Result<crate::numeric::Decimal, SqlSurfaceError> {
    exact_int(v).and_then(|i| {
        crate::numeric::Decimal::from_parts(i128::from(i), 0).map_err(|_| {
            SqlSurfaceError::Internal {
                detail: "integer operand could not be converted to numeric".to_string(),
            }
        })
    })
}

/// [`BuiltinFn::NumericFn`] の評価本体。桁あふれ・表現できない桁数 `n` は `22003`（固定の英語文言）。
fn numeric_fn_eval(
    kind: NumericFnKind,
    x: &crate::numeric::Decimal,
    args: &mut [Option<ExprValue<'_>>],
) -> Result<crate::numeric::Decimal, SqlSurfaceError> {
    use crate::numeric::{abs_decimal, floor_ceil_decimal, round_trunc_decimal};
    let digits = |args: &mut [Option<ExprValue<'_>>]| -> Result<i64, SqlSurfaceError> {
        exact_int(take_scalar_arg(args, 1)?)
    };
    let r = match kind {
        NumericFnKind::Abs => abs_decimal(x),
        NumericFnKind::Floor => floor_ceil_decimal(x, false),
        NumericFnKind::Ceil => floor_ceil_decimal(x, true),
        NumericFnKind::Round1 => round_trunc_decimal(x, 0, true),
        NumericFnKind::Trunc1 => round_trunc_decimal(x, 0, false),
        NumericFnKind::Round2 => round_trunc_decimal(x, digits(args)?, true),
        NumericFnKind::Trunc2 => round_trunc_decimal(x, digits(args)?, false),
    };
    r.map_err(|_| SqlSurfaceError::numeric_out_of_range("numeric field overflow"))
}

/// [`BuiltinFn::NumericArith`] の評価本体。桁あふれは `22003`、0 除算は `22012`（固定の英語文言）。
fn numeric_arith_eval(
    op: BinOp,
    a: &crate::numeric::Decimal,
    b: &crate::numeric::Decimal,
) -> Result<crate::numeric::Decimal, SqlSurfaceError> {
    use crate::numeric::{decimal_arith, DecimalArithError, DecimalOp};
    let dop = match op {
        BinOp::Add => DecimalOp::Add,
        BinOp::Sub => DecimalOp::Sub,
        BinOp::Mul => DecimalOp::Mul,
        BinOp::Div => DecimalOp::Div,
        BinOp::Rem => DecimalOp::Rem,
        BinOp::Gt | BinOp::Lt | BinOp::Ge | BinOp::Le | BinOp::Eq => {
            return Err(SqlSurfaceError::Internal {
                detail: "comparison operator in numeric arithmetic evaluation".to_string(),
            });
        }
    };
    decimal_arith(dop, a, b).map_err(|e| match e {
        DecimalArithError::DivisionByZero => {
            SqlSurfaceError::division_by_zero(if op == BinOp::Rem { "%" } else { "/" })
        }
        DecimalArithError::OutOfRange => {
            SqlSurfaceError::numeric_out_of_range("numeric field overflow")
        }
    })
}

/// f64 で運ばれた整数値を i64 へ戻す。整数でない・|v| > 2^53 は束縛段の不変条件違反
/// （[`typed_arith`] の呼び出し元は整数型のオペランドしか渡さない）として `Internal`。
pub(crate) fn exact_int(v: f64) -> Result<i64, SqlSurfaceError> {
    if v.is_finite() && v.fract() == 0.0 && v.abs() <= TYPED_INT_EXACT_MAX as f64 {
        Ok(v as i64)
    } else if v.is_finite() && v.fract() == 0.0 {
        // 整数値だが f64 で厳密に運べない大きさ（|v| > 2^53）は、不変条件違反ではなく
        // 値域外として 22003 にする（`%` の被演算子が大きな BIGINT／id を含む場合。Issue #3273）。
        Err(SqlSurfaceError::numeric_out_of_range("bigint out of range"))
    } else {
        Err(SqlSurfaceError::Internal {
            detail: "typed integer arithmetic received a non-integer operand".to_string(),
        })
    }
}

/// `args[idx]` を `Text`（あれば）または `Null`（`ExprValue::Null` だった場合）
/// として取り出す（strict な文字列関数の NULL 伝播（AC2）を呼び出し元で
/// 一様に判定できるようにする共通ヘルパー）。型不一致・欠落は `Internal`。
fn take_text_or_null_arg<'a>(
    args: &mut [Option<ExprValue<'a>>],
    idx: usize,
) -> Result<Option<Cow<'a, str>>, SqlSurfaceError> {
    match args.get_mut(idx).and_then(Option::take) {
        Some(ExprValue::Text(s)) => Ok(Some(s)),
        Some(ExprValue::Null) => Ok(None),
        Some(_) => Err(SqlSurfaceError::Internal {
            detail: "function argument type mismatch at evaluation time".to_string(),
        }),
        None => Err(SqlSurfaceError::Internal {
            detail: "missing function argument at evaluation time".to_string(),
        }),
    }
}

/// [`take_text_or_null_arg`] のスカラー版（`SUBSTR` の `start`/`len` 引数用）。
fn take_scalar_or_null_arg(
    args: &mut [Option<ExprValue<'_>>],
    idx: usize,
) -> Result<Option<f64>, SqlSurfaceError> {
    match args.get_mut(idx).and_then(Option::take) {
        Some(ExprValue::Scalar(s)) => Ok(Some(s)),
        Some(ExprValue::Null) => Ok(None),
        Some(v) => Err(operand_mismatch(
            is_int_carrier(&v),
            "function argument type mismatch at evaluation time",
        )),
        None => Err(SqlSurfaceError::Internal {
            detail: "missing function argument at evaluation time".to_string(),
        }),
    }
}

/// `args[idx]` を `Vector` として取り出す（`Option::take` で所有権を移す。
/// 同一インデックスを 2 度取り出さない呼び出し規約のため、取り出し後の
/// スロットは `None` のまま残る）。型不一致・欠落は `Internal`。
fn take_vector_arg<'a>(
    args: &mut [Option<ExprValue<'a>>],
    idx: usize,
) -> Result<Cow<'a, [f32]>, SqlSurfaceError> {
    match args.get_mut(idx).and_then(Option::take) {
        Some(ExprValue::Vector(v)) => Ok(v),
        Some(_) => Err(SqlSurfaceError::Internal {
            detail: "function argument type mismatch at evaluation time".to_string(),
        }),
        None => Err(SqlSurfaceError::Internal {
            detail: "missing function argument at evaluation time".to_string(),
        }),
    }
}

/// `args[idx]` を `Scalar` として取り出す（[`take_vector_arg`] と対の値ベース
/// 抽出ヘルパー）。
fn take_scalar_arg(args: &mut [Option<ExprValue<'_>>], idx: usize) -> Result<f64, SqlSurfaceError> {
    match args.get_mut(idx).and_then(Option::take) {
        Some(ExprValue::Scalar(s)) => Ok(s),
        Some(v) => Err(operand_mismatch(
            is_int_carrier(&v),
            "function argument type mismatch at evaluation time",
        )),
        None => Err(SqlSurfaceError::Internal {
            detail: "missing function argument at evaluation time".to_string(),
        }),
    }
}

/// `args[idx]` を `Date` として取り出す（[`take_scalar_arg`] と対の値ベース
/// 抽出ヘルパー。対象ビヘイビア: SQL-26。Issue #920）。
fn take_date_arg(args: &mut [Option<ExprValue<'_>>], idx: usize) -> Result<i32, SqlSurfaceError> {
    match args.get_mut(idx).and_then(Option::take) {
        Some(ExprValue::Date(d)) => Ok(d),
        Some(_) => Err(SqlSurfaceError::Internal {
            detail: "function argument type mismatch at evaluation time".to_string(),
        }),
        None => Err(SqlSurfaceError::Internal {
            detail: "missing function argument at evaluation time".to_string(),
        }),
    }
}

/// `args[idx]` を `Interval` として取り出す（[`take_date_arg`] 参照。Issue #1582）。
fn take_interval_arg(
    args: &mut [Option<ExprValue<'_>>],
    idx: usize,
) -> Result<crate::datetime::Interval, SqlSurfaceError> {
    match args.get_mut(idx).and_then(Option::take) {
        Some(ExprValue::Interval(v)) => Ok(v),
        Some(_) => Err(SqlSurfaceError::Internal {
            detail: "function argument type mismatch at evaluation time".to_string(),
        }),
        None => Err(SqlSurfaceError::Internal {
            detail: "missing function argument at evaluation time".to_string(),
        }),
    }
}

/// `args[idx]` を `Time` として取り出す（[`take_date_arg`] 参照。Issue #1570）。
fn take_time_arg(args: &mut [Option<ExprValue<'_>>], idx: usize) -> Result<i64, SqlSurfaceError> {
    match args.get_mut(idx).and_then(Option::take) {
        Some(ExprValue::Time(t)) => Ok(t),
        Some(_) => Err(SqlSurfaceError::Internal {
            detail: "function argument type mismatch at evaluation time".to_string(),
        }),
        None => Err(SqlSurfaceError::Internal {
            detail: "missing function argument at evaluation time".to_string(),
        }),
    }
}

/// `args[idx]` を `TimestampTz`（UTC マイクロ秒）として取り出す（Issue #1576）。
fn take_timestamptz_arg(
    args: &mut [Option<ExprValue<'_>>],
    idx: usize,
) -> Result<i64, SqlSurfaceError> {
    match args.get_mut(idx).and_then(Option::take) {
        Some(ExprValue::TimestampTz(t)) => Ok(t),
        Some(_) => Err(SqlSurfaceError::Internal {
            detail: "function argument type mismatch at evaluation time".to_string(),
        }),
        None => Err(SqlSurfaceError::Internal {
            detail: "missing function argument at evaluation time".to_string(),
        }),
    }
}

/// `AT TIME ZONE` 等の zone 引数（TEXT）を解決する（Issue #1576）。解決できなければ `22023`
/// （固定文言。入力値は反射しない）。
fn resolve_zone_value(
    args: &mut [Option<ExprValue<'_>>],
    idx: usize,
) -> Result<crate::datetime::SessionTimeZone, SqlSurfaceError> {
    let name = take_text_or_null_arg(args, idx)?.ok_or_else(|| SqlSurfaceError::Internal {
        detail: "NULL time zone reached evaluation".to_string(),
    })?;
    crate::datetime::resolve_zone_argument_cached(&name).map_err(|_| {
        SqlSurfaceError::InvalidParameterValue {
            detail: crate::datetime::UNRECOGNIZED_TIME_ZONE_DETAIL,
        }
    })
}

/// `args[idx]` を `Timestamp` として取り出す（[`take_date_arg`] 参照）。
fn take_timestamp_arg(
    args: &mut [Option<ExprValue<'_>>],
    idx: usize,
) -> Result<i64, SqlSurfaceError> {
    match args.get_mut(idx).and_then(Option::take) {
        Some(ExprValue::Timestamp(t)) => Ok(t),
        Some(_) => Err(SqlSurfaceError::Internal {
            detail: "function argument type mismatch at evaluation time".to_string(),
        }),
        None => Err(SqlSurfaceError::Internal {
            detail: "missing function argument at evaluation time".to_string(),
        }),
    }
}

/// WASM UDF 呼び出し時の失敗を SQLSTATE へ写像する（Issue #1927・EXT-9 ポインタ）。
/// 再帰 `eval` と `sql::expr_program::ExprProgram::eval` の `WasmCall` が共有し、
/// 判定を 1 か所に集める。資源上限の超過（実行時間・燃料・メモリ）は `54000`、
/// それ以外のトラップは `22000`。`_ =>` は置かず variant 追加時に判断を強制する。
pub(crate) fn map_wasm_call_error(err: WasmUdfError) -> SqlSurfaceError {
    match err {
        WasmUdfError::Trap(TrapKind::DeadlineExceeded | TrapKind::FuelExhausted)
        | WasmUdfError::MemoryLimitExceeded => SqlSurfaceError::payload_too_large(err.to_string()),
        WasmUdfError::Trap(TrapKind::Unreachable | TrapKind::MemoryOutOfBounds | TrapKind::Other)
        | WasmUdfError::Poisoned
        // 以下は定義時にのみ起きる種別。防御的に `22000` へ畳む。
        | WasmUdfError::ModuleTooLarge
        | WasmUdfError::InvalidModule
        | WasmUdfError::ImportsNotAllowed
        | WasmUdfError::MissingMemoryExport
        | WasmUdfError::MissingEntryExport
        | WasmUdfError::SignatureMismatch => SqlSurfaceError::invalid_input(err.to_string()),
    }
}

/// 非有限値（NaN/∞）を fail-closed に拒否してスカラー値へ包む共通ヘルパー。
/// `sql::expr_program::ExprProgram::eval` の `WasmCall` ステップも共有する
/// （Issue #353。fail-closed 判定を 1 箇所に保つ）。
pub(crate) fn finite_scalar<'a>(v: f64, fn_name: &str) -> Result<ExprValue<'a>, SqlSurfaceError> {
    if !v.is_finite() {
        return Err(SqlSurfaceError::invalid_input(format!(
            "{fn_name}: result is not finite"
        )));
    }
    Ok(ExprValue::Scalar(v))
}

/// 2 項演算を値ベースで評価する（引数式の再帰評価は行わない）。再帰 `eval` の
/// `BoundExpr::Binary` 分岐と `sql::expr_program::ExprProgram::eval` の
/// `ExprStep::Binary` 分岐が共有する（Issue #353）。定数畳み込み
/// （`expr_program::try_fold_scalar`）もここを経由することで、畳み込み結果と
/// 実行時評価が同一の fail-closed 契約（0 除算は `22012`、非有限値は `22003`）を持つ。
pub(crate) fn eval_binary<'a>(
    op: BinOp,
    l: ExprValue<'a>,
    r: ExprValue<'a>,
) -> Result<ExprValue<'a>, SqlSurfaceError> {
    // NULL 伝播（Issue #919・SQL-26（AC2）と Issue #921・SQL-26 の共有契約）:
    // 算術・比較のどちらかのオペランド（nullable TEXT 列由来・`CASE`／
    // `COALESCE`／`NULLIF` 由来のいずれも）が NULL なら、束縛段の型検査を経た
    // 演算であっても NULL を返す（3 値論理の UNKNOWN。`WHERE` 側の消費は
    // 呼び出し元が `ExprValue::Null` を偽と同義に扱う）。これは
    // `try_fold_scalar` の定数畳み込み経由でも共有する契約であるため、
    // `eval_binary` の入口で一元的に処理する。
    if matches!(l, ExprValue::Null) || matches!(r, ExprValue::Null) {
        return Ok(ExprValue::Null);
    }
    let carrier = is_int_carrier(&l) || is_int_carrier(&r);
    // 整数の運び手を含む比較は i128 で丸めなく比べる。
    if carrier
        && !matches!(
            op,
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem
        )
    {
        let (a, b) = (carrier_compare_operand(&l)?, carrier_compare_operand(&r)?);
        return Ok(ExprValue::Bool(compare(op, a, b)?));
    }
    match op {
        // 剰余（Issue #3273）。束縛段（`bind_binary`）が受理する Scalar 同士だけが到達する。
        BinOp::Rem => match (l, r) {
            (ExprValue::Scalar(a), ExprValue::Scalar(b)) => {
                apply_scalar_op(op, a, b).map(ExprValue::Scalar)
            }
            _ => Err(operand_mismatch(
                carrier,
                "operand type mismatch at evaluation time",
            )),
        },
        BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div => match (l, r) {
            (ExprValue::Scalar(a), ExprValue::Scalar(b)) => {
                let v = apply_scalar_op(op, a, b)?;
                Ok(ExprValue::Scalar(v))
            }
            (ExprValue::Vector(v), ExprValue::Scalar(s))
                if op == BinOp::Mul || op == BinOp::Div =>
            {
                apply_vector_scalar_op(op, &v, s)
            }
            (ExprValue::Scalar(s), ExprValue::Vector(v)) if op == BinOp::Mul => {
                apply_vector_scalar_op(op, &v, s)
            }
            // 対象ビヘイビア: SQL-26（Issue #920）。`DATE ± n`／`n + DATE`／
            // `DATE - DATE`（束縛段〔`bind_binary`〕が受理する組み合わせのみ
            // ここに到達する）。
            (ExprValue::Date(d), ExprValue::Scalar(n)) if op == BinOp::Add => {
                datetime_fn::date_add_days(d, n).map(ExprValue::Date)
            }
            (ExprValue::Date(d), ExprValue::Scalar(n)) if op == BinOp::Sub => {
                datetime_fn::date_sub_days(d, n).map(ExprValue::Date)
            }
            (ExprValue::Scalar(n), ExprValue::Date(d)) if op == BinOp::Add => {
                datetime_fn::date_add_days(d, n).map(ExprValue::Date)
            }
            (ExprValue::Date(a), ExprValue::Date(b)) if op == BinOp::Sub => {
                Ok(ExprValue::Scalar(datetime_fn::date_diff_days(a, b)))
            }
            // 日付時刻と INTERVAL の算術（Issue #1581・TABLE-34）。束縛段（`bind_binary`）が
            // 受理した組だけがここに到達する（`DATE` は `DateToTimestamp` で昇格済み）。
            (ExprValue::Timestamp(t), ExprValue::Interval(iv)) if is_add_or_sub(op) => {
                let iv = signed_interval(op, &iv)?;
                interval_arith::timestamp_add_interval(t, &iv).map(ExprValue::Timestamp)
            }
            (ExprValue::Interval(iv), ExprValue::Timestamp(t)) if op == BinOp::Add => {
                interval_arith::timestamp_add_interval(t, &iv).map(ExprValue::Timestamp)
            }
            (ExprValue::TimestampTz(t), ExprValue::Interval(iv)) if is_add_or_sub(op) => {
                let iv = signed_interval(op, &iv)?;
                crate::datetime::with_current_session_time_zone(|tz| {
                    interval_arith::timestamptz_add_interval(t, &iv, tz)
                })
                .map(ExprValue::TimestampTz)
            }
            (ExprValue::Interval(iv), ExprValue::TimestampTz(t)) if op == BinOp::Add => {
                crate::datetime::with_current_session_time_zone(|tz| {
                    interval_arith::timestamptz_add_interval(t, &iv, tz)
                })
                .map(ExprValue::TimestampTz)
            }
            (ExprValue::Timestamp(a), ExprValue::Timestamp(b)) if op == BinOp::Sub => {
                interval_arith::timestamp_diff(a, b).map(ExprValue::Interval)
            }
            (ExprValue::TimestampTz(a), ExprValue::TimestampTz(b)) if op == BinOp::Sub => {
                interval_arith::timestamp_diff(a, b).map(ExprValue::Interval)
            }
            (ExprValue::Interval(a), ExprValue::Interval(b)) if op == BinOp::Add => {
                interval_arith::interval_add(&a, &b).map(ExprValue::Interval)
            }
            (ExprValue::Interval(a), ExprValue::Interval(b)) if op == BinOp::Sub => {
                interval_arith::interval_sub(&a, &b).map(ExprValue::Interval)
            }
            (ExprValue::Interval(iv), ExprValue::Scalar(n)) if op == BinOp::Mul => {
                interval_arith::interval_mul_f64(&iv, n).map(ExprValue::Interval)
            }
            (ExprValue::Scalar(n), ExprValue::Interval(iv)) if op == BinOp::Mul => {
                interval_arith::interval_mul_f64(&iv, n).map(ExprValue::Interval)
            }
            (ExprValue::Interval(iv), ExprValue::Scalar(n)) if op == BinOp::Div => {
                interval_arith::interval_div_checked(&iv, n).map(ExprValue::Interval)
            }
            _ => Err(operand_mismatch(
                carrier,
                "operand type mismatch at evaluation time",
            )),
        },
        BinOp::Gt | BinOp::Lt | BinOp::Ge | BinOp::Le | BinOp::Eq => match (l, r) {
            (ExprValue::Scalar(a), ExprValue::Scalar(b)) => {
                // 距離式（SQL-74 (1)・Issue #2036）はゼロノルムのコサインで NaN を返しうるため、
                // 片方でも NaN なら PG の float8 順序（NaN 同士は等しく、NaN はどの数より大きい）で
                // 比べる。それ以外は従来の IEEE 比較のまま（`-0.0 == 0.0` を保つ）。列由来の値は
                // 格納時に非有限値を拒否しているので、既存の結果は変わらない。
                let (a_nan, b_nan) = (a.is_nan(), b.is_nan());
                let nan_ord = if a_nan || b_nan {
                    Some(a_nan.cmp(&b_nan))
                } else {
                    None
                };
                let result = match (op, nan_ord) {
                    (BinOp::Gt, Some(o)) => o.is_gt(),
                    (BinOp::Lt, Some(o)) => o.is_lt(),
                    (BinOp::Ge, Some(o)) => o.is_ge(),
                    (BinOp::Le, Some(o)) => o.is_le(),
                    (BinOp::Eq, Some(o)) => o.is_eq(),
                    (BinOp::Gt, None) => a > b,
                    (BinOp::Lt, None) => a < b,
                    (BinOp::Ge, None) => a >= b,
                    (BinOp::Le, None) => a <= b,
                    (BinOp::Eq, None) => a == b,
                    (BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem, _) => {
                        return Err(SqlSurfaceError::Internal {
                            detail: "non-comparison operator in comparison evaluation".to_string(),
                        });
                    }
                };
                Ok(ExprValue::Bool(result))
            }
            // Issue #919・SQL-26: TEXT 同士の比較はバイト順（UTF-8 コードポイント
            // 順）で行う。束縛段（`bind_binary`）が TEXT/TEXT の組しか許可しない
            // ため、他の型混在はここでも `Internal`（束縛段の不変条件が崩れた
            // 場合の保険）。ここはバイト列順の比較（照合が非バイト列順の比較は束縛段が
            // [`BuiltinFn::TextCompare`] にする。Issue #2190）で、順序比較は既定照合の比較器を経由し、
            // 等値は deterministic な照合でバイト列の等値と一致するためそのまま比較する。
            (ExprValue::Text(a), ExprValue::Text(b)) => {
                let ord = crate::collation::Collation::DEFAULT.compare(a.as_bytes(), b.as_bytes());
                let result = match op {
                    BinOp::Gt => ord.is_gt(),
                    BinOp::Lt => ord.is_lt(),
                    BinOp::Ge => ord.is_ge(),
                    BinOp::Le => ord.is_le(),
                    BinOp::Eq => a == b,
                    BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem => {
                        return Err(SqlSurfaceError::Internal {
                            detail: "non-comparison operator in comparison evaluation".to_string(),
                        });
                    }
                };
                Ok(ExprValue::Bool(result))
            }
            // 対象ビヘイビア: SQL-26（Issue #920）。`DATE`／`TIMESTAMP` 同士の
            // 比較（`bind_binary` が `DATE`⋈`TIMESTAMP` を `DateToTimestamp` で
            // 昇格済みのため、ここに到達するのは同種同士のみ）。
            (ExprValue::Date(a), ExprValue::Date(b)) => Ok(ExprValue::Bool(compare(op, a, b)?)),
            (ExprValue::Timestamp(a), ExprValue::Timestamp(b)) => {
                Ok(ExprValue::Bool(compare(op, a, b)?))
            }
            (ExprValue::Time(a), ExprValue::Time(b)) => Ok(ExprValue::Bool(compare(op, a, b)?)),
            // `TIMESTAMPTZ` は UTC の時点（i64）で比較する（Issue #1576）。
            (ExprValue::TimestampTz(a), ExprValue::TimestampTz(b)) => {
                Ok(ExprValue::Bool(compare(op, a, b)?))
            }
            // Issue #1597・TABLE-25: jsonb 同士の比較。両辺をバイト比較可能なソートキーへ
            // 変換して比較する（格納値が壊れていれば誤順序へ縮退せず fail-closed）。
            (ExprValue::Json(a), ExprValue::Json(b)) => {
                let ka = jsonb_sort_key_for_eval(&a)?;
                let kb = jsonb_sort_key_for_eval(&b)?;
                Ok(ExprValue::Bool(compare(op, ka, kb)?))
            }
            _ => Err(SqlSurfaceError::Internal {
                detail: "operand type mismatch at evaluation time".to_string(),
            }),
        },
    }
}

/// 評価時の jsonb ソートキー生成。失敗は値を含まない固定文言（長さ超過は `54000`、
/// 格納値の破損は `Internal`）。
pub(crate) fn jsonb_sort_key_for_eval(text: &str) -> Result<Vec<u8>, SqlSurfaceError> {
    crate::json::jsonb_sort_key(text).map_err(|e| match e {
        crate::json::JsonColumnError::TooLong => {
            SqlSurfaceError::payload_too_large("jsonb value exceeds the maximum length")
        }
        crate::json::JsonColumnError::Invalid => SqlSurfaceError::Internal {
            detail: "stored jsonb value could not be parsed".to_string(),
        },
    })
}

fn is_add_or_sub(op: BinOp) -> bool {
    matches!(op, BinOp::Add | BinOp::Sub)
}

/// `x - INTERVAL` は INTERVAL を符号反転した加算として評価する（PostgreSQL の
/// `timestamp_mi_interval` と同じ。反転できない値は `22008`）。
fn signed_interval(
    op: BinOp,
    iv: &crate::datetime::Interval,
) -> Result<crate::datetime::Interval, SqlSurfaceError> {
    if op == BinOp::Sub {
        interval_arith::negate_interval(iv)
    } else {
        Ok(*iv)
    }
}

/// `Ord` を実装する値同士の比較演算子を適用する共通ヘルパー
/// （`DATE`／`TIMESTAMP` の内部表現〔`i32`／`i64`〕比較で使う。対象ビヘイビア:
/// SQL-26。Issue #920）。
fn compare<T: PartialOrd>(op: BinOp, a: T, b: T) -> Result<bool, SqlSurfaceError> {
    Ok(match op {
        BinOp::Gt => a > b,
        BinOp::Lt => a < b,
        BinOp::Ge => a >= b,
        BinOp::Le => a <= b,
        BinOp::Eq => a == b,
        BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem => {
            return Err(SqlSurfaceError::Internal {
                detail: "non-comparison operator in comparison evaluation".to_string(),
            });
        }
    })
}

fn apply_scalar_op(op: BinOp, a: f64, b: f64) -> Result<f64, SqlSurfaceError> {
    let v = match op {
        BinOp::Add => a + b,
        BinOp::Sub => a - b,
        BinOp::Mul => a * b,
        BinOp::Div => {
            if b == 0.0 {
                return Err(SqlSurfaceError::division_by_zero("/"));
            }
            a / b
        }
        // f64 運び手レーンの剰余（`fmod`。符号は被除数に従う）。|v| <= 2^53 の整数どうしでは
        // 整数剰余と厳密に一致する。`-0.0` は `0` へ正規化する（PG の整数剰余は符号なしの 0）。
        BinOp::Rem => {
            if b == 0.0 {
                return Err(SqlSurfaceError::division_by_zero("%"));
            }
            // 中間値（`b * b` 等）が f64 で丸められた被演算子を誤った剰余にしないため、
            // 2^53 以上の絶対値は厳密に表せるか分からないので fail-closed で拒否する。
            const EXACT_LIMIT: f64 = 9_007_199_254_740_992.0;
            if a.abs() >= EXACT_LIMIT || b.abs() >= EXACT_LIMIT {
                return Err(SqlSurfaceError::numeric_out_of_range(
                    "remainder operand exceeds the exactly representable integer range",
                ));
            }
            let r = a % b;
            if r == 0.0 {
                0.0
            } else {
                r
            }
        }
        BinOp::Gt | BinOp::Lt | BinOp::Ge | BinOp::Le | BinOp::Eq => {
            return Err(SqlSurfaceError::Internal {
                detail: "comparison operator in scalar arithmetic evaluation".to_string(),
            });
        }
    };
    if !v.is_finite() {
        return Err(SqlSurfaceError::numeric_out_of_range(
            "arithmetic result is not finite",
        ));
    }
    Ok(v)
}

fn apply_vector_scalar_op<'a>(
    op: BinOp,
    v: &[f32],
    s: f64,
) -> Result<ExprValue<'a>, SqlSurfaceError> {
    if op == BinOp::Div && s == 0.0 {
        return Err(SqlSurfaceError::division_by_zero("/"));
    }
    let mut out: Vec<f32> = Vec::new();
    out.try_reserve_exact(v.len()).map_err(|_| {
        SqlSurfaceError::payload_too_large("vector result exceeds available memory")
    })?;
    for &x in v {
        let r = match op {
            BinOp::Mul => (x as f64) * s,
            BinOp::Div => (x as f64) / s,
            BinOp::Add
            | BinOp::Sub
            | BinOp::Rem
            | BinOp::Gt
            | BinOp::Lt
            | BinOp::Ge
            | BinOp::Le
            | BinOp::Eq => {
                return Err(SqlSurfaceError::Internal {
                    detail: "non-mul/div operator in vector-scalar evaluation".to_string(),
                });
            }
        };
        if !r.is_finite() {
            return Err(SqlSurfaceError::numeric_out_of_range(
                "arithmetic result is not finite",
            ));
        }
        // f64 では有限でも `f32` へキャストした結果が `f32::MAX` を超えて Infinity
        // 化しうる。キャスト後の値にも `is_finite()` を適用し fail-closed を保つ
        // （`vec_div` 側の同種修正と同方針）。
        let r32 = r as f32;
        if !r32.is_finite() {
            return Err(SqlSurfaceError::numeric_out_of_range(
                "arithmetic result is not finite",
            ));
        }
        out.push(r32);
    }
    Ok(ExprValue::Vector(Cow::Owned(out)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SQL-57・Issue #3264: `json_agg`・`jsonb_agg` も集計関数名として予約される。
    #[test]
    fn json_agg_is_a_reserved_function_name() {
        assert!(is_reserved_function_name("json_agg"));
        assert!(is_reserved_function_name("JSONB_AGG"));
    }

    /// SQL-57・Issue #1801: `array_agg` も集計関数名として予約され、同名の UDF は定義できない。
    #[test]
    fn array_agg_is_a_reserved_function_name() {
        assert!(is_reserved_function_name("array_agg"));
        assert!(is_reserved_function_name("ARRAY_AGG"));
    }

    /// SQL-57・Issue #1803: 分散系の 3 関数も集計関数名として予約され、同名の UDF は定義できない。
    #[test]
    fn variance_family_are_reserved_function_names() {
        for name in [
            "variance",
            "var_pop",
            "var_samp",
            "VAR_POP",
            "Var_Samp",
            "stddev",
            "stddev_pop",
            "stddev_samp",
            "STDDEV",
            "Stddev_Pop",
        ] {
            assert!(is_reserved_function_name(name), "{name}");
        }
    }

    /// SQL-57・Issue #1805: `bool_and` / `bool_or` / `every` も集計関数名として予約される。
    #[test]
    fn bool_aggregates_are_reserved_function_names() {
        for name in ["bool_and", "BOOL_OR", "every"] {
            assert!(is_reserved_function_name(name), "{name}");
        }
    }

    /// `array_upper` は組み込みの配列関数名として予約される（同名の UDF は定義できない）。
    #[test]
    fn array_upper_is_a_reserved_function_name() {
        for name in ["array_upper", "ARRAY_UPPER"] {
            assert!(is_reserved_function_name(name), "{name}");
        }
    }

    /// SQL-57・Issue #1800: `string_agg` は集計関数名として予約され、同名の UDF は定義できない
    /// （呼び出しが集計として解析されるため、定義しても呼べない）。
    #[test]
    fn string_agg_is_a_reserved_function_name() {
        assert!(is_reserved_function_name("string_agg"));
        assert!(is_reserved_function_name("STRING_AGG"));
    }

    /// Issue #1438: 浮動小数列相手のリテラルは 2^53 exactness 判定をかけず f64 範囲で解釈する。
    #[test]
    fn float_operand_literal_accepts_large_values_and_normalizes() {
        for (raw, want) in [
            ("1e21", 1e21),
            ("1E+21", 1e21),
            ("-1e21", -1e21),
            ("9007199254740993", 9007199254740992.0),
            ("1.", 1.0),
            (".5e1", 5.0),
            ("0e999", 0.0),
            ("1e-310", 1e-310),
        ] {
            assert_eq!(parse_float_operand_literal(raw).expect(raw), want, "{raw}");
        }
        let zero = parse_float_operand_literal("-0").expect("-0");
        assert!(zero == 0.0 && zero.is_sign_positive());
    }

    #[test]
    fn float_operand_literal_rejects_out_of_range_without_echoing_literal() {
        for raw in ["1e309", "-1e309", "1e-400", "1e99999999999999999999"] {
            let err = parse_float_operand_literal(raw).unwrap_err();
            assert_eq!(err.wire_code(), "22003", "{raw}");
            assert!(!format!("{err:?}").contains(raw), "{raw}");
        }
        for raw in ["", "abc", "+-1", "1e", "inf"] {
            assert_eq!(
                parse_float_operand_literal(raw).unwrap_err().wire_code(),
                "22P02",
                "{raw}"
            );
        }
    }
    use crate::catalog::ColumnDef;

    fn schema_with_vector() -> TableSchema {
        TableSchema::new(
            "docs",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(3), false),
                ColumnDef::new("label", ColumnType::Text, false),
            ],
        )
    }

    /// Issue #3056: NoSQL 向け `ts_headline` 投影の束縛は、明示引数の上限をペイロードへ焼き込み、
    /// options の有無で 2 引数形・3 引数形を分け、TEXT 以外の列は `42804` で拒否する。
    #[test]
    fn ts_headline_projection_bakes_limits_and_distinguishes_arity() {
        use crate::headline_limits::HeadlineLimits;
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let limits = HeadlineLimits::new(7, 3);
        let two = bind_ts_headline_projection(
            &schema,
            &registry,
            "label",
            "q",
            None,
            limits,
            "highlight",
        )
        .expect("2-arg form binds");
        let three = bind_ts_headline_projection(
            &schema,
            &registry,
            "label",
            "q",
            Some(""),
            limits,
            "highlight",
        )
        .expect("3-arg form binds");
        let (d2, d3) = (format!("{two:?}"), format!("{three:?}"));
        assert!(
            d2.contains("TsHeadline2(HeadlineLimits { max_output_bytes: 7, max_fragments: 3 })")
        );
        assert!(
            d3.contains("TsHeadline3(HeadlineLimits { max_output_bytes: 7, max_fragments: 3 })")
        );
        assert!(matches!(
            &two,
            crate::sql::parser::ProjectedColumn::Computed { name, .. } if name == "highlight"
        ));
        let err = bind_ts_headline_projection(
            &schema,
            &registry,
            "embedding",
            "q",
            None,
            limits,
            "highlight",
        )
        .expect_err("non-text column");
        assert_eq!(err.wire_code(), "42804");
    }

    fn num(s: &str) -> Expr {
        Expr::Number(s.to_string())
    }

    fn ident(s: &str) -> Expr {
        Expr::Ident(s.to_string())
    }

    fn call(name: &str, args: Vec<Expr>) -> Expr {
        Expr::Call {
            name: name.to_string(),
            args,
        }
    }

    fn bin(op: BinOp, l: Expr, r: Expr) -> Expr {
        Expr::Binary {
            op,
            lhs: Box::new(l),
            rhs: Box::new(r),
        }
    }

    #[test]
    fn builtin_vec_norm_matches_independent_l2_norm() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let (bound, ty) = bind_expr(
            &call("vec_norm", vec![ident("embedding")]),
            &schema,
            &registry,
            &mut budget,
        )
        .expect("bind should succeed");
        assert_eq!(ty, ExprType::Scalar);
        let embedding = [3.0f32, 4.0, 0.0];
        let value = eval(&bound, 1, &embedding).expect("eval should succeed");
        match value {
            ExprValue::Scalar(v) => assert!((v - 5.0).abs() < 1e-9),
            other => panic!("expected scalar, got {other:?}"),
        }
    }

    #[test]
    fn udf_call_inlines_body_and_evaluates_like_the_expanded_expression() {
        // norm_scale(v, s) = s * vec_sum(vec_div(v, vec_norm(v)))
        let schema = schema_with_vector();
        let mut registry = UdfRegistry::default();
        let body = bin(
            BinOp::Mul,
            ident("s"),
            call(
                "vec_sum",
                vec![call(
                    "vec_div",
                    vec![ident("v"), call("vec_norm", vec![ident("v")])],
                )],
            ),
        );
        define_function(
            &mut registry,
            "norm_scale",
            &["v".to_string(), "s".to_string()],
            &body,
        )
        .expect("definition should succeed");

        let call_expr = call("norm_scale", vec![ident("embedding"), num("2.0")]);
        let mut budget = MAX_EXPR_NODES;
        let (bound, ty) =
            bind_expr(&call_expr, &schema, &registry, &mut budget).expect("bind should succeed");
        assert_eq!(ty, ExprType::Scalar);

        let embedding = [3.0f32, 4.0, 0.0];
        let value = eval(&bound, 1, &embedding).expect("eval should succeed");
        // 独立計算: norm=5, v/norm = [0.6,0.8,0], sum=1.4, *2.0 = 2.8
        // 許容誤差は 1e-6（`vec_div` の中間結果が `Vector`＝`f32` として保持されるため、
        // `0.6`/`0.8` の丸め誤差が `f64` 演算より大きい）。
        match value {
            ExprValue::Scalar(v) => assert!((v - 2.8).abs() < 1e-6, "got {v}"),
            other => panic!("expected scalar, got {other:?}"),
        }
    }

    #[test]
    fn where_expression_type_checks_to_bool() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let expr = bin(
            BinOp::Gt,
            call("vec_norm", vec![ident("embedding")]),
            num("1.0"),
        );
        let (_, ty) =
            bind_expr(&expr, &schema, &registry, &mut budget).expect("bind should succeed");
        assert_eq!(ty, ExprType::Bool);
    }

    #[test]
    fn text_column_reference_is_accepted_since_issue_919() {
        // Issue #919・SQL-26: TEXT 列参照は解禁され `TextColumnRef` として束縛
        // される（ENUM／JSON／BYTEA 等の他の非対応型は引き続き拒否を維持する。
        // 下の `non_text_scalar_columns_remain_rejected` 参照）。
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let (bound, ty) = bind_expr(&ident("label"), &schema, &registry, &mut budget)
            .expect("TEXT column reference should now bind");
        assert_eq!(ty, ExprType::Text);
        assert_eq!(bound, BoundExpr::TextColumnRef { index: 1 });
    }

    #[test]
    fn non_text_scalar_columns_remain_rejected() {
        // BOOLEAN 列は本 Issue のスコープ外のまま拒否を維持する（TEXT 解禁の
        // 副作用で他の非対応型まで誤って通してしまわないことの回帰確認）。
        let schema = TableSchema::new(
            "docs",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(3), false),
                ColumnDef::new("flag", ColumnType::Boolean, false),
            ],
        );
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let err = bind_expr(&ident("flag"), &schema, &registry, &mut budget).unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    #[test]
    fn division_by_zero_is_fail_closed_not_silently_zeroed() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let expr = bin(BinOp::Div, num("1.0"), num("0.0"));
        let (bound, _) =
            bind_expr(&expr, &schema, &registry, &mut budget).expect("bind should succeed");
        let err = eval(&bound, 1, &[0.0, 0.0, 0.0]).unwrap_err();
        assert_eq!(err.wire_code(), "22012");
    }

    // Issue #1163・SQL-26: スカラー／ベクトル演算の 0 除算は 22012、あふれは 22003。
    #[test]
    fn scalar_and_vector_division_by_zero_are_22012_and_overflow_is_22003() {
        assert_eq!(
            apply_scalar_op(BinOp::Div, 1.0, 0.0)
                .unwrap_err()
                .wire_code(),
            "22012"
        );
        assert_eq!(
            apply_scalar_op(BinOp::Mul, f64::MAX, 2.0)
                .unwrap_err()
                .wire_code(),
            "22003"
        );
        assert_eq!(
            apply_scalar_op(BinOp::Add, f64::MAX, f64::MAX)
                .unwrap_err()
                .wire_code(),
            "22003"
        );
        assert_eq!(
            apply_vector_scalar_op(BinOp::Div, &[1.0], 0.0)
                .err()
                .unwrap()
                .wire_code(),
            "22012"
        );
        // f64 では有限だが f32 キャスト後に Infinity 化する。
        assert_eq!(
            apply_vector_scalar_op(BinOp::Mul, &[1.0], 1e300)
                .err()
                .unwrap()
                .wire_code(),
            "22003"
        );
    }

    #[test]
    fn vec_div_by_zero_is_22012() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let expr = call("vec_div", vec![ident("embedding"), num("0")]);
        let (bound, _) =
            bind_expr(&expr, &schema, &registry, &mut budget).expect("bind should succeed");
        let err = eval(&bound, 1, &[1.0, 0.0, 0.0]).unwrap_err();
        assert_eq!(err.wire_code(), "22012");
    }

    #[test]
    fn undefined_function_is_rejected_at_bind_time() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let err = bind_expr(
            &call("mystery", vec![num("1.0")]),
            &schema,
            &registry,
            &mut budget,
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "42883");
    }

    #[test]
    fn param_name_case_is_ignored_between_declaration_and_body_reference() {
        // `CREATE FUNCTION f(V) AS v`: 引用なし識別子はパラメータ宣言（`V`）と
        // 本体参照（`v`）の大文字小文字が食い違っても同一パラメータとして解決
        // されるべき（定義時検証・呼び出し時のインライン展開の双方で一貫させる）。
        let mut registry = UdfRegistry::default();
        define_function(&mut registry, "f", &["V".to_string()], &ident("v")).unwrap();

        let schema = schema_with_vector();
        let mut budget = MAX_EXPR_NODES;
        let (bound, ty) = bind_expr(&call("f", vec![num("7")]), &schema, &registry, &mut budget)
            .expect("call should bind: parameter case must resolve regardless of declared case");
        assert_eq!(ty, ExprType::Scalar);
        let value = eval(&bound, 1, &[0.0, 0.0, 0.0]).expect("eval should succeed");
        assert_eq!(value, ExprValue::Scalar(7.0));
    }

    #[test]
    fn redefining_a_function_is_rejected() {
        let mut registry = UdfRegistry::default();
        define_function(&mut registry, "f", &["x".to_string()], &ident("x")).unwrap();
        let err = define_function(&mut registry, "f", &["x".to_string()], &ident("x")).unwrap_err();
        assert_eq!(err.wire_code(), "42723");
        assert_eq!(registry.len(), 1);
    }

    #[test]
    fn defining_a_function_with_builtin_name_is_rejected() {
        let mut registry = UdfRegistry::default();
        let err = define_function(&mut registry, "vec_norm", &["x".to_string()], &ident("x"))
            .unwrap_err();
        assert_eq!(err.wire_code(), "42723");
    }

    #[test]
    fn function_body_cannot_reference_columns() {
        let mut registry = UdfRegistry::default();
        let err = define_function(&mut registry, "f", &[], &ident("embedding")).unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    #[test]
    fn too_many_parameters_is_rejected_with_payload_too_large() {
        let mut registry = UdfRegistry::default();
        let params: Vec<String> = (0..(MAX_UDF_PARAMS + 1)).map(|i| format!("p{i}")).collect();
        let err = define_function(&mut registry, "f", &params, &num("1.0")).unwrap_err();
        assert_eq!(err.wire_code(), "54000");
    }

    #[test]
    fn session_udf_count_limit_is_enforced() {
        let mut registry = UdfRegistry::default();
        for i in 0..MAX_SESSION_UDFS {
            define_function(&mut registry, &format!("f{i}"), &[], &num("1.0")).unwrap();
        }
        let err = define_function(&mut registry, "one_too_many", &[], &num("1.0")).unwrap_err();
        assert_eq!(err.wire_code(), "54000");
    }

    #[test]
    fn builtin_call_with_wrong_arity_is_rejected_at_definition_time() {
        // `vec_norm` は 1 引数だが 0 引数で呼び出す本体を定義しようとする。
        let mut registry = UdfRegistry::default();
        let err = define_function(&mut registry, "f", &[], &call("vec_norm", vec![])).unwrap_err();
        assert_eq!(err.wire_code(), "42883");
        assert!(registry.is_empty());
    }

    #[test]
    fn registered_udf_call_with_wrong_arity_is_rejected_at_definition_time() {
        // `g(v)` は 1 引数だが、`h` の本体は `g(v, v)`（2 引数）で呼び出す。
        let mut registry = UdfRegistry::default();
        define_function(&mut registry, "g", &["v".to_string()], &ident("v")).unwrap();
        let err = define_function(
            &mut registry,
            "h",
            &["v".to_string()],
            &call("g", vec![ident("v"), ident("v")]),
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "42883");
        assert_eq!(registry.len(), 1, "h should not have been registered");
    }

    #[test]
    fn trailing_dot_integer_beyond_f64_exact_range_is_rejected_not_silently_rounded() {
        // レビュー指摘（PR #1020）: `sql::lexer::lex_number`（Issue #885・D5）
        // が生成する末尾ドット付き整数トークン（`1.` 形）は、桁だけを見る旧判定
        // （`bytes().all(is_ascii_digit)`）だと非整数扱いになり exactness ガードを
        // 素通りしていた。`9007199254740993.`（2^53 超）が `22003` で拒否される
        // ことを固定する。
        let err = parse_number_literal("9007199254740993.").unwrap_err();
        assert_eq!(err.wire_code(), "22003");
    }

    #[test]
    fn trailing_dot_integer_within_f64_exact_range_still_parses() {
        // `1.` のような、小数部が空の末尾ドット付き整数は正確表現域内であれば
        // 引き続き受理される（拒否対象は exactness を失う場合のみ）。
        let value = parse_number_literal("42.").expect("should parse");
        assert_eq!(value, 42.0);
    }

    /// codex-review P1（Issue #1183）: 整数値を表す小数・指数表記も丸め変換の前に
    /// exactness 判定を受ける（NoSQL `filter` が JSON の生数値を渡すため）。
    #[test]
    fn integral_decimal_and_exponent_forms_beyond_exact_range_are_rejected() {
        for raw in [
            "9007199254740993.0",
            "-9007199254740993.0",
            "9007199254740993.000",
            "9.007199254740993e15",
            "9007199254740993e0",
            "90071992547409930e-1",
            "1e30",
            "0.9007199254740993e16",
        ] {
            let err = parse_number_literal(raw).unwrap_err();
            assert_eq!(err.wire_code(), "22003", "{raw}");
        }
    }

    /// 指数が i64 の端に達する未信頼入力でも panic せず `22003` で拒否する
    /// （codex-review P1。checked 演算・fail-closed）。
    #[test]
    fn extreme_exponents_are_rejected_with_22003_without_panicking() {
        for raw in [
            "1.0e-9223372036854775808",
            "10e9223372036854775807",
            "1e9223372036854775807",
            "1e99999999999999999999999",
            "1e-99999999999999999999999",
        ] {
            let err = parse_number_literal(raw).unwrap_err();
            assert_eq!(err.wire_code(), "22003", "{raw}");
        }
    }

    #[test]
    fn integral_decimal_and_exponent_forms_within_exact_range_still_parse() {
        for (raw, want) in [
            ("9007199254740992.0", 9007199254740992.0),
            ("9.007199254740992e15", 9007199254740992.0),
            ("1e3", 1000.0),
            ("1.5", 1.5),
            ("2.5e-1", 0.25),
            ("0.0", 0.0),
            ("100.000", 100.0),
        ] {
            assert_eq!(parse_number_literal(raw).expect(raw), want, "{raw}");
        }
    }

    #[test]
    fn id_beyond_f64_exact_range_is_rejected_not_silently_rounded() {
        // `id_as_finite_scalar` は評価時に大きな `id` を拒否するが、リテラル側も
        // `f64` へ暗黙丸め変換されたままだと `WHERE id = 9007199254740993` が
        // 精度欠落により `id = 9007199254740992` の行にも一致してしまう。整数
        // リテラルの正確表現域チェックは束縛（`bind_expr`）時点で先に働くべきなので、
        // ここでは bind 自体が `22003` で拒否されることを確認する
        // （評価まで到達させない、より早い fail-closed）。
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let expr = bin(BinOp::Eq, ident("id"), num("9007199254740993"));
        let err = bind_expr(&expr, &schema, &registry, &mut budget).unwrap_err();
        assert_eq!(err.wire_code(), "22003");
    }

    #[test]
    fn row_id_beyond_f64_exact_range_is_rejected_at_eval_time_independently_of_literal_check() {
        // 上のテストはリテラル側の正確表現域チェック（bind 時）を確認する。本テストは
        // `id_as_finite_scalar`（eval 時、行 `id` 側）が独立した多重防御として機能する
        // ことを確認する: リテラルは小さく bind を通過させ、行 `id` の方を
        // `2^53` 超に設定して eval が `22003` で拒否することを見る。
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let expr = bin(BinOp::Eq, ident("id"), num("42"));
        let (bound, _) =
            bind_expr(&expr, &schema, &registry, &mut budget).expect("bind should succeed");
        let err = eval(&bound, 9_007_199_254_740_993, &[0.0, 0.0, 0.0]).unwrap_err();
        assert_eq!(err.wire_code(), "22003");
    }

    #[test]
    fn id_within_f64_exact_range_still_evaluates() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let expr = bin(BinOp::Eq, ident("id"), num("42"));
        let (bound, _) =
            bind_expr(&expr, &schema, &registry, &mut budget).expect("bind should succeed");
        let value = eval(&bound, 42, &[0.0, 0.0, 0.0]).expect("eval should succeed");
        assert_eq!(value, ExprValue::Bool(true));
    }

    #[test]
    fn vec_div_result_that_overflows_f32_after_cast_is_rejected() {
        // f64 中間値は有限だが `f32::MAX` を超えるため `r as f32` は Infinity になる。
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let expr = call("vec_div", vec![ident("embedding"), num("1e-300")]);
        let (bound, _) =
            bind_expr(&expr, &schema, &registry, &mut budget).expect("bind should succeed");
        let embedding = [1.0f32, 0.0, 0.0];
        let err = eval(&bound, 1, &embedding).unwrap_err();
        assert_eq!(err.wire_code(), "22003");
    }

    #[test]
    fn real_id_column_takes_precedence_over_pseudo_column() {
        // 実カラム `id`（TEXT 型）を宣言したスキーマで `id` を参照すると、`parser.rs` の投影束縛と
        // 同じ優先順位で実カラム（`TextColumnRef`・`ExprType::Text`）が解決される（黙って行キー疑似列
        // `BoundExpr::IdRef` へフォールバックしてはならない）。
        let schema = TableSchema::new(
            "docs",
            vec![
                ColumnDef::new("id", ColumnType::Text, false),
                ColumnDef::new("embedding", ColumnType::Vector(3), false),
            ],
        );
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let (bound, ty) = bind_expr(&ident("id"), &schema, &registry, &mut budget)
            .expect("real TEXT column named id should now bind as TextColumnRef");
        assert_eq!(ty, ExprType::Text);
        assert_eq!(bound, BoundExpr::TextColumnRef { index: 0 });
    }

    #[test]
    fn pseudo_id_column_still_resolves_when_no_real_id_column_exists() {
        // 実カラム `id` が存在しないスキーマでは、従来どおり行キー疑似列
        // `BoundExpr::IdRef` へ解決される（既存挙動の非回帰確認）。
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let (bound, ty) =
            bind_expr(&ident("id"), &schema, &registry, &mut budget).expect("bind should succeed");
        assert_eq!(ty, ExprType::Scalar);
        assert_eq!(bound, BoundExpr::IdRef);
    }

    #[test]
    fn non_first_vector_column_reference_is_rejected_fail_closed() {
        // codex-review PR #209 指摘対応: `catalog::validate_schema`（TABLE-1）は
        // 複数 VECTOR 列を持つスキーマの永続化を拒否するが、`bind_expr_in` 側でも
        // 独立に検査し、その不変条件が何らかの理由で崩れていた場合に
        // 2 本目以降の VECTOR 列参照が検索対象 embedding スロットの値で
        // 誤って評価されるのを防ぐ（fail-closed。security.md「不安全な設計」）。
        // `TableSchema::new` は `validate_schema` を経由しないため、ここでは
        // カタログ層では作れないはずの 2 VECTOR 列スキーマを直接構築して検査する。
        let schema = TableSchema::new(
            "docs",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(3), false),
                ColumnDef::new("other", ColumnType::Vector(3), false),
            ],
        );
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        // 最初の VECTOR 列（embedding）は従来どおり解決できる。
        let (_, ty) = bind_expr(&ident("embedding"), &schema, &registry, &mut budget)
            .expect("bind should succeed");
        assert_eq!(ty, ExprType::Vector);
        // 2 本目の VECTOR 列（other）は fail-closed に拒否される。
        let mut budget = MAX_EXPR_NODES;
        let err = bind_expr(&ident("other"), &schema, &registry, &mut budget).unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    // --- references_embedding（Issue #350） -----------------------------------

    #[test]
    fn references_embedding_true_for_direct_vector_ref() {
        assert!(references_embedding(&BoundExpr::VectorRef));
    }

    #[test]
    fn references_embedding_false_for_id_and_number_only() {
        assert!(!references_embedding(&BoundExpr::IdRef));
        assert!(!references_embedding(&BoundExpr::Number(1.0)));
        assert!(!references_embedding(&BoundExpr::Binary {
            op: BinOp::Add,
            lhs: Box::new(BoundExpr::IdRef),
            rhs: Box::new(BoundExpr::Number(1.0)),
        }));
    }

    #[test]
    fn references_embedding_true_through_builtin_argument() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let (bound, ty) = bind_expr(
            &call("vec_norm", vec![ident("embedding")]),
            &schema,
            &registry,
            &mut budget,
        )
        .expect("vec_norm(embedding) should bind");
        assert_eq!(ty, ExprType::Scalar);
        assert!(references_embedding(&bound));
    }

    #[test]
    fn references_embedding_true_through_binary_argument() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let (bound, _ty) = bind_expr(
            &bin(
                BinOp::Add,
                call("vec_norm", vec![ident("embedding")]),
                num("1"),
            ),
            &schema,
            &registry,
            &mut budget,
        )
        .expect("vec_norm(embedding) + 1 should bind");
        assert!(references_embedding(&bound));
    }

    #[test]
    fn vector_ref_evaluation_borrows_the_row_embedding_without_allocating() {
        // Issue #352: `VectorRef`（テーブル VECTOR 列の素通し参照）の評価結果は
        // 行データを複製せず借用する（毎行 Vec 確保の排除）。`Cow::Borrowed` で
        // あることを固定し、確保が発生していないことを型レベルで検証する。
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let (bound, ty) = bind_expr(&ident("embedding"), &schema, &registry, &mut budget)
            .expect("bind should succeed");
        assert_eq!(ty, ExprType::Vector);
        let embedding = [3.0f32, 4.0, 0.0];
        let value = eval(&bound, 1, &embedding).expect("eval should succeed");
        match value {
            ExprValue::Vector(Cow::Borrowed(v)) => assert_eq!(v, &embedding),
            other => panic!("expected borrowed vector, got {other:?}"),
        }
    }

    #[test]
    fn vec_norm_and_vec_sum_argument_evaluation_borrows_without_allocating() {
        // Issue #352: 読み取りのみの組み込み関数（`vec_norm`/`vec_sum`）の引数評価
        // （`eval_vector_arg` 経由）も、`VectorRef` を直接渡す限り借用のまま完結し
        // ヒープ確保が発生しないことを固定する。
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let embedding = [3.0f32, 4.0, 0.0];

        let mut budget = MAX_EXPR_NODES;
        let (bound, _) = bind_expr(
            &call("vec_norm", vec![ident("embedding")]),
            &schema,
            &registry,
            &mut budget,
        )
        .expect("bind should succeed");
        // `vec_norm` 自体は Scalar を返すため、引数評価の借用性は
        // `eval_vector_arg` を直接呼び出して検証する。
        if let BoundExpr::Builtin { args, .. } = &bound {
            let arg_value = eval(&args[0], 1, &embedding).expect("arg eval should succeed");
            match arg_value {
                ExprValue::Vector(Cow::Borrowed(v)) => assert_eq!(v, &embedding),
                other => panic!("expected borrowed vector, got {other:?}"),
            }
        } else {
            panic!("expected Builtin bound expr");
        }
    }

    #[test]
    fn vec_div_result_is_owned_not_borrowed() {
        // Issue #352: `vec_div` は新しいベクトルを構築するため、結果は
        // `Cow::Owned`（新規確保）であるべきで、借用元へのエイリアシングであっては
        // ならない。
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let expr = call("vec_div", vec![ident("embedding"), num("2.0")]);
        let (bound, _) =
            bind_expr(&expr, &schema, &registry, &mut budget).expect("bind should succeed");
        let embedding = [3.0f32, 4.0, 0.0];
        let value = eval(&bound, 1, &embedding).expect("eval should succeed");
        match value {
            ExprValue::Vector(Cow::Owned(v)) => assert_eq!(v, vec![1.5f32, 2.0, 0.0]),
            other => panic!("expected owned vector, got {other:?}"),
        }
    }

    #[test]
    fn into_owned_vector_copies_borrowed_without_aliasing_source() {
        let source = [1.0f32, 2.0, 3.0];
        let owned = into_owned_vector(Cow::Borrowed(&source[..])).expect("copy should succeed");
        assert_eq!(owned, vec![1.0, 2.0, 3.0]);
    }

    #[test]
    fn into_owned_vector_moves_owned_without_reallocating() {
        let source = vec![1.0f32, 2.0, 3.0];
        let ptr_before = source.as_ptr();
        let owned = into_owned_vector(Cow::Owned(source)).expect("move should succeed");
        // move のみで再確保されていないことをポインタの同一性で確認する。
        assert_eq!(owned.as_ptr(), ptr_before);
        assert_eq!(owned, vec![1.0, 2.0, 3.0]);
    }

    /// `vector_dims`／`l2_normalize`／`subvector` は strict（Issue #2012・SQL-72 (2)）:
    /// いずれかの引数が NULL なら評価結果は NULL。
    #[test]
    fn vector_shape_builtins_propagate_null() {
        for (f, n) in [
            (BuiltinFn::VectorDims, 1),
            (BuiltinFn::BinaryQuantize, 1),
            (BuiltinFn::L2Normalize, 1),
            (BuiltinFn::Subvector, 3),
        ] {
            let mut args: Vec<Option<ExprValue<'_>>> = vec![Some(ExprValue::Null); n];
            assert!(matches!(
                apply_builtin(f, &mut args[..]),
                Ok(ExprValue::Null)
            ));
        }
    }

    /// Issue #1910・SQL-65 (3): arity 表の名前はすべて組み込み関数名として予約され、
    /// 固定引数の関数は `builtin_signature` の個数と一致する。
    #[test]
    fn builtin_call_arity_table_is_consistent() {
        for name in [
            "concat",
            "substr",
            "lpad",
            "rpad",
            "split_part",
            "ts_headline",
            "round",
            "log",
            "ln",
            "exp",
            "sign",
            "trunc",
            "date_part",
            "date_trunc",
            "timezone",
            "now",
            "transaction_timestamp",
            "statement_timestamp",
            "clock_timestamp",
            "lower",
            "vec_norm",
            "vector_norm",
            "vector_dims",
            "binary_quantize",
            "l2_normalize",
            "subvector",
            "l2_distance",
            "cosine_distance",
            "inner_product",
            "l1_distance",
            "justify_days",
            "greatest",
            "least",
        ] {
            assert!(is_builtin_function_name(name), "{name}");
            let a = builtin_call_arity(name).unwrap_or_else(|| panic!("{name} not in table"));
            assert!(a.min <= a.max && a.max <= MAX_FUNCTION_CALL_ARGS, "{name}");
        }
        assert_eq!(
            builtin_call_arity("CONCAT"),
            Some(BuiltinArity {
                min: 1,
                max: MAX_FUNCTION_CALL_ARGS
            })
        );
        let lower = builtin_call_arity("lower").expect("lower");
        assert_eq!((lower.min, lower.max), (1, 1));
        let lpad = builtin_call_arity("LPAD").expect("lpad");
        assert_eq!((lpad.min, lpad.max), (2, 3));
        let sp = builtin_call_arity("split_part").expect("split_part");
        assert_eq!((sp.min, sp.max), (3, 3));
        assert!(builtin_call_arity("mystery_fn").is_none());
    }

    /// Issue #1909・SQL-65: `GREATEST`／`LEAST` の畳み込みは NULL を無視し、全 NULL なら NULL、
    /// 同値では先に現れた値を残す。
    #[test]
    fn fold_min_max_ignores_nulls_and_keeps_first_on_ties() {
        use ExprValue::{Null, Scalar, Text};
        let v = |xs: Vec<ExprValue<'static>>| xs;
        assert_eq!(
            fold_min_max(
                MinMaxOp::Greatest,
                v(vec![Null, Scalar(1.0), Null, Scalar(3.0)])
            )
            .unwrap(),
            Scalar(3.0)
        );
        assert_eq!(
            fold_min_max(MinMaxOp::Least, v(vec![Scalar(2.0), Null, Scalar(-1.0)])).unwrap(),
            Scalar(-1.0)
        );
        assert_eq!(
            fold_min_max(MinMaxOp::Greatest, v(vec![Null, Null])).unwrap(),
            Null
        );
        assert_eq!(
            fold_min_max(
                MinMaxOp::Least,
                v(vec![Text("b".into()), Text("B".into()), Text("a".into())])
            )
            .unwrap(),
            Text("B".into())
        );
        // NaN は最大として扱い、引数順に依存しない（集約 MIN/MAX の total_cmp 順序と一致）。
        let nan = f64::NAN;
        for xs in [
            vec![Scalar(nan), Scalar(1.0), Scalar(2.0)],
            vec![Scalar(1.0), Scalar(nan), Scalar(2.0)],
            vec![Scalar(1.0), Scalar(2.0), Scalar(nan)],
        ] {
            match fold_min_max(MinMaxOp::Greatest, xs.clone()).unwrap() {
                Scalar(x) => assert!(x.is_nan()),
                other => panic!("unexpected {other:?}"),
            }
            assert_eq!(fold_min_max(MinMaxOp::Least, xs).unwrap(), Scalar(1.0));
        }
        // 型が混在した場合（束縛段の不変条件が崩れた場合）は Internal で拒否する。
        assert!(fold_min_max(MinMaxOp::Greatest, v(vec![Scalar(1.0), Text("a".into())])).is_err());
    }

    /// PR #373 codex-review 指摘 2 対応の回帰テスト: `sql::expr_program::ExprStep::Builtin`
    /// の実行時（行ループ）は arity 分の引数を [`MAX_BUILTIN_ARITY`] 長の固定配列
    /// （ヒープ確保なし）へ積んでから [`apply_builtin`] を呼ぶ。すべての
    /// [`BuiltinFn`] の arity がこの固定長に収まっていることを網羅的に検証し、
    /// 将来 arity の大きい組み込み関数が追加された際に固定長バッファの上限
    /// （実行時は `sql::expr_program::ExprProgram::eval` が `Internal` へ
    /// fail-closed に拒否する）と乖離しないようにする。
    #[test]
    fn builtin_arities_fit_max_arity() {
        for f in [
            BuiltinFn::VecNorm,
            BuiltinFn::VecSum,
            BuiltinFn::VecDiv,
            BuiltinFn::VectorDims,
            BuiltinFn::BinaryQuantize,
            BuiltinFn::L2Normalize,
            BuiltinFn::Subvector,
            BuiltinFn::Lower,
            BuiltinFn::Upper,
            BuiltinFn::Md5,
            BuiltinFn::Length,
            BuiltinFn::Substr2,
            BuiltinFn::Substr3,
            BuiltinFn::Lpad2,
            BuiltinFn::Lpad3,
            BuiltinFn::TsHeadline2(crate::headline_limits::HeadlineLimits::default()),
            BuiltinFn::TsHeadline3(crate::headline_limits::HeadlineLimits::default()),
            BuiltinFn::Rpad2,
            BuiltinFn::Rpad3,
            BuiltinFn::SplitPart,
            BuiltinFn::Concat2,
            BuiltinFn::TextConcat,
            BuiltinFn::Trim,
            BuiltinFn::Replace,
            BuiltinFn::Position,
            BuiltinFn::Left,
            BuiltinFn::Right,
            BuiltinFn::Reverse,
            BuiltinFn::Initcap,
            BuiltinFn::Abs,
            BuiltinFn::Round1,
            BuiltinFn::Round2,
            BuiltinFn::Trunc1,
            BuiltinFn::Trunc2,
            BuiltinFn::Floor,
            BuiltinFn::Ceil,
            BuiltinFn::Mod,
            BuiltinFn::Power,
            BuiltinFn::Sqrt,
            BuiltinFn::Ln,
            BuiltinFn::Log1,
            BuiltinFn::Log2,
            BuiltinFn::Exp,
            BuiltinFn::Sign,
            BuiltinFn::IntervalPart(DatePartField::Day),
            BuiltinFn::IntervalTrunc(DateTruncUnit::Day),
            BuiltinFn::JustifyHours,
            BuiltinFn::JustifyDays,
            BuiltinFn::JustifyInterval,
            BuiltinFn::TypedArith(BinOp::Add, NumericKind::Int4),
            BuiltinFn::Cast(crate::sql::cast_value::CastFn {
                from: crate::sql::cast_value::CastSrc::Int4,
                to: crate::sql::cast_value::CastDst::Int8,
            }),
        ] {
            let (params, _) = builtin_signature(f);
            assert!(
                params.len() <= MAX_BUILTIN_ARITY,
                "{f:?} arity {} exceeds MAX_BUILTIN_ARITY {MAX_BUILTIN_ARITY}",
                params.len()
            );
        }
    }

    /// codex-review P2 指摘の回帰テスト（`bind_concat`）: 多引数 `CONCAT` の
    /// 左畳み込みが新規生成する `BoundExpr::Builtin { f: Concat2, .. }`
    /// ラッパーノードが `node_budget` へ課金されることを固定する。
    /// `concat(label, label, label)` の課金内訳: 最上位の `Expr::Call` ノード
    /// 自身で 1（`bind_expr_in` が全 variant 共通で入口に課す 1 ノード分）、
    /// 各 `label` 参照で 1 ずつ計 3（同じく `bind_expr_in` の `Expr::Ident`
    /// 分岐）、畳み込みで新規生成する `Concat2` ラッパーノードが 2 個（合計
    /// 6 ノード）。修正前はラッパーノード分（2）が未計上のため実際のコストは
    /// 4 だったが、修正後は 6 ノード必要になる。予算 5 では（修正前の実コスト
    /// 4 なら成功するが）ラッパーノード込みで不足し `payload_too_large`
    /// （`54000`）で拒否されることを確認する。
    #[test]
    fn bind_concat_charges_fold_wrapper_nodes_against_node_budget() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();

        // 予算 6（Call ノード 1 + ident 参照 3 個 + Concat2 ラッパー 2 個）は
        // ちょうど足りる。
        let mut budget = 6usize;
        let (_, ty) = bind_expr(
            &call(
                "concat",
                vec![ident("label"), ident("label"), ident("label")],
            ),
            &schema,
            &registry,
            &mut budget,
        )
        .expect("budget of exactly 6 nodes should be sufficient");
        assert_eq!(ty, ExprType::Text);
        assert_eq!(budget, 0, "all 6 charged nodes should exhaust the budget");

        // 予算 5 はラッパーノード分を課金すると不足するため拒否される
        // （修正前は実コストが 4〔ラッパーノード未計上〕だったため誤って
        // 成功していた）。
        let mut budget = 5usize;
        let err = bind_expr(
            &call(
                "concat",
                vec![ident("label"), ident("label"), ident("label")],
            ),
            &schema,
            &registry,
            &mut budget,
        )
        .expect_err("budget of 4 nodes must be insufficient once wrapper nodes are charged");
        assert_eq!(err.wire_code(), "54000");
    }

    /// codex-review P1 指摘の回帰テスト（`bind_concat`）: `CONCAT` は NULL 引数を
    /// 空文字として扱い常に非 NULL を返す契約（AC2）だが、修正前は裸の
    /// `Expr::Null` を `bind_expr_in` に渡していたため `0A000`
    /// （`FeatureNotSupported`）で束縛段から拒否され、`CONCAT(NULL, 'x')` を
    /// 実行できなかった。`bind_null_aware`（`CASE`/`COALESCE` と共有）を使う
    /// ことで NULL リテラルを受理し、実行時は空文字として結合されることを
    /// 固定する。
    #[test]
    fn concat_with_null_literal_argument_binds_and_evaluates_as_empty_string() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = 100usize;
        let (bound, ty) = bind_expr(
            &call("concat", vec![Expr::Null, Expr::String("x".to_string())]),
            &schema,
            &registry,
            &mut budget,
        )
        .expect("concat(NULL, 'x') must bind successfully (NULL is empty string in CONCAT)");
        assert_eq!(ty, ExprType::Text);

        let value = eval_with_scalars(&bound, 1, &[], &[]).expect("evaluation must succeed");
        match value {
            ExprValue::Text(s) => assert_eq!(s.as_ref(), "x"),
            other => panic!("expected Text(\"x\"), got {other:?}"),
        }
    }

    /// [`concat_with_null_literal_argument_binds_and_evaluates_as_empty_string`]
    /// の追加ケース: 唯一の引数が NULL の場合（1 引数 CONCAT は自身と空文字の
    /// 結合として扱う既存契約と組み合わさる）も空文字を返す。
    #[test]
    fn concat_with_only_null_literal_argument_evaluates_as_empty_string() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = 100usize;
        let (bound, ty) = bind_expr(
            &call("concat", vec![Expr::Null]),
            &schema,
            &registry,
            &mut budget,
        )
        .expect("concat(NULL) must bind successfully");
        assert_eq!(ty, ExprType::Text);

        let value = eval_with_scalars(&bound, 1, &[], &[]).expect("evaluation must succeed");
        match value {
            ExprValue::Text(s) => assert_eq!(s.as_ref(), ""),
            other => panic!("expected Text(\"\"), got {other:?}"),
        }
    }

    /// [`apply_builtin`] がスライス（`&mut [Option<ExprValue>]`）で引数を受け取り、
    /// 呼び出し元が `Vec` を所有・生成する必要がないことを確認する
    /// 固定長配列をスタックに確保し、
    /// スライスとして渡すだけで組み込み関数が評価できることを型レベルで示す
    /// 実行例。
    #[test]
    fn apply_builtin_accepts_fixed_size_array_slice_without_owning_vec() {
        let mut args: [Option<ExprValue<'_>>; MAX_BUILTIN_ARITY] = [
            Some(ExprValue::Vector(Cow::Borrowed(&[3.0f32, 4.0][..]))),
            None,
            None,
        ];
        let result = apply_builtin(BuiltinFn::VecNorm, &mut args[..1]).expect("should evaluate");
        match result {
            ExprValue::Scalar(v) => assert!((v - 5.0).abs() < 1e-9),
            other => panic!("expected scalar, got {other:?}"),
        }
    }

    // --- 数値スカラー関数群（Issue #920・SQL-26） -------------------------------

    #[test]
    fn round_resolves_to_round1_for_a_single_argument() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let (bound, ty) = bind_expr(
            &call("round", vec![num("2.5")]),
            &schema,
            &registry,
            &mut budget,
        )
        .expect("bind should succeed");
        assert_eq!(ty, ExprType::Scalar);
        assert!(matches!(
            bound,
            BoundExpr::Builtin {
                f: BuiltinFn::Round1,
                ..
            }
        ));
        let value = eval(&bound, 1, &[0.0, 0.0, 0.0]).expect("eval should succeed");
        assert_eq!(value, ExprValue::Scalar(3.0));
    }

    #[test]
    fn round_resolves_to_round2_for_two_arguments() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let (bound, _) = bind_expr(
            &call("round", vec![num("3.14159"), num("2")]),
            &schema,
            &registry,
            &mut budget,
        )
        .expect("bind should succeed");
        assert!(matches!(
            bound,
            BoundExpr::Builtin {
                f: BuiltinFn::Round2,
                ..
            }
        ));
    }

    #[test]
    fn trunc_resolves_by_arity_and_evaluates() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        for (args, want_two, expected) in [
            (vec![num("42.8")], false, 42.0),
            (vec![num("1234.5678"), num("-2")], true, 1200.0),
        ] {
            let mut budget = MAX_EXPR_NODES;
            let (bound, ty) = bind_expr(&call("trunc", args), &schema, &registry, &mut budget)
                .expect("bind should succeed");
            assert_eq!(ty, ExprType::Scalar);
            let ok = match &bound {
                BoundExpr::Builtin { f, .. } => {
                    *f == if want_two {
                        BuiltinFn::Trunc2
                    } else {
                        BuiltinFn::Trunc1
                    }
                }
                _ => false,
            };
            assert!(ok);
            let value = eval(&bound, 1, &[0.0, 0.0, 0.0]).expect("eval should succeed");
            assert_eq!(value, ExprValue::Scalar(expected));
        }
    }

    #[test]
    fn trunc_with_wrong_arity_is_rejected_at_bind_time() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let err = bind_expr(&call("trunc", vec![]), &schema, &registry, &mut budget).unwrap_err();
        assert_eq!(err.wire_code(), "42883");
    }

    #[test]
    fn round_with_wrong_arity_is_rejected_at_bind_time() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let err = bind_expr(&call("round", vec![]), &schema, &registry, &mut budget).unwrap_err();
        assert_eq!(err.wire_code(), "42883");
    }

    #[test]
    fn numeric_builtin_functions_evaluate_end_to_end() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let cases: &[(&str, Vec<Expr>, f64)] = &[
            ("abs", vec![bin(BinOp::Sub, num("0"), num("3"))], 3.0),
            ("floor", vec![num("2.9")], 2.0),
            ("ceil", vec![num("2.1")], 3.0),
            ("ceiling", vec![num("2.1")], 3.0),
            ("sqrt", vec![num("9")], 3.0),
            ("ln", vec![num("1")], 0.0),
            ("log", vec![num("100")], 2.0),
            ("log", vec![num("2"), num("8")], 3.0),
            ("exp", vec![num("0")], 1.0),
            ("sign", vec![bin(BinOp::Sub, num("0"), num("5"))], -1.0),
        ];
        for (name, args, expected) in cases {
            let mut budget = MAX_EXPR_NODES;
            let (bound, ty) = bind_expr(&call(name, args.clone()), &schema, &registry, &mut budget)
                .unwrap_or_else(|e| panic!("bind {name} should succeed: {e:?}"));
            assert_eq!(ty, ExprType::Scalar);
            let value = eval(&bound, 1, &[0.0, 0.0, 0.0])
                .unwrap_or_else(|e| panic!("eval {name} should succeed: {e:?}"));
            assert_eq!(value, ExprValue::Scalar(*expected), "function {name}");
        }

        let mut budget = MAX_EXPR_NODES;
        let (bound, _) = bind_expr(
            &call("mod", vec![num("5"), num("3")]),
            &schema,
            &registry,
            &mut budget,
        )
        .expect("bind mod should succeed");
        assert_eq!(
            eval(&bound, 1, &[0.0, 0.0, 0.0]).unwrap(),
            ExprValue::Scalar(2.0)
        );

        let mut budget = MAX_EXPR_NODES;
        let (bound, _) = bind_expr(
            &call("power", vec![num("2"), num("10")]),
            &schema,
            &registry,
            &mut budget,
        )
        .expect("bind power should succeed");
        assert_eq!(
            eval(&bound, 1, &[0.0, 0.0, 0.0]).unwrap(),
            ExprValue::Scalar(1024.0)
        );
    }

    #[test]
    fn power_overflow_is_rejected_with_numeric_out_of_range_at_eval_time() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let (bound, _) = bind_expr(
            &call("power", vec![num("10"), num("400")]),
            &schema,
            &registry,
            &mut budget,
        )
        .expect("bind should succeed");
        let err = eval(&bound, 1, &[0.0, 0.0, 0.0]).unwrap_err();
        assert_eq!(err.wire_code(), "22003");
    }

    #[test]
    fn sqrt_of_negative_is_rejected_with_22000_at_eval_time() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let expr = call("sqrt", vec![bin(BinOp::Sub, num("0"), num("1"))]);
        let (bound, _) =
            bind_expr(&expr, &schema, &registry, &mut budget).expect("bind should succeed");
        let err = eval(&bound, 1, &[0.0, 0.0, 0.0]).unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    #[test]
    fn defining_a_udf_named_round_is_rejected_as_reserved() {
        let mut registry = UdfRegistry::default();
        let err =
            define_function(&mut registry, "round", &["x".to_string()], &ident("x")).unwrap_err();
        assert_eq!(err.wire_code(), "42723");
    }

    #[test]
    fn defining_and_calling_a_udf_named_after_an_unimplemented_non_deterministic_function_succeeds()
    {
        // 未実装の非決定的関数名（`random`）や、
        // 括弧付き呼び出しが `Expr::Call` のまま残る `current_timestamp` という名前の UDF は
        // 従来どおり登録・呼び出せる。`now` 等の現在時刻関数名は Issue #1586（SQL-37）で
        // 予約名になった（次のテスト）。
        let schema = schema_with_vector();
        for name in ["random", "current_timestamp"] {
            let mut registry = UdfRegistry::default();
            define_function(&mut registry, name, &[], &num("1.0"))
                .unwrap_or_else(|e| panic!("definition of {name} should succeed, got {e:?}"));

            let mut budget = MAX_EXPR_NODES;
            let (bound, ty) = bind_expr(&call(name, vec![]), &schema, &registry, &mut budget)
                .unwrap_or_else(|e| panic!("call to {name} should bind, got {e:?}"));
            assert_eq!(ty, ExprType::Scalar, "function name {name}");
            let value = eval(&bound, 1, &[0.0, 0.0, 0.0])
                .unwrap_or_else(|e| panic!("call to {name} should evaluate, got {e:?}"));
            assert_eq!(value, ExprValue::Scalar(1.0), "function name {name}");
        }
    }

    #[test]
    fn current_time_function_names_are_reserved_for_udfs() {
        // SQL-37・SQL-26（Issue #1586）: 同名 UDF の定義は `42723`。
        for name in [
            "now",
            "transaction_timestamp",
            "statement_timestamp",
            "clock_timestamp",
        ] {
            let mut registry = UdfRegistry::default();
            let err = define_function(&mut registry, name, &[], &num("1.0")).unwrap_err();
            assert_eq!(err.wire_code(), "42723", "function name {name}");
        }
    }

    #[test]
    fn quantifier_names_are_reserved_for_udfs() {
        // Issue #1603（TABLE-35 ポインタ）: ANY／SOME／ALL は量化子として予約され、
        // 同名 UDF（宣言的・WASM とも）の定義は `42723`（大文字小文字を区別しない）。
        for name in ["any", "some", "all", "ANY", "Some"] {
            let mut registry = UdfRegistry::default();
            let err = define_function(&mut registry, name, &[], &num("1.0")).unwrap_err();
            assert_eq!(err.wire_code(), "42723", "function name {name}");
        }
    }

    /// 単純 CASE の被演算子が副作用関数（`nextval`・`setval`）を含む場合、被演算子は分岐ごとに
    /// 再評価されるため、式位置の拒否（`0A000`）で fail-closed になる（Issue #3279 のレビュー指摘）。
    #[test]
    fn simple_case_operand_with_side_effect_function_is_rejected() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        for name in ["nextval", "setval"] {
            let case = Expr::Case {
                operand: Some(Box::new(call(name, vec![Expr::String("s".to_string())]))),
                whens: vec![
                    (
                        Expr::Number("1".to_string()),
                        Expr::Number("10".to_string()),
                    ),
                    (
                        Expr::Number("2".to_string()),
                        Expr::Number("20".to_string()),
                    ),
                ],
                else_result: None,
            };
            let mut budget = MAX_EXPR_NODES;
            let err = bind_expr(&case, &schema, &registry, &mut budget).unwrap_err();
            assert_eq!(err.wire_code(), "0A000", "function {name}");
        }
    }

    /// 単純 CASE の被演算子が文字列リテラル（unknown）のとき、数値の比較値との比較は
    /// PostgreSQL と同じく text と数値の比較として拒否する（Issue #3279 のレビュー指摘）。
    #[test]
    fn simple_case_unknown_string_operand_is_not_coerced_to_numeric_when_value() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mk = |v: Expr| Expr::Case {
            operand: Some(Box::new(Expr::String("1".to_string()))),
            whens: vec![(v, Expr::String("yes".to_string()))],
            else_result: Some(Box::new(Expr::String("no".to_string()))),
        };
        let mut budget = MAX_EXPR_NODES;
        let err = bind_expr(
            &mk(Expr::Number("1".to_string())),
            &schema,
            &registry,
            &mut budget,
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "42804");
        let mut budget = MAX_EXPR_NODES;
        assert!(bind_expr(
            &mk(Expr::String("1".to_string())),
            &schema,
            &registry,
            &mut budget
        )
        .is_ok());
    }

    #[test]
    fn calling_an_unknown_non_deterministic_function_is_rejected_with_42883() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let err = bind_expr(&call("random", vec![]), &schema, &registry, &mut budget).unwrap_err();
        assert_eq!(err.wire_code(), "42883");
    }

    #[test]
    fn current_time_functions_without_a_clock_are_rejected_with_0a000() {
        // 時計を確定していない文脈（INSERT・UPDATE・CHECK・DEFAULT 等）は fail-closed。
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        for name in [
            "now",
            "transaction_timestamp",
            "statement_timestamp",
            "clock_timestamp",
        ] {
            let mut budget = MAX_EXPR_NODES;
            let err = bind_expr(&call(name, vec![]), &schema, &registry, &mut budget).unwrap_err();
            assert_eq!(err.wire_code(), "0A000", "function name {name}");
        }
        let mut budget = MAX_EXPR_NODES;
        let kw = Expr::ValueFunction {
            kind: ValueFunctionKind::CurrentTimestamp,
            precision: None,
        };
        let err = bind_expr(&kw, &schema, &registry, &mut budget).unwrap_err();
        assert_eq!(err.wire_code(), "0A000");
    }

    #[test]
    fn current_time_functions_bind_to_the_scope_clock() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let clock = StatementClock {
            txn_start_micros: 1_700_000_123_456_789,
            stmt_start_micros: 1_700_000_999_000_000,
        };
        let _scope = time_fn::ClockScope::enter(clock);
        let bind = |e: Expr| {
            let mut budget = MAX_EXPR_NODES;
            bind_expr(&e, &schema, &registry, &mut budget)
        };
        for name in ["now", "transaction_timestamp"] {
            let (b, ty) = bind(call(name, vec![])).expect("bind");
            assert_eq!(b, BoundExpr::Timestamp(clock.txn_start_micros));
            assert_eq!(ty, ExprType::Timestamp);
        }
        let (b, _) = bind(call("statement_timestamp", vec![])).expect("bind");
        assert_eq!(b, BoundExpr::Timestamp(clock.stmt_start_micros));
        let (b, ty) = bind(Expr::ValueFunction {
            kind: ValueFunctionKind::CurrentTimestamp,
            precision: Some(0),
        })
        .expect("bind");
        assert_eq!(b, BoundExpr::Timestamp(1_700_000_123_000_000));
        assert_eq!(ty, ExprType::Timestamp);
        let (b, ty) = bind(Expr::ValueFunction {
            kind: ValueFunctionKind::CurrentDate,
            precision: None,
        })
        .expect("bind");
        assert_eq!(
            b,
            BoundExpr::Date(
                i32::try_from(clock.txn_start_micros / crate::datetime::MICROS_PER_DAY).unwrap()
            )
        );
        assert_eq!(ty, ExprType::Date);
        // 範囲外の精度は 22023、TIME 系は 0A000、引数付きは 42883。
        let err = bind(Expr::ValueFunction {
            kind: ValueFunctionKind::LocalTimestamp,
            precision: Some(7),
        })
        .unwrap_err();
        assert_eq!(err.wire_code(), "22023");
        let err = bind(Expr::ValueFunction {
            kind: ValueFunctionKind::CurrentTime,
            precision: None,
        })
        .unwrap_err();
        assert_eq!(err.wire_code(), "0A000");
        let err = bind(call("now", vec![num("1")])).unwrap_err();
        assert_eq!(err.wire_code(), "42883");
    }

    #[test]
    fn clock_timestamp_is_not_folded_and_is_evaluated_per_call() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let clock = StatementClock {
            txn_start_micros: 1,
            stmt_start_micros: 1,
        };
        let _scope = time_fn::ClockScope::enter(clock);
        let mut budget = MAX_EXPR_NODES;
        let (bound, ty) = bind_expr(
            &call("clock_timestamp", vec![]),
            &schema,
            &registry,
            &mut budget,
        )
        .expect("bind");
        assert_eq!(ty, ExprType::Timestamp);
        assert!(matches!(
            bound,
            BoundExpr::Builtin {
                f: BuiltinFn::ClockTimestamp,
                ..
            }
        ));
        assert!(!is_foldable_builtin(BuiltinFn::ClockTimestamp));
        let a = eval(&bound, 1, &[0.0, 0.0, 0.0]).expect("eval");
        let b = eval(&bound, 1, &[0.0, 0.0, 0.0]).expect("eval");
        let (ExprValue::Timestamp(a), ExprValue::Timestamp(b)) = (a, b) else {
            panic!("expected timestamps");
        };
        assert!(a > clock.txn_start_micros && b >= a);
    }

    // --- IS [NOT] DISTINCT FROM（対象ビヘイビア: SQL-54。Issue #1783） --------

    /// 値レベルの真理値表: 両辺 NULL は区別なし・片側 NULL は区別あり・非 NULL 同士は `=` の否定。
    /// 結果は常に `Bool`（NULL を返さない）で、`negated` は反転するだけ。
    #[test]
    fn eval_is_distinct_from_truth_table() {
        let one = || ExprValue::Scalar(1.0);
        let two = || ExprValue::Scalar(2.0);
        let null = || ExprValue::Null;
        for (l, r, distinct) in [
            (one(), one(), false),
            (one(), two(), true),
            (one(), null(), true),
            (null(), one(), true),
            (null(), null(), false),
        ] {
            assert_eq!(
                eval_is_distinct_from(false, l.clone(), r.clone()).expect("distinct"),
                ExprValue::Bool(distinct)
            );
            assert_eq!(
                eval_is_distinct_from(true, l, r).expect("not distinct"),
                ExprValue::Bool(!distinct)
            );
        }
        // TEXT・DATE も `=` の否定と同じ。
        assert_eq!(
            eval_is_distinct_from(
                false,
                ExprValue::Text(std::borrow::Cow::Borrowed("a")),
                ExprValue::Text(std::borrow::Cow::Borrowed("b"))
            )
            .expect("text"),
            ExprValue::Bool(true)
        );
        assert_eq!(
            eval_is_distinct_from(true, ExprValue::Date(5), ExprValue::Date(5)).expect("date"),
            ExprValue::Bool(true)
        );
    }

    /// 束縛と評価: 結果型は `Bool`。`NULL` 側は `BoundExpr::Null` で、片側・両側 `NULL` も束縛できる。
    #[test]
    fn bind_and_eval_is_distinct_from_with_null_operands() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mk = |negated: bool, lhs: Expr, rhs: Expr| Expr::IsDistinctFrom {
            negated,
            lhs: Box::new(lhs),
            rhs: Box::new(rhs),
        };
        let run = |expr: &Expr, id: u64| {
            let mut budget = MAX_EXPR_NODES;
            let (bound, ty) =
                bind_expr(expr, &schema, &registry, &mut budget).expect("bind should succeed");
            assert_eq!(ty, ExprType::Bool);
            assert!(matches!(bound, BoundExpr::IsDistinctFrom { .. }));
            eval(&bound, id, &[0.0, 0.0, 0.0]).expect("eval")
        };
        // 非 NULL 同士（`id` は疑似列）。
        assert_eq!(
            run(&mk(false, ident("id"), num("2")), 2),
            ExprValue::Bool(false)
        );
        assert_eq!(
            run(&mk(false, ident("id"), num("2")), 3),
            ExprValue::Bool(true)
        );
        assert_eq!(
            run(&mk(true, ident("id"), num("2")), 2),
            ExprValue::Bool(true)
        );
        // 片側 NULL（常に「区別あり」）・両側 NULL（常に「区別なし」）。
        assert_eq!(
            run(&mk(false, Expr::Null, ident("id")), 1),
            ExprValue::Bool(true)
        );
        assert_eq!(
            run(&mk(false, Expr::Null, Expr::Null), 1),
            ExprValue::Bool(false)
        );
        assert_eq!(
            run(&mk(true, Expr::Null, Expr::Null), 1),
            ExprValue::Bool(true)
        );
    }

    /// 日時型でない被演算子は事前束縛と `=` 経路で二重に課金されない（約 600 ノードの数値式と
    /// 文字列リテラルの比較が `MAX_EXPR_NODES` 以内で成功する）。
    #[test]
    fn is_distinct_from_string_literal_does_not_double_charge_node_budget() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut big = ident("id");
        for _ in 0..290 {
            big = bin(BinOp::Add, big, num("1"));
        }
        let expr = Expr::IsDistinctFrom {
            negated: false,
            lhs: Box::new(big),
            rhs: Box::new(Expr::String("1".to_string())),
        };
        let mut budget = MAX_EXPR_NODES;
        let (_, ty) = bind_expr(&expr, &schema, &registry, &mut budget).expect("bind");
        assert_eq!(ty, ExprType::Bool);
    }

    /// TIME／TIMESTAMPTZ 列と型なし文字列リテラルの `IS [NOT] DISTINCT FROM` は、相手の型で
    /// リテラルを解釈して束縛できる（両辺の順序・否定の両方）。
    #[test]
    fn is_distinct_from_time_and_timestamptz_text_literals() {
        let schema = TableSchema::new(
            "docs",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(3), false),
                ColumnDef::new("t", ColumnType::Time, true),
                ColumnDef::new("tz", ColumnType::TimestampTz, true),
            ],
        );
        let registry = UdfRegistry::default();
        for (col, lit) in [("t", "12:00:00"), ("tz", "2024-01-01 00:00:00+00")] {
            for (negated, lit_left) in [(false, false), (true, false), (false, true), (true, true)]
            {
                let (l, r) = if lit_left {
                    (Expr::String(lit.to_string()), ident(col))
                } else {
                    (ident(col), Expr::String(lit.to_string()))
                };
                let expr = Expr::IsDistinctFrom {
                    negated,
                    lhs: Box::new(l),
                    rhs: Box::new(r),
                };
                let mut budget = MAX_EXPR_NODES;
                let (bound, ty) =
                    bind_expr(&expr, &schema, &registry, &mut budget).expect("bind should succeed");
                assert_eq!(ty, ExprType::Bool);
                assert!(matches!(bound, BoundExpr::IsDistinctFrom { .. }));
            }
        }
        // 不正な書式は拒否する。
        let bad = Expr::IsDistinctFrom {
            negated: false,
            lhs: Box::new(ident("t")),
            rhs: Box::new(Expr::String("not-a-time".to_string())),
        };
        let mut budget = MAX_EXPR_NODES;
        assert!(bind_expr(&bad, &schema, &registry, &mut budget).is_err());
    }

    /// jsonb 列と素の `NULL` の `IS [NOT] DISTINCT FROM` は束縛できる。
    #[test]
    fn is_distinct_from_accepts_jsonb_with_bare_null() {
        let schema = TableSchema::new(
            "docs",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(3), false),
                ColumnDef::new("doc", ColumnType::Jsonb, true),
            ],
        );
        let registry = UdfRegistry::default();
        let expr = Expr::IsDistinctFrom {
            negated: false,
            lhs: Box::new(ident("doc")),
            rhs: Box::new(Expr::Null),
        };
        let mut budget = MAX_EXPR_NODES;
        let (_, ty) = bind_expr(&expr, &schema, &registry, &mut budget).expect("bind");
        assert_eq!(ty, ExprType::Bool);
    }

    // --- CASE／COALESCE／NULLIF（対象ビヘイビア: SQL-26。Issue #921） ----------

    fn case_expr(whens: Vec<(Expr, Expr)>, else_result: Option<Expr>) -> Expr {
        Expr::Case {
            operand: None,
            whens,
            else_result: else_result.map(Box::new),
        }
    }

    #[test]
    fn case_selects_matching_branch_and_evaluates_like_expanded_expression() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let expr = case_expr(
            vec![(bin(BinOp::Gt, ident("id"), num("1")), num("10"))],
            Some(num("0")),
        );
        let (bound, ty) =
            bind_expr(&expr, &schema, &registry, &mut budget).expect("bind should succeed");
        assert_eq!(ty, ExprType::Scalar);
        assert_eq!(
            eval(&bound, 2, &[0.0, 0.0, 0.0]).unwrap(),
            ExprValue::Scalar(10.0)
        );
        assert_eq!(
            eval(&bound, 1, &[0.0, 0.0, 0.0]).unwrap(),
            ExprValue::Scalar(0.0)
        );
    }

    #[test]
    fn case_without_else_evaluates_to_null_when_no_branch_matches() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let expr = case_expr(
            vec![(bin(BinOp::Gt, ident("id"), num("100")), num("1"))],
            None,
        );
        let (bound, _) =
            bind_expr(&expr, &schema, &registry, &mut budget).expect("bind should succeed");
        assert_eq!(eval(&bound, 1, &[0.0, 0.0, 0.0]).unwrap(), ExprValue::Null);
    }

    #[test]
    fn case_does_not_evaluate_unselected_branch_division_by_zero() {
        // 選ばれない分岐の 0 除算はエラーにならない（defer-on-error。
        // `sql::expr_program` のステップ列コンパイルと同じ契約）。
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let expr = case_expr(
            vec![(bin(BinOp::Eq, num("1"), num("1")), num("1"))],
            Some(bin(BinOp::Div, num("1"), num("0"))),
        );
        let (bound, _) =
            bind_expr(&expr, &schema, &registry, &mut budget).expect("bind should succeed");
        assert_eq!(
            eval(&bound, 1, &[0.0, 0.0, 0.0]).unwrap(),
            ExprValue::Scalar(1.0)
        );
    }

    #[test]
    fn case_when_condition_must_be_bool_else_datatype_mismatch() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let expr = case_expr(vec![(num("1"), num("1"))], Some(num("0")));
        let err = bind_expr(&expr, &schema, &registry, &mut budget).unwrap_err();
        assert_eq!(err.wire_code(), "42804");
    }

    #[test]
    fn case_branch_type_mismatch_is_datatype_mismatch() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let expr = case_expr(
            vec![(bin(BinOp::Eq, num("1"), num("1")), ident("embedding"))],
            Some(num("0")),
        );
        let err = bind_expr(&expr, &schema, &registry, &mut budget).unwrap_err();
        assert_eq!(err.wire_code(), "42804");
    }

    #[test]
    fn case_with_only_null_results_is_feature_not_supported() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let expr = case_expr(vec![(bin(BinOp::Eq, num("1"), num("1")), Expr::Null)], None);
        let err = bind_expr(&expr, &schema, &registry, &mut budget).unwrap_err();
        assert_eq!(err.wire_code(), "0A000");
    }

    #[test]
    fn bare_null_outside_case_coalesce_nullif_is_feature_not_supported() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let err = bind_expr(&Expr::Null, &schema, &registry, &mut budget).unwrap_err();
        assert_eq!(err.wire_code(), "0A000");
    }

    #[test]
    fn coalesce_returns_first_non_null_argument() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let expr = Expr::Coalesce(vec![Expr::Null, Expr::Null, num("7"), num("8")]);
        let (bound, ty) =
            bind_expr(&expr, &schema, &registry, &mut budget).expect("bind should succeed");
        assert_eq!(ty, ExprType::Scalar);
        assert_eq!(
            eval(&bound, 1, &[0.0, 0.0, 0.0]).unwrap(),
            ExprValue::Scalar(7.0)
        );
    }

    #[test]
    fn coalesce_all_null_arguments_is_feature_not_supported() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let expr = Expr::Coalesce(vec![Expr::Null, Expr::Null]);
        let err = bind_expr(&expr, &schema, &registry, &mut budget).unwrap_err();
        assert_eq!(err.wire_code(), "0A000");
    }

    #[test]
    fn coalesce_argument_type_mismatch_is_datatype_mismatch() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let expr = Expr::Coalesce(vec![num("1"), ident("embedding")]);
        let err = bind_expr(&expr, &schema, &registry, &mut budget).unwrap_err();
        assert_eq!(err.wire_code(), "42804");
    }

    #[test]
    fn nullif_returns_null_when_equal_and_lhs_when_different() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let expr = Expr::NullIf(Box::new(ident("id")), Box::new(num("2")));
        let (bound, ty) =
            bind_expr(&expr, &schema, &registry, &mut budget).expect("bind should succeed");
        assert_eq!(ty, ExprType::Scalar);
        assert_eq!(eval(&bound, 2, &[0.0, 0.0, 0.0]).unwrap(), ExprValue::Null);
        assert_eq!(
            eval(&bound, 3, &[0.0, 0.0, 0.0]).unwrap(),
            ExprValue::Scalar(3.0)
        );
    }

    #[test]
    fn nullif_rhs_null_returns_lhs() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let expr = Expr::NullIf(Box::new(num("5")), Box::new(Expr::Null));
        let (bound, _) =
            bind_expr(&expr, &schema, &registry, &mut budget).expect("bind should succeed");
        assert_eq!(
            eval(&bound, 1, &[0.0, 0.0, 0.0]).unwrap(),
            ExprValue::Scalar(5.0)
        );
    }

    #[test]
    fn nullif_both_null_is_feature_not_supported() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let expr = Expr::NullIf(Box::new(Expr::Null), Box::new(Expr::Null));
        let err = bind_expr(&expr, &schema, &registry, &mut budget).unwrap_err();
        assert_eq!(err.wire_code(), "0A000");
    }

    #[test]
    fn nullif_vector_argument_is_datatype_mismatch() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let expr = Expr::NullIf(Box::new(ident("embedding")), Box::new(num("1")));
        let err = bind_expr(&expr, &schema, &registry, &mut budget).unwrap_err();
        assert_eq!(err.wire_code(), "42804");
    }

    #[test]
    fn defining_a_function_named_coalesce_or_nullif_is_rejected() {
        let mut registry = UdfRegistry::default();
        let err = define_function(&mut registry, "coalesce", &["x".to_string()], &ident("x"))
            .unwrap_err();
        assert_eq!(err.wire_code(), "42723");
        let err =
            define_function(&mut registry, "NULLIF", &["x".to_string()], &ident("x")).unwrap_err();
        assert_eq!(err.wire_code(), "42723");
    }

    #[test]
    fn defining_a_function_named_case_is_rejected() {
        // レビュー指摘の回帰テスト（Issue #921）: `CASE` は `parse_primary_expr`
        // が `'('` の有無を見ず常に文脈的キーワードとして消費するため、同名の
        // UDF を許すと `case(...)` という呼び出しが構文解析段で CASE 式に
        // 吸われ、定義した UDF を呼び出す手段が無くなってしまう。`COALESCE`／
        // `NULLIF` と同じ理由で定義時に拒否する。
        let mut registry = UdfRegistry::default();
        let err =
            define_function(&mut registry, "case", &["x".to_string()], &ident("x")).unwrap_err();
        assert_eq!(err.wire_code(), "42723");
    }

    #[test]
    fn case_nesting_beyond_limit_is_rejected_at_bind_time() {
        // 束縛段のネスト上限（`MAX_CASE_NESTING`）を、構文段を経由せず直接
        // ネストした `Expr::Coalesce` を組み立てて検査する。
        let mut expr = num("1");
        for _ in 0..=MAX_CASE_NESTING {
            expr = Expr::Coalesce(vec![expr]);
        }
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let err = bind_expr(&expr, &schema, &registry, &mut budget).unwrap_err();
        assert_eq!(err.wire_code(), "54000");
    }

    #[test]
    fn case_nesting_beyond_limit_is_rejected_after_udf_argument_inlining() {
        // codex-review PR #1101 指摘（対象ビヘイビア: SQL-26。Issue #921）:
        // 実引数が単体では上限 `MAX_CASE_NESTING` ちょうど（合法）でも、その
        // 実引数を本体側でさらに `COALESCE` に包む UDF に渡すと、展開後の
        // 実効ネストが上限を超える。呼び出し元の実引数束縛（合法）・UDF 本体の
        // 定義時検証（`ident("x")` のみで合法）のどちらの計測時点でも単独では
        // 超過が見えないため、`Expr::Ident` によるパラメータ展開時に検査しないと
        // すり抜ける（`max_bound_case_nesting` 参照）。
        let mut registry = UdfRegistry::default();
        define_function(
            &mut registry,
            "wrap_once",
            &["x".to_string()],
            &Expr::Coalesce(vec![ident("x")]),
        )
        .expect("defining a 1-level-nesting UDF body should succeed");

        let mut nested_arg = num("1");
        for _ in 0..MAX_CASE_NESTING {
            nested_arg = Expr::Coalesce(vec![nested_arg]);
        }
        // 実引数単体（`nested_arg`）はちょうど `MAX_CASE_NESTING` 段で合法。
        let schema = schema_with_vector();
        let mut budget = MAX_EXPR_NODES;
        bind_expr(&nested_arg, &schema, &UdfRegistry::default(), &mut budget)
            .expect("the argument alone must still be within the limit");

        let call_expr = call("wrap_once", vec![nested_arg]);
        let mut budget = MAX_EXPR_NODES;
        let err = bind_expr(&call_expr, &schema, &registry, &mut budget).unwrap_err();
        assert_eq!(err.wire_code(), "54000");
    }

    #[test]
    fn references_embedding_true_through_case_branch() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let expr = case_expr(
            vec![(bin(BinOp::Eq, num("1"), num("1")), ident("embedding"))],
            Some(ident("embedding")),
        );
        let (bound, _) =
            bind_expr(&expr, &schema, &registry, &mut budget).expect("bind should succeed");
        assert!(references_embedding(&bound));
    }

    #[test]
    fn vector_ref_evaluates_to_null_when_embedding_is_empty() {
        // `embedding` が空スライス（Issue #921。`VECTOR` 列が NULL。呼び出し元は非 NULL なら実データ・NULL なら空
        // スライスで揃えて渡す契約）の行では `VectorRef` 自体が NULL として
        // 評価される。`vec_norm(embedding)` のような builtin もこの NULL を
        // strict 関数契約（`apply_builtin`）でそのまま伝播する。
        assert_eq!(
            eval(&BoundExpr::VectorRef, 1, &[]).unwrap(),
            ExprValue::Null
        );
        let vec_norm_expr = BoundExpr::Builtin {
            f: BuiltinFn::VecNorm,
            args: vec![BoundExpr::VectorRef],
        };
        assert_eq!(eval(&vec_norm_expr, 1, &[]).unwrap(), ExprValue::Null);
    }

    #[test]
    fn case_selected_branch_without_embedding_reference_ignores_empty_embedding() {
        // `references_embedding` は式木全体を静的に走査するため、`CASE` の選ばれない分岐にだけ
        // embedding 参照がある式も「embedding を参照する式」に数える（Issue #921）。実際に選択される
        // 分岐（`THEN` 側）が embedding を参照しない場合は、`embedding` が空スライスでも選ばれた
        // 分岐の値がそのまま返る必要がある（`Case` の短絡評価契約。`eval` の `Case` 分岐参照）。
        let expr = bound_case_expr(
            vec![(
                BoundExpr::Binary {
                    op: BinOp::Eq,
                    lhs: Box::new(BoundExpr::IdRef),
                    rhs: Box::new(BoundExpr::Number(2.0)),
                },
                BoundExpr::Number(1.0),
            )],
            BoundExpr::Builtin {
                f: BuiltinFn::VecNorm,
                args: vec![BoundExpr::VectorRef],
            },
        );
        assert_eq!(eval(&expr, 2, &[]).unwrap(), ExprValue::Scalar(1.0));
    }

    /// [`references_embedding_true_through_case_branch`] 等の `case_expr`
    /// ヘルパーは `Expr`（構文段）向けのため、束縛後の `BoundExpr::Case` を
    /// 直接組み立てる本テスト専用の小さなヘルパー。
    fn bound_case_expr(whens: Vec<(BoundExpr, BoundExpr)>, else_result: BoundExpr) -> BoundExpr {
        BoundExpr::Case {
            whens,
            else_result: Box::new(else_result),
        }
    }

    fn schema_with_numeric_columns() -> TableSchema {
        TableSchema::new(
            "docs",
            vec![
                ColumnDef::new("qty", ColumnType::Integer, true),
                ColumnDef::new("total", ColumnType::BigInt, true),
                ColumnDef::new("ratio", ColumnType::Real, true),
                ColumnDef::new("score", ColumnType::Double, true),
            ],
        )
    }

    /// 数値 4 型の列参照は `BoundExpr::ColumnRef`（`ExprType::Scalar`）へ束縛される
    /// （Issue #1183。`WHERE`／投影／`CHECK` で共通）。
    #[test]
    fn bind_expr_binds_numeric_columns_as_column_ref() {
        let schema = schema_with_numeric_columns();
        let registry = UdfRegistry::default();
        for (name, index) in [("qty", 0), ("total", 1), ("ratio", 2), ("score", 3)] {
            let mut budget = MAX_EXPR_NODES;
            let (bound, ty) = bind_expr(&ident(name), &schema, &registry, &mut budget)
                .unwrap_or_else(|e| panic!("{name} must bind: {e:?}"));
            assert_eq!(ty, ExprType::Scalar, "{name}");
            assert_eq!(bound, BoundExpr::ColumnRef { index }, "{name}");
        }
    }

    /// 数値列以外（BOOLEAN 等）の式内参照は引き続き拒否される。
    #[test]
    fn bind_expr_still_rejects_non_numeric_columns() {
        let schema = TableSchema::new(
            "docs",
            vec![ColumnDef::new("flag", ColumnType::Boolean, false)],
        );
        let registry = UdfRegistry::default();
        let mut budget = MAX_EXPR_NODES;
        let err = bind_expr(&ident("flag"), &schema, &registry, &mut budget)
            .expect_err("BOOLEAN column must still be rejected");
        assert!(err
            .to_string()
            .contains("BOOLEAN columns are not supported"));
    }

    /// [`eval_with_scalars`]（`BoundExpr::ColumnRef`）の値変換規則（設計 D-2）:
    /// INTEGER/REAL は常に正確に表現でき、BIGINT は `2^53` 以下でのみ正確に
    /// 表現できる。NULL は `ExprValue::Null` として伝播する（三値論理）。
    #[test]
    fn eval_with_scalars_numeric_column_ref_conversion_rules() {
        let expr = BoundExpr::ColumnRef { index: 0 };

        let scalars = [Some(ScalarRef::Integer(-7))];
        assert_eq!(
            eval_with_scalars(&expr, 1, &[], &scalars).unwrap(),
            ExprValue::Scalar(-7.0)
        );

        let scalars = [Some(ScalarRef::Real(1.5))];
        assert_eq!(
            eval_with_scalars(&expr, 1, &[], &scalars).unwrap(),
            ExprValue::Scalar(1.5)
        );

        let scalars = [Some(ScalarRef::Double(2.25))];
        assert_eq!(
            eval_with_scalars(&expr, 1, &[], &scalars).unwrap(),
            ExprValue::Scalar(2.25)
        );

        let scalars = [Some(ScalarRef::BigInt(1i64 << 52))];
        assert_eq!(
            eval_with_scalars(&expr, 1, &[], &scalars).unwrap(),
            ExprValue::Scalar((1i64 << 52) as f64)
        );

        let too_big = (1i64 << 53) + 1;
        let scalars = [Some(ScalarRef::BigInt(too_big))];
        assert!(eval_with_scalars(&expr, 1, &[], &scalars).is_err());

        let scalars: [Option<ScalarRef<'_>>; 1] = [None];
        assert_eq!(
            eval_with_scalars(&expr, 1, &[], &scalars).unwrap(),
            ExprValue::Null
        );

        // マスク外参照（呼び出し元の配線不備）は実 NULL と取り違えず
        // `Internal` として fail-closed に拒否する。
        let empty: [Option<ScalarRef<'_>>; 0] = [];
        assert!(eval_with_scalars(&expr, 1, &[], &empty).is_err());
    }

    #[test]
    fn first_non_builtin_call_accepts_builtin_only_exprs() {
        assert_eq!(
            first_non_builtin_call(&call("lower", vec![ident("lang")])),
            None
        );
        let arith = Expr::Binary {
            op: BinOp::Gt,
            lhs: Box::new(Expr::Binary {
                op: BinOp::Add,
                lhs: Box::new(call("length", vec![ident("x")])),
                rhs: Box::new(Expr::Number("1".into())),
            }),
            rhs: Box::new(Expr::Number("2".into())),
        };
        assert_eq!(first_non_builtin_call(&arith), None);
        let case = Expr::Case {
            operand: None,
            whens: vec![(
                ident("a"),
                call("round", vec![ident("x"), Expr::Number("2".into())]),
            )],
            else_result: Some(Box::new(Expr::Null)),
        };
        assert_eq!(first_non_builtin_call(&case), None);
        let co = Expr::Coalesce(vec![
            ident("a"),
            Expr::NullIf(Box::new(ident("b")), Box::new(Expr::Null)),
        ]);
        assert_eq!(first_non_builtin_call(&co), None);
    }

    #[test]
    fn first_non_builtin_call_finds_nested_non_builtin() {
        assert_eq!(
            first_non_builtin_call(&call("myfn", vec![ident("x")])),
            Some("myfn")
        );
        let nested = call("lower", vec![call("myfn", vec![ident("x")])]);
        assert_eq!(first_non_builtin_call(&nested), Some("myfn"));
        let case = Expr::Case {
            operand: None,
            whens: vec![(call("f", vec![ident("x")]), Expr::Null)],
            else_result: None,
        };
        assert_eq!(first_non_builtin_call(&case), Some("f"));
        let else_case = Expr::Case {
            operand: None,
            whens: vec![],
            else_result: Some(Box::new(call("g", vec![]))),
        };
        assert_eq!(first_non_builtin_call(&else_case), Some("g"));
    }

    /// Issue #1539・SQL-42: 型付き算術の checked 演算・切り捨て除算・丸めを固定する。
    #[test]
    fn typed_arith_follows_postgres_integer_and_real_semantics() {
        use NumericKind::{Float4, Int4, Int8};
        let ok = |op, k, a, b| typed_arith(op, k, a, b).expect("should succeed");
        let code = |op, k, a, b| {
            typed_arith(op, k, a, b)
                .unwrap_err()
                .wire_code()
                .to_string()
        };
        assert_eq!(ok(BinOp::Div, Int4, 7.0, 2.0), 3.0);
        assert_eq!(ok(BinOp::Div, Int4, -7.0, 2.0), -3.0);
        assert_eq!(ok(BinOp::Sub, Int4, 0.0, 2147483647.0), -2147483647.0);
        assert_eq!(code(BinOp::Add, Int4, 2147483647.0, 1.0), "22003");
        assert_eq!(code(BinOp::Sub, Int4, -2147483648.0, 1.0), "22003");
        assert_eq!(code(BinOp::Div, Int4, -2147483648.0, -1.0), "22003");
        assert_eq!(code(BinOp::Div, Int4, 1.0, 0.0), "22012");
        // int8 は i32 を超えても良いが 2^53 を超える結果は fail-closed。
        assert_eq!(ok(BinOp::Mul, Int8, 2147483648.0, 2.0), 4294967296.0);
        assert_eq!(code(BinOp::Mul, Int8, 4503599627370497.0, 2.0), "22003");
        // 整数でないオペランドは不変条件違反（panic せず Internal = XX000）。
        assert_eq!(code(BinOp::Add, Int4, 1.5, 1.0), "XX000");
        // float4: f32 へ丸め、溢れ・アンダーフローは 22003。
        assert_eq!(ok(BinOp::Add, Float4, 1.5, 2.25), 3.75);
        assert_eq!(code(BinOp::Mul, Float4, 3.0e38, 10.0), "22003");
        assert_eq!(code(BinOp::Mul, Float4, 1.0e-30, 1.0e-30), "22003");
        assert_eq!(code(BinOp::Div, Float4, 1.0, 0.0), "22012");
    }

    /// Issue #3273・SQL-42: 剰余は符号が被除数に従い、0 除算は 22012、`MIN % -1` は 0。
    #[test]
    fn typed_arith_remainder_follows_postgres_semantics() {
        use NumericKind::{Float4, Int2, Int4, Int8};
        let ok = |op, k, a, b| typed_arith(op, k, a, b).expect("should succeed");
        let code = |op, k, a, b| {
            typed_arith(op, k, a, b)
                .unwrap_err()
                .wire_code()
                .to_string()
        };
        assert_eq!(ok(BinOp::Rem, Int4, 7.0, 2.0), 1.0);
        assert_eq!(ok(BinOp::Rem, Int4, -7.0, 2.0), -1.0);
        assert_eq!(ok(BinOp::Rem, Int4, 7.0, -2.0), 1.0);
        assert_eq!(ok(BinOp::Rem, Int2, 7.0, 4.0), 3.0);
        assert_eq!(
            ok(BinOp::Rem, Int8, 4503599627370496.0, 7.0),
            4503599627370496.0 % 7.0
        );
        assert_eq!(code(BinOp::Rem, Int4, 1.0, 0.0), "22012");
        assert_eq!(code(BinOp::Rem, Int8, 1.0, 0.0), "22012");
        // `INT_MIN % -1` は範囲外ではなく 0（PG も 0）。
        assert_eq!(ok(BinOp::Rem, Int4, -2147483648.0, -1.0), 0.0);
        assert_eq!(
            int_arith_checked(BinOp::Rem, Int8, i128::from(i64::MIN), -1).expect("rem"),
            0
        );
        // float4 の剰余は束縛段が 42883 で拒否するため評価には到達しない（Internal）。
        assert_eq!(code(BinOp::Rem, Float4, 7.0, 2.0), "XX000");
    }

    /// Issue #3273: f64 運び手レーンの剰余は fmod（符号は被除数）で、-0 は 0 へ正規化する。
    #[test]
    fn scalar_remainder_is_fmod_with_division_by_zero_check() {
        assert_eq!(apply_scalar_op(BinOp::Rem, 10.5, 3.0).expect("rem"), 1.5);
        assert_eq!(apply_scalar_op(BinOp::Rem, -7.0, 3.0).expect("rem"), -1.0);
        let z = apply_scalar_op(BinOp::Rem, -6.0, 3.0).expect("rem");
        assert!(z == 0.0 && z.is_sign_positive());
        assert_eq!(
            apply_scalar_op(BinOp::Rem, 1.0, 0.0)
                .unwrap_err()
                .wire_code(),
            "22012"
        );
        assert_eq!(
            apply_vector_scalar_op(BinOp::Rem, &[1.0], 2.0)
                .unwrap_err()
                .wire_code(),
            "XX000"
        );
    }

    /// Issue #3273: PG は float 型の `%` を持たない。REAL／DOUBLE 列・float 型への CAST は 42883。
    #[test]
    fn remainder_rejects_float_typed_operands_at_bind_time() {
        let schema = schema_with_vector();
        let registry = UdfRegistry::default();
        let rem = |l: Expr, r: Expr| {
            let mut budget = MAX_EXPR_NODES;
            bind_expr(&bin(BinOp::Rem, l, r), &schema, &registry, &mut budget)
        };
        let cast = call("float8", vec![num("1.5")]);
        assert_eq!(rem(cast, num("2")).unwrap_err().wire_code(), "42883");
        assert!(rem(num("7"), num("2")).is_ok());
        // 小数リテラル（PG では numeric の剰余）は f64 の fmod へ流さず拒否する。
        assert_eq!(
            rem(num("0.3"), num("0.1")).unwrap_err().wire_code(),
            "0A000"
        );
        assert_eq!(
            rem(ident("id"), num("2.5")).unwrap_err().wire_code(),
            "0A000"
        );
        // CASE／COALESCE／NULLIF で包んだ float8 も結果型から拒否する。
        let f8 = || call("float8", vec![num("7")]);
        let co = Expr::Coalesce(vec![f8(), f8()]);
        assert_eq!(rem(co, num("2")).unwrap_err().wire_code(), "42883");
        let ni = Expr::NullIf(Box::new(f8()), Box::new(num("0")));
        assert_eq!(rem(ni, num("2")).unwrap_err().wire_code(), "42883");
        let case = Expr::Case {
            operand: None,
            whens: vec![(bin(BinOp::Eq, num("1"), num("1")), f8())],
            else_result: Some(Box::new(f8())),
        };
        assert_eq!(rem(case, num("2")).unwrap_err().wire_code(), "42883");
        // 整数の COALESCE は受理する。
        assert!(rem(Expr::Coalesce(vec![num("7"), num("1")]), num("2")).is_ok());
    }

    /// Issue #1560: smallint 同士の算術は smallint（i16 の溢れは 22003）、混在は広い方。
    #[test]
    fn typed_arith_int2_and_combine_kinds() {
        use NumericKind::{Float4, Int2, Int4, Int8};
        assert_eq!(
            typed_arith(BinOp::Add, Int2, 32766.0, 1.0).unwrap(),
            32767.0
        );
        for (op, a, b) in [
            (BinOp::Add, 32767.0, 1.0),
            (BinOp::Sub, -32768.0, 1.0),
            (BinOp::Mul, 200.0, 200.0),
            (BinOp::Div, -32768.0, -1.0),
        ] {
            let e = typed_arith(op, Int2, a, b).unwrap_err();
            assert_eq!(e.wire_code().to_string(), "22003");
        }
        assert_eq!(combine_numeric_kind(Some(Int2), Some(Int2)), Some(Int2));
        assert_eq!(combine_numeric_kind(Some(Int2), Some(Int4)), Some(Int4));
        assert_eq!(combine_numeric_kind(Some(Int4), Some(Int2)), Some(Int4));
        assert_eq!(combine_numeric_kind(Some(Int2), Some(Int8)), Some(Int8));
        assert_eq!(combine_numeric_kind(Some(Int8), Some(Int4)), Some(Int8));
        assert_eq!(combine_numeric_kind(Some(Int2), Some(Float4)), None);
        assert_eq!(combine_numeric_kind(Some(Int2), None), None);
    }
    /// TABLE-28・Issue #2190: 照合の導出の併合規則。明示は暗黙・既定に勝ち、異なる明示は
    /// `42P21`、暗黙は既定に勝ち、異なる暗黙は衝突（消費したら `42P22`）。
    #[test]
    fn collation_derivation_merge_rules() {
        use crate::collation::Collation as C;
        use CollDerivation::{Conflict, Default, Explicit, Implicit, NotCollatable};
        let ok = |a: CollDerivation, b: CollDerivation| a.merge(b).expect("merge");
        assert_eq!(ok(NotCollatable, Default), Default);
        assert_eq!(ok(Default, Default), Default);
        assert_eq!(ok(Default, Implicit(C::UndIcu)), Implicit(C::UndIcu));
        assert_eq!(ok(Implicit(C::UndIcu), Default), Implicit(C::UndIcu));
        assert_eq!(
            ok(Implicit(C::UndIcu), Implicit(C::UndIcu)),
            Implicit(C::UndIcu)
        );
        assert_eq!(ok(Implicit(C::UndIcu), Implicit(C::JaIcu)), Conflict);
        assert_eq!(ok(Implicit(C::C), Implicit(C::Posix)), Conflict);
        assert_eq!(ok(Conflict, Implicit(C::C)), Conflict);
        assert_eq!(ok(Conflict, Default), Conflict);
        // 明示は衝突も解消する。
        assert_eq!(ok(Explicit(C::C), Conflict), Explicit(C::C));
        assert_eq!(ok(Explicit(C::C), Implicit(C::UndIcu)), Explicit(C::C));
        assert_eq!(ok(Default, Explicit(C::JaIcu)), Explicit(C::JaIcu));
        assert_eq!(ok(Explicit(C::C), Explicit(C::C)), Explicit(C::C));
        let err = Explicit(C::C).merge(Explicit(C::Posix)).expect_err("42P21");
        assert_eq!(err.wire_code(), "42P21");
        // 消費。
        assert_eq!(Conflict.consume().expect_err("42P22").wire_code(), "42P22");
        assert_eq!(Default.consume().expect("default"), C::DEFAULT);
        assert_eq!(NotCollatable.consume().expect("none"), C::DEFAULT);
        assert_eq!(Implicit(C::JaIcu).consume().expect("ja"), C::JaIcu);
        assert_eq!(Explicit(C::UndIcu).consume().expect("und"), C::UndIcu);
    }
}

/// `Expr::as_bare_column` の単体テスト（SQL-54、Issue #1781。LIKE 述語の左辺が
/// 裸の列か式かの判定）。
#[cfg(test)]
mod as_bare_column_tests {
    use super::*;

    #[test]
    fn only_bare_identifier_is_a_column() {
        assert_eq!(
            Expr::Ident("name".to_string()).as_bare_column(),
            Some("name")
        );
        let call = Expr::Call {
            name: "lower".to_string(),
            args: vec![Expr::Ident("name".to_string())],
        };
        assert_eq!(call.as_bare_column(), None);
        assert_eq!(Expr::String("a".to_string()).as_bare_column(), None);
    }
}
#[cfg(test)]
mod wasm_define_tests {
    //! `define_wasm_function_from_module` の前段検査とエラー写像の単体テスト（Issue #1926）。
    use super::*;
    use crate::wasm_udf::WasmSqlType;

    #[test]
    fn call_error_mapping_covers_every_variant() {
        let limit = [
            WasmUdfError::Trap(TrapKind::DeadlineExceeded),
            WasmUdfError::Trap(TrapKind::FuelExhausted),
            WasmUdfError::MemoryLimitExceeded,
        ];
        for e in limit {
            assert_eq!(map_wasm_call_error(e).wire_code(), "54000", "{e:?}");
        }
        let other = [
            WasmUdfError::Trap(TrapKind::Unreachable),
            WasmUdfError::Trap(TrapKind::MemoryOutOfBounds),
            WasmUdfError::Trap(TrapKind::Other),
            WasmUdfError::Poisoned,
            WasmUdfError::ModuleTooLarge,
            WasmUdfError::InvalidModule,
            WasmUdfError::ImportsNotAllowed,
            WasmUdfError::MissingMemoryExport,
            WasmUdfError::MissingEntryExport,
            WasmUdfError::SignatureMismatch,
        ];
        for e in other {
            assert_eq!(map_wasm_call_error(e).wire_code(), "22000", "{e:?}");
        }
    }

    #[test]
    fn define_error_mapping_covers_every_variant() {
        let invalid_definition = [
            WasmUdfError::InvalidModule,
            WasmUdfError::ImportsNotAllowed,
            WasmUdfError::MissingMemoryExport,
            WasmUdfError::MissingEntryExport,
            WasmUdfError::SignatureMismatch,
            WasmUdfError::MemoryLimitExceeded,
        ];
        for e in invalid_definition {
            assert_eq!(map_wasm_define_error(e).wire_code(), "42P13", "{e:?}");
        }
        assert_eq!(
            map_wasm_define_error(WasmUdfError::ModuleTooLarge).wire_code(),
            "54000"
        );
        for e in [WasmUdfError::Trap(TrapKind::Other), WasmUdfError::Poisoned] {
            assert_eq!(map_wasm_define_error(e).wire_code(), "XX000", "{e:?}");
        }
    }

    #[derive(Debug)]
    struct Nop;
    impl WasmUdfBackend for Nop {
        fn call_vector_scalar(&self, _: &[f32], s: f64) -> Result<f64, WasmUdfError> {
            Ok(s)
        }
    }

    #[test]
    fn precheck_rejects_reserved_and_duplicate_names_without_mutation() {
        let mut registry = UdfRegistry::default();
        assert_eq!(
            precheck_wasm_registration(&registry, "vec_sum")
                .unwrap_err()
                .wire_code(),
            "42723"
        );
        assert_eq!(precheck_wasm_registration(&registry, "Wfn").unwrap(), "wfn");
        assert!(registry.is_empty());
        define_wasm_function(&mut registry, "wfn", Arc::new(Nop)).unwrap();
        assert_eq!(
            define_wasm_function(&mut registry, "WFN", Arc::new(Nop))
                .unwrap_err()
                .wire_code(),
            "42723"
        );
        let sig = WasmUdfSignature {
            params: vec![WasmSqlType::Vector, WasmSqlType::Real],
            ret: WasmSqlType::Real,
        };
        let err = define_wasm_function_from_module(
            &mut registry,
            "wfn",
            &sig,
            b"",
            "f",
            SandboxLimits::default(),
        )
        .unwrap_err();
        // feature 無効なら 0A000、有効なら前段検査の 42723（いずれもレジストリ不変）。
        let expected = if cfg!(feature = "wasm-udf") {
            "42723"
        } else {
            "0A000"
        };
        assert_eq!(err.wire_code(), expected);
        assert_eq!(registry.len(), 1);
    }

    // --- 距離式（SQL-74・Issue #2036） ---------------------------------------------

    fn dist_expr(kind: crate::sql::lexer::DistanceKind, q: &[f32]) -> BoundExpr {
        BoundExpr::VectorDistance {
            kind,
            query: std::sync::Arc::from(q),
        }
    }

    #[test]
    fn vector_distance_evaluates_and_null_for_empty_embedding() {
        let e = dist_expr(crate::sql::lexer::DistanceKind::L2, &[3.0, 4.0]);
        assert!(references_embedding(&e));
        assert_eq!(eval(&e, 0, &[0.0, 0.0]).unwrap(), ExprValue::Scalar(5.0));
        // VECTOR 列が NULL の行（embedding が空）は NULL（`VectorRef` と同じ契約）。
        assert_eq!(eval(&e, 0, &[]).unwrap(), ExprValue::Null);
    }

    fn int8_dist_expr(kind: crate::sql::lexer::DistanceKind, index: usize, q: &[i8]) -> BoundExpr {
        BoundExpr::Int8VecDistance {
            kind,
            index,
            query: std::sync::Arc::from(q),
        }
    }

    /// INT8VEC 距離式（TABLE-49・Issue #2953）: 3 種の距離を整数のまま厳密に返し、NULL 列は NULL、
    /// 型の食い違い・範囲外の列・`L1` は `Internal`（fail-closed）。embedding は参照しない。
    #[test]
    fn int8vec_distance_evaluates_exactly_and_fails_closed() {
        use crate::sql::lexer::DistanceKind;
        let body: Vec<u8> = [3i8, 4].iter().map(|v| v.to_le_bytes()[0]).collect();
        let scalars = [Some(ScalarRef::Int8Vec(&body))];
        fn ev<'a>(
            e: &'a BoundExpr,
            s: &'a [Option<ScalarRef<'a>>],
        ) -> Result<ExprValue<'a>, SqlSurfaceError> {
            eval_with_scalars(e, 0, &[], s)
        }
        let l2 = int8_dist_expr(DistanceKind::L2, 0, &[0, 0]);
        assert!(!references_embedding(&l2));
        assert_eq!(ev(&l2, &scalars).unwrap(), ExprValue::Scalar(5.0));
        let ip = int8_dist_expr(DistanceKind::NegativeInnerProduct, 0, &[1, 1]);
        assert_eq!(ev(&ip, &scalars).unwrap(), ExprValue::Scalar(-7.0));
        let cos = int8_dist_expr(DistanceKind::Cosine, 0, &[3, 4]);
        assert_eq!(ev(&cos, &scalars).unwrap(), ExprValue::Scalar(0.0));
        // ゼロノルムのクエリは NaN。
        let zero = int8_dist_expr(DistanceKind::Cosine, 0, &[0, 0]);
        assert!(matches!(ev(&zero, &scalars).unwrap(), ExprValue::Scalar(d) if d.is_nan()));
        // NULL 列は NULL。
        assert_eq!(ev(&l2, &[None]).unwrap(), ExprValue::Null);
        // 範囲外の列・型の食い違い・L1・次元の食い違いは Internal。
        for (e, s) in [
            (int8_dist_expr(DistanceKind::L2, 1, &[0, 0]), &scalars[..]),
            (int8_dist_expr(DistanceKind::L1, 0, &[0, 0]), &scalars[..]),
            (int8_dist_expr(DistanceKind::L2, 0, &[0]), &scalars[..]),
            (l2.clone(), &[Some(ScalarRef::Integer(1))][..]),
        ] {
            assert_eq!(ev(&e, s).unwrap_err().wire_code(), "XX000");
        }
        // 走査段が当該列をデコードするよう添字を報告する。
        let mut seen = Vec::new();
        visit_referenced_scalar_columns(&int8_dist_expr(DistanceKind::L2, 2, &[0]), &mut |i| {
            seen.push(i)
        });
        assert_eq!(seen, vec![2]);
    }

    #[test]
    fn scalar_comparison_follows_float8_nan_order() {
        let nan = f64::NAN;
        let cmp = |op: BinOp, a: f64, b: f64| -> bool {
            match eval_binary(op, ExprValue::Scalar(a), ExprValue::Scalar(b)).unwrap() {
                ExprValue::Bool(v) => v,
                other => panic!("unexpected {other:?}"),
            }
        };
        // NaN 同士は等しく、NaN はどの数より大きい。
        assert!(cmp(BinOp::Eq, nan, nan));
        assert!(cmp(BinOp::Ge, nan, nan) && cmp(BinOp::Le, nan, nan));
        assert!(!cmp(BinOp::Lt, nan, nan) && !cmp(BinOp::Gt, nan, nan));
        assert!(cmp(BinOp::Gt, nan, 1.0) && !cmp(BinOp::Lt, nan, 1.0));
        assert!(cmp(BinOp::Lt, 1.0, nan) && !cmp(BinOp::Eq, 1.0, nan));
        assert!(cmp(BinOp::Ge, nan, f64::INFINITY));
        // 通常値は従来どおり（-0.0 == 0.0 を保つ）。
        assert!(cmp(BinOp::Eq, -0.0, 0.0));
        assert!(cmp(BinOp::Lt, 1.0, 2.0) && !cmp(BinOp::Gt, 1.0, 2.0));
    }

    #[test]
    fn vector_distance_partial_eq_compares_bits() {
        use crate::sql::lexer::DistanceKind::{Cosine, L2};
        assert_eq!(dist_expr(L2, &[1.0, 2.0]), dist_expr(L2, &[1.0, 2.0]));
        assert_ne!(dist_expr(L2, &[1.0, 2.0]), dist_expr(Cosine, &[1.0, 2.0]));
        assert_ne!(dist_expr(L2, &[1.0, 2.0]), dist_expr(L2, &[1.0]));
        assert_ne!(dist_expr(L2, &[0.0]), dist_expr(L2, &[-0.0]));
    }

    #[test]
    fn compiled_program_matches_recursive_eval_for_distance() {
        use crate::sql::expr_program::ExprProgram;
        let expr = BoundExpr::Binary {
            op: BinOp::Lt,
            lhs: Box::new(dist_expr(crate::sql::lexer::DistanceKind::L1, &[1.0, 1.0])),
            rhs: Box::new(BoundExpr::Number(3.0)),
        };
        let program = ExprProgram::compile(&expr);
        for emb in [&[0.0f32, 0.0][..], &[5.0, 5.0], &[]] {
            let a = eval(&expr, 0, emb).unwrap();
            let b = program.eval(0, emb, &[], &mut Vec::new()).unwrap();
            assert_eq!(a, b, "{emb:?}");
        }
    }

    /// `HALFVEC` 列の参照と距離式の評価（Issue #2015・TABLE-46）。f16 を f32 へ広げ、NULL は NULL、
    /// 型の食い違い・範囲外の列は `Internal`（fail-closed）。
    #[test]
    fn halfvec_refs_evaluate_and_fail_closed() {
        use crate::sql::lexer::DistanceKind;
        let half = |vals: &[f32]| -> Vec<u8> {
            vals.iter()
                .flat_map(|v| crate::f16::f32_to_f16_bits(*v).to_le_bytes())
                .collect()
        };
        let body = half(&[3.0, 4.0]);
        let scalars = [Some(ScalarRef::HalfVec(&body))];
        let col = BoundExpr::HalfVecColumnRef { index: 0 };
        match eval_with_scalars(&col, 1, &[], &scalars).unwrap() {
            ExprValue::Vector(v) => assert_eq!(v.as_ref(), &[3.0, 4.0]),
            other => panic!("unexpected {other:?}"),
        }
        let dist = BoundExpr::HalfVecDistance {
            kind: DistanceKind::L2,
            index: 0,
            query: std::sync::Arc::from(vec![0.0f32, 0.0]),
        };
        assert!(matches!(
            eval_with_scalars(&dist, 1, &[], &scalars).unwrap(),
            ExprValue::Scalar(d) if d == 5.0
        ));
        let nulls: [Option<ScalarRef>; 1] = [None];
        assert!(matches!(
            eval_with_scalars(&col, 1, &[], &nulls).unwrap(),
            ExprValue::Null
        ));
        assert!(matches!(
            eval_with_scalars(&dist, 1, &[], &nulls).unwrap(),
            ExprValue::Null
        ));
        let wrong = [Some(ScalarRef::Integer(1))];
        assert!(eval_with_scalars(&col, 1, &[], &wrong).is_err());
        assert!(eval_with_scalars(&dist, 1, &[], &wrong).is_err());
        assert!(eval_with_scalars(&col, 1, &[], &[]).is_err());
        let odd = [Some(ScalarRef::HalfVec(&[1u8, 2, 3]))];
        assert!(eval_with_scalars(&col, 1, &[], &odd).is_err());
    }
}
