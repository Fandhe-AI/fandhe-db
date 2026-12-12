//! LATERAL 派生表を本文に持つビューの結合テスト（SQL-62・Issue #3324、親 #3319）。
//! ポインタ: SQL-60・SQL-61・SQL-62 (7)・TASK-344・TABLE-18・RLS-10。設計記録
//! `docs/design/lateral-derived-table.md`・`docs/design/create-view.md`。
//!
//! 受理するのは「左側を持つ LATERAL を含む JOIN 本文（`LIMIT` 必須）」だけ。参照者自身の `PolicyContext`・
//! 同じ `read_txn` で評価され、作成者の可視性は引き継がれない（RLS-10 (b)）。

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::recovery::required_op_id::OperationId;
use engine::row_codec::Value;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::{Cell, QueryResult};
use engine::sql::mode::SessionState;
use engine::sql::transaction::TransactionStatus;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

/// 外側の表。
const OUTER: &str = "docs";
/// LATERAL の内側だけが読む表（ビューの依存関係の検査に使う）。
const INNER: &str = "other";

fn schema(name: &str) -> TableSchema {
    TableSchema::new(
        name,
        vec![
            ColumnDef::new("embedding", ColumnType::Vector(2), false),
            ColumnDef::new("lang", ColumnType::Text, false),
            ColumnDef::new("body", ColumnType::Text, false),
        ],
    )
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn insert_row(
    storage: &Storage,
    table: &str,
    tenant: &str,
    id: u64,
    lang: &str,
    visibility: Visibility,
) {
    engine::tenant::insert_typed_row(
        storage,
        table,
        &ctx(tenant),
        id,
        visibility,
        &[
            Value::Vector(vec![id as f32, 0.0]),
            Value::Text(lang.to_string()),
            Value::Text("b".to_string()),
        ],
        &OperationId::parse(&format!("seed-{table}-{id}")).expect("valid operation id"),
    )
    .expect("insert row");
}

/// docs: alice は public 2 件（ja）・private 1 件（ja）、bob は public 1 件（en）、carol は private 1 件（ja）。
/// other: alice は private 1 件（ja）、bob は public 1 件（ja）、carol は public 1 件（en）・private 1 件（ja）。
/// public は全テナントに見え、private は所有者だけに見える。
fn open() -> (EngineCore, CleanupGuard) {
    let path = unique_db_path("sql62-lateral-view");
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    storage.create_table(&schema(OUTER)).expect("create docs");
    storage.create_table(&schema(INNER)).expect("create other");
    for (id, tenant, lang, vis) in [
        (1u64, "alice", "ja", Visibility::Public),
        (2, "alice", "ja", Visibility::Public),
        (3, "alice", "ja", Visibility::Private),
        (4, "bob", "en", Visibility::Public),
        (5, "carol", "ja", Visibility::Private),
    ] {
        insert_row(&storage, OUTER, tenant, id, lang, vis);
    }
    for (id, tenant, lang, vis) in [
        (11u64, "alice", "ja", Visibility::Private),
        (12, "bob", "ja", Visibility::Public),
        (13, "carol", "en", Visibility::Public),
        (14, "carol", "ja", Visibility::Private),
    ] {
        insert_row(&storage, INNER, tenant, id, lang, vis);
    }
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        guard,
    )
}

fn ddl(core: &EngineCore, tenant: &str, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    let mut session = SessionState::default();
    session.allow_ddl();
    core.execute_sql_in_session(&ctx(tenant), &mut session, sql)
}

fn query(core: &EngineCore, tenant: &str, sql: &str) -> Result<QueryResult, SqlSurfaceError> {
    let mut session = SessionState::default();
    match core.execute_sql_in_session(&ctx(tenant), &mut session, sql)? {
        SqlOutcome::Query(r) => Ok(r),
        other => panic!("expected Query for {sql}, got {other:?}"),
    }
}

fn code(result: Result<impl std::fmt::Debug, SqlSurfaceError>, sql: &str) -> String {
    result.expect_err(sql).wire_code().to_string()
}

