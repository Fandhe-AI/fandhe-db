//! SQL 表層の束縛層（TASK-75、対象ビヘイビア: SQL-1, SQL-2, SQL-3, SQL-4。
//! ポインタ: `docs/spec/05-tasks.md` TASK-75・`docs/spec/04-behavior/sql-surface.md`）。
//!
//! 責務境界: [`allowlist::validate_statement`](crate::sql::allowlist::validate_statement)
//! が返す [`ValidatedStatement`](crate::sql::allowlist::ValidatedStatement)
//! （構造は許可リストを通過済みだが、列名・リテラル値の意味論的妥当性は未検証）を、
//! `catalog.rs` の [`TableSchema`] と照合して意味論的に検証し、[`exec`](crate::sql::exec)
//! が直接実行できる [`BoundStatement`] へ変換する。ここで検出する違反
//! （未知の列名・列型不一致・ベクトルリテラルの不正形式・非有限値・次元不一致・
//! `LIMIT` 範囲外・hybrid の 2 引数形など「受理構文だが値が不正」）は
//! [`SqlSurfaceError::InvalidInput`]（`22000`）または、アロケーション前のサイズ上限
//! 超過は [`SqlSurfaceError::PayloadTooLarge`]（`54000`）で fail-closed に拒否する。
//!
//! `unwrap`/`expect`/添字アクセス `[]` を使わず `get()`・`checked_*` で untrusted な
//! リテラル文字列を解析する（`.claude/rules/coding-rust.md`「untrusted 入力の扱い」）。

use crate::catalog::{ColumnDef, ColumnDefault, ColumnType, TableSchema};
use crate::declarative_filter::{self, DeclarativeFilter, MetadataFilter};
use crate::sql::allowlist::{
    ConflictTargetSpec, FunctionArg, InsertLiteral, NamedArgValue, OnConflictAction,
    OnConflictClause, OrderByForm, Projection, ScalarOrderKey, UpsertAddOperand, UpsertValue,
    ValidatedDelete, ValidatedInsert, ValidatedPredicateDelete, ValidatedStatement, WherePredicate,
};
use crate::sql::hybrid_tuning::HybridTuning;
use crate::sql::order_value::NullPlacement;
use crate::sql::plan::EvaluationOrder;
use crate::sql::udf_call::Expr;
use crate::sql::using_operation_id::OperationId;

/// ベクトルリテラルの生バイト長上限（SQL-1）。アロケーション（`Vec<f32>` の確保・
/// カンマ分割）に入る前にこの長さで拒否する。
pub(crate) const MAX_VECTOR_LITERAL_BYTES: usize = 64 * 1024;
/// 配列リテラルの生バイト長上限（TABLE-14・TASK-198、Issue #888・D-A5）。
/// 列 1 個分のペイロード上限（`row_codec::MAX_TEXT_FIELD_LEN` と同値の
/// 実装既定値）と揃え、走査（`Vec<String>` の確保・要素切り出し）に入る前に
/// この長さで拒否する。
pub(crate) const MAX_ARRAY_LITERAL_BYTES: usize = 4 * 1024 * 1024;

/// 投影対象の 1 列。`Id` は疑似列（[`crate::storage::Row::id`] 由来。スキーマの列ではないため
/// `column_index` を持たない）。`Column` の `index` は `TableSchema::columns` の列順インデックス
/// （[`crate::row_codec::decode_scalar_columns`] が返す `Vec` の添字と一致する。`VECTOR` 列の位置は
/// 常に `row_codec::Value::Null` が入るため、`exec.rs` はその位置を投影する際 `storage::Row::embedding`
/// を別途参照する）。
///
/// - `Computed`: 宣言的 UDF・組み込み関数呼び出しを結果列位置で束縛した式。`ty` は評価器の静的型で、
///   結果列型 `result_ty`（`None` は型を公告できない VECTOR）から RowDescription の型 OID とセル表現を
///   決める（式投影の整数算術を PostgreSQL と同じ int4／int8 にする。SQL-42）。
/// - `AliasedId`: 疑似列 `id` への `AS` 別名（値は `Id` と同じ行キー、結果列名だけが別名）。実在列への
///   別名は `Column` の `name` に載せる。
/// - `HybridDetail`: ハイブリッド検索の投影で系統別順位・融合スコアを返す引数なし関数（SEARCH-17）。
///   実行器が融合段で退避した対応表から値を引くため、式評価器（`Computed`）では表さない。
#[derive(Debug, Clone, PartialEq)]
pub enum ProjectedColumn {
    Id,
    /// 別名付きの疑似列 `id`（Issue #1540）。結果列メタは `Id` と同じ numeric 公告で
    /// 名前だけ `name`（JOIN 経路の `meta_with_alias` と同じ写像）。
    AliasedId {
        name: String,
    },
    Column {
        index: usize,
        name: String,
    },
    /// 式項目（TASK-79・SQL-9）。`name` は `AS <alias>` の指定値、省略時は関数名。
    Computed {
        name: String,
        expr: crate::sql::udf_call::BoundExpr,
        ty: crate::sql::udf_call::ExprType,
        result_ty: Option<crate::catalog::ColumnType>,
    },
    /// ハイブリッド検索の系統別順位・融合スコア（SEARCH-17・Issue #2137）。`name` は結果列名
    /// （`AS` 別名、省略時は小文字の関数名）。`Ranking::Hybrid` の検索 SELECT だけが持てる。
    HybridDetail {
        name: String,
        kind: crate::sql::hybrid_detail::HybridDetailKind,
    },
}

/// DISTANCE 段のランキング方式。C1/C2/C3（純粋・スカラー条件付き・RLS 適用 Top-k）は
/// `Distance`、C4（ハイブリッド）は `Hybrid` を使う（SQL-1〜4）。
#[derive(Debug, Clone, PartialEq)]
pub enum Ranking {
    Distance {
        query: Vec<f32>,
    },
    Hybrid {
        query: Vec<f32>,
        text_column_index: usize,
        query_text: String,
        /// 名前付き調整引数の束縛結果（SEARCH-13・Issue #2119）。既定（未指定）は
        /// [`HybridTuning::default`]。`rrf_k`・`window`・`weights` は #2120 で実行器に接続済み。
        /// `k1`／`b` は実行器が使うまで実行・EXPLAIN 経路で `0A000` により拒否する（#2121 で撤去）。
        tuning: HybridTuning,
    },
}

/// 束縛済みの SQL 文（[`exec::execute_statement`](crate::sql::exec::execute_statement)
/// が直接実行する入力形）。
///
/// 全フィールドは `pub(crate)` で `#[non_exhaustive]`。クレート外からの直接のフィールド参照・構造体
/// リテラル構築はできない（フィールド追加が外部の構築コードを壊さないため。AGENTS.md「公開 API・
/// エラー契約の互換性（P1）」）。読み取りは [`BoundStatement::table`] 等のアクセサーメソッド、
/// 構築は [`BoundStatement::new`]（`mode` は既定値 [`crate::sql::mode::resolve_mode`]`(None, None)`）と
/// [`BoundStatement::with_mode`] を使う。通常は [`bind_with_session`] の戻り値として取得する。
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct BoundStatement {
    pub(crate) table: String,
    pub(crate) projection: Vec<ProjectedColumn>,
    /// SCALAR 段で適用するメタデータフィルタ（等価・前方一致、TASK-147・EXT-3）。
    /// **TASK-147 で追加した破壊的変更（BREAKING CHANGE）**: 旧 `scalar_filters:
    /// Vec<ScalarEq>`（等価専用）を `declarative_filter::MetadataFilter`
    /// （汎用 API。等価・前方一致の両方を表す）へ置換し、フィールド名も
    /// `metadata_filters` へ改名した。
    pub(crate) metadata_filters: Vec<MetadataFilter>,
    /// `WHERE` 句に `visible()` 呼び出し形が含まれていたか（SQL-3・RLS-7 参照）。
    /// **実行側の RLS 適用はこの値の有無に依存しない**（`exec.rs` は無条件に
    /// `PolicyContext::is_visible` を適用する）。本フィールドは束縛結果の可観測性
    /// （テスト・診断）のためだけに保持する。
    pub(crate) rls_predicate_present: bool,
    /// `WHERE` の式述語（TASK-79・SQL-9）。UDF インライン展開済みで、レジストリを
    /// 参照せず単独で評価できる。既存の `metadata_filters` と同じ SCALAR 段の一部
    /// として扱う（`sql::exec` のモジュールドキュメント参照。既定順では候補構築時の
    /// 行フックで事前適用し、`HINT ORDER` で DISTANCE 先行時は DISTANCE 段の後で
    /// 事後適用する）。
    pub(crate) expr_filters: Vec<crate::sql::udf_call::BoundExpr>,
    /// `expr_filters` をステップ列コンパイルした実行形（Issue #353）。
    /// `expr_filters` と要素数・評価順が 1 対 1 対応する（各インデックス `i`
    /// について `expr_filter_programs[i]` は `expr_filters[i]` のコンパイル
    /// 結果）。`sql::exec` の SCALAR 段行フックはこちらを評価する。
    /// `expr_filters` フィールド自体は EXPLAIN・テスト等の可観測性のため
    /// 残置し、実行経路からは参照しない。
    pub(crate) expr_filter_programs: Vec<crate::sql::expr_program::ExprProgram>,
    /// `WHERE` の `OR` 群（TASK-208・SQL-24、Issue #912）。`AND` で結ぶ
    /// `metadata_filters`／`expr_filters` とは独立に保持し、SCALAR 段は
    /// 「両方が空かどうか」ではなく「3 つとも空かどうか」でゲートする契約に
    /// 変える（`sql::exec` 等のフィルタ空判定を参照）。
    pub(crate) or_filters: Vec<crate::sql::where_tree::BoundOrGroup>,
    pub(crate) ranking: Ranking,
    pub(crate) limit: usize,
    /// `OFFSET` 句の値（Issue #2008・SQL-33 (8)。既定 0）。実行段は `limit + offset` 件を
    /// 取得し、RLS 安全網の後で先頭 `offset` 件を捨てる（[`Self::fetch_count`]）。
    pub(crate) offset: usize,
    /// 取得モードの優先順位解決結果（TASK-161・SQL-12）。クエリ句 `USING MODE`
    /// （[`ValidatedStatement::search_mode`](crate::sql::allowlist::ValidatedStatement)）
    /// とセッション変数（呼び出し元 `core.rs::EngineCore::execute_sql_in_session` が
    /// 渡す [`crate::sql::mode::SessionState`]）から [`crate::sql::mode::resolve_mode`]
    /// が決定する。カーネル選択（`dispatch.rs`）の入力には含めない（`precision` の
    /// 実行契約は TASK-162・SEARCH-9 の管轄。`sql::exec` が本フィールドを見て
    /// 実行可否を判定する）。
    pub(crate) mode: crate::sql::mode::ResolvedMode,
    /// `HINT ORDER(...)` で指定された評価順序（TASK-76・SQL-7）。`allowlist` が
    /// 検証済みの [`EvaluationOrder`] をそのまま素通しする（意味論的な束縛の必要は
    /// ない。実行意味論の解釈は [`crate::sql::plan::ExecutionPlan`] の管轄）。
    pub(crate) evaluation_order: EvaluationOrder,
    /// 距離順 `ORDER BY` が `DESC`（遠い順）か（Issue #2009・SQL-33 (2)）。`true` の文は
    /// `sql::exec` が ANN を使わない厳密全走査で返す。`ranking` が [`Ranking::Distance`] の
    /// ときだけ `true` になりうる（[`check_distance_direction`] が束縛時に保証する）。
    /// NoSQL 表層・`USING PLAN` 経路など直接組み立てる箇所は常に `false`（昇順）。
    pub(crate) distance_descending: bool,
    /// 距離順 `ORDER BY` の距離演算子の種別（Issue #1977・SQL-33 (2)(4)）。`ranking` が
    /// [`Ranking::Distance`] 以外のときは常に `Cosine`（[`check_distance_kind`] が束縛時に保証）。
    /// `Cosine`（`<=>`）と `NegativeInnerProduct`（`<#>`）は `sql::exec` が実行する（Issue #1991）。
    /// `L2`／`L1` は束縛を通るが、実行は `sql::exec` の入口が `0A000` で止める（接続は別 Issue）。
    pub(crate) distance_kind: crate::sql::lexer::DistanceKind,
    /// 距離順 `ORDER BY` の `LIMIT` 省略時の暗黙の結果行数上限（Issue #2242・SQL-34 (2)(3)(4)）。
    /// `Some(cap)` のとき `limit` は `cap + 1`（超過検出用の 1 件余分）で、実行段は ANN を
    /// 使わない厳密全走査で返し、RLS 安全網と `OFFSET` の後に `cap` 件を超えたら `54000` で
    /// 文全体を拒否する。束縛段だけが立てる（`pub(crate)`。公開の setter・`new` は常に `None`）。
    pub(crate) result_cap: Option<usize>,
    /// dense ベクトルの取り出し元（Issue #2016・TABLE-46）。既定は行の embedding スロット
    /// （`VECTOR` 列）で、`HALFVEC` 列への距離演算子形 kNN の Ann 経路
    /// （[`bind_halfvec_ann`]）だけが `HalfVecColumn` を立てる。`sql::exec` が arena 構築へ渡す。
    pub(crate) dense_source: crate::arena::DenseSource,
    /// `Ranking::Hybrid` の検索語を構文として解釈するか（Issue #2116・SEARCH-12 のポインタ）。
    /// 既定は `WebSearch`（SQL の `HYBRID`・NoSQL の `hybrid.text`）。`USING PLAN` が LLM 出力の
    /// `search_terms` を連結した検索語だけが `Literal` を立てる（設計記録
    /// `docs/design/fulltext-query-syntax.md` D9）。`Hybrid` 以外の ranking では意味を持たない。
    pub(crate) hybrid_text_syntax: crate::sql::hybrid_tuning::HybridTextSyntax,
}

/// `LIMIT` 省略（暗黙上限）の距離順 SELECT と取得モードの整合を検査する（Issue #2242）。
/// `precision` の確信度ゲートを全件順位付けに当てた意味が定まらないため、`DESC` と同じく
/// `0A000` で拒否する（fail-closed。Execute と Describe で同じ判定にする）。
fn check_limit_omission(
    limit_implicit: bool,
    mode: Option<SearchMode>,
) -> Result<(), SqlSurfaceError> {
    if limit_implicit && mode == Some(SearchMode::Precision) {
        return Err(SqlSurfaceError::feature_not_supported(
            "omitting LIMIT on distance ORDER BY cannot be combined with precision mode",
        ));
    }
    Ok(())
}

/// 距離種別と順位付け形の整合を検査する（Issue #1977）。`Distance` 以外の `ORDER BY` に
/// 非 Cosine の種別が付く組は公開ビルダーの誤用でしか作れないため `42601` で拒否する
/// （`bind_in_session_with_limits` と Describe 用束縛の両方が呼び、判定を食い違わせない）。
fn check_distance_kind(
    kind: crate::sql::lexer::DistanceKind,
    order_by: &OrderByForm,
) -> Result<(), SqlSurfaceError> {
    if kind != crate::sql::lexer::DistanceKind::Cosine
        && !matches!(order_by, OrderByForm::Distance { .. })
    {
        return Err(SqlSurfaceError::unsupported(
            "distance operator kind requires a distance ORDER BY",
        ));
    }
    Ok(())
}

/// 距離種別と `precision` モードの整合を検査する（Issue #1991・SQL-33）。確信度ゲートは
/// クエリと候補の cosine 類似度で判定するため、`<=>` 以外（内積などで順位付けした結果）と
/// 併用すると順位と確信度の意味がずれる。安全側で `0A000` に倒す（fail-closed。Execute と
/// Describe で同じ判定にする）。`<=>` と `recall`（既定）は影響を受けない。
fn check_precision_distance_kind(
    kind: crate::sql::lexer::DistanceKind,
    mode: Option<SearchMode>,
) -> Result<(), SqlSurfaceError> {
    if kind != crate::sql::lexer::DistanceKind::Cosine && mode == Some(SearchMode::Precision) {
        return Err(SqlSurfaceError::feature_not_supported(
            "non-cosine distance operator cannot be combined with precision mode",
        ));
    }
    Ok(())
}

/// 束縛済み検索文の距離種別と順位付け・モードの整合を検査する（Issue #2243・NOSQL-2・SQL-33）。
/// 公開ビルダー [`BoundStatement::with_distance_kind`] の誤用で、`Distance` 以外の順位付けや
/// `precision` に非 Cosine が素通りしないよう、`EngineCore` の束縛済み検索入口が呼ぶ。
/// 文言と分類は SQL 束縛段の [`check_distance_kind`]・[`check_precision_distance_kind`] と揃える。
pub(crate) fn check_bound_distance_kind(bound: &BoundStatement) -> Result<(), SqlSurfaceError> {
    let kind = bound.distance_kind();
    if kind != crate::sql::lexer::DistanceKind::Cosine
        && !matches!(bound.ranking(), Ranking::Distance { .. })
    {
        return Err(SqlSurfaceError::unsupported(
            "distance operator kind requires a distance ORDER BY",
        ));
    }
    check_precision_distance_kind(bound.distance_kind(), Some(bound.mode().mode()))
}

/// `ORDER BY` がハイブリッド関数形（`HYBRID`／`HYBRID_RRF`）か。投影の `hybrid_score()` 等を
/// 受理してよい文かの束縛段の入口判定（SEARCH-17・Issue #2137）。
fn order_by_is_hybrid(order_by: &OrderByForm) -> bool {
    matches!(order_by, OrderByForm::FunctionCall { .. })
}

/// 投影の `HybridDetail`（SEARCH-17・Issue #2137）がハイブリッド順位付けの文にだけあることを
/// 検査する。構文段（`parse_select_shape`）が保証するが、`ValidatedStatement::new` を直接使う
/// 呼び出し元も迂回できないよう束縛段でも守る（多層防御。違反は `42601`）。
pub(crate) fn check_hybrid_detail(
    projection: &[ProjectedColumn],
    ranking: &Ranking,
) -> Result<(), SqlSurfaceError> {
    let has_detail = projection
        .iter()
        .any(|c| matches!(c, ProjectedColumn::HybridDetail { .. }));
    if has_detail && !matches!(ranking, Ranking::Hybrid { .. }) {
        return Err(crate::sql::hybrid_detail::misuse_error());
    }
    Ok(())
}

/// 投影の距離列（SQL-33 (7)・Issue #2007）と距離 `ORDER BY` の整合を検査する。
/// 構文段（`parse_select_shape`）が列・種別の一致を保証するが、`ValidatedStatement::new` を直接
/// 使う呼び出し元も迂回できないよう束縛段でも守る（多層防御）。距離列があるのに順位付けが
/// 距離でない・種別が違う組は `42601`。`compare_query(列の添字)` が真（実リテラル）でクエリベクトルが
/// ビット単位で一致しない組は `0A000`（未対応の形。ベクトル値はエラーに含めない）。
fn check_projected_distance(
    projection: &[ProjectedColumn],
    ranking: &Ranking,
    kind: crate::sql::lexer::DistanceKind,
    compare_query: &dyn Fn(usize) -> bool,
) -> Result<(), SqlSurfaceError> {
    for (index, col) in projection.iter().enumerate() {
        let ProjectedColumn::Computed {
            expr:
                crate::sql::udf_call::BoundExpr::VectorDistance {
                    kind: item_kind,
                    query: item_query,
                },
            ..
        } = col
        else {
            continue;
        };
        let Ranking::Distance { query } = ranking else {
            return Err(SqlSurfaceError::unsupported(
                "a projected distance requires a distance ORDER BY",
            ));
        };
        if *item_kind != kind {
            return Err(SqlSurfaceError::unsupported(
                "a projected distance must use the same operator as the distance ORDER BY",
            ));
        }
        let same = item_query.len() == query.len()
            && item_query
                .iter()
                .zip(query.iter())
                .all(|(a, b)| a.to_bits() == b.to_bits());
        if compare_query(index) && !same {
            return Err(SqlSurfaceError::feature_not_supported(
                "a projected distance must use the same query vector as the distance ORDER BY",
            ));
        }
    }
    Ok(())
}

/// 距離方向（`DESC`）と順位付け形・実効モードの整合を検査する（Issue #2009・SQL-33 (2)）。
/// `Distance` 以外の `ORDER BY` に方向が付く組は公開ビルダーの誤用でしか作れないため
/// `42601` で拒否する。`precision` モードの確信度ゲートは最近傍側のマージンを前提とし、
/// 遠い順では意味が定まらないため `DESC` との併用は `0A000` で拒否する（fail-closed）。
fn check_distance_direction(
    descending: bool,
    order_by: &OrderByForm,
    mode: Option<SearchMode>,
) -> Result<(), SqlSurfaceError> {
    if !descending {
        return Ok(());
    }
    if !matches!(order_by, OrderByForm::Distance { .. }) {
        return Err(SqlSurfaceError::unsupported(
            "DESC is only supported on distance ORDER BY",
        ));
    }
    if mode == Some(SearchMode::Precision) {
        return Err(SqlSurfaceError::feature_not_supported(
            "DESC on distance ORDER BY cannot be combined with precision mode",
        ));
    }
    Ok(())
}

impl BoundStatement {
    /// クレート外から構築するための constructor（TASK-161 で `mode` フィールドを
    /// 追加する以前の既存フィールド相当の引数を取る）。`mode` は
    /// `resolve_mode(None, None)`（クエリ句・セッション変数いずれも未指定時の既定値、
    /// `recall`・[`crate::sql::mode::ModeSource::Default`]）で構築され、必要なら
    /// [`Self::with_mode`] を続けて呼ぶ。フィールドが `pub(crate)` のため、
    /// クレート外から `BoundStatement` を得るにはこの constructor か
    /// [`bind_with_session`] の戻り値を経由するしかない。
    pub fn new(
        table: String,
        projection: Vec<ProjectedColumn>,
        metadata_filters: Vec<MetadataFilter>,
        rls_predicate_present: bool,
        ranking: Ranking,
        limit: usize,
        evaluation_order: EvaluationOrder,
    ) -> Self {
        Self {
            table,
            projection,
            metadata_filters,
            rls_predicate_present,
            expr_filters: Vec::new(),
            expr_filter_programs: Vec::new(),
            or_filters: Vec::new(),
            ranking,
            limit,
            offset: 0,
            mode: crate::sql::mode::resolve_mode(None, None),
            evaluation_order,
            distance_descending: false,
            distance_kind: crate::sql::lexer::DistanceKind::Cosine,
            result_cap: None,
            dense_source: crate::arena::DenseSource::EmbeddingSlot,
            hybrid_text_syntax: crate::sql::hybrid_tuning::HybridTextSyntax::default(),
        }
    }

    /// `LIMIT` 省略時の暗黙の結果行数上限（Issue #2242）。`Some` のとき `limit` は `cap + 1`。
    pub(crate) fn result_cap(&self) -> Option<usize> {
        self.result_cap
    }

    /// 距離演算子の種別を設定する公開ビルダー（Issue #1977・#2243）。wire-server の NoSQL 表層
    /// `search` op の `metric`（NOSQL-2・SQL-33 (7)）が `BoundStatement` を直接構築する際に使う。
    /// 非 Cosine と順位付け・モードの整合は `EngineCore` の束縛済み検索入口
    /// （`check_bound_search`）が [`check_bound_distance_kind`] で再検査する（fail-closed）。
    #[must_use]
    pub fn with_distance_kind(mut self, kind: crate::sql::lexer::DistanceKind) -> Self {
        self.distance_kind = kind;
        self
    }

    /// 距離順 `ORDER BY` の距離演算子の種別（Issue #1977・SQL-33 (2)(4)）。
    pub fn distance_kind(&self) -> crate::sql::lexer::DistanceKind {
        self.distance_kind
    }

    /// 距離順 `ORDER BY` の方向（`true` で `DESC`）を設定した crate 内ビルダー（Issue #2009）。
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_distance_descending(mut self, descending: bool) -> Self {
        self.distance_descending = descending;
        self
    }

    /// 距離順 `ORDER BY` が `DESC`（遠い順）か（Issue #2009・SQL-33 (2)）。
    pub fn distance_descending(&self) -> bool {
        self.distance_descending
    }

    /// `OFFSET`（Issue #2008・SQL-33 (8)）を設定したコピーを返すビルダー的メソッド。
    /// 範囲・`LIMIT` との合計の検証は呼び出し元の責務（SQL 表層は
    /// [`validate_search_limit_offset_with`]。実行段が `core::check_bound_limit` でも再検査する）。
    #[must_use]
    pub fn with_offset(mut self, offset: usize) -> Self {
        self.offset = offset;
        self
    }

    /// `mode`（TASK-161・SQL-12）を設定したコピーを返すビルダー的メソッド。
    /// [`Self::new`] と組み合わせて `mode` を含む値を外部から構築する。
    #[must_use]
    pub fn with_mode(mut self, mode: crate::sql::mode::ResolvedMode) -> Self {
        self.mode = mode;
        self
    }

    /// `WHERE` の式述語・`OR` 群を設定したコピーを返すビルダー的メソッド
    /// （Issue #945・NOSQL-14。NoSQL 表層 `filter` の範囲比較・`IN`・`OR` 拡張が、
    /// `sql::declarative_predicate::bind_declarative_predicates` の束縛結果
    /// （`BoundWhereFilters::into_parts`）をそのまま渡す入口）。`expr_filters` は
    /// [`Self::new`] が既定で持つ空の値を置き換え、ステップ列コンパイル
    /// （[`compile_expr_filter_programs`]）を内部でやり直す（`expr_filters` と
    /// `expr_filter_programs` の 1 対 1 対応契約を保つ）。
    #[must_use]
    pub fn with_where_filters(
        mut self,
        expr_filters: Vec<crate::sql::udf_call::BoundExpr>,
        or_filters: Vec<crate::sql::where_tree::BoundOrGroup>,
    ) -> Self {
        self.expr_filter_programs = compile_expr_filter_programs(&expr_filters);
        self.expr_filters = expr_filters;
        self.or_filters = or_filters;
        self
    }

    /// 束縛対象のテーブル名。
    pub fn table(&self) -> &str {
        &self.table
    }

    /// 投影対象の列一覧（`Row::id` 疑似列を含みうる）。
    pub fn projection(&self) -> &[ProjectedColumn] {
        &self.projection
    }

    /// SCALAR 段で適用するメタデータフィルタ一覧（等価・前方一致、TASK-147・EXT-3）。
    pub fn metadata_filters(&self) -> &[MetadataFilter] {
        &self.metadata_filters
    }

    /// `WHERE` 句に `visible()` 呼び出し形が含まれていたか（SQL-3・RLS-7 参照）。
    /// **実行側の RLS 適用はこの値の有無に依存しない**（可観測性のためだけの値）。
    pub fn rls_predicate_present(&self) -> bool {
        self.rls_predicate_present
    }

    /// `WHERE` の式述語（TASK-79・SQL-9）。UDF インライン展開済み。
    pub fn expr_filters(&self) -> &[crate::sql::udf_call::BoundExpr] {
        &self.expr_filters
    }

    /// `WHERE` の `OR` 群（TASK-208・SQL-24、Issue #912）。
    pub fn or_filters(&self) -> &[crate::sql::where_tree::BoundOrGroup] {
        &self.or_filters
    }

    /// `metadata_filters`・`expr_filters`・`or_filters` のいずれかが非空か
    /// （TASK-208・Issue #912）。`sql::exec` 等が「WHERE にフィルタ条件が
    /// 1 つも無い」ことを判定する既存の `metadata_filters.is_empty() &&
    /// expr_filters.is_empty()` ゲートは、この判定へ置き換える契約とする
    /// （置き換え漏れは OR 条件が黙って無視される fail-open のバグになる。
    /// security.md「不安全な設計」対応）。
    pub fn has_where_filters(&self) -> bool {
        !self.metadata_filters.is_empty()
            || !self.expr_filters.is_empty()
            || !self.or_filters.is_empty()
    }

    /// DISTANCE 段のランキング方式。
    pub fn ranking(&self) -> &Ranking {
        &self.ranking
    }

    /// `LIMIT` 句の値。
    pub fn limit(&self) -> usize {
        self.limit
    }

    /// `OFFSET` 句の値（Issue #2008。既定 0）。
    pub fn offset(&self) -> usize {
        self.offset
    }

    /// 検索で取得する件数 `limit + offset`（Issue #2008・SQL-33 (8)・SQL-73 (3)）。
    /// 束縛段が合計を結果行数上限以下に検証済みのため飽和は起きないが、防御として
    /// `saturating_add` を使う。
    pub(crate) fn fetch_count(&self) -> usize {
        self.limit.saturating_add(self.offset)
    }

    /// 取得モードの優先順位解決結果（TASK-161・SQL-12）。
    pub fn mode(&self) -> crate::sql::mode::ResolvedMode {
        self.mode
    }

    /// `HINT ORDER(...)` で指定された評価順序（TASK-76・SQL-7）。
    pub fn evaluation_order(&self) -> EvaluationOrder {
        self.evaluation_order
    }
}

/// 束縛済みの INSERT 文（SQL-10、TASK-80。
/// [`exec::execute_insert`](crate::sql::exec::execute_insert) が直接実行する入力形）。
/// テナント・可視性はここでは決定しない（`exec::execute_insert` がサーバー側で
/// `PolicyContext` から導出・固定する。`.claude/rules/security.md` P0
/// 「クライアント指定のテナントを信用しない」）。
#[derive(Debug, Clone, PartialEq)]
pub struct BoundInsert {
    pub table: String,
    /// 行キー（疑似列 `id`。列リストへの指定必須）。
    pub id: u64,
    /// `schema.columns` の列順に対応する値列（`catalog::insert_typed_row`/
    /// `tenant::insert_typed_row` の `values` 契約と同一。`id` 疑似列は含まない）。
    pub values: Vec<crate::row_codec::Value>,
    /// TASK-92（RECOVER-1）: `ValidatedInsert.operation_id` をそのまま素通しする。
    /// `LedgerMode::Ledgered`（`--require-operation-id`）では `sql::allowlist::validate_insert` が既に
    /// `None` を `23502` で拒否済みのため常に `Some`。`CompareOnlyWithoutLedger`
    /// でのみ `None` になり得る。
    pub operation_id: Option<OperationId>,
    /// 省略列へ `DEFAULT`（定数・時刻値関数とも。SQL-37・TABLE-16・TABLE-39・Issue #1587・#1629）
    /// を適用した列の `schema.columns` 上の位置（[`VolatileColumn::Default`]）と、`VALUES` 内の
    /// 単独時刻関数の列（[`VolatileColumn::Values`]）。`values` には評価済みの値が入るが、
    /// 内容照合ハッシュは DEFAULT 適用列を材料から除外し、送られた文に書かれた列だけで計算する
    /// （DEFAULT の変更・追加・削除を挟んだ再送を一致させるため。設計は `docs/design/not-null-default.md`）。
    /// 名前は Issue #1587 当時の経緯を引き継いでいる。
    ///
    /// Issue #2188: `VALUES` の要素に書かれた単独の時刻関数（`now()` 等）の列も同じ一覧に
    /// 含め（[`VolatileColumn::Values`]）、ハッシュは種別バイト `1` の構文形を使う。
    pub volatile_default_columns: Vec<VolatileColumn>,
    /// 疑似列 `id` を列リストで省略したか（TABLE-24・Issue #1699）。移行済み表
    /// （`RowIdentity::MigratedId`）の単一行 INSERT だけが真にでき、書き込み段（`tenant`）が
    /// 同じ write txn 内で所有 SEQUENCE（`<table>_id_seq`）から `id` を払い出す。このとき
    /// [`Self::id`] は使われない仮値 `0` で、内容照合ハッシュの材料にも含めない
    /// （`id = 0` を明示した文と別ドメインに分ける。`recovery::content_hash::for_typed_insert_identity`）。
    /// 明示 `id` の文は常に偽で、挙動・台帳ハッシュとも従来どおり。
    pub id_omitted: bool,
}

/// 疑似列 `id` を省略した行の扱い（`bind_insert_row` の呼び出し元ごとの方針。Issue #1699）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdOmission {
    /// 省略不可（`22000`）。NoSQL 表層が使う公開 `bind_insert` の従来契約。
    Required,
    /// 移行済み表の INSERT で省略を受理する（SQL 表層の `bind_insert_form` の単一行・複数行形と、
    /// NoSQL 表層の [`bind_insert_identity`]。複数行は Issue #1700）。
    Identity,
    /// 移行済み表で省略すると `0A000`（UPSERT。衝突時の欠番と `DO UPDATE` の意味が未設計のため、
    /// 仮値 `0` が行 id になる fail-open を作らず固定文言で拒否する。設計記録 D9）。
    Unsupported,
}

/// 内容照合ハッシュが評価値をそのまま使わない列（DEFAULT 適用列は除外、`VALUES` 内の時刻関数列は
/// 構文形。SQL-37・Issue #1587・#1629・#2188）。`tenant` の INSERT 系書き込みと `sql::exec` が共有する。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VolatileColumn {
    /// 省略列へ `DEFAULT`（定数・時刻とも）を適用した列（`schema.columns` 上の位置）。
    /// 内容照合ハッシュの材料から除外する（Issue #1629。旧ハッシュ種別 `2` は退役・再利用禁止）。
    Default(usize),
    /// `VALUES` の要素が単独の時刻関数だった列（位置と構文形。ハッシュ種別 `1`）。
    Values(usize, crate::catalog::TimeDefault),
    /// 省略された非 nullable 列で DEFAULT も無いもの（`schema.columns` 上の位置）。束縛時には
    /// `23502` にせず、`Null` の仮値を置いたうえでハッシュ材料から除外して `tenant` の書き込みまで
    /// 運ぶ。`tenant` は台帳照合（再送判定）を終えた後に `23502` で拒否する（Issue #1629:
    /// NOT NULL 列の DROP DEFAULT を挟んだ同一文の再送を `23505` にするため）。
    /// 行形 INSERT（単一行・複数行 VALUES）の束縛だけが生成し、他の束縛経路は即時 `23502` のまま。
    MissingNotNull(usize),
    /// COPY の明示 NULL（`\N`）を受けた非 nullable 列（`schema.columns` 上の位置。Issue #3281）。
    /// NOT NULL 検査を [`VolatileColumn::MissingNotNull`] と同じく台帳照合・BEFORE ROW トリガの後へ
    /// 遅らせる点は同じだが、明示 NULL は要求値の一部なので内容照合ハッシュの材料から**除外しない**
    /// （省略列との区別を保ち、同一 operation_id で省略形の再送を `22023` にするため）。
    /// COPY の束縛だけが生成する。DEFAULT 付き列にも付く（明示 NULL は DEFAULT を適用しない）。
    DeferredNull(usize),
    /// `VALUES` の要素が単独の `nextval('<名前>')`／`currval('<名前>')` だった列（位置・関数・名前。
    /// TABLE-24・Issue #1690）。`values` の該当位置は `Null` の仮値で、`tenant` の INSERT 系書き込みが
    /// 台帳照合の後（再送では採番しないため）に書き込み txn 内で採番・解決して差し込む。
    /// 内容照合ハッシュは構文形（`HashColumnInput::ValuesSequence`）を使う。
    Sequence(usize, crate::sql::allowlist::SequenceFunc, String),
    /// 省略列へ `DEFAULT nextval('<名前>')`（[`crate::catalog::ColumnDefault::Sequence`]）を適用する
    /// 列（位置。TABLE-24・Issue #1690）。名前は書き込み txn 内で再取得したスキーマの DEFAULT から
    /// 読む。仮値・採番の扱いは [`VolatileColumn::Sequence`] と同じで、ハッシュ材料からは
    /// [`VolatileColumn::Default`] と同様に除外する（Issue #1629 D1）。
    DefaultSequence(usize),
    /// `VALUES` の要素が裸の `current_user` 等だった列（位置と種別。SQL-39 のポインタ）。`values` には
    /// 解決した値が入り、内容照合ハッシュは構文形（種別 `1`）を使う（解決した名前は材料にしない）。
    SessionIdentity(usize, crate::sql::udf_call::ValueFunctionKind),
}

impl VolatileColumn {
    /// `schema.columns` 上の位置。
    pub fn index(&self) -> usize {
        match self {
            VolatileColumn::Default(i)
            | VolatileColumn::Values(i, _)
            | VolatileColumn::MissingNotNull(i)
            | VolatileColumn::DeferredNull(i)
            | VolatileColumn::Sequence(i, _, _)
            | VolatileColumn::DefaultSequence(i)
            | VolatileColumn::SessionIdentity(i, _) => *i,
        }
    }
}

/// `InsertLiteral::CurrentTime`（`VALUES` 要素の単独時刻関数。Issue #2188）を受理しない
/// 束縛経路（UPDATE のリテラル・UPSERT の `DO UPDATE`・ファイル形 INSERT・COPY・NoSQL）の
/// 共通拒否（fail-closed。パーサーはこれらの経路へ `CurrentTime` を渡さないため、
/// 到達は内部の構築ミスのみ）。
pub(crate) fn reject_current_time_literal(name: &str) -> SqlSurfaceError {
    SqlSurfaceError::invalid_input(format!(
        "column {name:?} does not accept a time function in this position"
    ))
}

/// `InsertLiteral::SequenceCall`（`VALUES` 要素の単独 `nextval`／`currval`。TABLE-24・Issue #1690）を
/// 受理しない束縛経路（UPDATE のリテラル・UPSERT・ファイル形 INSERT・COPY・NoSQL・数値／整数列の
/// 共通束縛ヘルパー）の共通拒否（`0A000`。fail-closed。採番は `bind_insert_row` が運ぶ印を
/// `tenant` の INSERT 書き込みが処理する経路に限る）。値・SEQUENCE 名を含めない固定文言。
pub(crate) fn reject_sequence_call_literal() -> SqlSurfaceError {
    SqlSurfaceError::FeatureNotSupported {
        detail: "nextval and currval are not supported in this context".to_string(),
    }
}

/// `InsertLiteral::Default`（`VALUES` 要素の単独 `DEFAULT` キーワード。SQL-50・Issue #1730）を
/// 受理しない束縛経路（UPDATE のリテラル・UPSERT の `DO UPDATE`・ファイル形 INSERT・COPY・NoSQL・
/// 数値／整数列の共通束縛ヘルパー）の共通拒否（`0A000`。fail-closed。パーサーは `bind_insert_row` が
/// 処理する `INSERT ... VALUES` 以外へ `Default` を渡さないため、到達は内部の構築ミスのみ）。
/// 黙って NULL や既定値へ丸めない。固定文言で値・列名を含めない。
pub(crate) fn reject_default_keyword_literal() -> SqlSurfaceError {
    SqlSurfaceError::FeatureNotSupported {
        detail: "the DEFAULT keyword is not supported in this context".to_string(),
    }
}

/// 定数式が TIMESTAMPTZ に評価された値（UTC マイクロ秒）を、代入先の列型へ束縛する
/// （`bind_insert_row` から呼ぶ）。TIMESTAMPTZ 列は範囲を再検証して
/// そのまま、TIMESTAMP・DATE 列はセッション TZ の局所値へ変換する（PG の代入キャスト・
/// `set_expr::convert_for_assignment` と同じ意味）。それ以外の列型は `42804`。
fn bind_tstz_literal(
    name: &str,
    ty: &ColumnType,
    micros: i64,
) -> Result<crate::row_codec::Value, SqlSurfaceError> {
    use crate::row_codec::Value;
    let overflow = || {
        SqlSurfaceError::datetime_field_overflow(format!(
            "column {name:?}: timestamptz out of range"
        ))
    };
    match ty {
        ColumnType::TimestampTz => {
            if crate::datetime::validate_timestamptz_micros(micros) {
                Ok(Value::TimestampTz(micros))
            } else {
                Err(overflow())
            }
        }
        ColumnType::Timestamp => crate::datetime::with_current_session_time_zone(|tz| {
            tz.timestamptz_to_timestamp(micros)
        })
        .map(Value::Timestamp)
        .ok_or_else(overflow),
        ColumnType::Date => {
            crate::datetime::with_current_session_time_zone(|tz| tz.timestamptz_to_date(micros))
                .map(Value::Date)
                .ok_or_else(overflow)
        }
        _ => Err(SqlSurfaceError::datatype_mismatch(format!(
            "column {name:?} cannot be assigned a TIMESTAMPTZ value"
        ))),
    }
}

/// 束縛済みの単一行・`id` 指定形 `DELETE` 文（SQL-18・TASK-191。#867 が
/// `EngineCore::delete_row`〔既存の RLS 可視集合判定・`operation_id` ガード
/// 込みの Rust API〕へ渡す入力形）。`BoundInsert` と異なり `values`／列型情報
/// を持たない（`DELETE` は `id` 以外の列を参照しないため）。
#[derive(Debug, Clone, PartialEq)]
pub struct BoundDelete {
    pub table: String,
    pub id: u64,
    /// TASK-92（RECOVER-1）: `ValidatedDelete.operation_id` をそのまま
    /// 素通しする。`LedgerMode::Ledgered`（`--require-operation-id`）では
    /// `sql::allowlist::validate_delete` が既に `None` を `23502` で
    /// 拒否済みのため常に `Some`。`CompareOnlyWithoutLedger` でのみ
    /// `None` になり得る。
    pub operation_id: Option<OperationId>,
}

use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::mode::{self, SearchMode};

/// `NUMERIC(precision, scale)` 列向けリテラル（[`InsertLiteral::Number`]・
/// [`InsertLiteral::String`] の両方を受理。TABLE-13〔検討中〕・TASK-197、
/// Issue #885・D5）を [`crate::row_codec::Value::Numeric`] へ束縛する。
/// `crate::numeric::parse_for_column` の [`crate::numeric::NumericError`] を
/// `wire_code` へ写像する（`Malformed` → `22P02`・`OutOfRange` →
/// `22003`）。`InsertLiteral::Bool` は型不一致として `22000` で拒否する。
/// INSERT（`bind_insert_row`）・UPDATE（`bind_set_assignments`）・UPSERT
/// （`bind_upsert_assignments`）・COPY（`sql::copy::bind_copy_record`。Issue
/// #939 のマージで追加された `Numeric` 列への対応漏れの修正）の各箇所が
/// 共有する（第 2 のパーサーを作らない）。
pub(crate) fn bind_numeric_literal(
    literal: &InsertLiteral,
    name: &str,
    precision: u8,
    scale: u8,
) -> Result<crate::row_codec::Value, SqlSurfaceError> {
    let text = match literal {
        InsertLiteral::Number(s) | InsertLiteral::String(s) => s.as_str(),
        InsertLiteral::Bool(_) => {
            return Err(SqlSurfaceError::invalid_input(format!(
                "column {name:?} expects a NUMERIC literal, got a boolean literal"
            )))
        }
        // `InsertLiteral::Vector` は `ColumnType::Numeric` 列へは呼び出し元の `match (&column.ty, lit)`
        // 側で構造的に到達しない（catch-all が全 variant を本関数へ委譲するため、ここで拒否する）。
        InsertLiteral::Vector(_) => {
            return Err(SqlSurfaceError::invalid_input(format!(
                "column {name:?} expects a NUMERIC literal, got a vector literal"
            )))
        }
        InsertLiteral::CurrentTime(_) | InsertLiteral::TimestampTz(_) => {
            return Err(reject_current_time_literal(name))
        }
        InsertLiteral::SequenceCall { .. } => return Err(reject_sequence_call_literal()),
        InsertLiteral::Default => return Err(reject_default_keyword_literal()),
        InsertLiteral::SessionIdentity(_) => {
            return Err(crate::sql::allowlist::session_value_not_here())
        }
        // 呼び出し元（`bind_insert`／`bind_set_assignments`／
        // `bind_upsert_assignments`）はいずれも `InsertLiteral::Null` を
        // 本関数へ渡すより前に nullable 判定込みで独自に処理するため実際には
        // 到達しないが、`InsertLiteral` は 5 variant の列挙であり本 match の
        // 網羅性のためだけに存在する（到達した場合も fail-closed に保つ）。
        InsertLiteral::Null => {
            return Err(SqlSurfaceError::invalid_input(format!(
                "column {name:?} does not accept an explicit NULL literal here"
            )))
        }
    };
    match crate::numeric::parse_for_column(text, precision, scale) {
        Ok(d) => Ok(crate::row_codec::Value::Numeric(d)),
        Err(crate::numeric::NumericError::Malformed(detail)) => Err(
            SqlSurfaceError::invalid_text_representation(format!("column {name:?}: {detail}")),
        ),
        Err(crate::numeric::NumericError::OutOfRange) => {
            Err(SqlSurfaceError::numeric_out_of_range(format!(
                "column {name:?} numeric value out of range for NUMERIC({precision},{scale})"
            )))
        }
    }
}

/// `[f1,f2,...]` 形式のベクトルリテラルを解析する（SQL-1）。
///
/// 検証順序: (1) 生バイト長が [`MAX_VECTOR_LITERAL_BYTES`] を超えないこと
/// （超過は [`SqlSurfaceError::PayloadTooLarge`]。カンマ分割・`Vec<f32>` 確保より前に
/// 行う）。(2) `[`〜`]` で囲まれていること。(3) 各要素が `f32` としてパース可能かつ
/// 有限であること。(4) 要素数が `expected_dim` と一致すること。(2)〜(4) の違反は
/// [`SqlSurfaceError::InvalidInput`]。
pub fn parse_vector_literal(literal: &str, expected_dim: u32) -> Result<Vec<f32>, SqlSurfaceError> {
    let values = parse_vector_literal_any_dim(literal)?;
    let dim = u32::try_from(values.len()).map_err(|_| {
        SqlSurfaceError::payload_too_large(format!(
            "vector literal element count {} exceeds representable range",
            values.len()
        ))
    })?;
    if dim != expected_dim {
        return Err(SqlSurfaceError::invalid_input(format!(
            "vector literal dimension mismatch: expected {expected_dim}, got {dim}"
        )));
    }
    Ok(values)
}

/// [`parse_vector_literal`] の次元照合を除いた共通部（長さ上限・形式・有限性の検証）。
///
/// 距離関数の引数リテラル（SQL-72 (1)・Issue #2011。相手の次元が式の評価時まで定まらない）が
/// 次元を指定せずに使う。呼び出し側が次元を照合する。
pub(crate) fn parse_vector_literal_any_dim(literal: &str) -> Result<Vec<f32>, SqlSurfaceError> {
    if literal.len() > MAX_VECTOR_LITERAL_BYTES {
        return Err(SqlSurfaceError::payload_too_large(format!(
            "vector literal length {} exceeds limit {MAX_VECTOR_LITERAL_BYTES}",
            literal.len()
        )));
    }
    parse_vector_literal_body(literal)
}

/// [`parse_vector_literal_any_dim`] の長さ上限を除いた形式・有限性の検証本体。
fn parse_vector_literal_body(literal: &str) -> Result<Vec<f32>, SqlSurfaceError> {
    let trimmed = literal.trim();
    let inner = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .ok_or_else(|| {
            SqlSurfaceError::invalid_input("vector literal must be of the form [f1,f2,...]")
        })?;

    let mut values: Vec<f32> = Vec::new();
    if !inner.trim().is_empty() {
        for part in inner.split(',') {
            let part = part.trim();
            // `crate::json::parse_f32_text` と同一の実装を経由する（NoSQL 表層
            // `engine::json::JsonNumber::as_f32` が JSON 数値リテラルを `f32` へ
            // 変換する際の丸めと単一実装を共有し、表層横断で同一リテラル・
            // 同一 `operation_id` を再送した際の `content_hash` 一致を保証する）。
            let v: f32 = crate::json::parse_f32_text(part).map_err(|_| {
                SqlSurfaceError::invalid_input(format!(
                    "vector literal element is not a number: {part:?}"
                ))
            })?;
            if !v.is_finite() {
                return Err(SqlSurfaceError::invalid_input(
                    "vector literal element must be finite (NaN/Inf are not allowed)",
                ));
            }
            values.push(v);
        }
    }

    Ok(values)
}

/// [`InsertLiteral::Vector`]（NoSQL 表層が JSON 配列から直接構築する、要素
/// ごとに [`engine::json::JsonNumber::as_f32`] で有限値と確認済みの `f32` 列）を
/// [`crate::row_codec::Value::Vector`]
/// へ束縛する。[`parse_vector_literal`] のテキスト長上限（64 KiB。SQL
/// リテラルの構文上の制約であり、JSON 配列から届く既に解析済みの数値列には
/// 適用対象が無い）を経由せずに構築するが、次元一致・各要素の有限性は
/// engine 側で改めて検証する（wire-server の検証結果を無条件に信頼せず、
/// engine を唯一の検証点に保つための多層防御。`security.md`「アクセス制御の
/// 不備」観点）。
fn bind_vector_literal_values(
    values: &[f32],
    expected_dim: u32,
    name: &str,
) -> Result<crate::row_codec::Value, SqlSurfaceError> {
    let dim = u32::try_from(values.len()).map_err(|_| {
        SqlSurfaceError::payload_too_large(format!(
            "column {name:?}: vector element count {} exceeds representable range",
            values.len()
        ))
    })?;
    if dim != expected_dim {
        return Err(SqlSurfaceError::invalid_input(format!(
            "column {name:?}: vector dimension mismatch: expected {expected_dim}, got {dim}"
        )));
    }
    for v in values {
        if !v.is_finite() {
            return Err(SqlSurfaceError::invalid_input(format!(
                "column {name:?}: vector element must be finite (NaN/Inf are not allowed)"
            )));
        }
    }
    Ok(crate::row_codec::Value::Vector(values.to_vec()))
}

/// `HALFVEC(N)` 列（TABLE-46・Issue #2014）向けの束縛。入力は VECTOR と同じ検証
/// （次元一致・有限性。違反は `22000`）を通した `f32` 列を IEEE 754 binary16 へ丸めて保存する
/// （丸めは最近接偶数。pgvector と同じく 文字列 → f32 → f16 の順）。有限の入力が f16 の範囲外で
/// ±Inf に飽和する場合は `22003`（65504 超〜65520 未満は 65504 へ丸まり受理される）。
/// INSERT／UPDATE SET／UPSERT／NoSQL insert が共有する単一情報源。エラー文言に入力値は含めない。
pub(crate) fn bind_halfvec_values(
    values: &[f32],
    expected_dim: u32,
    name: &str,
) -> Result<crate::row_codec::Value, SqlSurfaceError> {
    // 次元・有限性の検証は VECTOR の束縛と共有する（検証点を 1 つに保つ）。
    let validated = bind_vector_literal_values(values, expected_dim, name)?;
    let crate::row_codec::Value::Vector(floats) = validated else {
        return Err(SqlSurfaceError::Internal {
            detail: "vector binder returned a non-vector value".to_string(),
        });
    };
    let mut bits: Vec<u16> = Vec::new();
    bits.try_reserve_exact(floats.len()).map_err(|_| {
        SqlSurfaceError::payload_too_large("halfvec payload exceeds available memory")
    })?;
    for v in &floats {
        let b = crate::f16::f32_to_f16_bits(*v);
        if !crate::f16::f16_bits_to_f32(b).is_finite() {
            return Err(SqlSurfaceError::numeric_out_of_range(format!(
                "column {name:?}: value out of range for type halfvec"
            )));
        }
        bits.push(b);
    }
    Ok(crate::row_codec::Value::HalfVec(bits))
}

/// `INT8VEC(N)` 列（TABLE-49・Issue #2018）向けのテキスト入力 `[i1,i2,...]` の解析。
/// `parse_vector_literal` は形式不正を `22000` にするため流用せず、要素単位で SQLSTATE を
/// 分ける: 長さ上限超過は `54000`、`[`…`]` 欠落・整数でない表記（`1.5`・`1e2`・空要素・`abc`・
/// `0x10`）は `22P02`、数字列として正しいが i8（−128〜127）の範囲外（桁数過大を含む）は
/// `22003`、要素数と宣言次元の不一致は `22000`。`-0` は 0。エラー文言に入力値は含めない。
/// INSERT／UPDATE SET／UPSERT／`$n` テキスト束縛が共有する単一情報源。
pub(crate) fn parse_int8vec_literal(
    literal: &str,
    expected_dim: u32,
) -> Result<Vec<i8>, SqlSurfaceError> {
    if literal.len() > MAX_VECTOR_LITERAL_BYTES {
        return Err(SqlSurfaceError::payload_too_large(format!(
            "int8vec literal length {} exceeds limit {MAX_VECTOR_LITERAL_BYTES}",
            literal.len()
        )));
    }
    let inner = literal
        .trim()
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .ok_or_else(|| {
            SqlSurfaceError::invalid_text_representation(
                "int8vec literal must be of the form [i1,i2,...]",
            )
        })?;
    let mut values: Vec<i8> = Vec::new();
    if !inner.trim().is_empty() {
        for part in inner.split(',') {
            let part = part.trim();
            let digits = part
                .strip_prefix('-')
                .or_else(|| part.strip_prefix('+'))
                .unwrap_or(part);
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return Err(SqlSurfaceError::invalid_text_representation(
                    "int8vec literal element is not an integer",
                ));
            }
            // 数字列としては正しいので、parse 失敗は i8 の範囲外（桁数過大を含む）。
            let v: i8 = part.parse().map_err(|_| {
                SqlSurfaceError::numeric_out_of_range(
                    "int8vec literal element is out of range for type int8vec",
                )
            })?;
            values.push(v);
        }
    }
    let dim = u32::try_from(values.len()).map_err(|_| {
        SqlSurfaceError::payload_too_large("int8vec literal element count exceeds limit")
    })?;
    if dim != expected_dim {
        return Err(SqlSurfaceError::invalid_input(format!(
            "int8vec literal dimension mismatch: expected {expected_dim}, got {dim}"
        )));
    }
    Ok(values)
}

/// `SPARSEVEC(N)` 列（TABLE-47・Issue #2025）向けのテキスト入力 `{idx:val,...}/N` の解析。
/// 検証本体は [`crate::sparse_vector::SparseVector::parse_text`] に一本化し、ここでは
/// SQLSTATE への写像（形式不正 `22P02`・値不正 `22000`・上限超過 `54000`）だけを行う。
/// INSERT／UPDATE SET／UPSERT／`$n` テキスト束縛が共有する単一情報源。書き込み経路の非ゼロ数上限は
/// ここで文の束縛スコープ（[`crate::sparsevec_limits::SparseVecLimitsScope`]。起動時 CLI
/// `--max-sparsevec-nnz` の値を `core.rs` が張る。Issue #2027）から読む。スコープが無い経路は
/// ハード上限（＝既定値）。エラー文言に入力値は含めない。
pub(crate) fn parse_sparsevec_literal(
    literal: &str,
    expected_dim: u32,
) -> Result<crate::sparse_vector::SparseVector, SqlSurfaceError> {
    use crate::sparse_vector::SparseVectorErrorKind as Kind;
    crate::sparse_vector::SparseVector::parse_text(
        literal,
        expected_dim,
        crate::sparsevec_limits::current_sparsevec_limits().max_nnz(),
    )
    .map_err(|e| match e.kind {
        Kind::InvalidText => SqlSurfaceError::invalid_text_representation(e.detail),
        Kind::InvalidValue => SqlSurfaceError::invalid_input(e.detail),
        Kind::TooLarge => SqlSurfaceError::payload_too_large(e.detail),
    })
}

/// `INT8VEC(N)` 列（TABLE-49・Issue #2018）向けの束縛。NoSQL 表層が JSON 整数配列から作る
/// [`InsertLiteral::Vector`] の `f32` 列を受け、次元一致（`22000`）・各要素が有限かつ整数
/// （違反は `22P02`）・i8 範囲内（違反は `22003`）を engine 側で改めて検証する（wire-server
/// の検証結果を無条件に信頼しない多層防御）。エラー文言に入力値は含めない。
pub(crate) fn bind_int8vec_values(
    values: &[f32],
    expected_dim: u32,
    name: &str,
) -> Result<crate::row_codec::Value, SqlSurfaceError> {
    let dim = u32::try_from(values.len()).map_err(|_| {
        SqlSurfaceError::payload_too_large(format!(
            "column {name:?}: int8vec element count {} exceeds representable range",
            values.len()
        ))
    })?;
    if dim != expected_dim {
        return Err(SqlSurfaceError::invalid_input(format!(
            "column {name:?}: int8vec dimension mismatch: expected {expected_dim}, got {dim}"
        )));
    }
    let mut out: Vec<i8> = Vec::new();
    out.try_reserve_exact(values.len()).map_err(|_| {
        SqlSurfaceError::payload_too_large("int8vec payload exceeds available memory")
    })?;
    for v in values {
        if !v.is_finite() || v.fract() != 0.0 {
            return Err(SqlSurfaceError::invalid_text_representation(format!(
                "column {name:?}: int8vec element must be an integer"
            )));
        }
        if !(-128.0..=127.0).contains(v) {
            return Err(SqlSurfaceError::numeric_out_of_range(format!(
                "column {name:?}: value out of range for type int8vec"
            )));
        }
        // 範囲・整数性を検証済みのため、この変換で値は変わらない。
        out.push(*v as i8);
    }
    Ok(crate::row_codec::Value::Int8Vec(out))
}

/// `SMALLINT`／`INTEGER`／`BIGINT` 列（Issue #881・#1558・TABLE-13・TASK-196）向けの数値リテラル
/// 束縛。`literal` は `InsertLiteral::Number`（`allowlist::expect_literal` が
/// 単項マイナスを正規化済み）のみを受理し、`InsertLiteral::String` は
/// `22P02`（PG 互換の暗黙変換は行わない設計判断。分類のみ PostgreSQL の入力関数に
/// 揃える。Issue #1187）で拒否する。範囲外
/// （`i32::MIN..=i32::MAX`／`i64::MIN..=i64::MAX`）は `22003`
/// （[`SqlSurfaceError::numeric_out_of_range`]）、小数点・16 進数等の非整数形式は
/// `22P02` で拒否する（NoSQL の小数と同じ分類。NOSQL-17）。エラーメッセージには
/// 列名のみを含め、リテラル本文は含めない（長大な数字列の反射防止）。
pub(crate) fn bind_integer_literal(
    name: &str,
    ty: ColumnType,
    literal: &InsertLiteral,
) -> Result<crate::row_codec::Value, SqlSurfaceError> {
    let raw = match literal {
        InsertLiteral::Number(s) => s,
        InsertLiteral::String(_) => {
            // 文字列リテラルは型の入力文法に合わない形式不正として `22P02`。
            // 本文は反射させない。
            return Err(SqlSurfaceError::invalid_text_representation(format!(
                "invalid input syntax for integer column {name:?}"
            )));
        }
        InsertLiteral::CurrentTime(_) | InsertLiteral::TimestampTz(_) => {
            return Err(reject_current_time_literal(name))
        }
        InsertLiteral::SequenceCall { .. } => return Err(reject_sequence_call_literal()),
        InsertLiteral::Default => return Err(reject_default_keyword_literal()),
        InsertLiteral::SessionIdentity(_) => {
            return Err(crate::sql::allowlist::session_value_not_here())
        }
        InsertLiteral::Bool(_) | InsertLiteral::Null | InsertLiteral::Vector(_) => {
            return Err(SqlSurfaceError::invalid_input(format!(
                "column {name:?} expects an integer literal, got a non-integer literal"
            )))
        }
    };
    match ty {
        // `SMALLINT` は値表現を INTEGER と共有する（`Value::Integer`。Issue #1558）。
        // `i16` で解析することで範囲外（`-32768..=32767` の外）を束縛段で `22003` にする。
        ColumnType::SmallInt => match raw.parse::<i16>() {
            Ok(v) => Ok(crate::row_codec::Value::Integer(i32::from(v))),
            Err(e) => match e.kind() {
                std::num::IntErrorKind::PosOverflow | std::num::IntErrorKind::NegOverflow => {
                    Err(SqlSurfaceError::numeric_out_of_range(format!(
                        "value out of range for SMALLINT column {name:?}"
                    )))
                }
                _ => Err(SqlSurfaceError::invalid_text_representation(format!(
                    "invalid input syntax for integer column {name:?}"
                ))),
            },
        },
        ColumnType::Integer => match raw.parse::<i32>() {
            Ok(v) => Ok(crate::row_codec::Value::Integer(v)),
            Err(e) => match e.kind() {
                std::num::IntErrorKind::PosOverflow | std::num::IntErrorKind::NegOverflow => {
                    Err(SqlSurfaceError::numeric_out_of_range(format!(
                        "value out of range for INTEGER column {name:?}"
                    )))
                }
                _ => Err(SqlSurfaceError::invalid_text_representation(format!(
                    "invalid input syntax for integer column {name:?}"
                ))),
            },
        },
        ColumnType::BigInt => match raw.parse::<i64>() {
            Ok(v) => Ok(crate::row_codec::Value::BigInt(v)),
            Err(e) => match e.kind() {
                std::num::IntErrorKind::PosOverflow | std::num::IntErrorKind::NegOverflow => {
                    Err(SqlSurfaceError::numeric_out_of_range(format!(
                        "value out of range for BIGINT column {name:?}"
                    )))
                }
                _ => Err(SqlSurfaceError::invalid_text_representation(format!(
                    "invalid input syntax for integer column {name:?}"
                ))),
            },
        },
        ColumnType::Text
        | ColumnType::Varchar(_)
        | ColumnType::Bpchar(_)
        | ColumnType::Vector(_)
        | ColumnType::Real
        | ColumnType::Double
        | ColumnType::Boolean
        | ColumnType::Date
        | ColumnType::Timestamp
        | ColumnType::Time
        | ColumnType::TimestampTz
        | ColumnType::Interval
        | ColumnType::Bit(_)
        | ColumnType::Oid
        | ColumnType::Reg(_)
        | ColumnType::HalfVec(_)
        | ColumnType::Int8Vec(_)
        | ColumnType::SparseVec(_)
        | ColumnType::Array(_)
        | ColumnType::Bytea
        | ColumnType::Json
        | ColumnType::Jsonb
        | ColumnType::Enum(_)
        | ColumnType::Numeric { .. }
        | ColumnType::Uuid => Err(SqlSurfaceError::Internal {
            detail: "bind_integer_literal called for a non-integer column".to_string(),
        }),
    }
}

/// `REAL`／`DOUBLE PRECISION` 列（TABLE-13・TASK-196）のリテラル束縛を 1 箇所へ
/// 集約するヘルパー（F7・Issue #882 計画）。`raw`（`InsertLiteral::Number` の
/// 生テキスト。負号は `expect_literal` が既に前置済み）を
/// [`crate::scalar_float`] の閉じた文法で解析し、`Malformed` は `22P02`
/// （`InvalidTextRepresentation`。Issue #1187）、`OutOfRange`（非有限化・非ゼロ
/// アンダーフロー）は `22003`（`NumericOutOfRange`）へ写像する。
pub(crate) fn bind_real_literal(raw: &str) -> Result<f32, SqlSurfaceError> {
    crate::scalar_float::parse_real(raw).map_err(|e| match e {
        crate::scalar_float::ParseFloatError::Malformed => {
            SqlSurfaceError::invalid_text_representation(format!(
                "invalid input syntax for type real: {raw:?}"
            ))
        }
        crate::scalar_float::ParseFloatError::OutOfRange => {
            SqlSurfaceError::numeric_out_of_range(format!("REAL literal out of range: {raw:?}"))
        }
    })
}

/// `COPY FROM` の `REAL` フィールド束縛（Issue #1173）。[`bind_real_literal`] と
/// 同じエラー写像（`Malformed` は `22P02`）だが、`COPY TO` の出力（`scalar_float::format_real` の指数表記
/// `1e+06` 形式を含む）を再投入できるよう [`crate::scalar_float::parse_real_text`]
/// を使う（WIRE-17 の往復契約）。
pub(crate) fn bind_real_copy_field(raw: &str) -> Result<f32, SqlSurfaceError> {
    crate::scalar_float::parse_real_text(raw).map_err(|e| match e {
        crate::scalar_float::ParseFloatError::Malformed => {
            SqlSurfaceError::invalid_text_representation(format!(
                "invalid input syntax for type real: {raw:?}"
            ))
        }
        crate::scalar_float::ParseFloatError::OutOfRange => {
            SqlSurfaceError::numeric_out_of_range(format!("REAL literal out of range: {raw:?}"))
        }
    })
}

/// [`bind_real_literal`] の `DOUBLE PRECISION` 版。
pub(crate) fn bind_double_literal(raw: &str) -> Result<f64, SqlSurfaceError> {
    crate::scalar_float::parse_double(raw).map_err(|e| match e {
        crate::scalar_float::ParseFloatError::Malformed => {
            SqlSurfaceError::invalid_text_representation(format!(
                "invalid input syntax for type double precision: {raw:?}"
            ))
        }
        crate::scalar_float::ParseFloatError::OutOfRange => SqlSurfaceError::numeric_out_of_range(
            format!("DOUBLE PRECISION literal out of range: {raw:?}"),
        ),
    })
}

/// `DATE`／`TIMESTAMP` 列（TABLE-13・TASK-197、Issue #884）向けの文字列リテラル
/// 束縛。INSERT／UPDATE SET／UPSERT の 3 経路（[`bind_insert_row`]・
/// [`bind_set_assignments`]・[`bind_upsert_assignments`]）が共有する単一情報源。
/// 書式違反（[`crate::datetime::DateTimeLiteralError::Format`]）は
/// [`SqlSurfaceError::InvalidDatetimeFormat`]（`22007`。Issue #1187）へ、範囲外・暦上不正
/// （[`crate::datetime::DateTimeLiteralError::Overflow`]）は
/// [`SqlSurfaceError::DatetimeFieldOverflow`]（`22008`）へ写像する（D-1。
/// `docs/design/datetime-column.md` 参照）。
pub(crate) fn bind_datetime_literal(
    column_name: &str,
    ty: ColumnType,
    literal: &str,
) -> Result<crate::row_codec::Value, SqlSurfaceError> {
    match ty {
        ColumnType::Date => match crate::datetime::parse_date(literal) {
            Ok(days) => Ok(crate::row_codec::Value::Date(days)),
            Err(crate::datetime::DateTimeLiteralError::Format(detail)) => {
                Err(SqlSurfaceError::invalid_datetime_format(format!(
                    "column {column_name:?}: {detail}"
                )))
            }
            Err(crate::datetime::DateTimeLiteralError::Overflow(detail)) => {
                Err(SqlSurfaceError::datetime_field_overflow(format!(
                    "column {column_name:?}: {detail}"
                )))
            }
        },
        ColumnType::Timestamp => match crate::datetime::parse_timestamp(literal) {
            Ok(micros) => Ok(crate::row_codec::Value::Timestamp(micros)),
            Err(crate::datetime::DateTimeLiteralError::Format(detail)) => {
                Err(SqlSurfaceError::invalid_datetime_format(format!(
                    "column {column_name:?}: {detail}"
                )))
            }
            Err(crate::datetime::DateTimeLiteralError::Overflow(detail)) => {
                Err(SqlSurfaceError::datetime_field_overflow(format!(
                    "column {column_name:?}: {detail}"
                )))
            }
        },
        // TIME 列（TABLE-32・Issue #1569）。書式違反は `22007`、範囲外は `22008` へ
        // DATE／TIMESTAMP と同じ写像で返す。
        ColumnType::Time => match crate::datetime::parse_time(literal) {
            Ok(micros) => Ok(crate::row_codec::Value::Time(micros)),
            Err(crate::datetime::DateTimeLiteralError::Format(detail)) => {
                Err(SqlSurfaceError::invalid_datetime_format(format!(
                    "column {column_name:?}: {detail}"
                )))
            }
            Err(crate::datetime::DateTimeLiteralError::Overflow(detail)) => {
                Err(SqlSurfaceError::datetime_field_overflow(format!(
                    "column {column_name:?}: {detail}"
                )))
            }
        },
        // TIMESTAMPTZ 列（TABLE-33・Issue #1574）。UTC のマイクロ秒へ正規化して束縛する。
        // TZ の無い入力はセッション TimeZone で解釈する（#1575。engine の各セッション入口が
        // `SessionTimeZoneScope` で張った値を `current_session_time_zone` が返し、スコープの無い
        // NoSQL（HTTP）経路は UTC）。書式違反 `22007`・範囲外 `22008`・未知の TZ 名 `22023`
        // （detail は静的文字列で入力を反射しない）。
        ColumnType::TimestampTz => {
            use crate::datetime::{DateTimeLiteralError, TimestampTzLiteralError};
            let session_tz = crate::datetime::current_session_time_zone();
            match crate::datetime::parse_timestamptz(literal, &session_tz) {
                Ok(micros) => Ok(crate::row_codec::Value::TimestampTz(micros)),
                Err(TimestampTzLiteralError::Literal(DateTimeLiteralError::Format(detail))) => {
                    Err(SqlSurfaceError::invalid_datetime_format(format!(
                        "column {column_name:?}: {detail}"
                    )))
                }
                Err(TimestampTzLiteralError::Literal(DateTimeLiteralError::Overflow(detail))) => {
                    Err(SqlSurfaceError::datetime_field_overflow(format!(
                        "column {column_name:?}: {detail}"
                    )))
                }
                Err(TimestampTzLiteralError::UnknownTimeZone) => {
                    Err(SqlSurfaceError::InvalidParameterValue {
                        detail: "time zone not recognized",
                    })
                }
            }
        }
        // INTERVAL 列（TABLE-34・Issue #1579）。書式違反 `22007`・フィールド値の範囲外 `22015`・
        // 合成後の範囲外 `22008`・`infinity` は未対応のため `0A000`（detail は静的文字列）。
        ColumnType::Interval => {
            use crate::datetime::IntervalLiteralError;
            match crate::datetime::parse_interval(literal) {
                Ok(v) => Ok(crate::row_codec::Value::Interval(v)),
                Err(e @ IntervalLiteralError::Format(_)) => {
                    Err(SqlSurfaceError::invalid_datetime_format(format!(
                        "column {column_name:?}: {e}"
                    )))
                }
                Err(e @ IntervalLiteralError::FieldOverflow) => {
                    Err(SqlSurfaceError::interval_field_overflow(format!(
                        "column {column_name:?}: {e}"
                    )))
                }
                Err(e @ IntervalLiteralError::OutOfRange) => {
                    Err(SqlSurfaceError::datetime_field_overflow(format!(
                        "column {column_name:?}: {e}"
                    )))
                }
                Err(IntervalLiteralError::Infinity) => Err(SqlSurfaceError::FeatureNotSupported {
                    detail: "infinite interval values are not supported yet".to_string(),
                }),
            }
        }
        ColumnType::Text
        | ColumnType::Varchar(_)
        | ColumnType::Bpchar(_)
        | ColumnType::Real
        | ColumnType::Double
        | ColumnType::Vector(_)
        | ColumnType::SmallInt
        | ColumnType::Integer
        | ColumnType::BigInt
        | ColumnType::Boolean
        | ColumnType::Bit(_)
        | ColumnType::Oid
        | ColumnType::Reg(_)
        | ColumnType::HalfVec(_)
        | ColumnType::Int8Vec(_)
        | ColumnType::SparseVec(_)
        | ColumnType::Array(_)
        | ColumnType::Bytea
        | ColumnType::Json
        | ColumnType::Jsonb
        | ColumnType::Numeric { .. }
        | ColumnType::Enum(_)
        | ColumnType::Uuid => {
            // 呼び出し元（3 経路の `match (column.ty, literal)`）は Date/Timestamp/Time
            // の腕でのみこの関数を呼ぶ契約のため到達しない（fail-closed の保険腕）。
            Err(SqlSurfaceError::invalid_input(format!(
                "column {column_name:?} is not a DATE/TIMESTAMP/TIME column"
            )))
        }
    }
}

/// `{v1,v2,...}` 形式の配列リテラルを解析する（TABLE-14・TASK-198、Issue #888・
/// D-A5）。字句解析器（`Token`）は変更せず、`VECTOR` と同じく文字列リテラル
/// `'{...}'` を束縛時に解釈する専用パーサー。
///
/// 検証順序: (1) 生バイト長が [`MAX_ARRAY_LITERAL_BYTES`] を超えないこと（超過は
/// [`SqlSurfaceError::PayloadTooLarge`]。走査より前に行う）。(2) `{`〜`}` で
/// 囲まれていること。(3) 1 パスの状態機械で要素を切り出し、要素数が
/// `array_ty.max_len()` を超えた時点で打ち切る（超過は `PayloadTooLarge`）。
/// (4) 要素型ごとに変換する（`BOOLEAN` は `t|f|true|false` を大小無視で受理）。
/// (2)〜(4) の形式違反（入れ子の `{`、閉じていない引用、末尾カンマ、`BOOLEAN` の
/// 不正語）はすべて [`SqlSurfaceError::InvalidTextRepresentation`]（`22P02`。
/// Issue #1187）。NULL 要素（引用なしの `NULL`。大小無視）は `None` として受理する
/// （Issue #1193。D-A6 の置き換え）。引用つきの `"NULL"` は TEXT 要素の文字列
/// `NULL` として扱い（TEXT 以外の要素型では通常の要素として型変換に回す）。
pub fn parse_array_literal(
    literal: &str,
    array_ty: impl std::borrow::Borrow<crate::catalog::ArrayType>,
) -> Result<crate::row_codec::ArrayValue, SqlSurfaceError> {
    parse_array_literal_with(literal, array_ty, false)
}

/// `CAST(<文字列> AS <型>[])` 用の配列リテラル解析（Issue #1592。`sql::cast_value` が呼ぶ）。
/// 構文・上限は [`parse_array_literal`] と同一で、BYTEA 要素だけを INSERT の束縛
/// （[`bind_bytea_literal`]）ではなく CAST の入力関数（`bytea::parse_cast_text`。byteain 相当）で
/// 読み、スカラー CAST と同じ受理範囲・SQLSTATE にする。INSERT 側の挙動は変えない。
pub(crate) fn parse_array_literal_for_cast(
    literal: &str,
    array_ty: &crate::catalog::ArrayType,
) -> Result<crate::row_codec::ArrayValue, SqlSurfaceError> {
    parse_array_literal_with(literal, array_ty, true)
}

/// [`parse_array_literal`]／[`parse_array_literal_for_cast`] の共通本体。`cast_input` が真なら
/// BYTEA 要素を CAST の入力関数で変換する。
fn parse_array_literal_with(
    literal: &str,
    array_ty: impl std::borrow::Borrow<crate::catalog::ArrayType>,
    cast_input: bool,
) -> Result<crate::row_codec::ArrayValue, SqlSurfaceError> {
    // `ArrayType` は `ENUM` 要素の語彙（`Arc`）を持ち `Copy` ではないため、値渡し・
    // 参照渡しのどちらの呼び出し元も受けられるよう `Borrow` で受ける（Issue #1357）。
    let array_ty: &crate::catalog::ArrayType = array_ty.borrow();
    if literal.len() > MAX_ARRAY_LITERAL_BYTES {
        return Err(SqlSurfaceError::payload_too_large(format!(
            "array literal length {} exceeds limit {MAX_ARRAY_LITERAL_BYTES}",
            literal.len()
        )));
    }

    // `[]` 添字ではなく `Peekable<Chars>` を使う（coding-rust.md「untrusted
    // 入力の扱い」: 受信データ経路では添字アクセスを禁止）。`Vec<char>` への
    // 事前 collect（リテラル長の最大 4 倍のスクラッチ確保）も避け、リテラルを
    // 1 パスで走査する。入れ子 `{}`（Issue #1605・TABLE-35 (2)）は深さ上限つきの
    // 再帰下降で読む（深さは `MAX_ARRAY_DIMS` 以下なのでスタックは有界）。
    let mut chars = literal.trim().chars().peekable();
    if chars.next() != Some('{') {
        return Err(SqlSurfaceError::invalid_text_representation(
            "array literal must be of the form {v1,v2,...}",
        ));
    }
    let mut state = ArrayLiteralScan {
        elements: Vec::new(),
        dims: Vec::new(),
        leaf_depth: None,
        max_len: array_ty.max_len(),
    };
    scan_array_literal_level(&mut chars, 0, &mut state)?;
    if chars.next().is_some() {
        return Err(SqlSurfaceError::invalid_text_representation(
            "array literal has trailing characters after the closing brace",
        ));
    }
    let ArrayLiteralScan {
        elements,
        dims,
        leaf_depth,
        ..
    } = state;
    // 要素のある最深の階層までが次元（空配列 `{}` は 0 要素の 1 次元値）。
    let ndims = leaf_depth.map_or(1, |d| d + 1);
    let dims: Vec<u32> = dims
        .into_iter()
        .take(ndims)
        .map(|d| d.unwrap_or(0))
        .collect();
    let flat = convert_array_elements(array_ty, elements, cast_input)?;
    crate::row_codec::ArrayValue::with_dims(flat, dims).map_err(|_| {
        SqlSurfaceError::invalid_text_representation("array literal has inconsistent dimensions")
    })
}

/// 配列リテラル走査（[`scan_array_literal_level`]）の蓄積状態。
struct ArrayLiteralScan {
    /// 行優先に平坦化した要素（`None` は NULL 要素）。
    elements: Vec<Option<String>>,
    /// 階層（外側が 0）ごとに最初に完了した部分配列の長さ。以降の兄弟は一致を要する。
    dims: Vec<Option<u32>>,
    /// 要素を持つ階層（全要素で一致を要する）。
    leaf_depth: Option<usize>,
    /// 総要素数の上限（列の `max_len`）。確保（`push`）の前に検査する。
    max_len: u32,
}

/// 開き括弧 `{` を消費済みの 1 階層を、対応する閉じ括弧まで読む。`depth` は外側からの深さ。
///
/// 矩形でない形（兄弟で長さが違う・部分配列と要素の混在・要素の階層が揃わない・部分配列の
/// 位置の NULL・空の部分配列）は `22P02`、次元数が `MAX_ARRAY_DIMS` を超える入れ子と総要素数
/// 超過は `54000`（fail-closed。エラー文言に要素値を含めない）。
fn scan_array_literal_level(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    depth: usize,
    state: &mut ArrayLiteralScan,
) -> Result<(), SqlSurfaceError> {
    let malformed = |msg: &str| SqlSurfaceError::invalid_text_representation(msg.to_string());
    let skip_ws = |chars: &mut std::iter::Peekable<std::str::Chars<'_>>| {
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
    };
    skip_ws(chars);
    let mut count: u32 = 0;
    if chars.peek() == Some(&'}') {
        chars.next();
        // 空の部分配列 `{{}}` は PostgreSQL との一致が未確認のため拒否する（fail-closed）。
        if depth > 0 {
            return Err(malformed("array literal has an empty sub-array"));
        }
    } else {
        // `Some(true)` は部分配列、`Some(false)` は要素を並べる階層。
        let mut holds_sub_arrays: Option<bool> = None;
        loop {
            skip_ws(chars);
            match chars.peek().copied() {
                None => return Err(malformed("array literal is missing a closing brace")),
                Some('{') => {
                    if holds_sub_arrays == Some(false) {
                        return Err(malformed("array literal mixes elements and sub-arrays"));
                    }
                    holds_sub_arrays = Some(true);
                    if depth + 1 >= usize::from(crate::catalog::MAX_ARRAY_DIMS) {
                        return Err(SqlSurfaceError::payload_too_large(format!(
                            "array literal exceeds {} dimensions",
                            crate::catalog::MAX_ARRAY_DIMS
                        )));
                    }
                    chars.next();
                    scan_array_literal_level(chars, depth + 1, state)?;
                }
                Some(_) => {
                    if holds_sub_arrays == Some(true) {
                        return Err(malformed("array literal mixes elements and sub-arrays"));
                    }
                    holds_sub_arrays = Some(false);
                    if state.leaf_depth.is_some_and(|d| d != depth) {
                        return Err(malformed("array literal has inconsistent dimensions"));
                    }
                    state.leaf_depth = Some(depth);
                    let element = scan_array_literal_element(chars)?;
                    // 要素数上限は確保（`push`）の**前**に検査する（無制限な `Vec`
                    // 成長を避ける。D-A5）。
                    if state.elements.len() as u64 >= u64::from(state.max_len) {
                        return Err(SqlSurfaceError::payload_too_large(format!(
                            "array literal element count exceeds limit {}",
                            state.max_len
                        )));
                    }
                    state.elements.push(element);
                }
            }
            count = count
                .checked_add(1)
                .ok_or_else(|| malformed("array literal has too many elements"))?;
            skip_ws(chars);
            match chars.next() {
                Some(',') => {}
                Some('}') => break,
                None => return Err(malformed("array literal is missing a closing brace")),
                Some(_) => {
                    return Err(malformed(
                        "array literal element is not properly delimited by a comma",
                    ))
                }
            }
        }
    }
    // 階層ごとの長さを、最初に完了した部分配列と揃える（矩形検査）。
    if state.dims.len() <= depth {
        state.dims.resize(depth + 1, None);
    }
    match state.dims.get_mut(depth) {
        Some(slot @ None) => *slot = Some(count),
        Some(Some(first)) if *first == count => {}
        _ => return Err(malformed("array literal has inconsistent dimensions")),
    }
    Ok(())
}

/// 配列リテラルの要素 1 個（引用あり／なし）を読む。引用なしの要素は次の `,` か `}` の直前まで
/// を前後の空白を除いて取る（`{` を含むものと空要素は拒否）。引用なしの `NULL`（大小無視）は
/// NULL 要素（Issue #1193）。
fn scan_array_literal_element(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
) -> Result<Option<String>, SqlSurfaceError> {
    if chars.peek() == Some(&'"') {
        // 引用要素: バックスラッシュエスケープ（`\"`・`\\`）を解釈し、
        // 閉じていない引用は拒否する。
        chars.next();
        let mut s = String::new();
        let mut closed = false;
        while let Some(c) = chars.next() {
            if c == '\\' {
                let escaped = chars.next().ok_or_else(|| {
                    SqlSurfaceError::invalid_text_representation(
                        "array literal has an unterminated escape sequence",
                    )
                })?;
                s.push(escaped);
            } else if c == '"' {
                closed = true;
                break;
            } else {
                s.push(c);
            }
        }
        if !closed {
            return Err(SqlSurfaceError::invalid_text_representation(
                "array literal has an unterminated quoted element",
            ));
        }
        return Ok(Some(s));
    }
    let mut raw = String::new();
    while let Some(&c) = chars.peek() {
        if c == ',' || c == '}' {
            break;
        }
        if c == '{' {
            return Err(SqlSurfaceError::invalid_text_representation(
                "array literal has an opening brace inside an element",
            ));
        }
        raw.push(c);
        chars.next();
    }
    let trimmed_raw = raw.trim();
    if trimmed_raw.is_empty() {
        return Err(SqlSurfaceError::invalid_text_representation(
            "array literal has an empty unquoted element (use \"\" for an empty string)",
        ));
    }
    if trimmed_raw.eq_ignore_ascii_case("null") {
        Ok(None)
    } else {
        Ok(Some(trimmed_raw.to_string()))
    }
}

/// 切り出し済みの配列要素（`None` は NULL 要素）を要素型へ変換する
/// （[`parse_array_literal`] の後段）。数値・日時・UUID の各要素はスカラー列と同じ
/// 束縛関数（[`bind_integer_literal`]・[`bind_real_literal`]・
/// [`bind_double_literal`]・[`bind_datetime_literal`]・[`bind_uuid_literal`]）へ
/// 委譲し、エラー分類（`22P02`／`22003`／`22007`／`22008`）を列と揃える
/// （Issue #1193）。
fn convert_array_elements(
    array_ty: &crate::catalog::ArrayType,
    raw_elements: Vec<Option<String>>,
    cast_input: bool,
) -> Result<crate::row_codec::ArrayValue, SqlSurfaceError> {
    use crate::catalog::ArrayElemType as E;
    let elem = array_ty.elem();
    use crate::row_codec::{ArrayValue, Value};

    fn map_all<T>(
        raw: &[Option<String>],
        mut f: impl FnMut(&str) -> Result<T, SqlSurfaceError>,
    ) -> Result<Vec<Option<T>>, SqlSurfaceError> {
        let mut items: Vec<Option<T>> = Vec::new();
        items
            .try_reserve_exact(raw.len())
            .map_err(|_| SqlSurfaceError::Internal {
                detail: "failed to reserve array literal elements".to_string(),
            })?;
        for r in raw {
            items.push(match r {
                None => None,
                Some(text) => Some(f(text)?),
            });
        }
        Ok(items)
    }

    /// 数値要素を `InsertLiteral::Number` として列束縛へ流す。
    fn bind_int(text: &str, ty: ColumnType) -> Result<Value, SqlSurfaceError> {
        bind_integer_literal(
            "array element",
            ty,
            &InsertLiteral::Number(text.to_string()),
        )
    }

    const NAME: &str = "array element";
    match elem {
        E::Text | E::Varchar(None) => Ok(ArrayValue::Text(raw_elements)),
        // `VARCHAR(n)[]`／`CHAR(n)[]`（Issue #3231）。代入（INSERT・UPDATE 等）は要素ごとに
        // スカラー列と同じ規則（超過は `22001`・末尾空白のみの超過は切り詰め・`CHAR` は空白詰め）、
        // 明示 CAST は `n` 文字へ黙って切り詰め（`CHAR` は空白詰め）。`CHAR(n)` の空白詰めによる
        // 巨大確保は、非 NULL 要素数 × n を確保前に配列ペイロード上限で検査して `54000` にする。
        E::Varchar(Some(n)) | E::Bpchar(n) => {
            let pads = matches!(elem, E::Bpchar(_));
            if pads
                && (raw_elements.iter().filter(|e| e.is_some()).count() as u64)
                    .saturating_mul(u64::from(n))
                    > u64::from(crate::row_codec::MAX_TEXT_FIELD_LEN)
            {
                return Err(SqlSurfaceError::payload_too_large(
                    "array of character(n) elements exceeds the maximum array payload length",
                ));
            }
            if cast_input {
                let dst = if pads {
                    crate::sql::cast_value::CastDst::Bpchar(n)
                } else {
                    crate::sql::cast_value::CastDst::Varchar(Some(n))
                };
                map_all(&raw_elements, |raw| {
                    crate::sql::cast_value::apply_char_typmod(std::borrow::Cow::Borrowed(raw), dst)
                        .map(std::borrow::Cow::into_owned)
                })
                .map(ArrayValue::Text)
            } else {
                let mut value = ArrayValue::Text(raw_elements);
                crate::row_codec::normalize_char_array_value(array_ty, &mut value)?;
                Ok(value)
            }
        }
        E::Bool => map_all(&raw_elements, |raw| {
            if raw.eq_ignore_ascii_case("true") || raw.eq_ignore_ascii_case("t") {
                Ok(true)
            } else if raw.eq_ignore_ascii_case("false") || raw.eq_ignore_ascii_case("f") {
                Ok(false)
            } else {
                Err(SqlSurfaceError::invalid_text_representation(format!(
                    "array literal boolean element is not true/false: {raw:?}"
                )))
            }
        })
        .map(ArrayValue::Bool),
        E::Integer => map_all(&raw_elements, |raw| {
            match bind_int(raw, ColumnType::Integer)? {
                Value::Integer(v) => Ok(v),
                _ => Err(SqlSurfaceError::Internal {
                    detail: "integer array element bound to a different value type".to_string(),
                }),
            }
        })
        .map(ArrayValue::Integer),
        // smallint は列束縛と同じ範囲検査（22003）を経てから i16 へ（Issue #3230）。
        E::SmallInt => map_all(&raw_elements, |raw| {
            match bind_int(raw, ColumnType::SmallInt)? {
                Value::Integer(v) => i16::try_from(v)
                    .map_err(|_| SqlSurfaceError::numeric_out_of_range("smallint out of range")),
                _ => Err(SqlSurfaceError::Internal {
                    detail: "smallint array element bound to a different value type".to_string(),
                }),
            }
        })
        .map(ArrayValue::SmallInt),
        E::BigInt => map_all(&raw_elements, |raw| {
            match bind_int(raw, ColumnType::BigInt)? {
                Value::BigInt(v) => Ok(v),
                _ => Err(SqlSurfaceError::Internal {
                    detail: "bigint array element bound to a different value type".to_string(),
                }),
            }
        })
        .map(ArrayValue::BigInt),
        E::Real => map_all(&raw_elements, bind_real_literal).map(ArrayValue::Real),
        E::Double => map_all(&raw_elements, bind_double_literal).map(ArrayValue::Double),
        E::Date => map_all(&raw_elements, |raw| {
            match bind_datetime_literal(NAME, ColumnType::Date, raw)? {
                Value::Date(v) => Ok(v),
                _ => Err(SqlSurfaceError::Internal {
                    detail: "date array element bound to a different value type".to_string(),
                }),
            }
        })
        .map(ArrayValue::Date),
        E::Timestamp => map_all(&raw_elements, |raw| {
            match bind_datetime_literal(NAME, ColumnType::Timestamp, raw)? {
                Value::Timestamp(v) => Ok(v),
                _ => Err(SqlSurfaceError::Internal {
                    detail: "timestamp array element bound to a different value type".to_string(),
                }),
            }
        })
        .map(ArrayValue::Timestamp),
        // time は列束縛と同じ検査（範囲外 22008・書式不正 22007）を経てから格納する（Issue #3232）。
        E::Time => map_all(&raw_elements, |raw| {
            match bind_datetime_literal(NAME, ColumnType::Time, raw)? {
                Value::Time(v) => Ok(v),
                _ => Err(SqlSurfaceError::Internal {
                    detail: "time array element bound to a different value type".to_string(),
                }),
            }
        })
        .map(ArrayValue::Time),
        // interval は列束縛と同じ検査（書式不正 22007・フィールドあふれ 22015・範囲外 22008・
        // infinity 0A000）を経てから格納する（Issue #3234）。
        E::Interval => map_all(&raw_elements, |raw| {
            match bind_datetime_literal(NAME, ColumnType::Interval, raw)? {
                Value::Interval(v) => Ok(v),
                _ => Err(SqlSurfaceError::Internal {
                    detail: "interval array element bound to a different value type".to_string(),
                }),
            }
        })
        .map(ArrayValue::Interval),
        // `BIT(n)[]`（Issue #3235）。各要素はスカラー BIT 列と同じ束縛（文字種違反 `22P02`・長さ
        // 不一致 `22026`。空白詰めはしない）。非 NULL 要素数 × 要素バイト幅が配列ペイロード上限を
        // 超えるなら確保前に `54000` にする（巨大 `n` × 多要素の DoS 防止）。
        E::Bit(n) => {
            let width = crate::bit_string::byte_len_for_bits(n).unwrap_or(usize::MAX) as u64;
            if (raw_elements.iter().filter(|e| e.is_some()).count() as u64).saturating_mul(width)
                > u64::from(crate::row_codec::MAX_TEXT_FIELD_LEN)
            {
                return Err(SqlSurfaceError::payload_too_large(
                    "array of bit(n) elements exceeds the maximum array payload length",
                ));
            }
            map_all(&raw_elements, |raw| match bind_bit_literal(NAME, n, raw)? {
                Value::Bit(v) => Ok(v),
                _ => Err(SqlSurfaceError::Internal {
                    detail: "bit array element bound to a different value type".to_string(),
                }),
            })
            .map(ArrayValue::Bit)
        }
        // timestamptz は列束縛と同じ検査（offset 無しはセッション TimeZone で解釈・範囲外 22008・
        // 書式不正 22007・未知の TZ 名 22023）を経てから格納する（Issue #3233）。
        E::TimestampTz => map_all(&raw_elements, |raw| {
            match bind_datetime_literal(NAME, ColumnType::TimestampTz, raw)? {
                Value::TimestampTz(v) => Ok(v),
                _ => Err(SqlSurfaceError::Internal {
                    detail: "timestamptz array element bound to a different value type".to_string(),
                }),
            }
        })
        .map(ArrayValue::TimestampTz),
        E::Uuid => map_all(&raw_elements, |raw| match bind_uuid_literal(raw, NAME)? {
            Value::Uuid(v) => Ok(v),
            _ => Err(SqlSurfaceError::Internal {
                detail: "uuid array element bound to a different value type".to_string(),
            }),
        })
        .map(ArrayValue::Uuid),
        // Issue #1357: NUMERIC・BYTEA・JSON・JSONB・ENUM 要素もスカラー列と同じ束縛関数へ
        // 委譲し、エラー分類（`22P02`／`22003`／`54000`）を列と揃える。
        E::Numeric { precision, scale } => {
            map_all(&raw_elements, |raw| {
                match bind_numeric_literal(
                    &InsertLiteral::String(raw.to_string()),
                    NAME,
                    precision,
                    scale,
                )? {
                    Value::Numeric(v) => Ok(v),
                    _ => Err(SqlSurfaceError::Internal {
                        detail: "numeric array element bound to a different value type".to_string(),
                    }),
                }
            })
            .map(ArrayValue::Numeric)
        }
        E::Bytea if cast_input => map_all(&raw_elements, |raw| {
            crate::bytea::parse_cast_text(raw).map_err(crate::sql::cast_value::bytea_cast_error)
        })
        .map(ArrayValue::Bytea),
        E::Bytea => map_all(&raw_elements, |raw| match bind_bytea_literal(raw, NAME)? {
            Value::Bytes(v) => Ok(v),
            _ => Err(SqlSurfaceError::Internal {
                detail: "bytea array element bound to a different value type".to_string(),
            }),
        })
        .map(ArrayValue::Bytea),
        E::Json => map_all(&raw_elements, |raw| {
            match bind_json_literal(raw, &ColumnType::Json, NAME)? {
                Value::Json(v) => Ok(v),
                _ => Err(SqlSurfaceError::Internal {
                    detail: "json array element bound to a different value type".to_string(),
                }),
            }
        })
        .map(ArrayValue::Json),
        E::Jsonb => map_all(&raw_elements, |raw| {
            match bind_json_literal(raw, &ColumnType::Jsonb, NAME)? {
                Value::Json(v) => Ok(v),
                _ => Err(SqlSurfaceError::Internal {
                    detail: "jsonb array element bound to a different value type".to_string(),
                }),
            }
        })
        .map(ArrayValue::Jsonb),
        E::Enum => {
            let def = array_ty
                .enum_def()
                .ok_or_else(|| SqlSurfaceError::Internal {
                    detail: "enum array type has no type definition".to_string(),
                })?;
            map_all(&raw_elements, |raw| {
                match bind_enum_literal(def, raw, NAME)? {
                    Value::Enum(v) => Ok(v),
                    _ => Err(SqlSurfaceError::Internal {
                        detail: "enum array element bound to a different value type".to_string(),
                    }),
                }
            })
            .map(ArrayValue::Enum)
        }
    }
}

/// スキーマの唯一の `VECTOR` 列（インデックス・宣言次元）を返す。`VECTOR` 列を
/// 持たないテーブルは束縛不能（`catalog.rs::validate_schema` が「`VECTOR` 列は
/// 高々 1 つ」を DDL 時点で強制済みのため、複数該当は構造上起こらない）。
/// `sql::using_plan`（TASK-77・SQL-5）が `Embedder` の返すベクトルの次元検証にも
/// 使うため `pub(crate)`。
pub(crate) fn vector_column(schema: &TableSchema) -> Result<(usize, u32), SqlSurfaceError> {
    schema
        .columns
        .iter()
        .enumerate()
        .find_map(|(idx, c)| match &c.ty {
            ColumnType::Vector(dim) => Some((idx, *dim)),
            ColumnType::Text
            | ColumnType::Varchar(_)
            | ColumnType::Bpchar(_)
            | ColumnType::SmallInt
            | ColumnType::Integer
            | ColumnType::BigInt
            | ColumnType::Real
            | ColumnType::Double
            | ColumnType::Boolean
            | ColumnType::Date
            | ColumnType::Timestamp
            | ColumnType::Time
            | ColumnType::TimestampTz
            | ColumnType::Interval
            | ColumnType::Bit(_)
            | ColumnType::Oid
            | ColumnType::Reg(_)
            | ColumnType::HalfVec(_)
            | ColumnType::Int8Vec(_)
            | ColumnType::SparseVec(_)
            | ColumnType::Array(_)
            | ColumnType::Bytea
            | ColumnType::Json
            | ColumnType::Jsonb
            | ColumnType::Enum(_)
            | ColumnType::Numeric { .. }
            | ColumnType::Uuid => None,
        })
        .ok_or_else(|| {
            // HALFVEC のみの表は距離計算・kNN が兄弟 Issue（#2015・#2016）まで未対応（fail-closed。
            // Issue #2014）。「VECTOR 列が無い」誤案内（22000）にしない。
            if schema
                .columns
                .iter()
                .any(|c| matches!(c.ty, ColumnType::HalfVec(_)))
            {
                SqlSurfaceError::feature_not_supported(
                    "vector search over HALFVEC columns is not supported",
                )
            } else if schema
                .columns
                .iter()
                .any(|c| matches!(c.ty, ColumnType::Int8Vec(_)))
            {
                // INT8VEC の kNN は `sql::int8vec_knn`（広域取得への書き換え。Issue #2953）経由でのみ
                // 動く。この関数へ届くのは書き換え対象外の形（hybrid・`USING PLAN`・NoSQL・GPU バッチ・
                // HNSW 等）で、fail-closed に `0A000` で拒否する。
                SqlSurfaceError::feature_not_supported(
                    "vector search over INT8VEC columns is not supported",
                )
            } else if schema
                .columns
                .iter()
                .any(|c| matches!(c.ty, ColumnType::SparseVec(_)))
            {
                // SPARSEVEC の距離計算・kNN は兄弟 Issue #2026 まで未対応（fail-closed。Issue #2025）。
                SqlSurfaceError::feature_not_supported(
                    "vector search over SPARSEVEC columns is not supported",
                )
            } else if schema
                .columns
                .iter()
                .any(|c| matches!(c.ty, ColumnType::Bit(_)))
            {
                // BIT 列は SQL の `<~>`／`<%>`（scan 経路）でだけ距離を扱い、NoSQL の `search`・
                // `USING PLAN`・hybrid の対象にできない（TABLE-48 (5)・Issue #2970。fail-closed）。
                SqlSurfaceError::feature_not_supported(
                    "vector search over BIT columns is not supported",
                )
            } else {
                SqlSurfaceError::invalid_input("table has no VECTOR column")
            }
        })
}

/// NoSQL 表層（Issue #763・TASK-175・NOSQL-2）の `search.plan` 経路向け。`VECTOR`
/// 列の存在のみを束縛時点で検査する公開ラッパー（次元照合は `Embedder` 出力を
/// 要するため #764 の担当）。SQL 表層の `USING PLAN` が
/// `sql::using_plan::pre_check_bindable`／`bind_expansion` で `vector_column
/// (schema)?` を同じ理由で呼び `22000` へ拒否するのと同一の契約を、`VECTOR`
/// 列なしテーブルへの `plan` 受理を束縛時点で塞ぐために wire-server 側へ
/// 公開する（[`bind_body_text_column`] が `text_column_index` を公開する
/// のと同じ判断）。
pub fn require_vector_column(schema: &TableSchema) -> Result<(), SqlSurfaceError> {
    vector_column(schema).map(|_| ())
}

/// `name` に一致する `Text` 列のインデックスを返す（`id` 疑似列は対象外）。
/// `sql::using_plan`（TASK-77・SQL-5）が本文列（規約列 `body`）の解決にも使う
/// ため `pub(crate)`。
pub(crate) fn text_column_index(
    schema: &TableSchema,
    name: &str,
) -> Result<usize, SqlSurfaceError> {
    schema
        .columns
        .iter()
        .position(|c| c.name == name)
        .ok_or_else(|| SqlSurfaceError::undefined_column(name))
        .and_then(|idx| {
            let column = schema
                .columns
                .get(idx)
                .ok_or_else(|| SqlSurfaceError::undefined_column(name))?;
            match &column.ty {
                ColumnType::Text | ColumnType::Varchar(_) => Ok(idx),
                ColumnType::Vector(_)
                | ColumnType::SmallInt
                | ColumnType::Integer
                | ColumnType::BigInt
                | ColumnType::Real
                | ColumnType::Double
                | ColumnType::Boolean
                | ColumnType::Date
                | ColumnType::Timestamp
                | ColumnType::Time
                | ColumnType::TimestampTz
                | ColumnType::Interval
                | ColumnType::Bit(_)
                | ColumnType::Oid
                | ColumnType::Reg(_)
                | ColumnType::HalfVec(_)
                | ColumnType::Int8Vec(_)
                | ColumnType::SparseVec(_)
                | ColumnType::Array(_)
                | ColumnType::Bytea
                | ColumnType::Json
                | ColumnType::Jsonb
                | ColumnType::Enum(_)
                | ColumnType::Numeric { .. }
                | ColumnType::Bpchar(_)
                | ColumnType::Uuid => Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} is not a TEXT column"
                ))),
            }
        })
}

/// NoSQL 表層（`wire-server::http::query::search`。Issue #763・TASK-175・
/// NOSQL-2）向けの投影束縛ヘルパー。SQL 表層の `SELECT` リスト構文を経由せず、
/// JSON クエリオブジェクトの `columns`（`Option<&[String]>`）を直接
/// [`bind_projection`] の入力形（[`Projection`]）へ組み立てて委譲する薄い
/// ラッパー。`columns` 省略（`None`）は `SELECT *` と同じ [`Projection::All`]
/// へ、指定時は列名リストをそのまま [`Projection::Columns`] へ写像する。
/// NoSQL 表層に式項目（UDF 呼び出し）は存在しないため空の
/// [`crate::sql::udf_call::UdfRegistry`] で足りる（`bind_projection` が返す
/// [`ProjectedColumn::Computed`] へは到達しない）。実カラム優先・疑似列
/// `id`・未知列 `42703` の判定規則は SQL 表層と完全に共有する
/// （第 2 の実行器を作らない方針）。
pub fn bind_column_projection(
    columns: Option<&[String]>,
    schema: &TableSchema,
) -> Result<Vec<ProjectedColumn>, SqlSurfaceError> {
    let projection = match columns {
        None => Projection::All,
        Some(names) => Projection::Columns(names.to_vec()),
    };
    let mut node_budget = crate::sql::udf_call::MAX_EXPR_NODES;
    bind_projection(
        &projection,
        schema,
        &crate::sql::udf_call::UdfRegistry::default(),
        &mut node_budget,
    )
}

/// `RETURNING` 句（Issue #873・#1182・SQL-21）の投影束縛。`INSERT`（UPSERT を含む）・
/// `DELETE`（単一行・述語形）・`UPDATE`（単一行・述語形）の全形が実行結線済みのため、
/// `sql::allowlist` の各 `Validated*::returning` の `Option<Projection>` を SELECT と同じ
/// [`bind_projection_with_literals`] へ委譲する（第 2 の投影実装を作らない。Issue #3249 で
/// スカラー式・組み込み関数まで受理）。式の型・列名・NULL 規則は SELECT と一致する。
///
/// - UDF は解決しない（空の UDF レジストリ。未登録扱いで `42883`＝fail-closed）。セッションの
///   UDF レジストリで解決する SQL 表層の経路は [`bind_returning_with_udfs`]（Issue #3250）を使う。
///   本関数の呼び出し元は UDF を解決しない経路（NoSQL）だけ。データ変更 CTE・ビュー書き込み・
///   FROM／USING 形は Issue #3251 でセッションのレジストリ付き版へ切り替え済み。
/// - ハイブリッド検索の詳細関数（`hybrid_*()`）・スカラーサブクエリ・集計関数は拒否する。
///   構文段（`Parser::parse_returning_clause`）が同じ判定（[`crate::sql::allowlist::
///   returning_item_rejection`]）を行っており、`Validated*` を経ない呼び出し元が迂回できない
///   よう多層防御として再適用する。
/// - 束縛エラー（`42883`・`42804`・`42703` 等）はすべて書き込みより前に返るため、行も台帳も
///   消費しない（呼び出し順は束縛 → 権限 → 台帳 → 書き込み）。
pub fn bind_returning(
    returning: Option<&Projection>,
    schema: &TableSchema,
) -> Result<Option<Vec<ProjectedColumn>>, SqlSurfaceError> {
    bind_returning_with_udfs(
        returning,
        schema,
        &crate::sql::udf_call::UdfRegistry::default(),
    )
}

/// [`bind_returning`] のセッション UDF レジストリ付き版（Issue #3250・SQL-21 のポインタ）。
///
/// SQL 表層の DML 実行・Describe が、セッションの [`crate::sql::udf_call::UdfRegistry`] で
/// RETURNING 内の UDF を解決するために呼ぶ。宣言的 UDF はインライン展開、WASM UDF は
/// `WasmCall` として束縛される。`LANGUAGE sql|plpgsql` 関数は書き込みを伴いうるため、
/// `udf_call::bind_call` が `0A000` で拒否する（書き込み前＝行・台帳を消費しない）。
/// EXECUTE 権限は呼び出し元が張る `FunctionAclScope` の区間内で判定される。
pub(crate) fn bind_returning_with_udfs(
    returning: Option<&Projection>,
    schema: &TableSchema,
    udfs: &crate::sql::udf_call::UdfRegistry,
) -> Result<Option<Vec<ProjectedColumn>>, SqlSurfaceError> {
    let Some(projection) = returning else {
        return Ok(None);
    };
    if let Projection::Items(items) = projection {
        if let Some(err) = items
            .iter()
            .find_map(crate::sql::allowlist::returning_item_rejection)
        {
            return Err(err);
        }
    }
    let mut node_budget = crate::sql::udf_call::MAX_EXPR_NODES;
    let cols = bind_projection_with_literals(
        projection,
        schema,
        udfs,
        &mut node_budget,
        &LiteralSkip::NONE,
        false,
    )?;
    // `allow_hybrid_detail = false` のため通常は出ない（不変条件の確認。fail-closed）。
    if cols
        .iter()
        .any(|c| matches!(c, ProjectedColumn::HybridDetail { .. }))
    {
        return Err(SqlSurfaceError::Internal {
            detail: "hybrid detail is not supported in RETURNING".to_string(),
        });
    }
    Ok(Some(cols))
}

/// NoSQL 表層（NOSQL-2）向けのベクトル値束縛ヘルパー。`search.vector`（JSON 数値配列）の各要素を
/// 呼び出し元が `engine::json::JsonNumber::as_f32`（SQL 表層 [`parse_vector_literal`] と同一の
/// 「生リテラル文字列 → `f32`」単一丸めを経由する唯一の実装）で変換した `values` を受け取り、
/// 次元一致のみを検証して `Vec<f32>` へ束ねる。入力を `&[f32]` に限るのは、`f64` 経由の
/// 2 回丸めで表層ごとに結果が変わるのを防ぐため（`json.rs::JsonNumber::Float` 参照）。
///
/// - 次元: `values.len()` を [`vector_column`] が返す宣言次元（`u32`）と照合する。不一致
///   （`u32::MAX` 超過を含む）は [`SqlSurfaceError::invalid_input`]。
/// - 有限性: 非有限は呼び出し元（`JsonNumber::as_f32`）が弾く前提だが、多層防御として各要素を
///   再検査する（[`parse_vector_literal`] の (3)(4) と同じ判定）。
pub fn bind_vector_values(
    values: &[f32],
    schema: &TableSchema,
) -> Result<Vec<f32>, SqlSurfaceError> {
    let (_vec_idx, vec_dim) = vector_column(schema)?;
    let len = u32::try_from(values.len()).map_err(|_| {
        SqlSurfaceError::invalid_input(format!(
            "vector value count {} exceeds representable range",
            values.len()
        ))
    })?;
    if len != vec_dim {
        return Err(SqlSurfaceError::invalid_input(format!(
            "vector dimension mismatch: expected {vec_dim}, got {len}"
        )));
    }
    let mut out = Vec::with_capacity(values.len());
    for value in values {
        if !value.is_finite() {
            return Err(SqlSurfaceError::invalid_input(
                "vector element must be finite (NaN/Inf are not allowed)",
            ));
        }
        out.push(*value);
    }
    Ok(out)
}

/// NoSQL 表層（Issue #763・TASK-175・NOSQL-2）向けの本文列束縛ヘルパー。
/// `search.hybrid.text`（JSON 形状には対象列名が無いため）の疎側入力列を、
/// `USING PLAN`（TASK-77・SQL-5）と同じ規約列 [`crate::sql::using_plan::
/// BODY_COLUMN_NAME`]（`body`）へ固定して解決する。欠落・非 `TEXT` 列は
/// [`text_column_index`] と同じ `22000` で拒否する（spec 側への申し送り:
/// `hybrid` の対象テキスト列を JSON 形状で選択可能にするかは spec 判断）。
pub fn bind_body_text_column(schema: &TableSchema) -> Result<usize, SqlSurfaceError> {
    text_column_index(schema, crate::sql::using_plan::BODY_COLUMN_NAME)
}

/// `ORDER BY` 式（[`OrderByForm`]）を [`Ranking`] へ束縛する。
///
/// `validate_literal` が `false` の場合、ベクトルリテラル文字列の実パース
/// （[`parse_vector_literal`]）を省略し、対象列がテーブルの `VECTOR` 列で
/// あることの構造検証のみ行う（返る `Ranking` の `query` は空——実行には
/// 使わない呼び出し元専用）。Describe（Bind 前の結果列導出。
/// [`bind_projection_for_describe`]）専用の縮退経路であり、通常の実行系
/// （[`bind_in_session`]）は常に `true` を渡す（WIRE-12）。`parse_sql_prepared` が `$n` を固定ダミー値
/// （`substitute_dummy`）へ置換するため、`ORDER BY <vec列> <=> $n` の Describe はダミー値がベクトルとして
/// 不正でも結果列だけは導出できる必要がある。結果列は投影列にのみ依存し実値には依存しないため、
/// この省略は安全。
fn bind_ranking(
    order_by: &OrderByForm,
    schema: &TableSchema,
    validate_literal: bool,
    policy: DenseColumnPolicy,
) -> Result<Ranking, SqlSurfaceError> {
    // `HALFVEC` の dense 列は ANN 経路（`HalfVecForAnn`）の距離形だけが認める。ハイブリッド形・
    // `USING PLAN` は下の `vector_column` 経路（`HALFVEC` 表は `0A000`）へ落ちる（fail-closed）。
    if policy == DenseColumnPolicy::HalfVecForAnn {
        if let OrderByForm::Distance { column, literal } = order_by {
            let (half_idx, half_dim) =
                crate::arena::halfvec_column_of(schema).ok_or_else(|| {
                    SqlSurfaceError::feature_not_supported(
                        "vector search over HALFVEC columns is not supported",
                    )
                })?;
            let column_idx = schema
                .columns
                .iter()
                .position(|c| &c.name == column)
                .ok_or_else(|| SqlSurfaceError::undefined_column(column))?;
            if column_idx != half_idx {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {column:?} is not the table's HALFVEC column"
                )));
            }
            // クエリは scan 経路と同じく f16 へ丸める（範囲外は `22003`）。ANN の結果を厳密走査と
            // 一致させるため。
            let query = if validate_literal {
                let raw = parse_vector_literal(literal, half_dim)?;
                crate::sql::exec::round_to_halfvec_f32(&raw)?
            } else {
                Vec::new()
            };
            return Ok(Ranking::Distance { query });
        }
    }
    let (vec_idx, vec_dim) = vector_column(schema)?;
    match order_by {
        OrderByForm::Distance { column, literal } => {
            let column_idx = schema
                .columns
                .iter()
                .position(|c| &c.name == column)
                .ok_or_else(|| SqlSurfaceError::undefined_column(column))?;
            if column_idx != vec_idx {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {column:?} is not the table's VECTOR column"
                )));
            }
            let query = if validate_literal {
                parse_vector_literal(literal, vec_dim)?
            } else {
                Vec::new()
            };
            Ok(Ranking::Distance { query })
        }
        OrderByForm::FunctionCall { args, .. } => {
            // 4 引数形（<vec列>, '<vec リテラル>', <text列>, '<query text>'）のみ
            // 実行可能。2 引数形は allowlist（TASK-74）が構造としては受理するが、
            // 密側クエリベクトルをテキストから導出する経路を engine は持たないため
            // 実行不能として拒否する（advisor 方針: 既存 2 引数形の受理自体は
            // 変更しない。実行不能の判定はこの束縛層に閉じる）。
            // 名前付き調整引数（SEARCH-13・Issue #2119）は位置引数の後ろにだけ置かれる（構文段で保証）。
            // 位置引数と分けてから従来の形判定を行い、2 引数形・4 引数形の判定は変えない。
            let positional_len = args
                .iter()
                .position(|a| matches!(a, FunctionArg::Named { .. }))
                .unwrap_or(args.len());
            let (positional, named_args) = args.split_at(positional_len);
            let mut named: Vec<(String, NamedArgValue)> = Vec::new();
            for a in named_args {
                match a {
                    FunctionArg::Named { name, value } => named.push((name.clone(), value.clone())),
                    _ => {
                        return Err(SqlSurfaceError::invalid_input(
                            "unsupported hybrid ORDER BY function argument shape",
                        ));
                    }
                }
            }
            let (vec_col, vec_literal, text_col, query_text) = match positional {
                [FunctionArg::Ident(vec_col), FunctionArg::StringLiteral(vec_literal), FunctionArg::Ident(text_col), FunctionArg::StringLiteral(query_text)] => {
                    (vec_col, vec_literal, text_col, query_text)
                }
                [FunctionArg::Ident(_), FunctionArg::StringLiteral(_)] => {
                    return Err(SqlSurfaceError::invalid_input(
                        "hybrid ORDER BY function requires 4 arguments (vector column, vector literal, text column, query text); the 2-argument form is not executable",
                    ));
                }
                _ => {
                    return Err(SqlSurfaceError::invalid_input(
                        "unsupported hybrid ORDER BY function argument shape",
                    ));
                }
            };
            // 2 引数形は上で 22000。ここへ来るのは 4 引数形のみ。未知の名前 42601・範囲外 22000。
            let tuning = HybridTuning::from_named_args(&named)?;
            let vec_col_idx = schema
                .columns
                .iter()
                .position(|c| c.name == *vec_col)
                .ok_or_else(|| SqlSurfaceError::undefined_column(vec_col))?;
            if vec_col_idx != vec_idx {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {vec_col:?} is not the table's VECTOR column"
                )));
            }
            let query = if validate_literal {
                parse_vector_literal(vec_literal, vec_dim)?
            } else {
                Vec::new()
            };
            let text_column_index = text_column_index(schema, text_col)?;
            Ok(Ranking::Hybrid {
                query,
                text_column_index,
                query_text: query_text.clone(),
                tuning,
            })
        }
        // `USING PLAN(...)`（TASK-77・SQL-5）が構文上選ばれた文には `ORDER BY` 節が
        // 存在しない。`core.rs::EngineCore::execute_sql_in_session` は
        // `ValidatedStatement::using_plan` が `Some` の場合に本関数（通常の
        // `bind_in_session` 経路）を呼ばず `sql::using_plan` へ分岐するため、この
        // アームへ到達するのは分岐条件が壊れた場合のみ。黙って既定のランキングへ
        // 縮退させず、内部エラーとして拒否する（fail-closed）。
        OrderByForm::UsingPlan => Err(SqlSurfaceError::Internal {
            detail: "OrderByForm::UsingPlan must not reach bind_ranking (dispatch bug)".to_string(),
        }),
    }
}

/// [`ValidatedStatement`] を `schema` と照合して [`BoundStatement`] へ束縛する
/// （TASK-75 の公開 API）。`schema` は呼び出し元（`core.rs::EngineCore::execute_sql`）が
/// `Storage::get_table_schema` で取得済みのものを渡す。セッション変数を持たない
/// エントリポイント向けの後方互換 API で、[`bind_with_session`]（TASK-161）へ
/// `session_mode: None` で委譲する。
/// `AS <alias>` を省略した SELECT 式項目の既定列名（TASK-79・SQL-9）。頂点の
/// 関数呼び出し名を使う（`Expr::Call` 以外が頂点の式は SELECT リストの構文上
/// 現れない＝`allowlist::Parser::parse_select_item` は必ず `ident '(' ... ')'` から
/// 式項目を作るため `name` は常に取得できる）。
pub(crate) fn default_expr_alias(expr: &Expr) -> String {
    match expr {
        // SCHEMA 修飾の UDF は内部キー `#<id>.f` で束縛されるため、公開名 `f` へ戻す（Issue #1717）。
        Expr::Call { name, .. } => crate::catalog::namespace::relation_name_part(name).to_string(),
        // SQL/JSON 問い合わせ関数の既定列名は PostgreSQL と同じ小文字の関数名（Issue #2187）。
        Expr::SqlJsonQuery(q) => q.kind.as_str().to_string(),
        // PostgreSQL と同じく `ELSE` の式の名前、無ければ `case`（SQL-26）。
        Expr::Case { else_result, .. } => {
            case_else_name(else_result.as_deref()).unwrap_or_else(|| CASE_COLUMN_NAME.to_string())
        }
        Expr::Coalesce(_) => "coalesce".to_string(),
        Expr::NullIf(..) => "nullif".to_string(),
        // 括弧なし値関数の既定列名は小文字のキーワード名（SQL-37・Issue #1586）。
        Expr::ValueFunction { kind, .. } => kind.as_sql().to_string(),
        // `CAST`（SQL-47・Issue #1590）。PostgreSQL と同じく、被演算子が名前を持つ形
        // （列・関数呼び出し等）ならその名前、持たなければ変換先の型の内部名（`int4` 等）。
        Expr::Cast { expr, ty } => {
            cast_operand_name(expr).unwrap_or_else(|| ty.catalog_name().to_string())
        }
        // 配列コンストラクタの既定列名は `array`、添字・スライスは基底の列名（PostgreSQL の
        // `FigureColname` と同じ。`SELECT tags[1]` は `tags`。TABLE-35・Issue #1602）。
        Expr::ArrayConstructor(_) => "array".to_string(),
        // `CASE` を基底にする添字は `?column?` のまま（旧名が `AS` で書けず、保存済みビューで固定できない）。
        Expr::Subscript { base, .. } => cast_operand_name(base)
            .filter(|_| wrapped_case(base).is_none())
            .unwrap_or_else(|| ANONYMOUS_COLUMN_NAME.to_string()),
        // PostgreSQL の既定列名（SQL-42）。
        _ => ANONYMOUS_COLUMN_NAME.to_string(),
    }
}

/// `CAST` の被演算子が既定列名として持つ名前（PostgreSQL の `FigureColname` の強い名前に相当）。
fn cast_operand_name(expr: &Expr) -> Option<String> {
    match expr {
        // 式の内側のスカラーサブクエリの内部名（Issue #1848）は列名ではない（結果列名へ漏らさない）。
        Expr::Ident(name) if crate::sql::allowlist::is_scalar_subquery_placeholder_name(name) => {
            None
        }
        Expr::Ident(name) => Some(name.clone()),
        Expr::Call { .. }
        | Expr::Coalesce(_)
        | Expr::NullIf(..)
        | Expr::SqlJsonQuery(_)
        | Expr::ValueFunction { .. } => Some(default_expr_alias(expr)),
        Expr::Cast { expr, .. } => cast_operand_name(expr),
        Expr::Collate { expr, .. } => cast_operand_name(expr),
        Expr::Case { else_result, .. } => case_else_name(else_result.as_deref()),
        Expr::ArrayConstructor(_) | Expr::Subscript { .. } | Expr::Quantified { .. } => {
            Some(default_expr_alias(expr))
        }
        _ => None,
    }
}

/// `ELSE` に名前が無い `CASE` の既定列名。
const CASE_COLUMN_NAME: &str = "case";

/// `ELSE` の式が `CASE` へ与える列名。名前の無い形・内部名は `None`。集計呼び出しの内部名だけは
/// 通し、呼び出し側（`aggregate_expr_default_name`）が関数名へ写す。
fn case_else_name(else_result: Option<&Expr>) -> Option<String> {
    let name = cast_operand_name(else_result?)?;
    // 裸の `true`／`false` は構文段で識別子になる。
    let unnamed = name == ANONYMOUS_COLUMN_NAME
        || name.eq_ignore_ascii_case("true")
        || name.eq_ignore_ascii_case("false")
        || name.starts_with(crate::sql::udf_call::TYPED_VALUE_PREFIX);
    let internal = name.starts_with(|c: char| c.is_control())
        && crate::sql::allowlist::aggregate_placeholder_index(&name).is_none();
    (!unnamed && !internal).then_some(name)
}

/// `expr` が `CASE` か、`CAST`／`COLLATE` だけで包んだ `CASE` なら、その `CASE` を返す。
pub(crate) fn wrapped_case(expr: &Expr) -> Option<&Expr> {
    match expr {
        Expr::Case { .. } => Some(expr),
        Expr::Cast { expr, .. } | Expr::Collate { expr, .. } => wrapped_case(expr),
        _ => None,
    }
}

/// `ELSE` から名前を決める形の項目が、以前の版で持っていた既定列名（`case`・`CAST` で包んだ形は型名）。
/// 名前が `ELSE` に依存しない形は `None`。
pub(crate) fn legacy_case_name(expr: &Expr) -> Option<String> {
    wrapped_case(expr)?;
    match expr {
        Expr::Case { .. } => Some(CASE_COLUMN_NAME.to_string()),
        Expr::Cast { ty, .. } => Some(ty.catalog_name().to_string()),
        _ => None,
    }
}

/// 修飾付き（`t.col`）で書かれた名前と同じ `CASE` の暗黙の出力名を、名前解決の対象から外した投影を返す。
/// 修飾した参照は PostgreSQL と同じく入力列を指す。`unaliased` はこの文の `AS` を書いていない項目の位置で、
/// 利用者が書いた別名と、ビューから持ち込んだ項目は外さない。
pub(crate) fn hide_qualified_case_aliases<'a>(
    projection: &'a Projection,
    qualified: &[String],
    unaliased: &[usize],
) -> std::borrow::Cow<'a, Projection> {
    use crate::sql::allowlist::SelectItem;
    let is_hidden = |(position, item): (usize, &SelectItem)| {
        matches!(item, SelectItem::Expr { expr, alias: Some(alias) }
            if unaliased.contains(&position)
                && qualified.contains(alias)
                && legacy_case_name(expr).is_some_and(|legacy| legacy != *alias)
                // `EXTRACT(...)` は脱糖後の式の名前が `date_part` で、暗黙の出力名は `extract`。
                && (default_expr_alias(expr) == *alias
                    || (alias == "extract" && default_expr_alias(expr) == "date_part")))
    };
    match projection {
        Projection::Items(items) if items.iter().enumerate().any(is_hidden) => {
            let mut items = items.clone();
            for (position, item) in items.iter_mut().enumerate() {
                if is_hidden((position, item)) {
                    if let SelectItem::Expr { alias, .. } = item {
                        *alias = None;
                    }
                }
            }
            std::borrow::Cow::Owned(Projection::Items(items))
        }
        _ => std::borrow::Cow::Borrowed(projection),
    }
}

/// [`hide_qualified_case_aliases`] が名前解決から外した出力名。
pub(crate) fn hidden_case_names<'a>(original: &'a Projection, hidden: &Projection) -> Vec<&'a str> {
    use crate::sql::allowlist::SelectItem;
    let (Projection::Items(original), Projection::Items(hidden)) = (original, hidden) else {
        return Vec::new();
    };
    original
        .iter()
        .zip(hidden)
        .filter_map(|pair| match pair {
            (
                SelectItem::Expr {
                    alias: Some(name), ..
                },
                SelectItem::Expr { alias: None, .. },
            ) => Some(name.as_str()),
            _ => None,
        })
        .collect()
}

/// `CASE` の出力名と同じ名前を修飾付きと修飾なしの両方で列キーに書くと、どれが修飾付きかを区別
/// できないため、取り違えないよう拒否する。`qualified` は修飾付きのキー 1 つにつき 1 要素なので、
/// 列キーの数がそれを上回る名前は修飾なしのキーを含む。`case_names` 以外の名前は判定しない。
pub(crate) fn reject_mixed_qualification(
    keys: &[&str],
    qualified: &[String],
    case_names: &[&str],
) -> Result<(), SqlSurfaceError> {
    let mixed = qualified
        .iter()
        .filter(|name| case_names.contains(&name.as_str()))
        .any(|name| {
            keys.iter().filter(|k| **k == name.as_str()).count()
                > qualified.iter().filter(|q| *q == name).count()
        });
    if mixed {
        return Err(SqlSurfaceError::unsupported(
            "ORDER BY repeats a name both as a qualified and an output column",
        ));
    }
    Ok(())
}

/// 別名・既定名を持たない式項目の列名（PostgreSQL 互換。`sql::const_select` と共有）。
pub(crate) const ANONYMOUS_COLUMN_NAME: &str = "?column?";

/// Prepared Describe がベクトルリテラルの実パースを省いてよい位置（Issue #2007）。
/// `$n` 由来のダミー値の位置だけを印にし、同じ文中の実リテラルは Describe でも必ず検証する
/// （fail-closed）。`EngineCore` の Parse が元トークン列から導出し、Describe の束縛へ渡す。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct LiteralSkip {
    /// `ORDER BY` 距離形のリテラルが `$n` 由来か。
    pub(crate) order_by: bool,
    /// 投影項目（`Projection::Items` の添字）ごとの「距離列のリテラルが `$n` 由来か」の可変長
    /// フラグ列。範囲外の添字は印なし（常に検証する側）。
    pub(crate) projection_mask: Vec<bool>,
    /// `WHERE` 内の距離式（半径述語）ごとの「被演算子が `$n` 由来か」のトークン出現順フラグ列
    /// （Issue #2953。INT8VEC の書き換えだけが参照し、`$n` 由来の距離式のダミー値だけを有効な
    /// ゼロベクトルへ置き換えて束縛する。実リテラルは置換せず検証する）。
    pub(crate) where_distance_mask: Vec<bool>,
    /// 脱糖後の AST 上の距離式の出現順を `where_distance_mask`（トークン順）の添字で表したもの
    /// （`BETWEEN`／`IN` の左辺複製と境界・要素内の距離式の並びを含む。確定不能は空）。
    /// 構造一致ではなくトークン位置から求め、異なる `$n` の距離式を同じ塊にまとめない。
    pub(crate) where_distance_order: Vec<usize>,
}

impl LiteralSkip {
    /// 何も省かない（実リテラルを持つ通常の Describe・Execute 前検査）。
    pub(crate) const NONE: Self = Self {
        order_by: false,
        projection_mask: Vec::new(),
        where_distance_mask: Vec::new(),
        where_distance_order: Vec::new(),
    };

    pub(crate) fn skips_projection_item(&self, index: usize) -> bool {
        self.projection_mask.get(index).copied().unwrap_or(false)
    }
}

/// SELECT リストの許可形状（[`Projection`]）を束縛する共通ヘルパー（TASK-77・
/// SQL-5 で `bind_in_session` から切り出した。`USING PLAN` 経路（`sql::using_plan`）も
/// 同一の投影列解決規則（実カラム優先・疑似列 `id`・`AS` エイリアス付き式項目）を
/// 必要とするため、この 1 箇所に集約する）。
///
/// TASK-186・NOSQL-3（Issue #766）で `pub(crate)` から `pub` へ昇格した:
/// `wire-server` の NoSQL 表層 `scan` 写像（`http::query::scan`）が SQL テキストを
/// 経由せず `Projection` を直接組み立てて束縛するために、[`bind_scan`] と
/// 同一の投影列解決規則をこの 1 箇所から共有する（第 2 の実装を作らない）。
pub fn bind_projection(
    projection: &Projection,
    schema: &TableSchema,
    udfs: &crate::sql::udf_call::UdfRegistry,
    node_budget: &mut usize,
) -> Result<Vec<ProjectedColumn>, SqlSurfaceError> {
    bind_projection_with_literals(
        projection,
        schema,
        udfs,
        node_budget,
        &LiteralSkip::NONE,
        false,
    )
}

/// 投影トップレベルの距離列（SQL-33 (7)・Issue #2007）で、ベクトルリテラル側が文字列リテラルの
/// 形（`<列> <距離演算子> <文字列>`）か。Prepared Describe が `$n` 由来のダミー値（ベクトルとして
/// 不正）で列メタだけを導出する縮退経路の対象判定で、真の項目は束縛時にリテラルの文字列化・解析を
/// 行わず（外部入力向けの 64 KiB 上限を内部ダミー値へ適用しない）、列・型の検証だけを通常経路と
/// 同じ束縛（[`crate::sql::udf_call::bind_projection_expr_json_ok`]）で行う。
fn is_placeholder_distance_expr(expr: &Expr) -> bool {
    matches!(
        expr,
        Expr::VectorDistance { lhs, rhs, .. }
            if matches!((lhs.as_ref(), rhs.as_ref()), (Expr::Ident(_), Expr::String(_)))
    )
}

/// [`bind_projection`] の本体。`skip.projection_mask` の印が立った投影項目に限り、距離列の
/// ベクトルリテラルを実解析せずダミーで置き換える（Prepared Describe 専用。Issue #2007）。
pub(crate) fn bind_projection_with_literals(
    projection: &Projection,
    schema: &TableSchema,
    udfs: &crate::sql::udf_call::UdfRegistry,
    node_budget: &mut usize,
    skip: &LiteralSkip,
    allow_hybrid_detail: bool,
) -> Result<Vec<ProjectedColumn>, SqlSurfaceError> {
    match projection {
        Projection::All => {
            let mut cols = Vec::with_capacity(schema.columns.len() + 1);
            // 疑似列 `id` を先頭に置くのは従来方式の表だけ。採番方式の表（TABLE-23・Issue #2199）の
            // `SELECT *` は宣言した列だけを返す（PG と同じ）。
            if schema.has_pseudo_id() {
                cols.push(ProjectedColumn::Id);
            }
            for (index, column) in schema.columns.iter().enumerate() {
                cols.push(ProjectedColumn::Column {
                    index,
                    name: column.name.clone(),
                });
            }
            Ok(cols)
        }
        Projection::Columns(names) => {
            let mut cols = Vec::with_capacity(names.len());
            for name in names {
                cols.push(resolve_projected_column(name, name, schema)?);
            }
            Ok(cols)
        }
        Projection::Items(items) => {
            let mut cols = Vec::with_capacity(items.len());
            for (item_index, item) in items.iter().enumerate() {
                match item {
                    crate::sql::allowlist::SelectItem::Column(name) => {
                        cols.push(resolve_projected_column(name, name, schema)?);
                    }
                    // Issue #1540（SQL-42）: 別名付きの列参照は式評価器を通さず、列と同じ
                    // 値・型のまま出力名だけ別名にする（式評価器を通すと INTEGER が
                    // float8 になる等、型・値が変わるため）。ノード予算も消費しない。
                    crate::sql::allowlist::SelectItem::Expr {
                        expr: Expr::Ident(name),
                        alias: Some(alias),
                    } if !crate::sql::allowlist::is_scalar_subquery_placeholder_name(name) => {
                        cols.push(resolve_projected_column(name, alias, schema)?);
                    }
                    // SEARCH-17・Issue #2137: 引数なしの `hybrid_dense_rank()` 等（引数付きの同名呼び出しは
                    // 既存 UDF の解決へ回す）。ハイブリッド検索の
                    // SELECT 束縛（`allow_hybrid_detail`）だけが受理し、他の束縛（scan・サブクエリ・
                    // USING PLAN 等）は式評価器へ渡す前に `42601` で拒否する（fail-closed）。
                    crate::sql::allowlist::SelectItem::Expr {
                        expr: Expr::Call { name, args },
                        alias,
                    } if args.is_empty()
                        && crate::sql::hybrid_detail::is_hybrid_detail_function_name(name) =>
                    {
                        let kind =
                            crate::sql::hybrid_detail::HybridDetailKind::from_function_name(name)
                                .ok_or_else(crate::sql::hybrid_detail::misuse_error)?;
                        if !allow_hybrid_detail {
                            return Err(crate::sql::hybrid_detail::misuse_error());
                        }
                        cols.push(ProjectedColumn::HybridDetail {
                            name: alias
                                .clone()
                                .unwrap_or_else(|| kind.column_name().to_string()),
                            kind,
                        });
                    }
                    crate::sql::allowlist::SelectItem::Expr { expr, alias } => {
                        let skip_literal = skip.skips_projection_item(item_index)
                            && is_placeholder_distance_expr(expr);
                        let _placeholder_guard = skip_literal
                            .then(crate::sql::udf_call::DistancePlaceholderGuard::enter);
                        let (bound, ty, result_ty) =
                            crate::sql::udf_call::bind_projection_expr_json_ok(
                                expr,
                                schema,
                                udfs,
                                node_budget,
                            )?;
                        let name = alias.clone().unwrap_or_else(|| default_expr_alias(expr));
                        cols.push(ProjectedColumn::Computed {
                            name,
                            expr: bound,
                            ty,
                            result_ty,
                        });
                    }
                }
            }
            Ok(cols)
        }
    }
}

/// 列参照 `name` を投影列へ解決する（[`bind_projection`] の `Columns`／`Items` 共通。
/// Issue #1540〔SQL-42〕で別名付き列のために切り出した）。`output_name` は結果列名
/// （別名なしは `name` と同じ）。カタログ上の実カラムを疑似列 `id` より優先し、どちらにも
/// 当たらなければ `22000`（fail-closed。文言には利用者が書いた名前だけを含める）。
fn resolve_projected_column(
    name: &str,
    output_name: &str,
    schema: &TableSchema,
) -> Result<ProjectedColumn, SqlSurfaceError> {
    // カタログ上の実カラムを疑似列 `id` より優先して照合する（スキーマが `id` という
    // 実カラムを持つ場合に行キー疑似列へマップしないため）。
    if let Some(index) = schema.columns.iter().position(|c| c.name == name) {
        return Ok(ProjectedColumn::Column {
            index,
            name: output_name.to_string(),
        });
    }
    if name == "id" && schema.has_pseudo_id() {
        return Ok(if output_name == name {
            ProjectedColumn::Id
        } else {
            ProjectedColumn::AliasedId {
                name: output_name.to_string(),
            }
        });
    }
    Err(SqlSurfaceError::undefined_column(name))
}

/// `ty` が範囲比較（[`declarative_filter::FilterOp::TypedCompare`]。TABLE-13）の対象列型かを判定する。
/// `=` の [`WherePredicate::Equality`] を TEXT/ENUM 向け `equals` と非数値型向け `compare` のどちらへ
/// 振り分けるかの単一情報源。算術を持つ INTEGER/BIGINT/REAL/DOUBLE（式評価系が担当）は含めない。
fn is_typed_compare_column_type(ty: &ColumnType) -> bool {
    matches!(
        ty,
        ColumnType::Date
            | ColumnType::Timestamp
            | ColumnType::TimestampTz
            | ColumnType::Interval
            | ColumnType::Time
            | ColumnType::Numeric { .. }
            | ColumnType::Uuid
            | ColumnType::Bytea
    )
}

/// [`bind_where_predicates`]・[`bind_where_predicates_recursive`] の戻り値
/// （TASK-208・SQL-24、Issue #912）: `(metadata_filters, expr_filters,
/// rls_predicate_present, or_filters)`。clippy `type_complexity` 回避のための
/// 型別名（意味的なラップ型ではなく、そのままタプルとして分配束縛して使う）。
type BoundWherePredicates = (
    Vec<MetadataFilter>,
    Vec<crate::sql::udf_call::BoundExpr>,
    bool,
    Vec<crate::sql::where_tree::BoundOrGroup>,
);

/// [`bind_where_predicates_recursive`] のループ本体が委譲する、宣言的フィルタへ
/// 写像できる葉（`PredicateCall`／`Expression`／`Or` を除く全 variant）1 件分の
/// 変換（SQL-24。ポインタ: `docs/spec/05-tasks.md` TASK-208、`docs/spec/
/// 04-behavior/sql-surface.md` SQL-24）。戻り値は `(未束縛の DeclarativeFilter,
/// Prepared Describe 用の ENUM/型付きリテラル検証スキップフラグ)`。
///
/// `WherePredicate::Not(inner)` は `inner` を同じ `equality_ordinal` カウンタで
/// 再帰的に変換してから [`DeclarativeFilter::negate`] で包む——`NOT col = $n`
/// でも `dummy_equality_flags` の序数がトークン出現順（`sql::params::
/// where_equality_literal_is_param` と同じ数え方）のまま一致し続ける
/// （構文段の不変条件により `Not` の内側は常に深さ 1）。
fn take_dummy_flag(equality_ordinal: &mut usize, dummy_equality_flags: &[bool]) -> bool {
    let skip = dummy_equality_flags
        .get(*equality_ordinal)
        .copied()
        .unwrap_or(false);
    *equality_ordinal += 1;
    skip
}

/// `Compare`／`Between`（および `Not` で包まれたそれ）か。`sql::params` の Describe 用
/// ダミーフラグが 1 葉 1 要素で数える葉で、束縛のどの経路で処理しても序数を 1 つ進める
/// 不変条件（Issue #2430）の対象。
fn is_flagged_range_leaf(predicate: &WherePredicate) -> bool {
    match predicate {
        WherePredicate::Not(inner) => is_flagged_range_leaf(inner),
        other => matches!(
            other,
            WherePredicate::Compare { .. } | WherePredicate::Between { .. }
        ),
    }
}

fn declarative_leaf_to_filter(
    predicate: &WherePredicate,
    schema: &TableSchema,
    equality_ordinal: &mut usize,
    dummy_equality_flags: &[bool],
) -> Result<(DeclarativeFilter, bool), SqlSurfaceError> {
    match predicate {
        WherePredicate::Equality { column, value } => {
            // `DATE`／`TIMESTAMP`／`NUMERIC`／`UUID`／`BYTEA` 列の `=` は
            // 算術を持たない宣言的経路（レーン B。TABLE-13・TASK-199、
            // Issue #891）へ振り分ける。列が未知の場合（後続の `bind_all`
            // が未定義列（`42703`）で拒否する既存契約）はそのまま
            // `DeclarativeFilter::equals` へ流し、挙動を変えない。
            let column_ty = schema
                .columns
                .iter()
                .find(|c| &c.name == column)
                .map(|c| &c.ty);
            let is_typed_compare_column =
                column_ty.map(is_typed_compare_column_type).unwrap_or(false);
            let skip = dummy_equality_flags
                .get(*equality_ordinal)
                .copied()
                .unwrap_or(false);
            *equality_ordinal += 1;
            // Issue #1408・SQL-24・ERR-6: BOOLEAN 列 × 文字列リテラルは `boolin` 互換の
            // 文法で解釈する（解釈できなければ `22P02`。Describe のダミー値は解釈せず
            // 仮置きする）。`bool_equals` は NoSQL `filter` と共有する公開 API で変更しない。
            if matches!(column_ty, Some(ColumnType::Boolean)) {
                let truth = match crate::sql::params::parse_pg_bool(value) {
                    Some(b) => b,
                    None if skip => false,
                    None => {
                        return Err(SqlSurfaceError::invalid_text_representation(
                            "invalid input syntax for type boolean",
                        ));
                    }
                };
                return Ok((DeclarativeFilter::bool_equals(column.clone(), truth), false));
            }
            let filter = if is_typed_compare_column {
                DeclarativeFilter::compare(
                    column.clone(),
                    declarative_filter::CompareOp::Eq,
                    value.clone(),
                )
            } else {
                DeclarativeFilter::equals(column.clone(), value.clone())
            };
            Ok((filter, skip))
        }
        WherePredicate::Compare { column, op, value } => {
            // `< > <= >=`（TABLE-13・TASK-199、Issue #891・レーン B）。
            // Issue #2430: SELECT の `WHERE` では右辺に `$n` を置けるため、`Equality` と同じく
            // `dummy_equality_flags` の序数を 1 つ進め、ダミー値の位置に限り Describe の
            // 型付きリテラル検証を省略する（`sql::params::noneq_leaf_at` と数え方を揃える）。
            let skip = take_dummy_flag(equality_ordinal, dummy_equality_flags);
            Ok((
                DeclarativeFilter::compare(column.clone(), (*op).into(), value.clone()),
                skip,
            ))
        }
        WherePredicate::Prefix {
            lhs,
            pattern,
            case_insensitive,
        } => {
            // SQL-54（Issue #1781）: 宣言的フィルタ（`MetadataFilter`。スカラー索引の候補抽出
            // `scalar_plan`／`scalar_index::candidates_for` の入力）へ落とせるのは左辺が裸の列の
            // ときだけ。式左辺は索引候補抽出の対象外で、評価は式経路の責務のため、ここでは
            // 決して `MetadataFilter` へ変換せず fail-closed で拒否する。式左辺（Issue #1782 で構文層が
            // 生成するようになった）は呼び出し元の `bind_where_predicates_recursive` が先行する腕で
            // `BoundExpr::Like` へ束縛するため、ここへ来たら不変条件違反（多層防御として拒否を残す）。
            let Some(column) = lhs.as_bare_column() else {
                return Err(SqlSurfaceError::unsupported(
                    "LIKE with a non-column left operand is not supported",
                ));
            };
            // SQL-24／TASK-208、Issue #914: `WherePredicate::Prefix`
            // （名前は互換性のため据え置き）は LIKE の生パターン全般を
            // 保持する。意味論・振り分け（Equals／StartsWith／Like）は
            // `declarative_filter::DeclarativeFilter::like`（内部で
            // `parse_like_pattern` を呼ぶ）に委ねる。
            // `LIKE` パターン右辺には `$n` を束縛できない（`sql::params`
            // モジュールドキュメント。パターン 4 は `Ident '=' $n` のみ）ため
            // 常に「実値」として扱う。
            // SQL-54（Issue #1778）: `ILIKE` は `ilike` で束縛する（ASCII 畳み込み・
            // ICU 照合の拒否は束縛段の責務）。
            let filter = if *case_insensitive {
                DeclarativeFilter::ilike(column, pattern.clone())
            } else {
                DeclarativeFilter::like(column, pattern.clone())
            };
            Ok((filter, false))
        }
        WherePredicate::BoolEquality { column, value } => {
            // Issue #1342: BOOLEAN 列位置の `$n` は Bind 時に `Ident("true"/"false")`
            // へ置換されこの述語になり得るが、`sql::params::
            // where_equality_literal_is_param_typed` が非 String 種別の `$n` を
            // `dummy_equality_flags` の序数に数えないため、ここでは常に実値扱い
            // （ENUM 語彙照合の省略対象にならず序数もずれない）。
            Ok((
                DeclarativeFilter::bool_equals(column.clone(), *value),
                false,
            ))
        }
        WherePredicate::BoolColumn { column } => {
            Ok((DeclarativeFilter::bool_equals(column.clone(), true), false))
        }
        // `<col> [NOT] IN (...)`（SQL-24）。要素の値には `$n` を束縛できない
        // （構文段〔`sql::allowlist::Parser::parse_in_list_body`〕は文字列
        // リテラルしか受理しない）ため常に「実値」として扱う。
        WherePredicate::InList { column, values } => Ok((
            DeclarativeFilter::in_list(column.clone(), values.clone()),
            false,
        )),
        // `<col> [NOT] BETWEEN '<low>' AND '<high>'`（SQL-24）。Issue #2430: 両境界が `$n` の
        // 形は 1 葉につき序数を 1 つ進める（`Compare` と同じ。片側だけの `$n` は構文前に拒否済み）。
        WherePredicate::Between { column, low, high } => {
            let skip = take_dummy_flag(equality_ordinal, dummy_equality_flags);
            Ok((
                DeclarativeFilter::between(column.clone(), low.clone(), high.clone()),
                skip,
            ))
        }
        // `<col> IS [NOT] NULL`（SQL-24）。
        WherePredicate::IsNull { column, negated } => Ok((
            if *negated {
                DeclarativeFilter::is_not_null(column.clone())
            } else {
                DeclarativeFilter::is_null(column.clone())
            },
            false,
        )),
        WherePredicate::Not(inner) => {
            let (filter, skip) =
                declarative_leaf_to_filter(inner, schema, equality_ordinal, dummy_equality_flags)?;
            Ok((filter.negate(), skip))
        }
        // 呼び出し元（[`bind_where_predicates_recursive`]）が `PredicateCall`／`Expression`／`Or`／
        // `InSubquery`／`Exists` を専用の腕で先に処理するため到達しない（宣言的フィルタへ写像できない形。
        // `NOT EXISTS (...)`／`NOT <col> IN (SELECT ...)` は構文段〔`sql::allowlist::Parser::parse_where_leaf`〕が
        // `0A000` で拒否するため、`Not` の内側にも来ない）。
        WherePredicate::PredicateCall { .. }
        | WherePredicate::Expression(_)
        | WherePredicate::Or(_)
        | WherePredicate::InSubquery { .. }
        | WherePredicate::Exists { .. }
        | WherePredicate::ScalarSubqueryCompare { .. }
        | WherePredicate::QuantifiedSubqueryCompare { .. }
        | WherePredicate::IdCompare { .. }
        | WherePredicate::CorrelatedExists(_)
        | WherePredicate::RowCompare { .. } => Err(SqlSurfaceError::Internal {
            detail: "declarative predicate binding reached a non-declarative WherePredicate"
                .to_string(),
        }),
    }
}

/// 束縛する述語列の置き場所。書き換えの可否と算術の計算の仕方を決める
/// （[`bind_where_predicates_recursive`] が再帰全体へ運ぶ）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PredicateContext {
    /// 文の条件（`WHERE`・`FILTER`・`ON CONFLICT DO UPDATE ... WHERE` など）。
    Statement,
    /// 保存される定義の述語（索引・ポリシー）。値はその定義の計算の版。
    Stored(crate::sql::udf_call::ExprArith),
    /// `CHECK` 制約（値はその制約の計算の版）。列とリテラルの比較の書き換えも行わない。
    Check(crate::sql::udf_call::ExprArith),
}

impl PredicateContext {
    fn rewrites_literal_compares(self) -> bool {
        !matches!(self, PredicateContext::Check(_))
    }

    fn arith(self) -> crate::sql::udf_call::ExprArith {
        use crate::sql::udf_call::ExprArith;
        match self {
            PredicateContext::Statement => ExprArith::Typed,
            PredicateContext::Stored(arith) | PredicateContext::Check(arith) => arith,
        }
    }
}

/// `WHERE` 句の許可述語列（[`WherePredicate`]）を束縛する共通ヘルパー。検索 SELECT
/// （[`bind_in_session`]）・集計 SELECT（[`bind_aggregate`]）が同一の意味論（等価・前方一致は
/// `declarative_filter::bind_all` に集約、`visible()` はフラグのみ、式述語は `Bool` 型を要求）で
/// WHERE を解釈するための 1 箇所の実装。戻り値は `(metadata_filters, expr_filters,
/// rls_predicate_present, or_filters)`。
///
/// `dummy_equality_flags`（WIRE-12）: `where_predicates` 中の [`WherePredicate::Equality`] を出現順に
/// 数えた添字で、その値が `sql::params::substitute_dummy` による `$n` 由来の固定ダミー文字列かどうかを示す。
/// `bind_in_session`（Bind／Execute）は常に `&[]`（すべて実値として検証）を渡し、
/// `bind_projection_for_describe`（Prepared Describe 専用）だけが `core.rs::PreparedSql` の事前計算済み
/// フラグを渡す。`true` の位置に限り ENUM 列の語彙照合（`declarative_filter::bind_all_for_describe`）を
/// Describe では省略する（不正なラベルは Bind／Execute で `22P02`）。`Prefix`／`BoolEquality`／`BoolColumn`
/// の右辺値は `$n` に束縛できない（`sql::params` 参照）ため対象外。
///
/// 整数どうしの算術は投影と同じく整数で計算する（Issue #4647）。保存される定義の述語は
/// [`bind_stored_predicates`]／[`bind_check_predicates`] を使う。
pub(crate) fn bind_where_predicates(
    where_predicates: &[WherePredicate],
    schema: &TableSchema,
    udfs: &crate::sql::udf_call::UdfRegistry,
    node_budget: &mut usize,
    dummy_equality_flags: &[bool],
) -> Result<BoundWherePredicates, SqlSurfaceError> {
    bind_predicates_in(
        PredicateContext::Statement,
        where_predicates,
        schema,
        udfs,
        node_budget,
        dummy_equality_flags,
    )
}

/// 保存される定義の述語（部分索引の述語・行セキュリティのポリシー）を束縛する。
/// [`bind_where_predicates`] との違いは、算術を定義の計算の版 `arith` で計算する点（Issue #4647）と、
/// UDF を受け付けない点だけ。
pub(crate) fn bind_stored_predicates(
    predicates: &[WherePredicate],
    schema: &TableSchema,
    node_budget: &mut usize,
    arith: crate::sql::udf_call::ExprArith,
) -> Result<BoundWherePredicates, SqlSurfaceError> {
    bind_predicates_in(
        PredicateContext::Stored(arith),
        predicates,
        schema,
        &crate::sql::udf_call::UdfRegistry::default(),
        node_budget,
        &[],
    )
}

/// [`bind_where_predicates`]・[`bind_stored_predicates`] の共通の本体。
fn bind_predicates_in(
    context: PredicateContext,
    where_predicates: &[WherePredicate],
    schema: &TableSchema,
    udfs: &crate::sql::udf_call::UdfRegistry,
    node_budget: &mut usize,
    dummy_equality_flags: &[bool],
) -> Result<BoundWherePredicates, SqlSurfaceError> {
    // `dummy_equality_flags` は述語ツリー全体（トップレベル・`Or` 分岐の
    // ネストを含む）を通じたソース出現順（深さ優先・左から右）の
    // `Equality` 通し番号で添字付けされる（`sql::params::
    // where_equality_literal_is_param` がトークン順で数える契約と一致させる
    // ため、`equality_ordinal` は再帰全体で 1 つのカウンタを共有する。
    // TASK-208・Issue #912）。
    let mut equality_ordinal: usize = 0;
    let mut rewrite_total = REWRITE_NODE_BUDGET;
    let (mut metadata, expr, rls, or_filters) = bind_where_predicates_recursive(
        where_predicates,
        schema,
        udfs,
        node_budget,
        dummy_equality_flags,
        &mut equality_ordinal,
        &mut rewrite_total,
        context,
    )?;
    let or_filters =
        crate::sql::where_tree::fold_same_column_text_or_groups(&mut metadata, &expr, or_filters);
    Ok((metadata, expr, rls, or_filters))
}

/// `CHECK` 制約の式述語束縛専用（Issue #1075・TABLE-16 ポインタ）。
/// [`bind_where_predicates`] と同じ束縛経路（`bind_where_predicates_recursive`）
/// を共有し、空の `UdfRegistry`（CHECK は UDF 呼び出しを持たない）で束縛する
/// ラッパー（Issue #1183 で数値列の式参照は `WHERE` と共通化された）。
/// `sql::check_constraint::CompiledChecks::compile`・`validate_and_build`・
/// `recompute_referenced_columns` の 3 箇所から呼ばれる。`arith` はその制約の計算の版（Issue #4647）。
pub(crate) fn bind_check_predicates(
    where_predicates: &[WherePredicate],
    schema: &TableSchema,
    node_budget: &mut usize,
    arith: crate::sql::udf_call::ExprArith,
) -> Result<BoundWherePredicates, SqlSurfaceError> {
    let _check_guard = crate::sql::udf_call::CheckBindingGuard::enter();
    let empty_udfs = crate::sql::udf_call::UdfRegistry::default();
    let mut equality_ordinal: usize = 0;
    // CHECK 文脈は書き換えを行わない（`PredicateContext::Check`）ため 0。
    let mut rewrite_total = 0usize;
    bind_where_predicates_recursive(
        where_predicates,
        schema,
        &empty_udfs,
        node_budget,
        &[],
        &mut equality_ordinal,
        &mut rewrite_total,
        PredicateContext::Check(arith),
    )
}

/// TEXT 列への範囲比較（`Compare`、または `Not(Compare)`）を式レーンの
/// `Expr::Binary` へ書き換える（Issue #1183。`bind_where_predicates_recursive` から
/// 呼ばれる）。TEXT 列以外・未知列・その他の述語形は `None`（従来の宣言的経路へ
/// 委ねる＝ENUM 等は従来どおり `22000`）。`NOT (a < b)` は演算子を反転した
/// `a >= b` と三値論理でも同値（NULL は UNKNOWN のまま）。
fn text_range_compare_as_expr(
    predicate: &WherePredicate,
    schema: &TableSchema,
) -> Option<crate::sql::udf_call::Expr> {
    use crate::sql::allowlist::CompareOp;
    use crate::sql::udf_call::{BinOp, Expr};
    let (column, op, value, negated) = match predicate {
        WherePredicate::Compare { column, op, value } => (column, *op, value, false),
        WherePredicate::Not(inner) => match inner.as_ref() {
            WherePredicate::Compare { column, op, value } => (column, *op, value, true),
            _ => return None,
        },
        _ => return None,
    };
    let is_text = schema.columns.iter().any(|c| {
        &c.name == column && (c.ty.is_text_like() || matches!(c.ty, ColumnType::Bpchar(_)))
    });
    if !is_text {
        return None;
    }
    let bin = match (op, negated) {
        (CompareOp::Lt, false) | (CompareOp::Ge, true) => BinOp::Lt,
        (CompareOp::Le, false) | (CompareOp::Gt, true) => BinOp::Le,
        (CompareOp::Gt, false) | (CompareOp::Le, true) => BinOp::Gt,
        (CompareOp::Ge, false) | (CompareOp::Lt, true) => BinOp::Ge,
    };
    Some(Expr::Binary {
        op: bin,
        lhs: Box::new(Expr::Ident(column.clone())),
        rhs: Box::new(Expr::String(value.clone())),
    })
}

/// 数値列 × 文字列リテラルの書き換え 1 葉あたりの式ノード局所予算。`IN`／`NOT IN` は
/// 要素数が `MAX_IN_LIST_ITEMS` 以下に有界で、`NOT IN` 要素は `Or(<, >)`（束縛後
/// 約 2 比較 × 4 ノード）へ展開される。その最大値に余裕を持たせた固定上限で、
/// 無制限確保にはならない。
const REWRITE_NODE_BUDGET: usize = crate::declarative_filter::MAX_IN_LIST_ITEMS * 16 + 64;

/// 数値列（INTEGER／BIGINT／REAL／DOUBLE）と文字列リテラルの宣言的な葉（`=`・範囲比較・
/// `IN`・`BETWEEN`、およびその `NOT`）を、式レーンの比較（`Expression`）へ書き換える
/// （Issue #1408・SQL-24・ERR-2・ERR-6）。PostgreSQL は型の付いていない文字列リテラルを
/// 相手列の型として解釈するため、解釈は式束縛（`udf_call::bind_unknown_literal_against`）に
/// 任せ、右辺は `Expr::String` のまま残す——これで数値リテラル形（`qty > 1`）と同じ
/// 束縛・評価・二次索引分類を通り、結果が構成上一致する。`NOT` は書き換え後の連言を
/// [`crate::sql::where_negation::negate_conjunction`] へ通す（否定実装は 1 つに保つ）。
///
/// 対象外の述語・列型は `Ok(None)`（従来の宣言的経路へ委ねる）。`Equality` を書き換えた場合も
/// `equality_ordinal` を進める（Prepared の Describe 用ダミーフラグ序数を保つため）。
/// ダミー値（`dummy_equality_flags` が立つ位置）は解釈できないので `0` を仮置きする。
/// `bind_where_predicates_recursive` の WHERE 文脈（`allow_text_range_rewrite == true`）
/// からのみ呼ばれる。
fn numeric_column_string_leaf_as_predicates(
    predicate: &WherePredicate,
    schema: &TableSchema,
    node_budget: &mut usize,
    equality_ordinal: &mut usize,
    dummy_equality_flags: &[bool],
) -> Result<Option<Vec<WherePredicate>>, SqlSurfaceError> {
    use crate::sql::allowlist::CompareOp;
    use crate::sql::udf_call::BinOp;
    let (leaf, negated) = match predicate {
        WherePredicate::Not(inner) => (inner.as_ref(), true),
        other => (other, false),
    };
    let column = match leaf {
        WherePredicate::Equality { column, .. }
        | WherePredicate::Compare { column, .. }
        | WherePredicate::InList { column, .. }
        | WherePredicate::Between { column, .. } => column,
        _ => return Ok(None),
    };
    let is_numeric = schema.columns.iter().any(|c| {
        &c.name == column
            && matches!(
                c.ty,
                ColumnType::SmallInt
                    | ColumnType::Integer
                    | ColumnType::BigInt
                    | ColumnType::Real
                    | ColumnType::Double
            )
    });
    // 疑似列 `id`（スキーマに実カラム `id` が無い場合のみ。実カラム優先は
    // `udf_call::bind_expr_in`・投影束縛と同じ。Issue #1431・SQL-24）は wire 型が
    // `numeric` で、束縛段が `IdRef` として数値リテラル形と同じ文法で解釈する。
    let is_pseudo_id =
        column == "id" && schema.has_pseudo_id() && !schema.columns.iter().any(|c| c.name == "id");
    if !is_numeric && !is_pseudo_id {
        return Ok(None);
    }
    let cmp = |op: BinOp, value: &str| {
        WherePredicate::Expression(Expr::Binary {
            op,
            lhs: Box::new(Expr::Ident(column.clone())),
            rhs: Box::new(Expr::String(value.to_string())),
        })
    };
    let conjunction = match leaf {
        WherePredicate::Equality { value, .. } => {
            let skip = dummy_equality_flags
                .get(*equality_ordinal)
                .copied()
                .unwrap_or(false);
            *equality_ordinal += 1;
            if skip {
                vec![WherePredicate::Expression(Expr::Binary {
                    op: BinOp::Eq,
                    lhs: Box::new(Expr::Ident(column.clone())),
                    rhs: Box::new(Expr::Number("0".to_string())),
                })]
            } else {
                vec![cmp(BinOp::Eq, value)]
            }
        }
        WherePredicate::Compare { op, value, .. } => {
            let bin = match op {
                CompareOp::Lt => BinOp::Lt,
                CompareOp::Le => BinOp::Le,
                CompareOp::Gt => BinOp::Gt,
                CompareOp::Ge => BinOp::Ge,
            };
            // Issue #2430: ダミー値（`$n` 由来）は解釈できないので `0` を仮置きする。
            if take_dummy_flag(equality_ordinal, dummy_equality_flags) {
                vec![WherePredicate::Expression(Expr::Binary {
                    op: bin,
                    lhs: Box::new(Expr::Ident(column.clone())),
                    rhs: Box::new(Expr::Number("0".to_string())),
                })]
            } else {
                vec![cmp(bin, value)]
            }
        }
        WherePredicate::InList { values, .. } => match values.as_slice() {
            [] => return Ok(None),
            [only] => vec![cmp(BinOp::Eq, only)],
            many => vec![WherePredicate::Or(
                many.iter().map(|v| vec![cmp(BinOp::Eq, v)]).collect(),
            )],
        },
        WherePredicate::Between { low, high, .. } => {
            if take_dummy_flag(equality_ordinal, dummy_equality_flags) {
                let zero = |op: BinOp| {
                    WherePredicate::Expression(Expr::Binary {
                        op,
                        lhs: Box::new(Expr::Ident(column.clone())),
                        rhs: Box::new(Expr::Number("0".to_string())),
                    })
                };
                vec![zero(BinOp::Ge), zero(BinOp::Le)]
            } else {
                vec![cmp(BinOp::Ge, low), cmp(BinOp::Le, high)]
            }
        }
        _ => return Ok(None),
    };
    if negated {
        Ok(Some(crate::sql::where_negation::negate_conjunction(
            conjunction,
            node_budget,
        )?))
    } else {
        Ok(Some(conjunction))
    }
}

/// BOOLEAN 列 × 文字列リテラルの範囲比較・`IN`・`BETWEEN`（およびその `NOT`）を、
/// 宣言的経路が既に扱える葉（`BoolEquality`／`IsNull`／常に偽の `Or`）へ書き換える
/// （Issue #1431・SQL-24・ERR-2）。PostgreSQL の BOOLEAN 順序 `false < true` で非 NULL 値の
/// 許容集合を計算し、`NOT` は非 NULL 上の補集合とする（NULL 行は否定前後とも UNKNOWN で
/// 除外されるため三値論理でも正しい）。各リテラルは `parse_pg_bool` で解釈し、
/// 解釈できなければ `22P02`（メッセージにリテラル本文を含めない）。
/// `bind_where_predicates_recursive` の WHERE 文脈（`allow_text_range_rewrite == true`）
/// からのみ呼ばれる。BOOLEAN 以外の列・対象外の葉は `Ok(None)`。
fn boolean_column_string_leaf_as_predicate(
    predicate: &WherePredicate,
    schema: &TableSchema,
) -> Result<Option<WherePredicate>, SqlSurfaceError> {
    use crate::sql::allowlist::CompareOp;
    let (leaf, negated) = match predicate {
        WherePredicate::Not(inner) => (inner.as_ref(), true),
        other => (other, false),
    };
    let column = match leaf {
        WherePredicate::Compare { column, .. }
        | WherePredicate::InList { column, .. }
        | WherePredicate::Between { column, .. } => column,
        _ => return Ok(None),
    };
    let is_boolean = schema
        .columns
        .iter()
        .any(|c| &c.name == column && matches!(c.ty, ColumnType::Boolean));
    if !is_boolean {
        return Ok(None);
    }
    let parse = |lit: &str| {
        crate::sql::params::parse_pg_bool(lit).ok_or_else(|| {
            SqlSurfaceError::invalid_text_representation("invalid input syntax for type boolean")
        })
    };
    // 許容集合 `[false が含まれるか, true が含まれるか]`。
    let mut allowed = [false, false];
    match leaf {
        WherePredicate::Compare { op, value, .. } => {
            let v = parse(value)?;
            for (idx, candidate) in [false, true].into_iter().enumerate() {
                let ord = candidate.cmp(&v);
                let keep = match op {
                    CompareOp::Lt => ord.is_lt(),
                    CompareOp::Le => ord.is_le(),
                    CompareOp::Gt => ord.is_gt(),
                    CompareOp::Ge => ord.is_ge(),
                };
                if let Some(slot) = allowed.get_mut(idx) {
                    *slot = keep;
                }
            }
        }
        WherePredicate::InList { values, .. } => {
            if values.is_empty() {
                return Ok(None);
            }
            for value in values {
                if let Some(slot) = allowed.get_mut(usize::from(parse(value)?)) {
                    *slot = true;
                }
            }
        }
        WherePredicate::Between { low, high, .. } => {
            let (lo, hi) = (parse(low)?, parse(high)?);
            for (idx, candidate) in [false, true].into_iter().enumerate() {
                if let Some(slot) = allowed.get_mut(idx) {
                    *slot = candidate >= lo && candidate <= hi;
                }
            }
        }
        _ => return Ok(None),
    }
    if negated {
        let [f, t] = allowed;
        allowed = [!f, !t];
    }
    let column = column.clone();
    Ok(Some(match allowed {
        [false, false] => WherePredicate::Or(Vec::new()),
        [true, false] => WherePredicate::BoolEquality {
            column,
            value: false,
        },
        [false, true] => WherePredicate::BoolEquality {
            column,
            value: true,
        },
        [true, true] => WherePredicate::IsNull {
            column,
            negated: true,
        },
    }))
}

/// NUMERIC 列と裸の数値リテラルの単純比較（`col <op> n`／`n <op> col`、
/// `op` は `= < <= > >=`）を宣言的フィルタ（`compare_numeric_literal`）へ写す
/// （Issue #1430・SQL-24）。`bind_where_predicates_recursive` の式述語腕から呼ばれる。
/// 値の解釈は文字列リテラル形と同じ `numeric::parse_literal_exact` を通るため、
/// 値・エラーコードは `price = '1'` 形と一致する。列照合は `udf_call::bind_expr_in` と
/// 同じ名前完全一致。`equality_ordinal` は進めない（`sql::params` がこの形を Prepared の
/// 等価序数に数えないため、進めるとダミーフラグの序数がずれる）。
/// 対象外の形（算術・関数呼び出し・列同士など）は `None` を返し従来経路（`22000`）へ回す。
fn numeric_column_number_compare_as_filter(
    expr: &Expr,
    schema: &TableSchema,
) -> Option<DeclarativeFilter> {
    use crate::declarative_filter::CompareOp as Op;
    use crate::sql::udf_call::BinOp;
    let Expr::Binary { op, lhs, rhs } = expr else {
        return None;
    };
    let (col, number, flipped) = match (lhs.as_ref(), rhs.as_ref()) {
        (Expr::Ident(c), Expr::Number(n)) => (c, n, false),
        (Expr::Number(n), Expr::Ident(c)) => (c, n, true),
        _ => return None,
    };
    let cmp = match (op, flipped) {
        (BinOp::Eq, _) => Op::Eq,
        (BinOp::Lt, false) | (BinOp::Gt, true) => Op::Lt,
        (BinOp::Le, false) | (BinOp::Ge, true) => Op::Le,
        (BinOp::Gt, false) | (BinOp::Lt, true) => Op::Gt,
        (BinOp::Ge, false) | (BinOp::Le, true) => Op::Ge,
        _ => return None,
    };
    let is_numeric = schema
        .columns
        .iter()
        .any(|c| &c.name == col && matches!(c.ty, ColumnType::Numeric { .. }));
    is_numeric.then(|| DeclarativeFilter::compare_numeric_literal(col.clone(), cmp, number.clone()))
}

/// `[Expression(l < r)] OR [Expression(l > r)]`（`a <> b` の脱糖形）が配列どうしの比較なら、
/// 等値の否定 `ArrayCmpOp::Ne` の束縛式へ畳む。配列でなければ `None`（予算は消費しない。
/// 呼び出し元が従来どおり各分岐を束縛する）。`where_negation` が `Eq` を `Lt`／`Gt` の
/// 2 分岐へ展開する形に対応する（TABLE-35・Issue #1603）。
fn bind_array_inequality_pair(
    branches: &[Vec<WherePredicate>],
    schema: &TableSchema,
    udfs: &crate::sql::udf_call::UdfRegistry,
    node_budget: &mut usize,
    arith: crate::sql::udf_call::ExprArith,
) -> Option<crate::sql::udf_call::BoundExpr> {
    use crate::sql::udf_call::{ArrayCmpOp, BinOp, BoundExpr};
    let [first, second] = branches else {
        return None;
    };
    let (
        [WherePredicate::Expression(Expr::Binary {
            op: BinOp::Lt,
            lhs: l1,
            rhs: r1,
        })],
        [WherePredicate::Expression(Expr::Binary {
            op: BinOp::Gt,
            lhs: l2,
            rhs: r2,
        })],
    ) = (first.as_slice(), second.as_slice())
    else {
        return None;
    };
    if l1 != l2 || r1 != r2 {
        return None;
    }
    let eq = Expr::Binary {
        op: BinOp::Eq,
        lhs: l1.clone(),
        rhs: r1.clone(),
    };
    let mut probe = *node_budget;
    let (bound, _) =
        crate::sql::udf_call::bind_expr_with_arith(&eq, schema, udfs, &mut probe, arith).ok()?;
    match bound {
        BoundExpr::ArrayCompare {
            op: ArrayCmpOp::Eq,
            elem,
            lhs,
            rhs,
        } => {
            *node_budget = probe;
            Some(BoundExpr::ArrayCompare {
                op: ArrayCmpOp::Ne,
                elem,
                lhs,
                rhs,
            })
        }
        _ => None,
    }
}

/// AND 列の中の `Expression(l >= r)` と `Expression(l <= r)`（同一の両辺）の組が配列どうしの
/// 比較なら、等値の束縛式 `ArrayCmpOp::Eq` へ畳む。`NOT (a <> b)` は `where_negation` が
/// `a < b OR a > b` を否定して `a >= b AND a <= b` へ変えるため、順序比較を持たない要素型
/// （jsonb）で拒否されないよう、括弧なしの `NOT a <> b`（専用処理）と結果を一致させる
/// （TABLE-35・Issue #1603）。畳んだ述語の添字を `folded` に記録し、束縛済み式を返す。
/// 配列でない組は触らず予算も消費しない。
fn fold_array_equality_range_pairs(
    predicates: &[WherePredicate],
    schema: &TableSchema,
    udfs: &crate::sql::udf_call::UdfRegistry,
    node_budget: &mut usize,
    arith: crate::sql::udf_call::ExprArith,
) -> (Vec<bool>, Vec<crate::sql::udf_call::BoundExpr>) {
    use crate::sql::udf_call::{ArrayCmpOp, BinOp, BoundExpr};
    let mut folded = vec![false; predicates.len()];
    let mut bound_eqs = Vec::new();
    for i in 0..predicates.len() {
        if folded[i] {
            continue;
        }
        let Some(WherePredicate::Expression(Expr::Binary {
            op: BinOp::Ge,
            lhs: l1,
            rhs: r1,
        })) = predicates.get(i)
        else {
            continue;
        };
        let partner = (0..predicates.len()).find(|&j| {
            j != i
                && !folded[j]
                && matches!(
                    predicates.get(j),
                    Some(WherePredicate::Expression(Expr::Binary {
                        op: BinOp::Le,
                        lhs: l2,
                        rhs: r2,
                    })) if l1 == l2 && r1 == r2
                )
        });
        let Some(j) = partner else {
            continue;
        };
        let eq = Expr::Binary {
            op: BinOp::Eq,
            lhs: l1.clone(),
            rhs: r1.clone(),
        };
        let mut probe = *node_budget;
        if let Ok((
            bound @ BoundExpr::ArrayCompare {
                op: ArrayCmpOp::Eq, ..
            },
            _,
        )) = crate::sql::udf_call::bind_expr_with_arith(&eq, schema, udfs, &mut probe, arith)
        {
            *node_budget = probe;
            bound_eqs.push(bound);
            folded[i] = true;
            folded[j] = true;
        }
    }
    (folded, bound_eqs)
}

/// [`bind_where_predicates`]・[`bind_check_predicates`] の再帰本体。トップレベルの
/// 述語列だけでなく、[`WherePredicate::Or`] の各分岐（`AND` 列）を束縛するためにも
/// 自分自身を再帰的に呼ぶ（TASK-208・SQL-24、Issue #912）。
// 再帰全体で共有する状態（序数・文単位の書き換え残量）を個別引数で運ぶため上限を超える。
#[allow(clippy::too_many_arguments)]
fn bind_where_predicates_recursive(
    where_predicates: &[WherePredicate],
    schema: &TableSchema,
    udfs: &crate::sql::udf_call::UdfRegistry,
    node_budget: &mut usize,
    dummy_equality_flags: &[bool],
    equality_ordinal: &mut usize,
    rewrite_total: &mut usize,
    context: PredicateContext,
) -> Result<BoundWherePredicates, SqlSurfaceError> {
    let allow_text_range_rewrite = context.rewrites_literal_compares();
    let arith = context.arith();
    // 行値比較（SQL-9・Issue #3256）: 束縛の前に既存の述語（比較葉・`Or`・連言）へ展開し、以降は
    // 通常の比較と同じ書き換え・束縛を通す（`sql::row_compare`）。`Or` 分岐は再帰でここへ戻る。
    // 展開で生成した述語は元テキストの等価述語として数えられていない（`sql::params` のダミーフラグは
    // 元トークン列の走査）ため、`equality_ordinal` を消費させず末尾で別カウンタ・空フラグで束縛する。
    let lowered;
    let mut generated: Vec<WherePredicate> = Vec::new();
    let where_predicates: &[WherePredicate] = if where_predicates.iter().any(|p| {
        matches!(
            p,
            WherePredicate::RowCompare { .. } | WherePredicate::Not(_)
        )
    }) {
        let (kept, produced) =
            crate::sql::row_compare::lower_top_level(where_predicates, node_budget)?;
        lowered = kept;
        generated = produced;
        &lowered
    } else {
        where_predicates
    };
    let mut declarative_filters = Vec::with_capacity(where_predicates.len());
    let mut filter_skip_enum_validation = Vec::with_capacity(where_predicates.len());
    let mut expr_filters = Vec::new();
    let mut rls_predicate_present = false;
    let mut or_filters = Vec::new();
    let (array_folded, array_eqs) =
        fold_array_equality_range_pairs(where_predicates, schema, udfs, node_budget, arith);
    expr_filters.extend(array_eqs);
    for (index, predicate) in where_predicates.iter().enumerate() {
        if array_folded.get(index).copied().unwrap_or(false) {
            continue;
        }
        // Issue #1431・SQL-24: BOOLEAN 列 × 文字列の範囲比較・`IN`・`BETWEEN` は
        // 述語をその場で宣言的に扱える葉へ差し替え、以降の既存経路へ流す
        // （WHERE 文脈限定。CHECK は従来どおり拒否）。
        let boolean_rewritten = if allow_text_range_rewrite {
            boolean_column_string_leaf_as_predicate(predicate, schema)?
        } else {
            None
        };
        // Issue #2430: 書き換えは `Compare`／`Between` を序数を持たない葉へ差し替えるため、
        // ここで 1 つ進めて `sql::params` のダミーフラグの序数を保つ。
        if boolean_rewritten.is_some() && is_flagged_range_leaf(predicate) {
            *equality_ordinal += 1;
        }
        let predicate = boolean_rewritten.as_ref().unwrap_or(predicate);
        // Issue #1183・SQL-24・SQL-26・TABLE-13 ポインタ: TEXT 列の範囲比較
        // （`<col> < 'lit'`、およびその `NOT`）は宣言的経路（レーン B）に TEXT の
        // 順序比較が無いため、AST（`WherePredicate`）を変えず束縛段で式レーンの
        // `Expr::Binary`（TEXT×TEXT のバイト順比較）へ振り替える。二次索引は使わず
        // 全走査へ縮退する（索引の有無で結果を変えない）。
        //
        // `CHECK` 文脈（`allow_text_range_rewrite == false`）では書き換えず従来どおり
        // 宣言的経路へ渡して `22000` で拒否する（fail-closed。CHECK の TEXT 範囲比較は
        // 永続化・再オープン時の再検証経路が未検証のため受理しない）。
        if let Some(expr) = allow_text_range_rewrite
            .then(|| text_range_compare_as_expr(predicate, schema))
            .flatten()
        {
            let (bound, _ty) = crate::sql::udf_call::bind_expr_with_arith(
                &expr,
                schema,
                udfs,
                node_budget,
                arith,
            )?;
            expr_filters.push(bound);
            // Issue #2430: 序数を持つ葉（`Compare`）を式へ差し替えたので 1 つ進める。
            *equality_ordinal += 1;
            continue;
        }
        // Issue #1408・SQL-24: 数値列 × 文字列リテラルの宣言的な葉は式レーンへ書き換える
        // （詳細は `numeric_column_string_leaf_as_predicates`）。書き換え結果は式述語・
        // `Or` だけで構成されるため、再帰束縛して式・`Or` 群のみを取り込む
        // （宣言的フィルタが現れたら不変条件違反として fail-closed の `Internal`）。
        if allow_text_range_rewrite {
            // 書き換えで膨らむ分（`NOT IN` は要素 1 つが `<`／`>` の 2 比較になる）は、
            // 共有予算（`MAX_EXPR_NODES`）へ全ノードを課金すると公開上限内の `NOT IN`
            // （256 要素）が `54000` になるため、
            // 共有予算には葉 1 つ分だけ課金する。一方、展開量は文全体でも有界にする必要が
            // あるので、`rewrite_total`（文単位・全 WHERE 葉で共有する固定上限
            // `REWRITE_NODE_BUDGET`）をそのまま書き換えの予算として消費させる
            // （複数の葉を並べても文全体の展開総量は 1 葉分の上限を超えない。fail-closed）。
            let mut rewrite_budget = *rewrite_total;
            if let Some(rewritten) = numeric_column_string_leaf_as_predicates(
                predicate,
                schema,
                &mut rewrite_budget,
                equality_ordinal,
                dummy_equality_flags,
            )? {
                *node_budget = node_budget.checked_sub(1).ok_or_else(|| {
                    SqlSurfaceError::payload_too_large("expression exceeds the allowed node count")
                })?;
                // 書き換え結果は式・`Or` のみで再書き換えは起きないため、内側の
                // 文単位残量は 0 とする（万一起きても予算超過で fail-closed）。
                let mut inner_rewrite_total = 0usize;
                let bind_result = bind_where_predicates_recursive(
                    &rewritten,
                    schema,
                    udfs,
                    &mut rewrite_budget,
                    dummy_equality_flags,
                    equality_ordinal,
                    &mut inner_rewrite_total,
                    context,
                );
                // 成否に関わらず消費分を文単位残量へ反映する。
                *rewrite_total = rewrite_budget;
                let (sub_metadata, sub_expr, _sub_rls, sub_or) = bind_result?;
                if !sub_metadata.is_empty() {
                    return Err(SqlSurfaceError::Internal {
                        detail: "numeric literal rewrite produced a declarative filter".to_string(),
                    });
                }
                expr_filters.extend(sub_expr);
                or_filters.extend(sub_or);
                continue;
            }
        }
        match predicate {
            WherePredicate::PredicateCall { .. } => {
                // allowlist が許可する述語呼び出し形は `visible()` のみ
                // （`is_allowed_where_predicate_name`）。名前の再検証はしない
                // （許可リスト層の責務。ここでは可観測性のためのフラグのみ立てる）。
                rls_predicate_present = true;
            }
            // SQL-54（Issue #1782）: 左辺が式の LIKE／ILIKE（および後置 `NOT`）は宣言的フィルタへ
            // 落とさず式レーンの残余述語（`BoundExpr::Like`）にする。索引候補にならないため全行評価
            // （SQL-54 (5)）。`Prefix` は `dummy_equality_flags` の序数を持たないので序数は進めない。
            WherePredicate::Prefix {
                lhs,
                pattern,
                case_insensitive,
            } if lhs.as_bare_column().is_none() => {
                expr_filters.push(crate::sql::udf_call::bind_like_predicate(
                    lhs,
                    pattern,
                    *case_insensitive,
                    false,
                    schema,
                    udfs,
                    node_budget,
                    arith,
                )?);
            }
            WherePredicate::Not(inner) if matches!(inner.as_ref(), WherePredicate::Prefix { lhs, .. } if lhs.as_bare_column().is_none()) => {
                if let WherePredicate::Prefix {
                    lhs,
                    pattern,
                    case_insensitive,
                } = inner.as_ref()
                {
                    expr_filters.push(crate::sql::udf_call::bind_like_predicate(
                        lhs,
                        pattern,
                        *case_insensitive,
                        true,
                        schema,
                        udfs,
                        node_budget,
                        arith,
                    )?);
                }
            }
            // 行値比較（SQL-9・Issue #3256）は関数先頭で `sql::row_compare` が既存の述語木へ展開済みで、
            // ここへは届かない。届いたら不変条件違反として fail-closed にする。
            WherePredicate::RowCompare { .. } => {
                return Err(SqlSurfaceError::Internal {
                    detail: "row comparison reached binding unlowered".to_string(),
                });
            }
            WherePredicate::Expression(expr) => {
                // Issue #1430・SQL-24: NUMERIC 列 × 裸の数値リテラルの単純比較は宣言的
                // レーン（`TypedCompare`）へ振り替える（WHERE 文脈限定。CHECK は従来どおり
                // 式レーンで `22000`）。
                if allow_text_range_rewrite {
                    if let Some(filter) = numeric_column_number_compare_as_filter(expr, schema) {
                        declarative_filters.push(filter);
                        filter_skip_enum_validation.push(false);
                        continue;
                    }
                }
                let (bound, ty) = crate::sql::udf_call::bind_expr_with_arith(
                    expr,
                    schema,
                    udfs,
                    node_budget,
                    arith,
                )?;
                if ty != crate::sql::udf_call::ExprType::Bool {
                    return Err(SqlSurfaceError::datatype_mismatch(
                        "WHERE expression must evaluate to a boolean (use a comparison)",
                    ));
                }
                expr_filters.push(bound);
            }
            // Issue #1352: 疑似列 `id` の厳密整数比較（`sql::subquery` が解決段で
            // 生成する内部専用の葉）。式述語と同じ `expr_filters` へ載せ、行 `id` を
            // `f64` へ写さず整数のまま比較する（`2^53` 超でも `22003` にならない）。
            // 式ノード予算は 1 ノードとして計上する（他の式述語と同じ上限を共有）。
            WherePredicate::IdCompare { op, value } => {
                *node_budget = node_budget.checked_sub(1).ok_or_else(|| {
                    SqlSurfaceError::payload_too_large("WHERE expression is too large")
                })?;
                expr_filters.push(crate::sql::udf_call::BoundExpr::IdCompare {
                    op: *op,
                    value: *value,
                });
            }
            // Issue #1842・SQL-61: 相関 `EXISTS` の外側の行ごとの判定（`sql::subquery` が解決段で
            // 生成する内部専用の葉）。式述語と同じ `expr_filters` へ載せ、外側の行スカラーと `id` から
            // 常に真偽を返す。索引化できない式述語のため走査経路は全走査へ縮退する。
            WherePredicate::CorrelatedExists(probe) => {
                *node_budget = node_budget.checked_sub(1).ok_or_else(|| {
                    SqlSurfaceError::payload_too_large("WHERE expression is too large")
                })?;
                expr_filters.push(crate::sql::udf_call::BoundExpr::CorrelatedExists(
                    probe.clone(),
                ));
            }
            WherePredicate::Or(branches) => {
                // 配列の `<>`／`NOT a = b` は `where_negation` が `a < b OR a > b` へ脱糖するが、
                // 順序比較を持たない要素型（jsonb）で拒否されないよう、等値の否定
                // （`ArrayCmpOp::Ne`）の単一述語へ戻す（TABLE-35・Issue #1603）。
                if let Some(ne) =
                    bind_array_inequality_pair(branches, schema, udfs, node_budget, arith)
                {
                    expr_filters.push(ne);
                    continue;
                }
                // TASK-208・SQL-24（Issue #912）: 各分岐を自分自身へ再帰的に
                // 束縛する。`equality_ordinal` は再帰全体で共有するカウンタを
                // そのまま渡し（ソース出現順＝深さ優先・左から右で数える契約）、
                // `node_budget` も共有する（式の総ノード数上限は述語ツリー全体
                // で 1 つ。`udf_call::MAX_EXPR_NODES` の既存契約を変えない）。
                let mut bound_branches = Vec::with_capacity(branches.len());
                for branch in branches {
                    let (branch_metadata, branch_expr, _branch_rls, branch_or) =
                        bind_where_predicates_recursive(
                            branch,
                            schema,
                            udfs,
                            node_budget,
                            dummy_equality_flags,
                            equality_ordinal,
                            rewrite_total,
                            context,
                        )?;
                    bound_branches.push(crate::sql::where_tree::BoundConjunction::new(
                        branch_metadata,
                        branch_expr,
                        branch_or,
                    ));
                }
                or_filters.push(crate::sql::where_tree::BoundOrGroup::new(bound_branches));
            }
            // Issue #927・SQL-29 (a)・TASK-213: サブクエリは束縛（本関数）の
            // **前**に `sql::subquery::resolve_where_predicates` が同じ
            // `PolicyContext` で内側を実行し、具体的な `WherePredicate`
            // （`Or`／`Equality` 等）へ書き換える契約（`core.rs` の
            // `Statement::Scan`/`Statement::Aggregate` 実行アームのみが解決する。
            // `sql::where_tree`／本関数は変更しない＝第 2 の評価器を作らない）。
            // それ以外の経路（ランキング付き検索 SELECT・`EXPLAIN`・カーソル・
            // `COPY`・CHECK・ビュー本体・述語形 `UPDATE`/`DELETE`）は解決を
            // 経由せずここへ到達しうるため、未解決のまま束縛に届いた場合は
            // 一律 `42601` で拒否する（fail-closed。構文段の
            // `Parser::require_subquery_depth` と二重にゲートする）。
            // Issue #1750・SQL-53: 述語形 `UPDATE`/`DELETE` は構文段が受理するようになったが、
            // 内側 SELECT の解決は #1751 まで未結線のため、この腕が fail-closed に止める。
            WherePredicate::InSubquery { .. }
            | WherePredicate::Exists { .. }
            | WherePredicate::ScalarSubqueryCompare { .. }
            | WherePredicate::QuantifiedSubqueryCompare { .. } => {
                return Err(SqlSurfaceError::unsupported(
                    "subquery is not supported for this statement shape",
                ));
            }
            // `NOT IN (SELECT ...)`／`NOT EXISTS (SELECT ...)`（Issue #1191）も
            // 解決を経由しないまま届いたら同じく拒否する（`declarative_leaf_to_filter`
            // へ渡して `Internal` にしない。fail-closed）。
            WherePredicate::Not(inner)
                if matches!(
                    inner.as_ref(),
                    WherePredicate::InSubquery { .. }
                        | WherePredicate::Exists { .. }
                        | WherePredicate::ScalarSubqueryCompare { .. }
                        | WherePredicate::QuantifiedSubqueryCompare { .. }
                ) =>
            {
                return Err(SqlSurfaceError::unsupported(
                    "subquery is not supported for this statement shape",
                ));
            }
            // SQL-24（TASK-208 ポインタ）: 等価・前方一致・BOOLEAN 系・範囲比較・
            // `IN`・`BETWEEN`・`IS [NOT] NULL`・`NOT` はいずれも
            // [`declarative_filter::DeclarativeFilter`] へ写像できる葉
            // （`declarative_leaf_to_filter` に集約）。
            _ => {
                let (filter, skip) = declarative_leaf_to_filter(
                    predicate,
                    schema,
                    equality_ordinal,
                    dummy_equality_flags,
                )?;
                declarative_filters.push(filter);
                filter_skip_enum_validation.push(skip);
            }
        }
    }
    let mut metadata_filters = declarative_filter::bind_all_for_describe(
        &declarative_filters,
        schema,
        &filter_skip_enum_validation,
    )?;
    if !generated.is_empty() {
        let mut gen_ordinal = 0usize;
        let (gen_meta, gen_expr, gen_rls, gen_or) = bind_where_predicates_recursive(
            &generated,
            schema,
            udfs,
            node_budget,
            &[],
            &mut gen_ordinal,
            rewrite_total,
            context,
        )?;
        // 展開葉は別呼び出しで束縛するため `bind_all_for_describe` の件数検査は各呼び出し単位になる。
        // 合算が `MAX_METADATA_FILTERS` を超えるなら結合前に `54000` で拒否する（無制限 `Vec` 成長の
        // DoS 防止・fail-closed）。
        declarative_filter::check_filter_count(
            metadata_filters.len().saturating_add(gen_meta.len()),
        )?;
        metadata_filters.extend(gen_meta);
        expr_filters.extend(gen_expr);
        or_filters.extend(gen_or);
        // 生成葉の `visible()` の有無も取りこぼさない（Issue #3257。捨てると可視性の絞り込みが
        // 呼び出し元へ伝わらない fail-open の芽になる）。
        rls_predicate_present |= gen_rls;
    }
    Ok((
        metadata_filters,
        expr_filters,
        rls_predicate_present,
        or_filters,
    ))
}

pub fn bind(
    stmt: &ValidatedStatement,
    schema: &TableSchema,
) -> Result<BoundStatement, SqlSurfaceError> {
    bind_with_session(stmt, schema, None)
}

/// 検索 `SELECT`（`ORDER BY`／`USING PLAN` いずれの経路も含む）の `LIMIT`
/// 生値 `raw` を検証し、`1..=`[`crate::core::MAX_SEARCH_K`] の範囲内であることを
/// 確認した `usize` を返す（`bind_in_session`・`crate::sql::using_plan::
/// bind_expansion`・`core.rs::EngineCore::execute_sql_in_session` の `USING PLAN`
/// 分岐が同一の検証ロジック・エラー文言・`wire_code`（`22000`）を共有する
/// 単一実装。`core.rs` 側は `plan_using_plan_expansion`〔辞書スナップショット
/// 構築・LLM クエリ展開・再埋め込み〕という高コスト I/O より前に本関数を呼び、
/// `bind_expansion` 側の呼び出しは多層防御として残す。高コスト処理の後段でのみ
/// 検証すると、`LIMIT 0`／`LIMIT 4294967295` のような必ず拒否される入力でも
/// untrusted 入力によるリソース増幅を許してしまう）。
///
/// Issue #763（TASK-175・NOSQL-2）で `pub(crate)` から `pub` へ昇格した。
/// NoSQL 表層（`wire-server::http::query::search`）の `search.limit` 束縛も
/// SQL 表層と同一の範囲検証・`wire_code`（`22000`）を共有するため
/// （第 2 の実行器を作らない方針）。TASK-186・NOSQL-3（Issue #766）の `scan`
/// 写像（`http::query::scan`）も同一ロジックを再利用する（第 2 の実装を
/// 作らない）。
pub fn validate_search_limit(raw: u32) -> Result<usize, SqlSurfaceError> {
    validate_search_limit_with(raw, &crate::result_limits::ResultLimits::default())
}

/// [`validate_search_limit`] の設定値付き版（Issue #1555・SQL-34）。範囲上限は
/// `limits.max_result_rows()`（起動時 CLI `--max-result-rows`。既定は従来の 10,000）。
/// 下限（`LIMIT 0` 拒否）・エラー分類（`22000`）は既定版と同一で、メッセージの範囲表示だけが
/// 設定値に追随する。`EngineCore` の束縛経路と NoSQL 表層（`limit`）が共有する単一実装。
/// `LIMIT` の生値が下限（1）を下回るか（`LIMIT 0` は拒否）。上限は設定値依存のため含めない。
/// [`validate_search_limit_with`] と、`sql::subquery::inner_statement_shape_accepted`（カタログ・設定に依存しない
/// 純粋な判定）が共有する。
pub(crate) fn search_limit_below_minimum(raw: u32) -> bool {
    raw == 0
}

pub fn validate_search_limit_with(
    raw: u32,
    limits: &crate::result_limits::ResultLimits,
) -> Result<usize, SqlSurfaceError> {
    let limit = usize::try_from(raw)
        .map_err(|_| SqlSurfaceError::invalid_input(format!("malformed LIMIT value: {raw}")))?;
    let max = limits.max_result_rows();
    if search_limit_below_minimum(raw) || limit > max {
        return Err(SqlSurfaceError::invalid_input(format!(
            "LIMIT {limit} out of range (must be 1..={max})"
        )));
    }
    Ok(limit)
}

/// 広域取得・`GROUP BY` 集計の `OFFSET` 生値 `raw` を検証し、`0..=`
/// [`crate::core::MAX_SEARCH_K`] の範囲内であることを確認した `usize` を返す
/// （Issue #916・SQL-25 (b)・TASK-209）。`validate_search_limit` と異なり `0`
/// （no-op）を受理する。上限は LIMIT と同じ `MAX_SEARCH_K` を流用する
/// （GROUP BY 側の `MAX_GROUPS` とは独立。現行値はどちらも 10,000 だが、意味論的には
/// 「可視かつ WHERE 一致の行数」に対する上限であり `MAX_GROUPS`〔グループ数上限〕とは
/// 別軸のため）。`pub` にして NoSQL 表層の `offset` 写像（TASK-224・NOSQL-15）からも
/// 再利用できるようにする（第 2 の実装を作らない方針、`validate_search_limit` と
/// 同じ理由）。
pub fn validate_search_offset(raw: u32) -> Result<usize, SqlSurfaceError> {
    let offset = usize::try_from(raw)
        .map_err(|_| SqlSurfaceError::invalid_input(format!("malformed OFFSET value: {raw}")))?;
    if offset > crate::core::MAX_SEARCH_K {
        return Err(SqlSurfaceError::invalid_input(format!(
            "OFFSET {offset} out of range (must be 0..={})",
            crate::core::MAX_SEARCH_K
        )));
    }
    Ok(offset)
}

/// ベクトル順位付け検索の `LIMIT` と `OFFSET` を併せて検証し `(limit, offset)` を返す
/// （Issue #2008・SQL-33 (8)）。Execute（[`bind_in_session_with_limits`]）と Describe
/// （[`bind_projection_for_describe`]）が共有する単一実装で、エラー分類をそろえる。
///
/// 検証順は `LIMIT`（`22000`）、`OFFSET` の範囲（`22000`）、合計（`54000`）。合計
/// `limit + offset` は検索の取得件数になるため、`checked_add` で溢れを検出し結果行数上限
/// （`--max-result-rows`）を超えたら fail-closed で `54000` にする。判定は入力と設定値だけで
/// 決まり、可視件数には依存しない。
pub(crate) fn validate_search_limit_offset_with(
    limit_raw: u32,
    offset_raw: u32,
    limits: &crate::result_limits::ResultLimits,
) -> Result<(usize, usize), SqlSurfaceError> {
    let limit = validate_search_limit_with(limit_raw, limits)?;
    let offset = validate_search_offset(offset_raw)?;
    match limit.checked_add(offset) {
        Some(total) if total <= limits.max_result_rows() => Ok((limit, offset)),
        _ => Err(SqlSurfaceError::payload_too_large(
            "LIMIT plus OFFSET exceeds the result row limit",
        )),
    }
}

/// [`ValidatedStatement`] を `schema` と `session_mode`（呼び出し元の
/// [`crate::sql::mode::SessionState::search_mode`]）と照合して [`BoundStatement`] へ
/// 束縛する（TASK-161 の公開 API）。UDF レジストリを持たないエントリポイント向けの
/// 後方互換 API で、[`bind_in_session`]（TASK-79）へ空レジストリで委譲する。
pub fn bind_with_session(
    stmt: &ValidatedStatement,
    schema: &TableSchema,
    session_mode: Option<SearchMode>,
) -> Result<BoundStatement, SqlSurfaceError> {
    bind_in_session(
        stmt,
        schema,
        session_mode,
        &crate::sql::udf_call::UdfRegistry::default(),
    )
}

/// [`ValidatedStatement`] を `schema`・`session_mode`・UDF レジストリ `udfs`
/// （呼び出し元の [`crate::sql::mode::SessionState::udfs`]）と照合して
/// [`BoundStatement`] へ束縛する（TASK-79・SQL-9 の公開 API。TASK-161 の
/// `bind_with_session` を UDF 呼び出しの束縛（結果列・`WHERE` 式述語）へ拡張した
/// もの）。`stmt.search_mode`（クエリ句 `USING MODE` の生リテラル）を
/// [`SearchMode::parse_literal`] で検証し、`session_mode` とあわせて
/// [`mode::resolve_mode`] で優先順位解決する（クエリ句 > セッション変数 > 既定）。
/// クエリ句のリテラルが `recall`／`precision` 以外の場合は
/// [`SqlSurfaceError::InvalidInput`]（`22000`。構文上受理された値が不正）で
/// fail-closed に拒否し、黙って既定モードへ落とさない。
pub fn bind_in_session(
    stmt: &ValidatedStatement,
    schema: &TableSchema,
    session_mode: Option<SearchMode>,
    udfs: &crate::sql::udf_call::UdfRegistry,
) -> Result<BoundStatement, SqlSurfaceError> {
    bind_in_session_with_limits(
        stmt,
        schema,
        session_mode,
        udfs,
        &crate::result_limits::ResultLimits::default(),
    )
}

/// [`bind_in_session`] の `LIMIT` 範囲設定付き版（Issue #1555・SQL-34）。
/// `EngineCore` が自身の [`crate::result_limits::ResultLimits`] を渡して呼ぶ。
pub(crate) fn bind_in_session_with_limits(
    stmt: &ValidatedStatement,
    schema: &TableSchema,
    session_mode: Option<SearchMode>,
    udfs: &crate::sql::udf_call::UdfRegistry,
    result_limits: &crate::result_limits::ResultLimits,
) -> Result<BoundStatement, SqlSurfaceError> {
    bind_in_session_with_policy(
        stmt,
        schema,
        session_mode,
        udfs,
        result_limits,
        DenseColumnPolicy::VectorOnly,
    )
}

/// `HALFVEC` 列への距離演算子形 kNN を ANN 経路（HNSW）向けに束縛する（Issue #2016・TABLE-46）。
/// `core.rs::halfvec_ann_route`（形の判定は `halfvec_knn::halfvec_ann_shape`）が真と決めた文だけが
/// 呼ぶ。dense 列として
/// `HALFVEC` を認めるのは距離形 `ORDER BY` だけで、ハイブリッド形は従来どおり `0A000` のまま。
pub(crate) fn bind_halfvec_ann(
    stmt: &ValidatedStatement,
    schema: &TableSchema,
    session_mode: Option<SearchMode>,
    udfs: &crate::sql::udf_call::UdfRegistry,
    result_limits: &crate::result_limits::ResultLimits,
) -> Result<BoundStatement, SqlSurfaceError> {
    bind_in_session_with_policy(
        stmt,
        schema,
        session_mode,
        udfs,
        result_limits,
        DenseColumnPolicy::HalfVecForAnn,
    )
}

/// 距離形 `ORDER BY` の dense 列として認める列型（Issue #2016）。既定の `VectorOnly` は従来どおり
/// `VECTOR` 列だけで、`HalfVecForAnn` は ANN 経路の束縛（[`bind_halfvec_ann`]）だけが明示的に渡す。
/// 全体を `HALFVEC` 対応にするとハイブリッド・`USING PLAN` 等が黙って開く（fail-open）ため、
/// 方針は引数で運ぶ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DenseColumnPolicy {
    /// `VECTOR` 列のみ（従来）。
    VectorOnly,
    /// `HALFVEC` 列を距離形 `ORDER BY` の dense 列として認める（ANN 経路専用）。
    HalfVecForAnn,
}

fn bind_in_session_with_policy(
    stmt: &ValidatedStatement,
    schema: &TableSchema,
    session_mode: Option<SearchMode>,
    udfs: &crate::sql::udf_call::UdfRegistry,
    result_limits: &crate::result_limits::ResultLimits,
    policy: DenseColumnPolicy,
) -> Result<BoundStatement, SqlSurfaceError> {
    let query_mode = match &stmt.search_mode {
        Some(literal) => Some(SearchMode::parse_literal(literal)?),
        None => None,
    };
    let resolved_mode = mode::resolve_mode(query_mode, session_mode);

    // TASK-79・SQL-9: 1 つの `SELECT` 文（結果列＋`WHERE` の全式項目）で共有する
    // インライン展開後ノード数の予算（[`crate::sql::udf_call::MAX_EXPR_NODES`]）。
    // 多段 UDF 呼び出しによる展開後の指数的膨張を、文単位で歯止めする
    // （security.md「不安全な設計｜無制限リソース確保（DoS）」対応）。
    let mut node_budget = crate::sql::udf_call::MAX_EXPR_NODES;

    let projection = bind_projection_with_literals(
        &stmt.projection,
        schema,
        udfs,
        &mut node_budget,
        &LiteralSkip::NONE,
        order_by_is_hybrid(&stmt.order_by),
    )?;

    let distance_binds_before = crate::sql::udf_call::distance_bind_count();
    let (metadata_filters, expr_filters, rls_predicate_present, or_filters) =
        bind_where_predicates(&stmt.where_predicates, schema, udfs, &mut node_budget, &[])?;
    let has_distance_predicate =
        crate::sql::udf_call::distance_bind_count() != distance_binds_before;

    let ranking = bind_ranking(&stmt.order_by, schema, true, policy)?;
    check_distance_direction(
        stmt.distance_descending,
        &stmt.order_by,
        Some(resolved_mode.mode()),
    )?;
    check_distance_kind(stmt.distance_kind, &stmt.order_by)?;
    check_precision_distance_kind(stmt.distance_kind, Some(resolved_mode.mode()))?;
    check_projected_distance(&projection, &ranking, stmt.distance_kind, &|_| true)?;
    check_hybrid_detail(&projection, &ranking)?;

    check_limit_omission(stmt.limit_implicit, Some(resolved_mode.mode()))?;
    let (limit, offset, result_cap) = bind_limit_and_offset(stmt, result_limits)?;
    // SEARCH-13・Issue #2120: `window` は `LIMIT + OFFSET` 以上・`--max-result-rows` 以下
    // （範囲外は `22000`。クランプしない）。
    crate::sql::hybrid_tuning::check_window(
        &ranking,
        offset.saturating_add(limit),
        result_cap,
        result_limits.max_result_rows(),
        resolved_mode.mode(),
    )?;
    // Issue #2121: `k1`／`b` も束縛段で検証する（EXPLAIN も実行と同じ 22000。疎索引の有無に依らない）。
    crate::sql::hybrid_tuning::check_bm25_args(&ranking)?;

    // SQL-74 (2)・Issue #2036: 距離述語を含む文は `HINT ORDER` が DISTANCE を先にしても SCALAR を
    // 先（事前フィルタ）に倒す。距離述語を DISTANCE 段の後の事後フィルタにすると、上位 k 件が
    // 述語で間引かれて `LIMIT` に満たない取りこぼしが起きるため、述語を満たす行だけを候補にして
    // から検索する（結果は厳密に評価した場合と一致する）。実行（`exec`）・EXPLAIN とも
    // `bound.evaluation_order` だけを見るので、ここで 1 回だけ決めれば両者が一致する。
    // Issue #2242: `LIMIT` 省略（厳密全走査）でも同様に SCALAR 先へ倒す。DISTANCE 先行だと
    // 「近い順 cap+1 件 → 事後フィルタ」になり、WHERE に合う行が上限を超えていても黙って
    // 少なく返す（fail-open）ため。結果は厳密全走査なので評価順で意味は変わらない。
    let evaluation_order = if has_distance_predicate || result_cap.is_some() {
        EvaluationOrder::DEFAULT
    } else {
        stmt.evaluation_order
    };

    // Issue #353: `expr_filters` を束縛時に 1 回だけステップ列コンパイルする
    // （行ループでの再帰評価をなくす）。`expr_filters` と要素数・評価順が
    // 1 対 1 対応するよう順序を保って構築する。
    let expr_filter_programs = expr_filters
        .iter()
        .map(crate::sql::expr_program::ExprProgram::compile)
        .collect();

    Ok(BoundStatement {
        table: stmt.table_name.clone(),
        projection,
        metadata_filters,
        rls_predicate_present,
        expr_filters,
        expr_filter_programs,
        or_filters,
        ranking,
        limit,
        offset,
        mode: resolved_mode,
        evaluation_order,
        distance_descending: stmt.distance_descending,
        distance_kind: stmt.distance_kind,
        result_cap,
        dense_source: match policy {
            DenseColumnPolicy::VectorOnly => crate::arena::DenseSource::EmbeddingSlot,
            DenseColumnPolicy::HalfVecForAnn => crate::arena::DenseSource::HalfVecColumn,
        },
        hybrid_text_syntax: crate::sql::hybrid_tuning::HybridTextSyntax::default(),
    })
}

/// 距離順 SELECT の `LIMIT`／`OFFSET` を束縛し `(limit, offset, result_cap)` を返す
/// （Issue #2242）。`LIMIT` 省略（[`ValidatedStatement::limit_implicit`]）は範囲検証せず、
/// 取得上限を `offset + cap + 1` に置いて実行段が超過を `54000` にする。`offset + cap + 1` は
/// `checked_add` で計算し、溢れたら `Internal`（fail-closed）。明示 `LIMIT` は従来契約のまま。
fn bind_limit_and_offset(
    stmt: &ValidatedStatement,
    result_limits: &crate::result_limits::ResultLimits,
) -> Result<(usize, usize, Option<usize>), SqlSurfaceError> {
    if !stmt.limit_implicit {
        let (limit, offset) =
            validate_search_limit_offset_with(stmt.limit, stmt.offset, result_limits)?;
        return Ok((limit, offset, None));
    }
    let offset = validate_search_offset(stmt.offset)?;
    let cap = result_limits.max_result_rows();
    let overflow = || SqlSurfaceError::Internal {
        detail: "result row limit overflows the fetch bound".to_string(),
    };
    let limit = cap.checked_add(1).ok_or_else(overflow)?;
    offset.checked_add(limit).ok_or_else(overflow)?;
    Ok((limit, offset, Some(cap)))
}

/// Describe（拡張クエリプロトコルの 'D' 種別 S。値未確定でも呼べる。
/// `core.rs::EngineCore::describe_parsed_in_session`）専用: [`bind_in_session`] と同じ検証
/// （`USING MODE` リテラル・投影列・`WHERE` 式）を行い、結果列（[`ProjectedColumn`]）だけを返す。
/// 結果列は投影列にのみ依存するため、`ORDER BY` のベクトルリテラルの実パース有無は返す列を変えない。
///
/// `skip` が [`LiteralSkip::NONE`]（実リテラルを持つ通常の Describe）の場合は [`bind_in_session`] と
/// 同じくベクトルリテラルを実パースする（[`parse_vector_literal`] による形式・次元・非有限値・64 KiB 上限）。
/// `EngineCore::describe_prepared_in_session`（WIRE-12）が `$n` 由来のリテラルに印を付けた場合に限り、
/// 構造検証（対象列がテーブルの `VECTOR` 列であること）だけに留める。Parse 時点では全 `$n` が固定ダミー値
/// （`sql::params::substitute_dummy`）に置換されており、実パースすると Describe（Bind 前）が常に `22000` で
/// 失敗するため。実リテラルでは省略せず、検証が Execute まで遅延して既存のエラー契約が壊れることを防ぐ。
///
/// `dummy_equality_flags` は [`bind_where_predicates`] へそのまま渡す（同関数のドキュメント参照）。
pub(crate) fn bind_projection_for_describe(
    stmt: &ValidatedStatement,
    schema: &TableSchema,
    udfs: &crate::sql::udf_call::UdfRegistry,
    session_mode: Option<SearchMode>,
    skip: &LiteralSkip,
    dummy_equality_flags: &[bool],
    result_limits: &crate::result_limits::ResultLimits,
) -> Result<Vec<ProjectedColumn>, SqlSurfaceError> {
    let query_mode = match &stmt.search_mode {
        Some(literal) => Some(SearchMode::parse_literal(literal)?),
        None => None,
    };
    // Bind と同じ実効モード（クエリ句 > セッション変数）で DESC との整合を検査し、
    // Describe 成功・Bind 失敗の食い違いを防ぐ。
    let resolved_mode = mode::resolve_mode(query_mode, session_mode);

    let mut node_budget = crate::sql::udf_call::MAX_EXPR_NODES;
    let projection = bind_projection_with_literals(
        &stmt.projection,
        schema,
        udfs,
        &mut node_budget,
        skip,
        order_by_is_hybrid(&stmt.order_by),
    )?;

    let (_metadata_filters, _expr_filters, _rls_predicate_present, _or_filters) =
        bind_where_predicates(
            &stmt.where_predicates,
            schema,
            udfs,
            &mut node_budget,
            dummy_equality_flags,
        )?;

    let ranking = bind_ranking(
        &stmt.order_by,
        schema,
        !skip.order_by,
        DenseColumnPolicy::VectorOnly,
    )?;
    check_distance_direction(
        stmt.distance_descending,
        &stmt.order_by,
        Some(resolved_mode.mode()),
    )?;
    check_distance_kind(stmt.distance_kind, &stmt.order_by)?;
    check_precision_distance_kind(stmt.distance_kind, Some(resolved_mode.mode()))?;
    check_projected_distance(
        &projection,
        &ranking,
        stmt.distance_kind,
        // 投影項目ごとに判定する: `$n` 由来の項目だけ比較を省き、実リテラルの項目は常に検証する。
        &|index| !skip.order_by && !skip.skips_projection_item(index),
    )?;
    check_hybrid_detail(&projection, &ranking)?;
    check_limit_omission(stmt.limit_implicit, Some(resolved_mode.mode()))?;
    let (limit, offset, result_cap) = bind_limit_and_offset(stmt, result_limits)?;
    // Bind と同じ `window` 検査を行い、Describe 成功・Bind 失敗の食い違いを防ぐ。
    crate::sql::hybrid_tuning::check_window(
        &ranking,
        offset.saturating_add(limit),
        result_cap,
        result_limits.max_result_rows(),
        resolved_mode.mode(),
    )?;
    // Issue #2121: `k1`／`b` も束縛段で検証する（EXPLAIN も実行と同じ 22000。疎索引の有無に依らない）。
    crate::sql::hybrid_tuning::check_bm25_args(&ranking)?;

    Ok(projection)
}

/// [`ValidatedDelete`] を意味論的に束縛する（SQL-18・TASK-191 の公開 API）。
/// `id` 疑似列の値を `u64` として解釈する以外に検証すべき列・型情報を
/// 持たないため、`bind_insert` と異なり `TableSchema` を引数に取らない
/// （`DELETE` は `id` 以外のスキーマ実列を一切参照しない）。
///
/// 検出する違反: `id` 値が `u64` として解釈不能（範囲外を含む。`22000`）。
pub fn bind_delete(stmt: &ValidatedDelete) -> Result<BoundDelete, SqlSurfaceError> {
    let id: u64 = stmt.id_literal.parse().map_err(|_| {
        SqlSurfaceError::invalid_input(format!("malformed id value: {}", stmt.id_literal))
    })?;

    Ok(BoundDelete {
        table: stmt.table_name.clone(),
        id,
        operation_id: stmt.operation_id.clone(),
    })
}

/// 束縛済みの述語つき `DELETE ... WHERE` 文（Issue #870・TASK-192・SQL-19）。
/// `BoundScan`（Issue #454）と同じく `WHERE` の意味論
/// （`metadata_filters`／`expr_filters`）を共有し、第 2 の述語評価器を作らない。
/// 実行結線（可視行列挙・1 トランザクション一括適用・影響行数上限の実測判定・
/// 台帳照合）は #871 の担当（本 Issue の成果物は束縛済み実行計画までで、
/// `core.rs`・`sql/exec.rs` の実行経路は変更しない）。
///
/// フィールドは `pub(crate)`（クレート外からの直読み・直書き不可。カプセル化の
/// 方針は `BoundScan` と同じ）。クレート外からはアクセサーメソッド経由で読み取り、
/// [`Self::new`] 経由で構築する（NoSQL 表層 `delete` op〔#875・#876・NOSQL-12〕が
/// SQL テキストを経由せず直接構築する入口。`BoundScan::new` と同じ契約）。
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct BoundPredicateDelete {
    pub(crate) table: String,
    pub(crate) metadata_filters: Vec<MetadataFilter>,
    pub(crate) expr_filters: Vec<crate::sql::udf_call::BoundExpr>,
    /// `expr_filters` をステップ列コンパイルした実行形（Issue #353 と同じ
    /// 契約。`sql::expr_program` が `pub(crate) mod` のためクレート外に型を
    /// 出せず、アクセサーは設けない。`BoundScan::expr_filter_programs` と
    /// 同じ判断）。
    pub(crate) expr_filter_programs: Vec<crate::sql::expr_program::ExprProgram>,
    /// `WHERE` の `OR` 群（TASK-208・SQL-24、Issue #912）。[`Self::new`]
    /// （NoSQL 表層の直接構築経路）は常に空にする——NoSQL 表層は本 Issue の
    /// スコープ外（計画§「対象外」参照）。
    pub(crate) or_filters: Vec<crate::sql::where_tree::BoundOrGroup>,
    pub(crate) operation_id: Option<OperationId>,
}

impl BoundPredicateDelete {
    /// クレート外から `BoundPredicateDelete` を直接構築する constructor
    /// （NoSQL 表層 `delete` op〔#875・#876・NOSQL-12〕の入口。`BoundScan::new`
    /// と同じ契約。`expr_filters` のステップ列コンパイルは内部で行う）。
    /// `or_filters` は常に空（NoSQL 表層は `OR` 未対応。TASK-208・Issue #912）。
    /// 影響行数上限は `check_dml_affected_rows_with_limit`（UPDATE と共有する
    /// 唯一の上限 API）へ渡す値（`core.rs::EngineCore::dml_limits.
    /// max_affected_rows`。起動時 CLI 設定値。Issue #997）を実行結線側が
    /// 直接参照するため、本 constructor は上限値を引数に取らない（本 constructor
    /// を経由して `execute_predicate_delete` へ到達する将来の呼び出し元があれば、
    /// その経路も同じ process-wide 設定値を自動的に共有する）。
    pub fn new(
        table: String,
        metadata_filters: Vec<MetadataFilter>,
        expr_filters: Vec<crate::sql::udf_call::BoundExpr>,
        operation_id: Option<OperationId>,
    ) -> Self {
        let expr_filter_programs = compile_expr_filter_programs(&expr_filters);
        Self {
            table,
            metadata_filters,
            expr_filters,
            expr_filter_programs,
            or_filters: Vec::new(),
            operation_id,
        }
    }

    /// 束縛対象のテーブル名。
    pub fn table(&self) -> &str {
        &self.table
    }

    /// SCALAR 段で適用するメタデータフィルタ一覧（等価・前方一致、TASK-147・EXT-3）。
    pub fn metadata_filters(&self) -> &[MetadataFilter] {
        &self.metadata_filters
    }

    /// `WHERE` の式述語（TASK-79・SQL-9）。UDF インライン展開済み。
    pub fn expr_filters(&self) -> &[crate::sql::udf_call::BoundExpr] {
        &self.expr_filters
    }

    /// `WHERE` の `OR` 群（TASK-208・SQL-24、Issue #912）。
    pub fn or_filters(&self) -> &[crate::sql::where_tree::BoundOrGroup] {
        &self.or_filters
    }

    /// [`BoundStatement::has_where_filters`] と同じ判定（TASK-208・Issue #912）。
    pub fn has_where_filters(&self) -> bool {
        !self.metadata_filters.is_empty()
            || !self.expr_filters.is_empty()
            || !self.or_filters.is_empty()
    }

    /// 文末専用句で搬送された、検証済みの `operation_id`。
    pub fn operation_id(&self) -> Option<&OperationId> {
        self.operation_id.as_ref()
    }
}

/// [`ValidatedPredicateDelete`] を `schema`・UDF レジストリ `udfs` と照合して
/// [`BoundPredicateDelete`] へ束縛する（Issue #870・TASK-192・SQL-19 の公開
/// API）。`WHERE` の意味論は検索 SELECT（[`bind_in_session`]）・集計 SELECT
/// （[`bind_aggregate`]）・広域取得（[`bind_scan`]）と共有する
/// （[`bind_where_predicates`]。第 2 の述語評価器を作らない）。影響行数上限は
/// UPDATE と共有する唯一の上限 API（[`check_dml_affected_rows_with_limit`]）へ
/// 渡す値（`core.rs::EngineCore::dml_limits.max_affected_rows`。起動時 CLI
/// 設定値。Issue #997）を実行結線（`sql/exec.rs::execute_predicate_delete`）が
/// 呼び出し元から受け取り、変更開始前・副作用ゼロの時点で判定するため、本関数は
/// 上限値を運搬しない。
///
/// `WHERE visible()` 単独・恒真形（フィルタがすべて空）も受理する（SQL-36・SQL-41、
/// Issue #1744。UPDATE と同契約。対象は自テナントの可視行で、上限は実行段が判定する）。
pub fn bind_predicate_delete(
    stmt: &ValidatedPredicateDelete,
    schema: &TableSchema,
    udfs: &crate::sql::udf_call::UdfRegistry,
) -> Result<BoundPredicateDelete, SqlSurfaceError> {
    let mut node_budget = crate::sql::udf_call::MAX_EXPR_NODES;

    let (metadata_filters, expr_filters, _rls_predicate_present, or_filters) =
        bind_where_predicates(stmt.where_predicates(), schema, udfs, &mut node_budget, &[])?;

    // SQL-36・SQL-41（Issue #1744）: `WHERE visible()` 単独・`TRUE` 畳み込みで恒真に
    // なる形（`WHERE TRUE`・`... OR TRUE` 等）も述語形 DML として受理する（フィルタ
    // 全空は WHERE 省略〔#1743〕と同じ「自テナント可視行の全件」）。RLS は述語と
    // 独立に暗黙適用されるためテナント境界は広がらない。歯止めは実行段の影響行数
    // 上限（`check_dml_affected_rows_with_limit`・`54000`・副作用ゼロ）に任せる。

    let expr_filter_programs = compile_expr_filter_programs(&expr_filters);

    Ok(BoundPredicateDelete {
        table: stmt.table_name().to_string(),
        metadata_filters,
        expr_filters,
        expr_filter_programs,
        or_filters,
        operation_id: stmt.operation_id().cloned(),
    })
}

/// [`ValidatedInsert`] を `schema` と照合して [`BoundInsert`] へ束縛する（SQL-10 の公開 API）。
/// `schema` は呼び出し元（`core.rs::EngineCore::execute_insert_sql`）が `Storage::get_table_schema` で
/// 取得済みのものを渡す。
///
/// **単一行契約**: `stmt.rows.len() == 1` の場合のみ束縛する。複数行 `VALUES`（SQL-16）は
/// [`SqlSurfaceError::InvalidInput`]（`22000`）で拒否し、2 行目以降を黙って無視しない
/// （複数行の束縛は [`bind_insert_form`] の `RowBatch` 分岐が担う）。パーサーは常に `rows.len() >= 1` を保証する。
///
/// 検出する違反はすべて [`SqlSurfaceError::InvalidInput`]（`22000`）: 複数行 `VALUES`・列名重複・
/// 列リストに疑似列 `id` を含まない・`id` 値が `u64` として解釈不能（範囲外を含む）・未知の列名・
/// 列型とリテラル種別の不一致・非 nullable 列の欠落。ベクトルリテラルの形式・次元・64 KiB 上限は
/// [`parse_vector_literal`] に従う（アロケーション前のサイズ検証を二重管理しない）。
///
/// テナント・可視性はここで解決しない（`exec::execute_insert` の責務）。列リストに `tenant_id` や
/// 可視性ラベル相当の名前を指定しても、スキーマ上の実列として照合されるだけで RLS フィールドへは書き込まれない。
pub fn bind_insert(
    stmt: &ValidatedInsert,
    schema: &TableSchema,
) -> Result<BoundInsert, SqlSurfaceError> {
    bind_insert_impl(stmt, schema, false, IdOmission::Required)
}

/// [`bind_insert`] の `id` 省略受理版（NoSQL 表層用。TABLE-24・Issue #1700）。単一行契約・検証は
/// [`bind_insert`] と同じで、移行済み表（[`TableSchema::is_migrated_id`]）に限り列リストからの
/// `id` 省略を受理して [`BoundInsert::id_omitted`] を真にする（採番は書き込み段）。呼び出し元は
/// wire-server の NoSQL `insert` 束縛（`http::query::insert`）。[`bind_insert`] の署名・契約は不変。
pub fn bind_insert_identity(
    stmt: &ValidatedInsert,
    schema: &TableSchema,
) -> Result<BoundInsert, SqlSurfaceError> {
    // NOT NULL 検査は SQL 行 INSERT と同じく書き込み段へ延期する（BEFORE ROW トリガが省略列を補えるように。
    // トリガが無い・補われないときは書き込み段が `23502` で fail-closed。Issue #3282）。
    bind_insert_impl(stmt, schema, true, IdOmission::Identity)
}

/// [`bind_insert`] の本体。`defer_not_null` が真なら、省略された非 nullable 列（DEFAULT なし）の
/// `23502` を束縛時に返さず [`VolatileColumn::MissingNotNull`] として書き込み段へ運ぶ
/// （[`bind_insert_form`] の行形 INSERT だけが真で呼ぶ。Issue #1629）。
fn bind_insert_impl(
    stmt: &ValidatedInsert,
    schema: &TableSchema,
    defer_not_null: bool,
    omission: IdOmission,
) -> Result<BoundInsert, SqlSurfaceError> {
    // 多層防御: 呼び出し元が展開していない列リスト省略もここで展開する（SQL-50・Issue #1730）。
    let expanded = resolve_omitted_column_list(stmt, schema)?;
    let stmt: &ValidatedInsert = &expanded;
    // 複数行 `VALUES`（SQL-16、TASK-190）は本関数の単一行契約外であり、2 行目
    // 以降を黙って無視する fail-open を避けるため明示的に拒否する（複数行の
    // 束縛は `bind_insert_form` の `RowBatch` 分岐を経由すること）。
    if stmt.rows.len() != 1 {
        return Err(SqlSurfaceError::invalid_input(
            "bind_insert only accepts a single VALUES row (use bind_insert_form for multi-row VALUES)",
        ));
    }
    // `ON CONFLICT ...`（SQL-20・TASK-193、Issue #872）は本関数の契約外であり、
    // 黙って落として plain INSERT として束縛する fail-open を避けるため明示的に
    // 拒否する（複数行 `VALUES` と同じ理由。UPSERT の束縛は必ず
    // `bind_insert_form` の `Upsert` 分岐を経由すること）。
    if stmt.on_conflict.is_some() {
        return Err(SqlSurfaceError::invalid_input(
            "bind_insert does not accept ON CONFLICT (use bind_insert_form for UPSERT)",
        ));
    }
    let values = stmt
        .rows
        .first()
        .ok_or_else(|| SqlSurfaceError::invalid_input("INSERT statement has no VALUES row"))?;
    bind_insert_row(
        &stmt.table_name,
        &stmt.columns,
        values,
        &stmt.operation_id,
        schema,
        defer_not_null,
        omission,
    )
}

/// [`bind_insert`] の 1 行分の束縛本体（SQL-16、TASK-190）。複数行 `VALUES` の
/// 各行が行キー `id`・列値の意味論検証（列名重複・`id` 欠落・未知列名・型不一致・
/// 非 nullable 列欠落）を個別に受けられるよう、[`bind_insert`]（単一行形・
/// `stmt.rows[0]` のみを見る）と [`bind_insert_form`] の複数行分岐の双方から
/// 共有する。`table_name`・`operation_id` は行に依存しないため呼び出し元が
/// 1 度だけ渡す。
/// 省略列への `DEFAULT` 補完・非 nullable 検査を一括して行う唯一の適用点
/// （TABLE-16・TASK-204、Issue #904）。`bind_insert_row`（SQL `INSERT`・
/// NoSQL `insert` op が経由する `bind_insert`）・`bind_file_insert`
/// （ファイル形 `INSERT`）・`bind_upsert_form`（`UPSERT` の挿入側提案行）が
/// 共有する。`provided[i]` が立っている列（明示的に値または `NULL` が
/// 与えられた列）はここでは一切触らない——`DEFAULT` は「省略」にのみ適用し、
/// 明示的な `NULL` には適用しない契約（TABLE-16）はこの呼び分けで担保する。
pub(crate) fn fill_omitted_columns(
    columns: &[ColumnDef],
    bound_values: &mut [crate::row_codec::Value],
    provided: &[bool],
    clock: Option<crate::sql::time_fn::StatementClock>,
    defer_not_null: bool,
) -> Result<Vec<VolatileColumn>, SqlSurfaceError> {
    // DEFAULT（定数・時刻とも）を適用した列の位置（内容照合ハッシュが材料から除外する対象。
    // `BoundInsert::volatile_default_columns`。Issue #1629）。
    let mut volatile: Vec<VolatileColumn> = Vec::new();
    for (idx, column) in columns.iter().enumerate() {
        let is_provided = provided.get(idx).copied().unwrap_or(false);
        if is_provided {
            continue;
        }
        // 生成列（TABLE-50・Issue #3328）は印も DEFAULT も付けずに飛ばす。値は書き込み txn 内で
        // 行の通常列が確定した後に計算される（`tenant` の計算点。NOT NULL の生成列も計算後に検査する）。
        if column.generated.is_some() {
            continue;
        }
        match &column.default_expr {
            Some(ColumnDefault::Sequence(_) | ColumnDefault::Identity { .. }) => {
                // 採番は書き込み txn 内（台帳照合の後）で行う。仮値 `Null` を置いて印だけ運ぶ
                // （TABLE-24・Issue #1690）。この印を処理しない経路は `tenant` 側で `0A000`、
                // COPY などは束縛直後に印を検出して拒否する。
                volatile.push(VolatileColumn::DefaultSequence(idx));
            }
            Some(ColumnDefault::CurrentTime(time)) => {
                // 評価時刻の無い文脈は `0A000`（fail-closed。ファイル INSERT・FK の
                // SET DEFAULT 等は `bind_column_default` 側で常に拒否される）。
                let clock = clock.ok_or_else(|| SqlSurfaceError::FeatureNotSupported {
                    detail: "time function DEFAULT is not supported in this context".to_string(),
                })?;
                let value = crate::sql::time_fn::eval_time_default(*time, &clock)?;
                if let Some(slot) = bound_values.get_mut(idx) {
                    *slot = value;
                }
                volatile.push(VolatileColumn::Default(idx));
            }
            Some(default) => {
                let value = bind_column_default(column, default)?;
                if let Some(slot) = bound_values.get_mut(idx) {
                    *slot = value;
                }
                // 定数 DEFAULT も「省略列へ DEFAULT を適用した位置」として記録する
                // （Issue #1629 D2。内容照合ハッシュはこの列を材料から除外する）。
                volatile.push(VolatileColumn::Default(idx));
            }
            None => {
                if !column.nullable {
                    if defer_not_null && !matches!(column.ty, ColumnType::Vector(_)) {
                        // 台帳照合の後で `tenant` が `23502` にする（`VolatileColumn::MissingNotNull`）。
                        volatile.push(VolatileColumn::MissingNotNull(idx));
                    } else {
                        return Err(SqlSurfaceError::not_null_violation(column.name.clone()));
                    }
                }
            }
        }
    }
    Ok(volatile)
}

/// 文字列リテラルを TEXT／`VARCHAR(n)` 列の [`crate::row_codec::Value::Text`] へ束縛する
/// （TABLE-31・Issue #1564）。n 文字超過は `22001`、超過部分が半角空白のみなら n 文字へ
/// 切り詰める。INSERT・UPDATE SET・UPSERT・COPY・ファイル形 INSERT の束縛段が共有し、
/// `$n`（拡張クエリ）・NoSQL の値束縛もここを通る。
pub(crate) fn bind_text_literal(
    ty: &ColumnType,
    s: &str,
) -> Result<crate::row_codec::Value, SqlSurfaceError> {
    // `CHAR(n)` は n 文字まで半角空白で詰めて保存する（TABLE-31・Issue #1566）。
    let limit = usize::try_from(crate::row_codec::MAX_TEXT_FIELD_LEN).unwrap_or(usize::MAX);
    Ok(crate::row_codec::Value::Text(
        crate::row_codec::fit_pad_char_length(ty, s, limit)?.into_owned(),
    ))
}

/// [`ColumnDefault`] を実際の列型の [`crate::row_codec::Value`] へ束縛する
/// （TABLE-16・TASK-204、Issue #904）。カタログ層
/// （`catalog::ColumnDefault::compatible_with`。`validate_schema` 経由で
/// 既に検証済み）が型の大分類の整合を保証するが、数値の精度・範囲検証は
/// 既存の `INSERT` リテラル束縛ヘルパーへ委譲し、第 2 の実装を作らない。
///
/// `pub(crate)`: `crate::constraint`（`FOREIGN KEY` の `SET DEFAULT` 参照
/// アクション〔Issue #1076〕が、子行の FK 列を列 `DEFAULT` へ書き換える際に
/// 同じ束縛ロジックを共有する）からも呼ばれる。
pub(crate) fn bind_column_default(
    column: &ColumnDef,
    default: &ColumnDefault,
) -> Result<crate::row_codec::Value, SqlSurfaceError> {
    use crate::row_codec::{DefaultBindError, ScalarRef, Value};
    // 時刻値関数の DEFAULT は評価時刻を要するため、この共通関数（定数 DEFAULT 専用）では
    // 常に `0A000`（既定が拒否の fail-closed。INSERT の省略列補完は `fill_omitted_columns`
    // が評価する。ファイル INSERT・FK の SET DEFAULT 等の新経路が追加されても拒否が抜けない。
    // SQL-37・Issue #1587、設計 D9）。
    if default.sequence_name().is_some() {
        return Err(SqlSurfaceError::FeatureNotSupported {
            detail: format!(
                "column {:?} sequence DEFAULT is not supported in this context",
                column.name
            ),
        });
    }
    if matches!(default, ColumnDefault::CurrentTime(_)) {
        return Err(SqlSurfaceError::FeatureNotSupported {
            detail: format!(
                "column {:?} time function DEFAULT is not supported in this context",
                column.name
            ),
        });
    }
    // 変換本体は `row_codec::default_scalar`（既存行の読み出し時補完と
    // 共有する唯一の実装。Issue #1169）。ここでは SQLSTATE への写像のみ行う。
    // BYTEA は借用の `ScalarRef` で返せない（`default_scalar` は `Incompatible`）ため、
    // INSERT のリテラル束縛と同じ `bind_bytea_literal` を再利用する（22P02／54000 の
    // 写像も共通。Issue #1373）。
    if let (ColumnType::Bytea, ColumnDefault::Text(s)) = (&column.ty, default) {
        return bind_bytea_literal(s, &column.name);
    }
    // BIT(n) も借用の `ScalarRef` で返せないため、INSERT のリテラル束縛と同じ
    // `bind_bit_literal` を共有する（22P02／22026 の写像も共通。Issue #2021）。
    if let (ColumnType::Bit(n), ColumnDefault::Text(s)) = (&column.ty, default) {
        return bind_bit_literal(&column.name, *n, s);
    }
    // 配列も借用の `ScalarRef` で返せないため、INSERT のリテラル束縛と同じ
    // `parse_array_literal` の結果（SQLSTATE 含む）をそのまま返す（Issue #1374）。
    if let (ColumnType::Array(at), ColumnDefault::Text(s)) = (&column.ty, default) {
        return parse_array_literal(s, at).map(Value::Array);
    }
    match crate::row_codec::default_scalar(&column.ty, default) {
        Ok(scalar) => match scalar {
            // 旧形式で保存された既定値でも n 超過を書き込ませない（冪等。Issue #1564）。
            ScalarRef::Text(s) => bind_text_literal(&column.ty, s),
            ScalarRef::Integer(v) => Ok(Value::Integer(v)),
            ScalarRef::BigInt(v) => Ok(Value::BigInt(v)),
            ScalarRef::Real(v) => Ok(Value::Real(v)),
            ScalarRef::Double(v) => Ok(Value::Double(v)),
            ScalarRef::Numeric(d) => Ok(Value::Numeric(d)),
            ScalarRef::Bool(b) => Ok(Value::Bool(b)),
            ScalarRef::Date(d) => Ok(Value::Date(d)),
            ScalarRef::Enum(s) => Ok(Value::Enum(s.to_string())),
            ScalarRef::Uuid(u) => Ok(Value::Uuid(u)),
            ScalarRef::Timestamp(t) => Ok(Value::Timestamp(t)),
            ScalarRef::Time(t) => Ok(Value::Time(t)),
            ScalarRef::TimestampTz(t) => Ok(Value::TimestampTz(t)),
            ScalarRef::Interval(v) => Ok(Value::Interval(v)),
            ScalarRef::Json(j) => Ok(Value::Json(j.to_string())),
            _ => Err(SqlSurfaceError::invalid_input(format!(
                "column {:?} DEFAULT is not compatible with its type",
                column.name
            ))),
        },
        Err(DefaultBindError::OutOfRange) => Err(SqlSurfaceError::numeric_out_of_range(format!(
            "column {:?} DEFAULT is out of range for its type",
            column.name
        ))),
        // 文法不正は INSERT／UPDATE／COPY のリテラル束縛と同じく 22P02 へ写像する
        // （Issue #1187）。値は保持せず列名のみをエラーへ含める。
        Err(DefaultBindError::Malformed) => {
            Err(SqlSurfaceError::invalid_text_representation(format!(
                "column {:?} DEFAULT has an invalid input syntax for its type",
                column.name
            )))
        }
        // ENUM 語彙外は `bind_enum_literal` と同じ 22P02。語彙の一覧は含めない
        // （列名のみ。P0）。
        Err(DefaultBindError::EnumLabel) => {
            Err(SqlSurfaceError::invalid_text_representation(format!(
                "column {:?} DEFAULT is not a valid label of its enum type",
                column.name
            )))
        }
        Err(DefaultBindError::DatetimeFormat) => {
            Err(SqlSurfaceError::invalid_datetime_format(format!(
                "column {:?} DEFAULT has an invalid datetime format for its type",
                column.name
            )))
        }
        Err(DefaultBindError::DatetimeOverflow) => {
            Err(SqlSurfaceError::datetime_field_overflow(format!(
                "column {:?} DEFAULT is out of range for its type",
                column.name
            )))
        }
        Err(DefaultBindError::UnknownTimeZone) => Err(SqlSurfaceError::InvalidParameterValue {
            detail: "time zone not recognized",
        }),
        Err(DefaultBindError::IntervalFieldOverflow) => {
            Err(SqlSurfaceError::interval_field_overflow(format!(
                "column {:?} DEFAULT has an interval field out of range",
                column.name
            )))
        }
        Err(DefaultBindError::IntervalInfinity) => Err(SqlSurfaceError::FeatureNotSupported {
            detail: "infinite interval values are not supported yet".to_string(),
        }),
        Err(DefaultBindError::Incompatible) => Err(SqlSurfaceError::invalid_input(format!(
            "column {:?} DEFAULT is not compatible with its type",
            column.name
        ))),
    }
}

/// `GENERATED ALWAYS AS IDENTITY` 列への利用者指定の値（明示値・明示 `NULL`・UPDATE の SET）を
/// `428C9` で拒否する（TABLE-24・ERR-6、Issue #1695）。INSERT・ファイル形 INSERT・UPSERT の挿入側・
/// `bind_set_assignments`（UPDATE。述語形を含む）・`DO UPDATE SET` が束縛の最初に呼ぶ（型の束縛より
/// 前に判定するため、型不正な値も 22P02 より先に 428C9 になる。PostgreSQL と同じ順序）。判定は
/// スキーマだけで決まり、テナントの状態・SEQUENCE カタログを引かない（存在オラクルにならない）。
/// COPY は PostgreSQL と同じく IDENTITY 列へ入力値をそのまま書くため呼ばない。
pub(crate) fn reject_generated_always_value(column: &ColumnDef) -> Result<(), SqlSurfaceError> {
    // 生成列（TABLE-50・Issue #3328）への値の指定も同じ `428C9`（`DEFAULT` だけが受理される）。
    // 7 つの束縛経路がこの 1 か所を共有する。
    if column.generated.is_some() {
        return Err(SqlSurfaceError::GeneratedAlways {
            column: column.name.clone(),
        });
    }
    if column
        .default_expr
        .as_ref()
        .and_then(ColumnDefault::identity_kind)
        == Some(crate::catalog::IdentityKind::Always)
    {
        return Err(SqlSurfaceError::GeneratedAlways {
            column: column.name.clone(),
        });
    }
    Ok(())
}

/// INSERT の列リストの列名重複を `22000` で拒否する（`VALUES` 形の [`bind_insert_row`] と
/// `INSERT ... SELECT` の束縛〔`sql::insert_select`。SQL-51〕が共有する。第 2 の実装を作らない）。
pub(crate) fn check_insert_column_list_duplicates(
    columns: &[String],
) -> Result<(), SqlSurfaceError> {
    let mut seen_columns: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for name in columns {
        if !seen_columns.insert(name.as_str()) {
            return Err(SqlSurfaceError::invalid_input(format!(
                "duplicate column in INSERT column list: {name}"
            )));
        }
    }
    Ok(())
}

fn bind_insert_row(
    table_name: &str,
    columns: &[String],
    values: &[InsertLiteral],
    operation_id: &Option<OperationId>,
    schema: &TableSchema,
    defer_not_null: bool,
    omission: IdOmission,
) -> Result<BoundInsert, SqlSurfaceError> {
    if columns.len() != values.len() {
        return Err(SqlSurfaceError::invalid_input(
            "INSERT column count does not match value count",
        ));
    }

    check_insert_column_list_duplicates(columns)?;

    // 疑似列 `id` を持つのは従来方式の表だけ（TABLE-23・Issue #2199）。採番方式の表は暗黙の `id` を
    // 持たず、行の識別子は書き込み段（`tenant`）が同じ write txn 内で払い出す。`BoundInsert.id` は
    // その表では使われない固定値 0（内容照合ハッシュの材料にも固定値 0 を使い、再送判定を決定的にする）。
    //
    // 移行済み表（`MigratedId`）だけは、単一行 INSERT で `id` の省略を受理する（Issue #1699。
    // `GENERATED BY DEFAULT AS IDENTITY` 相当）。SEQUENCE の有無は束縛段では見ない（存在オラクルを
    // 作らず、判定はスキーマだけで決まる）。採番は書き込み段が同じ write txn 内で行う。
    let has_pseudo_id = schema.has_pseudo_id();
    let id_pos = columns.iter().position(|c| c == "id");
    // 値位置の `DEFAULT`（SQL-50・Issue #1730）は列リストからの省略と同じ扱い（IDENTITY 採番）にする。
    // 従来方式の表（`MigratedId` でない）は疑似 `id` の値を数値に限るため、下の値判定で拒否する。
    let id_is_default = id_pos
        .and_then(|pos| values.get(pos))
        .is_some_and(|literal| matches!(literal, InsertLiteral::Default));
    let id_omitted =
        has_pseudo_id && (id_pos.is_none() || id_is_default) && schema.is_migrated_id() && {
            match omission {
                IdOmission::Identity => true,
                IdOmission::Unsupported => return Err(SqlSurfaceError::FeatureNotSupported {
                    detail:
                        "omitting the id pseudo-column is not supported for INSERT ... ON CONFLICT"
                            .to_string(),
                }),
                IdOmission::Required => false,
            }
        };
    let id: u64 = if has_pseudo_id && !id_omitted {
        let id_pos = id_pos.ok_or_else(|| {
            SqlSurfaceError::invalid_input("INSERT column list must include the id pseudo-column")
        })?;
        let id_literal = values
            .get(id_pos)
            .ok_or_else(|| SqlSurfaceError::invalid_input("missing value for id pseudo-column"))?;
        match id_literal {
            InsertLiteral::Number(n) => n
                .parse()
                .map_err(|_| SqlSurfaceError::invalid_input(format!("malformed id value: {n}")))?,
            InsertLiteral::String(_)
            | InsertLiteral::Bool(_)
            | InsertLiteral::Null
            | InsertLiteral::CurrentTime(_)
            | InsertLiteral::TimestampTz(_)
            | InsertLiteral::SequenceCall { .. }
            | InsertLiteral::SessionIdentity(_)
            | InsertLiteral::Default
            | InsertLiteral::Vector(_) => {
                return Err(SqlSurfaceError::invalid_input(
                    "id pseudo-column value must be a number",
                ))
            }
        }
    } else {
        0
    };

    let mut bound_values: Vec<crate::row_codec::Value> =
        vec![crate::row_codec::Value::Null; schema.columns.len()];
    let mut provided = vec![false; schema.columns.len()];
    // `VALUES` の単独時刻関数を評価した列（ハッシュは構文形。Issue #2188）。
    let mut volatile_values: Vec<VolatileColumn> = Vec::new();

    for (name, literal) in columns.iter().zip(values.iter()) {
        if has_pseudo_id && name == "id" {
            // 疑似列 `id` は行キーとして上で処理済みであり、スキーマ実列とは
            // 照合しない（既存の SELECT 側 `bind` と同様、実カラム名 `id` を
            // 持つスキーマではその実列を本 INSERT 形から指定する手段がない。
            // 既知の制約としてドキュメント化する）。
            continue;
        }
        let col_idx = schema
            .columns
            .iter()
            .position(|c| &c.name == name)
            .ok_or_else(|| SqlSurfaceError::undefined_column(name))?;
        let column = schema
            .columns
            .get(col_idx)
            .ok_or_else(|| SqlSurfaceError::undefined_column(name))?;
        // 値位置の `DEFAULT`（SQL-50・Issue #1730）は「その列を省略した」扱い: `provided` を立てず
        // `fill_omitted_columns` が列 DEFAULT を適用し、内容照合ハッシュの材料からも外れる
        // （RECOVER-10・RECOVER-11）。PostgreSQL と同じく GENERATED ALWAYS 列でも受理するため
        // `reject_generated_always_value` は通さない（列の存在確認は上で済み）。
        if matches!(literal, InsertLiteral::Default) {
            continue;
        }
        reject_generated_always_value(column)?;
        if let InsertLiteral::CurrentTime(time) = literal {
            // 時刻関数の単独形（SQL-37・Issue #2188）。列型と構文形の適合を確認してから、
            // 現スレッドの時刻スコープ（`core.rs` の INSERT 入口が開く）で評価する。
            if !time.compatible_with(&column.ty) {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} type does not match the time function"
                )));
            }
            let clock = crate::sql::time_fn::current_default_clock().ok_or_else(|| {
                SqlSurfaceError::FeatureNotSupported {
                    detail: "time functions are not supported in this context".to_string(),
                }
            })?;
            let value = crate::sql::time_fn::eval_time_default(*time, &clock)?;
            if let Some(slot) = bound_values.get_mut(col_idx) {
                *slot = value;
            }
            if let Some(flag) = provided.get_mut(col_idx) {
                *flag = true;
            }
            volatile_values.push(VolatileColumn::Values(col_idx, *time));
            continue;
        }
        if let InsertLiteral::SequenceCall { func, name: seq } = literal {
            // `nextval`／`currval` の単独形（TABLE-24・Issue #1690）。ここでは列型だけを検査し、
            // 仮値 `Null` と印を運ぶ（採番・解決は書き込み txn 内の台帳照合の後。`tenant`）。
            if !matches!(
                column.ty,
                ColumnType::SmallInt | ColumnType::Integer | ColumnType::BigInt
            ) {
                return Err(SqlSurfaceError::datatype_mismatch(format!(
                    "column {name:?} type does not match the sequence function"
                )));
            }
            if let Some(flag) = provided.get_mut(col_idx) {
                *flag = true;
            }
            volatile_values.push(VolatileColumn::Sequence(col_idx, *func, seq.clone()));
            continue;
        }
        if let InsertLiteral::SessionIdentity(kind) = literal {
            if !matches!(
                column.ty,
                ColumnType::Text | ColumnType::Varchar(_) | ColumnType::Bpchar(_)
            ) {
                return Err(SqlSurfaceError::datatype_mismatch(format!(
                    "column {name:?} type does not match the session value"
                )));
            }
            let text = crate::sql::udf_call::session_identity_text(*kind)?;
            let value = bind_text_literal(&column.ty, &text)?;
            if let Some(slot) = bound_values.get_mut(col_idx) {
                *slot = value;
            }
            if let Some(flag) = provided.get_mut(col_idx) {
                *flag = true;
            }
            volatile_values.push(VolatileColumn::SessionIdentity(col_idx, *kind));
            continue;
        }
        let value = match (&column.ty, literal) {
            // 時刻関数の単独形（Issue #2188）は `bind_insert_row` だけが評価する。
            (_, InsertLiteral::CurrentTime(_)) => {
                return Err(reject_current_time_literal(name));
            }
            // `nextval`／`currval` の単独形も上で処理済み（到達しない）。fail-closed で拒否する。
            (_, InsertLiteral::SequenceCall { .. }) => {
                return Err(reject_sequence_call_literal());
            }
            (_, InsertLiteral::Default) => {
                return Err(reject_default_keyword_literal());
            }
            (_, InsertLiteral::SessionIdentity(_)) => {
                return Err(crate::sql::allowlist::session_value_not_here());
            }
            // 定数式の TIMESTAMPTZ 結果は代入先の列型で変換する（Issue #1576）。
            (ty, InsertLiteral::TimestampTz(micros)) => bind_tstz_literal(name, ty, *micros)?,
            (ColumnType::Vector(dim), InsertLiteral::String(s)) => {
                crate::row_codec::Value::Vector(parse_vector_literal(s, *dim)?)
            }
            (ColumnType::Vector(dim), InsertLiteral::Vector(values)) => {
                bind_vector_literal_values(values, *dim, name)?
            }
            (ColumnType::Vector(_), InsertLiteral::Number(_) | InsertLiteral::Bool(_)) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects a vector literal, got a non-vector literal"
                )))
            }
            (
                ColumnType::Text | ColumnType::Varchar(_) | ColumnType::Bpchar(_),
                InsertLiteral::String(s),
            ) => bind_text_literal(&column.ty, s)?,
            (
                ColumnType::Text | ColumnType::Varchar(_) | ColumnType::Bpchar(_),
                InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_),
            ) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects a text literal, got a non-text literal"
                )))
            }
            (ColumnType::Boolean, InsertLiteral::Bool(b)) => crate::row_codec::Value::Bool(*b),
            (ColumnType::Boolean, InsertLiteral::String(_)) => {
                return Err(SqlSurfaceError::invalid_text_representation(format!(
                    "invalid input syntax for type boolean, column {name:?}"
                )));
            }
            (ColumnType::Boolean, InsertLiteral::Number(_) | InsertLiteral::Vector(_)) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects a boolean literal (true/false)"
                )))
            }
            (
                ColumnType::SmallInt | ColumnType::Integer | ColumnType::BigInt,
                InsertLiteral::Number(_)
                | InsertLiteral::String(_)
                | InsertLiteral::Bool(_)
                | InsertLiteral::Vector(_),
            ) => bind_integer_literal(name, column.ty.clone(), literal)?,
            // F7（Issue #882 計画）: REAL/DOUBLE は数値リテラルのみ受理する
            // （文字列からの暗黙変換は行わない。#896 へ申し送り）。
            (ColumnType::Real, InsertLiteral::Number(n)) => {
                crate::row_codec::Value::Real(bind_real_literal(n)?)
            }
            (ColumnType::Real, InsertLiteral::String(_)) => {
                return Err(SqlSurfaceError::invalid_text_representation(format!(
                    "invalid input syntax for type real, column {name:?}"
                )));
            }
            (ColumnType::Real, InsertLiteral::Bool(_) | InsertLiteral::Vector(_)) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects a REAL literal, got a non-numeric literal"
                )))
            }
            (ColumnType::Double, InsertLiteral::Number(n)) => {
                crate::row_codec::Value::Double(bind_double_literal(n)?)
            }
            (ColumnType::Double, InsertLiteral::String(_)) => {
                return Err(SqlSurfaceError::invalid_text_representation(format!(
                    "invalid input syntax for type double precision, column {name:?}"
                )));
            }
            (ColumnType::Double, InsertLiteral::Bool(_) | InsertLiteral::Vector(_)) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects a DOUBLE PRECISION literal, got a non-numeric literal"
                )))
            }
            (ColumnType::Date, InsertLiteral::String(s)) => {
                bind_datetime_literal(name, ColumnType::Date, s)?
            }
            (
                ColumnType::Date,
                InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_),
            ) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects a DATE literal (YYYY-MM-DD)"
                )))
            }
            (ColumnType::Timestamp, InsertLiteral::String(s)) => {
                bind_datetime_literal(name, ColumnType::Timestamp, s)?
            }
            (
                ColumnType::Timestamp,
                InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_),
            ) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects a TIMESTAMP literal (YYYY-MM-DD HH:MM:SS)"
                )))
            }
            (ColumnType::Time, InsertLiteral::String(s)) => {
                bind_datetime_literal(name, ColumnType::Time, s)?
            }
            (ColumnType::TimestampTz, InsertLiteral::String(s)) => {
                bind_datetime_literal(name, ColumnType::TimestampTz, s)?
            }
            (ColumnType::Interval, InsertLiteral::String(s)) => {
                bind_datetime_literal(name, ColumnType::Interval, s)?
            }
            (ColumnType::HalfVec(dim), InsertLiteral::String(s)) => {
                bind_halfvec_values(&parse_vector_literal(s, *dim)?, *dim, name)?
            }
            (ColumnType::HalfVec(dim), InsertLiteral::Vector(values)) => {
                bind_halfvec_values(values, *dim, name)?
            }
            (ColumnType::HalfVec(_), InsertLiteral::Number(_) | InsertLiteral::Bool(_)) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects a vector literal, got a non-vector literal"
                )))
            }
            (ColumnType::SparseVec(dim), InsertLiteral::String(s)) => {
                crate::row_codec::Value::SparseVec(parse_sparsevec_literal(s, *dim)?)
            }
            (
                ColumnType::SparseVec(_),
                InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_),
            ) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects a sparsevec literal, got a non-sparsevec literal"
                )))
            }
            (ColumnType::Int8Vec(dim), InsertLiteral::String(s)) => {
                crate::row_codec::Value::Int8Vec(parse_int8vec_literal(s, *dim)?)
            }
            (ColumnType::Int8Vec(dim), InsertLiteral::Vector(values)) => {
                bind_int8vec_values(values, *dim, name)?
            }
            (ColumnType::Int8Vec(_), InsertLiteral::Number(_) | InsertLiteral::Bool(_)) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects an int8vec literal, got a non-vector literal"
                )))
            }
            (ColumnType::Oid | ColumnType::Reg(_), _) => {
                return Err(SqlSurfaceError::FeatureNotSupported {
                    detail: "column type oid is not supported".to_string(),
                })
            }
            (ColumnType::Bit(bit_len), InsertLiteral::String(s)) => {
                bind_bit_literal(name, *bit_len, s)?
            }
            (
                ColumnType::Time,
                InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_),
            ) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects a TIME literal (HH:MM:SS)"
                )))
            }
            (
                ColumnType::TimestampTz,
                InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_),
            ) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects a TIMESTAMPTZ literal (YYYY-MM-DD HH:MM:SS[+TZ])"
                )))
            }
            (
                ColumnType::Interval,
                InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_),
            ) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects an INTERVAL literal (e.g. '1 day 02:00:00')"
                )))
            }
            (
                ColumnType::Bit(_),
                InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_),
            ) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects a bit string literal (e.g. '1010')"
                )))
            }
            (ColumnType::Array(array_ty), InsertLiteral::String(s)) => {
                crate::row_codec::Value::Array(parse_array_literal(s, array_ty)?)
            }
            (
                ColumnType::Array(_),
                InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_),
            ) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects an array literal, got a non-array literal"
                )))
            }
            (ColumnType::Bytea, InsertLiteral::String(s)) => bind_bytea_literal(s, name)?,
            (
                ColumnType::Bytea,
                InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_),
            ) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects a bytea hex literal"
                )))
            }
            (ColumnType::Json | ColumnType::Jsonb, InsertLiteral::String(s)) => {
                bind_json_literal(s, &column.ty, name)?
            }
            (
                ColumnType::Json | ColumnType::Jsonb,
                InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_),
            ) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects a JSON text literal"
                )))
            }
            (ColumnType::Enum(def), InsertLiteral::String(s)) => bind_enum_literal(def, s, name)?,
            (
                ColumnType::Enum(_),
                InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_),
            ) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects a text literal for its enum type"
                )))
            }
            // `InsertLiteral::Null` は SQL テキストの `INSERT ... VALUES`（SQL-41）と、
            // NoSQL 表層 `insert` op（JSON `null`）の両方から到達する。TABLE-16 の確定契約: 明示 `NULL` には `DEFAULT`
            // を適用せず、nullable 列は `Value::Null`、非 nullable 列は
            // `NotNullViolation`（`23502`）へ倒す（省略時の `DEFAULT` 補完とは
            // 独立の経路。下の省略列補完ループ参照）。
            (_, InsertLiteral::Null) if column.nullable => crate::row_codec::Value::Null,
            (_, InsertLiteral::Null) => {
                return Err(SqlSurfaceError::not_null_violation(name.clone()))
            }
            (ColumnType::Uuid, InsertLiteral::String(s)) => bind_uuid_literal(s, name)?,
            (
                ColumnType::Uuid,
                InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_),
            ) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects a UUID text literal"
                )))
            }
            (ColumnType::Numeric { precision, scale }, lit) => {
                bind_numeric_literal(lit, name, *precision, *scale)?
            }
        };
        if let Some(slot) = bound_values.get_mut(col_idx) {
            *slot = value;
        }
        if let Some(flag) = provided.get_mut(col_idx) {
            *flag = true;
        }
    }

    // 時刻 DEFAULT の評価時刻は `core.rs` の INSERT 入口が `DefaultClockScope` で渡す
    // （無ければ時刻 DEFAULT は `0A000`）。
    let mut volatile_default_columns = fill_omitted_columns(
        &schema.columns,
        &mut bound_values,
        &provided,
        crate::sql::time_fn::current_default_clock(),
        defer_not_null,
    )?;
    volatile_default_columns.extend(volatile_values);

    Ok(BoundInsert {
        table: table_name.to_string(),
        id,
        values: bound_values,
        operation_id: operation_id.clone(),
        volatile_default_columns,
        id_omitted,
    })
}

/// `BYTEA` 列向けの文字列リテラル（`'\xDEADBEEF'` 形。B4）を
/// [`crate::row_codec::Value::Bytes`] へ束縛する共通ヘルパー。INSERT・UPDATE・
/// UPSERT の 4 束縛箇所が同じ検証・エラー分類を共有する。
///
/// - 形式不正（接頭辞なし・奇数桁・非 16 進）は `22P02`
///   （[`SqlSurfaceError::invalid_text_representation`]。Issue #1187）。
/// - 長さ超過は `54000`（[`SqlSurfaceError::payload_too_large`]）。
pub(crate) fn bind_bytea_literal(
    s: &str,
    column_name: &str,
) -> Result<crate::row_codec::Value, SqlSurfaceError> {
    match crate::bytea::parse_hex_text(s) {
        Ok(bytes) => Ok(crate::row_codec::Value::Bytes(bytes)),
        Err(crate::bytea::ByteaTextError::TooLong) => Err(SqlSurfaceError::payload_too_large(
            format!("column {column_name:?} bytea literal exceeds length limit"),
        )),
        Err(_) => Err(SqlSurfaceError::invalid_text_representation(format!(
            "column {column_name:?} expects a valid bytea hex literal (\\x...)"
        ))),
    }
}

/// `JSON`／`JSONB` 列向けの文字列リテラルを [`crate::row_codec::Value::Json`] へ
/// 束縛する共通ヘルパー（Issue #889 D6。`bind_bytea_literal` と同型）。INSERT・
/// UPDATE・UPSERT リテラル・UPSERT `ON CONFLICT` リテラルの 4 束縛箇所が共有する。
/// SQL の文字列リテラルは JSON テキストとして解釈する（トップレベルのスカラー
/// JSON も有効な JSON として受理。`'null'` は JSON の `null` であり SQL `NULL`
/// とは別物）。`JSON` 列は検証のみ（入力テキスト保持）、`JSONB` 列は正規化する。
///
/// - 構文不正・深さ/要素数超過は `22P02`
///   （[`SqlSurfaceError::invalid_text_representation`]。Issue #1187）。NoSQL 要求本文の
///   JSON 構文不正（`42601`。NOSQL-8）とは別経路。
/// - 長さ超過は `54000`（[`SqlSurfaceError::payload_too_large`]）。
pub(crate) fn bind_json_literal(
    s: &str,
    column_ty: &ColumnType,
    column_name: &str,
) -> Result<crate::row_codec::Value, SqlSurfaceError> {
    let text = match column_ty {
        ColumnType::Json => {
            crate::json::validate_json_column_text(s).map_err(|e| json_column_error(e, s))?;
            s.to_string()
        }
        ColumnType::Jsonb => {
            crate::json::canonicalize_jsonb_text(s).map_err(|e| json_column_error(e, s))?
        }
        ColumnType::Text
        | ColumnType::Varchar(_)
        | ColumnType::Bpchar(_)
        | ColumnType::SmallInt
        | ColumnType::Integer
        | ColumnType::BigInt
        | ColumnType::Vector(_)
        | ColumnType::Real
        | ColumnType::Double
        | ColumnType::Boolean
        | ColumnType::Date
        | ColumnType::Timestamp
        | ColumnType::Time
        | ColumnType::TimestampTz
        | ColumnType::Interval
        | ColumnType::Bit(_)
        | ColumnType::Oid
        | ColumnType::Reg(_)
        | ColumnType::HalfVec(_)
        | ColumnType::Int8Vec(_)
        | ColumnType::SparseVec(_)
        | ColumnType::Array(_)
        | ColumnType::Bytea
        | ColumnType::Enum(_)
        | ColumnType::Numeric { .. }
        | ColumnType::Uuid => {
            return Err(SqlSurfaceError::invalid_input(format!(
                "column {column_name:?} is not a JSON column"
            )));
        }
    };
    Ok(crate::row_codec::Value::Json(text))
}

/// [`crate::json::JsonColumnError`] を SQL 表層の分類（`SqlSurfaceError`）へ写像する
/// （Issue #889 D1）。`s` 自体（内容）はエラーメッセージへ含めない
/// （security.md「テナント境界」: エラー経由の情報漏えい防止）。
pub(crate) fn json_column_error(e: crate::json::JsonColumnError, _s: &str) -> SqlSurfaceError {
    match e {
        crate::json::JsonColumnError::TooLong => {
            SqlSurfaceError::payload_too_large("JSON literal exceeds maximum length")
        }
        crate::json::JsonColumnError::Invalid => {
            SqlSurfaceError::invalid_text_representation("invalid input syntax for type json")
        }
    }
}

/// `ENUM` 列向けの文字列リテラルを [`crate::row_codec::Value::Enum`] へ束縛する
/// 共通ヘルパー（TABLE-14・TASK-198、Issue #890）。INSERT・UPDATE（単一行 SET・
/// 述語形）・UPSERT の各束縛箇所が同じ検証・エラー分類を共有する
/// （[`bind_bytea_literal`] と同じ設計）。語彙外のラベルは書き込みトランザクション
/// 開始前に `22P02`（[`SqlSurfaceError::invalid_text_representation`]）で拒否する。
/// エラーメッセージには語彙の一覧を含めない（型名とクライアント自身の入力値のみ。
/// security.md P0「情報漏えい」対応）。
pub(crate) fn bind_enum_literal(
    def: &crate::catalog::EnumTypeDef,
    s: &str,
    column_name: &str,
) -> Result<crate::row_codec::Value, SqlSurfaceError> {
    match def.validate_label(s) {
        Ok(()) => Ok(crate::row_codec::Value::Enum(s.to_string())),
        Err(_) => Err(SqlSurfaceError::invalid_text_representation(format!(
            "column {column_name:?} (enum {:?}) does not accept label {s:?}",
            def.name()
        ))),
    }
}

/// `BIT(n)` 列（TABLE-48・Issue #2021）向けの文字列リテラル束縛。INSERT／UPDATE SET／UPSERT／
/// 列 DEFAULT／COPY FROM が共有する単一情報源。`0`・`1` 以外の文字は `22P02`、ビット数が宣言長
/// `n` と異なる場合は `22026`。エラー文言は固定の英語で、入力値は含めない。
pub(crate) fn bind_bit_literal(
    column_name: &str,
    declared_len: u32,
    literal: &str,
) -> Result<crate::row_codec::Value, SqlSurfaceError> {
    use crate::bit_string::{BitError, BitString};
    match BitString::parse_text(literal, declared_len) {
        Ok(v) => Ok(crate::row_codec::Value::Bit(v)),
        Err(BitError::InvalidDigit) => Err(SqlSurfaceError::invalid_text_representation(format!(
            "column {column_name:?}: {}",
            BitError::InvalidDigit.message()
        ))),
        Err(BitError::LengthMismatch) => {
            Err(SqlSurfaceError::string_data_length_mismatch(format!(
                "column {column_name:?}: {}",
                BitError::LengthMismatch.message()
            )))
        }
        Err(BitError::InvalidLayout) => Err(SqlSurfaceError::invalid_input(format!(
            "column {column_name:?}: {}",
            BitError::InvalidLayout.message()
        ))),
    }
}

/// `UUID` 列向けの文字列リテラルを [`crate::row_codec::Value::Uuid`] へ束縛する
/// 共通ヘルパー（TABLE-13〔検討中〕・TASK-197、Issue #887）。INSERT・UPDATE
/// （単一行 SET・述語形）・UPSERT の各束縛箇所が同じ検証・エラー分類を共有する
/// （[`bind_enum_literal`] と同じ設計）。厳密文法（[`crate::uuid::parse_uuid_text`]）に
/// 反する入力は書き込みトランザクション開始前に `22P02`
/// （[`SqlSurfaceError::invalid_text_representation`]）で拒否する（U3・U7）。
/// エラーメッセージには列名とクライアント自身の入力値のみを含める
/// （security.md P0「情報漏えい」対応）。COPY（`sql::copy::bind_copy_record`。
/// Issue #939 のマージで追加された `Uuid` 列への対応漏れの修正）も本関数を
/// 共有する。
pub(crate) fn bind_uuid_literal(
    s: &str,
    column_name: &str,
) -> Result<crate::row_codec::Value, SqlSurfaceError> {
    match crate::uuid::parse_uuid_text(s) {
        Ok(u) => Ok(crate::row_codec::Value::Uuid(u)),
        Err(_) => Err(SqlSurfaceError::invalid_text_representation(format!(
            "column {column_name:?} does not accept {s:?} as a UUID literal"
        ))),
    }
}

/// 束縛済みの UPDATE 文（SQL-17、TASK-191。実行結線は #865 の担当）。
///
/// `assignments` は SET 句が書かれた宣言順を保持する **部分更新** の表現であり、
/// `BoundInsert.values`（`Null` 埋めの全列ベクトル）とは意図的に異なる形にしている。
/// `tenant::update_row_unchecked` は行全体を置換する API であるため、実行結線側
/// （#865）は既存行を読み取り、ここで返す対象列だけを上書きしてから `RowInput` を
/// 構築する（read-merge-write）。宣言順を保持する理由は、`operation_id` の内容照合
/// （RECOVER-10/11 系。#868）が正規化した文字列から計算される想定であり、実装側で
/// 列順を並べ替えるとクライアントの記述順序に同一文の再送判定が依存して崩れうる
/// ため。
#[derive(Debug, Clone, PartialEq)]
pub struct BoundUpdate {
    pub table: String,
    /// `WHERE id = <n>` の行キー（疑似列 `id`）。
    pub id: u64,
    /// SET 句の (`schema.columns` の列インデックス, 束縛済み値) 対応。宣言順を
    /// 保持する（並べ替えない）。
    pub assignments: Vec<(usize, crate::row_codec::Value)>,
    /// SET 句のうち右辺が式のもの（Issue #1544・SQL-45 のポインタ）の
    /// (`schema.columns` の列インデックス, 束縛済み式) 対応。`assignments`（リテラル）と
    /// 合わせて SET 句全体になり、同じ列は両方に現れない（重複列は束縛段が拒否済み）。
    /// 式は `tenant` の read-merge-write 段で**更新前の行値**に対して評価する。
    /// **BREAKING CHANGE**（Issue #1544）: フィールドを追加した。
    pub set_exprs: Vec<(usize, crate::sql::set_expr::BoundSetExpr)>,
    /// TASK-92（RECOVER-1）: [`ValidatedUpdate::operation_id`] をそのまま素通しする。
    /// `LedgerMode::Ledgered`（`--require-operation-id`）では `sql::allowlist::validate_update` が既に
    /// `None` を `23502` で拒否済みのため常に `Some`。`CompareOnlyWithoutLedger`
    /// でのみ `None` になり得る。
    pub operation_id: Option<OperationId>,
}

/// [`ValidatedUpdate`] を `schema` と照合して [`BoundUpdate`] へ束縛する（SQL-17 の公開 API）。
/// `schema` は呼び出し元が `Storage::get_table_schema` で取得済みのものを渡す（`bind_insert` と同じ契約）。
///
/// - `id`／`tenant_id`／`visibility`（疑似列・RLS 内部列）の SET 対象化は `42601`（許可リスト外の形と
///   同じ分類）で拒否する。未知列の `22000`／`42703` に丸めると「別の列名を使えば通る」と誤解しうるため、
///   構造的に受理しない形として先に判定する。テナント・可視性は `exec::execute_update` がサーバー側で
///   `PolicyContext` から固定し、クライアントが行の所有者・可視性を書き換える経路を作らない。
/// - その他の違反は [`SqlSurfaceError::InvalidInput`]（`22000`。未知の列名のみ `42703`）: SET 内の列名重複・
///   未知の列名・列型とリテラル種別の不一致・`id` 値が `u64` として解釈不能。ベクトルリテラルの形式・次元・
///   64 KiB 上限は [`parse_vector_literal`] に従う。
/// - UPDATE は部分更新のため、`bind_insert` の非 nullable 列欠落チェックは行わない（未指定の列は
///   実行結線側の read-merge-write が既存値を保持する）。
///
/// SET 句の束縛本体（[`bind_set_assignments`]）は [`bind_update`]（id 指定形）と [`bind_update_form`] の
/// 述語形腕（SQL-19）が共有する。
pub fn bind_update(
    stmt: &crate::sql::allowlist::ValidatedUpdate,
    schema: &TableSchema,
) -> Result<BoundUpdate, SqlSurfaceError> {
    let (assignments, set_exprs) = bind_set_assignments(&stmt.assignments, schema)?;

    let id: u64 = stmt.id_literal.parse().map_err(|_| {
        SqlSurfaceError::invalid_input(format!("malformed id value: {}", stmt.id_literal))
    })?;

    Ok(BoundUpdate {
        table: stmt.table_name.clone(),
        id,
        assignments,
        set_exprs,
        operation_id: stmt.operation_id.clone(),
    })
}

/// `UPDATE` の SET 句（(列名, リテラル) 対応の宣言順スライス）を `schema` と
/// 照合して束縛する共通ヘルパー（SQL-17・SQL-19、TASK-191・TASK-192・
/// Issue #869 で [`bind_update`] から抽出）。検出する違反・拒否コードは
/// [`bind_update`] のドキュメントに記載のとおり（疑似列・RLS 内部列の SET 対象化は
/// `42601`、それ以外の意味論的不正は `22000`）。
///
/// 右辺が式（[`crate::sql::allowlist::SetValue::Expr`]。Issue #1544・SQL-45 のポインタ）の
/// 項は `sql::set_expr::bind_set_expr` で静的に型照合して第 2 要素へ分け、リテラル項は
/// 従来の分岐で第 1 要素へ束縛する（疑似列・重複・未知列の判定順序は共通）。
#[allow(clippy::type_complexity)]
pub(crate) fn bind_set_assignments(
    assignments: &[(String, crate::sql::allowlist::SetValue)],
    schema: &TableSchema,
) -> Result<
    (
        Vec<(usize, crate::row_codec::Value)>,
        Vec<(usize, crate::sql::set_expr::BoundSetExpr)>,
    ),
    SqlSurfaceError,
> {
    let mut seen_columns: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut bound: Vec<(usize, crate::row_codec::Value)> = Vec::with_capacity(assignments.len());
    let mut bound_exprs: Vec<(usize, crate::sql::set_expr::BoundSetExpr)> = Vec::new();

    for (name, set_value) in assignments {
        // 疑似列 `id` は従来方式の表だけ（採番方式の表の `id` は通常の列。TABLE-23・Issue #2199）。
        if (name == "id" && schema.has_pseudo_id()) || name == "tenant_id" || name == "visibility" {
            return Err(SqlSurfaceError::unsupported(format!(
                "column {name:?} cannot be targeted by SET"
            )));
        }
        if !seen_columns.insert(name.as_str()) {
            return Err(SqlSurfaceError::invalid_input(format!(
                "duplicate column in SET clause: {name}"
            )));
        }
        let col_idx = schema
            .columns
            .iter()
            .position(|c| &c.name == name)
            .ok_or_else(|| SqlSurfaceError::undefined_column(name))?;
        let column = schema
            .columns
            .get(col_idx)
            .ok_or_else(|| SqlSurfaceError::undefined_column(name))?;
        // `SET col = DEFAULT`（SQL-50・Issue #1746）。GENERATED ALWAYS の判定より前に解決し、
        // IDENTITY／SEQUENCE／時刻関数の DEFAULT は `bind_set_default` が `0A000` で拒否する。
        if matches!(set_value, crate::sql::allowlist::SetValue::Default) {
            // 生成列への `DEFAULT` は受理して何も代入しない（式は決定的で、参照列が変わる行では
            // 計算点が再計算し、変わらない行では値が同じ。TABLE-50・Issue #3328）。
            if column.generated.is_some() {
                continue;
            }
            bound_exprs.push((
                col_idx,
                crate::sql::set_expr::bind_set_default(&schema.name, name, column)?,
            ));
            continue;
        }
        reject_generated_always_value(column)?;
        let literal = match set_value {
            crate::sql::allowlist::SetValue::Literal(literal) => literal,
            crate::sql::allowlist::SetValue::Default => {
                return Err(reject_default_keyword_literal());
            }
            crate::sql::allowlist::SetValue::Expr(expr) => {
                bound_exprs.push((
                    col_idx,
                    crate::sql::set_expr::bind_set_expr(name, expr, column, schema)?,
                ));
                continue;
            }
        };
        let value = match (&column.ty, literal) {
            // 時刻関数の単独形（Issue #2188）は `bind_insert_row` だけが評価する。
            (_, InsertLiteral::CurrentTime(_) | InsertLiteral::TimestampTz(_)) => {
                return Err(reject_current_time_literal(name));
            }
            (_, InsertLiteral::SequenceCall { .. }) => {
                return Err(reject_sequence_call_literal());
            }
            (_, InsertLiteral::Default) => {
                return Err(reject_default_keyword_literal());
            }
            (_, InsertLiteral::SessionIdentity(_)) => {
                return Err(crate::sql::allowlist::session_value_not_here());
            }
            (ColumnType::Vector(dim), InsertLiteral::String(s)) => {
                crate::row_codec::Value::Vector(parse_vector_literal(s, *dim)?)
            }
            (ColumnType::Vector(dim), InsertLiteral::Vector(values)) => {
                bind_vector_literal_values(values, *dim, name)?
            }
            (ColumnType::Vector(_), InsertLiteral::Number(_) | InsertLiteral::Bool(_)) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects a vector literal, got a non-vector literal"
                )))
            }
            // 明示 NULL（Issue #2042・TABLE-26 (2)(3)）: nullable な VECTOR 列は `Value::Null`
            // （書き込み層が空 embedding として保存する）、NOT NULL は `23502`。
            (ColumnType::Vector(_), InsertLiteral::Null) if column.nullable => {
                crate::row_codec::Value::Null
            }
            (ColumnType::Vector(_), InsertLiteral::Null) => {
                return Err(SqlSurfaceError::not_null_violation(name.clone()))
            }
            (
                ColumnType::Text | ColumnType::Varchar(_) | ColumnType::Bpchar(_),
                InsertLiteral::String(s),
            ) => bind_text_literal(&column.ty, s)?,
            (
                ColumnType::Text | ColumnType::Varchar(_) | ColumnType::Bpchar(_),
                InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_),
            ) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects a text literal, got a non-text literal"
                )))
            }
            (ColumnType::Boolean, InsertLiteral::Bool(b)) => crate::row_codec::Value::Bool(*b),
            (ColumnType::Boolean, InsertLiteral::String(_)) => {
                return Err(SqlSurfaceError::invalid_text_representation(format!(
                    "invalid input syntax for type boolean, column {name:?}"
                )));
            }
            (ColumnType::Boolean, InsertLiteral::Number(_) | InsertLiteral::Vector(_)) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects a boolean literal (true/false)"
                )))
            }
            (
                ColumnType::SmallInt | ColumnType::Integer | ColumnType::BigInt,
                InsertLiteral::Number(_)
                | InsertLiteral::String(_)
                | InsertLiteral::Bool(_)
                | InsertLiteral::Vector(_),
            ) => bind_integer_literal(name, column.ty.clone(), literal)?,
            (ColumnType::Real, InsertLiteral::Number(n)) => {
                crate::row_codec::Value::Real(bind_real_literal(n)?)
            }
            (ColumnType::Real, InsertLiteral::String(_)) => {
                return Err(SqlSurfaceError::invalid_text_representation(format!(
                    "invalid input syntax for type real, column {name:?}"
                )));
            }
            (ColumnType::Real, InsertLiteral::Bool(_) | InsertLiteral::Vector(_)) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects a REAL literal, got a non-numeric literal"
                )))
            }
            (ColumnType::Double, InsertLiteral::Number(n)) => {
                crate::row_codec::Value::Double(bind_double_literal(n)?)
            }
            (ColumnType::Double, InsertLiteral::String(_)) => {
                return Err(SqlSurfaceError::invalid_text_representation(format!(
                    "invalid input syntax for type double precision, column {name:?}"
                )));
            }
            (ColumnType::Double, InsertLiteral::Bool(_) | InsertLiteral::Vector(_)) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects a DOUBLE PRECISION literal, got a non-numeric literal"
                )))
            }
            (ColumnType::Date, InsertLiteral::String(s)) => {
                bind_datetime_literal(name, ColumnType::Date, s)?
            }
            (
                ColumnType::Date,
                InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_),
            ) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects a DATE literal (YYYY-MM-DD)"
                )))
            }
            (ColumnType::Timestamp, InsertLiteral::String(s)) => {
                bind_datetime_literal(name, ColumnType::Timestamp, s)?
            }
            (
                ColumnType::Timestamp,
                InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_),
            ) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects a TIMESTAMP literal (YYYY-MM-DD HH:MM:SS)"
                )))
            }
            (ColumnType::Time, InsertLiteral::String(s)) => {
                bind_datetime_literal(name, ColumnType::Time, s)?
            }
            (ColumnType::TimestampTz, InsertLiteral::String(s)) => {
                bind_datetime_literal(name, ColumnType::TimestampTz, s)?
            }
            (ColumnType::Interval, InsertLiteral::String(s)) => {
                bind_datetime_literal(name, ColumnType::Interval, s)?
            }
            (ColumnType::HalfVec(dim), InsertLiteral::String(s)) => {
                bind_halfvec_values(&parse_vector_literal(s, *dim)?, *dim, name)?
            }
            (ColumnType::HalfVec(dim), InsertLiteral::Vector(values)) => {
                bind_halfvec_values(values, *dim, name)?
            }
            (ColumnType::HalfVec(_), InsertLiteral::Number(_) | InsertLiteral::Bool(_)) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects a vector literal, got a non-vector literal"
                )))
            }
            (ColumnType::SparseVec(dim), InsertLiteral::String(s)) => {
                crate::row_codec::Value::SparseVec(parse_sparsevec_literal(s, *dim)?)
            }
            (
                ColumnType::SparseVec(_),
                InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_),
            ) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects a sparsevec literal, got a non-sparsevec literal"
                )))
            }
            (ColumnType::Int8Vec(dim), InsertLiteral::String(s)) => {
                crate::row_codec::Value::Int8Vec(parse_int8vec_literal(s, *dim)?)
            }
            (ColumnType::Int8Vec(dim), InsertLiteral::Vector(values)) => {
                bind_int8vec_values(values, *dim, name)?
            }
            (ColumnType::Int8Vec(_), InsertLiteral::Number(_) | InsertLiteral::Bool(_)) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects an int8vec literal, got a non-vector literal"
                )))
            }
            (ColumnType::Oid | ColumnType::Reg(_), _) => {
                return Err(SqlSurfaceError::FeatureNotSupported {
                    detail: "column type oid is not supported".to_string(),
                })
            }
            (ColumnType::Bit(bit_len), InsertLiteral::String(s)) => {
                bind_bit_literal(name, *bit_len, s)?
            }
            (
                ColumnType::Time,
                InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_),
            ) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects a TIME literal (HH:MM:SS)"
                )))
            }
            (
                ColumnType::TimestampTz,
                InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_),
            ) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects a TIMESTAMPTZ literal (YYYY-MM-DD HH:MM:SS[+TZ])"
                )))
            }
            (
                ColumnType::Interval,
                InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_),
            ) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects an INTERVAL literal (e.g. '1 day 02:00:00')"
                )))
            }
            (
                ColumnType::Bit(_),
                InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_),
            ) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects a bit string literal (e.g. '1010')"
                )))
            }
            (ColumnType::Array(array_ty), InsertLiteral::String(s)) => {
                crate::row_codec::Value::Array(parse_array_literal(s, array_ty)?)
            }
            (
                ColumnType::Array(_),
                InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_),
            ) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects an array literal, got a non-array literal"
                )))
            }
            (ColumnType::Bytea, InsertLiteral::String(s)) => bind_bytea_literal(s, name)?,
            (
                ColumnType::Bytea,
                InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_),
            ) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects a bytea hex literal"
                )))
            }
            (ColumnType::Json | ColumnType::Jsonb, InsertLiteral::String(s)) => {
                bind_json_literal(s, &column.ty, name)?
            }
            (
                ColumnType::Json | ColumnType::Jsonb,
                InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_),
            ) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects a JSON text literal"
                )))
            }
            (ColumnType::Enum(def), InsertLiteral::String(s)) => bind_enum_literal(def, s, name)?,
            (
                ColumnType::Enum(_),
                InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_),
            ) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects a text literal for its enum type"
                )))
            }
            // 明示的な SQL `NULL`（`ColumnType::Vector` を除く）。`column.nullable` を確認したうえで
            // `Value::Null` へ写像し、非 nullable 列は fail-closed に拒否する。
            // 構築元は NoSQL 表層 `update` op（`wire-server::http::query::update::
            // map_set_assignments`）の JSON 列 `null` 分岐と、SQL 表層
            // `UPDATE ... SET col = NULL`（Issue #1524・SQL-41）の 2 系統で、同じ
            // 扱いを共有する。束縛はスキーマだけを見る判定で対象行の探索・RLS 可視性
            // より前に終わるため、`23502` は対象行の有無で分かれない。
            (_, InsertLiteral::Null) if column.nullable => crate::row_codec::Value::Null,
            // BEFORE UPDATE トリガ対応の経路では NOT NULL 検査を最終 NEW まで後回しにする
            // （`DeferNotNullBindScope`。Issue #1725）。
            (_, InsertLiteral::Null) if crate::sql::set_expr::defer_not_null_bind(&schema.name) => {
                bound_exprs.push((
                    col_idx,
                    crate::sql::set_expr::bind_deferred_null(name, column),
                ));
                continue;
            }
            (_, InsertLiteral::Null) => {
                return Err(SqlSurfaceError::not_null_violation(name.clone()))
            }
            (ColumnType::Uuid, InsertLiteral::String(s)) => bind_uuid_literal(s, name)?,
            (
                ColumnType::Uuid,
                InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_),
            ) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects a UUID text literal"
                )))
            }
            (ColumnType::Numeric { precision, scale }, lit) => {
                bind_numeric_literal(lit, name, *precision, *scale)?
            }
        };
        bound.push((col_idx, value));
    }

    Ok((bound, bound_exprs))
}

/// 1 文の `UPDATE`／`DELETE`（述語形。SQL-19・SQL-20 系）が変更してよい行数の上限判定 API。
/// 汎用 RDB（PostgreSQL 等）に合わせ、**既定では上限を持たない**（`limit: None`）。`wire-server` 起動時
/// CLI フラグ（`--max-dml-affected-rows`）で明示指定した場合のみ、その値（`Some(NonZeroUsize)`）で判定する。
/// 資源上限は [`crate::tenant::MAX_SCANNED_ROWS`]（1 文あたり総走査行数上限。`limit` の有無に関わらず常に適用。
/// `--max-scanned-rows`〔`crate::scan_limits::ScanLimits`〕で下げられる）が担保する
/// （`docs/design/predicate-dml-exec.md` §6）。
///
/// 束縛段階では対象行数が確定しないため、実行結線（`sql/exec.rs` の `execute_predicate_update`／
/// `execute_predicate_delete`）が変更を開始する前に本関数を呼ぶ契約とする。`limit` が `Some` の場合、
/// 呼び出し元は候補行が `limit + 1` 件に達した時点で列挙を打ち切ってその件数を `count` に渡してよい
/// （広い述語による無制限列挙の回避。`limit` が `None` なら早期終了はなく `MAX_SCANNED_ROWS` で頭打ち。
/// `tenant::enumerate_dml_candidates` 参照）。UPDATE／DELETE 共通の唯一の上限判定 API。
///
/// `count` が `limit`（`Some` のときのみ判定。`None` は常に成功）を超えると
/// [`SqlSurfaceError::PayloadTooLarge`]（`54000`）。`detail` には件数と上限のみを含め、テナント・
/// 行内容には触れない（fail-closed。実行前・副作用ゼロの段階で拒否する）。
pub fn check_dml_affected_rows_with_limit(
    count: usize,
    limit: Option<std::num::NonZeroUsize>,
) -> Result<(), SqlSurfaceError> {
    let Some(limit) = limit else {
        return Ok(());
    };
    if count > limit.get() {
        return Err(SqlSurfaceError::payload_too_large(format!(
            "DML affected row count {count} exceeds limit {limit}"
        )));
    }
    Ok(())
}

/// [`DmlLimits`] を明示設定する場合に取れる範囲の下限。`0` は範囲外として拒否する
/// （`NonZeroUsize` で型として保証するため、本定数は主に `Display`／CLI エラーメッセージ向け）。
pub const MIN_DML_ROW_LIMIT: usize = 1;

/// [`DmlLimits`] を明示設定する場合に取れる範囲の上限。総走査行数上限
/// [`crate::tenant::MAX_SCANNED_ROWS`] と同値（1,000,000）で、DML の 1 文あたり上限が走査上限を超えて
/// 無意味に大きくなることを防ぐ。走査上限を個別に設定しても連動しないよう、参照ではなく独立した
/// リテラル定数とする。
pub const MAX_DML_ROW_LIMIT: usize = 1_000_000;

/// [`validate_dml_row_limit`] が範囲外の値を検出した際のエラー。`Display` には
/// 入力値と許容範囲のみを含める（テナント・行内容に触れない。fail-closed）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DmlRowLimitOutOfRange {
    pub value: usize,
}

impl std::fmt::Display for DmlRowLimitOutOfRange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "value {} is out of range {MIN_DML_ROW_LIMIT}..={MAX_DML_ROW_LIMIT}",
            self.value
        )
    }
}

impl std::error::Error for DmlRowLimitOutOfRange {}

/// `value` が [`MIN_DML_ROW_LIMIT`]`..=`[`MAX_DML_ROW_LIMIT`] の範囲内かを検証し、
/// `NonZeroUsize` へ変換する（Issue #997）。`wire-server` の CLI フラグ解析
/// （`--max-dml-affected-rows`・`--max-insert-rows`）が数値へパースした後に
/// この関数を呼び、範囲外を起動時に fail-closed で拒否する契約——本関数は
/// 文字列パース自体を担わない（untrusted な CLI 引数の数値パース自体は
/// 呼び出し元の責務。coding-rust.md「untrusted 入力の扱い」対応で、範囲判定
/// というドメイン知識だけを engine 側に集約する）。フラグ未指定（上限なし）を
/// 表す `None` は本関数の対象外——呼び出し元がフラグ未指定を検出した時点で
/// `DmlLimits` の該当フィールドへ直接 `None` を設定する。
pub fn validate_dml_row_limit(
    value: usize,
) -> Result<std::num::NonZeroUsize, DmlRowLimitOutOfRange> {
    if !(MIN_DML_ROW_LIMIT..=MAX_DML_ROW_LIMIT).contains(&value) {
        return Err(DmlRowLimitOutOfRange { value });
    }
    // `value >= MIN_DML_ROW_LIMIT == 1` を上の範囲検査で確定済みのため
    // `NonZeroUsize::new` は必ず `Some` になるが、`unwrap`/`expect`
    // （coding-rust.md「受信データ経路では unwrap/expect 禁止」）を避けて
    // fail-closed に倒す（原理的に到達しない分岐だが、将来の定数変更等で
    // 前提が崩れた場合でもパースエラーとして拒否し、パニックさせない）。
    std::num::NonZeroUsize::new(value).ok_or(DmlRowLimitOutOfRange { value })
}

/// プロセス全体の DML 行数上限 2 種をまとめて保持する値の入れ物。`core.rs::EngineCore::with_dml_limits` が
/// 受け取り、`wire-server` の起動時 CLI フラグからのみ設定する（セッション・テナント単位で差し替える経路は
/// 設けない。`crate::batch_limits::BatchLimits` と同じ起動時のプロセス構成値）。
///
/// **各フィールドは `None`＝上限なし（既定）**。`Some(NonZeroUsize)` は CLI フラグで明示指定した値
/// （[`validate_dml_row_limit`] が `1..=MAX_DML_ROW_LIMIT` を検証済み）。
///
/// - `max_affected_rows`: 述語形 UPDATE/DELETE の 1 文あたり影響行数上限
///   （[`check_dml_affected_rows_with_limit`] へ渡す）。
/// - `max_insert_rows_per_statement`: 複数行 `VALUES` の 1 文あたり行数上限
///   （`sql::allowlist::Parser::parse_insert` が構文段で判定する）。
///
/// 上限なしでも、資源上限は [`crate::tenant::MAX_SCANNED_ROWS`]（総走査行数。両フィールドの設定有無に関わらず
/// 常に適用。`--max-scanned-rows` で下げられる）・SQL 文長上限・wire 1 メッセージ上限・
/// 一括投入上限（`crate::batch_limits::BatchLimits`）が担保する。
#[derive(Debug, Clone, Copy, Default)]
pub struct DmlLimits {
    pub max_affected_rows: Option<std::num::NonZeroUsize>,
    pub max_insert_rows_per_statement: Option<std::num::NonZeroUsize>,
}

/// チャンク幅（1 チャンクの適用行数）の既定値（ADR `docs/design/partitioned-dml.md` §15.2）。
pub const DEFAULT_PARTITIONED_CHUNK_ROWS: usize = 1_000;
/// チャンク幅の指定可能範囲（`MAX_DML_ROW_LIMIT` と同じ）。
pub const MIN_PARTITIONED_CHUNK_ROWS: usize = 1;
pub const MAX_PARTITIONED_CHUNK_ROWS: usize = MAX_DML_ROW_LIMIT;
/// チャンクごとの走査予算の既定値（読み取り経路の可視行上限と同じ。§15.2）。
pub const DEFAULT_PARTITIONED_SCAN_BUDGET_ROWS: usize = 100_000;
pub const MIN_PARTITIONED_SCAN_BUDGET_ROWS: usize = 1;
/// 走査予算の上限（1 文の総走査行数上限 `MAX_SCANNED_ROWS` を超えない）。
pub const MAX_PARTITIONED_SCAN_BUDGET_ROWS: usize = crate::tenant::MAX_SCANNED_ROWS;
/// 1 チャンクの writer 保持時間の既定値（ミリ秒。§15.2）。
pub const DEFAULT_PARTITIONED_MAX_HOLD_MS: u64 = 1_000;
pub const MIN_PARTITIONED_MAX_HOLD_MS: u64 = 100;
pub const MAX_PARTITIONED_MAX_HOLD_MS: u64 = 5_000;
/// チャンク間隔（チャンク commit 後・次チャンク開始前の待機。ミリ秒）の既定値と範囲
/// （SQL-77、Issue #2071。0 は待たない）。上限は書き込み待機上限
/// （`storage::MAX_WRITE_LOCK_WAIT_MS`）と同じ値にそろえる。
pub const DEFAULT_PARTITIONED_CHUNK_INTERVAL_MS: u64 = 0;
pub const MIN_PARTITIONED_CHUNK_INTERVAL_MS: u64 = 0;
pub const MAX_PARTITIONED_CHUNK_INTERVAL_MS: u64 = crate::storage::MAX_WRITE_LOCK_WAIT_MS;
/// 1 回の実行の経過時間の上限（ミリ秒）の既定値と範囲（SQL-77、Issue #2072。0 は無効）。
/// ジョブ全体ではなく 1 回の実行にかかり、同じ `operation_id` の再送で 0 から数え直す。
pub const DEFAULT_PARTITIONED_MAX_RUN_MS: u64 = 0;
pub const MIN_PARTITIONED_MAX_RUN_MS: u64 = 0;
pub const MAX_PARTITIONED_MAX_RUN_MS: u64 = 86_400_000;
/// 中断記録数の上限の既定値と範囲（§15.2。CLI フラグは #1129）。
pub const DEFAULT_PARTITIONED_INTERRUPTED_RECORD_LIMIT: u64 = 1_000;
pub const MIN_PARTITIONED_INTERRUPTED_RECORD_LIMIT: u64 = 1;
pub const MAX_PARTITIONED_INTERRUPTED_RECORD_LIMIT: u64 = 1_000_000;
/// 分割実行の同時実行数（テナント単位）の既定値と範囲（§15.2。Issue #1129 で CLI フラグ確定）。
pub const DEFAULT_PARTITIONED_MAX_JOBS_PER_TENANT: usize = 1;
/// 分割実行の同時実行数（プロセス全体）の既定値（§15.2）。
pub const DEFAULT_PARTITIONED_MAX_JOBS_TOTAL: usize = 4;
pub const MIN_PARTITIONED_MAX_JOBS: usize = 1;
/// 同時実行数の上限値。wire-server の最大接続数（`limits::MAX_CONNECTIONS`）と同じ値に
/// 揃える（一致は wire-server 側のテストで固定する。engine から wire-server へ依存しない）。
pub const MAX_PARTITIONED_JOBS: usize = 64;

/// [`PartitionedDmlLimits`] の各値の範囲外を示すエラー。`Display` には項目名・入力値・
/// 許容範囲だけを含める（テナント・行内容に触れない。fail-closed）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartitionedDmlLimitsError {
    item: &'static str,
    value: u64,
    min: u64,
    max: u64,
}

impl std::fmt::Display for PartitionedDmlLimitsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} value {} is out of range {}..={}",
            self.item, self.value, self.min, self.max
        )
    }
}

impl std::error::Error for PartitionedDmlLimitsError {}

fn partitioned_range_check(
    item: &'static str,
    value: u64,
    min: u64,
    max: u64,
) -> Result<(), PartitionedDmlLimitsError> {
    if (min..=max).contains(&value) {
        Ok(())
    } else {
        Err(PartitionedDmlLimitsError {
            item,
            value,
            min,
            max,
        })
    }
}

/// チャンク幅を検証して `NonZeroUsize` へ変換する（wire-server の CLI 解析から呼ばれる）。
pub fn validate_partitioned_chunk_rows(
    value: usize,
) -> Result<std::num::NonZeroUsize, PartitionedDmlLimitsError> {
    let v = u64::try_from(value).unwrap_or(u64::MAX);
    partitioned_range_check(
        "partitioned chunk rows",
        v,
        MIN_PARTITIONED_CHUNK_ROWS as u64,
        MAX_PARTITIONED_CHUNK_ROWS as u64,
    )?;
    std::num::NonZeroUsize::new(value).ok_or(PartitionedDmlLimitsError {
        item: "partitioned chunk rows",
        value: v,
        min: MIN_PARTITIONED_CHUNK_ROWS as u64,
        max: MAX_PARTITIONED_CHUNK_ROWS as u64,
    })
}

/// チャンクごとの走査予算を検証して `NonZeroUsize` へ変換する。
pub fn validate_partitioned_scan_budget(
    value: usize,
) -> Result<std::num::NonZeroUsize, PartitionedDmlLimitsError> {
    let v = u64::try_from(value).unwrap_or(u64::MAX);
    partitioned_range_check(
        "partitioned scan budget",
        v,
        MIN_PARTITIONED_SCAN_BUDGET_ROWS as u64,
        MAX_PARTITIONED_SCAN_BUDGET_ROWS as u64,
    )?;
    std::num::NonZeroUsize::new(value).ok_or(PartitionedDmlLimitsError {
        item: "partitioned scan budget",
        value: v,
        min: MIN_PARTITIONED_SCAN_BUDGET_ROWS as u64,
        max: MAX_PARTITIONED_SCAN_BUDGET_ROWS as u64,
    })
}

/// 同時実行数（テナント単位・全体のいずれにも使う）を検証して `NonZeroUsize` へ変換する。
pub fn validate_partitioned_max_jobs(
    item: &'static str,
    value: usize,
) -> Result<std::num::NonZeroUsize, PartitionedDmlLimitsError> {
    let v = u64::try_from(value).unwrap_or(u64::MAX);
    partitioned_range_check(
        item,
        v,
        MIN_PARTITIONED_MAX_JOBS as u64,
        MAX_PARTITIONED_JOBS as u64,
    )?;
    std::num::NonZeroUsize::new(value).ok_or(PartitionedDmlLimitsError {
        item,
        value: v,
        min: MIN_PARTITIONED_MAX_JOBS as u64,
        max: MAX_PARTITIONED_JOBS as u64,
    })
}

/// 中断記録数の上限を検証して `NonZeroU64` へ変換する（wire-server の CLI 解析から呼ばれる）。
pub fn validate_partitioned_interrupted_record_limit(
    value: u64,
) -> Result<std::num::NonZeroU64, PartitionedDmlLimitsError> {
    partitioned_range_check(
        "partitioned interrupted record limit",
        value,
        MIN_PARTITIONED_INTERRUPTED_RECORD_LIMIT,
        MAX_PARTITIONED_INTERRUPTED_RECORD_LIMIT,
    )?;
    std::num::NonZeroU64::new(value).ok_or(PartitionedDmlLimitsError {
        item: "partitioned interrupted record limit",
        value,
        min: MIN_PARTITIONED_INTERRUPTED_RECORD_LIMIT,
        max: MAX_PARTITIONED_INTERRUPTED_RECORD_LIMIT,
    })
}

/// writer 保持時間（ミリ秒）を検証して `Duration` へ変換する。
pub fn validate_partitioned_max_hold_ms(
    value: u64,
) -> Result<std::time::Duration, PartitionedDmlLimitsError> {
    partitioned_range_check(
        "partitioned max hold ms",
        value,
        MIN_PARTITIONED_MAX_HOLD_MS,
        MAX_PARTITIONED_MAX_HOLD_MS,
    )?;
    Ok(std::time::Duration::from_millis(value))
}

/// チャンク間隔（ミリ秒）を検証して `Duration` へ変換する。CLI フラグの解析（Issue #2073）から
/// 呼ばれる想定の公開検証関数。
pub fn validate_partitioned_chunk_interval_ms(
    value: u64,
) -> Result<std::time::Duration, PartitionedDmlLimitsError> {
    partitioned_range_check(
        "partitioned chunk interval ms",
        value,
        MIN_PARTITIONED_CHUNK_INTERVAL_MS,
        MAX_PARTITIONED_CHUNK_INTERVAL_MS,
    )?;
    Ok(std::time::Duration::from_millis(value))
}

/// 1 回の実行の時間上限（ミリ秒）を検証して `Duration` へ変換する（0 は無効）。CLI フラグの
/// 解析（Issue #2073）から呼ばれる想定の公開検証関数。
pub fn validate_partitioned_max_run_ms(
    value: u64,
) -> Result<std::time::Duration, PartitionedDmlLimitsError> {
    partitioned_range_check(
        "partitioned max run ms",
        value,
        MIN_PARTITIONED_MAX_RUN_MS,
        MAX_PARTITIONED_MAX_RUN_MS,
    )?;
    Ok(std::time::Duration::from_millis(value))
}

/// 述語形 UPDATE／DELETE の分割実行（ADR `docs/design/partitioned-dml.md` §15.2）の
/// プロセス全体の設定値。`core.rs::EngineCore::with_partitioned_dml_limits` が受け取り、
/// `wire-server` の起動時 CLI フラグからのみ設定する（[`DmlLimits`] と同じ「起動時に
/// 1 回だけ設定するプロセス構成値」。セッション・テナント単位の差し替えは設けない）。
/// 範囲検証は各 `validate_partitioned_*` と [`Self::validate`]（起動時検証の唯一の
/// 入口。同時実行数の組合せ制約は #1129 でここへ足す）が担う。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PartitionedDmlLimits {
    /// 1 チャンクの適用行数（既定 1,000。`1..=1,000,000`）。
    pub chunk_rows: std::num::NonZeroUsize,
    /// 1 チャンクの走査行数の予算（既定 100,000。`1..=MAX_SCANNED_ROWS`）。
    pub scan_budget_rows: std::num::NonZeroUsize,
    /// 1 チャンクの writer 保持時間の上限（既定 1 秒。`100..=5,000` ms）。
    pub max_writer_hold: std::time::Duration,
    /// チャンク commit 後・次チャンク開始前の待機（既定 0＝待たない。`0..=60,000` ms。SQL-77）。
    /// 待機中は writer を保持せず、取り消しと文の期限を小刻みに確認する。
    pub chunk_interval: std::time::Duration,
    /// 1 回の実行の経過時間の上限（既定 0＝無効。`0..=86,400,000` ms。SQL-77、Issue #2072）。
    /// ジョブ全体ではなく 1 回の実行にかかり、超えるとチャンク境界で止めて `VD001` を返す。
    /// 同じ `operation_id` の再送は 0 から数え直す。
    pub max_run_time: std::time::Duration,
    /// `(tenant, table)` 単位の中断記録数の上限（既定 1,000。`1..=1,000,000`）。
    pub interrupted_record_limit: std::num::NonZeroU64,
    /// テナント単位の同時実行数の上限（既定 1。`1..=64`。全体の上限以下）。
    pub max_jobs_per_tenant: std::num::NonZeroUsize,
    /// プロセス全体の同時実行数の上限（既定 4。`1..=64`）。
    pub max_jobs_total: std::num::NonZeroUsize,
}

impl Default for PartitionedDmlLimits {
    fn default() -> Self {
        // 既定値は定数で範囲内・非 0 のため `new` は必ず `Some` だが、`unwrap` を避け
        // 万一前提が崩れても最小値へ倒す（panic させない）。
        Self {
            chunk_rows: std::num::NonZeroUsize::new(DEFAULT_PARTITIONED_CHUNK_ROWS)
                .unwrap_or(std::num::NonZeroUsize::MIN),
            scan_budget_rows: std::num::NonZeroUsize::new(DEFAULT_PARTITIONED_SCAN_BUDGET_ROWS)
                .unwrap_or(std::num::NonZeroUsize::MIN),
            max_writer_hold: std::time::Duration::from_millis(DEFAULT_PARTITIONED_MAX_HOLD_MS),
            chunk_interval: std::time::Duration::from_millis(DEFAULT_PARTITIONED_CHUNK_INTERVAL_MS),
            max_run_time: std::time::Duration::from_millis(DEFAULT_PARTITIONED_MAX_RUN_MS),
            interrupted_record_limit: std::num::NonZeroU64::new(
                DEFAULT_PARTITIONED_INTERRUPTED_RECORD_LIMIT,
            )
            .unwrap_or(std::num::NonZeroU64::MIN),
            max_jobs_per_tenant: std::num::NonZeroUsize::new(
                DEFAULT_PARTITIONED_MAX_JOBS_PER_TENANT,
            )
            .unwrap_or(std::num::NonZeroUsize::MIN),
            max_jobs_total: std::num::NonZeroUsize::new(DEFAULT_PARTITIONED_MAX_JOBS_TOTAL)
                .unwrap_or(std::num::NonZeroUsize::MIN),
        }
    }
}

impl PartitionedDmlLimits {
    /// 全項目の範囲を再検証する（起動時検証の唯一の入口。範囲外は fail-closed で
    /// 起動を拒否する側が使う）。
    pub fn validate(&self) -> Result<(), PartitionedDmlLimitsError> {
        validate_partitioned_chunk_rows(self.chunk_rows.get())?;
        validate_partitioned_scan_budget(self.scan_budget_rows.get())?;
        let hold_ms = u64::try_from(self.max_writer_hold.as_millis()).unwrap_or(u64::MAX);
        validate_partitioned_max_hold_ms(hold_ms)?;
        let interval_ms = u64::try_from(self.chunk_interval.as_millis()).unwrap_or(u64::MAX);
        validate_partitioned_chunk_interval_ms(interval_ms)?;
        let run_ms = u64::try_from(self.max_run_time.as_millis()).unwrap_or(u64::MAX);
        validate_partitioned_max_run_ms(run_ms)?;
        validate_partitioned_interrupted_record_limit(self.interrupted_record_limit.get())?;
        validate_partitioned_max_jobs(
            "partitioned max jobs per tenant",
            self.max_jobs_per_tenant.get(),
        )?;
        validate_partitioned_max_jobs("partitioned max jobs", self.max_jobs_total.get())?;
        // 組合せ制約: テナント単位の上限が全体の上限を超える構成は意味を成さないため、
        // 起動時に fail-closed で拒否する。
        if self.max_jobs_per_tenant > self.max_jobs_total {
            return Err(PartitionedDmlLimitsError {
                item: "partitioned max jobs per tenant (must not exceed partitioned max jobs)",
                value: u64::try_from(self.max_jobs_per_tenant.get()).unwrap_or(u64::MAX),
                min: MIN_PARTITIONED_MAX_JOBS as u64,
                max: u64::try_from(self.max_jobs_total.get()).unwrap_or(u64::MAX),
            });
        }
        Ok(())
    }
}

/// 束縛済みの述語つき `UPDATE` 文（SQL-19、TASK-192・Issue #869。実行結線は
/// Issue #871 の担当）。[`BoundUpdate`]（単一行・id 指定形）とは別型として扱う
/// （[`BoundUpdateForm`] 参照）。
///
/// フィールドは `pub(crate)` のまま公開しない（[`BoundScan`] と同じ作法）。
/// [`Self::new`] も `pub(crate)` の raw constructor であり、クレート外からは
/// 呼べない（詳細は [`Self::new`] のドキュメント参照）。クレート外からは
/// アクセサーメソッド経由で読み取るのみで、構築は [`bind_update_form`] の
/// ような検証済み公開束縛 API を経由してのみ可能（NoSQL 表層の `update` op・
/// Issue #876 が直接束縛の入口を必要とする場合も、同じ検証を実施する別の
/// 公開 API を新設し、本 `new` はその内部実装としてのみ使う）。
///
/// `expr_filter_programs`（ステップ列コンパイル済み実行形。Issue #353 と同型）は
/// 本型では保持しない。実行結線（#871）が候補行確定後に
/// `crate::sql::expr_program::ExprProgram::compile` で都度コンパイルする契約
/// （束縛時点では行ループを持たないため、コンパイル結果を保持しても
/// 使う読み手が本 Issue の範囲には存在しない）。
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct BoundPredicateUpdate {
    pub(crate) table: String,
    /// SET 句の (`schema.columns` の列インデックス, 束縛済み値) 対応。宣言順を
    /// 保持する（[`BoundUpdate::assignments`] と同じ契約）。
    pub(crate) assignments: Vec<(usize, crate::row_codec::Value)>,
    /// SET 句のうち右辺が式のもの（[`BoundUpdate::set_exprs`] と同じ契約。Issue #1544）。
    pub(crate) set_exprs: Vec<(usize, crate::sql::set_expr::BoundSetExpr)>,
    /// SCALAR 段で適用するメタデータフィルタ一覧（等価・前方一致、TASK-147・EXT-3）。
    pub(crate) metadata_filters: Vec<MetadataFilter>,
    /// `WHERE` の式述語（TASK-79・SQL-9）。UDF インライン展開済み。
    pub(crate) expr_filters: Vec<crate::sql::udf_call::BoundExpr>,
    /// `WHERE` の `OR` 群（TASK-208・SQL-24、Issue #912）。
    pub(crate) or_filters: Vec<crate::sql::where_tree::BoundOrGroup>,
    pub(crate) operation_id: Option<OperationId>,
}

impl BoundPredicateUpdate {
    /// クレート内限定の raw constructor（値の意味論検証を強制しない）。
    ///
    /// **`pub` にしない**: [`bind_update_form`] が要求する安全性検証
    /// （`bind_set_assignments` による `id`／`tenant_id`／`visibility` 列への
    /// SET 拒否、`metadata_filters`・`expr_filters` が両方空＝実質無条件更新の
    /// 拒否、`LedgerMode::Ledgered` 下での `operation_id` 必須化は
    /// [`crate::sql::allowlist::validate_update_form`] が `ValidatedUpdateForm` の
    /// 構築時点で強制する）は、これらの検査を経ていない生のフィールドを
    /// そのまま受け取れる公開 constructor を crate 外へ晒した時点で迂回可能に
    /// なる（[`BoundScan::new`] は読み取り専用でありこの意味の安全性検査を
    /// 持たないため同じ設計にはしない）。NoSQL 表層の `update` op
    /// （Issue #876）が SQL テキストを経由しない直接束縛の入口を必要とする
    /// 場合は、[`bind_update_form`] と同じ検証（SET／述語／`operation_id`）を
    /// 必ず実施したうえで [`BoundPredicateUpdate`] を返す**別の**公開 API を
    /// 新設し、本 `new` はその内部実装としてのみ使うこと。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        table: String,
        assignments: Vec<(usize, crate::row_codec::Value)>,
        set_exprs: Vec<(usize, crate::sql::set_expr::BoundSetExpr)>,
        metadata_filters: Vec<MetadataFilter>,
        expr_filters: Vec<crate::sql::udf_call::BoundExpr>,
        or_filters: Vec<crate::sql::where_tree::BoundOrGroup>,
        operation_id: Option<OperationId>,
    ) -> Self {
        Self {
            table,
            assignments,
            set_exprs,
            metadata_filters,
            expr_filters,
            or_filters,
            operation_id,
        }
    }

    /// 束縛対象のテーブル名。
    pub fn table(&self) -> &str {
        &self.table
    }

    /// SET 句の (列インデックス, 束縛済み値) 対応（宣言順）。
    pub fn assignments(&self) -> &[(usize, crate::row_codec::Value)] {
        &self.assignments
    }

    /// SET 句のうち右辺が式のもの（`WHERE` 適用後の各行で更新前の行値に対して評価する。
    /// Issue #1544・SQL-45 のポインタ）。
    pub(crate) fn set_exprs(&self) -> &[(usize, crate::sql::set_expr::BoundSetExpr)] {
        &self.set_exprs
    }

    /// SCALAR 段で適用するメタデータフィルタ一覧。
    pub fn metadata_filters(&self) -> &[MetadataFilter] {
        &self.metadata_filters
    }

    /// `WHERE` の式述語（UDF インライン展開済み）。
    pub fn expr_filters(&self) -> &[crate::sql::udf_call::BoundExpr] {
        &self.expr_filters
    }

    /// `WHERE` の `OR` 群（TASK-208・SQL-24、Issue #912）。
    pub fn or_filters(&self) -> &[crate::sql::where_tree::BoundOrGroup] {
        &self.or_filters
    }

    /// 文末専用句で搬送された、検証済みの `operation_id`。
    pub fn operation_id(&self) -> Option<&OperationId> {
        self.operation_id.as_ref()
    }
}

/// [`bind_update_form`] の戻り値。`UPDATE` の `WHERE` 句が単一行・id 指定形
/// （SQL-17）か述語形（SQL-19）かで variant を分ける（[`crate::sql::allowlist::
/// ValidatedUpdateForm`] と対になる束縛結果）。
#[derive(Debug, Clone, PartialEq)]
pub enum BoundUpdateForm {
    Single(BoundUpdate),
    Predicate(BoundPredicateUpdate),
}

/// [`crate::sql::allowlist::ValidatedUpdateForm`] を `schema`・UDF レジストリ
/// `udfs` と照合して [`BoundUpdateForm`] へ束縛する（SQL-19、TASK-192・
/// Issue #869 の公開 API）。`Single` 腕は既存 [`bind_update`] と完全に同一の
/// `BoundUpdate` を返す（SET 束縛を [`bind_set_assignments`] で共有するため）。
///
/// `Predicate` 腕は SET 束縛の後、`WHERE` 述語列を [`bind_where_predicates`]
/// （`SELECT`・集計 `SELECT`・広域取得 `SELECT` と同一の意味論。`VECTOR` 列への
/// 等価／前方一致は `declarative_filter` が `22000`、述語件数は既存の
/// `MAX_METADATA_FILTERS`〔54000〕、式ノードは `MAX_EXPR_NODES` が頭打ちにする）
/// で束縛する。フィルタが全空（`visible()` 単独・恒真形）でも受理する（SQL-36・
/// SQL-41、Issue #1744。RLS は暗黙適用、影響行数上限は実行段が判定する）。
pub fn bind_update_form(
    stmt: &crate::sql::allowlist::ValidatedUpdateForm,
    schema: &TableSchema,
    udfs: &crate::sql::udf_call::UdfRegistry,
) -> Result<BoundUpdateForm, SqlSurfaceError> {
    use crate::sql::allowlist::ValidatedUpdateForm;

    match stmt {
        ValidatedUpdateForm::Single(single) => {
            Ok(BoundUpdateForm::Single(bind_update(single, schema)?))
        }
        ValidatedUpdateForm::Predicate(predicate) => Ok(BoundUpdateForm::Predicate(
            bind_predicate_update(predicate, schema, udfs)?,
        )),
    }
}

/// [`bind_update_form`] の `Predicate` 分岐が呼ぶ束縛本体（Issue #1062 で
/// 抽出。SQL 表層の述語形 `UPDATE`（[`crate::sql::allowlist::
/// ValidatedUpdateForm::Predicate`]）と、NoSQL 表層の `update` op `filter`
/// （述語形。TASK-186・NOSQL-12）が [`crate::core::EngineCore::
/// execute_bound_predicate_update_in_session`] 経由で共有する唯一の束縛経路
/// （第 2 の実行器を作らない設計）。[`bind_predicate_delete`] と対になる。
pub(crate) fn bind_predicate_update(
    predicate: &crate::sql::allowlist::ValidatedPredicateUpdate,
    schema: &TableSchema,
    udfs: &crate::sql::udf_call::UdfRegistry,
) -> Result<BoundPredicateUpdate, SqlSurfaceError> {
    let (assignments, set_exprs) = bind_set_assignments(&predicate.assignments, schema)?;

    let mut node_budget = crate::sql::udf_call::MAX_EXPR_NODES;
    let (metadata_filters, expr_filters, _rls_predicate_present, or_filters) =
        bind_where_predicates(
            &predicate.where_predicates,
            schema,
            udfs,
            &mut node_budget,
            &[],
        )?;

    // SQL-36・SQL-41（Issue #1744）: フィルタ全空（`visible()` 単独・恒真形）も
    // 受理する。理由と歯止めは [`bind_predicate_delete`] と同じ（RLS は暗黙適用・
    // 上限は実行段の `check_dml_affected_rows_with_limit`）。

    Ok(BoundPredicateUpdate::new(
        predicate.table_name.clone(),
        assignments,
        set_exprs,
        metadata_filters,
        expr_filters,
        or_filters,
        predicate.operation_id.clone(),
    ))
}

/// ファイル形 `INSERT` の束縛結果（TASK-120・対象ビヘイビア: INDEX-1, INDEX-2）。
///
/// `sql::exec::execute_file_insert` → `incremental::index_file` へ渡され、`path`/`body`
/// はそのままチャンク化の入力になる（`incremental.rs` モジュールドキュメント参照）。
/// `template_values` はスキーマ列順で、`path`/`body`/VECTOR 列の位置は必ず
/// `Value::Null`（各チャンク行の構築時に上書きされるプレースホルダ。本文全文を
/// 残さないことでチャンク数分の複製増幅を避ける）、それ以外の Text 列
/// （例 `lang`）は全チャンク行へ複製される値を保持する。
#[derive(Debug, Clone)]
pub struct BoundFileInsert {
    pub table: String,
    pub path: String,
    pub body: String,
    pub path_column_index: usize,
    pub body_column_index: usize,
    pub vector_column_index: usize,
    pub template_values: Vec<crate::row_codec::Value>,
    /// 省略列へ `DEFAULT` を適用した列の `schema.columns` 上の位置（Issue #1629）。
    /// `template_values` には既定値が入るが、内容照合ハッシュはこれらの列を材料から除外する
    /// （DEFAULT の変更を挟んだ再送を一致させるため。行形 `INSERT` と同じ規則）。
    pub default_applied_columns: Vec<usize>,
    /// TASK-92（RECOVER-1）: [`BoundInsert::operation_id`] と同じく
    /// `ValidatedInsert.operation_id` をそのまま素通しする（行形・ファイル形で
    /// `sql::allowlist::validate_insert` の必須化ガードを共有するため、
    /// `LedgerMode::Ledgered`（`--require-operation-id`）では常に `Some`）。
    pub operation_id: Option<OperationId>,
}

/// [`OnConflictAction::DoUpdate`] の SET 右辺を束縛した形（SQL-20・TASK-193、
/// Issue #872）。`EXCLUDED.<col>` は新規挿入しようとした行（[`BoundUpsert::
/// rows`] の対応する行）の `values` 列インデックス参照へ束縛する（実行時に
/// 都度列名を引き直さない）。
#[derive(Debug, Clone, PartialEq)]
pub enum BoundUpsertValue {
    /// `BoundInsert::values` の列インデックス（同じ行の束縛済み値を指す）。
    Excluded(usize),
    Literal(crate::row_codec::Value),
    /// `<col> = <col> + <operand>`（SQL-49、Issue #2425）。左辺の列 index は外側タプルの
    /// 代入先と同じ。衝突した可視な既存行の値（pre-image）へ加算する。
    Add(BoundUpsertAddOperand),
    /// 一般の値式（SQL-49、Issue #1739）。既存行（pre-image）と `EXCLUDED` を並べた合成
    /// スキーマ上で束縛済み。評価は `tenant` が所有・可視と確定した衝突行に対してだけ行う。
    Expr(crate::sql::upsert_expr::BoundUpsertExpr),
}

/// [`BoundUpsertValue::Add`] の右オペランド（Issue #2425）。
#[derive(Debug, Clone, PartialEq)]
pub enum BoundUpsertAddOperand {
    /// 代入先の型に合わせて束縛した数値（整数は `BigInt`、浮動小数は `Double`）。
    Literal(crate::row_codec::Value),
    /// `BoundInsert::values` の列インデックス（`EXCLUDED.<col>`）。
    Excluded(usize),
}

/// 束縛済みの `ON CONFLICT (id) DO NOTHING | DO UPDATE SET ...`（SQL-20・
/// TASK-193、Issue #872）。
#[derive(Debug, Clone, PartialEq)]
pub enum BoundConflictAction {
    DoNothing,
    /// (`schema.columns` の対象列インデックス, 右辺) 対応。宣言順を保持する
    /// （[`BoundUpdate::assignments`] と同じ契約）。
    ///
    /// `condition` は `DO UPDATE SET ... WHERE <条件>` の述語列（SQL-49 (3)、Issue #1740。
    /// 空なら `WHERE` なし）。束縛段で `sql::upsert_where` が検証済みで、実行段が文ごとに
    /// コンパイルし直して評価する。
    DoUpdate {
        assignments: Vec<(usize, BoundUpsertValue)>,
        condition: Vec<WherePredicate>,
    },
}

/// 束縛済みの `ON CONFLICT` 対象（TABLE-16、Issue #1074。`sql::allowlist::
/// OnConflictClause::target` をスキーマ照合して解決した形）。
#[derive(Debug, Clone, PartialEq)]
pub enum BoundConflictTarget {
    /// `ON CONFLICT (id)`（本 Issue〔#1074〕導入前の唯一の受理形。挙動・応答は
    /// 完全に不変）。
    RowId,
    /// `ON CONFLICT (<col>[, <col>]*)` が、宣言済み UNIQUE 制約のいずれか
    /// （`schema.unique_constraints()`）または PRIMARY KEY（`schema.primary_key()`。
    /// SQL-49、Issue #1707）の構成列**集合**と一致した場合の解決結果。
    /// `Vec<usize>` は `schema.columns` に対する論理インデックスで、**解決した
    /// 制約（PRIMARY KEY は宣言）の宣言順**（対象リストに書いた順ではない。`(a,b)` と `(b,a)` は
    /// 同じ制約に解決され、同じ並びになる——`content_hash::for_typed_upsert`
    /// の再送判定・golden ハッシュがこの順序に依存する）。
    Unique(Vec<usize>),
    /// 対象省略の `ON CONFLICT DO NOTHING`（SQL-49、Issue #1736）。行キー・PRIMARY KEY・
    /// UNIQUE 制約・UNIQUE 索引のどれに違反した行も、その行だけを飛ばす。`DO NOTHING`
    /// 専用（`DO UPDATE` との組は構文段・束縛段の両方で `42601`）。
    AnyUnique,
}

/// 束縛済みの UPSERT 文（SQL-20・TASK-193、Issue #872。実行結線は
/// `sql::exec::execute_upsert`）。`rows` は [`bind_insert_row`] で個別に束縛
/// 済みの行（行数に関わらず 1 件以上）で、`action` は全行が共有する衝突分岐
/// （`ValidatedInsert` 由来のため構造的に同一テーブル・同一 `operation_id`）。
#[derive(Debug, Clone, PartialEq)]
pub struct BoundUpsert {
    pub table: String,
    pub rows: Vec<BoundInsert>,
    /// 衝突判定の対象（TABLE-16、Issue #1074）。
    pub target: BoundConflictTarget,
    pub action: BoundConflictAction,
    pub operation_id: Option<OperationId>,
}

/// [`bind_insert_form`] の束縛結果。行形（既存の 1 行 1 ID `INSERT`）・複数行形
/// （SQL-16、TASK-190。複数行 `VALUES` を持つ行形）・ファイル形（TASK-120。
/// サーバー側チャンク化・ベクトル化を経由する `INSERT`）・UPSERT（SQL-20・
/// TASK-193、Issue #872）を区別する。
#[derive(Debug, Clone)]
pub enum BoundInsertForm {
    Row(BoundInsert),
    /// 複数行 `VALUES (...), (...), ...`（SQL-16、TASK-190）を束縛した行の並び
    /// （投入順を保持）。全行が同一テーブル・同一 `operation_id`
    /// （`ValidatedInsert` 由来のため構造的に保証される）。実行は
    /// `sql::exec::execute_insert_batch_with_schema` が NoSQL 表層の `rows[]`
    /// （NOSQL-6・TASK-178）と共有する（第 2 の書き込み経路を作らない）。
    RowBatch(Vec<BoundInsert>),
    File(BoundFileInsert),
    /// `ON CONFLICT (id) DO NOTHING | DO UPDATE SET ...`（SQL-20・TASK-193、
    /// Issue #872）。単一行・複数行 `VALUES` のいずれも本 variant を経由する
    /// （`Row`／`RowBatch` とは独立。`ON CONFLICT` の有無で分岐する）。
    Upsert(BoundUpsert),
}

/// ファイル形 INSERT（`path`／`body` 列）の判別（[`bind_insert_form`] と [`insert_omits_pseudo_id`] が共有）。
fn is_file_form_shape(stmt: &ValidatedInsert, schema: &TableSchema) -> bool {
    // ファイル形の判別に使う `id` は疑似列 `id` のみ（採番方式の表の宣言した `id` 列は通常の列）。
    let has_id = schema.has_pseudo_id() && stmt.columns.iter().any(|c| c == "id");
    let has_vector_column = stmt.columns.iter().any(|c| {
        schema
            .columns
            .iter()
            .any(|sc| &sc.name == c && matches!(sc.ty, ColumnType::Vector(_)))
    });
    let has_path = stmt.columns.iter().any(|c| c == "path");
    let has_body = stmt.columns.iter().any(|c| c == "body");
    // ファイル形は疑似列 `id` を持つ従来方式の表だけが対象（TABLE-23・Issue #2199）。採番方式の表の
    // `path`／`body` 列は通常の列で、行形の INSERT として束縛する（ファイル形の行 id 導出は従来方式の
    // 行 id 前提のため、採番方式の表では未対応）。
    schema.has_pseudo_id() && !has_id && !has_vector_column && has_path && has_body
}

/// 行形 INSERT が移行済み表の疑似列 `id` を省略しているか（Issue #1699）。ビュー経由の INSERT が
/// 基表の `id` 省略を `0A000` で拒否する判定に使う（`WITH CHECK OPTION` の検査時点と採番値の関係を
/// 検証し切れていないため、受理は後続 Issue。ADR `docs/design/migrated-id-identity.md` D9）。
pub(crate) fn insert_omits_pseudo_id(stmt: &ValidatedInsert, schema: &TableSchema) -> bool {
    // 値位置の `DEFAULT`（SQL-50・Issue #1730）も列リストからの省略と同じ採番を引き起こすため、
    // どれかの行で `id` の位置が `DEFAULT` の場合も省略として扱う（D9 の拒否をすり抜けさせない）。
    let id_pos = stmt.columns.iter().position(|c| c == "id");
    let id_value_is_default = id_pos.is_some_and(|pos| {
        stmt.rows
            .iter()
            .any(|row| matches!(row.get(pos), Some(InsertLiteral::Default)))
    });
    schema.is_migrated_id()
        && (id_pos.is_none() || id_value_is_default)
        && !is_file_form_shape(stmt, schema)
}

/// 列リスト省略の `INSERT` を、表の宣言順の先頭 `width` 列へ展開する共有ヘルパー
/// （SQL-50・Issue #1730 の `VALUES` 形と、SQL-51・Issue #2613 の `INSERT ... SELECT` が共有する）。
/// 疑似 `id`（`lookup_star_columns_of`）が先頭。展開結果に `id` が 2 回現れる表は曖昧なまま選ばず
/// `0A000`、`width` が列数を超えると `42601`。少ない場合は先頭から当て、残りは呼び出し側の
/// `DEFAULT` 補完へ回る（PostgreSQL と同じ）。
pub(crate) fn expand_omitted_insert_columns(
    schema: &TableSchema,
    width: usize,
) -> Result<Vec<String>, SqlSurfaceError> {
    let star = crate::catalog::lookup_star_columns_of(schema);
    if star.iter().filter(|c| c.as_str() == "id").count() > 1 {
        return Err(SqlSurfaceError::feature_not_supported(
            "INSERT without a column list is not supported for a table with an id column \
             besides the id pseudo-column",
        ));
    }
    if width > star.len() {
        return Err(SqlSurfaceError::unsupported(
            "INSERT has more expressions than target columns",
        ));
    }
    Ok(star.into_iter().take(width).collect())
}

/// 列リスト省略の `INSERT INTO t VALUES (...)`（[`ValidatedInsert::columns_omitted`]。SQL-50・
/// Issue #1730）を、表の宣言順の明示列リストへ展開する。`bind_insert_form`・`bind_insert_impl` の
/// 入口で呼び、以降の束縛は明示列リストの文と同じ経路になる（内容照合ハッシュも列名で材料化されるため
/// 列を明示した文と同一になる）。展開は `SELECT *` と同じ [`crate::catalog::lookup_star_columns_of`]
/// （疑似 `id` が先頭）で、束縛と同じスキーマのスナップショットを使うため TOCTOU が無い。
///
/// - 値の個数が展開後の列数より多い: `42601`。少ない場合は先頭から当て、残りは省略列として
///   DEFAULT 補完へ回る（PostgreSQL と同じ）
/// - 行の長さが揃わない: `42601`（構文段が検査済みの防御的再検査）
/// - 展開結果に `id` が 2 回現れる（疑似 `id` と実カラム `id` の併存）: 曖昧なまま選ばず `0A000`
fn resolve_omitted_column_list<'a>(
    stmt: &'a ValidatedInsert,
    schema: &TableSchema,
) -> Result<std::borrow::Cow<'a, ValidatedInsert>, SqlSurfaceError> {
    if !stmt.columns_omitted {
        return Ok(std::borrow::Cow::Borrowed(stmt));
    }
    let width = stmt.rows.first().map_or(0, Vec::len);
    if stmt.rows.iter().any(|row| row.len() != width) {
        return Err(SqlSurfaceError::unsupported(
            "VALUES lists must all be the same length",
        ));
    }
    let columns = expand_omitted_insert_columns(schema, width)?;
    let mut expanded = stmt.clone();
    expanded.columns = columns;
    expanded.columns_omitted = false;
    Ok(std::borrow::Cow::Owned(expanded))
}

/// `ValidatedInsert` の列リストから行形・ファイル形いずれの `INSERT` かを束縛段階で判別し、
/// 対応する束縛結果を返す（INDEX-1・INDEX-2・SQL-16）。許可リスト・構文は両形で共通で、本関数だけが
/// 形を分岐させる。
///
/// ファイル形は次をすべて満たす場合のみ（行数には依存しない）: 列リストに疑似列 `id` を含まず、
/// スキーマ上 `VECTOR` 型の列を含まず、Text 列 `path` と `body` を両方含む。いずれかが欠ければ行形。
///
/// - ファイル形で複数行 `VALUES` を持つ文は `42601` で拒否する（複数ファイル投入は
///   [`crate::sql::exec::execute_insert_batch`] 系の別経路）。
/// - 行形は `stmt.rows.len() == 1` なら [`bind_insert`] へ委譲し、`> 1` なら各行を束縛して
///   [`BoundInsertForm::RowBatch`] を返す。束縛失敗は全体を `Err` とし、部分成功はしない。
pub fn bind_insert_form(
    stmt: &ValidatedInsert,
    schema: &TableSchema,
) -> Result<BoundInsertForm, SqlSurfaceError> {
    // 列リスト省略は最初に明示列リストへ展開する（SQL-50・Issue #1730）。以降の判別・束縛は
    // 展開後の文だけを見る（展開後は疑似 `id` を含むため、ファイル形とは判定されない）。
    let expanded = resolve_omitted_column_list(stmt, schema)?;
    let stmt: &ValidatedInsert = &expanded;
    let is_file_form_shape = is_file_form_shape(stmt, schema);

    // `ON CONFLICT ...`（SQL-20・TASK-193、Issue #872）は判別規則より前に分岐
    // する（ファイル形との併用は明示的に `42601` で拒否し、行形との併用は
    // 行数に関わらず必ず `bind_upsert_form` を経由させる）。
    if let Some(clause) = &stmt.on_conflict {
        if is_file_form_shape {
            return Err(SqlSurfaceError::unsupported(
                "ON CONFLICT is not supported for file-form INSERT (path/body columns)",
            ));
        }
        return bind_upsert_form(stmt, clause, schema);
    }

    if is_file_form_shape {
        if stmt.rows.len() > 1 {
            return Err(SqlSurfaceError::unsupported(
                "multi-row VALUES is not supported for file-form INSERT (path/body columns)",
            ));
        }
        bind_file_insert(stmt, schema).map(BoundInsertForm::File)
    } else if stmt.rows.len() <= 1 {
        bind_insert_impl(stmt, schema, true, IdOmission::Identity).map(BoundInsertForm::Row)
    } else {
        let mut bounds: Vec<BoundInsert> = Vec::new();
        bounds.try_reserve_exact(stmt.rows.len()).map_err(|_| {
            SqlSurfaceError::payload_too_large("failed to reserve INSERT row batch buffer")
        })?;
        for values in &stmt.rows {
            bounds.push(bind_insert_row(
                &stmt.table_name,
                &stmt.columns,
                values,
                &stmt.operation_id,
                schema,
                true,
                IdOmission::Identity,
            )?);
        }
        Ok(BoundInsertForm::RowBatch(bounds))
    }
}

/// [`bind_upsert_form`] の対象列解決本体（TABLE-16・SQL-49）。`OnConflictClause::target`
/// （構文段階では未検証の列名の並び）を `schema` と照合する。`(id)` 単独なら
/// [`BoundConflictTarget::RowId`]、それ以外は宣言済み UNIQUE 制約（`CREATE UNIQUE INDEX` 由来を含む）
/// または PRIMARY KEY と**列名の集合**が一致する場合にだけ [`BoundConflictTarget::Unique`] へ解決する
/// （`(a,b)` と `(b,a)` は同じ制約）。
///
/// - 判定順は「UNIQUE 制約を宣言順に先、PRIMARY KEY は後」で固定する（`content_hash::for_typed_upsert`
///   の再送判定・golden ハッシュを変えないため）。
/// - `Unique` が返す列インデックスは対象リストの順ではなく**解決した制約の宣言順**。永続索引の序数照合
///   （`constraint::unique_index::recover_forward_keys_for_rows`）が宣言順 `indices` との完全一致で
///   序数を探すため、崩すと不可視の破損行の補完が効かなくなる。
/// - `42P10`（[`SqlSurfaceError::InvalidColumnReference`]。固定文言）で拒否: `id` と他の列の混在、
///   どの UNIQUE 制約・PRIMARY KEY の構成列集合とも一致しない（部分集合・上位集合・未知列・大小文字違い）。
///
/// 式・部分索引の推論形は構文段（`sql::allowlist::parse_on_conflict_clause`）で `42601` として拒否済み。
fn resolve_conflict_target(
    target: &ConflictTargetSpec,
    schema: &TableSchema,
) -> Result<BoundConflictTarget, SqlSurfaceError> {
    match target {
        ConflictTargetSpec::Columns(columns) => resolve_conflict_target_columns(columns, schema),
        ConflictTargetSpec::Constraint(name) => resolve_conflict_target_constraint(name, schema),
        // 対象省略（Issue #1736）: どの一意性違反でも対象にする。
        ConflictTargetSpec::Omitted => Ok(BoundConflictTarget::AnyUnique),
    }
}

/// `ON CONFLICT ON CONSTRAINT <name>` の名前解決（SQL-49、Issue #1737）。
/// `ALTER TABLE ... DROP CONSTRAINT` と同じ探索順（UNIQUE 制約 → PRIMARY KEY 実効名）で
/// 制約を引き、名前・種別の検証後にその構成列を列リスト形と同じ解決
/// （[`resolve_conflict_target_columns`]。列集合照合・正準順）へ通す。順序違いの UNIQUE 2 本や
/// PRIMARY KEY と UNIQUE の順序違いでも両形が同じ [`BoundConflictTarget`] へ解決され、
/// 内容照合ハッシュ・RETURNING・衝突判定が一致して同一 operation_id の相互再送が台帳重複になる。
///
/// - CHECK・FOREIGN KEY の名前は `42809`（[`SqlSurfaceError::WrongObjectType`]）
/// - 不在の名前は `42704`（[`SqlSurfaceError::UndefinedObject`]）
/// - `CREATE UNIQUE INDEX` 由来の名前は制約として扱わない（`42704`）。索引カタログは
///   本関数から見えないため、呼び出し元（`core`）が事前に拒否する前提とする。
/// - 疑似列 `id` を持つ表の PRIMARY KEY が `(id)` 単独なら行キー解決（`RowId`）、
///   `id` と他列の混在は列リスト形と同じく `42P10`（fail-closed）。
fn resolve_conflict_target_constraint(
    name: &str,
    schema: &TableSchema,
) -> Result<BoundConflictTarget, SqlSurfaceError> {
    if let Some(constraint) = schema
        .unique_constraints()
        .iter()
        .find(|c| c.name() == name)
    {
        return resolve_conflict_target_columns(constraint.columns(), schema);
    }
    if schema.primary_key_constraint_name_effective().as_deref() == Some(name) {
        if let Some(pk) = schema.primary_key() {
            return resolve_conflict_target_columns(pk, schema);
        }
    }
    if schema.foreign_keys().iter().any(|f| f.name() == name)
        || schema.checks().iter().any(|c| c.name == name)
    {
        return Err(SqlSurfaceError::WrongObjectType {
            name: name.to_string(),
        });
    }
    Err(SqlSurfaceError::UndefinedObject {
        name: name.to_string(),
    })
}

/// 列リスト形 `ON CONFLICT (<col>, ...)` の索引推論だけを行う（Bind の段の早期判定。結果は捨てる）。
/// 制約名形・対象省略は何もしない。`DO UPDATE` 側の束縛は実行本体が従来の順で行う。
pub(crate) fn infer_conflict_target_columns(
    clause: &OnConflictClause,
    schema: &TableSchema,
) -> Result<(), SqlSurfaceError> {
    match &clause.target {
        ConflictTargetSpec::Columns(cols) => {
            resolve_conflict_target_columns(cols, schema).map(|_| ())
        }
        ConflictTargetSpec::Constraint(_) | ConflictTargetSpec::Omitted => Ok(()),
    }
}

/// 列リスト形 `ON CONFLICT (<col>, ...)` の解決（[`resolve_conflict_target`] の本体）。
fn resolve_conflict_target_columns(
    target: &[String],
    schema: &TableSchema,
) -> Result<BoundConflictTarget, SqlSurfaceError> {
    // `(id)` の行キー解決は疑似列 `id` を持つ従来方式の表だけ。採番方式の表の `id` は通常の列で、
    // PRIMARY KEY／UNIQUE 制約との照合（下）で解決する（TABLE-23・Issue #2199）。
    if schema.has_pseudo_id() {
        if matches!(target, [only] if only == "id") {
            return Ok(BoundConflictTarget::RowId);
        }
        if target.iter().any(|c| c == "id") {
            return Err(SqlSurfaceError::InvalidColumnReference);
        }
    }
    let target_set: std::collections::BTreeSet<&str> =
        target.iter().map(std::string::String::as_str).collect();
    let to_indices = |columns: &[String]| -> Result<Vec<usize>, SqlSurfaceError> {
        columns
            .iter()
            .map(|name| {
                schema
                    .columns
                    .iter()
                    .position(|c| &c.name == name)
                    .ok_or_else(|| SqlSurfaceError::Internal {
                        detail: "internal: conflict target column not found in live schema"
                            .to_string(),
                    })
            })
            .collect()
    };
    let matches_target = |columns: &[String]| -> bool {
        columns
            .iter()
            .map(std::string::String::as_str)
            .collect::<std::collections::BTreeSet<&str>>()
            == target_set
    };
    for constraint in schema.unique_constraints() {
        if matches_target(constraint.columns()) {
            return Ok(BoundConflictTarget::Unique(to_indices(
                constraint.columns(),
            )?));
        }
    }
    if let Some(pk) = schema.primary_key().filter(|pk| matches_target(pk)) {
        return Ok(BoundConflictTarget::Unique(to_indices(pk)?));
    }
    Err(SqlSurfaceError::InvalidColumnReference)
}

/// [`bind_insert_form`] が `stmt.on_conflict` を検出した場合の束縛本体
/// （SQL-20・TASK-193、Issue #872。対象列を UNIQUE 制約列へ拡張:
/// TABLE-16、Issue #1074）。行数に関わらず全行を [`bind_insert_row`] で
/// 個別に束縛してからバッチ内 `id` 重複を検出する（`tenant::insert_typed_
/// rows_unchecked` の `TenantWriteError::IdConflict`〔`23505`〕は UPSERT の
/// 衝突分岐とは意味が異なり使えないため、束縛時点〔write トランザクション開始
/// 前・決定的〕で `22000` として拒否する。2 行目を「1 行目への更新」と解釈
/// しない）。UNIQUE 対象（`BoundConflictTarget::Unique`）はさらに、バッチ内の
/// 対象キー重複（NULL を含むキーは対象外。NULLS DISTINCT）も同じ理由・同じ
/// `22000` で拒否する（`tenant::upsert_typed_rows_unchecked` 側の防御的二重
/// 検査と同じ正準化 [`crate::constraint::unique_key_from_values`] を共有）。
/// 最後に `DO UPDATE SET` の右辺（[`bind_upsert_assignments`]）を束縛し、
/// `EXCLUDED.<col>` が参照する列が `Null` かつ対象列が非 nullable の組み合わせを
/// 行ごとに検出する（`docs/design/sql-upsert.md` 参照）。
fn bind_upsert_form(
    stmt: &ValidatedInsert,
    clause: &OnConflictClause,
    schema: &TableSchema,
) -> Result<BoundInsertForm, SqlSurfaceError> {
    let target = resolve_conflict_target(&clause.target, schema)?;
    let action = &clause.action;
    // 多層防御: 対象省略は `DO NOTHING` 専用（構文段で拒否済みでも束縛段で再検査する）。
    if matches!(target, BoundConflictTarget::AnyUnique)
        && !matches!(action, OnConflictAction::DoNothing)
    {
        return Err(SqlSurfaceError::unsupported(
            "ON CONFLICT DO UPDATE requires inference specification or constraint name",
        ));
    }
    let mut rows: Vec<BoundInsert> = Vec::new();
    rows.try_reserve_exact(stmt.rows.len()).map_err(|_| {
        SqlSurfaceError::payload_too_large("failed to reserve UPSERT row batch buffer")
    })?;
    for values in &stmt.rows {
        rows.push(bind_insert_row(
            &stmt.table_name,
            &stmt.columns,
            values,
            &stmt.operation_id,
            schema,
            false,
            IdOmission::Unsupported,
        )?);
    }
    // UPSERT は `nextval`／`currval`（VALUES・列 DEFAULT）を採番しない（TABLE-24・Issue #1690。
    // 衝突時の欠番・`DO UPDATE` との意味が未設計のため fail-closed で拒否する）。
    if rows.iter().any(|r| {
        r.volatile_default_columns.iter().any(|c| {
            matches!(
                c,
                VolatileColumn::Sequence(..) | VolatileColumn::DefaultSequence(..)
            )
        })
    }) {
        return Err(reject_sequence_call_literal());
    }

    // 生成列（TABLE-50・Issue #3328）は行の通常列が確定した後に計算される。束縛段の文内重複検査と
    // `EXCLUDED` の NULL 検査は、仮値 NULL ではなく計算後の値で行う。
    let computed = generated_proposed_values(&rows, schema);
    let mut seen_ids: std::collections::HashSet<u64> = std::collections::HashSet::new();
    seen_ids
        .try_reserve(rows.len())
        .map_err(|_| SqlSurfaceError::payload_too_large("failed to reserve UPSERT id set"))?;
    // 採番方式の表には利用者指定の行 id が無い（`BoundInsert.id` は固定値）ため、行 id の重複検出は
    // 従来方式の表だけ。同一文内の対象キー重複は下の `Unique` 検査が拒否する（Issue #2199）。
    // 対象省略（`AnyUnique`）は「先の行を挿入し後の重複を飛ばす」ため文内重複を拒否しない
    // （SQL-49、Issue #1736）。
    let reject_in_statement_duplicates = !matches!(target, BoundConflictTarget::AnyUnique);
    for row in rows
        .iter()
        .filter(|_| schema.has_pseudo_id() && reject_in_statement_duplicates)
    {
        if !seen_ids.insert(row.id) {
            return Err(SqlSurfaceError::invalid_input(format!(
                "duplicate id {} within the same UPSERT statement",
                row.id
            )));
        }
    }

    if let BoundConflictTarget::Unique(indices) = &target {
        let mut seen_keys: std::collections::HashSet<Vec<u8>> = std::collections::HashSet::new();
        seen_keys.try_reserve(rows.len()).map_err(|_| {
            SqlSurfaceError::payload_too_large("failed to reserve UPSERT target key set")
        })?;
        for (row_idx, row) in rows.iter().enumerate() {
            // 生成列を含む対象キーは計算後の値で見る（計算できなかった行は実行段の再検査に委ねる）。
            let Some(values) = effective_values(row, &computed, row_idx) else {
                continue;
            };
            let Some(key) = crate::constraint::unique_key_from_values(indices, values)
                .map_err(SqlSurfaceError::invalid_input)?
            else {
                continue;
            };
            if !seen_keys.insert(key) {
                return Err(SqlSurfaceError::invalid_input(
                    "duplicate ON CONFLICT target key within the same UPSERT statement",
                ));
            }
        }
    }

    let bound_action = match action {
        OnConflictAction::DoNothing => BoundConflictAction::DoNothing,
        OnConflictAction::DoUpdate {
            assignments,
            condition,
        } => {
            let bound_assignments = bind_upsert_assignments(assignments, schema)?;
            // `WHERE` 条件の検証（禁止要素・禁止列・型・列の存在）。束縛結果は捨て、
            // 実行段が同じスキーマで文ごとに再コンパイルする（束縛済みの式プログラムを
            // `BoundStatement` に持たせず、`Clone`／`PartialEq` を保つ）。
            if !condition.is_empty() {
                crate::sql::upsert_where::CompiledUpsertWhere::compile(condition, schema)?;
            }
            check_excluded_not_null(&rows, &computed, &bound_assignments, schema)?;
            BoundConflictAction::DoUpdate {
                assignments: bound_assignments,
                condition: condition.clone(),
            }
        }
    };

    Ok(BoundInsertForm::Upsert(BoundUpsert {
        table: stmt.table_name.clone(),
        rows,
        target,
        action: bound_action,
        operation_id: stmt.operation_id.clone(),
    }))
}

/// UPSERT の提案行ごとに、生成列（TABLE-50・Issue #3328）を計算した後の値の列を返す（束縛段の検査専用。
/// [`BoundInsert::values`] は変えない。書き込みの計算は実行段が行う）。生成列の無い表は空の `Vec`。
/// 計算できない行（式の評価失敗・カタログ漂流）は `None` で、実行段が実際のエラーを返す。
fn generated_proposed_values(
    rows: &[BoundInsert],
    schema: &TableSchema,
) -> Vec<Option<Vec<crate::row_codec::Value>>> {
    if !schema.columns.iter().any(|c| c.generated.is_some()) {
        return Vec::new();
    }
    let Ok(Some(generated)) =
        crate::sql::generated_column::CompiledGeneratedColumns::compile_any(schema)
    else {
        return rows.iter().map(|_| None).collect();
    };
    let vector_idx = schema
        .columns
        .iter()
        .position(|c| matches!(c.ty, ColumnType::Vector(_)));
    rows.iter()
        .map(|row| {
            let embedding: &[f32] = match vector_idx.and_then(|i| row.values.get(i)) {
                Some(crate::row_codec::Value::Vector(v)) => v.as_slice(),
                _ => &[],
            };
            let mut values = row.values.clone();
            generated
                .compute_values(row.id, embedding, &mut values, None)
                .ok()
                .map(|_| values)
        })
        .collect()
}

/// `row`（`row_idx` 番目）の検査用の値列。生成列の無い表（`computed` が空）は行の値そのもの、
/// ある表は [`generated_proposed_values`] の計算後の値（計算できなかった行は `None`）。
fn effective_values<'a>(
    row: &'a BoundInsert,
    computed: &'a [Option<Vec<crate::row_codec::Value>>],
    row_idx: usize,
) -> Option<&'a [crate::row_codec::Value]> {
    if computed.is_empty() {
        return Some(row.values.as_slice());
    }
    computed.get(row_idx).and_then(|v| v.as_deref())
}

/// `EXCLUDED.<col>` が参照する値が `Null` かつ代入先の列が非 nullable の組を行ごとに検出し、
/// 固定形式の `23502` で拒否する（[`bind_upsert_form`] と [`build_upsert_from_select_rows`] が共有）。
///
/// `EXCLUDED.<col>` が実際に NULL かどうかは `Value::Null` そのもの（`src_idx` が範囲外の場合も
/// fail-closed に NULL 扱い）でのみ判定する（`Value::Array` を持つ NOT NULL な配列列への
/// `ON CONFLICT DO UPDATE SET <array> = EXCLUDED.<array>` を拒否しないため）。文言には行 `id`・値を
/// 含めず列名のみとする（TABLE-16）。
fn check_excluded_not_null(
    rows: &[BoundInsert],
    computed: &[Option<Vec<crate::row_codec::Value>>],
    assignments: &[(usize, BoundUpsertValue)],
    schema: &TableSchema,
) -> Result<(), SqlSurfaceError> {
    for (row_idx, row) in rows.iter().enumerate() {
        // 生成列を参照する `EXCLUDED` は計算後の値で判定する（Issue #3328）。計算できなかった行は
        // 仮値 NULL で誤拒否せず、実行段（計算と NOT NULL 検査）に委ねる。
        let Some(values) = effective_values(row, computed, row_idx) else {
            continue;
        };
        for (col_idx, value) in assignments {
            let BoundUpsertValue::Excluded(src_idx) = value else {
                continue;
            };
            let is_null = matches!(
                values.get(*src_idx),
                None | Some(crate::row_codec::Value::Null)
            );
            let target_nullable = schema
                .columns
                .get(*col_idx)
                .map(|c| c.nullable)
                .unwrap_or(false);
            if is_null && !target_nullable {
                let target_name = schema
                    .columns
                    .get(*col_idx)
                    .map(|c| c.name.as_str())
                    .unwrap_or("?");
                return Err(SqlSurfaceError::not_null_violation(target_name));
            }
        }
    }
    Ok(())
}

/// `ON CONFLICT` 句の静的束縛（対象の解決・対象省略 × `DO UPDATE` の拒否・`SET` 右辺の束縛）。
/// 行の値に依存しないため、`INSERT ... SELECT`（Issue #2614）が内側 SELECT の評価より前に呼べる。
/// [`bind_upsert_form`]（VALUES 形）は判定順を保つため本関数を使わず、同じ部品を従来の順で呼ぶ。
pub(crate) fn bind_conflict_clause(
    clause: &OnConflictClause,
    schema: &TableSchema,
) -> Result<(BoundConflictTarget, BoundConflictAction), SqlSurfaceError> {
    let target = resolve_conflict_target(&clause.target, schema)?;
    // 多層防御: 対象省略は `DO NOTHING` 専用（構文段で拒否済みでも束縛段で再検査する）。
    if matches!(target, BoundConflictTarget::AnyUnique)
        && !matches!(clause.action, OnConflictAction::DoNothing)
    {
        return Err(SqlSurfaceError::unsupported(
            "ON CONFLICT DO UPDATE requires inference specification or constraint name",
        ));
    }
    let action = match &clause.action {
        OnConflictAction::DoNothing => BoundConflictAction::DoNothing,
        OnConflictAction::DoUpdate {
            assignments,
            condition,
        } => {
            // `WHERE` 条件の検証（VALUES 形と同じ。束縛結果は捨て、実行段が再コンパイルする）。
            if !condition.is_empty() {
                crate::sql::upsert_where::CompiledUpsertWhere::compile(condition, schema)?;
            }
            BoundConflictAction::DoUpdate {
                assignments: bind_upsert_assignments(assignments, schema)?,
                condition: condition.clone(),
            }
        }
    };
    Ok((target, action))
}

/// `INSERT ... SELECT ... ON CONFLICT` の結果行（[`BoundInsert`] 列）から [`BoundUpsert`] を作る
/// （SQL-51・SQL-49 (4)、Issue #2614。`core/insert_select_exec.rs` から呼ばれ、以降は VALUES 形と同じ
/// `sql::exec::execute_upsert_in` の経路へ流れる）。
///
/// 同一文内で衝突キーが 2 回現れる場合は PostgreSQL 17 と同じにする: `DO UPDATE` は固定文言の
/// `21000` で文全体を拒否し、`DO NOTHING` は先に現れた行を残して後の重複行を取り除く。
/// キーに NULL を含む行は重複とみなさない（NULLS DISTINCT）。`AnyUnique`（対象省略）は
/// 行ごとの衝突判定を書き込み段（tenant 層）が担うため素通しする。衝突対象以外の一意性違反は
/// 取り除かず、書き込み段の既存検査（`23505`）に任せる。VALUES 形の文内重複（`22000`）は
/// 本関数の対象外で挙動を変えない。`id` 省略行・SEQUENCE の印は fail-closed で拒否する。
pub(crate) fn build_upsert_from_select_rows(
    table: &str,
    rows: Vec<BoundInsert>,
    target: BoundConflictTarget,
    action: BoundConflictAction,
    schema: &TableSchema,
    operation_id: Option<OperationId>,
) -> Result<BoundUpsert, SqlSurfaceError> {
    if rows.iter().any(|r| r.id_omitted) {
        return Err(SqlSurfaceError::feature_not_supported(
            "omitting the id pseudo-column is not supported for INSERT ... ON CONFLICT",
        ));
    }
    if rows.iter().any(|r| {
        r.volatile_default_columns.iter().any(|c| {
            matches!(
                c,
                VolatileColumn::Sequence(..) | VolatileColumn::DefaultSequence(..)
            )
        })
    }) {
        return Err(reject_sequence_call_literal());
    }
    let do_update = matches!(action, BoundConflictAction::DoUpdate { .. });

    // 重複判定の鍵は対象ごとに決める。`None` は「判定しない」（NULL を含むキー・対象省略）。
    // `row_computed` は生成列の計算後の値（`Some(None)` は計算できなかった行で、キー判定を飛ばす。
    // 実行段の再検査が拾う。`None` は生成列の無い表）。
    let key_of = |row: &BoundInsert,
                  row_computed: Option<Option<&[crate::row_codec::Value]>>|
     -> Result<Option<Vec<u8>>, SqlSurfaceError> {
        match &target {
            BoundConflictTarget::RowId => Ok(Some(row.id.to_be_bytes().to_vec())),
            BoundConflictTarget::Unique(indices) => {
                let values = match row_computed {
                    None => row.values.as_slice(),
                    Some(Some(v)) => v,
                    Some(None) => return Ok(None),
                };
                crate::constraint::unique_key_from_values(indices, values)
                    .map_err(SqlSurfaceError::invalid_input)
            }
            BoundConflictTarget::AnyUnique => Ok(None),
        }
    };

    // 生成列は計算後の値で重複・`EXCLUDED` を判定する（Issue #3328）。`computed` は `rows` と同じ並び。
    let mut computed = generated_proposed_values(&rows, schema);
    let rows = if matches!(target, BoundConflictTarget::AnyUnique) {
        rows
    } else {
        let mut seen: std::collections::HashSet<Vec<u8>> = std::collections::HashSet::new();
        seen.try_reserve(rows.len()).map_err(|_| {
            SqlSurfaceError::payload_too_large("failed to reserve UPSERT target key set")
        })?;
        let mut kept: Vec<BoundInsert> = Vec::new();
        kept.try_reserve_exact(rows.len()).map_err(|_| {
            SqlSurfaceError::payload_too_large("failed to reserve UPSERT row batch buffer")
        })?;
        let mut kept_computed: Vec<Option<Vec<crate::row_codec::Value>>> = Vec::new();
        for (row_idx, row) in rows.into_iter().enumerate() {
            let row_computed = computed.get_mut(row_idx).map(Option::take);
            if let Some(key) = key_of(&row, row_computed.as_ref().map(|v| v.as_deref()))? {
                if !seen.insert(key) {
                    if do_update {
                        return Err(SqlSurfaceError::upsert_cardinality_violation());
                    }
                    // `DO NOTHING`: 先の行を残し、後の重複行は飛ばす。
                    continue;
                }
            }
            kept.push(row);
            if let Some(c) = row_computed {
                kept_computed.push(c);
            }
        }
        computed = kept_computed;
        kept
    };

    if let BoundConflictAction::DoUpdate { assignments, .. } = &action {
        check_excluded_not_null(&rows, &computed, assignments, schema)?;
    }
    Ok(BoundUpsert {
        table: table.to_string(),
        rows,
        target,
        action,
        operation_id,
    })
}

/// `ON CONFLICT ... DO UPDATE SET` の右辺を束縛する（SQL-20・TASK-193、
/// Issue #872）。対象列の検証（禁止列・重複・未知列）は
/// [`bind_set_assignments`] と同じ規約だが、右辺が `EXCLUDED.<col>`
/// （[`UpsertValue::Excluded`]）を取り得る点が異なるため独立した実装とする
/// （`UpdateWhereForm`／`OnConflictAction` は互いに独立した文法であり、右辺の
/// 型が異なる〔`InsertLiteral` 対 `UpsertValue`〕ため共通化すると分岐が
/// かえって読みにくくなる）。
///
/// 検出する違反（拒否コードは [`bind_set_assignments`] と同じ分類）:
/// - 対象列に疑似列 `id`・RLS 内部列 `tenant_id`／`visibility` を指定 → `42601`
/// - `EXCLUDED.<src>` の `src` に同じ禁止列を指定 → `42601`（サーバー側が
///   導出・固定する `id`／`tenant_id`／`visibility` を、新規行側の値を経由して
///   書き換える迂回路を作らないため）
/// - SET 内の対象列名重複 → `22000`
/// - 対象列・`src` 列のいずれかが未知の列名 → `22000`
/// - `EXCLUDED.<src>` の型が対象列の型と不一致（`ColumnType` は `VECTOR(N)`
///   の次元も含めて `PartialEq` で完全一致比較する）→ `22000`
/// - リテラル右辺の型不一致（列型とリテラル種別）→ `22000`
fn bind_upsert_assignments(
    assignments: &[(String, UpsertValue)],
    schema: &TableSchema,
) -> Result<Vec<(usize, BoundUpsertValue)>, SqlSurfaceError> {
    let mut seen_columns: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut bound: Vec<(usize, BoundUpsertValue)> = Vec::with_capacity(assignments.len());

    for (name, value) in assignments {
        if (name == "id" && schema.has_pseudo_id()) || name == "tenant_id" || name == "visibility" {
            return Err(SqlSurfaceError::unsupported(format!(
                "column {name:?} cannot be targeted by SET"
            )));
        }
        if !seen_columns.insert(name.as_str()) {
            return Err(SqlSurfaceError::invalid_input(format!(
                "duplicate column in SET clause: {name}"
            )));
        }
        let col_idx = schema
            .columns
            .iter()
            .position(|c| &c.name == name)
            .ok_or_else(|| SqlSurfaceError::undefined_column(name))?;
        let column = schema
            .columns
            .get(col_idx)
            .ok_or_else(|| SqlSurfaceError::undefined_column(name))?;
        reject_generated_always_value(column)?;

        let bound_value = match value {
            UpsertValue::Excluded(src) => {
                if (src == "id" && schema.has_pseudo_id())
                    || src == "tenant_id"
                    || src == "visibility"
                {
                    return Err(SqlSurfaceError::unsupported(format!(
                        "column {src:?} cannot be referenced by EXCLUDED"
                    )));
                }
                let src_idx = schema
                    .columns
                    .iter()
                    .position(|c| &c.name == src)
                    .ok_or_else(|| SqlSurfaceError::undefined_column(src))?;
                let src_column = schema
                    .columns
                    .get(src_idx)
                    .ok_or_else(|| SqlSurfaceError::undefined_column(src))?;
                if !src_column.ty.same_value_domain(&column.ty) {
                    return Err(SqlSurfaceError::invalid_input(format!(
                        "column {name:?} and EXCLUDED.{src} have mismatched types"
                    )));
                }
                BoundUpsertValue::Excluded(src_idx)
            }
            UpsertValue::Add {
                column: lhs,
                operand,
            } => {
                if lhs != name {
                    return Err(SqlSurfaceError::unsupported(
                        "ON CONFLICT SET addition must reference the assigned column itself",
                    ));
                }
                crate::sql::upsert_add::check_target_type(&column.ty)?;
                let bound_operand = match operand {
                    UpsertAddOperand::Literal(literal) => BoundUpsertAddOperand::Literal(
                        crate::sql::upsert_add::bind_add_literal(&column.ty, literal)?,
                    ),
                    UpsertAddOperand::Excluded(src) => {
                        if (src == "id" && schema.has_pseudo_id())
                            || src == "tenant_id"
                            || src == "visibility"
                        {
                            return Err(SqlSurfaceError::unsupported(format!(
                                "column {src:?} cannot be referenced by EXCLUDED"
                            )));
                        }
                        let src_idx = schema
                            .columns
                            .iter()
                            .position(|c| &c.name == src)
                            .ok_or_else(|| SqlSurfaceError::undefined_column(src))?;
                        let src_column = schema
                            .columns
                            .get(src_idx)
                            .ok_or_else(|| SqlSurfaceError::undefined_column(src))?;
                        crate::sql::upsert_add::check_operand_pair(&column.ty, &src_column.ty)?;
                        BoundUpsertAddOperand::Excluded(src_idx)
                    }
                };
                BoundUpsertValue::Add(bound_operand)
            }
            UpsertValue::Expr(expr) => BoundUpsertValue::Expr(
                crate::sql::upsert_expr::bind_upsert_expr(name, expr, column, schema)?,
            ),
            UpsertValue::Literal(literal) => {
                let v = match (&column.ty, literal) {
            // 時刻関数の単独形（Issue #2188）は `bind_insert_row` だけが評価する。
            (_, InsertLiteral::CurrentTime(_) | InsertLiteral::TimestampTz(_)) => {
                return Err(reject_current_time_literal(name));
            }
            (_, InsertLiteral::SequenceCall { .. }) => {
                return Err(reject_sequence_call_literal());
            }
            (_, InsertLiteral::Default) => {
                return Err(reject_default_keyword_literal());
            }
            (_, InsertLiteral::SessionIdentity(_)) => {
                return Err(crate::sql::allowlist::session_value_not_here());
            }
                    (ColumnType::Vector(dim), InsertLiteral::String(s)) => {
                        crate::row_codec::Value::Vector(parse_vector_literal(s, *dim)?)
                    }
                    (ColumnType::Vector(dim), InsertLiteral::Vector(values)) => {
                        bind_vector_literal_values(values, *dim, name)?
                    }
                    (ColumnType::Vector(_), InsertLiteral::Number(_) | InsertLiteral::Bool(_)) => {
                        return Err(SqlSurfaceError::invalid_input(format!(
                            "column {name:?} expects a vector literal, got a non-vector literal"
                        )))
                    }
                    (ColumnType::Text | ColumnType::Varchar(_) | ColumnType::Bpchar(_), InsertLiteral::String(s)) => {
                        bind_text_literal(&column.ty, s)?
                    }
                    (ColumnType::Text | ColumnType::Varchar(_) | ColumnType::Bpchar(_), InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_)) => {
                        return Err(SqlSurfaceError::invalid_input(format!(
                            "column {name:?} expects a text literal, got a non-text literal"
                        )))
                    }
                    (ColumnType::Boolean, InsertLiteral::Bool(b)) => {
                        crate::row_codec::Value::Bool(*b)
                    }
                    (ColumnType::Boolean, InsertLiteral::String(_)) => {
                        return Err(SqlSurfaceError::invalid_text_representation(format!(
                            "invalid input syntax for type boolean, column {name:?}"
                        )));
                    }
                    (ColumnType::Boolean, InsertLiteral::Number(_) | InsertLiteral::Vector(_)) => {
                        return Err(SqlSurfaceError::invalid_input(format!(
                            "column {name:?} expects a boolean literal (true/false)"
                        )))
                    }
                    (ColumnType::SmallInt | ColumnType::Integer | ColumnType::BigInt, InsertLiteral::Number(_) | InsertLiteral::String(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_)) => {
                        bind_integer_literal(name, column.ty.clone(), literal)?
                    }
                    (ColumnType::Real, InsertLiteral::Number(n)) => {
                        crate::row_codec::Value::Real(bind_real_literal(n)?)
                    }
                    (ColumnType::Real, InsertLiteral::String(_)) => {
                        return Err(SqlSurfaceError::invalid_text_representation(format!(
                            "invalid input syntax for type real, column {name:?}"
                        )));
                    }
                    (ColumnType::Real, InsertLiteral::Bool(_) | InsertLiteral::Vector(_)) => {
                        return Err(SqlSurfaceError::invalid_input(format!(
                            "column {name:?} expects a REAL literal, got a non-numeric literal"
                        )))
                    }
                    (ColumnType::Double, InsertLiteral::Number(n)) => {
                        crate::row_codec::Value::Double(bind_double_literal(n)?)
                    }
                    (ColumnType::Double, InsertLiteral::String(_)) => {
                        return Err(SqlSurfaceError::invalid_text_representation(format!(
                            "invalid input syntax for type double precision, column {name:?}"
                        )));
                    }
                    (ColumnType::Double, InsertLiteral::Bool(_) | InsertLiteral::Vector(_)) => {
                        return Err(SqlSurfaceError::invalid_input(format!(
                            "column {name:?} expects a DOUBLE PRECISION literal, got a non-numeric literal"
                        )))
                    }
                    (ColumnType::Date, InsertLiteral::String(s)) => {
                        bind_datetime_literal(name, ColumnType::Date, s)?
                    }
                    (ColumnType::Date, InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_)) => {
                        return Err(SqlSurfaceError::invalid_input(format!(
                            "column {name:?} expects a DATE literal (YYYY-MM-DD)"
                        )))
                    }
                    (ColumnType::Timestamp, InsertLiteral::String(s)) => {
                        bind_datetime_literal(name, ColumnType::Timestamp, s)?
                    }
                    (ColumnType::Timestamp, InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_)) => {
                        return Err(SqlSurfaceError::invalid_input(format!(
                            "column {name:?} expects a TIMESTAMP literal (YYYY-MM-DD HH:MM:SS)"
                        )))
                    }
                    (ColumnType::Time, InsertLiteral::String(s)) => {
                        bind_datetime_literal(name, ColumnType::Time, s)?
                    }
                    (ColumnType::TimestampTz, InsertLiteral::String(s)) => {
                        bind_datetime_literal(name, ColumnType::TimestampTz, s)?
                    }
                    (ColumnType::Interval, InsertLiteral::String(s)) => {
                        bind_datetime_literal(name, ColumnType::Interval, s)?
                    }
                    (ColumnType::HalfVec(dim), InsertLiteral::String(s)) => {
                        bind_halfvec_values(&parse_vector_literal(s, *dim)?, *dim, name)?
                    }
                    (ColumnType::HalfVec(dim), InsertLiteral::Vector(values)) => {
                        bind_halfvec_values(values, *dim, name)?
                    }
                    (ColumnType::HalfVec(_), InsertLiteral::Number(_) | InsertLiteral::Bool(_)) => {
                        return Err(SqlSurfaceError::invalid_input(format!(
                            "column {name:?} expects a vector literal, got a non-vector literal"
                        )))
                    }
                    (ColumnType::SparseVec(dim), InsertLiteral::String(s)) => {
                        crate::row_codec::Value::SparseVec(parse_sparsevec_literal(s, *dim)?)
                    }
                    (
                        ColumnType::SparseVec(_),
                        InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_),
                    ) => {
                        return Err(SqlSurfaceError::invalid_input(format!(
                            "column {name:?} expects a sparsevec literal, got a non-sparsevec literal"
                        )))
                    }
                    (ColumnType::Int8Vec(dim), InsertLiteral::String(s)) => {
                        crate::row_codec::Value::Int8Vec(parse_int8vec_literal(s, *dim)?)
                    }
                    (ColumnType::Int8Vec(dim), InsertLiteral::Vector(values)) => {
                        bind_int8vec_values(values, *dim, name)?
                    }
                    (ColumnType::Int8Vec(_), InsertLiteral::Number(_) | InsertLiteral::Bool(_)) => {
                        return Err(SqlSurfaceError::invalid_input(format!(
                            "column {name:?} expects an int8vec literal, got a non-vector literal"
                        )))
                    }
                    (ColumnType::Oid | ColumnType::Reg(_), _) => {
                        return Err(SqlSurfaceError::FeatureNotSupported {
                            detail: "column type oid is not supported".to_string(),
                        })
                    }
                    (ColumnType::Bit(bit_len), InsertLiteral::String(s)) => {
                        bind_bit_literal(name, *bit_len, s)?
                    }
                    (ColumnType::Time, InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_)) => {
                        return Err(SqlSurfaceError::invalid_input(format!(
                            "column {name:?} expects a TIME literal (HH:MM:SS)"
                        )))
                    }
                    (ColumnType::TimestampTz, InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_)) => {
                        return Err(SqlSurfaceError::invalid_input(format!(
                            "column {name:?} expects a TIMESTAMPTZ literal (YYYY-MM-DD HH:MM:SS[+TZ])"
                        )))
                    }
                    (ColumnType::Interval, InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_)) => {
                        return Err(SqlSurfaceError::invalid_input(format!(
                            "column {name:?} expects an INTERVAL literal (e.g. '1 day 02:00:00')"
                        )))
                    }
                    (
                        ColumnType::Bit(_),
                        InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_),
                    ) => {
                        return Err(SqlSurfaceError::invalid_input(format!(
                            "column {name:?} expects a bit string literal (e.g. '1010')"
                        )))
                    }
                    (ColumnType::Array(array_ty), InsertLiteral::String(s)) => {
                        crate::row_codec::Value::Array(parse_array_literal(s, array_ty)?)
                    }
                    (ColumnType::Array(_), InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_)) => {
                        return Err(SqlSurfaceError::invalid_input(format!(
                            "column {name:?} expects an array literal, got a non-array literal"
                        )))
                    }
                    (ColumnType::Bytea, InsertLiteral::String(s)) => bind_bytea_literal(s, name)?,
                    (ColumnType::Bytea, InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_)) => {
                        return Err(SqlSurfaceError::invalid_input(format!(
                            "column {name:?} expects a bytea hex literal"
                        )))
                    }
                    (ColumnType::Json | ColumnType::Jsonb, InsertLiteral::String(s)) => {
                        bind_json_literal(s, &column.ty, name)?
                    }
                    (
                        ColumnType::Json | ColumnType::Jsonb,
                        InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_),
                    ) => {
                        return Err(SqlSurfaceError::invalid_input(format!(
                            "column {name:?} expects a JSON text literal"
                        )))
                    }
                    (ColumnType::Enum(def), InsertLiteral::String(s)) => {
                        bind_enum_literal(def, s, name)?
                    }
                    (ColumnType::Enum(_), InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_)) => {
                        return Err(SqlSurfaceError::invalid_input(format!(
                            "column {name:?} expects a text literal for its enum type"
                        )))
                    }
                    // `InsertLiteral::Null` は `ON CONFLICT ... DO UPDATE SET col = NULL`
                    // （Issue #1524・SQL-41）から到達する。明示 NULL の確定契約
                    // （TABLE-16）に従い、nullable 列は `Value::Null`、それ以外は
                    // `23502`（VECTOR 列も同じ規則。Issue #2042）。
                    (_, InsertLiteral::Null) if column.nullable => crate::row_codec::Value::Null,
                    (_, InsertLiteral::Null) => {
                        return Err(SqlSurfaceError::not_null_violation(name.clone()))
                    }
                    (ColumnType::Uuid, InsertLiteral::String(s)) => bind_uuid_literal(s, name)?,
                    (ColumnType::Uuid, InsertLiteral::Number(_) | InsertLiteral::Bool(_) | InsertLiteral::Vector(_)) => {
                        return Err(SqlSurfaceError::invalid_input(format!(
                            "column {name:?} expects a UUID text literal"
                        )))
                    }
                    (ColumnType::Numeric { precision, scale }, lit) => {
                        bind_numeric_literal(lit, name, *precision, *scale)?
                    }
                };
                BoundUpsertValue::Literal(v)
            }
        };
        bound.push((col_idx, bound_value));
    }

    Ok(bound)
}

/// [`bind_insert_form`] がファイル形と判定した場合の束縛本体。呼び出し元
/// （[`bind_insert_form`]）が `stmt.rows.len() > 1` を先に `42601` で拒否するため、
/// ここでは常に `stmt.rows.first()` の単一行を見る（SQL-16、TASK-190）。
fn bind_file_insert(
    stmt: &ValidatedInsert,
    schema: &TableSchema,
) -> Result<BoundFileInsert, SqlSurfaceError> {
    let values = stmt
        .rows
        .first()
        .ok_or_else(|| SqlSurfaceError::invalid_input("INSERT statement has no VALUES row"))?;
    if stmt.columns.len() != values.len() {
        return Err(SqlSurfaceError::invalid_input(
            "INSERT column count does not match value count",
        ));
    }

    let mut seen_columns: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for name in &stmt.columns {
        if !seen_columns.insert(name.as_str()) {
            return Err(SqlSurfaceError::invalid_input(format!(
                "duplicate column in INSERT column list: {name}"
            )));
        }
    }

    let vector_column_index = schema
        .columns
        .iter()
        .position(|c| matches!(c.ty, ColumnType::Vector(_)))
        .ok_or_else(|| SqlSurfaceError::invalid_input("table has no VECTOR column"))?;
    let path_column_index = schema
        .columns
        .iter()
        .position(|c| c.name == "path")
        .ok_or_else(|| SqlSurfaceError::invalid_input("table has no path column"))?;
    let body_column_index = schema
        .columns
        .iter()
        .position(|c| c.name == "body")
        .ok_or_else(|| SqlSurfaceError::invalid_input("table has no body column"))?;
    // ファイル形式 INSERT の `path`／`body` は documents テーブルの構造契約（TASK-109・PLAN-5）
    // のため TEXT 限定。VARCHAR は意図的に非対象（Issue #2305）。
    match schema.columns.get(path_column_index) {
        Some(c) if matches!(c.ty, ColumnType::Text) => {}
        _ => return Err(SqlSurfaceError::invalid_input("path column must be Text")),
    }
    match schema.columns.get(body_column_index) {
        Some(c) if matches!(c.ty, ColumnType::Text) => {}
        _ => return Err(SqlSurfaceError::invalid_input("body column must be Text")),
    }

    let mut template_values: Vec<crate::row_codec::Value> =
        vec![crate::row_codec::Value::Null; schema.columns.len()];
    let mut provided = vec![false; schema.columns.len()];
    let mut path_value: Option<String> = None;
    let mut body_value: Option<String> = None;

    for (name, literal) in stmt.columns.iter().zip(values.iter()) {
        let col_idx = schema
            .columns
            .iter()
            .position(|c| &c.name == name)
            .ok_or_else(|| SqlSurfaceError::undefined_column(name))?;
        let column = schema
            .columns
            .get(col_idx)
            .ok_or_else(|| SqlSurfaceError::undefined_column(name))?;
        reject_generated_always_value(column)?;
        let value = match (&column.ty, literal) {
            // 時刻関数の単独形（Issue #2188）は `bind_insert_row` だけが評価する。
            (_, InsertLiteral::CurrentTime(_) | InsertLiteral::TimestampTz(_)) => {
                return Err(reject_current_time_literal(name));
            }
            (_, InsertLiteral::SequenceCall { .. }) => {
                return Err(reject_sequence_call_literal());
            }
            (_, InsertLiteral::Default) => {
                return Err(reject_default_keyword_literal());
            }
            (_, InsertLiteral::SessionIdentity(_)) => {
                return Err(crate::sql::allowlist::session_value_not_here());
            }
            (ColumnType::Text | ColumnType::Varchar(_) | ColumnType::Bpchar(_), InsertLiteral::String(s)) => {
                bind_text_literal(&column.ty, s)?
            }
            (ColumnType::Text | ColumnType::Varchar(_) | ColumnType::Bpchar(_), InsertLiteral::Number(_) | InsertLiteral::Bool(_)) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects a text literal, got a non-text literal"
                )))
            }
            // `InsertLiteral::Vector` は NoSQL 表層専用であり、ファイル形 `INSERT` の VALUES 構文からは
            // 構築されない到達不能パス（match の網羅性のためだけの分岐）。
            (ColumnType::Text | ColumnType::Varchar(_) | ColumnType::Bpchar(_), InsertLiteral::Vector(_)) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} expects a text literal, got a vector literal"
                )))
            }
            // `InsertLiteral::Null` はファイル形
            // `INSERT` の VALUES 構文からは構築されない到達不能パス（match の
            // 網羅性のためだけの分岐）。到達した場合も明示 NULL の確定契約
            // （TABLE-16。nullable なら NULL・非 nullable なら `23502`）へ倒す。
            (ColumnType::Bpchar(_), InsertLiteral::Null) if column.nullable => {
                crate::row_codec::Value::Null
            }
            (ColumnType::Bpchar(_), InsertLiteral::Null) => {
                return Err(SqlSurfaceError::not_null_violation(name.clone()))
            }
            (ColumnType::Text | ColumnType::Varchar(_), InsertLiteral::Null) if column.nullable => {
                crate::row_codec::Value::Null
            }
            (ColumnType::Text | ColumnType::Varchar(_), InsertLiteral::Null) => {
                return Err(SqlSurfaceError::not_null_violation(name.clone()))
            }
            // `bind_insert_form` の判別規則により VECTOR 列名は列リストに含まれない
            // 前提だが、防御的に拒否する（各チャンクのベクトルはサーバー側が
            // `incremental.rs` で埋め込み結果から設定し、クライアント入力を使わない）。
            (ColumnType::Vector(_), _) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?}: VECTOR column must not be provided for file-form INSERT"
                )))
            }
            // INTEGER／BIGINT 列も他のスカラー型（REAL／DOUBLE PRECISION 等）と同じ
            // 理由でファイル形 INSERT の対象外とする（typed INSERT/UPDATE/UPSERT 向けの
            // `bind_integer_literal` をファイル形へ露出させない）。
            (ColumnType::SmallInt | ColumnType::Integer | ColumnType::BigInt, _) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?}: INTEGER/BIGINT column is not supported for file-form INSERT"
                )))
            }
            // REAL／DOUBLE PRECISION 列も他のスカラー型（BOOLEAN 等）と同じ理由で
            // ファイル形 INSERT の対象外とする（typed INSERT/UPDATE 向けの束縛処理を
            // ファイル形へ露出させない）。
            (ColumnType::Real | ColumnType::Double, _) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?}: REAL/DOUBLE PRECISION column is not supported for file-form INSERT"
                )))
            }
            // ファイル形 INSERT は `path`/`body` の TEXT 列規約専用（本モジュール
            // ドキュメント参照）。BOOLEAN 列は対象外として拒否する（Issue #883）。
            (ColumnType::Boolean, _) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?}: BOOLEAN column is not supported for file-form INSERT"
                )))
            }
            // DATE／TIMESTAMP 列も同じ理由で対象外（TABLE-13・TASK-197、
            // Issue #884）。
            (ColumnType::Date | ColumnType::Timestamp, _) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?}: DATE/TIMESTAMP column is not supported for file-form INSERT"
                )))
            }
            (ColumnType::Time, _) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?}: TIME column is not supported for file-form INSERT"
                )))
            }
            (ColumnType::TimestampTz, _) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?}: TIMESTAMPTZ column is not supported for file-form INSERT"
                )))
            }
            (ColumnType::Interval, _) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?}: INTERVAL column is not supported for file-form INSERT"
                )))
            }
            (ColumnType::Oid | ColumnType::Reg(_), _) => {
                return Err(SqlSurfaceError::FeatureNotSupported {
                    detail: "column type oid is not supported".to_string(),
                })
            }
            (ColumnType::Bit(_), _) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?}: BIT column is not supported for file-form INSERT"
                )))
            }
            (ColumnType::HalfVec(_), _) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?}: HALFVEC column is not supported for file-form INSERT"
                )))
            }
            (ColumnType::Int8Vec(_), _) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?}: INT8VEC column is not supported for file-form INSERT"
                )))
            }
            (ColumnType::SparseVec(_), _) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?}: SPARSEVEC column is not supported for file-form INSERT"
                )))
            }
            // 配列列（TABLE-14・Issue #888）も BOOLEAN と同じく対象外として拒否する。
            (ColumnType::Array(_), _) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?}: ARRAY column is not supported for file-form INSERT"
                )))
            }
            // BYTEA 列も同じ理由で対象外とする（Issue #886）。
            (ColumnType::Bytea, _) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?}: BYTEA column is not supported for file-form INSERT"
                )))
            }
            // JSON／JSONB 列も同じ理由で対象外とする（Issue #889 D6）。
            (ColumnType::Json | ColumnType::Jsonb, _) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?}: JSON column is not supported for file-form INSERT"
                )))
            }
            // ENUM 列も同じ理由で対象外とする（Issue #890）。
            (ColumnType::Enum(_), _) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?}: ENUM column is not supported for file-form INSERT"
                )))
            }
            // NUMERIC 列も同じ理由で対象外（TABLE-13〔検討中〕・TASK-197、
            // Issue #885）。
            (ColumnType::Numeric { .. }, _) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?}: NUMERIC column is not supported for file-form INSERT"
                )))
            }
            // UUID 列も同じ理由で対象外（TABLE-13〔検討中〕・TASK-197、
            // Issue #887・U9）。
            (ColumnType::Uuid, _) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?}: UUID column is not supported for file-form INSERT"
                )))
            }
        };
        if col_idx == path_column_index {
            if let crate::row_codec::Value::Text(ref s) = value {
                path_value = Some(s.clone());
            }
        }
        if col_idx == body_column_index {
            if let crate::row_codec::Value::Text(ref s) = value {
                body_value = Some(s.clone());
            }
        }
        if let Some(slot) = template_values.get_mut(col_idx) {
            *slot = value;
        }
        if let Some(flag) = provided.get_mut(col_idx) {
            *flag = true;
        }
    }

    // 省略列への `DEFAULT` 補完・非 nullable 検査（TABLE-16・TASK-204、
    // Issue #904）。VECTOR 列はクライアントが指定しない（埋め込み結果で後から
    // 埋める）ため、この判定自体の対象外として読み飛ばす
    // （`fill_omitted_columns` を素朴に適用すると VECTOR 列が
    // 「省略・DEFAULT なし・非 nullable」として誤って拒否されるため専用ループを保つ）。
    let mut default_applied_columns: Vec<usize> = Vec::new();
    for (idx, column) in schema.columns.iter().enumerate() {
        if matches!(column.ty, ColumnType::Vector(_)) {
            continue;
        }
        let is_provided = provided.get(idx).copied().unwrap_or(false);
        if is_provided {
            continue;
        }
        match &column.default_expr {
            Some(default) => {
                let value = bind_column_default(column, default)?;
                if let Some(slot) = template_values.get_mut(idx) {
                    *slot = value;
                }
                default_applied_columns.push(idx);
            }
            None => {
                if !column.nullable {
                    return Err(SqlSurfaceError::not_null_violation(column.name.clone()));
                }
            }
        }
    }

    let path = path_value
        .ok_or_else(|| SqlSurfaceError::invalid_input("missing value for path column"))?;
    let body = body_value
        .ok_or_else(|| SqlSurfaceError::invalid_input("missing value for body column"))?;

    // `path`/`body`/VECTOR 列の位置はチャンク行ごとに必ず上書きされるため、テンプレート
    // 側では `Value::Null` に戻して保持する。ここに本文全文を残すと
    // `incremental::index_file` のチャンクループが行ごとに本文全体を複製 → 直後に破棄
    // することになり、単一の untrusted 入力で「本文サイズ × チャンク数」の確保・コピーを
    // 誘発できる（security.md「不安全な設計 / DoS」）。
    for idx in [path_column_index, body_column_index, vector_column_index] {
        if let Some(slot) = template_values.get_mut(idx) {
            *slot = crate::row_codec::Value::Null;
        }
    }

    Ok(BoundFileInsert {
        table: stmt.table_name.clone(),
        path,
        body,
        path_column_index,
        body_column_index,
        vector_column_index,
        template_values,
        default_applied_columns,
        operation_id: stmt.operation_id.clone(),
    })
}

/// 集計項目 1 つの引数を意味論的に解決した結果（TASK-166・SQL-13）。
/// `sql::aggregate::execute_aggregate` はこの enum だけを見て走査中の 1 行から
/// 集計対象値を取り出す（`schema`・`udfs` を再度参照しない自己完結な形）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum AggregateInput {
    /// `COUNT(*)`・`COUNT(id)`・`COUNT(<Scalar 型の式>)` のいずれか。可視行はすべて
    /// 対象（NULL・非存在の概念がない）。`COUNT` 以外の関数からこの variant を得る
    /// ことはない（[`resolve_aggregate_input`] 参照）。`VECTOR` 列の裸の列参照は
    /// nullable 属性を持つため対象外（[`AggregateInput::VectorColumnPresence`]）。
    AllVisible,
    /// 疑似列 `id`（`SUM`/`AVG`/`MIN`/`MAX`）。`f64` へ変換せず `u64` の
    /// `checked_add` で正確に演算する（`docs/spec/04-behavior/error-format.md`
    /// ERR-2 が新設する `22003` で桁あふれを fail-closed に拒否するため）。
    IdU64,
    /// `TEXT` 列の裸の列参照（`schema.columns` の添字）。`COUNT`（非 NULL 行数）・
    /// `MIN`/`MAX`（バイト順・NULL 無視）でのみ使う（`SUM`/`AVG` は
    /// [`resolve_aggregate_input`] が型不整合として拒否済み）。
    TextColumn(usize),
    /// 照合がバイト列順でない `TEXT` 列（または `COLLATE` で非バイト列順の照合を明示した列）の
    /// `MIN`/`MAX`（TABLE-28・Issue #2190）。累積器が `collation` の比較器で極値を選ぶ。
    /// バイト列順の照合は従来どおり [`AggregateInput::TextColumn`]。`COUNT` には使わない。
    CollatedTextColumn {
        index: usize,
        collation: crate::collation::Collation,
    },
    /// `INTEGER` 列の裸の列参照（`schema.columns` の添字）。`COUNT`/`SUM`/
    /// `AVG`/`MIN`/`MAX` のすべてで使う（TABLE-13・TASK-196、Issue #881・
    /// #892）。`SUM` の結果は `i128` 累積・確定時に `i64` へ収まるか検査する
    /// （D2。`Accumulator::IntSum`）。`BIGINT` 列の `SUM` は numeric で返す（Issue #2271）。
    IntegerColumn(usize),
    /// `SMALLINT` 列の裸の列参照。受理範囲・累積方式は `IntegerColumn` と共有する
    /// （値表現が同一〔`ScalarRef::Integer`〕）。結果型のみ異なり、`SUM` は bigint、
    /// `MIN`/`MAX` は smallint（Issue #1559・TABLE-30 ポインタ）。
    SmallIntColumn(usize),
    /// `BIGINT` 列の裸の列参照。`IntegerColumn` と同じ受理範囲・累積方式を
    /// 共有する（`ScalarRef::BigInt` からそのまま `i64` を取り出す点のみが
    /// 異なる）。
    BigIntColumn(usize),
    /// `REAL` 列の裸の列参照。`COUNT`/`SUM`/`AVG`/`MIN`/`MAX` のすべてで使う
    /// （Issue #892）。`f32` は `f64::from` で無損失に拡張し、既存の
    /// `Accumulator::FloatSum`/`FloatAvg`/`FloatMin`/`FloatMax`（`ScalarExpr`
    /// と共有）へ観測する。`SUM` のみ専用の `Accumulator::RealSum`（結果は f32 へ
    /// 丸めた `Cell::Float`。Issue #1173）で、`AVG` は DOUBLE PRECISION 相当。
    RealColumn(usize),
    /// `DOUBLE PRECISION` 列の裸の列参照。`RealColumn` と同じ受理範囲・
    /// 累積方式を共有する（`f64` をそのまま使う点のみが異なる）。
    DoubleColumn(usize),
    /// `BOOLEAN` 列の裸の列参照（`schema.columns` の添字）。`COUNT`（非 NULL
    /// 行数）でのみ使う（TABLE-13・TASK-196、Issue #883）。`SUM`/`AVG`/`MIN`/
    /// `MAX` は `TextColumn` と同じパターンで [`resolve_aggregate_input`] が
    /// 型不整合として拒否する。
    BooleanColumn(usize),
    /// `DATE` 列の裸の列参照（`schema.columns` の添字）。`COUNT`（非 NULL
    /// 行数）・`MIN`/`MAX`（1970-01-01 起点の日数の全順序比較・NULL 無視）
    /// で使う（TABLE-13・TASK-197、Issue #884・#892）。`SUM`/`AVG` は
    /// [`resolve_aggregate_input`] が型不整合として拒否する（暦日の合計・平均に
    /// 意味論がないため）。
    DateColumn(usize),
    /// `TIMESTAMP` 列の裸の列参照（`schema.columns` の添字）。`DateColumn` と
    /// 同じ受理範囲（`COUNT`・`MIN`/`MAX`）を持つ（TABLE-13・TASK-197、
    /// Issue #884・#892）。
    TimestampColumn(usize),
    /// `TIME` 列の裸参照（`COUNT`・`MIN`/`MAX`。Issue #1570）。
    TimeColumn(usize),
    /// `INTERVAL` 列の裸参照（`COUNT`・`MIN`/`MAX`・`SUM`/`AVG`。Issue #1580・TABLE-34 ポインタ）。
    /// `MIN`/`MAX` は正規化キーで比較して元の三要素を返し、`SUM`/`AVG` は三要素ごとの
    /// checked 加算（あふれは `22008`）。ウィンドウ関数の入力には使えない（`0A000`）。
    IntervalColumn(usize),
    /// `TIMESTAMPTZ` 列の裸参照（`COUNT`・`MIN`/`MAX`。UTC の時点で比較する。Issue #1576）。
    TimestampTzColumn(usize),
    /// `ARRAY` 列の裸の列参照（`schema.columns` の添字）。`COUNT`（非 NULL 行数）
    /// でのみ使う（TABLE-14・TASK-198、Issue #888・D-A8）。`SUM`/`AVG`/`MIN`/
    /// `MAX` は `TextColumn`/`BooleanColumn` と同じパターンで
    /// [`resolve_aggregate_input`] が型不整合として拒否する。
    ArrayColumn(usize),
    /// `BYTEA` 列の裸の列参照（`schema.columns` の添字）。`COUNT`（非 NULL
    /// 行数）でのみ使う（TABLE-13・TASK-197、Issue #886）。`SUM`/`AVG`/`MIN`/
    /// `MAX` は `BooleanColumn` と同じパターンで [`resolve_aggregate_input`] が
    /// 型不整合として拒否する。
    ByteaColumn(usize),
    /// `JSON`／`JSONB` 列の裸の列参照（`schema.columns` の添字）。`COUNT`（非 NULL
    /// 行数）でのみ使う（TABLE-14・TASK-198、Issue #889）。`SUM`/`AVG`/`MIN`/`MAX`
    /// は `ByteaColumn` と同じパターンで [`resolve_aggregate_input`] が型不整合
    /// として拒否する。
    JsonColumn(usize),
    /// `ENUM` 列の裸の列参照（`COUNT` 限定。TABLE-14・TASK-198、Issue #890）。
    /// `SUM`/`AVG`/`MIN`/`MAX` は `BooleanColumn`／`ByteaColumn` と同じパターンで
    /// [`resolve_aggregate_input`] が型不整合として拒否する（PostgreSQL の enum は
    /// 宣言順で `MIN`/`MAX` 比較できるが、辞書順で代用すると意味論が食い違うため
    /// 意図的に受理しない。Issue #890 D7）。
    EnumColumn(usize),
    /// `NUMERIC(p, s)` 列の裸の列参照（TABLE-13〔検討中〕・TASK-197、
    /// Issue #885・#892）。`COUNT`（非 NULL 行数）・`SUM`/`AVG`/`MIN`/`MAX`
    /// （unscaled i128 累積・列の `precision`/`scale` を保持）のすべてで使う。
    /// `precision`/`scale` は `Accumulator::new`（`SUM`/`AVG` の桁あふれ判定・
    /// `AVG` の結果 scale 決定）が必要とするため、列参照の時点で複製して
    /// 保持する（行走査のたびにスキーマを引き直さない設計）。
    NumericColumn {
        index: usize,
        precision: u8,
        scale: u8,
    },
    /// `UUID` 列の裸の列参照（`schema.columns` の添字）。`COUNT`（非 NULL
    /// 行数）でのみ使う（TABLE-13〔検討中〕・TASK-197、Issue #887）。`SUM`/
    /// `AVG`/`MIN`/`MAX` は `TextColumn`/`BooleanColumn` と同じパターンで
    /// [`resolve_aggregate_input`] が型不整合として拒否する。
    UuidColumn(usize),
    /// 上記以外の `Scalar` 型に束縛された式（列参照 `id` 単体を除く。`vec_norm(...)`
    /// 等の組み込み関数・宣言的 UDF 呼び出し・四則演算）。`program`（束縛時に
    /// ステップ列コンパイル済み、Issue #353）を行ループで評価する。`source` は
    /// 元の `BoundExpr`（EXPLAIN・テストの可観測性のため残置。実行経路は
    /// `program` のみを見る）。`kind` は式の結果の数値種別（`None` は倍精度）で、同じ種別の列と同じ
    /// 累積・結果型になる（`sum(a / 2)` は `sum(<integer 列>)` と同じ `BIGINT`。Issue #4647）。
    ScalarExpr {
        source: crate::sql::udf_call::BoundExpr,
        program: crate::sql::expr_program::ExprProgram,
        kind: Option<crate::sql::udf_call::NumericKind>,
    },
    /// `VECTOR` 列の裸の列参照（`COUNT` 限定。[`resolve_aggregate_input`] 参照）。
    /// 列は `ALTER TABLE ADD COLUMN`（TABLE-5）で追加された nullable な `VECTOR`
    /// 列の可能性があり、値が未設定の可視行は NULL として `COUNT` から除外する
    /// （`row.embedding` が空 = 未設定という [`crate::storage::Row`] の既存契約に
    /// 従う）。
    VectorColumnPresence,
    /// `VECTOR` 列の裸の列参照への `sum`・`avg`（SQL-72 (3)・Issue #2038・#2039）。埋め込みは
    /// `RowVector.values` から届くため列の添字は持たない。NULL（`dim == 0`）の行は飛ばし、
    /// 累積は要素ごとに f64、確定時に f32 へ丸める（[`crate::sql::aggregate::Accumulator::VectorSum`]）。
    /// `sum`・`avg` が同じ入力を再利用できるよう関数名には依存させない。
    VectorColumn { dim: u32 },
    /// `ExprType::Vector` に束縛された式への `sum`・`avg`（SQL-72 (3)・Issue #2038・#2039。
    /// `sum(vec_div(embedding, 2))` 等）。`program` を行ごとに評価し、NULL は飛ばす。
    VectorExpr {
        source: crate::sql::udf_call::BoundExpr,
        program: crate::sql::expr_program::ExprProgram,
        /// 結果ベクトルの次元（テーブルの VECTOR 列の宣言次元。要素ごとの式は次元を保つ）。
        /// 集計結果列を `Vector(dim)` と公告し、集合演算の型ゲート（22000）で検出するために持つ。
        dim: u32,
    },
    /// `string_agg(<値>, <区切り> [ORDER BY ...])`（SQL-57・Issue #1800）。区切り・内側の
    /// `ORDER BY` のプログラムを `input` の内側へ閉じ込め、`Accumulator::observe` が
    /// この 1 variant だけで評価できる自己完結な形にする（`BoundAggregateItem` の
    /// 構築箇所を増やさない）。`func == StringAgg` のときだけこの variant になる。
    StringAgg(Box<StringAggInput>),
    /// `array_agg([DISTINCT] <式> [ORDER BY ...])`（SQL-57・Issue #1801）。値・内側の
    /// `ORDER BY` のプログラムを `input` の内側へ閉じ込める自己完結な形（`StringAgg` と同じ）。
    /// `func == ArrayAgg` のときだけこの variant になる。
    ArrayAgg(Box<ArrayAggInput>),
    /// `bool_and` / `bool_or` / `every` の比較式引数（SQL-57・Issue #1805。`n > 1` 等）。
    /// `ExprType::Bool` に束縛された式で、`program`（束縛時コンパイル済み）を行ごとに評価する。
    /// 裸の boolean 列は [`AggregateInput::BooleanColumn`] を再利用する。
    BoolExpr {
        source: crate::sql::udf_call::BoundExpr,
        program: crate::sql::expr_program::ExprProgram,
    },
    /// `GROUPING(<式>, ...)` の引数（SQL-59 (1)・Issue #1823）。各要素は `BoundGroupBy::keys`
    /// （= `GroupByClause::columns`）の添字で、引数順・重複可。行を観測しない擬似集計の入力で、
    /// 値は `sql::group_by::finish_groups` が「現在のセットにそのキーが含まれるか」から計算する。
    /// `func == Grouping` のときだけこの variant になる。
    GroupingKeys(Vec<usize>),
    /// `Scalar` 以外の型へ束縛された式の集計引数（SQL-57・Issue #1809）。`COUNT`／
    /// `COUNT(DISTINCT)` は Text／Bool／Date／Timestamp／Time／TimestampTz、`MIN`／`MAX` は
    /// Bool を除く同じ型を受理する（`SUM`／`AVG`・分散系は `42883`）。`ty` は束縛時の
    /// 式の型で、評価結果が `ty` と食い違えば fail-closed（`XX000`）に拒否する。
    /// `Scalar` 式は [`AggregateInput::ScalarExpr`] を使う。
    TypedExpr {
        source: crate::sql::udf_call::BoundExpr,
        program: crate::sql::expr_program::ExprProgram,
        ty: crate::sql::udf_call::ExprType,
    },
}

/// `array_agg` の束縛済み入力（SQL-57・Issue #1801）。[`resolve_array_agg_input`] が作り、
/// `sql::aggregate::Accumulator::ArrayAgg` が行ごとに評価する。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ArrayAggInput {
    /// 要素の取得元（裸の列はネイティブ値を複製し、式は評価結果を要素型へ写す）。
    pub(crate) value: ArrayAggValue,
    /// 結果配列の要素型（結果列型は `Array(elem)`）。
    pub(crate) elem: crate::catalog::ArrayElemType,
    /// 内側の `ORDER BY` のキー（`string_agg` と同じ束縛済みキー）。`DISTINCT` で `ORDER BY` が
    /// 無いときは引数の昇順キーを合成する。空なら入力順（行の処理順）。
    pub(crate) keys: Vec<StringAggOrderKey>,
    /// `DISTINCT`（重複判定は要素値の正準形。NULL 要素は 1 個だけ残す）。
    pub(crate) distinct: bool,
    /// 確定時の出力形（`array_agg` は配列、`json_agg`・`jsonb_agg` は JSON 配列。Issue #3264）。
    pub(crate) output: ArrayAggOutput,
}

/// [`ArrayAggInput`] の出力形（Issue #3264）。状態・束縛は共通で、確定時の写し先だけが違う。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ArrayAggOutput {
    /// `array_agg`: 要素型の 1 次元配列。
    Array,
    /// `json_agg`: `json` 型の配列テキスト（区切りは `, `）。
    Json,
    /// `jsonb_agg`: `jsonb` 型の配列テキスト（正規形）。
    Jsonb,
}

/// [`ArrayAggInput`] の要素の取得元。
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ArrayAggValue {
    /// 裸の列（`schema.columns` の添字）。`bigint` を f64 経由にせずネイティブに複製する。
    Column { index: usize },
    /// 式（`ARRAY[<式>]` の要素と同じ型規則で束縛済み）。
    Expr {
        source: crate::sql::udf_call::BoundExpr,
        program: crate::sql::expr_program::ExprProgram,
    },
}

/// `string_agg` の束縛済み入力（SQL-57・Issue #1800）。[`resolve_string_agg_input`] が作り、
/// `sql::aggregate::Accumulator::StringAgg` が行ごとに評価する。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StringAggInput {
    /// 値の式（text。bpchar は text へ変換済み）。
    pub(crate) value: BoundTextArg,
    /// 区切りの式（text。行ごとに評価する。PostgreSQL と同じ）。
    pub(crate) delimiter: BoundTextArg,
    /// 内側の `ORDER BY` のキー。`DISTINCT` では PostgreSQL の並べ替えによる重複排除に合わせて
    /// 未指定の引数（値, 区切り）を昇順キーとして合成する。空なら入力順（行の処理順）。
    pub(crate) keys: Vec<StringAggOrderKey>,
    /// `DISTINCT`（重複判定は引数の組〔値, 区切り〕全体。SQL-25 (c) と同じ同値）。
    pub(crate) distinct: bool,
}

/// 束縛済みの text 引数 1 つ（束縛済み式とコンパイル済みプログラム）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct BoundTextArg {
    pub(crate) source: crate::sql::udf_call::BoundExpr,
    pub(crate) program: crate::sql::expr_program::ExprProgram,
    /// 引数が裸の text 列のときのその列の実効照合（それ以外は既定）。`DISTINCT` の
    /// 並べ替えと、同じ式を指す `ORDER BY` キーの比較に使う。
    pub(crate) collation: crate::collation::Collation,
}

/// `string_agg` の内側 `ORDER BY` の 1 キー（束縛済み）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StringAggOrderKey {
    pub(crate) source: StringAggKeySource,
    /// 比較規約・降順・NULL 位置・照合（広域取得・集計文と同じ比較器が使う）。
    pub(crate) key: BoundOrderKey,
}

/// [`StringAggOrderKey`] の値の取得元。
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum StringAggKeySource {
    /// 値引数そのもの（構文上等しい式。評価を重ねない）。
    Value,
    /// 区切り引数そのもの。
    Delimiter,
    /// 疑似列 `id`。
    Id,
    /// 裸の列（スキーマを持ち込めない実行層向けに列型を複製して保持する）。
    Column { index: usize, ty: ColumnType },
    /// 行ごとに評価する式。
    Expr {
        source: crate::sql::udf_call::BoundExpr,
        program: crate::sql::expr_program::ExprProgram,
    },
}

/// 集計項目 1 つの引数を SQL テキスト非経由で表す形（TASK-186・NOSQL-4）。
/// [`crate::sql::allowlist::AggregateArg`] の 2 variant（`Star`／`Expr`）を、
/// クレート外から構築できる最小の閉じた形へ単純化したもの。`Column` は
/// 単純な識別子（`id`・実カラム名）のみを表し、複合式（`vec_norm(...)` 等）は
/// 対象外（[`crate::sql::udf_call::BoundExpr`] を公開せずに式を組み立てる
/// 手段が無いため。式が必要な集計は引き続き SQL テキスト経由
/// （[`bind_aggregate`]）でのみ構築できる）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AggregateTarget {
    /// `COUNT(*)` 相当。[`BoundAggregateItem::bind`] は
    /// `func != AggregateFunc::Count` の場合これを構文層の拒否と同じ
    /// `42601`（[`SqlSurfaceError::unsupported`]）で拒否する（SQL 表層の
    /// `Parser::parse_aggregate_item` が `Star` を `COUNT` 専用に絞り込む
    /// 構造的制約を、直接構築経路でも同じ分類で再現する）。
    Star,
    /// 識別子（疑似列 `id`・実カラム名）。
    Column(String),
}

/// 束縛済みの集計項目 1 つ（TASK-166・SQL-13）。
///
/// フィールドは `pub(crate)` のまま公開しない（`BoundScan`・`BoundStatement` と
/// 同じ作法）。クレート外からは [`Self::func`]／[`Self::name`] アクセサー経由で
/// 読み取る。`input`（[`AggregateInput`]）は `ScalarExpr` variant が
/// `pub(crate) mod` の [`crate::sql::expr_program::ExprProgram`] を保持するため
/// 公開せず、アクセサーも設けない（TASK-186・NOSQL-4・NOSQL-5）。
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct BoundAggregateItem {
    pub(crate) func: crate::sql::allowlist::AggregateFunc,
    pub(crate) input: AggregateInput,
    /// `AS <alias>` の指定値、省略時は関数名小文字
    /// （[`crate::sql::allowlist::AggregateFunc::default_alias`]）。
    pub(crate) name: String,
    /// `COUNT(DISTINCT <expr>)` の修飾子（SQL-25 (c)・TASK-209）。`func !=
    /// Count` では常に `false`（[`resolve_aggregate_input`] が `COUNT` 以外での
    /// `DISTINCT` を構造的に拒否済み）。[`Self::bind`]（クレート外からの直接
    /// 構築経路）は常に `false` 固定（NoSQL 表層での DISTINCT はスコープ外）。
    pub(crate) distinct: bool,
    /// `FILTER (WHERE ...)` の束縛結果（SQL-57・Issue #1806）。`None` なら FILTER なし。
    /// 直接構築経路（[`Self::bind`]）は常に `None`。
    pub(crate) filter: Option<Box<BoundAggregateFilter>>,
}

/// 集計項目 1 つの `FILTER (WHERE ...)` を束縛した結果（SQL-57・Issue #1806）。
///
/// 文の `WHERE` と同じ束縛経路（[`bind_where_predicates`]）を通した 4 つ組を、その項目の
/// アキュムレータへ行を入れるか否かの判定にだけ使う。評価は `sql::aggregate::
/// item_filter_matches` の 1 箇所に集約し、可視性判定（RLS）・文の `WHERE` の**後**の
/// AGG 段でのみ行う（RLS 段には一切干渉せず、`BoundAggregate::rls_predicate_present` にも
/// 反映しない）。`expr_filter_programs` は `expr_filters` と 1 対 1 対応。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct BoundAggregateFilter {
    pub(crate) metadata_filters: Vec<MetadataFilter>,
    pub(crate) expr_filters: Vec<crate::sql::udf_call::BoundExpr>,
    pub(crate) expr_filter_programs: Vec<crate::sql::expr_program::ExprProgram>,
    pub(crate) or_filters: Vec<crate::sql::where_tree::BoundOrGroup>,
}

impl BoundAggregateFilter {
    /// FILTER の参照列を `scalar_mask` へ反映し、embedding を参照するなら `true` を返す
    /// （集計 `sql::aggregate::ReferencedColumns::derive` とウィンドウ `sql::window` の
    /// デコード対象導出が共有する単一実装。漏れると縮小デコードで条件が NULL と取り違えられる）。
    pub(crate) fn mark_referenced(&self, scalar_mask: &mut [bool]) -> bool {
        let mut needs_embedding = false;
        for f in &self.metadata_filters {
            if let Some(slot) = scalar_mask.get_mut(f.column_index()) {
                *slot = true;
            }
        }
        for expr in &self.expr_filters {
            if crate::sql::udf_call::references_embedding(expr) {
                needs_embedding = true;
            }
            crate::sql::udf_call::mark_referenced_scalar_columns(expr, scalar_mask);
        }
        for group in &self.or_filters {
            group.visit_column_indices(&mut |idx| {
                if let Some(slot) = scalar_mask.get_mut(idx) {
                    *slot = true;
                }
            });
            if group.references_embedding() {
                needs_embedding = true;
            }
        }
        needs_embedding
    }
}

/// 集計項目の `FILTER` 述語列を束縛する（[`bind_aggregate_with_dummy_flags`] の `Aggregate`
/// 腕・`Expr` 腕〔隠し集計〕が共有）。空なら `None`。式ノード予算は文全体で共有する
/// （DoS 有界）。`dummy_equality_flags` は渡さず全値検証（FILTER 内に `$n` は存在しない）。
/// `bind_where_predicates` が返す RLS 述語フラグは捨てる（FILTER は RLS の根拠にならない）。
fn bind_aggregate_filter(
    filter: &[WherePredicate],
    schema: &TableSchema,
    udfs: &crate::sql::udf_call::UdfRegistry,
    node_budget: &mut usize,
) -> Result<Option<Box<BoundAggregateFilter>>, SqlSurfaceError> {
    if filter.is_empty() {
        return Ok(None);
    }
    let (metadata_filters, expr_filters, _rls, or_filters) =
        bind_where_predicates(filter, schema, udfs, node_budget, &[])?;
    let expr_filter_programs = compile_expr_filter_programs(&expr_filters);
    Ok(Some(Box::new(BoundAggregateFilter {
        metadata_filters,
        expr_filters,
        expr_filter_programs,
        or_filters,
    })))
}

impl BoundAggregateItem {
    /// クレート外から集計項目 1 つを直接構築する（TASK-186・NOSQL-4。SQL
    /// テキストの構文解析を経由しない入口）。列名解決は [`resolve_aggregate_input`]
    /// （[`bind_aggregate`] と共有する単一実装）へそのまま委譲するため、
    /// 型不整合（`VECTOR`／`TEXT` 列と関数の組み合わせ・未知列）の判定は SQL
    /// 表層と完全に同一。
    ///
    /// `target == AggregateTarget::Star` かつ `func != AggregateFunc::Count`
    /// は、SQL 表層では構文層（`Parser::parse_aggregate_item`）が構造的に
    /// 拒否する組み合わせであり、意味論層（`resolve_aggregate_input`）には
    /// 到達しない。直接構築経路にはその構文層が存在しないため、ここで
    /// 同じ分類（`42601`）を明示的に再現する（さもなければ
    /// `resolve_aggregate_input` の `AggregateArg::Star` 分岐が無条件で
    /// `AggregateInput::AllVisible` を返し、`SUM(*)` 相当が誤って受理
    /// されてしまう）。
    ///
    /// `name`（出力列名）は常に [`crate::sql::allowlist::AggregateFunc::
    /// default_alias`]（`AS <alias>` 相当の指定は本入口では対象外）。
    pub fn bind(
        func: crate::sql::allowlist::AggregateFunc,
        target: AggregateTarget,
        schema: &TableSchema,
    ) -> Result<Self, SqlSurfaceError> {
        use crate::sql::allowlist::{AggregateArg, AggregateFunc};

        if matches!(target, AggregateTarget::Star) && func != AggregateFunc::Count {
            return Err(SqlSurfaceError::unsupported("* is only allowed with COUNT"));
        }
        // `string_agg` は SQL 表層のみ（SQL-57。NoSQL 表層は対象外）。2 引数・内側 ORDER BY を
        // 持てないこの入口では構文層の拒否（`42601`）と同じ分類で拒否する。
        if func == AggregateFunc::StringAgg || func.uses_array_agg_state() {
            return Err(SqlSurfaceError::unsupported(
                "string_agg, array_agg, json_agg and jsonb_agg are not supported by this interface",
            ));
        }
        // 分散系（SQL-57・Issue #1803）も SQL 表層のみ（NoSQL 表層は対象外）。多層防御として拒否する。
        if func.is_variance_family() {
            return Err(SqlSurfaceError::unsupported(
                "variance aggregates are not supported by this interface",
            ));
        }
        // `GROUPING()` も SQL 表層のみ（SQL-59・Issue #1823。NoSQL の `aggregate` は対象外）。
        if func.is_grouping() {
            return Err(SqlSurfaceError::unsupported(
                "GROUPING is not supported by this interface",
            ));
        }
        // `bool_and` / `bool_or` / `every` も SQL 表層のみ（SQL-57・Issue #1805）。
        if func.is_bool_agg() {
            return Err(SqlSurfaceError::unsupported(
                "bool_and, bool_or and every are not supported by this interface",
            ));
        }

        let arg = match target {
            AggregateTarget::Star => AggregateArg::Star,
            AggregateTarget::Column(name) => AggregateArg::Expr(Expr::Ident(name)),
        };

        let udfs = crate::sql::udf_call::UdfRegistry::default();
        let mut node_budget = crate::sql::udf_call::MAX_EXPR_NODES;
        let input = resolve_aggregate_input(
            func,
            &arg,
            schema,
            &udfs,
            &mut node_budget,
            crate::sql::udf_call::ExprArith::Float,
        )?;
        // `sum`／`avg(<VECTOR>)` は SQL 表層のみ（SQL-72。NoSQL・JOIN はこの入口を使う）。従来どおり
        // `42883` で拒否する（Issue #2038・#2039）。
        if matches!(
            input,
            AggregateInput::VectorColumn { .. } | AggregateInput::VectorExpr { .. }
        ) {
            return Err(SqlSurfaceError::undefined_function(
                "VECTOR aggregates are not supported by this interface",
            ));
        }
        let name = func.default_alias().to_string();

        Ok(BoundAggregateItem {
            func,
            input,
            name,
            distinct: false,
            filter: None,
        })
    }

    /// 集計関数（`COUNT`/`SUM`/`AVG`/`MIN`/`MAX`）。
    pub fn func(&self) -> crate::sql::allowlist::AggregateFunc {
        self.func
    }

    /// 出力列名（`AS <alias>` の指定値、省略時は関数名小文字）。
    pub fn name(&self) -> &str {
        &self.name
    }
}

/// SELECT リストの出力列 1 つ（TASK-167・SQL-14。SQL-25 (d) で複数列 `GROUP BY`
/// へ拡張）。`GROUP BY` なしの単一行集計（TASK-166・SQL-13）では `bind_aggregate`
/// が `items` の宣言順で自動生成し、既存挙動を変えない。`GROUP BY` ありの場合は
/// `AggregateSelectItem::GroupKey`／`Aggregate` の並び順をそのまま反映する。
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ProjectionColumn {
    /// `GROUP BY` 列の値（`sql::group_by::GroupKey` の `key_index` 番目の成分から
    /// 復元。`key_index` は [`BoundGroupBy::keys`] の添字）。
    GroupKey { key_index: usize, name: String },
    /// `items[item_index]` の集計結果。
    Aggregate { item_index: usize, name: String },
    /// 集計結果を葉とする算術式の投影項目（Issue #1541・SQL-42 (5) のポインタ）。`program` は
    /// 「グループ出力行ビュー」（`GROUP BY` キー〔`keys`〕→ 集計項目〔`items`。式中の集計呼び出し
    /// 用の内部項目を含む〕の順の列。HAVING／ORDER BY の式と同じ添字系列）を行スカラーとして
    /// 評価する投影モードのステップ列。`result_ty` は RowDescription に公告する結果列型
    /// （`ColumnMeta::Computed`）、`mask` は評価前に値化する行ビュー列（未参照の列の変換
    /// エラーで無関係な式が失敗しないようにする）。`name` は別名、省略時は `?column?`。
    Expr {
        program: crate::sql::expr_program::ExprProgram,
        name: String,
        result_ty: Option<ColumnType>,
        mask: Vec<bool>,
    },
}

/// 集計式項目の内部集計（式中の集計呼び出し）に付ける項目名。利用者が書ける識別子では
/// ありえない先頭の制御文字を含むため、`HAVING`／`ORDER BY` の名前解決
/// （[`resolve_group_reference`]）が可視項目と取り違えたり曖昧エラー（`42702`）を誘発したり
/// しない（Issue #1541）。
fn hidden_aggregate_name(item_index: usize) -> String {
    format!("\u{1}hidden{item_index}")
}

/// 2 つの集計呼び出しが別名を除いて同一か（Issue #1814・SQL-58。`HAVING` 内の集計呼び出しを
/// SELECT リストの同じ集計へまとめ、アキュムレータを共有する判定）。
fn same_aggregate_call(
    a: &crate::sql::allowlist::AggregateItem,
    b: &crate::sql::allowlist::AggregateItem,
) -> bool {
    a.func == b.func
        && a.arg == b.arg
        && a.distinct == b.distinct
        && a.extra_args == b.extra_args
        && a.order_by == b.order_by
        && a.filter == b.filter
}

/// HAVING 述語 1 つを束縛した形（TASK-167・SQL-14）。`item_index` は
/// [`BoundAggregate::items`] の添字（SELECT リストの集計項目、または `HAVING` 内の集計呼び出しを
/// 脱糖した隠し集計項目〔Issue #1814・SQL-58〕を指す）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct BoundHaving {
    pub(crate) item_index: usize,
    pub(crate) op: crate::sql::udf_call::BinOp,
    pub(crate) literal: f64,
}

/// `ORDER BY` 対象を束縛した形（TASK-167・SQL-14。SQL-25 (d) で `GroupKey` に
/// キー番号〔[`BoundGroupBy::keys`] の添字〕を持たせた）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum OrderTarget {
    GroupKey(usize),
    Aggregate(usize),
    /// 式キー（Issue #1188・SQL-26）。[`BoundGroupBy::order_exprs`] の添字。
    Expr(usize),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct BoundOrderBy {
    pub(crate) target: OrderTarget,
    pub(crate) descending: bool,
    /// NULL の出力位置（SQL-56）。束縛段が既定値で確定させ、比較器へそのまま渡す。
    pub(crate) nulls: NullPlacement,
}

/// 束縛済みの `GROUP BY` 句（TASK-167・SQL-14。SQL-25 (d) で複数列へ拡張）。
/// `keys` は宣言順を保持したグループキー列（Issue #1185・SQL-25 (d) で `TEXT` 限定を
/// 外した。並べ替え可能な型〔[`resolve_order_kind`] が `Some` を返す型〕の列か
/// 疑似列 `id`。`descending` は常に `false` で未使用）。`order_by` は宣言順の
/// キー列（Issue #1185・SQL-25 (a)。空なら `ORDER BY` なし）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct BoundGroupBy {
    pub(crate) keys: Vec<BoundOrderKey>,
    /// 式キー（`GROUP BY upper(name)`・`GROUP BY n / 2`。Issue #1817・SQL-58）の実行形。
    /// [`BoundOrderTarget::Expr`] の添字先。`sql::group_by` の全走査が可視性判定・`WHERE`・
    /// 可視性の再検査を通った行に限って行ごとに評価し、その値でグループ化する。
    /// 直接構築経路（NoSQL）は常に空。
    pub(crate) key_exprs: Vec<BoundGroupKeyExpr>,
    pub(crate) having: Vec<BoundHaving>,
    /// 式述語の `HAVING`（Issue #1188・SQL-26）をステップ列コンパイルした実行形。
    /// 「グループ出力行ビュー」（[`group_row_schema`]。`keys`・`items` の順に並ぶ列）を
    /// 行スカラーとして評価し、`Bool(true)` のグループだけを残す。従来形 `having` と
    /// AND 結合。直接構築経路（NoSQL）は常に空。
    pub(crate) having_exprs: Vec<crate::sql::expr_program::ExprProgram>,
    /// 式キーの `ORDER BY`（Issue #1188）。`(コンパイル済み式, 比較規約)`。
    /// [`OrderTarget::Expr`] の添字先。
    pub(crate) order_exprs: Vec<(crate::sql::expr_program::ExprProgram, OrderKind)>,
    /// `having_exprs`／`order_exprs` が参照するグループ出力行ビューの列（`keys`・`items`
    /// の順。長さ `keys.len() + items.len()`）のマスク。参照されない列は評価時に
    /// 値化しない（未参照の列の変換エラーで無関係な式が失敗しないようにする）。
    pub(crate) group_row_mask: Vec<bool>,
    pub(crate) order_by: Vec<BoundOrderBy>,
    pub(crate) limit: Option<usize>,
    /// `FETCH FIRST n ROWS WITH TIES`（SQL-56 (3)・Issue #1793）。真のとき、`OFFSET` 適用後の
    /// `limit` 件目のグループと `ORDER BY` キーが等しいグループを `limit` を超えて返す
    /// （`sql::group_by`。件数が `MAX_GROUPS` を超えたら `54000`）。
    pub(crate) with_ties: bool,
    /// `DISTINCT ON` のグループ前置長。`order_by` の先頭この個数が等しい行は先頭だけを残す。
    pub(crate) distinct_prefix: Option<usize>,
    /// `OFFSET` の検証済み値（`0..=core::MAX_SEARCH_K`。Issue #916・SQL-25 (b)・
    /// TASK-209）。ソート済みグループ列に対し `truncate(limit)` の前に適用する
    /// （`sql::group_by`）。`limit` が `None`（`LIMIT` 句なし）のときは構文段
    /// （`allowlist::parse_aggregate_shape`）が `OFFSET` 単独を `42601` へ落とすため
    /// 常に `0`。[`BoundAggregate::new_grouped`]（TASK-186・NOSQL-5）は本 Issue の
    /// 対象外のため `0` 固定（NoSQL 表層の offset 写像は #947・NOSQL-15 の管轄）。
    pub(crate) offset: usize,
    /// `LIMIT` 省略・`LIMIT ALL` の結果行数上限 `cap`（Issue #1797・SQL-34）。束縛段は上限を
    /// 知らないため既定 `None`。呼び出し段（`core`）が [`BoundAggregate::with_result_cap`] で
    /// 設定し、HAVING なしのときだけ新規グループ追加時に `offset + cap` 超過で中断する。
    pub(crate) result_cap: Option<usize>,
    /// `ROLLUP`・`CUBE`・`GROUPING SETS` の展開後のセット列（Issue #1822・SQL-59）。各要素は
    /// `keys` の添字を昇順・重複なしで並べたもの（空は総計）。`keys` は
    /// `GroupByClause::columns` と 1:1 で同順のため添字をそのまま引き継ぐ。`None` は通常の
    /// 単一セット。直接構築経路（NoSQL）は常に `None`。
    pub(crate) grouping_sets: Option<Vec<Vec<usize>>>,
}

/// 束縛済みの `GROUP BY` 式キー 1 つ（Issue #1817・SQL-58）。基表スキーマに対して投影モード
/// （PostgreSQL の結果型の算術）で束縛した式で、`sql::group_by` が行ごとに `program` を評価する。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct BoundGroupKeyExpr {
    /// デコードマスク（`ReferencedColumns`）導出用の束縛済み式木。
    pub(crate) source: crate::sql::udf_call::BoundExpr,
    /// コンパイル済みステップ列。
    pub(crate) program: crate::sql::expr_program::ExprProgram,
    /// 式の静的型。
    pub(crate) ty: crate::sql::udf_call::ExprType,
    /// 結果列型（RowDescription・行ビューの列型。式キーの値の出力（Issue #1818）が使う。
    /// `None` は公告できない型で、静的型の既定写像へ倒す）。
    pub(crate) result_ty: Option<ColumnType>,
}

impl BoundGroupBy {
    /// キーのうち実カラムを指すものの `schema.columns` 添字列（疑似列 `id` は
    /// 列添字を持たないため除く）。`ReferencedColumns::derive` のスカラー
    /// マスク導出用。
    pub(crate) fn column_indices(&self) -> Vec<usize> {
        self.keys
            .iter()
            .filter_map(|k| match k.target {
                BoundOrderTarget::Column(index) => Some(index),
                BoundOrderTarget::Id | BoundOrderTarget::Expr(_) => None,
            })
            .collect()
    }
}

/// 束縛済みの集計 SELECT 文（TASK-166・SQL-13。TASK-167・SQL-14 で `group_by`・
/// `projection` を追加）。[`crate::sql::aggregate::execute_aggregate`] が直接実行する
/// 入力形。`BoundStatement` と異なり検索固有のフィールド（`ranking`・`limit`・
/// `mode`・`evaluation_order`）を持たない（集計結果の順位付け・取得モードは
/// `sql::group_by`（`GROUP BY` ありの場合のみ）が別途扱うため。
/// [`crate::sql::allowlist::ValidatedAggregate`] のドキュメント参照）。
///
/// フィールドは `pub(crate)` のまま公開しない（`BoundScan`・`BoundStatement` と
/// 同じ作法）。クレート外からはアクセサーメソッド経由で読み取る。`projection`
/// （[`ProjectionColumn`]）・`group_by`（[`BoundGroupBy`]）は非公開のまま維持し
/// （`GroupKey`/`Aggregate` の内部添字・`BoundHaving`/`BoundOrderBy` を経由しない
/// 独立したアクセサーが必要になるため）、代わりに [`Self::has_group_by`] のみを
/// 公開する。SQL テキストを経由しない直接構築は [`Self::new`]（`BoundScan::new`
/// と同じ作法。`GROUP BY` を持たない単一行集計〔TASK-166・SQL-13〕限定。
/// TASK-186・NOSQL-4）。
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct BoundAggregate {
    pub(crate) table: String,
    /// 集計項目（アキュムレータを持つ項目のみ。`GroupKey` 項目は含まない）。
    pub(crate) items: Vec<BoundAggregateItem>,
    pub(crate) metadata_filters: Vec<MetadataFilter>,
    pub(crate) expr_filters: Vec<crate::sql::udf_call::BoundExpr>,
    /// `expr_filters` をステップ列コンパイルした実行形（Issue #353。
    /// `BoundStatement::expr_filter_programs` と同じ 1 対 1 対応の契約）。
    pub(crate) expr_filter_programs: Vec<crate::sql::expr_program::ExprProgram>,
    /// `WHERE` の `OR` 群（TASK-208・SQL-24、Issue #912）。[`Self::new`]・
    /// [`Self::new_grouped`]（NoSQL 表層の直接構築経路）は常に空にする。
    pub(crate) or_filters: Vec<crate::sql::where_tree::BoundOrGroup>,
    pub(crate) rls_predicate_present: bool,
    /// 出力列順（`items` とは独立。`GROUP BY` の有無によらず常に構築する）。
    pub(crate) projection: Vec<ProjectionColumn>,
    /// `GROUP BY` 句（TASK-167・SQL-14）。`None` なら TASK-166・SQL-13 の単一行集計。
    pub(crate) group_by: Option<BoundGroupBy>,
    /// `GROUP BY` なしの `HAVING`（Issue #1819・SQL-58 (4)）。表全体（`WHERE`・RLS を通った
    /// 可視行）を 1 グループとする単一行集計の結果に当てる条件で、キー 0 個で束縛する。
    /// 偽・`NULL` なら 0 行、真なら 1 行を返す（可視行 0 件でも集計の 1 行は作られ、それに
    /// 当たる）。`group_by` は `None` のまま（グループ化の実行器・上限・`has_group_by` を
    /// 「グループ化あり」と取り違えさせない）。適用は単一行の終端処理
    /// （`sql::aggregate::finish_aggregate_result`）が担う。SQL テキスト経由の束縛でのみ `Some`。
    pub(crate) ungrouped_having: Option<BoundGroupBy>,
}

impl BoundAggregate {
    /// `LIMIT` 省略・`LIMIT ALL` の `GROUP BY`／`SELECT DISTINCT` に呼び出し段の結果行数上限
    /// `cap` を設定する（Issue #1797。`core` の主経路・カーソル内側・ビュー外側が束縛直後に
    /// 呼ぶ。明示 `LIMIT` つき・`GROUP BY` なしは変更しない）。
    pub(crate) fn with_result_cap(mut self, cap: usize) -> Self {
        if let Some(g) = self.group_by.as_mut() {
            if g.limit.is_none() {
                g.result_cap = Some(cap);
            }
        }
        self
    }

    /// クレート外から `BoundAggregate` を直接構築する constructor（TASK-186・
    /// NOSQL-4。SQL テキストの構文解析・[`crate::sql::allowlist::validate_sql`]
    /// を経由せずに束縛済み実行計画を組み立てる入口。[`BoundScan::new`] と同じ
    /// 作法）。`GROUP BY` を持たない単一行集計（TASK-166・SQL-13）限定
    /// （`group_by: None` 固定）。`GROUP BY`／`HAVING` を伴う計画
    /// （TASK-167・SQL-14）を直接構築する場合は [`Self::new_grouped`]
    /// （TASK-186・NOSQL-5）を使う。
    ///
    /// `items` が空なら [`SqlSurfaceError::unsupported`]（`42601`。SQL 側で
    /// 集計項目 0 個の SELECT リストは構文エラーになるのと同じ分類）、
    /// [`crate::sql::allowlist::MAX_AGGREGATE_ITEMS`] 超過なら
    /// [`SqlSurfaceError::payload_too_large`]（`54000`）で拒否する
    /// （[`crate::sql::allowlist::check_aggregate_item_count`] と同じ判定を
    /// `Vec` 確保より前に行う）。`rls_predicate_present` は常に `false`
    /// 固定とする（クレート外の呼び出し元は `WHERE` 句の構文を持たないため、
    /// RLS 相当の述語をクライアントが明示的に指定する経路が存在しない。
    /// `EngineCore::execute_bound_aggregate_in_session`（Issue #728）が
    /// `ctx`〔`PolicyContext`〕から RLS を暗黙適用する既存契約はこのフィールド
    /// に依存しないため、`false` 固定でも RLS 境界は保たれる）。
    pub fn new(
        table: String,
        items: Vec<BoundAggregateItem>,
        metadata_filters: Vec<MetadataFilter>,
        expr_filters: Vec<crate::sql::udf_call::BoundExpr>,
    ) -> Result<Self, SqlSurfaceError> {
        if items.is_empty() {
            return Err(SqlSurfaceError::unsupported(
                "aggregate SELECT list must have at least one item",
            ));
        }
        crate::sql::allowlist::check_aggregate_item_count(items.len())?;

        let projection = items
            .iter()
            .enumerate()
            .map(|(item_index, item)| ProjectionColumn::Aggregate {
                item_index,
                name: item.name.clone(),
            })
            .collect();
        let expr_filter_programs = compile_expr_filter_programs(&expr_filters);

        Ok(BoundAggregate {
            table,
            items,
            metadata_filters,
            expr_filters,
            expr_filter_programs,
            or_filters: Vec::new(),
            rls_predicate_present: false,
            projection,
            group_by: None,
            ungrouped_having: None,
        })
    }

    /// `WHERE` の `OR` 群を設定した [`Self`] を返す（Issue #945・NOSQL-14。
    /// NoSQL 表層 `filter` の範囲比較・`IN`・`OR` 拡張が、
    /// `sql::declarative_predicate::bind_declarative_predicates` の束縛結果
    /// （`BoundWhereFilters::into_parts`）をそのまま渡す入口。[`Self::new`]・
    /// [`Self::new_grouped`]・[`Self::new_grouped_by_columns`] のいずれの戻り値にも
    /// 適用できる。`GROUP BY` 用の [`Self::with_group_order_by`]・
    /// [`Self::with_group_offset`] も同じ戻り値にチェーンできる）。
    #[must_use]
    pub fn with_or_filters(
        mut self,
        or_filters: Vec<crate::sql::where_tree::BoundOrGroup>,
    ) -> Self {
        self.or_filters = or_filters;
        self
    }

    /// 集計結果の `ORDER BY` を設定した [`Self`] を返す（Issue #1198・NOSQL-15・
    /// SQL-25 (a)。NoSQL `aggregate` の `sort` を、SQL テキスト経由の
    /// [`bind_group_by_clause`] と同じ解決規則〔[`resolve_group_reference`]〕で
    /// [`BoundGroupBy::order_by`] へ写す builder。`sort` は `GROUP BY` 列名か集計項目の
    /// 既定エイリアスを指す）。空スライスは no-op。`GROUP BY` なし（単一行集計）は
    /// 多層防御で `42601`、件数が [`crate::sql::allowlist::MAX_SCALAR_ORDER_KEYS`] を
    /// 超えれば `54000`（束縛より前に検査）、未知の参照は `22000`、曖昧な参照は `42702`（Issue #1270）。
    pub fn with_group_order_by(
        mut self,
        keys: &[crate::sql::allowlist::ScalarOrderKey],
        schema: &TableSchema,
    ) -> Result<Self, SqlSurfaceError> {
        if keys.is_empty() {
            return Ok(self);
        }
        if keys.len() > crate::sql::allowlist::MAX_SCALAR_ORDER_KEYS {
            return Err(SqlSurfaceError::payload_too_large(
                "too many aggregate ORDER BY keys",
            ));
        }
        let group_by = self.group_by.as_mut().ok_or_else(|| {
            SqlSurfaceError::unsupported("ORDER BY requires GROUP BY in an aggregate")
        })?;
        let mut key_names: Vec<&str> = Vec::with_capacity(group_by.keys.len());
        for key in &group_by.keys {
            let name = match key.target {
                BoundOrderTarget::Column(index) => schema
                    .columns
                    .get(index)
                    .map(|c| c.name.as_str())
                    .ok_or_else(|| SqlSurfaceError::Internal {
                        detail: "GROUP BY key index resolved out of bounds".to_string(),
                    })?,
                BoundOrderTarget::Id => "id",
                // グループキーは列か疑似列 `id` にしか束縛されない（式キーは
                // `ORDER BY` 専用）。到達は配線不備のみ（fail-closed）。
                BoundOrderTarget::Expr(_) => {
                    return Err(SqlSurfaceError::Internal {
                        detail: "GROUP BY key resolved to an expression target".to_string(),
                    })
                }
            };
            key_names.push(name);
        }
        let mut order_by = Vec::with_capacity(keys.len());
        for key in keys {
            let target = resolve_group_reference(&key_names, &[], &self.items, &key.column)?;
            // 集計結果（`Cell`）の ORDER BY は項目の照合を運ばずバイト列順で比較するため、
            // 非バイト列順の照合の MIN/MAX を並べ替えに使う形は `0A000` で拒否する
            // （TABLE-28・Issue #2190。グループキー自体はキーの照合で比較される）。
            if let OrderTarget::Aggregate(idx) = target {
                if matches!(
                    self.items.get(idx).map(|item| &item.input),
                    Some(AggregateInput::CollatedTextColumn { .. })
                ) {
                    return Err(SqlSurfaceError::FeatureNotSupported {
                        detail: "this collation is not supported in this expression".to_string(),
                    });
                }
            }
            order_by.push(BoundOrderBy {
                target,
                descending: key.descending,
                nulls: NullPlacement::pg_default(key.descending),
            });
        }
        group_by.order_by = order_by;
        Ok(self)
    }

    /// 集計結果の `OFFSET` を設定した [`Self`] を返す（Issue #1198・NOSQL-15・
    /// SQL-25 (b)）。[`validate_search_offset`] と同じ範囲（`0..=MAX_SEARCH_K`。
    /// 超過は `22000`）で多層防御的に再検査する。`GROUP BY` なしで `offset > 0` は
    /// `42601`（`0` は no-op）。`limit` なしでも適用される（`sql::group_by`）。
    pub fn with_group_offset(mut self, offset: usize) -> Result<Self, SqlSurfaceError> {
        if offset == 0 {
            return Ok(self);
        }
        let checked = validate_search_offset(u32::try_from(offset).unwrap_or(u32::MAX))?;
        let group_by = self.group_by.as_mut().ok_or_else(|| {
            SqlSurfaceError::unsupported("OFFSET requires GROUP BY in an aggregate")
        })?;
        group_by.offset = checked;
        Ok(self)
    }

    /// クレート外から単一列 `GROUP BY`／`HAVING` 付き実行計画を直接構築する
    /// constructor（TASK-186・NOSQL-5。[`Self::new`] の `GROUP BY` あり版）。
    /// SQL-25 (d) で複数列へ拡張した [`Self::new_grouped_by_columns`] へ
    /// `&[group_by_column]` を渡すだけの委譲になり、挙動・エラー分類は変わらない
    /// （既存呼び出し元の互換性を維持する。破壊的変更にしない）。詳細な検査内容は
    /// [`Self::new_grouped_by_columns`] のドキュメント参照。
    /// [`Self::new`] と同じ理由で常に `false` 固定。
    pub fn new_grouped(
        table: String,
        items: Vec<BoundAggregateItem>,
        metadata_filters: Vec<MetadataFilter>,
        expr_filters: Vec<crate::sql::udf_call::BoundExpr>,
        group_by_column: &str,
        having: Vec<HavingSpec>,
        schema: &TableSchema,
    ) -> Result<Self, SqlSurfaceError> {
        Self::new_grouped_by_columns(
            table,
            items,
            metadata_filters,
            expr_filters,
            &[group_by_column],
            having,
            schema,
        )
    }

    /// クレート外から複数列 `GROUP BY`／`HAVING` 付き実行計画を直接構築する constructor
    /// （SQL-25 (d)。[`Self::new_grouped`] の複数キー版）。SQL テキストを組み立てず、列名解決
    /// （[`resolve_group_by_key`]）・HAVING 対象の型検査（[`check_having_target_is_numeric`]）を
    /// [`bind_group_by_clause`] と共有する。
    ///
    /// - `items`・`having` の検査: [`Self::new_grouped`] と同じ（件数上限・非有限リテラル・範囲外
    ///   `item_index`・非数値対象）。
    /// - `group_by_columns`: 空は `42601`、[`crate::sql::allowlist::MAX_GROUP_BY_COLUMNS`] 超過は
    ///   `54000`（`Vec` 確保より前に判定）、重複は `42601`、各列は `schema` 上の既存列名か疑似列
    ///   `id`（未知列・並べ替え不能な型〔`VECTOR` 等〕は `22000`）。
    /// - 既定は `order_by` 空・`offset` 0。`ORDER BY`／`OFFSET` は [`Self::with_group_order_by`]・
    ///   [`Self::with_group_offset`] で後付けし、`LIMIT` は対象外（`limit: None` 固定）。
    /// - `projection` は `[GroupKey{0..k}] ++ items`（宣言順）の規範形に固定する。
    ///   `rls_predicate_present` は [`Self::new`] と同じ理由で常に `false`。
    pub fn new_grouped_by_columns(
        table: String,
        items: Vec<BoundAggregateItem>,
        metadata_filters: Vec<MetadataFilter>,
        expr_filters: Vec<crate::sql::udf_call::BoundExpr>,
        group_by_columns: &[&str],
        having: Vec<HavingSpec>,
        schema: &TableSchema,
    ) -> Result<Self, SqlSurfaceError> {
        if items.is_empty() {
            return Err(SqlSurfaceError::unsupported(
                "aggregate SELECT list must have at least one item",
            ));
        }
        crate::sql::allowlist::check_aggregate_item_count(items.len())?;
        crate::sql::allowlist::check_having_predicate_count(having.len())?;

        if group_by_columns.is_empty() {
            return Err(SqlSurfaceError::unsupported(
                "GROUP BY must reference at least one column",
            ));
        }
        crate::sql::allowlist::check_group_by_column_count(group_by_columns.len())?;
        for (i, a) in group_by_columns.iter().enumerate() {
            if group_by_columns[..i].contains(a) {
                return Err(SqlSurfaceError::unsupported(format!(
                    "duplicate GROUP BY column {a:?}"
                )));
            }
        }

        let mut keys = Vec::with_capacity(group_by_columns.len());
        for column in group_by_columns {
            keys.push(resolve_group_by_key(schema, column)?);
        }

        let mut bound_having = Vec::with_capacity(having.len());
        for spec in having {
            if !spec.literal.is_finite() {
                return Err(SqlSurfaceError::unsupported(
                    "HAVING literal must be finite",
                ));
            }
            let item = items.get(spec.item_index).ok_or_else(|| {
                SqlSurfaceError::invalid_input(format!(
                    "HAVING item_index {} is out of range",
                    spec.item_index
                ))
            })?;
            check_having_target_is_numeric(item, &item.name)?;
            bound_having.push(BoundHaving {
                item_index: spec.item_index,
                op: spec.op.to_bin_op(),
                literal: spec.literal,
            });
        }

        let mut projection = Vec::with_capacity(items.len() + group_by_columns.len());
        for (key_index, column) in group_by_columns.iter().enumerate() {
            projection.push(ProjectionColumn::GroupKey {
                key_index,
                name: column.to_string(),
            });
        }
        for (item_index, item) in items.iter().enumerate() {
            projection.push(ProjectionColumn::Aggregate {
                item_index,
                name: item.name.clone(),
            });
        }
        let expr_filter_programs = compile_expr_filter_programs(&expr_filters);

        Ok(BoundAggregate {
            table,
            items,
            metadata_filters,
            expr_filters,
            expr_filter_programs,
            or_filters: Vec::new(),
            rls_predicate_present: false,
            projection,
            group_by: Some(BoundGroupBy {
                keys,
                key_exprs: Vec::new(),
                having: bound_having,
                having_exprs: Vec::new(),
                order_exprs: Vec::new(),
                group_row_mask: Vec::new(),
                order_by: Vec::new(),
                limit: None,
                with_ties: false,
                distinct_prefix: None,
                offset: 0,
                result_cap: None,
                grouping_sets: None,
            }),
            ungrouped_having: None,
        })
    }

    /// 束縛対象のテーブル名。
    pub fn table(&self) -> &str {
        &self.table
    }

    /// 集計項目一覧（アキュムレータを持つ項目のみ。`GROUP BY` 列は含まない）。
    pub fn items(&self) -> &[BoundAggregateItem] {
        &self.items
    }

    /// SCALAR 段で適用するメタデータフィルタ一覧（等価・前方一致、TASK-147・EXT-3）。
    pub fn metadata_filters(&self) -> &[MetadataFilter] {
        &self.metadata_filters
    }

    /// `WHERE` の式述語（TASK-79・SQL-9）。UDF インライン展開済み。
    pub fn expr_filters(&self) -> &[crate::sql::udf_call::BoundExpr] {
        &self.expr_filters
    }

    /// `WHERE` の `OR` 群（TASK-208・SQL-24、Issue #912）。
    pub fn or_filters(&self) -> &[crate::sql::where_tree::BoundOrGroup] {
        &self.or_filters
    }

    /// [`BoundStatement::has_where_filters`] と同じ判定（TASK-208・Issue #912）。
    pub fn has_where_filters(&self) -> bool {
        !self.metadata_filters.is_empty()
            || !self.expr_filters.is_empty()
            || !self.or_filters.is_empty()
    }

    /// `WHERE` 句に RLS 相当の述語（テナント境界を表す条件）が含まれるか。
    pub fn rls_predicate_present(&self) -> bool {
        self.rls_predicate_present
    }

    /// `GROUP BY` 句を持つか（`true` なら
    /// [`crate::sql::group_by::execute_grouped_aggregate`]（TASK-167・SQL-14）へ、
    /// `false` なら単一行集計（TASK-166・SQL-13）へ振り分けられる）。
    pub fn has_group_by(&self) -> bool {
        self.group_by.is_some()
    }
}

/// 集計項目 1 つの引数（[`crate::sql::allowlist::AggregateArg`]）を `schema` と照合し、
/// [`AggregateInput`] へ解決する（SQL-13）。列名解決の優先順位（実カラム＞疑似列 `id`）は
/// [`bind_in_session`] の投影束縛・`sql::udf_call::bind_expr_in` と揃える。
///
/// - `*`（`COUNT` 限定。構文層が強制済み）→ [`AggregateInput::AllVisible`]
/// - `id` → `COUNT` は [`AggregateInput::AllVisible`]、それ以外は [`AggregateInput::IdU64`]
/// - `TEXT` 列 → `SUM`/`AVG` は型不整合（`22000`）、それ以外は [`AggregateInput::TextColumn`]
/// - 数値列（`INTEGER`/`BIGINT`/`REAL`/`DOUBLE PRECISION`/`NUMERIC`）→ すべての集計関数を受理
/// - `DATE`/`TIMESTAMP` 列 → `COUNT`・`MIN`/`MAX` を受理、`SUM`/`AVG` は `42883`（式でも同じ）
/// - `VECTOR` 列（裸の列参照）→ `COUNT` は [`AggregateInput::VectorColumnPresence`]（非 NULL 行のみ）、
///   `SUM` は [`AggregateInput::VectorColumn`]（SQL-72 (3)）、それ以外は `42883`
/// - `BOOLEAN`・`ARRAY`・`BYTEA`・`JSON`／`JSONB`・`ENUM`・`UUID` 列 → `COUNT` は受理、
///   `SUM`/`AVG`（`TEXT` 以外は `MIN`/`MAX` も）は `42883`（該当シグネチャの関数が無い）
/// - 上記以外の識別子 → 未知の列（`22000`）
/// - 複合式（`Expr::Call`・`Expr::Binary`・`Expr::Number`）→ `sql::udf_call::bind_expr` に委譲し、
///   `Scalar` 型のみ [`AggregateInput::ScalarExpr`]。`Text`/`Bool` 式の `SUM`/`AVG`・`Bool`/`Vector`
///   式の `MIN`/`MAX` は `42883`、`Vector` 式の `SUM`/`AVG` は要素ごとの集約（SQL-72 (3)）、
///   その他の非スカラー式は型不整合（`22000`）
fn resolve_aggregate_input(
    func: crate::sql::allowlist::AggregateFunc,
    arg: &crate::sql::allowlist::AggregateArg,
    schema: &TableSchema,
    udfs: &crate::sql::udf_call::UdfRegistry,
    node_budget: &mut usize,
    arith: crate::sql::udf_call::ExprArith,
) -> Result<AggregateInput, SqlSurfaceError> {
    use crate::sql::allowlist::{AggregateArg, AggregateFunc};
    use crate::sql::udf_call::ExprType;

    // `MIN`/`MAX(<TEXT 列> COLLATE "x")`（TABLE-28・Issue #2190）: 明示した照合を累積器へ運ぶ。
    // 列以外の式への `COLLATE` は従来どおり式として束縛する（非バイト列順は `0A000`）。
    if matches!(func, AggregateFunc::Min | AggregateFunc::Max) {
        if let AggregateArg::Expr(Expr::Collate {
            expr: inner,
            collation,
        }) = arg
        {
            if let Expr::Ident(name) = inner.as_ref() {
                if let Some((index, column)) = schema
                    .columns
                    .iter()
                    .enumerate()
                    .find(|(_, c)| &c.name == name)
                {
                    if matches!(column.ty, ColumnType::Text | ColumnType::Varchar(_)) {
                        if collation.is_byte_order() {
                            return Ok(AggregateInput::TextColumn(index));
                        }
                        collation.ensure_available()?;
                        return Ok(AggregateInput::CollatedTextColumn {
                            index,
                            collation: *collation,
                        });
                    }
                }
            }
        }
    }

    // 分散系（`variance`／`var_pop`／`var_samp`。SQL-57・Issue #1803）は数値型だけを受理する。
    // 汎用の列分岐は `Sum`／`Avg` 以外の関数に非数値列を素通しするため、ここで先に許可型へ絞り、
    // それ以外は該当シグネチャの関数が無い（`42883`）として拒否する（実行時の内部エラーにしない）。
    if func.is_variance_family() {
        if let AggregateArg::Expr(Expr::Ident(name)) = arg {
            if let Some(column) = schema.columns.iter().find(|c| &c.name == name) {
                if !matches!(
                    column.ty,
                    ColumnType::SmallInt
                        | ColumnType::Integer
                        | ColumnType::BigInt
                        | ColumnType::Real
                        | ColumnType::Double
                        | ColumnType::Numeric { .. }
                ) {
                    return Err(SqlSurfaceError::undefined_function(format!(
                        "function {}() does not exist for the type of column {name:?}",
                        func.default_alias()
                    )));
                }
            }
        }
    }

    match arg {
        AggregateArg::Star => Ok(AggregateInput::AllVisible),
        AggregateArg::Expr(Expr::Ident(name)) => {
            if let Some((index, column)) = schema
                .columns
                .iter()
                .enumerate()
                .find(|(_, c)| &c.name == name)
            {
                return match (&column.ty, func) {
                    (
                        ColumnType::Text | ColumnType::Varchar(_),
                        AggregateFunc::Sum | AggregateFunc::Avg,
                    ) => Err(SqlSurfaceError::undefined_function(format!(
                        "column {name:?} is TEXT and cannot be used with SUM/AVG"
                    ))),
                    (ColumnType::Text | ColumnType::Varchar(_), _) => {
                        // `MIN`／`MAX` は順序比較のため、列の照合が非バイト列順（ICU）なら
                        // 累積器へ照合を運ぶ（TABLE-28・Issue #2190）。`COUNT` は等値だけなので
                        // 照合に依存しない。
                        if matches!(func, AggregateFunc::Min | AggregateFunc::Max) {
                            if let Some(collation) = column.collation.filter(|c| !c.is_byte_order())
                            {
                                collation.ensure_available()?;
                                return Ok(AggregateInput::CollatedTextColumn { index, collation });
                            }
                        }
                        Ok(AggregateInput::TextColumn(index))
                    }
                    // `COUNT(<CHAR 列>)` は NULL でない行を数えるだけで、保存形（n 文字へ空白詰め）の
                    // まま TEXT 列と同じ経路で数えられる。`MIN`／`MAX` は rtrim 順序での集約が
                    // 必要なため後続課題とし、`SUM`／`AVG` と合わせて拒否のまま残す
                    // （TABLE-31・Issue #1566）。
                    (ColumnType::Bpchar(_), AggregateFunc::Count) => {
                        Ok(AggregateInput::TextColumn(index))
                    }
                    (ColumnType::Bpchar(_), _) => Err(SqlSurfaceError::undefined_function(
                        format!("column {name:?} is CHAR and cannot be used with SUM/AVG/MIN/MAX"),
                    )),
                    (ColumnType::Oid | ColumnType::Reg(_), _) => {
                        Err(SqlSurfaceError::undefined_function(format!(
                            "column {name:?} is OID and cannot be used with aggregate functions"
                        )))
                    }
                    // BIT(n) 列は集計の対象外（TABLE-48 (1) のビット列関数は 42883。Issue #2021）。
                    (ColumnType::Bit(_), _) => Err(SqlSurfaceError::undefined_function(format!(
                        "column {name:?} is BIT and cannot be used with aggregate functions"
                    ))),
                    (ColumnType::HalfVec(_), _) => {
                        Err(SqlSurfaceError::undefined_function(format!(
                        "column {name:?} is HALFVEC and cannot be used with aggregate functions"
                    )))
                    }
                    (ColumnType::Int8Vec(_), _) => {
                        Err(SqlSurfaceError::undefined_function(format!(
                        "column {name:?} is INT8VEC and cannot be used with aggregate functions"
                    )))
                    }
                    (ColumnType::SparseVec(_), _) => {
                        Err(SqlSurfaceError::undefined_function(format!(
                        "column {name:?} is SPARSEVEC and cannot be used with aggregate functions"
                    )))
                    }
                    (ColumnType::Vector(_), AggregateFunc::Count) => {
                        Ok(AggregateInput::VectorColumnPresence)
                    }
                    // SQL-72 (3)・Issue #2038・#2039: `sum`／`avg(<VECTOR 列>)` は要素ごとの
                    // 和・平均（vector）。MIN/MAX は従来どおり下の腕で `42883`。
                    (ColumnType::Vector(dim), AggregateFunc::Sum | AggregateFunc::Avg) => {
                        Ok(AggregateInput::VectorColumn { dim: *dim })
                    }
                    (ColumnType::Vector(_), _) => {
                        Err(SqlSurfaceError::undefined_function(format!(
                            "column {name:?} is VECTOR and cannot be used with SUM/AVG/MIN/MAX"
                        )))
                    }
                    // `INTEGER`／`BIGINT` 列は `COUNT`/`SUM`/`AVG`/`MIN`/`MAX`
                    // のすべてで受理する（TABLE-13・TASK-196、Issue #881・
                    // #892）。
                    // `SMALLINT` 列も全集計を受理する（Issue #1559・TABLE-30 ポインタ）。
                    // 結果型（sum→bigint・min/max→smallint）を区別するため専用 variant。
                    (ColumnType::SmallInt, _) => Ok(AggregateInput::SmallIntColumn(index)),
                    (ColumnType::Integer, _) => Ok(AggregateInput::IntegerColumn(index)),
                    (ColumnType::BigInt, _) => Ok(AggregateInput::BigIntColumn(index)),
                    // `REAL`／`DOUBLE PRECISION` 列も同様にすべての集計関数を
                    // 受理する（Issue #892）。
                    (ColumnType::Real, _) => Ok(AggregateInput::RealColumn(index)),
                    (ColumnType::Double, _) => Ok(AggregateInput::DoubleColumn(index)),
                    (ColumnType::Boolean, AggregateFunc::Count) => {
                        Ok(AggregateInput::BooleanColumn(index))
                    }
                    (ColumnType::Boolean, _) => Err(SqlSurfaceError::undefined_function(format!(
                        "column {name:?} is BOOLEAN and cannot be used with SUM/AVG/MIN/MAX"
                    ))),
                    // `DATE`／`TIMESTAMP` 列は `COUNT`・`MIN`/`MAX` を受理する
                    // （暦日・時刻の全順序比較。Issue #892）。`SUM`/`AVG` は
                    // 合計・平均に意味論がないため引き続き拒否する。
                    (
                        ColumnType::Date,
                        AggregateFunc::Count | AggregateFunc::Min | AggregateFunc::Max,
                    ) => Ok(AggregateInput::DateColumn(index)),
                    (ColumnType::Date, _) => Err(SqlSurfaceError::undefined_function(format!(
                        "column {name:?} is DATE and cannot be used with SUM/AVG"
                    ))),
                    (
                        ColumnType::Timestamp,
                        AggregateFunc::Count | AggregateFunc::Min | AggregateFunc::Max,
                    ) => Ok(AggregateInput::TimestampColumn(index)),
                    (ColumnType::Timestamp, _) => Err(SqlSurfaceError::undefined_function(
                        format!("column {name:?} is TIMESTAMP and cannot be used with SUM/AVG"),
                    )),
                    // `TIME` 列は `COUNT`・`MIN`/`MAX` のみ（Issue #1570）。
                    (
                        ColumnType::Time,
                        AggregateFunc::Count | AggregateFunc::Min | AggregateFunc::Max,
                    ) => Ok(AggregateInput::TimeColumn(index)),
                    (ColumnType::Time, _) => Err(SqlSurfaceError::undefined_function(format!(
                        "column {name:?} is TIME and cannot be used with SUM/AVG"
                    ))),
                    // `TIMESTAMPTZ` 列は `COUNT`・`MIN`/`MAX` のみ（Issue #1576）。
                    (
                        ColumnType::TimestampTz,
                        AggregateFunc::Count | AggregateFunc::Min | AggregateFunc::Max,
                    ) => Ok(AggregateInput::TimestampTzColumn(index)),
                    (ColumnType::TimestampTz, _) => Err(SqlSurfaceError::undefined_function(
                        format!("column {name:?} is TIMESTAMPTZ and cannot be used with SUM/AVG"),
                    )),
                    // `INTERVAL` 列は `COUNT`・`MIN`/`MAX`・`SUM`/`AVG` を受理する（Issue #1580）。
                    (ColumnType::Interval, _) => Ok(AggregateInput::IntervalColumn(index)),
                    (ColumnType::Array(_), AggregateFunc::Count) => {
                        Ok(AggregateInput::ArrayColumn(index))
                    }
                    (ColumnType::Array(_), _) => Err(SqlSurfaceError::undefined_function(format!(
                        "column {name:?} is ARRAY and cannot be used with SUM/AVG/MIN/MAX"
                    ))),
                    (ColumnType::Bytea, AggregateFunc::Count) => {
                        Ok(AggregateInput::ByteaColumn(index))
                    }
                    (ColumnType::Bytea, _) => Err(SqlSurfaceError::undefined_function(format!(
                        "column {name:?} is BYTEA and cannot be used with SUM/AVG/MIN/MAX"
                    ))),
                    (ColumnType::Json | ColumnType::Jsonb, AggregateFunc::Count) => {
                        Ok(AggregateInput::JsonColumn(index))
                    }
                    (ColumnType::Json | ColumnType::Jsonb, _) => {
                        Err(SqlSurfaceError::undefined_function(format!(
                            "column {name:?} is JSON and cannot be used with SUM/AVG/MIN/MAX"
                        )))
                    }
                    (ColumnType::Enum(_), AggregateFunc::Count) => {
                        Ok(AggregateInput::EnumColumn(index))
                    }
                    (ColumnType::Enum(_), _) => Err(SqlSurfaceError::undefined_function(format!(
                        "column {name:?} is ENUM and cannot be used with SUM/AVG/MIN/MAX"
                    ))),
                    // `NUMERIC(p, s)` 列は `COUNT`/`SUM`/`AVG`/`MIN`/`MAX` の
                    // すべてで受理する（Issue #892）。列の `precision`/`scale`
                    // をここで複製し保持する（`Accumulator::new` が桁あふれ
                    // 判定・`AVG` の結果 scale 決定に使う）。
                    (ColumnType::Numeric { precision, scale }, _) => {
                        Ok(AggregateInput::NumericColumn {
                            index,
                            precision: *precision,
                            scale: *scale,
                        })
                    }
                    (ColumnType::Uuid, AggregateFunc::Count) => {
                        Ok(AggregateInput::UuidColumn(index))
                    }
                    (ColumnType::Uuid, _) => Err(SqlSurfaceError::undefined_function(format!(
                        "column {name:?} is UUID and cannot be used with SUM/AVG/MIN/MAX"
                    ))),
                };
            }
            if name == "id" && schema.has_pseudo_id() {
                return match func {
                    AggregateFunc::Count => Ok(AggregateInput::AllVisible),
                    _ => Ok(AggregateInput::IdU64),
                };
            }
            Err(SqlSurfaceError::undefined_column(name))
        }
        AggregateArg::Expr(expr) => {
            let (bound, ty, kind) =
                bind_aggregate_arg_expr(expr, schema, udfs, node_budget, arith)?;
            match ty {
                ExprType::Scalar => Ok(scalar_expr_input(bound, kind)),
                // Issue #919・SQL-26: 文字列スカラー関数の式は投影・`WHERE` から
                // 使えるが、集計関数の引数（`SUM`/`AVG`/`MIN`/`MAX`/`COUNT(expr)`）
                // としては受理しない（対象外事項。式評価の結果がスカラーである
                // ことを要求する既存契約を維持する）。
                // 対象ビヘイビア: SQL-26（Issue #920）。`DATE`／`TIMESTAMP` を
                // 直接返す式（集計せず素通しする形）も、上記 TEXT と同じ理由で
                // 集計引数としては対象外とする。
                // Issue #1186: `SUM`／`AVG` に `DATE`／`TIMESTAMP` 式を渡す組み合わせ
                // は列参照と同じく `42883`（undefined_function）で拒否する。
                // 分散系（SQL-57・Issue #1803）は数値スカラー式だけを受理する。numeric 式
                // （`CAST` の結果）は他の集計と同じく後続課題として `0A000`（下の腕）に残す。
                ExprType::Text
                | ExprType::Bool
                | ExprType::Vector
                | ExprType::Date
                | ExprType::Timestamp
                | ExprType::Time
                | ExprType::TimestampTz
                | ExprType::Json
                | ExprType::JsonText
                | ExprType::Interval
                | ExprType::Uuid
                | ExprType::Bytea
                | ExprType::Bit
                | ExprType::Oid | ExprType::Reg(_)
                | ExprType::Array
                    if func.is_variance_family() =>
                {
                    Err(SqlSurfaceError::undefined_function(format!(
                        "function {}() does not exist for a non-numeric expression",
                        func.default_alias()
                    )))
                }
                ExprType::Date | ExprType::Timestamp | ExprType::Time | ExprType::TimestampTz
                    if matches!(func, AggregateFunc::Sum | AggregateFunc::Avg) =>
                {
                    Err(SqlSurfaceError::undefined_function(
                        "SUM/AVG cannot be applied to a DATE, TIMESTAMP, TIMESTAMPTZ or TIME expression",
                    ))
                }
                // Issue #1349: 列参照と同じ型・同じ関数には同じコードを返す（ERR-2）。
                // `TEXT`／`BOOLEAN`／`VECTOR` 式への `SUM`／`AVG`、`BOOLEAN`／`VECTOR`
                // 式への `MIN`／`MAX` は該当シグネチャの関数が無いため `42883`。
                // SQL-72 (3)・Issue #2038・#2039: `VECTOR` 式への `SUM`／`AVG` は要素ごとの
                // 和・平均を受理する（下の腕で `SUM`／`AVG` が残るのは TEXT／BOOLEAN のみ）。
                ExprType::Vector if matches!(func, AggregateFunc::Sum | AggregateFunc::Avg) => {
                    let program = crate::sql::expr_program::ExprProgram::compile(&bound);
                    Ok(AggregateInput::VectorExpr {
                        source: bound,
                        program,
                        dim: schema.vector_dim().unwrap_or(0),
                    })
                }
                ExprType::Text | ExprType::Bool | ExprType::Vector
                    if matches!(func, AggregateFunc::Sum | AggregateFunc::Avg) =>
                {
                    Err(SqlSurfaceError::undefined_function(
                        "SUM/AVG cannot be applied to a non-numeric expression",
                    ))
                }
                ExprType::Bool | ExprType::Vector
                    if matches!(func, AggregateFunc::Min | AggregateFunc::Max) =>
                {
                    Err(SqlSurfaceError::undefined_function(
                        "MIN/MAX cannot be applied to a BOOLEAN or VECTOR expression",
                    ))
                }
                // SQL-57・Issue #1809: Text／Bool／日時式は `COUNT`・`MIN`／`MAX`（Bool を除く）を
                // 受理する（`SUM`／`AVG`・分散系・Bool／Vector の `MIN`／`MAX` は上の腕で `42883`）。
                ExprType::Text
                | ExprType::Bool
                | ExprType::Date
                | ExprType::Timestamp
                | ExprType::Time
                | ExprType::TimestampTz => {
                    let program = crate::sql::expr_program::ExprProgram::compile(&bound);
                    Ok(AggregateInput::TypedExpr {
                        source: bound,
                        program,
                        ty,
                    })
                }
                ExprType::Vector | ExprType::Json | ExprType::JsonText => {
                    Err(SqlSurfaceError::invalid_input(
                        "aggregate argument must evaluate to a scalar",
                    ))
                }
                // INTERVAL 式の集計は未対応（Issue #1581 の対象外。列の集計・比較は #1580）。
                ExprType::Interval => Err(SqlSurfaceError::FeatureNotSupported {
                    detail: "aggregates over INTERVAL expressions are not supported yet"
                        .to_string(),
                }),
                // numeric 式（CAST の結果）の集計は未対応（Issue #1591）。fail-closed で拒否する。
                ExprType::Numeric
                | ExprType::Uuid
                | ExprType::Bytea
                | ExprType::Array
                | ExprType::Bit
                | ExprType::Oid | ExprType::Reg(_) => {
                    Err(SqlSurfaceError::FeatureNotSupported {
                        detail: "aggregates over CAST result expressions are not supported yet"
                            .to_string(),
                    })
                }
            }
        }
    }
}

/// 集計関数の式引数を束縛し、整数として累積するならその種別を返す（[`resolve_aggregate_input`]・
/// [`resolve_count_distinct_input`] が共有する。Issue #4647）。`smallint`・`integer` の式だけを整数とし、
/// `bigint` の式（2^53 を超える値を正確に運べない）と浮動小数の式は倍精度で累積する。`arith` が
/// [`ExprArith::Float`](crate::sql::udf_call::ExprArith::Float) なら、計算も累積も倍精度にする。
fn bind_aggregate_arg_expr(
    expr: &Expr,
    schema: &TableSchema,
    udfs: &crate::sql::udf_call::UdfRegistry,
    node_budget: &mut usize,
    arith: crate::sql::udf_call::ExprArith,
) -> Result<
    (
        crate::sql::udf_call::BoundExpr,
        crate::sql::udf_call::ExprType,
        Option<crate::sql::udf_call::NumericKind>,
    ),
    SqlSurfaceError,
> {
    use crate::sql::udf_call::{self, ExprArith, NumericKind};
    if arith == ExprArith::Float {
        let (bound, ty) =
            udf_call::bind_expr_with_arith(expr, schema, udfs, node_budget, ExprArith::Float)?;
        return Ok((bound, ty, None));
    }
    let (bound, ty, col) = udf_call::bind_aggregate_input_expr(expr, schema, udfs, node_budget)?;
    udf_call::reject_json_operand(ty)?;
    let kind = match col {
        Some(ColumnType::SmallInt) => Some(NumericKind::Int2),
        Some(ColumnType::Integer) => Some(NumericKind::Int4),
        _ => None,
    };
    Ok((bound, ty, kind))
}

fn scalar_expr_input(
    bound: crate::sql::udf_call::BoundExpr,
    kind: Option<crate::sql::udf_call::NumericKind>,
) -> AggregateInput {
    let program = crate::sql::expr_program::ExprProgram::compile(&bound);
    AggregateInput::ScalarExpr {
        source: bound,
        program,
        kind,
    }
}

/// 整数の式引数の集計を倍精度の累積・結果型にする（Issue #4647）。変わったときだけ `true`
/// （`count` は入力の型で結果が変わらない）。
fn widen_to_double(func: crate::sql::allowlist::AggregateFunc, input: &mut AggregateInput) -> bool {
    match input {
        AggregateInput::ScalarExpr { kind, .. }
            if func != crate::sql::allowlist::AggregateFunc::Count =>
        {
            kind.take().is_some()
        }
        _ => false,
    }
}

/// 集計項目 1 つの入力解決の振り分け（[`bind_aggregate`] の可視項目・集計式項目の内部項目が共有する）。
/// `string_agg`（SQL-57）は常に専用の [`resolve_string_agg_input`] へ送る（汎用の
/// [`resolve_aggregate_input`] へ落とすと非 text の引数が束縛に成功し、実行時に内部エラーになる）。
fn resolve_aggregate_item_input(
    item: &crate::sql::allowlist::AggregateItem,
    schema: &TableSchema,
    udfs: &crate::sql::udf_call::UdfRegistry,
    node_budget: &mut usize,
    group_by_columns: &[String],
    key_exprs_norm: &[Expr],
    arith: crate::sql::udf_call::ExprArith,
) -> Result<AggregateInput, SqlSurfaceError> {
    if item.func == crate::sql::allowlist::AggregateFunc::StringAgg {
        return resolve_string_agg_input(item, schema, udfs, node_budget, arith);
    }
    if item.func.uses_array_agg_state() {
        return resolve_array_agg_input(item, schema, udfs, node_budget, arith);
    }
    if item.func.is_bool_agg() {
        return resolve_bool_agg_input(item.func, &item.arg, schema, udfs, node_budget, arith);
    }
    if item.func.is_grouping() {
        return resolve_grouping_input(item, group_by_columns, key_exprs_norm, schema);
    }
    if item.distinct && item.func == crate::sql::allowlist::AggregateFunc::Count {
        resolve_count_distinct_input(&item.arg, schema, udfs, node_budget, arith)
    } else if item.distinct {
        // Issue #3263: `SUM`／`AVG(DISTINCT)` は非 DISTINCT と同じ型検査で束縛し、DISTINCT キーを
        // 定義できない VECTOR 系入力だけを `22000` で拒否する（`COUNT(DISTINCT <VECTOR>)` と同契約）。
        let input =
            resolve_aggregate_input(item.func, &item.arg, schema, udfs, node_budget, arith)?;
        if matches!(
            input,
            AggregateInput::VectorColumn { .. } | AggregateInput::VectorExpr { .. }
        ) {
            return Err(SqlSurfaceError::invalid_input(
                "VECTOR has no canonical equality and cannot be used with DISTINCT aggregates",
            ));
        }
        Ok(input)
    } else {
        resolve_aggregate_input(item.func, &item.arg, schema, udfs, node_budget, arith)
    }
}

/// `GROUPING(<式>, ...)` の引数を `GROUP BY` キーの添字列へ束縛する（SQL-59 (1)・Issue #1823。
/// [`resolve_aggregate_item_input`] からのみ呼ばれる）。各引数は、式キーと構造一致する部分木を
/// 予約内部名へ置き換えた（[`substitute_group_key_exprs`]）うえで、`group_by_columns`（全セットの
/// キーの和集合）のいずれかの裸識別子でなければならない。キーでない既存の列は `42803`、未知の
/// 列は `42703`、それ以外の式（キーと一致しない式・`$n`・部分クエリ等）は `42803`。
/// `GROUP BY` が無い文（`group_by_columns` が空）は常に `42803`。エラー文言は固定で、列の値・
/// 他テナントの情報を含めない。判定は文の形とスキーマだけで決まり、行には依存しない。
fn resolve_grouping_input(
    item: &crate::sql::allowlist::AggregateItem,
    group_by_columns: &[String],
    key_exprs_norm: &[Expr],
    schema: &TableSchema,
) -> Result<AggregateInput, SqlSurfaceError> {
    use crate::sql::allowlist::AggregateArg;

    let not_a_key = || SqlSurfaceError::GroupingError {
        detail: "arguments to GROUPING must be grouping expressions of the associated query level",
    };
    let AggregateArg::Expr(first) = &item.arg else {
        return Err(not_a_key());
    };
    let mut keys = Vec::with_capacity(item.extra_args.len().saturating_add(1));
    for arg in std::iter::once(first).chain(item.extra_args.iter()) {
        match substitute_group_key_exprs(arg, key_exprs_norm) {
            Expr::Ident(name) => match group_by_columns.iter().position(|c| *c == name) {
                Some(index) => keys.push(index),
                None => return Err(ungrouped_column_error(schema, &name)),
            },
            other => {
                // キーと一致しない式でも、式中の未知列は裸の列参照と同じく `42703` を先に返す
                // （式の形で公開エラー契約が変わらないようにする）。
                for name in crate::sql::allowlist::expr_bare_idents(&other) {
                    if crate::sql::allowlist::group_key_expr_placeholder_index(&name).is_none()
                        && name != "id"
                        && !schema.columns.iter().any(|c| c.name == name)
                    {
                        return Err(SqlSurfaceError::undefined_column(&name));
                    }
                }
                return Err(not_a_key());
            }
        }
    }
    Ok(AggregateInput::GroupingKeys(keys))
}

/// `bool_and` / `bool_or` / `every` の引数を束縛する（SQL-57・Issue #1805）。受理するのは
/// boolean 列の裸参照（[`AggregateInput::BooleanColumn`]）と、`ExprType::Bool` に束縛される式
/// （比較式。[`AggregateInput::BoolExpr`]）だけ。それ以外の型は該当シグネチャの関数が無い
/// 扱い（`42883`）、未知の列は `42703`。汎用の [`resolve_aggregate_input`] へ落とすと非 boolean の
/// 引数が束縛に成功し実行時に内部エラーになるため、専用に絞る。
fn resolve_bool_agg_input(
    func: crate::sql::allowlist::AggregateFunc,
    arg: &crate::sql::allowlist::AggregateArg,
    schema: &TableSchema,
    udfs: &crate::sql::udf_call::UdfRegistry,
    node_budget: &mut usize,
    arith: crate::sql::udf_call::ExprArith,
) -> Result<AggregateInput, SqlSurfaceError> {
    use crate::sql::allowlist::AggregateArg;
    use crate::sql::udf_call::ExprType;

    let fname = func.default_alias();
    let no_function = || {
        SqlSurfaceError::undefined_function(format!(
            "function {fname} is only defined for boolean arguments"
        ))
    };
    match arg {
        AggregateArg::Star => Err(SqlSurfaceError::unsupported(
            "'*' is only allowed inside COUNT(*)",
        )),
        AggregateArg::Expr(Expr::Ident(name)) => {
            if let Some((index, column)) = schema
                .columns
                .iter()
                .enumerate()
                .find(|(_, c)| &c.name == name)
            {
                return match column.ty {
                    ColumnType::Boolean => Ok(AggregateInput::BooleanColumn(index)),
                    _ => Err(no_function()),
                };
            }
            if name == "id" && schema.has_pseudo_id() {
                return Err(no_function());
            }
            Err(SqlSurfaceError::undefined_column(name))
        }
        AggregateArg::Expr(expr) => {
            let (bound, ty) =
                crate::sql::udf_call::bind_expr_with_arith(expr, schema, udfs, node_budget, arith)?;
            match ty {
                ExprType::Bool => {
                    let program = crate::sql::expr_program::ExprProgram::compile(&bound);
                    Ok(AggregateInput::BoolExpr {
                        source: bound,
                        program,
                    })
                }
                _ => Err(no_function()),
            }
        }
    }
}

/// `string_agg` の text 引数 1 つを束縛する（SQL-57・Issue #1800）。裸の text 列は式束縛を
/// 経由せず列参照へ直接束縛する（式束縛は非バイト列順の照合の列を `0A000` で拒否するが、
/// `string_agg` の値は照合に依存しないため。照合は `DISTINCT`／`ORDER BY` の比較にだけ使う）。
/// 型の扱い: text（`VARCHAR`・`CHAR(n)` を含む）だけを受理し、bytea は `0A000`（対象外）、
/// それ以外は該当シグネチャの関数が無いとして `42883`（PostgreSQL と同じ）。
fn bind_string_agg_text_arg(
    expr: &Expr,
    schema: &TableSchema,
    udfs: &crate::sql::udf_call::UdfRegistry,
    node_budget: &mut usize,
    arith: crate::sql::udf_call::ExprArith,
) -> Result<BoundTextArg, SqlSurfaceError> {
    use crate::sql::udf_call::{BoundExpr, BuiltinFn, ExprType};

    let no_function = || {
        SqlSurfaceError::undefined_function(
            "function string_agg is only defined for text arguments",
        )
    };
    let bytea_unsupported = || SqlSurfaceError::FeatureNotSupported {
        detail: "string_agg over bytea is not supported".to_string(),
    };
    let (bound, collation) = if matches!(expr, Expr::Null) {
        // 型が text と確定する引数位置の NULL リテラル。NULL 値の行は読み飛ばし、NULL 区切りは
        // 何も置かない（PostgreSQL と同じ）ため、そのまま通常の評価経路へ流す。
        *node_budget = node_budget
            .checked_sub(1)
            .ok_or_else(|| SqlSurfaceError::payload_too_large("expression is too large"))?;
        (BoundExpr::Null, crate::collation::Collation::DEFAULT)
    } else if let Expr::Ident(name) = expr {
        if let Some((index, column)) = schema
            .columns
            .iter()
            .enumerate()
            .find(|(_, c)| &c.name == name)
        {
            match &column.ty {
                ColumnType::Text | ColumnType::Varchar(_) | ColumnType::Bpchar(_) => {
                    *node_budget = node_budget.checked_sub(1).ok_or_else(|| {
                        SqlSurfaceError::payload_too_large("expression is too large")
                    })?;
                    let collation = crate::collation::Collation::effective(None, column.collation);
                    collation.ensure_available()?;
                    let leaf = BoundExpr::TextColumnRef { index };
                    // `CHAR(n)` は text へ変換した値（末尾の半角空白を除く）で連結する
                    // （PostgreSQL の bpchar→text 変換と同じ。TABLE-31）。
                    let bound = if matches!(column.ty, ColumnType::Bpchar(_)) {
                        BoundExpr::Builtin {
                            f: BuiltinFn::BpcharToText,
                            args: vec![leaf],
                        }
                    } else {
                        leaf
                    };
                    (bound, collation)
                }
                ColumnType::Bytea => return Err(bytea_unsupported()),
                _ => return Err(no_function()),
            }
        } else if name == "id" && schema.has_pseudo_id() {
            return Err(no_function());
        } else {
            return Err(SqlSurfaceError::undefined_column(name));
        }
    } else {
        let (bound, ty) =
            crate::sql::udf_call::bind_expr_with_arith(expr, schema, udfs, node_budget, arith)?;
        match ty {
            ExprType::Text => (bound, crate::collation::Collation::DEFAULT),
            ExprType::Bytea => return Err(bytea_unsupported()),
            _ => return Err(no_function()),
        }
    };
    let program = crate::sql::expr_program::ExprProgram::compile(&bound);
    Ok(BoundTextArg {
        source: bound,
        program,
        collation,
    })
}

/// 値・区切りに対応する合成／再利用キー 1 つ（[`resolve_string_agg_input`] 用）。
fn string_agg_arg_key(
    source: StringAggKeySource,
    descending: bool,
    nulls: Option<NullPlacement>,
    collation: crate::collation::Collation,
) -> StringAggOrderKey {
    StringAggOrderKey {
        source,
        key: BoundOrderKey {
            // 取得元が `Value`／`Delimiter` のキーでは参照されない（取得元で値を決める）。
            target: BoundOrderTarget::Id,
            kind: OrderKind::Bytes,
            descending,
            nulls: nulls.unwrap_or_else(|| NullPlacement::pg_default(descending)),
            collation,
        },
    }
}

/// `string_agg([DISTINCT] <値>, <区切り> [ORDER BY ...])`（SQL-57・Issue #1800）の入力解決。
///
/// - 引数は text だけ（[`bind_string_agg_text_arg`]）。構文層が引数の個数を `42883` で検査済み
/// - 内側 `ORDER BY` のキーは、値・区切りと構文上等しければその引数を再利用（評価を重ねない）、
///   裸の列・疑似列 `id` は広域取得・集計文と同じ列比較（型ごとの比較規約・照合）、それ以外は
///   式として束縛する（テーブルの列スコープ。集計の別名・出力列は参照できない）
/// - `DISTINCT` では、全キーが値または区切りと構文上等しくなければ `42P10`。`ORDER BY` が無い
///   `DISTINCT` は PostgreSQL の並べ替えによる重複排除に合わせて（値, 区切り）の昇順キーを合成し、
///   `ORDER BY` がある場合は引数のうち未指定のものを昇順キーとして後ろへ足す
fn resolve_string_agg_input(
    item: &crate::sql::allowlist::AggregateItem,
    schema: &TableSchema,
    udfs: &crate::sql::udf_call::UdfRegistry,
    node_budget: &mut usize,
    arith: crate::sql::udf_call::ExprArith,
) -> Result<AggregateInput, SqlSurfaceError> {
    use crate::sql::allowlist::AggregateArg;

    let value_expr = match &item.arg {
        AggregateArg::Expr(e) => e,
        AggregateArg::Star => {
            return Err(SqlSurfaceError::unsupported(
                "'*' is only allowed inside COUNT(*)",
            ))
        }
    };
    let delimiter_expr = match item.extra_args.as_slice() {
        [d] => d,
        _ => {
            return Err(SqlSurfaceError::undefined_function(
                "function string_agg requires exactly two arguments",
            ))
        }
    };
    let value = bind_string_agg_text_arg(value_expr, schema, udfs, node_budget, arith)?;
    let delimiter = bind_string_agg_text_arg(delimiter_expr, schema, udfs, node_budget, arith)?;

    let mut keys: Vec<StringAggOrderKey> =
        Vec::with_capacity(item.order_by.len().saturating_add(2));
    for k in &item.order_by {
        let key = if k.expr == *value_expr {
            string_agg_arg_key(
                StringAggKeySource::Value,
                k.descending,
                k.nulls,
                value.collation,
            )
        } else if k.expr == *delimiter_expr {
            string_agg_arg_key(
                StringAggKeySource::Delimiter,
                k.descending,
                k.nulls,
                delimiter.collation,
            )
        } else if item.distinct {
            // 値・区切りに現れない式は、重複排除後の行へ一意に対応しないため拒否する。
            return Err(SqlSurfaceError::AggregateOrderByNotInArguments);
        } else {
            bind_aggregate_free_order_key(
                k,
                schema,
                udfs,
                node_budget,
                order_kind_for_expr_type,
                arith,
            )?
        };
        keys.push(key);
    }
    if item.distinct {
        // 未指定の引数を昇順キーとして足す（PostgreSQL の DISTINCT 集計の並べ替え規則）。
        if !keys.iter().any(|k| k.source == StringAggKeySource::Value) {
            keys.push(string_agg_arg_key(
                StringAggKeySource::Value,
                false,
                None,
                value.collation,
            ));
        }
        if !keys
            .iter()
            .any(|k| k.source == StringAggKeySource::Delimiter)
        {
            keys.push(string_agg_arg_key(
                StringAggKeySource::Delimiter,
                false,
                None,
                delimiter.collation,
            ));
        }
    }
    Ok(AggregateInput::StringAgg(Box::new(StringAggInput {
        value,
        delimiter,
        keys,
        distinct: item.distinct,
    })))
}

/// `array_agg` の引数を束縛し、要素の取得元と要素型を返す（SQL-57・Issue #1801）。
///
/// - 裸の列: 列の値をネイティブに複製する（`bigint` を f64 へ落とさない）。対応する型は
///   text・varchar・boolean・integer・bigint・real・double・date・timestamp・uuid・
///   numeric(p,s)・bytea・json・jsonb。smallint・char(n)・time・interval 以外の timestamptz・vector・
///   配列・ENUM と疑似列 `id` は `0A000`（fail-closed。`char(n)` を text 配列へ黙って変換しない）
/// - それ以外の式: `ARRAY[<式>]` の 1 要素と同じ型規則（[`crate::sql::udf_call::bind_array_agg_element`]）
fn bind_array_agg_value(
    expr: &Expr,
    schema: &TableSchema,
    udfs: &crate::sql::udf_call::UdfRegistry,
    node_budget: &mut usize,
    fname: &str,
    arith: crate::sql::udf_call::ExprArith,
) -> Result<(ArrayAggValue, crate::catalog::ArrayElemType), SqlSurfaceError> {
    use crate::catalog::ArrayElemType;

    let unsupported = |detail: &str| SqlSurfaceError::FeatureNotSupported {
        detail: detail.to_string(),
    };
    if let Expr::Ident(name) = expr {
        let Some((index, column)) = schema
            .columns
            .iter()
            .enumerate()
            .find(|(_, c)| &c.name == name)
        else {
            if name == "id" && schema.has_pseudo_id() {
                return Err(unsupported(&format!(
                    "{fname} over the id pseudo column is not supported"
                )));
            }
            return Err(SqlSurfaceError::undefined_column(name));
        };
        let elem = match &column.ty {
            ColumnType::Text | ColumnType::Varchar(_) => ArrayElemType::Text,
            ColumnType::Boolean => ArrayElemType::Bool,
            ColumnType::Integer => ArrayElemType::Integer,
            ColumnType::BigInt => ArrayElemType::BigInt,
            ColumnType::Real => ArrayElemType::Real,
            ColumnType::Double => ArrayElemType::Double,
            ColumnType::Date => ArrayElemType::Date,
            ColumnType::Timestamp => ArrayElemType::Timestamp,
            ColumnType::Uuid => ArrayElemType::Uuid,
            ColumnType::Numeric { precision, scale } => ArrayElemType::Numeric {
                precision: *precision,
                scale: *scale,
            },
            ColumnType::Bytea => ArrayElemType::Bytea,
            ColumnType::Json => ArrayElemType::Json,
            ColumnType::Jsonb => ArrayElemType::Jsonb,
            ColumnType::SmallInt => ArrayElemType::SmallInt,
            ColumnType::Time => ArrayElemType::Time,
            ColumnType::Interval => ArrayElemType::Interval,
            ColumnType::TimestampTz => ArrayElemType::TimestampTz,
            ColumnType::Bpchar(_)
            | ColumnType::Bit(_)
            | ColumnType::Oid
            | ColumnType::Reg(_)
            | ColumnType::HalfVec(_)
            | ColumnType::Int8Vec(_)
            | ColumnType::SparseVec(_)
            | ColumnType::Vector(_)
            | ColumnType::Array(_)
            | ColumnType::Enum(_) => {
                return Err(unsupported(&format!(
                    "{fname} over this column type is not supported yet"
                )))
            }
        };
        *node_budget = node_budget
            .checked_sub(1)
            .ok_or_else(|| SqlSurfaceError::payload_too_large("expression is too large"))?;
        return Ok((ArrayAggValue::Column { index }, elem));
    }
    let (bound, elem) =
        crate::sql::udf_call::bind_array_agg_element(expr, schema, udfs, node_budget, arith)?;
    let program = crate::sql::expr_program::ExprProgram::compile(&bound);
    Ok((
        ArrayAggValue::Expr {
            source: bound,
            program,
        },
        elem,
    ))
}

/// `array_agg([DISTINCT] <式> [ORDER BY ...])`（SQL-57・Issue #1801）の入力解決。
///
/// - 引数は 1 つ（個数違いは構文層が `42883`/`42601`）。要素型は [`bind_array_agg_value`]
/// - 内側 `ORDER BY` のキーは `string_agg` と同じ自由キー束縛
///   （[`bind_aggregate_free_order_key`]。引数と構文上等しいキーも同じ経路で再評価する）
/// - `DISTINCT` は全キーが引数と構文上等しくなければ `42P10`。`ORDER BY` に引数が無ければ
///   引数の昇順キーを合成する（PostgreSQL の並べ替えによる重複排除と同じ出力順）
/// - 順序・等価の演算子が無い型（`json`）は `42883`、本実装が比較キーを持たない `bytea` は
///   `0A000`（`DISTINCT`／引数を指す `ORDER BY` のときだけ。通常の集約は受理する）
fn resolve_array_agg_input(
    item: &crate::sql::allowlist::AggregateItem,
    schema: &TableSchema,
    udfs: &crate::sql::udf_call::UdfRegistry,
    node_budget: &mut usize,
    arith: crate::sql::udf_call::ExprArith,
) -> Result<AggregateInput, SqlSurfaceError> {
    use crate::catalog::ArrayElemType;
    use crate::sql::allowlist::{AggregateArg, AggregateOrderKey};

    let value_expr = match &item.arg {
        AggregateArg::Expr(e) => e,
        AggregateArg::Star => {
            return Err(SqlSurfaceError::unsupported(
                "'*' is only allowed inside COUNT(*)",
            ))
        }
    };
    if !item.extra_args.is_empty() {
        return Err(SqlSurfaceError::undefined_function(format!(
            "function {} requires exactly one argument",
            item.func.default_alias()
        )));
    }
    let output = match item.func {
        crate::sql::allowlist::AggregateFunc::JsonAgg => ArrayAggOutput::Json,
        crate::sql::allowlist::AggregateFunc::JsonbAgg => ArrayAggOutput::Jsonb,
        _ => ArrayAggOutput::Array,
    };
    let (value, elem) = bind_array_agg_value(
        value_expr,
        schema,
        udfs,
        node_budget,
        item.func.default_alias(),
        arith,
    )?;
    // TIMESTAMPTZ の JSON 化は未対応。確定時の XX000 ではなく束縛時に 0A000 で拒否する（Issue #3233）。
    if !matches!(output, ArrayAggOutput::Array) && elem == ArrayElemType::TimestampTz {
        return Err(SqlSurfaceError::FeatureNotSupported {
            detail: format!(
                "{} over timestamptz is not supported yet",
                item.func.default_alias()
            ),
        });
    }
    let orders_by_value = item.distinct || item.order_by.iter().any(|k| k.expr == *value_expr);
    if orders_by_value {
        match elem {
            ArrayElemType::Json => {
                return Err(SqlSurfaceError::undefined_function(
                    "could not identify an equality or ordering operator for type json",
                ))
            }
            ArrayElemType::Bytea => {
                return Err(SqlSurfaceError::FeatureNotSupported {
                    detail: format!(
                        "DISTINCT or ORDER BY over bytea in {} is not supported yet",
                        item.func.default_alias()
                    ),
                })
            }
            // スカラー BIT は比較・順序づけが未解禁（cast-only）。配列要素も同じ側に置く（Issue #3235）。
            ArrayElemType::Bit(_) => {
                return Err(SqlSurfaceError::FeatureNotSupported {
                    detail: "DISTINCT or ORDER BY over bit in array_agg is not supported yet"
                        .to_string(),
                })
            }
            // スカラー INTERVAL の式キーによる並べ替えは未対応（`order_kind_for_expr_type`）。
            // 配列要素も同じ側に置き、キー束縛段より前に分かりやすく拒否する（Issue #3234）。
            ArrayElemType::Interval => {
                return Err(SqlSurfaceError::FeatureNotSupported {
                    detail: "DISTINCT or ORDER BY over interval in array_agg is not supported yet"
                        .to_string(),
                })
            }
            // 比較・順序づけに支障のない要素型。要素型の追加時に判断を強制する（Issue #3229）。
            ArrayElemType::Text
            | ArrayElemType::Varchar(_)
            | ArrayElemType::Bpchar(_)
            | ArrayElemType::Bool
            | ArrayElemType::Integer
            | ArrayElemType::SmallInt
            | ArrayElemType::BigInt
            | ArrayElemType::Real
            | ArrayElemType::Double
            | ArrayElemType::Date
            | ArrayElemType::Timestamp
            | ArrayElemType::Time
            | ArrayElemType::TimestampTz
            | ArrayElemType::Uuid
            | ArrayElemType::Numeric { .. }
            | ArrayElemType::Jsonb
            | ArrayElemType::Enum => {}
        }
    }
    let mut keys: Vec<StringAggOrderKey> =
        Vec::with_capacity(item.order_by.len().saturating_add(1));
    for k in &item.order_by {
        // `DISTINCT` では重複排除後の行へ一意に対応しない式を拒否する。
        if item.distinct && k.expr != *value_expr {
            return Err(SqlSurfaceError::AggregateOrderByNotInArguments);
        }
        keys.push(bind_aggregate_free_order_key(
            k,
            schema,
            udfs,
            node_budget,
            order_kind_for_array_agg_key_type,
            arith,
        )?);
    }
    if item.distinct && !item.order_by.iter().any(|k| k.expr == *value_expr) {
        let synthesized = AggregateOrderKey {
            expr: value_expr.clone(),
            descending: false,
            nulls: None,
        };
        keys.push(bind_aggregate_free_order_key(
            &synthesized,
            schema,
            udfs,
            node_budget,
            order_kind_for_array_agg_key_type,
            arith,
        )?);
    }
    Ok(AggregateInput::ArrayAgg(Box::new(ArrayAggInput {
        value,
        elem,
        keys,
        distinct: item.distinct,
        output,
    })))
}

/// 値・区切りと等しくない `ORDER BY` キー 1 つを束縛する（[`resolve_string_agg_input`] と
/// [`resolve_array_agg_input`] が共有する。後者は `array_agg` の内側 `ORDER BY` の全キーに使う）。
/// `kind_of` は式キーの静的型から比較規約を決める関数（`array_agg` だけ uuid を許す）。
fn bind_aggregate_free_order_key(
    k: &crate::sql::allowlist::AggregateOrderKey,
    schema: &TableSchema,
    udfs: &crate::sql::udf_call::UdfRegistry,
    node_budget: &mut usize,
    kind_of: fn(crate::sql::udf_call::ExprType) -> Result<OrderKind, SqlSurfaceError>,
    arith: crate::sql::udf_call::ExprArith,
) -> Result<StringAggOrderKey, SqlSurfaceError> {
    let explicit_nulls = k
        .nulls
        .unwrap_or_else(|| NullPlacement::pg_default(k.descending));
    // 裸の識別子は列（実カラムを疑似列 `id` より優先）として束縛する。jsonb 列だけは式経路
    // （ソートキーを行ごとに作る）へ流す。
    if let Expr::Ident(name) = &k.expr {
        if let Some(index) = schema.columns.iter().position(|c| &c.name == name) {
            let ty = schema
                .columns
                .get(index)
                .map(|c| c.ty.clone())
                .ok_or_else(|| SqlSurfaceError::Internal {
                    detail: "order key column index out of range".to_string(),
                })?;
            if !matches!(ty, ColumnType::Jsonb) {
                *node_budget = node_budget
                    .checked_sub(1)
                    .ok_or_else(|| SqlSurfaceError::payload_too_large("expression is too large"))?;
                let mut key = bind_order_column_at(schema, index, k.descending)?;
                key.nulls = explicit_nulls;
                return Ok(StringAggOrderKey {
                    source: StringAggKeySource::Column { index, ty },
                    key,
                });
            }
        } else if name == "id" && schema.has_pseudo_id() {
            *node_budget = node_budget
                .checked_sub(1)
                .ok_or_else(|| SqlSurfaceError::payload_too_large("expression is too large"))?;
            return Ok(StringAggOrderKey {
                source: StringAggKeySource::Id,
                key: BoundOrderKey {
                    target: BoundOrderTarget::Id,
                    kind: OrderKind::Id,
                    descending: k.descending,
                    nulls: explicit_nulls,
                    collation: crate::collation::Collation::DEFAULT,
                },
            });
        }
    }
    // 裸の `NULL` 定数は型未確定のため式の束縛が拒否する。全行 NULL の同値キーとして
    // 束縛し、値・区切り引数との一致の有無で受理可否が変わらないようにする。
    let (bound, ty) = if matches!(k.expr, Expr::Null) {
        *node_budget = node_budget
            .checked_sub(1)
            .ok_or_else(|| SqlSurfaceError::payload_too_large("expression is too large"))?;
        (
            crate::sql::udf_call::BoundExpr::Null,
            crate::sql::udf_call::ExprType::Scalar,
        )
    } else if arith == crate::sql::udf_call::ExprArith::Float {
        crate::sql::udf_call::bind_order_expr(&k.expr, schema, udfs, node_budget, arith)?
    } else {
        let (bound, ty, _) =
            crate::sql::udf_call::bind_aggregate_input_expr(&k.expr, schema, udfs, node_budget)?;
        (bound, ty)
    };
    let kind = kind_of(ty)?;
    let program = crate::sql::expr_program::ExprProgram::compile(&bound);
    Ok(StringAggOrderKey {
        source: StringAggKeySource::Expr {
            source: bound,
            program,
        },
        key: BoundOrderKey {
            // 式キーの取得元は `source`。この添字は参照されない。
            target: BoundOrderTarget::Expr(0),
            kind,
            descending: k.descending,
            nulls: explicit_nulls,
            collation: crate::collation::Collation::DEFAULT,
        },
    })
}
/// `COUNT(DISTINCT <expr>)`（SQL-25 (c)・TASK-209）の入力解決。関数は常に
/// `COUNT` のため `resolve_aggregate_input` と異なり `func` を引数に取らない。
/// `resolve_aggregate_input` との差分:
///
/// - `id` は（`COUNT(id)` が `AllVisible` へ縮退するのと異なり）実際の値が
///   異なり数の判定に必要なため常に [`AggregateInput::IdU64`] に束縛する。
/// - `VECTOR` 列は正準等価の定義を持たないため `22000`
///   （[`SqlSurfaceError::invalid_input`]）で拒否する（非 DISTINCT の
///   `COUNT(<VECTOR 列>)` は `VectorColumnPresence` へ縮退するが、DISTINCT は
///   実際の embedding 値同士の比較を要求するため対象外）。
/// - `ARRAY`／`JSON`／`JSONB` 列も同じ理由（正準等価未定義）で `22000`。
/// - それ以外の列型（`TEXT`／`INTEGER`／`BIGINT`／`REAL`／`DOUBLE PRECISION`／
///   `BOOLEAN`／`DATE`／`TIMESTAMP`／`NUMERIC`／`BYTEA`／`UUID`／`ENUM`）は
///   `resolve_aggregate_input` と同じ `AggregateInput::*Column` へ束縛する
///   （`sql::aggregate::Accumulator::observe_distinct` が `scanned` から実値を
///   直接読み、`Accumulator::observe` の「存在のみを数える」経路とは独立に
///   異なり値を判定する）。
/// - `<Scalar 式>`（組み込み関数・UDF・四則演算）は受理する（結果の `f64` を
///   [`crate::sql::distinct::canon_f64`] で正準化してキーにする）。
fn resolve_count_distinct_input(
    arg: &crate::sql::allowlist::AggregateArg,
    schema: &TableSchema,
    udfs: &crate::sql::udf_call::UdfRegistry,
    node_budget: &mut usize,
    arith: crate::sql::udf_call::ExprArith,
) -> Result<AggregateInput, SqlSurfaceError> {
    use crate::sql::allowlist::AggregateArg;
    use crate::sql::udf_call::ExprType;

    match arg {
        // 構文層（`Parser::parse_aggregate_item`）が `COUNT(DISTINCT *)` を
        // 既に `42601` で拒否しているため、ここへは到達しない想定だが、直接
        // 構築経路が生まれた場合に備えて fail-closed に扱う。
        AggregateArg::Star => Err(SqlSurfaceError::unsupported(
            "COUNT(DISTINCT *) is not supported",
        )),
        AggregateArg::Expr(Expr::Ident(name)) => {
            if let Some((index, column)) = schema
                .columns
                .iter()
                .enumerate()
                .find(|(_, c)| &c.name == name)
            {
                return match &column.ty {
                    ColumnType::Text | ColumnType::Varchar(_) => {
                        Ok(AggregateInput::TextColumn(index))
                    }
                    // 同じ列の保存形はすべて n 文字へ詰め済みのため、バイト等価が bpchar 等価と
                    // 一致する（TABLE-31・Issue #1566）。
                    ColumnType::Bpchar(_) => Ok(AggregateInput::TextColumn(index)),
                    ColumnType::Vector(_) => Err(SqlSurfaceError::invalid_input(format!(
                        "column {name:?} is VECTOR and cannot be used with COUNT(DISTINCT ...)"
                    ))),
                    ColumnType::Oid | ColumnType::Reg(_) => {
                        Err(SqlSurfaceError::invalid_input(format!(
                            "column {name:?} is OID and cannot be used with COUNT(DISTINCT ...)"
                        )))
                    }
                    ColumnType::Bit(_) => Err(SqlSurfaceError::invalid_input(format!(
                        "column {name:?} is BIT and cannot be used with COUNT(DISTINCT ...)"
                    ))),
                    ColumnType::HalfVec(_) => Err(SqlSurfaceError::invalid_input(format!(
                        "column {name:?} is HALFVEC and cannot be used with COUNT(DISTINCT ...)"
                    ))),
                    ColumnType::Int8Vec(_) => Err(SqlSurfaceError::invalid_input(format!(
                        "column {name:?} is INT8VEC and cannot be used with COUNT(DISTINCT ...)"
                    ))),
                    ColumnType::SparseVec(_) => Err(SqlSurfaceError::invalid_input(format!(
                        "column {name:?} is SPARSEVEC and cannot be used with COUNT(DISTINCT ...)"
                    ))),
                    ColumnType::SmallInt => Ok(AggregateInput::SmallIntColumn(index)),
                    ColumnType::Integer => Ok(AggregateInput::IntegerColumn(index)),
                    ColumnType::BigInt => Ok(AggregateInput::BigIntColumn(index)),
                    ColumnType::Real => Ok(AggregateInput::RealColumn(index)),
                    ColumnType::Double => Ok(AggregateInput::DoubleColumn(index)),
                    ColumnType::Boolean => Ok(AggregateInput::BooleanColumn(index)),
                    ColumnType::Date => Ok(AggregateInput::DateColumn(index)),
                    ColumnType::Timestamp => Ok(AggregateInput::TimestampColumn(index)),
                    ColumnType::Time => Ok(AggregateInput::TimeColumn(index)),
                    ColumnType::TimestampTz => Ok(AggregateInput::TimestampTzColumn(index)),
                    // `INTERVAL` 列の COUNT(DISTINCT) は正規化キーで重複を除く（Issue #1580）。
                    ColumnType::Interval => Ok(AggregateInput::IntervalColumn(index)),
                    ColumnType::Array(_) => Err(SqlSurfaceError::invalid_input(format!(
                        "column {name:?} is ARRAY and cannot be used with COUNT(DISTINCT ...)"
                    ))),
                    ColumnType::Bytea => Ok(AggregateInput::ByteaColumn(index)),
                    ColumnType::Json | ColumnType::Jsonb => {
                        Err(SqlSurfaceError::invalid_input(format!(
                            "column {name:?} is JSON and cannot be used with COUNT(DISTINCT ...)"
                        )))
                    }
                    ColumnType::Enum(_) => Ok(AggregateInput::EnumColumn(index)),
                    ColumnType::Numeric { precision, scale } => Ok(AggregateInput::NumericColumn {
                        index,
                        precision: *precision,
                        scale: *scale,
                    }),
                    ColumnType::Uuid => Ok(AggregateInput::UuidColumn(index)),
                };
            }
            if name == "id" && schema.has_pseudo_id() {
                return Ok(AggregateInput::IdU64);
            }
            Err(SqlSurfaceError::undefined_column(name))
        }
        AggregateArg::Expr(expr) => {
            let (bound, ty, kind) =
                bind_aggregate_arg_expr(expr, schema, udfs, node_budget, arith)?;
            match ty {
                ExprType::Scalar => Ok(scalar_expr_input(bound, kind)),
                // Issue #919・SQL-26: `resolve_aggregate_input` と同じ契約
                // （文字列スカラー関数の式は `COUNT(DISTINCT ...)` の引数として
                // 受理しない。TEXT 列そのものの直接参照は上の
                // `AggregateArg::Expr(Expr::Ident(name))` 分岐が
                // `AggregateInput::TextColumn` として別途受理する）。
                // 対象ビヘイビア: SQL-26（Issue #920）。`DATE`／`TIMESTAMP` を
                // 直接返す式（集計せず素通しする形）も、上記 TEXT と同じ理由で
                // 集計引数としては対象外とする。
                // SQL-57・Issue #1809: Text／Bool／日時式の `COUNT(DISTINCT ...)` を受理する。
                ExprType::Text
                | ExprType::Bool
                | ExprType::Date
                | ExprType::Timestamp
                | ExprType::Time
                | ExprType::TimestampTz => {
                    let program = crate::sql::expr_program::ExprProgram::compile(&bound);
                    Ok(AggregateInput::TypedExpr {
                        source: bound,
                        program,
                        ty,
                    })
                }
                ExprType::Vector | ExprType::Json | ExprType::JsonText => Err(
                    SqlSurfaceError::invalid_input("aggregate argument must evaluate to a scalar"),
                ),
                // INTERVAL 式の集計は未対応（Issue #1581 の対象外。列の集計・比較は #1580）。
                ExprType::Interval => Err(SqlSurfaceError::FeatureNotSupported {
                    detail: "aggregates over INTERVAL expressions are not supported yet"
                        .to_string(),
                }),
                // numeric 式（CAST の結果）の集計は未対応（Issue #1591）。fail-closed で拒否する。
                ExprType::Numeric
                | ExprType::Uuid
                | ExprType::Bytea
                | ExprType::Array
                | ExprType::Bit
                | ExprType::Oid
                | ExprType::Reg(_) => Err(SqlSurfaceError::FeatureNotSupported {
                    detail: "aggregates over CAST result expressions are not supported yet"
                        .to_string(),
                }),
            }
        }
    }
}

/// [`crate::sql::allowlist::ValidatedAggregate`] を `schema`・UDF レジストリ `udfs`
/// と照合して [`BoundAggregate`] へ束縛する（TASK-166・SQL-13 の公開 API。
/// TASK-167・SQL-14 で `GROUP BY`/`HAVING`/`ORDER BY`/`LIMIT` の束縛を追加。
/// TASK-186・NOSQL-4・NOSQL-5 で engine クレート外へ公開 API として昇格）。
/// `WHERE` 句の意味論は [`bind_where_predicates`] を検索 SELECT
/// （[`bind_in_session`]）と共有する。式ノード予算（[`crate::sql::udf_call::MAX_EXPR_NODES`]）
/// は集計項目＋`WHERE` の全式項目で 1 文につき共有する（`bind_in_session` と同じ
/// 歯止め）。`stmt`（[`crate::sql::allowlist::ValidatedAggregate`]）に `pub`
/// constructor が無いため、クレート外からの到達は現状
/// [`crate::sql::allowlist::validate_sql`]（SQL テキスト経由）のみ。
///
/// 公開 API は常に全値検証を行う（ENUM ラベルの語彙照合を含む。検証省略フラグは
/// 公開シグネチャへ露出しない）。
/// Prepared Describe 専用の縮退経路は crate 内限定の
/// [`bind_aggregate_with_dummy_flags`] が担う。
pub fn bind_aggregate(
    stmt: &crate::sql::allowlist::ValidatedAggregate,
    schema: &TableSchema,
    udfs: &crate::sql::udf_call::UdfRegistry,
) -> Result<BoundAggregate, SqlSurfaceError> {
    bind_aggregate_with_dummy_flags(stmt, schema, udfs, &[])
}

/// [`bind_aggregate`] の本体（crate 内限定。Issue #935・WIRE-12・TASK-217）。
/// `dummy_equality_flags` は [`bind_where_predicates`] へそのまま渡す（同関数の
/// ドキュメント参照）。空スライスは全値検証で [`bind_aggregate`] と同一。
/// 非空のフラグを渡すのは `core.rs::EngineCore::describe_prepared_in_session`
/// 経由の Prepared Describe（Bind 前・ダミー値束縛済み）だけであり、フラグは
/// `core.rs::PreparedSql` が Parse 時点の元トークン列から計算した値に限る
/// （クレート外から任意のフラグを渡して ENUM ラベル検証を省略させる経路を
/// 作らないため `pub(crate)` に留める）。
pub(crate) fn bind_aggregate_with_dummy_flags(
    stmt: &crate::sql::allowlist::ValidatedAggregate,
    schema: &TableSchema,
    udfs: &crate::sql::udf_call::UdfRegistry,
    dummy_equality_flags: &[bool],
) -> Result<BoundAggregate, SqlSurfaceError> {
    use crate::sql::allowlist::AggregateSelectItem;

    let mut node_budget = crate::sql::udf_call::MAX_EXPR_NODES;

    // GROUP BY 列名一覧（`SELECT` リストの `GroupKey` 項目の照合・`ORDER BY`/
    // `LIMIT` 束縛より前に確定させる。`GROUP BY` なしなら空スライス）。
    let group_by_columns: &[String] = stmt.group_by().map(|g| g.columns.as_slice()).unwrap_or(&[]);
    // Issue #1818・SQL-58: 式キーの構造一致用に正規化した `GROUP BY` 式キー（SELECT／HAVING／ORDER BY の
    // 式の部分木と比べ、一致したものを予約内部名へ置き換える）。
    let key_exprs_norm: Vec<Expr> = stmt
        .group_by()
        .map(|g| g.key_exprs.iter().map(normalize_group_match_expr).collect())
        .unwrap_or_default();

    let mut items = Vec::new();
    // `items` と同じ添字で、各項目の元になった集計呼び出し（Issue #1814・SQL-58。`HAVING` 内の
    // 集計呼び出しを SELECT リストの同じ集計へ重複排除するための照合キー）。
    let mut item_asts: Vec<&crate::sql::allowlist::AggregateItem> = Vec::new();
    // `items` と同じ添字で、式から読むために倍精度へ変えた項目か（Issue #4647）。同じ呼び出しでも、
    // そのまま返す項目とは累積器を共有しない。
    let mut item_widened: Vec<bool> = Vec::new();
    let mut projection = Vec::with_capacity(stmt.items().len());
    // `GROUP BY` 列に SELECT リストで `AS` エイリアスが付いた場合の実効名一覧
    // （`ORDER BY`/`HAVING` がこれらを参照できるよう `bind_group_by_clause` へ渡す。
    // `SELECT lang AS a, lang AS b, ...` のように同一 `GROUP BY` 列を複数回別名で射影できるため、
    // 全エイリアスを保持する。どのキー番号〔`group_by_columns` の添字〕に付いたかを持つ
    // `Vec<(usize, String)>`。SQL-25 (d)）。
    let mut group_key_aliases: Vec<(usize, String)> = Vec::new();
    // 集計式項目（Issue #1541）。`GROUP BY` キー確定後に束縛するため位置と材料を保持する。
    struct PendingProjectionExpr {
        position: usize,
        /// 式キーの構造一致を適用済みの式（一致した部分木は予約内部名の識別子）。
        expr: Expr,
        hidden_items: Vec<usize>,
        name: String,
    }
    let mut pending_exprs: Vec<PendingProjectionExpr> = Vec::new();
    // `ELSE` から名前を得た別名なしの `CASE` 項目（出力位置と名前。Issue #4608）。`ORDER BY` の裸の名前
    // だけが参照する（`HAVING`／`GROUP BY` は入力列を指すため別名にはしない）。
    let mut case_outputs: Vec<(usize, String)> = Vec::new();
    for item in stmt.items() {
        match item {
            AggregateSelectItem::Aggregate(item) => {
                // SQL-25 (c)・TASK-209: `DISTINCT` 修飾の有無で入力解決を分ける
                // （`resolve_count_distinct_input` は `id`/`VECTOR`/`ARRAY`/
                // `JSON` の扱いが非 DISTINCT の `resolve_aggregate_input` と
                // 異なる。`item.distinct` は構文層で `COUNT` 限定に絞り込み済み）。
                let input = resolve_aggregate_item_input(
                    item,
                    schema,
                    udfs,
                    &mut node_budget,
                    group_by_columns,
                    &key_exprs_norm,
                    stmt.aggregate_arith,
                )?;
                let name = item
                    .alias
                    .clone()
                    .unwrap_or_else(|| item.func.default_alias().to_string());
                let filter = bind_aggregate_filter(&item.filter, schema, udfs, &mut node_budget)?;
                let item_index = items.len();
                items.push(BoundAggregateItem {
                    func: item.func,
                    input,
                    name: name.clone(),
                    distinct: item.distinct,
                    filter,
                });
                item_asts.push(item);
                item_widened.push(false);
                projection.push(ProjectionColumn::Aggregate { item_index, name });
            }
            // `allowlist::parse_aggregate_shape` が `GROUP BY` 句自体の有無・
            // 列名一致（いずれかの `GROUP BY` 列と同名）を構造検証済みのため、
            // ここへ到達する `GroupKey` 項目は必ず `group_by_columns` のいずれか
            // 1 つと同名（構造上の前提）。`key_index` はその位置。
            AggregateSelectItem::GroupKey { column, alias } => {
                let key_index = match group_by_columns.iter().position(|c| c == column) {
                    Some(index) => index,
                    // Issue #1819・#1818・SQL-58: トップレベルの集計 `SELECT` は構文段が列名一致を
                    // 検査しないため、`GROUP BY` に無い列（`GROUP BY` なし・式キーのみの場合を含む）の
                    // 参照は集計の外の参照として束縛段が分類する（`42803`。列が無ければ `42703`）。
                    None => return Err(ungrouped_column_error(schema, column)),
                };
                let name = alias.clone().unwrap_or_else(|| column.clone());
                if let Some(alias) = alias.clone() {
                    group_key_aliases.push((key_index, alias));
                }
                projection.push(ProjectionColumn::GroupKey { key_index, name });
            }
            // Issue #1541: 集計式項目。式中の集計呼び出しは、可視項目と同じ入力解決を通した
            // 内部集計項目として `items` へ積む（WHERE／RLS を適用する走査・アキュムレータを
            // 共有し、別経路を作らない）。式本体は `GROUP BY` キーの解決後（下）に束縛する。
            AggregateSelectItem::Expr {
                expr: original_expr,
                aggregates,
                alias,
            } => {
                let expr = original_expr;
                // Issue #1818・SQL-58: 式キーと構造一致する部分木を予約内部名へ置き換えたうえで、
                // 集計の外に残った裸識別子は `GROUP BY` 列（式キーの内部名を含む）でなければならない
                // （`GROUP BY` なしの `HAVING`〔Issue #1819〕を含め、違反は `42803`／`42703`）。
                let expr = &substitute_group_key_exprs(expr, &key_exprs_norm);
                for c in crate::sql::allowlist::expr_bare_idents(expr) {
                    if !group_by_columns.contains(&c) {
                        return Err(ungrouped_column_error(schema, &c));
                    }
                }
                // 集計呼び出しを持たない式項目が式キーそのものなら、通常のグループキー投影にする
                // （列名は元の式の既定名。内部名は列名へ漏らさない）。
                if aggregates.is_empty() {
                    if let Expr::Ident(placeholder) = expr {
                        if let Some(key_index) =
                            group_by_columns.iter().position(|c| c == placeholder)
                        {
                            let name = alias
                                .clone()
                                .unwrap_or_else(|| default_expr_alias(original_expr));
                            if alias.is_none()
                                && legacy_case_name(original_expr).is_some_and(|l| l != name)
                            {
                                case_outputs.push((projection.len(), name.clone()));
                            }
                            if let Some(alias) = alias.clone() {
                                group_key_aliases.push((key_index, alias));
                            }
                            projection.push(ProjectionColumn::GroupKey { key_index, name });
                            continue;
                        }
                    }
                }
                let integer_form = is_integer_form(expr);
                let mut hidden = Vec::with_capacity(aggregates.len());
                for agg in aggregates {
                    // Issue #1811・SQL-42 ポインタ: 既存の項目（可視項目・先に積んだ隠し項目）と
                    // 同じ呼び出しはアキュムレータを共有する（`HAVING` の Issue #1814 と同方式。
                    // `same_aggregate_call` は FILTER まで比較するため別条件の値は混ざらない）。
                    let as_double = !(integer_form && has_integer_result(agg.func));
                    if let Some(existing) =
                        shared_aggregate_item(&items, &item_asts, &item_widened, agg, as_double)
                    {
                        hidden.push(existing);
                        continue;
                    }
                    let mut input = resolve_aggregate_item_input(
                        agg,
                        schema,
                        udfs,
                        &mut node_budget,
                        group_by_columns,
                        &key_exprs_norm,
                        stmt.aggregate_arith,
                    )?;
                    let widened = as_double && widen_to_double(agg.func, &mut input);
                    let filter =
                        bind_aggregate_filter(&agg.filter, schema, udfs, &mut node_budget)?;
                    let item_index = items.len();
                    items.push(BoundAggregateItem {
                        func: agg.func,
                        input,
                        name: hidden_aggregate_name(item_index),
                        distinct: agg.distinct,
                        filter,
                    });
                    item_asts.push(agg);
                    item_widened.push(widened);
                    hidden.push(item_index);
                }
                let name = alias.clone().unwrap_or_else(|| {
                    super::allowlist::aggregate_expr_default_name(original_expr, aggregates)
                });
                if alias.is_none() && legacy_case_name(original_expr).is_some_and(|l| l != name) {
                    case_outputs.push((projection.len(), name.clone()));
                }
                pending_exprs.push(PendingProjectionExpr {
                    position: projection.len(),
                    expr: expr.clone(),
                    hidden_items: hidden,
                    name,
                });
                // 式の束縛後に差し替える一時項目（差し替え漏れは下で `Internal`）。
                projection.push(ProjectionColumn::Aggregate {
                    item_index: usize::MAX,
                    name: String::new(),
                });
            }
        }
    }

    let (metadata_filters, expr_filters, rls_predicate_present, or_filters) =
        bind_where_predicates(
            stmt.where_predicates(),
            schema,
            udfs,
            &mut node_budget,
            dummy_equality_flags,
        )?;

    // SQL-56 (2): 序数キーが集計式の項目を指す場合に式を行ビューへ束縛し直すための材料
    // （`(SELECT リスト上の位置, 式, 内部集計項目の添字)`）。
    let projection_expr_refs: Vec<(usize, &Expr, &[usize])> = pending_exprs
        .iter()
        .map(|p| (p.position, &p.expr, p.hidden_items.as_slice()))
        .collect();
    // Issue #1814・SQL-58: `HAVING` 内の集計呼び出しを隠し集計項目として `items` へ積む。
    // SELECT リストに同じ集計があれば項目を共有し、無ければ可視項目と同じ入力解決・同じ
    // WHERE／RLS 適用の走査・アキュムレータに乗せる（別経路を作らない）。隠し項目は
    // `projection` に積まないため RowDescription には現れない。隠し項目込みの総数は
    // `MAX_AGGREGATE_ITEMS` 以下（超過は `54000`）。
    let mut having_hidden: Vec<usize> = Vec::new();
    // 式引数の集計のうち、式が倍精度で読む項目（元の項目の添字 → 倍精度の項目の添字。Issue #4647）。
    let mut double_items: std::collections::BTreeMap<usize, usize> =
        std::collections::BTreeMap::new();
    if let Some(clause) = stmt.group_by() {
        let exprs = GroupClauseExprs::new(clause);
        for (j, agg) in clause.having_aggregates.iter().enumerate() {
            let as_double = !exprs.reads_typed(j, agg.func);
            if let Some(existing) =
                shared_aggregate_item(&items, &item_asts, &item_widened, agg, as_double)
            {
                having_hidden.push(existing);
                continue;
            }
            let mut input = resolve_aggregate_item_input(
                agg,
                schema,
                udfs,
                &mut node_budget,
                group_by_columns,
                &key_exprs_norm,
                stmt.aggregate_arith,
            )?;
            let widened = as_double && widen_to_double(agg.func, &mut input);
            let filter = bind_aggregate_filter(&agg.filter, schema, udfs, &mut node_budget)?;
            let item_index = items.len();
            items.push(BoundAggregateItem {
                func: agg.func,
                input,
                name: hidden_aggregate_name(item_index),
                distinct: agg.distinct,
                filter,
            });
            item_asts.push(agg);
            item_widened.push(widened);
            having_hidden.push(item_index);
        }
        crate::sql::allowlist::check_aggregate_item_count(items.len())?;
        // そのまま返す（または並べ替える）項目を、式も倍精度で読む場合の項目を足す。利用者が書いた
        // 項目ではないため、上の項目数の上限には数えない（元の項目 1 つにつき高々 1 つ）。
        for idx in exprs.items_read_as_double(&items, &having_hidden) {
            if double_items.contains_key(&idx) {
                continue;
            }
            let Some(mut item) = items.get(idx).cloned() else {
                continue;
            };
            if widen_to_double(item.func, &mut item.input) {
                let item_index = items.len();
                item.name = hidden_aggregate_name(item_index);
                items.push(item);
                double_items.insert(idx, item_index);
            }
        }
    }
    // `ORDER BY <名前>` が指す出力位置（1 始まり）。同じ名前で別の対象の出力があれば `None`（曖昧）。
    let case_order_names: Vec<(&str, Option<usize>)> = case_outputs
        .iter()
        .map(|(position, name)| {
            let ambiguous = projection.iter().enumerate().any(|(i, column)| {
                let other = match column {
                    ProjectionColumn::GroupKey { name, .. }
                    | ProjectionColumn::Aggregate { name, .. }
                    | ProjectionColumn::Expr { name, .. } => pending_exprs
                        .iter()
                        .find(|p| p.position == i)
                        .map_or(name.as_str(), |p| p.name.as_str()),
                };
                other == name && stmt.items().get(i) != stmt.items().get(*position)
            });
            let ordinal = (!ambiguous).then(|| position.saturating_add(1));
            (name.as_str(), ordinal)
        })
        .collect();
    let bound_clause = match stmt.group_by() {
        None => None,
        Some(clause) => Some(bind_group_by_clause(
            clause,
            schema,
            &items,
            &having_hidden,
            &double_items,
            &group_key_aliases,
            &projection,
            &projection_expr_refs,
            &case_order_names,
            udfs,
            &mut node_budget,
        )?),
    };
    // Issue #1819・SQL-58 (4): キー 0 個の句（`GROUP BY` なしの `HAVING`）は `group_by` に入れず
    // `ungrouped_having` へ分ける（単一行集計のまま、終端処理が `HAVING` を当てる）。
    let (group_by, ungrouped_having) = match (stmt.group_by(), bound_clause) {
        // Issue #1822・SQL-59: `GROUP BY ()`・`GROUPING SETS ((), ())` はキー 0 個でも
        // グループ化あり（セット列を持つ）として実行器へ回す。
        (Some(clause), Some(bound))
            if clause.columns.is_empty() && clause.grouping_sets.is_none() =>
        {
            (None, Some(bound))
        }
        (_, bound) => (bound, None),
    };

    // Issue #1541: 集計式項目を投影モードで束縛する（`GROUP BY` キー列は束縛済みの
    // `group_by.keys`。`GROUP BY` なしは空）。
    if !pending_exprs.is_empty() {
        let keys: &[BoundOrderKey] = group_by.as_ref().map(|g| g.keys.as_slice()).unwrap_or(&[]);
        let bound_key_exprs: &[BoundGroupKeyExpr] = group_by
            .as_ref()
            .map(|g| g.key_exprs.as_slice())
            .unwrap_or(&[]);
        for pending in pending_exprs {
            let (program, result_ty, mask) = bind_aggregate_projection_expr(
                &pending.expr,
                &pending.hidden_items,
                group_by_columns,
                keys,
                bound_key_exprs,
                schema,
                &items,
                udfs,
                &mut node_budget,
            )?;
            let slot = projection.get_mut(pending.position).ok_or_else(|| {
                crate::sql::aggregate::accumulator_bug("projection expression slot out of bounds")
            })?;
            *slot = ProjectionColumn::Expr {
                program,
                name: pending.name,
                result_ty,
                mask,
            };
        }
    }

    // Issue #353: `BoundStatement` と同じく `expr_filters` を束縛時に 1 回だけ
    // ステップ列コンパイルする。
    let expr_filter_programs = expr_filters
        .iter()
        .map(crate::sql::expr_program::ExprProgram::compile)
        .collect();

    Ok(BoundAggregate {
        table: stmt.table_name().to_string(),
        items,
        metadata_filters,
        expr_filters,
        expr_filter_programs,
        or_filters,
        rls_predicate_present,
        projection,
        group_by,
        ungrouped_having,
    })
}

/// 式の子式を `f` で写した複製を返す（葉・内部名はそのまま複製）。[`rewrite_group_row_idents`] と
/// 同じ網羅的な `match` で、`Expr` に variant が増えたときにコンパイルエラーで気付けるようにする。
/// グループキー式の構造一致（[`normalize_group_match_expr`]・[`substitute_group_key_exprs`]）が使う。
pub(crate) fn map_expr_children(expr: &Expr, f: &mut dyn FnMut(&Expr) -> Expr) -> Expr {
    use std::convert::Infallible;
    match expr {
        Expr::Ident(_)
        | Expr::Number(_)
        | Expr::String(_)
        | Expr::Null
        | Expr::DateLiteral(_)
        | Expr::TimestampLiteral(_)
        | Expr::IntervalLiteral(_)
        | Expr::TimeLiteral(_)
        | Expr::TimestampTzLiteral { .. }
        | Expr::ValueFunction { .. } => expr.clone(),
        Expr::Call { name, args } => Expr::Call {
            name: name.clone(),
            args: args.iter().map(&mut *f).collect(),
        },
        Expr::Binary { op, lhs, rhs } => Expr::Binary {
            op: *op,
            lhs: Box::new(f(lhs)),
            rhs: Box::new(f(rhs)),
        },
        Expr::Case {
            operand,
            whens,
            else_result,
        } => Expr::Case {
            operand: operand.as_ref().map(|o| Box::new(f(o))),
            whens: whens.iter().map(|(c, r)| (f(c), f(r))).collect(),
            else_result: else_result.as_ref().map(|e| Box::new(f(e))),
        },
        Expr::JsonAccess { op, lhs, rhs } => Expr::JsonAccess {
            op: *op,
            lhs: Box::new(f(lhs)),
            rhs: Box::new(f(rhs)),
        },
        Expr::VectorDistance { kind, lhs, rhs } => Expr::VectorDistance {
            kind: *kind,
            lhs: Box::new(f(lhs)),
            rhs: Box::new(f(rhs)),
        },
        Expr::ArrayConstructor(_) | Expr::Subscript { .. } | Expr::Quantified { .. } => {
            match expr.try_map_array_children(&mut |e| Ok::<Expr, Infallible>(f(e))) {
                Some(Ok(mapped)) => mapped,
                _ => expr.clone(),
            }
        }
        Expr::Coalesce(args) => Expr::Coalesce(args.iter().map(&mut *f).collect()),
        Expr::NullIf(a, b) => Expr::NullIf(Box::new(f(a)), Box::new(f(b))),
        Expr::IsDistinctFrom { negated, lhs, rhs } => Expr::IsDistinctFrom {
            negated: *negated,
            lhs: Box::new(f(lhs)),
            rhs: Box::new(f(rhs)),
        },
        Expr::RegexMatch {
            negated,
            case_insensitive,
            lhs,
            pattern,
            raw_pattern_len,
        } => Expr::RegexMatch {
            negated: *negated,
            case_insensitive: *case_insensitive,
            lhs: Box::new(f(lhs)),
            pattern: Box::new(f(pattern)),
            raw_pattern_len: *raw_pattern_len,
        },
        Expr::Collate {
            expr: inner,
            collation,
        } => Expr::Collate {
            expr: Box::new(f(inner)),
            collation: *collation,
        },
        Expr::SqlJsonQuery(q) => match q.try_map_children(&mut |e| Ok::<Expr, Infallible>(f(e))) {
            Ok(mapped) => Expr::SqlJsonQuery(Box::new(mapped)),
            Err(_) => expr.clone(),
        },
        Expr::Cast { expr: inner, ty } => Expr::Cast {
            expr: Box::new(f(inner)),
            ty: ty.clone(),
        },
    }
}

/// グループキー式の構造一致（Issue #1818・SQL-58）で比較する前の正規化。関数名を ASCII 小文字へ
/// 揃える（括弧は構文木に残らないため対象外）。識別子・リテラルの表記は列解決・型の区別を保つため
/// そのまま比べる（`2` と `2.0` は別の式）。
pub(crate) fn normalize_group_match_expr(expr: &Expr) -> Expr {
    let mapped = map_expr_children(expr, &mut |e| normalize_group_match_expr(e));
    match mapped {
        Expr::Call { name, args } => Expr::Call {
            name: name.to_ascii_lowercase(),
            args,
        },
        other => other,
    }
}

/// `SELECT`／`HAVING`／`ORDER BY` の式 `expr` の部分木のうち、`GROUP BY` の式キーと構造一致する
/// もの（`normalized_keys` は [`normalize_group_match_expr`] 済みの `key_exprs`）を、キーの予約内部名
/// （[`crate::sql::allowlist::group_key_expr_placeholder`]）の識別子へ置き換えた式を返す。上から順に
/// 試すので最大の部分木が優先される。集計呼び出しは構文段で内部名の識別子へ脱糖済みのため、
/// 集計の引数の中は照合対象にならない（集計の中では非グループ列を参照できる）。置換後に残った裸識別子が
/// `GROUP BY` 列でなければ、呼び出し元が `42803` で拒否する。呼び出し元: `bind_aggregate_with_dummy_flags`
/// （SELECT 項目）・`bind_group_by_clause`（HAVING／ORDER BY）。再帰の深さは構文段の式節点予算が抑える。
pub(crate) fn substitute_group_key_exprs(expr: &Expr, normalized_keys: &[Expr]) -> Expr {
    if normalized_keys.is_empty() {
        return expr.clone();
    }
    if !matches!(expr, Expr::Ident(_)) {
        let normalized = normalize_group_match_expr(expr);
        if let Some(j) = normalized_keys.iter().position(|k| *k == normalized) {
            return Expr::Ident(crate::sql::allowlist::group_key_expr_placeholder(j));
        }
    }
    map_expr_children(expr, &mut |e| {
        substitute_group_key_exprs(e, normalized_keys)
    })
}

/// `GROUP BY` なしの `HAVING`（Issue #1819・SQL-58 (4)）で、集計の外に書かれた列参照 `name` の
/// エラーを分類する。名前解決を先に行う PostgreSQL の順序に合わせ、`schema` に列（疑似列 `id`
/// を含む）があれば `42803`（grouping_error）、無ければ `42703`。文言は固定で、列名・値を
/// 載せない（`42703` は呼び出し元の列名を既存の切り詰め規約で載せる）。
fn ungrouped_column_error(schema: &TableSchema, name: &str) -> SqlSurfaceError {
    if name == "id" || schema.columns.iter().any(|c| c.name == name) {
        SqlSurfaceError::GroupingError {
            detail: "column must appear in the GROUP BY clause or be used in an aggregate function",
        }
    } else {
        SqlSurfaceError::undefined_column(name)
    }
}

/// 集計式項目 1 つ（[`ProjectionColumn::Expr`]）を束縛する（Issue #1541・SQL-42 (5)）。
/// 式中の識別子は構文段が「集計呼び出しの内部名」か「`GROUP BY` 列名」に限定済みで、
/// それぞれ行ビューの合成列（`__ga<j>`／`__gk<i>`）へ置換してから投影モード
/// （[`crate::sql::udf_call::bind_projection_expr`]）で束縛する。HAVING／ORDER BY 用の
/// [`resolve_group_reference`] は集計項目の実効名も解決してしまう（`SELECT sum(n) AS s, s+1`
/// が通ってしまう）ため使わない。どちらにも当たらない識別子は構文段の不変条件違反として
/// `Internal`（fail-closed）。行ビューの列型は結果型に精密な型を使い
/// （`MIN/MAX(int4)` → `Integer` 等）、PostgreSQL と同じ整数・単精度・倍精度の結果型を得る。
#[allow(clippy::too_many_arguments)]
fn bind_aggregate_projection_expr(
    expr: &Expr,
    hidden_items: &[usize],
    group_by_columns: &[String],
    keys: &[BoundOrderKey],
    key_exprs: &[BoundGroupKeyExpr],
    schema: &TableSchema,
    items: &[BoundAggregateItem],
    udfs: &crate::sql::udf_call::UdfRegistry,
    node_budget: &mut usize,
) -> Result<
    (
        crate::sql::expr_program::ExprProgram,
        Option<ColumnType>,
        Vec<bool>,
    ),
    SqlSurfaceError,
> {
    let resolve = |name: &str| -> Result<OrderTarget, SqlSurfaceError> {
        if let Some(j) = crate::sql::allowlist::aggregate_placeholder_index(name) {
            let idx = *hidden_items.get(j).ok_or_else(|| {
                crate::sql::aggregate::accumulator_bug("aggregate placeholder out of range")
            })?;
            // Issue #1811: `array_agg` の結果は式の被演算子にできない（`HAVING`／`ORDER BY` と同じく
            // 配列結果の行ビュー列を持たないため、成功させず fail-closed で拒否する）。
            if items.get(idx).is_some_and(is_unorderable_aggregate) {
                return Err(SqlSurfaceError::FeatureNotSupported {
                    detail: "array or vector aggregate result cannot be used inside an expression"
                        .to_string(),
                });
            }
            return Ok(OrderTarget::Aggregate(idx));
        }
        group_by_columns
            .iter()
            .position(|c| c == name)
            .map(OrderTarget::GroupKey)
            .ok_or_else(|| {
                crate::sql::aggregate::accumulator_bug(
                    "aggregate expression column does not match a GROUP BY column",
                )
            })
    };
    let rewritten = rewrite_group_row_idents(expr, &resolve)?;
    let view_schema = group_row_schema(schema, keys, key_exprs, items, true);
    let (bound, _ty, result_ty) = crate::sql::udf_call::bind_aggregate_projection_expr_top(
        &rewritten,
        &view_schema,
        udfs,
        node_budget,
    )?;
    let mut mask = vec![false; keys.len().saturating_add(items.len())];
    crate::sql::udf_call::mark_referenced_scalar_columns(&bound, &mut mask);
    Ok((
        crate::sql::expr_program::ExprProgram::compile(&bound),
        result_ty,
        mask,
    ))
}

/// 束縛済みの広域取得（ソートなしのフィルタ取得）`SELECT` 文（Issue #454）。
/// [`crate::sql::scan::execute_scan`] が直接実行する入力形。`BoundStatement` と
/// 異なりランキング段固有のフィールド（`ranking`・`mode`・`evaluation_order`）を
/// 持たない（[`crate::sql::allowlist::ValidatedScan`] のドキュメント参照）。
///
/// フィールドは `pub(crate)` のまま公開しない（`BoundStatement` と同じ作法）。クレート外からはアクセサーメソッド
/// 経由で読み取り、[`Self::new`] 経由で構築する（TASK-186・NOSQL-3。SQL テキストを
/// 経由しない直接束縛の入口）。
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct BoundScan {
    pub(crate) table: String,
    pub(crate) projection: Vec<ProjectedColumn>,
    pub(crate) metadata_filters: Vec<MetadataFilter>,
    pub(crate) expr_filters: Vec<crate::sql::udf_call::BoundExpr>,
    /// `expr_filters` をステップ列コンパイルした実行形（Issue #353。
    /// `BoundStatement::expr_filter_programs` と同じ 1 対 1 対応の契約）。
    /// `sql::expr_program` が `pub(crate) mod` のためクレート外に型を出せず、
    /// アクセサーは設けない（`BoundStatement::expr_filter_programs` と同じ判断）。
    pub(crate) expr_filter_programs: Vec<crate::sql::expr_program::ExprProgram>,
    /// `WHERE` の `OR` 群（TASK-208・SQL-24、Issue #912）。[`Self::new`]
    /// （NoSQL 表層の直接構築経路）は常に空にする。
    pub(crate) or_filters: Vec<crate::sql::where_tree::BoundOrGroup>,
    /// `LIMIT` の検証済み値（`1..=core::MAX_SEARCH_K`。[`validate_search_limit`]）。
    pub(crate) limit: usize,
    /// 暗黙の結果行数上限（Issue #1796・SQL-34）。`LIMIT` 省略・`LIMIT ALL` の文で
    /// `Some(cap)`（`cap = ResultLimits::max_result_rows()`）。このとき [`Self::limit`] は
    /// `cap + 1` で、実行段（`sql::scan::execute_scan_with_budget`）が結果の
    /// `rows.len() > cap` を `54000` で拒否する（黙って切り詰めない）。明示 `LIMIT`・
    /// [`Self::new`]（NoSQL 表層の直接構築）は `None`。
    pub(crate) result_cap: Option<usize>,
    /// スカラー列 `ORDER BY`（Issue #915・SQL-25・TASK-209）。SQL テキスト経由の
    /// [`bind_scan`]・[`bind_scan_with_dummy_flags`]、または NoSQL 表層の直接構築
    /// 経路（TASK-186・NOSQL-3）から [`Self::with_order_by`] を呼んだ場合に非空
    /// 値が設定される。[`Self::new`] 自体は既存契約どおり常に空を設定する
    /// （NoSQL `sort` 対応は NOSQL-15・Issue #946 で `with_order_by` builder 経由
    /// にした——`Self::new` のシグネチャは変えない非破壊の判断）。クレート外へは
    /// 公開しない（型 [`crate::sql::parser::BoundOrderKey`] 自体が `pub(crate)`）。
    pub(crate) order_by: Vec<BoundOrderKey>,
    /// `OFFSET` の検証済み値（`0..=core::MAX_SEARCH_K`。[`validate_search_offset`]。
    /// Issue #916・SQL-25 (b)・TASK-209）。既定は 0（no-op）で、[`Self::new`] 経由の
    /// 直接構築（TASK-186・NOSQL-3）や既存呼び出し元との後方互換を保つ。
    pub(crate) offset: usize,
    /// ウィンドウ項目（SQL-30・TASK-214、Issue #930）。空なら通常の広域取得と
    /// 完全に同一の実行経路（`sql::scan::execute_scan_with_budget`）を通る。
    /// [`Self::new`]（NoSQL 表層の直接構築経路）は常に空にする。
    pub(crate) windows: Vec<BoundWindowItem>,
    /// 式キー（`BoundOrderTarget::Expr(i)` の `i` が指す）の束縛済み式とそのステップ列
    /// コンパイル結果（Issue #1188・SQL-26）。式キーを持たない文・[`Self::new`] 経由の
    /// 直接構築は空。
    pub(crate) order_exprs: BoundOrderExprs,
    /// `FETCH FIRST n ROWS WITH TIES`（SQL-56 (3)・Issue #1793）の結果行数上限。`Some(cap)`
    /// のとき、`LIMIT + OFFSET` 件目の行と `ORDER BY` キーが等しい行を `limit` を超えて返す
    /// （`sql::scan` の経路 (B)）。`cap` は結果行数の上限（`ResultLimits::max_result_rows`）で、
    /// 同値を加えた件数が超えたら結果を打ち切らず `54000`。`None` は通常の `LIMIT`。
    /// [`Self::new`]（NoSQL 表層）は常に `None`。
    pub(crate) ties_row_cap: Option<usize>,
    /// キーセットモード（Issue #2093・NOSQL-23・SQL-25）。`Some` のとき [`Self::order_by`] は
    /// 「利用者の `sort` キー ＋ 末尾キー（PK 列、PK なし表は物理 rowid）」で、`sql::scan` は
    /// 述語「位置より出力順で後ろ」と `limit + 1` 件目の存在判定による次位置の生成を行う。
    /// SQL テキスト経由の [`bind_scan`] と [`Self::new`] は常に `None`（既存経路は不変）。
    /// [`Self::with_after`] だけが設定する。
    pub(crate) keyset: Option<crate::sql::keyset::BoundKeyset>,
    /// `SELECT DISTINCT ON`（Issue #3261）のグループ前置長。`Some(k)` のとき [`Self::order_by`] の
    /// 先頭 `k` キー（= ON キー）が等しい行を 1 グループとして、ソート順で最初の行だけを返す
    /// （`sql::scan` の経路 (B) が重複排除を `OFFSET`／`LIMIT` より前に行う）。SQL テキスト経由の
    /// [`bind_scan`] が `ValidatedScan` から引き継ぐ。[`Self::new`]（NoSQL 表層）は常に `None`。
    pub(crate) distinct_on: Option<usize>,
}

/// 広域取得の式キーの `(束縛済み式, コンパイル済みプログラム)` 列（[`BoundScan::order_exprs`]）。
pub(crate) type BoundOrderExprs = Vec<(
    crate::sql::udf_call::BoundExpr,
    crate::sql::expr_program::ExprProgram,
)>;

/// スカラー `ORDER BY` の対象（Issue #915・SQL-25）。`Id` は疑似列
/// （[`ProjectedColumn::Id`] と同じ行キー由来）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BoundOrderTarget {
    Id,
    Column(usize),
    /// 式キー（Issue #1188）。広域取得の `ORDER BY` では [`BoundScan::order_exprs`] の添字、
    /// 集計の `GROUP BY` キー（Issue #1817・SQL-58）では [`BoundGroupBy::key_exprs`] の添字。
    Expr(usize),
}

/// 型ごとの比較規約の分類（[`crate::sql::scan`] の比較器がこの分類で分岐する。
/// Issue #915・SQL-25）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OrderKind {
    /// 疑似列 `id`（`u64`。テナント内で一意）。
    Id,
    /// `TEXT`（バイト列順。実装既定値として C collation とみなす）。
    Bytes,
    /// `CHAR(n)`（bpchar。末尾の半角空白を除いたバイト列順。PostgreSQL の bpchar 比較と
    /// 同じく末尾空白を意味のないものとして扱う。TABLE-31・Issue #1566）。キーは
    /// [`OrderKind::Bytes`] と同じ `ScalarKeyRef::Bytes` だが、辞書索引から供給される単一
    /// TEXT キー経路（[`crate::sql::group_by::single_text_key_column`]）には載せない。
    Bpchar,
    /// `INTEGER`／`BIGINT`／`DATE`／`TIMESTAMP`（いずれも符号付き整数として
    /// 全順序を持つ内部表現。§比較規約）。
    SignedInt,
    /// `REAL`／`DOUBLE`（NaN はすべての非 NaN より大きく NaN 同士は等しい。
    /// `-0.0 == 0.0`）。
    Float,
    /// `BOOLEAN`（`false < true`）。
    Bool,
    /// `NUMERIC`（[`crate::numeric::cmp_exact`] で scale 差を丸めず比較する）。
    Numeric,
    /// `UUID`（バイト列順。[`crate::uuid::Uuid`] の派生 `Ord`）。
    Uuid,
    /// `ENUM`（宣言順のラベル添字。文字列順ではない）。
    Enum,
    /// `JSONB`（Issue #1597・TABLE-25。[`crate::json::jsonb_sort_key`] のバイト列順）。
    /// 式キー（jsonb 列の裸のキーも式として束縛する）専用で、GROUP BY・DISTINCT 用の
    /// [`resolve_order_kind`] は返さない。
    Jsonb,
    /// `INTERVAL`（Issue #1580。正規化キー〔`datetime::cmp_interval`〕での比較。`1 mon` と
    /// `30 days` は同順位）。`ORDER BY` 専用で、GROUP BY・DISTINCT 用の
    /// [`resolve_group_by_key`] は拒否する（代表値の規則が未確定）。
    Interval,
}

/// スカラー `ORDER BY` の束縛済み 1 キー分（Issue #915・SQL-25）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct BoundOrderKey {
    pub(crate) target: BoundOrderTarget,
    pub(crate) kind: OrderKind,
    pub(crate) descending: bool,
    /// NULL の出力位置（SQL-56）。束縛段が `NullPlacement::pg_default(descending)` で確定させ、
    /// 比較器（`sql::order_value::compare_nullable`）へそのまま渡す。`GROUP BY` キーとして使う場合は
    /// 比較に参照されない（`descending` と同じく未使用）。
    pub(crate) nulls: NullPlacement,
    /// キーの実効照合（TABLE-28・Issue #1610。明示 `COLLATE` → 列の照合 → 既定の順）。
    /// TEXT 系以外のキー（`Id`・数値・日時等）は常に [`crate::collation::Collation::DEFAULT`]
    /// （照合を持たない型では意味を持たない）。キー抽出（`sql::order_value`）が値をソートキーへ
    /// 写す際にだけ参照し、比較器自体はバイト比較のまま。
    pub(crate) collation: crate::collation::Collation,
}

/// [`ColumnType`] から比較規約の分類を導出する（Issue #915・SQL-25）。
/// `VECTOR`・`ARRAY`・`BYTEA`・`JSON`／`JSONB` は並べ替え不能として `None`
/// （呼び出し元が `SqlSurfaceError::InvalidInput`〔`22000`〕へ写像する。
/// SQL-25 (c) で `VECTOR` への `DISTINCT` を `22000` とするのと同じ判断）。
fn resolve_order_kind(ty: &ColumnType) -> Option<OrderKind> {
    match ty {
        ColumnType::Text | ColumnType::Varchar(_) => Some(OrderKind::Bytes),
        ColumnType::Bpchar(_) => Some(OrderKind::Bpchar),
        ColumnType::SmallInt
        | ColumnType::Integer
        | ColumnType::BigInt
        | ColumnType::Date
        | ColumnType::Timestamp
        | ColumnType::Time
        | ColumnType::TimestampTz => Some(OrderKind::SignedInt),
        ColumnType::Real | ColumnType::Double => Some(OrderKind::Float),
        ColumnType::Boolean => Some(OrderKind::Bool),
        ColumnType::Numeric { .. } => Some(OrderKind::Numeric),
        ColumnType::Uuid => Some(OrderKind::Uuid),
        ColumnType::Enum(_) => Some(OrderKind::Enum),
        ColumnType::Interval => Some(OrderKind::Interval),
        ColumnType::Vector(_)
        | ColumnType::Bit(_)
        | ColumnType::Oid
        | ColumnType::Reg(_)
        | ColumnType::HalfVec(_)
        | ColumnType::Int8Vec(_)
        | ColumnType::SparseVec(_)
        | ColumnType::Array(_)
        | ColumnType::Bytea
        | ColumnType::Json
        | ColumnType::Jsonb => None,
    }
}

/// [`crate::sql::allowlist::ScalarOrderKey`] 列を `schema` と照合して
/// [`BoundOrderKey`] 列へ束縛する（Issue #915・SQL-25）。列名の解決は
/// [`bind_projection`] の `Projection::Columns` 分岐と同じ優先順位
/// （カタログ上の実カラムを疑似列 `id` より優先して照合する）。未知列・並べ替え不能な型はいずれも
/// `SqlSurfaceError::InvalidInput`（`22000`）で拒否する。
fn bind_scalar_order_by(
    order_by: &[ScalarOrderKey],
    schema: &TableSchema,
) -> Result<Vec<BoundOrderKey>, SqlSurfaceError> {
    let mut bound = Vec::new();
    for key in order_by {
        if let Some(index) = schema.columns.iter().position(|c| c.name == key.column) {
            bound.push(bind_order_column_at(schema, index, key.descending)?);
            continue;
        }
        if key.column == "id" && schema.has_pseudo_id() {
            bound.push(BoundOrderKey {
                target: BoundOrderTarget::Id,
                kind: OrderKind::Id,
                descending: key.descending,
                nulls: NullPlacement::pg_default(key.descending),
                collation: crate::collation::Collation::DEFAULT,
            });
            continue;
        }
        return Err(SqlSurfaceError::undefined_column(&key.column));
    }
    Ok(bound)
}

/// 型 `ty` の列 `name` を並べ替えキーにできるかを、素の走査と同じ束縛で確かめる。本文の列を内部名で
/// 受ける層（`sql::view_buffered`）が、利用者の列名で同じエラーを返すために呼ぶ（Issue #4533）。
/// 照合は結果列が運ばないため見ない（非バイト列順の照合は呼び出し元が別に拒否する）。
pub(crate) fn check_order_key_type(name: &str, ty: &ColumnType) -> Result<(), SqlSurfaceError> {
    // 裸の `jsonb` キーは列比較器ではなく式キーで並べ替えられる（`bind_scan_order_keys`）。
    if matches!(ty, ColumnType::Jsonb) {
        return Ok(());
    }
    bind_order_column_at(&single_column_schema(name, ty), 0, false).map(|_| ())
}

/// [`check_order_key_type`] の窓関数の `PARTITION BY`／`ORDER BY` 版。
pub(crate) fn check_window_key_type(name: &str, ty: &ColumnType) -> Result<(), SqlSurfaceError> {
    resolve_window_key(name, &single_column_schema(name, ty)).map(|_| ())
}

fn single_column_schema(name: &str, ty: &ColumnType) -> TableSchema {
    TableSchema::new(
        String::new(),
        vec![crate::catalog::ColumnDef::new(name, ty.clone(), true)],
    )
}

/// スキーマの列 `index` を並べ替えキーへ束縛する（名前解決後の共通部。[`bind_scalar_order_by`] と
/// 序数キー〔SQL-56 (2)・Issue #1792〕が共有する）。並べ替え不能な型は `22000`。
fn bind_order_column_at(
    schema: &TableSchema,
    index: usize,
    descending: bool,
) -> Result<BoundOrderKey, SqlSurfaceError> {
    let column = schema
        .columns
        .get(index)
        .ok_or_else(|| SqlSurfaceError::Internal {
            detail: "order key column index out of range".to_string(),
        })?;
    let kind = resolve_order_kind(&column.ty).ok_or_else(|| {
        SqlSurfaceError::invalid_input(format!("unsupported ORDER BY column type: {}", column.name))
    })?;
    let collation = crate::collation::Collation::effective(None, column.collation);
    // ICU 照合の比較器が使えない場合は実行時ではなく束縛時に `XX000` で拒否する。
    collation.ensure_available()?;
    Ok(BoundOrderKey {
        target: BoundOrderTarget::Column(index),
        kind,
        descending,
        nulls: NullPlacement::pg_default(descending),
        collation,
    })
}

/// キーセットモードの末尾キー（Issue #2093）を束縛する。宣言 PRIMARY KEY があればその全列を
/// 宣言順・昇順で、無ければ物理 rowid（疑似列 `id` と同じ物理キー。採番方式の表では応答に出ない
/// rowid を、従来方式の表では `id` を指す）を 1 キーとして返す。PK 列は NOT NULL のため NULL 位置は
/// 実際には現れない。`BYTEA` の PK 列は利用者向けの `ORDER BY` では拒否される型だが、末尾専用に
/// バイト列順で束縛する（`sql::order_value::extract_column_order_value_ref` の専用腕が対応）。
pub(crate) fn bind_keyset_tail(
    schema: &TableSchema,
) -> Result<Vec<BoundOrderKey>, SqlSurfaceError> {
    let Some(pk) = schema.primary_key() else {
        return Ok(vec![BoundOrderKey {
            target: BoundOrderTarget::Id,
            kind: OrderKind::Id,
            descending: false,
            nulls: NullPlacement::pg_default(false),
            collation: crate::collation::Collation::DEFAULT,
        }]);
    };
    let mut tail = Vec::new();
    tail.try_reserve(pk.len())
        .map_err(|e| SqlSurfaceError::Internal {
            detail: format!("failed to reserve keyset tail keys: {e}"),
        })?;
    for name in pk {
        let index = schema
            .columns
            .iter()
            .position(|c| &c.name == name)
            .ok_or_else(|| SqlSurfaceError::Internal {
                detail: "primary key column missing from the schema".to_string(),
            })?;
        let is_bytea = matches!(
            schema.columns.get(index).map(|c| &c.ty),
            Some(ColumnType::Bytea)
        );
        if is_bytea {
            tail.push(BoundOrderKey {
                target: BoundOrderTarget::Column(index),
                kind: OrderKind::Bytes,
                descending: false,
                nulls: NullPlacement::pg_default(false),
                collation: crate::collation::Collation::DEFAULT,
            });
        } else {
            tail.push(bind_order_column_at(schema, index, false)?);
        }
    }
    Ok(tail)
}

/// 式キーの静的型から比較規約を決める（Issue #1188）。`VECTOR` 値の式は VECTOR 列を
/// キーにした場合と同じく並べ替え不能として `22000`。
fn order_kind_for_expr_type(
    ty: crate::sql::udf_call::ExprType,
) -> Result<OrderKind, SqlSurfaceError> {
    use crate::sql::udf_call::ExprType;
    match ty {
        ExprType::Scalar => Ok(OrderKind::Float),
        ExprType::Text => Ok(OrderKind::Bytes),
        ExprType::Bool => Ok(OrderKind::Bool),
        ExprType::Date | ExprType::Timestamp | ExprType::Time | ExprType::TimestampTz => {
            Ok(OrderKind::SignedInt)
        }
        ExprType::Vector => Err(SqlSurfaceError::invalid_input(
            "unsupported ORDER BY expression type: VECTOR",
        )),
        // INTERVAL 式の並べ替えは未対応（Issue #1581 の対象外。正規化キーの比較は #1580）。
        ExprType::Interval => Err(SqlSurfaceError::FeatureNotSupported {
            detail: "ORDER BY an INTERVAL expression is not supported yet".to_string(),
        }),
        // Issue #1597・TABLE-25: jsonb 式はソートキー（バイト列順）で並べ替える。
        ExprType::Json => Ok(OrderKind::Jsonb),
        // `json`（原文保存）には順序演算子が無い（Issue #2180。PostgreSQL と同じ `42883`）。
        ExprType::JsonText => Err(SqlSurfaceError::undefined_function(
            "could not identify an ordering operator for type json",
        )),
        // numeric 式の並べ替えは未対応（Issue #1591。消費できるのは投影と CAST の被演算子だけ）。
        ExprType::Numeric
        | ExprType::Uuid
        | ExprType::Bytea
        | ExprType::Array
        | ExprType::Bit
        | ExprType::Oid
        | ExprType::Reg(_) => Err(SqlSurfaceError::FeatureNotSupported {
            detail: "ORDER BY a CAST result expression is not supported yet".to_string(),
        }),
    }
}

/// 式キーの最上位の `COLLATE "x"` を分ける（明示照合はキーに記録し、内側の式だけを束縛する）。
pub(crate) fn split_order_collation(
    expr: &crate::sql::udf_call::Expr,
) -> (
    Option<crate::collation::Collation>,
    &crate::sql::udf_call::Expr,
) {
    match expr {
        crate::sql::udf_call::Expr::Collate { expr, collation } => (Some(*collation), expr),
        other => (None, other),
    }
}

/// 束縛済みの式キーの比較規約と実効照合を決める（単一表と JOIN の `ORDER BY`／`DISTINCT ON`
/// が共有する）。TEXT 以外への明示照合は `42804`、並べ替えられない型は
/// [`order_kind_for_expr_type`] の分類。
pub(crate) fn order_expr_rule(
    explicit: Option<crate::collation::Collation>,
    ty: crate::sql::udf_call::ExprType,
) -> Result<(OrderKind, crate::collation::Collation), SqlSurfaceError> {
    if explicit.is_some() && ty != crate::sql::udf_call::ExprType::Text {
        return Err(SqlSurfaceError::datatype_mismatch(
            "collations are not supported by this expression type",
        ));
    }
    let collation = crate::collation::Collation::effective(explicit, None);
    collation.ensure_available()?;
    Ok((order_kind_for_expr_type(ty)?, collation))
}

/// `GROUP BY` 式キーの静的型からグループ化の比較規約を決める（Issue #1817・SQL-58）。
/// [`order_kind_for_expr_type`] との違いは拒否の分類で、VECTOR は列キーと同じ `22000`、
/// INTERVAL・jsonb・numeric・uuid・bytea・配列は代表値（正規化等価）や比較キーの規則が
/// 未確定のため `0A000`、`json`（原文保存）は等値演算子が無いため PostgreSQL と同じ `42883`
/// （fail-closed。黙って別の等価で束ねない）。
fn group_key_kind_for_expr_type(
    ty: crate::sql::udf_call::ExprType,
) -> Result<OrderKind, SqlSurfaceError> {
    use crate::sql::udf_call::ExprType;
    match ty {
        ExprType::Scalar => Ok(OrderKind::Float),
        ExprType::Text => Ok(OrderKind::Bytes),
        ExprType::Bool => Ok(OrderKind::Bool),
        ExprType::Date | ExprType::Timestamp | ExprType::Time | ExprType::TimestampTz => {
            Ok(OrderKind::SignedInt)
        }
        ExprType::Vector => Err(SqlSurfaceError::invalid_input(
            "GROUP BY expression must not be of type VECTOR",
        )),
        ExprType::JsonText => Err(SqlSurfaceError::undefined_function(
            "could not identify an equality operator for type json",
        )),
        ExprType::Interval
        | ExprType::Json
        | ExprType::Numeric
        | ExprType::Uuid
        | ExprType::Bytea
        | ExprType::Bit
        | ExprType::Oid
        | ExprType::Reg(_)
        | ExprType::Array => Err(SqlSurfaceError::FeatureNotSupported {
            detail: "GROUP BY on an expression of this type is not supported yet".to_string(),
        }),
    }
}

/// `array_agg` の内側 `ORDER BY`／`DISTINCT` の式キーの比較規約（SQL-57・Issue #1801）。
/// 素の列キーが受理する uuid は、式の引数でも同じく受理する（`DISTINCT` と引数一致の
/// `ORDER BY` は引数を式キーとして再束縛するため、ここで拒否すると列と式で挙動が割れる）。
/// numeric 式は要素にも束縛できず（`0A000`）、bytea は束縛前に要素型で `0A000`。他の型は
/// [`order_kind_for_expr_type`] に従う。他の ORDER BY 経路は [`order_kind_for_expr_type`] のまま変えない。
fn order_kind_for_array_agg_key_type(
    ty: crate::sql::udf_call::ExprType,
) -> Result<OrderKind, SqlSurfaceError> {
    use crate::sql::udf_call::ExprType;
    match ty {
        ExprType::Uuid => Ok(OrderKind::Uuid),
        other => order_kind_for_expr_type(other),
    }
}

/// 広域取得 `ORDER BY` の 1 キー分の解決結果（Issue #1540・SQL-42）。
/// [`resolve_scan_order_aliases`] が SELECT リストの別名を解決した後の形で、
/// [`bind_scan_order_keys`] が束縛する。
enum ResolvedScanOrderKey<'a> {
    /// 別名に当たらなかった、または別名が列・疑似列 `id` を指す元のキー（列名は基底名に
    /// 置き換え済み）。従来どおり [`bind_scalar_order_by`]／[`bind_expr`] で束縛する。
    Plain(std::borrow::Cow<'a, crate::sql::allowlist::ScanOrderKey>),
    /// 別名が投影の式項目を指す。束縛済み投影の式（`ProjectedColumn::Computed`）を
    /// そのまま並べ替え式に使い、出力値と並べ替え値の意味論を一致させる。
    ProjectedExpr {
        expr: crate::sql::udf_call::BoundExpr,
        ty: crate::sql::udf_call::ExprType,
        descending: bool,
        nulls: Option<NullPlacement>,
    },
    /// 序数が出力列の実列（`ProjectedColumn::Column`）を指す（SQL-56 (2)・Issue #1792）。
    /// 名前で引き直すと別名・疑似列 `id` との衝突で別の列を指しうるため、添字で束縛する。
    ColumnIndex {
        index: usize,
        descending: bool,
        nulls: Option<NullPlacement>,
    },
    /// 序数が疑似列 `id`（別名付きを含む）の出力列を指す。
    Id {
        descending: bool,
        nulls: Option<NullPlacement>,
    },
}

/// 式キーを含む広域取得 `ORDER BY`（[`crate::sql::allowlist::ScanOrderKey`]）を束縛する
/// （SQL-26）。戻り値の第 2 要素が [`BoundOrderTarget::Expr`] の添字先。
///
/// - 列名キーは [`bind_scalar_order_by`] を共有する
/// - 式キーは投影と同じ型付き算術で束縛し、整数の除算を整数のまま評価する
/// - 別名の式は束縛済みの式を再利用し、ノード予算を再消費しない
fn bind_scan_order_keys(
    keys: &[ResolvedScanOrderKey<'_>],
    schema: &TableSchema,
    udfs: &crate::sql::udf_call::UdfRegistry,
    node_budget: &mut usize,
) -> Result<(Vec<BoundOrderKey>, BoundOrderExprs), SqlSurfaceError> {
    use crate::sql::allowlist::ScanOrderKey;
    let mut bound = Vec::with_capacity(keys.len());
    let mut exprs = Vec::new();
    for key in keys {
        // `NULLS FIRST|LAST` の明示指定（SQL-56・Issue #1791）。各分岐は `pg_default` で
        // 1 キーを積むため、積んだ直後に明示値で上書きする（未指定は既定のまま）。
        let explicit_nulls = match key {
            ResolvedScanOrderKey::Plain(k) => match k.as_ref() {
                ScanOrderKey::Column { nulls, .. }
                | ScanOrderKey::Expr { nulls, .. }
                | ScanOrderKey::Ordinal { nulls, .. } => *nulls,
            },
            ResolvedScanOrderKey::ProjectedExpr { nulls, .. }
            | ResolvedScanOrderKey::ColumnIndex { nulls, .. }
            | ResolvedScanOrderKey::Id { nulls, .. } => *nulls,
        };
        let bound_before = bound.len();
        'bind: {
            match key {
                ResolvedScanOrderKey::Plain(k) => {
                    match k.as_ref() {
                        ScanOrderKey::Column { key: k, .. } => {
                            // Issue #1597: jsonb 列の裸のキーは列比較器（`resolve_order_kind` は
                            // GROUP BY・DISTINCT と共有で jsonb を返さない）ではなく、列参照の式キー
                            // として登録し、行ごとにソートキーを作って並べ替える。
                            if let Some(index) = schema.columns.iter().position(|c| {
                                c.name == k.column && matches!(c.ty, ColumnType::Jsonb)
                            }) {
                                let be = crate::sql::udf_call::BoundExpr::JsonbColumnRef { index };
                                let program = crate::sql::expr_program::ExprProgram::compile(&be);
                                bound.push(BoundOrderKey {
                                    target: BoundOrderTarget::Expr(exprs.len()),
                                    kind: OrderKind::Jsonb,
                                    descending: k.descending,
                                    nulls: NullPlacement::pg_default(k.descending),
                                    collation: crate::collation::Collation::DEFAULT,
                                });
                                exprs.push((be, program));
                                break 'bind;
                            }
                            bound.extend(bind_scalar_order_by(std::slice::from_ref(k), schema)?);
                        }
                        ScanOrderKey::Expr {
                            expr, descending, ..
                        } => {
                            // 最上位の `COLLATE "x"` は明示照合としてキーに記録する（TABLE-28・
                            // Issue #1610）。内側が TEXT 系の列識別子なら列キーに束縛し直し、列の
                            // 高速経路（抽出の借用比較）を外れないようにする。
                            let (explicit, bind_target) = split_order_collation(expr);
                            if let crate::sql::udf_call::Expr::Collate { expr: inner, .. } = expr {
                                if let crate::sql::udf_call::Expr::Ident(name) = inner.as_ref() {
                                    let is_text_column = schema.columns.iter().any(|c| {
                                        c.name == *name
                                            && matches!(
                                                c.ty,
                                                ColumnType::Text
                                                    | ColumnType::Varchar(_)
                                                    | ColumnType::Bpchar(_)
                                            )
                                    });
                                    if is_text_column {
                                        let mut keys = bind_scalar_order_by(
                                            &[ScalarOrderKey {
                                                column: name.clone(),
                                                descending: *descending,
                                            }],
                                            schema,
                                        )?;
                                        for key in &mut keys {
                                            key.collation = crate::collation::Collation::effective(
                                                explicit,
                                                Some(key.collation),
                                            );
                                            key.collation.ensure_available()?;
                                        }
                                        bound.extend(keys);
                                        break 'bind;
                                    }
                                }
                            }
                            // 内側の式に非バイト列順の列が混じれば束縛側の `0A000` が拒否する。
                            let (be, ty, _) = crate::sql::udf_call::bind_projection_expr_json_ok(
                                bind_target,
                                schema,
                                udfs,
                                node_budget,
                            )?;
                            let (kind, key_collation) = order_expr_rule(explicit, ty)?;
                            let program = crate::sql::expr_program::ExprProgram::compile(&be);
                            bound.push(BoundOrderKey {
                                target: BoundOrderTarget::Expr(exprs.len()),
                                kind,
                                descending: *descending,
                                nulls: NullPlacement::pg_default(*descending),
                                collation: key_collation,
                            });
                            exprs.push((be, program));
                        }
                        // 序数は `resolve_scan_order_aliases` が `ColumnIndex`／`Id`／`ProjectedExpr` へ
                        // 解決済み。ここへ届くのは構築側の不変条件違反（fail-closed）。
                        ScanOrderKey::Ordinal { .. } => {
                            return Err(SqlSurfaceError::Internal {
                                detail: "unresolved ORDER BY position".to_string(),
                            });
                        }
                    }
                }
                ResolvedScanOrderKey::ColumnIndex {
                    index, descending, ..
                } => {
                    // jsonb 列は裸の列キーと同じく式キー（列参照）として登録する（Issue #1597）。
                    if matches!(
                        schema.columns.get(*index).map(|c| &c.ty),
                        Some(ColumnType::Jsonb)
                    ) {
                        let be = crate::sql::udf_call::BoundExpr::JsonbColumnRef { index: *index };
                        let program = crate::sql::expr_program::ExprProgram::compile(&be);
                        bound.push(BoundOrderKey {
                            target: BoundOrderTarget::Expr(exprs.len()),
                            kind: OrderKind::Jsonb,
                            descending: *descending,
                            nulls: NullPlacement::pg_default(*descending),
                            collation: crate::collation::Collation::DEFAULT,
                        });
                        exprs.push((be, program));
                    } else {
                        bound.push(bind_order_column_at(schema, *index, *descending)?);
                    }
                }
                ResolvedScanOrderKey::Id { descending, .. } => {
                    bound.push(BoundOrderKey {
                        target: BoundOrderTarget::Id,
                        kind: OrderKind::Id,
                        descending: *descending,
                        nulls: NullPlacement::pg_default(*descending),
                        collation: crate::collation::Collation::DEFAULT,
                    });
                }
                ResolvedScanOrderKey::ProjectedExpr {
                    expr,
                    ty,
                    descending,
                    ..
                } => {
                    let kind = order_kind_for_expr_type(*ty)?;
                    let program = crate::sql::expr_program::ExprProgram::compile(expr);
                    bound.push(BoundOrderKey {
                        target: BoundOrderTarget::Expr(exprs.len()),
                        kind,
                        descending: *descending,
                        nulls: NullPlacement::pg_default(*descending),
                        collation: crate::collation::Collation::DEFAULT,
                    });
                    exprs.push((expr.clone(), program));
                }
            }
        }
        if let Some(nulls) = explicit_nulls {
            // 1 キー入力につき束縛済みキーはちょうど 1 つ積まれる。
            for bound_key in bound.iter_mut().skip(bound_before) {
                bound_key.nulls = nulls;
            }
        }
    }
    Ok((bound, exprs))
}

/// 広域取得の `ORDER BY` キーのうち、SELECT リストの明示別名を参照するものを解決する
/// （Issue #1540・SQL-42。[`bind_scan_with_dummy_flags`] から呼ばれる）。
///
/// 規則（PostgreSQL の出力名解決に合わせ、別名に当たらない文は従来と同一にする）:
/// 1. 対象は裸名キー（`ScanOrderKey::Column`）のみ。式キーの中の識別子は入力列だけで解決する
/// 2. キー名が明示別名（`SelectItem::Expr { alias: Some(_) }`）のどれかに一致したときだけ
///    別名解決に入る（別名なしの文・別名に当たらないキーは変更しない）
/// 3. 候補は出力名がキー名に一致する全項目（明示別名＋別名なしの裸の列項目）。全候補が同じ
///    対象（同じ基底列名・構文上等しい式）を指すなら解決し、異なる対象が複数あれば
///    `42702`（`ambiguous_column`。文言は名前のみ）
/// 4. 列・`id` への別名は基底列名へ置き換えて従来の束縛へ、式への別名は束縛済み投影の式を使う
/// 5. 別名は実在列名より優先する（JOIN 経路・PostgreSQL と同じ）
///
/// `has_windows` のとき、式への別名はウィンドウ経路が式キーを持てないため `42601`。
/// `bound_projection` は `Projection::Items` の項目と 1 対 1 に並ぶ束縛結果。
fn resolve_scan_order_aliases<'a>(
    projection: &Projection,
    bound_projection: &[ProjectedColumn],
    keys: Vec<std::borrow::Cow<'a, crate::sql::allowlist::ScanOrderKey>>,
    windows: &[crate::sql::allowlist::WindowSelectItem],
    physical_keys: &[usize],
) -> Result<Vec<ResolvedScanOrderKey<'a>>, SqlSurfaceError> {
    use crate::sql::allowlist::{ScalarOrderKey, ScanOrderKey, SelectItem};
    let has_windows = !windows.is_empty();
    let has_ordinal = keys
        .iter()
        .any(|k| matches!(k.as_ref(), ScanOrderKey::Ordinal { .. }));
    let items: &[SelectItem] = match projection {
        Projection::Items(items) => items,
        _ if !has_ordinal => {
            return Ok(keys.into_iter().map(ResolvedScanOrderKey::Plain).collect());
        }
        // 序数だけは `*`・列リストでも解決する（別名解決の対象項目は無い）。
        _ => &[],
    };
    // 出力名の対象: 基底列名（列・`id`）か、束縛済み投影の式項目。
    enum Target<'e> {
        Base(&'e str),
        Expr(usize, &'e Expr),
    }
    let output: Vec<Option<(&str, Target<'_>)>> = items
        .iter()
        .enumerate()
        .map(|(i, item)| match item {
            SelectItem::Column(name) => Some((name.as_str(), Target::Base(name.as_str()))),
            SelectItem::Expr {
                expr: Expr::Ident(base),
                alias: Some(alias),
            } => Some((alias.as_str(), Target::Base(base.as_str()))),
            SelectItem::Expr {
                expr,
                alias: Some(alias),
            } => Some((alias.as_str(), Target::Expr(i, expr))),
            SelectItem::Expr { alias: None, .. } => None,
        })
        .collect();
    let has_explicit = |name: &str| {
        items
            .iter()
            .any(|item| matches!(item, SelectItem::Expr { alias: Some(a), .. } if a == name))
    };
    let same_target = |a: &Target<'_>, b: &Target<'_>| match (a, b) {
        (Target::Base(x), Target::Base(y)) => x == y,
        (Target::Expr(_, x), Target::Expr(_, y)) => x == y,
        _ => false,
    };

    let mut resolved = Vec::with_capacity(keys.len());
    for (key_pos, key) in keys.into_iter().enumerate() {
        if let ScanOrderKey::Ordinal {
            position,
            descending,
            nulls,
        } = key.as_ref()
        {
            resolved.push(resolve_order_ordinal(
                *position,
                *descending,
                *nulls,
                bound_projection,
                windows,
            )?);
            continue;
        }
        let ScanOrderKey::Column { key: k, nulls } = key.as_ref() else {
            resolved.push(ResolvedScanOrderKey::Plain(key));
            continue;
        };
        // 列別名付きビューの公開名から基底の物理名へ書き換え済みのキーは、出力別名として
        // 再解決しない（物理名が生成投影の別名と一致しても基底列で並べ替える）。
        if physical_keys.contains(&key_pos) {
            resolved.push(ResolvedScanOrderKey::Plain(key));
            continue;
        }
        if !has_explicit(&k.column) {
            resolved.push(ResolvedScanOrderKey::Plain(key));
            continue;
        }
        let mut candidates = output
            .iter()
            .flatten()
            .filter(|(name, _)| *name == k.column.as_str())
            .map(|(_, t)| t);
        let Some(first) = candidates.next() else {
            resolved.push(ResolvedScanOrderKey::Plain(key));
            continue;
        };
        if candidates.any(|t| !same_target(first, t)) {
            return Err(SqlSurfaceError::ambiguous_column(k.column.clone()));
        }
        match first {
            Target::Base(base) => {
                resolved.push(ResolvedScanOrderKey::Plain(std::borrow::Cow::Owned(
                    ScanOrderKey::Column {
                        key: ScalarOrderKey {
                            column: (*base).to_string(),
                            descending: k.descending,
                        },
                        nulls: *nulls,
                    },
                )));
            }
            Target::Expr(i, _) => {
                if has_windows {
                    return Err(SqlSurfaceError::unsupported(
                        "expression ORDER BY keys are not supported with window functions",
                    ));
                }
                match bound_projection.get(*i) {
                    Some(ProjectedColumn::Computed { expr, ty, .. }) => {
                        resolved.push(ResolvedScanOrderKey::ProjectedExpr {
                            expr: expr.clone(),
                            ty: *ty,
                            descending: k.descending,
                            nulls: *nulls,
                        });
                    }
                    _ => {
                        return Err(SqlSurfaceError::Internal {
                            detail: "ORDER BY alias does not map to a computed projection"
                                .to_string(),
                        });
                    }
                }
            }
        }
    }
    Ok(resolved)
}

/// 序数キー（`ORDER BY <n>`。SQL-56 (2)・Issue #1792）を出力列の位置から束縛先へ解決する。
///
/// 出力列の並び（RowDescription の並び）は「束縛済み投影 `bound_projection` の項目」に
/// 「ウィンドウ項目 `windows`（SELECT リスト上の位置 `position` を持つ）」を差し込んだもの。
/// `1..=出力列数` の外（`0`・負・超過）は `42P10`。可否は文とスキーマだけで決まり、行の内容・
/// テナントに依存しない。ウィンドウ項目の位置は並べ替えに使えず（値が走査後に確定する）
/// `42601`、式の項目は別名参照と同じく束縛済み投影の式を再利用し、ウィンドウ併用時は
/// 式キーと同じ規則で `42601`。
fn resolve_order_ordinal<'a>(
    position: i64,
    descending: bool,
    nulls: Option<NullPlacement>,
    bound_projection: &[ProjectedColumn],
    windows: &[crate::sql::allowlist::WindowSelectItem],
) -> Result<ResolvedScanOrderKey<'a>, SqlSurfaceError> {
    let out_of_range = || SqlSurfaceError::OrderByPositionNotInSelectList { position };
    let total = bound_projection.len().saturating_add(windows.len());
    let out_index = usize::try_from(position)
        .ok()
        .filter(|p| *p >= 1 && *p <= total)
        .map(|p| p - 1)
        .ok_or_else(out_of_range)?;
    if windows.iter().any(|w| w.position == out_index) {
        return Err(SqlSurfaceError::unsupported(
            "ORDER BY cannot reference a window function alias",
        ));
    }
    let before = windows.iter().filter(|w| w.position < out_index).count();
    let plain_index = out_index.checked_sub(before).ok_or_else(out_of_range)?;
    match bound_projection.get(plain_index) {
        Some(ProjectedColumn::Column { index, .. }) => Ok(ResolvedScanOrderKey::ColumnIndex {
            index: *index,
            descending,
            nulls,
        }),
        Some(ProjectedColumn::Id | ProjectedColumn::AliasedId { .. }) => {
            Ok(ResolvedScanOrderKey::Id { descending, nulls })
        }
        Some(ProjectedColumn::HybridDetail { .. }) => {
            Err(crate::sql::hybrid_detail::misuse_error())
        }
        Some(ProjectedColumn::Computed { expr, ty, .. }) => {
            if !windows.is_empty() {
                return Err(SqlSurfaceError::unsupported(
                    "expression ORDER BY keys are not supported with window functions",
                ));
            }
            Ok(ResolvedScanOrderKey::ProjectedExpr {
                expr: expr.clone(),
                ty: *ty,
                descending,
                nulls,
            })
        }
        None => Err(SqlSurfaceError::Internal {
            detail: "ORDER BY position does not map to a projected column".to_string(),
        }),
    }
}

impl BoundScan {
    /// クレート外から `BoundScan` を直接構築する constructor（TASK-186・NOSQL-3。
    /// SQL テキストの構文解析・[`crate::sql::allowlist::validate_sql`] を経由せずに
    /// 束縛済み実行計画を組み立てる入口）。`expr_filters` のステップ列コンパイル
    /// （[`compile_expr_filter_programs`]）は内部で行う。
    ///
    /// **`limit` はここでは検証しない**（[`validate_search_limit`] は
    /// `pub`（TASK-186・NOSQL-3〔Issue #766〕で昇格）だが、呼び出しは呼び出し元の
    /// 任意判断に委ねる。`new` 自身が検証を強制しない契約は不変。SQL テキスト
    /// 経由の [`bind_scan`] は引き続き必ず検証する。`BoundStatement::new` と
    /// 同じ設計判断）。ただし [`crate::sql::scan::execute_scan`]
    /// は `bound.limit` の値によらず結果セットの累計バイト予算
    /// （`MAX_SCAN_RESULT_BYTES`）で走査を打ち切るため、未検証の巨大な `limit` を
    /// 渡しても無制限なメモリ確保には至らない（fail-closed。OWASP「不安全な設計」
    /// 観点）。
    pub fn new(
        table: String,
        projection: Vec<ProjectedColumn>,
        metadata_filters: Vec<MetadataFilter>,
        expr_filters: Vec<crate::sql::udf_call::BoundExpr>,
        limit: usize,
    ) -> Self {
        let expr_filter_programs = compile_expr_filter_programs(&expr_filters);
        Self {
            table,
            projection,
            metadata_filters,
            expr_filters,
            expr_filter_programs,
            or_filters: Vec::new(),
            limit,
            result_cap: None,
            order_exprs: Vec::new(),
            ties_row_cap: None,
            keyset: None,
            distinct_on: None,
            // Issue #915・SQL-25: `Self::new` 単体は既存契約どおり常に空。
            // NoSQL `sort`（NOSQL-15・Issue #946）を付与する場合は呼び出し元が
            // 続けて `with_order_by` を呼ぶ（builder 形。シグネチャは変えない）。
            order_by: Vec::new(),
            offset: 0,
            windows: Vec::new(),
        }
    }

    /// `WHERE` の `OR` 群を設定した [`Self`] を返す（Issue #945・NOSQL-14。
    /// NoSQL 表層 `filter` の範囲比較・`IN`・`OR` 拡張が、
    /// `sql::declarative_predicate::bind_declarative_predicates` の束縛結果
    /// （`BoundWhereFilters::into_parts`）をそのまま渡す入口。`expr_filters` は
    /// [`Self::new`] が既に受け取るため、ここでは `or_filters` のみを差し替える）。
    #[must_use]
    pub fn with_or_filters(
        mut self,
        or_filters: Vec<crate::sql::where_tree::BoundOrGroup>,
    ) -> Self {
        self.or_filters = or_filters;
        self
    }

    /// スカラー列 `ORDER BY` を設定した [`Self`] を返す（Issue #946・NOSQL-15・
    /// SQL-25 (a)・TASK-224。TASK-186・NOSQL-3 の直接構築経路〔`Self::new`〕から
    /// NoSQL `scan` の `sort` 指定付き広域取得を組み立てるための builder。
    /// [`Self::with_offset`] と同じ builder 形にし、`Self::new` のシグネチャは
    /// 変えない——非破壊、かつ Issue #947（`OFFSET`）と独立にチェーンできる）。
    ///
    /// 処理は 2 段: (1) `keys.len()` が [`crate::sql::allowlist::
    /// MAX_SCALAR_ORDER_KEYS`] を超えれば `SqlSurfaceError::payload_too_large`
    /// （`54000`。件数検査を束縛より前に行う）、(2) [`bind_scalar_order_by`]
    /// で `schema` と照合して束縛する（未知列・並べ替え不能な型はいずれも
    /// `SqlSurfaceError::InvalidInput`〔`22000`〕。SQL テキスト経由の
    /// [`bind_scan`] と同一の判定関数を共有し、二重実装しない）。空スライスは
    /// 受理し `order_by` を空にするだけの no-op とする（空配列を拒否する判断は
    /// 呼び出し元〔wire-server〕が行う）。
    pub fn with_order_by(
        mut self,
        keys: &[crate::sql::allowlist::ScalarOrderKey],
        schema: &TableSchema,
    ) -> Result<Self, SqlSurfaceError> {
        if keys.len() > crate::sql::allowlist::MAX_SCALAR_ORDER_KEYS {
            return Err(SqlSurfaceError::payload_too_large(
                "too many scalar ORDER BY keys",
            ));
        }
        // キーセットの末尾キーを足した後に利用者キーを差し替えると、末尾の位置づけ
        // （`BoundKeyset::user_key_count`）が壊れるため fail-closed で拒否する。
        if self.keyset.is_some() {
            return Err(SqlSurfaceError::unsupported(
                "ORDER BY cannot be changed after the keyset position is set",
            ));
        }
        self.order_by = bind_scalar_order_by(keys, schema)?;
        Ok(self)
    }

    /// キーセットモード（「直前ページの最終行より後ろ」。Issue #2093・NOSQL-23・SQL-25）を
    /// 設定した [`Self`] を返す。[`Self::with_order_by`] の後に 1 回だけ呼ぶ builder で、
    /// wire-server の NoSQL 表層（`after`／`next_cursor`。Issue #2094）が呼び出し元。
    ///
    /// 順序は「利用者の `sort` キー ＋ 末尾キー」の辞書式になる。末尾キーは宣言 PRIMARY KEY の
    /// 全列（宣言順・昇順）、PK を持たない表は物理 rowid で、`0A000` で拒否しない。これによりテナント内で
    /// 全順序が確定する。`after = None` はキーセットの 1 ページ目（述語なし・次位置を返す）。
    /// `after = Some(..)` は位置の形・型を拡張後の順序仕様と照合し、不一致は `22000`（値を含まない
    /// 固定文言）。`offset`／`WITH TIES`／ウィンドウ／暗黙行数上限との併用は `42601`
    /// （実行時にも再検査する多層防御。`offset` は本 builder の後に設定されうるため）。
    pub fn with_after(
        mut self,
        after: Option<crate::sql::keyset::KeysetPosition>,
        schema: &TableSchema,
    ) -> Result<Self, SqlSurfaceError> {
        if self.keyset.is_some() {
            return Err(SqlSurfaceError::unsupported(
                "the keyset position can be set only once",
            ));
        }
        crate::sql::keyset::check_combination(&self)?;
        let user_key_count = self.order_by.len();
        let tail = bind_keyset_tail(schema)?;
        self.order_by.extend(tail);
        if let Some(position) = &after {
            crate::sql::keyset::check_position_shape(&self.order_by, user_key_count, position)?;
        }
        self.keyset = Some(crate::sql::keyset::BoundKeyset {
            user_key_count,
            after,
        });
        Ok(self)
    }

    /// `offset` を設定した [`Self`] を返す（Issue #916・SQL-25 (b)・TASK-209。
    /// TASK-186・NOSQL-3 の直接構築経路〔`Self::new`〕から `OFFSET` 付き広域取得を
    /// 組み立てるための builder）。**ここでは検証しない**契約は [`Self::new`] の
    /// `limit` と同じ（[`validate_search_offset`] の呼び出しは呼び出し元の任意
    /// 判断に委ねる）。ただし [`crate::sql::scan::execute_scan`] はスキップ済み行を
    /// 投影・確保しないため（結果セットの累計バイト予算・早期終了で有界）、未検証の
    /// 巨大な `offset` を渡しても無制限なメモリ確保には至らない。
    pub fn with_offset(mut self, offset: usize) -> Self {
        self.offset = offset;
        self
    }

    /// `OFFSET` 句の値（既定 0）。
    pub fn offset(&self) -> usize {
        self.offset
    }

    /// 束縛対象のテーブル名。
    pub fn table(&self) -> &str {
        &self.table
    }

    /// 投影対象の列一覧（`Row::id` 疑似列を含みうる）。
    pub fn projection(&self) -> &[ProjectedColumn] {
        &self.projection
    }

    /// SCALAR 段で適用するメタデータフィルタ一覧（等価・前方一致、TASK-147・EXT-3）。
    pub fn metadata_filters(&self) -> &[MetadataFilter] {
        &self.metadata_filters
    }

    /// `WHERE` の式述語（TASK-79・SQL-9）。UDF インライン展開済み。
    pub fn expr_filters(&self) -> &[crate::sql::udf_call::BoundExpr] {
        &self.expr_filters
    }

    /// `WHERE` の `OR` 群（TASK-208・SQL-24、Issue #912）。
    pub fn or_filters(&self) -> &[crate::sql::where_tree::BoundOrGroup] {
        &self.or_filters
    }

    /// [`BoundStatement::has_where_filters`] と同じ判定（TASK-208・Issue #912）。
    pub fn has_where_filters(&self) -> bool {
        !self.metadata_filters.is_empty()
            || !self.expr_filters.is_empty()
            || !self.or_filters.is_empty()
    }

    /// `LIMIT` 句の値。
    pub fn limit(&self) -> usize {
        self.limit
    }

    /// 暗黙の結果行数上限（`LIMIT` 省略・`LIMIT ALL` の文のみ `Some`。Issue #1796・SQL-34）。
    pub(crate) fn result_cap(&self) -> Option<usize> {
        self.result_cap
    }

    /// ウィンドウ項目（SQL-30・TASK-214、Issue #930）。空なら通常の広域取得。
    /// `BoundWindowItem` が `pub(crate)` のためクレート外には公開しない
    /// （`sql::scan::execute_scan_with_budget` が dispatch 判定に使う）。
    pub(crate) fn windows(&self) -> &[BoundWindowItem] {
        &self.windows
    }
}

/// ウィンドウ関数（SQL-30・TASK-214、Issue #930）の束縛済み比較キー。
/// `PARTITION BY`／`ORDER BY` が参照する列を、パーティション分割・安定ソートが
/// 直接使える形へ解決する（[`resolve_window_key`] 参照）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowKeyKind {
    Text,
    Integer,
    BigInt,
    Real,
    Double,
    Boolean,
    Date,
    Timestamp,
    Time,
    TimestampTz,
    Numeric,
    Uuid,
}

/// ウィンドウ項目の `PARTITION BY`／`ORDER BY` キー 1 つ（SQL-30・TASK-214）。
/// `Id` は疑似列 `id`（`u64`。全順序を持ち NULL を取らない）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowKeyRef {
    Id,
    Column { index: usize, kind: WindowKeyKind },
}

/// 束縛済みのウィンドウ項目（SQL-30・TASK-214、Issue #930）。
/// [`crate::sql::window::execute_window_scan`] がパーティション分割・安定ソート・
/// peer 評価の入力として使う。`input`（`None` は順位関数・`Some` は集計関数の
/// 引数）は [`AggregateInput`] を再利用し、集計本体（`Accumulator`）を
/// `sql::aggregate` と共有する。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct BoundWindowItem {
    /// SELECT リスト全体（通常項目・ウィンドウ項目を通した）における出現位置。
    pub(crate) position: usize,
    pub(crate) func: crate::sql::allowlist::WindowFunc,
    pub(crate) input: Option<AggregateInput>,
    /// `LAG`／`LEAD` の束縛済み引数（それ以外の関数は `None`。SQL-64 (1)・Issue #1880）。
    pub(crate) offset_args: Option<BoundWindowOffsetArgs>,
    pub(crate) partition_by: Vec<WindowKeyRef>,
    /// 宣言順のウィンドウ `ORDER BY` キー列（SQL-30・SQL-56）。
    pub(crate) order_by: Vec<BoundWindowOrderKey>,
    /// 束縛済みのフレーム句（`ROWS`・`RANGE`・`GROUPS`。SQL-64 (2)・Issue #1889／#1890／#1891）。
    pub(crate) frame: Option<BoundWindowFrame>,
    /// 集計の `FILTER (WHERE ...)`（SQL-64・Issue #1894）。偽・NULL の行はこの項目の累積器の入力
    /// からだけ除く。集計 SELECT と同じ [`BoundAggregateFilter`] を共有する。
    pub(crate) filter: Option<Box<BoundAggregateFilter>>,
    /// 集計引数が式（`ScalarExpr`／`TypedExpr`）で疑似列 `id` を参照するか（Issue #1895）。
    /// 評価済みセル上（バッファ済みビュー）では `id` を持てないため `sql::window` が拒否に使う。
    pub(crate) input_uses_pseudo_id: bool,
    pub(crate) name: String,
}

/// 束縛済みのウィンドウフレーム（SQL-64 (2)・Issue #1889／#1890）。`sql::window` が実行開始時に
/// オフセットを評価して解決する。`mode` は評価側が ROWS／RANGE／GROUPS を振り分けるために持つ。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct BoundWindowFrame {
    pub(crate) mode: crate::sql::allowlist::WindowFrameMode,
    pub(crate) start: BoundFrameBound,
    pub(crate) end: BoundFrameBound,
    pub(crate) exclusion: crate::sql::allowlist::WindowFrameExclusion,
    /// 値オフセット付き `RANGE` のオフセットの評価種別（`ORDER BY` キー型で決まる。それ以外は `None`）。
    pub(crate) range_offset: Option<RangeOffsetKind>,
}

/// 値オフセット付き `RANGE` のオフセット値の種別（Issue #1890。`ORDER BY` キー型から一意に決まる）。
/// 束縛段（`bind_range_offset`）が型照合と強制変換を済ませ、`sql::window` が評価値をこの種別で
/// 解決済みオフセットへ変換する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RangeOffsetKind {
    /// 整数キー（`id` を含む）の整数オフセット。
    Int,
    /// `REAL`／`DOUBLE PRECISION` キーの浮動小数点オフセット。
    Float,
    /// `NUMERIC` キーの正確な小数オフセット。
    Numeric,
    /// 日付・日時キーの `INTERVAL` オフセット。
    Interval,
}

/// フレーム境界（オフセットは束縛済みの定数式）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum BoundFrameBound {
    UnboundedPreceding,
    Preceding(BoundFrameOffset),
    CurrentRow,
    Following(BoundFrameOffset),
    UnboundedFollowing,
}

/// フレームオフセット。裸の `NULL` は式層で束縛せず `Null` として運び、実行時に `22004` とする。
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum BoundFrameOffset {
    Null,
    Expr(crate::sql::udf_call::BoundExpr),
}

/// `LAG`／`LEAD` の束縛済み引数（SQL-64 (1)・Issue #1880）。評価（Issue #1881）は
/// `sql::window` が担い、本構造体は型検査済みの式と結果型（Describe の型 OID 公告元）を運ぶ。
/// 評価済みで、`bind_window_item` のゲートは撤去されている。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct BoundWindowOffsetArgs {
    pub(crate) value: BoundWindowValue,
    /// オフセット式（行ごとに評価する。整数型または裸の `NULL`。省略時は `None`＝既定の 1）。
    pub(crate) offset: Option<crate::sql::udf_call::BoundExpr>,
    /// 既定値式（値の型へ統一済み。省略時は `None`＝NULL）。
    pub(crate) default: Option<crate::sql::udf_call::BoundExpr>,
    /// 既定値が式層で束縛できない型（BOOLEAN・NUMERIC・UUID・ENUM 等）の裸の列のとき、その列の
    /// 位置と宣言型（型統一済み。この場合 `default` は `None`）。`sql::window` が宣言型で
    /// セル化する（統一後の型では行の格納表現と食い違いうるため、宣言型を併せて運ぶ）。
    pub(crate) default_column: Option<(usize, ColumnType)>,
    /// 既定値が裸の疑似列 `id` のとき `true`（この場合 `default` は `None`）。`sql::window` が
    /// 行 `id` を f64 経由にせず整数セルへ直接変換する（2^53 超の `id` を正確に保つ）。
    pub(crate) default_pseudo_id: bool,
    /// 統一後の結果列型（`window_result_type` が公告に使う）。
    pub(crate) result_type: Option<ColumnType>,
    /// 引数が疑似列 `id` を参照するか（セル評価経路 `CellWindowEvaluator` が拒否に使う）。
    pub(crate) uses_pseudo_id: bool,
}

impl BoundWindowOffsetArgs {
    /// 疑似列 `id` を参照するか。
    pub(crate) fn references_pseudo_id(&self) -> bool {
        self.uses_pseudo_id
    }

    /// 引数が参照するスカラー列を `mask` へ反映する（`sql::window::decode_tier_for_window` が
    /// 呼ぶ。取りこぼすとマスク外の列を NULL と誤判定するため全引数を走査する）。参照が
    /// 1 つでもあれば `true`。
    pub(crate) fn mark_referenced_columns(&self, mask: &mut [bool]) -> bool {
        let mut any = false;
        match &self.value {
            BoundWindowValue::Column { index, .. } => {
                if let Some(slot) = mask.get_mut(*index) {
                    *slot = true;
                }
                any = true;
            }
            BoundWindowValue::PseudoId => {}
            BoundWindowValue::Expr { bound, .. } => {
                any |= crate::sql::udf_call::mark_referenced_scalar_columns(bound, mask);
            }
        }
        for e in self.offset.iter().chain(self.default.iter()) {
            any |= crate::sql::udf_call::mark_referenced_scalar_columns(e, mask);
        }
        if let Some(slot) = self
            .default_column
            .as_ref()
            .and_then(|(i, _)| mask.get_mut(*i))
        {
            *slot = true;
            any = true;
        }
        any
    }

    /// 引数が埋め込みベクトルを参照するか。
    pub(crate) fn references_embedding(&self) -> bool {
        let value = match &self.value {
            BoundWindowValue::Column { .. } | BoundWindowValue::PseudoId => false,
            BoundWindowValue::Expr { bound, .. } => {
                crate::sql::udf_call::references_embedding(bound)
            }
        };
        value
            || self
                .offset
                .iter()
                .chain(self.default.iter())
                .any(crate::sql::udf_call::references_embedding)
    }
}

/// `LAG`／`LEAD` の値引数。裸の列は列の型を正確に保持し（NUMERIC・UUID 等も公告できる）、
/// それ以外は式として束縛する。
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum BoundWindowValue {
    Column {
        index: usize,
        ty: ColumnType,
    },
    Expr {
        bound: crate::sql::udf_call::BoundExpr,
        ty: crate::sql::udf_call::ExprType,
    },
    /// 裸の疑似列 `id`（BIGINT）。f64 を経由する式層ではなく行 `id` から整数セルを直接作る。
    PseudoId,
}

/// `LAG`／`LEAD` の値として運べない型（`VECTOR`・配列・`BYTEA`・`json`・`jsonb`。fail-closed）。
fn lag_lead_value_type_unsupported(ty: &ColumnType) -> bool {
    matches!(
        ty,
        ColumnType::Vector(_)
            | ColumnType::Array(_)
            | ColumnType::Bytea
            | ColumnType::Json
            | ColumnType::Jsonb
    )
}

/// 式が裸のスキーマ列参照ならその位置と列定義を返す（`LAG`／`LEAD` の宣言型判定用）。
fn bare_schema_column<'a>(
    expr: &Expr,
    schema: &'a TableSchema,
) -> Option<(usize, &'a crate::catalog::ColumnDef)> {
    match expr {
        Expr::Ident(name) => schema
            .columns
            .iter()
            .enumerate()
            .find(|(_, c)| &c.name == name),
        _ => None,
    }
}

/// 式が疑似列 `id` の裸の参照か（スキーマ列 `id` があればそちらが優先）。値・オフセット・
/// 既定値の型決定（[`lag_lead_declared_type`]）と `uses_pseudo_id` 判定が共有する唯一の判定。
/// テーブル修飾・別名は字句段で修飾子検査済みの `Expr::Ident("id")` へ正規化されている。
fn is_pseudo_id_ref(expr: &Expr, schema: &TableSchema) -> bool {
    matches!(expr, Expr::Ident(name) if name == "id")
        && schema.has_pseudo_id()
        && !schema.columns.iter().any(|c| c.name == "id")
}

/// `LAG`／`LEAD` の 1 引数（値・オフセット・既定値）の宣言型を決める唯一の写像。
/// スキーマ列は列の宣言型、疑似列 `id` は `BIGINT`、それ以外の式は式束縛の結果列型。
/// 式層が `id` を倍精度として束縛しても、公告型・統一型はこの写像に従う（オフセット側の
/// 整数判定も同じ写像）。束縛できない式は `None`（呼び出し側の本束縛がエラーを返す）。
fn lag_lead_declared_type(
    expr: &Expr,
    schema: &TableSchema,
    udfs: &crate::sql::udf_call::UdfRegistry,
    node_budget: &usize,
) -> Option<ColumnType> {
    if let Some((_, c)) = bare_schema_column(expr, schema) {
        return Some(c.ty.clone());
    }
    if is_pseudo_id_ref(expr, schema) {
        return Some(ColumnType::BigInt);
    }
    let mut scratch = *node_budget;
    crate::sql::udf_call::bind_projection_expr(expr, schema, udfs, &mut scratch)
        .ok()
        .and_then(|(_, _, col)| col)
}

/// 値・既定値の宣言型から最終の結果列型を決める。両方が宣言できれば [`unify_lag_lead_types`]
/// （例: `lag(id, 1, 0)` は `BIGINT`）、統一できない組（整数と倍精度の混在等）や片側不明は
/// `COALESCE` 束縛の結果列型 `fallback` を使う。
fn lag_lead_result_type(
    value: Option<&ColumnType>,
    default: Option<&ColumnType>,
    fallback: Option<ColumnType>,
) -> Option<ColumnType> {
    match (value, default) {
        (Some(v), Some(d)) => unify_lag_lead_types(v, d).or(fallback),
        _ => fallback,
    }
}

/// `LAG`／`LEAD` の値と既定値の宣言型を統一する（`COALESCE` と同じく文字列系同士・整数系同士は
/// 統一し、それ以外は同一型のみ許す）。統一できなければ `None`（呼び出し側が `42804`）。
fn unify_lag_lead_types(a: &ColumnType, b: &ColumnType) -> Option<ColumnType> {
    fn int_rank(t: &ColumnType) -> Option<u8> {
        match t {
            ColumnType::SmallInt => Some(1),
            ColumnType::Integer => Some(2),
            ColumnType::BigInt => Some(3),
            _ => None,
        }
    }
    match (a, b) {
        (ColumnType::Text | ColumnType::Varchar(_), ColumnType::Text | ColumnType::Varchar(_)) => {
            Some(ColumnType::Text)
        }
        // NUMERIC は精度・スケールだけが異なっても統一できる（`COALESCE` は typmod を消して
        // `ExprType::Numeric` で扱う）。整数部桁数・小数部桁数の大きい側を取り、全値を収める。
        (
            ColumnType::Numeric {
                precision: pa,
                scale: sa,
            },
            ColumnType::Numeric {
                precision: pb,
                scale: sb,
            },
        ) => {
            let scale = (*sa).max(*sb);
            let int_digits = pa.saturating_sub(*sa).max(pb.saturating_sub(*sb));
            // 上限（`MAX_PRECISION`）超過は catalog・行 codec が拒否する型になるため、
            // 無損失に統一できないものとして `None`（呼び出し側が fail-closed で `42804`）。
            let precision = int_digits.checked_add(scale)?;
            if precision > crate::numeric::MAX_PRECISION {
                return None;
            }
            Some(ColumnType::Numeric { precision, scale })
        }
        _ => match (int_rank(a), int_rank(b)) {
            (Some(x), Some(y)) => Some(if x >= y { a.clone() } else { b.clone() }),
            _ if a == b => Some(a.clone()),
            _ => None,
        },
    }
}

/// `LAG`／`LEAD` の引数（値・オフセット・既定値）を束縛し型を検査する（SQL-64 (1)・
/// Issue #1880。[`bind_window_item`] から呼ばれる）。オフセットは整数型か裸の `NULL`
/// （それ以外は `42804`）、値と既定値の型統一は `COALESCE` と同じ規則
/// （[`crate::sql::udf_call::bind_value_with_default`]）で行い、不一致は `42804`。
fn bind_window_offset_args(
    args: &crate::sql::allowlist::WindowOffsetArgs,
    schema: &TableSchema,
    udfs: &crate::sql::udf_call::UdfRegistry,
    node_budget: &mut usize,
) -> Result<BoundWindowOffsetArgs, SqlSurfaceError> {
    use crate::sql::udf_call::{
        bind_projection_expr, bind_value_with_default, BoundExpr, ExprType,
    };
    let uses_pseudo_id = {
        let mut idents = std::collections::HashSet::new();
        collect_expr_idents(&args.value, &mut idents);
        for e in args.offset.iter().chain(args.default.iter()) {
            collect_expr_idents(e, &mut idents);
        }
        idents.contains("id")
            && schema.has_pseudo_id()
            && !schema.columns.iter().any(|c| c.name == "id")
    };
    // 値・既定値の宣言型（疑似列 `id` は BIGINT。公告型を式層の倍精度にしない）。
    let value_decl = lag_lead_declared_type(&args.value, schema, udfs, node_budget);
    let default_decl = args
        .default
        .as_ref()
        .and_then(|d| lag_lead_declared_type(d, schema, udfs, node_budget));
    let unsupported = || {
        SqlSurfaceError::feature_not_supported(
            "this value type is not supported in window value functions",
        )
    };
    let offset = match &args.offset {
        None => None,
        Some(Expr::Null) => Some(BoundExpr::Null),
        // 裸の列は列の宣言型で判定する（式層は BOOLEAN 等の裸の列を束縛できず `22000` になるため）。
        // 疑似列 `id` は bigint として扱う（スキーマ列 `id` があればそちらが優先）。
        Some(e @ Expr::Ident(_)) if is_pseudo_id_ref(e, schema) => {
            let (bound, _ty, _col) = bind_projection_expr(e, schema, udfs, node_budget)?;
            Some(bound)
        }
        Some(Expr::Ident(name)) if schema.columns.iter().any(|c| &c.name == name) => {
            let column = schema.columns.iter().find(|c| &c.name == name);
            match column.map(|c| &c.ty) {
                Some(ColumnType::SmallInt | ColumnType::Integer | ColumnType::BigInt) => {
                    let (bound, _ty, _col) = bind_projection_expr(
                        &Expr::Ident(name.clone()),
                        schema,
                        udfs,
                        node_budget,
                    )?;
                    Some(bound)
                }
                _ => {
                    return Err(SqlSurfaceError::datatype_mismatch(
                        "window value function offset must be of integer type",
                    ))
                }
            }
        }
        Some(e) => {
            let (bound, _ty, col) = bind_projection_expr(e, schema, udfs, node_budget)?;
            match col {
                Some(ColumnType::SmallInt | ColumnType::Integer | ColumnType::BigInt) => {
                    Some(bound)
                }
                _ => {
                    return Err(SqlSurfaceError::datatype_mismatch(
                        "window value function offset must be of integer type",
                    ))
                }
            }
        }
    };
    let default_expr = match &args.default {
        None | Some(Expr::Null) => None,
        Some(e) => Some(e),
    };
    let null_default = matches!(&args.default, Some(Expr::Null)).then_some(BoundExpr::Null);

    if default_expr.is_none() && is_pseudo_id_ref(&args.value, schema) {
        return Ok(BoundWindowOffsetArgs {
            value: BoundWindowValue::PseudoId,
            offset,
            default: null_default,
            default_column: None,
            default_pseudo_id: false,
            result_type: Some(ColumnType::BigInt),
            uses_pseudo_id,
        });
    }
    let bare_column = match &args.value {
        Expr::Ident(name) => schema
            .columns
            .iter()
            .enumerate()
            .find(|(_, c)| &c.name == name),
        _ => None,
    };
    if let (Some((index, column)), None) = (bare_column, default_expr) {
        if lag_lead_value_type_unsupported(&column.ty) {
            return Err(unsupported());
        }
        return Ok(BoundWindowOffsetArgs {
            value: BoundWindowValue::Column {
                index,
                ty: column.ty.clone(),
            },
            offset,
            default: null_default,
            default_column: None,
            default_pseudo_id: false,
            result_type: Some(column.ty.clone()),
            uses_pseudo_id,
        });
    }
    let (value, default, ty, col) = match default_expr {
        Some(d) => {
            let default_bare = bare_schema_column(d, schema);
            // 値・既定値が運べない型の裸の列なら、式束縛へ入る前に `0A000`（fail-closed）。
            for (_, c) in bare_column.iter().chain(default_bare.iter()) {
                if lag_lead_value_type_unsupported(&c.ty) {
                    return Err(unsupported());
                }
            }
            // BIGINT の裸の列は f64 ベースの式層を通すと 2^53 超が範囲エラーになるため、
            // 式束縛へ落とさず宣言型・列位置でセル化する経路（下の `InvalidInput` 腕）へ回す。
            // 整数同士のときに限る（倍精度への昇格が要る組は従来の型統一へ回す）。
            let value_pseudo = is_pseudo_id_ref(&args.value, schema);
            let default_pseudo = is_pseudo_id_ref(d, schema);
            let is_int = |t: &Option<ColumnType>| {
                matches!(
                    t,
                    Some(ColumnType::SmallInt | ColumnType::Integer | ColumnType::BigInt)
                )
            };
            // 型なしの裸の `NULL` 値は相手（既定値）の宣言型に揃えて判定する。値と既定値の
            // 扱いを対称にし、`lag(NULL, 1, b)` でも BIGINT の既定値を f64 経由にしない。
            let value_null = matches!(&args.value, Expr::Null);
            let value_eff_decl = if value_null {
                &default_decl
            } else {
                &value_decl
            };
            let exact_int = (value_pseudo
                || default_pseudo
                || bare_column
                    .iter()
                    .chain(default_bare.iter())
                    .any(|(_, c)| matches!(c.ty, ColumnType::BigInt)))
                && is_int(value_eff_decl)
                && is_int(&default_decl);
            let bound = if exact_int {
                Err(SqlSurfaceError::InvalidInput {
                    detail: "LAG/LEAD BIGINT column is bound by declared type".to_string(),
                })
            } else {
                bind_value_with_default(&args.value, d, schema, udfs, node_budget)
            };
            match bound {
                Ok((v, d, ty, col)) => (
                    v,
                    Some(d),
                    ty,
                    lag_lead_result_type(value_decl.as_ref(), default_decl.as_ref(), col),
                ),
                // 式層が拒否する型（BOOLEAN・NUMERIC・UUID・ENUM 等）の裸の列は宣言型で
                // 型統一・不一致判定する（`COALESCE` 式束縛へ落とさない）。
                Err(SqlSurfaceError::InvalidInput { .. })
                    if bare_column.is_some()
                        || default_bare.is_some()
                        || value_pseudo
                        || default_pseudo
                        || value_null =>
                {
                    let mismatch = || {
                        SqlSurfaceError::datatype_mismatch(
                            "LAG/LEAD default value must have the same type as the value",
                        )
                    };
                    let (default_bound, default_column, default_ty) = match default_bare {
                        Some((index, c)) => (None, Some((index, c.ty.clone())), c.ty.clone()),
                        None if default_pseudo => (None, None, ColumnType::BigInt),
                        None => {
                            let (b, _ty, col) = bind_projection_expr(d, schema, udfs, node_budget)?;
                            let col = default_decl.clone().or(col).ok_or_else(mismatch)?;
                            if lag_lead_value_type_unsupported(&col) {
                                return Err(unsupported());
                            }
                            (Some(b), None, col)
                        }
                    };
                    let (value_bound, value_ty) = match bare_column {
                        Some((index, c)) => (
                            BoundWindowValue::Column {
                                index,
                                ty: c.ty.clone(),
                            },
                            c.ty.clone(),
                        ),
                        // 型なしの `NULL` は既定値の型に揃える（評価結果は常に NULL セル）。
                        None if value_null => (
                            BoundWindowValue::Expr {
                                bound: BoundExpr::Null,
                                ty: ExprType::Scalar,
                            },
                            default_ty.clone(),
                        ),
                        None if value_pseudo => (BoundWindowValue::PseudoId, ColumnType::BigInt),
                        None => {
                            let (b, ty, col) =
                                bind_projection_expr(&args.value, schema, udfs, node_budget)?;
                            let col = value_decl.clone().or(col).ok_or_else(unsupported)?;
                            if lag_lead_value_type_unsupported(&col)
                                || matches!(
                                    ty,
                                    ExprType::Vector
                                        | ExprType::Array
                                        | ExprType::Json
                                        | ExprType::JsonText
                                )
                            {
                                return Err(unsupported());
                            }
                            (BoundWindowValue::Expr { bound: b, ty }, col)
                        }
                    };
                    let unified =
                        unify_lag_lead_types(&value_ty, &default_ty).ok_or_else(mismatch)?;
                    return Ok(BoundWindowOffsetArgs {
                        value: value_bound,
                        offset,
                        default: default_bound,
                        default_column,
                        default_pseudo_id: default_pseudo,
                        result_type: Some(unified),
                        uses_pseudo_id,
                    });
                }
                Err(e) => return Err(e),
            }
        }
        None => {
            let (v, ty, col) = bind_projection_expr(&args.value, schema, udfs, node_budget)?;
            (v, null_default, ty, value_decl.clone().or(col))
        }
    };
    let type_ok = col
        .as_ref()
        .is_some_and(|c| !lag_lead_value_type_unsupported(c))
        && !matches!(
            ty,
            ExprType::Vector | ExprType::Array | ExprType::Json | ExprType::JsonText
        );
    if !type_ok {
        return Err(unsupported());
    }
    Ok(BoundWindowOffsetArgs {
        value: BoundWindowValue::Expr { bound: value, ty },
        offset,
        default,
        default_column: None,
        default_pseudo_id: false,
        result_type: col,
        uses_pseudo_id,
    })
}

/// `ntile(num_buckets)` の引数を束縛する（SQL-64 (4)・Issue #1884。[`bind_window_item`] から呼ばれる）。
/// 引数は整数系（SMALLINT／INTEGER／BIGINT）または裸の `NULL` のみ。`sql::window` は引数を
/// 「バケット数を確定する最初の行」でだけ読むため、値は [`BoundWindowOffsetArgs::value`] に載せ
/// （評価エラー `22xxx` が参照まで遅延する）、`offset`／`default` は使わない。整数でない型は
/// `42804`（PostgreSQL は `42883`。既知の差異）。
fn bind_ntile_args(
    args: &crate::sql::allowlist::WindowOffsetArgs,
    schema: &TableSchema,
    udfs: &crate::sql::udf_call::UdfRegistry,
    node_budget: &mut usize,
) -> Result<BoundWindowOffsetArgs, SqlSurfaceError> {
    use crate::sql::udf_call::{bind_projection_expr, BoundExpr, ExprType};
    let mismatch =
        || SqlSurfaceError::datatype_mismatch("argument of ntile must be of integer type");
    let mut idents = std::collections::HashSet::new();
    collect_expr_idents(&args.value, &mut idents);
    let uses_pseudo_id = idents.contains("id")
        && schema.has_pseudo_id()
        && !schema.columns.iter().any(|c| c.name == "id");
    let is_int = |t: &ColumnType| {
        matches!(
            t,
            ColumnType::SmallInt | ColumnType::Integer | ColumnType::BigInt
        )
    };
    let (value, result_type) = if matches!(&args.value, Expr::Null) {
        (
            BoundWindowValue::Expr {
                bound: BoundExpr::Null,
                ty: ExprType::Scalar,
            },
            ColumnType::Integer,
        )
    } else if is_pseudo_id_ref(&args.value, schema) {
        (BoundWindowValue::PseudoId, ColumnType::BigInt)
    } else if let Some((index, column)) = bare_schema_column(&args.value, schema) {
        if !is_int(&column.ty) {
            return Err(mismatch());
        }
        (
            BoundWindowValue::Column {
                index,
                ty: column.ty.clone(),
            },
            column.ty.clone(),
        )
    } else {
        let (bound, ty, col) = bind_projection_expr(&args.value, schema, udfs, node_budget)?;
        match col {
            Some(c) if is_int(&c) => (BoundWindowValue::Expr { bound, ty }, c),
            _ => return Err(mismatch()),
        }
    };
    Ok(BoundWindowOffsetArgs {
        value,
        offset: None,
        default: None,
        default_column: None,
        default_pseudo_id: false,
        result_type: Some(result_type),
        uses_pseudo_id,
    })
}

/// ウィンドウ `ORDER BY` の束縛済み 1 キー（キー参照・降順指定・NULL 位置。SQL-30・SQL-56）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct BoundWindowOrderKey {
    pub(crate) key: WindowKeyRef,
    pub(crate) descending: bool,
    pub(crate) nulls: NullPlacement,
}

/// ウィンドウ項目の `PARTITION BY`／`ORDER BY` キー 1 つの列名を `schema` と
/// 照合する（SQL-30・TASK-214）。受理する型は [`resolve_aggregate_input`] の
/// `MIN`/`MAX` 受理型と同じ全順序を持つ型（`TEXT`／`INTEGER`／`BIGINT`／
/// `REAL`／`DOUBLE PRECISION`／`BOOLEAN`／`DATE`／`TIMESTAMP`／`NUMERIC`／
/// `UUID`／疑似列 `id`）。正準等価・全順序を持たない `VECTOR`／`ARRAY`／
/// `JSON`／`JSONB`／`BYTEA`／`ENUM` は型不整合（`22000`）で拒否する
/// （SQL-25 の `DISTINCT(VECTOR)` 拒否・`resolve_count_distinct_input` の
/// `VECTOR`/`ARRAY`/`JSON` 拒否と同じ設計判断）。
fn resolve_window_key(name: &str, schema: &TableSchema) -> Result<WindowKeyRef, SqlSurfaceError> {
    if let Some((index, column)) = schema
        .columns
        .iter()
        .enumerate()
        .find(|(_, c)| c.name == name)
    {
        let kind = match &column.ty {
            ColumnType::Text | ColumnType::Varchar(_) => {
                // ウィンドウの PARTITION BY/ORDER BY は照合を運ばず既定のバイト列順で比較する
                // ため、非バイト列順の照合（ICU。Issue #2190）の列は `0A000` で拒否する。
                crate::sql::udf_call::require_wired_collation(column.collation)?;
                WindowKeyKind::Text
            }
            ColumnType::SmallInt | ColumnType::Integer => WindowKeyKind::Integer,
            ColumnType::BigInt => WindowKeyKind::BigInt,
            ColumnType::Real => WindowKeyKind::Real,
            ColumnType::Double => WindowKeyKind::Double,
            ColumnType::Boolean => WindowKeyKind::Boolean,
            ColumnType::Date => WindowKeyKind::Date,
            ColumnType::Timestamp => WindowKeyKind::Timestamp,
            ColumnType::Time => WindowKeyKind::Time,
            ColumnType::TimestampTz => WindowKeyKind::TimestampTz,
            ColumnType::Numeric { .. } => WindowKeyKind::Numeric,
            ColumnType::Uuid => WindowKeyKind::Uuid,
            ColumnType::Vector(_)
            | ColumnType::Array(_)
            | ColumnType::Bytea
            | ColumnType::Json
            | ColumnType::Jsonb
            | ColumnType::Bpchar(_)
            | ColumnType::Interval
            | ColumnType::Bit(_)
            | ColumnType::Oid
            | ColumnType::Reg(_)
            | ColumnType::HalfVec(_)
            | ColumnType::Int8Vec(_)
            | ColumnType::SparseVec(_)
            | ColumnType::Enum(_) => {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "column {name:?} cannot be used as a window PARTITION BY/ORDER BY key"
                )));
            }
        };
        return Ok(WindowKeyRef::Column { index, kind });
    }
    if name == "id" && schema.has_pseudo_id() {
        return Ok(WindowKeyRef::Id);
    }
    Err(SqlSurfaceError::undefined_column(name))
}

/// [`crate::sql::allowlist::WindowSelectItem`] を `schema`・UDF レジストリ `udfs`
/// と照合して [`BoundWindowItem`] へ束縛する（SQL-30・TASK-214、Issue #930）。
/// 集計引数の型検査（`TEXT` の `SUM`/`AVG` は `22000` 等）は
/// [`resolve_aggregate_input`] へ委譲し、集計 SELECT（`sql::aggregate`）と同じ
/// 規約を共有する（第 2 の型検査を作らない）。
fn bind_window_item(
    item: &crate::sql::allowlist::WindowSelectItem,
    schema: &TableSchema,
    udfs: &crate::sql::udf_call::UdfRegistry,
    node_budget: &mut usize,
) -> Result<BoundWindowItem, SqlSurfaceError> {
    use crate::sql::allowlist::{AggregateFunc, WindowFunc};

    let input = match &item.arg {
        None => None,
        Some(arg) => {
            let agg_func = match item.func {
                WindowFunc::Count => AggregateFunc::Count,
                WindowFunc::Sum => AggregateFunc::Sum,
                WindowFunc::Avg => AggregateFunc::Avg,
                WindowFunc::Min => AggregateFunc::Min,
                WindowFunc::Max => AggregateFunc::Max,
                // 構文層（`Parser::parse_window_item`）が順位関数に引数を
                // 持たせないため到達しない（防御的に内部バグとして扱う）。
                WindowFunc::RowNumber
                | WindowFunc::Rank
                | WindowFunc::DenseRank
                | WindowFunc::PercentRank
                | WindowFunc::CumeDist => {
                    return Err(SqlSurfaceError::Internal {
                        detail: "ranking window function unexpectedly carries an argument"
                            .to_string(),
                    });
                }
                // `LAG`／`LEAD` の引数は `offset_args` 経路で運び、`arg` は常に `None`。
                WindowFunc::Lag
                | WindowFunc::Lead
                | WindowFunc::FirstValue
                | WindowFunc::LastValue
                | WindowFunc::NthValue
                | WindowFunc::Ntile => {
                    return Err(SqlSurfaceError::Internal {
                        detail: "offset window function unexpectedly carries an aggregate argument"
                            .to_string(),
                    });
                }
            };
            let resolved = resolve_aggregate_input(
                agg_func,
                arg,
                schema,
                udfs,
                node_budget,
                item.aggregate_arith,
            )?;
            // 照合付きの MIN/MAX（ICU。Issue #2190）はウィンドウ累積器が照合を運ばないため拒否する。
            if matches!(resolved, AggregateInput::CollatedTextColumn { .. }) {
                return Err(SqlSurfaceError::FeatureNotSupported {
                    detail: "this collation is not supported in this expression".to_string(),
                });
            }
            // `sum(<VECTOR>) OVER (...)` は未対応（Issue #2038。ウィンドウ実行器が所有値の
            // ベクトル入力を持たないため fail-closed。SQL-64 との組み合わせは別課題）。
            if matches!(
                resolved,
                AggregateInput::VectorColumn { .. } | AggregateInput::VectorExpr { .. }
            ) {
                return Err(SqlSurfaceError::FeatureNotSupported {
                    detail: "VECTOR aggregates are not supported in window functions".to_string(),
                });
            }
            // INTERVAL 列のウィンドウ集計は未対応（Issue #1580。担当 Issue 未定の fail-closed）。
            if matches!(resolved, AggregateInput::IntervalColumn(_)) {
                return Err(SqlSurfaceError::FeatureNotSupported {
                    detail: "INTERVAL columns are not supported in window aggregates".to_string(),
                });
            }
            // Issue #1895: ウィンドウが受理する入力は列・`*`・式（`ScalarExpr`／`TypedExpr`）。
            // `string_agg`／`array_agg`／比較式／`GROUPING` はウィンドウ集計では生成されない
            // ため、到達したら束縛層の不整合として fail-closed に拒否する。
            if matches!(
                resolved,
                AggregateInput::StringAgg(_)
                    | AggregateInput::ArrayAgg(_)
                    | AggregateInput::BoolExpr { .. }
                    | AggregateInput::GroupingKeys(_)
            ) {
                return Err(SqlSurfaceError::Internal {
                    detail: "window aggregate resolved to an unsupported input kind".to_string(),
                });
            }
            Some(resolved)
        }
    };
    // 疑似列 `id` を式の中で参照するか（裸の `id` 引数は `IdU64` 専用経路なので対象外）。
    let input_uses_pseudo_id = match &item.arg {
        Some(crate::sql::allowlist::AggregateArg::Expr(e)) if !matches!(e, Expr::Ident(_)) => {
            let mut idents = std::collections::HashSet::new();
            collect_expr_idents(e, &mut idents);
            idents.contains("id")
                && schema.has_pseudo_id()
                && !schema.columns.iter().any(|c| c.name == "id")
        }
        _ => false,
    };

    let offset_args = match &item.offset_args {
        Some(args) if item.func == WindowFunc::Ntile => {
            Some(bind_ntile_args(args, schema, udfs, node_budget)?)
        }
        Some(args) if item.func.takes_value_args() => {
            Some(bind_window_offset_args(args, schema, udfs, node_budget)?)
        }
        _ => None,
    };

    let mut partition_by = Vec::with_capacity(item.partition_by.len());
    for name in &item.partition_by {
        partition_by.push(resolve_window_key(name, schema)?);
    }
    let mut order_by = Vec::with_capacity(item.order_by.len());
    for ob in &item.order_by {
        order_by.push(BoundWindowOrderKey {
            key: resolve_window_key(&ob.column, schema)?,
            descending: ob.descending,
            nulls: ob
                .nulls
                .unwrap_or_else(|| NullPlacement::pg_default(ob.descending)),
        });
    }

    let frame = bind_window_frame(item, udfs, schema, node_budget)?;

    let filter = bind_aggregate_filter(&item.filter, schema, udfs, node_budget)?;
    // 構文層が非集計関数の FILTER を 0A000 で止めるため到達しない不変条件（fail-closed）。
    if filter.is_some() && input.is_none() {
        return Err(SqlSurfaceError::Internal {
            detail: "window FILTER on a non-aggregate window function".to_string(),
        });
    }

    let name = item
        .alias
        .clone()
        .unwrap_or_else(|| item.func.default_alias().to_string());

    let bound = BoundWindowItem {
        position: item.position,
        func: item.func,
        input,
        offset_args,
        partition_by,
        order_by,
        frame,
        filter,
        input_uses_pseudo_id,
        name,
    };
    // `LAG`／`LEAD` は構文受理・束縛・型検査（Issue #1880）の後、評価（`sql::window`。
    // Issue #1881）へそのまま流す。運べない値型は束縛段で `0A000` に拒否済み。
    Ok(bound)
}

/// フレーム句のスキーマ非依存の意味検査（`RANGE` オフセットの `ORDER BY` キー数・`ORDER BY` の無い
/// `GROUPS`・オフセット式の変数。いずれも `42P20`／`42P10`）。[`bind_window_frame`] の先頭と、
/// `WINDOW` 句の定義（参照されない定義を含む。`sql::window_clause`）の検証
/// （`sql::allowlist::validate_window_spec_tokens`）の両方が呼び、検査を 1 箇所に保つ。
/// オフセットの型照合はキー型（スキーマ）が要るため束縛段だけが行う。
pub(crate) fn check_window_frame_shape(
    frame: &crate::sql::allowlist::WindowFrame,
    order_by_len: usize,
) -> Result<(), SqlSurfaceError> {
    use crate::sql::allowlist::WindowFrameMode;
    let offsets: Vec<&Expr> = [&frame.start, &frame.end]
        .into_iter()
        .filter_map(|b| b.offset())
        .collect();
    if frame.mode == WindowFrameMode::Range && !offsets.is_empty() && order_by_len != 1 {
        return Err(SqlSurfaceError::WindowingError {
            detail: "RANGE with offset PRECEDING/FOLLOWING requires exactly one ORDER BY column",
        });
    }
    if frame.mode == WindowFrameMode::Groups && order_by_len == 0 {
        return Err(SqlSurfaceError::WindowingError {
            detail: "GROUPS mode requires an ORDER BY clause",
        });
    }
    for e in &offsets {
        let mut idents = std::collections::HashSet::new();
        collect_expr_idents(e, &mut idents);
        if !idents.is_empty() {
            return Err(SqlSurfaceError::WindowFrameOffsetHasVariables {
                mode: frame.mode.as_str(),
            });
        }
    }
    Ok(())
}

/// ウィンドウのフレーム句を検証し、束縛済みフレームを返す（SQL-64 (2)・
/// Issue #1887／#1889／#1890。[`bind_window_item`] からキー解決の後に呼ばれる。`GROUPS` も
/// Issue #1891 で束縛済みフレームを返す）。PostgreSQL の
/// 解析段に合わせ、次の順で拒否する: `RANGE` オフセットの `ORDER BY` キー数（`42P20`）→
/// `ORDER BY` の無い `GROUPS`（`42P20`）→ オフセット式の変数（`42P10`。列は解決せず一律に拒否し、
/// ビューの非公開列か未知列かの存在情報を漏らさない）→ `ROWS`／`GROUPS` オフセットの型（`42804`）／
/// `RANGE` オフセットの型照合（キー型 × オフセット型。不一致は `0A000`）。PostgreSQL は型照合を
/// 変数検査より先に行うが、存在情報の秘匿のため識別子の拒否を先にする（既知の差異）。
fn bind_window_frame(
    item: &crate::sql::allowlist::WindowSelectItem,
    udfs: &crate::sql::udf_call::UdfRegistry,
    schema: &TableSchema,
    node_budget: &mut usize,
) -> Result<Option<BoundWindowFrame>, SqlSurfaceError> {
    use crate::sql::allowlist::{WindowFrameBound, WindowFrameMode};
    use crate::sql::udf_call::bind_projection_expr;
    let Some(frame) = &item.frame else {
        return Ok(None);
    };
    check_window_frame_shape(frame, item.order_by.len())?;
    if frame.mode == WindowFrameMode::Range {
        return bind_range_frame(item, frame, udfs, schema, node_budget).map(Some);
    }
    // 境界ごとに束縛する（検査順は開始 → 終了。オフセットの型検査は従来どおり）。
    let bind_bound = |b: &WindowFrameBound,
                      node_budget: &mut usize|
     -> Result<BoundFrameBound, SqlSurfaceError> {
        let mut offset = |e: &Expr| -> Result<BoundFrameOffset, SqlSurfaceError> {
            if matches!(e, Expr::Null) {
                return Ok(BoundFrameOffset::Null);
            }
            let (bound, _ty, col) = bind_projection_expr(e, schema, udfs, node_budget)?;
            if !matches!(
                col,
                Some(ColumnType::SmallInt | ColumnType::Integer | ColumnType::BigInt)
            ) {
                return Err(SqlSurfaceError::datatype_mismatch(
                    "window frame offset must be of integer type",
                ));
            }
            Ok(BoundFrameOffset::Expr(bound))
        };
        Ok(match b {
            WindowFrameBound::UnboundedPreceding => BoundFrameBound::UnboundedPreceding,
            WindowFrameBound::Preceding(e) => BoundFrameBound::Preceding(offset(e)?),
            WindowFrameBound::CurrentRow => BoundFrameBound::CurrentRow,
            WindowFrameBound::Following(e) => BoundFrameBound::Following(offset(e)?),
            WindowFrameBound::UnboundedFollowing => BoundFrameBound::UnboundedFollowing,
        })
    };
    let start = bind_bound(&frame.start, node_budget)?;
    let end = bind_bound(&frame.end, node_budget)?;
    Ok(Some(BoundWindowFrame {
        mode: frame.mode,
        start,
        end,
        exclusion: frame.exclusion,
        range_offset: None,
    }))
}

/// `RANGE` フレームを束縛する（SQL-64 (2)・Issue #1890。[`bind_window_frame`] からのみ呼ばれる）。
/// オフセットが無ければ（`UNBOUNDED`／`CURRENT ROW` だけ。`ORDER BY` なし・複数キーも可）型照合は不要。
/// オフセットがあれば `ORDER BY` の唯一のキー型でオフセット型を決め（[`bind_range_offset`]）、
/// 不一致は `0A000` で拒否する。
fn bind_range_frame(
    item: &crate::sql::allowlist::WindowSelectItem,
    frame: &crate::sql::allowlist::WindowFrame,
    udfs: &crate::sql::udf_call::UdfRegistry,
    schema: &TableSchema,
    node_budget: &mut usize,
) -> Result<BoundWindowFrame, SqlSurfaceError> {
    use crate::sql::allowlist::WindowFrameBound;
    let has_offset = frame.start.offset().is_some() || frame.end.offset().is_some();
    let mut range_offset = None;
    let key = match (has_offset, item.order_by.first()) {
        (true, Some(ob)) => Some(resolve_window_key(&ob.column, schema)?),
        _ => None,
    };
    let mut bind_bound = |b: &WindowFrameBound| -> Result<BoundFrameBound, SqlSurfaceError> {
        let mut offset = |e: &Expr| -> Result<BoundFrameOffset, SqlSurfaceError> {
            let key = key.ok_or_else(|| SqlSurfaceError::Internal {
                detail: "RANGE frame offset without an ORDER BY key".to_string(),
            })?;
            let (o, kind) = bind_range_offset(e, key, schema, udfs, node_budget)?;
            range_offset = Some(kind);
            Ok(o)
        };
        Ok(match b {
            WindowFrameBound::UnboundedPreceding => BoundFrameBound::UnboundedPreceding,
            WindowFrameBound::Preceding(e) => BoundFrameBound::Preceding(offset(e)?),
            WindowFrameBound::CurrentRow => BoundFrameBound::CurrentRow,
            WindowFrameBound::Following(e) => BoundFrameBound::Following(offset(e)?),
            WindowFrameBound::UnboundedFollowing => BoundFrameBound::UnboundedFollowing,
        })
    };
    let start = bind_bound(&frame.start)?;
    let end = bind_bound(&frame.end)?;
    Ok(BoundWindowFrame {
        mode: frame.mode,
        start,
        end,
        exclusion: frame.exclusion,
        range_offset,
    })
}

/// `RANGE` オフセット 1 つを `ORDER BY` キー型 `key` と照合して束縛する（Issue #1890。
/// [`bind_range_frame`] からのみ呼ばれる）。PostgreSQL 17 の in_range 照合に合わせ、受理は
/// 整数キー←整数、浮動小数点キー←整数・小数・浮動小数点、`NUMERIC` キー←整数・小数（浮動小数点は不可）、
/// 日付・日時キー←`INTERVAL`。型なし文字列リテラルはキー型の目標型へ `CAST` で強制変換する。
/// `TEXT`／`BOOLEAN`／`UUID` キーと型の不一致は固定文言の `0A000`（値・型名を含めない）。
/// 裸の `NULL` は照合を通り、実行開始時に `22004`（`sql::window::resolve_frames`）。
fn bind_range_offset(
    e: &Expr,
    key: WindowKeyRef,
    schema: &TableSchema,
    udfs: &crate::sql::udf_call::UdfRegistry,
    node_budget: &mut usize,
) -> Result<(BoundFrameOffset, RangeOffsetKind), SqlSurfaceError> {
    use crate::sql::cast::CastType;
    // 最上位が NUMERIC の式（`CAST(.. AS numeric)`）も束縛できる版を使う（オフセットは評価結果の
    // 値だけを使い、投影はしない）。
    use crate::sql::udf_call::{
        bind_aggregate_projection_expr_top as bind_projection_expr, ExprType,
    };
    let mismatch = || {
        SqlSurfaceError::feature_not_supported(
            "RANGE with offset PRECEDING/FOLLOWING is not supported for this column type and offset type",
        )
    };
    let (kind, string_cast) = match key {
        WindowKeyRef::Id => (RangeOffsetKind::Int, CastType::Int8),
        WindowKeyRef::Column { kind, .. } => match kind {
            WindowKeyKind::Integer => (RangeOffsetKind::Int, CastType::Int4),
            WindowKeyKind::BigInt => (RangeOffsetKind::Int, CastType::Int8),
            WindowKeyKind::Real | WindowKeyKind::Double => {
                (RangeOffsetKind::Float, CastType::Float8)
            }
            WindowKeyKind::Numeric => (RangeOffsetKind::Numeric, CastType::Numeric(None)),
            WindowKeyKind::Date
            | WindowKeyKind::Timestamp
            | WindowKeyKind::TimestampTz
            | WindowKeyKind::Time => (RangeOffsetKind::Interval, CastType::Interval),
            WindowKeyKind::Text | WindowKeyKind::Boolean | WindowKeyKind::Uuid => {
                return Err(mismatch());
            }
        },
    };
    if matches!(e, Expr::Null) {
        return Ok((BoundFrameOffset::Null, kind));
    }
    // 型なし文字列リテラルは目標型へ強制変換する（解析エラーは CAST 経路の既存コード）。
    if matches!(e, Expr::String(_)) {
        let wrapped = Expr::Cast {
            expr: Box::new(e.clone()),
            ty: string_cast,
        };
        let (bound, _, _) = bind_projection_expr(&wrapped, schema, udfs, node_budget)?;
        return Ok((BoundFrameOffset::Expr(bound), kind));
    }
    let (bound, ty, col) = bind_projection_expr(e, schema, udfs, node_budget)?;
    // 小数リテラル（整数形でない数値リテラル）は PostgreSQL では numeric。式層は double として
    // 運ぶため、未束縛の形で補正する。
    let is_decimal_literal = matches!(e, Expr::Number(raw) if !is_integer_literal_text(raw));
    let is_int = matches!(
        col,
        Some(ColumnType::SmallInt | ColumnType::Integer | ColumnType::BigInt)
    );
    let is_float = !is_decimal_literal
        && (matches!(col, Some(ColumnType::Real | ColumnType::Double))
            || (ty == ExprType::Scalar && !is_int && col.is_none()));
    let is_numeric = is_decimal_literal || ty == ExprType::Numeric;
    let is_interval = ty == ExprType::Interval;
    let ok = match kind {
        RangeOffsetKind::Int => is_int,
        RangeOffsetKind::Float => is_int || is_float || is_numeric,
        RangeOffsetKind::Numeric => is_int || is_numeric,
        RangeOffsetKind::Interval => is_interval,
    };
    if !ok {
        return Err(mismatch());
    }
    // NUMERIC キーは整数・小数リテラルを正確な NUMERIC へ変換して運ぶ（f64 を経由しない）。
    if kind == RangeOffsetKind::Numeric && ty != ExprType::Numeric {
        let wrapped = Expr::Cast {
            expr: Box::new(e.clone()),
            ty: CastType::Numeric(None),
        };
        let (bound, _, _) = bind_projection_expr(&wrapped, schema, udfs, node_budget)?;
        return Ok((BoundFrameOffset::Expr(bound), kind));
    }
    Ok((BoundFrameOffset::Expr(bound), kind))
}

/// 数値リテラルの生テキストが整数形（符号と数字のみ）か。
fn is_integer_literal_text(raw: &str) -> bool {
    let digits = raw.strip_prefix(['-', '+']).unwrap_or(raw);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

/// `where_predicates`（未束縛。`sql::allowlist::WherePredicate`）が参照する列名を
/// すべて `out` へ集める（SQL-30・TASK-214。WHERE がウィンドウ別名を参照する形の
/// 拒否判定でのみ使う）。`Or` の分岐へ再帰する（`sql::view::
/// check_predicate_columns_within` と同じ理由: 非公開の判定漏れを防ぐ）。
pub(crate) fn collect_where_predicate_idents(
    predicates: &[WherePredicate],
    out: &mut std::collections::HashSet<String>,
) {
    for pred in predicates {
        match pred {
            WherePredicate::Equality { column, .. }
            | WherePredicate::BoolEquality { column, .. }
            | WherePredicate::Compare { column, .. }
            // SQL-24（TASK-208 ポインタ）。
            | WherePredicate::InList { column, .. }
            | WherePredicate::Between { column, .. }
            | WherePredicate::IsNull { column, .. } => {
                out.insert(column.clone());
            }
            WherePredicate::BoolColumn { column } => {
                out.insert(column.clone());
            }
            // SQL-54（Issue #1781）: 左辺が裸の列なら列名、式なら式中の識別子を集める。
            WherePredicate::Prefix { lhs, .. } => match lhs.as_bare_column() {
                Some(column) => {
                    out.insert(column.to_string());
                }
                None => collect_expr_idents(lhs, out),
            },
            WherePredicate::PredicateCall { .. } => {}
            // Issue #927・SQL-29 (a)・TASK-213: `IN (SELECT ...)` の対象列
            // `column` は外側スコープの通常の列参照であり、`Equality` 等と
            // 同様にウィンドウ別名との衝突判定対象に含める必要がある。
            // `inner_tokens`（内側の生トークン列）は内側スコープの識別子で
            // あり、外側の WHERE 参照集合には含めない（未評価のまま保持
            // されるだけで、束縛前にここへ到達する時点ではまだ列参照として
            // 解決されていない。`sql::subquery::resolve_where_predicates` が
            // 束縛前に解決し具体的な `WherePredicate` へ書き換える契約）。
            WherePredicate::InSubquery { column, .. } => {
                out.insert(column.clone());
            }
            // `EXISTS (SELECT ...)` は外側の列を一切参照しない（内側は常に
            // 自分の FROM テーブルのスキーマのみで束縛される。
            // `sql::subquery` モジュールドキュメント参照）。
            WherePredicate::Exists { .. } => {}
            WherePredicate::ScalarSubqueryCompare { column, .. }
            | WherePredicate::QuantifiedSubqueryCompare { column, .. } => {
                out.insert(column.clone());
            }
            // 解決段が生成する内部専用の葉。疑似列 `id` は列参照（ウィンドウ別名
            // との衝突判定対象）として扱う。
            WherePredicate::IdCompare { .. } => {
                out.insert("id".to_string());
            }
            // 外側の列は構築時にインデックスへ解決済みで、識別子としては現れない。
            WherePredicate::CorrelatedExists(_) => {}
            WherePredicate::Expression(expr) => collect_expr_idents(expr, out),
            // 行値比較（#3255）: 全成分の列参照を集める（取りこぼすと別名衝突判定が fail-open になる）。
            WherePredicate::RowCompare { lhs, rhs, .. } => {
                for e in lhs.iter().chain(rhs.iter()) {
                    collect_expr_idents(e, out);
                }
            }
            // `NOT` は内側を再帰する（`sql::view::check_predicate_columns_within`
            // と同じ理由: 否定越しの列参照見落としを防ぐ）。
            WherePredicate::Not(inner) => {
                collect_where_predicate_idents(std::slice::from_ref(inner.as_ref()), out);
            }
            WherePredicate::Or(branches) => {
                for branch in branches {
                    collect_where_predicate_idents(branch, out);
                }
            }
        }
    }
}

/// [`Expr::Ident`] をすべて再帰的に集める（[`collect_where_predicate_idents`] の
/// 式項目向け実装。`sql::view::expr_columns_within` と同じ走査規則）。
pub(crate) fn collect_expr_idents(expr: &Expr, out: &mut std::collections::HashSet<String>) {
    match expr {
        // Issue #919・SQL-26: 文字列リテラルは列識別子を参照しない。
        Expr::Number(_) | Expr::String(_) => {}
        Expr::Ident(name) => {
            // 式の内側のスカラーサブクエリの内部名（Issue #1848）は列を参照しない（外側の相関列は
            // 解決済みの葉が自身のデコード対象として運ぶ）。
            if !crate::sql::allowlist::is_scalar_subquery_placeholder_name(name) {
                out.insert(name.clone());
            }
        }
        Expr::Call { args, .. } => {
            for arg in args {
                collect_expr_idents(arg, out);
            }
        }
        Expr::Binary { lhs, rhs, .. }
        | Expr::JsonAccess { lhs, rhs, .. }
        | Expr::VectorDistance { lhs, rhs, .. } => {
            collect_expr_idents(lhs, out);
            collect_expr_idents(rhs, out);
        }
        // `CASE`／`COALESCE`／`NULLIF`（対象ビヘイビア: SQL-26。Issue #921）は
        // 列参照を子に持ちうるため再帰的に集める（`sql::view::
        // expr_columns_within` と同じ走査規則）。`Expr::Null`・括弧なし値関数
        // （Issue #1586）は列参照を持たない。
        Expr::Null | Expr::ValueFunction { .. } => {}
        // 照合指定（TABLE-28・Issue #1609）は内側の式の列参照を集める。
        Expr::Collate { expr, .. } | Expr::Cast { expr, .. } => collect_expr_idents(expr, out),
        // 配列コンストラクタ・添字（TABLE-35・Issue #1602）は子の列参照を集める。
        Expr::ArrayConstructor(_) | Expr::Subscript { .. } | Expr::Quantified { .. } => {
            for c in expr.array_expr_children().into_iter().flatten() {
                collect_expr_idents(c, out);
            }
        }
        Expr::SqlJsonQuery(q) => {
            for c in q.children() {
                collect_expr_idents(c, out);
            }
        }
        Expr::Case {
            operand,
            whens,
            else_result,
        } => {
            if let Some(operand) = operand {
                collect_expr_idents(operand, out);
            }
            for (cond, result) in whens {
                collect_expr_idents(cond, out);
                collect_expr_idents(result, out);
            }
            if let Some(else_result) = else_result {
                collect_expr_idents(else_result, out);
            }
        }
        Expr::Coalesce(args) => {
            for arg in args {
                collect_expr_idents(arg, out);
            }
        }
        Expr::NullIf(lhs, rhs)
        | Expr::IsDistinctFrom { lhs, rhs, .. }
        | Expr::RegexMatch {
            lhs, pattern: rhs, ..
        } => {
            collect_expr_idents(lhs, out);
            collect_expr_idents(rhs, out);
        }
        // `DATE`／`TIMESTAMP` 型付きリテラル（対象ビヘイビア: SQL-26。
        // Issue #920）は列識別子を参照しない。
        Expr::DateLiteral(_)
        | Expr::TimestampLiteral(_)
        | Expr::IntervalLiteral(_)
        | Expr::TimeLiteral(_)
        | Expr::TimestampTzLiteral { .. } => {}
    }
}

/// `expr_filters` を束縛時に 1 回だけステップ列コンパイルする（Issue #353）。
/// [`bind_scan`]・[`BoundScan::new`] の双方が共有する（行ループでの再帰評価を
/// なくす契約は SQL テキスト経由・直接構築経由のいずれでも同一）。`pub(crate)`
/// なのは `core.rs::EngineCore::execute_bound_plan_search_in_session` が
/// `BoundStatement` を構造体リテラルで直接組み立てる際に共有するため
/// （Issue #945・NOSQL-14。第 2 のコンパイル経路を作らない）。
pub(crate) fn compile_expr_filter_programs(
    expr_filters: &[crate::sql::udf_call::BoundExpr],
) -> Vec<crate::sql::expr_program::ExprProgram> {
    expr_filters
        .iter()
        .map(crate::sql::expr_program::ExprProgram::compile)
        .collect()
}

/// [`crate::sql::allowlist::ValidatedScan`] を `schema`・UDF レジストリ `udfs` と
/// 照合して [`BoundScan`] へ束縛する（Issue #454・TASK-186・NOSQL-3 の公開 API）。
/// 投影・`WHERE` の意味論は検索 SELECT（[`bind_in_session`]）・集計 SELECT
/// （[`bind_aggregate`]）と共有する（[`bind_projection`]・[`bind_where_predicates`]）。
/// ランキング段（`ORDER BY`・`USING PLAN`）・取得モード（`USING MODE`）は関与しない
/// （[`crate::sql::allowlist::ValidatedScan`] が構造上持たないため）。
///
/// 公開 API は常に全値検証を行う（[`bind_aggregate`] と同じ方針。Prepared
/// Describe 専用の縮退経路は crate 内限定の [`bind_scan_with_dummy_flags`]）。
pub fn bind_scan(
    stmt: &crate::sql::allowlist::ValidatedScan,
    schema: &TableSchema,
    udfs: &crate::sql::udf_call::UdfRegistry,
) -> Result<BoundScan, SqlSurfaceError> {
    bind_scan_with_dummy_flags(
        stmt,
        schema,
        udfs,
        &[],
        &crate::result_limits::ResultLimits::default(),
    )
}

/// [`bind_scan`] の本体（crate 内限定。Issue #935・WIRE-12・TASK-217）。
/// `dummy_equality_flags` の契約・可視性の理由は
/// [`bind_aggregate_with_dummy_flags`] と同じ。
pub(crate) fn bind_scan_with_dummy_flags(
    stmt: &crate::sql::allowlist::ValidatedScan,
    schema: &TableSchema,
    udfs: &crate::sql::udf_call::UdfRegistry,
    dummy_equality_flags: &[bool],
    result_limits: &crate::result_limits::ResultLimits,
) -> Result<BoundScan, SqlSurfaceError> {
    // Issue #1352: 投影位置のスカラーサブクエリは `core.rs` の `Statement::Scan`
    // アームが解決・合流してから束縛へ渡す（解決済みの文は項目を空にして渡す）。
    // 解決を経ずに届いた場合（Describe 等）に投影列を黙って落とさないよう拒否する。
    if !stmt.scalar_subquery_items.is_empty() {
        return Err(SqlSurfaceError::unsupported(
            "scalar subquery in the SELECT list is not allowed in this context",
        ));
    }
    // Issue #1848: 式の内側のスカラーサブクエリも同じ理由で、`core.rs` が解決して葉を埋めてから束縛へ
    // 渡す。未解決のまま届いた場合（Describe 等）は黙って列・述語を落とさず拒否する（fail-closed）。
    let mut embedded_leaves = Vec::with_capacity(stmt.embedded_scalar_subqueries.len());
    for e in &stmt.embedded_scalar_subqueries {
        match &e.resolved {
            Some(leaf) => embedded_leaves.push(leaf.clone()),
            None => {
                return Err(SqlSurfaceError::unsupported(
                    "scalar subquery inside an expression is not allowed in this context",
                ))
            }
        }
    }
    // 束縛区間だけ葉の表を公開する（区間外では空。`sql::udf_call::bind_embedded_scalar_leaf` が参照）。
    let _embedded_guard = crate::sql::udf_call::EmbeddedScalarGuard::enter(embedded_leaves);
    let mut node_budget = crate::sql::udf_call::MAX_EXPR_NODES;

    let projection = bind_projection(stmt.projection(), schema, udfs, &mut node_budget)?;

    // SQL-30・TASK-214（Issue #930）: WHERE がウィンドウ項目の別名を参照する形
    // （`SELECT rn AS rn2, ROW_NUMBER() OVER () AS rn FROM t WHERE rn = 1`
    // 相当）は、ウィンドウ値が WHERE 評価より後（走査全体の完了後）に確定する
    // ため構造上評価できず `42601` で拒否する。ただし実在する同名スキーマ列が
    // あれば、既存の列参照として解釈する（ウィンドウ別名を優先しない）。
    if !stmt.window_items.is_empty() {
        let mut window_aliases: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for item in &stmt.window_items {
            let alias = item
                .alias
                .as_deref()
                .unwrap_or_else(|| item.func.default_alias());
            window_aliases.insert(alias);
        }
        // Issue #1189: 文全体の ORDER BY がウィンドウ別名を参照する形も同じ理由
        // （ウィンドウ値は base scan の並べ替えより後に確定する）で 42601。
        // 実在列・疑似列 `id` が同名なら列参照として解釈する。
        // 序数・式キーが混在すると `order_by` は空で `order_keys` が正本になるため、
        // 両方から素の列キー名を集めて検査する。
        let mut order_key_names: Vec<&str> =
            stmt.order_by().iter().map(|k| k.column.as_str()).collect();
        for key in &stmt.order_keys {
            if let crate::sql::allowlist::ScanOrderKey::Column { key: k, .. } = key {
                order_key_names.push(k.column.as_str());
            }
        }
        for name in order_key_names {
            if window_aliases.contains(name)
                && !(name == "id" && schema.has_pseudo_id())
                && !schema.columns.iter().any(|c| c.name == name)
            {
                return Err(SqlSurfaceError::unsupported(
                    "ORDER BY cannot reference a window function alias",
                ));
            }
        }
        let mut where_idents: std::collections::HashSet<String> = std::collections::HashSet::new();
        collect_where_predicate_idents(stmt.where_predicates(), &mut where_idents);
        for ident in &where_idents {
            if window_aliases.contains(ident.as_str())
                && !schema.columns.iter().any(|c| &c.name == ident)
            {
                return Err(SqlSurfaceError::unsupported(
                    "WHERE cannot reference a window function alias",
                ));
            }
        }
    }

    let (metadata_filters, expr_filters, _rls_predicate_present, or_filters) =
        bind_where_predicates(
            stmt.where_predicates(),
            schema,
            udfs,
            &mut node_budget,
            dummy_equality_flags,
        )?;

    // Issue #1796・SQL-34: `LIMIT` 省略・`LIMIT ALL` は範囲検証せず、結果行数上限 + 1 を
    // 取得上限にして実行段が超過を `54000` にする（明示 `LIMIT` の `22000` 契約は不変）。
    let (limit, result_cap) = if stmt.limit_implicit {
        let cap = result_limits.max_result_rows();
        let fetch = cap
            .checked_add(1)
            .ok_or_else(|| SqlSurfaceError::Internal {
                detail: "result row limit overflows the fetch bound".to_string(),
            })?;
        (fetch, Some(cap))
    } else {
        (
            validate_search_limit_with(stmt.limit(), result_limits)?,
            None,
        )
    };
    // Issue #916・SQL-25 (b)・TASK-209: `OFFSET` は `LIMIT` と同じ束縛段で検証する
    // （構文段の許可リストは値の上限を持たない生値のまま通すため）。
    let offset = validate_search_offset(stmt.offset())?;

    // Issue #915・SQL-25: スカラー ORDER BY の列名解決・比較規約の割り当て。
    // Issue #1188・SQL-26: 式キーを含む場合は `order_keys` が正本（`order_by` は空）。
    // 式のノード予算は `WHERE`・投影と同じ `node_budget` を共有する。
    // Issue #1540・SQL-42: SELECT リストの明示別名を参照するキーは先に解決する
    // （別名に当たらない文は従来と同一の束縛結果になる）。
    let raw_keys: Vec<std::borrow::Cow<'_, crate::sql::allowlist::ScanOrderKey>> =
        if stmt.order_keys.is_empty() {
            stmt.order_by()
                .iter()
                .map(|k| {
                    std::borrow::Cow::Owned(crate::sql::allowlist::ScanOrderKey::Column {
                        key: k.clone(),
                        nulls: None,
                    })
                })
                .collect()
        } else {
            stmt.order_keys
                .iter()
                .map(std::borrow::Cow::Borrowed)
                .collect()
        };
    let key_projection = hide_qualified_case_aliases(
        stmt.projection(),
        &stmt.qualified_order_names,
        &stmt.unaliased_case_items,
    );
    if let std::borrow::Cow::Owned(_) = &key_projection {
        let column_keys: Vec<&str> = raw_keys
            .iter()
            .filter_map(|k| match k.as_ref() {
                crate::sql::allowlist::ScanOrderKey::Column { key, .. } => {
                    Some(key.column.as_str())
                }
                _ => None,
            })
            .collect();
        reject_mixed_qualification(
            &column_keys,
            &stmt.qualified_order_names,
            &hidden_case_names(stmt.projection(), &key_projection),
        )?;
    }
    let resolved_keys = resolve_scan_order_aliases(
        &key_projection,
        &projection,
        raw_keys,
        &stmt.window_items,
        &stmt.physical_order_keys,
    )?;
    let (order_by, order_exprs) =
        bind_scan_order_keys(&resolved_keys, schema, udfs, &mut node_budget)?;
    // Issue #1597: ウィンドウ付き取得は式キーを持てない（行順をウィンドウ経路が別に計算する）
    // ため、jsonb キーは誤順序で成功させず明示的に拒否する。
    if !stmt.window_items.is_empty() && order_by.iter().any(|k| k.kind == OrderKind::Jsonb) {
        return Err(SqlSurfaceError::unsupported(
            "ORDER BY a jsonb value is not supported with window functions",
        ));
    }

    // Issue #3261: `SELECT DISTINCT ON` のグループ前置長の整合を束縛段でも確認する（多層防御。
    // 構文段が組み立てた実効 ORDER BY の先頭 `k` キーが ON キー）。実行器へ意味を運べない併用
    // （ウィンドウ・`WITH TIES`）と、グループ同一性の規則が未確定の INTERVAL キーは拒否する。
    if let Some(k) = stmt.distinct_on {
        if k == 0 || order_by.len() < k {
            return Err(SqlSurfaceError::Internal {
                detail: "DISTINCT ON prefix exceeds the ORDER BY keys".to_string(),
            });
        }
        if !stmt.window_items.is_empty() || stmt.with_ties {
            return Err(SqlSurfaceError::feature_not_supported(
                "SELECT DISTINCT ON cannot be combined with window functions or WITH TIES",
            ));
        }
        if order_by
            .iter()
            .take(k)
            .any(|key| key.kind == OrderKind::Interval)
        {
            return Err(SqlSurfaceError::feature_not_supported(
                "SELECT DISTINCT ON over an INTERVAL key is not supported",
            ));
        }
    }

    // Issue #353 と同じく、`expr_filters` を束縛時に 1 回だけステップ列コンパイル
    // する（行ループでの再帰評価をなくす）。
    let expr_filter_programs = compile_expr_filter_programs(&expr_filters);

    let mut windows = Vec::with_capacity(stmt.window_items.len());
    for item in &stmt.window_items {
        windows.push(bind_window_item(item, schema, udfs, &mut node_budget)?);
    }

    Ok(BoundScan {
        table: stmt.table_name().to_string(),
        projection,
        metadata_filters,
        expr_filters,
        expr_filter_programs,
        or_filters,
        limit,
        result_cap,
        order_by,
        offset,
        windows,
        order_exprs,
        ties_row_cap: if stmt.with_ties {
            Some(result_limits.max_result_rows())
        } else {
            None
        },
        keyset: None,
        distinct_on: stmt.distinct_on,
    })
}

/// `GROUP BY` 列名を `schema` と照合しグループキー（[`BoundOrderKey`]）へ解決する
/// （TASK-167・SQL-14。Issue #1185・SQL-25 (d) で `TEXT` 限定を外した）。
/// 実カラムを疑似列 `id` より優先して照合し（[`bind_scalar_order_by`] と同じ規則）、
/// 並べ替え不能な型（`VECTOR`・`ARRAY`・`BYTEA`・`JSON`／`JSONB`）は型不整合
/// `22000`、未知列は未定義列 `42703`（Issue #2332）で拒否する。SQL テキスト経由の [`bind_group_by_clause`] と直接構築経由の
/// [`BoundAggregate::new_grouped_by_columns`]（TASK-186・NOSQL-5）が共有する単一実装。
fn resolve_group_by_key(
    schema: &TableSchema,
    column: &str,
) -> Result<BoundOrderKey, SqlSurfaceError> {
    let reject = || {
        SqlSurfaceError::invalid_input(format!(
            "GROUP BY column {column:?} must reference an existing orderable column"
        ))
    };
    if let Some(index) = schema.columns.iter().position(|c| c.name == column) {
        let def = schema.columns.get(index).ok_or_else(reject)?;
        // INTERVAL は並べ替えできるが、グループ化は正規化等価（`1 mon` = `30 days`）の代表値の規則が
        // 未確定のため拒否のまま（Issue #1580。`resolve_order_kind` を呼ぶ前に明示的に拒否する）。
        if matches!(def.ty, ColumnType::Interval) {
            return Err(reject());
        }
        let kind = resolve_order_kind(&def.ty).ok_or_else(reject)?;
        let collation = crate::collation::Collation::effective(None, def.collation);
        collation.ensure_available()?;
        return Ok(BoundOrderKey {
            target: BoundOrderTarget::Column(index),
            kind,
            descending: false,
            nulls: NullPlacement::pg_default(false),
            collation,
        });
    }
    if column == "id" && schema.has_pseudo_id() {
        return Ok(BoundOrderKey {
            target: BoundOrderTarget::Id,
            kind: OrderKind::Id,
            descending: false,
            nulls: NullPlacement::pg_default(false),
            collation: crate::collation::Collation::DEFAULT,
        });
    }
    // スキーマ実列でも `id` でもない＝未定義列（Issue #2332: `42703`）。
    // 型が並べ替え不能な実列（VECTOR 等）の `22000` とは分類を分ける。
    Err(SqlSurfaceError::undefined_column(column))
}

/// `HAVING` が数値比較できる集計結果を指しているかを検証する（TASK-167・
/// SQL-14）。`COUNT(<TEXT 列>)` は結果が常に整数のため許可し、`MIN`/
/// `MAX(<TEXT 列>)`（結果が `Cell::Text`）のみ型不整合 `22000` として拒否する
/// （`AggregateFunc::Count` を除く `AggregateInput::TextColumn` 入力）。SQL
/// テキスト経由の [`bind_group_by_clause`] と直接構築経由の
/// [`BoundAggregate::new_grouped`]（TASK-186・NOSQL-5）が共有する単一実装。
/// `target_name` はエラー文言用（SQL 経由は `HAVING` 述語の識別子、直接構築
/// 経由は集計項目の実効名）。
///
/// Issue #892（D8）: `HAVING` は `f64` リテラルとの厳密な数値比較
/// （[`crate::sql::group_by::having_matches`]）しか行わないため、`NUMERIC`
/// 型の集計結果（`SUM`/`AVG`/`MIN`/`MAX(<NUMERIC 列>)`。`Cell::Numeric`）と
/// `DATE`/`TIMESTAMP` の `MIN`/`MAX`（`Cell::Date`/`Cell::Timestamp`）は
/// 黙って `false` へ縮退させず、`TEXT` と同じく型不整合 `22000` で拒否する
/// （`COUNT` はいずれの列型でも結果が `Cell::Integer` になるため対象外）。
/// `SUM(<BIGINT>)`（Issue #2271）と整数・`id` の `AVG`（Issue #2270。値ごとに scale が
/// 異なる `Cell::Numeric`）は [`crate::sql::group_by::having_matches`] が厳密比較に
/// 対応しているため対象に含めない。
pub(crate) fn check_having_target_is_numeric(
    item: &BoundAggregateItem,
    target_name: &str,
) -> Result<(), SqlSurfaceError> {
    use crate::sql::allowlist::AggregateFunc;

    let is_non_count = !matches!(item.func, AggregateFunc::Count);
    // `bool_and` 系の結果は boolean で、数値リテラルとの比較は意味を持たない（SQL-57・Issue #1805）。
    let is_bool_result = item.func.is_bool_agg();
    let is_unsupported = is_bool_result
        || is_non_count
            && matches!(
                item.input,
                AggregateInput::TextColumn(_)
                    | AggregateInput::CollatedTextColumn { .. }
                    | AggregateInput::NumericColumn { .. }
                    | AggregateInput::DateColumn(_)
                    | AggregateInput::TimestampColumn(_)
                    | AggregateInput::TimeColumn(_)
                    | AggregateInput::TimestampTzColumn(_)
                    | AggregateInput::IntervalColumn(_)
                    | AggregateInput::ArrayAgg(_)
                    // SQL-72 (4) 対象外: ベクトルの集計結果は数値比較できない（Issue #2038）。
                    | AggregateInput::VectorColumn { .. }
                    | AggregateInput::VectorExpr { .. }
            );
    if is_unsupported {
        return Err(SqlSurfaceError::invalid_input(format!(
            "HAVING target {target_name:?} is not a numerically comparable aggregate result"
        )));
    }
    Ok(())
}

/// `HAVING`／`ORDER BY` の対象名を [`OrderTarget`] へ解決する（TASK-167・SQL-14）。
/// SQL テキスト経由の [`bind_group_by_clause`] と、直接構築経由の
/// [`BoundAggregate::with_group_order_by`]（Issue #1198・NOSQL-15）が共有する
/// 単一実装。`key_names` は宣言順の `GROUP BY` 列名、`group_key_aliases` は
/// SELECT リスト側のキー別名（直接構築経路では空）。一致 0 件は未定義列 `42703`（Issue #2332。JOIN 経路のスカラー ORDER BY と分類を揃える）、複数一致
/// （重複した集計名・キー別名の重複・キーと集計項目の衝突）は `42702`
/// （Issue #1270・SQL-28／ERR-6。エコーするのは呼び出し元が識別子形状検査済みの名前のみ）。
fn resolve_group_reference<S: AsRef<str>>(
    key_names: &[S],
    group_key_aliases: &[(usize, String)],
    items: &[BoundAggregateItem],
    name: &str,
) -> Result<OrderTarget, SqlSurfaceError> {
    let mut key_matches: Vec<usize> = key_names
        .iter()
        .enumerate()
        .filter(|(_, c)| c.as_ref() == name)
        .map(|(idx, _)| idx)
        .collect();
    for (idx, alias) in group_key_aliases {
        if alias == name && !key_matches.contains(idx) {
            key_matches.push(*idx);
        }
    }
    let item_matches: Vec<usize> = items
        .iter()
        .enumerate()
        .filter(|(_, it)| it.name == name)
        .map(|(idx, _)| idx)
        .collect();
    match (key_matches.as_slice(), item_matches.as_slice()) {
        ([key_idx], []) => Ok(OrderTarget::GroupKey(*key_idx)),
        ([], [idx]) => {
            // 配列値には文レベルの比較規約が無い（`group_by::cmp_cell_values` は未定義の組を
            // 等値として扱うため、通すと並びが黙って崩れる）。束縛時に拒否する（SQL-57）。
            if items.get(*idx).is_some_and(is_unorderable_aggregate) {
                return Err(SqlSurfaceError::FeatureNotSupported {
                    detail:
                        "ORDER BY or HAVING on an array or vector aggregate result is not supported"
                            .to_string(),
                });
            }
            Ok(OrderTarget::Aggregate(*idx))
        }
        ([], []) => Err(SqlSurfaceError::undefined_column(name)),
        _ => Err(SqlSurfaceError::ambiguous_column(name)),
    }
}

/// `order_by`（利用者のキー列の後ろに ON キー `on_count` 個）を `DISTINCT ON` の実効キー列へ組み替え、
/// グループ前置長を返す。先頭一致しなければ `42P10`、実効キーが上限超なら `54000`。
fn apply_group_distinct_on(
    order_by: &mut Vec<BoundOrderBy>,
    on_count: usize,
    items: &[BoundAggregateItem],
    expr_sources: &[Expr],
) -> Result<usize, SqlSurfaceError> {
    #[derive(PartialEq)]
    enum Identity<'a> {
        Target(OrderTarget),
        Expr(&'a Expr),
    }
    let internal = || crate::sql::aggregate::accumulator_bug("DISTINCT ON key out of range");
    let identities = order_by
        .iter()
        .map(|k| match k.target {
            OrderTarget::Expr(i) => expr_sources.get(i).map(Identity::Expr).ok_or_else(internal),
            // 同じ集計（関数・入力・DISTINCT・FILTER）は出力名が違っても同じキー。
            OrderTarget::Aggregate(i) => {
                let item = items.get(i).ok_or_else(internal)?;
                let first = items.iter().position(|o| {
                    o.func == item.func
                        && o.input == item.input
                        && o.distinct == item.distinct
                        && o.filter == item.filter
                });
                Ok(Identity::Target(OrderTarget::Aggregate(first.unwrap_or(i))))
            }
            other => Ok(Identity::Target(other)),
        })
        .collect::<Result<Vec<_>, SqlSurfaceError>>()?;
    let split = order_by.len().checked_sub(on_count).ok_or_else(internal)?;
    let (sort_ids, on_ids) = identities.split_at_checked(split).ok_or_else(internal)?;
    crate::sql::distinct::check_prefix_keys(on_ids, sort_ids)?;
    let (plan, prefix) = crate::sql::distinct::effective_order_plan(on_ids, sort_ids);
    if plan.len() > crate::sql::allowlist::MAX_SCALAR_ORDER_KEYS {
        return Err(SqlSurfaceError::payload_too_large(
            "too many DISTINCT ON and ORDER BY expressions",
        ));
    }
    let effective = plan
        .iter()
        .map(|k| {
            let at = match k {
                crate::sql::distinct::EffectiveKey::Sort(i) => Some(*i),
                crate::sql::distinct::EffectiveKey::On(j) => split.checked_add(*j),
            };
            at.and_then(|i| order_by.get(i).copied())
                .ok_or_else(internal)
        })
        .collect::<Result<Vec<_>, _>>()?;
    *order_by = effective;
    Ok(prefix)
}

/// [`crate::sql::allowlist::GroupByClause`] を `schema`・束縛済み `items`（アキュムレータ
/// 一覧）と照合して [`BoundGroupBy`] へ束縛する（TASK-167・SQL-14。SQL-25 (d) で
/// 複数キーへ拡張）。`HAVING`/`ORDER BY` の対象名は SELECT リストの集計項目の
/// 実効名（`item.name`）、いずれかの `GROUP BY` 列名そのもの、または SELECT
/// リストでそのキーに付けた `group_key_aliases`（キー番号ごとの全エイリアス）
/// のいずれかに解決する（これらのエイリアスは SELECT リストの実効名であり
/// `ORDER BY` から参照できて然るべきため。同一
/// `GROUP BY` 列を複数回別名で射影できるため複数保持する）。複数キーに一致する識別子（例: 2 つのキーへ同じ
/// 別名を付けた場合）・キーと集計項目の双方に一致する識別子はいずれも曖昧
/// として `22000` で拒否する（§計画 3.2）。
#[allow(clippy::too_many_arguments)]
fn bind_group_by_clause(
    clause: &crate::sql::allowlist::GroupByClause,
    schema: &TableSchema,
    items: &[BoundAggregateItem],
    having_hidden: &[usize],
    double_items: &std::collections::BTreeMap<usize, usize>,
    group_key_aliases: &[(usize, String)],
    projection: &[ProjectionColumn],
    projection_exprs: &[(usize, &Expr, &[usize])],
    case_order_names: &[(&str, Option<usize>)],
    udfs: &crate::sql::udf_call::UdfRegistry,
    node_budget: &mut usize,
) -> Result<BoundGroupBy, SqlSurfaceError> {
    // GROUP BY 列は並べ替え可能な型の列か疑似列 `id` のみ許可する（VECTOR 等・
    // 未知列は `42703`、型不整合は `22000`。Issue #1185・SQL-25 (d)）。SQL テキスト経由・
    // 直接構築経由（[`BoundAggregate::new_grouped_by_columns`]・TASK-186・
    // NOSQL-5）が [`resolve_group_by_key`] を共有する。
    let mut keys = Vec::with_capacity(clause.columns.len());
    let mut key_exprs: Vec<BoundGroupKeyExpr> = Vec::with_capacity(clause.key_exprs.len());
    for column in &clause.columns {
        // Issue #1817・SQL-58: 予約内部名の位置は式キー。基表スキーマへ投影モード（整数除算等の
        // PostgreSQL の結果型の算術）で束縛する。行ビュー上の型は [`group_row_schema`] が結果列型から
        // 決め、SELECT／HAVING／ORDER BY の式との構造一致（Issue #1818）で参照される。
        if let Some(j) = crate::sql::allowlist::group_key_expr_placeholder_index(column) {
            let expr = clause.key_exprs.get(j).ok_or_else(|| {
                crate::sql::aggregate::accumulator_bug("GROUP BY expression key out of range")
            })?;
            let (bound, ty, result_ty) = crate::sql::udf_call::bind_projection_expr_json_ok(
                expr,
                schema,
                udfs,
                node_budget,
            )?;
            let kind = group_key_kind_for_expr_type(ty)?;
            keys.push(BoundOrderKey {
                target: BoundOrderTarget::Expr(key_exprs.len()),
                kind,
                descending: false,
                nulls: NullPlacement::pg_default(false),
                collation: crate::collation::Collation::DEFAULT,
            });
            key_exprs.push(BoundGroupKeyExpr {
                program: crate::sql::expr_program::ExprProgram::compile(&bound),
                source: bound,
                ty,
                result_ty,
            });
            continue;
        }
        keys.push(resolve_group_by_key(schema, column)?);
    }

    // Issue #1818・SQL-58: HAVING／ORDER BY の式と構造一致を取る正規化済み式キー。
    let key_exprs_norm: Vec<Expr> = clause
        .key_exprs
        .iter()
        .map(normalize_group_match_expr)
        .collect();

    // HAVING/ORDER BY の対象名解決: いずれかの `GROUP BY` 列名そのもの、その
    // キーの SELECT リストでの実効名（`group_key_aliases` のいずれか）、または
    // `items` のいずれか 1 つの実効名に一意に一致する識別子のみを受理する
    // （非存在は `22000`、曖昧は `42702`。Issue #1270）。
    let resolve_target = |name: &str| -> Result<OrderTarget, SqlSurfaceError> {
        match resolve_group_reference(&clause.columns, group_key_aliases, items, name) {
            // Issue #1819・#1818: キー・別名・集計項目のいずれにも解決できない識別子は集計の外の
            // 列参照。列があれば `42803`（`GROUP BY` なし・式キーのみの場合を含む）、無ければ `42703`。
            Err(SqlSurfaceError::UndefinedColumn { .. }) => {
                Err(ungrouped_column_error(schema, name))
            }
            other => other,
        }
    };

    // `HAVING`・`ORDER BY` 共用の解決: 集計呼び出しの内部名（Issue #1814・#1815・SQL-58）は
    // 隠し集計項目（または共有した SELECT リストの項目）へ、それ以外は `resolve_target` と同じ
    // 規則で解決する。両句の隠し集計は同一配列（`having_aggregates`）で添字空間を共有する。
    let resolve_having = |name: &str| -> Result<OrderTarget, SqlSurfaceError> {
        if let Some(j) = crate::sql::allowlist::aggregate_placeholder_index(name) {
            let idx = having_hidden.get(j).copied().ok_or_else(|| {
                crate::sql::aggregate::accumulator_bug("HAVING aggregate placeholder out of range")
            })?;
            if items.get(idx).is_some_and(is_unorderable_aggregate) {
                return Err(SqlSurfaceError::FeatureNotSupported {
                    detail:
                        "ORDER BY or HAVING on an array or vector aggregate result is not supported"
                            .to_string(),
                });
            }
            return Ok(OrderTarget::Aggregate(idx));
        }
        resolve_target(name)
    };

    // 式（`HAVING`・`ORDER BY`）が読む集計。整数の計算にしてよい式（[`is_integer_form`]）以外と、numeric を
    // 返す集計は、倍精度の項目を読む（Issue #4647）。
    let resolve_in_expr =
        |name: &str, integer_form: bool| -> Result<OrderTarget, SqlSurfaceError> {
            Ok(match resolve_having(name)? {
                OrderTarget::Aggregate(idx)
                    if !(integer_form
                        && items
                            .get(idx)
                            .is_some_and(|item| has_integer_result(item.func))) =>
                {
                    OrderTarget::Aggregate(double_items.get(&idx).copied().unwrap_or(idx))
                }
                target => target,
            })
        };

    let mut having = Vec::with_capacity(clause.having.len());
    for pred in &clause.having {
        let target = resolve_having(&pred.item_name)?;
        let item_index = match target {
            OrderTarget::Aggregate(idx) => idx,
            OrderTarget::GroupKey(_) | OrderTarget::Expr(_) => {
                // GROUP BY 列（TEXT）は数値比較の対象にならない（HAVING 右辺は
                // 常に数値リテラル）。列名一致でも `GroupKey` を指した場合は
                // 型不整合として拒否する。
                return Err(SqlSurfaceError::invalid_input(format!(
                    "HAVING cannot compare the GROUP BY key column {:?} to a numeric literal",
                    pred.item_name
                )));
            }
        };
        // HAVING が数値比較できる集計結果のみを許可する（[`resolve_group_by_key`]
        // と同じく直接構築経由と共有する [`check_having_target_is_numeric`]）。
        let bound_item = items
            .get(item_index)
            .ok_or_else(|| SqlSurfaceError::Internal {
                detail: "HAVING item_index resolved out of bounds".to_string(),
            })?;
        // 内部名は利用者に見せない（エラー文言には関数の既定名を使う）。
        let display_name =
            if crate::sql::allowlist::aggregate_placeholder_index(&pred.item_name).is_some() {
                bound_item.func.default_alias()
            } else {
                pred.item_name.as_str()
            };
        check_having_target_is_numeric(bound_item, display_name)?;
        having.push(BoundHaving {
            item_index,
            op: pred.op,
            literal: pred.literal,
        });
    }

    // Issue #1188・SQL-26: 式述語の `HAVING`・式キーの `ORDER BY` は「グループ出力行ビュー」
    // （`GROUP BY` キー列＋集計項目の結果を並べた合成スキーマ）に対して束縛する。式中の識別子は
    // 従来の `resolve_target` と同じ規則（キー名・キーの別名・集計項目名。未知は `22000`・曖昧は `42702`）で
    // 解決してから合成列名へ置換するため、`id` 等の疑似列やベースの列が黙って参照される
    // ことはない。
    let view_schema = group_row_schema(schema, &keys, &key_exprs, items, false);
    let precise_view_schema = group_row_schema(schema, &keys, &key_exprs, items, true);
    let is_opaque = |s: &TableSchema, column: usize| {
        s.columns
            .get(column)
            .is_some_and(|c| c.ty == EXPR_UNSUPPORTED_COLUMN_TYPE)
    };
    // 精密な行ビューが式で扱えない集計（疑似列 `id` の `sum`／`min`／`max`）を指すか。
    let is_loose_only = |target: OrderTarget| match target {
        OrderTarget::Aggregate(item) => {
            let column = keys.len().saturating_add(item);
            is_opaque(&precise_view_schema, column) && !is_opaque(&view_schema, column)
        }
        _ => false,
    };
    // `HAVING` の式の行ビュー: 型は精密にし、式で扱えない列は `view_schema` と同じにする。
    let mut having_view_schema = precise_view_schema.clone();
    for (column, def) in having_view_schema.columns.iter_mut().enumerate() {
        if is_opaque(&view_schema, column) {
            def.ty = EXPR_UNSUPPORTED_COLUMN_TYPE;
        }
    }
    let mut group_row_mask = vec![false; keys.len().saturating_add(items.len())];
    let mut having_exprs = Vec::with_capacity(clause.having_exprs.len());
    for pred in &clause.having_exprs {
        let loose_only = std::cell::Cell::new(false);
        // 整数で読むかは辺ごとに決める（投影に書いた同じ式と値をそろえる）。
        let bind_side = |side: &Expr| {
            let integer_form = is_integer_form(side);
            rewrite_group_row_idents(
                &substitute_group_key_exprs(side, &key_exprs_norm),
                &|name| {
                    let target = resolve_in_expr(name, integer_form)?;
                    loose_only.set(loose_only.get() || is_loose_only(target));
                    Ok(target)
                },
            )
        };
        let expr = Expr::Binary {
            op: pred.op,
            lhs: Box::new(bind_side(&pred.lhs)?),
            rhs: Box::new(bind_side(&pred.rhs)?),
        };
        // 整数の除算は整数のまま評価する（Issue #4647）。疑似列 `id` の集計を読む式は投影の `id` と同じく
        // f64 の束縛で受理を保ち、整数と宣言されていない UDF の結果を `%`・`mod`・`CAST` などで使う式は、
        // 集計の列の型で整数に見えるようになった結果を新しく受理しないよう、以前の束縛のままにする。
        let keeps_float = loose_only.get()
            || (crate::sql::udf_call::calls_non_integer_udf(&expr, udfs)
                && !crate::sql::udf_call::is_plain_arithmetic(&expr));
        let (view, arith) = if keeps_float {
            (&view_schema, crate::sql::udf_call::ExprArith::Float)
        } else {
            (&having_view_schema, crate::sql::udf_call::ExprArith::Typed)
        };
        let (bound, ty) =
            crate::sql::udf_call::bind_expr_with_arith(&expr, view, udfs, node_budget, arith)?;
        if ty != crate::sql::udf_call::ExprType::Bool {
            return Err(SqlSurfaceError::invalid_input(
                "HAVING expression must be a boolean comparison",
            ));
        }
        crate::sql::udf_call::mark_referenced_scalar_columns(&bound, &mut group_row_mask);
        having_exprs.push(crate::sql::expr_program::ExprProgram::compile(&bound));
    }

    if case_order_names
        .iter()
        .any(|(name, _)| clause.qualified_order_names.iter().any(|q| q == name))
    {
        let column_keys: Vec<&str> = clause
            .order_by
            .iter()
            .filter(|o| o.expr.is_none() && o.ordinal.is_none())
            .map(|o| o.target.as_str())
            .collect();
        let names: Vec<&str> = case_order_names.iter().map(|(name, _)| *name).collect();
        reject_mixed_qualification(&column_keys, &clause.qualified_order_names, &names)?;
    }
    // `clause.order_by` の長さは構文段が `MAX_SCALAR_ORDER_KEYS` 以下へ検査済み。
    let mut order_by = Vec::with_capacity(clause.order_by.len());
    let mut order_exprs = Vec::new();
    // 式キーの束縛前の形。`DISTINCT ON` と `ORDER BY` の同一性は添字ではなくこの形で比べる。
    let mut order_expr_sources: Vec<Expr> = Vec::new();
    for ob in &clause.order_by {
        let target = match (&ob.expr, ob.ordinal) {
            (None, ordinal) => {
                // `ELSE` から名前を得た出力は、入力列・キー名より先に同じ位置の序数キーとして扱う。
                let ordinal = match (
                    ordinal,
                    case_order_names.iter().find(|(n, _)| {
                        *n == ob.target && !clause.qualified_order_names.contains(&ob.target)
                    }),
                ) {
                    (None, Some((_, Some(position)))) => i64::try_from(*position).ok(),
                    (None, Some((_, None))) => {
                        return Err(SqlSurfaceError::ambiguous_column(&ob.target))
                    }
                    (ordinal, _) => ordinal,
                };
                let target = match ordinal {
                    None => resolve_having(&ob.target)?,
                    Some(position) => {
                        // SQL-56 (2)・Issue #1792: 序数は SELECT リストの出力列（`projection` の
                        // 宣言順）の位置。範囲外は `42P10`（文だけで決まり行内容に依存しない）。
                        let out_index = usize::try_from(position)
                            .ok()
                            .filter(|p| *p >= 1 && *p <= projection.len())
                            .map(|p| p - 1)
                            .ok_or(SqlSurfaceError::OrderByPositionNotInSelectList { position })?;
                        if let Some((_, expr, hidden)) =
                            projection_exprs.iter().find(|(pos, ..)| *pos == out_index)
                        {
                            // 集計式の項目（Issue #1541）は式キーと同じ経路で、式を行ビューへ
                            // 束縛し直して並べる（識別子は集計呼び出しの内部名・`GROUP BY` 列名のみ）。
                            let resolve_item =
                                |name: &str| -> Result<OrderTarget, SqlSurfaceError> {
                                    if let Some(j) =
                                        crate::sql::allowlist::aggregate_placeholder_index(name)
                                    {
                                        return hidden
                                            .get(j)
                                            .map(|idx| OrderTarget::Aggregate(*idx))
                                            .ok_or_else(|| {
                                                crate::sql::aggregate::accumulator_bug(
                                                    "aggregate placeholder out of range",
                                                )
                                            });
                                    }
                                    clause
                                    .columns
                                    .iter()
                                    .position(|c| c == name)
                                    .map(OrderTarget::GroupKey)
                                    .ok_or_else(|| {
                                        crate::sql::aggregate::accumulator_bug(
                                            "aggregate expression column does not match a GROUP BY column",
                                        )
                                    })
                                };
                            let rewritten = rewrite_group_row_idents(expr, &resolve_item)?;
                            // 投影側と同じ精密な行スキーマ・束縛（整数除算等を保つ）で評価し、
                            // 序数キーの順序を出力列の値と一致させる。
                            let (bound, ty, _) =
                                crate::sql::udf_call::bind_aggregate_projection_expr_top(
                                    &rewritten,
                                    &precise_view_schema,
                                    udfs,
                                    node_budget,
                                )?;
                            let kind = order_kind_for_expr_type(ty)?;
                            crate::sql::udf_call::mark_referenced_scalar_columns(
                                &bound,
                                &mut group_row_mask,
                            );
                            order_exprs.push((
                                crate::sql::expr_program::ExprProgram::compile(&bound),
                                kind,
                            ));
                            order_expr_sources.push(rewritten);
                            order_by.push(BoundOrderBy {
                                target: OrderTarget::Expr(order_exprs.len() - 1),
                                descending: ob.descending,
                                nulls: ob
                                    .nulls
                                    .unwrap_or_else(|| NullPlacement::pg_default(ob.descending)),
                            });
                            continue;
                        }
                        match projection.get(out_index) {
                            Some(ProjectionColumn::GroupKey { key_index, .. }) => {
                                OrderTarget::GroupKey(*key_index)
                            }
                            Some(ProjectionColumn::Aggregate { item_index, .. }) => {
                                OrderTarget::Aggregate(*item_index)
                            }
                            _ => {
                                return Err(SqlSurfaceError::Internal {
                                    detail: "ORDER BY position does not map to an output column"
                                        .to_string(),
                                });
                            }
                        }
                    }
                };
                // 集計結果（`Cell`）の ORDER BY は項目の照合を運ばずバイト列順で比較するため、
                // 非バイト列順の照合の MIN/MAX は `0A000` で拒否する（TABLE-28・Issue #2190）。
                if let OrderTarget::Aggregate(idx) = target {
                    // 位置指定（`ORDER BY 2`）は名前解決を経ないため、配列値の拒否はここでも行う
                    // （`resolve_group_reference` と同じ理由。SQL-57）。
                    if items.get(idx).is_some_and(is_unorderable_aggregate) {
                        return Err(SqlSurfaceError::FeatureNotSupported {
                            detail: "ORDER BY or HAVING on an array or vector aggregate result is not supported"
                                .to_string(),
                        });
                    }
                    if matches!(
                        items.get(idx).map(|item| &item.input),
                        Some(AggregateInput::CollatedTextColumn { .. })
                    ) {
                        return Err(SqlSurfaceError::FeatureNotSupported {
                            detail: "this collation is not supported in this expression"
                                .to_string(),
                        });
                    }
                }
                target
            }
            (Some(expr), _) => {
                let expr = &substitute_group_key_exprs(expr, &key_exprs_norm);
                // キー全体が式キーと構造一致する場合は、グループキーそのものでの並べ替えにする。
                if let Expr::Ident(name) = expr {
                    if crate::sql::allowlist::group_key_expr_placeholder_index(name).is_some() {
                        let target = resolve_having(name)?;
                        order_by.push(BoundOrderBy {
                            target,
                            descending: ob.descending,
                            nulls: ob
                                .nulls
                                .unwrap_or_else(|| NullPlacement::pg_default(ob.descending)),
                        });
                        continue;
                    }
                }
                let loose_only = std::cell::Cell::new(false);
                let integer_form = is_integer_form(expr);
                let rewritten = rewrite_group_row_idents(expr, &|name| {
                    let target = resolve_in_expr(name, integer_form)?;
                    loose_only.set(loose_only.get() || is_loose_only(target));
                    Ok(target)
                })?;
                // 序数キーと同じく投影と同じ束縛にし、整数の除算を整数のまま評価する。
                // `DISTINCT ON` の無い文が上の集計を読む場合だけ、f64 の束縛で受理を保つ。
                let (bound, ty) = if loose_only.get() && clause.distinct_on_keys == 0 {
                    crate::sql::udf_call::bind_expr_with_arith(
                        &rewritten,
                        &view_schema,
                        udfs,
                        node_budget,
                        crate::sql::udf_call::ExprArith::Float,
                    )?
                } else {
                    let (bound, ty, _) = crate::sql::udf_call::bind_aggregate_projection_expr_top(
                        &rewritten,
                        &precise_view_schema,
                        udfs,
                        node_budget,
                    )?;
                    (bound, ty)
                };
                let kind = order_kind_for_expr_type(ty)?;
                crate::sql::udf_call::mark_referenced_scalar_columns(&bound, &mut group_row_mask);
                order_exprs.push((crate::sql::expr_program::ExprProgram::compile(&bound), kind));
                order_expr_sources.push(rewritten);
                OrderTarget::Expr(order_exprs.len() - 1)
            }
        };
        order_by.push(BoundOrderBy {
            target,
            descending: ob.descending,
            nulls: ob
                .nulls
                .unwrap_or_else(|| NullPlacement::pg_default(ob.descending)),
        });
    }

    let distinct_prefix = match clause.distinct_on_keys {
        0 => None,
        on_count => Some(apply_group_distinct_on(
            &mut order_by,
            on_count,
            items,
            &order_expr_sources,
        )?),
    };
    // `INTERVAL` はグループ同一性の規則が未確定のため、実効の ON キー（先頭 `prefix` 個）の結果型で
    // 拒否する。別名・序数・式・集計のどの書き方も解決後のここを通る。
    for key in order_by.iter().take(distinct_prefix.unwrap_or(0)) {
        let is_interval = match key.target {
            OrderTarget::GroupKey(i) => keys.get(i).is_some_and(|k| k.kind == OrderKind::Interval),
            OrderTarget::Expr(i) => order_exprs
                .get(i)
                .is_some_and(|(_, kind)| *kind == OrderKind::Interval),
            OrderTarget::Aggregate(i) => items.get(i).is_some_and(|item| {
                matches!(
                    crate::sql::aggregate::aggregate_result_type(item.func, &item.input),
                    Some(ColumnType::Interval)
                )
            }),
        };
        if is_interval {
            return Err(SqlSurfaceError::feature_not_supported(
                "SELECT DISTINCT ON over an INTERVAL key is not supported",
            ));
        }
    }

    let limit = match clause.limit {
        None => None,
        Some(raw) => {
            let limit = usize::try_from(raw).map_err(|_| {
                SqlSurfaceError::invalid_input(format!("malformed LIMIT value: {raw}"))
            })?;
            if limit == 0 || limit > crate::sql::group_by::MAX_GROUPS {
                return Err(SqlSurfaceError::invalid_input(format!(
                    "LIMIT {limit} out of range (must be 1..={})",
                    crate::sql::group_by::MAX_GROUPS
                )));
            }
            Some(limit)
        }
    };

    // Issue #916・SQL-25 (b)・TASK-209: `OFFSET` は `LIMIT` を伴う場合のみ構文段が
    // 受理する（`allowlist::parse_aggregate_shape`）ため、`clause.offset` は
    // `limit.is_none()` のとき常に `0`。`MAX_SEARCH_K` を上限に用いる理由は
    // `validate_search_offset` のドキュメント参照（`MAX_GROUPS`〔グループ数上限〕
    // とは別軸の「可視かつ WHERE 一致の行数」に対する上限）。
    let offset = validate_search_offset(clause.offset)?;

    // 式を持たない文は直接構築経路（`new_grouped`）と同じ空マスクにそろえる。
    if having_exprs.is_empty() && order_exprs.is_empty() {
        group_row_mask.clear();
    }
    // Issue #1822・SQL-59: 展開後のセット列の添字が `keys` の範囲内であることを多層防御で確認する
    // （構文段が保証する不変条件。破れていれば内部不整合として拒否する）。
    let grouping_sets = clause.grouping_sets.clone();
    if let Some(sets) = &grouping_sets {
        let key_count = keys.len();
        if sets.iter().flatten().any(|&i| i >= key_count) {
            return Err(crate::sql::aggregate::accumulator_bug(
                "grouping set index out of bounds",
            ));
        }
    }
    Ok(BoundGroupBy {
        keys,
        key_exprs,
        having,
        having_exprs,
        order_exprs,
        group_row_mask,
        order_by,
        limit,
        with_ties: clause.with_ties,
        distinct_prefix,
        offset,
        result_cap: None,
        grouping_sets,
    })
}

/// 式（`HAVING`／`ORDER BY`）内で扱えない集計結果型を表す番兵の列型（`BYTEA`）。
/// 式束縛が「式内で使えない列」として `22000` で拒否するため、`NUMERIC` 結果（`SUM(BIGINT)`・
/// `AVG(NUMERIC)` 等）や型を決められない組み合わせをこの値で表現する（fail-closed）。
const EXPR_UNSUPPORTED_COLUMN_TYPE: ColumnType = ColumnType::Bytea;

/// 集計項目の結果セルに対応する静的な列型（Issue #1188。グループ出力行ビューの合成列型）。
/// 実行時のセル variant（`Accumulator::finish`）と対応させる: `COUNT`・`id` 系は
/// `Cell::Integer(u64)`／整数列は `Cell::SignedInteger` → `BIGINT`、浮動小数・`AVG` は
/// `Cell::Float` → `DOUBLE`、`TEXT`／`DATE`／`TIMESTAMP` の `MIN`/`MAX` は同名型。式中で扱えない
/// 結果型（`NUMERIC` 等）は `BYTEA`（束縛が「式内で使えない列」として `22000` で拒否する）へ倒す。
fn aggregate_result_column_type(item: &BoundAggregateItem) -> ColumnType {
    use crate::sql::allowlist::AggregateFunc;
    // 式引数（Issue #4647）。numeric を返す集計は、式から読むときに倍精度の項目へ差し替える
    // （[`expression_item`]）ため、ここへは整数か倍精度だけが来る。
    if matches!(item.input, AggregateInput::ScalarExpr { .. }) {
        return match crate::sql::aggregate::aggregate_result_type(item.func, &item.input) {
            Some(ColumnType::SmallInt | ColumnType::Integer | ColumnType::BigInt) => {
                ColumnType::BigInt
            }
            Some(ColumnType::Double) => ColumnType::Double,
            _ => EXPR_UNSUPPORTED_COLUMN_TYPE,
        };
    }
    match item.func {
        AggregateFunc::Count => ColumnType::BigInt,
        AggregateFunc::StringAgg => ColumnType::Text,
        // Issue #1823: セルは `Cell::SignedInteger`（`MIN(integer)` と同じ）。
        AggregateFunc::Grouping => ColumnType::BigInt,
        AggregateFunc::BoolAnd | AggregateFunc::BoolOr | AggregateFunc::Every => {
            ColumnType::Boolean
        }
        // 配列は式中の列として扱えない（`array_agg(x) || ...` などは `22000`。SQL-57）。
        AggregateFunc::ArrayAgg | AggregateFunc::JsonAgg | AggregateFunc::JsonbAgg => {
            EXPR_UNSUPPORTED_COLUMN_TYPE
        }
        // 分散系（SQL-57・Issue #1803）: numeric 結果（整数系・`id`・numeric 列）は式内で扱えない列、
        // 浮動小数列の入力は double 結果。
        AggregateFunc::Variance
        | AggregateFunc::VarPop
        | AggregateFunc::VarSamp
        | AggregateFunc::Stddev
        | AggregateFunc::StddevPop
        | AggregateFunc::StddevSamp => match item.input {
            AggregateInput::RealColumn(_) | AggregateInput::DoubleColumn(_) => ColumnType::Double,
            _ => EXPR_UNSUPPORTED_COLUMN_TYPE,
        },
        AggregateFunc::Avg => match item.input {
            // Issue #2270（TABLE-13）: 整数・`id` の AVG も `Cell::Numeric` を返すため、
            // 式内では扱えない列として `22000` で拒否する（numeric 算術は別 Issue）。
            AggregateInput::NumericColumn { .. }
            | AggregateInput::IdU64
            | AggregateInput::IntegerColumn(_)
            | AggregateInput::SmallIntColumn(_)
            | AggregateInput::BigIntColumn(_)
            | AggregateInput::IntervalColumn(_) => EXPR_UNSUPPORTED_COLUMN_TYPE,
            _ => ColumnType::Double,
        },
        AggregateFunc::Sum | AggregateFunc::Min | AggregateFunc::Max => match &item.input {
            // Issue #2271（TABLE-13）: `SUM(BIGINT)` は `Cell::Numeric` を返すため、
            // 式内では扱えない列（`BYTEA`）として `22000` で拒否する。
            AggregateInput::BigIntColumn(_) if matches!(item.func, AggregateFunc::Sum) => {
                EXPR_UNSUPPORTED_COLUMN_TYPE
            }
            AggregateInput::IdU64
            | AggregateInput::IntegerColumn(_)
            | AggregateInput::SmallIntColumn(_)
            | AggregateInput::BigIntColumn(_) => ColumnType::BigInt,
            AggregateInput::RealColumn(_) | AggregateInput::DoubleColumn(_) => ColumnType::Double,
            AggregateInput::TextColumn(_) | AggregateInput::CollatedTextColumn { .. } => {
                ColumnType::Text
            }
            AggregateInput::DateColumn(_) => ColumnType::Date,
            AggregateInput::TimestampColumn(_) => ColumnType::Timestamp,
            AggregateInput::TimeColumn(_) => ColumnType::Time,
            AggregateInput::TimestampTzColumn(_) => ColumnType::TimestampTz,
            // SQL-57・Issue #1809: 非スカラー式の `MIN`/`MAX` は式の型が結果型。
            AggregateInput::TypedExpr { ty, .. } => {
                crate::sql::aggregate::typed_expr_column_type(*ty)
                    .unwrap_or(EXPR_UNSUPPORTED_COLUMN_TYPE)
            }
            // Issue #2038: `sum(vector)` の結果は式内で扱えない列（ベクトル演算は SQL-72 (4) 対象外）。
            AggregateInput::VectorColumn { .. } | AggregateInput::VectorExpr { .. } => {
                EXPR_UNSUPPORTED_COLUMN_TYPE
            }
            _ => EXPR_UNSUPPORTED_COLUMN_TYPE,
        },
    }
}

/// 配列・ベクトル値を返す集計項目か（`ORDER BY`／`HAVING`／式の被演算子にできない結果。
/// SQL-57・SQL-72 (4) の範囲外。`group_by::cmp_cell_values` は未定義の組を等値として扱うため、
/// 通すと並びが黙って崩れる。束縛時に拒否する。Issue #2038）。
fn is_unorderable_aggregate(item: &BoundAggregateItem) -> bool {
    item.func.uses_array_agg_state()
        || matches!(
            item.input,
            AggregateInput::VectorColumn { .. } | AggregateInput::VectorExpr { .. }
        )
}

/// 投影式（Issue #1541）が参照する行ビューの集計列型。実セルの型と 1 対 1 の
/// [`crate::sql::aggregate::aggregate_result_type`] をそのまま使う。`NUMERIC` を返す集計
/// （`sum(bigint)`・整数の `avg`・NUMERIC 列の `sum/avg/min/max` 等。実セルは `Cell::Numeric`）は
/// `NUMERIC` のまま渡し、式側は [`crate::sql::udf_call::BuiltinFn::NumericArith`] で正確に計算する
/// （Issue #1812。`f64` で黙って近似しない）。実セルが整数になりうる疑似列 `id` の
/// `SUM/MIN/MAX` と型を決められない組み合わせは `BYTEA` にし、束縛が「式で使えない列」として
/// `22000` で拒否する（fail-closed）。
fn projection_row_column_type(item: &BoundAggregateItem) -> ColumnType {
    match crate::sql::aggregate::aggregate_result_type(item.func, &item.input) {
        Some(ColumnType::Numeric { .. })
            if matches!(item.input, AggregateInput::IdU64)
                && !matches!(item.func, crate::sql::allowlist::AggregateFunc::Avg) =>
        {
            ColumnType::Bytea
        }
        Some(ty @ ColumnType::Numeric { .. }) => ty,
        // Issue #2038: `sum(vector)` の結果列を VECTOR 型のまま行ビューへ渡すと、式側が行の
        // 埋め込み（`VectorRef`）へ束縛してしまうため、番兵（`BYTEA`）にして `22000` で拒否する。
        Some(ColumnType::Vector(_)) => ColumnType::Bytea,
        None => ColumnType::Bytea,
        Some(ty) => ty,
    }
}

/// 式キーの出力セルに対応する静的な列型（Issue #1818）。結果列型が公告されていればそれを、
/// 無ければ式の静的型の既定写像を使う。実セルは `sql::group_by::group_key_expr_cell` が同じ型で作る。
fn group_key_expr_column_type(key_expr: &BoundGroupKeyExpr) -> Option<ColumnType> {
    use crate::sql::udf_call::ExprType;
    key_expr.result_ty.clone().or(match key_expr.ty {
        ExprType::Scalar => Some(ColumnType::Double),
        ExprType::Text => Some(ColumnType::Text),
        ExprType::Bool => Some(ColumnType::Boolean),
        ExprType::Date => Some(ColumnType::Date),
        ExprType::Timestamp => Some(ColumnType::Timestamp),
        ExprType::Time => Some(ColumnType::Time),
        ExprType::TimestampTz => Some(ColumnType::TimestampTz),
        _ => None,
    })
}

/// グループ出力行ビューの合成スキーマ（Issue #1188・SQL-26）。列は `GROUP BY` キー
/// （`__gk<i>`）→ 集計項目（`__ga<j>`）の順で、`HAVING`／`ORDER BY` の式束縛
/// （[`crate::sql::udf_call::bind_expr`]）と実行時の行スカラービュー
/// （`sql::group_by`）が同じ添字系列を共有する。キー列の型は実列型を正規化して使う
/// （`INTEGER`→`BIGINT`・`REAL`→`DOUBLE`・`ENUM`→`TEXT`〔セルがラベル文字列のため〕、疑似列
/// `id`→`BIGINT`）ため、非 `TEXT` キー（Issue #1185）にもそのまま追従する。
fn group_row_schema(
    schema: &TableSchema,
    keys: &[BoundOrderKey],
    key_exprs: &[BoundGroupKeyExpr],
    items: &[BoundAggregateItem],
    precise: bool,
) -> TableSchema {
    let mut columns = Vec::with_capacity(keys.len().saturating_add(items.len()));
    for (i, key) in keys.iter().enumerate() {
        let ty = match key.target {
            BoundOrderTarget::Column(index) => match schema.columns.get(index).map(|c| &c.ty) {
                // `precise`（投影式。Issue #1541）は整数・単精度の列型を保ち、PostgreSQL と
                // 同じ結果型の算術（`g + 1` → int4 等）を得る。
                Some(ColumnType::Integer | ColumnType::BigInt) if !precise => ColumnType::BigInt,
                Some(ColumnType::Real | ColumnType::Double) if !precise => ColumnType::Double,
                Some(ColumnType::Enum(_)) => ColumnType::Text,
                Some(other) => other.clone(),
                None => ColumnType::Bytea,
            },
            BoundOrderTarget::Id => ColumnType::BigInt,
            // Issue #1818・SQL-58: 式キーの列型は束縛時に確定した結果型。公告できない型は
            // `BYTEA` 番兵のままにして、参照した式束縛を `22000` で fail-closed にする。
            BoundOrderTarget::Expr(j) => {
                match key_exprs.get(j).and_then(group_key_expr_column_type) {
                    Some(ColumnType::Integer | ColumnType::SmallInt) if !precise => {
                        ColumnType::BigInt
                    }
                    Some(ColumnType::Real) if !precise => ColumnType::Double,
                    Some(other) => other,
                    None => ColumnType::Bytea,
                }
            }
        };
        let mut def = ColumnDef::new(format!("__gk{i}"), ty, true);
        // グループキーの照合を行ビューの列へ運ぶ。非バイト列順（ICU。Issue #2190）の照合の
        // キーを式で消費する形は、式束縛の照合ガードが `0A000` で拒否する。
        if !key.collation.is_byte_order() {
            def.collation = Some(key.collation);
        }
        columns.push(def);
    }
    for (j, item) in items.iter().enumerate() {
        let ty = if precise {
            projection_row_column_type(item)
        } else {
            aggregate_result_column_type(item)
        };
        let mut def = ColumnDef::new(format!("__ga{j}"), ty, true);
        // 照合付きの MIN/MAX の結果列も照合を運ぶ（同上）。
        if let AggregateInput::CollatedTextColumn { collation, .. } = &item.input {
            def.collation = Some(*collation);
        }
        columns.push(def);
    }
    TableSchema::new("__group_row", columns)
}

/// 整数の式引数の集計が整数を返す関数か（Issue #4647）。ほかの関数（`avg`・分散系）は numeric を返す。
/// 集計の結果を読む式の中で、numeric は使える演算が限られ、桁あふれもするため、式からは倍精度で読む。
fn has_integer_result(func: crate::sql::allowlist::AggregateFunc) -> bool {
    use crate::sql::allowlist::AggregateFunc::{Max, Min, Sum};
    matches!(func, Sum | Min | Max)
}

/// 集計の結果を読む式（集計後の投影・`HAVING`・`ORDER BY`）で、式引数の集計を整数として読んでよいか
/// （Issue #4647）。`true` なら `sum(a + 0) / 2` は列の集計 `sum(a) / 2` と同じ整数の除算になる。
/// 以前は倍精度で読んでいたので、整数で読むと新しくエラーになりうる形は倍精度のままにする: 2^53 を
/// 超えやすい乗算、f64 で正確に表せないリテラル、結果の型が呼び出し方で変わる UDF。知らない形も同じ。
fn is_integer_form(expr: &Expr) -> bool {
    use crate::sql::udf_call::BinOp;
    match expr {
        Expr::Ident(_) | Expr::Null | Expr::String(_) => true,
        Expr::Number(raw) => raw
            .parse::<f64>()
            .is_ok_and(|v| v.abs() < 9_007_199_254_740_992.0),
        Expr::Binary { op, lhs, rhs } => {
            *op != BinOp::Mul && is_integer_form(lhs) && is_integer_form(rhs)
        }
        Expr::Case {
            operand,
            whens,
            else_result,
        } => {
            operand.as_deref().is_none_or(is_integer_form)
                && whens
                    .iter()
                    .all(|(c, r)| is_integer_form(c) && is_integer_form(r))
                && else_result.as_deref().is_none_or(is_integer_form)
        }
        Expr::Coalesce(args) => args.iter().all(is_integer_form),
        Expr::NullIf(lhs, rhs) | Expr::IsDistinctFrom { lhs, rhs, .. } => {
            is_integer_form(lhs) && is_integer_form(rhs)
        }
        Expr::Cast { expr, .. } => is_integer_form(expr),
        Expr::Call { name, args } => {
            crate::sql::udf_call::is_builtin_function_name(name) && args.iter().all(is_integer_form)
        }
        _ => false,
    }
}

/// `agg` と同じ呼び出しの束縛済みの項目を探す（[`bind_aggregate_with_dummy_flags`] の重複排除）。
/// `as_double` は式が倍精度で読むか。型の違う項目とは共有しない（Issue #4647）。
fn shared_aggregate_item(
    items: &[BoundAggregateItem],
    asts: &[&crate::sql::allowlist::AggregateItem],
    widened: &[bool],
    agg: &crate::sql::allowlist::AggregateItem,
    as_double: bool,
) -> Option<usize> {
    asts.iter()
        .zip(items)
        .zip(widened)
        .position(|((known, item), widened)| {
            let is_integer_input = item.func != crate::sql::allowlist::AggregateFunc::Count
                && matches!(item.input, AggregateInput::ScalarExpr { kind: Some(_), .. });
            same_aggregate_call(known, agg)
                && (*widened == as_double || !(*widened || is_integer_input))
        })
}

/// `HAVING`・`ORDER BY` の式が読む集計を、倍精度で読むかどうかで分ける
/// （[`bind_aggregate_with_dummy_flags`] が隠し項目を積む前に作る。Issue #4647）。
struct GroupClauseExprs {
    /// 式ごとの、参照する名前（隠し集計の内部名・項目名）と [`is_integer_form`]。
    exprs: Vec<(std::collections::HashSet<String>, bool)>,
    /// 式を介さずに集計の結果そのものを比較・並べ替えする名前。
    bare: std::collections::HashSet<String>,
}

impl GroupClauseExprs {
    fn new(clause: &crate::sql::allowlist::GroupByClause) -> Self {
        let names = |e: &Expr| {
            let mut names = std::collections::HashSet::new();
            collect_expr_idents(e, &mut names);
            (names, is_integer_form(e))
        };
        let having = clause.having_exprs.iter().flat_map(|p| [&p.lhs, &p.rhs]);
        let order = clause.order_by.iter().filter_map(|o| o.expr.as_ref());
        GroupClauseExprs {
            exprs: having.chain(order).map(names).collect(),
            bare: clause
                .having
                .iter()
                .map(|h| h.item_name.clone())
                .chain(
                    clause
                        .order_by
                        .iter()
                        .filter(|o| o.expr.is_none())
                        .map(|o| o.target.clone()),
                )
                .collect(),
        }
    }

    /// `j` 番目の隠し集計を、結果の型のまま持つか。
    fn reads_typed(&self, j: usize, func: crate::sql::allowlist::AggregateFunc) -> bool {
        let is_j =
            |name: &String| crate::sql::allowlist::aggregate_placeholder_index(name) == Some(j);
        self.bare.iter().any(is_j)
            || (has_integer_result(func)
                && self
                    .exprs
                    .iter()
                    .any(|(names, integer_form)| *integer_form && names.iter().any(is_j)))
    }

    /// 式が倍精度で読む項目の添字（重複しうる）。型を変えなくてよい項目も含む。
    fn items_read_as_double(
        &self,
        items: &[BoundAggregateItem],
        having_hidden: &[usize],
    ) -> Vec<usize> {
        let mut out = Vec::new();
        for (names, integer_form) in &self.exprs {
            for name in names {
                let hidden = crate::sql::allowlist::aggregate_placeholder_index(name)
                    .and_then(|j| having_hidden.get(j).copied());
                for (idx, item) in items.iter().enumerate() {
                    if (hidden == Some(idx) || (hidden.is_none() && item.name == *name))
                        && !(*integer_form && has_integer_result(item.func))
                    {
                        out.push(idx);
                    }
                }
            }
        }
        out
    }
}

/// 式中の識別子を `resolve_target`（`GROUP BY` キー名・別名・集計項目名）で解決し、
/// グループ出力行ビューの合成列名（`__gk<i>`／`__ga<j>`）へ置換した式を返す
/// （Issue #1188）。
/// 未知（`22000`）・曖昧（`42702`）な識別子は `resolve_target` の分類をそのまま返す。
fn rewrite_group_row_idents(
    expr: &Expr,
    resolve_target: &dyn Fn(&str) -> Result<OrderTarget, SqlSurfaceError>,
) -> Result<Expr, SqlSurfaceError> {
    let rec = |e: &Expr| rewrite_group_row_idents(e, resolve_target);
    Ok(match expr {
        Expr::Ident(name) => match resolve_target(name)? {
            OrderTarget::GroupKey(i) => Expr::Ident(format!("__gk{i}")),
            OrderTarget::Aggregate(j) => Expr::Ident(format!("__ga{j}")),
            OrderTarget::Expr(_) => {
                return Err(SqlSurfaceError::Internal {
                    detail: "identifier resolved to an expression target".to_string(),
                })
            }
        },
        Expr::Number(_)
        | Expr::String(_)
        | Expr::Null
        | Expr::DateLiteral(_)
        | Expr::TimestampLiteral(_)
        | Expr::IntervalLiteral(_)
        | Expr::TimeLiteral(_)
        | Expr::TimestampTzLiteral { .. }
        | Expr::ValueFunction { .. } => expr.clone(),
        Expr::Call { name, args } => Expr::Call {
            name: name.clone(),
            args: args.iter().map(rec).collect::<Result<_, _>>()?,
        },
        Expr::Binary { op, lhs, rhs } => Expr::Binary {
            op: *op,
            lhs: Box::new(rec(lhs)?),
            rhs: Box::new(rec(rhs)?),
        },
        Expr::Case {
            operand,
            whens,
            else_result,
        } => Expr::Case {
            operand: match operand {
                Some(o) => Some(Box::new(rec(o)?)),
                None => None,
            },
            whens: whens
                .iter()
                .map(|(c, r)| Ok((rec(c)?, rec(r)?)))
                .collect::<Result<_, SqlSurfaceError>>()?,
            else_result: match else_result {
                Some(e) => Some(Box::new(rec(e)?)),
                None => None,
            },
        },
        Expr::JsonAccess { op, lhs, rhs } => Expr::JsonAccess {
            op: *op,
            lhs: Box::new(rec(lhs)?),
            rhs: Box::new(rec(rhs)?),
        },
        Expr::VectorDistance { kind, lhs, rhs } => Expr::VectorDistance {
            kind: *kind,
            lhs: Box::new(rec(lhs)?),
            rhs: Box::new(rec(rhs)?),
        },
        Expr::ArrayConstructor(_) | Expr::Subscript { .. } | Expr::Quantified { .. } => {
            match expr.try_map_array_children(&mut |e| rec(e)) {
                Some(r) => r?,
                None => expr.clone(),
            }
        }
        Expr::Coalesce(args) => Expr::Coalesce(args.iter().map(rec).collect::<Result<_, _>>()?),
        Expr::NullIf(a, b) => Expr::NullIf(Box::new(rec(a)?), Box::new(rec(b)?)),
        Expr::IsDistinctFrom { negated, lhs, rhs } => Expr::IsDistinctFrom {
            negated: *negated,
            lhs: Box::new(rec(lhs)?),
            rhs: Box::new(rec(rhs)?),
        },
        Expr::RegexMatch {
            negated,
            case_insensitive,
            lhs,
            pattern,
            raw_pattern_len,
        } => Expr::RegexMatch {
            negated: *negated,
            case_insensitive: *case_insensitive,
            lhs: Box::new(rec(lhs)?),
            pattern: Box::new(rec(pattern)?),
            raw_pattern_len: *raw_pattern_len,
        },
        Expr::Collate { expr, collation } => Expr::Collate {
            expr: Box::new(rec(expr)?),
            collation: *collation,
        },
        Expr::SqlJsonQuery(q) => Expr::SqlJsonQuery(Box::new(q.try_map_children(&mut |e| rec(e))?)),
        Expr::Cast { expr, ty } => Expr::Cast {
            expr: Box::new(rec(expr)?),
            ty: ty.clone(),
        },
    })
}

/// `HAVING` 述語の比較演算子（TASK-186・NOSQL-5）。SQL テキスト経由の
/// [`crate::sql::udf_call::BinOp`] は算術 variant（`Add`/`Sub`/`Mul`/`Div`）も
/// 含む式全体の演算子語彙であり、`HAVING` の右辺が常に数値リテラルである
/// 直接構築経路にはクレート外から安全に構築できる比較専用の閉じた語彙を
/// 別途用意する（[`Self::to_bin_op`] で `BoundHaving::op` の型へ変換する）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HavingOp {
    Eq,
    Lt,
    Le,
    Gt,
    Ge,
}

impl HavingOp {
    fn to_bin_op(self) -> crate::sql::udf_call::BinOp {
        use crate::sql::udf_call::BinOp;
        match self {
            HavingOp::Eq => BinOp::Eq,
            HavingOp::Lt => BinOp::Lt,
            HavingOp::Le => BinOp::Le,
            HavingOp::Gt => BinOp::Gt,
            HavingOp::Ge => BinOp::Ge,
        }
    }
}

/// `HAVING` 述語 1 つをクレート外から直接構築する入力形（TASK-186・NOSQL-5。
/// [`AggregateTarget`] と同じ作法）。`item_index` は
/// [`BoundAggregate::new_grouped`] に渡す `items`（宣言順）の添字であり、
/// SELECT リストの集計項目のみを参照できる契約は SQL テキスト経由
/// （[`bind_group_by_clause`]）と同一（範囲外は `22000`）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HavingSpec {
    pub item_index: usize,
    pub op: HavingOp,
    pub literal: f64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::ColumnDef;
    use crate::sql::allowlist::validate_statement;
    use std::collections::HashSet;

    struct FakeCatalog {
        tables: HashSet<&'static str>,
    }
    impl crate::sql::allowlist::TableLookup for FakeCatalog {
        fn table_exists(&self, name: &str) -> Result<bool, SqlSurfaceError> {
            Ok(self.tables.contains(name))
        }
    }

    fn docs_schema() -> TableSchema {
        TableSchema::new(
            "documents",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(3), false),
                ColumnDef::new("body", ColumnType::Text, false),
                ColumnDef::new("lang", ColumnType::Text, true),
            ],
        )
    }

    fn bind_sql(sql: &str) -> Result<BoundStatement, SqlSurfaceError> {
        let lookup = FakeCatalog {
            tables: ["documents"].into_iter().collect(),
        };
        let stmt = validate_statement(sql, &lookup).expect("must pass allowlist");
        bind(&stmt, &docs_schema())
    }

    // --- parse_vector_literal --------------------------------------------------

    #[test]
    fn parse_vector_literal_accepts_matching_dim() {
        let v = parse_vector_literal("[1.0,2.0,3.0]", 3).expect("valid literal");
        assert_eq!(v, vec![1.0, 2.0, 3.0]);
    }

    #[test]
    fn parse_vector_literal_rejects_dim_mismatch() {
        let err = parse_vector_literal("[1.0,2.0]", 3).unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    #[test]
    fn parse_vector_literal_rejects_non_finite() {
        let err = parse_vector_literal("[1.0,nan,3.0]", 3).unwrap_err();
        assert_eq!(err.wire_code(), "22000");
        let err = parse_vector_literal("[1.0,inf,3.0]", 3).unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    #[test]
    fn parse_vector_literal_rejects_malformed_brackets() {
        assert_eq!(
            parse_vector_literal("1.0,2.0,3.0", 3)
                .unwrap_err()
                .wire_code(),
            "22000"
        );
        assert_eq!(
            parse_vector_literal("[1.0,2.0,3.0", 3)
                .unwrap_err()
                .wire_code(),
            "22000"
        );
    }

    #[test]
    fn parse_vector_literal_rejects_oversized_payload() {
        let huge = format!("[{}]", "1.0,".repeat(20_000));
        let err = parse_vector_literal(&huge, 20_000).unwrap_err();
        assert_eq!(err.wire_code(), "54000");
    }

    #[test]
    fn parse_vector_literal_accepts_boundary_length() {
        // ちょうど MAX_VECTOR_LITERAL_BYTES に収まる場合は PayloadTooLarge にならない
        // （不正形式であっても 22000 になる＝バイト長検証自体は通過する）。
        let padding = "0".repeat(MAX_VECTOR_LITERAL_BYTES - 2);
        let literal = format!("[{padding}"); // 閉じ括弧なしで意図的に不正形状にする
        assert_eq!(literal.len(), MAX_VECTOR_LITERAL_BYTES - 1);
        let err = parse_vector_literal(&literal, 1).unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    // --- parse_array_literal（TABLE-14・TASK-198、Issue #888） ------------------

    fn text_array_ty(max_len: u32) -> crate::catalog::ArrayType {
        crate::catalog::ArrayType::new(crate::catalog::ArrayElemType::Text, max_len)
            .expect("array ty")
    }

    fn bool_array_ty(max_len: u32) -> crate::catalog::ArrayType {
        crate::catalog::ArrayType::new(crate::catalog::ArrayElemType::Bool, max_len)
            .expect("array ty")
    }

    #[test]
    fn parse_array_literal_accepts_empty_array() {
        let v = parse_array_literal("{}", text_array_ty(4)).expect("valid literal");
        assert_eq!(v, crate::row_codec::ArrayValue::Text(vec![]));
    }

    #[test]
    fn parse_array_literal_accepts_unquoted_text_elements() {
        let v = parse_array_literal("{a,b,c}", text_array_ty(4)).expect("valid literal");
        assert_eq!(
            v,
            crate::row_codec::ArrayValue::Text(vec![
                Some("a".to_string()),
                Some("b".to_string()),
                Some("c".to_string())
            ])
        );
    }

    #[test]
    fn parse_array_literal_accepts_quoted_elements_with_escapes() {
        let v = parse_array_literal(r#"{"a,b","c\"d","",  spaced }"#, text_array_ty(4))
            .expect("valid literal");
        assert_eq!(
            v,
            crate::row_codec::ArrayValue::Text(vec![
                Some("a,b".to_string()),
                Some("c\"d".to_string()),
                Some("".to_string()),
                Some("spaced".to_string()),
            ])
        );
    }

    #[test]
    fn parse_array_literal_quoted_null_is_literal_string() {
        let v = parse_array_literal(r#"{"NULL"}"#, text_array_ty(4)).expect("valid literal");
        assert_eq!(
            v,
            crate::row_codec::ArrayValue::Text(vec![Some("NULL".to_string())])
        );
    }

    #[test]
    fn parse_array_literal_accepts_unquoted_null_element() {
        let v = parse_array_literal("{a,null,b}", text_array_ty(4)).expect("valid literal");
        assert_eq!(
            v,
            crate::row_codec::ArrayValue::Text(vec![
                Some("a".to_string()),
                None,
                Some("b".to_string())
            ])
        );
        let v = parse_array_literal("{NULL}", text_array_ty(4)).expect("valid literal");
        assert_eq!(v, crate::row_codec::ArrayValue::Text(vec![None]));
    }

    fn array_ty_of(elem: crate::catalog::ArrayElemType, max_len: u32) -> crate::catalog::ArrayType {
        crate::catalog::ArrayType::new(elem, max_len).expect("array ty")
    }

    #[test]
    fn parse_array_literal_converts_numeric_datetime_and_uuid_elements() {
        use crate::catalog::ArrayElemType as E;
        use crate::row_codec::ArrayValue as V;
        assert_eq!(
            parse_array_literal("{1,NULL,-3}", array_ty_of(E::Integer, 4)).expect("int"),
            V::Integer(vec![Some(1), None, Some(-3)])
        );
        assert_eq!(
            parse_array_literal(r#"{"9007199254740993"}"#, array_ty_of(E::BigInt, 4))
                .expect("bigint"),
            V::BigInt(vec![Some(9_007_199_254_740_993)])
        );
        assert_eq!(
            parse_array_literal("{1.5,-0}", array_ty_of(E::Real, 4)).expect("real"),
            V::Real(vec![Some(1.5), Some(0.0)])
        );
        assert_eq!(
            parse_array_literal("{2.5}", array_ty_of(E::Double, 4)).expect("double"),
            V::Double(vec![Some(2.5)])
        );
        assert_eq!(
            parse_array_literal("{1970-01-02,NULL}", array_ty_of(E::Date, 4)).expect("date"),
            V::Date(vec![Some(1), None])
        );
        assert_eq!(
            parse_array_literal(r#"{"1970-01-01 00:00:01"}"#, array_ty_of(E::Timestamp, 4))
                .expect("timestamp"),
            V::Timestamp(vec![Some(1_000_000)])
        );
        assert!(matches!(
            parse_array_literal(
                "{00000000-0000-0000-0000-000000000001,NULL}",
                array_ty_of(E::Uuid, 4)
            )
            .expect("uuid"),
            V::Uuid(items) if items.len() == 2 && items[1].is_none()
        ));
        // TEXT 以外では引用つきの "NULL" も型変換に回り、形式違反になる。
        assert_eq!(
            parse_array_literal(r#"{"NULL"}"#, array_ty_of(E::Integer, 4))
                .unwrap_err()
                .wire_code(),
            "22P02"
        );
    }

    #[test]
    fn parse_array_literal_element_errors_match_scalar_column_classes() {
        use crate::catalog::ArrayElemType as E;
        let code = |lit: &str, elem| {
            parse_array_literal(lit, array_ty_of(elem, 4))
                .unwrap_err()
                .wire_code()
        };
        assert_eq!(code("{2147483648}", E::Integer), "22003");
        assert_eq!(code("{1.5}", E::Integer), "22P02");
        assert_eq!(code("{abc}", E::Double), "22P02");
        assert_eq!(code("{1e999}", E::Real), "22003");
        assert_eq!(code("{2023-02-30}", E::Date), "22008");
        assert_eq!(code("{not-a-date}", E::Date), "22007");
        assert_eq!(code("{zzz}", E::Uuid), "22P02");
        assert_eq!(code("{1,2,3,4,5}", E::Integer), "54000");
    }

    #[test]
    fn parse_array_literal_rejects_malformed_brackets() {
        assert_eq!(
            parse_array_literal("a,b,c", text_array_ty(4))
                .unwrap_err()
                .wire_code(),
            "22P02"
        );
        assert_eq!(
            parse_array_literal("{a,b,c", text_array_ty(4))
                .unwrap_err()
                .wire_code(),
            "22P02"
        );
    }

    #[test]
    fn parse_array_literal_rejects_unterminated_quote() {
        let err = parse_array_literal(r#"{"a}"#, text_array_ty(4)).unwrap_err();
        assert_eq!(err.wire_code(), "22P02");
    }

    #[test]
    fn parse_array_literal_rejects_trailing_comma() {
        let err = parse_array_literal("{a,b,}", text_array_ty(4)).unwrap_err();
        assert_eq!(err.wire_code(), "22P02");
    }

    #[test]
    fn parse_array_literal_rejects_nested_braces() {
        let err = parse_array_literal("{a,{b,c}}", text_array_ty(4)).unwrap_err();
        assert_eq!(err.wire_code(), "22P02");
    }

    fn int_array_ty(max_len: u32) -> crate::catalog::ArrayType {
        array_ty_of(crate::catalog::ArrayElemType::Integer, max_len)
    }

    /// 入れ子 `{}` は行優先の平坦な要素列＋次元長として読み、1 次元は従来どおり
    /// ラップしない（Issue #1605・TABLE-35 (2)）。
    #[test]
    fn parse_array_literal_accepts_nested_braces_as_multi_dimensional() {
        use crate::row_codec::ArrayValue;
        let v = parse_array_literal("{{1,2},{3,4}}", int_array_ty(16)).expect("valid");
        assert_eq!(v.dims(), vec![2, 2]);
        assert_eq!(
            v.flat(),
            &ArrayValue::Integer(vec![Some(1), Some(2), Some(3), Some(4)])
        );
        let v = parse_array_literal("{ {1, NULL} , {3,4} }", int_array_ty(16)).expect("valid");
        assert_eq!(v.dims(), vec![2, 2]);
        assert!(v.has_null());
        let v = parse_array_literal("{{{1,2,3}},{{4,5,6}}}", int_array_ty(16)).expect("valid");
        assert_eq!(v.dims(), vec![2, 1, 3]);
        let v = parse_array_literal("{{1},{2},{3}}", int_array_ty(16)).expect("valid");
        assert_eq!(v.dims(), vec![3, 1]);
        // 1 次元・空配列はラップしない。
        let v = parse_array_literal("{1,2}", int_array_ty(16)).expect("valid");
        assert_eq!(v, ArrayValue::Integer(vec![Some(1), Some(2)]));
        let v = parse_array_literal("{}", int_array_ty(16)).expect("valid");
        assert_eq!(v, ArrayValue::Integer(vec![]));
    }

    /// 揃っていないリテラルはすべて `22P02`（fail-closed。TABLE-35 (2)）。
    #[test]
    fn parse_array_literal_rejects_ragged_and_mixed_nesting() {
        for lit in [
            "{{1,2},{3}}",
            "{{1},{2,3}}",
            "{1,{2}}",
            "{{1},2}",
            "{{1},NULL}",
            "{NULL,{1}}",
            "{{}}",
            "{{},{}}",
            "{{1,2},{3,4}",
            "{{1,2},{3,4}}}",
            "{{1,2},{3,4}},",
            "{{1,2}{3,4}}",
            "{{1,2},}",
            "{{1},{{2}}}",
            "{{{1}},{2}}",
            "{{1,2},{3,4}} x",
        ] {
            let err = parse_array_literal(lit, int_array_ty(16)).unwrap_err();
            assert_eq!(err.wire_code(), "22P02", "{lit}");
        }
    }

    #[test]
    fn parse_array_literal_limits_dimensions_and_total_elements() {
        // 6 次元までは受理し、7 次元は 54000。
        let six = "{{{{{{1}}}}}}";
        let v = parse_array_literal(six, int_array_ty(16)).expect("valid");
        assert_eq!(v.dims(), vec![1, 1, 1, 1, 1, 1]);
        let seven = "{{{{{{{1}}}}}}}";
        let err = parse_array_literal(seven, int_array_ty(16)).unwrap_err();
        assert_eq!(err.wire_code(), "54000");
        // 総要素数が max_len を超えたら 54000（部分配列をまたいで数える）。
        let err = parse_array_literal("{{1,2,3},{4,5,6}}", int_array_ty(5)).unwrap_err();
        assert_eq!(err.wire_code(), "54000");
        assert!(parse_array_literal("{{1,2,3},{4,5,6}}", int_array_ty(6)).is_ok());
    }

    /// `to_pg_text` の出力は同じ値へ往復する（引用・NULL・空白を含む TEXT 要素込み）。
    #[test]
    fn parse_array_literal_round_trips_multi_dimensional_text() {
        let ty = text_array_ty(16);
        let v =
            parse_array_literal(r#"{{"a b",NULL},{"NULL","x\"y"}}"#, ty.clone()).expect("valid");
        assert_eq!(v.dims(), vec![2, 2]);
        let text = v.to_pg_text();
        assert_eq!(text, r#"{{"a b",NULL},{"NULL","x\"y"}}"#);
        assert_eq!(parse_array_literal(&text, ty).expect("round trip"), v);
    }

    #[test]
    fn parse_array_literal_rejects_element_count_exceeding_max_len() {
        let err = parse_array_literal("{a,b,c}", text_array_ty(2)).unwrap_err();
        assert_eq!(err.wire_code(), "54000");
    }

    #[test]
    fn parse_array_literal_rejects_oversized_payload() {
        let huge = format!("{{{}}}", "a,".repeat(2_000_000));
        let err = parse_array_literal(&huge, text_array_ty(crate::catalog::MAX_ARRAY_ELEMENTS))
            .unwrap_err();
        assert_eq!(err.wire_code(), "54000");
    }

    #[test]
    fn parse_array_literal_accepts_bool_elements_case_insensitive() {
        let v = parse_array_literal("{t,F,true,FALSE}", bool_array_ty(8)).expect("valid literal");
        assert_eq!(
            v,
            crate::row_codec::ArrayValue::Bool(vec![
                Some(true),
                Some(false),
                Some(true),
                Some(false)
            ])
        );
    }

    #[test]
    fn parse_array_literal_rejects_invalid_bool_word() {
        let err = parse_array_literal("{t,maybe}", bool_array_ty(8)).unwrap_err();
        assert_eq!(err.wire_code(), "22P02");
    }

    // --- bind: C1（純粋 Top-k） --------------------------------------------------

    #[test]
    fn binds_distance_form_to_ranking_distance() {
        let bound =
            bind_sql("SELECT * FROM documents ORDER BY embedding <=> '[0.1,0.2,0.3]' LIMIT 5")
                .expect("bind should succeed");
        assert_eq!(bound.table, "documents");
        assert_eq!(bound.limit, 5);
        assert!(matches!(bound.ranking, Ranking::Distance { .. }));
        assert!(bound.metadata_filters.is_empty());
        assert!(!bound.rls_predicate_present);
    }

    #[test]
    fn binds_projection_all_to_id_plus_schema_columns() {
        let bound =
            bind_sql("SELECT * FROM documents ORDER BY embedding <=> '[0.1,0.2,0.3]' LIMIT 5")
                .expect("bind should succeed");
        assert_eq!(
            bound.projection,
            vec![
                ProjectedColumn::Id,
                ProjectedColumn::Column {
                    index: 0,
                    name: "embedding".to_string()
                },
                ProjectedColumn::Column {
                    index: 1,
                    name: "body".to_string()
                },
                ProjectedColumn::Column {
                    index: 2,
                    name: "lang".to_string()
                },
            ]
        );
    }

    #[test]
    fn binds_explicit_projection_including_id_pseudo_column() {
        let bound = bind_sql(
            "SELECT id, body FROM documents ORDER BY embedding <=> '[0.1,0.2,0.3]' LIMIT 5",
        )
        .expect("bind should succeed");
        assert_eq!(
            bound.projection,
            vec![
                ProjectedColumn::Id,
                ProjectedColumn::Column {
                    index: 1,
                    name: "body".to_string()
                },
            ]
        );
    }

    #[test]
    fn binds_real_id_column_over_pseudo_column_when_schema_declares_it() {
        // カタログ上に実カラム `id`（`ColumnType::Text`）が存在する場合、
        // `SELECT id` は行キー疑似列ではなくその実カラムへ束縛されなければならない。
        let schema = TableSchema::new(
            "labeled_docs",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(3), false),
                ColumnDef::new("id", ColumnType::Text, false),
            ],
        );
        let lookup = FakeCatalog {
            tables: ["labeled_docs"].into_iter().collect(),
        };
        let stmt = validate_statement(
            "SELECT id FROM labeled_docs ORDER BY embedding <=> '[0.1,0.2,0.3]' LIMIT 5",
            &lookup,
        )
        .expect("must pass allowlist");
        let bound = bind(&stmt, &schema).expect("bind should succeed");
        assert_eq!(
            bound.projection,
            vec![ProjectedColumn::Column {
                index: 1,
                name: "id".to_string()
            }]
        );
    }

    #[test]
    fn rejects_unknown_projected_column() {
        let err =
            bind_sql("SELECT nope FROM documents ORDER BY embedding <=> '[0.1,0.2,0.3]' LIMIT 5")
                .unwrap_err();
        assert_eq!(err.wire_code(), "42703");
    }

    #[test]
    fn rejects_distance_order_by_column_not_the_vector_column() {
        let err =
            bind_sql("SELECT * FROM documents ORDER BY body <=> '[0.1]' LIMIT 5").unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    #[test]
    fn rejects_limit_zero_and_over_max() {
        assert!(
            bind_sql("SELECT * FROM documents ORDER BY embedding <=> '[0.1,0.2,0.3]' LIMIT 1")
                .is_ok()
        );
        let err = bind_sql(&format!(
            "SELECT * FROM documents ORDER BY embedding <=> '[0.1,0.2,0.3]' LIMIT {}",
            crate::core::MAX_SEARCH_K + 1
        ))
        .unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    #[test]
    fn validate_search_offset_accepts_zero_and_max() {
        // Issue #916・SQL-25 (b)・TASK-209: `validate_search_limit` と異なり `0`
        // （no-op）を受理する。
        assert_eq!(validate_search_offset(0).unwrap(), 0);
        assert_eq!(
            validate_search_offset(crate::core::MAX_SEARCH_K as u32).unwrap(),
            crate::core::MAX_SEARCH_K
        );
    }

    #[test]
    fn validate_search_offset_rejects_over_max() {
        let err = validate_search_offset(crate::core::MAX_SEARCH_K as u32 + 1).unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    #[test]
    fn validate_search_limit_offset_boundaries() {
        // Issue #2008・SQL-33 (8): 合計が上限ちょうどは受理、+1 は 54000、OFFSET 範囲外は 22000。
        let lim = crate::result_limits::ResultLimits::new(100);
        assert_eq!(
            validate_search_limit_offset_with(50, 50, &lim).unwrap(),
            (50, 50)
        );
        assert_eq!(
            validate_search_limit_offset_with(1, 0, &lim).unwrap(),
            (1, 0)
        );
        let over = validate_search_limit_offset_with(50, 51, &lim).unwrap_err();
        assert_eq!(over.wire_code(), "54000");
        let bad_offset =
            validate_search_limit_offset_with(1, crate::core::MAX_SEARCH_K as u32 + 1, &lim)
                .unwrap_err();
        assert_eq!(bad_offset.wire_code(), "22000");
        let bad_limit = validate_search_limit_offset_with(0, 0, &lim).unwrap_err();
        assert_eq!(bad_limit.wire_code(), "22000");
        // u32 の端でも溢れず fail-closed。
        let huge = validate_search_limit_offset_with(u32::MAX, u32::MAX, &lim).unwrap_err();
        assert_eq!(huge.wire_code(), "22000");
    }

    // --- bind: C2（スカラー条件付き） ----------------------------------------------

    #[test]
    fn binds_scalar_equality_filter() {
        let bound = bind_sql(
            "SELECT * FROM documents WHERE lang = 'ja' ORDER BY embedding <=> '[0.1,0.2,0.3]' LIMIT 5",
        )
        .expect("bind should succeed");
        assert_eq!(bound.metadata_filters.len(), 1);
        let filter = &bound.metadata_filters[0];
        assert_eq!(filter.column_index(), 2);
        assert_eq!(
            filter.op(),
            &crate::declarative_filter::FilterOp::Equals("ja".to_string())
        );
    }

    #[test]
    fn rejects_scalar_equality_on_vector_column() {
        let err = bind_sql(
            "SELECT * FROM documents WHERE embedding = 'x' ORDER BY embedding <=> '[0.1,0.2,0.3]' LIMIT 5",
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    #[test]
    fn rejects_scalar_equality_on_unknown_column() {
        let err = bind_sql(
            "SELECT * FROM documents WHERE nope = 'x' ORDER BY embedding <=> '[0.1,0.2,0.3]' LIMIT 5",
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "42703");
    }

    // --- bind: C3（RLS。`visible()` の有無だけを観測する） --------------------------

    #[test]
    fn binds_visible_predicate_call_sets_flag_only() {
        let bound = bind_sql(
            "SELECT * FROM documents WHERE visible() ORDER BY embedding <=> '[0.1,0.2,0.3]' LIMIT 5",
        )
        .expect("bind should succeed");
        assert!(bound.rls_predicate_present);
        assert!(bound.metadata_filters.is_empty());
    }

    // --- bind: C4（ハイブリッド） --------------------------------------------------

    fn bind_hybrid_tail(tail: &str) -> Result<BoundStatement, SqlSurfaceError> {
        bind_sql(&format!(
            "SELECT * FROM documents ORDER BY HYBRID(embedding, '[0.1,0.2,0.3]', body, 'q'{tail}) LIMIT 5"
        ))
    }

    fn tuning_of(bound: &BoundStatement) -> HybridTuning {
        match &bound.ranking {
            Ranking::Hybrid { tuning, .. } => tuning.clone(),
            other => panic!("expected Ranking::Hybrid, got {other:?}"),
        }
    }

    /// SEARCH-13・Issue #2119: 名前付き引数なしは既定の調整値、あり（全種）は束縛結果に保持する。
    #[test]
    fn binds_hybrid_named_tuning_arguments() {
        assert!(tuning_of(&bind_hybrid_tail("").unwrap()).is_default());
        let t = tuning_of(
            &bind_hybrid_tail(
                ", k1 => 1.5, b => 0.5, rrf_k => 10, window => 50, weights => '{\"dense\": 0, \"sparse\": 1}'",
            )
            .unwrap(),
        );
        assert_eq!(t.k1(), Some(1.5));
        assert_eq!(t.b(), Some(0.5));
        assert_eq!(t.rrf_k(), Some(10.0));
        assert_eq!(t.window(), Some(50));
        assert_eq!(t.weights(), Some((0.0, 1.0)));
    }

    /// SEARCH-13・Issue #2119: 範囲外・型の不一致は 22000、未知の名前は 42601。
    #[test]
    fn rejects_invalid_hybrid_named_tuning_arguments() {
        for tail in [
            ", k1 => -0.1",
            ", b => 1.0001",
            ", rrf_k => 0",
            ", window => 0",
            ", window => 1.5",
            ", k1 => 'x'",
            ", weights => '{\"dense\": 0, \"sparse\": 0}'",
        ] {
            let err = bind_hybrid_tail(tail).unwrap_err();
            assert_eq!(err.wire_code(), "22000", "{tail}");
        }
        for tail in [", pool_depth => 10", ", dense_weight => 1"] {
            let err = bind_hybrid_tail(tail).unwrap_err();
            assert_eq!(err.wire_code(), "42601", "{tail}");
        }
        let err = bind_sql(
            "SELECT * FROM documents ORDER BY HYBRID(embedding, 'q', rrf_k => 10) LIMIT 5",
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    #[test]
    fn binds_hybrid_four_arg_form_to_ranking_hybrid() {
        let bound = bind_sql(
            "SELECT * FROM documents ORDER BY hybrid_rrf(embedding, '[0.1,0.2,0.3]', body, 'query text') LIMIT 5",
        )
        .expect("bind should succeed");
        match bound.ranking {
            Ranking::Hybrid {
                query,
                text_column_index,
                query_text,
                tuning: _,
            } => {
                assert_eq!(query, vec![0.1, 0.2, 0.3]);
                assert_eq!(text_column_index, 1);
                assert_eq!(query_text, "query text");
            }
            other => panic!("expected Ranking::Hybrid, got {other:?}"),
        }
    }

    #[test]
    fn binds_hybrid_alternate_name_four_arg_form() {
        let bound = bind_sql(
            "SELECT * FROM documents ORDER BY HYBRID(embedding, '[0.1,0.2,0.3]', body, 'query text') LIMIT 5",
        )
        .expect("bind should succeed");
        assert!(matches!(bound.ranking, Ranking::Hybrid { .. }));
    }

    #[test]
    fn rejects_hybrid_two_arg_form_as_not_executable() {
        let err = bind_sql(
            "SELECT * FROM documents ORDER BY hybrid_rrf(embedding, 'query text') LIMIT 5",
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    // --- bind: evaluation_order 素通し（TASK-76・SQL-7） -------------------------

    #[test]
    fn binds_default_evaluation_order_when_hint_order_absent() {
        let bound =
            bind_sql("SELECT * FROM documents ORDER BY embedding <=> '[0.1,0.2,0.3]' LIMIT 5")
                .expect("bind should succeed");
        assert_eq!(bound.evaluation_order, EvaluationOrder::DEFAULT);
    }

    #[test]
    fn binds_explicit_evaluation_order_from_hint_order() {
        let bound = bind_sql(
            "SELECT * FROM documents ORDER BY embedding <=> '[0.1,0.2,0.3]' LIMIT 5 HINT ORDER(DISTANCE, SCALAR, RLS)",
        )
        .expect("bind should succeed");
        assert_eq!(
            bound.evaluation_order.stages(),
            [
                crate::sql::plan::Stage::Distance,
                crate::sql::plan::Stage::Scalar,
                crate::sql::plan::Stage::Rls,
            ]
        );
    }

    #[test]
    fn rejects_hybrid_four_arg_form_with_non_text_second_column() {
        let err = bind_sql(
            "SELECT * FROM documents ORDER BY hybrid_rrf(embedding, '[0.1,0.2,0.3]', embedding, 'q') LIMIT 5",
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    // --- bind_insert（SQL-10、TASK-80） ----------------------------------------

    fn bind_insert_sql(sql: &str) -> Result<BoundInsert, SqlSurfaceError> {
        let lookup = FakeCatalog {
            tables: ["documents"].into_iter().collect(),
        };
        let stmt = crate::sql::allowlist::validate_insert(
            sql,
            &lookup,
            crate::recovery::required_op_id::LedgerMode::Ledgered,
        )
        .expect("must pass allowlist");
        bind_insert(&stmt, &docs_schema())
    }

    /// Issue #1699: `id` の省略は移行済み表の `bind_insert_form`（単一行）だけが受理する。
    /// 従来方式の表・NoSQL が使う `bind_insert`・複数行/UPSERT 経路は従来の `22000`／`0A000`。
    #[test]
    fn id_omission_is_accepted_only_for_migrated_single_row_form() {
        let sql = "INSERT INTO documents (embedding, body) VALUES ('[0.1,0.2,0.3]', 'hello') \
                   USING OPERATION_ID 'op-i1'";
        let lookup = FakeCatalog {
            tables: ["documents"].into_iter().collect(),
        };
        let stmt = crate::sql::allowlist::validate_insert(
            sql,
            &lookup,
            crate::recovery::required_op_id::LedgerMode::Ledgered,
        )
        .expect("must pass allowlist");
        let migrated = docs_schema().with_row_identity(crate::catalog::RowIdentity::MigratedId);
        // 従来方式は省略不可（22000）。
        assert_eq!(
            bind_insert_form(&stmt, &docs_schema())
                .unwrap_err()
                .wire_code(),
            "22000"
        );
        // 公開 `bind_insert`（NoSQL 表層）は移行済みでも省略不可（22000）。
        assert_eq!(
            bind_insert(&stmt, &migrated).unwrap_err().wire_code(),
            "22000"
        );
        // 移行済みの単一行形は受理され、仮値 id と省略の印を運ぶ。
        match bind_insert_form(&stmt, &migrated).expect("omission accepted") {
            BoundInsertForm::Row(b) => assert!(b.id_omitted && b.id == 0),
            other => panic!("{other:?}"),
        }
        // 明示 id は従来どおりで印は立たない。
        let explicit = crate::sql::allowlist::validate_insert(
            "INSERT INTO documents (id, embedding, body) VALUES (3, '[0.1,0.2,0.3]', 'hello') \
             USING OPERATION_ID 'op-i2'",
            &lookup,
            crate::recovery::required_op_id::LedgerMode::Ledgered,
        )
        .expect("allowlist");
        match bind_insert_form(&explicit, &migrated).expect("explicit") {
            BoundInsertForm::Row(b) => assert!(!b.id_omitted && b.id == 3),
            other => panic!("{other:?}"),
        }
        // 複数行は全行が省略の印つきで受理される（Issue #1700）。UPSERT での省略は 0A000。
        let multi = crate::sql::allowlist::validate_insert(
            "INSERT INTO documents (embedding, body) VALUES ('[0.1,0.2,0.3]', 'a'), \
             ('[0.1,0.2,0.3]', 'b') USING OPERATION_ID 'op-i3'",
            &lookup,
            crate::recovery::required_op_id::LedgerMode::Ledgered,
        )
        .expect("allowlist");
        match bind_insert_form(&multi, &migrated).expect("multi-row omission accepted") {
            BoundInsertForm::RowBatch(rows) => {
                assert_eq!(rows.len(), 2);
                assert!(rows.iter().all(|b| b.id_omitted && b.id == 0));
            }
            other => panic!("{other:?}"),
        }
        let upsert = crate::sql::allowlist::validate_insert(
            "INSERT INTO documents (embedding, body) VALUES ('[0.1,0.2,0.3]', 'a') \
             ON CONFLICT (id) DO NOTHING USING OPERATION_ID 'op-i4'",
            &lookup,
            crate::recovery::required_op_id::LedgerMode::Ledgered,
        )
        .expect("allowlist");
        assert_eq!(
            bind_insert_form(&upsert, &migrated)
                .unwrap_err()
                .wire_code(),
            "0A000"
        );
    }

    /// 明示 `NULL`（Issue #1523・SQL-41）は nullable 列で `Value::Null` になり、
    /// 列を省略した文と束縛結果・行エンコードが一致する。
    #[test]
    fn bind_insert_explicit_null_matches_omitted_column() {
        let explicit = bind_insert_sql(
            "INSERT INTO documents (id, embedding, body, lang) VALUES (1, '[0.1,0.2,0.3]', 'hello', NULL) USING OPERATION_ID 'op-n1'",
        )
        .expect("explicit NULL into nullable column");
        let omitted = bind_insert_sql(
            "INSERT INTO documents (id, embedding, body) VALUES (1, '[0.1,0.2,0.3]', 'hello') USING OPERATION_ID 'op-n1'",
        )
        .expect("omitted nullable column");
        assert_eq!(explicit.values, omitted.values);
        assert_eq!(explicit.values.last(), Some(&crate::row_codec::Value::Null));
    }

    /// 非 nullable 列への明示 `NULL` は `23502`、`id` 疑似列への `NULL` は `22000`。
    #[test]
    fn bind_insert_explicit_null_rejected_for_not_null_and_id() {
        let err = bind_insert_sql(
            "INSERT INTO documents (id, embedding, body) VALUES (1, '[0.1,0.2,0.3]', NULL) USING OPERATION_ID 'op-n2'",
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "23502");
        let err = bind_insert_sql(
            "INSERT INTO documents (id, embedding, body) VALUES (NULL, '[0.1,0.2,0.3]', 'b') USING OPERATION_ID 'op-n3'",
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    #[test]
    fn binds_insert_with_all_columns() {
        let bound = bind_insert_sql(
            "INSERT INTO documents (id, embedding, body, lang) VALUES (1, '[0.1,0.2,0.3]', 'hello', 'ja') USING OPERATION_ID 'op-0001'",
        )
        .expect("bind_insert should succeed");
        assert_eq!(bound.table, "documents");
        assert_eq!(bound.id, 1);
        assert_eq!(
            bound.operation_id.as_ref().map(OperationId::as_str),
            Some("op-0001")
        );
        assert_eq!(
            bound.values,
            vec![
                crate::row_codec::Value::Vector(vec![0.1, 0.2, 0.3]),
                crate::row_codec::Value::Text("hello".to_string()),
                crate::row_codec::Value::Text("ja".to_string()),
            ]
        );
    }

    /// `bind_json_literal`（`sql::parser::bind_insert_row` から呼ばれる束縛層の
    /// 単一チョークポイント）は `MAX_JSON_FIELD_LEN` を 1 バイトでも超える入力を
    /// `54000`（`PayloadTooLarge`）で拒否する（PR #1014 レビュー指摘対応）。
    #[test]
    fn bind_json_literal_rejects_body_one_byte_over_max_json_field_len() {
        let oversized = "1".repeat(crate::json::MAX_JSON_FIELD_LEN + 1);
        let err = bind_json_literal(&oversized, &ColumnType::Json, "doc").unwrap_err();
        assert_eq!(err.wire_code(), "54000");
    }

    /// `MAX_JSON_FIELD_LEN` ちょうどの有効な JSON は束縛層を通過し、かつその
    /// 束縛結果（`Value::Json`）が実際の `row_codec::encode_scalar_columns`
    /// （presence(1) + 長さ(4) バイトのフレーミングを付与する行コーデック）でも
    /// 単独で `MAX_SCALAR_PAYLOAD_LEN` へ収まることを固定する。旧
    /// `MAX_JSON_FIELD_LEN` 定義（`MAX_TEXT_FIELD_LEN` と同値）では、この境界値が
    /// 束縛層を通過した**後**にフレーミング分だけ `encode_scalar_columns` 側で
    /// 拒否され得た（codex-review P1 指摘・PR #1014）。
    #[test]
    fn bind_json_literal_at_exact_max_json_field_len_fits_scalar_payload_after_encode() {
        // 単一の文字列リテラルは `MAX_JSON_STRING_CHARS`（1 MiB）に抵触するため、
        // `json.rs` の境界値テストと同じ方式（複数要素の配列）で目標バイト数を
        // ちょうど組み立てる: `[` + 5 要素（`"`×2 + 本体） + 4 個の `,` + `]`。
        let target = crate::json::MAX_JSON_FIELD_LEN;
        let overhead = 1 + 1 + 4 + 5 * 2;
        let content_total = target - overhead;
        let base = content_total / 5;
        let remainder = content_total % 5;
        let lens = [base, base, base, base, base + remainder];
        let mut doc = String::new();
        doc.push('[');
        for (i, len) in lens.iter().enumerate() {
            if i > 0 {
                doc.push(',');
            }
            doc.push('"');
            doc.push_str(&"a".repeat(*len));
            doc.push('"');
        }
        doc.push(']');
        assert_eq!(doc.len(), target);

        let value =
            bind_json_literal(&doc, &ColumnType::Json, "doc").expect("must bind at exact limit");

        let schema = TableSchema::new(
            "docs",
            vec![
                crate::catalog::ColumnDef::new("embedding", ColumnType::Vector(2), false),
                crate::catalog::ColumnDef::new("doc", ColumnType::Json, true),
            ],
        );
        let values = vec![crate::row_codec::Value::Vector(vec![0.1, 0.2]), value];
        crate::row_codec::encode_scalar_columns(&schema, &values)
            .expect("bind_json_literal output must always fit the scalar payload budget");
    }

    #[test]
    fn binds_insert_leaving_nullable_column_null_when_omitted() {
        let bound = bind_insert_sql(
            "INSERT INTO documents (id, embedding, body) VALUES (1, '[0.1,0.2,0.3]', 'hello') USING OPERATION_ID 'op-0001'",
        )
        .expect("bind_insert should succeed");
        assert_eq!(
            bound.values,
            vec![
                crate::row_codec::Value::Vector(vec![0.1, 0.2, 0.3]),
                crate::row_codec::Value::Text("hello".to_string()),
                crate::row_codec::Value::Null,
            ]
        );
    }

    #[test]
    fn rejects_insert_missing_id_pseudo_column() {
        let err = bind_insert_sql(
            "INSERT INTO documents (embedding, body) VALUES ('[0.1,0.2,0.3]', 'hello') USING OPERATION_ID 'op-0001'",
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    #[test]
    fn rejects_insert_id_value_out_of_u64_range() {
        let err = bind_insert_sql(
            "INSERT INTO documents (id, embedding, body) VALUES (18446744073709551616, '[0.1,0.2,0.3]', 'hello') USING OPERATION_ID 'op-0001'",
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    #[test]
    fn rejects_insert_unknown_column() {
        let err = bind_insert_sql(
            "INSERT INTO documents (id, embedding, nope) VALUES (1, '[0.1,0.2,0.3]', 'x') USING OPERATION_ID 'op-0001'",
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "42703");
    }

    #[test]
    fn rejects_insert_type_mismatch_number_for_text_column() {
        let err = bind_insert_sql(
            "INSERT INTO documents (id, embedding, body) VALUES (1, '[0.1,0.2,0.3]', 42) USING OPERATION_ID 'op-0001'",
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    #[test]
    fn rejects_insert_type_mismatch_string_for_vector_column_wrong_dim() {
        let err = bind_insert_sql(
            "INSERT INTO documents (id, embedding, body) VALUES (1, '[0.1,0.2]', 'hello') USING OPERATION_ID 'op-0001'",
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    #[test]
    fn rejects_insert_missing_non_nullable_column() {
        let err = bind_insert_sql(
            "INSERT INTO documents (id, embedding) VALUES (1, '[0.1,0.2,0.3]') USING OPERATION_ID 'op-0001'",
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "23502");
    }

    #[test]
    fn rejects_insert_duplicate_column_in_list() {
        let err = bind_insert_sql(
            "INSERT INTO documents (id, id) VALUES (1, 2) USING OPERATION_ID 'op-0001'",
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    // --- bind_delete（SQL-18、TASK-191） ----------------------------------------

    fn bind_delete_sql(sql: &str) -> Result<BoundDelete, SqlSurfaceError> {
        let lookup = FakeCatalog {
            tables: ["documents"].into_iter().collect(),
        };
        let stmt = crate::sql::allowlist::validate_delete(
            sql,
            &lookup,
            crate::recovery::required_op_id::LedgerMode::Ledgered,
        )
        .expect("must pass allowlist");
        bind_delete(&stmt)
    }

    #[test]
    fn bind_delete_accepts_valid_id() {
        let bound =
            bind_delete_sql("DELETE FROM documents WHERE id = 1 USING OPERATION_ID 'op-0001'")
                .expect("bind_delete should succeed");
        assert_eq!(bound.table, "documents");
        assert_eq!(bound.id, 1);
        assert_eq!(
            bound.operation_id.as_ref().map(OperationId::as_str),
            Some("op-0001")
        );
    }

    #[test]
    fn bind_delete_rejects_id_overflowing_u64() {
        // 構文解析（`expect_number`）は桁数を制限しないため、`u64` の範囲外は
        // bind 段で明示的に検出する必要がある（許可リストを直接構築して固定）。
        let stmt = ValidatedDelete {
            table_name: "documents".to_string(),
            id_literal: "18446744073709551616".to_string(),
            operation_id: Some(OperationId::parse("op-0001").expect("valid operation_id")),
            returning: None,
        };
        let err = bind_delete(&stmt).unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    #[test]
    fn bind_delete_rejects_decimal_id() {
        // 構文解析は `WHERE id = 1.5` の小数形を `Token::Number("1.5")` として
        // 通過させうる（字句解析は小数を数値として許容するため）。`u64` への
        // 解釈不能は bind 段で明示的に拒否する。
        let stmt = ValidatedDelete {
            table_name: "documents".to_string(),
            id_literal: "1.5".to_string(),
            operation_id: Some(OperationId::parse("op-0001").expect("valid operation_id")),
            returning: None,
        };
        let err = bind_delete(&stmt).unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    // --- bind_predicate_delete（述語つき DELETE、Issue #870・TASK-192・SQL-19） ---

    fn bind_predicate_delete_sql(sql: &str) -> Result<BoundPredicateDelete, SqlSurfaceError> {
        let lookup = FakeCatalog {
            tables: ["documents"].into_iter().collect(),
        };
        let stmt = crate::sql::allowlist::validate_delete_statement(
            sql,
            &lookup,
            crate::recovery::required_op_id::LedgerMode::Ledgered,
        )
        .expect("must pass allowlist");
        let pd = match stmt {
            crate::sql::allowlist::DeleteStatement::Predicate(pd) => pd,
            crate::sql::allowlist::DeleteStatement::SingleRow(_) => {
                panic!("must classify as predicate form")
            }
        };
        bind_predicate_delete(
            &pd,
            &docs_schema(),
            &crate::sql::udf_call::UdfRegistry::default(),
        )
    }

    #[test]
    fn bind_predicate_delete_maps_equality_and_prefix_predicates_to_metadata_filters() {
        let bound = bind_predicate_delete_sql(
            "DELETE FROM documents WHERE lang = 'ja' AND body LIKE 'src/%' USING OPERATION_ID 'op-0001'",
        )
        .expect("bind_predicate_delete should succeed");
        assert_eq!(bound.table, "documents");
        assert_eq!(bound.metadata_filters.len(), 2);
        assert!(bound.expr_filters.is_empty());
        assert_eq!(
            bound.operation_id.as_ref().map(OperationId::as_str),
            Some("op-0001")
        );
    }

    #[test]
    fn bind_predicate_delete_maps_comparison_predicate_to_expr_filters() {
        let bound = bind_predicate_delete_sql(
            "DELETE FROM documents WHERE id > 5 USING OPERATION_ID 'op-0001'",
        )
        .expect("bind_predicate_delete should succeed");
        assert!(bound.metadata_filters.is_empty());
        assert_eq!(bound.expr_filters.len(), 1);
    }

    #[test]
    fn bind_predicate_delete_accepts_visible_only_where() {
        let bound = bind_predicate_delete_sql(
            "DELETE FROM documents WHERE visible() USING OPERATION_ID 'op-0001'",
        )
        .expect("visible()-only is accepted (SQL-36, Issue #1744)");
        assert!(bound.metadata_filters.is_empty());
        assert!(bound.expr_filters.is_empty());
        assert!(bound.or_filters.is_empty());
    }

    /// SQL-36・SQL-41（Issue #1744）: 恒真形は束縛に成功し、フィルタは空または恒真群になる。
    #[test]
    fn bind_predicate_delete_accepts_where_true_forms() {
        for w in [
            "TRUE",
            "TRUE AND TRUE",
            "(TRUE OR FALSE)",
            "lang = 'ja' OR TRUE",
        ] {
            let sql = format!("DELETE FROM documents WHERE {w} USING OPERATION_ID 'op-0001'");
            bind_predicate_delete_sql(&sql).unwrap_or_else(|e| panic!("{w}: {e:?}"));
        }
    }

    #[test]
    fn bind_predicate_delete_accepts_visible_twice() {
        let bound = bind_predicate_delete_sql(
            "DELETE FROM documents WHERE visible() AND visible() USING OPERATION_ID 'op-0001'",
        )
        .expect("visible() AND visible() is accepted (SQL-36, Issue #1744)");
        assert!(bound.metadata_filters.is_empty());
        assert!(bound.expr_filters.is_empty());
    }

    #[test]
    fn bind_predicate_delete_accepts_visible_combined_with_predicate() {
        let bound = bind_predicate_delete_sql(
            "DELETE FROM documents WHERE visible() AND lang = 'ja' USING OPERATION_ID 'op-0001'",
        )
        .expect("bind_predicate_delete should succeed");
        assert_eq!(bound.metadata_filters.len(), 1);
    }

    #[test]
    fn rejects_predicate_delete_unknown_column() {
        let err = bind_predicate_delete_sql(
            "DELETE FROM documents WHERE ghost = 'x' USING OPERATION_ID 'op-0001'",
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "42703");
    }

    #[test]
    fn rejects_predicate_delete_vector_column_predicate() {
        let err = bind_predicate_delete_sql(
            "DELETE FROM documents WHERE embedding = 'x' USING OPERATION_ID 'op-0001'",
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    #[test]
    fn bind_predicate_delete_rejects_metadata_filter_count_over_limit() {
        // 字句解析のトークン上限に先に当たらないよう、許可リストを直接構築する
        // （`declarative_filter::check_filter_count_accepts_at_limit_and_rejects_over_limit`
        // と同じ手法。`MAX_METADATA_FILTERS` = 256）。
        let where_predicates: Vec<WherePredicate> = (0
            ..=crate::declarative_filter::MAX_METADATA_FILTERS)
            .map(|i| WherePredicate::Equality {
                column: "lang".to_string(),
                value: format!("v{i}"),
            })
            .collect();
        let stmt = ValidatedPredicateDelete {
            table_name: "documents".to_string(),
            where_predicates,
            operation_id: Some(OperationId::parse("op-0001").expect("valid operation_id")),
            returning: None,
            partitioned: None,
        };
        let err = bind_predicate_delete(
            &stmt,
            &docs_schema(),
            &crate::sql::udf_call::UdfRegistry::default(),
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "54000");
    }

    /// 元の等値条件 `plain` 件＋行値比較 `(lang, body) = (..)`（等価 2 葉へ展開）の述語削除を束縛する
    /// （Issue #3256。展開葉は別呼び出しで束縛されるため、合算の件数上限を検査する）。
    fn bind_delete_with_row_compare(plain: usize) -> Result<BoundPredicateDelete, SqlSurfaceError> {
        use crate::sql::udf_call::Expr;
        let mut where_predicates: Vec<WherePredicate> = (0..plain)
            .map(|i| WherePredicate::Equality {
                column: "lang".to_string(),
                value: format!("v{i}"),
            })
            .collect();
        where_predicates.push(WherePredicate::RowCompare {
            lhs: vec![
                Expr::Ident("lang".to_string()),
                Expr::Ident("body".to_string()),
            ],
            op: crate::sql::udf_call::ArrayCmpOp::Eq,
            rhs: vec![Expr::String("a".to_string()), Expr::String("b".to_string())],
        });
        let stmt = ValidatedPredicateDelete {
            table_name: "documents".to_string(),
            where_predicates,
            operation_id: Some(OperationId::parse("op-0001").expect("valid operation_id")),
            returning: None,
            partitioned: None,
        };
        bind_predicate_delete(
            &stmt,
            &docs_schema(),
            &crate::sql::udf_call::UdfRegistry::default(),
        )
    }

    #[test]
    fn row_compare_expansion_counts_toward_metadata_filter_limit() {
        let max = crate::declarative_filter::MAX_METADATA_FILTERS;
        // 元 254 件＋展開 2 件 = 上限ちょうど（受理）、元 255 件＋展開 2 件 = 257（拒否）。
        assert!(bind_delete_with_row_compare(max - 2).is_ok());
        let err = bind_delete_with_row_compare(max - 1).unwrap_err();
        assert_eq!(err.wire_code(), "54000");
    }

    /// R1: 同一述語・同一スキーマで `bind_predicate_delete` の
    /// `metadata_filters`／`expr_filters` が `bind_scan`（広域取得、Issue #454）
    /// のものと構造的に一致することを機械検証する（第 2 の述語評価器を作らない
    /// 契約の固定）。
    #[test]
    fn bind_predicate_delete_matches_bind_scan_for_same_predicate_text() {
        let lookup = FakeCatalog {
            tables: ["documents"].into_iter().collect(),
        };
        let predicate_text = "lang = 'ja' AND id > 5";

        let delete_bound = bind_predicate_delete_sql(&format!(
            "DELETE FROM documents WHERE {predicate_text} USING OPERATION_ID 'op-0001'"
        ))
        .expect("bind_predicate_delete should succeed");

        let scan_stmt = match crate::sql::allowlist::validate_sql(
            &format!("SELECT id FROM documents WHERE {predicate_text} LIMIT 1"),
            &lookup,
        )
        .expect("SELECT ... LIMIT should be accepted as a scan statement")
        {
            crate::sql::allowlist::Statement::Scan(scan) => scan,
            other => panic!("must classify as Statement::Scan, got {other:?}"),
        };
        let scan_bound = bind_scan(
            &scan_stmt,
            &docs_schema(),
            &crate::sql::udf_call::UdfRegistry::default(),
        )
        .expect("bind_scan should succeed");

        assert_eq!(delete_bound.metadata_filters, scan_bound.metadata_filters);
        assert_eq!(delete_bound.expr_filters, scan_bound.expr_filters);
    }

    // --- bind_update（SQL-17、TASK-191） ----------------------------------------

    fn bind_update_sql(sql: &str) -> Result<BoundUpdate, SqlSurfaceError> {
        let lookup = FakeCatalog {
            tables: ["documents"].into_iter().collect(),
        };
        let stmt = crate::sql::allowlist::validate_update(
            sql,
            &lookup,
            crate::recovery::required_op_id::LedgerMode::Ledgered,
        )
        .expect("must pass allowlist");
        bind_update(&stmt, &docs_schema())
    }

    #[test]
    fn binds_update_of_text_column() {
        let bound = bind_update_sql(
            "UPDATE documents SET lang = 'en' WHERE id = 1 USING OPERATION_ID 'op-0001'",
        )
        .expect("bind_update should succeed");
        assert_eq!(bound.table, "documents");
        assert_eq!(bound.id, 1);
        assert_eq!(
            bound.operation_id.as_ref().map(OperationId::as_str),
            Some("op-0001")
        );
        // `lang` は `docs_schema()` の列順で index 2（embedding=0, body=1, lang=2）。
        assert_eq!(
            bound.assignments,
            vec![(2, crate::row_codec::Value::Text("en".to_string()))]
        );
    }

    /// `SET <col> = NULL`（Issue #1524・SQL-41）: nullable 列は `Value::Null`、
    /// 非 nullable 列（VECTOR を含む）は `23502`、nullable な VECTOR 列は `Value::Null`（Issue #2042）。
    #[test]
    fn binds_update_set_null_by_column_nullability() {
        let bound = bind_update_sql(
            "UPDATE documents SET lang = NULL WHERE id = 1 USING OPERATION_ID 'op-0001'",
        )
        .expect("nullable column accepts NULL");
        assert_eq!(bound.assignments, vec![(2, crate::row_codec::Value::Null)]);
        let err = bind_update_sql(
            "UPDATE documents SET body = NULL WHERE id = 1 USING OPERATION_ID 'op-0001'",
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "23502");
        let err = bind_update_sql(
            "UPDATE documents SET embedding = NULL WHERE id = 1 USING OPERATION_ID 'op-0001'",
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "23502");
    }

    /// 述語形・分割実行が共有する束縛でも同じ検査が効く（Issue #1524）。
    #[test]
    fn bind_update_form_predicate_arm_set_null_by_column_nullability() {
        match bind_update_form_sql(
            "UPDATE documents SET lang = NULL WHERE body = 'x' USING OPERATION_ID 'op-0001'",
        )
        .expect("nullable column accepts NULL")
        {
            BoundUpdateForm::Predicate(p) => {
                assert_eq!(p.assignments(), &[(2, crate::row_codec::Value::Null)]);
            }
            BoundUpdateForm::Single(_) => panic!("expected Predicate variant"),
        }
        let err = match bind_update_form_sql(
            "UPDATE documents SET body = NULL WHERE lang = 'ja' USING OPERATION_ID 'op-0001'",
        ) {
            Err(e) => e,
            Ok(_) => panic!("NOT NULL column must reject NULL"),
        };
        assert_eq!(err.wire_code(), "23502");
    }

    #[test]
    fn binds_update_of_vector_column_with_matching_dim() {
        let bound = bind_update_sql(
            "UPDATE documents SET embedding = '[0.1,0.2,0.3]' WHERE id = 1 USING OPERATION_ID 'op-0001'",
        )
        .expect("bind_update should succeed");
        assert_eq!(
            bound.assignments,
            vec![(0, crate::row_codec::Value::Vector(vec![0.1, 0.2, 0.3]))]
        );
    }

    #[test]
    fn binds_update_of_multiple_columns_preserving_declared_order() {
        let bound = bind_update_sql(
            "UPDATE documents SET lang = 'ja', body = 'x' WHERE id = 1 USING OPERATION_ID 'op-0001'",
        )
        .expect("bind_update should succeed");
        // 宣言順（lang → body）を保持し、スキーマ列順（body=1 → lang=2）へは
        // 並べ替えない（部分更新の正規化基準。BoundUpdate ドキュメンテーション
        // コメント参照）。
        assert_eq!(
            bound.assignments,
            vec![
                (2, crate::row_codec::Value::Text("ja".to_string())),
                (1, crate::row_codec::Value::Text("x".to_string())),
            ]
        );
    }

    #[test]
    fn bind_update_is_partial_and_omits_unset_columns() {
        let bound = bind_update_sql(
            "UPDATE documents SET lang = 'en' WHERE id = 1 USING OPERATION_ID 'op-0001'",
        )
        .expect("bind_update should succeed");
        // SET で指定していない列（embedding・body）は assignments に一切現れない
        // （部分更新。INSERT の Null 埋め全列ベクトルとは異なる契約）。
        assert_eq!(bound.assignments.len(), 1);
        assert!(bound
            .assignments
            .iter()
            .all(|(idx, _)| *idx != 0 && *idx != 1));
    }

    #[test]
    fn rejects_update_vector_column_with_dim_mismatch() {
        let err = bind_update_sql(
            "UPDATE documents SET embedding = '[0.1,0.2]' WHERE id = 1 USING OPERATION_ID 'op-0001'",
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    #[test]
    fn rejects_update_vector_column_with_number_literal() {
        let err = bind_update_sql(
            "UPDATE documents SET embedding = 5 WHERE id = 1 USING OPERATION_ID 'op-0001'",
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    #[test]
    fn rejects_update_text_column_with_number_literal() {
        let err = bind_update_sql(
            "UPDATE documents SET lang = 5 WHERE id = 1 USING OPERATION_ID 'op-0001'",
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    #[test]
    fn rejects_update_unknown_column() {
        let err = bind_update_sql(
            "UPDATE documents SET ghost = 'x' WHERE id = 1 USING OPERATION_ID 'op-0001'",
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "42703");
    }

    #[test]
    fn rejects_update_duplicate_column_in_set_clause() {
        let err = bind_update_sql(
            "UPDATE documents SET lang = 'en', lang = 'ja' WHERE id = 1 USING OPERATION_ID 'op-0001'",
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    #[test]
    fn rejects_update_set_id_pseudo_column() {
        let err = bind_update_sql(
            "UPDATE documents SET id = 5 WHERE id = 1 USING OPERATION_ID 'op-0001'",
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "42601");
    }

    #[test]
    fn rejects_update_set_tenant_id_column() {
        let err = bind_update_sql(
            "UPDATE documents SET tenant_id = 'evil' WHERE id = 1 USING OPERATION_ID 'op-0001'",
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "42601");
    }

    #[test]
    fn rejects_update_set_visibility_column() {
        let err = bind_update_sql(
            "UPDATE documents SET visibility = 'public' WHERE id = 1 USING OPERATION_ID 'op-0001'",
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "42601");
    }

    #[test]
    fn rejects_update_id_out_of_u64_range() {
        let err = bind_update_sql(
            "UPDATE documents SET lang = 'en' WHERE id = 99999999999999999999 USING OPERATION_ID 'op-0001'",
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    // --- bind_update_form（SQL-19、TASK-192・Issue #869） -----------------------

    fn bind_update_form_sql(sql: &str) -> Result<BoundUpdateForm, SqlSurfaceError> {
        let lookup = FakeCatalog {
            tables: ["documents"].into_iter().collect(),
        };
        let stmt = crate::sql::allowlist::validate_update_form(
            sql,
            &lookup,
            crate::recovery::required_op_id::LedgerMode::Ledgered,
        )
        .expect("must pass allowlist");
        bind_update_form(
            &stmt,
            &docs_schema(),
            &crate::sql::udf_call::UdfRegistry::default(),
        )
    }

    #[test]
    fn bind_update_form_single_arm_matches_bind_update() {
        let sql = "UPDATE documents SET lang = 'en' WHERE id = 1 USING OPERATION_ID 'op-0001'";
        let via_bind_update = bind_update_sql(sql).expect("bind_update must succeed");
        let via_form = bind_update_form_sql(sql).expect("bind_update_form must succeed");
        match via_form {
            BoundUpdateForm::Single(bound) => assert_eq!(bound, via_bind_update),
            BoundUpdateForm::Predicate(_) => panic!("expected Single variant"),
        }
    }

    #[test]
    fn bind_update_form_predicate_arm_binds_equality_metadata_filter() {
        let bound = bind_update_form_sql(
            "UPDATE documents SET body = 'x' WHERE lang = 'ja' USING OPERATION_ID 'op-0001'",
        )
        .expect("predicate-form UPDATE must bind");
        match bound {
            BoundUpdateForm::Predicate(p) => {
                assert_eq!(p.metadata_filters().len(), 1);
                assert!(p.expr_filters().is_empty());
                assert_eq!(
                    p.assignments(),
                    &[(1, crate::row_codec::Value::Text("x".to_string()))]
                );
            }
            BoundUpdateForm::Single(_) => panic!("expected Predicate variant"),
        }
    }

    #[test]
    fn bind_update_form_predicate_arm_binds_expression_filter_for_id_comparison() {
        let bound = bind_update_form_sql(
            "UPDATE documents SET body = 'x' WHERE id > 10 USING OPERATION_ID 'op-0001'",
        )
        .expect("id > 10 must bind as an expression filter");
        match bound {
            BoundUpdateForm::Predicate(p) => {
                assert!(p.metadata_filters().is_empty());
                assert_eq!(p.expr_filters().len(), 1);
            }
            BoundUpdateForm::Single(_) => panic!("expected Predicate variant"),
        }
    }

    #[test]
    fn bind_update_form_predicate_arm_rejects_set_of_id_column() {
        let lookup = FakeCatalog {
            tables: ["documents"].into_iter().collect(),
        };
        let stmt = crate::sql::allowlist::validate_update_form(
            "UPDATE documents SET id = '5' WHERE lang = 'ja' USING OPERATION_ID 'op-0001'",
            &lookup,
            crate::recovery::required_op_id::LedgerMode::Ledgered,
        )
        .expect("must pass allowlist");
        let err = bind_update_form(
            &stmt,
            &docs_schema(),
            &crate::sql::udf_call::UdfRegistry::default(),
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "42601");
    }

    #[test]
    fn bind_update_form_predicate_arm_rejects_vector_column_predicate() {
        let lookup = FakeCatalog {
            tables: ["documents"].into_iter().collect(),
        };
        let stmt = crate::sql::allowlist::validate_update_form(
            "UPDATE documents SET body = 'x' WHERE embedding = 'x' USING OPERATION_ID 'op-0001'",
            &lookup,
            crate::recovery::required_op_id::LedgerMode::Ledgered,
        )
        .expect("must pass allowlist");
        let err = bind_update_form(
            &stmt,
            &docs_schema(),
            &crate::sql::udf_call::UdfRegistry::default(),
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    #[test]
    fn bind_update_form_predicate_arm_accepts_visible_only_where() {
        let lookup = FakeCatalog {
            tables: ["documents"].into_iter().collect(),
        };
        let stmt = crate::sql::allowlist::validate_update_form(
            "UPDATE documents SET body = 'x' WHERE visible() USING OPERATION_ID 'op-0001'",
            &lookup,
            crate::recovery::required_op_id::LedgerMode::Ledgered,
        )
        .expect("must pass allowlist");
        let bound = bind_update_form(
            &stmt,
            &docs_schema(),
            &crate::sql::udf_call::UdfRegistry::default(),
        )
        .expect("visible()-only is accepted (SQL-36, Issue #1744)");
        assert!(matches!(bound, BoundUpdateForm::Predicate(_)));
    }

    #[test]
    fn bind_update_form_predicate_arm_rejects_id_equality_with_non_numeric_literal() {
        // `WHERE id = 'x'` は id 単純形の 3 トークン一致（`Number` 期待）に外れて
        // 述語形へ流れる。疑似列 `id` × 文字列リテラルは数値リテラル形と同じ文法で
        // 解釈され（Issue #1431・SQL-24）、解釈できない `'x'` は `22P02` で拒否する
        // （従来は `id` を未知列として `22000`）。
        let err = bind_update_form_sql(
            "UPDATE documents SET body = 'x' WHERE id = 'x' USING OPERATION_ID 'op-0001'",
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "22P02");
    }

    #[test]
    fn bound_predicate_update_new_round_trips_through_accessors() {
        // `BoundPredicateUpdate::new` は `pub(crate)` の raw constructor
        // （codex-review 指摘・PR #985 是正）であり、意味論検証（SET 対象列・
        // 無条件更新拒否・`operation_id` 必須化）は行わない契約のまま。
        // 本テストはアクセサーの往復のみを検証し、「空フィルタが安全に構築できる
        // 公開 API がある」ことは意味しない（crate 外からの直接構築は不可能）。
        let bound = BoundPredicateUpdate::new(
            "documents".to_string(),
            vec![(1, crate::row_codec::Value::Text("x".to_string()))],
            vec![],
            vec![],
            vec![],
            vec![],
            Some(OperationId::parse("op-0001").expect("valid operation_id")),
        );
        assert_eq!(bound.table(), "documents");
        assert_eq!(
            bound.assignments(),
            &[(1, crate::row_codec::Value::Text("x".to_string()))]
        );
        assert!(bound.metadata_filters().is_empty());
        assert!(bound.expr_filters().is_empty());
        assert_eq!(
            bound.operation_id().map(OperationId::as_str),
            Some("op-0001")
        );
    }

    // --- DmlLimits・
    // check_dml_affected_rows_with_limit・validate_dml_row_limit
    // （既定は上限なし＝`None`。CLI 明示指定時のみ `Some` で有効化） ---------

    #[test]
    fn check_dml_affected_rows_with_limit_none_always_accepts() {
        // 既定（CLI 未指定）は上限なし。大きな件数でも常に成功する
        // （資源上限は `tenant::MAX_SCANNED_ROWS` 側が別途担保する）。
        assert!(check_dml_affected_rows_with_limit(0, None).is_ok());
        assert!(check_dml_affected_rows_with_limit(1_000_000, None).is_ok());
    }

    #[test]
    fn check_dml_affected_rows_with_limit_some_accepts_up_to_limit_and_rejects_over_limit() {
        let limit = std::num::NonZeroUsize::new(5).expect("5 is nonzero");
        assert!(check_dml_affected_rows_with_limit(5, Some(limit)).is_ok());
        let err = check_dml_affected_rows_with_limit(6, Some(limit)).unwrap_err();
        assert_eq!(err.wire_code(), "54000");
    }

    #[test]
    fn check_dml_affected_rows_with_limit_some_accepts_zero_count() {
        let limit = std::num::NonZeroUsize::new(5).expect("5 is nonzero");
        assert!(check_dml_affected_rows_with_limit(0, Some(limit)).is_ok());
    }

    #[test]
    fn dml_limits_default_is_unset_no_cap() {
        // 汎用 RDB との整合のため既定は上限なし（上限は CLI 明示指定時のみ）。
        let limits = DmlLimits::default();
        assert_eq!(limits.max_affected_rows, None);
        assert_eq!(limits.max_insert_rows_per_statement, None);
    }

    #[test]
    fn partitioned_dml_limits_default_matches_adr_and_validates() {
        let d = PartitionedDmlLimits::default();
        assert_eq!(d.chunk_rows.get(), 1_000);
        assert_eq!(d.scan_budget_rows.get(), 100_000);
        assert_eq!(d.max_writer_hold, std::time::Duration::from_secs(1));
        assert_eq!(d.chunk_interval, std::time::Duration::ZERO);
        assert_eq!(d.max_run_time, std::time::Duration::ZERO);
        assert_eq!(d.interrupted_record_limit.get(), 1_000);
        assert_eq!(d.max_jobs_per_tenant.get(), 1);
        assert_eq!(d.max_jobs_total.get(), 4);
        assert!(d.validate().is_ok());
    }

    #[test]
    fn partitioned_dml_limit_validators_enforce_boundaries() {
        assert!(validate_partitioned_chunk_rows(0).is_err());
        assert!(validate_partitioned_chunk_rows(1).is_ok());
        assert!(validate_partitioned_chunk_rows(1_000_000).is_ok());
        assert!(validate_partitioned_chunk_rows(1_000_001).is_err());
        assert!(validate_partitioned_scan_budget(0).is_err());
        assert!(validate_partitioned_scan_budget(1).is_ok());
        assert!(validate_partitioned_scan_budget(crate::tenant::MAX_SCANNED_ROWS).is_ok());
        assert!(validate_partitioned_scan_budget(crate::tenant::MAX_SCANNED_ROWS + 1).is_err());
        assert!(validate_partitioned_max_hold_ms(99).is_err());
        assert!(validate_partitioned_max_hold_ms(100).is_ok());
        assert!(validate_partitioned_max_hold_ms(5_000).is_ok());
        assert!(validate_partitioned_max_hold_ms(5_001).is_err());
        assert!(validate_partitioned_chunk_interval_ms(0).is_ok());
        assert!(validate_partitioned_chunk_interval_ms(60_000).is_ok());
        assert!(validate_partitioned_chunk_interval_ms(60_001).is_err());
        assert!(validate_partitioned_chunk_interval_ms(u64::MAX).is_err());
        assert!(validate_partitioned_max_run_ms(0).is_ok());
        assert!(validate_partitioned_max_run_ms(86_400_000).is_ok());
        assert!(validate_partitioned_max_run_ms(86_400_001).is_err());
        assert!(validate_partitioned_max_run_ms(u64::MAX).is_err());
        assert_eq!(
            MAX_PARTITIONED_CHUNK_INTERVAL_MS,
            crate::storage::MAX_WRITE_LOCK_WAIT_MS
        );
    }

    #[test]
    fn partitioned_dml_limits_validate_rejects_out_of_range_fields() {
        let l = PartitionedDmlLimits {
            max_writer_hold: std::time::Duration::from_millis(5_001),
            ..PartitionedDmlLimits::default()
        };
        assert!(l.validate().is_err());
        let l = PartitionedDmlLimits {
            chunk_interval: std::time::Duration::from_millis(60_001),
            ..PartitionedDmlLimits::default()
        };
        let msg = l.validate().expect_err("out of range").to_string();
        assert!(msg.contains("partitioned chunk interval ms"));
        let l = PartitionedDmlLimits {
            max_run_time: std::time::Duration::from_millis(86_400_001),
            ..PartitionedDmlLimits::default()
        };
        let msg = l.validate().expect_err("out of range").to_string();
        assert!(msg.contains("partitioned max run ms"));
        let l = PartitionedDmlLimits {
            interrupted_record_limit: std::num::NonZeroU64::MAX,
            ..PartitionedDmlLimits::default()
        };
        let err = l.validate().expect_err("out of range");
        let msg = err.to_string();
        assert!(msg.contains("out of range"));
    }

    #[test]
    fn partitioned_dml_max_jobs_boundaries_and_combination_constraint() {
        assert!(validate_partitioned_max_jobs("x", 0).is_err());
        assert!(validate_partitioned_max_jobs("x", 1).is_ok());
        assert!(validate_partitioned_max_jobs("x", MAX_PARTITIONED_JOBS).is_ok());
        assert!(validate_partitioned_max_jobs("x", MAX_PARTITIONED_JOBS + 1).is_err());
        assert!(validate_partitioned_interrupted_record_limit(0).is_err());
        assert!(validate_partitioned_interrupted_record_limit(1).is_ok());
        assert!(validate_partitioned_interrupted_record_limit(1_000_001).is_err());
        let nz = |n: usize| std::num::NonZeroUsize::new(n).expect("non-zero");
        let ok = PartitionedDmlLimits {
            max_jobs_per_tenant: nz(2),
            max_jobs_total: nz(2),
            ..PartitionedDmlLimits::default()
        };
        assert!(ok.validate().is_ok());
        let bad = PartitionedDmlLimits {
            max_jobs_per_tenant: nz(3),
            max_jobs_total: nz(2),
            ..PartitionedDmlLimits::default()
        };
        assert!(bad.validate().is_err());
    }

    #[test]
    fn validate_dml_row_limit_accepts_boundary_values() {
        assert_eq!(
            validate_dml_row_limit(MIN_DML_ROW_LIMIT).map(std::num::NonZeroUsize::get),
            Ok(MIN_DML_ROW_LIMIT)
        );
        assert_eq!(
            validate_dml_row_limit(MAX_DML_ROW_LIMIT).map(std::num::NonZeroUsize::get),
            Ok(MAX_DML_ROW_LIMIT)
        );
    }

    #[test]
    fn validate_dml_row_limit_rejects_zero_and_over_upper_bound() {
        assert!(validate_dml_row_limit(0).is_err());
        assert!(validate_dml_row_limit(MAX_DML_ROW_LIMIT + 1).is_err());
    }

    #[test]
    fn max_dml_row_limit_matches_max_scanned_rows() {
        // 上限は総走査行数上限（`tenant::MAX_SCANNED_ROWS`）と同値であること
        // を固定し、値のドリフトを検知する。
        assert_eq!(MAX_DML_ROW_LIMIT, crate::tenant::MAX_SCANNED_ROWS);
    }

    /// Issue #1517: 他定数を参照しない独立定数としての現行値を固定する
    /// （SQL-34・SQL-46）。値を変える場合は設定化 Issue（#1549／#1555 等）で
    /// 意図的に変更すること。
    #[test]
    fn max_dml_row_limit_is_fixed_at_current_default() {
        assert_eq!(MAX_DML_ROW_LIMIT, 1_000_000);
    }

    // --- bind_insert_form: 形判別（TASK-120・INDEX-1, INDEX-2） -----------------

    fn file_docs_schema() -> TableSchema {
        TableSchema::new(
            "documents",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(3), false),
                ColumnDef::new("path", ColumnType::Text, false),
                ColumnDef::new("body", ColumnType::Text, false),
                ColumnDef::new("lang", ColumnType::Text, true),
            ],
        )
    }

    fn bind_insert_form_sql_with_schema(
        sql: &str,
        schema: &TableSchema,
    ) -> Result<BoundInsertForm, SqlSurfaceError> {
        let lookup = FakeCatalog {
            tables: ["documents"].into_iter().collect(),
        };
        let stmt = crate::sql::allowlist::validate_insert(
            sql,
            &lookup,
            crate::recovery::required_op_id::LedgerMode::Ledgered,
        )
        .expect("must pass allowlist");
        bind_insert_form(&stmt, schema)
    }

    #[test]
    fn bind_insert_form_detects_file_form_without_id_or_vector_column() {
        let bound = bind_insert_form_sql_with_schema(
            "INSERT INTO documents (path, body) VALUES ('a.txt', 'hello world') USING OPERATION_ID 'op-file-1'",
            &file_docs_schema(),
        )
        .expect("bind_insert_form should succeed");
        match bound {
            BoundInsertForm::File(f) => {
                assert_eq!(f.table, "documents");
                assert_eq!(f.path, "a.txt");
                assert_eq!(f.body, "hello world");
                assert_eq!(f.vector_column_index, 0);
                assert_eq!(f.path_column_index, 1);
                assert_eq!(f.body_column_index, 2);
                // `path`/`body`/VECTOR 列の位置は本文全文を保持しない
                // （チャンク数分の複製増幅の防止）。
                assert_eq!(
                    f.template_values.get(f.vector_column_index),
                    Some(&crate::row_codec::Value::Null)
                );
                assert_eq!(
                    f.template_values.get(f.path_column_index),
                    Some(&crate::row_codec::Value::Null)
                );
                assert_eq!(
                    f.template_values.get(f.body_column_index),
                    Some(&crate::row_codec::Value::Null)
                );
            }
            other => panic!("expected file form, got {other:?}"),
        }
    }

    #[test]
    fn bind_insert_form_detects_row_form_with_id_and_vector_column() {
        let bound = bind_insert_form_sql_with_schema(
            "INSERT INTO documents (id, embedding, path, body) VALUES (1, '[0.1,0.2,0.3]', 'a.txt', 'hello') USING OPERATION_ID 'op-row-1'",
            &file_docs_schema(),
        )
        .expect("bind_insert_form should succeed");
        match bound {
            BoundInsertForm::Row(r) => {
                assert_eq!(r.id, 1);
            }
            other => panic!("expected row form, got {other:?}"),
        }
    }

    #[test]
    fn bind_insert_form_treats_id_plus_path_body_as_row_form_and_fails_without_vector() {
        // path/body を指定していても id を同時指定した場合は行形として扱われ、
        // 行形の既存検証（embedding 未提供で 22000）にそのまま倒れる。
        let err = bind_insert_form_sql_with_schema(
            "INSERT INTO documents (id, path, body) VALUES (1, 'a.txt', 'hello') USING OPERATION_ID 'op-row-2'",
            &file_docs_schema(),
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "23502");
    }

    #[test]
    fn bind_insert_form_treats_vector_plus_path_body_as_row_form_and_fails_without_id() {
        // VECTOR 列を同時指定した場合も行形として扱われ、id 未提供で 22000 になる。
        let err = bind_insert_form_sql_with_schema(
            "INSERT INTO documents (embedding, path, body) VALUES ('[0.1,0.2,0.3]', 'a.txt', 'hello') USING OPERATION_ID 'op-row-3'",
            &file_docs_schema(),
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    #[test]
    fn bind_insert_form_file_form_missing_body_falls_back_to_row_form_and_fails() {
        // path のみ・body 欠落は行形へフォールバックし、id 未提供で 22000 になる
        // （黙って file 形へ丸めない）。
        let err = bind_insert_form_sql_with_schema(
            "INSERT INTO documents (path) VALUES ('a.txt') USING OPERATION_ID 'op-row-4'",
            &file_docs_schema(),
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    #[test]
    fn bind_insert_form_file_form_copies_other_text_column_into_template_values() {
        let bound = bind_insert_form_sql_with_schema(
            "INSERT INTO documents (path, body, lang) VALUES ('a.txt', 'hello', 'ja') USING OPERATION_ID 'op-file-2'",
            &file_docs_schema(),
        )
        .expect("bind_insert_form should succeed");
        match bound {
            BoundInsertForm::File(f) => {
                assert_eq!(
                    f.template_values.get(3),
                    Some(&crate::row_codec::Value::Text("ja".to_string()))
                );
            }
            other => panic!("expected file form, got {other:?}"),
        }
    }

    #[test]
    // codex-review P1 指摘（PR #1007・Issue #882・`crates/engine/src/sql/
    // parser.rs:2572` 指摘）: `bind_file_insert` は `path`／`body` の TEXT 列
    // 専用のチャンク化・埋め込み経路であり、他の追加スカラー型
    // （BOOLEAN・DATE・ARRAY・BYTEA・JSON・ENUM・NUMERIC）は一律 `not supported
    // for file-form INSERT` として拒否している。REAL／DOUBLE PRECISION も同じ
    // 理由で対象外であることを固定する（typed INSERT/UPDATE 向けの数値束縛を
    // ファイル形 INSERT へ誤って露出させない）。
    fn bind_insert_form_file_form_rejects_real_and_double_columns() {
        let mut schema = file_docs_schema();
        schema
            .columns
            .push(ColumnDef::new("score", ColumnType::Real, true));
        schema
            .columns
            .push(ColumnDef::new("weight", ColumnType::Double, true));

        let err_real = bind_insert_form_sql_with_schema(
            "INSERT INTO documents (path, body, score) VALUES ('a.txt', 'hello', 1.5) USING OPERATION_ID 'op-file-real'",
            &schema,
        )
        .expect_err("REAL column must be rejected for file-form INSERT");
        assert_eq!(err_real.wire_code(), "22000");

        let err_double = bind_insert_form_sql_with_schema(
            "INSERT INTO documents (path, body, weight) VALUES ('a.txt', 'hello', 1.5) USING OPERATION_ID 'op-file-double'",
            &schema,
        )
        .expect_err("DOUBLE PRECISION column must be rejected for file-form INSERT");
        assert_eq!(err_double.wire_code(), "22000");
    }

    #[test]
    // codex/review P1・レビュー Medium 指摘（PR #1008・Issue #881）: `bind_file_insert`
    // が INTEGER／BIGINT だけを typed INSERT 向け `bind_integer_literal` で受理し、
    // REAL・DOUBLE・BOOLEAN 等の他の非 TEXT スカラー型と異なる緩い扱いになっていた。
    // 他の非 TEXT 型と同じ `not supported for file-form INSERT`（`22000`）へ是正した
    // ことを固定する。
    fn bind_insert_form_file_form_rejects_integer_and_bigint_columns() {
        let mut schema = file_docs_schema();
        schema
            .columns
            .push(ColumnDef::new("count", ColumnType::Integer, true));
        schema
            .columns
            .push(ColumnDef::new("big_count", ColumnType::BigInt, true));

        let err_integer = bind_insert_form_sql_with_schema(
            "INSERT INTO documents (path, body, count) VALUES ('a.txt', 'hello', 1) USING OPERATION_ID 'op-file-int'",
            &schema,
        )
        .expect_err("INTEGER column must be rejected for file-form INSERT");
        assert_eq!(err_integer.wire_code(), "22000");

        let err_bigint = bind_insert_form_sql_with_schema(
            "INSERT INTO documents (path, body, big_count) VALUES ('a.txt', 'hello', 1) USING OPERATION_ID 'op-file-bigint'",
            &schema,
        )
        .expect_err("BIGINT column must be rejected for file-form INSERT");
        assert_eq!(err_bigint.wire_code(), "22000");
    }

    #[test]
    fn bind_insert_form_file_form_rejects_missing_non_nullable_text_column() {
        let mut schema = file_docs_schema();
        // `lang` を非 nullable 化して未指定時に 22000 になることを確認する。
        if let Some(c) = schema.columns.get_mut(3) {
            c.nullable = false;
        }
        let err = bind_insert_form_sql_with_schema(
            "INSERT INTO documents (path, body) VALUES ('a.txt', 'hello') USING OPERATION_ID 'op-file-3'",
            &schema,
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "23502");
    }

    #[test]
    fn bind_insert_form_rejects_table_without_path_or_body_column() {
        let err = bind_insert_form_sql_with_schema(
            "INSERT INTO documents (path, body) VALUES ('a.txt', 'hello') USING OPERATION_ID 'op-file-4'",
            &docs_schema(),
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    // --- bind_with_session: 取得モードの優先順位解決（TASK-161・SQL-12） -------------

    fn bind_sql_with_session(
        sql: &str,
        session_mode: Option<SearchMode>,
    ) -> Result<BoundStatement, SqlSurfaceError> {
        let lookup = FakeCatalog {
            tables: ["documents"].into_iter().collect(),
        };
        let stmt = validate_statement(sql, &lookup).expect("must pass allowlist");
        bind_with_session(&stmt, &docs_schema(), session_mode)
    }

    const SELECT_NO_MODE: &str =
        "SELECT * FROM documents ORDER BY embedding <=> '[0.1,0.2,0.3]' LIMIT 5";

    #[test]
    fn bind_defaults_to_recall_when_no_clause_and_no_session() {
        let bound = bind_sql_with_session(SELECT_NO_MODE, None).expect("bind should succeed");
        assert_eq!(bound.mode.mode, SearchMode::Recall);
        assert_eq!(bound.mode.source, mode::ModeSource::Default);
    }

    #[test]
    fn bind_uses_session_variable_when_no_query_clause() {
        let bound = bind_sql_with_session(SELECT_NO_MODE, Some(SearchMode::Precision))
            .expect("bind should succeed");
        assert_eq!(bound.mode.mode, SearchMode::Precision);
        assert_eq!(bound.mode.source, mode::ModeSource::SessionVariable);
    }

    #[test]
    fn bind_query_clause_wins_over_session_variable() {
        let sql =
            "SELECT * FROM documents ORDER BY embedding <=> '[0.1,0.2,0.3]' LIMIT 5 USING MODE 'recall'";
        let bound =
            bind_sql_with_session(sql, Some(SearchMode::Precision)).expect("bind should succeed");
        assert_eq!(bound.mode.mode, SearchMode::Recall);
        assert_eq!(bound.mode.source, mode::ModeSource::QueryClause);
    }

    #[test]
    fn bind_query_clause_alone_resolves_without_session() {
        let sql =
            "SELECT * FROM documents ORDER BY embedding <=> '[0.1,0.2,0.3]' LIMIT 5 USING MODE 'precision'";
        let bound = bind_sql_with_session(sql, None).expect("bind should succeed");
        assert_eq!(bound.mode.mode, SearchMode::Precision);
        assert_eq!(bound.mode.source, mode::ModeSource::QueryClause);
    }

    #[test]
    fn bind_rejects_unknown_query_clause_mode_value() {
        let sql =
            "SELECT * FROM documents ORDER BY embedding <=> '[0.1,0.2,0.3]' LIMIT 5 USING MODE 'fuzzy'";
        let err = bind_sql_with_session(sql, None).unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    #[test]
    fn plain_bind_resolves_default_mode_without_session_argument() {
        // 既存 `bind`（後方互換 API）は `bind_with_session(.., None)` へ委譲するため、
        // 句・セッションいずれも無指定なら既定 `recall` を解決する。
        let bound = bind_sql(SELECT_NO_MODE).expect("bind should succeed");
        assert_eq!(bound.mode.mode, SearchMode::Recall);
        assert_eq!(bound.mode.source, mode::ModeSource::Default);
    }

    // --- 距離順 `LIMIT` 省略の束縛（Issue #2242・SQL-34） ------------------------------

    #[test]
    fn bind_limit_omitted_sets_cap_and_fetches_cap_plus_one_after_offset() {
        let default_cap = crate::result_limits::ResultLimits::default().max_result_rows();
        let bound = bind_sql_with_session(
            "SELECT * FROM documents ORDER BY embedding <=> '[0.1,0.2,0.3]' OFFSET 7",
            None,
        )
        .expect("bind should succeed");
        assert_eq!(bound.result_cap(), Some(default_cap));
        assert_eq!(bound.limit, default_cap + 1);
        assert_eq!(bound.offset, 7);
        assert_eq!(bound.fetch_count(), default_cap + 1 + 7);

        let explicit = bind_sql_with_session(SELECT_NO_MODE, None).expect("bind");
        assert_eq!(explicit.result_cap(), None);
    }

    #[test]
    fn bind_limit_omitted_rejects_precision_in_clause_and_session() {
        let omitted = "SELECT * FROM documents ORDER BY embedding <=> '[0.1,0.2,0.3]'";
        let err = bind_sql_with_session(omitted, Some(SearchMode::Precision)).unwrap_err();
        assert_eq!(err.wire_code(), "0A000");
        let err =
            bind_sql_with_session(&format!("{omitted} USING MODE 'precision'"), None).unwrap_err();
        assert_eq!(err.wire_code(), "0A000");
    }

    #[test]
    fn bind_limit_omitted_rejects_offset_over_search_limit() {
        let err = bind_sql_with_session(
            "SELECT * FROM documents ORDER BY embedding <=> '[0.1,0.2,0.3]' OFFSET 4294967295",
            None,
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    #[test]
    fn bind_limit_omitted_forces_default_evaluation_order() {
        let bound = bind_sql_with_session(
            "SELECT * FROM documents WHERE lang = 'ja' ORDER BY embedding <=> '[0.1,0.2,0.3]' \
             HINT ORDER(DISTANCE, SCALAR, RLS)",
            None,
        )
        .expect("bind should succeed");
        assert_eq!(bound.evaluation_order, EvaluationOrder::DEFAULT);
    }

    // --- bind_aggregate（TASK-166・SQL-13） -------------------------------------

    fn bind_aggregate_sql(sql: &str) -> Result<BoundAggregate, SqlSurfaceError> {
        let lookup = FakeCatalog {
            tables: ["documents"].into_iter().collect(),
        };
        let stmt = crate::sql::allowlist::validate_sql(sql, &lookup).expect("must pass allowlist");
        let agg = match stmt {
            crate::sql::allowlist::Statement::Aggregate(agg) => agg,
            other => panic!("expected Statement::Aggregate, got {other:?}"),
        };
        bind_aggregate(
            &agg,
            &docs_schema(),
            &crate::sql::udf_call::UdfRegistry::default(),
        )
    }

    #[test]
    fn binds_min_max_on_vector_column_as_type_mismatch() {
        for func in ["MIN", "MAX"] {
            let sql = format!("SELECT {func}(embedding) FROM documents");
            let err = bind_aggregate_sql(&sql).unwrap_err();
            assert_eq!(
                err.wire_code(),
                "42883",
                "{func}(embedding) should be 42883"
            );
        }
    }

    /// Issue #2038・#2039・SQL-72 (3): `SUM`／`AVG(<VECTOR 列・式>)` は束縛できる（結果列は `vector(dim)`）。
    #[test]
    fn binds_sum_on_vector_column_and_expression() {
        let bound = bind_aggregate_sql("SELECT SUM(embedding) FROM documents").unwrap();
        assert!(matches!(
            bound.items[0].input,
            AggregateInput::VectorColumn { .. }
        ));
        let bound = bind_aggregate_sql("SELECT SUM(vec_div(embedding, 2)) FROM documents").unwrap();
        assert!(matches!(
            bound.items[0].input,
            AggregateInput::VectorExpr { .. }
        ));
        let bound = bind_aggregate_sql("SELECT AVG(embedding) FROM documents").unwrap();
        assert!(matches!(
            bound.items[0].input,
            AggregateInput::VectorColumn { .. }
        ));
        let bound = bind_aggregate_sql("SELECT AVG(vec_div(embedding, 2)) FROM documents").unwrap();
        assert!(matches!(
            bound.items[0].input,
            AggregateInput::VectorExpr { .. }
        ));
    }

    #[test]
    fn binds_sum_avg_on_text_column_as_type_mismatch() {
        for func in ["SUM", "AVG"] {
            let sql = format!("SELECT {func}(lang) FROM documents");
            let err = bind_aggregate_sql(&sql).unwrap_err();
            assert_eq!(err.wire_code(), "42883", "{func}(lang) should be 42883");
        }
    }

    #[test]
    fn binds_unknown_column_as_invalid_input() {
        let err = bind_aggregate_sql("SELECT SUM(ghost) FROM documents").unwrap_err();
        assert_eq!(err.wire_code(), "42703");
    }

    #[test]
    fn binds_sum_on_bool_typed_expression_as_type_mismatch() {
        // 実際の SQL 文法では比較演算子（`>` 等）は集計引数の式文法
        // （`parse_value_expr`）に現れないため、この組み合わせは構文上到達しない。
        // `bind_aggregate` 自体の型検査（`ExprType::Bool` を拒否する分岐）が
        // 独立して機能することを確認するため、AST を直接組み立てて渡す
        // （防御的実装の単体検証。§計画 6-B）。
        use crate::sql::allowlist::{
            AggregateArg, AggregateFunc, AggregateItem, AggregateSelectItem, ValidatedAggregate,
        };
        use crate::sql::udf_call::BinOp;

        // `ValidatedAggregate`/`AggregateItem` のフィールドは `pub(crate)` のため、
        // 同一クレート内であるこのテストからは構造体リテラルで直接組み立てられる
        // （`allowlist.rs` のカプセル化はクレート外からの構築のみを禁じる）。
        let agg = ValidatedAggregate {
            aggregate_arith: crate::sql::udf_call::ExprArith::Float,
            table_name: "documents".to_string(),
            items: vec![AggregateSelectItem::Aggregate(AggregateItem {
                func: AggregateFunc::Sum,
                arg: AggregateArg::Expr(Expr::Binary {
                    op: BinOp::Gt,
                    lhs: Box::new(Expr::Ident("id".to_string())),
                    rhs: Box::new(Expr::Number("1".to_string())),
                }),
                alias: None,
                distinct: false,
                extra_args: Vec::new(),
                order_by: Vec::new(),
                filter: Vec::new(),
            })],
            where_predicates: Vec::new(),
            group_by: None,
        };
        let err = bind_aggregate(
            &agg,
            &docs_schema(),
            &crate::sql::udf_call::UdfRegistry::default(),
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "42883");
    }

    #[test]
    fn binds_max_on_vector_typed_expression_as_type_mismatch() {
        let err =
            bind_aggregate_sql("SELECT MAX(vec_div(embedding, 2)) FROM documents").unwrap_err();
        assert_eq!(err.wire_code(), "42883");
    }

    #[test]
    fn binds_count_sum_avg_min_max_on_id_and_udf_call() {
        let bound = bind_aggregate_sql(
            "SELECT COUNT(embedding), COUNT(lang), SUM(id), AVG(vec_norm(embedding)), MIN(lang) FROM documents",
        )
        .expect("bind should succeed");
        assert_eq!(bound.items.len(), 5);
        assert_eq!(bound.items[0].input, AggregateInput::VectorColumnPresence);
        assert!(matches!(
            bound.items[1].input,
            AggregateInput::TextColumn(_)
        ));
        assert_eq!(bound.items[2].input, AggregateInput::IdU64);
        assert!(matches!(
            bound.items[3].input,
            AggregateInput::ScalarExpr { .. }
        ));
        assert!(matches!(
            bound.items[4].input,
            AggregateInput::TextColumn(_)
        ));
    }

    /// SQL-57・Issue #1809: Text 式の `COUNT`／`MIN`／`MAX` は `TypedExpr` に束縛され、
    /// `SUM`／`AVG` は `42883`、未知の列は `42703`、`Json`／`Vector` 式は従来どおり `22000`。
    #[test]
    fn binds_non_scalar_expression_arguments_to_typed_expr() {
        let bound = bind_aggregate_sql(
            "SELECT COUNT(lower(body)), MIN(lower(body)), MAX(upper(lang)), \
             COUNT(DISTINCT lower(body)) FROM documents",
        )
        .expect("bind should succeed");
        for item in &bound.items {
            assert!(
                matches!(
                    item.input,
                    AggregateInput::TypedExpr {
                        ty: crate::sql::udf_call::ExprType::Text,
                        ..
                    }
                ),
                "{:?}",
                item.input
            );
        }
        let code = |sql: &str| {
            bind_aggregate_sql(sql)
                .expect_err("bind must fail")
                .wire_code()
        };
        assert_eq!(code("SELECT SUM(lower(body)) FROM documents"), "42883");
        assert_eq!(code("SELECT AVG(lower(body)) FROM documents"), "42883");
        assert_eq!(code("SELECT MAX(lower(nope)) FROM documents"), "42703");
    }

    #[test]
    fn binds_default_alias_to_lowercase_function_name() {
        let bound =
            bind_aggregate_sql("SELECT COUNT(*) FROM documents").expect("bind should succeed");
        assert_eq!(bound.items[0].name, "count");
    }

    #[test]
    fn binds_explicit_alias_over_default() {
        let bound = bind_aggregate_sql("SELECT COUNT(*) AS total FROM documents")
            .expect("bind should succeed");
        assert_eq!(bound.items[0].name, "total");
    }

    #[test]
    fn aggregate_binds_real_id_column_over_pseudo_column_when_schema_declares_it() {
        let schema = TableSchema::new(
            "documents",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(3), false),
                ColumnDef::new("id", ColumnType::Text, false),
            ],
        );
        let lookup = FakeCatalog {
            tables: ["documents"].into_iter().collect(),
        };
        let stmt = crate::sql::allowlist::validate_sql("SELECT MIN(id) FROM documents", &lookup)
            .expect("must pass allowlist");
        let agg = match stmt {
            crate::sql::allowlist::Statement::Aggregate(agg) => agg,
            other => panic!("expected Statement::Aggregate, got {other:?}"),
        };
        let bound = bind_aggregate(&agg, &schema, &crate::sql::udf_call::UdfRegistry::default())
            .expect("bind should succeed");
        // スキーマが実カラム `id`（TEXT）を宣言しているため、疑似列ではなく実カラムへ
        // 束縛される（`resolve_aggregate_input` の優先順位。Issue #56 と同じ規約）。
        assert!(matches!(
            bound.items[0].input,
            AggregateInput::TextColumn(_)
        ));
    }

    // --- with_group_order_by／with_group_offset（Issue #1198・NOSQL-15） --------

    fn grouped_direct(cols: &[&str]) -> BoundAggregate {
        let count = BoundAggregateItem::bind(
            crate::sql::allowlist::AggregateFunc::Count,
            AggregateTarget::Star,
            &docs_schema(),
        )
        .expect("count(*) binds");
        BoundAggregate::new_grouped_by_columns(
            "documents".to_string(),
            vec![count],
            Vec::new(),
            Vec::new(),
            cols,
            Vec::new(),
            &docs_schema(),
        )
        .expect("grouped plan binds")
    }

    fn sort_key(column: &str, descending: bool) -> crate::sql::allowlist::ScalarOrderKey {
        crate::sql::allowlist::ScalarOrderKey {
            column: column.to_string(),
            descending,
        }
    }

    #[test]
    fn group_order_by_resolves_group_key_and_aggregate_alias() {
        let bound = grouped_direct(&["lang"])
            .with_group_order_by(
                &[sort_key("count", true), sort_key("lang", false)],
                &docs_schema(),
            )
            .expect("resolves");
        let gb = bound.group_by.expect("grouped");
        assert_eq!(
            gb.order_by,
            vec![
                BoundOrderBy {
                    target: OrderTarget::Aggregate(0),
                    descending: true,
                    nulls: NullPlacement::pg_default(true),
                },
                BoundOrderBy {
                    target: OrderTarget::GroupKey(0),
                    descending: false,
                    nulls: NullPlacement::pg_default(false),
                },
            ]
        );
    }

    #[test]
    fn group_order_by_matches_sql_text_path() {
        let sql = bind_aggregate_sql(
            "SELECT lang, COUNT(*) FROM documents GROUP BY lang \
             ORDER BY count DESC, lang LIMIT 10000 OFFSET 1",
        )
        .expect("sql binds")
        .group_by
        .expect("grouped");
        let direct = grouped_direct(&["lang"])
            .with_group_order_by(
                &[sort_key("count", true), sort_key("lang", false)],
                &docs_schema(),
            )
            .and_then(|b| b.with_group_offset(1))
            .expect("direct binds")
            .group_by
            .expect("grouped");
        assert_eq!(sql.order_by, direct.order_by);
        assert_eq!(sql.offset, direct.offset);
    }

    #[test]
    fn group_order_by_rejects_unknown_and_too_many_keys() {
        let unknown = grouped_direct(&["lang"])
            .with_group_order_by(&[sort_key("nope", false)], &docs_schema())
            .unwrap_err();
        assert_eq!(unknown.wire_code(), "42703");
        let many: Vec<_> = (0..=crate::sql::allowlist::MAX_SCALAR_ORDER_KEYS)
            .map(|_| sort_key("lang", false))
            .collect();
        let err = grouped_direct(&["lang"])
            .with_group_order_by(&many, &docs_schema())
            .unwrap_err();
        assert_eq!(err.wire_code(), "54000");
    }

    #[test]
    fn group_order_by_rejects_ambiguous_reference() {
        // 既定名 `count` の集計項目を 2 つ並べ、`count` 参照を曖昧にする。
        let count = || {
            BoundAggregateItem::bind(
                crate::sql::allowlist::AggregateFunc::Count,
                AggregateTarget::Star,
                &docs_schema(),
            )
            .expect("binds")
        };
        let plan = BoundAggregate::new_grouped_by_columns(
            "documents".to_string(),
            vec![count(), count()],
            Vec::new(),
            Vec::new(),
            &["lang"],
            Vec::new(),
            &docs_schema(),
        )
        .expect("binds");
        let err = plan
            .with_group_order_by(&[sort_key("count", false)], &docs_schema())
            .unwrap_err();
        assert_eq!(err.wire_code(), "42702");
    }

    #[test]
    fn group_builders_reject_missing_group_by() {
        let count = BoundAggregateItem::bind(
            crate::sql::allowlist::AggregateFunc::Count,
            AggregateTarget::Star,
            &docs_schema(),
        )
        .expect("binds");
        let plain = || {
            BoundAggregate::new(
                "documents".to_string(),
                vec![count.clone()],
                Vec::new(),
                Vec::new(),
            )
            .expect("single-row aggregate binds")
        };
        let err = plain()
            .with_group_order_by(&[sort_key("count", false)], &docs_schema())
            .unwrap_err();
        assert_eq!(err.wire_code(), "42601");
        let err = plain().with_group_offset(1).unwrap_err();
        assert_eq!(err.wire_code(), "42601");
        assert!(plain().with_group_offset(0).is_ok());
        assert!(plain().with_group_order_by(&[], &docs_schema()).is_ok());
    }

    #[test]
    fn group_offset_boundary() {
        let ok = grouped_direct(&["lang"])
            .with_group_offset(crate::core::MAX_SEARCH_K)
            .expect("max accepted");
        assert_eq!(
            ok.group_by.expect("grouped").offset,
            crate::core::MAX_SEARCH_K
        );
        let err = grouped_direct(&["lang"])
            .with_group_offset(crate::core::MAX_SEARCH_K + 1)
            .unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    // --- bind_column_projection（Issue #763・NOSQL-2） -------------------------

    #[test]
    fn bind_column_projection_none_is_select_all() {
        let cols = bind_column_projection(None, &docs_schema()).expect("bind ok");
        // 疑似列 `id` を先頭に、以降はスキーマの列順（`Projection::All` と同じ）。
        assert_eq!(cols.len(), docs_schema().columns.len() + 1);
        assert_eq!(cols[0], ProjectedColumn::Id);
    }

    #[test]
    fn bind_column_projection_real_column_takes_priority_over_id_pseudo_column() {
        let schema = TableSchema::new(
            "documents",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(3), false),
                ColumnDef::new("id", ColumnType::Text, false),
            ],
        );
        let names = vec!["id".to_string()];
        let cols = bind_column_projection(Some(&names), &schema).expect("bind ok");
        assert_eq!(cols.len(), 1);
        assert!(matches!(&cols[0], ProjectedColumn::Column { name, .. } if name == "id"));
    }

    #[test]
    fn bind_column_projection_maps_id_pseudo_column_when_no_real_column() {
        let names = vec!["id".to_string()];
        let cols = bind_column_projection(Some(&names), &docs_schema()).expect("bind ok");
        assert_eq!(cols, vec![ProjectedColumn::Id]);
    }

    #[test]
    fn bind_column_projection_rejects_unknown_column() {
        let names = vec!["nope".to_string()];
        let err = bind_column_projection(Some(&names), &docs_schema()).unwrap_err();
        assert_eq!(err.wire_code(), "42703");
    }

    // --- bind_vector_values（Issue #763・NOSQL-2） ------------------------------

    #[test]
    fn bind_vector_values_accepts_matching_dim() {
        let values = vec![1.0_f32, 2.0, 3.0];
        let bound = bind_vector_values(&values, &docs_schema()).expect("bind ok");
        assert_eq!(bound, vec![1.0_f32, 2.0, 3.0]);
    }

    #[test]
    fn bind_vector_values_rejects_dim_mismatch() {
        let values = vec![1.0_f32, 2.0];
        let err = bind_vector_values(&values, &docs_schema()).unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    #[test]
    fn bind_vector_values_rejects_empty_when_dim_nonzero() {
        let values: Vec<f32> = vec![];
        let err = bind_vector_values(&values, &docs_schema()).unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    #[test]
    fn bind_vector_values_rejects_non_finite_defense_in_depth() {
        // 呼び出し元（`JsonNumber::as_f32`）が非有限を既に `None` として弾く
        // 契約だが、本関数自身も多層防御として非有限を拒否することを固定する。
        let values = vec![f32::NAN, 2.0, 3.0];
        assert_eq!(
            bind_vector_values(&values, &docs_schema())
                .unwrap_err()
                .wire_code(),
            "22000"
        );
        let values = vec![f32::INFINITY, 2.0, 3.0];
        assert_eq!(
            bind_vector_values(&values, &docs_schema())
                .unwrap_err()
                .wire_code(),
            "22000"
        );
    }

    // --- bind_body_text_column（Issue #763・NOSQL-2） ---------------------------

    #[test]
    fn bind_body_text_column_resolves_body_column() {
        let idx = bind_body_text_column(&docs_schema()).expect("bind ok");
        let schema = docs_schema();
        assert_eq!(schema.columns[idx].name, "body");
    }

    #[test]
    fn bind_body_text_column_rejects_missing_body_column() {
        let schema = TableSchema::new(
            "documents",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(3), false),
                ColumnDef::new("lang", ColumnType::Text, false),
            ],
        );
        let err = bind_body_text_column(&schema).unwrap_err();
        assert_eq!(err.wire_code(), "42703");
    }

    #[test]
    fn bind_body_text_column_rejects_non_text_body_column() {
        let schema = TableSchema::new(
            "documents",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(3), false),
                ColumnDef::new("body", ColumnType::Vector(3), false),
            ],
        );
        let err = bind_body_text_column(&schema).unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    // 対象指摘: レビューの Medium 指摘（PR #1011）。`bind_upsert_form` の NULL 判定が
    // `Value::Vector`／`Value::Text` 以外をすべて NULL 扱いしていたため、
    // `Value::Array`（Issue #888）を持つ NOT NULL 配列列に対する
    // `ON CONFLICT (id) DO UPDATE SET tags = EXCLUDED.tags` が、実際には
    // 配列値が存在するにもかかわらず「NULL を NOT NULL 列へ代入しようとした」
    // として常に拒否されていた。NOT NULL な配列列を対象にした UPSERT が
    // 受理されることを固定する。
    #[test]
    fn bind_upsert_form_accepts_excluded_array_value_for_not_null_array_column() {
        let schema = TableSchema::new(
            "documents",
            vec![ColumnDef::new(
                "tags",
                ColumnType::Array(text_array_ty(8)),
                false,
            )],
        );
        let lookup = FakeCatalog {
            tables: ["documents"].into_iter().collect(),
        };
        let stmt = crate::sql::allowlist::validate_insert(
            "INSERT INTO documents (id, tags) VALUES (1, '{a,b}') \
             ON CONFLICT (id) DO UPDATE SET tags = EXCLUDED.tags \
             USING OPERATION_ID 'op-upsert-array'",
            &lookup,
            crate::recovery::required_op_id::LedgerMode::Ledgered,
        )
        .expect("must pass allowlist");

        let bound =
            bind_insert_form(&stmt, &schema).expect("array EXCLUDED value must not be NULL");
        match bound {
            BoundInsertForm::Upsert(upsert) => {
                assert_eq!(
                    upsert.action,
                    BoundConflictAction::DoUpdate {
                        assignments: vec![(0, BoundUpsertValue::Excluded(0))],
                        condition: Vec::new(),
                    }
                );
            }
            other => panic!("expected BoundInsertForm::Upsert, got {other:?}"),
        }
    }

    // --- ON CONFLICT の UNIQUE 制約列への拡張（TABLE-16、Issue #1074） --------

    /// UNIQUE 対象の束縛テスト共通スキーマ: `a TEXT UNIQUE`・`UNIQUE (b, c)`。
    fn unique_target_schema() -> TableSchema {
        TableSchema::new(
            "documents",
            vec![
                ColumnDef::new("a", ColumnType::Text, false),
                ColumnDef::new("b", ColumnType::Text, true),
                ColumnDef::new("c", ColumnType::Text, true),
            ],
        )
        .with_unique_constraints(vec![
            crate::catalog::UniqueConstraint::new(vec!["a".to_string()]),
            crate::catalog::UniqueConstraint::new(vec!["b".to_string(), "c".to_string()]),
        ])
    }

    fn bind_upsert_sql(
        sql: &str,
        schema: &TableSchema,
    ) -> Result<BoundInsertForm, SqlSurfaceError> {
        let lookup = FakeCatalog {
            tables: ["documents"].into_iter().collect(),
        };
        let stmt = crate::sql::allowlist::validate_insert(
            sql,
            &lookup,
            crate::recovery::required_op_id::LedgerMode::Ledgered,
        )
        .expect("must pass allowlist");
        bind_insert_form(&stmt, schema)
    }

    #[test]
    fn bind_upsert_form_resolves_single_column_unique_target() {
        let schema = unique_target_schema();
        let bound = bind_upsert_sql(
            "INSERT INTO documents (id, a) VALUES (1, 'x') ON CONFLICT (a) DO NOTHING \
             USING OPERATION_ID 'op-unique-a'",
            &schema,
        )
        .expect("single-column UNIQUE target should resolve");
        match bound {
            BoundInsertForm::Upsert(upsert) => {
                assert_eq!(upsert.target, BoundConflictTarget::Unique(vec![0]));
            }
            other => panic!("expected BoundInsertForm::Upsert, got {other:?}"),
        }
    }

    #[test]
    fn bind_upsert_form_resolves_omitted_target_and_keeps_in_statement_duplicates() {
        // SQL-49（Issue #1736）: 対象省略は `AnyUnique` へ解決し、文内の id・鍵の重複は
        // 束縛段で拒否しない（先の行を挿入し後の重複を飛ばす）。
        let schema = unique_target_schema();
        let bound = bind_upsert_sql(
            "INSERT INTO documents (id, a) VALUES (1, 'x'), (1, 'x') ON CONFLICT DO NOTHING \
             USING OPERATION_ID 'op-any-unique'",
            &schema,
        )
        .expect("omitted target should bind");
        match bound {
            BoundInsertForm::Upsert(upsert) => {
                assert_eq!(upsert.target, BoundConflictTarget::AnyUnique);
                assert_eq!(upsert.rows.len(), 2);
            }
            other => panic!("expected BoundInsertForm::Upsert, got {other:?}"),
        }
    }

    #[test]
    fn bind_upsert_form_resolves_composite_unique_target_regardless_of_written_order() {
        let schema = unique_target_schema();
        for sql in [
            "INSERT INTO documents (id, a, b, c) VALUES (1, 'z', 'x', 'y') ON CONFLICT (b, c) \
             DO NOTHING USING OPERATION_ID 'op-unique-bc'",
            "INSERT INTO documents (id, a, b, c) VALUES (1, 'z', 'x', 'y') ON CONFLICT (c, b) \
             DO NOTHING USING OPERATION_ID 'op-unique-cb'",
        ] {
            let bound = bind_upsert_sql(sql, &schema)
                .expect("composite UNIQUE target should resolve regardless of written order");
            match bound {
                // 解決した制約の宣言順（`b` → `c`。`unique_target_schema` 参照）
                // で並ぶ。対象リストに書いた順（2 つ目のケースは `(c, b)`）には
                // 依存しない。
                BoundInsertForm::Upsert(upsert) => {
                    assert_eq!(upsert.target, BoundConflictTarget::Unique(vec![1, 2]));
                }
                other => panic!("expected BoundInsertForm::Upsert, got {other:?}"),
            }
        }
    }

    #[test]
    fn bind_upsert_form_rejects_partial_composite_unique_target() {
        let schema = unique_target_schema();
        let err = bind_upsert_sql(
            "INSERT INTO documents (id, b) VALUES (1, 'x') ON CONFLICT (b) DO NOTHING \
             USING OPERATION_ID 'op-unique-partial'",
            &schema,
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "42P10");
    }

    #[test]
    fn bind_upsert_form_rejects_target_not_matching_any_unique_constraint() {
        let schema = unique_target_schema();
        let err = bind_upsert_sql(
            "INSERT INTO documents (id, a, b) VALUES (1, 'x', 'y') ON CONFLICT (a, b) \
             DO NOTHING USING OPERATION_ID 'op-unique-mismatch'",
            &schema,
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "42P10");
    }

    #[test]
    fn bind_upsert_form_rejects_unknown_target_column() {
        let schema = unique_target_schema();
        let err = bind_upsert_sql(
            "INSERT INTO documents (id, a) VALUES (1, 'x') ON CONFLICT (nope) DO NOTHING \
             USING OPERATION_ID 'op-unique-unknown'",
            &schema,
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "42P10");
    }

    #[test]
    fn bind_upsert_form_rejects_id_mixed_with_other_target_columns() {
        let schema = unique_target_schema();
        let err = bind_upsert_sql(
            "INSERT INTO documents (id, a) VALUES (1, 'x') ON CONFLICT (id, a) DO NOTHING \
             USING OPERATION_ID 'op-unique-id-mixed'",
            &schema,
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "42P10");
    }

    #[test]
    fn bind_upsert_form_rejects_case_mismatched_target_column() {
        let schema = unique_target_schema();
        let err = bind_upsert_sql(
            "INSERT INTO documents (id, a) VALUES (1, 'x') ON CONFLICT (A) DO NOTHING \
             USING OPERATION_ID 'op-unique-case'",
            &schema,
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "42P10");
    }

    /// PRIMARY KEY 対象の束縛テスト共通スキーマ: 複合 PK `(code, region)` と、
    /// 宣言順が列順と異なる点を確認するため `note` を先頭に置く（SQL-49、Issue #1707）。
    fn primary_key_target_schema() -> TableSchema {
        TableSchema::new(
            "documents",
            vec![
                ColumnDef::new("note", ColumnType::Text, true),
                ColumnDef::new("region", ColumnType::Text, false),
                ColumnDef::new("code", ColumnType::Text, false),
            ],
        )
        .with_primary_key(vec!["code".to_string(), "region".to_string()])
    }

    #[test]
    fn bind_upsert_form_resolves_primary_key_target_in_declared_order() {
        let schema = primary_key_target_schema();
        for target in ["(code, region)", "(region, code)"] {
            let sql = format!(
                "INSERT INTO documents (id, code, region) VALUES (1, 'x', 'y') \
                 ON CONFLICT {target} DO NOTHING USING OPERATION_ID 'op-pk-target'"
            );
            let bound = bind_upsert_sql(&sql, &schema).expect("PK target should resolve");
            match bound {
                // PK の宣言順（`code` → `region`）の列位置。対象リストの書き順には依存しない。
                BoundInsertForm::Upsert(upsert) => {
                    assert_eq!(upsert.target, BoundConflictTarget::Unique(vec![2, 1]));
                }
                other => panic!("expected BoundInsertForm::Upsert, got {other:?}"),
            }
        }
    }

    // --- ON CONFLICT ON CONSTRAINT（SQL-49、Issue #1737） --------

    fn constraint_target_schema() -> TableSchema {
        TableSchema::new(
            "documents",
            vec![
                ColumnDef::new("a", ColumnType::Text, false),
                ColumnDef::new("b", ColumnType::Text, true),
                ColumnDef::new("c", ColumnType::Text, true),
            ],
        )
        .with_unique_constraints(vec![
            crate::catalog::UniqueConstraint::with_name("uq_a".to_string(), vec!["a".to_string()]),
            crate::catalog::UniqueConstraint::with_name(
                "uq_bc".to_string(),
                vec!["b".to_string(), "c".to_string()],
            ),
        ])
        .with_primary_key(vec!["c".to_string(), "a".to_string()])
    }

    fn bind_named(
        name: &str,
        schema: &TableSchema,
    ) -> Result<BoundConflictTarget, SqlSurfaceError> {
        let sql = format!(
            "INSERT INTO documents (id, a, b, c) VALUES (1, 'x', 'y', 'z') \
             ON CONFLICT ON CONSTRAINT {name} DO NOTHING USING OPERATION_ID 'op-onc'"
        );
        match bind_upsert_sql(&sql, schema)? {
            BoundInsertForm::Upsert(upsert) => Ok(upsert.target),
            other => panic!("expected BoundInsertForm::Upsert, got {other:?}"),
        }
    }

    #[test]
    fn bind_on_constraint_resolves_unique_and_primary_key_names_in_declared_order() {
        let schema = constraint_target_schema();
        assert_eq!(
            bind_named("uq_a", &schema).unwrap(),
            BoundConflictTarget::Unique(vec![0])
        );
        assert_eq!(
            bind_named("uq_bc", &schema).unwrap(),
            BoundConflictTarget::Unique(vec![1, 2])
        );
        // PRIMARY KEY の導出名。列位置は PK の宣言順（`c` → `a`）。
        assert_eq!(
            bind_named("documents_pkey", &schema).unwrap(),
            BoundConflictTarget::Unique(vec![2, 0])
        );
    }

    #[test]
    fn bind_on_constraint_matches_column_list_form_for_reordered_constraints() {
        let schema = TableSchema::new(
            "documents",
            vec![
                ColumnDef::new("a", ColumnType::Text, false),
                ColumnDef::new("b", ColumnType::Text, true),
            ],
        )
        .with_unique_constraints(vec![
            crate::catalog::UniqueConstraint::with_name(
                "uq_ab".to_string(),
                vec!["a".to_string(), "b".to_string()],
            ),
            crate::catalog::UniqueConstraint::with_name(
                "uq_ba".to_string(),
                vec!["b".to_string(), "a".to_string()],
            ),
        ])
        .with_primary_key(vec!["b".to_string(), "a".to_string()]);
        let bind = |t: &str| {
            let sql = format!(
                "INSERT INTO documents (id, a, b) VALUES (1, 'x', 'y') \
                 ON CONFLICT {t} DO NOTHING USING OPERATION_ID 'op-onc'"
            );
            match bind_upsert_sql(&sql, &schema).unwrap() {
                BoundInsertForm::Upsert(u) => u.target,
                other => panic!("expected Upsert, got {other:?}"),
            }
        };
        let expected = bind("(b, a)");
        assert_eq!(bind("(a, b)"), expected);
        for name in ["uq_ab", "uq_ba", "documents_pkey"] {
            assert_eq!(bind(&format!("ON CONSTRAINT {name}")), expected, "{name}");
        }
    }

    #[test]
    fn bind_on_constraint_resolves_explicit_primary_key_name() {
        let schema = constraint_target_schema().with_primary_key_name(Some("pk_x".to_string()));
        assert_eq!(
            bind_named("pk_x", &schema).unwrap(),
            BoundConflictTarget::Unique(vec![2, 0])
        );
        // 明示名を付けた後は導出名では引けない。
        assert_eq!(
            bind_named("documents_pkey", &schema)
                .unwrap_err()
                .wire_code(),
            "42704"
        );
    }

    #[test]
    fn bind_on_constraint_rejects_undefined_and_case_mismatched_names() {
        let schema = constraint_target_schema();
        for name in ["nope", "UQ_A"] {
            assert_eq!(bind_named(name, &schema).unwrap_err().wire_code(), "42704");
        }
        // PRIMARY KEY 未宣言の表では導出名も不在。
        let no_pk = TableSchema::new(
            "documents",
            vec![ColumnDef::new("a", ColumnType::Text, false)],
        );
        assert_eq!(
            bind_named("documents_pkey", &no_pk)
                .unwrap_err()
                .wire_code(),
            "42704"
        );
    }

    #[test]
    fn bind_upsert_form_rejects_primary_key_subset_as_target() {
        let schema = primary_key_target_schema();
        let err = bind_upsert_sql(
            "INSERT INTO documents (id, code) VALUES (1, 'x') ON CONFLICT (code) DO NOTHING \
             USING OPERATION_ID 'op-pk-subset'",
            &schema,
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "42P10");
    }

    #[test]
    fn bind_upsert_form_rejects_duplicate_target_key_within_batch() {
        let schema = unique_target_schema();
        let err = bind_upsert_sql(
            "INSERT INTO documents (id, a) VALUES (1, 'x'), (2, 'x') ON CONFLICT (a) \
             DO NOTHING USING OPERATION_ID 'op-unique-batch-dup'",
            &schema,
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    #[test]
    fn bind_upsert_form_allows_null_target_key_duplicates_within_batch() {
        // NULL を含む対象キーは NULLS DISTINCT のため重複判定の対象外。`c` を
        // 列リストから省略する（`nullable` かつ `DEFAULT` 無し。
        // `fill_omitted_columns` が暗黙 `Value::Null` を補う）ことで NULL を
        // 作る（明示 `NULL` リテラルでも同じ `Value::Null` になる。Issue #1523・
        // `InsertLiteral::Null` のドキュメンテーションコメント参照）。
        let schema = unique_target_schema();
        let bound = bind_upsert_sql(
            "INSERT INTO documents (id, a, b) VALUES (1, 'x', 'p'), (2, 'y', 'p') \
             ON CONFLICT (b, c) DO NOTHING USING OPERATION_ID 'op-unique-null-batch'",
            &schema,
        )
        .expect("NULL target keys must not be treated as duplicates");
        assert!(matches!(bound, BoundInsertForm::Upsert(_)));
    }

    /// `ON CONFLICT` 対象が `REAL`／`NUMERIC`／`JSON`／`ARRAY` 等の UNIQUE 制約列
    /// （`ColumnType::is_unique_constraint_allowed` が `is_primary_key_allowed`
    /// の上位集合として Issue #1073 で追加した型）でも解決できることを確認する
    /// （回帰: base 取り込みマージで `constraint::unique_key_from_values` が
    /// これらの型を「UNIQUE キーとして許可されない型」として誤って拒否する
    /// 退行が入りかけたため、単一行の正常系で検出する）。
    #[test]
    fn bind_upsert_form_resolves_unique_target_on_types_beyond_primary_key_allowed() {
        let schema = TableSchema::new(
            "documents",
            vec![ColumnDef::new("r", ColumnType::Real, true)],
        )
        .with_unique_constraints(vec![crate::catalog::UniqueConstraint::new(vec![
            "r".to_string()
        ])]);
        let bound = bind_upsert_sql(
            "INSERT INTO documents (id, r) VALUES (1, 1.5) ON CONFLICT (r) DO NOTHING \
             USING OPERATION_ID 'op-unique-real'",
            &schema,
        )
        .expect("REAL UNIQUE target should resolve, not be rejected as a disallowed type");
        match bound {
            BoundInsertForm::Upsert(upsert) => {
                assert_eq!(upsert.target, BoundConflictTarget::Unique(vec![0]));
            }
            other => panic!("expected BoundInsertForm::Upsert, got {other:?}"),
        }

        // バッチ内の重複対象キー検出（`unique_key_from_values` 経由）も REAL で
        // 機能することを確認する。
        let err = bind_upsert_sql(
            "INSERT INTO documents (id, r) VALUES (1, 1.5), (2, 1.5) ON CONFLICT (r) \
             DO NOTHING USING OPERATION_ID 'op-unique-real-dup'",
            &schema,
        )
        .unwrap_err();
        assert_eq!(err.wire_code(), "22000");
    }

    /// Issue #1187: `bind_column_default` の文法不正は INSERT／UPDATE／COPY と同じ
    /// `22P02`、値域外は `22003`、型の大分類不整合は従来どおり `22000`。
    #[test]
    fn bind_column_default_maps_malformed_to_22p02() {
        let col = |ty| ColumnDef::new("n", ty, true);
        let number = |s: &str| ColumnDefault::Number(s.to_string());

        let err = bind_column_default(&col(ColumnType::Integer), &number("1.5"))
            .expect_err("fractional default for INTEGER must be rejected");
        assert_eq!(err.wire_code(), "22P02");
        let err = bind_column_default(&col(ColumnType::Double), &number("1e"))
            .expect_err("malformed float default must be rejected");
        assert_eq!(err.wire_code(), "22P02");

        let err = bind_column_default(&col(ColumnType::Integer), &number("99999999999"))
            .expect_err("overflowing default must be rejected");
        assert_eq!(err.wire_code(), "22003");
        let err = bind_column_default(&col(ColumnType::Boolean), &number("1"))
            .expect_err("incompatible default must be rejected");
        assert_eq!(err.wire_code(), "22000");

        // UUID（Issue #1281）: 文法不正は INSERT の UUID リテラル束縛と同じ 22P02。
        let text = |s: &str| ColumnDefault::Text(s.to_string());
        let err = bind_column_default(&col(ColumnType::Uuid), &text("abc"))
            .expect_err("malformed UUID default must be rejected");
        assert_eq!(err.wire_code(), "22P02");
        let ok = bind_column_default(
            &col(ColumnType::Uuid),
            &text("00000000-0000-0000-0000-000000000001"),
        )
        .expect("valid UUID default");
        assert!(matches!(ok, crate::row_codec::Value::Uuid(_)));

        // JSON／JSONB（Issue #1337）: 構文不正・JSONB の非正規形は 22P02。
        let ok = bind_column_default(&col(ColumnType::Json), &text("{\"b\": 1}"))
            .expect("valid JSON default");
        assert_eq!(ok, crate::row_codec::Value::Json("{\"b\": 1}".to_string()));
        let ok = bind_column_default(&col(ColumnType::Jsonb), &text("{\"a\":1}"))
            .expect("canonical JSONB default");
        assert_eq!(ok, crate::row_codec::Value::Json("{\"a\":1}".to_string()));
        for (ty, bad) in [
            (ColumnType::Json, "abc"),
            (ColumnType::Jsonb, "{\"a\":"),
            (ColumnType::Jsonb, "{\"b\": 1}"),
        ] {
            let err = bind_column_default(&col(ty), &text(bad))
                .expect_err("invalid JSON default must be rejected");
            assert_eq!(err.wire_code(), "22P02");
        }
    }

    /// 配列 DEFAULT（Issue #1374）は INSERT のリテラル束縛と同じ `parse_array_literal` を通り、
    /// SQLSTATE も一致する。
    #[test]
    fn bind_column_default_binds_array_literals_like_insert() {
        let array_ty =
            |e| ColumnType::Array(crate::catalog::ArrayType::new(e, 2).expect("array type"));
        let col = |ty| ColumnDef::new("a", ty, true);
        let text = |s: &str| ColumnDefault::Text(s.to_string());
        let ok = bind_column_default(
            &col(array_ty(crate::catalog::ArrayElemType::Integer)),
            &text("{1,NULL}"),
        )
        .expect("valid array default");
        assert_eq!(
            ok,
            crate::row_codec::Value::Array(crate::row_codec::ArrayValue::Integer(vec![
                Some(1),
                None
            ]))
        );
        for (lit, code) in [
            ("1", "22P02"),
            ("{a}", "22P02"),
            ("{99999999999}", "22003"),
            ("{1,2,3}", "54000"),
        ] {
            let ty = array_ty(crate::catalog::ArrayElemType::Integer);
            let err = bind_column_default(&col(ty.clone()), &text(lit))
                .expect_err("invalid array default");
            assert_eq!(err.wire_code(), code, "{lit}");
            // INSERT のリテラル束縛と同じ SQLSTATE。
            let ColumnType::Array(at) = &ty else {
                unreachable!()
            };
            let insert_err = parse_array_literal(lit, at).expect_err("insert path");
            assert_eq!(insert_err.wire_code(), code, "{lit}");
        }
    }

    // --- グループキー式の構造一致（Issue #1818・SQL-58） ----------------------------

    fn call(name: &str, args: Vec<Expr>) -> Expr {
        Expr::Call {
            name: name.to_string(),
            args,
        }
    }

    fn ident(name: &str) -> Expr {
        Expr::Ident(name.to_string())
    }

    fn div(lhs: Expr, rhs: Expr) -> Expr {
        Expr::Binary {
            op: crate::sql::udf_call::BinOp::Div,
            lhs: Box::new(lhs),
            rhs: Box::new(rhs),
        }
    }

    fn key_placeholder(j: usize) -> Expr {
        Expr::Ident(crate::sql::allowlist::group_key_expr_placeholder(j))
    }

    /// 関数名の大文字小文字を吸収し、全体一致・部分木一致の両方を内部名へ置き換える。
    #[test]
    fn substitute_group_key_exprs_matches_whole_and_sub_expressions() {
        let keys = vec![
            normalize_group_match_expr(&call("upper", vec![ident("lang")])),
            normalize_group_match_expr(&div(ident("n"), Expr::Number("2".to_string()))),
        ];
        // 関数名の大文字小文字が違っても全体一致する。
        assert_eq!(
            substitute_group_key_exprs(&call("UPPER", vec![ident("lang")]), &keys),
            key_placeholder(0)
        );
        // 部分木（上から順に最大一致）。
        let wrapped = call("lower", vec![call("Upper", vec![ident("lang")])]);
        assert_eq!(
            substitute_group_key_exprs(&wrapped, &keys),
            call("lower", vec![key_placeholder(0)])
        );
        let sum = Expr::Binary {
            op: crate::sql::udf_call::BinOp::Add,
            lhs: Box::new(div(ident("n"), Expr::Number("2".to_string()))),
            rhs: Box::new(Expr::Number("1".to_string())),
        };
        assert_eq!(
            substitute_group_key_exprs(&sum, &keys),
            Expr::Binary {
                op: crate::sql::udf_call::BinOp::Add,
                lhs: Box::new(key_placeholder(1)),
                rhs: Box::new(Expr::Number("1".to_string())),
            }
        );
    }

    /// 一致しない式（別の列・別のリテラル表記）・識別子単独・キー無しは置換しない。
    #[test]
    fn substitute_group_key_exprs_leaves_non_matching_expressions() {
        let keys = vec![normalize_group_match_expr(&div(
            ident("n"),
            Expr::Number("2".to_string()),
        ))];
        for expr in [
            div(ident("m"), Expr::Number("2".to_string())),
            // `2` と `2.0` は別の式（PostgreSQL と同じく型が異なる）。
            div(ident("n"), Expr::Number("2.0".to_string())),
            ident("n"),
            call("upper", vec![ident("lang")]),
        ] {
            assert_eq!(substitute_group_key_exprs(&expr, &keys), expr);
        }
        let empty: Vec<Expr> = Vec::new();
        let e = div(ident("n"), Expr::Number("2".to_string()));
        assert_eq!(substitute_group_key_exprs(&e, &empty), e);
    }

    /// 集計呼び出しの内部名は識別子として残るため、集計の引数側は照合の対象にならない。
    #[test]
    fn substitute_group_key_exprs_does_not_touch_aggregate_placeholders() {
        let keys = vec![normalize_group_match_expr(&call(
            "upper",
            vec![ident("lang")],
        ))];
        let agg = Expr::Ident(crate::sql::allowlist::aggregate_placeholder(0));
        assert_eq!(substitute_group_key_exprs(&agg, &keys), agg);
    }

    // --- 距離方向 DESC の束縛（Issue #2009・SQL-33 (2)） -------------------------

    #[test]
    fn bind_carries_distance_descending_into_bound_statement() {
        let asc =
            bind_sql("SELECT * FROM documents ORDER BY embedding <=> '[0.1,0.2,0.3]' LIMIT 5")
                .expect("asc");
        assert!(!asc.distance_descending());
        let desc =
            bind_sql("SELECT * FROM documents ORDER BY embedding <=> '[0.1,0.2,0.3]' DESC LIMIT 5")
                .expect("desc");
        assert!(desc.distance_descending());
        assert!(!desc.with_distance_descending(false).distance_descending());
    }

    #[test]
    fn bind_rejects_desc_with_precision_mode_as_feature_not_supported() {
        let lookup = FakeCatalog {
            tables: ["documents"].into_iter().collect(),
        };
        let stmt = validate_statement(
            "SELECT * FROM documents ORDER BY embedding <=> '[0.1,0.2,0.3]' DESC LIMIT 5 USING MODE 'precision'",
            &lookup,
        )
        .expect("allowlist");
        let err = bind(&stmt, &docs_schema()).expect_err("precision + DESC");
        assert_eq!(err.wire_code(), "0A000");
        // セッション変数由来の precision でも同じ。
        let stmt = validate_statement(
            "SELECT * FROM documents ORDER BY embedding <=> '[0.1,0.2,0.3]' DESC LIMIT 5",
            &lookup,
        )
        .expect("allowlist");
        let err = bind_with_session(&stmt, &docs_schema(), Some(SearchMode::Precision))
            .expect_err("session precision + DESC");
        assert_eq!(err.wire_code(), "0A000");
    }

    #[test]
    fn describe_rejects_desc_with_precision_mode_like_bind() {
        let lookup = FakeCatalog {
            tables: ["documents"].into_iter().collect(),
        };
        let udfs = crate::sql::udf_call::UdfRegistry::default();
        let limits = crate::result_limits::ResultLimits::default();
        let describe = |sql: &str, session: Option<SearchMode>| {
            let stmt = validate_statement(sql, &lookup).expect("allowlist");
            bind_projection_for_describe(
                &stmt,
                &docs_schema(),
                &udfs,
                session,
                &LiteralSkip::NONE,
                &[],
                &limits,
            )
        };
        let desc = "SELECT * FROM documents ORDER BY embedding <=> '[0.1,0.2,0.3]' DESC LIMIT 5";
        let err = describe(&format!("{desc} USING MODE 'precision'"), None)
            .expect_err("query precision + DESC");
        assert_eq!(err.wire_code(), "0A000");
        let err =
            describe(desc, Some(SearchMode::Precision)).expect_err("session precision + DESC");
        assert_eq!(err.wire_code(), "0A000");
        assert!(describe(desc, None).is_ok());
    }

    /// Issue #1977・SQL-33 (4): 4 種の距離演算子が同じ束縛規則（次元・リテラル検証）を通り、種別が伝わる。
    #[test]
    fn bind_carries_distance_kind_and_validates_identically_for_all_operators() {
        use crate::sql::lexer::DistanceKind;
        for (op, kind) in [
            ("<=>", DistanceKind::Cosine),
            ("<->", DistanceKind::L2),
            ("<#>", DistanceKind::NegativeInnerProduct),
            ("<+>", DistanceKind::L1),
        ] {
            let ok = bind_sql(&format!(
                "SELECT * FROM documents ORDER BY embedding {op} '[0.1,0.2,0.3]' LIMIT 5"
            ))
            .expect(op);
            assert_eq!(ok.distance_kind(), kind, "{op}");
            let dim = bind_sql(&format!(
                "SELECT * FROM documents ORDER BY embedding {op} '[0.1,0.2]' LIMIT 5"
            ))
            .expect_err(op);
            assert_eq!(dim.wire_code(), "22000", "{op}");
        }
    }

    #[test]
    fn check_distance_kind_rejects_non_cosine_on_non_distance_order_by() {
        use crate::sql::lexer::DistanceKind;
        let order_by = OrderByForm::FunctionCall {
            name: "HYBRID".to_string(),
            args: Vec::new(),
        };
        let err = check_distance_kind(DistanceKind::L2, &order_by).expect_err("non-distance");
        assert_eq!(err.wire_code(), "42601");
        assert!(check_distance_kind(DistanceKind::Cosine, &order_by).is_ok());
    }

    /// Issue #2243: 束縛済み検索文の距離種別整合の真理表（Distance/Hybrid × recall/precision）。
    #[test]
    fn check_bound_distance_kind_truth_table() {
        use crate::sql::lexer::DistanceKind;
        use crate::sql::mode::{resolve_mode, SearchMode};
        let kinds = [
            DistanceKind::Cosine,
            DistanceKind::L2,
            DistanceKind::NegativeInnerProduct,
            DistanceKind::L1,
        ];
        for kind in kinds {
            for hybrid in [false, true] {
                for precision in [false, true] {
                    let ranking = if hybrid {
                        Ranking::Hybrid {
                            query: vec![1.0],
                            text_column_index: 0,
                            query_text: "q".to_string(),
                            tuning: HybridTuning::default(),
                        }
                    } else {
                        Ranking::Distance { query: vec![1.0] }
                    };
                    let mut bound = BoundStatement::new(
                        "t".to_string(),
                        Vec::new(),
                        Vec::new(),
                        false,
                        ranking,
                        1,
                        EvaluationOrder::DEFAULT,
                    )
                    .with_distance_kind(kind);
                    if precision {
                        bound = bound.with_mode(resolve_mode(Some(SearchMode::Precision), None));
                    }
                    let got = check_bound_distance_kind(&bound)
                        .err()
                        .map(|e| e.wire_code());
                    let want = if kind == DistanceKind::Cosine {
                        None
                    } else if hybrid {
                        Some("42601")
                    } else if precision {
                        Some("0A000")
                    } else {
                        None
                    };
                    assert_eq!(got, want, "{kind:?} hybrid={hybrid} precision={precision}");
                }
            }
        }
    }

    #[test]
    fn check_distance_direction_rejects_descending_on_non_distance_order_by() {
        let order_by = OrderByForm::FunctionCall {
            name: "HYBRID".to_string(),
            args: Vec::new(),
        };
        let err = check_distance_direction(true, &order_by, Some(SearchMode::Recall))
            .expect_err("non-distance");
        assert_eq!(err.wire_code(), "42601");
        assert!(check_distance_direction(false, &order_by, None).is_ok());
    }
}

/// `LAG`／`LEAD` の値・既定値の公告型（`result_type`）が宣言型と一致することの表駆動検査
/// （SQL-64 (1)・Issue #1880。疑似列 `id` が式層の倍精度で公告されない回帰を含む）。
#[cfg(test)]
mod lag_lead_declared_type_tests {
    use super::*;
    use crate::sql::allowlist::WindowOffsetArgs;
    use crate::sql::udf_call::{Expr, UdfRegistry};

    fn col(name: &str, ty: ColumnType) -> ColumnDef {
        ColumnDef::new(name, ty, false)
    }
    fn numeric(precision: u8, scale: u8) -> ColumnType {
        ColumnType::Numeric { precision, scale }
    }
    fn ident(n: &str) -> Expr {
        Expr::Ident(n.to_string())
    }
    fn num(n: &str) -> Expr {
        Expr::Number(n.to_string())
    }

    fn pseudo_schema() -> TableSchema {
        TableSchema::new(
            "t",
            vec![
                col("score", ColumnType::Integer),
                col("big", ColumnType::BigInt),
                col("name", ColumnType::Text),
                col("n", numeric(10, 2)),
                col("u", ColumnType::Uuid),
                col("flag", ColumnType::Boolean),
            ],
        )
    }

    /// 実列 `id`（TEXT）を持つ表。疑似列 `id` は存在せず、宣言型は実列の型になる。
    fn real_id_schema() -> TableSchema {
        TableSchema::new(
            "t",
            vec![
                col("id", ColumnType::Text),
                col("score", ColumnType::Integer),
            ],
        )
    }

    fn result_type(
        schema: &TableSchema,
        value: Expr,
        default: Option<Expr>,
    ) -> Result<Option<ColumnType>, SqlSurfaceError> {
        let mut budget = 10_000usize;
        bind_window_offset_args(
            &WindowOffsetArgs {
                value,
                offset: None,
                default,
            },
            schema,
            &UdfRegistry::default(),
            &mut budget,
        )
        .map(|a| a.result_type)
    }

    /// 型なしの裸の `NULL` 値（直接構築 AST。字句段は第 1 引数の `NULL` を列参照とするため
    /// SQL テキストからは到達しない）は、既定値の整数型に揃えて BIGINT 列・疑似列 `id` を
    /// 宣言型のまま運ぶ（式層＝f64 へ落とさない）。
    #[test]
    fn untyped_null_value_aligns_with_integer_default() {
        let s = pseudo_schema();
        let bound = |default: Expr| {
            let mut budget = 10_000usize;
            bind_window_offset_args(
                &WindowOffsetArgs {
                    value: Expr::Null,
                    offset: None,
                    default: Some(default),
                },
                &s,
                &UdfRegistry::default(),
                &mut budget,
            )
            .expect("bind")
        };
        let by_col = bound(ident("big"));
        assert_eq!(by_col.result_type, Some(ColumnType::BigInt));
        assert_eq!(by_col.default_column, Some((1, ColumnType::BigInt)));
        assert!(by_col.default.is_none());
        let by_id = bound(ident("id"));
        assert_eq!(by_id.result_type, Some(ColumnType::BigInt));
        assert!(by_id.default_pseudo_id);
        let by_int = bound(ident("score"));
        assert_eq!(by_int.result_type, Some(ColumnType::Integer));
    }

    #[test]
    fn advertised_type_matches_declared_type() {
        let s = pseudo_schema();
        let cases: Vec<(Expr, Option<Expr>, Option<ColumnType>)> = vec![
            (ident("id"), None, Some(ColumnType::BigInt)),
            (ident("id"), Some(Expr::Null), Some(ColumnType::BigInt)),
            (ident("id"), Some(num("0")), Some(ColumnType::BigInt)),
            (ident("id"), Some(ident("id")), Some(ColumnType::BigInt)),
            (ident("id"), Some(ident("score")), Some(ColumnType::BigInt)),
            (ident("score"), Some(ident("id")), Some(ColumnType::BigInt)),
            (num("1"), Some(ident("id")), Some(ColumnType::BigInt)),
            (ident("score"), None, Some(ColumnType::Integer)),
            (ident("score"), Some(num("0")), Some(ColumnType::Integer)),
            (ident("score"), Some(ident("big")), Some(ColumnType::BigInt)),
            (
                ident("name"),
                Some(Expr::String("x".into())),
                Some(ColumnType::Text),
            ),
            (ident("n"), None, Some(numeric(10, 2))),
            (ident("n"), Some(ident("n")), Some(numeric(10, 2))),
            (ident("u"), Some(ident("u")), Some(ColumnType::Uuid)),
            (
                ident("flag"),
                Some(ident("flag")),
                Some(ColumnType::Boolean),
            ),
        ];
        for (value, default, want) in cases {
            let got = result_type(&s, value.clone(), default.clone())
                .unwrap_or_else(|e| panic!("{value:?}/{default:?}: {e:?}"));
            assert_eq!(got, want, "value={value:?} default={default:?}");
        }
    }

    #[test]
    fn real_id_column_keeps_its_declared_type() {
        let s = real_id_schema();
        assert_eq!(
            result_type(&s, ident("id"), None).expect("bind"),
            Some(ColumnType::Text)
        );
        assert_eq!(
            result_type(&s, ident("id"), Some(Expr::String("x".into()))).expect("bind"),
            Some(ColumnType::Text)
        );
        // 実列 `id` があれば疑似列扱い（BIGINT）にならず、整数既定値とは不一致。
        assert!(matches!(
            result_type(&s, ident("id"), Some(num("0"))),
            Err(SqlSurfaceError::DatatypeMismatch { .. })
        ));
    }

    #[test]
    fn mismatches_stay_fail_closed() {
        let s = pseudo_schema();
        for (value, default) in [
            (ident("id"), ident("name")),
            (ident("name"), ident("id")),
            (ident("n"), ident("id")),
        ] {
            assert!(
                matches!(
                    result_type(&s, value.clone(), Some(default.clone())),
                    Err(SqlSurfaceError::DatatypeMismatch { .. })
                ),
                "value={value:?} default={default:?}"
            );
        }
    }
}
