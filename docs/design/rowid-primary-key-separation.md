# ADR: 物理 rowid と PRIMARY KEY の分離（Issue #2192）

- ステータス: Accepted（設計記録。後続 #2193〜#2196 で実装する）
- 対応 Issue: #2192（親 #1710。後続 #2193・#2194・#2195・#2196。さらに後続 #2197・#2199・#2200・
  #1706・#1693・#1696）
- 関連ポインタ: `docs/spec/04-behavior/data-model.md`（TABLE-12・TABLE-16・TABLE-23・TABLE-24）・
  `docs/spec/04-behavior/recovery.md`（RECOVER-10・RECOVER-11・RECOVER-12）・RLS-9・RLS-10・
  SEARCH-1・SQL-4・SQL-32。spec 本文は転記しない。契約は spec を正とし、本書では再掲しない
  （[spec-confidentiality](../../.claude/rules/spec-confidentiality.md)）
- 関連コード: `crates/engine/src/storage.rs`（`RowStoreTableDef`・`RowCursor`・`decode_row`）・
  `catalog.rs`（`user_rows_table_name`・`UserRowsTableDef`・`CATALOG_FORMAT_VERSION_*`）・
  `row_codec.rs`・`constraint.rs`・`constraint/unique_index.rs`・`key_index.rs`・`arena.rs`・
  `kernel.rs`・`hnsw.rs`・`gpu_batch.rs`・`sparse.rs`・`hybrid.rs`・`rerank.rs`・
  `recovery/ledger.rs`・`recovery/content_hash.rs`・`recovery/partitioned_job.rs`・
  `tenant/partitioned_dml.rs`・`sql/visible_cache.rs`・`sql/aggregate.rs`・`sql/scalar_index.rs`
- 検証コード: なし（本 Issue は設計記録のみ。コードは変更しない）

## 1. 背景・目的

現状、行ストアの物理キーは `(tenant_id, id)` で、`id` は利用者が指定する u64 の予約列である。
宣言 PRIMARY KEY は `id` に**追加される**一意性制約にすぎない（[sql-primary-key.md](sql-primary-key.md)）。
親 #1710 は、行ストアの物理キーと利用者定義 PK の関係を見直す破壊的変更である
（ポインタ: TABLE-23・TABLE-16）。後続 #2193〜#2196 が判断の揺れなく進むよう、
実装前に次の 6 点を整理する。具体的な契約は spec のポインタを正とし、本書には記載しない。

1. 物理キー形式と rowid の採番・非公開性・再利用禁止
2. PK 一意索引の格納形式と PK なし表の扱い
3. 行識別子を参照する全構造の移行先
4. kNN・`ORDER BY` の同点順序の置き換え先
5. 既存 DB の移行手順・後方互換・ロールバック不可の範囲
6. 影響を受ける `docs/design/*` の一覧

## 2. 公開コードの現状（設計の前提）

| 事項 | 現状 | 所在 |
| ---- | ---- | ---- |
| 行ストアのキー | redb キー型 `(&str, u64)` = `(tenant_id, id)`。表軸は redb テーブル名 `user_rows/{table}`。旧 `id` 単独キーの DB は `IncompatibleRowKeyFormat` で拒否 | `storage.rs`・`catalog.rs` |
| `id` の保持 | 行値に格納せずキーから復元（`decode_row(id, buf)`）。型付き列は `row_codec` が metadata 内に符号化 | `storage.rs`・`row_codec.rs` |
| 旧 Rust API 行ストア | `rows`（`ROWS_TABLE`）はカタログ外で同じキー型 | `storage.rs`・`recovery/commit_boundary.rs` |
| PK・UNIQUE | 永続一意索引 `user_uniq/{table}`（正引き・逆引き）で検査。カタログは版付きテキストで、`pk:` 行欠落 = `id` 暗黙 PK | `constraint.rs`・`unique-index.md` |
| FK | `key_index/{table}/{name}` = `(tenant, key_bytes, row_id)`。FK が `id` を参照する場合は物理 id を子列型へ変換（`parent_id_key_bytes`） | `key_index.rs` |
| u64 を `id` 値として直解釈する高速経路 | Fast tier の `COUNT/SUM/MIN/MAX(id)`、スカラー索引の `id` 単純比較の候補削減、FK→`id`、`WHERE id = n`・`ON CONFLICT (id)`・NoSQL `where {"id": n}` の点アドレス | `sql/visible_cache.rs`・`sql/aggregate.rs`・`sql/scalar_index.rs`・`tenant.rs` |
| 検索系の識別と同点順序 | arena・HNSW・GPU バッチ・疎索引・RRF・rerank は u64 id で行を識別し「スコア降順・同点は id 昇順」の安定ソート（`check_sort_determinism.sh` で機械確認） | `arena.rs`・`kernel.rs`・`hnsw.rs`・`gpu_batch.rs`・`sparse.rs`・`hybrid.rs`・`rerank.rs` |
| 台帳 | キー `(tenant, table, operation_id)`、値は内容照合ハッシュ。材料にクライアント送信の `id` が入る | `recovery/ledger.rs`・`recovery/content_hash.rs` |
| 分割実行 DML | カーソルは物理キー `(tenant, id)` の u64（下端排他）で、永続ジョブ状態に入る | `recovery/partitioned_job.rs`・`tenant/partitioned_dml.rs` |
| matview・一時表 | matview 実体は `(context_key, u64)`。一時表は独立 in-memory `Storage`（同一物理レイアウト） | `catalog/materialized.rs`・`sql/temp_rows.rs` |

## 3. 決定

