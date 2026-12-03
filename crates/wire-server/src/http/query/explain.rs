//! `POST /v1/query`（`op: search`・`explain: true`）を、検索本体を実行せず SQL 表層
//! `EXPLAIN` と同一内容の `QUERY PLAN` 行へ写像する（ポインタ:
//! `docs/spec/04-behavior/nosql-surface.md` NOSQL-10・NOSQL-16、`sql-surface.md` SQL-6・SQL-27）。
//!
//! [`super::gate::handle`] が `explain: true` を通常の `search` 実行より前に [`handle`] へ
//! 委譲するため、構造的に実行経路へ落ちない（fail-open 防止）。SQL テキストは組み立てない。
//!
//! - `vector` 指定（`plan` 欠落）: [`super::search::bind_vector_statement`] の束縛結果を
//!   [`engine::core::EngineCore::explain_bound_search_in_session`] へ渡す。
//! - `plan` 指定: [`super::search::bind_search`] の [`super::search::PlanSearch`] を
//!   [`engine::core::EngineCore::explain_bound_plan_in_session`] へ渡す。
//!
//! どちらも通常実行と同一の binder closure を共有し、`42P01` 等のエラー分類・優先順位は
//! `explain` の有無で変わらない。`vector`・`plan` 同時指定は [`ExplainError::Search`]
//! （`42601`）、両方欠落は [`ExplainError::ExplainRequiresPlan`]（`42601`）で拒否する。
//! `table` の識別子形状と `USING PLAN` 質問文字列の長さは `explain_bound_plan_in_session` の
//! 呼び出し前に検証する。`mode` の形状・語彙はテーブル解決後の binder closure へ委ね、
//! 通常検索と同じ順序（`42P01`・`plan` 欠落が `mode` 不正 `22000` より優先）にする。
//! RLS: `PolicyContext` は [`crate::http::session::middleware::SessionPrincipal::policy_context`] のみから導出し、
//! ヘッダ・JSON からテナントを読む経路を持たない。

use std::time::SystemTime;

use engine::core::EngineCore;
use engine::error_format::{ClassifiedError, ErrorClass};
use engine::sql::allowlist::{validate_using_plan_question, SqlSurfaceError};
use engine::sql::exec::QueryResult;
use engine::sql::explain::ExplainShape;
use engine::sql::parser::validate_search_limit_with;

use super::ident::{self, InvalidIdentifier};
use super::response::{self, ResponseEncodeError};
use super::schema::{SchemaError, Validated};
use super::search::{
    bind_search_with_metric_resolver, bind_vector_statement, BoundSearch, SearchError,
};
use crate::http::response as http_response;
use crate::http::session::middleware::SessionPrincipal;

/// [`execute`]／[`handle`] の失敗を表す。いずれも [`ClassifiedError`] を実装し
/// `wire_code`／`client_message` を経由して HTTP エラー応答へ射影される。
#[derive(Debug)]
pub enum ExplainError {
    /// [`super::search::bind_search`]（[`Self::Search`] を経由するエラー）と
    /// 同一の分類・文言をそのまま透過する（`table`／`mode`／`columns`／
    /// `filter` の識別子形状・型不整合等）。
    Search(SearchError),
    /// `vector`・`plan` のいずれも指定されていない（SQL-6 の「`USING PLAN`
    /// 専用」契約の写像。`42601`）。Issue #948 で `vector` のみの指定は
    /// [`Self::Search`]（`bind_vector_statement` 経由）・
    /// `explain_bound_search_in_session` を通る別経路になったため、本
    /// variant は両方欠落のときにのみ返る（多層防御としては引き続き
    /// `execute` 内の到達しないはずの分岐でも使う）。
    ExplainRequiresPlan,
    /// [`engine::core::EngineCore::explain_bound_plan_in_session`] の実行時
    /// エラー（プランナー未注入・世代競合・辞書必須列不備等）をそのまま透過
    /// する。
    Engine(SqlSurfaceError),
    /// [`super::response::encode_explain`] が `QUERY PLAN` 応答の形状不変
    /// 条件を検出できなかった（到達しないはずの防御的経路）。
    Encode(ResponseEncodeError),
}

impl From<SearchError> for ExplainError {
    fn from(err: SearchError) -> Self {
        ExplainError::Search(err)
    }
}

