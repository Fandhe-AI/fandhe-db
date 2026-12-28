//! 裸の `current_user`・`session_user`・`user`・`current_role`・`current_catalog`（SQL-37 のポインタ。
//! Issue #4609）。
//!
//! 検証する契約: 表を読む文と式の内側で実行中のセッションの値になる／裸の語は同名の列の値を返さない／
//! `SET ROLE`・改名・削除に追随する／定義の文脈と値を固定できない文は拒否して副作用を残さない。

use engine::core::EngineCore;
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;

use crate::sql3748_common::{ctx, new_core, session_for, tx_as, tx_ok, verdict, wire_ext};

fn run(core: &EngineCore, s: &mut SessionState, sql: &str) -> String {
    verdict(&core.execute_sql_in_session(&ctx("alice"), s, sql))
}

fn code(core: &EngineCore, s: &mut SessionState, sql: &str) -> String {
    match core.execute_sql_in_session(&ctx("alice"), s, sql) {
        Ok(_) => "ok".to_string(),
        Err(e) => e.wire_code().to_string(),
    }
}

fn rows(values: &[&[&str]]) -> String {
    let rows: Vec<String> = values
        .iter()
        .map(|r| {
            let cells: Vec<String> = r.iter().map(|c| format!("Text({c:?})")).collect();
            format!("[{}]", cells.join(", "))
        })
        .collect();
    format!("rows [{}]", rows.join(", "))
}

fn ids(v: &[i64]) -> String {
    let rows: Vec<String> = v.iter().map(|i| format!("[SignedInteger({i})]")).collect();
    format!("rows [{}]", rows.join(", "))
}

/// 列 `"user"` に目印の値を持つ表 `c` と、列名の重ならない表 `d`。
fn world(label: &str) -> (EngineCore, crate::temp_db::CleanupGuard, SessionState) {
    let (core, g) = new_core(label);
    let mut s = session_for("alice");
    s.set_session_user("login_u");
    for sql in [
        "CREATE TABLE c (id BIGINT PRIMARY KEY, \"user\" TEXT)",
        "INSERT INTO c (id, \"user\") VALUES (1, 'SENT_B'), (2, 'SENT_A') USING OPERATION_ID 'o1'",
        "CREATE TABLE d (k BIGINT PRIMARY KEY, x TEXT)",
        "INSERT INTO d (k, x) VALUES (1, 'login_u'), (2, 'other') USING OPERATION_ID 'o2'",
    ] {
        assert_ne!(code(&core, &mut s, sql), "42601", "{sql}");
    }
    (core, g, s)
}

#[test]
fn values_are_the_session_identity_in_reads() {
    let (core, _g, mut s) = world("sql4609-values");
    let me = "login_u";
    for word in [
        "current_user",
        "session_user",
        "user",
        "current_role",
        "USER",
        "Current_User",
    ] {
        let sql = format!("SELECT {word} FROM c WHERE id = 1");
        assert_eq!(run(&core, &mut s, &sql), rows(&[&[me]]), "{sql}");
    }
    assert_eq!(
        run(&core, &mut s, "SELECT current_catalog FROM c WHERE id = 1"),
        rows(&[&["fandhe_db"]])
    );
    for (sql, want) in [
        ("SELECT user", rows(&[&[me]])),
        (
            "SELECT upper(user), user || 'y' FROM c WHERE id = 1",
            rows(&[&["LOGIN_U", "login_uy"]]),
        ),
        (
            "SELECT CASE WHEN id = 1 THEN user ELSE current_catalog END FROM c",
            rows(&[&[me], &["fandhe_db"]]),
        ),
        (
            "SELECT coalesce(user, 'n') FROM c WHERE id = 1",
            rows(&[&[me]]),
        ),
        ("SELECT max(user) FROM c", rows(&[&[me]])),
        (
            "SELECT user FROM c UNION SELECT user FROM d",
            rows(&[&[me]]),
        ),
        ("SELECT k FROM d WHERE x = current_user", ids(&[1])),
        ("SELECT k FROM d WHERE current_user = x", ids(&[1])),
        ("SELECT id FROM c WHERE user LIKE 'login%'", ids(&[1, 2])),
        ("SELECT id FROM c WHERE user IS NULL", ids(&[])),
        (
            "SELECT id FROM c WHERE user IS DISTINCT FROM 'a'",
            ids(&[1, 2]),
        ),
        (
            "SELECT id FROM c WHERE EXISTS (SELECT 1 FROM d WHERE x = current_user) AND id = 1",
            ids(&[1]),
        ),
        ("SELECT id FROM c ORDER BY user, id", ids(&[1, 2])),
    ] {
        assert_eq!(run(&core, &mut s, sql), want, "{sql}");
    }
    assert_eq!(run(&core, &mut s, "EXPLAIN SELECT user FROM c"), "Explain");
}

