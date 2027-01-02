//! `crate::catalog::table_generation_in_txn`（テーブル単位の世代照合。`USING PLAN` の I/O 前後照合が
//! 対象テーブルのみを見るための土台。TASK-77・SQL-5）の「呼び忘れ検出」構造テスト。
//!
//! `bump_table_generation_in_txn`（`catalog.rs`）の契約は「対象テーブルの `CATALOG_TABLE`／
//! `user_rows/{table_name}` を変更するすべての write commit の直前で呼ぶ」だが、コンパイラでは強制されない。
//! 呼び忘れは `USING PLAN` の世代照合が実変更を見逃す fail-open（テナント境界の失効検出漏れと同種の重大度。
//! `.claude/rules/security.md` P0「テナント分離の検査を外す/緩める/バイパス経路を作らない」に準ずる）に直結する。
//! そこで `tests/isa.rs` と同じ「ソーステキスト走査」で、`recovery::commit_boundary` の commit 系公開関数
//! （`commit`/`commit_and_finish`/`commit_write_txn_guarded`）の呼び出し箇所を悉皆列挙し、各箇所が
//! (a) 直前の近傍行に `bump_table_generation_in_txn` 呼び出しを持つか、(b) 明示的なアローリスト
//! （`user_rows/{table}` を経由しない箇所）に含まれることを固定する。新たな commit 呼び出しを追加すると、
//! アローリストへの追記か bump 呼び出しの追加が強制される。
//!
//! 走査する呼び出し形は 2 通り: `commit_boundary::commit_write_txn_guarded(...)` のモジュール修飾つきと、
//! `use` で import した裸名（`txn.rs` など）。commit 系公開関数名は [`commit_boundary_call_names`] が
//! `recovery/commit_boundary.rs` のソースから機械的に取得する。同ファイル内の裸名呼び出し（モジュール内部の
//! 委譲。例: `commit_write_txn_guarded` から `commit`）は自己参照なので裸名走査から除外する。
//! alias import は走査から漏れる fail-open になるため、モジュールの alias（`use ...commit_boundary as cb;`）は
//! `assert_no_commit_boundary_module_alias_import`、関数の alias（`...::commit as finish;`）は
//! `assert_no_commit_boundary_fn_alias_import` が禁止する。

use std::path::{Path, PathBuf};

/// commit_boundary モジュール自身の定義ファイル（走査対象ではあるが、裸名呼び出し
/// 走査からは除外する。モジュール冒頭の doc コメント参照）。
const COMMIT_BOUNDARY_MODULE_FILE: &str = "recovery/commit_boundary.rs";

