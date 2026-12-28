//! 裸の `user` 等が列・引数・変数の名前だった頃に保存された定義の互換性（SQL-39 のポインタ。Issue #4609）。
//! 保存済みの本文では、値ではなく同名の列・引数のまま読む。
//!
//! 現行の作成の入口は値の位置の裸の語を拒否するため、引用付きの本文で作ってから、カタログの本文を
//! 引用なしへ差し替える。カタログの内部へ書くので crate 内に置く。

use super::EngineCore;
use crate::catalog::function::FunctionDef;
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::mode::SessionState;
use crate::sql::session_word::SessionWord;
use crate::sql::SqlOutcome;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

const TENANT: &str = "tenant-a";

fn session() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    assert!(s.bind_resolution_tenant(TENANT));
    s.set_session_user("login_u");
    s
}

fn run(core: &EngineCore, sql: &str) -> String {
    run_as(core, session(), sql)
}

/// ポリシーの対象になる接続（DDL 権限なし）で流す。
fn run_as_reader(core: &EngineCore, sql: &str) -> String {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant(TENANT));
    s.set_session_user("login_u");
    run_as(core, s, sql)
}

fn run_as(core: &EngineCore, mut s: SessionState, sql: &str) -> String {
    let ctx = PolicyContext::with_visibilities(TENANT, [Visibility::Public, Visibility::Private])
        .expect("valid tenant");
    core.load_session_udfs(&ctx, &mut s)
        .expect("load functions");
    match core.execute_sql_in_session(&ctx, &mut s, sql) {
        Ok(SqlOutcome::Query(q)) => {
            format!("{:?}", q.rows.iter().map(|r| &r.cells).collect::<Vec<_>>())
        }
        Ok(_) => "ok".to_string(),
        Err(e) => format!("{}|{e}", e.wire_code()),
    }
}

fn open(path: &std::path::Path) -> EngineCore {
    let storage = Storage::open(path).expect("open storage");
    EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
}

/// `setup` を流したあと、自テナントの全関数の本文から `word` の引用符を外して開き直す。
fn seed(word: &str, setup: &[&str]) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(&format!("sql4609-stored-{word}"));
    let guard = CleanupGuard(path.clone());
    let quoted = format!("\"{word}\"");
    {
        let core = open(&path);
        for sql in setup {
            let sql = sql.replace("{n}", &quoted);
            assert_eq!(run(&core, &sql), "ok", "{sql}");
        }
    }
    {
        let storage = Storage::open(&path).expect("reopen storage");
        let defs: Vec<FunctionDef> = storage.list_functions(TENANT).expect("list");
        assert!(!defs.is_empty());
        for mut def in defs {
            def.body_source = def.body_source.replace(&quoted, word);
            storage.replace_function(TENANT, &def).expect("replace");
        }
    }
    (open(&path), guard)
}

#[test]
fn stored_function_bodies_keep_reading_the_name() {
    for word in SessionWord::ALL {
        let word = word.as_str();
        let (core, _g) = seed(
            word,
            &[
                "CREATE TABLE c (id BIGINT PRIMARY KEY, {n} TEXT)",
                "INSERT INTO c (id, {n}) VALUES (1, 'stored') USING OPERATION_ID 'o1'",
                "CREATE FUNCTION a({n} INTEGER) RETURNS INTEGER AS {n} + 1",
                "CREATE FUNCTION b() RETURNS TEXT LANGUAGE sql AS 'SELECT max({n}) FROM c'",
                "CREATE FUNCTION d() RETURNS TEXT LANGUAGE plpgsql AS \
                 'DECLARE v text; BEGIN SELECT {n} INTO v FROM c WHERE {n} = ''stored''; RETURN v; END'",
                "CREATE SCHEMA s",
                "CREATE TABLE s.t (id BIGINT PRIMARY KEY, x TEXT)",
                "CREATE FUNCTION tg() RETURNS trigger LANGUAGE plpgsql AS \
                 'BEGIN SELECT {n} INTO NEW.x FROM c WHERE id = 1; RETURN NEW; END'",
                "CREATE TRIGGER t1 BEFORE INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION tg()",
            ],
        );
        for (sql, want) in [
            ("SELECT a(1)", "[[SignedInteger(2)]]"),
            ("SELECT b()", "[[Text(\"stored\")]]"),
            ("SELECT d()", "[[Text(\"stored\")]]"),
            (
                "INSERT INTO s.t (id, x) VALUES (1, 'z') USING OPERATION_ID 'o2'",
                "ok",
            ),
            ("SELECT x FROM s.t", "[[Text(\"stored\")]]"),
        ] {
            assert_eq!(run(&core, sql), want, "{word}: {sql}");
        }
    }
}

