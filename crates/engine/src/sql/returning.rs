//! `INSERT`／`DELETE`／`UPDATE`／UPSERT の `RETURNING` 句（Issue #873・#1182・SQL-21）の投影・
//! 行組み立てを担う。`RETURNING` が返す行は「その文が書き込んだ（削除前の）
//! 値」そのものであり、`sql::scan`／`sql::exec` の SELECT 経路が行う
//! redb 走査・RLS 述語評価は経由しない——呼び出し元（`sql::exec::
//! execute_insert_returning`／`execute_delete_returning` ほか、各 DML の
//! `*_returning` 実行入口）が既に確定させた
//! `(id, values)` を、`SELECT` の投影束縛（`sql::parser::bind_projection`）と
//! 同じ列解決規則（実カラム優先・疑似列 `id`）で `sql::exec::QueryResult` へ
//! 写像する薄い層とする（第 2 の投影実装を作らない）。スカラー式・組み込み関数の項目
//! （Issue #3249）は [`ReturningProjector`] が `sql::expr_program` で評価し、セル写像は
//! `sql::scan::computed_value_to_cell` を共有する。

use crate::catalog::TableSchema;
use crate::row_codec::ScalarRef;
use crate::row_codec::Value;
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::exec::{Cell, ColumnMeta, ResultRow};
use crate::sql::parser::ProjectedColumn;

/// 結果セット全体（テキスト・ベクトル各セルの複製バイト量の合計）の累計上限。
/// `sql::scan::MAX_SCAN_RESULT_BYTES`・`sql::exec::MAX_CANDIDATE_SCALAR_BYTES` と
/// 同じ定数（[`crate::arena::MAX_ARENA_TOTAL_BYTES`]）を流用し、確保前に検証する
/// （security.md「不安全な設計｜無制限リソース確保（DoS）」対応）。
pub(crate) const MAX_RETURNING_RESULT_BYTES: usize = crate::arena::MAX_ARENA_TOTAL_BYTES;

/// `RETURNING` を持ちうる DML の種別。`wire-server::simple_query` が
/// `CommandComplete` タグ（`INSERT 0 <n>`／`DELETE <n>`／`UPDATE <n>`）を
/// 組み立てる際の接頭辞選択に使う。
///
/// BREAKING CHANGE（Issue #3356）: `Merge` variant を追加した（`MERGE ... RETURNING` の応答。SQL-79）。
/// 網羅的に match している呼び出し元は腕を足す必要がある。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DmlCommand {
    Insert,
    Update,
    Delete,
    /// `MERGE ... RETURNING`（コマンドタグは `MERGE <n>`）。
    Merge,
}

impl DmlCommand {
    /// pg 互換の `CommandComplete` タグ接頭辞。
    pub fn tag_prefix(self) -> &'static str {
        match self {
            DmlCommand::Insert => "INSERT",
            DmlCommand::Update => "UPDATE",
            DmlCommand::Delete => "DELETE",
            DmlCommand::Merge => "MERGE",
        }
    }
}

/// `current` に `add` を加えた累計が `cap` を超えないことを確保前に検証する
/// （`sql::scan`・`sql::exec` の同名ヘルパーと同方針）。
fn try_accumulate_budget(current: usize, add: usize, cap: usize) -> Result<usize, SqlSurfaceError> {
    let next = current.saturating_add(add);
    if next > cap {
        return Err(SqlSurfaceError::payload_too_large(
            "RETURNING result exceeds capacity",
        ));
    }
    Ok(next)
}

/// テキストセルの選択的複製（累計バイト量を確保前に検証。`try_reserve_exact`
/// によりホスト側メモリ不足時も abort ではなく `Err` を返す）。
fn try_alloc_text_for_budget(
    text: &str,
    budget: &mut usize,
    cap: usize,
) -> Result<String, SqlSurfaceError> {
    *budget = try_accumulate_budget(*budget, text.len(), cap)?;
    let mut owned = String::new();
    owned
        .try_reserve_exact(text.len())
        .map_err(|e| SqlSurfaceError::Internal {
            detail: format!("failed to reserve RETURNING text field: {e}"),
        })?;
    owned.push_str(text);
    Ok(owned)
}