/// 裸の語は、同名の列があっても列の値を返さない（値になるか拒否になる）。
// tracked: #4609
#[test]
fn bare_words_never_read_the_column_of_the_same_name() {
    let (core, _g, mut s) = world("sql4609-sentinel");
    assert_eq!(
        run(&core, &mut s, "SELECT user AS z, id FROM c WHERE id = 1"),
        "rows [[Text(\"login_u\"), SignedInteger(1)]]"
    );
    // キーも値（全行が同じ値なので 1 行。列を読むなら 2 行になる）。
    assert_eq!(
        run(
            &core,
            &mut s,
            "SELECT DISTINCT ON (user) user, id FROM c ORDER BY user, id"
        ),
        "rows [[Text(\"login_u\"), SignedInteger(1)]]"
    );
    assert_eq!(
        run(
            &core,
            &mut s,
            "SELECT \"user\" FROM c a JOIN d ON a.id = d.k"
        ),
        rows(&[&["SENT_B"], &["SENT_A"]])
    );
    // 列名を直接読む位置は、列の値も順序も返さず拒否する。
    // tracked: #4609
    for sql in [
        "SELECT DISTINCT user FROM c",
        "SELECT user, count(*) FROM c GROUP BY user",
        "SELECT count(*) FROM c GROUP BY ROLLUP (user)",
        "SELECT row_number() OVER (ORDER BY user), id FROM c",
        "SELECT count(*) OVER (PARTITION BY user), id FROM c",
        "SELECT a.id, user FROM c a JOIN d ON a.id = d.k",
        "SELECT a.id FROM c a JOIN d ON a.id = d.k WHERE user = 'SENT_B'",
        "SELECT user, count(*) FROM c a JOIN d ON a.id = d.k GROUP BY user",
    ] {
        assert_eq!(code(&core, &mut s, sql), "0A000", "{sql}");
    }
    assert!(!run(&core, &mut s, "SELECT string_agg(user, ',') FROM c").contains("SENT"));
    for sql in [
        "SELECT id FROM c WHERE user = 'SENT_A'",
        "SELECT id FROM c WHERE 'SENT_A' = user",
        "SELECT id FROM c WHERE user IN ('SENT_A', 'SENT_B')",
        "SELECT id FROM c WHERE user BETWEEN 'S' AND 'T'",
        "SELECT id FROM c WHERE user LIKE 'SENT%'",
        "SELECT id FROM c WHERE user = ANY (ARRAY['SENT_A'])",
    ] {
        assert_eq!(run(&core, &mut s, sql), ids(&[]), "{sql}");
    }
    assert_eq!(
        run(&core, &mut s, "SELECT count(DISTINCT user) FROM c"),
        "rows [[Integer(1)]]"
    );
    // 引用付きは列。
    assert_eq!(
        run(&core, &mut s, "SELECT \"user\" FROM c ORDER BY id"),
        rows(&[&["SENT_B"], &["SENT_A"]])
    );
}

/// ビュー・CTE・派生表・一時表の列 `"user"` に対しても、裸の語は値になる
/// （列の順で並べると `[2, 1]`、値の順なら `[1, 2]`）。
#[test]
fn bare_words_are_values_over_relations_exposing_the_column() {
    let (core, _g, mut s) = world("sql4609-relations");
    for sql in [
        "CREATE VIEW v AS SELECT id, \"user\" FROM c",
        "CREATE TEMP TABLE tt (id BIGINT PRIMARY KEY, \"user\" TEXT)",
        "INSERT INTO tt (id, \"user\") VALUES (1, 'SENT_B'), (2, 'SENT_A')",
    ] {
        assert_ne!(code(&core, &mut s, sql), "42601", "{sql}");
    }
    assert_eq!(
        run(&core, &mut s, "SELECT \"user\" FROM tt ORDER BY id"),
        rows(&[&["SENT_B"], &["SENT_A"]])
    );
    let cte = "WITH q AS (SELECT \"user\", id FROM c) ";
    let derived = "(SELECT \"user\", id FROM c) q";
    for (prefix, from) in [("", "v"), (cte, "q"), ("", derived), ("", "tt")] {
        let sql = format!("{prefix}SELECT user FROM {from}");
        assert_eq!(
            run(&core, &mut s, &sql),
            rows(&[&["login_u"], &["login_u"]]),
            "{sql}"
        );
        let sql = format!("{prefix}SELECT id FROM {from} WHERE user = 'SENT_A'");
        assert_eq!(run(&core, &mut s, &sql), ids(&[]), "{sql}");
        let sql = format!("{prefix}SELECT id FROM {from} ORDER BY user, id");
        assert_eq!(run(&core, &mut s, &sql), ids(&[1, 2]), "{sql}");
    }
}

