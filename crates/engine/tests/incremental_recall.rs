//! 増分インデックス（ファイル形 `INSERT` → チャンク化 → `Embedder` ベクトル化 → 置換書き込み）の
//! 回帰テスト（TASK-121、INDEX-1・INDEX-2。`docs/spec/05-tasks.md`・`docs/spec/04-behavior/indexing.md`）。
//! README 公開済みの要点に基づく本リポ独自の基準を検証するもので、private spec の受け入れ基準の転記ではない。
//! `incremental_index.rs`（単発挿入）と `incremental_write_perf.rs`（`Storage::put_batch` 単体）の間を埋め、
//! ファイル形挿入のパイプライン全体（`InsertOutcome.incremental` の `IndexTiming`）で「1 ファイル追加の性能」の
//! 代替指標（`index1_*`）と検索への反映（INDEX-2）を固定する。
//!
//! **検出対象**: 単一ファイル挿入が既存コーパス規模 N に比例して重くなる「再処理型」退行（再チャンク化・
//! 再埋め込みの反復）。増分/全体再構築比だけでは両方が同じ経路で O(N) へ動いて素通りしうるため、4 本柱で
//! 判定する（閾値は本テスト固有の回帰検知パラメータ）。**検出対象外**（engine 側の production 変更が要る別 Issue）:
//! 埋め込み回数が正常のまま既存ベクトルで行を再書き込みする・`tenant::replace_typed_rows_by_text_key` を
//! 余分に反復する「ストレージ書き込みのみ」の退行（`Storage` は具象型で書き込み回数を計装できない）。
//!
//! 1. **カウント判定**（[`index1_single_file_insert_work_is_independent_of_corpus_size`]。決定的・最優先）:
//!    [`CountingEmbedder`] で `embed_batch` の呼び出し回数・入力テキスト総数を数え、コーパス規模に関わらず
//!    「1 回・チャンク数分」に収まることを固定する（この単一ファイル経路は一括投入経路とは別コード経路）。
//! 2. **スケーリング判定**（[`index1_single_file_insert_time_does_not_scale_with_corpus_size`]）: 小規模／
//!    大規模コーパスの単一ファイル挿入時間が [`SCALING_SLACK`] 倍を超えて増加しないことを固定する。
//!    置換キー探索の線形走査による緩やかな増加は [`SCALING_SLACK`] 等で許容する。
//! 3. **全体再構築比判定**（[`index1_incremental_indexing_completes_within_ratio_threshold_of_full_rebuild`]）:
//!    `t_full` を一括投入 API（`execute_insert_sql_batch`。TASK-122・INDEX-4）の 1 バッチで計測する。
//!    **限界**: `index_file_batch` は `index_file` と同じ `embed_and_write_phase` を各ファイルに呼ぶため、
//!    再処理型退行は `t_full` も押し上げて判定が常に真になる。検出できるのは `index_file` 固有の退行に限る。
//! 4. **一括投入経路の再埋め込み量判定**（[`index1_full_rebuild_batch_embedding_quantity_is_independent_of_reprocessing`]。
//!    決定的。柱 3 の限界への対応）: [`CountingEmbedder`] を `execute_insert_sql_batch` へ挿し、`BASELINE_FILES + 1`
//!    件で呼び出し回数が `BASELINE_FILES + 1` 回、入力テキスト総数が `(BASELINE_FILES + 1) *
//!    expected_chunks_for_new_file()` に一致することを直接観測で固定する（応答の `chunks_written`／
//!    `rows_replaced` は自己申告値のため整合チェックにとどめる。検出できるのは再埋め込みを伴う退行のみ）。
//!
//! vacuous pass 防止: 柱 1〜3 の判定述語と柱 4 の直接観測値を再処理型退行モデル
//! （[`measure_simulated_full_reprocess`]・[`measure_simulated_batch_full_reprocess_counts`]）に通して
//! `false`（期待値超過）になることを [`index1_judgements_reject_simulated_full_reprocess_regression`] で固定する
//! （モデルに対する述語の動作確認で、柱 3 が実退行を検出できる証明ではない）。時間判定は比較する 2 系統を
//! ラウンドごとに交互（ABAB）に計測し、両系統へ同じウォームアップ・ラウンド数・推定量（[`robust_estimate`]＝
//! 最小値）を適用する。判定閾値（[`SCALING_SLACK`]・[`RATIO_THRESHOLD_DENOM`]）は弱体化していない。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use engine::batch_limits::BatchLimits;
use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::embedding::{EmbedError, Embedder, HashingEmbedder};
use engine::incremental::{IncrementalConfig, IndexTiming};
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::exec::Cell;
use engine::storage::{Storage, Visibility};

#[path = "../src/test_util/temp_db.rs"]
mod temp_db;
use temp_db::{unique_db_path, CleanupGuard};

// 計測系テスト（時間・カウントいずれも既存コーパス規模に応じて重くなる処理を含む）
// が並列に走って互いのタイミングを乱さないようにする（フレーク対策。coding-rust.md
// のフレーク対策方針に沿い、判定自体は比率・回数ベースだが、計測対象は実プロセスの
// CPU 時間である以上、並走する他テストの負荷から隔離する）。
//
// 直列化機構（プロセス内 Mutex ＋クロスプロセスファイルロック）は
// `crates/engine/src/test_util/timing_lock.rs` にあり、`tests/incremental_write_perf.rs`
// 等の計測系テストファイルが同じロックファイルパスを共有することで、
// バイナリをまたいだ直列化を成立させる
// （同モジュールのドキュメンテーションコメント参照。本ファイルも他の計測系テスト
// ファイルと同じく `#[path]` で取り込む）。
#[path = "../src/test_util/timing_lock.rs"]
mod timing_lock;
use timing_lock::acquire_timing_lock;

const DIM: u32 = 128;

/// 生成チャンク数を小さく固定するための `IncrementalConfig`（1 チャンク = 2 行。
/// `tests/incremental_index.rs` の `small_chunk_config` と同じ流儀）。
fn small_chunk_config() -> IncrementalConfig {
    IncrementalConfig {
        chunking: engine::chunking::ChunkingConfig {
            lines_per_chunk: 2,
            max_markdown_section_chars: None,
        },
        ..IncrementalConfig::default()
    }
}

fn documents_schema() -> TableSchema {
    TableSchema::new(
        "documents",
        vec![
            ColumnDef::new("embedding", ColumnType::Vector(DIM), false),
            ColumnDef::new("path", ColumnType::Text, false),
            ColumnDef::new("body", ColumnType::Text, false),
            ColumnDef::new("lang", ColumnType::Text, true),
        ],
    )
}

/// 埋め込み呼び出し回数・入力テキスト総数を数える `Embedder` ラッパー（柱 1: カウント
/// 判定用。Issue #281）。`HashingEmbedder` へ委譲しつつ、呼び出し側から見える副作用
/// （原子カウンタの増加）だけを追加する。`incremental.rs::embed_and_write_phase` は
/// ファイル 1 件につき `embed_batch` を 1 回、そのファイルの全チャンク本文をまとめて
/// 呼ぶ契約のため、単一ファイル挿入で `calls == 1` かつ `texts` が
/// [`expected_chunks_for_new_file`] の期待値と一致することを、実行時間に依存せず
/// 固定できる（再埋め込み型の O(N) 退行——本番では外部
/// 埋め込みサービス呼び出し回数の増加として現れる——を、決定的な `HashingEmbedder`
/// では時間に現れない場合でも検出できる唯一の手段）。
struct CountingEmbedder {
    inner: HashingEmbedder,
    calls: Arc<AtomicUsize>,
    texts: Arc<AtomicUsize>,
}

