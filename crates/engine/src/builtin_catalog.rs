//! 組み込みオブジェクト（型・関数・名前空間）の固定行。regtype・regproc・regnamespace の解決と、
//! RowDescription が公告する型 OID の情報源（wire-server は単体テストでこの表との一致を固定する）。
//!
//! 値はすべて PostgreSQL 17 の実測（`scripts/pg17_compare/reg_types/` の記録）で、テナントに依らない。

/// 組み込み型の 1 行（`pg_type` の写し）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuiltinType {
    pub oid: u32,
    /// `pg_type.typname`（配列型は `_` 始まり）。
    pub typname: &'static str,
    pub typlen: i16,
    /// `format_type(oid, NULL)` の出力（配列型は `<要素>[]`）。
    pub display: &'static str,
    /// 配列型のときの要素型 OID（それ以外は 0）。
    pub elem: u32,
    /// 配列型の OID（無ければ 0）。
    pub array: u32,
    /// `typinput`・`typoutput`・`typreceive`・`typsend` の関数 OID。
    pub io_procs: [u32; 4],
}

const fn ty(
    oid: u32,
    typname: &'static str,
    typlen: i16,
    display: &'static str,
    elem: u32,
    array: u32,
    io_procs: [u32; 4],
) -> BuiltinType {
    BuiltinType {
        oid,
        typname,
        typlen,
        display,
        elem,
        array,
        io_procs,
    }
}

