//! `sql::join::dml_plan`（束縛済み `UPDATE ... FROM`／`DELETE ... USING` から `JoinedDmlPlan` への変換器）の
//! 単体テスト（SQL-53 (b)。Issue #3201）。DB を使わず、SQL 文字列を構文段・束縛段に通した結果を変換して、
//! 等値キーの抽出・述語の振り分け・SET の変換・fail-closed の拒否を固定する。実行を含む検証は
//! `core::dml_join_exec_tests` が担う。

use super::*;
use crate::recovery::required_op_id::LedgerMode;
use crate::sql::allowlist::{
    validate_delete_using_tokens_with_limits, validate_update_from_tokens_with_limits,
    StructuralOnlyLookup,
};

fn docs() -> TableSchema {
    TableSchema::new(
        "docs",
        vec![
            ColumnDef::new("embedding", ColumnType::Vector(2), false),
            ColumnDef::new("lang", ColumnType::Text, false),
            ColumnDef::new("n", ColumnType::Integer, true),
            ColumnDef::new("w", ColumnType::Double, true),
        ],
    )
}

fn langs() -> TableSchema {
    TableSchema::new(
        "langs",
        vec![
            ColumnDef::new("lang", ColumnType::Text, false),
            ColumnDef::new("label", ColumnType::Text, true),
            ColumnDef::new("flag", ColumnType::Boolean, true),
            ColumnDef::new("w", ColumnType::Double, true),
            ColumnDef::new("v", ColumnType::Vector(2), true),
            ColumnDef::new("cnt", ColumnType::Integer, true),
        ],
    )
}

fn schema_of(name: &str) -> TableSchema {
    if name == "docs" {
        docs()
    } else {
        langs()
    }
}

fn upd(sql: &str) -> Result<JoinedDmlPlan, SqlSurfaceError> {
    let toks = crate::sql::lexer::tokenize(sql).expect("tokenize");
    let stmt = validate_update_from_tokens_with_limits(
        &toks,
        LedgerMode::default(),
        false,
        crate::nesting_limits::NestingLimits::default(),
        &StructuralOnlyLookup,
    )?;
    let others: Vec<TableSchema> = stmt.from.iter().map(|r| schema_of(r.table())).collect();
    let refs: Vec<&TableSchema> = others.iter().collect();
    let target = schema_of(stmt.target.table());
    let bound = crate::sql::dml_from::bind_update_from(&stmt, &target, &refs)?;
    plan_update_from(&bound, &target, &refs, &UdfRegistry::default())
}

fn del(sql: &str) -> Result<JoinedDmlPlan, SqlSurfaceError> {
    let toks = crate::sql::lexer::tokenize(sql).expect("tokenize");
    let stmt = validate_delete_using_tokens_with_limits(
        &toks,
        LedgerMode::default(),
        false,
        crate::nesting_limits::NestingLimits::default(),
        &StructuralOnlyLookup,
    )?;
    let others: Vec<TableSchema> = stmt.using.iter().map(|r| schema_of(r.table())).collect();
    let refs: Vec<&TableSchema> = others.iter().collect();
    let target = schema_of(stmt.target.table());
    let bound = crate::sql::dml_from::bind_delete_using(&stmt, &target, &refs)?;
    plan_delete_using(&bound, &target, &refs, &UdfRegistry::default())
}

fn key(t: Option<usize>, s: Option<usize>) -> EquiKey {
    EquiKey {
        target_column: t,
        source_column: s,
    }
}

#[test]
fn equality_key_is_extracted_and_oriented_target_first() {
    let a = upd("UPDATE docs SET n = langs.cnt FROM langs WHERE docs.lang = langs.lang").unwrap();
    let b = upd("UPDATE docs SET n = langs.cnt FROM langs WHERE langs.lang = docs.lang").unwrap();
    assert_eq!(a.keys, vec![key(Some(1), Some(0))]);
    assert_eq!(b.keys, a.keys);
    assert_eq!(a.target.table, "docs");
    assert_eq!(a.source.table, "langs");
    assert_eq!(a.source.columns, vec![5]);
    let u = a.update.as_ref().expect("update");
    assert_eq!(u.items.len(), 1);
    assert_eq!(u.items[0].column_index, 2);
}