#[test]
fn update_from_and_copy_distinguish_quoted_and_bare_words() {
    use engine::core::CopyPlan;
    let (core, _g, mut s) = world("sql4609-copy");
    for (sql, want) in [
        ("COPY c (\"user\") TO STDOUT", ["SENT_B", "SENT_A"]),
        (
            "COPY (SELECT \"user\" FROM c) TO STDOUT",
            ["SENT_B", "SENT_A"],
        ),
        (
            "COPY (SELECT user FROM c) TO STDOUT",
            ["login_u", "login_u"],
        ),
    ] {
        let Ok(CopyPlan::To(_, result, _)) = core.begin_copy(&ctx("alice"), &s, sql) else {
            panic!("{sql}");
        };
        let got: Vec<_> = result
            .rows
            .iter()
            .map(|r| format!("{:?}", r.cells))
            .collect();
        let want: Vec<_> = want.iter().map(|w| format!("[Text({w:?})]")).collect();
        assert_eq!(got, want, "{sql}");
    }
    let got = run(
        &core,
        &mut s,
        "UPDATE d SET x = upper(user) FROM c WHERE c.id = d.k RETURNING d.x \
         USING OPERATION_ID 'u1'",
    );
    assert!(got.contains("LOGIN_U") && !got.contains("SENT"), "{got}");
    assert_eq!(
        run(&core, &mut s, "SELECT x FROM d ORDER BY k"),
        rows(&[&["LOGIN_U"], &["LOGIN_U"]])
    );
}

#[test]
fn writes_use_the_executing_session_value() {
    let (core, _g, mut s) = world("sql4609-writes");
    for sql in [
        "DELETE FROM c WHERE user = 'SENT_A' USING OPERATION_ID 'w1'",
        "UPDATE c SET \"user\" = user WHERE id = 1 USING OPERATION_ID 'w2'",
    ] {
        run(&core, &mut s, sql);
    }
    assert_eq!(
        run(&core, &mut s, "SELECT \"user\" FROM c ORDER BY id"),
        rows(&[&["login_u"], &["SENT_A"]])
    );
    run(
        &core,
        &mut s,
        "INSERT INTO c (id, \"user\") SELECT k + 10, current_user FROM d WHERE k = 1 \
         USING OPERATION_ID 'w3'",
    );
    run(
        &core,
        &mut s,
        "INSERT INTO c (id, \"user\") VALUES (2, 'q') ON CONFLICT (id) DO UPDATE \
         SET \"user\" = current_role USING OPERATION_ID 'w4'",
    );
    run(
        &core,
        &mut s,
        "CREATE TABLE ct AS SELECT user FROM d USING OPERATION_ID 'w5'",
    );
    assert_eq!(
        run(&core, &mut s, "SELECT \"user\" FROM c ORDER BY id"),
        rows(&[&["login_u"], &["login_u"], &["login_u"]])
    );
    assert_eq!(
        run(&core, &mut s, "SELECT \"user\" FROM ct"),
        rows(&[&["login_u"], &["login_u"]])
    );
    let out = core
        .execute_sql_in_session(
            &ctx("alice"),
            &mut s,
            "DELETE FROM c WHERE user = current_user AND id = 11 RETURNING user \
             USING OPERATION_ID 'w6'",
        )
        .expect("returning");
    let SqlOutcome::Returning(out) = out else {
        panic!("expected RETURNING: {out:?}");
    };
    assert_eq!(out.rows_affected, 1);
}

