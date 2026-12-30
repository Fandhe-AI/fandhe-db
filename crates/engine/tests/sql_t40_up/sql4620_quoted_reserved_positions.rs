//! 文法が予約語を待つ位置に引用付きの同じ綴りを書いた文が、普通の名前 `zz` を書いた文と同じ結果になることの
//! 確認（SQL-25・Issue #4620）。
//!
//! 引用付きの語は名前なので、`DEFAULT`・`NULL`・`TRUE` などの予約語としては読まない。拒否した文は行・定義・
//! ロールを何も変えない。台本の書式は `sql4620_quoted_keyword_names` と同じ。

use crate::sql4620_quoted_keyword_names::run_script;

/// 引用の印を持ちうる語のすべて。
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
];

/// `INSERT` の表名の直後。別名は `AS` が要るので、引用付きの語は別名にも `DEFAULT VALUES` にもならない。
const INSERTS: &str = r#"
-- insert
CREATE TABLE t (id int DEFAULT 1 PRIMARY KEY, n int) => ok
INSERT INTO t {w} VALUES => 42601
INSERT INTO t {w} VALUES; => 42601
INSERT INTO public.t {w} VALUES => 42601
INSERT INTO t {w} VALUES RETURNING id => 42601
INSERT INTO t {w} VALUES USING OPERATION_ID 'op1' => 42601
INSERT INTO t {w} VALUES ON CONFLICT DO NOTHING => 42601
INSERT INTO t {w} VALUES (2, 3) => 42601
INSERT INTO t AS {w} {w} VALUES => 42601
EXPLAIN INSERT INTO t {w} VALUES => 42601
WITH c AS (INSERT INTO t {w} VALUES RETURNING id) SELECT id FROM c => 42601
WITH c AS (SELECT 1 AS a) INSERT INTO t {w} VALUES => 42601
PREPARE p AS INSERT INTO t {w} VALUES => 42601
DO $$ BEGIN INSERT INTO t {w} VALUES; END $$ => 42601
DO $$ BEGIN EXECUTE 'INSERT INTO t {w} VALUES'; END $$ => 42601
CREATE FUNCTION f() RETURNS SETOF int LANGUAGE sql AS $$ INSERT INTO t {w} VALUES RETURNING id $$ => 42601
CREATE FUNCTION g() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO t {w} VALUES; RETURN NEW; END $$ => 42601
SELECT id FROM t => rows
INSERT INTO t DEFAULT VALUES USING OPERATION_ID 'op1' => ok
SELECT id, n FROM t => rows 1,-
"#;

/// `IS [NOT] NULL` と `CASE` の式。
const TESTS: &str = r#"
-- null tests
CREATE TABLE t (n int PRIMARY KEY, b boolean) => ok
INSERT INTO t VALUES (1, true), (2, NULL) => ok
DELETE FROM t WHERE n IS NOT {w} => 42601
DELETE FROM t WHERE b IS {w} => 42601
DELETE FROM t WHERE b IS {w} RETURNING n => 42601
UPDATE t SET b = false WHERE b IS {w} => 42601
UPDATE t SET b = false WHERE b IS NOT {w} USING OPERATION_ID 'u1' => 42601
MERGE INTO t USING (SELECT 1 AS k) s ON s.k = t.n WHEN MATCHED AND t.b IS NOT {w} THEN DELETE => 42601
MERGE INTO t USING (SELECT n, {w} n WHEN 1 THEN 1 END AS z FROM t) s ON s.z = t.n WHEN MATCHED THEN DELETE => 42601
CREATE TABLE copied AS SELECT {w} n WHEN 1 THEN 1 END AS z FROM t => 42601
INSERT INTO t (n) SELECT {w} n WHEN 1 THEN 9 END FROM t => 42601
SELECT n FROM t WHERE n IN (SELECT {w} n WHEN 1 THEN 1 END FROM t) => 42601
SELECT {w} WHEN true THEN 1 END FROM t => 42601
WITH c AS (DELETE FROM t WHERE b IS {w} RETURNING n) SELECT n FROM c => 42601
DO $$ BEGIN DELETE FROM t WHERE b IS {w}; END $$ => 42601
CREATE FUNCTION f() RETURNS SETOF int LANGUAGE sql AS $$ DELETE FROM t WHERE b IS {w} RETURNING n $$ => 42601
CREATE POLICY p ON t USING (b IS NOT {w}) => 42601
CREATE POLICY p ON t WITH CHECK (n IS NOT {w}) => 42601
CREATE TABLE c (n int, CHECK (n IS NOT {w})) => 42601
CREATE INDEX i ON t (n) WHERE b IS NOT {w} => 42601
SELECT n FROM t WHERE b IS {w} => 42601
SELECT count(*) FILTER (WHERE b IS {w}) FROM t => 42601
DELETE FROM t WHERE {w} n WHEN 1 THEN 1 END = 1 => 42601
DELETE FROM t WHERE {w} WHEN n = 1 THEN true END => 42601
UPDATE t SET b = {w} WHEN n = 1 THEN false END => 42601
UPDATE t SET b = {w} n WHEN 1 THEN false END => 42601
WITH RECURSIVE r (a) AS (SELECT 1 UNION ALL SELECT a + 1 FROM r WHERE a < 3) CYCLE a SET cy TO true {w} false USING pa SELECT a FROM r => 42601
SELECT n, b FROM t ORDER BY n => rows 1,true | 2,-
-- assignments after case
CREATE TABLE t (n int PRIMARY KEY, {w} int) => ok
INSERT INTO t VALUES (1, 1) => ok
UPDATE t SET n = CASE WHEN n = 1 THEN 2 END, {w} = CASE n WHEN 1 THEN 4 END => ok
SELECT n, {w} FROM t => rows 2,4
INSERT INTO t VALUES (2, 1) ON CONFLICT (n) DO UPDATE SET n = CASE WHEN t.n = 2 THEN 3 END, {w} = 5 => ok
MERGE INTO t USING (SELECT 3 AS k) s ON s.k = t.n WHEN MATCHED THEN UPDATE SET n = CASE WHEN n = 3 THEN 6 END, {w} = 7 WHEN NOT MATCHED THEN INSERT (n, {w}) VALUES (9, 9) => ok
SELECT n, {w} FROM t => rows 6,7
"#;

