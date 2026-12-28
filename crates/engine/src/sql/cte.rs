//! 非再帰 `WITH` 句（CTE）の名前解決・インライン展開（SQL-29 (b)・RLS-10 (b)、
//! TASK-213、Issue #928）。各 CTE 定義本文（[`super::allowlist::ParsedViewBody`]。
//! `CREATE VIEW` 本文と同じ許可パーサー）を [`resolve_relation`] で `sql::view::resolve_from`
//! と同型の名前解決へ合流させる（第 2 の SQL パーサー・実行器は作らない）。
//!
//! - RLS-10 (b): [`CteDef`] は `tenant_id`／`PolicyContext`／作成者の情報を保持しない。畳み込み後の文・
//!   具体化した本文・集計値は参照した**セッション自身**の `PolicyContext` でしか評価されない
//!   （具体化は外側と同一の `read_txn`）。
//! - 具体化経路（SQL-62）: 明示 `MATERIALIZED`・tail CTE（`ORDER BY`／`LIMIT`／`OFFSET`
//!   付き。[`CteDef::tail`]）・集計／窓 CTE（[`CteDef::requires_materialization`]）は
//!   インラインへ戻さず `Statement::BufferedView` 経路で評価する。結果行は文のスタック上
//!   だけに存在し、保持行数は `--max-result-rows` で頭打ち（超過は `54000`）。入口以外から
//!   名前解決された場合は [`resolve_relation`] が固定 `0A000` で拒否する。
//! - データ変更 CTE（SQL-63）: 本文の単一表 `INSERT`／`UPDATE`／`DELETE` は
//!   [`CteBody::DataModifying`] として受理する。読み取りの入口は固定 `0A000` で止め、
//!   最上位の文だけが `validate_session_with_tokens` の実行計画で書き込む。その名前は
//!   決して表・ビューへ展開しない（同名の実表を RLS を迂回して読む経路を作らない）。
//! - 名前解決順序: CTE 名はカタログのテーブル・ビューを隠す。i 番目の CTE 本文から見えるのは
//!   0..i-1 番目だけで、無ければ [`super::view::resolve_from`] へ進む。自己参照に見える名前は
//!   同名の実リレーションへ解決され、循環は作れない（`WITH RECURSIVE` は `sql::recursive_cte`）。

use super::allowlist::{
    AggregateSelectItem, DeleteStatement, GroupByClause, ParsedViewBody, Projection,
    ScalarOrderKey, ScanOrderKey, SqlSurfaceError, TableLookup, ValidatedInsert,
    ValidatedUpdateForm, WherePredicate, WindowSelectItem,
};
use super::returning::DmlCommand;
use super::view::{
    apply_column_aliases, check_columns_within_view, physical_of, resolve_from, Resolved,
};
use super::view_alias::{rewrite_where, ColumnMap};

/// CTE の定義数の**ハード上限（＝既定値）**（超過は `54000`。SQL-29 (b) の受入基準 3）。
/// Issue #1552: 運用者は起動時に [`crate::nesting_limits::NestingLimits`] で下げられる。
pub(crate) const MAX_CTE_DEFINITIONS: usize = 16;

/// CTE→CTE の連鎖の深さ上限（`catalog::MAX_VIEW_NESTING_DEPTH` と同じ値。
/// 連鎖の先がビューに到達した後は既存の VIEW ネスト上限がそのまま効く）。
/// **ハード上限（＝既定値）**で、Issue #1552 により起動時に下げられる。
pub(crate) const MAX_CTE_NESTING_DEPTH: u32 = 4;

