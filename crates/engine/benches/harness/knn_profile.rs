//! KNN 経路の段別内訳プロファイル（Issue #362。記録先は `docs/design/knn-stage-profile.md`）。
//! SQL 表層経由 KNN のレイテンシ内訳（redb 走査・ヘッダデコード・f32 デコード・arena 構築・
//! 距離計算・Top-k 選出）を実測するハーネス。`knn_profile_bench.rs`（時間依存の実測入口）と
//! `tests/knn_profile_accept.rs`（時間非依存の回帰）の双方が `#[path]` で取り込む共有ソース
//! （`harness/mod.rs` と同じ取り込み方針）。
//!
//! 行バイト列レイアウトのベンチ内再実装（ドリフト対策）: [`decode_row_reimpl`] は
//! `crates/engine/src/storage.rs` の行フォーマット v2
//! （`[version u8][tenant_len u16 LE][tenant][visibility u8][dim u32 LE]
//! [f32 * dim LE][metadata_len u32 LE][metadata]`）を、`pub(crate)` の内部 API を使わずに
//! 再実装したもの。独立コンパイル単位のベンチから S2/S3 段（ヘッダデコード・f32 デコード）を
//! 直接測る唯一の手段（`docs/design/knn-stage-profile.md`「前提調査の要点」節）。
//! `storage.rs` のレイアウトが変わると静かに誤測定になるため、`tests/knn_profile_accept.rs` が
//! 出力を `engine::storage::Storage::scan()`（pub API・正本のフルデコード）の結果と突き合わせ、
//! `make ci` の回帰対象にする。長さフィールドは上限検証してからアロケーションに使い、
//! `checked_*` 演算のみを使う（`.claude/rules/coding-rust.md`「untrusted 入力の扱い」）。
//! `std` のみに依存し、`engine::` は参照しない。

use std::fmt;
use std::time::Duration;

/// [`decode_row_reimpl`] が拒否する行フォーマットの上限（`storage.rs` の
/// `MAX_EMBEDDING_DIM`・`MAX_METADATA_LEN` と同種の防御を、ベンチ内デコード
/// 再実装側にも独立に持たせる。`tenant_len` はフィールド自体が `u16`（2 バイト）
/// のため型の上限＝値の上限で追加のガードは不要。値は本番の上限より十分大きく
/// 取り、正当な計測入力を拒否しないようにしつつ、破損バイト列からの無制限確保
/// だけを防ぐ）。
pub const MAX_REIMPL_DIM: u32 = 1_000_000;
pub const MAX_REIMPL_METADATA_LEN: u32 = 64 * 1024 * 1024;

/// `storage.rs::MAX_TENANT_ID_LEN`（256）と同値の、ベンチ内デコード再実装側の独立コピー
/// （正本は空 tenant_id・上限超過を拒否するため、再実装側でも同じ契約を再現する）。
pub const MAX_REIMPL_TENANT_ID_LEN: u16 = 256;

/// 本モジュールのエラー型（`harness` 全体の `stats::BenchError` とは責務が異なる。
/// `sql_c1.rs::SqlC1Error` と同じ理由で独立させる）。
#[derive(Debug, Clone, PartialEq)]
pub enum KnnProfileError {
    /// `GITHUB_ACTIONS` 環境下での実行が拒否された（`hybrid_latency.rs::
    /// refuse_under_github_actions` と同一パターン）。
    RefusedUnderGitHubActions,
    /// ベンチ内デコード再実装が行バイト列を解釈できなかった（破損・レイアウト
    /// ドリフトのいずれか）。
    Codec(String),
    /// 段別の所要時間が単調非減少であるべき箇所で減少していた（測定異常）。
    NonMonotonicStages {
        earlier: &'static str,
        later: &'static str,
    },
    /// 行数が 0 のため ns/行への換算ができない。
    ZeroRows,
}

