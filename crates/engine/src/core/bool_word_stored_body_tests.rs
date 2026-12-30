//! 以前の版は、行値の比較に使った列 `"true"`・`"false"` を引用なしで保存した。その定義を持つ DB を開いても、
//! 列として読み続ける（SQL-9 のポインタ。Issue #4620）。

use super::EngineCore;
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::mode::SessionState;
use crate::sql::SqlOutcome;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

fn run(core: &EngineCore, sql: &str) -> String {
    let ctx =
        PolicyContext::with_visibilities("tenant-a", [Visibility::Public, Visibility::Private])
            .expect("tenant");
    let mut s = SessionState::default();
    s.allow_ddl();
    assert!(s.bind_resolution_tenant("tenant-a"));
    core.load_session_udfs(&ctx, &mut s)
        .expect("load functions");
    match core.execute_sql_in_session(&ctx, &mut s, sql) {
        Ok(SqlOutcome::Query(q)) => {
            format!("{:?}", q.rows.iter().map(|r| &r.cells).collect::<Vec<_>>())
        }
        Ok(_) => "ok".to_string(),
        Err(e) => e.wire_code().to_string(),
    }
}

fn open(path: &std::path::Path) -> EngineCore {
    let storage = Storage::open(path).expect("open storage");
    EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
}

#[test]
fn legacy_row_comparisons_keep_reading_the_quoted_column() {
    for word in ["true", "false"] {
        let path = unique_db_path(&format!("sql4620-legacy-row-{word}"));
        let _g = CleanupGuard(path.clone());
        {
            let core = open(&path);
            let sql = "CREATE TABLE c (id BIGINT PRIMARY KEY, a INTEGER, {n} INTEGER, b BOOLEAN, \
                 CHECK ((a, {n}) <> (1, 1)), CHECK ((a, b) <> (9, {w})))"
                .replace("{n}", &format!("\"{word}\""))
                .replace("{w}", word);
            assert_eq!(run(&core, &sql), "ok", "{sql}");
        }
        {
            let storage = Storage::open(&path).expect("open storage");
            storage
                .overwrite_check_predicates_for_test(
                    "c",
                    &[
                        &format!("(a, {word}) <> (1, 1)"),
                        &format!("(a, b) <> (9, {word})"),
                    ],
                )
                .expect("legacy check");
            for (view, body) in [
                ("v1", format!("SELECT id FROM c WHERE (a, {word}) = (1, 2)")),
                (
                    "v2",
                    format!("SELECT a, count(*) AS n FROM c WHERE (a, {word}) IN ((1, 2), (5, 5)) GROUP BY a"),
                ),
                ("v3", format!("SELECT id FROM c WHERE (a, b) = (2, {word})")),
            ] {
                storage.create_view(view, "c", &body).expect("legacy view");
            }
        }
        let core = open(&path);
        let insert = |id: u32, a: u32, n: u32, b: &str| {
            format!("INSERT INTO c VALUES ({id}, {a}, {n}, {b}) USING OPERATION_ID 'o{id}'")
        };
        assert_eq!(run(&core, &insert(1, 1, 2, "NULL")), "ok", "{word}");
        assert_eq!(run(&core, &insert(2, 2, 1, word)), "ok", "{word}");
        assert_eq!(run(&core, &insert(3, 1, 1, "NULL")), "23514", "{word}");
        // 列 `b` と向き合う裸の語は、以前の版でも真偽値リテラル。
        assert_eq!(run(&core, &insert(4, 9, 1, word)), "23514", "{word}");
        for (sql, want) in [
            ("SELECT id FROM v1", "[[SignedInteger(1)]]"),
            ("SELECT n FROM v2", "[[Integer(1)]]"),
            ("SELECT id FROM v3", "[[SignedInteger(2)]]"),
            // 列名の変更は、保存した述語を読み直して書き直す（`GROUP BY` のビューがあると変更できない）。
            ("DROP VIEW v2", "ok"),
            ("ALTER TABLE c RENAME COLUMN a TO a2", "ok"),
        ] {
            assert_eq!(run(&core, sql), want, "{word}: {sql}");
        }
        assert_eq!(run(&core, &insert(5, 1, 1, "NULL")), "23514", "{word}");
        assert_eq!(run(&core, &insert(6, 3, 1, "NULL")), "ok", "{word}");
        // 利用者が書いた裸の語は真偽値で、整数の定数と比べられない。
        let bare = format!("SELECT id FROM c WHERE (a2, {word}) = (1, 2)");
        assert_eq!(run(&core, &bare), "42883", "{word}");
    }
}

