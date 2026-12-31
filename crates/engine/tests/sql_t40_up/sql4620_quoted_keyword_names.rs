//! 引用付きの `"true"`・`"false"`・`"null"` を含む文が、他の名前と同じ結果になることの確認（SQL-25・Issue #4620）。
//!
//! 台本の `{w}` を引用付きの語、`{b}` を裸の語へ置き換えて、簡易・拡張クエリの両方で流す。どの語でも期待値は
//! 1 つで、対照の普通の名前 `zz` も同じ期待値になる。

use engine::core::{CopyPlan, EngineCore};
use engine::kernel::CpuScalarProvider;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::{Cell, QueryResult};
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::Storage;

use crate::sql3746_common::{ctx, ext, ext_parse};
use crate::temp_db::{unique_db_path, CleanupGuard};

/// 名前の位置（表・列・制約・SCHEMA の要素・別名・カーソルなど）。作成先と権限の検査も含む。
const NAMES: &str = r#"
-- column names
CREATE TABLE t (id int PRIMARY KEY, {w} int NOT NULL DEFAULT 4 CHECK ({w} > 0), UNIQUE ({w})) => ok
INSERT INTO t (id, {w}) VALUES (1, 5) => ok
INSERT INTO t (id) VALUES (2) => ok
INSERT INTO t (id, {w}) VALUES (3, -5) => 23514
SELECT id, {w} FROM t ORDER BY id => rows 1,5 | 2,4
CREATE INDEX i ON t ({w}) => ok
DROP INDEX i => ok
ALTER TABLE t RENAME COLUMN {w} TO zz9 => ok
ALTER TABLE t RENAME COLUMN zz9 TO {w} => ok
SELECT {w} FROM t ORDER BY 1 => rows 4 | 5
ALTER TABLE t DROP COLUMN {w} => 2BP01
-- key columns
CREATE TABLE p ({w} int PRIMARY KEY, v int) => ok
CREATE TABLE q ({w} int, b int, PRIMARY KEY ({w}, b), FOREIGN KEY ({w}) REFERENCES p ({w})) => ok
CREATE TABLE r (a int PRIMARY KEY, b int REFERENCES p ({w})) => ok
INSERT INTO p VALUES (1, 1) => ok
INSERT INTO q VALUES (1, 1) => ok
INSERT INTO q VALUES (2, 1) => 23503
INSERT INTO r VALUES (1, 2) => 23503
-- alter table
CREATE TABLE {w} (id int PRIMARY KEY, v int) => ok
ALTER TABLE {w} ADD COLUMN c int => ok
ALTER TABLE {w} ALTER COLUMN c SET NOT NULL => ok
ALTER TABLE {w} ALTER COLUMN v SET DEFAULT 3 => ok
ALTER TABLE {w} ALTER COLUMN v DROP DEFAULT => ok
ALTER TABLE {w} ALTER COLUMN v TYPE bigint => ok
ALTER TABLE {w} ADD CONSTRAINT ck CHECK (v > 0) => ok
ALTER TABLE {w} DROP CONSTRAINT ck => ok
ALTER TABLE {w} RENAME COLUMN c TO d => ok
ALTER TABLE {w} RENAME TO other => ok
SELECT id, v, d FROM other => rows
ALTER TABLE other RENAME TO {w} => ok
SELECT id FROM {w} => rows
ALTER TABLE {w} ENABLE ROW LEVEL SECURITY => ok
-- alter column named
CREATE TABLE t (id int PRIMARY KEY, {w} int) => ok
ALTER TABLE t ALTER COLUMN {w} SET DEFAULT 3 => ok
ALTER TABLE t ALTER COLUMN {w} SET NOT NULL => ok
ALTER TABLE t ALTER COLUMN {w} DROP NOT NULL => ok
ALTER TABLE t ALTER COLUMN {w} TYPE bigint USING {w} + 1 => ok
ALTER TABLE t ADD CHECK ({w} > 0) => ok
ALTER TABLE t ADD CONSTRAINT u UNIQUE ({w}) => ok
ALTER TABLE t ADD COLUMN IF NOT EXISTS {w} int => ok
INSERT INTO t (id) VALUES (1) => ok
SELECT {w} FROM t => rows 3
-- owner table by role
CREATE ROLE ra => ok
CREATE ROLE rb => ok
@a CREATE TABLE {w} (id int PRIMARY KEY) => ok
@a ALTER TABLE {w} OWNER TO ra => ok
@a ALTER TABLE ONLY {w} OWNER TO ra => ok
@b ALTER TABLE {w} OWNER TO rb => 42501
-- schema table element
CREATE SCHEMA s3 CREATE TABLE {w} (id int) => ok
SELECT id FROM s3.{b} => rows
SELECT id FROM {w} => 42P01
SELECT id FROM public.{b} => 42P01
-- schema table qualified element
CREATE SCHEMA s3 CREATE TABLE s3.{b} (id int PRIMARY KEY, p int REFERENCES s3.{b} (id)) => ok
SELECT id FROM s3.{b} => rows
SELECT id FROM public.{b} => 42P01
-- schema sequence element
CREATE SCHEMA s6 CREATE SEQUENCE {w} => ok
SELECT nextval('s6.{b}') => rows 1
SELECT nextval('public.{b}') => 42P01
SELECT nextval('{b}') => 42P01
-- schema view over element existing public
CREATE TABLE {w} (id int) => ok
INSERT INTO {w} VALUES (99) => ok
CREATE SCHEMA s4 CREATE TABLE {w} (id int) CREATE VIEW v AS SELECT id FROM {w} => ok
INSERT INTO s4.{b} VALUES (7) => ok
SELECT id FROM s4.v => rows 7
SELECT id FROM public.{b} => rows 99
-- schema index element
SELECT id FROM s5.{b} => 3F000
DROP INDEX s5.ix => 3F000
-- schema grant element
CREATE ROLE ra => ok
CREATE ROLE rb => ok
@b SELECT id FROM s7.{b} => 3F000
-- schema sequence default
CREATE SCHEMA s9 CREATE SEQUENCE {w} CREATE TABLE t (id int DEFAULT nextval('{b}'), v int) => ok
INSERT INTO s9.t (v) VALUES (1) => ok
SELECT id FROM s9.t => rows 1
-- schema fk element
CREATE SCHEMA s9 CREATE TABLE {w} (id int PRIMARY KEY) CREATE TABLE t (id int PRIMARY KEY, p int REFERENCES {w} (id)) => ok
INSERT INTO s9.t VALUES (1, 1) => 23503
INSERT INTO s9.{b} VALUES (1) => ok
INSERT INTO s9.t VALUES (1, 1) => ok
-- search path create
CREATE SCHEMA s1 => ok
SET search_path TO s1, public => ok
CREATE TABLE {w} (id int PRIMARY KEY, p int REFERENCES {w} (id)) => ok
INSERT INTO {w} VALUES (1, 1) => ok
SELECT id FROM s1.{b} => rows 1
SELECT id FROM public.{b} => 42P01
SELECT id FROM {w} => rows 1
UPDATE {w} SET p = NULL => ok
DELETE FROM {w} WHERE id = 1 => ok
CREATE INDEX ix ON {w} (p) => ok
ALTER TABLE {w} ADD COLUMN c int => ok
ALTER TABLE {w} RENAME TO other => ok
SELECT id FROM s1.other => rows
ALTER TABLE other RENAME TO {w} => ok
DROP TABLE {w} => ok
SELECT id FROM s1.{b} => 42P01
-- search path tx create
CREATE SCHEMA s1 => ok
BEGIN => ok
SET search_path TO s1, public => ok
CREATE TABLE {w} (id int PRIMARY KEY) => ok
INSERT INTO {w} VALUES (1) => ok
COMMIT => ok
SELECT id FROM s1.{b} => rows 1
SELECT id FROM public.{b} => 42P01
-- ctas columns
CREATE TABLE plain (id int PRIMARY KEY, v int) => ok
INSERT INTO plain VALUES (1, 2) => ok
CREATE TABLE c ({w}) AS SELECT v FROM plain => ok
SELECT {w} FROM c => rows 2
CREATE TABLE c2 (a, {w}) AS SELECT id, v FROM plain WITH NO DATA => ok
SELECT {w} FROM c2 => rows
CREATE TABLE IF NOT EXISTS c3 ({w}) AS SELECT v FROM plain USING OPERATION_ID 'x1' => ok
SELECT {w} FROM c3 => rows 2
SELECT {w} FROM c4 => 42P01
CREATE TABLE c5 AS SELECT v AS {w} FROM plain => ok
SELECT {w} FROM c5 => rows 2
CREATE TABLE c6 AS SELECT {b}.v FROM plain {w} => ok
SELECT v FROM c6 => rows 2
CREATE TABLE {w} AS SELECT v FROM plain => ok
SELECT v FROM {w} => rows 2
CREATE TABLE c7 AS SELECT v FROM {w} => ok
SELECT v FROM c7 => rows 2
CREATE TABLE IF NOT EXISTS {w} AS SELECT v FROM plain => ok
-- type
CREATE TYPE {w} AS ENUM ('a', 'b') => ok
CREATE TABLE t (id int PRIMARY KEY, c {w}) => ok
INSERT INTO t VALUES (1, 'a') => ok
SELECT c FROM t => rows a
SELECT 'a'::{w} => 42704
ALTER TABLE t ADD COLUMN d {w} => ok
DROP TYPE {w} => 2BP01
CREATE TABLE t2 (id int PRIMARY KEY, c {w}) => ok
-- triggers
CREATE TABLE {w} (id int PRIMARY KEY, {w} int) => ok
CREATE FUNCTION tf() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.id := NEW.id + 10; RETURN NEW; END $$ => ok
INSERT INTO {w} VALUES (1, 1) => ok
SELECT id FROM {w} => rows 1
DROP TRIGGER {w} ON {w} => 42704
UPDATE {w} SET {w} = 3 => ok
SELECT id FROM {w} => rows 1
-- policy
CREATE ROLE ra => ok
CREATE ROLE rb => ok
@a CREATE TABLE {w} (id int PRIMARY KEY, {w} int) => ok
@a INSERT INTO {w} VALUES (1, 1), (2, 2) => ok
@a GRANT SELECT ON {w} TO rb => ok
@a ALTER TABLE {w} ENABLE ROW LEVEL SECURITY => ok
@a CREATE POLICY {w} ON {w} FOR SELECT TO rb USING ({w} = 1) => ok
@b SELECT id FROM {w} => rows 1
@a DROP POLICY {w} ON {w} => ok
@b SELECT id FROM {w} => rows
-- grant column
CREATE ROLE ra => ok
CREATE ROLE rb => ok
@a CREATE TABLE tgt (id int PRIMARY KEY, {w} int, c int) => ok
@a INSERT INTO tgt VALUES (3, 1, 1) => ok
@a GRANT UPDATE ({w}), SELECT (id) ON tgt TO rb => ok
@b UPDATE tgt SET {w} = 1 WHERE id = 3 => ok
@b UPDATE tgt SET {w} = 2 => ok
@b UPDATE tgt SET {w} = {w} + 1 => 42501
@b UPDATE tgt SET c = 1 WHERE id = 3 => 42501
@b UPDATE tgt SET {w} = 1, c = 1 WHERE id = 3 => 42501
@b UPDATE tgt x SET {w} = 1 WHERE x.id = 3 => ok
@b SELECT {w} FROM tgt => 42501
@b SELECT id FROM tgt => rows 3
@b SELECT * FROM tgt => 42501
@b SELECT id FROM tgt WHERE {w} = 1 => 42501
@b SELECT id FROM tgt ORDER BY {w} => 42501
@b SELECT count({w}) FROM tgt => 42501
@b UPDATE tgt SET {w} = 5 WHERE id = 3 RETURNING id => ok
@b UPDATE tgt SET {w} = 5 WHERE id = 3 RETURNING {w} => 42501
@a REVOKE UPDATE ({w}) ON tgt FROM rb => ok
@b UPDATE tgt SET {w} = 1 WHERE id = 3 => 42501
-- grant column insert
CREATE ROLE ra => ok
CREATE ROLE rb => ok
@a CREATE TABLE tgt (id int PRIMARY KEY, {w} int, c int) => ok
@a GRANT INSERT (id, {w}) ON tgt TO rb => ok
@b INSERT INTO tgt (id, {w}) VALUES (1, 1) => ok
@b INSERT INTO tgt (id, c) VALUES (2, 1) => 42501
@b INSERT INTO tgt (id, {w}, c) VALUES (3, 1, 1) => 42501
@b INSERT INTO tgt (id, {w}) VALUES (1, 1) ON CONFLICT DO NOTHING => ok
@b INSERT INTO tgt (id, {w}) VALUES (4, 1) RETURNING id => 42501
@b INSERT INTO tgt (id, {w}) SELECT 5, 1 => 42501
@a GRANT SELECT (id, {w}) ON tgt TO rb => ok
@b SELECT id, {w} FROM tgt ORDER BY id => rows 1,1
@b SELECT coalesce({w}, 0) FROM tgt ORDER BY id => rows 1
@b SELECT c FROM tgt => 42501
@b INSERT INTO tgt (id, {w}) VALUES (6, 1) RETURNING {w} => ok
-- grant column references
CREATE ROLE ra => ok
CREATE ROLE rb => ok
@a CREATE TABLE tgt ({w} int PRIMARY KEY, c int) => ok
@a GRANT REFERENCES ({w}) ON tgt TO rb => ok
@b CREATE TABLE r (id int PRIMARY KEY, p int REFERENCES tgt ({w})) => 42501
-- join dml privileges
CREATE ROLE ra => ok
CREATE ROLE rb => ok
@a CREATE TABLE {w} (id int PRIMARY KEY, v int) => ok
@a CREATE TABLE u (uid int PRIMARY KEY, n int) => ok
@a INSERT INTO {w} VALUES (1, 1), (2, 2), (3, 3), (4, 4) => ok
@a INSERT INTO u VALUES (1, 1), (2, 2), (3, 3) => ok
@a GRANT SELECT, UPDATE, DELETE ON {w} TO rb => ok
@b DELETE FROM {w} USING u WHERE id = uid AND n = 1 => 42501
@b UPDATE {w} SET v = 0 FROM u WHERE id = uid => 42501
@b MERGE INTO {w} USING u ON id = uid WHEN MATCHED THEN DELETE => 42501
@a GRANT SELECT ON u TO rb => ok
@b DELETE FROM {w} USING u WHERE id = uid AND n = 1 => ok
@b UPDATE {w} SET v = 0 FROM u WHERE id = uid AND n = 2 => ok
@b MERGE INTO {w} USING u ON id = uid WHEN MATCHED THEN DELETE => ok
@a SELECT id, v FROM {w} => rows 4,4
-- update delete keyword table
CREATE TABLE {w} (id int PRIMARY KEY, v int) => ok
CREATE TABLE u (uid int PRIMARY KEY, n int) => ok
INSERT INTO {w} VALUES (1, 0), (2, 0), (3, 0), (4, 0), (5, 0), (6, 0) => ok
INSERT INTO u VALUES (3, 30), (4, 40), (5, 50) => ok
UPDATE {w} SET v = 1 WHERE id = 1 => ok
UPDATE {w} AS x SET v = 1 WHERE x.id = 1 => ok
UPDATE {w} x SET v = 2 WHERE x.id = 2 => ok
UPDATE {w} SET v = n FROM u WHERE id = uid => ok
DELETE FROM {w} WHERE id = 1 => ok
DELETE FROM {w} AS x WHERE x.id = 1 => ok
DELETE FROM {w} x WHERE x.id = 2 => ok
DELETE FROM {w} USING u WHERE id = uid AND n = 30 => ok
DELETE FROM {w} AS x USING public.u WHERE x.id = u.uid AND u.n = 40 => ok
DELETE FROM u USING {w} WHERE id = uid => ok
DELETE FROM u USING {w} AS y WHERE y.id = u.uid => ok
DELETE FROM u {w} USING {w} q WHERE q.id = {b}.uid => ok
SELECT id, v FROM {w} ORDER BY id => rows 5,50 | 6,0
SELECT uid FROM u => rows 3 | 4
-- merge
CREATE TABLE {w} (id int PRIMARY KEY, {w} int) => ok
CREATE TABLE src (sid int PRIMARY KEY, {w} int) => ok
INSERT INTO {w} VALUES (1, 1), (2, 2) => ok
INSERT INTO src VALUES (2, 20), (3, 30) => ok
MERGE INTO {w} USING src ON id = sid WHEN MATCHED THEN UPDATE SET {w} = 9 WHEN NOT MATCHED THEN INSERT (id, {w}) VALUES (sid, 5) => ok
SELECT id, {w} FROM {w} ORDER BY id => rows 1,1 | 2,9 | 3,5
MERGE INTO {w} AS t USING src s ON t.id = s.sid WHEN MATCHED THEN UPDATE SET {w} = s.{b} => ok
MERGE INTO {w} t USING src {w} ON t.id = {b}.sid WHEN MATCHED THEN DELETE => ok
SELECT id, {w} FROM {w} ORDER BY id => rows 1,1
MERGE INTO src USING {w} ON id = sid WHEN MATCHED THEN DELETE => ok
SELECT sid FROM src => rows 2 | 3
-- copy
CREATE TABLE {w} (id int PRIMARY KEY, {w} int) => ok
INSERT INTO {w} VALUES (1, 7) => ok
COPY {w} TO STDOUT => rows 1,7
COPY {w} ({w}) TO STDOUT => rows 7
COPY {w} ({w}, id) TO STDOUT => rows 7,1
-- schema copy
CREATE TABLE {w} (id int PRIMARY KEY, {w} int) => ok
INSERT INTO {w} VALUES (1, 7) => ok
COPY public.{b} TO STDOUT => rows 1,7
COPY {w} FROM STDIN => ok
COPY {w} (id, {w}) FROM STDIN => ok
COPY (SELECT {w} FROM {w}) TO STDOUT => rows 7
COPY (SELECT {b}.id AS {w} FROM {w}) TO STDOUT => rows 1
-- cursor
CREATE TABLE {w} (id int PRIMARY KEY, {w} int) => ok
INSERT INTO {w} VALUES (1, 7), (2, 8) => ok
BEGIN => ok
DECLARE {w} CURSOR FOR SELECT id FROM {w} ORDER BY id => ok
FETCH NEXT FROM {w} => ok
FETCH {w} => ok
MOVE {w} => ok
CLOSE {w} => ok
DECLARE c CURSOR FOR SELECT {w} FROM {w} ORDER BY {w} => ok
FETCH ALL FROM c => ok
CLOSE c => ok
COMMIT => ok
-- savepoint
CREATE TABLE t (id int PRIMARY KEY) => ok
BEGIN => ok
SAVEPOINT {w} => ok
INSERT INTO t VALUES (1) => ok
ROLLBACK TO {w} => ok
ROLLBACK TO SAVEPOINT {w} => ok
RELEASE {w} => ok
SAVEPOINT {w} => ok
RELEASE SAVEPOINT {w} => ok
COMMIT => ok
SELECT id FROM t => rows
-- lock table
CREATE TABLE {w} (id int PRIMARY KEY) => ok
BEGIN => ok
LOCK TABLE {w} => ok
LOCK {w} IN SHARE MODE => ok
LOCK TABLE ONLY {w} IN ACCESS SHARE MODE => ok
COMMIT => ok
BEGIN => ok
LOCK TABLE {w} IN ACCESS EXCLUSIVE MODE NOWAIT => ok
COMMIT => ok
BEGIN => ok
LOCK {w} => ok
COMMIT => ok
-- lock privilege
CREATE ROLE ra => ok
CREATE ROLE rb => ok
@a CREATE TABLE {w} (id int PRIMARY KEY) => ok
@b BEGIN => ok
@b LOCK TABLE {w} IN ACCESS EXCLUSIVE MODE => 42501
@b ROLLBACK => ok
@b TRUNCATE {w} => 42501
@b DROP TABLE {w} => 42501
@b SELECT id FROM {w} FOR UPDATE => 42501
-- cte
CREATE TABLE src (v int) => ok
INSERT INTO src VALUES (1), (2) => ok
WITH {w} AS (SELECT v FROM src) SELECT v FROM {w} ORDER BY v => rows 1 | 2
WITH {w} (a) AS (SELECT v FROM src) SELECT a FROM {w} ORDER BY a => rows 1 | 2
WITH a ({w}) AS (SELECT v FROM src) SELECT {w} FROM a ORDER BY 1 => rows 1 | 2
WITH {w} AS MATERIALIZED (SELECT v FROM src) SELECT v FROM {w} ORDER BY v => rows 1 | 2
WITH {w} AS (SELECT v FROM src), b AS (SELECT v FROM {w}) SELECT v FROM b ORDER BY v => rows 1 | 2
WITH {w} AS (SELECT v FROM src) SELECT s.v FROM src s JOIN {w} ON {b}.v = s.v ORDER BY 1 => rows 1 | 2
WITH {w} AS (DELETE FROM src WHERE v = 1 RETURNING v) SELECT v FROM {w} => rows 1
SELECT v FROM src ORDER BY v => rows 2
-- recursive
WITH RECURSIVE {w} (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM {w} WHERE n < 3) SELECT n FROM {w} => rows 1 | 2 | 3
WITH RECURSIVE {w} ({w}) AS (SELECT 1 UNION ALL SELECT {w} + 1 FROM {w} WHERE {w} < 3) SELECT {w} FROM {w} => rows 1 | 2 | 3
WITH RECURSIVE r (n) AS (SELECT 1 UNION ALL SELECT {b}.n + 1 FROM r {w} WHERE {b}.n < 3) SELECT n FROM r {w} => rows 1 | 2 | 3
WITH RECURSIVE r (n) AS (SELECT 1 UNION ALL SELECT {b}.n + 1 FROM r AS {w} WHERE {b}.n < 3) SELECT n FROM r => rows 1 | 2 | 3
-- window
CREATE TABLE t (id int PRIMARY KEY, {w} int) => ok
INSERT INTO t VALUES (1, 5), (2, 4) => ok
SELECT id, rank() OVER {w} FROM t WINDOW {w} AS (ORDER BY id) ORDER BY id => rows 1,1 | 2,2
SELECT id, rank() OVER ({w}) FROM t WINDOW {w} AS (ORDER BY id) ORDER BY id => rows 1,1 | 2,2
SELECT id, rank() OVER ({w} ORDER BY id) FROM t WINDOW {w} AS (PARTITION BY id) ORDER BY id => rows 1,1 | 2,1
SELECT id, rank() OVER (ORDER BY {w}) FROM t ORDER BY id => rows 1,2 | 2,1
SELECT id, rank() OVER (PARTITION BY {w} ORDER BY id) AS {w} FROM t ORDER BY id => rows 1,1 | 2,1
SELECT id, rank() OVER w FROM t WINDOW w AS (ORDER BY {w}), {w} AS (w) ORDER BY id => rows 1,2 | 2,1
SELECT id, sum({w}) OVER {w} FROM t WINDOW {w} AS (ORDER BY {w}) ORDER BY id => rows 1,9 | 2,4
-- join
CREATE TABLE a (id int PRIMARY KEY, {w} int) => ok
CREATE TABLE b (bid int PRIMARY KEY, {w} int) => ok
CREATE TABLE {w} (id int PRIMARY KEY, v int) => ok
INSERT INTO a VALUES (1, 5), (2, 6) => ok
INSERT INTO b VALUES (1, 5), (2, 7) => ok
INSERT INTO {w} VALUES (1, 100), (2, 200) => ok
SELECT a.id FROM a JOIN b USING ({w}) => rows 1
SELECT {w} FROM a JOIN b USING ({w}) => rows 5
SELECT a.id, b.bid FROM a LEFT JOIN b USING ({w}) ORDER BY 1 => rows 1,1 | 2,-
SELECT a.id FROM a NATURAL JOIN b => rows 1
SELECT a.id FROM a JOIN b ON a.{b} = b.{b} => rows 1
SELECT a.id, v FROM a JOIN {w} ON a.id = {b}.id ORDER BY 1 => rows 1,100 | 2,200
SELECT a.id, v FROM a JOIN {w} USING (id) ORDER BY 1 => rows 1,100 | 2,200
SELECT a.id, x.v FROM a JOIN {w} x ON a.id = x.id ORDER BY 1 => rows 1,100 | 2,200
SELECT a.id, {b}.v FROM a, {w} WHERE a.id = {b}.id ORDER BY 1 => rows 1,100 | 2,200
SELECT {b}.v, b.bid FROM {w} JOIN b ON {b}.id = b.bid ORDER BY 1 => rows 100,1 | 200,2
SELECT {b}.v, b.bid FROM {w} LEFT JOIN b ON {b}.id = b.bid ORDER BY 1 => rows 100,1 | 200,2
SELECT {b}.id FROM a {w} JOIN b ON {b}.id = b.bid ORDER BY 1 => rows 1 | 2
SELECT count(*) FROM a CROSS JOIN {w} => rows 4
SELECT v FROM {w} UNION SELECT v FROM {w} ORDER BY 1 => rows 100 | 200
SELECT count(*) FROM {w} GROUP BY v ORDER BY 1 => rows 1 | 1
-- stored defaults and checks
INSERT INTO d (id) VALUES (1) => 42P01
SELECT id, b, c, e, g FROM d => 42P01
CREATE INDEX di ON d (id) WHERE b = true => 42P01
CREATE VIEW dv AS SELECT id, coalesce(NULL, 'n') AS n, CASE WHEN b = true THEN 1 END AS x FROM d WHERE b = true => 42P01
@reopen
INSERT INTO d (id) VALUES (2) => 42P01
INSERT INTO d (id, b, c) VALUES (3, false, true) => 42P01
SELECT id, b, c, e, g FROM d ORDER BY id => 42P01
SELECT id, n, x FROM dv ORDER BY id => 42P01
SELECT id FROM d WHERE b = true ORDER BY id => 42P01
-- stored quoted
CREATE TABLE d (id int PRIMARY KEY, {w} int DEFAULT 1, CHECK ({w} > 0), CHECK (coalesce({w}, 1) < 100), g int GENERATED ALWAYS AS ({w} + 1) STORED, h int GENERATED ALWAYS AS ({w}) STORED) => ok
INSERT INTO d (id) VALUES (1) => ok
INSERT INTO d (id, {w}) VALUES (2, -1) => 23514
INSERT INTO d (id, {w}) VALUES (2, 100) => 23514
SELECT id, {w}, g, h FROM d => rows 1,1,2,1
CREATE INDEX di ON d (({w} + 1)) => ok
CREATE INDEX di2 ON d (id) WHERE {w} > 0 => ok
CREATE VIEW dv AS SELECT id, coalesce({w}, 0) AS n FROM d WHERE {w} > 0 => ok
@reopen
INSERT INTO d (id, {w}) VALUES (3, 3) => ok
INSERT INTO d (id, {w}) VALUES (4, -1) => 23514
INSERT INTO d (id, {w}) VALUES (4, 100) => 23514
SELECT id, {w}, g, h FROM d ORDER BY id => rows 1,1,2,1 | 3,3,4,3
SELECT id, n FROM dv ORDER BY id => rows 1,1 | 3,3
"#;

