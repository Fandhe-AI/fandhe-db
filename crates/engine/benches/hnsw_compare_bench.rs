//! 自作 HNSW（`engine::hnsw::HnswIndex`）と usearch（承認済み optional 依存
//! `usearch =2.26.1`・`contrast-bench` feature 限定）の構築時間（スレッド数ラダー）・
//! Recall@10・探索レイテンシを同一条件で比較する手動専用ベンチ
//! （`docs/design/ann-index-adoption.md` の実測補強。`docs/spec/05-tasks.md` TASK-132）。
//!
//! - 正規化: ベンチ冒頭で [`harness::hnsw_compare::l2_normalize_corpus`] を 1 回だけ呼び、
//!   self（`kernel::dot`）・usearch（`MetricKind::IP`）へ同じ正規化済み入力を渡す（内積最大化と
//!   コサイン類似度最大化が一致し、数値を単純比較できる）。ゼロベクトルは fail-closed で中断する。
//! - 実行経路: `make bench-hnsw-compare` からの手動専用で、`GITHUB_ACTIONS` 下は拒否する。
//!   `[[bench]] hnsw_compare_bench` は `required-features = ["contrast-bench"]`（C++ FFI を含む
//! - 実行経路: `make bench-hnsw-compare` からの手動専用で、`GITHUB_ACTIONS` 下は拒否する。
//!   `[[bench]]` は `required-features = ["contrast-bench"]`（C++ FFI を含む対照エンジン依存を
//!   他ベンチの failure domain から分離する）。
//!   usearch 側は `Index::new` → `reserve_capacity_and_threads` → 並列 `add` までを含める
//!   （engine 側が毎回の初期化コストを含むのと対称にするため）。パラメータの対応は
//!   `usearch_adapter::usearch_index_options` を参照する。
//! - Recall@10: ラダー最大スレッド数の索引と、同じ入力に対する単一の brute-force
//!   （`CpuScalarProvider`）対照で平均を出す。engine は threads=1 でも出し、並列構築で落ちていないことも記録する。
//! - 探索レイテンシ（参考値・合否閾値なし）: 同じクエリ集合を巡回した 1 クエリあたりの中央値 µs。
//!   spec 由来の閾値を持たないため実測値をそのまま出力する（`.claude/rules/spec-confidentiality.md`）。

#[allow(dead_code)]
mod harness;

use harness::env_report::EnvReport;
use harness::hnsw_build::generate_corpus;
use harness::hnsw_compare::usearch_adapter::{
    build_usearch_index_parallel, usearch_index_options, usearch_search_topk,
};
use harness::hnsw_compare::{
    average_recall_at_k, l2_normalize_corpus, ratio_self_over_usearch, refuse_under_github_actions,
    render_build_line, render_header_line, render_latency_line, render_ratio_line,
    render_recall_line, render_self_params_line, render_usearch_params_line, resolve_dim,
    resolve_queries, resolve_rows, resolve_thread_ladder, speedup, EF_SEARCH, TOP_K,
};
use harness::protocol::{run, run_bounded_retain, MeasurementConfig};

use engine::hnsw::{HnswIndex, HnswParams, HnswSearchScratch};
use engine::isa;
use engine::kernel::{CpuScalarProvider, SearchInput, SearchProvider};

fn running_under_github_actions() -> bool {
    std::env::var_os("GITHUB_ACTIONS").is_some()
}

/// engine 側 1 スレッド数点の構築時間中央値を計測する。
///
/// `protocol::run` は戻り値（構築済み索引）を計測区間の内側で drop する契約のため、
/// そのままでは索引解放コストが `build_median` へ混入する。索引の drop を計測区間の外側へ
/// 追い出す [`run_bounded_retain`]（`retain_capacity=1`。直前 1 件だけを保持し、次の反復で
/// 入れ替える際に古い索引を計測区間の外側で drop する）を使う。
fn measure_self_build(
    corpus: &[f32],
    dim: usize,
    params: HnswParams,
    threads: usize,
) -> Result<std::time::Duration, String> {
    let config = MeasurementConfig::new(20, 20, 0xC0FF_EE00 ^ threads as u64)
        .map_err(|e| format!("threads={threads}: {e}"))?;
    let (measurement, _retained) = run_bounded_retain(&config, 1, || {
        HnswIndex::build_with_threads(params, dim as u32, corpus, 1, threads)
            .expect("self build should succeed on well-formed corpus")
    })
    .map_err(|e| format!("threads={threads}: {e}"))?;
    Ok(measurement.summary.median)
}

