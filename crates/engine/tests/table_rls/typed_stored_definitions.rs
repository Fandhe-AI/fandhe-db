//! 新しく作る `CHECK`・式索引・部分索引・行ポリシーが、整数どうしの算術を文の条件と同じ整数で計算することの結合テスト
//! （Issue #4647。TABLE-16・INDEX-10・INDEX-11・RLS-13 のポインタ。設計記録:
//! `docs/design/stored-definition-arithmetic.md`）。
//!
//! 以前の版で作った定義（倍精度）は、論理ダンプの復元と同じ入口（[`DumpReplay`]）で作る。`a / 2 = 1` は、倍精度なら
//! `a = 2` だけ、整数なら `a = 2` と `a = 3` で真になる。PostgreSQL 17 との照合は
//! `scripts/pg17_compare/integer_arith_conditions/`。

use crate::dump_replay::DumpReplay;
use crate::temp_db::{unique_db_path, CleanupGuard};
use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::recovery::required_op_id::OperationId;
use engine::row_codec::Value;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionLimits};
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

const T1: &str = "tenant-a";
const T2: &str = "tenant-b";

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn session() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    s
}

fn shown(r: Result<SqlOutcome, engine::sql::allowlist::SqlSurfaceError>) -> String {
    match r {
        Ok(SqlOutcome::Query(q)) => {
            let cells: Vec<_> = q.rows.iter().map(|r| r.cells.clone()).collect();
            format!("{cells:?}")
        }
        Ok(_) => "ok".to_string(),
        Err(e) => e.wire_code().to_string(),
    }
}

fn run(core: &EngineCore, tenant: &str, sql: &str) -> String {
    shown(core.execute_sql_in_session(&ctx(tenant), &mut session(), sql))
}

fn ok(core: &EngineCore, tenant: &str, sql: &str) {
    assert_eq!(run(core, tenant, sql), "ok", "{tenant}: {sql}");
}

fn ids(core: &EngineCore, tenant: &str, sql: &str) -> Vec<i64> {
    match core.execute_sql_in_session(&ctx(tenant), &mut session(), sql) {
        Ok(SqlOutcome::Query(q)) => q
            .rows
            .iter()
            .map(|r| match r.cells.first() {
                Some(engine::sql::exec::Cell::SignedInteger(n)) => *n,
                other => panic!("{sql}: unexpected cell {other:?}"),
            })
            .collect(),
        other => panic!("{sql}: {other:?}"),
    }
}

/// 以前の版で作った定義と同じく、倍精度で計算する定義を作る。
fn create_float(core: &EngineCore, tenant: &str, target: &str, sql: &str) {
    let mut replay = DumpReplay::new(core, ctx(tenant), SessionState::default());
    replay.apply(&format!("RESTORE ARITHMETIC FLOAT FOR {target}"));
    replay.apply(sql);
    replay.finish();
}

fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let core = EngineCore::open(&path).expect("create");
    (core, guard)
}

