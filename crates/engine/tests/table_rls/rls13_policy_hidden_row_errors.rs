//! 利用者ポリシー（RLS-13）が隠す行は、式の評価エラー（`22012`・`22003` など）の原因にもならないことの結合テスト
//! （Issue #4647。設計記録: `docs/design/row-security-policy-composition.md` の「評価エラーと隠れた行」節）。
//!
//! 行を読む経路ごとに、(1) 失敗しうるポリシーの式、(2) 利用者の `WHERE`・投影・並べ替え・集約の式の両方を確かめる。
//! 隠れた行の値を「どの式も成功する値」に差し替えた対照のデータベースと、結果・応答が同じになることで判定する
//! （隠れた行が何かの原因になれば差が出る）。

use crate::temp_db::{unique_db_path, CleanupGuard};
use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::CopyPlan;
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::recovery::required_op_id::OperationId;
use engine::row_codec::Value;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionLimits};
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

const T1: &str = "tenant-a";
const T2: &str = "tenant-b";
/// 隠れた行がポリシーの式・利用者の式を失敗させる値と、失敗させない対照の値。
const POISON: i32 = 2_000_000_000;
const HARMLESS: i32 = 7;

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn session() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    s
}

fn run(core: &EngineCore, tenant: &str, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_session(&ctx(tenant), &mut session(), sql)
}

fn ok(core: &EngineCore, tenant: &str, sql: &str) {
    if let Err(e) = run(core, tenant, sql) {
        panic!("{tenant}: {sql}: {} {}", e.wire_code(), e.client_message());
    }
}

/// 応答を比べられる形にする（行の値・影響行数・エラーコードと文言）。
fn shown(r: Result<SqlOutcome, SqlSurfaceError>) -> String {
    match r {
        Ok(SqlOutcome::Query(q)) => {
            let cells: Vec<_> = q.rows.iter().map(|r| r.cells.clone()).collect();
            format!("rows {cells:?}")
        }
        Ok(o) => format!("{o:?}"),
        Err(e) => format!("error {} {}", e.wire_code(), e.client_message()),
    }
}

/// 表 `docs` に可視の行 1〜4・ポリシーが隠す行 5〜6（`a` が `hidden`）を、表 `other` に 1〜6 を持つデータベース。
/// 別テナントの行の `a` も `hidden` にする。`hnsw` なら索引を使うベクトル検索のエンジンで開く。
fn world(label: &str, hidden: i32, policies: &[&str], hnsw: bool) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            "docs",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(2), false),
                ColumnDef::new("owner", ColumnType::Text, false),
                ColumnDef::new("team", ColumnType::Integer, false),
                ColumnDef::new("a", ColumnType::Integer, false),
                ColumnDef::new("k", ColumnType::Text, false),
                ColumnDef::new("tags", ColumnType::Jsonb, false),
            ],
        ))
        .expect("create docs");
    let insert = |tenant: &str, id: u64, owner: &str, team: i32, a: i32| {
        engine::tenant::insert_typed_row(
            &storage,
            "docs",
            &ctx(tenant),
            id,
            Visibility::Private,
            &[
                Value::Vector(vec![1.0, id as f32 * 0.1]),
                Value::Text(owner.to_string()),
                Value::Integer(team),
                Value::Integer(a),
                Value::Text(format!("k{}", id % 2)),
                Value::Json(r#"{"t":1}"#.to_string()),
            ],
            &OperationId::parse(&format!("seed-{tenant}-{id}")).expect("op id"),
        )
        .expect("seed row");
    };
    for id in 1..=4 {
        insert(T1, id, "me", 7, id as i32);
    }
    for id in 5..=6 {
        insert(T1, id, "other", 8, hidden);
        insert(T2, id + 10, "me", 7, hidden);
    }
    let core = if hnsw {
        let kind = engine::search_engine::hnsw_kind(engine::hnsw::HnswParams::default())
            .expect("valid hnsw params");
        EngineCore::from_storage_with_engine(storage, kind)
    } else {
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
    };
    for sql in [
        "CREATE TABLE other (id INT PRIMARY KEY, a INT)",
        "INSERT INTO other VALUES (1, 1), (2, 2), (3, 3), (4, 4), (5, 5), (6, 6)",
        "CREATE VIEW v AS SELECT id, a, k FROM docs",
        "CREATE INDEX docs_k ON docs (k)",
        "CREATE INDEX docs_kt ON docs (k, team)",
        "CREATE INDEX docs_e ON docs ((team % 5))",
        "CREATE INDEX docs_p ON docs (k) WHERE team > 0",
        "CREATE INDEX docs_g ON docs USING gin (tags)",
    ] {
        ok(&core, T1, sql);
    }
    for p in policies {
        ok(&core, T1, p);
    }
    ok(&core, T1, "ALTER TABLE docs ENABLE ROW LEVEL SECURITY");
    ok(&core, T1, "ALTER TABLE docs FORCE ROW LEVEL SECURITY");
    (core, guard)
}

