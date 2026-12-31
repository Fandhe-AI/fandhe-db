//! 表・列のほかに、占有を待つ間に変わりうる権限の情報（関数の `EXECUTE`・`SEQUENCE` の SCHEMA・行ポリシー）のテスト
//! （SQL-40・RLS-12・SQL-80 のポインタ。Issue #4675）。同期点は、文が占有を待ち始める直前に置く。

use super::*;

const PATHS: [Path; 5] = [
    Path::Autocommit,
    Path::Txn,
    Path::Extended,
    Path::ExtendedTxn,
    Path::Implicit,
];

const WORLD: [&str; 24] = [
    "CREATE TABLE d (id BIGINT PRIMARY KEY, n BIGINT)",
    "INSERT INTO d (id, n) VALUES (1, 1), (2, 2)",
    "CREATE TABLE src (id BIGINT PRIMARY KEY, n BIGINT)",
    "INSERT INTO src (id, n) VALUES (1, 5), (6, 6)",
    "GRANT SELECT, INSERT, UPDATE, DELETE ON d, src TO act",
    "CREATE SEQUENCE sc.q",
    "GRANT USAGE, UPDATE ON SEQUENCE sc.q TO act",
    "CREATE SCHEMA s2",
    "GRANT USAGE ON SCHEMA s2 TO act",
    "CREATE SEQUENCE s2.q",
    "GRANT USAGE ON SEQUENCE s2.q TO act",
    "CREATE TABLE sc.df (id BIGINT PRIMARY KEY, n BIGINT DEFAULT nextval('s2.q'))",
    "GRANT INSERT ON sc.df TO act",
    "CREATE FUNCTION u(x) AS x + 10",
    "CREATE FUNCTION u2(x) AS u(x) + 1",
    "CREATE FUNCTION p(a BIGINT) RETURNS BIGINT LANGUAGE plpgsql AS $$ BEGIN RETURN a + 10; END $$",
    "CREATE FUNCTION p2(a BIGINT) RETURNS BIGINT LANGUAGE plpgsql AS $$ BEGIN RETURN p(a); END $$",
    "CREATE FUNCTION rs() RETURNS SETOF BIGINT LANGUAGE sql AS 'SELECT n FROM src'",
    "CREATE FUNCTION un() RETURNS BIGINT LANGUAGE sql AS 'SELECT nextval(''sc.q'')'",
    "CREATE FUNCTION pn() RETURNS BIGINT LANGUAGE plpgsql AS $$ DECLARE v BIGINT; BEGIN SELECT nextval('sc.q') INTO v; RETURN v; END $$",
    "CREATE FUNCTION pw(a BIGINT) RETURNS BIGINT LANGUAGE plpgsql AS $$ BEGIN INSERT INTO d (id, n) VALUES (a, a); RETURN a; END $$",
    "CREATE POLICY pp ON src FOR SELECT TO act USING (n = 6)",
    "CREATE POLICY pg ON d TO grp USING (true) WITH CHECK (true)",
    "INSERT INTO sc.t (id) VALUES (1)",
];

/// `sql` が占有を待ち始めたときに `changes` を確定させた応答と、同期点に届いたか。
fn during(path: Path, sql: &str, changes: &[&str]) -> (String, bool) {
    with_world(&WORLD, path, sql, changes)
}

fn with_world(setup: &[&str], path: Path, sql: &str, changes: &[&str]) -> (String, bool) {
    let race = Race {
        label: "writer-recheck-objects",
        setup,
        before: &[],
        first: &["SAVEPOINT a"],
        path,
        at: SyncPoint::WriterWaiting,
    };
    let (core, _g, s, calls) = race.start(changes);
    race.detail_on(&core, s, &calls, sql)
}

fn code(answer: &str) -> &str {
    if answer.starts_with("ok") {
        return "ok";
    }
    answer.split_once(':').map_or(answer, |(code, _)| code)
}

