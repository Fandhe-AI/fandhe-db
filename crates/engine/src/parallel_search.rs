//! マルチスレッド並列の総当たり Top-k 検索 provider（TASK-126・対象
//! ビヘイビア: CORE-3, CORE-4, CORE-5・SEARCH-4）。担うのは行範囲分割による並列化のみで、
//! ベクトル化（SIMD）演算は行わず、内積は `kernel.rs::dot`（スカラー参照実装）をそのまま
//! 呼ぶ。加算順序を単一に保ち、`CpuScalarProvider` と Top-k の集合・順序を一致させるため。
//!
//! `search_engine.rs::default_engine`（CORE-9）経由で `kernel.rs::SearchProvider` の既定実装として
//! 注入される。可視性判定は本 provider の責務外（`core.rs` が可視行のみに縮約した
//! [`crate::kernel::SearchInput`] を渡す）。エラー契約・入力検証は `CpuScalarProvider` と同一
//! （[`crate::kernel::KernelError`] を共用）。外部からのスレッド数・カーネル選択の上書き機構は
//! 設けない（CORE-12。実行経路の決定表は `dispatch.rs::select_execution_path`）。
//!
//! 同時実行クエリ間の合計ワーカースレッド数は [`GLOBAL_WORKER_BUDGET`]（プロセス全体で共有する
//! `AtomicUsize`）で調停する（security.md の無制限リソース確保対策）。予算を確保できない分は
//! 単一スレッド相当へ縮退するだけで、行の選出対象からの除外は一切発生しない
//! （[`ParallelSearchProvider::search`] 参照）。
//!
//! `thread_count_for`・[`WorkerBudgetGuard`]・[`MAX_THREADS_PER_QUERY`] は `pub(crate)` として
//! `hnsw::parallel_build` と共有し、並列度の決め方とワーカー予算の調停を単一実装にする。
//! コサイン距離（`<=>`）の経路（`search_cosine`／`search_cosine_subset`）も同じ分割方針で並列化し、
//! 行ループは `kernel/cosine.rs` の `cosine_range` を単一版と共有するため結果はビット一致する。

use crate::kernel::{
    cosine_range, cosine_range_by_slots, dot, AscDistanceTopK, CandidateHit, CosineSearchInput,
    DistanceHit, KernelError, SearchInput, SearchProvider, SubsetSearchInput, TopKSelector,
};
use std::ops::Range;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering};

/// クエリ 1 件あたりのスレッド数上限（CORE-3 の並列度の趣旨に対応）。
pub(crate) const MAX_THREADS_PER_QUERY: usize = 16;

/// プロセス全体で共有するワーカースレッド予算。`MAX_THREADS_PER_QUERY` はクエリ単独の
/// 上限に過ぎず、同時実行クエリの数だけスレッド総数が積み上がり得るため、
/// 追加で確保する（呼び出し元スレッド自身の分を除く）ワーカー数をこの上限まで
/// プロセス全体で調停する。
const MAX_TOTAL_EXTRA_WORKER_THREADS: usize = 64;

/// [`MAX_TOTAL_EXTRA_WORKER_THREADS`] を上限に、現在確保中の追加ワーカー数を
/// プロセス全体で共有するカウンタ（`Ordering::SeqCst` で十分に保守的に同期する。
/// 検索のホットパスではなく調停用のカウンタのため、性能より単純さを優先する）。
static GLOBAL_WORKER_BUDGET: AtomicUsize = AtomicUsize::new(0);

/// [`GLOBAL_WORKER_BUDGET`] から `desired` 件までの追加ワーカー枠を確保し、確保できた
/// 件数（0 件の場合もあり得る）を返す `RAII` ガード。ガードの `Drop` で必ず解放するため、
/// 途中で `?` によるアーリーリターンやワーカー panic が起きても予算がリークしない。
pub(crate) struct WorkerBudgetGuard(usize);

impl WorkerBudgetGuard {
    pub(crate) fn acquire(desired: usize) -> Self {
        let mut reserved = 0usize;
        let updated = GLOBAL_WORKER_BUDGET.try_update(Ordering::SeqCst, Ordering::SeqCst, |cur| {
            let available = MAX_TOTAL_EXTRA_WORKER_THREADS.saturating_sub(cur);
            reserved = desired.min(available);
            Some(cur.saturating_add(reserved))
        });
        // 更新が成立した場合のみ確保済みとして扱う（fail-closed）。クロージャは常に Some を
        // 返すため通常は Ok だが、万一 Err なら未確保の枠を Drop で減算しないよう 0 件にする。
        let granted = match updated {
            Ok(_) => reserved,
            Err(_) => 0,
        };
        #[cfg(test)]
        spawn_fault::budget_acquired(granted);
        Self(granted)
    }

    pub(crate) fn granted(&self) -> usize {
        self.0
    }
}

impl Drop for WorkerBudgetGuard {
    fn drop(&mut self) {
        GLOBAL_WORKER_BUDGET.fetch_sub(self.0, Ordering::SeqCst);
        #[cfg(test)]
        spawn_fault::budget_released(self.0);
    }
}

/// スレッド分割の下限行数。担当行数がこれを下回るワーカーを作らないことで、
/// 小規模テーブルでの無用なスレッド生成コストを避ける（CORE-3 の「行数が小さい場合は
/// 単一スレッドへ縮退」という設計判断に対応）。
const MIN_ROWS_PER_THREAD: usize = 1024;

/// マルチスレッド並列の総当たり Top-k provider（TASK-126）。行範囲分割による
/// 並列化のみを行い、ベクトル化（SIMD）演算は実装しない（モジュール冒頭コメント参照）。
///
/// 総当たり（exhaustive）である点は [`crate::kernel::CpuScalarProvider`] と同じで、
/// 近似検索ではない。内積計算は `kernel.rs::dot` を共有するため、選出される Top-k
/// 集合・順序（同点タイブレーク含む）はスコア値も含めてスカラー参照実装と bit 単位で
/// 一致する（`crates/engine/tests/parallel_search.rs` で検証）。
#[derive(Debug, Default, Clone, Copy)]
pub struct ParallelSearchProvider;

impl SearchProvider for ParallelSearchProvider {
    fn search(&self, input: SearchInput<'_>) -> Result<Vec<CandidateHit>, KernelError> {
        let dim = input.dim as usize;
        if input.query.len() != dim {
            return Err(KernelError::DimMismatch {
                expected: input.dim,
                found: input.query.len(),
            });
        }
        // untrusted なクエリ入力の拒否契約は `CpuScalarProvider` と同一
        // （`kernel.rs::CpuScalarProvider::search` のコメント参照）。
        if input.query.iter().any(|v| !v.is_finite()) {
            return Err(KernelError::NonFiniteQuery);
        }
        if input.k == 0 || input.ids.is_empty() {
            return Ok(Vec::new());
        }

        let (effective_threads, _budget_guard) = acquire_execution_threads(input.ids.len());
        search_partitioned(input, effective_threads)
    }

    /// 行列全体（`input.vectors`）を複製せず借用したまま、`input.slots` が指す行
    /// だけを候補にして並列 Top-k を選出する（Issue #654）。並列度の決定・
    /// ワーカー予算調停・部分結果マージは [`SearchProvider::search`] と共通の
    /// 骨格（[`acquire_execution_threads`]）を共有し、範囲分割の代わりに
    /// `slots` をワーカー数分に均等分割して割り当てる（各ワーカーは自分の担当
    /// 範囲の `slots` サブスライスに対して [`search_range_by_slots`] を呼ぶ）。
    fn search_subset(
        &self,
        input: SubsetSearchInput<'_>,
    ) -> Result<Vec<CandidateHit>, KernelError> {
        let dim = input.dim as usize;
        if input.query.len() != dim {
            return Err(KernelError::DimMismatch {
                expected: input.dim,
                found: input.query.len(),
            });
        }
        if input.query.iter().any(|v| !v.is_finite()) {
            return Err(KernelError::NonFiniteQuery);
        }
        if input.k == 0 || input.slots.is_empty() {
            return Ok(Vec::new());
        }

        let (effective_threads, _budget_guard) = acquire_execution_threads(input.slots.len());
        search_subset_partitioned(input, effective_threads)
    }

