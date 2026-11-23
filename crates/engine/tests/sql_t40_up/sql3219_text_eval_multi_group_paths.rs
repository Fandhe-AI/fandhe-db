//! 多グループの検索語（`alpha or beta` 等）で `HYBRID(...)`／`hybrid_rrf(...)` を SQL 経由で流し、
//! 結果が「旧 BTreeMap 累積を再現したオラクル」とビット一致することの結合テスト
//! （Issue #3587・親 #3218・#3219。SEARCH-12・RLS-8 のポインタ。PR #3537 の `sql3220_dense_id_check_paths`
//! の比較形に倣う）。
//!
//! ## 本テストが固定するもの・しないもの
//!
//! - 固定するもの: 行数・行順・id・`row.score` と `hybrid_score()` の `to_bits`・`hybrid_dense_rank()`・
//!   `hybrid_sparse_rank()`・列メタ。多グループの累積（`sparse::text_eval::score_text_query_within` の
//!   `doc_idx` 昇順 run の 2 ポインタマージ加算）が、疎側の順位・同点群（GroupEnd）・RRF score を通して
//!   観測できる範囲で、旧方式（BTreeMap への入力順加算）と一致すること。
//! - 固定しないもの: BM25 の値そのもののビット。SQL のどの投影にも BM25 値は出ず、順位と同点群を
//!   通してしか見えない。BM25 のビット一致は単体テスト `sparse_text_eval_accumulation_matches_per_group_oracle`
//!   が固定している。2 グループの加算 `a + b` は可換なので、加算順の感度は 3 グループ以上の形が担う。
//!
//! ## オラクル
//!
//! 公開 API だけで組む。alice の可視行を id 昇順に並べた位置をスロット（`DocId`、`sql/exec.rs` の疎コーパスと
//! 同じ。NULL 本文の行もスロットを消費するが疎コーパスには入らない）とし、各グループを単独に評価して
//! `BTreeMap` へ入力順に加算し、`engine::hybrid::rrf_fuse` で融合する。融合段は #3219 の変更対象外で従来から
//! 共通の公開 API。全行の埋め込みを同一にして密側の距離を同点（GroupEnd 順位 = 可視行数）にし、
//! 結果の順序を疎側の順位だけで決める。可視行は既定の窓（200）より十分少なく 1 ラウンドで確定する。

use std::collections::{BTreeMap, BTreeSet};

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::hybrid::{rrf_fuse, RrfConfig};
use engine::kernel::{CandidateHit, CpuScalarProvider};
use engine::policy::PolicyContext;
use engine::recovery::required_op_id::OperationId;
use engine::row_codec::Value;
use engine::sparse::{Bm25Params, DocId, ScoredDoc, SparseIndex};
use engine::sql::exec::{Cell, QueryResult};
use engine::storage::{Storage, Visibility};
use engine::text_query_limits::TextQueryLimits;

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

