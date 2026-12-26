//! `NUMERIC(p, s)` 列型の内部表現・パース・整形（TABLE-13〔検討中〕・TASK-197、
//! Issue #885）。十進固定小数を `unscaled × 10^-scale`（`i128` の符号付き整数
//! `unscaled` と `u8` の `scale`）で表現する自作実装。外部クレートに依存しない
//! （dependency-policy）。
//!
//! [`catalog::ColumnType::Numeric`]（列宣言）・[`row_codec`]（行バイト表現）・
//! `sql::parser`（INSERT/UPDATE/UPSERT リテラル束縛）から呼ばれる。列の
//! `scale` は行には持たずカタログの列型のみが正とする（TABLE-13 追記参照。
//! ADR: `docs/design/column-type-extension.md`「#885 追記」節）。

use std::fmt;

/// `NUMERIC` 列が宣言できる最大精度（全体桁数）。`i128::MAX` は 10^38 未満のため、
/// 38 桁までの `unscaled` は必ず `i128` へ収まる。
pub const MAX_PRECISION: u8 = 38;

/// 10 進固定小数リテラルの解析前の入力長上限（バイト）。DoS 防止のため解析前に
/// 検査する（coding-rust.md: untrusted 入力の長さ検証）。
pub const MAX_LITERAL_LEN: usize = 1024;

/// 10^0 〜 10^38 の参照表。`p`（列精度）は untrusted 経由（カタログ decode）にも
/// なり得るため、添字アクセスは必ず [`pow10`] 経由にする。
const POW10: [i128; 39] = [
    1,
    10,
    100,
    1_000,
    10_000,
    100_000,
    1_000_000,
    10_000_000,
    100_000_000,
    1_000_000_000,
    10_000_000_000,
    100_000_000_000,
    1_000_000_000_000,
    10_000_000_000_000,
    100_000_000_000_000,
    1_000_000_000_000_000,
    10_000_000_000_000_000,
    100_000_000_000_000_000,
    1_000_000_000_000_000_000,
    10_000_000_000_000_000_000,
    100_000_000_000_000_000_000,
    1_000_000_000_000_000_000_000,
    10_000_000_000_000_000_000_000,
    100_000_000_000_000_000_000_000,
    1_000_000_000_000_000_000_000_000,
    10_000_000_000_000_000_000_000_000,
    100_000_000_000_000_000_000_000_000,
    1_000_000_000_000_000_000_000_000_000,
    10_000_000_000_000_000_000_000_000_000,
    100_000_000_000_000_000_000_000_000_000,
    1_000_000_000_000_000_000_000_000_000_000,
    10_000_000_000_000_000_000_000_000_000_000,
    100_000_000_000_000_000_000_000_000_000_000,
    1_000_000_000_000_000_000_000_000_000_000_000,
    10_000_000_000_000_000_000_000_000_000_000_000,
    100_000_000_000_000_000_000_000_000_000_000_000,
    1_000_000_000_000_000_000_000_000_000_000_000_000,
    10_000_000_000_000_000_000_000_000_000_000_000_000,
    100_000_000_000_000_000_000_000_000_000_000_000_000,
];

// 10^38 − 1 は i128::MAX（約 1.7 × 10^38）未満に収まる。境界（`MAX_PRECISION`）を
// 超える添字で `POW10` を引くコードが将来入っても panic しないよう、参照は必ず
// `pow10()` 経由にする（このアサーションは配列サイズの自己整合性のみを保証する）。
const _: () = assert!(POW10.len() == (MAX_PRECISION as usize) + 1);

/// `POW10[p]` の安全な参照。範囲外（`p > 38`）は `None`（呼び出し元は列精度の
/// 検証を経由済みのはずだが、untrusted なカタログ decode からも呼ばれるため
/// 添字アクセスを使わず fail-closed にする）。
fn pow10(p: u8) -> Option<i128> {
    POW10.get(p as usize).copied()
}

/// `NUMERIC` 列の値パース・decode で発生し得るエラー。呼び出し元
/// （`sql::parser`・`row_codec`）が `wire_code`（`22000`/`22003`）へ写像する。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NumericError {
    /// 文法違反（空・符号のみ・複数の `.`・桁の無い指数・非数字・長さ超過等）。
    Malformed(String),
    /// 列の `NUMERIC(p, s)` に対して桁あふれ（丸め後の整数部が `p - s` 桁を
    /// 超える）。
    OutOfRange,
}

impl fmt::Display for NumericError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NumericError::Malformed(msg) => write!(f, "malformed numeric literal: {msg}"),
            NumericError::OutOfRange => write!(f, "numeric value out of range for column"),
        }
    }
}

impl std::error::Error for NumericError {}

/// `NUMERIC(p, s)` 列 1 個の値。`unscaled × 10^-scale` を表す（D2）。
///
/// 行バイト表現（[`crate::row_codec`]）は `scale` を持たずカタログの列型のみを
/// 正とするため、`Decimal` を独立に持ち回る場面（束縛・投影・RETURNING・wire
/// 出力）では常に列の `scale` と対にして扱う契約とする。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Decimal {
    unscaled: i128,
    scale: u8,
}

impl Decimal {
    /// `unscaled`・`scale` から検証付きで構築する（呼び出し元は列の `scale`
    /// と一致していることを保証する契約だが、この契約は本コンストラクタが
    /// 公開 API（`row_codec`・wire-server・テストから到達）であるため型
    /// レベルでは強制できない）。`-0` は正規化（`unscaled == 0` のとき符号は
    /// 常に非負）する。
    ///
    /// `scale > MAX_PRECISION` は `NumericError::OutOfRange` を返す（fail-closed）。
    /// 丸めると `from_parts(1, 39)` の `10^-39` が別の値 `10^-38` に変わり、以後の
    /// `Display`・ハッシュ・格納判定が誤った値を正として扱うため、明示的に拒否する。
    pub fn from_parts(unscaled: i128, scale: u8) -> Result<Self, NumericError> {
        if scale > MAX_PRECISION {
            return Err(NumericError::OutOfRange);
        }
        Ok(Decimal {
            unscaled: if unscaled == 0 { 0 } else { unscaled },
            scale,
        })
    }

    pub fn unscaled(&self) -> i128 {
        self.unscaled
    }

    pub fn scale(&self) -> u8 {
        self.scale
    }

    /// 列の精度 `p` に対して `|unscaled| < 10^p` を満たすか（TABLE-13 の
    /// decode 側検証・`row_codec::decode_row` から呼ばれる）。`p` が範囲外
    /// （`> MAX_PRECISION`）の場合は fail-closed に `false` を返す。
    pub fn fits_precision(&self, precision: u8) -> bool {
        match pow10(precision) {
            Some(limit) => self.unscaled.unsigned_abs() < limit.unsigned_abs(),
            None => false,
        }
    }
}

/// `scale` が異なりうる 2 つの `Decimal` を、丸めずに正確な数値として比較する
/// （TABLE-13・TASK-199、Issue #891。`declarative_filter::MetadataFilter::matches`
/// の `NUMERIC` 列比較述語から呼ばれる）。
///
/// 手順: まず整数部（`div_euclid`。負数でも余りが非負になる床除算）を比較し、
/// 異なればその大小関係を返す。整数部が一致する場合のみ小数部（`rem_euclid`。
/// 常に `[0, 10^scale)` の範囲）を大きい方の `scale` へ揃えて比較する。揃えた後の
/// 小数部は `10^MAX_PRECISION` 未満（`Decimal` の `scale` は構築時点で
/// `0..=MAX_PRECISION` に検証済み）に収まるため `i128` の乗算がオーバーフローしない。
/// クロス乗算（`a_frac * 10^b_scale` のように両者の全桁を掛け合わせる）ではなく
/// 差分桁数だけ底上げする方式のため、桁数の上限に対して安全である。
pub fn cmp_exact(a: &Decimal, b: &Decimal) -> std::cmp::Ordering {
    let a_div = pow10(a.scale).unwrap_or(1);
    let b_div = pow10(b.scale).unwrap_or(1);
    let a_int = a.unscaled.div_euclid(a_div);
    let b_int = b.unscaled.div_euclid(b_div);
    match a_int.cmp(&b_int) {
        std::cmp::Ordering::Equal => {}
        other => return other,
    }
    let a_frac = a.unscaled.rem_euclid(a_div);
    let b_frac = b.unscaled.rem_euclid(b_div);
    let max_scale = a.scale.max(b.scale);
    // `checked_pow`/`checked_mul` が使えない場面ではないが、`scale` は事前に
    // `MAX_PRECISION` 以下と検証済みのため差分桁の底上げは常に成功する契約。
    // それでも untrusted 経由の不変条件破れに備えて `unwrap_or` で fail-closed
    // （桁上げが失敗した側は 0 とみなし、少なくとも整数部一致の判定は保つ）。
    let a_scale_up = pow10(max_scale - a.scale).unwrap_or(1);
    let b_scale_up = pow10(max_scale - b.scale).unwrap_or(1);
    let a_frac_scaled = a_frac.saturating_mul(a_scale_up);
    let b_frac_scaled = b_frac.saturating_mul(b_scale_up);
    a_frac_scaled.cmp(&b_frac_scaled)
}