/// `EXPLAIN` の対象の `DELETE`。`EXPLAIN` なしの同じ文と同じ拒否になり、`ANALYZE` でも行を消さない。
const EXPLAINED_DELETES: &str = r#"
-- explained deletes
CREATE TABLE t (n int PRIMARY KEY, b boolean) => ok
INSERT INTO t VALUES (1, true), (2, NULL), (3, false) => ok
CREATE VIEW v AS SELECT n, b FROM t => ok
CREATE TEMP TABLE m (n int PRIMARY KEY, b boolean) => ok
INSERT INTO m VALUES (1, true), (3, false) => ok
DELETE FROM t WHERE ({w} n WHEN 3 THEN 1 END) = 1 => 42601
EXPLAIN DELETE FROM t WHERE ({w} n WHEN 3 THEN 1 END) = 1 => 42601
EXPLAIN DELETE FROM t WHERE ({w} n WHEN 3 THEN 1 END) = 1 PARTITIONED => 42601
EXPLAIN ANALYZE DELETE FROM t WHERE ({w} n WHEN 3 THEN 1 END) = 1 => 42601
EXPLAIN ANALYZE DELETE FROM t WHERE {w} n WHEN 3 THEN 1 END = 1 => 42601
EXPLAIN ANALYZE DELETE FROM t WHERE {w} WHEN n = 1 THEN 1 END = 1 => 42601
EXPLAIN ANALYZE DELETE FROM t WHERE n = ({w} n WHEN 1 THEN 1 END) => 42601
EXPLAIN ANALYZE DELETE FROM t WHERE n = 1 AND {w} WHEN n = 1 THEN true END => 42601
EXPLAIN ANALYZE DELETE FROM t WHERE b IS {w} => 42601
EXPLAIN ANALYZE DELETE FROM t WHERE b IS NOT {w} => 42601
EXPLAIN ANALYZE DELETE FROM t WHERE n = 1 RETURNING {w} n WHEN 1 THEN 1 END => 42601
EXPLAIN ANALYZE DELETE FROM t WHERE n = 1 RETURNING ({w} WHEN n = 1 THEN 1 END) AS a => 42601
EXPLAIN ANALYZE DELETE FROM t USING m WHERE t.n = m.n AND ({w} m.n WHEN 1 THEN 1 END) = 1 => 42601
EXPLAIN ANALYZE DELETE FROM v WHERE ({w} n WHEN 3 THEN 1 END) = 1 => 42601
EXPLAIN ANALYZE DELETE FROM m WHERE ({w} n WHEN 3 THEN 1 END) = 1 => 42601
EXPLAIN DELETE FROM v WHERE ({w} n WHEN 3 THEN 1 END) = 1 => 42601
EXPLAIN DELETE FROM m WHERE ({w} n WHEN 3 THEN 1 END) = 1 => 42601
EXPLAIN VERBOSE DELETE FROM t WHERE ({w} n WHEN 3 THEN 1 END) = 1 => 42601
EXPLAIN ANALYSE DELETE FROM t WHERE ({w} n WHEN 3 THEN 1 END) = 1 => 42601
EXPLAIN (ANALYZE) DELETE FROM t WHERE ({w} n WHEN 3 THEN 1 END) = 1 => 42601
EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) DELETE FROM t WHERE ({w} n WHEN 3 THEN 1 END) = 1 => 42601
EXPLAIN (ANALYZE true, COSTS false) DELETE FROM t WHERE ({w} n WHEN 3 THEN 1 END) = 1; => 42601
EXPLAIN (FORMAT JSON) DELETE FROM t WHERE ({w} n WHEN 3 THEN 1 END) = 1 => 42601
EXPLAIN ANALYZE UPDATE t SET b = true WHERE ({w} n WHEN 3 THEN 1 END) = 1 => 42601
EXPLAIN ANALYZE MERGE INTO t USING (SELECT 3 AS k) s ON s.k = t.n WHEN MATCHED AND ({w} t.n WHEN 3 THEN 1 END) = 1 THEN DELETE => 42601
EXPLAIN ANALYZE WITH c AS (DELETE FROM t WHERE ({w} n WHEN 3 THEN 1 END) = 1 RETURNING n) SELECT n FROM c => 42601
SELECT n, b FROM t ORDER BY n => rows 1,true | 2,- | 3,false
SELECT n FROM m ORDER BY n => rows 1 | 3
-- explained deletes by a column
CREATE TABLE t (n int PRIMARY KEY, {w} int) => ok
INSERT INTO t VALUES (1, 1), (2, 2), (3, 3), (4, 4) => ok
EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) DELETE FROM t WHERE {w} = 1 => ok
EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) DELETE FROM t WHERE ({w}) = 2 RETURNING {w} => ok
EXPLAIN DELETE FROM t WHERE {w} = 4 => ok
EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) DELETE FROM t WHERE (CASE WHEN {w} = 3 THEN 1 END) = 1 => ok
SELECT n, {w} FROM t => rows 4,4
-- explained queries
CREATE TABLE t (n int PRIMARY KEY, {w} int) => ok
INSERT INTO t VALUES (1, 1), (2, 2) => ok
EXPLAIN SELECT {w} FROM t WHERE {w} = 1 ORDER BY {w} LIMIT 5 => ok
EXPLAIN ANALYZE SELECT {w} FROM t => ok
EXPLAIN WITH c AS (SELECT {w} FROM t) SELECT {w} FROM c => ok
EXPLAIN WITH {w} AS (SELECT n FROM t) SELECT n FROM {w} => ok
EXPLAIN SELECT {w} FROM t UNION ALL SELECT {w} FROM t => ok
EXPLAIN INSERT INTO t (n) SELECT {w} FROM t => ok
EXPLAIN UPDATE t SET {w} = 3 WHERE {w} = 1 => ok
SELECT n, {w} FROM t ORDER BY n => rows 1,1 | 2,2
"#;

