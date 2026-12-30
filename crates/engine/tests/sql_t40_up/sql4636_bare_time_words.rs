//! 裸の `current_date`・`current_time`・`current_timestamp`・`localtime`・`localtimestamp` の結果を固定する
//! （SQL-37 のポインタ。Issue #4636）。同名の列がある表に対して流し、値と列の取り違えを型で区別する。

use crate::sql3748_common::{new_core, session_for, tx_as, verdict};

const WORDS: [&str; 5] = [
    "current_date",
    "current_time",
    "current_timestamp",
    "localtime",
    "localtimestamp",
];

/// 期待値。1 行は `<語>\t<文>\t<結果>`。実行時刻で変わる数字は落としてある。
const GOLDEN: &str = include_str!("sql4636_bare_time_words.golden");

const WORLD: [&str; 9] = [
    "CREATE TABLE c (id BIGINT PRIMARY KEY, x TEXT, \"current_date\" TEXT, \"current_time\" TEXT, \
     \"current_timestamp\" TEXT, \"localtime\" TEXT, \"localtimestamp\" TEXT)",
    "INSERT INTO c (id, x, \"current_date\", \"current_time\", \"current_timestamp\", \"localtime\", \
     \"localtimestamp\") VALUES (1, 'p', 'a', 'a', 'a', 'a', 'a'), (2, 'q', 'b', 'b', 'b', 'b', 'b') \
     USING OPERATION_ID 'w1'",
    "CREATE TABLE src (id BIGINT PRIMARY KEY, x TEXT)",
    "INSERT INTO src (id, x) VALUES (1, 's') USING OPERATION_ID 'w2'",
    "CREATE TABLE ev (id BIGINT PRIMARY KEY, d DATE, ts TIMESTAMPTZ, tm TIME, n TEXT)",
    "CREATE TABLE s2 (id BIGINT PRIMARY KEY, \"current_date\" TEXT, \"current_time\" TEXT, \
     \"current_timestamp\" TEXT, \"localtime\" TEXT, \"localtimestamp\" TEXT)",
    "INSERT INTO s2 (id, \"current_date\", \"current_time\", \"current_timestamp\", \
     \"localtime\", \"localtimestamp\") \
     VALUES (7, 'zz', 'zz', 'zz', 'zz', 'zz') USING OPERATION_ID 'w3'",
    "CREATE TABLE s3 (id BIGINT PRIMARY KEY, \"current_date\" TEXT, \"current_time\" TEXT, \
     \"current_timestamp\" TEXT, \"localtime\" TEXT, \"localtimestamp\" TEXT)",
    "INSERT INTO s3 (id, \"current_date\", \"current_time\", \"current_timestamp\", \
     \"localtime\", \"localtimestamp\") \
     VALUES (8, 'zz', 'zz', 'zz', 'zz', 'zz') USING OPERATION_ID 'w4'",
];

