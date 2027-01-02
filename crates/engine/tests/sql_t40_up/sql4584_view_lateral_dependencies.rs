//! LATERAL を含むビューの依存先の列挙（TABLE-18 のポインタ。Issue #4584）。
//! 記録の過不足を `DROP TABLE` の可否で確かめる。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

const TABLES: [&str; 8] = [
    "a",
    "b",
    "c",
    "zz",
    "\"lateral\"",
    "\"LATERAL\"",
    "\"group\"",
    "\"A\"",
];

fn run(core: &EngineCore, sql: &str) -> Result<(), String> {
    let ctx = PolicyContext::with_visibilities("t1", [Visibility::Public, Visibility::Private])
        .expect("valid tenant");
    let mut session = SessionState::default();
    session.allow_ddl();
    core.execute_sql_in_session(&ctx, &mut session, sql)
        .map(|_| ())
        .map_err(|e| e.wire_code().to_string())
}

fn open() -> (EngineCore, CleanupGuard) {
    let path = unique_db_path("sql4584-view-deps");
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    for t in TABLES {
        let columns = if t == "a" {
            "k INTEGER, k2 INTEGER, arr INTEGER[]"
        } else {
            "k INTEGER, x INTEGER"
        };
        run(
            &core,
            &format!("CREATE TABLE {t} (embedding VECTOR(2), {columns})"),
        )
        .unwrap_or_else(|e| panic!("create {t}: {e}"));
    }
    (core, guard)
}

/// ビュー `v` の依存が `expected` と一致することを確かめる。読まない表は先に消せて、読む表は `2BP01`。
fn assert_dependencies(body: &str, expected: &[&str]) {
    let (core, _guard) = open();
    run(&core, &format!("CREATE VIEW v AS {body}"))
        .unwrap_or_else(|e| panic!("create view {body}: {e}"));
    for t in TABLES.iter().filter(|t| !expected.contains(t)) {
        assert_eq!(
            run(&core, &format!("DROP TABLE {t}")),
            Ok(()),
            "{t} is not read by {body}"
        );
    }
    for t in expected {
        assert_eq!(
            run(&core, &format!("DROP TABLE {t}")),
            Err("2BP01".to_string()),
            "{t} is read by {body}"
        );
    }
    assert_eq!(run(&core, "SELECT * FROM v LIMIT 5"), Ok(()), "{body}");
}

#[test]
fn quoted_syntax_word_tables_are_recorded() {
    assert_dependencies(
        "SELECT s.x FROM a, LATERAL (SELECT x FROM \"lateral\" WHERE k = a.k) s LIMIT 5",
        &["a", "\"lateral\""],
    );
    assert_dependencies(
        "SELECT s.x FROM \"lateral\" l, LATERAL (SELECT x FROM b WHERE b.k = l.k) s LIMIT 5",
        &["\"lateral\"", "b"],
    );
    assert_dependencies(
        "SELECT s.x FROM a JOIN \"LATERAL\" l ON a.k = l.k, \
         LATERAL (SELECT x FROM b WHERE b.k = a.k) s LIMIT 5",
        &["a", "\"LATERAL\"", "b"],
    );
    assert_dependencies(
        "SELECT s.x FROM a, LATERAL (SELECT x FROM \"group\" WHERE k = a.k) s LIMIT 5",
        &["a", "\"group\""],
    );
}

