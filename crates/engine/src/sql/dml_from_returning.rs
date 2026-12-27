//! `UPDATE … FROM`／`DELETE … USING` の `RETURNING`（Issue #1756・SQL-53 のポインタ）の
//! 束縛・投影・収集を担う。FROM／USING 側の列も参照できる点だけが従来の `RETURNING`
//! （[`crate::sql::returning`]）との違いで、対象表の列は `returning::project_row` へ委譲する
//! （第 2 の投影実装を作らず、対象表の列だけを参照する場合は従来と同じ列・行を保証する）。
//!
//! - 名前解決は `sql::relation::BindingScope`（`relations[0]` = 対象表、`relations[1..]` =
//!   FROM／USING の宣言順）に委譲する。RLS（RLS-10 のポインタ）は呼び出し側の走査が書き込む
//!   セッションの `PolicyContext` で各表を独立に評価して担保し、ここでは対象行の再判定
//!   （[`joined_returning_collector`]）だけを行う。
//! - 結線（Issue #3204）: 構文段（`parse_dml_from_returning_clause`）→ 束縛（`sql::dml_from`）→
//!   計画（`sql::join::dml_plan` が [`BoundFromReturning::assign_source_cells`] でセル位置を確定）
//!   → 実行（`core::dml_join_exec` が [`joined_returning_collector`] を組み立てる）。
//! - 受理範囲（Issue #3251・#3557）: 任意の relation の列参照への `AS` 別名と、式・組み込み関数・UDF。
//!   式は `parser::bind_returning_with_udfs`・[`returning::ReturningProjector`] へ委譲する（第 2 の式
//!   評価器を作らない）。FROM／USING 側の列を含む式は、合成スキーマ「対象列 ++ source の取り出し列」で
//!   束縛し、行ごとに source のセルを借用形へ写して評価する。VECTOR・HALFVEC・INT8VEC・BIT の source
//!   列は `SELECT` が受理する位置だけを受理し、ほかは `0A000`（`docs/design/sql-returning.md`）。

use crate::catalog::ColumnType;
use crate::policy::PolicyContext;
use crate::row_codec::{ScalarRef, Value};
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::exec::{Cell, ColumnMeta, ResultRow};
use crate::sql::parser::ProjectedColumn;
use crate::sql::relation::{BindingScope, ColumnRef, ColumnSlot};
use crate::sql::returning::{self, MAX_RETURNING_RESULT_BYTES};
use crate::tenant::{CapturedRow, CapturedRowOrigin, TenantWriteError};

/// `RETURNING` 項目数の構文段上限（無制限確保の防止。JOIN の SELECT 項目上限と同値）。
pub(crate) const MAX_DML_FROM_RETURNING_ITEMS: usize = 4096;

/// 構文段が返す `RETURNING` 項目 1 つ。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DmlFromReturningItem {
    /// 裸の `*`（対象表に続けて FROM／USING の各表を宣言順に展開）。
    All,
    /// `<公開名>.*`。
    QualifiedAll(String),
    /// 列参照（修飾あり・なし）。
    Column(ColumnRef),
    /// `AS` 別名付きの列参照（任意の relation の列・疑似列 `id`。Issue #3251）。
    AliasedColumn(ColumnRef, String),
    /// 式項目（Issue #3251・#3557）。`item` は `SelectItem::Expr` で、式中の列参照は出現順に
    /// プレースホルダ識別子（`dml_from::SET_REF_PREFIX`）へ置き換え済み。`refs[k]` がプレースホルダ
    /// `k` の元の参照（修飾の有無とも保持）で、解決は束縛段が行う。
    ///
    /// **BREAKING CHANGE**（Issue #3557）: `unqualified` を `refs` へ置き換えた。
    Expr {
        item: crate::sql::allowlist::SelectItem,
        refs: Vec<ColumnRef>,
        /// 距離演算子の右辺が Prepared Describe 用の `$n` のダミー値か（Parse だけが立てる）。
        placeholder: bool,
    },
    /// `merge_action()`（`MERGE ... RETURNING` の最上位項目だけ。Issue #3356。`AS` 別名つき）。
    MergeAction { alias: Option<String> },
}

/// 構文段が返す `RETURNING` 句（FROM／USING つき UPDATE／DELETE 専用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DmlFromReturning {
    pub(crate) items: Vec<DmlFromReturningItem>,
    /// 句のキーワードより後ろにある、括弧深度 0 の識別子 `returning`（別名など）の数。
    /// [`crate::sql::params::returning_distance_param_mask`] が句の開始を特定するのに使う。
    pub(crate) returning_idents_after: usize,
}

impl DmlFromReturning {
    /// `$n` 由来の距離項目へ印を付ける（`mask` は項目と同じ添字）。印の付いた項目だけ、束縛が
    /// ダミー値のリテラル解析を省く（実リテラルは Describe でも検証する）。
    pub(crate) fn mark_placeholder_items(&mut self, mask: &[bool]) {
        for (item, marked) in self.items.iter_mut().zip(mask) {
            if let DmlFromReturningItem::Expr { placeholder, .. } = item {
                *placeholder = *marked;
            }
        }
    }
}

/// 束縛済みの出力列 1 つ。`relation` は [`BindingScope`] 内の位置（0 = 対象表）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FromReturningColumn {
    pub(crate) relation: usize,
    pub(crate) slot: ColumnSlot,
    pub(crate) meta: ColumnMeta,
    /// 対象表（`relation == 0`）の列だけが持つ、[`BoundFromReturning::target_projection`] 内の位置。
    target_pos: Option<usize>,
    /// FROM／USING 側の列が読む、一致行 `cells` 内の位置。計画段（[`BoundFromReturning::assign_source_cells`]）
    /// が確定する。未確定のまま射影すると `XX000`（fail-closed）。
    source_cell: Option<usize>,
    /// `merge_action()` の項目か（Issue #3356。`relation`・`slot` は意味を持たず、行ごとの操作名の text セルになる）。
    merge_action: bool,
}

/// 式が読む FROM／USING 側の列 1 つ（Issue #3557）。合成スキーマの `target_len + k` 番目の列に対応する。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ReturningSourceInput {
    pub(crate) relation: usize,
    pub(crate) slot: ColumnSlot,
    ty: crate::catalog::ColumnType,
    /// 一致行 `cells` 内の位置。計画段（[`BoundFromReturning::assign_source_cells`]）が確定する。
    source_cell: Option<usize>,
}

/// 束縛済みの `RETURNING`。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct BoundFromReturning {
    pub(crate) columns: Vec<FromReturningColumn>,
    /// 対象表側（`relation == 0`）の出力列の投影（出力順）。式項目（`Computed`）を含みうる。
    /// 評価は文ごとに 1 回作る [`returning::ReturningProjector`] が行う。
    target_projection: Vec<ProjectedColumn>,
    /// 式が読む FROM／USING 側の列（重複なし。合成スキーマの対象列の後ろへ同じ順で並ぶ）。
    source_inputs: Vec<ReturningSourceInput>,
    /// `target_projection` と並行で、その項目が埋め込みを読む source VECTOR の `source_inputs` 内の位置。
    source_vectors: Vec<Option<usize>>,
    /// 式の評価に使う合成スキーマ（対象表 ++ `source_inputs`）。source 参照の式があるときだけ `Some`。
    eval_schema: Option<crate::catalog::TableSchema>,
}

impl BoundFromReturning {
    /// 対象表側の投影を評価する [`returning::ReturningProjector`] を作る（文ごとに 1 回。式は
    /// この時点でコンパイルされ、行ごとの評価で評価スタックを使い回す）。
    pub(crate) fn projector<'a>(
        &'a self,
        target_schema: &crate::catalog::TableSchema,
    ) -> returning::ReturningProjector<'a> {
        let projector = match &self.eval_schema {
            Some(eval) => returning::ReturningProjector::with_target_len(
                &self.target_projection,
                eval,
                target_schema.columns.len(),
            ),
            None => returning::ReturningProjector::new(&self.target_projection, target_schema),
        };
        projector.for_joined_dml(&self.source_vectors)
    }

    /// 式が読む FROM／USING 側の列（relation, 列スロット）。計画段が走査列へ載せる（Issue #3557）。
    pub(crate) fn source_input_slots(&self) -> impl Iterator<Item = (usize, ColumnSlot)> + '_ {
        self.source_inputs.iter().map(|i| (i.relation, i.slot))
    }

    /// FROM／USING 側（`relation >= 1`）の各出力列が読むセル位置を確定する。`locate` は
    /// （relation, 列スロット）から一致行 `cells` 内の位置を返す（呼び出し元の走査投影の
    /// 並びだけが知っている。ここに全列レイアウトの前提を持ち込まない）。
    pub(crate) fn assign_source_cells(
        &mut self,
        mut locate: impl FnMut(usize, ColumnSlot) -> Result<usize, SqlSurfaceError>,
    ) -> Result<(), SqlSurfaceError> {
        for col in &mut self.columns {
            if col.relation != 0 {
                col.source_cell = Some(locate(col.relation, col.slot)?);
            }
        }
        for input in &mut self.source_inputs {
            input.source_cell = Some(locate(input.relation, input.slot)?);
        }
        Ok(())
    }
}

/// FROM／USING 側の 1 行。`cells` の並びは走査の投影順
/// （[`BoundFromReturning::assign_source_cells`] で確定した位置が指す）。
#[derive(Debug, Clone, Copy)]
pub(crate) struct FromRowRef<'a> {
    pub(crate) cells: &'a [Cell],
}

