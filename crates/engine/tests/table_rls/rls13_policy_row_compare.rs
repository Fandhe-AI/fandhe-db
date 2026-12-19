//! POLICY の `USING`・`WITH CHECK` での行値の比較（SQL-9・RLS-13。Issue #4366、設計記録は
//! `docs/design/row-compare-definition-contexts.md`）の結合テスト。
//!
//! 固定する契約: 行値形のポリシーは手で展開した形と、見える行・書ける行・違反の SQLSTATE が一致する。
//! 保存と再オープンを往復しても同じ結果になる。評価の失敗は fail-closed で、他テナントの行では評価しない。
//! 受理しない形は固定文言の拒否になり、拒否された DDL は何も残さない。

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::recovery::required_op_id::OperationId;
use engine::row_codec::Value;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

/// `(tenant, id, visibility, lang, n, note)`。
type SeedRow = (
    &'static str,
    u64,
    Visibility,
    &'static str,
    i32,
    Option<&'static str>,
);

/// `ROWS` の各行は `SeedRow`。alice の id 4（n = 0）は 0 除算カナリア。
const ROWS: [SeedRow; 7] = [
    ("alice", 1, Visibility::Public, "ja", 1, Some("x")),
    ("alice", 2, Visibility::Private, "en", 2, None),
    ("alice", 3, Visibility::Public, "ja", 3, Some("y")),
    ("alice", 4, Visibility::Private, "fr", 0, None),
    ("bob", 5, Visibility::Public, "ja", 5, Some("x")),
    ("bob", 6, Visibility::Private, "ja", 6, Some("x")),
    ("carol", 7, Visibility::Public, "fr", 7, None),
];

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn schema() -> TableSchema {
    TableSchema::new(
        "docs",
        vec![
            ColumnDef::new("embedding", ColumnType::Vector(2), false),
            ColumnDef::new("lang", ColumnType::Text, false),
            ColumnDef::new("n", ColumnType::Integer, false),
            ColumnDef::new("note", ColumnType::Text, true),
            ColumnDef::new("tag", ColumnType::Text, true),
        ],
    )
}

fn seed(path: &std::path::Path) {
    let storage = Storage::open(path).expect("open storage");
    storage.create_table(&schema()).expect("create table");
    for (tenant, id, vis, lang, n, note) in ROWS {
        engine::tenant::insert_typed_row(
            &storage,
            "docs",
            &ctx(tenant),
            id,
            vis,
            &[
                Value::Vector(vec![id as f32, 0.0]),
                Value::Text(lang.to_string()),
                Value::Integer(n),
                note.map_or(Value::Null, |s| Value::Text(s.to_string())),
                Value::Null,
            ],
            &OperationId::parse(&format!("seed-{id}")).expect("op id"),
        )
        .expect("seed row");
    }
}

fn core_at(path: &std::path::Path) -> EngineCore {
    EngineCore::from_storage(
        Storage::open(path).expect("open storage"),
        Box::new(CpuScalarProvider),
    )
}

fn open_core(label: &str) -> (EngineCore, std::path::PathBuf, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    seed(&path);
    (core_at(&path), path, guard)
}

fn run_as(core: &EngineCore, tenant: &str, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    let mut s = SessionState::default();
    s.allow_ddl();
    core.execute_sql_in_session(&ctx(tenant), &mut s, sql)
}

fn ok_as(core: &EngineCore, tenant: &str, sql: &str) -> SqlOutcome {
    run_as(core, tenant, sql).unwrap_or_else(|e| panic!("{sql} must succeed: {e}"))
}

fn err_as(core: &EngineCore, tenant: &str, sql: &str) -> SqlSurfaceError {
    match run_as(core, tenant, sql) {
        Ok(o) => panic!("{sql} must fail, got {o:?}"),
        Err(e) => e,
    }
}

fn code_as(core: &EngineCore, tenant: &str, sql: &str) -> &'static str {
    err_as(core, tenant, sql).wire_code()
}