#[test]
fn lateral_view_dependencies_are_exact() {
    let cases: &[(&str, &[&str])] = &[
        // 入れ子の派生表・左側の派生表
        (
            "SELECT s.x FROM a, LATERAL (SELECT x FROM (SELECT x, k FROM c) t WHERE k = a.k) s LIMIT 5",
            &["a", "c"],
        ),
        (
            "SELECT s.x FROM (SELECT k FROM c) z, a, LATERAL (SELECT x FROM b WHERE b.k = a.k) s LIMIT 5",
            &["a", "b", "c"],
        ),
        (
            "SELECT s.x FROM LATERAL (SELECT k FROM c) z, a, \
             LATERAL (SELECT x FROM b WHERE b.k = a.k) s LIMIT 5",
            &["a", "b", "c"],
        ),
        // 相関の連鎖・後続の結合
        (
            "SELECT a.k FROM a, LATERAL (SELECT x FROM b WHERE b.k = a.k ORDER BY x LIMIT 1) s, \
             LATERAL (SELECT x FROM c WHERE c.x = s.x) t LIMIT 5",
            &["a", "b", "c"],
        ),
        (
            "SELECT a.k FROM a LEFT JOIN LATERAL (SELECT x FROM b WHERE b.k = a.k) s ON true \
             JOIN c ON c.k = a.k LIMIT 5",
            &["a", "b", "c"],
        ),
        // 非修飾の外側参照（作成の入力の綴り）と、続く句
        (
            "SELECT s.x FROM a, LATERAL (SELECT x FROM b t WHERE t.k = a.k AND t.x = k2 \
             ORDER BY x LIMIT 2) s LIMIT 5",
            &["a", "b"],
        ),
        // unnest・系列
        ("SELECT u FROM a, LATERAL unnest(a.arr) AS u LIMIT 5", &["a"]),
        ("SELECT u FROM a, LATERAL unnest(arr) AS u LIMIT 5", &["a"]),
        (
            "SELECT a.k FROM a, LATERAL generate_series(1, array_upper(a.arr, 1)) AS g LIMIT 5",
            &["a"],
        ),
        // 別名が他の表と同じ綴り・スキーマ修飾・引用つきの大文字
        (
            "SELECT c.x FROM a zz, LATERAL (SELECT x FROM b WHERE b.k = zz.k) c LIMIT 5",
            &["a", "b"],
        ),
        (
            "SELECT s.x FROM public.a, LATERAL (SELECT x FROM public.b WHERE b.k = a.k) s LIMIT 5",
            &["a", "b"],
        ),
        (
            "SELECT s.x FROM \"A\" y, LATERAL (SELECT x FROM b WHERE b.k = y.k) s LIMIT 5",
            &["\"A\"", "b"],
        ),
        // 集計
        (
            "SELECT a.k, count(*) FROM a, LATERAL (SELECT x FROM b WHERE b.k = a.k) s GROUP BY a.k",
            &["a", "b"],
        ),
    ];
    for (body, expected) in cases {
        assert_dependencies(body, expected);
    }
}

/// 列挙できない形は作成を拒否し、ビューを残さない。
// intentional: docs/design/lateral-derived-table.md
#[test]
fn unlistable_lateral_bodies_are_rejected_without_creating_the_view() {
    let cases = [
        (
            "SELECT s.x FROM a, LATERAL (SELECT x FROM b WHERE b.k = a.k UNION SELECT x FROM c) s LIMIT 5",
            "0A000",
        ),
        (
            "SELECT s.x FROM a, LATERAL (SELECT x FROM b WHERE id IN (SELECT id FROM c)) s LIMIT 5",
            "42601",
        ),
        (
            "SELECT s.x FROM a, LATERAL (SELECT x, (SELECT count(*) FROM c) FROM b WHERE b.k = a.k) s LIMIT 5",
            "42601",
        ),
        // 派生表の中の LATERAL と、LATERAL の中の CTE（名前が表と違っても同じ）。
        (
            "SELECT s.x FROM a, LATERAL (SELECT t.x FROM b, \
             LATERAL (SELECT x FROM c WHERE c.k = b.k) t WHERE b.k = a.k) s LIMIT 5",
            "0A000",
        ),
        (
            "SELECT s.x FROM a, LATERAL (WITH zz AS (SELECT k, x FROM c) \
             SELECT x FROM zz WHERE zz.k = a.k) s LIMIT 5",
            "0A000",
        ),
    ];
    let (core, _guard) = open();
    for (body, code) in cases {
        assert_eq!(
            run(&core, &format!("CREATE VIEW v AS {body}")),
            Err(code.to_string()),
            "{body}"
        );
        assert_eq!(
            run(&core, "SELECT * FROM v LIMIT 5"),
            Err("42P01".to_string())
        );
    }
}

/// 利用者の SCHEMA の表も依存に入る。
#[test]
fn schema_qualified_tables_are_recorded() {
    let (core, _guard) = open();
    for sql in [
        "CREATE SCHEMA s",
        "CREATE TABLE s.t (embedding VECTOR(2), k INTEGER, x INTEGER)",
        "CREATE TABLE s.u (embedding VECTOR(2), k INTEGER, x INTEGER)",
        "CREATE VIEW s.v AS SELECT q.x FROM s.u a, LATERAL (SELECT x FROM s.t WHERE k = a.k) q LIMIT 5",
    ] {
        assert_eq!(run(&core, sql), Ok(()), "{sql}");
    }
    for table in ["s.t", "s.u"] {
        assert_eq!(
            run(&core, &format!("DROP TABLE {table}")),
            Err("2BP01".to_string()),
            "{table}"
        );
    }
    assert_eq!(run(&core, "SELECT * FROM s.v LIMIT 5"), Ok(()));
}