    /// コサイン距離（`<=>`）の並列 Top-k（Issue #3216。ポインタ: SQL-33・CORE-3）。
    /// 並列度・ワーカー予算調停は [`SearchProvider::search`] と共通で、各ワーカーは
    /// 単一スレッド版 [`crate::kernel::cosine_top_k`] と同じ行ループ（`cosine_range`）を担当範囲に
    /// 対して実行する。部分 Top-k は距離昇順・同点 id 昇順・NaN 末尾の全順序で再マージするため、
    /// 分割数に依らず結果は単一版とビット一致する。
    fn search_cosine(&self, input: CosineSearchInput<'_>) -> Result<Vec<DistanceHit>, KernelError> {
        let (effective_threads, _budget_guard) = acquire_execution_threads(input.ids.len());
        search_cosine_partitioned(input, effective_threads)
    }

    /// [`Self::search_cosine`] のスロット指定版（スカラー索引の候補マスク・NULL を含む VECTOR 列の
    /// 経路。Issue #3216）。既定実装の gather（スロット数 × dim のコピー）を避け、`slots` を
    /// ワーカー数分に分割して `cosine_range_by_slots` を実行する。
    fn search_cosine_subset(
        &self,
        input: SubsetSearchInput<'_>,
    ) -> Result<Vec<DistanceHit>, KernelError> {
        let (effective_threads, _budget_guard) = acquire_execution_threads(input.slots.len());
        search_cosine_subset_partitioned(input, effective_threads)
    }
}

/// [`ParallelSearchProvider::search`] の検証後の本体。分割数 `partitions` で行範囲を走査して
/// 部分 Top-k をマージする（単体テストがコア数に依らず分割数を振るために分離している）。
fn search_partitioned(
    input: SearchInput<'_>,
    partitions: usize,
) -> Result<Vec<CandidateHit>, KernelError> {
    let dim = input.dim as usize;
    let row_count = input.ids.len();
    let partials: Vec<TopKSelector> = if partitions <= 1 {
        vec![search_range(
            input.ids,
            input.vectors,
            0,
            dim,
            input.query,
            input.k,
        )]
    } else {
        // 行範囲を均等分割し、各スレッドが担当範囲だけで部分 Top-k を選出する。
        // `TopKSelector` は事前確保をせず push 時に自然成長するため、中間バッファは
        // 「実際に保持する要素数が高々 k」という意味で有界（無制限 `with_capacity`
        // 禁止。coding-rust.md・`kernel.rs::TopKSelector::new` 参照）。
        //
        // `ids`・`vectors` はどちらも切り出さずスレッドへ丸ごと渡し、各ワーカーは
        // 担当範囲の絶対行インデックス（`rows.start` を起点とする）で `vectors` を
        // 参照する（`search_range` 参照）。行単位の `get()` 失敗のみを skip するため、
        // スレッド分割の有無・分割数に依らず `CpuScalarProvider` と同じ候補集合を走査する。
        scan_partitioned(row_count, partitions, |rows| {
            // 担当範囲は `0..row_count == ids.len()` の部分範囲なので常に `Some` に
            // なるが、添字アクセスによる panic を避けるため `get()` で取り出す。
            let row_start = rows.start;
            let ids_slice = input.ids.get(rows).unwrap_or(&[]);
            search_range(
                ids_slice,
                input.vectors,
                row_start,
                dim,
                input.query,
                input.k,
            )
        })?
    };

    // 部分結果を最終セレクタへ再投入してマージする。`TopKSelector` は
    // `kernel.rs::CpuScalarProvider` と共通の選出規約（スコア降順・同点 id
    // 昇順・非有限値除外）を使うため、分割数・スレッド数に依らず選出集合・
    // 順序が決定的になる（CORE-3・SEARCH-4）。
    let mut merged = TopKSelector::new(input.k);
    for partial in partials {
        for hit in partial.into_sorted_vec() {
            merged.push(hit);
        }
    }
    Ok(merged.into_sorted_vec())
}

/// [`ParallelSearchProvider::search_subset`] の検証後の本体（[`search_partitioned`] の
/// `slots` 版。分割対象が行インデックス範囲ではなく `slots` 配列そのものである点だけが違う）。
fn search_subset_partitioned(
    input: SubsetSearchInput<'_>,
    partitions: usize,
) -> Result<Vec<CandidateHit>, KernelError> {
    let dim = input.dim as usize;
    let partials: Vec<TopKSelector> = if partitions <= 1 {
        vec![search_range_by_slots(
            input.slots,
            input.vectors,
            dim,
            input.query,
            input.k,
        )]
    } else {
        scan_partitioned(input.slots.len(), partitions, |range| {
            let slots_slice = input.slots.get(range).unwrap_or(&[]);
            search_range_by_slots(slots_slice, input.vectors, dim, input.query, input.k)
        })?
    };

    let mut merged = TopKSelector::new(input.k);
    for partial in partials {
        for hit in partial.into_sorted_vec() {
            merged.push(hit);
        }
    }
    Ok(merged.into_sorted_vec())
}

/// 部分 Top-k を `AscDistanceTopK` へ再投入してマージし、距離昇順で確定する。
fn merge_cosine_partials(partials: Vec<AscDistanceTopK>, k: usize) -> Vec<DistanceHit> {
    let mut merged = AscDistanceTopK::new(k);
    for partial in partials {
        for hit in partial.into_sorted_vec() {
            merged.push(hit);
        }
    }
    merged.into_sorted_vec()
}

/// 分割数 `partitions` を明示して [`ParallelSearchProvider::search_cosine`] の本体を実行する
/// （予算確保は呼び出し元。単体テストがコア数に依らず分割数を振るために分離している）。
/// 検証順は `cosine_top_k` と同一（次元 → 非有限クエリ → k==0/空 → norms 長）。
pub(crate) fn search_cosine_partitioned(
    input: CosineSearchInput<'_>,
    partitions: usize,
) -> Result<Vec<DistanceHit>, KernelError> {
    let dim = input.dim as usize;
    if input.query.len() != dim {
        return Err(KernelError::DimMismatch {
            expected: input.dim,
            found: input.query.len(),
        });
    }
    if input.query.iter().any(|v| !v.is_finite()) {
        return Err(KernelError::NonFiniteQuery);
    }
    if input.k == 0 || input.ids.is_empty() {
        return Ok(Vec::new());
    }
    let q_norm_sq = dot(input.query, input.query);
    // 長さ不一致の norms は分割前に一度だけ無視する（C1 へ縮退。結果はビット一致）。
    let norms = input.row_norms_sq.filter(|n| n.len() == input.ids.len());
    let row_count = input.ids.len();
    let partitions = partitions.clamp(1, row_count);

    if partitions == 1 {
        return Ok(cosine_range(
            input.ids,
            input.vectors,
            0,
            dim,
            input.query,
            q_norm_sq,
            norms,
            input.k,
        )
        .into_sorted_vec());
    }

    let partials = scan_partitioned(row_count, partitions, |rows| {
        let row_start = rows.start;
        let ids_slice = input.ids.get(rows).unwrap_or(&[]);
        cosine_range(
            ids_slice,
            input.vectors,
            row_start,
            dim,
            input.query,
            q_norm_sq,
            norms,
            input.k,
        )
    })?;
    Ok(merge_cosine_partials(partials, input.k))
}

