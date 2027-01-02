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

/// 期待値。1 行は `<語>\t<文>\t<結果>`。実行時刻で変わる値は落としてある。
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
    // 値を受け付けない右辺の形（名前と同じエラーのまま）。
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

/// 時刻で変わる値だけを置き換える。件数・id・SQLSTATE は残す。
/// - 型付きの値（`Date(..)` 等）の中の数字は `N`
/// - 文字列の中の日付は `D`、時刻は `T`（小数部は無いことがある）
fn normalize(got: &str) -> String {
    mask_text_times(&mask_typed_values(got)).replace('\n', " ")
}

fn mask_typed_values(s: &str) -> String {
    const HEADS: [&str; 4] = ["Date(", "Time(", "Timestamp(", "TimestampTz("];
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    // 置き換え中の値の括弧の深さ。0 は値の外。
    let mut depth = 0usize;
    while let Some(c) = rest.chars().next() {
        if depth == 0 {
            if let Some(head) = HEADS.iter().find(|h| rest.starts_with(**h)) {
                out.push_str(head);
                rest = &rest[head.len()..];
                depth = 1;
                continue;
            }
        } else if c.is_ascii_digit() || c == '-' {
            out.push('N');
            rest = rest.trim_start_matches(|c: char| c.is_ascii_digit() || c == '-');
            continue;
        } else if c == '(' {
            depth += 1;
        } else if c == ')' {
            depth -= 1;
        }
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
    out
}

fn mask_text_times(s: &str) -> String {
    // `0` は数字 1 個。
    const SHAPES: [(&str, char); 2] = [("0000-00-00", 'D'), ("00:00:00", 'T')];
    let matches = |rest: &str, shape: &str| {
        rest.len() >= shape.len()
            && rest.bytes().zip(shape.bytes()).all(|(c, p)| match p {
                b'0' => c.is_ascii_digit(),
                _ => c == p,
            })
    };
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(c) = rest.chars().next() {
        if let Some((shape, mark)) = SHAPES.iter().find(|(shape, _)| matches(rest, shape)) {
            out.push(*mark);
            rest = &rest[shape.len()..];
            if *mark == 'T' {
                if let Some(fraction) = rest.strip_prefix('.') {
                    rest = fraction.trim_start_matches(|c: char| c.is_ascii_digit());
                }
            }
            continue;
        }
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
    out
}

#[test]
fn normalize_masks_only_the_clock() {
    for (got, want) in [
        ("rows [[Integer(1)]]", "rows [[Integer(1)]]"),
        (
            "rows [[SignedInteger(3), Date(20820)]]",
            "rows [[SignedInteger(3), Date(N)]]",
        ),
        ("DELETE 3", "DELETE 3"),
        (
            "Insert(InsertOutcome { rows_affected: 3, incremental: None })",
            "Insert(InsertOutcome { rows_affected: 3, incremental: None })",
        ),
        (
            "rows [[Array(Timestamp([Some(-12)]))], [TimestampTz(5), Time(0)]]",
            "rows [[Array(Timestamp([Some(N)]))], [TimestampTz(N), Time(N)]]",
        ),
        (
            "rows [[Text(\"2027-01-02 03:04:05.6\")], [Text(\"03:04:05\")]]",
            "rows [[Text(\"D T\")], [Text(\"T\")]]",
        ),
        (
            "22023|precision must be between 0 and 6",
            "22023|precision must be between 0 and 6",
        ),
    ] {
        assert_eq!(normalize(got), want, "{got}");
    }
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
