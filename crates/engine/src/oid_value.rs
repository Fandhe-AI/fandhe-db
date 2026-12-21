//! `oid` 型（符号なし 32 ビット整数）の text 入出力と整数との変換（Issue #4385）。
//!
//! 値だけの型で、OID 台帳・カタログ・他テナントの状態は読まない。text 入力は PostgreSQL 17 の
//! `oidin`（`strtoul` の基数自動判定）に合わせる: 前後の空白・符号・`0x`／先頭 `0`（8 進）を許し、
//! `-2147483648..=-1` は 2^32 で巻き戻して受理する。入力は `get`／イテレータと checked 演算だけで読む。

/// OID 別名型の種別（Issue #4386。`regclass` 等は後続で足す）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RegKind {
    /// `regtype`（型 OID 2206）。
    Type,
    /// `regproc`（型 OID 24）。
    Proc,
    /// `regnamespace`（型 OID 4089）。
    Namespace,
}

impl RegKind {
    /// 型名（`pg_type.typname`）。
    pub const fn type_name(self) -> &'static str {
        match self {
            RegKind::Type => "regtype",
            RegKind::Proc => "regproc",
            RegKind::Namespace => "regnamespace",
        }
    }

    /// この型自身の型 OID（RowDescription が公告する値）。
    pub const fn type_oid(self) -> u32 {
        match self {
            RegKind::Type => 2206,
            RegKind::Proc => 24,
            RegKind::Namespace => 4089,
        }
    }
}

/// text 入力の失敗種別（呼び出し元が `22P02`／`22003` へ写す）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OidTextError {
    /// 構文不正（`22P02`）。
    Syntax,
    /// 範囲外（`22003`）。
    Range,
}

/// `isspace`（C ロケール）相当の空白。
const fn is_c_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

/// `strtoul` 基数 0 の本体。符号つきの大きさを `u64` で返し、溢れは `Range`。
fn strtoul_base0(s: &str) -> Result<(bool, u64), OidTextError> {
    let bytes = s.as_bytes();
    let start = bytes
        .iter()
        .position(|b| !is_c_space(*b))
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|b| !is_c_space(*b))
        .map_or(start, |i| i + 1);
    let mut body = bytes.get(start..end).unwrap_or_default();
    let mut negative = false;
    match body.first() {
        Some(b'+') => body = body.get(1..).unwrap_or_default(),
        Some(b'-') => {
            negative = true;
            body = body.get(1..).unwrap_or_default();
        }
        _ => {}
    }
    let (radix, digits): (u32, &[u8]) = match body {
        [b'0', b'x' | b'X', rest @ ..] if rest.first().is_some_and(u8::is_ascii_hexdigit) => {
            (16, rest)
        }
        [b'0', rest @ ..] if !rest.is_empty() => (8, rest),
        _ => (10, body),
    };
    if digits.is_empty() {
        // 空・`+`／`-` のみ・`0x` だけ（`0` の後ろに `x` が残る）は構文不正。
        return if body == b"0" {
            Ok((negative, 0))
        } else {
            Err(OidTextError::Syntax)
        };
    }
    let mut acc: u64 = 0;
    let mut overflow = false;
    for b in digits {
        let d = char::from(*b).to_digit(radix).ok_or(OidTextError::Syntax)?;
        match acc
            .checked_mul(u64::from(radix))
            .and_then(|v| v.checked_add(u64::from(d)))
        {
            Some(v) => acc = v,
            None => overflow = true,
        }
    }
    if overflow {
        return Err(OidTextError::Range);
    }
    Ok((negative, acc))
}

/// text から `oid` を読む（`'123'::oid`・`CAST(.. AS oid)`）。
pub fn parse_oid_text(s: &str) -> Result<u32, OidTextError> {
    let (negative, acc) = strtoul_base0(s)?;
    if !negative {
        return u32::try_from(acc).map_err(|_| OidTextError::Range);
    }
    // 負の入力は int32 の範囲（大きさ 2^31 以下）だけ受理し、2^32 で巻き戻す。
    if acc <= i32::MIN.unsigned_abs() as u64 {
        return Ok((acc as u32).wrapping_neg());
    }
    Err(OidTextError::Range)
}

/// text 出力（10 進・符号なし）。
pub fn format_oid(v: u32) -> String {
    v.to_string()
}

/// `int4 → oid`（ビット列を保つ。負値は 2^32 で巻き戻る）。
pub fn oid_from_int4(v: i32) -> u32 {
    v as u32
}

/// `int8 → oid`。`0..=u32::MAX` の外は `None`（`22003`）。
pub fn oid_from_int8(v: i64) -> Option<u32> {
    u32::try_from(v).ok()
}

/// `oid → int4`（ビット列を保つ）。
pub fn oid_to_int4(v: u32) -> i32 {
    v as i32
}

/// `oid → int8`（ゼロ拡張）。
pub fn oid_to_int8(v: u32) -> i64 {
    i64::from(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_pg17_inputs() {
        let ok = [
            ("123", 123),
            ("  12  ", 12),
            ("+5", 5),
            ("0x10", 16),
            ("0X1f", 31),
            ("010", 8),
            ("0", 0),
            ("-0", 0),
            ("0xFFFFFFFF", 4_294_967_295),
            ("4294967295", 4_294_967_295),
            ("-1", 4_294_967_295),
            ("-0x1", 4_294_967_295),
            ("-2147483648", 2_147_483_648),
            ("-2147483647", 2_147_483_649),
        ];
        for (s, v) in ok {
            assert_eq!(parse_oid_text(s), Ok(v), "{s:?}");
        }
    }

    #[test]
    fn rejects_syntax_errors() {
        for s in [
            "abc", "", " ", "1.5", "1 2", "0x", "08", "٣", "-", "+", "- 1",
        ] {
            assert_eq!(parse_oid_text(s), Err(OidTextError::Syntax), "{s:?}");
        }
    }

    #[test]
    fn rejects_out_of_range() {
        for s in [
            "4294967296",
            "0x100000000",
            "-2147483649",
            "99999999999999999999999",
        ] {
            assert_eq!(parse_oid_text(s), Err(OidTextError::Range), "{s:?}");
        }
    }

    #[test]
    fn integer_conversions() {
        assert_eq!(oid_from_int4(-1), u32::MAX);
        assert_eq!(oid_to_int4(u32::MAX), -1);
        assert_eq!(oid_from_int8(-1), None);
        assert_eq!(oid_from_int8(4_294_967_296), None);
        assert_eq!(oid_from_int8(4_294_967_295), Some(u32::MAX));
        assert_eq!(oid_to_int8(u32::MAX), 4_294_967_295);
        assert_eq!(format_oid(0), "0");
    }
}
