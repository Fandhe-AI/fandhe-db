//! 性能・Recall 受け入れ基準の回帰ベンチ（TASK-127。`docs/spec/05-tasks.md`・CORE-3, CORE-4,
//! SEARCH-4）。CORE-5 は failure domain 分離のため `contrast_bench.rs` が独立して判定する。
//!
//! 実測対象は `ParallelSearchProvider`（スレッド並列）が `kernel::dot` 経由で呼ぶ実行時検出
//! SIMD カーネル。基準未達なら非ゼロ終了する回帰ゲートで、`bench.yml` から実行する
//! （時間依存の値を混ぜないため `make ci` の対象外）。
//!
//! - ISA: 検出 ISA を [`EnvReport`] へ記録する。[`engine::isa::DetectedIsa::Scalar`] の環境は
//!   SIMD 経路が測定不能として fail-closed で非ゼロ終了する（ISA を上書きする手段は設けない）。
//! - CORE-3・SEARCH-4: p95 が上限以下（[`max_p95_from_env`]）。出力行に検出 ISA を併記する。
//! - CORE-4: 実測対象と `harness::scalar_reference::top_k_ids_scalar`（真のスカラー逐次和の
//!   総当たり）の Top-k 一致率が下限以上（[`min_recall_from_env`]）。`CpuScalarProvider` も
//!   SIMD カーネルを使うため、参照には使わない。
//! - 診断 A/B（[`harness::ab::run_ab`]）: SIMD+並列経路と単一スレッドのスカラー参照の比。Top-k
//!   選出等の差も乗るため SIMD 単独の効果ではない。合否に数えず、専用の小さい件数
//!   （`DIAG_AB_ROW_COUNT`）と下限の反復回数で実行する（`bench.yml` のタイムアウト対策）。
//!
//! 基準は `BENCH_MAX_P95_MS`・`BENCH_MIN_RECALL` から注入し、未設定・不正値は fail-closed。出力は
//! pass/fail と非数値の状態のみ（実測値から基準が逆算されうるため。`.claude/rules/spec-confidentiality.md`）。
//! 実測値は `--verbose`（[`verbose_requested`]）で opt-in でき、`GITHUB_ACTIONS` 下では拒否する。

// `harness` は `benches/measurement.rs`・`benches/parallel_smoke.rs` と同様、独立した
// コンパイル単位（cargo bench バイナリ）から取り込まれる共有ソース。本ファイルが
// 実際に使う項目のみで、未到達の `pub` 項目は `dead_code` 警告になりうるため
// モジュール全体を対象に許容する（`parallel_smoke.rs` と同一方針。`harness/mod.rs`
// 自体は変更しない）。
#[allow(dead_code)]
mod harness;

use harness::ab::run_ab;
use harness::accept::{
    check_p95_within_limit, check_recall_within_limit, p95_from_samples, recall_at_k, worst_recall,
};
use harness::env_report::EnvReport;
use harness::protocol::{run, MeasurementConfig};
use harness::rng::DeterministicRng;
use harness::scalar_reference::top_k_ids_scalar;

use engine::isa::DetectedIsa;
use engine::kernel::{SearchInput, SearchProvider};
use engine::parallel_search::ParallelSearchProvider;
use std::time::Duration;

/// 測定条件（行数・次元・k）。TASK-127・`parallel_smoke.rs` と同一値を用いる
/// （測定条件そのものは spec の SSOT だが、既存ベンチ〔TASK-126〕がすでに同じ値を
/// 公開コードへ含んでいるため新規の漏えいではない）。
const ROW_COUNT: usize = 100_000;
const DIM: usize = 768;
const TOP_K: usize = 20;

/// Recall@k 判定に使うクエリ本数（複数クエリの最小値〔worst-query〕で判定し、
/// 単一クエリでの偶然の完全一致に判定全体が引きずられないようにする。
/// 本数自体は本ベンチ独自の実装選択で spec 由来の値ではない）。
const RECALL_QUERY_COUNT: usize = 20;

/// 診断 A/B（合否に数えない `run_ab` 計測）専用の行数。
///
/// CORE-3/CORE-4 は `ROW_COUNT` 全件を判定根拠にするが、診断は比率だけが目的で、B 側
/// （`top_k_ids_scalar`）が全件の逐次内積＋`sort_by` を warmup+計測 70 回行うと
/// `bench.yml` の `timeout-minutes: 30` を圧迫するため、小さい専用データセットを使う。
///
/// 縮小しすぎると A 側がスレッド分割されず、ラベル `end_to_end_simd_parallel_path` と実態が
/// 食い違う。`parallel_search.rs::thread_count_for` は `row_count / MIN_ROWS_PER_THREAD`
/// （1024）でクランプするため 2 スレッド以上には 2,048 行以上が要る。その 4 倍を選ぶ。
/// ただしスレッド数は `available_parallelism()` にも制限されるため、実際の見込みは
/// `engine::parallel_search::expected_thread_count` で取得し、2 未満ならラベルを
/// `end_to_end_simd_single_thread_path_vs_scalar_reference_path` へ切り替える
/// （`main` の `diag_label`）。
const DIAG_AB_ROW_COUNT: usize = 4_096;

