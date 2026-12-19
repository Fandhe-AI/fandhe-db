//! LATERAL ビューの束縛が変わる経路を、一時表と RLS のある表を経由して固定する結合テスト（Issue #4356、親 #3534）。
//! ポインタ: SQL-62・TABLE-44・RLS-13・RLS-10。設計記録 `docs/design/lateral-derived-table.md`・
//! `docs/design/temp-table.md`・`docs/design/row-security-policy-composition.md`。
//!
//! 拒否は固定文言の `0A000`（表名・ビュー名・他テナント名・行の中身を含めない）で、拒否の後も 3 テナントの
//! ビューの結果が変わらず、他テナントの行・ポリシーで隠れた行が出ないことを、手で計算した期待集合と比べて確かめる。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::recovery::required_op_id::OperationId;
use engine::row_codec::Value;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::Cell;
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

const REFUSED: &str = "0A000";
const TENANTS: [&str; 3] = ["alice", "bob", "carol"];
/// 表ごとの id の起点（docs=1.., docs2=21.., other=41..）。
const BASES: [(&str, u64); 3] = [("docs", 0), ("docs2", 20), ("other", 40)];

/// `j` は外側の docs だけが持つ。非修飾の `j` は docs.j へ束縛される。
const J_BODY: &str = "SELECT d.id AS did, e.id AS eid, t.body AS tb FROM docs d, docs2 e, LATERAL (SELECT body FROM other x WHERE x.lang = d.lang AND x.lang = j ORDER BY body LIMIT 2) t LIMIT 100";
const READ_V: &str = "SELECT * FROM v_j ORDER BY did, eid, tb LIMIT 1000";

type Row = (u64, u64, String);

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn body_of(tenant: &str, vis: Visibility, table: &str) -> String {
    let v = if vis == Visibility::Public {
        "pub"
    } else {
        "priv"
    };
    format!("{tenant}-{v}-{table}")
}

/// 3 表 × 3 テナント × (public, private) を作る。`j` を持つのは docs だけで、値は全行 `ja`。
fn open() -> (EngineCore, CleanupGuard) {
    let path = unique_db_path("sql4356-lateral-view");
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    for (table, base) in BASES {
        let mut cols = vec![
            engine::catalog::ColumnDef::new(
                "embedding",
                engine::catalog::ColumnType::Vector(2),
                false,
            ),
            engine::catalog::ColumnDef::new("lang", engine::catalog::ColumnType::Text, false),
            engine::catalog::ColumnDef::new("body", engine::catalog::ColumnType::Text, false),
        ];
        if table == "docs" {
            cols.push(engine::catalog::ColumnDef::new(
                "j",
                engine::catalog::ColumnType::Text,
                false,
            ));
        }
        storage
            .create_table(&engine::catalog::TableSchema::new(table, cols))
            .expect("create table");
        let mut id = base;
        for tenant in TENANTS {
            for vis in [Visibility::Public, Visibility::Private] {
                id += 1;
                let mut values = vec![
                    Value::Vector(vec![id as f32, 0.0]),
                    Value::Text("ja".to_string()),
                    Value::Text(body_of(tenant, vis, table)),
                ];
                if table == "docs" {
                    values.push(Value::Text("ja".to_string()));
                }
                engine::tenant::insert_typed_row(
                    &storage,
                    table,
                    &ctx(tenant),
                    id,
                    vis,
                    &values,
                    &OperationId::parse(&format!("seed-{table}-{id}")).expect("op id"),
                )
                .expect("insert row");
            }
        }
    }
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        guard,
    )
}

fn sess() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    s
}

fn exec(
    core: &EngineCore,
    tenant: &str,
    s: &mut SessionState,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_session(&ctx(tenant), s, sql)
}

fn ok(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) {
    exec(core, tenant, s, sql).unwrap_or_else(|e| panic!("{tenant}: {sql}: {e}"));
}

fn rows(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) -> Vec<Row> {
    match exec(core, tenant, s, sql).unwrap_or_else(|e| panic!("{tenant}: {sql}: {e}")) {
        SqlOutcome::Query(r) => r
            .rows
            .iter()
            .map(|x| match x.cells.as_slice() {
                [Cell::Integer(a), Cell::Integer(b), Cell::Text(t)] => (*a, *b, t.clone()),
                other => panic!("unexpected cells {other:?}"),
            })
            .collect(),
        other => panic!("expected Query for {sql}, got {other:?}"),
    }
}

