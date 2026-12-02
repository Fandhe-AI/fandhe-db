//! `hnsw.rs::HnswIndex::search_layer` の隣接ノード探索ループへ挿入するソフトウェア
//! パイプライン先読み。hnswlib の `searchBaseLayerST` に倣い、隣接 `j` の処理中に `j+1` の
//! visited フラグ・ベクトルを先読みしてキャッシュミスを隠蔽する。ただし発行するのは真の
//! prefetch 命令ではなく「早期の demand load」。呼び出し元は `search_layer` のみ（`pub(super)`）。
//!
//! # P0 契約: 受理判定後にのみ触れる
//!
//! `search_layer` は非受理（マスク外）ノードのベクトルへ一切触れない
//! （`docs/design/hnsw-rls-cardinality-switch.md` 参照）。visited スロットへの訪問済みマーク
//! （`VisitedSet::mark_visited`）はこの契約の対象外で、受理判定より前に非受理ノードへも付く。
//! 本モジュールの先読み（`touch_node_vector`・`touch_word`）はベクトル・visited スロットの
//! いずれも非受理ノードへは発行しない。受理判定は行わないため、`is_accepted` を通過した後に
//! のみ呼ぶ責務は呼び出し位置にある。
//!
//! # stable での制約
//!
//! 真の prefetch 命令（`_mm_prefetch`／`_prefetch`）は `#[target_feature]` 付き関数の内側
//! でのみ safe に呼べる（E0133）。新規 `unsafe` を追加しない制約下では `core::hint::black_box`
//! による早期 load で代替する（best-effort。実プリフェッチャによる隠蔽は保証しない）。
//! 差し替え箇所は本モジュールの 2 関数に閉じている。
use std::hint::black_box;

use super::{node_vector, node_vector_i8, node_vector_u16, NodeSource, VisitedSet};

/// `node` のベクトル先頭 1 キャッシュラインぶんを早期に load する。
/// hnswlib／faiss も同様に先頭ラインのみを prefetch し、以降はハードウェアの
/// ストリームプリフェッチャに委ねる（連続レイアウトのため）。`node` が範囲外
/// （`node_vector` が `Err` を返す）の場合は何もしない（fail-closed。
/// coding-rust.md の untrusted 添字アクセス禁止に倣い `[]` は使わない）。
pub(super) fn touch_node_vector(vectors: &[f32], dim: usize, node: u32) {
    if let Ok(v) = node_vector(vectors, dim, node) {
        if let Some(first) = v.first() {
            black_box(*first);
        }
    }
}

/// [`touch_node_vector`] の f16 常駐版（Issue #514。`NodeVectors::F16` の
/// 索引専用）。ビット表現（`u16`）のまま先頭 1 要素を触れるだけで足り、f32 への
/// 復号は行わない（best-effort の早期 load のため復号コストを払う必要がない）。
pub(super) fn touch_node_vector_u16(vectors: &[u16], dim: usize, node: u32) {
    if let Ok(v) = node_vector_u16(vectors, dim, node) {
        if let Some(first) = v.first() {
            black_box(*first);
        }
    }
}

/// [`touch_node_vector`] の SQ8（i8）常駐版（Issue #521。`NodeVectors::I8` の
/// 索引専用）。f16 版と同じく先頭 1 要素を触れるだけで足り、復号は行わない。
pub(super) fn touch_node_vector_i8(vectors: &[i8], dim: usize, node: u32) {
    if let Ok(v) = node_vector_i8(vectors, dim, node) {
        if let Some(first) = v.first() {
            black_box(*first);
        }
    }
}

/// visited 集合のスロットを早期に load する。`slot` は各 `VisitedSet` 実装が
/// 自身の内部表現（`VisitedScratch::epoch`・`VisitedBitmap::words`）から
/// `get()` で取り出した値（範囲外は `None`。呼び出し元が fail-closed に処理
/// 済みであることを前提とする）。
pub(super) fn touch_word<T: Copy>(slot: Option<&T>) {
    if let Some(v) = slot {
        black_box(*v);
    }
}

/// [`super::HnswIndex::search_layer`] の隣接ループへ先読みを差し込む戦略。
/// production 経路は [`PipelinePrefetch`]（ZST）のみを使い、`#[cfg(test)]` の
/// `NoPrefetch`／`RecordingPrefetch`（`hnsw.rs::tests` に定義）はビット同一性・
/// P0 契約の機械検証専用で production バイナリには到達しない。
pub(super) trait PrefetchPolicy {
    /// `node` を受理判定通過後に先読みする。`visited` は範囲外 `id` を
    /// `None` で返す `VisitedSet` 経由の値を想定し、本トレイトはその結果を
    /// そのまま `touch_word` へ渡すのみで受理判定は行わない。`vectors` は
    /// [`NodeSource`] 境界で一般化（Issue #514）し、構築経路（`&[f32]`）・
    /// 探索経路（`NodeVectors`。f32／f16 常駐いずれか）の双方から同じ
    /// `search_layer_in` 経由で呼べるようにする。
    fn prefetch_neighbor<V: VisitedSet, S: NodeSource + ?Sized>(
        &self,
        node: u32,
        visited: &V,
        vectors: &S,
        dim: usize,
    );
}

/// 唯一の production 実装（ZST）。`&P` は単相化されるためコストはゼロ。
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct PipelinePrefetch;

impl PrefetchPolicy for PipelinePrefetch {
    fn prefetch_neighbor<V: VisitedSet, S: NodeSource + ?Sized>(
        &self,
        node: u32,
        visited: &V,
        vectors: &S,
        dim: usize,
    ) {
        visited.prefetch_slot(node as usize);
        vectors.touch_prefetch(dim, node);
    }
}