#[test]
fn pseudo_id_and_composite_keys() {
    let p = del("DELETE FROM docs USING langs WHERE docs.id = langs.id").unwrap();
    assert_eq!(p.keys, vec![key(None, None)]);
    assert!(p.update.is_none());
    let c = del("DELETE FROM docs USING langs WHERE docs.lang = langs.lang AND docs.n = langs.cnt")
        .unwrap();
    assert_eq!(c.keys, vec![key(Some(1), Some(0)), key(Some(2), Some(5))]);
}

#[test]
fn conjuncts_are_split_between_target_source_and_keys() {
    let p = del(
        "DELETE FROM docs USING langs WHERE docs.lang = langs.lang AND docs.n = '1' \
         AND langs.label = 'x' AND (langs.label = 'a' OR langs.cnt = '2')",
    )
    .unwrap();
    assert_eq!(p.keys.len(), 1);
    assert_eq!(target_filter_count(&p), 1);
    assert_eq!(p.source.where_predicates.len(), 2);
    assert!(matches!(
        p.source.where_predicates[0],
        WherePredicate::Equality { .. }
    ));
    assert!(matches!(
        p.source.where_predicates[1],
        WherePredicate::Or(_)
    ));
}

#[test]
fn target_only_or_goes_to_target_filters() {
    let p = del(
        "DELETE FROM docs USING langs WHERE docs.lang = langs.lang AND (docs.n = '1' OR docs.n = '2')",
    )
    .unwrap();
    assert!(p.source.where_predicates.is_empty());
    assert_eq!(p.target.or_filters.len(), 1);
}

#[test]
fn aliases_resolve_to_real_table_names() {
    let p = upd("UPDATE docs AS d SET n = l.cnt FROM langs l WHERE d.lang = l.lang").unwrap();
    assert_eq!(p.target.table, "docs");
    assert_eq!(p.source.table, "langs");
}

#[test]
fn self_join_is_split_by_relation_index_not_by_name() {
    let p = del(
        "DELETE FROM docs USING docs AS d2 WHERE docs.lang = d2.lang AND d2.n = '1' AND docs.n = '2'",
    )
    .unwrap();
    assert_eq!(p.source.table, "docs");
    assert_eq!(p.source.where_predicates.len(), 1);
    assert_eq!(target_filter_count(&p), 1);
}

#[test]
fn set_literal_expression_and_same_named_columns() {
    let p = upd("UPDATE docs SET n = 5 FROM langs WHERE docs.lang = langs.lang").unwrap();
    let u = p.update.as_ref().unwrap();
    assert_eq!(u.literal_assignments.len(), 1);
    assert!(u.items.is_empty());
    assert!(p.source.columns.is_empty());

    let p = upd("UPDATE docs SET n = n + 1 FROM langs WHERE docs.lang = langs.lang").unwrap();
    assert_eq!(p.update.as_ref().unwrap().items.len(), 1);

    // 両表に `lang` がある。source 側の `lang`（0）を取り出し、対象側の `lang`（1）へ代入する。
    let p = upd(
        "UPDATE docs SET lang = langs.lang, n = langs.cnt FROM langs WHERE docs.lang = langs.lang",
    )
    .unwrap();
    assert_eq!(p.source.columns, vec![0, 5]);
    let u = p.update.as_ref().unwrap();
    assert_eq!(u.items.len(), 2);
    assert_eq!(u.items[0].column_index, 1);
    assert_eq!(u.items[1].column_index, 2);

    // 右辺が対象表の列でも変換できる。
    let p =
        upd("UPDATE docs SET lang = docs.lang FROM langs WHERE docs.lang = langs.lang").unwrap();
    assert!(p.source.columns.is_empty());
    assert_eq!(p.update.as_ref().unwrap().items.len(), 1);
}

fn assert_rejected(sql: &str, code: &str) {
    let r = if sql.starts_with("UPDATE") {
        upd(sql)
    } else {
        del(sql)
    };
    match r {
        Ok(_) => panic!("must be rejected: {sql}"),
        Err(e) => assert_eq!(e.wire_code(), code, "{sql}: {e:?}"),
    }
}