/// `commit_boundary::commit(...)` 系の呼び出しを直接行うが、意図的に
/// `bump_table_generation_in_txn` を伴わない箇所（呼び出し元ファイル名・行番号）。
///
/// - `storage.rs` の `Storage::put`/`Storage::put_batch`: `storage.rs::ROWS_TABLE`
///   （非テーブルスコープの単一 redb テーブル）を書く経路で、`catalog.rs` の
///   `user_rows/{table_name}` とは別テーブル。SQL 表層（`USING PLAN` を含む）は
///   `user_rows/{table_name}` のみを読み、`ROWS_TABLE` を経由しない（`sql/exec.rs`・
///   `arena.rs`・`rls.rs` に `ROWS_TABLE` への直接依存がないことを確認済み）。
/// - `recovery/panic_hook.rs`: `#[cfg(test)]` 内の fixture が `ROWS_TABLE` へ直接書き込む箇所で、
///   同じ理由で対象外。
/// - `txn.rs` の `WriteTxn::commit`/`BatchWriteTxn::commit`（`commit_write_txn_guarded` を
///   裸名 import で呼ぶ）: 書き込むのは `WriteTxn::put`/`BatchWriteTxn::put` 経由の `ROWS_TABLE` で、
///   `storage.rs` のエントリと同一テーブル・同一理由で対象外。
const ALLOWLIST: &[(&str, u32)] = &[
    // `Storage::put`／`Storage::put_batch`（上の doc 参照）。別ファイルの redb `Database` へ書き出す
    // `export_snapshot` の commit は commit_boundary を通らず、本一覧の対象外。
    ("storage.rs", 1805),
    ("storage.rs", 1839),
    // Issue #3067: `Storage::enable_change_log` が DB 識別子の永続化に使う保守 commit
    // （`commit_boundary::commit_maintenance`）。書き込むのは `change_log_meta` 表だけで、`CATALOG_TABLE`・
    // `user_rows` には触れず、世代も進めない（バンプ対象の表が構造的に存在しない）。
    ("storage.rs", 1403),
    // Issue #3091: `Storage::apply_unarchived_limit` が未アーカイブ量の数え値の数え直しを書く保守 commit。
    // 書き込むのは変更ログのメタ表（数え値）だけで、`CATALOG_TABLE`・`user_rows` には触れず、
    // 世代も進めない（バンプ対象の表が構造的に存在しない）。
    ("storage.rs", 1452),
    // Issue #3067: `storage/change_log.rs` のテスト内の commit 入口（`commit_result`・`commit_maint`）。
    // 変更ログの `change_log` 表・メタ表と任意の試験用 redb 表だけを書くテスト fixture で、
    // `user_rows/{table_name}` を経由しないため対象外。
    // Issue #2167: `storage/change_log/archive.rs` の保守 commit（アーカイブ済み水位の更新と水位以下の
    // 刈り込み）。書き込むのは `change_log_meta`・`change_log` 表だけで、`CATALOG_TABLE`・`user_rows` には
    // 触れず、世代も進めない（バンプ対象の表が構造的に存在しない）。
    ("storage/change_log/archive.rs", 1303),
    // Issue #3093: `Storage::disable_change_log` の保守 commit。削除するのは `change_log`・`change_log_meta`
    // 表だけで、`CATALOG_TABLE`・`user_rows` には触れず、世代も進めない（バンプ対象の表が構造的に存在しない）。
    ("storage/change_log/disable.rs", 164),
    // Issue #3132: `Storage::promote_replica` の保守 commit（レプリカ昇格）。書き込むのは timeline 分岐に伴う
    // `change_log_meta`・`change_log` 表だけで、`CATALOG_TABLE`・`user_rows` には触れず、世代も進めない
    // （バンプ対象の表が構造的に存在しない。表データを変えず capture 対象外）。
    ("storage/change_log/promote.rs", 131),
    // Issue #2448（復元の世代番号。RECOVER-17）: `Storage::advance_restore_generation` の保守 commit。
    // 書き込むのは `restore_generation` 専用表だけで、`CATALOG_TABLE`・`user_rows` には触れず、
    // 世代も進めない（バンプ対象の表が構造的に存在しない）。
    ("storage/restore_generation.rs", 172),
    // Issue #4382（OID の払い出しの下限）: `Storage::set_oid_floor` の保守 commit。書き込むのは
    // `oid_floor_state` 専用表だけで、`CATALOG_TABLE`・`user_rows` には触れず、世代も進めない。
    ("storage/oid_floor_admin.rs", 70),
    // Issue #2174（レプリカの適用ループ。RECOVER-15）: `Storage::apply_replicated_records` の保守 commit。
    // 適用するのはプライマリが commit したレコード本体（表の物理的な差分）で、`CATALOG_TABLE` 内の
    // テーブル世代もプライマリ側のバンプ結果が同じレコードに含まれて複製される。レプリカ側で
    // 独自にバンプするとプライマリとの世代が食い違うため、ここでは呼ばない（`user_rows/{table}` の変更は
    // 必ず同じレコードの世代更新を伴う。伴わない場合の検出はプライマリ側の本テストが担う）。
    ("storage/change_log/replica_apply.rs", 213),
    ("storage/change_log.rs", 2098),
    ("storage/change_log.rs", 2106),
    ("recovery/panic_hook.rs", 376),
    ("txn.rs", 204),
    ("txn.rs", 341),
    // `Storage::create_enum_type`（TABLE-14・TASK-198、Issue #890）: 新規 ENUM 型の登録は
    // [`ENUM_TYPES_TABLE`]（`catalog.rs`）のみを書き、`CATALOG_TABLE`／`user_rows/{table_name}` の
    // いずれにも触れない。新規型は定義時点で参照列を 1 つも持ち得ない（型が存在しない列は宣言できない）ため、
    // 影響を受けるテーブルが構造的に存在せずバンプ対象がない。
    ("catalog.rs", 18256),
    // `Storage::drop_enum_type`（同上）: 削除前に依存列（当該型を参照する `ColumnType::Enum` 列）が
    // 1 つも無いことを `dependent_tables_in_txn` で検証済みのため、こちらも `CATALOG_TABLE`／
    // `user_rows/{table_name}` のいずれにも触れない（`alter_enum_type_add_value` の commit 呼び出しは
    // 依存テーブルの世代を明示的に進行させるため ALLOWLIST 対象外のまま）。
    ("catalog.rs", 18416),
    // `Storage::create_view`（TABLE-18・SQL-23・TASK-205、Issue #909）: ビューは `[VIEWS_TABLE]` のみを書き、
    // `CATALOG_TABLE`／`user_rows/{table_name}` のいずれにも触れない（行を持たない非マテリアライズド定義の
    // ため対象テーブルが存在せずバンプ対象がない）。
    ("catalog.rs", 18524),
    // `Storage::drop_view`（同上）: 削除前に依存するビューが 1 つも無いことを `views_depending_on_in_txn` で
    // 検証済みのうえで `[VIEWS_TABLE]` のみを書く。同じ理由でバンプ対象がない。
    ("catalog.rs", 18656),
    // `Storage::create_or_replace_view_checked`（TABLE-41 (2)、Issue #1660。`create_or_replace_view` の本体）: `create_view` と同じく
    // `[VIEWS_TABLE]` のみを書く（上書き）。ビューは行ストア・世代を持たないためバンプ対象がない。
    ("catalog.rs", 19522),
    // Issue #3858: `catalog/materialized/unique_validity/tests.rs` のテスト fixture の commit 入口。
    // 書き込むのは matview の UNIQUE 有効性の永続状態表だけで、`CATALOG_TABLE`・`user_rows` には
    // 触れず、世代も進めない（バンプ対象の表が構造的に存在しない）ため対象外。
    ("catalog/materialized/unique_validity/tests.rs", 125),
    ("catalog/materialized/unique_validity/tests.rs", 361),
    // Issue #4374: `catalog/oid_ledger/tests.rs` の変更ログ・レプリカ試験の commit 入口。
    // 書き込むのは OID 台帳の正引き・逆引き表だけで、`CATALOG_TABLE`・`user_rows` には触れず、
    // 世代も進めない（バンプ対象の表が構造的に存在しない）ため対象外。
    ("catalog/oid_ledger/tests.rs", 318),
    // Issue #4376: `catalog/oid_ddl/tests.rs` の試験の commit 入口。上と同じく OID 台帳と払い出し状態の表だけを書き、
    // `CATALOG_TABLE`・`user_rows` には触れず、世代も進めない。
    ("catalog/oid_ddl/tests.rs", 43),
    ("catalog/oid_ddl/tests.rs", 57),
    ("catalog/oid_ddl/tests.rs", 64),
    ("catalog/oid_ddl/tests.rs", 83),
    ("catalog/oid_ddl/tests.rs", 143),
    ("catalog/oid_ddl/tests.rs", 148),
    ("catalog/oid_ddl/tests.rs", 183),
    ("catalog/oid_ddl/tests.rs", 231),
    ("catalog/oid_ddl/tests.rs", 247),
    // Issue #4661: `constraint/rebuild.rs` の一意キー索引の分割した作り直しの commit。書き込むのは `user_uniq/{表}` だけで、
    // `CATALOG_TABLE`・`user_rows` には触れない。行もスキーマも変わらないので表の世代を進めない（進めると、並んで動く
    // 他テナントの明示 Tx を `40001` にする）。`commit_cleanup` で、キャッシュの世代も進めない。
    ("constraint/rebuild.rs", 584),
    // Issue #4669: `gin_index/split_tests.rs` の試験が、時間の予算 0 の分割の 1 回分を確定する。書き込むのは
    // `user_gin/{索引}` だけで、行もスキーマも変えないので表の世代を進めない。
    ("gin_index/split_tests.rs", 708),
    // Issue #4375: `catalog/oid_alloc.rs` の先取りの上限の commit。書き込むのは払い出し状態の表（`oid_ledger_scope`）
    // だけで、`CATALOG_TABLE`・`user_rows` には触れず、世代も進めない（バンプ対象の表が構造的に存在しない）。
    // `commit_cleanup` で、キャッシュの世代（`cache_generation`）も進めない。
    ("catalog/oid_alloc.rs", 366),
    // Issue #4460: `catalog/oid_floor.rs` の `publish_floor` の commit。書き込むのは下限の運搬の表
    // （`oid_floor_carried`）だけで、`CATALOG_TABLE`・`user_rows` には触れず、世代も進めない
    // （バンプ対象の表が構造的に存在しない）。`commit_cleanup` で、キャッシュの世代も進めない。
    ("catalog/oid_floor.rs", 217),
    // Issue #4380: `catalog/oid_backfill/tests.rs`・`core/oid_ledger_backfill_tests.rs` の試験の commit 入口と
    // `catalog/oid_backfill.rs` の後付けの commit。書き込むのは OID 台帳と払い出し状態の表だけで、
    // `CATALOG_TABLE`・`user_rows` には触れず、世代も進めない（バンプ対象の表が構造的に存在しない）ため対象外。
    ("catalog/oid_backfill/tests.rs", 33),
    ("core/oid_ledger_backfill_tests.rs", 84),
    ("core/oid_ledger_backfill_tests.rs", 473),
    ("catalog/oid_backfill.rs", 561),
    // Issue #4383: `core/oid_ledger_three_tenant_tests.rs` の試験の commit 入口（他スコープへ復号できない行を
    // 植える）。書き込むのは OID 台帳の表だけで、`CATALOG_TABLE`・`user_rows` には触れず、世代も進めない
    // （バンプ対象の表が構造的に存在しない）ため対象外。
    ("core/oid_ledger_three_tenant_tests.rs", 514),
    // Issue #4382: `catalog/oid_floor/tests.rs` の試験の commit 入口。印と台帳の表だけを書く。
    ("catalog/oid_floor/tests.rs", 26),
    // Issue #4375: `catalog/oid_alloc/tests.rs` の試験の commit 入口（`alloc_commit`）。上と同じく払い出し状態の表だけを書く。
    ("catalog/oid_alloc/tests.rs", 28),
    // Issue #4315: `catalog/materialized/unique_validity.rs` の試験用の状態の書き戻し（`put_raw_state_for_test`）の commit 入口。
    // 書き込むのは UNIQUE 有効性の永続状態表だけで、`CATALOG_TABLE`・`user_rows` には触れず、世代も進めない
    // （バンプ対象の表が構造的に存在しない）ため対象外。
    ("catalog/materialized/unique_validity.rs", 508),
    // Issue #3939: `catalog/materialized/materialization_marks/tests.rs` のテスト fixture の commit 入口（`txn_commit`）。
    // 書き込むのは matview の実体化待ちの印の永続状態表だけで、`CATALOG_TABLE`・`user_rows` には
    // 触れず、世代も進めない（バンプ対象の表が構造的に存在しない）ため対象外。
    ("catalog/materialized/materialization_marks/tests.rs", 64),
    // Issue #3946: `catalog/materialized/cleanup_requests/tests.rs` のテスト fixture の commit 入口（`txn_commit`）。
    // 書き込むのは matview の掃除要求の永続状態表（と定義の生の削除による掃除待ちの再現）だけで、`CATALOG_TABLE`・
    // `user_rows` には触れず、世代も進めない（バンプ対象の表が構造的に存在しない）ため対象外。
    ("catalog/materialized/cleanup_requests/tests.rs", 51),
    // Issue #3864: `core/matview_unique_validity_tests.rs` の状態操作ヘルパー（`drop_state`・`drop_all_state`）の
    // commit 入口。書き込むのは matview の UNIQUE 有効性の永続状態表だけで、`CATALOG_TABLE`・`user_rows` には
    // 触れず、世代も進めない（バンプ対象の表が構造的に存在しない）ため対象外。
    ("core/matview_unique_validity_tests.rs", 365),
    ("core/matview_unique_validity_tests.rs", 375),
    // Issue #4316: `core/matview_unique_validity_pending_tests.rs` の状態操作ヘルパー（`remove_state`）の
    // commit 入口。書き込むのは matview の UNIQUE 有効性の永続状態表だけで、`CATALOG_TABLE`・`user_rows` には
    // 触れず、世代も進めない（バンプ対象の表が構造的に存在しない）ため対象外。
    ("core/matview_unique_validity_pending_tests.rs", 242),
    // Issue #3940: `core/matview_job.rs` の 1 文脈ジョブの「捨てる経路」の commit。書き込むのは matview の実体化待ちの
    // 印の永続状態表（比較つき削除）だけで、`CATALOG_TABLE`・`user_rows` には触れず、世代も進めない（実体を書く成功の
    // commit は同じファイルの別の呼び出しで、直前に `bump_table_generation_in_txn` を呼ぶ）ため対象外。
    ("core/matview_job.rs", 167),
    // Issue #3941: `core/matview_executor.rs` の「失敗への移行」の commit。書き込むのは matview の実体化待ちの印の
    // 永続状態表（状態を「失敗」へ書き換える比較つき更新）だけで、`CATALOG_TABLE`・`user_rows` には触れず、
    // 世代も進めない（捨てる経路の印の消し込みと同じ扱い。表世代の対象外）ため対象外。
    ("core/matview_executor.rs", 954),
    // Issue #3942: `core/matview_resume.rs` の起動時再開が無効な印をまとめて消す commit。書き込むのは matview の
    // 実体化待ちの印の永続状態表（比較つき削除）だけで、`CATALOG_TABLE`・`user_rows` には触れず、世代も進めない
    // （捨てる経路の印の消し込みと同じ扱い。実体を書く commit は別経路で bump を伴う）ため対象外。
    ("core/matview_resume.rs", 114),
    // Issue #3942: `core/matview_resume_tests.rs` のテスト fixture（`set_failed`）の commit 入口。書き込むのは印の
    // 永続状態表だけで、`CATALOG_TABLE`・`user_rows` には触れず、世代も進めない（バンプ対象の表が構造的に存在しない）ため対象外。
    ("core/matview_resume_tests.rs", 77),
    // Issue #3940: `core/matview_job_tests.rs` のテスト fixture の commit 入口（印を立てる `stamp_at`・定義の世代と版を
    // 差し替える `set_lineage`・Public だけの文脈の印の準備）。書き込むのは印の永続状態表・matview 定義表だけで、
    // `CATALOG_TABLE`・`user_rows` には触れず、世代も進めない（バンプ対象の表が構造的に存在しない）ため対象外。
    ("core/matview_job_tests.rs", 134),
    ("core/matview_job_tests.rs", 140),
    ("core/matview_job_tests.rs", 729),
    // Issue #4313: `stamp_with`（任意の TimeZone で印を立てるテスト fixture）の commit 入口。上と同じく印の永続状態表だけを書き、
    // 世代も進めない（バンプ対象の表が構造的に存在しない）ため対象外。
    ("core/matview_job_tests.rs", 801),
    // Issue #3950: `core/matview_startup_sweep.rs` の起動時の掃除の commit（`commit_sweep`。外れた文脈の実体・印・有効性の
    // 削除と、孤児の世代の掃除要求の登録の両方が通る）。書き込むのは matview の実体・印・一意性の有効性・掃除要求の表だけで、
    // `CATALOG_TABLE`・`user_rows` には触れず、表世代も進めない（外れた文脈には到達する読み手がいない）。掃除ジョブと同じ
    // `commit_cleanup` で、キャッシュの世代（`cache_generation`）も進めないため対象外。
    ("core/matview_startup_sweep.rs", 194),
    // Issue #3950: `core/matview_startup_sweep_tests.rs` のテスト fixture（`remove_def_raw`）の commit 入口。定義表だけを
    // 直接書き換える（要求を残さない旧い削除の再現）ため、バンプ対象の表が構造的に存在しない。
    ("core/matview_startup_sweep_tests.rs", 443),
    // Issue #3949: `core/matview_cleanup.rs` の掃除ジョブの commit（進捗の更新と最終 txn）。書き込むのは matview の旧世代の
    // 実体メタ・行表・印・掃除要求・帰属の記録だけで、`CATALOG_TABLE`・`user_rows` には触れず、世代も進めない。消すのは
    // 読み手が到達しない旧世代だけで、表世代の bump も足跡も付けず（変更ログ有効時の LSN 採番の世代もキャッシュ世代に数えない）（他テナントの `40001` の契機を作らない。
    // 前例は `core/matview_job.rs` の捨てる経路）ため対象外。
    ("core/matview_cleanup.rs", 199),
    // Issue #3949: `core/matview_cleanup_tests.rs` のテスト fixture の commit 入口（他テナントの印を立てる・要求を生で書く）。
    // 書き込むのは印・掃除要求の永続状態表だけで、`CATALOG_TABLE`・`user_rows` には触れず、世代も進めない
    // （バンプ対象の表が構造的に存在しない）ため対象外。
    ("core/matview_cleanup_tests.rs", 150),
    ("core/matview_cleanup_tests.rs", 271),
    ("core/matview_cleanup_tests.rs", 356),
    // Issue #3949: `catalog/materialized/cleanup_job/tests.rs` のテスト fixture と掃除 1 txn の commit 入口。書き込むのは
    // 実体メタ・行表・印・掃除要求・帰属の記録の永続状態表だけで、`CATALOG_TABLE`・`user_rows` には触れず、世代も進めない
    // （バンプ対象の表が構造的に存在しない）ため対象外。
    ("catalog/materialized/cleanup_job/tests.rs", 78),
    ("catalog/materialized/cleanup_job/tests.rs", 86),
    ("catalog/materialized/cleanup_job/tests.rs", 105),
    // `Storage::drop_tables`（本体は `drop_tables_in_txn`）: 世代 bump は同一 write txn で先に呼ばれる
    // `drop_tables_in_txn` 内（削除する各表と FK を外した参照元表）で行われ、本呼び出しはその結果
    // （`dropped > 0`）を単一 commit で確定させるだけ。`bump` が直前 60 行の外（別関数）へ移ったための許可。
    // `alter_table_rename_column`・`alter_column_type_with`（自動コミット）の commit（Issue #3552）: 対象表の世代更新は
    // 共有 write txn と共有する入口の補助 `finish_alter_with_notes` が、最終の即時確認より前に行う（呼び出し側の
    // 直近に `bump_table_generation_in_txn` の字面が無いため許可する）。共有本体は世代更新も最終確認も DDL 印の記録も
    // 持たない。最終確認の後に世代の書き込みを残さないため。
    ("catalog.rs", 15825),
    ("catalog.rs", 17951),
    ("catalog.rs", 14681),
    // `Storage::alter_table_rename`／`Storage::alter_table_set_schema`（Issue #3198）: 世代 bump は同一 write txn で
    // 先に呼ばれる共有実装 `rename_table_key_in_txn`（旧名・新名・FK 参照元表の世代を進める）が行い、
    // 本呼び出しはその結果を単一 commit で確定させるだけ。
    ("catalog.rs", 16120),
    ("catalog.rs", 16169),
    // `sql::transaction::SessionTransaction::commit`（SQL-31・TASK-221）:
    // ここで commit する共有 `write_txn` に対象テーブルの `user_rows/{table}`
    // 変更が含まれる場合、その変更を書いた文自身（`tenant::insert_typed_row_
    // unchecked`／`truncate_tables_unchecked` の `WriteTarget::InTxn` 経路）が
    // 既に同一 `write_txn` 内で `bump_table_generation_in_txn` を呼び終えている
    // （`sql/exec.rs::execute_insert_with_schema_in`／`execute_truncate_in` →
    // `tenant.rs` 各関数のドキュメント参照）。本呼び出し箇所自体は複数文を
    // まとめて確定させるだけで、新たな `user_rows/{table}` 書き込みを行わない。
    // COMMIT 時の遅延 `FOREIGN KEY` 検査（`constraint::enforce_deferred_foreign_keys_in_txn`。
    // TABLE-17・TASK-205）は参照先の行ストアを読むだけで `user_rows/{table}` へ書き込まない。
    // DDL の世代 bump は共有 txn への書き込みの直後に各 `*_in_shared_txn` が行い、本 commit は Tx の確定口である。
    // `commit_and_finish` を使うのは、`ALTER SEQUENCE ... RESTART` した SEQUENCE のメモリ上の現在値を
    // commit 直後に permit を保持したまま捨てるため（Issue #3554）。
    ("sql/transaction.rs", 4699),
    // TABLE-44・Issue #1684: 一時表ストア（セッション専用のインメモリ DB。永続 DB とは別インスタンス）の
    // 書き込みトランザクションの確定口（`TempRowStore::commit`）。確定するのは、一時コアの書き込み本体
    // （`tenant::*`・`catalog::*`。いずれも自分の DB の表世代を `bump_table_generation_in_txn` で進める）が
    // 開いているトランザクションに積んだ変更だけで、本箇所自体は新たな `user_rows/{table}` 書き込みを
    // 行わない。一時 DB の世代は一時コア専用のキャッシュ（永続コアと共有しない）だけが読む。
    ("sql/temp_rows.rs", 222),
    // Issue #1129（分割実行 DML の取り消し）: 取り消し済み記録への縮小（`partitioned_job::
    // cancel_in_txn`）はジョブ表（`PARTITIONED_JOB_TABLE`・索引表）だけを書き、
    // `CATALOG_TABLE`／`user_rows/{table}` のいずれにも触れない（commit 済みチャンクの行は
    // 戻さない）。`USING PLAN` の世代照合が見る対象は行・カタログの変更だけなのでバンプ不要。
    // 実行器側（`tenant/partitioned_dml.rs::finalize_cancel`）と `CANCEL PARTITIONED DML`
    // 文（`sql/partitioned.rs::execute_cancel`）の 2 箇所。
    ("tenant/partitioned_dml.rs", 335),
    ("sql/partitioned.rs", 350),
    // `tenant::WriteTarget::with_txn`（SQL-31・TASK-221。`insert_row_unchecked`・
    // `insert_rows_unchecked`・`insert_typed_row_unchecked`・
    // `truncate_tables_unchecked` が autocommit／明示トランザクションの本体を
    // 共有するための choke point）: この汎用ヘルパー自身は `f`（呼び出し元が
    // 渡すクロージャ）を実行してから commit するだけで、`user_rows/{table}` へ
    // 直接触れない。近傍走査（テキスト上の近さ）では検出できないが、`f` を渡す
    // 4 呼び出し元はいずれも自分のクロージャの最後で
    // `bump_table_generation_in_txn` を呼んでから `Ok(())` を返すことを目視で
    // 確認済み（各関数のドキュメントコメント参照）。
    // 全書き込み経路（INSERT・UPSERT・UPDATE・DELETE）は `with_txn` に集約され、`f` のクロージャ内で
    // `bump_table_generation_in_txn` を呼んでから `TxnEffect::Wrote` を返す。`with_txn` は commit 成功後
    // フックを持つ `with_txn_post_commit`（本体の `autocommit_txn` が `commit_and_finish` を呼ぶ）の薄いラッパーである。
    ("tenant.rs", 712),
    // 以下は専用のカタログ表だけを書く保守 commit で、行ストア（`user_rows/{table}`）も表の世代も変えないため
    // `bump_table_generation_in_txn` を伴わない（`catalog/sequence.rs`・`catalog/namespace.rs` のエントリは
    // 末尾にまとめてある）。
    // - SEQUENCE（Issue #1688）: `create_sequence`／`drop_sequence`／`alter_sequence`／`rename_sequence`／
    //   `set_sequence_value`／`next_sequence_value` は SEQUENCE の定義表・状態表・ID カウンタだけを書く。`SequenceAllocator` の採番も
    //   状態表だけを書く（コミットは呼び出し側の INSERT の txn）。同ファイルの `#[cfg(test)]` 内の補助も同じ。
    // - SCHEMA（Issue #1713）: `create_schema`／`drop_schema`／`rename_schema` は `schemas`・`schema_id_counter`
    //   だけを書く。`drop_schema_cascade` の `commit_and_finish` は、表の削除を
    //   `drop_tables_collecting_sequences`（各表の `bump_table_generation_in_txn` を同一 txn で呼ぶ）へ委譲して
    //   おり、同じ txn・同じ commit で世代が進む。
    // - SERIAL・IDENTITY の暗黙 SEQUENCE: `create_table_with_implicit_sequences` の commit は直前で表の世代を bump する。
    // - ロール（Issue #1961〜#1963）: `Storage::create_role`／`drop_roles`／`alter_role`／`rename_role` は
    //   ロール定義の専用 redb 表（`roles` ほか）だけを書く。ACL・メンバーシップも ID 参照のみで、検査ゲートも
    //   世代ではなくカタログを直接読むため、どの表の行・スキーマ・`table_generation` にも影響しない。
    ("catalog/role.rs", 1643),
    // Issue #3573（`sql/cursor_recheck/tests.rs`）: 持ち越したカーソルの再検査の単体テスト。ロール行・ACL・ビュー・
    // ポリシー等のカタログ表への種まきと確定だけを行う `#[cfg(test)]` 内の補助で、行・スキーマ定義を書かず
    // `table_generation` に影響しないため世代 bump は不要（同じ理由で対象外）。
    ("sql/cursor_recheck/tests.rs", 69),
    ("sql/cursor_recheck/tests.rs", 93),
    ("sql/cursor_recheck/tests.rs", 230),
    ("sql/cursor_recheck/tests.rs", 462),
    ("sql/cursor_recheck/tests.rs", 619),
    ("sql/cursor_recheck/tests.rs", 667),
    ("sql/cursor_recheck/tests.rs", 728),
    ("sql/cursor_recheck/tests.rs", 915),
    ("sql/cursor_recheck/tests.rs", 1273),
    ("sql/cursor_recheck/tests.rs", 1356),
    ("sql/cursor_recheck/tests.rs", 1964),
    ("sql/cursor_recheck/tests.rs", 2381),
    ("sql/cursor_recheck/tests.rs", 2485),
    ("sql/cursor_recheck/tests.rs", 2618),
    ("sql/cursor_recheck/tests.rs", 2741),
    ("sql/cursor_recheck/tests.rs", 3143),
    ("sql/cursor_recheck/tests.rs", 3161),
    ("sql/cursor_recheck/tests.rs", 3173),
    ("sql/cursor_recheck/tests.rs", 3179),
    // Issue #3316（SQL-80）: ロール・メンバーシップ・既定権限・関数削除の書き込み本体を `Storage::run_catalog_write`
    // （単独 commit と明示 Tx の共有 write txn への相乗りの共通入口）へ移した。commit するのは本体が `target` なしで
    // 呼ばれた autocommit のときだけで、本体がロール・メンバーシップ・既定権限・関数カタログの専用表だけを書く
    // （上の各項目と同じ理由で世代 bump は不要）。世代を進める本体（ポリシー・行セキュリティ・トリガ・ACL・所有者）は
    // 各本体が共有 txn 上で `bump_table_generation_in_txn` を呼び終えてから戻る。
    ("catalog/txn_target.rs", 215),
    // Issue #2238（users ファイルのブートストラップ `Storage::bootstrap_users_file`）: ロール・マーカー・
    // 初期権限の専用表だけを書き、表の行・スキーマ・世代に影響しない（同じ理由で対象外）。
    ("catalog/role/bootstrap.rs", 595),
    ("catalog/role/bootstrap/tests.rs", 42),
    // Issue #3581: `catalog/relation_revision/tests.rs` の 3 箇所（141・257・271）は `#[cfg(test)]` 内で、relation の
    // 「定義の版」の表（`relation_revision`・`relation_revision_counter`）または matview の drop を直接操作して
    // 版の挙動だけを検証する補助。`user_rows/{table}` の行は書かず、`USING PLAN` の世代照合が見る表の内容を
    // 変えないため、表世代の bump は不要（定義を書き換える本体の経路は上の catalog.rs の各エントリが担う）。
    ("catalog/relation_revision/tests.rs", 141),
    ("catalog/relation_revision/tests.rs", 257),
    ("catalog/relation_revision/tests.rs", 271),
    // Issue #4503: `catalog/visibility_revision/tests.rs` の補助（32・79・94 行）は `#[cfg(test)]` 内で、可視性の版の
    // 専用表だけを直接書いて版の挙動を検証する。`user_rows/{table}` の行は書かず、表世代にも影響しないため、
    // 表世代の bump は不要（本体の経路は各 DDL 側の呼び出しが担う）。
    ("catalog/visibility_revision/tests.rs", 32),
    ("catalog/visibility_revision/tests.rs", 79),
    ("catalog/visibility_revision/tests.rs", 94),
    // Issue #3096: 論理ダンプの復元指示（`Storage::apply_restore_directive`）。ロール・権限・既定権限・
    // 初期権限・マーカーの専用表だけを書き、表の行・スキーマ・世代に影響しない（同じ理由で対象外）。
    ("catalog/ddl_export/restore_apply.rs", 328),
    // Issue #2232: メンバーシップの付与・取り消し（`apply_membership_changes`）とロール作成＋付与
    // （`create_role_with_memberships`）。メンバーシップ表だけを書き、表の計画・世代に影響しない（同じ理由）。
    // Issue #1961 のロール・ACL カタログの単体テスト補助（`write` ヘルパー。専用表だけを書き表世代の対象外）。
    ("catalog/role/tests.rs", 37),
    // Issue #1962 の `sql::role_ddl` の crate 内テスト補助（`commit` ヘルパー。専用表だけを書き表世代の対象外）。
    ("sql/role_ddl/tests.rs", 39),
    ("catalog/privilege/tests.rs", 21),
    // Issue #2234: SCHEMA 単位の ACL の単体テストの `write` ヘルパ（テスト専用の commit）。
    ("catalog/privilege/schema/tests.rs", 21),
    // Issue #2236: 所有者の単体テスト補助（テスト専用の commit。`object_owners` 専用表だけを書き表世代の対象外）。
    ("catalog/privilege/owner/tests.rs", 20),
    ("sql/owner_ddl/tests.rs", 75),
    ("sql/owner_ddl/tests.rs", 225),
    // Issue #2232: 継承した所有者名義の付与の単体テスト（所有者表を直接書くテスト専用の commit。表世代の対象外）。
    ("sql/grant_ddl/role_tests.rs", 746),
    // Issue #2235: SEQUENCE・関数単位の ACL の単体テストの `write` ヘルパ（テスト専用の commit。専用表だけを書き表世代の対象外）。
    ("catalog/privilege/sequence/tests.rs", 23),
    ("catalog/privilege/function/tests.rs", 20),
    // Issue #2237: 既定権限（`ALTER DEFAULT PRIVILEGES`）の書き込み（`apply_default_acl_changes`）。`default_acl`・
    // `default_acl_init` 専用表だけを書き、表の内容・計画・世代に影響しない（権限カタログの他の書き込みと同じ理由で対象外。
    // 作成時の適用は作成本体の txn に相乗りし、作成側が世代を進める）。単体テストの `write_txn` ヘルパはテスト専用の commit。
    ("catalog/privilege/default_acl/tests.rs", 98),
    // `Storage::create_function`／`Storage::drop_function`（UDF カタログ・Issue #1919）:
    // UDF 定義は専用の関数カタログ表のみを書き、`CATALOG_TABLE`／`user_rows/{table_name}`
    // のいずれにも触れない（行を持たない定義メタデータのため、世代照合の対象テーブルが
    // 存在せずバンプ対象がない）。
    // `replace_function` も同じ表だけを書く。所有者の保存は作成と同じ txn で行う。
    ("catalog/function.rs", 1349),
    ("catalog/function.rs", 1390),
    ("catalog/function.rs", 1481),
    // `sql/udf_load.rs` の 1 件は `#[cfg(test)]` 内で壊れた定義 blob を直接書くテスト補助
    // （関数カタログ表だけを書き、世代の対象外）。
    ("sql/udf_load.rs", 416),
    // 同上（#2798 で追加した未知バージョン blob を直接書く単体テスト補助。関数カタログ表だけを書く）。
    ("sql/udf_load.rs", 700),
    // Issue #1920: 上の `#[cfg(test)]` 内のテスト補助（多重定義・SCHEMA 接頭辞削除の状態を直接作る）。
    ("catalog/function.rs", 2211),
    ("catalog/function.rs", 2423),
    // Issue #2882: `_in_txn` 書き込みの abort／commit を確かめる単体テスト（関数カタログ表だけを書く）。
    ("catalog/function.rs", 1690),
    // Issue #1689（ALTER SEQUENCE）: `alter_sequence`／`rename_sequence` も同じ表だけを書く
    // （定義 blob の上書き・キーの付け替え・状態行の削除）ため同じ理由で対象外。
    // Issue #1733（INSERT ... SELECT）: `core/insert_select_exec.rs` の 2 件は `#[cfg(test)]` 内の
    // 明示トランザクション検証で共有 write txn を commit するだけの呼び出し。行の書き込みと世代 bump は
    // 既存の `sql::exec::execute_insert_*_in` 経路が同じ txn 内で済ませており、ここで追加の bump は不要。
    ("core/insert_select_exec.rs", 1522),
    ("core/insert_select_exec.rs", 1654),
    // Issue #1679・#3851（CTAS の共有 commit）: `core/ctas_exec.rs` の 1 件目は `finish_ctas_txn` の commit。
    // 表を作る経路の世代 bump は実行本体（`create_table_as_body`）が同じ write txn 内で commit の前に済ませている。
    // `Nothing`（`IF NOT EXISTS` の no-op）は commit せず破棄する。`operation_id` の台帳だけを記録する commit は
    // 表の中身・定義を変えないため世代 bump は不要。
    ("core/ctas_exec.rs", 227),
    // 同ファイルの 2 件目は `#[cfg(test)]` 内で、本体を呼んだ共有 write txn を commit して可視性を確かめるだけの呼び出し。
    // 世代 bump は本体が同じ txn 内で済ませており、ここで追加の bump は不要。
    ("core/ctas_exec.rs", 825),
    // Issue #3193（ビューへの INSTEAD OF ROW トリガ）: `core/view_instead_of.rs` の autocommit 腕の commit。
    // ビューは行ストア・世代を持たないため bump しない。トリガ本体が書いた表（1 つ以上書いたときだけ commit
    // する）の世代は、本体の書き込み経路（`TriggerWriteHandle` 経由の既存の INSERT／UPDATE／DELETE）が同じ
    // txn 内で bump 済み。
    ("core/view_instead_of.rs", 224),
    // `drop_schema_cascade_gated_in_txn`（`DROP SCHEMA ... CASCADE` の write txn 内本体。Issue #3554）: 先頭の
    // 1 件は autocommit の CASCADE の commit。表・matview の世代 bump は本体（`drop_tables_collecting_sequences`・
    // matview の掃除。同じ txn 内）が済ませており、この関数には bump の呼び出しが無い。
    ("catalog/namespace.rs", 939),
    ("catalog/namespace.rs", 836),
    ("catalog/namespace.rs", 877),
    ("catalog/namespace.rs", 1185),
    ("catalog/namespace.rs", 1489),
    ("catalog/namespace.rs", 1605),
    ("catalog/sequence.rs", 2476),
    ("catalog/sequence.rs", 2506),
    ("catalog/sequence.rs", 2554),
    ("catalog/sequence.rs", 2589),
    ("catalog/sequence.rs", 2610),
    ("catalog/sequence.rs", 2630),
    ("catalog/sequence.rs", 2660),
    ("catalog/sequence.rs", 2798),
    ("catalog/sequence.rs", 3355),
    ("catalog/sequence.rs", 3445),
    ("catalog/sequence.rs", 3485),
    ("catalog/sequence.rs", 3538),
    ("catalog/sequence.rs", 3806),
    ("catalog/sequence.rs", 3852),
    ("catalog/sequence.rs", 4119),
];