/// `literal`（`parse_literal_exact` が返す任意の `scale` を持つ `NUMERIC`
/// 比較リテラル）を、列固定の `col_scale` における `unscaled`（`i128`）の
/// 範囲境界へ正規化する（`sql::scalar_index::ScalarIndex::candidates_for` の
/// `NUMERIC` 列 `TypedCompare` 述語専用。TABLE-13・TASK-199、Issue #893）。
///
/// 列の値は常に `col_scale` ちょうどで格納される（`row_codec` が列型の
/// `scale` に固定してデコードする契約）ため、`unscaled` 同士の大小比較が
/// そのまま実数比較になる。`literal` 側は任意の `scale` を持ちうるため、
/// [`cmp_exact`] と同じ「丸めない」比較意味論を保ったまま `col_scale` 側の
/// 整数境界へ変換する。
///
/// `literal` を `col_scale` へ厳密に表現できない（`literal` の方が細かい
/// 桁を持つ）場合は、床（`div_euclid`/`rem_euclid`。[`cmp_exact`] と同じ
/// 負数でも余りが常に `[0, divisor)` になる方向）で位置を求め、余りの有無で
/// `Gt`/`Ge`/`Lt`/`Le`/`Eq` の境界を導出する（`sql::scalar_plan::id_bounds`
/// の非整数リテラル処理と同型のパターン）。桁合わせの乗除がオーバーフロー
/// する場合は `None`（呼び出し元は索引未対応として全走査へ縮退する契機に
/// する。fail-closed）。
pub(crate) fn rescale_bounds_for_column(
    literal: &Decimal,
    col_scale: u8,
    op: crate::declarative_filter::CompareOp,
) -> Option<(std::ops::Bound<i128>, std::ops::Bound<i128>)> {
    use crate::declarative_filter::CompareOp;
    use std::ops::Bound;

    // 呼び出し元が「一致 0 件」を明確に区別できるよう、キー値と無関係に
    // 常に空集合になる正準表現（`Included(0)..Excluded(0)` は常に
    // `start == end`。`sql::scalar_plan::id_bounds` の `EMPTY` と同じ手法）。
    const EMPTY: (std::ops::Bound<i128>, std::ops::Bound<i128>) =
        (Bound::Included(0), Bound::Excluded(0));

    let lit_scale = literal.scale();
    let lit_unscaled = literal.unscaled();

    if lit_scale <= col_scale {
        // 列の方が精度が高い（または同じ）: 桁上げは常に厳密（丸めなし）。
        let up = pow10(col_scale - lit_scale)?;
        let exact = lit_unscaled.checked_mul(up)?;
        return Some(match op {
            CompareOp::Eq => (Bound::Included(exact), Bound::Included(exact)),
            CompareOp::Gt => match exact.checked_add(1) {
                Some(l) => (Bound::Included(l), Bound::Unbounded),
                None => EMPTY,
            },
            CompareOp::Ge => (Bound::Included(exact), Bound::Unbounded),
            CompareOp::Lt => match exact.checked_sub(1) {
                Some(u) => (Bound::Unbounded, Bound::Included(u)),
                None => EMPTY,
            },
            CompareOp::Le => (Bound::Unbounded, Bound::Included(exact)),
        });
    }

    // 列の方が精度が低い: `literal` を `col_scale` の格子へ切り捨て、余りの
    // 有無で境界を調整する。
    let divisor = pow10(lit_scale - col_scale)?;
    let floor_int = lit_unscaled.div_euclid(divisor);
    let has_remainder = lit_unscaled.rem_euclid(divisor) != 0;

    Some(match op {
        CompareOp::Eq => {
            if has_remainder {
                EMPTY
            } else {
                (Bound::Included(floor_int), Bound::Included(floor_int))
            }
        }
        // `r > l`: `l` の小数部（`has_remainder`）の有無によらず、常に
        // `floor_int + 1` 以上（`l` が整数の場合は `floor_int` 自身も除外、
        // 小数を持つ場合も次の整数格子点から一致するため同じ式になる）。
        CompareOp::Gt => match floor_int.checked_add(1) {
            Some(l) => (Bound::Included(l), Bound::Unbounded),
            None => EMPTY,
        },
        CompareOp::Ge => {
            if has_remainder {
                match floor_int.checked_add(1) {
                    Some(l) => (Bound::Included(l), Bound::Unbounded),
                    None => EMPTY,
                }
            } else {
                (Bound::Included(floor_int), Bound::Unbounded)
            }
        }
        CompareOp::Lt => {
            if has_remainder {
                (Bound::Unbounded, Bound::Included(floor_int))
            } else {
                match floor_int.checked_sub(1) {
                    Some(u) => (Bound::Unbounded, Bound::Included(u)),
                    None => EMPTY,
                }
            }
        }
        // `r <= l`: `has_remainder` の有無によらず常に `floor_int` 以下
        // （`l` が整数のときはそのまま、小数を持つときも `r` は整数のため
        // `r <= floor_int + frac(0<frac<1)` は `r <= floor_int` と同値）。
        CompareOp::Le => (Bound::Unbounded, Bound::Included(floor_int)),
    })
}

impl fmt::Display for Decimal {
    /// 正規テキスト表現（D8）。符号・整数部・（`scale > 0` のときのみ）`.` と
    /// ちょうど `scale` 桁にゼロ埋めした小数部。先頭ゼロ・指数表記・trailing
    /// `-0` を持たない（wire の DataRow テキスト・HTTP JSON number 化の
    /// いずれからも共有される正規形）。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let scale = self.scale as u32;
        let divisor = match pow10(self.scale) {
            Some(d) => d,
            // scale はカタログ経由で 0..=38 に検証済みのはず。防御的に
            // 桁なし表示へ縮退する（表示は fail-closed 対象外の整形処理のため
            // panic を避けるだけで十分）。
            None => return write!(f, "{}", self.unscaled),
        };
        let sign = if self.unscaled < 0 { "-" } else { "" };
        let abs = self.unscaled.unsigned_abs();
        let int_part = abs / (divisor.unsigned_abs());
        if scale == 0 {
            return write!(f, "{sign}{int_part}");
        }
        let frac_part = abs % (divisor.unsigned_abs());
        write!(
            f,
            "{sign}{int_part}.{frac_part:0width$}",
            width = scale as usize
        )
    }
}

/// 数字列の 1 パス読み取り状態（整数部・小数部を通しで走査する）。
struct DigitReader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> DigitReader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        DigitReader { bytes, pos: 0 }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn advance(&mut self) {
        // `checked_add` は使わず単純加算だが、`pos` は `bytes.len()`
        // （`MAX_LITERAL_LEN` 以下に検証済み）を超えて呼ばれないため
        // オーバーフローしない（`peek` が事前に `None` を返し `advance` を
        // 呼ばせない構造）。
        self.pos += 1;
    }
}

/// 指数部の絶対値の上限（クランプ値）。仮数部は最大 `MAX_LITERAL_LEN` 桁のため、
/// これを超える指数は結果（22003 か scale への丸めで 0）を変えない。指数の
/// 数字列は最大 1024 桁あり得るので、累積は必ずこの値で頭打ちにして `i64` の
/// 桁あふれを防ぐ。
const EXP_CLAMP: i64 = 4096;

/// [`scan_literal`] が返す走査結果（入力文字列を借用し、アロケーションしない）。
struct LiteralParts<'a> {
    negative: bool,
    /// 整数部の数字列（先頭ゼロを含む）。
    int_digits: &'a [u8],
    /// 小数部の数字列。
    frac_digits: &'a [u8],
    /// 指数（`[-EXP_CLAMP, EXP_CLAMP]` にクランプ済み）。指数部が無ければ 0。
    exp: i64,
}

/// リテラル文法 `[+-]?(digits)?(\.digits?)?([eE][+-]?digits)?` の唯一の走査実装
/// （TABLE-13・NOSQL-17、Issue #1358）。[`parse_for_column`] と
/// [`parse_literal_exact`] が共有し、文法の SSOT を 1 箇所に保つ。
/// 仮数部（整数部・小数部）に 1 桁以上の数字が必要。長さ・ASCII 検査を
/// 走査前に行う（untrusted 入力。coding-rust.md）。添字アクセスは使わない。
fn scan_literal(text: &str) -> Result<LiteralParts<'_>, NumericError> {
    if text.len() > MAX_LITERAL_LEN {
        return Err(NumericError::Malformed("literal too long".to_string()));
    }
    if !text.is_ascii() {
        return Err(NumericError::Malformed("literal must be ASCII".to_string()));
    }
    let bytes = text.as_bytes();
    let mut reader = DigitReader::new(bytes);

    let negative = match reader.peek() {
        Some(b'+') => {
            reader.advance();
            false
        }
        Some(b'-') => {
            reader.advance();
            true
        }
        _ => false,
    };

    let int_start = reader.pos;
    while reader.peek().is_some_and(|c| c.is_ascii_digit()) {
        reader.advance();
    }
    let int_end = reader.pos;

    let (mut frac_start, mut frac_end) = (int_end, int_end);
    if reader.peek() == Some(b'.') {
        reader.advance();
        frac_start = reader.pos;
        while reader.peek().is_some_and(|c| c.is_ascii_digit()) {
            reader.advance();
        }
        frac_end = reader.pos;
    }

    if int_end == int_start && frac_end == frac_start {
        return Err(NumericError::Malformed("literal has no digits".to_string()));
    }

    let mut exp: i64 = 0;
    if matches!(reader.peek(), Some(b'e' | b'E')) {
        reader.advance();
        let exp_negative = match reader.peek() {
            Some(b'+') => {
                reader.advance();
                false
            }
            Some(b'-') => {
                reader.advance();
                true
            }
            _ => false,
        };
        let mut saw_exp_digit = false;
        while let Some(c) = reader.peek() {
            if !c.is_ascii_digit() {
                break;
            }
            saw_exp_digit = true;
            exp = exp
                .saturating_mul(10)
                .saturating_add(i64::from(c - b'0'))
                .min(EXP_CLAMP);
            reader.advance();
        }
        if !saw_exp_digit {
            return Err(NumericError::Malformed(
                "exponent has no digits".to_string(),
            ));
        }
        if exp_negative {
            exp = -exp;
        }
    }

    // 未消費のバイトが残っていれば文法違反（空白・複数の `.`・指数後の `.` 等）。
    if reader.peek().is_some() {
        return Err(NumericError::Malformed(
            "literal contains unsupported trailing characters".to_string(),
        ));
    }

    Ok(LiteralParts {
        negative,
        int_digits: bytes.get(int_start..int_end).unwrap_or_default(),
        frac_digits: bytes.get(frac_start..frac_end).unwrap_or_default(),
        exp,
    })
}

/// `Decimal` を 0 から遠い側へ四捨五入した整数にする（PostgreSQL の numeric → 整数変換と同じ
/// half away from zero。Issue #1591・SQL-47 の `CAST(numeric AS integer)` が使う）。
/// `scale` は構築時に `0..=MAX_PRECISION` へ収まるため `10^scale` は `i128` に収まるが、
/// 範囲外が来ても panic せず `None`（呼び出し元は 22003）にする。
pub(crate) fn round_to_integer(d: &Decimal) -> Option<i128> {
    let p = pow10(d.scale)?;
    let q = d.unscaled / p;
    let r = d.unscaled % p;
    // |r| < p <= 10^38 のため |r| * 2 は i128 を超えうる。`|r| >= p - |r|` で等価に判定する。
    let abs_r = r.unsigned_abs();
    let p_abs = p.unsigned_abs();
    if abs_r >= p_abs.saturating_sub(abs_r) && abs_r != 0 {
        let step = if d.unscaled < 0 { -1 } else { 1 };
        q.checked_add(step)
    } else {
        Some(q)
    }
}

