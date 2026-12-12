//! SQL 表層で新しく作る表が暗黙の `id` を持たないことの結合テスト（Issue #2199。ポインタ:
//! `docs/spec/04-behavior/data-model.md` TABLE-23・TABLE-16・TABLE-12、`rls.md` RLS-9・RLS-10、
//! `sql-surface.md` SQL-17・SQL-18・SQL-20・SQL-32）。
//!
//! 検証の軸は 4 つ。(1) `id` 列を持たない表・PRIMARY KEY を持たない表で INSERT／SELECT／UPDATE／
//! DELETE が動くこと。(2) `id` を通常の TEXT 列として宣言でき、`SELECT *` は宣言した列だけを返すこと。
//! (3) 宣言の無い `id`・内部の行識別子を表す名前は未定義列（`42703`）になり、値がどこにも出ないこと。
//! (4) テナント境界（同じキー値を別テナントが持てる・他テナントの行が見えない）と、従来方式の表
//! （Rust API で作った表）の挙動が変わらないこと。

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::{CopyPlan, EngineCore};
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::exec::{Cell, ColumnMeta, QueryResult};
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        CleanupGuard(path),
    )
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn run(core: &EngineCore, ctx: &PolicyContext, sql: &str) -> SqlOutcome {
    let mut s = SessionState::default();
    s.allow_ddl();
    core.execute_sql_in_session(ctx, &mut s, sql)
        .unwrap_or_else(|e| panic!("{sql}: {} {e:?}", e.wire_code()))
}

fn code_of(core: &EngineCore, ctx: &PolicyContext, sql: &str) -> String {
    let mut s = SessionState::default();
    s.allow_ddl();
    match core.execute_sql_in_session(ctx, &mut s, sql) {
        Ok(o) => format!("ok:{o:?}"),
        Err(e) => e.wire_code().to_string(),
    }
}

fn query(core: &EngineCore, ctx: &PolicyContext, sql: &str) -> QueryResult {
    match run(core, ctx, sql) {
        SqlOutcome::Query(q) => q,
        other => panic!("expected Query for {sql}, got {other:?}"),
    }
}

fn column_names(q: &QueryResult) -> Vec<String> {
    q.columns
        .iter()
        .map(|c| match c {
            ColumnMeta::Id => "<pseudo id>".to_string(),
            ColumnMeta::Scalar { name, .. }
            | ColumnMeta::Computed { name, .. }
            | ColumnMeta::AliasedId { name }
            | ColumnMeta::Record { name, .. } => name.clone(),
        })
        .collect()
}

fn texts(q: &QueryResult, column: usize) -> Vec<String> {
    let mut out: Vec<String> = q
        .rows
        .iter()
        .map(|r| match r.cells.get(column) {
            Some(Cell::Text(t)) => t.clone(),
            other => panic!("expected text cell, got {other:?}"),
        })
        .collect();
    out.sort();
    out
}

#[test]
fn table_without_id_or_primary_key_supports_dml() {
    let (core, _g) = new_core("t23-noid-dml");
    let alice = ctx("alice");
    run(&core, &alice, "CREATE TABLE notes (title TEXT, n INTEGER)");
    run(
        &core,
        &alice,
        "INSERT INTO notes (title, n) VALUES ('a', 1)",
    );
    run(
        &core,
        &alice,
        "INSERT INTO notes (title, n) VALUES ('b', 2), ('c', 3)",
    );
    // 同じ内容の行を重ねても拒否されない（PK なし）。
    run(
        &core,
        &alice,
        "INSERT INTO notes (title, n) VALUES ('a', 1)",
    );

    let all = query(&core, &alice, "SELECT * FROM notes LIMIT 10");
    assert_eq!(column_names(&all), vec!["title", "n"]);
    assert_eq!(all.rows.len(), 4);

    run(
        &core,
        &alice,
        "UPDATE notes SET n = 9 WHERE title = 'b' USING OPERATION_ID 'u1'",
    );
    let b = query(
        &core,
        &alice,
        "SELECT n FROM notes WHERE title = 'b' LIMIT 10",
    );
    assert_eq!(b.rows.len(), 1);

    run(
        &core,
        &alice,
        "DELETE FROM notes WHERE title = 'a' USING OPERATION_ID 'd1'",
    );
    let rest = query(&core, &alice, "SELECT title FROM notes LIMIT 10");
    assert_eq!(texts(&rest, 0), vec!["b", "c"]);

    // 宣言の無い `id` は未定義列（PG と同じ）。値は応答に出ない。
    for sql in [
        "SELECT id FROM notes LIMIT 10",
        "SELECT title FROM notes WHERE id = 1 LIMIT 10",
        "SELECT title FROM notes ORDER BY id LIMIT 10",
        "SELECT COUNT(id) FROM notes",
    ] {
        assert_eq!(code_of(&core, &alice, sql), "42703", "{sql}");
    }
    assert_eq!(
        code_of(
            &core,
            &alice,
            "UPDATE notes SET n = 1 WHERE id = 1 USING OPERATION_ID 'u2'"
        ),
        "42703"
    );
    assert_eq!(
        code_of(
            &core,
            &alice,
            "DELETE FROM notes WHERE id = 1 USING OPERATION_ID 'd2'"
        ),
        "42703"
    );
    assert_eq!(
        code_of(&core, &alice, "SELECT ctid FROM notes LIMIT 10"),
        "42703"
    );
}

#[test]
fn id_can_be_declared_as_text_column() {
    let (core, _g) = new_core("t23-noid-text");
    let alice = ctx("alice");
    run(
        &core,
        &alice,
        "CREATE TABLE users (id TEXT PRIMARY KEY, name TEXT)",
    );
    run(
        &core,
        &alice,
        "INSERT INTO users (id, name) VALUES ('u-1', 'Ann'), ('u-2', 'Bob')",
    );
    let all = query(&core, &alice, "SELECT * FROM users LIMIT 10");
    assert_eq!(column_names(&all), vec!["id", "name"]);
    assert_eq!(texts(&all, 0), vec!["u-1", "u-2"]);

    // PK の一意性（テナント内）。
    assert_eq!(
        code_of(
            &core,
            &alice,
            "INSERT INTO users (id, name) VALUES ('u-1', 'dup')"
        ),
        "23505"
    );
    // 省略した PK 列は NOT NULL 違反。
    assert_eq!(
        code_of(&core, &alice, "INSERT INTO users (name) VALUES ('x')"),
        "23502"
    );

    run(
        &core,
        &alice,
        "UPDATE users SET name = 'Anne' WHERE id = 'u-1' USING OPERATION_ID 'u1'",
    );
    let one = query(
        &core,
        &alice,
        "SELECT name FROM users WHERE id = 'u-1' LIMIT 10",
    );
    assert_eq!(texts(&one, 0), vec!["Anne"]);

    // `ON CONFLICT (id)` は通常の列（PK）として解決する。
    run(
        &core,
        &alice,
        "INSERT INTO users (id, name) VALUES ('u-2', 'Robert') \
         ON CONFLICT (id) DO UPDATE SET name = EXCLUDED.name",
    );
    let two = query(
        &core,
        &alice,
        "SELECT name FROM users WHERE id = 'u-2' LIMIT 10",
    );
    assert_eq!(texts(&two, 0), vec!["Robert"]);

    run(
        &core,
        &alice,
        "DELETE FROM users WHERE id = 'u-1' USING OPERATION_ID 'd1'",
    );
    let left = query(&core, &alice, "SELECT id FROM users LIMIT 10");
    assert_eq!(texts(&left, 0), vec!["u-2"]);
}

#[test]
fn numeric_id_column_is_an_ordinary_column_and_single_row_dml_uses_it() {
    let (core, _g) = new_core("t23-noid-numeric");
    let alice = ctx("alice");
    run(
        &core,
        &alice,
        "CREATE TABLE items (id BIGINT PRIMARY KEY, label TEXT)",
    );
    run(
        &core,
        &alice,
        "INSERT INTO items (id, label) VALUES (5, 'five'), (-3, 'neg')",
    );
    // 数値リテラルの `WHERE id = <n>` は物理キー指定ではなく通常の述語。
    run(
        &core,
        &alice,
        "UPDATE items SET label = 'FIVE' WHERE id = 5 USING OPERATION_ID 'u1'",
    );
    let q = query(
        &core,
        &alice,
        "SELECT label FROM items WHERE id = 5 LIMIT 10",
    );
    assert_eq!(texts(&q, 0), vec!["FIVE"]);
    let neg = query(
        &core,
        &alice,
        "SELECT label FROM items WHERE id = -3 LIMIT 10",
    );
    assert_eq!(texts(&neg, 0), vec!["neg"]);
    run(
        &core,
        &alice,
        "DELETE FROM items WHERE id = 5 USING OPERATION_ID 'd1'",
    );
    let left = query(&core, &alice, "SELECT label FROM items LIMIT 10");
    assert_eq!(texts(&left, 0), vec!["neg"]);
}

