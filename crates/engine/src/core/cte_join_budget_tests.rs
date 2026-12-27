//! CTE を入力に持つ JOIN のメモリ予算の事前計上の単体テスト（SQL-62）。CTE 本文の評価結果・
//! 共有キャッシュ・参照ごとの複製が、後続の JOIN と共有する文全体の 1 つの予算へ確保の前に
//! 計上されることを、予算上限を小さく差し替えて固定する
//! （`EngineCore::cte_join_budget_cap_for_test`。本番の上限は 1 GiB で実データでは再現できない）。

use super::EngineCore;
use crate::catalog::{ColumnDef, ColumnType, TableSchema};
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::recovery::required_op_id::OperationId;
use crate::row_codec::Value;
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::exec::QueryResult;
use crate::sql::mode::SessionState;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

const BODY_LEN: usize = 2000;
const ROWS: u64 = 4;

fn open() -> (EngineCore, CleanupGuard) {
    let path = unique_db_path("cte-join-budget");
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            "docs",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(2), false),
                ColumnDef::new("body", ColumnType::Text, false),
            ],
        ))
        .expect("create table");
    let ctx = PolicyContext::with_visibilities("alice", [Visibility::Public]).expect("tenant");
    for id in 1..=ROWS {
        crate::tenant::insert_typed_row(
            &storage,
            "docs",
            &ctx,
            id,
            Visibility::Public,
            &[
                Value::Vector(vec![id as f32, 0.0]),
                Value::Text("x".repeat(BODY_LEN)),
            ],
            &OperationId::parse(&format!("seed-{id}")).expect("op id"),
        )
        .expect("insert");
    }
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        guard,
    )
}

fn run(core: &EngineCore, sql: &str) -> Result<QueryResult, SqlSurfaceError> {
    let ctx = PolicyContext::with_visibilities("alice", [Visibility::Public]).expect("tenant");
    let mut session = SessionState::default();
    match core.execute_sql_in_session(&ctx, &mut session, sql)? {
        crate::sql::SqlOutcome::Query(r) => Ok(r),
        other => panic!("expected Query outcome, got {other:?}"),
    }
}

/// 側述語で結果が 0 行になる自己結合（共有 CTE を 2 回参照）。保持するのは CTE 本文の全行だが、
/// 最終的な JOIN の課金には現れない形。
const SELF_JOIN_EMPTY_RESULT: &str = "WITH c AS MATERIALIZED (SELECT id, body FROM docs) \
     SELECT a.id FROM c a JOIN c b ON a.id = b.id WHERE a.body = 'none' LIMIT 5";

/// 本文 1 部（約 8.4 KB）は収まるが、キャッシュ・参照ごとの複製を足すと収まらない上限では、
/// 側述語で結果が小さくなる文でも `54000` で拒否される（保持中の元入力が課金に現れない漏れの封じ）。
#[test]
fn cached_and_cloned_cte_rows_are_charged_to_the_shared_budget() {
    let (mut core, _g) = open();
    // 全体で 3 部（本体＋キャッシュ＋2 つ目の複製）が要るので、1 部強の上限では足りない。
    core.cte_join_budget_cap_for_test = Some(12_000);
    let err = run(&core, SELF_JOIN_EMPTY_RESULT).expect_err("budget must reject");
    assert_eq!(err.wire_code(), "54000");

    // 十分な上限では同じ文が成功する（上の拒否が予算以外の理由でないことの対照）。
    core.cte_join_budget_cap_for_test = Some(64 * 1024 * 1024);
    let ok = run(&core, SELF_JOIN_EMPTY_RESULT).expect("fits in a large budget");
    assert!(ok.rows.is_empty());
}

/// 共有しない CTE（`NOT MATERIALIZED`）でも評価結果の保持は計上される。1 部も収まらない上限では、
/// 走査の生成中に打ち切られ（確保の前）`54000`。
#[test]
fn scan_result_is_bounded_by_the_remaining_shared_budget() {
    let (mut core, _g) = open();
    core.cte_join_budget_cap_for_test = Some(4_000);
    let err = run(
        &core,
        "WITH c AS NOT MATERIALIZED (SELECT id, body FROM docs) \
         SELECT a.id FROM c a JOIN docs d ON a.id = d.id WHERE a.body = 'none' LIMIT 5",
    )
    .expect_err("one copy does not fit");
    assert_eq!(err.wire_code(), "54000");
}

