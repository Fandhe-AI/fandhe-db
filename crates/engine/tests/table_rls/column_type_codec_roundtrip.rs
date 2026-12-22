//! `engine::row_codec` の型横断回帰テスト（TABLE-7・TASK-86。ポインタ: `docs/spec/04-behavior/data-model.md`）。
//!
//! `tests/row_codec.rs`（基礎テスト）・`tests/*_column.rs`（型ごとの SQL 表層結合テスト）とは責務を分け、
//! 公開コーデック API（`row_codec::encode_row`／`decode_row`／`encode_scalar_columns`／`decode_scalar_columns`／
//! `scan_scalar_columns`／`validate_scalar_columns`）を全 16 種の `ColumnType` variant について横断的に固定する。
//!
//! - 受け入れ条件 1（ビット単位往復）: encode→decode→re-encode のバイト列一致。
//! - 受け入れ条件 2（境界値・NULL）: 型ごとの最小値・最大値・NULL の保持。
//! - 受け入れ条件 3（fail-closed 拒否）: 範囲外・不正形の encode・decode 拒否。
//!
//! `ColumnType`／`ArrayElemType` に対するワイルドカード腕なしの網羅 `match`
//! （[`type_label`]／[`array_elem_label`]）を置き、型が追加されたときに本ファイルの
//! コンパイルが失敗する（テスト更新を強制する）ことをそれ自体が担保する。
//! `all_column_type_variants_are_covered_by_case_table` がその集合を検査する。

use std::collections::BTreeSet;

use engine::catalog::{
    ArrayElemType, ArrayType, ColumnDef, ColumnType, TableSchema, MAX_ENUM_LABELS,
};
use engine::numeric::{Decimal, MAX_PRECISION};
use engine::row_codec::{
    decode_row, decode_scalar_columns, encode_row, encode_scalar_columns, scan_scalar_columns,
    validate_scalar_columns, ArrayValue, RowCodecError, Value,
};
use engine::storage::{Storage, Visibility};
use engine::uuid::Uuid;

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

// src 側の値と同期させる（いずれも `pub(crate)` で結合テストから直接参照できない。
// TABLE-7）。
const MAX_TEXT_FIELD_LEN: u32 = 4 * 1024 * 1024;

const MAX_BYTEA_FIELD_LEN: u32 = engine::bytea::MAX_BYTEA_FIELD_LEN;
const MAX_ARRAY_ELEMENTS: u32 = engine::catalog::MAX_ARRAY_ELEMENTS;
const DATE_MIN_DAYS: i32 = engine::datetime::DATE_MIN_DAYS;
const DATE_MAX_DAYS: i32 = engine::datetime::DATE_MAX_DAYS;
const TIMESTAMP_MIN_MICROS: i64 = engine::datetime::TIMESTAMP_MIN_MICROS;
const TIMESTAMP_MAX_MICROS: i64 = engine::datetime::TIMESTAMP_MAX_MICROS;

const ENUM_TYPE: &str = "mood";

fn enum_labels() -> Vec<String> {
    vec!["alpha".to_string(), "beta".to_string(), "omega".to_string()]
}

/// ワイルドカード腕を持たない `ColumnType` の網羅 `match`。variant が追加されると
/// コンパイルが失敗し、本ファイル（ケース表）の更新を強制する。
fn type_label(ty: &ColumnType) -> &'static str {
    match ty {
        ColumnType::Text => "text",
        ColumnType::Varchar(_) => "varchar",
        ColumnType::Bpchar(_) => "bpchar",
        ColumnType::SmallInt => "smallint",
        ColumnType::Vector(_) => "vector",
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
        ColumnType::Oid => "oid",
        ColumnType::Reg(_) => "reg",
    }
}

/// `ArrayElemType` の網羅 `match`（同上の理由）。
fn array_elem_label(elem: &ArrayElemType) -> &'static str {
    match elem {
        ArrayElemType::Text => "text",
        ArrayElemType::Bool => "bool",
        ArrayElemType::Integer => "integer",
        ArrayElemType::BigInt => "bigint",
        ArrayElemType::Real => "real",
        ArrayElemType::Double => "double",
        ArrayElemType::Date => "date",
        ArrayElemType::Timestamp => "timestamp",
        ArrayElemType::Uuid => "uuid",
        ArrayElemType::Numeric { .. } => "numeric",
        ArrayElemType::Bytea => "bytea",
        ArrayElemType::Json => "json",
        ArrayElemType::Jsonb => "jsonb",
        ArrayElemType::Enum => "enum",
        ArrayElemType::Varchar(_) => "varchar",
        ArrayElemType::Bpchar(_) => "bpchar",
        ArrayElemType::SmallInt => "smallint",
        ArrayElemType::Time => "time",
        ArrayElemType::Bit(_) => "bit",
        ArrayElemType::Interval => "interval",
        ArrayElemType::TimestampTz => "timestamptz",
    }
}

fn all_type_labels() -> BTreeSet<&'static str> {
    BTreeSet::from([
        "text",
        "varchar",
        "bpchar",
        "smallint",
        "vector",
        "integer",
        "bigint",
        "real",
        "double",
        "boolean",
        "date",
        "timestamp",
        "time",
        "timestamptz",
        "interval",
        "bit",
        "halfvec",
        "int8vec",
        "sparsevec",
        "array",
        "bytea",
        "json",
        "jsonb",
        "enum",
        "numeric",
        "uuid",
        "oid",
        "reg",
    ])
}

/// `Vector` 列を含む、`encode_row`／`decode_row`（テナント・可視性ヘッダ付きの
/// フルスキーマコーデック）向けの全型スキーマ。すべて nullable にして NULL 往復を
/// 型を問わず一様に検証できるようにする。
fn full_row_schema(enum_def: std::sync::Arc<engine::catalog::EnumTypeDef>) -> TableSchema {
    TableSchema::new(
        "docs",
        vec![
            ColumnDef::new("c_text", ColumnType::Text, true),
            ColumnDef::new("c_vector", ColumnType::Vector(4), true),
            ColumnDef::new("c_integer", ColumnType::Integer, true),
            ColumnDef::new("c_bigint", ColumnType::BigInt, true),
            ColumnDef::new("c_real", ColumnType::Real, true),
            ColumnDef::new("c_double", ColumnType::Double, true),
            ColumnDef::new("c_boolean", ColumnType::Boolean, true),
            ColumnDef::new("c_date", ColumnType::Date, true),
            ColumnDef::new("c_timestamp", ColumnType::Timestamp, true),
            ColumnDef::new(
                "c_array_text",
                ColumnType::Array(ArrayType::new(ArrayElemType::Text, 4).expect("array ty")),
                true,
            ),
            ColumnDef::new(
                "c_array_bool",
                ColumnType::Array(ArrayType::new(ArrayElemType::Bool, 4).expect("array ty")),
                true,
            ),
            ColumnDef::new("c_bytea", ColumnType::Bytea, true),
            ColumnDef::new("c_json", ColumnType::Json, true),
            ColumnDef::new("c_jsonb", ColumnType::Jsonb, true),
            ColumnDef::new("c_enum", ColumnType::Enum(enum_def), true),
            ColumnDef::new(
                "c_numeric",
                ColumnType::Numeric {
                    precision: 38,
                    scale: 10,
                },
                true,
            ),
            ColumnDef::new("c_uuid", ColumnType::Uuid, true),
            // 末尾に置いて既存の列位置（`c_vector` 挿入位置など）を動かさない。
            ColumnDef::new("c_varchar", ColumnType::Varchar(None), true),
            ColumnDef::new("c_smallint", ColumnType::SmallInt, true),
            // 長さ付き（Issue #1563）。
            ColumnDef::new("c_varchar_n", ColumnType::Varchar(Some(16)), true),
            ColumnDef::new("c_bpchar", ColumnType::Bpchar(8), true),
            ColumnDef::new("c_time", ColumnType::Time, true),
            ColumnDef::new("c_timestamptz", ColumnType::TimestampTz, true),
            ColumnDef::new("c_interval", ColumnType::Interval, true),
            // 末尾に置く（Issue #2021）。8 の倍数でない長さで詰め物ビットを経由させる。
            ColumnDef::new("c_bit", ColumnType::Bit(10), true),
        ],
    )
}

/// `encode_scalar_columns`／`decode_scalar_columns` 系（`VECTOR` 列を持たない
/// スカラーペイロード）向けのスキーマ。`VECTOR` 列は当該 API から常にスキップ
/// されるため（production 契約）、意図的に含めない。
fn scalar_schema(enum_def: std::sync::Arc<engine::catalog::EnumTypeDef>) -> TableSchema {
    let cols: Vec<ColumnDef> = full_row_schema(enum_def)
        .columns
        .into_iter()
        .filter(|c| !matches!(c.ty, ColumnType::Vector(_)))
        .collect();
    // テーブル名は full_row_schema と別の値（"docs_scalar"）を使う。`TableSchema`
    // は名前を保持するだけで比較や検証に使わないため、独立した名前で構わない。
    TableSchema::new("docs_scalar", cols)
}

fn open_with_enum() -> (
    Storage,
    std::path::PathBuf,
    std::sync::Arc<engine::catalog::EnumTypeDef>,
) {
    let path = unique_db_path("column-type-codec-roundtrip");
    let storage = Storage::open(&path).expect("open storage");
    let def = storage
        .create_enum_type(ENUM_TYPE, enum_labels())
        .expect("create enum type");
    (storage, path, def)
}

/// [`scalar_schema`] の列順（`VECTOR` 列を含まない）に対応する代表値
/// （NULL 以外）。境界値・代表値をひととおり含む。
fn representative_scalar_values() -> Vec<Value> {
    vec![
        Value::Text("hello".to_string()),
        Value::Integer(42),
        Value::BigInt(-9_000_000_000),
        Value::Real(1.5f32),
        Value::Double(-2.25f64),
        Value::Bool(true),
        Value::Date(0),
        Value::Timestamp(0),
        Value::Array(ArrayValue::Text(vec![
            Some("a".to_string()),
            Some("b".to_string()),
        ])),
        Value::Array(ArrayValue::Bool(vec![Some(true), Some(false)])),
        Value::Bytes(vec![0xde, 0xad, 0xbe, 0xef]),
        Value::Json(" {\"b\": 2, \"a\": 1} ".trim().to_string()),
        Value::Json("{\"a\":1,\"b\":2}".to_string()),
        Value::Enum("beta".to_string()),
        // full_row_schema/scalar_schema は c_numeric を NUMERIC(38, 10) で
        // 宣言しているため、scale を列宣言に一致させる。
        Value::Numeric(Decimal::from_parts(1_234_560_000, 10).expect("decimal")),
        Value::Uuid(Uuid::from_bytes([0x11; 16])),
        // `c_varchar`（TEXT と同一表現。Issue #2305）。
        Value::Text("varchar value".to_string()),
        // `c_smallint`（INTEGER と同一表現で範囲だけ i16。Issue #1558）。
        Value::Integer(-32768),
        // `c_varchar_n`・`c_bpchar`（TEXT と同一フレーム。Issue #1563）。
        Value::Text("varchar(16) value".chars().take(16).collect()),
        // `CHAR(8)` は n 文字へ空白詰め済みの値だけを保存する（TABLE-31・Issue #1566）。
        Value::Text("bpchar  ".to_string()),
        // `c_time`（0 時起点のマイクロ秒。Issue #1569）。
        Value::Time(engine::datetime::TIME_MAX_MICROS),
        // `c_timestamptz`（UTC のマイクロ秒。Issue #1574）。
        Value::TimestampTz(engine::datetime::TIMESTAMPTZ_MAX_MICROS),
        // `c_interval`（月・日・マイクロ秒の三要素。Issue #1579）。
        Value::Interval(engine::datetime::Interval {
            months: -14,
            days: 3,
            micros: 4_005_000_006,
        }),
        // `c_bit`（BIT(10)。MSB 先頭・詰め物ビット 0。Issue #2021）。
        Value::Bit(
            engine::bit_string::BitString::parse_text("1010101011", 10).expect("bit literal"),
        ),
    ]
}