/// [`search_cosine_partitioned`] のスロット指定版。
pub(crate) fn search_cosine_subset_partitioned(
    input: SubsetSearchInput<'_>,
    partitions: usize,
) -> Result<Vec<DistanceHit>, KernelError> {
    let dim = input.dim as usize;
    if input.query.len() != dim {
        return Err(KernelError::DimMismatch {
            expected: input.dim,
            found: input.query.len(),
        });
    }
    if input.query.iter().any(|v| !v.is_finite()) {
        return Err(KernelError::NonFiniteQuery);
    }
    if input.k == 0 || input.slots.is_empty() {
        return Ok(Vec::new());
    }
    let q_norm_sq = dot(input.query, input.query);
    let slot_count = input.slots.len();
    let partitions = partitions.clamp(1, slot_count);

    if partitions == 1 {
        return Ok(cosine_range_by_slots(
            input.slots,
            input.vectors,
            dim,
            input.query,
            q_norm_sq,
            input.k,
        )
        .into_sorted_vec());
    }

    let partials = scan_partitioned(slot_count, partitions, |range| {
        let slots_slice = input.slots.get(range).unwrap_or(&[]);
        cosine_range_by_slots(
            slots_slice,
            input.vectors,
            dim,
            input.query,
            q_norm_sq,
            input.k,
        )
    })?;
    Ok(merge_cosine_partials(partials, input.k))
}

/// [`ParallelSearchProvider::search`]・[`ParallelSearchProvider::search_subset`]
/// が共有する並列度決定・ワーカー予算確保の骨格。`row_count`（`search` は行数、
/// `search_subset` は候補スロット数）に対して実際に使う並列度
/// （`effective_threads`）と、そのスレッド数ぶんのグローバル予算
/// （[`GLOBAL_WORKER_BUDGET`]）を確保した `WorkerBudgetGuard`（並列化しない場合は
/// `None`）を返す。ガードは戻り値の生存期間中（呼び出し元の検索が終わるまで）
/// 予算を保持し続け、`Drop` で自動的に解放される。
fn acquire_execution_threads(row_count: usize) -> (usize, Option<WorkerBudgetGuard>) {
    let desired_threads = thread_count_for(row_count);
    // `desired_threads <= 1` の場合は追加ワーカーを 1 つも生成しないため、
    // グローバル予算を消費せず単一スレッド経路をそのまま使う。`desired_threads > 1`
    // の場合のみ、これから生成する追加ワーカー数分の予算確保を試みる。確保できた
    // 数（`effective_threads`）が同時実行クエリの多さにより `desired_threads` を
    // 下回ることがあるが、その場合はパーティション数を単に減らすだけで、行を
    // 選出対象から除外することは一切ない（DoS 対策の縮退は「並列度を落とす」形
    // でのみ行い、fail-open にはしない）。
    if desired_threads <= 1 {
        return (1usize, None);
    }
    let guard = WorkerBudgetGuard::acquire(desired_threads);
    let granted = guard.granted();
    if granted <= 1 {
        // 確保できた枠が 1 以下だと並列ワーカーを起動しない。ガードを生かしたままだと
        // グローバル予算のスロットを検索終了まで無駄に占有し他クエリを飢餓させるため、
        // ここで即座に解放する。
        drop(guard);
        (1usize, None)
    } else {
        (granted, Some(guard))
    }
}

/// `slots`（`vectors` への行インデックス。担当範囲だけに絞り込み済み。狭義昇順・
/// 重複なしは呼び出し元契約）に対して総当たり Top-k を選出する
/// （[`ParallelSearchProvider::search_subset`] の単一スレッド経路・並列ワーカーの
/// 両方から呼ばれる共通処理。[`search_range`] の「担当範囲」が絶対行インデックス
/// レンジではなく `slots` 配列である版）。返る [`CandidateHit::id`] は
/// `slot as u64`（[`SubsetSearchInput`] のドキュメント参照）。
fn search_range_by_slots(
    slots: &[u32],
    vectors: &[f32],
    dim: usize,
    query: &[f32],
    k: usize,
) -> TopKSelector {
    let mut selector = TopKSelector::new(k);

    // Issue #510 の 4 行ブロックカーネル化と同じ理由で、4 スロット単位で
    // `dot_block4` へディスパッチする（端数・ブロック内の行欠損は 1 行ずつの
    // [`push_row`] へフォールバック）。
    let (blocks, remainder) = slots.as_chunks::<4>();
    for block in blocks {
        let row_slice = |slot: u32| -> Option<&[f32]> {
            let start = (slot as usize).saturating_mul(dim);
            let end = start.saturating_add(dim);
            vectors.get(start..end)
        };
        let [s0, s1, s2, s3] = *block;
        let (r0, r1, r2, r3) = (row_slice(s0), row_slice(s1), row_slice(s2), row_slice(s3));

        match (r0, r1, r2, r3) {
            (Some(v0), Some(v1), Some(v2), Some(v3)) => {
                let scores = crate::kernel::dot_block4([v0, v1, v2, v3], query);
                let ids4 = [s0 as u64, s1 as u64, s2 as u64, s3 as u64];
                for (id, score) in ids4.into_iter().zip(scores) {
                    push_score(&mut selector, id, score);
                }
            }
            _ => {
                push_row(&mut selector, s0 as u64, r0, query);
                push_row(&mut selector, s1 as u64, r1, query);
                push_row(&mut selector, s2 as u64, r2, query);
                push_row(&mut selector, s3 as u64, r3, query);
            }
        }
    }

    for &slot in remainder {
        let start = (slot as usize).saturating_mul(dim);
        let end = start.saturating_add(dim);
        push_row(&mut selector, slot as u64, vectors.get(start..end), query);
    }

    selector
}

/// scoped スレッドの生成（検索と HNSW 構築の並列経路が共有する）。`Scope::spawn` は OS が
/// スレッドを作れないと panic する（`fail_fast` 導入下ではプロセスごと終了する）ため使わない。
/// `Err` を受けた呼び出し元は、残りの担当範囲を自分のスレッドで処理する。
pub(crate) fn spawn_scoped<'scope, T: Send + 'scope>(
    scope: &'scope std::thread::Scope<'scope, '_>,
    f: impl FnOnce() -> T + Send + 'scope,
) -> std::io::Result<std::thread::ScopedJoinHandle<'scope, T>> {
    #[cfg(test)]
    if spawn_fault::should_fail() {
        return Err(std::io::ErrorKind::WouldBlock.into());
    }
    std::thread::Builder::new().spawn_scoped(scope, f)
}

/// `0..total` を `partitions` 個以下の連続区間へ分け、区間ごとに `scan` を別スレッドで実行して
/// 部分結果を返す（4 つの並列 Top-k 経路が共有する）。`partitions >= 1` が呼び出し元契約。
///
/// スレッドを作れなかった時点で生成をやめ、残りの全区間（`start..total`）を呼び出し元の
/// スレッドでまとめて走査する（行を落として成功を返さない。部分 Top-k のマージは全順序なので
/// 区切り方に依らず結果は同じ）。呼び出し元で走査した分の panic もワーカーの panic と同じ
/// `WorkerPanicked` にする。
fn scan_partitioned<T: Send>(
    total: usize,
    partitions: usize,
    scan: impl Fn(Range<usize>) -> T + Sync,
) -> Result<Vec<T>, KernelError> {
    let per_partition = total.div_ceil(partitions);
    std::thread::scope(|scope| {
        let scan = &scan;
        let mut handles = Vec::with_capacity(partitions);
        let mut inline = None;
        let mut start = 0usize;
        while start < total {
            let end = start.saturating_add(per_partition).min(total);
            match spawn_scoped(scope, move || scan(start..end)) {
                Ok(handle) => handles.push(handle),
                Err(_) => {
                    inline = Some(catch_unwind(AssertUnwindSafe(|| scan(start..total))));
                    break;
                }
            }
            start = end;
        }
        // 呼び出し元の走査が失敗していても、先に全ハンドルを join する。
        let mut partials = join_all_or_panicked(handles)?;
        match inline {
            Some(Ok(partial)) => partials.push(partial),
            Some(Err(_)) => return Err(KernelError::WorkerPanicked),
            None => {}
        }
        Ok(partials)
    })
}