// intentional: docs/design/update-from-delete-using.md
#[test]
fn unsupported_shapes_are_rejected_with_feature_not_supported() {
    for sql in [
        // source の疑似列 id・写像できない型を SET の右辺に使う
        "UPDATE docs SET n = langs.id FROM langs WHERE docs.lang = langs.lang",
        "UPDATE docs SET embedding = langs.v FROM langs WHERE docs.lang = langs.lang",
        // 残余（Issue #3295）の fail-closed: source の疑似列 id・VECTOR 列の参照
        "DELETE FROM docs USING langs WHERE docs.n < langs.id",
        "DELETE FROM docs USING langs WHERE docs.lang = langs.lang AND (docs.n = 1 OR langs.id = 2)",
        "DELETE FROM docs USING langs WHERE docs.lang = langs.lang AND docs.embedding < langs.v",
    ] {
        assert_rejected(sql, "0A000");
    }
}

/// 非等値・`OR` をまたぐ述語・キー化できない型の等値・同じ relation 内の列比較は、拒否せず
/// 残余／押し下げへ振り分ける（Issue #3295）。
#[test]
fn non_equi_and_or_shapes_are_planned_as_residual() {
    // キー無しの非等値はネストループの残余だけで計画できる。
    let p = del("DELETE FROM docs USING langs WHERE docs.n < langs.cnt").unwrap();
    assert!(p.keys.is_empty());
    let r = p.residual.as_ref().expect("residual");
    assert_eq!(r.source_columns, vec![5]);
    // 残余が参照する source 列は走査投影の末尾へ載る（SET ビューの添字を動かさない）。
    assert_eq!(p.scan_columns(), vec![5]);

    let p = del(
        "DELETE FROM docs USING langs WHERE docs.lang = langs.lang AND (docs.n = 1 OR langs.cnt = 2)",
    )
    .unwrap();
    assert_eq!(p.keys, vec![key(Some(1), Some(0))]);
    assert!(p.residual.is_some());

    let p = del("DELETE FROM docs USING langs WHERE docs.lang = langs.lang OR docs.n = 1").unwrap();
    assert!(p.keys.is_empty());
    assert_eq!(p.residual.as_ref().unwrap().source_columns, vec![0]);

    // キー化できない型（DOUBLE）の等値は残余へ回る。
    let p = del("DELETE FROM docs USING langs WHERE docs.w = langs.w").unwrap();
    assert!(p.keys.is_empty());
    assert!(p.residual.is_some());

    // 同じ relation 内の列比較は対象側／source 側へ押し下げる。
    let p =
        del("DELETE FROM docs USING langs WHERE docs.lang = langs.lang AND docs.lang = docs.lang")
            .unwrap();
    assert_eq!(p.keys.len(), 1);
    assert!(p.residual.is_none());
    assert_eq!(target_filter_count(&p), 1);

    // DML 専用の葉: 数値リテラル・IS [NOT] NULL は対象側・source 側へ押し下げる。
    let p = del(
        "DELETE FROM docs USING langs WHERE docs.lang = langs.lang AND docs.n > 5 \
         AND langs.label IS NULL AND docs.w IS NOT NULL",
    )
    .unwrap();
    assert!(p.residual.is_none());
    assert_eq!(target_filter_count(&p), 2);
    assert_eq!(p.source.where_predicates.len(), 1);
}

/// 畳み込み source（2 表以上・`JOIN ... ON`）でも、またぐ非等値・`OR` は残余として計画する（Issue #4367）。
/// 残余の `source_columns` は畳み込みスキーマの添字で、走査投影の末尾へ載る。
#[test]
fn folded_source_non_equi_and_or_are_planned_as_residual() {
    let p = del(
        "DELETE FROM docs USING langs, langs AS l2 WHERE docs.lang = langs.lang AND docs.n < l2.cnt",
    )
    .unwrap();
    let fold = p.source.fold.as_ref().expect("folded");
    let r = p.residual.as_ref().expect("residual");
    // 初出順: キー langs.lang → 0、残余 l2.cnt → 1（同じ表でも relation が違えば別列）。
    assert_eq!(fold.cols[0], (0, ColumnSlot::Column(0)));
    assert_eq!(fold.cols[1], (1, ColumnSlot::Column(5)));
    assert_eq!(r.source_columns, vec![1]);
    assert_eq!(p.scan_columns(), vec![0, 1]);

    let p = del(
        "DELETE FROM docs USING langs JOIN langs AS l2 ON langs.lang = l2.lang \
         WHERE docs.lang = l2.lang OR docs.n < langs.cnt",
    )
    .unwrap();
    assert!(p.keys.is_empty());
    let fold = p.source.fold.as_ref().expect("folded");
    let r = p.residual.as_ref().expect("residual");
    assert_eq!(r.source_columns.len(), 2);
    for &i in &r.source_columns {
        assert!(fold.cols.get(i).is_some());
    }

    // 同じ表の別 relation の同名列は別の畳み込み列になる。
    let p = del(
        "DELETE FROM docs USING langs, langs AS l2 WHERE docs.n < langs.cnt AND docs.n > l2.cnt",
    )
    .unwrap();
    let r = p.residual.as_ref().expect("residual");
    assert_eq!(r.source_columns.len(), 2);
    assert_ne!(r.source_columns[0], r.source_columns[1]);

    // SET の列より後ろへ追記し、SET・RETURNING の位置は動かさない。
    let p = upd("UPDATE docs SET n = l2.cnt FROM langs, langs AS l2 \
         WHERE docs.lang = langs.lang AND langs.lang = l2.lang AND docs.n < l2.cnt")
    .unwrap();
    let r = p.residual.as_ref().expect("residual");
    let scan = p.scan_columns();
    for c in &r.source_columns {
        assert!(scan.contains(c));
    }
}