/// CTE 名の解決回数（1 回の [`resolve_relation`] 呼び出し系列の中で名前が
/// CTE として解決された回数）の上限。単一リレーションの世界では構造的に
/// 1 回の呼び出し系列あたり高々 `MAX_CTE_NESTING_DEPTH + 1` 段だが、将来
/// JOIN が入ることに備えて明示的な上限として持つ。
///
/// [`ResolveBudget`] は「文全体」ではなく「1 回のトップレベル呼び出し（1 つの
/// CTE 定義の事前検証、または主クエリの解決）」単位でリセットして使うこと
/// （呼び出し元の規約）。1 つのカウンタを文全体で
/// 使い回すと、事前検証ループが各定義のチェーンを再帰的に辿るたびに参照回数が
/// 名前ごとではなく呼び出し回数分累積し、定義数（`MAX_CTE_DEFINITIONS`）・
/// 連鎖の深さ（`MAX_CTE_NESTING_DEPTH`）のどちらも上限内の有効なクエリを
/// 誤って `54000` で拒否してしまう。
pub(crate) const MAX_CTE_REFERENCES: usize = 32;

/// `WITH <name> [(<列名>, ...)] AS (<body>)` 1 件分の定義（`sql::allowlist::parse_with_clause`
/// が構築する）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CteDef {
    pub(crate) name: String,
    /// 列名リスト `WITH <name>(a, b)`（SQL-62 (2)・Issue #1857）。空ならリストなし。
    pub(crate) column_aliases: Vec<String>,
    pub(crate) body: CteBody,
    /// `[NOT] MATERIALIZED` の指定（SQL-62 (3)・Issue #1860）。`CteDef` はテナント情報を
    /// 持たない不変条件（RLS-10 (b)）を保つため、ここにも評価方式のヒントだけを置く。
    pub(crate) materialization: CteMaterialization,
    /// 本文の `ORDER BY`・`LIMIT`・`OFFSET`（SQL-62・Issue #1862）。`None` は従来形（これらを
    /// 持たない本文。インライン展開できる）。`Some` の CTE（以下 tail CTE）はインライン展開が
    /// 本文の `LIMIT` を表現できないため、常に具体化経路で評価する（[`resolve_relation`] が
    /// インライン解決を `0A000` で拒否する）。
    pub(crate) tail: Option<CteBodyTail>,
}

/// CTE 本文の `ORDER BY`・`LIMIT`・`OFFSET`（SQL-62・Issue #1862）。`sql::allowlist::Parser::
/// parse_with_clause` が既存の SELECT 許可パーサーで解析して詰める。テナント情報は持たない
/// （RLS-10 (b)。評価は参照者自身の `PolicyContext` で既存のスキャン経路が行う）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CteBodyTail {
    /// スカラー列 `ORDER BY`（式キーを含むときは空で、正本は `order_keys`）。
    pub(crate) order_by: Vec<ScalarOrderKey>,
    /// 式キーを含む `ORDER BY` の全キー（含まなければ空）。
    pub(crate) order_keys: Vec<ScanOrderKey>,
    /// `LIMIT n`。`None` は省略または `LIMIT ALL`（暗黙の結果行数上限の対象。SQL-34）。
    pub(crate) limit: Option<u32>,
    /// `OFFSET m`（範囲検証済み。既定 0）。
    pub(crate) offset: u32,
    /// 本文のウィンドウ項目（SQL-62・Issue #1863。無ければ空）。窓つき本文は `ORDER BY`／`LIMIT`
    /// の語が無くても `tail` を持ち、本文の広域取得へそのまま載る。
    pub(crate) window_items: Vec<WindowSelectItem>,
    /// `SELECT DISTINCT ON` のグループ前置長（Issue #3558）。立つ本文は `order_keys` に実効キー
    /// （ON キー＋`ORDER BY`）を持ち、`order_by` は空。tail を常に持つので必ず具体化経路で評価される。
    pub(crate) distinct_on: Option<usize>,
    /// `DISTINCT ON` の `ORDER BY` 先頭一致（42P10）が不一致だった本文。FROM の名前解決（42P01）と
    /// 列の解決（42703）の後に報告するため、解析時は拒否せず、定義の検証
    /// （`validate_cte_definition_at`）と本文の組み立て（`tail_cte_body_scan`）が拒否する。
    pub(crate) distinct_on_prefix_mismatch: bool,
}