/// `NUMERIC(precision, scale)` 列向けにリテラル文字列を解析し、束縛値
/// `Decimal` を返す（D4・D5）。
///
/// 受理する文法: `[+-]?(digits)?(\.digits?)?([eE][+-]?digits)?`（整数部・
/// 小数部の少なくとも一方に 1 桁以上必要。指数部は Issue #1358 で受理）。
/// 空白・`NaN`/`Infinity`・複数の `.`・指数部の小数・桁の無い指数は拒否する。
/// 指数は小数点位置のシフトとして扱い、シフト後の値に対して丸め
/// （half away from zero、D4）と桁検査を行う。シフト後の整数部が
/// `precision - scale` 桁を超える場合（丸めの繰り上がり含む）は `OutOfRange`
/// （`22003`）。極端に大きな負の指数は 0 へ丸まり、非ゼロ仮数の極端に大きな
/// 正の指数は `OutOfRange` になる（指数は [`EXP_CLAMP`] で頭打ち）。
///
/// アロケーションなしで走査し、`unwrap`/`expect`/添字アクセスを使わない
/// （coding-rust.md）。
pub fn parse_for_column(text: &str, precision: u8, scale: u8) -> Result<Decimal, NumericError> {
    let parts = scan_literal(text)?;
    let int_len = parts.int_digits.len();
    let total_len = int_len + parts.frac_digits.len();
    // 仮想数字列 D = 整数部 ++ 小数部。k 番目の数字（範囲外・負は暗黙の 0）。
    let digit_at = |k: i64| -> i128 {
        let Ok(idx) = usize::try_from(k) else {
            return 0;
        };
        let byte = if idx < int_len {
            parts.int_digits.get(idx)
        } else {
            parts.frac_digits.get(idx - int_len)
        };
        byte.map_or(0, |b| i128::from(b.saturating_sub(b'0')))
    };
    // 小数点位置（D の先頭から数えた桁数）。負・len(D) 超過もあり得る。
    let point = (int_len as i64) + parts.exp;

    // 整数部: 有効桁（先頭の連続する `0` は数えない。`NUMERIC(38,38)` へ
    // `0.999...9` を通すために必要）が `precision - scale` を超えた時点で
    // `OutOfRange` にする（丸め前に整数部だけで超過が確定するケースの早期終了。
    // 丸めによる繰り上がりは最後に fits_precision で再検査する）。
    let int_limit = u32::from(precision.saturating_sub(scale));
    let mut int_value: i128 = 0;
    let mut int_sig: u32 = 0;
    let int_take = usize::try_from(point.max(0)).unwrap_or(0).min(total_len);
    for k in 0..int_take {
        let digit = digit_at(k as i64);
        if int_sig == 0 && digit == 0 {
            continue;
        }
        int_sig += 1;
        if int_sig > int_limit {
            return Err(NumericError::OutOfRange);
        }
        int_value = int_value
            .checked_mul(10)
            .and_then(|v| v.checked_add(digit))
            .ok_or(NumericError::OutOfRange)?;
    }
    // D を超える位置までのシフト分は暗黙の末尾ゼロ。整数部が非ゼロのときだけ
    // 有効桁に数える。
    if point > total_len as i64 && int_sig > 0 {
        let extra = u32::try_from(point - total_len as i64).unwrap_or(u32::MAX);
        if int_sig.saturating_add(extra) > int_limit {
            return Err(NumericError::OutOfRange);
        }
        // `extra <= int_limit <= 38` が上の検査で保証される。
        let mul = pow10(extra as u8).ok_or(NumericError::OutOfRange)?;
        int_value = int_value.checked_mul(mul).ok_or(NumericError::OutOfRange)?;
    }

    // 小数部: 小数点以降 `scale` 桁（暗黙ゼロ込み）と、その次の桁（丸め判定）。
    let mut frac_value: i128 = 0;
    for j in 0..i64::from(scale) {
        frac_value = frac_value
            .checked_mul(10)
            .and_then(|v| v.checked_add(digit_at(point.saturating_add(j))))
            .ok_or(NumericError::OutOfRange)?;
    }
    let round_up = digit_at(point.saturating_add(i64::from(scale))) >= 5;

    let scale_mul = pow10(scale).ok_or(NumericError::OutOfRange)?;
    let mut unscaled = int_value
        .checked_mul(scale_mul)
        .and_then(|v| v.checked_add(frac_value))
        .ok_or(NumericError::OutOfRange)?;
    if round_up {
        unscaled = unscaled.checked_add(1).ok_or(NumericError::OutOfRange)?;
    }
    if parts.negative && unscaled != 0 {
        unscaled = -unscaled;
    }

    // `scale` は呼び出し元（カタログ経由の列定義）で `0..=MAX_PRECISION` に
    // 検証済みのはずだが、`from_parts` の fail-closed 契約に合わせ `?` で
    // 伝播する（本関数はもともと `Result` を返すため追加コストはない）。
    let value = Decimal::from_parts(unscaled, scale)?;
    // 丸め後の繰り上がりで桁あふれし得るため、最終値で改めて検査する
    // （D4: `999.995` → 丸め後 `1000.00` は `22003`）。
    if !value.fits_precision(precision) {
        return Err(NumericError::OutOfRange);
    }
    Ok(value)
}

/// `NUMERIC` 列の範囲比較リテラル（TABLE-13・TASK-199、Issue #891・
/// `declarative_filter::DeclarativeFilter::compare`/`compare_numeric_literal`）
/// を、**列の `scale` に丸めず**リテラル自身の小数桁数をそのまま `scale` として
/// [`parse_for_column`] へ委譲する。範囲比較の意味論（`x > 1.005` が列の
/// scale で丸めた `1.01` 比較に化けない）を保つための第 2 の入口だが、
/// 実際のトークン走査・文法検証は [`parse_for_column`] 1 箇所を共有するため
/// 「第 2 のパーサー」にはならない。
///
/// 正確な `scale` は `max(0, 小数部の桁数 - 指数)`（指数表記は Issue #1358。
/// `1e-3` は scale 3、`1.5e3` は scale 0）。これが [`MAX_PRECISION`] を超える、
/// または整数部が 38 桁に収まらない場合は `NumericError::OutOfRange`
/// （範囲比較に使う `NUMERIC` 値としては桁数過多で不成立）。
pub fn parse_literal_exact(text: &str) -> Result<Decimal, NumericError> {
    let parts = scan_literal(text)?;
    let exact = (parts.frac_digits.len() as i64).saturating_sub(parts.exp);
    let scale = u8::try_from(exact.max(0)).map_err(|_| NumericError::OutOfRange)?;
    if scale > MAX_PRECISION {
        return Err(NumericError::OutOfRange);
    }
    parse_for_column(text, MAX_PRECISION, scale)
}

/// 整数 `AVG` の結果 scale（TABLE-13・Issue #2270）。PostgreSQL の
/// `select_div_scale`（被除数 `sum`・除数 `count` の NBASE=10000 先頭桁と weight から
/// `16 - 4 * qweight` を求め、`0..=1000` に丸める。入力 scale は 0）を再現する。
/// 結果は `count <= u64::MAX` のとき高々 36 で、`avg_integer` から呼ばれる。
pub(crate) fn pg_div_result_scale(sum: i128, count: u64) -> u8 {
    // 絶対値の NBASE 先頭桁と weight（4 桁区切りの桁位置）。0 は (0, 0)。
    fn weight_and_first(x: u128) -> (i32, u128) {
        if x == 0 {
            return (0, 0);
        }
        let mut weight: i32 = 0;
        let mut rest = x;
        while rest >= 10_000 {
            rest /= 10_000;
            weight += 1;
        }
        (weight, rest)
    }
    let (w_sum, first_sum) = weight_and_first(sum.unsigned_abs());
    let (w_cnt, first_cnt) = weight_and_first(u128::from(count));
    let mut qweight = w_sum - w_cnt;
    if first_sum <= first_cnt {
        qweight -= 1;
    }
    let rscale = 16 - 4 * qweight;
    // 入力 scale は 0 なので下限 0。上限 1000 は到達しないが仕様どおり切る。
    u8::try_from(rscale.clamp(0, 1000)).unwrap_or(MAX_PRECISION)
}

/// 整数列・`id` の `AVG`（TABLE-13・Issue #2270）の確定値。`sum / count` を
/// [`pg_div_result_scale`] の scale で長除算（half away from zero）し `Decimal` にする。
/// `count == 0` と 38 桁超過は `Err`（呼び出し元の `finish` が 22003/XX000 へ写像）。
pub(crate) fn avg_integer(sum: i128, count: u64) -> Result<Decimal, NumericError> {
    let scale = pg_div_result_scale(sum, count);
    let unscaled = avg_unscaled(sum, count, 0, scale)?;
    let decimal = Decimal::from_parts(unscaled, scale)?;
    if !decimal.fits_precision(MAX_PRECISION) {
        return Err(NumericError::OutOfRange);
    }
    Ok(decimal)
}

/// `AVG(NUMERIC(p,s))`（TABLE-13・SQL-13、Issue #892・D6）向けの長除算。
/// `sum`（`from_scale` 桁の unscaled 累積値）を `count`（非 NULL 行数、`> 0`）で
/// 割り、結果を `to_scale`（`>= from_scale`）桁の unscaled 整数として返す。
///
/// `sum * 10^(to_scale - from_scale)` を素直に計算すると `to_scale` が大きい
/// 場合に中間値が `i128` を超えて桁あふれし得るため、1 桁ずつ商を確定する
/// 長除算方式を取る（各ステップの剰余は常に `count` 未満 = `u64::MAX` 以下の
/// ため、`remainder * 10` は `i128`/`u128` の範囲内に収まり桁あふれしない）。
/// 最後の剰余で丸め方向を判定する（half away from zero。
/// [`parse_for_column`] の丸め規約と同じ）。
///
/// `count == 0` または `to_scale < from_scale` は呼び出し元
/// （`sql::aggregate::Accumulator::finish`）の不変条件違反であり、
/// [`NumericError::Malformed`] を返す（到達しない想定の防御）。
pub(crate) fn avg_unscaled(
    sum: i128,
    count: u64,
    from_scale: u8,
    to_scale: u8,
) -> Result<i128, NumericError> {
    if count == 0 {
        return Err(NumericError::Malformed(
            "AVG divisor must not be zero".to_string(),
        ));
    }
    if to_scale < from_scale {
        return Err(NumericError::Malformed(
            "AVG result scale must not be smaller than the input scale".to_string(),
        ));
    }

    let negative = sum < 0;
    let divisor: u128 = u128::from(count);
    let mut remainder: u128 = sum.unsigned_abs();
    let mut quotient: u128 = remainder / divisor;
    remainder %= divisor;

    let extra_scale = u32::from(to_scale - from_scale);
    for _ in 0..extra_scale {
        // `remainder < divisor <= u64::MAX` なので `remainder * 10` は
        // `u128` に必ず収まる（桁あふれしない）。
        remainder *= 10;
        let digit = remainder / divisor;
        remainder %= divisor;
        quotient = quotient
            .checked_mul(10)
            .and_then(|v| v.checked_add(digit))
            .ok_or(NumericError::OutOfRange)?;
    }

    // 同じ理由（`remainder < divisor <= u64::MAX`）で `remainder * 2` も
    // 桁あふれしない。half away from zero: 剰余が除数の半分以上なら切り上げる。
    if remainder * 2 >= divisor {
        quotient = quotient.checked_add(1).ok_or(NumericError::OutOfRange)?;
    }

    let unscaled = i128::try_from(quotient).map_err(|_| NumericError::OutOfRange)?;
    Ok(if negative && unscaled != 0 {
        -unscaled
    } else {
        unscaled
    })
}

/// `NUMERIC` 式の四則演算・剰余の種類（[`decimal_arith`]。`sql::udf_call` の
/// `BuiltinFn::NumericArith` が唯一の呼び出し元。Issue #1812・SQL-42 ポインタ）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DecimalOp {
    Add,
    Sub,
    Mul,
    Div,
    /// 剰余（`%`。符号は被除数に従い、scale は両辺の大きい方。Issue #3273）。
    Rem,
}

/// [`decimal_arith`] の失敗。呼び出し元が `22012`／`22003` へ写像する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DecimalArithError {
    /// 除数が 0。
    DivisionByZero,
    /// 結果が 38 桁・scale 38 を超える、または中間値が `i128` を超える（近似せず拒否する）。
    OutOfRange,
}

