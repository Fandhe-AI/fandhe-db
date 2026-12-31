//! 名前や別名の位置に置いて確かめる、SQL の語の一覧（試験用）。
//!
//! engine と wire-server の権限・名前解決の試験が `#[path]` で取り込んで共有する。語を足すと、使っているすべての試験に入る。

/// PostgreSQL 17 が識別子の出力で引用するキーワードの全部（`builtin_catalog.rs` の一覧。含むことは同ファイルの単体テストが
/// 確かめる）と、本実装の構文解析が見る語・普通の名前。昇順。
#[rustfmt::skip]
pub(crate) const SQL_WORDS: &[&str] = &[
    "all", "alter", "analyse", "analyze", "and", "any", "array", "as", "asc", "asymmetric",
    "authorization", "begin", "between", "bigint", "binary", "bit", "boolean", "both", "by", "case",
    "cast", "char", "character", "check", "coalesce", "collate", "collation", "column",
    "concurrently", "conflict", "constraint", "copy", "create", "cross", "current_catalog",
    "current_date", "current_role", "current_schema", "current_time", "current_timestamp",
    "current_user", "cursor", "dec", "decimal", "declare", "default", "deferrable", "delete",
    "desc", "distinct", "do", "drop", "else", "end", "except", "exists", "explain", "extract",
    "false", "fetch", "filter", "first", "float", "for", "foreign", "freeze", "from", "full",
    "generate_series", "grant", "greatest", "group", "grouping", "having", "if", "ilike", "in",
    "index", "initially", "inner", "inout", "insert", "int", "integer", "intersect", "interval",
    "into", "is", "isnull", "join", "json", "json_array", "json_arrayagg", "json_exists",
    "json_object", "json_objectagg", "json_query", "json_scalar", "json_serialize", "json_table",
    "json_value", "last", "lateral", "leading", "least", "left", "like", "limit", "localtime",
    "localtimestamp", "lock", "materialized", "merge", "merge_action", "national", "natural",
    "nchar", "none", "normalize", "not", "nothing", "notnull", "null", "nullif", "nulls", "numeric",
    "offset", "on", "only", "or", "order", "out", "outer", "over", "overlaps", "overlay",
    "partition", "placing", "plain", "position", "precision", "primary", "public", "range", "real",
    "recursive", "references", "refresh", "returning", "revoke", "right", "row", "rows", "select",
    "sequence", "session_user", "set", "setof", "similar", "smallint", "some", "substring",
    "symmetric", "system_user", "table", "tablesample", "then", "time", "timestamp", "to",
    "trailing", "treat", "trim", "true", "truncate", "union", "unique", "unnest", "update", "user",
    "using", "values", "varchar", "variadic", "verbose", "view", "when", "where", "window", "with",
    "xmlattributes", "xmlconcat", "xmlelement", "xmlexists", "xmlforest", "xmlnamespaces",
    "xmlparse", "xmlpi", "xmlroot", "xmlserialize", "xmltable",
];

/// [`SQL_WORDS`] のうち、本実装の字句解析が引用しても名前として受け付けない語（`"select"` など。`42601`）。
const NOT_QUOTABLE: &[&str] = &["and", "by", "from", "limit", "order", "select", "where"];

/// 引用すれば名前として書ける語の全部。
pub(crate) fn quotable_words() -> impl Iterator<Item = &'static str> {
    let quotable = |w: &&str| !NOT_QUOTABLE.contains(w);
    SQL_WORDS.iter().copied().filter(quotable)
}