/// 読み取りの経路。`{c}` は利用者の条件、`{x}` は利用者の式（どちらも隠れた行では失敗する）に置き換える。
const READS: &[&str] = &[
    // 全走査・点取得・二次索引・複合索引・式索引・部分索引・GIN。
    "SELECT id, a FROM docs WHERE {c}",
    "SELECT id, {x} FROM docs ORDER BY id",
    "SELECT id FROM docs ORDER BY {x}, id",
    "SELECT id FROM docs WHERE id = 5 AND {c}",
    "SELECT id FROM docs WHERE id IN (1, 5) AND {c}",
    "SELECT id FROM docs WHERE id > 3 AND {c} ORDER BY id LIMIT 3",
    "SELECT id FROM docs WHERE k = 'k1' AND {c}",
    "SELECT id FROM docs WHERE k = 'k1' AND team > 7 AND {c}",
    "SELECT id FROM docs WHERE team % 5 = 3 AND {c}",
    "SELECT id FROM docs WHERE k = 'k0' AND team > 0 AND {c}",
    "SELECT id FROM docs WHERE tags @> '{\"t\": 1}' AND {c}",
    "SELECT id FROM docs WHERE {c} OR k = 'k1'",
    // 集計・グループ・ウィンドウ・重複の除去。
    "SELECT count(*) FROM docs",
    "SELECT count(*), max(a) FROM docs WHERE {c}",
    "SELECT sum({x}) FROM docs",
    "SELECT count(*) FILTER (WHERE {c}) FROM docs",
    "SELECT k, sum({x}) FROM docs WHERE {c} GROUP BY k ORDER BY k",
    "SELECT {x}, count(*) FROM docs GROUP BY {x} ORDER BY 1",
    "SELECT k FROM docs GROUP BY k HAVING max(a) + 200000000 > 0 ORDER BY k",
    "SELECT id, sum({x}) OVER (ORDER BY id) FROM docs WHERE {c} ORDER BY id",
    "SELECT DISTINCT k FROM docs WHERE {c} ORDER BY k",
    // 結合・部分問い合わせ・CTE・集合演算・ビュー。
    "SELECT d.id FROM docs d JOIN other o ON o.id = d.id WHERE d.k = 'k1' ORDER BY d.id",
    "SELECT o.id, d.a FROM other o LEFT JOIN docs d ON o.id = d.id ORDER BY o.id",
    "SELECT o.id FROM other o, LATERAL (SELECT d.a FROM docs d WHERE d.id = o.id) s ORDER BY o.id",
    "SELECT id FROM other WHERE id IN (SELECT id FROM docs WHERE {c}) ORDER BY id",
    "SELECT id FROM other o WHERE EXISTS (SELECT 1 FROM docs d WHERE d.id = o.id) ORDER BY id",
    "SELECT id, (SELECT d.a FROM docs d WHERE d.id = o.id) FROM other o ORDER BY id",
    "WITH w AS (SELECT id, a FROM docs) SELECT id, {x} FROM w ORDER BY id",
    "SELECT a FROM docs WHERE {c} UNION ALL SELECT a FROM other ORDER BY 1",
    "SELECT id FROM v WHERE {c} ORDER BY id",
    "SELECT count(*) FROM v",
    // 距離順・全文・ハイブリッド。
    "SELECT id FROM docs ORDER BY embedding <=> '[1.0,0.5]' LIMIT 3",
    "SELECT id FROM docs WHERE {c} ORDER BY embedding <=> '[1.0,0.5]' LIMIT 3",
    "SELECT id FROM docs WHERE {c} ORDER BY embedding <=> '[1.0,0.5]' LIMIT 3 HINT ORDER(DISTANCE, SCALAR, RLS)",
    "SELECT id FROM docs WHERE k = 'k1' AND {c} ORDER BY embedding <=> '[1.0,0.5]' LIMIT 3",
    "SELECT id FROM docs ORDER BY HYBRID(embedding, '[1.0,0.5]', k, 'k1') LIMIT 3",
    "SELECT id FROM docs WHERE {c} ORDER BY HYBRID(embedding, '[1.0,0.5]', k, 'k1') LIMIT 3",
    "SELECT id, ts_headline(k, 'k1') FROM docs WHERE {c} ORDER BY id",
];

