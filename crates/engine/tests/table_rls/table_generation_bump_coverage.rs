//! `crate::catalog::table_generation_in_txn`（テーブル単位の世代照合。`USING PLAN`
//! の I/O 前後照合が対象テーブルのみを見るための土台。TASK-77・SQL-5・codex-review
//! P1 再指摘・PR #266）の「呼び忘れ検出」構造テスト。
//!
//! `bump_table_generation_in_txn` のドキュメントコメント（`catalog.rs`）が挙げる
//! 契約は「対象テーブルの `CATALOG_TABLE`／`user_rows/{table_name}` を変更する
//! すべての write commit の直前で呼ぶ」だが、この契約はコンパイラでは強制されない
//! （呼び忘れても型エラーにならない）。呼び忘れは `USING PLAN` の世代照合が対象
//! テーブルの実変更を見逃す fail-open（テナント境界の失効検出漏れと同種の重大度。
//! `.claude/rules/security.md` P0「テナント分離の検査を外す/緩める/バイパス経路を
//! 作らない」に準ずる）に直結するため、`tests/isa.rs`
//! `unsafe_is_confined_to_isa_module_with_safety_comments` と同じ「ソーステキスト
//! 走査」の手法で、`crate::recovery::commit_boundary` の commit 系公開関数
//! （`commit`/`commit_and_finish`/`commit_write_txn_guarded`）の呼び出し箇所を
//! 悉皆列挙し、各呼び出し箇所が (a) 直前の近傍行に `bump_table_generation_in_txn`
//! 呼び出しを持つか、(b) 明示的なアローリスト（`user_rows/{table}` を経由しない
//! 旧・非テーブルスコープ経路であることが確認済みの箇所）に含まれることを固定する。
//! 新たな書き込み経路（新しい commit 呼び出し）を追加した場合、本テストが
//! アローリストへの追記または `bump_table_generation_in_txn` 呼び出しの追加を
//! 強制する。
//!
//! 走査対象の呼び出し形は 2 通り: `commit_boundary::commit_write_txn_guarded(...)`
//! のようなモジュール修飾つき呼び出しと、`crates/engine/src/txn.rs` のように
//! `use crate::recovery::commit_boundary::commit_write_txn_guarded;` で import した
//! うえで裸名（`commit_write_txn_guarded(...)`）で呼ぶ呼び出しの両方を検出する
//! （codex-review 再指摘・PR #266。裸名 import 経路は旧実装では悉皆走査から漏れて
//! おり、将来 import スタイルで `user_rows/{table}` を書く経路が追加された場合に
//! バンプ漏れを検出できない fail-open だった）。commit 系公開関数名は
//! [`commit_boundary_call_names`] が `recovery/commit_boundary.rs` のソースから
//! 機械的に取得するため、関数追加時に本ファイルを個別に追随する必要はない。
//! `recovery/commit_boundary.rs` 自身の中で行われる裸名呼び出し（モジュール内部の
//! 委譲実装。例: `commit_write_txn_guarded` から `commit` への委譲）はモジュール
//! 修飾を要求しない自己参照であり、上記の「import 漏れ検出」の対象外のため
//! 裸名走査からは除外する（モジュール修飾つき呼び出しの走査は他ファイルと同様に
//! 及ぶ）。
//!
//! `assert_no_commit_boundary_module_alias_import` はモジュール自体の alias
//! import（`use ...commit_boundary as cb;`）のみを禁止しており、関数単位の alias
//! import（`use ...commit_boundary::commit as finish;` → `finish(write_txn)`）は
//! 対象外だった（codex-review P1 再指摘・PR #266）。`assert_no_commit_boundary_fn_alias_import`
//! がこの経路も禁止し、alias import 全般を fail-closed に倒す。

use std::path::{Path, PathBuf};

/// commit_boundary モジュール自身の定義ファイル（走査対象ではあるが、裸名呼び出し
/// 走査からは除外する。モジュール冒頭の doc コメント参照）。
const COMMIT_BOUNDARY_MODULE_FILE: &str = "recovery/commit_boundary.rs";