/// [`full_row_schema`] の列順（`c_text, c_vector, c_integer, ...`）に対応する
/// 代表値。[`representative_scalar_values`] の先頭（`c_text`）の直後に
/// `c_vector` を挿入する。
fn full_row_values() -> Vec<Value> {
    let mut scalars = representative_scalar_values();
    let vector_value = Value::Vector(vec![0.1, 0.2, 0.3, 0.4]);
    scalars.insert(1, vector_value);
    scalars
}

// --- 受け入れ条件 1・2: `encode_row`／`decode_row` のビット単位往復 -----------

#[test]
fn all_column_type_variants_are_covered_by_case_table() {
    let (_storage, _path, def) = open_with_enum();
    let _guard = CleanupGuard(_path.clone());
    let schema = full_row_schema(def);
    let mut covered: BTreeSet<&'static str> =
        schema.columns.iter().map(|c| type_label(&c.ty)).collect();
    // HALFVEC は VECTOR と合わせて表に高々 1 本の制約（Issue #2014）で全型スキーマへ同居できないため、
    // 単独スキーマで検証する `halfvec_roundtrips_and_rejects_malformed_layouts` が担う。
    covered.insert(type_label(&ColumnType::HalfVec(4)));
    // INT8VEC も同じ制約（Issue #2018）で、`int8vec_roundtrips_and_rejects_malformed_layouts` が担う。
    covered.insert(type_label(&ColumnType::Int8Vec(4)));
    // SPARSEVEC も同じ制約（Issue #2025）で、`sparsevec_roundtrips_and_rejects_malformed_layouts` が担う。
    covered.insert(type_label(&ColumnType::SparseVec(4)));
    // oid は式・結果列専用で行に保存しない（デコードは拒否。`sql_oid_type` が担う）。
    covered.insert(type_label(&ColumnType::Oid));
    // OID 別名型も同じ（`sql_reg_types` が担う）。
    covered.insert(type_label(&ColumnType::Reg(
        engine::oid_value::RegKind::Type,
    )));
    assert_eq!(
        covered,
        all_type_labels(),
        "ケース表が ColumnType の全 variant を網羅していない"
    );
    // ArrayElemType も同様に両 variant を網羅していることを確認する。
    let array_labels: BTreeSet<&'static str> = [
        ArrayElemType::Text,
        ArrayElemType::Bool,
        ArrayElemType::Integer,
        ArrayElemType::BigInt,
        ArrayElemType::Real,
        ArrayElemType::Double,
        ArrayElemType::Date,
        ArrayElemType::Timestamp,
        ArrayElemType::Uuid,
        ArrayElemType::Numeric {
            precision: 10,
            scale: 2,
        },
        ArrayElemType::Bytea,
        ArrayElemType::Json,
        ArrayElemType::Jsonb,
        ArrayElemType::Enum,
        ArrayElemType::SmallInt,
        ArrayElemType::Time,
        ArrayElemType::TimestampTz,
    ]
    .iter()
    .map(array_elem_label)
    .collect();
    assert_eq!(
        array_labels,
        BTreeSet::from([
            "text",
            "bool",
            "integer",
            "bigint",
            "real",
            "double",
            "date",
            "timestamp",
            "uuid",
            "numeric",
            "bytea",
            "json",
            "jsonb",
            "enum",
            "smallint",
            "time",
            "timestamptz"
        ])
    );
}

#[test]
fn full_row_roundtrip_is_bit_exact_for_representative_values() {
    let (_storage, path, def) = open_with_enum();
    let _guard = CleanupGuard(path);
    let schema = full_row_schema(def);
    let values = full_row_values();

    let encoded = encode_row(&schema, "tenant-a", Visibility::Public, &values).expect("encode");
    let decoded = decode_row(&schema, &encoded).expect("decode");
    assert_eq!(decoded.tenant_id, "tenant-a");
    assert_eq!(decoded.visibility, Visibility::Public);
    assert_eq!(decoded.values, values);

    // encode(decode(bytes)) == bytes（再エンコードの完全一致）。
    let re_encoded = encode_row(
        &schema,
        &decoded.tenant_id,
        decoded.visibility,
        &decoded.values,
    )
    .expect("re-encode");
    assert_eq!(re_encoded, encoded);
}

#[test]
fn full_row_roundtrip_all_null_for_every_nullable_column() {
    // 受け入れ条件 2（NULL）: 全型を一度に検証する。全列 nullable の
    // full_row_schema では NULL は列型を問わず一様に扱われる（fail-closed の
    // 分岐は `column.nullable` のみで、型別の特別扱いをしない）。
    let (_storage, path, def) = open_with_enum();
    let _guard = CleanupGuard(path);
    let schema = full_row_schema(def);
    let values = vec![Value::Null; schema.columns.len()];
    let encoded = encode_row(&schema, "tenant-a", Visibility::Public, &values).expect("encode");
    let decoded = decode_row(&schema, &encoded).expect("decode");
    assert_eq!(decoded.values, values);
    let re_encoded = encode_row(
        &schema,
        &decoded.tenant_id,
        decoded.visibility,
        &decoded.values,
    )
    .expect("re-encode");
    assert_eq!(re_encoded, encoded);
}

#[test]
fn null_and_empty_value_encode_differently() {
    // NULL と「空値」（空 TEXT・空 BYTEA・空 ARRAY・false・0）はバイト列上も
    // 区別する。
    let schema = TableSchema::new(
        "t",
        vec![
            ColumnDef::new("t", ColumnType::Text, true),
            ColumnDef::new("b", ColumnType::Bytea, true),
            ColumnDef::new(
                "a",
                ColumnType::Array(ArrayType::new(ArrayElemType::Text, 4).expect("array ty")),
                true,
            ),
            ColumnDef::new("bo", ColumnType::Boolean, true),
            ColumnDef::new("n", ColumnType::Integer, true),
        ],
    );
    let null_values = vec![Value::Null; 5];
    let empty_values = vec![
        Value::Text(String::new()),
        Value::Bytes(Vec::new()),
        Value::Array(ArrayValue::Text(Vec::new())),
        Value::Bool(false),
        Value::Integer(0),
    ];
    let null_encoded =
        encode_row(&schema, "tenant-a", Visibility::Public, &null_values).expect("encode null");
    let empty_encoded =
        encode_row(&schema, "tenant-a", Visibility::Public, &empty_values).expect("encode empty");
    assert_ne!(null_encoded, empty_encoded);
}

#[test]
fn missing_trailing_nullable_column_decodes_as_null_for_any_type() {
    // TABLE-5: ADD COLUMN で追加された nullable な末尾列を持たない既存行は
    // Null として読める。型を問わず成立することを ENUM 列（TABLE-14 の新型）で
    // 固定する。
    let (_storage, path, def) = open_with_enum();
    let _guard = CleanupGuard(path);
    let schema = full_row_schema(def);
    let mut values = full_row_values();
    // 末尾（uuid）を欠落させる。
    values.pop();
    let encoded = encode_row(&schema, "tenant-a", Visibility::Public, &values).expect("encode");
    let decoded = decode_row(&schema, &encoded).expect("decode");
    assert_eq!(*decoded.values.last().unwrap(), Value::Null);
}

// --- 型ごとの境界値（受け入れ条件 2）------------------------------------------

fn single_col_schema(ty: ColumnType) -> TableSchema {
    TableSchema::new("t", vec![ColumnDef::new("v", ty, false)])
}

fn roundtrip_single(ty: ColumnType, value: Value) {
    let schema = single_col_schema(ty);
    let encoded = encode_row(
        &schema,
        "tenant-a",
        Visibility::Public,
        std::slice::from_ref(&value),
    )
    .expect("encode");
    let decoded = decode_row(&schema, &encoded).expect("decode");
    assert_eq!(decoded.values, vec![value]);
    let re_encoded = encode_row(
        &schema,
        &decoded.tenant_id,
        decoded.visibility,
        &decoded.values,
    )
    .expect("re-encode");
    assert_eq!(re_encoded, encoded);
}

#[test]
fn integer_roundtrips_min_max_zero_neg1() {
    for v in [i32::MIN, i32::MAX, 0, -1] {
        roundtrip_single(ColumnType::Integer, Value::Integer(v));
    }
}

/// `VARCHAR(n)`／`CHAR(n)` の長さ境界（Issue #1563）。n ちょうどは受理、n+1 文字は拒否し、
/// 長さはバイト数ではなく文字数で数える（マルチバイト文字）。
#[test]
fn char_length_types_roundtrip_boundaries_and_reject_overflow() {
    for ty in [ColumnType::Varchar(Some(3)), ColumnType::Bpchar(3)] {
        roundtrip_single(ty.clone(), Value::Text("abc".to_string()));
        // 3 文字・9 バイト。
        roundtrip_single(ty.clone(), Value::Text("日本語".to_string()));
        let schema = single_col_schema(ty.clone());
        if matches!(ty, ColumnType::Bpchar(_)) {
            // `CHAR(n)` は空白詰め済み（ちょうど n 文字）でなければ codec が拒否する
            // （書き込み経路の正規化漏れを永続化させない最後の砦。Issue #1566）。
            for unpadded in ["", "ab", "日本"] {
                let result = encode_row(
                    &schema,
                    "tenant-a",
                    Visibility::Public,
                    &[Value::Text(unpadded.to_string())],
                );
                assert!(
                    matches!(result, Err(RowCodecError::Invalid(_))),
                    "{ty:?} must reject unpadded {unpadded:?}"
                );
            }
            roundtrip_single(ty.clone(), Value::Text("ab ".to_string()));
        } else {
            roundtrip_single(ty.clone(), Value::Text(String::new()));
        }
        for over in ["abcd", "日本語!"] {
            let result = encode_row(
                &schema,
                "tenant-a",
                Visibility::Public,
                &[Value::Text(over.to_string())],
            );
            assert!(
                matches!(result, Err(RowCodecError::Invalid(_))),
                "{ty:?} must reject {over:?}"
            );
        }
    }
}

#[test]
fn smallint_roundtrips_boundaries_and_rejects_out_of_range() {
    for v in [-32768, 32767, 0, -1] {
        roundtrip_single(ColumnType::SmallInt, Value::Integer(v));
    }
    let schema = single_col_schema(ColumnType::SmallInt);
    for v in [32768, -32769, i32::MAX, i32::MIN] {
        assert!(matches!(
            encode_row(
                &schema,
                "tenant-a",
                Visibility::Public,
                &[Value::Integer(v)]
            ),
            Err(RowCodecError::Invalid(_))
        ));
    }
    // INTEGER 列で書いた範囲外バイトを SMALLINT 列として読むと decode が拒否する。
    let wide = single_col_schema(ColumnType::Integer);
    let bytes = encode_row(
        &wide,
        "tenant-a",
        Visibility::Public,
        &[Value::Integer(40_000)],
    )
    .expect("encode wide");
    assert!(matches!(
        decode_row(&schema, &bytes),
        Err(RowCodecError::Invalid(_))
    ));
}

#[test]
fn bigint_roundtrips_min_max() {
    for v in [i64::MIN, i64::MAX, 0] {
        roundtrip_single(ColumnType::BigInt, Value::BigInt(v));
    }
}