/// 行ごとのセル（行 ID は結合結果では意味を持たないため比較に含めない）。
fn cells(r: &QueryResult) -> Vec<Vec<Cell>> {
    r.rows.iter().map(|x| x.cells.clone()).collect()
}

/// 内側が別の表（other）の LATERAL を持つ JOIN 本文。
const BODY: &str = "SELECT d.id AS did, t.lang AS tl FROM docs d, LATERAL (SELECT lang FROM other x WHERE x.lang = d.lang ORDER BY lang LIMIT 2) t LIMIT 100";
/// 参照時に同じ結果になる、ビューを使わない文。
const DIRECT: &str = "SELECT d.id AS did, t.lang AS tl FROM docs d, LATERAL (SELECT lang FROM other x WHERE x.lang = d.lang ORDER BY lang LIMIT 2) t ORDER BY did, tl LIMIT 100";

#[test]
fn view_with_a_lateral_body_returns_each_referencers_visible_rows_only() {
    let (core, _g) = open();
    // 作成者は carol（作成者の可視性は引き継がれない）。
    ddl(&core, "carol", &format!("CREATE VIEW v_lat AS {BODY}")).expect("create");
    let mut seen = Vec::new();
    for tenant in ["alice", "bob", "carol"] {
        let via_view = query(
            &core,
            tenant,
            "SELECT * FROM v_lat ORDER BY did, tl LIMIT 100",
        )
        .unwrap_or_else(|e| panic!("{tenant}: {e}"));
        let direct = query(&core, tenant, DIRECT).unwrap_or_else(|e| panic!("{tenant}: {e}"));
        assert_eq!(cells(&via_view), cells(&direct), "{tenant}");
        assert!(!via_view.rows.is_empty(), "{tenant}");
        seen.push(cells(&via_view));
    }
    // 可視行が異なる alice・carol で結果が異なる（作成者 carol の可視性ではない）。
    assert_ne!(seen.first(), seen.get(2));
}

#[test]
fn view_over_lateral_body_supports_column_aliases_and_outer_where() {
    let (core, _g) = open();
    ddl(&core, "alice", &format!("CREATE VIEW v_lat AS {BODY}")).expect("create");
    ddl(
        &core,
        "alice",
        &format!("CREATE VIEW v_alias (a, b) AS {BODY}"),
    )
    .expect("create alias");
    let filtered = query(
        &core,
        "alice",
        "SELECT * FROM v_lat WHERE tl = 'ja' LIMIT 100",
    )
    .expect("where");
    assert!(!filtered.rows.is_empty());
    assert!(filtered
        .rows
        .iter()
        .all(|r| r.cells.get(1) == Some(&Cell::Text("ja".to_string()))));
    let aliased = query(
        &core,
        "alice",
        "SELECT a, b FROM v_alias ORDER BY a, b LIMIT 100",
    )
    .expect("alias");
    assert_eq!(aliased.columns.len(), 2);
    assert!(!aliased.rows.is_empty());
}

#[test]
fn dropping_a_table_read_only_inside_the_lateral_body_is_refused() {
    let (core, _g) = open();
    ddl(&core, "alice", &format!("CREATE VIEW v_lat AS {BODY}")).expect("create");
    // `other` は LATERAL の内側だけが読む表。外側の `docs` と同じく依存として扱われる。
    for table in [INNER, OUTER] {
        let sql = format!("DROP TABLE {table}");
        assert_eq!(code(ddl(&core, "alice", &sql), &sql), "2BP01", "{sql}");
    }
    // 拒否された後もビューは参照できる。
    assert!(query(&core, "alice", "SELECT * FROM v_lat LIMIT 100").is_ok());
}

