//! NoSQL 表層（`--surface nosql`）が唯一の転送路として使う、自作 HTTP/1.1
//! 最小サブセットのモジュール群。
//!
//! `AGENTS.md` P1 の「Web API はスコープ外」が指す汎用 Web API フレームワークとは
//! 別物で、spec で規範化された内部転送プロトコル（HTTP-1〜13）を実装する。
//! pg wire v3 互換実装（[`crate::framing`] 等）と並ぶ、もう一方の表層の接続処理層。
//! エラー契約は SQL 表層（`wire_code` ＝ [`engine::error_format::ErrorClass`]）と
//! 完全共有し、新規 `wire_code` は追加しない。
//!
//! モジュール構成（ポインタ: `docs/spec/05-tasks.md` TASK-171〜175。PoC-15/TASK-182 は
//! private 資産のためポインタ参照のみで、コード・所見は転記しない）:
//! - 受信側の解析: [`request`]（要求行）・[`headers`]（ヘッダ部。固定上限・
//!   `Content-Length` 必須・`Transfer-Encoding` 拒否）・[`body`]（`Content-Type` と本文長
//!   1 MiB の読み取り前検証、UTF-8 昇格）・[`idempotency_key`]（HTTP-14 (2)）
//! - 応答側: [`status`]（`ErrorClass` → HTTP ステータス）・[`error_body`]（JSON エラー
//!   本文）・[`response`]（HTTP/1.1 応答バイト列）
//! - [`conn`][]: 接続 1 本ぶんの受理後処理と 503／`53300` の拒否経路
//! - [`listener`]: accept ループ本体。`main.rs::run_server` が SQL wire の
//!   [`crate::server::accept_loop_with_engine`] と排他選択で呼ぶ唯一の呼び出し元
//! - [`query`]: `POST /v1/query` の op 別写像（NOSQL-1〜NOSQL-16）
//! - [`session`]: HTTP セッション認証の構成要素（トークン・ストア・発行・失効。HTTP-4〜HTTP-8）
//! - [`router`]: production 入口のルータ。`/v1/session`・`/v1/session/close`・
//!   `/v1/query` へディスパッチし、それ以外は `conn::PlaceholderRouter` と同一の
//!   バイト列（`08P01`）で拒否する
//! - [`tls_transport`]: TLS opt-in 時の接続 1 本の TLS 終端（WIRE-9・HTTP-9・HTTP-10）

pub mod body;
pub(crate) mod conn;
pub mod date;
pub(crate) mod deadline_stream;
pub mod error_body;
pub mod headers;
pub mod idempotency_key;
pub mod listener;
pub mod openapi_endpoint;
pub mod query;
pub mod request;
pub mod response;
pub mod router;
pub mod session;
pub mod status;
pub(crate) mod tls_transport;
