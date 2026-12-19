//! `UPDATE ... FROM`／`DELETE ... USING` の WHERE の述語木を、通常の WHERE と同じ束縛器で評価できる
//! 形へ変換するヘルパ（SQL-53 (b)・RLS-10、Issue #3295。親 #3290）。
//!
//! 責務境界: `sql::join::dml_plan`（変換器）が WHERE を振り分けたあとに呼ぶ純関数だけを持ち、行・RLS・
//! 台帳・書き込みトランザクションには触れない。実行は `sql::join::dml`（[`super::dml::JoinedProbe`]）が
//! 対象行 × source 行の組ごとに [`super::dml::JoinedResidual`] を評価する。
//!
//! 方式: 述語木の部分木（列同士の比較・数値リテラルとの比較・`IS [NOT] NULL`・`OR`）を
//! [`WherePredicate`] 列へ変換し、「対象表のスキーマ ++ 残余が参照する source 列」の合成スキーマで
//! `bind_where_predicates`（通常の単一表 WHERE と同じ束縛器）へ渡す。NULL の三値論理・型強制・照合・
//! 数値リテラルの解釈が通常の WHERE と構造的に一致し、第 2 の評価器を作らない。合成列名は NUL を含む
//! 綴りで利用者の識別子と衝突しない。
//!
//! fail-closed: source の疑似列 `id`・式評価ビューへ写像できない型（VECTOR・配列等）の参照は固定文言の
//! `0A000` で拒否する。エラー文言は固定文言と入力された名前だけで、件数・値・他テナントの存在を含めない。

use crate::catalog::{ColumnDef, ColumnType, TableSchema};
use crate::sql::allowlist::{JoinWhereExpr, JoinWherePredicate, SqlSurfaceError, WherePredicate};
use crate::sql::relation::{ColumnRef, ColumnSlot, ResolvedColumn};
use crate::sql::udf_call::{BinOp, Expr, UdfRegistry};

use super::dml::JoinedResidual;
use super::plan::{leaf_colrefs, leaf_to_where, slot_name};
use super::using::JoinScope;
use super::values::cell_scalar_supports;

/// 列名の解決関数（`ColumnRef` → 評価対象スキーマ上の列名）。
pub(super) type NameOf<'a> = dyn FnMut(&ColumnRef) -> Result<String, SqlSurfaceError> + 'a;

/// 述語木を [`WherePredicate`] 列へ変換する。`AND` は平坦化、`OR` は分岐ごとの `Vec` を持つ
/// [`WherePredicate::Or`]、列同士の比較は `Expression(Binary(Ident, Ident))`（通常の単一表 WHERE の
/// 列比較と同じ表現）、それ以外の葉は SELECT の JOIN と共有する [`leaf_to_where`] に委ねる。
pub(super) fn convert(
    expr: &JoinWhereExpr,
    name_of: &mut NameOf<'_>,
) -> Result<Vec<WherePredicate>, SqlSurfaceError> {
    match expr {
        JoinWhereExpr::Leaf(JoinWherePredicate::ColumnCompare { lhs, op, rhs }) => {
            let (l, r) = (name_of(lhs)?, name_of(rhs)?);
            Ok(vec![column_compare(*op, l, r)])
        }
        JoinWhereExpr::Leaf(pred) => {
            let colref =
                leaf_colrefs(pred)
                    .first()
                    .copied()
                    .ok_or_else(|| SqlSurfaceError::Internal {
                        detail: "JOIN WHERE leaf without a column".to_string(),
                    })?;
            let name = name_of(colref)?;
            Ok(vec![leaf_to_where(pred, name)?])
        }
        JoinWhereExpr::And(ch) => {
            let mut out = Vec::new();
            for c in ch {
                out.extend(convert(c, name_of)?);
            }
            Ok(out)
        }
        JoinWhereExpr::Or(ch) => {
            let mut branches = Vec::with_capacity(ch.len());
            for c in ch {
                branches.push(convert(c, name_of)?);
            }
            Ok(vec![WherePredicate::Or(branches)])
        }
    }
}

fn column_compare(op: BinOp, lhs: String, rhs: String) -> WherePredicate {
    WherePredicate::Expression(Expr::Binary {
        op,
        lhs: Box::new(Expr::Ident(lhs)),
        rhs: Box::new(Expr::Ident(rhs)),
    })
}

/// 残余が参照する source 列の型を式評価ビュー（`source_scalar`）へ写像できるか。VECTOR・配列は
/// 写像できないため拒否する（実行時の `XX000` にせず変換の段階で `0A000` にする）。
fn residual_type_supported(ty: &ColumnType) -> bool {
    cell_scalar_supports(ty)
        || matches!(
            ty,
            ColumnType::Time | ColumnType::TimestampTz | ColumnType::Interval | ColumnType::Jsonb
        )
}