/// 値の位置（関数の引数・入れ子の問い合わせ・定義の中の式など）。
const VALUES: &str = r#"
-- nested names
CREATE TABLE {w} (n int PRIMARY KEY, {w} int) => ok
INSERT INTO {w} VALUES (1, 7), (2, 8) => ok
CREATE TABLE o (n int PRIMARY KEY) => ok
INSERT INTO o VALUES (1), (2), (3) => ok
SELECT n, r FROM (SELECT n, rank() OVER (ORDER BY {w} DESC) AS r FROM {w}) q ORDER BY n => rows 1,2 | 2,1
SELECT n, r FROM (SELECT n, rank() OVER {w} AS r FROM {w} WINDOW {w} AS (ORDER BY n DESC)) q ORDER BY n => rows 1,2 | 2,1
WITH a ({w}) AS (SELECT n FROM {w}), b AS (SELECT {w} FROM a) SELECT {w} FROM b ORDER BY 1 => rows 1 | 2
WITH RECURSIVE {w} ({w}) AS (SELECT 1 UNION ALL SELECT {w} + 1 FROM {w} WHERE {w} < 3) SELECT {w} FROM {w} => rows 1 | 2 | 3
WITH RECURSIVE r (n, {w}) AS (SELECT 1, 1 UNION ALL SELECT n + 1, {w} * 2 FROM r WHERE n < 4) SELECT n, {w} FROM r ORDER BY n => rows 1,1 | 2,2 | 3,4 | 4,8
SELECT n FROM {w} UNION SELECT n FROM o ORDER BY n => rows 1 | 2 | 3
(SELECT {w} FROM {w} ORDER BY {w} DESC LIMIT 1) UNION ALL (SELECT n FROM o WHERE n = 3) => rows 8 | 3
((SELECT {w} FROM {w}) EXCEPT (SELECT 7)) ORDER BY 1 => rows 8
SELECT {w}, count(*) FROM {w} GROUP BY {w} UNION ALL SELECT n, 1 FROM o WHERE n = 3 ORDER BY 1 => rows 3,1 | 7,1 | 8,1
SELECT DISTINCT ON ({w}) {w} FROM {w} UNION ALL SELECT 1 ORDER BY 1 => rows 1 | 7 | 8
CREATE TABLE ct AS SELECT {w}, coalesce({w}, 0) + 1 AS q FROM {w} => ok
SELECT {w}, q FROM ct ORDER BY 1 => rows 7,8 | 8,9
INSERT INTO o (n) SELECT coalesce({w}, 0) FROM {w} => ok
SELECT n FROM o ORDER BY n => rows 1 | 2 | 3 | 7 | 8
DELETE FROM o WHERE n IN (SELECT coalesce({w}, 0) FROM {w}) => ok
UPDATE o SET n = n + 100 WHERE EXISTS (SELECT 1 FROM {w} WHERE {w} = 7) => ok
SELECT n FROM o ORDER BY n => rows 101 | 102 | 103
@reopen
-- function argument literals
CREATE TABLE t (n int PRIMARY KEY, {w} text, b boolean, k int) => ok
INSERT INTO t VALUES (1, 'a', true, 1), (2, 'b', false, 2) => ok
CREATE SEQUENCE s => ok
CREATE FUNCTION st(x text) RETURNS text LANGUAGE sql STRICT AS $$ SELECT x || '!' $$ => ok
CREATE FUNCTION ns(x text) RETURNS text LANGUAGE sql AS $$ SELECT coalesce(x, 'N') $$ => ok
SELECT currval({w}) => 42703
SELECT nextval('s'), {w} FROM t ORDER BY n => rows 1,a | 2,b
SELECT nextval('s') AS q, coalesce({w}, 'z') FROM t ORDER BY n => rows 3,a | 4,b
SELECT current_setting('application_name', {w}) => 42703
SELECT current_setting(coalesce({w}, 'x')) => 42703
SELECT generate_series(1, {w}) => 42703
INSERT INTO t (n, k) VALUES (9, coalesce({w}, 1)) => 42703
INSERT INTO t (n, k) VALUES (9, 1 + {w}) => 42703
INSERT INTO t (n, k) VALUES (9, coalesce(NULL, 1)) RETURNING k => ok
UPDATE t SET {w} = NULL WHERE n = 9 RETURNING {w} => ok
MERGE INTO t USING (SELECT 1 AS m) x ON n = x.m WHEN MATCHED THEN UPDATE SET k = length({w}) + 5 => ok
MERGE INTO t USING (SELECT 1 AS m) x ON n = x.m WHEN MATCHED AND {w} = 'a' THEN UPDATE SET {w} = {w} || 'm' => ok
MERGE INTO t USING (SELECT 50 AS m, 'z' AS {w}) x ON n = x.m WHEN NOT MATCHED THEN INSERT (n, k) VALUES (x.m, 1) => ok
SELECT n, {w}, k FROM t ORDER BY n => rows 1,am,6 | 2,b,2 | 9,-,1 | 50,-,1
-- sequence and series args
CREATE TABLE t (n int PRIMARY KEY, {w} int, v int) => ok
INSERT INTO t VALUES (1, 4, 0) => ok
CREATE SEQUENCE s => ok
SELECT currval({w}) => 42703
INSERT INTO t VALUES (2, 1, coalesce({w}, nextval('s'))) => 42703
UPDATE t SET v = {w} + 1 RETURNING v => ok
UPDATE t SET v = {w} RETURNING v => ok
UPDATE t SET v = DEFAULT, {w} = DEFAULT RETURNING {w} => ok
SELECT generate_subscripts(ARRAY[1,2], {w}) => 42703
CREATE TABLE c1 (a int, {w} int CHECK ({w} BETWEEN 1 AND 5), CHECK (a = {w} OR a IS NULL)) => ok
INSERT INTO c1 VALUES (3, 3) => ok
INSERT INTO c1 VALUES (3, 4) => 23514
INSERT INTO c1 VALUES (6, 6) => 23514
CREATE TABLE c2 (a int, {w} boolean, b boolean DEFAULT true, c boolean DEFAULT false, d int DEFAULT NULL, CHECK (b = true), CHECK ({w} = true), CHECK ({w} IS NOT NULL)) => ok
INSERT INTO c2 (a, {w}) VALUES (1, true) => ok
INSERT INTO c2 (a, {w}) VALUES (1, false) => 23514
SELECT * FROM c2 => rows 1,true,true,false,-
CREATE POLICY p1 ON c2 USING ({w}) => ok
CREATE VIEW cv AS SELECT a FROM c2 WHERE {w} AND b = true => ok
SELECT a FROM cv => rows 1
ALTER TABLE c2 ADD CONSTRAINT k CHECK (a > 0 OR {w}) => ok
ALTER TABLE c2 DROP COLUMN {w} => 2BP01
@reopen
INSERT INTO c1 VALUES (3, 4) => 23514
INSERT INTO c1 VALUES (6, 6) => 23514
INSERT INTO c2 (a, {w}) VALUES (2, true) => ok
INSERT INTO c2 (a, {w}) VALUES (2, false) => 23514
INSERT INTO c2 (a, {w}, b) VALUES (2, true, false) => 23514
SELECT * FROM c2 ORDER BY a => rows 1,true,true,false,- | 2,true,true,false,-
SELECT a FROM cv ORDER BY a => rows 1 | 2
-- missing column
CREATE TABLE t (n int PRIMARY KEY) => ok
INSERT INTO t VALUES (1) => ok
SELECT {w} FROM t => 42703
SELECT coalesce({w}, 'z') FROM t => 42703
SELECT CASE WHEN n > 0 THEN {w} ELSE 'z' END FROM t => 42703
SELECT n FROM t WHERE {w} => 42703
SELECT n FROM t WHERE NOT {w} => 42703
SELECT n FROM t WHERE n = {w} => 42703
SELECT n FROM t ORDER BY {w} => 42703
SELECT a.n FROM t a JOIN t b ON {w} => 42703
SELECT a.n FROM t a JOIN t b ON a.n = b.n WHERE {w} => 42703
UPDATE t SET n = {w} => 42703
UPDATE t SET n = 2 WHERE {w} => 42703
DELETE FROM t WHERE {w} => 42703
INSERT INTO t VALUES ({w}) => 42703
INSERT INTO t VALUES (2) RETURNING {w} => 42703
CREATE TABLE x (a int, CHECK ({w})) => 42703
CREATE TABLE x (a int DEFAULT {w}) => 42703
CREATE TABLE x (a int, g int GENERATED ALWAYS AS ({w}) STORED) => 42703
CREATE VIEW v AS SELECT {w} FROM t => ok
CREATE TABLE x AS SELECT {w} FROM t => 42703
CREATE TABLE js (n int PRIMARY KEY, j jsonb) => ok
INSERT INTO js VALUES (1, '{"a": true}') => ok
SELECT jsonb_path_exists(j, '$.a', '{}', {w}) FROM js => 42703
SELECT jsonb_path_exists(j, '$.a', '{}', ({w})) FROM js => 42703
SELECT jsonb_path_match(j, '$.a', '{}', (({w}))) FROM js => 42703
SELECT jsonb_path_query_first(j, '$.a', '{}', {w}) FROM js => 42703
SELECT jsonb_path_query_array(j, '$.a', '{}', {w}) FROM js => 42703
SELECT n FROM js WHERE jsonb_path_exists(j, '$.a', '{}', {w}) => 42703
SELECT jsonb_path_exists('{"a": 1}', '$.a', '{}', {w}) => 42703
SELECT n FROM js WHERE jsonb_path_exists(j, '$.a', '{}', (TRUE)) => rows 1
SELECT n FROM js WHERE jsonb_path_match(j, '$.a', '{}', false) => rows 1
-- quoted clause words beside
CREATE TABLE t (n int PRIMARY KEY, {w} text, "using" int, "as" int, "window" int, "set" int, "over" int, "join" int, "with" int, "values" int, "on" int, "union" int) => ok
INSERT INTO t VALUES (1, 'a', 1, 1, 1, 1, 1, 1, 1, 1, 1, 1) => ok
SELECT "using", coalesce({w}, 'z') FROM t => rows 1,a
SELECT "as", coalesce({w}, 'z') FROM t => rows 1,a
SELECT "window", coalesce({w}, 'z') FROM t => rows 1,a
SELECT "set", coalesce({w}, 'z') FROM t => rows 1,a
SELECT "over", coalesce({w}, 'z') FROM t => rows 1,a
SELECT "join", coalesce({w}, 'z') FROM t => rows 1,a
SELECT "with", coalesce({w}, 'z') FROM t => rows 1,a
SELECT "values", coalesce({w}, 'z') FROM t => rows 1,a
SELECT "on", coalesce({w}, 'z') FROM t => rows 1,a
SELECT "union", coalesce({w}, 'z') FROM t => rows 1,a
SELECT coalesce({w}, 'z') FROM t ORDER BY "using", coalesce({w}, 'z') => rows a
SELECT n FROM t WHERE "window" = 1 AND coalesce({w}, 'z') = 'a' => rows 1
-- quoted relation words before the values
CREATE TABLE "only" (x text) => ok
CREATE TABLE "lateral" (x text) => ok
INSERT INTO "only" VALUES ({w}) => 42703
WITH q AS (INSERT INTO "only" VALUES ({w}) RETURNING x) SELECT x FROM q => 42703
WITH q AS (INSERT INTO "lateral" VALUES ({w}) RETURNING x) SELECT x FROM q => 42703
SELECT x FROM "only" UNION ALL SELECT x FROM "lateral" => rows
-- cycle marks
CREATE TABLE t (n int PRIMARY KEY) => ok
WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT 1 FROM r) CYCLE n SET c TO {w} DEFAULT false USING p SELECT n, c FROM r => 42601
WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT 1 FROM r) CYCLE n SET c TO true DEFAULT {w} USING p SELECT n, c FROM r => 42601
WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT 1 FROM r) CYCLE n SET c TO TRUE DEFAULT false USING p SELECT n, c FROM r => rows 1,false | 1,true
WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT 1 FROM r) CYCLE n SET {w} TO true DEFAULT false USING p SELECT n, {w} FROM r => rows 1,false | 1,true
-- triggers and merge
CREATE TABLE t (n int PRIMARY KEY, {w} int) => ok
CREATE TABLE lg (m int, x int) => ok
CREATE FUNCTION tf() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO lg VALUES (NEW.n, NEW.{b}); RETURN NEW; END $$ => ok
INSERT INTO t VALUES (1, 5) => ok
UPDATE t SET {w} = {w} + 1 => ok
MERGE INTO t {w} USING (SELECT 1 AS m) s ON n = s.m WHEN MATCHED THEN UPDATE SET {w} = {w} + 10 => ok
MERGE INTO t USING (SELECT 2 AS m) s ON n = s.m WHEN NOT MATCHED THEN INSERT (n, {w}) VALUES (s.m, 3) => ok
SELECT n, {w} FROM t ORDER BY n => rows 1,16 | 2,3
SELECT m, x FROM lg ORDER BY m, x => rows
SELECT CAST({w} AS text) || 'k' FROM t ORDER BY n => rows 16k | 3k
SELECT n FROM t WHERE NOT ({w} IS NULL) AND ({w} = 3 OR {w} BETWEEN 10 AND 20) ORDER BY n => rows 1 | 2
SELECT {w} AS a, {w} AS b FROM t ORDER BY a DESC, b => rows 16,16 | 3,3
SELECT t.n FROM t JOIN lg ON {w} = x ORDER BY 1 => rows
SELECT lg.m, {w} FROM lg LEFT JOIN t ON x = {w} ORDER BY 1, 2 => rows
"#;