決定は本リポの実装判断（D1〜D11）として記す。根拠の spec は ID ポインタで示す。

### D1 識別子の分離方針

行の内部参照と利用者に見える列値の分離方針、およびその型表現は、公開境界の注記のとおり
本書に記載しない。契約は spec のポインタ（TABLE-23・TABLE-16）を正とし、sub-issue #2193 が確定する。

### D2 物理キー形式

物理キー形式と移行時の扱いは、公開境界の注記のとおり本書に記載しない。
契約は spec のポインタ（TABLE-23・TABLE-12）を正とし、sub-issue #2193 が確定する。

### D3 行識別モード（カタログ属性）

行識別の方式（採番方式・`id` の格納方法・既存表の切替時期）に関する新規契約は、公開境界の
注記のとおり本書に記載しない。契約は spec のポインタ（TABLE-23・TABLE-16・TABLE-24）を正とし、
sub-issue #2193 が確定する。

却下案 A（#2193 で全表を一斉に切替）: 索引・高速経路・台帳の対応（#2194〜#2196）が揃う前に
中間状態で整合性が崩れるため採らず、各 sub-PR を挙動不変（既存 crash-test 緑）で出す段階導入を採る。

公開境界の注記: 利用者定義 PK と物理 rowid の分離に関する新規契約の詳細（採番・PK 索引・PK なし表・
同点順序・既存 DB の移行契約）は、README「実装方針（要点）」で公開済みの範囲を超えるため、
リポジトリ管理者の承認記録が得られるまで本書には記載せず、ポインタ表記に留める。

### D4〜D7 採番・非公開性・PK の格納・PK なし表

詳細は本書に記載しない（上記の公開境界の注記）。契約は次の spec ポインタを正とし、実装は
sub-issue #2193〜#2195 が spec に従って確定する。

- 採番・再利用禁止・枯渇時の扱い: `docs/spec/04-behavior/data-model.md` TABLE-23・TABLE-12
- rowid の非公開性: TABLE-23
- PK の格納・PK なし表の扱い: TABLE-16・TABLE-23

### D8 行識別子の移行先

行識別子を参照する各構造の移行先の詳細は本書に記載しない（公開境界の注記）。契約はポインタを正とし、
担当 sub-issue が spec に従って確定する。

| 参照箇所（§2 の現状に対応） | 担当 | ポインタ |
| -------------------------- | ---- | -------- |
| 永続一意索引・FK 用 `key_index`・スカラー二次索引 | #2194 | TABLE-16・TABLE-23 |
| ベクトル arena・HNSW・GPU バッチ・疎索引・RRF・rerank・可視キャッシュ・Fast tier 高速経路 | #2195 | TABLE-23・SEARCH-1 |
| `operation_id` 台帳・`content_hash`・分割実行 DML カーソル | #2196 | RECOVER-10・SQL-32 |
| 一時表・旧 `rows` 表（Rust API 専用・カタログ外） | #2193 | TABLE-23 |
| matview 実体 | 対象外 | なし |

### D9 同点順序

詳細は本書に記載しない（上記の公開境界の注記）。「識別」と「順序キー」の分離方針と各表状態での
順序キーは、ポインタ（TABLE-23・SEARCH-1・SQL-4）を正とし、#2195 が確定する。不変条件
「安定ソート・`sort_unstable_by` 不使用」（`check_sort_determinism.sh`、
[rrf-tie-break-determinism.md](rrf-tie-break-determinism.md)）は維持する。

### D10 既存 DB の移行・後方互換・ロールバック不可範囲

詳細は本書に記載しない（上記の公開境界の注記）。移行契約・値域の扱い・旧バイナリの扱い・
ロールバック不可の境界は、ポインタ（TABLE-23・TABLE-24・RECOVER-10〜RECOVER-12）を正とし、
sub-issue #2200 が spec に従って確定し、運用文書化する。

### D11 テナント境界

採番状態・索引・順位表はすべてサーバー導出テナントで名前空間化し、一意性判定の母集合とエラーの
固定文言は現行契約（[sql-primary-key.md](sql-primary-key.md)・[unique-index.md](unique-index.md)）
を維持する（ポインタ: RLS-9・RLS-10）。

## 4. 影響を受ける `docs/design` 一覧

改訂は各 sub-issue で行う（本 Issue では既存 ADR を変更しない）。

| 区分 | 文書 | 担当 |
| ---- | ---- | ---- |
| PK・一意性・FK | [sql-primary-key.md](sql-primary-key.md)・[alter-table-primary-key.md](alter-table-primary-key.md)・[unique-index.md](unique-index.md)・[unique-constraint.md](unique-constraint.md)・[alter-table-unique-constraint.md](alter-table-unique-constraint.md)・[foreign-key.md](foreign-key.md)・[alter-table-foreign-key-constraint.md](alter-table-foreign-key-constraint.md) | #2193・#2194 |
| 二次索引 | [scalar-secondary-index.md](scalar-secondary-index.md)・[scalar-index-prune.md](scalar-index-prune.md)・[scalar-index-mask-search.md](scalar-index-mask-search.md)・[partial-index.md](partial-index.md)・[expression-index.md](expression-index.md) | #2194 |
| 検索・キャッシュ | [visible-bitmap-cache.md](visible-bitmap-cache.md)・[sql-arena-generation-cache.md](sql-arena-generation-cache.md)・[knn-two-stage-topk.md](knn-two-stage-topk.md)・[hnsw-index.md](hnsw-index.md)・[hnsw-search.md](hnsw-search.md)・[hnsw-graph-construction.md](hnsw-graph-construction.md)・[gpu-batch-topk.md](gpu-batch-topk.md)・[sparse-inverted-index.md](sparse-inverted-index.md)・[rrf-tie-break-determinism.md](rrf-tie-break-determinism.md) | #2195 |
| 台帳・分割実行 | [operation-id-ledger.md](operation-id-ledger.md)・[multi-row-dml-operation-id.md](multi-row-dml-operation-id.md)・[partitioned-dml.md](partitioned-dml.md) | #2196 |
| DML・表面 | [sql-upsert.md](sql-upsert.md)・[nosql-update-delete-mapping.md](nosql-update-delete-mapping.md)・[nosql-insert-mapping.md](nosql-insert-mapping.md)・[create-view.md](create-view.md)（ビュー書き込みの基表行特定） | #2197・#2199 |
| 表のライフサイクル | [drop-table.md](drop-table.md)（カウンタ削除）・[truncate-table.md](truncate-table.md)・[temp-table.md](temp-table.md) | #2193 |

