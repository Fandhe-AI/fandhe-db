//! 引用付きの `"user"`・`"current_user"`・`"session_user"`・`"current_role"`・`"current_catalog"` は
//! 名前であり、同じ文を普通の名前で書いたときと同じ結果になる（SQL-37 のポインタ。Issue #4609）。

use engine::core::EngineCore;
use engine::sql::mode::SessionState;

use crate::sql3748_common::{ctx, new_core, session_for, verdict};

const NAMES: [&str; 5] = [
    "user",
    "current_user",
    "session_user",
    "current_role",
    "current_catalog",
];

/// 1 つの世界で `name` を名前に使う文を順に流し、各文の結果を返す。名前の綴りは `?` にそろえる。
fn script(name: &str, label: &str) -> Vec<String> {
    let (core, _g) = new_core(label);
    let mut s = session_for("alice");
    let q = format!("\"{name}\"");
    let mut out = Vec::new();
    for template in STATEMENTS {
        let sql = template.replace("{n}", &q).replace("{raw}", name);
        // 字句エラーの位置は名前の長さで変わるため落とす。
        let mut got = run(&core, &mut s, &sql).replace(name, "?");
        if let Some(at) = got.find(" (near byte ") {
            got.truncate(at);
        }
        out.push(format!("{template} => {got}"));
    }
    out
}

fn run(core: &EngineCore, s: &mut SessionState, sql: &str) -> String {
    verdict(&core.execute_sql_in_session(&ctx("alice"), s, sql))
}

