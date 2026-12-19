//! JOIN の `EXPLAIN` 用の段の木の組み立て（Issue #2046・SQL-75 (2) ポインタ）。
//!
//! 呼び出し元は `core.rs` の `Statement::Explain` アーム（`run_join_explain`／`join_explain_node`。
//! CTE・派生表の側は `cte` 節、再帰 CTE の再帰項〔`sql::recursive_eval::explain`〕では作業表の側を
//! `work_table_scan` 節に差し替える。Issue #2976）。`prepare_join` で
//! 行を読まずに束縛した [`PreparedJoin`] と、側ごとの走査分類の行（単一表の広域取得
//! `EXPLAIN` と同じ `scalar_plan`／`access_path`）を受け取り、`sql::explain_tree` の
//! [`ExplainNode`] を返す純粋関数だけを置く。行・ロック・台帳・世代・キャッシュには触れない。
//!
//! 出力語彙は閉じている（`join_method`・`join_type`・`join_keys`・`join_filter`・`relation`・
//! `reevaluation`（LATERAL 段のみ）・`function`・`ordinality`（`function_scan` 節）・`residual_predicates`・`group_keys`・`aggregates`・`having`・`sort_keys`・`limit`・`offset`）。
//! 表名・別名・LIMIT／OFFSET の値・行数・見積もりは出さない（SQL-75 (5)。テナント存在情報と
//! 利用者リテラルの露出を避ける）。結合方式は実行器と同じ `StepPlan::method` で決める。

use super::plan::{JoinMethod, Shape};
use super::PreparedJoin;
use crate::sql::explain_tree::{present, ExplainNode, ExplainTreeError};

/// 側 `side`（0 起点）の `scan` 節（`relation: k` を先頭に、走査分類の行を並べる）。実表の側の
/// 節の形は、JOIN の `EXPLAIN` と再帰 CTE の再帰項（作業表以外の側。Issue #2976）が共有する。
pub(crate) fn side_scan_node(
    side: usize,
    lines: Vec<String>,
) -> Result<ExplainNode, ExplainTreeError> {
    let mut all = Vec::with_capacity(lines.len().saturating_add(1));
    all.push(format!("relation: {}", side.saturating_add(1)));
    all.extend(lines);
    ExplainNode::try_stage("scan".to_string(), all)
}

/// 側 `side`（0 起点）の `LATERAL unnest` の `function_scan` 節。
/// 関数名は固定トークンで、表名・別名・列名・要素値・配列長は出さない（SQL-75 (5)）。
pub(crate) fn unnest_side_node(
    side: usize,
    ordinality: bool,
) -> Result<ExplainNode, ExplainTreeError> {
    ExplainNode::try_stage(
        "function_scan".to_string(),
        vec![
            format!("relation: {}", side.saturating_add(1)),
            "function: unnest".to_string(),
            format!("ordinality: {}", present(ordinality)),
        ],
    )
}

/// 結合の段の木を組み立てる。外側から `limit` → `sort` → `aggregate` → `filter` → `join` 連鎖 →
/// 各側の節（実行順の逆）。側ごとの節（`side_nodes`。relation の並び順）は呼び出し元が作って渡す
/// （Issue #2976）。実表の側は [`side_scan_node`]、CTE・派生表の側は `cte` 節、再帰 CTE の作業表の側は
/// `work_table_scan` 節になり、結合以降の段の積み方は側の種別によらず共通。`side_nodes.len()` が
/// relation 数と違うときは fail-closed（[`ExplainTreeError::InvalidLine`]）。left-deep の連鎖は
/// 再帰せずループで畳む。
pub(crate) fn explain_tree_with_side_nodes(
    prepared: &PreparedJoin<'_>,
    side_nodes: Vec<ExplainNode>,
) -> Result<ExplainNode, ExplainTreeError> {
    let plan = &prepared.plan;
    if side_nodes.len() != prepared.side_count() || plan.steps.len() + 1 != side_nodes.len() {
        return Err(ExplainTreeError::InvalidLine);
    }
    let mut it = side_nodes.into_iter();
    let mut current = it.next().ok_or(ExplainTreeError::InvalidLine)?;
    for (step, right) in plan.steps.iter().zip(it) {
        let join_type = match (step.preserve_acc, step.preserve_new) {
            (false, false) => "inner",
            (true, false) => "left",
            (false, true) => "right",
            (true, true) => "full",
        };
        let (method_token, keys) = match step.method() {
            JoinMethod::Hash => ("hash", step.keys.len()),
            JoinMethod::NestedLoop => ("nested_loop", 0),
            JoinMethod::Cross => ("cross", 0),
            JoinMethod::Lateral => ("lateral", 0),
        };
        let mut lines = vec![
            format!("join_method: {method_token}"),
            format!("join_type: {join_type}"),
            format!("join_keys: {keys}"),
            format!("join_filter: {}", present(step.has_on_residual())),
        ];
        // Issue #3324（SQL-62 (7)）: 外側参照のある LATERAL 段だけが外側行ごとに右側を再評価する。
        // 外側参照の無い LATERAL は通常の派生表の段（`cross` 等）になるので、この行は出ない。
        // 行数・名前・LIMIT 値は出さない閉じた固定トークン。
        if matches!(step.method(), JoinMethod::Lateral) {
            lines.push("reevaluation: per_outer_row".to_string());
        }
        let mut node = ExplainNode::try_stage("join".to_string(), lines)?;
        node.push_child(current)?;
        node.push_child(right)?;
        current = node;
    }
    if !plan.residual.is_empty() {
        let mut node = ExplainNode::try_stage(
            "filter".to_string(),
            vec![format!("residual_predicates: {}", plan.residual.len())],
        )?;
        node.push_child(current)?;
        current = node;
    }
    let sort_keys = match &plan.shape {
        Shape::Aggregate(agg) => {
            let mut node = ExplainNode::try_stage(
                "aggregate".to_string(),
                vec![
                    format!("group_keys: {}", agg.keys.len()),
                    format!("aggregates: {}", agg.items.len()),
                    format!("having: {}", present(!agg.having.is_empty())),
                ],
            )?;
            node.push_child(current)?;
            current = node;
            agg.order.len()
        }
        Shape::Plain { order, .. } => order.len(),
    };
    if sort_keys > 0 {
        let mut node =
            ExplainNode::try_stage("sort".to_string(), vec![format!("sort_keys: {sort_keys}")])?;
        node.push_child(current)?;
        current = node;
    }
    if prepared.limit.is_some() || prepared.offset != 0 {
        let mut node = ExplainNode::try_stage(
            "limit".to_string(),
            vec![
                format!("limit: {}", present(prepared.limit.is_some())),
                format!("offset: {}", present(prepared.offset != 0)),
            ],
        )?;
        node.push_child(current)?;
        current = node;
    }
    Ok(current)
}