impl fmt::Display for KnnProfileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KnnProfileError::RefusedUnderGitHubActions => write!(
                f,
                "knn_profile_bench refuses to run under GitHub Actions (GITHUB_ACTIONS is set); this bench is manual-only and not wired into any workflow"
            ),
            KnnProfileError::Codec(msg) => write!(f, "row decode failed: {msg}"),
            KnnProfileError::NonMonotonicStages { earlier, later } => write!(
                f,
                "stage timings are not monotonically non-decreasing: {earlier} > {later}"
            ),
            KnnProfileError::ZeroRows => write!(f, "cannot compute ns/row for zero rows"),
        }
    }
}

impl std::error::Error for KnnProfileError {}

/// `GITHUB_ACTIONS` 下での実行を拒否する（`hybrid_latency_bench.rs`・
/// `sql_c1_bench.rs` と同じ defense-in-depth。本ベンチは `.github/workflows/*`
/// へ配線しないが、誤って CI 経由で実行された場合の安全弁として起動直後に呼ぶ）。
pub fn refuse_under_github_actions(under_github_actions: bool) -> Result<(), KnnProfileError> {
    if under_github_actions {
        return Err(KnnProfileError::RefusedUnderGitHubActions);
    }
    Ok(())
}

/// [`decode_row_reimpl`] の結果（ヘッダ＋metadata 長）。embedding は呼び出し元が渡した
/// `out_embedding` スクラッチへデコード済みのため所有化しない。`tenant_id` も `buf` を借用した
/// `&str` で、`storage.rs::decode_row_header` と同じくヒープアロケーションを伴わない
/// （計測対象の段〔S2/S3〕へ再実装固有の確保・コピーを混入させないため）。
#[derive(Debug, Clone, PartialEq)]
pub struct ReimplDecodedRow<'a> {
    pub tenant_id: &'a str,
    /// `storage.rs::Visibility::PUBLIC_BYTE`（`0x01`）と一致するかどうか。値そのものは
    /// `storage.rs` 側が `pub(crate)` で非公開のため、本モジュールはバイト値 `1`/`2` を
    /// 独立に定義する（[`decode_visibility_byte_reimpl`]。ドリフト検出は
    /// アクセプトテストが `Storage::scan()` との突き合わせで行う）。
    pub is_public: bool,
    pub metadata_len: usize,
}

/// `storage.rs::Visibility::from_byte` 相当の検証（モジュール冒頭コメント参照）。
/// 未知のバイト値は `Public` へ黙殺フォールバックせず `Err` で拒否する（fail-closed。
/// `storage.rs` の検証契約と同じ）。
fn decode_visibility_byte_reimpl(byte: u8) -> Result<bool, KnnProfileError> {
    match byte {
        1 => Ok(true),
        2 => Ok(false),
        other => Err(KnnProfileError::Codec(format!(
            "unknown visibility byte: {other}"
        ))),
    }
}