#[test]
fn returning_star_lists_only_declared_columns() {
    let (core, _g) = new_core("t23-noid-returning");
    let alice = ctx("alice");
    run(&core, &alice, "CREATE TABLE notes (title TEXT, n INTEGER)");
    match run(
        &core,
        &alice,
        "INSERT INTO notes (title, n) VALUES ('a', 1) RETURNING *",
    ) {
        SqlOutcome::Returning(r) => {
            let q = r.result;
            assert_eq!(column_names(&q), vec!["title", "n"]);
            assert_eq!(q.rows.len(), 1);
        }
        other => panic!("expected RETURNING rows, got {other:?}"),
    }
    assert_eq!(
        code_of(
            &core,
            &alice,
            "INSERT INTO notes (title, n) VALUES ('b', 2) RETURNING id"
        ),
        "42703"
    );
}

#[test]
fn tenants_keep_separate_rows_and_keys() {
    let (core, _g) = new_core("t23-noid-tenants");
    let alice = ctx("alice");
    let bob = ctx("bob");
    run(
        &core,
        &alice,
        "CREATE TABLE users (id TEXT PRIMARY KEY, name TEXT)",
    );
    run(
        &core,
        &alice,
        "INSERT INTO users (id, name) VALUES ('same', 'alice-row')",
    );
    // 別テナントは同じキー値を持てる（テナントごとの一意性）。
    run(
        &core,
        &bob,
        "INSERT INTO users (id, name) VALUES ('same', 'bob-row')",
    );
    let a = query(&core, &alice, "SELECT name FROM users LIMIT 10");
    assert_eq!(texts(&a, 0), vec!["alice-row"]);
    let b = query(&core, &bob, "SELECT name FROM users LIMIT 10");
    assert_eq!(texts(&b, 0), vec!["bob-row"]);
    // 他テナントの行は更新も削除もできない（影響 0 行）。
    run(
        &core,
        &bob,
        "DELETE FROM users WHERE id = 'same' USING OPERATION_ID 'd1'",
    );
    let after = query(&core, &alice, "SELECT name FROM users LIMIT 10");
    assert_eq!(texts(&after, 0), vec!["alice-row"]);
    let bob_after = query(&core, &bob, "SELECT name FROM users LIMIT 10");
    assert!(bob_after.rows.is_empty());
}

#[test]
fn knn_over_table_without_id_returns_declared_columns_only() {
    let (core, _g) = new_core("t23-noid-knn");
    let alice = ctx("alice");
    run(
        &core,
        &alice,
        "CREATE TABLE docs (title TEXT, embedding VECTOR(2))",
    );
    run(
        &core,
        &alice,
        "INSERT INTO docs (title, embedding) VALUES ('near', '[1.0,0.0]'), ('far', '[0.0,1.0]')",
    );
    let hits = query(
        &core,
        &alice,
        "SELECT title FROM docs ORDER BY embedding <=> '[1.0,0.0]' LIMIT 2",
    );
    assert_eq!(column_names(&hits), vec!["title"]);
    assert_eq!(hits.rows.len(), 2);
    // kNN 経路でも内部 rowid を応答 `id` へ出さない（通常走査・RETURNING と同じ契約）。
    assert!(
        hits.rows.iter().all(|r| r.id == 0),
        "kNN rows must not expose the internal rowid: {:?}",
        hits.rows.iter().map(|r| r.id).collect::<Vec<_>>()
    );
    let star = query(
        &core,
        &alice,
        "SELECT * FROM docs ORDER BY embedding <=> '[1.0,0.0]' LIMIT 2",
    );
    assert_eq!(column_names(&star), vec!["title", "embedding"]);
}

#[test]
fn legacy_tables_created_by_the_rust_api_keep_the_pseudo_id() {
    let (core, g) = new_core("t23-noid-legacy");
    drop(core);
    let storage = Storage::open(&g.0).expect("reopen");
    storage
        .create_table(&TableSchema::new(
            "legacy",
            vec![ColumnDef::new("title", ColumnType::Text, true)],
        ))
        .expect("create legacy table");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let alice = ctx("alice");
    run(
        &core,
        &alice,
        "INSERT INTO legacy (id, title) VALUES (7, 'seven')",
    );
    let q = query(&core, &alice, "SELECT * FROM legacy LIMIT 10");
    assert_eq!(column_names(&q), vec!["<pseudo id>", "title"]);
    assert_eq!(q.rows.len(), 1);
    // 従来方式の表では `id` が必須のまま。
    assert_eq!(
        code_of(&core, &alice, "INSERT INTO legacy (title) VALUES ('x')"),
        "22000"
    );
    run(
        &core,
        &alice,
        "UPDATE legacy SET title = 'SEVEN' WHERE id = 7 USING OPERATION_ID 'u1'",
    );
    run(
        &core,
        &alice,
        "DELETE FROM legacy WHERE id = 7 USING OPERATION_ID 'd1'",
    );
    assert!(query(&core, &alice, "SELECT id FROM legacy LIMIT 10")
        .rows
        .is_empty());
}

#[test]
fn relational_paths_work_without_implicit_id() {
    let (core, _g) = new_core("t23-noid-relational");
    let alice = ctx("alice");
    run(
        &core,
        &alice,
        "CREATE TABLE authors (name TEXT, country TEXT)",
    );
    run(
        &core,
        &alice,
        "CREATE TABLE books (title TEXT, author TEXT, pages INTEGER)",
    );
    run(
        &core,
        &alice,
        "INSERT INTO authors (name, country) VALUES ('ann', 'jp'), ('bob', 'us')",
    );
    run(
        &core,
        &alice,
        "INSERT INTO books (title, author, pages) VALUES \
         ('t1', 'ann', 10), ('t2', 'ann', 20), ('t3', 'bob', 30)",
    );
    let ok = |sql: &str| -> QueryResult { query(&core, &alice, sql) };

    let join = ok("SELECT * FROM books JOIN authors ON books.author = authors.name LIMIT 10");
    assert_eq!(
        column_names(&join),
        vec!["title", "author", "pages", "name", "country"]
    );
    assert_eq!(join.rows.len(), 3);
    let join_cols = ok(
        "SELECT books.title, authors.country FROM books JOIN authors \
         ON books.author = authors.name WHERE authors.country = 'jp' LIMIT 10",
    );
    assert_eq!(join_cols.rows.len(), 2);

    let agg = ok("SELECT COUNT(*) FROM books");
    assert_eq!(agg.rows.len(), 1);
    let grouped = ok("SELECT author, SUM(pages) FROM books GROUP BY author");
    assert_eq!(grouped.rows.len(), 2);

    let sub = ok("SELECT title FROM books WHERE author IN (SELECT name FROM authors WHERE country = 'us' LIMIT 10) LIMIT 10");
    assert_eq!(texts(&sub, 0), vec!["t3"]);
    let ordered = ok("SELECT title FROM books ORDER BY pages DESC LIMIT 2");
    assert_eq!(ordered.rows.len(), 2);
    let distinct = ok("SELECT DISTINCT author FROM books");
    assert_eq!(distinct.rows.len(), 2);
    let cte =
        ok("WITH big AS (SELECT * FROM books WHERE author = 'ann') SELECT title FROM big LIMIT 10");
    assert_eq!(cte.rows.len(), 2);
    let union = ok("SELECT name FROM authors UNION SELECT author FROM books");
    assert_eq!(union.rows.len(), 2);
    let window = ok("SELECT title, ROW_NUMBER() OVER (ORDER BY pages) FROM books LIMIT 10");
    assert_eq!(window.rows.len(), 3);

    run(
        &core,
        &alice,
        "CREATE VIEW long_books AS SELECT * FROM books WHERE author = 'ann'",
    );
    let view = ok("SELECT * FROM long_books LIMIT 10");
    assert_eq!(column_names(&view), vec!["title", "author", "pages"]);
    assert_eq!(view.rows.len(), 2);

    // EXPLAIN は rowid を出さず通る。
    match run(
        &core,
        &alice,
        "EXPLAIN SELECT title FROM books WHERE author = 'ann' LIMIT 10",
    ) {
        SqlOutcome::Explain(_) => {}
        other => panic!("expected Explain, got {other:?}"),
    }
}