実装時は `git grep -l '(tenant_id, id)\|同点は id 昇順\|物理キー' docs/design` で漏れを再確認する。

## 5. 後続 sub-issue の前提

各 sub-issue の契約詳細は spec のポインタ（§3 の各節）を正とし、本書は担当の割り当てだけを記す。

- **#2193**: D1・D2・D3・公開 API 棚卸し。挙動不変で crash-test 群が通ることが前提
- **#2194**: D8 の索引・FK 項。`23503`／`23505` の既存契約が不変であること
- **#2195**: D8 の検索系項と D9。既存の結果が完全一致すること、Recall 層 A の再計測
- **#2196**: D8 の台帳・分割実行 DML 項。再送判定の既存契約が不変であること
- 前方ポインタのみ: #2197／#2199、#2200（移行）、#1706、#1693／#1696（ポインタ: TABLE-24）

## 6. セキュリティ・未決事項

セキュリティ上の要点: 内部識別子の非露出の契約は spec のポインタ（TABLE-23）を正とする。
テナント境界と fail-closed のエラー契約を維持する（ポインタ: RLS-9・RLS-10）。

未決・確認事項は各 sub-issue が spec に従って確定する。管理者の承認が得られた時点で、承認済みの
範囲を spec 側の「公開境界」記録と合わせて本書へ反映する。

## 7. Issue #2193 実装記録（第 1 段: 物理キーの型と採番器）

ADR §3 の D1・D2・D3 と、§4「表のライフサイクル」の項、D8 の一時表・旧 `rows` 表の項を挙動不変で実装した。
契約の詳細は公開境界の注記のとおり本書に記載せず、spec のポインタ（TABLE-23。関連: TABLE-12・TABLE-16・RLS-9・RLS-10）を正とする。

- **`RowId`（`storage::rowid`）**: 行ストアの物理キーの要素を `pub(crate)` の newtype として区別する。`Display` を実装しない。
  物理キーの組み立て・分解は `row_key`／`split_row_key` に集約した（`storage.rs`・`txn.rs`・`tenant.rs`）。
- **行識別方式（`catalog::RowIdentity`）**: カタログ属性。永続化形式・互換性の詳細は記載しない（ポインタ: TABLE-23）。
- **採番器（`catalog::rowid_alloc`）**: 実装は `crates/engine/src/catalog/rowid_alloc.rs`。契約の詳細は記載しない（ポインタ: TABLE-23）。
- **ゲート**: 採番方式の表は、後続 sub-issue の対応が揃うまで DML・読み取りを固定文言（値を含まない）で拒否する。
- **非露出の回帰テスト**: `tests/table23_rowid_storage.rs`、`catalog/rowid_gate_tests.rs`。

### 公開 API 棚卸し（§5 の #2193 成果物）

| API | 本 PR での扱い | 後続担当 |
| --- | --- | --- |
| `tenant::insert_row`／`insert_rows`／`insert_typed_row`／`update_row`／`delete_row` の `id` | 従来方式の `id` 列値として不変（内部で `RowId` へ変換） | #2197 |
| `Storage::put`／`put_batch`／`get`、`txn::WriteTxn::put`（旧 `rows` 表） | 恒久的に従来方式（rowid = 呼び出し元 `id`。Rust API 専用でカタログ外） | なし |
| `storage::Row.id`・`catalog::StorageRow` | `id` 列値（従来方式で rowid と恒等）。core API スナップショット不変 | #2197 |
| `Storage::get_row_from_table`・`scan_table_page`・`RowCursor (String, u64)` | 従来方式のみ受理。採番方式の表は拒否（カーソルに rowid を出さない） | #2197（不透明カーソル化の要否） |
| `StorageError::NotFound(u64)`・`CatalogError::RowNotFound(u64)` の文面 | 従来方式では利用者 `id`。採番方式の表へは到達しない（ゲート） | #2197 |
| `SearchHit` 等の検索結果 id | 不変 | #2195 |
| NoSQL `where.id`・SQL `WHERE id = n`・`ON CONFLICT (id)` | 不変 | #2197／#2199 |
| 分割実行 DML のカーソル | 不変 | #2196 |

未移行モジュール（`constraint.rs`・`key_index.rs`・`column_rewrite.rs`・`sql/*`・`arena.rs`・`rls.rs`・`recovery/ledger.rs`
等）は `user_rows` のキーの `u64` を従来どおり直接扱う。これらは担当 sub-issue（#2194〜#2196）が `RowId` へ移す。

## 8. Issue #2195 実装記録（第 2 段: 検索系の行参照）