/// ベクトルセルの選択的複製（累計バイト量を確保前に検証。上記テキスト版と同方針）。
fn try_clone_vector_for_budget(
    vector: &[f32],
    budget: &mut usize,
    cap: usize,
) -> Result<Vec<f32>, SqlSurfaceError> {
    let bytes = vector.len().saturating_mul(std::mem::size_of::<f32>());
    *budget = try_accumulate_budget(*budget, bytes, cap)?;
    let mut owned = Vec::new();
    owned
        .try_reserve_exact(vector.len())
        .map_err(|e| SqlSurfaceError::Internal {
            detail: format!("failed to reserve RETURNING vector field: {e}"),
        })?;
    owned.extend_from_slice(vector);
    Ok(owned)
}

/// 配列セルの選択的複製（累計バイト量を確保前に検証。上記テキスト・ベクトル版と同方針）。
fn try_clone_array_for_budget(
    array_value: &crate::row_codec::ArrayValue,
    budget: &mut usize,
    cap: usize,
) -> Result<crate::row_codec::ArrayValue, SqlSurfaceError> {
    // 要素本文に加え要素ごとの構造体分（`Option<String>` 等）も全要素型で計上する。本文長のみ
    // では空文字列を大量に含む配列で予算消費がほぼ 0 のまま管理領域を無制限に積み上げられて
    // しまう（`sql::exec::try_alloc_array_for_budget`・`sql::scan` と同方針）。
    // 予算検証を複製より前に行うので、確保量は `cap` で上限される。
    *budget = try_accumulate_budget(*budget, array_value.approx_heap_bytes(), cap)?;
    Ok(array_value.clone())
}

/// `BIT(n)` セルの選択的複製（累計バイト量を確保前に検証。BYTEA 版と同方針。Issue #2021）。
fn try_alloc_bit_for_budget(
    v: &crate::bit_string::BitString,
    budget: &mut usize,
    cap: usize,
) -> Result<crate::bit_string::BitString, SqlSurfaceError> {
    // wire／HTTP 応答ではテキスト展開（ビット数と同じ文字数）されるため、packed 分は委譲先が、
    // 展開による増分（ビット数 − packed バイト数）をここで先に計上する（`sql::scan` と同方針）。
    let expansion = usize::try_from(v.bit_len())
        .unwrap_or(usize::MAX)
        .saturating_sub(v.as_bytes().len());
    *budget = try_accumulate_budget(*budget, expansion, cap)?;
    let bytes = try_alloc_bytes_for_budget(v.as_bytes(), budget, cap)?;
    crate::bit_string::BitString::from_parts(v.bit_len(), bytes).map_err(|e| {
        SqlSurfaceError::Internal {
            detail: e.message().to_string(),
        }
    })
}

/// BYTEA セルの選択的複製（累計バイト量を確保前に検証。上記テキスト版と同方針。
/// UTF-8 検証を行わない点のみ異なる。Issue #886）。
fn try_alloc_bytes_for_budget(
    bytes: &[u8],
    budget: &mut usize,
    cap: usize,
) -> Result<Vec<u8>, SqlSurfaceError> {
    *budget = try_accumulate_budget(*budget, bytes.len(), cap)?;
    let mut owned: Vec<u8> = Vec::new();
    owned
        .try_reserve_exact(bytes.len())
        .map_err(|e| SqlSurfaceError::Internal {
            detail: format!("failed to reserve RETURNING bytea field: {e}"),
        })?;
    owned.extend_from_slice(bytes);
    Ok(owned)
}

/// 型不整合・実装バグの検出用（untrusted 入力起因ではないため `wire_code` は
/// `XX000`。`sql::scan::scan_bug` と同方針）。式項目（`Computed`）は
/// [`ReturningProjector`] だけが評価でき、評価器を持たない [`project_row`] 経由で
/// 到達した場合（`dml_from_returning` 等、式を受理しない面）は多層防御として
/// fail-closed に扱う。
fn returning_bug(detail: &str) -> SqlSurfaceError {
    SqlSurfaceError::Internal {
        detail: format!("RETURNING projection mismatch: {detail}"),
    }
}