/// トリガーの `WHEN`。引用付きの語は、裸の `NULL`・`TRUE` として保存せずに拒否する。
const TRIGGER_CONDITIONS: &str = r#"
-- trigger conditions
CREATE SCHEMA s => ok
CREATE TABLE s.t (n int PRIMARY KEY, b boolean, {w} int) => ok
CREATE TABLE lg (n int) => ok
CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO lg (n) VALUES (NEW.n); RETURN NEW; END $$ => ok
CREATE TRIGGER g AFTER INSERT ON s.t FOR EACH ROW WHEN ({w}) EXECUTE FUNCTION f() => 0A000
CREATE TRIGGER g AFTER INSERT ON s.t FOR EACH ROW WHEN (NEW.b IS {w}) EXECUTE FUNCTION f() => 0A000
CREATE TRIGGER g AFTER INSERT ON s.t FOR EACH ROW WHEN (NEW.b IS NOT {w}) EXECUTE FUNCTION f() => 0A000
CREATE TRIGGER g AFTER INSERT ON s.t FOR EACH ROW WHEN (NEW.b OR {w}) EXECUTE FUNCTION f() => 0A000
CREATE TRIGGER g AFTER INSERT ON s.t FOR EACH ROW WHEN ({w} NEW.n WHEN 1 THEN true END) EXECUTE FUNCTION f() => 0A000
INSERT INTO s.t (n, {w}) VALUES (1, 1) => ok
SELECT n FROM lg => rows
CREATE TRIGGER g AFTER INSERT ON s.t FOR EACH ROW WHEN (NEW.n = 3 AND NEW.b IS NULL) EXECUTE FUNCTION f() => ok
INSERT INTO s.t (n, {w}) VALUES (2, 1), (3, 2) => ok
SELECT n FROM lg => rows 3
"#;

