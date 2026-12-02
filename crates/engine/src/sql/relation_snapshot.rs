//! 実行計画の複数テーブル対応基盤（SQL-28・RLS-10、Issue #924）その 3:
//! テーブル単位の RLS 可視スナップショットと、それを束ねる [`MultiRelationSnapshot`]。
//!
//! [`crate::sql::visible_cache::VisibleSnapshot`] は行キーの `id` だけを保持するが、物理キーは
//! `(tenant_id, id)`（TABLE-12）で、1 つの `PolicyContext` が複数テナントの `Public` 行を見得る
//! ため `id` 単独では行を一意に識別できない。[`RelationSnapshot`] は `(tenant_id, id)` を保持し、
//! 複数テーブルの結果を突き合わせる際に行を取り違えないようにする。
//!
//! `INNER JOIN`（`sql::join`）は列の値そのものを必要とし、本基盤では値取得に 2 回目の点照会
//! 走査が要る（既存の 1 パス経路より非効率）ため、`EngineCore` への結線は見送っている
//! （`docs/design/inner-join.md`「基盤の申し送り項目の扱い」節参照）。
//!
//! 構築は本モジュール自身が担う。走査順序は [`crate::sql::aggregate`] の走査規律
//! （ヘッダのみデコード → 可視性判定 → tenant 整合検査 → dim・metadata の構造検証 →
//! スカラー列の構造検証）と同一にする。

use crate::catalog::{self, TableSchema};
use crate::policy::PolicyContext;
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::generation_key::{ApproxHeapBytes, GenerationKeyedCache, TableGenerationKey};
use crate::sql::relation::{TableRef, MAX_TABLE_REFS};
use crate::storage::{self, StorageError};
use redb::ReadableTable;
use std::sync::Arc;

/// 走査・破損検出のエラーはストレージ詳細を含めない固定文言の `Internal`
/// （`XX000`）にする（`.claude/rules/security.md` P0）。
fn storage_internal(e: impl Into<StorageError>) -> SqlSurfaceError {
    let _ = e.into();
    SqlSurfaceError::Internal {
        detail: "relation snapshot scan failed".to_string(),
    }
}

/// [`catalog::CatalogError`]（`table_generation_in_txn`・
/// [`crate::sql::generation_key::TableGenerationKey::capture`] 由来）を
/// [`storage_internal`] と同じ固定文言の `Internal` へ写像する。
fn catalog_internal(e: impl Into<catalog::CatalogError>) -> SqlSurfaceError {
    let _ = e.into();
    SqlSurfaceError::Internal {
        detail: "relation snapshot scan failed".to_string(),
    }
}

/// 1 テーブル分の RLS 可視スナップショット。物理走査順に並んだ `(tenant_id, id)`
/// の列と、構築時の `ctx`・テーブル世代を保持する。
pub struct RelationSnapshot {
    visible_rows: Vec<(String, u64)>,
    built_table_generation: u64,
}

impl RelationSnapshot {
    /// 可視行の `(tenant_id, id)` を物理走査順に返す。
    pub fn visible_rows(&self) -> &[(String, u64)] {
        &self.visible_rows
    }

    pub fn built_table_generation(&self) -> u64 {
        self.built_table_generation
    }