fn ids_as(core: &EngineCore, tenant: &str, sql: &str) -> Vec<u64> {
    let SqlOutcome::Query(q) = ok_as(core, tenant, sql) else {
        panic!("{sql}: not a query");
    };
    let mut v: Vec<u64> = q.rows.iter().map(|r| r.id).collect();
    v.sort_unstable();
    v
}

fn affected(o: SqlOutcome) -> u64 {
    match o {
        SqlOutcome::Update(o) => o.rows_affected,
        SqlOutcome::Delete(o) => o.rows_affected,
        SqlOutcome::Returning(r) => r.rows_affected,
        other => panic!("expected Update/Delete/Returning, got {other:?}"),
    }
}

/// 行値形と、同じ意味に手で展開した形の組。
const FORMS: [(&str, &str); 11] = [
    (
        "(n, lang) < (3, 'ja')",
        "(n < 3 OR (n = 3 AND lang < 'ja'))",
    ),
    ("(n, lang) = (3, 'ja')", "(n = 3 AND lang = 'ja')"),
    ("(n, lang) <> (3, 'ja')", "(n <> 3 OR lang <> 'ja')"),
    ("(n, lang) != (3, 'ja')", "(n <> 3 OR lang <> 'ja')"),
    ("(n, note) < (2, 'x')", "(n < 2 OR (n = 2 AND note < 'x'))"),
    (
        "(n, lang) >= (2, 'en')",
        "(n > 2 OR (n = 2 AND lang >= 'en'))",
    ),
    (
        "(n, lang) IN ((1, 'ja'), (3, 'ja'))",
        "((n = 1 AND lang = 'ja') OR (n = 3 AND lang = 'ja'))",
    ),
    (
        "(n + 1, lang) <= (4, 'ja')",
        "(n + 1 < 4 OR (n + 1 = 4 AND lang <= 'ja'))",
    ),
    // OR・NOT の内側の行値比較（トップレベルの連言以外でも展開され、過剰に見えないこと）。
    (
        "NOT (n, lang) < (3, 'ja')",
        "NOT (n < 3 OR (n = 3 AND lang < 'ja'))",
    ),
    (
        "lang = 'en' OR (n, lang) = (3, 'ja')",
        "lang = 'en' OR (n = 3 AND lang = 'ja')",
    ),
    (
        "NOT ((n, note) = (1, 'x') OR (n, lang) > (3, 'ja'))",
        "NOT ((n = 1 AND note = 'x') OR (n > 3 OR (n = 3 AND lang > 'ja')))",
    ),
];

/// ポリシーを張ってから、見える行・書き込みの成否・影響行・最終状態を 1 本のログにする。
fn exercise(core: &EngineCore, using: &str) -> Vec<String> {
    let mut log = Vec::new();
    ok_as(core, "alice", "ALTER TABLE docs ENABLE ROW LEVEL SECURITY");
    ok_as(
        core,
        "alice",
        &format!("CREATE POLICY p ON docs FOR ALL USING ({using}) WITH CHECK ({using})"),
    );
    for t in ["alice", "bob", "carol"] {
        log.push(format!(
            "{t}:{:?}",
            ids_as(core, t, "SELECT id FROM docs LIMIT 100")
        ));
    }
    for n in 0..8 {
        let sql = format!(
            "INSERT INTO docs (id, embedding, lang, n) VALUES ({}, '[0.1,0.2]', 'ja', {n}) \
             USING OPERATION_ID 'ins-{n}'",
            100 + n
        );
        log.push(match run_as(core, "alice", &sql) {
            Ok(_) => "ins-ok".to_string(),
            Err(e) => format!("ins-{}", e.wire_code()),
        });
    }
    log.push(
        match run_as(
            core,
            "alice",
            "UPDATE docs SET n = n + 1 WHERE n >= 0 USING OPERATION_ID 'upd'",
        ) {
            Ok(o) => format!("upd-{}", affected(o)),
            Err(e) => format!("upd-{}", e.wire_code()),
        },
    );
    log.push(
        match run_as(
            core,
            "alice",
            "DELETE FROM docs WHERE n >= 0 USING OPERATION_ID 'del'",
        ) {
            Ok(o) => format!("del-{}", affected(o)),
            Err(e) => format!("del-{}", e.wire_code()),
        },
    );
    ok_as(core, "alice", "ALTER TABLE docs DISABLE ROW LEVEL SECURITY");
    for t in ["alice", "bob", "carol"] {
        log.push(format!(
            "final-{t}:{:?}",
            ids_as(core, t, "SELECT id FROM docs LIMIT 100")
        ));
    }
    log
}