/// 行バイト列のヘッダ部（バージョン・`tenant_len`・`tenant_id`・`visibility`）だけを
/// デコードする（S2 段の再実装本体）。`storage.rs::decode_row_header` と同じ
/// フィールド検証順序・エラー条件を踏襲する。返り値はヘッダデコード後のオフセット。
///
/// 呼び出し文脈: [`decode_row_reimpl`]（S3 相当のフルデコード）の前段として、
/// `knn_profile_bench.rs` の S2 段が単独でも呼ぶ（S2 は embedding を読まないため、
/// この関数だけを計測ループへ渡す）。
pub fn decode_header_reimpl(buf: &[u8]) -> Result<(&str, bool, usize), KnnProfileError> {
    let version = *buf
        .first()
        .ok_or_else(|| KnnProfileError::Codec("row buffer is empty".to_string()))?;
    if version != 2 {
        return Err(KnnProfileError::Codec(format!(
            "unsupported row format version: {version}"
        )));
    }
    let mut offset = 1usize;

    let tenant_len_end = offset
        .checked_add(2)
        .ok_or_else(|| KnnProfileError::Codec("offset overflow at tenant_len".to_string()))?;
    let tenant_len_bytes = buf
        .get(offset..tenant_len_end)
        .ok_or_else(|| KnnProfileError::Codec("truncated at tenant_len".to_string()))?;
    let tenant_len_arr: [u8; 2] = tenant_len_bytes
        .try_into()
        .map_err(|_| KnnProfileError::Codec("tenant_len is not 2 bytes".to_string()))?;
    let tenant_len = u16::from_le_bytes(tenant_len_arr);
    if tenant_len > MAX_REIMPL_TENANT_ID_LEN {
        return Err(KnnProfileError::Codec(format!(
            "tenant_id length {tenant_len} exceeds reimpl limit {MAX_REIMPL_TENANT_ID_LEN}"
        )));
    }
    offset = tenant_len_end;

    let tenant_end = offset
        .checked_add(tenant_len as usize)
        .ok_or_else(|| KnnProfileError::Codec("offset overflow at tenant_id".to_string()))?;
    let tenant_bytes = buf
        .get(offset..tenant_end)
        .ok_or_else(|| KnnProfileError::Codec("truncated at tenant_id".to_string()))?;
    if tenant_bytes.is_empty() {
        return Err(KnnProfileError::Codec(
            "tenant_id must not be empty".to_string(),
        ));
    }
    // `storage.rs::decode_row_header` と同じく `buf` を借用した `&str` を返す
    // （`.to_string()` を行わない。S2 段〔ヘッダデコード〕へ再実装固有のヒープ確保を混入させない）。
    let tenant_id = std::str::from_utf8(tenant_bytes)
        .map_err(|_| KnnProfileError::Codec("tenant_id is not valid UTF-8".to_string()))?;
    offset = tenant_end;

    let visibility_byte = *buf
        .get(offset)
        .ok_or_else(|| KnnProfileError::Codec("truncated at visibility".to_string()))?;
    let is_public = decode_visibility_byte_reimpl(visibility_byte)?;
    offset = offset
        .checked_add(1)
        .ok_or_else(|| KnnProfileError::Codec("offset overflow after visibility".to_string()))?;

    Ok((tenant_id, is_public, offset))
}