/// 以前の版が保存した部分索引・ポリシーの述語と標準形の関数本体も、同じ規則で読み直す。
#[test]
fn legacy_predicates_and_standard_bodies_are_requoted() {
    let preds = crate::sql::allowlist::parse_index_predicate_text("(a, true) = (1, 2)");
    let want = crate::sql::allowlist::parse_index_predicate_text("(a, \"true\") = (1, 2)");
    assert_eq!(preds.expect("legacy"), want.expect("quoted"));
    let requoted = crate::sql::lexer::requoted_standard_body;
    assert_eq!(
        requoted("SELECT id FROM t WHERE (\"null\", true) = (1, 2) AND b = true").as_deref(),
        Some("SELECT id FROM t WHERE ( \"null\" , \"true\" ) = ( 1 , 2 ) AND b = true")
    );
    for unchanged in [
        "SELECT id FROM t WHERE (a, \"true\") = (1, 2)",
        "SELECT id FROM t WHERE (a, b) = (1, true)",
        "SELECT id FROM t WHERE b = true",
    ] {
        assert_eq!(requoted(unchanged), None, "{unchanged}");
    }
}

/// 以前の版は、索引の述語と式の列 `"true"`・`"false"` を引用なしで保存した。その索引を持つ表へ書き込めて、
/// 一意性と索引を使う検索も変わらない。
#[test]
fn legacy_index_texts_do_not_block_writes() {
    for word in ["true", "false"] {
        let path = unique_db_path(&format!("sql4620-legacy-index-{word}"));
        let _g = CleanupGuard(path.clone());
        let n = format!("\"{word}\"");
        {
            let core = open(&path);
            for sql in [
                format!(
                    "CREATE TABLE c (id BIGINT PRIMARY KEY, a INTEGER, {n} INTEGER, b BOOLEAN)"
                ),
                format!("CREATE UNIQUE INDEX i1 ON c (({n} + 1))"),
                format!("CREATE UNIQUE INDEX i2 ON c (a) WHERE {n} > 5 AND b = {word}"),
                format!("CREATE INDEX i3 ON c (id) WHERE (a, {n}) = (1, 2)"),
            ] {
                assert_eq!(run(&core, &sql), "ok", "{sql}");
            }
        }
        {
            let storage = Storage::open(&path).expect("open storage");
            assert_eq!(
                storage
                    .replace_index_texts_for_test(&n, word)
                    .expect("legacy"),
                3
            );
        }
        let core = open(&path);
        let insert = |id: u32, a: u32, v: u32, tail: &str| {
            format!(
                "INSERT INTO c VALUES ({id}, {a}, {v}, {word}) {tail} USING OPERATION_ID 'o{id}'"
            )
        };
        for (sql, want) in [
            (insert(1, 1, 2, ""), "ok"),
            (insert(2, 2, 2, ""), "23505"),
            (insert(3, 3, 6, ""), "ok"),
            (insert(4, 3, 7, ""), "23505"),
            (insert(5, 9, 2, "ON CONFLICT DO NOTHING"), "ok"),
            (
                format!("SELECT id FROM c WHERE {n} > 5 AND b = {word}"),
                "[[SignedInteger(3)]]",
            ),
            (
                format!("SELECT id FROM c WHERE {n} + 1 = 3"),
                "[[SignedInteger(1)]]",
            ),
            ("SELECT count(*) FROM c".to_string(), "[[Integer(2)]]"),
        ] {
            assert_eq!(run(&core, &sql), want, "{word}: {sql}");
        }
    }
}

