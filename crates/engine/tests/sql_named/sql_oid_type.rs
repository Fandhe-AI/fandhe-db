//! `oid` 型の text 入出力・キャスト・比較（Issue #4385）の結合テスト。
//!
//! 期待値は PostgreSQL 17 の実測（`scripts/pg17_compare/oid_type/*.scn`）。`EngineCore::execute_sql` を
//! production 経路として、FROM の無い SELECT と表を引く SELECT の両方で確かめる。

use engine::catalog::ColumnType;
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::{Cell, ColumnMeta, QueryResult};
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::legacy_table;
use crate::temp_db;
use legacy_table::LegacyExec as _;
use temp_db::{unique_db_path, CleanupGuard};

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn run(core: &EngineCore, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    let mut s = SessionState::default();
    s.allow_ddl();
    core.execute_sql_in_session_legacy(&ctx("alice"), &mut s, sql)
}

fn ok(core: &EngineCore, sql: &str) {
    run(core, sql).unwrap_or_else(|e| panic!("{sql} failed: {e:?}"));
}

fn select(core: &EngineCore, sql: &str) -> Result<QueryResult, SqlSurfaceError> {
    let sql = if sql.contains(" FROM ") && !sql.contains("LIMIT") {
        format!("{sql} LIMIT 10")
    } else {
        sql.to_string()
    };
    core.execute_sql(&ctx("alice"), &sql)
}

fn setup(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let core = EngineCore::from_storage(
        Storage::open(&path).expect("open storage"),
        Box::new(CpuScalarProvider),
    );
    ok(
        &core,
        "CREATE TABLE c (embedding VECTOR(2) NOT NULL, s2 SMALLINT, i4 INTEGER, i8 BIGINT, \
         t TEXT, v VARCHAR(20), b BOOLEAN)",
    );
    ok(
        &core,
        "INSERT INTO c (id, embedding, s2, i4, i8, t, v, b) VALUES \
         (1, '[0.1,0.2]', 7, -1, 4294967295, '123', '0x10', true) USING OPERATION_ID 'seed-1'",
    );
    ok(
        &core,
        "INSERT INTO c (id, embedding) VALUES (2, '[0.3,0.4]') USING OPERATION_ID 'seed-2'",
    );
    (core, guard)
}

/// 単一セルを返す。FROM の無い形（`SELECT <expr>`）と、行 1 を引く形の 2 通りを試す。
fn cell_of(
    core: &EngineCore,
    expr: &str,
    with_from: bool,
) -> Result<(Cell, ColumnMeta), SqlSurfaceError> {
    let sql = if with_from {
        format!("SELECT {expr} FROM c WHERE id = 1 LIMIT 1")
    } else {
        format!("SELECT {expr}")
    };
    let r = select(core, &sql)?;
    assert_eq!(r.rows.len(), 1, "{sql}");
    Ok((r.rows[0].cells[0].clone(), r.columns[0].clone()))
}

fn meta_type(meta: &ColumnMeta) -> Option<ColumnType> {
    match meta {
        ColumnMeta::Computed { ty, .. } => ty.clone(),
        ColumnMeta::Scalar { ty, .. } => Some(ty.clone()),
        ColumnMeta::Id | ColumnMeta::AliasedId { .. } | ColumnMeta::Record { .. } => None,
    }
}

fn code_of(core: &EngineCore, sql: &str) -> &'static str {
    match select(core, sql) {
        Ok(o) => panic!("{sql} must fail, got {o:?}"),
        Err(e) => e.wire_code(),
    }
}

fn ids_of(core: &EngineCore, sql: &str) -> Vec<u64> {
    let r = select(core, sql).unwrap_or_else(|e| panic!("{sql} failed: {e:?}"));
    r.rows
        .iter()
        .map(|row| match &row.cells[0] {
            Cell::Integer(v) => *v,
            other => panic!("{sql}: unexpected cell {other:?}"),
        })
        .collect()
}

fn ddl_code(core: &EngineCore, sql: &str) -> &'static str {
    match run(core, sql) {
        Ok(o) => panic!("{sql} must fail, got {o:?}"),
        Err(e) => e.wire_code(),
    }
}

#[test]
fn text_input_follows_pg17_for_both_from_forms() {
    let (core, _g) = setup("oid-input");
    let accepted: [(&str, u32); 13] = [
        ("123", 123),
        ("  12  ", 12),
        ("+5", 5),
        ("0x10", 16),
        ("0X1f", 31),
        ("010", 8),
        ("0xFFFFFFFF", 4_294_967_295),
        ("4294967295", 4_294_967_295),
        ("-1", 4_294_967_295),
        ("-0x1", 4_294_967_295),
        ("-2147483648", 2_147_483_648),
        ("0", 0),
        ("00", 0),
    ];
    for with_from in [false, true] {
        for (lit, want) in accepted {
            for expr in [format!("'{lit}'::oid"), format!("CAST('{lit}' AS oid)")] {
                let (cell, meta) = cell_of(&core, &expr, with_from).expect(&expr);
                assert_eq!(cell, Cell::Oid(want), "{expr} (from={with_from})");
                assert_eq!(meta_type(&meta), Some(ColumnType::Oid), "{expr}");
            }
        }
        let rejected = [
            ("abc", "22P02"),
            ("", "22P02"),
            (" ", "22P02"),
            ("1.5", "22P02"),
            ("1 2", "22P02"),
            ("0x", "22P02"),
            ("08", "22P02"),
            ("4294967296", "22003"),
            ("0x100000000", "22003"),
            ("-2147483649", "22003"),
        ];
        for (lit, code) in rejected {
            let err = cell_of(&core, &format!("'{lit}'::oid"), with_from).expect_err(lit);
            assert_eq!(err.wire_code(), code, "{lit:?} (from={with_from})");
        }
    }
}

