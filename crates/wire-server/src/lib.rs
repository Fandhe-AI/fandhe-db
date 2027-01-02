//! wire-server: PostgreSQL wire プロトコル v3 互換の自作実装ライブラリ層。
//!
//! `src/main.rs` と `tests/` の双方から使えるよう lib+bin 構成にしている。責務は接続の受け付けと
//! wire プロトコルのパース/応答整形で、クエリの実処理は `engine` クレートへ委譲する。
//! 主要モジュール（契約は各モジュールの doc を参照。対応ビヘイビアは WIRE-1〜WIRE-10・ERR-1）:
//! - 接続・認証: [`server`]（accept ループ・同時接続数の有界化・I/O タイムアウト。契約値は [`limits`]）・
//!   [`handshake`]・[`framing`]（長さ検証・fail-closed エラー分類）・[`auth`]（Argon2id 照合・
//!   `PolicyContext` へのテナント導出）・[`bind_guard`]（TLS 未構成時は loopback 限定。
//!   `main.rs::run_server` の唯一の bind 経路）
//! - 認証後メッセージ: [`protocol_dispatch`]（型バイト分類・未対応メッセージは fail-closed で拒否＋切断）・
//!   [`simple_query`]（'Q' 1 文の `EngineCore` への委譲）・[`result_encoder`]・[`error_response`]
//! - CLI opt-in 引数（`*_opt`）: 閉じた語彙パーサ。untrusted な CLI 文字列から engine の設定へ
//!   到達する唯一の入口で、engine への注入は `main.rs::run_server` の責務
//! - [`surface`]: `--surface`（SQL／NoSQL の排他選択）。`run_server` が選択に応じて
//!   `server::accept_loop_with_engine`／`http::listener::accept_loop_with_limiter` の 1 本だけを呼ぶ
//! - [`http`]: NoSQL 表層（HTTP/1.1 最小サブセット。wire とは独立した経路。セッション認証・
//!   Bearer ミドルウェア・`/v1/query` を含む）
//! - [`tls`]: 自作 TLS 1.3 サーバー側実装（WIRE-9・HTTP-10）。接続への結線は [`wire_stream`] と
//!   `docs/design/tls-wire-connection.md`
//! - `fault_injection`（feature `fault-injection` 限定・テスト専用）: commit 後 panic 注入

// RECOVER-8（fail_fast）の例外は engine 側 `recovery::stderr_log::write_line`／
// `engine::log_stderr!` に一本化する（Issue #1081）。通常ビルド・bin では
// `eprintln!` の再混入を lint で防ぎ、`#[cfg(test)]` のテストコードは対象外
// とする（`docs/design/stderr-log-write-failure.md` 参照）。
#![cfg_attr(not(test), deny(clippy::print_stderr))]

mod accept_failure;
pub mod auth;
pub mod auth_method_opt;
pub mod backup_opt;
#[cfg(unix)]
pub mod backup_socket;
pub(crate) mod binary_param;
pub mod bind_guard;
pub mod change_log_archive;
pub mod change_log_cleanup_opt;
pub mod change_log_opt;
pub mod connection_limits_opt;
pub(crate) mod copy;
pub(crate) mod copy_binary;
pub(crate) mod copy_binary_types;
pub mod correlated_limits_opt;
pub mod ddl_permission_opt;
pub mod dml_limits_opt;
pub mod dump_file;
pub mod dump_opt;
#[cfg(unix)]
pub mod dump_restore;
#[cfg(unix)]
pub mod dump_run;
#[cfg(unix)]
pub(crate) mod dump_tmp;
pub mod durability_opt;
pub mod english_stemmer_opt;
pub mod error_response;
pub mod extended_query;
#[cfg(feature = "fault-injection")]
pub mod fault_injection;
pub(crate) mod frame_receive;
pub mod framing;
pub mod function_limits_opt;
pub mod group_by_limits_opt;
pub mod handshake;
pub mod headline_limits_opt;
pub mod hnsw_scope_opt;
pub mod http;
pub mod incremental_opt;
pub mod join_limits_opt;
pub mod jsonpath_limits_opt;
pub mod limits;
pub(crate) mod liveness;
pub mod matview_cleanup;
pub mod matview_executor;
pub mod nesting_limits_opt;
#[cfg(unix)]
pub mod oid_floor_opt;
pub mod plpgsql_limits_opt;
pub mod protocol_dispatch;
pub(crate) mod receive_deadline;
pub mod recursive_cte_limits_opt;
pub mod regex_limits_opt;
#[cfg(unix)]
pub mod replica;
#[cfg(unix)]
pub mod replica_opt;
#[cfg(unix)]
pub mod replica_promote_opt;
#[cfg(unix)]
pub mod replica_resync;
#[cfg(unix)]
pub mod replica_resync_opt;
#[cfg(unix)]
pub mod replication;
#[cfg(unix)]
pub mod replication_conn;
pub mod replication_opt;
pub mod require_operation_id_opt;
pub mod require_where_for_dml_opt;
pub mod rerank_opt;
pub(crate) mod response_buffer;
#[cfg(unix)]
pub(crate) mod restore_generation_state;
pub mod restore_opt;
pub mod result_encoder;
pub mod result_limits_opt;
pub mod scan_limits_opt;
pub mod schema_limits_opt;
pub mod search_engine_opt;
pub(crate) mod send_deadline;
pub mod server;
pub mod simple_query;
pub mod sparsevec_limits_opt;
pub mod statement_timeout_opt;
pub mod surface;
pub mod sync_commit_wait;
pub mod system_catalog_opt;
pub mod temp_table_limits_opt;
#[cfg(test)]
mod test_util; // src 配下の単体テスト用の一時パス払い出し（Issue #2254）
pub mod text_analysis_opt;
pub mod text_query_limits_opt;
pub mod tls;
pub mod tls_opt;
pub mod transaction_limits_opt;
pub mod trigger_limits_opt;
pub mod verify_opt;
pub mod wasm_limits_opt;
pub mod window_limits_opt;
pub mod wire_stream;
pub mod write_lock_wait_opt;