const STATEMENTS: &[&str] = &[
    // 列名・別名
    "CREATE TABLE c (id BIGINT PRIMARY KEY, {n} TEXT)",
    "INSERT INTO c (id, {n}) VALUES (1, 'x') USING OPERATION_ID 'o1'",
    "SELECT {n} FROM c",
    "SELECT c.{n} FROM c",
    "SELECT {n} AS {n} FROM c WHERE {n} = 'x' ORDER BY {n}",
    "SELECT upper({n}) FROM c WHERE {n} IN ('x') AND {n} IS NOT NULL",
    "SELECT {n} FROM c WHERE {n} LIKE 'x%'",
    "SELECT count({n}) FROM c GROUP BY {n}",
    "SELECT DISTINCT ON ({n}) {n} FROM c ORDER BY {n}",
    "SELECT a.{n} FROM c a JOIN c b ON a.{n} = b.{n}",
    "SELECT a.id FROM c a JOIN c b ON a.id = b.id WHERE a.{n} = 'x'",
    "SELECT id FROM c WHERE id IN (SELECT id FROM c WHERE {n} = 'x')",
    "SELECT id FROM c a WHERE EXISTS (SELECT 1 FROM c b WHERE b.id = a.id AND b.{n} = 'x')",
    "WITH w AS (SELECT {n} FROM c) SELECT {n} FROM w",
    "SELECT {n} FROM (SELECT {n} FROM c) AS d",
    "SELECT {n} FROM c UNION SELECT {n} FROM c",
    "SELECT {n} || 'y' FROM c",
    "SELECT CASE WHEN {n} = 'x' THEN {n} ELSE {n} END FROM c",
    "SELECT row_number() OVER (ORDER BY {n}), {n} FROM c",
    "EXPLAIN SELECT {n} FROM c WHERE {n} = 'x'",
    "SELECT {n} FROM c ORDER BY {n} LIMIT 1 FOR UPDATE",
    "CREATE VIEW v AS SELECT {n} FROM c",
    "SELECT {n} FROM v",
    "CREATE VIEW v2 AS SELECT id FROM c WHERE {n} = 'x'",
    "SELECT id FROM v2",
    "CREATE INDEX ON c ({n})",
    "UPDATE c SET {n} = 'x' WHERE {n} = 'x' RETURNING {n} USING OPERATION_ID 'o2'",
    "UPDATE c SET {n} = {n} || '' WHERE id = 1 RETURNING {n} USING OPERATION_ID 'o3'",
    "INSERT INTO c (id, {n}) VALUES (1, 'x') ON CONFLICT (id) DO UPDATE SET {n} = EXCLUDED.{n} USING OPERATION_ID 'o4'",
    "MERGE INTO c USING c AS src ON c.id = src.id WHEN MATCHED THEN UPDATE SET {n} = src.{n} USING OPERATION_ID 'o5'",
    "INSERT INTO c (id, {n}) SELECT 2, {n} FROM c WHERE id = 1 USING OPERATION_ID 'o6'",
    "DELETE FROM c WHERE {n} = 'x' AND id = 2 USING OPERATION_ID 'o7'",
    "ALTER TABLE c ADD COLUMN extra TEXT",
    "ALTER TABLE c ADD CHECK ({n} IS NOT NULL)",
    "SELECT {n} FROM c",
    "ALTER TABLE c RENAME COLUMN {n} TO renamed",
    "ALTER TABLE c RENAME COLUMN renamed TO {n}",
    "CREATE TABLE ck (id BIGINT PRIMARY KEY, {n} TEXT CHECK ({n} <> ''))",
    "INSERT INTO ck (id, {n}) VALUES (1, 'ok') USING OPERATION_ID 'o8'",
    // 表名（public）
    "CREATE TABLE {n} (n INTEGER)",
    "INSERT INTO {n} (n) VALUES (1) USING OPERATION_ID 't1'",
    "SELECT n FROM {n}",
    "SELECT {n}.n FROM {n}",
    "SELECT * FROM {n} WHERE n = 1",
    "SELECT count(*) FROM {n}",
    "SELECT a.n FROM {n} a JOIN c b ON a.n = b.id",
    "UPDATE {n} SET n = 2 WHERE n = 1 USING OPERATION_ID 't2'",
    "DELETE FROM {n} WHERE n = 2 USING OPERATION_ID 't3'",
    "ALTER TABLE {n} ADD COLUMN m TEXT",
    "CREATE INDEX ON {n} (m)",
    "DROP TABLE {n}",
    // 表の別名
    "SELECT {n}.id FROM c AS {n}",
    "SELECT {n}.id FROM c {n} WHERE {n}.id = 1",
    // SCHEMA 配下と型
    "CREATE SCHEMA s",
    "SET search_path TO s, public",
    "CREATE TABLE {n} (n INTEGER)",
    "INSERT INTO {n} (n) VALUES (1) USING OPERATION_ID 's1'",
    "SELECT n FROM {n}",
    "CREATE TYPE {n} AS ENUM ('a')",
    "SET search_path TO public",
    // 明示トランザクション・カーソル・セーブポイント
    "BEGIN",
    "CREATE TABLE {n} (n INTEGER)",
    "INSERT INTO {n} (n) VALUES (1) USING OPERATION_ID 'x1'",
    "SELECT n FROM {n}",
    "SAVEPOINT {n}",
    "ROLLBACK TO SAVEPOINT {n}",
    "RELEASE SAVEPOINT {n}",
    "DECLARE {n} CURSOR FOR SELECT id FROM c",
    "FETCH 1 FROM {n}",
    "CLOSE {n}",
    "COMMIT",
    // PL/pgSQL の変数とトリガ
    "CREATE FUNCTION f() RETURNS TEXT LANGUAGE plpgsql AS 'DECLARE {n} text; BEGIN {n} := ''v''; RETURN {n}; END'",
    "SELECT f()",
    // 列単位の権限
    "CREATE ROLE r",
    "GRANT SELECT ({n}) ON c TO r",
    "SET ROLE r",
    "SELECT {n} FROM c",
    "SELECT id FROM c",
    "RESET ROLE",
    // その他の名前の位置
    "CREATE ROLE {n}",
    "GRANT SELECT ON c TO {n}",
    "REVOKE SELECT ON c FROM {n}",
    "GRANT {n} TO r",
    "SET ROLE {n}",
    "RESET ROLE",
    "ALTER ROLE {n} RENAME TO renamed_role",
    "DROP ROLE renamed_role",
    "CREATE SCHEMA {n}",
    "SET search_path TO {n}, public",
    "CREATE TABLE in_named (n INTEGER)",
    "SELECT current_schema()",
    "SET search_path TO public",
    "DROP SCHEMA {n} CASCADE",
    "CREATE SEQUENCE {n}",
    "SELECT nextval('{raw}')",
    "DROP SEQUENCE {n}",
    "CREATE FUNCTION {n}(a INTEGER) RETURNS INTEGER AS 'a'",
    "SELECT {n}(1)",
    "DROP FUNCTION {n}",
    "CREATE FUNCTION g({n} INTEGER) RETURNS INTEGER AS '\"{raw}\" + 1'",
    "SELECT g(1)",
    "CREATE VIEW {n} AS SELECT id FROM c",
    "SELECT id FROM {n}",
    "DROP VIEW {n}",
    "CREATE MATERIALIZED VIEW {n} AS SELECT id FROM c",
    "SELECT id FROM {n}",
    "DROP MATERIALIZED VIEW {n}",
    "CREATE TYPE {n} AS ENUM ('a')",
    "CREATE TABLE ty (v {n})",
    "CREATE INDEX {n} ON c (id)",
    "DROP INDEX {n}",
    "ALTER TABLE c ADD CONSTRAINT {n} CHECK (id > 0)",
    "ALTER TABLE c DROP CONSTRAINT {n}",
    "CREATE TRIGGER {n} AFTER INSERT ON c FOR EACH ROW EXECUTE FUNCTION g()",
    "ALTER TABLE c RENAME TO {n}",
    "TRUNCATE TABLE {n} USING OPERATION_ID 'tr'",
    "ALTER TABLE {n} RENAME TO c",
    "CREATE TABLE ct AS SELECT {n} FROM c USING OPERATION_ID 'ctas'",
    "SELECT {n} FROM ct",
    "CREATE TABLE fk (id BIGINT PRIMARY KEY, {n} BIGINT REFERENCES c (id))",
    "CREATE TABLE u (id BIGINT PRIMARY KEY, {n} TEXT, UNIQUE ({n}))",
    "SELECT {n} FROM u WHERE {n} = ANY (ARRAY['x'])",
    "SELECT {n} FROM c WHERE {n} BETWEEN 'a' AND 'z'",
    "SELECT {n} FROM c WHERE NOT ({n} = 'x' OR {n} IS NULL)",
    "SELECT {n} FROM c WHERE ({n}, id) = ('x', 1)",
    "SELECT {n}, count(*) FROM c GROUP BY {n} HAVING count(*) > 0 ORDER BY {n}",
    "SELECT id FROM c a WHERE {n} = (SELECT max({n}) FROM c)",
    "SELECT id FROM c, LATERAL (SELECT c.{n} AS z) AS l",
    "SELECT d.z FROM c, LATERAL (SELECT {n} AS z FROM c c2 LIMIT 1) AS d",
    "WITH d AS (DELETE FROM c WHERE {n} = 'none' RETURNING {n}) SELECT {n} FROM d USING OPERATION_ID 'cte'",
];