/// 行値形は、展開形と見える行・書ける行・違反コード・影響行・最終状態が一致する（3 テナント分）。
#[test]
fn row_form_matches_expanded_form() {
    for (i, (row_form, expanded)) in FORMS.iter().enumerate() {
        let (a, _pa, _ga) = open_core(&format!("rls13-rowcmp-a-{i}"));
        let (b, _pb, _gb) = open_core(&format!("rls13-rowcmp-b-{i}"));
        let got = exercise(&a, row_form);
        let want = exercise(&b, expanded);
        assert_eq!(got, want, "{row_form}");
    }
}

/// 見える行の絶対値（独立に手で導出）。NULL 成分は三値論理で行を通さない。
#[test]
fn row_form_visible_rows_are_as_derived() {
    let (core, _p, _g) = open_core("rls13-rowcmp-derived");
    ok_as(&core, "alice", "ALTER TABLE docs ENABLE ROW LEVEL SECURITY");
    ok_as(
        &core,
        "alice",
        "CREATE POLICY p ON docs FOR SELECT USING ((n, lang) < (3, 'ja'))",
    );
    // alice の可視行は id 1..4、bob は alice の Public（id 1・3）と自分の行、carol は同様。
    assert_eq!(
        ids_as(&core, "alice", "SELECT id FROM docs LIMIT 100"),
        vec![1, 2, 4]
    );
    assert!(!ids_as(&core, "bob", "SELECT id FROM docs LIMIT 100")
        .iter()
        .any(|i| *i == 2 || *i == 4));
    // NULL 成分（id 2・4 の note）: (n, note) < (2, 'x') は id 2 で NULL になり通さない。
    ok_as(&core, "alice", "DROP POLICY p ON docs");
    ok_as(
        &core,
        "alice",
        "CREATE POLICY p ON docs FOR SELECT USING ((n, note) < (2, 'x'))",
    );
    assert_eq!(
        ids_as(&core, "alice", "SELECT id FROM docs LIMIT 100"),
        vec![1, 4]
    );
}

/// 合成: PERMISSIVE の OR・RESTRICTIVE の AND・`ALTER POLICY` での差し替え・再オープン後も同じ。
#[test]
fn composition_alter_and_reopen() {
    let (core, path, _g) = open_core("rls13-rowcmp-compose");
    ok_as(&core, "alice", "ALTER TABLE docs ENABLE ROW LEVEL SECURITY");
    ok_as(
        &core,
        "alice",
        "CREATE POLICY pa ON docs AS PERMISSIVE FOR SELECT USING ((n, lang) < (2, 'ja'))",
    );
    ok_as(
        &core,
        "alice",
        "CREATE POLICY pb ON docs AS PERMISSIVE FOR SELECT USING ((n, lang) = (3, 'ja'))",
    );
    ok_as(
        &core,
        "alice",
        "CREATE POLICY rr ON docs AS RESTRICTIVE FOR SELECT USING ((n, lang) <> (0, 'fr'))",
    );
    let before = ids_as(&core, "alice", "SELECT id FROM docs LIMIT 100");
    assert_eq!(before, vec![1, 2, 3]);
    // 片側だけを行値形へ替える（保持側は保存テキストから再束縛される）。
    ok_as(
        &core,
        "alice",
        "ALTER POLICY pa ON docs USING ((n, lang) < (2, 'a'))",
    );
    assert_eq!(
        ids_as(&core, "alice", "SELECT id FROM docs LIMIT 100"),
        vec![1, 3]
    );
    drop(core);
    let core = core_at(&path);
    assert_eq!(
        ids_as(&core, "alice", "SELECT id FROM docs LIMIT 100"),
        vec![1, 3]
    );
}