/// 取りこぼし無し: キー・対象側・source 側・残余を 1 つずつ含む WHERE の各 conjunct は、ちょうど 1 か所へ
/// 振り分けられる（畳み込み source）。
#[test]
fn folded_where_conjuncts_are_classified_exactly_once() {
    let p = del(
        "DELETE FROM docs USING langs, langs AS l2 WHERE docs.lang = langs.lang \
         AND docs.n > 1 AND l2.label = 'x' AND docs.n < l2.cnt",
    )
    .unwrap();
    assert_eq!(p.keys.len(), 1);
    assert_eq!(target_filter_count(&p), 1);
    let fold = p.source.fold.as_ref().expect("folded");
    assert!(fold.join.where_clause.is_some());
    assert!(p.residual.is_some());
}

/// 畳み込み source の残余でも、疑似列 `id`・VECTOR・配列は固定文言の `0A000`（各 source 位置）。
// intentional: docs/design/update-from-delete-using.md
#[test]
fn folded_residual_rejects_pseudo_id_and_vector_in_every_position() {
    for sql in [
        "DELETE FROM docs USING langs, langs AS l2 WHERE docs.n < langs.id",
        "DELETE FROM docs USING langs, langs AS l2 WHERE docs.n < l2.id",
        "DELETE FROM docs USING langs JOIN langs AS l2 ON langs.lang = l2.lang WHERE docs.n = 1 OR l2.id = 2",
        "DELETE FROM docs USING langs, langs AS l2 WHERE docs.embedding < l2.v",
        "DELETE FROM docs USING langs, langs AS l2 WHERE docs.n = 1 OR l2.v IS NULL",
    ] {
        assert_rejected(sql, "0A000");
    }
}

/// 列を参照しない部分木（どの relation にも属さない）は、単一表・畳み込みとも `UNSUPPORTED_WHERE` の
/// `0A000` で拒否する（未分類を通さない）。
// intentional: docs/design/update-from-delete-using.md
#[test]
fn unclassified_where_subtree_is_rejected() {
    for folded in [false, true] {
        let target = docs();
        let l = langs();
        let relations: Vec<TableRef> = if folded {
            vec![
                TableRef::new("docs"),
                TableRef::new("langs"),
                TableRef::with_alias("langs", "l2"),
            ]
        } else {
            vec![TableRef::new("docs"), TableRef::new("langs")]
        };
        let others: Vec<&TableSchema> = if folded { vec![&l, &l] } else { vec![&l] };
        let mut map = if folded {
            SourceMap::Folded(Vec::new())
        } else {
            SourceMap::Single
        };
        let visible: Vec<Option<Vec<String>>> = others.iter().map(|_| None).collect();
        let w = JoinWhereExpr::Or(vec![]);
        let r = split_where(
            &relations,
            Some(&w),
            &target,
            &others,
            &mut map,
            &visible,
            (&[], &UdfRegistry::default()),
        );
        match r {
            Ok(_) => panic!("must be rejected (folded={folded})"),
            Err(e) => assert_eq!(e.wire_code(), "0A000"),
        }
    }
}

/// SET を持つ UPDATE でも残余の source 列は SET／キー列の後ろへ追記される。
#[test]
fn residual_columns_follow_set_columns() {
    let p = upd(
        "UPDATE docs SET n = langs.cnt FROM langs WHERE docs.n < langs.cnt AND docs.w < langs.w",
    )
    .unwrap();
    assert_eq!(p.source_columns(), vec![5]);
    assert_eq!(p.scan_columns(), vec![5, 3]);
    assert!(p.keys.is_empty());
}