type AliceRows<'a> = &'a [(u64, Option<&'a str>)];

/// alice の行（id 昇順）。`None` は本文 NULL。語は固定のダミー語のみ。
/// - 10: 3 グループ（alpha/beta/gamma）すべてに当たる。
/// - 20・30: 語順だけが違う完全同点の対。
/// - 40: 本文 NULL（スロットを消費するが疎コーパスに入らない）。
/// - 60: 前方一致 `alp*` の対象（`alpha` 自体には当たらない）。
/// - 120: `alpha` だけに当たる最大スロット（acc／run 末尾のアーム用）。
const ALICE: &[(u64, Option<&str>)] = &[
    (10, Some("alpha beta gamma")),
    (20, Some("alpha beta")),
    (30, Some("beta alpha")),
    (40, None),
    (50, Some("gamma delta delta")),
    (60, Some("alphabet soup gamma")),
    (70, Some("beta gamma beta")),
    (80, Some("alpha alpha alpha filler words here")),
    (90, Some("unrelated filler text")),
    (100, Some("alpha beta gamma delta")),
    (110, Some("gamma")),
    (120, Some("alpha")),
];

/// 他テナント（bob）の行。alice の id と重ならない。統計（N・df・avgdl）に混入すれば alice の疎順位が
/// 変わるよう `alpha` を高頻度にする。全行 Private（Public は他テナントからも正当に見えるため、境界の検証にならない。alice の行も Private にして bob 側の対称確認を成立させる）。
const BOB: &[(u64, &str, Visibility)] = &[
    (1001, "alpha alpha alpha alpha", Visibility::Private),
    (1002, "alpha alpha alpha", Visibility::Private),
    (1003, "alpha alpha beta", Visibility::Private),
    (1004, "alpha alpha", Visibility::Private),
    (1005, "alpha alpha gamma", Visibility::Private),
    (1006, "alpha beta gamma", Visibility::Private),
    (1007, "alpha", Visibility::Private),
    (1008, "alpha alpha alpha", Visibility::Private),
];

/// 加算順感度用の専用 fixture の本文を作る。文書長 9 で alpha・beta・gamma の tf が各 1 以上の全 3 つ組
/// （28 文書）。全文書が 3 語すべてを含み文書長も同じなので df・dl が等しく、各グループの BM25 は tf だけで
/// 決まる同一関数になる。tf の順列違いは数学的には同点だが、浮動小数の加算は結合的でないため、グループの
/// 加算順で和の最下位ビットが変わり、疎順位・同点群が変わる（前提はテスト側で検証する）。
fn order_bodies() -> Vec<String> {
    let names = ["alpha", "beta", "gamma"];
    let mut out = Vec::new();
    for a in 1..=7usize {
        for b in 1..=(8 - a) {
            let c = 9 - a - b;
            let body: Vec<&str> = [(0, a), (1, b), (2, c)]
                .iter()
                .flat_map(|&(n, k)| std::iter::repeat_n(names[n], k))
                .collect();
            out.push(body.join(" "));
        }
    }
    out
}

const QUERIES: &[&str] = &[
    "alpha or beta",
    "beta or alpha",
    "alpha or beta or gamma",
    "alpha or alpha",
    "alpha beta or beta gamma",
    "\"alpha beta\" or gamma",
    "alp* or gamma",
    "alpha -gamma or beta",
    "-alpha or beta",
    "unknownterm or alpha",
    "alpha or unknownterm or beta",
    "gamma or beta or alpha",
];

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn schema(name: &str) -> TableSchema {
    TableSchema::new(
        name,
        vec![
            ColumnDef::new("embedding", ColumnType::Vector(2), false),
            ColumnDef::new("body", ColumnType::Text, true),
        ],
    )
}

fn insert(
    storage: &Storage,
    table: &str,
    tenant: &str,
    id: u64,
    vis: Visibility,
    body: Option<&str>,
) {
    let body = body.map_or(Value::Null, |b| Value::Text(b.to_string()));
    engine::tenant::insert_typed_row(
        storage,
        table,
        &ctx(tenant),
        id,
        vis,
        &[Value::Vector(vec![1.0, 0.0]), body],
        &OperationId::parse(&format!("seed-{table}-{tenant}-{id}")).expect("operation id"),
    )
    .expect("insert row");
}

/// 表を作る。`bob` が true なら bob の行も入れる。
fn seed(storage: &Storage, table: &str, alice: AliceRows<'_>, bob: bool) {
    storage.create_table(&schema(table)).expect("create table");
    for (id, body) in alice {
        insert(storage, table, "alice", *id, Visibility::Private, *body);
    }
    if bob {
        for (id, body, vis) in BOB {
            insert(storage, table, "bob", *id, *vis, Some(body));
        }
    }
}

fn open(label: &str, tables: &[(&str, AliceRows<'_>, bool)]) -> (CleanupGuard, EngineCore) {
    // パスを払い出した直後にガードを作る（以降で panic しても一時 DB を残さない）。
    let guard = CleanupGuard(unique_db_path(label));
    let storage = Storage::open(&guard.0).expect("open storage");
    for (t, rows, bob) in tables {
        seed(&storage, t, rows, *bob);
    }
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    (guard, core)
}

fn sql_hybrid(table: &str, q: &str) -> String {
    format!(
        "SELECT id, body, hybrid_dense_rank(), hybrid_sparse_rank(), hybrid_score() FROM {table} \
         ORDER BY HYBRID(embedding, '[1.0,0.0]', body, '{q}') LIMIT 50"
    )
}

fn sql_rrf(table: &str, q: &str) -> String {
    format!(
        "SELECT id, body, hybrid_dense_rank(), hybrid_sparse_rank(), hybrid_score() FROM {table} \
         ORDER BY hybrid_rrf(embedding, '[1.0,0.0]', body, '{q}') LIMIT 50"
    )
}

fn run(core: &EngineCore, tenant: &str, sql: &str) -> QueryResult {
    core.execute_sql(&ctx(tenant), sql)
        .unwrap_or_else(|e| panic!("query failed: {sql}: {e:?}"))
}

/// 期待される 1 行（オラクルの出力）。
#[derive(Debug, Clone, PartialEq)]
struct Expect {
    id: u64,
    body: Option<String>,
    dense: Option<u32>,
    sparse: Option<u32>,
    score_bits: u64,
}

fn sort_sparse(sparse: &mut [ScoredDoc]) {
    sparse.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.doc_id.cmp(&b.doc_id)));
}

/// 旧 BTreeMap 累積の再現。`rows` は alice の可視行（id 昇順）。戻りは `(期待行, 各グループの文書集合)`。
fn oracle(rows: AliceRows<'_>, q: &str) -> (Vec<Expect>, Vec<BTreeSet<DocId>>) {
    // スロット = 可視行の id 昇順の位置。NULL 本文も消費する。
    let docs: Vec<(DocId, &str)> = rows
        .iter()
        .enumerate()
        .filter_map(|(slot, (_, b))| b.map(|b| (slot as DocId, b)))
        .collect();
    let vis: BTreeSet<DocId> = (0..rows.len() as DocId).collect();
    let mut groups = Vec::new();
    let mut acc: BTreeMap<DocId, f64> = BTreeMap::new();
    if !docs.is_empty() {
        let idx = SparseIndex::build(&docs).expect("build index");
        for g in q.split(" or ") {
            let plain = !g.contains(['"', '*', '-']);
            let mut s = if plain {
                idx.score_within_with_params(g, &vis, Bm25Params::default())
                    .expect("literal score")
            } else {
                idx.score_text_query_str_within(
                    g,
                    &vis,
                    Bm25Params::default(),
                    &TextQueryLimits::default(),
                )
                .expect("syntax score")
            };
            let n = s.len();
            let top = s.top(n.max(1));
            groups.push(top.iter().map(|d| d.doc_id).collect());
            for d in top {
                *acc.entry(d.doc_id).or_insert(0.0) += d.score;
            }
        }
    }
    let mut sparse: Vec<ScoredDoc> = acc
        .into_iter()
        .map(|(doc_id, score)| ScoredDoc { doc_id, score })
        .collect();
    sort_sparse(&mut sparse);
    let dense: Vec<CandidateHit> = (0..rows.len() as u64)
        .map(|id| CandidateHit { id, score: 0.0 })
        .collect();
    let fused = rrf_fuse(&dense, &sparse, &RrfConfig::default()).expect("fuse");
    let mut expect_rows = Vec::new();
    for h in fused {
        let (id, body) = rows[h.id as usize];
        // 補助の検算 1: 疎順位は GroupEnd 規約（同点群の末尾位置）で直接求めた値と一致する。
        let direct_sparse = sparse.iter().position(|d| d.doc_id == h.id).map(|p| {
            let end = sparse
                .iter()
                .rposition(|d| d.score == sparse[p].score)
                .expect("tie end");
            (end + 1) as u32
        });
        assert_eq!(h.sparse_rank, direct_sparse, "sparse rank of slot {}", h.id);
        // 補助の検算 2: score は (0 + dense 項) + sparse 項 のビット一致。
        let mut score = 0.0_f64;
        if let Some(r) = h.dense_rank {
            score += 1.0 / (60.0 + f64::from(r));
        }
        if let Some(r) = h.sparse_rank {
            score += 1.0 / (60.0 + f64::from(r));
        }
        assert_eq!(score.to_bits(), h.score.to_bits(), "score of slot {}", h.id);
        expect_rows.push(Expect {
            id,
            body: body.map(str::to_string),
            dense: h.dense_rank,
            sparse: h.sparse_rank,
            score_bits: h.score.to_bits(),
        });
    }
    (expect_rows, groups)
}

fn rank_cell(c: &Cell) -> Option<u32> {
    match c {
        Cell::Null => None,
        Cell::SignedInteger(v) => Some(u32::try_from(*v).expect("rank fits u32")),
        Cell::Integer(v) => Some(u32::try_from(*v).expect("rank fits u32")),
        other => panic!("unexpected rank cell {other:?}"),
    }
}

/// SQL 結果をオラクルと同じ形へ写す。`row.score` と `hybrid_score()` セルのビット一致もここで確かめる。
fn observed(r: &QueryResult) -> Vec<Expect> {
    r.rows
        .iter()
        .map(|row| {
            let [id_c, body_c, dense_c, sparse_c, score_c] = row.cells.as_slice() else {
                panic!("unexpected cell count {:?}", row.cells)
            };
            let Cell::Float(cell_score) = score_c else {
                panic!("hybrid_score must be Float: {score_c:?}")
            };
            assert_eq!(cell_score.to_bits(), row.score.to_bits(), "row {}", row.id);
            assert_eq!(id_c, &Cell::Integer(row.id));
            Expect {
                id: row.id,
                body: match body_c {
                    Cell::Null => None,
                    Cell::Text(t) => Some(t.clone()),
                    other => panic!("body cell {other:?}"),
                },
                dense: rank_cell(dense_c),
                sparse: rank_cell(sparse_c),
                score_bits: row.score.to_bits(),
            }
        })
        .collect()
}

/// 比較用の指紋（列メタ・行順・id・score ビット・セル。`Float` はビット）。
type Fingerprint = (String, Vec<(u64, u64, Vec<String>)>);

fn fingerprint(r: &QueryResult) -> Fingerprint {
    let rows = r
        .rows
        .iter()
        .map(|row| {
            let cells = row
                .cells
                .iter()
                .map(|c| match c {
                    Cell::Float(f) => format!("Float#{:016x}", f.to_bits()),
                    other => format!("{other:?}"),
                })
                .collect();
            (row.id, row.score.to_bits(), cells)
        })
        .collect();
    (format!("{:?}", r.columns), rows)
}

/// `HYBRID` 版と `hybrid_rrf` 版の両方がオラクルと一致し、指紋が等しいことを確かめて指紋を返す。
fn assert_matches_oracle(
    core: &EngineCore,
    table: &str,
    rows: AliceRows<'_>,
    q: &str,
) -> Fingerprint {
    let (expect, _) = oracle(rows, q);
    let a = run(core, "alice", &sql_hybrid(table, q));
    let b = run(core, "alice", &sql_rrf(table, q));
    assert_eq!(observed(&a), expect, "HYBRID: {q}");
    assert_eq!(observed(&b), expect, "hybrid_rrf: {q}");
    let fa = fingerprint(&a);
    assert_eq!(fa, fingerprint(&b), "HYBRID vs hybrid_rrf: {q}");
    fa
}

#[test]
fn sql3219_multi_group_queries_match_btreemap_oracle_bitwise() {
    // 列メタは別の DB（別の `EngineCore`）の単一グループ文から得る。検証対象の DB の疎索引キャッシュを
    // 温めないため、下のクエリごとの初回検索は必ず索引の新規構築（miss）を伴う。
    let (_gm, meta_core) = open("sql3219-multi-meta", &[("docs", ALICE, false)]);
    let single = fingerprint(&run(&meta_core, "alice", &sql_hybrid("docs", "alpha"))).0;
    let syntaxes: [(&str, fn(&str, &str) -> String); 2] =
        [("HYBRID", sql_hybrid), ("hybrid_rrf", sql_rrf)];
    let mut guards = Vec::new();
    for (i, q) in QUERIES.iter().enumerate() {
        let (expect, _) = oracle(ALICE, q);
        let mut fps = Vec::new();
        for (name, make_sql) in syntaxes {
            // 構文ごとに DB と `EngineCore` を作り直し、キャッシュが空の状態から同じ検索を 2 回流す。
            let label = format!("sql3219-multi-{i}-{name}");
            let (g, core) = open(&label, &[("docs", ALICE, false)]);
            guards.push(g);
            let sql = make_sql("docs", q);
            let before = core.sparse_index_cache_stats();
            let cold = run(&core, "alice", &sql);
            let mid = core.sparse_index_cache_stats();
            assert_eq!(
                mid.misses - before.misses,
                1,
                "{name} builds the index: {q}"
            );
            assert_eq!(mid.hits - before.hits, 0, "{name} first run is a miss: {q}");
            let hot = run(&core, "alice", &sql);
            let after = core.sparse_index_cache_stats();
            assert_eq!(after.misses, mid.misses, "{name} must not rebuild: {q}");
            assert_eq!(after.hits - mid.hits, 1, "{name} second run hits: {q}");
            assert_eq!(observed(&cold), expect, "{name} cold: {q}");
            assert_eq!(observed(&hot), expect, "{name} hot: {q}");
            let fp = fingerprint(&cold);
            assert_eq!(fingerprint(&hot), fp, "{name} cold vs hot: {q}");
            assert_eq!(fp.0, single, "{name} column meta differs: {q}");
            fps.push(fp);
        }
        assert_eq!(fps[0], fps[1], "HYBRID vs hybrid_rrf: {q}");
        // 同一 DB での従来の比較（両構文がオラクルと一致）も維持する。
        let (g, core) = open(
            &format!("sql3219-multi-{i}-both"),
            &[("docs", ALICE, false)],
        );
        guards.push(g);
        assert_eq!(assert_matches_oracle(&core, "docs", ALICE, q), fps[0]);
    }
    // 前提アサーション: 3 グループ全部に当たる文書と、acc／run 両方の末尾のアームが存在する。
    let (_, g3) = oracle(ALICE, "alpha or beta or gamma");
    assert!(
        g3[0].intersection(&g3[1]).any(|d| g3[2].contains(d)),
        "need a doc matching all 3 groups"
    );
    let (_, ab) = oracle(ALICE, "alpha or beta");
    let (_, ba) = oracle(ALICE, "beta or alpha");
    assert!(ab[0].last() > ab[1].last(), "acc tail arm");
    assert!(ba[0].last() < ba[1].last(), "run tail arm");
    assert!(ab[0].difference(&ab[1]).next().is_some(), "acc-only doc");
    assert!(ab[1].difference(&ab[0]).next().is_some(), "run-only doc");
}

#[test]
fn sql3219_null_body_rows_only_get_dense_contribution() {
    let (_g, core) = open("sql3219-null", &[("docs", ALICE, false)]);
    let q = "alpha or beta or gamma";
    assert_matches_oracle(&core, "docs", ALICE, q);
    let r = run(&core, "alice", &sql_hybrid("docs", q));
    let row = r.rows.iter().find(|r| r.id == 40).expect("null body row");
    let n = ALICE.len() as u32;
    assert_eq!(row.cells.get(1), Some(&Cell::Null));
    assert_eq!(rank_cell(&row.cells[3]), None, "no sparse rank");
    assert_eq!(rank_cell(&row.cells[2]), Some(n));
    assert_eq!(row.score.to_bits(), (1.0 / (60.0 + f64::from(n))).to_bits());
    // NULL 行がスロットを消費しても、ほかの行の同点順は id 昇順のまま。
    let ids: Vec<u64> = r.rows.iter().map(|r| r.id).collect();
    let pos = |id| ids.iter().position(|&x| x == id).expect("present");
    assert!(pos(20) < pos(30));
}

#[test]
fn sql3219_tied_multi_group_scores_keep_group_end_rank_and_id_order() {
    let (_g, core) = open("sql3219-tie", &[("docs", ALICE, false)]);
    for q in ["alpha or beta", "beta or alpha"] {
        assert_matches_oracle(&core, "docs", ALICE, q);
        let r = run(&core, "alice", &sql_hybrid("docs", q));
        let find = |id| r.rows.iter().position(|r| r.id == id).expect("present");
        let (p20, p30) = (find(20), find(30));
        assert_eq!(p30, p20 + 1, "tied pair is adjacent in id order: {q}");
        assert_eq!(r.rows[p20].score.to_bits(), r.rows[p30].score.to_bits());
        let s20 = rank_cell(&r.rows[p20].cells[3]);
        let s30 = rank_cell(&r.rows[p30].cells[3]);
        assert_eq!(s20, s30, "GroupEnd rank is shared");
        assert!(s20.expect("has sparse rank") >= 2);
    }
}

#[test]
fn sql3219_empty_results_match_oracle() {
    let all_null: Vec<(u64, Option<&str>)> = vec![(10, None), (20, None)];
    let (_g, core) = open(
        "sql3219-empty",
        &[
            ("docs", ALICE, false),
            ("bob_only", &[], true),
            ("nulls", &all_null, false),
        ],
    );
    // 一致なし: 全行の疎順位が NULL（密側の寄与だけ）。
    for q in ["unknownterm or nothingthere", "-alpha or -beta"] {
        assert_matches_oracle(&core, "docs", ALICE, q);
        let r = run(&core, "alice", &sql_hybrid("docs", q));
        assert_eq!(r.rows.len(), ALICE.len());
        assert!(r.rows.iter().all(|row| rank_cell(&row.cells[3]).is_none()));
    }
    // 可視行なし / 本文がすべて NULL は縮退経路で、多グループの累積には届かない（Issue の形の網羅のために置く）。
    let q = "alpha or beta";
    let shape = fingerprint(&run(&core, "alice", &sql_hybrid("docs", q))).0;
    // 両構文（HYBRID・hybrid_rrf）で空結果がオラクルと一致し、列メタが通常結果と同じ。
    let empty = assert_matches_oracle(&core, "bob_only", &[], q);
    assert!(empty.1.is_empty());
    assert_eq!(empty.0, shape);
    let nulls = assert_matches_oracle(&core, "nulls", &all_null, q);
    assert_eq!(nulls.0, shape);
}

#[test]
fn sql3219_other_tenant_rows_stay_out_of_sparse_stats_and_results() {
    let (_g, core) = open(
        "sql3219-tenant",
        &[("alice_only", ALICE, false), ("with_bob", ALICE, true)],
    );
    // 汚染オラクル（alice + bob で索引を作る）とクリーンなオラクルが異なる検索語が 1 つ以上ある（感度）。
    let mut sensitive = false;
    for q in QUERIES {
        let clean = assert_matches_oracle(&core, "alice_only", ALICE, q);
        let with = assert_matches_oracle(&core, "with_bob", ALICE, q);
        assert_eq!(clean, with, "other tenant changed result: {q}");
        let r = run(&core, "alice", &sql_hybrid("with_bob", q));
        assert!(
            r.rows.iter().all(|row| row.id < 1000),
            "other tenant row leaked: {q}"
        );
        sensitive |= polluted(q) != oracle(ALICE, q).0;
    }
    assert!(
        sensitive,
        "fixture must be sensitive to other-tenant statistics"
    );
    // bob の ctx からは alice の行が出ない。
    let bob_rows: Vec<(u64, Option<&str>)> = BOB.iter().map(|(i, b, _)| (*i, Some(*b))).collect();
    let q = "alpha or beta or gamma";
    let r = run(&core, "bob", &sql_hybrid("with_bob", q));
    assert!(r.rows.iter().all(|row| row.id >= 1000));
    assert_eq!(observed(&r), oracle(&bob_rows, q).0);
}

/// 汚染オラクル: alice + bob の本文で索引を作り全件可視で評価し、bob の文書を除いて順位付け・融合する。
fn polluted(q: &str) -> Vec<Expect> {
    let n_alice = ALICE.len();
    let mut docs: Vec<(DocId, &str)> = ALICE
        .iter()
        .enumerate()
        .filter_map(|(s, (_, b))| b.map(|b| (s as DocId, b)))
        .collect();
    for (i, (_, b, _)) in BOB.iter().enumerate() {
        docs.push(((n_alice + i) as DocId, b));
    }
    let idx = SparseIndex::build(&docs).expect("build");
    let vis: BTreeSet<DocId> = (0..(n_alice + BOB.len()) as DocId).collect();
    let mut acc: BTreeMap<DocId, f64> = BTreeMap::new();
    for g in q.split(" or ") {
        let mut s = idx
            .score_text_query_str_within(
                g,
                &vis,
                Bm25Params::default(),
                &TextQueryLimits::default(),
            )
            .expect("score");
        let n = s.len();
        for d in s.top(n.max(1)) {
            if (d.doc_id as usize) < n_alice {
                *acc.entry(d.doc_id).or_insert(0.0) += d.score;
            }
        }
    }
    let mut sparse: Vec<ScoredDoc> = acc
        .into_iter()
        .map(|(doc_id, score)| ScoredDoc { doc_id, score })
        .collect();
    sort_sparse(&mut sparse);
    let dense: Vec<CandidateHit> = (0..n_alice as u64)
        .map(|id| CandidateHit { id, score: 0.0 })
        .collect();
    rrf_fuse(&dense, &sparse, &RrfConfig::default())
        .expect("fuse")
        .into_iter()
        .map(|h| Expect {
            id: ALICE[h.id as usize].0,
            body: ALICE[h.id as usize].1.map(str::to_string),
            dense: h.dense_rank,
            sparse: h.sparse_rank,
            score_bits: h.score.to_bits(),
        })
        .collect()
}

/// 3 グループの加算順を入れ替えると疎順位・同点群が変わる fixture で、SQL 結果が「入力順加算」の
/// オラクルと一致し、評価器がグループを並べ替えていないことを固定する（レビュー指摘 P2）。
#[test]
fn sql3219_group_addition_order_is_preserved_through_sql() {
    let bodies = order_bodies();
    let order: Vec<(u64, Option<&str>)> = bodies
        .iter()
        .enumerate()
        .map(|(i, b)| (i as u64 + 1, Some(b.as_str())))
        .collect();
    let (_g, core) = open("sql3219-order", &[("ord", &order, false)]);
    let names = ["alpha", "beta", "gamma"];
    let perms: [[usize; 3]; 6] = [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];
    let queries: Vec<String> = perms
        .iter()
        .map(|p| p.map(|i| names[i]).join(" or "))
        .collect();
    // 前提アサーション: 加算順の入れ替えだけで疎順位（同点群を含む）が変わる検索語の組が存在する。
    let sparse_ranks = |q: &str| -> Vec<(u64, Option<u32>)> {
        oracle(&order, q)
            .0
            .iter()
            .map(|e| (e.id, e.sparse))
            .collect()
    };
    let base = sparse_ranks(&queries[0]);
    assert!(
        queries.iter().any(|q| sparse_ranks(q) != base),
        "fixture must be sensitive to group addition order"
    );
    for q in &queries {
        assert_matches_oracle(&core, "ord", &order, q);
    }
}