/// usearch 側 1 スレッド数点の構築時間中央値を計測する。
///
/// [`measure_self_build`] と同じ理由で [`run_bounded_retain`] を使い、
/// usearch 側索引の解放コストも計測区間の外側へ追い出す。
fn measure_usearch_build(
    rows: usize,
    dim: usize,
    corpus: &[f32],
    threads: usize,
) -> Result<std::time::Duration, String> {
    let config = MeasurementConfig::new(20, 20, 0xBEEF_0000 ^ threads as u64)
        .map_err(|e| format!("threads={threads}: {e}"))?;
    let (measurement, _retained) = run_bounded_retain(&config, 1, || {
        build_usearch_index_parallel(rows, dim, corpus, threads)
            .expect("usearch parallel build should succeed on well-formed corpus")
    })
    .map_err(|e| format!("threads={threads}: {e}"))?;
    Ok(measurement.summary.median)
}

/// 探索レイテンシ計測の回数: クエリ数の整数倍で protocol 下限（20）以上の
/// 最小値。`queries` 本を `qi % len` で巡回するため、この回数なら本計測中に
/// 全クエリが同じ回数ずつ評価される。
fn latency_iterations_for(query_count: usize) -> u32 {
    const MIN_ITERATIONS: usize = 20;
    let n = query_count.max(1);
    let multiples = MIN_ITERATIONS.div_ceil(n).max(1);
    u32::try_from(n.saturating_mul(multiples)).unwrap_or(u32::MAX)
}

