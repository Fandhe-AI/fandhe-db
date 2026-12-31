//! 式を持つ定義の計算の版が `dump` → `dump-restore` で保たれること、指示・印の欠け・余り・取り違えと知らない版を
//! 拒否して何も公開しないこと、指示が通常の接続から使えないことの外形検証（RECOVER-16 のポインタ。Issue #4647。
//! 書式は `docs/design/logical-dump.md` 第 16 節）。

use crate::common;
use crate::dump_cli::{
    assert_no_temp_leftovers, assert_redump_matches, assert_restore_rejected, code, dir_of,
    dump_args, read_text, run, s, Direct,
};
use std::path::PathBuf;
use wire_server::dump_file::{MAGIC, MAGIC_V2};

/// 以前の版で作った（倍精度で計算する）、式を持つ定義の全種類（`public` と SCHEMA 配下。1 つの表に複数の `CHECK`、一意・部分索引、両方の句を持つポリシー）。
const SCHEMA: &[&str] = &[
    "CREATE SCHEMA app",
    "CREATE TABLE t (id BIGINT PRIMARY KEY, a INTEGER, b INTEGER, \
     CONSTRAINT ck_half CHECK (a / 2 <> 1.5), CHECK (b > 0))",
    "CREATE TABLE app.t (id BIGINT PRIMARY KEY, a INTEGER CONSTRAINT ck_half CHECK (a / 2 < 9))",
    "CREATE TABLE plain (id BIGINT PRIMARY KEY, a INTEGER)",
    "CREATE UNIQUE INDEX ux_half ON t ((a / 2))",
    "CREATE INDEX ix_part ON t (b) WHERE b / 2 > 1",
    "CREATE INDEX ix_app ON app.t ((a / 2)) WHERE a > 1",
    "CREATE INDEX ix_plain ON plain (a)",
    "CREATE POLICY p_both ON t USING (a / 2 >= 0) WITH CHECK (a / 2 < 100)",
    "CREATE POLICY p_none ON t FOR SELECT",
    "CREATE POLICY p_app ON app.t FOR INSERT WITH CHECK (a / 2 < 100)",
    "INSERT INTO t (id, a, b) VALUES (1, 4, 9), (2, 5, 9)",
];

struct Fx {
    _dir: common::TempFixtureDir,
    dir: PathBuf,
    db: String,
}

impl Fx {
    fn new(label: &str) -> Self {
        Self::with_typed(label, &[])
    }

    /// 倍精度の定義に加えて、通常の SQL で `typed` を流した DB（新しい定義は型付きの計算になる）。
    fn with_typed(label: &str, typed: &[&str]) -> Self {
        let fx = common::TempFixtureDir::new(label);
        let db = fx.db_path_str();
        {
            let core = engine::core::EngineCore::open(&db).expect("open db");
            let mut a = Direct::new(&core, "tenant-a");
            for sql in SCHEMA {
                let defines = [
                    "CREATE TABLE",
                    "CREATE INDEX",
                    "CREATE UNIQUE",
                    "CREATE POLICY",
                ]
                .iter()
                .any(|p| sql.starts_with(p));
                if defines {
                    // 版の記録が無いダンプの復元と同じ入口。新しく作る定義の既定の計算に依らず倍精度になる。
                    let ctx = engine::policy::PolicyContext::new("tenant-a").expect("ctx");
                    let mut session = engine::sql::mode::SessionState::default();
                    session.allow_ddl();
                    let source = engine::core::RestoredArithmetic::Unrecorded;
                    core.restore_definition(&ctx, &mut session, sql, source)
                        .unwrap_or_else(|e| panic!("{sql}: {e}"));
                } else {
                    a.exec(sql);
                }
            }
            for sql in typed {
                a.exec(sql);
            }
            // 別テナントが同じ共有の表に持つポリシーと、同名の SCHEMA・表。tenant-a のダンプには現れない。
            let mut b = Direct::new(&core, "tenant-b");
            for sql in [
                "CREATE POLICY p_of_bob ON t USING (a / 2 = 77)",
                "CREATE SCHEMA bobschema",
                "CREATE TABLE bobschema.t (a INTEGER, CONSTRAINT ck_of_bob CHECK (a / 2 = 77))",
                "CREATE INDEX ix_of_bob ON bobschema.t ((a / 2))",
            ] {
                b.exec(sql);
            }
        }
        let dir = dir_of(&db);
        Self { _dir: fx, dir, db }
    }