/// 集計・`GROUP BY`／`HAVING`・`SELECT DISTINCT`（脱糖後の集計形）の CTE 本文（SQL-62・Issue #1863）。
/// `sql::allowlist::Parser::parse_with_clause` が既存の集計許可パーサーで解析して詰める。
/// 集計の `ORDER BY`／`LIMIT`／`OFFSET` は [`GroupByClause`] が保持する。テナント情報は持たない
/// （RLS-10 (b)）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CteAggregateBody {
    /// FROM のリレーション名（表・ビュー・先行 CTE）。
    pub(crate) table_name: String,
    pub(crate) items: Vec<AggregateSelectItem>,
    pub(crate) where_predicates: Vec<WherePredicate>,
    pub(crate) group_by: Option<GroupByClause>,
}

impl CteDef {
    /// インライン展開できず、常に具体化経路で評価する CTE か（tail・窓・集計の本文。SQL-62・
    /// Issue #1862・#1863）。
    pub(crate) fn requires_materialization(&self) -> bool {
        self.tail.is_some()
            || matches!(
                self.body,
                CteBody::Aggregate(_)
                    | CteBody::Series(_)
                    | CteBody::Join(_)
                    | CteBody::Expanded { .. }
            )
    }

    /// 本文の FROM のリレーション名（SELECT・集計・データ変更 CTE の対象表のいずれも）。
    pub(crate) fn relation_name(&self) -> &str {
        match &self.body {
            CteBody::Select(b) => b.table_name.as_str(),
            CteBody::Aggregate(b) => b.table_name.as_str(),
            CteBody::DataModifying(b) => b.target_table.as_str(),
            // 系列は表・ビュー・CTE を読まない。
            CteBody::Series(_) => "",
            // JOIN は複数の relation を読むため 1 つの名前を持たない。
            CteBody::Join(_) => "",
            // 読む表は組み立て済みの文が持つ。
            CteBody::Expanded { .. } => "",
        }
    }

    /// SELECT 本文なら検証済みの本文を返す。集計本文・データ変更 CTE では `None`
    /// （呼び出し側は集計本文を [`CteBody::Aggregate`] として別に扱うこと）。
    pub(crate) fn select_body(&self) -> Option<&ParsedViewBody> {
        match &self.body {
            CteBody::Select(body) => Some(body),
            CteBody::Aggregate(_)
            | CteBody::DataModifying(_)
            | CteBody::Series(_)
            | CteBody::Join(_)
            | CteBody::Expanded { .. } => None,
        }
    }

    /// データ変更 CTE（本文が `INSERT`／`UPDATE`／`DELETE`）か。
    pub(crate) fn is_data_modifying(&self) -> bool {
        matches!(self.body, CteBody::DataModifying(_))
    }
}

/// CTE 本文の種別（SQL-63・Issue #1875）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum CteBody {
    /// 従来の SELECT 本文（`CREATE VIEW` 本文と同一の許可形状）。
    Select(ParsedViewBody),
    /// 集計・`GROUP BY`／`HAVING`・`SELECT DISTINCT` の本文（SQL-62・Issue #1863）。
    Aggregate(Box<CteAggregateBody>),
    /// データ変更 CTE。
    DataModifying(Box<DataModifyingCteBody>),
    /// 組み込みの `generate_series` を FROM に持つ派生表の本文。文は FROM の関数呼び出しの
    /// [`super::allowlist::Statement::BufferedView`]。利用者の CTE には現れない。
    Series(Box<super::allowlist::Statement>),
    /// JOIN を本文に持つ派生表の本文（文は [`super::allowlist::Statement::Join`]）。利用者の CTE には現れない。
    Join(Box<super::allowlist::Statement>),
    /// 選択リストの集合返却関数か JOIN の順位付け窓関数を持つ派生表の本文。`statement` は最上位の文と同じ
    /// 組み立ての [`super::allowlist::Statement::BufferedView`]、`output_names` は出力順の公開名。
    /// 利用者の CTE には現れない。
    Expanded {
        statement: Box<super::allowlist::Statement>,
        output_names: Vec<Option<String>>,
    },
}