fn bug(detail: &str) -> SqlSurfaceError {
    SqlSurfaceError::Internal {
        detail: format!("RETURNING (FROM/USING) projection mismatch: {detail}"),
    }
}

/// 出力列数の上限検査と確保を済ませてから 1 列を積む。`target` は対象表側の投影（`relation == 0` の
/// ときだけ `Some`）。
fn push_entry(
    acc: &mut BoundFromReturning,
    relation: usize,
    slot: ColumnSlot,
    meta: ColumnMeta,
    target: Option<ProjectedColumn>,
) -> Result<(), SqlSurfaceError> {
    if acc.columns.len() >= MAX_DML_FROM_RETURNING_ITEMS {
        return Err(SqlSurfaceError::payload_too_large(
            "too many RETURNING columns",
        ));
    }
    acc.columns
        .try_reserve(1)
        .map_err(|e| SqlSurfaceError::Internal {
            detail: format!("failed to reserve RETURNING columns: {e}"),
        })?;
    let target_pos = match target {
        Some(projected) => {
            acc.target_projection
                .try_reserve(1)
                .map_err(|e| SqlSurfaceError::Internal {
                    detail: format!("failed to reserve RETURNING columns: {e}"),
                })?;
            acc.source_vectors
                .try_reserve(1)
                .map_err(|e| SqlSurfaceError::Internal {
                    detail: format!("failed to reserve RETURNING columns: {e}"),
                })?;
            acc.target_projection.push(projected);
            acc.source_vectors.push(None);
            Some(acc.target_projection.len().saturating_sub(1))
        }
        None => None,
    };
    acc.columns.push(FromReturningColumn {
        relation,
        slot,
        meta,
        target_pos,
        source_cell: None,
        merge_action: false,
    });
    Ok(())
}

/// 列参照 1 つを積む。`alias` があれば出力名だけを別名にする（値・型は別名なしと同じ）。
fn push_column(
    acc: &mut BoundFromReturning,
    relation: usize,
    slot: ColumnSlot,
    alias: Option<&str>,
    scope: &BindingScope<'_>,
) -> Result<(), SqlSurfaceError> {
    let (_, schema) = scope
        .relations()
        .get(relation)
        .ok_or_else(|| bug("relation index out of range"))?;
    let (meta, projected) = match slot {
        ColumnSlot::Id => match alias {
            Some(a) => (
                crate::sql::exec::aliased_id_column_meta(a),
                ProjectedColumn::AliasedId {
                    name: a.to_string(),
                },
            ),
            None => (ColumnMeta::Id, ProjectedColumn::Id),
        },
        ColumnSlot::Column(index) => {
            let col = schema
                .columns
                .get(index)
                .ok_or_else(|| bug("column index out of range"))?;
            let name = alias.map_or_else(|| col.name.clone(), str::to_string);
            (
                ColumnMeta::Scalar {
                    name: name.clone(),
                    ty: col.ty.clone(),
                },
                ProjectedColumn::Column { index, name },
            )
        }
    };
    push_entry(
        acc,
        relation,
        slot,
        meta,
        (relation == 0).then_some(projected),
    )
}

/// 1 relation 分の `*` 展開（従来方式の表だけ疑似列 `id` を先頭に置く）。
fn expand_relation(
    out: &mut BoundFromReturning,
    relation: usize,
    scope: &BindingScope<'_>,
) -> Result<(), SqlSurfaceError> {
    let (_, schema) = scope
        .relations()
        .get(relation)
        .ok_or_else(|| bug("relation index out of range"))?;
    match scope.visible_columns(relation) {
        // ビューを source にした relation（Issue #3292）は公開列だけを公開順に並べる。
        // 疑似列 `id` は一覧に含まれ、基底表が持つときだけ展開する。
        Some(visible) => {
            for name in visible {
                if name == "id" && schema.has_pseudo_id() {
                    push_column(out, relation, ColumnSlot::Id, None, scope)?;
                } else if let Some(index) = schema.columns.iter().position(|c| &c.name == name) {
                    push_column(out, relation, ColumnSlot::Column(index), None, scope)?;
                }
            }
        }
        None => {
            if schema.has_pseudo_id() {
                push_column(out, relation, ColumnSlot::Id, None, scope)?;
            }
            for index in 0..schema.columns.len() {
                push_column(out, relation, ColumnSlot::Column(index), None, scope)?;
            }
        }
    }
    Ok(())
}

/// 構文段の項目を [`BindingScope`] で解決する。裸の `*` は PG 17 と同じく対象表に続けて
/// FROM／USING の各表を宣言順に並べる（JOIN の `SELECT *` と同じ規則）。未知の修飾子は
/// `42P01`、曖昧な列は `42702`、未知列は束縛エラー（カタログの存在オラクルにしない）。
pub(crate) fn bind_from_returning(
    ret: &DmlFromReturning,
    scope: &BindingScope<'_>,
    udfs: &crate::sql::udf_call::UdfRegistry,
) -> Result<BoundFromReturning, SqlSurfaceError> {
    bind_returning_items(ret, scope, udfs, false)
}

/// `MERGE ... RETURNING` の束縛（Issue #3356）。裸の `*` は PostgreSQL 17 と同じく**元の全列に続けて
/// 対象の全列**を並べ（`UPDATE ... FROM` とは逆順）、`merge_action()` 項目は列名 `merge_action`・型 text。
/// スコープは relation 0 = 対象・1 = 元（`sql::merge_bind` の規約）。
pub(crate) fn bind_merge_returning(
    ret: &DmlFromReturning,
    scope: &BindingScope<'_>,
    udfs: &crate::sql::udf_call::UdfRegistry,
) -> Result<BoundFromReturning, SqlSurfaceError> {
    bind_returning_items(ret, scope, udfs, true)
}

/// [`bind_from_returning`]・[`bind_merge_returning`] の共有実体。`source_first` は裸の `*` の展開順
/// （真なら relation 1 以降を先、対象を最後）。
fn bind_returning_items(
    ret: &DmlFromReturning,
    scope: &BindingScope<'_>,
    udfs: &crate::sql::udf_call::UdfRegistry,
    source_first: bool,
) -> Result<BoundFromReturning, SqlSurfaceError> {
    if ret.items.len() > MAX_DML_FROM_RETURNING_ITEMS {
        return Err(SqlSurfaceError::payload_too_large(
            "too many RETURNING items",
        ));
    }
    let mut acc = BoundFromReturning {
        columns: Vec::new(),
        target_projection: Vec::new(),
        source_inputs: Vec::new(),
        source_vectors: Vec::new(),
        eval_schema: None,
    };
    for item in &ret.items {
        match item {
            DmlFromReturningItem::All => {
                if source_first {
                    for relation in (1..scope.len()).chain(std::iter::once(0)) {
                        expand_relation(&mut acc, relation, scope)?;
                    }
                } else {
                    for relation in 0..scope.len() {
                        expand_relation(&mut acc, relation, scope)?;
                    }
                }
            }
            DmlFromReturningItem::MergeAction { alias } => {
                let meta = ColumnMeta::Scalar {
                    name: alias.clone().unwrap_or_else(|| "merge_action".to_string()),
                    ty: crate::catalog::ColumnType::Text,
                };
                push_entry(&mut acc, 0, ColumnSlot::Id, meta, None)?;
                if let Some(last) = acc.columns.last_mut() {
                    last.merge_action = true;
                }
            }
            DmlFromReturningItem::QualifiedAll(qualifier) => {
                let relation = scope
                    .relations()
                    .iter()
                    .position(|(r, _)| r.matches_qualifier(qualifier))
                    .ok_or_else(|| SqlSurfaceError::undefined_table(qualifier.clone()))?;
                expand_relation(&mut acc, relation, scope)?;
            }
            DmlFromReturningItem::Column(colref) => {
                let resolved = scope.resolve(colref)?;
                push_column(&mut acc, resolved.relation(), resolved.slot(), None, scope)?;
            }
            DmlFromReturningItem::AliasedColumn(colref, alias) => {
                let resolved = scope.resolve(colref)?;
                push_column(
                    &mut acc,
                    resolved.relation(),
                    resolved.slot(),
                    Some(alias),
                    scope,
                )?;
            }
            DmlFromReturningItem::Expr {
                item,
                refs,
                placeholder,
            } => {
                bind_expr_item(&mut acc, item, refs, *placeholder, scope, udfs)?;
            }
        }
    }
    Ok(acc)
}

/// 合成スキーマ上の FROM／USING 側の列 `k` の名前。NUL を含むため利用者の識別子と衝突しない
/// （SET の `\u{0}src` とは別の接頭辞）。
fn source_input_name(k: usize) -> String {
    format!("{SOURCE_INPUT_PREFIX}{k}")
}

/// FROM／USING 側の合成列名の接頭辞。
const SOURCE_INPUT_PREFIX: &str = "\u{0}retsrc";