/// 投影列メタデータ（`RowDescription` 相当）を組み立てる（`sql::scan` の同名
/// 処理と同じ規則）。
pub(crate) fn column_meta(
    projection: &[ProjectedColumn],
    schema: &TableSchema,
) -> Result<Vec<ColumnMeta>, SqlSurfaceError> {
    projection
        .iter()
        .map(|col| match col {
            ProjectedColumn::Id => Ok(ColumnMeta::Id),
            // 別名付きの疑似列 `id`（Issue #3248）。通常 SELECT と同じ列メタを使う。
            ProjectedColumn::AliasedId { name } => {
                Ok(crate::sql::exec::aliased_id_column_meta(name))
            }
            ProjectedColumn::HybridDetail { .. } => Err(SqlSurfaceError::Internal {
                detail: "hybrid detail is not supported in RETURNING".to_string(),
            }),
            ProjectedColumn::Column { index, name } => {
                let ty = schema
                    .columns
                    .get(*index)
                    .map(|c| c.ty.clone())
                    .ok_or_else(|| returning_bug("projected column index out of range"))?;
                Ok(ColumnMeta::Scalar {
                    name: name.clone(),
                    ty,
                })
            }
            // 式項目（Issue #3249）は SELECT・Describe と同じ列メタ写像を共有する。
            ProjectedColumn::Computed {
                name, result_ty, ..
            } => Ok(crate::sql::exec::computed_column_meta(name, result_ty)),
        })
        .collect()
}

/// 1 行分の投影（`id`・スキーマ列順の `values`）を [`ResultRow`] へ写像する。
/// `values` は `schema.columns` の列順に対応し、`VECTOR` 列の位置には実際の
/// `Value::Vector` が入っている必要がある（`sql::parser::BoundInsert::values`
/// はこの契約を直接満たす。`tenant::CapturedRow::values` は
/// `row_codec::decode_scalar_columns` が返す `VECTOR` 列 `Value::Null` を
/// `Row::embedding` で明示的に差し替えたうえでこの契約を満たす——`tenant.rs`
/// の捕捉ロジック参照。`row_codec::decode_row`〔別バージョンの物理行フォーマット。
/// 本モジュールの通常の書き込み経路では使われない〕の `DecodedRow::values` は
/// この契約を満たさないため使わない）。`score` は検索結果ではないため常に
/// `0.0`（`sql::scan::execute_scan` と同じ「順序を持たない結果セット」の扱い）。
#[cfg(test)]
pub(crate) fn project_row(
    id: u64,
    values: &[Value],
    projection: &[ProjectedColumn],
    budget: &mut usize,
) -> Result<ResultRow, SqlSurfaceError> {
    project_row_with(
        id,
        values,
        projection,
        budget,
        None,
        JoinedInputs::default(),
    )
}