/// `std::thread::scope` 配下で spawn した全ハンドルを必ず `join()` してから結果をまとめる。
/// [`scan_partitioned`] から呼ばれる。
///
/// `collect::<Result<_, _>>()` を直接使うと最初の `Err`（panic）で早期リターンし、
/// 残りのハンドルが `join()` されないまま関数を抜ける。`std::thread::scope` は
/// 未 `join` のハンドルが残っているとスコープ終了時に自らそのハンドルを `join()` し、
/// それが panic であれば `scope` 自体が再 panic する。その場合
/// `KernelError::WorkerPanicked` へのマッピング（fail-closed）に到達せず、呼び出し元まで
/// panic が伝播してしまう。本関数は先に全ハンドルを `join()` し尽くしてから判定することで
/// これを避ける。
fn join_all_or_panicked<T>(
    handles: Vec<std::thread::ScopedJoinHandle<'_, T>>,
) -> Result<Vec<T>, KernelError> {
    let join_results: Vec<_> = handles.into_iter().map(|h| h.join()).collect();
    let mut partials = Vec::with_capacity(join_results.len());
    let mut any_panicked = false;
    for result in join_results {
        match result {
            Ok(partial) => partials.push(partial),
            Err(_) => any_panicked = true,
        }
    }
    if any_panicked {
        return Err(KernelError::WorkerPanicked);
    }
    Ok(partials)
}

/// 利用可能な並列度を [`MAX_THREADS_PER_QUERY`] でクランプし、担当行数が
/// [`MIN_ROWS_PER_THREAD`] を割り込まない範囲に収める。
pub(crate) fn thread_count_for(row_count: usize) -> usize {
    let available = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(MAX_THREADS_PER_QUERY);
    let by_rows = row_count / MIN_ROWS_PER_THREAD;
    available.min(by_rows).max(1)
}

/// [`ParallelSearchProvider::search`] が `row_count` 件のテーブルに対して実際に
/// 起動しようとするワーカースレッド数（[`GLOBAL_WORKER_BUDGET`] による同時実行
/// クエリ間の縮退は考慮しない上限値）を呼び出し元へ公開する。`thread_count_for` は
/// 非 `pub` のため、ベンチ・スモークテストなど本クレート外から「この行数・この
/// 実行環境で実際に複数スレッドへ分割されるか」を事前に判定したい呼び出し元
/// （`benches/simd_bench.rs` の診断 A/B 等）向けの薄いラッパー。
///
/// 返り値が 2 未満の場合、その `row_count` での `search` は
/// `std::thread::available_parallelism()`（CI runner・ローカル環境のコア数に依存）
/// 由来の縮退も含めて単一スレッド経路（並列化なし）を通ることを意味する。
pub fn expected_thread_count(row_count: usize) -> usize {
    thread_count_for(row_count)
}

/// `ids`（担当範囲だけに絞り込み済み）と `vectors`（絞り込まず全行分。`row_offset` を
/// 起点とする絶対行インデックスで参照する）に対して総当たり Top-k を選出する。
/// 単一スレッド経路・並列ワーカーの両方から呼ばれる共通処理。
///
/// `vectors` を担当範囲で事前に切り出さず絶対インデックスで参照するのは、`get()` に
/// よる境界チェックを行単位で行うためで、`kernel.rs::CpuScalarProvider::search`
/// （行単位で `vectors.get(start..end)` を試し、失敗した 1 行だけを skip する）と
/// 挙動を完全に一致させる（1 行の不足でパーティション全体が消えない）。
fn search_range(
    ids: &[u64],
    vectors: &[f32],
    row_offset: usize,
    dim: usize,
    query: &[f32],
    k: usize,
) -> TopKSelector {
    let mut selector = TopKSelector::new(k);

    // Issue #510（TASK-156・CORE-14）: 4 行単位でブロックカーネル
    // （`kernel::dot_block4`）へディスパッチし、行間でクエリのロードを 1 回に
    // 共有する。端数（4 の倍数に満たない末尾）とブロック内で 1 行でも
    // `vectors` が不足する場合は、既存の 1 行ずつの経路（[`push_row`]）へ
    // フォールバックする。選出（`TopKSelector`）はスコア・id の全順序で行うため
    // push 順には依存せず、ブロック化しても結果集合・順序は 1 行版と変わらない。
    let (blocks, remainder) = ids.as_chunks::<4>();
    let mut base_row = row_offset;
    for block_ids in blocks {
        let row_slice = |offset: usize| -> Option<&[f32]> {
            let row = base_row.saturating_add(offset);
            let start = row.saturating_mul(dim);
            let end = start.saturating_add(dim);
            vectors.get(start..end)
        };
        let (r0, r1, r2, r3) = (row_slice(0), row_slice(1), row_slice(2), row_slice(3));
        // `as_chunks::<4>()` の型契約上 `block_ids: &[u64; 4]` は常に長さ 4 のため
        // 分解は infallible（`chunks_exact` 時代の到達不能フォールバックは不要）。
        let [id0, id1, id2, id3] = *block_ids;

        match (r0, r1, r2, r3) {
            (Some(v0), Some(v1), Some(v2), Some(v3)) => {
                let scores = crate::kernel::dot_block4([v0, v1, v2, v3], query);
                let ids4 = [id0, id1, id2, id3];
                for (id, score) in ids4.into_iter().zip(scores) {
                    push_score(&mut selector, id, score);
                }
            }
            _ => {
                push_row(&mut selector, id0, r0, query);
                push_row(&mut selector, id1, r1, query);
                push_row(&mut selector, id2, r2, query);
                push_row(&mut selector, id3, r3, query);
            }
        }
        base_row = base_row.saturating_add(4);
    }

    for (offset, &id) in remainder.iter().enumerate() {
        let row = base_row.saturating_add(offset);
        let start = row.saturating_mul(dim);
        let end = start.saturating_add(dim);
        push_row(&mut selector, id, vectors.get(start..end), query);
    }

    selector
}

/// [`search_range`] の 1 行分の候補投入（ブロック化のフォールバック経路・端数行の
/// 双方が共有する）。`vector` が `None`（アリーナ側の不変条件破れ）・スコアが
/// 非有限（NaN/Inf 混入）のいずれの場合も `kernel.rs::CpuScalarProvider::search` と
/// 同じ理由で当該行だけを候補から除外する（呼び出し全体は継続。厳密な
/// fail-closed ではない点は `kernel.rs` 側のコメント参照）。
fn push_row(selector: &mut TopKSelector, id: u64, vector: Option<&[f32]>, query: &[f32]) {
    let Some(vector) = vector else {
        return;
    };
    push_score(selector, id, crate::kernel::dot(vector, query));
}

/// 計算済みスコア 1 件の投入（`dot_block4` 経路・[`push_row`] の双方が共有する
/// 非有限値除外ロジック）。
fn push_score(selector: &mut TopKSelector, id: u64, score: f32) {
    if !score.is_finite() {
        // 格納ベクトルの NaN/Inf 混入に対する除外
        // （`kernel.rs::CpuScalarProvider::search` と同じ理由）。
        return;
    }
    selector.push(CandidateHit { id, score });
}

/// 試験だけが使う、スレッド生成の失敗の注入と予算の収支の記録。どちらも呼び出し元スレッドの
/// TLS なので、並行して走るほかの試験へは影響しない。
#[cfg(test)]
pub(crate) mod spawn_fault {
    use std::cell::Cell;

