//! 拡張クエリの Bind の段で行う `ON CONFLICT (列)` の索引推論（SQL-49・WIRE-16）。

use super::{table_schema_in, EngineCore, ParsedSql};
use crate::sql::allowlist::{ConflictTargetSpec, SqlSurfaceError};
use crate::sql::mode::SessionState;
use crate::sql::transaction::SessionTransaction;

impl EngineCore {
    /// VALUES 形 `INSERT ... ON CONFLICT (列)` の索引推論の失敗（`42P10`）を Bind の段で返す。
    /// - 対象: 列リスト形の対象を持つ永続側の `INSERT`。他の形は何もしない（Execute の判定に任せる）。
    /// - 読み取り源: writer を持つ Tx は共有 write txn、それ以外は最新の確定済みカタログ（Execute と同じ）。
    /// - 結果は捨てる。Execute は自分で読んだスキーマで推論し直す（多重防御）。
    /// - エラー: スキーマ取得の失敗はそのまま返す（fail-closed）。名前・件数は文言に含めない。
    pub fn check_conflict_inference_at_bind(
        &self,
        session: &SessionState,
        txn: &SessionTransaction<'_>,
        parsed: &ParsedSql,
    ) -> Result<(), SqlSurfaceError> {
        self.check_conflict_inference_at_bind_at(
            session,
            txn,
            parsed,
            &super::AutocommitReadPoint::empty(),
        )
    }

    /// [`Self::check_conflict_inference_at_bind`] の、自動コミットの共有スナップショット `point` を使う版（Issue #4302）。
    pub fn check_conflict_inference_at_bind_at(
        &self,
        session: &SessionState,
        txn: &SessionTransaction<'_>,
        parsed: &ParsedSql,
        point: &super::AutocommitReadPoint,
    ) -> Result<(), SqlSurfaceError> {
        let persistent = match parsed {
            ParsedSql::SessionRouted(routed) if routed.is_persistent() => routed.inner(),
            ParsedSql::SessionRouted(_) => return Ok(()),
            other => other,
        };
        let ParsedSql::Insert(stmt) = persistent else {
            return Ok(());
        };
        let Some(clause) = stmt.on_conflict.as_ref() else {
            return Ok(());
        };
        if !matches!(clause.target, ConflictTargetSpec::Columns(_)) {
            return Ok(());
        }
        let result = (|| {
            let schema = match txn.write_txn() {
                Some(write_txn) => table_schema_in(write_txn, &stmt.table_name)?,
                None => match point.snapshot_for(txn) {
                    Some(snap) => table_schema_in(snap, &stmt.table_name)?,
                    None => self.read_txn_with_schema(&stmt.table_name)?.1,
                },
            };
            crate::sql::parser::infer_conflict_target_columns(clause, &schema)
        })();
        result.map_err(|e| self.scrub_error_in_txn(session, txn, e))
    }
}
