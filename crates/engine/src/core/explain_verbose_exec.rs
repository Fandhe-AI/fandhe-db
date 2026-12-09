//! `EXPLAIN (VERBOSE)` の実行本体（Issue #2060・SQL-76 (4)(5) のポインタ）。
//!
//! 呼び出し元は `core.rs` の `ParsedSql::ExplainVerbose` の実行腕（autocommit・明示トランザクション）。
//! 中身（SELECT 系の `EXPLAIN`／`UPDATE`・`DELETE`（結合形・`MERGE` を含む）の `EXPLAIN`）を呼び出し元の読み取り源で
//! 通常どおり計画し、根の段へ `sql::explain_verbose` の追加行（`output:`・`distance_metric:`）を足す。
//! 文は実行せず、行・台帳・採番・索引構築のいずれにも触れない。
//!
//! 結果列の導出は Describe と同じ経路（`USING PLAN` の質問展開・埋め込みの I/O を起こさない束縛のみ）。
//! 権限・テナント境界は中身と同じ（権限ゲートが `ExplainVerbose` を中身として分類する）。追加行は
//! 列名と距離の種別だけで、行数・可視件数・他テナントに依存する値を含まない。

use super::{EngineCore, ParsedSql};
use crate::sql::allowlist::{ExplainTarget, SqlSurfaceError, Statement};
use crate::sql::explain_analyze::executable_statement;
use crate::sql::explain_dml::ExplainDml;
use crate::sql::explain_verbose::{insert_at_root, metric_line, output_line};
use crate::sql::mode::SessionState;
use crate::sql::SqlOutcome;

fn internal() -> SqlSurfaceError {
    SqlSurfaceError::Internal {
        detail: "internal error".to_string(),
    }
}

impl EngineCore {
    /// `ParsedSql::ExplainVerbose` の実行。`run` は中身を呼び出し元の読み取り源で計画する関数。
    pub(super) fn run_explain_verbose(
        &self,
        session: &mut SessionState,
        inner: &ParsedSql,
        writer: Option<&redb::WriteTransaction>,
        run: impl FnOnce(&mut SessionState, &ParsedSql) -> Result<SqlOutcome, SqlSurfaceError>,
    ) -> Result<SqlOutcome, SqlSurfaceError> {
        let plan = match run(session, inner)? {
            SqlOutcome::Explain(plan) => plan,
            _ => return Err(internal()),
        };
        let extra = self.verbose_lines(session, inner, writer)?;
        Ok(SqlOutcome::Explain(insert_at_root(plan, extra)?))
    }