fn main() {
    if let Err(e) = refuse_under_github_actions(running_under_github_actions()) {
        eprintln!("hnsw_compare_bench: {e}");
        std::process::exit(1);
    }

    let detected = isa::current().isa();
    let env = EnvReport::capture(format!("{detected:?}"));
    println!("{env}");

    let rows = resolve_rows();
    let dim = resolve_dim();
    let queries_count = resolve_queries();
    let ladder = resolve_thread_ladder();
    println!("{}", render_header_line(rows, dim, queries_count, &ladder));

    let params = HnswParams::default();
    println!(
        "{}",
        render_self_params_line(params.m, params.ef_construction, params.ef_search)
    );
    let usearch_options = usearch_index_options(dim);
    println!(
        "{}",
        render_usearch_params_line(
            usearch_options.connectivity,
            usearch_options.expansion_add,
            usearch_options.expansion_search,
        )
    );

    let raw_corpus = match generate_corpus(0xC0BA_1234 ^ rows as u64, dim, rows) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("hnsw_compare_bench: corpus generation failed: {e}");
            std::process::exit(1);
        }
    };
    // クエリはコーパスとは別シードで、同じ生成器（`generate_corpus`）から
    // 「行数 = クエリ数」として生成する（モジュールコメント参照）。
    let raw_query_flat =
        match generate_corpus(0xC0BA_9999 ^ queries_count as u64, dim, queries_count) {
            Ok(q) => q,
            Err(e) => {
                eprintln!("hnsw_compare_bench: query generation failed: {e}");
                std::process::exit(1);
            }
        };

    // 2 エンジン（self・usearch）を同一条件で比較するため、コーパス・クエリを
    // ベンチ冒頭で 1 回だけ L2 正規化し、以降は両エンジンへ同じ正規化済み
    // バッファを渡す（モジュールコメント「コーパス正規化は 2 エンジン共通」
    // 参照。ゼロベクトル検出時は fail-closed で中断する）。
    let corpus = match l2_normalize_corpus(&raw_corpus, dim) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("hnsw_compare_bench: corpus normalization failed: {e}");
            std::process::exit(1);
        }
    };
    let query_flat = match l2_normalize_corpus(&raw_query_flat, dim) {
        Ok(q) => q,
        Err(e) => {
            eprintln!("hnsw_compare_bench: query normalization failed: {e}");
            std::process::exit(1);
        }
    };
    let queries: Vec<&[f32]> = query_flat.chunks(dim).collect();

    let mut had_error = false;
    let mut self_baseline: Option<std::time::Duration> = None;
    let mut usearch_baseline: Option<std::time::Duration> = None;
    let mut max_threads = 1usize;

    for &threads in &ladder {
        max_threads = max_threads.max(threads);

        match measure_self_build(&corpus, dim, params, threads) {
            Ok(median) => {
                if threads == 1 {
                    self_baseline = Some(median);
                }
                match speedup(self_baseline, median) {
                    Ok(sp) => println!("{}", render_build_line("self", threads, median, sp)),
                    Err(e) => {
                        eprintln!("hnsw_compare_bench: self speedup threads={threads}: {e}");
                        had_error = true;
                    }
                }

                match measure_usearch_build(rows, dim, &corpus, threads) {
                    Ok(usearch_median) => {
                        if threads == 1 {
                            usearch_baseline = Some(usearch_median);
                        }
                        match speedup(usearch_baseline, usearch_median) {
                            Ok(sp) => println!(
                                "{}",
                                render_build_line("usearch", threads, usearch_median, sp)
                            ),
                            Err(e) => {
                                eprintln!(
                                    "hnsw_compare_bench: usearch speedup threads={threads}: {e}"
                                );
                                had_error = true;
                            }
                        }

                        match ratio_self_over_usearch(median, usearch_median) {
                            Ok(ratio) => println!("{}", render_ratio_line(threads, ratio)),
                            Err(e) => {
                                eprintln!("hnsw_compare_bench: ratio threads={threads}: {e}");
                                had_error = true;
                            }
                        }
                    }
                    Err(e) => {
                        eprintln!("hnsw_compare_bench: {e}");
                        had_error = true;
                    }
                }
            }
            Err(e) => {
                eprintln!("hnsw_compare_bench: {e}");
                had_error = true;
            }
        }
    }

    if had_error {
        std::process::exit(1);
    }

    // Recall@10: ラダー最大スレッド数の索引（engine・usearch とも）を単一の
    // brute-force（`CpuScalarProvider`）対照で評価する。両エンジンとも
    // 同じ正規化済みコーパス・クエリを使うため brute-force 対照も 1 つで済む
    // （モジュールコメント「コーパス正規化は 2 エンジン共通」参照）。engine は
    // threads=1（逐次 `build` と同一グラフ）でも評価し、並列構築で Recall が
    // 落ちていないことをあわせて記録する。
    let ids: Vec<u64> = (0..rows as u64).collect();
    let brute = CpuScalarProvider;
    let mut brute_topk: Vec<Vec<u64>> = Vec::with_capacity(queries.len());
    for query in &queries {
        match brute.search(SearchInput {
            ids: &ids,
            vectors: &corpus,
            dim: dim as u32,
            query,
            k: TOP_K,
        }) {
            Ok(hits) => brute_topk.push(hits.into_iter().map(|h| h.id).collect()),
            Err(e) => {
                eprintln!("hnsw_compare_bench: brute-force reference search failed: {e}");
                std::process::exit(1);
            }
        }
    }

    let self_index_seq = match HnswIndex::build_with_threads(params, dim as u32, &corpus, 1, 1) {
        Ok(idx) => idx,
        Err(e) => {
            eprintln!("hnsw_compare_bench: self sequential build for recall failed: {e}");
            std::process::exit(1);
        }
    };
    let self_index_max = if max_threads == 1 {
        None
    } else {
        match HnswIndex::build_with_threads(params, dim as u32, &corpus, 1, max_threads) {
            Ok(idx) => Some(idx),
            Err(e) => {
                eprintln!("hnsw_compare_bench: self max-threads build for recall failed: {e}");
                std::process::exit(1);
            }
        }
    };
    let usearch_index_max = match build_usearch_index_parallel(rows, dim, &corpus, max_threads) {
        Ok(idx) => idx,
        Err(e) => {
            eprintln!("hnsw_compare_bench: usearch build for recall failed: {e}");
            std::process::exit(1);
        }
    };

    let mut recall_had_error = false;
    let mut self_seq_pairs = Vec::with_capacity(queries.len());
    let mut scratch = HnswSearchScratch::default();
    for (i, query) in queries.iter().enumerate() {
        match self_index_seq.search(query, TOP_K, EF_SEARCH, &mut scratch) {
            Ok(hits) => {
                self_seq_pairs.push((
                    brute_topk[i].clone(),
                    hits.into_iter().map(|h| h.id).collect(),
                ));
            }
            Err(e) => {
                eprintln!("hnsw_compare_bench: self sequential search failed: {e}");
                recall_had_error = true;
            }
        }
    }
    match average_recall_at_k(&self_seq_pairs) {
        Ok(recall) => println!("{}", render_recall_line("self", 1, recall)),
        Err(e) => {
            eprintln!("hnsw_compare_bench: self sequential recall: {e}");
            recall_had_error = true;
        }
    }

    if let Some(self_index_max) = &self_index_max {
        let mut self_max_pairs = Vec::with_capacity(queries.len());
        for (i, query) in queries.iter().enumerate() {
            match self_index_max.search(query, TOP_K, EF_SEARCH, &mut scratch) {
                Ok(hits) => {
                    self_max_pairs.push((
                        brute_topk[i].clone(),
                        hits.into_iter().map(|h| h.id).collect(),
                    ));
                }
                Err(e) => {
                    eprintln!("hnsw_compare_bench: self max-threads search failed: {e}");
                    recall_had_error = true;
                }
            }
        }
        match average_recall_at_k(&self_max_pairs) {
            Ok(recall) => println!("{}", render_recall_line("self", max_threads, recall)),
            Err(e) => {
                eprintln!("hnsw_compare_bench: self max-threads recall: {e}");
                recall_had_error = true;
            }
        }
    }

    let mut usearch_pairs = Vec::with_capacity(queries.len());
    for (i, query) in queries.iter().enumerate() {
        match usearch_search_topk(&usearch_index_max, query, TOP_K) {
            Ok(hit_ids) => usearch_pairs.push((brute_topk[i].clone(), hit_ids)),
            Err(e) => {
                eprintln!("hnsw_compare_bench: usearch search failed: {e}");
                recall_had_error = true;
            }
        }
    }
    match average_recall_at_k(&usearch_pairs) {
        Ok(recall) => println!("{}", render_recall_line("usearch", max_threads, recall)),
        Err(e) => {
            eprintln!("hnsw_compare_bench: usearch recall: {e}");
            recall_had_error = true;
        }
    }

    if recall_had_error {
        std::process::exit(1);
    }

    // 探索レイテンシ（参考値）: 同じクエリ集合を巡回し、1 クエリあたりの
    // 所要時間中央値を両者で出す。合否閾値は持たない情報提供専用の計測。
    // warmup・本計測とも回数をクエリ数の整数倍（protocol 下限 20 以上）に
    // 合わせ、全クエリが均等に評価されるようにする（固定 20 回では既定
    // queries=200 のうち 20 件しか計測されない）。
    let latency_index = self_index_max.as_ref().unwrap_or(&self_index_seq);
    let latency_iterations = latency_iterations_for(queries.len());
    let latency_config =
        match MeasurementConfig::new(latency_iterations, latency_iterations, 0xFACE_CAFE) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("hnsw_compare_bench: latency config: {e}");
                std::process::exit(1);
            }
        };

    let mut self_qi = 0usize;
    let self_latency = run(&latency_config, || {
        let query = queries[self_qi % queries.len()];
        self_qi += 1;
        latency_index
            .search(query, TOP_K, EF_SEARCH, &mut scratch)
            .expect("self search must succeed for well-formed synthetic input")
            .len()
    });
    match self_latency {
        Ok(m) => println!("{}", render_latency_line("self", m.summary.median)),
        Err(e) => {
            eprintln!("hnsw_compare_bench: self search latency: {e}");
            std::process::exit(1);
        }
    }

    let mut usearch_qi = 0usize;
    let usearch_latency = run(&latency_config, || {
        let query = queries[usearch_qi % queries.len()];
        usearch_qi += 1;
        usearch_search_topk(&usearch_index_max, query, TOP_K)
            .expect("usearch search must succeed for well-formed synthetic input")
            .len()
    });
    match usearch_latency {
        Ok(m) => println!("{}", render_latency_line("usearch", m.summary.median)),
        Err(e) => {
            eprintln!("hnsw_compare_bench: usearch search latency: {e}");
            std::process::exit(1);
        }
    }
}