/// 真偽値の列の位置（述語・`CHECK`・部分索引・ポリシー・行値の比較）。
const BOOLEANS: &str = r#"
-- boolean column
CREATE TABLE t (n int PRIMARY KEY, {w} boolean, b boolean) => ok
INSERT INTO t VALUES (1, false, true), (2, true, false), (3, NULL, NULL) => ok
SELECT n FROM t WHERE {w} => rows 2
SELECT n FROM t WHERE NOT {w} => rows 1
SELECT n FROM t WHERE ({w}) => rows 2
SELECT n FROM t WHERE n > 0 AND {w} => rows 2
SELECT n FROM t WHERE {w} OR b ORDER BY n => rows 1 | 2
SELECT n FROM t WHERE {w} = true => rows 2
SELECT n FROM t WHERE {w} = false => rows 1
SELECT n FROM t WHERE ({w}, n) = (false, 1) => rows 1
SELECT b, {w} FROM t ORDER BY n => rows true,false | false,true | -,-
SELECT bool_and({w}), bool_or({w}), count({w}) FROM t => rows false,true,2
SELECT count(*) FILTER (WHERE {w}) FROM t => rows 1
SELECT {w}, count(*) FROM t GROUP BY {w} ORDER BY {w} => rows false,1 | true,1 | -,1
SELECT x.n FROM t x JOIN t y ON x.n = y.n AND x.b = y.b WHERE {w} => 42702
UPDATE t SET {w} = true WHERE {w} = false RETURNING n => ok
INSERT INTO t VALUES (4, {w}, true) => 42703
SELECT n FROM t WHERE {w} UNION SELECT n FROM t WHERE NOT {w} ORDER BY 1 => rows 1 | 2
DELETE FROM t WHERE {w} RETURNING n => ok
-- boolean check forms
CREATE TABLE k1 ({w} boolean, CHECK ({w})) => ok
CREATE TABLE k5 ({w} boolean, a int, CHECK (NOT {w})) => ok
CREATE TABLE k6 ({w} boolean, a int, CHECK (a > 0 OR {w})) => ok
CREATE TABLE k7 ({w} boolean, a int, CHECK (a > 0 AND {w} = false)) => ok
INSERT INTO k7 VALUES (false, 1) => ok
INSERT INTO k7 VALUES (true, 1) => 23514
CREATE TABLE k8 ({w} boolean, a boolean, CHECK (({w}, a) = (true, false))) => ok
INSERT INTO k8 VALUES (true, false) => ok
INSERT INTO k8 VALUES (false, false) => 23514
CREATE INDEX k9 ON k7 (a) WHERE {w} => ok
CREATE INDEX k10 ON k7 (a) WHERE {w} = false => ok
CREATE POLICY pp ON k7 USING ({w} = false) WITH CHECK ({w} = false) => ok
CREATE POLICY pq ON k7 USING ({w}) => ok
CREATE VIEW kv AS SELECT a FROM k7 WHERE NOT {w} => ok
CREATE VIEW kw AS SELECT a, {w} FROM k7 WHERE {w} = false OR a = 3 => ok
SELECT * FROM kv => rows 1
SELECT * FROM kw => rows 1,false
@reopen
INSERT INTO k7 VALUES (true, 1) => 23514
INSERT INTO k7 VALUES (false, 2) => ok
INSERT INTO k8 VALUES (false, false) => 23514
SELECT * FROM kv ORDER BY a => rows 1 | 2
SELECT * FROM kw ORDER BY a => rows 1,false | 2,false
-- policy semantics
CREATE ROLE ra => ok
CREATE ROLE rb => ok
@a CREATE TABLE pt (n int PRIMARY KEY, {w} boolean, b boolean) => ok
@a INSERT INTO pt VALUES (1, true, true), (2, false, true), (3, NULL, false) => ok
@a GRANT SELECT ON pt TO rb => ok
@a ALTER TABLE pt ENABLE ROW LEVEL SECURITY => ok
@b SELECT n FROM pt ORDER BY n => rows
@a CREATE POLICY p ON pt USING ({w}) => ok
@b SELECT n FROM pt ORDER BY n => rows 1
@a DROP POLICY p ON pt => ok
@a CREATE POLICY p ON pt USING (NOT {w}) => ok
@b SELECT n FROM pt ORDER BY n => rows 2
@a ALTER POLICY p ON pt USING ({w} OR n = 3) => ok
@b SELECT n FROM pt ORDER BY n => rows 1 | 3
@reopen
@b SELECT n FROM pt ORDER BY n => rows 1 | 3
@a ALTER POLICY p ON pt USING (true) => ok
@b SELECT n FROM pt ORDER BY n => rows 1 | 2 | 3
@a ALTER POLICY p ON pt USING (false) => ok
@b SELECT n FROM pt ORDER BY n => rows
@a ALTER POLICY p ON pt USING (b AND {w}) => ok
@b SELECT n FROM pt ORDER BY n => rows 1
@reopen
@b SELECT n FROM pt ORDER BY n => rows 1
-- bare words with columns present
CREATE TABLE t (n int PRIMARY KEY, {w} text, b boolean, CHECK ((b, n) <> (true, 5))) => ok
INSERT INTO t VALUES (1, 'a', true), (2, NULL, false) => ok
INSERT INTO t VALUES (5, 'a', true) => 23514
INSERT INTO t VALUES (6, 'a', false) => ok
CREATE INDEX pi ON t (n) WHERE (b, n) = (true, 1) => ok
SELECT n FROM t WHERE (b, n) = (TRUE, 1) => rows 1
SELECT n FROM t WHERE (n, b) IN ((1, true), (2, true)) => rows 1
SELECT n FROM t WHERE (n, b) <> (1, false) ORDER BY n => rows 1 | 2 | 6
@reopen
INSERT INTO t VALUES (5, 'a', true) => 23514
INSERT INTO t VALUES (7, 'a', true) => ok
SELECT n FROM t WHERE (b, n) = (TRUE, 1) => rows 1
-- parenthesized bare words in row values
CREATE TABLE t (n int PRIMARY KEY, {w} boolean, b boolean) => ok
INSERT INTO t VALUES (1, false, true), (2, true, false), (3, NULL, NULL) => ok
SELECT n FROM t WHERE (b, n) = ((true), 1) => rows 1
SELECT n FROM t WHERE (b, n) = (((TRUE)), (1)) => rows 1
SELECT n FROM t WHERE ((b), n) = ((((False))), 2) => rows 2
SELECT n FROM t WHERE ({w}, n) = ((false), 1) => rows 1
SELECT n FROM t WHERE (({w}), n) = ((true), 2) => rows 2
SELECT n FROM t WHERE (b, n) <> (((true)), 1) ORDER BY n => rows 2 | 3
SELECT n FROM t WHERE (b, n) IN (((true), 1), (((false)), 2)) ORDER BY n => rows 1 | 2
SELECT n FROM t WHERE (b, n) NOT IN (((true), 1)) ORDER BY n => rows 2 | 3
SELECT n FROM t WHERE NOT (b, n) = ((true), 1) ORDER BY n => rows 2 | 3
COPY (SELECT n FROM t WHERE (b, n) = ((true), 1)) TO STDOUT => rows 1
CREATE FUNCTION f() RETURNS int LANGUAGE sql AS $$ SELECT n FROM t WHERE (b, n) = ((true), 1) $$ => ok
CREATE FUNCTION g() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT n FROM t WHERE (b, n) = (((false)), 2); END => ok
CREATE FUNCTION h() RETURNS int LANGUAGE plpgsql AS $$ DECLARE r int; BEGIN SELECT n INTO r FROM t WHERE (b, n) = ((true), 1); RETURN r; END $$ => ok
CREATE VIEW v AS SELECT n FROM t WHERE (b, n) = ((true), 1) => ok
CREATE TABLE c (n int, {w} boolean, CHECK (({w}, n) <> ((true), 5))) => ok
CREATE INDEX i ON t (n) WHERE (b, n) = ((true), 1) => ok
SELECT f() => rows 1
SELECT g() => rows 2
SELECT h() => rows 1
@reopen
SELECT n FROM v => rows 1
INSERT INTO c VALUES (5, true) => 23514
INSERT INTO c VALUES (5, false) => ok
UPDATE t SET b = false WHERE (b, n) = ((true), 1) RETURNING n => ok
DELETE FROM t WHERE (b, n) = ((false), 1) RETURNING n => ok
SELECT n FROM t ORDER BY n => rows 2 | 3
"#;