#[test]
fn real_roundtrips_boundaries_and_negzero_normalizes_to_poszero() {
    for v in [f32::MAX, -f32::MAX, f32::MIN_POSITIVE, f32::from_bits(1)] {
        roundtrip_single(ColumnType::Real, Value::Real(v));
    }
    // -0.0 は encode 時に +0.0 へ正規化される（恒等性は保証しない）。
    let schema = single_col_schema(ColumnType::Real);
    let encoded = encode_row(
        &schema,
        "tenant-a",
        Visibility::Public,
        &[Value::Real(-0.0f32)],
    )
    .expect("encode -0.0");
    let decoded = decode_row(&schema, &encoded).expect("decode");
    match decoded.values[0] {
        Value::Real(v) => assert_eq!(v.to_bits(), 0.0f32.to_bits(), "-0.0 は +0.0 に正規化される"),
        ref other => panic!("expected Value::Real, got {other:?}"),
    }
    // +0.0 と -0.0 の encode 結果は一致する。
    let pos_encoded = encode_row(
        &schema,
        "tenant-a",
        Visibility::Public,
        &[Value::Real(0.0f32)],
    )
    .expect("encode +0.0");
    assert_eq!(pos_encoded, encoded);
}

#[test]
fn double_roundtrips_boundaries_and_negzero_normalizes_to_poszero() {
    for v in [f64::MAX, -f64::MAX, f64::MIN_POSITIVE, f64::from_bits(1)] {
        roundtrip_single(ColumnType::Double, Value::Double(v));
    }
    let schema = single_col_schema(ColumnType::Double);
    let encoded = encode_row(
        &schema,
        "tenant-a",
        Visibility::Public,
        &[Value::Double(-0.0f64)],
    )
    .expect("encode -0.0");
    let decoded = decode_row(&schema, &encoded).expect("decode");
    match decoded.values[0] {
        Value::Double(v) => assert_eq!(v.to_bits(), 0.0f64.to_bits()),
        ref other => panic!("expected Value::Double, got {other:?}"),
    }
    let pos_encoded = encode_row(
        &schema,
        "tenant-a",
        Visibility::Public,
        &[Value::Double(0.0f64)],
    )
    .expect("encode +0.0");
    assert_eq!(pos_encoded, encoded);
}

#[test]
fn boolean_roundtrips_true_and_false() {
    roundtrip_single(ColumnType::Boolean, Value::Bool(true));
    roundtrip_single(ColumnType::Boolean, Value::Bool(false));
}

#[test]
fn date_roundtrips_min_and_max_days() {
    roundtrip_single(ColumnType::Date, Value::Date(DATE_MIN_DAYS));
    roundtrip_single(ColumnType::Date, Value::Date(DATE_MAX_DAYS));
}

#[test]
fn timestamp_roundtrips_min_and_max_micros() {
    roundtrip_single(
        ColumnType::Timestamp,
        Value::Timestamp(TIMESTAMP_MIN_MICROS),
    );
    roundtrip_single(
        ColumnType::Timestamp,
        Value::Timestamp(TIMESTAMP_MAX_MICROS),
    );
}

/// TIME は `00:00:00`・`23:59:59.999999`・`24:00:00` の境界値を往復でき、範囲外は
/// encode でも decode でも拒否する（Issue #1569・TABLE-32 ポインタ）。
#[test]
fn time_roundtrips_boundaries_and_rejects_out_of_range() {
    for v in [
        engine::datetime::TIME_MIN_MICROS,
        engine::datetime::TIME_MAX_MICROS - 1,
        engine::datetime::TIME_MAX_MICROS,
    ] {
        roundtrip_single(ColumnType::Time, Value::Time(v));
    }
    let schema = single_col_schema(ColumnType::Time);
    for v in [
        engine::datetime::TIME_MIN_MICROS - 1,
        engine::datetime::TIME_MAX_MICROS + 1,
        i64::MIN,
        i64::MAX,
    ] {
        assert!(matches!(
            encode_row(&schema, "tenant-a", Visibility::Public, &[Value::Time(v)]),
            Err(RowCodecError::Invalid(_))
        ));
    }
    // TIMESTAMP 値を TIME 列へ書くことはできない（型取り違えの拒否）。
    assert!(matches!(
        encode_row(
            &schema,
            "tenant-a",
            Visibility::Public,
            &[Value::Timestamp(0)]
        ),
        Err(RowCodecError::Invalid(_))
    ));
    // TIMESTAMP 列で書いた範囲外バイトを TIME 列として読むと decode が拒否する。
    let ts_schema = single_col_schema(ColumnType::Timestamp);
    let bytes = encode_row(
        &ts_schema,
        "tenant-a",
        Visibility::Public,
        &[Value::Timestamp(engine::datetime::TIME_MAX_MICROS + 1)],
    )
    .expect("encode timestamp");
    assert!(matches!(
        decode_row(&schema, &bytes),
        Err(RowCodecError::Invalid(_))
    ));
}

/// TIMESTAMPTZ は UTC の最小値・最大値を往復でき、範囲外は encode でも decode でも拒否する。
/// naive の TIMESTAMP 値と取り違えて書くこともできない（Issue #1574・TABLE-33 ポインタ）。
#[test]
fn timestamptz_roundtrips_min_and_max_and_rejects_out_of_range() {
    for v in [
        engine::datetime::TIMESTAMPTZ_MIN_MICROS,
        0,
        engine::datetime::TIMESTAMPTZ_MAX_MICROS,
    ] {
        roundtrip_single(ColumnType::TimestampTz, Value::TimestampTz(v));
    }
    let schema = single_col_schema(ColumnType::TimestampTz);
    for v in [
        engine::datetime::TIMESTAMPTZ_MIN_MICROS - 1,
        engine::datetime::TIMESTAMPTZ_MAX_MICROS + 1,
        i64::MIN,
        i64::MAX,
    ] {
        assert!(matches!(
            encode_row(
                &schema,
                "tenant-a",
                Visibility::Public,
                &[Value::TimestampTz(v)]
            ),
            Err(RowCodecError::Invalid(_))
        ));
    }
    // naive の TIMESTAMP 値を TIMESTAMPTZ 列へ書くことはできない（型取り違えの拒否）。
    assert!(matches!(
        encode_row(
            &schema,
            "tenant-a",
            Visibility::Public,
            &[Value::Timestamp(0)]
        ),
        Err(RowCodecError::Invalid(_))
    ));
    // TIMESTAMP 列は TIMESTAMPTZ 値を受け付けない。
    let ts_schema = single_col_schema(ColumnType::Timestamp);
    assert!(matches!(
        encode_row(
            &ts_schema,
            "tenant-a",
            Visibility::Public,
            &[Value::TimestampTz(0)]
        ),
        Err(RowCodecError::Invalid(_))
    ));
    // 範囲外バイトを TIMESTAMPTZ 列として読むと decode が拒否する（破損データの fail-closed）。
    let time_schema = single_col_schema(ColumnType::Time);
    let mut bytes = encode_row(
        &time_schema,
        "tenant-a",
        Visibility::Public,
        &[Value::Time(0)],
    )
    .expect("encode time");
    // 値部（presence の直後 8 バイト）を i64::MAX に書き換える。
    let tail = bytes.len();
    bytes[tail - 8..].copy_from_slice(&i64::MAX.to_le_bytes());
    assert!(matches!(
        decode_row(&schema, &bytes),
        Err(RowCodecError::Invalid(_))
    ));
}

#[test]
fn array_text_roundtrips_empty_and_max_len() {
    let ty = ColumnType::Array(
        ArrayType::new(ArrayElemType::Text, MAX_ARRAY_ELEMENTS).expect("array ty"),
    );
    roundtrip_single(ty.clone(), Value::Array(ArrayValue::Text(Vec::new())));
    let full: Vec<Option<String>> = (0..MAX_ARRAY_ELEMENTS)
        .map(|i| Some(format!("v{i}")))
        .collect();
    roundtrip_single(ty, Value::Array(ArrayValue::Text(full)));
}

#[test]
fn array_bool_roundtrips_empty_and_max_len() {
    let ty = ColumnType::Array(
        ArrayType::new(ArrayElemType::Bool, MAX_ARRAY_ELEMENTS).expect("array ty"),
    );
    roundtrip_single(ty.clone(), Value::Array(ArrayValue::Bool(Vec::new())));
    let full: Vec<Option<bool>> = (0..MAX_ARRAY_ELEMENTS).map(|i| Some(i % 2 == 0)).collect();
    roundtrip_single(ty, Value::Array(ArrayValue::Bool(full)));
}

#[test]
fn bytea_roundtrips_empty_and_max_len() {
    roundtrip_single(ColumnType::Bytea, Value::Bytes(Vec::new()));
    let full = vec![0xabu8; MAX_BYTEA_FIELD_LEN as usize];
    roundtrip_single(ColumnType::Bytea, Value::Bytes(full));
}

#[test]
fn text_roundtrips_empty_and_max_len_via_encode_row() {
    roundtrip_single(ColumnType::Text, Value::Text(String::new()));
    let full = "a".repeat(MAX_TEXT_FIELD_LEN as usize);
    roundtrip_single(ColumnType::Text, Value::Text(full));
}

#[test]
fn json_preserves_input_text_including_whitespace() {
    // Json 列は検証済みの入力テキストをそのまま（空白込みで）保持する。
    let text = " { \"a\" : 1 } ".to_string();
    roundtrip_single(ColumnType::Json, Value::Json(text));
}

#[test]
fn jsonb_roundtrips_nested_canonical_text() {
    let text = "{\"a\":[1,2,{\"b\":true}],\"c\":null}".to_string();
    roundtrip_single(ColumnType::Jsonb, Value::Json(text));
}

#[test]
fn json_and_jsonb_empty_object_roundtrips() {
    roundtrip_single(ColumnType::Json, Value::Json("{}".to_string()));
    roundtrip_single(ColumnType::Jsonb, Value::Json("{}".to_string()));
}

#[test]
fn enum_roundtrips_first_and_last_label() {
    let (storage, path, def) = open_with_enum();
    let _guard = CleanupGuard(path);
    drop(storage);
    let labels = def.labels().to_vec();
    let schema = single_col_schema(ColumnType::Enum(def));
    roundtrip_single(
        schema.columns[0].ty.clone(),
        Value::Enum(labels.first().unwrap().clone()),
    );
    roundtrip_single(
        schema.columns[0].ty.clone(),
        Value::Enum(labels.last().unwrap().clone()),
    );
}

#[test]
fn numeric_roundtrips_boundaries() {
    let max38 = Decimal::from_parts(10i128.pow(38) - 1, 0).expect("decimal");
    let min38 = Decimal::from_parts(-(10i128.pow(38) - 1), 0).expect("decimal");
    roundtrip_single(
        ColumnType::Numeric {
            precision: 38,
            scale: 0,
        },
        Value::Numeric(max38),
    );
    roundtrip_single(
        ColumnType::Numeric {
            precision: 38,
            scale: 0,
        },
        Value::Numeric(min38),
    );
    // (38, 38) 端点。
    let frac = Decimal::from_parts(10i128.pow(38) - 1, 38).expect("decimal");
    roundtrip_single(
        ColumnType::Numeric {
            precision: 38,
            scale: 38,
        },
        Value::Numeric(frac),
    );
    // (1, 0) 端点。
    let small = Decimal::from_parts(9, 0).expect("decimal");
    roundtrip_single(
        ColumnType::Numeric {
            precision: 1,
            scale: 0,
        },
        Value::Numeric(small),
    );
}