/// 定義文の列制約・参照動作・既定値と、ロール・権限・設定。
const DEFINITIONS: &str = r#"
-- constraints
CREATE TABLE t (n int PRIMARY KEY, b int) => ok
CREATE TABLE c (n int NOT {w}) => 42601
CREATE TABLE c (n int DEFAULT 1 NOT {w}, m int) => 42601
CREATE TABLE c (n int GENERATED BY {w} AS IDENTITY) => 42601
CREATE TABLE c (n int REFERENCES t ON DELETE SET {w}) => 42601
CREATE TABLE c (n int DEFAULT 5 REFERENCES t ON UPDATE SET {w}) => 42601
CREATE TABLE c (n int, FOREIGN KEY (n) REFERENCES t (n) ON DELETE SET {w}) => 42601
CREATE SCHEMA s CREATE TABLE c (n int NOT {w}) => 42601
ALTER TABLE t ADD COLUMN c int DEFAULT 1 NOT {w} => 42601
ALTER TABLE t ADD FOREIGN KEY (b) REFERENCES t ON DELETE SET {w} => 42601
ALTER TABLE t ALTER COLUMN b SET {w} 9 => 42601
ALTER TABLE t ALTER COLUMN b SET NOT {w} => 42601
ALTER TABLE t ALTER COLUMN b SET DEFAULT 3 => ok
ALTER TABLE t ALTER COLUMN b DROP {w} => 42601
ALTER TABLE t ALTER COLUMN b DROP NOT {w} => 42601
INSERT INTO t (n) VALUES (1) => ok
SELECT n, b FROM t => rows 1,3
ALTER TABLE t ADD COLUMN {w} int => ok
ALTER TABLE t ALTER COLUMN {w} SET DEFAULT 1 => ok
ALTER TABLE t ALTER COLUMN {w} DROP DEFAULT => ok
ALTER TABLE t DROP COLUMN {w} => ok
SELECT n FROM c => 42P01
-- roles
CREATE ROLE r1 => ok
CREATE ROLE r2 PASSWORD {w} => 42601
CREATE ROLE r2 LOGIN PASSWORD {w} => 42601
CREATE ROLE r2 => ok
ALTER ROLE r1 PASSWORD {w} => 42601
SET role TO {w} => 42501
SET SESSION role = {w} => 42501
GRANT r1 TO r2 WITH ADMIN {w} => 42601
GRANT r1 TO r2 WITH INHERIT {w} => 42601
GRANT r1 TO r2 WITH ADMIN OPTION, SET {w} => 42601
ALTER {w} PRIVILEGES GRANT SELECT ON TABLES TO r1 => 42601
-- role names
CREATE ROLE {w} => ok
ALTER ROLE {w} LOGIN => ok
CREATE ROLE r4 ADMIN {w} => 42501
GRANT {w} TO {w} => 42501
DROP ROLE {w} => ok
-- settings
SET statement_timeout TO {w} => 22023
SET hnsw.ef_search = {w} => 22023
SET timezone TO {w} => 22023
SET TIME ZONE {w} => 22023
SET search_path TO {w}, public => ok
SET search_path TO {w} => ok
CREATE TABLE t (n int) => 3F000
"#;

/// PostgreSQL 17 と同じ拒否。`INSERT` の別名は `AS` を省けない。
// intentional: docs/design/case-coalesce-nullif.md
#[test]
fn quoted_words_after_the_insert_target_are_not_default_values() {
    run_script(INSERTS, WORDS);
}

/// PostgreSQL 17 と同じ拒否。引用付きの語は予約語にならない。
// intentional: docs/design/case-coalesce-nullif.md
#[test]
fn quoted_words_are_not_read_as_null_or_case() {
    run_script(TESTS, WORDS);
}

/// PostgreSQL 17 と同じ拒否。`EXPLAIN` の対象でも、引用付きの `"case"` を `CASE` 式と読んで行を消さない。
// intentional: docs/design/case-coalesce-nullif.md
#[test]
fn quoted_words_are_not_read_as_case_in_explained_deletes() {
    run_script(EXPLAINED_DELETES, WORDS);
}

/// PostgreSQL 17 と同じ拒否。引用付きの語は予約語にならない。
// intentional: docs/design/case-coalesce-nullif.md
#[test]
fn quoted_words_are_not_read_as_keywords_in_definitions() {
    run_script(DEFINITIONS, WORDS);
}

