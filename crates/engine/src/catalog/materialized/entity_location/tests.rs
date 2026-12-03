//! [`super`]（実体の置き場所）の単体テスト。キー・表名・メタ値の境界値を固定する（TABLE-42 のポインタ。Issue #3937）。

use super::*;
use crate::policy::PolicyContext;

fn key_of(tenant: &str) -> ContextKey {
    ContextKey::from_context(&PolicyContext::new(tenant).expect("ctx"))
}

#[test]
fn meta_keys_of_different_generations_sort_by_generation_big_endian() {
    let k = key_of("alice");
    let a = EntityLocation::at("mv", 1).expect("gen 1").meta_key(&k);
    let b = EntityLocation::at("mv", 256).expect("gen 256").meta_key(&k);
    let c = EntityLocation::at("mv", u64::MAX)
        .expect("max")
        .meta_key(&k);
    assert!(a < b && b < c);
    assert_eq!(a.get(..8), Some(&1u64.to_be_bytes()[..]));
    assert_eq!(context_of_generation_key(&a), Some(k.as_bytes()));
}

#[test]
fn generation_zero_has_no_location() {
    assert!(EntityLocation::at("mv", 0).is_none());
}

#[test]
fn rows_table_name_embeds_the_canonical_generation() {
    let loc = EntityLocation::at("mv", 12).expect("loc");
    assert_eq!(loc.rows_table_name(), "matview_rows/mv/12");
    assert_eq!(legacy_rows_table_name("mv"), "matview_rows/mv");
    let internal = EntityLocation::at("#3.mv", 7).expect("loc");
    assert_eq!(internal.rows_table_name(), "matview_rows/#3.mv/7");
}

#[test]
fn rows_table_suffix_round_trips_and_rejects_non_canonical_generations() {
    assert_eq!(
        split_rows_table_suffix("mv"),
        ("mv", RowsTableLayout::Legacy)
    );
    assert_eq!(
        split_rows_table_suffix("#3.mv"),
        ("#3.mv", RowsTableLayout::Legacy)
    );
    assert_eq!(
        split_rows_table_suffix("mv/12"),
        ("mv", RowsTableLayout::Generation(12))
    );
    assert_eq!(
        split_rows_table_suffix("mv/18446744073709551615"),
        ("mv", RowsTableLayout::Generation(u64::MAX))
    );
    for bad in [
        "mv/0",
        "mv/01",
        "mv/+1",
        "mv/-1",
        "mv/",
        "mv/1a",
        "mv/18446744073709551616",
    ] {
        assert_eq!(
            split_rows_table_suffix(bad).1,
            RowsTableLayout::InvalidGeneration,
            "{bad}"
        );
    }
}

#[test]
fn meta_v2_round_trips_and_rejects_every_out_of_range_value() {
    assert_eq!(decode_meta_v2(&encode_meta_v2(1, 5), 1).expect("ok"), 5);
    assert_eq!(decode_meta_v2(&encode_meta_v2(2, 0), 3).expect("ok"), 0);
    // 版が 0、または定義の版より大きい。
    assert!(decode_meta_v2(&encode_meta_v2(0, 1), 1).is_err());
    assert!(decode_meta_v2(&encode_meta_v2(2, 1), 1).is_err());
    // 件数が上限を超える。
    let over = MAX_RESULT_ROWS_HARD_CAP as u64 + 1;
    assert!(decode_meta_v2(&encode_meta_v2(1, over), 1).is_err());
    // 長さ不足・余り・形式番号違い（v1 値）。
    let good = encode_meta_v2(1, 1);
    assert!(decode_meta_v2(good.get(..16).expect("short"), 1).is_err());
    let mut long = good.clone();
    long.push(0);
    assert!(decode_meta_v2(&long, 1).is_err());
    assert!(decode_meta_v2(&encode_legacy_meta(1), 1).is_err());
    let mut wrong = good;
    wrong[0] = 3;
    assert!(decode_meta_v2(&wrong, 1).is_err());
    assert!(decode_meta_v2(&[], 1).is_err());
}