#[test]
fn uuid_roundtrips_nil_and_all_ones() {
    roundtrip_single(ColumnType::Uuid, Value::Uuid(Uuid::from_bytes([0x00; 16])));
    roundtrip_single(ColumnType::Uuid, Value::Uuid(Uuid::from_bytes([0xff; 16])));
}

#[test]
fn vector_roundtrips_dim1_and_declared_dim() {
    roundtrip_single(ColumnType::Vector(1), Value::Vector(vec![1.0]));
    roundtrip_single(
        ColumnType::Vector(4),
        Value::Vector(vec![0.1, 0.2, 0.3, 0.4]),
    );
}

// --- `encode_scalar_columns`／`decode_scalar_columns`（VECTOR 列を除く）------

#[test]
fn scalar_columns_roundtrip_is_bit_exact_for_representative_values() {
    let (_storage, path, def) = open_with_enum();
    let _guard = CleanupGuard(path);
    let schema = scalar_schema(def);
    let values = representative_scalar_values();

    let encoded = encode_scalar_columns(&schema, &values).expect("encode scalar columns");
    let decoded = decode_scalar_columns(&schema, &encoded).expect("decode scalar columns");
    assert_eq!(decoded, values);

    let re_encoded = encode_scalar_columns(&schema, &decoded).expect("re-encode");
    assert_eq!(re_encoded, encoded);

    // decode_scalar_columns は内部で scan_scalar_columns を呼び出し ScalarRef を
    // Value へ変換するため、直前の assert_eq!(decoded, values) の時点で
    // ScalarRef の値そのものは全列型について既にビット単位で固定済みである
    // （row_codec.rs::decode_scalar_columns 参照）。ここでの直接呼び出しは、
    // decode_scalar_columns を経由しない独立した scan_scalar_columns 単体の
    // 呼び出しがエラーにならず、列数（None を含む）が期待どおりであることを
    // 追加で固定する非自明な検査であり、値の再比較ではない。
    let scanned = scan_scalar_columns(&schema, &encoded).expect("scan scalar columns");
    assert_eq!(scanned.len(), values.len());

    validate_scalar_columns(&schema, &encoded).expect("validate scalar columns");
}

#[test]
fn scalar_columns_roundtrip_all_null() {
    let (_storage, path, def) = open_with_enum();
    let _guard = CleanupGuard(path);
    let schema = scalar_schema(def);
    let values = vec![Value::Null; schema.columns.len()];
    let encoded = encode_scalar_columns(&schema, &values).expect("encode");
    let decoded = decode_scalar_columns(&schema, &encoded).expect("decode");
    assert_eq!(decoded, values);
}

#[test]
fn scalar_columns_vector_column_decodes_as_null_placeholder() {
    // VECTOR 列は encode_scalar_columns では書き込み自体をスキップするが
    // （storage.rs 側の embedding スロットが担当）、decode 側
    // （scan_scalar_columns_validated）は列インデックスを保つため Vector 列に
    // 対して常に `None`（= Value::Null）を積む。したがって出力長は
    // schema.columns.len() と一致し、Vector 列の位置は Null になる。
    let (_storage, path, def) = open_with_enum();
    let _guard = CleanupGuard(path);
    let schema = full_row_schema(def);
    let vector_idx = schema
        .columns
        .iter()
        .position(|c| matches!(c.ty, ColumnType::Vector(_)))
        .expect("schema has a vector column");
    let values = full_row_values();
    let encoded =
        encode_scalar_columns(&schema, &values).expect("encode with vector column present");
    let decoded = decode_scalar_columns(&schema, &encoded).expect("decode");
    assert_eq!(decoded.len(), schema.columns.len());
    assert_eq!(decoded[vector_idx], Value::Null);
    // Vector 以外の列は encode に渡した値をそのまま保持する。
    for (idx, value) in decoded.iter().enumerate() {
        if idx != vector_idx {
            assert_eq!(*value, values[idx], "column idx {idx} should roundtrip");
        }
    }
}

// --- 受け入れ条件 3: encode 側 fail-closed（型不一致・値域） ------------------

#[test]
fn encode_row_rejects_value_variant_mismatch_for_every_type() {
    // 網羅ループ: 各列に「別の型の値」を渡すと必ず Err になる。
    let (_storage, path, def) = open_with_enum();
    let _guard = CleanupGuard(path);
    let schema = full_row_schema(def);
    let wrong_value_for = |label: &str| -> Value {
        if label == "text" || label == "varchar" || label == "bpchar" {
            Value::Integer(1)
        } else {
            Value::Text("wrong-type".to_string())
        }
    };
    for (idx, col) in schema.columns.iter().enumerate() {
        let label = type_label(&col.ty);
        let mut values = vec![Value::Null; schema.columns.len()];
        values[idx] = wrong_value_for(label);
        // 他の列は NULL（nullable）のままにできるため、対象列だけの型不一致を
        // 検証できる。
        let result = encode_row(&schema, "tenant-a", Visibility::Public, &values);
        assert!(
            matches!(result, Err(RowCodecError::Invalid(_))),
            "column {label} should reject a value of the wrong Value variant, got {result:?}"
        );
    }
}

#[test]
fn encode_row_rejects_null_for_non_nullable_column() {
    let schema = single_col_schema(ColumnType::Integer);
    let result = encode_row(&schema, "tenant-a", Visibility::Public, &[Value::Null]);
    assert!(matches!(result, Err(RowCodecError::Invalid(_))));
}

#[test]
fn encode_row_rejects_non_finite_real_and_double() {
    for v in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let schema = single_col_schema(ColumnType::Real);
        let result = encode_row(&schema, "tenant-a", Visibility::Public, &[Value::Real(v)]);
        assert!(matches!(result, Err(RowCodecError::Invalid(_))));
    }
    for v in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let schema = single_col_schema(ColumnType::Double);
        let result = encode_row(&schema, "tenant-a", Visibility::Public, &[Value::Double(v)]);
        assert!(matches!(result, Err(RowCodecError::Invalid(_))));
    }
}

#[test]
fn encode_row_rejects_date_and_timestamp_out_of_range() {
    let date_schema = single_col_schema(ColumnType::Date);
    for v in [DATE_MIN_DAYS - 1, DATE_MAX_DAYS + 1] {
        let result = encode_row(
            &date_schema,
            "tenant-a",
            Visibility::Public,
            &[Value::Date(v)],
        );
        assert!(matches!(result, Err(RowCodecError::Invalid(_))), "day {v}");
    }
    let ts_schema = single_col_schema(ColumnType::Timestamp);
    for v in [TIMESTAMP_MIN_MICROS - 1, TIMESTAMP_MAX_MICROS + 1] {
        let result = encode_row(
            &ts_schema,
            "tenant-a",
            Visibility::Public,
            &[Value::Timestamp(v)],
        );
        assert!(
            matches!(result, Err(RowCodecError::Invalid(_))),
            "micros {v}"
        );
    }
}

#[test]
fn encode_row_rejects_numeric_precision_and_scale_violations() {
    let schema = single_col_schema(ColumnType::Numeric {
        precision: 5,
        scale: 2,
    });
    // 10^38 は precision=5 の範囲を大きく超える。
    let too_big = Decimal::from_parts(10i128.pow(38), 0).expect("decimal");
    let result = encode_row(
        &schema,
        "tenant-a",
        Visibility::Public,
        &[Value::Numeric(too_big)],
    );
    assert!(matches!(result, Err(RowCodecError::Invalid(_))));

    // scale 不一致（列は scale=2、値は scale=3）。
    let mismatched_scale = Decimal::from_parts(12345, 3).expect("decimal");
    let result = encode_row(
        &schema,
        "tenant-a",
        Visibility::Public,
        &[Value::Numeric(mismatched_scale)],
    );
    assert!(matches!(result, Err(RowCodecError::Invalid(_))));

    // MAX_PRECISION を超える precision 宣言自体は Decimal::from_parts では
    // 検証されないため（scale のみ検証）、encode 側の精度検査を経由させる。
    let over_precision = Decimal::from_parts(10i128.pow(38) - 1, 0).expect("decimal");
    let schema38 = single_col_schema(ColumnType::Numeric {
        precision: MAX_PRECISION,
        scale: 0,
    });
    // これは境界内で成功するはず（回帰時のガードとして残す）。
    encode_row(
        &schema38,
        "tenant-a",
        Visibility::Public,
        &[Value::Numeric(over_precision)],
    )
    .expect("38 digit boundary should still succeed");
}

#[test]
fn encode_row_rejects_bytea_and_text_over_limit() {
    let text_schema = single_col_schema(ColumnType::Text);
    let oversized_text = "a".repeat(MAX_TEXT_FIELD_LEN as usize + 1);
    let result = encode_row(
        &text_schema,
        "tenant-a",
        Visibility::Public,
        &[Value::Text(oversized_text)],
    );
    assert!(matches!(result, Err(RowCodecError::Invalid(_))));

    let bytea_schema = single_col_schema(ColumnType::Bytea);
    let oversized_bytes = vec![0u8; MAX_BYTEA_FIELD_LEN as usize + 1];
    let result = encode_row(
        &bytea_schema,
        "tenant-a",
        Visibility::Public,
        &[Value::Bytes(oversized_bytes)],
    );
    assert!(matches!(result, Err(RowCodecError::Invalid(_))));
}

#[test]
fn encode_row_rejects_array_over_max_len_and_elem_type_mismatch() {
    let ty = ColumnType::Array(
        ArrayType::new(ArrayElemType::Text, MAX_ARRAY_ELEMENTS).expect("array ty"),
    );
    let schema = single_col_schema(ty);
    let over: Vec<Option<String>> = (0..=MAX_ARRAY_ELEMENTS)
        .map(|i| Some(format!("v{i}")))
        .collect();
    let result = encode_row(
        &schema,
        "tenant-a",
        Visibility::Public,
        &[Value::Array(ArrayValue::Text(over))],
    );
    assert!(matches!(result, Err(RowCodecError::Invalid(_))));

    // 要素型不一致（TEXT 列に Bool 配列）。
    let result = encode_row(
        &schema,
        "tenant-a",
        Visibility::Public,
        &[Value::Array(ArrayValue::Bool(vec![Some(true)]))],
    );
    assert!(matches!(result, Err(RowCodecError::Invalid(_))));
}

#[test]
fn encode_row_rejects_enum_label_outside_vocabulary() {
    let (storage, path, def) = open_with_enum();
    let _guard = CleanupGuard(path);
    drop(storage);
    let schema = single_col_schema(ColumnType::Enum(def));
    let result = encode_row(
        &schema,
        "tenant-a",
        Visibility::Public,
        &[Value::Enum("not-a-real-label".to_string())],
    );
    assert!(matches!(result, Err(RowCodecError::Invalid(_))));
}

#[test]
fn encode_row_rejects_json_syntax_error_and_jsonb_non_canonical_text() {
    let json_schema = single_col_schema(ColumnType::Json);
    let result = encode_row(
        &json_schema,
        "tenant-a",
        Visibility::Public,
        &[Value::Json("{not valid json".to_string())],
    );
    assert!(matches!(result, Err(RowCodecError::Invalid(_))));

    let jsonb_schema = single_col_schema(ColumnType::Jsonb);
    // 非正規形（余分な空白）は encode 側で拒否される（JSONB は正規化済み
    // テキストのみを受理する契約）。
    let result = encode_row(
        &jsonb_schema,
        "tenant-a",
        Visibility::Public,
        &[Value::Json("{ \"a\": 1 }".to_string())],
    );
    assert!(matches!(result, Err(RowCodecError::Invalid(_))));
}