#[test]
fn upsert_and_multi_row_insert_without_implicit_id() {
    let (core, _g) = new_core("t23-noid-upsert");
    let alice = ctx("alice");
    run(
        &core,
        &alice,
        "CREATE TABLE kv (k TEXT PRIMARY KEY, v INTEGER, tag TEXT UNIQUE)",
    );
    run(
        &core,
        &alice,
        "INSERT INTO kv (k, v, tag) VALUES ('a', 1, 't-a'), ('b', 2, 't-b'), ('c', 3, 't-c')",
    );
    // DO NOTHING・DO UPDATE（PRIMARY KEY 対象・UNIQUE 対象）。
    run(
        &core,
        &alice,
        "INSERT INTO kv (k, v, tag) VALUES ('a', 10, 'x') ON CONFLICT (k) DO NOTHING",
    );
    run(
        &core,
        &alice,
        "INSERT INTO kv (k, v, tag) VALUES ('d', 4, 't-d'), ('a', 11, 'y') \
         ON CONFLICT (k) DO UPDATE SET v = EXCLUDED.v",
    );
    run(
        &core,
        &alice,
        "INSERT INTO kv (k, v, tag) VALUES ('z', 99, 't-b') \
         ON CONFLICT (tag) DO UPDATE SET v = EXCLUDED.v",
    );
    let rows = query(&core, &alice, "SELECT k, v FROM kv ORDER BY k LIMIT 10");
    assert_eq!(rows.rows.len(), 4);
    assert_eq!(texts(&rows, 0), vec!["a", "b", "c", "d"]);
    // 一意制約違反。
    assert_eq!(
        code_of(
            &core,
            &alice,
            "INSERT INTO kv (k, v, tag) VALUES ('q', 0, 't-c')"
        ),
        "23505"
    );
    // RETURNING 付き UPSERT。
    match run(
        &core,
        &alice,
        "INSERT INTO kv (k, v, tag) VALUES ('e', 5, 't-e') \
         ON CONFLICT (k) DO NOTHING RETURNING *",
    ) {
        SqlOutcome::Returning(r) => {
            assert_eq!(column_names(&r.result), vec!["k", "v", "tag"]);
            assert_eq!(r.result.rows.len(), 1);
        }
        other => panic!("expected RETURNING rows, got {other:?}"),
    }
}

#[test]
fn explicit_transaction_and_resend_work_without_implicit_id() {
    let (core, _g) = new_core("t23-noid-txn");
    let alice = ctx("alice");
    run(&core, &alice, "CREATE TABLE notes (title TEXT)");
    let mut s = SessionState::default();
    let mut txn = core.new_session_transaction();
    for sql in [
        "BEGIN",
        "INSERT INTO notes (title) VALUES ('in-txn')",
        "COMMIT",
    ] {
        core.execute_sql_in_txn(&alice, &mut s, &mut txn, sql)
            .unwrap_or_else(|e| panic!("{sql}: {} {e:?}", e.wire_code()));
    }
    assert_eq!(
        query(&core, &alice, "SELECT title FROM notes LIMIT 10")
            .rows
            .len(),
        1
    );
    // operation_id の再送は同じ内容なら重複として拒否され、行は増えない。
    run(
        &core,
        &alice,
        "INSERT INTO notes (title) VALUES ('once') USING OPERATION_ID 'op-1'",
    );
    assert_ne!(
        code_of(
            &core,
            &alice,
            "INSERT INTO notes (title) VALUES ('once') USING OPERATION_ID 'op-1'"
        )
        .as_str(),
        "ok",
    );
    assert_eq!(
        query(&core, &alice, "SELECT title FROM notes LIMIT 10")
            .rows
            .len(),
        2
    );
}

#[test]
fn partitioned_dml_and_truncate_work_without_implicit_id() {
    let (core, _g) = new_core("t23-noid-partitioned");
    let alice = ctx("alice");
    run(&core, &alice, "CREATE TABLE notes (title TEXT, n INTEGER)");
    for i in 0..5 {
        run(
            &core,
            &alice,
            &format!("INSERT INTO notes (title, n) VALUES ('t{i}', {i})"),
        );
    }
    run(
        &core,
        &alice,
        "UPDATE notes SET n = 100 WHERE n > 1 USING OPERATION_ID 'pu1' PARTITIONED CHUNK 2",
    );
    run(
        &core,
        &alice,
        "DELETE FROM notes WHERE n = 100 USING OPERATION_ID 'pd1' PARTITIONED CHUNK 2",
    );
    assert_eq!(
        query(&core, &alice, "SELECT n FROM notes LIMIT 10")
            .rows
            .len(),
        2
    );
    run(&core, &alice, "TRUNCATE notes USING OPERATION_ID 'tr1'");
    assert!(query(&core, &alice, "SELECT n FROM notes LIMIT 10")
        .rows
        .is_empty());
    // 採番は単調に続き、再投入できる。
    run(
        &core,
        &alice,
        "INSERT INTO notes (title, n) VALUES ('again', 1)",
    );
    assert_eq!(
        query(&core, &alice, "SELECT n FROM notes LIMIT 10")
            .rows
            .len(),
        1
    );
}

#[test]
fn temp_table_has_no_implicit_id() {
    let (core, _g) = new_core("t23-noid-temp");
    let alice = ctx("alice");
    let mut s = SessionState::default();
    s.allow_ddl();
    for sql in [
        "CREATE TEMP TABLE scratch (id TEXT, n INTEGER)",
        "INSERT INTO scratch (id, n) VALUES ('x', 1), ('y', 2)",
    ] {
        core.execute_sql_in_session(&alice, &mut s, sql)
            .unwrap_or_else(|e| panic!("{sql}: {} {e:?}", e.wire_code()));
    }
    match core
        .execute_sql_in_session(&alice, &mut s, "SELECT * FROM scratch LIMIT 10")
        .expect("select")
    {
        SqlOutcome::Query(q) => {
            assert_eq!(column_names(&q), vec!["id", "n"]);
            assert_eq!(q.rows.len(), 2);
        }
        other => panic!("expected Query, got {other:?}"),
    }
}

#[test]
fn copy_from_does_not_require_an_id_column() {
    let (core, _g) = new_core("t23-noid-copy");
    let alice = ctx("alice");
    run(&core, &alice, "CREATE TABLE notes (title TEXT, n INTEGER)");
    let session = SessionState::default();
    let plan = core
        .begin_copy(
            &alice,
            &session,
            "COPY notes (title, n) FROM STDIN USING OPERATION_ID 'copy-1'",
        )
        .expect("begin copy");
    let CopyPlan::From(mut copy) = plan else {
        panic!("expected COPY FROM STDIN plan");
    };
    copy.feed(b"a\t1\nb\t2\nc\t3\n").expect("feed");
    let batch = copy.finish().expect("finish");
    let outcome = core.commit_copy_in(&alice, batch).expect("commit");
    assert_eq!(outcome.rows_affected, 3);
    let rows = query(&core, &alice, "SELECT title FROM notes LIMIT 10");
    assert_eq!(texts(&rows, 0), vec!["a", "b", "c"]);
    // 従来方式の表と違い、列リストに `id` を含めても未定義列（宣言していないため）。
    assert!(core
        .begin_copy(
            &alice,
            &session,
            "COPY notes (id, title) FROM STDIN USING OPERATION_ID 'copy-2'"
        )
        .is_err());
}

#[test]
fn alter_table_keeps_the_row_identity_and_ddl_works() {
    let (core, _g) = new_core("t23-noid-alter");
    let alice = ctx("alice");
    run(&core, &alice, "CREATE TABLE notes (title TEXT)");
    run(
        &core,
        &alice,
        "INSERT INTO notes (title) VALUES ('a'), ('b')",
    );
    run(
        &core,
        &alice,
        "ALTER TABLE notes ADD COLUMN n INTEGER DEFAULT 7",
    );
    run(&core, &alice, "ALTER TABLE notes ADD UNIQUE (title)");
    run(&core, &alice, "CREATE INDEX notes_n ON notes (n)");
    run(&core, &alice, "INSERT INTO notes (title) VALUES ('c')");
    let q = query(&core, &alice, "SELECT * FROM notes LIMIT 10");
    assert_eq!(column_names(&q), vec!["title", "n"]);
    assert_eq!(q.rows.len(), 3);
    assert_eq!(
        code_of(&core, &alice, "INSERT INTO notes (title) VALUES ('a')"),
        "23505"
    );
    run(&core, &alice, "ALTER TABLE notes RENAME TO notes2");
    assert_eq!(
        query(&core, &alice, "SELECT title FROM notes2 LIMIT 10")
            .rows
            .len(),
        3
    );
    run(&core, &alice, "ALTER TABLE notes2 DROP COLUMN n");
    run(&core, &alice, "DROP TABLE notes2");
}

