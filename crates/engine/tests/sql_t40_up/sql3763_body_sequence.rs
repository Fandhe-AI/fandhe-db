//! PL/pgSQL の本体（関数・トリガ関数・`DO`）の単独形の `nextval`・`setval`・`lastval` の受理（SQL-68・TABLE-24 の
//! ポインタ、Issue #3763）。値の期待は絶対値で、トップレベルの `SELECT nextval/setval` と同じ位置から進む。
//! 永続化はエンジンを開き直した後の採番で確かめる。

use std::path::Path;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::Storage;

use crate::sql3742_common::*;
use crate::temp_db::{unique_db_path, CleanupGuard};

fn open_core(path: &Path) -> EngineCore {
    let storage = Storage::open(path).expect("open storage");
    EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_write_lock_wait(std::time::Duration::from_millis(150))
}

fn select_int(core: &EngineCore, sql: &str) -> i64 {
    returned_int(
        sql,
        auto(core, "alice", sql).unwrap_or_else(|e| panic!("{sql}: {e:?}")),
    )
}

/// 関数はセッションに登録されるため、作成と呼び出しは同じセッションで行う。
fn sess_run(
    core: &EngineCore,
    tenant: &str,
    s: &mut SessionState,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_session(&ctx(tenant), s, sql)
}

fn sess_int(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) -> i64 {
    returned_int(
        sql,
        sess_run(core, tenant, s, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}")),
    )
}

/// 観測用の `probe` 表（`auto_next` が使う）を作る。
fn probe_table(core: &EngineCore, tenant: &str) {
    auto_ok(
        core,
        tenant,
        "CREATE TABLE probe (id BIGINT PRIMARY KEY, n BIGINT)",
    );
}