/// 層（射影）の出力行の見積もりは、同じ列の複数回選択ぶんの複製を数える。
/// 親 1 部だけを追加計上すると、`SELECT body, body, body` が 3 部を確保してから拒否される。
/// 見積もりは `JoinBudget::charge_layer_output` が唯一の入口で、適用の前に呼ばれる。
#[test]
fn layer_output_estimate_counts_repeated_projection_columns() {
    use crate::sql::allowlist::{BufferedRows, Projection};
    use crate::sql::exec::{Cell, ColumnMeta, ResultRow};
    use crate::sql::join::JoinBudget;
    use crate::sql::udf_call::UdfRegistry;

    let parent = QueryResult {
        columns: vec![ColumnMeta::Scalar {
            name: "body".to_string(),
            ty: ColumnType::Text,
        }],
        rows: (0..ROWS)
            .map(|id| ResultRow {
                id,
                score: 0.0,
                cells: vec![Cell::Text("x".repeat(BODY_LEN))],
            })
            .collect(),
    };
    let layer_with = |cols: &[&str]| BufferedRows {
        projection: Projection::Columns(cols.iter().map(|c| c.to_string()).collect()),
        where_predicates: Vec::new(),
        order_by: Vec::new(),
        order_keys: Vec::new(),
        window_items: Vec::new(),
        limit: u32::MAX,
        limit_explicit: false,
        limit_implicit: false,
        offset: 0,
        distinct_on: None,
        expand: None,
    };
    let udfs = UdfRegistry::default();
    let plan = |cols: &[&str]| {
        crate::sql::view_buffered::plan_rows_layer(&parent.columns, "a", &layer_with(cols), &udfs)
            .expect("plan")
    };
    let one = plan(&["body"])
        .rows_output_bytes(&parent)
        .expect("estimable");
    let three = plan(&["body", "body", "body"])
        .rows_output_bytes(&parent)
        .expect("estimable");
    let payload = (BODY_LEN as u64 * ROWS) as usize;
    assert!(one >= payload, "one copy of the payload is counted");
    assert!(three >= 3 * payload, "three copies are counted: {three}");

    // 3 部は収まらず 1 部は収まる上限では、3 回選択の層だけが適用前に `54000` で拒否される。
    let cap = 2 * payload;
    let mut budget = JoinBudget::with_cap(cap);
    budget
        .charge_layer_output(&parent, &plan(&["body"]))
        .expect("one copy fits");
    let mut budget = JoinBudget::with_cap(cap);
    let err = budget
        .charge_layer_output(&parent, &plan(&["body", "body", "body"]))
        .expect_err("three copies exceed the budget");
    assert_eq!(err.wire_code(), "54000");
}

/// 同じ列を複数回選ぶ導出層を SQL から通す（列名リストで改名）。予算が十分なら結果が正しく、
/// 3 部ぶんの保持量を見込む小さい予算では `54000` になる。
#[test]
fn repeated_projection_in_a_derived_layer_is_charged_and_correct() {
    let (mut core, _g) = open();
    let sql = "WITH a AS MATERIALIZED (SELECT id, body FROM docs), \
               b(x, y, z) AS (SELECT body, body, body FROM a) \
               SELECT p.x, q.z FROM b p JOIN b q ON p.x = q.x WHERE p.x = 'none' LIMIT 5";
    core.cte_join_budget_cap_for_test = Some(64 * 1024 * 1024);
    assert!(run(&core, sql).expect("fits").rows.is_empty());
    core.cte_join_budget_cap_for_test = Some(30_000);
    assert_eq!(
        run(&core, sql).expect_err("over budget").wire_code(),
        "54000"
    );
}