#[test]
fn create_or_replace_revalidates_the_lateral_body() {
    let (core, _g) = open();
    ddl(&core, "alice", &format!("CREATE VIEW v_lat AS {BODY}")).expect("create");
    let missing = BODY.replace("other x", "nope x");
    let sql = format!("CREATE OR REPLACE VIEW v_lat AS {missing}");
    assert_eq!(code(ddl(&core, "alice", &sql), &sql), "42P01");
    // 失敗した置換は元のビューを変えない。
    assert!(query(&core, "alice", "SELECT * FROM v_lat LIMIT 100").is_ok());
    // 内側の表を `docs` に替えた本文へは置換できる。
    let replaced = BODY.replace("other x", "docs x");
    ddl(
        &core,
        "alice",
        &format!("CREATE OR REPLACE VIEW v_lat AS {replaced}"),
    )
    .expect("replace");
    assert!(query(&core, "alice", "SELECT * FROM v_lat LIMIT 100").is_ok());
}

#[test]
fn body_shape_errors_are_fixed_and_leave_no_view_behind() {
    let (core, _g) = open();
    // 非集計 JOIN 本文は `LIMIT` が必須（本文の暗黙上限を持たない）。
    let no_limit = BODY.trim_end_matches(" LIMIT 100");
    let sql = format!("CREATE VIEW v_nolimit AS {no_limit}");
    assert_eq!(code(ddl(&core, "alice", &sql), &sql), "42601");
    // 内側の表が無い本文は `42P01`（リテラルだけの文と同じ）。
    let sql = format!(
        "CREATE VIEW v_nope AS {}",
        BODY.replace("other x", "nope x")
    );
    assert_eq!(code(ddl(&core, "alice", &sql), &sql), "42P01");
    for name in ["v_nolimit", "v_nope"] {
        let sql = format!("SELECT * FROM {name} LIMIT 1");
        assert_eq!(code(query(&core, "alice", &sql), &sql), "42P01", "{name}");
    }
}

// 遅延再検証でも、左側の列・内側の列の解決エラーは `42703` のまま返す
// （buffered-view-position の `42601` へ丸めない）。
#[test]
fn lateral_view_definition_keeps_unknown_column_code() {
    let (core, _g) = open();
    for (name, lateral, want) in [
        (
            "v_unknown_outer",
            "LATERAL (SELECT lang FROM other x WHERE x.lang = d.nope ORDER BY lang LIMIT 2) t",
            "42703",
        ),
        (
            "v_unknown_inner",
            "LATERAL (SELECT nope FROM other x WHERE x.lang = d.lang ORDER BY lang LIMIT 2) t",
            "42703",
        ),
    ] {
        let sql =
            format!("CREATE VIEW {name} AS SELECT d.id AS did FROM docs d, {lateral} LIMIT 100");
        assert_eq!(code(ddl(&core, "alice", &sql), &sql), want, "{name}");
        let sel = format!("SELECT * FROM {name} LIMIT 1");
        assert_eq!(code(query(&core, "alice", &sel), &sel), "42P01", "{name}");
    }
}

#[test]
fn other_view_forms_with_lateral_keep_their_codes() {
    let (core, _g) = open();
    // 単一 FROM の LATERAL・LATERAL でない派生表は、従来どおり派生表を置いた場合と同じコードで拒否される。
    for (lateral, plain) in [
        (
            "CREATE VIEW v1 AS SELECT * FROM LATERAL (SELECT lang FROM docs) t LIMIT 5",
            "CREATE VIEW v2 AS SELECT * FROM (SELECT lang FROM docs) t LIMIT 5",
        ),
        // 具体化ビューの本文は LATERAL を受理しない。
        (
            "CREATE MATERIALIZED VIEW m1 AS SELECT d.id FROM docs d, LATERAL (SELECT lang FROM other x WHERE x.lang = d.lang) t",
            "CREATE MATERIALIZED VIEW m2 AS SELECT d.id FROM docs d, (SELECT lang FROM other x) t",
        ),
    ] {
        let l = code(ddl(&core, "alice", lateral), lateral);
        let p = code(ddl(&core, "alice", plain), plain);
        assert_eq!(l, p, "{lateral}");
    }
    for name in ["v1", "v2", "m1", "m2"] {
        let sql = format!("SELECT * FROM {name} LIMIT 1");
        assert_eq!(code(query(&core, "alice", &sql), &sql), "42P01", "{name}");
    }
}

