//! 障害回復系のガード・台帳の入口モジュール（TASK-92、対象ビヘイビア: RECOVER-1。ポインタ:
//! docs/spec/05-tasks.md TASK-92〜94・96・98・101・docs/spec/04-behavior/recovery.md）。
//! 各サブモジュールの詳細はそのモジュールドキュメントを参照。
//!
//! - [`required_op_id`]: `operation_id` 必須化ガード（RECOVER-1）。
//! - [`ledger`]: テーブル単位の `operation_id` 台帳（RECOVER-2・RECOVER-7）。重複拒否
//!   （RECOVER-3）は独立モジュールを持たず、[`ledger::record_in_txn`] が内容ハッシュ
//!   （[`content_hash`]。RECOVER-10）の照合で直接判定する（一致なら `23505`・不一致なら `22023`）。
//! - [`commit_boundary`]: commit 成功境界と応答一意性の保証（RECOVER-5。安全性側）。
//! - [`panic_hook`]: 観測可能性側（RECOVER-6・ERR-1）。[`commit_boundary`] の abort を無効化せず、
//!   その前段で緊急応答の送出を試みる。
//! - [`fail_fast`]: 内部エラーの 2 系統統一（RECOVER-8）。`Result::Err` は ERR-1 応答で処理継続、
//!   panic は経路・スレッドを問わずプロセスを終了させる最終防衛線（commit-pending 限定の
//!   `commit_boundary`・`panic_hook` の abort とは範囲が異なる）。
//! - [`partitioned_job`]: 分割実行 DML（チャンクごとに commit する非原子の述語形
//!   `UPDATE`／`DELETE`）のジョブ状態・再開位置の永続化と実行中ジョブ登録簿（RECOVER-11。
//!   ADR `docs/design/partitioned-dml.md`）。
//! - [`stderr_log`]: `fail_fast` の例外として、診断用 stderr 出力の書き込み失敗
//!   （読み手が閉じた後の `EPIPE` 等）を無視する。例外の範囲は診断ログの書き込みに限り、
//!   `fail_fast` 本体の abort 契約は変えない。

pub mod commit_boundary;
pub(crate) mod content_hash;
pub mod fail_fast;
pub mod ledger;
pub mod panic_hook;
// 後続 Issue（#1128 実行器・#1129 SQL 表層）が使う API を先行して提供するため、
// 結線前は未使用警告が出る（結線後に外す）。
#[allow(dead_code)]
pub(crate) mod partitioned_job;
pub mod required_op_id;
pub mod stderr_log;
#[cfg(test)]
mod table23_ledger_compat_tests;