/// `{w}` が対象の語。
const STATEMENTS: &[&str] = &[
    "SELECT {w} FROM c WHERE id = 1",
    "SELECT {w} AS v, x FROM c ORDER BY id",
    "SELECT {w}",
    "SELECT {w}(3) FROM c WHERE id = 1",
    "SELECT {w}() FROM c WHERE id = 1",
    "SELECT {w}(99) FROM c WHERE id = 1",
    "SELECT {w}::text FROM c WHERE id = 1",
    "SELECT {w} AT TIME ZONE 'UTC' FROM c WHERE id = 1",
    "SELECT extract(year FROM {w}) > 0 FROM c WHERE id = 1",
    "SELECT id FROM c WHERE {w} = {w}",
    "SELECT id FROM c WHERE x = {w}",
    "SELECT id FROM c WHERE {w} IS NOT NULL",
    "SELECT id FROM c WHERE {w} IN ({w})",
    "SELECT id FROM c WHERE {w} BETWEEN {w} AND {w}",
    "SELECT count(*) FROM c GROUP BY {w}",
    "SELECT x FROM c ORDER BY {w}, x",
    "SELECT DISTINCT ON ({w}) x FROM c ORDER BY {w}",
    "SELECT max({w}) FROM c",
    "SELECT count({w}) OVER (ORDER BY {w}) FROM c",
    "SELECT a.id, {w} FROM c a JOIN c b ON a.id = b.id ORDER BY a.id",
    "SELECT a.id FROM c a JOIN c b ON a.id = b.id AND {w} IS NOT NULL ORDER BY a.id",
    "SELECT q.v FROM (SELECT {w} AS v FROM c WHERE id = 1) q",
    "WITH w AS (SELECT {w} AS v FROM c WHERE id = 1) SELECT v FROM w",
    "SELECT id FROM c WHERE id IN (SELECT id FROM c WHERE {w} IS NOT NULL)",
    "SELECT {w} FROM c WHERE id = 1 UNION ALL SELECT {w} FROM c WHERE id = 2",
    "SELECT max({w}) FROM c UNION ALL SELECT max({w}) FROM c",
    "VALUES ({w})",
    "SELECT CASE WHEN id = 1 THEN {w} ELSE {w} END FROM c",
    "SELECT coalesce({w}, {w}) FROM c WHERE id = 1",
    "SELECT ARRAY[{w}] FROM c WHERE id = 1",
    "INSERT INTO ev (id, d, ts) VALUES (1, {w}, {w}) USING OPERATION_ID 'v1'",
    "INSERT INTO ev (id, n) VALUES (2, {w}) USING OPERATION_ID 'v2'",
    "INSERT INTO ev (id, tm) VALUES (3, {w}) USING OPERATION_ID 'v3'",
    "INSERT INTO ev (id) SELECT id + 3 FROM c WHERE {w} IS NOT NULL USING OPERATION_ID 'v4'",
    "UPDATE ev SET n = {w} WHERE id = 1 USING OPERATION_ID 'u1'",
    "UPDATE ev SET n = {w} FROM src WHERE ev.id = src.id USING OPERATION_ID 'u2'",
    "INSERT INTO ev (id) VALUES (1) ON CONFLICT (id) DO UPDATE SET n = {w} USING OPERATION_ID 'u3'",
    "MERGE INTO ev USING src ON ev.id = src.id WHEN MATCHED THEN UPDATE SET n = {w} USING OPERATION_ID 'm1'",
    "UPDATE ev SET n = 'z' WHERE id = 1 RETURNING {w} USING OPERATION_ID 'u4'",
    "DELETE FROM ev WHERE n = {w} AND id = 9 USING OPERATION_ID 'd1'",
    "CREATE TABLE ct AS SELECT {w} AS v FROM c USING OPERATION_ID 'c1'",
    "SELECT v FROM ct LIMIT 1",
    "COPY (SELECT {w} FROM c WHERE id = 1) TO STDOUT",
    "CREATE TABLE df (id BIGINT PRIMARY KEY, v TEXT DEFAULT {w})",
    "INSERT INTO df (id) VALUES (1) USING OPERATION_ID 'f1'",
    "SELECT v IS NOT NULL FROM df",
    "CREATE FUNCTION f() RETURNS TEXT AS {w}",
    "SELECT f() FROM c WHERE id = 1",
    "CREATE FUNCTION fs() RETURNS TEXT LANGUAGE sql AS $$ SELECT {w} $$",
    "SELECT fs()",
    "CREATE FUNCTION fp() RETURNS TEXT LANGUAGE plpgsql AS $$ BEGIN RETURN {w}; END $$",
    "SELECT fp()",
    "CREATE FUNCTION fd() RETURNS TEXT LANGUAGE plpgsql AS $$ DECLARE v text := {w}; BEGIN IF v IS NOT NULL THEN v := {w}; END IF; RETURN v; END $$",
    "SELECT fd()",
    "DO $$ BEGIN EXECUTE 'SELECT {w}'; END $$",
    "DO $$ BEGIN UPDATE c SET x = {w} WHERE id = 2; END $$",
    "SELECT x = 'q' FROM c WHERE id = 2",
    "CREATE VIEW bv AS SELECT id, {w} FROM c",
    "CREATE VIEW bw AS SELECT id FROM c WHERE {w} IS NOT NULL",
    "SELECT * FROM bw ORDER BY id",
    "ALTER TABLE c ADD CONSTRAINT ck CHECK (x <> {w})",
    "CREATE POLICY pol ON c USING (x <> {w})",
    "CREATE INDEX bi ON c (id) WHERE x = {w}",
    "CREATE INDEX be ON c ({w})",
    "SELECT x FROM c AS {w}",
    "SELECT x AS {w} FROM c WHERE id = 1",
    // 値を受け付けない右辺の形（エラー文にトークンの内部表現を出さない）。
    "SELECT id FROM c WHERE x IN ('a', {w})",
    "SELECT a.id FROM c a JOIN src b ON a.id = b.id WHERE a.x < {w}",
    "SELECT a.id FROM c a JOIN src b ON a.id = b.id AND a.x = {w}",
    "SELECT a.id FROM c a JOIN src b ON a.id = b.id WHERE a.x IN ('a', {w})",
    "UPDATE ev SET n = 'z' FROM src WHERE ev.id = src.id AND ev.n = {w} USING OPERATION_ID 'u5'",
    "DELETE FROM ev USING src WHERE ev.id = src.id AND ev.d < {w} USING OPERATION_ID 'd2'",
    "MERGE INTO ev USING src ON ev.id = src.id WHEN MATCHED AND ev.d < {w} THEN DELETE USING OPERATION_ID 'm2'",
    // 以前の版が同名の列を読んでいた形。
    "SELECT DISTINCT {w} FROM c",
    "SELECT sum(id) OVER (PARTITION BY {w}) FROM c",
    "DELETE FROM ev USING s2 WHERE ev.id = s2.id AND {w} = 'zz' USING OPERATION_ID 'd3'",
    "MERGE INTO ev USING s2 ON ev.id = s2.id WHEN NOT MATCHED THEN INSERT (id, n) VALUES (s2.id, {w}) USING OPERATION_ID 'm3'",
    "MERGE INTO ev USING s3 ON ev.id = s3.id WHEN NOT MATCHED THEN INSERT (id, d) VALUES (s3.id, {w}) USING OPERATION_ID 'm4'",
    "SELECT id FROM ev WHERE id = 8 AND d IS NOT NULL",
    // Tx を失敗させうる文は最後に置く。
    "BEGIN",
    "DECLARE cur CURSOR FOR SELECT {w} FROM c WHERE id = 1",
    "FETCH 1 FROM cur",
    "COMMIT",
];