    /// テーブル本体を走査し、可視行だけを記録した [`RelationSnapshot`] を構築する
    /// （`sql::aggregate` の走査規律と同じ順序: ヘッダデコード →
    /// `PolicyContext::is_visible` → `verify_row_key_tenant` →
    /// `decode_row_dim_and_metadata_borrowed` →
    /// `row_codec::validate_scalar_columns`）。行数上限
    /// [`crate::arena::MAX_ARENA_ROWS`] を超過した場合はクエリ自体を
    /// `54000`（[`SqlSurfaceError::payload_too_large`]）で拒否する（キャッシュ
    /// 登録見送りではなく拒否側に倒す）。
    fn build(
        read_txn: &impl crate::storage::read_source::ReadSource,
        table: &TableSchema,
        ctx: &PolicyContext,
        built_table_generation: u64,
    ) -> Result<Self, SqlSurfaceError> {
        let row_table_name = catalog::user_rows_table_name(&table.name);
        let opened = match read_txn.open_table(catalog::user_rows_table_def(&row_table_name)) {
            Ok(t) => Some(t),
            // 対象テーブルの行が 1 件も書き込まれていない（行テーブル自体が
            // 未作成）は空集合として扱う（既存の検索 SELECT 実行経路と同じ契約）。
            Err(redb::TableError::TableDoesNotExist(_)) => None,
            Err(e) => return Err(catalog_internal(catalog::map_row_table_error(e))),
        };

        // RLS-13（Issue #2276）: 結合・部分クエリが読む可視行にも利用者ポリシーを適用する。ポリシーの
        // 有効化・定義の変更は表の世代を進めるため、世代キーのキャッシュ（`GenerationKeyedCache`）は
        // ポリシー適用後の可視集合を安全に共有できる。
        let policy = crate::sql::row_policy::resolve_row_policy(
            read_txn,
            ctx,
            table,
            &table.name,
            crate::sql::row_policy::PolicyCmd::Select,
        )?;
        let mut policy_mask = vec![false; table.columns.len()];
        let policy_needs = policy
            .as_ref()
            .map(|p| p.mark_needs(&mut policy_mask))
            .unwrap_or_default();
        let mut policy_embedding: Vec<f32> = Vec::new();
        let mut policy_scratch: Vec<crate::sql::expr_program::StackValue> = Vec::new();

        let mut visible_rows: Vec<(String, u64)> = Vec::new();
        if let Some(opened) = opened {
            for entry in opened.iter().map_err(storage_internal)? {
                let (k, v) = entry.map_err(storage_internal)?;
                let (key_tenant, id) = k.value();
                let buf = v.value();

                // Issue #1798: 協調的中断の確認点（commit 前の読み取りループ）。
                crate::interrupt::check()?;

                // RLS 段（無条件・デコード前）: ヘッダのみ読み、不可視行は
                // embedding・metadata を一切デコードしない（security.md P0
                // 「テナント境界」・Issue #137 の既存契約踏襲）。
                let (tenant_id, visibility, body_offset) =
                    storage::decode_row_header(buf).map_err(storage_internal)?;
                if !ctx.is_visible(tenant_id, visibility) {
                    continue;
                }

                // 可視行・常に: 複合キー側の `key_tenant` とヘッダ側 `tenant_id`
                // の整合を検査する（TABLE-12）。
                storage::verify_row_key_tenant(key_tenant, tenant_id).map_err(storage_internal)?;

                // PR #369 の契約: `Fast` 相当のスナップショットであっても dim・
                // metadata の構造検証（破損検知）は必ず通す。
                let (dim, metadata) =
                    storage::decode_row_dim_and_metadata_borrowed(buf).map_err(storage_internal)?;
                if dim != 0 {
                    if let Some(expected) = table.vector_dim() {
                        if dim != expected {
                            return Err(storage_internal(StorageError::Codec(format!(
                                "embedding dim mismatch for row {id}: expected {expected}, got {dim}"
                            ))));
                        }
                    }
                }

                // dim/metadata の枠検証は presence・長さ・バッファ境界のみを見るため、列単位の
                // スカラーペイロード（`TEXT` の UTF-8 妥当性・宣言長上限等）を
                // `validate_scalar_columns`（検証専用・`Vec` 確保なし）で検証する。
                // `sql::aggregate` の `DecodeTier::Fast` 経路の fail-closed 検証と揃える。
                crate::row_codec::validate_scalar_columns(table, metadata)?;

                // POLICY 段（RLS-13・Issue #2276）: テナント境界の内側。通らない行は存在しない行と同じ
                // 扱いで、後続の結合・部分クエリには現れない。
                if let Some(policy) = &policy {
                    let (policy_dim, policy_metadata) = if policy_needs.embedding {
                        storage::decode_row_body_into(buf, body_offset, &mut policy_embedding)
                            .map_err(storage_internal)?
                    } else {
                        (dim, metadata)
                    };
                    let scanned = crate::row_codec::scan_scalar_columns_masked(
                        table,
                        policy_metadata,
                        Some(&policy_mask),
                    )?;
                    let embedding: &[f32] = if policy_needs.embedding {
                        policy_embedding.as_slice()
                    } else {
                        &[]
                    };
                    if !policy.passes(
                        &scanned,
                        id,
                        embedding,
                        policy_dim as usize,
                        &mut policy_scratch,
                    )? {
                        continue;
                    }
                }

                if visible_rows.len() >= crate::arena::MAX_ARENA_ROWS {
                    return Err(SqlSurfaceError::payload_too_large(
                        "relation snapshot visible row count exceeds limit",
                    ));
                }
                visible_rows.push((tenant_id.to_string(), id));
            }
        }

        Ok(Self {
            visible_rows,
            built_table_generation,
        })
    }
}

