//! 引用付きの `"user"`・`"current_user"`・`"session_user"`・`"current_role"`・`"current_catalog"` は
//! 名前であり、同じ文を普通の名前で書いたときと同じ結果になる（SQL-39 のポインタ。Issue #4609）。
//!
//! 対照（普通の名前）の文はすべて成功する。拒否の一致は、期待する SQLSTATE を持つ別の表で固定する。

use engine::core::EngineCore;
use engine::sql::mode::SessionState;

use crate::sql3748_common::{ctx, new_core, session_for, tx_as, tx_ok, verdict, wire_ext};

const NAMES: [&str; 5] = [
    "user",
    "current_user",
    "session_user",
    "current_role",
    "current_catalog",
];

/// 日時の値を返す語（Issue #4636）。
pub(crate) const TIME_NAMES: [&str; 5] = [
    "current_date",
    "current_time",
    "current_timestamp",
    "localtime",
    "localtimestamp",
];

const PLAIN: &str = "plain_u";

/// 名前の綴りは `?` にそろえ、名前の長さで変わる字句エラーの位置は落とす。
fn normalize(name: &str, got: &str) -> String {
    let mut got = got.replace(name, "?");
    if let Some(at) = got.find(" (near byte ") {
        got.truncate(at);
    }
    got
}

fn is_error(got: &str) -> bool {
    got.get(5..6) == Some("|")
}

/// 1 つの世界で `name` を名前に使う文を順に流し、各文の結果を返す。`{n}` は引用付き、`{raw}` は裸の綴り。
fn script(name: &str, label: &str, statements: &[&str]) -> Vec<String> {
    let (core, _g) = new_core(label);
    let mut s = session_for("alice");
    s.set_session_user("login_u");
    let mut txn = core.new_session_transaction();
    statements
        .iter()
        .map(|template| {
            let sql = template
                .replace("{n}", &format!("\"{name}\""))
                .replace("{raw}", name);
            let got = verdict(&tx_as(&core, "alice", &mut s, &mut txn, &sql));
            normalize(name, &got)
        })
        .collect()
}

/// 5 語と日時の語の結果が対照と一致し、対照がすべて成功することを確かめる。`{n}` を含まない準備の文も成功を求める。
pub(crate) fn assert_same_as_plain(label: &str, statements: &[&str]) {
    let names: Vec<&str> = NAMES.into_iter().chain(TIME_NAMES).collect();
    assert_words_same_as_plain(label, &names, statements);
}

/// [`assert_same_as_plain`] の語を指定する版。
fn assert_words_same_as_plain(label: &str, names: &[&str], statements: &[&str]) {
    let control = script(PLAIN, &format!("sql4609-{label}-plain"), statements);
    let mut bad = Vec::new();
    for (sql, got) in statements.iter().zip(&control) {
        if is_error(got) {
            bad.push(format!("control: {sql} => {got}"));
        }
    }
    for &name in names {
        let got = script(name, &format!("sql4609-{label}-{name}"), statements);
        for ((sql, got), want) in statements.iter().zip(&got).zip(&control) {
            if got != want {
                bad.push(format!("{name}: {sql} => {got} (plain: {want})"));
            }
        }
    }
    assert!(bad.is_empty(), "{label}: {bad:#?}");
}

const TABLE: [&str; 2] = [
    "CREATE TABLE c (id BIGINT PRIMARY KEY, {n} TEXT)",
    "INSERT INTO c (id, {n}) VALUES (1, 'x'), (2, 'y') USING OPERATION_ID 'o1'",
];

