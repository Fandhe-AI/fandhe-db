//! 結合 DML（`UPDATE ... FROM`／`DELETE ... USING`／`MERGE`）の `RETURNING` の式が VECTOR・HALFVEC・
//! INT8VEC・BIT の source 列を参照する形（SQL-53・SQL-79・SQL-21・RLS-10、Issue #4588）の受け入れテスト。
//!
//! 契約: 値・列名・型は同じ式を `SELECT` したものと一致する。`SELECT` が受理しない形は `0A000` で、
//! 行も台帳も変えない。他テナントの Private な source 行は式の入力にも結果にも現れない。
//! ポインタ: `docs/design/sql-returning.md`。

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::{Cell, ColumnMeta, QueryResult};
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

const VERBS: [&str; 3] = ["update", "delete", "merge"];

fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    let k = || ColumnDef::new("k", ColumnType::Text, false);
    let x = || ColumnDef::new("x", ColumnType::Integer, true);
    let tables = [
        ("t", Some(("embedding", ColumnType::Vector(2)))),
        ("tn", None),
        ("ti", Some(("i", ColumnType::Int8Vec(3)))),
        ("th", Some(("h", ColumnType::HalfVec(3)))),
        ("sv", Some(("embedding", ColumnType::Vector(3)))),
        ("sh", Some(("h", ColumnType::HalfVec(3)))),
        ("si", Some(("i", ColumnType::Int8Vec(3)))),
        ("sb", Some(("b", ColumnType::Bit(11)))),
        ("sp", Some(("sp", ColumnType::SparseVec(4)))),
    ];
    for (name, extra) in tables {
        let mut columns = vec![k(), x()];
        if let Some((column, ty)) = extra {
            columns.push(ColumnDef::new(column, ty, true));
        }
        storage
            .create_table(&TableSchema::new(name, columns))
            .expect("create table");
    }
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        CleanupGuard(path),
    )
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn run(core: &EngineCore, ctx: &PolicyContext, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_session(ctx, &mut SessionState::default(), sql)
}

