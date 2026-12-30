//! 名前が `true`・`false`・`null`・`default`・`array`（大小無視）の表・列などを含むダンプと復元（Issue #4620・
//! RECOVER-16 ポインタ）。引用付きの名前を書き、復元側が値や構文の語ではなく名前として読むことを、値と再ダンプの
//! 両方で確かめる。復元の `CREATE` が受理しない名前は、ダンプの時点で語を示して拒否する。

use super::dump_cli::{
    assert_redump_matches, code, dir_of, dump_args, read_text, run, s, stderr, Direct,
};
use super::dump_users_cli::{connect_as, exec_ok, query, spawn_server, write_store};
use crate::common;

/// 大小の違う綴りは別の名前。`zz` は対照。
const NAMES: [&str; 9] = [
    "null", "true", "false", "default", "array", "NULL", "True", "DEFAULT", "zz",
];

/// `{w}` は引用付きの名前、`{r}` は裸の名前（SCHEMA 修飾は引用なしでだけ書ける）、`{i}` は通し番号。
struct Case {
    /// 名前の組ごとに変わらない準備。
    setup: &'static [&'static str],
    /// 名前ごとの文。
    each: &'static [&'static str],
    /// 名前ごとの問い合わせと行数。
    checks: &'static [(&'static str, usize)],
}

const CASES: &[Case] = &[
    // 表・列・制約・索引・生成列・外部キー・ポリシー・関数の本体。
    Case {
        setup: &["CREATE SCHEMA app"],
        each: &[
            "CREATE TABLE {w} ({w} INTEGER PRIMARY KEY, z INTEGER)",
            "INSERT INTO {w} VALUES (7, 1), (8, NULL)",
            "CREATE TABLE t{i} (id BIGINT PRIMARY KEY, {w} INTEGER DEFAULT 9 REFERENCES {w} ({w}), z INTEGER, \
             g INTEGER GENERATED ALWAYS AS (coalesce({w}, 5)) STORED, \
             CONSTRAINT {w} CHECK ({w} IS NULL OR {w} > 6), UNIQUE (z, {w}))",
            "INSERT INTO t{i} (id, {w}, z) VALUES (1, 7, 3), (2, NULL, 4)",
            "CREATE INDEX x{i} ON t{i} ({w}, z) WHERE {w} > 1",
            "CREATE INDEX y{i} ON t{i} ((coalesce({w}, 0)))",
            "CREATE TABLE b{i} (id BIGINT PRIMARY KEY, {w} BOOLEAN DEFAULT TRUE, s TEXT, CHECK ({w} OR id > 1))",
            "INSERT INTO b{i} VALUES (1, true, 'null'), (2, false, '\\N'), (3, NULL, NULL)",
            "CREATE UNIQUE INDEX u{i} ON b{i} (s) WHERE {w}",
            "CREATE POLICY {w} ON b{i} FOR SELECT USING ({w} OR id > 0)",
            "CREATE TABLE app.t{i} (id BIGINT PRIMARY KEY, {w} INTEGER)",
            "CREATE INDEX {w} ON app.t{i} ({w})",
            "INSERT INTO app.t{i} VALUES (1, 4)",
            "CREATE VIEW v{i} AS SELECT coalesce({w}, z) AS c, z FROM t{i}",
            "CREATE VIEW vb{i} AS SELECT id FROM b{i} WHERE {w} OR false",
            "CREATE MATERIALIZED VIEW m{i} AS SELECT {w}, z FROM t{i} WHERE z = 3 OR false",
            "CREATE MATERIALIZED VIEW mb{i} AS SELECT id FROM b{i} WHERE {w} OR false",
            "CREATE MATERIALIZED VIEW mr{i} AS SELECT z FROM t{i} WHERE ({w}, z) = (7, 3)",
            "CREATE FUNCTION f{i}() RETURNS INTEGER LANGUAGE sql AS $q$ SELECT {w} FROM t{i} WHERE ({w}, z) = (7, 3) $q$",
        ],
        checks: &[
            ("SELECT {w}, z FROM {w} ORDER BY z", 2),
            ("SELECT id, {w}, z, g FROM t{i} ORDER BY id", 2),
            ("SELECT id, {w}, s FROM b{i} ORDER BY id", 3),
            ("SELECT id FROM b{i} WHERE {w}", 1),
            ("SELECT id, {w} FROM app.t{i}", 1),
            ("SELECT * FROM v{i} ORDER BY z", 2),
            ("SELECT * FROM vb{i}", 1),
            ("SELECT * FROM m{i}", 1),
            ("SELECT * FROM mb{i}", 1),
            ("SELECT * FROM mr{i}", 1),
            ("SELECT f{i}()", 1),
        ],
    },
    // 名前空間が表と同じ種類（1 つの DB に並べて作れない）。
    Case {
        setup: &[
            "CREATE TABLE p (id BIGINT PRIMARY KEY, a INTEGER)",
            "INSERT INTO p VALUES (1, 2)",
        ],
        each: &[
            "CREATE VIEW {w} ({w}) AS SELECT a FROM p",
            "CREATE SCHEMA {w}",
            "CREATE TABLE {r}.t (id BIGINT PRIMARY KEY, {w} INTEGER)",
            "INSERT INTO {r}.t VALUES (1, 6)",
            "CREATE VIEW {r}.v AS SELECT {w} FROM {r}.t",
        ],
        checks: &[
            ("SELECT {w} FROM {w}", 1),
            ("SELECT {w} FROM {r}.v", 1),
        ],
    },
    Case {
        setup: &[
            "CREATE TABLE p (id BIGINT PRIMARY KEY, a INTEGER)",
            "INSERT INTO p VALUES (1, 2)",
        ],
        each: &["CREATE MATERIALIZED VIEW {w} ({w}) AS SELECT a FROM p"],
        checks: &[("SELECT {w} FROM {w}", 1)],
    },
    Case {
        setup: &[],
        each: &[
            "CREATE SEQUENCE {w} START WITH 5",
            "CREATE TABLE t{i} (id BIGINT PRIMARY KEY, a BIGINT DEFAULT nextval('{r}'), {w} SERIAL)",
            "INSERT INTO t{i} (id) VALUES (1), (2)",
        ],
        checks: &[("SELECT id, a, {w} FROM t{i} ORDER BY id", 2)],
    },
];