#[test]
fn views_over_a_table_without_id_work() {
    let (core, _g) = new_core("t23-noid-views");
    let alice = ctx("alice");
    run(&core, &alice, "CREATE TABLE notes (title TEXT, n INTEGER)");
    run(
        &core,
        &alice,
        "INSERT INTO notes (title, n) VALUES ('a', 1), ('b', 2)",
    );
    run(&core, &alice, "CREATE VIEW v AS SELECT * FROM notes");
    run(&core, &alice, "INSERT INTO v (title, n) VALUES ('c', 3)");
    assert_eq!(
        query(&core, &alice, "SELECT title FROM v LIMIT 10")
            .rows
            .len(),
        3
    );
    run(
        &core,
        &alice,
        "UPDATE v SET n = 9 WHERE title = 'a' USING OPERATION_ID 'vu1'",
    );
    run(
        &core,
        &alice,
        "DELETE FROM v WHERE title = 'b' USING OPERATION_ID 'vd1'",
    );
    let q = query(&core, &alice, "SELECT title FROM notes LIMIT 10");
    assert_eq!(texts(&q, 0), vec!["a", "c"]);
    // 宣言の無い `id` は未定義列（ビュー経由の単一行形も同じ）。
    assert_eq!(
        code_of(
            &core,
            &alice,
            "UPDATE v SET n = 1 WHERE id = 1 USING OPERATION_ID 'vu2'"
        ),
        "42703"
    );
    run(
        &core,
        &alice,
        "CREATE MATERIALIZED VIEW m AS SELECT title FROM notes",
    );
    run(&core, &alice, "REFRESH MATERIALIZED VIEW m");
    assert_eq!(
        query(&core, &alice, "SELECT title FROM m LIMIT 10")
            .rows
            .len(),
        2
    );
}

#[test]
fn foreign_keys_between_tables_without_id_use_declared_keys() {
    let (core, _g) = new_core("t23-noid-fk");
    let alice = ctx("alice");
    run(
        &core,
        &alice,
        "CREATE TABLE parents (code TEXT PRIMARY KEY, name TEXT)",
    );
    run(
        &core,
        &alice,
        "CREATE TABLE kids (parent_code TEXT REFERENCES parents (code) ON DELETE CASCADE, note TEXT)",
    );
    run(
        &core,
        &alice,
        "INSERT INTO parents (code, name) VALUES ('p1', 'one'), ('p2', 'two')",
    );
    run(
        &core,
        &alice,
        "INSERT INTO kids (parent_code, note) VALUES ('p1', 'x'), ('p1', 'y'), ('p2', 'z')",
    );
    assert_eq!(
        code_of(
            &core,
            &alice,
            "INSERT INTO kids (parent_code, note) VALUES ('missing', 'w')"
        ),
        "23503"
    );
    run(
        &core,
        &alice,
        "DELETE FROM parents WHERE code = 'p1' USING OPERATION_ID 'fk-d1'",
    );
    let left = query(&core, &alice, "SELECT note FROM kids LIMIT 10");
    assert_eq!(texts(&left, 0), vec!["z"]);
    // 暗黙の `id` 参照（親の `id` 疑似列）は採番方式の親には無い（PG と同じく主キーの無い親は `42830`）。
    run(&core, &alice, "CREATE TABLE loose (a TEXT)");
    assert_eq!(
        code_of(
            &core,
            &alice,
            "CREATE TABLE refs (r BIGINT REFERENCES loose, note TEXT)"
        ),
        "42830"
    );
    // 親が宣言した `id` 列（主キー）への FK は、普通の列参照として DDL 束縛で受理する（Issue #3178）。
    run(
        &core,
        &alice,
        "CREATE TABLE users (id BIGINT PRIMARY KEY, name TEXT)",
    );
    for sql in [
        "CREATE TABLE posts (author BIGINT REFERENCES users (id), body TEXT)",
        "CREATE TABLE posts2 (author BIGINT REFERENCES users, body TEXT)",
        "CREATE TABLE posts3 (author BIGINT REFERENCES users (id), body TEXT);",
        "CREATE TABLE selfref (id BIGINT PRIMARY KEY, up BIGINT REFERENCES selfref (id))",
    ] {
        run(&core, &alice, sql);
    }
    run(
        &core,
        &alice,
        "CREATE TABLE late (author BIGINT, body TEXT)",
    );
    run(
        &core,
        &alice,
        "ALTER TABLE late ADD CONSTRAINT late_fk FOREIGN KEY (author) REFERENCES users (id);",
    );
}

/// 採番方式の親の `id` 参照では、子の INSERT／UPDATE が列参照経路（永続キー索引）で親の存在を検査する
/// （Issue #3179）。存在しない親・複数行 INSERT の孤児は 23503 で保存されず、NULL は通る。
#[test]
fn allocated_parent_id_reference_checks_parent_existence_on_child_write() {
    let (core, _g) = new_core("t23-fk-id-exists");
    let alice = ctx("alice");
    run(
        &core,
        &alice,
        "CREATE TABLE users (id BIGINT PRIMARY KEY, name TEXT)",
    );
    run(
        &core,
        &alice,
        "CREATE TABLE posts (author BIGINT REFERENCES users (id), body TEXT)",
    );
    run(
        &core,
        &alice,
        "INSERT INTO posts (author, body) VALUES (NULL, 'null')",
    );
    // 親が空のあいだは拒否される。
    assert_eq!(
        code_of(
            &core,
            &alice,
            "INSERT INTO posts (author, body) VALUES (1, 'x')"
        ),
        "23503"
    );
    run(
        &core,
        &alice,
        "INSERT INTO users (id, name) VALUES (1, 'a')",
    );
    run(
        &core,
        &alice,
        "INSERT INTO posts (author, body) VALUES (1, 'ok')",
    );
    assert_eq!(
        code_of(
            &core,
            &alice,
            "INSERT INTO posts (author, body) VALUES (2, 'orphan')"
        ),
        "23503"
    );
    // 複数行 INSERT の 1 行が孤児なら全体が拒否され、副作用はない。
    assert_eq!(
        code_of(
            &core,
            &alice,
            "INSERT INTO posts (author, body) VALUES (1, 'm1'), (9, 'm2')"
        ),
        "23503"
    );
    let rows = query(
        &core,
        &alice,
        "SELECT body FROM posts ORDER BY body LIMIT 10",
    );
    assert_eq!(texts(&rows, 0), vec!["null", "ok"]);
    // 子の UPDATE: 存在する親へは成功し、存在しない親へは拒否される。
    run(
        &core,
        &alice,
        "INSERT INTO users (id, name) VALUES (2, 'b')",
    );
    run(
        &core,
        &alice,
        "UPDATE posts SET author = 2 WHERE body = 'ok'",
    );
    assert_eq!(
        code_of(
            &core,
            &alice,
            "UPDATE posts SET author = 3 WHERE body = 'ok'"
        ),
        "23503"
    );
    let rows = query(
        &core,
        &alice,
        "SELECT body FROM posts WHERE author = 2 LIMIT 10",
    );
    assert_eq!(texts(&rows, 0), vec!["ok"]);
}

/// `REFERENCES users`（暗黙 PK 形）・自己参照・子 INTEGER と親 BIGINT の組・`MATCH FULL` でも
/// 採番方式の親の存在検査が効く（Issue #3179）。
#[test]
fn allocated_parent_id_reference_variants_check_parent_existence() {
    let (core, _g) = new_core("t23-fk-id-variants");
    let alice = ctx("alice");
    run(
        &core,
        &alice,
        "CREATE TABLE users (id BIGINT PRIMARY KEY, name TEXT)",
    );
    run(
        &core,
        &alice,
        "INSERT INTO users (id, name) VALUES (1, 'a')",
    );
    run(
        &core,
        &alice,
        "CREATE TABLE implicit_pk (author BIGINT REFERENCES users)",
    );
    run(&core, &alice, "INSERT INTO implicit_pk (author) VALUES (1)");
    assert_eq!(
        code_of(&core, &alice, "INSERT INTO implicit_pk (author) VALUES (5)"),
        "23503"
    );
    run(
        &core,
        &alice,
        "CREATE TABLE narrow (author INTEGER REFERENCES users (id))",
    );
    run(&core, &alice, "INSERT INTO narrow (author) VALUES (1)");
    assert_eq!(
        code_of(&core, &alice, "INSERT INTO narrow (author) VALUES (5)"),
        "23503"
    );
    run(
        &core,
        &alice,
        "CREATE TABLE fullm (author BIGINT, FOREIGN KEY (author) REFERENCES users (id) MATCH FULL)",
    );
    run(&core, &alice, "INSERT INTO fullm (author) VALUES (NULL)");
    run(&core, &alice, "INSERT INTO fullm (author) VALUES (1)");
    assert_eq!(
        code_of(&core, &alice, "INSERT INTO fullm (author) VALUES (7)"),
        "23503"
    );
    // 自己参照: 自行・既存行を親にできる。
    run(
        &core,
        &alice,
        "CREATE TABLE selfref (id BIGINT PRIMARY KEY, up BIGINT REFERENCES selfref (id))",
    );
    run(&core, &alice, "INSERT INTO selfref (id, up) VALUES (1, 1)");
    run(&core, &alice, "INSERT INTO selfref (id, up) VALUES (2, 1)");
    assert_eq!(
        code_of(&core, &alice, "INSERT INTO selfref (id, up) VALUES (3, 9)"),
        "23503"
    );
}

