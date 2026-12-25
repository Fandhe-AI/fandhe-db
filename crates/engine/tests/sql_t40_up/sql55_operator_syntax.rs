//! `OPERATOR(pg_catalog.~)` 構文と `COLLATE pg_catalog.default` の結合テスト（Issue #4527）。
//!
//! ポインタ: SQL-55・TABLE-28（`docs/spec/04-behavior/` 配下。本文は転記しない）。
//! 素の演算子と同じ結果になること、受理しない形が固定文言で fail-closed になることを固定する。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::Cell;
use engine::sql::mode::SessionState;
use engine::sql::params::PreparedParamType;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn open(path: &std::path::Path) -> EngineCore {
    let storage = Storage::open(path).expect("open storage");
    EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
}

fn exec(core: &EngineCore, tenant: &str, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    let mut session = SessionState::default();
    session.allow_ddl();
    core.execute_sql_in_session(&ctx(tenant), &mut session, sql)
}

fn ok(core: &EngineCore, sql: &str) -> SqlOutcome {
    exec(core, "alice", sql).unwrap_or_else(|e| panic!("{sql}: {e}"))
}

fn setup(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let core = open(&path);
    ok(
        &core,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, s TEXT, k TEXT, n INTEGER, \
         iu TEXT COLLATE \"und-x-icu\")",
    );
    for (i, v) in ["'abc'", "'ABC'", "'xy'", "'b'", "NULL"].iter().enumerate() {
        let id = i + 1;
        ok(
            &core,
            &format!(
                "INSERT INTO t (id, s, k, n, iu) VALUES ({id}, {v}, 'k{id}', {id}, {v}) \
                 USING OPERATION_ID 'ins-{id}'"
            ),
        );
    }
    exec(
        &core,
        "bob",
        "INSERT INTO t (id, s, k, n, iu) VALUES (100, 'abc', 'bob', 1, 'abc') \
         USING OPERATION_ID 'bob-1'",
    )
    .expect("insert bob");
    (core, CleanupGuard(path))
}

fn id_list(outcome: SqlOutcome) -> Vec<u64> {
    let SqlOutcome::Query(r) = outcome else {
        panic!("expected Query");
    };
    r.rows
        .iter()
        .map(|row| match row.cells.first() {
            Some(Cell::Integer(n)) => *n,
            Some(Cell::SignedInteger(n)) => u64::try_from(*n).expect("non-negative id"),
            other => panic!("expected id cell, got {other:?}"),
        })
        .collect()
}

fn ids(core: &EngineCore, where_clause: &str) -> Vec<u64> {
    let mut v = id_list(ok(
        core,
        &format!("SELECT id FROM t WHERE {where_clause} LIMIT 100"),
    ));
    v.sort_unstable();
    v
}

fn error(core: &EngineCore, sql: &str) -> (&'static str, String) {
    let e = exec(core, "alice", sql).expect_err(&format!("{sql:?} should be rejected"));
    (e.wire_code(), e.to_string())
}

fn code(core: &EngineCore, sql: &str) -> &'static str {
    error(core, sql).0
}

const OPERATORS: [&str; 4] = ["~", "~*", "!~", "!~*"];

#[test]
fn operator_syntax_matches_bare_operators() {
    let (core, _g) = setup("sql4527-equiv");
    for op in OPERATORS {
        for pattern in ["'a'", "'^x'", "''", "NULL"] {
            let qualified = format!("s OPERATOR(pg_catalog.{op}) {pattern}");
            let bare = format!("s {op} {pattern}");
            for shape in [
                "{}",
                "NOT {}",
                "({}) OR n = 4",
                "{} AND n > 1",
                "NOT ({} OR n = 3)",
            ] {
                assert_eq!(
                    ids(&core, &shape.replace("{}", &qualified)),
                    ids(&core, &shape.replace("{}", &bare)),
                    "{shape} {op} {pattern}"
                );
            }
        }
    }
    // 式の左辺・大小文字・空白とコメント。
    assert_eq!(
        ids(&core, "lower(s) OPERATOR(pg_catalog.~) '^abc$'"),
        vec![1, 2]
    );
    assert_eq!(
        ids(
            &core,
            "s operator /* c */ ( PG_CATALOG . ~ -- e\n ) '^abc$'"
        ),
        vec![1]
    );
    assert_eq!(ids(&core, "s OPERATOR(\"pg_catalog\".~) '^abc$'"), vec![1]);
}