挙動不変の型レベル移行。契約本文は spec のポインタ（TABLE-23・SEARCH-1・SQL-4）を正とし、ここには書かない。

- 境界関数: `storage::rowid::hit_id_for_response(RowId) -> u64`。検索結果・集計の応答 `id` へ rowid を詰める**唯一の地点**。現状は `legacy_id()` へ委譲し、#2197 が主キー列値を返す実装へ差し替える。
- 同点順序（D9）: 新設 `search_order`（crate 内部）に `TieKey`・`tie_key_for`・`cmp_score_desc_then_tie` を置いた。kernel の Top-k ヒープと結果整列がこれを経由する。従来方式の表では順序キー＝rowid の生値で、移行前と順序は完全に一致する。他モジュール（HNSW・GPU バッチ・疎索引・hybrid／RRF・rerank・parallel_search）の同点比較の集約は未着手（後続）。
- arena: 格納は `Vec<u64>` のまま（方針 A）。`push_row` は `RowId` を受け、`row_id(slot)`／`row_ids()`（crate 内部）を追加した。公開 `ids()` は互換ビューとして残す（撤去は #2197。`scalar_index.rs`・`expression_key_index.rs`〔#2194〕と wire-server の bench が使うため）。方針 B（`Vec<RowId>` 化）は同時に壊れる範囲が広いため採らない。
- 結果 → 行解決: `core.rs`（`resolve_slot_hits`）・`batch_search.rs`・`sql/exec.rs`（投影・WHERE 式評価）・`sql/hnsw_cache.rs`（ノード写像）・`sql/aggregate.rs`／`sql/group_by.rs` の `id` 取得は `arena.row_id(slot)` を通す。
- ゲート: 採番方式の表は kNN SQL・EXPLAIN 付き kNN・Rust API の `search` が拒否されることを `catalog/rowid_gate_tests.rs` で固定した。
- 永続化: 検索系の構造はいずれもメモリ上のみで、オンディスク形式・カタログ版の変更はない。
- 回帰ガード: `tests/table23_search_rowid.rs`（同点を含む kNN の `id` 昇順）。`cargo test --workspace` は全件通過（12414 件）。
- 未検証: Recall 層 B の再計測（閾値は非公開環境変数が必要なためオーナーが `recall.yml` で再計測）・GPU 実機の同一性。

## 9. Issue #2194 実装記録（第 2 段: 索引・FK の行参照）

ADR §3 の D8「永続一意索引・FK 用 `key_index`」の項を挙動不変で実装した。契約の詳細は本書に記載せず、
spec のポインタ（TABLE-23・TABLE-16。関連: RLS-9・RLS-10）を正とする。

- **型の境界だけを変えた**: 索引が持つ「行への参照」を `RowId` で扱う。対象は `constraint/unique_index.rs`（正引き値・逆引き
  サブキー・バックフィル・stale 判定）、`key_index.rs`（`sync_rows_in_txn`・`clear_tenant_in_txn`・バックフィル）、
  `constraint.rs` の入口（検査・後片付け・参照アクションの対象行）、`sql/pk_point.rs` の locator。行テーブルのキーは
  `row_key`／`split_row_key` を通して読む。
- **永続バイト列は変えない**: 索引へ書く行参照の `u64` は `RowId::to_index_raw`／`from_index_raw` を通り、従来方式の表では
  従来の `id` と同一のバイト列になる。このため `unique_index::FORMAT_VERSION`・カタログの版は据え置き、再オープンで
  マーカーは無効にならず再構築も起きない（バイト列の golden テストと再オープンの結合テストで固定）。
- **FK の `id` 参照の解決を 2 か所に集約した**（`constraint.rs`）: 参照先の `id` 値から親行の物理キーを得る
  `parent_row_key_by_id_value` と、削除された親行の rowid から失われた `id` 値を得る `referenced_id_value_of_removed_row`。
  採番方式の親は実行時には固定文言（`0A000`）で拒否する。DDL 段（`resolve_foreign_key_target`）は Issue #3178 で改め、採番方式の親の `id` を宣言した列として扱い列参照の検証へ流す（[foreign-key.md](foreign-key.md) D24）。
- **ゲートは維持した**: 採番方式の表の DML は開放しない（外すのは #2195〜#2197 が揃った後）。
- **検査順序・テナント境界は不変**: `enforce_row_constraints_impl` と `enforce_referencing_rows_in_txn` の順序、および
  `(tenant, ..)` の範囲は変えていない（RLS-9・RLS-10）。`23503`／`23505` の SQLSTATE・文面も変わらない。
- **スカラー二次索引・式索引・部分索引は変更なし**: これらはメモリ上の派生索引で、行の参照に `SqlArenaSnapshot` のスロットを使い、
  行ストアの物理キーに触れない。`id_index`（利用者の `id` 列値の順序索引）はアリーナの ids の意味づけとあわせて #2195 が扱う。
- **残した境界**: 検索経路への出口（`visit` コールバックの `id`）、行の読み書き API の `id`、`UniqueKeyPlan::row_keys` の
  `id` 引数は従来方式の `id` のまま（`RowId::legacy_id` の呼び出し箇所が後続の作業一覧）。
- **テスト**: `tests/table23_index_rowid_reference.rs`、`constraint.rs`・`constraint/unique_index.rs`・`catalog/rowid_gate_tests.rs`
  の単体テスト（rowid とキー値が食い違うケース・採番方式の親の拒否を含む）。

## 10. Issue #2196 実装記録（第 4 段: 台帳・content_hash・分割実行カーソル）