    fn path(&self, name: &str) -> String {
        s(&self.dir.join(name)).to_string()
    }

    fn dump(&self, db: &str, name: &str, extra: &[&str]) -> String {
        let out = self.path(name);
        let o = run(&dump_args(db, &out, extra));
        assert_eq!(code(&o), Some(0), "{}", String::from_utf8_lossy(&o.stderr));
        read_text(&out)
    }

    fn restore(&self, text: &str, name: &str) -> String {
        let from = self.path(&format!("{name}.sql"));
        let db = self.path(&format!("{name}.redb"));
        std::fs::write(&from, text).expect("write dump");
        let o = run(&["dump-restore", "--from", &from, "--db", &db]);
        assert_eq!(code(&o), Some(0), "{}", String::from_utf8_lossy(&o.stderr));
        db
    }
}

/// 計算の版の指示の本文を、出現順に返す。
fn directives(text: &str) -> Vec<&str> {
    text.lines()
        .filter(|l| l.starts_with("RESTORE ARITHMETIC "))
        .map(|l| l.trim_end_matches(';'))
        .collect()
}

/// 本文が `body` の `arithmetic` の枠。
fn frame(body: &str) -> String {
    format!("-- @stmt arithmetic {}\n{body};\n", body.len())
}

/// 指示の枠を落とし、見出しを前の版へ替える（前の版のバイナリが同じ DB から書くダンプと同じ形）。
fn as_v2(text: &str) -> String {
    let mut out = text.replacen(MAGIC, MAGIC_V2, 1);
    for d in directives(text) {
        out = out.replacen(&frame(d), "", 1);
    }
    out
}

const EXPECTED: &[&str] = &[
    "RESTORE ARITHMETIC FLOAT FOR CHECK \"ck_half\" ON TABLE \"t\"",
    "RESTORE ARITHMETIC FLOAT FOR CHECK \"t_check\" ON TABLE \"t\"",
    "RESTORE ARITHMETIC FLOAT FOR CHECK \"ck_half\" ON TABLE \"app\".\"t\"",
    "RESTORE ARITHMETIC FLOAT FOR INDEX \"ix_part\"",
    "RESTORE ARITHMETIC FLOAT FOR INDEX \"ux_half\"",
    "RESTORE ARITHMETIC FLOAT FOR INDEX \"ix_app\"",
    "RESTORE ARITHMETIC FLOAT FOR POLICY \"p_both\" ON TABLE \"t\"",
    "RESTORE ARITHMETIC FLOAT FOR POLICY \"p_app\" ON TABLE \"app\".\"t\"",
];

/// 復元先でも定義が倍精度で計算される（`3 / 2` は 1.5、`5 / 2` と `4 / 2` は別のキー）。
fn assert_float_behaviour(db: &str) {
    let core = engine::core::EngineCore::open(db).expect("open db");
    let mut a = Direct::new(&core, "tenant-a");
    assert_eq!(a.rows("SELECT id FROM t ORDER BY id").len(), 2);
    let ctx = engine::policy::PolicyContext::new("tenant-a").expect("ctx");
    let mut session = engine::sql::mode::SessionState::default();
    let mut verdict = |sql: &str| match core.execute_sql_in_session(&ctx, &mut session, sql) {
        Ok(_) => "ok",
        Err(e) => e.wire_code(),
    };
    assert_eq!(
        verdict("INSERT INTO t (id, a, b) VALUES (3, 3, 9)"),
        "23514",
        "3 / 2 = 1.5 violates ck_half"
    );
    assert_eq!(verdict("INSERT INTO t (id, a, b) VALUES (4, 7, 9)"), "ok");
    assert_eq!(
        verdict("INSERT INTO t (id, a, b) VALUES (5, 6, 9)"),
        "ok",
        "6 / 2 and 7 / 2 are different keys"
    );
    assert_eq!(
        verdict("INSERT INTO t (id, a, b) VALUES (6, 7, 9)"),
        "23505"
    );
}