#[test]
fn error_messages_follow_pg17_shape() {
    let (core, _g) = setup("oid-msg");
    let e = cell_of(&core, "'abc'::oid", false).expect_err("syntax");
    assert!(
        e.to_string()
            .contains("invalid input syntax for type oid: \"abc\""),
        "{e}"
    );
    let e = cell_of(&core, "'4294967296'::oid", false).expect_err("range");
    assert!(
        e.to_string()
            .contains("value \"4294967296\" is out of range for type oid"),
        "{e}"
    );
}

#[test]
fn integer_and_text_casts_follow_pg17() {
    let (core, _g) = setup("oid-cast");
    // 列からの変換（i4 = -1・i8 = 4294967295・s2 = 7・t = '123'・v = '0x10'）。
    let to_oid = [
        ("i4::oid", Cell::Oid(u32::MAX)),
        ("i8::oid", Cell::Oid(u32::MAX)),
        ("s2::oid", Cell::Oid(7)),
        ("t::oid", Cell::Oid(123)),
        ("v::oid", Cell::Oid(16)),
        ("CAST(i4 AS oid)", Cell::Oid(u32::MAX)),
    ];
    for (expr, want) in to_oid {
        let (cell, meta) = cell_of(&core, expr, true).expect(expr);
        assert_eq!(cell, want, "{expr}");
        assert_eq!(meta_type(&meta), Some(ColumnType::Oid), "{expr}");
    }
    // 定数: int4 は 2^32 で巻き戻し、int8 は範囲検査。
    for with_from in [false, true] {
        let ok_cases = [
            ("(-1)::oid", Cell::Oid(u32::MAX)),
            ("(-1)::int4::oid", Cell::Oid(u32::MAX)),
            ("4294967295::oid", Cell::Oid(u32::MAX)),
            ("4294967295::oid::int4", Cell::SignedInteger(-1)),
            ("4294967295::oid::int8", Cell::SignedInteger(4_294_967_295)),
            ("123::oid::text", Cell::Text("123".to_string())),
            (
                "4294967295::oid::varchar",
                Cell::Text("4294967295".to_string()),
            ),
            ("NULL::oid", Cell::Null),
        ];
        for (expr, want) in ok_cases {
            let (cell, _) = cell_of(&core, expr, with_from).expect(expr);
            assert_eq!(cell, want, "{expr} (from={with_from})");
        }
        for expr in ["4294967296::oid", "(-1)::int8::oid", "(-1)::bigint::oid"] {
            let err = cell_of(&core, expr, with_from).expect_err(expr);
            assert_eq!(err.wire_code(), "22003", "{expr}");
        }
        // PostgreSQL に変換が無い組は 42846。
        for expr in [
            "1::float8::oid",
            "1.5::numeric::oid",
            "1::oid::bool",
            "1::oid::float8",
            "1::oid::numeric",
            "1::oid::int2",
        ] {
            let err = cell_of(&core, expr, with_from).expect_err(expr);
            assert_eq!(err.wire_code(), "42846", "{expr}");
        }
    }
}

#[test]
fn boolean_column_cannot_be_cast_to_oid() {
    let (core, _g) = setup("oid-bool");
    let err = cell_of(&core, "b::oid", true).expect_err("b::oid");
    assert_eq!(err.wire_code(), "42846");
}