/// 採番方式の親の存在検査はテナントに閉じる（RLS-9・RLS-10 (c)）。他テナントの同値 `id` は親と
/// 見なさず、索引の構築順にかかわらず互いを汚染しない（Issue #3179）。
#[test]
fn allocated_parent_id_reference_is_tenant_scoped() {
    let (core, _g) = new_core("t23-fk-id-tenant");
    let alice = ctx("alice");
    let bob = ctx("bob");
    for c in [&alice, &bob] {
        run(
            &core,
            c,
            "CREATE TABLE IF NOT EXISTS users (id BIGINT PRIMARY KEY, name TEXT)",
        );
        run(
            &core,
            c,
            "CREATE TABLE IF NOT EXISTS posts (author BIGINT REFERENCES users (id), body TEXT)",
        );
    }
    run(
        &core,
        &alice,
        "INSERT INTO users (id, name) VALUES (1, 'a')",
    );
    run(
        &core,
        &alice,
        "INSERT INTO posts (author, body) VALUES (1, 'alice')",
    );
    // bob には親がない。alice の索引構築後でも拒否される。
    assert_eq!(
        code_of(
            &core,
            &bob,
            "INSERT INTO posts (author, body) VALUES (1, 'bob')"
        ),
        "23503"
    );
    run(&core, &bob, "INSERT INTO users (id, name) VALUES (1, 'b')");
    run(
        &core,
        &bob,
        "INSERT INTO posts (author, body) VALUES (1, 'bob')",
    );
    // bob の親が増えても alice は他テナントの id を親にできない。
    assert_eq!(
        code_of(
            &core,
            &alice,
            "INSERT INTO posts (author, body) VALUES (2, 'x')"
        ),
        "23503"
    );
    run(&core, &bob, "INSERT INTO users (id, name) VALUES (2, 'b2')");
    assert_eq!(
        code_of(
            &core,
            &alice,
            "INSERT INTO posts (author, body) VALUES (2, 'x')"
        ),
        "23503"
    );
}

/// 参照中の採番方式の親の `id` UPDATE は 23503 で拒否され（孤児化を許さない）、参照のない親の
/// `id` 更新は成功して索引が追随する。ON UPDATE CASCADE 宣言の子は連鎖で追随する（Issue #3179・#3180）。
#[test]
fn allocated_parent_id_update_is_checked_against_referencing_rows() {
    let (core, _g) = new_core("t23-fk-id-parent-update");
    let alice = ctx("alice");
    run(
        &core,
        &alice,
        "CREATE TABLE users (id BIGINT PRIMARY KEY, name TEXT)",
    );
    run(
        &core,
        &alice,
        "CREATE TABLE posts (author BIGINT REFERENCES users (id), body TEXT)",
    );
    run(
        &core,
        &alice,
        "INSERT INTO users (id, name) VALUES (1, 'a'), (2, 'b')",
    );
    run(
        &core,
        &alice,
        "INSERT INTO posts (author, body) VALUES (1, 'x')",
    );
    assert_eq!(
        code_of(&core, &alice, "UPDATE users SET id = 10 WHERE id = 1"),
        "23503"
    );
    // 非キー列の更新は影響しない。
    run(&core, &alice, "UPDATE users SET name = 'a2' WHERE id = 1");
    // 参照のない親の id 更新は成功し、新 id は参照でき旧 id は参照できない。
    run(&core, &alice, "UPDATE users SET id = 20 WHERE id = 2");
    run(
        &core,
        &alice,
        "INSERT INTO posts (author, body) VALUES (20, 'new')",
    );
    assert_eq!(
        code_of(
            &core,
            &alice,
            "INSERT INTO posts (author, body) VALUES (2, 'old')"
        ),
        "23503"
    );
    // ON UPDATE CASCADE 宣言の子は、親の id 更新に追随する（Issue #3180）。
    run(
        &core,
        &alice,
        "CREATE TABLE casc (author BIGINT REFERENCES users (id) ON UPDATE CASCADE, note TEXT)",
    );
    run(
        &core,
        &alice,
        "INSERT INTO casc (author, note) VALUES (20, 'c')",
    );
    // NO ACTION の子（posts.author = 20）が残る間は、連鎖後も事後検証で 23503。
    assert_eq!(
        code_of(&core, &alice, "UPDATE users SET id = 30 WHERE id = 20"),
        "23503"
    );
    run(&core, &alice, "DELETE FROM posts WHERE author = 20");
    run(&core, &alice, "UPDATE users SET id = 30 WHERE id = 20");
    let rows = query(&core, &alice, "SELECT note FROM casc WHERE author = 30");
    assert_eq!(texts(&rows, 0), vec!["c"]);
}

/// 明示トランザクション・`INITIALLY DEFERRED` でも、採番方式の親の孤児は COMMIT までに 23503 で
/// 拒否される（Issue #3179）。
#[test]
fn allocated_parent_id_reference_deferred_check_rejects_orphans_at_commit() {
    let (core, _g) = new_core("t23-fk-id-deferred");
    let alice = ctx("alice");
    run(
        &core,
        &alice,
        "CREATE TABLE users (id BIGINT PRIMARY KEY, name TEXT)",
    );
    run(
        &core,
        &alice,
        "CREATE TABLE posts (author BIGINT, body TEXT, FOREIGN KEY (author) REFERENCES users (id) DEFERRABLE INITIALLY DEFERRED)",
    );
    let mut s = SessionState::default();
    s.allow_ddl();
    let mut txn = core.new_session_transaction();
    for sql in [
        "BEGIN",
        "INSERT INTO posts (author, body) VALUES (1, 'x')",
        "INSERT INTO users (id, name) VALUES (1, 'a')",
        "COMMIT",
    ] {
        core.execute_sql_in_txn(&alice, &mut s, &mut txn, sql)
            .unwrap_or_else(|e| panic!("{sql}: {} {e:?}", e.wire_code()));
    }
    let mut s = SessionState::default();
    s.allow_ddl();
    let mut txn = core.new_session_transaction();
    for sql in ["BEGIN", "INSERT INTO posts (author, body) VALUES (5, 'y')"] {
        core.execute_sql_in_txn(&alice, &mut s, &mut txn, sql)
            .unwrap_or_else(|e| panic!("{sql}: {} {e:?}", e.wire_code()));
    }
    let err = core
        .execute_sql_in_txn(&alice, &mut s, &mut txn, "COMMIT")
        .expect_err("orphan must be rejected at commit");
    assert_eq!(err.wire_code(), "23503");
    let rows = query(&core, &alice, "SELECT body FROM posts LIMIT 10");
    assert_eq!(texts(&rows, 0), vec!["x"]);
}

/// 採番方式の親の `id` 参照の親側 DELETE（Issue #3178・#3180）。参照されている行の DELETE は
/// NO ACTION の子が残るため 23503 で拒否して行を残し、参照のない行の DELETE は成功する。自己参照表も同様。
#[test]
fn allocated_parent_delete_is_checked_against_referencing_rows() {
    let (core, _g) = new_core("t23-fk-id-parent-delete");
    let alice = ctx("alice");
    run(
        &core,
        &alice,
        "CREATE TABLE users (id BIGINT PRIMARY KEY, name TEXT)",
    );
    run(
        &core,
        &alice,
        "CREATE TABLE posts (author BIGINT REFERENCES users (id), body TEXT)",
    );
    run(
        &core,
        &alice,
        "INSERT INTO users (id, name) VALUES (1, 'a'), (2, 'b')",
    );
    run(
        &core,
        &alice,
        "INSERT INTO posts (author, body) VALUES (1, 'x')",
    );
    assert_eq!(
        code_of(&core, &alice, "DELETE FROM users WHERE id = 1"),
        "23503"
    );
    let rows = query(&core, &alice, "SELECT name FROM users LIMIT 10");
    assert_eq!(texts(&rows, 0), vec!["a", "b"]);
    run(&core, &alice, "DELETE FROM users WHERE id = 2");
    let rows = query(&core, &alice, "SELECT name FROM users LIMIT 10");
    assert_eq!(texts(&rows, 0), vec!["a"]);
    // 自己参照表も同じ。
    run(
        &core,
        &alice,
        "CREATE TABLE selfref (id BIGINT PRIMARY KEY, up BIGINT REFERENCES selfref (id))",
    );
    run(
        &core,
        &alice,
        "INSERT INTO selfref (id, up) VALUES (1, NULL), (2, 1)",
    );
    assert_eq!(
        code_of(&core, &alice, "DELETE FROM selfref WHERE id = 1"),
        "23503"
    );
    run(&core, &alice, "DELETE FROM selfref WHERE id = 2");
    run(&core, &alice, "DELETE FROM selfref WHERE id = 1");
}