/// 構造検証済みの DML 本文（既存の DML 検証済み型をそのまま保持する）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum DmlStatement {
    Insert(ValidatedInsert),
    Update(ValidatedUpdateForm),
    Delete(DeleteStatement),
}

/// データ変更 CTE の本文。実行器（#1876）が既存の DML 実行入口へそのまま渡せるよう、
/// 検証済み型を保持する。テナント・`PolicyContext` は保持しない（RLS-10 (b)）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DataModifyingCteBody {
    pub(crate) command: DmlCommand,
    pub(crate) target_table: String,
    pub(crate) statement: DmlStatement,
}

impl DataModifyingCteBody {
    /// `RETURNING` 句（無ければ `None`）。
    pub(crate) fn returning(&self) -> Option<&Projection> {
        match &self.statement {
            DmlStatement::Insert(v) => v.returning.as_ref(),
            DmlStatement::Update(ValidatedUpdateForm::Single(v)) => v.returning.as_ref(),
            DmlStatement::Update(ValidatedUpdateForm::Predicate(v)) => v.returning.as_ref(),
            DmlStatement::Delete(DeleteStatement::SingleRow(v)) => v.returning.as_ref(),
            DmlStatement::Delete(DeleteStatement::Predicate(v)) => v.returning.as_ref(),
        }
    }
}

/// データ変更 CTE を読み取りへ展開しようとしたときの固定エラー（`0A000`）。入力断片を含めない。
pub(crate) fn data_modifying_cte_unsupported() -> SqlSurfaceError {
    SqlSurfaceError::feature_not_supported("data-modifying CTE is not supported yet")
}

/// CTE の評価方式ヒント（`WITH <name> AS [NOT] MATERIALIZED (...)`。SQL-62 (3)・Issue #1860）。
/// 結果は評価方式で変わらない。`Materialized` のみ、セッションの最上位 SELECT の入口で
/// 主クエリが直接参照したとき具体化経路（`Statement::BufferedView`）で評価される
/// （本文末尾「具体化経路」節）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CteMaterialization {
    /// 指定なし（インライン展開。複数回参照時の既定の具体化は Issue #1861）。
    Default,
    /// `MATERIALIZED`（具体化経路の対象）。
    Materialized,
    /// `NOT MATERIALIZED`（インライン展開）。
    NotMaterialized,
}

/// CTE 名の解決回数を数え、上限超過を `54000` として検出するための可変カウンタ。
/// `resolve_relation` の再帰呼び出しをまたいで共有する（呼び出し元が
/// `&mut` で保持する）。呼び出し元は「1 回のトップレベル呼び出し系列
/// （1 つの CTE 定義の事前検証、または主クエリの解決）」ごとに新しい
/// インスタンスを生成すること（[`MAX_CTE_REFERENCES`] のドキュメント参照）。
pub(crate) struct ResolveBudget {
    references: usize,
}

impl ResolveBudget {
    pub(crate) fn new() -> Self {
        Self { references: 0 }
    }

    fn consume_reference(&mut self) -> Result<(), SqlSurfaceError> {
        self.references = self.references.checked_add(1).ok_or_else(|| {
            SqlSurfaceError::payload_too_large("CTE reference count exceeds limit")
        })?;
        if self.references > MAX_CTE_REFERENCES {
            return Err(SqlSurfaceError::payload_too_large(
                "CTE reference count exceeds limit",
            ));
        }
        Ok(())
    }
}