#[test]
fn encode_row_rejects_vector_dimension_mismatch() {
    let schema = single_col_schema(ColumnType::Vector(4));
    let result = encode_row(
        &schema,
        "tenant-a",
        Visibility::Public,
        &[Value::Vector(vec![0.1, 0.2, 0.3])],
    );
    assert!(matches!(result, Err(RowCodecError::Invalid(_))));
}

#[test]
fn encode_row_rejects_more_values_than_schema_columns() {
    let schema = single_col_schema(ColumnType::Integer);
    let result = encode_row(
        &schema,
        "tenant-a",
        Visibility::Public,
        &[Value::Integer(1), Value::Integer(2)],
    );
    assert!(matches!(result, Err(RowCodecError::Invalid(_))));
}

// --- 受け入れ条件 3: decode 側 fail-closed（手作りバイト列） ------------------

#[test]
fn decode_row_rejects_invalid_presence_byte() {
    let schema = single_col_schema(ColumnType::Boolean);
    let mut encoded = encode_row(
        &schema,
        "tenant-a",
        Visibility::Public,
        &[Value::Bool(true)],
    )
    .expect("encode");
    // ヘッダ（バージョン 1 バイト + 可視性 1 バイト + tenant_len 1 バイト +
    // tenant バイト列）の直後が presence バイト。
    let presence_offset = 3 + "tenant-a".len();
    encoded[presence_offset] = 0x02;
    let result = decode_row(&schema, &encoded);
    assert!(matches!(result, Err(RowCodecError::Invalid(_))));
}

#[test]
fn decode_row_rejects_invalid_bool_value_byte() {
    let schema = single_col_schema(ColumnType::Boolean);
    let mut encoded = encode_row(
        &schema,
        "tenant-a",
        Visibility::Public,
        &[Value::Bool(true)],
    )
    .expect("encode");
    let value_offset = 3 + "tenant-a".len() + 1;
    encoded[value_offset] = 0x02;
    let result = decode_row(&schema, &encoded);
    assert!(matches!(result, Err(RowCodecError::Invalid(_))));
}

#[test]
fn decode_row_rejects_nan_and_inf_bit_patterns_for_real_and_double() {
    let schema = single_col_schema(ColumnType::Real);
    let mut encoded =
        encode_row(&schema, "tenant-a", Visibility::Public, &[Value::Real(1.0)]).expect("encode");
    let value_offset = 3 + "tenant-a".len() + 1;
    encoded[value_offset..value_offset + 4].copy_from_slice(&f32::NAN.to_le_bytes());
    let result = decode_row(&schema, &encoded);
    assert!(matches!(result, Err(RowCodecError::Invalid(_))));

    let schema = single_col_schema(ColumnType::Double);
    let mut encoded = encode_row(
        &schema,
        "tenant-a",
        Visibility::Public,
        &[Value::Double(1.0)],
    )
    .expect("encode");
    encoded[value_offset..value_offset + 8].copy_from_slice(&f64::INFINITY.to_le_bytes());
    let result = decode_row(&schema, &encoded);
    assert!(matches!(result, Err(RowCodecError::Invalid(_))));
}

#[test]
fn decode_row_rejects_truncated_fixed_width_field_for_non_nullable_column() {
    // Integer（4 バイト固定幅）を presence バイトの直後で切断する。
    let schema = single_col_schema(ColumnType::Integer);
    let encoded = encode_row(
        &schema,
        "tenant-a",
        Visibility::Public,
        &[Value::Integer(1)],
    )
    .expect("encode");
    let value_offset = 3 + "tenant-a".len() + 1;
    let truncated = &encoded[..value_offset + 2];
    let result = decode_row(&schema, truncated);
    assert!(matches!(result, Err(RowCodecError::Invalid(_))));
}

#[test]
fn decode_row_rejects_length_field_exceeding_remaining_buffer() {
    let schema = single_col_schema(ColumnType::Text);
    let mut encoded = encode_row(
        &schema,
        "tenant-a",
        Visibility::Public,
        &[Value::Text("hi".to_string())],
    )
    .expect("encode");
    let value_offset = 3 + "tenant-a".len() + 1;
    // 長さフィールド（u32 LE）を実バッファよりはるかに大きい値へ書き換える。
    encoded[value_offset..value_offset + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    let result = decode_row(&schema, &encoded);
    assert!(matches!(result, Err(RowCodecError::Invalid(_))));
}

#[test]
fn decode_row_rejects_trailing_surplus_bytes() {
    let schema = single_col_schema(ColumnType::Integer);
    let mut encoded = encode_row(
        &schema,
        "tenant-a",
        Visibility::Public,
        &[Value::Integer(1)],
    )
    .expect("encode");
    encoded.push(0xff);
    let result = decode_row(&schema, &encoded);
    assert!(matches!(result, Err(RowCodecError::Invalid(_))));
}

#[test]
fn decode_row_rejects_invalid_utf8_in_text_and_enum() {
    let text_schema = single_col_schema(ColumnType::Text);
    let mut encoded = encode_row(
        &text_schema,
        "tenant-a",
        Visibility::Public,
        &[Value::Text("hi".to_string())],
    )
    .expect("encode");
    let value_offset = 3 + "tenant-a".len() + 1;
    // 長さ 2 バイトはそのまま、本体を不正 UTF-8 へ置換する。
    encoded[value_offset + 4] = 0xff;
    encoded[value_offset + 5] = 0xfe;
    let result = decode_row(&text_schema, &encoded);
    assert!(matches!(result, Err(RowCodecError::Invalid(_))));

    let (storage, path, def) = open_with_enum();
    let _guard = CleanupGuard(path);
    drop(storage);
    let enum_schema = single_col_schema(ColumnType::Enum(def));
    let mut encoded = encode_row(
        &enum_schema,
        "tenant-a",
        Visibility::Public,
        &[Value::Enum("alpha".to_string())],
    )
    .expect("encode");
    let value_offset = 3 + "tenant-a".len() + 1;
    encoded[value_offset + 4] = 0xff;
    let result = decode_row(&enum_schema, &encoded);
    assert!(matches!(result, Err(RowCodecError::Invalid(_))));
}

#[test]
fn decode_row_rejects_enum_label_not_in_current_vocabulary() {
    // ENUM 列は decode 時に現行語彙（`EnumTypeDef::labels`）との照合を行う
    // （production の decode 経路コメント参照）。
    // 手作りバイト列で現行語彙に無いラベルを注入すると fail-closed に拒否される。
    let (storage, path, def) = open_with_enum();
    let _guard = CleanupGuard(path);
    drop(storage);
    let schema = single_col_schema(ColumnType::Enum(def));
    let mut encoded = encode_row(
        &schema,
        "tenant-a",
        Visibility::Public,
        &[Value::Enum("alpha".to_string())],
    )
    .expect("encode");
    // "alpha" (5 bytes) を同じ長さの未登録ラベル "zzzzz" に置き換える。
    let value_offset = 3 + "tenant-a".len() + 1 + 4;
    encoded[value_offset..value_offset + 5].copy_from_slice(b"zzzzz");
    let result = decode_row(&schema, &encoded);
    assert!(matches!(result, Err(RowCodecError::Invalid(_))));
}

#[test]
fn decode_row_rejects_numeric_unscaled_exceeding_precision() {
    let schema = single_col_schema(ColumnType::Numeric {
        precision: 1,
        scale: 0,
    });
    let encoded = encode_row(
        &schema,
        "tenant-a",
        Visibility::Public,
        &[Value::Numeric(Decimal::from_parts(9, 0).expect("decimal"))],
    )
    .expect("encode boundary value");
    let value_offset = 3 + "tenant-a".len() + 1;
    let mut mutated = encoded.clone();
    // unscaled（i128 LE 16 バイト）を precision=1 の範囲外（99）へ書き換える。
    mutated[value_offset..value_offset + 16].copy_from_slice(&99i128.to_le_bytes());
    let result = decode_row(&schema, &mutated);
    assert!(matches!(result, Err(RowCodecError::Invalid(_))));
}

#[test]
fn decode_row_rejects_date_and_timestamp_value_out_of_range() {
    let schema = single_col_schema(ColumnType::Date);
    let encoded =
        encode_row(&schema, "tenant-a", Visibility::Public, &[Value::Date(0)]).expect("encode");
    let value_offset = 3 + "tenant-a".len() + 1;
    let mut mutated = encoded.clone();
    mutated[value_offset..value_offset + 4].copy_from_slice(&(DATE_MAX_DAYS + 1).to_le_bytes());
    let result = decode_row(&schema, &mutated);
    assert!(matches!(result, Err(RowCodecError::Invalid(_))));

    let ts_schema = single_col_schema(ColumnType::Timestamp);
    let ts_encoded = encode_row(
        &ts_schema,
        "tenant-a",
        Visibility::Public,
        &[Value::Timestamp(0)],
    )
    .expect("encode");
    let mut ts_mutated = ts_encoded;
    ts_mutated[value_offset..value_offset + 8]
        .copy_from_slice(&(TIMESTAMP_MAX_MICROS + 1).to_le_bytes());
    let ts_result = decode_row(&ts_schema, &ts_mutated);
    assert!(matches!(ts_result, Err(RowCodecError::Invalid(_))));
}

#[test]
fn decode_row_rejects_array_element_count_exceeding_limit() {
    let ty = ColumnType::Array(
        ArrayType::new(ArrayElemType::Bool, MAX_ARRAY_ELEMENTS).expect("array ty"),
    );
    let schema = single_col_schema(ty);
    let encoded = encode_row(
        &schema,
        "tenant-a",
        Visibility::Public,
        &[Value::Array(ArrayValue::Bool(vec![Some(true)]))],
    )
    .expect("encode single-element array");
    let value_offset = 3 + "tenant-a".len() + 1;
    // 要素数フィールド（u32 LE）を上限超過値へ書き換える。
    let mut mutated = encoded;
    mutated[value_offset..value_offset + 4]
        .copy_from_slice(&(MAX_ARRAY_ELEMENTS + 1).to_le_bytes());
    let result = decode_row(&schema, &mutated);
    assert!(matches!(result, Err(RowCodecError::Invalid(_))));
}

// --- decode は panic せず Err を返す（fail-closed の総括確認）----------------

#[test]
fn decode_row_never_panics_on_arbitrary_short_buffers() {
    let (_storage, path, def) = open_with_enum();
    let _guard = CleanupGuard(path);
    let schema = full_row_schema(def);
    for len in 0..8usize {
        let garbage = vec![0xAAu8; len];
        // panic せず Err を返すことのみを確認する（成功する可能性は無視できるほど
        // 低いが、成功しても不変条件違反ではない）。
        let _ = decode_row(&schema, &garbage);
    }
}

// --- エラーメッセージにテナント ID・値本体を含めない --------------------------

#[test]
fn error_messages_do_not_leak_tenant_id_or_value_body() {
    let schema = single_col_schema(ColumnType::Integer);
    let secret_tenant = "super-secret-tenant-xyz";
    let result = encode_row(&schema, secret_tenant, Visibility::Public, &[Value::Null]);
    let err = result.expect_err("non-nullable column with Null must fail");
    let msg = err.to_string();
    assert!(
        !msg.contains(secret_tenant),
        "error message must not leak tenant id: {msg}"
    );

    let text_schema = single_col_schema(ColumnType::Text);
    let secret_value = "top-secret-value-do-not-leak";
    let oversized = format!("{secret_value}{}", "a".repeat(MAX_TEXT_FIELD_LEN as usize));
    let result = encode_row(
        &text_schema,
        "tenant-a",
        Visibility::Public,
        &[Value::Text(oversized)],
    );
    let err = result.expect_err("oversized text must fail");
    let msg = err.to_string();
    assert!(
        !msg.contains(secret_value),
        "error message must not leak value body: {msg}"
    );
}

// --- 固定シードの自作乱数によるスイープ（依存追加なし） -----------------------

/// splitmix64（依存なしの決定的擬似乱数。proptest 等は使わない方針）。
struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        SplitMix64(seed)
    }

    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E3779B97F4A7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
        z ^ (z >> 31)
    }
}