// 評価後射影形ビューの EXPLAIN は、集計・LIMIT・JOIN 本文のビューと同じく固定 `42601` のまま
// （LATERAL を本文に持つビューも同じ。ビュー経由の EXPLAIN は本 Issue の対象外）。
// intentional: docs/design/lateral-derived-table.md
#[test]
fn explain_through_a_lateral_body_view_stays_rejected() {
    let (core, _g) = open();
    ddl(&core, "alice", &format!("CREATE VIEW v_lat AS {BODY}")).expect("create");
    let sql = "EXPLAIN SELECT * FROM v_lat";
    let lateral = code(query(&core, "alice", sql), sql);
    ddl(
        &core,
        "alice",
        "CREATE VIEW v_join AS SELECT d.id AS did FROM docs d JOIN other o ON d.lang = o.lang LIMIT 100",
    )
    .expect("plain join view");
    let sql_plain = "EXPLAIN SELECT * FROM v_join";
    assert_eq!(lateral, code(query(&core, "alice", sql_plain), sql_plain));
}

#[test]
fn lateral_view_is_usable_through_the_extended_protocol() {
    let (core, _g) = open();
    ddl(&core, "alice", &format!("CREATE VIEW v_lat AS {BODY}")).expect("create");
    let p = core
        .parse_sql_prepared("SELECT * FROM v_lat ORDER BY did, tl LIMIT 100")
        .expect("parse");
    assert_eq!(p.param_count(), 0);
    let session = SessionState::default();
    let columns = core
        .describe_prepared_in_session(&session, &p)
        .expect("describe")
        .expect("columns");
    assert_eq!(columns.len(), 2);
}

/// 左側の 2 表（docs・docs2）の片方だけが列 `j` を持つ。LATERAL の非修飾 `j` は docs の列へ束縛される。
const J_BODY: &str = "SELECT d.id AS did, t.lang AS tl FROM docs d, docs2 e, LATERAL (SELECT lang FROM other x WHERE x.lang = d.lang AND x.body = j ORDER BY lang LIMIT 2) t LIMIT 100";
const ADD_REFUSED: &str = "0A000";

fn open_with_j() -> (EngineCore, CleanupGuard) {
    let (core, g) = open();
    ddl(&core, "alice", "ALTER TABLE docs ADD COLUMN j text").expect("add j");
    ddl(
        &core,
        "alice",
        "CREATE TABLE docs2 (embedding vector(2), lang text, body text)",
    )
    .expect("create docs2");
    (core, g)
}

fn view_rows(core: &EngineCore, view: &str) -> Vec<Vec<Cell>> {
    let sql = format!("SELECT * FROM {view} ORDER BY did, tl LIMIT 100");
    cells(&query(core, "alice", &sql).unwrap_or_else(|e| panic!("{sql}: {e}")))
}

/// 列が表に在るか（`SELECT <列> FROM <表>` が解決できるか）。
fn has_column(core: &EngineCore, table: &str, column: &str) -> bool {
    query(
        core,
        "alice",
        &format!("SELECT {column} FROM {table} LIMIT 1"),
    )
    .is_ok()
}

// tracked: #3534
// PG17 は作成時の解決を保持して ADD COLUMN を受理する。本実装は暫定で 0A000 に拒否する（設計記録 lateral-derived-table.md「Issue #3642 追記」）。
#[test]
fn add_column_that_makes_an_outer_ref_ambiguous_is_refused_and_the_view_keeps_working() {
    let (core, _g) = open_with_j();
    ddl(&core, "alice", &format!("CREATE VIEW v_j AS {J_BODY}")).expect("create");
    let before = view_rows(&core, "v_j");
    let sql = "ALTER TABLE docs2 ADD COLUMN j text";
    assert_eq!(code(ddl(&core, "alice", sql), sql), ADD_REFUSED);
    assert!(!has_column(&core, "docs2", "j"));
    assert_eq!(view_rows(&core, "v_j"), before);
    // 変種（複数アクション・生成列・SERIAL）も同じ契約で、何も適用されない。
    for sql in [
        "ALTER TABLE docs2 ADD COLUMN k int, ADD COLUMN j text",
        "ALTER TABLE docs2 ADD COLUMN j text GENERATED ALWAYS AS (lang) STORED",
        "ALTER TABLE docs2 ADD COLUMN j text DEFAULT 'ja'",
    ] {
        assert_eq!(code(ddl(&core, "alice", sql), sql), ADD_REFUSED, "{sql}");
        assert!(!has_column(&core, "docs2", "j"), "{sql}");
        assert!(!has_column(&core, "docs2", "k"), "{sql}");
    }
    assert_eq!(view_rows(&core, "v_j"), before);
}