/// PostgreSQL 17 と同じ拒否（コードは普通の名前と同じ `0A000`）。引用付きの語は予約語にならない。
// intentional: docs/design/case-coalesce-nullif.md
#[test]
fn quoted_words_are_not_read_as_constants_in_trigger_conditions() {
    run_script(TRIGGER_CONDITIONS, WORDS);
}

/// 相関の `ARRAY(SELECT ...)`（`sql::allowlist::array_subquery`）の中の引用付きの列。`{b}` は同じ語の裸の形で、
/// 同名の列があっても列の値を返さない（PostgreSQL 17 は定数を返す。本 DB は受けない形なので `0A000`）。
/// 内側の表に無い列は、外側に同名の列があってもリテラルと読まず `42703`。
const ARRAY_SUBQUERIES: &str = r#"
-- array subqueries
CREATE TABLE c (id int PRIMARY KEY, rel int, keys smallint[], {w} int) => ok
INSERT INTO c VALUES (1, 1, '{2,1}', 7) => ok
CREATE TABLE d (aid int PRIMARY KEY, rel int, num smallint, {w} int) => ok
INSERT INTO d VALUES (1, 1, 1, 81), (2, 1, 2, 82) => ok
CREATE TABLE e (aid int PRIMARY KEY, rel int, num smallint) => ok
INSERT INTO e VALUES (1, 1, 1), (2, 1, 2) => ok
SELECT array(SELECT {w} FROM unnest(c.keys) WITH ORDINALITY k(a, b) JOIN d AS i ON k.a = i.num WHERE i.rel = c.rel ORDER BY k.b) FROM c => rows Array(Integer([Some(82), Some(81)]))
SELECT array(SELECT {b} FROM unnest(c.keys) WITH ORDINALITY k(a, b) JOIN d AS i ON k.a = i.num WHERE i.rel = c.rel ORDER BY k.b) FROM c => 0A000
SELECT array(SELECT {w} FROM unnest(c.keys) WITH ORDINALITY k(a, b) JOIN e AS i ON k.a = i.num WHERE i.rel = c.rel ORDER BY k.b) FROM c => 42703
SELECT array(SELECT {b} FROM unnest(c.keys) WITH ORDINALITY k(a, b) JOIN e AS i ON k.a = i.num WHERE i.rel = c.rel ORDER BY k.b) FROM c => 0A000
SELECT array(SELECT {b} FROM unnest(c.keys) WITH ORDINALITY k({w}, b) ORDER BY k.b) FROM c => 0A000
SELECT array(SELECT a FROM unnest(c.keys) WITH ORDINALITY k(a, {w}) ORDER BY {b}) FROM c => 0A000
SELECT array(SELECT a FROM unnest(c.keys) WITH ORDINALITY {w}(a, b) ORDER BY b) FROM c => rows Array(SmallInt([Some(2), Some(1)]))
SELECT array(SELECT a FROM unnest(c.keys) WITH ORDINALITY k(a, b) ORDER BY k.b) FROM c WHERE {w} = 7 => rows Array(SmallInt([Some(2), Some(1)]))
SELECT "array"(SELECT a FROM unnest(c.keys) WITH ORDINALITY k(a, b) ORDER BY k.b) FROM c => 42601
SELECT array(SELECT "array"(a) FROM unnest(c.keys) WITH ORDINALITY k(a, b) ORDER BY k.b) FROM c => 0A000
SELECT "array"(1) FROM c => 42883
"#;

/// 引用付きの語は列、裸の語は列ではない。`"array"(...)` は配列の構文と読まない。
// intentional: docs/design/case-coalesce-nullif.md
#[test]
fn quoted_and_bare_words_are_told_apart_in_array_subqueries() {
    for word in ["null", "true", "false"] {
        run_script(&ARRAY_SUBQUERIES.replace("{b}", word), &[word]);
    }
}