挙動不変の型レベル移行。契約本文は spec のポインタ（TABLE-23・RECOVER-10〜12・SQL-32）を正とし、ここには書かない。

- 分割実行 DML のカーソルを `RowId` へ移した（`recovery/partitioned_job.rs`・`tenant/partitioned_dml.rs`）。永続のジョブ記録（v1／v2）は不変で、`RowId::{to,from}_job_cursor_raw`・`RowId::MIN`／`MAX` を入出口とした。§7 の棚卸し表「分割実行 DML のカーソル」の後続結果はこれ。
- `content_hash`: 行識別の材料は要求由来の `id`（主キー）値であり、物理 rowid を含めない契約をモジュール doc に明文化した。シグネチャ・バイト列は不変（golden を追加。変更前の実装から採取した値のまま固定）。
- `ledger.rs`: 台帳は行識別子を保持しないことを明記した（コード変更なし）。
- 互換テスト: `recovery/table23_ledger_compat_tests.rs` が台帳 v1／v2／v3 とジョブ記録 v1 の旧バイト列を注入し、再オープン後の再送判定が従来どおりであることを固定する。
- 残した境界: 適用段（`apply_predicate_*_in_txn`）への `legacy_id()` 変換と `DmlCandidate.id`。`UpsertHashTarget::RowId` は `ON CONFLICT (id)` を指す印で物理 rowid ではない（名前の整理は #2197／#2199）。採番方式の表のゲートは開けていない。
- 未検証: ローカルで未実行の CI ジョブは PR に記載する。

## 11. Issue #2199 実装記録（第 5 段: `id` の予約解除と PK なし表）

SQL 表層で新しく作る表から暗黙の `id` をなくした（ポインタ: TABLE-23。関連: TABLE-12・TABLE-16・RLS-9・RLS-10・
SQL-17・SQL-18・SQL-20・SQL-32）。契約の詳細は spec を正とし、ここには実装判断だけを記す。

- **新しい表の方式**: SQL の `CREATE TABLE`・`CREATE TEMP TABLE` は採番方式（`RowIdentity::Allocated`）の表を作る
  （`sql/ddl.rs` の `build_table_schema` 1 か所）。NoSQL 表層の `create_table`（`validate_create_table_tokens_with_implicit_id`
  経由。従来方式の検証・実行）・Rust API の `create_table`・既存の全表は従来方式のまま。`TableSchema::has_pseudo_id()` が
  「疑似列 `id` を持つ表か」の判定で、SQL 表層の `id` 解決・`SELECT *`・`INSERT` の `id` 必須検査・`SET`・`ON CONFLICT (id)` は
  すべてこの判定に従う。従来方式の表の挙動は変えない。
- **採番方式の表の書き込み**: `INSERT`（単一行・複数行・`ON CONFLICT`・`RETURNING`）・`COPY FROM` は、台帳照合・SEQUENCE 採番の後、
  行ストアを開く前に `rowid_alloc::allocate_in_txn` で行数分をまとめて払い出す（`tenant::allocate_rowids`）。`BoundInsert.id` は
  使われない固定値 0 で、内容照合ハッシュの材料は固定値 0（バッチは行の位置）。rowid は再送前に分からないため、再送判定は
  決定的に保たれる。単一行形 `WHERE id = <n>` の `UPDATE`／`DELETE` は、対象が採番方式の表と分かった時点で述語形へ戻す
  （`core.rs` の文解析・ビュー書き込みの書き換え）。述語形 DML・分割実行 DML は物理キーの `u64` で動くため変更なし。
- **読み取り**: `get_table_schema_in_txn`（SQL の relation 解決点）のゲートを外し、`SELECT *` は宣言した列だけを返す。宣言の無い
  `id`・`ctid` などは未定義列（`42703`）。kNN の結果は投影した列だけで作り、rowid を応答・エラーに出さない。同点順序は
  従来どおり rowid の昇順（`search_order`）。
- **ゲートを残した経路（`0A000` の固定文言）**: 利用者が行 id を指定する Rust API（`insert_typed_row`・`insert_row`・
  `update_row`・`delete_row`・`get_row_from_table`・`scan_table_page`・`VectorArena::build*` を使う `search`／`batch_search`）、
  NoSQL 表層の行 op（`wire-server/http/query/gate.rs` が実行前に拒否。後続 #2201）、ファイル形 INSERT（`path`／`body`
  は採番方式の表では通常の列で、行形 INSERT として束縛する）、採番方式の親への `id` 参照 FK の実行時の検査（DDL は
  Issue #3178 で受理済み。親の存在検査は #3179、連鎖・遅延検査は #3180 で対応済み）。主キーを持たない
  採番方式の親への列省略 FK は PG と同じ `42830`。
- **ALTER**: 採番方式の表でも `ALTER TABLE` の `id` 列そのもの（DROP／RENAME／TYPE／`ADD PRIMARY KEY (id)`）は構文段で
  従来どおり拒否する。採番方式の表の `id` 列への DROP／RENAME／ALTER COLUMN TYPE は #4209 で受理（下記）。ADD は #3800 で受理（従来方式・移行済みの表だけ実行段で `42601`。疑似列 `id` を隠す列を作らせない fail-closed の安全弁）。
  `ADD COLUMN` の `tenant_id`・`visibility` は RLS 内部列を隠す列を作らせないため、`check`・`constraint` は `CREATE TABLE` で再現できない列を ALTER 経由で作らせないため、いずれも構文段で `42601`。`CREATE TABLE` で宣言した `id` は通常の列。
- **DDL のゲート**: カタログ・制約・ALTER の内部処理は `require_table_schema_write_any_identity`（方式を問わない）を使い、
  id 指定の書き込み API だけが `require_table_schema_write`（ゲートあり）を使う。