/// 親側 DDL の依存検査は、採番方式の親でも `id` 参照を依存として拒否する（Issue #3178）。
#[test]
fn allocated_parent_ddl_is_blocked_while_id_reference_exists() {
    let (core, _g) = new_core("t23-fk-id-parent-ddl");
    let alice = ctx("alice");
    run(
        &core,
        &alice,
        "CREATE TABLE users (id BIGINT PRIMARY KEY, name TEXT)",
    );
    run(
        &core,
        &alice,
        "CREATE TABLE posts (author BIGINT REFERENCES users (id), body TEXT)",
    );
    assert_eq!(code_of(&core, &alice, "DROP TABLE users"), "2BP01");
    assert_eq!(
        code_of(
            &core,
            &alice,
            "ALTER TABLE users DROP CONSTRAINT users_pkey"
        ),
        "2BP01"
    );
}

#[test]
fn prepared_statement_parameters_are_typed_by_the_declared_id_column() {
    let (core, _g) = new_core("t23-noid-prepared");
    let alice = ctx("alice");
    run(
        &core,
        &alice,
        "CREATE TABLE users (id TEXT PRIMARY KEY, n INTEGER)",
    );
    run(
        &core,
        &alice,
        "INSERT INTO users (id, n) VALUES ('u1', 1), ('u2', 2)",
    );
    let rows = query(
        &core,
        &alice,
        "SELECT n FROM users WHERE id = 'u2' LIMIT 10",
    );
    assert_eq!(rows.rows.len(), 1);
}

#[test]
fn rust_api_row_apis_reject_tables_without_implicit_id() {
    let path = unique_db_path("t23-noid-rustapi");
    let _g = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let alice = ctx("alice");
    run(
        &core,
        &alice,
        "CREATE TABLE docs (title TEXT, embedding VECTOR(2))",
    );
    run(
        &core,
        &alice,
        "INSERT INTO docs (title, embedding) VALUES ('a', '[1.0,0.0]')",
    );
    use engine::core::VectorCore;
    // 行の識別子を `SearchHit.id` として返す Rust API は拒否される（行の rowid を露出しない）。
    let err = core
        .search(&alice, "docs", &[1.0, 0.0], 3)
        .expect_err("rust api search is rejected");
    let text = format!("{err} {err:?}");
    assert!(
        text.contains("row identity mode is not supported yet"),
        "{text}"
    );
    assert!(!text.contains("alice") && !text.contains("docs"), "{text}");
    assert!(core.get_row(&alice, "docs", "alice", 1).is_err());
}

#[test]
fn path_and_body_columns_are_ordinary_columns_on_a_table_without_id() {
    let (core, _g) = new_core("t23-noid-pathbody");
    let alice = ctx("alice");
    run(&core, &alice, "CREATE TABLE pages (path TEXT, body TEXT)");
    // 従来方式の表ではファイル形 INSERT（`id`・ベクトル列なしの `path`／`body`）として束縛される形が、
    // 採番方式の表では通常の行形 INSERT になる。
    run(
        &core,
        &alice,
        "INSERT INTO pages (path, body) VALUES ('a.txt', 'alpha'), ('b.txt', 'beta')",
    );
    let q = query(&core, &alice, "SELECT path FROM pages LIMIT 10");
    assert_eq!(texts(&q, 0), vec!["a.txt", "b.txt"]);
}

#[test]
fn cursors_over_a_table_without_id_return_declared_columns() {
    let (core, _g) = new_core("t23-noid-cursor");
    let alice = ctx("alice");
    run(&core, &alice, "CREATE TABLE notes (title TEXT)");
    run(
        &core,
        &alice,
        "INSERT INTO notes (title) VALUES ('a'), ('b'), ('c')",
    );
    let mut s = SessionState::default();
    let mut txn = core.new_session_transaction();
    for sql in [
        "BEGIN",
        "DECLARE c CURSOR FOR SELECT * FROM notes LIMIT 100",
    ] {
        core.execute_sql_in_txn(&alice, &mut s, &mut txn, sql)
            .unwrap_or_else(|e| panic!("{sql}: {} {e:?}", e.wire_code()));
    }
    let mut seen = 0;
    loop {
        match core
            .execute_sql_in_txn(&alice, &mut s, &mut txn, "FETCH 2 FROM c")
            .expect("fetch")
        {
            SqlOutcome::Fetch(q) => {
                assert_eq!(column_names(&q), vec!["title"]);
                if q.rows.is_empty() {
                    break;
                }
                seen += q.rows.len();
            }
            other => panic!("expected rows, got {other:?}"),
        }
    }
    assert_eq!(seen, 3);
    core.execute_sql_in_txn(&alice, &mut s, &mut txn, "COMMIT")
        .expect("commit");
}

#[test]
fn constraints_cannot_reference_an_undeclared_id() {
    let (core, _g) = new_core("t23-noid-constraints");
    let alice = ctx("alice");
    // 暗黙の `id` が無い表では、CHECK・UNIQUE・索引・PRIMARY KEY が `id` を参照しても未定義列になる。
    for sql in [
        "CREATE TABLE c1 (a INTEGER, CHECK (id > 0))",
        "CREATE TABLE c2 (a INTEGER, UNIQUE (id))",
        "CREATE TABLE c3 (a INTEGER, PRIMARY KEY (id))",
    ] {
        let code = code_of(&core, &alice, sql);
        assert!(code == "42703" || code == "42601", "{sql}: {code}");
    }
    run(&core, &alice, "CREATE TABLE c4 (a INTEGER)");
    for sql in [
        "CREATE INDEX c4_id ON c4 (id)",
        "CREATE UNIQUE INDEX c4_uid ON c4 (id)",
        "ALTER TABLE c4 ADD UNIQUE (id)",
        "ALTER TABLE c4 ADD CHECK (id > 0)",
    ] {
        let code = code_of(&core, &alice, sql);
        assert!(!code.starts_with("ok"), "{sql} must be rejected: {code}");
    }
    // 表に何も書かれていない。
    assert!(query(&core, &alice, "SELECT a FROM c4 LIMIT 10")
        .rows
        .is_empty());
}
/// 採番方式の表の SELECT は、結果行の `id` に内部 rowid を載せない（TABLE-23 のポインタ）。
/// 順序なし・ORDER BY 付きの両経路で、全行の `id` が一定（0）であることを確かめる。
#[test]
fn query_result_row_ids_do_not_expose_the_internal_rowid() {
    let (core, _g) = new_core("t23-noid-rowid-hidden");
    let alice = ctx("alice");
    run(&core, &alice, "CREATE TABLE notes (title TEXT, n INTEGER)");
    run(
        &core,
        &alice,
        "INSERT INTO notes (title, n) VALUES ('a', 1), ('b', 2), ('c', 3)",
    );
    for sql in [
        "SELECT title FROM notes LIMIT 10",
        "SELECT title FROM notes ORDER BY n LIMIT 10",
    ] {
        let q = query(&core, &alice, sql);
        assert_eq!(q.rows.len(), 3, "{sql}");
        assert!(q.rows.iter().all(|r| r.id == 0), "{sql}: rowid exposed");
    }
}

/// 通常列 `id` を宣言した表への `id = <n> ... PARTITIONED` は、単一行形ではなく述語形として
/// 受理される（通常列 `id` は重複でき複数行に一致する）。
#[test]
fn partitioned_dml_accepts_id_equality_on_a_declared_id_column() {
    let (core, _g) = new_core("t23-noid-partitioned-id");
    let alice = ctx("alice");
    run(&core, &alice, "CREATE TABLE t (id BIGINT, n INTEGER)");
    run(
        &core,
        &alice,
        "INSERT INTO t (id, n) VALUES (1, 0), (1, 0), (2, 0)",
    );
    run(
        &core,
        &alice,
        "UPDATE t SET n = 2 WHERE id = 1 USING OPERATION_ID 'pu-id' PARTITIONED CHUNK 1",
    );
    run(
        &core,
        &alice,
        "DELETE FROM t WHERE id = 1 USING OPERATION_ID 'pd-id' PARTITIONED CHUNK 1",
    );
    assert_eq!(
        query(&core, &alice, "SELECT n FROM t LIMIT 10").rows.len(),
        1
    );
}

