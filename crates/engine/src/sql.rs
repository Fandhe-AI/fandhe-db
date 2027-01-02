//! SQL 表層モジュールの入口（SQL-8。docs/spec/05-tasks.md・docs/spec/04-behavior/sql-surface.md）。
//!
//! 受信 SQL テキスト（wire プロトコル経由の untrusted 入力）に対する**許可リスト形式の構造検証**
//! （[`allowlist`]）から、束縛（[`parser`]）・評価順序（[`plan`]、SQL-7）・実行（[`exec`]、SQL-1〜4）
//! までを担う。`EngineCore::execute_sql`（`core.rs`）が本モジュールの公開 API を土台に SQL 文を
//! 実行する。配下は wire プロトコル入力と同じ untrusted 入力の扱い（`.claude/rules/coding-rust.md`）。
//!
//! 書き込み系（`INSERT`）は `EngineCore::execute_insert_sql`（SQL-10）が別エントリポイント。
//! 文末専用句 `USING OPERATION_ID '<id>'`（[`using_operation_id`]）は構造パース（省略・明示 `NULL` は
//! いずれも `None`）だけを行い、必須化の判断（省略を書き込み開始前に `23502` で拒否するか否か）は
//! サーバー構成 [`crate::recovery::required_op_id::LedgerMode`]（RECOVER-1）が持つ。
//!
//! 集計（SQL-13）の RLS 適用順序は検索 SELECT（[`crate::arena`]）と同一（デコード前のヘッダ判定 →
//! 可視行のみ完全デコード）で、集計値から他テナント行の存在・件数を推測できない（RLS-7・RLS-8）。
//! オーバーフロー（`u64`/`f64`）は `SqlSurfaceError::NumericOutOfRange`（`22003`）で fail-closed に拒否する。
//!
//! 下位モジュール:
//! - [`lexer`][]: untrusted な SQL テキストの自作トークナイザ
//! - [`allowlist`][]: 許可リスト検証本体・`SqlSurfaceError`。`HINT ORDER(...)` の構造検証も含む
//! - [`const_select`][]: `FROM` なし定数式 `SELECT`（SQL-43。接続確認クエリ用）の束縛・実行
//! - [`parser`][]: 許可リスト通過後の束縛（列名・型照合、ベクトルリテラル解析）
//! - [`plan`][]: `HINT ORDER(...)` の評価順序規則。RLS は暗黙事前フィルタ＋
//!   [`crate::rls::RlsSafetyNet`] による最終安全網の二重適用を維持し、`HINT` で外せない（SQL-7・RLS-5）
//! - [`exec`][]: 実行計画（既定 RLS→SCALAR→DISTANCE、`HINT ORDER` 指定時は [`plan`] に従う）。
//!   [`exec::execute_insert`] は公開 API（ファイル形 [`exec::execute_file_insert`] は `pub(crate)`）
//! - [`explain`][]: `EXPLAIN` 応答の構築（SQL-6・SQL-27）。`build_explain_result`・`ExplainEngine`・
//!   [`AnnPlan`]・[`ScalarPlan`]・[`classify_ann_plan`]・[`classify_scalar_plan`]・`ExplainIndexNames`・
//!   `build_explain_result_with_indexes`（使用索引名の注記。INDEX-7）は engine クレート外からも呼べる
//! - [`explain_tree`][]: `EXPLAIN` の段の木（SQL-75 (2)）。[`explain_dml`][]: 述語形 `UPDATE`／`DELETE` の
//!   `EXPLAIN`（SQL-75。`scan` 段と有無のみの属性。副作用なし）
//! - [`mode`][]: 取得モード（`recall`／`precision`）の優先順位解決（クエリ句 > セッション変数 > 既定）
//!   とセッション状態（SQL-12）
//! - [`using_operation_id`][]: `USING OPERATION_ID '<id>'` 文末句の値型・検証
//! - [`ddl`][]: `CREATE TABLE`／`DROP TABLE`／`ALTER TABLE ADD COLUMN`（SQL-23）の実行本体と権限ゲート
//!   （判定点は `sql::privilege_gate` のみ。`require_ddl_permission` はそのファサード）
//! - [`using_plan`][]: `USING PLAN('<query>')` 文末句（`ORDER BY` の代替。SQL-5）の
//!   LLM クエリ展開結果 → 既存 C4 ハイブリッド実行形への束縛
//! - [`aggregate`][]: `GROUP BY` なし単一行集計の実行（SQL-13）。`GROUP BY` ありは [`group_by`]（SQL-14。
//!   `MAX_GROUPS`・`MAX_GROUP_KEY_TOTAL_BYTES` による有界化・`HAVING`・`ORDER BY`・`LIMIT`）へ委譲する。
//!   `bind_aggregate`／`execute_aggregate`／`BoundAggregate` は engine クレート外からも呼べる
//!   （`bind_aggregate` への到達は [`allowlist::validate_sql`] 経由のみ。`BoundAggregate::new` は対象外）
//! - [`sparse_cache`][]: hybrid 実行が参照する `SparseIndex`（BM25 語彙・統計）のテーブル世代整合キャッシュ
//! - [`scan`][]: ランキング段を持たない広域取得（`SELECT ... [WHERE ...] LIMIT n`）の実行。[`aggregate`] と
//!   同じく `VectorArena` を経由しない redb 直接走査で、`VECTOR` 列なしのテーブルでも動作する。
//!   `bind_scan`／`execute_scan`／`BoundScan` は engine クレート外からも呼べる
//! - [`statement_splitter`][]: 簡易クエリプロトコル 1 メッセージ内の複数 SQL 文の分割・文種別分類
//!   （WIRE-16。`wire-server::simple_query` から呼ばれる唯一の公開経路）
//! - [`relation`][]・[`generation_key`][]・[`relation_snapshot`][]: 複数テーブル対応基盤（SQL-28・RLS-10）。
//!   複数テーブル参照スコープの束縛（`42702` の曖昧列判定）、複数テーブルの `(table, generation)` 集合 +
//!   `PolicyContext` を鍵とする世代整合キャッシュ（[`arena_cache`]・[`sparse_cache`]・[`scalar_index`]・
//!   [`visible_cache`]・[`hnsw_cache`] は単一テーブル専用のまま）、テーブル単位の RLS 可視スナップショット
//!
//! `WHERE` 句の前方一致 `<col> LIKE '<prefix>%'`（EXT-3）は [`allowlist`] が構造を、
//! `crate::declarative_filter` が意味論を検証する（前方一致の末尾 1 つの `%` に加え、
//! `NOT LIKE`・中間 `%`・`_`・エスケープも受理済み）。`ILIKE`／`NOT ILIKE`（SQL-54）は ASCII 英字のみ
//! 畳み込み、`ESCAPE '<c>'` 句は構文層で既定の `\` 形へ正規化する。等価条件 `<col> = '<literal>'`
//! （SQL-2）と合わせて `crate::declarative_filter::MetadataFilter` へ一本化している。