/// 2 つの `Decimal` の四則演算を、丸め以外の近似なしで行う（PostgreSQL の numeric 演算に
/// 合わせる。加減は scale の大きい方、乗算は scale の和、除算は `select_div_scale` の scale で
/// half away from zero に丸める）。全演算は checked で、結果は 38 桁以内に収まらなければ
/// [`DecimalArithError::OutOfRange`]。
pub(crate) fn decimal_arith(
    op: DecimalOp,
    a: &Decimal,
    b: &Decimal,
) -> Result<Decimal, DecimalArithError> {
    let oor = |_| DecimalArithError::OutOfRange;
    let result = match op {
        DecimalOp::Add | DecimalOp::Sub => {
            let scale = a.scale.max(b.scale);
            let x = rescale_up(a, scale)?;
            let y = rescale_up(b, scale)?;
            let v = if op == DecimalOp::Add {
                x.checked_add(y)
            } else {
                x.checked_sub(y)
            }
            .ok_or(DecimalArithError::OutOfRange)?;
            Decimal::from_parts(v, scale).map_err(oor)?
        }
        DecimalOp::Mul => {
            let scale = a.scale.saturating_add(b.scale);
            let v = a
                .unscaled
                .checked_mul(b.unscaled)
                .ok_or(DecimalArithError::OutOfRange)?;
            Decimal::from_parts(v, scale).map_err(oor)?
        }
        DecimalOp::Rem => {
            if b.unscaled == 0 {
                return Err(DecimalArithError::DivisionByZero);
            }
            let scale = a.scale.max(b.scale);
            match (rescale_up(a, scale), rescale_up(b, scale)) {
                // 符号は被除数に従う（`i128::checked_rem`。除数 0 は上で除外済み）。
                (Ok(x), Ok(y)) => {
                    let v = x.checked_rem(y).ok_or(DecimalArithError::OutOfRange)?;
                    Decimal::from_parts(v, scale).map_err(oor)?
                }
                _ => rem_wide(a, b)?,
            }
        }
        DecimalOp::Div => {
            if b.unscaled == 0 {
                return Err(DecimalArithError::DivisionByZero);
            }
            let negative = (a.unscaled < 0) != (b.unscaled < 0);
            let num_abs = a.unscaled.unsigned_abs();
            let den = b.unscaled.unsigned_abs();
            let rscale = select_div_scale_wide(
                U256::from_u128(num_abs),
                u32::from(a.scale),
                den,
                u32::from(b.scale),
            )
            .map_err(oor)?;
            let factor = pow10(b.scale).ok_or(DecimalArithError::OutOfRange)?;
            let num = U256::from_u128(num_abs)
                .checked_mul_u128(factor.unsigned_abs())
                .ok_or(DecimalArithError::OutOfRange)?;
            let q = div_round_wide(num, u32::from(a.scale), den, rscale).map_err(oor)?;
            let q = if negative { -q } else { q };
            let scale = u8::try_from(rscale).map_err(|_| DecimalArithError::OutOfRange)?;
            Decimal::from_parts(q, scale).map_err(oor)?
        }
    };
    if result.fits_precision(MAX_PRECISION) {
        Ok(result)
    } else {
        Err(DecimalArithError::OutOfRange)
    }
}

/// 桁そろえで `i128` があふれる剰余を 256 bit の中間値で正確に計算する。
/// - 被除数側があふれる（`a.scale < b.scale`）: `|a| * 10^k mod |b|`（scale は `b.scale`）。
/// - 除数側があふれる: `|b| * 10^k > i128::MAX >= |a|` なので結果は `a` そのもの。
fn rem_wide(a: &Decimal, b: &Decimal) -> Result<Decimal, DecimalArithError> {
    let oor = |_| DecimalArithError::OutOfRange;
    if a.scale >= b.scale {
        return Ok(*a);
    }
    let factor = pow10(b.scale - a.scale).ok_or(DecimalArithError::OutOfRange)?;
    let wide = U256::mul_wide(a.unscaled.unsigned_abs(), factor.unsigned_abs());
    let (_, r) = wide
        .divmod_u128(b.unscaled.unsigned_abs())
        .ok_or(DecimalArithError::OutOfRange)?;
    let r = i128::try_from(r).map_err(|_| DecimalArithError::OutOfRange)?;
    let v = if a.unscaled < 0 { -r } else { r };
    Decimal::from_parts(v, b.scale).map_err(oor)
}

/// 正確な numeric 関数の失敗（`22003` へ写像する）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NumericFnOutOfRange;

/// `unscaled / 10^k` を 0 方向へ丸めた商と、四捨五入（half away from zero）で 1 進むかを返す。
/// `k > MAX_PRECISION` は |unscaled| < 10^k / 2 なので商 0・繰り上げなし。
fn div_pow10_parts(unscaled: i128, k: u32) -> Result<(i128, bool), NumericFnOutOfRange> {
    let Some(p) = u8::try_from(k).ok().and_then(pow10) else {
        return Ok((0, false));
    };
    let q = unscaled.checked_div(p).ok_or(NumericFnOutOfRange)?;
    let r = unscaled
        .checked_rem(p)
        .ok_or(NumericFnOutOfRange)?
        .unsigned_abs();
    let p_abs = p.unsigned_abs();
    Ok((q, r != 0 && r >= p_abs.saturating_sub(r)))
}

/// `round(x, n)`（`half_away = true`）／`trunc(x, n)`。結果の scale は `max(n, 0)`（PG 17 と同じ）。
/// `n` が `MAX_PRECISION` を超える、または結果が 38 桁を超えると [`NumericFnOutOfRange`]。
pub(crate) fn round_trunc_decimal(
    d: &Decimal,
    n: i64,
    half_away: bool,
) -> Result<Decimal, NumericFnOutOfRange> {
    let out_scale = u8::try_from(n.max(0)).map_err(|_| NumericFnOutOfRange)?;
    if out_scale > MAX_PRECISION {
        return Err(NumericFnOutOfRange);
    }
    let finish = |v: i128| -> Result<Decimal, NumericFnOutOfRange> {
        let r = Decimal::from_parts(v, out_scale).map_err(|_| NumericFnOutOfRange)?;
        if r.fits_precision(MAX_PRECISION) {
            Ok(r)
        } else {
            Err(NumericFnOutOfRange)
        }
    };
    let ds = i64::from(d.scale);
    if n >= ds {
        let f = pow10(
            u8::try_from(n.checked_sub(ds).ok_or(NumericFnOutOfRange)?)
                .map_err(|_| NumericFnOutOfRange)?,
        )
        .ok_or(NumericFnOutOfRange)?;
        return finish(d.unscaled.checked_mul(f).ok_or(NumericFnOutOfRange)?);
    }
    // 10^(ds - n) で割る（n < 0 の桁は商へ 10^-n を掛け戻す）。
    let k = u32::try_from(ds.checked_sub(n).ok_or(NumericFnOutOfRange)?)
        .map_err(|_| NumericFnOutOfRange)?;
    let (q, up) = div_pow10_parts(d.unscaled, k)?;
    let step = if up && half_away {
        if d.unscaled < 0 {
            -1
        } else {
            1
        }
    } else {
        0
    };
    let mut v = q.checked_add(step).ok_or(NumericFnOutOfRange)?;
    if n < 0 {
        let m = n
            .checked_neg()
            .and_then(|m| u8::try_from(m).ok())
            .and_then(pow10);
        v = match m {
            Some(m) => v.checked_mul(m).ok_or(NumericFnOutOfRange)?,
            // 10^-n が 38 桁を超える丸め先は、商が 0 なら 0 のまま（それ以外は表現できない）。
            None if v == 0 => 0,
            None => return Err(NumericFnOutOfRange),
        };
    }
    finish(v)
}

/// `floor(x)`（`ceil = false`）／`ceil(x)`。結果の scale は 0。
pub(crate) fn floor_ceil_decimal(d: &Decimal, ceil: bool) -> Result<Decimal, NumericFnOutOfRange> {
    let (q, _) = div_pow10_parts(d.unscaled, u32::from(d.scale))?;
    let p = pow10(d.scale).ok_or(NumericFnOutOfRange)?;
    let has_frac = d.unscaled.checked_rem(p).ok_or(NumericFnOutOfRange)? != 0;
    let v = match (has_frac, ceil, d.unscaled < 0) {
        (true, true, false) => q.checked_add(1),
        (true, false, true) => q.checked_sub(1),
        _ => Some(q),
    }
    .ok_or(NumericFnOutOfRange)?;
    Decimal::from_parts(v, 0).map_err(|_| NumericFnOutOfRange)
}

/// `v` の小数点以下の桁数を `from` から `to`（`from` 以上）へ増やす（checked。桁は落とさない）。
pub(crate) fn scale_up_unscaled(v: i128, from: u8, to: u8) -> Option<i128> {
    v.checked_mul(pow10(to.checked_sub(from)?)?)
}

/// `d` を `scale` の unscaled 値へ損失なく直せるならその値、直せなければ `None`。
pub(crate) fn unscaled_at_scale(d: &Decimal, scale: u8) -> Option<i128> {
    if d.scale <= scale {
        return scale_up_unscaled(d.unscaled, d.scale, scale);
    }
    let factor = pow10(d.scale - scale)?;
    (d.unscaled % factor == 0).then(|| d.unscaled / factor)
}

/// `abs(x)`。scale は保つ。
pub(crate) fn abs_decimal(d: &Decimal) -> Result<Decimal, NumericFnOutOfRange> {
    let v = d.unscaled.checked_abs().ok_or(NumericFnOutOfRange)?;
    Decimal::from_parts(v, d.scale).map_err(|_| NumericFnOutOfRange)
}

/// `d` の unscaled を `scale`（`d.scale` 以上）へ桁上げする（checked）。
fn rescale_up(d: &Decimal, scale: u8) -> Result<i128, DecimalArithError> {
    let factor = pow10(scale - d.scale).ok_or(DecimalArithError::OutOfRange)?;
    d.unscaled
        .checked_mul(factor)
        .ok_or(DecimalArithError::OutOfRange)
}
/// 分散系集計（`variance`／`var_pop`／`var_samp`。SQL-57・Issue #1803）の中間値用の
/// 256 bit 符号なし整数。`bigint` の二乗和 × 行数は `i128` を容易に超えるため、
/// 外部クレートを足さずに最小限の演算だけを自作する（`sql::variance` が唯一の利用者）。
/// 全演算は checked で、`unsafe` を使わない。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct U256 {
    // フィールド順が比較順（上位 → 下位）になるよう hi を先に置く。
    hi: u128,
    lo: u128,
}

impl U256 {
    pub(crate) const ZERO: U256 = U256 { hi: 0, lo: 0 };

    pub(crate) fn from_u128(v: u128) -> Self {
        U256 { hi: 0, lo: v }
    }

    pub(crate) fn is_zero(&self) -> bool {
        self.hi == 0 && self.lo == 0
    }

