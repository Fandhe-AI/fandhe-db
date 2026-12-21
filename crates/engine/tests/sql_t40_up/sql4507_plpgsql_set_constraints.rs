//! PL/pgSQL の本体・`DO`・`EXECUTE` の中の `SET CONSTRAINTS` の結合テスト（Issue #4507。TABLE-21・TABLE-17・
//! SQL-68・SQL-70 のポインタ。設計記録: `docs/design/foreign-key.md`「SET CONSTRAINTS（Issue #4242）」）。
//! 簡易クエリと拡張クエリの両方で固定する。

use super::sql4242_common::{auto, both, ddl_session_for, new_core, rows, run, schema, tx_ok};
use engine::sql::transaction::TransactionStatus;

fn child(table: &str, id: i64) -> String {
    format!("INSERT INTO {table} (id, pid) VALUES ({id}, 99)")
}

macro_rules! fixture {
    ($label:expr, $core:ident, $s:ident, $txn:ident) => {
        let ($core, _guard) = new_core(&format!("sql4507-{}", $label));
        schema(&$core);
        let mut $s = ddl_session_for("alice");
        let mut $txn = $core.new_session_transaction();
    };
}

fn create_fn(core: &engine::core::EngineCore, s: &mut engine::sql::mode::SessionState, sql: &str) {
    auto(core, "alice", s, sql);
}

/// `DO` の `SET CONSTRAINTS`（`ALL`・名前・修飾名・複数）で遅延でき、COMMIT で `23503` になる。
#[test]
fn do_block_defers_a_deferrable_fk() {
    for stmt in [
        "SET CONSTRAINTS ALL DEFERRED",
        "SET CONSTRAINTS ci_fk DEFERRED",
        "SET CONSTRAINTS public.ci_fk DEFERRED",
        "SET CONSTRAINTS cd_fk, ci_fk DEFERRED",
    ] {
        both(|e| {
            fixture!("do-defer", core, s, txn);
            tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            let q = format!("DO $$ BEGIN {stmt}; END $$");
            assert_eq!(run(&core, e, "alice", &mut s, &mut txn, &q), "OK", "{stmt}");
            assert_eq!(
                run(&core, e, "alice", &mut s, &mut txn, &child("ci", 1)),
                "OK",
                "{stmt}"
            );
            assert_eq!(
                run(&core, e, "alice", &mut s, &mut txn, "COMMIT"),
                "23503",
                "{stmt}"
            );
            assert_eq!(rows(&core, "alice", "SELECT id FROM ci"), "[]");
        });
    }
}

/// VOLATILE な関数の本体でも同じ。小文字・`EXECUTE` 経由・`constraints` という名の変数との共存も受理する。
#[test]
fn function_and_execute_defer_too() {
    both(|e| {
        fixture!("fn-defer", core, s, txn);
        create_fn(
            &core,
            &mut s,
            "CREATE FUNCTION f() RETURNS bigint LANGUAGE plpgsql AS $$ DECLARE constraints bigint := 1; BEGIN set constraints ci_fk deferred; RETURN constraints; END $$",
        );
        create_fn(
            &core,
            &mut s,
            "CREATE FUNCTION g() RETURNS bigint LANGUAGE plpgsql AS $$ BEGIN EXECUTE 'SET CONSTRAINTS ALL DEFERRED'; RETURN 1; END $$",
        );
        for call in ["SELECT f()", "SELECT g()"] {
            tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            assert_eq!(run(&core, e, "alice", &mut s, &mut txn, call), "OK");
            assert_eq!(
                run(&core, e, "alice", &mut s, &mut txn, &child("ci", 1)),
                "OK",
                "{call}"
            );
            assert_eq!(
                run(&core, e, "alice", &mut s, &mut txn, "COMMIT"),
                "23503",
                "{call}"
            );
        }
    });
}

/// 本体の中の順序: SET より前の INSERT は文末で即時検査される。
#[test]
fn statement_order_inside_the_body_matters() {
    both(|e| {
        fixture!("order", core, s, txn);
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        let q = format!(
            "DO $$ BEGIN {}; SET CONSTRAINTS ci_fk DEFERRED; END $$",
            child("ci", 1)
        );
        assert_eq!(run(&core, e, "alice", &mut s, &mut txn, &q), "23503");
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    });
}

/// 溜まっている違反は IMMEDIATE への切り替えの文自身が `23503` にする。Tx は失敗状態になり、行は残らない。
#[test]
fn switching_to_immediate_in_a_do_fails_on_a_pending_violation() {
    both(|e| {
        fixture!("imm-fail", core, s, txn);
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        assert_eq!(
            run(&core, e, "alice", &mut s, &mut txn, &child("cd", 1)),
            "OK"
        );
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "DO $$ BEGIN SET CONSTRAINTS ALL IMMEDIATE; END $$"
            ),
            "23503"
        );
        assert_eq!(txn.status(), TransactionStatus::Failed);
        assert_eq!(
            run(&core, e, "alice", &mut s, &mut txn, "SELECT 1"),
            "25P02"
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        assert_eq!(rows(&core, "alice", "SELECT id FROM cd"), "[]");
    });
}