fn with_table(rest: &[&'static str]) -> Vec<&'static str> {
    TABLE.iter().chain(rest).copied().collect()
}

#[test]
fn columns_in_reads() {
    assert_same_as_plain(
        "reads",
        &with_table(&[
            "SELECT {n} FROM c",
            "SELECT c.{raw} FROM c",
            "SELECT {n} AS {n} FROM c WHERE {n} = 'x' ORDER BY {n}",
            "SELECT upper({n}) FROM c WHERE {n} IN ('x') AND {n} IS NOT NULL",
            "SELECT {n} FROM c WHERE {n} LIKE 'x%'",
            "SELECT {n} FROM c WHERE {n} IS DISTINCT FROM 'x'",
            "SELECT id FROM c WHERE 'x' IS DISTINCT FROM {n}",
            "SELECT {n} FROM c WHERE NOT ({n} = 'x' OR {n} IS NULL)",
            "SELECT count({n}) FROM c GROUP BY {n}",
            "SELECT {n}, count(*) FROM c GROUP BY {n} HAVING count(*) > 0 ORDER BY {n}",
            "SELECT DISTINCT {n} FROM c",
            "SELECT DISTINCT ON ({n}) {n} FROM c ORDER BY {n}",
            "SELECT id FROM c WHERE id IN (SELECT id FROM c WHERE {n} = 'x')",
            "SELECT id FROM c WHERE {n} = (SELECT max({n}) FROM c)",
            "SELECT id FROM c a WHERE EXISTS (SELECT 1 FROM c b WHERE b.id = a.id AND b.{raw} = 'x')",
            "SELECT {n} || 'y' FROM c",
            "SELECT CASE WHEN {n} = 'x' THEN {n} ELSE {n} END FROM c",
            "SELECT substring({n} FROM 1 FOR 1) FROM c",
            "EXPLAIN SELECT {n} FROM c WHERE {n} = 'x'",
            "SELECT {n} FROM c ORDER BY {n} LIMIT 1 FOR UPDATE",
            "SELECT {raw}.id FROM c AS {n}",
            "SELECT {raw}.id FROM c {n} WHERE {raw}.id = 1",
        ]),
    );
}

/// 集合演算の枝（集計・括弧付き・`WHERE`・`DISTINCT ON`）は切り出したトークン列から読む。
#[test]
fn columns_in_set_operation_branches() {
    assert_same_as_plain(
        "setop",
        &with_table(&[
            "SELECT {n} FROM c UNION SELECT {n} FROM c",
            "SELECT max({n}) FROM c UNION ALL SELECT max({n}) FROM c",
            "SELECT max({n}) FROM c EXCEPT SELECT min({n}) FROM c",
            "SELECT count(*) FROM c WHERE {n} = 'x' UNION ALL SELECT count(*) FROM c WHERE {n} = 'z'",
            "(SELECT {n} FROM c ORDER BY {n} DESC LIMIT 1) UNION ALL SELECT {n} FROM c",
            "SELECT {n} FROM c WHERE {n} = 'x' UNION ALL (SELECT max({n}) FROM c)",
            "SELECT DISTINCT ON ({n}) {n} FROM c UNION ALL SELECT {n} FROM c",
            "SELECT {n}, count(*) FROM c GROUP BY {n} INTERSECT SELECT {n}, count(*) FROM c GROUP BY {n}",
        ]),
    );
}

/// JOIN・ウィンドウ・集合返却関数・派生表・LATERAL の各句。列を探す走査がどれも引用付きの語を列と認めることを見る。
const SHAPES: &[&str] = &[
    "CREATE TABLE d (k BIGINT PRIMARY KEY, x TEXT)",
    "INSERT INTO d (k, x) VALUES (1, 'x'), (2, 'z') USING OPERATION_ID 'o2'",
    // JOIN
    "SELECT a.{raw} FROM c a JOIN c b ON a.{raw} = b.{raw}",
    "SELECT {n} FROM c a JOIN d ON a.id = d.k WHERE {n} = 'x'",
    "SELECT a.id FROM c a JOIN c b ON a.id = b.id WHERE a.{raw} = 'x'",
    "SELECT a.id FROM c a JOIN c b USING ({n})",
    "SELECT {n}, count(*) FROM c a JOIN d ON a.id = d.k GROUP BY {n}",
    "SELECT {raw}.id FROM c AS {n} JOIN d ON {raw}.id = d.k",
    // ウィンドウ
    "SELECT row_number() OVER (ORDER BY {n}), {n} FROM c",
    "SELECT count(*) OVER (PARTITION BY {n}), id FROM c",
    "SELECT id, row_number() OVER {n} FROM c WINDOW {n} AS (ORDER BY id) LIMIT 10",
    "SELECT id, sum(id) OVER ({n} ORDER BY id) FROM c WINDOW {n} AS (PARTITION BY id) LIMIT 10",
    "SELECT id, rank() OVER w FROM c WINDOW w AS (ORDER BY {n}) LIMIT 10",
    "SELECT a.id, row_number() OVER (ORDER BY a.{raw}) FROM c a JOIN d ON a.id = d.k",
    "SELECT a.id, row_number() OVER (ORDER BY {n}) FROM c a JOIN d ON a.id = d.k",
    "SELECT a.id, row_number() OVER (ORDER BY d.k) AS {n} FROM c a JOIN d ON a.id = d.k",
    "SELECT a.id, row_number() OVER {n} AS z FROM c a JOIN d ON a.id = d.k WINDOW {n} AS (ORDER BY a.id)",
    // 選択リストの集合返却関数
    "CREATE TABLE ar (id BIGINT PRIMARY KEY, {n} TEXT, arr BIGINT[])",
    "INSERT INTO ar (id, {n}, arr) VALUES (1, 'x', ARRAY[7, 8]), (2, 'y', ARRAY[9]) USING OPERATION_ID 'o3'",
    "SELECT {n}, unnest(arr) FROM ar ORDER BY id",
    "SELECT id, unnest(arr) AS {n} FROM ar ORDER BY id",
    "SELECT {n}, unnest(arr) AS g FROM ar WHERE {n} = 'x' ORDER BY {n}",
    "SELECT q.{raw} FROM (SELECT {n}, unnest(arr) AS g FROM ar) q",
    "CREATE VIEW {n} AS SELECT id, {n} FROM c",
    "SELECT {n} FROM {n}",
    // 派生表・LATERAL・CTE
    "SELECT {n} FROM (SELECT {n} FROM c) AS d",
    "SELECT {raw}.id FROM (SELECT id FROM c) AS {n}",
    "SELECT q.{raw} FROM (SELECT a.{raw} FROM c a JOIN d ON a.id = d.k) q",
    "SELECT q.{raw} FROM (SELECT a.id AS {n} FROM c a JOIN d ON a.id = d.k) q",
    "SELECT c.id, l.x FROM c JOIN LATERAL (SELECT x FROM d y WHERE y.x = c.{raw} ORDER BY y.x LIMIT 1) l ON true ORDER BY c.id",
    "SELECT d.k, l.{raw} FROM d LEFT JOIN LATERAL (SELECT {n} FROM c y WHERE y.{raw} = d.x ORDER BY y.{raw} LIMIT 1) l ON true ORDER BY d.k",
    "WITH w AS (SELECT {n} FROM c) SELECT {n} FROM w",
    "WITH {n} AS (SELECT id FROM c) SELECT id FROM {n}",
    "WITH w ({n}) AS (SELECT id FROM c) SELECT {n} FROM w",
    "WITH w AS MATERIALIZED (SELECT max({n}) AS {n} FROM c) SELECT {n} FROM w",
];

#[test]
fn columns_in_joins_windows_srfs_and_derived_tables() {
    assert_same_as_plain("shapes", &with_table(SHAPES));
}

/// `"default"` は [`SHAPES`]・[`ARRAYS`] のすべての文で普通の名前と同じ結果になる（Issue #4620。列を `Ident` の
/// 字句だけで探す走査に引用の印が残ると、`unnest("default")` などを拒否する）。
#[test]
fn default_as_a_column_in_joins_windows_srfs_and_derived_tables() {
    assert_words_same_as_plain("shapes-default", &["default"], &with_table(SHAPES));
    assert_words_same_as_plain("arrays-default", &["default"], ARRAYS);
    assert_words_same_as_plain("frames-default", &["default"], FRAMES);
}

/// 引用の印を持つほかの語でも、受理する形は普通の名前と同じ結果になる。[`UNSUPPORTED`] の文は拒否する
/// （#4620 の前から同じ。受け皿は #4620）。
// tracked: #4620
#[test]
fn reserved_words_as_columns_in_joins_windows_srfs_and_derived_tables() {
    const WORDS: [&str; 10] = [
        "case",
        "null",
        "true",
        "false",
        "array",
        "current_date",
        "current_time",
        "current_timestamp",
        "localtime",
        "localtimestamp",
    ];
    let shapes: Vec<&str> = with_table(SHAPES)
        .into_iter()
        .filter(|sql| !UNSUPPORTED.iter().any(|head| sql.starts_with(head)))
        .collect();
    assert_eq!(shapes.len() + UNSUPPORTED.len(), TABLE.len() + SHAPES.len());
    assert_words_same_as_plain("shapes-reserved", &WORDS, &shapes);
    assert_words_same_as_plain("frames-reserved", &WORDS, FRAMES);
}

/// [`SHAPES`] のうち、`"default"` 以外の引用付きの予約語では拒否する語がある文の先頭。
const UNSUPPORTED: &[&str] = &[
    "SELECT a.id, row_number() OVER (ORDER BY {n}) FROM c a",
    "SELECT {n}, unnest(arr) FROM ar",
    "SELECT {n}, unnest(arr) AS g FROM ar WHERE",
    "SELECT q.{raw} FROM (SELECT {n}, unnest(arr)",
    "SELECT q.{raw} FROM (SELECT a.{raw}",
    "SELECT q.{raw} FROM (SELECT a.id AS {n}",
    "SELECT c.id, l.x FROM c JOIN LATERAL",
    "SELECT d.k, l.{raw} FROM d LEFT JOIN LATERAL",
];

/// 配列の列 `{n}` を `unnest`・`array_upper` の引数と、JOIN の式・窓の隣に置く形。
const ARRAYS: &[&str] = &[
    "CREATE TABLE ar (id BIGINT PRIMARY KEY, {n} BIGINT[])",
    "INSERT INTO ar (id, {n}) VALUES (1, ARRAY[7, 8]), (2, ARRAY[9]) USING OPERATION_ID 'a1'",
    "CREATE TABLE u (k BIGINT PRIMARY KEY)",
    "INSERT INTO u (k) VALUES (1) USING OPERATION_ID 'a2'",
    "SELECT ar.id, x.v FROM ar, unnest({n}) AS x(v)",
    "SELECT ar.id, x.v FROM ar LEFT JOIN LATERAL unnest({n}) AS x(v) ON true",
    "SELECT ar.id, g.i FROM ar, LATERAL generate_series(1, array_upper({n}, 1)) AS g(i)",
    "SELECT id, unnest({n}) FROM ar",
    "SELECT {n}, unnest({n}) AS v FROM ar",
    "SELECT {n}, rank() OVER (ORDER BY ar.id) FROM ar JOIN u ON ar.id = u.k",
    "SELECT {n}, ar.id = 1 FROM ar JOIN u ON ar.id = u.k",
    "SELECT {n}, current_schema() FROM ar JOIN u ON ar.id = u.k",
    "SELECT x.v FROM (SELECT unnest({n}) AS v FROM ar) x",
];

/// `{n}` の直後にフレーム句が続く窓。
const FRAMES: &[&str] = &[
    "CREATE TABLE gw (id BIGINT PRIMARY KEY, {n} BIGINT)",
    "INSERT INTO gw (id, {n}) VALUES (1, 5), (2, 6), (3, 6) USING OPERATION_ID 'f1'",
    "SELECT id, sum(id) OVER (ORDER BY {n} ROWS 1 PRECEDING) FROM gw",
    "SELECT id, sum(id) OVER (PARTITION BY {n} ORDER BY id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM gw",
];

/// 書き込みの各句（列・表・別名）。
#[test]
fn columns_tables_and_aliases_in_writes() {
    assert_same_as_plain(
        "writes",
        &with_table(&[
            "CREATE TABLE src (id BIGINT PRIMARY KEY, x TEXT)",
            "INSERT INTO src (id, x) VALUES (1, 'p'), (3, 'q') USING OPERATION_ID 'o2'",
            "UPDATE c SET {n} = 'x' WHERE {n} = 'x' RETURNING {n} USING OPERATION_ID 'w1'",
            "UPDATE c SET {n} = {n} || '' WHERE id = 1 RETURNING {n} USING OPERATION_ID 'w2'",
            "UPDATE c AS {n} SET {n} = 'x' WHERE {raw}.id = 1 USING OPERATION_ID 'w3'",
            "UPDATE c SET {n} = src.x FROM src WHERE c.id = src.id RETURNING c.{raw} USING OPERATION_ID 'w4'",
            "INSERT INTO c (id, {n}) VALUES (1, 'x') ON CONFLICT (id) DO UPDATE SET {n} = EXCLUDED.{raw} USING OPERATION_ID 'w5'",
            "INSERT INTO c (id, {n}) SELECT 4, {n} FROM c WHERE id = 1 USING OPERATION_ID 'w6'",
            "INSERT INTO c (id, {n}) VALUES (5, 'five') RETURNING {n} USING OPERATION_ID 'w7'",
            "MERGE INTO c USING src ON c.id = src.id WHEN MATCHED THEN UPDATE SET {n} = src.x USING OPERATION_ID 'w8'",
            "MERGE INTO c AS {n} USING src ON {raw}.id = src.id WHEN MATCHED THEN UPDATE SET {n} = src.x USING OPERATION_ID 'w9'",
            "MERGE INTO c USING src AS {n} ON c.id = {raw}.id WHEN NOT MATCHED THEN INSERT (id, {n}) VALUES ({raw}.id, {raw}.x) USING OPERATION_ID 'w10'",
            "DELETE FROM c WHERE {n} = 'x' AND id = 4 RETURNING {n} USING OPERATION_ID 'w11'",
            "DELETE FROM c {n} WHERE {raw}.id = 5 USING OPERATION_ID 'w12'",
            "SELECT id, {n} FROM c ORDER BY id",
            "WITH g AS (DELETE FROM c WHERE {n} = 'none' RETURNING {n}) SELECT {n} FROM g USING OPERATION_ID 'w13'",
            "CREATE TABLE ct AS SELECT {n} FROM c USING OPERATION_ID 'w14'",
            "SELECT {n} FROM ct ORDER BY {n}",
            // 表名
            "CREATE TABLE {n} (id BIGINT PRIMARY KEY, x TEXT)",
            "INSERT INTO {n} (id, x) VALUES (1, 'a'), (3, 'b'), (9, 'c') USING OPERATION_ID 't1'",
            "UPDATE {n} AS u SET x = 'z' WHERE u.id = 9 USING OPERATION_ID 't2'",
            "UPDATE {n} SET x = src.x FROM src WHERE {raw}.id = src.id USING OPERATION_ID 't3'",
            "MERGE INTO {n} AS u USING src AS x ON u.id = x.id WHEN MATCHED THEN UPDATE SET x = x.x USING OPERATION_ID 't4'",
            "MERGE INTO src USING {n} ON src.id = {raw}.id WHEN MATCHED THEN UPDATE SET x = {raw}.x USING OPERATION_ID 't5'",
            "SELECT id, x FROM {n} ORDER BY id",
            "DELETE FROM {n} u WHERE u.id = 9 USING OPERATION_ID 't6'",
            "DELETE FROM {n} USING src WHERE {raw}.id = src.id AND src.id = 3 USING OPERATION_ID 't7'",
            "DELETE FROM src {n} USING c WHERE {raw}.id = c.id AND c.id = 2 USING OPERATION_ID 't8'",
            "SELECT {raw}.x FROM {n}",
            "TRUNCATE TABLE {n} USING OPERATION_ID 't9'",
        ]),
    );
}

/// `search_path` が `s` のとき、対象の名前によらず元の表は `s.src` に解決される。
#[test]
fn sources_resolve_through_the_search_path() {
    assert_same_as_plain(
        "path",
        &[
            "CREATE TABLE src (id BIGINT PRIMARY KEY, x TEXT)",
            "INSERT INTO src (id, x) VALUES (1, 'public') USING OPERATION_ID 'p1'",
            "CREATE SCHEMA s",
            "SET search_path TO s, public",
            "CREATE TABLE src (id BIGINT PRIMARY KEY, x TEXT)",
            "INSERT INTO src (id, x) VALUES (1, 'schema') USING OPERATION_ID 'p2'",
            "CREATE TABLE {n} (id BIGINT PRIMARY KEY, x TEXT)",
            "INSERT INTO {n} (id, x) VALUES (1, 'a') USING OPERATION_ID 'p3'",
            "MERGE INTO {n} AS u USING src AS x ON u.id = x.id WHEN MATCHED THEN UPDATE SET x = x.x USING OPERATION_ID 'p4'",
            "SELECT x FROM {n}",
            "UPDATE {n} SET x = 'b' WHERE id = 1 USING OPERATION_ID 'p5'",
            "MERGE INTO s.{raw} AS u USING src AS x ON u.id = x.id WHEN MATCHED THEN UPDATE SET x = x.x USING OPERATION_ID 'p6'",
            "SELECT x FROM {n}",
            "DELETE FROM {n} USING src WHERE {raw}.id = src.id AND src.x = 'public' USING OPERATION_ID 'p7'",
            "SELECT count(*) FROM {n}",
            "CREATE TYPE {n} AS ENUM ('a')",
            "CREATE TABLE ty (v {n})",
            "SET search_path TO public",
            "SELECT x FROM s.{raw}",
            "CREATE TEMP TABLE {n} (id BIGINT PRIMARY KEY, x TEXT)",
            "INSERT INTO {n} (id, x) VALUES (1, 'tmp')",
            "SELECT x FROM {n}",
        ],
    );
}

#[test]
fn definitions_and_ddl_names() {
    assert_same_as_plain(
        "ddl",
        &with_table(&[
            "CREATE VIEW v2 AS SELECT id, {n} FROM c WHERE {n} = 'x'",
            "SELECT id, {n} FROM v2",
            "CREATE VIEW v3 ({n}) AS SELECT id FROM c",
            "SELECT {n} FROM v3",
            "CREATE MATERIALIZED VIEW mv AS SELECT {n} FROM c",
            "SELECT {n} FROM mv ORDER BY {n}",
            "CREATE INDEX ixc ON c ({n})",
            "CREATE INDEX ixp ON c (id) WHERE {n} = 'x'",
            "CREATE INDEX ixe ON c (lower({n}))",
            "ALTER TABLE c ADD CHECK ({n} IS NOT NULL)",
            "CREATE POLICY pol ON c USING ({n} <> 'hidden')",
            "SELECT {n} FROM c",
            "CREATE TABLE g (id BIGINT PRIMARY KEY, {n} TEXT, t TEXT GENERATED ALWAYS AS (upper({n})) STORED)",
            "INSERT INTO g (id, {n}) VALUES (1, 'ab') USING OPERATION_ID 'd1'",
            "SELECT t FROM g",
            "ALTER TABLE g RENAME COLUMN {n} TO renamed",
            "ALTER TABLE g RENAME COLUMN renamed TO {n}",
            "SELECT {n} FROM g",
            "CREATE TABLE ck (id BIGINT PRIMARY KEY, {n} TEXT CHECK ({n} <> ''))",
            "INSERT INTO ck (id, {n}) VALUES (1, 'ok') USING OPERATION_ID 'd2'",
            "CREATE TABLE fk (id BIGINT PRIMARY KEY, {n} BIGINT REFERENCES c (id))",
            "CREATE TABLE uq (id BIGINT PRIMARY KEY, {n} TEXT, UNIQUE ({n}))",
            "INSERT INTO uq (id, {n}) VALUES (1, 'a') ON CONFLICT ({n}) DO NOTHING USING OPERATION_ID 'd3'",
            "CREATE TABLE {n} (n INTEGER, m TEXT)",
            "SELECT count(*) FROM {n}",
            "ALTER TABLE {n} ADD COLUMN k TEXT",
            "CREATE INDEX ixm ON {n} (m)",
            "ALTER TABLE {n} RENAME TO other",
            "ALTER TABLE other RENAME TO {n}",
            "DROP TABLE {n}",
            "CREATE INDEX {n} ON c (id)",
            "DROP INDEX {n}",
            "ALTER TABLE c ADD CONSTRAINT {n} CHECK (id > 0)",
            "ALTER TABLE c DROP CONSTRAINT {n}",
            "CREATE SEQUENCE {n}",
            "SELECT nextval('{raw}')",
            "DROP SEQUENCE {n}",
            "CREATE SCHEMA {n}",
            "SET search_path TO {n}, public",
            "CREATE TABLE in_named (n INTEGER)",
            "SELECT current_schema()",
            "SET search_path TO public",
            "DROP SCHEMA {n} CASCADE",
        ]),
    );
}

/// `CREATE SCHEMA` の要素は、名前によらず新しい SCHEMA に作られる。
#[test]
fn schema_elements_are_created_in_the_new_schema() {
    assert_same_as_plain(
        "schema-elements",
        &[
            "CREATE SCHEMA s CREATE TABLE {n} (n INTEGER) CREATE VIEW v AS SELECT n FROM {n}",
            "INSERT INTO s.{raw} (n) VALUES (7) USING OPERATION_ID 'e1'",
            "SELECT n FROM s.{raw}",
            "SELECT n FROM s.v",
            "CREATE TABLE {n} (n INTEGER)",
        ],
    );
}

#[test]
fn transactions_cursors_and_savepoints() {
    assert_same_as_plain(
        "txn",
        &with_table(&[
            "BEGIN",
            "SAVEPOINT {n}",
            "ROLLBACK TO SAVEPOINT {n}",
            "RELEASE SAVEPOINT {n}",
            "DECLARE {n} CURSOR FOR SELECT {n} FROM c WHERE {n} IS NOT NULL",
            "FETCH 1 FROM {n}",
            "FETCH {n}",
            "CLOSE {n}",
            "COMMIT",
            "BEGIN",
            "CREATE TABLE {n} (n INTEGER)",
            "INSERT INTO {n} (n) VALUES (1) USING OPERATION_ID 'x1'",
            "SELECT n FROM {n}",
            "COMMIT",
        ]),
    );
}

#[test]
fn routines_and_triggers() {
    assert_same_as_plain(
        "routines",
        &with_table(&[
            "CREATE FUNCTION f() RETURNS TEXT LANGUAGE plpgsql AS $$ DECLARE v text; BEGIN SELECT {n} INTO v FROM c WHERE {n} = 'x'; RETURN v; END $$",
            "SELECT f()",
            "CREATE FUNCTION f2() RETURNS BIGINT LANGUAGE plpgsql AS $$ DECLARE v bigint; BEGIN UPDATE c SET {n} = 'x' WHERE id = 1; SELECT count(*) INTO v FROM c WHERE {n} = 'x'; RETURN v; END $$",
            "CREATE FUNCTION f3() RETURNS BIGINT LANGUAGE sql AS $$ SELECT count(*) FROM c WHERE {n} = 'x' $$",
            "SELECT f3()",
            "CREATE FUNCTION h({n} INTEGER) RETURNS INTEGER AS {n} + 1",
            "SELECT h(1)",
            "CREATE FUNCTION {n}(a INTEGER) RETURNS INTEGER AS a",
            "SELECT {n}(1)",
            "SELECT {n}(1) FROM c",
            "DROP FUNCTION {n}",
            "CREATE FUNCTION tg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.{raw} := upper(NEW.{raw}); RETURN NEW; END $$",
            "CREATE SCHEMA s",
            "CREATE TABLE s.t (id BIGINT PRIMARY KEY, {n} TEXT)",
            "CREATE TRIGGER {n} BEFORE INSERT ON s.t FOR EACH ROW WHEN (NEW.{raw} = 'up') EXECUTE FUNCTION tg()",
            "INSERT INTO s.t (id, {n}) VALUES (6, 'up'), (7, 'keep') USING OPERATION_ID 'tg1'",
            "SELECT id, {n} FROM s.t ORDER BY id",
            "DO $$ BEGIN DELETE FROM c WHERE {n} = 'x'; END $$",
            "SELECT id, {n} FROM c ORDER BY id",
        ]),
    );
}

/// 列権限の記録と検査は、引用付きの列名を普通の列名と同じに扱う。
// intentional: docs/design/role-privilege-model.md
#[test]
fn column_privileges_follow_the_quoted_name() {
    let codes = |name: &str| -> Vec<String> {
        let (core, _g) = new_core(&format!("sql4609-privileges-{name}"));
        let q = format!("\"{name}\"");
        let mut op = session_for("alice");
        for sql in TABLE
            .iter()
            .chain(&["CREATE ROLE adm", "CREATE ROLE member"])
        {
            ok(&core, &mut op, &sql.replace("{n}", &q));
        }
        let role = |id: u64, sql: &str| -> String {
            // 付与は DDL 権限のある接続で、読み書きはロールの権限だけの接続で行う。
            let mut s = if id == 1 {
                session_for("alice")
            } else {
                SessionState::default()
            };
            assert!(s.bind_resolution_tenant("alice"));
            s.bind_role_ids(id, id);
            let got = core.execute_sql_in_session(&ctx("alice"), &mut s, &sql.replace("{n}", &q));
            got.map_or_else(|e| e.wire_code().to_string(), |_| "ok".to_string())
        };
        [
            (2, "SELECT {n} FROM c"),
            (1, "GRANT SELECT ({n}), UPDATE ({n}) ON c TO member"),
            (2, "SELECT {n} FROM c"),
            (2, "SELECT id FROM c"),
            (
                2,
                "UPDATE c SET {n} = 'z' WHERE {n} = 'x' USING OPERATION_ID 'g1'",
            ),
            (1, "REVOKE SELECT ({n}) ON c FROM member"),
            (2, "SELECT {n} FROM c"),
        ]
        .into_iter()
        .map(|(id, sql)| role(id, sql))
        .collect()
    };
    for name in std::iter::once(PLAIN).chain(NAMES).chain(TIME_NAMES) {
        assert_eq!(
            codes(name),
            ["42501", "ok", "ok", "42501", "ok", "ok", "42501"],
            "{name}"
        );
    }
}

/// PL/pgSQL の変数と列が同じ名前なら曖昧（`42702`）になり、黙って変数を書き込まない。
// intentional: docs/design/plpgsql-subset.md
#[test]
fn variables_with_the_name_of_a_column_are_ambiguous() {
    const WORLD: [&str; 6] = [
        "CREATE TABLE c (id BIGINT PRIMARY KEY, {n} TEXT, name TEXT, t TEXT)",
        "INSERT INTO c (id, {n}, name, t) VALUES (1, 'col', 'a', 'old') USING OPERATION_ID 'r1'",
        "DO $$ DECLARE name text := 'var'; BEGIN UPDATE c SET t = name WHERE id = 1; END $$",
        "DO $$ DECLARE {n} text := 'var'; BEGIN UPDATE c SET t = {n} WHERE id = 1; END $$",
        "SELECT t FROM c",
        "SELECT {n} FROM {n}",
    ];
    for name in std::iter::once(PLAIN).chain(NAMES).chain(TIME_NAMES) {
        let got = script(name, &format!("sql4609-ambiguous-{name}"), &WORLD);
        assert!(!got.iter().take(2).any(|g| is_error(g)), "{name}: {got:?}");
        let codes: Vec<&str> = got.iter().skip(2).filter_map(|g| g.get(..5)).collect();
        assert_eq!(codes, ["42702", "42702", "rows ", "42P01"], "{name}");
        assert_eq!(
            got.get(4).map(String::as_str),
            Some(r#"rows [[Text("old")]]"#)
        );
    }
}

/// 予約ロール名は引用しても使えない（以前からの制限）。`current_catalog` は予約ロール名ではない。
// tracked: #3534
#[test]
fn role_names() {
    for name in std::iter::once(PLAIN).chain(NAMES) {
        let (core, _g) = new_core(&format!("sql4609-roles-{name}"));
        // ロール ID は作成順の 1 始まり（`adm`=1・`member`=2）。`None` はロールを束縛しない接続。
        let run = |id: Option<u64>, sql: &str| -> String {
            let mut s = session_for("alice");
            if let Some(id) = id {
                s.bind_role_ids(id, id);
            }
            let sql = sql.replace("{n}", &format!("\"{name}\""));
            let got = core.execute_sql_in_session(&ctx("alice"), &mut s, &sql);
            got.map_or_else(|e| e.wire_code().to_string(), |_| "ok".to_string())
        };
        assert_eq!(run(None, "CREATE ROLE adm"), "ok");
        assert_eq!(run(None, "CREATE ROLE member"), "ok");
        let reserved = !matches!(name, PLAIN | "current_catalog");
        let want = if reserved { "42601" } else { "ok" };
        assert_eq!(run(None, "CREATE ROLE {n}"), want, "{name}");
        if !reserved {
            for (id, sql) in [
                (Some(1), "GRANT {n} TO member"),
                (Some(2), "SET ROLE {n}"),
                (None, "ALTER ROLE {n} RENAME TO renamed_role"),
                (None, "DROP ROLE renamed_role"),
            ] {
                assert_eq!(run(id, sql), "ok", "{name}: {sql}");
            }
        }
    }
}

/// 名前に使った定義を DDL として書き出し、別の DB へ流し込んで同じ定義に戻せる。
#[test]
fn exported_ddl_restores_the_same_definitions() {
    use engine::catalog::ddl_export::SchemaDdlScope;
    let export = |core: &EngineCore| -> Vec<String> {
        let mut out = Vec::new();
        core.export_schema_ddl(&SchemaDdlScope::shared_and_tenant("alice"), |st| {
            out.push(st.sql.to_string());
            Ok::<(), ()>(())
        })
        .expect("export");
        out
    };
    for name in std::iter::once(PLAIN).chain(NAMES).chain(TIME_NAMES) {
        let q = format!("\"{name}\"");
        let (core, _g) = new_core(&format!("sql4609-export-{name}"));
        let mut s = session_for("alice");
        for template in [
            "CREATE TABLE {n} (id BIGINT PRIMARY KEY, {n} TEXT CHECK ({n} <> 'x'), b BOOLEAN, \
             g TEXT GENERATED ALWAYS AS (upper({n})) STORED, CHECK ({n} IN ('a', 'b')))",
            "CREATE INDEX ie ON {n} (lower({n}))",
            "CREATE INDEX ip ON {n} (id) WHERE {n} = 'a'",
            "CREATE POLICY pol ON {n} USING ({n} <> 'z')",
            "CREATE VIEW v1 AS SELECT id, {n} FROM {n} WHERE {n} = 'a'",
            "CREATE VIEW v2 AS SELECT {n}, count(*) AS k FROM {n} GROUP BY {n}",
            "CREATE VIEW v3 AS SELECT CASE WHEN id = 1 THEN 'q' ELSE {n} END FROM {n}",
            "CREATE MATERIALIZED VIEW m1 AS SELECT {n} FROM {n} WHERE {n} <> 'b'",
            "CREATE FUNCTION fs() RETURNS TEXT LANGUAGE sql AS $$ SELECT max({n}) FROM {n} $$",
            "CREATE FUNCTION fp() RETURNS TEXT LANGUAGE plpgsql AS \
             $$ DECLARE v text; BEGIN SELECT max({n}) INTO v FROM {n}; RETURN v; END $$",
        ] {
            ok(&core, &mut s, &template.replace("{n}", &q));
        }
        let first = export(&core);
        let (restored, _g2) = new_core(&format!("sql4609-import-{name}"));
        let mut replay =
            crate::dump_replay::DumpReplay::new(&restored, ctx("alice"), session_for("alice"));
        for sql in &first {
            replay.apply(sql);
        }
        let mut s2 = replay.finish();
        assert_eq!(export(&restored), first, "{name}");
        for (core, s) in [(&core, &mut s), (&restored, &mut s2)] {
            let insert =
                format!("INSERT INTO {q} (id, {q}) VALUES (1, 'a') USING OPERATION_ID 'x'");
            ok(core, s, &insert);
            assert_eq!(
                verdict(&core.execute_sql_in_session(
                    &ctx("alice"),
                    s,
                    &format!("SELECT id, {q} FROM v1")
                )),
                "rows [[SignedInteger(1), Text(\"a\")]]",
                "{name}"
            );
            for call in ["SELECT fs()", "SELECT fp()"] {
                assert_eq!(
                    verdict(&core.execute_sql_in_session(&ctx("alice"), s, call)),
                    "rows [[Text(\"a\")]]",
                    "{name}: {call}"
                );
            }
        }
    }
}

fn ok(core: &EngineCore, s: &mut SessionState, sql: &str) {
    if let Err(e) = core.execute_sql_in_session(&ctx("alice"), s, sql) {
        panic!("{sql}: {}|{e}", e.wire_code());
    }
}

/// 拡張クエリの `$n` の型推論・束縛も、引用付きの名前を普通の名前と同じに扱う。
#[test]
fn quoted_identity_words_infer_parameters_like_ordinary_names() {
    const WITH_PARAM: &[&str] = &[
        "INSERT INTO c (id, {n}) VALUES (2, $1) USING OPERATION_ID 'p1'",
        "SELECT id FROM c WHERE {n} = $1",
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
            ok(&core, &mut s, &sql.replace("{n}", &q));
        }
        WITH_PARAM
            .iter()
            .map(|template| {
                let sql = template.replace("{n}", &q);
                let result = core
                    .parse_sql_prepared(&sql)
                    .and_then(|p| core.bind_prepared(&p, &[Some(b"x".to_vec())]))
                    .and_then(|p| core.execute_parsed_in_session(&ctx("alice"), &mut s, &p));
                format!("{template} => {}", normalize(name, &verdict(&result)))
            })
            .collect()
    };
    let control = run_all(PLAIN);
    assert!(control.iter().all(|l| !l.contains("|")), "{control:#?}");
    for name in NAMES.into_iter().chain(TIME_NAMES) {
        assert_eq!(run_all(name), control, "{name}");
    }
}

/// SQL 標準形の本体は引用符を保って保存され、どの経路で作っても同じ列・表を読む。
#[test]
fn standard_function_bodies_read_the_quoted_names() {
    let statements = [
        "CREATE FUNCTION f1() RETURNS TEXT LANGUAGE sql BEGIN ATOMIC SELECT max({n}) FROM c; END",
        "CREATE FUNCTION f2() RETURNS TEXT LANGUAGE sql BEGIN ATOMIC SELECT {n} FROM c WHERE {n} = 'y'; END",
        "CREATE FUNCTION f4() RETURNS TEXT LANGUAGE sql BEGIN ATOMIC SELECT max(x) FROM {n}; END",
        "CREATE FUNCTION f5() RETURNS TEXT LANGUAGE sql BEGIN ATOMIC SELECT max(x) AS {n} FROM {n}; END",
        "CREATE FUNCTION f6() RETURNS TEXT LANGUAGE sql BEGIN ATOMIC \
         UPDATE c SET {n} = 'w' WHERE {n} = 'x'; SELECT max({n}) FROM c; END",
        "CREATE OR REPLACE FUNCTION f7() RETURNS TEXT LANGUAGE sql BEGIN ATOMIC \
         SELECT CASE WHEN {n} = 'y' THEN {n} ELSE 'z' END FROM c WHERE id = 2; END",
        "CREATE FUNCTION f8({n} TEXT) RETURNS TEXT AS upper({n})",
    ];
    for route in ["autocommit", "transaction", "extended"] {
        let mut plain: Option<Vec<String>> = None;
        for name in std::iter::once(PLAIN).chain(NAMES).chain(TIME_NAMES) {
            let q = format!("\"{name}\"");
            let (core, _g) = new_core(&format!("sql4609-standard-{route}-{name}"));
            let mut s = session_for("alice");
            for sql in [
                "CREATE TABLE c (id BIGINT PRIMARY KEY, {n} TEXT)",
                "INSERT INTO c (id, {n}) VALUES (1, 'x'), (2, 'y') USING OPERATION_ID 'o1'",
                "CREATE TABLE {n} (id BIGINT PRIMARY KEY, x TEXT)",
                "INSERT INTO {n} (id, x) VALUES (1, 'tbl') USING OPERATION_ID 'o2'",
            ] {
                ok(&core, &mut s, &sql.replace("{n}", &q));
            }
            let mut got = Vec::new();
            for sql in statements {
                let sql = sql.replace("{n}", &q);
                let mut txn = core.new_session_transaction();
                let created = match route {
                    "autocommit" => {
                        verdict(&core.execute_sql_in_session(&ctx("alice"), &mut s, &sql))
                    }
                    "transaction" => {
                        tx_ok(&core, &mut s, &mut txn, "BEGIN");
                        let out = verdict(&tx_as(&core, "alice", &mut s, &mut txn, &sql));
                        tx_ok(&core, &mut s, &mut txn, "COMMIT");
                        out
                    }
                    _ => verdict(&wire_ext(&core, "alice", &mut s, &mut txn, &sql)),
                };
                assert!(!is_error(&created), "{route}: {sql}: {created}");
            }
            for call in ["f1()", "f2()", "f4()", "f5()", "f6()", "f7()", "f8('a')"] {
                let out = verdict(&core.execute_sql_in_session(
                    &ctx("alice"),
                    &mut s,
                    &format!("SELECT {call}"),
                ));
                assert!(!is_error(&out), "{route} {name}: {call}: {out}");
                got.push(out);
            }
            // 標準形の関数の書き出しは、名前によらず未対応。
            let scope = engine::catalog::ddl_export::SchemaDdlScope::shared_and_tenant("alice");
            assert!(core
                .export_schema_ddl(&scope, |_| Ok::<(), ()>(()))
                .is_err());
            assert_eq!(
                plain.get_or_insert_with(|| got.clone()),
                &got,
                "{route}: {name}"
            );
        }
    }
}