/// `recovery/commit_boundary.rs` の `pub(crate) fn`/`pub fn` シグネチャを
/// `(関数名, 引数リストの生文字列)` として機械的に列挙する。引数リストは括弧の
/// 深さを数えて対応する `)` まで抜き出すため、`impl FnOnce(&T) -> ...` のような
/// 引数内の入れ子括弧があっても壊れない（[`commit_boundary_call_names`]・
/// [`assert_commit_names_cover_by_value_write_txn_params`] の共通基盤）。
fn commit_boundary_pub_fn_signatures(content: &str) -> Vec<(String, String)> {
    const MARKERS: [&str; 2] = ["pub(crate) fn ", "pub fn "];
    let mut sigs = Vec::new();
    let mut search_from = 0usize;
    while search_from < content.len() {
        let next = MARKERS
            .iter()
            .filter_map(|m| {
                content[search_from..]
                    .find(m)
                    .map(|rel| (search_from + rel, *m))
            })
            .min_by_key(|(start, _)| *start);
        let Some((start, marker)) = next else {
            break;
        };
        let after = &content[start + marker.len()..];
        let name_end = after
            .find(|c: char| c == '(' || c == '<' || c.is_whitespace())
            .unwrap_or(after.len());
        let name = after[..name_end].to_string();
        let Some(open_rel) = after[name_end..].find('(') else {
            search_from = start + marker.len();
            continue;
        };
        let params_start = name_end + open_rel + 1;
        let mut depth = 1i32;
        let mut close_idx = None;
        for (i, ch) in after[params_start..].char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        close_idx = Some(params_start + i);
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(close_idx) = close_idx else {
            search_from = start + marker.len();
            continue;
        };
        sigs.push((name, after[params_start..close_idx].to_string()));
        search_from = start + marker.len() + close_idx;
    }
    sigs
}