/// [`project_row`] の本体。`eval` が `Some` のときだけ式項目（`Computed`）を評価する。
fn project_row_with(
    id: u64,
    values: &[Value],
    projection: &[ProjectedColumn],
    budget: &mut usize,
    mut eval: Option<&mut ReturningProjector<'_>>,
    extra: JoinedInputs<'_>,
) -> Result<ResultRow, SqlSurfaceError> {
    // 式項目があるときだけ行ビューを組み立てる（式なしの文は従来と同一コスト）。
    let payloads = match eval.as_deref() {
        Some(p) if p.has_computed => {
            let mut payloads = crate::sql::exec::array_payload_scratch(values)?;
            if p.joined_dml {
                fill_int8vec_payloads(values, &mut payloads)?;
            }
            Some(payloads)
        }
        _ => None,
    };
    let mut cells = Vec::with_capacity(projection.len());
    for (col_idx, col) in projection.iter().enumerate() {
        let cell = match col {
            ProjectedColumn::Id => Cell::Integer(id),
            ProjectedColumn::AliasedId { .. } => Cell::Integer(id),
            ProjectedColumn::HybridDetail { .. } => {
                return Err(SqlSurfaceError::Internal {
                    detail: "hybrid detail is not supported in RETURNING".to_string(),
                });
            }
            ProjectedColumn::Column { index, .. } => match values.get(*index) {
                Some(Value::Null) => Cell::Null,
                Some(Value::Text(s)) => Cell::Text(try_alloc_text_for_budget(
                    s,
                    budget,
                    MAX_RETURNING_RESULT_BYTES,
                )?),
                Some(Value::Vector(v)) => Cell::Vector(try_clone_vector_for_budget(
                    v,
                    budget,
                    MAX_RETURNING_RESULT_BYTES,
                )?),
                Some(Value::Integer(v)) => Cell::SignedInteger(i64::from(*v)),
                Some(Value::BigInt(v)) => Cell::SignedInteger(*v),
                // F8（Issue #882 計画）: REAL は f64 への無損失拡大、DOUBLE は
                // そのまま `Cell::Float` へ投影する。
                Some(Value::Real(v)) => Cell::Float(f64::from(*v)),
                Some(Value::Double(v)) => Cell::Float(*v),
                Some(Value::Bool(b)) => Cell::Bool(*b),
                Some(Value::Date(d)) => Cell::Date(*d),
                Some(Value::Timestamp(t)) => Cell::Timestamp(*t),
                Some(Value::Time(t)) => Cell::Time(*t),
                Some(Value::TimestampTz(t)) => Cell::TimestampTz(*t),
                Some(Value::Interval(v)) => Cell::Interval(*v),
                // HALFVEC は f32 へ広げた `Cell::Vector` で返す（Issue #2014）。展開後の大きさで課金する。
                Some(Value::HalfVec(v)) => {
                    let bytes = v.len().saturating_mul(std::mem::size_of::<f32>());
                    *budget = try_accumulate_budget(*budget, bytes, MAX_RETURNING_RESULT_BYTES)?;
                    Cell::Vector(crate::sql::exec::expand_halfvec(v)?)
                }
                // INT8VEC も f32 へ広げた `Cell::Vector` で返す（Issue #2018）。展開後の大きさで課金する。
                Some(Value::Int8Vec(v)) => {
                    let bytes = v.len().saturating_mul(std::mem::size_of::<f32>());
                    *budget = try_accumulate_budget(*budget, bytes, MAX_RETURNING_RESULT_BYTES)?;
                    Cell::Vector(crate::sql::exec::expand_int8vec(v)?)
                }
                // SPARSEVEC は専用の `Cell::SparseVec` で返す（Issue #2025）。整形後のおおよその
                // 大きさ（非ゼロ 1 要素あたり 32 バイト）で課金する。
                Some(Value::SparseVec(v)) => {
                    let bytes = v.nnz().saturating_mul(32);
                    *budget = try_accumulate_budget(*budget, bytes, MAX_RETURNING_RESULT_BYTES)?;
                    Cell::SparseVec(v.clone())
                }
                Some(Value::Bit(v)) => Cell::Bit(try_alloc_bit_for_budget(
                    v,
                    budget,
                    MAX_RETURNING_RESULT_BYTES,
                )?),
                Some(Value::Array(array_value)) => Cell::Array(try_clone_array_for_budget(
                    array_value,
                    budget,
                    MAX_RETURNING_RESULT_BYTES,
                )?),
                Some(Value::Bytes(b)) => Cell::Bytes(try_alloc_bytes_for_budget(
                    b,
                    budget,
                    MAX_RETURNING_RESULT_BYTES,
                )?),
                Some(Value::Json(s)) => Cell::Json(try_alloc_text_for_budget(
                    s,
                    budget,
                    MAX_RETURNING_RESULT_BYTES,
                )?),
                // ENUM 列は既存の `Cell::Text` へ写像する（Issue #890 D7。
                // `sql::exec` の投影と同じ扱い）。
                Some(Value::Enum(label)) => Cell::Text(try_alloc_text_for_budget(
                    label,
                    budget,
                    MAX_RETURNING_RESULT_BYTES,
                )?),
                Some(Value::Numeric(d)) => Cell::Numeric(*d),
                Some(Value::Uuid(u)) => Cell::Uuid(*u),
                None => return Err(returning_bug("value index out of range")),
            },
            ProjectedColumn::Computed { .. } => {
                let (Some(p), Some(scratch)) = (eval.as_deref_mut(), payloads.as_deref()) else {
                    return Err(returning_bug("computed projection evaluator is missing"));
                };
                p.eval_cell(id, values, scratch, extra, col_idx, budget)?
            }
        };
        cells.push(cell);
    }
    Ok(ResultRow {
        id,
        score: 0.0,
        cells,
    })
}