/// `BENCH_MAX_P95_MS` 環境変数（ミリ秒・整数）を読み取り、CORE-3・SEARCH-4 の
/// p95 上限として使う `Duration` を得る。未設定・非数値・0 以下は fail-closed で
/// 判定不能として扱う（数値そのものは spec が SSOT。本ファイルにはデフォルト値を
/// 持たない——`.claude/rules/spec-confidentiality.md`）。
///
/// GitHub Actions では未設定の repo variable（`vars.*`）は空文字列に解決されるため
/// （`.github/workflows/bench.yml` 参照）、CI での未設定時に実際にたどるのは
/// `std::env::var` の `Err`（"is not set"）ではなく、空文字列パース失敗の
/// "must be a positive integer" エラーである。いずれの経路でも fail-closed で
/// 非ゼロ終了する点は変わらない。
fn max_p95_from_env() -> Result<Duration, String> {
    let raw = std::env::var("BENCH_MAX_P95_MS")
        .map_err(|_| "BENCH_MAX_P95_MS is not set (see .github/workflows/bench.yml vars)")?;
    let millis: u64 = raw
        .trim()
        .parse()
        .map_err(|_| "BENCH_MAX_P95_MS must be a positive integer (milliseconds)".to_string())?;
    if millis == 0 {
        return Err("BENCH_MAX_P95_MS must be greater than 0".to_string());
    }
    Ok(Duration::from_millis(millis))
}

/// `BENCH_MIN_RECALL` 環境変数（`(0.0, 1.0]` の浮動小数点）を読み取り、CORE-4 の
/// Recall@k 下限として使う値を得る。範囲外・未設定・非数値は fail-closed で
/// 判定不能として扱う（`harness::accept::check_recall_within_limit` も同じ範囲を
/// 再検証するが、ここでは早期に人間可読なエラーを出すために先立って検証する）。
/// `0.0` は「どんな recall 値でも pass」となり CORE-4 のゲートを実質的に
/// 無効化するため、`max_p95_from_env` が `0` を拒否するのと対称に下限からも除外する。
///
/// GitHub Actions では未設定の repo variable（`vars.*`）は空文字列に解決されるため
/// （`.github/workflows/bench.yml` 参照）、実運用で未設定時にたどるのは主に
/// 数値パース失敗のエラーメッセージであり、`std::env::var` の `Err`（環境変数自体が
/// 存在しない場合）は主にローカル実行時の経路になる。いずれの経路でも fail-closed
/// で非ゼロ終了する点は変わらない。
fn min_recall_from_env() -> Result<f64, String> {
    let raw = std::env::var("BENCH_MIN_RECALL")
        .map_err(|_| "BENCH_MIN_RECALL is not set (see .github/workflows/bench.yml vars)")?;
    let value: f64 = raw
        .trim()
        .parse()
        .map_err(|_| "BENCH_MIN_RECALL must be a floating-point number".to_string())?;
    if !(value > 0.0 && value <= 1.0) {
        return Err("BENCH_MIN_RECALL must be within (0.0, 1.0]".to_string());
    }
    Ok(value)
}

/// `--verbose` 指定の有無を判定する。`[[bench]] simd_bench` は `harness = false` /
/// `test = false`（`Cargo.toml`）のため cargo 標準のベンチ引数パーサを経由できず、
/// 自前で `std::env::args()` を走査する（`tier_latency_bench.rs::help_requested` と
/// 同一パターン）。cargo が付与しうる未知の引数（`--bench` 等）は無視し、完全一致する
/// `--verbose` の有無のみを見る。
fn verbose_requested() -> bool {
    std::env::args().skip(1).any(|arg| arg == "--verbose")
}

/// GitHub Actions 上で実行されているかを判定する。`GITHUB_ACTIONS` は Actions が
/// ランナーへ自動設定する環境変数であり、値の中身は見ず存在有無のみを見る
/// （untrusted な値のパースを避ける）。`--verbose` と併用された場合に実測値の
/// public ログ混入を防ぐための defense-in-depth（モジュール冒頭コメント参照）。
fn running_under_github_actions() -> bool {
    std::env::var_os("GITHUB_ACTIONS").is_some()
}