//! 述語つき `UPDATE ... WHERE`（SQL-19。単一行・id 指定形 `UPDATE`〔SQL-17〕とは別型）の構文は
//! [`allowlist::validate_update_form`]（[`allowlist::ValidatedUpdateForm`] を返す）、束縛は
//! [`parser::bind_update_form`]（`WHERE` 述語は [`parser::bind_where_predicates`] を各 `SELECT` と共有）。
//! 1 文あたりの影響行数上限は [`parser::check_dml_affected_rows_with_limit`]（`UPDATE`・`DELETE` 述語形
//! 共通の唯一の判定点）で、**既定では上限を持たない**（[`parser::DmlLimits`] の `None`。`wire-server`
//! 起動時 CLI フラグ `--max-dml-affected-rows` で明示指定した場合のみ有効）。実行結線（候補行の確定・
//! 一括適用・原子性）は `sql/exec.rs` の `execute_predicate_update`／`execute_predicate_delete` が担う。

pub(crate) mod advisory_lock_fn;
pub mod aggregate;
#[cfg(test)]
mod aggregate_embedding_decode_tests;
pub(crate) mod aggregate_input;
pub mod allowlist;
pub(crate) mod alter_using;
pub(crate) mod arena_cache;
pub(crate) mod array_agg;
pub(crate) mod array_expand;
mod array_expr;
pub(crate) mod array_fn;
mod array_ops;
pub(crate) mod array_subquery;
mod case_item_name;
pub mod cast;
pub mod cast_value;
pub(crate) mod check_constraint;
pub(crate) mod colref_sink;
#[cfg(test)]
mod colref_sink_tests;
pub(crate) mod const_expr;
pub mod const_select;
pub(crate) mod constant_words;
pub mod copy;
pub mod copy_options;
pub(crate) mod correlated_exists;
pub(crate) mod correlated_scalar;
pub(crate) mod correlation;
pub(crate) mod ctas;
pub(crate) mod cte;
pub mod cursor;
pub(crate) mod cursor_recheck;
pub(crate) mod datetime_fn;
pub mod ddl;
pub(crate) mod ddl_column_type;
/// NoSQL `filter` 語彙拡張（範囲比較・`IN`・`OR`。Issue #945・NOSQL-14）の
/// 束縛入口。`wire-server` が SQL テキストを経由せず `WHERE` 相当の述語ツリーを
/// 組み立てて `bind_declarative_predicates` へ渡す（`allowlist`／`parser` の
/// SQL テキスト経由束縛と同一の実行意味論を共有する。第 2 の評価器を作らない）。
pub mod declarative_predicate;
pub(crate) mod derived_table;
pub(crate) mod describe;
pub mod dml_from;
pub(crate) mod embedded_unit;
pub(crate) mod function_scan;
pub(crate) mod generated_column;
#[cfg(test)]
mod generated_column_tests;
#[cfg(test)]
mod identity_column_tests;
pub mod insert_explain;
pub(crate) mod insert_select;
pub(crate) mod int8vec_knn;
pub(crate) mod interval_arith;
pub(crate) mod json_agg;
pub(crate) mod lateral_bind;
pub(crate) mod matview;
pub(crate) mod pg_catalog_name;
// MERGE の束縛（SQL-79・Issue #3352）。
pub mod merge_bind;
pub mod record_text;
pub(crate) mod recursive_cte;
pub(crate) mod recursive_eval;
#[cfg(test)]
mod serial_expansion_tests;
pub(crate) mod set_expr;
pub(crate) mod string_agg;
pub(crate) mod temp_catalog;
pub(crate) mod temp_oid;
// DDL を積んだ Tx の文の区間だけ張る、write txn 上の表スキーマの重ね見（SQL-80・Issue #3313）。
#[cfg(test)]
mod temp_catalog_tests;
#[cfg(test)]
mod temp_oid_tests;
#[cfg(test)]
mod temp_on_commit_tests;
pub(crate) mod temp_rows;
#[cfg(test)]
mod temp_rows_tests;
#[cfg(test)]
mod truncate_restart_identity_tests;
pub(crate) mod txn_overlay;
// `CREATE FUNCTION`／`DROP FUNCTION` の UDF カタログ書き込み経路（SQL-66・Issue #1920）。
pub mod udf_ddl;
// TRIGGER DDL（TABLE-45・Issue #1722）。
pub(crate) mod bit_distance;
pub mod default_privileges_ddl;
pub mod grant_ddl;
pub(crate) mod halfvec_knn;
pub mod owner_ddl;
pub mod policy_applicability;
pub mod policy_ddl;
pub(crate) mod privilege_gate;
pub mod role_ddl;
pub(crate) mod routine_fold;
pub(crate) mod sequence_scan;
pub mod trigger_ddl;
pub(crate) mod udf_load;
pub(crate) mod upsert_add;
pub(crate) mod upsert_expr;
pub(crate) mod upsert_where;
pub(crate) mod variance;
pub(crate) mod vector_distance;
pub(crate) mod vector_shape_fn;
#[cfg(test)]
mod write_time_ledger_tests;
// `SELECT DISTINCT`・`COUNT(DISTINCT <expr>)`（SQL-25 (c)・TASK-209）が共有する
// 正準キー化・予算管理。`allowlist`（構文の脱糖先）と `aggregate`／`group_by`
// （`Accumulator::CountDistinct` の予算管理）の双方から参照される。
pub(crate) mod cell_sort;
pub(crate) mod cte_explain;
pub(crate) mod distinct;
pub(crate) mod dml_from_returning;
pub(crate) mod dml_target_alias;
pub mod exec;
pub(crate) mod exec_stats;
pub mod explain;
pub mod explain_analyze;
pub mod explain_dml;
pub(crate) mod explain_json;
pub(crate) mod explain_options;
pub(crate) mod explain_tree;
pub(crate) mod explain_verbose;
pub(crate) mod expr_program;
pub(crate) mod expression_key_index;
pub(crate) mod fetch_clause;
pub mod generation_key;
pub(crate) mod gin_scan;
pub mod group_by;
pub(crate) mod grouping_sets;
pub(crate) mod hnsw_cache;
pub(crate) mod hnsw_hybrid;
pub(crate) mod hnsw_observe;
/// `[INNER|LEFT|RIGHT|FULL] JOIN`（等価結合の left-deep 連鎖・集計形・スカラー
/// `ORDER BY`）の束縛・実行本体（SQL-28・RLS-10、TASK-212、Issue #925・#926・
/// #1190）。`sql::allowlist::ValidatedJoin` を受け取り、
/// `core.rs::EngineCore` の SQL 実行経路から呼ばれる（`sql::set_op` と同じ
/// 構成）。
pub mod hybrid_detail;
pub mod hybrid_tuning;
pub(crate) mod index_expr;
pub(crate) mod index_implication;
pub(crate) mod index_predicate;
pub(crate) mod index_udf;
pub(crate) mod insert_select_scope;
pub(crate) mod join;
pub(crate) mod join_window_expr;
pub(crate) mod json_fn;
pub(crate) mod jsonpath_fn;
pub mod keyset;
pub mod lexer;
pub mod lock_table;
pub mod mode;
pub(crate) mod name_match;
pub(crate) mod numeric_fn;
pub(crate) mod object_privilege;
pub(crate) mod order_value;
pub(crate) mod param_coerce;
pub(crate) mod param_infer;
pub mod params;
// MERGE の `$n` 位置規則・型推論入力・Describe 用ダミーフラグ（SQL-79・Issue #3352）。
pub(crate) mod params_merge;
pub mod parser;
pub mod partitioned;
pub(crate) mod pk_point;
pub mod plan;
pub(crate) mod policy_eval;
pub(crate) mod policy_expr;
pub(crate) mod policy_reads;
pub(crate) mod qualified_column;
pub(crate) mod read_set;
pub(crate) mod reg_resolve;
pub(crate) mod regex_op;
pub mod relation;
pub(crate) mod relation_name;
pub mod relation_snapshot;
pub(crate) mod rerank_stage;
pub mod returning;
pub(crate) mod row_compare;
pub mod row_lock;
pub(crate) mod row_policy;
pub(crate) mod savepoint;
pub(crate) mod scalar_index;
pub(crate) mod scalar_plan;
pub mod scan;
pub(crate) mod schema_dependency;
pub(crate) mod schema_privilege;
pub mod search_path;
pub(crate) mod sequence_fn;
pub(crate) mod sequence_scope;
pub(crate) mod series_join;
pub mod session_settings;
pub mod session_word;
pub mod set_constraints;
pub(crate) mod set_op;
pub(crate) mod set_op_explain;
pub(crate) mod sparse_cache;
pub mod statement_splitter;
#[cfg(test)]
mod stored_arith_tests;
pub(crate) mod string_fn;
pub(crate) mod subquery;
pub(crate) mod time_fn;
pub mod transaction;
pub(crate) mod type_name_position;
pub mod udf_call;
pub(crate) mod view;
pub(crate) mod view_alias;
pub(crate) mod view_buffered;
pub(crate) mod view_check;
pub(crate) mod view_dml;
pub(crate) mod view_insert;
pub(crate) mod view_replace;
pub(crate) mod view_resolution;
pub(crate) mod view_updatable;
pub(crate) mod view_write_dispatch;
pub(crate) mod view_write_scope;
pub(crate) mod visible_cache;
pub(crate) mod where_negation;
pub(crate) mod where_tree;
pub(crate) mod window;
pub(crate) mod window_clause;