/// 版 3 のダンプは式を持つ定義 1 件ごとに指示を持ち、往復して再ダンプが一致する。別テナントの定義は現れない。
#[test]
fn version_three_dumps_round_trip_every_definition() {
    let f = Fx::new("dump-arith-rt");
    let args = ["--tenant", "tenant-a"];
    let text = f.dump(&f.db, "a.sql", &args);
    assert!(text.starts_with("-- fandhe-db logical dump v3\n"));
    let mut got = directives(&text);
    let mut want = EXPECTED.to_vec();
    got.sort_unstable();
    want.sort_unstable();
    assert_eq!(got, want);
    for leaked in ["bob", "77", "tenant-b"] {
        assert!(!text.contains(leaked), "dump leaked {leaked:?}");
    }
    let restored = f.restore(&text, "restored");
    assert_redump_matches(&f.dump(&restored, "again.sql", &args), &text);
    assert_float_behaviour(&restored);
    assert_no_temp_leftovers(&f.dir);
}

/// 前の版のダンプは指示を持たず、すべて倍精度の定義として復元する。復元結果は版 3 からの復元と同じ。
#[test]
fn version_two_dumps_restore_as_float() {
    let f = Fx::new("dump-arith-v2");
    let args = ["--tenant", "tenant-a"];
    let text = f.dump(&f.db, "a.sql", &args);
    let v2 = as_v2(&text);
    assert!(!v2.contains("RESTORE ARITHMETIC") && v2.starts_with(MAGIC_V2));
    let restored = f.restore(&v2, "restored");
    assert_redump_matches(&f.dump(&restored, "again.sql", &args), &text);
    assert_float_behaviour(&restored);
}

/// スキーマだけ・共有分だけのダンプも往復する。共有分だけのダンプにはポリシーの指示が無い。
#[test]
fn partial_dumps_carry_the_directives_of_their_own_scope() {
    let f = Fx::new("dump-arith-scope");
    let args = ["--tenant", "tenant-a", "--schema-only"];
    let schema = f.dump(&f.db, "s.sql", &args);
    assert_eq!(directives(&schema).len(), EXPECTED.len());
    let restored = f.restore(&schema, "schema");
    assert_redump_matches(&f.dump(&restored, "s2.sql", &args), &schema);

    let args = ["--shared-only"];
    let shared = f.dump(&f.db, "h.sql", &args);
    let mut got = directives(&shared);
    got.sort_unstable();
    let mut want: Vec<&str> = EXPECTED
        .iter()
        .copied()
        .filter(|d| !d.contains("POLICY") && !d.contains("app"))
        .collect();
    want.sort_unstable();
    assert_eq!(got, want);
    let restored = f.restore(&shared, "shared");
    assert_redump_matches(&f.dump(&restored, "h2.sql", &args), &shared);
}

/// 型付きの計算の印の行を、出現順に返す。
fn marks(text: &str) -> Vec<&str> {
    text.lines()
        .filter(|l| l.starts_with("-- @typed "))
        .collect()
}

/// 倍精度の定義と同じ DB に足す、型付きの計算の定義（同じ表の `CHECK`・一意の式索引・部分索引・ポリシー）。
const TYPED: &[&str] = &[
    "ALTER TABLE t ADD CONSTRAINT ck_new CHECK (a / 2 <> 7)",
    "CREATE TABLE n (id BIGINT PRIMARY KEY, a INTEGER, CHECK (a / 2 <> 1))",
    "CREATE UNIQUE INDEX un ON n ((a / 2))",
    "CREATE INDEX ix_new ON app.t (id) WHERE a / 2 = 1",
    "CREATE POLICY p_new ON app.t FOR SELECT USING (a / 2 >= 0)",
    "INSERT INTO n (id, a) VALUES (1, 4)",
];

const EXPECTED_MARKS: &[&str] = &[
    "-- @typed CHECK \"ck_new\" ON TABLE \"t\"",
    "-- @typed CHECK \"n_check\" ON TABLE \"n\"",
    "-- @typed INDEX \"un\"",
    "-- @typed INDEX \"ix_new\"",
    "-- @typed POLICY \"p_new\" ON TABLE \"app\".\"t\"",
];

