//! 列名だけが入る位置の裸の日時の語は、同名の列を読む（`main` の既存の結果を変えない。SQL-37 のポインタ。
//! Issue #4636）。保存済みの関数の本体が同じ結果を返し、同じ行へ書くことと、列権限の要求も固定する。

use crate::sql3748_common::{ctx, new_core, session_for, tx_as, verdict, wire_ext};
use engine::core::EngineCore;
use engine::sql::mode::SessionState;

const WORDS: [&str; 5] = [
    "current_date",
    "current_time",
    "current_timestamp",
    "localtime",
    "localtimestamp",
];

/// `{w}` は対象の語。裸で書いた結果が、引用付きの名前（列）で書いた結果と一致する読み取り。
const READS: &[&str] = &[
    "SELECT count(*) FROM q GROUP BY {w} ORDER BY 1",
    "SELECT count(*) FROM q GROUP BY {w} ORDER BY 1 LIMIT 1",
    "SELECT count(*) FROM q GROUP BY x, {w} ORDER BY 1",
    "SELECT count(*) FROM q GROUP BY ROLLUP({w}) ORDER BY 1",
    "SELECT count(*) FROM q GROUP BY {w} HAVING count(*) > 1",
    "SELECT DISTINCT {w} FROM q",
    "SELECT DISTINCT x, {w} FROM q ORDER BY x",
    "SELECT id, count(*) OVER (PARTITION BY {w}) FROM q ORDER BY id",
    "SELECT id, sum(id) OVER (PARTITION BY {w} ORDER BY id) FROM q ORDER BY id",
    "SELECT id, row_number() OVER (ORDER BY {w}, id DESC) FROM q ORDER BY id",
    "SELECT q.id, {w} FROM q JOIN p ON q.id = p.id ORDER BY q.id",
    "SELECT q.id FROM q JOIN p ON q.id = p.id WHERE {w} = 'a' ORDER BY q.id",
    "SELECT q.id FROM q JOIN p ON p.y = {w} ORDER BY q.id",
    "SELECT q.id FROM q JOIN p ON q.id = p.id ORDER BY {w}, q.id DESC",
    "SELECT count(*) FROM q JOIN p ON q.id = p.id GROUP BY {w} ORDER BY 1",
    "SELECT max({w}) FROM q JOIN p ON q.id = p.id",
    "WITH c ({w}) AS (SELECT x FROM q) SELECT count(*) AS k FROM c GROUP BY {w}",
];

/// 書き込み。`o` の内容と件数を比べ、毎回巻き戻す。
const WRITES: &[&str] = &[
    "UPDATE o SET n = {w} FROM q WHERE o.id = q.id",
    "UPDATE o SET n = 'u' FROM q WHERE o.id = q.id AND {w} = 'a'",
    "DELETE FROM o USING q WHERE o.id = q.id AND {w} IS NOT NULL",
    "MERGE INTO o USING q ON o.id = q.id WHEN MATCHED THEN UPDATE SET n = {w}",
    "MERGE INTO o USING q ON o.id = q.id WHEN MATCHED AND {w} = 'a' THEN DELETE",
    "MERGE INTO o USING q ON o.m = q.id WHEN NOT MATCHED THEN INSERT (id, n) VALUES (q.id + 10, {w})",
    "INSERT INTO o (id, m) SELECT count(*) + 20, count(*) FROM q GROUP BY {w} ORDER BY 1 LIMIT 1",
];

/// 関数の本体。`{k}` は関数名の連番。
const FUNCTIONS: &[&str] = &[
    "CREATE FUNCTION f{k}() RETURNS BIGINT LANGUAGE sql AS $$ SELECT count(*) FROM q GROUP BY {w} ORDER BY 1 LIMIT 1 $$",
    "CREATE FUNCTION f{k}() RETURNS BIGINT LANGUAGE plpgsql AS $$ DECLARE v BIGINT; BEGIN SELECT count(*) INTO v FROM q GROUP BY {w} ORDER BY 1 LIMIT 1; RETURN v; END $$",
    "CREATE FUNCTION f{k}() RETURNS BIGINT LANGUAGE plpgsql AS $$ DECLARE r RECORD; k BIGINT := 0; BEGIN FOR r IN SELECT DISTINCT {w} FROM q LOOP k := k + 1; END LOOP; RETURN k; END $$",
    "CREATE FUNCTION f{k}() RETURNS BIGINT LANGUAGE plpgsql AS $$ DECLARE r RECORD; k BIGINT := 0; BEGIN FOR r IN SELECT count(*) OVER (PARTITION BY {w}) AS c FROM q LOOP k := k * 10 + r.c; END LOOP; RETURN k; END $$",
    "CREATE FUNCTION f{k}() RETURNS BIGINT LANGUAGE plpgsql AS $$ DECLARE v BIGINT; BEGIN SELECT count(*) INTO v FROM q JOIN p ON q.id = p.id WHERE {w} = 'a'; RETURN v; END $$",
];

