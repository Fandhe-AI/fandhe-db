//! 大文字と小文字だけが違う名前（`val` と `"Val"`、`t` と `"T"`）が並ぶときに、別の列・表を対象にしないことの
//! 結合テスト（Issue #4697。設計記録は `docs/design/identifier-case-folding.md`）。
//!
//! 期待値は `postgres:17.11` の実測。PG と違う値を期待するテストは、その旨と理由を各テストに書く。
//! 引用符なしの名前の読み方（#4705）と引用符つきの修飾名の受理（#4702）は対象にしない。

use std::sync::Arc;

use super::EngineCore;
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::recovery::required_op_id::LedgerMode;
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::exec::Cell;
use crate::sql::mode::SessionState;
use crate::sql::SqlOutcome;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use crate::trigger::call::PlpgsqlTriggerInvoker;

fn ctx() -> PolicyContext {
    PolicyContext::with_visibilities("t1", [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_ledger_mode(LedgerMode::Optional)
        .with_trigger_invoker_for_test(Arc::new(PlpgsqlTriggerInvoker));
    (core, guard)
}

fn session() -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant("t1"));
    s.allow_ddl();
    s
}

fn run(core: &EngineCore, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_session(&ctx(), &mut session(), sql)
}

/// 本体 `body` の関数を作り、同じセッションで呼ぶ（関数の登録はセッションに入る）。
fn call(core: &EngineCore, body: &str) -> Result<i64, String> {
    let mut s = session();
    let create =
        format!("CREATE OR REPLACE FUNCTION g() RETURNS INTEGER LANGUAGE plpgsql AS $$ {body} $$");
    core.execute_sql_in_session(&ctx(), &mut s, &create)
        .unwrap_or_else(|e| panic!("{create}: {e:?}"));
    match core.execute_sql_in_session(&ctx(), &mut s, "SELECT g()") {
        Ok(SqlOutcome::Query(q)) => match q.rows.first().and_then(|r| r.cells.first()) {
            Some(Cell::SignedInteger(v)) => Ok(*v),
            other => panic!("{body}: unexpected {other:?}"),
        },
        Ok(other) => panic!("{body}: unexpected {other:?}"),
        Err(e) => Err(e.wire_code().to_string()),
    }
}

fn ok(core: &EngineCore, sqls: &[&str]) {
    for sql in sqls {
        run(core, sql).unwrap_or_else(|e| panic!("{sql} must succeed, got {e:?}"));
    }
}

fn code(core: &EngineCore, sql: &str) -> String {
    match run(core, sql) {
        Ok(_) => "ok".to_string(),
        Err(e) => e.wire_code().to_string(),
    }
}

/// 疑似列 `id` を持つ従来方式の表を作る（データ変更 CTE は、まだこの方式の表だけを受理する）。
fn legacy_table(core: &EngineCore, sql: &str) {
    let tokens = crate::sql::lexer::tokenize(sql).expect("tokenize");
    let stmt = crate::sql::allowlist::validate_create_table_tokens_with_implicit_id(&tokens)
        .expect("legacy CREATE TABLE");
    let mut s = SessionState::default();
    s.allow_ddl();
    core.execute_parsed_in_session(&ctx(), &mut s, &super::ParsedSql::CreateTable(stmt))
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

/// 全行の整数セル（NULL は `None`）。
fn grid(core: &EngineCore, sql: &str) -> Vec<Vec<Option<i64>>> {
    match run(core, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}")) {
        SqlOutcome::Query(q) => q
            .rows
            .into_iter()
            .map(|r| {
                r.cells
                    .iter()
                    .map(|c| match c {
                        Cell::SignedInteger(v) => Some(*v),
                        Cell::Integer(v) => Some(i64::try_from(*v).expect("fits")),
                        Cell::Null => None,
                        other => panic!("{sql}: unexpected {other:?}"),
                    })
                    .collect()
            })
            .collect(),
        other => panic!("{sql}: expected query, got {other:?}"),
    }
}

