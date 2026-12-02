//! 検索エンジンの選択・構築レイヤ（TASK-131・対象ビヘイビア: CORE-9）。
//!
//! `core.rs` の [`crate::core::EngineCore::open`] から呼ばれ、`Box<dyn SearchProvider>`
//! （`kernel.rs::SearchProvider`、CORE-13）を構築して返す。差し替え点は新しい trait 階層を
//! 作らず CORE-13 の provider 注入へ一本化し、新しい ANN 実装は [`SearchEngineKind`] と
//! [`build`] の分岐を足すだけで追加できる。選択はコード上の明示指定のみで、環境変数・設定
//! ファイルによる実行時の経路上書きは設けない（CORE-12）。実行経路の判定は
//! `dispatch.rs::select_execution_path` が担い、CPU 実装の provider は `CpuSimd` の場合だけ
//! 実行される（`Gpu` は fail-closed に拒否）。
//!
//! # ANN（HNSW）の opt-in 結線（ADR `docs/design/ann-index-adoption.md` B 案）
//!
//! [`SearchEngineKind::Hnsw`] は `EngineCore::open_with_engine`／`from_storage_with_engine` を
//! 明示的に呼んだ場合だけ選ばれ、[`default_kind`]／[`default_engine`]（既定は
//! [`SearchEngineKind::ParallelBruteForce`]）には影響しない。`HnswSearchProvider` は索引を持たず
//! 常に全件フォールバックし、世代整合キャッシュは provider の外側（`sql::hnsw_cache`）で
//! SQL 表層のフィルタなし `Ranking::Distance` にだけ接続される。
//!
//! ## 不正な `HnswParams` を型で到達不能にする
//!
//! [`SearchEngineKind::Hnsw`] は検証済みの [`crate::hnsw::ValidatedHnswParams`]（構築は
//! `HnswParams::validate` を通る `new` のみ）を保持するため、不正値を持つ `Hnsw`・provider・
//! `EngineCore` は型として存在せず [`build`] は infallible。untrusted な `HnswParams` からの
//! 入口は [`hnsw_kind`] のみで、その [`SearchEngineError`] だけが構築失敗を表す。既定エンジンへ
//! の黙った縮退や `KernelError::WorkerPanicked` の転用は fail-open・分類の偽装のため採らない。

use crate::hnsw::provider::HnswSearchProvider;
use crate::hnsw::{HnswParams, ValidatedHnswParams};
use crate::kernel::{CpuScalarProvider, SearchProvider};
use crate::parallel_search::ParallelSearchProvider;
use std::fmt;

/// 選択可能な検索エンジン。
///
/// 各 variant はいずれも `kernel.rs::SearchProvider` の実装を返す（CORE-13 の
/// 単一 trait 階層への一本化。本モジュールは新規 trait を定義しない）。
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchEngineKind {
    /// 単一スレッド・スカラー演算の参照実装（[`crate::kernel::CpuScalarProvider`]）。
    /// 他 provider の正解値検証用途が主で、既定エンジンではない。
    CpuScalarBruteForce,
    /// マルチスレッド並列の総当たり Top-k（[`crate::parallel_search::ParallelSearchProvider`]、
    /// TASK-126）。既定エンジン（[`default_engine`] 参照）。
    ParallelBruteForce,
    /// HNSW 近似最近傍探索（`hnsw.rs::HnswIndex`、Issue #403 ADR B 案）。opt-in
    /// （モジュールドキュメント「ANN（HNSW）の opt-in 結線」節参照）。保持する
    /// [`crate::hnsw::ValidatedHnswParams`] は型として検証済みであることが
    /// 保証されている（モジュールドキュメント「不正な `HnswParams` を型で
    /// 到達不能にする」節参照）。
    Hnsw(ValidatedHnswParams),
}

/// 未検証 `HnswParams` から `SearchEngineKind`／`SearchProvider` を構築しようとして
/// 失敗した理由。
///
/// TASK-152・ERR-2 の分類リストへの登録・`wire_code()` の公開は行わない。字面上近い
/// `22023` は既存分類 `error_format::ErrorClass::OperationIdContentMismatch`
/// （TASK-101・RECOVER-10）が占有しており、流用すると ERR-2 の「分類 ⇔ `wire_code`
/// 一意対応」契約（`error_format.rs::wire_codes_are_pairwise_distinct`）が崩れる。
/// wire／SQL 表層への露出は無く、正式登録は spec 側のビヘイビア ID 確定後の別タスク
/// （`docs/design/hnsw-search-engine-wiring.md` 参照）。
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchEngineError {
    /// [`HnswParams::validate`] が拒否した。
    InvalidHnswParams(crate::hnsw::HnswError),
}

impl fmt::Display for SearchEngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SearchEngineError::InvalidHnswParams(err) => {
                write!(f, "invalid HNSW search engine params: {err}")
            }
        }
    }
}

