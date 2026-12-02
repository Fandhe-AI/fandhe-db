//! 性能計測プロトコル基盤（TASK-158。`docs/spec/05-tasks.md` TASK-158）。
//!
//! 性能系の受け入れ基準を測定・再測定するタスク（TASK-127・TASK-130・TASK-83 等）は、独自に
//! 計測ループを書かず必ず本モジュール経由で計測する。対象ビヘイビア ID なしの基盤タスク。
//!
//! - [`accept`] — 測定結果（p95・Recall・対照比）を数値基準と突き合わせる時間非依存の判定
//!   ヘルパ（TASK-127）。計測そのもの（`protocol`・`ab`）と責務を分け、`tests/bench_accept.rs`
//!   から実測タイマーに依存せず検証する。
//! - [`contrast`]（`contrast-bench` feature 限定）: CORE-5 の対照エンジンアダプタ。
//!   `contrast_bench.rs` からのみ呼ばれ、対照エンジン側（C++ FFI 含む）の障害が CORE-3/CORE-4
//!   のゲートへ波及しないよう `simd_bench.rs`・`accept.rs` の他判定関数から独立させる。
//!
//! # 利用側との契約
//!
//! - **決定性**: 入力生成は [`rng::DeterministicRng`] を通し、同一シードから同一の測定入力を
//!   再生成できること。
//! - **fail-closed**: プロトコル下限（warmup・計測回数）を回避できる構築経路を設けない。
//!   [`protocol::MeasurementConfig::new`] は下限未満を `Err` で拒否する。
//! - **同期完了の責務**: [`protocol::run`]・[`ab::run_ab`] に渡す `workload` は呼び出し元が
//!   1 回分の作業を同期的に完了させること（本基盤は完了同期を検証しない）。
//! - **取り込み経路**: `cargo bench` 経由のベンチ入口と `tests/bench_harness.rs` の両方が
//!   `#[path = "../benches/harness/mod.rs"]` で同一ソースを取り込む（新規クレートは追加しない）。
//!
//! 暗号用途禁止: [`rng::DeterministicRng`] は非暗号 PRNG で、ベンチ・テストの入力生成専用
//! （鍵・トークン等のセキュリティ用途に転用しない。OWASP A02）。

// クレートルート直下の再 export は置かない: 本モジュールは `cargo bench`
// バイナリ（`benches/measurement.rs`）と統合テスト（`tests/bench_harness.rs`）の
// 2 つの独立したコンパイル単位から `#[path]` で取り込まれ、双方が使う識別子の
// 集合が異なる。`pub use` でまとめて再 export すると、一方の単位でしか使わない
// 識別子が他方で unused import として `-D warnings` に引っかかるため、
// 各利用側はサブモジュール経由（`harness::protocol::...` 等）で必要な識別子のみ
// 個別に import する。
pub mod ab;
// Issue #1490: 集計の行ループ計測（aggregate_loop_bench.rs）向けの時間非依存ロジック。
pub mod accept;
pub mod aggregate_loop;
pub mod bench_engine;
pub mod chip;
#[cfg(feature = "contrast-bench")]
pub mod contrast;
pub mod cosine_method;
pub mod dot_block;
pub mod dot_kernel;
pub mod env_report;
pub mod gpu_scaling;
pub mod hybrid_latency;
// `hybrid_profile` の大半（コーパス生成・SQL 文組み立て・tokenize 複製・fail-closed 判定等）は
// `engine::hybrid::sparse_refetch_observed`（非既定 feature `bench-internals` 限定）に依存せず、
// 既定 feature の `cargo test -p fandhe-db-engine` でも検証すべきため、モジュール自体は
// 無条件でコンパイルする。`sparse_refetch_observed` に依存する関数（`sparse_refetch_schedule`）
// のみモジュール内で個別に `#[cfg(feature = "bench-internals")]` を付ける。
pub mod hnsw_build;
pub mod hnsw_compare;
pub mod hnsw_parallel_profile;
pub mod hnsw_search_latency;
pub mod hybrid_profile;
pub mod ingest_profile;
pub mod knn_profile;
pub mod parse_bind;
pub mod proc_stats;
pub mod protocol;
pub mod relational_p95;
pub mod rls_timing;
pub mod rng;
pub mod scalar_reference;
pub mod scan_stage_profile;
pub mod sql_c1;
pub mod stats;
pub mod tier;