/// 行値の比較の裸の `true`・`false`（`{b}`）は、同名の列 `{w}` があっても真偽値。両辺ともリテラルの組、保存した
/// `CHECK`・索引・ビュー・関数の本体、再送も同じ。`c` の 3 行目と `k` の `{w}` は NULL なので、列と読むと結果が変わる。
const ROW_LITERALS: &str = r#"
-- row literals
CREATE TABLE c (id bigint PRIMARY KEY, a int, b boolean, {w} int) => ok
INSERT INTO c VALUES (1, 1, false, 2), (2, 2, true, 1), (3, 1, NULL, NULL) => ok
SELECT id FROM c WHERE ({b}, a) = ({b}, 1) ORDER BY id => rows 1 | 3
SELECT id FROM c WHERE (a, {b}) = (1, ({b})) ORDER BY id => rows 1 | 3
SELECT id FROM c WHERE ({b}, a) <> ({b}, 1) ORDER BY id => rows 2
SELECT id FROM c WHERE NOT (({b}, a) = ({b}, 1)) ORDER BY id => rows 2
SELECT id FROM c WHERE ({b}, a) IN (({b}, 1), ({b}, 9)) ORDER BY id => rows 1 | 3
SELECT id FROM c WHERE ({b}, a) NOT IN (({b}, 1), ({b}, 9)) ORDER BY id => rows 2
SELECT id FROM c WHERE (a, {b}) < (2, {b}) ORDER BY id => rows 1 | 3
SELECT id FROM c WHERE (a, {b}) <= (1, {b}) ORDER BY id => rows 1 | 3
SELECT id FROM c WHERE (a, {b}) > (1, {b}) ORDER BY id => rows 2
SELECT id FROM c WHERE (a, {b}) < (1, {b}) => rows
SELECT id FROM c WHERE (true, a) = (false, 1) => rows
SELECT id FROM c WHERE (true, a) <> (false, 1) ORDER BY id => rows 1 | 2 | 3
SELECT id FROM c WHERE (false, a) < (true, 1) ORDER BY id => rows 1 | 2 | 3
SELECT id FROM c WHERE (true, a) <= (false, 9) => rows
SELECT id FROM c WHERE ({b}, {b}) = ({b}, {b}) ORDER BY id => rows 1 | 2 | 3
SELECT id FROM c WHERE ({b}, a) = ({b}, 1) OR a = 2 ORDER BY id => rows 1 | 2 | 3
SELECT id FROM c WHERE ({b}, a) = (1, 1) => 42883
SELECT id FROM c WHERE (a, {b}) = (1, 2) => 42883
CREATE VIEW v AS SELECT id FROM c WHERE ({b}, a) = ({b}, 1) => ok
CREATE FUNCTION f1() RETURNS bigint LANGUAGE sql BEGIN ATOMIC SELECT count(*) FROM c WHERE ({b}, a) = ({b}, 1); END => ok
CREATE FUNCTION f2() RETURNS bigint LANGUAGE sql AS 'SELECT count(*) FROM c WHERE ({b}, a) = ({b}, 1)' => ok
SELECT f1() => rows 2
SELECT f2() => rows 2
CREATE TABLE k (id bigint PRIMARY KEY, a int, {w} int, CONSTRAINT ck CHECK (({b}, a) <> ({b}, 1))) => ok
CREATE UNIQUE INDEX ki ON k (a) WHERE (a, {b}) = (2, {b}) => ok
INSERT INTO k VALUES (1, 1, NULL) => 23514
INSERT INTO k VALUES (2, 2, NULL) => ok
INSERT INTO k VALUES (3, 2, NULL) => 23505
CREATE TABLE k3 (id bigint PRIMARY KEY, a int, {w} int, CHECK (({b}, a) NOT IN (({b}, 1), ({b}, 5)))) => ok
CREATE UNIQUE INDEX k3i ON k3 (a) WHERE (a, {b}) IN ((2, {b}), (3, {b})) => ok
ALTER TABLE k RENAME COLUMN a TO a2 => ok
ALTER TABLE k RENAME COLUMN {w} TO w2 => ok
UPDATE c SET b = true WHERE ({b}, a) = ({b}, 1) USING OPERATION_ID 'r1' => ok
@reopen
UPDATE c SET b = true WHERE ({b}, a) = ({b}, 1) USING OPERATION_ID 'r1' => 23505
SELECT id FROM v ORDER BY id => rows 1 | 3
INSERT INTO k3 VALUES (1, 5, NULL) => 23514
INSERT INTO k3 VALUES (2, 2, NULL) => ok
INSERT INTO k3 VALUES (3, 2, NULL) => 23505
INSERT INTO k VALUES (4, 1, NULL) => 23514
INSERT INTO k VALUES (5, 2, NULL) => 23505
DELETE FROM c WHERE ({b}, a) = ({b}, 1) => ok
SELECT id FROM c => rows 2
"#;

#[test]
fn bare_boolean_words_in_row_comparisons_are_literals_beside_a_column() {
    for word in ["true", "false"] {
        run_script(&ROW_LITERALS.replace("{b}", word), &[word]);
    }
}

