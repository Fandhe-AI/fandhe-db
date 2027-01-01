//! engine クレート: fandhe-db のコアロジック層。データロード・検索カーネル・認証・RLS 相当の
//! テナント境界・redb 永続化を担い、wire プロトコルの詳細は持たない。`wire-server` から
//! 呼ばれるライブラリで、ワークスペース内の相互参照は path 依存に限る
//! （.claude/rules/coding-rust.md）。タスクと対象ビヘイビアの対応は `docs/spec/05-tasks.md`。
//!
//! - 実行経路: `dispatch.rs::select_execution_path`（副作用なしの決定表）が入力 → 経路の
//!   判断を集約する。外部から上書きする機構は設けない（CORE-12）。
//! - SIMD: `isa.rs` が実行時検出し、`unsafe` のカーネルは検出成功時のみ構築される
//!   sealed トークン経由でしか呼べない。
//! - GPU: `gpu_batch.rs`（`wgpu` =30.0.1）を `batch_fallback.rs::FallbackBatchEngine::build_with_gpu`
//!   から primary として差し込める。`gpu_batch::packed_i8` は opt-in の候補生成経路（primary へ未接続）。
//! - テナント境界: 行 `id` の一意性スコープはテナント内で、行ストアの物理キーは
//!   `(tenant_id, id)`（`catalog.rs::user_rows_table_def`）。`tenant.rs::insert_row` の重複検出は
//!   導出テナントの名前空間内だけを見るため、他テナント行の有無が `23505` として観測されない。
//!   旧フォーマット（キーが `id` のみ）の DB は `catalog.rs::map_row_table_error` が拒否する。
//! - 検索結果: `kernel.rs::SearchHit` と `core::VectorCore::get_row` は `(tenant_id, id)` を
//!   キーに取り、`CandidateHit` のテナント解決は provider の外側で行う。
//! - 書き込み認可: `tenant.rs` のガードは `PolicyContext::is_owner` の単一照合パスで判定し、
//!   読み取りの `is_visible` とは独立。集計（`sql::aggregate`・`sql::group_by`）は可視行のみ
//!   完全デコードし、他テナントの存在・件数・グループ値を漏らさない。

// RECOVER-8（fail_fast）の例外は `recovery::stderr_log::write_line`／
// `log_stderr!` に一本化する（Issue #1081）。通常ビルド・bin では `eprintln!`
// の再混入を lint で防ぎ、`#[cfg(test)]` のテストコードと test_util は対象外
// とする（`make lint` は `--all-targets` で動くため、テストの通常アサーション
// 出力は妨げない）。
#![cfg_attr(not(test), deny(clippy::print_stderr))]
// 書き込み側の表操作（`WriteTransaction` の `open_table`・`delete_table`・`rename_table` 等）の
// 直呼びは `clippy.toml` の `disallowed-methods` で禁止し、変更ログの捕捉つき
// `storage::change_log::CaptureWriteTxn` の `*_logged` を経由させる（RECOVER-14・D1 の層 1）。
// 単体テスト（`#[cfg(test)]`）は、永続内容の検査・破壊・裏口の対照のため素の redb を直接開くことを
// 許す。製品コードへは漏れない: CI の `rust-ci` が呼ぶ外部 workflow（Fandhe-AI/actions の
// `rust-base-ci.yml`）は `cargo clippy --workspace --all-targets --all-features -- -D warnings`
// （`make lint` と同じ）を実行し、`cfg(test)` でない lib ビルドも検査するため、製品コードの直呼びは
// この許可の外で必ず検出される。
#![cfg_attr(test, allow(clippy::disallowed_methods))]