fn open(path: &std::path::Path) -> EngineCore {
    let storage = Storage::open(path).expect("open storage");
    EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
}

/// `role` は 0 が管理者、1 が表の所有者、2 が DDL 権限を持たないロール。
fn session(role: usize) -> SessionState {
    let mut s = SessionState::default();
    if role != 2 {
        s.allow_ddl();
    }
    assert!(s.bind_resolution_tenant("alice"));
    if role > 0 {
        s.bind_role_ids(role as u64, role as u64);
    }
    s
}

fn cell(c: &Cell) -> String {
    match c {
        Cell::Null => "-".to_string(),
        Cell::Text(t) => t.clone(),
        Cell::SignedInteger(n) => n.to_string(),
        Cell::Integer(n) => n.to_string(),
        Cell::Bool(b) => b.to_string(),
        other => format!("{other:?}"),
    }
}

fn rows(q: &QueryResult) -> String {
    let rows: Vec<String> = q
        .rows
        .iter()
        .map(|r| r.cells.iter().map(cell).collect::<Vec<_>>().join(","))
        .collect();
    format!("rows {}", rows.join(" | ")).trim_end().to_string()
}

fn shown(r: Result<SqlOutcome, SqlSurfaceError>) -> String {
    match r {
        Ok(SqlOutcome::Query(q)) => rows(&q),
        Ok(_) => "ok".to_string(),
        Err(e) => e.wire_code().to_string(),
    }
}

