//! 項を待つ語（`NOT`・`OR`・`IS` など）と同じ綴りの引用付き識別子が、表名・列名・別名として
//! SELECT・INSERT・UPDATE・ビューの作成と参照で従来どおり動くことの固定（Issue #3558 の追跡。
//! 対象ビヘイビア: `docs/spec/04-behavior/sql-surface.md` SQL-25）。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::exec::Cell;
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

/// 引用付きでだけ識別子になる語（`AND`・`BY` などの予約語は引用でも識別子にできない）。
const WORDS: [&str; 10] = [
    "foo", "not", "or", "is", "in", "on", "between", "like", "as", "to",
];

fn run(core: &EngineCore, s: &mut SessionState, sql: &str) -> SqlOutcome {
    let ctx = PolicyContext::with_visibilities("alice", [Visibility::Public, Visibility::Private])
        .expect("valid tenant");
    core.execute_sql_in_session(&ctx, s, sql)
        .unwrap_or_else(|e| panic!("{sql}: {} {e}", e.wire_code()))
}

fn rows(core: &EngineCore, s: &mut SessionState, sql: &str) -> Vec<Vec<Cell>> {
    match run(core, s, sql) {
        SqlOutcome::Query(q) => q.rows.into_iter().map(|r| r.cells).collect(),
        other => panic!("{sql}: expected a query result, got {other:?}"),
    }
}

fn ints(rows: Vec<Vec<Cell>>) -> Vec<Vec<i64>> {
    rows.into_iter()
        .map(|r| {
            r.into_iter()
                .map(|c| match c {
                    Cell::Integer(n) => n as i64,
                    Cell::SignedInteger(n) => n,
                    o => panic!("unexpected cell {o:?}"),
                })
                .collect()
        })
        .collect()
}

#[test]
fn quoted_operator_words_work_as_table_column_and_alias_names() {
    let path = unique_db_path("sql25-quoted-operator-words");
    let _guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let mut s = SessionState::default();
    s.allow_ddl();
    for w in WORDS {
        run(
            &core,
            &mut s,
            &format!("CREATE TABLE \"{w}\" (id INTEGER, \"{w}\" INTEGER)"),
        );
        run(
            &core,
            &mut s,
            &format!("INSERT INTO \"{w}\" VALUES (1, 10), (2, 20)"),
        );
        run(
            &core,
            &mut s,
            &format!("INSERT INTO \"{w}\" (id, \"{w}\") VALUES (3, 30)"),
        );
        assert_eq!(
            ints(rows(
                &core,
                &mut s,
                &format!("SELECT id, \"{w}\" FROM \"{w}\" WHERE id > 1 ORDER BY id")
            )),
            vec![vec![2, 20], vec![3, 30]],
            "{w}"
        );
        assert_eq!(
            ints(rows(
                &core,
                &mut s,
                &format!(
                    "SELECT \"{w}\" AS \"{w}\" FROM \"{w}\" WHERE id = 1 OR id = 3 ORDER BY id"
                )
            )),
            vec![vec![10], vec![30]],
            "{w}"
        );
        run(
            &core,
            &mut s,
            &format!("UPDATE \"{w}\" SET \"{w}\" = 99 WHERE id = 1"),
        );
        run(
            &core,
            &mut s,
            &format!("CREATE VIEW \"v{w}\" AS SELECT id, \"{w}\" FROM \"{w}\" WHERE id > 0"),
        );
        assert_eq!(
            ints(rows(
                &core,
                &mut s,
                &format!("SELECT id, \"{w}\" FROM \"v{w}\" ORDER BY id")
            )),
            vec![vec![1, 99], vec![2, 20], vec![3, 30]],
            "{w}"
        );
    }
}

/// 引用なしの `NOT offset = 1` のように、演算子の直後の列名は引き続き列名として読まれる。
#[test]
fn unquoted_operator_context_keeps_offset_as_column() {
    let path = unique_db_path("sql25-quoted-operator-words-offset");
    let _guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let mut s = SessionState::default();
    s.allow_ddl();
    run(
        &core,
        &mut s,
        "CREATE TABLE o (id INTEGER, \"offset\" INTEGER)",
    );
    run(&core, &mut s, "INSERT INTO o VALUES (1, 1), (2, 2), (3, 3)");
    assert_eq!(
        ints(rows(
            &core,
            &mut s,
            "SELECT id FROM o WHERE NOT \"offset\" = 1 ORDER BY id"
        )),
        vec![vec![2], vec![3]]
    );
}