    thread_local! {
        /// 残り何回の生成を成功させるか（`None` は注入なし）。
        static SUCCESSES_LEFT: Cell<Option<usize>> = const { Cell::new(None) };
        static INJECTED: Cell<usize> = const { Cell::new(0) };
        static BUDGET_HELD: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn should_fail() -> bool {
        match SUCCESSES_LEFT.get() {
            None => false,
            Some(0) => {
                INJECTED.set(INJECTED.get() + 1);
                true
            }
            Some(n) => {
                SUCCESSES_LEFT.set(Some(n - 1));
                false
            }
        }
    }

    pub(super) fn budget_acquired(n: usize) {
        BUDGET_HELD.set(BUDGET_HELD.get() + n);
    }

    pub(super) fn budget_released(n: usize) {
        BUDGET_HELD.set(BUDGET_HELD.get() - n);
    }

    /// このスレッドが確保したまま返していないワーカー予算の枠数。
    pub(crate) fn budget_held() -> usize {
        BUDGET_HELD.get()
    }

    /// `successes` 回だけ生成を成功させ、以後を失敗させて `body` を実行する。
    /// 戻り値は `body` の結果と、実際に失敗させた回数。
    pub(crate) fn with_successes<R>(successes: usize, body: impl FnOnce() -> R) -> (R, usize) {
        SUCCESSES_LEFT.set(Some(successes));
        INJECTED.set(0);
        let result = body();
        SUCCESSES_LEFT.set(None);
        (result, INJECTED.get())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 4 の倍数でも分割数の倍数でもない行数のデータ（同点を含む）。
    fn fault_corpus() -> (Vec<u64>, Vec<u32>, Vec<f32>) {
        let rows = 2311usize;
        let ids: Vec<u64> = (0..rows as u64).collect();
        let slots: Vec<u32> = (0..rows as u32).collect();
        let vectors = (0..rows)
            .flat_map(|i| [(i % 97) as f32 - 48.0, (i % 13) as f32])
            .collect();
        (ids, slots, vectors)
    }

    fn dot_bits(hits: Vec<CandidateHit>) -> Vec<(u64, u32)> {
        hits.into_iter()
            .map(|h| (h.id, h.score.to_bits()))
            .collect()
    }

    fn cosine_bits(hits: Vec<DistanceHit>) -> Vec<(u64, u64)> {
        hits.into_iter()
            .map(|h| (h.id, h.distance.to_bits()))
            .collect()
    }

    /// 全部失敗（0）・一部失敗（1・3）のどれでも、全部成功・単一区画と全順位が一致する。
    fn assert_same_under_spawn_failures<R: PartialEq + std::fmt::Debug>(run: impl Fn(usize) -> R) {
        let expected = run(1);
        assert_eq!(run(5), expected, "all spawns succeed");
        for successes in [0, 1, 3] {
            let (got, injected) = spawn_fault::with_successes(successes, || run(5));
            assert_eq!(injected, 1, "stops spawning at the first failure");
            assert_eq!(got, expected, "successes={successes}");
        }
    }

    #[test]
    fn spawn_failures_keep_every_row_in_all_four_scans() {
        let (ids, slots, vectors) = fault_corpus();
        let query = [1.0f32, 0.5];
        let (dim, k) = (2, ids.len());
        assert_same_under_spawn_failures(|partitions| {
            let input = SearchInput {
                ids: &ids,
                vectors: &vectors,
                dim,
                query: &query,
                k,
            };
            dot_bits(search_partitioned(input, partitions).expect("search"))
        });
        assert_same_under_spawn_failures(|partitions| {
            let input = SubsetSearchInput {
                slots: &slots,
                vectors: &vectors,
                dim,
                query: &query,
                k,
            };
            dot_bits(search_subset_partitioned(input, partitions).expect("subset"))
        });
        assert_same_under_spawn_failures(|partitions| {
            let input = CosineSearchInput {
                ids: &ids,
                vectors: &vectors,
                dim,
                query: &query,
                k,
                row_norms_sq: None,
            };
            cosine_bits(search_cosine_partitioned(input, partitions).expect("cosine"))
        });
        assert_same_under_spawn_failures(|partitions| {
            let input = SubsetSearchInput {
                slots: &slots,
                vectors: &vectors,
                dim,
                query: &query,
                k,
            };
            cosine_bits(search_cosine_subset_partitioned(input, partitions).expect("cosine subset"))
        });
    }

    #[test]
    fn repeated_spawn_failures_release_the_worker_budget() {
        let (ids, _, vectors) = fault_corpus();
        let query = [1.0f32, 0.5];
        // 漏れれば枠の総数（64）を超える回数だけ失敗させる。
        let mut total_injected = 0;
        for _ in 0..100 {
            let input = SearchInput {
                ids: &ids,
                vectors: &vectors,
                dim: 2,
                query: &query,
                k: 3,
            };
            let (hits, injected) =
                spawn_fault::with_successes(0, || ParallelSearchProvider.search(input));
            assert_eq!(hits.expect("search").len(), 3);
            assert_eq!(spawn_fault::budget_held(), 0);
            total_injected += injected;
        }
        // 1 コアでは生成に進まない。それ以外では失敗の経路を通ったことを確かめる。
        if std::thread::available_parallelism().is_ok_and(|n| n.get() >= 2) {
            assert!(total_injected > 0, "the spawn failure path was never taken");
        }
    }

    #[test]
    fn panic_in_the_caller_side_scan_is_reported_as_worker_panicked() {
        let (result, injected) = spawn_fault::with_successes(1, || {
            scan_partitioned(8, 4, |range| {
                assert!(range.start == 0, "induced for test");
            })
        });
        assert_eq!(injected, 1);
        assert_eq!(result, Err(KernelError::WorkerPanicked));
    }

    #[test]
    fn top_k_returns_highest_dot_product_scores() {
        let ids = [1u64, 2, 3, 4];
        let vectors = [1.0, 0.0, 2.0, 0.0, 0.0, 1.0, 3.0, 0.0];
        let query = [1.0, 0.0];
        let input = SearchInput {
            ids: &ids,
            vectors: &vectors,
            dim: 2,
            query: &query,
            k: 2,
        };
        let hits = ParallelSearchProvider.search(input).expect("search ok");
        assert_eq!(
            hits,
            vec![
                CandidateHit { id: 4, score: 3.0 },
                CandidateHit { id: 2, score: 2.0 }
            ]
        );
    }

    #[test]
    fn non_finite_query_is_rejected() {
        let ids = [1u64];
        let vectors = [1.0, 0.0];
        for query in [
            [f32::NAN, 0.0],
            [f32::INFINITY, 0.0],
            [0.0, f32::NEG_INFINITY],
        ] {
            let input = SearchInput {
                ids: &ids,
                vectors: &vectors,
                dim: 2,
                query: &query,
                k: 1,
            };
            let err = ParallelSearchProvider.search(input).unwrap_err();
            assert_eq!(err, KernelError::NonFiniteQuery, "query={query:?}");
        }
    }

    #[test]
    fn dim_mismatch_query_is_rejected() {
        let ids = [1u64];
        let vectors = [1.0, 0.0];
        let query = [1.0, 0.0, 0.0];
        let input = SearchInput {
            ids: &ids,
            vectors: &vectors,
            dim: 2,
            query: &query,
            k: 1,
        };
        let err = ParallelSearchProvider.search(input).unwrap_err();
        assert_eq!(
            err,
            KernelError::DimMismatch {
                expected: 2,
                found: 3
            }
        );
    }

    #[test]
    fn k_zero_returns_empty() {
        let ids = [1u64];
        let vectors = [1.0, 0.0];
        let query = [1.0, 0.0];
        let input = SearchInput {
            ids: &ids,
            vectors: &vectors,
            dim: 2,
            query: &query,
            k: 0,
        };
        let hits = ParallelSearchProvider.search(input).expect("search ok");
        assert!(hits.is_empty());
    }

    #[test]
    fn multi_thread_path_is_deterministic_across_repeated_runs() {
        // MIN_ROWS_PER_THREAD を超える規模でマルチスレッド経路を実際に使わせ、
        // 同一入力を 2 回実行して結果が完全一致することを確認する（CORE-3・SEARCH-4）。
        let dim = 16usize;
        let row_count = MIN_ROWS_PER_THREAD * 4 + 7;
        let mut ids = Vec::with_capacity(row_count);
        let mut vectors = Vec::with_capacity(row_count * dim);
        for i in 0..row_count {
            ids.push(i as u64);
            for d in 0..dim {
                vectors.push(((i * dim + d) % 97) as f32 * 0.01 - 0.5);
            }
        }
        let query: Vec<f32> = (0..dim).map(|d| (d as f32) * 0.1 - 0.5).collect();

        let run = || {
            let input = SearchInput {
                ids: &ids,
                vectors: &vectors,
                dim: dim as u32,
                query: &query,
                k: 20,
            };
            ParallelSearchProvider.search(input).expect("search ok")
        };
        let first = run();
        let second = run();
        assert_eq!(first, second);
        assert_eq!(first.len(), 20);
    }

    // object-safety の固定（CORE-13）: `Box<dyn SearchProvider>` として保持できること。
    #[test]
    fn provider_is_object_safe() {
        let _boxed: Box<dyn SearchProvider> = Box::new(ParallelSearchProvider);
    }

    #[test]
    fn search_range_with_nonzero_offset_skips_only_the_row_straddling_the_vectors_boundary() {
        // 非 0 の `row_offset`（実際の並列パスで各ワーカーが受け取る値）を使い、担当範囲の
        // 途中で `vectors` が尽きても境界の 1 行だけが除外されることを、スレッド数
        // （CI 環境のコア数依存）に依存せず直接検証する。`row_offset = 0` だと
        // `row = row_offset + idx` が `row = idx` と区別できないため、必ず非 0 にする。
        let dim = 2usize;
        // 6 行分（0..6）の embedding のうち、末尾の行 5 だけ 1 要素分足りない
        // （`vectors.len() == 11` は `6 * dim == 12` に対して 1 要素不足）。
        let vectors = [
            1.0f32, 0.0, // row 0
            2.0, 0.0, // row 1
            3.0, 0.0, // row 2
            4.0, 0.0, // row 3
            5.0, 0.0, // row 4
            6.0, // row 5（1 要素欠落・境界外）
        ];
        let query = [1.0f32, 0.0];
        // 担当範囲は絶対行 4..6（id=100 → row 4, id=101 → row 5）。
        let ids = [100u64, 101];
        let row_offset = 4usize;

        let selector = search_range(&ids, &vectors, row_offset, dim, &query, 10);
        let hits = selector.into_sorted_vec();

        // row 4（id=100）は `vectors[8..10]` が範囲内 → score 5.0 で選出される。
        // row 5（id=101）は `vectors[10..12]` が範囲外 → 当該行だけ除外される
        // （パーティション全体が消える実装なら空集合になり、このアサーションが落ちる）。
        assert_eq!(
            hits,
            vec![CandidateHit {
                id: 100,
                score: 5.0
            }]
        );
    }

    #[test]
    fn search_range_with_non_multiple_of_4_row_count_matches_scalar_reference() {
        // Issue #510（TASK-156・CORE-14）の 4 行ブロックカーネル化の回帰: 行数が
        // 4 の倍数でない（2 ブロック＋端数 1）場合でも `search_range`
        // （`ParallelSearchProvider` が使う共通経路）の選出結果が
        // `CpuScalarProvider`（1 行版参照実装）とビット単位で一致することを確認する。
        use crate::kernel::CpuScalarProvider;

        let dim = 6usize;
        let n = 9usize; // chunks_exact(4) で 2 ブロック + 端数 1 行。
        let mut ids = Vec::with_capacity(n);
        let mut vectors = Vec::with_capacity(n * dim);
        for i in 0..n {
            ids.push(i as u64);
            for d in 0..dim {
                vectors.push(((i * dim + d) % 17) as f32 * 0.1 - 0.7);
            }
        }
        let query: Vec<f32> = (0..dim).map(|d| (d as f32) * 0.13 - 0.4).collect();

        let make_input = || SearchInput {
            ids: &ids,
            vectors: &vectors,
            dim: dim as u32,
            query: &query,
            k: 5,
        };

        let simd_hits = ParallelSearchProvider
            .search(make_input())
            .expect("simd ok");
        let scalar_hits = CpuScalarProvider.search(make_input()).expect("scalar ok");
        assert_eq!(
            simd_hits, scalar_hits,
            "n が 4 の倍数でない場合もブロック化経路と 1 行版参照実装の選出が一致すること"
        );
    }

    #[test]
    fn search_range_block_with_one_missing_row_only_skips_that_row() {
        // 4 行ブロック内で末尾 1 行だけ `vectors` が不足する場合、ブロック全体
        // ではなく当該行のみが選出対象から除外されること（`dot_block4_impl` の
        // `uniform_len` 判定不成立 → per-row フォールバック経路が正しく機能する
        // ことの直接検証。Issue #510。フラット配列の構造上「途中の行だけ欠落」は
        // 表現できない——欠落は必ず末尾行から生じる——ため、
        // `search_range_with_nonzero_offset_skips_only_the_row_straddling_the_vectors_boundary`
        // と同じ「末尾行が範囲外」の構図を、4 行ブロックの内部で検証する）。
        let dim = 2usize;
        // 3 行分（0..3）のみ完全で、ブロック内 4 行目（行 3・id=13）はまるごと
        // 範囲外（`vectors.len() == 6` は `4 * dim == 8` に対して 2 要素不足）。
        let vectors = [
            1.0f32, 0.0, // row 0 (id=10)
            2.0, 0.0, // row 1 (id=11)
            3.0, 0.0, // row 2 (id=12)
        ];
        let query = [1.0f32, 0.0];
        let ids = [10u64, 11, 12, 13];

        let selector = search_range(&ids, &vectors, 0, dim, &query, 10);
        let hits = selector.into_sorted_vec();

        // row 3（id=13）だけが `vectors.get(6..8)` の範囲外で除外され、他 3 行は
        // 通常どおり選出される。
        assert_eq!(
            hits,
            vec![
                CandidateHit { id: 12, score: 3.0 },
                CandidateHit { id: 11, score: 2.0 },
                CandidateHit { id: 10, score: 1.0 },
            ]
        );
    }

    #[test]
    fn search_range_with_dim_zero_and_k_zero_does_not_panic() {
        // Issue #510: 4 行ブロックカーネル化後も `dim == 0`／`k == 0` で panic せず
        // 空集合を返すこと（`as_chunks::<8>()` 等のブロックカーネル内部が dim=0 の
        // 空スライスを問題なく扱えることの回帰）。
        let ids = [1u64, 2, 3, 4, 5];
        let vectors: [f32; 0] = [];
        let query: [f32; 0] = [];

        let selector = search_range(&ids, &vectors, 0, 0, &query, 0);
        assert!(selector.into_sorted_vec().is_empty());
    }

    #[test]
    fn multi_thread_path_matches_scalar_reference_when_vectors_are_truncated() {
        // レビューで実機再現された条件（dim=32, n=5000, 末尾 1 行分の vectors を
        // truncate）を縮小再現し、`ParallelSearchProvider`（マルチスレッド経路を強制する
        // 規模）と `CpuScalarProvider` の選出集合が一致することを確認する。
        use crate::kernel::CpuScalarProvider;

        let dim = 16usize;
        let row_count = MIN_ROWS_PER_THREAD * 2 + 3;
        let mut ids = Vec::with_capacity(row_count);
        let mut vectors = Vec::with_capacity(row_count * dim);
        for i in 0..row_count {
            ids.push(i as u64);
            for d in 0..dim {
                vectors.push(((i * dim + d) % 89) as f32 * 0.01 - 0.4);
            }
        }
        // 末尾行 1 行分の vectors を truncate し、`ids.len() * dim != vectors.len()` の
        // 不変条件破れを再現する。
        vectors.truncate(vectors.len() - dim / 2);
        let query: Vec<f32> = (0..dim).map(|d| (d as f32) * 0.05 - 0.3).collect();

        let make_input = || SearchInput {
            ids: &ids,
            vectors: &vectors,
            dim: dim as u32,
            query: &query,
            k: 20,
        };

        let simd_hits = ParallelSearchProvider
            .search(make_input())
            .expect("simd ok");
        let scalar_hits = CpuScalarProvider.search(make_input()).expect("scalar ok");

        // `dot` を共有するため id・score とも bit 単位で一致する。
        assert_eq!(
            simd_hits, scalar_hits,
            "ParallelSearchProvider と CpuScalarProvider の選出 id・score が一致すること"
        );
    }

    #[test]
    fn multi_thread_path_matches_scalar_reference_for_near_tie_scores_at_dim_ge_16() {
        // `dim >= 16` かつマルチスレッド経路（`MIN_ROWS_PER_THREAD` を超える規模）で、
        // 複数行がほぼ同一スコア（僅差）になる入力に対しても、`ParallelSearchProvider` と
        // `CpuScalarProvider` の Top-k が完全一致することを確認する（加算順序の分岐による
        // 丸め誤差で集合・順序が食い違わないこと）。
        use crate::kernel::CpuScalarProvider;

        let dim = 32usize;
        let row_count = MIN_ROWS_PER_THREAD * 3 + 11;
        let mut ids = Vec::with_capacity(row_count);
        let mut vectors = Vec::with_capacity(row_count * dim);
        for i in 0..row_count {
            ids.push(i as u64);
            for d in 0..dim {
                // 行ごとにベクトル要素の並び順だけを変える（総和はほぼ同じになるよう
                // 値の集合を固定し、行内の順序を row index で回転させる）ことで、
                // 内積の加算順序に依存する丸め誤差が出やすい「ほぼ同スコア」の
                // 候補群を作る。
                let phase = (i + d) % dim;
                vectors.push(((phase % 17) as f32) * 0.1 - 0.8);
            }
        }
        let query: Vec<f32> = (0..dim).map(|d| ((d % 13) as f32) * 0.1 - 0.6).collect();

        let make_input = || SearchInput {
            ids: &ids,
            vectors: &vectors,
            dim: dim as u32,
            query: &query,
            k: 10,
        };

        let simd_hits = ParallelSearchProvider
            .search(make_input())
            .expect("simd ok");
        let scalar_hits = CpuScalarProvider.search(make_input()).expect("scalar ok");

        assert_eq!(
            simd_hits, scalar_hits,
            "僅差スコアの Top-k 境界でも ParallelSearchProvider と CpuScalarProvider の \
             選出 id・順序・score が一致すること"
        );
    }

    #[test]
    fn scoped_worker_panic_is_mapped_to_worker_panicked_error_without_repanicking() {
        // `search()` の並列経路が使う `join_all_or_panicked` を直接検証する。
        //
        // 意図的にパニックするハンドルを先頭と末尾に置く。`collect::<Result<_, _>>()` では
        // 先頭の `Err` で早期リターンし、末尾のハンドルは未 `join` のまま残る。
        // `std::thread::scope` は未 `join` の panic ハンドルをスコープ終了時に再 panic
        // するため、`KernelError::WorkerPanicked` へ写像される前に panic が伝播する
        // （末尾も panic させないとこの経路は再現しない）。`join_all_or_panicked` は全ハンドルを
        // 先に `join()` し尽くすため、再 panic が起きないことを確認する。
        //
        // パニックメッセージが標準の panic hook 経由でテスト出力に出るのを避けるため、
        // 一時的に無音の hook へ差し替える。
        let previous_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let result = std::thread::scope(|scope| {
            let panicking_handle_a =
                scope.spawn(|| -> TopKSelector { panic!("induced for test (first)") });
            let ok_handle = scope.spawn(|| TopKSelector::new(1));
            let panicking_handle_b =
                scope.spawn(|| -> TopKSelector { panic!("induced for test (last)") });
            join_all_or_panicked(vec![panicking_handle_a, ok_handle, panicking_handle_b])
        });
        std::panic::set_hook(previous_hook);

        // `TopKSelector` は `PartialEq` を実装しないため `Ok` 側の値比較はできないが、
        // `Err` 変種であることの確認だけで本テストの目的（fail-closed マッピングと
        // 再 panic なし）には十分。
        assert!(matches!(result, Err(KernelError::WorkerPanicked)));
    }

    // Issue #654: `search_subset` の単一スレッド経路が、`slots` の行を gather して
    // `CpuScalarProvider::search` を呼んだ場合とビット同一の結果になること。
    #[test]
    fn search_subset_single_thread_matches_gathered_scalar_reference() {
        use crate::kernel::CpuScalarProvider;

        let dim = 6usize;
        let rows = 20usize; // MIN_ROWS_PER_THREAD 未満・単一スレッド経路を強制。
        let mut vectors = Vec::with_capacity(rows * dim);
        for i in 0..rows {
            for d in 0..dim {
                vectors.push(((i * dim + d) % 17) as f32 * 0.1 - 0.7);
            }
        }
        let query: Vec<f32> = (0..dim).map(|d| (d as f32) * 0.13 - 0.4).collect();
        let slots: Vec<u32> = vec![1, 3, 4, 7, 9, 12, 15, 19];

        let subset_hits = ParallelSearchProvider
            .search_subset(SubsetSearchInput {
                slots: &slots,
                vectors: &vectors,
                dim: dim as u32,
                query: &query,
                k: 4,
            })
            .expect("search_subset ok");

        let mut gathered = Vec::new();
        let mut ids = Vec::new();
        for &slot in &slots {
            let start = slot as usize * dim;
            gathered.extend_from_slice(&vectors[start..start + dim]);
            ids.push(slot as u64);
        }
        let reference_hits = CpuScalarProvider
            .search(SearchInput {
                ids: &ids,
                vectors: &gathered,
                dim: dim as u32,
                query: &query,
                k: 4,
            })
            .expect("scalar ok");

        assert_eq!(subset_hits, reference_hits);
    }

    // `search_subset` の並列経路（候補数が `MIN_ROWS_PER_THREAD` を超える規模）が、
    // gather 済み `CpuScalarProvider::search` とビット同一の結果になること。同点誘発
    // （同一ベクトルを多数含む）フィクスチャでタイブレークの一致も検証する。偶数スロット
    // のみへ絞り込んだ後の候補数が `MIN_ROWS_PER_THREAD` の 2 倍以上になるよう、
    // 絞り込み前の `rows` を候補数ベースで決める（分割・部分結果マージを確実に通すため）。
    #[test]
    fn search_subset_parallel_path_matches_gathered_scalar_reference_with_ties() {
        use crate::kernel::CpuScalarProvider;

        let dim = 8usize;
        // 偶数スロットへの絞り込みで候補数がおよそ半分になるため、候補数が
        // `MIN_ROWS_PER_THREAD * 2` を上回るよう `rows` を余裕を持って確保する。
        let rows = MIN_ROWS_PER_THREAD * 6 + 5;
        let mut vectors = Vec::with_capacity(rows * dim);
        for i in 0..rows {
            for d in 0..dim {
                // 同点を誘発するため、行を 16 件ごとに繰り返すパターンにする。
                let phase = (i % 16) * dim + d;
                vectors.push(((phase % 11) as f32) * 0.1 - 0.5);
            }
        }
        let query: Vec<f32> = (0..dim).map(|d| ((d % 5) as f32) * 0.2 - 0.4).collect();
        // 候補スロットは全行の約半分（偶数番のみ）を昇順・重複なしで選ぶ。
        let slots: Vec<u32> = (0..rows as u32).filter(|s| s % 2 == 0).collect();

        // 実行環境が複数コアを持つ場合に限り、この規模で実際に並列経路（複数
        // ワーカーへのスロット分割＋部分結果マージ）へ入ることを非 vacuous に
        // 確認する。`available_parallelism` が
        // 1（コンテナ制約等）を返す環境では `thread_count_for` が単一スレッドへ
        // 縮退するのは仕様どおりであり、CI 環境のコア数に依存してテスト自体が
        // 不安定化しないよう条件付きにする。
        if std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            >= 2
        {
            assert!(
                thread_count_for(slots.len()) >= 2,
                "この規模（候補数 {}）では並列経路を通るはず",
                slots.len()
            );
        }

        let subset_hits = ParallelSearchProvider
            .search_subset(SubsetSearchInput {
                slots: &slots,
                vectors: &vectors,
                dim: dim as u32,
                query: &query,
                k: 15,
            })
            .expect("search_subset ok");

        let mut gathered = Vec::new();
        let mut ids = Vec::new();
        for &slot in &slots {
            let start = slot as usize * dim;
            gathered.extend_from_slice(&vectors[start..start + dim]);
            ids.push(slot as u64);
        }
        let reference_hits = CpuScalarProvider
            .search(SearchInput {
                ids: &ids,
                vectors: &gathered,
                dim: dim as u32,
                query: &query,
                k: 15,
            })
            .expect("scalar ok");

        assert_eq!(subset_hits, reference_hits);
        assert_eq!(subset_hits.len(), 15);
    }

    #[test]
    fn search_subset_object_safe_and_k_zero_or_empty_returns_empty() {
        let boxed: Box<dyn SearchProvider> = Box::new(ParallelSearchProvider);
        let vectors = [1.0f32, 0.0];
        let query = [1.0f32, 0.0];
        let empty: [u32; 0] = [];
        assert!(boxed
            .search_subset(SubsetSearchInput {
                slots: &[0],
                vectors: &vectors,
                dim: 2,
                query: &query,
                k: 0,
            })
            .expect("k=0 ok")
            .is_empty());
        assert!(boxed
            .search_subset(SubsetSearchInput {
                slots: &empty,
                vectors: &vectors,
                dim: 2,
                query: &query,
                k: 1,
            })
            .expect("empty slots ok")
            .is_empty());
    }

    #[test]
    fn search_range_by_slots_with_non_multiple_of_4_and_missing_row_skips_only_that_row() {
        // Issue #654: `search_range_by_slots` の 4 スロットブロック化 + フォールバック
        // が `search_range`（絶対行版）と同じ「欠損 1 行だけ除外」規約を守ること。
        let dim = 2usize;
        let vectors = [
            1.0f32, 0.0, // slot 0
            2.0, 0.0, // slot 1
            3.0, 0.0, // slot 2
        ]; // slot 3 は範囲外（vectors.len()==6 は 4*dim==8 に対して不足）。
        let query = [1.0f32, 0.0];
        let slots = [0u32, 1, 2, 3];

        let selector = search_range_by_slots(&slots, &vectors, dim, &query, 10);
        let hits = selector.into_sorted_vec();
        assert_eq!(
            hits,
            vec![
                CandidateHit { id: 2, score: 3.0 },
                CandidateHit { id: 1, score: 2.0 },
                CandidateHit { id: 0, score: 1.0 },
            ]
        );
    }
    /// Issue #3216: コサイン並列版の単体テスト用の決定的な疑似乱数（外部クレート非依存）。
    fn cosine_fixture(rows: usize, dim: usize) -> (Vec<u64>, Vec<f32>) {
        let mut x: u32 = 0x9E37_79B9;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x % 2001) as f32 / 1000.0 - 1.0
        };
        let ids: Vec<u64> = (0..rows as u64).map(|i| i + 100).collect();
        let mut vectors: Vec<f32> = (0..rows * dim).map(|_| next()).collect();
        // 同点（重複ベクトル）・ゼロノルム・f32 オーバーフロー行を境界をまたぐ位置へ混ぜる。
        if rows > 40 {
            let dup: Vec<f32> = vectors[3 * dim..4 * dim].to_vec();
            for r in [13usize, 21, 22, 37] {
                vectors[r * dim..(r + 1) * dim].copy_from_slice(&dup);
            }
            vectors[5 * dim..6 * dim].fill(0.0);
            vectors[17 * dim..18 * dim].fill(1.0e30);
        }
        (ids, vectors)
    }