fn row(vals: &[i64]) -> Vec<Option<i64>> {
    vals.iter().copied().map(Some).collect()
}

/// SCHEMA `s` の表 `s.tt (<cols>)` と、本体 `body` の行トリガ（`spec` は時期とイベント）を作る。
fn with_trigger(core: &EngineCore, cols: &str, spec: &str, body: &str) {
    ok(
        core,
        &[
            "CREATE SCHEMA s",
            &format!("CREATE TABLE s.tt ({cols})"),
            &format!("CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ {body} $$"),
            &format!("CREATE TRIGGER trg {spec} ON s.tt FOR EACH ROW EXECUTE FUNCTION f()"),
        ],
    );
}

// ---- PL/pgSQL のレコードの列 ----

/// 引用符つきの代入先は、列の並びによらず綴りどおりの列に書く。引用符なしは小文字の列のまま。
#[test]
fn quoted_new_field_assignment_writes_the_exact_column() {
    for (label, cols) in [
        (
            "case-new-lower-first",
            "n INTEGER, val INTEGER, \"Val\" INTEGER",
        ),
        (
            "case-new-upper-first",
            "n INTEGER, \"Val\" INTEGER, val INTEGER",
        ),
    ] {
        let (core, _g) = new_core(label);
        with_trigger(
            &core,
            cols,
            "BEFORE INSERT",
            "BEGIN NEW.\"Val\" := 88; NEW.VAL := 7; RETURN NEW; END",
        );
        ok(
            &core,
            &["INSERT INTO s.tt (n, val, \"Val\") VALUES (1, 10, 20)"],
        );
        assert_eq!(
            grid(&core, "SELECT val, \"Val\" FROM s.tt"),
            vec![row(&[7, 88])],
            "{label}"
        );
    }
}

/// 代入以外の書き込み先（`GET DIAGNOSTICS`・問い合わせの `FOR`）も同じ規則で引く。
#[test]
fn quoted_new_field_is_exact_in_every_target_position() {
    for (label, body, want) in [
        (
            "case-new-diag",
            "BEGIN PERFORM 1; GET DIAGNOSTICS NEW.\"Val\" = ROW_COUNT; RETURN NEW; END",
            1,
        ),
        (
            "case-new-for",
            "BEGIN FOR NEW.\"Val\" IN SELECT 43 AS x LOOP NULL; END LOOP; RETURN NEW; END",
            43,
        ),
    ] {
        let (core, _g) = new_core(label);
        with_trigger(
            &core,
            "n INTEGER, val INTEGER, \"Val\" INTEGER",
            "BEFORE INSERT",
            body,
        );
        ok(
            &core,
            &["INSERT INTO s.tt (n, val, \"Val\") VALUES (1, 5, 6)"],
        );
        assert_eq!(
            grid(&core, "SELECT val, \"Val\" FROM s.tt"),
            vec![row(&[5, want])],
            "{label}"
        );
    }
}

/// `EXECUTE ... INTO` の対象も綴りどおりの列に書く（小文字の列は NULL のまま）。
#[test]
fn quoted_rowtype_field_is_exact_in_execute_into() {
    let (core, _g) = new_core("case-rowtype-execute");
    ok(
        &core,
        &["CREATE TABLE ty (n INTEGER, val INTEGER, \"Val\" INTEGER)"],
    );
    let body = "DECLARE r ty%ROWTYPE; BEGIN r.val := 1; EXECUTE 'SELECT 42' INTO r.\"Val\"; \
                RETURN r.val; END";
    assert_eq!(call(&core, body), Ok(1));
}