    /// 中身の種別ごとに追加行を作る。
    fn verbose_lines(
        &self,
        session: &SessionState,
        inner: &ParsedSql,
        writer: Option<&redb::WriteTransaction>,
    ) -> Result<Vec<String>, SqlSurfaceError> {
        let mut lines = Vec::new();
        match inner {
            ParsedSql::Statement(Statement::Explain(target)) => {
                // Issue #4044・#4045: 入口（`txn_ddl::post_ddl_explain_verbose_target_allowed`）と同じ述語で受理しない形だけ
                // 多重防御で固定文言の `0A000`（writer 経路で確定済みカタログの古い列を出さない fail-closed）。
                if writer.is_some()
                    && !super::txn_ddl::post_ddl_explain_verbose_target_allowed(target)
                {
                    return Err(SqlSurfaceError::transaction_feature_not_supported(
                        "this statement form is not supported after DDL inside a transaction block yet",
                    ));
                }
                let probe = ParsedSql::Statement(executable_statement(target));
                // 未解決の部分クエリ（`IN (SELECT ...)`／`EXISTS`）を含む WHERE は Describe の束縛が受理しない
                // （`42601`）。計画段は部分クエリを解決して作れているため、この場合だけ `output:` を省く
                // （追加情報の欠落であり、権限・テナント境界には影響しない）。
                //
                // 粗いセッションゲート（`coarse_temp_gate`）は再適用しない。中身の EXPLAIN は呼び出し元の
                // 実行入口で検査・計画済みであり、ここで作った `probe` は振り分け情報（`SessionRouted`）を
                // 持たないため、再適用すると無関係な一時表の存在や `search_path` だけで永続表への
                // `EXPLAIN (VERBOSE)` が `0A000` になる。列の読み取り源は呼び出し元の計画と同じ。
                // `writer` が `Some`（DDL 済みの明示 Tx）なら共有 write txn から導出し、`None` なら確定済み
                // カタログを引く（Describe の writer ゲートが未結線の形を固定文言の `0A000` で拒否する）。
                //
                // Issue #4045: `USING PLAN` 検索は Describe の writer ゲート（他の writer 呼び出し元の形は拒否のまま）を
                // 通さず、共有 write txn のスキーマから `describe_using_plan_columns`（Describe と共有の純粋な束縛）で列を導く。
                // 計画段（`run_explain_plan`）が表・VECTOR 列・質問などを同じ write txn 上で検証済みのため拒否の順序は
                // 素の `EXPLAIN` と同じで、LLM・embedder の I/O は追加せず世代キャッシュも経由しない（V4）。
                let described = match (writer, target) {
                    (Some(w), ExplainTarget::Search(v)) if v.using_plan().is_some() => {
                        super::table_schema_in(w, v.table_name())
                            .and_then(|schema| {
                                Self::describe_using_plan_columns(session, v, &schema)
                            })
                            .map(Some)
                    }
                    _ => self.describe_parsed_in_session_src(
                        session,
                        &probe,
                        &crate::sql::parser::LiteralSkip::NONE,
                        &[],
                        &self.result_limits,
                        None,
                        None,
                        writer,
                    ),
                };
                match described {
                    Ok(Some(columns)) => {
                        let names: Vec<&str> = columns
                            .iter()
                            .map(crate::sql::view_buffered::column_name)
                            .collect();
                        lines.extend(output_line(names)?);
                    }
                    Ok(None) => {}
                    Err(e) if e.wire_code() == "42601" => {}
                    Err(e) => return Err(e),
                }
                // `USING PLAN` の検索の質問埋め込みもコサイン系（`hnsw_cache::cosine_query_metric`）。
                if let ExplainTarget::Search(v) = target {
                    let kind = if v.using_plan().is_some() {
                        crate::sql::lexer::DistanceKind::Cosine
                    } else {
                        v.distance_kind()
                    };
                    lines.push(metric_line(kind));
                }
            }
            ParsedSql::ExplainDml(explain) => {
                // Issue #4043: 結合形・`MERGE` の `output:` 列導出も、writer があれば共有 write txn から行う。
                // 入口（`txn_ddl::post_ddl_explain_dml_allowed`）と同じ述語で受理しない形（部分クエリの元。
                // 受け皿は #3691）だけ多重防御で固定文言の `0A000`。`bind_merge_stmt_in_writer` は部分クエリの元を
                // 受理するため、この防御は必須。ビュー元は下の `MERGE` の腕が束縛後に閉じる。writer 版の束縛は実行器と同じで世代キャッシュを経由しない（V4）。
                if writer.is_some() && !super::txn_ddl::post_ddl_explain_dml_allowed(explain) {
                    return Err(SqlSurfaceError::transaction_feature_not_supported(
                        "this statement form is not supported after DDL inside a transaction block yet",
                    ));
                }
                // 結合形（Issue #3293）の `output:` は Describe と同じ列（束縛済み RETURNING の列メタデータ）。
                let columns: Option<Vec<crate::sql::exec::ColumnMeta>> = match explain {
                    ExplainDml::UpdateFrom(v) => {
                        let plan = match writer {
                            Some(w) => Self::plan_update_from_stmt_in_writer(w, v, session.udfs())?,
                            None => self.plan_update_from_stmt(v, session.udfs())?,
                        };
                        Some(
                            plan.returning
                                .as_ref()
                                .map(crate::sql::dml_from_returning::column_meta)
                                .unwrap_or_default(),
                        )
                    }
                    ExplainDml::DeleteUsing(v) => {
                        let plan = match writer {
                            Some(w) => {
                                Self::plan_delete_using_stmt_in_writer(w, v, session.udfs())?
                            }
                            None => self.plan_delete_using_stmt(v, session.udfs())?,
                        };
                        Some(
                            plan.returning
                                .as_ref()
                                .map(crate::sql::dml_from_returning::column_meta)
                                .unwrap_or_default(),
                        )
                    }
                    // `MERGE`（Issue #3357）の `output:` も Describe と同じ列（束縛済み `RETURNING`）。
                    ExplainDml::Merge(v) => Some(match writer {
                        Some(w) => {
                            let (bound, schemas) =
                                self.bind_merge_stmt_in_writer(session, w, v, &[])?;
                            // 多重防御: ビュー元は束縛が通すため、解析の段とは独立に閉じる（受け皿は #3691）。
                            if schemas.source_view.is_some() {
                                return Err(crate::catalog::view_read_after_ddl_unsupported());
                            }
                            bound
                                .returning()
                                .map(crate::sql::dml_from_returning::column_meta)
                                .unwrap_or_default()
                        }
                        None => {
                            let bound =
                                self.bind_merge_stmt(session, v, session.udfs(), &[], None)?;
                            bound
                                .returning()
                                .map(crate::sql::dml_from_returning::column_meta)
                                .unwrap_or_default()
                        }
                    }),
                    _ => None,
                };
                if let Some(columns) = columns {
                    if !columns.is_empty() {
                        let names: Vec<&str> = columns
                            .iter()
                            .map(crate::sql::view_buffered::column_name)
                            .collect();
                        lines.extend(output_line(names)?);
                    }
                    return Ok(lines);
                }
                let (table, returning) = match explain {
                    ExplainDml::Delete(v) => (v.table_name(), v.returning()),
                    ExplainDml::Update(v) => (v.table_name(), v.returning()),
                    // 上で処理済み（到達しない）。
                    ExplainDml::UpdateFrom(_)
                    | ExplainDml::DeleteUsing(_)
                    | ExplainDml::Merge(_) => return Err(internal()),
                };
                let schema = match writer {
                    Some(w) => {
                        self.dml_table_schema(&crate::tenant::WriteTarget::InTxn(w), table)?
                    }
                    None => self.load_table_schema_for_dml(table)?,
                };
                if let Some(projection) = crate::sql::parser::bind_returning_with_udfs(
                    returning,
                    &schema,
                    session.udfs(),
                )? {
                    let columns = crate::sql::returning::column_meta(&projection, &schema)?;
                    let names: Vec<&str> = columns
                        .iter()
                        .map(crate::sql::view_buffered::column_name)
                        .collect();
                    lines.extend(output_line(names)?);
                }
            }
            _ => return Err(internal()),
        }
        Ok(lines)
    }
}