/// 組み込み型の表（OID 昇順）。
pub const BUILTIN_TYPES: &[BuiltinType] = &[
    ty(16, "bool", 1, "boolean", 0, 1000, [1242, 1243, 2436, 2437]),
    ty(17, "bytea", -1, "bytea", 0, 1001, [1244, 31, 2412, 2413]),
    ty(20, "int8", 8, "bigint", 0, 1016, [460, 461, 2408, 2409]),
    ty(21, "int2", 2, "smallint", 0, 1005, [38, 39, 2404, 2405]),
    ty(23, "int4", 4, "integer", 0, 1007, [42, 43, 2406, 2407]),
    ty(24, "regproc", 4, "regproc", 0, 1008, [44, 45, 2444, 2445]),
    ty(25, "text", -1, "text", 0, 1009, [46, 47, 2414, 2415]),
    ty(26, "oid", 4, "oid", 0, 1028, [1798, 1799, 2418, 2419]),
    ty(114, "json", -1, "json", 0, 199, [321, 322, 323, 324]),
    ty(199, "_json", -1, "json[]", 114, 0, [750, 751, 2400, 2401]),
    ty(700, "float4", 4, "real", 0, 1021, [200, 201, 2424, 2425]),
    ty(
        701,
        "float8",
        8,
        "double precision",
        0,
        1022,
        [214, 215, 2426, 2427],
    ),
    ty(
        1000,
        "_bool",
        -1,
        "boolean[]",
        16,
        0,
        [750, 751, 2400, 2401],
    ),
    ty(1001, "_bytea", -1, "bytea[]", 17, 0, [750, 751, 2400, 2401]),
    ty(
        1005,
        "_int2",
        -1,
        "smallint[]",
        21,
        0,
        [750, 751, 2400, 2401],
    ),
    ty(
        1007,
        "_int4",
        -1,
        "integer[]",
        23,
        0,
        [750, 751, 2400, 2401],
    ),
    ty(
        1008,
        "_regproc",
        -1,
        "regproc[]",
        24,
        0,
        [750, 751, 2400, 2401],
    ),
    ty(1009, "_text", -1, "text[]", 25, 0, [750, 751, 2400, 2401]),
    ty(
        1014,
        "_bpchar",
        -1,
        "character[]",
        1042,
        0,
        [750, 751, 2400, 2401],
    ),
    ty(
        1015,
        "_varchar",
        -1,
        "character varying[]",
        1043,
        0,
        [750, 751, 2400, 2401],
    ),
    ty(1016, "_int8", -1, "bigint[]", 20, 0, [750, 751, 2400, 2401]),
    ty(
        1021,
        "_float4",
        -1,
        "real[]",
        700,
        0,
        [750, 751, 2400, 2401],
    ),
    ty(
        1022,
        "_float8",
        -1,
        "double precision[]",
        701,
        0,
        [750, 751, 2400, 2401],
    ),
    ty(1028, "_oid", -1, "oid[]", 26, 0, [750, 751, 2400, 2401]),
    ty(
        1042,
        "bpchar",
        -1,
        "character",
        0,
        1014,
        [1044, 1045, 2430, 2431],
    ),
    ty(
        1043,
        "varchar",
        -1,
        "character varying",
        0,
        1015,
        [1046, 1047, 2432, 2433],
    ),
    ty(1082, "date", 4, "date", 0, 1182, [1084, 1085, 2468, 2469]),
    ty(
        1083,
        "time",
        8,
        "time without time zone",
        0,
        1183,
        [1143, 1144, 2470, 2471],
    ),
    ty(
        1114,
        "timestamp",
        8,
        "timestamp without time zone",
        0,
        1115,
        [1312, 1313, 2474, 2475],
    ),
    ty(
        1115,
        "_timestamp",
        -1,
        "timestamp without time zone[]",
        1114,
        0,
        [750, 751, 2400, 2401],
    ),
    ty(1182, "_date", -1, "date[]", 1082, 0, [750, 751, 2400, 2401]),
    ty(
        1183,
        "_time",
        -1,
        "time without time zone[]",
        1083,
        0,
        [750, 751, 2400, 2401],
    ),
    ty(
        1184,
        "timestamptz",
        8,
        "timestamp with time zone",
        0,
        1185,
        [1150, 1151, 2476, 2477],
    ),
    ty(
        1185,
        "_timestamptz",
        -1,
        "timestamp with time zone[]",
        1184,
        0,
        [750, 751, 2400, 2401],
    ),
    ty(
        1186,
        "interval",
        16,
        "interval",
        0,
        1187,
        [1160, 1161, 2478, 2479],
    ),
    ty(
        1187,
        "_interval",
        -1,
        "interval[]",
        1186,
        0,
        [750, 751, 2400, 2401],
    ),
    ty(
        1231,
        "_numeric",
        -1,
        "numeric[]",
        1700,
        0,
        [750, 751, 2400, 2401],
    ),
    ty(1560, "bit", -1, "bit", 0, 1561, [1564, 1565, 2456, 2457]),
    ty(1561, "_bit", -1, "bit[]", 1560, 0, [750, 751, 2400, 2401]),
    ty(
        1700,
        "numeric",
        -1,
        "numeric",
        0,
        1231,
        [1701, 1702, 2460, 2461],
    ),
    ty(
        2206,
        "regtype",
        4,
        "regtype",
        0,
        2211,
        [2220, 2221, 2454, 2455],
    ),
    ty(
        2211,
        "_regtype",
        -1,
        "regtype[]",
        2206,
        0,
        [750, 751, 2400, 2401],
    ),
    ty(
        2249,
        "record",
        -1,
        "record",
        0,
        2287,
        [2290, 2291, 2402, 2403],
    ),
    ty(
        2287,
        "_record",
        -1,
        "record[]",
        2249,
        0,
        [750, 751, 2400, 2401],
    ),
    ty(2950, "uuid", 16, "uuid", 0, 2951, [2952, 2953, 2961, 2962]),
    ty(2951, "_uuid", -1, "uuid[]", 2950, 0, [750, 751, 2400, 2401]),
    ty(
        3802,
        "jsonb",
        -1,
        "jsonb",
        0,
        3807,
        [3806, 3804, 3805, 3803],
    ),
    ty(
        3807,
        "_jsonb",
        -1,
        "jsonb[]",
        3802,
        0,
        [750, 751, 2400, 2401],
    ),
    ty(
        4089,
        "regnamespace",
        4,
        "regnamespace",
        0,
        4090,
        [4084, 4085, 4087, 4088],
    ),
    ty(
        4090,
        "_regnamespace",
        -1,
        "regnamespace[]",
        4089,
        0,
        [750, 751, 2400, 2401],
    ),
];