#[test]
fn comparisons_follow_pg17() {
    let (core, _g) = setup("oid-cmp");
    // id = 1: i4 = -1（oid 4294967295）・i8 = 4294967295・s2 = 7・t = '123'。id = 2 は全列 NULL。
    let cases: [(&str, &[u64]); 22] = [
        ("i4::oid = 4294967295", &[1]),
        ("i4::oid = -1", &[1]),
        ("i4::oid <> 4294967295", &[]),
        ("i4::oid != 4294967295", &[]),
        ("i4::oid < 5", &[]),
        ("i4::oid >= 5", &[1]),
        ("i4::oid > 5", &[1]),
        ("i4::oid <= 5", &[]),
        ("i4::oid = '4294967295'", &[1]),
        ("'4294967295' = i4::oid", &[1]),
        ("i8::oid = i4::oid", &[1]),
        ("t::oid = 123", &[1]),
        ("i4::oid = i8", &[1]),
        ("i4 = i8::oid", &[1]),
        ("s2::oid = s2", &[1]),
        ("4294967295::oid = -1", &[1, 2]),
        ("t::oid = 123 AND s2::oid = 7", &[1]),
        ("t::oid IS NOT NULL", &[1]),
        ("t::oid IS NULL", &[2]),
        ("i4::oid IN (1, 2)", &[]),
        ("i4::oid BETWEEN 1 AND 2", &[]),
        ("t::oid = '0x7b'", &[1]),
    ];
    for (pred, want) in cases {
        let got = ids_of(&core, &format!("SELECT id FROM c WHERE {pred} ORDER BY id"));
        assert_eq!(got, want, "{pred}");
    }
    // 演算子が無い組は 42883。
    for pred in ["t::oid = t", "t::oid = 1.0", "t::oid = 1::float8"] {
        assert_eq!(
            code_of(&core, &format!("SELECT id FROM c WHERE {pred}")),
            "42883",
            "{pred}"
        );
    }
    // 相手の文字列リテラルは束縛時に入力関数を通す。
    assert_eq!(
        code_of(&core, "SELECT id FROM c WHERE t::oid = 'x'"),
        "22P02"
    );
    assert_eq!(
        code_of(&core, "SELECT id FROM c WHERE t::oid = '4294967296'"),
        "22003"
    );
    // int8 の相手は範囲外なら 22003（PostgreSQL と同じ）。
    assert_eq!(
        code_of(&core, "SELECT id FROM c WHERE 1::oid = 4294967296"),
        "22003"
    );
    // 比較は CASE の条件にも使える。
    let r = select(
        &core,
        "SELECT CASE WHEN i4::oid = 4294967295 THEN 1 ELSE 0 END FROM c ORDER BY id",
    )
    .expect("case");
    assert_eq!(
        r.rows
            .iter()
            .map(|r| r.cells[0].clone())
            .collect::<Vec<_>>(),
        vec![Cell::SignedInteger(1), Cell::SignedInteger(0)]
    );
}

#[test]
fn column_named_oid_keeps_working() {
    let (core, _g) = setup("oid-colname");
    ok(&core, "CREATE TABLE org (oid INTEGER, n TEXT)");
    ok(
        &core,
        "INSERT INTO org (id, oid, n) VALUES (1, 16384, 'a') USING OPERATION_ID 'org-1'",
    );
    let r = select(&core, "SELECT oid FROM org WHERE oid = 16384").expect("select oid column");
    assert_eq!(r.rows[0].cells[0], Cell::SignedInteger(16384));
}

#[test]
fn projected_oid_cells_and_computed_meta() {
    let (core, _g) = setup("oid-proj");
    let r = select(&core, "SELECT i4::oid AS o FROM c ORDER BY id").expect("proj");
    assert_eq!(
        r.rows
            .iter()
            .map(|r| r.cells[0].clone())
            .collect::<Vec<_>>(),
        vec![Cell::Oid(u32::MAX), Cell::Null]
    );
    assert_eq!(meta_type(&r.columns[0]), Some(ColumnType::Oid));
}

// tracked: #3562
#[test]
fn oid_column_type_is_rejected_unsupported() {
    let (core, _g) = setup("oid-ddl");
    for sql in [
        "CREATE TABLE z (c oid)",
        "CREATE TABLE z (c OID)",
        "CREATE TABLE z (c oid[])",
        "ALTER TABLE c ADD COLUMN o oid",
    ] {
        assert_eq!(ddl_code(&core, sql), "0A000", "{sql}");
    }
    assert!(run(&core, "CREATE TYPE oid AS ENUM ('a')").is_err());
}

// tracked: #3562
#[test]
fn oid_values_are_rejected_in_unsupported_consumers() {
    let (core, _g) = setup("oid-consumers");
    // 並べ替え・関数引数・COALESCE・代入・定数式の VALUES は拒否する（0A000。fail-closed）。
    for sql in [
        "SELECT id FROM c ORDER BY i4::oid",
        "SELECT coalesce(i4::oid, 1::oid) FROM c",
        "SELECT abs(1::oid)",
        "SELECT 1::oid + 1",
    ] {
        assert_eq!(code_of(&core, sql), "0A000", "{sql}");
    }
    for sql in [
        "UPDATE c SET i4 = 5::oid WHERE id = 1 USING OPERATION_ID 'u1'",
        "INSERT INTO c (id, embedding, i4) VALUES (9, '[0.1,0.2]', 1::oid) USING OPERATION_ID 'i1'",
    ] {
        assert_eq!(ddl_code(&core, sql), "0A000", "{sql}");
    }
}

// tracked: #3562
#[test]
fn catalog_references_stay_rejected_unsupported() {
    let (core, _g) = setup("oid-catalog");
    let (cell, _) = cell_of(&core, "1::pg_catalog.oid", false).expect("qualified oid");
    assert_eq!(cell, Cell::Oid(1));
    for sql in [
        "SELECT oid FROM pg_catalog.pg_class",
        "SELECT 1 FROM information_schema.tables",
    ] {
        assert_eq!(code_of(&core, sql), "0A000", "{sql}");
    }
}