/// 結合キーが無い形（WHERE 省略・source だけの述語）は純粋な交差結合として変換できる（Issue #3294）。
/// 一致ペア数の上限は実行時に効く。
#[test]
fn keyless_forms_are_planned_as_cross_joins() {
    for sql in [
        "DELETE FROM docs USING langs",
        "DELETE FROM docs USING langs WHERE langs.flag",
        "DELETE FROM docs USING langs WHERE docs.n = '1' AND langs.cnt = '2'",
    ] {
        let p = del(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        assert!(p.keys.is_empty(), "{sql}");
        assert!(p.source.fold.is_none(), "{sql}");
    }
    let p = upd("UPDATE docs SET n = langs.cnt FROM langs").unwrap();
    assert!(p.keys.is_empty());
    assert_eq!(p.source.columns, vec![5]);
}

/// FROM／USING が 2 表以上、または `JOIN ... ON` の形は source 側が畳み込まれ、畳み込みスキーマの添字で
/// 結合キー・SET・`RETURNING` が組まれる（Issue #3294）。
#[test]
fn multi_source_forms_are_folded_into_one_source() {
    let p = upd(
        "UPDATE docs SET n = b.cnt FROM langs a JOIN langs b ON a.lang = b.lang \
         WHERE docs.lang = a.lang RETURNING a.label, b.id",
    )
    .unwrap();
    let fold = p.source.fold.as_ref().expect("folded");
    assert_eq!(p.source_relation_count(), 2);
    // 初出順: キー a.lang → 畳み込み列 0。SET は b.cnt → 畳み込み列 1。`RETURNING` は a.label・b.id。
    assert_eq!(p.keys, vec![key(Some(1), Some(0))]);
    assert_eq!(p.source.columns, vec![1]);
    assert_eq!(fold.cols[0], (0, ColumnSlot::Column(0)));
    assert_eq!(fold.cols[1], (1, ColumnSlot::Column(5)));
    assert!(!p.source.schema.has_pseudo_id());
    assert_eq!(p.source.returning_columns.len(), 2);
    assert!(p.source.table.is_empty());

    // カンマ区切りの 3 表（WHERE の source だけの述語は合成 JOIN 文へ渡る）。
    let p = del("DELETE FROM docs USING langs a, langs b, langs c \
         WHERE docs.lang = a.lang AND a.lang = b.lang AND b.lang = c.lang AND c.label = 'x'")
    .unwrap();
    let fold = p.source.fold.as_ref().expect("folded");
    assert_eq!(fold.join.relations.len(), 3);
    assert!(fold.join.where_clause.is_some());
    assert!(p.source.where_predicates.is_empty());
}

/// 畳み込み source でも、何も取り出さない形（キーも `RETURNING` も無い `DELETE`）は走査投影が空にならない。
#[test]
fn folded_source_without_any_column_gets_a_dummy_projection() {
    let p = del("DELETE FROM docs USING langs a, langs b").unwrap();
    assert!(p.keys.is_empty());
    assert_eq!(p.scan_columns().len(), 1);
}

/// ON が対象表を参照する形は PG と同じく拒否される（修飾参照は `42P01`、対象表にしか無い列は `42703`）。
#[test]
fn join_on_cannot_reference_the_target() {
    assert_rejected(
        "DELETE FROM docs USING langs a JOIN langs b ON docs.lang = b.lang WHERE docs.lang = a.lang",
        "42P01",
    );
    assert_rejected(
        "DELETE FROM docs USING langs a JOIN langs b ON a.lang = b.lang AND n = '1' \
         WHERE docs.lang = a.lang",
        "42703",
    );
}

#[test]
fn key_type_class_mismatch_is_datatype_mismatch() {
    assert_rejected(
        "DELETE FROM docs USING langs WHERE docs.lang = langs.cnt",
        "42804",
    );
}

/// 対象側へ振り分けられた述語の総数（述語の型によって束縛先が異なるため合算で固定する）。
fn target_filter_count(p: &JoinedDmlPlan) -> usize {
    p.target.metadata_filters.len() + p.target.expr_filters.len() + p.target.or_filters.len()
}

/// 式経路（`bind_set_expr`）が受理しない列型への source 列の単純コピーは、型を制限せず
/// 単純コピー項（`copies`）として変換される（SET が式を経由しないため 0A000 にならない）。
#[test]
fn plain_set_copy_of_non_expression_types_is_planned_as_copy() {
    let types = [
        ColumnType::Json,
        ColumnType::Jsonb,
        ColumnType::Uuid,
        ColumnType::Bytea,
        ColumnType::Numeric {
            precision: 10,
            scale: 2,
        },
    ];
    for ty in types {
        let target = TableSchema::new(
            "tt",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(2), false),
                ColumnDef::new("k", ColumnType::Text, false),
                ColumnDef::new("c", ty.clone(), true),
            ],
        );
        let source = TableSchema::new(
            "ss",
            vec![
                ColumnDef::new("k", ColumnType::Text, false),
                ColumnDef::new("c", ty.clone(), true),
            ],
        );
        let toks = crate::sql::lexer::tokenize("UPDATE tt SET c = ss.c FROM ss WHERE tt.k = ss.k")
            .expect("tokenize");
        let stmt = validate_update_from_tokens_with_limits(
            &toks,
            LedgerMode::default(),
            false,
            crate::nesting_limits::NestingLimits::default(),
            &StructuralOnlyLookup,
        )
        .unwrap();
        let refs = [&source];
        let bound = crate::sql::dml_from::bind_update_from(&stmt, &target, &refs).unwrap();
        let p = plan_update_from(&bound, &target, &refs, &UdfRegistry::default())
            .unwrap_or_else(|e| panic!("{ty:?}: {e:?}"));
        let u = p.update.as_ref().unwrap();
        assert!(u.items.is_empty(), "{ty:?}");
        assert_eq!(u.copies.len(), 1, "{ty:?}");
        assert_eq!(u.copies[0].column_index, 2);
        assert_eq!(u.copies[0].target_ty, ty);
        assert_eq!(p.source.columns, vec![1]);
    }
}