impl std::error::Error for SearchEngineError {
    /// 内包する [`crate::hnsw::HnswError`] をエラーチェーンへ接続する
    /// （`core.rs::OpenWithEngineError::source` と同じ方針。接続しないと詳細が
    /// `source()` チェーン越しに辿れず失われる）。
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            SearchEngineError::InvalidHnswParams(e) => Some(e),
        }
    }
}

impl fmt::Display for SearchEngineKind {
    /// 診断・`EXPLAIN`（#411 の担当。本 Issue は表示専用の生成元のみ用意する）向けの
    /// 人間可読表現。`FromStr` の対は本 Issue 時点で呼び出し元が存在しないため設けない
    /// （untrusted 文字列パーサを使う先が無いまま追加しない）。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SearchEngineKind::CpuScalarBruteForce => write!(f, "cpu_scalar_brute_force"),
            SearchEngineKind::ParallelBruteForce => write!(f, "parallel_brute_force"),
            SearchEngineKind::Hnsw(params) => {
                let acorn = match params.acorn_max_visible_ratio() {
                    Some(r) => r.to_string(),
                    None => "none".to_string(),
                };
                let acorn_expansion = match params.acorn_max_expansion_ratio() {
                    Some(r) => r.to_string(),
                    None => "none".to_string(),
                };
                write!(
                    f,
                    "hnsw(m={},ef_construction={},ef_search={},full_scan_ratio={},resident={},sparse_visited_max={},acorn_max_visible_ratio={},acorn_max_expansion_ratio={})",
                    params.m,
                    params.ef_construction,
                    params.ef_search,
                    params.full_scan_ratio(),
                    params.resident_precision(),
                    params.sparse_visited_max(),
                    acorn,
                    acorn_expansion
                )
            }
        }
    }
}

/// 未検証の `HnswParams` から検証済み `SearchEngineKind::Hnsw` を構築する唯一の入口。
///
/// `params` が [`HnswParams::validate`] を拒否する値の場合は [`SearchEngineError`] を
/// 返し、通過した場合のみ [`SearchEngineKind::Hnsw`] を返す。untrusted な
/// 文字列・設定値から `SearchEngineKind::Hnsw` を組み立てる経路
/// （`core.rs::EngineCore::open_with_engine` 等の呼び出し元）は必ずこの関数を経由する。
/// 一度 [`SearchEngineKind::Hnsw`] が構築されれば、その値を渡す [`build`]・
/// `open_with_engine`／`from_storage_with_engine` は Hnsw 検証を理由に失敗しない
/// （検証は型 [`crate::hnsw::ValidatedHnswParams`] が保証する）。
pub fn hnsw_kind(params: HnswParams) -> Result<SearchEngineKind, SearchEngineError> {
    let validated =
        ValidatedHnswParams::new(params).map_err(SearchEngineError::InvalidHnswParams)?;
    Ok(SearchEngineKind::Hnsw(validated))
}

/// `kind` に対応する `SearchProvider` 実装を構築する（infallible）。
///
/// `SearchEngineKind::Hnsw` が保持する [`crate::hnsw::ValidatedHnswParams`] は
/// 構築時点で検証済みであることが型で保証されているため（モジュールドキュメント
/// 「不正な `HnswParams` を型で到達不能にする」節）、本関数は `Err` を返す必要が
/// ない。未検証の `HnswParams` から `SearchEngineKind::Hnsw` を得たい場合は
/// [`hnsw_kind`] を先に呼ぶこと。
///
/// 呼び出し元（`core.rs::EngineCore::open` 等）はここで返る `Box<dyn SearchProvider>` を
/// そのまま `EngineCore::with_provider` へ渡す想定（object-safe な trait のため
/// ジェネリクスなしで受け渡しできる）。
pub fn build(kind: SearchEngineKind) -> Box<dyn SearchProvider> {
    match kind {
        SearchEngineKind::CpuScalarBruteForce => Box::new(CpuScalarProvider),
        SearchEngineKind::ParallelBruteForce => Box::new(ParallelSearchProvider),
        SearchEngineKind::Hnsw(params) => Box::new(HnswSearchProvider::new(params)),
    }
}

/// HNSW opt-in（[`SearchEngineKind::Hnsw`]）時に HNSW 経路を使うテーブルの
/// 範囲（`docs/design/index-declaration-effects.md`「HNSW（テーブル単位）」）。
///
/// `crate::core::EngineCore::with_hnsw_scope` で設定し、`wire-server` の起動時
/// CLI フラグ `--hnsw-scope`（プロセス全体・1 回限り）から到達する。HNSW
/// opt-in が無効な構築（既定エンジン）では参照されず、全テーブル厳密
/// （brute-force）のまま。判定本体は `crate::catalog::hnsw_targeted_in_txn`
/// で、SQL 表層・Rust API・`EXPLAIN` の全経路がこれを共有する。いずれの値でも
/// 判定はテーブル単位で、他テーブルの `USING hnsw` 宣言はクエリ対象テーブルの
/// 経路・結果に影響しない。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HnswScope {
    /// 全テーブルで HNSW を使う（既定。`USING hnsw` 宣言はカタログへ記録される
    /// だけで経路を変えない）。宣言導入前の opt-in 挙動と同一。
    #[default]
    All,
    /// `CREATE INDEX ... USING hnsw` を宣言したテーブルだけ HNSW を使い、
    /// 未宣言テーブルは厳密（brute-force）。`DROP INDEX` で厳密へ戻る。
    Declared,
}