fn fill(template: &str, i: usize) -> String {
    let name = NAMES[i];
    template
        .replace("{w}", &format!("\"{name}\""))
        .replace("{r}", name)
        .replace("{i}", &i.to_string())
}

fn observe(db: &str, case: &Case) -> Vec<Vec<Vec<String>>> {
    let core = engine::core::EngineCore::open(db).expect("open db");
    let mut a = Direct::new(&core, "tenant-a");
    a.load_functions();
    let mut out = Vec::new();
    for i in 0..NAMES.len() {
        for (q, n) in case.checks {
            let rows = a.rows(&fill(q, i));
            assert_eq!(rows.len(), *n, "{}: {rows:?}", fill(q, i));
            out.push(rows);
        }
    }
    out
}

#[test]
fn names_spelled_like_literals_round_trip() {
    for case in CASES {
        let fx = common::TempFixtureDir::new("dump-word-names");
        let db = fx.db_path_str();
        {
            let core = engine::core::EngineCore::open(&db).expect("open db");
            let mut a = Direct::new(&core, "tenant-a");
            for sql in case.setup {
                a.exec(sql);
            }
            for i in 0..NAMES.len() {
                for sql in case.each {
                    a.exec(&fill(sql, i));
                }
            }
        }
        let before = observe(&db, case);
        let dir = dir_of(&db);
        for format in ["copy", "insert"] {
            let path = |n: &str| s(&dir.join(format!("{format}-{n}"))).to_string();
            let args = ["--tenant", "tenant-a", "--format", format];
            let (out, restored, again) = (path("a.sql"), path("r.redb"), path("again.sql"));
            let o = run(&dump_args(&db, &out, &args));
            assert_eq!(code(&o), Some(0), "{format} stderr: {}", stderr(&o));
            let o = run(&["dump-restore", "--from", &out, "--db", &restored]);
            assert_eq!(code(&o), Some(0), "{format} stderr: {}", stderr(&o));
            assert_eq!(observe(&restored, case), before, "{format}");
            let o = run(&dump_args(&restored, &again, &args));
            assert_eq!(code(&o), Some(0), "{format} stderr: {}", stderr(&o));
            assert_redump_matches(&read_text(&again), &read_text(&out));
        }
    }
}

