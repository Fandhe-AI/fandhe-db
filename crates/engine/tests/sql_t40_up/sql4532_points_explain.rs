//! 明示 Tx の実行する `EXPLAIN`（読み取り）の検証・計画の時点（SQL-40・RLS-12 ポインタ。Issue #4532）。

use engine::core::EngineCore;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;

use crate::sql3748_common::{ctx, session_for};
use crate::sql4532_points_merge::{role, run, world, REVOKE_TABLE};

fn code<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> String {
    core.execute_sql_in_txn(&ctx("alice"), session, txn, sql)
        .map_or_else(|e| e.wire_code().to_string(), |_| "ok".to_string())
}

/// 拡張クエリの Parse → Describe → Bind → Execute の応答。
fn extended<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> String {
    let mut go = || {
        let prepared = core.parse_sql_prepared_with_declared_in_txn(session, txn, sql, &[])?;
        core.describe_prepared_in_txn(session, txn, &prepared)?;
        let parsed = core.bind_prepared_in_txn(session, txn, &prepared, &[])?;
        core.execute_parsed_in_txn(&ctx("alice"), session, txn, &parsed)
    };
    go().map_or_else(|e| e.wire_code().to_string(), |_| "ok".to_string())
}

/// `BEGIN` の後に列を落とした明示 Tx で、必要なら表の権限を取り消してから `sql` を流した応答。
fn after_drop(sql: &str, revoke: bool, through_extended: bool) -> String {
    let (core, _guard) = world("sql4532-explain-analyze");
    let mut reader = role(2);
    let mut txn = core.new_session_transaction();
    assert_eq!(code(&core, &mut reader, &mut txn, "BEGIN"), "ok");
    for change in ["DROP VIEW s.v", "ALTER TABLE s.qt DROP COLUMN k"] {
        run(&core, &mut session_for("alice"), change);
    }
    if revoke {
        run(&core, &mut role(1), REVOKE_TABLE);
    }
    if through_extended {
        extended(&core, &mut reader, &mut txn, sql)
    } else {
        code(&core, &mut reader, &mut txn, sql)
    }
}