/// `recovery/commit_boundary.rs` のソースから、commit 系の公開関数名
/// （`pub(crate) fn commit...`）を機械的に取得する。関数を追加・改名しても本テスト
/// ファイルを個別に追随させずに悉皆走査の対象へ含めるための抽出。
fn commit_boundary_call_names(src_dir: &Path) -> Vec<String> {
    let path = src_dir.join(COMMIT_BOUNDARY_MODULE_FILE);
    let content = std::fs::read_to_string(&path).expect("read commit_boundary.rs");
    commit_boundary_pub_fn_signatures(&content)
        .into_iter()
        .map(|(name, _params)| name)
        .filter(|name| name.starts_with("commit"))
        .collect()
}

/// [`commit_boundary_call_names`] の命名ヒューリスティック（`commit` 接頭辞）が
/// 取りこぼしていないかを、シグネチャの型情報（`redb::WriteTransaction` を値渡し
/// する引数を持つか）で交差検証する。`redb::WriteTransaction` を値で受け取る
/// 公開関数は「commit 呼び出しの起点になり得る関数」の必要条件であり、これが
/// `commit_names` に含まれていなければ命名規則側の抽出漏れ（例: 将来
/// `guarded_commit`/`finish_and_commit` のような `commit` 非接頭辞の名前へ改名
/// された場合）を検出できる。
fn assert_commit_names_cover_by_value_write_txn_params(src_dir: &Path, commit_names: &[String]) {
    let path = src_dir.join(COMMIT_BOUNDARY_MODULE_FILE);
    let content = std::fs::read_to_string(&path).expect("read commit_boundary.rs");
    for (name, params) in commit_boundary_pub_fn_signatures(&content) {
        let takes_write_txn_by_value = params.contains("redb::WriteTransaction")
            && !params.contains("&redb::WriteTransaction");
        if takes_write_txn_by_value {
            assert!(
                commit_names.iter().any(|n| n == &name),
                "pub(crate)/pub fn {name} in {COMMIT_BOUNDARY_MODULE_FILE} takes \
                 redb::WriteTransaction by value but is not recognized as a commit-shaped \
                 function by the \"commit\" name-prefix heuristic; update \
                 commit_boundary_call_names or its callers so this function's call sites are \
                 covered by the scan",
                name = name
            );
        }
    }
}