/// 型・関数・ロールと、権限・所有者・既定権限の `RESTORE` の行。
#[test]
fn roles_and_privileges_on_names_spelled_like_literals_round_trip() {
    let fx = common::TempFixtureDir::new("dump-word-roles");
    let (users, db) = (fx.users_path_str(), fx.db_path_str());
    write_store(&users, &[("alice", "tenant-a"), ("bob", "tenant-a")]);
    let before = {
        let (g, addr) = spawn_server(&users, &db);
        let mut a = common::authenticate_to_ready_for_query(addr, "alice", "pw");
        exec_ok(&mut a, "CREATE ROLE member NOLOGIN");
        exec_ok(&mut a, "GRANT member TO bob");
        for (i, name) in NAMES.into_iter().enumerate() {
            // `array` は型の名前に、大小だけが違う関数名は 2 つ目に使えない。
            if name != "array" {
                exec_ok(&mut a, &fill("CREATE TYPE {w} AS ENUM ('null', 'b')", i));
                exec_ok(
                    &mut a,
                    &fill("CREATE TABLE e{i} (id BIGINT PRIMARY KEY, c {w})", i),
                );
                exec_ok(
                    &mut a,
                    &fill("INSERT INTO e{i} VALUES (1, 'null'), (2, NULL)", i),
                );
            }
            if name == name.to_ascii_lowercase() {
                let f = "CREATE FUNCTION {w}(x INTEGER) RETURNS INTEGER LANGUAGE sql AS $q$ SELECT x $q$";
                exec_ok(&mut a, &fill(f, i));
                exec_ok(
                    &mut a,
                    &fill("REVOKE EXECUTE ON FUNCTION {w} FROM PUBLIC", i),
                );
            }
            for sql in [
                "CREATE ROLE {w} NOLOGIN",
                "GRANT member TO {w}",
                "CREATE TABLE {w} (id BIGINT PRIMARY KEY, {w} INTEGER)",
                "GRANT INSERT ON {w} TO {w}",
                "GRANT SELECT ({w}), UPDATE ({w}) ON {w} TO {w}",
                "CREATE SCHEMA {w}",
                "GRANT USAGE ON SCHEMA {w} TO {w}",
                "CREATE TABLE o{i} (id BIGINT PRIMARY KEY)",
                "CREATE POLICY {w} ON o{i} FOR SELECT TO {w} USING (id > 0)",
                "ALTER TABLE o{i} OWNER TO {w}",
                "ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO {w}",
                "CREATE TABLE q{i} (id BIGINT PRIMARY KEY, {w} BOOLEAN)",
                "INSERT INTO q{i} VALUES (1, true), (2, false), (3, NULL)",
                "CREATE POLICY q ON q{i} FOR SELECT USING ({w} OR id > 9)",
                "ALTER TABLE q{i} ENABLE ROW LEVEL SECURITY",
                "GRANT SELECT ON q{i} TO member",
            ] {
                exec_ok(&mut a, &fill(sql, i));
            }
        }
        drop(a);
        let rows = visible_to_member(addr);
        drop(g);
        rows
    };
    let dir = dir_of(&db);
    let path = |n: &str| s(&dir.join(n)).to_string();
    let (out, restored, again) = (path("a.sql"), path("r.redb"), path("again.sql"));
    let o = run(&dump_args(&db, &out, &["--tenant", "tenant-a"]));
    assert_eq!(code(&o), Some(0), "stderr: {}", stderr(&o));
    let text = read_text(&out);
    for i in 0..NAMES.len() {
        for line in [
            "RESTORE OWNER TABLE \"o{i}\" TO {w}",
            "RESTORE ACL COLUMN {w} {w} TO {w}",
        ] {
            let line = fill(line, i);
            assert!(text.contains(&line), "{line} is missing");
        }
    }
    let o = run(&["dump-restore", "--from", &out, "--db", &restored]);
    assert_eq!(code(&o), Some(0), "stderr: {}", stderr(&o));
    let o = run(&dump_args(&restored, &again, &["--tenant", "tenant-a"]));
    assert_eq!(code(&o), Some(0), "stderr: {}", stderr(&o));
    assert_redump_matches(&read_text(&again), &text);
    let (g, addr) = spawn_server(&users, &restored);
    assert_eq!(visible_to_member(addr), before);
    drop(g);
}