// tracked: #3562
#[test]
fn psql_pattern_shape_is_accepted() {
    let (core, _g) = setup("sql4527-shape");
    let suffix = "OPERATOR(pg_catalog.~) '^(abc)$' COLLATE pg_catalog.default";
    for where_clause in [
        format!("s {suffix}"),
        format!("t.s {suffix}"),
        format!("(s {suffix})"),
        "s ~ '^(abc)$' COLLATE \"default\"".to_string(),
        "s ~ '^(abc)$' COLLATE pg_catalog.\"default\"".to_string(),
        "s COLLATE pg_catalog.default ~ '^(abc)$'".to_string(),
    ] {
        assert_eq!(ids(&core, &where_clause), vec![1], "{where_clause}");
    }
    let aliased = format!("SELECT c.id FROM t AS c WHERE c.s {suffix} LIMIT 100");
    assert_eq!(id_list(ok(&core, &aliased)), vec![1]);
    // JOIN を含む文の WHERE は、素の `~` と同じ応答になる。
    let joined = |predicate: &str| {
        format!("SELECT a.id FROM t AS a JOIN t AS b ON a.id = b.id WHERE {predicate} LIMIT 100")
    };
    assert_eq!(
        error(&core, &joined(&format!("a.s {suffix}"))),
        error(&core, &joined("a.s ~ '^(abc)$'"))
    );
}

#[test]
fn extended_query_accepts_pattern_parameter_with_collate() {
    let (core, _g) = setup("sql4527-params");
    let mut session = SessionState::default();
    let mut run = |sql: &str, values: &[Option<&str>]| {
        let prepared = core.parse_sql_prepared(sql).expect("parse");
        core.describe_prepared_in_session(&session, &prepared)
            .expect("describe");
        let binds: Vec<Option<Vec<u8>>> = values
            .iter()
            .map(|v| v.map(|s| s.as_bytes().to_vec()))
            .collect();
        let bound = core.bind_prepared(&prepared, &binds).expect("bind");
        let types = prepared.param_types().to_vec();
        let outcome = core
            .execute_parsed_in_session(&ctx("alice"), &mut session, &bound)
            .expect("execute");
        (types, id_list(outcome))
    };
    for sql in [
        "SELECT id FROM t WHERE s OPERATOR(pg_catalog.~) $1 LIMIT 100",
        "SELECT id FROM t WHERE s OPERATOR(pg_catalog.~) $1 COLLATE pg_catalog.default LIMIT 100",
    ] {
        let (types, mut got) = run(sql, &[Some("^(abc)$")]);
        got.sort_unstable();
        assert!(matches!(types[..], [PreparedParamType::Text]), "{sql}");
        assert_eq!(got, vec![1], "{sql}");
        assert!(run(sql, &[None]).1.is_empty(), "{sql}");
    }
    let literal = "SELECT id FROM t WHERE s OPERATOR(pg_catalog.~) '^(abc)$' \
                   COLLATE pg_catalog.default LIMIT 100";
    assert_eq!(run(literal, &[]).1, vec![1]);
}

/// `pg_catalog.` 修飾の関数名と同じ文に置いても、素の形と同じ行になる。
#[test]
fn operator_syntax_coexists_with_qualified_builtin_names() {
    let (core, _g) = setup("sql4527-qualified");
    let qualified = "pg_catalog.lower(s) OPERATOR(pg_catalog.~) '^abc$' \
                     COLLATE pg_catalog.default";
    assert_eq!(ids(&core, qualified), vec![1, 2]);
    assert_eq!(ids(&core, qualified), ids(&core, "lower(s) ~ '^abc$'"));
}

/// 受理しない形は固定文言の `0A000` で、入力値を含まない。
// intentional: docs/design/regex-matcher.md
#[test]
fn unsupported_operator_forms_use_fixed_message() {
    let (core, _g) = setup("sql4527-reject");
    let mut messages = std::collections::BTreeSet::new();
    for operator in [
        "OPERATOR(pg_catalog.=)",
        "OPERATOR(pg_catalog.~~)",
        "OPERATOR(pg_catalog.!~~*)",
        "OPERATOR(~)",
        "OPERATOR(zz_secret.~)",
        "OPERATOR(\"PG_CATALOG\".~)",
        "OPERATOR(zz_db.pg_catalog.~)",
    ] {
        let (wire_code, message) = error(
            &core,
            &format!("SELECT id FROM t WHERE s {operator} 'zz_literal' LIMIT 5"),
        );
        assert_eq!(wire_code, "0A000", "{operator}");
        assert!(!message.contains("zz_"), "{operator}: {message}");
        messages.insert(message);
    }
    assert_eq!(messages.len(), 1, "{messages:?}");
    // 拡張クエリの Parse と PL/pgSQL 本体の埋め込み SQL も同じ応答。
    let predicate = "s OPERATOR(zz_secret.~)";
    let parsed = core
        .parse_sql_prepared(&format!("SELECT id FROM t WHERE {predicate} $1 LIMIT 5"))
        .expect_err("rejected at parse");
    assert_eq!(parsed.wire_code(), "0A000");
    assert!(messages.contains(&parsed.to_string()), "{parsed}");
    let body = error(
        &core,
        &format!("DO $$ BEGIN DELETE FROM t WHERE {predicate} 'a'; END $$"),
    );
    assert_eq!(body.0, "0A000");
    assert!(messages.contains(&body.1), "{body:?}");
    // PL/pgSQL の動的 `EXECUTE` 文字列も同じ応答。
    let dynamic = error(
        &core,
        &format!("DO $$ BEGIN EXECUTE 'DELETE FROM t WHERE {predicate} ''a'''; END $$"),
    );
    assert_eq!(dynamic.0, "0A000", "{dynamic:?}");
    assert!(messages.contains(&dynamic.1), "{dynamic:?}");
}