/// 走査対象の全ファイル中に、`commit_boundary` モジュールを別名で import する
/// エイリアス（例: `use crate::recovery::commit_boundary as cb;`）が存在しないこと
/// を確認する。エイリアス経由の呼び出し（`cb::commit(...)`）は、本テストが検出する
/// 「`commit_boundary::` 修飾つき呼び出し」にも「裸名呼び出し」にも一致せず走査から
/// 漏れるため、エイリアス import そのものを禁止することで fail-closed に倒す
/// （エイリアスが必要になった場合は本テストの走査ロジックへ対応を追加したうえで許可すること）。
fn assert_no_commit_boundary_module_alias_import(rs_files: &[PathBuf], src_dir: &Path) {
    for path in rs_files {
        let rel_name = path
            .strip_prefix(src_dir)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        if rel_name == COMMIT_BOUNDARY_MODULE_FILE {
            continue;
        }
        let content = std::fs::read_to_string(path).expect("read source file");
        assert!(
            !content.contains("commit_boundary as "),
            "{rel_name} imports commit_boundary under an alias, which escapes this test's \
             \"commit_boundary::\"-prefixed and bare-name call site scan; extend the scan logic \
             before introducing an alias import"
        );
    }
}

/// `use` 文の生文字列を、識別子（英数字・`_`）の並びだけを抜き出したトークン列へ
/// 変換する。空白・改行・`::`・`{`/`}`/`,` はすべて区切りとして落ちるため、
/// 複数行 `use` や `{commit as x, commit_and_finish}` のようなネスト braces を含む
/// import リストでも、識別子の並びだけを見れば alias 記法（`<name> as <alias>`）を
/// 一様に検出できる（[`assert_no_commit_boundary_fn_alias_import`] の下請け）。
fn use_stmt_tokens(stmt: &str) -> Vec<&str> {
    stmt.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|s| !s.is_empty())
        .collect()
}