/// 裸の `CASE` の内側に書いた引用付きの `"case"`。PostgreSQL 17 は `42601` で、内側も `CASE` 式と読むと行を書いたり
/// 消したりする。文ごとに、拒否の後に行が残ることも見る。
const NESTED_CASE_HEADS: &str = r#"
-- nested heads
CREATE TABLE g (id bigint PRIMARY KEY, n int, {w} int) => ok
INSERT INTO g VALUES (1, 3, 1), (2, 4, 2) => ok
SELECT CASE n WHEN 3 THEN 1 ELSE {w} n WHEN 4 THEN 2 END END FROM g => 42601
SELECT CASE WHEN n = 3 THEN 1 ELSE {w} n WHEN 4 THEN 2 END END FROM g => 42601
SELECT CASE WHEN n = 3 THEN 1 ELSE {w} WHEN n = 4 THEN 2 END END FROM g => 42601
SELECT CASE {w} n WHEN 3 THEN 1 END WHEN 1 THEN 9 END FROM g => 42601
SELECT CASE {w} WHEN n = 3 THEN 1 END WHEN 1 THEN 9 END FROM g => 42601
SELECT CASE WHEN n = 3 THEN {w} n WHEN 3 THEN 8 END END FROM g => 42601
SELECT CASE WHEN n = 3 THEN {w} n WHEN 3 THEN 8 END ELSE 0 END FROM g => 42601
SELECT CASE WHEN n = 3 THEN {w} WHEN n = 4 THEN 7 END END FROM g => 42601
SELECT CASE WHEN {w} n WHEN 3 THEN 1 END = 1 THEN 8 END FROM g => 42601
SELECT CASE n WHEN {w} n WHEN 3 THEN 3 END THEN 8 END FROM g => 42601
SELECT CASE WHEN n = 3 THEN coalesce({w} n WHEN 3 THEN 8 END, 1) END FROM g => 42601
SELECT {w} n = 3 AND id = 1 WHEN true THEN 1 END FROM g => 42601
EXPLAIN SELECT BAD FROM g => 42601
CREATE TABLE g2 AS SELECT id, BAD AS q FROM g => 42601
CREATE VIEW gv AS SELECT id, BAD AS q FROM g => 42601
INSERT INTO g (id, n) SELECT id + 10, BAD FROM g => 42601
EXPLAIN ANALYZE INSERT INTO g (id, n) SELECT id + 10, BAD FROM g => 42601
SELECT id, n FROM g ORDER BY id => rows 1,3 | 2,4
MERGE INTO g USING (SELECT BAD AS z FROM g WHERE id = 2) s ON s.z = g.id WHEN MATCHED THEN DELETE => 42601
SELECT id FROM g ORDER BY id => rows 1 | 2
EXPLAIN ANALYZE MERGE INTO g USING (SELECT BAD AS z FROM g WHERE id = 2) s ON s.z = g.id WHEN MATCHED THEN DELETE => 42601
EXPLAIN (ANALYZE) MERGE INTO g USING (SELECT BAD AS z FROM g WHERE id = 2) s ON s.z = g.id WHEN MATCHED THEN DELETE => 42601
SELECT id FROM g ORDER BY id => rows 1 | 2
MERGE INTO g USING (SELECT id AS z FROM g WHERE id = BAD) s ON s.z = g.id WHEN MATCHED THEN DELETE => 42601
DELETE FROM g WHERE id IN (SELECT BAD FROM g) => 42601
DELETE FROM g WHERE id = BAD => 42601
UPDATE g SET n = 50 WHERE id IN (SELECT BAD FROM g) => 42601
UPDATE g SET n = BAD => 42601
WITH c AS (SELECT BAD AS z FROM g) DELETE FROM g USING c WHERE c.z = g.id => 42601
SELECT id, n FROM g ORDER BY id => rows 1,3 | 2,4
CREATE TABLE p (id bigint PRIMARY KEY, n int, {w} int, "not" int, "all" int, "distinct" int, "then" int, "or" int) => ok
INSERT INTO p VALUES (1, 3, 1, 1, 1, 1, 1, 1) => ok
SELECT {w} n WHEN 3 THEN "not" END FROM p => 42601
SELECT {w} n WHEN 3 THEN "all" END FROM p => 42601
SELECT {w} n WHEN "distinct" THEN 1 END FROM p => 42601
SELECT {w} "not" WHEN 1 THEN "then" END FROM p => 42601
SELECT CASE n WHEN 9 THEN 1 ELSE {w} n WHEN 3 THEN NOT "or" END END FROM p => 42601
SELECT {w} n WHEN 3 THEN 1 END case FROM p => 42601
SELECT id FROM p WHERE id = {w} n WHEN 3 THEN 1 END OR case = 1 => 42601
INSERT INTO p (id, n) SELECT id + 10, {w} n WHEN 3 THEN "all" END FROM p => 42601
MERGE INTO p USING (SELECT {w} n WHEN 3 THEN "all" ELSE "not" END AS z FROM p) s ON s.z = p.id WHEN MATCHED THEN DELETE => 42601
SELECT id FROM p => rows 1
"#;