impl From<SchemaError> for ExplainError {
    fn from(err: SchemaError) -> Self {
        ExplainError::Search(SearchError::from(err))
    }
}

impl From<InvalidIdentifier> for ExplainError {
    fn from(err: InvalidIdentifier) -> Self {
        ExplainError::Search(SearchError::from(err))
    }
}

impl From<SqlSurfaceError> for ExplainError {
    fn from(err: SqlSurfaceError) -> Self {
        ExplainError::Engine(err)
    }
}

impl From<ResponseEncodeError> for ExplainError {
    fn from(err: ResponseEncodeError) -> Self {
        ExplainError::Encode(err)
    }
}

impl ClassifiedError for ExplainError {
    fn error_class(&self) -> ErrorClass {
        match self {
            ExplainError::Search(err) => err.error_class(),
            ExplainError::ExplainRequiresPlan => ErrorClass::UnsupportedSqlSyntax,
            ExplainError::Engine(err) => err.error_class(),
            ExplainError::Encode(err) => err.error_class(),
        }
    }

    fn client_message(&self) -> String {
        match self {
            ExplainError::Search(err) => err.client_message(),
            ExplainError::ExplainRequiresPlan => {
                "search request must specify exactly one of \"vector\" or \"plan\"".to_string()
            }
            ExplainError::Engine(err) => err.client_message(),
            ExplainError::Encode(err) => err.client_message(),
        }
    }
}

