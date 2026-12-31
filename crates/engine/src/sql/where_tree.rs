//! `WHERE` 句の `OR` 結合・括弧グルーピングの束縛表現と評価
//! （TASK-208・SQL-24、Issue #912）。
//!
//! 責務境界: `sql::allowlist::Parser` が構文木（[`crate::sql::allowlist::
//! WherePredicate::Or`]）を組み立て、`sql::parser::bind_where_predicates` が
//! 本モジュールの型（[`BoundOrGroup`]・[`BoundConjunction`]）へ再帰的に束縛する。
//! `sql::exec`・`sql::scan`・`sql::aggregate`・`sql::group_by` の各実行経路は
//! [`BoundOrGroup::matches`] のみを呼び、第 2 の評価器を作らない（CLAUDE.md
//! 「委譲方針」）。
//!
//! 評価意味論: 分岐（`branches`）は宣言順に評価し、最初に真になった分岐で
//! 短絡する（`OR` の標準意味論）。1 分岐の中は `AND` と同じ短絡評価
//! （`metadata_filters` → `expr_filters` → 入れ子の `or_groups` の順）。
//! NULL・埋め込み欠如（`dim == 0` の行で `VECTOR` 列を実際に参照する式が
//! `ExprProgram::eval` で `ExprValue::Null` を返すケース。`sql::expr_program`
//! の `ExprStep::PushVector` 参照）は既存の葉と同じく「不一致（false）」として
//! その葉だけを false にする（`AND` のように行全体を除外しない。分岐の他の
//! 葉・他の分岐は評価を続ける）。

use crate::declarative_filter::{self, FilterOp, MetadataFilter};
use crate::error_format::{ClassifiedError, ErrorClass};
use crate::row_codec::ScalarRef;
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::expr_program::{ExprProgram, StackValue};
use crate::sql::udf_call::{self, BoundExpr, ExprValue};

/// SQL の三値論理（Kleene）の真理値。`CHECK` 制約の述語木評価
/// （`sql::check_constraint::CompiledChecks::enforce`）が使う（TABLE-16・SQL-24 ポインタ）。
///
/// 二値の [`BoundOrGroup::matches`]（WHERE 用。UNKNOWN の葉で即座に打ち切る）とは別に、
/// 葉の評価器（[`MetadataFilter::eval`]・[`ExprProgram::eval`]）だけを共有する
/// 三値版の木評価器（`eval_three_valued`）の戻り値型。違反扱いにするのは
/// [`Truth::False`] のときだけで、[`Truth::Unknown`] は PG 互換で合格として扱う。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Truth {
    True,
    False,
    Unknown,
}

impl Truth {
    /// `Option<bool>`（`None` は UNKNOWN）から変換する。
    pub(crate) fn from_option(v: Option<bool>) -> Self {
        match v {
            Some(true) => Truth::True,
            Some(false) => Truth::False,
            None => Truth::Unknown,
        }
    }

    /// Kleene の `AND`（FALSE が優先、次に UNKNOWN）。
    #[cfg(test)]
    pub(crate) fn and(self, other: Truth) -> Truth {
        match (self, other) {
            (Truth::False, _) | (_, Truth::False) => Truth::False,
            (Truth::Unknown, _) | (_, Truth::Unknown) => Truth::Unknown,
            _ => Truth::True,
        }
    }

    /// Kleene の `OR`（TRUE が優先、次に UNKNOWN）。
    #[cfg(test)]
    pub(crate) fn or(self, other: Truth) -> Truth {
        match (self, other) {
            (Truth::True, _) | (_, Truth::True) => Truth::True,
            (Truth::Unknown, _) | (_, Truth::Unknown) => Truth::Unknown,
            _ => Truth::False,
        }
    }

    /// Kleene の `NOT`（UNKNOWN は UNKNOWN のまま）。
    #[cfg(test)]
    pub(crate) fn not(self) -> Truth {
        match self {
            Truth::True => Truth::False,
            Truth::False => Truth::True,
            Truth::Unknown => Truth::Unknown,
        }
    }
}

/// `OR` で結ぶ分岐の集合（束縛済み）。分岐は 2 個以上（構文段
/// （[`crate::sql::allowlist::Parser::parse_where_or`]）が 1 個の場合は
/// 親の列へ平坦化するため、束縛対象として渡ってくる時点で常に 2 個以上）。
///
/// `pub`（TASK-208・Issue #912）: [`crate::sql::scalar_plan::ScalarShapeInput`]
/// （既に `pub`）が `&'a [BoundOrGroup]` フィールドを持つため、本型も少なくとも
/// 同じ可視性が要る（private-in-public を避ける。`MetadataFilter`・`BoundExpr`
/// と同じ理由）。フィールドは非公開のままで、外部からは
/// [`crate::sql::parser::BoundStatement::or_filters`] 等のアクセサー経由でのみ
/// スライスとして参照できる（構造体リテラルでの直接構築は不可）。
#[derive(Debug, Clone, PartialEq)]
pub struct BoundOrGroup {
    pub(crate) branches: Vec<BoundConjunction>,
}