/// テナント境界と fail-closed: 他テナントの 0 除算カナリア行では評価されず、自分の行で失敗すれば行を返さない。
#[test]
fn evaluation_failure_is_fail_closed_and_never_reads_other_tenants() {
    let (core, _p, _g) = open_core("rls13-rowcmp-canary");
    ok_as(&core, "alice", "ALTER TABLE docs ENABLE ROW LEVEL SECURITY");
    ok_as(
        &core,
        "alice",
        "CREATE POLICY p ON docs FOR ALL USING ((10 / n, n) > (0, 0))",
    );
    // alice の id 4（n = 0）は alice 自身の行なので評価は 0 除算で失敗する。
    assert_eq!(
        code_as(&core, "alice", "SELECT id FROM docs LIMIT 100"),
        "22012"
    );
    // bob・carol には id 4（Private）が見えず、評価されない。自分と Public の行だけを返す。
    let bob = ids_as(&core, "bob", "SELECT id FROM docs LIMIT 100");
    assert!(bob.iter().all(|i| *i != 2 && *i != 4), "{bob:?}");
    let carol = ids_as(&core, "carol", "SELECT id FROM docs LIMIT 100");
    assert!(carol.iter().all(|i| *i != 2 && *i != 4), "{carol:?}");
    // 失敗した書き込みは何も書かない。
    let e = err_as(
        &core,
        "alice",
        "UPDATE docs SET tag = 'z' WHERE n >= 0 USING OPERATION_ID 'u-fail'",
    );
    assert_eq!(e.wire_code(), "22012");
    let msg = e.to_string();
    assert!(!msg.contains("bob") && !msg.contains("carol"), "{msg}");
    ok_as(
        &core,
        "alice",
        "ALTER TABLE docs DISABLE ROW LEVEL SECURITY",
    );
    let tagged = ids_as(
        &core,
        "alice",
        "SELECT id FROM docs WHERE tag = 'z' LIMIT 100",
    );
    assert!(tagged.is_empty(), "{tagged:?}");
}

/// 拒否のパリティ: スカラー形と同じ SQLSTATE で拒否され、定義も台帳も残さない。
/// tracked: #3534
#[test]
fn rejected_forms_leave_no_side_effects() {
    let (core, _p, _g) = open_core("rls13-rowcmp-reject");
    ok_as(&core, "alice", "ALTER TABLE docs ENABLE ROW LEVEL SECURITY");
    ok_as(
        &core,
        "alice",
        "CREATE POLICY keep ON docs FOR SELECT USING (lang = 'ja')",
    );
    let before = ids_as(&core, "alice", "SELECT id FROM docs LIMIT 100");
    for (using, want) in [
        ("(n, tenant_id) = (1, 'a')", vec!["42601"]),
        ("(n, visibility) = (1, 'a')", vec!["42601"]),
        ("(n, nope) = (1, 1)", vec!["42703"]),
        ("(n, lang) = (1)", vec!["42601"]),
        ("ROW(n, lang) = ROW(1, 'ja')", vec!["42883"]),
        ("(n, lang) < (SELECT n, lang FROM docs)", vec!["0A000"]),
        ("(n, lang) IN (SELECT n, lang FROM docs)", vec!["42601"]),
    ] {
        let sql = format!("CREATE POLICY bad ON docs FOR SELECT USING ({using})");
        let c = code_as(&core, "alice", &sql);
        assert!(want.contains(&c), "{using}: {c}");
        let sql = format!("ALTER POLICY keep ON docs USING ({using})");
        let c = code_as(&core, "alice", &sql);
        assert!(want.contains(&c), "{using}: {c}");
    }
    assert_eq!(
        ids_as(&core, "alice", "SELECT id FROM docs LIMIT 100"),
        before
    );
    // 同じ名前で作れる（定義が残っていない）。
    ok_as(
        &core,
        "alice",
        "CREATE POLICY bad ON docs FOR SELECT USING ((n, lang) = (1, 'ja'))",
    );
}