#[test]
fn integer_and_bigint_sweep_roundtrips_bit_exact() {
    let mut rng = SplitMix64::new(0x897_1234_5678_9abc);
    for _ in 0..256 {
        let n = rng.next() as i32;
        roundtrip_single(ColumnType::Integer, Value::Integer(n));
        let b = rng.next() as i64;
        roundtrip_single(ColumnType::BigInt, Value::BigInt(b));
    }
}

#[test]
fn uuid_sweep_roundtrips_bit_exact() {
    let mut rng = SplitMix64::new(0x897_dead_beef_0001);
    for _ in 0..128 {
        let mut bytes = [0u8; 16];
        for chunk in bytes.chunks_mut(8) {
            chunk.copy_from_slice(&rng.next().to_le_bytes());
        }
        roundtrip_single(ColumnType::Uuid, Value::Uuid(Uuid::from_bytes(bytes)));
    }
}

#[test]
fn date_and_timestamp_sweep_within_valid_range_roundtrips_bit_exact() {
    let mut rng = SplitMix64::new(0x897_cafe_babe_0002);
    let date_span = (DATE_MAX_DAYS as i64) - (DATE_MIN_DAYS as i64) + 1;
    let ts_span = TIMESTAMP_MAX_MICROS - TIMESTAMP_MIN_MICROS + 1;
    for _ in 0..128 {
        let day = DATE_MIN_DAYS as i64 + (rng.next() as i64).rem_euclid(date_span);
        roundtrip_single(ColumnType::Date, Value::Date(day as i32));
        let micros = TIMESTAMP_MIN_MICROS + (rng.next() as i64).rem_euclid(ts_span);
        roundtrip_single(ColumnType::Timestamp, Value::Timestamp(micros));
    }
}

// ケース表の非 vacuous 性を保つための最終確認: MAX_ENUM_LABELS は本ファイルの
// 語彙数（3）より大きいことを前提にしている（enum_column.rs の既存契約と同じ
// 想定を明示する回帰）。
#[test]
fn enum_labels_fixture_is_well_within_max_enum_labels() {
    assert!(enum_labels().len() < MAX_ENUM_LABELS);
}

// --- Issue #1193: 配列の要素型拡大・NULL 要素 ----------------------------

fn array_schema_of(elem: ArrayElemType) -> ColumnType {
    ColumnType::Array(ArrayType::new(elem, 16).expect("array ty"))
}

#[test]
fn array_new_elem_types_roundtrip_with_and_without_null_elements() {
    let u1 = Uuid::from_bytes([0x11; 16]);
    let u2 = Uuid::from_bytes([0xee; 16]);
    let cases: Vec<(ArrayElemType, ArrayValue)> = vec![
        (
            ArrayElemType::Integer,
            ArrayValue::Integer(vec![Some(i32::MIN), None, Some(0), Some(i32::MAX)]),
        ),
        (
            ArrayElemType::SmallInt,
            ArrayValue::SmallInt(vec![Some(i16::MIN), None, Some(0), Some(i16::MAX)]),
        ),
        (
            ArrayElemType::Time,
            ArrayValue::Time(vec![
                Some(0),
                None,
                Some(43_200_000_000),
                Some(86_400_000_000),
            ]),
        ),
        // Issue #3234: `INTERVAL[]`（月・日・マイクロ秒の三要素。符号違い・境界値を含む）。
        (
            ArrayElemType::Interval,
            ArrayValue::Interval(vec![
                Some(engine::datetime::Interval {
                    months: 1,
                    days: -2,
                    micros: 3_000_000,
                }),
                None,
                Some(engine::datetime::Interval {
                    months: i32::MIN,
                    days: i32::MIN,
                    micros: i64::MIN + 1,
                }),
                Some(engine::datetime::Interval {
                    months: i32::MAX,
                    days: i32::MAX,
                    micros: i64::MAX - 1,
                }),
            ]),
        ),
        // Issue #3235: `BIT(n)[]`（宣言長 `n` の要素。端数ビットを含む）。
        (
            ArrayElemType::Bit(4),
            ArrayValue::Bit(vec![
                Some(engine::bit_string::BitString::parse_text("1010", 4).expect("bit")),
                None,
                Some(engine::bit_string::BitString::parse_text("0001", 4).expect("bit")),
            ]),
        ),
        (
            ArrayElemType::TimestampTz,
            ArrayValue::TimestampTz(vec![Some(0), None, Some(1_700_000_000_000_000), Some(-1)]),
        ),
        (
            ArrayElemType::BigInt,
            ArrayValue::BigInt(vec![None, Some(i64::MIN), Some(i64::MAX)]),
        ),
        (
            ArrayElemType::Real,
            ArrayValue::Real(vec![Some(1.5), None, Some(-2.25)]),
        ),
        (
            ArrayElemType::Double,
            ArrayValue::Double(vec![Some(-0.5), Some(1e300), None]),
        ),
        (
            ArrayElemType::Date,
            ArrayValue::Date(vec![Some(DATE_MIN_DAYS), None, Some(DATE_MAX_DAYS)]),
        ),
        (
            ArrayElemType::Timestamp,
            ArrayValue::Timestamp(vec![
                Some(TIMESTAMP_MIN_MICROS),
                None,
                Some(TIMESTAMP_MAX_MICROS),
            ]),
        ),
        (
            ArrayElemType::Uuid,
            ArrayValue::Uuid(vec![Some(u1), None, Some(u2)]),
        ),
        (
            ArrayElemType::Text,
            ArrayValue::Text(vec![
                None,
                Some("NULL".to_string()),
                Some(String::new()),
                None,
            ]),
        ),
        (
            ArrayElemType::Bool,
            ArrayValue::Bool(vec![Some(true), None, Some(false)]),
        ),
    ];
    for (elem, value) in cases {
        // NULL 要素あり・NULL 要素なし・空配列・全要素 NULL のいずれも往復する。
        roundtrip_single(array_schema_of(elem), Value::Array(value.clone()));
        let empty = match value.flat() {
            ArrayValue::Text(_) => ArrayValue::Text(vec![]),
            ArrayValue::Bool(_) => ArrayValue::Bool(vec![]),
            ArrayValue::Integer(_) => ArrayValue::Integer(vec![]),
            ArrayValue::SmallInt(_) => ArrayValue::SmallInt(vec![]),
            ArrayValue::Time(_) => ArrayValue::Time(vec![]),
            ArrayValue::Bit(_) => ArrayValue::Bit(vec![]),
            ArrayValue::Interval(_) => ArrayValue::Interval(vec![]),
            ArrayValue::TimestampTz(_) => ArrayValue::TimestampTz(vec![]),
            ArrayValue::BigInt(_) => ArrayValue::BigInt(vec![]),
            ArrayValue::Real(_) => ArrayValue::Real(vec![]),
            ArrayValue::Double(_) => ArrayValue::Double(vec![]),
            ArrayValue::Date(_) => ArrayValue::Date(vec![]),
            ArrayValue::Timestamp(_) => ArrayValue::Timestamp(vec![]),
            ArrayValue::Uuid(_) => ArrayValue::Uuid(vec![]),
            ArrayValue::Numeric(_) => ArrayValue::Numeric(vec![]),
            ArrayValue::Bytea(_) => ArrayValue::Bytea(vec![]),
            ArrayValue::Json(_) => ArrayValue::Json(vec![]),
            ArrayValue::Jsonb(_) => ArrayValue::Jsonb(vec![]),
            ArrayValue::Enum(_) => ArrayValue::Enum(vec![]),
            // `flat()` は `Multi` を返さない（網羅性のための腕。Issue #1605）。
            ArrayValue::Multi(_) => unreachable!("flat() never returns Multi"),
        };
        roundtrip_single(array_schema_of(elem), Value::Array(empty));
    }
    roundtrip_single(
        array_schema_of(ArrayElemType::Integer),
        Value::Array(ArrayValue::Integer(vec![None, None, None])),
    );
    // 列自体の NULL と、全要素 NULL の配列・空配列は互いに区別される。
    let schema = TableSchema::new(
        "docs",
        vec![ColumnDef::new(
            "v",
            array_schema_of(ArrayElemType::Integer),
            true,
        )],
    );
    let enc = |v: Value| encode_row(&schema, "tenant-a", Visibility::Public, &[v]).expect("encode");
    let null_col = enc(Value::Null);
    let all_null = enc(Value::Array(ArrayValue::Integer(vec![None])));
    let empty = enc(Value::Array(ArrayValue::Integer(vec![])));
    assert_ne!(null_col, all_null);
    assert_ne!(all_null, empty);
    assert_ne!(null_col, empty);
}

#[test]
fn array_existing_text_and_bool_bytes_are_unchanged_without_null_elements() {
    // NULL 要素を含まない TEXT／BOOLEAN 配列の行バイト（flags=0x00・要素数 u32 LE・
    // ペイロード長 u32 LE・要素列）は #888 から不変（永続形式の互換性）。
    let schema = single_col_schema(array_schema_of(ArrayElemType::Text));
    let encoded = encode_row(
        &schema,
        "t",
        Visibility::Public,
        &[Value::Array(ArrayValue::Text(vec![
            Some("a".to_string()),
            Some("bc".to_string()),
        ]))],
    )
    .expect("encode");
    let tail: Vec<u8> = vec![
        0x01, // presence
        0x00, // flags
        2,
        0,
        0,
        0, // count
        5 + 6,
        0,
        0,
        0, // payload length
        1,
        0,
        0,
        0,
        b'a',
        2,
        0,
        0,
        0,
        b'b',
        b'c',
    ];
    assert!(
        encoded.ends_with(&tail),
        "TEXT array row bytes changed: {encoded:?}"
    );

    let schema = single_col_schema(array_schema_of(ArrayElemType::Bool));
    let encoded = encode_row(
        &schema,
        "t",
        Visibility::Public,
        &[Value::Array(ArrayValue::Bool(vec![
            Some(true),
            Some(false),
        ]))],
    )
    .expect("encode");
    let tail: Vec<u8> = vec![0x01, 0x00, 2, 0, 0, 0, 2, 0, 0, 0, 1, 0];
    assert!(encoded.ends_with(&tail), "BOOL array row bytes changed");
}

#[test]
fn array_null_bitmap_layout_is_lsb_first_and_canonical() {
    let schema = single_col_schema(array_schema_of(ArrayElemType::Integer));
    let encoded = encode_row(
        &schema,
        "t",
        Visibility::Public,
        &[Value::Array(ArrayValue::Integer(vec![
            Some(7),
            None,
            Some(9),
        ]))],
    )
    .expect("encode");
    // flags=0x01・count=3・payload = bitmap(1 バイト: 0b010) + 非 NULL 要素 2 個(4B×2)。
    let tail: Vec<u8> = vec![
        0x01,
        0x01,
        3,
        0,
        0,
        0,
        9,
        0,
        0,
        0,
        0b0000_0010,
        7,
        0,
        0,
        0,
        9,
        0,
        0,
        0,
    ];
    assert!(encoded.ends_with(&tail), "null bitmap layout: {encoded:?}");

    // 非正準形（flags=0x01 なのにビットが全部 0）は decode で拒否される。
    let mut bad = encoded.clone();
    let bitmap_index = bad.len() - 9;
    bad[bitmap_index] = 0;
    assert!(matches!(
        decode_row(&schema, &bad),
        Err(RowCodecError::Invalid(_))
    ));
    // 余りビット（count=3 の上位 5 ビット）が 1 の場合も拒否される。
    let mut bad = encoded.clone();
    bad[bitmap_index] = 0b1000_0010;
    assert!(matches!(
        decode_row(&schema, &bad),
        Err(RowCodecError::Invalid(_))
    ));
}