/// 結合 DML の `RETURNING` で対象行の INT8VEC 列を式が読むためのペイロード（1 要素 1 バイト）を
/// 同じ添字へ置く。`sql::exec::candidate_scalar_view` はこの型を型不一致の番兵にするため、
/// [`ReturningProjector::eval_cell`] がこのバッファでビューを差し替える（他の経路は変えない）。
fn fill_int8vec_payloads(
    values: &[Value],
    payloads: &mut [Option<Vec<u8>>],
) -> Result<(), SqlSurfaceError> {
    for (value, slot) in values.iter().zip(payloads.iter_mut()) {
        if let Value::Int8Vec(elements) = value {
            let mut payload = Vec::new();
            payload.try_reserve_exact(elements.len()).map_err(|_| {
                SqlSurfaceError::payload_too_large("int8vec payload exceeds available memory")
            })?;
            payload.extend(elements.iter().flat_map(|e| e.to_le_bytes()));
            *slot = Some(payload);
        }
    }
    Ok(())
}

/// 合成スキーマの後ろの列（FROM／USING 側）の 1 行分の値。2 つのスライスは列と同じ順・同じ長さ。
#[derive(Default, Clone, Copy)]
pub(crate) struct JoinedInputs<'a> {
    /// スカラービューへ置く借用形。
    pub(crate) scalars: &'a [Option<ScalarRef<'a>>],
    /// VECTOR 列の埋め込み（VECTOR 以外の列と NULL は `None`）。
    pub(crate) vectors: &'a [Option<&'a [f32]>],
}

/// 式項目を含みうる `RETURNING` 投影の評価器（Issue #3249）。文ごとに 1 回だけ式をコンパイルし、
/// 行ごとの評価では評価スタックを使い回す。`sql::exec::returning_collector`（`tenant` の書き込み
/// トランザクション内・commit 前に行ごと呼ばれる）と INSERT の書き込み前投影が使う。行ビュー・
/// 結果セルの写像・バイト予算は SELECT 投影（`sql::exec`・`sql::scan::computed_value_to_cell`）と
/// 同じ部品を共有し、第 2 の式評価実装を作らない。
pub(crate) struct ReturningProjector<'a> {
    projection: &'a [ProjectedColumn],
    /// `projection` と添字が 1 対 1 対応する（`Computed` 以外は `None`）。
    programs: Vec<Option<crate::sql::expr_program::ExprProgram>>,
    scratch: Vec<crate::sql::expr_program::StackValue>,
    /// スキーマ上の VECTOR 列の位置（無ければ `None`）。
    vector_index: Option<usize>,
    /// 対象表の列数。評価ビューは対象行の値をここまで `None` で埋め、続けて `extra` を置く。
    column_count: usize,
    /// `projection` と同じ添字で、その項目の埋め込みを読む `extra.vectors` の位置
    /// （`None` と範囲外は対象行の VECTOR 列）。
    source_vectors: &'a [Option<usize>],
    /// 結合 DML の `RETURNING` の評価器か（対象行の INT8VEC 列を式へ渡すのはこのときだけ）。
    joined_dml: bool,
    has_computed: bool,
}

impl<'a> ReturningProjector<'a> {
    /// `projection` の式項目をコンパイルして評価器を作る。
    pub(crate) fn new(projection: &'a [ProjectedColumn], schema: &TableSchema) -> Self {
        Self::with_target_len(projection, schema, schema.columns.len())
    }