/// 索引の無い表・倍精度の索引のある表・新しい索引のある表で、同じ条件が同じ行を返す（索引を使うかどうかで結果が
/// 変わらない）。整数の型・負の数・`NULL`・剰余・入れ子・式の値の並べ替えを含む。
#[test]
fn queries_return_the_same_rows_with_and_without_indexes() {
    let path = unique_db_path("typed-def-index-oracle");
    let _guard = CleanupGuard(path.clone());
    let kind = engine::search_engine::hnsw_kind(engine::hnsw::HnswParams::default())
        .expect("valid hnsw params");
    let core =
        EngineCore::from_storage_with_engine(Storage::open(&path).expect("open storage"), kind);
    let indexes = [
        ("e_int", "((a / 2))"),
        ("e_small", "((s / 2))"),
        ("e_big", "((b / 2))"),
        ("e_mod", "((a % 3))"),
        ("e_nest", "(((a / 2) * 2 + 1))"),
        ("e_plus", "((a + 1))"),
        ("p_int", "(b) WHERE a / 2 = 1"),
        ("p_neg", "(b) WHERE a / 2 = -1"),
        ("p_mix", "((a / 2)) WHERE b / 2 > 0"),
    ];
    for table in ["plain", "old", "new"] {
        ok(
            &core,
            T1,
            &format!("CREATE TABLE {table} (id INT PRIMARY KEY, a INT, s SMALLINT, b BIGINT)"),
        );
        for (name, body) in indexes {
            let sql = format!("CREATE INDEX {table}_{name} ON {table} {body}");
            match table {
                "old" => create_float(&core, T1, &format!("INDEX \"old_{name}\""), &sql),
                "new" => ok(&core, T1, &sql),
                _ => {}
            }
        }
        for tenant in [T1, T2] {
            let values: Vec<String> = (-9i32..=9)
                .map(|a| format!("({}, {a}, {a}, {a})", a + 10))
                .chain(["(20, NULL, NULL, NULL)".to_string()])
                .collect();
            let sql = format!("INSERT INTO {table} VALUES {}", values.join(", "));
            ok(&core, tenant, &sql);
        }
        ok(&core, T1, &format!("UPDATE {table} SET a = 3 WHERE id = 4"));
        ok(&core, T1, &format!("DELETE FROM {table} WHERE id = 13"));
    }
    let mut nonempty = 0;
    for condition in [
        "a / 2 = 1",
        "1 = a / 2",
        "a / 2 = -1",
        "a / 2 = 0",
        "a / 2 >= 1",
        "a / 2 > 0 AND a / 2 < 3",
        "a / 2 BETWEEN -2 AND 1",
        "a / 2 <> 1",
        "s / 2 = 1",
        "s / 2 < -1",
        "b / 2 = 1",
        "b / 2 <= -3",
        "a % 3 = 1",
        "a % 3 = -2",
        "(a / 2) * 2 + 1 = 3",
        "a + 1 = 4",
        "a + 1 > 5",
        "a / 2 = 1 AND b > 0",
        "a / 2 = 1 AND b = 3",
        "a / 2 = -1 AND b < 0",
        "a / 2 = 1 AND b / 2 > 0",
        "a / 2 = 1.5",
        "a / 2.0 = 1.5",
        "a / 2 IS NULL",
        "a / 2 = 1 OR a / 2 = 3",
        "NOT a / 2 = 1",
    ] {
        for tail in ["ORDER BY id", "ORDER BY a / 2, id", "ORDER BY id LIMIT 2"] {
            let of = |table: &str| {
                // 1 回目で索引の構築・登録、2 回目で消費（どちらも同じ結果になる）。
                let sql = format!("SELECT id FROM {table} WHERE {condition} {tail}");
                let first = ids(&core, T1, &sql);
                assert_eq!(ids(&core, T1, &sql), first, "{sql}");
                first
            };
            let want = of("plain");
            assert_eq!(of("old"), want, "old: {condition} {tail}");
            assert_eq!(of("new"), want, "new: {condition} {tail}");
            nonempty += usize::from(!want.is_empty());
        }
    }
    assert!(nonempty > 60, "the conditions must select rows: {nonempty}");
}