/// `commit_boundary::commit(...)` 系の呼び出しを直接行うが、意図的に
/// `bump_table_generation_in_txn` を伴わない箇所（呼び出し元ファイル名・行番号）。
///
/// - `storage.rs` の `Storage::put`/`Storage::put_batch`: `storage.rs::ROWS_TABLE`
///   （旧・非テーブルスコープの単一 redb テーブル）を書く経路で、`catalog.rs`
///   の `user_rows/{table_name}` とは別テーブル。SQL 表層（`USING PLAN` を含む
///   すべてのクエリ実行）は `user_rows/{table_name}` のみを読み、`ROWS_TABLE`
///   を経由しない（`crates/engine/src/sql/exec.rs`・`arena.rs`・`rls.rs` に
///   `ROWS_TABLE` への直接依存がないことをコメントで確認済み。PR #266 レビュー
///   対応）。
/// - `recovery/panic_hook.rs`: `#[cfg(test)]` 内のテスト fixture が
///   `storage.rs::ROWS_TABLE` へ直接書き込む箇所で、上記と同じ理由で対象外。
/// - `txn.rs` の `WriteTxn::commit`/`BatchWriteTxn::commit`
///   （`commit_write_txn_guarded` を裸名 import で呼ぶ。codex-review 再指摘・
///   PR #266 で新たに悉皆走査へ含まれるようになった呼び出し箇所）:
///   これらが書き込むのも `WriteTxn::put`/`BatchWriteTxn::put` 経由の
///   `storage.rs::ROWS_TABLE`（`txn.rs` 冒頭の import 一覧・`ROWS_TABLE` 使用箇所
///   参照）であり、上記の `storage.rs` エントリと同一テーブル・同一理由で
///   `user_rows/{table_name}` を経由しない旧・非テーブルスコープ経路のため対象外。
const ALLOWLIST: &[(&str, u32)] = &[
    // Issue #849（`Storage::begin_write_txn` choke point 追加）で `Storage::put`/
    // `Storage::put_batch` の行番号が移動したための追随（旧: 553／584）。
    // Issue #865（PR #989 マージ）で `MAX_METADATA_LEN` のドキュメンテーション
    // コメントが `pub(crate)` 化に伴い増量し、行番号がさらに移動したための追随
    // （旧: 648／679）。
    // Issue #942（SQL-31・TASK-221。`writer_gate` choke point 追加）で
    // `Storage::put`/`Storage::put_batch` の行番号がさらに移動したための追随
    // （旧: 652／683）。
    // Issue #1179（`storage::read_source` モジュール宣言の追加）で行番号が移動したための追随（旧: 804／835）。
    // Issue #1128（`begin_partitioned_chunk_txn` の追加）で行番号が移動したための追随（旧: 820／851）。
    // TABLE-44・Issue #1684（`Storage::from_db`・`open_with_backend` の追加）で行番号が移動した
    // ための追随（旧: 930／961）。
    // Issue #1690（`Storage::sequence_allocator` の追加）で行番号が移動したための追随（旧: 950／981）。
    // PR #2566 レビュー対応（一時 DB 判定 `Storage::is_temp_scoped` の追加。+12 行）で追随（旧: 963／994）。
    // Issue #1958（`begin_explicit_write_txn_nowait` の追加。+20 行）の取り込みでさらに移動。 Issue #2879（storage.rs への +1 行）で移動。
    // Issue #2151（`snapshot` モジュール宣言・`snapshot_export_busy` フィールド・`export_snapshot` の追加。+18 行）で追随（旧: 1164／1198）。
    // 追加した書き出しの commit は redb の別ファイル `Database` に対するもので commit_boundary を通らず、本一覧の対象外。
    // Issue #2155（`integrity` モジュール宣言・再公開の追加。+4 行）で追随。
    // Issue #3355（`catalog.rs` への `view_write_fingerprint_in_read_txn` の追加。+30 行）で `catalog.rs` の後続エントリが移動したための追随（旧: +30 行前の値）。
    // Issue #2155（`catalog.rs` への `count_undecodable_index_entries` の追加。+25 行）で `catalog.rs` の各エントリが移動したための追随。
    // Issue #3067（変更ログの土台。`GatedWriteTxn`・`CommitParts` への `capture` 追加、`Storage::change_log`、
    // `enable_change_log` の追加）で行番号が移動したための追随（旧: 1182／1216）。
    // Issue #3068（書き込み点の移行。各ファイルへの `CaptureWriteTxn` の import 追加と、`*_logged` への置換に
    // 伴う rustfmt の折り返しで行番号が移動したための追随。以降の `catalog.rs`・`tenant.rs`・
    // `catalog/*.rs` の各エントリも同じ理由で移動している）。
    // Issue #3069（`change_log_on_disk`・連続性検査・保留した移行の追加）で行番号が移動したための追随。
    // Issue #2167（アーカイブ・保持の公開 API と `begin_maintenance_txn` の追加。+44 行）で追随（旧: 1348／1382）。
    ("storage.rs", 1598), // Issue #3135（作業ディレクトリの宣言と予約名判定の再公開。+2 行）で追随（旧: 1614）。 Issue #3136（再公開の追加。+3 行）で追随（旧: 1611）。 Issue #3132（PromoteError 等の再公開。+1 行）で追随（旧: 1610）。 Issue #3101（panic_boundary 追加。+10 行）で追随（旧: 1600）。 予約名判定の公開（+3 行）で追随。 Issue #2176（+1）で追随。 Issue #3094 で +4 行追随（旧: 1592）。 base 取り込み（Issue #3125 系の +3 行）で追随（旧: 1589）。Issue #3099（export_incremental_with_archive。+22 行）で追随（旧: 1567）。Issue #3093 で追随（旧: 1566）。Issue #3092 で追随（旧: 1543）。Issue #3091 で追随（旧: 1477）。Issue #2174（begin_replica_apply_txn 等。+22 行）で追随（旧: 1420／1454）
    // Issue #2175（読み取りレプリカの `read_replica` フラグ等。+35 行）で追随（旧: 1442／1476／1200）。対象は変わらない。
    ("storage.rs", 1632), // Issue #3135（作業ディレクトリの宣言と予約名判定の再公開。+2 行）で追随（旧: 1648）。 Issue #3136（再公開の追加。+3 行）で追随（旧: 1645）。 Issue #3132 で追随（旧: 1644）。 Issue #3101 で追随（旧: 1634）。 予約名判定の公開（+3 行）で追随。 Issue #2176（+1）で追随。 Issue #3094 で +4 行追随（旧: 1626）。 base 取り込み（Issue #3125 系の +3 行）で追随（旧: 1623）。Issue #3099 で追随（旧: 1601）。Issue #3093 で追随（旧: 1600）。Issue #3092 で追随（旧: 1577）。Issue #3091 で追随（旧: 1511）
    // Issue #3067: `Storage::enable_change_log` が DB 識別子の永続化に使う保守 commit
    // （`commit_boundary::commit_maintenance`）。書き込むのは `change_log_meta` 表だけで、`CATALOG_TABLE`・
    // `user_rows` には触れず、世代も進めない（バンプ対象の表が構造的に存在しない）。
    // Issue #2174（`begin_replica_apply_txn` の追加。+1 行）で追随（旧: 1199）。
    ("storage.rs", 1272), // Issue #3135（作業ディレクトリの宣言と予約名判定の再公開。+2 行）で追随（旧: 1288）。 Issue #3136（再公開の追加。+3 行）で追随（旧: 1285）。 Issue #3132 で追随（旧: 1284）。 Issue #3101 で追随（旧: 1274）。 予約名判定の公開（+3 行）で追随。 Issue #2176（+1）で追随。 Issue #3093 で追随（旧: 1265）。Issue #3092 で追随（旧: 1257）。Issue #3091（`enable_change_log_with_unarchived_limit` の追加）で追随（旧: 1224） // Issue #3094 で +4 行追随
    // Issue #3091: `Storage::apply_unarchived_limit` が未アーカイブ量の数え値の数え直しを書く保守 commit。
    // 書き込むのは変更ログのメタ表（数え値）だけで、`CATALOG_TABLE`・`user_rows` には触れず、
    // 世代も進めない（バンプ対象の表が構造的に存在しない）。
    ("storage.rs", 1313), // Issue #3135（作業ディレクトリの宣言と予約名判定の再公開。+2 行）で追随（旧: 1329）。 Issue #3136（再公開の追加。+3 行）で追随（旧: 1326）。 Issue #3132 で追随（旧: 1325）。 Issue #3101 で追随（旧: 1315）。 予約名判定の公開（+3 行）で追随。 Issue #2176（+1）で追随。 Issue #3093 で追随（旧: 1306）。Issue #3092 で追随（旧: 1298） // Issue #3094 で +4 行追随
    // Issue #3067: `storage/change_log.rs` のテスト内の commit 入口（`commit_result`・`commit_maint`）。
    // 変更ログの `change_log` 表・メタ表と任意の試験用 redb 表だけを書くテスト fixture で、
    // `user_rows/{table_name}` を経由しないため対象外。
    // Issue #2167: `storage/change_log/archive.rs` の保守 commit（アーカイブ済み水位の更新と水位以下の
    // 刈り込み）。書き込むのは `change_log_meta`・`change_log` 表だけで、`CATALOG_TABLE`・`user_rows` には
    // 触れず、世代も進めない（バンプ対象の表が構造的に存在しない）。
    ("storage/change_log/archive.rs", 1303), // 確認用ファイル名の移設（-10 行）で追随。 Issue #3094（一時名の掃除の追加）で追随（旧: 1170）。Issue #3103（SegmentReader::open の fd 基準化）で追随（旧: 1219）。base 取り込みで +1 行（1226 から）
    // Issue #3093: `Storage::disable_change_log` の保守 commit。削除するのは `change_log`・`change_log_meta`
    // 表だけで、`CATALOG_TABLE`・`user_rows` には触れず、世代も進めない（バンプ対象の表が構造的に存在しない）。
    ("storage/change_log/disable.rs", 163),
    // Issue #3132: `Storage::promote_replica` の保守 commit（レプリカ昇格）。書き込むのは timeline 分岐に伴う
    // `change_log_meta`・`change_log` 表だけで、`CATALOG_TABLE`・`user_rows` には触れず、世代も進めない
    // （バンプ対象の表が構造的に存在しない。表データを変えず capture 対象外）。
    ("storage/change_log/promote.rs", 124),
    // Issue #2448（復元の世代番号。RECOVER-17）: `Storage::advance_restore_generation` の保守 commit。
    // 書き込むのは `restore_generation` 専用表だけで、`CATALOG_TABLE`・`user_rows` には触れず、
    // 世代も進めない（バンプ対象の表が構造的に存在しない）。
    // Issue #3105: モジュール doc の追記で行が動いた（commit 内容は不変）。
    ("storage/restore_generation.rs", 153), // Issue #3100: timeline 分岐（`change_log_meta`・`change_log` 表の書き換え。`CATALOG_TABLE`・`user_rows` には触れず世代も進めない）の呼び出し追加で追随（旧: 147・151）
    // Issue #2174（レプリカの適用ループ。RECOVER-15）: `Storage::apply_replicated_records` の保守 commit。
    // 適用するのはプライマリが commit したレコード本体（表の物理的な差分）で、`CATALOG_TABLE` 内の
    // テーブル世代もプライマリ側のバンプ結果が同じレコードに含まれて複製される。レプリカ側で
    // 独自にバンプするとプライマリとの世代が食い違うため、ここでは呼ばない（`user_rows/{table}` の変更は
    // 必ず同じレコードの世代更新を伴う。伴わない場合の検出はプライマリ側の本テストが担う）。
    ("storage/change_log/replica_apply.rs", 213), // Issue #2176 で追随（旧: 214）
    ("storage/change_log.rs", 1973), // Issue #3709（ROLLBACK TO の取り込み状態の復元。+113 行）で追随（旧: 1876）。 Issue #3639（候補の要素数の数え方を 1 か所へ。-7 行）で追随（旧: 1883）。 Issue #3639（符号化後の大きさでの表現選択・取り消した表名の上限・大きさ計算の共有。+137 行）で追随（旧: 1746）。 Issue #3639（取り消した表の判定を後段へ回す。+14 行）で追随（旧: 1732）。 Issue #3639（要素数の数え直し。+4 行）で追随（旧: 1728）。 Issue #3639（全行記録の代替判定の追加。+105 行）で追随（旧: 1623）。 Issue #3639（基底にも最終にも無いキーを除く読み取りの呼び出し。+6 行）で追随（旧: 1617）。 Issue #3622（表イベントの水位の関数追加。+14 行）で追随（旧: 1603）。 Issue #3132（promote の mod 宣言。+1 行）で追随（旧: 1602）。 Issue #3100 の mod 宣言追加で追随（旧: 1601）。 Issue #2176・Issue #2245 の mod 宣言追加で追随（旧: 1597）。Issue #3091 のテスト fixture 追加で追随（旧: 1582）
    ("storage/change_log.rs", 1981), // Issue #3709 で追随（旧: 1884）。 Issue #3639 で追随（旧: 1891）。 Issue #3639 で追随（旧: 1754）。 Issue #3639 で追随（旧: 1740）。 Issue #3639 で追随（旧: 1736）。 Issue #3639 で追随（旧: 1631）。 Issue #3639 で追随（旧: 1625）。 Issue #3622 で追随（旧: 1611）。 Issue #3132 で追随（旧: 1610）。 Issue #3100 で追随（旧: 1609）。 Issue #2176（+1）・Issue #2245 で追随（旧: 1605）。Issue #3091 で追随（旧: 1590）
    ("recovery/panic_hook.rs", 376),
    ("txn.rs", 203),
    ("txn.rs", 340),
    // `Storage::create_enum_type`（TABLE-14・TASK-198、Issue #890）: 新規
    // ENUM 型の登録は [`ENUM_TYPES_TABLE`]（`catalog.rs`）のみを書き、
    // `CATALOG_TABLE`／`user_rows/{table_name}` のいずれにも触れない。新規
    // 型は定義時点で参照列を 1 つも持ち得ない（型が存在しない列は宣言でき
    // ない）ため、影響を受けるテーブルが構造的に存在せずバンプ対象がない。
    // Issue #890 実装後の base（main）マージ取り込み（ARRAY 列型・Issue #888）で
    // `catalog.rs` に行が追加され、以下 2 件の行番号がさらに移動したための追随
    // （旧: 1403／1482）。PR #1015 レビュー対応（`RESERVED_TYPE_NAMES` へ
    // `enum`／`array` を追加）でさらに 5 行増え、再度追随（旧: 1506／1585）。
    // 追加され、再度追随（旧: 1511／1590）。Issue #884（DATE／TIMESTAMP 列型）の
    // base（main）取り込みマージで `catalog.rs` 冒頭側にさらに行が追加され、
    // 再度追随（旧: 1540／1619）。PR #1007（Issue #882・REAL/DOUBLE 列型）・
    // Issue #885（NUMERIC / DECIMAL 列型）・Issue #887（UUID 列型）の base
    // 取り込みマージ・Issue #881（INTEGER／BIGINT 列型）マージ取り込みで
    // `catalog.rs` に行が追加され、再度追随
    // （旧: 1567／1591／1639／1653／1677）。Issue #901（`ALTER TABLE ... DROP
    // COLUMN`／`ALTER COLUMN ... TYPE` の追加。`DroppedSlot`／`PhysicalSlot`・
    // `Storage::alter_table_drop_column`／`alter_table_widen_numeric_precision`）
    // で `catalog.rs` 冒頭側に行が追加され、再度追随（旧: 1701）。Issue #899
    // （CREATE TABLE 構文）・Issue #902（`DROP TABLE` の DDL 実行権限ゲート）の
    // base 取り込みマージで `catalog.rs` 冒頭側・`Storage::drop_table` の
    // ドキュメンテーションコメントが増え、以下 2 件の行番号がさらに移動した
    // ための追随（旧: 2173／2252）。PR #1045 レビュー対応（`TableSchema` の
    // 公開 API 互換性ドキュメンテーションコメント追加、Issue #901）で
    // `catalog.rs` 冒頭側にさらに 7 行追加され、再度追随（旧: 2177／2256）。
    // Issue #995（`VECTOR` 列を持たないテーブルへの INSERT 系書き込み受理）の
    // base 取り込みマージで `TableSchema::validate_embedding_dim`／
    // `validate_row_embedding_dim`・`Storage::insert_row_into_table`／
    // `insert_typed_row` のドキュメンテーションコメントが計 33 行増え、以下
    // 2 件の行番号がさらに移動したための追随（旧: 2184／2263）。PR #1044
    // レビュー対応（`DROP TABLE` 配線済み記述への訂正コメント）で `catalog.rs`
    // 冒頭側にさらに 2 行増え、再度追随（旧: 2217／2296）。
    // Issue #942（SQL-31・TASK-221。`convert_storage_error` ドキュメント拡充）の
    // 取り込みで行番号がさらに移動したための追随（旧: 2225）。TABLE-18・
    // SQL-23・TASK-205（Issue #909。`VIEWS_TABLE`・`Storage::create_view`／
    // `drop_view` 追加）と Issue #942 系変更の base（main）取り込みマージ統合・
    // PR #1048 レビュー対応（`Storage::create_view` の `body_sql`／
    // `base_relation` 自己検証追加、codex-review 指摘）で `catalog.rs` 冒頭側に
    // さらに行が追加され、再度追随（旧: 2543）。Issue #903（`PRIMARY KEY`
    // 宣言構文）・Issue #904（NOT NULL／DEFAULT 宣言構文。カタログ v4・v5 形式）
    // の base（main）取り込みマージ（PR #1048 手動統合）で `catalog.rs` 冒頭側に
    // さらに行が追加され、再度追随。Issue #900（`CatalogError::TooManyColumns`
    // 追加）の base 取り込みマージで以下 4 件がさらに 12 行移動し再度追随
    // （旧: 3147／3226／3303／3331）。
    // Issue #905（UNIQUE 制約。`UniqueConstraint`・カタログ v6・
    // `Storage::alter_table_add_unique_constraint` 等）の base 取り込みマージで
    // `catalog.rs` 冒頭側に行が追加され、再度追随（旧: 3159）。
    // TASK-206・INDEX-7（Issue #908。索引宣言の追加）の取り込みで再度追随
    // （旧: 3506）。
    // Issue #906（`CHECK` 制約。`CheckConstraint`・カタログ v7 等）の取り込みで
    // 再度追随（旧: 3854）。
    // Issue #907（`FOREIGN KEY` 制約。`ForeignKeyDef`・カタログ v8 等）の追加で
    // 再度追随（旧: 4138）。Issue #1067（`ALTER TABLE ADD／DROP CONSTRAINT
    // UNIQUE` と制約名。`UniqueConstraint` への名前追加・カタログ v9・
    // `Storage::alter_table_add_named_unique_constraint`／
    // `alter_table_drop_constraint` 新設等）で `catalog.rs` 冒頭側に行が
    // 追加され、再度追随（旧: 4676）。
    // Issue #1070（永続一意索引化。`user_uniq_table_name`／`user_uniq_table_def`
    // ヘルパ・`unique_key_tag` ドキュメンテーションコメントの追加）と
    // Issue #1073（UNIQUE 制約の対象型拡張。`is_unique_constraint_allowed`・
    // `unique_key_tag`・型ごとの正準キー生成のドキュメンテーションコメント
    // 追加）で `catalog.rs` 冒頭側に行が追加され、再度追随（旧: 4676）。
    // Issue #1076（`FOREIGN KEY` の参照アクション）・Issue #1077（`MATCH`・
    // 遅延属性フィールド追加。カタログ v10 の新設）の統合マージで
    // `catalog.rs` 冒頭側に行が追加され、再度追随（旧: 4713／4912）。
    // PR #1138 codex-review 指摘対応（Issue #1076。カタログ v9 `fk:` 行の
    // 5／7 フィールド後方互換パーサー追加）で `catalog.rs` 冒頭側に行が追加され、
    // 再度追随（旧: 5099）。Issue #1079（同上。base 取り込みマージで
    // `catalog.rs` 冒頭側の行数が 1 行減り）再度追随（旧: 5132）。
    // Issue #1067 レビュー対応（`alter_table_drop_constraint` の添字アクセスを
    // `get()` に置換）で `catalog.rs` 冒頭側に行が追加され、再度追随。
    // Issue #1147（codex-review／Cursor Bugbot 指摘: 本 PR〔#1067〕が main
    // 既存の v9〔#1076／#1077 の FK オプション形式〕を UNIQUE 制約名の意味で
    // 再定義していた互換性破壊の修正。v9 の意味を維持したまま v10／v11 を
    // 新設し、本 PR の base（main）取り込みマージで両系統の版選択ロジックを
    // 統合したことで `catalog.rs` 冒頭側の行数が変化）で再度追随（旧: 5656）。
    // codex-review 指摘対応（PR #1147。v11 `fk:` 行フィールド数コメント訂正）で
    // `catalog.rs` 冒頭側に行が追加され、再度追随（旧: 5656）。Issue #1065
    // （索引宣言を ScalarIndex・HNSW 索引の構築対象へ反映。PR #1124）との
    // base（main）取り込みマージで再度追随。
    // Issue #1068（`ALTER TABLE ADD／DROP CONSTRAINT CHECK`。`AlterCheckError`・
    // `Storage::alter_table_add_check_constraint` の追加で `catalog.rs` 冒頭側に
    // 行が追加され、再度追随（旧: 5938）。
    // Issue #1123（perf(engine): UNIQUE・主キー検査の永続一意索引化）の
    // base（main）取り込みマージで `catalog.rs` 冒頭側に行が追加され、
    // 再度追随。
    // Issue #1069（ALTER TABLE ADD／DROP CONSTRAINT FOREIGN KEY と制約名。
    // PR #1156）・Issue #1071（FOREIGN KEY 参照整合性検査の索引化）・
    // Issue #1154（索引カタログ専用世代カウンタ追加。PR #1159）・
    // Issue #1066（EXPLAIN の使用索引名露出。PR #1155／#1158）の
    // base（main）取り込みマージで `catalog.rs` 冒頭側の行数が変化し、
    // 再度追随。
    // Issue #1068 レビュー対応（`alter_table_add_check_constraint` の明示名
    // 衝突判定・既定名の衝突回避が FOREIGN KEY 実名を見落としていた欠落の
    // 是正で `catalog.rs` にドキュメンテーションコメントが追加され、
    // 再度追随。
    // Issue #1179（`ReadSource` 対応のシグネチャ変更）で行番号が +3 移動したための追随（main 取り込み後の値）。
    // Issue #1192（ビュー本文の受理形拡大。`catalog.rs` の view 検査追加）で行番号が移動したための追随。
    // Issue #1194（`CREATE TYPE`/`DROP TYPE` の SQL 表層公開。`catalog.rs` の
    // ドキュメンテーションコメント更新のみ）で行番号が +1 移動したための追随。
    // Issue #1195（制約名衝突の 42710 写像。`CatalogError` のドキュメンテーション
    // コメント更新のみ）でさらに +1 移動したための追随。
    // Issue #1280・#1281・#1282（TIMESTAMP・UUID・ENUM 列の DEFAULT。`catalog.rs` 側に行が追加）でさらに追随。
    // Issue #1337（JSON／JSONB 列の DEFAULT。`catalog.rs` 側に行が追加）でさらに追随（旧: 7557）。
    // Issue #1361（列型拡大変換の行書き換え。`catalog.rs` に行が追加）でさらに追随（旧: 7754）。
    // Issue #1364（名前付き主キー・カタログ v13。`catalog.rs` に行が追加）で追随（旧: 7811）。
    // Issue #1373（BYTEA 列の DEFAULT。`catalog.rs` に行が追加）で一括追随（+104 行。旧: 8001）。
    // Issue #1411（評価後射影形ビューの連鎖・DAG 深さ。`catalog.rs` に行が追加）で追随（旧: 8275）。
    // Issue #1427（CHECK 参照列の拡大変換受理。`catalog.rs` に行が追加）で追随（旧: 8395）。
    // Issue #1436（連鎖本文の式述語の保留・再検証。`catalog.rs` に行が追加）で一括追随（旧: 8458/8539/8670/8703）。
    // Issue #1548（`ArrayType::with_max_len`・`alter_table_add_column_with_limit`。`catalog.rs` に行が追加）で一括追随（+30 行。旧: 8538/8619/8758/8791）。
    // Issue #2304（型名エイリアス BOOL・FLOAT の予約名追加。`catalog.rs` に行が追加）で一括追随（+3 行。旧: 8568/8649/8788/8821）。
    // Issue #1563（VARCHAR(n)／CHAR(n) の宣言。`catalog.rs` に行が追加）で一括追随（+65 行。旧: 8680/8761/8900/8933）。
    // Issue #1569（TIME 列の codec・DEFAULT 型タグ許容。`catalog.rs` に行が追加）で一括追随（+23 行。旧: 9124/9205/9344/9377）。
    // Issue #1579（INTERVAL 列型の宣言。`catalog.rs` に行が追加）で一括追随（+21 行。旧: 9483/9564/9703/9736）。
    // Issue #1619（RENAME COLUMN。`catalog.rs` に行が追加）で一括追随（+167 行。旧: 9568/9649/9788/9821）。
    // Issue #1620（RENAME COLUMN の制約・索引追随。`catalog.rs` に行が追加）で追随（+102 行。旧: 9830）。
    // Issue #1627（補完値と INSERT 既定値の分離。`catalog.rs` に行が追加）で追随（+220 行）。
    // Issue #1628（ALTER COLUMN SET／DROP DEFAULT。`catalog.rs` に行が追加）で追随（+92 行。旧: 10333）。
    // Issue #1632（ALTER COLUMN DROP NOT NULL。`catalog.rs` に行が追加）で追随（+79 行。旧: 10425）。
    // Issue #1636（ALTER COLUMN TYPE の書き換え変換。`catalog.rs` に行が追加）で追随（+51 行。旧: 10882）。
    // Issue #1621（RENAME COLUMN のビュー定義追随。`catalog.rs` に行が追加）で一括追随（+118 行。旧: 10933/11014/11153/11186）。
    // Issue #1623（RENAME TO。`catalog.rs` に行が追加）で一括追随（+7 行。旧: 11228/11309/11448/11481）。
    // Issue #1639（DROP TABLE の複数指定。`catalog.rs` に行が追加）で追随（+118 行）。
    // Issue #1624（RENAME TO の索引・FK・制約追随。`catalog.rs` に行が追加）で一括追随（+79 行。旧: 11412/11493/11632/11665）。
    // Issue #1659（CREATE VIEW の列別名。`catalog.rs` に行が追加）で追随（+101 行。旧: 11169）。（main 取り込み後の再追随）
    // Issue #1664（MATERIALIZED VIEW の列 DDL ガード・TableLookup 追加）で catalog.rs の 5 エントリを +28 行追随（旧: 12373／12454／12563／12635／13017）。
    // Issue #1661（OR REPLACE の依存ビュー再検証）＋ main 取り込みで catalog.rs の全エントリを再計算（drop_tables 10204／create_enum_type 12585／drop_enum_type 12666／create_view 12775／drop_view 12847／create_or_replace 13243）。
    // Issue #1648（式索引の永続形 v4・`create_index_bound`・列依存ヘルパー。`catalog.rs` に行が追加）で一括追随（旧: 10204／12585／12666／12775／12847／13243）。
    // Issue #1651（式索引の UNIQUE・列変更への追随。`catalog.rs` に行が追加）で一括追随（旧: 10597／12994／13075／13184／13257／13779）。
    // Issue #1651（式索引の UNIQUE・失効管理。`catalog.rs` に行が追加）で一括追随（旧: 13274／13355／13464／13537／14080／10874）。
    // Issue #2206（GIN 相当索引の宣言。`catalog.rs` に行が追加）で catalog.rs 全エントリを追随。
    ("catalog.rs", 17558),
    // `Storage::drop_enum_type`（同上）: 削除前に依存列（当該型を参照する
    // `ColumnType::Enum` 列）が 1 つも無いことを `dependent_tables_in_txn`
    // で検証済みのため、こちらも `CATALOG_TABLE`／`user_rows/{table_name}`
    // のいずれにも触れない（`alter_enum_type_add_value` の commit 呼び出しは
    // 依存テーブルの世代を明示的に進行させるため ALLOWLIST 対象外のまま）。
    // Issue #901 の行追加で再度追随（旧: 1780）。Issue #902 の base 取り込み
    // マージでさらに追随（旧: 2252）。PR #1045 レビュー対応（同上）で再度
    // 追随（旧: 2256）。Issue #995 の base 取り込みマージでさらに追随
    // （旧: 2263）。PR #1044 レビュー対応（同上）でさらに追随（旧: 2296）。
    // TABLE-18・SQL-23・TASK-205（Issue #909）の行追加で さらに追随
    // （旧: 2304）。本 PR（#909）の base（main）取り込みマージ（Issue #901
    // 系変更との統合）で再度追随（旧: 2566）。PR #1048 レビュー
    // 対応（同上）で再度追随（旧: 2609）。Issue #942（SQL-31・TASK-221）系
    // 変更との base（main）取り込みマージ統合で再度追随（旧: 2622）。
    // Issue #903・#904 の base（main）取り込みマージで再度追随。
    // Issue #905（UNIQUE 制約。`UniqueConstraint`・カタログ v6・
    // `Storage::alter_table_add_unique_constraint` 等）の base 取り込みマージで
    // `catalog.rs` 冒頭側に行が追加され、再度追随（旧: 3238）。
    // TASK-206・INDEX-7（Issue #908。索引宣言の追加）の取り込みで再度追随
    // （旧: 3585）。
    // Issue #906（`CHECK` 制約。`CheckConstraint`・カタログ v7 等）の取り込みで
    // 再度追随（旧: 3933）。
    // Issue #907（`FOREIGN KEY` 制約。`ForeignKeyDef`・カタログ v8 等）の追加で
    // 再度追随（旧: 4217）。Issue #1067（同上）で再度追随。
    // Issue #1073（同上。UNIQUE 制約の対象型拡張）で再度追随（旧: 4755）。
    // Issue #1076／#1077（同上。参照アクション・`MATCH`・遅延属性フィールド
    // 追加。カタログ v10 の新設の統合マージ）で再度追随（旧: 4792／4991）。
    // PR #1138 codex-review 指摘対応（同上。カタログ v9 `fk:` 行の後方互換
    // パーサー追加）で再度追随（旧: 5178）。Issue #1079（同上。base 取り込み
    // マージで `catalog.rs` 冒頭側の行数が 1 行減り）再度追随（旧: 5211）。
    // Issue #1067 レビュー対応（同上。`get()` 置換）で再度追随。
    // Issue #1147（同上。v9 互換性破壊の修正で `catalog.rs` 冒頭側の行数が
    // 変化）で再度追随（旧: 5735）。codex-review 指摘対応（同上）で再度追随
    // （旧: 5743）。Issue #1065（同上）との base（main）取り込みマージで
    // 再度追随。
    // Issue #1068（`ALTER TABLE ADD／DROP CONSTRAINT CHECK`。`AlterCheckError`・
    // `Storage::alter_table_add_check_constraint` の追加で `catalog.rs` 冒頭側に
    // 行が追加され、再度追随（旧: 6017）。
    // Issue #1123（perf(engine): UNIQUE・主キー検査の永続一意索引化）の
    // base（main）取り込みマージで `catalog.rs` 冒頭側に行が追加され、
    // 再度追随。
    // Issue #1069（ALTER TABLE ADD／DROP CONSTRAINT FOREIGN KEY と制約名。
    // PR #1156）・Issue #1071（FOREIGN KEY 参照整合性検査の索引化）・
    // Issue #1154（索引カタログ専用世代カウンタ追加。PR #1159）・
    // Issue #1066（EXPLAIN の使用索引名露出。PR #1155／#1158）の
    // base（main）取り込みマージで `catalog.rs` 冒頭側の行数が変化し、
    // 再度追随。
    // Issue #1068 レビュー対応（`alter_table_add_check_constraint` の明示名
    // 衝突判定・既定名の衝突回避が FOREIGN KEY 実名を見落としていた欠落の
    // 是正で `catalog.rs` にドキュメンテーションコメントが追加され、
    // 再度追随。
    // Issue #1192（ビュー本文の受理形拡大。`catalog.rs` の view 検査追加）で行番号が移動したための追随。
    // Issue #1280・#1282 で追随。
    // Issue #1337 で追随（旧: 7636）。
    // Issue #1361 で追随（旧: 7835）。
    // Issue #1364（名前付き主キー・カタログ v13。`catalog.rs` に行が追加）で追随（旧: 7892）。
    // Issue #1411（評価後射影形ビューの連鎖・DAG 深さ。`catalog.rs` に行が追加）で追随（旧: 8356）。
    // Issue #1427（CHECK 参照列の拡大変換受理。`catalog.rs` に行が追加）で追随（旧: 8476）。
    // Issue #1620（RENAME COLUMN の制約・索引追随。`catalog.rs` に行が追加）で追随（+102 行。旧: 9911）。
    // Issue #1627（補完値と INSERT 既定値の分離。`catalog.rs` に行が追加）で追随（+220 行）。
    // Issue #1628（ALTER COLUMN SET／DROP DEFAULT。`catalog.rs` に行が追加）で追随（+92 行。旧: 10414）。
    // Issue #1632（ALTER COLUMN DROP NOT NULL。`catalog.rs` に行が追加）で追随（+79 行。旧: 10506）。
    // Issue #1636（同上）で追随（+51 行。旧: 10963）。
    // Issue #1639（DROP TABLE の複数指定。`catalog.rs` に行が追加）で追随（+118 行）。
    // Issue #1624（RENAME TO の索引・FK・制約追随。`catalog.rs` に行が追加）で一括追随（+79 行。旧: 11412/11493/11632/11665）。
    // Issue #1659（CREATE VIEW の列別名。`catalog.rs` に行が追加）で追随（+101 行。旧: 11250）。
    // Issue #3547（Tx 内 ENUM 型の存在確認。`catalog.rs` に +39 行）で追随（17068→17107・17161→17200・17283→17322・18135→18174）。
    ("catalog.rs", 17710),
    // `Storage::create_view`（TABLE-18・SQL-23・TASK-205、Issue #909）: ビューは
    // `[VIEWS_TABLE]` のみを書き、`CATALOG_TABLE`／`user_rows/{table_name}` の
    // いずれにも触れない（行を持たない非マテリアライズド定義のため対象
    // テーブルが存在せずバンプ対象がない）。PR #1048 レビュー対応（同上）で
    // 再度追随（旧: 2627）。Issue #942 系変更との base（main）取り込みマージ
    // 統合で再度追随（旧: 2686）。Issue #903・#904 の base（main）取り込み
    // マージで再度追随（旧: 2699）。
    // Issue #905（UNIQUE 制約。`UniqueConstraint`・カタログ v6・
    // `Storage::alter_table_add_unique_constraint` 等）の base 取り込みマージで
    // `catalog.rs` 冒頭側に行が追加され、再度追随（旧: 3315）。
    // TASK-206・INDEX-7（Issue #908。索引宣言の追加）の取り込みで再度追随
    // （旧: 3662）。
    // Issue #906（`CHECK` 制約。`CheckConstraint`・カタログ v7 等）の取り込みで
    // 再度追随（旧: 4014）。
    // Issue #907（`FOREIGN KEY` 制約。`ForeignKeyDef`・カタログ v8 等）の追加で
    // 再度追随（旧: 4298）。Issue #1067（同上）で再度追随。
    // Issue #1073（同上。UNIQUE 制約の対象型拡張）で再度追随（旧: 4836）。
    // Issue #1076／#1077（同上。参照アクション・`MATCH`・遅延属性フィールド
    // 追加。カタログ v10 の新設の統合マージ）で再度追随（旧: 4873／5072）。
    // PR #1138 codex-review 指摘対応（同上。カタログ v9 `fk:` 行の後方互換
    // パーサー追加）で再度追随（旧: 5259）。Issue #1079（同上。base 取り込み
    // マージで `catalog.rs` 冒頭側の行数が 1 行減り）再度追随（旧: 5292）。
    // Issue #1067 レビュー対応（同上。`get()` 置換）で再度追随。
    // Issue #1147（同上。v9 互換性破壊の修正で `catalog.rs` 冒頭側の行数が
    // 変化）で再度追随（旧: 5816）。codex-review 指摘対応（同上）で再度追随
    // （旧: 5824）。Issue #1065（同上）との base（main）取り込みマージで
    // 再度追随。
    // Issue #1068（`ALTER TABLE ADD／DROP CONSTRAINT CHECK`。`AlterCheckError`・
    // `Storage::alter_table_add_check_constraint` の追加で `catalog.rs` 冒頭側に
    // 行が追加され、再度追随（旧: 6098）。
    // Issue #1123（perf(engine): UNIQUE・主キー検査の永続一意索引化）の
    // base（main）取り込みマージで `catalog.rs` 冒頭側に行が追加され、
    // 再度追随。
    // Issue #1069（ALTER TABLE ADD／DROP CONSTRAINT FOREIGN KEY と制約名。
    // PR #1156）・Issue #1071（FOREIGN KEY 参照整合性検査の索引化）・
    // Issue #1154（索引カタログ専用世代カウンタ追加。PR #1159）・
    // Issue #1066（EXPLAIN の使用索引名露出。PR #1155／#1158）の
    // base（main）取り込みマージで `catalog.rs` 冒頭側の行数が変化し、
    // 再度追随。
    // Issue #1068 レビュー対応（`alter_table_add_check_constraint` の明示名
    // 衝突判定・既定名の衝突回避が FOREIGN KEY 実名を見落としていた欠落の
    // 是正で `catalog.rs` にドキュメンテーションコメントが追加され、
    // 再度追随。
    // Issue #1192（ビュー本文の受理形拡大。`catalog.rs` の view 検査追加）で行番号が移動したための追随。
    // Issue #1280・#1282 で追随。
    // Issue #1337 で追随（旧: 7739）。
    // Issue #1361 で追随（旧: 7938）。
    // Issue #1364（名前付き主キー・カタログ v13。`catalog.rs` に行が追加）で追随（旧: 7995）。
    // Issue #1411（評価後射影形ビューの連鎖・DAG 深さ。`catalog.rs` に行が追加）で追随（旧: 8459）。
    // Issue #1427（CHECK 参照列の拡大変換受理。`catalog.rs` に行が追加）で追随（旧: 8607）。
    // Issue #1436（連鎖本文の式述語の保留・再検証。`catalog.rs` に行が追加）で追随（旧: 8670）。
    // Issue #1620（RENAME COLUMN の制約・索引追随。`catalog.rs` に行が追加）で追随（+102 行。旧: 10050）。
    // Issue #1627（補完値と INSERT 既定値の分離。`catalog.rs` に行が追加）で追随（+220 行）。
    // Issue #1628（ALTER COLUMN SET／DROP DEFAULT。`catalog.rs` に行が追加）で追随（+92 行。旧: 10553）。
    // Issue #1632（ALTER COLUMN DROP NOT NULL。`catalog.rs` に行が追加）で追随（+79 行。旧: 10645）。
    // Issue #1636（同上）で追随（+51 行。旧: 11102）。
    // Issue #1639（DROP TABLE の複数指定。`catalog.rs` に行が追加）で追随（+118 行）。
    // Issue #1624（RENAME TO の索引・FK・制約追随。`catalog.rs` に行が追加）で一括追随（+79 行。旧: 11412/11493/11632/11665）。
    // Issue #1659（CREATE VIEW の列別名。`catalog.rs` に行が追加）で追随（+131 行。旧: 11389）。
    ("catalog.rs", 17786),
    // `Storage::drop_view`（同上）: 削除前に依存するビューが 1 つも無いことを
    // `views_depending_on_in_txn` で検証済みのうえで `[VIEWS_TABLE]` のみを
    // 書く。同じ理由でバンプ対象がない。PR #1048 レビュー対応（同上）で
    // 再度追随（旧: 2655）。Issue #942 系変更との base（main）取り込みマージ
    // 統合で再度追随（旧: 2714）。Issue #903・#904 の base（main）取り込み
    // マージで再度追随（旧: 2727）。
    // Issue #905（UNIQUE 制約。`UniqueConstraint`・カタログ v6・
    // `Storage::alter_table_add_unique_constraint` 等）の base 取り込みマージで
    // `catalog.rs` 冒頭側に行が追加され、再度追随（旧: 3343）。
    // TASK-206・INDEX-7（Issue #908。索引宣言の追加）の取り込みで再度追随
    // （旧: 3690）。
    // Issue #906（`CHECK` 制約。`CheckConstraint`・カタログ v7 等）の取り込みで
    // 再度追随（旧: 4047）。
    // Issue #907（`FOREIGN KEY` 制約。`ForeignKeyDef`・カタログ v8 等）の追加で
    // 再度追随（旧: 4331）。Issue #1067（同上）で再度追随。
    // Issue #1073（同上。UNIQUE 制約の対象型拡張）で再度追随（旧: 4869）。
    // Issue #1077（同上。`ForeignKeyDef` への `MATCH`・遅延属性フィールド追加）
    // で再度追随（旧: 4906）。
    // Issue #1078（同上。`reject_constrained_table_for_raw_write` ガード追加）・
    // Issue #1079（同上。`catalog.rs` 冒頭側の行数が動き）再度追随（旧: 5117）。
    // Issue #1070（永続一意索引化）の base 取り込みマージで再度追随（旧: 5116）。
    // Issue #1076（`FOREIGN KEY` の参照アクション。`ReferentialAction` 列挙・
    // `fk:` 行フィールド追加）・Issue #1077（`MATCH`・遅延属性フィールド追加。
    // カタログ v10 の新設）の統合マージで再度追随（旧: 4906）。
    // PR #1138 codex-review 指摘対応（同上。カタログ v9 `fk:` 行の後方互換
    // パーサー追加）で再度追随（旧: 5292）。Issue #1079（同上。base 取り込み
    // マージで `catalog.rs` 冒頭側の行数が 1 行減り）再度追随（旧: 5325）。
    // Issue #1067 レビュー対応（同上。`get()` 置換）で再度追随。
    // Issue #1147（同上。v9 互換性破壊の修正で `catalog.rs` 冒頭側の行数が
    // 変化）で再度追随（旧: 5849）。codex-review 指摘対応（同上）で再度追随
    // （旧: 5857）。Issue #1065（同上）との base（main）取り込みマージで
    // 再度追随。
    // Issue #1068（`ALTER TABLE ADD／DROP CONSTRAINT CHECK`。`AlterCheckError`・
    // `Storage::alter_table_add_check_constraint` の追加で `catalog.rs` 冒頭側に
    // 行が追加され、再度追随（旧: 6131）。
    // Issue #1123（perf(engine): UNIQUE・主キー検査の永続一意索引化）の
    // base（main）取り込みマージで `catalog.rs` 冒頭側に行が追加され、
    // 再度追随。
    // Issue #1069（ALTER TABLE ADD／DROP CONSTRAINT FOREIGN KEY と制約名。
    // PR #1156）・Issue #1071（FOREIGN KEY 参照整合性検査の索引化）・
    // Issue #1154（索引カタログ専用世代カウンタ追加。PR #1159）・
    // Issue #1066（EXPLAIN の使用索引名露出。PR #1155／#1158）の
    // base（main）取り込みマージで `catalog.rs` 冒頭側の行数が変化し、
    // 再度追随。
    // Issue #1068 レビュー対応（`alter_table_add_check_constraint` の明示名
    // 衝突判定・既定名の衝突回避が FOREIGN KEY 実名を見落としていた欠落の
    // 是正で `catalog.rs` にドキュメンテーションコメントが追加され、
    // 再度追随。
    // Issue #1192（ビュー本文の受理形拡大。`catalog.rs` の view 検査追加）で行番号が移動したための追随。
    // Issue #1280・#1282 で追随。
    // Issue #1337 で追随（旧: 7772）。
    // Issue #1361 で追随（旧: 7971）。
    // Issue #1364（名前付き主キー・カタログ v13。`catalog.rs` に行が追加）で追随（旧: 8028）。
    // Issue #1411（評価後射影形ビューの連鎖・DAG 深さ。`catalog.rs` に行が追加）で追随（旧: 8492）。
    // Issue #1427（CHECK 参照列の拡大変換受理。`catalog.rs` に行が追加）で追随（旧: 8640）。
    // Issue #1436（同上）で追随（旧: 8703）。
    // Issue #2191（索引宣言の照合。`catalog.rs` に行が追加）で追随（旧: 9590）。
    // Issue #1620（RENAME COLUMN の制約・索引追随。`catalog.rs` に行が追加）で追随（+102 行。旧: 10083）。
    // Issue #1627（補完値と INSERT 既定値の分離。`catalog.rs` に行が追加）で追随（+220 行）。
    // Issue #1628（ALTER COLUMN SET／DROP DEFAULT。`catalog.rs` に行が追加）で追随（+92 行。旧: 10586）。
    // Issue #1632（ALTER COLUMN DROP NOT NULL。`catalog.rs` に行が追加）で追随（+79 行。旧: 10678）。
    // Issue #1636（同上）で追随（+51 行。旧: 11135）。
    // Issue #1639（DROP TABLE の複数指定。`catalog.rs` に行が追加）で追随（+118 行）。
    // Issue #1624（RENAME TO の索引・FK・制約追随。`catalog.rs` に行が追加）で一括追随（+79 行。旧: 11412/11493/11632/11665）。
    // Issue #1659（CREATE VIEW の列別名。`catalog.rs` に行が追加）で追随（+131 行。旧: 11422）。
    // Issue #1644（TRUNCATE CASCADE／RESTRICT）で catalog.rs 全エントリ +1・tenant.rs 506→516 に追随。
    // Issue #1663（MATERIALIZED VIEW のカタログ追加）の base 取り込みで追随（旧: 13013）。
    // Issue #1671（ビュー INSERT 書き換えで `catalog.rs` に行が追加）で全エントリを追随。
    ("catalog.rs", 17908),
    // `Storage::create_or_replace_view_checked`（TABLE-41 (2)、Issue #1660。`create_or_replace_view` の本体）: `create_view` と同じく
    // `[VIEWS_TABLE]` のみを書く（上書き）。ビューは行ストア・世代を持たないためバンプ対象がない。
    // Issue #1737（`is_unique_index_of_table` の追加。`catalog.rs` に +22 行）で追随（旧: 15666）。
    ("catalog.rs", 18691),
    // Issue #3858: `catalog/materialized/unique_validity/tests.rs` のテスト fixture の commit 入口。
    // 書き込むのは matview の UNIQUE 有効性の永続状態表だけで、`CATALOG_TABLE`・`user_rows` には
    // 触れず、世代も進めない（バンプ対象の表が構造的に存在しない）ため対象外。
    ("catalog/materialized/unique_validity/tests.rs", 125),
    ("catalog/materialized/unique_validity/tests.rs", 321),
    // Issue #3864: `core/matview_unique_validity_tests.rs` の状態操作ヘルパー（`drop_state`・`drop_all_state`）の
    // commit 入口。書き込むのは matview の UNIQUE 有効性の永続状態表だけで、`CATALOG_TABLE`・`user_rows` には
    // 触れず、世代も進めない（バンプ対象の表が構造的に存在しない）ため対象外。
    ("core/matview_unique_validity_tests.rs", 333),
    ("core/matview_unique_validity_tests.rs", 343),
    // `Storage::drop_tables`（Issue #1684 で本体を `drop_tables_in_txn` へ切り出した）: 世代 bump は
    // 同一 write txn で先に呼ばれる `drop_tables_in_txn` 内（削除する各表と FK を外した参照元表）で
    // 行われ、本呼び出しはその結果（`dropped > 0`）を単一 commit で確定させるだけ。`bump` が
    // 直前 60 行の外（別関数）へ移ったための許可。
    // Issue #2199（行識別方式の導入）の変更に伴い行が移動したための追随（旧: 11683）。
    // Issue #1698（移行時 id の IDENTITY 化。`catalog.rs` に +14 行）の追随（旧: 11763）。
    // Issue #2207 レビュー対応（ALTER COLUMN TYPE USING 後の GIN 再構築。catalog.rs +34 行）で catalog.rs 全エントリを追随。
    // Issue #1961 の base 取り込み後の行移動（catalog.rs +10 行）に追随（旧: 12214）。
    // Issue #2021（BIT 型導入。catalog.rs +10 行）で追随（旧: 12525）。
    // Issue #2014（HALFVEC 型導入。catalog.rs +43 行）で追随（旧: 12545）。
    // Issue #2018（INT8VEC 型導入。catalog.rs +39 行）で追随（旧: 12588）。
    // Issue #2025（SPARSEVEC 型導入。catalog.rs +58 行）で追随（旧: 12627）。
    // Issue #3201（`EnumTypeDef::for_test` 追加。catalog.rs +10 行）で追随（旧: 13000）。
    // Issue #3230（`ArrayElemType::SmallInt` 追加。catalog.rs の前方に +10 行）で catalog.rs 全エントリを +10 追随。
    // Issue #3239（式述語つきビューの列リネーム追従。catalog.rs の前方に +4 行）で catalog.rs 全エントリを +4 追随。
    // Issue #3234（`ArrayElemType::Interval` 追加。catalog.rs の前方に +12 行）で catalog.rs 全エントリを +12 追随。
    // Issue #3303（HNSW ゲートの内積追加。catalog.rs の前方に +1 行）で catalog.rs の後続エントリを全て +1 追随（旧: 13490 から）。
    // LATERAL の EXPLAIN・`$n`・ビュー内 LATERAL（Issue #3324）で catalog.rs の前方に +18 行、catalog.rs 全エントリを +18 追随。
    // Issue #3331（生成列の依存検査: DROP CASCADE・DROP EXPRESSION の追加。catalog.rs の前方に行を追加）で
    // catalog.rs の全エントリを行番号の差分だけ追随。
    // Issue #3552: `alter_table_rename_column`・`alter_column_type_with`（自動コミット）の commit。対象表の世代更新は
    // 共有 write txn と共有する入口の補助 `finish_alter_with_notes` が、最終の即時確認より前に行う（呼び出し側の
    // 直近に `bump_table_generation_in_txn` の字面が無いため許可する）。共有本体は世代更新も最終確認も DDL 印の記録も
    // 持たない。最終確認の後に世代の書き込みを残さないため。
    ("catalog.rs", 15215),
    ("catalog.rs", 17266),
    ("catalog.rs", 14134),
    // `Storage::alter_table_rename`／`Storage::alter_table_set_schema`（Issue #3198）: 世代 bump は同一 write txn で
    // 先に呼ばれる共有実装 `rename_table_key_in_txn`（旧名・新名・FK 参照元表の世代を進める）が行い、
    // 本呼び出しはその結果を単一 commit で確定させるだけ（`alter_table_rename` は #3198 で本体を切り出した）。
    ("catalog.rs", 15484),
    ("catalog.rs", 15531),
    // 上記 `drop_tables_in_txn` 切り出し（+18 行）に伴い、以降の catalog.rs エントリ（12419／12500／12609／12681／13063）を追随（旧: 12401／12482／12591／12663／13045）。
    // `sql::transaction::SessionTransaction::commit`（SQL-31・TASK-221）:
    // ここで commit する共有 `write_txn` に対象テーブルの `user_rows/{table}`
    // 変更が含まれる場合、その変更を書いた文自身（`tenant::insert_typed_row_
    // unchecked`／`truncate_tables_unchecked` の `WriteTarget::InTxn` 経路）が
    // 既に同一 `write_txn` 内で `bump_table_generation_in_txn` を呼び終えている
    // （`sql/exec.rs::execute_insert_with_schema_in`／`execute_truncate_in` →
    // `tenant.rs` 各関数のドキュメント参照）。本呼び出し箇所自体は複数文を
    // まとめて確定させるだけで、新たな `user_rows/{table}` 書き込みを行わない。
    // base（main）取り込みマージ（PR #1041 の `max_duration` 超過チェック追加）で
    // 行番号がさらに移動したための追随（旧: 248）。PR #1049 レビュー指摘対応
    // （`begin()` への世代カウンタ加算・`active_generation`／`cursor_id`
    // アクセサ追加）でさらに移動（旧: 256）。COMMIT 時の遅延 `FOREIGN KEY` 検査
    // （`constraint::enforce_deferred_foreign_keys_in_txn`。TABLE-17・TASK-205、
    // Issue #1077）を commit の直前に追加したことでさらに移動（旧: 293）。この
    // 検査自体は参照先の行ストアを読むだけで `user_rows/{table}` へ書き込まない。
    // Issue #1175（暗黙トランザクション）で `commit` 本体を共通関数 `commit_active` へ
    // 抽出し、Issue #1179 で COMMIT 時の遅延 FK 検査対象を dirty テーブル（世代の変化
    // から検出）へ拡張したことでさらに移動（旧: 330）。書き込み内容・commit の意味は不変。
    // Issue #1553（明示トランザクションの最大時間・最大文数の CLI 設定化）の行追加でさらに移動（旧: 793）。
    // TABLE-44・Issue #1684（一時表の DML）: `commit_active` に一時側の確定・`ON COMMIT` 適用が加わり
    // 行が移動したための追随（旧: 899）。書き込み内容・commit の意味は不変。
    // Issue #1930・#1932（別名受理・READ ONLY／READ WRITE 構文解釈）と Issue #2399（`ActiveTxn` の writer を
    // `Option` 化・読み取りスナップショット追加）の行追加でさらに移動（旧: 966）。書き込み内容・commit の意味は不変。
    // Issue #2400（明示 Tx の writer 遅延取得。`ensure_writer`・`open_read_snapshot` の追加と
    // `begin_with_origin` の分岐）と Issue #1938（ISOLATION LEVEL 受理）・Issue #1930（別名受理）の行追加でさらに移動（旧: 1120）。書き込み内容・commit の意味は不変。
    // Issue #2403（読み取り源の三分岐 `TxnReadSource`・`read_source` の追加）の行追加でさらに移動（旧: 1275）。書き込み内容・commit の意味は不変。
    // Issue #2409（最初の書き込み文での 55P03・BEGIN 起点の持続時間・文数上限）の行追加でさらに移動（旧: 1479）。書き込み内容・commit の意味は不変。
    // Issue #1933（READ ONLY Tx を redb 読み取りトランザクションで開く）の行追加でさらに移動（旧: 1481）。書き込み内容・commit の意味は不変。
    // Issue #1942（SAVEPOINT 構文・スタック・`SessionTransaction` の 3 メソッドの追加）の行追加でさらに移動（旧: 1657）。書き込み内容・commit の意味は不変。
    // Issue #2230（行ロック句での writer 取得・55P03 化）の行追加でさらに移動（旧: 1818）。書き込み内容・commit の意味は不変。
    // Issue #1943（SAVEPOINT の redb 復元結線）の行追加でさらに移動（旧: 1836）。書き込み内容・commit の意味は不変。
    // Issue #1945（savepoint 巻き戻しでの書き込み記録の保存・復元）の行追加でさらに移動（旧: 1978）。書き込み内容・commit の意味は不変。
    // Issue #1944（savepoint 巻き戻しでの冪等台帳の整合）の行追加でさらに移動（旧: 1978）。書き込み内容・commit の意味は不変。
    // Issue #1947（失敗状態からの ROLLBACK TO 復帰）の行追加でさらに移動（旧: 2060）。書き込み内容・commit の意味は不変。
    // Issue #2231（`SKIP LOCKED` の取得入口 `try_ensure_writer`・`try_begin_implicit` と取得方針 `WriterAcquire` の追加）の行追加でさらに移動（旧: 2230）。書き込み内容・commit の意味は不変。
    // Issue #3171（末尾 `;` 付き Tx 制御文の受理）の行追加でさらに移動（旧: 2600）。書き込み内容・commit の意味は不変。
    // Issue #3313（SQL-80。表・索引の DDL を積んだ Tx の状態 `TxnDdlState` と commit 後の採番器の後始末の追加）の行追加でさらに移動（旧: 2604）。書き込み内容・commit の意味は不変
    // （DDL の世代 bump は共有 txn への書き込みの直後に各 `*_in_shared_txn` が行い、本 commit は Tx の確定口）。
    // base（main）取り込みマージの行追加でさらに移動（旧: 2693）。書き込み内容・commit の意味は不変。
    // base（main）再取り込み（#3317 の水位追加）マージの行追加でさらに移動（旧: 2754）。同上。
    // Issue #3622（`ROLLBACK TO` の足跡の水位の追加。+20 行）でさらに移動（旧: 2830）。書き込み内容・commit の意味は不変。
    // Issue #3554（`ALTER SEQUENCE ... RESTART` した SEQUENCE のメモリ上の現在値を commit 直後に permit を保持したまま
    // 捨てるため `commit` を `commit_and_finish` へ変更。+27 行で移動、旧: 2850）。書き込み内容・commit の意味は不変。
    // base（main）取り込み（#3549 の `dropped` の追加。+21 行）でさらに移動（旧: 2877）。同上。
    // base（main）再取り込み（#3549・#3548・#3555・#3551 の行追加）でさらに移動（旧: 2898）。同上。
    // Issue #3607（SCHEMA 配下の表の Tx 内 CREATE TABLE の印の追加。+17 行）でさらに移動（旧: 2942）。同上。
    // Issue #3726（schema_changed の印を追加のみと削除・改名に分ける。+27 行）でさらに移動（旧: 2979）。書き込み内容・commit の意味は不変。
    // Issue #3709（ROLLBACK TO の取り込み状態の復元。+1 行）でさらに移動（旧: 3006）。同上。
    ("sql/transaction.rs", 2991),
    // TABLE-44・Issue #1684: 一時表ストア（セッション専用のインメモリ DB。永続 DB とは別インスタンス）の
    // 書き込みトランザクションの確定口（`TempRowStore::commit`）。確定するのは、一時コアの書き込み本体
    // （`tenant::*`・`catalog::*`。いずれも自分の DB の表世代を `bump_table_generation_in_txn` で進める）が
    // 開いているトランザクションに積んだ変更だけで、本箇所自体は新たな `user_rows/{table}` 書き込みを
    // 行わない。一時 DB の世代は一時コア専用のキャッシュ（永続コアと共有しない）だけが読む。 Issue #2879（`committed_read` の追加。+8 行）の行追加で移動（旧: 264）。
    ("sql/temp_rows.rs", 221),
    // Issue #1129（分割実行 DML の取り消し）: 取り消し済み記録への縮小（`partitioned_job::
    // cancel_in_txn`）はジョブ表（`PARTITIONED_JOB_TABLE`・索引表）だけを書き、
    // `CATALOG_TABLE`／`user_rows/{table}` のいずれにも触れない（commit 済みチャンクの行は
    // 戻さない）。`USING PLAN` の世代照合が見る対象は行・カタログの変更だけなのでバンプ不要。
    // 実行器側（`tenant/partitioned_dml.rs::finalize_cancel`）と `CANCEL PARTITIONED DML`
    // 文（`sql/partitioned.rs::execute_cancel`）の 2 箇所。
    // Issue #1544（`Kind::Update` への `set_exprs` 追加）で行が移動したための追随（旧: 254）。
    // Issue #2072（実行時間上限の停止原因追加。+10／+14 行）の行追加で移動（旧: 304／340）。
    ("tenant/partitioned_dml.rs", 289),
    ("sql/partitioned.rs", 347),
    // `tenant::WriteTarget::with_txn`（SQL-31・TASK-221。`insert_row_unchecked`・
    // `insert_rows_unchecked`・`insert_typed_row_unchecked`・
    // `truncate_tables_unchecked` が autocommit／明示トランザクションの本体を
    // 共有するための choke point）: この汎用ヘルパー自身は `f`（呼び出し元が
    // 渡すクロージャ）を実行してから commit するだけで、`user_rows/{table}` へ
    // 直接触れない。近傍走査（テキスト上の近さ）では検出できないが、`f` を渡す
    // 4 呼び出し元はいずれも自分のクロージャの最後で
    // `bump_table_generation_in_txn` を呼んでから `Ok(())` を返すことを目視で
    // 確認済み（各関数のドキュメントコメント参照）。Issue #905（UNIQUE 制約。
    // `TenantWriteError::UniqueViolation` のドキュメント拡充）で 1 行移動した
    // ための追随（旧: 405）。Issue #906（`CHECK` 制約。`TenantWriteError::
    // CheckViolation` 等の追加）で行が移動したための追随（旧: 406）。
    // Issue #907（`FOREIGN KEY` 制約。`TenantWriteError::ForeignKeyViolation`
    // の追加）で行が移動したための追随（旧: 417）。
    // Issue #997（`MAX_SCANNED_ROWS` の `pub(crate)` 化に伴うドキュメント
    // コメント追記）で行が移動したための追随（旧: 425）。
    // Issue #1076（`FOREIGN KEY` の参照アクション。`TenantWriteError::
    // ReferentialActionLimitExceeded` の追加）・Issue #1077（`WriteTarget` の
    // `InTxn` 経路の doc コメント更新・`fk_check_mode` アクセサ追加）の統合
    // マージで行が移動したための追随（旧: 428）。オーナー判断（2026-09-28・
    // Issue #1075）: `TenantWriteError::CheckEvaluationFailed` を
    // `SqlSurfaceError` 保持型へ是正した PR #1145 の取り込みマージで
    // import・ドキュメンテーションコメントが追加され再度追随（旧: 437）。
    // Issue #1179: 全書き込み経路（INSERT・UPSERT・UPDATE・DELETE）が `with_txn` へ
    // 集約され、`f` のクロージャ内で `bump_table_generation_in_txn` を呼んでから
    // `TxnEffect::Wrote` を返す構造になった（回帰ではなく構造変更への追随。旧: 453・466）。
    // Issue #2328 等の base 取り込みと Issue #1544 の追加で行が移動したための追随（旧: 493）。
    // Issue #1671（ビュー書き込みの定義照合 `verify_view_write_scope` 追加。+3 行）で追随（旧: 526）。
    // Issue #1690（`TenantWriteError::SequenceEvaluationFailed` の追加。+10 行）で追随（旧: 529）。
    // Issue #1645（`with_txn_post_commit` の導入。commit 成功後フックのため `commit_and_finish` 呼び出しへ変更、
    // `with_txn` はその薄いラッパーになった。choke point である点は不変）で追随（旧: 546）。
    // Issue #2199（行識別方式の導入）の変更に伴い行が移動したための追随（旧: 561）。
    // Issue #2207（GIN 相当索引の維持。`TenantWriteError::GinIndexEntryLimitExceeded` の追加・`catalog.rs` の行追加）で
    // `tenant.rs`・`catalog.rs` の各エントリを現行行へ追随（commit 対象は変わらない）。
    // Issue #1723（`TenantWriteError::TriggerFailed` の追加）で現行行へ追随（commit 対象は変わらない）。
    // Issue #2277 の追加と Issue #2276 の追随で現行行へ更新（commit 対象は変わらない）。
    // Issue #1953（書き込み経路のデッドライン確認結線）の行追加で追随（旧: 659。commit 対象は変わらない）。
    ("tenant.rs", 664),
    // Issue #1688（SEQUENCE のカタログ）: `catalog/sequence.rs` の `create_sequence`／`drop_sequence` は
    // SEQUENCE の定義表・状態表・ID カウンタだけを書く。表の行スキーマ（`user_rows/{table}`）も
    // 表のスキーマ世代も変えないため、`bump_table_generation_in_txn` を伴わない。Issue #1690 の
    // 採番（`SequenceAllocator`）も状態表だけを書く（コミットは呼び出し側の INSERT の txn）。
    // 先頭 4 件が本体（`create_sequence`／`drop_sequence`／`alter_sequence`／`rename_sequence`）、残りは同ファイルの `#[cfg(test)]` 内
    // （状態行の種まき・採番の永続化確認）で、同じ理由で対象外。
    // Issue #1690（nextval／currval）の行追加で行番号が移動したための追随（旧: 699／720／763／798）。
    // Issue #1691（setval）: `set_sequence_value`（996）も状態表だけを書くため同じ理由で対象外。行追加に伴い
    // 他の行番号が移動したため追随（旧: 730／754／803／842／897／1171／1257／1297／1350／1618）。末尾の 2 件
    // （1784・1829）は同ファイルの `#[cfg(test)]` 内（旧 1618 の移動分と setval の単体テストの補助関数）。
    // Issue #1713（SCHEMA のカタログ）: `catalog/namespace.rs` の `create_schema`／`drop_schema` は
    // `schemas`・`schema_id_counter` だけを書く。行ストア（`user_rows/{table}`）も表の世代も
    // 変えないため、`bump_table_generation_in_txn` を伴わない。3 件目は同ファイルの
    // `#[cfg(test)]` 内（カタログ表への種まき）で同じ理由で対象外。`catalog.rs` の行追加（`CatalogError`
    // の variant・`mod namespace` 宣言）に伴い同ファイルの他の行番号を追随させた。
    // Issue #1717（`DROP SCHEMA ... CASCADE`・修飾名の追加）で行番号が移動したための追随。
    // `drop_schema_cascade` の `commit_and_finish`（615）は、表の削除を `drop_tables_collecting_sequences`
    // （各表の `bump_table_generation_in_txn` を同一 txn で呼ぶ）へ委譲しており、SCHEMA 行の削除自体は
    // 世代を持たないため、直前に bump を直接呼ばない（同じ txn・同じ commit で世代は進む）。
    // Issue #1716: `rename_schema` も `schemas` の 1 行付け替えだけで、行ストア・世代を変えない。
    // Issue #1645（所有 SEQUENCE の定義 blob 版 3・`commit_and_finish` 経路の追加）と base 取り込みで行が移動したため
    // 全件を現行行へ追随（commit 対象は SEQUENCE 定義・状態表のみで同じ理由により対象外）。
    // Issue #1694（SERIAL の暗黙 SEQUENCE・所有 SEQUENCE の削除と追従）の追加で行番号が移動したための追随
    // （`create_table_with_implicit_sequences` の commit は直前で表の世代を bump するため対象外）。
    // Issue #1695（IDENTITY 列の暗黙 SEQUENCE 宣言 `ImplicitSequence` の追加）で行番号が移動したための追随。
    // Issue #1717（修飾名・`DROP SCHEMA ... CASCADE` 用の `drop_sequence_in_txn` 切り出し等）で行番号が移動したための追随。
    // Issue #1698（`mod migrated_identity;` の追加。+2 行）で追随（旧: 1256〜）。
    // Issue #1698（`sequence_has_dependents_in_txn` の移行表依存判定の追加。+5 行）で追随（旧: 1275〜）。
    // Issue #1961（ロールカタログ `Storage::create_role`）: ロール定義は専用 redb 表（`roles` ほか）へ
    // 書くだけで、どの表の行・スキーマ・`table_generation` にも影響しない（ACL・メンバーシップも ID 参照のみ。
    // 検査ゲートが入る後続 Issue でも世代ではなくカタログを直接読む）ため世代 bump は不要。
    // Issue #1962（`Storage::drop_roles`）の追加で `create_role`・`drop_roles` の 2 か所になった（同じ理由）。
    // Issue #1963（`Storage::alter_role`・`rename_role` の追加。ロール表のキー・blob だけを書き同じ理由で対象外）。
    // 後続の base 取り込みで role.rs の行番号が +4 行移動したための追随（対象外の理由は同じ）。
    // Issue #2233（ログイン名対応表の追随・`sync_login_names` の追加で行番号が移動。同じ理由で対象外）。
    // PR #2867 レビュー対応で role.rs の行番号が +1 行移動したための追随（同じ理由で対象外）。
    // Issue #2232 の取り込み・メンバーシップ blob の版 3 追加で role.rs の行番号が +92 行移動（同じ理由で対象外）。
    // Issue #3573（`role_set_reachability_in_txn` の追加）で role.rs の行番号が +26 行移動したための追随（同じ理由で対象外）。
    ("catalog/role.rs", 1511),
    // Issue #3573（`sql/cursor_recheck/tests.rs`）: 持ち越したカーソルの再検査の単体テスト。ロール行・ACL・ビュー・
    // ポリシー等のカタログ表への種まきと確定だけを行う `#[cfg(test)]` 内の補助で、行・スキーマ定義を書かず
    // `table_generation` に影響しないため世代 bump は不要（同じ理由で対象外）。
    ("sql/cursor_recheck/tests.rs", 69),
    ("sql/cursor_recheck/tests.rs", 93),
    ("sql/cursor_recheck/tests.rs", 230),
    ("sql/cursor_recheck/tests.rs", 462),
    ("sql/cursor_recheck/tests.rs", 619),
    ("sql/cursor_recheck/tests.rs", 687),
    ("sql/cursor_recheck/tests.rs", 873),
    ("sql/cursor_recheck/tests.rs", 1229),
    ("sql/cursor_recheck/tests.rs", 1312),
    ("sql/cursor_recheck/tests.rs", 1920),
    ("sql/cursor_recheck/tests.rs", 2292),
    ("sql/cursor_recheck/tests.rs", 2396),
    ("sql/cursor_recheck/tests.rs", 2528),
    ("sql/cursor_recheck/tests.rs", 2651),
    // Issue #3316（SQL-80）: ロール・メンバーシップ・既定権限・関数削除の書き込み本体を `Storage::run_catalog_write`
    // （単独 commit と明示 Tx の共有 write txn への相乗りの共通入口）へ移した。commit するのは本体が `target` なしで
    // 呼ばれた autocommit のときだけで、本体がロール・メンバーシップ・既定権限・関数カタログの専用表だけを書く
    // （上の各項目と同じ理由で世代 bump は不要）。世代を進める本体（ポリシー・行セキュリティ・トリガ・ACL・所有者）は
    // 各本体が共有 txn 上で `bump_table_generation_in_txn` を呼び終えてから戻る。
    ("catalog/txn_target.rs", 35),
    // Issue #2238（users ファイルのブートストラップ `Storage::bootstrap_users_file`）と、それに伴う role.rs の
    // 行番号の移動への追随。ロール・マーカー・初期権限の専用表だけを書き、表の行・スキーマ・世代に影響しない
    // （同じ理由で対象外）。
    ("catalog/role/bootstrap.rs", 591),
    ("catalog/role/bootstrap/tests.rs", 42),
    // Issue #3581: `catalog/relation_revision/tests.rs` の 3 箇所（141・257・271）は `#[cfg(test)]` 内で、relation の
    // 「定義の版」の表（`relation_revision`・`relation_revision_counter`）または matview の drop を直接操作して
    // 版の挙動だけを検証する補助。`user_rows/{table}` の行は書かず、`USING PLAN` の世代照合が見る表の内容を
    // 変えないため、表世代の bump は不要（定義を書き換える本体の経路は上の catalog.rs の各エントリが担う）。
    ("catalog/relation_revision/tests.rs", 141),
    ("catalog/relation_revision/tests.rs", 257),
    ("catalog/relation_revision/tests.rs", 271),
    // Issue #3096: 論理ダンプの復元指示（`Storage::apply_restore_directive`）。ロール・権限・既定権限・
    // 初期権限・マーカーの専用表だけを書き、表の行・スキーマ・世代に影響しない（同じ理由で対象外）。
    ("catalog/ddl_export/restore_apply.rs", 320),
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
    ("sql/grant_ddl/role_tests.rs", 745),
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
    // Issue #1917: `replace_function`（862）の追加と行移動の追随（同じ表だけを書く）。
    // Issue #2236: 所有者の保存を作成と同じ txn へ移した（`record_function_owner` を廃止）ための行移動の追随。
    ("catalog/function.rs", 1319),
    ("catalog/function.rs", 1360),
    ("catalog/function.rs", 1451),
    // Issue #1921: commit 後の世代（UDF カタログ）追加による行移動の追随。`sql/udf_load.rs` の 1 件は
    // `#[cfg(test)]` 内で壊れた定義 blob を直接書くテスト補助（関数カタログ表だけを書き、世代の対象外）。
    // Issue #2798（型付き永続化の単体テスト追加）・#2218（ルーチンのロード追加）で行番号が移動したための
    // 追随（旧: 230・272）。Issue #2219（`FunctionDef::standard_body` と依存辺の追加）でも行が移動した。
    // Issue #2883（UDF 数上限の分離）・#3097（スナップショットからのロードの切り出し）でも行が移動した。
    ("sql/udf_load.rs", 365),
    // 同上（#2798 で追加した未知バージョン blob を直接書く単体テスト補助。関数カタログ表だけを書く）。
    ("sql/udf_load.rs", 592),
    // Issue #1920: 上の `#[cfg(test)]` 内のテスト補助（多重定義・SCHEMA 接頭辞削除の状態を直接作る）。
    ("catalog/function.rs", 2174),
    ("catalog/function.rs", 2386),
    // Issue #2882: `_in_txn` 書き込みの abort／commit を確かめる単体テスト（関数カタログ表だけを書く）。
    ("catalog/function.rs", 1653),
    // Issue #1689（ALTER SEQUENCE）: `alter_sequence`／`rename_sequence`（803・842）も同じ表だけを書く
    // （定義 blob の上書き・キーの付け替え・状態行の削除）ため同じ理由で対象外。
    // Issue #1733（INSERT ... SELECT）: `core/insert_select_exec.rs` の 1048・1180 行（Issue #3548・#3328・#2613・#2614・#2615・#2212・#1726・#3184・#3191・#3192・#3250 で追随）は `#[cfg(test)]` 内の
    // 明示トランザクション検証で共有 write txn を commit するだけの呼び出し。行の書き込みと世代 bump は
    // 既存の `sql::exec::execute_insert_*_in` 経路が同じ txn 内で済ませており、ここで追加の bump は不要。
    ("core/insert_select_exec.rs", 1041),
    ("core/insert_select_exec.rs", 1173),
    // Issue #1679・#3851（CTAS の共有 commit）: `core/ctas_exec.rs` の 189 行は `finish_ctas_txn` の commit。
    // 表を作る経路の世代 bump は実行本体（`create_table_as_body`）が同じ write txn 内で commit の前に済ませている。
    // `Nothing`（`IF NOT EXISTS` の no-op）は commit せず破棄する。`operation_id` の台帳だけを記録する commit は
    // 表の中身・定義を変えないため世代 bump は不要。
    ("core/ctas_exec.rs", 189),
    // 同ファイルの 680 行は `#[cfg(test)]` 内で、本体を呼んだ共有 write txn を commit して可視性を確かめるだけの呼び出し。
    // 世代 bump は本体が同じ txn 内で済ませており、ここで追加の bump は不要。
    ("core/ctas_exec.rs", 680),
    // Issue #3193（ビューへの INSTEAD OF ROW トリガ）: `core/view_instead_of.rs` の autocommit 腕の commit。
    // ビューは行ストア・世代を持たないため bump しない。トリガ本体が書いた表（1 つ以上書いたときだけ commit
    // する）の世代は、本体の書き込み経路（`TriggerWriteHandle` 経由の既存の INSERT／UPDATE／DELETE）が同じ
    // txn 内で bump 済み。
    ("core/view_instead_of.rs", 214),
    // Issue #3554（`DROP SCHEMA ... CASCADE` の write txn 内本体 `drop_schema_cascade_gated_in_txn` の切り出し）:
    // 863 行は autocommit の CASCADE の commit。表・matview の世代 bump は本体（`drop_tables_collecting_sequences`・
    // matview の掃除。同じ txn 内）が済ませており、この関数には bump の呼び出しが無い。
    ("catalog/namespace.rs", 887),
    ("catalog/namespace.rs", 790),
    ("catalog/namespace.rs", 825),
    ("catalog/namespace.rs", 1122),
    ("catalog/namespace.rs", 1426),
    ("catalog/namespace.rs", 1542),
    ("catalog/sequence.rs", 2237),
    ("catalog/sequence.rs", 2255),
    ("catalog/sequence.rs", 2301),
    ("catalog/sequence.rs", 2336),
    ("catalog/sequence.rs", 2357),
    ("catalog/sequence.rs", 2377),
    ("catalog/sequence.rs", 2518),
    ("catalog/sequence.rs", 3066),
    ("catalog/sequence.rs", 3156),
    ("catalog/sequence.rs", 3196),
    ("catalog/sequence.rs", 3249),
    ("catalog/sequence.rs", 3517),
    ("catalog/sequence.rs", 3563),
    ("catalog/sequence.rs", 3830),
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
/// ファイルを個別に追随させずに悉皆走査の対象へ含めるための抽出（PR #266
/// codex-review 再指摘対応）。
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
/// された場合）を検出できる（advisor 指摘対応）。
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
/// （advisor 指摘対応。エイリアスが必要になった場合は本テストの走査ロジックへ
/// 対応を追加したうえで許可すること）。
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
/// 取り込む箇所が存在しないことを確認する。`line_has_bare_call` は import 元の
/// 関数名（`name`）でしか呼び出し箇所を探索しないため、alias 経由の呼び出し
/// （`finish(write_txn)`）は裸名走査からもモジュール修飾走査からも漏れる
/// fail-open だった（codex-review P1 再指摘・PR #266）。ここでは `use` 文単位で
/// 生文字列を `;` まで切り出し（`use` 文の中に `;` を含む式は現れないため単純な
/// 文字列探索で安全に文の境界を取れる）、[`use_stmt_tokens`] でトークン化した上で
/// `<commit 系関数名>` の直後トークンが `as` であるものを検出する。
/// [`assert_no_commit_boundary_module_alias_import`]（モジュール自体の alias
/// import 禁止）と対になり、alias 経路を包括的に禁止することで fail-closed に
/// 倒す（alias が必要になった場合は本テストの走査ロジックへ対応を追加した上で
/// 許可すること）。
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