fn ok(core: &EngineCore, ctx: &PolicyContext, sql: &str) -> SqlOutcome {
    run(core, ctx, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

fn query(core: &EngineCore, ctx: &PolicyContext, sql: &str) -> QueryResult {
    match ok(core, ctx, sql) {
        SqlOutcome::Query(r) => r,
        other => panic!("{sql}: unexpected {other:?}"),
    }
}

fn returned(core: &EngineCore, ctx: &PolicyContext, sql: &str) -> QueryResult {
    match ok(core, ctx, sql) {
        SqlOutcome::Returning(r) => r.result,
        other => panic!("{sql}: unexpected {other:?}"),
    }
}

/// 行を `k`（先頭セル）順に並べたセル列。
fn rows(result: &QueryResult) -> Vec<Vec<Cell>> {
    let mut rows: Vec<Vec<Cell>> = result.rows.iter().map(|r| r.cells.clone()).collect();
    rows.sort_by_key(|r| format!("{:?}", r.first()));
    rows
}

fn put(core: &EngineCore, ctx: &PolicyContext, table: &str, id: u64, k: &str, value: Option<&str>) {
    let column = match table {
        "t" | "sv" => Some("embedding"),
        "ti" | "si" => Some("i"),
        "th" | "sh" => Some("h"),
        "sb" => Some("b"),
        "sp" => Some("sp"),
        _ => None,
    };
    let (columns, values) = match (column, value) {
        (Some(c), Some(v)) => (format!(", {c}"), format!(", '{v}'")),
        _ => (String::new(), String::new()),
    };
    ok(
        core,
        ctx,
        &format!(
            "INSERT INTO {table} (id, k, x{columns}) VALUES ({id}, '{k}', {id}{values}) \
             USING OPERATION_ID 'put-{table}-{id}'"
        ),
    );
}

/// 対象表は `a`・`b`・`n` の 3 行。source は同じキーで、`n` の行はベクトル／ビット列が NULL。
/// 値は HALFVEC の非正規化数・INT8VEC の両端・8 の倍数でない長さの BIT を含む。
fn seed(core: &EngineCore, ctx: &PolicyContext) {
    for (id, k) in [(1, "a"), (2, "b"), (3, "n")] {
        put(core, ctx, "t", id, k, Some("[9,8]"));
        put(core, ctx, "tn", id, k, None);
    }
    let values = [
        ("sv", "[1,2,2]", "[-1,0.5,0]"),
        ("sh", "[1,0.000000059604645,-2]", "[0.5,-0.25,4]"),
        ("si", "[-128,0,127]", "[1,2,3]"),
        ("sb", "10110011101", "00000000001"),
        ("sp", "{1:1}/4", "{2:3}/4"),
    ];
    for (table, a, b) in values {
        put(core, ctx, table, 1, "a", Some(a));
        put(core, ctx, table, 2, "b", Some(b));
        put(core, ctx, table, 3, "n", None);
    }
}

fn dml(verb: &str, target: &str, source: &str, returning: &str) -> String {
    match verb {
        "update" => format!(
            "UPDATE {target} SET x = 0 FROM {source} AS s WHERE {target}.k = s.k RETURNING {returning}"
        ),
        "delete" => format!(
            "DELETE FROM {target} USING {source} AS s WHERE {target}.k = s.k RETURNING {returning}"
        ),
        _ => format!(
            "MERGE INTO {target} USING {source} AS s ON {target}.k = s.k \
             WHEN MATCHED THEN UPDATE SET x = 0 RETURNING {returning}"
        ),
    }
}

/// `exprs` の `{}` は source 列の修飾位置。RETURNING は `s.`、SELECT は無修飾にして突き合わせる。
fn assert_matches_select(source: &str, exprs: &[&str]) {
    let alice = ctx("alice");
    for verb in VERBS {
        for expr in exprs {
            let (core, _g) = new_core("sql4588-eq");
            seed(&core, &alice);
            let select = query(
                &core,
                &alice,
                &format!(
                    "SELECT k, {} FROM {source} ORDER BY id LIMIT 100",
                    expr.replace("{}", "")
                ),
            );
            for target in ["t", "tn"] {
                let (core, _g) = new_core("sql4588-eq-dml");
                seed(&core, &alice);
                let item = expr.replace("{}", "s.");
                let sql = dml(verb, target, source, &format!("s.k AS k, {item}"));
                let got = returned(&core, &alice, &sql);
                assert_eq!(got.columns, select.columns, "{sql}");
                assert_eq!(rows(&got), rows(&select), "{sql}");
            }
        }
    }
}

/// 距離演算子の投影は `SELECT` では `ORDER BY` を伴う。NULL の行は `SELECT` の順位付けに出ないため、
/// 非 NULL の行を突き合わせ、NULL の行は NULL を確かめる。
fn assert_operator_matches_select(source: &str, column: &str, op: &str, literal: &str) {
    let alice = ctx("alice");
    let distance = format!("{column} {op} '{literal}'");
    let (core, _g) = new_core("sql4588-op");
    seed(&core, &alice);
    let select = query(
        &core,
        &alice,
        &format!("SELECT k, {distance} FROM {source} ORDER BY {distance} LIMIT 100"),
    );
    let mut expected = rows(&select);
    expected.retain(|r| r.first() != Some(&Cell::Text("n".to_string())));
    expected.push(vec![Cell::Text("n".to_string()), Cell::Null]);
    for verb in VERBS {
        for target in ["t", "tn"] {
            let (core, _g) = new_core("sql4588-op-dml");
            seed(&core, &alice);
            let sql = dml(verb, target, source, &format!("s.k AS k, s.{distance}"));
            let got = returned(&core, &alice, &sql);
            assert_eq!(got.columns, select.columns, "{sql}");
            assert_eq!(rows(&got), expected, "{sql}");
        }
    }
}

#[test]
fn vector_source_expressions_match_select() {
    assert_matches_select(
        "sv",
        &[
            "vector_dims({}embedding)",
            "vec_norm({}embedding)",
            "l2_normalize({}embedding)",
            "subvector({}embedding, 1, 2)",
            "binary_quantize({}embedding)",
            "l2_distance({}embedding, '[1,0,0]')",
            "l2_distance({}embedding, {}embedding)",
            "hamming_distance(binary_quantize({}embedding), '101')",
        ],
    );
    for op in ["<=>", "<#>"] {
        assert_operator_matches_select("sv", "embedding", op, "[1,0,0]");
    }
}

#[test]
fn halfvec_source_expressions_match_select() {
    assert_matches_select(
        "sh",
        &[
            "l2_distance({}h, '[1,0,0]')",
            "cosine_distance({}h, '[1,0,0]')",
            "inner_product({}h, '[1,1,1]')",
            "l1_distance('[1,0,0]', {}h)",
            "l2_distance({}h, {}h)",
        ],
    );
    for op in ["<=>", "<#>"] {
        assert_operator_matches_select("sh", "h", op, "[1,1,1]");
    }
}

#[test]
fn int8vec_source_operators_match_select() {
    for op in ["<->", "<=>", "<#>"] {
        assert_operator_matches_select("si", "i", op, "[-128,1,127]");
    }
}

#[test]
fn bit_source_expressions_match_select() {
    assert_matches_select(
        "sb",
        &[
            "hamming_distance({}b, '10101010101')",
            "jaccard_distance('10101010101', {}b)",
            "{}b <~> '10101010101'",
            "{}b <%> '10101010101'",
            "hamming_distance({}b, {}b) + 1",
        ],
    );
}

/// 対象表と source の VECTOR を別々の項目で読むと、項目の順序に依らず各列の値になる。
#[test]
fn each_item_reads_its_own_vector_column() {
    let alice = ctx("alice");
    let items = [
        ("vector_dims(t.embedding) AS td", Cell::SignedInteger(2)),
        ("vector_dims(s.embedding) AS sd", Cell::SignedInteger(3)),
        ("s.x + 0 AS sx", Cell::SignedInteger(1)),
    ];
    for verb in VERBS {
        for order in [[0, 1, 2], [1, 0, 2], [2, 1, 0]] {
            let (core, _g) = new_core("sql4588-own");
            seed(&core, &alice);
            let list: Vec<&str> = order.iter().map(|&i| items[i].0).collect();
            let sql = dml(verb, "t", "sv", &format!("s.k, {}", list.join(", ")));
            let got = returned(&core, &alice, &sql);
            let first = &rows(&got)[0];
            for (pos, &i) in order.iter().enumerate() {
                assert_eq!(first[pos + 1], items[i].1, "{sql}");
            }
        }
    }
}

/// 2 表の source・JOIN 段の source・ビューの source でも同じ値になる。
#[test]
fn folded_and_view_sources_are_readable() {
    let alice = ctx("alice");
    let (core, _g) = new_core("sql4588-src");
    seed(&core, &alice);
    let items = "s.k, vector_dims(s.embedding), hamming_distance(b.b, '10101010101'), \
                 h.h <=> '[1,1,1]', i.i <-> '[0,0,0]'";
    let plain = returned(
        &core,
        &alice,
        &format!(
            "UPDATE t SET x = 0 FROM sv AS s, sb AS b, sh AS h, si AS i \
             WHERE t.k = s.k AND t.k = b.k AND t.k = h.k AND t.k = i.k RETURNING {items}"
        ),
    );
    let joined = returned(
        &core,
        &alice,
        &format!(
            "DELETE FROM t USING sv AS s JOIN sb AS b ON s.k = b.k JOIN sh AS h ON s.k = h.k \
             JOIN si AS i ON s.k = i.k WHERE t.k = s.k RETURNING {items}"
        ),
    );
    assert_eq!(rows(&plain), rows(&joined));
    assert_eq!(plain.rows.len(), 3);
    assert_eq!(
        rows(&plain)[2][1..],
        [Cell::Null, Cell::Null, Cell::Null, Cell::Null]
    );

    let mut session = SessionState::default();
    session.allow_ddl();
    core.execute_sql_in_session(
        &alice,
        &mut session,
        "CREATE VIEW vv AS SELECT k, embedding FROM sv",
    )
    .expect("view");
    let sql = "MERGE INTO tn USING vv AS s ON tn.k = s.k WHEN MATCHED THEN DELETE \
               RETURNING s.k, vector_dims(s.embedding)";
    let got = returned(&core, &alice, sql);
    assert_eq!(rows(&got)[0][1], Cell::SignedInteger(3));
    assert_eq!(rows(&got)[2][1], Cell::Null);
}

/// `MERGE` の 4 種の腕。元の行が無い BY SOURCE の行では各型の式が NULL。末尾 `;` と明示 Tx の
/// `ROLLBACK` でも同じ結果になる。
#[test]
fn merge_arms_and_transaction_forms_agree() {
    let alice = ctx("alice");
    let cases = [
        ("sv", "vector_dims(s.embedding)"),
        ("sh", "s.h <=> '[1,1,1]'"),
        ("si", "s.i <-> '[1,1,1]'"),
        ("sb", "s.b <~> '10101010101'"),
    ];
    for (source, expr) in cases {
        let sql = format!(
            "MERGE INTO tn USING {source} AS s ON tn.k = s.k \
             WHEN MATCHED AND s.x = 1 THEN DELETE \
             WHEN MATCHED THEN UPDATE SET x = 0 \
             WHEN NOT MATCHED BY SOURCE THEN UPDATE SET x = 7 \
             WHEN NOT MATCHED THEN INSERT (id, k, x) VALUES (s.id, s.k, s.x) \
             RETURNING merge_action(), tn.k, {expr}"
        );
        let prepare = |core: &EngineCore| {
            seed(core, &alice);
            put(core, &alice, "tn", 9, "z", None);
            ok(
                core,
                &alice,
                "DELETE FROM tn WHERE id = 2 USING OPERATION_ID 'drop-b'",
            );
        };
        let (core, _g) = new_core("sql4588-merge");
        prepare(&core);
        let got = returned(&core, &alice, &sql);
        assert_eq!(got.rows.len(), 4, "{sql}");
        let by_key = |k: &str| {
            got.rows
                .iter()
                .find(|r| r.cells[1] == Cell::Text(k.to_string()))
                .map(|r| r.cells[2].clone())
                .expect("row")
        };
        assert_eq!(by_key("z"), Cell::Null, "{sql}");
        assert_eq!(by_key("n"), Cell::Null, "{sql}");
        assert_ne!(by_key("a"), Cell::Null, "{sql}");
        assert_ne!(by_key("b"), Cell::Null, "{sql}");

        let (core, _g) = new_core("sql4588-merge-txn");
        prepare(&core);
        let mut session = SessionState::default();
        let mut txn = core.new_session_transaction();
        core.execute_sql_in_txn(&alice, &mut session, &mut txn, "BEGIN")
            .expect("begin");
        let in_txn = core
            .execute_sql_in_txn(&alice, &mut session, &mut txn, &format!("{sql};"))
            .expect("in txn");
        core.execute_sql_in_txn(&alice, &mut session, &mut txn, "ROLLBACK")
            .expect("rollback");
        let SqlOutcome::Returning(in_txn) = in_txn else {
            panic!("expected Returning");
        };
        assert_eq!(in_txn.result, got, "{sql}");
        let parsed = core.parse_sql(&sql).expect("parse");
        let meta = core
            .describe_parsed_in_session(&SessionState::default(), &parsed)
            .expect("describe")
            .expect("columns");
        assert_eq!(meta, got.columns, "{sql}");
    }
}

/// 対象表側の距離演算子と、型に合わない演算子の被演算子。
// intentional: docs/design/sql-returning.md
#[test]
fn distance_operator_on_target_and_other_columns() {
    let alice = ctx("alice");
    let (core, _g) = new_core("sql4588-target");
    seed(&core, &alice);
    put(&core, &alice, "ti", 1, "a", Some("[1,2,3]"));
    put(&core, &alice, "th", 1, "a", Some("[1,2,3]"));
    for (target, item, expected) in [
        ("ti", "ti.i <-> '[1,2,3]'", 0.0),
        ("th", "th.h <#> '[1,0,0]'", -1.0),
    ] {
        let sql = dml("update", target, "sv", item);
        assert_eq!(
            rows(&returned(&core, &alice, &sql)),
            [[Cell::Float(expected)]]
        );
    }
    let sql = dml("update", "t", "sv", "t.embedding <=> '[9,8]'");
    assert_eq!(returned(&core, &alice, &sql).rows.len(), 3);
    for (item, code) in [
        ("s.x <-> '[1]'", "42883"),
        ("t.k <-> '[1]'", "42883"),
        ("'[1,2]' <-> t.embedding", "42601"),
        ("t.embedding <=> '[9,8]' + 1", "42601"),
        ("t.embedding <-> '[9,8]'", "0A000"),
    ] {
        let sql = dml("update", "t", "sv", item);
        let err = run(&core, &alice, &sql).expect_err(&sql);
        assert_eq!(err.wire_code(), code, "{sql}");
    }
}

/// `SELECT` が受理しない形は固定文言の `0A000`。行も台帳も変えない。
// intentional: docs/design/sql-returning.md
#[test]
fn forms_select_does_not_accept_stay_rejected() {
    let alice = ctx("alice");
    let cases = [
        ("sp", "vector_dims(s.sp)"),
        ("sp", "s.sp <-> '{1:1}/4'"),
        ("sb", "bit_length(s.b)"),
        ("sb", "l2_distance(s.b, '[1]')"),
        ("sh", "vector_dims(s.h)"),
        ("sh", "s.h <-> '[1,1,1]'"),
        ("sh", "s.h <+> '[1,1,1]'"),
        ("sv", "s.embedding <-> '[1,1,1]'"),
        ("sh", "l2_distance(l2_normalize(s.h), '[1,0,0]')"),
        ("sh", "hamming_distance(s.h, '1')"),
        ("si", "l2_distance(s.i, '[1,2,3]')"),
        ("sv", "l2_distance(t.embedding, s.embedding)"),
    ];
    for verb in VERBS {
        for (source, item) in cases {
            let (core, _g) = new_core("sql4588-rej");
            seed(&core, &alice);
            let before = query(&core, &alice, "SELECT k, x FROM t ORDER BY id LIMIT 100");
            let sql = dml(verb, "t", source, item);
            let err =
                run(&core, &alice, &format!("{sql} USING OPERATION_ID 'rej'")).expect_err(&sql);
            assert_eq!(err.wire_code(), "0A000", "{sql}: {err}");
            assert!(!err.client_message().contains('\0'), "{sql}");
            let after = query(&core, &alice, "SELECT k, x FROM t ORDER BY id LIMIT 100");
            assert_eq!(before, after, "{sql}");
            let next = dml(verb, "t", source, "s.k");
            ok(&core, &alice, &format!("{next} USING OPERATION_ID 'rej'"));
        }
    }
}

/// 値の誤りは `SELECT` と同じ SQLSTATE で、合成名やリテラルの値を文言に出さない。
#[test]
fn value_errors_match_select() {
    let alice = ctx("alice");
    for (source, item) in [
        ("sv", "l2_distance({}embedding, '[1,2]')"),
        ("sh", "l2_distance({}h, '[1,2]')"),
        ("si", "{}i <-> '[1,2]'"),
        ("si", "{}i <+> '[1,2,3]'"),
        ("sb", "hamming_distance({}b, '1')"),
        ("sb", "hamming_distance({}b, '1x')"),
    ] {
        let (core, _g) = new_core("sql4588-err");
        seed(&core, &alice);
        let expr = item.replace("{}", "");
        let order = if expr.starts_with('i') {
            expr.clone()
        } else {
            "id".to_string()
        };
        let select = format!("SELECT {expr} FROM {source} ORDER BY {order} LIMIT 10");
        let expected = run(&core, &alice, &select).expect_err(&select);
        let sql = dml("update", "t", source, &item.replace("{}", "s."));
        let err = run(&core, &alice, &sql).expect_err(&sql);
        assert_eq!(err.wire_code(), expected.wire_code(), "{sql}: {err}");
        assert!(!err.client_message().contains('\0'), "{sql}");
    }
}

/// RLS-10: 他テナントの Private な行は式の入力・結果・件数に現れず、他テナントの対象行は変わらない。
#[test]
fn other_tenants_rows_never_reach_vector_expressions() {
    let (alice, bob, carol) = (ctx("alice"), ctx("bob"), ctx("carol"));
    for (source, item, value) in [
        ("sv", "vector_dims(s.embedding)", "[1,2,2]"),
        ("sh", "s.h <=> '[1,1,1]'", "[1,0,0]"),
        ("si", "s.i <-> '[1,1,1]'", "[1,2,3]"),
        ("sb", "s.b <~> '10101010101'", "10101010101"),
    ] {
        let (core, _g) = new_core("sql4588-rls");
        put(&core, &alice, "t", 1, "a", Some("[1,1]"));
        put(&core, &alice, source, 1, "a", Some(value));
        put(&core, &bob, "t", 1, "a", Some("[2,2]"));
        put(&core, &bob, source, 1, "a", None);
        put(&core, &carol, "t", 1, "a", Some("[3,3]"));
        let scan = "SELECT k, x FROM t ORDER BY id LIMIT 100";
        let (bob_before, carol_before) = (query(&core, &bob, scan), query(&core, &carol, scan));
        let got = returned(&core, &alice, &dml("update", "t", source, item));
        assert_eq!(got.rows.len(), 1, "{item}");
        assert_ne!(got.rows[0].cells[0], Cell::Null, "{item}");
        assert_eq!(bob_before, query(&core, &bob, scan));
        assert_eq!(carol_before, query(&core, &carol, scan));
        let got = returned(&core, &carol, &dml("delete", "t", source, item));
        assert!(got.rows.is_empty(), "{item}");
        assert_eq!(carol_before, query(&core, &carol, scan));
    }
}

/// Describe の列メタは Execute と一致する。
#[test]
fn describe_agrees_with_execute() {
    let alice = ctx("alice");
    for (source, item) in [
        (
            "sv",
            "vector_dims(s.embedding), binary_quantize(s.embedding), vector_dims(t.embedding)",
        ),
        ("sh", "s.h <=> '[1,1,1]'"),
        ("si", "s.i <-> '[1,1,1]' AS d"),
        ("sb", "s.b <%> '10101010101'"),
    ] {
        for verb in VERBS {
            let (core, _g) = new_core("sql4588-desc");
            seed(&core, &alice);
            let sql = dml(verb, "t", source, item);
            let parsed = core.parse_sql(&sql).expect("parse");
            let meta: Vec<ColumnMeta> = core
                .describe_parsed_in_session(&SessionState::default(), &parsed)
                .expect("describe")
                .expect("columns");
            assert_eq!(meta, returned(&core, &alice, &sql).columns, "{sql}");
        }
    }
}

/// 別々の source の VECTOR 列を別項目で読むと、項目の順序に依らず各 source の値になる。
#[test]
fn each_item_reads_its_own_source_vector() {
    let alice = ctx("alice");
    let items = [
        ("vector_dims(s.embedding) AS sd", Cell::SignedInteger(3)),
        ("vector_dims(u.embedding) AS ud", Cell::SignedInteger(2)),
        ("u.embedding <#> '[1,0]' AS uu", Cell::Float(-9.0)),
        ("s.embedding <#> '[1,0,0]' AS ss", Cell::Float(-1.0)),
    ];
    for order in [[0, 1, 2, 3], [3, 2, 1, 0], [1, 3, 0, 2]] {
        let (core, _g) = new_core("sql4588-two-src");
        seed(&core, &alice);
        let list: Vec<&str> = order.iter().map(|&i| items[i].0).collect();
        let sql = format!(
            "UPDATE tn SET x = 0 FROM sv AS s, t AS u WHERE tn.k = s.k AND tn.k = u.k \
             RETURNING tn.k, {}",
            list.join(", ")
        );
        let got = returned(&core, &alice, &sql);
        let first = &rows(&got)[0];
        for (pos, &i) in order.iter().enumerate() {
            assert_eq!(first[pos + 1], items[i].1, "{sql}");
        }
    }
}

/// `UPDATE FROM`・`DELETE USING` の距離演算子の右辺の `$1` は、Parse・Describe・Bind・Execute で
/// リテラルと同じ結果になる。
#[test]
fn distance_operator_parameter_matches_literal() {
    let alice = ctx("alice");
    for (source, column, op, value) in [
        ("sv", "embedding", "<=>", "[1,0,0]"),
        ("sh", "h", "<#>", "[1,1,1]"),
        ("si", "i", "<->", "[1,1,1]"),
    ] {
        for verb in ["update", "delete"] {
            let (core, _g) = new_core("sql4588-param-lit");
            seed(&core, &alice);
            let item = format!("s.k AS k, s.{column} {op}");
            let literal = returned(
                &core,
                &alice,
                &dml(verb, "t", source, &format!("{item} '{value}'")),
            );

            let (core, _g) = new_core("sql4588-param");
            seed(&core, &alice);
            let sql = dml(verb, "t", source, &format!("{item} $1"));
            let mut session = SessionState::default();
            assert!(session.bind_resolution_tenant("alice"));
            let mut txn = core.new_session_transaction();
            core.execute_sql_in_txn(&alice, &mut session, &mut txn, "BEGIN")
                .expect("begin");
            let prepared = core
                .parse_sql_prepared_with_declared_in_txn(&session, &txn, &sql, &[])
                .map(std::sync::Arc::new)
                .expect("parse");
            let statement_meta = core
                .describe_prepared_in_txn(&session, &txn, &prepared)
                .expect("describe statement")
                .expect("columns");
            let refreshed = core
                .refresh_prepared_in_txn(&session, &txn, &prepared)
                .expect("refresh");
            let parsed = core
                .bind_refreshed_in_txn(&session, &txn, &refreshed, &[Some(value.into())])
                .expect("bind");
            let meta = core
                .describe_parsed_in_txn(&session, &txn, &parsed)
                .expect("describe portal")
                .expect("columns");
            let outcome = core
                .execute_prepared_in_txn(&alice, &mut session, &mut txn, &refreshed, &parsed)
                .expect("execute");
            let SqlOutcome::Returning(got) = outcome else {
                panic!("{sql}: expected Returning");
            };
            assert_eq!(statement_meta, got.result.columns, "{sql}");
            assert_eq!(meta, got.result.columns, "{sql}");
            assert_eq!(got.result.columns, literal.columns, "{sql}");
            assert_eq!(rows(&got.result), rows(&literal), "{sql}");
        }
    }
}

/// 項目の別名に `returning` という識別子があっても、`$1` の項目の位置はずれない。
#[test]
fn returning_identifiers_do_not_shift_parameter_items() {
    let alice = ctx("alice");
    for sql in [
        "UPDATE t SET x = 0 FROM si AS s WHERE t.k = s.k \
         RETURNING s.k, s.x AS returning, s.i <-> $1",
        "UPDATE t SET x = 0 FROM si AS s WHERE t.k = s.k \
         RETURNING s.i <-> $1 AS returning, s.k",
        "DELETE FROM t USING si AS s WHERE t.k = s.k \
         RETURNING s.x AS returning, s.k AS returning, s.i <-> $1",
    ] {
        let (core, _g) = new_core("sql4588-param-returning");
        seed(&core, &alice);
        let mut session = SessionState::default();
        assert!(session.bind_resolution_tenant("alice"));
        let txn = core.new_session_transaction();
        let prepared = core
            .parse_sql_prepared_with_declared_in_txn(&session, &txn, sql, &[])
            .map(std::sync::Arc::new)
            .expect("parse");
        core.describe_prepared_in_txn(&session, &txn, &prepared)
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
            .expect("columns");
    }

    // 別名 `returning` があっても、実リテラルは Describe で検証する。
    let (core, _g) = new_core("sql4588-param-returning-lit");
    seed(&core, &alice);
    let sql = dml(
        "update",
        "t",
        "si",
        "s.x AS returning, s.i <-> $1 AS a, s.i <-> '[1,x,1]' AS b",
    );
    let mut session = SessionState::default();
    assert!(session.bind_resolution_tenant("alice"));
    let txn = core.new_session_transaction();
    let prepared = core
        .parse_sql_prepared_with_declared_in_txn(&session, &txn, &sql, &[])
        .map(std::sync::Arc::new)
        .expect("parse");
    let err = core
        .describe_prepared_in_txn(&session, &txn, &prepared)
        .expect_err("describe");
    assert_eq!(err.wire_code(), "22P02", "{err}");
}

/// `MERGE` の `RETURNING` の `$n` は Parse で `42601`。
// intentional: docs/design/sql-returning.md
#[test]
fn merge_returning_parameter_is_rejected_at_parse() {
    let alice = ctx("alice");
    let (core, _g) = new_core("sql4588-param-merge");
    seed(&core, &alice);
    let sql = dml("merge", "t", "si", "s.i <-> $1");
    let mut session = SessionState::default();
    assert!(session.bind_resolution_tenant("alice"));
    let txn = core.new_session_transaction();
    let err = core
        .parse_sql_prepared_with_declared_in_txn(&session, &txn, &sql, &[])
        .map(|_| ())
        .expect_err("parse");
    assert_eq!(err.wire_code(), "42601", "{err}");
}

/// `$1` の項目があっても、同じ文の実リテラルは Describe で検証する。
#[test]
fn describe_still_validates_real_literals_beside_parameters() {
    let alice = ctx("alice");
    let (core, _g) = new_core("sql4588-param-mixed");
    seed(&core, &alice);
    let sql = dml(
        "update",
        "t",
        "si",
        "s.i <-> $1 AS a, s.i <-> '[1,x,1]' AS b",
    );
    let mut session = SessionState::default();
    assert!(session.bind_resolution_tenant("alice"));
    let mut txn = core.new_session_transaction();
    core.execute_sql_in_txn(&alice, &mut session, &mut txn, "BEGIN")
        .expect("begin");
    let prepared = core
        .parse_sql_prepared_with_declared_in_txn(&session, &txn, &sql, &[])
        .map(std::sync::Arc::new)
        .expect("parse");
    let err = core
        .describe_prepared_in_txn(&session, &txn, &prepared)
        .expect_err("describe");
    assert_eq!(err.wire_code(), "22P02", "{err}");
}

/// 対象表の VECTOR 列の距離演算子は、値が `SELECT` と一致する。
#[test]
fn target_vector_distance_matches_select() {
    let alice = ctx("alice");
    let distance = "embedding <=> '[1,0]'";
    let (core, _g) = new_core("sql4588-tdist");
    seed(&core, &alice);
    let select = query(
        &core,
        &alice,
        &format!("SELECT k, {distance} FROM t ORDER BY {distance} LIMIT 100"),
    );
    let got = returned(
        &core,
        &alice,
        &dml("update", "t", "sv", &format!("t.k AS k, t.{distance}")),
    );
    assert_eq!(got.columns, select.columns);
    assert_eq!(rows(&got), rows(&select));
}

/// 対象表の BIT 列の `<~>`・`<%>` は、NULL の行を含めて値が `SELECT` と一致する。
#[test]
fn target_bit_operators_match_select() {
    let alice = ctx("alice");
    for op in ["<~>", "<%>"] {
        let expr = format!("b {op} '10101010101'");
        let (core, _g) = new_core("sql4588-tbit");
        seed(&core, &alice);
        let select = query(
            &core,
            &alice,
            &format!("SELECT k, {expr} FROM sb ORDER BY id LIMIT 100"),
        );
        for verb in VERBS {
            let (core, _g) = new_core("sql4588-tbit-dml");
            seed(&core, &alice);
            let sql = dml(verb, "sb", "tn", &format!("sb.k AS k, sb.{expr}"));
            let got = returned(&core, &alice, &sql);
            assert_eq!(got.columns, select.columns, "{sql}");
            assert_eq!(rows(&got), rows(&select), "{sql}");
        }
    }
}

/// BIT の連結は構文段で `42601`。行は変えない。
// intentional: docs/design/sql-returning.md
#[test]
fn bit_concatenation_is_a_syntax_error() {
    let alice = ctx("alice");
    for verb in VERBS {
        let (core, _g) = new_core("sql4588-concat");
        seed(&core, &alice);
        let before = query(&core, &alice, "SELECT k, x FROM t ORDER BY id LIMIT 100");
        let sql = dml(verb, "t", "sb", "s.b || B'1'");
        let err = run(&core, &alice, &sql).expect_err(&sql);
        assert_eq!(err.wire_code(), "42601", "{sql}: {err}");
        let after = query(&core, &alice, "SELECT k, x FROM t ORDER BY id LIMIT 100");
        assert_eq!(before, after, "{sql}");
    }
}