/// 固定文言の `0A000` で、文言に名前・他テナント・行の中身を含めない。
fn assert_refused(r: Result<SqlOutcome, SqlSurfaceError>, sql: &str) {
    let e = r.expect_err(sql);
    assert_eq!(e.wire_code(), REFUSED, "{sql}: {e}");
    let msg = e.to_string().to_lowercase();
    for word in [
        "v_j", "docs2", "alice", "bob", "carol", "-pub-", "-priv-", "tmp-",
    ] {
        assert!(!msg.contains(word), "{sql}: message leaks {word}: {msg}");
    }
}

/// 列が表に在るか。新しいセッションから確かめる（一時表に隠されない）。
fn has_column(core: &EngineCore, table: &str, column: &str) -> bool {
    exec(
        core,
        "alice",
        &mut SessionState::default(),
        &format!("SELECT {column} FROM {table} LIMIT 1"),
    )
    .is_ok()
}

/// `tenant` が見える `table` の行（public ∪ 自テナントの private から、`hidden`（テナント・表・body）のうち自テナントのものを除く）。
fn visible(tenant: &str, table: &str, hidden: &[(&str, &str, &str)]) -> Vec<(u64, String)> {
    let base = BASES.iter().find(|(t, _)| *t == table).expect("table").1;
    let mut out = Vec::new();
    let mut id = base;
    for owner in TENANTS {
        for vis in [Visibility::Public, Visibility::Private] {
            id += 1;
            let body = body_of(owner, vis, table);
            let shown = vis == Visibility::Public || owner == tenant;
            if shown && !hidden.contains(&(tenant, table, body.as_str())) {
                out.push((id, body));
            }
        }
    }
    out
}

/// ビューの期待結果（docs × docs2 × other の body 昇順の先頭 2 件）。
fn expected(tenant: &str, hidden: &[(&str, &str, &str)]) -> Vec<Row> {
    let docs = visible(tenant, "docs", hidden);
    let docs2 = visible(tenant, "docs2", hidden);
    let mut other = visible(tenant, "other", hidden);
    other.sort_by(|a, b| a.1.cmp(&b.1));
    let mut out = Vec::new();
    for (d, _) in &docs {
        for (e, _) in &docs2 {
            for (_, tb) in other.iter().take(2) {
                out.push((*d, *e, tb.clone()));
            }
        }
    }
    out.sort();
    out
}

/// 3 テナントの結果が期待と一致し、空でなく、他テナントの private が出ない。
fn assert_all_tenants(core: &EngineCore, hidden: &[(&str, &str, &str)], what: &str) {
    for tenant in TENANTS {
        let got = rows(core, tenant, &mut sess(), READ_V);
        assert!(!got.is_empty(), "{what}: {tenant} result is empty");
        assert_eq!(got, expected(tenant, hidden), "{what}: {tenant}");
        for (_, _, tb) in &got {
            for other in TENANTS.iter().filter(|t| **t != tenant) {
                assert!(
                    !tb.starts_with(&format!("{other}-priv-")),
                    "{what}: {tenant} saw {tb}"
                );
            }
        }
    }
}

fn create_view(core: &EngineCore) {
    ok(
        core,
        "carol",
        &mut sess(),
        &format!("CREATE VIEW v_j AS {J_BODY}"),
    );
}

#[test]
fn baseline_view_returns_each_tenants_visible_rows() {
    let (core, _g) = open();
    create_view(&core);
    assert_all_tenants(&core, &[], "baseline");
}

const TMP_DDL: &str = "CREATE TEMP TABLE tmp_o (lang text, body text, j text)";

fn assert_view_absent(core: &EngineCore, view: &str) {
    let r = exec(
        core,
        "alice",
        &mut SessionState::default(),
        &format!("SELECT * FROM {view} LIMIT 1"),
    );
    assert_eq!(
        r.expect_err(view).wire_code(),
        "42P01",
        "{view} must not exist"
    );
}