/// 書き込みの経路（既存行の選択）。`{op}` は操作 ID。
const WRITES: &[&str] = &[
    "UPDATE docs SET k = 'z' WHERE id = 5 USING OPERATION_ID '{op}'",
    "UPDATE docs SET k = 'z' WHERE id = 5 AND {c} USING OPERATION_ID '{op}'",
    "UPDATE docs SET k = 'z' WHERE {c} USING OPERATION_ID '{op}'",
    "UPDATE docs SET k = 'z' WHERE k = 'k1' RETURNING id USING OPERATION_ID '{op}'",
    "UPDATE docs SET k = 'z' FROM other o WHERE docs.id = o.id USING OPERATION_ID '{op}'",
    "UPDATE docs SET k = 'z' WHERE {c} USING OPERATION_ID '{op}' PARTITIONED",
    "DELETE FROM docs WHERE id = 5 USING OPERATION_ID '{op}'",
    "DELETE FROM docs WHERE k = 'k1' AND {c} USING OPERATION_ID '{op}'",
    "DELETE FROM docs USING other o WHERE docs.id = o.id AND o.id = 5 USING OPERATION_ID '{op}'",
    "DELETE FROM docs WHERE {c} USING OPERATION_ID '{op}' PARTITIONED",
    "DELETE FROM docs WHERE team = 8 RETURNING id USING OPERATION_ID '{op}'",
];

/// 結果を別の表・具体化ビューへ書く経路。1 つのデータベースで順に実行する。
const COPIES: &[&str] = &[
    "CREATE MATERIALIZED VIEW m AS SELECT id, a FROM docs",
    "REFRESH MATERIALIZED VIEW m",
    "SELECT id, a FROM m ORDER BY id",
    "CREATE TABLE copied AS SELECT id AS n, a FROM docs WHERE {c}",
    "SELECT n, a FROM copied ORDER BY n",
    "INSERT INTO other SELECT id + 10, a FROM docs USING OPERATION_ID 'copy'",
    "SELECT id, a FROM other ORDER BY id",
];

fn fill(sql: &str, op: &str) -> String {
    sql.replace("{c}", "a + 200000000 > 0")
        .replace("{x}", "a + 200000000")
        .replace("{op}", op)
}

/// 失敗しうる式 `F` と、行 5・6 を隠す条件の組み合わせ。どちらが先に評価される並びも含める。
const POLICY_SETS: &[(&str, &[&str])] = &[
    (
        "利用者の式だけ",
        &["CREATE POLICY p ON docs USING (owner = 'me')"],
    ),
    (
        "PERMISSIVE が失敗し RESTRICTIVE が隠す",
        &[
            "CREATE POLICY p ON docs USING (a + 200000000 > 0)",
            "CREATE POLICY r ON docs AS RESTRICTIVE USING (owner = 'me')",
        ],
    ),
    (
        "RESTRICTIVE が失敗し PERMISSIVE が隠す",
        &[
            "CREATE POLICY p ON docs USING (owner = 'me')",
            "CREATE POLICY r ON docs AS RESTRICTIVE USING (a + 200000000 > 0)",
        ],
    ),
    (
        "同上で、隠す側も式",
        &[
            "CREATE POLICY p ON docs USING (team = 7)",
            "CREATE POLICY r ON docs AS RESTRICTIVE USING (a + 200000000 > 0)",
        ],
    ),
    (
        "名前が先の RESTRICTIVE が失敗し、後の RESTRICTIVE が隠す",
        &[
            "CREATE POLICY p ON docs USING (true)",
            "CREATE POLICY r1 ON docs AS RESTRICTIVE USING (a + 200000000 > 0)",
            "CREATE POLICY r2 ON docs AS RESTRICTIVE USING (team + 0 = 7)",
        ],
    ),
    (
        "UPDATE・DELETE の層が失敗し SELECT の層が隠す",
        &[
            "CREATE POLICY s ON docs FOR SELECT USING (team = 7)",
            "CREATE POLICY u ON docs FOR UPDATE USING (a + 200000000 > 0)",
            "CREATE POLICY d ON docs FOR DELETE USING (a + 200000000 > 0)",
        ],
    ),
    (
        "SELECT の層が失敗し UPDATE・DELETE の層が隠す",
        &[
            "CREATE POLICY s ON docs FOR SELECT USING (owner = 'me' OR a + 200000000 > 0)",
            "CREATE POLICY u ON docs FOR UPDATE USING (team = 7)",
            "CREATE POLICY d ON docs FOR DELETE USING (team = 7)",
        ],
    ),
    (
        "1 つのポリシーの中",
        &["CREATE POLICY p ON docs USING (a + 200000000 > 0 AND (owner = 'me' OR team = 7))"],
    ),
    (
        "1 つのポリシーの OR の分岐の中",
        &["CREATE POLICY p ON docs USING ((a + 200000000 > 0 AND team = 7) OR owner = 'nobody')"],
    ),
    (
        "ゼロ除算",
        &["CREATE POLICY p ON docs USING (100 / (a - 2000000000) < 1000 AND team = 7)"],
    ),
];