/// 受理しない修飾の応答は、同名の SCHEMA が在るかに依らない（存在の手がかりにしない）。
// intentional: docs/design/regex-matcher.md
#[test]
fn unsupported_qualifier_response_ignores_schema_existence() {
    let (core, _g) = setup("sql4527-oracle");
    let sql = "SELECT id FROM t WHERE s OPERATOR(hidden.~) 'a' LIMIT 5";
    let before = error(&core, sql);
    exec(&core, "bob", "CREATE SCHEMA hidden").expect("create schema");
    for tenant in ["alice", "bob", "carol"] {
        let e = exec(&core, tenant, sql).expect_err("rejected");
        assert_eq!((e.wire_code(), e.to_string()), before, "{tenant}");
    }
    assert_eq!(before.0, "0A000");
}

#[test]
fn accepted_forms_stay_inside_tenant_boundary() {
    let (core, _g) = setup("sql4527-tenant");
    let sql = "SELECT id FROM t WHERE s OPERATOR(pg_catalog.~) '^abc$' \
               COLLATE pg_catalog.default LIMIT 100";
    let rows = |tenant: &str| id_list(exec(&core, tenant, sql).expect("select"));
    assert_eq!(rows("alice"), vec![1]);
    assert_eq!(rows("bob"), vec![100]);
    assert!(rows("carol").is_empty());
}

#[test]
fn operator_remains_usable_as_identifier() {
    let (core, _g) = setup("sql4527-ident");
    ok(
        &core,
        "CREATE TABLE operator (id BIGINT PRIMARY KEY, operator TEXT)",
    );
    ok(
        &core,
        "INSERT INTO operator (id, operator) VALUES (1, 'x') USING OPERATION_ID 'op-1'",
    );
    assert_eq!(
        id_list(ok(
            &core,
            "SELECT id FROM operator WHERE (operator = 'x') LIMIT 5"
        )),
        vec![1]
    );
}

/// カタログ relation の参照と、素の `~` を受理しない位置は変わらない。
// tracked: #3346
// intentional: docs/design/regex-matcher.md
#[test]
fn unaccepted_positions_are_unchanged() {
    let (core, _g) = setup("sql4527-unchanged");
    assert_eq!(
        code(
            &core,
            "SELECT relname FROM pg_catalog.pg_class WHERE relname \
             OPERATOR(pg_catalog.~) '^(t)$' COLLATE pg_catalog.default LIMIT 5"
        ),
        "0A000"
    );
    assert_eq!(
        code(
            &core,
            "CREATE TABLE c (s TEXT CHECK (s OPERATOR(pg_catalog.~) 'a'))"
        ),
        "0A000"
    );
    for select_list in ["s ~ 'a'", "s OPERATOR(pg_catalog.~) 'a'"] {
        assert_eq!(
            code(&core, &format!("SELECT {select_list} FROM t LIMIT 5")),
            "42601",
            "{select_list}"
        );
    }
}