// intentional: docs/design/temp-table.md
// 一時表を参照するビューの作成は一時表の既知の制約として 0A000。外側に一時表を置いた形。
#[test]
fn view_with_a_temp_table_as_the_lateral_outer_is_refused_and_not_created() {
    let (core, _g) = open();
    let mut s = sess();
    ok(&core, "alice", &mut s, TMP_DDL);
    let sql = format!("CREATE VIEW v_t AS {}", J_BODY.replace("docs d", "tmp_o d"));
    assert_refused(exec(&core, "alice", &mut s, &sql), &sql);
    assert_view_absent(&core, "v_t");
}

// intentional: docs/design/temp-table.md
// 一時表を参照するビューの作成は一時表の既知の制約として 0A000。内側に一時表を置いた形。
#[test]
fn view_with_a_temp_table_as_the_lateral_inner_is_refused_and_not_created() {
    let (core, _g) = open();
    let mut s = sess();
    ok(&core, "alice", &mut s, TMP_DDL);
    let sql = format!(
        "CREATE VIEW v_t AS {}",
        J_BODY.replace("other x", "tmp_o x")
    );
    assert_refused(exec(&core, "alice", &mut s, &sql), &sql);
    assert_view_absent(&core, "v_t");
}

/// 永続の基表と同名の一時表を、`j` を持つ形（外側を曖昧にする docs2・内側へ束縛し直す other）で作る。
fn shadow_with_temp(core: &EngineCore, tenant: &str, s: &mut SessionState) {
    for table in ["docs2", "other"] {
        ok(
            core,
            tenant,
            s,
            &format!("CREATE TEMP TABLE {table} (lang text, body text, j text)"),
        );
        for (id, lang) in [("a", "ja"), ("b", "ja")] {
            ok(
                core,
                tenant,
                s,
                &format!("INSERT INTO {table} (lang, body, j) VALUES ('{lang}', 'tmp-{tenant}-{id}', 'ja')"),
            );
        }
    }
}

// T3: 永続ビューの本文は永続カタログで解決し、同名の一時表に束縛し直されない（受理として固定する）。
#[test]
fn temp_tables_shadowing_the_base_tables_do_not_change_a_permanent_lateral_view() {
    let (core, _g) = open();
    create_view(&core);
    let mut sessions: Vec<(&str, SessionState)> = TENANTS.iter().map(|t| (*t, sess())).collect();
    for (tenant, s) in sessions.iter_mut() {
        shadow_with_temp(&core, tenant, s);
    }
    for (tenant, s) in sessions.iter_mut() {
        let got = rows(&core, tenant, s, READ_V);
        assert!(!got.is_empty(), "{tenant}: empty");
        assert_eq!(got, expected(tenant, &[]), "{tenant}: shadowed session");
        assert!(
            got.iter().all(|r| !r.2.starts_with("tmp-")),
            "{tenant}: temp canary leaked"
        );
    }
    assert_all_tenants(&core, &[], "fresh sessions");
}

// intentional: docs/design/temp-table.md
// 一時表の ALTER は一時表の既知の制約として 0A000。隠された名前への ADD COLUMN が永続側へ届かないことを固定する。
#[test]
fn add_column_on_a_name_hidden_by_a_temp_table_never_reaches_the_permanent_table() {
    let (core, _g) = open();
    create_view(&core);
    let mut s = sess();
    shadow_with_temp(&core, "alice", &mut s);
    for table in ["docs2", "other"] {
        let sql = format!("ALTER TABLE {table} ADD COLUMN j text");
        assert_refused(exec(&core, "alice", &mut s, &sql), &sql);
        assert!(!has_column(&core, table, "j"), "{table}");
        assert_eq!(rows(&core, "alice", &mut s, READ_V), expected("alice", &[]));
    }
    assert_all_tenants(&core, &[], "after shadowed ADD COLUMN");
    // 一時表を落とした後の永続側の ADD COLUMN は、作成時の解決を保つので受理され、結果は変わらない。
    for table in ["docs2", "other"] {
        ok(&core, "alice", &mut s, &format!("DROP TABLE {table}"));
        let sql = format!("ALTER TABLE {table} ADD COLUMN j text");
        ok(&core, "alice", &mut s, &sql);
        assert!(has_column(&core, table, "j"), "{table}");
    }
    assert_all_tenants(&core, &[], "after dropping the temp tables");
}