/// `RETURNING` が参照する source 列は SET の列の後ろへ重複なしで追記され、SET の位置は動かない
/// （Issue #3204）。セル位置は走査投影の並び（疑似列 `id` を使うときは先頭）に一致する。
#[test]
fn returning_appends_source_columns_after_set_without_moving_them() {
    let p = upd(
        "UPDATE docs SET n = langs.cnt FROM langs WHERE docs.lang = langs.lang \
         RETURNING langs.cnt, langs.label, langs.id, docs.n",
    )
    .unwrap();
    // SET 由来の cnt(5) だけが式評価ビューの列。RETURNING 専用の列は別に持つ。
    assert_eq!(p.source.columns, vec![5]);
    assert_eq!(p.source.returning_columns, vec![5, 1]);
    assert!(p.source.include_pseudo_id);
    // 式評価ビューの並びは SET + キー（lang(0)）。走査投影はその後ろへ RETURNING 専用の label(1)。
    assert_eq!(p.source_columns(), vec![5, 0]);
    assert_eq!(p.scan_columns(), vec![5, 0, 1]);
    let ret = p.returning.as_ref().expect("returning");
    let cells: Vec<Option<usize>> = ret
        .columns
        .iter()
        .map(|c| {
            p.source_cell_position(c.slot)
                .ok()
                .filter(|_| c.relation == 1)
        })
        .collect();
    // 疑似列 id が位置 0、列は +1（cnt = 1、label = 3）。対象表の列は None。
    assert_eq!(cells, vec![Some(1), Some(3), Some(0), None]);
    assert_eq!(p.update.as_ref().expect("update").items[0].column_index, 2);
}

/// DELETE でも RETURNING の列だけが走査へ載り、使わない列は載らない。
#[test]
fn delete_returning_projects_only_referenced_source_columns() {
    let p = del("DELETE FROM docs USING langs WHERE docs.lang = langs.lang RETURNING langs.label")
        .unwrap();
    assert!(p.source.columns.is_empty());
    assert_eq!(p.source.returning_columns, vec![1]);
    assert_eq!(p.scan_columns(), vec![0, 1]);
    assert!(!p.source.include_pseudo_id);
    assert!(p.returning.is_some());
    let none = del("DELETE FROM docs USING langs WHERE docs.lang = langs.lang").unwrap();
    assert!(none.source.columns.is_empty());
    assert!(none.returning.is_none());
}