/// `"Val"` だけの表でも、引用符つきの代入が届く。引用符なしは PG と同じく `42703`。
#[test]
fn quoted_assignment_reaches_a_mixed_case_only_column() {
    let (core, _g) = new_core("case-upper-only");
    with_trigger(
        &core,
        "n INTEGER, \"Val\" INTEGER",
        "BEFORE INSERT",
        "BEGIN IF NEW.n = 1 THEN NEW.\"Val\" := 5; ELSE NEW.Val := 5; END IF; RETURN NEW; END",
    );
    ok(&core, &["INSERT INTO s.tt (n, \"Val\") VALUES (1, 1)"]);
    assert_eq!(grid(&core, "SELECT \"Val\" FROM s.tt"), vec![row(&[5])]);
    assert_eq!(
        code(&core, "INSERT INTO s.tt (n, \"Val\") VALUES (2, 1)"),
        "42703"
    );
}

/// 大小だけ違う列が無い表では、`"Val"`／`VAL` が今までどおり `val` に届く。
/// PG 17.11 は `"Val"` を `42703` にする。既存の関数を壊さないために残す差（#4705 で揃える）。
#[test]
fn quoted_assignment_keeps_working_without_case_variants() {
    let (core, _g) = new_core("case-lower-only");
    with_trigger(
        &core,
        "n INTEGER, val INTEGER",
        "BEFORE INSERT",
        "BEGIN IF NEW.n = 1 THEN NEW.\"Val\" := 5; ELSE NEW.VAL := 6; END IF; RETURN NEW; END",
    );
    ok(
        &core,
        &[
            "INSERT INTO s.tt (n, val) VALUES (1, 1)",
            "INSERT INTO s.tt (n, val) VALUES (2, 1)",
        ],
    );
    assert_eq!(
        grid(&core, "SELECT val FROM s.tt ORDER BY n"),
        vec![row(&[5]), row(&[6])]
    );
}

/// 完全一致が無く、大小だけ違う列が複数あるときは、黙って `val` に書かず `42703`。
#[test]
fn quoted_assignment_with_several_case_variants_is_rejected() {
    let (core, _g) = new_core("case-ambiguous");
    with_trigger(
        &core,
        "n INTEGER, val INTEGER, \"Val\" INTEGER",
        "BEFORE INSERT",
        "BEGIN NEW.\"VAL\" := 5; RETURN NEW; END",
    );
    assert_eq!(
        code(&core, "INSERT INTO s.tt (n, val, \"Val\") VALUES (1, 1, 2)"),
        "42703"
    );
    assert!(grid(&core, "SELECT n FROM s.tt").is_empty());
}

/// 引用符なしの `NEW`／`OLD` の読み取りは小文字の列に当たる（PG と同じ）。
#[test]
fn unquoted_reads_use_the_lowercase_column() {
    let (core, _g) = new_core("case-unquoted-read");
    with_trigger(
        &core,
        "n INTEGER, \"Val\" INTEGER, val INTEGER, a INTEGER, b INTEGER",
        "BEFORE UPDATE",
        "BEGIN NEW.a := OLD.Val; NEW.b := NEW.VAL; RETURN NEW; END",
    );
    ok(
        &core,
        &[
            "INSERT INTO s.tt (n, \"Val\", val) VALUES (1, 100, 1)",
            "UPDATE s.tt SET val = 2 WHERE n = 1",
        ],
    );
    assert_eq!(
        grid(&core, "SELECT a, b, \"Val\" FROM s.tt"),
        vec![row(&[1, 2, 100])]
    );
}

/// 式と `SELECT ... INTO` の引用符つきの修飾名は、別の列を読み書きせずに拒否する。
/// PG 17.11 は受理する（受理は #4702 の範囲）。
#[test]
fn quoted_qualified_names_in_sql_text_stay_rejected() {
    let (core, _g) = new_core("case-quoted-sql");
    ok(&core, &["CREATE TABLE ty (val INTEGER, \"Val\" INTEGER)"]);
    for (i, body) in [
        "DECLARE r ty%ROWTYPE; BEGIN RETURN r.\"Val\"; END",
        "DECLARE r ty%ROWTYPE; BEGIN SELECT 41 INTO r.\"Val\"; RETURN 1; END",
    ]
    .iter()
    .enumerate()
    {
        assert_eq!(
            code(
                &core,
                &format!("CREATE FUNCTION q{i}() RETURNS INTEGER LANGUAGE plpgsql AS $$ {body} $$")
            ),
            "42601",
            "{body}"
        );
    }
}

