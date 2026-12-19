//! VIEW 本文・部分索引・CHECK 本体での行値比較の受理（SQL-9。Issue #4365。親 #3534）の結合テスト。
//! 受理した形は手で展開した形（`a < 3 OR (a = 3 AND b < 5)` 等）と結果・SQLSTATE が一致し、
//! 再オープン後も同じになる。他テナントの行・存在情報は結果にもエラー文言にも現れない。
//! 設計記録: `docs/design/row-compare-definition-contexts.md`。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::legacy_table;
use crate::temp_db;
use legacy_table::LegacyExec as _;
use temp_db::{unique_db_path, CleanupGuard};

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn open_core(path: &std::path::Path) -> EngineCore {
    EngineCore::from_storage(
        Storage::open(path).expect("open storage"),
        Box::new(CpuScalarProvider),
    )
}

fn run(core: &EngineCore, tenant: &str, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    let mut s = SessionState::default();
    s.allow_ddl();
    // 埋め込み列つきの表は id 擬似列の契約に合わせて従来方式で作る。
    if sql.starts_with("CREATE TABLE") && sql.contains("embedding") {
        core.execute_sql_in_session_legacy(&ctx(tenant), &mut s, sql)
    } else {
        core.execute_sql_in_session(&ctx(tenant), &mut s, sql)
    }
}

fn ok(core: &EngineCore, tenant: &str, sql: &str) {
    run(core, tenant, sql).unwrap_or_else(|e| panic!("{sql} failed: {e:?}"));
}

/// 失敗を前提にした SQL の `(wire_code, メッセージ)`。
fn fail(core: &EngineCore, tenant: &str, sql: &str) -> (&'static str, String) {
    match run(core, tenant, sql) {
        Ok(o) => panic!("{sql} must fail, got {o:?}"),
        Err(e) => (e.wire_code(), e.to_string()),
    }
}