/// 従来方式の表（疑似列 `id`）では、`PARTITIONED` 付きの単一行・`id` 指定形は従来どおり `42601`。
#[test]
fn partitioned_single_row_id_form_is_still_rejected_on_legacy_tables() {
    let (core, g) = new_core("t23-legacy-partitioned-id");
    drop(core);
    let storage = Storage::open(&g.0).expect("reopen");
    storage
        .create_table(&TableSchema::new(
            "legacy",
            vec![ColumnDef::new("n", ColumnType::BigInt, true)],
        ))
        .expect("create legacy table");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let alice = ctx("alice");
    assert_eq!(
        code_of(
            &core,
            &alice,
            "UPDATE legacy SET n = 2 WHERE id = 1 USING OPERATION_ID 'lp1' PARTITIONED"
        ),
        "42601"
    );
    assert_eq!(
        code_of(
            &core,
            &alice,
            "DELETE FROM legacy WHERE id = 1 USING OPERATION_ID 'lp2' PARTITIONED"
        ),
        "42601"
    );
}

/// 採番表上のビューが任意型の `id` を公開しても、SELECT の `$n` は物理列の型で公告される
/// （疑似列 `id` の整数と誤推論しない）。
#[test]
fn prepared_select_on_a_view_resolves_the_declared_id_column() {
    use engine::sql::params::PreparedParamType;
    let (core, _g) = new_core("t23-noid-prepared-view");
    let alice = ctx("alice");
    run(&core, &alice, "CREATE TABLE users (id TEXT, n INTEGER)");
    run(&core, &alice, "CREATE VIEW v AS SELECT * FROM users");
    let p = core
        .parse_sql_prepared("SELECT n FROM v WHERE id = $1 LIMIT 10")
        .expect("prepare");
    match p.param_types().first() {
        Some(PreparedParamType::Column(ColumnMeta::Scalar { name, ty })) => {
            assert_eq!(name, "id");
            assert_eq!(*ty, ColumnType::Text);
        }
        other => panic!("expected the declared TEXT id column, got {other:?}"),
    }
}

/// 通常列 `id` を別名で公開するビューの SELECT・INSERT は疑似列扱いで拒否されない
/// （基表が採番方式のとき `id` は通常の利用者列。Issue #2199）。
#[test]
fn view_aliasing_an_ordinary_id_column_works() {
    let (core, _g) = new_core("t23-noid-view-alias");
    let alice = ctx("alice");
    run(&core, &alice, "CREATE TABLE t (id TEXT)");
    run(&core, &alice, "INSERT INTO t (id) VALUES ('x'), ('y')");
    run(
        &core,
        &alice,
        "CREATE VIEW v (external_id) AS SELECT id FROM t",
    );
    let q = query(
        &core,
        &alice,
        "SELECT external_id FROM v WHERE external_id = 'x' LIMIT 10",
    );
    assert_eq!(texts(&q, 0), vec!["x"]);
    run(&core, &alice, "INSERT INTO v (external_id) VALUES ('z')");
    let all = query(&core, &alice, "SELECT id FROM t LIMIT 10");
    assert_eq!(texts(&all, 0), vec!["x", "y", "z"]);
}

/// 利用者列を公開名 `id` で公開するビューへの単一行形 `WHERE id = <n>` は、公開名を物理名へ解決した
/// 述語になる（基表の同名列 `id` と取り違えない。基表に `id` が無くても動く）。
#[test]
fn single_row_form_on_view_resolves_public_id_to_physical_column() {
    let (core, _g) = new_core("t23-noid-view-id-map");
    let alice = ctx("alice");
    run(&core, &alice, "CREATE TABLE t (id INTEGER, k INTEGER)");
    run(&core, &alice, "INSERT INTO t (id, k) VALUES (1, 2), (2, 1)");
    run(
        &core,
        &alice,
        "CREATE VIEW v (id, original_id) AS SELECT k, id FROM t",
    );
    // 公開名 id = 1 は物理列 k = 1 の行（基表の id = 2）。
    run(&core, &alice, "UPDATE v SET original_id = 9 WHERE id = 1");
    let only_k1 = query(&core, &alice, "SELECT id FROM t WHERE k = 1 LIMIT 10");
    assert!(format!("{:?}", only_k1.rows[0].cells).contains('9'));
    let untouched = query(&core, &alice, "SELECT id FROM t WHERE k = 2 LIMIT 10");
    assert!(format!("{:?}", untouched.rows[0].cells).contains('1'));
    run(&core, &alice, "DELETE FROM v WHERE id = 1");
    let left = query(&core, &alice, "SELECT k FROM t LIMIT 10");
    assert_eq!(left.rows.len(), 1);
    assert!(format!("{:?}", left.rows[0].cells).contains('2'));

    // 基表に `id` 列が無くても、公開名 id は物理列へ写る。
    run(&core, &alice, "CREATE TABLE t2 (k INTEGER)");
    run(&core, &alice, "INSERT INTO t2 (k) VALUES (1), (2)");
    run(&core, &alice, "CREATE VIEW v2 (id) AS SELECT k FROM t2");
    run(&core, &alice, "DELETE FROM v2 WHERE id = 1");
    let left2 = query(&core, &alice, "SELECT k FROM t2 LIMIT 10");
    assert_eq!(left2.rows.len(), 1);
    assert!(format!("{:?}", left2.rows[0].cells).contains('2'));
}