/// 走査対象の全ファイル中に、`commit_boundary` の commit 系公開関数を「関数 alias
/// import」（例: `use crate::recovery::commit_boundary::commit as finish;`）で
/// 取り込む箇所が存在しないことを確認する。`line_has_bare_call` は import 元の関数名（`name`）でしか
/// 呼び出し箇所を探索しないため、alias 経由の呼び出し（`finish(write_txn)`）は裸名走査からも
/// モジュール修飾走査からも漏れる。`use` 文単位で生文字列を `;` まで切り出し（`use` 文の中に `;` を
/// 含む式は現れないため単純な文字列探索で境界を取れる）、[`use_stmt_tokens`] でトークン化して
/// `<commit 系関数名>` の直後トークンが `as` であるものを検出する。
/// [`assert_no_commit_boundary_module_alias_import`]（モジュール自体の alias import 禁止）と対になり、
/// alias 経路を包括的に禁止して fail-closed に倒す（alias が必要になった場合は本テストの走査ロジックへ
/// 対応を追加した上で許可すること）。
fn assert_no_commit_boundary_fn_alias_import(
    rs_files: &[PathBuf],
    src_dir: &Path,
    commit_names: &[String],
) {
    for path in rs_files {
        let rel_name = path
            .strip_prefix(src_dir)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        if rel_name == COMMIT_BOUNDARY_MODULE_FILE {
            continue;
        }
        let content = std::fs::read_to_string(path).expect("read source file");

        let mut search_from = 0usize;
        while let Some(rel) = content[search_from..].find("use ") {
            let start = search_from + rel;
            let after = &content[start..];
            let Some(semi_rel) = after.find(';') else {
                break;
            };
            let stmt = &after[..=semi_rel];
            search_from = start + semi_rel + 1;

            if !stmt.contains("commit_boundary") {
                continue;
            }
            let tokens = use_stmt_tokens(stmt);
            for window in tokens.windows(2) {
                let [tok, next] = window else { continue };
                if *next == "as" && commit_names.iter().any(|n| n == tok) {
                    panic!(
                        "{rel_name} imports commit_boundary::{tok} under an alias (`{tok} as \
                         ...`), which escapes this test's \"commit_boundary::\"-prefixed and \
                         bare-name call site scan; extend the scan logic before introducing an \
                         alias import"
                    );
                }
            }
        }
    }
}