// ---- 権限・RLS・テナント境界（引用付きの語が `QuotedNull` のまま SELECT 経路を流れても外れない） ----

fn ctx_of(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

/// 運用者権限つきの未束縛セッション（解決テナントだけ束縛する）。
fn operator(tenant: &str) -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    assert!(s.bind_resolution_tenant(tenant));
    s
}

/// 運用者権限つきの束縛ロール `ra`（ID 1。表の所有者）。
fn owner_session(tenant: &str) -> SessionState {
    let mut s = operator(tenant);
    s.bind_role_ids(1, 1);
    s
}

/// DDL 権限の無い束縛ロール（`rb`＝ID 2、`rc`＝ID 3）。
fn role_session(tenant: &str, id: u64) -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant(tenant));
    s.bind_role_ids(id, id);
    s
}

fn exec(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) {
    core.execute_sql_in_session(&ctx_of(tenant), s, sql)
        .unwrap_or_else(|e| panic!("{tenant}: {sql}: {} {e}", e.wire_code()));
}

/// 簡易クエリ（`{p}` はリテラル `1`）または拡張クエリ（`{p}` は `$1`。Parse → Bind → Execute）の 1 文。
/// 成功は先頭列の整数の列、失敗は SQLSTATE。
fn query(
    core: &EngineCore,
    tenant: &str,
    s: &mut SessionState,
    extended: bool,
    sql: &str,
) -> Result<Vec<i64>, &'static str> {
    let ctx = ctx_of(tenant);
    let outcome =
        if extended {
            // wire-server の拡張クエリと同じ Tx 経由の入口（Parse → 再照合 → Bind → Describe → Execute）。
            let sql = sql.replace("{p}", "$1");
            let values: Vec<Option<Vec<u8>>> = if sql.contains("$1") {
                vec![Some(b"1".to_vec())]
            } else {
                Vec::new()
            };
            let mut t = core.new_session_transaction();
            core.execute_sql_in_txn(&ctx, s, &mut t, "BEGIN")
                .map_err(|e| e.wire_code())?;
            let r =
                (|| {
                    let prepared = std::sync::Arc::new(
                        core.parse_sql_prepared_with_declared_in_txn(s, &t, &sql, &[])?,
                    );
                    let refreshed = core.refresh_prepared_in_txn(s, &t, &prepared)?;
                    let parsed = core.bind_refreshed_in_txn(s, &t, &refreshed, &values)?;
                    core.describe_parsed_in_txn(s, &t, &parsed)?;
                    core.execute_prepared_in_txn(&ctx, s, &mut t, &refreshed, &parsed)
                })();
            let _ = core.execute_sql_in_txn(&ctx, s, &mut t, "ROLLBACK");
            r
        } else {
            core.execute_sql_in_session(&ctx, s, &sql.replace("{p}", "1"))
        };
    match outcome.map_err(|e| e.wire_code())? {
        SqlOutcome::Query(q) => Ok(q
            .rows
            .into_iter()
            .map(|r| match r.cells.into_iter().next() {
                Some(Cell::Integer(n)) => n as i64,
                Some(Cell::SignedInteger(n)) => n,
                o => panic!("unexpected cell {o:?}"),
            })
            .collect()),
        other => panic!("{sql}: expected a query result, got {other:?}"),
    }
}

fn open(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        guard,
    )
}

fn roles_and_tables(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, g) = open(label);
    let mut op = operator("alice");
    for q in ["CREATE ROLE ra", "CREATE ROLE rb", "CREATE ROLE rc"] {
        exec(&core, "alice", &mut op, q);
    }
    let mut own = owner_session("alice");
    for q in [
        "CREATE TABLE \"on\" (\"not\" INTEGER, b INTEGER)",
        "INSERT INTO \"on\" VALUES (1, 10), (2, 20), (3, 30)",
        "GRANT SELECT (b) ON \"on\" TO rc",
        "CREATE TABLE \"or\" (n INTEGER)",
        "INSERT INTO \"or\" VALUES (1), (2), (3), (4), (5)",
        "ALTER TABLE \"or\" ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY p ON \"or\" FOR SELECT USING (n > 2)",
        "CREATE VIEW vr AS SELECT n FROM \"or\"",
        "GRANT SELECT ON \"or\" TO rb",
        "GRANT SELECT ON vr TO rb",
    ] {
        exec(&core, "alice", &mut own, q);
    }
    (core, g)
}