impl ApproxHeapBytes for RelationSnapshot {
    /// `GenerationKeyedCache` の容量判定用の概算バイト量。`rls.rs::PrefilterSnapshot::
    /// approx_heap_bytes` と同じ「`capacity()` 基準・保守的に上振れ」方針で、`String` 自体の
    /// スタック表現（`size_of::<String>() == 24`）と `Vec` の確保済み容量（`len()` ではなく
    /// `capacity()`）を含める。短いテナント ID の行が大量でも `total_bytes_limit` が効く。
    ///
    /// - `visible_rows` バッキング配列: `capacity() * size_of::<(String, u64)>()`
    ///   （`(String, u64)` タプルのスタック部分。`String` の管理領域込み）
    /// - 各テナント ID 文字列のヒープ確保量: `String::capacity()`
    ///   （`len()` ではなく確保済みバイト数を使う。過小評価しない）
    fn approx_heap_bytes(&self) -> usize {
        let vec_backing_bytes = self
            .visible_rows
            .capacity()
            .saturating_mul(std::mem::size_of::<(String, u64)>());
        let string_heap_bytes = self
            .visible_rows
            .iter()
            .map(|(tenant, _)| tenant.capacity())
            .fold(0usize, |acc, n| acc.saturating_add(n));
        vec_backing_bytes.saturating_add(string_heap_bytes)
    }
}

/// 参照スロット順の [`RelationSnapshot`] 束と、全体の [`TableGenerationKey`]。
/// 自己結合では同じ `Arc<RelationSnapshot>` を共有するが、スロット（`Vec` の
/// 添字）は参照ごとに別に保つ（`sql::relation::BindingScope` の `relation` 添字と
/// 対応する）。
pub struct MultiRelationSnapshot {
    snapshots: Vec<Arc<RelationSnapshot>>,
    key: TableGenerationKey,
}

impl MultiRelationSnapshot {
    /// スロット順のスナップショット参照。
    pub fn snapshots(&self) -> &[Arc<RelationSnapshot>] {
        &self.snapshots
    }

    pub fn generation_key(&self) -> &TableGenerationKey {
        &self.key
    }
}

/// [`RelationSnapshot`] のテーブル単位世代整合キャッシュ（[`GenerationKeyedCache`]
/// の具体化）。`EngineCore` への保持・結線は、`INNER JOIN`（Issue #925）でも
/// 見送っている（モジュール冒頭のドキュメント参照。理由: 結合には列の値が
/// 必要でスナップショットだけでは完結しないため）。キャッシュによる最適化は
/// 後続の検討事項のまま。
pub type RelationSnapshotCache = GenerationKeyedCache<RelationSnapshot>;