// ---- `%TYPE`・`%ROWTYPE` ----

/// 先に並ぶ `"Val"` ではなく、綴りどおりの列の型になる。TEXT の列なら `'x'` を受け、INTEGER の列なら拒む。
#[test]
fn percent_type_uses_the_exact_column() {
    let (core, _g) = new_core("case-percent-type");
    ok(&core, &["CREATE TABLE ty (\"Val\" TEXT, val INTEGER)"]);
    for (ty, want) in [
        ("ty.val%TYPE", Err("22P02")),
        ("ty.\"Val\"%TYPE", Ok(1)),
        ("ty.\"VAL\"%TYPE", Err("42703")),
    ] {
        assert_eq!(
            call(
                &core,
                &format!("DECLARE a {ty}; BEGIN a := 'x'; RETURN 1; END")
            ),
            want.map_err(str::to_string),
            "{ty}"
        );
    }
}

/// `"T"%ROWTYPE` は `t` ではなく `"T"` の列を持つ。
#[test]
fn percent_rowtype_uses_the_exact_table() {
    let (core, _g) = new_core("case-percent-rowtype");
    ok(
        &core,
        &[
            "CREATE TABLE \"T\" (x INTEGER)",
            "CREATE TABLE t (y INTEGER)",
        ],
    );
    let body = "DECLARE r \"T\"%ROWTYPE; BEGIN r.x := 3; RETURN r.x; END";
    assert_eq!(call(&core, body), Ok(3));
}

// ---- トリガの `WHEN`・`UPDATE OF` ----

/// 定義時の列の検査が、発火時に読む列と同じ列を見る。
#[test]
fn trigger_when_definition_checks_the_column_it_reads() {
    let (core, _g) = new_core("case-when");
    ok(
        &core,
        &[
            "CREATE SCHEMA s",
            "CREATE TABLE s.w (n INTEGER, \"Val\" INTEGER, val INTEGER, \"G\" INTEGER, \
             g INTEGER GENERATED ALWAYS AS (val * 2) STORED, m INTEGER)",
            "CREATE TABLE s.up (n INTEGER, \"Val\" INTEGER)",
            "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ \
             BEGIN NEW.m := 1; RETURN NEW; END $$",
        ],
    );
    let when = |table: &str, cond: &str| {
        format!(
            "CREATE TRIGGER w1 BEFORE INSERT ON s.{table} FOR EACH ROW WHEN ({cond}) \
             EXECUTE FUNCTION f()"
        )
    };
    // 発火時に読むのは生成列 `g`（BEFORE では未計算）。
    assert_eq!(code(&core, &when("w", "NEW.G > 5")), "42P17");
    // 発火時に必ず `42703` になる条件は、定義の時点で断る。
    assert_eq!(code(&core, &when("up", "NEW.Val > 5")), "42703");
    ok(
        &core,
        &[
            &when("w", "NEW.Val > 5"),
            "INSERT INTO s.w (n, \"Val\", val) VALUES (1, 9, 1)",
            "INSERT INTO s.w (n, \"Val\", val) VALUES (2, 1, 9)",
        ],
    );
    assert_eq!(
        grid(&core, "SELECT n, m FROM s.w ORDER BY n"),
        vec![vec![Some(1), None], vec![Some(2), Some(1)]]
    );
}