/// 台本の 1 件を最初から流し、期待値と違う文を返す。`@reopen` で DB を開き直し、`@a`・`@b` はロール 1・2 のセッションで流す。
fn run_case(name: &str, lines: &[&str], word: &str, extended: bool) -> Vec<String> {
    let mut failures = Vec::new();
    let path = unique_db_path("sql4620-names");
    let _guard = CleanupGuard(path.clone());
    for part in lines.split(|l| *l == "@reopen") {
        let core = open(&path);
        let mut sessions = [session(0), session(1), session(2)];
        let mut txns = [
            core.new_session_transaction(),
            core.new_session_transaction(),
            core.new_session_transaction(),
        ];
        for line in part {
            let (sql, want) = line.rsplit_once(" => ").expect("script line");
            let (who, sql) = match sql.split_at_checked(3) {
                Some(("@a ", rest)) => (1, rest),
                Some(("@b ", rest)) => (2, rest),
                _ => (0, sql),
            };
            let sql = sql
                .replace("{w}", &format!("\"{word}\""))
                .replace("{b}", word);
            let (s, txn) = (&mut sessions[who], &mut txns[who]);
            let got = if sql.starts_with("COPY") {
                let parsed = if extended {
                    ext_parse(&core, s, txn, &sql).map(|_| ())
                } else {
                    Ok(())
                };
                match parsed.and_then(|()| core.begin_copy(&ctx("alice"), s, &sql)) {
                    Ok(CopyPlan::To(_, q, _)) => rows(&q),
                    Ok(_) => "ok".to_string(),
                    Err(e) => e.wire_code().to_string(),
                }
            } else if extended {
                shown(ext(&core, "alice", s, txn, &sql))
            } else {
                shown(core.execute_sql_in_txn(&ctx("alice"), s, txn, &sql))
            };
            if got != want {
                failures.push(format!(
                    "[{name}] extended={extended}: {sql}: got {got}, want {want}"
                ));
            }
        }
    }
    failures
}

