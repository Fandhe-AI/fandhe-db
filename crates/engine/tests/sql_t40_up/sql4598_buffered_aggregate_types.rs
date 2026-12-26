//! 評価済みの行を集計・述語へ渡す経路の型対応の結合テスト（SQL-62 (3)・RLS-10、Issue #4598）。
//!
//! 期待値を直接書く。派生表・JOIN・`LIMIT` 付き本文は `MATERIALIZED` の有無で経路が同じため、
//! 有無の比較だけでは誤りを検出できない。

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::recovery::required_op_id::OperationId;
use engine::row_codec::Value;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::{Cell, ColumnMeta, QueryResult};
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db::{unique_db_path, CleanupGuard};

fn new_core() -> (EngineCore, CleanupGuard) {
    let path = unique_db_path("sql4598");
    let storage = Storage::open(&path).expect("open storage");
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        CleanupGuard(path),
    )
}

fn run(core: &EngineCore, tenant: &str, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    let ctx = PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant");
    let mut session = SessionState::default();
    session.allow_ddl();
    core.execute_sql_in_session(&ctx, &mut session, sql)
}

fn ok(core: &EngineCore, tenant: &str, sql: &str) {
    run(core, tenant, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn query(core: &EngineCore, tenant: &str, sql: &str) -> Result<QueryResult, SqlSurfaceError> {
    match run(core, tenant, sql)? {
        SqlOutcome::Query(result) => Ok(result),
        other => panic!("expected Query outcome for {sql}, got {other:?}"),
    }
}

fn cells(core: &EngineCore, tenant: &str, sql: &str) -> Vec<Vec<Cell>> {
    query(core, tenant, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
        .rows
        .into_iter()
        .map(|r| r.cells)
        .collect()
}

/// 行の集合を順序に依らない文字列にする。失敗は SQLSTATE。`XX000` はここで必ず失敗にする。
fn outcome(core: &EngineCore, tenant: &str, sql: &str) -> String {
    match query(core, tenant, sql) {
        Ok(r) => {
            let mut rows: Vec<String> = r.rows.iter().map(|r| format!("{:?}", r.cells)).collect();
            rows.sort();
            rows.join(";")
        }
        Err(e) => {
            assert_ne!(e.wire_code(), "XX000", "{sql}: {e:?}");
            e.wire_code().to_string()
        }
    }
}

/// 列型の分類。型が増えたときに本テストの型の表への追加をコンパイルで促す。
fn kind(ty: &ColumnType) -> &'static str {
    match ty {
        ColumnType::Text => "text",
        ColumnType::Varchar(_) => "varchar",
        ColumnType::Bpchar(_) => "bpchar",
        ColumnType::Vector(_) => "vector",
        ColumnType::HalfVec(_) => "halfvec",
        ColumnType::Int8Vec(_) => "int8vec",
        ColumnType::SparseVec(_) => "sparsevec",
        ColumnType::SmallInt => "smallint",
        ColumnType::Integer => "integer",
        ColumnType::BigInt => "bigint",
        ColumnType::Real => "real",
        ColumnType::Double => "double",
        ColumnType::Boolean => "boolean",
        ColumnType::Date => "date",
        ColumnType::Timestamp => "timestamp",
        ColumnType::Time => "time",
        ColumnType::TimestampTz => "timestamptz",
        ColumnType::Interval => "interval",
        ColumnType::Bit(_) => "bit",
        // 表の列にできない型（`CREATE TABLE` が拒否する）。
        ColumnType::Oid => "oid",
        ColumnType::Reg(_) => "reg",
        ColumnType::Array(_) => "array",
        ColumnType::Bytea => "bytea",
        ColumnType::Json => "json",
        ColumnType::Jsonb => "jsonb",
        ColumnType::Enum(_) => "enum",
        ColumnType::Numeric { .. } => "numeric",
        ColumnType::Uuid => "uuid",
    }
}

/// 型の表: 列型の SQL 名と 2 つの非 NULL 値。
const TYPES: [(&str, &str, &str); 26] = [
    ("TEXT", "'b'", "'a'"),
    ("VARCHAR(10)", "'b'", "'a'"),
    ("CHAR(3)", "'b'", "'a'"),
    ("SMALLINT", "2", "1"),
    ("INTEGER", "2", "1"),
    ("BIGINT", "2", "1"),
    ("REAL", "2.5", "1.5"),
    ("DOUBLE PRECISION", "2.5", "1.5"),
    ("BOOLEAN", "true", "false"),
    ("DATE", "'2024-01-02'", "'2024-01-01'"),
    (
        "TIMESTAMP",
        "'2024-01-02 00:00:00'",
        "'2024-01-01 00:00:00'",
    ),
    ("TIME", "'02:00:00'", "'01:00:00'"),
    (
        "TIMESTAMPTZ",
        "'2024-01-02 00:00:00+00'",
        "'2024-01-01 00:00:00+00'",
    ),
    ("INTERVAL", "INTERVAL '2 days'", "INTERVAL '1 day'"),
    ("BYTEA", "'\\x02'", "'\\x01'"),
    ("JSON", "'2'", "'1'"),
    ("JSONB", "'2'", "'1'"),
    ("mood", "'ok'", "'sad'"),
    ("NUMERIC(10,2)", "2.50", "1.25"),
    (
        "UUID",
        "'00000000-0000-0000-0000-000000000002'",
        "'00000000-0000-0000-0000-000000000001'",
    ),
    ("INTEGER[]", "'{2}'", "'{1}'"),
    ("BIT(4)", "'1010'", "'0101'"),
    ("VECTOR(2)", "'[2,0]'", "'[1,0]'"),
    ("HALFVEC(2)", "'[2,0]'", "'[1,0]'"),
    ("INT8VEC(2)", "'[2,0]'", "'[1,0]'"),
    ("SPARSEVEC(3)", "'{1:2}/3'", "'{1:1}/3'"),
];

/// `t` は同じ `k` の 3 行（値 2 つと NULL）。`u` は結合が 1:1 になる相手、`z` は一致しない相手。
fn seed_type(core: &EngineCore, ty: &str, a: &str, b: &str) {
    ok(core, "alice", "CREATE TYPE mood AS ENUM ('sad', 'ok')");
    ok(core, "alice", &format!("CREATE TABLE t (k TEXT, v {ty})"));
    ok(core, "alice", "CREATE TABLE u (k TEXT)");
    ok(core, "alice", "CREATE TABLE z (k TEXT)");
    for v in [a, b, "NULL"] {
        ok(
            core,
            "alice",
            &format!("INSERT INTO t (k, v) VALUES ('a', {v})"),
        );
    }
    ok(core, "alice", "INSERT INTO u (k) VALUES ('a')");
    ok(core, "alice", "INSERT INTO z (k) VALUES ('z')");
}

/// 集計 `f`（`group` は `GROUP BY`）を、単一表と各経路の形で書いた文。先頭 3 つは単一表。
fn forms(f: &str) -> [(&'static str, String); 9] {
    let q = |col: &str, from: &str, with: &str| {
        if f == "group" {
            format!("{with}SELECT {col}, count(*) FROM {from} GROUP BY {col}")
        } else {
            format!("{with}SELECT {f}({col}) FROM {from}")
        }
    };
    let cte = "WITH x AS (SELECT k, v FROM t) ";
    let mat = "WITH x AS MATERIALIZED (SELECT k, v FROM t) ";
    [
        ("direct", q("v", "t", "")),
        ("inline", q("v", "x", cte)),
        ("materialized", q("v", "x", mat)),
        ("derived", q("v", "(SELECT k, v FROM t LIMIT 100) AS d", "")),
        (
            "twice",
            q(
                "x.v",
                "x JOIN y ON x.k = y.k",
                "WITH x AS MATERIALIZED (SELECT k, v FROM t), y AS (SELECT k FROM x LIMIT 1) ",
            ),
        ),
        (
            "chain",
            q(
                "v",
                "b",
                "WITH a AS MATERIALIZED (SELECT k, v FROM t), \
                 b AS MATERIALIZED (SELECT v FROM a) ",
            ),
        ),
        ("cte join", q("x.v", "x JOIN u ON x.k = u.k", mat)),
        ("table join", q("t.v", "t JOIN u ON t.k = u.k", "")),
        ("left join", q("t.v", "z LEFT JOIN t ON z.k = t.k", "")),
    ]
}

/// 単一表の直接の結果 `direct` と違う結果になる、経路ごとの既存の制限。それ以外は `direct` と同じ。
fn expected(form: &str, kind: &str, f: &str, direct: &str) -> String {
    let joined = matches!(form, "twice" | "cte join" | "table join");
    let fixed = match (form, kind, f) {
        ("derived", "array" | "vector", _) => Some("42703"),
        (_, "vector", "count") if joined || form == "left join" => Some("42601"),
        (_, "vector", "sum" | "avg") if joined || form == "left join" => Some("42883"),
        (_, "bpchar" | "real" | "double" | "time" | "timestamptz" | "numeric", "group")
            if joined || form == "left join" =>
        {
            Some("22000")
        }
        (_, "bytea", "group") if joined => {
            Some("[Bytes([1]), Integer(1)];[Bytes([2]), Integer(1)];[Null, Integer(1)]")
        }
        (_, "bytea", "group") if form == "left join" => Some("[Null, Integer(1)]"),
        _ => None,
    };
    if let Some(v) = fixed {
        return v.to_string();
    }
    // LEFT JOIN は右辺がすべて NULL 補完になる。
    if form == "left join" && direct.len() > 5 {
        return match f {
            "count" => "[Integer(0)]",
            "group" => "[Null, Integer(1)]",
            _ => "[Null]",
        }
        .to_string();
    }
    direct.to_string()
}

/// 全列型 × 集計・`GROUP BY` × 経路。`MATERIALIZED` の有無で単一表の結果が変わらず、
/// どの経路も `XX000` を返さない。
#[test]
fn every_column_type_aggregates_on_every_path() {
    let mut kinds = std::collections::BTreeSet::new();
    for (ty, a, b) in TYPES {
        let (core, _g) = new_core();
        seed_type(&core, ty, a, b);
        let meta = query(&core, "alice", "SELECT v FROM t LIMIT 1").expect("select");
        let name = match meta.columns.first() {
            Some(ColumnMeta::Scalar { ty, .. }) => kind(ty),
            other => panic!("{ty}: unexpected column meta {other:?}"),
        };
        kinds.insert(name);
        for f in ["count", "min", "max", "sum", "avg", "group"] {
            let forms = forms(f);
            let direct = outcome(&core, "alice", &forms[0].1);
            for (form, sql) in forms.iter().skip(1) {
                assert_eq!(
                    outcome(&core, "alice", sql),
                    expected(form, name, f, &direct),
                    "{ty} {form}: {sql}"
                );
            }
        }
    }
    assert_eq!(kinds.len(), TYPES.len(), "{kinds:?}");
}

/// 再現文。`MATERIALIZED` の有無によらず `k | 1 day`。
#[test]
fn interval_group_max_matches_with_and_without_materialized() {
    let (core, _g) = new_core();
    ok(&core, "alice", "CREATE TABLE t (k TEXT, v INTERVAL)");
    ok(
        &core,
        "alice",
        "INSERT INTO t (k, v) VALUES ('k', INTERVAL '1 day')",
    );
    let one_day = Cell::Interval(engine::datetime::Interval {
        months: 0,
        days: 1,
        micros: 0,
    });
    for hint in ["", "MATERIALIZED "] {
        let sql =
            format!("WITH x AS {hint}(SELECT k, v FROM t) SELECT k, max(v) FROM x GROUP BY k");
        assert_eq!(
            cells(&core, "alice", &sql),
            vec![vec![Cell::Text("k".to_string()), one_day.clone()]],
            "{sql}"
        );
    }
}

/// 評価済みの行に対する述語・`FILTER`・`DISTINCT`・`GROUP BY`。
#[test]
fn predicates_and_distinct_over_buffered_rows() {
    for (ty, hi, lo) in [
        ("TIME", "'02:00:00'", "'01:00:00'"),
        (
            "TIMESTAMPTZ",
            "'2024-01-02 00:00:00+00'",
            "'2024-01-01 00:00:00+00'",
        ),
        ("INTERVAL", "INTERVAL '2 days'", "INTERVAL '1 day'"),
        ("JSONB", "'2'", "'1'"),
    ] {
        let (core, _g) = new_core();
        seed_type(&core, ty, hi, lo);
        // 述語の右辺は型付きリテラルではなく文字列で書く。
        let (hi, lo) = (
            hi.trim_start_matches("INTERVAL "),
            lo.trim_start_matches("INTERVAL "),
        );
        let from = "(SELECT k, v FROM t LIMIT 100) AS d";
        let count = |where_clause: &str| {
            outcome(
                &core,
                "alice",
                &format!("SELECT count(*) FROM {from} WHERE {where_clause}"),
            )
        };
        let direct = |where_clause: &str| {
            outcome(
                &core,
                "alice",
                &format!("SELECT count(*) FROM t WHERE {where_clause}"),
            )
        };
        assert_eq!(count("v IS NOT NULL"), "[Integer(2)]", "{ty}");
        assert_eq!(count(&format!("v = {lo}")), "[Integer(1)]", "{ty}");
        for w in [
            format!("v >= {lo}"),
            format!("v IN ({lo}, {hi})"),
            format!("v = {hi}"),
        ] {
            assert_eq!(count(&w), direct(&w), "{ty}: {w}");
        }
        for sql in [
            "SELECT count(DISTINCT v) FROM {from}",
            "SELECT count(*) FILTER (WHERE v IS NOT NULL) FROM {from}",
            "SELECT DISTINCT v FROM {from} ORDER BY v",
            "SELECT k, count(*) FROM {from} GROUP BY k",
        ] {
            let buffered = outcome(&core, "alice", &sql.replace("{from}", from));
            let direct = outcome(&core, "alice", &sql.replace("{from}", "t"));
            assert_eq!(buffered, direct, "{ty}: {sql}");
        }
    }
}

/// `1 month` と `30 days` は同じ値。
#[test]
fn equal_intervals_are_one_distinct_value() {
    let (core, _g) = new_core();
    seed_type(
        &core,
        "INTERVAL",
        "INTERVAL '1 month'",
        "INTERVAL '30 days'",
    );
    let from = "(SELECT v FROM t LIMIT 100) AS d";
    assert_eq!(
        outcome(
            &core,
            "alice",
            &format!("SELECT count(DISTINCT v) FROM {from}")
        ),
        "[Integer(1)]"
    );
    assert_eq!(
        outcome(
            &core,
            "alice",
            &format!("SELECT count(*) FROM {from} WHERE v = '30 days'")
        ),
        "[Integer(2)]"
    );
    assert_eq!(
        outcome(
            &core,
            "alice",
            "SELECT max(v) FROM (SELECT v FROM t LIMIT 10) AS d WHERE v IS NULL"
        ),
        "[Null]"
    );
}

/// 型が `BIGINT` でセルが符号なし整数の列（ランキング窓・窓の件数）を JOIN で集計する。
#[test]
fn join_aggregate_over_window_columns() {
    let (core, _g) = new_core();
    seed_type(&core, "INTEGER", "2", "1");
    let signed = |v: i64| Cell::SignedInteger(v);
    // 3 行の順位は 1〜3、窓の件数は全行 3。(min, max, sum, count)
    for (func, order, min, max, sum) in [
        ("row_number()", "ORDER BY v", 1, 3, 6),
        ("rank()", "ORDER BY v", 1, 3, 6),
        ("dense_rank()", "ORDER BY v", 1, 3, 6),
        ("count(*)", "", 3, 3, 9),
    ] {
        let sql = format!(
            "WITH x AS MATERIALIZED (SELECT k, {func} OVER ({order}) AS n FROM t) \
             SELECT min(x.n), max(x.n), sum(x.n), count(x.n) FROM x JOIN u ON x.k = u.k"
        );
        assert_eq!(
            cells(&core, "alice", &sql),
            vec![vec![
                signed(min),
                signed(max),
                numeric(sum, 0),
                Cell::Integer(3)
            ]],
            "{sql}"
        );
    }
}

/// `avg` の結果（scale が値ごとに違う）を述語・`FILTER`・出力名の `HAVING`・窓で使う。
#[test]
fn mixed_scale_numeric_predicates_and_windows() {
    let (core, _g) = new_core();
    ok(&core, "alice", "CREATE TABLE t (k TEXT, v INTEGER)");
    ok(
        &core,
        "alice",
        "INSERT INTO t (k, v) VALUES ('a', 1), ('a', 2), ('c', 1), ('d', 2)",
    );
    let with = "WITH x AS MATERIALIZED (SELECT k, avg(v) AS a FROM t GROUP BY k) ";
    for (main, want) in [
        (
            "SELECT k FROM x WHERE a > 1.4",
            "[Text(\"a\")];[Text(\"d\")]",
        ),
        ("SELECT k FROM x WHERE a = 1", "[Text(\"c\")]"),
        (
            "SELECT k FROM x WHERE a IN (1, 2)",
            "[Text(\"c\")];[Text(\"d\")]",
        ),
        (
            "SELECT count(*) FILTER (WHERE a > 1) FROM x",
            "[Integer(2)]",
        ),
        (
            "SELECT k, count(*) AS n FROM x GROUP BY k HAVING n > 0",
            "[Text(\"a\"), Integer(1)];[Text(\"c\"), Integer(1)];[Text(\"d\"), Integer(1)]",
        ),
    ] {
        assert_eq!(
            outcome(&core, "alice", &format!("{with}{main}")),
            want,
            "{main}"
        );
    }
    let window = |main: &str| -> Vec<Cell> {
        cells(&core, "alice", &format!("{with}{main}"))
            .into_iter()
            .flatten()
            .collect()
    };
    assert_eq!(
        window("SELECT sum(a) OVER (ORDER BY k) FROM x"),
        vec![
            numeric(15 * 10i128.pow(15), 16),
            numeric(25 * 10i128.pow(19), 20),
            numeric(45 * 10i128.pow(19), 20),
        ]
    );
    assert_eq!(
        window("SELECT min(a) OVER () FROM x"),
        vec![numeric(10i128.pow(20), 20); 3]
    );
}

fn numeric(unscaled: i128, scale: u8) -> Cell {
    Cell::Numeric(engine::numeric::Decimal::from_parts(unscaled, scale).expect("decimal"))
}

const UNMAPPABLE: [(&str, &str); 3] = [
    ("HALFVEC(2)", "'[1,0]'"),
    ("INT8VEC(2)", "'[1,0]'"),
    ("SPARSEVEC(3)", "'{1:1}/3'"),
];

// intentional: docs/design/cte.md
/// 写せない型を評価する文は、行の有無によらず Describe も Execute も `0A000`。
#[test]
fn unmappable_types_are_rejected_before_execution() {
    for (ty, value) in UNMAPPABLE {
        let (core, _g) = new_core();
        ok(&core, "alice", &format!("CREATE TABLE t (k TEXT, v {ty})"));
        let from = "(SELECT k, v FROM t LIMIT 100) AS d";
        let statements = [
            format!("SELECT count(*) FROM {from} WHERE v IS NOT NULL"),
            format!("SELECT k FROM {from} WHERE v IS NOT NULL"),
        ];
        for round in ["empty", "with rows"] {
            if round == "with rows" {
                ok(
                    &core,
                    "alice",
                    &format!("INSERT INTO t (k, v) VALUES ('a', {value})"),
                );
            }
            for sql in &statements {
                assert_eq!(outcome(&core, "alice", sql), "0A000", "{ty} {round}: {sql}");
                let prepared = core.parse_sql_prepared(sql).expect("parse");
                let err = core
                    .describe_prepared_in_session(&SessionState::default(), &prepared)
                    .expect_err("describe must reject");
                assert_eq!(err.wire_code(), "0A000", "{ty} {round}: {sql}");
            }
        }
        // 列を運ぶだけの射影は評価しない。
        assert_eq!(
            query(
                &core,
                "alice",
                &format!("SELECT v FROM {from} WHERE k = 'a'")
            )
            .unwrap_or_else(|e| panic!("{ty}: {e:?}"))
            .rows
            .len(),
            1,
            "{ty}"
        );
        // `MATERIALIZED` の CTE はインライン展開になり、指定の無い形と同じ結果。
        for main in [
            "SELECT count(*) FROM x WHERE v IS NOT NULL",
            "SELECT k FROM x WHERE v IS NOT NULL",
        ] {
            let run = |hint: &str| {
                outcome(
                    &core,
                    "alice",
                    &format!("WITH x AS {hint}(SELECT k, v FROM t) {main}"),
                )
            };
            assert_eq!(run("MATERIALIZED "), run(""), "{ty}: {main}");
        }
    }
}

fn tenant_ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

/// 3 テナントの `INTERVAL` の行。各テナントは public 1 行と、極値を持つ private 1 行を持つ。
fn seed_tenants() -> (EngineCore, CleanupGuard) {
    let path = unique_db_path("sql4598-tenants");
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            "t",
            vec![
                ColumnDef::new("k", ColumnType::Text, false),
                ColumnDef::new("v", ColumnType::Interval, true),
            ],
        ))
        .expect("create table");
    let rows = [("alice", 10, 11), ("bob", 20, 1000), ("carol", 30, -1000)];
    let mut id = 0u64;
    for (tenant, public, private) in rows {
        for (days, visibility) in [(public, Visibility::Public), (private, Visibility::Private)] {
            id += 1;
            engine::tenant::insert_typed_row(
                &storage,
                "t",
                &tenant_ctx(tenant),
                id,
                visibility,
                &[
                    Value::Text("a".to_string()),
                    Value::Interval(engine::datetime::Interval {
                        months: 0,
                        days,
                        micros: 0,
                    }),
                ],
                &OperationId::parse(&format!("seed-{id}")).expect("op id"),
            )
            .expect("insert row");
        }
    }
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        guard,
    )
}