/// 組み込み関数の表（`oid`・`proname`。OID 昇順）。型の入出力関数だけを持つ。
pub const BUILTIN_PROCS: &[(u32, &str)] = &[
    (31, "byteaout"),
    (38, "int2in"),
    (39, "int2out"),
    (42, "int4in"),
    (43, "int4out"),
    (44, "regprocin"),
    (45, "regprocout"),
    (46, "textin"),
    (47, "textout"),
    (200, "float4in"),
    (201, "float4out"),
    (214, "float8in"),
    (215, "float8out"),
    (321, "json_in"),
    (322, "json_out"),
    (323, "json_recv"),
    (324, "json_send"),
    (460, "int8in"),
    (461, "int8out"),
    (750, "array_in"),
    (751, "array_out"),
    (1044, "bpcharin"),
    (1045, "bpcharout"),
    (1046, "varcharin"),
    (1047, "varcharout"),
    (1084, "date_in"),
    (1085, "date_out"),
    (1143, "time_in"),
    (1144, "time_out"),
    (1150, "timestamptz_in"),
    (1151, "timestamptz_out"),
    (1160, "interval_in"),
    (1161, "interval_out"),
    (1242, "boolin"),
    (1243, "boolout"),
    (1244, "byteain"),
    (1312, "timestamp_in"),
    (1313, "timestamp_out"),
    (1564, "bit_in"),
    (1565, "bit_out"),
    (1701, "numeric_in"),
    (1702, "numeric_out"),
    (1798, "oidin"),
    (1799, "oidout"),
    (2220, "regtypein"),
    (2221, "regtypeout"),
    (2290, "record_in"),
    (2291, "record_out"),
    (2400, "array_recv"),
    (2401, "array_send"),
    (2402, "record_recv"),
    (2403, "record_send"),
    (2404, "int2recv"),
    (2405, "int2send"),
    (2406, "int4recv"),
    (2407, "int4send"),
    (2408, "int8recv"),
    (2409, "int8send"),
    (2412, "bytearecv"),
    (2413, "byteasend"),
    (2414, "textrecv"),
    (2415, "textsend"),
    (2418, "oidrecv"),
    (2419, "oidsend"),
    (2424, "float4recv"),
    (2425, "float4send"),
    (2426, "float8recv"),
    (2427, "float8send"),
    (2430, "bpcharrecv"),
    (2431, "bpcharsend"),
    (2432, "varcharrecv"),
    (2433, "varcharsend"),
    (2436, "boolrecv"),
    (2437, "boolsend"),
    (2444, "regprocrecv"),
    (2445, "regprocsend"),
    (2454, "regtyperecv"),
    (2455, "regtypesend"),
    (2456, "bit_recv"),
    (2457, "bit_send"),
    (2460, "numeric_recv"),
    (2461, "numeric_send"),
    (2468, "date_recv"),
    (2469, "date_send"),
    (2470, "time_recv"),
    (2471, "time_send"),
    (2474, "timestamp_recv"),
    (2475, "timestamp_send"),
    (2476, "timestamptz_recv"),
    (2477, "timestamptz_send"),
    (2478, "interval_recv"),
    (2479, "interval_send"),
    (2952, "uuid_in"),
    (2953, "uuid_out"),
    (2961, "uuid_recv"),
    (2962, "uuid_send"),
    (3803, "jsonb_send"),
    (3804, "jsonb_out"),
    (3805, "jsonb_recv"),
    (3806, "jsonb_in"),
    (4084, "regnamespacein"),
    (4085, "regnamespaceout"),
    (4087, "regnamespacerecv"),
    (4088, "regnamespacesend"),
];

/// 組み込みの名前空間（`oid`・`nspname`）。`information_schema` は PostgreSQL 17 の実測値。
pub const BUILTIN_NAMESPACES: &[(u32, &str)] = &[
    (11, "pg_catalog"),
    (2200, "public"),
    (13283, "information_schema"),
];

/// OID から組み込み型を引く。
pub fn builtin_type_by_oid(oid: u32) -> Option<&'static BuiltinType> {
    BUILTIN_TYPES.iter().find(|t| t.oid == oid)
}

/// `typname`（`pg_type.typname`）から組み込み型を引く。
pub(crate) fn builtin_type_by_typname(name: &str) -> Option<&'static BuiltinType> {
    BUILTIN_TYPES.iter().find(|t| t.typname == name)
}

/// 組み込み関数の名前から OID を引く（同名の行が複数あるときは `None` を返さず先頭。表は入出力関数だけで
/// 名前が一意）。
pub(crate) fn builtin_proc_by_name(name: &str) -> Option<u32> {
    BUILTIN_PROCS.iter().find(|p| p.1 == name).map(|p| p.0)
}

/// 組み込み関数の OID から名前を引く。
pub(crate) fn builtin_proc_by_oid(oid: u32) -> Option<&'static str> {
    BUILTIN_PROCS.iter().find(|p| p.0 == oid).map(|p| p.1)
}

/// 組み込み名前空間の名前から OID を引く。
pub(crate) fn builtin_namespace_by_name(name: &str) -> Option<u32> {
    BUILTIN_NAMESPACES.iter().find(|n| n.1 == name).map(|n| n.0)
}

/// 組み込み名前空間の OID から名前を引く。
pub(crate) fn builtin_namespace_by_oid(oid: u32) -> Option<&'static str> {
    BUILTIN_NAMESPACES.iter().find(|n| n.0 == oid).map(|n| n.1)
}