/// 定義の文脈・定数式・関数形は拒否し、定義も行も残さず、同じ `OPERATION_ID` を使える。
// intentional: docs/design/role-privilege-model.md
#[test]
fn definitions_and_constant_positions_reject_without_side_effects() {
    let (core, _g, mut s) = world("sql4609-reject");
    for (sql, want) in [
        (
            "INSERT INTO c (id, \"user\") VALUES (30, user) USING OPERATION_ID 'r1'",
            "42601",
        ),
        ("SELECT current_user()", "42601"),
        ("SELECT current_user() FROM c", "42601"),
        ("CREATE VIEW v AS SELECT user FROM c", "0A000"),
        (
            "CREATE VIEW v AS SELECT id FROM c WHERE user = 'a'",
            "0A000",
        ),
        ("CREATE MATERIALIZED VIEW v AS SELECT user FROM c", "0A000"),
        (
            "CREATE TABLE k (id BIGINT PRIMARY KEY, t TEXT CHECK (t <> user))",
            "42601",
        ),
        (
            "CREATE TABLE k (id BIGINT PRIMARY KEY, t TEXT DEFAULT user)",
            "42601",
        ),
        (
            "CREATE TABLE k (id BIGINT PRIMARY KEY, t TEXT GENERATED ALWAYS AS (user) STORED)",
            "42P17",
        ),
        ("CREATE INDEX i ON c ((user))", "42P17"),
        ("CREATE INDEX i ON c (id) WHERE user = 'a'", "42P17"),
        ("CREATE INDEX i ON c (lower(user))", "42P17"),
        ("ALTER TABLE c ADD CHECK (user <> 'x')", "42601"),
        ("CREATE POLICY p ON c USING (user = 'x')", "0A000"),
        ("CREATE FUNCTION e() RETURNS TEXT AS current_user", "0A000"),
        (
            "DELETE FROM d WHERE x = current_user USING OPERATION_ID 'r1' PARTITIONED",
            "0A000",
        ),
    ] {
        assert_eq!(code(&core, &mut s, sql), want, "{sql}");
    }
    assert_eq!(code(&core, &mut s, "SELECT * FROM v"), "42P01");
    assert_eq!(code(&core, &mut s, "SELECT * FROM k"), "42P01");
    assert_eq!(
        run(&core, &mut s, "SELECT count(*) FROM c"),
        "rows [[Integer(2)]]"
    );
    assert_eq!(
        code(
            &core,
            &mut s,
            "INSERT INTO c (id, \"user\") VALUES (30, 'ok') USING OPERATION_ID 'r1'"
        ),
        "ok"
    );
}

/// 引用付きの列名は定義の文脈で列参照のまま保存され、再読込後も同じ列を読む。
#[test]
fn quoted_columns_stay_usable_in_definitions() {
    let (core, _g, mut s) = world("sql4609-definitions");
    for sql in [
        "ALTER TABLE c ADD CHECK (\"user\" <> 'x')",
        "CREATE POLICY p ON c USING (\"user\" <> 'x')",
        "CREATE INDEX i ON c (lower(\"user\"))",
        "CREATE INDEX ip ON c (id) WHERE \"user\" = 'SENT_A'",
        "CREATE VIEW v1 AS SELECT id FROM c WHERE \"user\" = 'SENT_A'",
        "CREATE TABLE g (id BIGINT PRIMARY KEY, \"user\" TEXT, \
         t TEXT GENERATED ALWAYS AS (upper(\"user\")) STORED)",
        "INSERT INTO g (id, \"user\") VALUES (1, 'ab') USING OPERATION_ID 'g1'",
    ] {
        assert_ne!(code(&core, &mut s, sql), "42601", "{sql}");
    }
    assert_eq!(run(&core, &mut s, "SELECT t FROM g"), rows(&[&["AB"]]));
    assert_eq!(run(&core, &mut s, "SELECT id FROM v1"), ids(&[2]));
    assert_eq!(
        code(
            &core,
            &mut s,
            "INSERT INTO c (id, \"user\") VALUES (3, 'x') USING OPERATION_ID 'g2'"
        ),
        "23514"
    );
}

/// 値は `$n` と併用できる。
#[test]
fn values_combine_with_parameters() {
    let (core, _g, mut s) = world("sql4609-params");
    for (sql, want) in [
        ("SELECT k FROM d WHERE current_user = $1", ids(&[])),
        (
            "SELECT k FROM d WHERE x = current_user AND k = $1",
            ids(&[1]),
        ),
        (
            "SELECT k FROM d WHERE x = current_user OR x = $1",
            ids(&[1]),
        ),
        (
            "SELECT current_user FROM d WHERE k = $1",
            rows(&[&["login_u"]]),
        ),
    ] {
        let got = core
            .parse_sql_prepared(sql)
            .and_then(|p| core.bind_prepared(&p, &[Some(b"1".to_vec())]))
            .and_then(|p| core.execute_parsed_in_session(&ctx("alice"), &mut s, &p));
        assert_eq!(verdict(&got), want, "{sql}");
    }
}