/// [`decode_header_reimpl`] に続けて `dim`・embedding（f32 LE 配列）・metadata 長を
/// デコードする（S3 段の再実装本体）。`out_embedding` は呼び出し元が複数行にわたり
/// 使い回すスクラッチ（`storage.rs::decode_row_embedding_and_metadata_into` と同じ
/// 「2 行目以降は再確保しない」設計を再実装側でも踏襲する）。
pub fn decode_row_reimpl<'a>(
    buf: &'a [u8],
    out_embedding: &mut Vec<f32>,
) -> Result<ReimplDecodedRow<'a>, KnnProfileError> {
    let (tenant_id, is_public, mut offset) = decode_header_reimpl(buf)?;

    let dim_end = offset
        .checked_add(4)
        .ok_or_else(|| KnnProfileError::Codec("offset overflow at dim".to_string()))?;
    let dim_bytes = buf
        .get(offset..dim_end)
        .ok_or_else(|| KnnProfileError::Codec("truncated at dim".to_string()))?;
    let dim_arr: [u8; 4] = dim_bytes
        .try_into()
        .map_err(|_| KnnProfileError::Codec("dim is not 4 bytes".to_string()))?;
    let dim = u32::from_le_bytes(dim_arr);
    if dim > MAX_REIMPL_DIM {
        return Err(KnnProfileError::Codec(format!(
            "dim {dim} exceeds reimpl limit {MAX_REIMPL_DIM}"
        )));
    }
    offset = dim_end;

    let embedding_bytes_len = (dim as usize)
        .checked_mul(4)
        .ok_or_else(|| KnnProfileError::Codec("embedding byte length overflow".to_string()))?;
    let embedding_end = offset
        .checked_add(embedding_bytes_len)
        .ok_or_else(|| KnnProfileError::Codec("offset overflow at embedding".to_string()))?;
    let embedding_bytes = buf
        .get(offset..embedding_end)
        .ok_or_else(|| KnnProfileError::Codec("truncated at embedding".to_string()))?;
    out_embedding.clear();
    out_embedding.reserve(dim as usize);
    for chunk in embedding_bytes.as_chunks::<4>().0 {
        out_embedding.push(f32::from_le_bytes(*chunk));
    }
    offset = embedding_end;

    let metadata_len_end = offset
        .checked_add(4)
        .ok_or_else(|| KnnProfileError::Codec("offset overflow at metadata_len".to_string()))?;
    let metadata_len_bytes = buf
        .get(offset..metadata_len_end)
        .ok_or_else(|| KnnProfileError::Codec("truncated at metadata_len".to_string()))?;
    let metadata_len_arr: [u8; 4] = metadata_len_bytes
        .try_into()
        .map_err(|_| KnnProfileError::Codec("metadata_len is not 4 bytes".to_string()))?;
    let metadata_len = u32::from_le_bytes(metadata_len_arr);
    if metadata_len > MAX_REIMPL_METADATA_LEN {
        return Err(KnnProfileError::Codec(format!(
            "metadata_len {metadata_len} exceeds reimpl limit {MAX_REIMPL_METADATA_LEN}"
        )));
    }
    offset = metadata_len_end;

    let metadata_end = offset
        .checked_add(metadata_len as usize)
        .ok_or_else(|| KnnProfileError::Codec("offset overflow at metadata".to_string()))?;
    if buf.get(offset..metadata_end).is_none() {
        return Err(KnnProfileError::Codec(
            "row buffer truncated at metadata".to_string(),
        ));
    }
    // `storage.rs::decode_row_embedding_and_metadata_into` と同じく、宣言された metadata 長が
    // バッファ終端と一致することを検証する（末尾 garbage の拒否）。
    if metadata_end != buf.len() {
        return Err(KnnProfileError::Codec(
            "row buffer has trailing bytes beyond declared metadata length".to_string(),
        ));
    }

    // `out_embedding` は呼び出し元が使い回すスクラッチで、この構造体は embedding を所有化
    // しない（計測対象の S3 段〔f32 デコード〕へ再実装固有の `Vec` 確保・コピーを混入させない。
    // モジュール冒頭コメント・`ReimplDecodedRow` の doc 参照）。
    Ok(ReimplDecodedRow {
        tenant_id,
        is_public,
        metadata_len: metadata_len as usize,
    })
}

/// 1 段あたりの ns/行換算（`total` を `rows` で割る。`rows == 0` は
/// [`KnnProfileError::ZeroRows`]）。
pub fn ns_per_row(total: Duration, rows: usize) -> Result<f64, KnnProfileError> {
    if rows == 0 {
        return Err(KnnProfileError::ZeroRows);
    }
    Ok(total.as_secs_f64() * 1e9 / rows as f64)
}

/// 2 段間の差分を ns/行へ換算する（`later >= earlier` を要求する。段別分解は
/// 「前段の処理を含んだ累積時間」を測る設計（S1 ⊆ S2 ⊆ S3 ⊆ S4）のため、
/// 逆転は測定異常として `Err` を返し呼び出し元に知らせる——黙って絶対値を
/// 取らない。fail-closed。`earlier_name`/`later_name` はエラーメッセージ用）。
pub fn stage_diff_ns_per_row(
    earlier: Duration,
    later: Duration,
    rows: usize,
    earlier_name: &'static str,
    later_name: &'static str,
) -> Result<f64, KnnProfileError> {
    let diff = later
        .checked_sub(earlier)
        .ok_or(KnnProfileError::NonMonotonicStages {
            earlier: earlier_name,
            later: later_name,
        })?;
    ns_per_row(diff, rows)
}