fn run_all(core: &EngineCore, session: &mut SessionState, sqls: &[String]) -> Vec<String> {
    let mut txn = core.new_session_transaction();
    sqls.iter()
        .map(|sql| verdict(&tx_as(core, "alice", session, &mut txn, sql)))
        .collect()
}

fn world(word: &str, label: &str) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = new_core(label);
    let mut s = session_for("alice");
    let n = format!("\"{word}\"");
    let setup: Vec<String> = [
        "CREATE TABLE q (id BIGINT PRIMARY KEY, x TEXT, {n} TEXT)",
        "INSERT INTO q (id, x, {n}) VALUES (1, 'r', 'a'), (2, 's', 'a'), (3, 't', 'b') \
         USING OPERATION_ID 's1'",
        "CREATE TABLE p (id BIGINT PRIMARY KEY, y TEXT)",
        "INSERT INTO p (id, y) VALUES (1, 'a'), (3, 'b') USING OPERATION_ID 's2'",
        "CREATE TABLE o (id BIGINT PRIMARY KEY, n TEXT, m BIGINT)",
        "INSERT INTO o (id, n) VALUES (1, 'o'), (2, 'o'), (3, 'o') USING OPERATION_ID 's3'",
    ]
    .iter()
    .map(|sql| sql.replace("{n}", &n))
    .collect();
    for (sql, got) in setup.iter().zip(run_all(&core, &mut s, &setup)) {
        assert!(!got.contains('|'), "{sql}: {got}");
    }
    (core, g)
}