/// 違反が無ければ IMMEDIATE へ切り替わり、以後の違反は文末に `23503`。
#[test]
fn switching_to_immediate_without_violations_checks_per_statement() {
    both(|e| {
        fixture!("imm-ok", core, s, txn);
        auto(&core, "alice", &mut s, "INSERT INTO p (id) VALUES (1)");
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "DO $$ BEGIN SET CONSTRAINTS cd_fk IMMEDIATE; END $$"
            ),
            "OK"
        );
        assert_eq!(
            run(&core, e, "alice", &mut s, &mut txn, &child("cd", 1)),
            "23503"
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    });
}

/// `ROLLBACK TO` で、`DO` が切り替えたモードは savepoint の時点へ戻る。
#[test]
fn rollback_to_restores_the_mode_set_by_a_do() {
    both(|e| {
        fixture!("rbt", core, s, txn);
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        tx_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT sp");
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "DO $$ BEGIN SET CONSTRAINTS ALL DEFERRED; END $$"
            ),
            "OK"
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO sp");
        assert_eq!(
            run(&core, e, "alice", &mut s, &mut txn, &child("ci", 1)),
            "23503"
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    });
}

/// 切り替えの失敗の前に置いた SAVEPOINT へ戻ると回復し、モードは遅延のまま COMMIT で `23503`。
#[test]
fn a_failed_switch_recovers_through_rollback_to() {
    both(|e| {
        fixture!("rbt-recover", core, s, txn);
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        tx_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT sp");
        assert_eq!(
            run(&core, e, "alice", &mut s, &mut txn, &child("cd", 1)),
            "OK"
        );
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "DO $$ BEGIN SET CONSTRAINTS ALL IMMEDIATE; END $$"
            ),
            "23503"
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO sp");
        assert_eq!(
            run(&core, e, "alice", &mut s, &mut txn, &child("cd", 2)),
            "OK"
        );
        assert_eq!(run(&core, e, "alice", &mut s, &mut txn, "COMMIT"), "23503");
    });
}

