//! 計算の版の記録が無い保存される定義（`CHECK`・式索引・部分索引・行ポリシー・関数）が、記録の導入前と同じ
//! 計算を続けることの結合テスト（Issue #4647。TABLE-16・INDEX-10・INDEX-11・RLS-13・SQL-9 のポインタ。
//! 設計記録: `docs/design/stored-definition-arithmetic.md`）。
//!
//! 固定 DB `tests/fixtures/stored_float_arith/legacy.redb` と期待値 `expected.rs` は、記録の導入前のコミット
//! `a9a37a74d` のバイナリで作った（作り方は `examples/stored_arith_fixture.rs` の冒頭）。期待値は現在のバイナリの
//! 出力ではないので、現在の計算が変わると必ず落ちる。固定 DB は一時ディレクトリへ複製して開く。
//!
//! あわせて、計算の版の対象に含めていない 2 つの前提を固定する: `CHECK`・索引・ポリシーから利用者の関数を
//! 呼べないこと（関数の版がほかの定義へ波及しない）と、トリガーの `WHEN` が既に整数の算術であること。

use crate::temp_db::{unique_db_path, CleanupGuard};
use engine::core::{EngineCore, RestoredArithmetic};
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::Visibility;

#[path = "../fixtures/stored_float_arith/expected.rs"]
mod expected;
#[path = "../fixtures/stored_float_arith/statements.rs"]
mod statements;

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/stored_float_arith/legacy.redb"
);

/// 文を 1 つ実行し、生成器（`examples/stored_arith_fixture.rs` の `run`）と同じ形の文字列にする。
fn run(core: &EngineCore, tenant: &str, sql: &str) -> String {
    let ctx = PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant");
    let mut session = SessionState::default();
    session.allow_ddl();
    core.load_session_udfs(&ctx, &mut session)
        .expect("load the function catalog");
    match core.execute_sql_in_session(&ctx, &mut session, sql) {
        Ok(SqlOutcome::Query(q)) => {
            let cells: Vec<_> = q.rows.iter().map(|r| r.cells.clone()).collect();
            format!("rows:{cells:?}")
        }
        Ok(_) => "ok".to_string(),
        Err(e) => format!("err:{}", e.wire_code()),
    }
}

/// 導入前のバイナリが作った DB で、検査・索引・見える行・関数の結果が、導入前のバイナリの記録と一致する。
#[test]
fn definitions_without_a_version_record_keep_the_recorded_results() {
    let original = std::fs::read(FIXTURE).expect("read the fixture");
    let path = unique_db_path("stored-float-arith");
    let _guard = CleanupGuard(path.clone());
    std::fs::write(&path, &original).expect("copy the fixture");
    let core = EngineCore::open(&path).expect("open the copy");
    assert_eq!(statements::PROBES.len(), expected::EXPECTED.len());
    for ((tenant, sql), want) in statements::PROBES.iter().zip(expected::EXPECTED) {
        assert_eq!(run(&core, tenant, sql), *want, "{tenant}: {sql}");
    }
    drop(core);
    assert!(
        std::fs::read(FIXTURE).expect("read the fixture") == original,
        "the fixture in the repository must not change"
    );
}

/// 式を持つ定義を、版の記録が無い論理ダンプの復元と同じ入口で作り直しても、同じ結果になる（新しく作る定義の計算が
/// 変わっても、以前のダンプの定義は以前の計算のまま戻る）。
#[test]
fn definitions_restored_without_a_version_give_the_recorded_results() {
    let path = unique_db_path("stored-float-arith-new");
    let _guard = CleanupGuard(path.clone());
    let core = EngineCore::open(&path).expect("create");
    for (tenant, sql) in statements::SETUP {
        let has_expression = [
            "CREATE TABLE",
            "CREATE INDEX",
            "CREATE UNIQUE",
            "CREATE POLICY",
        ]
        .iter()
        .any(|p| sql.starts_with(p));
        if !has_expression {
            assert_eq!(run(&core, tenant, sql), "ok", "{tenant}: {sql}");
            continue;
        }
        let ctx =
            PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
                .expect("valid tenant");
        let mut session = SessionState::default();
        session.allow_ddl();
        core.restore_definition(&ctx, &mut session, sql, RestoredArithmetic::Unrecorded)
            .unwrap_or_else(|e| panic!("{tenant}: {sql}: {e}"));
    }
    for ((tenant, sql), want) in statements::PROBES.iter().zip(expected::EXPECTED) {
        assert_eq!(run(&core, tenant, sql), *want, "{tenant}: {sql}");
    }
}