/// 作り直しが既存の行に反するとき・評価に失敗するときは拒否し、取り消すと以前の定義が以前の計算のまま残る。
#[test]
fn failed_rebuild_keeps_the_old_definition_and_its_arithmetic() {
    let (core, _g) = new_core("typed-def-rebuild");
    create_float(
        &core,
        T1,
        "CHECK \"ck\" ON TABLE \"c\"",
        "CREATE TABLE c (id INT PRIMARY KEY, a INT, CONSTRAINT ck CHECK (a / 2 <> 1))",
    );
    ok(&core, T1, "CREATE TABLE u (id INT PRIMARY KEY, a INT)");
    create_float(
        &core,
        T1,
        "INDEX \"ui\"",
        "CREATE UNIQUE INDEX ui ON u ((a / 2))",
    );
    ok(&core, T1, "CREATE TABLE p (id INT PRIMARY KEY, a INT)");
    create_float(
        &core,
        T1,
        "INDEX \"pi\"",
        "CREATE UNIQUE INDEX pi ON p ((a + 1))",
    );
    // 整数の計算なら入らない行（倍精度では 3 / 2 = 1.5、2147483647 + 1 はあふれない）。
    ok(&core, T1, "INSERT INTO c VALUES (1, 3)");
    ok(&core, T1, "INSERT INTO u VALUES (1, 2), (2, 3)");
    ok(&core, T1, "INSERT INTO p VALUES (1, 2147483647)");
    for (steps, code) in [
        (
            [
                "ALTER TABLE c DROP CONSTRAINT ck",
                "ALTER TABLE c ADD CONSTRAINT ck CHECK (a / 2 <> 1)",
            ],
            "23514",
        ),
        (
            ["DROP INDEX ui", "CREATE UNIQUE INDEX ui ON u ((a / 2))"],
            "23505",
        ),
        (
            ["DROP INDEX pi", "CREATE UNIQUE INDEX pi ON p ((a + 1))"],
            "22003",
        ),
    ] {
        let mut s = session();
        let mut txn = SessionTransaction::new(TransactionLimits::default());
        let [drop, create] = steps;
        let mut step = |sql: &str| {
            let r = core.execute_sql_in_txn(&ctx(T1), &mut s, &mut txn, sql);
            if let Err(e) = &r {
                let msg = e.client_message();
                assert!(!msg.contains("2147483647"), "{sql}: {msg}");
            }
            shown(r)
        };
        assert_eq!(step("BEGIN"), "ok");
        assert_eq!(step(drop), "ok");
        assert_eq!(step(create), code, "{create}");
        assert_eq!(step("ROLLBACK"), "ok");
        // 自動コミットの `ADD`・`CREATE` も同じ理由で失敗し、名前を変えても作れない。
        let other = create.replacen("CONSTRAINT ck", "CONSTRAINT ck2", 1);
        let other = other.replacen("INDEX ", "INDEX other_", 1);
        assert_eq!(run(&core, T1, &other), code, "{other}");
    }
    assert_eq!(run(&core, T1, "INSERT INTO c VALUES (2, 3)"), "ok");
    assert_eq!(run(&core, T1, "INSERT INTO c VALUES (3, 2)"), "23514");
    assert_eq!(run(&core, T1, "INSERT INTO u VALUES (3, 5), (4, 4)"), "ok");
    assert_eq!(run(&core, T1, "INSERT INTO u VALUES (5, 3)"), "23505");
    assert_eq!(
        run(&core, T1, "INSERT INTO p VALUES (2, 2147483647)"),
        "23505"
    );

    // 反する行を直せば作り直せて、その後は整数で計算する。
    ok(&core, T1, "DELETE FROM c WHERE a = 3");
    ok(&core, T1, "ALTER TABLE c DROP CONSTRAINT ck");
    ok(
        &core,
        T1,
        "ALTER TABLE c ADD CONSTRAINT ck CHECK (a / 2 <> 1)",
    );
    assert_eq!(run(&core, T1, "INSERT INTO c VALUES (4, 3)"), "23514");
    // 索引の作り直しは別テナントの行も検査する。自テナントの行だけを直せば足りる（別テナントは空）。
    ok(&core, T1, "DELETE FROM u WHERE a IN (3, 5)");
    ok(&core, T1, "DROP INDEX ui");
    ok(&core, T1, "CREATE UNIQUE INDEX ui ON u ((a / 2))");
    assert_eq!(run(&core, T1, "INSERT INTO u VALUES (6, 3)"), "23505");
    assert_eq!(run(&core, T2, "INSERT INTO u VALUES (6, 3)"), "ok");
}

/// `ALTER POLICY` は、式を指定したら指定しなかった式も合わせて新しい計算にし、改名と `TO` だけの変更では変えない。
#[test]
fn alter_policy_switches_both_expressions_together() {
    for (alter, using_is_typed) in [
        ("ALTER POLICY p ON t TO PUBLIC", false),
        ("ALTER POLICY p ON t RENAME TO q", false),
        ("ALTER POLICY p ON t WITH CHECK (a / 2 = 1)", true),
        ("ALTER POLICY p ON t USING (a / 2 = 1)", true),
    ] {
        let (core, _g) = new_core("typed-def-alter-policy");
        ok(&core, T1, "CREATE TABLE t (id INT PRIMARY KEY, a INT)");
        ok(&core, T1, "INSERT INTO t VALUES (1, 2), (2, 3), (3, 4)");
        create_float(
            &core,
            T1,
            "POLICY \"p\" ON TABLE \"t\"",
            "CREATE POLICY p ON t USING (a / 2 = 1) WITH CHECK (a / 2 = 1)",
        );
        ok(&core, T1, "ALTER TABLE t ENABLE ROW LEVEL SECURITY");
        let select = "SELECT id FROM t ORDER BY id";
        assert_eq!(ids(&core, T1, select), [1]);
        assert_eq!(run(&core, T1, "INSERT INTO t VALUES (4, 3)"), "42501");
        ok(&core, T1, alter);
        // 読む側（`USING`）と書く側（`WITH CHECK`）が同じ計算になる。
        let (visible, insert) = if using_is_typed {
            (vec![1, 2], "ok")
        } else {
            (vec![1], "42501")
        };
        assert_eq!(ids(&core, T1, select), visible, "{alter}");
        assert_eq!(
            run(&core, T1, "INSERT INTO t VALUES (4, 3)"),
            insert,
            "{alter}"
        );
    }
}