/// `AND` で結ぶ 1 分岐（束縛済み）。分岐の中にさらに `OR` 群を含められる
/// （`or_groups`。ネスト可）。
#[derive(Debug, Clone, PartialEq)]
pub struct BoundConjunction {
    pub(crate) metadata_filters: Vec<MetadataFilter>,
    pub(crate) expr_filters: Vec<BoundExpr>,
    /// `expr_filters` の各要素を [`BoundConjunction::new`]（束縛時）に 1 回だけ
    /// [`ExprProgram::compile`] した結果。`expr_filters` と同じ添字で対応し、
    /// `matches` は行ごとに再コンパイルせずここを `zip` して評価する
    /// （`sql::exec::execute_predicate_delete` 等が持つ `expr_filter_programs`
    /// と同じ「束縛時コンパイル・行ループでは eval のみ」契約）。
    expr_programs: Vec<ExprProgram>,
    pub(crate) or_groups: Vec<BoundOrGroup>,
}

impl BoundOrGroup {
    pub(crate) fn new(branches: Vec<BoundConjunction>) -> Self {
        Self { branches }
    }

    /// `row_codec::scan_scalar_columns`（またはマスク版）が返した `scanned` と
    /// 行コンテキスト（`id`・`embedding`・`dim`）に対して本 OR 群を評価する。
    /// `scratch` は呼び出し元が行ループの外で 1 回だけ確保したスクラッチ
    /// バッファ（[`ExprProgram::eval`] の契約と同じ。行ごとに使い回してよい）。
    ///
    /// 索引経路（`sql::scalar_plan`・`sql::scalar_index`）は OR 群を含む述語を
    /// 一律 `ScalarPlan::PlainScan` へ縮退させる（TASK-208 時点のスコープ、
    /// Issue #912）。ただし WHERE トップレベルの「同じ列への等価 OR」は束縛時に
    /// `InText` へ畳まれる（Issue #1305。[`Self::as_same_column_text_in`]）ため、
    /// 本メソッドが呼ばれるのは畳めなかった OR 群だけで、行ごとに呼ばれる。式述語の
    /// [`ExprProgram`] は [`BoundConjunction::new`]（束縛時）に 1 回だけ
    /// コンパイル済み（`expr_programs`）で、本メソッドはそれを `eval` するだけ
    /// （索引和集合の実装は将来の Issue で扱う）。
    pub(crate) fn matches(
        &self,
        scanned: &[Option<ScalarRef<'_>>],
        id: u64,
        embedding: &[f32],
        dim: usize,
        scratch: &mut Vec<StackValue>,
    ) -> Result<bool, SqlSurfaceError> {
        for branch in &self.branches {
            if branch.matches(scanned, id, embedding, dim, scratch)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// [`BoundConjunction::is_false_ignoring_row_errors`] の OR 群版（全分岐が偽に決まるか）。
    pub(crate) fn is_false_ignoring_row_errors(
        &self,
        scanned: &[Option<ScalarRef<'_>>],
        id: u64,
        embedding: &[f32],
        scratch: &mut Vec<StackValue>,
    ) -> Result<bool, SqlSurfaceError> {
        for branch in &self.branches {
            if !branch.is_false_ignoring_row_errors(scanned, id, embedding, scratch)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// 本 OR 群を三値論理で評価する（`CHECK` 用。TABLE-16 ポインタ）。分岐は宣言順に評価し、
    /// TRUE が出た時点で打ち切る。それ以外は UNKNOWN が 1 つでもあれば UNKNOWN、
    /// 無ければ FALSE（分岐 0 個は FALSE）。評価エラーは透過する。
    pub(crate) fn eval_three_valued(
        &self,
        scanned: &[Option<ScalarRef<'_>>],
        id: u64,
        embedding: &[f32],
        scratch: &mut Vec<StackValue>,
    ) -> Result<Truth, SqlSurfaceError> {
        let mut unknown = false;
        for branch in &self.branches {
            match branch.eval_three_valued(scanned, id, embedding, scratch)? {
                Truth::True => return Ok(Truth::True),
                Truth::Unknown => unknown = true,
                Truth::False => {}
            }
        }
        Ok(if unknown {
            Truth::Unknown
        } else {
            Truth::False
        })
    }

    /// 本 OR 群（入れ子を含む）が参照するスカラー列を `mask` へ反映する。
    /// マスク漏れは「マスク外の列が NULL 扱いで合格」という fail-open になるため、
    /// `CHECK` の列マスク算出（`CompiledChecks::compile`）は必ずこれを通す。
    pub(crate) fn mark_scalar_column_mask(&self, mask: &mut [bool]) {
        for branch in &self.branches {
            branch.mark_scalar_column_mask(mask);
        }
    }

    /// `self`（またはネストした分岐）が `WHERE` の式述語で `VECTOR` 列
    /// （embedding）を参照するかどうか（`sql::udf_call::references_embedding`
    /// を再帰的に適用する）。`sql::exec` 等が候補構築時に embedding を保持
    /// すべきか判定するために使う。
    pub(crate) fn references_embedding(&self) -> bool {
        self.branches
            .iter()
            .any(BoundConjunction::references_embedding)
    }

    /// `self`（またはネストした分岐）が参照する列インデックス（`metadata_filters`
    /// の [`MetadataFilter::column_index`]）を `out` へ追加する（重複除去は
    /// 呼び出し元の集合型に委ねる）。SCALAR 段のデコード対象列選択
    /// （`sql::exec::needed_column_indices` 等）が使う。
    pub(crate) fn visit_column_indices(&self, out: &mut dyn FnMut(usize)) {
        for branch in &self.branches {
            branch.visit_column_indices(out);
        }
    }

    /// `self`（またはネストした分岐）が式述語（[`BoundConjunction::expr_filters`]）
    /// を 1 つでも持つか（再帰的に判定）。`sql::exec` の DISTANCE 先行 SCALAR 事後フィルタが、
    /// 式述語を含まない（＝評価がエラーを返し得ない）OR 群だけを
    /// `on_visible_row` で即時確定させ、式述語を含む OR 群は式述語の評価を
    /// DISTANCE 段の後（実際に Top-k として選ばれた行だけ）まで遅延させるか
    /// どうかを判定するために使う。
    pub(crate) fn contains_expr(&self) -> bool {
        self.branches.iter().any(BoundConjunction::contains_expr)
    }

    /// 全分岐が「同じ TEXT／ENUM 列への等価または `IN` 1 件だけ」の `OR` 群を、
    /// 1 本の `InText` フィルタへ畳んだものを返す（Issue #1305・TASK-208・SQL-24
    /// ポインタ）。畳めない場合は `None`（従来どおり `OR` 群のまま扱う）。
    ///
    /// 呼び出し元は `sql::parser::bind_where_predicates` の入口のみ（WHERE の
    /// トップレベル）。畳めた場合の統合後の値は sort・dedup 済みで、1 件以上
    /// `MAX_IN_LIST_ITEMS` 件以下に限る。値の積算は `Vec` を伸ばす前に
    /// `checked_add` で上限判定する（無制限確保を避ける）。
    pub(crate) fn as_same_column_text_in(&self) -> Option<MetadataFilter> {
        // 1 分岐は JOIN 残余・IN サブクエリの 1 チャンク包みであり、形状を保つため畳まない。
        if self.branches.len() < 2 {
            return None;
        }
        let mut column: Option<usize> = None;
        let mut bpchar: Option<bool> = None;
        let mut total: usize = 0;
        for branch in &self.branches {
            if !branch.expr_filters.is_empty() || !branch.or_groups.is_empty() {
                return None;
            }
            let mut filters = branch.metadata_filters.iter();
            let filter = filters.next()?;
            if filters.next().is_some() {
                return None;
            }
            match column {
                None => column = Some(filter.column_index()),
                Some(c) if c != filter.column_index() => return None,
                Some(_) => {}
            }
            // 同じ列の述語は同じ比較意味論（`CHAR(n)` の rtrim 等）を持つ前提だが、
            // 食い違う場合は畳まない（fail-closed）。
            match bpchar {
                None => bpchar = Some(filter.is_bpchar()),
                Some(b) if b != filter.is_bpchar() => return None,
                Some(_) => {}
            }
            let n = match filter.op() {
                FilterOp::Equals(_) => 1,
                FilterOp::InText(values) => values.len(),
                _ => return None,
            };
            total = total.checked_add(n)?;
            if total > declarative_filter::MAX_IN_LIST_ITEMS {
                return None;
            }
        }
        let mut values = Vec::with_capacity(total);
        for branch in &self.branches {
            for filter in &branch.metadata_filters {
                match filter.op() {
                    FilterOp::Equals(v) => values.push(v.clone()),
                    FilterOp::InText(vs) => values.extend(vs.iter().cloned()),
                    _ => return None,
                }
            }
        }
        MetadataFilter::from_bound_text_in(column?, bpchar?, values)
    }

    /// 生の `scanned`（`row_codec::scan_scalar_columns` 由来。実 NULL と型不一致を
    /// 区別できる）に対して、宣言的（メタデータ）述語の部分だけを評価した結果を
    /// 木として保持する（`self` と同じ形状。[`Self`]・[`BoundConjunction`] と
    /// 1 対 1）。式述語は一切評価しない（エラーを返さない）。`sql::exec` の
    /// `on_visible_row` がこの場限りの一時的な判定にのみ使う（返り値は行ごとに
    /// 保持しない。可視行数 × OR 群の分岐数分のメモリを無制限に保持しないため）:
    /// [`OrGroupMetadataVerdict::is_definitely_false`] が
    /// 真なら、式述語の値に関わらず不一致が確定するため、式を一切評価せずに
    /// 安全に除外できる（`AND` の短絡評価。式述語自体の評価は DISTANCE 段の後、
    /// `candidate_columns` から再構成した `scanned` 相当に対して
    /// [`Self::matches`] を呼ぶ）。
    pub(crate) fn metadata_verdict(
        &self,
        scanned: &[Option<ScalarRef<'_>>],
    ) -> OrGroupMetadataVerdict {
        OrGroupMetadataVerdict {
            branches: self
                .branches
                .iter()
                .map(|b| b.metadata_verdict(scanned))
                .collect(),
        }
    }
}

/// [`BoundOrGroup::metadata_verdict`] が返す、宣言的（メタデータ）述語だけを
/// 事前評価した結果の木（形状は元の `BoundOrGroup` と 1 対 1）。式述語の
/// 評価結果は含まない。呼び出し元（`sql::exec`）はこの場限りの判定
/// （[`Self::is_definitely_false`]）にのみ使い、行ごとに保持しない。
#[derive(Debug, Clone)]
pub(crate) struct OrGroupMetadataVerdict {
    branches: Vec<ConjunctionMetadataVerdict>,
}

impl OrGroupMetadataVerdict {
    /// この OR 群が、式述語の値に関わらず不一致であることが宣言的部分だけで
    /// 確定しているか（`OR` の全分岐が `metadata_ok == false`。`AND` の短絡評価
    /// により、分岐が持つ式述語・ネストした OR 群の値は結果に影響しない）。
    /// `true` を返す行は、式述語を一切評価せず安全に（エラーを起こさず）除外
    /// できる（`sql::exec` の DISTANCE 先行 SCALAR 事後フィルタが使う）。
    pub(crate) fn is_definitely_false(&self) -> bool {
        self.branches.iter().all(|b| !b.metadata_ok)
    }
}

/// [`BoundConjunction::metadata_verdict`] が返す 1 分岐ぶんの宣言的判定。
/// [`OrGroupMetadataVerdict::is_definitely_false`] は `metadata_ok` だけを見る
/// （`AND` の短絡評価により、ある分岐の `metadata_filters` が不一致なら
/// ネストした `or_groups` の値に関わらずその分岐は不一致が確定するため）。
#[derive(Debug, Clone)]
struct ConjunctionMetadataVerdict {
    metadata_ok: bool,
}

/// WHERE トップレベルの「同じ TEXT／ENUM 列への等価（または `IN`）だけの `OR` 群」
/// を 1 本の `InText` メタデータフィルタへ畳む（TASK-208・SQL-24）。畳むと
/// `sql::scalar_plan::classify_scalar_plan` が `IndexInList` へ分類でき、EXPLAIN と
/// 実行経路（exec／aggregate／group_by）が同じ束縛結果へ同時に追従する。
///
/// - 呼び出し元: `sql::parser::bind_where_predicates`（SQL WHERE）と
///   `sql::declarative_predicate::bind_declarative_predicates`（NoSQL filter）の
///   トップレベルのみ。
/// - トップレベル限定: 入れ子の `OR` は索引の効果が無いため対象外。CHECK は別の入口
///   （`sql::parser::bind_check_predicates`）で再帰本体を直接呼ぶため本関数を通らず、永続化・
///   再オープン時の再検証経路は不変。
/// - 分岐 2 個以上のみ（`OR` 群側の判定。JOIN の残余〔`sql::join::plan`〕と
///   `IN (SELECT ...)` の 1 チャンクは 1 分岐の `Or` 包みで、形状を保つ）。
/// - エラー順序のゲート: 式述語はエラーを返し得るが metadata フィルタは返さない。
///   畳むと `OR` 群が式述語より前に評価されるため、トップレベルに式述語が無く、
///   かつ畳まずに残る `OR` 群も式述語を含まない場合に限る。
/// - フィルタ件数は `MAX_METADATA_FILTERS` を超えない場合のみ追加する。
///
/// 条件を満たさない群は `or_filters` に残り `PlainScan` へ縮退する（新しいエラーは導入しない）。
pub(crate) fn fold_same_column_text_or_groups(
    metadata: &mut Vec<MetadataFilter>,
    expr_filters: &[BoundExpr],
    or_filters: Vec<BoundOrGroup>,
) -> Vec<BoundOrGroup> {
    if !expr_filters.is_empty() || or_filters.iter().any(|g| g.contains_expr()) {
        return or_filters;
    }
    let mut remaining = Vec::with_capacity(or_filters.len());
    for group in or_filters {
        let folded = if metadata.len() < declarative_filter::MAX_METADATA_FILTERS {
            group.as_same_column_text_in()
        } else {
            None
        };
        match folded {
            Some(f) => metadata.push(f),
            None => remaining.push(group),
        }
    }
    remaining
}

impl BoundConjunction {
    pub(crate) fn new(
        metadata_filters: Vec<MetadataFilter>,
        expr_filters: Vec<BoundExpr>,
        or_groups: Vec<BoundOrGroup>,
    ) -> Self {
        let expr_programs = expr_filters.iter().map(ExprProgram::compile).collect();
        Self {
            metadata_filters,
            expr_filters,
            expr_programs,
            or_groups,
        }
    }

    /// 1 分岐（`AND` の連言）を評価する。`pub(crate)`: `sql::row_policy` が利用者ポリシーの合成結果
    /// （連言）を同じ評価器で評価するために使う（第 2 の評価器を作らない）。
    pub(crate) fn matches(
        &self,
        scanned: &[Option<ScalarRef<'_>>],
        id: u64,
        embedding: &[f32],
        dim: usize,
        scratch: &mut Vec<StackValue>,
    ) -> Result<bool, SqlSurfaceError> {
        if !declarative_filter::matches_all(&self.metadata_filters, scanned) {
            return Ok(false);
        }
        for (expr, program) in self.expr_filters.iter().zip(&self.expr_programs) {
            if let Some(false) =
                eval_expr_predicate(expr, program, id, embedding, scanned, scratch)?
            {
                return Ok(false);
            }
        }
        for group in &self.or_groups {
            if !group.matches(scanned, id, embedding, dim, scratch)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// 評価エラーになる葉を「不明」とみなしても、この連言が偽に決まるか（どれか 1 つの条件が偽か）。行ポリシーの評価が
    /// エラーになったとき、`sql::row_policy` が、その行がほかの条件で隠れるかを確かめるために使う（Issue #4647）。
    /// 評価の順に依らない。「不明」にするのは [`is_row_value_error`] のエラーだけで、内部エラーなどは返す。
    ///
    /// 葉はそれぞれ多くて 1 回だけ評価し、値は次の葉の前に捨てる。1 回の評価の大きさと段数の上限（`54000`）は通常の
    /// 評価と同じなので、行の値しだいで通常の評価より大きいメモリを使うことは無い。
    pub(crate) fn is_false_ignoring_row_errors(
        &self,
        scanned: &[Option<ScalarRef<'_>>],
        id: u64,
        embedding: &[f32],
        scratch: &mut Vec<StackValue>,
    ) -> Result<bool, SqlSurfaceError> {
        if !declarative_filter::matches_all(&self.metadata_filters, scanned) {
            return Ok(true);
        }
        for (expr, program) in self.expr_filters.iter().zip(&self.expr_programs) {
            match eval_expr_predicate(expr, program, id, embedding, scanned, scratch) {
                Ok(Some(_)) => return Ok(true),
                Err(e) if !is_row_value_error(&e) => return Err(e),
                Ok(None) | Err(_) => {}
            }
        }
        for group in &self.or_groups {
            if group.is_false_ignoring_row_errors(scanned, id, embedding, scratch)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// 1 分岐（`AND` の連言）を三値論理で評価する（`CHECK` 用。TABLE-16・SQL-24 ポインタ）。
    ///
    /// 評価順は `metadata_filters` → `expr_filters` → `or_groups`（[`Self::matches`] と同じ）。
    /// FALSE が出た時点で打ち切り、UNKNOWN は記録して評価を続ける。全件評価して FALSE が
    /// 無ければ、UNKNOWN が 1 つでもあれば UNKNOWN、無ければ TRUE。
    ///
    /// fail-closed の規則:
    /// - 宣言的フィルタの列が `scanned` の範囲外 → `Internal`（NULL と取り違えて合格させない）
    /// - 非 NULL の値に対して葉が UNKNOWN（型不一致・壊れた格納値）→ `Internal`
    ///   （UNKNOWN＝合格にすると黙って通り、FALSE に写すと `NOT` で TRUE へ反転し得るため）
    /// - 式が Bool／NULL 以外 → `Internal`。式評価エラー（0 除算等）は元の分類のまま透過
    pub(crate) fn eval_three_valued(
        &self,
        scanned: &[Option<ScalarRef<'_>>],
        id: u64,
        embedding: &[f32],
        scratch: &mut Vec<StackValue>,
    ) -> Result<Truth, SqlSurfaceError> {
        let mut unknown = false;
        for filter in &self.metadata_filters {
            let value =
                scanned
                    .get(filter.column_index())
                    .ok_or_else(|| SqlSurfaceError::Internal {
                        detail: "predicate references a column outside the decoded row".to_string(),
                    })?;
            let leaf = filter.eval(*value);
            if leaf.is_none() && value.is_some() {
                return Err(SqlSurfaceError::Internal {
                    detail: "predicate evaluated to UNKNOWN on a non-NULL column value".to_string(),
                });
            }
            match Truth::from_option(leaf) {
                Truth::False => return Ok(Truth::False),
                Truth::Unknown => unknown = true,
                Truth::True => {}
            }
        }
        for program in &self.expr_programs {
            match program.eval(id, embedding, scanned, scratch)? {
                ExprValue::Bool(true) => {}
                ExprValue::Bool(false) => return Ok(Truth::False),
                ExprValue::Null => unknown = true,
                _ => {
                    return Err(SqlSurfaceError::Internal {
                        detail: "predicate expression did not evaluate to Bool".to_string(),
                    });
                }
            }
        }
        for group in &self.or_groups {
            match group.eval_three_valued(scanned, id, embedding, scratch)? {
                Truth::False => return Ok(Truth::False),
                Truth::Unknown => unknown = true,
                Truth::True => {}
            }
        }
        Ok(if unknown { Truth::Unknown } else { Truth::True })
    }

    /// 本連言（入れ子の OR 群を含む）が参照するスカラー列を `mask` へ反映する。
    pub(crate) fn mark_scalar_column_mask(&self, mask: &mut [bool]) {
        for filter in &self.metadata_filters {
            if let Some(slot) = mask.get_mut(filter.column_index()) {
                *slot = true;
            }
        }
        for expr in &self.expr_filters {
            udf_call::mark_referenced_scalar_columns(expr, mask);
        }
        for group in &self.or_groups {
            group.mark_scalar_column_mask(mask);
        }
    }

    pub(crate) fn references_embedding(&self) -> bool {
        self.expr_filters.iter().any(udf_call::references_embedding)
            || self
                .or_groups
                .iter()
                .any(BoundOrGroup::references_embedding)
    }

    pub(crate) fn visit_column_indices(&self, out: &mut dyn FnMut(usize)) {
        for filter in &self.metadata_filters {
            out(filter.column_index());
        }
        // Issue #919・SQL-26: OR 分岐内の式述語が参照する `TEXT` 列も
        // デコード対象へ含める（欠けるとマスク外参照＝実 NULL との取り違えに
        // なる。`sql::scan`／`sql::aggregate` 等の `scalar_mask` 導出と同じ理由）。
        for expr in &self.expr_filters {
            udf_call::visit_referenced_scalar_columns(expr, out);
        }
        for group in &self.or_groups {
            group.visit_column_indices(out);
        }
    }

    fn contains_expr(&self) -> bool {
        !self.expr_filters.is_empty() || self.or_groups.iter().any(BoundOrGroup::contains_expr)
    }

    /// [`BoundOrGroup::metadata_verdict`] の分岐単位の本体。`scanned` に対して
    /// `metadata_filters` だけを評価する（式述語には触れない。エラーを返さない）。
    fn metadata_verdict(&self, scanned: &[Option<ScalarRef<'_>>]) -> ConjunctionMetadataVerdict {
        ConjunctionMetadataVerdict {
            metadata_ok: declarative_filter::matches_all(&self.metadata_filters, scanned),
        }
    }
}

/// 葉（1 行に対する 1 つの式述語）の評価で出たエラー `e` を、行の値が原因とみなすか。行ポリシーの評価
/// （`sql::row_policy`）が、隠れた行の値をエラーの有無から分からなくするために使う（Issue #4647）。
///
/// 渡してよいのは [`BoundConjunction::matches`] などの葉の評価から返ったエラーだけ。束縛は済んでいるので、評価で出る
/// エラーは、範囲外・ゼロ除算のほか、結果の長さや評価の段数の上限（`54000`）、値をパターンや型名として読めない場合
/// （`0A000` など）も、その行の値で決まる。コードを列挙すると漏れるので、行の値に依らない内部エラーと取り消しだけを
/// 除く。文やトランザクション全体の上限（時間・行数・メモリの合計）は葉の外で判定するので、ここには来ない。葉の中で
/// 判定するものを足すときは、ここで除くこと。
pub(crate) fn is_row_value_error(e: &SqlSurfaceError) -> bool {
    !matches!(
        e.error_class(),
        ErrorClass::InternalError | ErrorClass::QueryCanceled
    )
}

/// [`BoundConjunction::expr_filters`] の 1 要素を評価する（[`BoundConjunction::
/// matches`] が使い、第 2 の評価器を作らない）。`Ok(Some(false))` は分岐全体を
/// 不一致として打ち切るべきことを示し、`Ok(None)` は一致（呼び出し元は次の
/// 式述語へ進む）を示す。
fn eval_expr_predicate(
    expr: &BoundExpr,
    program: &ExprProgram,
    id: u64,
    embedding: &[f32],
    row_scalars: &[Option<ScalarRef<'_>>],
    scratch: &mut Vec<StackValue>,
) -> Result<Option<bool>, SqlSurfaceError> {
    let references_embedding = udf_call::references_embedding(expr);
    // `dim == 0`（`VECTOR` 列が NULL）の行の NULL 伝播は `program.eval` 自身
    // （`ExprStep::PushVector` の空スライス判定。`sql::expr_program` 参照）が行う。
    // 静的な式木走査（`references_embedding`）で事前除外すると、`CASE` の選ばれない
    // 分岐に embedding 参照があるだけの葉まで誤って偽にするため、評価時点で判定する。
    let row_embedding: &[f32] = if references_embedding { embedding } else { &[] };
    match program.eval(id, row_embedding, row_scalars, scratch)? {
        ExprValue::Bool(true) => Ok(None),
        // NULL（UNKNOWN）は非該当として扱う（対象ビヘイビア: SQL-26。Issue #921・
        // Issue #919（AC2）。PostgreSQL の 3 値論理と同じ扱い）。
        ExprValue::Bool(false) | ExprValue::Null => Ok(Some(false)),
        // 束縛段（`sql::parser::bind_where_predicates`）が `WHERE` 式述語の型を
        // `Bool` に限定済みのため到達しない。
        _ => Err(SqlSurfaceError::invalid_input(
            "WHERE expression did not evaluate to a boolean",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eq(col: usize, v: &str) -> BoundConjunction {
        with_op(col, FilterOp::Equals(v.to_string()))
    }

    fn in_text(col: usize, vs: &[&str]) -> BoundConjunction {
        with_op(
            col,
            FilterOp::InText(vs.iter().map(|s| s.to_string()).collect()),
        )
    }

    fn with_op(col: usize, op: FilterOp) -> BoundConjunction {
        BoundConjunction::new(vec![MetadataFilter::for_test(col, op)], vec![], vec![])
    }

    fn folded_values(group: &BoundOrGroup) -> Option<Vec<String>> {
        match group.as_same_column_text_in()?.op() {
            FilterOp::InText(v) => Some(v.clone()),
            _ => None,
        }
    }

    #[test]
    fn folds_equals_and_in_with_sort_and_dedup() {
        let g = BoundOrGroup::new(vec![eq(1, "b"), in_text(1, &["c", "a"]), eq(1, "a")]);
        assert_eq!(
            folded_values(&g),
            Some(vec!["a".into(), "b".into(), "c".into()])
        );
        assert_eq!(
            g.as_same_column_text_in().map(|f| f.column_index()),
            Some(1)
        );
    }

    #[test]
    fn folds_identical_literals_to_single_value() {
        let g = BoundOrGroup::new(vec![eq(0, "a"), eq(0, "a")]);
        assert_eq!(folded_values(&g), Some(vec!["a".into()]));
    }

    #[test]
    fn rejects_single_branch_and_empty() {
        assert!(BoundOrGroup::new(vec![eq(0, "a")])
            .as_same_column_text_in()
            .is_none());
        assert!(BoundOrGroup::new(vec![]).as_same_column_text_in().is_none());
    }

    #[test]
    fn rejects_different_columns() {
        let g = BoundOrGroup::new(vec![eq(0, "a"), eq(1, "b")]);
        assert!(g.as_same_column_text_in().is_none());
    }

    #[test]
    fn rejects_non_equality_ops() {
        for op in [
            FilterOp::StartsWith("a".into()),
            FilterOp::IsNull,
            FilterOp::BoolEquals(true),
            FilterOp::Not(Box::new(FilterOp::Equals("a".into()))),
        ] {
            let g = BoundOrGroup::new(vec![eq(0, "x"), with_op(0, op)]);
            assert!(g.as_same_column_text_in().is_none());
        }
    }

    #[test]
    fn rejects_branch_with_two_filters_or_nested_or() {
        let two = BoundConjunction::new(
            vec![
                MetadataFilter::for_test(0, FilterOp::Equals("a".into())),
                MetadataFilter::for_test(1, FilterOp::Equals("b".into())),
            ],
            vec![],
            vec![],
        );
        assert!(BoundOrGroup::new(vec![eq(0, "x"), two])
            .as_same_column_text_in()
            .is_none());
        let nested = BoundConjunction::new(
            vec![MetadataFilter::for_test(0, FilterOp::Equals("a".into()))],
            vec![],
            vec![BoundOrGroup::new(vec![eq(0, "p"), eq(0, "q")])],
        );
        assert!(BoundOrGroup::new(vec![eq(0, "x"), nested])
            .as_same_column_text_in()
            .is_none());
    }

    #[test]
    fn enforces_total_value_limit() {
        let a: Vec<String> = (0..255).map(|i| format!("v{i:04}")).collect();
        let refs: Vec<&str> = a.iter().map(String::as_str).collect();
        let ok = BoundOrGroup::new(vec![in_text(0, &refs), eq(0, "zzz")]);
        assert_eq!(folded_values(&ok).map(|v| v.len()), Some(256));
        let over = BoundOrGroup::new(vec![in_text(0, &refs), eq(0, "zzz"), eq(0, "yyy")]);
        assert!(over.as_same_column_text_in().is_none());
    }

    // ---- Issue #3242: 三値評価器 ----

    #[test]
    fn truth_tables_follow_kleene_logic() {
        use Truth::{False as F, True as T, Unknown as U};
        for (a, b, and, or) in [
            (T, T, T, T),
            (T, F, F, T),
            (T, U, U, T),
            (F, F, F, F),
            (F, U, F, U),
            (U, U, U, U),
        ] {
            assert_eq!(a.and(b), and, "{a:?} AND {b:?}");
            assert_eq!(b.and(a), and, "{b:?} AND {a:?}");
            assert_eq!(a.or(b), or, "{a:?} OR {b:?}");
            assert_eq!(b.or(a), or, "{b:?} OR {a:?}");
        }
        assert_eq!(T.not(), F);
        assert_eq!(F.not(), T);
        assert_eq!(U.not(), U);
        assert_eq!(Truth::from_option(None), U);
        assert_eq!(Truth::from_option(Some(true)), T);
        assert_eq!(Truth::from_option(Some(false)), F);
    }

    fn eval3(conj: &BoundConjunction, row: &[Option<ScalarRef<'_>>]) -> Truth {
        eval3_result(conj, row).expect("eval")
    }

    fn eval3_result(
        conj: &BoundConjunction,
        row: &[Option<ScalarRef<'_>>],
    ) -> Result<Truth, SqlSurfaceError> {
        conj.eval_three_valued(row, 1, &[], &mut Vec::new())
    }

    fn text_row<'a>(vals: &[Option<&'a str>]) -> Vec<Option<ScalarRef<'a>>> {
        vals.iter().map(|v| v.map(ScalarRef::Text)).collect()
    }

    #[test]
    fn or_group_short_circuits_on_true_and_propagates_unknown() {
        let group = |a: &str, b: &str| {
            BoundConjunction::new(
                vec![],
                vec![],
                vec![BoundOrGroup::new(vec![eq(0, a), eq(1, b)])],
            )
        };
        // TRUE OR _ は TRUE。
        assert_eq!(
            eval3(&group("x", "y"), &text_row(&[Some("x"), Some("z")])),
            Truth::True
        );
        // FALSE OR UNKNOWN は UNKNOWN。
        assert_eq!(
            eval3(&group("x", "y"), &text_row(&[Some("z"), None])),
            Truth::Unknown
        );
        // FALSE OR FALSE は FALSE。
        assert_eq!(
            eval3(&group("x", "y"), &text_row(&[Some("z"), Some("z")])),
            Truth::False
        );
        // 空の OR 群は FALSE。
        let empty = BoundConjunction::new(vec![], vec![], vec![BoundOrGroup::new(vec![])]);
        assert_eq!(eval3(&empty, &[]), Truth::False);
    }

    #[test]
    fn conjunction_false_wins_over_unknown() {
        let conj = BoundConjunction::new(
            vec![
                MetadataFilter::for_test(0, FilterOp::Equals("x".into())),
                MetadataFilter::for_test(1, FilterOp::Equals("y".into())),
            ],
            vec![],
            vec![],
        );
        assert_eq!(eval3(&conj, &text_row(&[None, Some("z")])), Truth::False);
        assert_eq!(eval3(&conj, &text_row(&[None, Some("y")])), Truth::Unknown);
        assert_eq!(
            eval3(&conj, &text_row(&[Some("x"), Some("y")])),
            Truth::True
        );
        // IS NULL は NULL 値に対して TRUE（葉の三値評価を共有している）。
        let is_null = BoundConjunction::new(
            vec![MetadataFilter::for_test(0, FilterOp::IsNull)],
            vec![],
            vec![],
        );
        assert_eq!(eval3(&is_null, &text_row(&[None])), Truth::True);
        assert_eq!(eval3(&is_null, &text_row(&[Some("a")])), Truth::False);
    }

    #[test]
    fn non_null_unknown_leaf_and_out_of_range_index_are_internal_errors() {
        let mismatched = BoundConjunction::new(
            vec![MetadataFilter::for_test(0, FilterOp::BoolEquals(true))],
            vec![],
            vec![],
        );
        assert!(matches!(
            eval3_result(&mismatched, &text_row(&[Some("x")])),
            Err(SqlSurfaceError::Internal { .. })
        ));
        let out_of_range = eq(5, "x");
        assert!(matches!(
            eval3_result(&out_of_range, &text_row(&[Some("x")])),
            Err(SqlSurfaceError::Internal { .. })
        ));
    }
}