/// `name` を、`ctes[..visible_upto]`（i 番目の CTE の本文からは 0..i-1 番目
/// だけが見える、という可視範囲を表す）の中の CTE 名として解決を試み、
/// 一致しなければ [`super::view::resolve_from`]（ビュー→テーブル）へ委譲する。
///
/// 一致した場合は、その CTE 本文の FROM を `depth + 1` として再帰的に
/// 解決し、各段で [`check_columns_within_view`] を適用してから、内側の
/// 述語を先頭に置いた合成結果を返す（`sql::view::resolve_from` の
/// 「内側から外側へ畳み込む」設計と同じ順序）。
///
/// 深さ・参照回数の上限超過は `SqlSurfaceError::payload_too_large`（`54000`）。
pub(crate) fn resolve_relation(
    lookup: &impl TableLookup,
    ctes: &[CteDef],
    visible_upto: usize,
    name: &str,
    depth: u32,
    max_depth: usize,
    budget: &mut ResolveBudget,
) -> Result<Resolved, SqlSurfaceError> {
    // `max_depth` は起動時設定値（Issue #1552。呼び出し元は
    // `NestingLimits::max_cte_nesting_depth`）。変換不能ならハード上限へ倒す（fail-closed）。
    let max_depth = u32::try_from(max_depth)
        .unwrap_or(MAX_CTE_NESTING_DEPTH)
        .min(MAX_CTE_NESTING_DEPTH);
    if depth > max_depth {
        return Err(SqlSurfaceError::payload_too_large(format!(
            "CTE nesting depth exceeds limit {max_depth}"
        )));
    }

    // 後ろ（最も内側で定義された CTE）から順に名前を照合する。`visible_upto`
    // 件目より後ろの CTE は「まだ定義されていない」ため対象外（この境界に
    // より自己参照・前方参照は構造的に起こらず、同名の実テーブルへ解決される）。
    let visible = ctes.get(..visible_upto).unwrap_or(&[]);
    if let Some((idx, def)) = visible
        .iter()
        .enumerate()
        .rev()
        .find(|(_, def)| def.name.eq_ignore_ascii_case(name))
    {
        // SQL-62・Issue #1862・#1863: 本文が ORDER BY／LIMIT／OFFSET・集計・窓を持つ CTE はインライン
        // 展開すると `LIMIT` が落ちる・外側の `WHERE` が集計の前に掛かる等で誤結果になる。具体化経路
        // （`sql::allowlist` が組む `BufferedView`・JOIN の slot）以外から名前解決された場合は、ここで
        // 1 箇所だけ固定文言の `0A000` で拒否する（連鎖・InlineOnly 文脈・具体化の本文構築を含む）。
        if def.requires_materialization() {
            if matches!(def.body, CteBody::Join(_)) {
                return Err(SqlSurfaceError::feature_not_supported(
                    "a derived table with a JOIN body cannot be referenced here",
                ));
            }
            if matches!(def.body, CteBody::Series(_)) {
                return Err(SqlSurfaceError::feature_not_supported(
                    "a generate_series derived table cannot be referenced here",
                ));
            }
            if matches!(def.body, CteBody::Expanded { .. }) {
                return Err(SqlSurfaceError::feature_not_supported(
                    "a derived table with a set-returning function or window function cannot be referenced here",
                ));
            }
            let aggregate_or_window = matches!(def.body, CteBody::Aggregate(_))
                || def
                    .tail
                    .as_ref()
                    .is_some_and(|t| !t.window_items.is_empty());
            return Err(SqlSurfaceError::feature_not_supported(
                if aggregate_or_window {
                    "a CTE with an aggregate or window function in its body cannot be referenced here"
                } else {
                    "a CTE with ORDER BY/LIMIT/OFFSET in its body cannot be referenced here"
                },
            ));
        }
        // 多層防御（SQL-63）: データ変更 CTE は表・ビューへ展開しない（固定 0A000）。
        let Some(select) = def.select_body() else {
            return Err(data_modifying_cte_unsupported());
        };
        budget.consume_reference()?;
        let inner = resolve_relation(
            lookup,
            ctes,
            idx,
            &select.table_name,
            depth.checked_add(1).ok_or_else(|| {
                SqlSurfaceError::payload_too_large(format!(
                    "CTE nesting depth exceeds limit {max_depth}"
                ))
            })?,
            max_depth_usize(max_depth),
            budget,
        )?;
        return compose(lookup, inner, def);
    }

    resolve_from(lookup, name)
}