/// 引用だけの差は直し、それ以外の差は破損として残す。
#[test]
fn only_quotes_of_literal_words_are_normalized_in_index_texts() {
    use crate::sql::index_expr::{current_expression_text, current_predicate_text};
    for (stored, want) in [
        ("true > 0", "\"true\" > 0"),
        ("null", "\"null\""),
        ("b = true", "b = true"),
        (
            "true = 1 AND s = '\"true\" ''x'",
            "\"true\" = 1 AND s = '\"true\" ''x'",
        ),
        // 余分な空白は、いまの描画とも以前の描画とも一致しない。
        ("true  > 0", "true  > 0"),
        ("n > 0", "n > 0"),
    ] {
        assert_eq!(current_predicate_text(stored.to_string()), want, "{stored}");
    }
    for (stored, want) in [
        ("lower(false)", "lower(\"false\")"),
        ("lower( false)", "lower( false)"),
        ("coalesce(\"null\", 0)", "coalesce(\"null\", 0)"),
    ] {
        assert_eq!(
            current_expression_text(stored.to_string()),
            want,
            "{stored}"
        );
    }
}

/// 新しく作るビューの裸の語はリテラルのまま保存する（印の付いた本文は、旧形式の列とは読まない）。
#[test]
fn new_views_keep_bare_words_as_literals() {
    let path = unique_db_path("sql4620-new-view-literal");
    let _g = CleanupGuard(path.clone());
    {
        let core = open(&path);
        for sql in [
            "CREATE TABLE c (id BIGINT PRIMARY KEY, a INTEGER, \"true\" INTEGER, b BOOLEAN)",
            "INSERT INTO c VALUES (1, 1, 2, true) USING OPERATION_ID 'o1'",
            "CREATE VIEW v1 AS SELECT id FROM c WHERE (a, b) < (2, true)",
            "CREATE VIEW v2 AS SELECT id FROM c WHERE (a, true) = (1, 2)",
            "CREATE VIEW v3 AS SELECT id FROM c WHERE (a, \"true\") = (1, 2)",
        ] {
            assert_eq!(run(&core, sql), "ok", "{sql}");
        }
    }
    let core = open(&path);
    // 大小比較の `BOOLEAN` と、整数の定数との比較は、利用者の文と同じく拒否する。
    for (view, body, want) in [
        ("v1", "(a, b) < (2, true)", "22000"),
        ("v2", "(a, true) = (1, 2)", "42883"),
        ("v3", "(a, \"true\") = (1, 2)", "[[SignedInteger(1)]]"),
    ] {
        assert_eq!(
            run(&core, &format!("SELECT id FROM {view}")),
            want,
            "{view}"
        );
        assert_eq!(
            run(&core, &format!("SELECT id FROM c WHERE {body}")),
            want,
            "{body}"
        );
    }
}