/// 実行する `EXPLAIN` の読み取りの文は、素の `SELECT` と同じく `BEGIN` の時点の定義で検証・計画・実行し、同じ SQLSTATE を
/// 返す。実行しない `EXPLAIN` は最新、書き込みを含む文は占有の後の最新のまま。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn explain_analyze_of_a_read_uses_the_begin_catalog() {
    const PREFIXES: [&str; 3] = ["EXPLAIN ANALYZE", "EXPLAIN ANALYSE", "EXPLAIN (ANALYZE)"];
    let mut failures = Vec::new();
    for revoke in [false, true] {
        for through_extended in [false, true] {
            for statement in ["SELECT id, k FROM s.qt", "SELECT count(*) FROM s.qt"] {
                let plain = after_drop(statement, revoke, through_extended);
                for prefix in PREFIXES {
                    let sql = format!("{prefix} {statement}");
                    let got = after_drop(&sql, revoke, through_extended);
                    if got != plain {
                        failures.push(format!(
                            "revoke={revoke} ext={through_extended} {sql}: {got} / {plain}"
                        ));
                    }
                }
            }
        }
        let simple = after_drop("SELECT id, k FROM s.qt", revoke, false);
        // `BEGIN` の後に定義が替わった表の読み取りは `40001`、取り消し済みなら権限が先（Issue #4726）。
        if simple != if revoke { "42501" } else { "40001" } {
            failures.push(format!("revoke={revoke} SELECT: {simple}"));
        }
    }
    for (sql, revoke, expected) in [
        ("EXPLAIN SELECT id, k FROM s.qt", false, "42703"),
        ("EXPLAIN SELECT id, k FROM s.qt", true, "42501"),
        (
            "EXPLAIN ANALYZE UPDATE s.qt SET id = 2 WHERE id = 1",
            false,
            "40001",
        ),
        (
            "EXPLAIN ANALYZE UPDATE s.qt SET id = 2 WHERE id = 1",
            true,
            "42501",
        ),
    ] {
        let got = after_drop(sql, revoke, false);
        if got != expected {
            failures.push(format!("revoke={revoke} {sql}: {got} / {expected}"));
        }
    }
    // `BEGIN` の後に削除された表は、実行する `EXPLAIN` も素の `SELECT` と同じ `42P01`（Issue #4726）。
    for prefix in PREFIXES {
        let sql = format!("{prefix} SELECT id, nosuch FROM s.qt");
        let (core, _guard) = world("sql4532-explain-analyze-errors");
        let mut reader = role(2);
        let before = core
            .execute_sql_in_session(&ctx("alice"), &mut reader, &sql)
            .map(|_| ())
            .map_err(|e| e.to_string());
        let mut txn = core.new_session_transaction();
        assert_eq!(code(&core, &mut reader, &mut txn, "BEGIN"), "ok");
        for change in ["DROP VIEW s.v", "DROP TABLE s.qt"] {
            run(&core, &mut session_for("alice"), change);
        }
        let got = core
            .execute_sql_in_txn(&ctx("alice"), &mut reader, &mut txn, &sql)
            .map(|_| ())
            .map_err(|e| e.to_string());
        let dropped = Err("undefined table: qt".to_string());
        if got != dropped || before == dropped {
            failures.push(format!("{sql}: {got:?} / {before:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// 明示 Tx の前後で権限・定義を変えて `sql` を流し、（応答、次に採番される値）を返す。
fn numbering(state: &str, sql: &str) -> (String, String) {
    let (core, _guard) = world("sql4532-explain-numbering");
    let mut owner = role(1);
    for setup in [
        "CREATE SEQUENCE sq START 1",
        "GRANT USAGE, SELECT, UPDATE ON SEQUENCE sq TO rb",
        "CREATE FUNCTION s.fs() RETURNS bigint AS 'SELECT nextval(''sq'')' LANGUAGE sql",
        "CREATE FUNCTION s.fp() RETURNS bigint LANGUAGE plpgsql AS $$ BEGIN RETURN nextval('sq'); END $$",
    ] {
        run(&core, &mut owner, setup);
    }
    let mut reader = role(2);
    // セッションの関数を作る操作は運用者の権限（DDL の許可）を要するので、その関数を呼ぶ文だけで許可する。
    if sql.contains(" fs()") {
        run(
            &core,
            &mut reader,
            "CREATE FUNCTION fs() RETURNS bigint AS 'SELECT nextval(''sq'')' LANGUAGE sql",
        );
    }
    if sql.contains(" fp()") {
        run(
            &core,
            &mut reader,
            "CREATE FUNCTION fp() RETURNS bigint LANGUAGE plpgsql AS $$ BEGIN RETURN nextval('sq'); END $$",
        );
    }
    if state == "granted-later" || state == "never" {
        run(&core, &mut owner, REVOKE_TABLE);
    }
    let mut txn = core.new_session_transaction();
    assert_eq!(code(&core, &mut reader, &mut txn, "BEGIN"), "ok");
    match state {
        "revoked" => run(&core, &mut owner, REVOKE_TABLE),
        "granted-later" => run(&core, &mut owner, "GRANT SELECT ON s.qt TO rb"),
        "dropped" => {
            for change in ["DROP VIEW s.v", "ALTER TABLE s.qt DROP COLUMN k"] {
                run(&core, &mut session_for("alice"), change);
            }
        }
        _ => {}
    }
    let got = code(&core, &mut reader, &mut txn, sql);
    let _ = code(&core, &mut reader, &mut txn, "ROLLBACK");
    let next = core
        .execute_sql_in_session(&ctx("alice"), &mut role(2), "SELECT nextval('sq')")
        .map(|out| match out {
            engine::sql::SqlOutcome::Query(q) => format!("{:?}", q.rows[0].cells[0]),
            _ => "?".to_string(),
        })
        .unwrap_or_else(|e| e.wire_code().to_string());
    (got, next)
}

/// 投影で採番する走査の実行する `EXPLAIN` は、素の `SELECT` と同じ時点・権限の判定になる。`FROM` のある文は関数の中の
/// 採番を受理せず、`FROM` の無い文に `EXPLAIN` は付かない。拒否した文は採番を残さない。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn explain_analyze_of_a_numbering_scan_follows_the_plain_select() {
    let first = "SignedInteger(1)".to_string();
    let mut failures = Vec::new();
    for (state, expected) in [
        ("same", "ok"),
        ("revoked", "42501"),
        ("granted-later", "42501"),
        ("never", "42501"),
    ] {
        for prefix in ["", "EXPLAIN ANALYZE ", "EXPLAIN (ANALYZE) "] {
            let sql = format!("{prefix}SELECT nextval('sq') FROM s.qt");
            let (got, next) = numbering(state, &sql);
            if got != expected || (expected != "ok" && next != first) {
                failures.push(format!("{state} {sql}: {got} {next}"));
            }
        }
        for (sql, refused) in [
            ("SELECT s.fs() FROM s.qt", "42883"),
            ("SELECT fs() FROM s.qt", "0A000"),
            ("SELECT id FROM s.qt WHERE fs() > 0", "0A000"),
        ] {
            for prefix in ["", "EXPLAIN ANALYZE ", "EXPLAIN (ANALYZE) "] {
                let sql = format!("{prefix}{sql}");
                let (got, next) = numbering(state, &sql);
                // SCHEMA の関数の名前は、`BEGIN` か最新の時点で表の権限が無ければ解決より先に拒否される。
                let refused = match state {
                    "revoked" | "granted-later" | "never" if sql.contains("s.fs()") => "42501",
                    _ => refused,
                };
                if got != refused || next != first {
                    failures.push(format!("{state} {sql}: {got} {next}"));
                }
            }
        }
        let (got, next) = numbering(state, "EXPLAIN ANALYZE SELECT fs()");
        if got != "42601" || next != first {
            failures.push(format!("{state} EXPLAIN without FROM: {got} {next}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// 採番する PL/pgSQL 関数を `FROM` のある文で呼ぶ形は、`BEGIN` の後に別の接続が権限や定義を変えても、実行する `EXPLAIN` と
/// 素の `SELECT` が同じ応答で拒否し、採番を残さない。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn explain_analyze_of_a_numbering_plpgsql_function_matches_the_plain_select() {
    let first = "SignedInteger(1)".to_string();
    let mut failures = Vec::new();
    for state in ["same", "revoked", "granted-later", "never", "dropped"] {
        for statement in [
            "SELECT s.fp() FROM s.qt",
            "SELECT fp() FROM s.qt",
            "SELECT s.fp(), k FROM s.qt",
            "SELECT fp(), k FROM s.qt",
        ] {
            let plain = numbering(state, statement);
            if plain.0 == "ok" || plain.1 != first {
                failures.push(format!("{state} {statement}: {plain:?}"));
            }
            for prefix in ["EXPLAIN ANALYZE ", "EXPLAIN (ANALYZE) "] {
                let got = numbering(state, &format!("{prefix}{statement}"));
                if got != plain {
                    failures.push(format!("{state} {prefix}{statement}: {got:?} / {plain:?}"));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