/// 引用付きの列名を使う定義は、本文を引用なしの綴り（以前の版と同じバイト列）で保存し、同じ列を読む。
#[test]
fn stored_expressions_keep_the_unquoted_spelling_and_read_the_column() {
    for word in SessionWord::ALL {
        let word = word.as_str();
        let path = unique_db_path(&format!("sql4609-stored-expr-{word}"));
        let _g = CleanupGuard(path.clone());
        {
            let core = open(&path);
            for sql in [
                "CREATE TABLE c (id BIGINT PRIMARY KEY, {n} TEXT CHECK ({n} <> 'bad'), \
                 g TEXT GENERATED ALWAYS AS (upper({n})) STORED)",
                "CREATE UNIQUE INDEX ie ON c (lower({n}))",
                "CREATE INDEX ip ON c (id) WHERE {n} = 'one'",
                "CREATE POLICY p ON c USING ({n} = 'one') WITH CHECK ({n} <> 'blocked')",
                "ALTER TABLE c ENABLE ROW LEVEL SECURITY",
                "CREATE VIEW v AS SELECT id, {n} FROM c WHERE {n} = 'one'",
                "CREATE VIEW vm AS SELECT max({n}) AS m FROM c",
                "CREATE MATERIALIZED VIEW mv AS SELECT {n} FROM c WHERE {n} = 'one'",
            ] {
                let sql = sql.replace("{n}", &format!("\"{word}\""));
                assert_eq!(run(&core, &sql), "ok", "{sql}");
            }
        }
        {
            let storage = Storage::open(&path).expect("reopen storage");
            let schema = storage.get_table_schema("c").expect("schema");
            let check = schema.checks().first().expect("check");
            let generated = schema
                .columns
                .iter()
                .find_map(|c| c.generated.as_ref())
                .expect("generated");
            for text in [&check.predicate_sql, &generated.expression] {
                assert!(text.contains(word) && !text.contains('"'), "{text}");
            }
        }
        let core = open(&path);
        let insert = |id: u32, v: &str| {
            format!(
                "INSERT INTO c (id, \"{word}\") VALUES ({id}, '{v}') USING OPERATION_ID 'o{id}'"
            )
        };
        assert_eq!(run(&core, &insert(1, "one")), "ok");
        assert_eq!(run(&core, &insert(2, "two")), "ok");
        assert!(run(&core, &insert(3, "bad")).starts_with("23514"), "{word}");
        assert!(run(&core, &insert(3, "ONE")).starts_with("23505"), "{word}");
        for (sql, want) in [
            // ポリシーの `USING` は列の値で絞る。
            ("SELECT g FROM c", "[[Text(\"ONE\")]]"),
            ("SELECT id FROM v", "[[SignedInteger(1)]]"),
            ("SELECT m FROM vm", "[[Text(\"one\")]]"),
            ("SELECT count(*) FROM mv", "[[Integer(0)]]"),
            ("REFRESH MATERIALIZED VIEW mv", "ok"),
            ("SELECT count(*) FROM mv", "[[Integer(1)]]"),
        ] {
            assert_eq!(run(&core, sql), want, "{word}: {sql}");
        }
        // ポリシーの `USING` は列で絞り、`WITH CHECK` は列の値で拒否する。
        assert_eq!(
            run_as_reader(&core, "SELECT id FROM c ORDER BY id"),
            "[[SignedInteger(1)]]",
            "{word}"
        );
        assert_eq!(run_as_reader(&core, &insert(4, "four")), "ok", "{word}");
        let blocked = run_as_reader(&core, &insert(5, "blocked"));
        assert!(blocked.starts_with("42501"), "{word}: {blocked}");
    }
}

/// `EXECUTE` の文字列は実行のたびに読むので、保存済みの関数でも値の位置の裸の語は拒否する。
// tracked: #4609
#[test]
fn stored_dynamic_sql_rejects_the_bare_word() {
    for word in SessionWord::ALL {
        let word = word.as_str();
        let setup = [
            "CREATE TABLE c (id BIGINT PRIMARY KEY, {n} TEXT)",
            "INSERT INTO c (id, {n}) VALUES (1, 'stored') USING OPERATION_ID 'o1'",
            "CREATE FUNCTION f() RETURNS TEXT LANGUAGE plpgsql AS \
             'DECLARE v text; BEGIN EXECUTE ''SELECT {n} FROM c'' INTO v; RETURN v; END'",
        ];
        let (core, _g) = seed(word, &setup);
        let got = run(&core, "SELECT f()");
        assert!(got.starts_with("0A000"), "{word}: {got}");
        let sql = setup[2]
            .replace("CREATE", "CREATE OR REPLACE")
            .replace("{n}", &format!("\"{word}\""));
        assert_eq!(run(&core, &sql), "ok", "{sql}");
        assert_eq!(run(&core, "SELECT f()"), "[[Text(\"stored\")]]", "{word}");
    }
}