fn main() {
    let verbose = verbose_requested();
    if verbose && running_under_github_actions() {
        eprintln!(
            "simd_bench: --verbose (numeric output) is not permitted under GitHub Actions because workflow logs are public; run locally without GITHUB_ACTIONS to see measured values"
        );
        std::process::exit(1);
    }

    let max_p95 = match max_p95_from_env() {
        Ok(v) => v,
        Err(msg) => {
            eprintln!("simd_bench: {msg}");
            std::process::exit(1);
        }
    };
    let min_recall = match min_recall_from_env() {
        Ok(v) => v,
        Err(msg) => {
            eprintln!("simd_bench: {msg}");
            std::process::exit(1);
        }
    };

    // 検出 ISA を記録する（`sql_c1_bench.rs` と同一パターン）。標準出力の env 行から
    // 「SIMD 経路を実際に測ったか」を後から確認できるようにする。
    let isa = engine::isa::current().isa();
    println!("{}", EnvReport::capture(format!("{isa:?}")));

    // Scalar 検出時は SIMD 経路が測定不能＝判定不能として fail-closed（モジュール
    // 冒頭コメント参照）。ISA を上書きする入口は意図的に設けない
    // （`isa.rs`「CORE-12 との整合」節と同じ方針）。
    if isa == DetectedIsa::Scalar {
        eprintln!(
            "simd_bench: no SIMD instruction set detected at runtime (isa=Scalar); SIMD path is not measurable on this host"
        );
        std::process::exit(1);
    }

    let mut rng = DeterministicRng::new(1);
    let ids: Vec<u64> = (0..ROW_COUNT as u64).collect();
    let mut vectors = Vec::with_capacity(ROW_COUNT * DIM);
    for _ in 0..ROW_COUNT {
        vectors.extend(rng.next_vector(DIM));
    }

    let mut passed = true;

    // --- CORE-3 / SEARCH-4: p95 レイテンシ ---
    let provider = ParallelSearchProvider;
    let latency_query = rng.next_vector(DIM);
    let config = MeasurementConfig::new(20, 50, 1).expect("protocol minimums satisfied");
    let measurement = run(&config, || {
        let input = SearchInput {
            ids: &ids,
            vectors: &vectors,
            dim: DIM as u32,
            query: &latency_query,
            k: TOP_K,
        };
        provider
            .search(input)
            .expect("search must succeed for well-formed synthetic input")
    })
    .expect("measurement must satisfy protocol minimums");

    let p95 = p95_from_samples(&measurement.samples).expect("non-empty samples must yield a p95");
    let p95_ok = check_p95_within_limit(p95, max_p95);
    passed &= p95_ok;
    // limit（BENCH_MAX_P95_MS）・実測値（median・p95）は意図的にログへ出力しない。
    // 閾値・実測値のいずれも public リポの Actions ログへ能動的に書き出さない
    // （モジュール冒頭コメント参照）。
    println!("p95_latency: rows={ROW_COUNT} dim={DIM} k={TOP_K} isa={isa:?} pass={p95_ok}");
    if verbose {
        println!(
            "verbose_p95_latency: median={:?} p95={p95:?}",
            measurement.summary.median,
        );
    }

    // --- CORE-4: ParallelSearchProvider（SIMD+並列） vs 真のスカラー逐次和の Top-k 一致率 ---
    // 参照は `harness::scalar_reference::top_k_ids_scalar`（`engine::isa::dot_scalar` による
    // 総当たり）。`CpuScalarProvider` も `kernel::dot` 経由で SIMD を使うため参照にならない。
    // SIMD レーン分割・FMA の丸め差を含む「SIMD 経路 vs 真のスカラー逐次和」の比較で、
    // クエリ間の平均ではなく worst-query（最小値）で判定する（`harness::accept::worst_recall`）。
    let mut recalls = Vec::with_capacity(RECALL_QUERY_COUNT);
    for _ in 0..RECALL_QUERY_COUNT {
        let query = rng.next_vector(DIM);

        let expected = top_k_ids_scalar(&ids, &vectors, DIM, &query, TOP_K)
            .expect("well-formed synthetic input yields a scalar reference top-k");
        let actual: Vec<u64> = provider
            .search(SearchInput {
                ids: &ids,
                vectors: &vectors,
                dim: DIM as u32,
                query: &query,
                k: TOP_K,
            })
            .expect("candidate search must succeed for well-formed synthetic input")
            .into_iter()
            .map(|hit| hit.id)
            .collect();

        recalls.push(recall_at_k(&expected, &actual).expect("non-empty reference top-k"));
    }
    let recall_min =
        worst_recall(&recalls).expect("RECALL_QUERY_COUNT queries yield a non-empty recall list");
    let recall_ok = check_recall_within_limit(recall_min, min_recall)
        .expect("min_recall validated by min_recall_from_env");
    passed &= recall_ok;
    // limit（BENCH_MIN_RECALL）・実測値（recall_min）は意図的にログへ出力しない
    // （p95_latency と同一方針。モジュール冒頭コメント参照）。
    println!(
        "topk_consistency(simd_parallel_vs_scalar_reference): k={TOP_K} queries={RECALL_QUERY_COUNT} pass={recall_ok}"
    );
    if verbose {
        println!("verbose_topk_consistency: recall_min={recall_min:.6}");
    }

    // CORE-5（対照エンジン比較）は `contrast_bench.rs` が独立バイナリとして判定する
    // （モジュール冒頭コメント参照）。

    // --- 診断 A/B: ParallelSearchProvider（SIMD+並列） vs 単一スレッド真のスカラー参照 ---
    // 合否には数えない（`sql_c1_bench.rs::diagnostic_ab` と同型）。**SIMD 単独効果の測定ではない**
    // （モジュール冒頭コメント参照）。`median_ratio` には並列化効果・Top-k 選出差も乗る。
    //
    // CORE-3/CORE-4 と同じ `ROW_COUNT` 件・warmup 20 回＋計測 50 回を流用すると、B 側の
    // `top_k_ids_scalar`（逐次内積＋全件 `sort_by`）が `bench.yml` の `timeout-minutes: 30` を
    // 圧迫し得る。診断が示したいのは比率なので、専用の小さいデータセット
    // （`DIAG_AB_ROW_COUNT` 件）とプロトコル下限ちょうどの反復回数（warmup 20 回・計測 20 回）で行う。
    let mut diag_ids: Vec<u64> = Vec::with_capacity(DIAG_AB_ROW_COUNT);
    let mut diag_vectors = Vec::with_capacity(DIAG_AB_ROW_COUNT * DIM);
    for i in 0..DIAG_AB_ROW_COUNT {
        diag_ids.push(i as u64);
        diag_vectors.extend(rng.next_vector(DIM));
    }
    let diag_config = MeasurementConfig::new(20, 20, 1).expect("protocol minimums satisfied");
    let ab_query = rng.next_vector(DIM);

    // A 側が複数スレッドへ分割されるかは行数だけでなく実行環境の並列度
    // （`parallel_search.rs::thread_count_for`）にも依存する。見込みスレッド数
    // （`expected_thread_count`）を事前取得し、2 未満なら「並列」を名乗らずラベルを実態に合わせる。
    let diag_expected_threads = engine::parallel_search::expected_thread_count(DIAG_AB_ROW_COUNT);
    let diag_label = if diag_expected_threads >= 2 {
        "end_to_end_simd_parallel_path_vs_scalar_reference_path"
    } else {
        "end_to_end_simd_single_thread_path_vs_scalar_reference_path"
    };
    match run_ab(
        &diag_config,
        || -> Vec<u64> {
            provider
                .search(SearchInput {
                    ids: &diag_ids,
                    vectors: &diag_vectors,
                    dim: DIM as u32,
                    query: &ab_query,
                    k: TOP_K,
                })
                .expect("candidate search must succeed for well-formed synthetic input")
                .into_iter()
                .map(|hit| hit.id)
                .collect()
        },
        || -> Vec<u64> {
            top_k_ids_scalar(&diag_ids, &diag_vectors, DIM, &ab_query, TOP_K)
                .expect("well-formed synthetic input yields a scalar reference top-k")
        },
    ) {
        Ok(ab) => {
            println!(
                "diagnostic_ab({diag_label}, not isolated to SIMD kernel alone): rows={DIAG_AB_ROW_COUNT} dim={DIM} k={TOP_K} expected_threads={diag_expected_threads} measured=true (not counted toward pass/fail; small dedicated dataset, not comparable to p95_latency's rows={ROW_COUNT} figure)"
            );
            if verbose {
                println!(
                    "verbose_diagnostic_ab: a_median={:?} b_median={:?} median_ratio={:.4}",
                    ab.a.summary.median, ab.b.summary.median, ab.median_ratio
                );
            }
        }
        Err(e) => {
            // A/B は診断情報であり合否に含めないため、算出不能（分母 0 等）でも
            // 本体の pass/fail には影響させない。ただし silent にはせず記録する。
            println!(
                "diagnostic_ab({diag_label}, not isolated to SIMD kernel alone): expected_threads={diag_expected_threads} unavailable ({e}) (not counted toward pass/fail)"
            );
        }
    }

    if !passed {
        eprintln!("simd_bench: acceptance criteria not met (TASK-127 CORE-3/CORE-4/SEARCH-4)");
        std::process::exit(1);
    }
}
