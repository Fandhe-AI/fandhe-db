//! 行単位の宣言的制約の単一の検査点: テナント内一意性制約（`PRIMARY KEY`・UNIQUE）・`CHECK`（TABLE-16・TASK-204）・
//! `FOREIGN KEY`（TABLE-17・TASK-205）。入口は書き込んだ行側の [`enforce_row_constraints_in_txn`] と、参照先側
//! （削除・更新された行を参照する行が残っていないか）の [`enforce_referencing_rows_in_txn`]。
//!
//! 呼び出し契約: `tenant.rs` の各書き込み関数が、`operation_id` 台帳への記録と行の書き込みの後・テーブル世代 bump と
//! commit の前に、同一 write トランザクション内から呼ぶ（台帳照合が先なので再送判定が優先される）。`catalog.rs` の生
//! 書き込み API は経由しないが、`catalog::reject_constrained_table_for_raw_write` が制約宣言済みテーブルへの書き込みを
//! fail-closed に拒否する。`CHECK` は一意性制約より先に評価する（両方に違反する行は `23514`）。
//!
//! 参照アクション（`CASCADE`・`SET NULL`・`SET DEFAULT`）: (1) [`propagate_referential_actions`] が子テーブルへ再帰適用し、
//! (2) 変更した各テーブルを参照する全 `FOREIGN KEY` の事後検証（[`verify_no_action_backstop`]）が最終状態の参照整合性を
//! fail-closed に保証する。連鎖の深さ・対象行数の上限（[`MAX_REFERENTIAL_ACTION_DEPTH`]・[`MAX_REFERENTIAL_ACTION_ROWS`]）
//! 超過は適用前に `TenantWriteError::ReferentialActionLimitExceeded` で拒否する。`TRUNCATE` は連鎖させず (2) のみ行う。
//!
//! キー: 主キーの構成列の NULL・列欠落は内部矛盾として fail-closed に拒否する。UNIQUE は NULLS DISTINCT（NULL を含む行は
//! 対象外）。等価判定は型タグ＋長さ前置の正準キーバイト列で、永続一意索引（[`unique_index`]）への点照会で行う。
//!
//! テナント境界（RLS-9・RLS-10 (c)）: 走査は常にサーバー側導出テナントに閉じ、他テナントの行には触れない。母集合は
//! テナントが所有する全行（`Public`／`Private` を問わない）で、二次索引・世代整合キャッシュは流用しない（可視行前提のため）。
//! 違反時の `TenantWriteError::UniqueViolation` はキー値・列名・行 id・テナント名を含まない固定文言。

pub(crate) mod integrity_audit;
pub(crate) mod rebuild;
mod unique_index;

use crate::catalog::{
    CatalogError, ColumnType, ForeignKeyDef, ForeignKeyDeferrability, ForeignKeyMatch, ParentEvent,
    ReferentialAction, TableSchema,
};
use crate::row_codec::ScalarRef;
use crate::sql::udf_call::ExprArith;
use crate::storage::change_log::{CaptureWriteTxn as _, CapturingTable};
use crate::storage::rowid::{row_key, split_row_key, RowId};
use crate::tenant::TenantWriteError;
use redb::ReadableTable;
use std::collections::{BTreeSet, HashMap, HashSet};

/// 一意キー 1 個分の NULL の扱い。`key_index.rs` も永続索引のキー正準化に
/// 共有する（索引は常に [`NullPolicy::Skip`] で使う。索引化と主キーの NULL
/// 拒否は別の関心事のため）。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum NullPolicy {
    /// 主キー: 構成列の NULL は内部矛盾（`nullable == false` が不変条件）。
    Reject,
    /// UNIQUE 制約・永続キー索引: NULL を含む行は対象外（NULLS DISTINCT）。
    Skip,
}

/// 一意キー 1 個分の検査仕様（構成列の論理インデックスと NULL の扱い）。
/// `key_index.rs` が永続索引のキー正準化にも共有する（`pub(crate)`）。
pub(crate) struct KeySpec {
    indices: Vec<usize>,
    null_policy: NullPolicy,
}

impl KeySpec {
    pub(crate) fn new(indices: Vec<usize>, null_policy: NullPolicy) -> Self {
        Self {
            indices,
            null_policy,
        }
    }

    pub(crate) fn indices(&self) -> &[usize] {
        &self.indices
    }
}

/// [`decode_key_columns`] の呼び出し回数を数えるテスト専用カウンタ
/// （スレッドローカル。cargo test の並列実行下でも他テストと干渉しない）。
/// `key_index.rs` の
/// `foreign_key_check_cost_does_not_scale_with_row_count` が、索引未登録時の
/// 全行走査フォールバック（呼び出し回数がテナントの行数に比例する）と、
/// 索引経路（呼び出し回数が書き込んだ行数だけに依存し行数に依存しない）を
/// 区別する受入基準の計測点として使う。
#[cfg(test)]
pub(crate) mod test_counters {
    use std::cell::Cell;

    thread_local! {
        static DECODE_KEY_COLUMNS_CALLS: Cell<u64> = const { Cell::new(0) };
    }

    pub(crate) fn reset() {
        DECODE_KEY_COLUMNS_CALLS.with(|c| c.set(0));
    }

    pub(crate) fn get() -> u64 {
        DECODE_KEY_COLUMNS_CALLS.with(|c| c.get())
    }

    pub(crate) fn increment() {
        DECODE_KEY_COLUMNS_CALLS.with(|c| c.set(c.get().saturating_add(1)));
    }
}

/// `schema` が宣言する全一意キー（主キー → UNIQUE 制約の宣言順）の検査仕様と、
/// それらの構成列の和集合マスク（`row_codec::scan_scalar_columns_masked` へ
/// 渡す）を組み立てる。列名解決の失敗は `validate_schema`（`create_table`／
/// カタログ decode の両方が通す）が起こり得ないことを保証する不変条件だが、
/// 内部矛盾があっても panic せず fail-closed に拒否する。
fn key_specs(schema: &TableSchema) -> Result<(Vec<KeySpec>, Vec<bool>), CatalogError> {
    let resolve = |name: &String| -> Result<usize, CatalogError> {
        schema
            .columns
            .iter()
            .position(|c| &c.name == name)
            .ok_or_else(|| {
                CatalogError::Invalid(
                    "unique key column not found in live schema columns".to_string(),
                )
            })
    };
    let mut specs: Vec<KeySpec> = Vec::new();
    if let Some(pk_cols) = schema.primary_key() {
        specs.push(KeySpec {
            indices: pk_cols.iter().map(resolve).collect::<Result<_, _>>()?,
            null_policy: NullPolicy::Reject,
        });
    }
    for constraint in schema.unique_constraints() {
        specs.push(KeySpec {
            indices: constraint
                .columns()
                .iter()
                .map(resolve)
                .collect::<Result<_, _>>()?,
            null_policy: NullPolicy::Skip,
        });
    }
    let mut mask = vec![false; schema.columns.len()];
    for spec in &specs {
        for &idx in &spec.indices {
            if let Some(slot) = mask.get_mut(idx) {
                *slot = true;
            }
        }
    }
    Ok((specs, mask))
}

/// 一意の式索引（INDEX-9・INDEX-10、Issue #1651）の要素 1 個。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExprUniqueElem {
    /// 素の列（スキーマ上の論理インデックス）。
    Column(usize),
    /// 式要素（[`crate::sql::expression_key_index::CompiledIndexExpressions`] 内の通し番号）。
    Expr(usize),
}

/// 一意の式索引 1 本の検査仕様。NULLS DISTINCT（どれか 1 要素でも NULL ならキーを持たない）。
pub(crate) struct ExprUniqueSpec {
    index_name: String,
    elements: Vec<ExprUniqueElem>,
}

/// 部分 UNIQUE 索引（INDEX-11 (4)、Issue #1657）1 本の検査仕様。述語が TRUE の行だけがキーを持ち
/// （NULL・FALSE の行はキーなし）、キーを持つ行どうしの間でだけ一意性を強制する。要素の NULL は
/// NULLS DISTINCT（INDEX-9 と同じ）。式要素は `compiled`（この索引専用）の通し番号で引く。
struct PartialUniqueSpec {
    index_name: String,
    predicate: crate::sql::index_predicate::BoundIndexPredicate,
    elements: Vec<ExprUniqueElem>,
    compiled: Option<crate::sql::expression_key_index::CompiledIndexExpressions>,
}

/// 永続一意索引（`user_uniq/{table}`）が強制する全キーの仕様。序数（ordinal）は主キー → UNIQUE 制約
/// （[`key_specs`] の順）→ 一意の式索引（索引名の昇順）→ 部分 UNIQUE 索引（索引名の昇順）の順に振る。
/// 列だけのキー・式一意キーのバイト列は部分 UNIQUE 索引の有無に関わらず従来と同一（Issue #1651・#1657）。
pub(crate) struct UniqueKeyPlan {
    specs: Vec<KeySpec>,
    expr_specs: Vec<ExprUniqueSpec>,
    /// 部分 UNIQUE 索引（Issue #1657）。序数は `specs`・`expr_specs` の後ろ。
    partial_specs: Vec<PartialUniqueSpec>,
    /// 列要素（`specs`・式一意索引・部分 UNIQUE 索引の素の列）の和集合マスク。
    mask: Vec<bool>,
}

impl UniqueKeyPlan {
    /// `schema` の主キー・UNIQUE 制約と、索引カタログの一意の式索引 `decls` から仕様を組み立てる。
    /// 列名の解決失敗は内部矛盾（`DROP COLUMN` が参照する式索引を同一 txn で消すため通常は起きない）
    /// で、fail-closed に拒否する。
    pub(crate) fn build(
        schema: &TableSchema,
        decls: &crate::catalog::TableExpressionDecls,
    ) -> Result<Self, TenantWriteError> {
        let (specs, mut mask) = key_specs(schema)?;
        let mut expr_specs: Vec<ExprUniqueSpec> = Vec::new();
        for unique in &decls.uniques {
            let mut elements: Vec<ExprUniqueElem> = Vec::with_capacity(unique.elements.len());
            for element in &unique.elements {
                match element {
                    crate::catalog::UniqueElementDecl::Column(name) => {
                        let idx = schema
                            .columns
                            .iter()
                            .position(|c| &c.name == name)
                            .ok_or_else(|| {
                                internal("unique expression index column not found in live schema")
                            })?;
                        if let Some(slot) = mask.get_mut(idx) {
                            *slot = true;
                        }
                        elements.push(ExprUniqueElem::Column(idx));
                    }
                    crate::catalog::UniqueElementDecl::Expr(pos) => {
                        elements.push(ExprUniqueElem::Expr(*pos));
                    }
                }
            }
            expr_specs.push(ExprUniqueSpec {
                index_name: unique.index_name.clone(),
                elements,
            });
        }
        // 部分 UNIQUE 索引（Issue #1657）。述語・式要素は保存テキストを再解析・再束縛して使う
        // （漂流は `CorruptSchema` で拒否）。部分索引の式要素は `decls.keys` に入らないため、索引ごとに
        // 専用のコンパイル結果を持つ。
        let mut partial_specs: Vec<PartialUniqueSpec> = Vec::new();
        for partial in decls.partials.iter().filter(|p| p.unique) {
            let predicate = crate::sql::index_predicate::compile_stored_predicate(schema, partial)?;
            let compiled = crate::sql::expression_key_index::CompiledIndexExpressions::compile(
                schema,
                &partial.expression_keys(),
            )?;
            let mut elements: Vec<ExprUniqueElem> = Vec::with_capacity(partial.elements.len());
            let mut expr_pos = 0usize;
            for element in &partial.elements {
                match element {
                    crate::catalog::PartialElementDecl::Column(name) => {
                        let idx = schema
                            .columns
                            .iter()
                            .position(|c| &c.name == name)
                            .ok_or_else(|| {
                                internal("partial unique index column not found in live schema")
                            })?;
                        if let Some(slot) = mask.get_mut(idx) {
                            *slot = true;
                        }
                        elements.push(ExprUniqueElem::Column(idx));
                    }
                    crate::catalog::PartialElementDecl::Expr(_) => {
                        elements.push(ExprUniqueElem::Expr(expr_pos));
                        expr_pos = expr_pos.saturating_add(1);
                    }
                }
            }
            partial_specs.push(PartialUniqueSpec {
                index_name: partial.index_name.clone(),
                predicate,
                elements,
                compiled,
            });
        }
        let total = specs
            .len()
            .saturating_add(expr_specs.len())
            .saturating_add(partial_specs.len());
        if total > usize::from(u16::MAX) {
            return Err(internal("unique key ordinal exceeds u16 range"));
        }
        Ok(Self {
            specs,
            expr_specs,
            partial_specs,
            mask,
        })
    }

    /// 作成中の部分 UNIQUE 索引 1 本だけの仕様（重複走査用。主キー・UNIQUE 制約・他の索引は含めない）。
    /// `decl.unique` が偽でも、この索引を一意として扱う。
    pub(crate) fn for_single_partial_unique_index(
        schema: &TableSchema,
        decl: &crate::catalog::DeclaredPartialIndex,
    ) -> Result<Self, TenantWriteError> {
        let mut forced = decl.clone();
        forced.unique = true;
        let decls = crate::catalog::TableExpressionDecls {
            keys: Vec::new(),
            uniques: Vec::new(),
            partials: vec![forced],
            gins: Vec::new(),
        };
        let mut plan = Self::build(schema, &decls)?;
        plan.specs.clear();
        let mut mask = vec![false; schema.columns.len()];
        for spec in &plan.partial_specs {
            for element in &spec.elements {
                if let ExprUniqueElem::Column(idx) = element {
                    if let Some(slot) = mask.get_mut(*idx) {
                        *slot = true;
                    }
                }
            }
        }
        plan.mask = mask;
        Ok(plan)
    }

    /// 作成中の一意の式索引 1 本だけの仕様（重複走査用。主キー・UNIQUE 制約は含めない）。
    pub(crate) fn for_single_expression_index(
        schema: &TableSchema,
        elements: &[crate::catalog::UniqueElementDecl],
    ) -> Result<Self, TenantWriteError> {
        let decls = crate::catalog::TableExpressionDecls {
            keys: Vec::new(),
            uniques: vec![crate::catalog::DeclaredUniqueExpressionIndex {
                index_name: String::new(),
                elements: elements.to_vec(),
            }],
            partials: Vec::new(),
            gins: Vec::new(),
        };
        let mut plan = Self::build(schema, &decls)?;
        plan.specs.clear();
        // 主キー・UNIQUE 制約の列を復元しないよう、マスクを式一意索引の素の列だけへ絞る。
        let mut mask = vec![false; schema.columns.len()];
        for spec in &plan.expr_specs {
            for element in &spec.elements {
                if let ExprUniqueElem::Column(idx) = element {
                    if let Some(slot) = mask.get_mut(*idx) {
                        *slot = true;
                    }
                }
            }
        }
        plan.mask = mask;
        Ok(plan)
    }

    /// 検査すべきキーが 1 つも無いか。
    pub(crate) fn is_empty(&self) -> bool {
        self.specs.is_empty() && self.expr_specs.is_empty() && self.partial_specs.is_empty()
    }

    /// 序数の個数。
    pub(crate) fn ordinal_count(&self) -> usize {
        self.specs
            .len()
            .saturating_add(self.expr_specs.len())
            .saturating_add(self.partial_specs.len())
    }

    /// 列だけのキー仕様（主キー・UNIQUE 制約）。
    pub(crate) fn column_specs(&self) -> &[KeySpec] {
        &self.specs
    }

    /// 1 行の物理バイト列 `buf`（行ヘッダ付き）から、序数順の正準キー（NULL を含む行は `None`）を
    /// 計算する。列要素は [`push_canonical_component`]、式要素は式の評価結果の分類
    /// （[`crate::sql::expression_key_index::CompiledIndexExpressions::push_unique_key_component`]）
    /// から作る。書き込み検査・バックフィル・読み戻し・作成時の重複走査が必ずこの関数を通る
    /// （2 系統に分けない）。式の評価エラーは文を拒否する側のエラーで返す。
    pub(crate) fn row_keys(
        &self,
        schema: &TableSchema,
        compiled: Option<&crate::sql::expression_key_index::CompiledIndexExpressions>,
        id: u64,
        buf: &[u8],
    ) -> Result<Vec<Option<Vec<u8>>>, TenantWriteError> {
        let mut out: Vec<Option<Vec<u8>>> = Vec::new();
        out.try_reserve_exact(self.ordinal_count())
            .map_err(|_| internal("unique key allocation failed"))?;
        let values = if self.mask.iter().any(|&m| m) {
            decode_key_columns(schema, &self.mask, buf)?
        } else {
            Vec::new()
        };
        for spec in &self.specs {
            out.push(key_bytes(spec, &values).map_err(internal)?);
        }
        if self.expr_specs.is_empty() && self.partial_specs.is_empty() {
            return Ok(out);
        }
        let mut embedding: Vec<f32> = Vec::new();
        let (_dim, metadata) =
            crate::storage::decode_row_embedding_and_metadata_into(buf, &mut embedding)?;
        if !self.expr_specs.is_empty() {
            let compiled =
                compiled.ok_or_else(|| internal("unique expression index is not compiled"))?;
            for spec in &self.expr_specs {
                let key = Self::element_key(
                    &spec.elements,
                    schema,
                    Some(compiled),
                    id,
                    &values,
                    &embedding,
                    metadata,
                )?;
                out.push(key);
            }
        }
        // 部分 UNIQUE 索引（Issue #1657）。述語が TRUE でない行はキーを持たない（索引外）。
        let mut scratch = Vec::new();
        for spec in &self.partial_specs {
            let member = spec
                .predicate
                .eval(schema, id, &embedding, metadata, &mut scratch)
                .map_err(crate::sql::index_predicate::map_predicate_eval_error)?;
            if !member {
                out.push(None);
                continue;
            }
            let key = Self::element_key(
                &spec.elements,
                schema,
                spec.compiled.as_ref(),
                id,
                &values,
                &embedding,
                metadata,
            )?;
            out.push(key);
        }
        Ok(out)
    }

    /// 要素列（素の列・式）から 1 索引分の正準キーを作る。どれか 1 要素でも NULL なら `None`
    /// （NULLS DISTINCT）。式一意索引と部分 UNIQUE 索引が共有する（キーの作り方を 2 系統にしない）。
    fn element_key(
        elements: &[ExprUniqueElem],
        schema: &TableSchema,
        compiled: Option<&crate::sql::expression_key_index::CompiledIndexExpressions>,
        id: u64,
        values: &[Option<ScalarRef<'_>>],
        embedding: &[f32],
        metadata: &[u8],
    ) -> Result<Option<Vec<u8>>, TenantWriteError> {
        let mut key: Vec<u8> = Vec::new();
        for element in elements {
            match element {
                ExprUniqueElem::Column(idx) => match values.get(*idx).and_then(|v| v.as_ref()) {
                    Some(value) => {
                        push_canonical_component(&mut key, *value).map_err(internal)?;
                    }
                    None => return Ok(None),
                },
                ExprUniqueElem::Expr(pos) => {
                    let compiled =
                        compiled.ok_or_else(|| internal("unique expression is not compiled"))?;
                    if !compiled.push_unique_key_component(
                        *pos, schema, id, embedding, metadata, &mut key,
                    )? {
                        return Ok(None);
                    }
                }
            }
        }
        Ok(Some(key))
    }

    /// `other` が、どの行からも同じ序数・同じキーを作るか（列は名前ではなく位置で比べる）。列の改名の前後で、
    /// 既存のキーをそのまま使えることの照合用。列の型は呼び出し元が比べる。
    fn same_keys(&self, other: &Self) -> bool {
        self.specs.len() == other.specs.len()
            && self
                .specs
                .iter()
                .zip(&other.specs)
                .all(|(a, b)| a.indices == b.indices && a.null_policy == b.null_policy)
            && self.expr_specs.len() == other.expr_specs.len()
            && self
                .expr_specs
                .iter()
                .zip(&other.expr_specs)
                .all(|(a, b)| a.index_name == b.index_name && a.elements == b.elements)
            && self.partial_specs.len() == other.partial_specs.len()
            && self
                .partial_specs
                .iter()
                .zip(&other.partial_specs)
                .all(|(a, b)| {
                    a.index_name == b.index_name
                        && a.elements == b.elements
                        && a.predicate.same_membership(&b.predicate)
                        && same_compiled_keys(a.compiled.as_ref(), b.compiled.as_ref())
                })
    }

    /// 永続一意索引のマーカーに載せるシグネチャの式一意索引部分を `out` へ足す。索引名・要素の
    /// 種別（列名と型タグ、または式の正規化 SQL・結果型・参照列の名前と型の指紋）を含めるため、
    /// 作成・削除・式の変更・参照列の型変更のたびに変わり、古い正引きエントリは再構築で捨てられる。参照列の改名でも
    /// 変わるが、改名はマーカーを付け替えるので作り直さない（[`carry_unique_index_over_rename`]）。
    pub(crate) fn push_expression_signature(
        &self,
        schema: &TableSchema,
        compiled: Option<&crate::sql::expression_key_index::CompiledIndexExpressions>,
        out: &mut Vec<u8>,
    ) -> Result<(), TenantWriteError> {
        out.extend_from_slice(&(self.expr_specs.len() as u32).to_be_bytes());
        for spec in &self.expr_specs {
            Self::push_index_signature(&spec.index_name, &spec.elements, schema, compiled, out)?;
        }
        // 部分 UNIQUE 索引（Issue #1657）。索引名・述語の正規化 SQL と計算の版・要素の種別を含めるため、作成・
        // 削除・述語や式の変更・参照列の型変更でマーカーが不一致になり再構築される（改名は上と同じ）。
        out.extend_from_slice(&(self.partial_specs.len() as u32).to_be_bytes());
        for spec in &self.partial_specs {
            Self::push_index_signature(
                &spec.index_name,
                &spec.elements,
                schema,
                spec.compiled.as_ref(),
                out,
            )?;
            let predicate = spec.predicate.sql.as_bytes();
            out.extend_from_slice(
                &predicate_len_field(predicate.len(), spec.predicate.arith)?.to_be_bytes(),
            );
            out.extend_from_slice(predicate);
        }
        Ok(())
    }

    /// 式一意索引・部分 UNIQUE 索引 1 本分のシグネチャ（索引名と要素の種別・列名・型タグ／式の署名）。
    fn push_index_signature(
        index_name: &str,
        elements: &[ExprUniqueElem],
        schema: &TableSchema,
        compiled: Option<&crate::sql::expression_key_index::CompiledIndexExpressions>,
        out: &mut Vec<u8>,
    ) -> Result<(), TenantWriteError> {
        let name = index_name.as_bytes();
        out.push(u8::try_from(name.len()).unwrap_or(u8::MAX));
        out.extend_from_slice(name);
        out.extend_from_slice(&(elements.len() as u32).to_be_bytes());
        for element in elements {
            match element {
                ExprUniqueElem::Column(idx) => {
                    out.push(SIGNATURE_ELEMENT_COLUMN);
                    let column = schema.columns.get(*idx);
                    out.push(column.map(|c| c.ty.unique_key_tag()).unwrap_or(0));
                    let col_name = column.map(|c| c.name.as_bytes()).unwrap_or(&[]);
                    out.push(u8::try_from(col_name.len()).unwrap_or(u8::MAX));
                    out.extend_from_slice(col_name);
                }
                ExprUniqueElem::Expr(pos) => {
                    let compiled = compiled
                        .ok_or_else(|| internal("unique expression index is not compiled"))?;
                    out.push(match compiled.element_arith(*pos)? {
                        ExprArith::Float => SIGNATURE_ELEMENT_EXPR,
                        ExprArith::Typed => SIGNATURE_ELEMENT_TYPED_EXPR,
                    });
                    compiled.push_signature(*pos, schema, out)?;
                }
            }
        }
        Ok(())
    }
}

/// 式要素の評価器どうしの [`UniqueKeyPlan::same_keys`]（無い側があれば、両方とも無いときだけ真）。
fn same_compiled_keys(
    a: Option<&crate::sql::expression_key_index::CompiledIndexExpressions>,
    b: Option<&crate::sql::expression_key_index::CompiledIndexExpressions>,
) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => a.same_keys(b),
        _ => false,
    }
}

/// シグネチャの要素の種別。[`ExprArith::Float`] の式は計算の版の導入前と同じ値にして、既存の索引の
/// マーカーを有効なまま保つ。[`ExprArith::Typed`] の式は種別そのものを変え、同じ式の倍精度のキーと
/// 取り違えない（Issue #4647）。
const SIGNATURE_ELEMENT_COLUMN: u8 = 0;
const SIGNATURE_ELEMENT_EXPR: u8 = 1;
const SIGNATURE_ELEMENT_TYPED_EXPR: u8 = 2;

/// 部分索引の述語の長さの欄で、計算の版が [`ExprArith::Typed`] であることを表す最上位ビット。
const SIGNATURE_TYPED_PREDICATE_FLAG: u32 = 1 << 31;

/// 部分索引の述語の長さの欄。[`ExprArith::Float`] は長さだけで、計算の版の導入前と同じ値になる。
/// 長さ（保存時の上限は `catalog::MAX_INDEX_EXPRESSION_SQL_LEN`）が最上位ビットへ届く場合は、版の印と
/// 区別できないため拒否する。
fn predicate_len_field(len: usize, arith: ExprArith) -> Result<u32, TenantWriteError> {
    let len = u32::try_from(len)
        .ok()
        .filter(|len| len & SIGNATURE_TYPED_PREDICATE_FLAG == 0)
        .ok_or_else(|| internal("index predicate is too long"))?;
    Ok(match arith {
        ExprArith::Float => len,
        ExprArith::Typed => len | SIGNATURE_TYPED_PREDICATE_FLAG,
    })
}

/// COMMIT 時に検査すべき遅延 `FOREIGN KEY` の範囲（TABLE-17・TASK-205、
/// Issue #1077）。autocommit（1 文＝1 トランザクション）は常に `All`——遅延指定
/// （`DEFERRABLE`／`INITIALLY DEFERRED`）でも「検査しない」ことにはならず、
/// 文単位で必ず検査する。明示トランザクション（SQL-31・TASK-221）中の
/// `tenant::WriteTarget::InTxn` 経路（`WriteTarget::fk_check_mode()` が導出する。
/// Issue #1179 で全書き込み経路〔INSERT・UPSERT・UPDATE・DELETE・TRUNCATE〕が
/// `WriteTarget` を受け取る形になった）だけが `ImmediateOnly` を渡し、
/// `INITIALLY DEFERRED` の FK を文単位検査から除外して COMMIT 時
/// （[`enforce_deferred_foreign_keys_in_txn`]）へ先送りする。`fail-closed`:
/// 先送りした FK は `sql::transaction::SessionTransaction::commit` が
/// 必ず検査してから commit する契約（省き忘れは fail-open のバグ）。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum FkCheckMode {
    All,
    ImmediateOnly,
    /// 行ごとの検査では FK を検査しない（BEFORE ROW トリガ経路が、同じ文の後の行を参照する行を
    /// 誤って拒否しないよう、全行を書いた後に [`enforce_foreign_keys_for_rows_in_txn`] で 1 回検査する。
    /// Issue #1723）。
    Skip,
}

impl FkCheckMode {
    /// `fk`（子表の内部キー `child_table`）をこのモードの下で文単位検査の対象に含めるか。
    /// `ImmediateOnly` の判定は宣言ではなく、`SET CONSTRAINTS` を反映した実効モード
    /// （[`fk_is_deferred_now`]）で行う。
    fn includes(
        self,
        write_txn: &redb::WriteTransaction,
        child_table: &str,
        fk: &ForeignKeyDef,
    ) -> bool {
        match self {
            FkCheckMode::All => true,
            FkCheckMode::ImmediateOnly => !fk_is_deferred_now(write_txn, child_table, fk),
            FkCheckMode::Skip => false,
        }
    }

    /// 親側（参照先の変更）の検査に `fk` を含めるか。`ev` の側が `RESTRICT` の FK は、
    /// 遅延属性・`SET CONSTRAINTS` に関わらず常に含める。`Skip` は親側では使われないが、
    /// 万一到達しても検査を外さない（fail-closed）ため含める。
    fn includes_parent_side(
        self,
        write_txn: &redb::WriteTransaction,
        child_table: &str,
        fk: &ForeignKeyDef,
        ev: ParentEvent,
    ) -> bool {
        match self {
            FkCheckMode::All => true,
            FkCheckMode::ImmediateOnly => {
                fk.restricts(ev) || !fk_is_deferred_now(write_txn, child_table, fk)
            }
            FkCheckMode::Skip => true,
        }
    }
}

/// 明示トランザクションの `SET CONSTRAINTS`（TABLE-17・TABLE-21、Issue #4242）が積んだ検査時点の指定。
/// 権威は `sql::transaction::ActiveTxn` の 1 件で、書き込みトランザクションの frame
/// （`storage::commit_log`）へは文単位検査の参照用の写しを置く（写しが無い・古い場合も
/// 宣言どおりか COMMIT の検査で拾う側へ倒れる）。個別指定の鍵は `(子表の内部キー, FK 名)`。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ConstraintModes {
    /// `ALL` の指定（`Some(true)` は DEFERRED、`Some(false)` は IMMEDIATE）。`None` は宣言どおり。
    all: Option<bool>,
    /// 個別指定（`ALL` より優先する。`true` は DEFERRED）。
    overrides: std::collections::BTreeMap<(String, String), bool>,
    /// この Tx で DEFERRED の指定が 1 度でも成功したか。単調（`ROLLBACK TO` でも下ろさない）で、
    /// COMMIT の検査対象を広げる（[`DeferredScope::AllDeferrable`]）。
    deferred_ever: bool,
}

/// `SET CONSTRAINTS` の対象。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ConstraintTarget {
    All,
    /// 解決済みの DEFERRABLE な FK の `(子表の内部キー, FK 名)`。
    Fks(std::collections::BTreeSet<(String, String)>),
}

impl ConstraintModes {
    /// `fk`（子表 `child_table`）がいま遅延中か。`NOT DEFERRABLE` は常に即時。
    pub(crate) fn effective_deferred(&self, child_table: &str, fk: &ForeignKeyDef) -> bool {
        if matches!(fk.deferrability(), ForeignKeyDeferrability::NotDeferrable) {
            return false;
        }
        if let Some(d) = self
            .overrides
            .get(&(child_table.to_string(), fk.name().to_string()))
        {
            return *d;
        }
        self.all.unwrap_or_else(|| fk.is_initially_deferred())
    }

    /// 指定を適用した写しを返す（元は変えない）。`ALL` は個別指定をすべて消す。
    pub(crate) fn with_applied(&self, target: &ConstraintTarget, deferred: bool) -> Self {
        let mut next = self.clone();
        match target {
            ConstraintTarget::All => {
                next.all = Some(deferred);
                next.overrides.clear();
            }
            ConstraintTarget::Fks(keys) => {
                for key in keys {
                    next.overrides.insert(key.clone(), deferred);
                }
            }
        }
        next.deferred_ever |= deferred;
        next
    }

    /// 表の改名で子表の内部キーが変わるとき、個別指定の鍵を新しいキーへ移す（移さないと宣言どおりへ戻る）。
    pub(crate) fn rename_child_key(&mut self, old_key: &str, new_key: &str) {
        let moved: Vec<((String, String), bool)> = self
            .overrides
            .iter()
            .filter(|((t, _), _)| t == old_key)
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        for ((t, fk), v) in moved {
            self.overrides.remove(&(t, fk.clone()));
            self.overrides.insert((new_key.to_string(), fk), v);
        }
    }

    pub(crate) fn deferred_ever(&self) -> bool {
        self.deferred_ever
    }

    /// `ROLLBACK TO` 用: `saved` の指定へ戻す。`deferred_ever` は単調なので下ろさない。
    pub(crate) fn restore_from(&mut self, saved: &Self) {
        self.all = saved.all;
        self.overrides = saved.overrides.clone();
    }

    /// `ROLLBACK TO` が戻す部分（`deferred_ever` を除いた写し）。
    pub(crate) fn savepoint_copy(&self) -> Self {
        Self {
            all: self.all,
            overrides: self.overrides.clone(),
            deferred_ever: false,
        }
    }
}

/// 文単位検査の時点での `fk` の実効モード（遅延中なら真）。書き込みトランザクションに写しが無ければ宣言どおり。
fn fk_is_deferred_now(
    write_txn: &redb::WriteTransaction,
    child_table: &str,
    fk: &ForeignKeyDef,
) -> bool {
    crate::storage::commit_log::with_constraint_modes(write_txn, |m| {
        m.effective_deferred(child_table, fk)
    })
    .unwrap_or_else(|| fk.is_initially_deferred())
}

/// [`enforce_deferred_foreign_keys_in_txn`] が検査する FK の範囲。
pub(crate) enum DeferredScope<'a> {
    /// 宣言が `INITIALLY DEFERRED` の FK（`SET CONSTRAINTS DEFERRED` の無い Tx の COMMIT）。
    Declared,
    /// `NOT DEFERRABLE` 以外のすべて（DEFERRED を 1 度でも受理した Tx の COMMIT。鍵のずれによる素通りを防ぐ）。
    AllDeferrable,
    /// 指定を適用した後に即時となる DEFERRABLE な FK（`SET CONSTRAINTS ... IMMEDIATE` の切り替え時）。
    NowImmediate(&'a ConstraintModes),
}

impl DeferredScope<'_> {
    fn includes(&self, child_table: &str, fk: &ForeignKeyDef) -> bool {
        match self {
            DeferredScope::Declared => fk.is_initially_deferred(),
            DeferredScope::AllDeferrable => {
                !matches!(fk.deferrability(), ForeignKeyDeferrability::NotDeferrable)
            }
            DeferredScope::NowImmediate(m) => {
                !matches!(fk.deferrability(), ForeignKeyDeferrability::NotDeferrable)
                    && !m.effective_deferred(child_table, fk)
            }
        }
    }
}

/// 検査点を呼ぶ書き込みの種別（RLS-13・Issue #2277）。利用者定義ポリシーの `WITH CHECK` をどの規則で
/// 評価するかを呼び出し元が**明示**する（thread-local にしない。指定の付け忘れがコンパイルエラーに
/// なり、「検査なし」＝fail-open の経路を作らない）。
#[derive(Debug, Clone, Copy)]
pub(crate) enum RowPolicyWrite<'a> {
    /// 新しい行を挿入した（`INSERT`・`COPY FROM`・ファイル形 INSERT・BEFORE トリガ適用後の行）。
    Insert,
    /// 既存行を更新した（`UPDATE`・分割実行 DML・BEFORE トリガ適用後の行）。
    Update,
    /// UPSERT。`updated_ids` は `DO UPDATE` で更新した行（更新側の規則）、残りは挿入側の規則で評価する。
    Upsert { updated_ids: &'a [RowId] },
    /// ユーザーが直接書いた行ではない内部書き込み（`FOREIGN KEY` の参照アクションの連鎖等）。
    /// 利用者定義ポリシーを適用しない（暫定。設計記録参照）。
    Internal,
}

/// `tenant.rs` の各書き込み関数が書き込み後・commit 前に呼ぶ唯一の入口
/// （TABLE-16・TASK-204）。永続キー索引（`key_index.rs`、Issue #1071）の同期 →
/// `CHECK` 制約（Issue #906）→ 式索引の式評価（INDEX-10、Issue #1649。
/// [`enforce_index_expressions_in_txn`]）→ 一意性制約（主キー・UNIQUE）→ `FOREIGN KEY` の
/// 参照元側（TABLE-17・TASK-205、Issue #907。書いた行が参照する値の組が
/// 参照先に存在するか）の順に検査する。`written_ids` の契約は
/// [`enforce_unique_keys_in_txn`] と同じ。いずれの制約も宣言しないテーブルは
/// 即座に成功する。`fk_mode` は `INITIALLY DEFERRED` の FK を文単位検査から
/// 除外するかどうか（[`FkCheckMode`] 参照。`CHECK`・一意性制約・索引同期には
/// 遅延の概念がなく常時実行する）。
///
/// 戻り値の [`crate::key_index::KeyIndexDelta`] は、この書き込みで登録済みの
/// 索引から失われたキー値を持つ（`UPDATE`／UPSERT の `DO UPDATE` が主キー・
/// UNIQUE 制約の構成列を書き換えた場合の旧値）。呼び出し元がこのテーブルを
/// 参照先とする `FOREIGN KEY` の参照先側検査
/// （[`enforce_referencing_rows_in_txn`] の
/// [`ReferencedRowsChange::ColumnsUpdated`]／[`ReferencedRowsChange::AllColumnsReplaced`]）
/// を同一文で行う場合は、この戻り値をそのまま渡す契約とする——同じ id を
/// 二重に同期すると、直前の同期結果と現在値が一致してしまい変化を検出できなく
/// なるため（`key_index.rs` モジュールドキュメント参照）。
pub(crate) fn enforce_row_constraints_in_txn(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    schema: &TableSchema,
    tenant_id: &str,
    written_ids: &[RowId],
    fk_mode: FkCheckMode,
    policy: RowPolicyWrite<'_>,
) -> Result<crate::key_index::KeyIndexDelta, TenantWriteError> {
    enforce_row_constraints_impl(
        write_txn,
        table_name,
        schema,
        tenant_id,
        written_ids,
        fk_mode,
        policy,
    )
}

/// `FOREIGN KEY` の参照元側だけを検査する文単位の入口（Issue #1723。BEFORE ROW トリガ経路が、
/// [`FkCheckMode::Skip`] で行ごとの検査を省いた FK を全行を書いた後に 1 回検査するために使う）。
/// 検査内容・順序は [`enforce_row_constraints_in_txn`] 末尾の FK 段と同一。
pub(crate) fn enforce_foreign_keys_for_rows_in_txn(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    schema: &TableSchema,
    tenant_id: &str,
    written_ids: &[RowId],
    fk_mode: FkCheckMode,
) -> Result<(), TenantWriteError> {
    enforce_foreign_keys_in_txn(
        write_txn,
        table_name,
        schema,
        tenant_id,
        written_ids,
        fk_mode,
    )
}

/// [`enforce_row_constraints_in_txn`] の本体。`view_checks` が偽のときはビューの
/// `WITH CHECK OPTION`（TABLE-43 (2)・Issue #1673）の段を飛ばす。`FOREIGN KEY` の参照アクションが
/// 連鎖して書いた子表の検査（[`propagate_referential_actions`] からの呼び出し）は、ユーザーが
/// ビュー越しに書いた行ではないため偽にする（ビューの検査対象は文が直接書いた基表の行だけ）。
fn enforce_row_constraints_impl(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    schema: &TableSchema,
    tenant_id: &str,
    written_ids: &[RowId],
    fk_mode: FkCheckMode,
    policy: RowPolicyWrite<'_>,
) -> Result<crate::key_index::KeyIndexDelta, TenantWriteError> {
    // 生成列（TABLE-50・Issue #3327・#3328・#3329）を持つ表への書き込みは、計算点が結線された区間
    // （`sql::generated_column::GeneratedComputeScope`）の外では、固定文言の `0A000` で拒否する（黙って
    // NULL を書かない fail-closed）。FK の参照アクションの連鎖（`RowPolicyWrite::Internal`）は、書き換えた
    // 子行の生成列を `apply_referential_action` が再計算してから書くため結線の判定を要さず、照合段だけを通す
    // （計算漏れは `XX000` で止まる）。追加の拒否にしか働かないため RLS の `WITH CHECK` より前に置いても
    // 境界は緩まない。公開ラッパーと連鎖（`propagate_referential_actions`）の双方がこの関数を通る。
    // `written_ids` が空でも止める（行の無い書き込み文でも一貫した拒否にする）。
    // 結線済みなら、書いた行の生成列が式の再計算結果と一致することを確かめる（多層防御。不一致は `XX000`）。
    if schema.columns.iter().any(|c| c.generated.is_some()) {
        if !matches!(policy, RowPolicyWrite::Internal)
            && !crate::sql::generated_column::write_wired(table_name)
        {
            return Err(TenantWriteError::GeneratedColumnWriteUnsupported);
        }
        verify_generated_columns_in_txn(write_txn, table_name, schema, tenant_id, written_ids)?;
    }
    // ビューの `WITH CHECK OPTION` は、ユーザーが直接書いた行にだけ掛ける（内部の連鎖書き込みには掛けない）。
    let view_checks = !matches!(policy, RowPolicyWrite::Internal);
    // 利用者定義ポリシーの `WITH CHECK`（RLS-13・Issue #2277）。PostgreSQL の RLS の WCO は
    // 制約・索引挿入より前に評価されるため、CHECK・UNIQUE・ビューの WCO より先に置く。
    enforce_row_policies_in_txn(
        write_txn,
        table_name,
        schema,
        tenant_id,
        written_ids,
        policy,
    )?;
    let delta =
        crate::key_index::sync_rows_in_txn(write_txn, table_name, schema, tenant_id, written_ids)?;
    enforce_check_constraints_in_txn(write_txn, table_name, schema, tenant_id, written_ids)?;
    // 式索引の宣言の読み込みとコンパイルは 1 文につき 1 回だけ行い、式の評価段と一意検査段で
    // 共有する（式索引の無い表のコストは「索引カタログの 1 回走査」のまま。Issue #1651 D4）。
    if !written_ids.is_empty() {
        let decls = crate::catalog::table_expression_decls_in_txn(write_txn, table_name)?;
        let compiled = crate::sql::expression_key_index::CompiledIndexExpressions::compile(
            schema,
            &decls.keys,
        )?;
        enforce_index_expressions_in_txn(
            write_txn,
            table_name,
            schema,
            tenant_id,
            written_ids,
            compiled.as_ref(),
        )?;
        // 部分索引（INDEX-11、Issue #1654）。述語 TRUE の行だけ式要素を評価する。検査順は
        // 索引同期 → CHECK → 式評価 → 部分索引 → UNIQUE → FK。
        let partials =
            crate::sql::index_predicate::CompiledPartialIndexes::compile(schema, &decls.partials)?;
        enforce_partial_indexes_in_txn(
            write_txn,
            table_name,
            schema,
            tenant_id,
            written_ids,
            partials.as_ref(),
        )?;
        enforce_unique_keys_with_decls(
            write_txn,
            table_name,
            schema,
            tenant_id,
            written_ids,
            &decls,
            compiled.as_ref(),
        )?;
        // GIN 相当索引（INDEX-8、Issue #2207・`docs/design/gin-jsonb-index.md` D8）の維持。
        // 書き込んだ行のエントリを同一 write txn でポスティングへ反映する（欠落不可の不変条件を保つ
        // 唯一のチョークポイント）。上限超過は `54000` で、呼び出し元は commit しない。
        crate::gin_index::maintain_rows_in_txn(
            write_txn,
            table_name,
            schema,
            tenant_id,
            written_ids,
            &decls.gins,
            &crate::gin_index::GinLimits::default(),
        )?;
        // ビューの `WITH CHECK OPTION`（TABLE-43 (2)・Issue #1673）。一意索引の後・FK の前
        // （PostgreSQL の検査順に合わせる）。
        if view_checks {
            enforce_view_check_option_in_txn(
                write_txn,
                table_name,
                schema,
                tenant_id,
                written_ids,
            )?;
        }
    }
    enforce_foreign_keys_in_txn(
        write_txn,
        table_name,
        schema,
        tenant_id,
        written_ids,
        fk_mode,
    )?;
    Ok(delta)
}

/// 利用者定義ポリシー（RLS-13・Issue #2277）の `WITH CHECK` 段。書いた行（`written_ids`。UPSERT の
/// `DO NOTHING` で衝突した行は含まれない）を同一 write txn で読み戻し、書き込みの種別に応じた合成
/// （[`crate::sql::policy_eval`]）で評価する。違反は [`TenantWriteError::RowSecurityPolicyViolation`]
/// （`42501`）で、呼び出し元は commit しない（文全体が失敗し何も残らない）。RLS が無効な表・
/// [`RowPolicyWrite::Internal`]・`written_ids` が空のときは何もしない。物理キーはサーバー側導出の
/// `tenant_id` で名前空間化済みで、自テナントの行・ポリシーだけを読む。読み戻せない id は対象外
/// （[`enforce_check_constraints_in_txn`] と同じ）。
fn enforce_row_policies_in_txn(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    schema: &TableSchema,
    tenant_id: &str,
    written_ids: &[RowId],
    policy: RowPolicyWrite<'_>,
) -> Result<(), TenantWriteError> {
    use crate::sql::policy_eval::{compile_in_txn, PolicyCheckKind};
    if written_ids.is_empty() {
        return Ok(());
    }
    let (insert_kind, update_kind) = match policy {
        RowPolicyWrite::Internal => return Ok(()),
        RowPolicyWrite::Insert => (Some(PolicyCheckKind::InsertCheck), None),
        RowPolicyWrite::Update => (None, Some(PolicyCheckKind::UpdateCheck)),
        RowPolicyWrite::Upsert { .. } => (
            Some(PolicyCheckKind::InsertCheck),
            Some(PolicyCheckKind::UpdateCheck),
        ),
    };
    let insert_checks = match insert_kind {
        Some(kind) => compile_in_txn(write_txn, tenant_id, table_name, schema, kind)?,
        None => None,
    };
    let update_checks = match update_kind {
        Some(kind) => compile_in_txn(write_txn, tenant_id, table_name, schema, kind)?,
        None => None,
    };
    if insert_checks.is_none() && update_checks.is_none() {
        return Ok(());
    }
    let updated: HashSet<RowId> = match policy {
        RowPolicyWrite::Upsert { updated_ids } => updated_ids.iter().copied().collect(),
        RowPolicyWrite::Update => written_ids.iter().copied().collect(),
        RowPolicyWrite::Insert | RowPolicyWrite::Internal => HashSet::new(),
    };
    let row_table_name = crate::catalog::user_rows_table_name(table_name);
    let row_table = write_txn
        .open_table_logged(crate::catalog::user_rows_table_def(&row_table_name))
        .map_err(crate::catalog::map_row_table_error)?;
    let mut embedding: Vec<f32> = Vec::new();
    for &id in written_ids {
        let checks = if updated.contains(&id) {
            update_checks.as_ref()
        } else {
            insert_checks.as_ref()
        };
        let Some(checks) = checks else {
            continue;
        };
        let Some(guard) = row_table
            .get(row_key(tenant_id, id))
            .map_err(crate::catalog::CatalogError::from)?
        else {
            continue;
        };
        let buf = guard.value();
        let (_dim, metadata) =
            crate::storage::decode_row_embedding_and_metadata_into(buf, &mut embedding)?;
        checks.enforce(schema, id.legacy_id(), &embedding, metadata)?;
    }
    Ok(())
}

/// ビューの `WITH CHECK OPTION`（TABLE-43 (2)・Issue #1673）の検査。書き込み区間のスコープ
/// （`sql::view_write_scope`）が持つ検査対象の述語を、書いた行（`written_ids`。UPSERT の DO NOTHING で
/// 衝突した行は含まれない）を同一 write txn で読み戻して評価する。スコープが無い・書き込み先の表が
/// スコープの基表と異なる・検査対象が無いときは何もしない。述語が TRUE でない行（NULL を含む）は
/// [`TenantWriteError::WithCheckOptionViolation`]、評価エラーは SQLSTATE を保って透過する。物理キーは
/// サーバー側導出の `tenant_id` で名前空間化済みで、自テナントの行だけを読む（RLS-9・TABLE-12）。
/// 読み戻せない id は対象外（[`enforce_check_constraints_in_txn`] と同じ）。
fn enforce_view_check_option_in_txn(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    schema: &TableSchema,
    tenant_id: &str,
    written_ids: &[RowId],
) -> Result<(), TenantWriteError> {
    if written_ids.is_empty() {
        return Ok(());
    }
    let Some(layers) = crate::sql::view_write_scope::current_view_checks(table_name) else {
        return Ok(());
    };
    let Some(compiled) = crate::sql::view_check::CompiledViewChecks::compile(schema, &layers)
        .map_err(TenantWriteError::CheckEvaluationFailed)?
    else {
        return Ok(());
    };
    let row_table_name = crate::catalog::user_rows_table_name(table_name);
    let row_table = write_txn
        .open_table_logged(crate::catalog::user_rows_table_def(&row_table_name))
        .map_err(crate::catalog::map_row_table_error)?;
    let mut embedding: Vec<f32> = Vec::new();
    for &id in written_ids {
        let Some(guard) = row_table
            .get(row_key(tenant_id, id))
            .map_err(crate::catalog::CatalogError::from)?
        else {
            continue;
        };
        let buf = guard.value();
        let (_dim, metadata) =
            crate::storage::decode_row_embedding_and_metadata_into(buf, &mut embedding)?;
        compiled.enforce(schema, id.legacy_id(), &embedding, metadata)?;
    }
    Ok(())
}

/// `CHECK` 制約（TABLE-16・TASK-204、Issue #906）の検査。`written_ids` の各行を
/// 同一 write トランザクション内で読み戻し（物理キーはサーバー側導出テナント
/// `tenant_id` で名前空間化済み。RLS-9・TABLE-12）、書き込まれた最終値
/// （UPSERT の `DO UPDATE`・`UPDATE` の SET 適用後の値を含む）に対して全 `CHECK`
/// を評価する。`CHECK` を宣言しないテーブルは即座に成功する。
///
/// 読み戻せない id（同一文内で後から削除された等）は検査対象外とする
/// （存在しない行は制約に違反し得ない。[`enforce_unique_keys_in_txn`] と同じ扱い）。
/// 違反時は [`TenantWriteError::CheckViolation`]（制約名のみ。行の値・id・
/// テナントは含まない）を返し、呼び出し元は `write_txn` を commit しない。
fn enforce_check_constraints_in_txn(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    schema: &TableSchema,
    tenant_id: &str,
    written_ids: &[RowId],
) -> Result<(), TenantWriteError> {
    if written_ids.is_empty() {
        return Ok(());
    }
    let Some(compiled) = crate::sql::check_constraint::CompiledChecks::compile(schema)? else {
        return Ok(());
    };
    let row_table_name = crate::catalog::user_rows_table_name(table_name);
    let row_table = write_txn
        .open_table_logged(crate::catalog::user_rows_table_def(&row_table_name))
        .map_err(crate::catalog::map_row_table_error)?;
    let mut embedding: Vec<f32> = Vec::new();
    for &id in written_ids {
        let Some(guard) = row_table
            .get(row_key(tenant_id, id))
            .map_err(crate::catalog::CatalogError::from)?
        else {
            continue;
        };
        let buf = guard.value();
        let (_dim, metadata) =
            crate::storage::decode_row_embedding_and_metadata_into(buf, &mut embedding)?;
        compiled.enforce(schema, id.legacy_id(), &embedding, metadata)?;
    }
    Ok(())
}

/// 生成列（TABLE-50・Issue #3328）の照合段。`written_ids` の各行を読み戻し、生成列の保存値が式の再計算結果と
/// 一致することを確かめる（計算点の結線漏れを commit 前に検出する多層防御。不一致は `XX000`）。読むのは
/// 書き込んだ自テナントの行だけで、他テナントの存在オラクルにならない。
fn verify_generated_columns_in_txn(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    schema: &TableSchema,
    tenant_id: &str,
    written_ids: &[RowId],
) -> Result<(), TenantWriteError> {
    if written_ids.is_empty() {
        return Ok(());
    }
    let Some(compiled) =
        crate::sql::generated_column::CompiledGeneratedColumns::compile_any(schema)?
    else {
        return Ok(());
    };
    let row_table_name = crate::catalog::user_rows_table_name(table_name);
    let row_table = write_txn
        .open_table_logged(crate::catalog::user_rows_table_def(&row_table_name))
        .map_err(crate::catalog::map_row_table_error)?;
    let mut embedding: Vec<f32> = Vec::new();
    for &id in written_ids {
        let Some(guard) = row_table
            .get(row_key(tenant_id, id))
            .map_err(crate::catalog::CatalogError::from)?
        else {
            continue;
        };
        let buf = guard.value();
        let (_dim, metadata) =
            crate::storage::decode_row_embedding_and_metadata_into(buf, &mut embedding)?;
        compiled.verify_row(id.legacy_id(), &embedding, metadata)?;
    }
    Ok(())
}

/// 式索引（INDEX-10、Issue #1649）の式を `written_ids` の各行で評価し、「式索引があるなら全行で
/// 式が評価でき索引化できる」不変条件を維持する検査。式キー索引はコミット済みの行から世代ごとに
/// 作り直す派生物のため、この不変条件こそが「INSERT／UPDATE の新キーが次回の再構築に必ず入る」
/// ことの保証になる。DELETE／TRUNCATE・UPDATE の旧値は再構築で自然に消える。
///
/// 評価エラーは [`TenantWriteError::IndexExpressionEvaluationFailed`]（内側の SQLSTATE を透過）、
/// 非有限値は `22003`、型不一致は `XX000`、保存式の漂流は `Catalog(CorruptSchema)` で拒否し、
/// 呼び出し元は `write_txn` を commit しない（副作用ゼロ）。`declarations_enabled`（起動時 opt-in）
/// には依存せず、カタログに宣言があれば常に発火する。物理キーはサーバー側導出の `tenant_id` で
/// 名前空間化済みで、書き込んだ自テナントの行だけを読むため他テナントの存在オラクルにならない
/// （RLS-9・TABLE-12）。読み戻せない id は [`enforce_check_constraints_in_txn`] と同じく対象外。
fn enforce_index_expressions_in_txn(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    schema: &TableSchema,
    tenant_id: &str,
    written_ids: &[RowId],
    compiled: Option<&crate::sql::expression_key_index::CompiledIndexExpressions>,
) -> Result<(), TenantWriteError> {
    if written_ids.is_empty() {
        return Ok(());
    }
    let Some(compiled) = compiled else {
        return Ok(());
    };
    let row_table_name = crate::catalog::user_rows_table_name(table_name);
    let row_table = write_txn
        .open_table_logged(crate::catalog::user_rows_table_def(&row_table_name))
        .map_err(crate::catalog::map_row_table_error)?;
    let mut embedding: Vec<f32> = Vec::new();
    for &id in written_ids {
        let Some(guard) = row_table
            .get(row_key(tenant_id, id))
            .map_err(crate::catalog::CatalogError::from)?
        else {
            continue;
        };
        let buf = guard.value();
        let (_dim, metadata) =
            crate::storage::decode_row_embedding_and_metadata_into(buf, &mut embedding)?;
        compiled.enforce(schema, id.legacy_id(), &embedding, metadata)?;
    }
    Ok(())
}

/// 部分索引（INDEX-11、Issue #1654）の述語を `written_ids` の各行で評価し、「部分索引があるなら全行で
/// 述語が評価でき、述語が TRUE の行では式要素も評価・索引化できる」不変条件を維持する検査。部分索引の
/// 派生キーはコミット済みの行からテーブル世代ごとに作り直すため、この不変条件が「INSERT／UPDATE の
/// 入場・退場が次回の再構築に必ず反映される」ことの保証になる。述語が NULL・FALSE の行は索引外で、
/// 式要素は評価しない（UPDATE で述語を外れる行を過剰に拒否しない）。
///
/// 評価エラーは [`TenantWriteError::IndexExpressionEvaluationFailed`]（内側の SQLSTATE を透過）、保存
/// テキストの漂流は `Catalog(CorruptSchema)` で拒否し、呼び出し元は `write_txn` を commit しない。
/// `declarations_enabled`（起動時 opt-in）には依存せず、カタログに宣言があれば常に発火する。物理キーは
/// サーバー側導出の `tenant_id` で名前空間化済みで、書き込んだ自テナントの行だけを読むため他テナントの
/// 存在オラクルにならない（RLS-9・TABLE-12）。読み戻せない id は対象外（[`enforce_check_constraints_in_txn`]
/// と同じ）。
fn enforce_partial_indexes_in_txn(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    schema: &TableSchema,
    tenant_id: &str,
    written_ids: &[RowId],
    compiled: Option<&crate::sql::index_predicate::CompiledPartialIndexes>,
) -> Result<(), TenantWriteError> {
    if written_ids.is_empty() {
        return Ok(());
    }
    let Some(compiled) = compiled else {
        return Ok(());
    };
    let row_table_name = crate::catalog::user_rows_table_name(table_name);
    let row_table = write_txn
        .open_table_logged(crate::catalog::user_rows_table_def(&row_table_name))
        .map_err(crate::catalog::map_row_table_error)?;
    let mut embedding: Vec<f32> = Vec::new();
    for &id in written_ids {
        let Some(guard) = row_table
            .get(row_key(tenant_id, id))
            .map_err(crate::catalog::CatalogError::from)?
        else {
            continue;
        };
        let buf = guard.value();
        let (_dim, metadata) =
            crate::storage::decode_row_embedding_and_metadata_into(buf, &mut embedding)?;
        compiled.enforce(schema, id.legacy_id(), &embedding, metadata)?;
    }
    Ok(())
}

/// `CREATE INDEX ... WHERE <述語>`（INDEX-11、Issue #1654）が索引宣言を保存する前に、対象テーブルの
/// **既存行全件**（全テナント・可視性を問わない）で述語が評価でき、述語 TRUE の行で式要素も索引化できる
/// ことを検証する。可視性で絞ると不可視行の失敗を見逃し、恒久的に書き込めなくなる索引が残る。DDL は
/// 運用者権限（`42501` ゲートの後）の共有カタログ操作で、[`validate_existing_rows_for_index_expressions`]
/// と同じ設計判断。評価エラーは透過し、それ以外（デコード失敗・ヘッダのテナント不整合・漂流）は
/// `Catalog(CorruptSchema)` へ揃える。呼び出し元は write トランザクションを commit せず破棄する。
pub(crate) fn validate_existing_rows_for_partial_indexes<T>(
    row_table: &T,
    schema: &TableSchema,
    compiled: &crate::sql::index_predicate::CompiledPartialIndexes,
) -> Result<(), TenantWriteError>
where
    T: ReadableTable<(&'static str, u64), &'static [u8]>,
{
    let mut embedding: Vec<f32> = Vec::new();
    for entry in row_table
        .iter()
        .map_err(|e| TenantWriteError::Catalog(CatalogError::from(e)))?
    {
        // Issue #3314: 既存行の走査中も文の期限・切断検出を確認する（commit 前の `Err`。副作用ゼロ）。
        crate::interrupt::check_reason()
            .map_err(|r| TenantWriteError::Catalog(CatalogError::Interrupted(r)))?;
        let (k, v) = entry.map_err(|e| TenantWriteError::Catalog(CatalogError::from(e)))?;
        let (key_tenant, id) = k.value();
        let buf = v.value();
        let (row_tenant, _visibility, _offset) = crate::storage::decode_row_header(buf)
            .map_err(|e| corrupt_check_scan(e.to_string()))?;
        crate::storage::verify_row_key_tenant(key_tenant, row_tenant)
            .map_err(|e| corrupt_check_scan(e.to_string()))?;
        let (_dim, metadata) =
            crate::storage::decode_row_embedding_and_metadata_into(buf, &mut embedding)
                .map_err(|e| corrupt_check_scan(e.to_string()))?;
        compiled
            .enforce(schema, id, &embedding, metadata)
            .map_err(|e| match e {
                TenantWriteError::IndexExpressionEvaluationFailed(_) => e,
                other => corrupt_check_scan(other.to_string()),
            })?;
    }
    Ok(())
}

/// `CREATE INDEX ... ((<式>))`（INDEX-10、Issue #1649）が索引宣言を保存する前に、対象テーブルの
/// **既存行全件**（全テナント・可視性を問わない）で `compiled` が評価でき索引化できることを検証する。
/// 可視性で絞ると不可視行の失敗を見逃し、恒久的に作れない式索引が残る。DDL は運用者権限
/// （`42501` ゲートの後）の共有カタログ操作で、[`validate_existing_rows_for_check`] と同じ設計判断。
///
/// 評価エラー（[`TenantWriteError::IndexExpressionEvaluationFailed`]）は透過し、それ以外
/// （デコード失敗・ヘッダのテナント不整合・漂流）は `Catalog(CorruptSchema)`（`XX000`）へ揃える。
/// 呼び出し元は write トランザクションを commit せず破棄するため、拒否は痕跡を残さない。
pub(crate) fn validate_existing_rows_for_index_expressions<T>(
    row_table: &T,
    schema: &TableSchema,
    compiled: &crate::sql::expression_key_index::CompiledIndexExpressions,
) -> Result<(), TenantWriteError>
where
    T: ReadableTable<(&'static str, u64), &'static [u8]>,
{
    let mut embedding: Vec<f32> = Vec::new();
    for entry in row_table
        .iter()
        .map_err(|e| TenantWriteError::Catalog(CatalogError::from(e)))?
    {
        // Issue #3314: 既存行の走査中も文の期限・切断検出を確認する（commit 前の `Err`。副作用ゼロ）。
        crate::interrupt::check_reason()
            .map_err(|r| TenantWriteError::Catalog(CatalogError::Interrupted(r)))?;
        let (k, v) = entry.map_err(|e| TenantWriteError::Catalog(CatalogError::from(e)))?;
        let (key_tenant, id) = k.value();
        let buf = v.value();
        let (row_tenant, _visibility, _offset) = crate::storage::decode_row_header(buf)
            .map_err(|e| corrupt_check_scan(e.to_string()))?;
        crate::storage::verify_row_key_tenant(key_tenant, row_tenant)
            .map_err(|e| corrupt_check_scan(e.to_string()))?;
        let (_dim, metadata) =
            crate::storage::decode_row_embedding_and_metadata_into(buf, &mut embedding)
                .map_err(|e| corrupt_check_scan(e.to_string()))?;
        compiled
            .enforce(schema, id, &embedding, metadata)
            .map_err(|e| match e {
                TenantWriteError::IndexExpressionEvaluationFailed(_) => e,
                other => corrupt_check_scan(other.to_string()),
            })?;
    }
    Ok(())
}

/// 一意性制約（主キー・UNIQUE）の検査点（[`enforce_row_constraints_in_txn`] から
/// 呼ばれる）。主キーも UNIQUE 制約も宣言しないテーブルは即座に成功する。
///
/// `written_ids` は今回の書き込みトランザクションで `user_rows/{table}` へ
/// 書き込んだ（または上書きした）行の `id` 集合。呼び出し元がこの txn の中で
/// 既に書き込み済みであることが前提で、本関数はそれらを同一 txn 内で読み戻す
/// （redb の write トランザクションは自身が書いた値を同一 txn 内で読める）。
///
/// 判定は永続一意索引（`user_uniq/{table}`）への点照会に委譲する
/// （[`unique_index::ensure_tenant_index`] でテナントの索引が最新であることを
/// 保証してから、[`unique_index::check_and_update`] で `written_ids` を索引へ
/// 反映しつつ衝突を検出する。設計・不変条件は [`unique_index`] モジュール
/// ドキュメント参照。Issue #1070）。衝突を検出した時点で
/// [`TenantWriteError::UniqueViolation`] を返し、呼び出し元は `write_txn` を
/// commit しない（索引への書き込みも同じ txn に含まれるため副作用は残らない）。
pub(crate) fn enforce_unique_keys_with_decls(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    schema: &TableSchema,
    tenant_id: &str,
    written_ids: &[RowId],
    decls: &crate::catalog::TableExpressionDecls,
    compiled: Option<&crate::sql::expression_key_index::CompiledIndexExpressions>,
) -> Result<(), TenantWriteError> {
    if written_ids.is_empty() {
        return Ok(());
    }
    // 主キー・UNIQUE 制約に加え、一意の式索引（INDEX-9・INDEX-10、Issue #1651）も同じ永続一意索引で
    // 強制する。どちらも無い表は即座に成功する（この判定を落とすと式一意索引が強制されない）。
    let plan = UniqueKeyPlan::build(schema, decls)?;
    if plan.is_empty() {
        return Ok(());
    }

    let row_table_name = crate::catalog::user_rows_table_name(table_name);
    let row_table = write_txn
        .open_table_logged(crate::catalog::user_rows_table_def(&row_table_name))
        .map_err(crate::catalog::map_row_table_error)?;
    let index_table_name = crate::catalog::user_uniq_table_name(table_name);
    let mut index_table = write_txn
        .open_table_logged(crate::catalog::user_uniq_table_def(&index_table_name))
        .map_err(|e| TenantWriteError::Catalog(CatalogError::from(e)))?;

    let written_id_set: HashSet<RowId> = written_ids.iter().copied().collect();
    unique_index::ensure_tenant_index(
        (write_txn, table_name),
        &row_table,
        &mut index_table,
        schema,
        &plan,
        compiled,
        tenant_id,
        &written_id_set,
    )?;
    unique_index::check_and_update(
        &row_table,
        &mut index_table,
        schema,
        &plan,
        compiled,
        tenant_id,
        &written_id_set,
    )
}

/// [`enforce_unique_keys_with_decls`] を、式索引の宣言を自分で読み込んで呼ぶ単体テスト用の入口
/// （検査点 [`enforce_row_constraints_in_txn`] は宣言を 1 回だけ読んで共有する）。
#[cfg(test)]
pub(crate) fn enforce_unique_keys_in_txn(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    schema: &TableSchema,
    tenant_id: &str,
    written_ids: &[RowId],
) -> Result<(), TenantWriteError> {
    let decls = crate::catalog::table_expression_decls_in_txn(write_txn, table_name)?;
    let compiled =
        crate::sql::expression_key_index::CompiledIndexExpressions::compile(schema, &decls.keys)?;
    enforce_unique_keys_with_decls(
        write_txn,
        table_name,
        schema,
        tenant_id,
        written_ids,
        &decls,
        compiled.as_ref(),
    )
}

/// 削除経路（`tenant.rs` の `delete_row_impl`・`delete_rows_where_unchecked`・
/// `replace_typed_rows_by_text_key`）が、行削除の直後・同一 write トランザクション
/// 内から呼ぶ永続一意索引の後片付け窓口（[`unique_index::forget_rows_in_txn`] の
/// 薄いラッパー。Issue #1070）。行ストアの可変ハンドルを保持したまま呼んでよい
/// （索引テーブルのみを開くため `TableAlreadyOpen` にならない）。後片付けは
/// 索引肥大化を防ぐ衛生措置であり、呼び出し漏れがあっても [`enforce_unique_keys_in_txn`]
/// の読み戻し判定（stale 検出）が正しさを保証する。
pub(crate) fn forget_unique_index_rows_in_txn(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    schema: &TableSchema,
    tenant_id: &str,
    ids: &[RowId],
) -> Result<(), TenantWriteError> {
    unique_index::forget_rows_in_txn(write_txn, table_name, schema, tenant_id, ids)
}

/// 削除経路（`tenant.rs` の `delete_row_impl`・`apply_predicate_delete_in_txn`・
/// `replace_typed_rows_by_text_key` と FK `ON DELETE CASCADE`）が、行削除の直後・同一 write txn 内から
/// 呼ぶ GIN 相当索引（INDEX-8、Issue #2207）のポスティング後片付け窓口
/// （[`crate::gin_index::forget_rows_in_txn`] の薄いラッパー）。索引カタログから宣言を読み、行ストアには
/// 触れない（行ストアの可変ハンドルを保持したまま呼べる）。後片付けは衛生措置で、呼び出し漏れは正しさに
/// 影響しない（stale は読み取り側の再検査で除かれる）。GIN 宣言の無い表では何もしない。
pub(crate) fn forget_gin_index_rows_in_txn(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    tenant_id: &str,
    ids: &[RowId],
) -> Result<(), TenantWriteError> {
    if ids.is_empty() {
        return Ok(());
    }
    let decls = crate::catalog::table_expression_decls_in_txn(write_txn, table_name)?;
    crate::gin_index::forget_rows_in_txn(write_txn, tenant_id, ids, &decls.gins)
}

/// TRUNCATE（`tenant.rs::truncate_tables_unchecked`）が行ストアの全削除後に呼ぶ、テナント範囲の GIN 相当索引
/// （INDEX-8、Issue #2207）クリア窓口（[`crate::gin_index::clear_tenant_in_txn`] の薄いラッパー）。
/// 他テナントの範囲には触れず、空の索引として完全な状態（マーカー有効）にする。
pub(crate) fn clear_gin_index_for_tenant_in_txn(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    schema: &TableSchema,
    tenant_id: &str,
) -> Result<(), TenantWriteError> {
    let decls = crate::catalog::table_expression_decls_in_txn(write_txn, table_name)?;
    crate::gin_index::clear_tenant_in_txn(write_txn, schema, tenant_id, &decls.gins)
}

/// `EngineCore::verify_gin_index_read_only`（GIN 相当索引の診断）の本体窓口。`decl` の索引を自テナントの範囲
/// だけ読み取り専用で検証する（書き込み・遅延バックフィルをしない。
/// [`crate::gin_index::audit_tenant_read_only`] の薄いラッパー）。物理テーブルが未作成ならマーカー無効・
/// 全エントリ欠落として返す。
pub(crate) fn verify_gin_index_read_only(
    read_txn: &redb::ReadTransaction,
    table_name: &str,
    schema: &TableSchema,
    tenant_id: &str,
    decl: &crate::catalog::DeclaredGinIndex,
) -> Result<crate::catalog::GinIndexAudit, TenantWriteError> {
    let row_table_name = crate::catalog::user_rows_table_name(table_name);
    let row_table = match read_txn.open_table(crate::catalog::user_rows_table_def(&row_table_name))
    {
        Ok(t) => t,
        // 行テーブル未作成は行 0 件として扱う（CREATE INDEX の構築と同じ扱い。物理 GIN テーブルも作られない）。
        Err(redb::TableError::TableDoesNotExist(_)) => {
            return Ok(crate::catalog::GinIndexAudit {
                marker_valid: false,
                missing: 0,
                stale: 0,
            })
        }
        Err(e) => return Err(crate::catalog::map_row_table_error(e).into()),
    };
    let gin_table_name = crate::catalog::user_gin_table_name(&decl.index_name);
    let limits = crate::gin_index::GinLimits::default();
    match read_txn.open_table(crate::catalog::user_gin_table_def(&gin_table_name)) {
        Ok(index_table) => crate::gin_index::audit_tenant_read_only(
            &row_table,
            Some(&index_table),
            schema,
            tenant_id,
            decl,
            &limits,
        ),
        Err(redb::TableError::TableDoesNotExist(_)) => {
            crate::gin_index::audit_tenant_read_only::<_, redb::ReadOnlyTable<_, _>>(
                &row_table, None, schema, tenant_id, decl, &limits,
            )
        }
        Err(e) => Err(TenantWriteError::Catalog(CatalogError::from(e))),
    }
}

/// 列の改名（`catalog::Storage::alter_table_rename_column_in_txn`）が、永続一意索引のマーカーを付け替える
/// ために、改名の前後で 1 回ずつ取る一意キーの宣言の写し。
pub(crate) struct UniqueIndexSnapshot {
    column_types: Vec<crate::catalog::ColumnType>,
    plan: UniqueKeyPlan,
    compiled: Option<crate::sql::expression_key_index::CompiledIndexExpressions>,
    signature: Vec<u8>,
}

impl UniqueIndexSnapshot {
    /// `schema` と索引カタログの今の内容から、書き込みの検査と同じ関数で宣言と署名を組み立てる。
    /// - 戻り値: 宣言を束縛できなければ `None`（付け替えられない。索引の失効へ倒す）
    /// - エラー: 索引カタログを読めない・中断
    pub(crate) fn capture(
        write_txn: &redb::WriteTransaction,
        table_name: &str,
        schema: &TableSchema,
    ) -> Result<Option<Self>, CatalogError> {
        let decls = crate::catalog::table_expression_decls_with(write_txn, table_name, true)?;
        Ok(Self::from_decls(schema, &decls).ok())
    }

    /// [`Self::capture`] の束縛の部分（索引カタログを読まない）。
    pub(crate) fn from_decls(
        schema: &TableSchema,
        decls: &crate::catalog::TableExpressionDecls,
    ) -> Result<Self, TenantWriteError> {
        let plan = UniqueKeyPlan::build(schema, decls)?;
        let compiled = crate::sql::expression_key_index::CompiledIndexExpressions::compile(
            schema,
            &decls.keys,
        )?;
        let signature = unique_index::signature_for_read(schema, &plan, compiled.as_ref())?;
        Ok(Self {
            column_types: schema.columns.iter().map(|c| c.ty.clone()).collect(),
            plan,
            compiled,
            signature,
        })
    }

    /// `other` の宣言が、同じ行ストアのどの行からも同じ序数・同じキーを作るか。
    pub(crate) fn same_keys(&self, other: &Self) -> bool {
        self.column_types == other.column_types
            && self.plan.same_keys(&other.plan)
            && same_compiled_keys(self.compiled.as_ref(), other.compiled.as_ref())
    }
}

/// 列の改名で、永続一意索引を作り直さずに使い続けられるようにする（全テナント分。Issue #4661）。
/// - `before`: 改名の前（索引カタログを書き換える前）に取った写し
/// - 前提: 改名後の宣言は、`schema` と索引カタログへ反映済み。行ストアは改名で変わらない
/// - 前後で同じキーになると確かめられたときだけマーカーを付け替え、確かめられなければ索引を表ごと消す
///   （次の書き込みで作り直す。古い索引を新しい宣言のものと誤認しない fail-closed）
pub(crate) fn carry_unique_index_over_rename(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    before: Option<&UniqueIndexSnapshot>,
    schema: &TableSchema,
) -> Result<(), CatalogError> {
    let index_table_name = crate::catalog::user_uniq_table_name(table_name);
    let after = UniqueIndexSnapshot::capture(write_txn, table_name, schema)?;
    match (before, &after) {
        (Some(before), Some(after)) if before.same_keys(after) => {
            unique_index::reassign_markers_in_txn(
                write_txn,
                &index_table_name,
                &before.signature,
                &after.signature,
            )
        }
        _ => {
            write_txn
                .delete_table_logged(crate::catalog::user_uniq_table_def(&index_table_name))?;
            Ok(())
        }
    }
}

/// 宣言 PRIMARY KEY の永続一意索引を**読み取り側**から参照する窓口（Issue #2198。`sql::pk_point` の
/// テナントごとの候補探査が使う）。書き込み側の判定（自テナントのパーティションだけを見る。
/// [`unique_index`] モジュールドキュメント「テナント境界」）は変えず、読み取り側は候補を絞るためだけに
/// 索引パーティションを読み取り専用で参照する（候補は必ず `with_visible_row` で可視性・TABLE-12 整合・
/// `WHERE` を再評価される）。主キーは常に序数 0（[`key_specs`]）。
pub(crate) struct PkIndexProbe {
    signature: Vec<u8>,
}

impl PkIndexProbe {
    /// `schema` の現在の宣言（主キー・UNIQUE 制約・式／部分 UNIQUE 索引）から、書き込み側と同じ
    /// マーカーのシグネチャを組み立てる。宣言の読み取りや式の再束縛に失敗した場合（カタログ破損）は
    /// 呼び出し側が fail-closed に拒否する。
    pub(crate) fn for_read<R: crate::storage::read_source::ReadSource>(
        source: &R,
        table_name: &str,
        schema: &TableSchema,
    ) -> Result<Self, TenantWriteError> {
        let decls = crate::catalog::table_expression_decls_in_source(source, table_name)?;
        let plan = UniqueKeyPlan::build(schema, &decls)?;
        let compiled = crate::sql::expression_key_index::CompiledIndexExpressions::compile(
            schema,
            &decls.keys,
        )?;
        let signature = unique_index::signature_for_read(schema, &plan, compiled.as_ref())?;
        Ok(Self { signature })
    }

    /// テナント `tenant_id` の索引が現在の宣言で構築済みか（読み取り専用。不在・不一致は `false`）。
    pub(crate) fn marker_valid<I>(
        &self,
        index_table: &I,
        tenant_id: &str,
    ) -> Result<bool, TenantWriteError>
    where
        I: ReadableTable<(&'static str, &'static [u8]), &'static [u8]>,
    {
        unique_index::marker_valid_read_only(index_table, tenant_id, &self.signature)
    }

    /// 主キーの正準キーから行 locator を点照会する（stale な値も返りうる。呼び出し側が行を読み戻して
    /// 述語を再評価する）。
    pub(crate) fn lookup_primary_key<I>(
        &self,
        index_table: &I,
        tenant_id: &str,
        canonical_key: &[u8],
    ) -> Result<Option<RowId>, TenantWriteError>
    where
        I: ReadableTable<(&'static str, &'static [u8]), &'static [u8]>,
    {
        unique_index::lookup_forward_read_only(index_table, tenant_id, 0, canonical_key)
    }
}

/// クラッシュ耐性検証ツール（`examples/crash_tool_unique_index.rs`）専用の
/// 読み取り専用診断 API（[`EngineCore::verify_unique_index_read_only`] から
/// 呼ばれる。Issue #1070・PR #1123 レビュー対応）。テナントの永続一意索引が
/// 「完全に構築済み」という不変条件（[`unique_index`] モジュールドキュメント
/// 「正しさの不変条件」参照）を、[`enforce_unique_keys_in_txn`] と異なり
/// **一切書き込まず**に検証する（[`unique_index::verify_tenant_index_read_only`]
/// のドキュメント参照——書き込み経路の遅延バックフィルは索引欠落を静かに
/// 再構築してしまうため、クラッシュ後の索引欠落そのものを検出する用途には
/// 使えない）。マーカー不在・不一致、または生存行のいずれかが正引きエントリを
/// 欠く場合は `Err` を返す。主キーも UNIQUE 制約も宣言しないテーブルは即座に
/// 成功する。
///
/// [`EngineCore::verify_unique_index_read_only`]: crate::core::EngineCore::verify_unique_index_read_only
pub(crate) fn verify_unique_index_read_only(
    read_txn: &redb::ReadTransaction,
    table_name: &str,
    schema: &TableSchema,
    tenant_id: &str,
) -> Result<(), TenantWriteError> {
    let decls = crate::catalog::table_expression_decls_in_read_txn(read_txn, table_name)?;
    let plan = UniqueKeyPlan::build(schema, &decls)?;
    if plan.is_empty() {
        return Ok(());
    }
    let compiled =
        crate::sql::expression_key_index::CompiledIndexExpressions::compile(schema, &decls.keys)?;
    let row_table_name = crate::catalog::user_rows_table_name(table_name);
    let row_table = read_txn
        .open_table(crate::catalog::user_rows_table_def(&row_table_name))
        .map_err(crate::catalog::map_row_table_error)?;
    let index_table_name = crate::catalog::user_uniq_table_name(table_name);
    let index_table = read_txn
        .open_table(crate::catalog::user_uniq_table_def(&index_table_name))
        .map_err(|e| TenantWriteError::Catalog(CatalogError::from(e)))?;
    unique_index::verify_tenant_index_read_only(
        &row_table,
        &index_table,
        schema,
        &plan,
        compiled.as_ref(),
        tenant_id,
    )
}

/// TRUNCATE（`tenant.rs::truncate_tables_unchecked`）が、行ストアの `retain_in`
/// 後・`row_table` を drop した後の同一 write トランザクション内から呼ぶ、
/// テナント範囲の永続一意索引クリア窓口（[`unique_index::clear_tenant_in_txn`]
/// の薄いラッパー。Issue #1070）。他テナントの索引エントリには一切触れない。
pub(crate) fn clear_unique_index_for_tenant_in_txn(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    schema: &TableSchema,
    tenant_id: &str,
) -> Result<(), TenantWriteError> {
    unique_index::clear_tenant_in_txn(write_txn, table_name, schema, tenant_id)
}

/// `tenant::upsert_typed_rows_unchecked` の UNIQUE 対象 UPSERT（TABLE-16、
/// Issue #1074）が、書き込み**前**に 1 回だけ呼ぶ既存行スキャン。対象テナント
/// （`ctx.tenant_id()` 由来の物理キー範囲。[`enforce_unique_keys_in_txn`] と同じ
/// `(tenant_id, 0)..=(tenant_id, u64::MAX)` の閉区間）が所有する**全行**
/// （`Public`／`Private` を問わない。可視性フィルタ・二次索引・世代キャッシュの
/// いずれも経由しない生の走査。RLS-9・RLS-10 (c)）を走査し、`indices`
/// （UNIQUE 制約の構成列。解決した制約の宣言順）が示す一意キーの正準バイト列
/// から行 `id` への対応を返す。NULL を含む行はキーを持たない（NULLS DISTINCT。
/// [`key_bytes`] と同じ扱い）ため対象外。
///
/// キー構築は書き込み時の検査点 [`enforce_unique_keys_in_txn`] と同じ
/// [`decode_key_columns`]／[`key_bytes`] を再利用する（第 2 の正準化を作らない。
/// `unique_key_from_values`〔`Value` 行専用〕とバイト単位で一致する契約は
/// 両者が同じ [`push_canonical_component`] を経由することで保証される）。
///
/// 1 つのキーに一致する既存行が 2 件以上ある場合は一意性の不変条件が破れて
/// いる内部矛盾であり、黙って上書きせず [`TenantWriteError::Catalog`]
/// （`CatalogError::Invalid`）で fail-closed に拒否する。
pub(crate) fn scan_tenant_rows_by_unique_key<T>(
    row_table: &T,
    schema: &TableSchema,
    ctx: &crate::policy::PolicyContext,
    indices: &[usize],
) -> Result<UniqueKeyScan, TenantWriteError>
where
    T: ReadableTable<(&'static str, u64), &'static [u8]>,
{
    let spec = KeySpec {
        indices: indices.to_vec(),
        null_policy: NullPolicy::Skip,
    };
    let mut mask = vec![false; schema.columns.len()];
    for &idx in indices {
        if let Some(slot) = mask.get_mut(idx) {
            *slot = true;
        }
    }

    let tenant_id = ctx.tenant_id();
    let mut existing: HashMap<Vec<u8>, RowId> = HashMap::new();
    // キーを復元できなかった不可視行の id（[`recover_unique_keys_of_corrupt_rows`] が
    // 永続索引から補完する）。
    let mut corrupt_invisible: Vec<RowId> = Vec::new();
    let range_start = std::ops::Bound::Included(row_key(tenant_id, RowId::from_index_raw(0)));
    let range_end = std::ops::Bound::Included(row_key(tenant_id, RowId::from_index_raw(u64::MAX)));
    for entry in row_table
        .range::<(&str, u64)>((range_start, range_end))
        .map_err(crate::catalog::CatalogError::from)?
    {
        let (k, v) = entry.map_err(crate::catalog::CatalogError::from)?;
        let (key_tenant, id) = split_row_key(k.value());
        if key_tenant != tenant_id {
            // 閉区間により理論上到達しないが、defense-in-depth として維持する
            // （`enforce_unique_keys_in_txn` と同じ判断）。
            break;
        }
        let buf = v.value();
        // 不可視行（ヘッダ不整合を含む）の列データ破損は可視性判定に到達する前に
        // エラーとして応答へ現れてはならない（Issue #1254・RLS-10・RLS-11）。
        // キーを復元できない不可視行は衝突先候補から外す（後続の一意索引検査が
        // 従来どおり最終的な一意性を担保する）。可視行の破損は fail-closed で伝播する。
        // 正準化（`key_bytes`。破損 REAL の NaN 等で失敗しうる）まで含めて不可視行の
        // エラーを吸収する。デコード成功後の正準化失敗も同じ補完経路へ送る。
        let keyed = decode_key_columns(schema, &mask, buf)
            .and_then(|values| key_bytes(&spec, &values).map_err(internal));
        let key = match keyed {
            Ok(Some(key)) => key,
            Ok(None) => continue,
            Err(e) => {
                let row_visible = matches!(
                    crate::storage::decode_row_tenant_and_visibility(buf),
                    Ok((row_tenant, row_visibility))
                        if ctx.is_owner(row_tenant)
                            && ctx.is_visible(row_tenant, row_visibility)
                );
                if row_visible {
                    return Err(e);
                }
                // 件数上限は設けない: 件数に応じた応答差（上限超過時のエラー）は不可視行の
                // 破損状態を応答へ露出させる（RLS-10）。保持量は 1 行あたり 8 バイトで、
                // 同じ走査が `existing` に積む健全行のキー保持量を超えない。
                corrupt_invisible.push(id);
                continue;
            }
        };
        if let Some(existing_id) = existing.insert(key, id) {
            if existing_id != id {
                // 同一 UNIQUE キーを共有する既存行が 2 件以上見つかった場合は
                // 一意性の不変条件が破れている内部矛盾であり（呼び出し元の
                // incoming VALUES 同士の衝突ではない）、UniqueViolation
                // （呼び出し元の衝突用 wire code）を誤って返すと非衝突の
                // UPSERT まで巻き込んで失敗させてしまう。ドキュメント通り
                // `internal` で fail-closed に拒否する。
                return Err(internal(
                    "duplicate existing rows share a UNIQUE key: catalog invariant violated",
                ));
            }
        }
    }
    Ok((existing, corrupt_invisible))
}

/// 永続一意索引テーブル（`user_uniq/{table}`）の可変ハンドル型。
type UniqIndexTable<'txn> = CapturingTable<'txn, (&'static str, &'static [u8]), &'static [u8]>;

/// 対象省略の `ON CONFLICT DO NOTHING`（SQL-49、Issue #1736）の衝突判定器。
///
/// `tenant::upsert_typed_rows_impl`（`UpsertTarget::AnyUnique`）だけが使う。1 行ごとに
/// 「行キー `(tenant, id)`・PRIMARY KEY・UNIQUE 制約・UNIQUE 索引（式・部分を含む）の
/// どれかに違反するか」を、書き込み後の一意性検査（[`enforce_unique_keys_with_decls`]）と
/// **同じ鍵計算**（[`UniqueKeyPlan::row_keys`]）と同じ永続索引（`user_uniq/{table}`）で
/// 事前に判定する。鍵集合がずれると飛ばすべき行が `23505` として表に出るため、鍵計算を
/// 第 2 系統に分けない。判定母集合は自テナントの物理キー範囲だけ（RLS-9。他テナントの
/// 行・索引エントリには触れない）。衝突先の可視性は問わない（不可視行の破損状態も応答に
/// 出さない）。同じ文で先に挿入した行の鍵はメモリ上で追跡する（永続索引へは書き込み後検査が
/// 反映するため、文の途中では未反映）。
///
/// 保持する索引テーブルのハンドルは、[`enforce_row_constraints_in_txn`] を呼ぶ前に
/// drop すること（同じテーブルの二重 open は `TableAlreadyOpen`）。
pub(crate) struct AnyUniqueProbe<'txn> {
    plan: UniqueKeyPlan,
    compiled: Option<crate::sql::expression_key_index::CompiledIndexExpressions>,
    index_table: Option<UniqIndexTable<'txn>>,
    /// 序数ごとの、この文で挿入済みの行の正準キー。
    inserted_keys: Vec<HashSet<Vec<u8>>>,
}

impl<'txn> AnyUniqueProbe<'txn> {
    /// 判定器を作り、自テナントの永続一意索引を最新にする（未構築なら既存行から再構築）。
    /// 主キー・UNIQUE 制約・一意索引がどれも無い表では索引を開かない。
    /// - `authorize`: 提案行への `WITH CHECK` と `CHECK`。索引が未完成のときだけ、作り直しの前に呼ぶ（拒否する文に作り直しを
    ///   始めさせない。Issue #4661）
    pub(crate) fn prepare<R>(
        write_txn: &'txn redb::WriteTransaction,
        table_name: &str,
        schema: &TableSchema,
        tenant_id: &str,
        row_table: &R,
        authorize: impl FnOnce() -> Result<(), TenantWriteError>,
    ) -> Result<Self, TenantWriteError>
    where
        R: ReadableTable<(&'static str, u64), &'static [u8]>,
    {
        let decls = crate::catalog::table_expression_decls_in_txn(write_txn, table_name)?;
        let compiled = crate::sql::expression_key_index::CompiledIndexExpressions::compile(
            schema,
            &decls.keys,
        )?;
        let plan = UniqueKeyPlan::build(schema, &decls)?;
        let index_table = if plan.is_empty() {
            None
        } else {
            let index_table_name = crate::catalog::user_uniq_table_name(table_name);
            let mut index_table = write_txn
                .open_table_logged(crate::catalog::user_uniq_table_def(&index_table_name))
                .map_err(|e| TenantWriteError::Catalog(CatalogError::from(e)))?;
            if !unique_index::is_tenant_index_complete(
                &index_table,
                schema,
                &plan,
                compiled.as_ref(),
                tenant_id,
            )? {
                authorize()?;
            }
            unique_index::ensure_tenant_index(
                (write_txn, table_name),
                row_table,
                &mut index_table,
                schema,
                &plan,
                compiled.as_ref(),
                tenant_id,
                &HashSet::new(),
            )?;
            Some(index_table)
        };
        let inserted_keys = (0..plan.ordinal_count()).map(|_| HashSet::new()).collect();
        Ok(Self {
            plan,
            compiled,
            index_table,
            inserted_keys,
        })
    }

    /// 物理バイト列 `buf`・行 id `id` の行がいずれかの一意性に違反するなら `true`（飛ばす行）。
    /// 違反しなければ、その行の鍵を「挿入済み」として記録して `false` を返す（呼び出し元は
    /// 続けて必ず挿入する）。違反の一部だけを見て残りを後段の `23505` に任せることはしない。
    pub(crate) fn conflicts_or_reserve<R>(
        &mut self,
        row_table: &R,
        schema: &TableSchema,
        ctx: &crate::policy::PolicyContext,
        id: u64,
        buf: &[u8],
    ) -> Result<bool, TenantWriteError>
    where
        R: ReadableTable<(&'static str, u64), &'static [u8]>,
    {
        let tenant_id = ctx.tenant_id();
        // 行キー（疑似 `id`）の所有。従来方式の表だけが利用者指定の `id` を持つ。
        if schema.has_pseudo_id()
            && row_table
                .get(row_key(tenant_id, RowId::from_legacy_id(id)))
                .map_err(crate::catalog::CatalogError::from)?
                .is_some()
        {
            return Ok(true);
        }
        let keys = self
            .plan
            .row_keys(schema, self.compiled.as_ref(), id, buf)?;
        for (ordinal, key) in keys.iter().enumerate() {
            let Some(key) = key else {
                continue;
            };
            if self
                .inserted_keys
                .get(ordinal)
                .is_some_and(|set| set.contains(key))
            {
                return Ok(true);
            }
            let Some(index_table) = self.index_table.as_ref() else {
                continue;
            };
            let ordinal_u16 = u16::try_from(ordinal)
                .map_err(|_| internal("unique key ordinal exceeds u16 range"))?;
            let Some(owner) =
                unique_index::lookup_forward_read_only(index_table, tenant_id, ordinal_u16, key)?
            else {
                continue;
            };
            // 索引は stale でありうる。所有者の行を読み戻して鍵を再計算し、一致したときだけ衝突。
            let Some(guard) = row_table
                .get(row_key(tenant_id, owner))
                .map_err(crate::catalog::CatalogError::from)?
            else {
                continue;
            };
            let owner_buf = guard.value();
            match self
                .plan
                .row_keys(schema, self.compiled.as_ref(), owner.legacy_id(), owner_buf)
            {
                Ok(owner_keys) => {
                    if owner_keys.get(ordinal).and_then(|k| k.as_deref()) == Some(key.as_slice()) {
                        return Ok(true);
                    }
                }
                Err(e) => {
                    // 可視行の破損は fail-closed で伝える。不可視行の破損は応答に出さず、
                    // 衝突として扱う（健全な不可視行との応答差を作らない。RLS-10）。
                    let visible = matches!(
                        crate::storage::decode_row_tenant_and_visibility(owner_buf),
                        Ok((row_tenant, row_visibility))
                            if ctx.is_owner(row_tenant)
                                && ctx.is_visible(row_tenant, row_visibility)
                    );
                    if visible {
                        return Err(e);
                    }
                    return Ok(true);
                }
            }
        }
        for (ordinal, key) in keys.into_iter().enumerate() {
            let Some(key) = key else {
                continue;
            };
            if let Some(set) = self.inserted_keys.get_mut(ordinal) {
                set.insert(key);
            }
        }
        Ok(false)
    }
}

/// [`scan_tenant_rows_by_unique_key`] の戻り値（対象キー → 既存行 id の対応表と、
/// キーを復元できなかった不可視行の id 一覧）。
pub(crate) type UniqueKeyScan = (HashMap<Vec<u8>, RowId>, Vec<RowId>);

/// 事前走査でキーを復元できなかった不可視行（`corrupt_ids`）の一意キーを永続
/// 索引の逆引きから補完し、`existing`（キー → 既存行 id）へ加える（Issue #1254・
/// RLS-10・RLS-11）。これを行わないと、同じキーの新規行の書き込み時に後続の
/// [`enforce_unique_keys_in_txn`] が所有行の破損を `XX000` として返し、健全な
/// 不可視行との衝突（`DO NOTHING` はスキップ）との応答差から破損状態が判別できて
/// しまう。補完後は破損行も健全な不可視行と同じ「所有だが不可視」の衝突先として
/// 扱われる。索引を更新しない読み取り専用。
pub(crate) fn recover_unique_keys_of_corrupt_rows(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    schema: &TableSchema,
    tenant_id: &str,
    indices: &[usize],
    corrupt_ids: &[RowId],
    existing: &mut HashMap<Vec<u8>, RowId>,
) -> Result<(), TenantWriteError> {
    if corrupt_ids.is_empty() {
        return Ok(());
    }
    let decls = crate::catalog::table_expression_decls_in_txn(write_txn, table_name)?;
    let compiled =
        crate::sql::expression_key_index::CompiledIndexExpressions::compile(schema, &decls.keys)?;
    let plan = UniqueKeyPlan::build(schema, &decls)?;
    let mut recovered: HashSet<RowId> = HashSet::new();
    for (id, key) in unique_index::recover_forward_keys_for_rows(
        write_txn,
        table_name,
        schema,
        &plan,
        compiled.as_ref(),
        indices,
        tenant_id,
        corrupt_ids,
    )? {
        recovered.insert(id);
        // 健全行の走査で登録済みのキーと異なる行 id が補完された場合は、
        // `scan_tenant_rows_by_unique_key` と同じく一意性の不変条件違反（内部矛盾）
        // として fail-closed で拒否する（黙って無視しない）。
        if let Some(existing_id) = existing.insert(key, id) {
            if existing_id != id {
                return Err(internal(
                    "duplicate existing rows share a UNIQUE key: catalog invariant violated",
                ));
            }
        }
    }
    // 索引が未構築・逆引きが無いなどでキーを復元できない破損行が残る場合は、
    // 対象キーに依らず常に同じ `XX000` で拒否する（Issue #1254・RLS-10）。
    // 黙って新規挿入経路へ進むと、索引構築時の `XX000` の有無がキー値ごとに変わり、
    // 健全な不可視行（衝突先としてスキップ／42501）との応答差が生じる。キーが不明な
    // 以上、健全な不可視行の応答を再現することはできないため、キー非依存で一様に
    // fail-closed に倒す。
    if corrupt_ids.iter().any(|id| !recovered.contains(id)) {
        return Err(internal(
            "undecodable invisible row without recoverable unique key",
        ));
    }
    Ok(())
}

/// [`crate::catalog::Storage::alter_table_add_unique_constraint`]（Rust API。
/// TABLE-16・TASK-204、Issue #905）が制約追加前に呼ぶ既存行の重複判定。
/// `row_table`（対象テーブルの行ストア全体）を物理キー順に走査し、テナントごと
/// に独立して `columns`（`schema` の生存列名。`validate_schema` で検証済み）の
/// 値の組の重複を探す。物理キー `(tenant_id, id)`（TABLE-12）の辞書順により
/// 同一テナントの行は常に連続するため、テナントが変わるたびに検査用キー集合を
/// リセットする（テナントを跨いだ同値は重複としない）。NULL を含む行は対象外
/// （NULLS DISTINCT）。キー構築は書き込み時の検査点
/// [`enforce_unique_keys_in_txn`] と同じ正準バイト列を使う。
pub(crate) fn table_has_duplicate_unique_key<T>(
    row_table: &T,
    schema: &TableSchema,
    columns: &[String],
) -> Result<bool, CatalogError>
where
    T: ReadableTable<(&'static str, u64), &'static [u8]>,
{
    let indices: Vec<usize> = columns
        .iter()
        .map(|name| {
            schema
                .columns
                .iter()
                .position(|c| &c.name == name)
                .ok_or_else(|| {
                    CatalogError::Invalid(format!(
                        "unique constraint references unknown column: {name}"
                    ))
                })
        })
        .collect::<Result<_, _>>()?;
    let spec = KeySpec {
        indices,
        null_policy: NullPolicy::Skip,
    };
    let mut mask = vec![false; schema.columns.len()];
    for &idx in &spec.indices {
        if let Some(slot) = mask.get_mut(idx) {
            *slot = true;
        }
    }

    let mut current_tenant: Option<String> = None;
    let mut seen: HashSet<Vec<u8>> = HashSet::new();
    for entry in row_table.iter()? {
        // Issue #3314: 既存行の走査中も文の期限・切断検出を確認する（commit 前の `Err`。副作用ゼロ）。
        crate::interrupt::check_reason().map_err(CatalogError::Interrupted)?;
        let (k, v) = entry?;
        let (key_tenant, _id) = k.value();
        if current_tenant.as_deref() != Some(key_tenant) {
            current_tenant = Some(key_tenant.to_string());
            seen.clear();
        }
        let buf = v.value();
        // 行ヘッダのテナントと物理キーのテナントの整合（TABLE-12）を確認して
        // から値を読む（不整合な行を別テナントの行として数えない）。
        let (row_tenant, _visibility, _offset) = crate::storage::decode_row_header(buf)
            .map_err(|e| CatalogError::CorruptSchema(e.to_string()))?;
        crate::storage::verify_row_key_tenant(key_tenant, row_tenant)
            .map_err(|e| CatalogError::CorruptSchema(e.to_string()))?;
        let (_dim, metadata) = crate::storage::decode_row_dim_and_metadata_borrowed(buf)
            .map_err(|e| CatalogError::CorruptSchema(e.to_string()))?;
        let values = crate::row_codec::scan_scalar_columns_masked(schema, metadata, Some(&mask))
            .map_err(|e| CatalogError::CorruptSchema(e.to_string()))?;
        let Some(key) =
            key_bytes(&spec, &values).map_err(|m| CatalogError::Invalid(m.to_string()))?
        else {
            continue;
        };
        if !seen.insert(key) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// 一意の式索引（INDEX-9・INDEX-10、Issue #1651）の作成時（`CREATE UNIQUE INDEX ... ((式))`）と
/// `ALTER COLUMN TYPE` 後の再検証が、対象テーブルの**全テナント・全可視性**の既存行で
/// テナントごとに独立して式一意キーの重複を探す。キーの計算は書き込み時の検査点・バックフィルと同じ
/// [`UniqueKeyPlan::row_keys`] を通す（判定がずれて作成後の最初の書き込みが `XX000` になる事故を
/// 構造的に防ぐ）。物理キー順で同一テナントの行は連続するため、テナントが変わるたびに集合を
/// リセットする。NULL を含む行は対象外（NULLS DISTINCT）。評価エラーは
/// [`TenantWriteError::IndexExpressionEvaluationFailed`] で返し、呼び出し元が応答用に値を伏せる。
/// `elements` の `Expr(k)` は `compiled` の通し番号。
pub(crate) fn table_has_duplicate_expression_unique_key<T>(
    row_table: &T,
    schema: &TableSchema,
    compiled: &crate::sql::expression_key_index::CompiledIndexExpressions,
    elements: &[crate::catalog::UniqueElementDecl],
) -> Result<bool, TenantWriteError>
where
    T: ReadableTable<(&'static str, u64), &'static [u8]>,
{
    let plan = UniqueKeyPlan::for_single_expression_index(schema, elements)?;
    let mut current_tenant: Option<String> = None;
    let mut seen: HashSet<Vec<u8>> = HashSet::new();
    for entry in row_table
        .iter()
        .map_err(|e| TenantWriteError::Catalog(CatalogError::from(e)))?
    {
        // Issue #3314: 既存行の走査中も文の期限・切断検出を確認する（commit 前の `Err`）。
        crate::interrupt::check_reason()
            .map_err(|r| TenantWriteError::Catalog(CatalogError::Interrupted(r)))?;
        let (k, v) = entry.map_err(|e| TenantWriteError::Catalog(CatalogError::from(e)))?;
        let (key_tenant, id) = k.value();
        if current_tenant.as_deref() != Some(key_tenant) {
            current_tenant = Some(key_tenant.to_string());
            seen.clear();
        }
        let buf = v.value();
        // 行ヘッダのテナントと物理キーのテナントの整合（TABLE-12）を確認してから値を読む。
        let (row_tenant, _visibility, _offset) = crate::storage::decode_row_header(buf)
            .map_err(|e| corrupt_check_scan(e.to_string()))?;
        crate::storage::verify_row_key_tenant(key_tenant, row_tenant)
            .map_err(|e| corrupt_check_scan(e.to_string()))?;
        let Some(key) = plan
            .row_keys(schema, Some(compiled), id, buf)?
            .into_iter()
            .next()
            .flatten()
        else {
            continue;
        };
        if !seen.insert(key) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// 部分 UNIQUE 索引（INDEX-11 (4)・INDEX-9、Issue #1657）の作成時（`CREATE UNIQUE INDEX ... WHERE`）が、
/// 対象テーブルの**全テナント・全可視性**の既存行で、述語 TRUE の行だけを対象にテナントごとに独立して
/// 一意キーの重複を探す。キーの計算は書き込み時の検査点・バックフィルと同じ [`UniqueKeyPlan::row_keys`]
/// を通す（判定がずれて作成後の最初の書き込みが `XX000` になる事故を構造的に防ぐ）。物理キー順で同一
/// テナントの行は連続するため、テナントが変わるたびに集合をリセットする。述語外の行・NULL 要素を含む行は
/// キーを持たず対象外。評価エラーは [`TenantWriteError::IndexExpressionEvaluationFailed`] で返し、
/// 呼び出し元が応答用に値を伏せる。
pub(crate) fn table_has_duplicate_partial_unique_key<T>(
    row_table: &T,
    schema: &TableSchema,
    decl: &crate::catalog::DeclaredPartialIndex,
) -> Result<bool, TenantWriteError>
where
    T: ReadableTable<(&'static str, u64), &'static [u8]>,
{
    let plan = UniqueKeyPlan::for_single_partial_unique_index(schema, decl)?;
    let mut current_tenant: Option<String> = None;
    let mut seen: HashSet<Vec<u8>> = HashSet::new();
    for entry in row_table
        .iter()
        .map_err(|e| TenantWriteError::Catalog(CatalogError::from(e)))?
    {
        // Issue #3314: 既存行の走査中も文の期限・切断検出を確認する（commit 前の `Err`）。
        crate::interrupt::check_reason()
            .map_err(|r| TenantWriteError::Catalog(CatalogError::Interrupted(r)))?;
        let (k, v) = entry.map_err(|e| TenantWriteError::Catalog(CatalogError::from(e)))?;
        let (key_tenant, id) = k.value();
        if current_tenant.as_deref() != Some(key_tenant) {
            current_tenant = Some(key_tenant.to_string());
            seen.clear();
        }
        let buf = v.value();
        // 行ヘッダのテナントと物理キーのテナントの整合（TABLE-12）を確認してから値を読む。
        let (row_tenant, _visibility, _offset) = crate::storage::decode_row_header(buf)
            .map_err(|e| corrupt_check_scan(e.to_string()))?;
        crate::storage::verify_row_key_tenant(key_tenant, row_tenant)
            .map_err(|e| corrupt_check_scan(e.to_string()))?;
        let Some(key) = plan
            .row_keys(schema, None, id, buf)?
            .into_iter()
            .next()
            .flatten()
        else {
            continue;
        };
        if !seen.insert(key) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `ALTER TABLE ... ADD PRIMARY KEY`（TABLE-22 (d)、Issue #1196）が主キー追加前に
/// 呼ぶ既存行の NULL 検査。`row_table`（対象テーブルの行ストア全体）を**全テナント・
/// `Public`／`Private` を問わず**走査し、`columns` のいずれかが NULL の行が 1 件でも
/// あれば最初に見つけた NULL 列名を返す（列名はスキーマ情報でありテナント・行・値を
/// 含まない）。呼び出し元は `catalog::Storage::alter_table_add_primary_key` と
/// `catalog::Storage::alter_table_set_not_null`（Issue #1631）。
///
/// **契約**: `schema` は**変更前**のスキーマ（PK 構成列がまだ nullable のもの）を渡す。
/// `row_codec::scan_scalar_columns_masked` は行バッファの末尾で途切れた列を nullable
/// の場合に限り「欠落＝NULL」として許容する。`ADD COLUMN`（DEFAULT なし）より前に
/// 書かれた行には当該列のバイトが無いため、先に `nullable=false` へ書き換えた
/// スキーマで走査すると decode エラー（`XX000`）になり `23502` として検出できない。
/// DEFAULT 付き列の欠落は既定値として読まれるため NULL ではない。
/// 行ヘッダのテナントと物理キーの整合（TABLE-12）を確認し、不整合・decode 失敗は
/// `CorruptSchema` へ丸めて fail-closed にする（詳細はクライアントへ渡さない）。
pub(crate) fn table_first_null_in_columns<T>(
    row_table: &T,
    schema: &TableSchema,
    columns: &[String],
) -> Result<Option<String>, CatalogError>
where
    T: ReadableTable<(&'static str, u64), &'static [u8]>,
{
    let mut indices: Vec<(usize, &str)> = Vec::with_capacity(columns.len());
    for name in columns {
        let idx = schema
            .columns
            .iter()
            .position(|c| &c.name == name)
            .ok_or_else(|| CatalogError::Invalid(format!("column not found in schema: {name}")))?;
        indices.push((idx, name.as_str()));
    }
    let mut mask = vec![false; schema.columns.len()];
    for &(idx, _) in &indices {
        if let Some(slot) = mask.get_mut(idx) {
            *slot = true;
        }
    }
    for entry in row_table.iter()? {
        // Issue #3314: 既存行の走査中も文の期限・切断検出を確認する（commit 前の `Err`。副作用ゼロ）。
        crate::interrupt::check_reason().map_err(CatalogError::Interrupted)?;
        let (k, v) = entry?;
        let (key_tenant, _id) = k.value();
        let buf = v.value();
        let (row_tenant, _visibility, _offset) = crate::storage::decode_row_header(buf)
            .map_err(|e| CatalogError::CorruptSchema(e.to_string()))?;
        crate::storage::verify_row_key_tenant(key_tenant, row_tenant)
            .map_err(|e| CatalogError::CorruptSchema(e.to_string()))?;
        let (_dim, metadata) = crate::storage::decode_row_dim_and_metadata_borrowed(buf)
            .map_err(|e| CatalogError::CorruptSchema(e.to_string()))?;
        let values = crate::row_codec::scan_scalar_columns_masked(schema, metadata, Some(&mask))
            .map_err(|e| CatalogError::CorruptSchema(e.to_string()))?;
        for &(idx, name) in &indices {
            if values.get(idx).and_then(|v| v.as_ref()).is_none() {
                return Ok(Some(name.to_string()));
            }
        }
    }
    Ok(None)
}

/// `ALTER TABLE ... ADD CHECK`（TABLE-16・TASK-204）が新しい CHECK 制約を追加する前に、対象テーブルの既存行全件
/// （全テナント・`Public`／`Private` を問わない）が `compiled`（新しい CHECK 1 件だけをコンパイルしたもの。呼び出し元
/// `catalog::Storage::alter_table_add_check_constraint` が作る）を満たすことを検証する。DDL はテナント横断の共有資源を
/// 変更するため `PolicyContext` を取らず、可視性で絞ったスナップショットは使わない（不可視行の違反を見逃す fail-open になるため）。
///
/// - 違反行が 1 件でもあれば [`TenantWriteError::CheckViolation`]（`23514`）、評価自体の失敗（0 除算等）は
///   [`TenantWriteError::CheckEvaluationFailed`] をそのまま透過する。
/// - 行のデコード失敗・ヘッダのテナント不整合・`CompiledChecks::enforce` が返す `Catalog(Invalid(..))` を含め、上記以外は
///   `TenantWriteError::Catalog(CatalogError::CorruptSchema)`（`XX000`。詳細はクライアントへ渡さない）に写像する。
/// - 呼び出し元は write トランザクションを commit せず破棄するため、拒否はカタログ・世代・行に痕跡を残さない。
pub(crate) fn validate_existing_rows_for_check<T>(
    row_table: &T,
    schema: &TableSchema,
    compiled: &crate::sql::check_constraint::CompiledChecks,
) -> Result<(), TenantWriteError>
where
    T: ReadableTable<(&'static str, u64), &'static [u8]>,
{
    let mut embedding: Vec<f32> = Vec::new();
    for entry in row_table
        .iter()
        .map_err(|e| TenantWriteError::Catalog(CatalogError::from(e)))?
    {
        // Issue #3552: 既存行の走査中も文の期限・切断検出を確認する（commit 前の `Err`。副作用ゼロ）。
        // `compiled.enforce` のエラーを `XX000` へ丸める写像の外に置く（中断を破損へ丸めない）。
        crate::interrupt::check_reason_at("constraint_scan_1")
            .map_err(|r| TenantWriteError::Catalog(CatalogError::Interrupted(r)))?;
        let (k, v) = entry.map_err(|e| TenantWriteError::Catalog(CatalogError::from(e)))?;
        let (key_tenant, id) = k.value();
        let buf = v.value();
        // 行ヘッダのテナントと物理キーのテナントの整合（TABLE-12）を確認して
        // から値を読む（不整合な行を別テナントの行として数えない。
        // `table_has_duplicate_unique_key` と同じ検査）。
        let (row_tenant, _visibility, _offset) = crate::storage::decode_row_header(buf)
            .map_err(|e| corrupt_check_scan(e.to_string()))?;
        crate::storage::verify_row_key_tenant(key_tenant, row_tenant)
            .map_err(|e| corrupt_check_scan(e.to_string()))?;
        let (_dim, metadata) =
            crate::storage::decode_row_embedding_and_metadata_into(buf, &mut embedding)
                .map_err(|e| corrupt_check_scan(e.to_string()))?;
        compiled
            .enforce(schema, id, &embedding, metadata)
            .map_err(|e| match e {
                TenantWriteError::CheckViolation { .. }
                | TenantWriteError::CheckEvaluationFailed(_) => e,
                other => corrupt_check_scan(other.to_string()),
            })?;
    }
    Ok(())
}

/// [`validate_existing_rows_for_check`] のデコード失敗・漂流時の写像を 1 か所に
/// 集約する（D4: fail-closed に `XX000` へ丸め、詳細をクライアントへ渡さない）。
fn corrupt_check_scan(detail: String) -> TenantWriteError {
    TenantWriteError::Catalog(CatalogError::CorruptSchema(detail))
}

/// 内部矛盾（`validate_schema` を通過したスキーマからは到達しないはずの状態）を
/// 表す固定文言を [`TenantWriteError`] へ包む。`key_index.rs` も同じ判断を
/// 共有するため `pub(crate)`。
pub(crate) fn internal(message: &'static str) -> TenantWriteError {
    TenantWriteError::Catalog(CatalogError::Invalid(message.to_string()))
}

/// 1 行分の物理バイト列 `buf` から一意キー構成列（`mask` で示された列のみ）を
/// 復元する。`key_index.rs` の索引同期・backfill も同じ復元ロジックを使う
/// ため `pub(crate)`（呼び出し回数はテスト専用カウンタ [`test_counters`] で
/// 数え、索引経路がテナントの行数に比例しないことの受入基準に使う）。
pub(crate) fn decode_key_columns<'a>(
    schema: &'a TableSchema,
    mask: &[bool],
    buf: &'a [u8],
) -> Result<Vec<Option<ScalarRef<'a>>>, TenantWriteError> {
    #[cfg(test)]
    test_counters::increment();
    let (_dim, metadata) = crate::storage::decode_row_dim_and_metadata_borrowed(buf)?;
    Ok(crate::row_codec::scan_scalar_columns_masked(
        schema,
        metadata,
        Some(mask),
    )?)
}

/// 復元済みの列値 `values`（論理列インデックスで添字付け）から、一意キー
/// `spec` の正準バイト列を組み立てる。各コンポーネントは `[type_tag: u8]
/// [len: u32 BE][payload]` の形で連結する（`len` を明示することで、可変長
/// コンポーネント（TEXT・BYTEA・ENUM）を並べたときの境界曖昧性——`("ab","c")`
/// と `("a","bc")` が同一バイト列になる事故——を構造的に排除する）。
///
/// 構成列のいずれかが NULL（または列欠落）の場合、UNIQUE 制約は `Ok(None)`
/// （検査対象外。NULLS DISTINCT）、主キーは内部矛盾として `Err`。`key_index.rs`
/// の永続索引も同じ正準エンコードを共有する（`pub(crate)`）。
pub(crate) fn key_bytes(
    spec: &KeySpec,
    values: &[Option<ScalarRef<'_>>],
) -> Result<Option<Vec<u8>>, &'static str> {
    let mut out = Vec::new();
    for &idx in &spec.indices {
        let Some(value) = values.get(idx).and_then(|v| v.as_ref()) else {
            return match spec.null_policy {
                NullPolicy::Skip => Ok(None),
                // 主キー列は `nullable == false`（`validate_schema` が強制）で
                // あるべきため、NULL・列欠落はここへ到達しないはずの内部矛盾。
                // black-box に無視せず fail-closed に拒否する。
                NullPolicy::Reject => Err("primary key column value is missing or NULL"),
            };
        };
        push_canonical_component(&mut out, *value)?;
    }
    Ok(Some(out))
}

/// [`key_bytes`] が使う 1 コンポーネント分のエンコード。型タグは
/// [`ColumnType::is_unique_constraint_allowed`] が許可する型と 1 対 1 に対応する（許可型を追加する際は
/// ここも同時に拡張する契約）。`key_index.rs` が `id` 参照 FK の物理 `id` 値を子列の型で正準エンコードする際にも使う。
///
/// # 型ごとの正規化（`docs/design/unique-constraint.md` D7）
///
/// - REAL／DOUBLE PRECISION: [`crate::scalar_float::canonicalize_real`]／`canonicalize_double`（`-0.0` を `+0.0` へ
///   正規化）した後のビットパターン。非有限値（NaN・±∞）は `Err`（encode 側が拒否するため通常到達しない defense in depth）。
/// - NUMERIC: 末尾ゼロを除去した `(unscaled, scale)` の正準形（`1.50` と `1.5` が同一キー）。
/// - JSON／JSONB: [`crate::json::canonical_equality_text`]（キー順・空白・数値表記を値として正規化したテキスト）。
/// - 配列: `[要素タグ: u8][要素数: u32 BE][要素列の生ペイロード]`。[`crate::row_codec::ArrayRef::payload`] の
///   エンコーダ決定性により、この組は値に対して単射になる。
pub(crate) fn push_canonical_component(
    out: &mut Vec<u8>,
    value: ScalarRef<'_>,
) -> Result<(), &'static str> {
    fn push_len_prefixed(out: &mut Vec<u8>, tag: u8, payload: &[u8]) {
        out.push(tag);
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        out.extend_from_slice(payload);
    }

    match value {
        ScalarRef::Text(s) => {
            push_len_prefixed(out, ColumnType::Text.unique_key_tag(), s.as_bytes())
        }
        ScalarRef::Integer(i) => {
            push_len_prefixed(out, ColumnType::Integer.unique_key_tag(), &i.to_be_bytes())
        }
        ScalarRef::BigInt(i) => {
            push_len_prefixed(out, ColumnType::BigInt.unique_key_tag(), &i.to_be_bytes())
        }
        ScalarRef::Bool(b) => push_len_prefixed(
            out,
            ColumnType::Boolean.unique_key_tag(),
            &[if b { 1u8 } else { 0u8 }],
        ),
        ScalarRef::Date(d) => {
            push_len_prefixed(out, ColumnType::Date.unique_key_tag(), &d.to_be_bytes())
        }
        ScalarRef::Timestamp(t) => push_len_prefixed(
            out,
            ColumnType::Timestamp.unique_key_tag(),
            &t.to_be_bytes(),
        ),
        // TIME は PK／UNIQUE 非許可（Issue #1569。担当 Issue 未定の fail-closed）。到達しない契約の腕で、
        // 到達した場合は fail-closed に拒否する。
        ScalarRef::Time(_) => return Err("unique key column does not support TIME"),
        // TIMESTAMPTZ も PK／UNIQUE 非許可（Issue #1574。担当 Issue 未定の fail-closed）。
        ScalarRef::TimestampTz(_) => return Err("unique key column does not support TIMESTAMPTZ"),
        // INTERVAL も PK／UNIQUE 非許可（Issue #1579。担当 Issue 未定の fail-closed）。
        ScalarRef::Interval(_) => return Err("unique key column does not support INTERVAL"),
        // BIT(n) も PK／UNIQUE 非許可（Issue #2021・TABLE-48。fail-closed）。
        ScalarRef::Bit(_) => return Err("unique key column does not support BIT"),
        // HALFVEC(N) も PK／UNIQUE 非許可（Issue #2014・TABLE-46。fail-closed）。
        ScalarRef::HalfVec(_) => return Err("unique key column does not support HALFVEC"),
        // INT8VEC(N) も PK／UNIQUE 非許可（Issue #2018・TABLE-49。fail-closed）。
        ScalarRef::Int8Vec(_) => return Err("unique key column does not support INT8VEC"),
        // SPARSEVEC(N) も PK／UNIQUE 非許可（Issue #2025・TABLE-47。fail-closed）。
        ScalarRef::SparseVec(_) => return Err("unique key column does not support SPARSEVEC"),
        ScalarRef::Bytes(b) => push_len_prefixed(out, ColumnType::Bytea.unique_key_tag(), b),
        ScalarRef::Uuid(u) => {
            push_len_prefixed(out, ColumnType::Uuid.unique_key_tag(), u.as_bytes())
        }
        ScalarRef::Enum(s) => push_len_prefixed(
            out,
            // ENUM の型タグは語彙に依存しない固定値（列自体の型が
            // `ColumnType::Enum(Arc<EnumTypeDef>)` を持つが、ここでは変種
            // 判定のためのタグだけが必要なため語彙は参照しない）。
            9,
            s.as_bytes(),
        ),
        ScalarRef::Real(r) => {
            let canonical = crate::scalar_float::canonicalize_real(r);
            if !canonical.is_finite() {
                // `row_codec` の encode 側が非有限値を既に拒否しているため
                // 通常到達しない内部矛盾。値を黙って無視せず fail-closed に
                // 拒否する（defense in depth）。
                return Err("unique key REAL column has a non-finite value");
            }
            push_len_prefixed(
                out,
                ColumnType::Real.unique_key_tag(),
                &canonical.to_bits().to_be_bytes(),
            )
        }
        ScalarRef::Double(d) => {
            let canonical = crate::scalar_float::canonicalize_double(d);
            if !canonical.is_finite() {
                return Err("unique key DOUBLE PRECISION column has a non-finite value");
            }
            push_len_prefixed(
                out,
                ColumnType::Double.unique_key_tag(),
                &canonical.to_bits().to_be_bytes(),
            )
        }
        ScalarRef::Numeric(d) => {
            let (unscaled, scale) = canonical_numeric_parts(d);
            let mut payload = Vec::with_capacity(17);
            payload.extend_from_slice(&unscaled.to_be_bytes());
            payload.push(scale);
            push_len_prefixed(out, ColumnType::NUMERIC_UNIQUE_KEY_TAG, &payload)
        }
        ScalarRef::Json(s) => {
            let canonical = crate::json::canonical_equality_text(s)
                .map_err(|_| "unique key JSON column has an invalid stored value")?;
            push_len_prefixed(out, ColumnType::Json.unique_key_tag(), canonical.as_bytes())
        }
        ScalarRef::Array(a) => {
            let mut payload = Vec::new();
            // NULL 要素を含む配列は要素タグへ 0x80 を立て、NULL を含まない配列の
            // キー（既存値。バイト列不変）と先頭バイトで区別する（Issue #1193）。
            let null_mark = if a.flags() & crate::row_codec::ARRAY_FLAG_HAS_NULLS == 0 {
                0
            } else {
                ARRAY_KEY_NULL_MARK
            };
            // 2 次元以上（Issue #1605）は要素タグへ 0x40 を立てる。次元ヘッダ（次元数・各次元長）は
            // `equality_payload` の先頭に含まれるため、`{{1,2},{3,4}}` と `{1,2,3,4}` は
            // タグとペイロードの両方で区別される。1 次元のキーはバイト列不変。
            let dims_mark = if a.flags() & crate::row_codec::ARRAY_FLAG_HAS_DIMS == 0 {
                0
            } else {
                ARRAY_KEY_DIMS_MARK
            };
            payload.push(array_elem_tag(a.elem()) | null_mark | dims_mark);
            payload.extend_from_slice(&a.count().to_be_bytes());
            // JSON／NUMERIC 要素は値等価の正準形へ差し替える（Issue #1357 D4）。
            let eq = a
                .equality_payload()
                .map_err(|_| "unique key ARRAY column has an invalid stored value")?;
            payload.extend_from_slice(&eq);
            push_len_prefixed(out, ColumnType::ARRAY_UNIQUE_KEY_TAG, &payload)
        }
    }
    Ok(())
}

/// 束縛済み `VALUES`（`crate::row_codec::Value`。UPSERT の新規挿入予定値・UNIQUE 対象列の一致判定で使う）から一意キーの
/// 正準バイト列を計算する（TABLE-16）。`sql::parser::bind_upsert_form` のバッチ内対象キー重複検出と
/// `tenant::upsert_typed_rows_unchecked` の UNIQUE 対象衝突判定が共有し、[`push_canonical_component`] を再利用して
/// 既存行側の [`key_bytes`]／[`decode_key_columns`] とバイト単位の一致を構造的に保証する。
///
/// - `indices`: UNIQUE 制約の構成列（`schema.columns` に対する論理インデックス。`key_specs` が解決したものと同じ規約）。
/// - 戻り値: 構成列のいずれかが `Value::Null` または列欠落なら `Ok(None)`（NULLS DISTINCT。`NullPolicy::Reject`〔主キー〕は扱わない）。
/// - `ON CONFLICT (<PK 列>)`（SQL-49）の対象解決でも使う（PK 構成列は NOT NULL のため NULL キーは新規挿入分岐で `23502`）。
/// - `ColumnType::is_unique_constraint_allowed` が許可する型（REAL／DOUBLE PRECISION／NUMERIC／JSON／JSONB／ARRAY）の列も
///   [`push_canonical_component`] へ委譲し、UNIQUE が許可する型と `ON CONFLICT` 対象列として扱える型を一致させる。
pub(crate) fn unique_key_from_values(
    indices: &[usize],
    values: &[crate::row_codec::Value],
) -> Result<Option<Vec<u8>>, &'static str> {
    use crate::row_codec::Value;
    let mut out = Vec::new();
    for &idx in indices {
        let value = match values.get(idx) {
            None | Some(Value::Null) => return Ok(None),
            Some(v) => v,
        };
        // ARRAY 列（`Value::Array`）は `ScalarRef::Array` が要素列の生バイト列
        // （`ArrayRef`）への借用を要求するため、一時バッファへ組み立ててから
        // 借用する（`array_payload` は Array 分岐でのみ初期化され、`scalar` が
        // それを借用している間だけこのループの 1 反復内で生存する）。
        let array_payload: Vec<u8>;
        let scalar = match value {
            Value::Text(s) => ScalarRef::Text(s.as_str()),
            Value::Integer(i) => ScalarRef::Integer(*i),
            Value::BigInt(i) => ScalarRef::BigInt(*i),
            Value::Bool(b) => ScalarRef::Bool(*b),
            Value::Date(d) => ScalarRef::Date(*d),
            Value::Timestamp(t) => ScalarRef::Timestamp(*t),
            Value::Time(t) => ScalarRef::Time(*t),
            Value::TimestampTz(t) => ScalarRef::TimestampTz(*t),
            Value::Interval(v) => ScalarRef::Interval(*v),
            Value::Bit(v) => ScalarRef::Bit(v.as_bit_ref()),
            Value::Bytes(b) => ScalarRef::Bytes(b.as_slice()),
            Value::Enum(s) => ScalarRef::Enum(s.as_str()),
            Value::Uuid(u) => ScalarRef::Uuid(*u),
            Value::Real(r) => ScalarRef::Real(*r),
            Value::Double(d) => ScalarRef::Double(*d),
            Value::Numeric(d) => ScalarRef::Numeric(*d),
            Value::Json(s) => ScalarRef::Json(s.as_str()),
            Value::Array(a) => {
                let mut payload = Vec::new();
                crate::row_codec::write_array_elements_payload(&mut payload, a)
                    .map_err(|_| "unique key column has an array value that cannot be encoded")?;
                array_payload = payload;
                let count = u32::try_from(a.len())
                    .map_err(|_| "unique key column has an array value that cannot be encoded")?;
                ScalarRef::Array(crate::row_codec::ArrayRef::from_owned(
                    a.elem(),
                    count,
                    a.frame_flags(),
                    &array_payload,
                ))
            }
            Value::Null
            | Value::Vector(_)
            | Value::HalfVec(_)
            | Value::Int8Vec(_)
            | Value::SparseVec(_) => {
                // `ColumnType::is_unique_constraint_allowed` が事前に拒否する
                // 型であり、UNIQUE 制約の構成列としては `validate_schema` を
                // 通過したスキーマから到達しないはずの内部矛盾
                // （`push_canonical_component` と同じ判断）。
                return Err("unique key column has a type that is not allowed as a unique key");
            }
        };
        push_canonical_component(&mut out, scalar)
            .map_err(|_| "unique key column has a type that is not allowed as a unique key")?;
    }
    Ok(Some(out))
}

/// NUMERIC の正準 `(unscaled, scale)`: 末尾ゼロを除去した最簡表現（`1.50` と
/// `1.5` を同一キーへ正規化する。Issue #1073 D7）。`scale == 0` に達したら
/// それ以上は割らない。`checked_rem`／`checked_div` で整数演算を明示的に扱う
/// （coding-rust.md）。
pub(crate) fn canonical_numeric_parts(d: crate::numeric::Decimal) -> (i128, u8) {
    let mut unscaled = d.unscaled();
    let mut scale = d.scale();
    while scale > 0 {
        let Some(0) = unscaled.checked_rem(10) else {
            break;
        };
        let Some(next) = unscaled.checked_div(10) else {
            break;
        };
        unscaled = next;
        scale -= 1;
    }
    (unscaled, scale)
}

/// 配列要素型の一意キー用固定タグ。[`crate::catalog::ArrayElemType`] のカタログ
/// 表現とは独立に採番してよいが、Issue #1070 以降この値は `user_uniq` 索引の
/// キーの一部として**永続化される**ため、既存タグの意味は変えず、新しい要素型には
/// 未使用の値を新規に採番する（Issue #1357 で 9〜13、Issue #3230 で 14、Issue #3232 で 15、Issue #3233 で 16、Issue #3235 で 18 を追加）。値は
/// [`ARRAY_KEY_NULL_MARK`]（0x80）未満に保つ（NULL 要素マーカーとの衝突防止）。
fn array_elem_tag(elem: crate::catalog::ArrayElemType) -> u8 {
    match elem {
        crate::catalog::ArrayElemType::Text => 0,
        crate::catalog::ArrayElemType::Bool => 1,
        crate::catalog::ArrayElemType::Integer => 2,
        crate::catalog::ArrayElemType::BigInt => 3,
        crate::catalog::ArrayElemType::Real => 4,
        crate::catalog::ArrayElemType::Double => 5,
        crate::catalog::ArrayElemType::Date => 6,
        crate::catalog::ArrayElemType::Timestamp => 7,
        crate::catalog::ArrayElemType::Uuid => 8,
        crate::catalog::ArrayElemType::Numeric { .. } => 9,
        crate::catalog::ArrayElemType::Bytea => 10,
        crate::catalog::ArrayElemType::Json => 11,
        crate::catalog::ArrayElemType::Jsonb => 12,
        crate::catalog::ArrayElemType::Enum => 13,
        // `VARCHAR`／`CHAR(n)` は TEXT と同じタグ 0 を共有する（Issue #3231）。新規値の経路
        // （`ArrayValue::elem()` = Text）と既存行の経路（スキーマ由来の要素型）でタグがずれると
        // 同値の重複が UNIQUE を素通りするため、番号は消費しない。
        crate::catalog::ArrayElemType::Varchar(_) | crate::catalog::ArrayElemType::Bpchar(_) => 0,
        crate::catalog::ArrayElemType::SmallInt => 14,
        crate::catalog::ArrayElemType::Time => 15,
        // Issue #3235 の新規採番。16 は並行する TIMESTAMPTZ の要素型が使う。
        crate::catalog::ArrayElemType::Bit(_) => 18,
        // Issue #3234 の新規採番（INTERVAL）。
        crate::catalog::ArrayElemType::Interval => 17,
        crate::catalog::ArrayElemType::TimestampTz => 16,
    }
}

/// NULL 要素を含む配列の一意キー要素タグへ立てるマーカービット（Issue #1193）。
const ARRAY_KEY_NULL_MARK: u8 = 0x80;

/// 2 次元以上の配列の一意キー要素タグへ立てるマーカービット（Issue #1605）。要素型タグ
/// （0〜18）・[`ARRAY_KEY_NULL_MARK`] のどちらとも重ならない。永続化されるため値は固定。
const ARRAY_KEY_DIMS_MARK: u8 = 0x40;

/// `FOREIGN KEY` 1 件分の参照元側の検査仕様（TABLE-17・TASK-205、Issue #907）。
struct ForeignKeySpec<'a> {
    fk: &'a ForeignKeyDef,
    /// 参照元スキーマにおける参照元列の論理インデックス（`fk.columns()` の順）。
    indices: Vec<usize>,
}

/// 参照元の行から集めた、参照先に存在しなければならない値の組の集合
/// （重複排除済み）。`id` 参照は物理キーの `id` 値、それ以外は一意性検査と同じ
/// 正準キーバイト列（[`key_bytes`]）で持つ。
enum RequiredParentKeys {
    Ids(BTreeSet<u64>),
    /// `BTreeSet`（`HashSet` ではない）: `key_index::all_keys_exist_in_txn` が
    /// 索引照会にそのまま渡せる形に揃える（Issue #1071）。
    Keys(BTreeSet<Vec<u8>>),
}

impl RequiredParentKeys {
    /// 疑似列 `id` を参照する FK（親が従来方式）は物理キー点照会の `Ids`、それ以外
    /// （採番方式の親の `id` 参照を含む普通の列参照）は永続キー索引の `Keys` を選ぶ
    /// （Issue #3179。`parent_schema` は `fk` の参照先テーブルのスキーマ）。
    fn new(fk: &ForeignKeyDef, parent_schema: &TableSchema) -> Self {
        if fk.references_parent_pseudo_id(parent_schema) {
            RequiredParentKeys::Ids(BTreeSet::new())
        } else {
            RequiredParentKeys::Keys(BTreeSet::new())
        }
    }

    fn is_empty(&self) -> bool {
        match self {
            RequiredParentKeys::Ids(ids) => ids.is_empty(),
            RequiredParentKeys::Keys(keys) => keys.is_empty(),
        }
    }
}

/// `schema` の各 `FOREIGN KEY` 宣言について参照元列のインデックスを解決し、
/// それらの和集合マスク（[`crate::row_codec::scan_scalar_columns_masked`] へ渡す）を
/// 組み立てる。列名解決の失敗は `validate_schema` が起こり得ないことを保証する
/// 不変条件だが、panic せず fail-closed に拒否する。
fn foreign_key_specs(
    schema: &TableSchema,
) -> Result<(Vec<ForeignKeySpec<'_>>, Vec<bool>), CatalogError> {
    let mut specs = Vec::with_capacity(schema.foreign_keys().len());
    let mut mask = vec![false; schema.columns.len()];
    for fk in schema.foreign_keys() {
        let mut indices = Vec::with_capacity(fk.columns().len());
        for name in fk.columns() {
            let idx = schema
                .columns
                .iter()
                .position(|c| &c.name == name)
                .ok_or_else(|| {
                    CatalogError::Invalid(
                        "foreign key column not found in live schema columns".to_string(),
                    )
                })?;
            if let Some(slot) = mask.get_mut(idx) {
                *slot = true;
            }
            indices.push(idx);
        }
        specs.push(ForeignKeySpec { fk, indices });
    }
    Ok((specs, mask))
}

/// `fk` 1 件分の参照元側の検査仕様と、その構成列だけのマスクを組み立てる
/// （[`foreign_key_specs`] の 1 件版。整合検査 `integrity_audit` が使う）。
fn foreign_key_specs_for<'a>(
    schema: &TableSchema,
    fk: &'a ForeignKeyDef,
) -> Result<(ForeignKeySpec<'a>, Vec<bool>), CatalogError> {
    let mut mask = vec![false; schema.columns.len()];
    let mut indices = Vec::with_capacity(fk.columns().len());
    for name in fk.columns() {
        let idx = schema
            .columns
            .iter()
            .position(|c| &c.name == name)
            .ok_or_else(|| {
                CatalogError::Invalid(
                    "foreign key column not found in live schema columns".to_string(),
                )
            })?;
        if let Some(slot) = mask.get_mut(idx) {
            *slot = true;
        }
        indices.push(idx);
    }
    Ok((ForeignKeySpec { fk, indices }, mask))
}

/// 復元済みの参照元列の値から、参照先に存在しなければならない値の組を
/// `required` へ積む。`id` 参照で負値（物理キー `id` は `u64`）は参照先が
/// 存在し得ないため即座に違反とする。
///
/// `MATCH SIMPLE`（既定）はいずれかの構成列が NULL の組を検査対象外とする
/// （PostgreSQL の既定）。`MATCH FULL`（TABLE-17・TASK-205、Issue #1077）は
/// **すべて** NULL の組のみ検査対象外とし、NULL と非 NULL が混在する組は
/// `Err(ForeignKeyViolation)` にする（単一列の FK は NULL が 0 個か全部＝1 個の
/// いずれかしかあり得ないため `MATCH SIMPLE` と同じ挙動になる）。
fn push_required_key(
    spec: &ForeignKeySpec<'_>,
    values: &[Option<ScalarRef<'_>>],
    required: &mut RequiredParentKeys,
) -> Result<(), TenantWriteError> {
    match required {
        RequiredParentKeys::Ids(ids) => {
            let [idx] = spec.indices.as_slice() else {
                return Err(internal("id-referencing foreign key must have one column"));
            };
            let id = match values.get(*idx).and_then(|v| v.as_ref()) {
                None => return Ok(()),
                Some(ScalarRef::Integer(v)) => u64::try_from(*v),
                Some(ScalarRef::BigInt(v)) => u64::try_from(*v),
                // `validate_foreign_keys` が `INTEGER`／`BIGINT` 以外を拒否するため
                // 到達しない内部矛盾。黙って通さず fail-closed に拒否する。
                Some(_) => {
                    return Err(internal(
                        "id-referencing foreign key column has a non-integer value",
                    ))
                }
            }
            .map_err(|_| TenantWriteError::ForeignKeyViolation)?;
            ids.insert(id);
        }
        RequiredParentKeys::Keys(keys) => {
            if spec.fk.match_type() == ForeignKeyMatch::Full {
                let null_count = spec
                    .indices
                    .iter()
                    .filter(|&&idx| values.get(idx).and_then(|v| v.as_ref()).is_none())
                    .count();
                if null_count > 0 && null_count < spec.indices.len() {
                    return Err(TenantWriteError::ForeignKeyViolation);
                }
            }
            let key_spec = KeySpec {
                indices: spec.indices.clone(),
                null_policy: NullPolicy::Skip,
            };
            if let Some(key) = key_bytes(&key_spec, values).map_err(internal)? {
                keys.insert(key);
            }
        }
    }
    Ok(())
}

/// 参照元・参照先で列型が異なる組（`INTEGER`／`BIGINT` が混在する FK。宣言による
/// 混在、または `ALTER COLUMN TYPE` の拡大が片側だけに適用された状態。
/// Issue #1402・#1435）の正準キーバイト列を、`source` 側の型の
/// 表現から `target` 側の型の表現へ読み替える。
///
/// 正準キーは型タグ付きのため `INTEGER 5` と `BIGINT 5` は別のバイト列になる。
/// 参照元・参照先の境界（子のキーで親の索引を引く・親の失われたキーで子の索引を引く）
/// でこの読み替えを行わないと、同じ値が一致せず参照整合性検査が素通りする
/// （fail-open）か誤検知になる。
///
/// - 位置ごとに型が等しい成分はそのままコピーする（型が全位置で等しければ入力を
///   そのまま返す高速経路）。
/// - 整数型（`SMALLINT`／`INTEGER`／`BIGINT`）同士の成分は値を保って再エンコードする
///   （`SMALLINT` と `INTEGER` はタグ・payload が同じだが、`SMALLINT` へ向かう場合は
///   `i16` の範囲を検査するため恒等扱いにしない。Issue #1560）。`target` の値域に
///   収まらない値は `Ok(None)`（その列にその値を持つ行は構造的に存在し得ない）。
/// - 上記以外の型の組・成分数や長さの不整合・末尾の余りは内部矛盾として `Err`
///   （fail-closed）。`REAL`／`DOUBLE PRECISION` は FK 列になれないため対象外。
pub(crate) fn recode_key_for_types(
    key: &[u8],
    source: &[&ColumnType],
    target: &[&ColumnType],
) -> Result<Option<Vec<u8>>, &'static str> {
    if source.len() != target.len() {
        return Err("foreign key column count mismatch while recoding a key");
    }
    if source == target {
        return Ok(Some(key.to_vec()));
    }
    let mut out = Vec::with_capacity(key.len());
    let mut pos = 0usize;
    for (src, dst) in source.iter().zip(target.iter()) {
        let tag = *key.get(pos).ok_or("truncated canonical key component")?;
        let len_start = pos.checked_add(1).ok_or("canonical key offset overflow")?;
        let len_end = len_start
            .checked_add(4)
            .ok_or("canonical key offset overflow")?;
        let len_bytes: [u8; 4] = key
            .get(len_start..len_end)
            .and_then(|b| b.try_into().ok())
            .ok_or("truncated canonical key component length")?;
        let len = usize::try_from(u32::from_be_bytes(len_bytes))
            .map_err(|_| "canonical key component length overflow")?;
        let payload_end = len_end
            .checked_add(len)
            .ok_or("canonical key offset overflow")?;
        let payload = key
            .get(len_end..payload_end)
            .ok_or("canonical key component exceeds the key length")?;
        let component = key
            .get(pos..payload_end)
            .ok_or("canonical key component exceeds the key length")?;
        pos = payload_end;
        // TEXT と VARCHAR は正準キーのバイト列（タグ含む）が同一のため読み替え不要
        // （`ColumnType::unique_key_tag` が同一タグを共有する。Issue #2305）。
        if src == dst || (src.is_text_like() && dst.is_text_like()) {
            out.extend_from_slice(component);
            continue;
        }
        // `CHAR(n)` が絡む組（TABLE-31・Issue #1567）。保存形は n 文字へ空白詰めした値のため、
        // 型が異なる境界では末尾空白を除いて読み替える。
        let char_involved =
            matches!(src, ColumnType::Bpchar(_)) || matches!(dst, ColumnType::Bpchar(_));
        let text_side = |t: &ColumnType| t.is_text_like() || matches!(t, ColumnType::Bpchar(_));
        if char_involved && text_side(src) && text_side(dst) {
            if tag != src.unique_key_tag() {
                return Err("foreign key columns have incompatible key types");
            }
            if !recode_char_component(&mut out, payload, src, dst)? {
                return Ok(None);
            }
            continue;
        }
        let both_integer = src.integer_rank().is_some() && dst.integer_rank().is_some();
        if !both_integer || tag != src.unique_key_tag() {
            return Err("foreign key columns have incompatible key types");
        }
        let value: i64 = match src {
            ColumnType::SmallInt | ColumnType::Integer => {
                let raw: [u8; 4] = payload
                    .try_into()
                    .map_err(|_| "INTEGER key component has an unexpected length")?;
                i64::from(i32::from_be_bytes(raw))
            }
            _ => {
                let raw: [u8; 8] = payload
                    .try_into()
                    .map_err(|_| "BIGINT key component has an unexpected length")?;
                i64::from_be_bytes(raw)
            }
        };
        let scalar = match dst {
            ColumnType::SmallInt => match i16::try_from(value) {
                Ok(v) => ScalarRef::Integer(i32::from(v)),
                Err(_) => return Ok(None),
            },
            ColumnType::Integer => match i32::try_from(value) {
                Ok(v) => ScalarRef::Integer(v),
                Err(_) => return Ok(None),
            },
            _ => ScalarRef::BigInt(value),
        };
        push_canonical_component(&mut out, scalar)?;
    }
    if pos != key.len() {
        return Err("trailing bytes after the last canonical key component");
    }
    Ok(Some(out))
}

/// [`recode_key_for_types`] の `CHAR(n)` 成分の読み替え（TABLE-31・Issue #1567）。
/// 値を `dst` の表現で `out` へ追記して `Ok(true)`、`dst` に収まらず対応する値が構造的に
/// 存在し得ない場合は `Ok(false)`（`out` は呼び出し元が破棄する）。payload が UTF-8 で
/// なければ内部矛盾として `Err`（fail-closed）。
///
/// - 参照元が `CHAR` なら末尾の U+0020 を除く（`bpchar`→`text` 変換と同じ rtrim）。
/// - 参照先が `CHAR(m)` なら m 文字へ空白詰めする。m 文字を超える値、および詰め後が
///   [`crate::row_codec::MAX_TEXT_FIELD_LEN`] を超える値は保存できないため `Ok(false)`
///   （確保の前に検査する。DoS 防止）。
/// - `TEXT`／`VARCHAR` → `CHAR` は、末尾が U+0020 の値を `Ok(false)` にする。`bpchar`→`text`
///   は必ず rtrim するため、末尾空白を持つ親値に一致する `CHAR` の子は存在しない。この規則は
///   参照先（親）→参照元（子）の向きでだけ到達する前提（逆向きの組は
///   [`ColumnType::fk_types_compatible`] が宣言時と ALTER 時に拒否する）。
/// - `VARCHAR(k)` へ向かう値が k 文字を超えるときは `Ok(false)`。
fn recode_char_component(
    out: &mut Vec<u8>,
    payload: &[u8],
    src: &ColumnType,
    dst: &ColumnType,
) -> Result<bool, &'static str> {
    let text = std::str::from_utf8(payload).map_err(|_| "CHAR key component is not valid UTF-8")?;
    let src_char = matches!(src, ColumnType::Bpchar(_));
    let value = if src_char {
        text.trim_end_matches(' ')
    } else {
        text
    };
    let chars = value.chars().count();
    let pad = match dst {
        ColumnType::Bpchar(m) => {
            if !src_char && text.ends_with(' ') {
                return Ok(false);
            }
            let m = usize::try_from(*m).map_err(|_| "CHAR length overflow")?;
            if chars > m {
                return Ok(false);
            }
            m - chars
        }
        ColumnType::Varchar(Some(k)) => {
            let k = usize::try_from(*k).map_err(|_| "VARCHAR length overflow")?;
            if chars > k {
                return Ok(false);
            }
            0
        }
        _ => 0,
    };
    let total = value
        .len()
        .checked_add(pad)
        .ok_or("canonical key length overflow")?;
    let limit = usize::try_from(crate::row_codec::MAX_TEXT_FIELD_LEN).unwrap_or(usize::MAX);
    if total > limit {
        return Ok(false);
    }
    let total_u32 = u32::try_from(total).map_err(|_| "canonical key length overflow")?;
    out.push(ColumnType::Text.unique_key_tag());
    out.extend_from_slice(&total_u32.to_be_bytes());
    out.extend_from_slice(value.as_bytes());
    out.extend(std::iter::repeat_n(b' ', pad));
    Ok(true)
}

/// 1 個の `FOREIGN KEY` について、参照元列・参照先列の型の並びを保持し、
/// 境界をまたぐ正準キーの読み替え（[`recode_key_for_types`]）を提供する
/// （Issue #1402）。`id` 参照は参照元列の型でそのままエンコードされ参照先に
/// 型の概念がないため、常に恒等として扱う。
struct FkKeyRecoder<'a> {
    child: Vec<&'a ColumnType>,
    parent: Vec<&'a ColumnType>,
    identical: bool,
}

impl<'a> FkKeyRecoder<'a> {
    fn new(
        child_schema: &'a TableSchema,
        parent_schema: &'a TableSchema,
        fk: &ForeignKeyDef,
    ) -> Result<Self, TenantWriteError> {
        if fk.references_parent_pseudo_id(parent_schema) {
            return Ok(Self {
                child: Vec::new(),
                parent: Vec::new(),
                identical: true,
            });
        }
        let lookup = |schema: &'a TableSchema,
                      names: &[String]|
         -> Result<Vec<&'a ColumnType>, TenantWriteError> {
            names
                .iter()
                .map(|name| {
                    schema
                        .columns
                        .iter()
                        .find(|c| &c.name == name)
                        .map(|c| &c.ty)
                        .ok_or_else(|| internal("foreign key column not found in live schema"))
                })
                .collect()
        };
        let child = lookup(child_schema, fk.columns())?;
        let parent = lookup(parent_schema, fk.parent_columns())?;
        let identical = child == parent;
        Ok(Self {
            child,
            parent,
            identical,
        })
    }

    /// 参照元の型で作ったキーを参照先の型の表現へ読み替える。参照先の列に
    /// 収まらない値は `None`。
    fn child_to_parent(&self, key: Vec<u8>) -> Result<Option<Vec<u8>>, TenantWriteError> {
        if self.identical {
            return Ok(Some(key));
        }
        recode_key_for_types(&key, &self.child, &self.parent).map_err(internal)
    }

    /// 参照先の型で作ったキーを参照元の型の表現へ読み替える。参照元の列に
    /// 収まらない値は `None`（その値を持つ子行は存在し得ない）。
    fn parent_to_child(&self, key: Vec<u8>) -> Result<Option<Vec<u8>>, TenantWriteError> {
        if self.identical {
            return Ok(Some(key));
        }
        recode_key_for_types(&key, &self.parent, &self.child).map_err(internal)
    }

    /// 参照先の値（ON UPDATE CASCADE の新キー値）を参照元列の型へ合わせる。
    /// 参照元の列に収まらない値は fail-closed で `ForeignKeyViolation`
    /// （専用の `22003` variant は公開 enum の破壊的変更になるためスコープ外）。
    fn coerce_parent_values_to_child(
        &self,
        values: Vec<crate::row_codec::Value>,
    ) -> Result<Vec<crate::row_codec::Value>, TenantWriteError> {
        use crate::row_codec::Value;
        if self.identical {
            return Ok(values);
        }
        let parent_is_char: Vec<bool> = self
            .parent
            .iter()
            .map(|t| matches!(t, ColumnType::Bpchar(_)))
            .collect();
        values
            .into_iter()
            .zip(self.child.iter())
            .enumerate()
            .map(|(idx, (value, child_ty))| match (value, child_ty) {
                (Value::Integer(v), ColumnType::BigInt) => Ok(Value::BigInt(i64::from(v))),
                (Value::BigInt(v), ColumnType::Integer) => i32::try_from(v)
                    .map(Value::Integer)
                    .map_err(|_| TenantWriteError::ForeignKeyViolation),
                // 参照元が SMALLINT のとき `i16` に収まらない値は fail-closed（Issue #1560）。
                (Value::Integer(v), ColumnType::SmallInt) => i16::try_from(v)
                    .map(|v| Value::Integer(i32::from(v)))
                    .map_err(|_| TenantWriteError::ForeignKeyViolation),
                (Value::BigInt(v), ColumnType::SmallInt) => i16::try_from(v)
                    .map(|v| Value::Integer(i32::from(v)))
                    .map_err(|_| TenantWriteError::ForeignKeyViolation),
                // 参照元が `CHAR(n)` のとき、参照先の値を rtrim（参照先が `CHAR` の場合）して
                // n 文字へ空白詰めする（TABLE-31・Issue #1567）。n 文字に収まらない値・詰め後が
                // 上限を超える値は fail-closed で `ForeignKeyViolation`（PostgreSQL は 22001。
                // 専用 variant は公開 enum の破壊的変更になるためスコープ外・実装記録に明記）。
                (Value::Text(s), ColumnType::Bpchar(_)) => {
                    let limit =
                        usize::try_from(crate::row_codec::MAX_TEXT_FIELD_LEN).unwrap_or(usize::MAX);
                    let parent_char = parent_is_char.get(idx).copied().unwrap_or(false);
                    // `TEXT`／`VARCHAR` の参照先で末尾が空白の値は、`CHAR` の子と一致し得ない。
                    if !parent_char && s.ends_with(' ') {
                        return Err(TenantWriteError::ForeignKeyViolation);
                    }
                    let trimmed = if parent_char {
                        s.trim_end_matches(' ')
                    } else {
                        s.as_str()
                    };
                    crate::row_codec::fit_pad_char_length(child_ty, trimmed, limit)
                        .map(|padded| Value::Text(padded.into_owned()))
                        .map_err(|_| TenantWriteError::ForeignKeyViolation)
                }
                (other, _) => Ok(other),
            })
            .collect()
    }
}

/// 参照先テーブル `parent_table`（スキーマ `parent_schema`）の**同一テナントの
/// 全行**（可視性を問わない。RLS-10 (c)）に、`required` の値の組がすべて存在する
/// ことを確かめる（TABLE-17・TASK-205、Issue #907）。1 つでも欠ければ
/// [`TenantWriteError::ForeignKeyViolation`]。
///
/// `id` 参照（[`RequiredParentKeys::Ids`]）は物理キーの点照会（元から
/// テナントの行数に比例しない。`key_index.rs` の索引は使わない）。列参照
/// （[`RequiredParentKeys::Keys`]）は永続キー索引（`key_index.rs`、Issue #1071）
/// が登録済みなら索引照会だけで判定し、未登録なら
/// [`verify_required_parent_keys_by_scan`]（索引導入前からの全行走査）へ
/// フォールバックした上で [`crate::key_index::ensure_index_in_txn`] を呼び、
/// 以後の文から索引経路に切り替える（テナントごとに初回のみ**そのテナント
/// の行だけ**を 1 回走査する backfill。`key_index.rs` モジュールドキュメント
/// 参照）。
///
/// 照会・走査のキーはサーバー側導出テナント `tenant_id` の物理キー空間
/// （`(tenant_id, 0)..=(tenant_id, u64::MAX)`。TABLE-12）に閉じ、他テナントの
/// 行には一切触れない——他テナントだけが持つ値は「不在」と同じ結果になり、
/// 応答・処理経路のいずれにも他テナントの行の有無が現れない（RLS-9）。
#[allow(clippy::too_many_arguments)]
fn verify_required_parent_keys(
    write_txn: &redb::WriteTransaction,
    parent_table: &str,
    parent_schema: &TableSchema,
    child_schema: &TableSchema,
    fk: &ForeignKeyDef,
    tenant_id: &str,
    required: RequiredParentKeys,
    interruptible: bool,
    build: crate::key_index::Build,
) -> Result<(), TenantWriteError> {
    if required.is_empty() {
        return Ok(());
    }
    match required {
        RequiredParentKeys::Ids(ids) => {
            let row_table_name = crate::catalog::user_rows_table_name(parent_table);
            let row_table = match write_txn
                .open_table_logged(crate::catalog::user_rows_table_def(&row_table_name))
            {
                Ok(t) => t,
                // 参照先へまだ 1 行も挿入されていない（行ストア未作成）。必要な
                // 値の組が 1 つ以上あるため違反。
                Err(redb::TableError::TableDoesNotExist(_)) => {
                    return Err(TenantWriteError::ForeignKeyViolation)
                }
                Err(e) => {
                    return Err(TenantWriteError::from(crate::catalog::map_row_table_error(
                        e,
                    )))
                }
            };
            for id in ids {
                crate::interrupt::check_scan_at(interruptible, "constraint_scan_2")
                    .map_err(|r| TenantWriteError::Catalog(CatalogError::Interrupted(r)))?;
                if row_table
                    .get(parent_row_key_by_id_value(parent_schema, tenant_id, id)?)
                    .map_err(CatalogError::from)?
                    .is_none()
                {
                    return Err(TenantWriteError::ForeignKeyViolation);
                }
            }
            Ok(())
        }
        RequiredParentKeys::Keys(child_pending) => {
            // 参照元と参照先で列型が異なる組（Issue #1402）は、参照元の型で作った
            // キーを参照先の型へ読み替えてから照会する。参照先の列に収まらない値は
            // 参照先に存在し得ないため違反。
            let recoder = FkKeyRecoder::new(child_schema, parent_schema, fk)?;
            let mut pending: BTreeSet<Vec<u8>> = BTreeSet::new();
            for key in child_pending {
                crate::interrupt::check_scan_at(interruptible, "constraint_scan_3")
                    .map_err(|r| TenantWriteError::Catalog(CatalogError::Interrupted(r)))?;
                match recoder.child_to_parent(key)? {
                    Some(recoded) => {
                        pending.insert(recoded);
                    }
                    None => return Err(TenantWriteError::ForeignKeyViolation),
                }
            }
            let columns = fk.parent_columns().to_vec();
            match crate::key_index::all_keys_exist_in_txn_with(
                write_txn,
                parent_table,
                &columns,
                tenant_id,
                &pending,
                interruptible,
            )? {
                Some(()) => Ok(()),
                None => {
                    verify_required_parent_keys_by_scan(
                        write_txn,
                        parent_table,
                        parent_schema,
                        &columns,
                        tenant_id,
                        pending,
                        interruptible,
                    )?;
                    crate::key_index::ensure_index_in_txn_with(
                        write_txn,
                        parent_table,
                        parent_schema,
                        &columns,
                        tenant_id,
                        interruptible,
                        build,
                    )?;
                    Ok(())
                }
            }
        }
    }
}

/// [`verify_required_parent_keys`] の列参照分岐のフォールバック（永続キー索引が
/// まだ登録されていない場合に限り呼ぶ。索引導入前の唯一の判定方法だった
/// 全行走査をそのまま残す。Issue #1071 導入前の実装と同一のアルゴリズム）。
fn verify_required_parent_keys_by_scan(
    write_txn: &redb::WriteTransaction,
    parent_table: &str,
    parent_schema: &TableSchema,
    parent_columns: &[String],
    tenant_id: &str,
    mut pending: BTreeSet<Vec<u8>>,
    interruptible: bool,
) -> Result<(), TenantWriteError> {
    let row_table_name = crate::catalog::user_rows_table_name(parent_table);
    let row_table =
        match write_txn.open_table_logged(crate::catalog::user_rows_table_def(&row_table_name)) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => {
                return Err(TenantWriteError::ForeignKeyViolation)
            }
            Err(e) => {
                return Err(TenantWriteError::from(crate::catalog::map_row_table_error(
                    e,
                )))
            }
        };
    let mut indices = Vec::with_capacity(parent_columns.len());
    let mut mask = vec![false; parent_schema.columns.len()];
    for name in parent_columns {
        let idx = parent_schema
            .columns
            .iter()
            .position(|c| &c.name == name)
            .ok_or_else(|| internal("referenced column not found in parent schema"))?;
        if let Some(slot) = mask.get_mut(idx) {
            *slot = true;
        }
        indices.push(idx);
    }
    let key_spec = KeySpec::new(indices, NullPolicy::Skip);
    let range_start = std::ops::Bound::Included((tenant_id, 0u64));
    let range_end = std::ops::Bound::Included((tenant_id, u64::MAX));
    for entry in row_table
        .range::<(&str, u64)>((range_start, range_end))
        .map_err(CatalogError::from)?
    {
        // 文の期限・切断を確認するのは `ADD FOREIGN KEY` だけ（`interruptible`）。DML・COMMIT 時の検査は
        // Tx の時間の上限だけを見る。
        crate::interrupt::check_scan_at(interruptible, "constraint_scan_4")
            .map_err(|r| TenantWriteError::Catalog(CatalogError::Interrupted(r)))?;
        let (k, v) = entry.map_err(CatalogError::from)?;
        let (key_tenant, _id) = k.value();
        if key_tenant != tenant_id {
            // 閉区間により理論上到達しない（`enforce_unique_keys_in_txn` と
            // 同じ defense-in-depth）。
            break;
        }
        let values = decode_key_columns(parent_schema, &mask, v.value())?;
        if let Some(key) = key_bytes(&key_spec, &values).map_err(internal)? {
            pending.remove(&key);
            if pending.is_empty() {
                return Ok(());
            }
        }
    }
    Err(TenantWriteError::ForeignKeyViolation)
}

/// 参照先スキーマを取得する（自己参照は `None` を返し、呼び出し元が参照元
/// スキーマをそのまま使う）。参照先が存在しないのは `DROP TABLE` の依存検査
/// （`2BP01`）が防ぐ内部矛盾のため、`TableNotFound` を含めて内部エラーとして
/// fail-closed に拒否する。
fn parent_schema_for(
    write_txn: &redb::WriteTransaction,
    child_table: &str,
    fk: &ForeignKeyDef,
) -> Result<Option<TableSchema>, TenantWriteError> {
    if fk.parent_table() == child_table {
        return Ok(None);
    }
    crate::catalog::require_table_schema_write_any_identity(write_txn, fk.parent_table())
        .map(Some)
        .map_err(|e| match e {
            CatalogError::TableNotFound(_) => {
                internal("referenced table of a foreign key is missing")
            }
            other => TenantWriteError::from(other),
        })
}

/// `FOREIGN KEY` の参照元側の検査（[`enforce_row_constraints_in_txn`] から呼ばれる。
/// TABLE-17・TASK-205、Issue #907）。`written_ids` の各行を同一 write トランザクション
/// 内で読み戻し（書き込み後の最終値。UPSERT の `DO UPDATE`・`UPDATE` の SET 適用後・
/// SET で触れない既存値を含む）、各 `FOREIGN KEY` の値の組が参照先の同一テナント
/// 全行に存在することを確かめる。同一文・同一明示トランザクション内で先に書いた
/// 参照先の行（自己参照で同じ文が書いた行を含む）も redb の write トランザクションが
/// 自身の未 commit の書き込みを読めるため母集合に含まれる。`FOREIGN KEY` を宣言
/// しないテーブルは即座に成功する。`fk_mode` が `ImmediateOnly` のとき
/// `INITIALLY DEFERRED` の FK は検査対象から除く（COMMIT 時
/// [`enforce_deferred_foreign_keys_in_txn`] へ先送りする。TABLE-17・TASK-205、
/// Issue #1077）。
fn enforce_foreign_keys_in_txn(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    schema: &TableSchema,
    tenant_id: &str,
    written_ids: &[RowId],
    fk_mode: FkCheckMode,
) -> Result<(), TenantWriteError> {
    if schema.foreign_keys().is_empty() || written_ids.is_empty() {
        return Ok(());
    }
    let (specs, mask) = foreign_key_specs(schema)?;
    let specs: Vec<ForeignKeySpec<'_>> = specs
        .into_iter()
        .filter(|spec| fk_mode.includes(write_txn, table_name, spec.fk))
        .collect();
    if specs.is_empty() {
        return Ok(());
    }
    // 参照先スキーマを先に解決する（`Ids`／`Keys` の選択が親の行識別方式に依存するため。
    // 自己参照は `schema` を使う）。
    let parents: Vec<Option<TableSchema>> = specs
        .iter()
        .map(|spec| parent_schema_for(write_txn, table_name, spec.fk))
        .collect::<Result<_, _>>()?;
    let mut required: Vec<RequiredParentKeys> = specs
        .iter()
        .zip(parents.iter())
        .map(|(spec, parent)| RequiredParentKeys::new(spec.fk, parent.as_ref().unwrap_or(schema)))
        .collect();
    {
        let row_table_name = crate::catalog::user_rows_table_name(table_name);
        let row_table = write_txn
            .open_table_logged(crate::catalog::user_rows_table_def(&row_table_name))
            .map_err(crate::catalog::map_row_table_error)?;
        let written: BTreeSet<RowId> = written_ids.iter().copied().collect();
        for id in written {
            let Some(guard) = row_table
                .get(row_key(tenant_id, id))
                .map_err(CatalogError::from)?
            else {
                // 同一文内で後から削除された等、存在しない行は制約に違反し得ない
                // （`enforce_unique_keys_in_txn` と同じ扱い）。
                continue;
            };
            let values = decode_key_columns(schema, &mask, guard.value())?;
            for (spec, req) in specs.iter().zip(required.iter_mut()) {
                push_required_key(spec, &values, req)?;
            }
        }
    }
    for ((spec, req), parent) in specs.iter().zip(required).zip(parents.iter()) {
        verify_required_parent_keys(
            write_txn,
            spec.fk.parent_table(),
            parent.as_ref().unwrap_or(schema),
            schema,
            spec.fk,
            tenant_id,
            req,
            false,
            crate::key_index::Build::UnlessTooLarge,
        )?;
    }
    Ok(())
}

/// 参照先テーブルの行に加えた変更の種類（[`enforce_referencing_rows_in_txn`] の
/// 引数。TABLE-17・TASK-205、Issue #907）。変更が参照先キーに触れ得ない場合に
/// 検査を省くための情報であると同時に（Issue #1071 以降）、永続キー索引の
/// 差分をどう求めるかも表す。
#[derive(Clone, Copy)]
pub(crate) enum ReferencedRowsChange<'a> {
    /// 行の削除（単一行・述語つき `DELETE`・ファイル形 `INSERT` の旧行置換）。
    /// `ids` は実際に削除した行の id 集合。`id` を含むすべての参照先キーが
    /// 失われ得る。呼び出し元はまだこの id 集合を索引へ同期していない前提
    /// （本関数が内部で [`crate::key_index::sync_rows_in_txn`] を呼ぶ）。参照
    /// アクション（Issue #1076）を発火させる（[`Self::Truncated`] とは異なる）。
    Removed { ids: &'a [RowId] },
    /// 既存行の指定列（論理インデックス）のみの更新（`UPDATE ... SET`・UPSERT の
    /// `DO UPDATE SET`）。`id` は予約列で `SET` できないため失われない。`delta` は
    /// 呼び出し元が同じ id 集合に対して直前に呼んだ `enforce_row_constraints_in_txn`
    /// の戻り値をそのまま渡す契約（`key_index.rs` モジュールドキュメント参照。
    /// 二重に同期しない）。
    ColumnsUpdated {
        indices: &'a [usize],
        delta: &'a crate::key_index::KeyIndexDelta,
    },
    /// 既存行の全列置換（Rust API の `update_row`）。`id` は不変。`delta` の
    /// 契約は `ColumnsUpdated` と同じ。
    AllColumnsReplaced {
        delta: &'a crate::key_index::KeyIndexDelta,
    },
    /// `TRUNCATE`。このテナントの全行が失われる。個々の id・キー値は追跡せず、
    /// 呼び出し元が [`crate::key_index::clear_tenant_in_txn`] を未実行である前提
    /// で本関数が呼ぶ。PostgreSQL の `TRUNCATE` と同様に参照アクションを発火
    /// させない（`TRUNCATE ... CASCADE` も参照元の表を対象集合へ加えて空にするだけで、
    /// 参照アクションは発火しない。Issue #1644）。RESTRICT の拒否（`0A000`）は
    /// 呼び出し元がカタログ宣言から行う前段の判定で、ここでの事後検証は多層防御として
    /// 残す。事後検証（NO ACTION の背後保証）のみ行う。
    Truncated,
}

/// ON DELETE／ON UPDATE の連鎖（Issue #1076）が 1 文あたりに辿ってよい深さ
/// （元の文を 0 段目とする）。実装既定値であり spec 由来ではない（MySQL の
/// 15 段と同じ桁を採用）。
pub(crate) const MAX_REFERENTIAL_ACTION_DEPTH: u32 = 16;

/// ON DELETE／ON UPDATE の連鎖（Issue #1076）が 1 文あたりに削除・更新してよい
/// 自テナント所有の子行の総数（元の文が直接対象にした行は含まない）。実装既定値
/// であり spec 由来ではない。
pub(crate) const MAX_REFERENTIAL_ACTION_ROWS: u32 = 10_000;

/// ON UPDATE CASCADE／SET NULL／SET DEFAULT（Issue #1076）の連鎖起点となる、
/// 更新前の行の全列値（`row_codec::decode_scalar_columns` が返す論理列順）。
/// `tenant.rs` の各更新関数が、既存行を書き換える**前**に読み取った値を積む。
/// 参照先キー（主キー・UNIQUE 構成列）を含まない更新では、呼び出し元は捕捉を
/// 省いてよい（[`enforce_referencing_rows_in_txn`] は `None` を渡された場合、
/// ON UPDATE アクションを一切発火させない——事後検証〔NO ACTION 相当〕は
/// 引き続き行われる）。
#[derive(Default)]
pub(crate) struct UpdatedKeyPreImages {
    old_values: HashMap<RowId, Vec<crate::row_codec::Value>>,
}

impl UpdatedKeyPreImages {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 更新前の id `id` の全列値 `values` を記録する（`tenant.rs` の書き込み
    /// 関数が既存行を上書きする直前に呼ぶ契約）。
    ///
    /// 同じ `id` を同一文内で複数回記録しようとした場合は最初の呼び出しだけを残す。複数行 `UPSERT` の `UNIQUE` 対象で
    /// 複数の `VALUES` 行が同じ既存行に衝突すると、2 回目以降の呼び出しは
    /// 「1 回目の更新が反映された後」の中間状態を渡す——`collect_action_targets`
    /// の `ColumnsUpdated` 分岐はこの値を「文が始まる前」の旧キーとして使うため、
    /// 後勝ちで上書きすると本来の旧キーを失い、対象の子行を取り違える（見失う・
    /// 別のキーへ連鎖する）。最初の記録が唯一の真の文実行前スナップショットで
    /// あるため、以降の呼び出しは無視する。
    pub(crate) fn record(&mut self, id: RowId, values: Vec<crate::row_codec::Value>) {
        self.old_values.entry(id).or_insert(values);
    }
}

/// [`crate::row_codec::Value`] を一意キー判定と同じ正準バイト列の入力
/// （[`ScalarRef`]）へ変換する。`FOREIGN KEY` 列は
/// [`ColumnType::is_primary_key_allowed`] が許可する型（`Text`・`Integer`・
/// `BigInt`・`Boolean`・`Date`・`Timestamp`・`Uuid`・`Bytea`・`Enum`）に限られる
/// （`validate_foreign_keys` が宣言時に強制する）ため、それ以外の `Value`
/// variant（`Vector`・`Real`・`Double`・`Numeric`・`Json`・`Array`）は FK 列の値
/// としては現れないはずの内部不変条件であり `None` を返す（fail-closed。
/// 呼び出し元は NULL と同様に「キー無し」として扱う）。
fn value_as_scalar_ref(value: &crate::row_codec::Value) -> Option<ScalarRef<'_>> {
    use crate::row_codec::Value;
    match value {
        Value::Text(s) => Some(ScalarRef::Text(s)),
        Value::Integer(i) => Some(ScalarRef::Integer(*i)),
        Value::BigInt(i) => Some(ScalarRef::BigInt(*i)),
        Value::Bool(b) => Some(ScalarRef::Bool(*b)),
        Value::Date(d) => Some(ScalarRef::Date(*d)),
        Value::Timestamp(t) => Some(ScalarRef::Timestamp(*t)),
        Value::Uuid(u) => Some(ScalarRef::Uuid(*u)),
        Value::Bytes(b) => Some(ScalarRef::Bytes(b)),
        Value::Enum(s) => Some(ScalarRef::Enum(s)),
        Value::Null
        | Value::Vector(_)
        | Value::Real(_)
        | Value::Double(_)
        | Value::Array(_)
        | Value::Json(_)
        | Value::Time(_)
        | Value::TimestampTz(_)
        | Value::Interval(_)
        | Value::Bit(_)
        | Value::HalfVec(_)
        | Value::Int8Vec(_)
        | Value::SparseVec(_)
        | Value::Numeric(_) => None,
    }
}

/// 子テーブルの走査で集めた FK 参照元列の値ごとのキー（[`scan_child_fk_rows_for_keys`]）。
/// `id` 参照（[`ForeignKeyDef::references_parent_id`]）は物理キーの `id` 値、
/// それ以外は一意性検査と同じ正準キーバイト列で持つ。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ChildKey {
    Id(u64),
    Bytes(Vec<u8>),
}

/// `fk` の参照元列（`child_schema` 側）の値から [`ChildKey`] を組み立てる。
/// `by_pseudo_id` は親が疑似列 `id` を持つか（[`ForeignKeyDef::references_parent_pseudo_id`]）。
/// 採番方式の親（`id` は宣言した普通の列）は偽で、他の列参照 FK と同じバイト列キーになる（Issue #3180）。
/// いずれかの構成列が NULL の組は `None`（MATCH SIMPLE。参照アクションの対象外）。
fn child_key_from_values(
    by_pseudo_id: bool,
    indices: &[usize],
    values: &[Option<ScalarRef<'_>>],
) -> Result<Option<ChildKey>, TenantWriteError> {
    if by_pseudo_id {
        let &idx = indices
            .first()
            .ok_or_else(|| internal("id-referencing foreign key must have one column"))?;
        let id = match values.get(idx).and_then(|v| v.as_ref()) {
            None => return Ok(None),
            Some(ScalarRef::Integer(v)) => u64::try_from(*v).ok(),
            Some(ScalarRef::BigInt(v)) => u64::try_from(*v).ok(),
            Some(_) => {
                return Err(internal(
                    "id-referencing foreign key column has a non-integer value",
                ))
            }
        };
        Ok(id.map(ChildKey::Id))
    } else {
        let key_spec = KeySpec::new(indices.to_vec(), NullPolicy::Skip);
        Ok(key_bytes(&key_spec, values)
            .map_err(internal)?
            .map(ChildKey::Bytes))
    }
}

/// 子テーブル `child_schema` の同一テナントの全行（可視性を問わない。RLS-10 (c)）を
/// 走査し、`fk` の参照元列の値（非 NULL）ごとに一致する子行 id を集める
/// （Issue #1076。ON DELETE／ON UPDATE の対象特定・NO ACTION 事後検証のいずれの
/// 母集合も同一テナント全行である契約〔A9〕に従う）。
///
/// `wanted_keys` が `Some` の場合はその集合に含まれるキーの行だけを保持し、
/// それ以外の行は一致判定の直後に捨てる（キーには追加しない）。`None` の場合は
/// 全 distinct キーを保持する（`pre_images` を渡さないフォールバック専用。
/// どのキーが目的か呼び出し元が特定できない場合にのみ使う）。
///
/// いずれの場合も、走査中に一致件数が `remaining_budget`（呼び出し元が算出する
/// `MAX_REFERENTIAL_ACTION_ROWS` の残り枠）を超えた時点で走査を打ち切り
/// `TenantWriteError::ReferentialActionLimitExceeded`（`54000`）を返す
/// （収集完了を待たずに打ち切ることで、削除前キーと無関係に大きい子テーブルでも上限を超える分のメモリを確保しない）。
fn scan_child_fk_rows_for_keys(
    write_txn: &redb::WriteTransaction,
    child_schema: &TableSchema,
    fk: &ForeignKeyDef,
    tenant_id: &str,
    by_pseudo_id: bool,
    wanted_keys: Option<&HashSet<ChildKey>>,
    remaining_budget: u32,
) -> Result<HashMap<ChildKey, Vec<RowId>>, TenantWriteError> {
    let mut out: HashMap<ChildKey, Vec<RowId>> = HashMap::new();
    if wanted_keys.is_some_and(|w| w.is_empty()) {
        return Ok(out);
    }
    let mut indices = Vec::with_capacity(fk.columns().len());
    let mut mask = vec![false; child_schema.columns.len()];
    for name in fk.columns() {
        let idx = child_schema
            .columns
            .iter()
            .position(|c| &c.name == name)
            .ok_or_else(|| internal("foreign key column not found in live schema columns"))?;
        if let Some(slot) = mask.get_mut(idx) {
            *slot = true;
        }
        indices.push(idx);
    }
    let row_table_name = crate::catalog::user_rows_table_name(&child_schema.name);
    let row_table =
        match write_txn.open_table_logged(crate::catalog::user_rows_table_def(&row_table_name)) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(out),
            Err(e) => {
                return Err(TenantWriteError::from(crate::catalog::map_row_table_error(
                    e,
                )))
            }
        };
    let mut matched: u32 = 0;
    let range_start = std::ops::Bound::Included(row_key(tenant_id, RowId::from_index_raw(0)));
    let range_end = std::ops::Bound::Included(row_key(tenant_id, RowId::from_index_raw(u64::MAX)));
    for entry in row_table
        .range::<(&str, u64)>((range_start, range_end))
        .map_err(CatalogError::from)?
    {
        let (k, v) = entry.map_err(CatalogError::from)?;
        let (key_tenant, id) = split_row_key(k.value());
        if key_tenant != tenant_id {
            break;
        }
        let values = decode_key_columns(child_schema, &mask, v.value())?;
        let Some(key) = child_key_from_values(by_pseudo_id, &indices, &values)? else {
            continue;
        };
        if let Some(wanted) = wanted_keys {
            if !wanted.contains(&key) {
                continue;
            }
        }
        matched = matched
            .checked_add(1)
            .ok_or_else(|| internal("referential action row count overflow"))?;
        if matched > remaining_budget {
            return Err(TenantWriteError::ReferentialActionLimitExceeded);
        }
        out.entry(key).or_default().push(id);
    }
    Ok(out)
}

/// `ids` に該当する子テーブル `child_schema` の行の**現在**の全列値を読み取る。
/// `propagate_referential_actions` の Pass 1（対象特定。このテーブルへの Pass 2 の書き込みをまだ一切行っていない時点）
/// から呼ぶ契約。
///
/// 同じ子行を複数の `FOREIGN KEY` が対象にする場合（例: 一方が `ON DELETE
/// SET NULL`・他方が `ON DELETE CASCADE`）、Pass 2 で先に適用された FK の
/// 書き込みが後の FK の `apply_referential_action` が読む「現在の行」を
/// 変えてしまう。`apply_referential_action` は実際の書き込み（read-merge-write）
/// にはこの「現在の行」を正しく使う必要がある一方、孫段の連鎖対象特定
/// （`collect_action_targets` の `wanted_keys`）が使う pre-image は「今回の文が
/// 始まる前」の値でなければならない（先に適用された SET NULL／SET DEFAULT の
/// 結果を pre-image に取り込むと、孫が参照する本来の旧キーが失われ、連鎖されず
/// 残った孫行が事後検証の `NO ACTION` バックストップで `23503` になる）。この
/// 関数を Pass 1 で 1 回呼んで結果を保持し、Pass 2 の各 `apply_referential_action`
/// 呼び出しへ渡すことで、この 2 つの用途を安全に分離する。
///
/// 読み戻せない id（Pass 1 の時点で既に存在しない）は結果に含めない。
fn snapshot_child_rows_before_pass2(
    write_txn: &redb::WriteTransaction,
    child_schema: &TableSchema,
    tenant_id: &str,
    ids: impl Iterator<Item = RowId>,
) -> Result<HashMap<RowId, Vec<crate::row_codec::Value>>, TenantWriteError> {
    let mut out = HashMap::new();
    let row_table_name = crate::catalog::user_rows_table_name(&child_schema.name);
    let row_table =
        match write_txn.open_table_logged(crate::catalog::user_rows_table_def(&row_table_name)) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(out),
            Err(e) => {
                return Err(TenantWriteError::from(crate::catalog::map_row_table_error(
                    e,
                )))
            }
        };
    for id in ids {
        let Some(guard) = row_table
            .get(row_key(tenant_id, id))
            .map_err(CatalogError::from)?
        else {
            continue;
        };
        let existing = crate::storage::decode_row_for_key(tenant_id, id, guard.value())
            .map_err(TenantWriteError::Storage)?;
        // `guard`（`row_table` の不変借用）は `existing` がデータを複製済みの
        // ため、明示的な drop は不要（このスコープ内で `row_table` への可変
        // 借用を行わないため、借用チェッカ上も問題ない）。
        let values = crate::row_codec::decode_scalar_columns(child_schema, &existing.metadata)
            .map_err(|e| CatalogError::Invalid(e.to_string()))?;
        out.insert(id, values);
    }
    Ok(out)
}

/// 再帰の内部で親から子へ渡す、所有版の変更表現（[`ReferencedRowsChange`] は
/// 借用スライスを持つため再帰境界をまたげない。Issue #1076）。
enum PropagatedChange {
    Removed,
    ColumnsUpdated(Vec<usize>),
}

impl PropagatedChange {
    fn from_public(change: ReferencedRowsChange<'_>, schema: &TableSchema) -> Option<Self> {
        match change {
            ReferencedRowsChange::Removed { .. } => Some(PropagatedChange::Removed),
            ReferencedRowsChange::ColumnsUpdated { indices, .. } => {
                Some(PropagatedChange::ColumnsUpdated(indices.to_vec()))
            }
            ReferencedRowsChange::AllColumnsReplaced { .. } => Some(
                PropagatedChange::ColumnsUpdated((0..schema.columns.len()).collect()),
            ),
            // TRUNCATE は参照アクションを発火させない（A4）。
            ReferencedRowsChange::Truncated => None,
        }
    }
}

/// 連鎖で変更した表 1 件分の記録（事後検証の入力）。
struct TouchedTable {
    name: String,
    schema: TableSchema,
    /// 変更の種別。親側 `RESTRICT` の即時検査の判定に使う。
    event: ParentEvent,
    /// 変更前の行（物理 id と全列値）。`RESTRICT` で即時検査へ倒す FK を、失われ得たキーだけに絞る。
    old_rows: Vec<(RowId, Vec<crate::row_codec::Value>)>,
}

/// 連鎖の適用中に積み上げる状態（Issue #1076）。深さ・行数の上限判定と、
/// 事後検証（連鎖で変更した各テーブルの [`verify_no_action_backstop_by_scan`]）を
/// 後で行う対象テーブルの記録を兼ねる。
struct ActionState<'r, 'w> {
    rows_budget_used: u32,
    /// 連鎖で変更した表の一覧（事後検証対象。重複しうる）。
    touched: Vec<TouchedTable>,
    /// 子表のトリガの発火文脈（トリガ経路だけ `Some`。Issue #3284）。
    child: Option<&'w ChildTriggers<'r, 'w>>,
    /// 子表の AFTER ROW の待ち行列（連鎖・事後検証の後に適用順で発火する）。
    after_queue: Vec<referential_triggers::QueuedAfter>,
    /// 現在の連鎖の枝で、祖先の段のうち子表のトリガを発火した段の数（`trigger_limits` の入れ子の深さ。
    /// 兄弟の枝の発火は数えない。枝ごとに再帰の前後で設定・復元する）。
    branch_depth: usize,
}

/// 参照アクションが書き換える子行ごとにトリガを発火するための文脈（Issue #3284）。親の UPDATE／DELETE の
/// トリガ経路（`tenant/trigger_dml.rs`）だけが渡し、それ以外の呼び出し元は `None`（従来どおり子表の
/// トリガは発火しない。トリガのある子表への結線の無い経路は計画の段で `0A000`）。
pub(crate) struct ChildTriggers<'r, 'w> {
    /// 発火に使う通過証（親の計画が持つもの）。
    pub(crate) runtime: &'r crate::trigger::TriggerRuntime<'r>,
    /// トリガ本体の書き込みの窓口（呼び出しテナントの文脈を借用している）。
    pub(crate) writes: &'w crate::trigger::write_handle::TriggerWriteHandle<'w>,
}

mod referential_triggers;

/// 参照元テーブル `child_schema` の `id`-参照 FK 1 列の [`ColumnType`] を返す
/// （`id_key_bytes`／`parent_id_key_bytes` が物理 `id` 値をその型で正準
/// エンコードするために必要）。`validate_foreign_keys` は `id` 参照の参照元列を
/// 単一列に限るため、`columns` が 1 要素でない・列が見つからないのは内部矛盾。
fn single_referencing_column_type<'a>(
    child_schema: &'a TableSchema,
    columns: &[String],
) -> Result<&'a ColumnType, TenantWriteError> {
    let [name] = columns else {
        return Err(internal("id-referencing foreign key must have one column"));
    };
    child_schema
        .columns
        .iter()
        .find(|c| &c.name == name)
        .map(|c| &c.ty)
        .ok_or_else(|| internal("foreign key column not found in live schema columns"))
}

/// [`enforce_referencing_rows_in_txn`] の索引未登録時のフォールバックと、
/// [`enforce_deferred_foreign_keys_in_txn`]（COMMIT 時の遅延検査。事後状態の
/// 全件検証のため索引を使わず常にこの経路を通る）・
/// [`verify_no_action_backstop_by_scan`]（参照アクション連鎖で変更した各テーブルの
/// 事後検証。個別の索引差分を追跡していないため常にこの経路を通る）の
/// いずれもが呼ぶ唯一の実装（永続キー索引導入〔Issue #1071〕前と同一の
/// アルゴリズム。挙動を複数箇所で重複させない）。参照元 `child_schema` の
/// **同一テナントの全行**（可視性を問わない。RLS-10 (c)）を走査して `fk` が
/// 要求する値の組を集め、変更後の参照先 `table_name`（スキーマ `schema`）に
/// すべて存在することを [`verify_required_parent_keys`] で確かめる（親側は
/// 同関数経由で索引登録済みなら索引照会になる）。
fn enforce_referencing_rows_by_scan_for_fk(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    schema: &TableSchema,
    child_schema: &TableSchema,
    fk: &ForeignKeyDef,
    tenant_id: &str,
    interruptible: bool,
) -> Result<(), TenantWriteError> {
    enforce_referencing_rows_by_scan_scoped(
        write_txn,
        table_name,
        schema,
        child_schema,
        fk,
        tenant_id,
        interruptible,
        None,
    )
}

/// 連鎖で参照先の表から失われ得たキー（旧値）。`RESTRICT` で即時検査へ倒す FK の事後検証を、
/// 連鎖と無関係な（遅延中の）未解決の子行へ広げないための絞り込みに使う。
enum LostParentKeys {
    /// 疑似列 `id` 参照 FK。変更された親行の物理 id。
    Ids(BTreeSet<u64>),
    /// 列参照 FK。変更された親行の参照先列の旧値（親の型の正準キーバイト列）。
    Keys(BTreeSet<Vec<u8>>),
}

/// [`enforce_referencing_rows_by_scan_for_fk`] の本体。`scope` が `Some` のときは、
/// 子行のうち参照キーが `scope`（連鎖で失われ得たキー）に一致するものだけを検証対象にする。
#[allow(clippy::too_many_arguments)]
fn enforce_referencing_rows_by_scan_scoped(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    schema: &TableSchema,
    child_schema: &TableSchema,
    fk: &ForeignKeyDef,
    tenant_id: &str,
    interruptible: bool,
    scope: Option<&LostParentKeys>,
) -> Result<(), TenantWriteError> {
    let recoder = match scope {
        Some(LostParentKeys::Keys(_)) => Some(FkKeyRecoder::new(child_schema, schema, fk)?),
        _ => None,
    };
    let (specs, mask) = foreign_key_specs(child_schema)?;
    let Some(spec) = specs.iter().find(|s| s.fk == fk) else {
        return Err(internal(
            "referencing foreign key not found in child schema",
        ));
    };
    let mut required = RequiredParentKeys::new(fk, schema);
    {
        let row_table_name = crate::catalog::user_rows_table_name(&child_schema.name);
        let row_table = match write_txn
            .open_table_logged(crate::catalog::user_rows_table_def(&row_table_name))
        {
            Ok(t) => t,
            // 参照元へまだ 1 行も挿入されていない（行ストア未作成）。
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(()),
            Err(e) => {
                return Err(TenantWriteError::from(crate::catalog::map_row_table_error(
                    e,
                )))
            }
        };
        let range_start = std::ops::Bound::Included((tenant_id, 0u64));
        let range_end = std::ops::Bound::Included((tenant_id, u64::MAX));
        for entry in row_table
            .range::<(&str, u64)>((range_start, range_end))
            .map_err(CatalogError::from)?
        {
            // 文の期限・切断を確認するのは `ADD FOREIGN KEY` の全行検証だけ（`interruptible`）。COMMIT 時の検査と
            // 親側の削除検査は Tx の時間の上限だけを見る。どちらも commit 前の `Err` で副作用は無い。
            crate::interrupt::check_scan_at(interruptible, "constraint_scan_5")
                .map_err(|r| TenantWriteError::Catalog(CatalogError::Interrupted(r)))?;
            let (k, v) = entry.map_err(CatalogError::from)?;
            let (key_tenant, _id) = k.value();
            if key_tenant != tenant_id {
                break;
            }
            let values = decode_key_columns(child_schema, &mask, v.value())?;
            let Some(lost) = scope else {
                push_required_key(spec, &values, &mut required)?;
                continue;
            };
            // 絞り込み: 連鎖で失われ得たキーを参照する子行だけを検証する。MATCH FULL の部分 NULL など
            // 連鎖と無関係な行の違反は、その行自身の遅延検査（COMMIT 時）に委ねる。
            let mut one = RequiredParentKeys::new(fk, schema);
            match push_required_key(spec, &values, &mut one) {
                Ok(()) => {}
                Err(TenantWriteError::ForeignKeyViolation) => continue,
                Err(e) => return Err(e),
            }
            match (one, lost, &mut required) {
                (
                    RequiredParentKeys::Ids(ids),
                    LostParentKeys::Ids(lost_ids),
                    RequiredParentKeys::Ids(req),
                ) => req.extend(ids.into_iter().filter(|i| lost_ids.contains(i))),
                (
                    RequiredParentKeys::Keys(keys),
                    LostParentKeys::Keys(lost_keys),
                    RequiredParentKeys::Keys(req),
                ) => {
                    let Some(recoder) = recoder.as_ref() else {
                        return Err(internal("key recoder missing for scoped foreign key scan"));
                    };
                    for key in keys {
                        if let Some(parent_key) = recoder.child_to_parent(key.clone())? {
                            if lost_keys.contains(&parent_key) {
                                req.insert(key);
                            }
                        }
                    }
                }
                _ => return Err(internal("scoped foreign key scan kind mismatch")),
            }
        }
    }
    verify_required_parent_keys(
        write_txn,
        table_name,
        schema,
        child_schema,
        fk,
        tenant_id,
        required,
        interruptible,
        // `interruptible` が真なのは DDL の全行検証だけ（上限に当たる DDL は失敗のままにする）。
        if interruptible {
            crate::key_index::Build::Required
        } else {
            crate::key_index::Build::UnlessTooLarge
        },
    )
}

/// `ALTER TABLE ... ADD [CONSTRAINT <name>] FOREIGN KEY`
/// （[`crate::catalog::Storage::alter_table_add_foreign_key`]。TABLE-22・
/// TASK-233、Issue #1069）が名前確定・参照先解決を終えた新しい FK 宣言 `fk`
/// を、対象テーブルの write トランザクション内で既存行に対して検証する唯一の
/// 実装。判定母集合はテナントごとに独立し（RLS-9・RLS-10 (c)）、あるテナントの
/// 子行はそのテナントの親行だけで満たされることを要求する——他テナントの
/// 孤児行があっても対象外（全テナント検証であり、可視性を問わない全行が対象）。
/// 1 行でも違反があれば副作用ゼロで `Err(TenantWriteError::ForeignKeyViolation)`
/// を返し、呼び出し元は write_txn を commit しない（fail-closed）。
///
/// `fk` は**更新後の子スキーマ `child_schema.foreign_keys` に実際に含まれる
/// インスタンスそのもの**を渡すこと（[`enforce_referencing_rows_by_scan_for_fk`]
/// は `foreign_key_specs(child_schema)` から `==`（名前を含む完全一致。
/// `ForeignKeyDef` の `PartialEq` 導出）で対応する仕様を探すため、パース直後の
/// 未解決・未命名インスタンスを渡すと「見つからない」内部エラーになる）。
///
/// テナント集合は子の行ストアを 1 回走査して求める（上限は設けない。設計
/// `alter_table_add_unique_constraint` と同じトレードオフ——全テナントの全行
/// 走査は DDL 級のコストとして許容する）。行ストア未作成（既存行 0 件）は
/// 検査対象なしとして即座に成功する。
pub(crate) fn verify_new_foreign_key_all_tenants_in_txn(
    write_txn: &redb::WriteTransaction,
    parent_table: &str,
    parent_schema: &TableSchema,
    child_schema: &TableSchema,
    fk: &ForeignKeyDef,
) -> Result<(), TenantWriteError> {
    let mut tenants: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    {
        let row_table_name = crate::catalog::user_rows_table_name(&child_schema.name);
        let row_table = match write_txn
            .open_table_logged(crate::catalog::user_rows_table_def(&row_table_name))
        {
            Ok(t) => t,
            // 参照元へまだ 1 行も挿入されていない（行ストア未作成）。
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(()),
            Err(e) => {
                return Err(TenantWriteError::from(crate::catalog::map_row_table_error(
                    e,
                )))
            }
        };
        for entry in row_table.iter().map_err(CatalogError::from)? {
            // Issue #3552: テナント集合の収集（全行走査）でも期限・切断検出を確認する（commit 前の `Err`）。
            crate::interrupt::check_reason_at("constraint_scan_6")
                .map_err(|r| TenantWriteError::Catalog(CatalogError::Interrupted(r)))?;
            let (k, _v) = entry.map_err(CatalogError::from)?;
            let (tenant, _id) = k.value();
            tenants.insert(tenant.to_string());
        }
        // `row_table` のハンドルはこのブロックを抜けると解放される
        // （`enforce_referencing_rows_by_scan_for_fk` が自己参照〔`parent_table
        // == child_schema.name`〕で同じテーブルを開き直すため、`redb` の
        // `TableAlreadyOpen` を避ける。モジュール doc・
        // `verify_new_foreign_key_all_tenants_in_txn` の呼び出し元
        // ドキュメント参照）。
    }
    for tenant_id in &tenants {
        enforce_referencing_rows_by_scan_for_fk(
            write_txn,
            parent_table,
            parent_schema,
            child_schema,
            fk,
            tenant_id,
            true,
        )?;
    }
    // 最後のテナントの検証の後も、成功を返す前に期限・切断を確認する（Issue #3552。粗い境界の即時確認）。
    crate::interrupt::check_now_at("fk_verify_final")
        .map_err(|r| TenantWriteError::Catalog(CatalogError::Interrupted(r)))?;
    Ok(())
}

/// `table_name`（スキーマ `schema`）を親とする各 `FOREIGN KEY`（`id` 参照は索引を使わない点照会のため除く）について、
/// 参照先列（`fk.parent_columns()`）の索引をテナント `tenant_id` の現在（まだ何も削除していない）状態から
/// [`crate::key_index::ensure_index_in_txn`] で前もって backfill・登録する。直後の物理削除が登録済み索引への
/// `sync_rows_in_txn` として扱われ、削除行の旧キーが pre-image として `lost` に反映される。登録済みなら冪等でコストゼロ。
///
/// 呼び出し契約: 同一 write_txn 内で `table_name` の既存行を物理削除してから新規行の子側 FK 検査
/// （[`enforce_row_constraints_in_txn`]）と [`enforce_referencing_rows_in_txn`] を呼ぶ呼び出し元（ファイル形置換等）は、
/// 旧行の物理削除より前に呼ぶ。省くと自己参照 `FOREIGN KEY` で、未登録の親列索引の初回 backfill が削除後の状態を見て
/// 旧キーが pre-image に現れず、他の子行が参照していても検査をすり抜ける。旧行を削除しない呼び出し元では不要。
pub(crate) fn prepare_referenced_key_indexes_in_txn(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    schema: &TableSchema,
    tenant_id: &str,
) -> Result<(), TenantWriteError> {
    let referencing = crate::catalog::referencing_foreign_keys_in_txn(write_txn, table_name)?;
    for (_child_schema, fk) in &referencing {
        if fk.references_parent_pseudo_id(schema) {
            continue;
        }
        crate::key_index::ensure_index_in_txn(
            write_txn,
            table_name,
            schema,
            fk.parent_columns(),
            tenant_id,
        )?;
    }
    Ok(())
}

/// `FOREIGN KEY` の参照先側の検査（TABLE-17・TASK-205）。テーブル `table_name`（スキーマ `schema`）の行を削除・更新した
/// write トランザクション内で、行の変更・台帳記録の後・commit の前に呼ぶ（参照元側と同じ検査点・同じ順序。
/// `operation_id` の再送判定〔`23505`／`22023`〕が本検査より優先される）。
///
/// 実行順序:
/// 1. 参照アクション（`CASCADE`・`SET NULL`・`SET DEFAULT`）を連鎖的にすべて適用する。
/// 2. 元のテーブルを参照する各 `FOREIGN KEY` を永続キー索引（`key_index.rs`）で事後検証する。索引が未登録の子・FK は
///    [`enforce_referencing_rows_by_scan_for_fk`]（全行走査）にフォールバックし、成功後に索引を構築する。
/// 3. 連鎖で変更した各テーブルを参照する全 FK を、索引を使わない全行走査（[`verify_no_action_backstop_by_scan`]）で
///    事後検証する。アクション適用にバグがあっても、最終状態で整合しなければ `23503` で拒否する（fail-closed）。
///
/// - エラー: 違反は [`TenantWriteError::ForeignKeyViolation`]（呼び出し元は `write_txn` を commit しない）。
/// - `pre_images`: ON UPDATE アクションの起点（更新前のキー値）。`None`（または `change` が `Removed`／`Truncated`）
///   なら ON UPDATE アクションを発火させない。
/// - テナント境界: 連鎖の走査・変更はサーバー側導出テナント `tenant_id` の物理キー範囲に閉じ、他テナントの行は
///   読み書きしない（RLS-9・RLS-10 (c)。テナント所有の不可視行は対象に含む）。
/// - 上限: 連鎖の深さ・総行数が [`MAX_REFERENTIAL_ACTION_DEPTH`]・[`MAX_REFERENTIAL_ACTION_ROWS`] を超えたら
///   [`TenantWriteError::ReferentialActionLimitExceeded`]（副作用ゼロ。適用前に判定）。
/// - `fk_mode` が `ImmediateOnly` のとき、実効モードが遅延の FK は除き、COMMIT 時の [`enforce_deferred_foreign_keys_in_txn`] へ先送りする。
///   ただし親側でそのイベントの側が `RESTRICT` の FK は除かない（常に文単位）。
/// - 先に `table_name` の行を物理削除する呼び出し元は、その前に [`prepare_referenced_key_indexes_in_txn`] を呼ぶ。
pub(crate) fn enforce_referencing_rows_in_txn(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    schema: &TableSchema,
    tenant_id: &str,
    change: ReferencedRowsChange<'_>,
    pre_images: Option<&UpdatedKeyPreImages>,
    fk_mode: FkCheckMode,
) -> Result<(), TenantWriteError> {
    enforce_referencing_rows_with_triggers_in_txn(
        write_txn, table_name, schema, tenant_id, change, pre_images, fk_mode, None,
    )
}

/// [`enforce_referencing_rows_in_txn`] の子表トリガ付き版（Issue #3284）。`child_triggers` が `Some` で、
/// 参照アクションが書き換える子表に該当イベントの ROW トリガがあれば、子行ごとに BEFORE を発火して
/// （書き換え・`NULL` によるスキップ）書き込み、AFTER は連鎖と事後検証がすべて済んだ後に適用順で発火する。
/// `NULL` で子行が残ると事後検証が `23503` で文全体を取り消す（fail-closed）。`None` は従来と同一。
/// 呼び出し元は `tenant/trigger_dml.rs` の UPDATE／DELETE のトリガ経路だけ（行ストアのハンドルを開かずに呼ぶ）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn enforce_referencing_rows_with_triggers_in_txn(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    schema: &TableSchema,
    tenant_id: &str,
    change: ReferencedRowsChange<'_>,
    pre_images: Option<&UpdatedKeyPreImages>,
    fk_mode: FkCheckMode,
    child_triggers: Option<&ChildTriggers<'_, '_>>,
) -> Result<(), TenantWriteError> {
    let is_key_column = |name: &str| -> bool {
        schema
            .primary_key()
            .is_some_and(|pk| pk.iter().any(|c| c == name))
            || schema
                .unique_constraints()
                .iter()
                .any(|u| u.columns().iter().any(|c| c == name))
    };
    // Removed／Truncated は自ら同期・消去して差分を求める。ColumnsUpdated／
    // AllColumnsReplaced は呼び出し元が既に計算した差分を再利用する契約
    // （二重同期すると変化を検出できなくなる。`ReferencedRowsChange`
    // ドキュメント参照）。
    let synced;
    let (delta, updated_names): (&crate::key_index::KeyIndexDelta, Option<Vec<&str>>) = match change
    {
        ReferencedRowsChange::Removed { ids } => {
            synced =
                crate::key_index::sync_rows_in_txn(write_txn, table_name, schema, tenant_id, ids)?;
            (&synced, None)
        }
        ReferencedRowsChange::Truncated => {
            synced = crate::key_index::clear_tenant_in_txn(write_txn, table_name, tenant_id)?;
            (&synced, None)
        }
        ReferencedRowsChange::ColumnsUpdated { indices, delta } => {
            let names = indices
                .iter()
                .filter_map(|&i| schema.columns.get(i).map(|c| c.name.as_str()))
                .collect();
            (delta, Some(names))
        }
        ReferencedRowsChange::AllColumnsReplaced { delta } => {
            let names = schema.columns.iter().map(|c| c.name.as_str()).collect();
            (delta, Some(names))
        }
    };
    if let Some(names) = &updated_names {
        if !names.iter().any(|n| is_key_column(n)) {
            return Ok(());
        }
    }

    // (1) 参照アクション（Issue #1076）を先にすべて適用し、子テーブルを修復
    // してから (2)(3) の事後検証を行う（実行順序ドキュメント参照。先に検証
    // すると、アクションで解消されるはずの一時的な参照違反を誤検出する）。
    let mut state = ActionState {
        rows_budget_used: 0,
        touched: Vec::new(),
        child: child_triggers,
        after_queue: Vec::new(),
        branch_depth: 0,
    };
    if let Some(propagated) = PropagatedChange::from_public(change, schema) {
        propagate_referential_actions(
            write_txn, table_name, schema, tenant_id, propagated, pre_images, fk_mode, 0,
            &mut state,
        )?;
    }

    // (2) 元のテーブルの事後検証（永続キー索引ベース。Issue #1071）。
    let referencing = crate::catalog::referencing_foreign_keys_in_txn(write_txn, table_name)?;
    for (child_schema, fk) in &referencing {
        if let Some(names) = &updated_names {
            // 疑似列 `id` 参照は更新で失われない。採番方式の親の `id` を含む列参照は、
            // 参照先列のいずれかが今回更新された列に含まれる場合のみ検査する
            // （Issue #3179。採番方式の `id` 更新は孤児化し得るため素通りさせない）。
            if fk.references_parent_pseudo_id(schema)
                || !fk
                    .parent_columns()
                    .iter()
                    .any(|c| names.contains(&c.as_str()))
            {
                continue;
            }
        }
        let parent_event = match change {
            ReferencedRowsChange::Removed { .. } | ReferencedRowsChange::Truncated => {
                ParentEvent::Delete
            }
            ReferencedRowsChange::ColumnsUpdated { .. }
            | ReferencedRowsChange::AllColumnsReplaced { .. } => ParentEvent::Update,
        };
        if !fk_mode.includes_parent_side(write_txn, &child_schema.name, fk, parent_event) {
            continue;
        }
        let child_columns = fk.columns().to_vec();
        let is_self_reference = child_schema.name == *table_name;

        let outcome: Option<()> = if matches!(change, ReferencedRowsChange::Truncated) {
            if is_self_reference {
                // `clear_tenant_in_txn(table_name, ..)` は自己参照分の索引も
                // 同じ登録簿エントリ（table = table_name）として既に消去済み
                // であり、かつ `TRUNCATE` は本関数の呼び出し前に対象テナントの
                // 全行を物理削除済み（`tenant::truncate_tables_unchecked`）
                // のため、参照元行自体がこのテナントに 1 件も残り得ない。
                Some(())
            } else {
                crate::key_index::none_referenced_for_tenant_in_txn(
                    write_txn,
                    &child_schema.name,
                    &child_columns,
                    tenant_id,
                )?
            }
        } else if fk.references_parent_pseudo_id(schema) {
            // 疑似列 `id` 参照は `Removed` のときだけ失われ得る（`ColumnsUpdated`／
            // `AllColumnsReplaced` は上の `updated_names` ガードで既に除外済み）。
            // 採番方式の親の `id` は普通の列なので本分岐へ来ず、後続の列参照経路
            // （キー索引・走査）で処理される（Issue #3180）。仮に到達しても
            // `referenced_id_value_of_removed_row` が 0A000 で拒否する（多層防御）。
            let ReferencedRowsChange::Removed { ids } = change else {
                continue;
            };
            let child_col_ty = single_referencing_column_type(child_schema, &child_columns)?;
            let mut lost_ids: BTreeSet<Vec<u8>> = BTreeSet::new();
            for &rowid in ids {
                let id_value = referenced_id_value_of_removed_row(schema, rowid)?;
                if let Some(bytes) = crate::key_index::parent_id_key_bytes(child_col_ty, id_value)?
                {
                    lost_ids.insert(bytes);
                }
            }
            if lost_ids.is_empty() {
                Some(())
            } else {
                crate::key_index::none_referenced_in_txn(
                    write_txn,
                    &child_schema.name,
                    &child_columns,
                    tenant_id,
                    &lost_ids,
                )?
            }
        } else if !delta.is_registered(fk.parent_columns()) {
            // 索引が未登録（旧 DB・初回参照）の場合、`lost_keys` の空集合は
            // 「変化なし」ではなく「追跡対象外」を意味し得る。誤って
            // 「検査不要」と判定すると fail-open になるため、`None` を返して
            // 呼び出し元の全行走査フォールバックへ委ねる（Issue #1071 レビュー
            // 指摘・docs/design/foreign-key.md 参照）。
            None
        } else {
            let lost_parent = delta.lost_keys(fk.parent_columns());
            // 失われたキーは参照先の型の表現。子の索引は子の型で作られているため、
            // 列型が異なる組（Issue #1402）は子の型へ読み替えて照会する（読み替えを
            // 省くと型タグ違いで一致せず、参照中の親行の削除が通る fail-open）。
            // 子の列に収まらない値は子行が持ち得ないため捨てる。
            let recoder = FkKeyRecoder::new(child_schema, schema, fk)?;
            let mut lost: BTreeSet<Vec<u8>> = BTreeSet::new();
            for key in lost_parent {
                if let Some(recoded) = recoder.parent_to_child(key)? {
                    lost.insert(recoded);
                }
            }
            if lost.is_empty() {
                Some(())
            } else {
                crate::key_index::none_referenced_in_txn(
                    write_txn,
                    &child_schema.name,
                    &child_columns,
                    tenant_id,
                    &lost,
                )?
            }
        };

        match outcome {
            Some(()) => {}
            None => {
                enforce_referencing_rows_by_scan_for_fk(
                    write_txn,
                    table_name,
                    schema,
                    child_schema,
                    fk,
                    tenant_id,
                    false,
                )?;
                crate::key_index::ensure_index_in_txn(
                    write_txn,
                    &child_schema.name,
                    child_schema,
                    &child_columns,
                    tenant_id,
                )?;
                // 列参照 FK でこの分岐へ来る主因は `table_name`（親）自身の
                // 参照先列索引が未登録であること（`delta.is_registered` が
                // 偽）。子側索引だけを構築すると、次回以降も同じ FK の親側判定は
                // 毎回この未登録分岐へ落ち続け、`sync_rows_in_txn` が計算する
                // `delta` が「登録済み」を報告できないまま全行走査を繰り返す
                // ——索引化（Issue #1071）の計算量改善効果が得られない。親側の索引も同じテナントの現在状態
                // から backfill・登録し、以後 `table_name` 自身への書き込みが
                // 索引経路へ切り替わるようにする（`id` 参照は索引を使わない
                // 物理キー点照会のため対象外。この分岐に `id` 参照が来るのは
                // `Truncated` 経由のみで、その場合の判定はここではなく
                // 上の `if fk.references_parent_id()` 分岐が別に処理する）。
                if !fk.references_parent_pseudo_id(schema) {
                    crate::key_index::ensure_index_in_txn(
                        write_txn,
                        table_name,
                        schema,
                        fk.parent_columns(),
                        tenant_id,
                    )?;
                }
            }
        }
    }

    // (3) 連鎖で変更した各テーブルの事後検証（索引を使わない全行走査。重複する
    // テーブルへの再検証は無駄だが安全側であり、連鎖の総行数は上限で有界なため
    // 許容する）。
    for touched in &state.touched {
        verify_no_action_backstop_by_scan(write_txn, touched, tenant_id, fk_mode)?;
    }
    // 子表の AFTER ROW（Issue #3284）。連鎖・事後検証がすべて済んだ後に適用順で発火する。
    referential_triggers::flush_after(&mut state)?;
    Ok(())
}

/// [`enforce_referencing_rows_in_txn`] が参照アクション連鎖（Issue #1076）で
/// 変更した各テーブル（`ActionState::touched`）向けの事後検証。連鎖で変更した
/// 行は個別テーブルごとの永続キー索引差分（[`crate::key_index::KeyIndexDelta`]）
/// を追跡していないため、索引を使わず [`enforce_referencing_rows_by_scan_for_fk`]
/// （索引導入前と同じ全行走査）で検証する（索引化は元の直接変更テーブルの検査
/// に限る〔Issue #1071〕。連鎖テーブルの索引化は後続課題）。`fk_mode` が
/// `ImmediateOnly` のとき `INITIALLY DEFERRED` の FK は検査対象から除く。
fn verify_no_action_backstop_by_scan(
    write_txn: &redb::WriteTransaction,
    touched: &TouchedTable,
    tenant_id: &str,
    fk_mode: FkCheckMode,
) -> Result<(), TenantWriteError> {
    let table_name = touched.name.as_str();
    let schema = &touched.schema;
    let referencing = crate::catalog::referencing_foreign_keys_in_txn(write_txn, table_name)?;
    for (child_schema, fk) in &referencing {
        if fk_mode.includes(write_txn, &child_schema.name, fk) {
            // 実効モードで即時の FK（`All` を含む）は、従来どおり子行を全件検証する。
            enforce_referencing_rows_by_scan_for_fk(
                write_txn,
                table_name,
                schema,
                child_schema,
                fk,
                tenant_id,
                false,
            )?;
        } else if matches!(fk_mode, FkCheckMode::ImmediateOnly) && fk.restricts(touched.event) {
            // 遅延中でも、変更の種別に対応する RESTRICT は即時。ただし検証するのは連鎖で失われ得たキーを
            // 参照する子行だけで、無関係な遅延中の未解決行は実効遅延モード（COMMIT 時）に従わせる。
            let lost = lost_parent_keys(schema, fk, &touched.old_rows)?;
            enforce_referencing_rows_by_scan_scoped(
                write_txn,
                table_name,
                schema,
                child_schema,
                fk,
                tenant_id,
                false,
                Some(&lost),
            )?;
        }
    }
    Ok(())
}

/// 連鎖で変更した親表の変更前の行から、`fk` が参照するキー（旧値）を集める。
fn lost_parent_keys(
    schema: &TableSchema,
    fk: &ForeignKeyDef,
    old_rows: &[(RowId, Vec<crate::row_codec::Value>)],
) -> Result<LostParentKeys, TenantWriteError> {
    if fk.references_parent_pseudo_id(schema) {
        let mut ids = BTreeSet::new();
        for (id, _) in old_rows {
            ids.insert(referenced_id_value_of_removed_row(schema, *id)?);
        }
        return Ok(LostParentKeys::Ids(ids));
    }
    let mut indices = Vec::with_capacity(fk.parent_columns().len());
    for name in fk.parent_columns() {
        indices.push(
            schema
                .columns
                .iter()
                .position(|c| &c.name == name)
                .ok_or_else(|| internal("referenced column not found in parent schema"))?,
        );
    }
    let mut keys = BTreeSet::new();
    for (_, values) in old_rows {
        if let Some(ChildKey::Bytes(b)) = build_owned_key(values, &indices, fk)? {
            keys.insert(b);
        }
    }
    Ok(LostParentKeys::Keys(keys))
}

/// 明示トランザクション（SQL-31・TASK-221）の COMMIT 時に、文単位検査から先送りしていた `INITIALLY DEFERRED` の
/// `FOREIGN KEY` をまとめて検査する（TABLE-17・TASK-205）。`sql::transaction::SessionTransaction::commit` が
/// `written_by_tenant`（このトランザクション内で書き込んだ `(tenant, table)` の集合）の各要素について呼ぶ。記録漏れは
/// 検査漏れ＝fail-open になるため、呼び出し元は書き込みのたびに必ず記録する（`sql::transaction::ActiveTxn` 参照）。
///
/// COMMIT 直前の最終状態を全件検証する: `table` 自身が親として持つ `INITIALLY DEFERRED` の子
/// （[`crate::catalog::referencing_foreign_keys_in_txn`]。v9 対応が前提で、v8 のみの逆引きだと v9 の子が漏れて fail-open になる）と、
/// `table` 自身が子として持つ `INITIALLY DEFERRED` の宣言の両方を [`enforce_referencing_rows_by_scan_for_fk`] で検証する。
/// 同一 `(child, fk)` の組は呼び出し元がテーブル単位で重複排除する。
///
/// 子テーブル側は、差分ベースの索引同期（[`crate::key_index`]）に乗らない全件検証のため全行走査のまま
/// （`docs/design/foreign-key.md`）。親側の存在確認は [`verify_required_parent_keys`] 経由で、索引が登録済みなら索引照会になる。
pub(crate) fn enforce_deferred_foreign_keys_in_txn(
    write_txn: &redb::WriteTransaction,
    tenant_id: &str,
    table: &str,
    scope: &DeferredScope<'_>,
) -> Result<(), TenantWriteError> {
    let schema = crate::catalog::require_table_schema_write_any_identity(write_txn, table)?;

    // `table` を子とする宣言（このスキーマの `foreign_keys()`）。
    for fk in schema.foreign_keys() {
        if !scope.includes(table, fk) {
            continue;
        }
        let parent = parent_schema_for(write_txn, table, fk)?;
        enforce_referencing_rows_by_scan_for_fk(
            write_txn,
            fk.parent_table(),
            parent.as_ref().unwrap_or(&schema),
            &schema,
            fk,
            tenant_id,
            false,
        )?;
    }

    // `table` を親とする他テーブル（自己参照は上のループで既に検査済み）の宣言。
    let referencing = crate::catalog::referencing_foreign_keys_in_txn(write_txn, table)?;
    for (child_schema, fk) in &referencing {
        if !scope.includes(&child_schema.name, fk) || child_schema.name == table {
            continue;
        }
        enforce_referencing_rows_by_scan_for_fk(
            write_txn,
            table,
            &schema,
            child_schema,
            fk,
            tenant_id,
            false,
        )?;
    }
    Ok(())
}

/// `table` を子とする即時（`INITIALLY DEFERRED` でない）`FOREIGN KEY` を、事後状態の全件走査で検査する
/// （MERGE の INSERT 句をまたぐ参照のため、[`crate::tenant::MergeFkDeferScope`] で先送りした検査を
/// 全バッチの書き込み後に 1 回補う。Issue #3354）。遅延 FK は COMMIT 時検査の対象のためここでは見ない。
pub(crate) fn enforce_immediate_foreign_keys_by_scan_in_txn(
    write_txn: &redb::WriteTransaction,
    tenant_id: &str,
    table: &str,
) -> Result<(), TenantWriteError> {
    let schema = crate::catalog::require_table_schema_write_any_identity(write_txn, table)?;
    for fk in schema.foreign_keys() {
        if fk_is_deferred_now(write_txn, table, fk) {
            continue;
        }
        let parent = parent_schema_for(write_txn, table, fk)?;
        enforce_referencing_rows_by_scan_for_fk(
            write_txn,
            fk.parent_table(),
            parent.as_ref().unwrap_or(&schema),
            &schema,
            fk,
            tenant_id,
            false,
        )?;
    }
    Ok(())
}

/// 連鎖の対象子行 1 件分: `(子行 id, ON UPDATE CASCADE の新しい参照先キー値。
/// それ以外のアクションでは `None`)`。[`collect_action_targets`] の戻り値・
/// [`apply_referential_action`] の入力で共有する（Issue #1076）。
type ActionTargets = Vec<(RowId, Option<Vec<crate::row_codec::Value>>)>;

/// `propagate_referential_actions` の Pass 1（対象特定）が FK 1 個分について
/// 確定した情報: `(子スキーマ, FK 宣言, アクション, 対象子行, Pass 1 時点の
/// 行スナップショット)`。最後の要素は [`apply_referential_action`] が孫段への
/// pre-image に使う（`snapshot_child_rows_before_pass2` 参照）。
type PendingReferentialAction<'a> = (
    &'a TableSchema,
    &'a ForeignKeyDef,
    ReferentialAction,
    ActionTargets,
    HashMap<RowId, Vec<crate::row_codec::Value>>,
);

/// `table_name`（スキーマ `schema`）に加えた変更 `change` を起点に、参照アクション
/// （`CASCADE`・`SET NULL`・`SET DEFAULT`。Issue #1076）を再帰的に子テーブルへ
/// 適用する。`depth` は元の文を 0 段目とした連鎖の段数。適用した子テーブルは
/// `state.touched` へ積み、[`enforce_referencing_rows_in_txn`] が最後にまとめて
/// 事後検証する。引数 7 個超は連鎖 1 段分の呼び出しコンテキスト（トランザクション・
/// 対象テーブル・変更内容・再帰状態）を素直に渡した結果であり、構造体へまとめる
/// ほどの凝集性はない（呼び出しは本モジュール内の再帰 1 箇所のみ）。
#[allow(clippy::too_many_arguments)]
fn propagate_referential_actions(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    schema: &TableSchema,
    tenant_id: &str,
    change: PropagatedChange,
    pre_images: Option<&UpdatedKeyPreImages>,
    fk_mode: FkCheckMode,
    depth: u32,
    state: &mut ActionState<'_, '_>,
) -> Result<(), TenantWriteError> {
    // 協調キャンセルポイント（Issue #1953）。連鎖の段ごとに確認する（commit 前の `Err` のみ）。
    crate::tenant::check_interrupt()?;
    let referencing = crate::catalog::referencing_foreign_keys_in_txn(write_txn, table_name)?;

    // Pass 1（対象特定）: このテーブルを参照する全 FK の連鎖対象と、対象行の Pass 2 適用前スナップショット
    // （`apply_referential_action` が孫段への pre-image に使う。`snapshot_child_rows_before_pass2` 参照）を、
    // いずれの FK のアクションもまだ適用していない状態から確定する。先に適用した FK の書き込みが後続 FK の
    // 走査結果や pre-image（`SET` 適用後の値）を変え、宣言順で結果が変わる・孫段が旧キーを見失うのを防ぐ。
    // 行数上限（`MAX_REFERENTIAL_ACTION_ROWS`）もここで判定し、残り枠を渡して超過した時点で打ち切る。
    let mut pending_actions: Vec<PendingReferentialAction<'_>> = Vec::new();
    for (child_schema, fk) in &referencing {
        let action = match &change {
            PropagatedChange::Removed => fk.on_delete(),
            PropagatedChange::ColumnsUpdated(indices) => {
                // 疑似列 `id` 参照は ON UPDATE で発火しない（`id` 疑似列は不変。A7）。
                // 採番方式の親の `id` は普通の列で更新できるため、列参照 FK と同じく
                // 下の `parent_columns` との交差判定に進む（Issue #3180）。
                if fk.references_parent_pseudo_id(schema) {
                    continue;
                }
                let names: Vec<&str> = indices
                    .iter()
                    .filter_map(|&i| schema.columns.get(i).map(|c| c.name.as_str()))
                    .collect();
                if !fk
                    .parent_columns()
                    .iter()
                    .any(|c| names.contains(&c.as_str()))
                {
                    continue;
                }
                fk.on_update()
            }
        };
        if !action.modifies_rows() {
            continue;
        }

        let remaining_budget = MAX_REFERENTIAL_ACTION_ROWS.saturating_sub(state.rows_budget_used);
        let affected = collect_action_targets(
            write_txn,
            table_name,
            schema,
            child_schema,
            fk,
            tenant_id,
            &change,
            pre_images,
            action,
            remaining_budget,
        )?;
        if affected.is_empty() {
            continue;
        }

        let n = u32::try_from(affected.len())
            .map_err(|_| internal("referential action row count overflow"))?;
        let new_budget = state
            .rows_budget_used
            .checked_add(n)
            .ok_or_else(|| internal("referential action row budget overflow"))?;
        if new_budget > MAX_REFERENTIAL_ACTION_ROWS {
            return Err(TenantWriteError::ReferentialActionLimitExceeded);
        }
        state.rows_budget_used = new_budget;

        let original_snapshot = snapshot_child_rows_before_pass2(
            write_txn,
            child_schema,
            tenant_id,
            affected.iter().map(|(id, _)| *id),
        )?;

        pending_actions.push((child_schema, fk, action, affected, original_snapshot));
    }

    let new_depth = depth
        .checked_add(1)
        .ok_or_else(|| internal("referential action depth overflow"))?;
    if !pending_actions.is_empty() && new_depth > MAX_REFERENTIAL_ACTION_DEPTH {
        return Err(TenantWriteError::ReferentialActionLimitExceeded);
    }

    // Pass 2（適用）: `referencing`（カタログ走査順）ではなく、FK 自身の構造（参照元の子テーブル名・参照元列・
    // 参照先テーブル・参照先列）で決まる正準順に並べ替えて適用し、宣言順に依存しない決定的な結果にする
    // （`shares_reference_shape` は同一テーブル内の重複宣言しか禁じないため、子テーブル名をキーの先頭に含めて全体で一意にする）。
    // `CASCADE`（削除）は他アクションとどの順で交差しても最終状態が削除に収束する（`SET NULL`／`SET DEFAULT` 分岐は
    // 削除済み行を素通りし、`CASCADE` 側は `id` で読み直す）。同じ列に `SET NULL` と `SET DEFAULT` が競合する
    // 退化ケースだけは適用順で最終値が変わるため、構造キーで固定する（キーの大小に PostgreSQL 由来の意味はない）。
    pending_actions.sort_by(|a, b| {
        let key_of = |item: &PendingReferentialAction<'_>| {
            (
                item.0.name.clone(),
                item.1.columns().to_vec(),
                item.1.parent_table().to_string(),
                item.1.parent_columns().to_vec(),
            )
        };
        key_of(a).cmp(&key_of(b))
    });

    // 同一の子テーブルが同一の親テーブルを複数の `FOREIGN KEY` で参照する場合（`referencing` に同じ
    // `child_schema.name` が複数回現れる）、`enforce_row_constraints_in_txn`（対象行の全 FK を検査する）を FK ごとに
    // 即座に呼ぶと、まだアクションを適用していない別 FK が旧値のまま検査され `23503` に誤って失敗する。子テーブル名 →
    // (スキーマ, 検証対象 id) へ蓄積し、全 FK のアクション適用が終わってからまとめて 1 回ずつ検証する
    // （子孫段への再帰も全 FK 適用後へ遅延する）。
    let mut pending_validation: HashMap<String, (TableSchema, Vec<RowId>)> = HashMap::new();
    let mut pending_recursions: Vec<(
        TableSchema,
        PropagatedChange,
        Option<UpdatedKeyPreImages>,
        u32,
        bool,
    )> = Vec::new();
    // この段の適用中だけ保持する入れ子の深さの証（祖先で発火した段の数ぶん。兄弟の枝へは引き継がない）。
    let mut level_guards: Option<Vec<crate::trigger::depth::DepthGuard>> = None;
    for (child_schema, fk, action, affected, original_snapshot) in pending_actions {
        let is_delete = matches!(change, PropagatedChange::Removed);
        // 子表に該当イベントの ROW トリガがあるときだけ、子行ごとの適用へ分岐する（Issue #3284）。
        let child_plan = match state.child {
            Some(ctx) => referential_triggers::plan_for_child(
                write_txn,
                tenant_id,
                child_schema,
                fk,
                action,
                is_delete,
                ctx.runtime,
            )?,
            None => None,
        };
        let fired = child_plan.is_some() && state.child.is_some();
        let (child_change, child_pre_images) = match (child_plan, state.child) {
            (Some(plan), Some(ctx)) => {
                // 祖先の発火段の数ぶんだけ深さを進める（最外段は 0。`TriggerRuntime::invoke` が自前で 1 加算する
                // ため二重加算しない）。兄弟の枝の発火は数えない（枝ごとの `branch_depth`）。
                if level_guards.is_none() {
                    let mut guards = Vec::with_capacity(state.branch_depth.min(64));
                    for _ in 0..state.branch_depth {
                        guards.push(
                            crate::trigger::depth::enter(ctx.runtime.limits().max_trigger_depth())
                                .map_err(TenantWriteError::TriggerFailed)?,
                        );
                    }
                    level_guards = Some(guards);
                }
                referential_triggers::apply_with_triggers(
                    write_txn,
                    child_schema,
                    fk,
                    action,
                    &affected,
                    &original_snapshot,
                    tenant_id,
                    is_delete,
                    &plan,
                    ctx,
                    state,
                )?
            }
            _ => apply_referential_action(
                write_txn,
                child_schema,
                fk,
                action,
                &affected,
                &original_snapshot,
                tenant_id,
                is_delete,
            )?,
        };

        crate::catalog::bump_table_generation_in_txn(write_txn, &child_schema.name)?;

        if let PropagatedChange::ColumnsUpdated(_) = &child_change {
            // 書いた値が壊れていないか（CHECK → UNIQUE → 子自身の FK 参照元側）の
            // 検証対象 id を蓄積する（`SET DEFAULT` の値が参照先に無い・UNIQUE
            // 衝突・CHECK 違反はここで検出される）。削除（`CASCADE` の ON DELETE
            // 側）は行が既に無いため対象外。実際の検証はこのテーブルを参照する
            // 全 FK のループを終えた後、子テーブルごとに 1 回だけ行う（上記
            // `pending_validation` ドキュメント参照）。
            let child_ids: Vec<RowId> = affected.iter().map(|(id, _)| *id).collect();
            pending_validation
                .entry(child_schema.name.clone())
                .and_modify(|(_, ids)| ids.extend(child_ids.iter().copied()))
                .or_insert_with(|| ((*child_schema).clone(), child_ids));
        }
        // 子表自身の変更の種別（CASCADE の削除は Delete、SET NULL／SET DEFAULT／CASCADE の更新は Update）。
        let touched_event = match &child_change {
            PropagatedChange::Removed => ParentEvent::Delete,
            PropagatedChange::ColumnsUpdated(_) => ParentEvent::Update,
        };
        state.touched.push(TouchedTable {
            name: child_schema.name.clone(),
            schema: child_schema.clone(),
            event: touched_event,
            old_rows: original_snapshot
                .iter()
                .map(|(id, values)| (*id, values.clone()))
                .collect(),
        });

        pending_recursions.push((
            (*child_schema).clone(),
            child_change,
            child_pre_images,
            new_depth,
            fired,
        ));
    }
    // 深さの証は子孫段へ引き継がない（子孫段が自分の枝の深さで積み直す）。
    drop(level_guards);

    // 蓄積した検証をここでまとめて行う（同じ子テーブルへ複数 FK が action を
    // 適用していても、全アクション適用後の最終値を 1 回だけ検査する）。
    for (child_table, (child_schema, child_ids)) in pending_validation {
        enforce_row_constraints_impl(
            write_txn,
            &child_table,
            &child_schema,
            tenant_id,
            &child_ids,
            fk_mode,
            RowPolicyWrite::Internal,
        )?;
    }

    // 検証後に子孫段の連鎖を辿る（親段の全 FK 適用・検証が確定した状態で
    // 再帰するため、孫段の `collect_action_targets` が中途半端な親状態を
    // 読むことはない）。
    let saved_branch_depth = state.branch_depth;
    for (child_schema, child_change, child_pre_images, new_depth, fired) in pending_recursions {
        // この枝の祖先で発火した段だけを数える（発火した子表の下なら 1 段進める）。
        state.branch_depth = saved_branch_depth + usize::from(fired);
        propagate_referential_actions(
            write_txn,
            &child_schema.name,
            &child_schema,
            tenant_id,
            child_change,
            child_pre_images.as_ref(),
            fk_mode,
            new_depth,
            state,
        )?;
    }
    state.branch_depth = saved_branch_depth;
    Ok(())
}

/// [`propagate_referential_actions`] が 1 個の `FOREIGN KEY` について連鎖の
/// 対象となる子行を特定する（Issue #1076 A6）。戻り値は `(子行 id, 新しい
/// 参照先キー値)` の一覧: `CASCADE` の `ON UPDATE` のみ新しいキー値
/// （`fk.columns()` の位置に対応する `Value`）を積む。それ以外のアクション
/// （`ON DELETE` 全般・`SET NULL`／`SET DEFAULT`）は書き込み時に値を必要としない
/// ため `None`。
///
/// - `ON DELETE`（`change == Removed`）: 子行の参照元キー（非 NULL）が、事後状態
///   （既に削除済みの `parent_table`）に存在しなくなった行（孤立行）。
/// - `ON UPDATE`（`change == ColumnsUpdated`）: `pre_images` に記録された旧キー値
///   のうち、現在（書き込み後）の親行の新キー値と異なるものを持つ子行。
///   `pre_images` が無ければ空を返す（呼び出し元が発火不要と判定済み）。
///
/// 引数 8 個超は連鎖 1 段分の呼び出しコンテキスト（参照元・参照先スキーマ・
/// FK 宣言・変更内容・行数上限の残り枠）を素直に渡した結果であり、構造体へ
/// まとめるほどの凝集性はない（呼び出しは [`propagate_referential_actions`] の
/// 1 箇所のみ）。
#[allow(clippy::too_many_arguments)]
fn collect_action_targets(
    write_txn: &redb::WriteTransaction,
    parent_table: &str,
    parent_schema: &TableSchema,
    child_schema: &TableSchema,
    fk: &ForeignKeyDef,
    tenant_id: &str,
    change: &PropagatedChange,
    pre_images: Option<&UpdatedKeyPreImages>,
    action: ReferentialAction,
    remaining_budget: u32,
) -> Result<ActionTargets, TenantWriteError> {
    // 参照元と参照先で列型が異なる組（Issue #1402）では、親の型で組んだキーと子の
    // 走査が返す子の型のキーを混ぜて照合しないよう、境界で読み替える。
    let recoder = FkKeyRecoder::new(child_schema, parent_schema, fk)?;
    match change {
        PropagatedChange::Removed => {
            if let Some(pre) = pre_images {
                // 限定版: `pre_images` に積まれた「今回の文で実際に削除された行」の削除前キー値のみを CASCADE 等の
                // 対象にする。下記のグローバルスキャン（フォールバック）は「現在の親に存在しないキーを持つ子行全体」を
                // 対象にし、`INITIALLY DEFERRED` の `FOREIGN KEY` が同一トランザクション内で許す一時的な合法孤立行
                // （以降の文で解消される予定のもの）まで連鎖削除・連鎖更新してしまう。全削除呼び出し元（`tenant.rs` の
                // 各削除関数）は `remove` の戻り値から復元した旧値を積んで渡す契約（`UpdatedKeyPreImages` 参照）。
                if pre.old_values.is_empty() {
                    return Ok(Vec::new());
                }
                // `id` 参照（`fk.references_parent_id()`）は `parent_columns()` が疑似列 `id`（`parent_schema.columns` に
                // 存在しない物理キー）を返すため、列参照 FK と同じ `position()` 検索は常に失敗する。`parent_indices` は
                // 下記の `old_key` 算出で列参照 FK（`else` 分岐）にのみ使うので、`id` 参照では検索せず空のままにする。
                let parent_indices: Vec<usize> = if fk.references_parent_pseudo_id(parent_schema) {
                    Vec::new()
                } else {
                    fk.parent_columns()
                        .iter()
                        .map(|name| {
                            parent_schema
                                .columns
                                .iter()
                                .position(|c| &c.name == name)
                                .ok_or_else(|| {
                                    internal("referenced column not found in parent schema")
                                })
                        })
                        .collect::<Result<_, _>>()?
                };
                // 列参照 FK は親テーブルを 1 回だけ走査し、存在するキーの集合を作る
                // （`ColumnsUpdated` 分岐の点照会 `read_parent_row_values` と異なり、
                // 削除された行はもう `id` で読み戻せないため、キーバイト列の集合との
                // 突合せに寄せる。`id` 参照は物理キーの点照会のままにする）。
                let present_keys: Option<HashSet<Vec<u8>>> =
                    if fk.references_parent_pseudo_id(parent_schema) {
                        None
                    } else {
                        Some(scan_parent_key_bytes(
                            write_txn,
                            parent_table,
                            parent_schema,
                            fk,
                            tenant_id,
                        )?)
                    };
                // 削除前キーのうち、現時点でもまだ失われたままのキー（`exists == false`）だけを「対象になり得るキー」
                // として先に確定する（子テーブルの走査〔次段〕をこのキー集合に一致する行だけへ絞り込み、無関係な子行を
                // `scan_child_fk_rows_for_keys` の結果へ含めないための下ごしらえ）。
                let mut wanted_keys: HashSet<ChildKey> = HashSet::new();
                let mut seen_keys: HashSet<ChildKey> = HashSet::new();
                for (removed_id, old_values) in &pre.old_values {
                    let old_key = if fk.references_parent_pseudo_id(parent_schema) {
                        Some(ChildKey::Id(referenced_id_value_of_removed_row(
                            parent_schema,
                            *removed_id,
                        )?))
                    } else {
                        build_owned_key(old_values, &parent_indices, fk)?
                    };
                    let Some(old_key) = old_key else { continue };
                    // 複数行が同じキーを共有することは PK／UNIQUE 制約上あり得ないが、
                    // 同一テナント内の重複走査を避ける保険として重複キーは 1 回のみ扱う。
                    if !seen_keys.insert(old_key.clone()) {
                        continue;
                    }
                    let exists = match &old_key {
                        ChildKey::Id(id) => resolve_parent_by_id_value(
                            write_txn,
                            parent_table,
                            parent_schema,
                            tenant_id,
                            *id,
                        )?,
                        ChildKey::Bytes(bytes) => present_keys
                            .as_ref()
                            .is_some_and(|present| present.contains(bytes)),
                    };
                    if exists {
                        // 同一トランザクション内の別の文が、削除されたのと同じキーを
                        // 持つ親行を既に再投入している。最終状態としてキーは失われて
                        // いないため対象外（`ColumnsUpdated` 分岐と同じ最終状態判定）。
                        continue;
                    }
                    wanted_keys.insert(old_key);
                }
                if wanted_keys.is_empty() {
                    return Ok(Vec::new());
                }
                // 子の走査は子の型のキーで照合する。子の列に収まらない値を持つ子行は
                // 存在し得ないため対象から外す。
                let mut wanted_child_keys: HashSet<ChildKey> =
                    HashSet::with_capacity(wanted_keys.len());
                for key in wanted_keys {
                    match key {
                        ChildKey::Bytes(bytes) => {
                            if let Some(recoded) = recoder.parent_to_child(bytes)? {
                                wanted_child_keys.insert(ChildKey::Bytes(recoded));
                            }
                        }
                        other => {
                            wanted_child_keys.insert(other);
                        }
                    }
                }
                if wanted_child_keys.is_empty() {
                    return Ok(Vec::new());
                }
                let child_rows = scan_child_fk_rows_for_keys(
                    write_txn,
                    child_schema,
                    fk,
                    tenant_id,
                    fk.references_parent_pseudo_id(parent_schema),
                    Some(&wanted_child_keys),
                    remaining_budget,
                )?;
                let mut out = Vec::new();
                for ids in child_rows.values() {
                    for &id in ids {
                        out.push((id, None));
                    }
                }
                return Ok(out);
            }
            // フォールバック（`pre_images` を渡さない呼び出し元向け。現状の
            // `tenant.rs` 側呼び出し元はすべて上記の限定版を使うため通常は
            // 到達しない）: 現在の親に存在しないキーを持つ子行全体を対象にする、
            // より広い（保守的だが `INITIALLY DEFERRED` では過剰連鎖になり得る）走査。
            // どのキーが目的か事前に絞れないため `wanted_keys` は渡さないが、
            // 行数上限は走査中に判定する（`scan_child_fk_rows_for_keys` ドキュメント
            // 参照）。**注意**: `wanted_keys = None` の場合、上限は「孤立している
            // 子行の件数」ではなく「非 NULL キーを持つ子行の総数」で判定される
            // （孤立判定〔`present_keys` との突合せ〕は走査後に行うため）。この
            // 経路は現状到達しないため実害はないが、到達する呼び出し元を新設する
            // 場合は、非孤立行が `MAX_REFERENTIAL_ACTION_ROWS` を超えるだけで
            // 無関係に `54000` へ倒れうる点に注意すること。
            let child_rows = scan_child_fk_rows_for_keys(
                write_txn,
                child_schema,
                fk,
                tenant_id,
                fk.references_parent_pseudo_id(parent_schema),
                None,
                remaining_budget,
            )?;
            if child_rows.is_empty() {
                return Ok(Vec::new());
            }
            // 列参照 FK は親テーブルを 1 回だけ走査し、存在するキーの集合を作る
            // （`child_rows` の distinct キーごとに親を再走査すると、自己参照の
            // 深い木で段あたり O(distinct キー数 × 親行数) に膨らむ。
            // `id` 参照は物理キーの点照会のままにする——`parent_row_exists` は
            // O(1) であり、事前に全 id を集めても走査コストを削減しない）。
            let present_keys: Option<HashSet<Vec<u8>>> =
                if child_rows.keys().any(|k| matches!(k, ChildKey::Bytes(_))) {
                    Some(scan_parent_key_bytes(
                        write_txn,
                        parent_table,
                        parent_schema,
                        fk,
                        tenant_id,
                    )?)
                } else {
                    None
                };
            let mut out = Vec::new();
            for (key, ids) in child_rows {
                let exists = match &key {
                    ChildKey::Id(id) => resolve_parent_by_id_value(
                        write_txn,
                        parent_table,
                        parent_schema,
                        tenant_id,
                        *id,
                    )?,
                    // 子の型のキーを親の型へ読み替えて照合する（親の列に収まらない
                    // 値は親に存在しない）。
                    ChildKey::Bytes(bytes) => match recoder.child_to_parent(bytes.clone())? {
                        Some(parent_key) => present_keys
                            .as_ref()
                            .is_some_and(|present| present.contains(&parent_key)),
                        None => false,
                    },
                };
                if !exists {
                    for id in ids {
                        out.push((id, None));
                    }
                }
            }
            Ok(out)
        }
        PropagatedChange::ColumnsUpdated(_) => {
            let Some(pre) = pre_images else {
                return Ok(Vec::new());
            };
            if pre.old_values.is_empty() {
                return Ok(Vec::new());
            }
            let parent_indices: Vec<usize> = fk
                .parent_columns()
                .iter()
                .map(|name| {
                    parent_schema
                        .columns
                        .iter()
                        .position(|c| &c.name == name)
                        .ok_or_else(|| internal("referenced column not found in parent schema"))
                })
                .collect::<Result<_, _>>()?;
            // 親行ごとに「旧キーが新キーと異なる（＝失われた）」場合の旧キーだけを対象候補として先に確定する。
            // 親の現在値の点照会（`read_parent_row_values`）は子テーブルの走査より先に完結できるため、
            // 子スキャンをこの確定済みキー集合へ絞り込める。
            let mut wanted: HashMap<ChildKey, Option<Vec<crate::row_codec::Value>>> =
                HashMap::new();
            for (parent_id, old_values) in &pre.old_values {
                let old_key = build_owned_key(old_values, &parent_indices, fk)?;
                let Some(old_key) = old_key else { continue };
                let new_values = read_parent_row_values(
                    write_txn,
                    parent_table,
                    parent_schema,
                    tenant_id,
                    *parent_id,
                )?;
                let new_key = match &new_values {
                    Some(values) => build_owned_key(values, &parent_indices, fk)?,
                    None => None,
                };
                if new_key.as_ref() == Some(&old_key) {
                    continue;
                }
                // 新キー値は親の型のまま保持する。子の型への変換・値域検査は、子行を
                // 特定できたキーだけに後段で行う（子行が無い親キーの更新を、子の列に
                // 収まらない値を理由に拒否しない）。
                let new_key_values: Option<Vec<crate::row_codec::Value>> =
                    if matches!(action, ReferentialAction::Cascade) {
                        match &new_values {
                            Some(values) => Some(
                                parent_indices
                                    .iter()
                                    .map(|&idx| {
                                        values.get(idx).cloned().ok_or_else(|| {
                                            internal("parent row value index out of range")
                                        })
                                    })
                                    .collect::<Result<_, _>>()?,
                            ),
                            // 親行自体が同一トランザクション内で削除された（先に
                            // ON DELETE 連鎖が走った等）。ON UPDATE CASCADE の
                            // 対象ではなくなっている（削除側の連鎖が別途処理する）。
                            None => continue,
                        }
                    } else {
                        None
                    };
                // 子の走査・突合せは子の型のキーで行う（子の列に収まらない旧キーを
                // 持つ子行は存在し得ないため対象外）。
                let old_key = match old_key {
                    ChildKey::Bytes(bytes) => match recoder.parent_to_child(bytes)? {
                        Some(recoded) => ChildKey::Bytes(recoded),
                        None => continue,
                    },
                    other => other,
                };
                wanted.insert(old_key, new_key_values);
            }
            if wanted.is_empty() {
                return Ok(Vec::new());
            }
            let wanted_keys: HashSet<ChildKey> = wanted.keys().cloned().collect();
            let child_rows = scan_child_fk_rows_for_keys(
                write_txn,
                child_schema,
                fk,
                tenant_id,
                fk.references_parent_pseudo_id(parent_schema),
                Some(&wanted_keys),
                remaining_budget,
            )?;
            let mut out = Vec::new();
            for (key, ids) in &child_rows {
                // 子行が実在するキーに限り、新キー値を子の型へ変換する（値域外は
                // fail-closed で `ForeignKeyViolation`）。
                let new_key_values = match wanted.get(key).cloned().flatten() {
                    Some(values) if !ids.is_empty() => {
                        Some(recoder.coerce_parent_values_to_child(values)?)
                    }
                    other => other,
                };
                for &id in ids {
                    out.push((id, new_key_values.clone()));
                }
            }
            Ok(out)
        }
    }
}

/// 親テーブルの `id` 列（従来方式の暗黙主キー）の値 `id_value` から親行の物理キーを解決する
/// （`id` 参照 FK が参照先を引く 2 つの集約点の一方。Issue #2194・TABLE-23）。
///
/// 従来方式（`LegacyId`）の表は rowid と `id` が 1:1 のため、値から rowid への写像は恒等で、
/// 物理キーの点照会が主キー値による解決そのものになる。採番方式（`Allocated`）の表は固定文言で
/// 0A000 により fail-closed に拒否する。子の存在検査は列参照経路（永続キー索引）へ移行済みで
/// 本関数に到達しない（Issue #3179）。親の DELETE・連鎖・遅延検査も列参照経路で処理する
/// （Issue #3180）ため、本関数は誤分岐に対する多層防御（0A000）として残す。
/// 呼び出し元は本 module の `id` 参照 FK の連鎖処理。
fn parent_row_key_by_id_value<'a>(
    parent_schema: &TableSchema,
    tenant_id: &'a str,
    id_value: u64,
) -> Result<(&'a str, u64), TenantWriteError> {
    parent_schema.require_legacy_row_identity()?;
    Ok(row_key(tenant_id, RowId::from_legacy_id(id_value)))
}

/// 削除された親行の rowid から、その行が持っていた `id` 列の値（`id` 参照 FK の子が保持する値）を
/// 得る（`id` 参照 FK の集約点の他方。Issue #2194）。採番方式の表は fail-closed。
fn referenced_id_value_of_removed_row(
    parent_schema: &TableSchema,
    rowid: RowId,
) -> Result<u64, TenantWriteError> {
    parent_schema.require_legacy_row_identity()?;
    Ok(rowid.legacy_id())
}

/// 親テーブル `parent_table` の `id` 疑似列参照の存在確認（`id` 参照 FK 用）。
fn resolve_parent_by_id_value(
    write_txn: &redb::WriteTransaction,
    parent_table: &str,
    parent_schema: &TableSchema,
    tenant_id: &str,
    id_value: u64,
) -> Result<bool, TenantWriteError> {
    let key = parent_row_key_by_id_value(parent_schema, tenant_id, id_value)?;
    let row_table_name = crate::catalog::user_rows_table_name(parent_table);
    match write_txn.open_table_logged(crate::catalog::user_rows_table_def(&row_table_name)) {
        Ok(t) => Ok(t.get(key).map_err(CatalogError::from)?.is_some()),
        Err(redb::TableError::TableDoesNotExist(_)) => Ok(false),
        Err(e) => Err(TenantWriteError::from(crate::catalog::map_row_table_error(
            e,
        ))),
    }
}

/// 親テーブル `parent_table` の同一テナント全行を 1 回だけ走査し、`fk` の
/// 参照先列（列参照 FK）の正準キーバイト列の集合を作る（Issue #1076 A6 の
/// ON DELETE 対象特定用）。子側の distinct キーごとに親を再走査すると、自己
/// 参照の深い木で連鎖の段あたり O(distinct キー数 × 親行数) に膨らむため
/// （DoS 対策。`enforce_foreign_keys_in_txn` が参照元側の検査で採る「必要な組をまとめて 1 回の走査で照合する」
/// 設計と同じ考え方を、参照先側の対象特定にも適用する）、親走査は 1 回に集約する。
fn scan_parent_key_bytes(
    write_txn: &redb::WriteTransaction,
    parent_table: &str,
    parent_schema: &TableSchema,
    fk: &ForeignKeyDef,
    tenant_id: &str,
) -> Result<HashSet<Vec<u8>>, TenantWriteError> {
    let mut out: HashSet<Vec<u8>> = HashSet::new();
    let row_table_name = crate::catalog::user_rows_table_name(parent_table);
    let row_table =
        match write_txn.open_table_logged(crate::catalog::user_rows_table_def(&row_table_name)) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(out),
            Err(e) => {
                return Err(TenantWriteError::from(crate::catalog::map_row_table_error(
                    e,
                )))
            }
        };
    let mut indices = Vec::with_capacity(fk.parent_columns().len());
    let mut mask = vec![false; parent_schema.columns.len()];
    for name in fk.parent_columns() {
        let idx = parent_schema
            .columns
            .iter()
            .position(|c| &c.name == name)
            .ok_or_else(|| internal("referenced column not found in parent schema"))?;
        if let Some(slot) = mask.get_mut(idx) {
            *slot = true;
        }
        indices.push(idx);
    }
    let key_spec = KeySpec {
        indices,
        null_policy: NullPolicy::Skip,
    };
    let range_start = std::ops::Bound::Included((tenant_id, 0u64));
    let range_end = std::ops::Bound::Included((tenant_id, u64::MAX));
    for entry in row_table
        .range::<(&str, u64)>((range_start, range_end))
        .map_err(CatalogError::from)?
    {
        let (k, v) = entry.map_err(CatalogError::from)?;
        let (key_tenant, _id) = k.value();
        if key_tenant != tenant_id {
            break;
        }
        let values = decode_key_columns(parent_schema, &mask, v.value())?;
        if let Some(key) = key_bytes(&key_spec, &values).map_err(internal)? {
            out.insert(key);
        }
    }
    Ok(out)
}

/// 親テーブル `parent_table` の id `id` の現在（write トランザクション内、
/// post-write）の全列値を読む（ON UPDATE CASCADE の新キー値取得用）。行が存在
/// しない（同一トランザクション内で先に削除された等）場合は `None`。
fn read_parent_row_values(
    write_txn: &redb::WriteTransaction,
    parent_table: &str,
    parent_schema: &TableSchema,
    tenant_id: &str,
    id: RowId,
) -> Result<Option<Vec<crate::row_codec::Value>>, TenantWriteError> {
    let row_table_name = crate::catalog::user_rows_table_name(parent_table);
    let row_table =
        match write_txn.open_table_logged(crate::catalog::user_rows_table_def(&row_table_name)) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
            Err(e) => {
                return Err(TenantWriteError::from(crate::catalog::map_row_table_error(
                    e,
                )))
            }
        };
    let Some(guard) = row_table
        .get(row_key(tenant_id, id))
        .map_err(CatalogError::from)?
    else {
        return Ok(None);
    };
    let (_dim, metadata) = crate::storage::decode_row_dim_and_metadata_borrowed(guard.value())?;
    let values = crate::row_codec::decode_scalar_columns(parent_schema, metadata)
        .map_err(|e| CatalogError::Invalid(e.to_string()))?;
    Ok(Some(values))
}

/// `values`（`parent_indices` の位置。全列 `Value` 配列からの部分抽出）から
/// 正準キーバイト列を組み立てる（[`ChildKey::Bytes`] と同じ表現。`id` 参照は
/// `fk.columns()` の対応列と同じ扱いだが `ON UPDATE` では発火しないため
/// 呼び出し元が到達させない）。いずれかの構成列が NULL なら `None`。
fn build_owned_key(
    values: &[crate::row_codec::Value],
    indices: &[usize],
    _fk: &ForeignKeyDef,
) -> Result<Option<ChildKey>, TenantWriteError> {
    let refs: Vec<Option<ScalarRef<'_>>> = indices
        .iter()
        .map(|&idx| values.get(idx).and_then(value_as_scalar_ref))
        .collect();
    let key_spec = KeySpec {
        indices: (0..indices.len()).collect(),
        null_policy: NullPolicy::Skip,
    };
    Ok(key_bytes(&key_spec, &refs)
        .map_err(internal)?
        .map(ChildKey::Bytes))
}

/// 子スキーマ内の FK 列の位置（参照アクションが書き換える列。通常経路と子表トリガ経路〔Issue #3284〕が共有する）。
fn child_fk_indices(
    child_schema: &TableSchema,
    fk: &ForeignKeyDef,
) -> Result<Vec<usize>, TenantWriteError> {
    fk.columns()
        .iter()
        .map(|name| {
            child_schema
                .columns
                .iter()
                .position(|c| &c.name == name)
                .ok_or_else(|| internal("foreign key column not found in live schema columns"))
        })
        .collect()
}

/// `SET NULL`／`SET DEFAULT`／`ON UPDATE CASCADE` が子行へ書く `(列 index, 値)` を組み立てる（通常経路と
/// 子表トリガ経路〔Issue #3284〕が共有する）。
fn build_action_assignments(
    child_schema: &TableSchema,
    fk_indices: &[usize],
    action: ReferentialAction,
    new_key_values: &Option<Vec<crate::row_codec::Value>>,
) -> Result<Vec<(usize, crate::row_codec::Value)>, TenantWriteError> {
    match action {
        ReferentialAction::SetNull => Ok(fk_indices
            .iter()
            .map(|&idx| (idx, crate::row_codec::Value::Null))
            .collect()),
        ReferentialAction::SetDefault => fk_indices
            .iter()
            .map(|&idx| {
                let column = child_schema.columns.get(idx).ok_or_else(|| {
                    internal("foreign key column index out of range for live schema")
                })?;
                let value = match &column.default_expr {
                    Some(default) => crate::sql::parser::bind_column_default(column, default)
                        .map_err(|_| {
                            // 宣言時検査（A8 (b)）を通過した DEFAULT が束縛できないのは内部矛盾であり、
                            // 値を黙って NULL へ差し替えず fail-closed に拒否する。
                            internal("SET DEFAULT value failed to bind to its column type")
                        })?,
                    None => crate::row_codec::Value::Null,
                };
                Ok::<_, TenantWriteError>((idx, value))
            })
            .collect(),
        ReferentialAction::Cascade => {
            let Some(new_values) = new_key_values else {
                return Err(internal(
                    "ON UPDATE CASCADE target is missing its new key values",
                ));
            };
            Ok(fk_indices
                .iter()
                .zip(new_values.iter())
                .map(|(&idx, value)| (idx, value.clone()))
                .collect())
        }
        ReferentialAction::NoAction | ReferentialAction::Restrict => Err(internal(
            "NO ACTION and RESTRICT must not reach apply_referential_action",
        )),
    }
}

/// `ON DELETE CASCADE` で物理削除した子行 `deleted_ids` を、`child_schema` 自身が持つ登録済み索引から
/// 後片付けする（通常経路と子表トリガ経路〔Issue #3284〕が共有する。理由は [`apply_referential_action`]
/// の `CASCADE` 分岐のコメント）。
fn finish_cascade_delete(
    write_txn: &redb::WriteTransaction,
    child_schema: &TableSchema,
    tenant_id: &str,
    deleted_ids: &[RowId],
) -> Result<(), TenantWriteError> {
    if deleted_ids.is_empty() {
        return Ok(());
    }
    crate::key_index::sync_rows_in_txn(
        write_txn,
        &child_schema.name,
        child_schema,
        tenant_id,
        deleted_ids,
    )?;
    // GIN 相当索引（INDEX-8、Issue #2207）のポスティングも後片付けする（`CASCADE` 経由の削除は
    // `tenant.rs` の削除経路を通らないため、ここで明示的に呼ぶ契約。衛生措置）。
    forget_gin_index_rows_in_txn(write_txn, &child_schema.name, tenant_id, deleted_ids)?;
    Ok(())
}

/// 特定した子行 `affected`（`(id, ON UPDATE CASCADE の新キー値)`）へ参照アクション `action` を適用する。戻り値は子テーブル
/// への変更内容（さらに再帰する [`propagate_referential_actions`] への入力）と、子自身が親となる孫段の連鎖向けの pre-image。
///
/// `original_snapshot` は Pass 1（`snapshot_child_rows_before_pass2`）が確定した「このテーブルへの Pass 2 の書き込みが
/// 始まる前」の各行の全列値で、孫段への pre-image は必ずここから作る。同じ子行を複数の FK が対象にすると、呼び出し時点の
/// 再読取り（`row_table.get`）は、正準順で先に適用された別 FK（`SET NULL`／`SET DEFAULT` 等）による書き換え後の中間状態に
/// なりうる。それを pre-image に使うと、書き換わった列が孫段の対象特定（`collect_action_targets` の `wanted_keys`）の旧キーに
/// 使えず（`NULL`／`DEFAULT` は正しい参照先キーではない）、連鎖されるべき孫行が漏れて `NO ACTION` バックストップで `23503` になる。
/// 再読取りした現在の行は、他 FK が書き換えた列を上書きで消さないため、read-merge-write の書き込み対象としては引き続き使う。
///
/// 引数が 7 個を超えるのは 1 回の適用に必要なコンテキストを素直に渡した結果で、呼び出しは [`propagate_referential_actions`] の 1 箇所のみ。
#[allow(clippy::too_many_arguments)]
fn apply_referential_action(
    write_txn: &redb::WriteTransaction,
    child_schema: &TableSchema,
    fk: &ForeignKeyDef,
    action: ReferentialAction,
    affected: &ActionTargets,
    original_snapshot: &HashMap<RowId, Vec<crate::row_codec::Value>>,
    tenant_id: &str,
    is_delete: bool,
) -> Result<(PropagatedChange, Option<UpdatedKeyPreImages>), TenantWriteError> {
    // 協調キャンセルポイント（Issue #1953）。対象テーブルへの書き込み前に確認する。
    crate::tenant::check_interrupt()?;
    if is_delete && matches!(action, ReferentialAction::Cascade) {
        // `ON DELETE CASCADE`: 子行そのものを削除する。孫段の再帰（`propagate_referential_actions`）が「今回の文で
        // 実際に削除された行」だけを対象にできるよう、削除前の全列値を pre-image として記録して `Some` で返す
        // （`None` だと孫段の `collect_action_targets` が `Removed` 分岐の限定版を選べず、フォールバックの全体スキャンで
        // `INITIALLY DEFERRED` の一時的な合法孤立行まで連鎖対象にする。`tenant.rs` の `remove` 呼び出し元が積む
        // `removed_pre_images` と同じ契約をこの CASCADE 経由の削除にも適用する）。
        let row_table_name = crate::catalog::user_rows_table_name(&child_schema.name);
        let mut deleted_ids: Vec<RowId> = Vec::new();
        let mut pre_images = UpdatedKeyPreImages::new();
        {
            let mut row_table = write_txn
                .open_table_logged(crate::catalog::user_rows_table_def(&row_table_name))
                .map_err(crate::catalog::map_row_table_error)?;
            for (id, _) in affected {
                let key = row_key(tenant_id, *id);
                if row_table.get(&key).map_err(CatalogError::from)?.is_none() {
                    // 同一トランザクション内で既に削除された等（多段連鎖の交差）。
                    continue;
                }
                // Pass 1 で確定したスナップショットを pre-image として使う（関数 doc 参照。ここで「現在の行」を再読取りすると、
                // 正準順で先に適用された別 FK の `SET NULL`／`SET DEFAULT` による書き換え後の値を記録し、孫段の連鎖対象特定が
                // 本来の旧キーを見失う）。存在するのにスナップショットが無いのは Pass 1／Pass 2 の対象集合不一致という
                // 内部矛盾であり、fail-closed に拒否する。
                let Some(original_values) = original_snapshot.get(id) else {
                    return Err(internal(
                        "referential action pre-image snapshot missing for a cascaded row",
                    ));
                };
                pre_images.record(*id, original_values.clone());
                let removed = row_table.remove(key).map_err(CatalogError::from)?;
                // commit 記録の行の足跡: 連鎖で消える前の子行（SQL-38・Issue #2404）。
                if let Some(removed) = removed.as_ref() {
                    crate::storage::commit_log::note_row_bytes(
                        write_txn,
                        &child_schema.name,
                        removed.value(),
                    );
                }
                deleted_ids.push(*id);
            }
            // `row_table`（可変借用）をここで drop してから、直後の
            // `sync_rows_in_txn` が同じ行ストアを開き直す（redb の
            // `TableAlreadyOpen` を避けるための順序。`parent_schema_for`
            // 呼び出し元と同じ契約）。
        }
        // 削除した行を `child_schema` 自身が持つ登録済み索引（このテーブルを
        // さらに参照する孫段の FK が使う）から同期して外す（永続キー索引・
        // Issue #1071）。これを省くと、`CASCADE` で物理削除された行の
        // fwd／rev エントリが残留し、孫段の参照整合性検査（索引経路）が
        // 削除済みのキーをまだ「存在する」と誤判定して DELETE を許してしまう
        // （fail-open。通常の `DELETE`〔`tenant::delete_row_impl` 等〕は必ず
        // `enforce_referencing_rows_in_txn` の `Removed` 分岐でこの同期を行うが、
        // `CASCADE` 経由の削除はその検査点を経由せず本関数が直接物理削除する
        // ため、ここで明示的に同期する契約に揃える）。戻り値の差分はこの
        // 呼び出し元では使わない（親側の差分は別途 `enforce_referencing_rows_in_txn`
        // が計算する）。
        finish_cascade_delete(write_txn, child_schema, tenant_id, &deleted_ids)?;
        return Ok((PropagatedChange::Removed, Some(pre_images)));
    }

    // `SET NULL`／`SET DEFAULT`／`ON UPDATE CASCADE`: 子行の FK 列を書き換える
    // （read-merge-write。`tenant::merge_row_for_update` を共有する）。
    let fk_indices = child_fk_indices(child_schema, fk)?;
    // 子表の生成列（TABLE-50・Issue #3329）: 参照列の書き換えに依存する生成列だけを、書き換えた行から再計算する。
    // 束縛は 1 回（行ループの外）。生成列を参照元に含む FK の参照アクションは定義時に拒否済みのため、
    // `fk_indices` に生成列は含まれない。
    let generated =
        crate::sql::generated_column::CompiledGeneratedColumns::compile_any(child_schema)?;
    let generated_changed: Vec<usize> = generated
        .as_ref()
        .map(|g| g.affected(&fk_indices))
        .unwrap_or_default();

    let mut pre_images = UpdatedKeyPreImages::new();
    {
        let row_table_name = crate::catalog::user_rows_table_name(&child_schema.name);
        let mut row_table = write_txn
            .open_table_logged(crate::catalog::user_rows_table_def(&row_table_name))
            .map_err(crate::catalog::map_row_table_error)?;
        for (id, new_key_values) in affected {
            let key = row_key(tenant_id, *id);
            let Some(guard) = row_table.get(&key).map_err(CatalogError::from)? else {
                // 同一トランザクション内で既に削除された等（多段連鎖の交差）。
                continue;
            };
            let existing = crate::storage::decode_row_for_key(tenant_id, *id, guard.value())
                .map_err(TenantWriteError::Storage)?;
            // `guard`（`row_table` の不変借用）を、直後の可変借用（`insert`）と
            // 衝突しないよう明示的に drop する（`existing` は既にデータを
            // 複製済みのため、以降 `guard`／借用元バッファへは触れない）。
            drop(guard);
            // 孫段の連鎖のために、Pass 1 で確定したスナップショットを pre-image
            // として記録する（`existing`＝「現在の行」ではない。関数ドキュメント
            // 参照。`existing` は直後の read-merge-write にのみ使い、他 FK が
            // 既にこの行へ適用した書き換えを正しく引き継ぐ）。
            let Some(original_values) = original_snapshot.get(id) else {
                return Err(internal(
                    "referential action pre-image snapshot missing for an updated row",
                ));
            };
            pre_images.record(*id, original_values.clone());

            let assignments =
                build_action_assignments(child_schema, &fk_indices, action, new_key_values)?;

            // `visibility` は既存行のものを維持する（SET で触れない列と同じ扱い。
            // `tenant::update_row_columns_unchecked` と同じ契約）。`existing` は
            // 直後の `merge_row_for_update` へ move するため先に控える。
            let visibility = existing.visibility;
            let (embedding, metadata) =
                crate::tenant::merge_row_for_update(child_schema, existing, &assignments)
                    .map_err(TenantWriteError::Catalog)?;
            let metadata = match &generated {
                Some(g) if !generated_changed.is_empty() => {
                    crate::tenant::recompute_generated_metadata(
                        g,
                        child_schema,
                        id.legacy_id(),
                        &embedding,
                        &metadata,
                        &generated_changed,
                    )?
                }
                _ => metadata,
            };
            let row_input = crate::storage::RowInput {
                tenant_id,
                visibility,
                embedding: &embedding,
                metadata: &metadata,
            };
            let encoded =
                crate::storage::encode_row(&row_input).map_err(TenantWriteError::Storage)?;
            row_table
                .insert(key, encoded.as_slice())
                .map_err(CatalogError::from)?;
            // commit 記録の行の足跡: 連鎖で書き換わった子行。可視性は不変のため更新後の行で前後を表す。
            crate::storage::commit_log::note_row_bytes(
                write_txn,
                &child_schema.name,
                encoded.as_slice(),
            );
        }
    }
    // 再計算した生成列も孫段へ変更列として渡す（孫の FK が生成列を参照する連鎖を見逃さない）。
    let mut changed = fk_indices;
    changed.extend(generated_changed);
    changed.sort_unstable();
    changed.dedup();
    Ok((PropagatedChange::ColumnsUpdated(changed), Some(pre_images)))
}

#[cfg(test)]
mod tests {
    /// `ConstraintModes` の実効モード・優先順位・savepoint の写し（Issue #4242）。
    #[test]
    fn constraint_modes_precedence_and_savepoint_copy() {
        use super::{ConstraintModes, ConstraintTarget};
        use crate::catalog::{ForeignKeyDef, ForeignKeyDeferrability as D, ReferentialAction};
        let fk = |name: &str, d: D| {
            ForeignKeyDef::new(
                vec!["a".into()],
                "p".into(),
                vec!["id".into()],
                ReferentialAction::NoAction,
                ReferentialAction::NoAction,
            )
            .with_name(name.into())
            .with_options(crate::catalog::ForeignKeyMatch::Simple, d)
        };
        let nd = fk("nd", D::NotDeferrable);
        let ii = fk("ii", D::DeferrableInitiallyImmediate);
        let id = fk("id_", D::DeferrableInitiallyDeferred);
        let m = ConstraintModes::default();
        assert!(!m.effective_deferred("c", &nd));
        assert!(!m.effective_deferred("c", &ii));
        assert!(m.effective_deferred("c", &id));

        let all_def = m.with_applied(&ConstraintTarget::All, true);
        assert!(all_def.deferred_ever());
        assert!(
            !all_def.effective_deferred("c", &nd),
            "NOT DEFERRABLE は不変"
        );
        assert!(all_def.effective_deferred("c", &ii));

        let one =
            ConstraintTarget::Fks([("c".to_string(), "ii".to_string())].into_iter().collect());
        let named_imm = all_def.with_applied(&one, false);
        assert!(
            !named_imm.effective_deferred("c", &ii),
            "個別指定が ALL に優先する"
        );
        assert!(named_imm.effective_deferred("c", &id));
        assert!(
            named_imm.effective_deferred("c2", &ii),
            "鍵は子表ごと（別の表の同名は影響しない）"
        );
        let reset = named_imm.with_applied(&ConstraintTarget::All, false);
        assert!(!reset.effective_deferred("c", &id), "ALL は個別指定を消す");

        // savepoint の写しは `deferred_ever` を持たず、復元しても下ろさない。
        let snap = m.savepoint_copy();
        let mut cur = all_def.clone();
        cur.restore_from(&snap);
        assert!(cur.deferred_ever());
        assert!(!cur.effective_deferred("c", &ii));
    }

    use super::*;
    use crate::catalog::{ColumnDef, TableSchema};
    use crate::policy::PolicyContext;
    use crate::row_codec::Value;
    use crate::storage::{Storage, Visibility};
    use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

    /// 配列要素型タグ（`user_uniq` 索引キーへ永続化される値）は互いに異なり、NULL 要素
    /// マーカー（0x80）と衝突しない（Issue #1357）。既存タグ 0〜8 の値も固定する（14 は Issue #3230）。
    #[test]
    fn array_elem_tags_are_distinct_persisted_values_below_null_mark() {
        use crate::catalog::ArrayElemType as E;
        let elems = [
            (E::Text, 0u8),
            (E::Bool, 1),
            (E::Integer, 2),
            (E::BigInt, 3),
            (E::Real, 4),
            (E::Double, 5),
            (E::Date, 6),
            (E::Timestamp, 7),
            (E::Uuid, 8),
            (
                E::Numeric {
                    precision: 10,
                    scale: 2,
                },
                9,
            ),
            (E::Bytea, 10),
            (E::Json, 11),
            (E::Jsonb, 12),
            (E::Enum, 13),
            // `VARCHAR`／`CHAR(n)` は TEXT と同じタグ 0 を共有する（Issue #3231）。新規値の経路
            // （`ArrayValue::elem()` = Text）と既存行の経路（列宣言の要素型）で同じキーになる。
            (E::Varchar(Some(10)), 0),
            (E::Bpchar(10), 0),
            // Issue #3230 の新規採番（既存値は振り直さない）。
            (E::SmallInt, 14),
            // Issue #3232 の新規採番（既存値は振り直さない）。
            (E::Time, 15),
            // Issue #3235 の新規採番（既存値は振り直さない）。
            (E::Bit(4), 18),
            // Issue #3234 の新規採番（既存値は振り直さない）。
            (E::Interval, 17),
            // Issue #3233 の新規採番（既存値は振り直さない）。
            (E::TimestampTz, 16),
        ];
        // 全要素型を網羅していること（要素型の追加時に永続タグの決定を強制する。Issue #3229）。
        assert_eq!(elems.len(), E::ALL_KINDS.len());
        let mut seen = std::collections::BTreeSet::new();
        for (elem, expected) in elems {
            assert_eq!(E::ALL_KINDS[elem.kind_ordinal()], elem);
            let tag = array_elem_tag(elem);
            assert_eq!(tag, expected, "persisted tag must not be renumbered");
            assert!(tag < ARRAY_KEY_DIMS_MARK);
            // TEXT の別名（`VARCHAR`／`CHAR(n)`）以外は互いに異なるタグを持つ。
            if !matches!(elem, E::Varchar(_) | E::Bpchar(_)) {
                assert!(seen.insert(tag), "duplicate tag {tag}");
            }
        }
        assert_eq!(array_elem_tag(E::Varchar(None)), array_elem_tag(E::Text));
        // 永続化されるマーカーの値も固定する（Issue #1605）。
        assert_eq!(ARRAY_KEY_NULL_MARK, 0x80);
        assert_eq!(ARRAY_KEY_DIMS_MARK, 0x40);
    }

    fn tmp_storage(label: &str) -> (Storage, CleanupGuard) {
        let path = unique_db_path(label);
        let guard = CleanupGuard(path.clone());
        (Storage::open(&path).expect("open storage"), guard)
    }

    fn ctx(tenant: &'static str) -> PolicyContext {
        PolicyContext::new(tenant).expect("valid tenant id")
    }

    #[test]
    fn no_primary_key_is_a_no_op() {
        let (storage, _guard) = tmp_storage("constraint-no-pk");
        let schema = TableSchema::new(
            "docs",
            vec![ColumnDef::new(
                "body",
                crate::catalog::ColumnType::Text,
                true,
            )],
        );
        storage.create_table(&schema).expect("create table");
        let write_txn = storage.begin_write_txn().expect("begin write");
        enforce_unique_keys_in_txn(
            &write_txn,
            "docs",
            &schema,
            "tenant-a",
            &[
                RowId::from_legacy_id(1),
                RowId::from_legacy_id(2),
                RowId::from_legacy_id(3),
            ],
        )
        .expect("no primary key must be a no-op");
        write_txn.abort().expect("abort");
    }

    #[test]
    fn detects_duplicate_within_same_batch() {
        let (storage, _guard) = tmp_storage("constraint-batch-dup");
        let schema = TableSchema::new(
            "docs",
            vec![ColumnDef::new(
                "code",
                crate::catalog::ColumnType::Text,
                false,
            )],
        )
        .with_primary_key(vec!["code".to_string()]);
        storage.create_table(&schema).expect("create table");

        let write_txn = storage.begin_write_txn().expect("begin write");
        {
            let mut table = write_txn
                .open_table(crate::catalog::user_rows_table_def(
                    &crate::catalog::user_rows_table_name("docs"),
                ))
                .expect("open row table");
            for id in [1u64, 2u64] {
                let metadata = crate::row_codec::encode_scalar_columns(
                    &schema,
                    &[Value::Text("same-code".to_string())],
                )
                .expect("encode scalar columns");
                let row = crate::storage::RowInput {
                    tenant_id: "tenant-a",
                    visibility: Visibility::Public,
                    embedding: &[],
                    metadata: &metadata,
                };
                let encoded = crate::storage::encode_row(&row).expect("encode row");
                table
                    .insert(("tenant-a", id), encoded.as_slice())
                    .expect("insert row");
            }
        }
        let err = enforce_unique_keys_in_txn(
            &write_txn,
            "docs",
            &schema,
            "tenant-a",
            &[RowId::from_legacy_id(1), RowId::from_legacy_id(2)],
        )
        .expect_err("duplicate primary key within the same batch must be rejected");
        assert!(matches!(err, TenantWriteError::UniqueViolation));
        write_txn.abort().expect("abort");
    }

    /// 行テーブルへ生の行を `rowid` キーで書く（宣言 PK 値と rowid をずらす索引層の単体試験用。
    /// 公開 API・ゲートは通さず、索引層だけを直接呼ぶ。Issue #2194）。
    fn put_raw_row_at(
        write_txn: &redb::WriteTransaction,
        schema: &TableSchema,
        rowid: u64,
        code: &str,
    ) {
        let mut table = write_txn
            .open_table(crate::catalog::user_rows_table_def(
                &crate::catalog::user_rows_table_name("docs"),
            ))
            .expect("open row table");
        let metadata =
            crate::row_codec::encode_scalar_columns(schema, &[Value::Text(code.to_string())])
                .expect("encode scalar columns");
        let row = crate::storage::RowInput {
            tenant_id: "tenant-a",
            visibility: Visibility::Public,
            embedding: &[],
            metadata: &metadata,
        };
        let encoded = crate::storage::encode_row(&row).expect("encode row");
        table
            .insert(
                row_key("tenant-a", RowId::from_allocated(rowid)),
                encoded.as_slice(),
            )
            .expect("insert row");
    }

    /// 索引層は行参照を rowid で扱い、キー値（PK 値）とは独立に動く（rowid が 1000 以降で値と
    /// ずれても、一意性違反の検出・stale 正引きの上書き・逆引きの後片付けが成立する。TABLE-23）。
    #[test]
    fn unique_index_works_when_rowid_differs_from_key_value() {
        let (storage, _guard) = tmp_storage("constraint-rowid-ne-value");
        let schema = TableSchema::new(
            "docs",
            vec![ColumnDef::new(
                "code",
                crate::catalog::ColumnType::Text,
                false,
            )],
        )
        .with_primary_key(vec!["code".to_string()]);
        storage.create_table(&schema).expect("create table");
        let r1000 = RowId::from_allocated(1000);
        let r1001 = RowId::from_allocated(1001);
        let r2000 = RowId::from_allocated(2000);

        let write_txn = storage.begin_write_txn().expect("begin write");
        put_raw_row_at(&write_txn, &schema, 1000, "a");
        enforce_unique_keys_in_txn(&write_txn, "docs", &schema, "tenant-a", &[r1000])
            .expect("first row is unique");
        // 別 rowid が同じキー値を持つと違反。
        put_raw_row_at(&write_txn, &schema, 1001, "a");
        let err = enforce_unique_keys_in_txn(&write_txn, "docs", &schema, "tenant-a", &[r1001])
            .expect_err("same key under another rowid must conflict");
        assert!(matches!(err, TenantWriteError::UniqueViolation));
        write_txn.abort().expect("abort");

        // 行削除 + 後片付け後は、同じキー値を別 rowid が取得できる。
        let write_txn = storage.begin_write_txn().expect("begin write");
        put_raw_row_at(&write_txn, &schema, 1000, "a");
        enforce_unique_keys_in_txn(&write_txn, "docs", &schema, "tenant-a", &[r1000])
            .expect("first row is unique");
        {
            let mut table = write_txn
                .open_table(crate::catalog::user_rows_table_def(
                    &crate::catalog::user_rows_table_name("docs"),
                ))
                .expect("open row table");
            table
                .remove(row_key("tenant-a", r1000))
                .expect("remove row");
        }
        forget_unique_index_rows_in_txn(&write_txn, "docs", &schema, "tenant-a", &[r1000])
            .expect("forget");
        put_raw_row_at(&write_txn, &schema, 2000, "a");
        enforce_unique_keys_in_txn(&write_txn, "docs", &schema, "tenant-a", &[r2000])
            .expect("key is free after the owner row was removed");
        write_txn.abort().expect("abort");
    }

    /// 子の存在検査の経路は親の行識別方式で決まる: 従来方式の親の `id` 参照は物理キー点照会
    /// （`Ids`）、採番方式の親の `id` 参照は列参照（`Keys`）になる（Issue #3179）。
    #[test]
    fn required_parent_keys_path_depends_on_parent_row_identity() {
        let fk = ForeignKeyDef::new(
            vec!["author".to_string()],
            "parent".to_string(),
            vec!["id".to_string()],
            ReferentialAction::NoAction,
            ReferentialAction::NoAction,
        );
        let allocated = TableSchema::new(
            "parent",
            vec![ColumnDef::new(
                "id",
                crate::catalog::ColumnType::BigInt,
                false,
            )],
        )
        .with_row_identity(crate::catalog::RowIdentity::Allocated);
        let legacy = TableSchema::new(
            "parent",
            vec![ColumnDef::new("k", crate::catalog::ColumnType::Text, false)],
        );
        assert!(matches!(
            RequiredParentKeys::new(&fk, &allocated),
            RequiredParentKeys::Keys(_)
        ));
        assert!(matches!(
            RequiredParentKeys::new(&fk, &legacy),
            RequiredParentKeys::Ids(_)
        ));
    }

    /// `id` 参照 FK の参照先解決は、採番方式の親を固定文言で fail-closed に拒否する（Issue #2194）。
    #[test]
    fn id_reference_resolution_rejects_allocated_parent() {
        let parent = TableSchema::new(
            "parent",
            vec![ColumnDef::new("k", crate::catalog::ColumnType::Text, false)],
        )
        .with_row_identity(crate::catalog::RowIdentity::Allocated);
        let err = parent_row_key_by_id_value(&parent, "tenant-a", 1).expect_err("must reject");
        assert!(matches!(
            err,
            TenantWriteError::Catalog(ref e) if crate::catalog::is_row_identity_unsupported(e)
        ));
        let err = referenced_id_value_of_removed_row(&parent, RowId::from_allocated(7))
            .expect_err("must reject");
        assert!(matches!(
            err,
            TenantWriteError::Catalog(ref e) if crate::catalog::is_row_identity_unsupported(e)
        ));
        let legacy = TableSchema::new(
            "parent",
            vec![ColumnDef::new("k", crate::catalog::ColumnType::Text, false)],
        );
        assert_eq!(
            parent_row_key_by_id_value(&legacy, "t", 5).expect("legacy"),
            ("t", 5)
        );
        assert_eq!(
            referenced_id_value_of_removed_row(&legacy, RowId::from_legacy_id(9)).expect("legacy"),
            9
        );
    }

    #[test]
    fn detects_conflict_against_existing_tenant_row() {
        let (storage, _guard) = tmp_storage("constraint-existing-row");
        let schema = TableSchema::new(
            "docs",
            vec![ColumnDef::new(
                "code",
                crate::catalog::ColumnType::Text,
                false,
            )],
        )
        .with_primary_key(vec!["code".to_string()]);
        storage.create_table(&schema).expect("create table");

        crate::tenant::insert_typed_row(
            &storage,
            "docs",
            &ctx("tenant-a"),
            1,
            Visibility::Public,
            &[Value::Text("dup-code".to_string())],
            &crate::recovery::required_op_id::OperationId::parse("op-1").expect("op id"),
        )
        .expect("first insert must succeed");

        let write_txn = storage.begin_write_txn().expect("begin write");
        {
            let mut table = write_txn
                .open_table(crate::catalog::user_rows_table_def(
                    &crate::catalog::user_rows_table_name("docs"),
                ))
                .expect("open row table");
            let metadata = crate::row_codec::encode_scalar_columns(
                &schema,
                &[Value::Text("dup-code".to_string())],
            )
            .expect("encode scalar columns");
            let row = crate::storage::RowInput {
                tenant_id: "tenant-a",
                visibility: Visibility::Public,
                embedding: &[],
                metadata: &metadata,
            };
            let encoded = crate::storage::encode_row(&row).expect("encode row");
            table
                .insert(("tenant-a", 2u64), encoded.as_slice())
                .expect("insert row");
        }
        let err = enforce_unique_keys_in_txn(
            &write_txn,
            "docs",
            &schema,
            "tenant-a",
            &[RowId::from_legacy_id(2)],
        )
        .expect_err("conflict against an existing tenant row must be rejected");
        assert!(matches!(err, TenantWriteError::UniqueViolation));
        write_txn.abort().expect("abort");
    }

    #[test]
    fn different_tenants_may_share_the_same_primary_key_value() {
        let (storage, _guard) = tmp_storage("constraint-cross-tenant");
        let schema = TableSchema::new(
            "docs",
            vec![ColumnDef::new(
                "code",
                crate::catalog::ColumnType::Text,
                false,
            )],
        )
        .with_primary_key(vec!["code".to_string()]);
        storage.create_table(&schema).expect("create table");

        crate::tenant::insert_typed_row(
            &storage,
            "docs",
            &ctx("tenant-a"),
            1,
            Visibility::Public,
            &[Value::Text("shared-code".to_string())],
            &crate::recovery::required_op_id::OperationId::parse("op-a").expect("op id"),
        )
        .expect("tenant-a insert must succeed");

        // 別テナントは同じ主キー値を持つ行を問題なく挿入できる（RLS-9・TABLE-16）。
        crate::tenant::insert_typed_row(
            &storage,
            "docs",
            &ctx("tenant-b"),
            1,
            Visibility::Public,
            &[Value::Text("shared-code".to_string())],
            &crate::recovery::required_op_id::OperationId::parse("op-b").expect("op id"),
        )
        .expect("tenant-b insert must succeed even with the same primary key value");
    }

    #[test]
    fn self_update_does_not_conflict_with_its_own_previous_value() {
        let (storage, _guard) = tmp_storage("constraint-self-update");
        let schema = TableSchema::new(
            "docs",
            vec![ColumnDef::new(
                "code",
                crate::catalog::ColumnType::Text,
                false,
            )],
        )
        .with_primary_key(vec!["code".to_string()]);
        storage.create_table(&schema).expect("create table");

        crate::tenant::insert_typed_row(
            &storage,
            "docs",
            &ctx("tenant-a"),
            1,
            Visibility::Public,
            &[Value::Text("code-1".to_string())],
            &crate::recovery::required_op_id::OperationId::parse("op-1").expect("op id"),
        )
        .expect("insert must succeed");

        // 同じ id への UPDATE（値は変えない）は自己衝突しない
        // （id ベースの自己除外。§モジュールドキュメント参照）。
        let write_txn = storage.begin_write_txn().expect("begin write");
        let schema_reloaded =
            crate::catalog::require_table_schema_write(&write_txn, "docs").expect("schema");
        enforce_unique_keys_in_txn(
            &write_txn,
            "docs",
            &schema_reloaded,
            "tenant-a",
            &[RowId::from_legacy_id(1)],
        )
        .expect("self-update with unchanged primary key must not conflict");
        write_txn.abort().expect("abort");
    }

    /// 生の行（テナント・id・スカラー値）を write トランザクション内で直接
    /// 書き込むテスト用ヘルパー（検査点を経由しない）。
    fn put_raw_row(
        write_txn: &redb::WriteTransaction,
        schema: &TableSchema,
        tenant: &str,
        id: u64,
        values: &[Value],
    ) {
        let mut table = write_txn
            .open_table(crate::catalog::user_rows_table_def(
                &crate::catalog::user_rows_table_name(&schema.name),
            ))
            .expect("open row table");
        let metadata =
            crate::row_codec::encode_scalar_columns(schema, values).expect("encode scalar columns");
        let row = crate::storage::RowInput {
            tenant_id: tenant,
            visibility: Visibility::Public,
            embedding: &[],
            metadata: &metadata,
        };
        let encoded = crate::storage::encode_row(&row).expect("encode row");
        table
            .insert((tenant, id), encoded.as_slice())
            .expect("insert row");
    }

    fn unique_schema() -> TableSchema {
        TableSchema::new(
            "docs",
            vec![
                ColumnDef::new("a", crate::catalog::ColumnType::Text, true),
                ColumnDef::new("b", crate::catalog::ColumnType::Text, true),
            ],
        )
        .with_unique_constraints(vec![crate::catalog::UniqueConstraint::new(vec![
            "a".to_string(),
            "b".to_string(),
        ])])
    }

    /// UNIQUE 制約は NULLS DISTINCT: 構成列のいずれかが NULL の行同士は衝突
    /// しない（主キーの NULL 拒否とは異なる扱い。Issue #905）。
    #[test]
    fn unique_constraint_skips_rows_with_null_component() {
        let (storage, _guard) = tmp_storage("constraint-unique-null");
        let schema = unique_schema();
        storage.create_table(&schema).expect("create table");
        let write_txn = storage.begin_write_txn().expect("begin write");
        for id in [1u64, 2u64] {
            put_raw_row(
                &write_txn,
                &schema,
                "tenant-a",
                id,
                &[Value::Text("same".to_string()), Value::Null],
            );
        }
        enforce_unique_keys_in_txn(
            &write_txn,
            "docs",
            &schema,
            "tenant-a",
            &[RowId::from_legacy_id(1), RowId::from_legacy_id(2)],
        )
        .expect("rows with a NULL component must not conflict");
        write_txn.abort().expect("abort");
    }

    /// 複合 UNIQUE 制約は全構成列が一致した場合のみ衝突し、既存行との衝突も
    /// 同一テナント内に限って検出する。
    #[test]
    fn composite_unique_constraint_detects_full_match_within_tenant_only() {
        let (storage, _guard) = tmp_storage("constraint-unique-composite");
        let schema = unique_schema();
        storage.create_table(&schema).expect("create table");
        let write_txn = storage.begin_write_txn().expect("begin write");
        let xy = [Value::Text("x".to_string()), Value::Text("y".to_string())];
        put_raw_row(&write_txn, &schema, "tenant-b", 1, &xy);
        put_raw_row(
            &write_txn,
            &schema,
            "tenant-a",
            1,
            &[Value::Text("x".to_string()), Value::Text("z".to_string())],
        );
        put_raw_row(&write_txn, &schema, "tenant-a", 2, &xy);
        // tenant-b の同値・tenant-a の部分一致とは衝突しない。
        enforce_unique_keys_in_txn(
            &write_txn,
            "docs",
            &schema,
            "tenant-a",
            &[RowId::from_legacy_id(2)],
        )
        .expect("partial match and other tenants' values must not conflict");
        put_raw_row(&write_txn, &schema, "tenant-a", 3, &xy);
        let err = enforce_unique_keys_in_txn(
            &write_txn,
            "docs",
            &schema,
            "tenant-a",
            &[RowId::from_legacy_id(3)],
        )
        .expect_err("full match within the tenant must conflict");
        assert!(matches!(err, TenantWriteError::UniqueViolation));
        write_txn.abort().expect("abort");
    }

    /// 制約追加前の既存行重複判定（`table_has_duplicate_unique_key`）は
    /// テナントごとに独立し、NULL を含む行を対象外とする。
    #[test]
    fn table_has_duplicate_unique_key_is_scoped_per_tenant_and_skips_nulls() {
        let (storage, _guard) = tmp_storage("constraint-unique-alter-scan");
        let schema = TableSchema::new(
            "docs",
            vec![ColumnDef::new("a", crate::catalog::ColumnType::Text, true)],
        );
        storage.create_table(&schema).expect("create table");
        let write_txn = storage.begin_write_txn().expect("begin write");
        let x = [Value::Text("x".to_string())];
        put_raw_row(&write_txn, &schema, "tenant-a", 1, &x);
        put_raw_row(&write_txn, &schema, "tenant-b", 1, &x);
        put_raw_row(&write_txn, &schema, "tenant-a", 2, &[Value::Null]);
        put_raw_row(&write_txn, &schema, "tenant-a", 3, &[Value::Null]);
        let columns = vec!["a".to_string()];
        {
            let table = write_txn
                .open_table(crate::catalog::user_rows_table_def(
                    &crate::catalog::user_rows_table_name("docs"),
                ))
                .expect("open row table");
            assert!(!table_has_duplicate_unique_key(&table, &schema, &columns)
                .expect("scan must succeed"));
        }
        put_raw_row(&write_txn, &schema, "tenant-b", 2, &x);
        {
            let table = write_txn
                .open_table(crate::catalog::user_rows_table_def(
                    &crate::catalog::user_rows_table_name("docs"),
                ))
                .expect("open row table");
            assert!(table_has_duplicate_unique_key(&table, &schema, &columns)
                .expect("scan must succeed"));
        }
        write_txn.abort().expect("abort");
    }

    // --- Issue #1073: UNIQUE 制約の対象型拡張（REAL・DOUBLE PRECISION・
    // NUMERIC・JSON／JSONB・配列型）の正準キー生成 -------------------------

    /// REAL／DOUBLE PRECISION の `-0.0` は `+0.0` と同一の正準キーへ正規化される
    /// （`push_canonical_component` が `scalar_float::canonicalize_*` を経由する）。
    /// 非有限値（NaN）は `row_codec` の encode 側が既に拒否するため通常到達
    /// しないが、defense in depth として本関数レベルでも `Err` を確認する。
    #[test]
    fn push_canonical_component_normalizes_real_and_double_negative_zero() {
        let mut neg = Vec::new();
        push_canonical_component(&mut neg, ScalarRef::Real(-0.0)).expect("finite");
        let mut pos = Vec::new();
        push_canonical_component(&mut pos, ScalarRef::Real(0.0)).expect("finite");
        assert_eq!(neg, pos);

        let mut neg_d = Vec::new();
        push_canonical_component(&mut neg_d, ScalarRef::Double(-0.0)).expect("finite");
        let mut pos_d = Vec::new();
        push_canonical_component(&mut pos_d, ScalarRef::Double(0.0)).expect("finite");
        assert_eq!(neg_d, pos_d);

        let mut nan_out = Vec::new();
        assert!(push_canonical_component(&mut nan_out, ScalarRef::Real(f32::NAN)).is_err());
        let mut nan_out_d = Vec::new();
        assert!(push_canonical_component(&mut nan_out_d, ScalarRef::Double(f64::NAN)).is_err());
    }

    /// NUMERIC は末尾ゼロを除去した最簡表現で同一キーになる（`1.50` と `1.5`）。
    #[test]
    fn push_canonical_component_normalizes_numeric_trailing_zeros() {
        let a = crate::numeric::Decimal::from_parts(150, 2).expect("valid decimal"); // 1.50
        let b = crate::numeric::Decimal::from_parts(15, 1).expect("valid decimal"); // 1.5
        let mut out_a = Vec::new();
        push_canonical_component(&mut out_a, ScalarRef::Numeric(a)).expect("ok");
        let mut out_b = Vec::new();
        push_canonical_component(&mut out_b, ScalarRef::Numeric(b)).expect("ok");
        assert_eq!(out_a, out_b);

        // 末尾ゼロを持たない異なる値は別キーになる。
        let c = crate::numeric::Decimal::from_parts(151, 2).expect("valid decimal"); // 1.51
        let mut out_c = Vec::new();
        push_canonical_component(&mut out_c, ScalarRef::Numeric(c)).expect("ok");
        assert_ne!(out_a, out_c);
    }

    fn extended_types_schema() -> TableSchema {
        TableSchema::new(
            "docs",
            vec![
                ColumnDef::new("r", crate::catalog::ColumnType::Real, true),
                ColumnDef::new(
                    "n",
                    crate::catalog::ColumnType::Numeric {
                        precision: 10,
                        scale: 2,
                    },
                    true,
                ),
                ColumnDef::new("j", crate::catalog::ColumnType::Json, true),
                ColumnDef::new(
                    "arr",
                    crate::catalog::ColumnType::Array(
                        crate::catalog::ArrayType::new(crate::catalog::ArrayElemType::Text, 8)
                            .expect("valid array type"),
                    ),
                    true,
                ),
            ],
        )
        .with_unique_constraints(vec![
            crate::catalog::UniqueConstraint::new(vec!["j".to_string()]),
            crate::catalog::UniqueConstraint::new(vec!["arr".to_string()]),
        ])
    }

    /// JSON 列は正準化前のテキスト表現（キー順・空白）が異なっても値として
    /// 等価なら UNIQUE 制約に違反する（`json::canonical_equality_text` 経由。
    /// Issue #1073）。
    #[test]
    fn unique_constraint_on_json_column_detects_value_equal_but_textually_different_rows() {
        let (storage, _guard) = tmp_storage("constraint-unique-json");
        let schema = extended_types_schema();
        storage.create_table(&schema).expect("create table");
        let write_txn = storage.begin_write_txn().expect("begin write");
        let row = |json: &str| {
            vec![
                Value::Null,
                Value::Null,
                Value::Json(json.to_string()),
                Value::Null,
            ]
        };
        put_raw_row(&write_txn, &schema, "tenant-a", 1, &row(r#"{"a":1,"b":2}"#));
        enforce_unique_keys_in_txn(
            &write_txn,
            "docs",
            &schema,
            "tenant-a",
            &[RowId::from_legacy_id(1)],
        )
        .expect("first row must succeed");
        // キー順・空白だけが異なるが値として等価な JSON テキスト。
        put_raw_row(
            &write_txn,
            &schema,
            "tenant-a",
            2,
            &row(r#"{ "b": 2, "a": 1 }"#),
        );
        let err = enforce_unique_keys_in_txn(
            &write_txn,
            "docs",
            &schema,
            "tenant-a",
            &[RowId::from_legacy_id(2)],
        )
        .expect_err("value-equal JSON must conflict despite differing text");
        assert!(matches!(err, TenantWriteError::UniqueViolation));
        write_txn.abort().expect("abort");
    }

    /// 配列列の UNIQUE 制約は要素順を区別する（`{a,b}` と `{b,a}` は衝突しない）。
    #[test]
    fn unique_constraint_on_array_column_distinguishes_element_order() {
        let (storage, _guard) = tmp_storage("constraint-unique-array");
        let schema = extended_types_schema();
        storage.create_table(&schema).expect("create table");
        let write_txn = storage.begin_write_txn().expect("begin write");
        let row = |items: &[&str]| {
            vec![
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Array(crate::row_codec::ArrayValue::Text(
                    items.iter().map(|s| Some(s.to_string())).collect(),
                )),
            ]
        };
        put_raw_row(&write_txn, &schema, "tenant-a", 1, &row(&["a", "b"]));
        enforce_unique_keys_in_txn(
            &write_txn,
            "docs",
            &schema,
            "tenant-a",
            &[RowId::from_legacy_id(1)],
        )
        .expect("first row must succeed");
        // 要素順が異なる配列は衝突しない。
        put_raw_row(&write_txn, &schema, "tenant-a", 2, &row(&["b", "a"]));
        enforce_unique_keys_in_txn(
            &write_txn,
            "docs",
            &schema,
            "tenant-a",
            &[RowId::from_legacy_id(2)],
        )
        .expect("different element order must not conflict");
        // 完全一致は衝突する。
        put_raw_row(&write_txn, &schema, "tenant-a", 3, &row(&["a", "b"]));
        let err = enforce_unique_keys_in_txn(
            &write_txn,
            "docs",
            &schema,
            "tenant-a",
            &[RowId::from_legacy_id(3)],
        )
        .expect_err("identical array must conflict");
        assert!(matches!(err, TenantWriteError::UniqueViolation));
        write_txn.abort().expect("abort");
    }

    // --- 列参照 FK の索引未登録フォールバック（Issue #1071）---

    /// 列参照 FK（`fk.references_parent_id()` が偽）の `Removed` 分岐は、
    /// 参照先索引が未登録（索引導入前の既存データを想定）の場合に
    /// `KeyIndexDelta::lost_keys` の空集合を「変化なし」と誤解釈し、
    /// [`enforce_referencing_rows_by_scan_for_fk`] へのフォールバックを
    /// 経由せず fail-open に「違反なし」と判定してしまっていた
    /// （`docs/design/foreign-key.md` の索引化前フォールバック方針参照）。
    ///
    /// 子行を [`verify_required_parent_keys`]（FK 検査。索引を未登録なら
    /// 構築する）を経由せず直接書き込むことで、索引導入前の既存データ
    /// （子行はあるが `(children, ["parent_code"])` 索引は未登録）を再現し、
    /// この状態で親行を削除しても違反として拒否されることを確認する。
    #[test]
    fn deleting_column_referenced_parent_with_unregistered_index_is_rejected() {
        let (storage, _guard) = tmp_storage("constraint-fk-unregistered-index");
        let parent_schema = TableSchema::new(
            "parents",
            vec![ColumnDef::new(
                "code",
                crate::catalog::ColumnType::Text,
                false,
            )],
        )
        .with_unique_constraints(vec![crate::catalog::UniqueConstraint::new(vec![
            "code".to_string()
        ])]);
        storage
            .create_table(&parent_schema)
            .expect("create parent table");

        let child_schema = TableSchema::new(
            "children",
            vec![ColumnDef::new(
                "parent_code",
                crate::catalog::ColumnType::Text,
                true,
            )],
        )
        .with_foreign_keys(vec![ForeignKeyDef::new(
            vec!["parent_code".to_string()],
            "parents".to_string(),
            vec!["code".to_string()],
            ReferentialAction::NoAction,
            ReferentialAction::NoAction,
        )]);
        storage
            .create_table(&child_schema)
            .expect("create child table");

        crate::tenant::insert_typed_row(
            &storage,
            "parents",
            &ctx("tenant-a"),
            1,
            Visibility::Public,
            &[Value::Text("a".to_string())],
            &crate::recovery::required_op_id::OperationId::parse("op-parent").expect("op id"),
        )
        .expect("parent insert must succeed");

        // FK 検査（`verify_required_parent_keys`）を経由しない直接書き込みで、
        // 索引導入前の既存データ（子行はあるが索引は未登録）を再現する。
        {
            let write_txn = storage.begin_write_txn().expect("begin write");
            put_raw_row(
                &write_txn,
                &child_schema,
                "tenant-a",
                1,
                &[Value::Text("a".to_string())],
            );
            write_txn.commit_raw_for_test().expect("commit");
        }

        let err = crate::tenant::delete_row(
            &storage,
            "parents",
            &ctx("tenant-a"),
            1,
            &crate::recovery::required_op_id::OperationId::parse("op-del").expect("op id"),
        )
        .expect_err("deleting a still-referenced parent row must be rejected");
        assert!(matches!(err, TenantWriteError::ForeignKeyViolation));
    }

    // --- `collect_action_targets` の `Removed` 分岐: 限定版とフォールバックの違い ---
    //
    // `INITIALLY DEFERRED` な `FOREIGN KEY` は、あるトランザクション内の先行の文が
    // 参照先行を削除した直後（後続の文でまだ解消されていない間）は、子行が一時的に
    // 合法な孤立行になり得る。`pre_images` に「今回の呼び出しが対象にした削除」
    // だけを積んで [`collect_action_targets`] に渡す限定版は、この無関係な孤立行を
    // 連鎖対象に含めてはならない。`pre_images` を渡さないフォールバック（グローバル
    // スキャン）はこの区別ができず、無関係な孤立行まで含めてしまう——これが
    // 限定版を常に選べるようにする（`tenant.rs` の pre-image 記録）ことの理由。
    // 本テストは両分岐を直接呼び分け、この違いを固定する。
    #[test]
    fn collect_action_targets_removed_branch_excludes_unrelated_pre_existing_orphan() {
        let (storage, _guard) = tmp_storage("constraint-collect-targets-removed");
        let parent_schema = TableSchema::new(
            "parents",
            vec![ColumnDef::new(
                "name",
                crate::catalog::ColumnType::Text,
                true,
            )],
        );
        let child_schema = TableSchema::new(
            "children",
            vec![ColumnDef::new(
                "parent_id",
                crate::catalog::ColumnType::BigInt,
                true,
            )],
        );
        storage
            .create_table(&parent_schema)
            .expect("create parents");
        storage
            .create_table(&child_schema)
            .expect("create children");

        // `id` 参照 FK（`REFERENCES parents` の参照先列省略と同じ表現。D2）。
        let fk = ForeignKeyDef::new(
            vec!["parent_id".to_string()],
            "parents".to_string(),
            vec![crate::catalog::FOREIGN_KEY_PARENT_ID_COLUMN.to_string()],
            ReferentialAction::Cascade,
            ReferentialAction::NoAction,
        );

        let write_txn = storage.begin_write_txn().expect("begin write");
        // 現存する親行（id=1）。今回の削除とは無関係で、その子行は絶対に触れない。
        put_raw_row(
            &write_txn,
            &parent_schema,
            "tenant-a",
            1,
            &[Value::Text("keep".to_string())],
        );
        // id=9 の親行は既に存在しない——`INITIALLY DEFERRED` の下で先行の文が
        // 削除済みだが、この文より後の文で再投入される予定の一時的な合法孤立行を
        // 子に持つ、と仮定する。今回の呼び出しの `pre_images` には積まない
        // （＝この文が削除した行ではない）。
        put_raw_row(
            &write_txn,
            &child_schema,
            "tenant-a",
            100,
            &[Value::BigInt(9)],
        );
        // id=5 が「今回の文が実際に削除した親行」。その子行だけが連鎖対象になる。
        put_raw_row(
            &write_txn,
            &child_schema,
            "tenant-a",
            101,
            &[Value::BigInt(5)],
        );
        // 現存する親（id=1）を参照する子行。絶対に対象外。
        put_raw_row(
            &write_txn,
            &child_schema,
            "tenant-a",
            102,
            &[Value::BigInt(1)],
        );

        let mut pre_images = UpdatedKeyPreImages::new();
        pre_images.record(
            RowId::from_legacy_id(5),
            vec![Value::Text("removed".to_string())],
        );

        let limited = collect_action_targets(
            &write_txn,
            "parents",
            &parent_schema,
            &child_schema,
            &fk,
            "tenant-a",
            &PropagatedChange::Removed,
            Some(&pre_images),
            ReferentialAction::Cascade,
            MAX_REFERENTIAL_ACTION_ROWS,
        )
        .expect("limited scan must succeed");
        let limited_ids: HashSet<u64> = limited.into_iter().map(|(id, _)| id.legacy_id()).collect();
        assert_eq!(
            limited_ids,
            HashSet::from([101]),
            "限定版は今回削除された親（id=5）の子行だけを対象にし、\
             無関係な既存孤立行（id=100・親 id=9）も現存する親の子行（id=102）も含めない"
        );

        // フォールバック（`pre_images` 無し）は「現在の親に存在しないキーを持つ
        // 子行全体」を対象にするため、無関係な孤立行（id=100）まで含んでしまう
        // ——これが限定版を優先しなければならない理由そのものを固定する。
        let fallback = collect_action_targets(
            &write_txn,
            "parents",
            &parent_schema,
            &child_schema,
            &fk,
            "tenant-a",
            &PropagatedChange::Removed,
            None,
            ReferentialAction::Cascade,
            MAX_REFERENTIAL_ACTION_ROWS,
        )
        .expect("fallback scan must succeed");
        let fallback_ids: HashSet<u64> =
            fallback.into_iter().map(|(id, _)| id.legacy_id()).collect();
        assert_eq!(
            fallback_ids,
            HashSet::from([100, 101]),
            "フォールバックは無関係な既存孤立行（id=100）も連鎖対象に含めてしまう"
        );

        write_txn.abort().expect("abort");
    }

    /// [`collect_action_targets_removed_branch_excludes_unrelated_pre_existing_orphan`]
    /// は `collect_action_targets` を直接呼び分けて分岐の違いを固定するが、
    /// 実際の連鎖経路（`enforce_referencing_rows_in_txn` → `propagate_referential_actions`
    /// → `apply_referential_action` の CASCADE 子行削除 → 孫段の
    /// `collect_action_targets`）が実際に限定版を選べているかまでは検証しない。
    /// 本テストは親→子→孫の 2 段連鎖を実際の入口から発火させ、孫テーブルの
    /// 無関係な既存孤立行（`INITIALLY DEFERRED` が許す一時的な合法孤立行を想定。
    /// 孫の FK を `DeferrableInitiallyDeferred` で宣言し `FkCheckMode::ImmediateOnly`
    /// を渡すことで事後検証からも除外する）が、親削除の連鎖に巻き込まれず生き残る
    /// ことを固定する（`apply_referential_action` の CASCADE 子行削除が pre-image を `None` で返すと、
    /// 孫段がフォールバックの全走査に必ず落ち、この無関係な孤立行まで削除してしまう）。
    #[test]
    fn cascade_through_two_levels_does_not_touch_unrelated_pre_existing_grandchild_orphan() {
        let (storage, _guard) = tmp_storage("constraint-cascade-chain-orphan");
        let parent_schema = TableSchema::new(
            "parents",
            vec![ColumnDef::new(
                "name",
                crate::catalog::ColumnType::Text,
                true,
            )],
        );
        let child_schema = TableSchema::new(
            "children",
            vec![ColumnDef::new(
                "parent_id",
                crate::catalog::ColumnType::BigInt,
                true,
            )],
        )
        .with_foreign_keys(vec![ForeignKeyDef::new(
            vec!["parent_id".to_string()],
            "parents".to_string(),
            vec![crate::catalog::FOREIGN_KEY_PARENT_ID_COLUMN.to_string()],
            ReferentialAction::Cascade,
            ReferentialAction::NoAction,
        )]);
        let grandchild_schema = TableSchema::new(
            "grandchildren",
            vec![ColumnDef::new(
                "child_id",
                crate::catalog::ColumnType::BigInt,
                true,
            )],
        )
        .with_foreign_keys(vec![ForeignKeyDef::new(
            vec!["child_id".to_string()],
            "children".to_string(),
            vec![crate::catalog::FOREIGN_KEY_PARENT_ID_COLUMN.to_string()],
            ReferentialAction::Cascade,
            ReferentialAction::NoAction,
        )
        .with_options(
            ForeignKeyMatch::Simple,
            crate::catalog::ForeignKeyDeferrability::DeferrableInitiallyDeferred,
        )]);
        storage
            .create_table(&parent_schema)
            .expect("create parents");
        storage
            .create_table(&child_schema)
            .expect("create children");
        storage
            .create_table(&grandchild_schema)
            .expect("create grandchildren");

        let write_txn = storage.begin_write_txn().expect("begin write");
        put_raw_row(
            &write_txn,
            &parent_schema,
            "tenant-a",
            1,
            &[Value::Text("p1".to_string())],
        );
        put_raw_row(
            &write_txn,
            &child_schema,
            "tenant-a",
            10,
            &[Value::BigInt(1)],
        );
        // 削除対象の子（id=10）にぶら下がる孫。連鎖で一緒に削除されるべき。
        put_raw_row(
            &write_txn,
            &grandchild_schema,
            "tenant-a",
            100,
            &[Value::BigInt(10)],
        );
        // 無関係な既存孤立行: 参照先の子（id=99）はそもそも存在しない
        // （`INITIALLY DEFERRED` が許す、別の文が作った一時的な合法孤立行を想定）。
        // 今回の親削除の連鎖には一切関係がなく、生き残らなければならない。
        put_raw_row(
            &write_txn,
            &grandchild_schema,
            "tenant-a",
            101,
            &[Value::BigInt(99)],
        );

        // `id=1` の親行を「今回の文が削除した」ことを模す（`tenant.rs` の削除
        // 経路と同じ契約: 削除前の全列値を `pre_images` に積んでから物理行を消す）。
        {
            let mut table = write_txn
                .open_table(crate::catalog::user_rows_table_def(
                    &crate::catalog::user_rows_table_name("parents"),
                ))
                .expect("open parents row table");
            table.remove(("tenant-a", 1u64)).expect("remove parent row");
        }
        let mut pre_images = UpdatedKeyPreImages::new();
        pre_images.record(
            RowId::from_legacy_id(1),
            vec![Value::Text("p1".to_string())],
        );

        enforce_referencing_rows_in_txn(
            &write_txn,
            "parents",
            &parent_schema,
            "tenant-a",
            ReferencedRowsChange::Removed {
                ids: &[RowId::from_legacy_id(1)],
            },
            Some(&pre_images),
            FkCheckMode::ImmediateOnly,
        )
        .expect("cascade through two levels must succeed");

        let children_table = write_txn
            .open_table(crate::catalog::user_rows_table_def(
                &crate::catalog::user_rows_table_name("children"),
            ))
            .expect("open children row table");
        assert!(
            children_table
                .get(("tenant-a", 10u64))
                .expect("read children")
                .is_none(),
            "親削除に連動して子行（id=10）は連鎖削除される"
        );
        let grandchildren_table = write_txn
            .open_table(crate::catalog::user_rows_table_def(
                &crate::catalog::user_rows_table_name("grandchildren"),
            ))
            .expect("open grandchildren row table");
        assert!(
            grandchildren_table
                .get(("tenant-a", 100u64))
                .expect("read grandchildren")
                .is_none(),
            "削除された子行（id=10）にぶら下がる孫行（id=100）は連鎖削除される"
        );
        assert!(
            grandchildren_table
                .get(("tenant-a", 101u64))
                .expect("read grandchildren")
                .is_some(),
            "今回の連鎖と無関係な既存孤立行（id=101）はフォールバック走査に \
             巻き込まれず生き残らなければならない"
        );

        drop(children_table);
        drop(grandchildren_table);
        write_txn.abort().expect("abort");
    }

    // --- `scan_child_fk_rows_for_keys` の行数上限判定 ---
    //
    // 全一致行を保持してから上限を判定すると、上限を大きく超える一致件数でもメモリ確保が先に走り、上限による抑制の意味を失う。
    // 本テストは (1) 一致件数が残り枠を超えると走査を打ち切って `54000` 相当のエラーを返すこと、
    // (2) 無関係なキーの行は一致件数にも結果にも一切現れないこと、を固定する。
    #[test]
    fn scan_child_fk_rows_for_keys_rejects_once_matches_exceed_remaining_budget() {
        let (storage, _guard) = tmp_storage("constraint-scan-child-fk-budget");
        let child_schema = TableSchema::new(
            "children",
            vec![ColumnDef::new(
                "parent_id",
                crate::catalog::ColumnType::BigInt,
                true,
            )],
        );
        storage
            .create_table(&child_schema)
            .expect("create children");
        let fk = ForeignKeyDef::new(
            vec!["parent_id".to_string()],
            "parents".to_string(),
            vec![crate::catalog::FOREIGN_KEY_PARENT_ID_COLUMN.to_string()],
            ReferentialAction::Cascade,
            ReferentialAction::NoAction,
        );

        let write_txn = storage.begin_write_txn().expect("begin write");
        // wanted_keys に一致する行（parent_id=5）を 3 件。
        for id in [10u64, 11, 12] {
            put_raw_row(
                &write_txn,
                &child_schema,
                "tenant-a",
                id,
                &[Value::BigInt(5)],
            );
        }
        // wanted_keys と無関係な行（parent_id=6）を多数（一致件数にもエラー
        // 判定にも影響しないことを確認する）。
        for id in [20u64, 21, 22, 23, 24] {
            put_raw_row(
                &write_txn,
                &child_schema,
                "tenant-a",
                id,
                &[Value::BigInt(6)],
            );
        }
        let wanted_keys: HashSet<ChildKey> = HashSet::from([ChildKey::Id(5)]);

        // 残り枠が一致件数（3）未満だと打ち切って `ReferentialActionLimitExceeded`。
        let err = scan_child_fk_rows_for_keys(
            &write_txn,
            &child_schema,
            &fk,
            "tenant-a",
            true,
            Some(&wanted_keys),
            2,
        )
        .expect_err("matches exceeding the remaining budget must be rejected");
        assert!(matches!(
            err,
            TenantWriteError::ReferentialActionLimitExceeded
        ));

        // 残り枠が一致件数以上なら成功し、無関係な行（parent_id=6）は結果に
        // 一切含まれない。
        let ok = scan_child_fk_rows_for_keys(
            &write_txn,
            &child_schema,
            &fk,
            "tenant-a",
            true,
            Some(&wanted_keys),
            3,
        )
        .expect("matches within the remaining budget must succeed");
        let mut matched_ids: Vec<u64> = ok
            .get(&ChildKey::Id(5))
            .expect("key 5 must be present")
            .iter()
            .map(|id| id.legacy_id())
            .collect();
        matched_ids.sort_unstable();
        assert_eq!(matched_ids, vec![10, 11, 12]);
        assert_eq!(
            ok.len(),
            1,
            "無関係なキー（parent_id=6）は一致件数にも結果にも現れない"
        );

        write_txn.abort().expect("abort");
    }

    /// `UpdatedKeyPreImages::record` は同じ `id` への 2 回目以降の呼び出しを
    /// 無視し、最初に記録した値（文実行前の真のスナップショット）を保持し続ける。呼び出し元（`tenant.rs`）は現状いずれも
    /// 1 文につき同じ id を 1 回しか記録しない契約を守っている（複数行 `UPSERT`
    /// の `UNIQUE` 対象は「同一文内で同じ対象キーを持つ複数の `VALUES` 行」を
    /// `tenant::upsert_typed_rows` が事前に拒否するため、同じ既存行が同一文内で
    /// 2 回書き換わる経路は現状到達しない）が、本関数自体の契約として単体でも
    /// 固定しておく。
    #[test]
    fn updated_key_pre_images_record_keeps_the_first_value_for_the_same_id() {
        let mut pre_images = UpdatedKeyPreImages::new();
        pre_images.record(
            RowId::from_legacy_id(1),
            vec![Value::Text("original".to_string())],
        );
        // 2 回目の呼び出し（中間状態を模す）は無視される。
        pre_images.record(
            RowId::from_legacy_id(1),
            vec![Value::Text("intermediate".to_string())],
        );
        assert_eq!(
            pre_images.old_values.get(&RowId::from_legacy_id(1)),
            Some(&vec![Value::Text("original".to_string())]),
            "2 回目以降の record は最初の値を上書きしてはならない"
        );
    }

    // ---- recode_key_for_types（Issue #1402） ----

    fn canon(parts: &[ScalarRef<'_>]) -> Vec<u8> {
        let mut out = Vec::new();
        for p in parts {
            push_canonical_component(&mut out, *p).expect("encode");
        }
        out
    }

    #[test]
    fn recode_is_identity_for_equal_types() {
        let key = canon(&[ScalarRef::Text("a"), ScalarRef::Integer(7)]);
        let tys = [&ColumnType::Text, &ColumnType::Integer];
        assert_eq!(
            recode_key_for_types(&key, &tys, &tys),
            Ok(Some(key.clone()))
        );
    }

    /// `CHAR(n)` が絡む読み替え（TABLE-31・Issue #1567）: 詰め直し・rtrim・範囲外・末尾空白付きの
    /// TEXT 値・不正 UTF-8・上限超過。
    #[test]
    fn recode_char_pairs() {
        let c3 = ColumnType::Bpchar(3);
        let c5 = ColumnType::Bpchar(5);
        let text = ColumnType::Text;
        let vc2 = ColumnType::Varchar(Some(2));
        let key = |s: &str| canon(&[ScalarRef::Text(s)]);
        // CHAR(3) <-> CHAR(5)。
        assert_eq!(
            recode_key_for_types(&key("ab "), &[&c3], &[&c5]),
            Ok(Some(key("ab   ")))
        );
        assert_eq!(
            recode_key_for_types(&key("ab   "), &[&c5], &[&c3]),
            Ok(Some(key("ab ")))
        );
        // 参照先 CHAR(3) に収まらない値は None。
        assert_eq!(
            recode_key_for_types(&key("abcd "), &[&c5], &[&c3]),
            Ok(None)
        );
        // CHAR -> TEXT は rtrim。VARCHAR(2) に収まらなければ None。
        assert_eq!(
            recode_key_for_types(&key("ab "), &[&c3], &[&text]),
            Ok(Some(key("ab")))
        );
        assert_eq!(
            recode_key_for_types(&key("ab "), &[&c3], &[&vc2]),
            Ok(Some(key("ab")))
        );
        assert_eq!(recode_key_for_types(&key("abc"), &[&c3], &[&vc2]), Ok(None));
        // TEXT -> CHAR: 詰める。末尾空白付きの値・n 超過は None。
        assert_eq!(
            recode_key_for_types(&key("ab"), &[&text], &[&c3]),
            Ok(Some(key("ab ")))
        );
        assert_eq!(
            recode_key_for_types(&key("ab "), &[&text], &[&c3]),
            Ok(None)
        );
        assert_eq!(
            recode_key_for_types(&key("abcd"), &[&text], &[&c3]),
            Ok(None)
        );
        // 不正な UTF-8 は内部矛盾として Err。
        let mut bad = vec![ColumnType::Text.unique_key_tag()];
        bad.extend_from_slice(&2u32.to_be_bytes());
        bad.extend_from_slice(&[0xff, 0xfe]);
        assert!(recode_key_for_types(&bad, &[&c3], &[&text]).is_err());
        // 型タグが想定と違う成分は Err。
        assert!(recode_key_for_types(&canon(&[ScalarRef::Integer(1)]), &[&c3], &[&c5]).is_err());
        // 詰め後が TEXT 上限を超える値は None（確保しない）。
        let huge = ColumnType::Bpchar(crate::row_codec::MAX_TEXT_FIELD_LEN + 1);
        assert_eq!(
            recode_key_for_types(&key("a"), &[&text], &[&huge]),
            Ok(None)
        );
    }

    #[test]
    fn recode_integer_bigint_round_trip_and_range() {
        let int = canon(&[ScalarRef::Text("a"), ScalarRef::Integer(-5)]);
        let big = canon(&[ScalarRef::Text("a"), ScalarRef::BigInt(-5)]);
        let src = [&ColumnType::Text, &ColumnType::Integer];
        let dst = [&ColumnType::Text, &ColumnType::BigInt];
        assert_eq!(
            recode_key_for_types(&int, &src, &dst),
            Ok(Some(big.clone()))
        );
        assert_eq!(recode_key_for_types(&big, &dst, &src), Ok(Some(int)));
        let wide = canon(&[
            ScalarRef::Text("a"),
            ScalarRef::BigInt(i64::from(i32::MAX) + 1),
        ]);
        assert_eq!(recode_key_for_types(&wide, &dst, &src), Ok(None));
    }

    /// SMALLINT は INTEGER とタグ・payload が同じだが、SMALLINT へ向かう場合は `i16` を検査する
    /// （恒等扱いにしない。Issue #1560）。
    #[test]
    fn recode_smallint_pairs_check_range_and_reject_unknown_pairs() {
        let small = ColumnType::SmallInt;
        let int = ColumnType::Integer;
        let big = ColumnType::BigInt;
        let k = |v: i32| canon(&[ScalarRef::Integer(v)]);
        let kb = |v: i64| canon(&[ScalarRef::BigInt(v)]);
        assert_eq!(
            recode_key_for_types(&k(7), &[&small], &[&int]),
            Ok(Some(k(7)))
        );
        assert_eq!(
            recode_key_for_types(&k(-32768), &[&int], &[&small]),
            Ok(Some(k(-32768)))
        );
        assert_eq!(
            recode_key_for_types(&k(32768), &[&int], &[&small]),
            Ok(None)
        );
        assert_eq!(
            recode_key_for_types(&kb(40000), &[&big], &[&small]),
            Ok(None)
        );
        assert_eq!(
            recode_key_for_types(&kb(-5), &[&big], &[&small]),
            Ok(Some(k(-5)))
        );
        assert_eq!(
            recode_key_for_types(&k(5), &[&small], &[&big]),
            Ok(Some(kb(5)))
        );
        // 型タグと型の不一致・整数以外との組は内部矛盾として Err。
        assert!(recode_key_for_types(&kb(5), &[&small], &[&int]).is_err());
        assert!(recode_key_for_types(&k(5), &[&small], &[&ColumnType::Text]).is_err());
    }

    #[test]
    fn recode_rejects_malformed_or_mismatched_keys() {
        let src = [&ColumnType::Integer];
        let dst = [&ColumnType::BigInt];
        let good = canon(&[ScalarRef::Integer(1)]);
        // 末尾の余り
        let mut trailing = good.clone();
        trailing.push(0);
        assert!(recode_key_for_types(&trailing, &src, &dst).is_err());
        // 切り詰め・長さ破損
        assert!(recode_key_for_types(&good[..good.len() - 1], &src, &dst).is_err());
        assert!(recode_key_for_types(&[], &src, &dst).is_err());
        let mut bad_len = good.clone();
        bad_len[4] = 0xFF;
        assert!(recode_key_for_types(&bad_len, &src, &dst).is_err());
        // タグと型の不一致（BIGINT のキーを INTEGER として読む）
        let big = canon(&[ScalarRef::BigInt(1)]);
        assert!(recode_key_for_types(&big, &src, &dst).is_err());
        // 整数以外の型の組・成分数不一致
        assert!(
            recode_key_for_types(&good, &[&ColumnType::Integer], &[&ColumnType::Text]).is_err()
        );
        assert!(
            recode_key_for_types(&good, &src, &[&ColumnType::BigInt, &ColumnType::BigInt]).is_err()
        );
    }

    /// INTEGER／BIGINT の `Ok(None)` 規則に浮動小数版は無い。REAL／DOUBLE PRECISION は D3 により
    /// FK 列になり得ないため、浮動小数の組は値に依らず内部矛盾として `Err`（fail-closed。Issue #1434）。
    #[test]
    fn recode_rejects_real_double_pairs_fail_closed() {
        let real = ColumnType::Real;
        let double = ColumnType::Double;
        let r2d = canon(&[ScalarRef::Real(1.5)]);
        assert!(recode_key_for_types(&r2d, &[&real], &[&double]).is_err());
        for v in [1.0e300, 0.1] {
            let d = canon(&[ScalarRef::Double(v)]);
            assert!(
                recode_key_for_types(&d, &[&double], &[&real]).is_err(),
                "{v}"
            );
        }
        let mixed = canon(&[ScalarRef::Text("a"), ScalarRef::Real(1.5)]);
        assert!(recode_key_for_types(
            &mixed,
            &[&ColumnType::Text, &real],
            &[&ColumnType::Text, &double]
        )
        .is_err());
    }
}