/// 隠れた行だけが違う 2 つのデータベースで、応答が同じで、エラーにならないことを確かめて失敗を集める。
fn compare(failures: &mut Vec<String>, what: &str, poison: String, control: String) {
    if poison != control || poison.starts_with("error") {
        failures.push(format!("{what}: {poison} / {control}"));
    }
}

fn copy_to(core: &EngineCore) -> String {
    match core.begin_copy(&ctx(T1), &session(), "COPY docs (id, a, k) TO STDOUT") {
        Ok(CopyPlan::To(_, r, _)) => format!("{:?}", r.rows),
        Ok(_) => panic!("expected TO plan"),
        Err(e) => format!("error {}", e.wire_code()),
    }
}

/// 明示トランザクションの中の読み取り（カーソルを含む）と書き込みの応答を 1 本にまとめる。
fn in_transaction(core: &EngineCore) -> String {
    let mut txn = SessionTransaction::new(TransactionLimits::default());
    let mut s = session();
    let mut out = String::new();
    for sql in [
        "BEGIN",
        "DECLARE c CURSOR FOR SELECT id, a FROM docs WHERE {c}",
        "FETCH ALL FROM c",
        "SELECT id FROM docs WHERE {c} ORDER BY id",
        "UPDATE docs SET k = 'q' WHERE {c} USING OPERATION_ID 'in-txn'",
        "SELECT id FROM docs WHERE {c} ORDER BY id",
        "SELECT id FROM docs WHERE {c} ORDER BY id FOR UPDATE",
        "ROLLBACK",
    ] {
        let got = shown(core.execute_sql_in_txn(&ctx(T1), &mut s, &mut txn, &fill(sql, "")));
        if got.starts_with("error") {
            return format!("{got} ({sql})");
        }
        out.push_str(&got);
    }
    out
}

#[test]
fn hidden_rows_never_raise_errors_on_any_path() {
    let mut failures = Vec::new();
    let mut nonempty = 0usize;
    for hnsw in [false, true] {
        for (n, (label, policies)) in POLICY_SETS.iter().enumerate() {
            let (poison, _g1) = world(&format!("hre-p-{n}-{hnsw}"), POISON, policies, hnsw);
            let (control, _g2) = world(&format!("hre-c-{n}-{hnsw}"), HARMLESS, policies, hnsw);
            // SELECT の層だけが失敗する組は、読み取りでは隠れる行が無く、比べる相手にならない。
            if !label.starts_with("SELECT の層") {
                for sql in READS {
                    let sql = fill(sql, "");
                    // 2 回目はキャッシュを使う経路に入りうる。
                    for round in 0..2 {
                        let got = shown(run(&poison, T1, &sql));
                        nonempty += usize::from(got.starts_with("rows [["));
                        let want = shown(run(&control, T1, &sql));
                        compare(
                            &mut failures,
                            &format!("{label}: {sql} ({round})"),
                            got,
                            want,
                        );
                    }
                }
                let what = format!("{label}: COPY TO");
                compare(&mut failures, &what, copy_to(&poison), copy_to(&control));
                for sql in COPIES {
                    let sql = fill(sql, "");
                    let (got, want) = (
                        shown(run(&poison, T1, &sql)),
                        shown(run(&control, T1, &sql)),
                    );
                    compare(&mut failures, &format!("{label}: {sql}"), got, want);
                }
                let what = format!("{label}: transaction");
                compare(
                    &mut failures,
                    &what,
                    in_transaction(&poison),
                    in_transaction(&control),
                );
            }
            for (i, sql) in WRITES.iter().enumerate() {
                let sql = fill(sql, &format!("w{n}-{i}"));
                let got = shown(run(&poison, T1, &sql));
                let want = shown(run(&control, T1, &sql));
                compare(&mut failures, &format!("{label}: {sql}"), got, want);
            }
        }
    }
    let n = failures.len();
    assert!(
        failures.is_empty(),
        "{n} differences:\n{}",
        failures.join("\n")
    );
    assert!(nonempty > 1000, "most reads must return rows: {nonempty}");
}