- **テスト**: `tests/table23_no_implicit_id.rs`（PK なし表・`id` 列宣言・`SELECT *`・RETURNING・UPSERT・COPY・ビュー・マテビュー・
  FK・カーソル・テナント境界・従来方式の不変）、`catalog/rowid_gate_tests.rs`、wire-server の `wire_create_table.rs`
  （RowDescription）・`nosql_bigint_f64_exact_range.rs`（NoSQL の拒否）。疑似列 `id`・FK の `id` 参照・物理キー順序の契約を
  検証する既存の結合テストは、`src/test_util/legacy_table.rs`（従来方式の表作成）で表を作る形へ移した。
- **対象外**: 既存表の `id` の通常列への移行（#2200）・移行後の採番（#1696）・NoSQL の単一行アドレスと scan（#2201）・Rust API の
  行 API／検索 API の採番方式対応（#2197 の残り）・PK の値による同点順序・採番方式の表を基表とするビューの単一行形
  （`id` を宣言した基表は述語形へ戻る）・`INSERT` の列リスト省略形。

## 12. Issue #2200 実装記録（既存表の移行済みの印と一方向移行）

- **ポインタ**: TABLE-23（関連: TABLE-12・TABLE-16・RECOVER-10〜12・RLS-9・RLS-10・WIRE-13）。D10 が #2200 に割り当てた
  既存 DB の移行と運用文書化を実装した。
- **方式**: 移行は**カタログだけの変更**で、行・物理キー・索引・台帳は書き換えない。従来方式の表は `id` を行の値に持たず
  キーから復元するため、行の値を書き換えずに `id` を通常列へ移すと既存行がデコードできなくなる。そこで移行後も `id` は
  rowid の別名のまま（不変条件 rowid == `id`）とし、DML・検索・NoSQL・Rust API は従来方式と同じ経路を通す。このため
  `WHERE id = n`・`ON CONFLICT (id)` などの既存クエリの結果は構造上変わらない。
- **永続する印**: 行識別方式の第 3 の変種 `RowIdentity::MigratedId` を追加し、カタログ v15 の既存の `rowmode:` 行へ
  `rowmode:migrated` として書く（新しい版は作らない。`FK_BEARING_FORMAT_VERSIONS`・未知 mode の `CorruptSchema` はそのまま）。
  `has_pseudo_id`・`require_legacy_row_identity` は移行済みも従来方式として扱い、`is_allocated` は偽のまま。`rowmode:legacy`
  は従来どおり不正値。行 API・走査の読み取りゲート（v15 の先頭行判定）は `rowmode:migrated` を通す。
- **`id` の役割**: `TableSchema::migrated_id_role()` が宣言 PRIMARY KEY の有無から導出する（なし → `PrimaryKey`、`id` 以外の
  PK あり → `Unique`）。カタログに別の行は持たない。後続 #1698 以降の IDENTITY 化がこの印で対象を判定する。
- **ドライバ**: `catalog/legacy_id_migration.rs`。`Storage::open_with_durability` の末尾（一時表用の `open_with_backend` は
  対象外）で、読み取り txn が従来方式の候補（デコードできる表のみ）を辞書順に集め、候補が無ければ write txn を開かない。
  候補ごとに 1 つの write txn で、スキーマを再取得して従来方式のままかを再確認し、v15 で書き直して commit する。途中で
  クラッシュしても各表は移行済みか未移行のどちらかで、次回の open が残りを移す。壊れたカタログ項目は移行せず残し
  （アクセス時は従来どおり `CorruptSchema`）、redb の I/O エラーは open を失敗させる。エラー文面は固定文言。
- **作成経路は据え置き**: NoSQL・Rust API の `create_table` は従来方式のまま作り、次に開いたときに移行される（従来方式の
  カタログのバイト列 golden と #2201 前の契約を保つため）。
- **値域・型**: `id` の値域は u64、wire の型 OID は 1700 のまま（`BIGINT` へ狭めると OID と `i64::MAX` 超の既存 `id` の
  扱いが変わるため行わない）。
- **互換性**: 旧バイナリは `rowmode:migrated` を `CorruptSchema` で拒否する（fail-closed の一方向移行）。戻す場合は
  移行前のバックアップを使う（README「既存データディレクトリの `id` 移行とバックアップ」）。
- **テスト**: `catalog/legacy_id_migration.rs` の単体テスト（収束・冪等・故障注入〔commit 後の中断／未 commit の破棄〕・
  壊れた項目・採番方式の据え置き・ALTER 後の印の維持・v15 往復）、`tests/table23_legacy_id_migration.rs`（開き直し前後の
  クエリ結果・エラーコード・テナント境界の一致）。
- **対象外**: 移行後の `id` の採番（#1696・#1698〜#1700）・移行した表での rowid 採番器の使用・`UPDATE ... SET id`／ALTER の
  `id` 操作（従来どおり `42601`）・NoSQL の単一行アドレスと scan（#2201）・crash-test スクリプトへの移行シナリオ追加と
  旧形式フィクスチャの網羅（#2202）・採番方式の親への `id` 参照 FK（移行の対象外。#3177 ツリーの #3178〜#3182 で対応済み。§15）。

## 13. Issue #2201 実装記録（NoSQL の単一行アドレスと insert・scan）