    /// 2 つの `u128` の積（256 bit に必ず収まる）。64 bit limb の部分積から組み立てる。
    pub(crate) fn mul_wide(a: u128, b: u128) -> Self {
        const M: u128 = u64::MAX as u128;
        let (a0, a1) = (a & M, a >> 64);
        let (b0, b1) = (b & M, b >> 64);
        let p00 = a0 * b0;
        let p01 = a0 * b1;
        let p10 = a1 * b0;
        let p11 = a1 * b1;
        // 各部分積は 2^128 未満。mid は高々 3 * (2^64 - 1) で u128 に収まる。
        let mid = (p00 >> 64) + (p01 & M) + (p10 & M);
        let lo = (p00 & M) | ((mid & M) << 64);
        let hi = p11 + (p01 >> 64) + (p10 >> 64) + (mid >> 64);
        U256 { hi, lo }
    }

    pub(crate) fn checked_add(self, other: U256) -> Option<U256> {
        let (lo, carry) = self.lo.overflowing_add(other.lo);
        let hi = self
            .hi
            .checked_add(other.hi)?
            .checked_add(u128::from(carry))?;
        Some(U256 { hi, lo })
    }

    pub(crate) fn checked_add_u128(self, other: u128) -> Option<U256> {
        self.checked_add(U256::from_u128(other))
    }

    /// `self - other`。`self < other` なら `None`。
    pub(crate) fn checked_sub(self, other: U256) -> Option<U256> {
        if self < other {
            return None;
        }
        let (lo, borrow) = self.lo.overflowing_sub(other.lo);
        let hi = self.hi - other.hi - u128::from(borrow);
        Some(U256 { hi, lo })
    }

    pub(crate) fn checked_mul_u128(self, m: u128) -> Option<U256> {
        let low = U256::mul_wide(self.lo, m);
        let high = U256::mul_wide(self.hi, m);
        // `self.hi * m` が 128 bit を超える（256 bit 超過）なら桁あふれ。
        if high.hi != 0 {
            return None;
        }
        let hi = low.hi.checked_add(high.lo)?;
        Some(U256 { hi, lo: low.lo })
    }

    /// `self / d` の商と剰余（`d != 0` が前提。0 は `None`）。剰余は `d` 未満なので `u128`。
    /// 二進の shift-subtract（256 反復）。呼び出しは確定時の数回だけで性能は問題にならない。
    pub(crate) fn divmod_u128(self, d: u128) -> Option<(U256, u128)> {
        if d == 0 {
            return None;
        }
        let mut quotient = U256::ZERO;
        let mut rem: u128 = 0;
        for i in (0..256u32).rev() {
            let bit = if i >= 128 {
                (self.hi >> (i - 128)) & 1
            } else {
                (self.lo >> i) & 1
            };
            let carry = rem >> 127;
            rem = (rem << 1) | bit;
            // carry が立つ場合の真の値は 2^128 + rem で、必ず d 以上（d < 2^128）。
            if carry == 1 || rem >= d {
                rem = rem.wrapping_sub(d);
                if i >= 128 {
                    quotient.hi |= 1u128 << (i - 128);
                } else {
                    quotient.lo |= 1u128 << i;
                }
            }
        }
        Some((quotient, rem))
    }