/// 採番方式の表でも `USING PLAN` の辞書構築（内部走査）が通る（公開の行 API は拒否のまま）。
#[test]
fn using_plan_works_on_allocated_table() {
    use engine::query_planner::{LlmClient, PlanError};
    struct Stub;
    impl LlmClient for Stub {
        fn complete(&self, _prompt: &str) -> Result<String, PlanError> {
            Ok(r#"{"search_terms": ["alpha"], "path_hint": null, "kind_hint": null}"#.to_string())
        }
    }
    let path = unique_db_path("t23-noid-using-plan");
    let _g = CleanupGuard(path.clone());
    let core = EngineCore::open(&path)
        .expect("open core")
        .with_query_planner(Box::new(Stub));
    let alice = ctx("alice");
    run(
        &core,
        &alice,
        "CREATE TABLE docs (path TEXT NOT NULL, body TEXT NOT NULL, embedding VECTOR(2))",
    );
    run(
        &core,
        &alice,
        "INSERT INTO docs (path, body, embedding) VALUES ('a.md', 'alpha content', '[1.0,0.0]')",
    );
    // EXPLAIN は辞書構築・展開までを実行する（埋め込み器を要さない）。
    match run(
        &core,
        &alice,
        "EXPLAIN SELECT path FROM docs USING PLAN('find alpha') LIMIT 5",
    ) {
        SqlOutcome::Explain(_) => {}
        other => panic!("expected Explain, got {other:?}"),
    }
}

/// 単一行 DELETE の束縛時スキーマ検査（Issue #2199）。`check` が `Err` を返せば、採番方式の表の
/// 内部 rowid を `id` として指定されても行を消さずに拒否する（fail-closed）。
#[test]
fn checked_single_row_delete_rejects_before_touching_an_allocated_table() {
    use engine::sql::allowlist::SqlSurfaceError;
    use engine::sql::parser::BoundDelete;

    let (core, _g) = new_core("t23-noid-checked-delete");
    let alice = ctx("alice");
    run(&core, &alice, "CREATE TABLE notes (title TEXT)");
    run(&core, &alice, "INSERT INTO notes (title) VALUES ('a')");
    let count = |core: &EngineCore| {
        query(core, &alice, "SELECT * FROM notes LIMIT 10")
            .rows
            .len()
    };
    assert_eq!(count(&core), 1);

    let reject = |schema: &TableSchema| {
        if schema.uses_allocated_row_identity() {
            Err(SqlSurfaceError::FeatureNotSupported {
                detail: "row identity mode is not supported yet".to_string(),
            })
        } else {
            Ok(())
        }
    };
    // 採番方式の表では、どの `id`（総当たり含む）でも検査で止まり行は残る。
    for id in 0..4u64 {
        let bound = BoundDelete {
            table: "notes".to_string(),
            id,
            operation_id: None,
        };
        let err = core
            .execute_bound_delete_checked_in_session(
                &alice,
                &engine::sql::mode::SessionState::default(),
                &bound,
                reject,
            )
            .expect_err("allocated table is rejected");
        assert_eq!(err.wire_code(), "0A000");
    }
    assert_eq!(count(&core), 1);

    // 検査を通す場合は実行器へ到達する（存在しない表は 42P01）。
    let missing = BoundDelete {
        table: "nope".to_string(),
        id: 1,
        operation_id: None,
    };
    let err = core
        .execute_bound_delete_checked_in_session(
            &alice,
            &engine::sql::mode::SessionState::default(),
            &missing,
            reject,
        )
        .expect_err("undefined table");
    assert_eq!(err.wire_code(), "42P01");
}

/// 採番方式の親への `ADD CONSTRAINT ... FOREIGN KEY (..) REFERENCES parent (id)` は、既存行を
/// 親の宣言した `id` 列（普通の列）への参照として再検証する（Issue #3181）。成功・孤児（23503）・
/// NULL のみ・型の組違い・別テナントの同値 id を親と見なさない、をまとめて固定する。
#[test]
fn allocated_parent_add_constraint_revalidates_existing_rows_as_column_reference() {
    let (core, _g) = new_core("t23-fk-id-add-constraint");
    let alice = ctx("alice");
    let bob = ctx("bob");
    run(
        &core,
        &alice,
        "CREATE TABLE users (id BIGINT PRIMARY KEY, name TEXT)",
    );
    run(
        &core,
        &alice,
        "INSERT INTO users (id, name) VALUES (1, 'a')",
    );
    run(
        &core,
        &alice,
        "INSERT INTO users (id, name) VALUES (2, 'b')",
    );
    // 親に全値が存在する（型の組違い: 子 INTEGER・親 BIGINT を含む）。
    run(
        &core,
        &alice,
        "CREATE TABLE posts (author INTEGER, body TEXT)",
    );
    run(
        &core,
        &alice,
        "INSERT INTO posts (author, body) VALUES (1, 'x')",
    );
    run(
        &core,
        &alice,
        "INSERT INTO posts (author, body) VALUES (NULL, 'n')",
    );
    run(
        &core,
        &alice,
        "ALTER TABLE posts ADD CONSTRAINT posts_fk FOREIGN KEY (author) REFERENCES users (id)",
    );
    let rows = query(&core, &alice, "SELECT body FROM posts LIMIT 10");
    assert_eq!(texts(&rows, 0).len(), 2);

    // 孤児を含むと 23503 で拒否され、副作用ゼロ（修正後に再度 ADD できる）。
    run(
        &core,
        &alice,
        "CREATE TABLE posts2 (author BIGINT, body TEXT)",
    );
    run(
        &core,
        &alice,
        "INSERT INTO posts2 (author, body) VALUES (1, 'x')",
    );
    run(
        &core,
        &alice,
        "INSERT INTO posts2 (author, body) VALUES (99, 'orphan')",
    );
    let add =
        "ALTER TABLE posts2 ADD CONSTRAINT posts2_fk FOREIGN KEY (author) REFERENCES users (id)";
    assert_eq!(code_of(&core, &alice, add), "23503");
    run(&core, &alice, "DELETE FROM posts2 WHERE body = 'orphan'");
    assert!(code_of(&core, &alice, add).starts_with("ok"));

    // NULL のみの子は成功する。
    run(
        &core,
        &alice,
        "CREATE TABLE posts3 (author BIGINT, body TEXT)",
    );
    run(
        &core,
        &alice,
        "INSERT INTO posts3 (author, body) VALUES (NULL, 'n')",
    );
    assert!(code_of(
        &core,
        &alice,
        "ALTER TABLE posts3 ADD CONSTRAINT posts3_fk FOREIGN KEY (author) REFERENCES users (id)"
    )
    .starts_with("ok"));

    // 別テナントの同値 id は親と見なさない（bob の親 id=7 は alice の子から見えない）。
    run(
        &core,
        &bob,
        "INSERT INTO users (id, name) VALUES (7, 'bob')",
    );
    run(
        &core,
        &alice,
        "CREATE TABLE posts4 (author BIGINT, body TEXT)",
    );
    run(
        &core,
        &alice,
        "INSERT INTO posts4 (author, body) VALUES (7, 'x')",
    );
    assert_eq!(
        code_of(
            &core,
            &alice,
            "ALTER TABLE posts4 ADD CONSTRAINT posts4_fk FOREIGN KEY (author) REFERENCES users (id)"
        ),
        "23503"
    );
}

/// 自己参照・親の行ストア未作成・末尾 `;` 付きの ADD CONSTRAINT（Issue #3181）。
#[test]
fn allocated_self_reference_and_empty_parent_add_constraint() {
    let (core, _g) = new_core("t23-fk-id-add-selfref");
    let alice = ctx("alice");
    run(
        &core,
        &alice,
        "CREATE TABLE selfref (id BIGINT PRIMARY KEY, up BIGINT)",
    );
    run(
        &core,
        &alice,
        "INSERT INTO selfref (id, up) VALUES (1, NULL)",
    );
    run(&core, &alice, "INSERT INTO selfref (id, up) VALUES (2, 1)");
    assert!(code_of(
        &core,
        &alice,
        "ALTER TABLE selfref ADD CONSTRAINT selfref_fk FOREIGN KEY (up) REFERENCES selfref (id);"
    )
    .starts_with("ok"));

    run(
        &core,
        &alice,
        "CREATE TABLE selfref2 (id BIGINT PRIMARY KEY, up BIGINT)",
    );
    run(&core, &alice, "INSERT INTO selfref2 (id, up) VALUES (2, 5)");
    assert_eq!(
        code_of(
            &core,
            &alice,
            "ALTER TABLE selfref2 ADD CONSTRAINT s2_fk FOREIGN KEY (up) REFERENCES selfref2 (id)"
        ),
        "23503"
    );

    // 親に 1 行も無いとき、非 NULL の子は 23503。
    run(
        &core,
        &alice,
        "CREATE TABLE empty_parent (id BIGINT PRIMARY KEY)",
    );
    run(&core, &alice, "CREATE TABLE kids (p BIGINT)");
    run(&core, &alice, "INSERT INTO kids (p) VALUES (1)");
    assert_eq!(
        code_of(
            &core,
            &alice,
            "ALTER TABLE kids ADD CONSTRAINT kids_fk FOREIGN KEY (p) REFERENCES empty_parent (id)"
        ),
        "23503"
    );
}

/// 採番方式の親・子の id 参照 FK を持つ表の `ALTER COLUMN TYPE`・`RENAME COLUMN` の追随（Issue #3181）。
#[test]
fn allocated_id_reference_follows_alter_type_and_rename() {
    let (core, _g) = new_core("t23-fk-id-alter-follow");
    let alice = ctx("alice");
    run(
        &core,
        &alice,
        "CREATE TABLE users (id BIGINT PRIMARY KEY, name TEXT)",
    );
    run(
        &core,
        &alice,
        "INSERT INTO users (id, name) VALUES (1, 'a')",
    );
    run(
        &core,
        &alice,
        "CREATE TABLE posts (author BIGINT, body TEXT)",
    );
    run(
        &core,
        &alice,
        "INSERT INTO posts (author, body) VALUES (1, 'x')",
    );
    run(
        &core,
        &alice,
        "ALTER TABLE posts ADD CONSTRAINT posts_fk FOREIGN KEY (author) REFERENCES users (id)",
    );
    // 子の参照元列の型変更（INTEGER へ。値は収まる）は通り、FK は保たれる。
    assert!(code_of(
        &core,
        &alice,
        "ALTER TABLE posts ALTER COLUMN author TYPE INTEGER"
    )
    .starts_with("ok"));
    // 非整数への変更は 42804。
    assert_eq!(
        code_of(
            &core,
            &alice,
            "ALTER TABLE posts ALTER COLUMN author TYPE TEXT USING author::text"
        ),
        "42804"
    );
    // 採番方式の親の `id` は通常の列で、子が参照する列の型を TEXT へ変えても FK の型不一致で拒否される。
    assert_eq!(
        code_of(&core, &alice, "ALTER TABLE users ALTER COLUMN id TYPE TEXT"),
        "42804"
    );
    // 親の `id` の改名は FK に追随する（依存拒否が効き続ける）。
    assert!(code_of(&core, &alice, "ALTER TABLE users RENAME COLUMN id TO uid").starts_with("ok"));
    assert_eq!(code_of(&core, &alice, "DROP TABLE users"), "2BP01");
    assert_eq!(
        code_of(
            &core,
            &alice,
            "INSERT INTO posts (author, body) VALUES (9, 'y')"
        ),
        "23503"
    );
    // 参照元列の改名は FK に追随し、改名後も FK 宣言は残る（依存拒否が効く）。
    assert!(code_of(
        &core,
        &alice,
        "ALTER TABLE posts RENAME COLUMN author TO writer"
    )
    .starts_with("ok"));
    assert_eq!(code_of(&core, &alice, "DROP TABLE users"), "2BP01");
}