/// CTE 本文 1 段分を、内側（`inner`）の解決結果へ合成する。`sql::view::
/// resolve_from` 第 2 パスの「内側から外側へ畳み込む」処理を CTE 向けに
/// 1 段分だけ切り出したもの。`sql::allowlist::validate_sql_tokens` の `WITH`
/// 分岐も、参照されない CTE の検証（列名リストの長さ検査を含む）に結果を捨てて呼ぶ。
///
/// 列名リスト（SQL-62 (2)・Issue #1857）は [`super::view::apply_column_aliases`]
/// （ビューの列別名と共有）で「公開名 → 物理名」の対応にし、`column_map` として
/// 外側へ渡す。列スコープは公開名で書き換えの**前**に検査する（`view_alias` の順序の
/// 不変条件）。内側が `column_map` を持つ（別名付き CTE・ビューの上に重なる）ときは、
/// この段の `WHERE` を物理名へ書き換えてから合成し、対応を伝播する。長すぎる列名リストは
/// `42P10`（[`SqlSurfaceError::CteColumnListTooLong`]）。
pub(crate) fn compose(
    lookup: &impl TableLookup,
    inner: Resolved,
    def: &CteDef,
) -> Result<Resolved, SqlSurfaceError> {
    // 集計本文は `resolve_relation` が止めるため到達しない（多層防御として固定 `0A000`）。
    if matches!(def.body, CteBody::Aggregate(_)) {
        return Err(SqlSurfaceError::feature_not_supported(
            "a CTE with an aggregate or window function in its body cannot be referenced here",
        ));
    }
    let Some(body) = def.select_body() else {
        return Err(data_modifying_cte_unsupported());
    };
    let (base_table, mut acc_predicates, exposed, column_map, base_allocated) = match inner {
        Resolved::Table => {
            let base_table = body.table_name.clone();
            let allocated = lookup.table_is_allocated(&base_table)?;
            (base_table, Vec::new(), None, None, allocated)
        }
        Resolved::View {
            base_table,
            view_predicates,
            view_columns,
            column_map,
            base_allocated,
            ..
        } => (
            base_table,
            view_predicates,
            view_columns,
            column_map,
            base_allocated,
        ),
        // Issue #1192: 評価後射影形ビューは CTE から参照できない
        // （外側の合成ができないため）。
        Resolved::Buffered { .. } => {
            return Err(SqlSurfaceError::unsupported(
                "a view with an aggregate/LIMIT body cannot be used in a CTE",
            ));
        }
    };

    // `compose` に到達する CTE は tail を持たない（`resolve_relation` が tail CTE を
    // `0A000` で止める。Issue #1862）ため、Issue #915・SQL-25 のスカラー ORDER BY 検査は
    // 空スライスで無効化する（主クエリ自身の ORDER BY は
    // `sql::allowlist::build_scan_from_resolved` 呼び出し側で別途検証する）。
    check_columns_within_view(
        exposed.as_deref(),
        &body.projection,
        &body.where_predicates,
        &[],
    )?;

    // この段の `WHERE` は内側の公開名で書かれている。内側が列別名を持つなら物理名へ書き換える。
    let layer_predicates = match &column_map {
        Some(map) => rewrite_where(
            &ColumnMap::new(map, !base_allocated),
            body.where_predicates.clone(),
        )?,
        None => body.where_predicates.clone(),
    };

    let (next_exposed, next_map) = if !def.column_aliases.is_empty() {
        let name = def.name.clone();
        let specified = def.column_aliases.len();
        let map = apply_column_aliases(
            lookup,
            &base_table,
            &body.projection,
            exposed.as_deref(),
            column_map.as_deref(),
            &def.column_aliases,
            |available| SqlSurfaceError::CteColumnListTooLong {
                name,
                available,
                specified,
            },
        )?;
        (
            Some(map.iter().map(|(p, _)| p.clone()).collect()),
            Some(map),
        )
    } else if let Projection::Columns(cols) = &body.projection {
        // 内側の別名対応を通して物理名を引き継ぐ（内側に無い列は検査済みのため到達しない）。
        let map = column_map.as_ref().map(|m| {
            cols.iter()
                .map(|c| (c.clone(), physical_of(m, c)))
                .collect::<Vec<_>>()
        });
        (Some(cols.clone()), map)
    } else {
        (exposed, column_map)
    };

    acc_predicates.extend(layer_predicates);

    Ok(Resolved::View {
        base_table,
        view_predicates: acc_predicates,
        view_columns: next_exposed,
        column_map: next_map,
        // CTE 経由の参照は読み取り専用（書き込み検査の対象外）。
        check_predicates: Vec::new(),
        // `column_map` の疑似列 `id` の扱い（`ColumnMap::new` の第 2 引数）が参照する。
        base_allocated,
    })
}

