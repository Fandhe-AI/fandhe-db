//! 同名の実表と CTE・別名があるとき、どの引用付きの語でも普通の名前と同じ表を読むことの確認（SQL-25・Issue #4620）。
//!
//! 名前を読む走査が引用の印を見落とすと、CTE の自己参照に気付かず同名の実表を読む。台本の書き方と実行は
//! `sql4620_quoted_keyword_names` と同じで、期待値はどの語でも 1 つ（対照の `zz` を含む）。

use crate::sql4620_quoted_keyword_names::run_script;

/// 裸で書くと値・構文の語になる語と、句の語。最後の 2 語は `JOIN` の直後に置けない（`42601`。本変更の前から）。
const WORDS: &[&str] = &[
    "null",
    "true",
    "false",
    "array",
    "default",
    "case",
    "current_date",
    "current_time",
    "current_timestamp",
    "localtime",
    "localtimestamp",
    "join",
    "using",
    "only",
    "lateral",
];

const RELATIONS: &str = r#"
-- common table expressions over a table of the same name
CREATE TABLE {w} (n int PRIMARY KEY, k int) => ok
INSERT INTO {w} VALUES (1, 10), (2, 20) => ok
CREATE TABLE u (n int PRIMARY KEY, k int) => ok
INSERT INTO u VALUES (1, 100), (3, 300) => ok
CREATE TABLE d (n int PRIMARY KEY, p int) => ok
INSERT INTO d VALUES (1, NULL), (2, 1), (3, 2) => ok
WITH {w} AS (SELECT n FROM u) SELECT n FROM {w} => rows 1 | 3
WITH {w} (n) AS (SELECT n FROM {w}) SELECT n FROM {w} => rows 1 | 2
WITH c AS (SELECT n FROM {w}), {w} AS (SELECT n FROM u) SELECT x.n FROM c x JOIN {w} y ON x.n = y.n => rows 1
WITH RECURSIVE {w}(n) AS (SELECT n FROM {w}) SELECT n FROM {w} => 42P19
WITH RECURSIVE {w} AS (SELECT n FROM {w}) SELECT n FROM {w} => 42P19
WITH RECURSIVE {w}(n) AS (SELECT n FROM u WHERE n IN (SELECT n FROM {w})) SELECT n FROM {w} => 42P19
WITH RECURSIVE {w}(n) AS (SELECT n FROM {w} UNION ALL SELECT n FROM d) SELECT n FROM {w} => 42P19
WITH RECURSIVE {w}(n) AS (SELECT n FROM u) SELECT n FROM {w} => rows 1 | 3
WITH RECURSIVE {w}(n) AS (SELECT 5 UNION ALL SELECT n + 1 FROM {w} WHERE n < 7) SELECT n FROM {w} => rows 5 | 6 | 7
WITH RECURSIVE {w}({w}) AS (SELECT 1 UNION ALL SELECT {w} + 1 FROM {w} WHERE {w} < 3) SELECT {w} FROM {w} => rows 1 | 2 | 3
WITH RECURSIVE c(n) AS (SELECT n FROM {w}), {w}(n) AS (SELECT n FROM u) SELECT n FROM c => 0A000
WITH RECURSIVE c(n) AS (SELECT n FROM {w}), {w}(n) AS (SELECT n FROM c) SELECT n FROM c => 0A000
WITH RECURSIVE c(n) AS (SELECT n FROM {w} WHERE n = 1 UNION ALL SELECT c.n + 1 FROM c WHERE c.n < 3) SELECT n FROM c => rows 1 | 2 | 3
CREATE TABLE ct AS WITH RECURSIVE {w}(n) AS (SELECT n FROM {w}) SELECT n FROM {w} => 42P19
CREATE TABLE ct AS WITH {w} AS (SELECT n FROM u) SELECT n FROM {w} => ok
SELECT n FROM ct => rows 1 | 3
CREATE VIEW vr AS WITH RECURSIVE {w}(n) AS (SELECT n FROM {w}) SELECT n FROM {w} => 42P19
CREATE FUNCTION fr() RETURNS int LANGUAGE sql AS $$ WITH {w} AS (SELECT n FROM u) SELECT n FROM {w} ORDER BY n DESC $$ => ok
SELECT fr() => rows 3
CREATE FUNCTION fa() RETURNS int LANGUAGE sql BEGIN ATOMIC WITH {w} AS (SELECT n FROM u) SELECT n FROM {w} ORDER BY n DESC; END => ok
SELECT fa() => rows 3
CREATE FUNCTION fp() RETURNS int LANGUAGE sql BEGIN ATOMIC WITH {w} AS (SELECT n FROM u) SELECT n FROM public.{b}; END => 0A000
-- data modifying statements over a table of the same name
CREATE TABLE {w} (n int PRIMARY KEY, {w} int) => ok
INSERT INTO {w} VALUES (1, 10), (2, 20), (4, 40) => ok
CREATE TABLE u (n int PRIMARY KEY, k int) => ok
INSERT INTO u VALUES (1, 100), (3, 300) => ok
WITH q AS (DELETE FROM {w} USING u WHERE u.n = {b}.n RETURNING u.k) SELECT k FROM q => 0A000
DELETE FROM {w} USING u WHERE u.n = {b}.n => ok
SELECT n, {w} FROM {w} ORDER BY n => rows 2,20 | 4,40
INSERT INTO {w} VALUES (3, 30) => ok
UPDATE u SET k = 5 FROM {w} x WHERE u.n = x.n => ok
SELECT n, k FROM u ORDER BY n => rows 1,100 | 3,5
DELETE FROM {w} WHERE n = 3 => ok
MERGE INTO {w} USING u AS y ON {b}.n = y.n WHEN NOT MATCHED THEN INSERT (n, {w}) VALUES (y.n, y.k) => ok
SELECT n, {w} FROM {w} ORDER BY n => rows 1,100 | 2,20 | 3,5 | 4,40
INSERT INTO {w} (n, {w}) VALUES (4, 41) ON CONFLICT (n) DO UPDATE SET {w} = excluded.{b} => ok
SELECT {w} FROM {w} WHERE n = 4 => rows 41
-- a quoted null is not the absence of an operation id
CREATE TABLE {w} (n int PRIMARY KEY, k int) => ok
INSERT INTO {w} VALUES (1, 10) => ok
CREATE TABLE u (n int PRIMARY KEY, k int) => ok
INSERT INTO u VALUES (1, 100) => ok
INSERT INTO {w} (n) VALUES (7) USING OPERATION_ID "null" => 42601
INSERT INTO {w} (n) SELECT n + 7 FROM u USING OPERATION_ID "NULL" => 42601
INSERT INTO {w} (n) VALUES (1) ON CONFLICT (n) DO NOTHING USING OPERATION_ID "null" => 42601
UPDATE {w} SET k = 1 WHERE n = 1 USING OPERATION_ID "null" => 42601
UPDATE {w} SET k = u.k FROM u WHERE u.n = {b}.n USING OPERATION_ID "null" => 42601
DELETE FROM {w} USING OPERATION_ID "null" => 42601
DELETE FROM {w} WHERE n = 1 USING OPERATION_ID "null" => 42601
DELETE FROM {w} USING u WHERE u.n = {b}.n USING OPERATION_ID "null" => 42601
MERGE INTO {w} USING u AS y ON {b}.n = y.n WHEN MATCHED THEN DELETE USING OPERATION_ID "null" => 42601
TRUNCATE {w} USING OPERATION_ID "null" => 42601
SELECT n, k FROM {w} => rows 1,10
DELETE FROM {w} USING OPERATION_ID NULL => ok
SELECT n FROM {w} => rows
-- stored queries keep reading the same relations
CREATE TABLE {w} (n int PRIMARY KEY, {w} int CHECK ({w} > 0)) => ok
INSERT INTO {w} VALUES (1, 10), (2, 20) => ok
CREATE TABLE u (n int PRIMARY KEY, k int) => ok
INSERT INTO u VALUES (1, 100), (3, 300) => ok
CREATE VIEW v1 AS SELECT {w} FROM {w} WHERE {w} = 10 => ok
CREATE VIEW v2 AS SELECT n FROM {w} UNION ALL SELECT n FROM u => ok
CREATE VIEW v3 ({w}) AS SELECT n FROM u => ok
CREATE MATERIALIZED VIEW m AS SELECT n FROM {w} => ok
CREATE VIEW v4 AS SELECT n, CASE (n) WHEN 1 THEN 10 ELSE 20 END AS q FROM {w} => ok
CREATE VIEW v5 AS SELECT n, CASE (n) WHEN 1 THEN {w} ELSE NULL END AS q FROM {w} => ok
@reopen
SELECT {w} FROM v1 => rows 10
SELECT n FROM v2 => rows 1 | 2 | 1 | 3
SELECT {w} FROM v3 => rows 1 | 3
SELECT n, q FROM v4 => rows 1,10 | 2,20
SELECT n, q FROM v5 => rows 1,10 | 2,-
REFRESH MATERIALIZED VIEW m => ok
SELECT n FROM m => rows 1 | 2
INSERT INTO {w} VALUES (3, 0) => 23514
"#;