/// 例外ブロック（未書き込みの Tx でブロックに入る）: 捕捉した後、モードはブロックに入った時点へ戻る。
#[test]
fn an_exception_block_restores_the_mode() {
    both(|e| {
        fixture!("exc", core, s, txn);
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        let q = "DO $$ BEGIN BEGIN SET CONSTRAINTS ci_fk DEFERRED; RAISE EXCEPTION 'x'; \
                 EXCEPTION WHEN others THEN NULL; END; END $$";
        assert_eq!(run(&core, e, "alice", &mut s, &mut txn, q), "OK");
        assert_eq!(
            run(&core, e, "alice", &mut s, &mut txn, &child("ci", 1)),
            "23503"
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    });
}

/// 例外ブロックの中の違反（遅延中）と IMMEDIATE への切り替えの失敗を捕捉すると、書き込みも巻き戻る。
#[test]
fn a_caught_switch_failure_rolls_back_the_block() {
    both(|e| {
        fixture!("exc-switch", core, s, txn);
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        let q = format!(
            "DO $$ BEGIN BEGIN SET CONSTRAINTS ALL DEFERRED; {}; SET CONSTRAINTS ALL IMMEDIATE; \
             EXCEPTION WHEN foreign_key_violation THEN NULL; END; END $$",
            child("ci", 1)
        );
        assert_eq!(run(&core, e, "alice", &mut s, &mut txn, &q), "OK");
        assert_eq!(run(&core, e, "alice", &mut s, &mut txn, "COMMIT"), "OK");
        assert_eq!(rows(&core, "alice", "SELECT id FROM ci"), "[]");
    });
}

/// 名前解決の失敗は捕捉でき、モードは変わらない。
#[test]
fn a_caught_name_failure_keeps_the_mode() {
    both(|e| {
        fixture!("exc-name", core, s, txn);
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        let q = "DO $$ BEGIN BEGIN SET CONSTRAINTS nope DEFERRED; \
                 EXCEPTION WHEN undefined_object THEN NULL; END; END $$";
        assert_eq!(run(&core, e, "alice", &mut s, &mut txn, q), "OK");
        assert_eq!(
            run(&core, e, "alice", &mut s, &mut txn, &child("ci", 1)),
            "23503"
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    });
}

/// autocommit の `DO`: 暗黙 Tx の COMMIT で検査され、モードは次の文へ持ち越されない。
#[test]
fn autocommit_do_defers_until_the_implicit_commit() {
    both(|e| {
        fixture!("auto", core, s, txn);
        let q = format!(
            "DO $$ BEGIN SET CONSTRAINTS ALL DEFERRED; {}; END $$",
            child("ci", 1)
        );
        assert_eq!(run(&core, e, "alice", &mut s, &mut txn, &q), "23503");
        assert_eq!(rows(&core, "alice", "SELECT id FROM ci"), "[]");
        assert_eq!(
            run(&core, e, "alice", &mut s, &mut txn, &child("ci", 2)),
            "23503"
        );
    });
}

/// 揮発でない関数の本体の `SET CONSTRAINTS` は呼び出しで `0A000`（`EXECUTE` 経由も同じ）。
#[test]
// intentional: docs/design/foreign-key.md
fn a_non_volatile_function_is_rejected() {
    both(|e| {
        fixture!("stable", core, s, txn);
        create_fn(
            &core,
            &mut s,
            "CREATE FUNCTION f() RETURNS bigint STABLE LANGUAGE plpgsql AS $$ BEGIN SET CONSTRAINTS ALL DEFERRED; RETURN 1; END $$",
        );
        create_fn(
            &core,
            &mut s,
            "CREATE FUNCTION g() RETURNS bigint STABLE LANGUAGE plpgsql AS $$ BEGIN EXECUTE 'SET CONSTRAINTS ALL DEFERRED'; RETURN 1; END $$",
        );
        for call in ["SELECT f()", "SELECT g()"] {
            tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            assert_eq!(
                run(&core, e, "alice", &mut s, &mut txn, call),
                "0A000",
                "{call}"
            );
            tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        }
    });
}

/// `GET DIAGNOSTICS ROW_COUNT` は 0、`FOUND` は直前の DML のまま。
#[test]
fn row_count_is_reset_and_found_is_kept() {
    both(|e| {
        fixture!("diag", core, s, txn);
        create_fn(
            &core,
            &mut s,
            "CREATE FUNCTION f() RETURNS bigint LANGUAGE plpgsql AS $$ DECLARE n bigint; BEGIN \
             INSERT INTO t (id) VALUES (1); SET CONSTRAINTS ALL DEFERRED; GET DIAGNOSTICS n = ROW_COUNT; \
             IF FOUND THEN RETURN n + 10; END IF; RETURN -1; END $$",
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        let r = if e {
            super::sql4242_common::ext(&core, "alice", &mut s, &mut txn, "SELECT f()")
        } else {
            super::sql4242_common::tx(&core, "alice", &mut s, &mut txn, "SELECT f()")
        };
        let out = format!("{:?}", r.expect("select f()"));
        assert!(out.contains("10"), "{out}");
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    });
}

/// トップレベルと同じ SQLSTATE: NOT DEFERRABLE は `42809`、存在しない名前は `42704`、存在しない SCHEMA は `3F000`。
#[test]
fn errors_match_the_top_level() {
    both(|e| {
        fixture!("errs", core, s, txn);
        for (stmt, code) in [
            ("SET CONSTRAINTS cn_fk DEFERRED", "42809"),
            ("SET CONSTRAINTS nope DEFERRED", "42704"),
            ("SET CONSTRAINTS nosuch.cd_fk DEFERRED", "3F000"),
        ] {
            tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            let q = format!("DO $$ BEGIN {stmt}; END $$");
            assert_eq!(run(&core, e, "alice", &mut s, &mut txn, &q), code, "{stmt}");
            tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        }
    });
}

/// 構文の誤りは定義時（`DO`・`CREATE FUNCTION`）に `42601`。
#[test]
fn malformed_forms_are_rejected_at_definition() {
    both(|e| {
        fixture!("syntax", core, s, txn);
        for stmt in [
            "SET CONSTRAINTS ALL",
            "SET CONSTRAINTS DEFERRED",
            "SET CONSTRAINTS ALL, cd_fk DEFERRED",
            "SET CONSTRAINTS cd_fk DEFERRED extra",
        ] {
            let q = format!("DO $$ BEGIN {stmt}; END $$");
            assert_eq!(
                run(&core, e, "alice", &mut s, &mut txn, &q),
                "42601",
                "{stmt}"
            );
        }
    });
}

/// 対象外の固定: `SET x TO 1` は `0A000` のまま。トリガ関数・`LANGUAGE sql` の本体の `SET CONSTRAINTS` も `0A000`。
#[test]
// tracked: #3534
fn unsupported_contexts_stay_rejected() {
    both(|e| {
        fixture!("oos", core, s, txn);
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "DO $$ BEGIN SET x TO 1; END $$"
            ),
            "0A000"
        );
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "CREATE FUNCTION h() RETURNS bigint LANGUAGE sql AS $$ SET CONSTRAINTS ALL DEFERRED $$"
            ),
            "0A000"
        );
        create_fn(
            &core,
            &mut s,
            "CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN SET CONSTRAINTS ALL DEFERRED; RETURN NEW; END $$",
        );
        auto(&core, "alice", &mut s, "CREATE SCHEMA s");
        auto(
            &core,
            "alice",
            &mut s,
            "CREATE TABLE s.tt (id BIGINT PRIMARY KEY)",
        );
        auto(
            &core,
            "alice",
            &mut s,
            "CREATE TRIGGER trg BEFORE INSERT ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
        );
        assert_eq!(
            run(
                &core,
                e,
                "alice",
                &mut s,
                &mut txn,
                "INSERT INTO s.tt (id) VALUES (1)"
            ),
            "0A000"
        );
    });
}