/// 列権限: 引用付きの列名を書き込み先にする文は、その列の読み取り権限を要求しない。
#[test]
fn quoted_write_targets_do_not_demand_column_reads() {
    let (core, _g, _s) = world("sql4609-privilege");
    let mut op = session_for("alice");
    assert_eq!(code(&core, &mut op, "CREATE ROLE adm"), "ok");
    assert_eq!(code(&core, &mut op, "CREATE ROLE writer"), "ok");
    let mut adm = session_for("alice");
    assert!(adm.bind_resolution_tenant("alice"));
    adm.bind_role_ids(1, 1);
    for sql in [
        "GRANT SELECT (id), UPDATE ON c TO writer",
        "GRANT INSERT ON c TO writer",
    ] {
        assert_eq!(code(&core, &mut adm, sql), "ok", "{sql}");
    }
    let mut writer = engine::sql::mode::SessionState::default();
    assert!(writer.bind_resolution_tenant("alice"));
    writer.bind_role_ids(2, 2);
    assert_eq!(code(&core, &mut writer, "SELECT \"user\" FROM c"), "42501");
    for sql in [
        "UPDATE c SET \"user\" = 'z' WHERE id = 1 USING OPERATION_ID 'p1'",
        "INSERT INTO c (id, \"user\") VALUES (9, 'z') USING OPERATION_ID 'p2'",
    ] {
        assert_eq!(code(&core, &mut writer, sql), "ok", "{sql}");
    }
}

/// 名前を持たないセッションは値を返さない。
// intentional: docs/design/role-privilege-model.md
#[test]
fn sessions_without_a_name_are_rejected() {
    let (core, _g, _s) = world("sql4609-anonymous");
    let mut anonymous = session_for("alice");
    for sql in ["SELECT current_user", "SELECT user FROM c"] {
        assert_eq!(code(&core, &mut anonymous, sql), "0A000", "{sql}");
    }
    assert_eq!(
        code(&core, &mut anonymous, "SELECT current_catalog FROM c"),
        "ok"
    );
}

/// ロール ID は空の DB では 1 始まりで採番される（`adm`=1・`member`=2・`r_two`=3）。`s` は `member` に束縛する。
fn role_world(label: &str) -> (EngineCore, crate::temp_db::CleanupGuard, SessionState) {
    let (core, g, _s) = world(label);
    let mut op = session_for("alice");
    for sql in ["CREATE ROLE adm", "CREATE ROLE member", "CREATE ROLE r_two"] {
        assert_eq!(code(&core, &mut op, sql), "ok", "{sql}");
    }
    let mut adm = session_for("alice");
    adm.bind_role_ids(1, 1);
    for sql in [
        "GRANT r_two TO member",
        "GRANT SELECT ON c TO member",
        "GRANT SELECT ON c TO r_two",
    ] {
        assert_eq!(code(&core, &mut adm, sql), "ok", "{sql}");
    }
    let mut s = session_for("alice");
    s.set_session_user("login_u");
    s.bind_role_ids(2, 2);
    (core, g, s)
}

// intentional: docs/design/role-privilege-model.md
#[test]
fn values_follow_set_role_rename_and_drop() {
    let (core, _g, mut s) = role_world("sql4609-roles");
    let sql = "SELECT current_user, session_user FROM c WHERE id = 1";
    assert_eq!(run(&core, &mut s, sql), rows(&[&["member", "member"]]));
    assert_eq!(code(&core, &mut s, "SET ROLE r_two"), "ok");
    assert_eq!(run(&core, &mut s, sql), rows(&[&["r_two", "member"]]));
    let mut admin = session_for("alice");
    assert_eq!(
        code(&core, &mut admin, "ALTER ROLE r_two RENAME TO r_new"),
        "ok"
    );
    assert_eq!(run(&core, &mut s, sql), rows(&[&["r_new", "member"]]));
    assert_eq!(code(&core, &mut s, "RESET ROLE"), "ok");
    assert_eq!(run(&core, &mut s, sql), rows(&[&["member", "member"]]));
    // 削除済みロールはユーザー名へ代替しない。
    let mut ghost = session_for("alice");
    ghost.set_session_user("login_u");
    ghost.bind_role_ids(99, 99);
    for sql in ["SELECT current_user", "SELECT session_user"] {
        assert_eq!(code(&core, &mut ghost, sql), "42501", "{sql}");
    }
    assert_eq!(code(&core, &mut ghost, "SELECT current_catalog"), "ok");
}