/// 1 段の実測結果を人間可読な 1 行へ整形する（stdout 出力用。本ベンチは spec 由来の
/// 閾値を持たない情報提供専用のため、実測値をそのまま出力してよい
/// （`.claude/rules/spec-confidentiality.md` のオーナー判断範囲。モジュール冒頭
/// コメント参照）。
pub fn render_stage_line(name: &str, rows: usize, median: Duration, ns_per_row: f64) -> String {
    format!(
        "stage({name}): rows={rows} median={:.3}ms ns_per_row={ns_per_row:.1}",
        median.as_secs_f64() * 1e3
    )
}

/// 段間差分（`stage_diff_ns_per_row`）の結果を 1 行へ整形する。
pub fn render_diff_line(from: &str, to: &str, diff_ns_per_row: f64) -> String {
    format!("diff({from}->{to}): ns_per_row={diff_ns_per_row:.1}")
}

/// 実行時ディスパッチされた 3 経路（f32 dot／f16 昇格 dot／i8 dot）の ISA を
/// 1 行にまとめる（Issue #526。`engine::isa::current().isa()`／`current_f16().isa()`／
/// `current_i8().isa()` の `Debug` 表示をそのまま埋め込む）。Apple 実機での
/// 実測が「実際に NEON 系カーネルへディスパッチされたか」を非 vacuous に
/// 確認できるようにするための証跡行であり、`resident_precision`／`hnsw_stats`
/// 行（`knn_profile_bench.rs::run_hot_only`）と同じく計測値そのものではない
/// ため fail-closed 検証を経ずに出力してよい（モジュール冒頭コメント参照）。
pub fn render_kernel_isa_line(dot: &str, f16: &str, i8: &str) -> String {
    format!("knn_profile_bench: kernel_isa dot={dot} f16={f16} i8={i8}")
}