/// 列・表の改名と型の変更、開き直しの後も、定義は作った時の計算のまま変わらない。
#[test]
fn rewrites_and_reopening_keep_the_arithmetic() {
    for typed in [false, true] {
        let path = unique_db_path("typed-def-rewrite");
        let _guard = CleanupGuard(path.clone());
        {
            let core = EngineCore::open(&path).expect("create");
            let create = |target: &str, sql: &str| {
                if typed {
                    ok(&core, T1, sql);
                } else {
                    create_float(&core, T1, target, sql);
                }
            };
            create(
                "CHECK \"ck\" ON TABLE \"t\"",
                "CREATE TABLE t (id INT PRIMARY KEY, a INT, k INT, p INT, CONSTRAINT ck CHECK (k / 2 = 1))",
            );
            create("INDEX \"ui\"", "CREATE UNIQUE INDEX ui ON t ((a / 2))");
            create(
                "POLICY \"p\" ON TABLE \"t\"",
                "CREATE POLICY p ON t FOR SELECT USING (p / 2 <> 4)",
            );
            ok(&core, T1, "CREATE POLICY w ON t FOR INSERT");
            ok(&core, T1, "ALTER TABLE t ENABLE ROW LEVEL SECURITY");
            // ポリシーが参照する列（`p`）は改名できないので、改名は `CHECK` と索引の列と表だけ。
            ok(&core, T1, "ALTER TABLE t RENAME COLUMN a TO z");
            ok(&core, T1, "ALTER TABLE t RENAME COLUMN k TO y");
            ok(&core, T1, "ALTER TABLE t RENAME TO r");
        }
        let core = EngineCore::open(&path).expect("reopen");
        ok(&core, T1, "INSERT INTO r VALUES (1, 2, 2, 2), (2, 9, 2, 9)");
        // `CHECK`: 3 / 2 は整数なら 1、倍精度なら 1.5。
        let check = run(&core, T1, "INSERT INTO r VALUES (3, 20, 3, 2)");
        assert_eq!(check, if typed { "ok" } else { "23514" }, "typed={typed}");
        // 一意の式索引: 2 と 3 は、整数なら同じキー、倍精度なら別のキー。
        let unique = run(&core, T1, "INSERT INTO r VALUES (4, 3, 2, 2)");
        assert_eq!(unique, if typed { "23505" } else { "ok" }, "typed={typed}");
        // ポリシー: 9 / 2 は整数なら 4 で見えない。
        let seen = ids(&core, T1, "SELECT id FROM r WHERE id < 3 ORDER BY id");
        assert_eq!(
            seen,
            if typed { vec![1] } else { vec![1, 2] },
            "typed={typed}"
        );
    }
}

/// ベクトル列を持つ表 `docs` を作る（可視性を指定した行を [`seed_doc`] で入れるため、SQL でなく Rust API を使う）。
fn open_docs(path: &std::path::Path) -> Storage {
    let storage = Storage::open(path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            "docs",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(2), false),
                ColumnDef::new("a", ColumnType::Integer, true),
                ColumnDef::new("k", ColumnType::Text, true),
            ],
        ))
        .expect("create docs");
    storage
}

fn seed_doc(storage: &Storage, tenant: &str, id: u64, vis: Visibility, a: i32) {
    engine::tenant::insert_typed_row(
        storage,
        "docs",
        &ctx(tenant),
        id,
        vis,
        &[
            Value::Vector(vec![1.0, id as f32]),
            Value::Integer(a),
            Value::Text(format!("k{id}")),
        ],
        &OperationId::parse(&format!("seed-{tenant}-{id}")).expect("op id"),
    )
    .expect("seed row");
}