- **ポインタ**: TABLE-23・NOSQL-23（関連: NOSQL-3・NOSQL-6・NOSQL-12・RLS-9）。
- **`where` の解決**: スキーマ非依存の検査（空・キー数上限 32・列名の識別子形状。`42601`）を
  `dml_target::bind_target_form` が先に済ませ、スキーマ依存の解決は束縛時スナップショットのスキーマで行う。
  疑似列 `id` を持つ表で `{"id"}` のみなら従来の単一行形、それ以外は表の PRIMARY KEY の等価述語
  （`filter::bind_filter_where_predicates` を再利用。PK 宣言順。SQL 表層の述語形 `WHERE a = .. AND b = ..` と
  同一の `WherePredicate` になり、`content_hash`・台帳キー空間が一致する）として述語形の実行入口へ流す。
  PK なし表・キー集合の不一致・`null` 値は固定文言の `42601` で engine の書き込みへ到達しない。
- **経路選択と並行 DDL**: 実行入口は事前判定（`table_uses_allocated_row_identity`）で選び、束縛 closure 内で同じ
  スナップショットのスキーマを再判定する。食い違い（並行 DDL による表の差し替え）は、`id` 形の経路は従来の
  `0A000`、PK 形の経路は `42601` で拒否し、別経路で書き込まない。
- **`insert`**: 採番方式の表では `id` を要求も注入もしない（宣言した `id` 列は通常の列、宣言のない `id` キーは未知列
  `22000`）。従来方式・移行済みの表の挙動は不変。行の識別子は engine が払い出し、応答に出さない。
- **`scan`**: 採番方式の表のゲートを外した（投影・`sort`・`offset`・`filter` は SQL 表層と共有の束縛器）。
  スカラー `ORDER BY` の同点順序は SQL 表層と同じ rowid 昇順のまま（PK 値による同点順序は §11 の後送り事項で、
  SQL 表層と同時に変える必要があるため本 Issue の対象外）。
- **ゲート**: 事前判定の対象を `aggregate`／`search` に縮小した（これらは採番方式の表で引き続き `0A000`）。
- **対象外・後続への申し送り**:
  - キーセットページング本体（`after`／`next_cursor`）は #2092・#2093・#2094。カーソルの順序キーは PRIMARY KEY
    （PK なし表は rowid）とする前提で進める。
  - NoSQL `create_table` を採番方式で作るかは破壊的変更のためオーナー判断（作成経路は据え置き。§12）。
  - NoSQL `aggregate`／`search` の採番方式の表への対応。
  - スカラー `ORDER BY` の同点順序を PK 値にする engine 横断の変更。

## 14. Issue #2202 実装記録（PK 分離後の回帰テスト: RLS 境界・crash 耐性・既存 DB 移行）

- **ポインタ**: TABLE-23（関連: TABLE-12・TABLE-16・TABLE-17・RLS-9・RLS-10・RECOVER-10〜12・PERSIST-1）。
  本 Issue は **テストだけを追加し、engine 本体・公開 API は変更しない**。
- **RLS 境界**（`crates/engine/tests/rls10_primary_key_paths.rs`）: 採番方式の表（単一 PK・複合 PK・宣言 `id`
  の PK・PK なし・FK 各種）と移行済みの表について、PK 点検索・UPSERT（`ON CONFLICT (<PK 列>)`）・PK 値の変更・
  FK（宣言キー参照。CASCADE／SET NULL 含む）を、閲覧テナント 3 つ×可視性 2 モード×実行経路 2 つ
  （autocommit／明示トランザクション）の統一マトリクスで検査する（T0〜T7。`rls10_write_constraint_paths.rs` と
  同じ構成）。flooded は他 2 テナントが同一 PK 値・同一 FK 親キーを持つ行を、閲覧テナントの INSERT の間に
  挟んで入れる（rowid 採番がテナント間で混ざっても応答と自テナントの事後状態が変わらないことを固定する）。
  - 可視性軸: 採番方式の表は SQL `INSERT` が可視性を Private に固定し、行 API は `0A000` で拒否するため
    Public 行を作れない。採番方式の表は Private 込みモードを主軸にし、Public のみモードでは「読み取りが
    0 行・書き込みが所有かつ可視の行に限られる（自テナントの Private 行への `DO UPDATE` は `42501`）」ことと
    応答の不変性を確認する。Public 行は、Rust API で seed してから開き直して移行した表で検査する。
  - 対象外: 採番方式の親への `id` 参照 FK は #3182 で検査対象にした（§15）、他テナントの Public 行の読み取り可視性
    （`rls10_relational_paths.rs` の担当）、NoSQL 表層（`table23_nosql_pk_row_address.rs` の担当）。
- **crash 耐性**（`crates/engine/examples/crash_tool_unique_index.rs`）: 新しい CI ジョブ・スクリプトは作らず、
  既存の `crash-test-unique-index` の対象表に、採番方式の `docs_pk`（複合 PK＋UNIQUE。各バッチ先頭行への
  `ON CONFLICT (grp, k) DO UPDATE` を含む）と PK なしの `docs_nopk` を追加した（既存の Issue ごとの表追加と
  同じ流儀で、スクリプトのロジックは変えない）。`verify` は、`k`／`seq` の 0 起点連続性・BATCH 整合
  （rowid の再払い出しによる行の上書き・消失の検出を兼ねる）、PK／UNIQUE の重複再挿入が必ず `23505` に
  なること、点検索、読み取り専用の一意索引検証を確かめる。あわせて、従来方式の表（反復ごとの再 open で
  移行済み）の `id` 契約（点検索・既存 `id` の再挿入が `23505`・開き直しでの件数不変）を検査する。
  独立ジョブ（例: `crash-test-primary-key`）の新設は必須チェックの登録を伴うためオーナー判断事項とし、
  本 Issue では行わない。`open` 中の SIGKILL による移行の中断は着弾が不安定になるため、移行の中断
  （commit 前破棄・commit 後中断）の網羅は `catalog/legacy_id_migration.rs` の故障注入単体テストに残す。