/// `UPDATE OF "Val"` は `"Val"` の更新だけで発火する。
#[test]
fn update_of_matches_the_exact_column() {
    let (core, _g) = new_core("case-update-of");
    with_trigger(
        &core,
        "n INTEGER, val INTEGER, \"Val\" INTEGER, c INTEGER",
        "BEFORE UPDATE OF \"Val\"",
        "BEGIN NEW.c := OLD.c + 1; RETURN NEW; END",
    );
    ok(
        &core,
        &[
            "INSERT INTO s.tt (n, val, \"Val\", c) VALUES (1, 1, 1, 0)",
            "UPDATE s.tt SET val = 2 WHERE n = 1",
        ],
    );
    assert_eq!(grid(&core, "SELECT c FROM s.tt"), vec![row(&[0])]);
    ok(&core, &["UPDATE s.tt SET \"Val\" = 2 WHERE n = 1"]);
    assert_eq!(grid(&core, "SELECT c FROM s.tt"), vec![row(&[1])]);
}

// ---- 表の名前 ----

/// 大小だけ違う 2 つの子表へ連鎖しても、両方の先の遅延 FK を検査する（どちらの孫が違反しても `23503`）。
#[test]
fn cascade_to_case_variant_children_checks_both_deferred_foreign_keys() {
    let (core, _g) = new_core("case-cascade");
    ok(
        &core,
        &[
            "CREATE SCHEMA s",
            "CREATE TABLE s.tt (n INTEGER)",
            "CREATE TABLE lp (k BIGINT PRIMARY KEY)",
            "CREATE TABLE \"Lc\" (k BIGINT PRIMARY KEY, p BIGINT REFERENCES lp ON DELETE CASCADE)",
            "CREATE TABLE lc (k BIGINT PRIMARY KEY, p BIGINT REFERENCES lp ON DELETE CASCADE)",
            "CREATE TABLE g1 (c BIGINT REFERENCES \"Lc\" DEFERRABLE INITIALLY DEFERRED)",
            "CREATE TABLE g2 (c BIGINT REFERENCES lc DEFERRABLE INITIALLY DEFERRED)",
            "INSERT INTO lp (k) VALUES (1)",
            "INSERT INTO lp (k) VALUES (2)",
            "INSERT INTO \"Lc\" (k, p) VALUES (1, 1)",
            "INSERT INTO lc (k, p) VALUES (2, 2)",
            "INSERT INTO g1 (c) VALUES (1)",
            "INSERT INTO g2 (c) VALUES (2)",
            "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ \
             BEGIN DELETE FROM lp WHERE k = NEW.n; RETURN NEW; END $$",
            "CREATE TRIGGER trg AFTER INSERT ON s.tt FOR EACH ROW EXECUTE FUNCTION f()",
        ],
    );
    // 参照元の列挙順によらず、両方の子表を検査する。
    assert_eq!(code(&core, "INSERT INTO s.tt (n) VALUES (1)"), "23503");
    assert_eq!(code(&core, "INSERT INTO s.tt (n) VALUES (2)"), "23503");
    assert_eq!(grid(&core, "SELECT count(*) FROM lp"), vec![row(&[2])]);
}

/// データ変更 CTE の「先の副文が書いた行」は表ごとに数え、大小だけ違う表の同じ id の行を飛ばさない。
#[test]
fn data_modifying_cte_does_not_skip_rows_of_a_case_variant_table() {
    let (core, _g) = new_core("case-dm-cte");
    legacy_table(&core, "CREATE TABLE \"T\" (v INTEGER)");
    legacy_table(&core, "CREATE TABLE t (v INTEGER)");
    ok(
        &core,
        &[
            "INSERT INTO \"T\" (id, v) VALUES (1, 0)",
            "INSERT INTO t (id, v) VALUES (1, 0)",
            "WITH a AS (UPDATE \"T\" SET v = 1 WHERE id = 1 RETURNING id), \
             b AS (UPDATE t SET v = 2 WHERE id = 1 RETURNING id) SELECT id FROM b",
        ],
    );
    assert_eq!(grid(&core, "SELECT v FROM \"T\""), vec![row(&[1])]);
    assert_eq!(grid(&core, "SELECT v FROM t"), vec![row(&[2])]);
    ok(
        &core,
        &[
            "WITH a AS (INSERT INTO \"T\" (id, v) VALUES (2, 0) RETURNING id), \
             b AS (DELETE FROM t WHERE v = 2 RETURNING id) SELECT id FROM b",
        ],
    );
    assert_eq!(grid(&core, "SELECT count(*) FROM t"), vec![row(&[0])]);
}