/// 系列の派生表を JOIN の入力にする文は、共有予算の超過を行の生成の途中で返す（生成後の計上では
/// ない）。後ろの行で起きる評価エラー（`22012`）や、全行を落とす述語より予算の拒否が先に出る。
#[test]
fn series_slot_is_checked_against_the_shared_budget_while_it_is_built() {
    let (mut core, _g) = open();
    let wide = "x".repeat(BODY_LEN);
    let projected = format!(
        "SELECT d.id FROM docs d JOIN (SELECT s.r, (ARRAY['{wide}'])[1] AS t, 100 / (100 - s.r) AS q \
         FROM generate_series(1, 100) AS s(r)) AS x ON d.id = x.r LIMIT 5"
    );
    // 並べ替えキーも行ごとに計上する（全行のキーを作り切る前に拒否する）。
    let ordered = format!(
        "SELECT d.id FROM docs d JOIN (SELECT s.r FROM generate_series(1, 100) AS s(r) \
         ORDER BY upper('{wide}'), abs(100 / (100 - s.r))) AS x ON d.id = x.r LIMIT 5"
    );
    let filtered = "SELECT d.id FROM docs d JOIN (SELECT s.r FROM generate_series(1, 1000) \
         AS s(r) WHERE s.r < 0) AS x ON d.id = x.r LIMIT 5";

    core.cte_join_budget_cap_for_test = Some(64 * 1024 * 1024);
    assert_eq!(
        run(&core, &projected).expect_err("row 100").wire_code(),
        "22012"
    );
    assert_eq!(
        run(&core, &ordered).expect_err("row 100 key").wire_code(),
        "22012"
    );
    assert!(run(&core, filtered).expect("fits").rows.is_empty());

    // 1 行の中でも、セル化は後ろの式の評価より前に予算で拒否する。
    let one_row = format!(
        "SELECT d.id FROM docs d JOIN (SELECT s.r, (ARRAY['{wide}'])[1] AS t, 100 / (100 - s.r) AS q \
         FROM generate_series(100, 100) AS s(r)) AS x ON d.id = x.r LIMIT 5"
    );
    core.cte_join_budget_cap_for_test = Some(BODY_LEN - 1);
    assert_eq!(run(&core, &one_row).expect_err("cell").wire_code(), "54000");

    core.cte_join_budget_cap_for_test = Some(30_000);
    assert_eq!(
        run(&core, &projected).expect_err("output").wire_code(),
        "54000"
    );
    assert_eq!(
        run(&core, &ordered).expect_err("sort keys").wire_code(),
        "54000"
    );
    assert_eq!(
        run(&core, filtered).expect_err("input").wire_code(),
        "54000"
    );
}

/// 射影・ソートキーの式は、評価の途中で同時に保持する所有値も共有予算の残量で抑える。最終結果が
/// NULL で出力ぶんが予算内でも、途中の文字列 2 本が残量を超えれば `54000`。
#[test]
fn series_slot_bounds_intermediate_expression_values_by_the_shared_budget() {
    let (mut core, _g) = open();
    let wide = "x".repeat(200_000);
    let projected = format!(
        "SELECT d.id FROM docs d JOIN (SELECT s.r, nullif(upper('{wide}'), upper('{wide}')) AS e \
         FROM generate_series(1, 1) AS s(r)) AS x ON d.id = x.r LIMIT 5"
    );
    let ordered = format!(
        "SELECT d.id FROM docs d JOIN (SELECT s.r FROM generate_series(1, 1) AS s(r) \
         ORDER BY nullif(upper('{wide}'), upper('{wide}'))) AS x ON d.id = x.r LIMIT 5"
    );
    for sql in [&projected, &ordered] {
        // 2 本目の `upper` の実行中は、引数 2 個と結果の 3 本ぶん（600,000 バイト）を持つ。
        core.cte_join_budget_cap_for_test = Some(700_000);
        assert_eq!(run(&core, sql).expect("fits").rows.len(), 1);
        core.cte_join_budget_cap_for_test = Some(300_000);
        assert_eq!(
            run(&core, sql).expect_err("intermediates").wire_code(),
            "54000"
        );
    }
}