/// 所有者でない利用者 `bob` がロール `member` で読む `q{i}`。ポリシーの列 `{w}` が真偽の定数に変わると、
/// 1 行のはずが全行か 0 行になる。
fn visible_to_member(addr: std::net::SocketAddr) -> Vec<Vec<Vec<u8>>> {
    let mut c = connect_as(addr, "member");
    (0..NAMES.len())
        .map(|i| {
            let rows = query(&mut c, &format!("SELECT id FROM q{i} ORDER BY id")).expect("select");
            assert_eq!(rows.len(), 1, "{}", NAMES[i]);
            rows
        })
        .collect()
}

/// 復元の `CREATE`・`REFRESH` が受理しない名前は、復元できないダンプを書かずに、語を示して拒否する。
/// 案内どおりに名前を変えればダンプと復元ができる（Issue #4620）。
#[test]
fn names_that_restore_cannot_recreate_are_refused_until_renamed() {
    let table = ["CREATE TABLE app.t (id BIGINT PRIMARY KEY)"];
    let sequence = ["CREATE SEQUENCE app.t"];
    let none: [&str; 0] = [];
    for (create, rename, word, fix) in [
        (
            &table[..],
            "ALTER TABLE app.t RENAME TO \"copy\"",
            "COPY",
            &[
                "SET search_path TO app",
                "ALTER TABLE \"copy\" RENAME TO ok",
            ][..],
        ),
        (
            &table[..],
            "ALTER TABLE app.t RENAME TO \"Null\"",
            "NULL",
            &[
                "SET search_path TO app",
                "ALTER TABLE \"Null\" RENAME TO ok",
            ][..],
        ),
        (
            &sequence[..],
            "ALTER SEQUENCE app.t RENAME TO \"index\"",
            "INDEX",
            &[
                "SET search_path TO app",
                "ALTER SEQUENCE \"index\" RENAME TO ok",
            ][..],
        ),
        (
            &none[..],
            "ALTER SCHEMA app RENAME TO \"authorization\"",
            "AUTHORIZATION",
            &["ALTER SCHEMA \"authorization\" RENAME TO ok"][..],
        ),
        (
            &["CREATE TABLE p (id BIGINT PRIMARY KEY)"][..],
            "CREATE MATERIALIZED VIEW \"concurrently\" AS SELECT id FROM p",
            "CONCURRENTLY",
            &[
                "DROP MATERIALIZED VIEW \"concurrently\"",
                "CREATE MATERIALIZED VIEW ok AS SELECT id FROM p",
            ][..],
        ),
    ] {
        let fx = common::TempFixtureDir::new("dump-word-refused");
        let db = fx.db_path_str();
        let exec = |statements: &[&str]| {
            let core = engine::core::EngineCore::open(&db).expect("open db");
            let mut a = Direct::new(&core, "tenant-a");
            for sql in statements {
                a.exec(sql);
            }
        };
        exec(&["CREATE SCHEMA app"]);
        exec(create);
        exec(&[rename]);
        let dir = dir_of(&db);
        let out = s(&dir.join("a.sql")).to_string();
        let o = run(&dump_args(&db, &out, &["--tenant", "tenant-a"]));
        assert_eq!(code(&o), Some(1), "{rename}");
        let message = stderr(&o);
        assert!(message.contains(&format!("SQL word {word},")), "{message}");
        assert!(!dir.join("a.sql").exists());
        exec(fix);
        let o = run(&dump_args(&db, &out, &["--tenant", "tenant-a"]));
        assert_eq!(code(&o), Some(0), "stderr: {}", stderr(&o));
        let restored = s(&dir.join("r.redb")).to_string();
        let o = run(&["dump-restore", "--from", &out, "--db", &restored]);
        assert_eq!(code(&o), Some(0), "stderr: {}", stderr(&o));
    }
}