/// 識別子の出力で引用する PostgreSQL 17 のキーワード（非予約以外の全語。バイト順）。
/// 取得元は `postgres:17.11` の `SELECT word FROM pg_get_keywords() WHERE catcode <> 'U' ORDER BY word COLLATE "C"`。
#[rustfmt::skip]
const PG_QUOTED_KEYWORDS: &[&str] = &[
    "all", "analyse", "analyze", "and", "any", "array", "as", "asc", "asymmetric", "authorization",
    "between", "bigint", "binary", "bit", "boolean", "both", "case", "cast", "char", "character",
    "check", "coalesce", "collate", "collation", "column", "concurrently", "constraint", "create",
    "cross", "current_catalog", "current_date", "current_role", "current_schema", "current_time",
    "current_timestamp", "current_user", "dec", "decimal", "default", "deferrable", "desc",
    "distinct", "do", "else", "end", "except", "exists", "extract", "false", "fetch", "float",
    "for", "foreign", "freeze", "from", "full", "grant", "greatest", "group", "grouping", "having",
    "ilike", "in", "initially", "inner", "inout", "int", "integer", "intersect", "interval", "into",
    "is", "isnull", "join", "json", "json_array", "json_arrayagg", "json_exists", "json_object",
    "json_objectagg", "json_query", "json_scalar", "json_serialize", "json_table", "json_value",
    "lateral", "leading", "least", "left", "like", "limit", "localtime", "localtimestamp",
    "merge_action", "national", "natural", "nchar", "none", "normalize", "not", "notnull", "null",
    "nullif", "numeric", "offset", "on", "only", "or", "order", "out", "outer", "overlaps",
    "overlay", "placing", "position", "precision", "primary", "real", "references", "returning",
    "right", "row", "select", "session_user", "setof", "similar", "smallint", "some", "substring",
    "symmetric", "system_user", "table", "tablesample", "then", "time", "timestamp", "to",
    "trailing", "treat", "trim", "true", "union", "unique", "user", "using", "values", "varchar",
    "variadic", "verbose", "when", "where", "window", "with", "xmlattributes", "xmlconcat",
    "xmlelement", "xmlexists", "xmlforest", "xmlnamespaces", "xmlparse", "xmlpi", "xmlroot",
    "xmlserialize", "xmltable",
];

/// `name` が出力時に引用の要るキーワードか（小文字の完全一致）。
pub(crate) fn is_pg_quoted_keyword(name: &str) -> bool {
    PG_QUOTED_KEYWORDS.binary_search(&name).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoted_keyword_table_is_sorted_and_complete() {
        assert_eq!(PG_QUOTED_KEYWORDS.len(), 164);
        // 試験で名前の位置に置く語の一覧は、この一覧の全部を含む。
        let words = crate::test_util::sql_words::SQL_WORDS;
        assert!(PG_QUOTED_KEYWORDS.iter().all(|w| words.contains(w)));
        for w in words {
            let quotable = crate::sql::lexer::tokenize(&format!("\"{w}\"")).is_ok();
            let listed = crate::test_util::sql_words::quotable_words().any(|q| q == *w);
            assert_eq!(quotable, listed, "{w}");
        }
        assert!(PG_QUOTED_KEYWORDS.windows(2).all(|w| w.first() < w.last()));
        for w in ["from", "user", "values"] {
            assert!(is_pg_quoted_keyword(w), "{w}");
        }
        for w in ["app", "schema", "_x1"] {
            assert!(!is_pg_quoted_keyword(w), "{w}");
        }
    }

    #[test]
    fn oids_are_unique_sorted_and_below_user_range() {
        let mut prev = 0;
        for t in BUILTIN_TYPES {
            assert!(t.oid > prev, "type oid order {}", t.oid);
            assert!(t.oid < 16384);
            prev = t.oid;
        }
        let mut prev = 0;
        for p in BUILTIN_PROCS {
            assert!(p.0 > prev);
            prev = p.0;
        }
        for n in BUILTIN_NAMESPACES {
            assert!(n.0 < 16384);
        }
    }

    #[test]
    fn array_types_cross_reference() {
        for t in BUILTIN_TYPES {
            if t.array != 0 {
                let a = builtin_type_by_oid(t.array).expect("array type row");
                assert_eq!(a.elem, t.oid);
                assert_eq!(a.display, format!("{}[]", t.display));
            }
            if t.elem != 0 {
                let e = builtin_type_by_oid(t.elem).expect("element type row");
                assert_eq!(e.array, t.oid);
            }
        }
    }

    #[test]
    fn io_procs_exist_in_proc_table() {
        for t in BUILTIN_TYPES {
            for p in t.io_procs {
                assert!(builtin_proc_by_oid(p).is_some(), "{} proc {p}", t.typname);
            }
        }
    }

    #[test]
    fn proc_names_are_unique() {
        for (i, p) in BUILTIN_PROCS.iter().enumerate() {
            assert!(BUILTIN_PROCS[i + 1..].iter().all(|q| q.1 != p.1));
        }
    }
}