/// [`scalar_plan::ScalarShapeInput`]（`pub`）の `or_filters` フィールドの要素型を
/// 外部から名前解決可能にするための再エクスポート（TASK-208・SQL-24、
/// Issue #912）。`where_tree` モジュール自体は内部実装として `pub(crate)` の
/// まま維持する（`ScalarIndexCacheStats`・`AnnPlan` 等と同方針）。
pub use where_tree::BoundOrGroup;

/// `EngineCore::sparse_index_cache_stats`（`pub`）の戻り値型を外部から
/// 名前解決可能にするための再エクスポート。`sparse_cache` モジュール自体は
/// 内部実装として `pub(crate)` のまま維持する。
pub use scalar_index::ScalarIndexCacheStats;
pub use sparse_cache::SparseIndexCacheStats;

/// [`explain::build_explain_result`]（TASK-186・NOSQL-10 の前提。Issue #730）が
/// 要求する入力型・分類関数を外部から名前解決可能にするための再エクスポート。
/// `hnsw_cache`（Issue #408・#409・#410 の索引キャッシュ実装本体）・
/// `scalar_plan` モジュール自体は内部実装として `pub(crate)` のまま維持する
/// （`ScalarIndexCacheStats`／`SparseIndexCacheStats` と同方針）。
pub use hnsw_cache::{classify_ann_plan, AnnPlan, AnnShapeInput};
pub use scalar_plan::{classify_scalar_plan, ScalarPlan, ScalarShapeInput};
pub mod using_operation_id;
pub mod writer_hold;