/// 束縛エラーの文言に混ざった合成名（`prefix`＋添字）を、`names`（合成名と利用者が書いた列名の対）で利用者の名前へ戻す。
/// 対に無い合成名は固定語へ丸める（合成名を結果へ漏らさない。fail-closed）。変換は
/// [`SqlSurfaceError::map_text`] で行い、どの variant でも元の SQLSTATE を保つ。
pub(crate) fn scrub_synthetic_names(
    err: SqlSurfaceError,
    prefix: &str,
    names: &[(String, String)],
) -> SqlSurfaceError {
    let fix = |text: &str| {
        let mut out = text.to_string();
        // 添字の大きい名前から置き換える（`retsrc1` が `retsrc10` の接頭辞になるため）。
        let mut sorted: Vec<&(String, String)> = names.iter().collect();
        sorted.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| b.0.cmp(&a.0)));
        // `{:?}` で整形した文言では NUL がエスケープされるため、生の形とエスケープ形の両方を置き換える。
        for (synthetic, user) in sorted {
            out = out.replace(synthetic.as_str(), user);
            out = out.replace(&synthetic.escape_debug().to_string(), user);
        }
        // 対に無い合成名（NUL＋接頭辞＋添字）は固定語へ丸める。
        for form in [prefix.to_string(), prefix.escape_debug().to_string()] {
            while let Some(pos) = out.find(&form) {
                let digits = out[pos + form.len()..]
                    .chars()
                    .take_while(char::is_ascii_digit)
                    .count();
                out.replace_range(pos..pos + form.len() + digits, "column");
            }
        }
        out.replace('\0', "")
    };
    err.map_text(&fix)
}

/// 式項目 1 つを束縛する。参照は同じスコープで解決し（`42P01`・`42702`・`42703`）、対象表の列だけなら
/// 元の列名へ戻して対象表のスキーマで、FROM／USING 側を含むなら合成スキーマで束縛する。
fn bind_expr_item(
    acc: &mut BoundFromReturning,
    item: &crate::sql::allowlist::SelectItem,
    refs: &[ColumnRef],
    placeholder: bool,
    scope: &BindingScope<'_>,
    udfs: &crate::sql::udf_call::UdfRegistry,
) -> Result<(), SqlSurfaceError> {
    let crate::sql::allowlist::SelectItem::Expr { expr, alias } = item else {
        return Err(bug("expression item has an unexpected shape"));
    };
    let resolved = refs
        .iter()
        .map(|r| scope.resolve(r))
        .collect::<Result<Vec<_>, _>>()?;
    let (_, target_schema) = scope
        .relations()
        .first()
        .ok_or_else(|| bug("target relation missing"))?;
    let user_names: Vec<String> = refs.iter().map(|r| r.name().to_string()).collect();
    // 合成名（累積添字 k）と利用者が書いた列名の対。エラー文言を戻すのに使う。
    let mut synthetic_names: Vec<(String, String)> = Vec::new();
    let uses_source = resolved.iter().any(|r| r.relation() != 0);
    let mut names = Vec::with_capacity(resolved.len());
    for (r, user_name) in resolved.iter().zip(&user_names) {
        if r.relation() == 0 {
            names.push(crate::sql::dml_from::target_slot_name(r, target_schema)?);
            continue;
        }
        // 疑似列 `id` は BIGINT の列として扱う（値は評価時に検査つきで変換する）。
        let ty = match r.slot() {
            ColumnSlot::Id => crate::catalog::ColumnType::BigInt,
            ColumnSlot::Column(_) => r
                .column_type()
                .cloned()
                .ok_or_else(|| bug("source column type missing"))?,
        };
        if !returning_source_type_supported(&ty) {
            return Err(unsupported_source_type());
        }
        let k = match acc
            .source_inputs
            .iter()
            .position(|i| i.relation == r.relation() && i.slot == r.slot())
        {
            Some(k) => k,
            None => {
                let eval = acc
                    .eval_schema
                    .get_or_insert_with(|| (*target_schema).clone());
                let k = acc.source_inputs.len();
                eval.columns.push(crate::catalog::ColumnDef::new(
                    source_input_name(k),
                    ty.clone(),
                    true,
                ));
                acc.source_inputs.push(ReturningSourceInput {
                    relation: r.relation(),
                    slot: r.slot(),
                    ty,
                    source_cell: None,
                });
                k
            }
        };
        synthetic_names.push((source_input_name(k), user_name.clone()));
        names.push(source_input_name(k));
    }
    let mapped = crate::sql::dml_from::restore_set_refs(expr, &names);
    check_projected_operator(&mapped, &resolved)?;
    check_source_positions(&mapped, &acc.source_inputs)?;
    let source_vector = single_source_vector(&resolved, &acc.source_inputs)?;
    // 既定の列名は利用者が書いた名前から求める（合成名を結果の列名へ出さない）。
    let alias = match alias {
        Some(a) => Some(a.clone()),
        None if uses_source => Some(crate::sql::parser::default_expr_alias(
            &crate::sql::dml_from::restore_set_refs(expr, &user_names),
        )),
        None => None,
    };
    let projection =
        crate::sql::allowlist::Projection::Items(vec![crate::sql::allowlist::SelectItem::Expr {
            expr: mapped,
            alias,
        }]);
    // 評価器が持つ行の埋め込みは 1 本で、束縛も最初の VECTOR 列を見る。source の VECTOR を読む式の
    // 束縛中だけ、ほかの VECTOR 列を式で参照できない型へ差し替える。
    let hidden = match (acc.eval_schema.as_mut(), source_vector) {
        (Some(eval), Some(k)) => hide_other_vector_columns(eval, target_schema.columns.len() + k),
        _ => Vec::new(),
    };
    let schema = match (&acc.eval_schema, uses_source) {
        (Some(eval), true) => eval,
        _ => target_schema,
    };
    // `$n` の Describe だけ、距離演算子の右辺のダミー値を `SELECT` の Describe と同じく扱う
    // （VECTOR・HALFVEC は解析を省き、INT8VEC は同じ次元のゼロベクトルへ置き換える）。
    let projection = match projection {
        crate::sql::allowlist::Projection::Items(items) if placeholder => {
            crate::sql::allowlist::Projection::Items(
                items
                    .iter()
                    .map(|item| crate::sql::int8vec_knn::placeholder_item(item, schema))
                    .collect(),
            )
        }
        other => other,
    };
    let guard = placeholder.then(crate::sql::udf_call::DistancePlaceholderGuard::enter);
    let bound = crate::sql::parser::bind_returning_with_udfs(Some(&projection), schema, udfs);
    drop(guard);
    if let Some(eval) = acc.eval_schema.as_mut() {
        restore_vector_columns(eval, hidden);
    }
    let mut bound = bound
        .map_err(|e| scrub_synthetic_names(e, SOURCE_INPUT_PREFIX, &synthetic_names))?
        .ok_or_else(|| bug("expression item not bound"))?;
    let schema = match (&acc.eval_schema, uses_source) {
        (Some(eval), true) => eval,
        _ => target_schema,
    };
    let (Some(projected), None) = (bound.pop(), bound.pop()) else {
        return Err(bug("expression item bound to an unexpected column count"));
    };
    let meta = returning::column_meta(std::slice::from_ref(&projected), schema)?
        .into_iter()
        .next()
        .ok_or_else(|| bug("expression item has no column meta"))?;
    // 式項目は対象表側の投影（`slot` は FROM／USING 側の位置解決にだけ使うため未使用）。
    push_entry(acc, 0, ColumnSlot::Id, meta, Some(projected))?;
    if let Some(last) = acc.source_vectors.last_mut() {
        *last = source_vector;
    }
    Ok(())
}

/// `RETURNING` の式が参照できる source 列の型。SET の式より広い（`source_type_supported` は SET と
/// 共有するため変えない）。
fn returning_source_type_supported(ty: &ColumnType) -> bool {
    crate::sql::join::dml_plan::source_type_supported(ty)
        || matches!(
            ty,
            ColumnType::Vector(_)
                | ColumnType::HalfVec(_)
                | ColumnType::Int8Vec(_)
                | ColumnType::Bit(_)
        )
}

fn unsupported_source_type() -> SqlSurfaceError {
    SqlSurfaceError::feature_not_supported(
        "RETURNING: the FROM/USING column type is not supported in an expression",
    )
}

/// 距離演算子の項目は `SELECT` の投影が受理する組だけを通す。VECTOR・HALFVEC 列の `<->`・`<+>` は
/// `SELECT` と同じ `0A000`（INT8VEC は束縛段が判定する）。
fn check_projected_operator(
    expr: &crate::sql::udf_call::Expr,
    resolved: &[crate::sql::relation::ResolvedColumn],
) -> Result<(), SqlSurfaceError> {
    use crate::sql::lexer::DistanceKind;
    let crate::sql::udf_call::Expr::VectorDistance { kind, .. } = expr else {
        return Ok(());
    };
    let op = match kind {
        DistanceKind::L2 => "<->",
        DistanceKind::L1 => "<+>",
        DistanceKind::Cosine | DistanceKind::NegativeInnerProduct => return Ok(()),
    };
    if resolved.iter().any(|r| {
        matches!(
            r.column_type(),
            Some(ColumnType::Vector(_) | ColumnType::HalfVec(_))
        )
    }) {
        return Err(SqlSurfaceError::feature_not_supported(format!(
            "distance operator {op} is not supported yet"
        )));
    }
    Ok(())
}