/// `sql` を流す経路。`COPY` は簡易クエリだけで受け取り、PL/pgSQL だけの読み取りは明示 Tx では占有を取らない。
fn paths(sql: &str) -> Vec<Path> {
    let skipped = |p: &Path| match p {
        Path::Extended | Path::ExtendedTxn | Path::Implicit if sql.starts_with("COPY") => true,
        Path::Txn | Path::ExtendedTxn => {
            ["SELECT p(1)", "SELECT p2(1)", "SELECT n FROM rs() AS r(n)"].contains(&sql)
        }
        _ => false,
    };
    PATHS.into_iter().filter(|p| !skipped(p)).collect()
}

/// `changes` が無ければ通り、待つ間に確定すれば `want` になることを、どの経路でも確かめる。
fn assert_refused(cases: &[(&str, &[&str], &str)]) {
    let mut wrong = Vec::new();
    for (sql, changes, want) in cases {
        for path in paths(sql) {
            let (plain, _) = during(path, sql, &[]);
            let (answer, reached) = during(path, sql, changes);
            // 文言に、SCHEMA の内部 ID（`#` で始まる名前）を出さない。
            let leaks = answer.contains('#');
            // 複数文は、占有を取った後に解析するので、消えた SCHEMA の応答も解析のときのものになる。
            let want = match (path, *want) {
                (Path::Implicit, "42P01") => "3F000",
                (_, want) => want,
            };
            if code(&plain) != "ok" || code(&answer) != want || !reached || leaks {
                wrong.push(format!(
                    "{path:?} {sql} / {changes:?}: {plain:.60} -> {answer:.60} (waited: {reached})"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// 関数の `EXECUTE`。関数を呼ぶ位置・入れ子の本体のどれでも、待つ間の取り消しが効く。
#[test]
fn a_function_revoked_while_waiting_is_refused() {
    let u: &[&str] = &["REVOKE EXECUTE ON FUNCTION u FROM PUBLIC"];
    let p: &[&str] = &["REVOKE EXECUTE ON FUNCTION p FROM PUBLIC"];
    let rs: &[&str] = &["REVOKE EXECUTE ON FUNCTION rs FROM PUBLIC"];
    let pw: &[&str] = &["REVOKE EXECUTE ON FUNCTION pw FROM PUBLIC"];
    let cases = [
        (
            "INSERT INTO d (id, n) SELECT id + 50, u(n) FROM src LIMIT 10",
            u,
        ),
        (
            "INSERT INTO d (id, n) SELECT id + 50, u2(n) FROM src LIMIT 10",
            u,
        ),
        ("INSERT INTO d (id, n) VALUES (9, 9) RETURNING u(n)", u),
        ("UPDATE d SET n = 5 WHERE u(n) > 0", u),
        (
            "UPDATE d SET n = 5 WHERE id IN (SELECT id FROM src WHERE u(n) > 0)",
            u,
        ),
        ("DELETE FROM d WHERE u(n) > 0", u),
        ("DELETE FROM d WHERE u2(n) > 0", u),
        ("EXPLAIN ANALYZE UPDATE d SET n = 5 WHERE u(n) > 0", u),
        ("SELECT nextval('sq'), u(n) FROM src", u),
        ("SELECT nextval('sq'), u(1)", u),
        ("SELECT u(n) FROM d WHERE id = 1 FOR UPDATE", u),
        ("SELECT n FROM d WHERE u(id) = 11 FOR UPDATE", u),
        ("COPY (SELECT nextval('sq'), u(n) FROM src) TO STDOUT", u),
        ("DO $$ BEGIN UPDATE d SET n = 5 WHERE u(n) > 0; END $$", u),
        ("SELECT p(1)", p),
        ("SELECT p2(1)", p),
        ("SELECT nextval('sq'), p(1)", p),
        (
            "DO $$ DECLARE v BIGINT; BEGIN v := p(1); INSERT INTO d (id, n) VALUES (9, v); END $$",
            p,
        ),
        ("SELECT n FROM rs() AS r(n)", rs),
        ("SELECT pw(9)", pw),
    ]
    .map(|(sql, changes)| (sql, changes, "42501"));
    assert_refused(&cases);
}

/// 採番する `SEQUENCE` の SCHEMA。表を持たない文でも、待つ間の `USAGE` の取り消しと SCHEMA の削除が効く。
#[test]
fn a_sequence_schema_revoked_while_waiting_is_refused() {
    let mut cases: Vec<(&str, &[&str], &str)> = Vec::new();
    for sql in [
        "SELECT nextval('sc.q')",
        "SELECT setval('sc.q', 5)",
        "SELECT nextval('sc.q') + 1",
        "SELECT nextval('sc.q'), currval('sc.q')",
        "SELECT nextval('sc.q'), n FROM src",
        "INSERT INTO d (id, n) VALUES (9, nextval('sc.q'))",
        "INSERT INTO d (id, n) SELECT id + 50, nextval('sc.q') FROM src LIMIT 9",
        "COPY (SELECT nextval('sc.q'), n FROM src) TO STDOUT",
        "DO $$ DECLARE v BIGINT; BEGIN SELECT nextval('sc.q') INTO v; END $$",
        "SELECT un()",
        "SELECT pn()",
    ] {
        cases.push((sql, &["REVOKE USAGE ON SCHEMA sc FROM act"], "42501"));
    }
    for sql in [
        "SELECT nextval('sc.q')",
        "SELECT setval('sc.q', 5)",
        "SELECT nextval('sc.q'), n FROM src",
        "INSERT INTO d (id, n) VALUES (9, nextval('sc.q'))",
    ] {
        cases.push((sql, &["DROP SCHEMA sc CASCADE"], "42P01"));
    }
    // 既定値の採番は、文が名前を書いた表の SCHEMA だけを見る（PG と同じ）。
    let by_default = "INSERT INTO sc.df (id) VALUES (9)";
    cases.push((by_default, &["REVOKE USAGE ON SCHEMA s2 FROM act"], "ok"));
    cases.push((by_default, &["REVOKE USAGE ON SCHEMA sc FROM act"], "42501"));
    assert_refused(&cases);
}

/// `Bind` の値で決まる `SEQUENCE` の名前（どの `$n` も `sc.q`）。採番の位置・数に依らず、占有の後の `USAGE` で判定する。
#[test]
fn a_bound_sequence_name_is_resolved_again_after_waiting() {
    let revoked: &[&str] = &["REVOKE USAGE ON SCHEMA sc FROM act"];
    let dropped: &[&str] = &["DROP SCHEMA sc CASCADE"];
    // 同じ名前の別の SEQUENCE。解決した後に入れ替わったので、明示 Tx はやり直させる。
    let replaced: &[&str] = &[
        "ALTER SCHEMA sc RENAME TO old",
        "CREATE SCHEMA sc",
        "GRANT USAGE ON SCHEMA sc TO act",
        "CREATE SEQUENCE sc.q",
        "GRANT USAGE ON SEQUENCE sc.q TO act",
    ];
    let mut wrong = Vec::new();
    for sql in [
        "SELECT nextval($1)",
        "SELECT nextval($1) + 1",
        "SELECT nextval($1), nextval($2)",
        "SELECT nextval('sq'), nextval($1)",
        "SELECT nextval($1), n FROM src",
        "SELECT nextval($1), currval($2)",
    ] {
        for (changes, want) in [
            (&[][..], "ok"),
            (revoked, "42501"),
            (dropped, "3F000 42P01"),
            (replaced, "ok 40001"),
        ] {
            for path in [Path::Extended, Path::ExtendedTxn] {
                let (answer, reached) = during(path, sql, changes);
                if !want.contains(code(&answer)) || !reached || answer.contains('#') {
                    wrong.push(format!("{path:?} {sql} / {changes:?}: {answer:.90}"));
                }
            }
        }
    }
    // 占有を取る前に名前を解決した文だけが、入れ替わりに当たる。
    let (answer, _) = during(Path::ExtendedTxn, "SELECT nextval($1)", replaced);
    assert_eq!(code(&answer), "40001", "{answer}");
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// 待つ間に増減したポリシーは、読み取りに効く種類（`SELECT`・`ALL`）だけが読む側に効く。
#[test]
fn only_policies_that_affect_reads_refuse_a_copying_insert() {
    let sql = "INSERT INTO d (id, n) SELECT id + 50, n FROM src LIMIT 10 RETURNING id";
    let mut setup = WORLD.to_vec();
    setup.push("ALTER TABLE src ENABLE ROW LEVEL SECURITY");
    let mut wrong = Vec::new();
    for (command, clause, refused) in [
        ("SELECT", "USING (n = 5)", true),
        ("ALL", "USING (n = 5)", true),
        ("INSERT", "WITH CHECK (n = 5)", false),
        ("UPDATE", "USING (n = 5)", false),
        ("DELETE", "USING (n = 5)", false),
    ] {
        let create = format!("CREATE POLICY x ON src FOR {command} TO act {clause}");
        let mut present = setup.clone();
        present.push(&create);
        for path in PATHS {
            for (before, change) in [
                (&setup, create.as_str()),
                (&present, "DROP POLICY x ON src"),
            ] {
                let (unchanged, _) = with_world(before, path, sql, &[]);
                let (got, reached) = with_world(before, path, sql, &[change]);
                let copies_first = matches!(path, Path::Autocommit | Path::Extended);
                let good = match (refused, copies_first) {
                    (false, _) => got == unchanged && code(&got) == "ok",
                    (true, true) => code(&got) == "40001",
                    (true, false) => got != unchanged && code(&got) == "ok",
                };
                if !reached || !good {
                    wrong.push(format!("{path:?} {change}: {unchanged:.150} -> {got:.150}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// 行ポリシー。待つ間の変更は、文の前に確定していたときと同じ結果になるか、`40001` で拒否される。
#[test]
fn a_row_policy_changed_while_waiting_is_applied_or_refused() {
    let enable: &[&str] = &["ALTER TABLE src ENABLE ROW LEVEL SECURITY"];
    let narrow: &[&str] = &["ALTER POLICY pp ON src USING (n = 7)"];
    let moved: &[&str] = &["ALTER POLICY pp ON src TO op"];
    let left: &[&str] = &["REVOKE grp FROM act"];
    let enabled = "ALTER TABLE src ENABLE ROW LEVEL SECURITY";
    let enabled_d = "ALTER TABLE d ENABLE ROW LEVEL SECURITY";
    let mut wrong = Vec::new();
    let mut check = |before: Option<&str>, sql: &str, changes: &[&str]| {
        let mut setup = WORLD.to_vec();
        setup.extend(before);
        let mut settled = setup.clone();
        settled.extend(changes);
        for path in paths(sql) {
            let (unchanged, _) = with_world(&setup, path, sql, &[]);
            let (want, _) = with_world(&settled, path, sql, &[]);
            let (got, reached) = with_world(&setup, path, sql, changes);
            // 変更が結果に出ない組は、何も確かめていない。
            let shows = unchanged != want;
            if !reached || !shows || (got != want && code(&got) != "40001") {
                wrong.push(format!(
                    "{path:?} {sql} / {changes:?}: {unchanged:.90} -> {got:.90}, want {want:.90}"
                ));
            }
        }
    };
    for sql in [
        "INSERT INTO d (id, n) SELECT id + 50, n FROM src LIMIT 10",
        "INSERT INTO d (id, n) SELECT id + 50, n FROM src LIMIT 10 RETURNING id",
        "INSERT INTO d (id, n) SELECT id, n FROM src LIMIT 10 ON CONFLICT (id) DO UPDATE SET n = 9",
        "INSERT INTO d (id, n) SELECT 60, count(*) FROM src RETURNING n",
        "SELECT nextval('sq'), n FROM src",
        "SELECT n FROM src WHERE n > 0 FOR UPDATE",
        "UPDATE d SET n = src.n FROM src WHERE d.id = src.id",
        "UPDATE d SET n = 5 WHERE id IN (SELECT id FROM src)",
        "DELETE FROM d WHERE id IN (SELECT id FROM src)",
        "MERGE INTO d USING src ON d.id = src.id WHEN MATCHED THEN UPDATE SET n = src.n",
    ] {
        check(None, sql, enable);
    }
    let copied = "INSERT INTO d (id, n) SELECT id + 50, n FROM src LIMIT 10";
    check(Some(enabled), copied, narrow);
    check(Some(enabled), copied, moved);
    check(
        Some(enabled_d),
        "INSERT INTO src (id, n) SELECT id + 50, n FROM d LIMIT 10",
        left,
    );
    check(Some(enabled_d), "INSERT INTO d (id, n) VALUES (9, 9)", left);
    assert!(wrong.is_empty(), "{wrong:#?}");
}