/// SELECT 権限の無いロールは、引用付きの語の表・列でも 42501（簡易・拡張とも）。
#[test]
fn quoted_operator_word_table_without_select_privilege_is_denied() {
    let (core, _g) = roles_and_tables("sql25-qow-acl-table");
    for extended in [false, true] {
        let mut rb = role_session("alice", 2);
        for sql in [
            "SELECT * FROM \"on\"",
            "SELECT \"not\" FROM \"on\"",
            "SELECT 1 FROM \"on\" WHERE b = {p} OFFSET 0",
            "SELECT 1 FROM \"on\" WHERE b = \"not\" OFFSET 0",
        ] {
            assert_eq!(
                query(&core, "alice", &mut rb, extended, sql),
                Err("42501"),
                "extended={extended}: {sql}"
            );
        }
    }
}

/// 列 ACL: `b` だけの SELECT 権限では `b` は読め、`"not"` は 42501。
#[test]
fn quoted_operator_word_column_acl_is_enforced() {
    let (core, _g) = roles_and_tables("sql25-qow-acl-column");
    for extended in [false, true] {
        let mut rc = role_session("alice", 3);
        assert_eq!(
            query(
                &core,
                "alice",
                &mut rc,
                extended,
                "SELECT b FROM \"on\" ORDER BY b"
            ),
            Ok(vec![10, 20, 30]),
            "extended={extended}"
        );
        for sql in [
            "SELECT \"not\" FROM \"on\"",
            "SELECT b FROM \"on\" WHERE b = \"not\"",
            "SELECT * FROM \"on\"",
        ] {
            assert_eq!(
                query(&core, "alice", &mut rc, extended, sql),
                Err("42501"),
                "extended={extended}: {sql}"
            );
        }
    }
}

/// RLS: ポリシー（`n > 2`）に合わない行は、表・集合演算の枝・副問い合わせ・ビューのどれでも見えない。
#[test]
fn quoted_operator_word_table_rls_hides_rows_on_every_path() {
    let (core, _g) = roles_and_tables("sql25-qow-rls");
    for extended in [false, true] {
        let mut rb = role_session("alice", 2);
        let mut q = |sql: &str| query(&core, "alice", &mut rb, extended, sql);
        // 対照: 方針に合う行だけが返る（空の結果で通っていない）。
        assert_eq!(
            q("SELECT n FROM \"or\" ORDER BY n"),
            Ok(vec![3, 4, 5]),
            "extended={extended}"
        );
        assert_eq!(
            q("SELECT n FROM vr ORDER BY n"),
            Ok(vec![3, 4, 5]),
            "extended={extended}"
        );
        // 副問い合わせは拡張クエリ（Tx 経由）では通常の表名でも 42601 のため、簡易クエリだけで確かめる。
        if !extended {
            for sql in [
                "SELECT n FROM \"or\" WHERE n IN (SELECT n FROM \"or\") ORDER BY n",
                "SELECT n FROM \"or\" WHERE n > {p} AND n IN (SELECT n FROM vr) ORDER BY n",
            ] {
                assert_eq!(q(sql), Ok(vec![3, 4, 5]), "{sql}");
            }
        }
        // 集合演算の枝（全体の OFFSET が掛かる）。
        for sql in [
            "SELECT n FROM \"or\" UNION ALL SELECT n FROM \"or\" OFFSET 1",
            "SELECT n FROM \"or\" UNION ALL SELECT DISTINCT ON (n) n FROM \"or\" OFFSET 1",
        ] {
            let got = q(sql).unwrap_or_else(|c| panic!("extended={extended}: {sql}: {c}"));
            assert!(
                !got.is_empty() && got.iter().all(|n| (3..=5).contains(n)),
                "{sql}: {got:?}"
            );
        }
    }
}

/// テナント境界: `"on"` は public の共有表で、各テナントは自分の行だけを見る。表の無い名前は 42P01。
#[test]
fn quoted_operator_word_table_does_not_cross_tenants() {
    let (core, _g) = open("sql25-qow-tenants");
    exec(
        &core,
        "alice",
        &mut operator("alice"),
        "CREATE TABLE \"on\" (n INTEGER)",
    );
    for (tenant, rows) in [("alice", "(1), (2)"), ("bob", "(100)")] {
        let mut op = operator(tenant);
        exec(
            &core,
            tenant,
            &mut op,
            &format!("INSERT INTO \"on\" VALUES {rows}"),
        );
    }
    for extended in [false, true] {
        let run =
            |tenant: &str, sql: &str| query(&core, tenant, &mut operator(tenant), extended, sql);
        for sql in [
            "SELECT n FROM \"on\" ORDER BY n",
            "SELECT n FROM \"on\" UNION ALL SELECT DISTINCT ON (n) n FROM \"on\"",
        ] {
            let alice = run("alice", sql).expect(sql);
            let bob = run("bob", sql).expect(sql);
            assert!(
                !alice.is_empty() && alice.iter().all(|n| *n < 100),
                "{sql}: {alice:?}"
            );
            assert!(
                !bob.is_empty() && bob.iter().all(|n| *n == 100),
                "{sql}: {bob:?}"
            );
        }
        // 行を持たないテナントには、他テナントの行が 1 件も見えない。
        assert_eq!(
            run("carol", "SELECT n FROM \"on\" ORDER BY n"),
            Ok(vec![]),
            "extended={extended}"
        );
    }
}