/// HALFVEC・INT8VEC・BIT の source 参照が、`SELECT` が受理する位置（距離演算子・距離関数の直接の
/// 引数）にだけあることを確かめる。外れる参照は `0A000`。
fn check_source_positions(
    expr: &crate::sql::udf_call::Expr,
    inputs: &[ReturningSourceInput],
) -> Result<(), SqlSurfaceError> {
    use crate::sql::udf_call::Expr;
    let restricted = |e: &Expr| -> Option<&ColumnType> {
        let Expr::Ident(name) = e else {
            return None;
        };
        inputs
            .iter()
            .enumerate()
            .find(|(k, _)| *name == source_input_name(*k))
            .map(|(_, i)| &i.ty)
            .filter(|ty| {
                matches!(
                    ty,
                    ColumnType::HalfVec(_) | ColumnType::Int8Vec(_) | ColumnType::Bit(_)
                )
            })
    };
    let (mut total, mut placed) = (0usize, 0usize);
    let mut stack = vec![expr];
    while let Some(e) = stack.pop() {
        if restricted(e).is_some() {
            total = total.saturating_add(1);
        }
        let allowed: fn(&ColumnType) -> bool = match e {
            Expr::VectorDistance { .. } => {
                |ty| matches!(ty, ColumnType::HalfVec(_) | ColumnType::Int8Vec(_))
            }
            Expr::Call { name, .. } => match name.to_ascii_lowercase().as_str() {
                "l2_distance" | "cosine_distance" | "inner_product" | "l1_distance" => {
                    |ty| matches!(ty, ColumnType::HalfVec(_))
                }
                "hamming_distance" | "jaccard_distance" => |ty| matches!(ty, ColumnType::Bit(_)),
                _ => |_| false,
            },
            _ => |_| false,
        };
        let before = stack.len();
        crate::sql::allowlist::push_expr_children(e, &mut stack);
        let direct = stack
            .iter()
            .skip(before)
            .filter(|child| restricted(child).is_some_and(allowed))
            .count();
        placed = placed.saturating_add(direct);
    }
    if total != placed {
        return Err(unsupported_source_type());
    }
    Ok(())
}

/// 式が source の VECTOR 列を読むなら、その `source_inputs` 内の位置を返す。別の VECTOR 列（対象表を
/// 含む）も読む式は、行の埋め込みが 1 本しか無いため `0A000`。
fn single_source_vector(
    resolved: &[crate::sql::relation::ResolvedColumn],
    inputs: &[ReturningSourceInput],
) -> Result<Option<usize>, SqlSurfaceError> {
    let mut vectors = resolved
        .iter()
        .filter(|r| matches!(r.column_type(), Some(ColumnType::Vector(_))))
        .map(|r| (r.relation(), r.slot()));
    let Some(first) = vectors.next() else {
        return Ok(None);
    };
    if vectors.any(|other| other != first) {
        return Err(SqlSurfaceError::feature_not_supported(
            "RETURNING: an expression cannot read more than one VECTOR column",
        ));
    }
    if first.0 == 0 {
        return Ok(None);
    }
    inputs
        .iter()
        .position(|i| (i.relation, i.slot) == first)
        .map(Some)
        .ok_or_else(|| bug("source vector input missing"))
}

/// 位置 `keep` 以外の VECTOR 列の型を `BYTEA` へ差し替え、元の型を返す。
fn hide_other_vector_columns(
    schema: &mut crate::catalog::TableSchema,
    keep: usize,
) -> Vec<(usize, ColumnType)> {
    schema
        .columns
        .iter_mut()
        .enumerate()
        .filter(|(i, c)| *i != keep && matches!(c.ty, ColumnType::Vector(_)))
        .map(|(i, c)| (i, std::mem::replace(&mut c.ty, ColumnType::Bytea)))
        .collect()
}

fn restore_vector_columns(
    schema: &mut crate::catalog::TableSchema,
    hidden: Vec<(usize, ColumnType)>,
) {
    for (i, ty) in hidden {
        if let Some(column) = schema.columns.get_mut(i) {
            column.ty = ty;
        }
    }
}

/// 列メタデータ（`RowDescription` 相当）。
pub(crate) fn column_meta(bound: &BoundFromReturning) -> Vec<ColumnMeta> {
    bound.columns.iter().map(|c| c.meta.clone()).collect()
}

/// FROM／USING 側セルの予算つき複製（確保前に累計を検証する）。
fn clone_from_cell(cell: &Cell, budget: &mut usize) -> Result<Cell, SqlSurfaceError> {
    let add = crate::sql::join::cell_payload_bytes(cell);
    let next = budget.saturating_add(add);
    if next > MAX_RETURNING_RESULT_BYTES {
        return Err(SqlSurfaceError::payload_too_large(
            "RETURNING result exceeds capacity",
        ));
    }
    *budget = next;
    Ok(cell.clone())
}

/// 式が読む FROM／USING 側のセル 1 つ。範囲外・未確定の位置は `XX000`。
fn source_input_cell<'a>(
    input: &ReturningSourceInput,
    from_rows: &[FromRowRef<'a>],
) -> Result<&'a Cell, SqlSurfaceError> {
    let side = from_rows
        .get(input.relation.saturating_sub(1))
        .ok_or_else(|| bug("FROM/USING row missing"))?;
    let pos = input
        .source_cell
        .ok_or_else(|| bug("FROM/USING cell position unresolved"))?;
    side.cells
        .get(pos)
        .ok_or_else(|| bug("FROM/USING cell index out of range"))
}

/// 借用形がセルと異なる型（配列・HALFVEC・INT8VEC）の行ごとの所有バッファを作る（それ以外の型では
/// 確保しない）。HALFVEC・INT8VEC のセルは f32 へ広げた `Cell::Vector` なので、列の表現へ戻す。
fn source_payloads(
    bound: &BoundFromReturning,
    from_rows: &[FromRowRef<'_>],
) -> Result<Vec<Option<Vec<u8>>>, SqlSurfaceError> {
    bound
        .source_inputs
        .iter()
        .map(
            |input| match (&input.ty, source_input_cell(input, from_rows)?) {
                (_, Cell::Array(a)) => {
                    let mut buf = Vec::new();
                    crate::row_codec::write_array_elements_payload(&mut buf, a)
                        .map_err(|_| bug("source array column could not be re-encoded"))?;
                    Ok(Some(buf))
                }
                (ColumnType::HalfVec(dim), Cell::Vector(v)) => halfvec_payload(v, *dim).map(Some),
                (ColumnType::Int8Vec(dim), Cell::Vector(v)) => int8vec_payload(v, *dim).map(Some),
                _ => Ok(None),
            },
        )
        .collect()
}

fn check_dimension(v: &[f32], dim: u32) -> Result<(), SqlSurfaceError> {
    if u32::try_from(v.len()).ok() != Some(dim) {
        return Err(bug("source vector cell has an unexpected dimension"));
    }
    Ok(())
}

fn reserve_payload(len: usize) -> Result<Vec<u8>, SqlSurfaceError> {
    let mut buf = Vec::new();
    buf.try_reserve_exact(len).map_err(|_| {
        SqlSurfaceError::payload_too_large("RETURNING source vector exceeds available memory")
    })?;
    Ok(buf)
}

/// f32 へ広げた HALFVEC を f16 の LE 並びへ戻す。丸めが起きる値は `XX000`。
fn halfvec_payload(v: &[f32], dim: u32) -> Result<Vec<u8>, SqlSurfaceError> {
    check_dimension(v, dim)?;
    let mut buf = reserve_payload(v.len().saturating_mul(2))?;
    for x in v {
        let bits = crate::f16::f32_to_f16_bits(*x);
        if crate::f16::f16_bits_to_f32(bits) != *x {
            return Err(bug("source halfvec cell is not representable"));
        }
        buf.extend_from_slice(&bits.to_le_bytes());
    }
    Ok(buf)
}

/// f32 へ広げた INT8VEC を i8 の並びへ戻す。範囲外・小数は `XX000`。
fn int8vec_payload(v: &[f32], dim: u32) -> Result<Vec<u8>, SqlSurfaceError> {
    check_dimension(v, dim)?;
    let mut buf = reserve_payload(v.len())?;
    for x in v {
        let narrowed = *x as i8;
        if f32::from(narrowed) != *x {
            return Err(bug("source int8vec cell is not representable"));
        }
        buf.extend_from_slice(&narrowed.to_le_bytes());
    }
    Ok(buf)
}

/// 式が読む FROM／USING 側の値の借用形（2 つとも長さは `source_inputs` と同じ）。
struct SourceView<'a> {
    scalars: Vec<Option<ScalarRef<'a>>>,
    vectors: Vec<Option<&'a [f32]>>,
}

impl<'a> SourceView<'a> {
    fn with_capacity(len: usize) -> Result<Self, SqlSurfaceError> {
        let mut view = Self {
            scalars: Vec::new(),
            vectors: Vec::new(),
        };
        view.scalars
            .try_reserve(len)
            .and_then(|()| view.vectors.try_reserve(len))
            .map_err(|e| SqlSurfaceError::Internal {
                detail: format!("failed to reserve RETURNING source view: {e}"),
            })?;
        Ok(view)
    }

    /// 元の行が無い `MERGE` の BY SOURCE の行（すべて NULL）。
    fn all_null(len: usize) -> Result<Self, SqlSurfaceError> {
        let mut view = Self::with_capacity(len)?;
        view.scalars.resize(len, None);
        view.vectors.resize(len, None);
        Ok(view)
    }

    fn inputs(&self) -> returning::JoinedInputs<'_> {
        returning::JoinedInputs {
            scalars: &self.scalars,
            vectors: &self.vectors,
        }
    }
}