const JOINED: &str = r#"
-- recursive references inside joins
CREATE TABLE {w} (n int PRIMARY KEY, k int) => ok
INSERT INTO {w} VALUES (1, 10), (2, 20) => ok
CREATE TABLE u (n int PRIMARY KEY, k int) => ok
INSERT INTO u VALUES (1, 100), (3, 300) => ok
CREATE TABLE d (n int PRIMARY KEY, p int) => ok
INSERT INTO d VALUES (1, NULL), (2, 1), (3, 2) => ok
WITH RECURSIVE {w}(n) AS (SELECT x.n FROM u x JOIN {w} y ON x.n = y.n) SELECT n FROM {w} => 42P19
WITH RECURSIVE {w}(n) AS (SELECT n FROM d WHERE n = 1 UNION ALL SELECT x.n FROM d x JOIN {w} y ON x.p = y.n) SELECT n FROM {w} => rows 1 | 2 | 3
WITH RECURSIVE {w}(n) AS (SELECT n FROM d WHERE n = 1 UNION ALL SELECT x.n FROM {w} y JOIN d x ON x.p = y.n) SELECT n FROM {w} => rows 1 | 2 | 3
"#;

// tracked: #4620
#[test]
fn quoted_names_read_the_same_relation_for_every_word() {
    run_script(RELATIONS, WORDS);
    let joinable: Vec<&str> = WORDS
        .iter()
        .copied()
        .filter(|w| !["only", "lateral"].contains(w))
        .collect();
    run_script(JOINED, &joinable);
}