    fn bits(hits: &[DistanceHit]) -> Vec<(u64, u64)> {
        hits.iter().map(|h| (h.id, h.distance.to_bits())).collect()
    }

    #[test]
    fn cosine_partitioned_is_bit_identical_to_single_thread() {
        let dim = 7usize;
        let query: Vec<f32> = (0..dim).map(|i| i as f32 * 0.3 - 0.7).collect();
        for rows in [0usize, 1, 3, 4, 5, 41, 63, 130] {
            let (ids, vectors) = cosine_fixture(rows, dim);
            let norms = crate::kernel::row_norms_sq(&vectors, dim as u32).expect("norms");
            let short_norms = vec![1.0f32; rows.saturating_add(1)];
            for k in [0usize, 1, 5, rows, rows + 9] {
                for norms_opt in [None, Some(&norms[..]), Some(&short_norms[..])] {
                    let mk = || CosineSearchInput {
                        ids: &ids,
                        vectors: &vectors,
                        row_norms_sq: norms_opt,
                        dim: dim as u32,
                        query: &query,
                        k,
                    };
                    let reference = crate::kernel::cosine_top_k(mk()).expect("ref");
                    for parts in [1usize, 2, 3, 16] {
                        let got = search_cosine_partitioned(mk(), parts).expect("par");
                        assert_eq!(
                            bits(&got),
                            bits(&reference),
                            "rows={rows} k={k} parts={parts}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn cosine_partitioned_skips_only_missing_rows() {
        let dim = 4usize;
        let (ids, mut vectors) = cosine_fixture(50, dim);
        vectors.truncate(30 * dim + 2); // 末尾が欠ける（行 30 以降が範囲外）
        let query = [0.5f32, -0.25, 1.0, 0.125];
        let mk = || CosineSearchInput {
            ids: &ids,
            vectors: &vectors,
            row_norms_sq: None,
            dim: dim as u32,
            query: &query,
            k: 100,
        };
        let reference = crate::kernel::cosine_top_k(mk()).expect("ref");
        assert_eq!(reference.len(), 30);
        for parts in [2usize, 3, 16] {
            let got = search_cosine_partitioned(mk(), parts).expect("par");
            assert_eq!(bits(&got), bits(&reference), "parts={parts}");
        }
    }

    #[test]
    fn cosine_subset_partitioned_is_bit_identical_to_slots_kernel() {
        let dim = 6usize;
        let (_, vectors) = cosine_fixture(120, dim);
        let query: Vec<f32> = (0..dim).map(|i| 0.4 - i as f32 * 0.1).collect();
        // 範囲外スロット（200 以降）と 4 の倍数でない件数を含める。
        let slots: Vec<u32> = (0..120u32).filter(|s| s % 3 != 1).chain(200..203).collect();
        for k in [0usize, 1, 10, 1000] {
            let mk = || SubsetSearchInput {
                slots: &slots,
                vectors: &vectors,
                dim: dim as u32,
                query: &query,
                k,
            };
            let reference = crate::kernel::cosine_top_k_slots(mk()).expect("ref");
            for parts in [1usize, 2, 3, 16] {
                let got = search_cosine_subset_partitioned(mk(), parts).expect("par");
                assert_eq!(bits(&got), bits(&reference), "k={k} parts={parts}");
            }
        }
    }

    #[test]
    fn cosine_error_contract_matches_single_thread() {
        let ids = [1u64, 2];
        let vectors = [1.0f32, 0.0, 0.0, 1.0];
        let mk = |query: &'static [f32], k: usize| CosineSearchInput {
            ids: &ids,
            vectors: &vectors,
            row_norms_sq: None,
            dim: 2,
            query,
            k,
        };
        assert_eq!(
            search_cosine_partitioned(mk(&[1.0], 1), 2),
            Err(KernelError::DimMismatch {
                expected: 2,
                found: 1
            })
        );
        assert_eq!(
            search_cosine_partitioned(mk(&[f32::NAN, 0.0], 1), 2),
            Err(KernelError::NonFiniteQuery)
        );
        assert_eq!(search_cosine_partitioned(mk(&[1.0, 0.0], 0), 2), Ok(vec![]));
    }

    #[test]
    fn cosine_real_parallel_path_is_deterministic_and_matches_reference() {
        let dim = 8usize;
        let rows = MIN_ROWS_PER_THREAD * 4 + 7;
        let (ids, vectors) = cosine_fixture(rows, dim);
        let query: Vec<f32> = (0..dim).map(|i| (i as f32).sin()).collect();
        let mk = || CosineSearchInput {
            ids: &ids,
            vectors: &vectors,
            row_norms_sq: None,
            dim: dim as u32,
            query: &query,
            k: 25,
        };
        let a = ParallelSearchProvider.search_cosine(mk()).expect("a");
        let b = ParallelSearchProvider.search_cosine(mk()).expect("b");
        let reference = crate::kernel::cosine_top_k(mk()).expect("ref");
        assert_eq!(bits(&a), bits(&b));
        assert_eq!(bits(&a), bits(&reference));
    }
}