/// S1〜S4 の走査行数がすべて一致することを検証する（整合性検証。行数が食い違う
/// 場合は「同じテーブル・同じスナップショットを走査できていない」ことを意味し、
/// 段別分解の前提が崩れているため fail-closed に `Err` を返す）。
pub fn assert_scan_row_counts_match(
    counts: &[(&'static str, usize)],
) -> Result<(), KnnProfileError> {
    let Some((_, first)) = counts.first() else {
        return Ok(());
    };
    for (name, count) in counts {
        if count != first {
            return Err(KnnProfileError::Codec(format!(
                "row count mismatch at stage {name}: expected {first}, got {count}"
            )));
        }
    }
    Ok(())
}

/// Issue #516: f16 常駐の前後比較。`BENCH_KNN_PROFILE_SCALE`（既存 `hnsw_cache.rs`
/// スイープと同じ単位。25k 行/単位）から目標行数を求める（`hot-only`／`index
/// memory` モード共有）。オーバーフロー・0 は拒否する（呼び出し元 `unit_rows` は
/// `TENANT_A_ROWS + TENANT_B_ROWS` 定数。0 を渡さない契約だが防御的に検証する）。
pub fn scaled_rows(scale: u64, unit_rows: u64) -> Result<u64, KnnProfileError> {
    if unit_rows == 0 {
        return Err(KnnProfileError::Codec("unit_rows must be > 0".to_string()));
    }
    scale.checked_mul(unit_rows).ok_or_else(|| {
        KnnProfileError::Codec(format!(
            "scale={scale} * unit_rows={unit_rows} overflows u64"
        ))
    })
}

/// `EXPLAIN` 出力行（`sql::explain`）から `hnsw_params: ...,resident=<value>` の
/// `<value>` を抜き出す（Issue #516。`knn_profile_bench.rs` の hot-only モードが
/// `f16_residency_fallbacks == 0` だけでは vacuous になり得る要求精度そのものを
/// 検証するために使う——`sql/explain.rs` の `hnsw_params:` 行は構築時の静的
/// 設定値〔要求精度〕のみを持ち、実行時の自動縮退結果は含まない契約
/// （`sql/explain.rs` ドキュメンテーションコメント参照）。行末尾・`resident=`
/// 欠損はいずれも `None`）。
pub fn explain_resident_value(lines: &[String]) -> Option<String> {
    for line in lines {
        let Some(rest) = line
            .trim_start()
            .strip_prefix("hnsw_params:")
            .map(str::trim_start)
        else {
            continue;
        };
        for field in rest.split(',') {
            if let Some(value) = field.trim().strip_prefix("resident=") {
                return Some(value.trim().to_string());
            }
        }
    }
    None
}

/// `BenchEngine`（`hnsw_f16`/`hnsw`）が要求する `resident=` 値のラベル
/// （`explain_resident_value` の期待値との突き合わせに使う）。本モジュールは
/// `super::bench_engine` を参照しない契約（モジュール冒頭コメント「`std` のみに
/// 依存する」）のため、呼び出し元がトークン文字列で渡す。
pub fn resident_label_for_token(engine_token: &str) -> Option<&'static str> {
    match engine_token {
        "hnsw" => Some("f32"),
        "hnsw_f16" => Some("f16"),
        "hnsw_i8" => Some("i8"),
        _ => None,
    }
}

/// 索引常駐メモリ計測の 1 行（Issue #516。`hnsw_parallel_profile.rs::
/// render_memory_line` と同型——`rows`/`dim`/要求精度/実効精度を追加した
/// 版。呼び出し元は子プロセス隔離経路〔`knn_profile_bench.rs` の
/// `BENCH_KNN_PROFILE_INDEX_MEMORY` モード〕から使う）。8 引数は `hnsw.rs`・
/// `sql/exec.rs` 等、既存の計測・キャッシュ系関数と同じ方針で許容する
/// （引数を構造体へ集約するほどの再利用性がないための判断）。
#[allow(clippy::too_many_arguments)]
pub fn render_index_memory_line(
    rows: u64,
    dim: u32,
    requested_precision: &str,
    effective_precision: &str,
    approx_heap_bytes: usize,
    vm_rss_kb_before: Option<u64>,
    vm_rss_kb_after: Option<u64>,
    vm_hwm_kb: Option<u64>,
) -> String {
    let fmt_opt = |v: Option<u64>| v.map_or_else(|| "unavailable".to_string(), |v| v.to_string());
    let rss_delta = match (vm_rss_kb_before, vm_rss_kb_after) {
        (Some(before), Some(after)) => after.saturating_sub(before).to_string(),
        _ => "unavailable".to_string(),
    };
    format!(
        "knn_profile_bench: index_memory rows={rows} dim={dim} requested={requested_precision} \
         effective={effective_precision} approx_heap_bytes={approx_heap_bytes} \
         vm_rss_kb_before={} vm_rss_kb_after={} vm_rss_delta_kb={rss_delta} vm_hwm_kb={}",
        fmt_opt(vm_rss_kb_before),
        fmt_opt(vm_rss_kb_after),
        fmt_opt(vm_hwm_kb),
    )
}

/// `knn_engine`（`BenchEngine::token()` の文字列）が HNSW 索引の非 vacuous 検証
/// （`hnsw_index_cache_stats()` の builds/hits・Subset 系カウンタ・`builds_delta` 契約検査等）
/// の対象かどうかを判定する。`hnsw` と `hnsw_f16` はいずれも `sql::hnsw_cache::
/// HnswIndexCacheStats`（精度非依存の単一型）を返すため、精度に関わらず同一の検証へ流す。
/// 見逃すと S0-hot の非 vacuous チェック・可視比率スイープの検証が省略され、
/// `observed=n/a (brute_force engine)` という実体と異なるラベルが出る。本モジュールは
/// `super::bench_engine` を参照しないため、呼び出し元がトークン文字列で渡す
/// （`resident_label_for_token` と同じ設計）。
pub fn requires_hnsw_stats_check(engine_token: &str) -> bool {
    matches!(engine_token, "hnsw" | "hnsw_f16" | "hnsw_i8")
}