pub(crate) mod advisory_lock;
pub mod arena;
pub mod batch_fallback;
pub mod batch_limits;
pub mod batch_search;
pub mod bit_string;
pub mod buffer_pool;
pub mod builtin_catalog;
pub mod bytea;
pub mod catalog;
pub mod chunking;
pub mod collation;
pub(crate) mod column_rewrite;
pub(crate) mod constraint;
pub mod core;
pub mod correlated_limits;
pub mod crypto;
pub mod datetime;
pub mod declarative_filter;
pub mod dictionary;
pub mod dispatch;
pub mod embedding;
pub mod error_format;
pub(crate) mod f16;
pub mod function_limits;
pub(crate) mod gin_index;
pub mod gpu_batch;
pub mod group_by_limits;
pub mod hnsw;
pub mod hybrid;
pub mod incremental;
pub(crate) mod index_build;
pub mod interrupt;
pub mod isa;
pub mod join_limits;
pub mod json;
pub(crate) mod json_text;
pub mod jsonpath_limits;
pub mod kernel;
pub(crate) mod key_index;
pub mod nesting_limits;
pub mod notice;
pub mod numeric;
pub mod oid_value;
pub mod parallel_search;
// PL/pgSQL の構文解析器（Issue #2224・SQL-68）。結線（`LANGUAGE plpgsql` の受理・実行器）は
// #2217／#2225 が行うため、呼び出し元は当面テストだけ（`catalog::function` と同じ扱い）。
#[allow(dead_code)]
pub(crate) mod plpgsql;
// PL/pgSQL の実行上限（Issue #2224・#2225）。wire-server の CLI が `PlpgsqlLimits` を組み立てる。
pub mod headline_limits;
pub mod plpgsql_limits;
pub mod policy;
pub mod precision;
pub mod query_planner;
pub mod recovery;
pub mod recursive_cte_limits;
pub mod regex_limits;
pub mod regex_match;
pub mod rerank;
pub mod result_limits;
pub mod rls;
pub mod row_codec;
pub mod scalar_float;
pub mod scan_limits;
pub mod schema_limits;
pub mod scoring_boost;
pub mod search_engine;
pub(crate) mod search_order;
pub mod sparse;
pub mod sparse_vector;
pub mod sparsevec_limits;
pub(crate) mod sq8;
pub mod sql;
pub mod storage;
pub mod temp_table_limits;
pub mod tenant;
pub mod text_query_limits;
// 注意: `test_sync` は feature `test-sync-points` 限定（既定ビルドには存在しない）。
// core_api.snapshot は `pub mod` 行のみをテキスト抽出し cfg 属性を含めないため、
// スナップショット上は無条件の `pub mod test_sync;` として記録される（Issue #1363）。
#[cfg(feature = "test-sync-points")]
pub mod test_sync;
pub mod tiering;
pub(crate) mod trigger;
pub mod trigger_limits;
pub mod txn;
pub mod uuid;
pub mod wasm_udf;
pub mod window_limits;

/// テスト専用の共通ヘルパ群（Issue #173）。`#[cfg(test)]` 限定・非公開のため
/// `pub mod` を含まず `scripts/check_core_api.sh` の到達性スナップショットに影響しない。
///
/// `temp_db` 自身の自己テスト（`temp_db_tests`）は本モジュール配下でのみ
/// コンパイル・実行される（Issue #201 レビュー対応）。`tests/*.rs` 側は
/// `#[path = "../src/test_util/temp_db.rs"] mod temp_db;` で `temp_db.rs` 単体のみを
/// 取り込むため、結合テストバイナリごとの重複実行は発生しない。
#[cfg(test)]
mod test_util {
    pub mod corrupt_allocator_state;
    pub mod sql_words;
    pub mod temp_db;
    mod temp_db_tests;
}

/// engine クレートの識別子。
///
/// wire-server がリンク時にこのクレートへ到達可能であることを確認するための
/// プレースホルダ API（TASK-66 時点の雛形）。後続タスクで実際の公開 API に置き換わる。
pub const ENGINE_NAME: &str = "engine";

#[cfg(test)]
mod tests {
    use super::*;

    // workspace の雛形が成立していること（クレートがビルド・リンクできること）を
    // 確認する smoke テスト。対象ビヘイビア ID なし（基盤タスクのため）。
    #[test]
    fn engine_name_is_stable() {
        assert_eq!(ENGINE_NAME, "engine");
    }
}