pub(crate) fn run_script(script: &str, words: &[&str]) {
    run_cases(script, words, |_| true);
}

/// `keep` が真を返す名前の件だけを流す。
fn run_cases(script: &str, words: &[&str], keep: fn(&str) -> bool) {
    let mut failures = Vec::new();
    let cases = script.split("\n-- ").filter(|c| !c.trim().is_empty());
    for case in cases.filter(|c| keep(c)) {
        let (name, body) = case.split_once('\n').expect("case name");
        let lines: Vec<&str> = body.lines().filter(|l| !l.is_empty()).collect();
        for word in std::iter::once(&"zz").chain(words) {
            for extended in [false, true] {
                failures.extend(run_case(name, &lines, word, extended));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn quoted_keywords_behave_like_any_other_name() {
    run_script(NAMES, &["true", "false"]);
}

/// `"null"` は SCHEMA の中の名前と `public.` 修飾の名前にできない（下の 2 件が拒否を固定する）。それ以外は同じ結果になる。
#[test]
fn quoted_null_behaves_like_any_other_name_outside_schemas() {
    run_cases(NAMES, &["null"], |name| {
        !name.starts_with("schema ") && !name.starts_with("search path ")
    });
}

/// `search_path` の先頭がテナントの SCHEMA のとき、`"null"` という名前の作成は拒否し、`public` にも作らない。
// tracked: #4620
#[test]
fn quoted_null_is_not_created_outside_the_search_path_schema() {
    let path = unique_db_path("sql4620-null-path");
    let _guard = CleanupGuard(path.clone());
    let core = open(&path);
    let mut s = session(0);
    let mut txn = core.new_session_transaction();
    let mut run = |sql: &str| shown(core.execute_sql_in_txn(&ctx("alice"), &mut s, &mut txn, sql));
    assert_eq!(run("CREATE SCHEMA s1"), "ok");
    assert_eq!(run("SET search_path TO s1, public"), "ok");
    assert_eq!(run("CREATE TABLE \"null\" (id int)"), "0A000");
    assert_eq!(run("SET search_path TO public"), "ok");
    assert_eq!(run("SELECT id FROM \"null\""), "42P01");
}

#[test]
fn quoted_keywords_are_columns_at_value_positions() {
    run_script(VALUES, &["true", "false", "null"]);
}

#[test]
fn quoted_boolean_words_are_columns_in_predicates_and_definitions() {
    run_script(BOOLEANS, &["true", "false"]);
}

/// `CREATE SCHEMA` の要素の名前が、成功扱いのまま共有の `public` に作られることはない。`"null"`・`"default"` は
/// SCHEMA の中の名前にできない語なので、文ごと拒否して何も残さない。
#[test]
fn schema_elements_named_with_quoted_words_are_never_created_in_public() {
    for (word, accepted) in [
        ("true", true),
        ("false", true),
        ("array", true),
        ("current_date", true),
        ("null", false),
        ("default", false),
    ] {
        let path = unique_db_path("sql4620-elements");
        let _guard = CleanupGuard(path.clone());
        let core = open(&path);
        let mut s = session(0);
        let mut txn = core.new_session_transaction();
        let mut run =
            |sql: String| shown(core.execute_sql_in_txn(&ctx("alice"), &mut s, &mut txn, &sql));
        let table = run(format!("CREATE SCHEMA a CREATE TABLE \"{word}\" (id int)"));
        let sequence = run(format!("CREATE SCHEMA b CREATE SEQUENCE \"{word}\""));
        let want = if accepted { "ok" } else { "42601" };
        assert_eq!((table.as_str(), sequence.as_str()), (want, want), "{word}");
        // `public` に同じ名前が無いので、未修飾の名前は見つからない。
        assert_eq!(run(format!("SELECT id FROM \"{word}\"")), "42P01", "{word}");
        assert_eq!(run(format!("SELECT nextval('{word}')")), "42P01", "{word}");
        if accepted {
            assert_eq!(run(format!("SELECT id FROM a.{word}")), "rows", "{word}");
            assert_eq!(
                run(format!("SELECT nextval('b.{word}')")),
                "rows 1",
                "{word}"
            );
        }
    }
}

/// PostgreSQL 17 は受理するが、まだ拒否する形。黙って定数や別の列として読まないことを固定する。
// tracked: #4620
#[test]
fn remaining_quoted_keyword_forms_are_rejected() {
    let path = unique_db_path("sql4620-remaining");
    let _guard = CleanupGuard(path.clone());
    let core = open(&path);
    let mut s = session(0);
    let mut txn = core.new_session_transaction();
    let mut run = |sql: &str| shown(core.execute_sql_in_txn(&ctx("alice"), &mut s, &mut txn, sql));
    for sql in [
        "CREATE TABLE t (n int PRIMARY KEY, \"true\" text, \"null\" text)",
        "INSERT INTO t VALUES (1, 'a', 'b')",
        "CREATE SEQUENCE s",
    ] {
        assert_eq!(run(sql), "ok", "{sql}");
    }
    for (sql, code) in [
        ("SELECT nextval('s') + length(\"true\") FROM t", "0A000"),
        ("SELECT n FROM t WHERE \"null\" ~ \"null\"", "42601"),
        ("SELECT t.\"null\" FROM t", "42601"),
        ("SELECT t.\"true\" FROM t", "42601"),
    ] {
        assert_eq!(run(sql), code, "{sql}");
    }
}

/// 引用付きの語を、採番・アドバイザリロック・`generate_series`・行値の比較の定数として実行しない。以前は `NULL` や
/// 真偽の定数として実行し、`setval` は値を動かしていた。行のある表の列を渡す形は PostgreSQL 17 が受理することがある。
// tracked: #4620
#[test]
fn quoted_keywords_are_never_executed_as_constant_arguments() {
    for word in ["true", "false", "null"] {
        for extended in [false, true] {
            let path = unique_db_path("sql4620-constants");
            let _guard = CleanupGuard(path.clone());
            let core = open(&path);
            let mut s = session(0);
            let mut txn = core.new_session_transaction();
            let mut run = |sql: &str| {
                let sql = sql.replace("{w}", &format!("\"{word}\""));
                if extended {
                    shown(ext(&core, "alice", &mut s, &mut txn, &sql))
                } else {
                    shown(core.execute_sql_in_txn(&ctx("alice"), &mut s, &mut txn, &sql))
                }
            };
            for sql in [
                "CREATE TABLE t (n int PRIMARY KEY, {w} boolean, b boolean)",
                "INSERT INTO t VALUES (1, false, true)",
                "CREATE SEQUENCE s",
            ] {
                assert_eq!(run(sql), "ok", "{sql}");
            }
            for (sql, code) in [
                ("SELECT nextval({w})", "42601"),
                ("SELECT nextval({w}) FROM t", "0A000"),
                ("SELECT setval('s', {w})", "0A000"),
                ("SELECT setval('s', 4, {w})", "0A000"),
                ("SELECT setval('s', {w}) FROM t", "0A000"),
                ("SELECT setval('s', 4, {w}) FROM t", "0A000"),
                ("SELECT pg_try_advisory_lock({w})", "0A000"),
                ("SELECT pg_try_advisory_lock(1, {w})", "0A000"),
                ("SELECT pg_advisory_unlock({w})", "0A000"),
                ("SELECT * FROM generate_series(1, {w}) g", "22000"),
                ("SELECT * FROM generate_series({w}, 3) g", "22000"),
                ("SELECT n FROM t WHERE (b, n) = ({w}, 1)", "22000"),
                ("SELECT n FROM t WHERE (b, n) IN (({w}, 1))", "22000"),
            ] {
                assert_eq!(run(sql), code, "{word} extended={extended}: {sql}");
            }
            // 拒否した文は、シーケンスの値も動かさない。
            assert_eq!(run("SELECT nextval('s')"), "rows 1", "{word}");
        }
    }
}

/// 拡張クエリの Parse は、簡易クエリと同じ字句で `COPY` を検証する。引用付きの語を定数として読むと、簡易クエリが
/// 拒否する文を Parse だけが受理する。
// tracked: #4620
#[test]
fn copy_is_validated_with_the_same_tokens_in_both_protocols() {
    let path = unique_db_path("sql4620-copy");
    let _guard = CleanupGuard(path.clone());
    let core = open(&path);
    let mut s = session(0);
    let mut txn = core.new_session_transaction();
    for sql in [
        "CREATE TABLE t (n int PRIMARY KEY, \"true\" boolean, \"null\" text, \"join\" text, x text)",
        "CREATE TABLE \"array\" (\"array\" int, \"null\" int, \"default\" int, \"case\" int, \"true\" int)",
        "CREATE SEQUENCE s",
    ] {
        let got = shown(core.execute_sql_in_txn(&ctx("alice"), &mut s, &mut txn, sql));
        assert_eq!(got, "ok", "{sql}");
    }
    for (body, want) in [
        ("(SELECT current_schemas(\"true\") FROM t)", "0A000"),
        ("(SELECT nextval(\"null\") FROM t)", "0A000"),
        (
            "(SELECT n FROM t WHERE \"join\" = x AND nextval(\"null\") = 1)",
            "0A000",
        ),
        (
            "(SELECT set_config('application_name', 'a', \"true\") FROM t)",
            "42601",
        ),
        (
            "(SELECT current_setting('application_name', \"true\") FROM t)",
            "0A000",
        ),
        ("(SELECT \"join\", coalesce(\"null\", x) FROM t)", "ok"),
        (
            "(SELECT \"array\", \"default\", \"case\" FROM \"array\")",
            "ok",
        ),
        ("\"array\"", "ok"),
        (
            "\"array\" (\"array\", \"null\", \"default\", \"case\", \"true\")",
            "ok",
        ),
    ] {
        let sql = format!("COPY {body} TO STDOUT");
        let code = |r: Result<(), SqlSurfaceError>| match r {
            Ok(()) => "ok".to_string(),
            Err(e) => e.wire_code().to_string(),
        };
        let simple = code(core.begin_copy(&ctx("alice"), &s, &sql).map(|_| ()));
        let extended = code(ext_parse(&core, &mut s, &mut txn, &sql).map(|_| ()));
        assert_eq!((simple.as_str(), extended.as_str()), (want, want), "{sql}");
    }
}