/// 本体の 4 形と `lastval` を関数から呼ぶ。値はトップレベルと同じ位置（`START 10` から）で進む。
#[test]
fn function_body_forms_number_like_the_top_level() {
    let (core, _g) = new_core("sql3763-fn");
    probe_table(&core, "alice");
    auto_ok(&core, "alice", "CREATE SEQUENCE s START 10");
    let mut s = bound_session();
    let defs = [
        (
            "f_assign",
            "DECLARE x BIGINT; BEGIN x := nextval('s'); RETURN x; END",
        ),
        (
            "f_into",
            "DECLARE x BIGINT; BEGIN SELECT nextval('s') INTO x; RETURN x; END",
        ),
        ("f_perform", "BEGIN PERFORM nextval('s'); RETURN 12; END"),
        ("f_setval", "BEGIN PERFORM setval('s', 50); RETURN 0; END"),
        (
            "f_last",
            "DECLARE x BIGINT; BEGIN SELECT lastval() INTO x; RETURN x; END",
        ),
    ];
    for (name, body) in defs {
        let sql =
            format!("CREATE FUNCTION {name}() RETURNS bigint LANGUAGE plpgsql AS $$ {body} $$");
        sess_run(&core, "alice", &mut s, &sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    assert_eq!(sess_int(&core, "alice", &mut s, "SELECT f_assign()"), 10);
    assert_eq!(sess_int(&core, "alice", &mut s, "SELECT f_into()"), 11);
    assert_eq!(sess_int(&core, "alice", &mut s, "SELECT f_perform()"), 12);
    assert_eq!(sess_int(&core, "alice", &mut s, "SELECT f_last()"), 12);
    assert_eq!(sess_int(&core, "alice", &mut s, "SELECT f_setval()"), 0);
    assert_eq!(auto_next(&core, "alice", "s"), 51);
}

/// 明示 Tx の COMMIT で本体の採番が残り、ROLLBACK でも払い出し済みの値は戻らない。
#[test]
fn function_body_in_explicit_txn_commits_and_rollback_keeps_consumed_values() {
    let (core, _g) = new_core("sql3763-txn");
    probe_table(&core, "alice");
    auto_ok(&core, "alice", "CREATE SEQUENCE s START 10");
    let mut session = bound_session();
    sess_run(
        &core,
        "alice",
        &mut session,
        "CREATE FUNCTION nx() RETURNS bigint LANGUAGE plpgsql AS $$ DECLARE x BIGINT; BEGIN x := nextval('s'); RETURN x; END $$",
    )
    .expect("create function");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    assert_eq!(
        returned_int("nx", tx_ok(&core, &mut session, &mut txn, "SELECT nx()")),
        10
    );
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    assert_eq!(
        returned_int("nx", tx_ok(&core, &mut session, &mut txn, "SELECT nx()")),
        11
    );
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
    assert_eq!(auto_next(&core, "alice", "s"), 12);
}

/// `DO` の本体でも同じ。
#[test]
fn do_block_accepts_body_sequence_calls() {
    let (core, _g) = new_core("sql3763-do");
    probe_table(&core, "alice");
    auto_ok(&core, "alice", "CREATE SEQUENCE s START 10");
    auto_ok(
        &core,
        "alice",
        "DO $$ BEGIN PERFORM nextval('s'); PERFORM setval('s', 40); END $$",
    );
    assert_eq!(auto_next(&core, "alice", "s"), 41);
}

/// `STABLE` 関数の本体の採番は書き込み禁止の関数を閉じる安全弁で、採番を消費しない。
/// 根拠は `sequence-namespace-and-ledger.md`「Issue #4211 実装記録」の既知の差。
// intentional: docs/design/sequence-namespace-and-ledger.md
#[test]
fn stable_function_body_stays_rejected_and_consumes_nothing() {
    let (core, _g) = new_core("sql3763-stable");
    probe_table(&core, "alice");
    auto_ok(&core, "alice", "CREATE SEQUENCE s START 10");
    let mut s = bound_session();
    let sql = "CREATE FUNCTION c() RETURNS bigint LANGUAGE plpgsql STABLE AS $$ DECLARE x BIGINT; BEGIN x := nextval('s'); RETURN x; END $$";
    sess_run(&core, "alice", &mut s, sql).expect("create");
    let err = sess_run(&core, "alice", &mut s, "SELECT c()").expect_err("closed form");
    assert!(["0A000", "42883"].contains(&err.wire_code()));
    assert_eq!(auto_next(&core, "alice", "s"), 10);
}

/// 整数型変数（smallint・integer・bigint）を値に使う `setval`（PG17 実測: 次の `nextval` は値 + 1、
/// `false` なら値そのもの）。
#[test]
fn integer_variable_setval_sets_like_the_literal_form() {
    let (core, _g) = new_core("sql3763-setval-var");
    probe_table(&core, "alice");
    auto_ok(&core, "alice", "CREATE SEQUENCE s START 10");
    let mut s = bound_session();
    let defs = [
        ("big", "DECLARE x BIGINT := 100; BEGIN PERFORM setval('s', x); RETURN 0; END", 101),
        ("small", "DECLARE x SMALLINT := 7; BEGIN PERFORM setval('s', x); RETURN 0; END", 8),
        ("int_false", "DECLARE x INTEGER := 40; BEGIN PERFORM setval('s', x, false); RETURN 0; END", 40),
        (
            "bool_var",
            "DECLARE x BIGINT := 60; b BOOLEAN := false; BEGIN PERFORM setval('s', x, b); RETURN 0; END",
            60,
        ),
        ("assign", "DECLARE x BIGINT := 70; y BIGINT; BEGIN y := setval('s', x); RETURN y; END", 71),
        (
            "into",
            "DECLARE x BIGINT := 80; y BIGINT; BEGIN SELECT setval('s', x) INTO y; RETURN y; END",
            81,
        ),
    ];
    for (name, body, expected) in defs {
        let sql = format!(
            "CREATE FUNCTION f_{name}() RETURNS bigint LANGUAGE plpgsql VOLATILE AS $$ {body} $$"
        );
        sess_run(&core, "alice", &mut s, &sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        sess_run(&core, "alice", &mut s, &format!("SELECT f_{name}()"))
            .unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert_eq!(auto_next(&core, "alice", "s"), expected, "{name}");
    }
}

/// `DO` の本体でも整数変数の `setval` を受理する。
#[test]
fn do_block_accepts_integer_variable_setval() {
    let (core, _g) = new_core("sql3763-do-setval");
    probe_table(&core, "alice");
    auto_ok(&core, "alice", "CREATE SEQUENCE s START 10");
    auto_ok(
        &core,
        "alice",
        "DO $$ DECLARE x BIGINT := 90; BEGIN PERFORM setval('s', x); END $$",
    );
    assert_eq!(auto_next(&core, "alice", "s"), 91);
}

/// numeric・浮動小数・text 変数の `setval` は PG17 と同じく関数が無く（`42883`）、状態は変わらない。
// intentional: docs/design/plpgsql-subset.md
#[test]
fn non_integer_variable_setval_is_undefined_and_consumes_nothing() {
    let (core, _g) = new_core("sql3763-setval-nonint");
    probe_table(&core, "alice");
    auto_ok(&core, "alice", "CREATE SEQUENCE s START 10");
    let mut s = bound_session();
    for (i, decl) in ["NUMERIC(10,2) := 5", "DOUBLE PRECISION := 5", "TEXT := '5'"]
        .iter()
        .enumerate()
    {
        let sql = format!(
            "CREATE FUNCTION n{i}() RETURNS bigint LANGUAGE plpgsql VOLATILE AS $$ DECLARE x {decl}; BEGIN PERFORM setval('s', x); RETURN 0; END $$"
        );
        sess_run(&core, "alice", &mut s, &sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        let err =
            sess_run(&core, "alice", &mut s, &format!("SELECT n{i}()")).expect_err("undefined");
        assert_eq!(err.wire_code(), "42883", "{decl}");
    }
    assert_eq!(auto_next(&core, "alice", "s"), 10);
}

/// NULL の変数・式・`EXECUTE ... USING` の `$n` を引数にする `setval`（PostgreSQL 17 の実測）。
/// 戻り値（`NULL` は `-1` にして返す）と、直後の `nextval` を固定する。
#[test]
fn null_and_expression_setval_in_bodies() {
    let (core, _g) = new_core("sql3763-setval-expr");
    probe_table(&core, "alice");
    auto_ok(&core, "alice", "CREATE SEQUENCE s START 10");
    let mut s = bound_session();
    let call = "y := setval";
    // (宣言, 呼び出し, 戻り値, 次の nextval)
    let cases: [(&str, &str, i64, i64); 13] = [
        ("x BIGINT;", "('s', x)", -1, 51),
        ("x INTEGER;", "('s', x)", -1, 51),
        ("x SMALLINT;", "('s', x)", -1, 51),
        ("x BIGINT;", "('s', x + 1)", -1, 51),
        ("x BIGINT := 5; b BOOLEAN;", "('s', x, b)", -1, 51),
        ("x BIGINT := 5;", "('s', x, NULL)", -1, 51),
        ("x BIGINT := 5;", "('s', x + 1)", 6, 7),
        ("x BIGINT := 5;", "('s', x * 2, false)", 10, 10),
        ("x BIGINT := 5;", "('s', x + 1, x > 3)", 6, 7),
        ("x INTEGER := 5;", "('s', x::bigint)", 5, 6),
        ("x NUMERIC(10,2) := 5;", "('s', x::bigint)", 5, 6),
        ("x BIGINT := -5;", "('s', abs(x))", 5, 6),
        ("x BIGINT;", "('s', COALESCE(x, 9))", 9, 10),
    ];
    for (i, (decl, args, returned, next)) in cases.iter().enumerate() {
        auto_ok(&core, "alice", "SELECT setval('s', 50)");
        let sql = format!(
            "CREATE FUNCTION e{i}() RETURNS bigint LANGUAGE plpgsql VOLATILE AS $$ DECLARE {decl} y BIGINT; BEGIN {call}{args}; RETURN COALESCE(y, -1); END $$"
        );
        sess_run(&core, "alice", &mut s, &sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        let got = sess_int(&core, "alice", &mut s, &format!("SELECT e{i}()"));
        assert_eq!(got, *returned, "{decl} {args}");
        assert_eq!(auto_next(&core, "alice", "s"), *next, "{decl} {args}");
    }
}

/// `DO` の NULL・式の引数と、名前を `USING` で渡す形。
#[test]
fn do_block_null_expression_and_name_parameter_setval() {
    let (core, _g) = new_core("sql3763-do-expr");
    probe_table(&core, "alice");
    auto_ok(&core, "alice", "CREATE SEQUENCE s START 10");
    auto_ok(
        &core,
        "alice",
        "DO $$ DECLARE x BIGINT; BEGIN PERFORM setval('s', x); PERFORM setval('s', 3 + x); END $$",
    );
    assert_eq!(auto_next(&core, "alice", "s"), 10);
    auto_ok(
        &core,
        "alice",
        "DO $$ DECLARE x BIGINT := 90; BEGIN PERFORM setval('s', x + 1); END $$",
    );
    assert_eq!(auto_next(&core, "alice", "s"), 92);
    auto_ok(
        &core,
        "alice",
        "DO $$ DECLARE n TEXT := 's'; BEGIN EXECUTE 'SELECT setval($1, 5)' USING n; END $$",
    );
    assert_eq!(auto_next(&core, "alice", "s"), 6);
}

/// 2^53 を超える値の変数を含む式も丸めずに設定する。
#[test]
fn large_variable_expression_setval_is_exact() {
    let (core, _g) = new_core("sql3763-setval-large");
    probe_table(&core, "alice");
    auto_ok(&core, "alice", "CREATE SEQUENCE s START 10");
    let mut s = bound_session();
    let sql = "CREATE FUNCTION c() RETURNS bigint LANGUAGE plpgsql VOLATILE AS $$ DECLARE x BIGINT := 9007199254740993; BEGIN PERFORM setval('s', x + 1); RETURN 0; END $$";
    sess_run(&core, "alice", &mut s, sql).expect("create");
    sess_run(&core, "alice", &mut s, "SELECT c()").expect("call");
    assert_eq!(auto_next(&core, "alice", "s"), 9_007_199_254_740_995);
}

#[test]
fn execute_using_setval_arguments() {
    let (core, _g) = new_core("sql3763-setval-using");
    probe_table(&core, "alice");
    auto_ok(&core, "alice", "CREATE SEQUENCE s START 10");
    let mut s = bound_session();
    // (宣言, EXECUTE の文字列, USING, 結果: 次の nextval か SQLSTATE)
    let cases: [(&str, &str, &str, Result<i64, &str>); 11] = [
        ("x BIGINT := 5;", "$1", "x", Ok(6)),
        ("x BIGINT;", "$1", "x", Ok(51)),
        (
            "x BIGINT := 5; b BOOLEAN := false;",
            "$1, $2",
            "x, b",
            Ok(5),
        ),
        ("x BIGINT := 5;", "$1 + 1", "x", Ok(7)),
        ("", "$1", "6 + 1", Ok(8)),
        ("x NUMERIC(10,2) := 5;", "$1", "x", Err("42883")),
        ("x TEXT := '5';", "$1", "x", Err("42883")),
        ("", "$1", "'5'", Err("42883")),
        ("", "$1", "NULL", Err("42883")),
        ("x BIGINT := 5;", "$1 / 0", "x", Err("22012")),
        ("x INTEGER := 2147483647;", "$1 + 1", "x", Err("22003")),
    ];
    for (i, (decl, args, using, want)) in cases.iter().enumerate() {
        auto_ok(&core, "alice", "SELECT setval('s', 50)");
        let sql = format!(
            "CREATE FUNCTION u{i}() RETURNS bigint LANGUAGE plpgsql VOLATILE AS $$ DECLARE {decl} BEGIN EXECUTE 'SELECT setval(''s'', {args})' USING {using}; RETURN 0; END $$"
        );
        sess_run(&core, "alice", &mut s, &sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        let got = sess_run(&core, "alice", &mut s, &format!("SELECT u{i}()"));
        match want {
            Ok(next) => {
                got.unwrap_or_else(|e| panic!("{decl} {args} {using}: {e:?}"));
                assert_eq!(
                    auto_next(&core, "alice", "s"),
                    *next,
                    "{decl} {args} {using}"
                );
            }
            Err(code) => {
                let err = got.expect_err(using);
                assert_eq!(err.wire_code(), *code, "{decl} {args} {using}");
                assert_eq!(auto_next(&core, "alice", "s"), 51, "{decl} {args} {using}");
            }
        }
    }
}

/// 他テナントの同名 SEQUENCE の状態は、変数経由の `setval` でも変わらない。
#[test]
fn variable_setval_does_not_touch_other_tenants() {
    let (core, _g) = new_core("sql3763-setval-tenants");
    probe_table(&core, "alice");
    auto_ok(&core, "alice", "CREATE SEQUENCE s START 10");
    let mut s = bound_session();
    let sql = "CREATE FUNCTION v() RETURNS bigint LANGUAGE plpgsql VOLATILE AS $$ DECLARE x BIGINT := 500; BEGIN PERFORM setval('s', x); RETURN 0; END $$";
    sess_run(&core, "alice", &mut s, sql).expect("create");
    sess_run(&core, "alice", &mut s, "SELECT v()").expect("call");
    assert_eq!(auto_next(&core, "alice", "s"), 501);
    for t in ["bob", "carol"] {
        let sql = "SELECT nextval('s')";
        let v = returned_int(sql, auto(&core, t, sql).expect("nextval"));
        assert_eq!(v, 10, "{t}");
    }
}

/// 本体の式位置の `nextval` は VOLATILE 関数で受理し、1 回だけ採番する。
#[test]
fn volatile_body_accepts_expression_position_nextval() {
    let (core, _g) = new_core("sql3763-expr");
    probe_table(&core, "alice");
    auto_ok(&core, "alice", "CREATE SEQUENCE s START 10");
    let mut s = bound_session();
    let sql = "CREATE FUNCTION e() RETURNS bigint LANGUAGE plpgsql VOLATILE AS $$ DECLARE x BIGINT; BEGIN x := nextval('s') + 1; RETURN x; END $$";
    sess_run(&core, "alice", &mut s, sql).expect("create");
    sess_run(&core, "alice", &mut s, "SELECT e()").expect("call");
    assert_eq!(auto_next(&core, "alice", "s"), 11);
}

/// BEFORE ROW トリガが `RETURN NULL` で表を書かず、本体が採番だけを行う形でも、autocommit・明示 Tx の COMMIT の
/// どちらでも状態行が確定し、エンジンを開き直した後の払い出しが重複しない。
#[test]
fn sequence_only_trigger_body_persists_across_reopen() {
    for explicit in [false, true] {
        for body in [
            "PERFORM nextval('s');",
            "PERFORM setval('s', 50);",
            "PERFORM setval('s', 49 + 1);",
        ] {
            let path = unique_db_path("sql3763-persist");
            let _g = CleanupGuard(path.clone());
            let expected = if body.contains("setval") { 51 } else { 11 };
            {
                let core = open_core(&path);
                auto_ok(&core, "alice", "CREATE SEQUENCE s START 10");
                auto_ok(&core, "alice", "CREATE SCHEMA app");
                auto_ok(
                    &core,
                    "alice",
                    "CREATE TABLE app.tt (id BIGINT PRIMARY KEY)",
                );
                auto_ok(
                    &core,
                    "alice",
                    &format!("CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN {body} RETURN NULL; END $$"),
                );
                auto_ok(
                    &core,
                    "alice",
                    "CREATE TRIGGER trg BEFORE INSERT ON app.tt FOR EACH ROW EXECUTE FUNCTION trg()",
                );
                if explicit {
                    let mut session = bound_session();
                    let mut txn = core.new_session_transaction();
                    tx_ok(&core, &mut session, &mut txn, "BEGIN");
                    tx_ok(
                        &core,
                        &mut session,
                        &mut txn,
                        "INSERT INTO app.tt (id) VALUES (1)",
                    );
                    tx_ok(&core, &mut session, &mut txn, "COMMIT");
                } else {
                    let mut session = bound_session();
                    sess_run(
                        &core,
                        "alice",
                        &mut session,
                        "INSERT INTO app.tt (id) VALUES (1)",
                    )
                    .expect("insert");
                }
            }
            let core = open_core(&path);
            let first = select_int(&core, "SELECT nextval('s')");
            assert_eq!(first, expected, "explicit={explicit} {body}");
        }
    }
}

/// alice の本体の採番は bob・carol の SEQUENCE の位置を動かさない。他テナントの SCHEMA の SEQUENCE は、
/// 誰も持たない世界と同じ応答になる。
#[test]
fn body_sequence_calls_stay_inside_the_tenant() {
    let (core, _g) = new_core("sql3763-tenants");
    probe_table(&core, "alice");
    for (t, schema, start) in [
        ("alice", "asch", 10),
        ("bob", "bsch", 100),
        ("carol", "csch", 200),
    ] {
        auto_ok(&core, t, &format!("CREATE SCHEMA {schema}"));
        auto_ok(
            &core,
            t,
            &format!("CREATE SEQUENCE {schema}.q START {start}"),
        );
    }
    let peek = "CREATE FUNCTION peek() RETURNS bigint LANGUAGE plpgsql AS $$ DECLARE x BIGINT; BEGIN SELECT nextval('bsch.q') INTO x; RETURN x; END $$";
    let mut sa = bound_session();
    sess_run(
        &core,
        "alice",
        &mut sa,
        "CREATE FUNCTION a() RETURNS bigint LANGUAGE plpgsql AS $$ BEGIN PERFORM nextval('asch.q'); PERFORM setval('asch.q', 70); RETURN 0; END $$",
    )
    .expect("create a");
    sess_run(&core, "alice", &mut sa, peek).expect("create peek");
    let mut sd = ddl_session();
    assert!(sd.bind_resolution_tenant("dave"));
    sess_run(&core, "dave", &mut sd, peek).expect("create peek");
    let _ = sess_int(&core, "alice", &mut sa, "SELECT a()");
    assert_eq!(auto_next(&core, "bob", "bsch.q"), 100);
    assert_eq!(auto_next(&core, "carol", "csch.q"), 200);
    assert_eq!(auto_next(&core, "alice", "asch.q"), 71);
    let a = sess_run(&core, "alice", &mut sa, "SELECT peek()").expect_err("not visible");
    let d = sess_run(&core, "dave", &mut sd, "SELECT peek()").expect_err("absent");
    assert_eq!(
        (a.wire_code(), a.to_string()),
        (d.wire_code(), d.to_string())
    );
    assert_eq!(auto_next(&core, "bob", "bsch.q"), 101);
}

/// 台帳必須（`Ledgered`）の構成で、本体の採番を行う関数を作って呼ぶ（作成は `Ledgered` でも通る）。
fn ledgered_core(path: &Path) -> EngineCore {
    use engine::recovery::required_op_id::LedgerMode;
    let storage = Storage::open(path).expect("open storage");
    EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_ledger_mode(LedgerMode::Ledgered)
}

/// `Ledgered` 構成では、本体の式位置の `nextval` も単独形と同じく `23502` で拒否し、値を消費しない。
/// `currval` は書き込みではないので対象外。
#[test]
fn ledgered_body_rejects_expression_position_nextval_like_the_standalone_form() {
    let path = unique_db_path("sql3763-ledgered-expr");
    let _g = CleanupGuard(path.clone());
    let core = ledgered_core(&path);
    let mut s = SessionState::default();
    s.allow_ddl();
    sess_run(&core, "alice", &mut s, "CREATE SEQUENCE s START 10").expect("seq");
    sess_int(&core, "alice", &mut s, "SELECT nextval('s')");
    let bodies = [
        "x := nextval('s');",
        "PERFORM nextval('s') + 0;",
        "x := nextval('s') + 1;",
        "SELECT nextval('s') + 1 INTO x;",
    ];
    for (i, body) in bodies.iter().enumerate() {
        let create = format!(
            "CREATE FUNCTION l{i}() RETURNS bigint LANGUAGE plpgsql VOLATILE AS $$ DECLARE x BIGINT; BEGIN {body} RETURN 1; END $$"
        );
        sess_run(&core, "alice", &mut s, &create).unwrap_or_else(|e| panic!("{create}: {e:?}"));
        let err = sess_run(&core, "alice", &mut s, &format!("SELECT l{i}()"))
            .expect_err("ledgered body nextval");
        assert_eq!(err.wire_code(), "23502", "{body}");
    }
    // `currval` だけの本体は読み取りなので通る。
    let create = "CREATE FUNCTION lc() RETURNS bigint LANGUAGE plpgsql VOLATILE AS $$ DECLARE x BIGINT; BEGIN x := currval('s') + 1; RETURN x; END $$";
    sess_run(&core, "alice", &mut s, create).expect("create lc");
    assert_eq!(sess_int(&core, "alice", &mut s, "SELECT lc()"), 11);
    // 拒否は値を消費していない（次の採番が 11 の続きの 11 になる）。
    assert_eq!(sess_int(&core, "alice", &mut s, "SELECT nextval('s')"), 11);
}

/// `Ledgered` 構成のトップレベル（本体の外）の `SELECT` は operation_id を付けられず、単独形の `nextval` も
/// 従来から受理する。式位置の `nextval` も同じ扱いで受理する（本体の中だけが `23502`）。
#[test]
fn ledgered_top_level_expression_nextval_is_accepted_like_the_standalone_form() {
    let path = unique_db_path("sql3763-ledgered-top");
    let _g = CleanupGuard(path.clone());
    let core = ledgered_core(&path);
    let mut s = SessionState::default();
    s.allow_ddl();
    sess_run(&core, "alice", &mut s, "CREATE SEQUENCE s START 10").expect("seq");
    assert_eq!(sess_int(&core, "alice", &mut s, "SELECT nextval('s')"), 10);
    assert_eq!(
        sess_int(&core, "alice", &mut s, "SELECT nextval('s') + 1"),
        12
    );
}

/// `STABLE` 関数の本体の式位置の `nextval` は、`Ledgered` でも揮発性の拒否（`0A000`）が先に返る。
/// 書き込み禁止の関数を閉じる安全弁で、根拠は `sequence-namespace-and-ledger.md`「Issue #4211 実装記録」の既知の差。
// intentional: docs/design/sequence-namespace-and-ledger.md
#[test]
fn ledgered_stable_body_expression_nextval_keeps_the_volatility_rejection() {
    let path = unique_db_path("sql3763-ledgered-stable");
    let _g = CleanupGuard(path.clone());
    let core = ledgered_core(&path);
    let mut s = SessionState::default();
    s.allow_ddl();
    sess_run(&core, "alice", &mut s, "CREATE SEQUENCE s START 10").expect("seq");
    let create = "CREATE FUNCTION st() RETURNS bigint LANGUAGE plpgsql STABLE AS $$ DECLARE x BIGINT; BEGIN x := nextval('s') + 1; RETURN x; END $$";
    sess_run(&core, "alice", &mut s, create).expect("create");
    let err = sess_run(&core, "alice", &mut s, "SELECT st()").expect_err("stable");
    assert_eq!(err.wire_code(), "0A000");
    assert_eq!(sess_int(&core, "alice", &mut s, "SELECT nextval('s')"), 10);
}
