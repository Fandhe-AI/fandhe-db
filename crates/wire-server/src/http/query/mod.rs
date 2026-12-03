//! `POST /v1/query` の op 別写像の親モジュール（NOSQL-1〜NOSQL-10。
//! ポインタ: `docs/spec/04-behavior/nosql-surface.md`）。子モジュールの役割:
//!
//! - [`gate`] — 認証済み要求（`SessionPrincipal`）に対する入口本体。`tenant_id` 相当ヘッダの拒否・
//!   op 許可リスト判定・本文のスキーマ検証を行い、`engine` 接続済みなら各 op の `handle` へ
//!   ディスパッチする（`engine` 未接続時のみ暫定の `0A000`／501 応答）。
//! - [`schema`] — 構文解析（`engine::json::parse_json`）と意味的検証（必須キー欠落・未知キー・型不一致 → `42601`）。
//! - [`op`] — `op` 名を閉じた語彙へ分類する許可リスト（語彙外は `0A000`）。[`ident`] — 識別子形状検査（SQL 表層と同じ文字集合）。
//! - [`filter`] — `filter` 配列の `op` 語彙（`eq`／`prefix`）を `DeclarativeFilter` へ写像し `TableSchema` へ束縛する。
//! - [`search`]・[`scan`]・[`aggregate`] — 各 op を SQL 表層と同一形の束縛へ写像して実行する。
//!   `explain: true` は [`explain`] と `scan::handle_explain`・`aggregate::handle_explain` が担う。
//! - [`response`] — `QueryResult` → JSON 応答本文（`columns`／`rows`／`row_count`）への写像。
//! - [`insert`]・[`update`]・[`delete`]・[`upsert`] — 書き込み op を SQL 表層と同じ束縛関数・実行器へ写像する。
//!   [`dml_target`] が `update`／`delete` の対象行指定形（`where`／`filter` の排他、空配列 `filter: []` は `42601`）を判定する。
//! - [`typed_json`] — `insert`／`update`／`filter` が共有する「JSON 値 → `InsertLiteral`」写像（全列型対応）。
//! - [`ddl`] — `create_table`／`alter_table`／`drop_table`／`create_index`／`drop_index` を SQL 表層の DDL と同一の実行器へ到達させる。
//! - [`operation_id_source`] — 書き込み op の `operation_id` 供給元（本文／`Idempotency-Key` ヘッダ）の解決と不一致拒否。
//!   [`returning`] — 任意キー `returning` の値検査と分割実行との併用拒否。[`openapi`] — `OP_SCHEMAS` から OpenAPI 3.1 文書を生成するテスト支援。
//! - [`partitioned`] — 分割実行 DML の語彙（`mode`／`chunk` 修飾、`show_partitioned_dml`／`cancel_partitioned_dml`、
//!   部分完了 `VD001`・取り消し `VD002` の 409 本文）。

pub mod aggregate;
pub mod base64_std;
pub mod cursor;
pub mod ddl;
pub mod delete;
pub mod dml_target;
pub mod explain;
pub mod filter;
pub mod gate;
pub mod ident;
pub mod insert;
pub mod op;
pub mod openapi;
pub mod operation_id_source;
pub mod partitioned;
pub mod response;
pub mod returning;
pub mod scan;
pub mod schema;
pub mod search;
pub mod typed_json;
pub mod update;
pub mod upsert;