/// 評価済みの行の集計に他テナントの private 行が入らない。
#[test]
fn buffered_aggregates_keep_tenant_boundary() {
    let (core, _g) = seed_tenants();
    let days = |d: i32| {
        Cell::Interval(engine::datetime::Interval {
            months: 0,
            days: d,
            micros: 0,
        })
    };
    // (min, max, sum, count): public 3 行と自分の private 1 行。
    for (tenant, min, max, sum) in [
        ("alice", 10, 30, 71),
        ("bob", 10, 1000, 1060),
        ("carol", -1000, 30, -940),
    ] {
        let want = vec![vec![days(min), days(max), days(sum), Cell::Integer(4)]];
        let items = "min(v), max(v), sum(v), count(v)";
        for sql in [
            format!("WITH x AS MATERIALIZED (SELECT k, v FROM t) SELECT {items} FROM x"),
            format!("SELECT {items} FROM (SELECT v FROM t LIMIT 100) AS d"),
            "WITH x AS MATERIALIZED (SELECT k, v FROM t), y AS (SELECT k FROM x LIMIT 1) \
             SELECT min(x.v), max(x.v), sum(x.v), count(x.v) FROM x JOIN y ON x.k = y.k"
                .to_string(),
        ] {
            assert_eq!(cells(&core, tenant, &sql), want, "{tenant}: {sql}");
        }
        assert_eq!(
            cells(
                &core,
                tenant,
                "WITH x AS MATERIALIZED (SELECT k, v FROM t) \
                 SELECT k, count(*) FROM x GROUP BY k"
            ),
            vec![vec![Cell::Text("a".to_string()), Cell::Integer(4)]],
            "{tenant}"
        );
    }
}

/// `BIT` 列の述語を評価済みの行で使う。
#[test]
fn bit_predicate_over_buffered_rows() {
    let (core, _g) = new_core();
    seed_type(&core, "BIT(4)", "'1010'", "'0101'");
    assert_eq!(
        outcome(
            &core,
            "alice",
            "SELECT count(*) FROM (SELECT v FROM t LIMIT 100) AS d WHERE v IS NOT NULL"
        ),
        "[Integer(2)]"
    );
}

// intentional: docs/design/cte.md
/// 写せない型の `0A000` は他テナントの行の有無で変わらない。
#[test]
fn unmappable_rejection_does_not_depend_on_other_tenants_rows() {
    let (core, _g) = new_core();
    ok(&core, "alice", "CREATE TABLE t (k TEXT, v HALFVEC(2))");
    let sql = "SELECT count(*) FROM (SELECT v FROM t LIMIT 100) AS d WHERE v IS NOT NULL";
    assert_eq!(outcome(&core, "bob", sql), "0A000");
    ok(&core, "alice", "INSERT INTO t (k, v) VALUES ('a', '[1,0]')");
    assert_eq!(outcome(&core, "bob", sql), "0A000");
}