#[test]
// tracked: #3534
fn a_bare_word_in_a_name_only_position_reads_the_column() {
    let mut bad = Vec::new();
    for word in WORDS {
        let (core, _g) = world(word, &format!("sql4636-pos-{word}"));
        let mut s = session_for("alice");
        let quoted = format!("\"{word}\"");
        for (k, template) in READS.iter().enumerate() {
            let got = run_all(
                &core,
                &mut s,
                &[
                    template.replace("{w}", word),
                    template.replace("{w}", &quoted),
                ],
            );
            if got.first() != got.last() || got.iter().any(|g| g.contains('|')) {
                bad.push(format!("{word} read {k}: {template} => {got:?}"));
            }
            // 拡張クエリでも同じ結果になる。
            let mut txn = core.new_session_transaction();
            let extended = verdict(&wire_ext(
                &core,
                "alice",
                &mut s,
                &mut txn,
                &template.replace("{w}", word),
            ));
            if Some(&extended) != got.last() {
                bad.push(format!("{word} extended {k}: {template} => {extended}"));
            }
        }
        for (k, template) in WRITES.iter().enumerate() {
            let mut outcomes = Vec::new();
            for (turn, spelled) in [word, quoted.as_str()].iter().enumerate() {
                let sqls = [
                    "BEGIN".to_string(),
                    format!(
                        "{} USING OPERATION_ID 'w{k}-{turn}'",
                        template.replace("{w}", spelled)
                    ),
                    "SELECT id, n, m FROM o ORDER BY id".to_string(),
                    "ROLLBACK".to_string(),
                ];
                outcomes.push(run_all(&core, &mut s, &sqls));
            }
            let failed = outcomes.iter().flatten().any(|g| g.contains('|'));
            if failed || outcomes.first() != outcomes.last() {
                bad.push(format!("{word} write: {template} => {outcomes:?}"));
            }
        }
        for (k, template) in FUNCTIONS.iter().enumerate() {
            let mut results = Vec::new();
            for (turn, spelled) in [word, quoted.as_str()].iter().enumerate() {
                let name = format!("{k}{turn}");
                let create = template.replace("{k}", &name).replace("{w}", spelled);
                results.push(run_all(
                    &core,
                    &mut s,
                    &[create, format!("SELECT f{name}()")],
                ));
            }
            let failed = results.iter().flatten().any(|g| g.contains('|'));
            if failed
                || results.first().and_then(|r| r.last()) != results.last().and_then(|r| r.last())
            {
                bad.push(format!("{word} function: {template} => {results:?}"));
            }
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// 集計と併用する窓のキーの裸の語は値のまま（全グループが 1 区画）。裸と引用付きの併記は拒否する。
/// `SELECT DISTINCT` の先頭が裸の語だけのビューは作れない。2 番目以降の列は作れる。
#[test]
// intentional: docs/design/datetime-scalar-functions.md
fn grouped_window_keys_and_distinct_views_keep_the_previous_results() {
    for word in WORDS {
        let (core, _g) = world(word, &format!("sql4636-grouped-{word}"));
        let mut s = session_for("alice");
        let got = run_all(
            &core,
            &mut s,
            &[
                format!(
                    "SELECT x, count(*) OVER (PARTITION BY {word}) FROM q \
                     GROUP BY x, {word} ORDER BY x"
                ),
                format!(
                    "SELECT x, count(*) OVER (PARTITION BY {word}, \"{word}\") FROM q \
                     GROUP BY x, \"{word}\" ORDER BY x"
                ),
                format!("CREATE VIEW v AS SELECT DISTINCT {word} FROM q"),
                format!("CREATE VIEW va AS SELECT DISTINCT {word} AS a FROM q"),
                format!("CREATE VIEW vx AS SELECT DISTINCT x, {word} FROM q"),
            ],
        );
        let [whole, mixed, view, aliased, second] = got.as_slice() else {
            panic!("{got:?}");
        };
        // `current_time`（timetz）の値は未対応なので、値と読んだ結果は拒否になる。
        if word == "current_time" {
            assert!(whole.starts_with("0A000|"), "{whole}");
        } else {
            assert_eq!(whole.matches("Integer(3)").count(), 3, "{word}: {whole}");
        }
        assert!(mixed.starts_with("0A000|"), "{word}: {mixed}");
        assert!(view.starts_with("42601|"), "{word}: {view}");
        assert!(aliased.starts_with("42601|"), "{word}: {aliased}");
        assert!(!second.contains('|'), "{word}: {second}");
    }
}

/// 名前として読む裸の語にも列権限を要求する。
#[test]
fn a_name_read_from_a_bare_word_requires_the_column_privilege() {
    for word in WORDS {
        let (core, _g) = new_core(&format!("sql4636-acl-{word}"));
        let c = ctx("alice");
        let mut operator = session_for("alice");
        for sql in ["CREATE ROLE own", "CREATE ROLE r"] {
            core.execute_sql_in_session(&c, &mut operator, sql)
                .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        }
        let role = |id: u64| {
            let mut s = SessionState::default();
            s.bind_role_ids(id, id);
            assert!(s.bind_resolution_tenant("alice"));
            s
        };
        let mut owner = role(1);
        owner.allow_ddl();
        for sql in [
            format!("CREATE TABLE q (id BIGINT, x TEXT, \"{word}\" TEXT)"),
            "CREATE TABLE p (id BIGINT)".to_string(),
            "GRANT SELECT (id, x) ON q TO r".to_string(),
            "GRANT SELECT ON p TO r".to_string(),
        ] {
            core.execute_sql_in_session(&c, &mut owner, &sql)
                .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        }
        let mut reader = role(2);
        for template in [
            "SELECT count(*) FROM q GROUP BY {w}",
            "SELECT DISTINCT {w} FROM q",
            "SELECT count(*) OVER (PARTITION BY {w}) FROM q",
            "SELECT q.id, {w} FROM q JOIN p ON q.id = p.id",
            "SELECT q.id FROM q JOIN p ON q.id = p.id WHERE {w} = 'a'",
        ] {
            let sql = template.replace("{w}", word);
            let got = verdict(&core.execute_sql_in_session(&c, &mut reader, &sql));
            assert!(got.starts_with("42501|"), "{sql}: {got}");
        }
    }
}