/// 式が読む FROM／USING 側のセルを評価用の借用形へ写す。疑似列 `id` は `i64` に収まらない値を
/// `22003` で拒否する（NULL へ丸めない）。型・次元・ビット長がセルと食い違えば `XX000`。
fn source_view<'a>(
    bound: &BoundFromReturning,
    from_rows: &[FromRowRef<'a>],
    payloads: &'a [Option<Vec<u8>>],
) -> Result<SourceView<'a>, SqlSurfaceError> {
    let mut view = SourceView::with_capacity(bound.source_inputs.len())?;
    for (input, payload) in bound.source_inputs.iter().zip(payloads) {
        let cell = source_input_cell(input, from_rows)?;
        let mut vector = None;
        let value = if input.slot == ColumnSlot::Id {
            match cell {
                Cell::Null => None,
                Cell::Integer(v) => {
                    Some(i64::try_from(*v).map(ScalarRef::BigInt).map_err(|_| {
                        SqlSurfaceError::numeric_out_of_range("bigint out of range")
                    })?)
                }
                Cell::SignedInteger(v) => Some(ScalarRef::BigInt(*v)),
                _ => return Err(bug("source pseudo id cell has an unexpected type")),
            }
        } else {
            match (&input.ty, cell) {
                (_, Cell::Null) => None,
                (ColumnType::Vector(dim), Cell::Vector(v)) => {
                    check_dimension(v, *dim)?;
                    vector = Some(v.as_slice());
                    // 値は `vectors` から読む。スカラー位置は型不一致の番兵にする。
                    Some(ScalarRef::Bytes(&[]))
                }
                (ColumnType::HalfVec(_), Cell::Vector(_)) => Some(ScalarRef::HalfVec(
                    payload
                        .as_deref()
                        .ok_or_else(|| bug("source halfvec payload missing"))?,
                )),
                (ColumnType::Int8Vec(_), Cell::Vector(_)) => Some(ScalarRef::Int8Vec(
                    payload
                        .as_deref()
                        .ok_or_else(|| bug("source int8vec payload missing"))?,
                )),
                (ColumnType::Bit(len), Cell::Bit(b)) if b.bit_len() == *len => {
                    Some(ScalarRef::Bit(b.as_bit_ref()))
                }
                (
                    ColumnType::Vector(_)
                    | ColumnType::HalfVec(_)
                    | ColumnType::Int8Vec(_)
                    | ColumnType::Bit(_),
                    _,
                ) => return Err(bug("source cell does not match the column type")),
                _ => crate::sql::join::dml::source_scalar(cell, &input.ty, payload.as_deref())?,
            }
        };
        view.scalars.push(value);
        view.vectors.push(vector);
    }
    Ok(view)
}

/// 対象行 1 行と、その SET／削除判定に使った FROM／USING 側の一致行から結果行を組む。
/// `from_rows` の `relation - 1` 番目が relation `relation` の行（`BindingScope` の
/// 宣言順）。対象側のセル（式項目を含む）は `eval`（[`BoundFromReturning::projector`]）が 1 回で
/// 評価して出力位置へ配る。範囲外は `XX000`。
pub(crate) fn project_joined_row(
    target_id: u64,
    target_values: &[Value],
    from_rows: &[FromRowRef<'_>],
    bound: &BoundFromReturning,
    eval: &mut returning::ReturningProjector<'_>,
    budget: &mut usize,
) -> Result<ResultRow, SqlSurfaceError> {
    let mut cells = Vec::new();
    cells
        .try_reserve(bound.columns.len())
        .map_err(|e| SqlSurfaceError::Internal {
            detail: format!("failed to reserve RETURNING cells: {e}"),
        })?;
    // 対象表側の出力列は 1 回の投影でまとめて評価する（列が無ければ評価しない）。式が読む
    // FROM／USING 側のセルは借用形へ写して渡す（Issue #3557）。
    let mut target_cells = if bound.target_projection.is_empty() {
        Vec::new()
    } else {
        let payloads = source_payloads(bound, from_rows)?;
        let view = source_view(bound, from_rows, &payloads)?;
        eval.project_row_joined(target_id, target_values, view.inputs(), budget)?
            .cells
    };
    for col in &bound.columns {
        if col.relation == 0 {
            let pos = col
                .target_pos
                .ok_or_else(|| bug("target projection missing"))?;
            let cell = target_cells
                .get_mut(pos)
                .map(|c| std::mem::replace(c, Cell::Null))
                .ok_or_else(|| bug("empty target projection"))?;
            cells.push(cell);
            continue;
        }
        let side = from_rows
            .get(col.relation.saturating_sub(1))
            .ok_or_else(|| bug("FROM/USING row missing"))?;
        let pos = col
            .source_cell
            .ok_or_else(|| bug("FROM/USING cell position unresolved"))?;
        let cell = side
            .cells
            .get(pos)
            .ok_or_else(|| bug("FROM/USING cell index out of range"))?;
        cells.push(clone_from_cell(cell, budget)?);
    }
    Ok(ResultRow {
        id: target_id,
        score: 0.0,
        cells,
    })
}

/// `MERGE ... RETURNING` の結果行を 1 行組む（Issue #3356）。対象側は `eval` で 1 回投影し、元側は
/// `source` のセルを複製する（`None` は元の行が無い BY SOURCE の行で、元の列は NULL）。`action` は
/// `merge_action()` 項目の値（`INSERT`／`UPDATE`／`DELETE`）。範囲外・未確定の位置は `XX000`。
pub(crate) fn project_merge_row(
    target_id: u64,
    target_values: &[Value],
    source: Option<FromRowRef<'_>>,
    action: &str,
    bound: &BoundFromReturning,
    eval: &mut returning::ReturningProjector<'_>,
    budget: &mut usize,
) -> Result<ResultRow, SqlSurfaceError> {
    let mut cells = Vec::new();
    cells
        .try_reserve(bound.columns.len())
        .map_err(|e| SqlSurfaceError::Internal {
            detail: format!("failed to reserve RETURNING cells: {e}"),
        })?;
    // 投影が空なら評価するものが無い。それ以外は source 参照の有無で結合評価か通常評価かを選ぶ。
    let mut target_cells = if bound.target_projection.is_empty() {
        Vec::new()
    } else if bound.source_inputs.is_empty() {
        eval.project_row(target_id, target_values, budget)?.cells
    } else {
        // 元の行が無い BY SOURCE の行（`None`）では元の列は NULL。
        let rows: Vec<FromRowRef<'_>> = source.into_iter().collect();
        let payloads = if rows.is_empty() {
            Vec::new()
        } else {
            source_payloads(bound, &rows)?
        };
        let view = if source.is_some() {
            source_view(bound, &rows, &payloads)?
        } else {
            SourceView::all_null(bound.source_inputs.len())?
        };
        eval.project_row_joined(target_id, target_values, view.inputs(), budget)?
            .cells
    };
    for col in &bound.columns {
        if col.merge_action {
            let cell = Cell::Text(action.to_string());
            let next = budget.saturating_add(crate::sql::join::cell_payload_bytes(&cell));
            if next > MAX_RETURNING_RESULT_BYTES {
                return Err(SqlSurfaceError::payload_too_large(
                    "RETURNING result exceeds capacity",
                ));
            }
            *budget = next;
            cells.push(cell);
            continue;
        }
        if col.relation == 0 {
            let pos = col
                .target_pos
                .ok_or_else(|| bug("target projection missing"))?;
            let cell = target_cells
                .get_mut(pos)
                .map(|c| std::mem::replace(c, Cell::Null))
                .ok_or_else(|| bug("empty target projection"))?;
            cells.push(cell);
            continue;
        }
        let Some(side) = source else {
            cells.push(Cell::Null);
            continue;
        };
        let pos = col
            .source_cell
            .ok_or_else(|| bug("MERGE source cell position unresolved"))?;
        let cell = side
            .cells
            .get(pos)
            .ok_or_else(|| bug("MERGE source cell index out of range"))?;
        cells.push(clone_from_cell(cell, budget)?);
    }
    Ok(ResultRow {
        id: target_id,
        score: 0.0,
        cells,
    })
}

/// 射影のエラーを書き込み側のエラーへ写す（予算超過は `54000`、内部不整合は `XX000`、式の評価エラーは
/// 元の SQLSTATE のまま透過する）。
fn map_projection_error(e: SqlSurfaceError) -> TenantWriteError {
    match e {
        SqlSurfaceError::PayloadTooLarge { detail } => {
            TenantWriteError::ReturningProjectionTooLarge(detail)
        }
        other @ SqlSurfaceError::Internal { .. } => {
            TenantWriteError::ReturningProjectionFailed(other.to_string())
        }
        other => TenantWriteError::ReturningExpressionFailed(other),
    }
}

/// `MERGE ... RETURNING` の結果行の収集器（Issue #3356）。第 3 段の 3 つの書き込み区間（UPDATE・DELETE・
/// INSERT）が、書き込み txn の中・commit 前に行ごとに [`Self::push`] を呼ぶ。バイト予算は文全体で 1 つを
/// 共有する（超過は `54000`）。RLS の再判定は `joined_returning_collector` と同じ（不可視の更新・削除行は
/// 積まず、不可視の挿入行は `XX000`）。並べ替えキーつきで溜め、[`Self::finish`] が安定ソートして返す。
pub(crate) struct MergeReturningSink<'a> {
    ctx: &'a PolicyContext,
    bound: &'a BoundFromReturning,
    projector: returning::ReturningProjector<'a>,
    mask_row_id: bool,
    budget: usize,
    rows: Vec<((u8, usize), ResultRow)>,
}

impl<'a> MergeReturningSink<'a> {
    /// `mask_row_id` は採番方式の表（行 id を結果へ出さない）で真。
    pub(crate) fn new(
        ctx: &'a PolicyContext,
        bound: &'a BoundFromReturning,
        target_schema: &crate::catalog::TableSchema,
        mask_row_id: bool,
    ) -> Self {
        Self {
            ctx,
            bound,
            projector: bound.projector(target_schema),
            mask_row_id,
            budget: 0,
            rows: Vec::new(),
        }
    }

