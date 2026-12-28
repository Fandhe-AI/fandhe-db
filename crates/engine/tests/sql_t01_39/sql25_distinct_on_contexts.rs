//! `SELECT DISTINCT ON` を CTE 本文・派生表・集合演算の枝・JOIN・FROM なしの文で受理する結合テスト
//! （Issue #3558。親 #3534）。ポインタ: `docs/spec/04-behavior/sql-surface.md` SQL-25
//! （関連: RLS-7・RLS-8）。契約の根拠は `docs/design/select-distinct-on.md`。
//!
//! フィクスチャは `sql25_distinct_on_determinism.rs` と同じ流儀（id がテナント間で交互・同一 id が複数
//! テナントに存在・他テナントの private 行が最小 id を持つ・NULL キー）。オラクルは `PolicyContext` を
//! 呼ばず、可視行から安定ソートだけで期待値を作る。

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::result_limits::ResultLimits;
use engine::row_codec::Value;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::{Cell, QueryResult};
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

const DIM: usize = 2;
const TENANTS: [&str; 3] = ["tenant-a", "tenant-b", "tenant-c"];

type Truth = (&'static str, u64, Visibility, Option<&'static str>);

/// (テナント, id, 可視性, grp)。`dv` と `dw` に同じ配置の行を入れる。
const ROWS: [Truth; 13] = [
    ("tenant-a", 5, Visibility::Public, Some("k")),
    ("tenant-b", 5, Visibility::Public, Some("k")),
    ("tenant-b", 2, Visibility::Public, Some("k")),
    ("tenant-c", 1, Visibility::Private, Some("k")),
    ("tenant-a", 7, Visibility::Public, Some("m")),
    ("tenant-c", 3, Visibility::Public, Some("m")),
    ("tenant-b", 4, Visibility::Private, Some("p")),
    ("tenant-a", 9, Visibility::Public, Some("q")),
    ("tenant-b", 9, Visibility::Public, Some("q")),
    ("tenant-a", 11, Visibility::Public, None),
    ("tenant-c", 6, Visibility::Public, None),
    ("tenant-b", 8, Visibility::Private, None),
    ("tenant-c", 12, Visibility::Public, Some("m")),
];

fn schema(name: &str, second: &str) -> TableSchema {
    TableSchema::new(
        name,
        vec![
            ColumnDef::new("embedding", ColumnType::Vector(DIM as u32), false),
            ColumnDef::new("grp", ColumnType::Text, true),
            ColumnDef::new(second, ColumnType::Text, false),
        ],
    )
}

fn ctx_for(tenant: &str, allow_private: bool) -> PolicyContext {
    if allow_private {
        PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
            .expect("valid tenant")
    } else {
        PolicyContext::new(tenant).expect("valid tenant")
    }
}

fn build(label: &str, rows: &[Truth], cap: Option<usize>) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&schema("dv", "owner"))
        .expect("create dv");
    storage
        .create_table(&schema("dw", "tag"))
        .expect("create dw");
    storage
        .create_table(&schema("ii", "owner"))
        .expect("create ii");
    // 項を待つ語と同じ綴りの表名（引用付きでだけ書ける）。
    for name in ["on", "not"] {
        storage
            .create_table(&schema(name, "owner"))
            .expect("create keyword-named table");
    }
    for (table, second) in [
        ("dv", "owner"),
        ("dw", "tag"),
        ("on", "owner"),
        ("not", "owner"),
    ] {
        for (n, (tenant, id, vis, grp)) in rows.iter().enumerate() {
            let ctx = ctx_for(tenant, true);
            let second_value = if second == "owner" {
                (*tenant).to_string()
            } else {
                format!("t{id}")
            };
            engine::tenant::insert_typed_row(
                &storage,
                table,
                &ctx,
                *id,
                *vis,
                &[
                    Value::Vector(vec![0.0f32; DIM]),
                    grp.map(|g| Value::Text(g.to_string()))
                        .unwrap_or(Value::Null),
                    Value::Text(second_value),
                ],
                &engine::recovery::required_op_id::OperationId::parse(&format!("op-{table}-{n}"))
                    .expect("valid operation_id"),
            )
            .expect("insert row");
        }
    }
    // 予約語と同名の列を持つ表 `kw`（列名 `offset`・`fetch` の回帰用）。
    storage
        .create_table(&TableSchema::new(
            "kw",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(DIM as u32), false),
                ColumnDef::new("grp", ColumnType::Text, true),
                ColumnDef::new("offset", ColumnType::Text, false),
                ColumnDef::new("fetch", ColumnType::Text, false),
                ColumnDef::new("not", ColumnType::Text, false),
                ColumnDef::new("or", ColumnType::Text, false),
            ],
        ))
        .expect("create kw");
    for (n, (tenant, id, vis, grp)) in rows.iter().enumerate() {
        engine::tenant::insert_typed_row(
            &storage,
            "kw",
            &ctx_for(tenant, true),
            *id,
            *vis,
            &[
                Value::Vector(vec![0.0f32; DIM]),
                grp.map(|g| Value::Text(g.to_string()))
                    .unwrap_or(Value::Null),
                Value::Text((*tenant).to_string()),
                Value::Text(format!("t{id}")),
                Value::Text((*tenant).to_string()),
                Value::Text(format!("t{id}")),
            ],
            &engine::recovery::required_op_id::OperationId::parse(&format!("op-kw-{n}"))
                .expect("valid operation_id"),
        )
        .expect("insert kw row");
    }
    let mut core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    if let Some(cap) = cap {
        core = core.with_result_limits(ResultLimits::new(cap));
    }
    (core, guard)
}

fn visible(rows: &[Truth], viewer: &str, allow_private: bool) -> Vec<Truth> {
    rows.iter()
        .copied()
        .filter(|(t, _, vis, _)| match vis {
            Visibility::Public => true,
            Visibility::Private => *t == viewer && allow_private,
        })
        .collect()
}

type Rep = (Option<String>, u64, String);

/// 独立オラクル: (grp ASC NULLS LAST, id, tenant バイト順) の安定ソート後にグループ先頭だけを残す。
fn oracle(visible: &[Truth]) -> Vec<Rep> {
    let mut v = visible.to_vec();
    v.sort_by(|a, b| {
        let ka = (a.3.is_none(), a.3, a.1, a.0.as_bytes());
        let kb = (b.3.is_none(), b.3, b.1, b.0.as_bytes());
        ka.cmp(&kb)
    });
    let mut out: Vec<Rep> = Vec::new();
    let mut last: Option<Option<&str>> = None;
    for (t, id, _, g) in v {
        if last != Some(g) {
            out.push((g.map(str::to_string), id, t.to_string()));
            last = Some(g);
        }
    }
    out
}

fn reps(result: &QueryResult) -> Vec<Rep> {
    result
        .rows
        .iter()
        .map(|r| {
            let g = match &r.cells[0] {
                Cell::Text(s) => Some(s.clone()),
                Cell::Null => None,
                o => panic!("grp: {o:?}"),
            };
            let id = match &r.cells[1] {
                Cell::Integer(n) => *n,
                o => panic!("id: {o:?}"),
            };
            let owner = match &r.cells[2] {
                Cell::Text(s) => s.clone(),
                o => panic!("owner: {o:?}"),
            };
            (g, id, owner)
        })
        .collect()
}

/// グループ内の代表を `id` 降順（同点は tenant バイト順）で選ぶオラクル。
fn oracle_id_desc(visible: &[Truth]) -> Vec<Rep> {
    let mut v = visible.to_vec();
    v.sort_by(|a, b| {
        let ka = (a.3.is_none(), a.3, std::cmp::Reverse(a.1), a.0.as_bytes());
        let kb = (b.3.is_none(), b.3, std::cmp::Reverse(b.1), b.0.as_bytes());
        ka.cmp(&kb)
    });
    let mut out: Vec<Rep> = Vec::new();
    let mut last: Option<Option<&str>> = None;
    for (t, id, _, g) in v {
        if last != Some(g) {
            out.push((g.map(str::to_string), id, t.to_string()));
            last = Some(g);
        }
    }
    out
}

fn sorted(mut v: Vec<Rep>) -> Vec<Rep> {
    v.sort();
    v
}

fn run(core: &EngineCore, ctx: &PolicyContext, sql: &str) -> Vec<Rep> {
    reps(
        &core
            .execute_sql(ctx, sql)
            .unwrap_or_else(|e| panic!("{sql}: {} {e}", e.wire_code())),
    )
}

fn err_of(core: &EngineCore, ctx: &PolicyContext, sql: &str) -> (String, String) {
    match core.execute_sql(ctx, sql) {
        Ok(r) => panic!("{sql}: expected an error, got {} rows", r.rows.len()),
        Err(e) => (e.wire_code().to_string(), e.to_string()),
    }
}

/// 可視な `dw` の id 集合（JOIN の相手側）。
fn visible_ids(rows: &[Truth], viewer: &str, allow_private: bool) -> Vec<u64> {
    visible(rows, viewer, allow_private)
        .iter()
        .map(|r| r.1)
        .collect()
}

/// 内部結合で相手が存在する `dv` 行。
fn inner_joined(rows: &[Truth], viewer: &str, allow_private: bool) -> Vec<Truth> {
    let ids = visible_ids(rows, viewer, allow_private);
    visible(rows, viewer, allow_private)
        .into_iter()
        .filter(|r| ids.contains(&r.1))
        .collect()
}

const C_ASC: &str = "SELECT DISTINCT ON (grp) grp, id, owner FROM dv ORDER BY grp, id, owner";
const C_DESC: &str = "SELECT DISTINCT ON (grp) grp, id, owner FROM dv ORDER BY grp, id DESC, owner";
const C_NONE: &str = "SELECT DISTINCT ON (grp) grp, id, owner FROM dv";