/// 標準形の関数本体の裸の語も、直書きの文と同じく真偽値のまま保存し、列と読んで行を消さない。
#[test]
fn new_standard_bodies_keep_bare_words_as_literals() {
    let path = unique_db_path("sql4620-new-body-literal");
    let _g = CleanupGuard(path.clone());
    {
        let core = open(&path);
        for sql in [
            "CREATE TABLE c (id BIGINT PRIMARY KEY, a INTEGER, \"true\" INTEGER, b BOOLEAN)",
            "INSERT INTO c VALUES (1, 1, 2, true) USING OPERATION_ID 'o1'",
            "CREATE FUNCTION f1() RETURNS BIGINT LANGUAGE sql BEGIN ATOMIC \
             DELETE FROM c WHERE (a, true) = (1, 2); SELECT count(*) FROM c; END",
            "CREATE FUNCTION f2() RETURNS BIGINT LANGUAGE sql BEGIN ATOMIC \
             SELECT count(*) FROM c WHERE (a, true) = (1, 2); END",
            "CREATE FUNCTION f3() RETURNS BIGINT LANGUAGE sql BEGIN ATOMIC \
             SELECT count(*) FROM c WHERE (a, \"true\") = (1, 2); END",
            "CREATE FUNCTION f4() RETURNS BIGINT LANGUAGE sql BEGIN ATOMIC \
             SELECT count(*) FROM c WHERE (a, b) = (1, true); END",
            // 両辺ともリテラルの組。列と読むと、`"true"` が NULL の行を落とす。
            "INSERT INTO c VALUES (2, 1, NULL, NULL) USING OPERATION_ID 'o2'",
            "CREATE FUNCTION f5() RETURNS BIGINT LANGUAGE sql BEGIN ATOMIC \
             SELECT count(*) FROM c WHERE (true, a) = (true, 1); END",
            "CREATE FUNCTION f6() RETURNS BIGINT LANGUAGE sql AS \
             'SELECT count(*) FROM c WHERE (true, a) = (true, 1)'",
        ] {
            assert_eq!(run(&core, sql), "ok", "{sql}");
        }
        assert_eq!(run(&core, "SELECT f1()"), "42883");
    }
    let core = open(&path);
    for (sql, want) in [
        ("SELECT f1()", "42883"),
        ("SELECT f2()", "42883"),
        ("SELECT f3()", "[[SignedInteger(1)]]"),
        ("SELECT f4()", "[[SignedInteger(1)]]"),
        ("SELECT f5()", "[[SignedInteger(2)]]"),
        ("SELECT f6()", "[[SignedInteger(2)]]"),
        ("SELECT id FROM c WHERE a = 1 AND b", "[[SignedInteger(1)]]"),
        ("SELECT count(*) FROM c", "[[Integer(2)]]"),
    ] {
        assert_eq!(run(&core, sql), want, "{sql}");
    }
}

/// 以前の版が真偽値の述語の印を付けて保存したビューでも、行値の列は列のまま読む。
#[test]
fn legacy_marked_views_keep_reading_the_quoted_column() {
    let path = unique_db_path("sql4620-legacy-marked-view");
    let _g = CleanupGuard(path.clone());
    {
        let core = open(&path);
        for sql in [
            "CREATE TABLE c (id BIGINT PRIMARY KEY, a INTEGER, \"true\" INTEGER, b BOOLEAN)",
            "INSERT INTO c VALUES (1, 1, 2, true) USING OPERATION_ID 'o1'",
        ] {
            assert_eq!(run(&core, sql), "ok", "{sql}");
        }
    }
    {
        let storage = Storage::open(&path).expect("open storage");
        let marker = crate::sql::lexer::STORED_BODY_BOOL_LITERAL_MARKER;
        for (view, head, tail) in [("v1", "id", ""), ("v2", "count(*) AS id", " GROUP BY a")] {
            let body =
                format!("{marker}SELECT {head} FROM c WHERE (false OR (a, true) = (1, 2)){tail}");
            storage.create_view(view, "c", &body).expect("legacy view");
        }
    }
    let core = open(&path);
    assert_eq!(run(&core, "SELECT id FROM v1"), "[[SignedInteger(1)]]");
    assert_eq!(run(&core, "SELECT id FROM v2"), "[[Integer(1)]]");
}