/// 複数テーブルの RLS 可視スナップショットを、同一 `read_txn`・同一 `ctx` から**独立に**解決する
/// （SQL-28・RLS-10）。
///
/// 1. 参照数の上限（[`MAX_TABLE_REFS`]）を検証する
/// 2. 行を走査する前に全テーブルの世代を [`TableGenerationKey::capture`] で確定する
///    （キャッシュヒット判定・整合性判定の唯一の世代源泉）
/// 3. 各要素の `table_ref.table()`（世代キーの元）と `schema.name`（実走査対象）の一致を検証する。
///    不一致は `Internal` で fail-closed（別テーブルの内容が誤った世代キーでキャッシュされ、
///    RLS 可視集合が汚染されるため）
/// 4. テーブルごとにキャッシュ（[`RelationSnapshotCache`]）を単一テーブル鍵で引き、ミスした
///    テーブルだけ走査・構築して `insert` する
/// 5. 自己結合（同じテーブル名の複数参照）は同じ `Arc` を共有する
///
/// `ctx` はサーバー側で導出済みのものだけを受け取る（クライアント指定の値を受ける引数は無い。
/// 呼び出し元の責務）。`cache` が `Some((storage, cache))` のときだけキャッシュを使い、`storage` は
/// 世代の再読取専用。`None` は `read_txn` だけで完結する（`execute_aggregate` と同じ形）。
pub fn resolve_relation_snapshots(
    read_txn: &impl crate::storage::read_source::ReadSource,
    ctx: &PolicyContext,
    relations: &[(TableRef, &TableSchema)],
    cache: Option<(&crate::storage::Storage, &RelationSnapshotCache)>,
) -> Result<MultiRelationSnapshot, SqlSurfaceError> {
    // 書き込みトランザクション由来（自トランザクションの未 commit 変更を読む経路。
    // Issue #1179）ではテーブル世代キーのキャッシュを一切使わない（未 commit の
    // 内容から作ったエントリを共有しない。`storage::read_source` モジュールドキュメント
    // 「キャッシュの構造的ゲート」参照）。
    let cache = if read_txn.snapshot().is_some() {
        cache
    } else {
        None
    };
    if relations.is_empty() {
        return Err(SqlSurfaceError::payload_too_large(
            "at least one table reference is required",
        ));
    }
    if relations.len() > MAX_TABLE_REFS {
        return Err(SqlSurfaceError::payload_too_large(format!(
            "too many table references: {} (max {MAX_TABLE_REFS})",
            relations.len()
        )));
    }

    let table_names: Vec<&str> = relations.iter().map(|(r, _)| r.table()).collect();
    let key = TableGenerationKey::capture(read_txn, ctx.clone(), &table_names)
        .map_err(catalog_internal)?;

    // テーブル名 → 解決済みスナップショットのキャッシュ（自己結合での Arc 共有用）。
    let mut resolved: Vec<(String, Arc<RelationSnapshot>)> = Vec::new();
    let mut snapshots = Vec::with_capacity(relations.len());
    for (table_ref, schema) in relations {
        // 呼び出し元が `(TableRef, &TableSchema)` を取り違えて渡すと、世代キー
        // （`table_ref.table()` 由来）と実走査対象（`schema.name` 由来の行テーブル）
        // が食い違ったまま構築・キャッシュ登録されてしまう（誤ったテーブルの
        // `RelationSnapshot` が別テーブルの世代キーでキャッシュされ、以降の書き込みが
        // 無効化しない stale キャッシュとなり RLS 可視集合を汚染する）。fail-closed に
        // プログラム的検証を行う（`.claude/rules/security.md` テナント境界・fail-closed）。
        // 直下の重複排除ショートカットより **前** に検証すること: 自己結合等で同一
        // テーブル名を複数回参照する要素があると、ショートカットが先にあった場合
        // 2 件目以降がこの検証を経ずに `Ok` になってしまう。
        if table_ref.table() != schema.name {
            return Err(SqlSurfaceError::Internal {
                detail: "relation snapshot table reference mismatch".to_string(),
            });
        }

        if let Some((_, existing)) = resolved.iter().find(|(name, _)| name == table_ref.table()) {
            snapshots.push(Arc::clone(existing));
            continue;
        }

        let single_key = TableGenerationKey::capture(read_txn, ctx.clone(), &[table_ref.table()])
            .map_err(catalog_internal)?;
        let built_generation = crate::catalog::table_generation_in_txn(read_txn, table_ref.table())
            .map_err(catalog_internal)?;

        let snapshot = if let Some((storage, cache)) = cache {
            if let Some(hit) = cache.lookup(
                storage,
                crate::storage::read_source::require_snapshot(read_txn)?,
                ctx,
                &single_key,
            ) {
                hit
            } else {
                let built = RelationSnapshot::build(read_txn, schema, ctx, built_generation)?;
                cache.insert(storage, single_key, built)
            }
        } else {
            Arc::new(RelationSnapshot::build(
                read_txn,
                schema,
                ctx,
                built_generation,
            )?)
        };

        resolved.push((table_ref.table().to_string(), Arc::clone(&snapshot)));
        snapshots.push(snapshot);
    }

    Ok(MultiRelationSnapshot { snapshots, key })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{ColumnDef, ColumnType, TableSchema};
    use crate::recovery::required_op_id::OperationId;
    use crate::storage::{RowInput, Storage, Visibility};
    use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
    use redb::ReadableDatabase;

    fn ctx_with(tenant: &str, visibilities: Vec<Visibility>) -> PolicyContext {
        PolicyContext::with_visibilities(tenant, visibilities).expect("valid ctx")
    }

    fn create_table(storage: &Storage, name: &str) -> TableSchema {
        let schema = TableSchema::new(name, vec![ColumnDef::new("path", ColumnType::Text, false)]);
        storage.create_table(&schema).expect("create table");
        schema
    }

    /// テスト専用の行挿入ヘルパー（`sql::hnsw_hybrid` の `seed_row` と同じ流儀。
    /// `tenant::insert_row` が要求する `operation_id` はテストごとに一意な文字列で
    /// 満たす）。`table` は `create_table` と同じ単一 `TEXT NOT NULL` 列（`path`）
    /// のスキーマを前提とし、`row_codec::encode_scalar_columns` でその列に整合する
    /// metadata を組み立てる（PR #1104 レビュー対応で `RelationSnapshot::build` が
    /// `validate_scalar_columns` を通すようになったため、空 metadata は非
    /// nullable 列を持つスキーマと整合しない）。
    fn seed_row(storage: &Storage, table: &str, id: u64, tenant: &str, visibility: Visibility) {
        let c = PolicyContext::new(tenant).expect("valid tenant");
        let op_id = OperationId::parse(&format!("relation-snapshot-test-{tenant}-{table}-{id}"))
            .expect("valid operation_id");
        let schema = TableSchema::new(table, vec![ColumnDef::new("path", ColumnType::Text, false)]);
        let metadata = crate::row_codec::encode_scalar_columns(
            &schema,
            &[crate::row_codec::Value::Text(String::new())],
        )
        .expect("encode scalar columns");
        crate::tenant::insert_row(
            storage,
            table,
            &c,
            id,
            &RowInput {
                tenant_id: tenant,
                visibility,
                embedding: &[],
                metadata: &metadata,
            },
            &op_id,
        )
        .expect("seed row");
    }

    #[test]
    fn independent_visibility_per_table() {
        let path = unique_db_path("relation-snapshot-independent");
        let _cleanup = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        let schema_a = create_table(&storage, "a");
        let schema_b = create_table(&storage, "b");

        seed_row(&storage, "a", 1, "tenant-a", Visibility::Public);
        seed_row(&storage, "a", 2, "tenant-b", Visibility::Private);
        seed_row(&storage, "b", 1, "tenant-a", Visibility::Public);

        let public_ctx = ctx_with("tenant-a", vec![Visibility::Public]);
        let read_txn = storage.db().begin_read().unwrap();
        let relations = vec![
            (TableRef::new("a"), &schema_a),
            (TableRef::new("b"), &schema_b),
        ];
        let result =
            resolve_relation_snapshots(&read_txn, &public_ctx, &relations, None).expect("resolve");
        assert_eq!(result.snapshots().len(), 2);
        assert_eq!(
            result.snapshots()[0].visible_rows(),
            &[("tenant-a".to_string(), 1)]
        );
        assert_eq!(
            result.snapshots()[1].visible_rows(),
            &[("tenant-a".to_string(), 1)]
        );
    }

    #[test]
    fn self_join_shares_arc_with_two_slots() {
        let path = unique_db_path("relation-snapshot-self-join");
        let _cleanup = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        let schema = create_table(&storage, "a");
        let c = ctx_with("tenant-a", vec![Visibility::Public]);

        let cache = RelationSnapshotCache::new(crate::arena::MAX_ARENA_TOTAL_BYTES);
        let read_txn = storage.db().begin_read().unwrap();
        let relations = vec![
            (TableRef::with_alias("a", "x"), &schema),
            (TableRef::with_alias("a", "y"), &schema),
        ];
        let result =
            resolve_relation_snapshots(&read_txn, &c, &relations, Some((&storage, &cache)))
                .expect("resolve");
        assert_eq!(result.snapshots().len(), 2);
        assert!(Arc::ptr_eq(&result.snapshots()[0], &result.snapshots()[1]));
    }

    #[test]
    fn empty_row_table_is_empty_snapshot() {
        let path = unique_db_path("relation-snapshot-empty");
        let _cleanup = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        let schema = create_table(&storage, "a");
        let c = ctx_with("tenant-a", vec![Visibility::Public]);
        let read_txn = storage.db().begin_read().unwrap();
        let relations = vec![(TableRef::new("a"), &schema)];
        let result = resolve_relation_snapshots(&read_txn, &c, &relations, None).expect("resolve");
        assert!(result.snapshots()[0].visible_rows().is_empty());
    }

    #[test]
    fn cache_hit_and_miss_yield_same_result() {
        let path = unique_db_path("relation-snapshot-cache");
        let _cleanup = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        let schema = create_table(&storage, "a");
        seed_row(&storage, "a", 1, "tenant-a", Visibility::Public);
        let c = ctx_with("tenant-a", vec![Visibility::Public]);
        let cache = RelationSnapshotCache::new(crate::arena::MAX_ARENA_TOTAL_BYTES);
        let relations = vec![(TableRef::new("a"), &schema)];

        let read_txn1 = storage.db().begin_read().unwrap();
        let miss = resolve_relation_snapshots(&read_txn1, &c, &relations, Some((&storage, &cache)))
            .expect("resolve miss");

        let read_txn2 = storage.db().begin_read().unwrap();
        let hit = resolve_relation_snapshots(&read_txn2, &c, &relations, Some((&storage, &cache)))
            .expect("resolve hit");

        assert_eq!(
            miss.snapshots()[0].visible_rows(),
            hit.snapshots()[0].visible_rows()
        );
    }

    #[test]
    fn rejects_too_many_relations() {
        let path = unique_db_path("relation-snapshot-too-many");
        let _cleanup = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        let schema = create_table(&storage, "a");
        let c = ctx_with("tenant-a", vec![Visibility::Public]);
        let read_txn = storage.db().begin_read().unwrap();
        let relations: Vec<(TableRef, &TableSchema)> = (0..(MAX_TABLE_REFS + 1))
            .map(|_| (TableRef::new("a"), &schema))
            .collect();
        assert!(resolve_relation_snapshots(&read_txn, &c, &relations, None).is_err());
    }

    #[test]
    fn rejects_empty_relations() {
        let path = unique_db_path("relation-snapshot-empty-relations");
        let _cleanup = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        let c = ctx_with("tenant-a", vec![Visibility::Public]);
        let read_txn = storage.db().begin_read().unwrap();
        let relations: Vec<(TableRef, &TableSchema)> = Vec::new();
        assert!(resolve_relation_snapshots(&read_txn, &c, &relations, None).is_err());
    }

    /// 取り違え検証は先頭要素でも検出する。
    #[test]
    fn rejects_mismatched_schema_in_first_slot() {
        let path = unique_db_path("relation-snapshot-mismatch-first");
        let _cleanup = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        let schema_a = create_table(&storage, "a");
        let _schema_b = create_table(&storage, "b");
        let c = ctx_with("tenant-a", vec![Visibility::Public]);
        let read_txn = storage.db().begin_read().unwrap();
        // `TableRef::new("a")` に対して意図的に `b` のスキーマを渡す（呼び出し元の
        // 取り違えを模す）。
        let relations = vec![(TableRef::new("a"), &_schema_b)];
        let err = resolve_relation_snapshots(&read_txn, &c, &relations, None)
            .err()
            .expect("must reject");
        assert!(
            matches!(err, SqlSurfaceError::Internal { .. }),
            "expected Internal, got {err:?}"
        );
        let _ = schema_a;
    }

    /// 同一テーブル名を複数回参照する要素（自己結合の別名違い）でも、2 件目が重複排除
    /// ショートカットで取り違え検証を素通りしない。`relations` は
    /// `[(TableRef::with_alias("a","x"), &schema_a), (TableRef::with_alias("a","y"), &schema_b)]`
    /// で、2 件目の `table_ref.table() == "a"` に `schema_b`（`name == "b"`）が渡されるため
    /// 取り違えとして拒否される。
    #[test]
    fn rejects_mismatched_schema_after_duplicate_table_name() {
        let path = unique_db_path("relation-snapshot-mismatch-dup");
        let _cleanup = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        let schema_a = create_table(&storage, "a");
        let schema_b = create_table(&storage, "b");
        let c = ctx_with("tenant-a", vec![Visibility::Public]);
        let read_txn = storage.db().begin_read().unwrap();
        let relations = vec![
            (TableRef::with_alias("a", "x"), &schema_a),
            (TableRef::with_alias("a", "y"), &schema_b),
        ];
        let err = resolve_relation_snapshots(&read_txn, &c, &relations, None)
            .err()
            .expect("must reject");
        assert!(
            matches!(err, SqlSurfaceError::Internal { .. }),
            "expected Internal, got {err:?}"
        );
    }

    /// `sql::aggregate` の `write_row_raw` と同じ流儀（`tenant::insert_row` の
    /// 検証を経由せず行テーブルへ直接バイト列を書き込む。破損行を作る検証専用
    /// ヘルパー）。
    fn write_row_raw(storage: &Storage, table_name: &str, tenant_id: &str, id: u64, buf: &[u8]) {
        let write_txn = storage.db().begin_write().expect("begin_write");
        {
            let mut table = write_txn
                .open_table(catalog::user_rows_table_def(
                    &catalog::user_rows_table_name(table_name),
                ))
                .expect("open row table");
            table.insert((tenant_id, id), buf).expect("insert row");
        }
        storage::bump_generation_and_commit(write_txn).expect("commit");
    }

    /// `RelationSnapshot::build` は dim・metadata の枠検証に加え、列単位のスカラーペイロード検証
    /// （`row_codec::validate_scalar_columns`）を経る。枠は正しいが `TEXT` 列に不正 UTF-8 を含む
    /// 破損行は fail-closed になる。`sql::aggregate` の同種テスト
    /// （`count_star_still_fails_closed_on_corrupted_metadata_with_no_scalar_reference`）と同じ
    /// 破損手順（末尾バイトを不正 UTF-8 の単独継続バイトへ書き換え）で固定する。
    #[test]
    fn build_fails_closed_on_row_with_corrupted_scalar_metadata() {
        let path = unique_db_path("relation-snapshot-corrupt-metadata");
        let _cleanup = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        let schema = TableSchema::new(
            "docs",
            vec![crate::catalog::ColumnDef::new(
                "body",
                ColumnType::Text,
                false,
            )],
        );
        storage.create_table(&schema).expect("create table");

        let mut metadata = crate::row_codec::encode_scalar_columns(
            &schema,
            &[crate::row_codec::Value::Text("hello".to_string())],
        )
        .expect("encode scalar columns");
        // presence タグ・長さフィールドはそのまま、値バイト列の末尾のみ不正
        // UTF-8（単独継続バイト）へ書き換える。
        let corrupt_offset = metadata.len() - 1;
        metadata[corrupt_offset] = 0x80;

        let buf = storage::encode_row(&RowInput {
            tenant_id: "tenant-a",
            visibility: Visibility::Public,
            embedding: &[],
            metadata: &metadata,
        })
        .expect("encode row");
        write_row_raw(&storage, "docs", "tenant-a", 1, &buf);

        let ctx = ctx_with("tenant-a", vec![Visibility::Public]);
        let read_txn = storage.db().begin_read().expect("begin_read");
        let err = RelationSnapshot::build(&read_txn, &schema, &ctx, 0)
            .err()
            .expect("must fail closed on corrupted scalar metadata");
        assert!(
            matches!(err, SqlSurfaceError::Internal { .. }),
            "expected Internal, got {err:?}"
        );
    }

    /// `approx_heap_bytes` は `String`／`Vec` の管理領域・確保容量を含む。`len()` 基準の見積りより
    /// 必ず大きく、`(String, u64)` タプル 1 つ分以上という保守的な下限を満たすことを固定する。
    #[test]
    fn approx_heap_bytes_accounts_for_string_and_vec_capacity_overhead() {
        let path = unique_db_path("relation-snapshot-heap-bytes");
        let _cleanup = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        let schema = create_table(&storage, "a");
        const ROW_COUNT: u64 = 50;
        for id in 0..ROW_COUNT {
            seed_row(&storage, "a", id, "t", Visibility::Public);
        }
        let ctx = ctx_with("t", vec![Visibility::Public]);
        let read_txn = storage.db().begin_read().expect("begin_read");
        let snapshot = RelationSnapshot::build(&read_txn, &schema, &ctx, 0).expect("build");
        assert_eq!(snapshot.visible_rows().len(), ROW_COUNT as usize);

        let naive_estimate: usize = snapshot
            .visible_rows()
            .iter()
            .map(|(tenant, _)| tenant.len().saturating_add(std::mem::size_of::<u64>()))
            .fold(0usize, |acc, n| acc.saturating_add(n));
        let actual = snapshot.approx_heap_bytes();

        assert!(
            actual > naive_estimate,
            "approx_heap_bytes must account for String/Vec management overhead \
             (management overhead), not just raw tenant id byte lengths: \
             naive={naive_estimate} actual={actual}"
        );
        // 保守的な下限: 少なくとも各行 1 つ分の `(String, u64)` タプルサイズは
        // 計上されている。
        assert!(
            actual >= (ROW_COUNT as usize).saturating_mul(std::mem::size_of::<(String, u64)>()),
            "approx_heap_bytes must be at least rows * size_of::<(String, u64)>(): actual={actual}"
        );
    }
}