    /// `floor(sqrt(self))`。結果は必ず `u128` に収まる（`sqrt(2^256 - 1) < 2^128`）。
    /// `stddev` 系（Issue #1804）の確定時に 1 回だけ呼ぶ。`u128` の二分探索（128 反復）で、
    /// Newton 法のように `x + N/x` が桁あふれする中間値を作らない。
    pub(crate) fn isqrt(self) -> u128 {
        let mut lo: u128 = 0;
        let mut hi: u128 = u128::MAX;
        // 不変条件: lo^2 <= self、答えは [lo, hi]。
        while lo < hi {
            let gap = hi - lo;
            let mid = lo + gap / 2 + (gap & 1);
            if U256::mul_wide(mid, mid) <= self {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        lo
    }

    /// `i128` に収まるなら変換する。
    pub(crate) fn to_i128(self) -> Option<i128> {
        if self.hi != 0 {
            return None;
        }
        i128::try_from(self.lo).ok()
    }
}

/// 非負の `Decimal` の平方根を、入力と同じ scale へ half-up で丸めて返す
/// （`stddev` 系。Issue #1804）。PostgreSQL 17 の `numeric_stddev_internal` が
/// 丸め済みの分散に対し同じ除算 scale で `sqrt_var` を取る手順に対応する。
/// 負の入力は呼び出し元の不変条件違反として `Malformed`、結果が `i128` に収まらなければ
/// `OutOfRange`。
pub(crate) fn sqrt_round_decimal(d: &Decimal) -> Result<Decimal, NumericError> {
    let unscaled = u128::try_from(d.unscaled())
        .map_err(|_| NumericError::Malformed("square root of a negative value".to_string()))?;
    let factor = pow10(d.scale())
        .ok_or(NumericError::OutOfRange)?
        .unsigned_abs();
    // sqrt(u / 10^s) を 10^s 倍した値の 2 乗は u * 10^s。
    let n = U256::mul_wide(unscaled, factor);
    let r = n.isqrt();
    let r_sq = U256::mul_wide(r, r);
    let rem = n
        .checked_sub(r_sq)
        .ok_or_else(|| NumericError::Malformed("isqrt remainder underflow".to_string()))?;
    // N が整数なので、(r + 1/2)^2 = r^2 + r + 1/4 との比較は rem > r で厳密に判定できる。
    let rounded = if rem > U256::from_u128(r) {
        r.checked_add(1).ok_or(NumericError::OutOfRange)?
    } else {
        r
    };
    let rounded = i128::try_from(rounded).map_err(|_| NumericError::OutOfRange)?;
    Decimal::from_parts(rounded, d.scale())
}

/// `value = u / 10^dscale`（`u` は非負）の NBASE(=10000) 表現での weight と先頭桁を返す
/// （PostgreSQL の numeric の `weight`／`digits[0]` 相当。小数点位置に揃えた 4 桁区切り）。
/// 0 は `(0, 0)`。
fn nbase_weight_first(u: U256, dscale: u32) -> Result<(i64, u128), NumericError> {
    if u.is_zero() {
        return Ok((0, 0));
    }
    // 小数部の桁数を 4 の倍数にそろえる（値は変えず unscaled だけを 10 倍する）。
    let pad = (4 - dscale % 4) % 4;
    let factor = pow10(u8::try_from(pad).map_err(|_| NumericError::OutOfRange)?)
        .ok_or(NumericError::OutOfRange)?;
    let aligned = u
        .checked_mul_u128(factor.unsigned_abs())
        .ok_or(NumericError::OutOfRange)?;
    let frac_groups = i64::from((dscale + pad) / 4);
    let mut groups: i64 = 0;
    let mut rest = aligned;
    loop {
        let (q, r) = rest
            .divmod_u128(10_000)
            .ok_or_else(|| NumericError::Malformed("NBASE divisor must not be zero".to_string()))?;
        groups += 1;
        if q.is_zero() {
            return Ok((groups - 1 - frac_groups, r));
        }
        rest = q;
    }
}

/// PostgreSQL の `select_div_scale`（`numeric.c`）の一般化。被除数 `num / 10^num_dscale` と
/// 除数 `den / 10^den_dscale` の NBASE 先頭桁と weight から `16 - 4 * qweight` を求め、
/// 双方の dscale 以上・`0..=1000` に収める（Issue #1803。分散の除算結果 scale の決定）。
pub(crate) fn select_div_scale_wide(
    num: U256,
    num_dscale: u32,
    den: u128,
    den_dscale: u32,
) -> Result<u32, NumericError> {
    let (w_num, first_num) = nbase_weight_first(num, num_dscale)?;
    let (w_den, first_den) = nbase_weight_first(U256::from_u128(den), den_dscale)?;
    let mut qweight = w_num - w_den;
    if first_num <= first_den {
        qweight -= 1;
    }
    let rscale = 16i64
        .saturating_sub(qweight.saturating_mul(4))
        .max(i64::from(num_dscale))
        .max(i64::from(den_dscale))
        .clamp(0, 1000);
    u32::try_from(rscale).map_err(|_| NumericError::OutOfRange)
}

/// `num / (10^num_scale * den)` を `result_scale` 桁の unscaled 整数へ丸める（half away from
/// zero。`num`・`den` は非負）。`result_scale < num_scale` と `den == 0` は
/// [`NumericError::Malformed`]（呼び出し元の不変条件違反）、`result_scale` が [`MAX_PRECISION`]
/// 超または結果が `i128` を超える場合は [`NumericError::OutOfRange`]。
/// 1 桁ずつ商を確定する長除算で、中間剰余は常に `den` 未満。
pub(crate) fn div_round_wide(
    num: U256,
    num_scale: u32,
    den: u128,
    result_scale: u32,
) -> Result<i128, NumericError> {
    if den == 0 || result_scale < num_scale {
        return Err(NumericError::Malformed(
            "invalid division operands".to_string(),
        ));
    }
    if result_scale > u32::from(MAX_PRECISION) {
        return Err(NumericError::OutOfRange);
    }
    let (mut quotient, mut rem) = num
        .divmod_u128(den)
        .ok_or_else(|| NumericError::Malformed("division by zero".to_string()))?;
    for _ in 0..(result_scale - num_scale) {
        let (digit_wide, next_rem) = U256::mul_wide(rem, 10)
            .divmod_u128(den)
            .ok_or_else(|| NumericError::Malformed("division by zero".to_string()))?;
        // `rem < den` なので 10 * rem / den は 10 未満。
        if digit_wide.hi != 0 || digit_wide.lo >= 10 {
            return Err(NumericError::Malformed(
                "long division digit out of range".to_string(),
            ));
        }
        quotient = quotient
            .checked_mul_u128(10)
            .and_then(|q| q.checked_add_u128(digit_wide.lo))
            .ok_or(NumericError::OutOfRange)?;
        rem = next_rem;
    }
    // half away from zero: `2 * rem >= den`（`rem < den` なので桁あふれしない書き方）。
    if rem >= den - rem {
        quotient = quotient
            .checked_add_u128(1)
            .ok_or(NumericError::OutOfRange)?;
    }
    quotient.to_i128().ok_or(NumericError::OutOfRange)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(unscaled: i128, scale: u8) -> Decimal {
        Decimal::from_parts(unscaled, scale).expect("test scale must be within MAX_PRECISION")
    }

    #[test]
    fn decimal_arith_matches_postgres_scales() {
        use DecimalOp::{Add, Div, Mul, Sub};
        // 加減は scale の大きい方、乗算は scale の和。
        assert_eq!(decimal_arith(Add, &d(150, 2), &d(1, 0)), Ok(d(250, 2)));
        assert_eq!(decimal_arith(Sub, &d(0, 0), &d(275, 2)), Ok(d(-275, 2)));
        assert_eq!(decimal_arith(Mul, &d(1375, 2), &d(15, 1)), Ok(d(20625, 3)));
        // 13.75 / 4 = 3.4375（select_div_scale で scale 16）、符号は別に扱う。
        assert_eq!(
            decimal_arith(Div, &d(1375, 2), &d(4, 0)),
            Ok(d(34_375_000_000_000_000, 16))
        );
        assert_eq!(
            decimal_arith(Div, &d(-1375, 2), &d(4, 0)),
            Ok(d(-34_375_000_000_000_000, 16))
        );
        // 被除数の先頭桁 <= 除数の先頭桁なら scale 20（PostgreSQL 17: 2/3 = 0.66666666666666666667）。
        assert_eq!(
            decimal_arith(Div, &d(2, 0), &d(3, 0)),
            Ok(d(66_666_666_666_666_666_667, 20))
        );
        assert_eq!(
            decimal_arith(Div, &d(1, 0), &d(0, 0)),
            Err(DecimalArithError::DivisionByZero)
        );
    }

    /// Issue #3273: 剰余は符号が被除数に従い、scale は両辺の大きい方（PostgreSQL 17 の numeric `%`）。
    #[test]
    fn decimal_rem_follows_dividend_sign_and_max_scale() {
        use DecimalOp::Rem;
        // 10.5 % 3 = 1.5、7.00 % 2.5 = 2.00。
        assert_eq!(decimal_arith(Rem, &d(105, 1), &d(3, 0)), Ok(d(15, 1)));
        assert_eq!(decimal_arith(Rem, &d(700, 2), &d(25, 1)), Ok(d(200, 2)));
        // 符号は被除数に従う。
        assert_eq!(decimal_arith(Rem, &d(-105, 1), &d(3, 0)), Ok(d(-15, 1)));
        assert_eq!(decimal_arith(Rem, &d(105, 1), &d(-3, 0)), Ok(d(15, 1)));
        assert_eq!(
            decimal_arith(Rem, &d(7, 0), &d(0, 0)),
            Err(DecimalArithError::DivisionByZero)
        );
        assert_eq!(
            decimal_arith(Rem, &d(7, 0), &d(0, 2)),
            Err(DecimalArithError::DivisionByZero)
        );
    }

    #[test]
    fn decimal_rem_computes_wide_intermediates_exactly() {
        use DecimalOp::Rem;
        let nines = d(10i128.pow(38) - 1, 0);
        // 被除数側の桁上げが i128 を超える: (10^38 - 1) * 10 mod 5 = 0。
        assert_eq!(decimal_arith(Rem, &nines, &d(5, 1)), Ok(d(0, 1)));
        // (10^38 - 1) * 100 mod 7 は 10^38 - 1 = 99..9 から計算した値と一致する。
        let expect = ((10u128.pow(38) - 1) % 7 * 100 % 7) as i128;
        assert_eq!(decimal_arith(Rem, &nines, &d(7, 2)), Ok(d(expect, 2)));
        // 符号は被除数に従う。
        let neg = d(-(10i128.pow(38) - 1), 0);
        assert_eq!(decimal_arith(Rem, &neg, &d(7, 2)), Ok(d(-expect, 2)));
        // 除数側の桁上げがあふれる場合、結果は被除数そのもの（scale も保つ）。
        assert_eq!(
            decimal_arith(Rem, &d(5, 38), &d(10i128.pow(37), 0)),
            Ok(d(5, 38))
        );
        // 結果が 38 桁を超える組は 22003 のまま。
        assert_eq!(
            decimal_arith(Rem, &d(i128::MAX, 0), &d(16 * 10i128.pow(37), 1)),
            Err(DecimalArithError::OutOfRange)
        );
    }

    #[test]
    fn exact_numeric_functions_follow_pg_scale_rules() {
        // round: half away from zero・scale は max(n, 0)。
        assert_eq!(round_trunc_decimal(&d(125, 2), 1, true), Ok(d(13, 1)));
        assert_eq!(round_trunc_decimal(&d(-125, 2), 1, true), Ok(d(-13, 1)));
        assert_eq!(round_trunc_decimal(&d(15, 1), 0, true), Ok(d(2, 0)));
        assert_eq!(round_trunc_decimal(&d(15, 1), 4, true), Ok(d(15000, 4)));
        assert_eq!(round_trunc_decimal(&d(1250, 0), -2, true), Ok(d(1300, 0)));
        assert_eq!(round_trunc_decimal(&d(1, 0), -50, true), Ok(d(0, 0)));
        assert_eq!(
            round_trunc_decimal(&d(1, 0), 39, true),
            Err(NumericFnOutOfRange)
        );
        // trunc は 0 方向。
        assert_eq!(round_trunc_decimal(&d(-179, 2), 1, false), Ok(d(-17, 1)));
        assert_eq!(round_trunc_decimal(&d(179, 2), 0, false), Ok(d(1, 0)));
        // floor / ceil は scale 0。
        assert_eq!(floor_ceil_decimal(&d(15, 1), false), Ok(d(1, 0)));
        assert_eq!(floor_ceil_decimal(&d(15, 1), true), Ok(d(2, 0)));
        assert_eq!(floor_ceil_decimal(&d(-15, 1), false), Ok(d(-2, 0)));
        assert_eq!(floor_ceil_decimal(&d(-15, 1), true), Ok(d(-1, 0)));
        assert_eq!(floor_ceil_decimal(&d(30, 1), true), Ok(d(3, 0)));
        // abs は scale を保つ。
        assert_eq!(abs_decimal(&d(-150, 2)), Ok(d(150, 2)));
        assert_eq!(abs_decimal(&d(i128::MIN, 0)), Err(NumericFnOutOfRange));
    }

    #[test]
    fn decimal_arith_rejects_overflow_instead_of_approximating() {
        use DecimalOp::{Add, Mul};
        let big = d(10i128.pow(37) * 9, 0);
        assert_eq!(
            decimal_arith(Add, &big, &big),
            Err(DecimalArithError::OutOfRange)
        );
        assert_eq!(
            decimal_arith(Mul, &big, &big),
            Err(DecimalArithError::OutOfRange)
        );
        // scale の和が 38 を超える乗算も拒否する。
        assert_eq!(
            decimal_arith(Mul, &d(1, 30), &d(1, 30)),
            Err(DecimalArithError::OutOfRange)
        );
    }

    #[test]
    fn parses_basic_values() {
        assert_eq!(parse_for_column("1.50", 5, 2), Ok(d(150, 2)));
        assert_eq!(parse_for_column("-1.50", 5, 2), Ok(d(-150, 2)));
        assert_eq!(parse_for_column("+1.50", 5, 2), Ok(d(150, 2)));
        assert_eq!(parse_for_column("0", 5, 2), Ok(d(0, 2)));
        assert_eq!(parse_for_column("0.0", 5, 2), Ok(d(0, 2)));
    }

    #[test]
    fn accepts_leading_and_trailing_dot_forms() {
        assert_eq!(parse_for_column(".5", 5, 2), Ok(d(50, 2)));
        assert_eq!(parse_for_column("5.", 5, 2), Ok(d(500, 2)));
    }

    #[test]
    fn pads_short_fraction_with_zeros() {
        assert_eq!(parse_for_column("1.5", 5, 2), Ok(d(150, 2)));
        assert_eq!(parse_for_column("1", 5, 2), Ok(d(100, 2)));
    }

    #[test]
    fn rounds_half_away_from_zero() {
        assert_eq!(parse_for_column("1.005", 5, 2), Ok(d(101, 2)));
        assert_eq!(parse_for_column("-1.005", 5, 2), Ok(d(-101, 2)));
        assert_eq!(parse_for_column("1.004", 5, 2), Ok(d(100, 2)));
        assert_eq!(parse_for_column("1.999", 5, 2), Ok(d(200, 2)));
    }

    #[test]
    fn rounding_carry_can_overflow() {
        // NUMERIC(5,2) の最大は 999.99。丸め後 1000.00 になる入力は桁あふれ。
        assert_eq!(
            parse_for_column("999.995", 5, 2),
            Err(NumericError::OutOfRange)
        );
    }

    #[test]
    fn rejects_malformed_literals() {
        for bad in [
            "", "+", "-", "abc", "1.2.3", " 1", "1 ", "NaN", "Infinity", ".", "1e", "1e+", "1e-",
            "e3", ".e3", "+e3", "1e3.5", "1e3e4", "1e 3", "1 e3", "1ee3", "1e+-3",
        ] {
            assert!(
                matches!(
                    parse_for_column(bad, 10, 2),
                    Err(NumericError::Malformed(_))
                ),
                "expected Malformed for {bad:?}"
            );
        }
    }

    #[test]
    fn rejects_overlong_literal() {
        let too_long = "1".repeat(MAX_LITERAL_LEN + 1);
        assert_eq!(
            parse_for_column(&too_long, 38, 0),
            Err(NumericError::Malformed("literal too long".to_string()))
        );
    }

    #[test]
    fn boundary_precision_38_0() {
        let max = "9".repeat(38);
        let parsed = parse_for_column(&max, 38, 0).expect("max value must fit");
        assert_eq!(
            parsed.unscaled(),
            99_999_999_999_999_999_999_999_999_999_999_999_999i128
        );
        let neg = format!("-{max}");
        let parsed_neg = parse_for_column(&neg, 38, 0).expect("min value must fit");
        assert_eq!(
            parsed_neg.unscaled(),
            -99_999_999_999_999_999_999_999_999_999_999_999_999i128
        );

        let overflow = "1".to_string() + &"0".repeat(38);
        assert_eq!(
            parse_for_column(&overflow, 38, 0),
            Err(NumericError::OutOfRange)
        );
    }

    #[test]
    fn boundary_precision_38_38() {
        let frac = "9".repeat(38);
        let text = format!("0.{frac}");
        let parsed = parse_for_column(&text, 38, 38).expect("scale 38 boundary must fit");
        assert_eq!(parsed.scale(), 38);
    }

    #[test]
    fn boundary_precision_1_0() {
        assert_eq!(parse_for_column("9", 1, 0), Ok(d(9, 0)));
        assert_eq!(parse_for_column("10", 1, 0), Err(NumericError::OutOfRange));
        assert_eq!(parse_for_column("-10", 1, 0), Err(NumericError::OutOfRange));
    }

    #[test]
    fn negative_zero_normalizes() {
        let v = parse_for_column("-0.00", 5, 2).expect("negative zero literal must parse");
        assert_eq!(v.unscaled(), 0);
        assert_eq!(v.to_string(), "0.00");
    }

    #[test]
    fn display_formats_canonical_text() {
        assert_eq!(d(150, 2).to_string(), "1.50");
        assert_eq!(d(-150, 2).to_string(), "-1.50");
        assert_eq!(d(-50, 2).to_string(), "-0.50");
        assert_eq!(d(-1, 2).to_string(), "-0.01");
        assert_eq!(d(-100, 2).to_string(), "-1.00");
        assert_eq!(d(0, 2).to_string(), "0.00");
        assert_eq!(d(5, 0).to_string(), "5");
    }

    #[test]
    fn fits_precision_boundary_is_strict() {
        // NUMERIC(2,0) は -99..=99。100 は収まらない。
        assert!(d(99, 0).fits_precision(2));
        assert!(!d(100, 0).fits_precision(2));
        assert!(!d(-100, 0).fits_precision(2));
    }

    #[test]
    fn from_parts_rejects_out_of_range_scale() {
        // カタログ検証（`0..=MAX_PRECISION`）を経由せず `MAX_PRECISION` 超過の `scale` を
        // 渡しても、丸めず（`10^-39` を `10^-38` に変えない）明示的に拒否することを固定する。
        assert_eq!(Decimal::from_parts(1, 39), Err(NumericError::OutOfRange));
        assert_eq!(
            Decimal::from_parts(5, u8::MAX),
            Err(NumericError::OutOfRange)
        );
        // 境界値（`MAX_PRECISION` ちょうど）は受理される。
        assert!(Decimal::from_parts(1, MAX_PRECISION).is_ok());
    }

    #[test]
    fn cmp_exact_same_scale() {
        use std::cmp::Ordering;
        assert_eq!(cmp_exact(&d(100, 2), &d(100, 2)), Ordering::Equal);
        assert_eq!(cmp_exact(&d(100, 2), &d(101, 2)), Ordering::Less);
        assert_eq!(cmp_exact(&d(101, 2), &d(100, 2)), Ordering::Greater);
    }

    #[test]
    fn cmp_exact_different_scale_does_not_round() {
        use std::cmp::Ordering;
        // 1.005 (scale 3) と 1.01 (scale 2) は丸めれば等しく見えうるが、
        // 正確な数値としては 1.005 < 1.01 でなければならない（設計上の要件。
        // 列の scale で丸めて解析すると `x > 1.005` の意味が変わってしまう）。
        assert_eq!(cmp_exact(&d(1005, 3), &d(101, 2)), Ordering::Less);
        assert_eq!(cmp_exact(&d(101, 2), &d(1005, 3)), Ordering::Greater);
        // 1.10 (scale 2) と 1.100 (scale 3) は数値として等しい。
        assert_eq!(cmp_exact(&d(110, 2), &d(1100, 3)), Ordering::Equal);
    }

    #[test]
    fn cmp_exact_handles_sign_and_zero_boundary() {
        use std::cmp::Ordering;
        assert_eq!(cmp_exact(&d(-150, 2), &d(150, 2)), Ordering::Less);
        assert_eq!(cmp_exact(&d(-150, 2), &d(-100, 2)), Ordering::Less);
        assert_eq!(cmp_exact(&d(0, 2), &d(0, 5)), Ordering::Equal);
        // -0.5 (scale 1) と -0.50 (scale 2) はいずれも同じ値。
        assert_eq!(cmp_exact(&d(-5, 1), &d(-50, 2)), Ordering::Equal);
        // -0.01 と 0 の境界（負の小数部の床除算が正しく処理されること）。
        assert_eq!(cmp_exact(&d(-1, 2), &d(0, 2)), Ordering::Less);
    }

    #[test]
    fn cmp_exact_max_precision_does_not_overflow() {
        use std::cmp::Ordering;
        // 38 桁の最大値付近同士の比較で `i128` オーバーフローが起きないこと。
        let max_unscaled: i128 = POW10[MAX_PRECISION as usize] - 1;
        let a = d(max_unscaled, MAX_PRECISION);
        let b = d(max_unscaled, 0);
        // a は 0.999...9（38 桁）、b は 999...9（38 桁の整数）で a < b。
        assert_eq!(cmp_exact(&a, &b), Ordering::Less);
        assert_eq!(cmp_exact(&a, &a), Ordering::Equal);
    }

    // --- avg_integer（Issue #2270・PG17 オラクル） ---------------------------

    #[test]
    fn avg_integer_matches_postgres_scale_and_value() {
        let cases: [(i128, u64, &str); 9] = [
            (3, 2, "1.5000000000000000"),
            (2, 2, "1.00000000000000000000"),
            (1, 1, "1.00000000000000000000"),
            (0, 1, "0.00000000000000000000"),
            (5_000_050_000, 100_000, "50000.500000000000"),
            (4, 3, "1.3333333333333333"),
            (5, 3, "1.6666666666666667"),
            (-7, 2, "-3.5000000000000000"),
            (18_446_744_073_709_551_614, 2, "9223372036854775807"),
        ];
        for (sum, count, want) in cases {
            let got = avg_integer(sum, count).unwrap();
            assert_eq!(got.to_string(), want, "sum={sum} count={count}");
        }
    }

    #[test]
    fn avg_integer_rejects_zero_count_and_stays_in_precision() {
        assert!(avg_integer(1, 0).is_err());
        let big = avg_integer(i128::from(i64::MAX) * 1_000_000, u64::MAX).unwrap();
        assert!(big.fits_precision(MAX_PRECISION));
        assert!(pg_div_result_scale(1, u64::MAX) <= 40);
    }

    // --- avg_unscaled（D6・Issue #892） -------------------------------------

    #[test]
    fn avg_unscaled_exact_division_needs_no_rounding() {
        // 1.00 + 2.00 = 3.00（sum=300, scale=2）を 2 件で割ると 1.50。
        assert_eq!(avg_unscaled(300, 2, 2, 4), Ok(15000));
    }

    #[test]
    fn avg_unscaled_rounds_half_away_from_zero() {
        // 0.01 / 3 = 0.003333... を scale 4 まで求めると 0.0033（切り捨て側）。
        assert_eq!(avg_unscaled(1, 3, 2, 4), Ok(33));
        // 0.05 / 2 = 0.025 を scale 2 で丸めると 0.03（4 捨 5 入ではなく
        // 5 は必ず切り上げる half away from zero）。
        assert_eq!(avg_unscaled(5, 2, 2, 2), Ok(3));
    }

    #[test]
    fn avg_unscaled_rounds_negative_values_away_from_zero() {
        // -0.05 / 2 = -0.025 → 絶対値が大きい方（-0.03）へ丸める。
        assert_eq!(avg_unscaled(-5, 2, 2, 2), Ok(-3));
    }

    #[test]
    fn avg_unscaled_same_scale_is_plain_division_with_rounding() {
        assert_eq!(avg_unscaled(10, 4, 0, 0), Ok(3));
        assert_eq!(avg_unscaled(10, 3, 0, 0), Ok(3));
    }

    #[test]
    fn avg_unscaled_rejects_zero_count() {
        assert!(matches!(
            avg_unscaled(1, 0, 2, 4),
            Err(NumericError::Malformed(_))
        ));
    }

    #[test]
    fn avg_unscaled_rejects_shrinking_scale() {
        assert!(matches!(
            avg_unscaled(1, 1, 4, 2),
            Err(NumericError::Malformed(_))
        ));
    }

    #[test]
    fn avg_unscaled_large_sum_does_not_overflow_intermediate_math() {
        // sum が大きく `sum * 10^(to_scale-from_scale)` を素直に計算すると
        // i128 を超える組み合わせでも、1 桁ずつ商を確定する長除算（各ステップの
        // 剰余は常に `count` 未満）のため、最終結果が 38 桁以内に収まる限り
        // オーバーフローしない（D6 のコメント参照）。
        let large_sum = 12_345_678_901_234_567_890i128; // 20 桁
        assert!(avg_unscaled(large_sum, 7, 0, 16).is_ok());
    }

    #[test]
    fn avg_unscaled_overflow_is_rejected() {
        // 除算結果が 38 桁を超える場合、桁を積み上げる過程で `checked_mul`/
        // `checked_add` が失敗し `OutOfRange` になる。
        let near_max = 99_999_999_999_999_999_999_999_999_999_999_999_999i128;
        assert_eq!(
            avg_unscaled(near_max, 1, 0, 30),
            Err(NumericError::OutOfRange)
        );
    }

    // ------------------------------------------------------------------
    // Issue #893: `rescale_bounds_for_column`（`NUMERIC` 列の二次索引境界）
    // ------------------------------------------------------------------

    fn bound_contains_i128(
        bounds: (std::ops::Bound<i128>, std::ops::Bound<i128>),
        v: i128,
    ) -> bool {
        use std::ops::Bound;
        let lower_ok = match bounds.0 {
            Bound::Included(l) => v >= l,
            Bound::Excluded(l) => v > l,
            Bound::Unbounded => true,
        };
        let upper_ok = match bounds.1 {
            Bound::Included(u) => v <= u,
            Bound::Excluded(u) => v < u,
            Bound::Unbounded => true,
        };
        lower_ok && upper_ok
    }

    /// [`rescale_bounds_for_column`] が返す境界が、列側の候補 `unscaled` 値
    /// （`col_scale` 固定）を [`cmp_exact`] による brute-force オラクルと
    /// 完全一致でふるい分けることを、列スケール・リテラルスケールの
    /// 大小関係の両方（リテラルの方が精度が高い／低い）・全比較演算子を
    /// 網羅して固定する。
    #[test]
    fn rescale_bounds_for_column_matches_cmp_exact_oracle() {
        use crate::declarative_filter::CompareOp;

        let col_scale = 2u8;
        let candidates: Vec<i128> = (-1000..=1000).collect();
        // リテラルの方が精度が低い（`lit_scale <= col_scale`）ケースと、
        // 精度が高い（`lit_scale > col_scale`。列の格子に乗らない値を含む）
        // ケースの双方を混在させる。
        let literals: Vec<Decimal> = vec![
            d(0, 0),
            d(5, 0),
            d(-5, 0),
            d(150, 2),
            d(-150, 2),
            d(1505, 3),  // 1.505: col_scale=2 の格子に乗らない
            d(-1505, 3), // -1.505: 同上
            d(1500, 3),  // 1.500: 格子に乗る（余り 0）
        ];
        let ops = [
            CompareOp::Eq,
            CompareOp::Gt,
            CompareOp::Ge,
            CompareOp::Lt,
            CompareOp::Le,
        ];
        for literal in &literals {
            for op in ops {
                let bounds = rescale_bounds_for_column(literal, col_scale, op)
                    .expect("finite literal within precision must not overflow");
                for &v in &candidates {
                    let col_value = d(v, col_scale);
                    let expected = op.accepts(cmp_exact(&col_value, literal));
                    let actual = bound_contains_i128(bounds, v);
                    assert_eq!(
                        actual, expected,
                        "op={op:?} literal={literal:?} col_scale={col_scale} v={v}"
                    );
                }
            }
        }
    }

    #[test]
    fn rescale_bounds_for_column_overflow_is_fail_closed() {
        use crate::declarative_filter::CompareOp;
        // 列側の精度が非常に高く、リテラルの桁上げが i128 を超える場合は
        // `None`（呼び出し元は索引未対応として全走査へ縮退する）。
        let huge_literal = d(99_999_999_999_999_999_999_999_999_999_999i128, 0);
        assert_eq!(
            rescale_bounds_for_column(&huge_literal, MAX_PRECISION, CompareOp::Eq),
            None
        );
    }

    fn col(text: &str, p: u8, sc: u8) -> Result<Decimal, NumericError> {
        parse_for_column(text, p, sc)
    }

    fn ok(text: &str, p: u8, sc: u8) -> Decimal {
        col(text, p, sc).unwrap_or_else(|e| panic!("{text:?} should parse: {e:?}"))
    }

    #[test]
    fn accepts_exponent_notation() {
        // Issue #1358: 指数は小数点位置のシフト。
        assert_eq!(ok("1e2", 5, 2), d(10000, 2));
        assert_eq!(ok("1E2", 5, 2), d(10000, 2));
        assert_eq!(ok("1e+2", 5, 2), d(10000, 2));
        assert_eq!(ok("1.5e2", 5, 2), d(15000, 2));
        assert_eq!(ok("1.5E+2", 5, 2), d(15000, 2));
        assert_eq!(ok("-1.5e2", 5, 2), d(-15000, 2));
        assert_eq!(ok(".5e1", 5, 2), d(500, 2));
        assert_eq!(ok("5.e1", 5, 2), d(5000, 2));
        assert_eq!(ok("1e0003", 10, 0), d(1000, 0));
        assert_eq!(ok("1e-1", 5, 2), d(10, 2));
    }

    #[test]
    fn exponent_shift_rounds_after_shift() {
        assert_eq!(ok("123456e-4", 5, 2), d(1235, 2));
        assert_eq!(ok("5e-3", 5, 2), d(1, 2));
        assert_eq!(ok("4e-3", 5, 2), d(0, 2));
        assert_eq!(ok("-5e-3", 5, 2), d(-1, 2));
        assert_eq!(ok("-4e-3", 5, 2), d(0, 2));
        assert_eq!(ok("0e99999", 5, 2), d(0, 2));
        assert_eq!(ok("-0e5", 5, 2), d(0, 2));
        assert_eq!(ok("1e-1000", 5, 2), d(0, 2));
    }

    #[test]
    fn trailing_garbage_with_int_overflow_is_malformed() {
        // 走査を先に行うため、文法違反は桁あふれより優先して 22000 になる
        // （どちらも fail-closed の拒否）。
        assert!(matches!(
            col("99999999x", 5, 2),
            Err(NumericError::Malformed(_))
        ));
    }

    #[test]
    fn exponent_overflow_is_out_of_range() {
        assert_eq!(col("1e3", 5, 2), Err(NumericError::OutOfRange));
        assert_eq!(col("1.23456e4", 5, 2), Err(NumericError::OutOfRange));
        // 丸めの繰り上がりで 1000.00 になる。
        assert_eq!(col("9.99995e2", 5, 2), Err(NumericError::OutOfRange));
        assert_eq!(col("1e99999", 38, 0), Err(NumericError::OutOfRange));
        assert_eq!(col("1e38", 38, 0), Err(NumericError::OutOfRange));
    }

    #[test]
    fn exponent_boundaries() {
        let nines = "9".repeat(38);
        assert_eq!(
            ok("9.9999999999999999999999999999999999999e37", 38, 0),
            ok(&nines, 38, 0)
        );
        assert_eq!(ok("9.99e-1", 38, 38).scale(), 38);
        assert_eq!(ok("1e-38", 38, 38), d(1, 38));
    }

    #[test]
    fn huge_exponent_is_clamped_without_panic() {
        let long_exp = format!("1e{}", "9".repeat(1000));
        assert_eq!(col(&long_exp, 38, 0), Err(NumericError::OutOfRange));
        let long_neg = format!("1e-{}", "9".repeat(1000));
        assert_eq!(ok(&long_neg, 5, 2), d(0, 2));
        let long_zero_exp = format!("0e{}", "9".repeat(1000));
        assert_eq!(ok(&long_zero_exp, 5, 2), d(0, 2));
        let lead_zeros = format!("1e{}3", "0".repeat(1000));
        assert_eq!(ok(&lead_zeros, 10, 0), d(1000, 0));
    }

    #[test]
    fn parse_literal_exact_with_exponent() {
        assert_eq!(parse_literal_exact("1e-3"), Ok(d(1, 3)));
        assert_eq!(parse_literal_exact("1.5e3"), Ok(d(1500, 0)));
        assert_eq!(parse_literal_exact("1.50e1"), Ok(d(150, 1)));
        assert_eq!(parse_literal_exact("1e-50"), Err(NumericError::OutOfRange));
        assert_eq!(parse_literal_exact("1e40"), Err(NumericError::OutOfRange));
        assert_eq!(parse_literal_exact("1.005"), Ok(d(1005, 3)));
        assert_eq!(parse_literal_exact("7"), Ok(d(7, 0)));
        assert!(matches!(
            parse_literal_exact("1e"),
            Err(NumericError::Malformed(_))
        ));
    }

    fn u(v: u128) -> U256 {
        U256::from_u128(v)
    }

    #[test]
    fn u256_mul_wide_and_arith() {
        // (2^128 - 1)^2 = 2^256 - 2^129 + 1
        let m = U256::mul_wide(u128::MAX, u128::MAX);
        assert_eq!(
            m,
            U256 {
                hi: u128::MAX - 1,
                lo: 1
            }
        );
        assert_eq!(U256::mul_wide(3, 4), u(12));
        assert_eq!(u(u128::MAX).checked_add(u(1)), Some(U256 { hi: 1, lo: 0 }));
        assert_eq!(U256 { hi: 1, lo: 0 }.checked_sub(u(1)), Some(u(u128::MAX)));
        assert_eq!(u(1).checked_sub(u(2)), None);
        assert_eq!(
            U256 {
                hi: u128::MAX,
                lo: 0
            }
            .checked_mul_u128(2),
            None
        );
        assert_eq!(
            u(1 << 100).checked_mul_u128(1 << 100),
            Some(U256::mul_wide(1 << 100, 1 << 100))
        );
        assert_eq!(
            U256 {
                hi: u128::MAX,
                lo: u128::MAX
            }
            .checked_add(u(1)),
            None
        );
    }

    #[test]
    fn u256_divmod_matches_known_values() {
        assert_eq!(u(100).divmod_u128(7), Some((u(14), 2)));
        assert_eq!(u(5).divmod_u128(0), None);
        // 商 * 除数 + 剰余 が元の値に戻る。
        let n = U256 { hi: 1 << 72, lo: 0 };
        let (q, r) = n.divmod_u128(3).expect("nonzero divisor");
        assert_eq!(
            q.checked_mul_u128(3).and_then(|v| v.checked_add_u128(r)),
            Some(n)
        );
        // 除数が 2^127 以上でも剰余が正しい。
        let d = u128::MAX - 5;
        let big = U256::mul_wide(d, 12345).checked_add_u128(77).expect("fits");
        assert_eq!(big.divmod_u128(d), Some((u(12345), 77)));
    }

    #[test]
    fn select_div_scale_wide_matches_pg_examples() {
        // 整数 1,2,3: 分子 6、母分散の分母 9 → 20。標本の分母 6 → 20。
        assert_eq!(select_div_scale_wide(u(6), 0, 9, 0), Ok(20));
        assert_eq!(select_div_scale_wide(u(6), 0, 6, 0), Ok(20));
        // 整数 1,2,3,4: 分子 20、標本 12 → 16、母 16 → 16。
        assert_eq!(select_div_scale_wide(u(20), 0, 12, 0), Ok(16));
        assert_eq!(select_div_scale_wide(u(20), 0, 16, 0), Ok(16));
        // 既存の整数 AVG 用関数と同じ入力で一致する。
        for (sum, count) in [(10i128, 4u64), (1, 3), (123_456_789, 7), (5, 1)] {
            assert_eq!(
                select_div_scale_wide(u(sum.unsigned_abs()), 0, u128::from(count), 0),
                Ok(u32::from(pg_div_result_scale(sum, count)))
            );
        }
        // 分子 dscale 以上になる。
        assert!(select_div_scale_wide(u(2), 4, 9, 0).expect("scale") >= 4);
    }

    #[test]
    fn div_round_wide_rounds_half_away() {
        // 6 / 9 = 0.66666666666666666667（20 桁）
        assert_eq!(
            div_round_wide(u(6), 0, 9, 20),
            Ok(66_666_666_666_666_666_667)
        );
        assert_eq!(
            div_round_wide(u(6), 0, 6, 20),
            Ok(100_000_000_000_000_000_000)
        );
        // 20 / 12 = 1.6666666666666667（16 桁）
        assert_eq!(div_round_wide(u(20), 0, 12, 16), Ok(16_666_666_666_666_667));
        // ちょうど半分は切り上げ。
        assert_eq!(div_round_wide(u(1), 0, 2, 0), Ok(1));
        assert_eq!(div_round_wide(u(1), 0, 3, 0), Ok(0));
        // 不変条件違反と範囲超過。
        assert!(matches!(
            div_round_wide(u(1), 0, 0, 0),
            Err(NumericError::Malformed(_))
        ));
        assert!(matches!(
            div_round_wide(u(1), 2, 1, 1),
            Err(NumericError::Malformed(_))
        ));
        assert_eq!(
            div_round_wide(u(1), 0, 1, 39),
            Err(NumericError::OutOfRange)
        );
        assert_eq!(
            div_round_wide(U256 { hi: 1, lo: 0 }, 0, 1, 0),
            Err(NumericError::OutOfRange)
        );
    }

    #[test]
    fn isqrt_floor_boundaries() {
        assert_eq!(U256::ZERO.isqrt(), 0);
        assert_eq!(U256::from_u128(1).isqrt(), 1);
        assert_eq!(U256::from_u128(15).isqrt(), 3);
        assert_eq!(U256::from_u128(16).isqrt(), 4);
        let sq = U256::mul_wide(u128::MAX, u128::MAX);
        assert_eq!(sq.isqrt(), u128::MAX);
        assert_eq!(
            sq.checked_sub(U256::from_u128(1)).expect("sub").isqrt(),
            u128::MAX - 1
        );
        let ten38 = 10u128.pow(38);
        let n = U256::mul_wide(ten38, ten38);
        assert_eq!(n.isqrt(), ten38);
        assert_eq!(
            n.checked_sub(U256::from_u128(1)).expect("sub").isqrt(),
            ten38 - 1
        );
    }

    #[test]
    fn sqrt_round_decimal_rounds_half_up() {
        let sq = |u: i128, s: u8| {
            sqrt_round_decimal(&Decimal::from_parts(u, s).expect("decimal"))
                .expect("sqrt")
                .to_string()
        };
        assert_eq!(sq(0, 0), "0");
        assert_eq!(sq(4, 0), "2");
        // sqrt(2) = 1.41..., sqrt(3) = 1.73..., sqrt(6) = 2.449..., sqrt(7) = 2.645...
        assert_eq!(sq(2, 0), "1");
        assert_eq!(sq(3, 0), "2");
        assert_eq!(sq(6, 0), "2");
        assert_eq!(sq(7, 0), "3");
        // scale 1: sqrt(0.2) = 0.447 -> 0.4、scale 2: sqrt(2.00) -> 1.41
        assert_eq!(sq(2, 1), "0.4");
        assert_eq!(sq(200, 2), "1.41");
        assert_eq!(sq(2_500, 4), "0.5000");
        let big = 10i128.pow(38) - 1;
        assert!(sqrt_round_decimal(&Decimal::from_parts(big, 38).expect("decimal")).is_ok());
        assert!(sqrt_round_decimal(&Decimal::from_parts(-1, 0).expect("decimal")).is_err());
    }
}