/// 以前の版は、裸の `true`・`false` も参照列として記録した。その記録を持つ `CHECK`・索引があっても、列の改名・
/// 削除・型の変更ができる。
// intentional: docs/design/alter-table-drop-modify-column.md
#[test]
fn legacy_reference_records_do_not_block_column_changes() {
    for (word, change, want) in [
        ("true", "RENAME COLUMN a TO a2", "ok"),
        ("false", "RENAME COLUMN b TO b2", "ok"),
        ("true", "RENAME COLUMN \"true\" TO w", "ok"),
        ("true", "DROP COLUMN \"true\"", "ok"),
        ("false", "ALTER COLUMN \"false\" SET DATA TYPE BIGINT", "ok"),
        // 参照している列は、これまでどおり変えられない。
        ("true", "DROP COLUMN b", "2BP01"),
        ("true", "ALTER COLUMN a SET DATA TYPE BIGINT", "0A000"),
    ] {
        let path = unique_db_path("sql4620-legacy-refs");
        let _g = CleanupGuard(path.clone());
        // 記録に `"true"` を入れるため、列を参照する形で作ってから本文だけを以前の版の形へ替える。
        let made = format!("(b, a, \"{word}\") <> ({word}, 1, 5)");
        // `CHECK` の参照列は表の列名の綴りで記録するので、大文字で書いた語も同じ扱いになる。
        let stored = format!("(b, a) <> ({word}, 1)");
        let stored_check = format!("(b, a) <> ({}, 1)", word.to_uppercase());
        {
            let core = open(&path);
            for sql in [
                format!(
                    "CREATE TABLE c (id BIGINT PRIMARY KEY, a INTEGER, b BOOLEAN, \"{word}\" INTEGER, \
                     k INTEGER, CONSTRAINT ck CHECK ({made}))"
                ),
                format!("CREATE UNIQUE INDEX ci ON c (k) WHERE {made}"),
            ] {
                assert_eq!(run(&core, &sql), "ok", "{sql}");
            }
        }
        {
            let storage = Storage::open(&path).expect("open storage");
            storage
                .overwrite_check_predicates_for_test("c", &[&stored_check])
                .expect("legacy check");
            assert_eq!(
                storage
                    .replace_index_texts_for_test(&made, &stored)
                    .expect("legacy index"),
                1
            );
        }
        for reopened in [false, true] {
            let core = open(&path);
            if !reopened {
                let sql = format!("ALTER TABLE c {change}");
                assert_eq!(run(&core, &sql), want, "{word}: {sql}");
            }
            // 制約と一意性は残る。
            let columns = if change.starts_with("DROP") && want == "ok" {
                ""
            } else {
                ", 7"
            };
            let other = if word == "true" { "false" } else { "true" };
            let base = if reopened { 10 } else { 0 };
            let insert = |id: u32, a: u32, b: &str, k: u32| {
                format!(
                    "INSERT INTO c VALUES ({}, {a}, {b}{columns}, {k}) USING OPERATION_ID 'o{}'",
                    base + id,
                    base + id
                )
            };
            assert_eq!(
                run(&core, &insert(1, 1, word, 1)),
                "23514",
                "{word}: {change}"
            );
            assert_eq!(
                run(&core, &insert(2, 1, other, base + 2)),
                "ok",
                "{word}: {change}"
            );
            assert_eq!(
                run(&core, &insert(3, 2, word, base + 2)),
                "23505",
                "{word}: {change}"
            );
        }
    }
}

/// 以前の版が保存した、両辺とも裸の語の組は列として読む。参照の記録も残り、その列は消せない。
// intentional: docs/design/alter-table-drop-modify-column.md
#[test]
fn legacy_literal_pairs_keep_the_column_reference() {
    for stored in ["(true, a) <> (true, 1)", "(a, true) > (1, true)"] {
        let path = unique_db_path("sql4620-legacy-pairs");
        let _g = CleanupGuard(path.clone());
        {
            let core = open(&path);
            let sql = "CREATE TABLE c (id BIGINT PRIMARY KEY, a INTEGER, \"true\" INTEGER, \
                       CHECK ((a, \"true\") <> (9, 9)))";
            assert_eq!(run(&core, sql), "ok");
        }
        Storage::open(&path)
            .expect("open storage")
            .overwrite_check_predicates_for_test("c", &[stored])
            .expect("legacy check");
        let core = open(&path);
        // 列と読むので、`"true"` が NULL の行は通る。
        for (sql, want) in [
            (
                "INSERT INTO c VALUES (1, 1, NULL) USING OPERATION_ID 'o1'",
                "ok",
            ),
            (
                "INSERT INTO c VALUES (2, 1, 1) USING OPERATION_ID 'o2'",
                "23514",
            ),
            ("ALTER TABLE c DROP COLUMN \"true\"", "2BP01"),
        ] {
            assert_eq!(run(&core, sql), want, "{stored}: {sql}");
        }
    }
}