/// 新しい定義は印を伴って書き出され、倍精度の定義と同じ表に並んでも、それぞれの計算のまま戻る。
#[test]
fn typed_and_float_definitions_round_trip_side_by_side() {
    let f = Fx::with_typed("dump-arith-typed", TYPED);
    let args = ["--tenant", "tenant-a"];
    let text = f.dump(&f.db, "a.sql", &args);
    let sorted = |v: Vec<&str>| {
        let mut v: Vec<String> = v.into_iter().map(String::from).collect();
        v.sort_unstable();
        v
    };
    assert_eq!(sorted(directives(&text)), sorted(EXPECTED.to_vec()));
    assert_eq!(sorted(marks(&text)), sorted(EXPECTED_MARKS.to_vec()));
    // 印は対象の枠の見出しの直前に並ぶ（同じ表の指示の後ろ）。
    for mark in EXPECTED_MARKS {
        let (_, rest) = text.split_once(&format!("{mark}\n")).expect("mark");
        let kind = match mark.split(' ').nth(2) {
            Some("CHECK") => "-- @stmt table ",
            Some("INDEX") => "-- @stmt index ",
            _ => "-- @stmt policy ",
        };
        assert!(rest.starts_with(kind), "{mark}");
    }
    let restored = f.restore(&text, "restored");
    assert_redump_matches(&f.dump(&restored, "again.sql", &args), &text);
    assert_float_behaviour(&restored);
    let core = engine::core::EngineCore::open(&restored).expect("open db");
    let ctx = engine::policy::PolicyContext::new("tenant-a").expect("ctx");
    let mut session = engine::sql::mode::SessionState::default();
    for (sql, want) in [
        // 整数の計算: 3 / 2 = 1、5 / 2 = 4 / 2 = 2、15 / 2 = 7。
        ("INSERT INTO n (id, a) VALUES (2, 3)", "23514"),
        ("INSERT INTO n (id, a) VALUES (3, 5)", "23505"),
        ("INSERT INTO t (id, a, b) VALUES (9, 15, 9)", "23514"),
    ] {
        let got = core.execute_sql_in_session(&ctx, &mut session, sql);
        assert_eq!(got.err().map(|e| e.wire_code()), Some(want), "{sql}");
    }
    drop(core);

    // 型付きの定義だけの DB のダンプは、SQL ではない行を含まない。
    let fx = common::TempFixtureDir::new("dump-arith-typed-only");
    let db = fx.db_path_str();
    {
        let core = engine::core::EngineCore::open(&db).expect("open db");
        let mut a = Direct::new(&core, "tenant-a");
        a.exec("CREATE TABLE n (id BIGINT PRIMARY KEY, a INTEGER, CHECK (a / 2 <> 1))");
        a.exec("CREATE INDEX i ON n ((a / 2))");
    }
    let out = s(&dir_of(&db).join("only.sql")).to_string();
    let o = run(&dump_args(&db, &out, &["--shared-only"]));
    assert_eq!(code(&o), Some(0), "{}", String::from_utf8_lossy(&o.stderr));
    let only = read_text(&out);
    assert_eq!(marks(&only).len(), 2);
    assert!(!only.contains("RESTORE "), "{only}");
}

/// 印の欠け・重複・取り違え・指示との二重・置き場所の誤りは拒否する。見出しを前の版に替えた印も拒否する。
#[test]
fn mismatched_typed_marks_are_rejected_and_publish_nothing() {
    let f = Fx::with_typed("dump-arith-typed-bad", TYPED);
    let good = f.dump(&f.db, "a.sql", &["--tenant", "tenant-a"]);
    let from = f.path("bad.sql");
    let reject = |text: &str, needle: &str, why: &str| {
        assert_ne!(text, good, "{why}: the edit must change the dump");
        std::fs::write(&from, text).expect("write");
        let err = assert_restore_rejected(&f.dir, &from, &[], 4, why);
        assert!(err.contains(needle), "{why}: {err}");
        for name in ["ck_new", "n_check", "p_new", "tenant-a"] {
            assert!(!err.contains(name), "{why}: the message shows {name}");
        }
    };
    let disallowed = "is not an allowed statement";
    let malformed = "dump file is malformed";
    for mark in EXPECTED_MARKS {
        let line = format!("{mark}\n");
        let target = mark.strip_prefix("-- @typed ").expect("mark");
        let float = frame(&format!("RESTORE ARITHMETIC FLOAT FOR {target}"));
        let put = |to: &str| good.replacen(&line, to, 1);
        reject(&put(""), disallowed, "missing mark");
        reject(
            &put(&format!("{line}{line}")),
            disallowed,
            "duplicated mark",
        );
        reject(&put(&format!("{float}{line}")), disallowed, "both");
        reject(
            &put(&format!("{line}{float}")),
            disallowed,
            "both, reversed",
        );
        reject(&put("-- @typed INDEX \"zz\"\n"), disallowed, "wrong target");
        reject(&put(&line.to_lowercase()), disallowed, "lower case");
        reject(
            &put(&line.replacen("-- @typed", "--@typed", 1)),
            malformed,
            "no space",
        );
        reject(
            &put(&line.replacen("@typed", "@float", 1)),
            malformed,
            "unknown mark",
        );
    }
    let check = format!("{}\n", EXPECTED_MARKS[0]);
    for at in ["-- @stmt schema", "-- @copy", "-- end\n"] {
        let text = good.replacen(at, &format!("{check}{at}"), 1);
        reject(&text, disallowed, at);
    }
    let v2 = as_v2(&good);
    assert!(directives(&v2).is_empty() && !marks(&v2).is_empty());
    reject(&v2, malformed, "marks under a v2 header");
    assert_no_temp_leftovers(&f.dir);
}