/// `line` 中の `name(` が、`use` で import した裸名の関数呼び出しであるかを判定する
/// （モジュール修飾つき呼び出し `commit_boundary::name(` や、`.name(` のような
/// メソッド呼び出し、`fn name(` のような定義行は対象外）。
fn line_has_bare_call(line: &str, name: &str) -> bool {
    let needle = format!("{name}(");
    // 定義行（`pub(crate) fn commit_write_txn_guarded(` 等）は呼び出しではない。
    if line.contains(&format!("fn {needle}")) {
        return false;
    }
    let bytes = line.as_bytes();
    let mut search_from = 0usize;
    while let Some(rel) = line[search_from..].find(needle.as_str()) {
        let idx = search_from + rel;
        let preceding = if idx == 0 {
            None
        } else {
            bytes.get(idx - 1).copied()
        };
        let is_bare = match preceding {
            None => true,
            Some(b) => {
                let ch = b as char;
                // メソッド呼び出し（`.name(`）・モジュール修飾（`::name(`）・識別子の
                // 一部（例: `re_commit(` の `commit(` 誤検出防止）を除外する。
                !(ch == '.' || ch == ':' || ch.is_ascii_alphanumeric() || ch == '_')
            }
        };
        if is_bare {
            return true;
        }
        search_from = idx + needle.len();
    }
    false
}