- **既存 DB の移行**（`crates/engine/tests/table23_legacy_fixture_migration.rs`・
  `tests/fixtures/table23_legacy_pre_rowid.redb`）: 物理キーを rowid へ切り替える前のコミット（`c42f7735`。
  直後の `7af39885` が切り替え）のバイナリで生成した約 190 KiB のデータディレクトリをコミットし、コピーして
  開いたときの移行を検査する。期待値は、同じ問い合わせを旧バイナリで実行して記録した結果で、現行側の
  変更で期待値が一緒に動かないようにしている。再現手順（生成 SQL を含む）はテストファイルの冒頭に記録した。
  カタログ版 v2〜v14 の網羅と、移行後にスキーマ本体が不変なことは `catalog/legacy_id_migration.rs` の単体テスト
  が固定する（非空虚ゲート付き）。バイナリは `.editorconfig-checker.json` の `Exclude` に追加した。
- **対象外・後続への申し送り**: 独立した crash ジョブの新設（オーナー判断）、NoSQL `aggregate`／`search` の採番方式対応、
  移行後の `id` の IDENTITY 化。

## 15. Issue #3182 実装記録（id 参照 FK の越境・再送・crash 試験）

- **ポインタ**: TABLE-17・TABLE-23（関連: RLS-10・RECOVER-10〜12）。親 #3177 ツリーの最終段。本番コードの変更なし（試験・文書・コメントのみ）。
- **試験の置き場所**:
  - 越境: `tests/rls10_primary_key_paths.rs`（3 テナント回転×可視性 2 モード×実行経路 2 つの統一マトリクス）へ
    採番方式の親の `id` 参照 FK の表（`id_parents`・`id_children`〔NO ACTION〕・`id_children_c`〔CASCADE〕・`id_children_s`
    〔SET NULL〕・自己参照 `id_tree`）と `fk_id_*` の 11 形状を追加した（形状総数 53 → 64）。他テナントだけが持つ `id` を指す
    INSERT／UPDATE は `23503` で、どこにも無い `id` と応答が一致する（T4）。連鎖は自テナントの子だけに及ぶ（T3・T8）。
    遅延検査の越境は `table_rls/table23_id_ref_fk_actions.rs` の `deferred_fk_commit_never_sees_another_tenants_parent`。
  - 再送冪等: `table_rls/table23_id_ref_fk_ledger.rs`（子 INSERT・親 DELETE の連鎖の再送が `23505`、内容違いは `22023`、
    FK 違反で失敗した文は台帳を消費しない、台帳キーのテナント分離、明示トランザクション・開き直し後の再送）。
  - psql 形（末尾 `;` 付き単独送信）: wire-server の `wire_sql/wire_fk_allocated_actions.rs`（再送・越境の応答一致）。
  - 論理ダンプ: `table_rls/logical_dump_roundtrip.rs` の `data_filled_id_references_round_trip_and_keep_enforcing`
    （データ入りの往復。COPY・INSERT 両形式で再ダンプが一致し、復元後も FK と連鎖が効く）。
- **crash 耐性**: 独立した CI ジョブは作らず、既存の `crash-test-unique-index`（`examples/crash_tool_unique_index.rs`）へ
  親子表 `docs_idfk_parent`・`docs_idfk_child`（ON DELETE CASCADE）を足した。新規ジョブは必須チェックの登録を伴い
  オーナー判断事項になるため見送った。一時の親子を作って親を DELETE する連鎖削除を kill の対象経路に乗せ、verify は
  連続性・孤児ゼロ・FK／PK 違反の拒否・読み取り専用の一意索引検証を確かめる。
- **残る未対応の形**: 整数でない `id`（`id TEXT PRIMARY KEY`）への FK と `UNIQUE (id, x)` への複合 FK は `42830` のまま
  （fail-closed）。受け皿 Issue は未確定（PR の「対象外」節で扱う）。

## #4209: 採番方式の表の `id` 列への DROP・RENAME・ALTER COLUMN TYPE（TABLE-23・TABLE-24 のポインタ）

- 構文段（`sql::allowlist`）は `id` を予約名から外した。`ALTER COLUMN id` は `TYPE`／`SET DATA TYPE` だけを通し、他の副操作は `42601`。`tenant_id`・`visibility`・`check`・`constraint` の予約は無条件のまま。
- 実行段（`sql::ddl`）で `has_pseudo_id()`（`id` は大文字小文字無視。RENAME は改名元・改名先の両方）を判定する。判定順は DDL 権限 → 表の存在 → `id` → 型の解決。従来方式・移行済みの表は今の応答を保つ（DROP・TYPE は `42601`、RENAME は `42703`）。
- カタログ層は `id` を除いた txn 前検査を使い、3 本体の最下層で `has_pseudo_id()` が真なら `ProtectedColumn` を返す（多層防御）。SET/DROP NOT NULL・DEFAULT 系の保護列判定は変えない。
- 対象外: `ALTER COLUMN id` の SET/DROP NOT NULL・DEFAULT・EXPRESSION・IDENTITY 系、`ADD PRIMARY KEY (id)` の構文段拒否、`id` に限らない DROP COLUMN の依存契約（PK・UNIQUE・CHECK・索引は `2BP01`）と、ポリシー・トリガ・マテビューが参照する列の RENAME／TYPE の暫定ガード。