/// 指示の欠け・余り・取り違え・知らない版は、終了コード 4 で拒否して何も公開しない。
// intentional: docs/design/logical-dump.md
#[test]
fn mismatched_and_unknown_versions_are_rejected_and_publish_nothing() {
    let f = Fx::new("dump-arith-bad");
    let good = f.dump(&f.db, "a.sql", &["--tenant", "tenant-a"]);
    let from = f.path("bad.sql");
    let reject = |text: &str, needle: &str, why: &str| {
        assert_ne!(text, good, "{why}: the edit must change the dump");
        std::fs::write(&from, text).expect("write");
        let err = assert_restore_rejected(&f.dir, &from, &[], 4, why);
        assert!(err.contains(needle), "{why}: {err}");
        for name in ["ck_half", "ux_half", "p_both", "tenant-a"] {
            assert!(!err.contains(name), "{why}: the message shows {name}");
        }
    };
    let disallowed = "is not an allowed statement";
    let malformed = "dump file is malformed";
    // 1 件ずつ落とす・2 回書く・版の語を替える。
    for d in EXPECTED {
        let fr = frame(d);
        assert_eq!(good.matches(&fr).count(), 1, "{d}");
        reject(&good.replacen(&fr, "", 1), disallowed, "missing");
        reject(
            &good.replacen(&fr, &format!("{fr}{fr}"), 1),
            disallowed,
            "duplicated",
        );
        for word in ["TYPED", "NUMERIC", "float"] {
            let other = frame(&d.replacen("FLOAT", word, 1));
            reject(&good.replacen(&fr, &other, 1), disallowed, word);
        }
    }
    let check = frame(EXPECTED[0]);
    let index = frame(EXPECTED[4]);
    let policy = frame(EXPECTED[6]);
    let swap = |fr: &str, body: &str| good.replacen(fr, &frame(body), 1);
    // 名前・種類・表が合わない。別テナントの定義の名前は、存在しない名前と同じ結果になる。
    for (fr, body) in [
        (
            &check,
            "RESTORE ARITHMETIC FLOAT FOR CHECK \"zz\" ON TABLE \"t\"",
        ),
        (
            &check,
            "RESTORE ARITHMETIC FLOAT FOR CHECK \"ck_half\" ON TABLE \"plain\"",
        ),
        (
            &check,
            "RESTORE ARITHMETIC FLOAT FOR CHECK \"ck_half\" ON TABLE \"app\".\"t\"",
        ),
        (
            &check,
            "RESTORE ARITHMETIC FLOAT FOR CHECK \"ck_of_bob\" ON TABLE \"bobschema\".\"t\"",
        ),
        (&check, "RESTORE ARITHMETIC FLOAT FOR INDEX \"ck_half\""),
        (&index, "RESTORE ARITHMETIC FLOAT FOR INDEX \"ix_part\""),
        (
            &policy,
            "RESTORE ARITHMETIC FLOAT FOR POLICY \"p_none\" ON TABLE \"t\"",
        ),
        (
            &policy,
            "RESTORE ARITHMETIC FLOAT FOR POLICY \"p_of_bob\" ON TABLE \"t\"",
        ),
        (&policy, "RESTORE ARITHMETIC FLOAT FOR FUNCTION \"p_both\""),
        (&policy, "RESTORE OWNER TABLE \"t\" TO \"r\""),
    ] {
        reject(&swap(fr, body), disallowed, body);
    }
    // 式の無い定義への指示、対象の文が続かない指示（他の枠の前・データの前・終端の前）。
    for (at, body) in [
        (
            "-- @stmt table",
            "RESTORE ARITHMETIC FLOAT FOR CHECK \"zz\" ON TABLE \"plain\"",
        ),
        ("-- @stmt schema", EXPECTED[0]),
        ("-- @copy", EXPECTED[0]),
        ("-- end\n", EXPECTED[4]),
    ] {
        let text = good.replacen(at, &format!("{}{at}", frame(body)), 1);
        reject(&text, disallowed, at);
    }
    // 見出しだけを前の版に替えると、指示の枠は未知の種別になる。知らない版の見出しは拒否する。
    reject(&good.replacen(MAGIC, MAGIC_V2, 1), malformed, "v2 header");
    for v in ["v1", "v4", "v30"] {
        let text = good.replacen("logical dump v3", &format!("logical dump {v}"), 1);
        reject(&text, "header is invalid or unsupported", v);
    }
    assert_no_temp_leftovers(&f.dir);
}