fn code_of(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) -> &'static str {
    match core.execute_sql_in_session(&ctx_of(tenant), s, sql) {
        Ok(_) => "OK",
        Err(e) => e.wire_code(),
    }
}

/// 引用付きの `"join"` を挟んでも、未修飾の `b` は search_path（public を外した path）で従来どおり
/// 検査される。引用なしの `JOIN` と同じ結果であること（`b` は public にだけ在るので 42P01）。
#[test]
fn quoted_join_word_keeps_search_path_check_for_following_relation() {
    // `a "join" b` を JOIN と読む既存の挙動を拒否側で固定する（PostgreSQL は別名と読む）。
    let (core, _g) = open("sql25-qow-search-path");
    let mut op = operator("alice");
    for q in [
        "CREATE SCHEMA s",
        "CREATE TABLE s.a (n INTEGER)",
        "CREATE TABLE b (n INTEGER)",
        "SET search_path TO s",
    ] {
        exec(&core, "alice", &mut op, q);
    }
    let plain = code_of(&core, "alice", &mut op, "SELECT * FROM a JOIN b ON true");
    assert_eq!(plain, "42P01");
    for sql in [
        "SELECT * FROM a \"join\" b ON true",
        "SELECT * FROM a \"JOIN\" b ON true",
    ] {
        assert_eq!(code_of(&core, "alice", &mut op, sql), plain, "{sql}");
    }
}

/// 権限の無いロールは、`"join"` を挟んだ形でも `b` を読めない（`a` だけに SELECT 権限）。
#[test]
fn quoted_join_word_keeps_privilege_check_for_following_relation() {
    // `a "join" b` を JOIN と読む既存の挙動を拒否側で固定する（PostgreSQL は別名と読む）。
    let (core, _g) = open("sql25-qow-join-acl");
    let mut op = operator("alice");
    for q in ["CREATE ROLE ra", "CREATE ROLE rb"] {
        exec(&core, "alice", &mut op, q);
    }
    let mut own = owner_session("alice");
    for q in [
        "CREATE TABLE a (n INTEGER)",
        "CREATE TABLE b (n INTEGER)",
        "INSERT INTO b VALUES (1)",
        "GRANT SELECT ON a TO rb",
    ] {
        exec(&core, "alice", &mut own, q);
    }
    let mut rb = role_session("alice", 2);
    let plain = code_of(&core, "alice", &mut rb, "SELECT * FROM a JOIN b ON true");
    assert_eq!(plain, "42501");
    for sql in [
        "SELECT * FROM a \"join\" b ON true",
        "SELECT * FROM a \"JOIN\" b ON true",
    ] {
        assert_eq!(code_of(&core, "alice", &mut rb, sql), plain, "{sql}");
    }
}

/// PL/pgSQL の本体で、変数と同名の列を持つ表 `"on"` を読むと 42702（通常の表名と同じ）。
#[test]
fn plpgsql_variable_column_clash_is_detected_for_operator_word_table() {
    for table in ["\"on\"", "plain_t"] {
        let (core, _g) = open("sql25-qow-plpgsql");
        let mut op = operator("alice");
        for q in [
            format!("CREATE TABLE {table} (id BIGINT PRIMARY KEY, c INTEGER)"),
            "CREATE SCHEMA s".to_string(),
            "CREATE TABLE s.tt (id BIGINT PRIMARY KEY)".to_string(),
            format!(
                "CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $$DECLARE c INTEGER := 1; \
                 BEGIN PERFORM 1 FROM {table} WHERE c = 1; RETURN NEW; END$$"
            ),
            "CREATE TRIGGER tt BEFORE INSERT ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()".to_string(),
        ] {
            exec(&core, "alice", &mut op, &q);
        }
        assert_eq!(
            code_of(&core, "alice", &mut op, "INSERT INTO s.tt VALUES (1)"),
            "42702",
            "{table}"
        );
    }
}