#[test]
fn quoted_case_inside_a_bare_case_is_not_a_case_expression() {
    run_script(
        &NESTED_CASE_HEADS.replace(
            "BAD",
            "CASE n WHEN 99 THEN 1 ELSE {w} n WHEN 4 THEN 2 END END",
        ),
        &["case"],
    );
}

/// 列 `"case"` を `CASE` 式の中や隣で使う正しい文は、普通の名前の列と同じ結果になる。
const CASE_COLUMNS: &str = r#"
-- columns beside case expressions
CREATE TABLE g (id bigint PRIMARY KEY, n int, {w} int, "end" int, "then" int, "when" int) => ok
INSERT INTO g VALUES (1, 3, 1, 10, 30, 20), (2, 4, 2, 11, 31, 21) => ok
SELECT CASE WHEN n = 3 THEN {w} WHEN n = 4 THEN 7 END FROM g ORDER BY id => rows 1 | 7
SELECT CASE n WHEN 3 THEN {w} WHEN 4 THEN 7 END FROM g ORDER BY id => rows 1 | 7
SELECT CASE {w} WHEN 1 THEN 10 WHEN 2 THEN {w} + 1 END FROM g ORDER BY id => rows 10 | 3
SELECT CASE n WHEN 3 THEN {w} - 1 WHEN 4 THEN {w} * 2 END FROM g ORDER BY id => rows 0 | 4
SELECT CASE n WHEN 3 THEN CASE id WHEN 1 THEN {w} END END FROM g ORDER BY id => rows 1 | -
SELECT CASE n WHEN 3 THEN "end" ELSE {w} END FROM g ORDER BY id => rows 10 | 2
SELECT CASE n WHEN 3 THEN {w} ELSE "end" END FROM g ORDER BY id => rows 1 | 11
SELECT CASE n WHEN 3 THEN "then" ELSE {w} END FROM g ORDER BY id => rows 30 | 2
SELECT CASE n WHEN 3 THEN "when" ELSE {w} END FROM g ORDER BY id => rows 20 | 2
SELECT CASE WHEN {w} = "end" THEN 1 ELSE "end" END FROM g ORDER BY id => rows 10 | 11
SELECT CASE n WHEN 3 THEN {w} END AS end FROM g ORDER BY id => rows 1 | -
SELECT n AS case, {w} FROM g ORDER BY id => rows 3,1 | 4,2
SELECT {w} FROM g "end" ORDER BY id => rows 1 | 2
SELECT id FROM g WHERE {w} = 1 AND "end" = 10 => rows 1
SELECT id FROM g WHERE CASE WHEN n = 3 THEN {w} ELSE 0 END = 1 ORDER BY {w} => rows 1
CREATE VIEW v AS SELECT id, CASE {w} WHEN 1 THEN 10 ELSE 0 END AS p, CASE WHEN n = 3 THEN {w} WHEN n = 4 THEN 7 END AS q FROM g => ok
CREATE FUNCTION f1() RETURNS bigint LANGUAGE sql AS 'SELECT count(*) FROM g WHERE CASE {w} WHEN 1 THEN 10 END = 10' => ok
CREATE FUNCTION f2() RETURNS bigint LANGUAGE sql BEGIN ATOMIC SELECT count(*) FROM g WHERE CASE {w} WHEN 1 THEN 10 END = 10; END => ok
SELECT f1() => rows 1
SELECT f2() => rows 1
CREATE TABLE c (id bigint PRIMARY KEY, {w} int, z int GENERATED ALWAYS AS (CASE {w} WHEN 1 THEN 10 ELSE 0 END) STORED, CHECK (CASE {w} WHEN 3 THEN 1 ELSE 0 END = 0)) => ok
@reopen
SELECT id, p, q FROM v ORDER BY id => rows 1,10,1 | 2,0,7
INSERT INTO c (id, {w}) VALUES (1, 1), (2, 2) => ok
INSERT INTO c (id, {w}) VALUES (3, 3) => 23514
SELECT id, z FROM c ORDER BY id => rows 1,10 | 2,0
UPDATE g SET n = CASE {w} WHEN 1 THEN 33 ELSE n END => ok
MERGE INTO g USING (SELECT CASE {w} WHEN 2 THEN 2 END AS z FROM g) s ON s.z = g.id WHEN MATCHED THEN DELETE => ok
SELECT id, n FROM g => rows 1,33
"#;

#[test]
fn quoted_case_columns_work_beside_case_expressions() {
    run_script(CASE_COLUMNS, &["case"]);
}