/// 時刻で変わる数字の並びを `N` に置き換える（先頭の SQLSTATE は残す）。
fn normalize(got: &str) -> String {
    let (code, rest) = match got.get(5..6) {
        Some("|") => got.split_at(6),
        _ => ("", got),
    };
    let mut masked = String::with_capacity(rest.len());
    let mut in_number = false;
    for c in rest.chars() {
        if !c.is_ascii_digit() {
            masked.push(c);
        } else if !in_number {
            masked.push('N');
        }
        in_number = c.is_ascii_digit();
    }
    let rest = masked;
    format!("{code}{}", rest.replace('\n', " "))
}

#[test]
fn bare_words_keep_their_results() {
    let mut out = String::new();
    for word in WORDS {
        let (core, _g) = new_core(&format!("sql4636-bare-{word}"));
        let mut s = session_for("alice");
        let mut txn = core.new_session_transaction();
        for sql in WORLD {
            let r = tx_as(&core, "alice", &mut s, &mut txn, sql);
            assert!(r.is_ok(), "{sql}: {r:?}");
        }
        for template in STATEMENTS {
            let sql = template.replace("{w}", word);
            let got = verdict(&tx_as(&core, "alice", &mut s, &mut txn, &sql));
            out.push_str(&format!("{word}\t{template}\t{}\n", normalize(&got)));
        }
    }
    let diff: Vec<(&str, &str)> = out
        .lines()
        .zip(GOLDEN.lines())
        .filter(|(a, b)| a != b)
        .collect();
    assert!(diff.is_empty(), "(got, want): {diff:#?}");
    assert_eq!(out.lines().count(), GOLDEN.lines().count());
}