/// 明示の `default` はバイト列順で、`C` との明示の食い違いは `42P21`。ICU 照合の列を左辺にする
/// 正規表現は未結線のまま。
// intentional: docs/design/icu-collator-adoption.md
// tracked: #3562
#[test]
fn default_collation_semantics() {
    let (core, _g) = setup("sql4527-collation");
    for sql in [
        "SELECT id FROM t WHERE s COLLATE \"C\" ~ 'a' COLLATE pg_catalog.default LIMIT 5",
        "SELECT id FROM t WHERE s COLLATE pg_catalog.default ~ 'a' COLLATE \"C\" LIMIT 5",
        "SELECT id FROM t WHERE s COLLATE \"C\" = 'a' COLLATE pg_catalog.default LIMIT 5",
    ] {
        assert_eq!(code(&core, sql), "42P21", "{sql}");
    }
    for sql in [
        "SELECT id FROM t WHERE n = 1 COLLATE pg_catalog.default LIMIT 5",
        "SELECT id FROM t ORDER BY n COLLATE pg_catalog.default LIMIT 5",
    ] {
        assert_eq!(code(&core, sql), "42804", "{sql}");
    }
    for sql in [
        "SELECT id FROM t WHERE iu ~ 'a' COLLATE pg_catalog.default LIMIT 5",
        "SELECT id FROM t WHERE s ~ 'a' COLLATE \"und-x-icu\" LIMIT 5",
    ] {
        assert_eq!(code(&core, sql), "0A000", "{sql}");
    }
    assert_eq!(
        code(
            &core,
            "SELECT id FROM t WHERE s ~ 'a' COLLATE default LIMIT 5"
        ),
        "42704"
    );
    // ICU 列でも `default` を明示すればバイト列順（列の照合では abc が ABC より先）。
    let ordered = |order: &str| {
        id_list(ok(
            &core,
            &format!("SELECT id FROM t WHERE n < 3 ORDER BY {order} LIMIT 5"),
        ))
    };
    assert_eq!(ordered("iu"), vec![1, 2]);
    assert_eq!(ordered("iu COLLATE pg_catalog.default"), vec![2, 1]);
    assert_eq!(
        ids(&core, "iu COLLATE pg_catalog.default < 'b'"),
        vec![1, 2]
    );
}

#[test]
fn view_keeps_result_after_reopen() {
    let path = unique_db_path("sql4527-view");
    let _guard = CleanupGuard(path.clone());
    {
        let core = open(&path);
        ok(&core, "CREATE TABLE t (id BIGINT PRIMARY KEY, s TEXT)");
        for (id, s) in [(1, "abc"), (2, "xy")] {
            ok(
                &core,
                &format!("INSERT INTO t (id, s) VALUES ({id}, '{s}') USING OPERATION_ID 'v-{id}'"),
            );
        }
        ok(
            &core,
            "CREATE VIEW v AS SELECT id, s FROM t WHERE s OPERATOR(pg_catalog.~) 'a' \
             COLLATE pg_catalog.default",
        );
    }
    {
        let storage = Storage::open(&path).expect("reopen");
        let body = storage
            .view_definition("v")
            .expect("read view")
            .expect("view exists")
            .body_sql;
        assert!(body.contains("~ 'a' COLLATE \"default\""), "{body}");
    }
    let core = open(&path);
    assert_eq!(id_list(ok(&core, "SELECT id FROM v LIMIT 10")), vec![1]);
}

/// 述語形 DML の内容ハッシュ: `OPERATOR()` は素の演算子と同じ内容、`COLLATE` の有無・違いは別内容。
#[test]
fn dml_replay_compares_collation() {
    let (core, _g) = setup("sql4527-ledger");
    let update = |predicate: &str| {
        format!("UPDATE t SET k = 'hit' WHERE {predicate} USING OPERATION_ID 'u-1'")
    };
    ok(
        &core,
        &update("s OPERATOR(pg_catalog.~) 'a' COLLATE pg_catalog.default"),
    );
    assert_eq!(code(&core, &update("s ~ 'a' COLLATE \"default\"")), "23505");
    for changed in ["s ~ 'a'", "s ~ 'a' COLLATE \"C\""] {
        assert_eq!(code(&core, &update(changed)), "22023", "{changed}");
    }
}

/// 本文の明示照合は、表やマテリアライズドビューの列の定義へ持ち込まれない（再起動後も開ける）。
#[test]
fn default_collation_is_never_stored_from_query_bodies() {
    let path = unique_db_path("sql4527-ctas");
    let _guard = CleanupGuard(path.clone());
    let mut created = Vec::new();
    {
        let core = open(&path);
        ok(&core, "CREATE TABLE t (id BIGINT PRIMARY KEY, s TEXT)");
        for (i, head) in ["CREATE TABLE", "CREATE MATERIALIZED VIEW"]
            .iter()
            .enumerate()
        {
            let mut run = |name: String, collation: &str| {
                let sql = format!("{head} {name} AS SELECT s COLLATE {collation} AS c FROM t");
                let result = exec(&core, "alice", &sql).map(|_| ());
                if result.is_ok() {
                    created.push(name);
                }
                result.map_err(|e| e.wire_code())
            };
            let explicit_default = run(format!("d{i}"), "pg_catalog.default");
            assert_eq!(explicit_default, run(format!("c{i}"), "\"C\""), "{head}");
        }
    }
    let storage = Storage::open(&path).expect("reopen");
    for name in created {
        let schema = storage.get_table_schema(&name).expect("schema");
        assert!(
            schema.columns.iter().all(|c| c.collation.is_none()),
            "{name}"
        );
    }
}