    /// 合成スキーマ（対象表の列 `target_len` 個の後ろへ FROM／USING 側の列を足したもの。Issue #3557）
    /// の式を評価する評価器を作る。後ろの列の値は [`Self::project_row_joined`] の `extra` で渡す。
    pub(crate) fn with_target_len(
        projection: &'a [ProjectedColumn],
        schema: &TableSchema,
        target_len: usize,
    ) -> Self {
        let programs: Vec<_> = projection
            .iter()
            .map(|col| match col {
                ProjectedColumn::Computed { expr, .. } => {
                    Some(crate::sql::expr_program::ExprProgram::compile(expr))
                }
                _ => None,
            })
            .collect();
        let has_computed = programs.iter().any(Option::is_some);
        Self {
            projection,
            programs,
            scratch: Vec::new(),
            vector_index: schema
                .columns
                .iter()
                .take(target_len)
                .position(|c| matches!(c.ty, crate::catalog::ColumnType::Vector(_))),
            column_count: target_len,
            source_vectors: &[],
            joined_dml: false,
            has_computed,
        }
    }

    /// 結合 DML の `RETURNING` の評価器にし、項目ごとの埋め込みの読み元を指定する。
    pub(crate) fn for_joined_dml(mut self, source_vectors: &'a [Option<usize>]) -> Self {
        self.source_vectors = source_vectors;
        self.joined_dml = true;
        self
    }

    /// 投影が式項目を含むか。
    pub(crate) fn has_computed(&self) -> bool {
        self.has_computed
    }

    /// 1 行分を投影する（`values` の契約は [`project_row`] と同じ）。
    pub(crate) fn project_row(
        &mut self,
        id: u64,
        values: &[Value],
        budget: &mut usize,
    ) -> Result<ResultRow, SqlSurfaceError> {
        self.project_row_joined(id, values, JoinedInputs::default(), budget)
    }

    /// [`Self::project_row`] に、合成スキーマの後ろの列の値 `extra`（FROM／USING 側のセルの借用形）を
    /// 加えて投影する。
    pub(crate) fn project_row_joined(
        &mut self,
        id: u64,
        values: &[Value],
        extra: JoinedInputs<'_>,
        budget: &mut usize,
    ) -> Result<ResultRow, SqlSurfaceError> {
        let projection = self.projection;
        project_row_with(id, values, projection, budget, Some(self), extra)
    }

