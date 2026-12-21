//! `FOREIGN KEY ... RESTRICT` のカタログ永続形 v17 の単体テスト（TABLE-17・Issue #4509）。
//! 確認すること: v17 の往復と正規形、decode の fail-closed、旧版の `deferrable` を
//! `RESTRICT` として読む移行、FK 保持版・読み取りゲート・軽量スキャナが v17 を認識すること（P0）。

use super::{
    catalog_value_references_enum_type_in_table, decode_schema, encode_schema,
    row_mode_is_legacy_or_migrated, ColumnDef, ColumnType, ForeignKeyDef, ForeignKeyDeferrability,
    ForeignKeyMatch, ParentEvent, ReferentialAction, RowIdentity, TableSchema,
    CATALOG_FORMAT_VERSION_V17, FK_BEARING_FORMAT_VERSIONS,
};

fn child(
    on_delete: ReferentialAction,
    on_update: ReferentialAction,
    deferrability: ForeignKeyDeferrability,
    identity: RowIdentity,
) -> TableSchema {
    TableSchema::new(
        "kids",
        vec![ColumnDef::new("pid", ColumnType::BigInt, true)],
    )
    .with_foreign_keys(vec![ForeignKeyDef::new(
        vec!["pid".to_string()],
        "parents".to_string(),
        vec!["id".to_string()],
        on_delete,
        on_update,
    )
    .with_options(ForeignKeyMatch::Simple, deferrability)])
    .with_row_identity(identity)
}

fn text_of(schema: &TableSchema) -> String {
    String::from_utf8(encode_schema(schema).expect("encode")).expect("utf8")
}

#[test]
fn v17_is_registered_as_foreign_key_bearing_version() {
    assert!(FK_BEARING_FORMAT_VERSIONS.contains(&CATALOG_FORMAT_VERSION_V17));
}

#[test]
fn restrict_roundtrips_as_v17_for_every_row_identity() {
    for identity in [
        RowIdentity::LegacyId,
        RowIdentity::Allocated,
        RowIdentity::MigratedId,
    ] {
        let schema = child(
            ReferentialAction::Restrict,
            ReferentialAction::NoAction,
            ForeignKeyDeferrability::DeferrableInitiallyDeferred,
            identity,
        );
        let bytes = encode_schema(&schema).expect("encode");
        let text = String::from_utf8(bytes.clone()).expect("utf8");
        assert!(text.starts_with("v17\n"), "{text}");
        assert!(
            text.contains(":restrict:noaction:simple:deferred\n"),
            "{text}"
        );
        assert!(text.ends_with("gens:0\n"), "{text}");
        let decoded = decode_schema("kids", &bytes).expect("decode");
        assert_eq!(decoded.row_identity, identity);
        let fk = decoded.foreign_keys().first().expect("fk");
        assert_eq!(fk.on_delete(), ReferentialAction::Restrict);
        assert_eq!(fk.on_update(), ReferentialAction::NoAction);
        assert!(fk.restricts(ParentEvent::Delete));
        assert!(!fk.restricts(ParentEvent::Update));
        assert!(fk.restricts(ParentEvent::Either));
        // 再エンコードしてもバイト列が変わらない（正規形の一意性）。
        assert_eq!(encode_schema(&decoded).expect("re-encode"), bytes);
    }
}

#[test]
fn no_action_deferrable_initially_immediate_is_written_as_v17() {
    let schema = child(
        ReferentialAction::NoAction,
        ReferentialAction::NoAction,
        ForeignKeyDeferrability::DeferrableInitiallyImmediate,
        RowIdentity::LegacyId,
    );
    let text = text_of(&schema);
    assert!(text.starts_with("v17\n"), "{text}");
    assert!(
        text.contains(":noaction:noaction:simple:deferrable\n"),
        "{text}"
    );
    let decoded = decode_schema("kids", text.as_bytes()).expect("decode");
    // v17 の `noaction` は読み替えない（明示された NO ACTION）。
    let fk = decoded.foreign_keys().first().expect("fk");
    assert_eq!(fk.on_delete(), ReferentialAction::NoAction);
    assert_eq!(fk.on_update(), ReferentialAction::NoAction);
}

#[test]
fn v17_without_qualifying_foreign_key_is_rejected() {
    let text =
        "v17\ncols:1\npk:\npkname:\nrowmode:legacy\npid:bigint:-:1:L:-:-\nuniq:0\nchecks:0\n\
                fks:1\nfk:kids_pid_fkey:pid:parents:id:noaction:cascade:simple:immediate\ngens:0\n";
    assert!(decode_schema("kids", text.as_bytes()).is_err());
    assert!(
        catalog_value_references_enum_type_in_table(text.as_bytes(), "t", Some("kids")).is_err()
    );
}

#[test]
fn v17_rowmode_line_is_required_and_closed_vocabulary() {
    let good = text_of(&child(
        ReferentialAction::Restrict,
        ReferentialAction::Restrict,
        ForeignKeyDeferrability::NotDeferrable,
        RowIdentity::LegacyId,
    ));
    assert!(decode_schema("kids", good.as_bytes()).is_ok());
    for bad in [
        good.replace("rowmode:legacy\n", ""),
        good.replace("rowmode:legacy", "rowmode:other"),
        good.replace("rowmode:legacy", "rowmode:"),
    ] {
        assert!(decode_schema("kids", bad.as_bytes()).is_err(), "{bad}");
        assert!(
            catalog_value_references_enum_type_in_table(bad.as_bytes(), "t", Some("kids")).is_err(),
            "lightweight parser must not be looser: {bad}"
        );
    }
    // `legacy` を許す軽量パーサーでも v17 の正しい値は通る。
    assert_eq!(
        catalog_value_references_enum_type_in_table(good.as_bytes(), "t", Some("kids")).ok(),
        Some(false)
    );
}