impl CountingEmbedder {
    /// `dim` 次元の `HashingEmbedder` をラップした `CountingEmbedder` と、呼び出し元が
    /// 観測に使う共有カウンタ（呼び出し回数・入力テキスト総数）を返す。
    fn new(dim: u32) -> (Self, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let texts = Arc::new(AtomicUsize::new(0));
        let embedder = Self {
            inner: HashingEmbedder::new(dim).expect("valid dim"),
            calls: Arc::clone(&calls),
            texts: Arc::clone(&texts),
        };
        (embedder, calls, texts)
    }
}

impl Embedder for CountingEmbedder {
    fn dim(&self) -> u32 {
        self.inner.dim()
    }

    fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, EmbedError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.texts.fetch_add(texts.len(), Ordering::SeqCst);
        self.inner.embed_batch(texts)
    }
}

/// 新規 DB ファイルへ `documents` テーブルを作成し、`EngineCore` を構築する
/// （ベースライン構築・全体再構築側の各ラウンドで使う。テーブルが未作成の状態から
/// 開始する）。
fn new_core_with_documents_table(path: &Path) -> EngineCore {
    let storage = Storage::open(path).expect("open storage");
    storage
        .create_table(&documents_schema())
        .expect("create table");
    EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_embedder(Box::new(HashingEmbedder::new(DIM).expect("valid dim")))
        .with_incremental_config(small_chunk_config())
}

/// 既存 DB ファイル（`documents` テーブル作成済み・複製直後）を開いて `EngineCore` を
/// 構築する（増分側の各ラウンドで、ベースライン DB を複製したファイルに対して使う。
/// `Storage::open` の時間・テーブル作成の時間はいずれの側の計測対象にも含めない）。
fn open_core_on_existing_table(path: &Path) -> EngineCore {
    let storage = Storage::open(path).expect("open storage on copied db");
    EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_embedder(Box::new(HashingEmbedder::new(DIM).expect("valid dim")))
        .with_incremental_config(small_chunk_config())
}

/// [`open_core_on_existing_table`] の計数版（柱 1: カウント判定用）。埋め込みを
/// [`CountingEmbedder`] 経由にし、呼び出し元が読み取る共有カウンタを返す。
fn open_core_on_existing_table_with_counting(
    path: &Path,
) -> (EngineCore, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let storage = Storage::open(path).expect("open storage on copied db");
    let (embedder, calls, texts) = CountingEmbedder::new(DIM);
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_embedder(Box::new(embedder))
        .with_incremental_config(small_chunk_config());
    (core, calls, texts)
}

fn sql_escape(s: &str) -> String {
    s.replace('\'', "''")
}

fn insert_file_sql(table: &str, path: &str, body: &str, op_id: &str) -> String {
    format!(
        "INSERT INTO {table} (path, body) VALUES ('{}', '{}') USING OPERATION_ID '{op_id}'",
        sql_escape(path),
        sql_escape(body)
    )
}

fn vector_literal(v: &[f32]) -> String {
    let parts: Vec<String> = v.iter().map(|x| x.to_string()).collect();
    format!("'[{}]'", parts.join(","))
}

fn body_text_cells(result: &engine::sql::exec::QueryResult) -> Vec<String> {
    result
        .rows
        .iter()
        .map(|r| match r.cells.first() {
            Some(Cell::Text(s)) => s.clone(),
            other => panic!("expected Cell::Text, got {other:?}"),
        })
        .collect()
}

/// 計測値の代表値として最小値を返す（`values` は非空であること、呼び出し側で保証する）。
/// 負荷ノイズ（CPU 競合・fsync 遅延）は加算的で、試行の過半が汚染されると中央値も崩れる。
/// 最小値は「本来のコスト」の推定量であり、O(N) の退行は最小値も押し上げるため検出力は
/// 落ちない（判定閾値は不変。正例・負例の双方に同じ推定量を適用する）。
fn robust_estimate(values: Vec<Duration>) -> Duration {
    values.into_iter().min().unwrap_or(Duration::ZERO)
}

/// `IndexTiming` の各段階（チャンク化・埋め込み・書き込み）の合計を返す
/// （オーバーフローを未定義動作にしないよう checked 加算する。coding-rust.md 参照）。
fn timing_total(timing: IndexTiming) -> Duration {
    timing
        .chunking
        .checked_add(timing.embedding)
        .and_then(|d| d.checked_add(timing.write))
        .expect("timing sum must not overflow")
}

/// ベースラインコーパスの規模（既存ファイル数。全体再構築比判定〔柱 3〕で使う）。
/// ノイズに対するマージンと CI での実行時間のバランスを取ったテスト固有のパラメータ
/// （spec 所定の値ではない）。
const BASELINE_FILES: usize = 64;

/// スケーリング判定（柱 2）・カウント判定（柱 1）で使う小規模コーパスの既存ファイル数。
const CORPUS_FILES_SMALL: usize = 8;

/// スケーリング判定（柱 2）・カウント判定（柱 1）で使う大規模コーパスの既存ファイル数
/// （`CORPUS_FILES_SMALL` の 32 倍。軽量な置換キー線形走査〔モジュールドキュメント
/// 参照〕の傾きに対して十分な倍率で「再処理型」退行との差を判別する）。
const CORPUS_FILES_LARGE: usize = 256;

/// スケーリング判定（柱 2）の許容倍率。既存コーパス規模が `CORPUS_FILES_SMALL` から
/// `CORPUS_FILES_LARGE`（32 倍）へ増えても、単一ファイル挿入の所要時間はこの倍率を
/// 超えて増加しないことを固定する。軽量な置換キー線形走査（別 Issue の対象。
/// モジュールドキュメント参照）の傾き込みで debug/release 双方に余裕を持って通り、
/// 再処理型退行（規模比 ≒ 32 倍に比例した傾き）は確実に超過する中間値として、
/// 本テスト固有のパラメータで校正した（校正結果の実測値は private spec の数値基準と
/// 誤認されないようソースへは記さない。spec-confidentiality.md 準拠）。
const SCALING_SLACK: u32 = 8;

/// 1 ファイルあたりの行数（`lines_per_chunk=2` と合わせて 1 ファイル = 2 チャンク）。
const LINES_PER_FILE: usize = 4;

/// ノイズ対策として、増分・全体再構築それぞれを複数回計測する回数（5 回で安定性を確保する）。
const MEASUREMENT_ROUNDS: usize = 5;

/// 判定閾値の分母（増分側は全体再構築側の `1 / RATIO_THRESHOLD_DENOM` 以下の時間で
/// 完了すること）。本テスト固有の回帰検知パラメータであり、`tests/incremental_write_perf.rs`
/// （TASK-143・PERSIST-2）と数値・判定式の形が一致するのは実装が同じ書き込み経路を
/// 共有するためである。
const RATIO_THRESHOLD_DENOM: u32 = 10;

