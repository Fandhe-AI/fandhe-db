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

/// 数値変数の `setval`・`STABLE` 関数は閉じたままで、採番を消費しない。
/// 数値変数の `setval` は PG17 が受理する未実装の形（受け皿は #3534）。`STABLE` 関数の本体の採番は書き込み禁止の
/// 関数を閉じる安全弁で、根拠は `sequence-namespace-and-ledger.md`「Issue #4211 実装記録」の既知の差。
// tracked: #3534
// intentional: docs/design/sequence-namespace-and-ledger.md
#[test]
fn closed_forms_stay_rejected_and_consume_nothing() {
    let (core, _g) = new_core("sql3763-closed");
    probe_table(&core, "alice");
    auto_ok(&core, "alice", "CREATE SEQUENCE s START 10");
    let mut s = bound_session();
    let bodies = [
        (
            "VOLATILE",
            "DECLARE x BIGINT := 5; BEGIN PERFORM setval('s', x); RETURN 0; END",
        ),
        (
            "STABLE",
            "DECLARE x BIGINT; BEGIN x := nextval('s'); RETURN x; END",
        ),
    ];
    for (i, (vol, body)) in bodies.iter().enumerate() {
        let sql =
            format!("CREATE FUNCTION c{i}() RETURNS bigint LANGUAGE plpgsql {vol} AS $$ {body} $$");
        sess_run(&core, "alice", &mut s, &sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        let err =
            sess_run(&core, "alice", &mut s, &format!("SELECT c{i}()")).expect_err("closed form");
        assert!(
            ["0A000", "42883"].contains(&err.wire_code()),
            "{body}: {}",
            err.wire_code()
        );
    }
    assert_eq!(auto_next(&core, "alice", "s"), 10);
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
        for body in ["PERFORM nextval('s');", "PERFORM setval('s', 50);"] {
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