// tracked: #3534
// PG17 は作成時の解決を保持して ADD COLUMN を受理する。本実装は暫定で 0A000 に拒否する（設計記録 lateral-derived-table.md「Issue #3642 追記」）。
#[test]
fn add_column_to_the_inner_table_that_would_rebind_an_outer_ref_is_refused() {
    let (core, _g) = open_with_j();
    ddl(&core, "alice", &format!("CREATE VIEW v_j AS {J_BODY}")).expect("create");
    let before = view_rows(&core, "v_j");
    let sql = "ALTER TABLE other ADD COLUMN j text";
    assert_eq!(code(ddl(&core, "alice", sql), sql), ADD_REFUSED);
    assert!(!has_column(&core, "other", "j"));
    assert_eq!(view_rows(&core, "v_j"), before);
}

#[test]
fn add_column_that_does_not_touch_the_binding_is_accepted() {
    let (core, _g) = open_with_j();
    ddl(&core, "alice", &format!("CREATE VIEW v_j AS {J_BODY}")).expect("create");
    let before = view_rows(&core, "v_j");
    for sql in [
        "ALTER TABLE docs2 ADD COLUMN extra int",
        "ALTER TABLE docs ADD COLUMN extra2 int",
        "ALTER TABLE other ADD COLUMN extra3 int",
    ] {
        ddl(&core, "alice", sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    assert_eq!(view_rows(&core, "v_j"), before);
}

// tracked: #3534
// PG17 は作成時の解決を保持して ADD COLUMN を受理する。本実装は暫定で 0A000 に拒否する（設計記録 lateral-derived-table.md「Issue #3642 追記」）。
#[test]
fn add_column_refusal_inside_an_explicit_transaction_fails_the_transaction() {
    let (core, _g) = open_with_j();
    // Tx 内で作ったビュー（共有 write txn 上の未 commit 定義）も保護される。
    let mut session = SessionState::default();
    session.allow_ddl();
    let mut txn = core.new_session_transaction();
    let p = ctx("alice");
    core.execute_sql_in_txn(&p, &mut session, &mut txn, "BEGIN")
        .expect("begin");
    let create = format!("CREATE VIEW v_tx AS {J_BODY}");
    core.execute_sql_in_txn(&p, &mut session, &mut txn, &create)
        .expect("create in tx");
    let sql = "ALTER TABLE docs2 ADD COLUMN j text";
    let err = core
        .execute_sql_in_txn(&p, &mut session, &mut txn, sql)
        .expect_err(sql);
    assert_eq!(err.wire_code(), ADD_REFUSED);
    assert_eq!(txn.status(), TransactionStatus::Failed);
    core.execute_sql_in_txn(&p, &mut session, &mut txn, "ROLLBACK")
        .expect("rollback");
    assert!(!has_column(&core, "docs2", "j"));
}

// tracked: #3534
// PG17 は作成時の解決を保持して ADD COLUMN を受理する。本実装は暫定で 0A000 に拒否する（設計記録 lateral-derived-table.md「Issue #3642 追記」）。
#[test]
fn unqualified_unnest_argument_is_protected_the_same_way() {
    let (core, _g) = open_with_j();
    ddl(&core, "alice", "ALTER TABLE docs ADD COLUMN arr integer[]").expect("add arr");
    let body =
        "SELECT d.id AS did, u.v AS tl FROM docs d, docs2 e, LATERAL unnest(arr) AS u(v) LIMIT 100";
    ddl(&core, "alice", &format!("CREATE VIEW v_u AS {body}")).expect("create");
    let sql = "ALTER TABLE docs2 ADD COLUMN arr integer[]";
    assert_eq!(code(ddl(&core, "alice", sql), sql), ADD_REFUSED);
    assert!(query(&core, "alice", "SELECT * FROM v_u LIMIT 100").is_ok());
}

// tracked: #3534
// PG17 は作成時の解決を保持して ADD COLUMN を受理する。本実装は暫定で 0A000 に拒否する（設計記録 lateral-derived-table.md「Issue #3642 追記」）。
#[test]
fn add_column_rebinding_a_lower_lateral_view_is_refused_through_a_view_of_a_view() {
    let (core, _g) = open_with_j();
    ddl(&core, "alice", &format!("CREATE VIEW v1 AS {J_BODY}")).expect("create v1");
    ddl(
        &core,
        "alice",
        "CREATE VIEW v2 AS SELECT did, tl FROM v1 LIMIT 100",
    )
    .expect("create v2");
    let before1 = view_rows(&core, "v1");
    let before2 = view_rows(&core, "v2");
    let sql = "ALTER TABLE docs2 ADD COLUMN j text";
    assert_eq!(code(ddl(&core, "alice", sql), sql), ADD_REFUSED);
    assert!(!has_column(&core, "docs2", "j"));
    assert_eq!(view_rows(&core, "v1"), before1);
    assert_eq!(view_rows(&core, "v2"), before2);
}

// tracked: #3534
// PG17 は作成時の解決を保持して ADD COLUMN を受理する。本実装は暫定で 0A000 に拒否する（設計記録 lateral-derived-table.md「Issue #3642 追記」）。
#[test]
fn add_column_rebinding_a_schema_qualified_lateral_view_is_refused() {
    let (core, _g) = open_with_j();
    ddl(&core, "alice", "CREATE SCHEMA sx").expect("schema");
    // SCHEMA 配下のビューは同じ SCHEMA の表だけを読めるため、3 表とも sx に置く。
    for sql in [
        "CREATE TABLE sx.docs (id bigint, embedding vector(2), lang text, j text)",
        "CREATE TABLE sx.docs2 (embedding vector(2), lang text, body text)",
        "CREATE TABLE sx.other (embedding vector(2), lang text, body text)",
    ] {
        ddl(&core, "alice", sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let body = J_BODY
        .replace("docs d", "sx.docs d")
        .replace("docs2 e", "sx.docs2 e")
        .replace("other x", "sx.other x");
    ddl(&core, "alice", &format!("CREATE VIEW sx.v_j AS {body}")).expect("create sx.v_j");
    let before = view_rows(&core, "sx.v_j");
    let sql = "ALTER TABLE sx.docs2 ADD COLUMN j text";
    assert_eq!(code(ddl(&core, "alice", sql), sql), ADD_REFUSED);
    assert_eq!(view_rows(&core, "sx.v_j"), before);
}

// tracked: #3534
// PG17 は作成時の解決を保持して ADD COLUMN を受理する。本実装は暫定で 0A000 に拒否する（設計記録 lateral-derived-table.md「Issue #3642 追記」）。
#[test]
fn add_column_rebinding_only_one_of_several_outer_ref_sites_is_refused() {
    let (core, _g) = open_with_j();
    // 裸の `j` と修飾の `d.j` はどちらも docs.j を指す。内側へ `j` を足すと裸の `j` だけが内側へ
    // 束縛し直される（`d.j` が残るので、列の集合だけを比べると変化に気づけない）。
    let body = "SELECT d.id AS did, t.lang AS tl FROM docs d, docs2 e, LATERAL (SELECT lang FROM other x WHERE x.body = j AND x.lang = d.j ORDER BY lang LIMIT 2) t LIMIT 100";
    ddl(&core, "alice", &format!("CREATE VIEW v_s AS {body}")).expect("create");
    let before = view_rows(&core, "v_s");
    let sql = "ALTER TABLE other ADD COLUMN j text";
    assert_eq!(code(ddl(&core, "alice", sql), sql), ADD_REFUSED);
    assert!(!has_column(&core, "other", "j"));
    assert_eq!(view_rows(&core, "v_s"), before);
}
