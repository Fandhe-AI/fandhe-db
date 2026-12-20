//! `sql::join::dml` の単体テスト（SQL-53 (b)。Issue #1755）。データに依存しない形の検証と、
//! 結合キーの型クラス照合・source 列の補完を固定する。走査・一意化・上限・テナント境界を含む
//! 実行は `core::dml_join_exec_tests` が書き込みトランザクション付きで検証する。

use super::*;
use crate::catalog::{ColumnDef, ColumnType};

fn schema(name: &str, k_ty: ColumnType) -> TableSchema {
    TableSchema::new(
        name,
        vec![
            ColumnDef::new("embedding", ColumnType::Vector(2), false),
            ColumnDef::new("k", k_ty, true),
            ColumnDef::new("v", ColumnType::BigInt, true),
        ],
    )
}

fn plan(keys: Vec<EquiKey>) -> JoinedDmlPlan {
    JoinedDmlPlan {
        target: JoinedDmlTarget {
            table: "t".to_string(),
            schema: schema("t", ColumnType::Text),
            metadata_filters: Vec::new(),
            expr_filters: Vec::new(),
            or_filters: Vec::new(),
        },
        source: JoinedDmlSource {
            table: "s".to_string(),
            schema: schema("s", ColumnType::Text),
            where_predicates: Vec::new(),
            columns: vec![2],
            returning_columns: Vec::new(),
            include_pseudo_id: false,
            fold: None,
            matview: None,
        },
        keys,
        residual: None,
        update: None,
        returning: None,
    }
}

fn key(t: usize, s: usize) -> EquiKey {
    EquiKey {
        target_column: Some(t),
        source_column: Some(s),
    }
}

#[test]
fn validate_accepts_a_well_formed_plan() {
    plan(vec![key(1, 1)])
        .validate(&JoinLimits::default())
        .expect("valid");
}

#[test]
fn validate_accepts_a_plan_without_keys_and_rejects_out_of_range_keys_fail_closed() {
    let limits = JoinLimits::default();
    // 結合キーが無い形（純粋な交差結合。Issue #3294）は受理し、上限は実行時の一致ペア数が担う。
    plan(Vec::new()).validate(&limits).expect("cross join");
    let err = plan(vec![key(9, 1)]).validate(&limits).expect_err("range");
    assert_eq!(err.wire_code(), "XX000");
    let err = plan(vec![key(1, 9)]).validate(&limits).expect_err("range");
    assert_eq!(err.wire_code(), "XX000");
}

#[test]
fn validate_applies_the_relation_limit_before_any_scan() {
    let limits = JoinLimits {
        max_relations: 1,
        ..JoinLimits::default()
    };
    let err = plan(vec![key(1, 1)])
        .validate(&limits)
        .expect_err("relations");
    assert_eq!(err.wire_code(), "54000");
}

#[test]
fn key_classes_reject_incompatible_and_unsupported_types() {
    // text と bigint は結合できない（42804）。
    let err = plan(vec![key(1, 2)]).key_classes().expect_err("mismatch");
    assert_eq!(err.wire_code(), "42804");
    // 浮動小数は結合キーにできない（42601）。
    let mut p = plan(vec![key(1, 1)]);
    p.target.schema = schema("t", ColumnType::Double);
    p.source.schema = schema("s", ColumnType::Double);
    let err = p.key_classes().expect_err("unsupported");
    assert_eq!(err.wire_code(), "42601");
    // 疑似列 id と整数列は同じクラスで結合できる。
    let p = plan(vec![EquiKey {
        target_column: None,
        source_column: Some(2),
    }]);
    assert_eq!(p.key_classes().expect("integer class").len(), 1);
}

#[test]
fn source_columns_append_missing_key_columns_after_the_requested_ones() {
    let p = plan(vec![key(1, 1)]);
    // 要求列 [2] の後ろへ、未含の結合キー列 1 が補完される（結合ビューの添字は先頭から不変）。
    assert_eq!(p.source_columns(), vec![2, 1]);
    let p = plan(vec![key(1, 2)]);
    assert_eq!(p.source_columns(), vec![2]);
}

/// JSONB の source 列は JSON と同じ借用形へ写像される（`->>` 等の式評価で XX000 にしない）。
#[test]
fn source_scalar_maps_jsonb_cell_to_json_scalar() {
    let cell = Cell::Json("{\"a\":1}".to_string());
    let got = source_scalar(&cell, &ColumnType::Jsonb, None).expect("jsonb");
    assert!(matches!(got, Some(ScalarRef::Json("{\"a\":1}"))));
    let null = source_scalar(&Cell::Null, &ColumnType::Jsonb, None).expect("null");
    assert!(null.is_none());
}

/// 配列の SET 結果は共有バイト予算へ計上される（0 バイト扱いにしない）。
#[test]
fn value_bytes_counts_array_heap() {
    let arr = Value::Array(crate::row_codec::ArrayValue::Text(vec![
        Some("x".repeat(1000)),
        None,
    ]));
    assert!(value_bytes(&arr) >= 1000);
}

#[test]
fn copy_cell_to_value_converts_enum_labels_and_rejects_unknown_ones() {
    let ty = ColumnType::Enum(crate::catalog::EnumTypeDef::for_test(
        "mood",
        &["sad", "happy"],
    ));
    // 非 NULL の語彙内ラベルは Value::Enum になる（以前は XX000 で拒否されていた）。
    match copy_cell_to_value(Cell::Text("happy".to_string()), &ty) {
        Ok(Value::Enum(l)) => assert_eq!(l, "happy"),
        other => panic!("unexpected: {other:?}"),
    }
    assert!(matches!(
        copy_cell_to_value(Cell::Null, &ty),
        Ok(Value::Null)
    ));
    // 語彙外は 22P02 系で拒否し、値を文言に含めない。
    let err = copy_cell_to_value(Cell::Text("angry".to_string()), &ty).unwrap_err();
    assert!(matches!(
        err,
        SqlSurfaceError::InvalidTextRepresentation { .. }
    ));
    assert!(!format!("{err:?}").contains("angry"));
}
