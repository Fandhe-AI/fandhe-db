//! 真のスカラー逐次和による Top-k 総当たり参照実装（Issue #177）。
//!
//! `kernel.rs::dot` が `isa::current().dot` へ委譲されて以降、比較対象の `CpuScalarProvider` も
//! SIMD カーネルを使うため、`simd_bench.rs` の CORE-4 判定は「SIMD+並列 vs SIMD+逐次」
//! （スレッド分割の整合確認）にしかならない。SIMD 演算順序（レーン分割・FMA）による丸め差を
//! 含む「SIMD 経路 vs 真のスカラー逐次和」という CORE-4 本来の Recall 判定にするため、
//! 本モジュールは `engine::isa::dot_scalar`（左から右への逐次和。SIMD 化されない参照実装）
//! だけで総当たり Top-k を選出する。
//!
//! 選出規約（非有限スコア除外・スコア降順・同点は id 昇順）は `kernel.rs::TopKSelector` と
//! 同一だが、`TopKSelector` は `pub(crate)` でベンチから参照できず、製品コードの公開面を
//! 広げないため harness 側に独立実装する（`TopKSelector::push`・`into_sorted_vec` の doc 参照）。
//! 比較対象の SIMD 経路とは独立した参照実装であることが目的のため、あえて共有しない。
//!
//! [`top_k_ids_cosine_scalar`] は `<=>`（コサイン距離。SQL-33）の同じ考え方の参照で、
//! `sql_c1_bench.rs` の SQL-1 Recall 判定と `tests/c1_bench_accept.rs` が共有する。

use std::cmp::Ordering;

use engine::isa::dot_scalar;
use engine::kernel::cosine_distance_from_parts;

use super::stats::BenchError;

/// 総当たりでスコアを計算し、`(score 降順, id 昇順)` の Top-k を返す。
///
/// `ids.len() * dim == vectors.len()` かつ `query.len() == dim` を前提とする
/// （untrusted 入力ではなくベンチ内部の合成データだが、`coding-rust.md` の
/// 添字アクセス禁止・fail-closed 方針を harness にも適用し、不整合入力は
/// `Err` で拒否する）。`k == 0` または `ids` が空の場合は空列を返す。
pub fn top_k_ids_scalar(
    ids: &[u64],
    vectors: &[f32],
    dim: usize,
    query: &[f32],
    k: usize,
) -> Result<Vec<u64>, BenchError> {
    if query.len() != dim {
        return Err(BenchError::ProtocolViolation("query length must equal dim"));
    }
    let expected_len = ids
        .len()
        .checked_mul(dim)
        .ok_or(BenchError::ProtocolViolation("ids.len() * dim overflow"))?;
    if vectors.len() != expected_len {
        return Err(BenchError::ProtocolViolation(
            "vectors.len() must equal ids.len() * dim",
        ));
    }

    if k == 0 || ids.is_empty() {
        return Ok(Vec::new());
    }

    let mut scored: Vec<(u64, f32)> = Vec::with_capacity(ids.len());
    for (row_index, &id) in ids.iter().enumerate() {
        let start = row_index.saturating_mul(dim);
        let end = start.saturating_add(dim);
        let row = vectors
            .get(start..end)
            .ok_or(BenchError::ProtocolViolation("row slice out of bounds"))?;
        let score = dot_scalar(row, query);
        if score.is_finite() {
            scored.push((id, score));
        }
    }

    // (score 降順, id 昇順)。`f32` は全順序を持たないが、非有限値は上で除外済みの
    // ため `total_cmp` の比較対象は常に有限値になる（`TopKSelector` と同じ前提）。
    scored.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    scored.truncate(k);
    Ok(scored.into_iter().map(|(id, _)| id).collect())
}

/// 総当たりでコサイン距離を計算し、`(距離昇順, id 昇順)` の Top-k を返す（SQL-1・SQL-33 の
/// `<=>` の参照。TASK-83・TASK-237）。
///
/// 内積と各ノルム²は `dot_scalar`（左から右への逐次和）で求め、SIMD の `kernel::dot` を通さない。
/// 距離への換算は製品と同じ [`cosine_distance_from_parts`] を使い、ゼロノルム・非有限の扱い
/// （NaN）を揃える。NaN の距離は全数値より後ろ・NaN 同士は id 昇順に並べ、`k` の枠を消費する
/// （`kernel::cosine_top_k` と同じ規約）。入力の検証は [`top_k_ids_scalar`] と同じ。
pub fn top_k_ids_cosine_scalar(
    ids: &[u64],
    vectors: &[f32],
    dim: usize,
    query: &[f32],
    k: usize,
) -> Result<Vec<u64>, BenchError> {
    if query.len() != dim {
        return Err(BenchError::ProtocolViolation("query length must equal dim"));
    }
    let expected_len = ids
        .len()
        .checked_mul(dim)
        .ok_or(BenchError::ProtocolViolation("ids.len() * dim overflow"))?;
    if vectors.len() != expected_len {
        return Err(BenchError::ProtocolViolation(
            "vectors.len() must equal ids.len() * dim",
        ));
    }

    if k == 0 || ids.is_empty() {
        return Ok(Vec::new());
    }

    let query_norm_sq = dot_scalar(query, query);
    let mut scored: Vec<(u64, f64)> = Vec::with_capacity(ids.len());
    for (row_index, &id) in ids.iter().enumerate() {
        let start = row_index.saturating_mul(dim);
        let end = start.saturating_add(dim);
        let row = vectors
            .get(start..end)
            .ok_or(BenchError::ProtocolViolation("row slice out of bounds"))?;
        let distance =
            cosine_distance_from_parts(dot_scalar(row, query), dot_scalar(row, row), query_norm_sq);
        scored.push((id, distance));
    }

    // `total_cmp` は負の NaN を先頭へ置くため、NaN は明示分岐で末尾へ回す
    // （`search_order::cmp_distance_asc_then_tie` と同じ規約）。
    scored.sort_by(|a, b| {
        let by_distance = match (a.1.is_nan(), b.1.is_nan()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => a.1.total_cmp(&b.1),
        };
        by_distance.then(a.0.cmp(&b.0))
    });
    scored.truncate(k);
    Ok(scored.into_iter().map(|(id, _)| id).collect())
}
