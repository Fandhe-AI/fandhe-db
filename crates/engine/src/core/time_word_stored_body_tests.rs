//! 保存した定義を開き直しても、引用付きの日時の語は列を読み、関数本体の裸の語は値を読み続ける
//! （SQL-37 のポインタ。Issue #4636）。

use super::{EngineCore, RestoredArithmetic};
use crate::catalog::ddl_export::restore_directive::{ArithmeticDirectives, TYPED_MARK_PREFIX};
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::mode::SessionState;
use crate::sql::SqlOutcome;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

const WORDS: [&str; 5] = [
    "current_date",
    "current_time",
    "current_timestamp",
    "localtime",
    "localtimestamp",
];

fn run(core: &EngineCore, ddl: bool, sql: &str) -> String {
    let ctx =
        PolicyContext::with_visibilities("tenant-a", [Visibility::Public, Visibility::Private])
            .expect("tenant");
    let mut s = SessionState::default();
    if ddl {
        s.allow_ddl();
    }
    assert!(s.bind_resolution_tenant("tenant-a"));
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

#[test]
fn stored_definitions_keep_their_meaning_after_reopen() {
    for word in WORDS {
        let path = unique_db_path(&format!("sql4636-stored-{word}"));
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
                // 裸の語は値、引用付きは列。
                "CREATE FUNCTION a({n} INTEGER) RETURNS INTEGER AS {n} + 1",
                "CREATE FUNCTION b() RETURNS TEXT LANGUAGE sql AS 'SELECT max({n}) FROM c'",
                "CREATE FUNCTION d() RETURNS TEXT LANGUAGE plpgsql AS \
                 'BEGIN IF {w} IS NOT NULL THEN RETURN ''value''; END IF; RETURN ''none''; END'",
            ] {
                let sql = sql
                    .replace("{n}", &format!("\"{word}\""))
                    .replace("{w}", word);
                assert_eq!(run(&core, true, &sql), "ok", "{sql}");
            }
        }
        let core = open(&path);
        let insert = |id: u32, v: &str| {
            format!(
                "INSERT INTO c (id, \"{word}\") VALUES ({id}, '{v}') USING OPERATION_ID 'o{id}'"
            )
        };
        assert_eq!(run(&core, true, &insert(1, "one")), "ok", "{word}");
        assert_eq!(run(&core, true, &insert(2, "two")), "ok", "{word}");
        assert!(run(&core, true, &insert(3, "bad")).starts_with("23514"));
        assert!(run(&core, true, &insert(3, "ONE")).starts_with("23505"));
        for (ddl, sql, want) in [
            (true, "SELECT g FROM c", "[[Text(\"ONE\")]]"),
            (true, "SELECT id FROM v", "[[SignedInteger(1)]]"),
            (true, "SELECT a(1)", "[[SignedInteger(2)]]"),
            (true, "SELECT b()", "[[Text(\"one\")]]"),
            (
                false,
                "SELECT id FROM c ORDER BY id",
                "[[SignedInteger(1)]]",
            ),
        ] {
            assert_eq!(run(&core, ddl, sql), want, "{word}: {sql}");
        }
        assert!(run(&core, false, &insert(4, "blocked")).starts_with("42501"));
        // 値の語を本体に持つ関数は、列の値ではなく実行時の日時を返す。
        // `current_time`（timetz）は未対応のため、実行時の確認は他の 4 語で行う。
        if word != "current_time" {
            let value = run(&core, true, "SELECT d()");
            assert_eq!(value, "[[Text(\"value\")]]", "{word}");
        }
    }
}

/// 書き込みの可否と件数で、`CHECK` の判定を固定する。
fn check_verdicts(core: &EngineCore, word: &str, base: u32) -> Vec<String> {
    let mut out = Vec::new();
    for (i, v) in ["'ab'", "'x'", "NULL", "'bad'", "'zz'"].iter().enumerate() {
        let id = base + i as u32;
        let sql =
            format!("INSERT INTO c (id, \"{word}\") VALUES ({id}, {v}) USING OPERATION_ID 'c{id}'");
        out.push(run(core, true, &sql));
    }
    for (i, v) in ["true", "false"].iter().enumerate() {
        let id = base + i as u32;
        let sql =
            format!("INSERT INTO b (id, \"{word}\") VALUES ({id}, {v}) USING OPERATION_ID 'b{id}'");
        out.push(run(core, true, &sql));
    }
    out.into_iter()
        .map(|v| v.split('|').next().unwrap_or_default().to_string())
        .collect()
}

fn dump(core: &EngineCore) -> Vec<String> {
    let mut statements = Vec::new();
    core.export_schema_ddl(
        &crate::catalog::ddl_export::SchemaDdlScope::shared_only(),
        |s| {
            statements.push(s.sql.to_string());
            Ok::<(), std::convert::Infallible>(())
        },
    )
    .expect("dump");
    statements
}