/// ポリシーの式の評価は、評価する対象を自テナントの可視の行に限る。範囲外（`22003`）になる値を別テナントの行・
/// 自テナントの不可視の行が持っていても、どの経路の文も失敗しない。自分の可視の行が原因のときは PostgreSQL 17 と同じく
/// 失敗し、文言に行の値を含めない。
#[test]
fn policy_errors_come_only_from_rows_the_tenant_can_reach() {
    let path = unique_db_path("typed-def-policy-error");
    let _guard = CleanupGuard(path.clone());
    let storage = open_docs(&path);
    let insert = |tenant: &str, id, vis, a| seed_doc(&storage, tenant, id, vis, a);
    for id in 1..=3 {
        insert(T1, id, Visibility::Public, id as i32);
    }
    // 自テナントの、公開だけを見る文脈からは見えない行。
    insert(T1, 9, Visibility::Private, i32::MAX);
    insert(T2, 1, Visibility::Private, i32::MAX);
    insert(T2, 7, Visibility::Private, i32::MAX);
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    for tenant in [T1, T2] {
        ok(
            &core,
            tenant,
            "CREATE POLICY p ON docs USING (a + 1 > 0) WITH CHECK (a + 1 > 0)",
        );
        ok(&core, tenant, "ALTER TABLE docs ENABLE ROW LEVEL SECURITY");
        ok(&core, tenant, "ALTER TABLE docs FORCE ROW LEVEL SECURITY");
    }
    ok(&core, T1, "CREATE TABLE other (id INT PRIMARY KEY, a INT)");
    ok(&core, T1, "INSERT INTO other VALUES (1, 1), (2, 2)");
    ok(&core, T1, "CREATE VIEW v AS SELECT id, a FROM docs");
    let exec = |tenant: &str, public_only: bool, sql: &str| {
        let c = if public_only {
            PolicyContext::new(tenant).expect("valid tenant")
        } else {
            ctx(tenant)
        };
        core.execute_sql_in_session(&c, &mut session(), sql)
    };
    let statements = [
        "SELECT id, a FROM docs",
        "SELECT * FROM docs ORDER BY id LIMIT 1",
        "SELECT count(*) FROM docs",
        "SELECT max(a), sum(a) FROM docs",
        "SELECT k, count(*) FROM docs GROUP BY k",
        "SELECT DISTINCT k FROM docs",
        "SELECT id, row_number() OVER (ORDER BY id) FROM docs",
        "SELECT d.id FROM docs d JOIN other o ON o.id = d.id",
        "SELECT o.id FROM other o LEFT JOIN docs d ON o.id = d.id",
        "SELECT id FROM other WHERE id IN (SELECT id FROM docs)",
        "SELECT id FROM other o WHERE EXISTS (SELECT 1 FROM docs d WHERE d.id = o.id)",
        "SELECT (SELECT count(*) FROM docs) FROM other",
        "WITH w AS (SELECT id FROM docs) SELECT id FROM w",
        "SELECT a FROM docs UNION ALL SELECT a FROM other",
        "SELECT id FROM v",
        "SELECT id FROM docs ORDER BY embedding <=> '[1.0,0.0]' LIMIT 10",
        "SELECT id FROM docs WHERE k = 'k1' ORDER BY embedding <=> '[1.0,0.0]' LIMIT 10",
        "UPDATE docs SET k = 'x' WHERE k = 'k1' USING OPERATION_ID 'u1'",
        "UPDATE docs SET k = 'x' USING OPERATION_ID 'u2'",
        "UPDATE docs SET k = 'y' USING OPERATION_ID 'u3' PARTITIONED",
        "DELETE FROM docs WHERE k = 'absent' USING OPERATION_ID 'd1'",
        "DELETE FROM docs WHERE id = 3 USING OPERATION_ID 'd2'",
    ];
    for sql in statements {
        if let Err(e) = exec(T1, true, sql) {
            panic!("{sql}: {} {}", e.wire_code(), e.client_message());
        }
    }
    let mut failed = 0;
    for sql in statements {
        for (tenant, public_only) in [(T1, false), (T2, false)] {
            if tenant == T2 && (sql.contains("other") || sql.contains("FROM v")) {
                continue;
            }
            // 途中で行を絞って評価に至らない文もあるので、失敗した場合の形だけを確かめる。
            let sql = sql.replace("OPERATION_ID '", &format!("OPERATION_ID 'x{public_only}"));
            if let Err(e) = exec(tenant, public_only, &sql) {
                failed += 1;
                let msg = e.client_message();
                assert_eq!(e.wire_code(), "22003", "{tenant}: {sql}: {msg}");
                for leaked in ["2147483647", "a + 1", "tenant-", "k9", "k7"] {
                    assert!(!msg.contains(leaked), "{tenant}: {sql}: {msg}");
                }
            }
        }
    }
    assert!(failed > 25, "the policy must be evaluated: {failed}");
}