/// 合成スキーマの列が VECTOR 系（走査で値を復号しない）か。範囲外は拒否側（true）に倒す。
fn is_vector_slot(schema: &TableSchema, idx: usize) -> bool {
    schema
        .columns
        .get(idx)
        .is_none_or(|c| c.ty.is_vector_family())
}

/// 残余の合成名（source 列の並び位置）。
fn synthetic_name(position: usize) -> String {
    format!("\u{0}res{position}")
}

/// 対象と source をまたぐ conjunct 群を、合成スキーマ上で束縛した [`JoinedResidual`] にする。
/// 呼び出し元は `dml_plan::split_where`（conjunct は最上位の `AND` で平坦化済み）。
pub(super) fn plan_residual(
    conjuncts: &[&JoinWhereExpr],
    scope: &JoinScope<'_>,
    target_schema: &TableSchema,
    source_schema: &TableSchema,
    udfs: &UdfRegistry,
) -> Result<JoinedResidual, SqlSurfaceError> {
    plan_residual_with(
        conjuncts,
        &|r| scope.resolve(r),
        target_schema,
        source_schema,
        udfs,
        &DML_FROM_MSGS,
    )
}

/// 残余の束縛が返す固定文言（`UPDATE ... FROM`／`DELETE ... USING` と `MERGE`〔Issue #3352〕で
/// 文の名前だけを差し替える）。
pub(super) struct ResidualMsgs {
    /// source の疑似列 `id` を残余で参照したとき。
    pub(super) source_id: &'static str,
    /// source 列の型が式評価ビューへ写像できないとき。
    pub(super) source_type: &'static str,
    /// VECTOR 列を参照したとき。
    pub(super) vector: &'static str,
}

/// `UPDATE ... FROM`／`DELETE ... USING` の固定文言（既存の文言を変えない）。
const DML_FROM_MSGS: ResidualMsgs = ResidualMsgs {
    source_id: "UPDATE ... FROM / DELETE ... USING: the pseudo column id of the FROM table cannot be used in a cross-table condition",
    source_type: "UPDATE ... FROM / DELETE ... USING: the FROM-table column type is not supported in a cross-table condition",
    vector: "UPDATE ... FROM / DELETE ... USING WHERE cannot reference a VECTOR column",
};

/// source 列の解決結果（残余の合成スキーマの追記順を決める添字と、比較規則を引き継ぐ列定義）。
type SourceColumn = (usize, ColumnDef);

/// [`plan_residual`] の本体。列の解決を関数で受け取り（`MERGE` は WHEN 句ごとに狭めたスコープを使う）、
/// 固定文言を差し替えられる。解決結果の relation は 0 = 対象、1 = source。
pub(super) fn plan_residual_with(
    conjuncts: &[&JoinWhereExpr],
    resolve: &dyn Fn(&ColumnRef) -> Result<crate::sql::relation::ResolvedColumn, SqlSurfaceError>,
    target_schema: &TableSchema,
    source_schema: &TableSchema,
    udfs: &UdfRegistry,
    msgs: &ResidualMsgs,
) -> Result<JoinedResidual, SqlSurfaceError> {
    let mut source_of = |resolved: &ResolvedColumn| -> Result<SourceColumn, SqlSurfaceError> {
        if resolved.relation() != 1 {
            return Err(SqlSurfaceError::Internal {
                detail: "relation index out of range in DML join WHERE".to_string(),
            });
        }
        let i = match resolved.slot() {
            ColumnSlot::Id => return Err(SqlSurfaceError::feature_not_supported(msgs.source_id)),
            ColumnSlot::Column(i) => i,
        };
        let col = source_schema
            .columns
            .get(i)
            .ok_or_else(|| SqlSurfaceError::Internal {
                detail: "source column out of range".to_string(),
            })?;
        if !residual_type_supported(&col.ty) {
            return Err(SqlSurfaceError::feature_not_supported(msgs.source_type));
        }
        Ok((i, col.clone()))
    };
    plan_residual_core(
        conjuncts,
        resolve,
        target_schema,
        udfs,
        msgs,
        &mut source_of,
    )
}