    /// 式項目 1 つを評価してセルへ写す。評価エラーは SELECT と同じ `SqlSurfaceError` のまま返す。
    fn eval_cell(
        &mut self,
        id: u64,
        values: &[Value],
        payloads: &[Option<Vec<u8>>],
        extra: JoinedInputs<'_>,
        col_idx: usize,
        budget: &mut usize,
    ) -> Result<Cell, SqlSurfaceError> {
        let result_ty = match self.projection.get(col_idx) {
            Some(ProjectedColumn::Computed { result_ty, .. }) => result_ty.as_ref(),
            _ => return Err(returning_bug("computed column missing at evaluation time")),
        };
        let program = self
            .programs
            .get(col_idx)
            .and_then(|p| p.as_ref())
            .ok_or_else(|| returning_bug("computed program missing at evaluation time"))?;
        let mut view = crate::sql::exec::candidate_scalar_view(values, payloads);
        if self.joined_dml {
            for ((value, payload), slot) in values.iter().zip(payloads).zip(view.iter_mut()) {
                if let (Value::Int8Vec(_), Some(payload)) = (value, payload) {
                    *slot = Some(ScalarRef::Int8Vec(payload));
                }
            }
        }
        view.resize(self.column_count, None);
        view.extend(extra.scalars.iter().copied());
        // 空スライスは NULL（`BoundExpr::VectorRef` の契約）。入力の欠けと長さ 0 の非 NULL は
        // 黙った NULL にせず `XX000`。
        let embedding: &[f32] = match self.source_vectors.get(col_idx).copied().flatten() {
            Some(k) => match extra.vectors.get(k) {
                Some(Some(v)) if !v.is_empty() => v,
                // スカラー側も NULL のときだけ NULL の列。
                Some(None) if matches!(extra.scalars.get(k), Some(None)) => &[],
                _ => return Err(returning_bug("source vector input is missing")),
            },
            None => match self.vector_index.and_then(|i| values.get(i)) {
                Some(Value::Vector(v)) => v.as_slice(),
                _ => &[],
            },
        };
        let value = program.eval(id, embedding, &view, &mut self.scratch)?;
        let cell = crate::sql::scan::computed_value_to_cell(
            value,
            result_ty,
            budget,
            MAX_RETURNING_RESULT_BYTES,
        )?;
        Ok(cell)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// BIT は packed バイト数ではなくテキスト展開後（ビット数）で課金する。
    #[test]
    fn try_alloc_bit_for_budget_charges_text_expanded_length() {
        let v = crate::bit_string::BitString::parse_text(&"1".repeat(64), 64).expect("parse");
        // packed は 8 バイトだが展開後は 64 文字。cap=63 は拒否、64 は許容。
        let mut b = 0usize;
        let err = try_alloc_bit_for_budget(&v, &mut b, 63).expect_err("must exceed cap");
        assert_eq!(err.wire_code(), "54000");
        let mut b = 0usize;
        try_alloc_bit_for_budget(&v, &mut b, 64).expect("fits exactly");
        assert_eq!(b, 64);
    }

    /// 累計が上限を超える場合は確保前に `54000`（`PayloadTooLarge`）で拒否する
    /// （`try_accumulate_budget` は private のため本モジュール内でのみ検証可能）。
    #[test]
    fn try_accumulate_budget_rejects_when_cap_is_exceeded() {
        let cap = 100usize;
        let err = try_accumulate_budget(cap - 1, 2, cap).expect_err("must exceed cap");
        assert_eq!(err.wire_code(), "54000");
    }

    /// ちょうど上限に達する場合は許容する（境界値）。
    #[test]
    fn try_accumulate_budget_allows_exact_cap() {
        let cap = 100usize;
        let next = try_accumulate_budget(0, cap, cap).expect("must fit exactly at cap");
        assert_eq!(next, cap);
    }

    /// [`try_clone_array_for_budget`] は TEXT 要素の本文長だけでなく `Vec<String>` の構造体分
    /// （`String` 1 個あたり `size_of::<String>()`）も予算に計上する。空文字列を大量に含む配列は
    /// 本文長の合計がほぼ 0 になるため、要素数を無視すると予算検証を迂回して `String` の管理領域を
    /// 無制限に確保できてしまう。
    #[test]
    fn try_clone_array_for_budget_counts_text_element_struct_overhead_for_empty_strings() {
        use crate::row_codec::ArrayValue;

        // 1,024 個の空文字列。本文バイト量は 0 だが、`size_of::<String>()`
        // （24 バイト程度）× 1,024 個分の構造体オーバーヘッドは無視できない。
        let items: Vec<Option<String>> = std::iter::repeat_n(Some(String::new()), 1024).collect();
        let array_value = ArrayValue::Text(items);
        let expected_overhead = 1024usize.saturating_mul(std::mem::size_of::<String>());

        let mut budget = 0usize;
        // cap をオーバーヘッド未満に設定すると、本文長のみを計上する実装では
        // 誤って受理してしまう境界。
        let cap = expected_overhead - 1;
        let err = try_clone_array_for_budget(&array_value, &mut budget, cap)
            .expect_err("struct overhead of many empty strings must trip the budget cap");
        assert_eq!(err.wire_code(), "54000");

        // 十分な cap を与えれば受理され、budget にオーバーヘッド分が反映される。
        let mut budget = 0usize;
        let cloned = try_clone_array_for_budget(&array_value, &mut budget, expected_overhead)
            .expect("must fit when cap covers struct overhead");
        assert_eq!(budget, expected_overhead);
        match cloned {
            ArrayValue::Text(items) => assert_eq!(items.len(), 1024),
            _ => panic!("expected ArrayValue::Text"),
        }
    }
}