/// 別テナントの `Public` 行は、テナント境界が全テナントに見せる共有行（書けるのは Rust API だけ。
/// `docs/design/fixed-tenant-boundary.md`）。ポリシーの式は自分の可視の行と同じく評価し、`WHERE` に書いた同じ式と
/// 同じ結果になる。
#[test]
fn shared_public_rows_are_evaluated_like_visible_rows() {
    let path = unique_db_path("typed-def-policy-shared");
    let _guard = CleanupGuard(path.clone());
    let storage = open_docs(&path);
    seed_doc(&storage, T1, 1, Visibility::Private, 1);
    seed_doc(&storage, T2, 8, Visibility::Public, i32::MAX);
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let read = |sql: &str| run(&core, T1, sql);
    assert_eq!(
        ids(&core, T1, "SELECT a FROM docs ORDER BY a"),
        vec![1, i64::from(i32::MAX)]
    );
    assert_eq!(read("SELECT id FROM docs WHERE a + 1 > 0"), "22003");
    ok(&core, T1, "ALTER TABLE docs ENABLE ROW LEVEL SECURITY");
    ok(&core, T1, "ALTER TABLE docs FORCE ROW LEVEL SECURITY");
    // 以前の計算のポリシーでも、共有行のゼロ除算は同じく文を失敗させる。
    create_float(
        &core,
        T1,
        "POLICY \"p\" ON TABLE \"docs\"",
        "CREATE POLICY p ON docs USING (1 / (a - 2147483647) < 5)",
    );
    assert_eq!(read("SELECT id FROM docs"), "22012");
    ok(&core, T1, "DROP POLICY p ON docs");
    ok(&core, T1, "CREATE POLICY p ON docs USING (a + 1 > 0)");
    assert_eq!(read("SELECT id FROM docs"), "22003");
    ok(&core, T1, "ALTER POLICY p ON docs USING (id < 8 AND a > 0)");
    assert_eq!(ids(&core, T1, "SELECT a FROM docs"), vec![1]);
}

/// 以前の計算と新しい計算のポリシーが並ぶ表でも、時刻関数を含む分割 DML の再送は、ジョブを始めたときの時刻で続きを
/// 実行する。中断の間に 1 件だけ計算が変わったら、両方の計算が残っていても `22023` で拒否する（再送の判定の全体は
/// `tenant::partitioned_dml` の単体試験）。
#[test]
fn partitioned_dml_resumes_only_while_each_policy_keeps_its_arithmetic() {
    for replaced in [false, true] {
        let (core, _guard) = new_core(&format!("typed-def-partitioned-{replaced}"));
        ok(
            &core,
            T1,
            "CREATE TABLE r (id INT PRIMARY KEY, a INT, u TEXT UNIQUE, at TIMESTAMP)",
        );
        ok(
            &core,
            T1,
            "INSERT INTO r VALUES (1, 1, 'a', '2000-01-01 00:00:00'), (2, 2, 'b', '2000-01-01 00:00:00')",
        );
        ok(&core, T1, "ALTER TABLE r ENABLE ROW LEVEL SECURITY");
        for name in ["f1", "f2"] {
            create_float(
                &core,
                T1,
                &format!("POLICY \"{name}\" ON TABLE \"r\""),
                &format!("CREATE POLICY {name} ON r USING (a / 2 >= 0)"),
            );
        }
        ok(&core, T1, "CREATE POLICY t1 ON r USING (a / 2 >= 0)");
        // 2 チャンク目の一意性違反で中断させる。
        let sql = "UPDATE r SET at = now(), u = 'dup' WHERE a > 0 \
                   USING OPERATION_ID 'job' PARTITIONED CHUNK 1";
        assert_eq!(run(&core, T1, sql), "VD001");
        ok(&core, T1, "UPDATE r SET u = 'fixed' WHERE id = 1");
        if replaced {
            ok(&core, T1, "ALTER POLICY f2 ON r USING (a / 2 >= 0)");
        }
        let resent = run(&core, T1, sql);
        let times = "SELECT DISTINCT at FROM r";
        let distinct = match core.execute_sql_in_session(&ctx(T1), &mut session(), times) {
            Ok(SqlOutcome::Query(q)) => q.rows.len(),
            other => panic!("{times}: {other:?}"),
        };
        if replaced {
            assert_eq!((resent.as_str(), distinct), ("22023", 2));
        } else {
            assert_eq!((resent.as_str(), distinct), ("ok", 1));
        }
    }
}