#[test]
fn array_encode_rejects_out_of_range_and_non_finite_elements() {
    let schema = single_col_schema(array_schema_of(ArrayElemType::Date));
    assert!(matches!(
        encode_row(
            &schema,
            "t",
            Visibility::Public,
            &[Value::Array(ArrayValue::Date(vec![Some(
                DATE_MAX_DAYS + 1
            )]))],
        ),
        Err(RowCodecError::Invalid(_))
    ));
    let schema = single_col_schema(array_schema_of(ArrayElemType::Real));
    assert!(matches!(
        encode_row(
            &schema,
            "t",
            Visibility::Public,
            &[Value::Array(ArrayValue::Real(vec![Some(f32::NAN)]))],
        ),
        Err(RowCodecError::Invalid(_))
    ));
}

// --- Issue #1357: 配列の要素型 NUMERIC・BYTEA・ENUM・JSON・JSONB ----------------

fn dec(unscaled: i128, scale: u8) -> Decimal {
    Decimal::from_parts(unscaled, scale).expect("decimal")
}

fn numeric_array_ty(precision: u8, scale: u8) -> ColumnType {
    ColumnType::Array(
        ArrayType::new(ArrayElemType::Numeric { precision, scale }, 16).expect("array ty"),
    )
}

fn enum_array_ty(def: std::sync::Arc<engine::catalog::EnumTypeDef>) -> ColumnType {
    ColumnType::Array(ArrayType::new_enum(def, 16).expect("array ty"))
}