/// `SKIP LOCKED` の空の結果の前の検査は、大小だけ違う 2 つの表の両方に掛かる（PG と同じ `42501`）。
/// 書き込みの占有があり、片方の表を使われない CTE だけが読む形は、この検査だけが頼り（ほかの形は、
/// 内側の問い合わせの評価が先に同じエラーを出す）。
#[test]
fn skip_locked_checks_row_security_of_both_case_variant_tables() {
    let (core, _g) = new_core("case-skip-locked");
    ok(
        &core,
        &[
            "CREATE TABLE \"T\" (id BIGINT PRIMARY KEY, v INTEGER)",
            "CREATE TABLE t (id BIGINT PRIMARY KEY, v INTEGER)",
            "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
            "CREATE POLICY p ON t FOR ALL USING (true) WITH CHECK (true)",
        ],
    );
    let mut holder = session();
    let mut ht = core.new_session_transaction();
    for sql in ["BEGIN", "SELECT id FROM \"T\" FOR UPDATE"] {
        core.execute_sql_in_txn(&ctx(), &mut holder, &mut ht, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let mut off = session();
    core.execute_sql_in_session(&ctx(), &mut off, "SET row_security = off")
        .expect("set");
    for q in [
        "WITH c AS (SELECT id FROM t) SELECT id FROM \"T\" FOR UPDATE SKIP LOCKED",
        "SELECT id FROM \"T\" WHERE id IN (SELECT id FROM t) FOR UPDATE SKIP LOCKED",
        "SELECT a.id FROM \"T\" a WHERE EXISTS (SELECT 1 FROM t b WHERE b.id = a.id) \
         FOR UPDATE SKIP LOCKED",
    ] {
        match core.execute_sql_in_session(&ctx(), &mut off, q) {
            Err(e) => assert_eq!(e.wire_code(), "42501", "{q}"),
            Ok(o) => panic!("{q} must fail, got {o:?}"),
        }
    }
}

// ---- 列の名前 ----

/// LATERAL の外側参照は、先に並ぶ `"K"` ではなく綴りどおりの `k` に当たる（修飾・非修飾とも）。
#[test]
fn lateral_outer_reference_binds_the_exact_column() {
    let (core, _g) = new_core("case-lateral");
    ok(
        &core,
        &[
            "CREATE TABLE lx (id BIGINT PRIMARY KEY, \"K\" INTEGER, k INTEGER)",
            "CREATE TABLE ly (id BIGINT PRIMARY KEY, z INTEGER)",
            "INSERT INTO lx (id, \"K\", k) VALUES (1, 100, 5)",
            "INSERT INTO ly (id, z) VALUES (1, 5)",
            "INSERT INTO ly (id, z) VALUES (2, 100)",
        ],
    );
    for q in [
        "SELECT s.id FROM lx, LATERAL (SELECT ly.id FROM ly WHERE ly.z = lx.k) s",
        "SELECT s.id FROM lx, LATERAL (SELECT ly.id FROM ly WHERE ly.z = k) s",
    ] {
        assert_eq!(grid(&core, q), vec![row(&[1])], "{q}");
    }
}

/// 綴りどおりの列が無く、大小だけ違う列が複数ある外側参照は、先に並ぶ列を読まずに `42703` にする。
/// 1 つだけなら本 DB はその列を読む（PG は引用符なしの `VAL` を小文字の `val` と読む）。
// tracked: #4705
#[test]
fn lateral_outer_reference_with_several_case_variants_is_rejected() {
    let (core, _g) = new_core("case-lateral-ambiguous");
    ok(
        &core,
        &[
            "CREATE TABLE lx (id BIGINT PRIMARY KEY, \"Val\" INTEGER, val INTEGER)",
            "CREATE TABLE l1 (id BIGINT PRIMARY KEY, val INTEGER)",
            "CREATE TABLE lu (id BIGINT PRIMARY KEY, \"Arr\" INTEGER[], arr INTEGER[])",
            "CREATE TABLE ly (id BIGINT PRIMARY KEY, z INTEGER)",
            "INSERT INTO lx (id, \"Val\", val) VALUES (1, 100, 5)",
            "INSERT INTO l1 (id, val) VALUES (1, 5)",
            "INSERT INTO ly (id, z) VALUES (1, 5)",
            "INSERT INTO ly (id, z) VALUES (2, 100)",
        ],
    );
    for q in [
        "SELECT s.id FROM lx, LATERAL (SELECT ly.id FROM ly WHERE ly.z = lx.VAL) s",
        "SELECT s.id FROM lx, LATERAL (SELECT ly.id FROM ly WHERE ly.z = VAL) s",
        "SELECT u.x FROM lu, LATERAL unnest(lu.ARR) AS u(x)",
        "SELECT u.x FROM lu, LATERAL unnest(ARR) AS u(x)",
        // LATERAL でない列参照も同じ。
        "SELECT lx.VAL FROM lx",
    ] {
        assert_eq!(code(&core, q), "42703", "{q}");
    }
    let q = "SELECT s.id FROM l1, LATERAL (SELECT ly.id FROM ly WHERE ly.z = l1.VAL) s";
    assert_eq!(grid(&core, q), vec![row(&[1])]);
}

/// LATERAL の外側参照は、列の並び順によらず、LATERAL でない列参照と同じ列を読む。
#[test]
fn lateral_outer_reference_reads_the_same_column_as_a_plain_reference() {
    let (core, _g) = new_core("case-lateral-plain");
    ok(
        &core,
        &[
            "CREATE TABLE a1 (id BIGINT PRIMARY KEY, k INTEGER, \"K\" INTEGER)",
            "CREATE TABLE a2 (id BIGINT PRIMARY KEY, \"K\" INTEGER, k INTEGER)",
            "CREATE TABLE lb (id BIGINT PRIMARY KEY, n INTEGER)",
            "INSERT INTO a1 (id, k, \"K\") VALUES (1, 10, 20)",
            "INSERT INTO a2 (id, k, \"K\") VALUES (1, 10, 20)",
            "INSERT INTO lb (id, n) VALUES (1, 10)",
            "INSERT INTO lb (id, n) VALUES (2, 20)",
        ],
    );
    for table in ["a1", "a2"] {
        for (col, want) in [("k", 10), ("K", 20)] {
            let plain = format!("SELECT a.{col} FROM {table} a");
            assert_eq!(grid(&core, &plain), vec![row(&[want])], "{plain}");
            let lateral = format!(
                "SELECT s.n FROM {table} a, LATERAL (SELECT lb.n FROM lb WHERE lb.n = a.{col}) s"
            );
            assert_eq!(grid(&core, &lateral), vec![row(&[want])], "{lateral}");
        }
    }
}

/// `CHECK` が使う列は落とせず、使わない大小違いの列は落とせる（PG は使う列の `DROP COLUMN` で制約ごと落とす。
/// 本 DB は従来どおり拒否する）。
#[test]
fn check_dependency_records_only_the_exact_column() {
    let (core, _g) = new_core("case-check");
    ok(
        &core,
        &[
            "CREATE TABLE c1 (id BIGINT PRIMARY KEY, \"Val\" INTEGER, val INTEGER, CHECK (val > 0))",
            "CREATE TABLE c2 (id BIGINT PRIMARY KEY, \"Val\" INTEGER, val INTEGER, \
             CHECK (val * 2 > 0))",
        ],
    );
    for t in ["c1", "c2"] {
        assert_eq!(
            code(&core, &format!("ALTER TABLE {t} DROP COLUMN val")),
            "2BP01",
            "{t}"
        );
        ok(&core, &[&format!("ALTER TABLE {t} DROP COLUMN \"Val\"")]);
        ok(
            &core,
            &[&format!("INSERT INTO {t} (id, val) VALUES (1, 1)")],
        );
        assert_eq!(
            code(&core, &format!("INSERT INTO {t} (id, val) VALUES (2, -1)")),
            "23514",
            "{t}"
        );
    }
}

/// `WHEN` が読む列の依存（`DROP COLUMN` の拒否）も、発火時に読む小文字の列で数える。
// intentional: docs/design/trigger-catalog.md
#[test]
fn trigger_when_dependency_follows_the_column_it_reads() {
    let (core, _g) = new_core("case-when-dep");
    ok(
        &core,
        &[
            "CREATE SCHEMA s",
            "CREATE TABLE s.d (n INTEGER, \"Val\" INTEGER, val INTEGER)",
            "CREATE TABLE s.lo (n INTEGER, val INTEGER)",
            "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END $$",
            "CREATE TRIGGER w1 BEFORE INSERT ON s.d FOR EACH ROW WHEN (NEW.Val > 5) \
             EXECUTE FUNCTION f()",
            // `val` だけの表の `NEW.VAL` も PG と同じく作れて、`val` を読む。
            "CREATE TRIGGER w1 BEFORE INSERT ON s.lo FOR EACH ROW WHEN (NEW.VAL > 5) \
             EXECUTE FUNCTION f()",
            "INSERT INTO s.lo (n, val) VALUES (1, 9)",
            "INSERT INTO s.lo (n, val) VALUES (2, 1)",
        ],
    );
    assert_eq!(grid(&core, "SELECT n FROM s.lo"), vec![row(&[2])]);
    assert_eq!(code(&core, "ALTER TABLE s.d DROP COLUMN val"), "2BP01");
    assert_eq!(
        code(&core, "ALTER TABLE s.d RENAME COLUMN val TO w"),
        "0A000"
    );
    // `WHEN` に書かれた綴りの `"Val"` は読まれないので、改名も削除もできる。
    ok(
        &core,
        &[
            "ALTER TABLE s.d RENAME COLUMN \"Val\" TO w",
            "ALTER TABLE s.d DROP COLUMN w",
        ],
    );
    ok(&core, &["INSERT INTO s.d (n, val) VALUES (1, 9)"]);
    assert!(grid(&core, "SELECT n FROM s.d").is_empty());
}

/// 内側の表の別名 `t` と大小だけ違う外側の別名 `T` の列に `$n` を書いても、リテラルで書いた文と同じ行になる。
/// `$n` の型は内側の同名の列から決まるが、受理するのは TEXT 系の列だけで、値は `T.k` と比べる。
#[test]
fn lateral_param_on_a_case_variant_outer_alias_compares_the_outer_column() {
    let (core, _g) = new_core("case-lateral-param");
    ok(
        &core,
        &[
            "CREATE TABLE ot (id BIGINT PRIMARY KEY, k TEXT)",
            "CREATE TABLE ix (id BIGINT PRIMARY KEY, k TEXT)",
            "INSERT INTO ot (id, k) VALUES (1, '05')",
            "INSERT INTO ix (id, k) VALUES (1, 'zz')",
        ],
    );
    let form = |v: &str| {
        format!("SELECT s.id FROM ot AS T, LATERAL (SELECT t.id FROM ix AS t WHERE T.k = {v}) s")
    };
    let prepared = core.parse_sql_prepared(&form("$1")).expect("parse");
    for (value, rows) in [("05", 1), ("zz", 0)] {
        let bound = core
            .bind_prepared(&prepared, &[Some(value.as_bytes().to_vec())])
            .expect("bind");
        match core.execute_parsed_in_session(&ctx(), &mut session(), &bound) {
            Ok(SqlOutcome::Query(q)) => assert_eq!(q.rows.len(), rows, "{value}"),
            other => panic!("{value}: {other:?}"),
        }
        assert_eq!(
            grid(&core, &form(&format!("'{value}'"))).len(),
            rows,
            "{value}"
        );
    }
}