/// 1 文の結果。成功なら `ok`、失敗なら SQLSTATE。
fn outcome(stream: &mut std::net::TcpStream) -> String {
    let mut out = "ok".to_string();
    loop {
        let (ty, body) = common::read_message(stream);
        match ty {
            b'E' if out == "ok" => {
                out = body
                    .split(|b| *b == 0)
                    .find_map(|f| f.strip_prefix(b"C"))
                    .map(|c| String::from_utf8_lossy(c).into_owned())
                    .expect("sqlstate");
            }
            b'Z' => return out,
            _ => {}
        }
    }
}

/// 計算の版の指示は、通常の接続のどの入口からも使えない。続く `CREATE` にも効かない。
#[test]
fn directives_are_not_reachable_from_ordinary_connections() {
    let fx = common::TempFixtureDir::new("dump-arith-wire");
    let db = fx.db_path_str();
    let core = std::sync::Arc::new(engine::core::EngineCore::open(&db).expect("open db"));
    let users = common::write_user_store_file(&[("alice", "tenant-a", "pw")]);
    let addr = common::spawn_server_with_engine_ddl_users(&users, core, &["alice"]);
    let mut c = common::authenticate_to_ready_for_query(addr, "alice", "pw");
    let mut simple = |sql: &str| {
        common::send_simple_query(&mut c, sql);
        outcome(&mut c)
    };
    assert_eq!(simple("CREATE TABLE t (a INTEGER)"), "ok");
    let directive = "RESTORE ARITHMETIC FLOAT FOR INDEX \"i\"";
    let create = "CREATE INDEX i ON t ((a / 2))";
    for (sql, want) in [
        (directive.to_string(), "42601"),
        (format!("{directive}; {create}"), "42601"),
        (format!("BEGIN; {directive}; {create}; COMMIT"), "42601"),
        (format!("EXPLAIN {directive}"), "42601"),
        (format!("PREPARE p AS {directive}"), "42601"),
        (format!("COPY ({directive}) TO STDOUT"), "42601"),
        (format!("COPY {directive} FROM STDIN"), "42601"),
        (format!("DO $$ BEGIN {directive}; END $$"), "42601"),
        (
            format!("DO $$ BEGIN EXECUTE '{directive}'; END $$"),
            "42601",
        ),
        (
            format!("CREATE FUNCTION f() RETURNS INTEGER LANGUAGE sql AS $$ {directive} $$"),
            "42601",
        ),
        (
            format!(
                "CREATE FUNCTION f() RETURNS INTEGER LANGUAGE plpgsql AS \
                 $$ BEGIN {directive}; RETURN 1; END $$"
            ),
            "42601",
        ),
    ] {
        assert_eq!(simple(&sql), want, "{sql}");
        let _ = simple("ROLLBACK");
    }
    // 拒否された文の中の `CREATE INDEX` は何も残していない。
    assert_eq!(simple(create), "ok");
    // 拡張クエリの Parse。
    let parse = common::parse_body("", directive, 0);
    common::send_length_prefixed_message(&mut c, b'P', &parse);
    common::send_length_prefixed_message(&mut c, b'S', &[]);
    assert_eq!(outcome(&mut c), "42601");
}