fn each_viewer(mut f: impl FnMut(&'static str, bool, &PolicyContext)) {
    for tenant in TENANTS {
        for allow_private in [false, true] {
            f(tenant, allow_private, &ctx_for(tenant, allow_private));
        }
    }
}

/// CTE 本文: ORDER BY あり・なし・MATERIALIZED 指定・本文の LIMIT/OFFSET・外側の LIMIT/OFFSET・
/// 複数参照・JOIN の入力。
#[test]
fn cte_body_distinct_on_matches_oracle() {
    let (core, _g) = build("sql25-don-ctx-cte", &ROWS, None);
    each_viewer(|tenant, ap, ctx| {
        let vis = visible(&ROWS, tenant, ap);
        let asc = oracle(&vis);
        let desc = oracle_id_desc(&vis);
        let label = format!("{tenant} {ap}");
        for (body, want) in [(C_ASC, &asc), (C_DESC, &desc), (C_NONE, &asc)] {
            for hint in ["", "MATERIALIZED ", "NOT MATERIALIZED "] {
                let sql = format!("WITH c AS {hint}({body}) SELECT * FROM c");
                assert_eq!(&run(&core, ctx, &sql), want, "{label} {sql}");
            }
        }
        // 本文の LIMIT/OFFSET と外側の LIMIT/OFFSET の総当たり。
        for l in 1..=asc.len() + 1 {
            for o in 0..=asc.len() {
                let want: Vec<Rep> = asc.iter().skip(o).take(l).cloned().collect();
                let sql = format!("WITH c AS ({C_ASC} LIMIT {l} OFFSET {o}) SELECT * FROM c");
                assert_eq!(run(&core, ctx, &sql), want, "{label} {sql}");
                let sql = format!("WITH c AS ({C_ASC}) SELECT * FROM c LIMIT {l} OFFSET {o}");
                assert_eq!(run(&core, ctx, &sql), want, "{label} {sql}");
            }
        }
        // 複数参照（自己結合）。
        let sql = format!(
            "WITH c AS ({C_ASC}) SELECT x.grp, x.id, x.owner FROM c x JOIN c y ON x.id = y.id"
        );
        let want: Vec<Rep> = asc
            .iter()
            .flat_map(|x| asc.iter().filter(|y| y.1 == x.1).map(move |_| x.clone()))
            .collect();
        assert_eq!(sorted(run(&core, ctx, &sql)), sorted(want), "{label} {sql}");
        // CTE を JOIN の入力にする（slot 経路）。
        let ids = visible_ids(&ROWS, tenant, ap);
        let sql = format!(
            "WITH c AS ({C_ASC}) SELECT c.grp, c.id, c.owner FROM c JOIN dw ON c.id = dw.id"
        );
        let want: Vec<Rep> = asc
            .iter()
            .flat_map(|x| ids.iter().filter(|i| **i == x.1).map(move |_| x.clone()))
            .collect();
        assert_eq!(sorted(run(&core, ctx, &sql)), sorted(want), "{label} {sql}");
    });
}

/// WITH 主クエリ: インライン・明示 MATERIALIZED・tail（具体化強制）・再帰・派生表の外側・JOIN。
#[test]
fn with_main_distinct_on_matches_oracle() {
    let (core, _g) = build("sql25-don-ctx-with-main", &ROWS, None);
    each_viewer(|tenant, ap, ctx| {
        let asc = oracle(&visible(&ROWS, tenant, ap));
        let desc = oracle_id_desc(&visible(&ROWS, tenant, ap));
        let label = format!("{tenant} {ap}");
        let body = "SELECT grp, id, owner FROM dv";
        let tail = "SELECT grp, id, owner FROM dv ORDER BY id";
        for (order, want) in [("grp, id, owner", &asc), ("grp, id DESC, owner", &desc)] {
            let main = format!("SELECT DISTINCT ON (grp) grp, id, owner FROM c ORDER BY {order}");
            for with in [
                format!("WITH c AS ({body})"),
                format!("WITH c AS MATERIALIZED ({body})"),
                format!("WITH c AS ({tail})"),
                format!("WITH p AS ({body}), c AS (SELECT * FROM p)"),
            ] {
                let sql = format!("{with} {main}");
                assert_eq!(&run(&core, ctx, &sql), want, "{label} {sql}");
            }
            let sql =
                format!("SELECT DISTINCT ON (grp) grp, id, owner FROM ({body}) c ORDER BY {order}");
            assert_eq!(&run(&core, ctx, &sql), want, "{label} {sql}");
        }
        // 再帰 CTE の結果への主クエリ。可視行すべてをアンカー項で取り込むので期待値は同じ。
        let sql = "WITH RECURSIVE r AS (SELECT grp, id, owner FROM dv UNION ALL \
                   SELECT grp, id, owner FROM r WHERE id < 0) \
                   SELECT DISTINCT ON (grp) grp, id, owner FROM r ORDER BY grp, id, owner";
        assert_eq!(run(&core, ctx, sql), asc, "{label} {sql}");
        // 序数キーは具体化経路でも同じ結果。LIMIT/OFFSET は重複排除の後。
        for l in 1..=asc.len() + 1 {
            for o in 0..=asc.len() {
                let want: Vec<Rep> = asc.iter().skip(o).take(l).cloned().collect();
                for with in [body, tail] {
                    let sql = format!(
                        "WITH c AS ({with}) SELECT DISTINCT ON (1) grp, id, owner FROM c \
                         ORDER BY 1, 2, 3 LIMIT {l} OFFSET {o}"
                    );
                    assert_eq!(run(&core, ctx, &sql), want, "{label} {sql}");
                }
            }
        }
        // WITH 主クエリの JOIN。
        let inner = oracle(&inner_joined(&ROWS, tenant, ap));
        let sql = format!(
            "WITH c AS ({body}) SELECT DISTINCT ON (c.grp) c.grp, c.id, c.owner \
             FROM c JOIN dw ON c.id = dw.id ORDER BY c.grp, c.id, c.owner"
        );
        // `dw` の id は複数テナントで重複するため、結合後の行は増えるが代表は変わらない。
        assert_eq!(run(&core, ctx, &sql), inner, "{label} {sql}");
    });
}

/// 派生表: 単独・JOIN の入力・LATERAL（左側を参照する形）の内側。
#[test]
fn derived_table_distinct_on_matches_oracle() {
    let (core, _g) = build("sql25-don-ctx-derived", &ROWS, None);
    each_viewer(|tenant, ap, ctx| {
        let vis = visible(&ROWS, tenant, ap);
        let asc = oracle(&vis);
        let desc = oracle_id_desc(&vis);
        let label = format!("{tenant} {ap}");
        for (body, want) in [(C_ASC, &asc), (C_DESC, &desc), (C_NONE, &asc)] {
            let sql = format!("SELECT * FROM ({body}) t");
            assert_eq!(&run(&core, ctx, &sql), want, "{label} {sql}");
        }
        for l in 1..=asc.len() + 1 {
            for o in 0..=asc.len() {
                let want: Vec<Rep> = asc.iter().skip(o).take(l).cloned().collect();
                let sql = format!("SELECT * FROM ({C_ASC} LIMIT {l} OFFSET {o}) t");
                assert_eq!(run(&core, ctx, &sql), want, "{label} {sql}");
            }
        }
        let ids = visible_ids(&ROWS, tenant, ap);
        let sql = format!("SELECT d.grp, d.id, d.owner FROM ({C_ASC}) d JOIN dw ON d.id = dw.id");
        let want: Vec<Rep> = asc
            .iter()
            .flat_map(|x| ids.iter().filter(|i| **i == x.1).map(move |_| x.clone()))
            .collect();
        assert_eq!(sorted(run(&core, ctx, &sql)), sorted(want), "{label} {sql}");
        // LATERAL: 外側の行ごとに、可視な `dv` の `id <= dw.id` を grp ごとに `id` 最大で 1 行にする。
        let sql = "SELECT d.grp, d.id, d.owner FROM dw, LATERAL (SELECT DISTINCT ON (grp) grp, id, owner \
                   FROM dv WHERE dv.id <= dw.id ORDER BY grp, id DESC, owner) d";
        let want: Vec<Rep> = vis
            .iter()
            .flat_map(|w| {
                let inner: Vec<Truth> = vis.iter().copied().filter(|r| r.1 <= w.1).collect();
                oracle_id_desc(&inner)
            })
            .collect();
        assert_eq!(sorted(run(&core, ctx, sql)), sorted(want), "{label} {sql}");
        // 外側参照を持つ本文でも先頭一致の不一致は 42P10。
        let sql = "SELECT dw.id FROM dw, LATERAL (SELECT DISTINCT ON (grp) grp, id FROM dv WHERE dv.id = dw.id ORDER BY id) d";
        assert_eq!(err_of(&core, ctx, sql).0, "42P10", "{label} {sql}");
    });
}

/// 集合演算の枝（括弧なし・括弧付き）。結果は順序に依らない多重集合で比較する。
#[test]
fn set_operation_branch_distinct_on_matches_oracle() {
    let (core, _g) = build("sql25-don-ctx-set", &ROWS, None);
    each_viewer(|tenant, ap, ctx| {
        let vis = visible(&ROWS, tenant, ap);
        let asc = oracle(&vis);
        let desc = oracle_id_desc(&vis);
        let label = format!("{tenant} {ap}");
        let all: Vec<Rep> = vis
            .iter()
            .map(|(t, id, _, g)| (g.map(str::to_string), *id, (*t).to_string()))
            .collect();
        let id5: Vec<Rep> = all.iter().filter(|r| r.1 == 5).cloned().collect();
        let other = "SELECT grp, id, owner FROM dv WHERE id = 5";
        let union_all = |left: &[Rep]| -> Vec<Rep> {
            left.iter().cloned().chain(id5.iter().cloned()).collect()
        };
        let dedup = |mut v: Vec<Rep>| {
            v.sort();
            v.dedup();
            v
        };
        // 括弧なしの枝。
        let sql = format!("{C_NONE} UNION ALL {other}");
        assert_eq!(
            sorted(run(&core, ctx, &sql)),
            sorted(union_all(&asc)),
            "{label} {sql}"
        );
        let sql = format!("{C_NONE} UNION {other}");
        assert_eq!(
            sorted(run(&core, ctx, &sql)),
            dedup(union_all(&asc)),
            "{label} {sql}"
        );
        let sql = format!("{C_NONE} INTERSECT {other}");
        let want: Vec<Rep> = dedup(asc.iter().filter(|r| id5.contains(r)).cloned().collect());
        assert_eq!(sorted(run(&core, ctx, &sql)), want, "{label} {sql}");
        let sql = format!("{C_NONE} EXCEPT {other}");
        let want: Vec<Rep> = dedup(asc.iter().filter(|r| !id5.contains(r)).cloned().collect());
        assert_eq!(sorted(run(&core, ctx, &sql)), want, "{label} {sql}");
        // 右側の枝が DISTINCT ON。
        let sql = format!("{other} UNION ALL {C_NONE}");
        assert_eq!(
            sorted(run(&core, ctx, &sql)),
            sorted(union_all(&asc)),
            "{label} {sql}"
        );
        // 括弧付きで ORDER BY / LIMIT を持つ枝。
        for l in 1..=asc.len() + 1 {
            let want: Vec<Rep> = desc.iter().take(l).cloned().collect();
            let sql = format!("({C_DESC} LIMIT {l}) UNION ALL {other}");
            let expected: Vec<Rep> = want.iter().cloned().chain(id5.iter().cloned()).collect();
            assert_eq!(
                sorted(run(&core, ctx, &sql)),
                sorted(expected),
                "{label} {sql}"
            );
        }
        // 全体の ORDER BY・LIMIT・OFFSET との併用。
        for l in 1..=asc.len() + 1 {
            for o in 0..=asc.len() {
                let sql =
                    format!("{C_NONE} UNION ALL {other} ORDER BY 2, 3, 1 LIMIT {l} OFFSET {o}");
                let mut full = union_all(&asc);
                full.sort_by(|a, b| (a.1, &a.2, &a.0).cmp(&(b.1, &b.2, &b.0)));
                let want: Vec<Rep> = full.into_iter().skip(o).take(l).collect();
                assert_eq!(run(&core, ctx, &sql), want, "{label} {sql}");
            }
        }
    });
}

const J_BASE: &str = "FROM dv a JOIN dw b ON a.id = b.id";
const J_LEFT: &str = "FROM dv a LEFT JOIN dw b ON a.id = b.id";

/// JOIN: 内部・左外部結合、ON キーの書き方（修飾・別名・序数）、ORDER BY との先頭一致と末尾補完、
/// NULL キー、LIMIT/OFFSET の総当たり。
#[test]
fn join_distinct_on_matches_oracle() {
    let (core, _g) = build("sql25-don-ctx-join", &ROWS, None);
    each_viewer(|tenant, ap, ctx| {
        let inner = oracle(&inner_joined(&ROWS, tenant, ap));
        let inner_desc = oracle_id_desc(&inner_joined(&ROWS, tenant, ap));
        let left = oracle(&visible(&ROWS, tenant, ap));
        let label = format!("{tenant} {ap}");
        let sel = "a.grp, a.id, a.owner";
        for (kind, from, want) in [("inner", J_BASE, &inner), ("left", J_LEFT, &left)] {
            // ON キー: 修飾・序数・別名。ORDER BY に全タイブレークを書く／ON キーを末尾補完する。
            for on in ["a.grp", "1"] {
                let sql =
                    format!("SELECT DISTINCT ON ({on}) {sel} {from} ORDER BY a.grp, a.id, a.owner");
                assert_eq!(&run(&core, ctx, &sql), want, "{label} {kind} {sql}");
            }
            let sql = format!(
                "SELECT DISTINCT ON (g) a.grp AS g, a.id, a.owner {from} ORDER BY a.grp, a.id, a.owner"
            );
            assert_eq!(&run(&core, ctx, &sql), want, "{label} {kind} {sql}");
            // ORDER BY が ON キーを含まない先頭を持たない（ON キーだけ末尾補完される）形は、ORDER BY を
            // 持たない形と同じ ON キー順になる。
            let sql = format!("SELECT DISTINCT ON (a.grp) {sel} {from} ORDER BY a.grp NULLS LAST");
            let got = run(&core, ctx, &sql);
            assert_eq!(
                got.iter().map(|r| r.0.clone()).collect::<Vec<_>>(),
                want.iter().map(|r| r.0.clone()).collect::<Vec<_>>(),
                "{label} {kind} {sql}"
            );
            // LIMIT/OFFSET の総当たり（重複排除は OFFSET/LIMIT より前）。
            for l in 1..=want.len() + 1 {
                for o in 0..=want.len() {
                    let w: Vec<Rep> = want.iter().skip(o).take(l).cloned().collect();
                    let sql = format!(
                        "SELECT DISTINCT ON (a.grp) {sel} {from} ORDER BY a.grp, a.id, a.owner LIMIT {l} OFFSET {o}"
                    );
                    assert_eq!(run(&core, ctx, &sql), w, "{label} {kind} {sql}");
                }
            }
        }
        // 降順の代表選択と、ON キーが ORDER BY の先頭より前に並ぶ順序（DESC の ON キー）。
        let sql =
            format!("SELECT DISTINCT ON (a.grp) {sel} {J_BASE} ORDER BY a.grp, a.id DESC, a.owner");
        assert_eq!(run(&core, ctx, &sql), inner_desc, "{label} {sql}");
        let sql = format!(
            "SELECT DISTINCT ON (a.grp) {sel} {J_BASE} ORDER BY a.grp DESC NULLS FIRST, a.id, a.owner"
        );
        let mut rev = inner.clone();
        rev.reverse();
        assert_eq!(run(&core, ctx, &sql), rev, "{label} {sql}");
        // `*` の投影。
        let sql = "SELECT DISTINCT ON (a.grp) * FROM dv a JOIN dw b ON a.id = b.id ORDER BY a.grp, a.id, a.owner, b.tag";
        let r = core
            .execute_sql(ctx, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        assert_eq!(r.rows.len(), inner.len(), "{label} {sql}");
    });
}

/// 式キーの値（独立オラクル用）。
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum KeyVal {
    Int(i64),
    Text(String),
}

/// `(dv の行, 結合相手の dw の行があるか)` の並びを、キー → id → tenant の安定ソートで代表選択する。
/// NULL キーは昇順で末尾、降順で先頭（PostgreSQL の既定）。
fn oracle_by_key(
    tuples: &[(Truth, bool)],
    descending: bool,
    key: impl Fn(&Truth, bool) -> Option<KeyVal>,
) -> Vec<Rep> {
    let mut v: Vec<(Option<KeyVal>, Truth)> =
        tuples.iter().map(|(a, m)| (key(a, *m), *a)).collect();
    v.sort_by(|(ka, a), (kb, b)| {
        let ord = (ka.is_none(), ka).cmp(&(kb.is_none(), kb));
        let ord = if descending { ord.reverse() } else { ord };
        ord.then_with(|| (a.1, a.0.as_bytes()).cmp(&(b.1, b.0.as_bytes())))
    });
    let mut out: Vec<Rep> = Vec::new();
    let mut last: Option<Option<KeyVal>> = None;
    for (k, (t, id, _, g)) in v {
        if last.as_ref() != Some(&k) {
            out.push((g.map(str::to_string), id, t.to_string()));
            last = Some(k);
        }
    }
    out
}

/// JOIN の式キー: 内部・左外部結合、整数の除算・文字列・NULL 補完・`CASE`、列キーとの混在、
/// `DESC`、序数・括弧、`LIMIT`／`OFFSET`。
#[test]
fn join_expression_keys_match_oracle() {
    let (core, _g) = build("sql25-don-ctx-jexpr", &ROWS, None);
    type KeyFn = fn(&Truth, bool) -> Option<KeyVal>;
    let cases: [(&str, KeyFn); 11] = [
        ("CASE WHEN a.id > 4 THEN true ELSE false END", |a, _| {
            Some(KeyVal::Int(i64::from(a.1 > 4)))
        }),
        ("a.id + 1", |a, _| Some(KeyVal::Int(a.1 as i64 + 1))),
        ("a.id / 2", |a, _| Some(KeyVal::Int(a.1 as i64 / 2))),
        ("upper(a.grp)", |a, _| {
            a.3.map(|g| KeyVal::Text(g.to_uppercase()))
        }),
        ("a.grp || 'x'", |a, _| {
            a.3.map(|g| KeyVal::Text(format!("{g}x")))
        }),
        ("coalesce(a.grp, 'zz')", |a, _| {
            Some(KeyVal::Text(a.3.unwrap_or("zz").to_string()))
        }),
        ("coalesce(b.tag, 'none')", |a, matched| {
            Some(KeyVal::Text(if matched {
                format!("t{}", a.1)
            } else {
                "none".to_string()
            }))
        }),
        ("CASE WHEN a.id > 4 THEN 'hi' ELSE 'lo' END", |a, _| {
            Some(KeyVal::Text(if a.1 > 4 { "hi" } else { "lo" }.to_string()))
        }),
        // 単純形 `CASE` の被演算子が修飾列・修飾列で始まる式・入れ子の形。
        ("CASE a.id WHEN 1 THEN 'one' ELSE 'other' END", |a, _| {
            Some(KeyVal::Text(
                if a.1 == 1 { "one" } else { "other" }.to_string(),
            ))
        }),
        (
            "CASE a.id + 0 WHEN 1 THEN 'one' ELSE 'other' END",
            |a, _| {
                Some(KeyVal::Text(
                    if a.1 == 1 { "one" } else { "other" }.to_string(),
                ))
            },
        ),
        (
            "CASE WHEN a.id > 0 THEN CASE a.id WHEN 1 THEN 'one' ELSE 'other' END END",
            |a, _| {
                Some(KeyVal::Text(
                    if a.1 == 1 { "one" } else { "other" }.to_string(),
                ))
            },
        ),
    ];
    each_viewer(|tenant, ap, ctx| {
        let ids = visible_ids(&ROWS, tenant, ap);
        // `dw` は `dv` と同じ配置なので、内部結合も左外部結合も全可視行に相手がある。
        let tuples: Vec<(Truth, bool)> = visible(&ROWS, tenant, ap)
            .into_iter()
            .map(|a| (a, ids.contains(&a.1)))
            .collect();
        for (expr, key) in &cases {
            for from in [J_BASE, J_LEFT] {
                for desc in [false, true] {
                    let want = oracle_by_key(&tuples, desc, key);
                    let dir = if desc { "DESC" } else { "ASC" };
                    let sql = format!(
                        "SELECT DISTINCT ON ({expr}) a.grp, a.id, a.owner {from} \
                         ORDER BY {expr} {dir}, a.id, a.owner"
                    );
                    assert_eq!(run(&core, ctx, &sql), want, "{tenant} {ap} {sql}");
                    for (l, o) in [(1, 0), (2, 1), (20, 2)] {
                        let w: Vec<Rep> = want.iter().skip(o).take(l).cloned().collect();
                        let page = format!("{sql} LIMIT {l} OFFSET {o}");
                        assert_eq!(run(&core, ctx, &page), w, "{tenant} {ap} {page}");
                    }
                }
            }
            // ORDER BY なしは式キー順の 1 グループ 1 行。
            let sql = format!("SELECT DISTINCT ON ({expr}) a.grp, a.id, a.owner {J_BASE}");
            assert_eq!(
                run(&core, ctx, &sql).len(),
                oracle_by_key(&tuples, false, key).len(),
                "{tenant} {ap} {sql}"
            );
        }
        // 左外部結合で補完された側の列は NULL として式へ渡る。
        let sql = "SELECT DISTINCT ON (coalesce(b.tag, 'none')) a.grp, a.id, a.owner FROM dv a \
                   LEFT JOIN dw b ON a.id = b.id AND a.grp = b.grp \
                   ORDER BY coalesce(b.tag, 'none'), a.id, a.owner";
        let want = oracle_by_key(&tuples, false, |a, _| {
            Some(KeyVal::Text(if a.3.is_some() {
                format!("t{}", a.1)
            } else {
                "none".to_string()
            }))
        });
        assert_eq!(run(&core, ctx, sql), want, "{tenant} {ap} {sql}");
        // 修飾の有無が違う同じ式・括弧だけの列・`*`・自己結合・3 表・`USING` の統合列。
        let plus = oracle_by_key(&tuples, false, cases[1].1);
        for sql in [
            "SELECT DISTINCT ON (owner || tag) a.grp, a.id, a.owner FROM dv a JOIN dw b ON a.id = b.id \
             ORDER BY a.owner || b.tag, a.id, a.owner",
            "SELECT DISTINCT ON (a.id + 1) a.grp, a.id, a.owner FROM dv a JOIN dw b USING (id) \
             ORDER BY a.id + 1, a.id, a.owner",
            "SELECT DISTINCT ON (id + 1) a.grp, a.id, a.owner FROM dv a JOIN dw b USING (id) \
             ORDER BY id + 1, a.id, a.owner",
            "SELECT DISTINCT ON (a.id + 1) a.grp, a.id, a.owner FROM dv a FULL JOIN dw b USING (id) \
             ORDER BY a.id + 1, a.id, a.owner",
            "SELECT DISTINCT ON (a.id + 1) a.grp, a.id, a.owner FROM dv a JOIN dw b ON a.id = b.id \
             JOIN dw c ON c.id = b.id ORDER BY a.id + 1, a.id, a.owner",
        ] {
            let got = run(&core, ctx, sql);
            if sql.contains("owner || tag") {
                // `dw.tag` は `t<id>` なので、キーは `<dv の tenant>t<id>`。
                let want = oracle_by_key(&tuples, false, |a, _| {
                    Some(KeyVal::Text(format!("{}t{}", a.0, a.1)))
                });
                assert_eq!(got, want, "{tenant} {ap} {sql}");
            } else {
                assert_eq!(got, plus, "{tenant} {ap} {sql}");
            }
        }
        let want = oracle_by_key(&tuples, false, |a, _| Some(KeyVal::Int(a.1 as i64)));
        for sql in [
            "SELECT DISTINCT ON ((a.id)) a.grp, a.id, a.owner FROM dv a JOIN dw b ON a.id = b.id \
             ORDER BY a.id, a.owner",
            "SELECT DISTINCT ON (a.id) a.grp, a.id, a.owner FROM dv a JOIN dw b ON a.id = b.id \
             ORDER BY (a.id), a.owner",
        ] {
            assert_eq!(run(&core, ctx, sql), want, "{tenant} {ap} {sql}");
        }
        // `WITH` 主クエリの JOIN（CTE の行 `id` を使う式）と、派生表・LATERAL を入力にする JOIN。
        for sql in [
            "WITH c AS (SELECT id, grp, owner FROM dv) SELECT DISTINCT ON (c.id + 1) c.grp, c.id, c.owner \
             FROM c JOIN dw b ON c.id = b.id ORDER BY c.id + 1, c.owner",
            "SELECT DISTINCT ON (t.id + 1) t.grp, t.id, t.owner FROM (SELECT id, grp, owner FROM dv) t \
             JOIN dw b ON t.id = b.id ORDER BY t.id + 1, t.owner",
            "SELECT DISTINCT ON (a.id + 1) a.grp, a.id, a.owner FROM dv a, \
             LATERAL (SELECT id FROM dw WHERE dw.id = a.id) s ORDER BY a.id + 1, a.id, a.owner",
        ] {
            assert_eq!(run(&core, ctx, sql), plus, "{tenant} {ap} {sql}");
        }
    });
}

/// 不可視行の値だけがエラーになる式は成功し、不可視行を持たない対照 DB と一致する。
#[test]
fn join_expression_keys_are_not_evaluated_on_invisible_rows() {
    let (core, _g1) = build("sql25-don-ctx-jinv1", &ROWS, None);
    let viewer_rows = visible(&ROWS, "tenant-a", false);
    let (control, _g2) = build("sql25-don-ctx-jinv2", &viewer_rows, None);
    let ctx = ctx_for("tenant-a", false);
    // id 1・4・8 は `tenant-a` に見えない private 行だけが持つ。
    for hidden in [1u64, 4, 8] {
        assert!(!viewer_rows.iter().any(|r| r.1 == hidden));
        let sql = format!(
            "SELECT DISTINCT ON (1 / (a.id - {hidden})) a.grp, a.id, a.owner {J_BASE} \
             ORDER BY 1 / (a.id - {hidden}), a.id, a.owner"
        );
        assert_eq!(run(&core, &ctx, &sql), run(&control, &ctx, &sql), "{sql}");
    }
}

/// ORDER BY なしの JOIN の代表は、再実行・挿入順に依らず決定的（結合直後の順序の先頭）。
#[test]
fn join_distinct_on_is_deterministic_without_full_order() {
    let (core, _g1) = build("sql25-don-ctx-jdet1", &ROWS, None);
    let mut reversed = ROWS;
    reversed.reverse();
    let (core2, _g2) = build("sql25-don-ctx-jdet2", &reversed, None);
    let sql = format!("SELECT DISTINCT ON (a.grp) a.grp, a.id, a.owner {J_BASE}");
    each_viewer(|tenant, ap, ctx| {
        let first = run(&core, ctx, &sql);
        for _ in 0..10 {
            assert_eq!(run(&core, ctx, &sql), first, "{tenant} {ap}");
        }
        assert_eq!(
            run(&core2, ctx, &sql),
            first,
            "{tenant} {ap} reversed insert order"
        );
        // グループ数は ON キーの異なり数（可視な内部結合行のグループ）に一致する。
        assert_eq!(
            first.iter().map(|r| r.0.clone()).collect::<Vec<_>>(),
            oracle(&inner_joined(&ROWS, tenant, ap))
                .iter()
                .map(|r| r.0.clone())
                .collect::<Vec<_>>()
        );
    });
}

/// FROM なしの文: 0 行か 1 行で、重複排除は恒等。
// intentional: docs/design/select-distinct-on.md
#[test]
fn from_less_distinct_on_returns_the_single_row() {
    let (core, _g) = build("sql25-don-ctx-fromless", &ROWS, None);
    let ctx = ctx_for("tenant-a", false);
    let rows = |sql: &str| {
        core.execute_sql(&ctx, sql)
            .unwrap_or_else(|e| panic!("{sql}: {} {e}", e.wire_code()))
            .rows
            .len()
    };
    assert_eq!(rows("SELECT DISTINCT ON (1) 1, 'a'"), 1);
    assert_eq!(rows("SELECT DISTINCT ON (x) 1 AS x, 2"), 1);
    assert_eq!(rows("SELECT DISTINCT ON (x) 1 AS x, 1 AS x"), 1);
    assert_eq!(rows("SELECT DISTINCT ON (x, 2) 1 AS x, 2"), 1);
    assert_eq!(rows("SELECT DISTINCT ON (x) 1 AS x WHERE false"), 0);
    assert_eq!(rows("SELECT DISTINCT ON (1) 1 LIMIT 1 OFFSET 1"), 0);
    assert_eq!(rows("SELECT DISTINCT ON (1) 1 LIMIT 1"), 1);
    assert_eq!(rows("SELECT DISTINCT ON (1) 1;"), 1);
    for (sql, code) in [
        ("SELECT DISTINCT ON (lang) 1", "42703"),
        ("SELECT DISTINCT ON () 1", "42601"),
        ("SELECT DISTINCT ON (1 1", "42601"),
        ("SELECT DISTINCT ON (1,) 1", "42601"),
        ("SELECT DISTINCT ON (5) 1", "42P10"),
        ("SELECT DISTINCT ON (x) 1 AS x, 2 AS x", "0A000"),
    ] {
        assert_eq!(err_of(&core, &ctx, sql).0, code, "{sql}");
    }
    // 集計項目・HAVING は最大 1 行で恒等（PG17 と一致）。
    assert_eq!(rows("SELECT DISTINCT ON (1) count(*)"), 1);
    assert_eq!(
        rows("SELECT DISTINCT ON (1) count(*) HAVING count(*) > 1"),
        0
    );
    // 集合演算の定数枝（PG17 と一致）。
    let base = rows("SELECT grp FROM dv");
    assert_eq!(
        rows("SELECT DISTINCT ON (1) 'z' UNION ALL SELECT grp FROM dv"),
        base + 1
    );
    assert_eq!(
        rows("SELECT grp FROM dv UNION ALL SELECT DISTINCT ON (x) 'z' AS x"),
        base + 1
    );
    assert_eq!(
        err_of(
            &core,
            &ctx,
            "SELECT DISTINCT ON (5) 'z' UNION SELECT grp FROM dv"
        )
        .0,
        "42P10"
    );
    assert_eq!(
        err_of(
            &core,
            &ctx,
            "SELECT grp FROM dv UNION SELECT DISTINCT ON (nope) 'z'"
        )
        .0,
        "42703"
    );
    // 同名の別名が異なる集計を指すときは曖昧（0A000）。同じ集計なら受理する。
    assert_eq!(
        err_of(
            &core,
            &ctx,
            "SELECT DISTINCT ON (n) count(*) AS n, sum(1) AS n"
        )
        .0,
        "0A000"
    );
    assert_eq!(
        rows("SELECT DISTINCT ON (n) count(*) AS n, count(*) AS n"),
        1
    );
    // 定数枝の式キー・集計項目・`WHERE`／`HAVING`（PG17 と一致）。
    let base = rows("SELECT grp FROM dv");
    for (head, extra) in [
        ("SELECT DISTINCT ON (1 + 1) 'z'", 1),
        ("SELECT DISTINCT ON (1) count(*)", 1),
        ("SELECT DISTINCT ON (1) count(*) HAVING count(*) > 5", 0),
        ("SELECT DISTINCT ON (1) 'z' WHERE false", 0),
    ] {
        // 集計の枝の相手は同じ型の 1 行にする。
        let others = if head.contains("count") { 1 } else { base };
        let tail = if head.contains("count") {
            "SELECT count(*) FROM dv"
        } else {
            "SELECT grp FROM dv"
        };
        let sql = format!("{head} UNION ALL {tail}");
        assert_eq!(rows(&sql), others + extra, "{sql}");
    }
}

/// 不一致・個数超過・併用・未知列の SQLSTATE は全テナントで同一（文言も同一）で、値・テナントを含まない。
// JOIN の式キーのうち、サブクエリ・ルーチン・集計形は未対応の形。
// tracked: #4586
// intentional: docs/design/select-distinct-on.md
#[test]
fn error_contract_is_identical_for_all_tenants() {
    let (core, _g) = build("sql25-don-ctx-errors", &ROWS, None);
    let many = ["grp"; 9].join(", ");
    let many_join = ["a.grp"; 9].join(", ");
    let cases: Vec<(String, &str)> = vec![
        // 先頭一致（42P10）。
        ("WITH c AS (SELECT DISTINCT ON (grp) grp, id, owner FROM dv ORDER BY id) SELECT * FROM c".into(), "42P10"),
        ("SELECT * FROM (SELECT DISTINCT ON (grp) grp, id, owner FROM dv ORDER BY id) t".into(), "42P10"),
        ("(SELECT DISTINCT ON (grp) grp, id, owner FROM dv ORDER BY id LIMIT 1) UNION ALL SELECT grp, id, owner FROM dv".into(), "42P10"),
        (format!("SELECT DISTINCT ON (a.grp) a.grp, a.id, a.owner {J_BASE} ORDER BY a.id"), "42P10"),
        (format!("SELECT DISTINCT ON (a.grp) a.grp, a.id, a.owner {J_BASE} ORDER BY a.id, a.grp"), "42P10"),
        (format!("SELECT DISTINCT ON (9) a.grp, a.id, a.owner {J_BASE}"), "42P10"),
        // 個数超過（54000）。
        (format!("WITH c AS (SELECT DISTINCT ON ({many}) grp, id, owner FROM dv) SELECT * FROM c"), "54000"),
        (format!("SELECT * FROM (SELECT DISTINCT ON ({many}) grp, id, owner FROM dv) t"), "54000"),
        (format!("SELECT DISTINCT ON ({many}) grp, id, owner FROM dv UNION ALL SELECT grp, id, owner FROM dv"), "54000"),
        (format!("SELECT DISTINCT ON ({many_join}) a.grp, a.id, a.owner {J_BASE}"), "54000"),
        // 併用不可（0A000）。
        ("WITH c AS (SELECT DISTINCT ON (grp) grp, id FROM dv ORDER BY grp FETCH FIRST 1 ROWS WITH TIES) SELECT * FROM c".into(), "0A000"),
        // 未知列（42703）。
        (format!("SELECT DISTINCT ON (a.nope) a.grp, a.id, a.owner {J_BASE}"), "42703"),
        ("SELECT DISTINCT ON (nope) 1".into(), "42703"),
        // WITH 主クエリ・その JOIN の先頭一致・併用不可。
        ("WITH c AS (SELECT grp, id FROM dv) SELECT DISTINCT ON (grp) grp, id FROM c ORDER BY id".into(), "42P10"),
        ("WITH c AS (SELECT id FROM dv) SELECT DISTINCT ON (a.grp) a.grp, a.id FROM dv a JOIN c ON a.id = c.id ORDER BY a.id".into(), "42P10"),
        // 式キー（JOIN）。
        (format!("SELECT DISTINCT ON (a.id + 1) a.grp, a.id, a.owner {J_BASE} ORDER BY a.id"), "42P10"),
        (format!("SELECT DISTINCT ON (a.id + 1) a.grp, a.id, a.owner {J_BASE} ORDER BY a.id + 2"), "42P10"),
        (format!("SELECT DISTINCT ON (a.nope + 1) a.grp, a.id, a.owner {J_BASE}"), "42703"),
        (format!("SELECT DISTINCT ON (z.id + 1) a.grp, a.id, a.owner {J_BASE}"), "42P01"),
        (format!("SELECT DISTINCT ON (id + 1) a.grp, a.id, a.owner {J_BASE}"), "42702"),
        (format!("SELECT DISTINCT ON (g || 'x') a.grp AS g, a.id, a.owner {J_BASE}"), "42703"),
        (format!("SELECT DISTINCT ON (a.id + 1, a.id + 2, a.id + 3, a.id + 4, a.id + 5, a.id + 6, a.id + 7, a.id + 8, a.id + 9) a.grp, a.id, a.owner {J_BASE}"), "54000"),
        (format!("SELECT DISTINCT ON ('x') a.grp, a.id, a.owner {J_BASE}"), "42601"),
        (format!("SELECT DISTINCT ON (count(*)) a.grp, a.id, a.owner {J_BASE}"), "0A000"),
        (format!("SELECT DISTINCT ON (a.id + count(*)) a.grp, a.id, a.owner {J_BASE}"), "0A000"),
        (format!("SELECT DISTINCT ON (nextval('s')) a.grp, a.id, a.owner {J_BASE}"), "0A000"),
        (format!("SELECT DISTINCT ON (no_such_fn(a.id)) a.grp, a.id, a.owner {J_BASE}"), "0A000"),
        (format!("SELECT DISTINCT ON ((SELECT id FROM dv LIMIT 1)) a.grp, a.id, a.owner {J_BASE}"), "0A000"),
        (format!("SELECT DISTINCT ON (a.embedding) a.grp, a.id, a.owner {J_BASE}"), "22000"),
        // 集計形の式キーは `GROUP BY` キー以外の列で `42803`。`DISTINCT ON` の無い式・距離の
        // `ORDER BY` は従来の応答。
        (format!("SELECT DISTINCT ON (a.id + 1) a.grp, count(*) {J_BASE} GROUP BY a.grp"), "42803"),
        // 後ろのキーの未知列は、前のキーの `42803` より先に返す。
        (format!("SELECT DISTINCT ON (upper(a.owner), upper(a.nope)) a.grp {J_BASE} GROUP BY a.grp"), "42703"),
        (format!("SELECT DISTINCT ON (upper(a.nope)) a.grp {J_BASE} GROUP BY a.grp ORDER BY upper(a.owner)"), "42703"),
        (format!("SELECT DISTINCT ON (upper(a.owner), count(a.nope)) a.grp {J_BASE} GROUP BY a.grp"), "42703"),
        (format!("SELECT DISTINCT ON (a.owner, a.nope) a.grp {J_BASE} GROUP BY a.grp"), "42703"),
        (format!("SELECT DISTINCT ON (upper(a.owner), z.id) a.grp {J_BASE} GROUP BY a.grp"), "42P01"),
        (format!("SELECT DISTINCT ON (upper(a.owner), id) a.grp {J_BASE} GROUP BY a.grp"), "42702"),
        // 範囲外の序数は名前解決と同じ段で、キーの並び順に返す。
        (format!("SELECT DISTINCT ON (a.id, 9) a.grp {J_BASE} GROUP BY a.grp"), "42P10"),
        (format!("SELECT DISTINCT ON (9, a.nope) a.grp {J_BASE} GROUP BY a.grp"), "42P10"),
        (format!("SELECT a.grp, a.id, a.owner {J_BASE} ORDER BY a.id + 1"), "42601"),
        (format!("SELECT DISTINCT ON (a.grp) a.grp, a.id, a.owner {J_BASE} ORDER BY a.grp, a.embedding <-> '[0,0]'"), "42601"),
        // `INTERVAL` 等の並べ替えられない結果型。
        (format!("SELECT DISTINCT ON (a.id * INTERVAL '1 day') a.grp, a.id, a.owner {J_BASE}"), "0A000"),
        // 可視行がエラーになる式。
        (format!("SELECT DISTINCT ON (1 / (a.id - a.id)) a.grp, a.id, a.owner {J_BASE}"), "22012"),
        (format!("SELECT DISTINCT ON (a.id / 0) a.grp, a.id, a.owner {J_BASE} WHERE a.grp = 'q'"), "22012"),
    ];
    for (sql, expected) in &cases {
        let mut seen: Option<(String, String)> = None;
        each_viewer(|tenant, ap, ctx| {
            let got = err_of(&core, ctx, sql);
            assert_eq!(&got.0, expected, "{tenant} {ap} {sql} -> {}", got.1);
            for t in TENANTS {
                assert!(!got.1.contains(t), "{sql}: message leaks a tenant");
            }
            assert!(
                !got.1.contains('\0') && !got.1.contains("joinkey"),
                "{sql}: message leaks a synthetic name"
            );
            match &seen {
                None => seen = Some(got),
                Some(prev) => assert_eq!(prev, &got, "{tenant} {ap} {sql}: error differs"),
            }
        });
    }
}

/// 他テナントの private 行は代表にもグループ数にも現れない（private 行を除いた対照 DB と一致）。
#[test]
fn distinct_on_contexts_ignore_invisible_rows_of_other_tenants() {
    let (core, _g1) = build("sql25-don-ctx-inv1", &ROWS, None);
    let queries = [
        format!("WITH c AS ({C_NONE}) SELECT * FROM c"),
        format!("SELECT * FROM ({C_ASC}) t"),
        format!("{C_NONE} UNION ALL SELECT grp, id, owner FROM dv WHERE id = 5"),
        format!("SELECT DISTINCT ON (a.grp) a.grp, a.id, a.owner {J_BASE}"),
        format!("SELECT DISTINCT ON (a.grp) a.grp, a.id, a.owner {J_LEFT}"),
    ];
    for tenant in TENANTS {
        let kept: Vec<Truth> = ROWS
            .iter()
            .copied()
            .filter(|(t, _, vis, _)| *vis == Visibility::Public || *t == tenant)
            .collect();
        let (control, _g2) = build("sql25-don-ctx-inv2", &kept, None);
        for allow_private in [false, true] {
            let ctx = ctx_for(tenant, allow_private);
            for sql in &queries {
                let got = run(&core, &ctx, sql);
                assert_eq!(
                    got,
                    run(&control, &ctx, sql),
                    "{tenant} {allow_private} {sql}"
                );
                // 他テナントの private だけのグループ "p" は tenant-b 以外から見えない。
                if tenant != "tenant-b" {
                    assert!(got.iter().all(|r| r.0.as_deref() != Some("p")), "{sql}");
                }
            }
        }
    }
}

/// LIMIT 省略時の上限（54000）は重複排除後のグループ数に掛かる。不可視グループは成否に影響しない。
#[test]
fn implicit_limit_applies_to_group_count_and_ignores_invisible_groups() {
    const CAP: usize = 4;
    let (core, _g) = build("sql25-don-ctx-cap", &ROWS, Some(CAP));
    let queries: [(&str, String, bool); 3] = [
        ("cte", format!("WITH c AS ({C_ASC}) SELECT * FROM c"), false),
        ("derived", format!("SELECT * FROM ({C_ASC}) t"), false),
        (
            "join",
            format!("SELECT DISTINCT ON (a.grp) a.grp, a.id, a.owner {J_BASE} ORDER BY a.grp, a.id, a.owner"),
            true,
        ),
    ];
    each_viewer(|tenant, ap, ctx| {
        let groups = oracle(&visible(&ROWS, tenant, ap)).len();
        let groups_inner = oracle(&inner_joined(&ROWS, tenant, ap)).len();
        for (kind, sql, is_join) in &queries {
            let n = if *is_join { groups_inner } else { groups };
            match core.execute_sql(ctx, sql) {
                Ok(r) => assert!(
                    n <= CAP && r.rows.len() == n,
                    "{tenant} {ap} {kind}: {} rows, {n} groups",
                    r.rows.len()
                ),
                Err(e) => assert!(
                    n > CAP && e.wire_code() == "54000",
                    "{tenant} {ap} {kind}: {} {e} ({n} groups)",
                    e.wire_code()
                ),
            }
        }
    });
    // 入力行（13）は上限より多いが、グループ数が上限以下なら成功する。
    let ctx = ctx_for("tenant-a", false);
    assert_eq!(run(&core, &ctx, &queries[0].1).len(), 4);
}

/// 括弧なしの DISTINCT ON 枝の直後の `OFFSET` は集合演算全体に掛かり、枝は吸い込まない。
/// 枝の途中の `OFFSET` は `42601`。
#[test]
fn set_operation_distinct_on_branch_does_not_swallow_offset() {
    let (core, _g) = build("sql25-don-ctx-set-offset", &ROWS, None);
    let ctx = ctx_for("tenant-a", true);
    let other = "SELECT grp, id, owner FROM dv WHERE id = 5";
    let total = run(&core, &ctx, &format!("{other} UNION ALL {C_NONE}")).len();
    assert!(total >= 2);
    let got = run(&core, &ctx, &format!("{other} UNION ALL {C_NONE} OFFSET 1")).len();
    assert_eq!(got, total - 1);
    let got = run(
        &core,
        &ctx,
        &format!("{other} UNION ALL {C_NONE} OFFSET 1000"),
    )
    .len();
    assert_eq!(got, 0);
    for sql in [
        format!("{C_NONE} OFFSET 1 UNION ALL {other}"),
        format!("{C_NONE} OFFSET 1 ROWS UNION ALL {other}"),
    ] {
        assert_eq!(err_of(&core, &ctx, &sql).0, "42601", "{sql}");
    }
}

/// 別名が offset／fetch の DISTINCT ON 枝は、末尾 OFFSET 句と誤認されず集合演算で受理される。
#[test]
fn set_branch_alias_named_offset_or_fetch_is_accepted() {
    let (core, _g) = build("sql25-don-ctx-alias-offset", &ROWS, None);
    let ctx = ctx_for("tenant-a", true);
    let other = "SELECT grp, id, owner FROM dv WHERE id = 5";
    for alias in ["offset", "fetch"] {
        let sql =
            format!("SELECT DISTINCT ON (grp) grp AS {alias}, id, owner FROM dv UNION ALL {other}");
        assert!(!run(&core, &ctx, &sql).is_empty(), "{sql}");
    }
}

/// 列名としての `offset`／`fetch`（演算子・`NOT`・`OR` の直後・修飾列・引用付き）は枝の終端と
/// 誤認されず、末尾の句としての `OFFSET`／`FETCH` は修飾列・引用付き識別子の直後でも集合演算全体に
/// 掛かる（PostgreSQL 17 と同じ結果）。
#[test]
fn set_branch_offset_fetch_columns_vs_trailing_clauses() {
    let (core, _g) = build("sql25-don-ctx-kw-columns", &ROWS, None);
    let ctx = ctx_for("tenant-a", true);
    let a = |g: Option<&str>, id: u64| (g.map(str::to_string), id, "tenant-a".to_string());
    let mut distinct_part = vec![
        a(Some("k"), 5),
        a(Some("m"), 7),
        a(Some("q"), 9),
        a(None, 11),
    ];
    let other = "SELECT grp, id, owner FROM dv WHERE id = 5";
    let mut expected = distinct_part.clone();
    expected.push((Some("k".to_string()), 5, "tenant-a".to_string()));
    expected.push((Some("k".to_string()), 5, "tenant-b".to_string()));
    expected.sort();
    distinct_part.sort();
    let head = "SELECT DISTINCT ON (grp) grp, id";
    // 列名として使う形（列は引用付きで PostgreSQL でも有効）。末尾の句は無いので全行が返る。
    for left in [
        format!("{head}, \"offset\" FROM kw WHERE NOT \"offset\" <> 'tenant-a'"),
        format!("{head}, \"offset\" FROM kw WHERE id = 99 OR \"offset\" = 'tenant-a'"),
        format!("{head}, \"offset\" FROM kw WHERE NOT \"fetch\" = 'x' AND \"offset\" = 'tenant-a'"),
        format!("{head}, \"offset\" FROM kw WHERE \"offset\" = 'tenant-a'"),
        format!("{head}, \"fetch\" FROM kw WHERE \"offset\" = 'tenant-a' AND \"fetch\" <> 'x'"),
    ] {
        for sql in [
            format!("{left} UNION ALL {other}"),
            format!("{other} UNION ALL {left}"),
        ] {
            if sql.contains("\"fetch\" FROM") {
                // 第 3 列が `fetch`（`t<id>`）の枝は owner と値が異なるため件数だけ固定する。
                assert_eq!(run(&core, &ctx, &sql).len(), expected.len(), "{sql}");
            } else {
                assert_eq!(sorted(run(&core, &ctx, &sql)), expected, "{sql}");
            }
        }
    }
    // 修飾列・引用付き識別子の直後の末尾 OFFSET／FETCH は集合演算全体に掛かる。
    for (left, tail, drop) in [
        (
            format!("{head}, \"offset\" FROM kw WHERE id > 0 AND \"offset\" = 'tenant-a'"),
            "OFFSET 1",
            1,
        ),
        (
            format!("{head}, \"offset\" FROM kw WHERE \"offset\" = 'tenant-a'"),
            "OFFSET 2",
            2,
        ),
        (
            format!("{head}, \"offset\" FROM kw WHERE \"offset\" = 'tenant-a'"),
            "OFFSET 1 ROWS",
            1,
        ),
    ] {
        let sql = format!("{other} UNION ALL {left} {tail}");
        let got = run(&core, &ctx, &sql);
        assert_eq!(got.len(), expected.len() - drop, "{sql}");
        assert!(got.iter().all(|r| expected.contains(r)), "{sql}");
    }
    let sql = format!(
        "{other} UNION ALL {head}, \"offset\" FROM kw WHERE \"offset\" = 'tenant-a' FETCH FIRST 2 ROWS ONLY"
    );
    assert_eq!(run(&core, &ctx, &sql).len(), 2, "{sql}");
}

/// 式の位置の引用付き列名（`"not"`・`"or"`）の直後の末尾 `OFFSET`／`FETCH` も集合演算全体に掛かる。
#[test]
fn set_branch_quoted_operator_word_column_keeps_trailing_clause_on_whole() {
    let (core, _g) = build("sql25-don-ctx-kw-cols-quoted", &ROWS, None);
    let ctx = ctx_for("tenant-a", true);
    let other = "SELECT grp, id, owner FROM dv WHERE id = 5";
    let head = "SELECT DISTINCT ON (grp) grp, id, \"not\" FROM kw";
    let groups = oracle(&visible(&ROWS, "tenant-a", true)).len();
    let total = groups + 2;
    for pred in [
        "WHERE \"offset\" = \"not\"",
        "WHERE \"or\" = \"or\"",
        "WHERE \"fetch\" = \"or\"",
    ] {
        let base = format!("{other} UNION ALL {head} {pred}");
        assert_eq!(run(&core, &ctx, &base).len(), total, "{base}");
        let sql = format!("{base} OFFSET 1");
        assert_eq!(run(&core, &ctx, &sql).len(), total - 1, "{sql}");
        let sql = format!("{base} FETCH FIRST 1 ROWS ONLY");
        assert_eq!(run(&core, &ctx, &sql).len(), 1, "{sql}");
    }
}

/// 項を待つ語と同じ綴りの引用付き表名の直後（別名は集合演算の枝では 42601 のため単体テストで固定）の `OFFSET`／`FETCH` も集合演算全体に掛かる。
#[test]
fn set_branch_keyword_named_table_or_alias_keeps_trailing_clause_on_whole() {
    let (core, _g) = build("sql25-don-ctx-kw-tables", &ROWS, None);
    let ctx = ctx_for("tenant-a", true);
    let other = "SELECT grp, id, owner FROM dv WHERE id = 5";
    let head = "SELECT DISTINCT ON (grp) grp, id, owner";
    for from in ["FROM \"on\"", "FROM \"not\""] {
        let base = run(&core, &ctx, &format!("{other} UNION ALL {head} {from}")).len();
        assert!(base >= 2, "{from}");
        let got = run(
            &core,
            &ctx,
            &format!("{other} UNION ALL {head} {from} OFFSET 1"),
        )
        .len();
        assert_eq!(got, base - 1, "{from}");
        let got = run(
            &core,
            &ctx,
            &format!("{other} UNION ALL {head} {from} FETCH FIRST 1 ROWS ONLY"),
        )
        .len();
        assert_eq!(got, 1, "{from}");
    }
}

/// 各入口で、最上位と同じ優先順位（名前解決 42P01 → 列の解決 42703 → 先頭一致 42P10）になる。
#[test]
fn error_precedence_is_name_then_column_then_prefix_in_every_entry() {
    let (core, _g) = build("sql25-don-ctx-precedence", &ROWS, None);
    let ctx = ctx_for("tenant-a", true);
    // (入口の雛形, 表, 列キー)。`{t}` は FROM の表、`{k}` は ORDER BY のキー。
    let shapes: [(&str, &str, &str, &str); 5] = [
        (
            "top-level",
            "SELECT DISTINCT ON (grp) grp FROM {t} ORDER BY {k}",
            "{k}",
            "",
        ),
        (
            "cte",
            "WITH c AS (SELECT DISTINCT ON (grp) grp FROM {t} ORDER BY {k}) SELECT * FROM c",
            "{k}",
            "",
        ),
        (
            "derived",
            "SELECT * FROM (SELECT DISTINCT ON (grp) grp FROM {t} ORDER BY {k}) x",
            "{k}",
            "",
        ),
        (
            "set-branch",
            "SELECT grp FROM dw UNION ALL (SELECT DISTINCT ON (grp) grp FROM {t} ORDER BY {k} LIMIT 5)",
            "{k}",
            "",
        ),
        (
            "join",
            "SELECT DISTINCT ON (a.grp) a.grp FROM {t} a JOIN dw b ON a.id = b.id ORDER BY {k}",
            "a.{k}",
            "",
        ),
    ];
    for (entry, tmpl, key, _) in shapes {
        let sql = |t: &str, k: &str| {
            tmpl.replace("{t}", t)
                .replace("{k}", &key.replace("{k}", k))
        };
        // 存在しない表: 先頭一致も不一致だが、42P01 が先。
        let (c, m) = err_of(&core, &ctx, &sql("missing", "id"));
        assert_eq!(c, "42P01", "{entry}: missing table: {m}");
        // 実在する表の未知の列: 先頭一致も不一致だが、42703 が先。
        let (c, _) = err_of(&core, &ctx, &sql("dv", "nosuch"));
        assert_eq!(c, "42703", "{entry}: unknown column");
        // 名前も列も正しく、先頭一致だけ不一致。
        let (c, _) = err_of(&core, &ctx, &sql("dv", "id"));
        assert_eq!(c, "42P10", "{entry}: prefix mismatch");
    }
}

/// ON キーの未知の列も、先頭一致の不一致より先に 42703 になる（最上位・CTE 本文・派生表）。
#[test]
fn unknown_on_key_column_precedes_prefix_mismatch() {
    let (core, _g) = build("sql25-don-ctx-on-key", &ROWS, None);
    let ctx = ctx_for("tenant-a", true);
    for sql in [
        "SELECT DISTINCT ON (nosuch) grp FROM dv ORDER BY id",
        "WITH c AS (SELECT DISTINCT ON (nosuch) grp FROM dv ORDER BY id) SELECT * FROM c",
        "SELECT * FROM (SELECT DISTINCT ON (nosuch) grp FROM dv ORDER BY id) x",
    ] {
        assert_eq!(err_of(&core, &ctx, sql).0, "42703", "{sql}");
    }
}

/// `DECLARE CURSOR` の `WITH ... JOIN` 主クエリは DISTINCT ON の CTE 本文を `0A000` で拒否する。
// intentional: docs/design/select-distinct-on.md
#[test]
fn cursor_with_join_rejects_distinct_on_cte_body() {
    use engine::sql::mode::SessionState;
    let (core, _g) = build("sql25-don-ctx-cursor-join", &ROWS, None);
    let ctx = ctx_for("tenant-a", true);
    let sql = format!(
        "DECLARE cc_j CURSOR FOR WITH c AS ({C_ASC}) SELECT c.id FROM c JOIN dw ON c.id = dw.id"
    );
    let mut session = SessionState::default();
    let err = core
        .execute_sql_in_session(&ctx, &mut session, &sql)
        .expect_err("must be rejected");
    assert_eq!(err.wire_code(), "0A000", "{sql}");
}

/// 受理した 5 つの入口以外（ビュー本文・CTAS・INSERT ... SELECT・サブクエリ内側・EXPLAIN・カーソル）は
/// 重複排除を黙って落とさず、従来どおり拒否する。
#[test]
fn other_entries_stay_rejected() {
    use engine::sql::mode::SessionState;
    let (core, _g) = build("sql25-don-ctx-entries", &ROWS, None);
    let ctx = ctx_for("tenant-a", true);
    let forms = [
        format!("WITH c AS ({C_ASC}) SELECT * FROM c"),
        format!("{C_NONE} UNION ALL SELECT grp, id, owner FROM dv"),
        format!("SELECT DISTINCT ON (a.grp) a.grp, a.id, a.owner {J_BASE} ORDER BY a.grp"),
        "SELECT DISTINCT ON (1) 1, 'a'".to_string(),
        "SELECT DISTINCT ON (1 + 1) 1 ORDER BY 1 + 1".to_string(),
        "WITH c AS (SELECT grp, id FROM dv) SELECT DISTINCT ON (grp) grp, id FROM c".to_string(),
        "WITH c AS (SELECT id FROM dv) SELECT DISTINCT ON (a.grp) a.grp, a.id FROM dv a JOIN c ON a.id = c.id"
            .to_string(),
        format!("SELECT DISTINCT ON (a.id + 1) a.grp, a.id, a.owner {J_BASE} ORDER BY a.id + 1"),
    ];
    for f in &forms {
        for tmpl in [
            "CREATE VIEW vw_x AS {f}",
            "CREATE TABLE tt_x AS {f}",
            "DECLARE cc_x CURSOR FOR {f}",
            "EXPLAIN {f}",
            "INSERT INTO ii {f}",
            "SELECT id FROM dv WHERE id IN ({f})",
            "COPY ({f}) TO STDOUT",
        ] {
            let sql = tmpl.replace("{f}", f);
            let mut session = SessionState::default();
            let got = core.execute_sql_in_session(&ctx, &mut session, &sql);
            assert!(got.is_err(), "{sql} must stay rejected");
        }
    }
    // 派生表を含む形の EXPLAIN も同様。
    let mut session = SessionState::default();
    let sql = format!("EXPLAIN SELECT * FROM ({C_ASC}) t");
    assert!(core
        .execute_sql_in_session(&ctx, &mut session, &sql)
        .is_err());
}

/// `SqlSurfaceError` を直接参照して型を固定する（公開エラー型の wire_code が 5 桁であること）。
#[test]
fn wire_codes_are_five_characters() {
    let (core, _g) = build("sql25-don-ctx-code", &ROWS, None);
    let ctx = ctx_for("tenant-a", false);
    let e: SqlSurfaceError = core
        .execute_sql(&ctx, "SELECT DISTINCT ON (lang) 1")
        .expect_err("unknown column");
    assert_eq!(e.wire_code().len(), 5);
}

/// CTE→CTE の導出層（JOIN の入力）とデータ変更 CTE の主クエリも、層で重複排除する。
#[test]
fn cte_chain_and_data_modifying_main_distinct_on() {
    use engine::sql::mode::SessionState;
    let (core, _g) = build("sql25-don-ctx-chain", &ROWS, None);
    each_viewer(|tenant, ap, ctx| {
        let asc = oracle(&visible(&ROWS, tenant, ap));
        let ids = visible_ids(&ROWS, tenant, ap);
        let sql = "WITH p AS (SELECT grp, id, owner FROM dv), \
                   c AS (SELECT DISTINCT ON (grp) grp, id, owner FROM p ORDER BY grp, id, owner) \
                   SELECT c.grp, c.id, c.owner FROM c JOIN dw ON c.id = dw.id";
        let want: Vec<Rep> = asc
            .iter()
            .flat_map(|x| ids.iter().filter(|i| **i == x.1).map(move |_| x.clone()))
            .collect();
        assert_eq!(
            sorted(run(&core, ctx, sql)),
            sorted(want),
            "{tenant} {ap} {sql}"
        );
    });
    let ctx = ctx_for("tenant-a", true);
    let sql = "WITH d AS (DELETE FROM dv WHERE id > 0 RETURNING grp, id) \
               SELECT DISTINCT ON (grp) grp, id FROM d ORDER BY grp, id DESC \
               USING OPERATION_ID 'op-don-dm'";
    let mut session = SessionState::default();
    let got = core
        .execute_sql_in_session(&ctx, &mut session, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    let engine::sql::SqlOutcome::Query(result) = got else {
        panic!("query result expected");
    };
    let groups: Vec<Cell> = result.rows.iter().map(|r| r.cells[0].clone()).collect();
    let text = |s: &str| Cell::Text(s.to_string());
    // 削除できるのは自テナントの行だけ（grp は k・m・q・NULL）。
    assert_eq!(groups, vec![text("k"), text("m"), text("q"), Cell::Null]);
}

/// `INTERVAL` の ON キーは、層を通る文脈でも `0A000`。
// intentional: docs/design/select-distinct-on.md
#[test]
fn interval_on_key_is_rejected_through_every_layer() {
    let path = unique_db_path("sql25-don-ctx-interval");
    let _g = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&schema("dv", "owner"))
        .expect("create dv");
    storage
        .create_table(&TableSchema::new(
            "iv",
            vec![ColumnDef::new("d", ColumnType::Interval, true)],
        ))
        .expect("create iv");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let ctx = ctx_for("tenant-a", true);
    for sql in [
        "WITH c AS (SELECT d FROM iv ORDER BY d LIMIT 5) SELECT DISTINCT ON (d) d FROM c",
        "WITH p AS (SELECT d, id FROM iv), c AS (SELECT DISTINCT ON (d) d, id FROM p) \
         SELECT c.d FROM c JOIN dv ON c.id = dv.id",
        "SELECT x.d FROM dv, LATERAL (SELECT DISTINCT ON (d) d FROM iv WHERE iv.id <= dv.id) x",
    ] {
        assert_eq!(err_of(&core, &ctx, sql).0, "0A000", "{sql}");
    }
}

/// LATERAL の内側の `DISTINCT ON` は、ビュー本文・EXPLAIN・ON 内の外側参照を拒否する。
/// ON キーは投影に無くてよい。
// intentional: docs/design/select-distinct-on.md
#[test]
fn lateral_distinct_on_rejected_entries_and_unprojected_key() {
    use engine::sql::mode::SessionState;
    let (core, _g) = build("sql25-don-ctx-lateral-entries", &ROWS, None);
    let ctx = ctx_for("tenant-a", true);
    let lateral = "SELECT dw.id, d.grp FROM dw, LATERAL (SELECT DISTINCT ON (grp) grp, id FROM dv \
                   WHERE dv.id <= dw.id ORDER BY grp, id) d";
    for sql in [
        format!("CREATE VIEW vl AS {lateral} LIMIT 10"),
        format!("EXPLAIN {lateral}"),
        "SELECT x.grp FROM dw, LATERAL (SELECT DISTINCT ON (dw.tag) grp FROM dv WHERE dv.id <= dw.id) x"
            .to_string(),
    ] {
        let mut session = SessionState::default();
        session.allow_ddl();
        let err = core
            .execute_sql_in_session(&ctx, &mut session, &sql)
            .expect_err("must be rejected");
        assert_eq!(err.wire_code(), "0A000", "{sql}");
    }
    let sql = "SELECT dw.id, x.grp FROM dw, LATERAL (SELECT DISTINCT ON (owner) grp FROM dv \
               WHERE dv.id <= dw.id) x";
    let mut got: Vec<(u64, Option<String>)> = core
        .execute_sql(&ctx, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .rows
        .into_iter()
        .map(|r| match (&r.cells[0], &r.cells[1]) {
            (Cell::Integer(id), Cell::Text(g)) => (*id, Some(g.clone())),
            (Cell::Integer(id), Cell::Null) => (*id, None),
            other => panic!("{sql}: {other:?}"),
        })
        .collect();
    // 独立オラクル: 外側の行ごとに、owner 昇順で各 owner の最小 (id, tenant) の grp を残す。
    let dv = visible(&ROWS, "tenant-a", true);
    let mut want: Vec<(u64, Option<String>)> = Vec::new();
    for outer in &dv {
        let mut reps: std::collections::BTreeMap<&str, (u64, Option<&str>)> = Default::default();
        for (t, id, _, g) in dv.iter().filter(|r| r.1 <= outer.1) {
            let rep = reps.entry(t).or_insert((*id, *g));
            if *id < rep.0 {
                *rep = (*id, *g);
            }
        }
        want.extend(reps.values().map(|(_, g)| (outer.1, g.map(str::to_string))));
    }
    got.sort();
    want.sort();
    assert_eq!(got, want, "{sql}");
}

/// `WITH RECURSIVE` の主クエリの `DISTINCT ON`: GROUP BY 併用と、全定義が非再帰の JOIN は
/// 通常の `WITH` と同じ結果になる。自己参照を持つ JOIN 主クエリと他の入口は拒否する。
// 自己参照 CTE を読む主クエリの JOIN は PG17 が受理する未対応。他の入口の拒否は設計上の対象外。
// tracked: #4586
// intentional: docs/design/select-distinct-on.md
#[test]
fn with_recursive_main_distinct_on_group_by_and_join() {
    use engine::sql::mode::SessionState;
    let (core, _g) = build("sql25-don-ctx-recursive-main", &ROWS, None);
    let recursive = "WITH RECURSIVE r AS (SELECT grp, owner, id FROM dv UNION ALL \
                     SELECT grp, owner, id FROM r WHERE id < 0)";
    let plain = "WITH RECURSIVE r AS (SELECT grp, owner FROM dv)";
    let group = "SELECT DISTINCT ON (grp) grp, owner, count(*) AS n FROM r \
                 GROUP BY grp, owner ORDER BY grp, owner";
    let join = "WITH RECURSIVE c AS (SELECT grp, id, owner FROM dv) \
                SELECT DISTINCT ON (c.grp) c.grp, c.id, c.owner FROM c JOIN dw ON c.id = dw.id \
                ORDER BY c.grp, c.id, c.owner";
    each_viewer(|tenant, ap, ctx| {
        // grp ごとに owner 昇順の先頭グループ。
        let mut groups: std::collections::BTreeMap<(bool, Option<&str>, &str), u64> =
            Default::default();
        for (t, _, _, g) in visible(&ROWS, tenant, ap) {
            *groups.entry((g.is_none(), g, t)).or_default() += 1;
        }
        let mut firsts: Vec<_> = groups.into_iter().collect();
        firsts.dedup_by(|later, kept| later.0 .1 == kept.0 .1);
        let want: Vec<Vec<Cell>> = firsts
            .iter()
            .map(|((_, g, t), n)| {
                vec![
                    g.map(|g| Cell::Text(g.to_string())).unwrap_or(Cell::Null),
                    Cell::Text((*t).to_string()),
                    Cell::Integer(*n),
                ]
            })
            .collect();
        for head in [recursive, plain] {
            let sql = format!("{head} {group}");
            let got: Vec<Vec<Cell>> = core
                .execute_sql(ctx, &sql)
                .unwrap_or_else(|e| panic!("{sql}: {e}"))
                .rows
                .into_iter()
                .map(|r| r.cells)
                .collect();
            assert_eq!(got, want, "{tenant} {ap} {sql}");
        }
        // 相手は同じ id の可視行の数だけ重複するが、重複排除で各 grp の先頭 1 行になる。
        assert_eq!(
            run(&core, ctx, join),
            oracle(&inner_joined(&ROWS, tenant, ap)),
            "{tenant} {ap} {join}"
        );
    });
    let ctx = ctx_for("tenant-a", true);
    let self_join =
        format!("{recursive} SELECT DISTINCT ON (r.grp) r.grp FROM r JOIN dw ON r.id = dw.id");
    assert_eq!(err_of(&core, &ctx, &self_join).0, "0A000", "{self_join}");
    for sql in [
        format!("{recursive} {group}"),
        format!("{plain} {group}"),
        join.to_string(),
    ] {
        for wrapped in [
            format!("CREATE VIEW vr AS {sql}"),
            format!("DECLARE cr CURSOR FOR {sql}"),
            format!("CREATE TABLE tr AS {sql}"),
            format!("EXPLAIN {sql}"),
        ] {
            let mut session = SessionState::default();
            session.allow_ddl();
            core.execute_sql_in_session(&ctx, &mut session, &wrapped)
                .expect_err(&wrapped);
        }
    }
}

/// データ変更 CTE を持つ文の `DISTINCT ON` が拒否されるとき、行と台帳は変わらない。
// `42P10`・`42703` は PG17 と同じ。`INTERVAL` キーの `0A000` は設計記録の扱い。
// intentional: docs/design/select-distinct-on.md
#[test]
fn rejected_data_modifying_main_distinct_on_leaves_no_side_effects() {
    use engine::sql::mode::SessionState;
    let path = unique_db_path("sql25-don-ctx-dm-reject");
    let _g = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            "t",
            vec![
                ColumnDef::new("grp", ColumnType::Text, true),
                ColumnDef::new("d", ColumnType::Interval, true),
            ],
        ))
        .expect("create t");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let ctx = ctx_for("tenant-a", true);
    let exec = |sql: &str| {
        let mut session = SessionState::default();
        core.execute_sql_in_session(&ctx, &mut session, sql)
    };
    exec("INSERT INTO t (id, grp, d) VALUES (1, 'k', '1 day') USING OPERATION_ID 'op-seed'")
        .unwrap_or_else(|e| panic!("seed: {e}"));
    let dm = "WITH x AS (DELETE FROM t WHERE id > 0 RETURNING grp, d, id)";
    for (main, code) in [
        (
            "SELECT DISTINCT ON (grp) grp, id FROM x ORDER BY id",
            "42P10",
        ),
        (
            "SELECT DISTINCT ON (grp) grp, count(*) AS n FROM x GROUP BY grp ORDER BY n",
            "42P10",
        ),
        (
            "SELECT DISTINCT ON (nope) grp, count(*) FROM x GROUP BY grp",
            "42703",
        ),
        ("SELECT DISTINCT ON (d) d FROM x", "0A000"),
    ] {
        let sql = format!("{dm} {main} USING OPERATION_ID 'op-reject'");
        let err = exec(&sql).expect_err(&sql);
        assert_eq!(err.wire_code(), code, "{sql}: {err}");
        let rows = core
            .execute_sql(&ctx, "SELECT id FROM t")
            .expect("select")
            .rows;
        assert_eq!(rows.len(), 1, "{sql}");
    }
    // 拒否された文の operation_id は台帳に残らず、そのまま使える。
    exec("INSERT INTO t (id, grp) VALUES (2, 'm') USING OPERATION_ID 'op-reject'")
        .unwrap_or_else(|e| panic!("reuse: {e}"));
}

/// `GROUP BY` との併用: 可視行だけでグループ化し、ON キーごとに整列順の先頭グループを残す。
#[test]
fn group_by_distinct_on_matches_oracle() {
    let (core, _g) = build("sql25-don-ctx-group", &ROWS, None);
    each_viewer(|tenant, ap, ctx| {
        // (grp, owner) ごとの件数。grp ごとに件数最大（同点は owner 昇順）の 1 行を期待する。
        let mut groups: std::collections::BTreeMap<(bool, Option<&str>, &str), u64> =
            Default::default();
        for (t, _, _, g) in visible(&ROWS, tenant, ap) {
            *groups.entry((g.is_none(), g, t)).or_default() += 1;
        }
        let mut sorted_groups: Vec<_> = groups.into_iter().collect();
        sorted_groups.sort_by(|a, b| {
            (a.0 .0, a.0 .1, std::cmp::Reverse(a.1), a.0 .2).cmp(&(
                b.0 .0,
                b.0 .1,
                std::cmp::Reverse(b.1),
                b.0 .2,
            ))
        });
        sorted_groups.dedup_by(|later, kept| later.0 .1 == kept.0 .1);
        let want: Vec<Vec<Cell>> = sorted_groups
            .iter()
            .map(|((_, g, t), n)| {
                vec![
                    g.map(|g| Cell::Text(g.to_string())).unwrap_or(Cell::Null),
                    Cell::Text((*t).to_string()),
                    Cell::Integer(*n),
                ]
            })
            .collect();
        let rows = |sql: &str| -> Vec<Vec<Cell>> {
            core.execute_sql(ctx, sql)
                .unwrap_or_else(|e| panic!("{sql}: {e}"))
                .rows
                .into_iter()
                .map(|r| r.cells)
                .collect()
        };
        let select = "SELECT DISTINCT ON (grp) grp, owner, count(*) AS n FROM";
        let order = "GROUP BY grp, owner ORDER BY grp, n DESC, owner";
        for sql in [
            format!("{select} dv {order}"),
            format!("WITH c AS (SELECT grp, owner FROM dv) {select} c {order}"),
            format!("WITH c AS MATERIALIZED (SELECT grp, owner FROM dv) {select} c {order}"),
        ] {
            assert_eq!(rows(&sql), want, "{tenant} {ap} {sql}");
        }
        for o in 0..=want.len() {
            let sql = format!("{select} dv {order} LIMIT 2 OFFSET {o}");
            let page: Vec<_> = want.iter().skip(o).take(2).cloned().collect();
            assert_eq!(rows(&sql), page, "{tenant} {ap} {sql}");
        }
    });
}

/// 暗黙の結果行数上限は重複排除後のグループ数に掛かる。
#[test]
fn group_by_distinct_on_cap_counts_deduplicated_groups() {
    // grp は 4 種、(grp, owner) の組は 8 以上。
    let (core, _g) = build("sql25-don-ctx-group-cap", &ROWS, Some(5));
    let ctx = ctx_for("tenant-a", true);
    let sql = "SELECT DISTINCT ON (grp) grp, owner, count(*) FROM dv GROUP BY grp, owner";
    let result = core
        .execute_sql(&ctx, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    assert_eq!(result.rows.len(), 4);
    let plain = "SELECT grp, owner, count(*) FROM dv GROUP BY grp, owner";
    assert_eq!(err_of(&core, &ctx, plain).0, "54000", "{plain}");
}

/// `GROUP BY` 併用の拒否: 先頭不一致・併用不可・ビューの非公開列・他の入口。
// intentional: docs/design/select-distinct-on.md
#[test]
fn group_by_distinct_on_rejections() {
    use engine::sql::mode::SessionState;
    let (core, _g) = build("sql25-don-ctx-group-rej", &ROWS, None);
    let ctx = ctx_for("tenant-a", true);
    let exec = |sql: &str| {
        let mut session = SessionState::default();
        session.allow_ddl();
        core.execute_sql_in_session(&ctx, &mut session, sql)
    };
    exec("CREATE VIEW vg AS SELECT grp FROM dv").expect("create view");
    exec("CREATE TABLE it (grp text, n integer)").expect("create insert target");
    exec("INSERT INTO it (grp, n) SELECT grp, id FROM dv").expect("insert control");
    let good = "SELECT DISTINCT ON (grp) grp, count(*) FROM dv GROUP BY grp";
    for (sql, code) in [
        (format!("{good} ORDER BY count(*)"), Some("42P10")),
        (format!("{good} ORDER BY grp FETCH FIRST 1 ROWS WITH TIES"), Some("0A000")),
        (format!("EXPLAIN {good}"), Some("0A000")),
        ("EXPLAIN WITH c AS (SELECT grp FROM dv) SELECT DISTINCT ON (grp) grp, count(*) FROM c GROUP BY grp".to_string(), Some("0A000")),
        (format!("CREATE VIEW vx AS {good}"), None),
        (format!("DECLARE cg CURSOR FOR {good}"), None),
        (format!("INSERT INTO it (grp, owner, n) {good}"), None),
        ("SELECT DISTINCT ON (owner) grp, count(*) FROM vg GROUP BY grp".to_string(), None),
        ("SELECT DISTINCT ON (grp) count(*) FROM dv".to_string(), Some("0A000")),
    ] {
        let err = exec(&sql).expect_err("must be rejected");
        if let Some(code) = code {
            assert_eq!(err.wire_code(), code, "{sql}");
        }
    }
}

/// ビュー・列別名つきビュー越しの併用と、式キーを出力列と同じ値で比べること。
#[test]
fn group_by_distinct_on_through_views_and_expression_keys() {
    use engine::sql::mode::SessionState;
    let (core, _g) = build("sql25-don-ctx-group-view", &ROWS, None);
    let ctx = ctx_for("tenant-a", true);
    for sql in [
        "CREATE VIEW vg AS SELECT grp, owner FROM dv",
        "CREATE VIEW va (a, b) AS SELECT grp, owner FROM dv",
    ] {
        let mut session = SessionState::default();
        session.allow_ddl();
        core.execute_sql_in_session(&ctx, &mut session, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    for sql in [
        "SELECT DISTINCT ON (grp) grp, owner, count(*) FROM vg GROUP BY grp, owner",
        "SELECT DISTINCT ON (a) a, b, count(*) FROM va GROUP BY a, b",
    ] {
        let result = core
            .execute_sql(&ctx, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        assert_eq!(result.rows.len(), 4, "{sql}");
    }
    // 件数を 2 で割った商が同じグループは 1 行になる。
    let halves: std::collections::BTreeSet<u64> = core
        .execute_sql(&ctx, "SELECT grp, count(*) FROM dv GROUP BY grp")
        .expect("counts")
        .rows
        .iter()
        .map(|r| match r.cells[1] {
            Cell::Integer(n) => n / 2,
            ref other => panic!("count: {other:?}"),
        })
        .collect();
    let sql = "SELECT DISTINCT ON (2) grp, count(*) / 2 FROM dv GROUP BY grp \
               ORDER BY count(*) / 2, grp";
    let result = core
        .execute_sql(&ctx, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    assert_eq!(result.rows.len(), halves.len(), "{sql}");
}

/// 浮動小数の ON キーの `-0.0` と `0.0` は、直接走査・評価後射影形の層・`GROUP BY` 併用（式キー・
/// 集計キー）のどれでも同じグループになる（PostgreSQL 17 と一致）。列の `-0.0` は格納時に `0.0` に
/// なるため、`-0.0` は式（`f * -1.0`）で作る。非有限値は SQL から作れず、NaN の同一視は
/// 比較器の単体テストが固定する。
#[test]
fn signed_zero_on_keys_form_one_group_in_every_layer() {
    let path = unique_db_path("sql25-don-ctx-signed-zero");
    let _g = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            "fz",
            vec![
                ColumnDef::new("f", ColumnType::Double, true),
                ColumnDef::new("owner", ColumnType::Text, false),
            ],
        ))
        .expect("create fz");
    let ctx = ctx_for("tenant-a", true);
    // `0.0` 側の owner を小さくし、`-0.0` が先に並ぶ実装では代表が変わるようにする。
    let rows: [(u64, Option<f64>, &str); 4] = [
        (1, Some(-0.0), "b"),
        (2, Some(0.0), "a"),
        (3, Some(1.5), "c"),
        (4, None, "d"),
    ];
    for (id, f, owner) in rows {
        engine::tenant::insert_typed_row(
            &storage,
            "fz",
            &ctx,
            id,
            Visibility::Private,
            &[
                f.map(Value::Double).unwrap_or(Value::Null),
                Value::Text(owner.to_string()),
            ],
            &engine::recovery::required_op_id::OperationId::parse(&format!("op-fz-{id}"))
                .expect("valid operation_id"),
        )
        .expect("insert row");
    }
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let owners = |sql: &str| -> Vec<String> {
        core.execute_sql(&ctx, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
            .rows
            .into_iter()
            .map(|r| match r.cells.last() {
                Some(Cell::Text(owner)) => owner.clone(),
                other => panic!("{sql}: {other:?}"),
            })
            .collect()
    };
    // owner `a` は `0.0`、owner `b` は `-0.0`。`-0.0` が先に並ぶ実装では代表が `b` になる。
    let e = "CASE WHEN owner = 'b' THEN f * -1.0 ELSE f END";
    let want = ["a", "c", "d"];
    for sql in [
        // 直接走査（`sql::scan`）。
        format!("SELECT DISTINCT ON ({e}) {e} AS k, owner FROM fz ORDER BY {e}, owner"),
        // 評価後射影形の層（再帰 CTE の主クエリ）。
        format!(
            "WITH RECURSIVE r AS (SELECT {e} AS k, owner, id FROM fz UNION ALL \
             SELECT k, owner, id FROM r WHERE id < 0) \
             SELECT DISTINCT ON (k) k, owner FROM r ORDER BY k, owner"
        ),
        // `GROUP BY` 併用: 式キー・集計キー。
        format!(
            "SELECT DISTINCT ON ({e}) {e} AS k, count(*) AS n, owner FROM fz \
             GROUP BY {e}, owner ORDER BY {e}, owner"
        ),
        format!(
            "SELECT DISTINCT ON (m) min({e}) AS m, owner FROM fz GROUP BY owner ORDER BY m, owner"
        ),
        format!(
            "SELECT DISTINCT ON (m) max({e}) AS m, owner FROM fz GROUP BY owner ORDER BY m, owner"
        ),
    ] {
        assert_eq!(owners(&sql), want, "{sql}");
    }
}

/// `GROUP BY` 併用でも、実効の ON キーの結果型が `INTERVAL` なら、書き方（別名・序数・集計・式・
/// グループキー）と主クエリの形によらず `0A000`。`INTERVAL` を ON 以外に持つ形は実行できる。
// intentional: docs/design/select-distinct-on.md
#[test]
fn group_by_distinct_on_interval_result_keys_are_rejected() {
    use engine::sql::mode::SessionState;
    let path = unique_db_path("sql25-don-ctx-group-interval");
    let _g = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            "iv",
            vec![
                ColumnDef::new("grp", ColumnType::Text, true),
                ColumnDef::new("d", ColumnType::Interval, true),
            ],
        ))
        .expect("create iv");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let ctx = ctx_for("tenant-a", true);
    let exec = |sql: &str| {
        let mut session = SessionState::default();
        core.execute_sql_in_session(&ctx, &mut session, sql)
    };
    exec("INSERT INTO iv (id, grp, d) VALUES (1, 'k', '1 day') USING OPERATION_ID 'op-iv-1'")
        .unwrap_or_else(|e| panic!("seed: {e}"));
    // 実効の ON キーが `INTERVAL` の集計・式になる書き方。
    let bodies = [
        "SELECT DISTINCT ON (m) min(d) AS m FROM {t} GROUP BY grp",
        "SELECT DISTINCT ON (1) max(d), grp FROM {t} GROUP BY grp",
        "SELECT DISTINCT ON (m) sum(d) AS m FROM {t} GROUP BY grp",
        "SELECT DISTINCT ON (m) avg(d) AS m FROM {t} GROUP BY grp",
        "SELECT DISTINCT ON (grp, m) grp, min(d) AS m FROM {t} GROUP BY grp",
    ];
    // `INTERVAL` のグループキー・直接書いた式は、束縛や構文の別の規則で先に拒否される。
    let rejected_earlier = [
        "SELECT DISTINCT ON (max(d)) max(d), grp FROM {t} GROUP BY grp",
        "SELECT DISTINCT ON (d) d, count(*) FROM {t} GROUP BY d",
        "SELECT DISTINCT ON (k) d AS k, count(*) FROM {t} GROUP BY d",
        "SELECT DISTINCT ON (1) d, count(*) FROM {t} GROUP BY d",
        "SELECT DISTINCT ON (k) d + INTERVAL '1 day' AS k, count(*) FROM {t} \
         GROUP BY d + INTERVAL '1 day'",
        "SELECT DISTINCT ON (k) min(d) + INTERVAL '1 day' AS k, grp FROM {t} GROUP BY grp",
        "SELECT DISTINCT ON (1) min(d) + INTERVAL '1 day', grp FROM {t} GROUP BY grp",
    ];
    let forms: [(&str, &str); 4] = [
        ("", "iv"),
        ("WITH c AS (SELECT grp, d, id FROM iv) ", "c"),
        ("WITH c AS MATERIALIZED (SELECT grp, d, id FROM iv) ", "c"),
        (
            "WITH RECURSIVE c AS (SELECT grp, d, id FROM iv UNION ALL \
             SELECT grp, d, id FROM c WHERE id < 0) ",
            "c",
        ),
    ];
    let mut leaked = Vec::new();
    for (head, table) in forms {
        for body in bodies {
            let sql = format!("{head}{}", body.replace("{t}", table));
            match exec(&sql) {
                Ok(_) => leaked.push(format!("accepted: {sql}")),
                Err(e) if e.wire_code() != "0A000" => {
                    leaked.push(format!("{} {e}: {sql}", e.wire_code()))
                }
                Err(_) => {}
            }
        }
        for body in rejected_earlier {
            let sql = format!("{head}{}", body.replace("{t}", table));
            if exec(&sql).is_ok() {
                leaked.push(format!("accepted: {sql}"));
            }
        }
    }
    // JOIN の `INTERVAL` キーは、`ORDER BY` と同じ型の規則（`22000`）で拒否される。
    let join = "SELECT DISTINCT ON (a.d) a.d FROM iv a JOIN iv b ON a.id = b.id";
    assert_eq!(exec(join).err().map(|e| e.wire_code()), Some("22000"));
    assert!(leaked.is_empty(), "{}", leaked.join("\n"));
    // ON キーの結果型が `INTERVAL` でなければ受理する。
    for sql in [
        "SELECT DISTINCT ON (grp) grp, min(d) FROM iv GROUP BY grp",
        "SELECT DISTINCT ON (n) count(d) AS n, min(d) FROM iv GROUP BY grp",
    ] {
        exec(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

/// ビュー本文（`CREATE VIEW`・`CREATE OR REPLACE VIEW`・マテリアライズドビュー）の内側の
/// `DISTINCT ON` は、非相関・相関の LATERAL と派生表でも `0A000` で、ビューは作られない。
// intentional: docs/design/select-distinct-on.md
#[test]
fn view_bodies_reject_distinct_on_inside_from_items() {
    use engine::sql::mode::SessionState;
    let (core, _g) = build("sql25-don-ctx-view-lateral", &ROWS, None);
    let ctx = ctx_for("tenant-a", true);
    let exec = |sql: &str| {
        let mut session = SessionState::default();
        session.allow_ddl();
        core.execute_sql_in_session(&ctx, &mut session, sql)
    };
    let inner = "SELECT DISTINCT ON (grp) grp, id FROM dv ORDER BY grp, id";
    let bodies = [
        format!("SELECT dw.id, x.grp FROM dw, LATERAL ({inner}) x LIMIT 10"),
        format!("SELECT dw.id, x.grp FROM dw JOIN LATERAL ({inner}) x ON dw.id = x.id LIMIT 10"),
        format!("SELECT dw.id, x.grp FROM dw JOIN ({inner}) x ON dw.id = x.id LIMIT 10"),
        format!("SELECT x.grp FROM ({inner}) x LIMIT 10"),
        "SELECT dw.id, x.grp FROM dw, LATERAL (SELECT DISTINCT ON (grp) grp FROM dv \
         WHERE dv.id <= dw.id) x LIMIT 10"
            .to_string(),
    ];
    exec("CREATE VIEW vr AS SELECT dw.id, dv.grp FROM dw JOIN dv ON dw.id = dv.id LIMIT 10")
        .expect("seed view");
    let mut leaked = Vec::new();
    for (n, body) in bodies.iter().enumerate() {
        for sql in [
            format!("CREATE VIEW v{n} AS {body}"),
            format!("CREATE OR REPLACE VIEW vr AS {body}"),
            format!("CREATE MATERIALIZED VIEW m{n} AS {body}"),
            format!("CREATE TABLE t{n} AS {body}"),
            format!("DECLARE c{n} CURSOR FOR {body}"),
            format!("EXPLAIN {body}"),
            format!("SELECT id FROM dv WHERE id IN (SELECT s.id FROM ({body}) s)"),
        ] {
            if exec(&sql).is_ok() {
                leaked.push(format!("accepted: {sql}"));
            }
        }
    }
    assert!(leaked.is_empty(), "{}", leaked.join("\n"));
    // LATERAL の本文として受理される形は、`DISTINCT ON` を外せば作れる（拒否の理由が本文の形でない）。
    exec(
        "CREATE VIEW vl AS SELECT dw.id, x.grp FROM dw, \
         LATERAL (SELECT grp, id FROM dv ORDER BY grp, id LIMIT 10) x LIMIT 10",
    )
    .expect("control view");
    for body in bodies.iter().take(2).chain(bodies.last()) {
        let sql = format!("CREATE VIEW vx AS {body}");
        assert_eq!(
            exec(&sql).err().map(|e| e.wire_code()),
            Some("0A000"),
            "{sql}"
        );
    }
}

/// 重複排除後のグループ数が上限を超える `GROUP BY` 併用の文は、切り詰めず `54000`。`OFFSET` で
/// 上限以下になれば成功する。
#[test]
fn group_by_distinct_on_cap_rejects_too_many_deduplicated_groups() {
    // 可視の grp は 4 種（NULL を含む）。
    let (core, _g) = build("sql25-don-ctx-group-cap-over", &ROWS, Some(3));
    let ctx = ctx_for("tenant-a", true);
    let body = "SELECT DISTINCT ON (grp) grp, owner, count(*) AS n FROM";
    let group = "GROUP BY grp, owner";
    for sql in [
        format!("{body} dv {group}"),
        format!("WITH c AS (SELECT grp, owner FROM dv) {body} c {group}"),
    ] {
        assert_eq!(err_of(&core, &ctx, &sql).0, "54000", "{sql}");
        let paged = format!("{sql} OFFSET 1");
        let rows = core
            .execute_sql(&ctx, &paged)
            .unwrap_or_else(|e| panic!("{paged}: {e}"))
            .rows;
        assert_eq!(rows.len(), 3, "{paged}");
    }
}

fn cells_of(core: &EngineCore, ctx: &PolicyContext, sql: &str) -> Vec<Vec<Cell>> {
    core.execute_sql(ctx, sql)
        .unwrap_or_else(|e| panic!("{sql}: {} {e}", e.wire_code()))
        .rows
        .into_iter()
        .map(|r| r.cells)
        .collect()
}

fn text_or_null(v: Option<&str>) -> Cell {
    v.map(|s| Cell::Text(s.to_string())).unwrap_or(Cell::Null)
}

/// サブクエリの中にだけ `GROUP BY` がある文は、最上位に無いので広域取得として重複排除する。
#[test]
fn distinct_on_with_group_by_only_in_a_subquery_matches_oracle() {
    let (core, _g) = build("sql25-don-ctx-sub-group", &ROWS, None);
    each_viewer(|tenant, ap, ctx| {
        // 副問い合わせは grp 昇順の先頭グループ（`k`）の可視行数を返す。
        let vis = visible(&ROWS, tenant, ap);
        let k = vis.iter().filter(|r| r.3 == Some("k")).count() as u64;
        let kept: Vec<Truth> = vis.iter().copied().filter(|r| r.1 <= k).collect();
        let sql = "SELECT DISTINCT ON (grp) grp, id, owner FROM dv WHERE id <= \
                   (SELECT count(*) FROM dv GROUP BY grp ORDER BY grp LIMIT 1) \
                   ORDER BY grp, id, owner";
        assert_eq!(run(&core, ctx, sql), oracle(&kept), "{tenant} {ap} {sql}");
    });
}

/// `ROLLUP`／`CUBE`／`GROUPING SETS` の結果行も ON キーごとに整列順の先頭を残す。実データの NULL と
/// 集約で消えた列の NULL は同じグループになる。
#[test]
fn grouping_sets_distinct_on_matches_oracle() {
    let (core, _g) = build("sql25-don-ctx-rollup", &ROWS, None);
    each_viewer(|tenant, ap, ctx| {
        let vis = visible(&ROWS, tenant, ap);
        let mut by_grp: std::collections::BTreeMap<(bool, Option<&str>), u64> = Default::default();
        for (_, _, _, g) in &vis {
            *by_grp.entry((g.is_none(), *g)).or_default() += 1;
        }
        // NULL のグループは、総計（grouping(grp) = 1）が実データの NULL の小計より先に並ぶ。
        let want: Vec<Vec<Cell>> = by_grp
            .iter()
            .filter(|((null, _), _)| !null)
            .map(|((_, g), n)| vec![text_or_null(*g), Cell::Null, Cell::Integer(*n)])
            .chain([vec![
                Cell::Null,
                Cell::Null,
                Cell::Integer(vis.len() as u64),
            ]])
            .collect();
        let tail = "ORDER BY grp, grouping(grp) DESC, grouping(owner) DESC, owner";
        for group in [
            "ROLLUP(grp, owner)",
            "CUBE(grp, owner)",
            "GROUPING SETS ((grp, owner), (grp), ())",
        ] {
            // CUBE は owner だけの集約行も grp が NULL になるが、総計が先に並ぶので結果は同じ。
            let sql = format!(
                "SELECT DISTINCT ON (grp) grp, owner, count(*) AS n FROM dv GROUP BY {group} {tail}"
            );
            assert_eq!(cells_of(&core, ctx, &sql), want, "{tenant} {ap} {sql}");
            let page = format!("{sql} LIMIT 2 OFFSET 1");
            let paged: Vec<_> = want.iter().skip(1).take(2).cloned().collect();
            assert_eq!(cells_of(&core, ctx, &page), paged, "{tenant} {ap} {page}");
        }
        let sql = "SELECT DISTINCT ON (grouping(grp)) grouping(grp), count(*) FROM dv \
                   GROUP BY ROLLUP(grp) ORDER BY grouping(grp), count(*) DESC, grp";
        let largest = by_grp.values().copied().max().unwrap_or(0);
        assert_eq!(
            cells_of(&core, ctx, sql),
            vec![
                vec![Cell::SignedInteger(0), Cell::Integer(largest)],
                vec![Cell::SignedInteger(1), Cell::Integer(vis.len() as u64)],
            ],
            "{tenant} {ap} {sql}"
        );
    });
}

const G_BODY: &str = "SELECT DISTINCT ON (grp) grp, owner, count(*) AS n FROM dv \
                      GROUP BY grp, owner ORDER BY grp, n DESC, owner";

/// grp ごとに、件数最大（同点は owner 昇順）の (grp, owner, 件数) を残す独立オラクル。
fn group_oracle(rows: &[Truth], viewer: &str, allow_private: bool) -> Vec<Vec<Cell>> {
    let mut groups: std::collections::BTreeMap<(bool, Option<&str>, &str), u64> =
        Default::default();
    for (t, _, _, g) in visible(rows, viewer, allow_private) {
        *groups.entry((g.is_none(), g, t)).or_default() += 1;
    }
    let mut all: Vec<_> = groups.into_iter().collect();
    all.sort_by_key(|((null, g, t), n)| (*null, *g, std::cmp::Reverse(*n), *t));
    all.dedup_by(|later, kept| later.0 .1 == kept.0 .1);
    all.iter()
        .map(|((_, g, t), n)| {
            vec![
                text_or_null(*g),
                Cell::Text((*t).to_string()),
                Cell::Integer(*n),
            ]
        })
        .collect()
}

fn sorted_cells(mut rows: Vec<Vec<Cell>>) -> Vec<Vec<Cell>> {
    rows.sort_by_key(|r| format!("{r:?}"));
    rows
}

/// CTE 本文・派生表・集合演算の枝の `GROUP BY` 併用。CTE はヒントによらず重複排除を保つ。
#[test]
fn group_by_distinct_on_in_cte_derived_and_set_branches_matches_oracle() {
    let (core, _g) = build("sql25-don-ctx-group-layers", &ROWS, None);
    each_viewer(|tenant, ap, ctx| {
        let want = group_oracle(&ROWS, tenant, ap);
        for sql in [
            format!("WITH c AS ({G_BODY}) SELECT * FROM c"),
            format!("WITH c AS MATERIALIZED ({G_BODY}) SELECT * FROM c"),
            format!("WITH c AS NOT MATERIALIZED ({G_BODY}) SELECT * FROM c"),
            format!("SELECT * FROM ({G_BODY}) t"),
        ] {
            assert_eq!(cells_of(&core, ctx, &sql), want, "{tenant} {ap} {sql}");
        }
        // 集合演算の枝は順序に依らない多重集合で比べる。
        let doubled = sorted_cells(want.iter().chain(want.iter()).cloned().collect());
        for sql in [
            "SELECT DISTINCT ON (grp) grp, owner, count(*) FROM dv GROUP BY grp, owner \
             UNION ALL SELECT DISTINCT ON (grp) grp, owner, count(*) FROM dv GROUP BY grp, owner"
                .to_string(),
            format!("({G_BODY}) UNION ALL ({G_BODY})"),
        ] {
            if sql.starts_with('(') {
                assert_eq!(
                    sorted_cells(cells_of(&core, ctx, &sql)),
                    doubled,
                    "{tenant} {ap} {sql}"
                );
            } else {
                // 枝内に ORDER BY が無いので代表は固定せず、グループ数だけを比べる。
                assert_eq!(cells_of(&core, ctx, &sql).len(), want.len() * 2, "{sql}");
            }
        }
        let limited = format!("({G_BODY} LIMIT 2) UNION ALL ({G_BODY} LIMIT 1 OFFSET 2)");
        let expect: Vec<_> = want
            .iter()
            .take(2)
            .chain(want.iter().skip(2).take(1))
            .cloned()
            .collect();
        assert_eq!(
            sorted_cells(cells_of(&core, ctx, &limited)),
            sorted_cells(expect),
            "{tenant} {ap} {limited}"
        );
    });
}

/// 層を通る `GROUP BY` 併用の拒否は固定の SQLSTATE で、重複排除を黙って落とさない。
// LATERAL の内側の `GROUP BY` は、集計本文を JOIN の入力にできない一般の制限で拒否する。
// tracked: #4586
// intentional: docs/design/select-distinct-on.md
#[test]
fn group_by_distinct_on_layer_rejections() {
    use engine::sql::mode::SessionState;
    let (core, _g) = build("sql25-don-ctx-group-layer-rej", &ROWS, None);
    let ctx = ctx_for("tenant-a", true);
    let exec = |sql: &str| {
        let mut session = SessionState::default();
        session.allow_ddl();
        core.execute_sql_in_session(&ctx, &mut session, sql)
    };
    exec("CREATE VIEW vg AS SELECT grp FROM dv").expect("create view");
    exec("CREATE TABLE it (grp text, n bigint)").expect("create insert target");
    exec("INSERT INTO it (grp, n) SELECT grp, id FROM dv").expect("insert control");
    let set = "SELECT DISTINCT ON (grp) grp, count(*) FROM dv GROUP BY grp \
               UNION ALL SELECT grp, count(*) FROM dv GROUP BY grp";
    let cte = format!("WITH c AS ({G_BODY}) SELECT * FROM c");
    let inserted = cells_of(&core, &ctx, "SELECT grp FROM it").len();
    assert!(inserted > 0, "the insert control must add rows");
    // CTE を通す `CREATE VIEW`・`DECLARE`・CTAS は、集計本文の CTE の制限だけでも拒否される。
    for (sql, code) in [
        (format!("EXPLAIN {cte}"), "0A000"),
        (format!("EXPLAIN SELECT * FROM ({G_BODY}) t"), "0A000"),
        (format!("EXPLAIN {set}"), "0A000"),
        (format!("CREATE VIEW vx AS {cte}"), "0A000"),
        (format!("CREATE VIEW vx AS {set}"), "0A000"),
        (format!("DECLARE c1 CURSOR FOR {cte}"), "0A000"),
        (format!("DECLARE c2 CURSOR FOR {set}"), "0A000"),
        (format!("CREATE TABLE tx AS {G_BODY}"), "0A000"),
        (format!("CREATE TABLE ty AS {cte}"), "0A000"),
        (format!("INSERT INTO it (grp, n) {set}"), "0A000"),
        (format!("WITH c AS ({G_BODY}) SELECT c.grp FROM c JOIN dw ON c.n = dw.id"), "0A000"),
        ("SELECT * FROM (SELECT DISTINCT ON (grp) grp, count(*) AS n FROM dv GROUP BY grp ORDER BY n) t".to_string(), "42P10"),
        ("SELECT * FROM (SELECT DISTINCT ON (nope) grp, count(*) AS n FROM dv GROUP BY grp ORDER BY n) t".to_string(), "42703"),
        ("SELECT * FROM (SELECT DISTINCT ON (owner) grp, count(*) FROM vg GROUP BY grp) t".to_string(), "42703"),
        ("(SELECT DISTINCT ON (owner) grp, count(*) FROM vg GROUP BY grp) UNION ALL SELECT grp, id FROM dv".to_string(), "42703"),
        ("SELECT d.grp FROM dw, LATERAL (SELECT DISTINCT ON (grp) grp, count(*) FROM dv GROUP BY grp) d".to_string(), "0A000"),
    ] {
        let err = exec(&sql).expect_err("must be rejected");
        assert_eq!(err.wire_code(), code, "{sql}: {err}");
    }
    // 拒否した `INSERT ... SELECT` は行を残さない。
    assert_eq!(cells_of(&core, &ctx, "SELECT grp FROM it").len(), inserted);
    // 対照: `DISTINCT ON` を外した同じ形は通る（拒否の原因は `DISTINCT ON`）。
    for sql in [
        format!("CREATE TABLE tx AS {G_BODY}"),
        format!("INSERT INTO it (grp, n) {set}"),
    ] {
        let sql = sql.replace("DISTINCT ON (grp) ", "");
        exec(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

/// JOIN の `GROUP BY` 併用: 可視行だけで結合・グループ化し、ON キーごとに整列順の先頭グループを残す。
#[test]
fn join_group_by_distinct_on_matches_oracle() {
    let (core, _g) = build("sql25-don-ctx-join-group", &ROWS, None);
    each_viewer(|tenant, ap, ctx| {
        // 結合は id の一致。相手側に同じ id の可視行が複数あればその数だけ重複する。
        let ids = visible_ids(&ROWS, tenant, ap);
        let mut groups: std::collections::BTreeMap<(bool, Option<&str>, &str), u64> =
            Default::default();
        for (t, id, _, g) in visible(&ROWS, tenant, ap) {
            let n = ids.iter().filter(|i| **i == id).count() as u64;
            *groups.entry((g.is_none(), g, t)).or_default() += n;
        }
        let mut all: Vec<_> = groups.into_iter().filter(|(_, n)| *n > 0).collect();
        all.sort_by_key(|((null, g, t), n)| (*null, *g, std::cmp::Reverse(*n), *t));
        all.dedup_by(|later, kept| later.0 .1 == kept.0 .1);
        let want: Vec<Vec<Cell>> = all
            .iter()
            .map(|((_, g, t), n)| {
                vec![
                    text_or_null(*g),
                    Cell::Text((*t).to_string()),
                    Cell::Integer(*n),
                ]
            })
            .collect();
        let from = "FROM dv a JOIN dw b ON a.id = b.id GROUP BY a.grp, a.owner";
        // `ORDER BY` が ON キーだけ（または無し）なら、代表はグループキー昇順の先頭。
        let mut firsts: std::collections::BTreeMap<(bool, Option<&str>, &str), u64> =
            Default::default();
        for (t, id, _, g) in visible(&ROWS, tenant, ap) {
            *firsts.entry((g.is_none(), g, t)).or_default() +=
                ids.iter().filter(|i| **i == id).count() as u64;
        }
        let mut firsts: Vec<_> = firsts.into_iter().filter(|(_, n)| *n > 0).collect();
        firsts.dedup_by(|later, kept| later.0 .1 == kept.0 .1);
        let want_first: Vec<Vec<Cell>> = firsts
            .iter()
            .map(|((_, g, t), n)| {
                vec![
                    text_or_null(*g),
                    Cell::Text((*t).to_string()),
                    Cell::Integer(*n),
                ]
            })
            .collect();
        for tail in ["", " ORDER BY a.grp"] {
            let sql =
                format!("SELECT DISTINCT ON (a.grp) a.grp, a.owner, count(*) AS n {from}{tail}");
            assert_eq!(
                cells_of(&core, ctx, &sql),
                want_first,
                "{tenant} {ap} {sql}"
            );
        }
        for sql in [
            format!("SELECT DISTINCT ON (a.grp) a.grp, a.owner, count(*) AS n {from} ORDER BY a.grp, n DESC, a.owner"),
            format!("SELECT DISTINCT ON (1) a.grp, a.owner, count(*) AS n {from} ORDER BY 1, 3 DESC, 2"),
            format!("SELECT DISTINCT ON (g) a.grp AS g, a.owner, count(*) AS n {from} ORDER BY g, n DESC, owner"),
        ] {
            assert_eq!(cells_of(&core, ctx, &sql), want, "{tenant} {ap} {sql}");
            let page = format!("{sql} LIMIT 2 OFFSET 1");
            let paged: Vec<_> = want.iter().skip(1).take(2).cloned().collect();
            assert_eq!(cells_of(&core, ctx, &page), paged, "{tenant} {ap} {page}");
        }
    });
}

/// JOIN の `GROUP BY` 併用の上限は重複排除後のグループ数に掛かり、拒否は固定の SQLSTATE になる。
// intentional: docs/design/select-distinct-on.md
#[test]
fn join_group_by_distinct_on_cap_and_rejections() {
    use engine::sql::mode::SessionState;
    // grp は 4 種、(grp, owner) の組は 8 以上。
    let (core, _g) = build("sql25-don-ctx-join-group-cap", &ROWS, Some(5));
    let ctx = ctx_for("tenant-a", true);
    let from = "FROM dv a JOIN dw b ON a.id = b.id GROUP BY a.grp, a.owner";
    let good = format!("SELECT DISTINCT ON (a.grp) a.grp, a.owner, count(*) AS n {from}");
    assert_eq!(cells_of(&core, &ctx, &good).len(), 4);
    let plain = format!("SELECT a.grp, a.owner, count(*) AS n {from}");
    assert_eq!(err_of(&core, &ctx, &plain).0, "54000", "{plain}");
    let exec = |sql: &str| {
        let mut session = SessionState::default();
        session.allow_ddl();
        core.execute_sql_in_session(&ctx, &mut session, sql)
    };
    exec("CREATE TABLE it (grp text, owner text, n bigint)").expect("create insert target");
    exec(&format!("INSERT INTO it (grp, owner, n) {plain} LIMIT 3")).expect("insert control");
    let inserted = cells_of(&core, &ctx, "SELECT grp FROM it").len();
    assert!(inserted > 0, "the insert control must add rows");
    for (sql, code) in [
        (format!("{good} ORDER BY n"), "42P10"),
        (
            "SELECT DISTINCT ON (a.grp) count(*) FROM dv a JOIN dw b ON a.id = b.id".to_string(),
            "0A000",
        ),
        (format!("EXPLAIN {good}"), "0A000"),
        (format!("CREATE VIEW vj AS {good}"), "0A000"),
        (format!("DECLARE cj CURSOR FOR {good}"), "0A000"),
        (format!("CREATE TABLE tj AS {good}"), "0A000"),
        (format!("INSERT INTO it (grp, owner, n) {good}"), "0A000"),
        (format!("SELECT DISTINCT ON (a.id) a.grp {from}"), "42803"),
    ] {
        let err = exec(&sql).expect_err("must be rejected");
        assert_eq!(err.wire_code(), code, "{sql}: {err}");
    }
    // 拒否した `INSERT ... SELECT` は行を残さない。
    assert_eq!(cells_of(&core, &ctx, "SELECT grp FROM it").len(), inserted);
    // 対照: `DISTINCT ON` を外した同じ形は通る（上限に掛からないよう 3 行に絞る）。
    for sql in [
        format!("CREATE TABLE tj AS {good} LIMIT 3"),
        format!("INSERT INTO it (grp, owner, n) {good} LIMIT 3"),
    ] {
        let sql = sql.replace("DISTINCT ON (a.grp) ", "");
        exec(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

/// FROM なしの `ORDER BY` と式キー。期待値は PostgreSQL 17 と同じ。
// キー内の関数呼び出し・連番と、`DISTINCT ON` の無い FROM なしの `ORDER BY` は未対応。
// tracked: #4586
// intentional: docs/design/select-distinct-on.md
#[test]
fn from_less_distinct_on_order_by_and_expression_keys() {
    let (core, _g) = build("sql25-don-ctx-fromless-keys", &ROWS, None);
    let ctx = ctx_for("tenant-a", false);
    for (sql, want) in [
        ("SELECT DISTINCT ON (1) 1 ORDER BY 1", 1),
        ("SELECT DISTINCT ON (1 + 1) 1 ORDER BY 1 + 1, 1", 1),
        (
            "SELECT DISTINCT ON (x) 1 AS x ORDER BY x DESC NULLS LAST",
            1,
        ),
        ("SELECT DISTINCT ON ((1)) 1 ORDER BY 1", 1),
        ("SELECT DISTINCT ON (count(*)) count(*)", 1),
        (
            "SELECT DISTINCT ON (count(*) + 1) 1 ORDER BY count(*) + 1",
            1,
        ),
        ("SELECT DISTINCT ON (count(*)) 1 WHERE false", 1),
        ("SELECT DISTINCT ON (1 + 1) 1 WHERE false", 0),
        ("SELECT DISTINCT ON (1) 1 ORDER BY 1 LIMIT 0", 0),
    ] {
        let result = core
            .execute_sql(&ctx, sql)
            .unwrap_or_else(|e| panic!("{sql}: {} {e}", e.wire_code()));
        assert_eq!(result.rows.len(), want, "{sql}");
        assert_eq!(result.columns.len(), 1, "{sql}");
    }
    for (sql, code) in [
        ("SELECT DISTINCT ON (1 + 1) 1 ORDER BY 1", "42P10"),
        ("SELECT DISTINCT ON (x + 1) 1 AS x", "42703"),
        ("SELECT DISTINCT ON (x + 1) 1 AS x ORDER BY 1", "42703"),
        ("SELECT DISTINCT ON (1) 1 ORDER BY nope", "42703"),
        ("SELECT DISTINCT ON (1) 1 ORDER BY 2", "42P10"),
        ("SELECT DISTINCT ON (1 / 0) 1", "22012"),
        ("SELECT DISTINCT ON (1 / 0) 1 WHERE false", "22012"),
        ("SELECT DISTINCT ON (1) 1 ORDER BY 1, 1 / 0", "22012"),
        ("SELECT DISTINCT ON ('a') 1", "42601"),
        ("SELECT DISTINCT ON (NULL) 1", "42601"),
        ("SELECT DISTINCT ON (1.5) 1", "42601"),
        ("SELECT DISTINCT ON (-1) 1", "42P10"),
        ("SELECT DISTINCT ON ((5)) 1", "42P10"),
        ("SELECT DISTINCT ON (nextval('s')) 1", "0A000"),
        ("SELECT DISTINCT ON (1) 1 ORDER BY 1, nextval('s')", "0A000"),
        (
            "SELECT DISTINCT ON (set_config('a.b', '1', false)) 1",
            "42601",
        ),
        (
            "SELECT DISTINCT ON (1) 1 ORDER BY 1, 2+1, 2+2, 2+3, 2+4, 2+5, 2+6, 2+7, 2+8",
            "54000",
        ),
        ("SELECT 1 ORDER BY 1", "42601"),
    ] {
        assert_eq!(err_of(&core, &ctx, sql).0, code, "{sql}");
    }
    let (code, message) = err_of(&core, &ctx, "SELECT DISTINCT ON (avg(1) + 1) 1");
    assert_eq!(code, "42601");
    assert!(
        message.contains("numeric aggregate results are not supported in a SELECT without FROM"),
        "{message}"
    );
}

/// FROM なしのキーは、`AS` が無くても項目の暗黙の出力名を指せる。裸の `current_schema` は式。
// 定数枝の裸の `current_schema` の拒否は未対応の形。
// tracked: #4586
// intentional: docs/design/select-distinct-on.md
#[test]
fn from_less_distinct_on_implicit_output_names() {
    let (core, _g) = build("sql25-don-ctx-fromless-names", &ROWS, None);
    let ctx = ctx_for("tenant-a", false);
    for sql in [
        "SELECT DISTINCT ON (1) current_schema ORDER BY current_schema",
        "SELECT DISTINCT ON (current_schema) current_schema",
        "SELECT DISTINCT ON (current_schema) 1",
        "SELECT DISTINCT ON (1) 1 ORDER BY 1, current_schema",
        "SELECT DISTINCT ON (1) count(*) ORDER BY count",
        "SELECT DISTINCT ON (count) count(*)",
        "SELECT DISTINCT ON (1) version() ORDER BY version",
    ] {
        let result = core
            .execute_sql(&ctx, sql)
            .unwrap_or_else(|e| panic!("{sql}: {} {e}", e.wire_code()));
        assert_eq!(result.rows.len(), 1, "{sql}");
        assert_eq!(result.columns.len(), 1, "{sql}");
    }
    // 集合演算の定数枝も同じ名前解決を通る。
    let sql = "SELECT DISTINCT ON (count) count(*) UNION ALL SELECT count(*) FROM dv";
    let result = core
        .execute_sql(&ctx, sql)
        .unwrap_or_else(|e| panic!("{sql}: {} {e}", e.wire_code()));
    assert_eq!(result.rows.len(), 2, "{sql}");
    // 定数枝の裸の `current_schema` は `DISTINCT ON` の無い同形と同じく拒否する。
    for sql in [
        "SELECT current_schema UNION ALL SELECT owner FROM dv",
        "SELECT DISTINCT ON (current_schema) 1 UNION ALL SELECT id FROM dv",
    ] {
        assert_eq!(err_of(&core, &ctx, sql).0, "22000", "{sql}");
    }
    for (sql, code) in [
        (
            "SELECT DISTINCT ON (1) count(*), count(1) ORDER BY count",
            "0A000",
        ),
        (
            "SELECT DISTINCT ON (1) count(*) ORDER BY count + 1",
            "42703",
        ),
        ("SELECT DISTINCT ON (1) true ORDER BY true", "42601"),
        ("SELECT DISTINCT ON (lang) 1", "42703"),
    ] {
        assert_eq!(err_of(&core, &ctx, sql).0, code, "{sql}");
    }
}

/// `WITH` 主クエリの式項目を指す序数キーと、先頭不一致より先に出る未知列（`42703`）。
#[test]
fn with_main_distinct_on_expression_ordinal_and_error_order() {
    let (core, _g) = build("sql25-don-ctx-with-ordinal", &ROWS, None);
    each_viewer(|tenant, ap, ctx| {
        // id の偶奇ごとに最小の id を残す。
        let mut want: std::collections::BTreeMap<u64, u64> = Default::default();
        for (_, id, _, _) in visible(&ROWS, tenant, ap) {
            let rep = want.entry(id % 2).or_insert(id);
            *rep = (*rep).min(id);
        }
        let sql = "WITH c AS (SELECT grp, id FROM dv) \
                   SELECT DISTINCT ON (1) id % 2, id FROM c ORDER BY 1, id";
        let got: Vec<Cell> = cells_of(&core, ctx, sql)
            .into_iter()
            .map(|r| r[1].clone())
            .collect();
        let want: Vec<Cell> = want.into_values().map(Cell::Integer).collect();
        assert_eq!(got, want, "{tenant} {ap} {sql}");
    });
    let ctx = ctx_for("tenant-a", true);
    exec_ddl(&core, &ctx, "CREATE VIEW vg AS SELECT grp FROM dv");
    exec_ddl(&core, &ctx, "CREATE VIEW vg2 AS SELECT grp, id FROM dv");
    for sql in [
        "WITH c AS (SELECT grp FROM dv) SELECT DISTINCT ON (nope) grp FROM c ORDER BY grp",
        "WITH c AS (SELECT grp FROM dv) SELECT DISTINCT ON (owner) grp FROM c ORDER BY grp",
        "WITH c AS (SELECT grp FROM dv ORDER BY grp LIMIT 3) SELECT DISTINCT ON (owner) grp FROM c ORDER BY grp",
        "WITH c AS (SELECT grp FROM dv) SELECT DISTINCT ON (owner) grp FROM vg ORDER BY grp",
        "WITH RECURSIVE r AS (SELECT grp, id FROM dv UNION ALL SELECT grp, id FROM r WHERE id < 0) \
         SELECT DISTINCT ON (owner) grp FROM r ORDER BY grp",
    ] {
        assert_eq!(err_of(&core, &ctx, sql).0, "42703", "{sql}");
    }
    // 公開列（疑似列 `id`・`SELECT *` の本文を含む）は未知扱いせず `42P10` のまま。
    for sql in [
        "WITH c AS (SELECT grp, id FROM dv) SELECT DISTINCT ON (id) grp FROM c ORDER BY grp",
        "WITH c AS (SELECT * FROM dv) SELECT DISTINCT ON (id) grp FROM c ORDER BY grp",
        "WITH c AS (SELECT * FROM dv ORDER BY grp LIMIT 3) SELECT DISTINCT ON (id) grp FROM c ORDER BY grp",
        "WITH c AS (SELECT grp FROM dv) SELECT DISTINCT ON (id) grp FROM dv ORDER BY grp",
        "WITH c AS (SELECT grp FROM dv) SELECT DISTINCT ON (id) grp FROM vg2 ORDER BY grp",
        "WITH RECURSIVE r AS (SELECT grp, id FROM dv UNION ALL SELECT grp, id FROM r WHERE id < 0) \
         SELECT DISTINCT ON (id) grp FROM r ORDER BY grp",
    ] {
        assert_eq!(err_of(&core, &ctx, sql).0, "42P10", "{sql}");
    }
}

/// `ORDER BY` の先頭不一致と未知列が同時にある文は、投影・`WHERE` の未知列も先に `42703` に
/// する（PostgreSQL と同じ順）。列を絞るビュー・CTE の非公開列は、存在しない列と同じ応答になる。
#[test]
fn unknown_column_in_any_clause_precedes_prefix_mismatch() {
    let (core, _g) = build("sql25-don-ctx-unknown-clause", &ROWS, None);
    exec_ddl(
        &core,
        &ctx_for("tenant-a", true),
        "CREATE VIEW vn AS SELECT grp, id FROM dv",
    );
    const C: &str = "WITH c AS (SELECT grp, id FROM dv)";
    const R: &str = "WITH RECURSIVE r AS (SELECT grp, id FROM dv UNION ALL \
                     SELECT grp, id FROM r WHERE id < 0)";
    let on = "SELECT DISTINCT ON (grp)";
    let unknown = [
        format!("{C} {on} nope FROM c ORDER BY id"),
        format!("{C} {on} grp FROM c WHERE nope = 1 ORDER BY id"),
        format!("{C} {on} upper(nope) FROM c ORDER BY id"),
        format!("{C} {on} grp FROM c WHERE nope IS NULL OR grp = 'k' ORDER BY id"),
        format!("{C} {on} grp FROM c WHERE true AND nope = 1 ORDER BY id"),
        format!("{C} {on} owner FROM c ORDER BY id"),
        format!("{C} {on} grp AS g FROM c WHERE g = 'k' ORDER BY id"),
        format!("WITH c AS (SELECT grp FROM dv) {on} grp FROM c ORDER BY id"),
        format!("{R} {on} nope FROM r ORDER BY id"),
        format!("{on} nope FROM dv ORDER BY id"),
        format!("{on} grp FROM dv WHERE nope = 1 ORDER BY id"),
        format!("{on} grp, nope + (SELECT max(id) FROM dw) FROM dv ORDER BY id"),
        format!("{on} nope FROM vn ORDER BY id"),
        format!("{on} grp FROM vn WHERE nope = 1 ORDER BY id"),
        format!("{on} owner FROM vn ORDER BY id"),
        "SELECT DISTINCT ON (nope) grp FROM vn ORDER BY id".to_string(),
        format!("{on} nope FROM (SELECT grp, id FROM dv) s ORDER BY id"),
        format!("({on} nope FROM dv ORDER BY id) UNION SELECT 'a'"),
    ];
    let mismatch = [
        format!("{C} {on} grp FROM c WHERE true ORDER BY id"),
        format!("{C} {on} grp FROM c WHERE grp = 'k' ORDER BY id"),
        format!("{on} grp FROM dv WHERE TRUE ORDER BY id"),
        format!("{on} grp, true, NULL FROM dv ORDER BY id"),
        format!("{on} grp, id + (SELECT max(id) FROM dw) FROM dv ORDER BY id"),
        format!("{on} grp FROM vn WHERE grp = 'k' ORDER BY id"),
    ];
    for (sql, code) in unknown
        .iter()
        .map(|s| (s, "42703"))
        .chain(mismatch.iter().map(|s| (s, "42P10")))
    {
        let base = err_of(&core, &ctx_for("tenant-a", true), sql);
        assert_eq!(base.0, code, "{sql}: {}", base.1);
        each_viewer(|tenant, ap, ctx| {
            assert_eq!(err_of(&core, ctx, sql), base, "{tenant} {ap} {sql}");
        });
    }
    // 非公開列と存在しない列の応答は、名前を除いて同じ。
    let ctx = ctx_for("tenant-a", true);
    for from in ["FROM vn ORDER BY id", "FROM vn WHERE grp = 'k' ORDER BY id"] {
        let hidden = err_of(&core, &ctx, &format!("{on} owner {from}"));
        let absent = err_of(&core, &ctx, &format!("{on} nope {from}"));
        assert_eq!(
            (hidden.0, hidden.1.replace("owner", "nope")),
            absent,
            "{from}"
        );
    }
}

/// `ORDER BY` を直せば受理される形は、先頭一致を崩すと 42P10（未知列の判定が束縛より厳しく
/// ならないこと）。束縛器が受理しない形は、直した文と崩した文のコードを両方固定する。
// 大文字の列名・裸の値関数などを受理しないのは `DISTINCT ON` の無い同形と同じ。
// tracked: #4586
// intentional: docs/design/select-distinct-on.md
#[test]
fn prefix_mismatch_code_follows_name_resolution() {
    let (core, _g) = build("sql25-don-ctx-valid-names", &ROWS, None);
    let ctx = ctx_for("tenant-a", true);
    exec_ddl(&core, &ctx, "CREATE VIEW vn AS SELECT grp, id FROM dv");
    const CTE: &str = "WITH c AS (SELECT grp, id FROM dv) ";
    let sources = [("", "dv"), ("", "vn"), (CTE, "c")];
    let statement = |head: &str, from: &str, items: &str, tail: &str, order: &str| {
        let items = items.replace("{from}", from);
        format!("{head}SELECT DISTINCT ON (grp) {items} FROM {from}{tail} ORDER BY {order}")
    };
    let code = |sql: &str| {
        core.execute_sql(&ctx, sql)
            .map(|_| ())
            .map_err(|e| e.wire_code().to_string())
    };
    let accepted = [
        ("\"grp\"", ""),
        ("{from}.grp", ""),
        ("t.grp", " t"),
        ("grp, CASE WHEN id > 1 THEN grp ELSE 'z' END", ""),
        ("grp", " WHERE false OR true"),
    ];
    for (items, tail) in accepted {
        for (head, from) in sources {
            let good = statement(head, from, items, tail, "grp, id");
            assert_eq!(code(&good), Ok(()), "{good}");
            let broken = statement(head, from, items, tail, "id");
            assert_eq!(code(&broken), Err("42P10".to_string()), "{broken}");
        }
    }
    // 副問い合わせの述語は、表とビューでは受理し、`WITH` 主クエリでは受理しない。
    for tail in [
        " WHERE grp IN (SELECT grp FROM dw)",
        " WHERE EXISTS (SELECT id FROM dw)",
    ] {
        for (head, from) in sources {
            let (good_want, broken_want) = if head.is_empty() {
                (Ok(()), "42P10")
            } else {
                (Err("42601".to_string()), "42601")
            };
            let good = statement(head, from, "grp", tail, "grp, id");
            assert_eq!(code(&good), good_want, "{good}");
            let broken = statement(head, from, "grp", tail, "id");
            assert_eq!(code(&broken), Err(broken_want.to_string()), "{broken}");
        }
    }
    let rejected = [
        ("GRP", "", "42703", "42703"),
        ("grp, ID", "", "42703", "42703"),
        ("grp, current_schema", "", "42703", "42703"),
        // 裸の `current_user` は値（Issue #4609）。セッションを持たない入口には名前が無い。
        ("grp, current_user", "", "0A000", "42P10"),
        ("grp", " WHERE GRP = 'k'", "42703", "42703"),
        ("grp", " WHERE grp = current_user", "0A000", "42P10"),
        ("grp, current_date", "", "0A000", "42P10"),
        ("grp, CAST(id AS text)", "", "0A000", "42P10"),
    ];
    for (items, tail, good_code, broken_code) in rejected {
        for (head, from) in sources {
            let good = statement(head, from, items, tail, "grp, id");
            assert_eq!(code(&good), Err(good_code.to_string()), "{good}");
            let broken = statement(head, from, items, tail, "id");
            assert_eq!(code(&broken), Err(broken_code.to_string()), "{broken}");
        }
    }
    // `DISTINCT ON` を外した同じ形も、名前の解決は同じ。
    for sql in ["SELECT GRP FROM dv", "SELECT grp, current_schema FROM vn"] {
        assert_eq!(code(sql), Err("42703".to_string()), "{sql}");
    }
    assert_eq!(
        code("SELECT grp, current_user FROM dv"),
        Err("0A000".to_string())
    );
    // 列別名（ビュー・CTE・派生表）は別名が公開名で、元の列名は見えない。
    exec_ddl(
        &core,
        &ctx,
        "CREATE VIEW va (a, b) AS SELECT grp, owner FROM dv",
    );
    for (head, from) in [
        ("", "va"),
        ("WITH c (a, b) AS (SELECT grp, owner FROM dv) ", "c"),
        ("", "(SELECT grp, owner FROM dv) s (a, b)"),
    ] {
        let on = format!("{head}SELECT DISTINCT ON (a) a FROM {from}");
        let good = format!("{on} ORDER BY a, b");
        assert_eq!(code(&good), Ok(()), "{good}");
        for (tail, want) in [
            (" ORDER BY b", "42P10"),
            (" WHERE a = 'k' ORDER BY b", "42P10"),
            (" ORDER BY grp", "42703"),
            (" WHERE grp = 'k' ORDER BY b", "42703"),
        ] {
            let broken = format!("{on}{tail}");
            assert_eq!(code(&broken), Err(want.to_string()), "{broken}");
        }
    }
}

/// ON 式・`ORDER BY` 式の内側の裸の `true`・`false`・`null` は定数（投影・`WHERE` と同じ）で、
/// 先頭不一致は 42P10。同じ式に未知列があれば 42703。式の中の引用付き `"true"` は裸の語と
/// 区別できず定数扱い（PostgreSQL は列参照で 42703）。キー全体の `"true"` は列参照のまま。
// tracked: #4586
// intentional: docs/design/select-distinct-on.md
#[test]
fn constant_words_inside_keys_are_not_unknown_columns() {
    let (core, _g) = build("sql25-don-ctx-key-constants", &ROWS, None);
    let ctx = ctx_for("tenant-a", true);
    exec_ddl(&core, &ctx, "CREATE VIEW vn AS SELECT grp, id FROM dv");
    const CTE: &str = "WITH c AS (SELECT grp, id FROM dv) ";
    for (head, from) in [
        ("", "dv"),
        ("", "vn"),
        (CTE, "c"),
        ("", "(SELECT grp, id FROM dv) s"),
    ] {
        for word in ["true", "FALSE", "null", "\"true\""] {
            let key = |col: &str| format!("CASE WHEN {col} = 'k' THEN {word} ELSE {word} END");
            for (col, want) in [("grp", "42P10"), ("nope", "42703")] {
                let key = key(col);
                for sql in [
                    format!("{head}SELECT DISTINCT ON ({key}) grp FROM {from} ORDER BY id"),
                    format!("{head}SELECT DISTINCT ON (grp) grp FROM {from} ORDER BY {key}, grp"),
                ] {
                    assert_eq!(err_of(&core, &ctx, &sql).0, want, "{sql}");
                }
            }
        }
        let sql = format!("{head}SELECT DISTINCT ON (grp) grp FROM {from} ORDER BY \"true\", grp");
        assert_eq!(err_of(&core, &ctx, &sql).0, "42703", "{sql}");
    }
}

fn exec_ddl(core: &EngineCore, ctx: &PolicyContext, sql: &str) {
    let mut session = engine::sql::mode::SessionState::default();
    session.allow_ddl();
    core.execute_sql_in_session(ctx, &mut session, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// JOIN の式キーにも列キーと同じ権限の判定が掛かり、ルーチン・連番・設定を
/// 含むキーは副作用を残さず拒否する。
// intentional: docs/design/select-distinct-on.md
#[test]
fn join_expression_keys_keep_column_privileges_and_have_no_side_effects() {
    use engine::sql::mode::SessionState;
    use engine::sql::SqlOutcome;
    let path = unique_db_path("sql25-don-ctx-jpriv");
    let _g = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let ctx = ctx_for("tenant-a", true);
    let session = |role: u64| {
        let mut s = SessionState::default();
        s.bind_role_ids(role, role);
        assert!(s.bind_resolution_tenant("tenant-a"));
        s
    };
    let mut op = SessionState::default();
    op.allow_ddl();
    assert!(op.bind_resolution_tenant("tenant-a"));
    for sql in ["CREATE ROLE own", "CREATE ROLE r"] {
        core.execute_sql_in_session(&ctx, &mut op, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let mut owner = session(1);
    owner.allow_ddl();
    for sql in [
        "CREATE TABLE t1 (n INTEGER, a INTEGER, b TEXT)",
        "CREATE TABLE t2 (n INTEGER)",
        "CREATE SEQUENCE sq",
        "INSERT INTO t1 (n, a, b) VALUES (1, 1, 'x') USING OPERATION_ID 'op-p1'",
        "INSERT INTO t2 (n) VALUES (1) USING OPERATION_ID 'op-p2'",
        "GRANT SELECT (n, a) ON t1 TO r",
        "GRANT SELECT ON t2 TO r",
    ] {
        core.execute_sql_in_session(&ctx, &mut owner, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let mut r = session(2);
    let code_as_r = |r: &mut SessionState, sql: &str| {
        core.execute_sql_in_session(&ctx, r, sql)
            .map(|_| ())
            .map_err(|e| (e.wire_code().to_string(), e.to_string()))
    };
    let from = "FROM t1 x JOIN t2 y ON x.n = y.n";
    // JOIN は表単位の `SELECT` を要するため、列単位の付与だけでは列キーも式キーも同じ拒否。
    let column = code_as_r(&mut r, &format!("SELECT DISTINCT ON (x.a) x.a {from}"));
    assert_eq!(column.as_ref().err().map(|e| e.0.as_str()), Some("42501"));
    for key in ["x.b || 'q'", "coalesce(x.b, 'q')", "x.a + 1"] {
        let sql = format!("SELECT DISTINCT ON ({key}) x.a {from}");
        assert_eq!(code_as_r(&mut r, &sql), column, "{sql}");
    }
    // `GROUP BY` 併用でも同じ表単位の拒否（`x.b` はグループキーでもあり、
    // 集計の引数・式キー側の判定は切り分けない）。
    for key in ["count(x.b)", "max(x.b)", "upper(x.b)"] {
        let sql = format!("SELECT DISTINCT ON ({key}) x.a {from} GROUP BY x.a, x.b");
        assert_eq!(code_as_r(&mut r, &sql), column, "{sql}");
    }
    core.execute_sql_in_session(&ctx, &mut owner, "GRANT SELECT ON t1 TO r")
        .expect("grant");
    assert_eq!(
        code_as_r(
            &mut r,
            &format!("SELECT DISTINCT ON (x.b || 'q') x.a {from}")
        ),
        Ok(())
    );
    // 引用付きの列 `"true"` を含むキーも、列単位の権限判定を通る（列の付与が無ければ `42501`）。
    for sql in [
        "CREATE TABLE t3 (n INTEGER, \"true\" TEXT)",
        "INSERT INTO t3 (n, \"true\") VALUES (1, 'x') USING OPERATION_ID 'op-p3'",
        "GRANT SELECT (n) ON t3 TO r",
    ] {
        core.execute_sql_in_session(&ctx, &mut owner, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    for sql in [
        "SELECT DISTINCT ON (\"true\") n FROM t3",
        "SELECT DISTINCT ON (\"true\" || 'q') n FROM t3",
        "SELECT DISTINCT ON (n) n FROM t3 ORDER BY n, \"true\"",
    ] {
        let got = code_as_r(&mut r, sql).expect_err(sql);
        assert_eq!(got.0, "42501", "{sql}: {}", got.1);
    }
    // 入れ子の文脈でも、引用付きの列は列権限の対象から漏れない。付与後に同じ文が通ることも確かめる。
    let nested = [
        r#"SELECT n FROM (SELECT DISTINCT ON ("true") n FROM t3) s"#,
        r#"SELECT y.n, s.n FROM t2 y, LATERAL (SELECT DISTINCT ON ("true") n FROM t3 WHERE t3.n <= y.n) s"#,
        r#"SELECT y.n, s.n FROM t2 y, LATERAL (SELECT DISTINCT ON (n) n FROM t3 WHERE t3.n <= y.n ORDER BY n, "true") s"#,
        r#"WITH c AS (SELECT n, "true" FROM t3) SELECT DISTINCT ON ("true") n FROM c"#,
        r#"WITH RECURSIVE c AS (SELECT n FROM t2) SELECT DISTINCT ON (("true")) x.n FROM t3 x JOIN c ON x.n = c.n"#,
        r#"SELECT DISTINCT ON ("true") "true", count(*) FROM t3 GROUP BY "true""#,
    ];
    for sql in nested {
        let got = code_as_r(&mut r, sql).expect_err(sql);
        assert_eq!(got.0, "42501", "{sql}: {}", got.1);
    }
    core.execute_sql_in_session(&ctx, &mut owner, "GRANT SELECT ON t3 TO r")
        .expect("grant t3");
    for sql in nested {
        assert_eq!(code_as_r(&mut r, sql), Ok(()), "{sql}");
    }
    let show = |owner: &mut SessionState| {
        core.execute_sql_in_session(&ctx, owner, "SELECT current_setting('app.x', true)")
            .map(|o| format!("{o:?}"))
            .map_err(|e| e.wire_code().to_string())
    };
    let before = show(&mut owner);
    for key in [
        "nextval('sq')",
        "nextval('sq') + 1",
        "setval('sq', 100)",
        "coalesce(currval('sq'), 1)",
        "set_config('app.x', '1', false)",
    ] {
        for sql in [
            format!("SELECT DISTINCT ON ({key}) x.a {from}"),
            format!("SELECT DISTINCT ON (x.a) x.a {from} ORDER BY x.a, {key}"),
        ] {
            let got = code_as_r(&mut owner, &sql).expect_err(&sql);
            assert_eq!(got.0, "0A000", "{sql}: {}", got.1);
        }
    }
    assert_eq!(show(&mut owner), before);
    let next = core
        .execute_sql_in_session(&ctx, &mut owner, "SELECT nextval('sq')")
        .expect("nextval");
    let SqlOutcome::Query(next) = next else {
        panic!("expected rows: {next:?}");
    };
    assert_eq!(
        next.rows.first().map(|r| r.cells.clone()),
        Some(vec![Cell::SignedInteger(1)])
    );
}

/// 式キーの中の `true`／`false`／`NULL` はリテラルで、列参照にならない。
// intentional: docs/design/select-distinct-on.md
#[test]
fn join_expression_keys_read_boolean_and_null_words_as_literals() {
    let (core, _g) = build("sql25-don-ctx-jlit", &ROWS, None);
    let ctx = ctx_for("tenant-a", false);
    // 式に書けない位置の `NULL` は `0A000`（列 `NULL` の `42703` にしない）。
    let sql = format!("SELECT DISTINCT ON (a.id + NULL) a.grp, a.id, a.owner {J_BASE}");
    assert_eq!(err_of(&core, &ctx, &sql).0, "0A000", "{sql}");
    for key in ["(true)", "(false)", "(NULL)"] {
        let sql = format!("SELECT DISTINCT ON ({key}) a.grp, a.id, a.owner {J_BASE}");
        assert_eq!(err_of(&core, &ctx, &sql).0, "42601", "{sql}");
    }
}

/// 受理しない形の式キーは、固定文言の `0A000` にする。
// tracked: #4586
// intentional: docs/design/select-distinct-on.md
#[test]
fn join_expression_keys_rejected_forms_use_a_fixed_message() {
    let (core, _g) = build("sql25-don-ctx-jrej", &ROWS, None);
    let want = "feature not supported: SELECT DISTINCT ON over a JOIN does not support this key expression";
    each_viewer(|tenant, ap, ctx| {
        for key in [
            "a.id = 1",
            "a.grp IS NULL",
            "NOT a.id = 1",
            "a.id BETWEEN 1 AND 2",
            "a.grp LIKE 'k%'",
            "coalesce(a.id > 1, false)",
            "CASE WHEN a.grp THEN 1 ELSE 2 END",
        ] {
            let sql = format!("SELECT DISTINCT ON ({key}) a.grp, a.id, a.owner {J_BASE}");
            let got = err_of(&core, ctx, &sql);
            assert_eq!(
                (got.0.as_str(), got.1.as_str()),
                ("0A000", want),
                "{tenant} {ap} {sql}"
            );
        }
    });
}

/// 式内参照を持たない列型の拒否は、合成列名ではなく利用者の列名を出す。
// intentional: docs/design/select-distinct-on.md
#[test]
fn join_expression_key_errors_name_the_user_column() {
    let path = unique_db_path("sql25-don-ctx-jtypes");
    let _guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let mood = storage
        .create_enum_type("mood", vec!["happy".to_string(), "sad".to_string()])
        .expect("create enum type");
    for table in ["t1", "t2"] {
        storage
            .create_table(&TableSchema::new(
                table,
                vec![
                    ColumnDef::new("embedding", ColumnType::Vector(DIM as u32), false),
                    ColumnDef::new("n", ColumnType::Integer, true),
                    ColumnDef::new("e", ColumnType::Enum(mood.clone()), true),
                    ColumnDef::new(
                        "nu",
                        ColumnType::Numeric {
                            precision: 5,
                            scale: 2,
                        },
                        true,
                    ),
                    ColumnDef::new("bt", ColumnType::Bit(3), true),
                    ColumnDef::new("b", ColumnType::Boolean, true),
                ],
            ))
            .expect("create table");
    }
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    each_viewer(|tenant, ap, ctx| {
        for (key, column) in [
            ("upper(a.e)", "e"),
            ("a.nu + 1", "nu"),
            ("a.bt::text", "bt"),
        ] {
            let sql = format!(
                "SELECT DISTINCT ON ({key}) a.n FROM t1 a JOIN t2 c ON a.n = c.n ORDER BY {key}"
            );
            let got = err_of(&core, ctx, &sql);
            assert_eq!(got.0, "22000", "{tenant} {ap} {sql}");
            assert!(
                got.1.contains(&format!("column {column:?} cannot be used")),
                "{tenant} {ap} {sql}: {}",
                got.1
            );
            assert!(
                !got.1.contains("joinkey"),
                "{tenant} {ap} {sql}: message leaks a synthetic name"
            );
        }
        // 単一表の同じ式も同じ応答。
        for (key, column) in [("upper(e)", "e"), ("nu + 1", "nu"), ("bt::text", "bt")] {
            let sql = format!("SELECT DISTINCT ON ({key}) n FROM t1");
            let got = err_of(&core, ctx, &sql);
            assert_eq!(got.0, "22000", "{tenant} {ap} {sql}");
            assert!(
                got.1.contains(&format!("column {column:?} cannot be used")),
                "{tenant} {ap} {sql}: {}",
                got.1
            );
        }
        // 真偽リテラル・`NULL` を含むキーは、列 `false`・`NULL` の `42703` にしない。
        for (key, code, message) in [
            (
                "coalesce(a.b, false)",
                "22000",
                "invalid input: column \"b\" cannot be used in an expression (BOOLEAN columns are not supported)",
            ),
            (
                "a.n + NULL",
                "0A000",
                "feature not supported: NULL is only allowed as a CASE/COALESCE/NULLIF operand",
            ),
            (
                "CASE WHEN a.b THEN true ELSE false END",
                "0A000",
                "feature not supported: SELECT DISTINCT ON over a JOIN does not support this key expression",
            ),
        ] {
            let sql = format!("SELECT DISTINCT ON ({key}) a.n FROM t1 a JOIN t2 c ON a.n = c.n");
            let got = err_of(&core, ctx, &sql);
            assert_eq!(
                (got.0.as_str(), got.1.as_str()),
                (code, message),
                "{tenant} {ap} {sql}"
            );
        }
        // 構文誤りは `42601` のまま。
        for sql in [
            "SELECT DISTINCT ON () a.n FROM t1 a JOIN t2 c ON a.n = c.n",
            "SELECT DISTINCT ON (a.n,) a.n FROM t1 a JOIN t2 c ON a.n = c.n",
            "SELECT DISTINCT ON (a.n +) a.n FROM t1 a JOIN t2 c ON a.n = c.n",
            "SELECT DISTINCT ON (a.n) a.n FROM t1 a JOIN t2 c ON a.n = c.n ORDER BY a.n,",
            "SELECT DISTINCT ON (a.n) a.n FROM t1 a JOIN t2 c ON a.n = c.n ORDER BY a.n, a.n +",
        ] {
            assert_eq!(err_of(&core, ctx, sql).0, "42601", "{tenant} {ap} {sql}");
        }
    });
}

/// 列名が `true`・`null`・`false`・`current_date` の表 `qk` と、それらを持たない表 `qn`。
fn build_keyword_columns(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let columns = |extra: &[(&str, ColumnType)]| {
        let mut v = vec![
            ColumnDef::new("embedding", ColumnType::Vector(DIM as u32), false),
            ColumnDef::new("n", ColumnType::Integer, false),
        ];
        v.extend(
            extra
                .iter()
                .map(|(name, ty)| ColumnDef::new(*name, ty.clone(), false)),
        );
        v
    };
    let words = [
        ("true", ColumnType::Text),
        ("null", ColumnType::Text),
        ("false", ColumnType::Boolean),
        ("current_date", ColumnType::Text),
    ];
    storage
        .create_table(&TableSchema::new("qk", columns(&words)))
        .expect("create qk");
    storage
        .create_table(&TableSchema::new("qn", columns(&[])))
        .expect("create qn");
    for (tenant_no, tenant) in TENANTS.iter().enumerate() {
        let ctx = ctx_for(tenant, true);
        // 公開行は `tenant-a` が持つ 3 行だけ。他テナントは private 行を持つ。
        let (vis, base) = if tenant_no == 0 {
            (Visibility::Public, 0)
        } else {
            (Visibility::Private, 10 * tenant_no as i32)
        };
        for i in 1..=3i32 {
            let n = base + i;
            let vector = Value::Vector(vec![0.0f32; DIM]);
            for (table, values) in [
                (
                    "qk",
                    vec![
                        vector.clone(),
                        Value::Integer(n),
                        Value::Text(format!("t{n:02}")),
                        Value::Text(format!("n{n:02}")),
                        Value::Bool(i > 1),
                        Value::Text(format!("c{n:02}")),
                    ],
                ),
                ("qn", vec![vector.clone(), Value::Integer(n)]),
            ] {
                engine::tenant::insert_typed_row(
                    &storage,
                    table,
                    &ctx,
                    n as u64,
                    vis,
                    &values,
                    &engine::recovery::required_op_id::OperationId::parse(&format!(
                        "op-{table}-{n}"
                    ))
                    .expect("valid operation_id"),
                )
                .expect("insert row");
            }
        }
    }
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        guard,
    )
}

/// 1 列目（整数 `n`）の並び。
fn ns(core: &EngineCore, ctx: &PolicyContext, sql: &str) -> Vec<i64> {
    core.execute_sql(ctx, sql)
        .unwrap_or_else(|e| panic!("{sql}: {} {e}", e.wire_code()))
        .rows
        .iter()
        .map(|r| match &r.cells[0] {
            Cell::SignedInteger(n) => *n,
            o => panic!("n: {o:?}"),
        })
        .collect()
}

/// 式キーの中の引用付き `"true"`・`"null"` は列参照で、単一表の同じキーと結果が一致する
/// （ON キー・`ORDER BY`・`WITH` 主クエリ・派生表と LATERAL を入力にする JOIN）。
#[test]
fn quoted_keyword_columns_in_distinct_on_keys_match_single_table() {
    let (core, _g) = build_keyword_columns("sql25-don-ctx-jquoted");
    let ctx = ctx_for("tenant-a", false);
    for key in [
        r#"("true" || 'x')"#,
        r#"("null" || 'x')"#,
        r#"(("true"))"#,
        r#"(("null"))"#,
        r#""true" || "null""#,
        r#"coalesce("null", 'z')"#,
        r#"CASE WHEN n > 0 THEN "null" ELSE 'z' END"#,
        r#""current_date""#,
    ] {
        // JOIN 側は `n` が両表にあるため修飾する。
        let join_key = key.replace("WHEN n", "WHEN a.n");
        // 単一表の走査の `ORDER BY` は演算子式を受理しないため、キー順（昇順）だけを比べる。
        let single = format!("SELECT DISTINCT ON ({key}) n FROM qk");
        assert_eq!(ns(&core, &ctx, &single), vec![1, 2, 3], "{single}");
        for (dir, want) in [("ASC", vec![1, 2, 3]), ("DESC", vec![3, 2, 1])] {
            for sql in [
                format!(
                    "SELECT DISTINCT ON ({join_key}) a.n FROM qk a JOIN qn b ON a.n = b.n \
                     ORDER BY {join_key} {dir}"
                ),
                format!(
                    "WITH c AS (SELECT n FROM qn) SELECT DISTINCT ON ({join_key}) a.n \
                     FROM qk a JOIN c ON a.n = c.n ORDER BY {join_key} {dir}"
                ),
                format!(
                    "SELECT DISTINCT ON ({join_key}) a.n FROM qk a JOIN (SELECT n FROM qn) t \
                     ON a.n = t.n ORDER BY {join_key} {dir}"
                ),
                format!(
                    "SELECT DISTINCT ON ({join_key}) a.n FROM qk a, \
                     LATERAL (SELECT n FROM qn WHERE qn.n = a.n) s ORDER BY {join_key} {dir}"
                ),
            ] {
                assert_eq!(ns(&core, &ctx, &sql), want, "{sql}");
            }
        }
    }
}

/// 引用付きの列と裸のリテラルは別の式で、`BOOLEAN` の列 `"false"` は単一表と同じ `22000`。
/// 同じ名前の列が両表にあれば曖昧参照 `42702`。
#[test]
fn quoted_keyword_columns_are_not_literals_in_distinct_on_keys() {
    let (core, _g) = build_keyword_columns("sql25-don-ctx-jquoted-err");
    let from = "FROM qk a JOIN qn b ON a.n = b.n";
    each_viewer(|tenant, ap, ctx| {
        for (key, order) in [
            (r#""true" || 'x'"#, "true || 'x'"),
            ("true || 'x'", r#""true" || 'x'"#),
        ] {
            let sql = format!("SELECT DISTINCT ON ({key}) a.n {from} ORDER BY {order}");
            assert_eq!(err_of(&core, ctx, &sql).0, "42P10", "{tenant} {ap} {sql}");
        }
        let case = r#"CASE WHEN n > 0 THEN "false" ELSE true END"#;
        let single = err_of(
            &core,
            ctx,
            &format!("SELECT DISTINCT ON ({case}) n FROM qk"),
        );
        assert_eq!(single.0, "22000", "{tenant} {ap}");
        let join = err_of(
            &core,
            ctx,
            &format!(
                "SELECT DISTINCT ON ({}) a.n {from}",
                case.replace("WHEN n", "WHEN a.n")
            ),
        );
        assert_eq!(join, single, "{tenant} {ap}");
        for key in [r#""true" || 'x'"#, r#"("null")"#] {
            let sql = format!("SELECT DISTINCT ON ({key}) a.n FROM qk a JOIN qk b ON a.n = b.n");
            assert_eq!(err_of(&core, ctx, &sql).0, "42702", "{tenant} {ap} {sql}");
        }
    });
}

/// 引用なしの `CURRENT_DATE`・`CURRENT_TIMESTAMP` だけのキーは、単一表と同じく文で 1 つの値になる。
#[test]
fn join_bare_value_function_keys_match_single_table() {
    let (core, _g) = build_keyword_columns("sql25-don-ctx-jnow");
    let ctx = ctx_for("tenant-a", false);
    let from = "FROM qk a JOIN qn b ON a.n = b.n";
    // 現在時刻の関数はセッションの入口だけが受理する。
    let session_ns = |sql: &str| {
        let mut s = engine::sql::mode::SessionState::default();
        match core.execute_sql_in_session(&ctx, &mut s, sql) {
            Ok(engine::sql::SqlOutcome::Query(q)) => Ok(q
                .rows
                .iter()
                .map(|r| r.cells[0].clone())
                .collect::<Vec<_>>()),
            Ok(o) => panic!("{sql}: {o:?}"),
            Err(e) => Err(e.wire_code().to_string()),
        }
    };
    for key in ["CURRENT_DATE", "CURRENT_TIMESTAMP", "current_timestamp(3)"] {
        for sql in [
            format!("SELECT DISTINCT ON ({key}) n FROM qk ORDER BY {key}, n DESC"),
            format!("SELECT DISTINCT ON ({key}) a.n {from} ORDER BY {key}, a.n DESC"),
        ] {
            assert_eq!(session_ns(&sql), Ok(vec![Cell::SignedInteger(3)]), "{sql}");
        }
        let mismatch = format!("SELECT DISTINCT ON ({key}) a.n {from} ORDER BY a.n");
        assert_eq!(
            session_ns(&mismatch),
            Err("42P10".to_string()),
            "{mismatch}"
        );
    }
}

/// 引用付きの列をキーにする形は、LATERAL の内側・`WITH RECURSIVE` の主クエリ・派生表・`GROUP BY`
/// 併用でも列参照になる（LATERAL の内側の裸の `"true"`・`"null"` は参照列の収集に数える）。
#[test]
fn quoted_keyword_columns_as_keys_work_in_nested_contexts() {
    let (core, _g) = build_keyword_columns("sql25-don-ctx-jquoted-nest");
    let ctx = ctx_for("tenant-a", false);
    let pairs = |sql: &str| -> Vec<(i64, i64)> {
        core.execute_sql(&ctx, sql)
            .unwrap_or_else(|e| panic!("{sql}: {} {e}", e.wire_code()))
            .rows
            .iter()
            .map(|r| match (&r.cells[0], &r.cells[1]) {
                (Cell::SignedInteger(a), Cell::SignedInteger(b)) => (*a, *b),
                o => panic!("{sql}: {o:?}"),
            })
            .collect()
    };
    let want = vec![(1, 1), (2, 1), (2, 2), (3, 1), (3, 2), (3, 3)];
    for key in [r#""true""#, r#""null""#, r#"coalesce("null", 'z')"#] {
        let sql = format!(
            "SELECT b.n, x.n FROM qn b, LATERAL (SELECT DISTINCT ON ({key}) n FROM qk \
             WHERE qk.n <= b.n) x"
        );
        let mut got = pairs(&sql);
        got.sort_unstable();
        assert_eq!(got, want, "{sql}");
        let derived = format!("SELECT n FROM (SELECT DISTINCT ON ({key}) n FROM qk) t");
        assert_eq!(ns(&core, &ctx, &derived), vec![1, 2, 3], "{derived}");
    }
    for key in [r#"("true" || 'x')"#, r#"(("true"))"#] {
        let sql = format!(
            "WITH RECURSIVE c AS (SELECT n FROM qn) SELECT DISTINCT ON ({key}) a.n \
             FROM qk a JOIN c ON a.n = c.n"
        );
        assert_eq!(ns(&core, &ctx, &sql), vec![1, 2, 3], "{sql}");
    }
    let grouped =
        r#"SELECT DISTINCT ON (coalesce("null", 'z')) "null", count(*) FROM qk GROUP BY "null""#;
    let rows = core.execute_sql(&ctx, grouped).expect("grouped").rows;
    assert_eq!(rows.len(), 3, "{grouped}");
}

/// CTE の本文の中の `coalesce("null", ...)` は `NULL` リテラルとして読み、1 行に潰れる
/// （PostgreSQL は列参照で 3 行。変更前からの挙動）。
// tracked: #4586
// intentional: docs/design/select-distinct-on.md
#[test]
fn quoted_null_in_cte_body_keys_is_still_read_as_null() {
    let (core, _g) = build_keyword_columns("sql25-don-ctx-jquoted-cte");
    let ctx = ctx_for("tenant-a", false);
    let sql = r#"WITH c AS (SELECT DISTINCT ON (coalesce("null", 'z')) n FROM qk) SELECT n FROM c"#;
    assert_eq!(ns(&core, &ctx, sql), vec![1], "{sql}");
}

/// JOIN の `ORDER BY` 末尾のキーの判定は、後続の `OFFSET`・`FETCH`・`LIMIT`・向きの語に
/// 左右されない。括弧つきの真偽・`NULL` の定数キーは単一表と同じ `42601`、
/// 裸の 1 語は単一表の列キーと同じ応答（列の経路。PostgreSQL は `42601`）、括弧で囲んだ
/// 引用付きの列は、括弧の無い単一表の列キーと同じ行を返す（単一表は括弧つきの `ORDER BY` キーを
/// 受理しない）。
// tracked: #4586
// intentional: docs/design/select-distinct-on.md
#[test]
fn join_order_key_judgement_ignores_trailing_clauses() {
    let (core, _g) = build_keyword_columns("sql25-don-ctx-jtail");
    let ctx = ctx_for("tenant-a", false);
    let run = |sql: &str| -> Result<Vec<i64>, String> {
        core.execute_sql(&ctx, sql)
            .map(|q| {
                q.rows
                    .iter()
                    .map(|r| match &r.cells[0] {
                        Cell::SignedInteger(n) => *n,
                        o => panic!("{sql}: {o:?}"),
                    })
                    .collect()
            })
            .map_err(|e| e.wire_code().to_string())
    };
    // (JOIN に書くキー, 単一表に書くキー)。
    let keys = [
        ("(true)", "(true)"),
        ("(false)", "(false)"),
        ("(null)", "(null)"),
        ("((TRUE))", "((TRUE))"),
        ("((null))", "((null))"),
        ("true", "true"),
        ("false", "false"),
        ("null", "null"),
        (r#"("true")"#, r#""true""#),
        (r#"(("false"))"#, r#""false""#),
        (r#"("null")"#, r#""null""#),
        (r#""true""#, r#""true""#),
    ];
    let tails = [
        "",
        " OFFSET 1",
        " OFFSET 1 ROWS",
        " FETCH FIRST 1 ROWS ONLY",
        " FETCH NEXT ROW ONLY",
        " OFFSET 1 ROWS FETCH NEXT 1 ROWS ONLY",
        " LIMIT 1",
        " LIMIT 1 OFFSET 1",
        " OFFSET 1 LIMIT 1",
        " DESC",
        " DESC NULLS LAST",
        " DESC NULLS LAST OFFSET 1",
        " ASC NULLS FIRST FETCH FIRST 2 ROWS ONLY",
    ];
    let mut wrong = Vec::new();
    for (key, single_key) in keys {
        for tail in tails {
            let single = run(&format!(
                "SELECT DISTINCT ON (a.n) a.n FROM qk a ORDER BY a.n, {single_key}{tail}"
            ));
            let order = format!("ORDER BY a.n, {key}{tail}");
            let join = run(&format!(
                "SELECT DISTINCT ON (a.n) a.n FROM qk a JOIN qn b ON a.n = b.n {order}"
            ));
            // 裸の 1 語は列キーの経路（単一表と同じ）。括弧つきの定数だけが式の経路を通る。
            let constant = single_key.starts_with('(');
            if join != single || (constant && join != Err("42601".to_string())) {
                wrong.push(format!("{order}: single={single:?} join={join:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // 後続の句が誤っていても、式キーの前段の判定に混ざらない（列キーと同じ応答）。
    let from = "FROM qk a JOIN qn b ON a.n = b.n ORDER BY a.n,";
    for tail in [
        " OFFSET (SELECT 1)",
        " OFFSET (count(1))",
        " OFFSET 1 USING OPERATION_ID 'x'",
    ] {
        let sql = |key: &str| format!("SELECT DISTINCT ON (a.n) a.n {from} {key}{tail}");
        let want = run(&sql("a.n"));
        assert!(want.is_err(), "{tail}: {want:?}");
        assert_eq!(run(&sql("a.n + 0")), want, "{tail}");
    }
}

/// 句の始まりと同じ綴りの列（`offset`・`fetch`）は、式キーの中では列参照のまま読む。
#[test]
fn join_expression_keys_read_offset_and_fetch_columns() {
    use engine::sql::mode::SessionState;
    let path = unique_db_path("sql25-don-ctx-joffset");
    let _g = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let ctx = ctx_for("tenant-a", true);
    let mut s = SessionState::default();
    s.allow_ddl();
    for sql in [
        "CREATE TABLE qo (n INTEGER, offset INTEGER, fetch INTEGER)",
        "CREATE TABLE qm (n INTEGER)",
        "INSERT INTO qo (n, offset, fetch) VALUES (1, 30, 1) USING OPERATION_ID 'op-o1'",
        "INSERT INTO qo (n, offset, fetch) VALUES (2, 20, 2) USING OPERATION_ID 'op-o2'",
        "INSERT INTO qo (n, offset, fetch) VALUES (3, 10, 3) USING OPERATION_ID 'op-o3'",
        "INSERT INTO qm (n) VALUES (1) USING OPERATION_ID 'op-m1'",
        "INSERT INTO qm (n) VALUES (2) USING OPERATION_ID 'op-m2'",
        "INSERT INTO qm (n) VALUES (3) USING OPERATION_ID 'op-m3'",
    ] {
        core.execute_sql_in_session(&ctx, &mut s, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let from = "FROM qo a JOIN qm b ON a.n = b.n";
    for (key, tail, want) in [
        ("offset + 0", "", vec![3, 2, 1]),
        ("offset + 0", " OFFSET 1", vec![2, 1]),
        ("(offset)", " OFFSET 1", vec![2, 1]),
        ("0 + offset", " OFFSET 2", vec![1]),
        ("offset - 1", "", vec![3, 2, 1]),
        ("fetch + 0", " FETCH FIRST 1 ROWS ONLY", vec![1]),
        (
            "CASE WHEN offset > 15 THEN 1 ELSE 0 END",
            " LIMIT 1",
            vec![3],
        ),
    ] {
        let sql = format!("SELECT DISTINCT ON ({key}) a.n {from} ORDER BY {key}{tail}");
        assert_eq!(ns(&core, &ctx, &sql), want, "{sql}");
    }
}

const JG_FROM: &str = "FROM dv a JOIN dw b ON a.id = b.id";

/// 可視行を結合した `(grp, owner)` グループ → (結合行数, `a.id` の合計)。
fn join_groups(
    viewer: &str,
    allow_private: bool,
) -> std::collections::BTreeMap<(bool, Option<&'static str>, &'static str), (u64, u64)> {
    let ids = visible_ids(&ROWS, viewer, allow_private);
    let mut groups: std::collections::BTreeMap<_, (u64, u64)> = Default::default();
    for (t, id, _, g) in visible(&ROWS, viewer, allow_private) {
        let n = ids.iter().filter(|i| **i == id).count() as u64;
        if n > 0 {
            let e = groups.entry((g.is_none(), g, t)).or_default();
            e.0 += n;
            e.1 += n * id;
        }
    }
    groups
}

/// JOIN の `GROUP BY` 併用の集計キー: 出力に無い集計でも並べ替えと重複排除に使え、結果列には出ない。
#[test]
fn join_group_by_aggregate_keys_match_oracle() {
    let (core, _g) = build("sql25-don-ctx-jg-agg", &ROWS, None);
    each_viewer(|tenant, ap, ctx| {
        let groups: Vec<_> = join_groups(tenant, ap).into_iter().collect();
        type Entry = ((bool, Option<&'static str>, &'static str), (u64, u64));
        // ON (grp) の代表を、集計値の昇順・降順で選ぶ。
        let pick = |value: fn(&Entry) -> u64, desc: bool| -> Vec<Vec<Cell>> {
            let mut all = groups.clone();
            all.sort_by(|x, y| {
                let ord = value(x).cmp(&value(y));
                let ord = if desc { ord.reverse() } else { ord };
                (x.0 .0, x.0 .1)
                    .cmp(&(y.0 .0, y.0 .1))
                    .then(ord)
                    .then(x.0 .2.cmp(y.0 .2))
            });
            all.dedup_by(|later, kept| later.0 .1 == kept.0 .1);
            all.iter()
                .map(|((_, g, t), _)| vec![text_or_null(*g), Cell::Text((*t).to_string())])
                .collect()
        };
        let by_count: fn(&Entry) -> u64 = |e| e.1 .0;
        let by_sum: fn(&Entry) -> u64 = |e| e.1 .1;
        for (key, value) in [("count(*)", by_count), ("sum(a.id)", by_sum)] {
            for (dir, desc) in [("ASC", false), ("DESC", true)] {
                let sql = format!(
                    "SELECT DISTINCT ON (a.grp) a.grp, a.owner {JG_FROM} \
                     GROUP BY a.grp, a.owner ORDER BY a.grp, {key} {dir}, a.owner"
                );
                let want = pick(value, desc);
                assert_eq!(cells_of(&core, ctx, &sql), want, "{tenant} {ap} {sql}");
                let page = format!("{sql} LIMIT 2 OFFSET 1");
                let paged: Vec<_> = want.iter().skip(1).take(2).cloned().collect();
                assert_eq!(cells_of(&core, ctx, &page), paged, "{tenant} {ap} {page}");
            }
        }
        // ON キーそのものが集計（出力に無い）: 件数の値ごとに、grp 昇順の先頭を残す。
        let mut by_grp: std::collections::BTreeMap<(bool, Option<&str>), u64> = Default::default();
        for ((null, g, _), (n, _)) in &groups {
            *by_grp.entry((*null, *g)).or_default() += n;
        }
        let mut firsts: std::collections::BTreeMap<u64, Option<&str>> = Default::default();
        for ((_, g), n) in &by_grp {
            firsts.entry(*n).or_insert(*g);
        }
        let want: Vec<Vec<Cell>> = firsts.values().map(|g| vec![text_or_null(*g)]).collect();
        let sql = format!(
            "SELECT DISTINCT ON (count(*)) a.grp {JG_FROM} GROUP BY a.grp ORDER BY count(*), a.grp"
        );
        assert_eq!(cells_of(&core, ctx, &sql), want, "{tenant} {ap} {sql}");
        // 出力にある集計は、別名・序数・呼び出しのどれで書いても同じキー。
        let want: Vec<Vec<Cell>> = firsts
            .iter()
            .map(|(n, g)| vec![text_or_null(*g), Cell::Integer(*n)])
            .collect();
        for order in ["n, a.grp", "2, 1", "count(*), 1"] {
            let sql = format!(
                "SELECT DISTINCT ON (count(*)) a.grp, count(*) AS n {JG_FROM} GROUP BY a.grp \
                 ORDER BY {order}"
            );
            assert_eq!(cells_of(&core, ctx, &sql), want, "{tenant} {ap} {sql}");
        }
    });
}

/// JOIN の `GROUP BY` 併用の式キー: `GROUP BY` キー列だけを読み、グループごとに評価する。
#[test]
fn join_group_by_expression_keys_match_oracle() {
    let (core, _g) = build("sql25-don-ctx-jg-expr", &ROWS, None);
    each_viewer(|tenant, ap, ctx| {
        let mut all: Vec<_> = join_groups(tenant, ap).into_keys().collect();
        // `upper(grp)` の昇順（NULL 末尾）・降順（NULL 先頭）。代表は owner 昇順の先頭。
        for (dir, desc) in [("ASC", false), ("DESC", true)] {
            all.sort_by(|x, y| {
                let ord = (x.0, x.1).cmp(&(y.0, y.1));
                let ord = if desc { ord.reverse() } else { ord };
                ord.then(x.2.cmp(y.2))
            });
            let mut reps = all.clone();
            reps.dedup_by(|later, kept| later.1 == kept.1);
            let want: Vec<Vec<Cell>> = reps
                .iter()
                .map(|(_, g, t)| vec![text_or_null(*g), Cell::Text((*t).to_string())])
                .collect();
            // 修飾の有無が違っても同じ式（`owner` は `dv` だけの列）。
            for on in [
                "upper(a.grp), upper(a.owner || a.owner)",
                "upper(a.grp), upper(owner || owner)",
            ] {
                let sql = format!(
                    "SELECT DISTINCT ON ({on}) a.grp, a.owner {JG_FROM} GROUP BY a.grp, a.owner \
                     ORDER BY upper(a.grp) {dir}, upper(a.owner || a.owner)"
                );
                let all_want: Vec<Vec<Cell>> = all
                    .iter()
                    .map(|(_, g, t)| vec![text_or_null(*g), Cell::Text((*t).to_string())])
                    .collect();
                assert_eq!(cells_of(&core, ctx, &sql), all_want, "{tenant} {ap} {sql}");
            }
            let sql = format!(
                "SELECT DISTINCT ON (upper(a.grp)) a.grp, a.owner {JG_FROM} \
                 GROUP BY a.grp, a.owner ORDER BY upper(a.grp) {dir}, a.owner"
            );
            assert_eq!(cells_of(&core, ctx, &sql), want, "{tenant} {ap} {sql}");
        }
    });
}

/// 式キーは可視行だけから作ったグループのうち `HAVING` を通ったものだけで評価する。
#[test]
fn join_group_by_expression_keys_are_evaluated_on_visible_kept_groups_only() {
    let (core, _g) = build("sql25-don-ctx-jg-eval", &ROWS, None);
    // id 4 は tenant-b の private 行だけ。
    let only_invisible =
        format!("SELECT DISTINCT ON (1 / (a.id - 4)) a.id {JG_FROM} GROUP BY a.id");
    each_viewer(|tenant, ap, ctx| {
        if tenant == "tenant-b" && ap {
            assert_eq!(err_of(&core, ctx, &only_invisible).0, "22012");
            return;
        }
        let public: Vec<Truth> = visible(&ROWS, tenant, ap);
        let (control, _c) = build("sql25-don-ctx-jg-eval-control", &public, None);
        assert_eq!(
            cells_of(&core, ctx, &only_invisible),
            cells_of(&control, ctx, &only_invisible),
            "{tenant} {ap}"
        );
    });
    // id 7 の結合行は 1 件で `HAVING` が落とす。
    let filtered = format!(
        "SELECT DISTINCT ON (1 / (a.id - 7)) a.id, count(*) AS n {JG_FROM} GROUP BY a.id \
         HAVING n > 1"
    );
    let unfiltered = format!("SELECT DISTINCT ON (1 / (a.id - 7)) a.id {JG_FROM} GROUP BY a.id");
    each_viewer(|tenant, ap, ctx| {
        assert!(!cells_of(&core, ctx, &filtered).is_empty(), "{tenant} {ap}");
        assert_eq!(err_of(&core, ctx, &unfiltered).0, "22012", "{tenant} {ap}");
        let limited = format!("{unfiltered} LIMIT 1");
        assert_eq!(err_of(&core, ctx, &limited).0, "22012", "{tenant} {ap}");
    });
}

/// 受理しない集計形・式は固定の SQLSTATE と文言で、テナントによらず同じ。
// 集計を含む式のキーは未対応。
// tracked: #4586
// intentional: docs/design/select-distinct-on.md
#[test]
fn join_group_by_key_rejections_are_identical_for_all_tenants() {
    let (core, _g) = build("sql25-don-ctx-jg-rej", &ROWS, None);
    let tail = format!("{JG_FROM} GROUP BY a.grp");
    let many = (0..32)
        .map(|i| format!("count(*) AS c{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut cases: Vec<(String, &str)> = Vec::new();
    for key in [
        "count(*) + 1",
        "sum(a.id + 1)",
        "count(DISTINCT a.owner)",
        "(count(*))",
        "count(*) FILTER (WHERE a.id > 1)",
        "count(*) OVER ()",
        "upper(max(a.owner))",
        "string_agg(a.owner, ',')",
        "string_agg(a.owner)",
        "nextval('s')",
        "no_such_fn(a.grp)",
        "set_config('a.b', 'c', false)",
        "(SELECT id FROM dv LIMIT 1)",
        "a.id * INTERVAL '1 day'",
    ] {
        let grouped = if key.starts_with("a.id") {
            format!("{JG_FROM} GROUP BY a.id")
        } else {
            tail.clone()
        };
        let select = if key.starts_with("a.id") {
            "a.id"
        } else {
            "a.grp"
        };
        cases.push((
            format!("SELECT DISTINCT ON ({key}) {select} {grouped}"),
            "0A000",
        ));
        cases.push((
            format!("SELECT DISTINCT ON ({select}) {select} {grouped} ORDER BY {select}, {key}"),
            "0A000",
        ));
    }
    cases.extend([
        (
            format!("SELECT DISTINCT ON (count(*) AS x) a.grp {tail}"),
            "0A000",
        ),
        (
            format!("SELECT DISTINCT ON (upper(a.owner)) a.grp {tail}"),
            "42803",
        ),
        (
            format!("SELECT DISTINCT ON (upper(a.nope)) a.grp {tail}"),
            "42703",
        ),
        (
            format!("SELECT DISTINCT ON (upper(z.grp)) a.grp {tail}"),
            "42P01",
        ),
        (
            format!("SELECT DISTINCT ON (upper(grp)) a.grp {tail}, b.grp"),
            "42702",
        ),
        (
            format!("SELECT DISTINCT ON (max(a.nope)) a.grp {tail}"),
            "42703",
        ),
        (
            format!("SELECT DISTINCT ON (upper(a.grp)) a.grp {tail} ORDER BY a.grp"),
            "42P10",
        ),
        (
            format!("SELECT DISTINCT ON (count(*)) a.grp {tail} ORDER BY a.grp"),
            "42P10",
        ),
        (
            format!("SELECT DISTINCT ON (sum(a.id)) a.grp, {many} {tail}"),
            "54000",
        ),
        (
            "WITH c AS (SELECT id, grp FROM dv) SELECT DISTINCT ON (max(c.id)) c.grp \
             FROM c JOIN dw b ON c.id = b.id GROUP BY c.grp"
                .to_string(),
            "0A000",
        ),
    ]);
    for (sql, expected) in &cases {
        let mut seen: Option<(String, String)> = None;
        each_viewer(|tenant, ap, ctx| {
            let got = err_of(&core, ctx, sql);
            assert_eq!(&got.0, expected, "{tenant} {ap} {sql} -> {}", got.1);
            for t in TENANTS {
                assert!(!got.1.contains(t), "{sql}: message leaks a tenant");
            }
            assert!(
                !got.1.contains('\0') && !got.1.contains("joinkey"),
                "{sql}: message leaks a synthetic name"
            );
            match &seen {
                None => seen = Some(got),
                Some(prev) => assert_eq!(prev, &got, "{tenant} {ap} {sql}: error differs"),
            }
        });
    }
    // 対照: 同じ集計は隠し項目を増やさないので、上限いっぱいでも通る。
    let reuse = format!("SELECT DISTINCT ON (count(*)) {many} {tail}");
    assert!(!cells_of(&core, &ctx_for("tenant-a", true), &reuse).is_empty());
    // CTE の行 id を読む式キーは通る。
    let cte = "WITH c AS (SELECT id, grp FROM dv) SELECT DISTINCT ON (c.id + 1) c.id \
               FROM c JOIN dw b ON c.id = b.id GROUP BY c.id";
    assert!(!cells_of(&core, &ctx_for("tenant-a", true), cte).is_empty());
}

/// 集計キー・式キーを持つ文も、他の入口では拒否のままで行・採番を残さない。
// intentional: docs/design/select-distinct-on.md
#[test]
fn join_group_by_keys_stay_rejected_in_other_entries_without_side_effects() {
    use engine::sql::mode::SessionState;
    let (core, _g) = build("sql25-don-ctx-jg-entries", &ROWS, None);
    let ctx = ctx_for("tenant-a", true);
    let exec = |sql: &str| {
        let mut session = SessionState::default();
        session.allow_ddl();
        core.execute_sql_in_session(&ctx, &mut session, sql)
    };
    exec("CREATE TABLE it (grp text)").expect("create insert target");
    exec("CREATE SEQUENCE sq").expect("create sequence");
    for key in ["count(*)", "upper(a.grp)"] {
        let good = format!(
            "SELECT DISTINCT ON ({key}) a.grp {JG_FROM} GROUP BY a.grp ORDER BY {key}, a.grp"
        );
        for sql in [
            format!("EXPLAIN {good}"),
            format!("CREATE VIEW vj AS {good}"),
            format!("DECLARE cj CURSOR FOR {good}"),
            format!("CREATE TABLE tj AS {good}"),
            format!("INSERT INTO it (grp) {good}"),
        ] {
            let err = exec(&sql).expect_err("must be rejected");
            assert_eq!(err.wire_code(), "0A000", "{sql}: {err}");
        }
    }
    // CTE 本文・派生表・集合演算の枝・サブクエリは、JOIN の集計本文を入力にできない一般の制限で
    // 拒否する（`DISTINCT ON` の無い同形も同じ）。派生表は JOIN 本文の形の固定の `0A000`。
    for key in ["count(*)", "upper(a.grp)"] {
        for distinct in [format!("DISTINCT ON ({key}) "), String::new()] {
            let body = format!("SELECT {distinct}a.grp {JG_FROM} GROUP BY a.grp");
            for sql in [
                format!("WITH c AS ({body}) SELECT * FROM c"),
                format!("SELECT * FROM ({body}) t"),
                format!("({body}) UNION ALL ({body})"),
                format!("SELECT grp FROM dv WHERE grp IN ({body})"),
            ] {
                let err = exec(&sql).expect_err("must be rejected");
                let code = if sql.starts_with("SELECT * FROM (") {
                    "0A000"
                } else {
                    "42601"
                };
                assert_eq!(err.wire_code(), code, "{sql}: {err}");
            }
        }
    }
    let seq = format!("SELECT DISTINCT ON (nextval('sq')) a.grp {JG_FROM} GROUP BY a.grp");
    assert_eq!(err_of(&core, &ctx, &seq).0, "0A000");
    assert!(cells_of(&core, &ctx, "SELECT grp FROM it").is_empty());
    let next = exec("SELECT nextval('sq')").expect("sequence value");
    assert!(
        matches!(&next, engine::sql::SqlOutcome::Query(r)
            if r.rows.len() == 1 && r.rows[0].cells == [Cell::SignedInteger(1)]),
        "rejected statements must not advance the sequence: {next:?}"
    );
}

/// 式キーが読まない `GROUP BY` キー列は、型を問わず式の評価に影響しない。
#[test]
fn join_group_by_expression_keys_ignore_unread_group_keys() {
    let path = unique_db_path("sql25-don-ctx-jg-unread");
    let _g = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let ctx = ctx_for("tenant-a", true);
    for sql in [
        "CREATE TYPE mood AS ENUM ('lo', 'hi')",
        "CREATE TABLE u1 (n INTEGER, b TEXT, f BOOLEAN, u UUID, e mood, d NUMERIC(8,2), \
         bin BYTEA, ts TIMESTAMPTZ, dt DATE, j JSONB, ar INTEGER[])",
        "CREATE TABLE u2 (n INTEGER)",
        "INSERT INTO u1 (n, b, f, u, e, d, bin, ts, dt, j, ar) VALUES (1, 'x', TRUE, \
         '00000000-0000-0000-0000-000000000001', 'hi', 1.50, '\\x01', \
         '2026-01-01 00:00:00+00', '2026-01-01', '{}', '{1}') \
         USING OPERATION_ID 'op-u1'",
        "INSERT INTO u2 (n) VALUES (1) USING OPERATION_ID 'op-u2'",
    ] {
        exec_ddl(&core, &ctx, sql);
    }
    let mut failed = Vec::new();
    for col in ["f", "u", "e", "d", "bin", "ts", "dt", "j", "ar"] {
        let sql = format!(
            "SELECT DISTINCT ON (upper(x.b)) x.b FROM u1 x JOIN u2 y ON x.n = y.n \
             GROUP BY x.b, x.{col}"
        );
        // グループキーにできない型は `DISTINCT ON` の無い同形も拒否する。
        let plain = format!("SELECT x.b FROM u1 x JOIN u2 y ON x.n = y.n GROUP BY x.b, x.{col}");
        if core.execute_sql(&ctx, &plain).is_err() {
            continue;
        }
        match core.execute_sql(&ctx, &sql) {
            Ok(r) => assert_eq!(r.rows.len(), 1, "{sql}"),
            Err(e) => failed.push(format!("{col}: {} {e}", e.wire_code())),
        }
    }
    assert!(failed.is_empty(), "{failed:?}");
}

/// `BIGINT` に収まらない行 `id` のグループキーは、式が読まない限りエラーにしない。
#[test]
fn join_group_by_expression_keys_ignore_unread_oversized_ids() {
    let big = i64::MAX as u64 + 5;
    let rows: [Truth; 1] = [("tenant-a", big, Visibility::Public, Some("k"))];
    let (core, _g) = build("sql25-don-ctx-jg-bigid", &rows, None);
    let ctx = ctx_for("tenant-a", true);
    let sql = format!("SELECT DISTINCT ON (upper(a.grp)) a.grp {JG_FROM} GROUP BY a.grp, a.id");
    assert_eq!(
        cells_of(&core, &ctx, &sql),
        vec![vec![text_or_null(Some("k"))]]
    );
    let read = format!("SELECT DISTINCT ON (a.id + 1) a.id {JG_FROM} GROUP BY a.id");
    assert_eq!(err_of(&core, &ctx, &read).0, "22003");
}