/// `COPY (SELECT ...)` も、問い合わせと同じ規則で引用付きの `"case"` を `CASE` 式と読まない（簡易・拡張クエリ）。
#[test]
fn quoted_case_is_not_a_case_expression_in_copy() {
    let path = unique_db_path("sql4620-copy-case");
    let _g = CleanupGuard(path.clone());
    let core = open(&path);
    let sql = "CREATE TABLE c (id BIGINT PRIMARY KEY, \"case\" INTEGER)";
    assert_eq!(run(&core, sql), "ok");
    let ctx = PolicyContext::with_visibilities("tenant-a", [Visibility::Public]).expect("tenant");
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant("tenant-a"));
    for (item, want) in [
        ("\"case\" id WHEN 1 THEN 2 END", "42601"),
        (
            "CASE id WHEN 9 THEN 0 ELSE \"case\" id WHEN 1 THEN 2 END END",
            "42601",
        ),
        ("CASE id WHEN 1 THEN 2 END", "ok"),
        ("CASE \"case\" WHEN 1 THEN \"case\" WHEN 2 THEN 3 END", "ok"),
        ("\"case\"", "ok"),
    ] {
        let sql = format!("COPY (SELECT {item} FROM c) TO STDOUT");
        let code = |e: crate::sql::allowlist::SqlSurfaceError| e.wire_code().to_string();
        let simple = core
            .begin_copy(&ctx, &s, &sql)
            .map_or_else(code, |_| "ok".to_string());
        let extended = core
            .parse_sql_prepared(&sql)
            .map_or_else(code, |_| "ok".to_string());
        assert_eq!((simple.as_str(), extended.as_str()), (want, want), "{sql}");
    }
}

/// 以前の版が引用なしで保存した列は、論理ダンプでは引用して書く。裸のまま書くと、復元先でポリシーの条件が真偽の
/// 定数になり、所有者でない利用者に見える行が増える（RECOVER-16 ポインタ）。
#[test]
fn legacy_columns_are_quoted_in_logical_dumps() {
    use crate::catalog::ddl_export::SchemaDdlScope;
    let path = unique_db_path("sql4620-legacy-dump");
    let _g = CleanupGuard(path.clone());
    let table = "CREATE TABLE \"c\" (\"id\" BIGINT NOT NULL";
    let same = "(\"true\", a) = (\"true\", 1)";
    {
        let core = open(&path);
        for sql in [
            "CREATE TABLE c (id BIGINT PRIMARY KEY, a INTEGER, \"true\" INTEGER, \
             CHECK ((a, \"true\") <> (1, 1)))"
                .to_string(),
            format!("CREATE POLICY p ON c USING ({same}) WITH CHECK ({same})"),
            format!("CREATE INDEX i ON c (a) WHERE {same}"),
            format!("CREATE VIEW v AS SELECT id FROM c WHERE {same}"),
            format!("CREATE MATERIALIZED VIEW m AS SELECT id FROM c WHERE {same}"),
        ] {
            assert_eq!(run(&core, &sql), "ok", "{sql}");
        }
    }
    let dump = |core: &EngineCore| {
        let mut out = Vec::new();
        let scope = SchemaDdlScope::shared_and_tenant("tenant-a");
        core.export_schema_ddl(&scope, |st| {
            out.push(st.sql.to_string());
            Ok::<(), std::convert::Infallible>(())
        })
        .expect("dump");
        out
    };
    let core = open(&path);
    let current = dump(&core);
    let storage = core.storage_for_test();
    let (from, to) = ("\"true\"", "true");
    storage
        .overwrite_check_predicates_for_test("c", &["(a, true) <> (1, 1)"])
        .expect("legacy check");
    for changed in [
        storage.replace_index_texts_for_test(from, to),
        storage.replace_definition_texts_for_test(from, to),
    ] {
        assert!(changed.expect("legacy") > 0);
    }
    let without_space =
        |v: &[String]| -> Vec<String> { v.iter().map(|s| s.replace(' ', "")).collect() };
    let legacy = dump(&core);
    assert_eq!(without_space(&legacy), without_space(&current));
    // 5 種類の定義すべてに、引用付きの列が現れる。
    for head in [
        table,
        "CREATE POLICY",
        "CREATE INDEX",
        "CREATE VIEW",
        "CREATE MATERIALIZED VIEW",
    ] {
        let sql = legacy.iter().find(|s| s.starts_with(head)).expect(head);
        assert!(sql.contains("\"true\""), "{sql}");
    }
}