/// 書き出した文を流す。`CHECK` を持つ表は、計算の版の指示・印ごと復元の入口へ渡す（Issue #4647）。
fn restore(statements: &[String], core: &EngineCore) {
    let ctx = PolicyContext::new("tenant-a").expect("ctx");
    let mut directives = ArithmeticDirectives::default();
    for sql in statements {
        if sql.starts_with("RESTORE ") {
            directives.push(sql).expect("directive");
            continue;
        }
        if sql.starts_with(TYPED_MARK_PREFIX) {
            directives.push_typed(sql).expect("mark");
            continue;
        }
        if directives.is_empty() {
            assert_eq!(run(core, true, sql), "ok", "{sql}");
            continue;
        }
        let mut session = SessionState::default();
        session.allow_ddl();
        core.restore_definition(
            &ctx,
            &mut session,
            sql,
            RestoredArithmetic::Declared(&std::mem::take(&mut directives)),
        )
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    assert!(directives.is_empty());
}

/// 以前の版は、単純述語の列名の引用を落として `CHECK` 本文を保存した。その本文を持つ DB のダンプは、
/// 復元でき、復元先の `CHECK` は元と同じ判定をする。
#[test]
fn legacy_unquoted_check_bodies_survive_dump_and_restore() {
    for word in WORDS {
        let path = unique_db_path(&format!("sql4636-legacy-check-{word}"));
        let target = unique_db_path(&format!("sql4636-legacy-check-to-{word}"));
        let _g = CleanupGuard(path.clone());
        let _t = CleanupGuard(target.clone());
        let quoted = format!("\"{word}\"");
        {
            let core = open(&path);
            for sql in [
                "CREATE TABLE c (id BIGINT PRIMARY KEY, {n} TEXT CHECK ({n} <> 'bad'), \
                 CHECK ({n} LIKE 'a%' OR {n} IN ('x', 'y') OR {n} IS NULL))",
                "CREATE TABLE b (id BIGINT PRIMARY KEY, {n} BOOLEAN CHECK ({n}))",
            ] {
                assert_eq!(run(&core, true, &sql.replace("{n}", &quoted)), "ok");
            }
        }
        {
            let storage = Storage::open(&path).expect("open storage");
            let not_bad = format!("NOT {word} = 'bad'");
            let forms = format!("({word} LIKE 'a%' OR {word} IN ('x', 'y') OR {word} IS NULL)");
            storage
                .overwrite_check_predicates_for_test("c", &[&not_bad, &forms])
                .expect("legacy c");
            storage
                .overwrite_check_predicates_for_test("b", &[word])
                .expect("legacy b");
        }
        let source = open(&path);
        let statements = dump(&source);
        let restored = open(&target);
        restore(&statements, &restored);
        let want = ["ok", "ok", "ok", "23514", "23514", "ok", "23514"];
        assert_eq!(check_verdicts(&source, word, 1), want, "{word}: source");
        assert_eq!(check_verdicts(&restored, word, 1), want, "{word}: restored");
    }
}

/// 列名だけが入る位置に裸の語を持つビュー・マテリアライズド VIEW（`main` が受理して保存する形）は、
/// ダンプから復元でき、復元先でも同じ結果を返す。同名の列の無い形と大文字の語も含む。
#[test]
fn bare_words_in_name_positions_survive_dump_and_restore() {
    for word in WORDS {
        for spelled in [word.to_string(), word.to_ascii_uppercase()] {
            let path = unique_db_path(&format!("sql4636-names-{spelled}"));
            let target = unique_db_path(&format!("sql4636-names-to-{spelled}"));
            let _g = CleanupGuard(path.clone());
            let _t = CleanupGuard(target.clone());
            let w = spelled.as_str();
            let source = open(&path);
            let mut setup = vec![
                "CREATE TABLE u (id BIGINT PRIMARY KEY, x TEXT)".to_string(),
                format!(
                    "CREATE VIEW v0 AS WITH c ({w}) AS (SELECT x FROM u) \
                         SELECT count(*) AS n FROM c GROUP BY {w}"
                ),
                format!("CREATE VIEW w0 AS SELECT x AS {w}, count(*) AS n FROM u GROUP BY x"),
                format!("CREATE VIEW w1 AS SELECT count(*) AS m FROM w0 GROUP BY {w}"),
            ];
            let mut reads = vec!["SELECT * FROM v0", "SELECT * FROM w0", "SELECT * FROM w1"];
            // 同名の列がある表を読むのは、語の綴りが列名と一致するときだけ。
            if w == word {
                setup.push(format!(
                    "CREATE TABLE q (id BIGINT PRIMARY KEY, \"{w}\" TEXT)"
                ));
                setup.push(format!(
                    "CREATE VIEW v1 AS SELECT count(*) AS n FROM q GROUP BY {w}"
                ));
                setup.push(format!(
                    "CREATE MATERIALIZED VIEW m1 AS SELECT count(*) AS n FROM q GROUP BY {w}"
                ));
                reads.push("SELECT * FROM v1");
            } else {
                // 列が無い形（読み出しは失敗するが、復元は止めない）。
                setup.push(format!(
                    "CREATE VIEW v1 AS SELECT count(*) AS n FROM u GROUP BY {w}"
                ));
            }
            for sql in &setup {
                assert_eq!(run(&source, true, sql), "ok", "{sql}");
            }
            let rows = [("u", "x"), ("q", w)];
            let fill = |core: &EngineCore| {
                for (table, column) in rows.iter().take(if w == word { 2 } else { 1 }) {
                    let sql = format!(
                        "INSERT INTO {table} (id, \"{column}\") VALUES (1, 'a'), (2, 'a'), (3, 'b') \
                         USING OPERATION_ID '{table}'"
                    )
                    .replace("\"x\"", "x");
                    assert_eq!(run(core, true, &sql), "ok", "{sql}");
                }
            };
            fill(&source);
            let restored = open(&target);
            restore(&dump(&source), &restored);
            fill(&restored);
            if w == word {
                for core in [&source, &restored] {
                    assert_eq!(run(core, true, "REFRESH MATERIALIZED VIEW m1"), "ok");
                }
                reads.push("SELECT * FROM m1");
            }
            for sql in reads {
                let before = run(&source, true, sql);
                assert!(!before.contains('|'), "{w}: {sql}: {before}");
                assert_eq!(run(&restored, true, sql), before, "{w}: {sql}");
            }
        }
    }
}

/// 以前の版が引用なしで保存したビュー本文の列参照は、ダンプで引用して出し、復元先でも列を読む。
/// ビューの上のビューと `DISTINCT` の列挙も同じ。`CREATE` がそのまま受理する本文は、語を変えずに出す。
#[test]
fn legacy_unquoted_view_columns_survive_dump_and_restore() {
    for word in WORDS {
        let path = unique_db_path(&format!("sql4636-legacy-view-{word}"));
        let target = unique_db_path(&format!("sql4636-legacy-view-to-{word}"));
        let _g = CleanupGuard(path.clone());
        let _t = CleanupGuard(target.clone());
        {
            let core = open(&path);
            let n = format!("\"{word}\"");
            for sql in [
                format!("CREATE TABLE q (id BIGINT PRIMARY KEY, {n} TEXT)"),
                format!("INSERT INTO q (id, {n}) VALUES (1, 'one') USING OPERATION_ID 'a'"),
                format!("INSERT INTO q (id, {n}) VALUES (2, 'two') USING OPERATION_ID 'b'"),
                "CREATE TABLE r (id BIGINT PRIMARY KEY, d DATE)".to_string(),
            ] {
                assert_eq!(run(&core, true, &sql), "ok", "{sql}");
            }
        }
        {
            let storage = Storage::open(&path).expect("open storage");
            storage
                .create_view(
                    "v1",
                    "q",
                    &format!("SELECT id, {word} FROM q WHERE {word} = 'one'"),
                )
                .expect("legacy view");
            storage
                .create_view("v2", "v1", &format!("SELECT {word} FROM v1"))
                .expect("legacy view on view");
            storage
                .create_view("v4", "q", &format!("SELECT DISTINCT {word} FROM q"))
                .expect("legacy distinct view");
            // 同名の列が無い表のビュー。裸のままで受理されるので、語を変えない。
            storage
                .create_view(
                    "v3",
                    "r",
                    &format!("SELECT id FROM r ORDER BY {word} LIMIT 5"),
                )
                .expect("view without the column");
        }
        let source = open(&path);
        let statements = dump(&source);
        let v3 = statements
            .iter()
            .find(|s| s.contains("\"v3\""))
            .expect("v3");
        assert!(v3.contains(&format!("ORDER BY {word}")), "{v3}");
        let restored = open(&target);
        restore(&statements, &restored);
        for sql in [
            format!("INSERT INTO q (id, \"{word}\") VALUES (1, 'one') USING OPERATION_ID 'a'"),
            format!("INSERT INTO q (id, \"{word}\") VALUES (2, 'two') USING OPERATION_ID 'b'"),
        ] {
            assert_eq!(run(&restored, true, &sql), "ok", "{sql}");
        }
        for core in [&source, &restored] {
            assert_eq!(
                run(core, true, "SELECT * FROM v1"),
                "[[SignedInteger(1), Text(\"one\")]]",
                "{word}"
            );
            assert_eq!(
                run(core, true, "SELECT * FROM v4"),
                "[[Text(\"one\")], [Text(\"two\")]]",
                "{word}"
            );
            assert_eq!(
                run(core, true, "SELECT * FROM v2"),
                "[[Text(\"one\")]]",
                "{word}"
            );
        }
    }
}