/// `allowlist::ValidatedAlterTableAddColumn::column_type`（TASK-202・SQL-23。
/// Issue #900）を外部から名前解決可能にするための再エクスポート。
/// `ddl_column_type` モジュール自体は内部実装として `pub(crate)` のまま維持する
/// （`ScalarIndexCacheStats`・`AnnPlan` 等と同方針）。`SqlOutcome::AlterTable` の
/// 中身（`AlterTableOutcome`）は公開モジュール [`ddl`] から直接参照できる
/// （`CreateTableOutcome`／`DropTableOutcome` と同じ扱い）。
pub use ddl_column_type::{SerialKind, SqlColumnTypeName};
pub(crate) mod using_plan;

/// `EngineCore::visible_bitmap_cache_stats`（`pub`）の戻り値型を外部から
/// 名前解決可能にするための再エクスポート。`visible_cache` モジュール自体は
/// 内部実装として `pub(crate)` のまま維持する（`SparseIndexCacheStats` と同方針）。
pub use visible_cache::VisibleBitmapCacheStats;

/// `EngineCore::execute_sql_in_session`（TASK-161）の成功応答。`SELECT` は
/// [`exec::QueryResult`] を、`SET search_mode` は解決前の設定値（[`mode::SearchMode`]）
/// そのものを返す。variant が追加されうるため、網羅的な `match` にはワイルドカードアームが必要
/// （**BREAKING CHANGE** の扱い）。
#[derive(Debug, Clone, PartialEq)]
pub enum SqlOutcome {
    Query(exec::QueryResult),
    SetSearchMode(mode::SearchMode),
    /// `SET [SESSION] TIME ZONE ...`／`SET timezone ...` の成功応答（CommandComplete `SET`。
    /// TABLE-33・Issue #1575）。新しい値は `SessionState::time_zone` が保持する。
    ///
    /// **Issue #1575 で追加した破壊的変更（BREAKING CHANGE）**: variant を追加した
    /// （既存の網羅的 `match` はワイルドカードアームの追加が必要）。
    SetTimeZone,
    /// `SET [SESSION] search_path ...`／`RESET search_path` の成功応答（CommandComplete は `SET`・
    /// `RESET`。TABLE-27・Issue #1715）。新しい値は `SessionState::search_path` が保持する。
    /// `reset` は `RESET search_path` で実行された応答か（wire のタグの出し分け用）。
    ///
    /// **Issue #1715 で追加した破壊的変更（BREAKING CHANGE）**: variant を追加した。
    SetSearchPath {
        reset: bool,
    },
    /// `SET [SESSION] row_security ...`／`RESET row_security` の成功応答（タグは `SET`・`RESET`。
    /// RLS-13・Issue #2278）。新しい値は `SessionState::row_security` が保持する。
    ///
    /// **Issue #2278 で追加した破壊的変更（BREAKING CHANGE）**: variant を追加した。
    SetRowSecurity {
        reset: bool,
    },
    /// `SET [SESSION] statement_timeout ...`／`RESET statement_timeout` の成功応答（タグは `SET`・`RESET`。
    /// SQL-71・Issue #1954）。新しい値は `SessionState::statement_timeout` が保持する。
    ///
    /// **Issue #1954 で追加した破壊的変更（BREAKING CHANGE）**: variant を追加した。
    SetStatementTimeout {
        reset: bool,
    },
    /// `SET [SESSION] hnsw.ef_search ...`／`RESET hnsw.ef_search` の成功応答（タグは `SET`・`RESET`。
    /// SQL-73・Issue #2030）。新しい値は `SessionState::hnsw_ef_search` が保持する。
    ///
    /// **Issue #2030 で追加した破壊的変更（BREAKING CHANGE）**: variant を追加した。
    SetHnswEfSearch {
        reset: bool,
    },
    /// `SET [SESSION] hnsw.iterative_scan|hnsw.max_scan_tuples ...`／`RESET ...` の成功応答
    /// （タグは `SET`・`RESET`。SQL-73・Issue #2033）。新しい値は `SessionState` が保持する。
    ///
    /// **Issue #2033 で追加した破壊的変更（BREAKING CHANGE）**: variant を追加した。
    SetHnswScanSetting {
        reset: bool,
    },
    /// 汎用の `SET`／`RESET`（`application_name` 等。Issue #4529）の成功応答（タグは `SET`・`RESET`）。
    ///
    /// **破壊的変更（BREAKING CHANGE）**: variant を追加した。
    SetSetting {
        reset: bool,
    },
    /// `SHOW timezone`／`SHOW TIME ZONE` の応答（列名 `TimeZone`・text の 1 行。CommandComplete
    /// タグは PG と同じ `SHOW`。TABLE-33・Issue #1575）。行の形は通常の検索 SELECT と同じで、
    /// タグだけが異なるため `Query` とは別 variant にしている。
    ///
    /// **Issue #1575 で追加した破壊的変更（BREAKING CHANGE）**: variant を追加した。
    Show(exec::QueryResult),
    /// `CREATE FUNCTION <name>(...) AS <expr>`（TASK-79・SQL-9）がセッションへの
    /// 登録に成功したことを示す応答。登録された関数名を保持する。
    CreateFunction {
        name: String,
    },
    /// `DROP FUNCTION <name> [(<型>, ...)]`（SQL-66・Issue #1920）が成功したことを示す応答。
    ///
    /// **BREAKING CHANGE**（Issue #1920）: 本 variant の追加により `SqlOutcome` を網羅的に
    /// マッチする既存コードはすべて更新済み。
    DropFunction(udf_ddl::DropFunctionOutcome),
    /// `CREATE [OR REPLACE] TRIGGER`（TABLE-45・Issue #1722）が成功したことを示す応答。
    ///
    /// **BREAKING CHANGE**（Issue #1722）: 本 variant の追加により `SqlOutcome` を網羅的に
    /// マッチする既存コードはすべて更新済み。
    CreateTrigger(trigger_ddl::CreateTriggerOutcome),
    /// `DROP TRIGGER [IF EXISTS]`（TABLE-45・Issue #1722）が成功したことを示す応答。
    ///
    /// **BREAKING CHANGE**（Issue #1722）: `CreateTrigger` と同じ。
    DropTrigger(trigger_ddl::DropTriggerOutcome),
    /// `CREATE POLICY`（RLS-13、Issue #2274）。
    ///
    /// **BREAKING CHANGE**（Issue #2274）: `SqlOutcome` への variant 追加。
    CreatePolicy(policy_ddl::CreatePolicyOutcome),
    /// `ALTER POLICY`（RLS-13、Issue #2274）。
    AlterPolicy(policy_ddl::AlterPolicyOutcome),
    /// `DROP POLICY`（RLS-13、Issue #2274）。
    DropPolicy(policy_ddl::DropPolicyOutcome),
    /// `GRANT`／`REVOKE`（SQL-40、Issue #1965）が成功したことを示す応答（CommandComplete タグ `GRANT`／`REVOKE`）。
    ///
    /// **BREAKING CHANGE**（Issue #1965）: `SqlOutcome` への variant 追加。
    GrantRevoke(grant_ddl::GrantRevokeOutcome),
    /// `ALTER DEFAULT PRIVILEGES`（SQL-40、Issue #2237）が成功したことを示す応答（CommandComplete タグ
    /// `ALTER DEFAULT PRIVILEGES`）。
    ///
    /// **BREAKING CHANGE**（Issue #2237）: `SqlOutcome` への variant 追加。
    AlterDefaultPrivileges(default_privileges_ddl::AlterDefaultPrivilegesOutcome),
    /// `ALTER {TABLE|VIEW|MATERIALIZED VIEW|SCHEMA} ... OWNER TO`（SQL-40、Issue #2236。コマンドタグは
    /// 対象に応じた `ALTER <種別>`）。
    ///
    /// **BREAKING CHANGE**（Issue #2236）: `SqlOutcome` への variant 追加。
    AlterOwner(owner_ddl::AlterOwnerOutcome),
    /// `CREATE ROLE`／`CREATE USER`（SQL-39、Issue #1962。コマンドタグは PostgreSQL と同じく `CREATE ROLE`）。
    ///
    /// **BREAKING CHANGE**（Issue #1962）: `SqlOutcome` への variant 追加。
    CreateRole(role_ddl::CreateRoleOutcome),
    /// `DROP ROLE`／`DROP USER`（SQL-39、Issue #1962）。
    ///
    /// **BREAKING CHANGE**（Issue #1962）: `SqlOutcome` への variant 追加。
    DropRole(role_ddl::DropRoleOutcome),
    /// `ALTER ROLE`／`ALTER USER`（SQL-39、Issue #1963。コマンドタグは `ALTER ROLE`）。`RENAME TO` も同じ。
    ///
    /// **BREAKING CHANGE**（Issue #1963）: `SqlOutcome` への variant 追加。
    AlterRole(role_ddl::AlterRoleOutcome),
    /// `SET [SESSION] ROLE`／`RESET ROLE` が成功したことを示す応答（SQL-39、Issue #1963）。`reset` が真なら
    /// `RESET ROLE`（CommandComplete タグ `RESET`）、偽なら `SET ROLE`（タグ `SET`）。
    ///
    /// **BREAKING CHANGE**（Issue #1963）: `SqlOutcome` への variant 追加。
    SetRole {
        reset: bool,
    },
    /// `DISCARD ALL` の成功（CommandComplete タグ `DISCARD ALL`。Issue #3545）。
    ///
    /// **BREAKING CHANGE**（Issue #3545）: `SqlOutcome` への variant 追加。
    DiscardAll,
    /// `RESET ALL` の成功（CommandComplete タグ `RESET`。Issue #4575）。
    ///
    /// **BREAKING CHANGE**（Issue #4575）: `SqlOutcome` への variant 追加。
    ResetAll,
    /// `DEALLOCATE ALL` の成功（CommandComplete タグ `DEALLOCATE ALL`。Issue #4575）。
    ///
    /// **BREAKING CHANGE**（Issue #4575）: `SqlOutcome` への variant 追加。
    DeallocateAll,
    /// `DO` ブロックの実行完了（CommandComplete タグ `DO`。SQL-68・Issue #2228）。
    ///
    /// **BREAKING CHANGE**（Issue #2228）: `SqlOutcome` への variant 追加。
    Do,
    /// `LOCK [TABLE]` の成功（CommandComplete タグ `LOCK TABLE`。SQL-38・Issue #1958）。
    ///
    /// **BREAKING CHANGE**（Issue #1958）: `SqlOutcome` への variant 追加。
    Lock,
    /// `EXPLAIN SELECT ... USING PLAN(...)`（TASK-78・SQL-6）の応答。検索本体は
    /// 実行せず、LLM クエリ展開・モード解決結果を可視化する `QUERY PLAN` 単一列の
    /// [`exec::QueryResult`]（`sql::explain` モジュールが構築）を返す。
    Explain(exec::QueryResult),
    /// `INSERT INTO <table> (...) VALUES (...) USING OPERATION_ID '<id>'`
    /// （TASK-82・SQL-10）がセッション経由の実行経路
    /// （[`crate::core::EngineCore::execute_sql_in_session`]）で成功したことを
    /// 示す応答。検証・実行本体は既存の
    /// [`crate::core::EngineCore::execute_insert_sql`]（TASK-80）に委譲しており、
    /// 本 variant はその [`exec::InsertOutcome`] をそのまま運ぶ薄いラッパー。
    Insert(exec::InsertOutcome),
    /// `TRUNCATE TABLE <table> USING OPERATION_ID '<id>'`（TASK-193・SQL-22）が
    /// セッション経由の実行経路で成功したことを示す応答。検証・実行本体は
    /// [`crate::core::EngineCore::execute_truncate_sql`] に委譲しており、本
    /// variant はその [`exec::TruncateOutcome`] をそのまま運ぶ薄いラッパー
    /// （`Insert` と同じ設計）。
    Truncate(exec::TruncateOutcome),
    /// `DELETE FROM <table> WHERE id = <n> USING OPERATION_ID '<id>'`
    /// （SQL-18・TASK-191・#867）がセッション経由の実行経路で成功したことを
    /// 示す応答。検証・実行本体は
    /// [`crate::core::EngineCore::execute_delete_sql`] に委譲しており、本
    /// variant はその [`exec::DeleteOutcome`] をそのまま運ぶ薄いラッパー
    /// （`Insert`・`Truncate` と同じ設計）。
    Delete(exec::DeleteOutcome),
    /// `MERGE`（SQL-79・Issue #3353）が成功したことを示す応答。件数は UPDATE と DELETE の実変更行数の合計で、
    /// 応答のコマンドタグは `MERGE <n>`（`RETURNING` つきの応答は [`SqlOutcome::Returning`] の `DmlCommand::Merge` で、タグは同じ `MERGE <n>`。Issue #3356）。
    ///
    /// **BREAKING CHANGE**（Issue #3353）: variant を追加した（既存の網羅的 `match` はアームの追加が必要）。
    Merge(exec::MergeOutcome),
    /// `RETURNING` 句（Issue #873・#1182・SQL-21）付きの `INSERT`（UPSERT を含む）／
    /// `DELETE`（単一行・述語形）／`UPDATE`（単一行・述語形）がセッション
    /// 経由の実行経路で成功したことを示す応答。`RETURNING` なしの
    /// `Insert`／`Delete`／`Update` variant とは別 variant として保持する
    /// （`RowDescription` を伴う応答形が異なるため。`wire-server::simple_query`
    /// は `result` から `RowDescription`／`DataRow`* を、`command`・
    /// `rows_affected` から `CommandComplete` タグ〔`INSERT 0 <n>`／
    /// `DELETE <n>`／`UPDATE <n>`〕を組み立てる）。検証・実行本体は
    /// [`exec::execute_insert_returning`]／[`exec::execute_delete_returning`]
    /// に委譲しており、本 variant はその [`exec::ReturningOutcome`] をそのまま
    /// 運ぶ薄いラッパー（`Insert`・`Delete` と同じ設計）。
    Returning(exec::ReturningOutcome),
    /// `UPDATE` がセッション経由の実行経路で成功したことを示す応答。単一行・
    /// `id` 完全一致形（`UPDATE <table> SET <col> = <lit>[, ...] WHERE id = <n>
    /// USING OPERATION_ID '<id>'`。SQL-17・TASK-191、Issue #865）は
    /// [`crate::core::EngineCore::execute_update_sql`] に、述語形
    /// （`UPDATE <table> SET ... WHERE ... USING OPERATION_ID '<id>'`。
    /// SQL-19・TASK-192、Issue #871）は
    /// [`crate::core::EngineCore::execute_sql_in_session`] の `UPDATE` 分岐に
    /// それぞれ委譲しており、本 variant はいずれの場合もその
    /// [`exec::UpdateOutcome`] をそのまま運ぶ薄いラッパー（`Insert`・
    /// `Truncate`・`Delete` と同じ設計）。
    ///
    /// **BREAKING CHANGE**（Issue #865）: 本 variant の追加により `SqlOutcome`
    /// を網羅的にマッチする既存コード（`crate::core::EngineCore`・
    /// `wire-server::simple_query`）はすべて更新済み。クレート外で `SqlOutcome`
    /// を網羅的にマッチするコードがあれば追随が必要。
    Update(exec::UpdateOutcome),
    /// `BEGIN [WORK|TRANSACTION]`（SQL-31・TASK-221）が成功したことを示す応答。
    /// `wire-server::simple_query` は `CommandComplete` タグ `BEGIN` を返す。
    ///
    /// **BREAKING CHANGE**（Issue #942）: 本 variant の追加により `SqlOutcome`
    /// を網羅的にマッチする既存コードは更新が必要。
    Begin,
    /// `START TRANSACTION`（Issue #1930・SQL-69 ポインタ。契約はポインタ先に従う）。
    /// **BREAKING CHANGE**: variant 追加。
    StartTransaction,
    /// `SET TRANSACTION`／`SET SESSION CHARACTERISTICS AS TRANSACTION`（Issue #1939）の成功応答。
    /// `wire-server::simple_query` は `CommandComplete` タグ `SET` を返す。
    /// **BREAKING CHANGE**: variant 追加。
    SetTransaction,
    /// `SET CONSTRAINTS`（Issue #4242）の成功応答。`wire-server::simple_query` は `CommandComplete`
    /// タグ `SET CONSTRAINTS` を返す。**BREAKING CHANGE**: variant 追加。
    SetConstraints,
    /// `COMMIT [WORK|TRANSACTION]`（SQL-31・TASK-221）が成功したことを示す応答。
    /// `wire-server::simple_query` は `CommandComplete` タグ `COMMIT` を返す。
    Commit,
    /// `ROLLBACK [WORK|TRANSACTION]`（SQL-31・TASK-221）が成功したことを示す応答。
    /// `wire-server::simple_query` は `CommandComplete` タグ `ROLLBACK` を返す。
    Rollback,
    /// `SAVEPOINT <name>`（SQL-69・Issue #1942）が成功したことを示す応答。
    /// `wire-server::simple_query` は `CommandComplete` タグ `SAVEPOINT` を返す。
    /// **BREAKING CHANGE**: variant 追加。
    Savepoint,
    /// `RELEASE [SAVEPOINT] <name>`（SQL-69・Issue #1942）が成功したことを示す応答。
    /// `wire-server::simple_query` は `CommandComplete` タグ `RELEASE` を返す。
    /// **BREAKING CHANGE**: variant 追加。
    ReleaseSavepoint,
    /// `CREATE TABLE <table> (<col> <type>[, ...]) [;]`（SQL-23・TASK-85・
    /// TASK-202、Issue #899）がセッション経由の実行経路
    /// （`crate::core::EngineCore::execute_parsed_in_session`）で成功したことを
    /// 示す応答。DDL 実行権限ゲート（[`ddl::require_ddl_permission`]）を通過
    /// したセッションに限り到達する。本 variant はその
    /// [`ddl::CreateTableOutcome`] をそのまま運ぶ薄いラッパー（`Insert`・
    /// `Truncate`・`Delete`・`Update` と同じ設計）。
    ///
    /// **BREAKING CHANGE**（Issue #899）: 本 variant の追加により `SqlOutcome`
    /// を網羅的にマッチする既存コード（`crate::core::EngineCore`・
    /// `wire-server::simple_query`）はすべて更新済み。クレート外で `SqlOutcome`
    /// を網羅的にマッチするコードがあれば追随が必要。
    CreateTable(ddl::CreateTableOutcome),
    /// `CREATE TABLE <name> [(<col>, ...)] AS <SELECT> [WITH [NO] DATA]`（SQL-52・Issue #1678）が
    /// 成功したことを示す応答。`wire-server::simple_query` は投入した場合 `SELECT <n>`、
    /// `WITH NO DATA`・`IF NOT EXISTS` の no-op は `CREATE TABLE AS` のタグを返す。
    ///
    /// **BREAKING CHANGE**（Issue #1678）: 本 variant の追加により `SqlOutcome` を網羅的に
    /// マッチする既存コード（`crate::core::EngineCore`・`wire-server`）はすべて更新済み。
    CreateTableAs(ddl::CreateTableAsOutcome),
    /// `DROP TABLE <table>`（SQL-23・TASK-203、Issue #902）がセッション経由の
    /// 実行経路（`crate::core::EngineCore::execute_parsed_in_session`）で
    /// 成功したことを示す応答。DDL 実行権限ゲート（`ddl::require_ddl_permission`）を
    /// 通過したセッションに限り到達する。本 variant はその [`ddl::DropTableOutcome`]
    /// をそのまま運ぶ薄いラッパー（`Insert`・`Truncate`・`Delete`・`Update` と
    /// 同じ設計）。
    ///
    /// **BREAKING CHANGE**（Issue #902）: 本 variant の追加により `SqlOutcome`
    /// を網羅的にマッチする既存コード（`crate::core::EngineCore`・
    /// `wire-server::simple_query`）はすべて更新済み。クレート外で `SqlOutcome`
    /// を網羅的にマッチするコードがあれば追随が必要。
    DropTable(ddl::DropTableOutcome),
    /// `DECLARE <name> [SCROLL | NO SCROLL | ...] CURSOR FOR <SELECT>`（WIRE-15・TASK-218）がセッション
    /// 経由の実行経路（`crate::core::EngineCore::execute_sql_in_txn`。カーソルは
    /// 明示トランザクション内でのみ有効）で成功したことを示す応答。
    /// `wire-server::simple_query` は `CommandComplete` タグ `DECLARE CURSOR`
    /// （件数を持たない固定タグ）を返す。
    ///
    /// **BREAKING CHANGE**（WIRE-15・TASK-218）: 本 variant の追加により
    /// `SqlOutcome` を網羅的にマッチする既存コード（`crate::core::EngineCore`・
    /// `wire-server::simple_query`）はすべて更新済み。クレート外で `SqlOutcome`
    /// を網羅的にマッチするコードがあれば追随が必要。
    DeclareCursor,
    /// `FETCH [ NEXT | ALL | [FORWARD] { <n> | ALL } ] { FROM | IN } <name>`（WIRE-15・TASK-218）が成功したことを
    /// 示す応答。内側 `DECLARE` 時点で確定済みの行から未取得分を払い出すのみで
    /// 検索本体は再実行しない。`wire-server::simple_query` は `RowDescription`／
    /// `DataRow`* に続けて `CommandComplete` タグ `FETCH <実際に送出した行数>`
    /// （`TagShape::Dynamic("FETCH")`）を送出する。
    Fetch(exec::QueryResult),
    /// `CLOSE <name>`（WIRE-15・TASK-218）が成功したことを示す応答。
    /// `wire-server::simple_query` は `CommandComplete` タグ `CLOSE CURSOR`
    /// （件数を持たない固定タグ）を返す。
    CloseCursor,
    /// `MOVE [<向き>] { FROM | IN } <name>`（Issue #3336・WIRE-27）が成功したことを示す応答。
    /// 値は同じ向きの `FETCH` が返す行数。行は返さず、`wire-server::simple_query` は
    /// `CommandComplete` タグ `MOVE <n>` のみを送出する。BREAKING CHANGE: 公開 enum への variant 追加。
    Move(u64),
    /// `ALTER TABLE <table> ADD COLUMN <column> <type>`（TASK-202・SQL-23。
    /// Issue #900）がセッション経由の実行経路で成功したことを示す応答。DDL
    /// 権限ゲート（`sql::ddl::require_ddl_permission`）・実行本体
    /// （`sql::ddl::execute_alter_table_add_column`）は
    /// [`crate::core::EngineCore::execute_parsed_in_session`] の `AlterTable`
    /// 分岐に委譲しており、本 variant はその [`ddl::AlterTableOutcome`] を
    /// そのまま運ぶ薄いラッパー（`Insert`・`Truncate` と同じ設計）。
    AlterTable(ddl::AlterTableOutcome),
    /// `CREATE VIEW <name> AS <body>`（TABLE-18・SQL-23・TASK-205、Issue #909）
    /// がセッション経由の実行経路で成功したことを示す応答。`DropTable` と
    /// 同じ設計で、本 variant はその [`ddl::CreateViewOutcome`] をそのまま
    /// 運ぶ薄いラッパー。
    ///
    /// **BREAKING CHANGE**（Issue #909）: 本 variant の追加により `SqlOutcome`
    /// を網羅的にマッチする既存コードはすべて更新済み。
    CreateView(ddl::CreateViewOutcome),
    /// `CREATE MATERIALIZED VIEW ...`（TABLE-42・Issue #1664）がセッション経由の実行経路で成功した
    /// ことを示す応答（[`ddl::CreateMaterializedViewOutcome`] を運ぶ薄いラッパー）。
    ///
    /// **BREAKING CHANGE**（Issue #1664）: 本 variant の追加により `SqlOutcome` を網羅的に
    /// マッチする既存コードはすべて更新済み。
    CreateMaterializedView(ddl::CreateMaterializedViewOutcome),
    /// `REFRESH MATERIALIZED VIEW ...`（TABLE-42・Issue #1665）が成功したことを示す応答
    /// （[`ddl::RefreshMaterializedViewOutcome`]。件数は運ばない）。
    ///
    /// **BREAKING CHANGE**（Issue #1665）: 本 variant の追加により `SqlOutcome` を網羅的に
    /// マッチする既存コードはすべて更新済み。
    RefreshMaterializedView(ddl::RefreshMaterializedViewOutcome),
    /// `DROP VIEW <name>`（TABLE-18・SQL-23・TASK-205、Issue #909）がセッション
    /// 経由の実行経路で成功したことを示す応答。
    ///
    /// **BREAKING CHANGE**（Issue #909）: 本 variant の追加により `SqlOutcome`
    /// を網羅的にマッチする既存コードはすべて更新済み。
    DropView(ddl::DropViewOutcome),
    /// `DROP MATERIALIZED VIEW [IF EXISTS] <name>[, ...] [CASCADE | RESTRICT]`（TABLE-42 (5)・
    /// TABLE-37、Issue #1667）がセッション経由の実行経路で成功したことを示す応答。
    ///
    /// **BREAKING CHANGE**（Issue #1667）: 本 variant の追加により `SqlOutcome` を網羅的に
    /// マッチする既存コードはすべて更新済み。
    DropMaterializedView(ddl::DropMaterializedViewOutcome),
    /// `CREATE INDEX <name> ON <table> [USING hnsw] (<col>[, ...])`（TASK-206・
    /// INDEX-7・SQL-23、Issue #908）がセッション経由の実行経路で成功したことを
    /// 示す応答（[`ddl::CreateIndexOutcome`] を運ぶ薄いラッパー）。
    ///
    /// **BREAKING CHANGE**（Issue #908）: 本 variant の追加により `SqlOutcome`
    /// を網羅的にマッチする既存コードはすべて更新済み。
    CreateIndex(ddl::CreateIndexOutcome),
    /// `DROP INDEX <name>`（TASK-206・INDEX-7・SQL-23、Issue #908）がセッション
    /// 経由の実行経路で成功したことを示す応答。
    ///
    /// **BREAKING CHANGE**（Issue #908）: 本 variant の追加により `SqlOutcome`
    /// を網羅的にマッチする既存コードはすべて更新済み。
    DropIndex(ddl::DropIndexOutcome),
    /// `CREATE TYPE <name> AS ENUM (...)`（TABLE-14・SQL-23・TASK-198、
    /// Issue #1194）がセッション経由の実行経路で成功したことを示す応答。
    ///
    /// **BREAKING CHANGE**（Issue #1194）: 本 variant の追加により `SqlOutcome`
    /// を網羅的にマッチする既存コードはすべて更新済み。
    CreateType(ddl::CreateTypeOutcome),
    /// `DROP TYPE <name>`（TABLE-14・SQL-23・TASK-198、Issue #1194）が
    /// セッション経由の実行経路で成功したことを示す応答。
    ///
    /// **BREAKING CHANGE**（Issue #1194）: 本 variant の追加により `SqlOutcome`
    /// を網羅的にマッチする既存コードはすべて更新済み。
    DropType(ddl::DropTypeOutcome),
    /// `CREATE SEQUENCE <name> [option ...]`（TABLE-24・SQL-23、Issue #1688）が
    /// セッション経由の実行経路で成功したことを示す応答。
    ///
    /// **BREAKING CHANGE**（Issue #1688）: 本 variant の追加により `SqlOutcome`
    /// を網羅的にマッチする既存コードはすべて更新済み。
    CreateSequence(ddl::CreateSequenceOutcome),
    /// `DROP SEQUENCE <name>`（TABLE-24・SQL-23、Issue #1688）が
    /// セッション経由の実行経路で成功したことを示す応答。
    ///
    /// **BREAKING CHANGE**（Issue #1688）: 本 variant の追加により `SqlOutcome`
    /// を網羅的にマッチする既存コードはすべて更新済み。
    DropSequence(ddl::DropSequenceOutcome),
    /// `CREATE SCHEMA [IF NOT EXISTS] <name>`（TABLE-27、Issue #1713）がセッション経由の実行経路で
    /// 成功したことを示す応答。
    ///
    /// **BREAKING CHANGE**（Issue #1713）: 本 variant の追加により `SqlOutcome`
    /// を網羅的にマッチする既存コードはすべて更新済み。
    CreateSchema(ddl::CreateSchemaOutcome),
    /// `DROP SCHEMA [IF EXISTS] <name> [RESTRICT]`（TABLE-27、Issue #1713）がセッション経由の
    /// 実行経路で成功したことを示す応答。
    ///
    /// **BREAKING CHANGE**（Issue #1713）: 本 variant の追加により `SqlOutcome`
    /// を網羅的にマッチする既存コードはすべて更新済み。
    DropSchema(ddl::DropSchemaOutcome),
    /// `ALTER SCHEMA <name> RENAME TO <new>`（TABLE-27、Issue #1716）の成功応答。
    ///
    /// **BREAKING CHANGE**（Issue #1716）: 本 variant の追加により `SqlOutcome` を網羅的に
    /// マッチするコードは追随が必要。
    AlterSchema(ddl::AlterSchemaOutcome),
    /// `ALTER SEQUENCE <name> ...`（`RENAME TO` を含む。TABLE-24・SQL-23、Issue #1689）が
    /// セッション経由の実行経路で成功したことを示す応答。
    ///
    /// **BREAKING CHANGE**（Issue #1689）: 本 variant の追加により `SqlOutcome`
    /// を網羅的にマッチする既存コードはすべて更新済み。
    AlterSequence(ddl::AlterSequenceOutcome),
}