fn ids(core: &EngineCore, tenant: &str, sql: &str) -> Vec<u64> {
    let SqlOutcome::Query(r) = run(core, tenant, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
    else {
        panic!("{sql}: not a query");
    };
    let mut v: Vec<u64> = r.rows.iter().map(|r| r.id).collect();
    v.sort_unstable();
    v
}

const TENANTS: [&str; 3] = ["alice", "bob", "carol"];

const CREATE: &str = "CREATE TABLE t (embedding VECTOR(2) NOT NULL, a INTEGER, b INTEGER, s TEXT)";

/// 行は `(tenant, id, a, b)`。NULL 成分を含む（三値論理の確認）。
const ROWS: [(&str, u64, &str, &str); 12] = [
    ("alice", 1, "1", "1"),
    ("alice", 2, "3", "5"),
    ("alice", 3, "3", "NULL"),
    ("alice", 4, "2", "9"),
    ("alice", 5, "4", "0"),
    ("bob", 11, "3", "5"),
    ("bob", 12, "1", "1"),
    ("bob", 13, "0", "0"),
    ("carol", 21, "3", "4"),
    ("carol", 22, "5", "5"),
    ("carol", 23, "NULL", "1"),
    ("carol", 24, "3", "6"),
];

fn setup(label: &str) -> (std::path::PathBuf, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let core = open_core(&path);
    ok(&core, "alice", CREATE);
    for (tenant, id, a, b) in ROWS {
        insert(&core, tenant, id, a, b);
    }
    (path, guard)
}

fn insert(core: &EngineCore, tenant: &str, id: u64, a: &str, b: &str) {
    ok(
        core,
        tenant,
        &format!(
            "INSERT INTO t (id, embedding, a, b, s) VALUES \
             ({id}, '[0.1,0.2]', {a}, {b}, 'x') USING OPERATION_ID 'op{id}'"
        ),
    );
}

/// 行値の形と、手で展開した等価形。
const PAIRS: [(&str, &str); 9] = [
    ("(a, b) = (3, 5)", "a = 3 AND b = 5"),
    ("(a, b) <> (3, 5)", "(a <> 3 OR b <> 5)"),
    ("(a, b) != (3, 5)", "(a <> 3 OR b <> 5)"),
    ("(a, b) < (3, 5)", "(a < 3 OR (a = 3 AND b < 5))"),
    ("(a, b) <= (3, 5)", "(a < 3 OR (a = 3 AND b <= 5))"),
    ("(a, b) > (3, 5)", "(a > 3 OR (a = 3 AND b > 5))"),
    ("(a, b) >= (3, 5)", "(a > 3 OR (a = 3 AND b >= 5))"),
    (
        "(a, b) IN ((1, 1), (3, 5))",
        "((a = 1 AND b = 1) OR (a = 3 AND b = 5))",
    ),
    (
        "(a, b) NOT IN ((1, 1), (3, 5))",
        "((a <> 1 OR b <> 1) AND (a <> 3 OR b <> 5))",
    ),
];

/// VIEW 本文の行値比較は展開形のビューと各テナントで同じ id 集合になる（matview・再オープンも）。
#[test]
fn view_body_matches_expanded_form_and_survives_reopen() {
    let (path, _g) = setup("sql4365-view");
    let core = open_core(&path);
    for (i, (row, exp)) in PAIRS.iter().enumerate() {
        ok(
            &core,
            "alice",
            &format!("CREATE VIEW vr{i} AS SELECT id FROM t WHERE {row}"),
        );
        ok(
            &core,
            "alice",
            &format!("CREATE VIEW ve{i} AS SELECT id FROM t WHERE {exp}"),
        );
        ok(
            &core,
            "alice",
            &format!("CREATE MATERIALIZED VIEW mr{i} AS SELECT id FROM t WHERE {row}"),
        );
    }
    let mut seen = Vec::new();
    for tenant in TENANTS {
        for (i, pair) in PAIRS.iter().enumerate() {
            let r = ids(&core, tenant, &format!("SELECT id FROM vr{i} LIMIT 100"));
            let e = ids(&core, tenant, &format!("SELECT id FROM ve{i} LIMIT 100"));
            let plain = ids(
                &core,
                tenant,
                &format!("SELECT id FROM t WHERE {} LIMIT 100", pair.0),
            );
            assert_eq!(r, e, "{tenant} {}", pair.0);
            assert_eq!(r, plain, "{tenant} {}", pair.0);
            seen.push((tenant, i, r));
        }
    }
    // 他テナントの id は現れない（alice は 1..=5、bob は 11..=13、carol は 21..=24）。
    for (tenant, _, r) in &seen {
        let range = match *tenant {
            "alice" => 1..=5,
            "bob" => 11..=13,
            _ => 21..=24,
        };
        assert!(r.iter().all(|i| range.contains(i)), "{tenant}: {r:?}");
    }
    // 具体値の固定（alice の `<`: id1 (1,1) と id4 (2,9)。id3 は b が NULL で UNKNOWN）。
    assert_eq!(
        ids(&core, "alice", "SELECT id FROM vr3 LIMIT 100"),
        vec![1, 4]
    );
    for (i, _) in PAIRS.iter().enumerate() {
        ok(&core, "alice", &format!("REFRESH MATERIALIZED VIEW mr{i}"));
    }
    drop(core);
    let core = open_core(&path);
    for (tenant, i, want) in &seen {
        assert_eq!(
            &ids(&core, tenant, &format!("SELECT id FROM vr{i} LIMIT 100")),
            want,
            "reopen {tenant} {i}"
        );
    }
}

/// 評価後射影形（集計・LIMIT）の本文は、展開形と同じ結果か同じ SQLSTATE になる。
#[test]
fn projected_view_bodies_match_expanded_form() {
    let (path, _g) = setup("sql4365-projected");
    let core = open_core(&path);
    for (i, (row, exp)) in PAIRS.iter().enumerate().take(5) {
        for (kind, body) in [
            ("agg", "SELECT count(*) AS n FROM t WHERE {} "),
            ("lim", "SELECT id FROM t WHERE {} ORDER BY id LIMIT 3"),
        ] {
            let mk = |name: &str, pred: &str| {
                run(
                    &core,
                    "alice",
                    &format!("CREATE VIEW {name} AS {}", body.replace("{}", pred)),
                )
            };
            let a = mk(&format!("pr_{kind}{i}"), row);
            let b = mk(&format!("pe_{kind}{i}"), exp);
            assert_eq!(
                a.as_ref().map(|_| ()).map_err(|e| e.wire_code()),
                b.as_ref().map(|_| ()).map_err(|e| e.wire_code()),
                "{kind} {row}"
            );
            if a.is_ok() {
                for tenant in TENANTS {
                    let q = |n: &str| {
                        run(&core, tenant, &format!("SELECT * FROM {n} LIMIT 100"))
                            .map(|o| format!("{o:?}"))
                            .map_err(|e| e.wire_code())
                    };
                    assert_eq!(
                        q(&format!("pr_{kind}{i}")),
                        q(&format!("pe_{kind}{i}")),
                        "{tenant} {kind} {row}"
                    );
                }
            }
        }
    }
}

/// WITH CHECK OPTION: 違反は `44000`、適合は成功で、展開形のビューと一致する。
#[test]
fn with_check_option_matches_expanded_form() {
    let (path, _g) = setup("sql4365-wco");
    let core = open_core(&path);
    ok(
        &core,
        "alice",
        "CREATE VIEW wr AS SELECT id, embedding, a, b FROM t WHERE (a, b) < (3, 5) WITH CHECK OPTION",
    );
    ok(
        &core,
        "alice",
        "CREATE VIEW we AS SELECT id, embedding, a, b FROM t WHERE (a < 3 OR (a = 3 AND b < 5)) WITH CHECK OPTION",
    );
    for (v, base) in [("wr", 100u64), ("we", 200)] {
        ok(
            &core,
            "alice",
            &format!(
                "INSERT INTO {v} (id, embedding, a, b) VALUES ({base}, '[0.1,0.2]', 2, 0) USING OPERATION_ID 'w{base}'"
            ),
        );
        let (c, m) = fail(
            &core,
            "alice",
            &format!(
                "INSERT INTO {v} (id, embedding, a, b) VALUES ({}, '[0.1,0.2]', 3, 5) USING OPERATION_ID 'w{}'",
                base + 1,
                base + 1
            ),
        );
        assert_eq!(c, "44000", "{v}");
        assert!(!m.contains("bob") && !m.contains("carol"), "{m}");
        let (c, _) = fail(
            &core,
            "alice",
            &format!("UPDATE {v} SET a = 9 WHERE id = {base} USING OPERATION_ID 'u{base}'"),
        );
        assert_eq!(c, "44000", "{v} update");
    }
    // 違反した書き込みは何も残さず、同じ OPERATION_ID が新規として成功する。
    ok(
        &core,
        "alice",
        "INSERT INTO wr (id, embedding, a, b) VALUES (101, '[0.1,0.2]', 0, 0) USING OPERATION_ID 'w101'",
    );
    drop(core);
    let core = open_core(&path);
    let (c, _) = fail(
        &core,
        "alice",
        "INSERT INTO wr (id, embedding, a, b) VALUES (102, '[0.1,0.2]', 4, 4) USING OPERATION_ID 'w102'",
    );
    assert_eq!(c, "44000", "after reopen");
}

/// 部分索引（通常・UNIQUE）: 述語の内側だけが対象で、結果は索引なしと一致し、再オープン後も同じ。
#[test]
fn partial_index_accepts_row_compare() {
    let (path, _g) = setup("sql4365-index");
    let core = open_core(&path);
    let before: Vec<Vec<u64>> = TENANTS
        .iter()
        .map(|t| ids(&core, t, "SELECT id FROM t WHERE (a, b) < (3, 5) LIMIT 100"))
        .collect();
    ok(
        &core,
        "alice",
        "CREATE INDEX i1 ON t (a) WHERE (a, b) < (3, 5)",
    );
    ok(
        &core,
        "alice",
        "CREATE UNIQUE INDEX u1 ON t (s) WHERE (a, b) = (9, 9)",
    );
    for (n, t) in TENANTS.iter().enumerate() {
        assert_eq!(
            ids(&core, t, "SELECT id FROM t WHERE (a, b) < (3, 5) LIMIT 100"),
            before[n],
            "{t}"
        );
    }
    // 述語の外の行は UNIQUE の対象外。内側（a = 9 かつ b = 9）で初めて衝突する。
    insert(&core, "alice", 50, "9", "9");
    insert(&core, "alice", 51, "1", "1");
    let (c, m) = fail(
        &core,
        "alice",
        "INSERT INTO t (id, embedding, a, b, s) VALUES (52, '[0.1,0.2]', 9, 9, 'x') USING OPERATION_ID 'op52'",
    );
    assert_eq!(c, "23505");
    assert!(!m.contains("bob") && !m.contains("carol"), "{m}");
    drop(core);
    let core = open_core(&path);
    let (c, _) = fail(
        &core,
        "alice",
        "INSERT INTO t (id, embedding, a, b, s) VALUES (53, '[0.1,0.2]', 9, 9, 'x') USING OPERATION_ID 'op53'",
    );
    assert_eq!(c, "23505", "after reopen");
}

/// CHECK: `CREATE TABLE`・`ADD CONSTRAINT` の双方で違反は `23514`、UNKNOWN は合格。
/// 展開形の CHECK と一致し、再オープン後も同じ。
#[test]
fn check_constraint_accepts_row_compare() {
    let path = unique_db_path("sql4365-check");
    let _g = CleanupGuard(path.clone());
    let core = open_core(&path);
    ok(
        &core,
        "alice",
        "CREATE TABLE c (a INTEGER, b INTEGER, CHECK ((a, b) < (3, 5)))",
    );
    ok(
        &core,
        "alice",
        "CREATE TABLE e (a INTEGER, b INTEGER, CHECK ((a < 3 OR (a = 3 AND b < 5))))",
    );
    for tbl in ["c", "e"] {
        for (i, (a, b)) in [("1", "1"), ("2", "NULL"), ("NULL", "NULL")]
            .into_iter()
            .enumerate()
        {
            ok(
                &core,
                "alice",
                &format!(
                    "INSERT INTO {tbl} (a, b) VALUES ({a}, {b}) USING OPERATION_ID '{tbl}ok{i}'"
                ),
            );
        }
        let (code, msg) = fail(
            &core,
            "bob",
            &format!("INSERT INTO {tbl} (a, b) VALUES (3, 5) USING OPERATION_ID '{tbl}bad'"),
        );
        assert_eq!(code, "23514", "{tbl}");
        assert!(!msg.contains("alice") && !msg.contains("carol"), "{msg}");
    }
    // 既存行が違反していると ADD CONSTRAINT は `23514`。
    ok(&core, "alice", "CREATE TABLE d (a INTEGER, b INTEGER)");
    ok(
        &core,
        "alice",
        "INSERT INTO d (a, b) VALUES (3, 5) USING OPERATION_ID 'd1'",
    );
    let (code, _) = fail(
        &core,
        "alice",
        "ALTER TABLE d ADD CONSTRAINT k CHECK ((a, b) < (3, 5))",
    );
    assert_eq!(code, "23514");
    ok(&core, "alice", "CREATE TABLE f (a INTEGER, b INTEGER)");
    ok(
        &core,
        "alice",
        "INSERT INTO f (a, b) VALUES (1, 5) USING OPERATION_ID 'f1'",
    );
    ok(
        &core,
        "alice",
        "ALTER TABLE f ADD CONSTRAINT k CHECK ((a, b) <> (3, 5))",
    );
    // 行値の `IN` / `NOT IN`。式左辺の `IN` は従来どおり CHECK では受理しない。
    ok(
        &core,
        "alice",
        "CREATE TABLE g (a INTEGER, b INTEGER, CHECK ((a, b) IN ((1, 1), (2, 2))), CHECK ((a, b) NOT IN ((7, 7))))",
    );
    ok(
        &core,
        "alice",
        "INSERT INTO g (a, b) VALUES (2, 2) USING OPERATION_ID 'g1'",
    );
    for (i, (a, b)) in [(1, 2), (7, 7)].into_iter().enumerate() {
        let (code, _) = fail(
            &core,
            "bob",
            &format!("INSERT INTO g (a, b) VALUES ({a}, {b}) USING OPERATION_ID 'gbad{i}'"),
        );
        assert_eq!(code, "23514", "g {a},{b}");
    }
    let (code, _) = fail(
        &core,
        "alice",
        "CREATE TABLE h (a INTEGER, CHECK ((a + 1) IN (1, 2)))",
    );
    assert_eq!(code, "42601");
    drop(core);
    let core = open_core(&path);
    for tbl in ["c", "e"] {
        let (code, _) = fail(
            &core,
            "carol",
            &format!("INSERT INTO {tbl} (a, b) VALUES (4, 0) USING OPERATION_ID '{tbl}bad2'"),
        );
        assert_eq!(code, "23514", "reopen {tbl}");
    }
    let (code, _) = fail(
        &core,
        "alice",
        "INSERT INTO f (a, b) VALUES (3, 5) USING OPERATION_ID 'f2'",
    );
    assert_eq!(code, "23514", "reopen ADD CONSTRAINT");
}

/// 行値の成分でだけ参照される列は、CHECK・VIEW・部分索引の依存列として追随する（改名）／守られる（DROP）。
#[test]
fn ddl_follows_columns_referenced_only_in_row_components() {
    let path = unique_db_path("sql4365-ddl");
    let _g = CleanupGuard(path.clone());
    let core = open_core(&path);
    ok(
        &core,
        "alice",
        "CREATE TABLE r (a INTEGER, b INTEGER, z INTEGER, w INTEGER)",
    );
    ok(
        &core,
        "alice",
        "ALTER TABLE r ADD CONSTRAINT k CHECK ((a, b) < (3, 5))",
    );
    ok(
        &core,
        "alice",
        "CREATE VIEW rv AS SELECT a, w FROM r WHERE (a, w) < (3, 5)",
    );
    ok(
        &core,
        "alice",
        "CREATE INDEX ri ON r (z) WHERE (a, b) < (3, 5)",
    );
    // DROP COLUMN は依存を壊さず拒否する（展開形の定義と同じ SQLSTATE）。
    ok(&core, "alice", "CREATE TABLE r2 (a INTEGER, b INTEGER)");
    ok(
        &core,
        "alice",
        "ALTER TABLE r2 ADD CONSTRAINT k CHECK ((a < 3 OR (a = 3 AND b < 5)))",
    );
    let (exp, _) = fail(&core, "alice", "ALTER TABLE r2 DROP COLUMN b");
    let (got, _) = fail(&core, "alice", "ALTER TABLE r DROP COLUMN b");
    assert_eq!(got, exp, "check dependency on drop");
    // w はビューの行値成分だけで参照される（索引キー z とは重ならない）。
    let (got, _) = fail(&core, "alice", "ALTER TABLE r DROP COLUMN w");
    assert!(!got.is_empty());
    // RENAME は全定義へ追随し、改名後も同じ結果になる。
    ok(&core, "alice", "ALTER TABLE r RENAME COLUMN b TO bb");
    ok(&core, "alice", "ALTER TABLE r RENAME COLUMN w TO ww");
    ok(&core, "alice", "SELECT a, ww FROM rv LIMIT 10");
    let (c, _) = fail(
        &core,
        "alice",
        "INSERT INTO r (a, bb) VALUES (3, 5) USING OPERATION_ID 'r1'",
    );
    assert_eq!(c, "23514");
    drop(core);
    let core = open_core(&path);
    ok(&core, "alice", "SELECT a, ww FROM rv LIMIT 10");
    let (c, _) = fail(
        &core,
        "alice",
        "INSERT INTO r (a, bb) VALUES (4, 0) USING OPERATION_ID 'r2'",
    );
    assert_eq!(c, "23514");
}

/// 成分の禁止要素: 展開形と同じ拒否になる（セッション UDF・現在時刻・json 関数）。
#[test]
fn component_checks_apply_in_each_context() {
    let (path, _g) = setup("sql4365-components");
    let core = open_core(&path);
    for comp in ["now()", "current_timestamp"] {
        let v = format!("CREATE VIEW vb AS SELECT id FROM t WHERE (a, b) < ({comp}, 5)");
        let (c, _) = fail(&core, "alice", &v);
        let (c2, _) = fail(
            &core,
            "alice",
            &format!("CREATE VIEW vb2 AS SELECT id FROM t WHERE a < {comp}"),
        );
        assert_eq!(c, c2, "view {comp}");
        let (c, _) = fail(
            &core,
            "alice",
            &format!("CREATE INDEX ib ON t (a) WHERE (a, b) < ({comp}, 5)"),
        );
        let (c2, _) = fail(
            &core,
            "alice",
            &format!("CREATE INDEX ib2 ON t (a) WHERE a < {comp}"),
        );
        assert_eq!(c, c2, "index {comp}");
        let (c, _) = fail(
            &core,
            "alice",
            &format!("ALTER TABLE t ADD CONSTRAINT kb CHECK ((a, b) < ({comp}, 5))"),
        );
        let (c2, _) = fail(
            &core,
            "alice",
            &format!("ALTER TABLE t ADD CONSTRAINT kb2 CHECK (a < {comp})"),
        );
        assert_eq!(c, c2, "check {comp}");
    }
    // CHECK 本体の禁止要素（配列関数・距離式）は成分でも `42601`。
    let (c, _) = fail(
        &core,
        "alice",
        "ALTER TABLE t ADD CONSTRAINT kc CHECK ((a, b) < (array_length(ARRAY[1], 1), 5))",
    );
    let (c2, _) = fail(
        &core,
        "alice",
        "ALTER TABLE t ADD CONSTRAINT kc2 CHECK (a < array_length(ARRAY[1], 1))",
    );
    assert_eq!(c, c2);
    // 拒否された定義は残らず、同名の通常定義が成功する。
    ok(
        &core,
        "alice",
        "CREATE VIEW vb AS SELECT id FROM t WHERE (a, b) < (3, 5)",
    );
    ok(
        &core,
        "alice",
        "CREATE INDEX ib ON t (a) WHERE (a, b) < (3, 5)",
    );
}

/// 部分索引の成分に日時列とゾーンなしの文字列を置くと、展開形と同じ `42P17` になる。
#[test]
fn partial_index_datetime_components_are_rechecked() {
    let path = unique_db_path("sql4365-tz");
    let _g = CleanupGuard(path.clone());
    let core = open_core(&path);
    ok(&core, "alice", "CREATE TABLE z (n INTEGER, ts TIMESTAMPTZ)");
    let (exp, _) = fail(
        &core,
        "alice",
        "CREATE INDEX ze ON z (n) WHERE ts > '2024-01-01 00:00:00'",
    );
    let (got, _) = fail(
        &core,
        "alice",
        "CREATE INDEX zr ON z (n) WHERE (n, ts) > (1, '2024-01-01 00:00:00')",
    );
    assert_eq!(got, exp);
    let (exp, _) = fail(&core, "alice", "CREATE INDEX ze2 ON z (n) WHERE ts > 'now'");
    let (got, _) = fail(
        &core,
        "alice",
        "CREATE INDEX zr2 ON z (n) WHERE (n, ts) > (1, 'now')",
    );
    assert_eq!(got, exp);
}

/// 受理しない形は固定文言の拒否のまま、何も残さない。
/// tracked: #3534
#[test]
fn unsupported_forms_leave_no_side_effects() {
    let (path, _g) = setup("sql4365-sideeffects");
    let core = open_core(&path);
    let count = |tenant: &str| ids(&core, tenant, "SELECT id FROM t LIMIT 100").len();
    let before = count("alice");
    for sql in [
        "CREATE POLICY p ON t FOR SELECT USING ((a, b) < (3, 5))",
        "CREATE VIEW vs AS SELECT id FROM t WHERE (a, b) < (SELECT 3, 5)",
        "CREATE INDEX isb ON t (a) WHERE (a, b) < (SELECT 3, 5)",
    ] {
        let (c, m) = fail(&core, "alice", sql);
        assert!(["0A000", "42601"].contains(&c), "{sql}: {c} {m}");
        assert!(!m.contains("bob") && !m.contains("carol"), "{m}");
    }
    assert_eq!(count("alice"), before);
    // 拒否された名前は残っておらず、通常の定義が成功する。
    ok(
        &core,
        "alice",
        "CREATE VIEW vs AS SELECT id FROM t WHERE (a, b) < (3, 5)",
    );
    ok(
        &core,
        "alice",
        "CREATE VIEW vn AS SELECT id FROM t WHERE a < 3",
    );
    // `23514` で拒否された INSERT は台帳を残さない。
    ok(
        &core,
        "alice",
        "ALTER TABLE t ADD CONSTRAINT kk CHECK ((a, b) < (9, 9))",
    );
    let (c, _) = fail(
        &core,
        "alice",
        "INSERT INTO t (id, embedding, a, b, s) VALUES (70, '[0.1,0.2]', 9, 9, 'x') USING OPERATION_ID 'rej'",
    );
    assert_eq!(c, "23514");
    assert_eq!(count("alice"), before);
    ok(
        &core,
        "alice",
        "INSERT INTO t (id, embedding, a, b, s) VALUES (70, '[0.1,0.2]', 1, 1, 'x') USING OPERATION_ID 'rej'",
    );
    assert_eq!(count("alice"), before + 1);
}

/// 往復: 算術式・負数・引用符を含む文字列・予約語名の列を成分に置いても、保存・再オープン後に同じ結果になる。
#[test]
fn stored_definitions_roundtrip_through_reopen() {
    let path = unique_db_path("sql4365-roundtrip");
    let _g = CleanupGuard(path.clone());
    let want;
    {
        let core = open_core(&path);
        ok(
            &core,
            "alice",
            "CREATE TABLE q (embedding VECTOR(2) NOT NULL, a INTEGER, ord INTEGER, s TEXT)",
        );
        for (id, a, o, s) in [
            (1, 1, 2, "it''s"),
            (2, -3, 4, ""),
            (3, 5, -1, "z"),
            (4, 0, 0, "it''s"),
        ] {
            ok(
                &core,
                "alice",
                &format!(
                    "INSERT INTO q (id, embedding, a, ord, s) VALUES \
                     ({id}, '[0.1,0.2]', {a}, {o}, '{s}') USING OPERATION_ID 'q{id}'"
                ),
            );
        }
        ok(
            &core,
            "alice",
            "CREATE VIEW qv AS SELECT id FROM q WHERE (a + 1, ord, s) <= (-2, 4, 'it''s') OR (s, a) = ('', -3)",
        );
        ok(
            &core,
            "alice",
            "CREATE INDEX qi ON q (a) WHERE (a + 1, ord) > (-1, -5)",
        );
        ok(
            &core,
            "alice",
            "ALTER TABLE q ADD CONSTRAINT qk CHECK ((a * 2, ord) <> (100, 100))",
        );
        want = ids(&core, "alice", "SELECT id FROM qv LIMIT 100");
        assert!(!want.is_empty());
    }
    let core = open_core(&path);
    assert_eq!(ids(&core, "alice", "SELECT id FROM qv LIMIT 100"), want);
    let (c, _) = fail(
        &core,
        "alice",
        "INSERT INTO q (id, embedding, a, ord, s) VALUES (9, '[0.1,0.2]', 50, 100, 'x') USING OPERATION_ID 'q9'",
    );
    assert_eq!(c, "23514");
}