/// `CHECK`・索引の式と述語・ポリシーは利用者の関数を呼べない。呼べると、関数の作り直しで計算が変わりうる。
// intentional: docs/design/stored-definition-arithmetic.md, docs/design/expression-index.md
#[test]
fn stored_definitions_cannot_call_user_functions() {
    let path = unique_db_path("stored-arith-no-udf");
    let _guard = CleanupGuard(path.clone());
    let core = EngineCore::open(&path).expect("create");
    for sql in [
        "CREATE TABLE t (id INT PRIMARY KEY, a INT)",
        "CREATE FUNCTION f_decl(x) AS x / 2",
        "CREATE FUNCTION f_sql(x INT) RETURNS INT LANGUAGE sql IMMUTABLE AS 'SELECT x / 2'",
        "CREATE FUNCTION f_pl(x INT) RETURNS INT LANGUAGE plpgsql IMMUTABLE \
         AS $$ BEGIN RETURN x / 2; END $$",
        "CREATE POLICY p_ok ON t USING (a / 2 = 1)",
    ] {
        assert_eq!(run(&core, "t1", sql), "ok", "{sql}");
    }
    for f in ["f_decl", "f_sql", "f_pl"] {
        assert!(
            run(&core, "t1", &format!("SELECT {f}(3)")).starts_with("rows:"),
            "{f} is callable from a statement"
        );
        for sql in [
            format!("CREATE TABLE u (id INT PRIMARY KEY, a INT, CHECK ({f}(a) = 1))"),
            format!("CREATE TABLE u (id INT PRIMARY KEY, a INT CHECK (abs({f}(a)) = 1))"),
            format!("ALTER TABLE t ADD CONSTRAINT c CHECK ({f}(a) = 1)"),
            format!("CREATE INDEX i ON t (({f}(a)))"),
            format!("CREATE UNIQUE INDEX i ON t ((abs({f}(a))))"),
            format!("CREATE INDEX i ON t (a) WHERE {f}(a) = 1"),
            format!("CREATE UNIQUE INDEX i ON t (a) WHERE a > 0 AND {f}(a) = 1"),
            format!("CREATE POLICY p ON t USING ({f}(a) = 1)"),
            format!("CREATE POLICY p ON t FOR INSERT WITH CHECK ({f}(a) = 1)"),
            format!("ALTER POLICY p_ok ON t USING ({f}(a) = 1)"),
            format!("ALTER POLICY p_ok ON t WITH CHECK (abs({f}(a)) = 1)"),
        ] {
            // `CHECK` は構文段（`42601`）、索引は作成時の検査（`0A000`）、ポリシーは空の関数表での束縛（`42883`）で拒否する。
            let want = if sql.contains("CHECK (") && !sql.contains("POLICY") {
                "err:42601"
            } else if sql.contains("INDEX") {
                "err:0A000"
            } else {
                "err:42883"
            };
            assert_eq!(run(&core, "t1", &sql), want, "{sql}");
        }
    }
}

/// トリガーの `WHEN` は整数どうしの除算を整数で計算する（`3 / 2` は 1）。保存される条件だが計算の版は持たない。
#[test]
fn trigger_when_uses_integer_arithmetic() {
    let path = unique_db_path("stored-arith-trigger-when");
    let _guard = CleanupGuard(path.clone());
    let core = EngineCore::open(&path).expect("create");
    for sql in [
        // 共有の `public` の表にはトリガーを作れないので、テナントの SCHEMA に置く。
        "CREATE SCHEMA s",
        "CREATE TABLE s.t (id INT PRIMARY KEY, a INT)",
        "CREATE TABLE audit (n INT, a INT)",
        "CREATE FUNCTION rec() RETURNS trigger LANGUAGE plpgsql \
         AS $$ BEGIN INSERT INTO audit (n, a) VALUES (NEW.id, NEW.a); RETURN NEW; END $$",
        "CREATE TRIGGER tr AFTER INSERT ON s.t FOR EACH ROW WHEN (NEW.a / 2 = 1) \
         EXECUTE FUNCTION rec()",
        "INSERT INTO s.t (id, a) VALUES (1, 1), (2, 2), (3, 3), (4, 4), (5, -3)",
    ] {
        assert_eq!(run(&core, "t1", sql), "ok", "{sql}");
    }
    assert_eq!(
        run(&core, "t1", "SELECT n FROM audit ORDER BY n"),
        run(
            &core,
            "t1",
            "SELECT id FROM s.t WHERE id IN (2, 3) ORDER BY id"
        ),
    );
}