#[test]
fn restrict_token_is_rejected_before_v17() {
    // 採番方式＋生成列で v16、名前付き FK で v12 の形に作り直した値は `restrict` を受理しない。
    let v17 = text_of(&child(
        ReferentialAction::Restrict,
        ReferentialAction::NoAction,
        ForeignKeyDeferrability::NotDeferrable,
        RowIdentity::MigratedId,
    ));
    let v16 = v17
        .replacen("v17", "v16", 1)
        .replace("gens:0\n", "gens:1\ngen:pid::31\n");
    assert!(decode_schema("kids", v16.as_bytes()).is_err(), "{v16}");
    // 対照: `restrict` を `noaction` にすれば同じ v16 の値は読める（拒否理由はトークンだけ）。
    let control = v16.replace(":restrict:", ":noaction:");
    assert!(
        decode_schema("kids", control.as_bytes()).is_ok(),
        "{control}"
    );
    let v12 = v17
        .replacen("v17", "v12", 1)
        .replace("rowmode:migrated\n", "")
        .replace("pkname:\n", "")
        .replace("pid:bigint:-:1:L:-:-", "pid:bigint:-:1:L:-")
        .replace("gens:0\n", "");
    assert!(decode_schema("kids", v12.as_bytes()).is_err(), "{v12}");
    let control = v12.replace(":restrict:", ":noaction:");
    assert!(
        decode_schema("kids", control.as_bytes()).is_ok(),
        "{control}"
    );
}

#[test]
fn old_deferrable_foreign_keys_are_read_as_restrict() {
    // v9: `noaction` 側は `deferrable`（INITIALLY IMMEDIATE）のときだけ RESTRICT として読む。
    let v9 = "v9\ncols:2\npk:\na:bigint:-:1:L:-\nb:bigint:-:1:L:-\nuniq:0\nchecks:0\nfks:2\n\
              fk:a:parents:id:noaction:noaction:simple:deferrable\n\
              fk:b:parents:id:cascade:noaction:simple:deferrable\n";
    let decoded = decode_schema("kids", v9.as_bytes()).expect("decode v9");
    let [fk0, fk1] = decoded.foreign_keys() else {
        panic!("two fks")
    };
    assert_eq!(fk0.on_delete(), ReferentialAction::Restrict);
    assert_eq!(fk0.on_update(), ReferentialAction::Restrict);
    assert_eq!(fk1.on_delete(), ReferentialAction::Cascade);
    assert_eq!(fk1.on_update(), ReferentialAction::Restrict);
    assert_eq!(
        fk0.deferrability(),
        ForeignKeyDeferrability::DeferrableInitiallyImmediate
    );
    // 再エンコードすると `restrict` が明示される v17 になる。
    let text = text_of(&decoded);
    assert!(text.starts_with("v17\n"), "{text}");
    assert!(
        text.contains(":restrict:restrict:simple:deferrable\n"),
        "{text}"
    );

    // `deferred`・`immediate` は読み替えない。
    let v9 = "v9\ncols:2\npk:\na:bigint:-:1:L:-\nb:bigint:-:1:L:-\nuniq:0\nchecks:0\nfks:2\n\
              fk:a:parents:id:noaction:noaction:simple:deferred\n\
              fk:b:parents:id:noaction:noaction:full:immediate\n";
    let decoded = decode_schema("kids", v9.as_bytes()).expect("decode v9");
    for fk in decoded.foreign_keys() {
        assert_eq!(fk.on_delete(), ReferentialAction::NoAction);
        assert_eq!(fk.on_update(), ReferentialAction::NoAction);
    }

    // 名前付き（v12）も同じ。
    let v12 = "v12\ncols:1\npk:\na:bigint:-:1:L:-:-\nuniq:0\nchecks:0\nfks:1\n\
               fk:custom_name:a:parents:id:noaction:setnull:simple:deferrable\n";
    let v12 = v12.replace(":-:-\n", ":-\n");
    let decoded = decode_schema("kids", v12.as_bytes()).expect("decode v12");
    let fk = decoded.foreign_keys().first().expect("fk");
    assert_eq!(fk.on_delete(), ReferentialAction::Restrict);
    assert_eq!(fk.on_update(), ReferentialAction::SetNull);
}

#[test]
fn row_mode_gate_helper_accepts_only_legacy_and_migrated() {
    for (identity, expected) in [
        (RowIdentity::LegacyId, true),
        (RowIdentity::MigratedId, true),
        (RowIdentity::Allocated, false),
    ] {
        let text = text_of(&child(
            ReferentialAction::Restrict,
            ReferentialAction::NoAction,
            ForeignKeyDeferrability::NotDeferrable,
            identity,
        ));
        assert_eq!(row_mode_is_legacy_or_migrated(text.as_bytes()), expected);
    }
}