/// [`resolve_relation`] の再帰呼び出しへ上限を引き継ぐための `u32`→`usize` 変換
/// （変換不能は起こり得ないが、失敗時は 0＝最も厳しい側へ倒す）。
fn max_depth_usize(max_depth: u32) -> usize {
    usize::try_from(max_depth).unwrap_or(0)
}

/// 定義数の上限を検査する（`sql::allowlist::parse_with_clause` から呼ばれる）。
/// `limit` は起動時設定値（Issue #1552。ハード上限 [`MAX_CTE_DEFINITIONS`] 以下）で、
/// 超過は `54000`。ハード上限を超える値が渡されても、ハード上限で頭打ちにする。
pub(crate) fn check_definition_count(count: usize, limit: usize) -> Result<(), SqlSurfaceError> {
    let effective = limit.min(MAX_CTE_DEFINITIONS);
    if count > effective {
        return Err(SqlSurfaceError::payload_too_large(format!(
            "CTE definition count exceeds limit {effective}"
        )));
    }
    Ok(())
}

/// CTE 名の重複を検査する（`sql::allowlist::parse_with_clause` から呼ばれる）。
pub(crate) fn check_no_duplicate_name(ctes: &[CteDef], name: &str) -> Result<(), SqlSurfaceError> {
    if ctes.iter().any(|c| c.name.eq_ignore_ascii_case(name)) {
        return Err(SqlSurfaceError::unsupported(format!(
            "duplicate CTE name: {name}"
        )));
    }
    Ok(())
}
/// データ変更 CTE 1 件の検証（SQL-63・Issue #1875）。`sql::allowlist::validate_sql_tokens` の
/// `WITH` 分岐が、定義の並び順（`idx` 番目）に呼ぶ。対象表の実在・CTE 名との衝突を確認し、
/// `RETURNING` が外側へ公開する列（列名リストの改名後）を返す。`RETURNING` なしは `None`。
///
/// 判定順序（決定的）: 対象が先行 CTE 名 `0A000` → 対象がビュー `0A000` → 対象なし `42P01` →
/// `RETURNING` の列が無い `42703` → 列名リストが長すぎる `42P10`。列情報を返せない lookup は
/// 検査を省略せず `0A000`（fail-closed）。エラーに他テナントの情報は含めない。
pub(crate) fn validate_data_modifying_cte(
    lookup: &impl TableLookup,
    ctes: &[CteDef],
    idx: usize,
    def: &CteDef,
) -> Result<Option<Vec<String>>, SqlSurfaceError> {
    let CteBody::DataModifying(body) = &def.body else {
        return Err(SqlSurfaceError::Internal {
            detail: "internal error".to_string(),
        });
    };
    let target = body.target_table.as_str();

    // CTE への書き込みは不可。同名の実表へ黙って解決しない。
    let visible = ctes.get(..idx).unwrap_or(&[]);
    if visible.iter().any(|c| c.name.eq_ignore_ascii_case(target)) {
        return Err(SqlSurfaceError::feature_not_supported(
            "a data-modifying CTE cannot target a CTE",
        ));
    }
    if !lookup.table_exists(target)? {
        if lookup.view_definition(target)?.is_some() {
            return Err(SqlSurfaceError::feature_not_supported(
                "a data-modifying CTE cannot target a view yet",
            ));
        }
        return Err(SqlSurfaceError::undefined_table(target));
    }

    let Some(returning) = body.returning() else {
        return Ok(None);
    };
    let mut exposed: Vec<String> = match returning {
        Projection::All => lookup
            .table_star_columns(target)?
            .ok_or_else(data_modifying_cte_unsupported)?,
        Projection::Columns(cols) => {
            let known = lookup
                .table_columns(target)?
                .ok_or_else(data_modifying_cte_unsupported)?;
            for col in cols {
                if !known.iter().any(|k| k == col) {
                    return Err(SqlSurfaceError::undefined_column(col.clone()));
                }
            }
            cols.clone()
        }
        // 別名付き列参照・式（Issue #3248・#3249・#3251）。公開名は SELECT・基表 DML の束縛段と
        // 同じ規則（別名 → 別名付き列参照の別名 → 既定名）で決める。式内の列は対象表の列へ照合して
        // 未知列を `42703` にする。型・UDF の解決は実行・Describe の束縛段（`dm_cte_exec`）が担う。
        Projection::Items(items) => {
            let known = lookup
                .table_columns(target)?
                .ok_or_else(data_modifying_cte_unsupported)?;
            let mut names = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    crate::sql::allowlist::SelectItem::Column(c) => {
                        if !known.iter().any(|k| k == c) {
                            return Err(SqlSurfaceError::undefined_column(c.clone()));
                        }
                        names.push(c.clone());
                    }
                    crate::sql::allowlist::SelectItem::Expr { expr, alias } => {
                        let mut idents = std::collections::HashSet::new();
                        crate::sql::parser::collect_expr_idents(expr, &mut idents);
                        let mut sorted: Vec<&String> = idents.iter().collect();
                        sorted.sort();
                        for ident in sorted {
                            if !known.iter().any(|k| k == ident) {
                                return Err(SqlSurfaceError::undefined_column(ident.clone()));
                            }
                        }
                        names.push(
                            alias
                                .clone()
                                .unwrap_or_else(|| crate::sql::parser::default_expr_alias(expr)),
                        );
                    }
                }
            }
            names
        }
    };
    if !def.column_aliases.is_empty() {
        if def.column_aliases.len() > exposed.len() {
            return Err(SqlSurfaceError::CteColumnListTooLong {
                name: def.name.clone(),
                available: exposed.len(),
                specified: def.column_aliases.len(),
            });
        }
        for (slot, alias) in exposed.iter_mut().zip(def.column_aliases.iter()) {
            *slot = alias.clone();
        }
    }
    // 公開名（改名後の全体）の重複は外側から列を一意に引けないため `42702`。
    // 比較は識別子の大文字小文字を区別しない。
    for (i, name) in exposed.iter().enumerate() {
        if exposed
            .iter()
            .skip(i.saturating_add(1))
            .any(|other| other.eq_ignore_ascii_case(name))
        {
            return Err(SqlSurfaceError::ambiguous_column(name.clone()));
        }
    }
    Ok(Some(exposed))
}