fn generic_body(index: usize) -> String {
    (0..LINES_PER_FILE)
        .map(|line| format!("line {line} of file {index}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// 「増分 1 ファイルの処理時間」対「全体再構築の総処理時間」の比較判定（柱 3）。
/// `tests/incremental_write_perf.rs`（PERSIST-2）と同じ形（`Duration` 同士の乗算で
/// 比較し、浮動小数の除算誤差を判定から排除する）。
fn within_ratio_threshold(t_inc: Duration, t_full: Duration) -> bool {
    t_inc.saturating_mul(RATIO_THRESHOLD_DENOM) <= t_full
}

/// 「小規模コーパス／大規模コーパスでの単一ファイル挿入時間」の比較判定（柱 2）。
fn within_scaling_slack(t_small: Duration, t_large: Duration) -> bool {
    t_large <= t_small.saturating_mul(SCALING_SLACK)
}

/// 新規ファイル 1 件分の期待チャンク数を、挿入結果（`chunks_written`）を経由せず
/// テスト側の入力パラメータ（[`LINES_PER_FILE`] と `small_chunk_config()` の
/// `lines_per_chunk`）から独立に算出する（柱 1: [`work_is_single_file`] の比較対象）。
/// 既存コーパス全体を 1 回の `embed_batch` 呼び出しに
/// 束ねて全チャンクを書き戻す退行では、`calls == 1` は成立しつつ `chunks_written` も
/// その 1 回の呼び出しが書いた全行数（＝送った全テキスト数）を報告してしまうため、
/// 挿入結果自身の `chunks_written` と `texts` を比較する判定では `calls == 1 &&
/// texts == chunks_written` が両方成立し得て検出をすり抜ける。ここでの期待値は
/// 挿入結果を一切参照しないテスト定数由来の値なので、この退行では
/// `texts`（全コーパス分）と一致しなくなる。
fn expected_chunks_for_new_file() -> usize {
    let lines_per_chunk = small_chunk_config().chunking.lines_per_chunk;
    LINES_PER_FILE.div_ceil(lines_per_chunk)
}

/// 「単一ファイル挿入 1 回分の埋め込み呼び出し」の判定（柱 1。時間非依存）。
/// `calls == 1`（`embed_batch` の呼び出し回数）かつ `texts == expected_chunks`
/// （入力テキスト総数が、[`expected_chunks_for_new_file`] が返す、挿入結果を経由しない
/// 独立算出の期待チャンク数と一致する）ことを要求する。
fn work_is_single_file(calls: usize, texts: usize, expected_chunks: usize) -> bool {
    calls == 1 && texts == expected_chunks
}

/// `label` で名前空間化した既存ファイル数 `n_files` のベースラインコーパスを構築する
/// （柱 1〜3 共通のベースライン構築ヘルパー。Issue #281 で各判定が独立した規模の
/// コーパスを必要とするため一般化した）。`label` は同一テスト内の複数ベースライン
/// （小規模／大規模等）が同じ論理パス（`corpus/{label}-NNNN.txt`）を使っても DB ファイル
/// 自体が別なので衝突しない。返り値のパスは `CleanupGuard` が生存する間だけ有効。
fn build_baseline(label: &str, n_files: usize) -> (PathBuf, CleanupGuard) {
    let baseline_path = unique_db_path(&format!("recall-baseline-{label}"));
    let guard = CleanupGuard(baseline_path.clone());
    let core = new_core_with_documents_table(&baseline_path);
    let write_ctx = PolicyContext::new("tenant-a").expect("valid tenant");
    for i in 0..n_files {
        let sql = insert_file_sql(
            "documents",
            &format!("corpus/{label}-{i:04}.txt"),
            &generic_body(i),
            &format!("op-{label}-{i:04}"),
        );
        core.execute_insert_sql(&write_ctx, &sql)
            .expect("baseline file insert should succeed");
    }
    (baseline_path, guard)
}

/// 既存ファイル数 `n_files` のコーパス（`baseline_path`）に対する増分挿入計測の
/// ウォームアップ（ファイルシステムキャッシュ等の初回コストの除外。柱 2・柱 3 共通）。
/// 複製先で行い、`baseline_path` 自体は変更しない。`round_label` は一時ファイル名・
/// `operation_id` の名前空間化にのみ使う。
fn warm_up_single_file_insert(baseline_path: &Path, n_files: usize, round_label: &str) {
    let warmup_path = unique_db_path(&format!("recall-{round_label}-warmup"));
    let _warmup_cleanup = CleanupGuard(warmup_path.clone());
    std::fs::copy(baseline_path, &warmup_path).expect("copy baseline for warmup");
    let core = open_core_on_existing_table(&warmup_path);
    let write_ctx = PolicyContext::new("tenant-a").expect("valid tenant");
    let sql = insert_file_sql(
        "documents",
        &format!("corpus/{round_label}-warmup-new.txt"),
        &generic_body(n_files),
        &format!("op-{round_label}-warmup-new"),
    );
    core.execute_insert_sql(&write_ctx, &sql)
        .expect("warmup incremental insert should succeed");
}

/// 既存ファイル数 `n_files` のコーパス（`baseline_path`）に対し、1 ファイルを増分
/// 挿入する所要時間を 1 ラウンド分計測する（柱 2・柱 3 共通）。
///
/// 素のベースライン DB（既存ファイル数固定）を新規ファイルへ複製してから計測することで、
/// 計測時点の既存コーパス規模を毎ラウンド揃える（前のラウンドの増分挿入で規模が変わらない
/// ようにする）。呼び出し側は比較対象側とラウンドごとに交互（ABAB）に呼び、負荷変動が
/// 片側だけに乗らないようにする。
fn measure_single_file_insert_round(
    baseline_path: &Path,
    n_files: usize,
    round: usize,
    round_label: &str,
) -> Duration {
    let round_path = unique_db_path(&format!("recall-{round_label}-round-{round}"));
    let _round_cleanup = CleanupGuard(round_path.clone());
    std::fs::copy(baseline_path, &round_path).expect("copy pristine baseline for round");
    let core = open_core_on_existing_table(&round_path);
    let write_ctx = PolicyContext::new("tenant-a").expect("valid tenant");
    let sql = insert_file_sql(
        "documents",
        &format!("corpus/{round_label}-incremental-round-{round}.txt"),
        &generic_body(n_files + round),
        &format!("op-{round_label}-incremental-round-{round}"),
    );
    let outcome = core
        .execute_insert_sql(&write_ctx, &sql)
        .expect("incremental file insert (measured) should succeed");
    let incremental = outcome
        .incremental
        .expect("file-form insert sets incremental");
    timing_total(incremental.timing)
}

/// `BASELINE_FILES + 1` 件を空 DB から 1 バッチとして
/// `EngineCore::execute_insert_sql_batch`（TASK-122・INDEX-4 の一括投入 API）で構築する
/// 「全体再構築」の総所要時間を 1 ラウンド分計測する（柱 3。呼び出し側が増分挿入側と
/// 交互に呼ぶ）。
///
/// 増分経路（`execute_insert_sql`）そのものを逐次呼ぶと、増分経路自体の退行が `t_inc`・`t_full`
/// 双方に乗って判定をすり抜けるため一括投入 API を使う。ただし **`index_file_batch` はバッチ内の
/// 各ファイルに `index_file` と同じ `embed_and_write_phase` を順に呼ぶ（`src/incremental.rs` 参照）
/// ため、経路共通の再処理型退行は `t_full` 自身も同様に受けて判別できない（モジュールドキュメントの
/// 柱 3「限界」節）**。本関数が検出できるのは `index_file` にのみ存在する単一ファイル経路固有の
/// 退行に限られ、経路共通の退行は `t_full` に依存しない柱 1・2 が担う。
fn measure_full_rebuild_batch_round(round: usize) -> Duration {
    let full_path = unique_db_path(&format!("recall-full-rebuild-batch-{round}"));
    let _full_cleanup = CleanupGuard(full_path.clone());
    let storage = Storage::open(&full_path).expect("open storage");
    storage
        .create_table(&documents_schema())
        .expect("create table");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_embedder(Box::new(HashingEmbedder::new(DIM).expect("valid dim")))
        .with_incremental_config(small_chunk_config())
        .with_batch_limits(BatchLimits {
            max_files_per_batch: BASELINE_FILES + 1,
            ..BatchLimits::default()
        });
    let write_ctx = PolicyContext::new("tenant-a").expect("valid tenant");
    let sqls: Vec<String> = (0..=BASELINE_FILES)
        .map(|i| {
            insert_file_sql(
                "documents",
                &format!("corpus/full-batch-{round}-{i:04}.txt"),
                &generic_body(i),
                &format!("op-full-batch-{round}-{i:04}"),
            )
        })
        .collect();
    let sql_refs: Vec<&str> = sqls.iter().map(String::as_str).collect();
    let outcomes = core
        .execute_insert_sql_batch(&write_ctx, &sql_refs)
        .expect("full rebuild batch insert should succeed");

    let mut total = Duration::ZERO;
    for outcome in outcomes {
        let incremental = outcome
            .incremental
            .expect("file-form insert sets incremental");
        total = total
            .checked_add(timing_total(incremental.timing))
            .expect("full rebuild duration sum must not overflow");
    }
    total
}

/// `index_file_batch`（`execute_insert_sql_batch` が呼ぶ一括投入経路本体）自身に対する、
/// 時間非依存・直接観測の処理量判定（柱 4）。
///
/// `IndexOutcome.chunks_written`／`rows_replaced` は `index_file_batch` の自己申告値で、
/// これだけを合算する判定は「outcome には正しい件数を計上しつつ内部で余分に再処理する」退行に
/// 対して vacuous pass しうる。そこで柱 1（[`CountingEmbedder`]）と同じ計装をバッチ経路に挿し、
/// 自己申告を経由せず `embed_batch` の呼び出し回数・入力テキスト総数を直接数える。
/// `embed_and_write_phase` の契約（ファイル 1 件につき自身のチャンクだけで `embed_batch` を
/// 1 回）が守られていれば、`n_files + 1` 件のバッチで `calls == n_files + 1` かつ
/// `texts == (n_files + 1) * expected_chunks_for_new_file()` となる。
///
/// **限界**: 検出できるのは再埋め込み量の増加のみ。埋め込み回数が正常のまま既存ベクトルを
/// 使い回して再書き込みする・`tenant::replace_typed_rows_by_text_key` を余分に反復する退行は、
/// `calls`／`texts`／`total_chunks_written`／`total_rows_replaced`（自己申告値の合算）のいずれにも
/// 現れない（モジュールドキュメント「検出対象外」参照。`Storage` への独立計装は別 Issue）。
fn full_rebuild_batch_embedding_quantity_with_counting(
    n_files: usize,
) -> (usize, usize, usize, usize) {
    let full_path = unique_db_path("recall-full-rebuild-batch-quantity-counting");
    let _full_cleanup = CleanupGuard(full_path.clone());
    let storage = Storage::open(&full_path).expect("open storage");
    storage
        .create_table(&documents_schema())
        .expect("create table");
    let (embedder, calls, texts) = CountingEmbedder::new(DIM);
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_embedder(Box::new(embedder))
        .with_incremental_config(small_chunk_config())
        .with_batch_limits(BatchLimits {
            max_files_per_batch: n_files + 1,
            ..BatchLimits::default()
        });
    let write_ctx = PolicyContext::new("tenant-a").expect("valid tenant");
    let sqls: Vec<String> = (0..=n_files)
        .map(|i| {
            insert_file_sql(
                "documents",
                &format!("corpus/full-batch-quantity-counting-{i:04}.txt"),
                &generic_body(i),
                &format!("op-full-batch-quantity-counting-{i:04}"),
            )
        })
        .collect();
    let sql_refs: Vec<&str> = sqls.iter().map(String::as_str).collect();
    let outcomes = core
        .execute_insert_sql_batch(&write_ctx, &sql_refs)
        .expect("full rebuild batch insert should succeed");

    let mut total_chunks_written: usize = 0;
    let mut total_rows_replaced: usize = 0;
    for outcome in outcomes {
        let incremental = outcome
            .incremental
            .expect("file-form insert sets incremental");
        total_chunks_written = total_chunks_written
            .checked_add(incremental.chunks_written)
            .expect("total chunks_written must not overflow");
        total_rows_replaced = total_rows_replaced
            .checked_add(incremental.rows_replaced)
            .expect("total rows_replaced must not overflow");
    }

    (
        calls.load(Ordering::SeqCst),
        texts.load(Ordering::SeqCst),
        total_chunks_written,
        total_rows_replaced,
    )
}

/// [`full_rebuild_batch_embedding_quantity_with_counting`] の負例用実測モデル（柱 4 の
/// vacuous pass 防止）。「バッチ呼び出し `i` 回目が、それまでに積んだ `0..=i` 件分のファイルを
/// 毎回まとめて再埋め込みする」再処理型退行を、`execute_insert_sql_batch` を `0..=n_files` 回、
/// 呼び出しごとに「これまでの全ファイル」を含めて呼ぶことでモデル化し（柱 1 の負例
/// [`measure_simulated_full_reprocess_counts`] の一括投入経路版）、呼び出し列全体の
/// `embed_batch` 呼び出し回数・入力テキスト総数を返す。同一パスへの再投入は置換になるため、
/// コーパスの総行数は各呼び出し後も `i + 1` 件のままである。
fn measure_simulated_batch_full_reprocess_counts(n_files: usize, label: &str) -> (usize, usize) {
    let full_path = unique_db_path(&format!("recall-{label}-batch-reprocess-counts"));
    let _full_cleanup = CleanupGuard(full_path.clone());
    let storage = Storage::open(&full_path).expect("open storage");
    storage
        .create_table(&documents_schema())
        .expect("create table");
    let (embedder, calls, texts) = CountingEmbedder::new(DIM);
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_embedder(Box::new(embedder))
        .with_incremental_config(small_chunk_config())
        .with_batch_limits(BatchLimits {
            max_files_per_batch: n_files + 1,
            ..BatchLimits::default()
        });
    let write_ctx = PolicyContext::new("tenant-a").expect("valid tenant");

    for i in 0..=n_files {
        let sqls: Vec<String> = (0..=i)
            .map(|j| {
                insert_file_sql(
                    "documents",
                    &format!("corpus/{label}-{j:04}.txt"),
                    &generic_body(j),
                    &format!("op-{label}-batch-reprocess-{i:04}-{j:04}"),
                )
            })
            .collect();
        let sql_refs: Vec<&str> = sqls.iter().map(String::as_str).collect();
        core.execute_insert_sql_batch(&write_ctx, &sql_refs)
            .expect("simulated batch reprocess insert should succeed");
    }

    (calls.load(Ordering::SeqCst), texts.load(Ordering::SeqCst))
}

/// 負例（vacuous pass 防止）: 「既存 `n_files` 件全件の同一パス
/// 再投入 ＋ 新規 1 件」を、再処理型 O(N) 退行が実際に行う仕事量の実測モデルとして
/// 扱い、全区間（チャンク化・埋め込み・書き込み）の `IndexTiming` 合計を返す。
///
/// 単一ファイル経路（`execute_insert_sql`）を `n_files + 1` 回呼ぶ点は、逐次投入による
/// 全体再構築と同型だが、ここでは「既存コーパス規模に比例して
/// 増える 1 回の挿入」の代替モデルとして意図的に使う（[`within_ratio_threshold`]・
/// [`within_scaling_slack`] という柱 2・3 の判定述語へ正例と同じ形で通し、`false` が
/// 返ることを確認する）。`label` は `baseline_path` を構築した [`build_baseline`] と
/// 同じものを渡し、既存ファイルのパスが一致する（＝再投入が新規挿入ではなく置換に
/// なる）ようにする。
fn measure_simulated_full_reprocess(
    baseline_path: &Path,
    n_files: usize,
    label: &str,
    round: usize,
) -> Duration {
    let round_path = unique_db_path(&format!("recall-{label}-reprocess-{round}"));
    let _round_cleanup = CleanupGuard(round_path.clone());
    std::fs::copy(baseline_path, &round_path).expect("copy baseline for simulated reprocess");
    let core = open_core_on_existing_table(&round_path);
    let write_ctx = PolicyContext::new("tenant-a").expect("valid tenant");

    let mut total = Duration::ZERO;
    for i in 0..n_files {
        let sql = insert_file_sql(
            "documents",
            &format!("corpus/{label}-{i:04}.txt"),
            &generic_body(i),
            &format!("op-{label}-reprocess-{round}-{i:04}"),
        );
        let outcome = core
            .execute_insert_sql(&write_ctx, &sql)
            .expect("simulated reprocess re-insert should succeed");
        let incremental = outcome
            .incremental
            .expect("file-form insert sets incremental");
        total = total
            .checked_add(timing_total(incremental.timing))
            .expect("simulated reprocess duration sum must not overflow");
    }

    let new_file_sql = insert_file_sql(
        "documents",
        &format!("corpus/{label}-reprocess-new-file.txt"),
        &generic_body(n_files),
        &format!("op-{label}-reprocess-new-{round}"),
    );
    let outcome = core
        .execute_insert_sql(&write_ctx, &new_file_sql)
        .expect("simulated reprocess new-file insert should succeed");
    let incremental = outcome
        .incremental
        .expect("file-form insert sets incremental");
    total = total
        .checked_add(timing_total(incremental.timing))
        .expect("simulated reprocess duration sum must not overflow");

    total
}

/// [`measure_simulated_full_reprocess`] の計数版（柱 1 の負例用）。「既存 `n_files` 件
/// 全件の同一パス再投入 ＋ 新規 1 件」全体を通した `embed_batch` 呼び出し回数・入力
/// テキスト総数と、最後に挿入した新規ファイルの `chunks_written` を返す。
/// [`work_is_single_file`] に通すと `calls != 1` により確実に `false` を返す
/// （柱 1 の検出力を固定する）。
fn measure_simulated_full_reprocess_counts(
    baseline_path: &Path,
    n_files: usize,
    label: &str,
) -> (usize, usize, usize) {
    let round_path = unique_db_path(&format!("recall-{label}-reprocess-counts"));
    let _round_cleanup = CleanupGuard(round_path.clone());
    std::fs::copy(baseline_path, &round_path)
        .expect("copy baseline for simulated reprocess counts");
    let (core, calls, texts) = open_core_on_existing_table_with_counting(&round_path);
    let write_ctx = PolicyContext::new("tenant-a").expect("valid tenant");

    for i in 0..n_files {
        let sql = insert_file_sql(
            "documents",
            &format!("corpus/{label}-{i:04}.txt"),
            &generic_body(i),
            &format!("op-{label}-reprocess-counts-{i:04}"),
        );
        core.execute_insert_sql(&write_ctx, &sql)
            .expect("simulated reprocess re-insert should succeed");
    }

    let new_file_sql = insert_file_sql(
        "documents",
        &format!("corpus/{label}-reprocess-counts-new-file.txt"),
        &generic_body(n_files),
        &format!("op-{label}-reprocess-counts-new"),
    );
    let outcome = core
        .execute_insert_sql(&write_ctx, &new_file_sql)
        .expect("simulated reprocess new-file insert should succeed");
    let incremental = outcome
        .incremental
        .expect("file-form insert sets incremental");

    (
        calls.load(Ordering::SeqCst),
        texts.load(Ordering::SeqCst),
        incremental.chunks_written,
    )
}

// --- INDEX-1 関連: 増分性能の本テスト固有の回帰基準（既存コーパスへの 1 ファイル
// 追加 vs 全体再構築） ---------------------------------------------------------
//
// 対象時間はサーバー内部処理（チャンク化・埋め込み・行バッファ構築・redb 書き込み。
// `IndexTiming.write` のドキュメンテーションコメント参照）のみで、wire プロトコル
// 転送時間は含めない（`InsertOutcome.incremental.timing` を直接使うため SQL 解析・
// 束縛の時間もほぼ含まれない）。
//
// 判定は「増分 1 ファイルの処理時間」対「全体再構築（`BASELINE_FILES + 1` 件の
// 一括投入バッチ）の総処理時間」の比を、`tests/incremental_write_perf.rs`
// （PERSIST-2）と同じ形（`within_ratio_threshold`）で判定する（モジュールドキュメント・
// `RATIO_THRESHOLD_DENOM` のドキュメンテーションコメント参照）。柱 3 単独で経路共通
// 退行を検出する設計ではない（柱 1・2 が担う。モジュールドキュメント参照）。
#[test]
fn index1_incremental_indexing_completes_within_ratio_threshold_of_full_rebuild() {
    let _timing_guard = acquire_timing_lock();

    let (baseline_path, _baseline_cleanup) = build_baseline("incremental", BASELINE_FILES);
    warm_up_single_file_insert(&baseline_path, BASELINE_FILES, "incremental");
    let mut inc_durations = Vec::with_capacity(MEASUREMENT_ROUNDS);
    let mut full_durations = Vec::with_capacity(MEASUREMENT_ROUNDS);
    for round in 0..MEASUREMENT_ROUNDS {
        inc_durations.push(measure_single_file_insert_round(
            &baseline_path,
            BASELINE_FILES,
            round,
            "incremental",
        ));
        full_durations.push(measure_full_rebuild_batch_round(round));
    }
    let t_inc = robust_estimate(inc_durations);
    let t_full = robust_estimate(full_durations);

    let ratio = t_inc.as_secs_f64() / t_full.as_secs_f64().max(f64::EPSILON);

    // プログラム出力文字列は英語規約（CI ログから経年変化を追跡できるようにする）。
    println!(
        "index1 incremental indexing perf: t_inc={t_inc:?} t_full={t_full:?} \
         (baseline_files={BASELINE_FILES}) ratio={ratio:.4}"
    );

    assert!(
        within_ratio_threshold(t_inc, t_full),
        "incremental single-file insert ({t_inc:?}) must complete within \
         1/{RATIO_THRESHOLD_DENOM} of full rebuild ({t_full:?}) of baseline_files={BASELINE_FILES}; \
         ratio={ratio:.4}"
    );
}

// --- INDEX-1 柱 4: 一括投入経路（`index_file_batch`）自身の再埋め込み量判定
// （決定的・時間非依存。柱 3 の `t_full` 計測に使う一括投入経路を独立に検証する。
// 限界: 検出できるのは再埋め込みを伴う退行のみで、既存ベクトルの使い回しによる
// ストレージ書き込みのみの再処理型退行は検出対象外。モジュールドキュメントの
// 柱 4 節・「検出対象外」参照） ---------------------------------------------------

#[test]
fn index1_full_rebuild_batch_embedding_quantity_is_independent_of_reprocessing() {
    let _timing_guard = acquire_timing_lock();

    let (calls, texts, total_chunks_written, total_rows_replaced) =
        full_rebuild_batch_embedding_quantity_with_counting(BASELINE_FILES);

    let expected_chunks_per_file = expected_chunks_for_new_file();
    let expected_calls = BASELINE_FILES + 1;
    let expected_total = expected_calls * expected_chunks_per_file;

    println!(
        "index1 full-rebuild-batch write-quantity judgement: \
         calls={calls} texts={texts} total_chunks_written={total_chunks_written} \
         total_rows_replaced={total_rows_replaced} expected_calls={expected_calls} \
         expected_total={expected_total} (baseline_files={BASELINE_FILES})"
    );

    // 主判定（直接観測）:
    // `execute_insert_sql_batch` の応答フィールドを経由せず、`Embedder::embed_batch`
    // の実際の呼び出し回数・入力テキスト総数そのものを検査する。
    // `index_file_batch` が既存コーパス規模に比例して重くなる再処理型退行を起こせば、
    // 呼び出し回数がファイル数を上回るか、入力テキスト総数が期待値を上回るため、
    // 自己申告の `IndexOutcome` フィールドが（誤って）退行の影響を受けなかった
    // 場合でも本判定は確実に失敗する。
    assert_eq!(
        calls,
        expected_calls,
        "full-rebuild batch (execute_insert_sql_batch, {} files) must call \
         Embedder::embed_batch exactly once per file regardless of accumulated corpus size \
         within the batch (embed_and_write_phase contract); a reprocessing-type O(N) \
         regression in index_file_batch that re-embeds already-processed files would \
         inflate this call count",
        BASELINE_FILES + 1
    );
    assert_eq!(
        texts,
        expected_total,
        "full-rebuild batch (execute_insert_sql_batch, {} files) must feed \
         Embedder::embed_batch exactly {expected_chunks_per_file} chunks of text per file \
         regardless of accumulated corpus size within the batch; a reprocessing-type O(N) \
         regression in index_file_batch would inflate this total independently of what \
         IndexOutcome self-reports",
        BASELINE_FILES + 1
    );

    // 従属判定（冗長な整合性チェック）: 応答フィールド（`chunks_written`／`rows_replaced`）が
    // 直接観測値（`texts`）と食い違わないことを固定する。検出力は上記 `calls`／`texts` の
    // 直接観測判定が担う。2 値とも `execute_insert_sql_batch` 自身の自己申告値の合算で
    // `Storage` 書き込みの独立計装ではないため、「ストレージ書き込みのみの再処理型」退行には
    // 検出力を持たない（full_rebuild_batch_embedding_quantity_with_counting doc・
    // モジュールドキュメント「検出対象外」参照）。
    assert_eq!(
        total_chunks_written, texts,
        "IndexOutcome.chunks_written summed across the batch must match the directly \
         observed embed_batch input text count (texts={texts}); a mismatch would mean \
         chunks_written under- or over-reports the actual embedding work"
    );
    assert_eq!(
        total_rows_replaced, total_chunks_written,
        "rows actually written via tenant::replace_typed_rows_by_text_key must match the \
         chunk count produced for each file (redundant consistency check; see \
         full_rebuild_batch_embedding_quantity_with_counting doc for why this alone does not \
         add detection power beyond the calls/texts direct-observation judgement)"
    );
}

// --- INDEX-1 柱 1: カウント判定（決定的・時間非依存・最優先） -------------------

#[test]
fn index1_single_file_insert_work_is_independent_of_corpus_size() {
    let _timing_guard = acquire_timing_lock();

    for &n_files in &[CORPUS_FILES_SMALL, CORPUS_FILES_LARGE] {
        let label = format!("count-{n_files}");
        let (baseline_path, _baseline_cleanup) = build_baseline(&label, n_files);

        let round_path = unique_db_path(&format!("recall-{label}-work"));
        let _round_cleanup = CleanupGuard(round_path.clone());
        std::fs::copy(&baseline_path, &round_path).expect("copy baseline for count judgement");
        let (core, calls, texts) = open_core_on_existing_table_with_counting(&round_path);
        let write_ctx = PolicyContext::new("tenant-a").expect("valid tenant");
        let read_ctx =
            PolicyContext::with_visibilities("tenant-a", [Visibility::Public, Visibility::Private])
                .expect("valid tenant");

        let sql = insert_file_sql(
            "documents",
            &format!("corpus/{label}-work-new.txt"),
            &generic_body(n_files),
            &format!("op-{label}-work-new"),
        );
        let outcome = core
            .execute_insert_sql(&write_ctx, &sql)
            .expect("single-file insert should succeed");
        let incremental = outcome
            .incremental
            .expect("file-form insert sets incremental");
        let observed_calls = calls.load(Ordering::SeqCst);
        let observed_texts = texts.load(Ordering::SeqCst);

        let expected_chunks = expected_chunks_for_new_file();
        println!(
            "index1 count judgement: n_files={n_files} calls={observed_calls} \
             texts={observed_texts} expected_chunks={expected_chunks} chunks_written={}",
            incremental.chunks_written
        );

        assert!(
            work_is_single_file(observed_calls, observed_texts, expected_chunks),
            "single-file insert work must not scale with corpus size (n_files={n_files}): \
             calls={observed_calls} texts={observed_texts} expected_chunks={expected_chunks} \
             chunks_written={}",
            incremental.chunks_written
        );

        // 埋め込み呼び出し回数・テキスト数だけでなく、実際に書き込まれた行数
        // （既存コーパス 2 * n_files 行 + 新規ファイル 2 行）でも独立性を裏付ける。
        let count_result = core
            .execute_sql(&read_ctx, "SELECT COUNT(*) FROM documents")
            .expect("count query should succeed");
        let total_rows = match count_result.rows.first().and_then(|r| r.cells.first()) {
            Some(Cell::Integer(v)) => *v,
            other => panic!("expected Cell::Integer, got {other:?}"),
        };
        let expected_rows = 2 * (n_files as u64 + 1);
        assert_eq!(
            total_rows, expected_rows,
            "documents row count after single-file insert must equal 2 * (n_files + 1) \
             for n_files={n_files}"
        );
    }
}

// --- INDEX-1 柱 2: スケーリング判定（比率ベース） -------------------------------

#[test]
fn index1_single_file_insert_time_does_not_scale_with_corpus_size() {
    let _timing_guard = acquire_timing_lock();

    let (small_baseline, _small_cleanup) = build_baseline("scale-small", CORPUS_FILES_SMALL);
    let (large_baseline, _large_cleanup) = build_baseline("scale-large", CORPUS_FILES_LARGE);

    warm_up_single_file_insert(&small_baseline, CORPUS_FILES_SMALL, "scale-small");
    warm_up_single_file_insert(&large_baseline, CORPUS_FILES_LARGE, "scale-large");
    let mut small_durations = Vec::with_capacity(MEASUREMENT_ROUNDS);
    let mut large_durations = Vec::with_capacity(MEASUREMENT_ROUNDS);
    for round in 0..MEASUREMENT_ROUNDS {
        small_durations.push(measure_single_file_insert_round(
            &small_baseline,
            CORPUS_FILES_SMALL,
            round,
            "scale-small",
        ));
        large_durations.push(measure_single_file_insert_round(
            &large_baseline,
            CORPUS_FILES_LARGE,
            round,
            "scale-large",
        ));
    }
    let t_small = robust_estimate(small_durations);
    let t_large = robust_estimate(large_durations);

    let ratio = t_large.as_secs_f64() / t_small.as_secs_f64().max(f64::EPSILON);
    println!(
        "index1 scaling judgement: t_small={t_small:?} (n_files={CORPUS_FILES_SMALL}) \
         t_large={t_large:?} (n_files={CORPUS_FILES_LARGE}) ratio={ratio:.4} slack={SCALING_SLACK}"
    );

    assert!(
        within_scaling_slack(t_small, t_large),
        "single-file insert time must not scale with corpus size beyond the {SCALING_SLACK}x \
         slack: t_small={t_small:?} (n_files={CORPUS_FILES_SMALL}) t_large={t_large:?} \
         (n_files={CORPUS_FILES_LARGE}) ratio={ratio:.4}"
    );
}

// --- vacuous pass 防止: 正例と同じ判定述語を負例（再処理型退行の
// 実測モデル）に通し、確実に拒否（`false`）されることを固定する -------------------

#[test]
fn index1_judgements_reject_simulated_full_reprocess_regression() {
    let _timing_guard = acquire_timing_lock();

    // 柱 2（スケーリング判定）の負例: 小規模／大規模コーパスそれぞれで「再処理型」の
    // 実測モデルを計測すると、規模比（32 倍）に比例した傾きとなり
    // `within_scaling_slack` が `false` を返すこと。
    let (small_baseline, _small_cleanup) = build_baseline("reject-scale-small", CORPUS_FILES_SMALL);
    let (large_baseline, _large_cleanup) = build_baseline("reject-scale-large", CORPUS_FILES_LARGE);
    // 正例（柱 2）と同じ計測設計（ウォームアップ・ラウンドごとの交互計測・最小値推定）を
    // 適用する（単発・逐次計測だと、分母の小さな合計値に一過性の負荷が直撃して比が
    // 閾値を割る間欠失敗が起きる）。ウォームアップ用に使い捨て 1 ラウンド
    // （round = MEASUREMENT_ROUNDS）を計測前に回す。
    let _ = measure_simulated_full_reprocess(
        &small_baseline,
        CORPUS_FILES_SMALL,
        "reject-scale-small",
        MEASUREMENT_ROUNDS,
    );
    let _ = measure_simulated_full_reprocess(
        &large_baseline,
        CORPUS_FILES_LARGE,
        "reject-scale-large",
        MEASUREMENT_ROUNDS,
    );
    let mut regressed_small = Vec::with_capacity(MEASUREMENT_ROUNDS);
    let mut regressed_large = Vec::with_capacity(MEASUREMENT_ROUNDS);
    for round in 0..MEASUREMENT_ROUNDS {
        regressed_small.push(measure_simulated_full_reprocess(
            &small_baseline,
            CORPUS_FILES_SMALL,
            "reject-scale-small",
            round,
        ));
        regressed_large.push(measure_simulated_full_reprocess(
            &large_baseline,
            CORPUS_FILES_LARGE,
            "reject-scale-large",
            round,
        ));
    }
    let t_regressed_small = robust_estimate(regressed_small);
    let t_regressed_large = robust_estimate(regressed_large);
    let scale_ratio =
        t_regressed_large.as_secs_f64() / t_regressed_small.as_secs_f64().max(f64::EPSILON);
    println!(
        "index1 negative control (scaling): t_regressed_small={t_regressed_small:?} \
         (n_files={CORPUS_FILES_SMALL}) t_regressed_large={t_regressed_large:?} \
         (n_files={CORPUS_FILES_LARGE}) ratio={scale_ratio:.4} slack={SCALING_SLACK}"
    );
    assert!(
        !within_scaling_slack(t_regressed_small, t_regressed_large),
        "simulated full-reprocess regression must be rejected by the scaling judgement \
         (i.e. within_scaling_slack must return false): t_regressed_small={t_regressed_small:?} \
         t_regressed_large={t_regressed_large:?} ratio={scale_ratio:.4}"
    );

    // 柱 3（全体再構築比判定）の負例: `BASELINE_FILES` 規模での「再処理型」の実測
    // モデル 1 回分は、`t_full`（`BASELINE_FILES + 1` 件の一括再構築）と同程度の
    // 重さであり、`within_ratio_threshold` が `false` を返すこと。
    let (ratio_baseline, _ratio_cleanup) = build_baseline("reject-ratio", BASELINE_FILES);
    let _ = measure_simulated_full_reprocess(
        &ratio_baseline,
        BASELINE_FILES,
        "reject-ratio",
        MEASUREMENT_ROUNDS,
    );
    let mut regressed_ratio = Vec::with_capacity(MEASUREMENT_ROUNDS);
    let mut full_durations = Vec::with_capacity(MEASUREMENT_ROUNDS);
    for round in 0..MEASUREMENT_ROUNDS {
        regressed_ratio.push(measure_simulated_full_reprocess(
            &ratio_baseline,
            BASELINE_FILES,
            "reject-ratio",
            round,
        ));
        full_durations.push(measure_full_rebuild_batch_round(round));
    }
    let t_regressed_ratio = robust_estimate(regressed_ratio);
    let t_full = robust_estimate(full_durations);
    let full_ratio = t_regressed_ratio.as_secs_f64() / t_full.as_secs_f64().max(f64::EPSILON);
    println!(
        "index1 negative control (ratio): t_regressed_ratio={t_regressed_ratio:?} \
         (baseline_files={BASELINE_FILES}) t_full={t_full:?} ratio={full_ratio:.4}"
    );
    assert!(
        !within_ratio_threshold(t_regressed_ratio, t_full),
        "simulated full-reprocess regression must be rejected by the full-rebuild-ratio \
         judgement (i.e. within_ratio_threshold must return false): \
         t_regressed_ratio={t_regressed_ratio:?} t_full={t_full:?} ratio={full_ratio:.4}"
    );

    // 柱 1（カウント判定）の負例: 「再処理型」の実測モデルは既存ファイル数分だけ
    // `embed_batch` を呼ぶため `calls != 1` となり、`work_is_single_file` が `false`
    // を返すこと（時間に依存しない確実な検出）。
    let (count_baseline, _count_cleanup) = build_baseline("reject-count", CORPUS_FILES_SMALL);
    let (calls, texts, chunks_written) = measure_simulated_full_reprocess_counts(
        &count_baseline,
        CORPUS_FILES_SMALL,
        "reject-count",
    );
    let expected_chunks = expected_chunks_for_new_file();
    println!(
        "index1 negative control (count): calls={calls} texts={texts} \
         expected_chunks={expected_chunks} chunks_written={chunks_written} \
         (n_files={CORPUS_FILES_SMALL})"
    );
    assert!(
        !work_is_single_file(calls, texts, expected_chunks),
        "simulated full-reprocess regression must be rejected by the count judgement \
         (i.e. work_is_single_file must return false): calls={calls} texts={texts} \
         expected_chunks={expected_chunks} chunks_written={chunks_written}"
    );

    // 柱 4（一括投入経路の直接観測判定）の負例: バッチ呼び出しごとに、それまでに
    // 積んだ全ファイルを毎回まとめて再埋め込みする再処理型退行の実測モデルでは、
    // `embed_batch` 呼び出し回数・入力テキスト総数が、退行なしの一括投入
    // （ファイル数 + 1 回・ファイルあたり expected_chunks 件）の期待値を確実に
    // 上回ること。
    let (batch_calls, batch_texts) =
        measure_simulated_batch_full_reprocess_counts(CORPUS_FILES_SMALL, "reject-batch-count");
    let expected_batch_calls = CORPUS_FILES_SMALL + 1;
    let expected_batch_texts = expected_batch_calls * expected_chunks;
    println!(
        "index1 negative control (batch count): batch_calls={batch_calls}          expected_batch_calls={expected_batch_calls} batch_texts={batch_texts}          expected_batch_texts={expected_batch_texts} (n_files={CORPUS_FILES_SMALL})"
    );
    assert!(
        batch_calls > expected_batch_calls && batch_texts > expected_batch_texts,
        "simulated batch full-reprocess regression model must produce more embed_batch          calls/input texts than a non-regressed batch would (batch_calls={batch_calls}          > expected_batch_calls={expected_batch_calls}, batch_texts={batch_texts}          > expected_batch_texts={expected_batch_texts}); this confirms the direct-observation          judgement used by index1_full_rebuild_batch_embedding_quantity_is_independent_of_reprocessing          has detection power against a reprocessing-type regression in the batch path"
    );
}

// --- INDEX-2: 結果整合性（既存コーパスが積まれた状態での増分追加の検索反映） -------

#[test]
fn index2_added_file_is_reflected_in_next_search_over_existing_corpus() {
    let path = unique_db_path("recall-index2-corpus");
    let _guard = CleanupGuard(path.clone());
    let core = new_core_with_documents_table(&path);
    let write_ctx = PolicyContext::new("tenant-a").expect("valid tenant");
    let read_ctx =
        PolicyContext::with_visibilities("tenant-a", [Visibility::Public, Visibility::Private])
            .expect("valid tenant");

    const CORPUS_FILES: usize = 10;
    let marker_for = |i: usize| format!("existingmarker{i:02}");
    let body_for = |i: usize| {
        format!(
            "corpus filler line one\n\
             corpus filler line two\n\
             unique {} token line\n\
             unique {} token line continued",
            marker_for(i),
            marker_for(i)
        )
    };

    // 既存コーパスを事前投入する。
    for i in 0..CORPUS_FILES {
        let sql = insert_file_sql(
            "documents",
            &format!("corpus/existing-{i:02}.txt"),
            &body_for(i),
            &format!("op-existing-{i:02}"),
        );
        core.execute_insert_sql(&write_ctx, &sql)
            .expect("existing corpus file insert should succeed");
    }

    // 新規ファイルを増分挿入する（固有トークン zzzqq を含む）。
    let new_body = "alpha alpha filler line one\n\
                     alpha alpha filler line two\n\
                     charlie charlie unique marker zzzqq\n\
                     charlie charlie unique marker zzzqq continued";
    let outcome = core
        .execute_insert_sql(
            &write_ctx,
            &insert_file_sql("documents", "corpus/new-file.txt", new_body, "op-new-file"),
        )
        .expect("incremental file insert should succeed");
    let incremental = outcome
        .incremental
        .expect("file-form insert sets incremental");
    assert_eq!(incremental.chunks_written, 2);
    assert_eq!(incremental.rows_replaced, 2);

    let embedder = HashingEmbedder::new(DIM).expect("valid dim");

    // 1. 新規ファイルの内容が、既存コーパスが積まれた状態でも密検索・ハイブリッド検索の
    //    上位（LIMIT を絞った結果集合）に反映されること。`HashingEmbedder` は決定的だが
    //    意味的ではない（`embedding.rs` モジュールドキュメント参照）ため、
    //    厳密な Top-1 一致ではなく上位集合中に含まれることを確認する
    //    （`tests/incremental_index.rs` と同じ流儀）。
    let query_text = "unique marker zzzqq";
    let query_vec = embedder
        .embed_batch(&[query_text])
        .expect("query embedding should succeed")
        .remove(0);
    let query_literal = vector_literal(&query_vec);

    let distance_sql =
        format!("SELECT body FROM documents ORDER BY embedding <=> {query_literal} LIMIT 3");
    let distance_result = core
        .execute_sql(&read_ctx, &distance_sql)
        .expect("distance search should succeed");
    let distance_bodies = body_text_cells(&distance_result);
    assert!(
        distance_bodies.iter().any(|b| b.contains("zzzqq")),
        "distance search top-3 should contain the new file's marker, got: {distance_bodies:?}"
    );

    let hybrid_sql = format!(
        "SELECT body FROM documents ORDER BY HYBRID(embedding, {query_literal}, body, '{query_text}') LIMIT 3"
    );
    let hybrid_result = core
        .execute_sql(&read_ctx, &hybrid_sql)
        .expect("hybrid search should succeed");
    let hybrid_bodies = body_text_cells(&hybrid_result);
    assert!(
        hybrid_bodies.iter().any(|b| b.contains("zzzqq")),
        "hybrid search top-3 should contain the new file's marker, got: {hybrid_bodies:?}"
    );

    // 2. 存在性チェック（ランキングに依存しない、より強い保証）: 新規ファイルのパスで
    //    直接引けること。
    let zero_vec = vector_literal(&vec![0.0f32; DIM as usize]);
    let new_file_rows = core
        .execute_sql(
            &read_ctx,
            &format!(
                "SELECT body FROM documents WHERE path = 'corpus/new-file.txt' ORDER BY embedding <=> {zero_vec} LIMIT 100"
            ),
        )
        .expect("select by new path should succeed");
    assert_eq!(new_file_rows.rows.len(), 2);
    assert!(
        body_text_cells(&new_file_rows)
            .iter()
            .any(|b| b.contains("zzzqq")),
        "new file's chunks must be retrievable by path and contain the marker"
    );

    // 3. 増分追加後も既存ファイルが引き続き検索可能であること（増分反映が既存索引を
    //    破壊しないことを固定する）。既存コーパスの先頭・末尾ファイルを代表として確認する。
    for &i in &[0usize, CORPUS_FILES - 1] {
        let existing_path = format!("corpus/existing-{i:02}.txt");
        let existing_rows = core
            .execute_sql(
                &read_ctx,
                &format!(
                    "SELECT body FROM documents WHERE path = '{existing_path}' ORDER BY embedding <=> {zero_vec} LIMIT 100"
                ),
            )
            .expect("select by existing path should succeed");
        assert_eq!(existing_rows.rows.len(), 2);
        let marker = marker_for(i);
        assert!(
            body_text_cells(&existing_rows)
                .iter()
                .any(|b| b.contains(&marker)),
            "existing file {existing_path} content must survive the incremental add"
        );
    }
}