/// 畳み込み source 版の [`plan_residual`]（Issue #4367）。`source_columns` は畳み込みスキーマの添字で、
/// 型・照合は実表の列定義（`other_schemas`、relation 1 起点）から引く。疑似列 `id` は relation を問わず
/// 畳み込み列へ登録する前に拒否する。`register` は (relation, slot) の畳み込み添字を返す。
pub(super) fn plan_folded_residual(
    conjuncts: &[&JoinWhereExpr],
    scope: &JoinScope<'_>,
    target_schema: &TableSchema,
    other_schemas: &[&TableSchema],
    register: &mut dyn FnMut(usize, ColumnSlot) -> Result<Option<usize>, SqlSurfaceError>,
    udfs: &UdfRegistry,
) -> Result<JoinedResidual, SqlSurfaceError> {
    let msgs = &DML_FROM_MSGS;
    let mut source_of = |resolved: &ResolvedColumn| -> Result<SourceColumn, SqlSurfaceError> {
        let schema = resolved
            .relation()
            .checked_sub(1)
            .and_then(|r| other_schemas.get(r))
            .ok_or_else(|| SqlSurfaceError::Internal {
                detail: "relation index out of range in DML join WHERE".to_string(),
            })?;
        let i = match resolved.slot() {
            ColumnSlot::Id => return Err(SqlSurfaceError::feature_not_supported(msgs.source_id)),
            ColumnSlot::Column(i) => i,
        };
        let col = schema
            .columns
            .get(i)
            .ok_or_else(|| SqlSurfaceError::Internal {
                detail: "source column out of range".to_string(),
            })?;
        if !residual_type_supported(&col.ty) {
            return Err(SqlSurfaceError::feature_not_supported(msgs.source_type));
        }
        let idx = register(resolved.relation(), resolved.slot())?.ok_or_else(|| {
            SqlSurfaceError::Internal {
                detail: "folded source column missing".to_string(),
            }
        })?;
        Ok((idx, col.clone()))
    };
    plan_residual_core(
        conjuncts,
        &|r| scope.resolve(r),
        target_schema,
        udfs,
        msgs,
        &mut source_of,
    )
}

/// 残余の束縛の共通本体。`source_of` は source 側の列を (`source_columns` の添字, 列定義) へ解決する。
fn plan_residual_core(
    conjuncts: &[&JoinWhereExpr],
    resolve: &dyn Fn(&ColumnRef) -> Result<ResolvedColumn, SqlSurfaceError>,
    target_schema: &TableSchema,
    udfs: &UdfRegistry,
    msgs: &ResidualMsgs,
    source_of: &mut dyn FnMut(&ResolvedColumn) -> Result<SourceColumn, SqlSurfaceError>,
) -> Result<JoinedResidual, SqlSurfaceError> {
    // 合成スキーマ: 対象表 ++ 参照される source 列。対象列の添字は不変で末尾へ追記する。
    let mut combined = target_schema.clone();
    let mut columns: Vec<usize> = Vec::new();
    let mut preds: Vec<WherePredicate> = Vec::new();
    for c in conjuncts {
        let mut name_of = |r: &ColumnRef| -> Result<String, SqlSurfaceError> {
            let resolved = resolve(r)?;
            if resolved.relation() == 0 {
                return slot_name(resolved.slot(), target_schema);
            }
            let (i, col) = source_of(&resolved)?;
            let pos = match columns.iter().position(|&x| x == i) {
                Some(p) => p,
                None => {
                    columns.push(i);
                    let pos = columns.len() - 1;
                    // 照合・型を引き継ぐ（source 列の比較規則を落とさない）。
                    let mut def = col;
                    def.name = synthetic_name(pos);
                    def.nullable = true;
                    combined.columns.push(def);
                    pos
                }
            };
            Ok(synthetic_name(pos))
        };
        preds.extend(convert(c, &mut name_of)?);
    }
    let mut node_budget = crate::sql::udf_call::MAX_EXPR_NODES;
    let (metadata_filters, expr_filters, _rls, or_filters) =
        crate::sql::parser::bind_where_predicates(&preds, &combined, udfs, &mut node_budget, &[])?;
    // 候補行ごとの評価では embedding を復号しないため、VECTOR 列の参照は拒否する。
    if expr_filters
        .iter()
        .any(crate::sql::udf_call::references_embedding)
        || or_filters.iter().any(|g| g.references_embedding())
    {
        return Err(SqlSurfaceError::feature_not_supported(msgs.vector));
    }
    // `IS [NOT] NULL` はメタデータフィルタとして束縛され `references_embedding` に現れない。
    // 評価は埋め込みを復号せず VECTOR 列が常に NULL に見えるため、OR 群の内側も含めて拒否する
    // （通すと `IS NULL` が全行で真になり、更新・削除対象が過大になる fail-open）。
    let mut vector_ref = metadata_filters
        .iter()
        .any(|f| is_vector_slot(&combined, f.column_index()));
    for g in &or_filters {
        g.visit_column_indices(&mut |i| vector_ref |= is_vector_slot(&combined, i));
    }
    if vector_ref {
        return Err(SqlSurfaceError::feature_not_supported(msgs.vector));
    }
    Ok(JoinedResidual {
        source_columns: columns,
        metadata_filters,
        expr_filters,
        or_filters,
    })
}