/// テナントごとに別の表へ別の条件でポリシーを張る（有効化・ポリシーは (表, テナント) ごと）。
const POLICIES: [(&str, &str, &str); 3] = [
    ("alice", "other", "alice-pub-other"),
    ("bob", "docs", "carol-pub-docs"),
    ("carol", "docs2", "alice-pub-docs2"),
];

fn hidden() -> Vec<(&'static str, &'static str, &'static str)> {
    POLICIES
        .iter()
        .map(|(tenant, table, body)| (*tenant, *table, *body))
        .collect()
}

fn apply_policies(core: &EngineCore) {
    for (tenant, table, body) in POLICIES {
        let mut s = sess();
        ok(
            core,
            tenant,
            &mut s,
            &format!("ALTER TABLE {table} ENABLE ROW LEVEL SECURITY"),
        );
        ok(
            core,
            tenant,
            &mut s,
            &format!("CREATE POLICY p4356 ON {table} USING (body <> '{body}')"),
        );
    }
}

// R1: ポリシーのある表を経由する LATERAL ビューが、テナントごとのポリシーを自テナントにだけ適用する。
#[test]
fn lateral_view_applies_each_tenants_own_policies_and_never_leaks_across_tenants() {
    let (core, _g) = open();
    create_view(&core);
    apply_policies(&core);
    assert_all_tenants(&core, &hidden(), "rls view");
    // 隠れた行が実際に結果を変えている（検査が空振りしない）。
    assert_ne!(expected("alice", &hidden()), expected("alice", &[]));
    assert_ne!(
        rows(&core, "alice", &mut sess(), READ_V),
        rows(&core, "bob", &mut sess(), READ_V)
    );
}

// ポリシーのある表を経由しても、束縛が変わりうる ADD COLUMN は受理され、結果は変わらず越境しない。
#[test]
fn add_column_through_policy_tables_keeps_the_result_for_every_tenant() {
    // 変種ごとに新しいフィクスチャで流す（列の重複を避ける）。テナントごとに 1 変種ずつ当てる。
    let variants = [
        ("alice", "ALTER TABLE docs2 ADD COLUMN j text", "docs2"),
        ("bob", "ALTER TABLE other ADD COLUMN j text", "other"),
        (
            "carol",
            "ALTER TABLE docs2 ADD COLUMN j text DEFAULT 'ja'",
            "docs2",
        ),
        (
            "alice",
            "ALTER TABLE other ADD COLUMN k int, ADD COLUMN j text",
            "other",
        ),
    ];
    for (tenant, sql, table) in variants {
        let (core, _g) = open();
        create_view(&core);
        apply_policies(&core);
        ok(
            &core,
            "carol",
            &mut sess(),
            "CREATE VIEW v2 AS SELECT did, eid, tb FROM v_j LIMIT 100",
        );
        ok(&core, tenant, &mut sess(), sql);
        assert!(has_column(&core, table, "j"), "{tenant}: {sql}");
        assert_all_tenants(&core, &hidden(), &format!("after {tenant}'s {sql}"));
        // R3: ビューのビューも同じ結果で、越境しない。
        for t in TENANTS {
            let got = rows(
                &core,
                t,
                &mut sess(),
                "SELECT * FROM v2 ORDER BY did, eid, tb LIMIT 1000",
            );
            assert!(!got.is_empty(), "v2 as {t}");
            assert_eq!(got, expected(t, &hidden()), "v2 as {t}");
        }
    }
}

#[test]
fn add_column_that_does_not_touch_the_binding_is_accepted_with_policies() {
    let (core, _g) = open();
    create_view(&core);
    apply_policies(&core);
    for (tenant, sql) in [
        ("alice", "ALTER TABLE other ADD COLUMN extra int"),
        ("bob", "ALTER TABLE docs2 ADD COLUMN extra int"),
        ("carol", "ALTER TABLE docs ADD COLUMN extra int"),
    ] {
        ok(&core, tenant, &mut sess(), sql);
    }
    assert_all_tenants(&core, &hidden(), "after unrelated ADD COLUMN");
}