/// 既定の検索エンジン種別（`ParallelBruteForce`）。[`EngineCore::open`]
/// （`core.rs`）・[`default_engine`] が参照する唯一の既定値の源泉であり、
/// 既定エンジンを固定するテストはこの関数の戻り値を検証する。
pub fn default_kind() -> SearchEngineKind {
    SearchEngineKind::ParallelBruteForce
}

/// 既定の検索エンジンを構築する（`EngineCore::open` から呼ばれる既定経路）。
///
/// 現時点の既定は [`default_kind`]（[`SearchEngineKind::ParallelBruteForce`]、
/// マルチスレッド並列総当たり）。挙動は `EngineCore::open` が従来
/// `ParallelSearchProvider` を直接生成していたときと同一で、性能・結果の回帰は
/// 発生しない。
pub fn default_engine() -> Box<dyn SearchProvider> {
    build(default_kind())
}

#[cfg(test)]
mod tests {
    use super::*;

    // object-safety の固定（CORE-13 の一本化要件）: build/default_engine の戻り値型が
    // `Box<dyn SearchProvider>` であることをコンパイル時代入で固定する。
    #[test]
    fn build_and_default_return_boxed_search_provider() {
        let _cpu: Box<dyn SearchProvider> = build(SearchEngineKind::CpuScalarBruteForce);
        let _parallel: Box<dyn SearchProvider> = build(SearchEngineKind::ParallelBruteForce);
        let _hnsw: Box<dyn SearchProvider> =
            build(SearchEngineKind::Hnsw(ValidatedHnswParams::default()));
        let _default: Box<dyn SearchProvider> = default_engine();
    }

    // 既定エンジン不変（受け入れ条件 (a) の型レベル部分）。
    #[test]
    fn default_kind_is_parallel_brute_force() {
        assert_eq!(default_kind(), SearchEngineKind::ParallelBruteForce);
    }

    #[test]
    fn hnsw_default_params_pass_validation() {
        assert!(HnswParams::default().validate().is_ok());
        assert!(hnsw_kind(HnswParams::default()).is_ok());
    }

    // `hnsw_kind` が唯一の検証入口であることの回帰。不正な `HnswParams` は
    // `SearchEngineKind::Hnsw` へ到達できず、`hnsw_kind` の時点で拒否される。
    #[test]
    fn hnsw_kind_rejects_invalid_params() {
        let invalid = HnswParams {
            m: 1, // HnswParams::validate は m < 2 を拒否する
            ..HnswParams::default()
        };
        let err = match hnsw_kind(invalid) {
            Ok(_) => panic!("m=1 must be rejected"),
            Err(e) => e,
        };
        assert!(matches!(err, SearchEngineError::InvalidHnswParams(_)));
    }

    #[test]
    fn hnsw_kind_accepts_valid_params() {
        let kind = hnsw_kind(HnswParams::default()).expect("default params must validate");
        let _provider: Box<dyn SearchProvider> = build(kind);
    }

    // `SearchEngineError::source()` が内包 `HnswError` を返すことの固定。`None` だと
    // `OpenWithEngineError::source()`（`core.rs`）から `HnswError` の詳細まで辿れない。
    #[test]
    fn search_engine_error_source_returns_hnsw_error() {
        use std::error::Error as _;
        let inner = crate::hnsw::HnswError::InvalidParams {
            reason: "test reason",
        };
        let err = SearchEngineError::InvalidHnswParams(inner.clone());
        let source = err
            .source()
            .expect("InvalidHnswParams variant must expose a source");
        assert_eq!(
            source.to_string(),
            inner.to_string(),
            "source() must return the wrapped HnswError"
        );
    }

    #[test]
    fn display_hnsw_includes_params() {
        let kind = SearchEngineKind::Hnsw(
            ValidatedHnswParams::new(HnswParams {
                m: 32,
                ef_construction: 200,
                ef_search: 128,
            })
            .unwrap(),
        );
        assert_eq!(
            kind.to_string(),
            "hnsw(m=32,ef_construction=200,ef_search=128,full_scan_ratio=1/10,resident=f32,sparse_visited_max=0,acorn_max_visible_ratio=none,acorn_max_expansion_ratio=none)"
        );
        assert_eq!(
            SearchEngineKind::ParallelBruteForce.to_string(),
            "parallel_brute_force"
        );
        assert_eq!(
            SearchEngineKind::CpuScalarBruteForce.to_string(),
            "cpu_scalar_brute_force"
        );
    }
}