/// 同じ準備済み文は実行のたびに現在のロールの値を返す。`DECLARE` は拒否してカーソルを残さない。
// tracked: #4609
#[test]
fn prepared_statements_follow_the_role_and_cursors_are_rejected() {
    let (core, _g, mut s) = role_world("sql4609-prepared");
    let mut txn = core.new_session_transaction();
    let sql = "SELECT current_user FROM c WHERE id = 1";
    let prepared = core.parse_sql_prepared(sql).expect("parse");
    for (role, want) in [("member", "member"), ("r_two", "r_two")] {
        assert_eq!(code(&core, &mut s, &format!("SET ROLE {role}")), "ok");
        let parsed = core.bind_prepared(&prepared, &[]).expect("bind");
        let got = core.execute_parsed_in_session(&ctx("alice"), &mut s, &parsed);
        assert_eq!(verdict(&got), rows(&[&[want]]), "{role}");
        let extended = wire_ext(&core, "alice", &mut s, &mut txn, sql);
        assert_eq!(verdict(&extended), rows(&[&[want]]), "{role}");
    }
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    for declare in [
        "DECLARE cur CURSOR FOR SELECT current_user FROM c",
        "DECLARE cur CURSOR WITH HOLD FOR SELECT id FROM c WHERE \"user\" <> user",
    ] {
        let got = tx_as(&core, "alice", &mut s, &mut txn, declare);
        assert!(
            verdict(&got).starts_with("0A000"),
            "{declare}: {}",
            verdict(&got)
        );
        tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
        tx_ok(&core, &mut s, &mut txn, "BEGIN");
        let fetch = tx_as(&core, "alice", &mut s, &mut txn, "FETCH 1 FROM cur");
        assert!(verdict(&fetch).starts_with("34000"), "{declare}");
        tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
        tx_ok(&core, &mut s, &mut txn, "BEGIN");
    }
}

/// SQL 関数の本体は呼び出し側のセッション（`SECURITY INVOKER`）の値を返す。
#[test]
fn function_bodies_return_the_invoker_value() {
    let (core, _g, mut s) = world("sql4609-bodies");
    for sql in [
        "CREATE FUNCTION p() RETURNS TEXT LANGUAGE sql AS 'SELECT current_user'",
        "CREATE FUNCTION q() RETURNS TEXT LANGUAGE plpgsql AS 'BEGIN RETURN current_user; END'",
    ] {
        assert_eq!(code(&core, &mut s, sql), "ok", "{sql}");
    }
    for name in ["login_u", "other_u"] {
        s.set_session_user(name);
        for sql in ["SELECT p()", "SELECT q()"] {
            assert_eq!(run(&core, &mut s, sql), rows(&[&[name]]), "{sql}");
        }
    }
}

/// トリガ本体も呼び出し側の値を読む。`WHEN` 句は `NEW`／`OLD` の列に限る。
// tracked: #4609
#[test]
fn trigger_bodies_read_the_invoker_value_and_when_rejects() {
    let (core, _g, mut s) = world("sql4609-trigger");
    for sql in [
        "CREATE SCHEMA s",
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, x TEXT)",
        "CREATE FUNCTION tg() RETURNS trigger LANGUAGE plpgsql \
         AS $$ BEGIN NEW.x := current_user; RETURN NEW; END $$",
        "CREATE TRIGGER t1 BEFORE INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION tg()",
        "INSERT INTO s.t (id, x) VALUES (1, 'z') USING OPERATION_ID 'tg1'",
    ] {
        assert_ne!(code(&core, &mut s, sql), "42601", "{sql}");
    }
    assert_eq!(
        run(&core, &mut s, "SELECT x FROM s.t"),
        rows(&[&["login_u"]])
    );
    assert_eq!(
        code(
            &core,
            &mut s,
            "CREATE TRIGGER t2 BEFORE INSERT ON s.t FOR EACH ROW \
             WHEN (NEW.x = current_user) EXECUTE FUNCTION tg()"
        ),
        "0A000"
    );
}