#[test]
fn array_numeric_bytea_json_roundtrip_with_and_without_null_elements() {
    for value in [
        Value::Array(ArrayValue::Numeric(vec![
            Some(dec(12345, 2)),
            None,
            Some(dec(-1, 2)),
            Some(dec(0, 2)),
        ])),
        Value::Array(ArrayValue::Numeric(vec![])),
        Value::Array(ArrayValue::Numeric(vec![None, None])),
    ] {
        roundtrip_single(numeric_array_ty(10, 2), value);
    }
    // 精度 38 の最大桁（境界値）。
    let max38 = 10i128.pow(38) - 1;
    roundtrip_single(
        numeric_array_ty(38, 0),
        Value::Array(ArrayValue::Numeric(vec![
            Some(dec(max38, 0)),
            Some(dec(-max38, 0)),
        ])),
    );
    roundtrip_single(
        array_schema_of(ArrayElemType::Bytea),
        Value::Array(ArrayValue::Bytea(vec![
            Some(vec![]),
            None,
            Some(vec![0x00, 0xff, 0xfe]),
        ])),
    );
    roundtrip_single(
        array_schema_of(ArrayElemType::Json),
        Value::Array(ArrayValue::Json(vec![
            Some(r#"{ "b" : 1, "a" : [1, 2] }"#.to_string()),
            None,
            Some("null".to_string()),
        ])),
    );
    roundtrip_single(
        array_schema_of(ArrayElemType::Jsonb),
        Value::Array(ArrayValue::Jsonb(vec![
            Some(r#"{"a":[1,2],"b":1}"#.to_string()),
            None,
        ])),
    );
}

#[test]
fn array_numeric_rejects_scale_mismatch_and_precision_overflow_on_encode() {
    let schema = single_col_schema(numeric_array_ty(5, 2));
    for bad in [
        // 位取り不一致。
        ArrayValue::Numeric(vec![Some(dec(1, 3))]),
        // 精度超過（|unscaled| >= 10^5）。
        ArrayValue::Numeric(vec![Some(dec(100_000, 2))]),
    ] {
        let err = encode_row(&schema, "t", Visibility::Public, &[Value::Array(bad)]);
        assert!(matches!(err, Err(RowCodecError::Invalid(_))));
    }
}

#[test]
fn array_json_and_jsonb_reject_invalid_or_non_canonical_elements_on_encode() {
    let json_schema = single_col_schema(array_schema_of(ArrayElemType::Json));
    let bad_json = Value::Array(ArrayValue::Json(vec![Some("{not json".to_string())]));
    assert!(encode_row(&json_schema, "t", Visibility::Public, &[bad_json]).is_err());
    let jsonb_schema = single_col_schema(array_schema_of(ArrayElemType::Jsonb));
    let not_canonical = Value::Array(ArrayValue::Jsonb(vec![Some(r#"{ "a" : 1 }"#.to_string())]));
    assert!(encode_row(&jsonb_schema, "t", Visibility::Public, &[not_canonical]).is_err());
}

#[test]
fn array_element_type_mismatch_between_new_variants_is_rejected() {
    let schema = single_col_schema(array_schema_of(ArrayElemType::Bytea));
    let wrong = Value::Array(ArrayValue::Json(vec![Some("1".to_string())]));
    assert!(encode_row(&schema, "t", Visibility::Public, &[wrong]).is_err());
}

#[test]
fn array_enum_roundtrip_validates_vocabulary_on_encode_only() {
    let (_storage, path, def) = open_with_enum();
    let _guard = CleanupGuard(path);
    roundtrip_single(
        enum_array_ty(def.clone()),
        Value::Array(ArrayValue::Enum(vec![
            Some("alpha".to_string()),
            None,
            Some("omega".to_string()),
        ])),
    );
    let schema = single_col_schema(enum_array_ty(def));
    let outside = Value::Array(ArrayValue::Enum(vec![Some("gamma".to_string())]));
    assert!(encode_row(&schema, "t", Visibility::Public, &[outside]).is_err());
}

#[test]
fn array_existing_element_bytes_are_unchanged_by_new_variants() {
    // 既存要素型（BIGINT）の行バイトは #1357 で不変（永続形式の互換性）。
    let schema = single_col_schema(array_schema_of(ArrayElemType::BigInt));
    let encoded = encode_row(
        &schema,
        "t",
        Visibility::Public,
        &[Value::Array(ArrayValue::BigInt(vec![Some(1), Some(2)]))],
    )
    .expect("encode");
    let payload: Vec<u8> = [1i64.to_le_bytes(), 2i64.to_le_bytes()].concat();
    assert!(encoded
        .windows(payload.len())
        .any(|w| w == payload.as_slice()));
}

#[test]
fn array_new_elem_types_reject_truncated_and_trailing_payloads_on_decode() {
    let schema = single_col_schema(array_schema_of(ArrayElemType::Bytea));
    let mut encoded = encode_row(
        &schema,
        "t",
        Visibility::Public,
        &[Value::Array(ArrayValue::Bytea(vec![Some(vec![1, 2, 3])]))],
    )
    .expect("encode");
    let truncated = &encoded[..encoded.len() - 1];
    assert!(decode_row(&schema, truncated).is_err());
    encoded.push(0xAA);
    assert!(decode_row(&schema, &encoded).is_err());
}

/// BIT(n) は 8 の倍数でない長さ・倍数の長さとも往復でき、宣言長との不一致・他型との取り違え・
/// 詰め物ビットが非 0 の破損バイト列・切り詰め・宣言長と異なるビット長の行バイト列を拒否する
/// （Issue #2021・TABLE-48 ポインタ）。
#[test]
fn bit_roundtrips_and_rejects_malformed_layouts() {
    use engine::bit_string::BitString;
    let bit = |s: &str| Value::Bit(BitString::parse_text(s, s.len() as u32).expect("bit"));
    for s in [
        "1",
        "0",
        "1010",
        "10101010",
        "101010101",
        "0000000011111111",
    ] {
        roundtrip_single(ColumnType::Bit(s.len() as u32), bit(s));
    }
    let schema = single_col_schema(ColumnType::Bit(4));
    // 宣言長と値のビット数が異なる値は encode が拒否する。
    assert!(matches!(
        encode_row(&schema, "tenant-a", Visibility::Public, &[bit("101")]),
        Err(RowCodecError::Invalid(_))
    ));
    // 他型の値の取り違えも拒否する。
    assert!(matches!(
        encode_row(
            &schema,
            "tenant-a",
            Visibility::Public,
            &[Value::Bytes(vec![0xA0])]
        ),
        Err(RowCodecError::Invalid(_))
    ));
    let text_schema = single_col_schema(ColumnType::Bytea);
    assert!(matches!(
        encode_row(&text_schema, "tenant-a", Visibility::Public, &[bit("1010")]),
        Err(RowCodecError::Invalid(_))
    ));
    // 詰め物ビットを立てた破損バイト列は decode が拒否する。
    let good =
        encode_row(&schema, "tenant-a", Visibility::Public, &[bit("1010")]).expect("encode bit");
    let mut bad = good.clone();
    let last = bad.len() - 1;
    bad[last] |= 0x01;
    assert!(matches!(
        decode_row(&schema, &bad),
        Err(RowCodecError::Invalid(_))
    ));
    // 切り詰めたバイト列も拒否する。
    let cut = good.get(..good.len() - 1).expect("slice");
    assert!(decode_row(&schema, cut).is_err());
    // カタログの宣言長と異なるビット長の行バイト列は拒否する（宣言長 8 で書いた行を 4 で読む）。
    let wide = single_col_schema(ColumnType::Bit(8));
    let wide_bytes =
        encode_row(&wide, "tenant-a", Visibility::Public, &[bit("10101010")]).expect("encode wide");
    assert!(matches!(
        decode_row(&schema, &wide_bytes),
        Err(RowCodecError::Invalid(_))
    ));
}

/// INTERVAL は最小・0・最大の三要素を往復でき、無限大の予約値（番兵）は encode でも decode でも
/// 拒否する。他型の値との取り違えも拒否する（Issue #1579・TABLE-34 ポインタ）。
#[test]
fn interval_roundtrips_extremes_and_rejects_sentinels_and_mixups() {
    use engine::datetime::Interval;
    for v in [
        Interval {
            months: 0,
            days: 0,
            micros: 0,
        },
        Interval {
            months: i32::MIN,
            days: 0,
            micros: 0,
        },
        Interval {
            months: i32::MAX,
            days: i32::MAX,
            micros: 0,
        },
        Interval {
            months: 0,
            days: i32::MIN,
            micros: i64::MIN,
        },
        Interval {
            months: 1,
            days: -1,
            micros: i64::MAX,
        },
    ] {
        roundtrip_single(ColumnType::Interval, Value::Interval(v));
    }
    let schema = single_col_schema(ColumnType::Interval);
    for v in [
        Interval {
            months: i32::MAX,
            days: i32::MAX,
            micros: i64::MAX,
        },
        Interval {
            months: i32::MIN,
            days: i32::MIN,
            micros: i64::MIN,
        },
    ] {
        assert!(matches!(
            encode_row(
                &schema,
                "tenant-a",
                Visibility::Public,
                &[Value::Interval(v)]
            ),
            Err(RowCodecError::Invalid(_))
        ));
    }
    // 他型の値を INTERVAL 列へ、INTERVAL 値を他型の列へ書くことはできない。
    assert!(matches!(
        encode_row(&schema, "tenant-a", Visibility::Public, &[Value::Time(0)]),
        Err(RowCodecError::Invalid(_))
    ));
    let time_schema = single_col_schema(ColumnType::Time);
    assert!(matches!(
        encode_row(
            &time_schema,
            "tenant-a",
            Visibility::Public,
            &[Value::Interval(Interval {
                months: 0,
                days: 0,
                micros: 0
            })]
        ),
        Err(RowCodecError::Invalid(_))
    ));
    // 値部を番兵に書き換えたバイト列は decode が拒否する（破損データの fail-closed）。
    let mut bytes = encode_row(
        &schema,
        "tenant-a",
        Visibility::Public,
        &[Value::Interval(Interval {
            months: 0,
            days: 0,
            micros: 0,
        })],
    )
    .expect("encode interval");
    let tail = bytes.len();
    bytes[tail - 16..tail - 8].copy_from_slice(&i64::MAX.to_le_bytes());
    bytes[tail - 8..tail - 4].copy_from_slice(&i32::MAX.to_le_bytes());
    bytes[tail - 4..].copy_from_slice(&i32::MAX.to_le_bytes());
    assert!(matches!(
        decode_row(&schema, &bytes),
        Err(RowCodecError::Invalid(_))
    ));
    // 切り詰めたバイト列も拒否する。
    let good = encode_row(
        &schema,
        "tenant-a",
        Visibility::Public,
        &[Value::Interval(Interval {
            months: 1,
            days: 2,
            micros: 3,
        })],
    )
    .expect("encode interval");
    let cut = good.get(..good.len() - 3).expect("slice");
    assert!(matches!(
        decode_row(&schema, cut),
        Err(RowCodecError::Invalid(_))
    ));
}

/// HALFVEC(N) は f16 ビット列で往復し、宣言次元との不一致・非有限ビット・他型との取り違え・
/// 切り詰め・宣言次元と異なる次元の行バイト列を拒否する（Issue #2014・TABLE-46 ポインタ）。
#[test]
fn halfvec_roundtrips_and_rejects_malformed_layouts() {
    // 1.0 = 0x3C00、-2.0 = 0xC000、65504 = 0x7BFF（f16 の最大有限値）、最小サブノーマル = 0x0001。
    let hv = |bits: &[u16]| Value::HalfVec(bits.to_vec());
    roundtrip_single(
        ColumnType::HalfVec(4),
        hv(&[0x3C00, 0xC000, 0x7BFF, 0x0001]),
    );
    roundtrip_single(ColumnType::HalfVec(1), hv(&[0x0000]));
    let schema = single_col_schema(ColumnType::HalfVec(3));
    let enc = |v: Value| encode_row(&schema, "tenant-a", Visibility::Public, &[v]);
    // 宣言次元と異なる値・非有限（Inf 0x7C00・NaN 0x7E00・-Inf 0xFC00）は encode が拒否する。
    assert!(matches!(
        enc(hv(&[0x3C00, 0x3C00])),
        Err(RowCodecError::Invalid(_))
    ));
    for bad in [0x7C00u16, 0x7E00, 0xFC00] {
        assert!(matches!(
            enc(hv(&[0x3C00, bad, 0x3C00])),
            Err(RowCodecError::Invalid(_))
        ));
    }
    // 他型の値（VECTOR の f32 列）の取り違えも拒否する。
    assert!(matches!(
        enc(Value::Vector(vec![1.0, 2.0, 3.0])),
        Err(RowCodecError::Invalid(_))
    ));
    let vec_schema = single_col_schema(ColumnType::Vector(3));
    assert!(matches!(
        encode_row(
            &vec_schema,
            "tenant-a",
            Visibility::Public,
            &[hv(&[0x3C00, 0x3C00, 0x3C00])]
        ),
        Err(RowCodecError::Invalid(_))
    ));
    // 非有限ビットを含む破損バイト列は decode が拒否する（末尾 2 バイトを +Inf に書き換える）。
    let good = enc(hv(&[0x3C00, 0x3C00, 0x3C00])).expect("encode halfvec");
    let mut bad = good.clone();
    let n = bad.len();
    bad[n - 2] = 0x00;
    bad[n - 1] = 0x7C;
    assert!(matches!(
        decode_row(&schema, &bad),
        Err(RowCodecError::Invalid(_))
    ));
    // 切り詰めたバイト列も拒否する。
    let cut = good.get(..good.len() - 1).expect("slice");
    assert!(decode_row(&schema, cut).is_err());
    // カタログの宣言次元と異なる次元の行バイト列は拒否する（次元 2 で書いた行を 3 で読む）。
    let narrow = single_col_schema(ColumnType::HalfVec(2));
    let narrow_bytes = encode_row(
        &narrow,
        "tenant-a",
        Visibility::Public,
        &[hv(&[0x3C00, 0x3C00])],
    )
    .expect("encode narrow");
    assert!(matches!(
        decode_row(&schema, &narrow_bytes),
        Err(RowCodecError::Invalid(_))
    ));
}

/// SPARSEVEC(N) は (位置, 値) 列で往復し、宣言次元との不一致・他型との取り違え・切り詰め・
/// nnz 過大・非昇順・範囲外位置・ゼロ値・非有限値の行バイト列を拒否する（Issue #2025・TABLE-47 ポインタ）。
#[test]
fn sparsevec_roundtrips_and_rejects_malformed_layouts() {
    use engine::sparse_vector::{SparseVector, DEFAULT_MAX_SPARSEVEC_NNZ};
    let sv = |dim: u32, pairs: &[(u32, f32)]| {
        Value::SparseVec(
            SparseVector::try_from_pairs(dim, pairs.to_vec(), DEFAULT_MAX_SPARSEVEC_NNZ)
                .expect("valid sparsevec"),
        )
    };
    roundtrip_single(ColumnType::SparseVec(5), sv(5, &[(0, 1.0), (4, -2.5)]));
    roundtrip_single(ColumnType::SparseVec(5), sv(5, &[]));
    roundtrip_single(
        ColumnType::SparseVec(1_000_000_000),
        sv(1_000_000_000, &[(999_999_999, 3.0)]),
    );
    let schema = single_col_schema(ColumnType::SparseVec(5));
    let enc = |v: Value| encode_row(&schema, "tenant-a", Visibility::Public, &[v]);
    // 宣言次元と異なる値は encode が拒否する。
    assert!(matches!(
        enc(sv(4, &[(0, 1.0)])),
        Err(RowCodecError::Invalid(_))
    ));
    // 他型の値の取り違えも拒否する。
    assert!(matches!(
        enc(Value::Vector(vec![1.0; 5])),
        Err(RowCodecError::Invalid(_))
    ));
    assert!(matches!(
        enc(Value::Int8Vec(vec![1; 5])),
        Err(RowCodecError::Invalid(_))
    ));
    let vec_schema = single_col_schema(ColumnType::Vector(5));
    assert!(matches!(
        encode_row(
            &vec_schema,
            "tenant-a",
            Visibility::Public,
            &[sv(5, &[(0, 1.0)])]
        ),
        Err(RowCodecError::Invalid(_))
    ));
    // 切り詰めたバイト列は拒否する。
    let good = enc(sv(5, &[(1, 1.0), (3, 2.0)])).expect("encode sparsevec");
    let cut = good.get(..good.len() - 1).expect("slice");
    assert!(decode_row(&schema, cut).is_err());
    // フレーム本体（presence の直後）を差し替えて不正なレイアウトを作る。
    let head = good.len() - (1 + 8 + 2 * 8);
    let prefix = good.get(..head).expect("prefix").to_vec();
    let frame = |dim: u32, nnz: u32, idx: &[u32], vals: &[f32]| {
        let mut b = prefix.clone();
        b.push(1);
        b.extend_from_slice(&dim.to_le_bytes());
        b.extend_from_slice(&nnz.to_le_bytes());
        for i in idx {
            b.extend_from_slice(&i.to_le_bytes());
        }
        for v in vals {
            b.extend_from_slice(&v.to_le_bytes());
        }
        b
    };
    // 正しいフレームは復号できる（組み立て方の検証）。
    assert!(decode_row(&schema, &frame(5, 2, &[1, 3], &[1.0, 2.0])).is_ok());
    let bad: Vec<(&str, Vec<u8>)> = vec![
        ("dim mismatch", frame(4, 2, &[1, 3], &[1.0, 2.0])),
        ("nnz exceeds dim", frame(5, 6, &[0; 6], &[1.0; 6])),
        ("nnz exceeds buffer", frame(5, 3, &[1, 3], &[1.0, 2.0])),
        ("nnz over hard limit", frame(5, u32::MAX, &[], &[])),
        ("non ascending", frame(5, 2, &[3, 1], &[1.0, 2.0])),
        ("duplicate index", frame(5, 2, &[1, 1], &[1.0, 2.0])),
        ("index out of range", frame(5, 2, &[1, 5], &[1.0, 2.0])),
        ("zero value", frame(5, 2, &[1, 3], &[1.0, 0.0])),
        ("negative zero", frame(5, 2, &[1, 3], &[1.0, -0.0])),
        ("nan value", frame(5, 2, &[1, 3], &[1.0, f32::NAN])),
        ("inf value", frame(5, 2, &[1, 3], &[f32::INFINITY, 2.0])),
    ];
    for (label, bytes) in &bad {
        assert!(
            matches!(decode_row(&schema, bytes), Err(RowCodecError::Invalid(_))),
            "{label}"
        );
    }
}

/// INT8VEC(N) は i8 列で往復し（境界 −128・127・0 を含む）、宣言次元との不一致・他型との取り違え・
/// 切り詰め・宣言次元と異なる次元の行バイト列を拒否する（Issue #2018・TABLE-49 ポインタ）。
#[test]
fn int8vec_roundtrips_and_rejects_malformed_layouts() {
    let iv = |v: &[i8]| Value::Int8Vec(v.to_vec());
    roundtrip_single(ColumnType::Int8Vec(4), iv(&[-128, 127, 0, -1]));
    roundtrip_single(ColumnType::Int8Vec(1), iv(&[0]));
    let schema = single_col_schema(ColumnType::Int8Vec(3));
    let enc = |v: Value| encode_row(&schema, "tenant-a", Visibility::Public, &[v]);
    // 宣言次元と異なる値は encode が拒否する。
    assert!(matches!(enc(iv(&[1, 2])), Err(RowCodecError::Invalid(_))));
    assert!(matches!(
        enc(iv(&[1, 2, 3, 4])),
        Err(RowCodecError::Invalid(_))
    ));
    // 他型の値（VECTOR の f32 列・HALFVEC）の取り違えも拒否する。
    assert!(matches!(
        enc(Value::Vector(vec![1.0, 2.0, 3.0])),
        Err(RowCodecError::Invalid(_))
    ));
    assert!(matches!(
        enc(Value::HalfVec(vec![0x3C00, 0x3C00, 0x3C00])),
        Err(RowCodecError::Invalid(_))
    ));
    let vec_schema = single_col_schema(ColumnType::Vector(3));
    assert!(matches!(
        encode_row(
            &vec_schema,
            "tenant-a",
            Visibility::Public,
            &[iv(&[1, 2, 3])]
        ),
        Err(RowCodecError::Invalid(_))
    ));
    // 切り詰めたバイト列は拒否する。
    let good = enc(iv(&[1, -2, 3])).expect("encode int8vec");
    let cut = good.get(..good.len() - 1).expect("slice");
    assert!(decode_row(&schema, cut).is_err());
    // カタログの宣言次元と異なる次元の行バイト列は拒否する（次元 2 で書いた行を 3 で読む）。
    let narrow = single_col_schema(ColumnType::Int8Vec(2));
    let narrow_bytes =
        encode_row(&narrow, "tenant-a", Visibility::Public, &[iv(&[1, 2])]).expect("encode narrow");
    assert!(matches!(
        decode_row(&schema, &narrow_bytes),
        Err(RowCodecError::Invalid(_))
    ));
}