    /// 書いた（または削除した）対象行 1 行を積む。`key` は結果の並び順（第 1 要素が小さい順、同値は
    /// 第 2 要素の順）、`source` はその行を生んだ元の行（無ければ `None`）。
    pub(crate) fn push(
        &mut self,
        row: &CapturedRow,
        action: &str,
        key: (u8, usize),
        source: Option<FromRowRef<'_>>,
    ) -> Result<(), TenantWriteError> {
        if !self.ctx.is_visible(&row.tenant_id, row.visibility) {
            if row.origin == CapturedRowOrigin::Inserted {
                return Err(TenantWriteError::ReturningProjectionFailed(
                    "RETURNING row is not visible under the policy context".to_string(),
                ));
            }
            return Ok(());
        }
        // 並べ替えキーつきの行の保持分も予算へ計上する（確保前）。
        self.budget = self
            .budget
            .saturating_add(std::mem::size_of::<((u8, usize), ResultRow)>());
        if self.budget > MAX_RETURNING_RESULT_BYTES {
            return Err(TenantWriteError::ReturningProjectionTooLarge(
                "RETURNING result exceeds capacity".to_string(),
            ));
        }
        let mut result = project_merge_row(
            row.id,
            &row.values,
            source,
            action,
            self.bound,
            &mut self.projector,
            &mut self.budget,
        )
        .map_err(map_projection_error)?;
        if self.mask_row_id {
            result.id = 0;
        }
        self.rows.try_reserve(1).map_err(|e| {
            TenantWriteError::ReturningProjectionFailed(format!(
                "failed to reserve RETURNING row buffer: {e}"
            ))
        })?;
        self.rows.push((key, result));
        Ok(())
    }

    /// 積んだ行をキーの安定ソートで並べて返す。
    pub(crate) fn finish(mut self) -> Vec<ResultRow> {
        self.rows.sort_by_key(|(k, _)| *k);
        self.rows.into_iter().map(|(_, r)| r).collect()
    }
}

/// 書き込み中の対象行ごとに呼ばれる収集コールバックを作る
/// （`tenant::*_capturing_unchecked` の `project` 引数へ渡す想定）。
/// `lookup` は対象行 id から、その行の SET／削除判定に使った FROM／USING 側の一致行群を引く。
///
/// - RLS 再判定（多層防御）: 不可視の更新・削除行は結果へ積まない（`returning_collector` と同じ）。
///   `Inserted` は FROM／USING つき DML には来ない契約で、来たら `XX000`（fail-closed）。
/// - 一致行を引けない対象行は `XX000`（結合と書き込みの食い違いを黙って落とさない）。
/// - 予算超過は `ReturningProjectionTooLarge`（`54000`）、その他は `ReturningProjectionFailed`。
pub(crate) fn joined_returning_collector<'a>(
    ctx: &'a PolicyContext,
    bound: &'a BoundFromReturning,
    target_schema: &crate::catalog::TableSchema,
    mask_row_id: bool,
    lookup: &'a dyn Fn(u64) -> Option<Vec<FromRowRef<'a>>>,
    budget: &'a mut usize,
    rows: &'a mut Vec<ResultRow>,
) -> impl FnMut(&CapturedRow) -> Result<(), TenantWriteError> + 'a {
    // 式項目は文ごとに 1 回だけコンパイルし、行ごとには評価スタックを使い回す（Issue #3251）。
    let mut projector = bound.projector(target_schema);
    move |row: &CapturedRow| {
        if row.origin == CapturedRowOrigin::Inserted {
            return Err(TenantWriteError::ReturningProjectionFailed(
                "unexpected inserted row in UPDATE FROM / DELETE USING".to_string(),
            ));
        }
        if !ctx.is_visible(&row.tenant_id, row.visibility) {
            return Ok(());
        }
        let from_rows = lookup(row.id).ok_or_else(|| {
            TenantWriteError::ReturningProjectionFailed(
                "matched FROM/USING row not found for target row".to_string(),
            )
        })?;
        match project_joined_row(
            row.id,
            &row.values,
            &from_rows,
            bound,
            &mut projector,
            budget,
        ) {
            Ok(mut result_row) => {
                if mask_row_id {
                    result_row.id = 0;
                }
                rows.try_reserve(1).map_err(|e| {
                    TenantWriteError::ReturningProjectionFailed(format!(
                        "failed to reserve RETURNING row buffer: {e}"
                    ))
                })?;
                rows.push(result_row);
                Ok(())
            }
            Err(SqlSurfaceError::PayloadTooLarge { detail }) => {
                Err(TenantWriteError::ReturningProjectionTooLarge(detail))
            }
            // 内部不整合は `XX000`。式の評価エラー（`22012` 等）は元の SQLSTATE のまま透過する
            // （基表の `returning_collector` と同じ。Issue #3251）。
            Err(other @ SqlSurfaceError::Internal { .. }) => Err(
                TenantWriteError::ReturningProjectionFailed(other.to_string()),
            ),
            Err(other) => Err(TenantWriteError::ReturningExpressionFailed(other)),
        }
    }
}

#[cfg(test)]
mod tests {
    //! SQL-53（Issue #1756）の束縛・投影・収集の単体テスト。
    use super::*;
    use crate::catalog::{ColumnDef, ColumnType, TableSchema};
    use crate::sql::relation::TableRef;
    use crate::storage::Visibility;

    /// 本番の束縛を空の UDF レジストリで呼ぶ（既存テストの呼び出し形を保つ）。
    fn bind_from_returning(
        ret: &DmlFromReturning,
        scope: &BindingScope<'_>,
    ) -> Result<BoundFromReturning, SqlSurfaceError> {
        super::bind_from_returning(ret, scope, &crate::sql::udf_call::UdfRegistry::default())
    }