#[test]
fn every_commit_boundary_commit_call_bumps_table_generation_or_is_allowlisted() {
    let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut rs_files = Vec::new();
    collect_rs_files(&src_dir, &mut rs_files);
    assert!(!rs_files.is_empty(), "no .rs files found under src/");

    let commit_names = commit_boundary_call_names(&src_dir);
    assert!(
        !commit_names.is_empty(),
        "no commit-shaped pub(crate) fn found in commit_boundary.rs; extraction logic is stale"
    );
    assert_commit_names_cover_by_value_write_txn_params(&src_dir, &commit_names);
    assert_no_commit_boundary_module_alias_import(&rs_files, &src_dir);
    assert_no_commit_boundary_fn_alias_import(&rs_files, &src_dir, &commit_names);
    let prefixed_needles: Vec<String> = commit_names
        .iter()
        .map(|n| format!("commit_boundary::{n}("))
        .collect();

    let mut checked_call_sites = 0usize;
    let mut allowlist_hits: std::collections::HashSet<(&str, u32)> =
        std::collections::HashSet::new();

    for path in &rs_files {
        let content = std::fs::read_to_string(path).expect("read source file");
        let lines: Vec<&str> = content.lines().collect();
        let rel_name = path
            .strip_prefix(&src_dir)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        let is_commit_boundary_module = rel_name == COMMIT_BOUNDARY_MODULE_FILE;

        for (idx, line) in lines.iter().enumerate() {
            let is_call_site = prefixed_needles.iter().any(|n| line.contains(n.as_str()))
                || (!is_commit_boundary_module
                    && commit_names
                        .iter()
                        .any(|n| line_has_bare_call(line, n.as_str())));
            if !is_call_site {
                continue;
            }
            checked_call_sites += 1;
            let line_no = (idx + 1) as u32;

            if let Some(entry) = ALLOWLIST
                .iter()
                .find(|(name, no)| *name == rel_name.as_str() && *no == line_no)
            {
                allowlist_hits.insert(*entry);
                continue;
            }

            // アローリスト外の呼び出しは、同一関数内で近傍（直前 60 行以内）に
            // `bump_table_generation_in_txn` を伴うことを要求する（関数の長さは
            // `tenant.rs::replace_typed_rows_by_text_key` が最長で、60 行あれば
            // 同一トランザクションのスコープ内に収まる。関数境界を跨いで誤検出
            // しないよう、直前に `pub`/`pub(crate) fn` の宣言行が現れたら
            // 探索を打ち切る）。
            let start = idx.saturating_sub(60);
            let mut has_bump = false;
            for l in lines[start..idx].iter().rev() {
                if l.contains("bump_table_generation_in_txn") {
                    has_bump = true;
                    break;
                }
                if (l.contains("fn ") && (l.contains("pub fn") || l.contains("pub(crate) fn")))
                    && !l.contains("bump_table_generation_in_txn")
                {
                    break;
                }
            }
            assert!(
                has_bump,
                "{}:{} calls commit_boundary::commit* without a preceding \
                 bump_table_generation_in_txn call and is not in the ALLOWLIST; either add the \
                 bump call before commit, or add (\"{}\", {}) to ALLOWLIST with a documented \
                 reason (this file's module doc comment)",
                rel_name, line_no, rel_name, line_no
            );
        }
    }

    assert!(
        checked_call_sites >= ALLOWLIST.len(),
        "expected to find at least as many commit_boundary::commit* call sites as ALLOWLIST \
         entries (found {checked_call_sites}); ALLOWLIST may be stale"
    );
    assert_eq!(
        allowlist_hits.len(),
        ALLOWLIST.len(),
        "some ALLOWLIST entries did not match any commit_boundary::commit* call site; \
         ALLOWLIST is stale (line numbers likely shifted) and must be updated"
    );
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}