/// 所有している式の結果はセル・ソートキーへ移すため、残量の半分を超える文字列定数は、評価の
/// 途中で同時に持つ量が残量に収まれば通る。
#[test]
fn series_slot_accepts_wide_values_that_fit_and_rejects_those_that_do_not() {
    let (mut core, _g) = open();
    let wide = "x".repeat(200_000);
    let hex = "ab".repeat(200_000);
    let join =
        |body: String| format!("SELECT d.id FROM docs d JOIN ({body}) AS x ON d.id = x.r LIMIT 5");
    let series = "FROM generate_series(1, 1) AS s(r)";
    // `(文, 拒否する上限, 通る上限)`。通る下限は式の評価の上界で決まる。配列は組み立ての上界が
    // 値より大きく、jsonb の並べ替えキーは解析した木と伸長ぶんを見込むため、余裕を持たせる。
    let cases = [
        (
            join(format!("SELECT s.r, coalesce('{wide}', 'a') AS t {series}")),
            150_000,
            300_000,
        ),
        (
            join(format!(
                "SELECT s.r {series} ORDER BY coalesce('{wide}', 'a')"
            )),
            150_000,
            300_000,
        ),
        (
            join(format!("SELECT s.r {series} ORDER BY upper('{wide}')")),
            300_000,
            500_000,
        ),
        (
            join(format!(
                "SELECT s.r, CAST('{{\"a\":\"{wide}\"}}' AS jsonb) AS j {series}"
            )),
            150_000,
            500_000,
        ),
        (
            join(format!("SELECT s.r, ARRAY['{wide}'] AS a {series}")),
            150_000,
            1_000_000,
        ),
        (
            join(format!(
                "SELECT s.r, CAST('\\x{hex}' AS bytea) AS b {series}"
            )),
            150_000,
            1_500_000,
        ),
        // jsonb のソートキーは原本を持ったまま作るため、原本だけなら収まる上限では拒否する。
        (
            join(format!(
                "SELECT s.r {series} ORDER BY CAST('{{\"a\":\"{wide}\"}}' AS jsonb)"
            )),
            500_000,
            2 * 1024 * 1024,
        ),
        // ウィンドウの状態は行ごとに引数の値を持つため、状態の合計を残量で抑える。
        (
            join(format!(
                "SELECT s.r, count(coalesce('{wide}', 'a')) OVER () AS n \
                 FROM generate_series(1, 10) AS s(r)"
            )),
            1_000_000,
            8 * 1024 * 1024,
        ),
        // 引数の値を全行ぶん持ったまま結果の値を複製するため、状態の上限そのものを残量にする。
        (
            join(format!(
                "SELECT s.r, max(coalesce('{wide}', 'a')) OVER () AS n \
                 FROM generate_series(1, 10) AS s(r)"
            )),
            3_000_000,
            16 * 1024 * 1024,
        ),
    ];
    for (i, (sql, rejected, fits)) in cases.iter().enumerate() {
        core.cte_join_budget_cap_for_test = Some(*fits);
        if let Err(e) = run(&core, sql) {
            panic!("case {i} must fit: {} {e:?}", e.wire_code());
        }
        core.cte_join_budget_cap_for_test = Some(*rejected);
        match run(&core, sql) {
            Ok(_) => panic!("case {i} must be rejected"),
            Err(e) => assert_eq!(e.wire_code(), "54000", "case {i}"),
        }
    }
}

/// 系列の派生表の後処理は、リテラル・`upper`・配列・jsonb の部分木・`WHERE`・集計・ウィンドウの
/// どの式でも、残量を超える確保を始める前に `54000` にする。
#[test]
fn series_slot_rejects_oversized_expression_allocations_before_making_them() {
    let (mut core, _g) = open();
    let wide = "x".repeat(200_000);
    let join =
        |body: String| format!("SELECT d.id FROM docs d JOIN ({body}) AS x ON d.id = x.r LIMIT 5");
    let series = "FROM generate_series(1, 1) AS s(r)";
    // 残量 150,000 は定数 1 本にも、300,000 は定数と `upper` の結果の組にも足りない。
    let cases = [
        (
            join(format!("SELECT s.r, coalesce('{wide}', 'a') AS t {series}")),
            150_000,
        ),
        (
            join(format!("SELECT s.r, upper('{wide}') AS t {series}")),
            300_000,
        ),
        (
            join(format!("SELECT s.r, (ARRAY['{wide}'])[1] AS t {series}")),
            300_000,
        ),
        (
            join(format!(
                "SELECT s.r, CAST('{{\"a\":\"{wide}\"}}' AS jsonb) ->> 'a' AS t {series}"
            )),
            300_000,
        ),
        (
            join(format!("SELECT s.r {series} WHERE upper('{wide}') = 'a'")),
            300_000,
        ),
        (
            join(format!(
                "SELECT s.r {series} WHERE s.r < 0 OR upper('{wide}') = 'a'"
            )),
            300_000,
        ),
        (
            join(format!(
                "SELECT max(s.r) AS r {series} WHERE upper('{wide}') = 'a'"
            )),
            300_000,
        ),
        (
            join(format!(
                "SELECT s.r, count(upper('{wide}')) OVER () AS n {series}"
            )),
            300_000,
        ),
    ];
    for (sql, cap) in &cases {
        core.cte_join_budget_cap_for_test = Some(64 * 1024 * 1024);
        run(&core, sql).expect("fits");
        core.cte_join_budget_cap_for_test = Some(*cap);
        let err = run(&core, sql).expect_err("over budget");
        assert_eq!(err.wire_code(), "54000");
    }
}