    /// 対象表側が式を持たない既存テスト向けに、空スキーマの評価器で行を組む。
    fn project_joined_row(
        id: u64,
        values: &[Value],
        from_rows: &[FromRowRef<'_>],
        bound: &BoundFromReturning,
        budget: &mut usize,
    ) -> Result<ResultRow, SqlSurfaceError> {
        let schema = TableSchema::new("t", Vec::new());
        let mut eval = bound.projector(&schema);
        super::project_joined_row(id, values, from_rows, bound, &mut eval, budget)
    }

    /// 同上（収集コールバック）。
    fn joined_returning_collector<'a>(
        ctx: &'a PolicyContext,
        bound: &'a BoundFromReturning,
        mask_row_id: bool,
        lookup: &'a dyn Fn(u64) -> Option<Vec<FromRowRef<'a>>>,
        budget: &'a mut usize,
        rows: &'a mut Vec<ResultRow>,
    ) -> impl FnMut(&CapturedRow) -> Result<(), TenantWriteError> + 'a {
        let schema = TableSchema::new("t", Vec::new());
        super::joined_returning_collector(ctx, bound, &schema, mask_row_id, lookup, budget, rows)
    }

    fn schema(name: &str, cols: &[&str]) -> TableSchema {
        TableSchema::new(
            name,
            cols.iter()
                .map(|c| ColumnDef::new(*c, ColumnType::Text, true))
                .collect(),
        )
    }

    fn colref(q: Option<&str>, n: &str) -> DmlFromReturningItem {
        DmlFromReturningItem::Column(match q {
            Some(q) => ColumnRef::qualified(q, n),
            None => ColumnRef::unqualified(n),
        })
    }

    fn ret(items: Vec<DmlFromReturningItem>) -> DmlFromReturning {
        DmlFromReturning {
            items,
            returning_idents_after: 0,
        }
    }

    /// テスト用の位置解決: 疑似列 `id` を位置 0、列を `index + 1` に置く走査投影を想定する。
    fn with_cells(mut b: BoundFromReturning) -> BoundFromReturning {
        b.assign_source_cells(|_, slot| {
            Ok(match slot {
                ColumnSlot::Id => 0,
                ColumnSlot::Column(i) => i + 1,
            })
        })
        .expect("assign");
        b
    }

    fn two_scope<'a>(t: &'a TableSchema, s: &'a TableSchema) -> BindingScope<'a> {
        BindingScope::new(vec![
            (TableRef::with_alias("t", "a"), t),
            (TableRef::with_alias("s", "b"), s),
        ])
        .expect("scope")
    }

    #[test]
    fn sql53_resolves_qualified_unqualified_and_self_join() {
        let t = schema("t", &["x", "k"]);
        let s = schema("s", &["y", "k"]);
        let scope = two_scope(&t, &s);
        let b = bind_from_returning(
            &ret(vec![
                colref(None, "x"),
                colref(Some("b"), "y"),
                colref(Some("b"), "k"),
            ]),
            &scope,
        )
        .expect("bind");
        let rels: Vec<usize> = b.columns.iter().map(|c| c.relation).collect();
        assert_eq!(rels, vec![0, 1, 1]);
        // 自己結合（同じ表を別名で 2 回）。
        let self_scope = BindingScope::new(vec![
            (TableRef::with_alias("t", "a"), &t),
            (TableRef::with_alias("t", "b"), &t),
        ])
        .expect("scope");
        let b = bind_from_returning(
            &ret(vec![colref(Some("a"), "x"), colref(Some("b"), "x")]),
            &self_scope,
        )
        .expect("bind");
        assert_eq!(b.columns[0].relation, 0);
        assert_eq!(b.columns[1].relation, 1);
    }

    #[test]
    fn sql53_rejects_ambiguous_unknown_qualifier_and_unknown_column() {
        let t = schema("t", &["x", "k"]);
        let s = schema("s", &["y", "k"]);
        let scope = two_scope(&t, &s);
        let code = |item| {
            bind_from_returning(&ret(vec![item]), &scope)
                .expect_err("must fail")
                .wire_code()
        };
        assert_eq!(code(colref(None, "k")), "42702");
        assert_eq!(code(colref(Some("zz"), "x")), "42P01");
        assert_eq!(
            code(DmlFromReturningItem::QualifiedAll("zz".into())),
            "42P01"
        );
        assert_eq!(code(colref(None, "nope")), "42703");
        // 元の表名での修飾は別名があると使えない。
        assert_eq!(code(colref(Some("t"), "x")), "42P01");
    }

    #[test]
    fn sql53_star_expands_target_then_from_in_order_with_pseudo_id() {
        let t = schema("t", &["x"]);
        let s = schema("s", &["y"]);
        let scope = two_scope(&t, &s);
        let all = bind_from_returning(&ret(vec![DmlFromReturningItem::All]), &scope).expect("a");
        assert_eq!(
            column_meta(&all)
                .iter()
                .map(|m| matches!(m, ColumnMeta::Id))
                .collect::<Vec<_>>(),
            vec![true, false, true, false]
        );
        let qs = bind_from_returning(
            &ret(vec![DmlFromReturningItem::QualifiedAll("b".into())]),
            &scope,
        )
        .expect("q");
        assert_eq!(qs.columns.len(), 2);
        assert!(qs.columns.iter().all(|c| c.relation == 1));
    }

    #[test]
    fn sql53_target_only_columns_match_existing_returning() {
        let t = schema("t", &["x", "k"]);
        let s = schema("s", &["y"]);
        let scope = two_scope(&t, &s);
        let b = bind_from_returning(&ret(vec![colref(None, "id"), colref(None, "k")]), &scope);
        // `id` は 2 表が持つ疑似列のため非修飾は曖昧（42702）。修飾して束縛する。
        assert_eq!(b.expect_err("ambiguous").wire_code(), "42702");
        let b = bind_from_returning(
            &ret(vec![
                colref(Some("a"), "id"),
                colref(None, "k"),
                colref(None, "x"),
            ]),
            &scope,
        )
        .expect("bind");
        let projection = vec![
            ProjectedColumn::Id,
            ProjectedColumn::Column {
                index: 1,
                name: "k".into(),
            },
            ProjectedColumn::Column {
                index: 0,
                name: "x".into(),
            },
        ];
        assert_eq!(
            column_meta(&b),
            returning::column_meta(&projection, &t).expect("meta")
        );
        let values = vec![Value::Text("vx".into()), Value::Null];
        let mut b1 = 0usize;
        let mut b2 = 0usize;
        let joined = project_joined_row(9, &values, &[], &b, &mut b1).expect("joined");
        let plain = returning::project_row(9, &values, &projection, &mut b2).expect("plain");
        assert_eq!(joined, plain);
        assert_eq!(b1, b2);
    }

    #[test]
    fn sql53_projects_from_side_cells_and_checks_bounds() {
        let t = schema("t", &["x"]);
        let s = schema("s", &["y"]);
        let scope = two_scope(&t, &s);
        let b = bind_from_returning(
            &ret(vec![colref(Some("b"), "y"), colref(Some("b"), "id")]),
            &scope,
        )
        .map(with_cells)
        .expect("bind");
        let cells = [Cell::Integer(5), Cell::Text("hello".into())];
        let from = [FromRowRef { cells: &cells }];
        let mut budget = 0usize;
        let row = project_joined_row(1, &[Value::Null], &from, &b, &mut budget).expect("row");
        assert_eq!(
            row.cells,
            vec![Cell::Text("hello".into()), Cell::Integer(5)]
        );
        assert_eq!(budget, 5);
        // 位置が未解決の列は XX000（fail-closed）。
        let unresolved =
            bind_from_returning(&ret(vec![colref(Some("b"), "y")]), &scope).expect("b");
        let err = project_joined_row(1, &[Value::Null], &from, &unresolved, &mut 0)
            .expect_err("unresolved");
        assert_eq!(err.wire_code(), "XX000");
        // FROM 行なし／セル範囲外は XX000。
        let err = project_joined_row(1, &[Value::Null], &[], &b, &mut 0).expect_err("missing");
        assert_eq!(err.wire_code(), "XX000");
        let short = [FromRowRef { cells: &cells[..1] }];
        let err = project_joined_row(1, &[Value::Null], &short, &b, &mut 0).expect_err("short");
        assert_eq!(err.wire_code(), "XX000");
        // 予算超過は 54000。
        let mut full = MAX_RETURNING_RESULT_BYTES;
        let err = project_joined_row(1, &[Value::Null], &from, &b, &mut full).expect_err("budget");
        assert_eq!(err.wire_code(), "54000");
    }

    #[test]
    fn sql53_collector_filters_invisible_and_rejects_unmatched() {
        let t = schema("t", &["x"]);
        let s = schema("s", &["y"]);
        let scope = two_scope(&t, &s);
        let b = bind_from_returning(&ret(vec![colref(Some("b"), "y")]), &scope)
            .map(with_cells)
            .expect("bind");
        let ctx = PolicyContext::new("alice").expect("ctx");
        let cells = [Cell::Integer(1), Cell::Text("v".into())];
        let lookup = |id: u64| (id == 1).then(|| vec![FromRowRef { cells: &cells }]);
        let mk = |id: u64, tenant: &str, origin| CapturedRow {
            id,
            tenant_id: tenant.to_string(),
            visibility: if tenant == "alice" {
                Visibility::Public
            } else {
                Visibility::Private
            },
            values: vec![Value::Null],
            origin,
        };
        let mut budget = 0usize;
        let mut rows = Vec::new();
        {
            let mut f =
                joined_returning_collector(&ctx, &b, false, &lookup, &mut budget, &mut rows);
            f(&mk(1, "alice", CapturedRowOrigin::Updated)).expect("visible");
            // 他テナントの非公開行は一致行の有無にかかわらず黙って除外される。
            f(&mk(2, "bob", CapturedRowOrigin::Deleted)).expect("invisible");
            assert!(matches!(
                f(&mk(2, "alice", CapturedRowOrigin::Updated)),
                Err(TenantWriteError::ReturningProjectionFailed(_))
            ));
            assert!(matches!(
                f(&mk(1, "alice", CapturedRowOrigin::Inserted)),
                Err(TenantWriteError::ReturningProjectionFailed(_))
            ));
        }
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].cells, vec![Cell::Text("v".into())]);
    }

    /// 式項目 `<fn>(ref0 [, ref1 ...])` を作る（参照はプレースホルダへ置き換え済みの形）。
    fn call_item(func: &str, refs: Vec<ColumnRef>, alias: Option<&str>) -> DmlFromReturningItem {
        use crate::sql::udf_call::Expr;
        let args = (0..refs.len())
            .map(|k| Expr::Ident(format!("{}{k}", crate::sql::dml_from::SET_REF_PREFIX)))
            .collect();
        DmlFromReturningItem::Expr {
            placeholder: false,
            item: crate::sql::allowlist::SelectItem::Expr {
                expr: Expr::Call {
                    name: func.to_string(),
                    args,
                },
                alias: alias.map(str::to_string),
            },
            refs,
        }
    }

    /// FROM／USING 側の列を含む式は合成スキーマで束縛され、既定の列名は利用者の列名・関数名になる。
    /// 同じ列の重複参照は 1 つの入力にまとまり、対象表だけの式は入力を持たない。
    #[test]
    fn sql3557_expression_over_source_column_binds_with_synthetic_schema() {
        let t = schema("t", &["x", "k"]);
        let s = schema("s", &["y", "k"]);
        let scope = two_scope(&t, &s);
        let b = bind_from_returning(
            &ret(vec![
                call_item("lower", vec![ColumnRef::qualified("b", "y")], None),
                call_item(
                    "concat",
                    vec![
                        ColumnRef::qualified("b", "y"),
                        ColumnRef::qualified("a", "k"),
                    ],
                    Some("w"),
                ),
                call_item("upper", vec![ColumnRef::qualified("a", "x")], None),
            ]),
            &scope,
        )
        .expect("bind");
        assert_eq!(b.source_inputs.len(), 1);
        let eval = b.eval_schema.as_ref().expect("eval schema");
        assert_eq!(eval.columns.len(), t.columns.len() + 1);
        let names: Vec<_> = column_meta(&b)
            .into_iter()
            .map(|m| match m {
                ColumnMeta::Computed { name, .. } => name,
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        assert_eq!(names, vec!["lower", "w", "upper"]);
        let only_target = bind_from_returning(
            &ret(vec![call_item(
                "upper",
                vec![ColumnRef::qualified("a", "x")],
                None,
            )]),
            &scope,
        )
        .expect("bind");
        assert!(only_target.source_inputs.is_empty() && only_target.eval_schema.is_none());
    }

    /// 疑似列 `id` は `i64` に収まらない `u64` を `22003` で拒否し（NULL へ丸めない）、NULL は NULL のまま渡す。
    #[test]
    fn source_view_pseudo_id_range_and_null() {
        let t = schema("t", &["x", "k"]);
        let s = schema("s", &["y", "k"]);
        let scope = two_scope(&t, &s);
        let mut bound = bind_from_returning(
            &ret(vec![call_item(
                "abs",
                vec![ColumnRef::qualified("b", "id")],
                None,
            )]),
            &scope,
        )
        .expect("bind");
        bound
            .assign_source_cells(|_, _| Ok(0))
            .expect("assign cells");
        let payloads = vec![None];
        let run = |cell: Cell| {
            let cells = [cell];
            source_view(&bound, &[FromRowRef { cells: &cells }], &payloads)
                .map(|v| v.scalars.iter().map(Option::is_some).collect::<Vec<_>>())
        };
        let over = run(Cell::Integer(u64::try_from(i64::MAX).expect("fits") + 1))
            .expect_err("over i64::MAX");
        assert_eq!(over.wire_code(), "22003");
        assert_eq!(
            run(Cell::Integer(u64::MAX)).expect_err("max").wire_code(),
            "22003"
        );
        assert_eq!(run(Cell::Integer(7)).expect("in range"), vec![true]);
        assert_eq!(run(Cell::SignedInteger(-3)).expect("signed"), vec![true]);
        assert_eq!(run(Cell::Null).expect("null"), vec![false]);
    }

    /// 解決の失敗は既存の規則（`42702`・`42703`・`42P01`）。MERGE の source 参照と source の疑似列 `id`
    /// は受理する（Issue #4362）。束縛エラーの文言に合成名（NUL）を含めない。
    /// 本テストの `unsupported` は合成名の置換（エラー写像）の検証であり、拒否を固定していない。
    // intentional: docs/design/rejection-pin-annotation.md
    #[test]
    fn sql3557_expression_errors_and_synthetic_name_scrub() {
        let t = schema("t", &["x", "k"]);
        let s = schema("s", &["y", "k"]);
        let scope = two_scope(&t, &s);
        let code = |refs: Vec<ColumnRef>| {
            bind_from_returning(&ret(vec![call_item("lower", refs, None)]), &scope)
                .expect_err("must fail")
                .wire_code()
        };
        assert_eq!(code(vec![ColumnRef::unqualified("k")]), "42702");
        assert_eq!(code(vec![ColumnRef::qualified("b", "nope")]), "42703");
        assert_eq!(code(vec![ColumnRef::qualified("zz", "y")]), "42P01");
        // source の疑似列 id と MERGE の source 参照は受理する（Issue #4362）。
        let id_ok = bind_from_returning(
            &ret(vec![call_item(
                "abs",
                vec![ColumnRef::qualified("b", "id")],
                None,
            )]),
            &scope,
        )
        .expect("source pseudo id binds");
        assert_eq!(id_ok.source_inputs.len(), 1);
        let merge = bind_merge_returning(
            &ret(vec![call_item(
                "lower",
                vec![ColumnRef::qualified("b", "y")],
                None,
            )]),
            &scope,
            &crate::sql::udf_call::UdfRegistry::default(),
        )
        .expect("merge source reference binds");
        assert_eq!(merge.source_inputs.len(), 1);
        // source だけを読む式でも式項目は対象側の投影に載る（結合評価の経路を通る）。
        assert!(!merge.target_projection.is_empty());
        // 型エラー（text 列への数値演算など）の文言に合成名が出ない。
        let err = bind_from_returning(
            &ret(vec![call_item(
                "abs",
                vec![ColumnRef::qualified("b", "y")],
                None,
            )]),
            &scope,
        )
        .expect_err("type error");
        assert!(!err.to_string().contains('\0'), "{err}");
        // 対象表の列が source 列より先に出る式でも、合成名は source 側の利用者名へ戻る（誤置換・NUL 残りなし）。
        let err = bind_from_returning(
            &ret(vec![call_item(
                "abs",
                vec![
                    ColumnRef::qualified("a", "x"),
                    ColumnRef::qualified("b", "y"),
                ],
                None,
            )]),
            &scope,
        )
        .expect_err("arity error");
        assert!(!err.to_string().contains('\0'), "{err}");
        let scrubbed = scrub_synthetic_names(
            SqlSurfaceError::unsupported(format!("bad {}", source_input_name(0))),
            SOURCE_INPUT_PREFIX,
            &[(source_input_name(0), "y".to_string())],
        );
        assert!(scrubbed.to_string().contains("bad y"), "{scrubbed}");
        let fallback = scrub_synthetic_names(
            SqlSurfaceError::unsupported(format!("bad {}", source_input_name(3))),
            SOURCE_INPUT_PREFIX,
            &[(source_input_name(0), "y".to_string())],
        );
        assert!(!fallback.to_string().contains('\0'));
        // 添字が対に無い・variant が 3 種以外でも SQLSTATE を保つ。
        let mismatch = scrub_synthetic_names(
            SqlSurfaceError::DatatypeMismatch {
                detail: format!("bad {}", source_input_name(1)),
            },
            SOURCE_INPUT_PREFIX,
            &[(source_input_name(1), "y".to_string())],
        );
        assert_eq!(mismatch.wire_code(), "42804");
        // `{:?}` で整形された文言（NUL がエスケープされる）も戻す。対に無い添字は固定語にする。
        let debugged = scrub_synthetic_names(
            SqlSurfaceError::invalid_input(format!(
                "column {:?} {:?}",
                source_input_name(0),
                source_input_name(3)
            )),
            SOURCE_INPUT_PREFIX,
            &[(source_input_name(0), "y".to_string())],
        );
        assert!(!debugged.to_string().contains("retsrc"), "{debugged}");
        assert!(
            debugged.to_string().contains(r#"column "y" "column""#),
            "{debugged}"
        );
        assert!(mismatch.to_string().contains("bad y"), "{mismatch}");
    }

    /// 式が読む source のセルは位置確定後に評価へ渡り、NULL は NULL のまま伝わる。位置未確定は `XX000`。
    #[test]
    fn sql3557_projection_reads_source_cells_and_fails_closed_when_unresolved() {
        let t = schema("t", &["x", "k"]);
        let s = schema("s", &["y", "k"]);
        let scope = two_scope(&t, &s);
        let b = bind_from_returning(
            &ret(vec![call_item(
                "upper",
                vec![ColumnRef::qualified("b", "y")],
                None,
            )]),
            &scope,
        )
        .expect("bind");
        let from = [FromRowRef {
            cells: &[Cell::Null, Cell::Text("abc".into())],
        }];
        let values = [Value::Null, Value::Null];
        let mut eval = b.projector(&t);
        let err = super::project_joined_row(1, &values, &from, &b, &mut eval, &mut 0)
            .expect_err("unresolved");
        assert_eq!(err.wire_code(), "XX000");
        let b = with_cells(b);
        let mut eval = b.projector(&t);
        let row = super::project_joined_row(1, &values, &from, &b, &mut eval, &mut 0).expect("row");
        assert_eq!(row.cells, vec![Cell::Text("ABC".into())]);
        let null_from = [FromRowRef {
            cells: &[Cell::Null, Cell::Null],
        }];
        let row =
            super::project_joined_row(1, &values, &null_from, &b, &mut eval, &mut 0).expect("row");
        assert_eq!(row.cells, vec![Cell::Null]);
    }

    /// 型・次元・ビット長・値の範囲がセルと食い違えば `XX000`（黙って丸めない・NULL にしない）。
    #[test]
    fn sql4588_mismatched_source_cells_fail_closed() {
        use crate::bit_string::BitString;
        let bit = BitString::parse_text("101", 3).expect("bit");
        for (ty, cell) in [
            (ColumnType::Vector(3), Cell::Vector(vec![1.0, 2.0])),
            (ColumnType::Vector(1), Cell::Text("x".into())),
            (ColumnType::HalfVec(1), Cell::Vector(vec![1.0e-9])),
            (ColumnType::HalfVec(2), Cell::Vector(vec![1.0])),
            (ColumnType::Int8Vec(1), Cell::Vector(vec![128.0])),
            (ColumnType::Int8Vec(1), Cell::Vector(vec![0.5])),
            (ColumnType::Bit(4), Cell::Bit(bit)),
            (ColumnType::Bit(4), Cell::Text("1010".into())),
        ] {
            let input = ReturningSourceInput {
                relation: 1,
                slot: ColumnSlot::Column(0),
                ty,
                source_cell: Some(0),
            };
            let bound = BoundFromReturning {
                columns: Vec::new(),
                target_projection: Vec::new(),
                source_inputs: vec![input],
                source_vectors: Vec::new(),
                eval_schema: None,
            };
            let cells = [cell.clone()];
            let rows = [FromRowRef { cells: &cells }];
            let err = source_payloads(&bound, &rows)
                .and_then(|p| source_view(&bound, &rows, &p).map(|_| ()))
                .expect_err("mismatch");
            assert_eq!(err.wire_code(), "XX000", "{cell:?}");
        }
    }

    /// source の VECTOR を読む式の入力が欠けた行は NULL に化けず `XX000`。束縛後の合成スキーマの型は
    /// 元に戻る。
    #[test]
    fn sql4588_source_vector_input_is_required_and_schema_is_restored() {
        let t = TableSchema::new("t", vec![ColumnDef::new("e", ColumnType::Vector(2), true)]);
        let s = TableSchema::new("s", vec![ColumnDef::new("v", ColumnType::Vector(3), true)]);
        let scope = two_scope(&t, &s);
        let b = bind_from_returning(
            &ret(vec![
                call_item("vector_dims", vec![ColumnRef::qualified("a", "e")], None),
                call_item("vector_dims", vec![ColumnRef::qualified("b", "v")], None),
            ]),
            &scope,
        )
        .expect("bind");
        assert_eq!(b.source_vectors, vec![None, Some(0)]);
        let eval = b.eval_schema.as_ref().expect("eval schema");
        assert_eq!(eval.columns[0].ty, ColumnType::Vector(2));
        assert_eq!(eval.columns[1].ty, ColumnType::Vector(3));
        let mut projector = b.projector(&t);
        let err = projector
            .project_row(1, &[Value::Vector(vec![1.0, 2.0])], &mut 0)
            .expect_err("missing input");
        assert_eq!(err.wire_code(), "XX000");
    }
}