/// 対照の名前 `plain_u` と違う結果になる文だけを `(名前, 文 => 結果)` で返す。
fn differences() -> Vec<String> {
    let control = script("plain_u", "sql4609-names-plain");
    let mut out = Vec::new();
    for name in NAMES {
        for (i, (got, want)) in script(name, &format!("sql4609-names-{name}"))
            .iter()
            .zip(&control)
            .enumerate()
        {
            if got != want {
                out.push(format!("{name} #{i}: {got}"));
            }
        }
    }
    out
}

#[test]
fn quoted_identity_words_behave_like_ordinary_names() {
    let got = differences();
    // 予約ロール名の拒否だけが普通の名前と異なる。
    let role_statements = [
        "CREATE ROLE {n}",
        "SET ROLE {n}",
        "ALTER ROLE {n} RENAME TO renamed_role",
        "DROP ROLE renamed_role",
    ];
    let unexpected: Vec<&String> = got
        .iter()
        .filter(|line| {
            !role_statements
                .iter()
                .any(|r| line.contains(&format!(": {r} =>")))
        })
        .collect();
    assert!(unexpected.is_empty(), "{unexpected:#?}");
    // `current_catalog` は予約ロール名ではない。
    assert_eq!(got.len(), 4 * role_statements.len(), "{got:#?}");
}

/// 拡張クエリの `$n` の型推論・束縛も、引用付きの名前を普通の名前と同じに扱う。
#[test]
fn quoted_identity_words_infer_parameters_like_ordinary_names() {
    const WITH_PARAM: &[&str] = &[
        "INSERT INTO c (id, {n}) VALUES (2, $1) USING OPERATION_ID 'p1'",
        "SELECT id FROM c WHERE {n} = $1",
        "SELECT id FROM c WHERE $1 = {n}",
        "SELECT id FROM c WHERE {n} IN ($1) ORDER BY {n}",
        "SELECT a.id FROM c a JOIN c b ON a.id = b.id WHERE a.{n} = $1",
        "UPDATE c SET {n} = $1 WHERE {n} = 'x' USING OPERATION_ID 'p2'",
        "DELETE FROM c WHERE {n} = $1 USING OPERATION_ID 'p3'",
    ];
    let run_all = |name: &str| -> Vec<String> {
        let (core, _g) = new_core(&format!("sql4609-params-{name}"));
        let mut s = session_for("alice");
        let q = format!("\"{name}\"");
        for sql in [
            "CREATE TABLE c (id BIGINT PRIMARY KEY, {n} TEXT)",
            "INSERT INTO c (id, {n}) VALUES (1, 'x') USING OPERATION_ID 'o1'",
        ] {
            run(&core, &mut s, &sql.replace("{n}", &q));
        }
        WITH_PARAM
            .iter()
            .map(|template| {
                let sql = template.replace("{n}", &q);
                let result = core
                    .parse_sql_prepared(&sql)
                    .and_then(|p| core.bind_prepared(&p, &[Some(b"x".to_vec())]))
                    .and_then(|p| core.execute_parsed_in_session(&ctx("alice"), &mut s, &p));
                format!("{template} => {}", verdict(&result).replace(name, "?"))
            })
            .collect()
    };
    let control = run_all("plain_u");
    assert!(
        control.iter().any(|l| l.contains("=> rows [[")),
        "{control:#?}"
    );
    for name in NAMES {
        assert_eq!(run_all(name), control, "{name}");
    }
}