/// 列依存のガード: 成分にだけ現れる列の DROP・RENAME はスカラー形と同じく拒否される。
#[test]
fn component_columns_are_dependency_guarded() {
    let (a, _pa, _ga) = open_core("rls13-rowcmp-dep-a");
    let (b, _pb, _gb) = open_core("rls13-rowcmp-dep-b");
    for (core, using) in [(&a, "(n, note) < (2, 'x')"), (&b, "(n < 2 OR note < 'x')")] {
        ok_as(core, "alice", "ALTER TABLE docs ENABLE ROW LEVEL SECURITY");
        ok_as(
            core,
            "alice",
            &format!("CREATE POLICY p ON docs FOR SELECT USING ({using})"),
        );
    }
    for sql in [
        "ALTER TABLE docs DROP COLUMN note",
        "ALTER TABLE docs RENAME COLUMN note TO note2",
    ] {
        let ca = code_as(&a, "alice", sql);
        let cb = code_as(&b, "alice", sql);
        assert_eq!(ca, cb, "{sql}");
    }
}

/// 上限: 長い成分列でも DDL が受理した式は読み書きの両経路で再束縛でき、過大な式は拒否されて何も残さない。
/// intentional: docs/design/row-compare-definition-contexts.md
#[test]
fn accepted_long_forms_rebind_on_read_and_write() {
    let (core, _p, _g) = open_core("rls13-rowcmp-long");
    ok_as(&core, "alice", "ALTER TABLE docs ENABLE ROW LEVEL SECURITY");
    let k = 16;
    let lhs = vec!["n"; k].join(", ");
    let rhs = vec!["1"; k].join(", ");
    ok_as(
        &core,
        "alice",
        &format!("CREATE POLICY p ON docs FOR ALL USING (({lhs}) >= ({rhs})) WITH CHECK (({lhs}) >= ({rhs}))"),
    );
    assert_eq!(
        ids_as(&core, "alice", "SELECT id FROM docs LIMIT 100"),
        vec![1, 2, 3, 5, 7]
    );
    assert_eq!(
        code_as(
            &core,
            "alice",
            "INSERT INTO docs (id, embedding, lang, n) VALUES (200, '[0.1,0.2]', 'ja', 0) \
             USING OPERATION_ID 'long-bad'"
        ),
        "42501"
    );
    ok_as(
        &core,
        "alice",
        "INSERT INTO docs (id, embedding, lang, n) VALUES (201, '[0.1,0.2]', 'ja', 2) \
         USING OPERATION_ID 'long-ok'",
    );
    // 成分が極端に多い式は束縛の予算で拒否され、副作用を残さない。
    let big = 400;
    let lhs = vec!["n"; big].join(", ");
    let rhs = vec!["1"; big].join(", ");
    let e = err_as(
        &core,
        "alice",
        &format!("CREATE POLICY huge ON docs FOR SELECT USING (({lhs}) < ({rhs}))"),
    );
    assert!(
        ["54000", "0A000", "42601"].contains(&e.wire_code()),
        "{}",
        e.wire_code()
    );
    ok_as(
        &core,
        "alice",
        "CREATE POLICY huge ON docs FOR SELECT USING ((n, lang) < (1, 'a'))",
    );
}