/// `validated`（[`super::schema::SEARCH_SCHEMA`] 検証済みの `search` 要求。`explain: true` 判定は
/// 呼び出し元 [`super::gate::handle`] が行う）から `EXPLAIN` 応答を組み立てる。
///
/// 処理順序は fail-closed の契約で、[`super::search::execute`]・SQL `EXPLAIN` 経路
/// （`core.rs::run_explain_plan`）と同一の優先順位に揃える。
/// 1. `table`（識別子形状検査）を読み取る。
/// 2. `vector`・`plan` の同時指定は最優先で拒否する（`42601`。[`SearchError::VectorAndPlanBothPresent`]）。
/// 3. `vector` のみなら `limit` 検証をここでは行わず
///    [`engine::core::EngineCore::explain_bound_search_in_session`] を呼ぶ。`limit` はテーブル解決後に
///    [`super::search::bind_vector_statement`] が検証するため、未知テーブルの `42P01` が `22000` より優先される。
/// 4. `plan` 指定時のみ [`validate_using_plan_question`] で長さ上限を検証する（`54000`。テーブル解決より前）。
/// 5. `limit` の型・範囲を [`validate_search_limit`] で検証する（`22000`。テーブル解決より前）。
/// 6. `mode` は識別子形状検査を含め一切ここでは検証せず、生リテラルのまま渡す。
/// 7. [`engine::core::EngineCore::explain_bound_plan_in_session`] を呼ぶ（`plan` 未指定でも空文字列で呼ぶ）。
///    binder closure がテーブル解決後に `plan` 欠落（`42601`）と `mode` の形状・語彙（`22000`）を判定するため、
///    `42P01`・`plan` 欠落・`mode` 不正の順に優先される。`mode` の再解析は `bind_search` の検証通過後に行われる。
///    `BoundSearch::Vector` への到達は手順 2・3 により構造上ないが、多層防御として
///    [`ExplainError::ExplainRequiresPlan`] で拒否する。
pub fn execute(
    core: &EngineCore,
    principal: &SessionPrincipal,
    validated: &Validated<'_>,
) -> Result<QueryResult, ExplainError> {
    let ctx = principal.policy_context();
    let table = validated.required_str("table")?;
    ident::check_identifier(table)?;

    let vector_present = validated.optional_array("vector")?.is_some();
    let question = validated.optional_str("plan")?;
    let plan_present = question.is_some();

    // 手順 2: 同時指定はテーブル解決より前に確定させる（`search::execute`
    // と同一の優先順位）。
    if vector_present && plan_present {
        return Err(ExplainError::Search(SearchError::VectorAndPlanBothPresent));
    }

    // 手順 3: `vector` のみ指定された要求は Issue #948 の新経路（NoSQL 表層
    // `vector` 指定検索への `EXPLAIN` 拡大）。`limit` の型・範囲検証は
    // ここでは行わない——`search::execute` の `vector` 分岐（`else` 側）が
    // `limit` 検証をテーブル解決前に行わず、`bind_search`（binder closure
    // 内・テーブル解決後）に委ねているのと同じ順序を保つため（未知テーブル
    // ＋ `limit` 範囲外の要求で `42P01` が `22000` より優先される）。通常
    // 実行（`search::execute`）と同一の binder closure
    // （`bind_vector_statement` → `bind_search`）を共有するため、未知
    // テーブル・`limit` 範囲外・型不整合等のエラー分類・優先順位は
    // `explain` の有無で変わらない。
    if vector_present {
        let session = principal.session_state();
        let result = core.explain_bound_search_with_index_metric_in_session(
            ctx,
            &session,
            table,
            |schema, udfs, index_metric| {
                super::gate::reject_allocated_schema(schema)?;
                bind_vector_statement(
                    validated,
                    schema,
                    udfs,
                    &core.result_limits(),
                    index_metric,
                    core.headline_limits(),
                )
            },
        )?;
        return Ok(result);
    }

    // `plan` が指定されている場合のみ長さ上限を検証する。未指定はここでは
    // 拒否しない（手順 7 のコメント参照。未知テーブルの `42P01` を `plan`
    // 欠落の `42601` より優先させるため）。
    if let Some(q) = question {
        validate_using_plan_question(q)?;
    }

    let limit_raw = validated.required_u32("limit")?;
    validate_search_limit_with(limit_raw, &core.result_limits())?;

    // `mode` は識別子形状検査を含め一切ここでは検証しない。先に形状検査すると、
    // 未知テーブル＋ `mode` 形状不正で `42P01` より先に `42601` が確定し、通常検索
    // （`bind_search` はテーブル解決後に検査する）と優先順位が食い違う。生リテラルの
    // まま渡し、テーブル解決・`bind`（`plan` 欠落判定を含む）の後で検証させる。
    let mode_literal = validated.optional_str("mode")?;

    let session = principal.session_state();
    let result = core.explain_bound_plan_in_session(
        ctx,
        &session,
        table,
        question.unwrap_or(""),
        mode_literal,
        |schema, udfs| -> Result<ExplainShape, ExplainError> {
            super::gate::reject_allocated_schema(schema)?;
            // テーブル解決後に初めて `plan` 欠落を判定する（`super::search::execute`
            // が両方欠落の判定を `bind_search` のテーブル解決後へ委ねるのと同じ設計）。
            question.ok_or(ExplainError::ExplainRequiresPlan)?;
            match bind_search_with_metric_resolver(
                validated,
                schema,
                udfs,
                &core.result_limits(),
                &|| Ok(engine::sql::lexer::DistanceKind::Cosine),
            )? {
                BoundSearch::Plan(plan) => {
                    // Issue #945・NOSQL-14: NoSQL 表層の `plan` 検索経路も
                    // `filter` の範囲比較・IN・OR 拡張を受けるため、式述語・
                    // OR 群も EXPLAIN の計画分類（`classify_scalar_plan`）へ渡す
                    // （渡し漏れは OR・式述語が ANN 適用条件判定で無視される
                    // fail-open のバグになる。security.md「不安全な設計」対応）。
                    let filters = plan.filters();
                    Ok(ExplainShape::from_filters(
                        filters.metadata_filters(),
                        filters.expr_filters(),
                        filters.or_filters(),
                    ))
                }
                BoundSearch::Vector(_) => Err(ExplainError::ExplainRequiresPlan),
            }
        },
    )?;
    Ok(result)
}

/// `POST /v1/query`（`op: search`・`explain: true`）を処理し応答バイト列を
/// 返す（[`super::gate`] から呼ばれる。認証・スキーマ検証済みの要求のみ）。
pub fn handle(
    core: &EngineCore,
    principal: &SessionPrincipal,
    validated: &Validated<'_>,
    now_wall: SystemTime,
) -> Vec<u8> {
    match execute(core, principal, validated) {
        Ok(result) => match response::encode_explain(&result) {
            Ok(body) => http_response::encode_ok(&body, now_wall),
            Err(err) => {
                http_response::encode_error(err.error_class(), &err.client_message(), now_wall)
            }
        },
        Err(err) => http_response::encode_error(err.error_class(), &err.client_message(), now_wall),
    }
}
