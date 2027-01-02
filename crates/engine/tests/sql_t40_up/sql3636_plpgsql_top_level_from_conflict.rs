//! PL/pgSQL の式の最上位の `FROM`（`v := 1 FROM t WHERE n >= m`）での変数と列の衝突（`42702`）の検出
//! （SQL-80 のポインタ、Issue #3636。設計記録: `docs/design/plpgsql-subset.md`「42702 の検出」）。
//!
//! 付与を 1 つでも持つ主体は `42702`、付与ゼロの主体は衝突の有無で応答が変わらない（`42501`。P0。Issue #4293）。
//! 短絡で評価されない式・値に依存して失敗する式（`LIMIT NULL`）は新しく失敗させない。
//! DO・ルーチン・トリガ本体の 3 経路で固定する。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

/// `ddl` は DDL を許す準備用のセッション。観測側（`ddl = false`）は権限ゲートを通る。
fn session(tenant: &str, role: Option<u64>, ddl: bool) -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant(tenant));
    if let Some(r) = role {
        s.bind_role_ids(r, r);
    }
    if ddl {
        s.allow_ddl();
    }
    s
}

/// 観測結果。失敗は `(SQLSTATE, 文言)`。
type Obs = Result<(), (&'static str, String)>;

/// 式の形。`{v}` は変数名。`default` は `DECLARE` の既定値の位置。
const FORMS: [(&str, &str); 3] = [
    ("assign", "v := 1 FROM t WHERE n >= {v};"),
    ("raise", "RAISE NOTICE '%', 1 FROM t WHERE n >= {v};"),
    ("default", ""),
];

fn body(form: &str, expr: &str, var: &str, tail: &str) -> String {
    let e = expr.replace("{v}", var);
    match form {
        "default" => format!(
            "DECLARE {var} INTEGER := 1; v INTEGER := 1 FROM t WHERE n >= {var}; BEGIN {tail} END"
        ),
        _ => format!("DECLARE {var} INTEGER := 1; v INTEGER; BEGIN {e} {tail} END"),
    }
}

struct World {
    core: EngineCore,
    _g: CleanupGuard,
}

/// ロール `ra`(1: 所有者)・`rb`(2: 権限なし)・`rc`(3: `n` の列権限)・`rd`(4: `m` の列権限)・
/// `re`(5: 表の SELECT) と、`(変数名, 形)` ごとの関数・トリガを用意する。
fn world(label: &str, extra: &[(&str, &str)]) -> World {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let mut ddl = session("alice", None, true);
    let mut owner = session("alice", Some(1), true);
    let run = |s: &mut SessionState, q: &str| {
        core.execute_sql_in_session(&ctx("alice"), s, q)
            .unwrap_or_else(|e| panic!("{q}: {e:?}"));
    };
    for r in ["ra", "rb", "rc", "rd", "re"] {
        run(&mut ddl, &format!("CREATE ROLE {r}"));
    }
    run(&mut ddl, "CREATE SCHEMA s0");
    for r in ["rb", "rc", "rd", "re"] {
        run(&mut owner, &format!("GRANT USAGE ON SCHEMA s0 TO {r}"));
    }
    run(&mut ddl, "CREATE TABLE t (n INTEGER, m INTEGER)");
    run(&mut ddl, "INSERT INTO t (n, m) VALUES (5, 1)");
    for q in [
        "GRANT SELECT (n) ON t TO rc",
        "GRANT SELECT (m) ON t TO rd",
        "GRANT SELECT ON t TO re",
    ] {
        run(&mut owner, q);
    }
    for var in ["m", "k"] {
        for (form, expr) in FORMS.iter().chain(extra) {
            let name = format!("{form}_{var}");
            run(
                &mut ddl,
                &format!("CREATE TABLE s0.tt_{name} (id INTEGER PRIMARY KEY)"),
            );
            for r in ["rb", "rc", "rd", "re"] {
                run(&mut owner, &format!("GRANT INSERT ON s0.tt_{name} TO {r}"));
            }
            run(
                &mut ddl,
                &format!(
                    "CREATE FUNCTION g_{name}() RETURNS trigger LANGUAGE plpgsql AS $${}$$",
                    body(form, expr, var, "RETURN NEW;")
                ),
            );
            run(
                &mut ddl,
                &format!(
                    "CREATE TRIGGER trg_{name} BEFORE INSERT ON s0.tt_{name} FOR EACH ROW EXECUTE FUNCTION g_{name}()"
                ),
            );
        }
    }
    World {
        core,
        _g: CleanupGuard(path),
    }
}

/// 呼び出しロール `role` で 3 経路（DO・ルーチン・トリガ）を流した結果。
fn observe(w: &World, role: Option<u64>, form: &str, expr: &str, var: &str) -> [Obs; 3] {
    let name = format!("{form}_{var}");
    static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let run = |q: String| -> Obs {
        let mut s = session("alice", role, false);
        w.core
            .execute_sql_in_session(&ctx("alice"), &mut s, &q)
            .map(|_| ())
            .map_err(|e| (e.wire_code(), format!("{e}")))
    };
    [
        run(format!("DO $${}$$", body(form, expr, var, ""))),
        routine(w, role, form, expr, var),
        run(format!("INSERT INTO s0.tt_{name} (id) VALUES ({id})")),
    ]
}

/// ルーチン経路。関数はセッションの登録なので、準備用のセッションで作った登録を観測側へ写す。
fn routine(w: &World, role: Option<u64>, form: &str, expr: &str, var: &str) -> Obs {
    let mut d = session("alice", None, true);
    let create = format!(
        "CREATE OR REPLACE FUNCTION f_{form}_{var}() RETURNS integer LANGUAGE plpgsql AS $${}$$",
        body(form, expr, var, "RETURN 1;")
    );
    w.core
        .execute_sql_in_session(&ctx("alice"), &mut d, &create)
        .unwrap_or_else(|e| panic!("{create}: {e:?}"));
    let mut s = session("alice", role, false);
    *s.udfs_mut() = d.udfs().clone();
    w.core
        .execute_sql_in_session(&ctx("alice"), &mut s, &format!("SELECT f_{form}_{var}()"))
        .map(|_| ())
        .map_err(|e| (e.wire_code(), format!("{e}")))
}

fn codes(o: &[Obs; 3]) -> Vec<&'static str> {
    o.iter()
        .map(|r| match r {
            Ok(()) => "ok",
            Err((c, _)) => c,
        })
        .collect()
}

/// 付与を持つ主体（未束縛・表の SELECT・列権限）は 3 経路・3 形すべてで `42702`。
/// 衝突しない変数名なら通る。
#[test]
fn readable_roles_get_42702() {
    let w = world("sql3636-readable", &[]);
    for role in [None, Some(5), Some(4), Some(3)] {
        for (form, expr) in FORMS {
            let got = observe(&w, role, form, expr, "m");
            assert_eq!(codes(&got), ["42702"; 3], "{role:?}/{form}");
        }
    }
    for role in [None, Some(5), Some(3)] {
        for (form, expr) in FORMS {
            let got = observe(&w, role, form, expr, "k");
            assert_eq!(codes(&got), ["ok"; 3], "{role:?}/{form}/k");
        }
    }
}

/// 付与ゼロの主体の応答（SQLSTATE・文言）は、衝突の有無で完全一致する（列名のオラクルを作らない）。
#[test]
fn zero_grant_role_sees_identical_responses() {
    let w = world("sql3636-unreadable", &[]);
    for (form, expr) in FORMS {
        let clash = observe(&w, Some(2), form, expr, "m");
        let plain = observe(&w, Some(2), form, expr, "k");
        assert_eq!(clash, plain, "{form}");
        assert_eq!(codes(&clash), ["42501"; 3], "{form}");
    }
}

/// 値に依存して失敗する式・評価されない分岐の式を新しく失敗させない。
#[test]
fn short_circuit_and_value_dependent_forms_do_not_fail() {
    let extra = [
        ("order_by", "v := 1 FROM t WHERE n >= {v} ORDER BY n;"),
        (
            "dead_branch",
            "IF false THEN v := 1 FROM t WHERE n >= {v}; END IF;",
        ),
    ];
    let w = world("sql3636-short", &extra);
    for (form, expr) in extra {
        let got = observe(&w, None, form, expr, "k");
        assert_eq!(codes(&got), ["ok"; 3], "{form}");
    }
    // 権限なしのロールでも、実行されない分岐の式は衝突の有無で応答が変わらない。
    let (form, expr) = extra[1];
    let clash = observe(&w, Some(2), form, expr, "m");
    let plain = observe(&w, Some(2), form, expr, "k");
    assert_eq!(clash, plain);
}

/// `FROM` を含むが表参照ではない式（`IS DISTINCT FROM`・`EXTRACT(.. FROM ..)`・`SUBSTRING(.. FROM ..)`）を
/// 変数名が列名と同名でも誤検出しない。
#[test]
fn from_inside_expression_forms_is_not_a_relation() {
    let w = world("sql3636-nonrel", &[]);
    for expr in [
        "v := n IS DISTINCT FROM 2;",
        "v := EXTRACT(year FROM DATE '2020-01-01') + n;",
        "v := SUBSTRING('abc' FROM n);",
    ] {
        let q = format!("DO $$DECLARE n INTEGER := 1; v TEXT; BEGIN {expr} END$$");
        let mut s = session("alice", None, true);
        let r = w.core.execute_sql_in_session(&ctx("alice"), &mut s, &q);
        assert!(
            !matches!(&r, Err(e) if e.wire_code() == "42702"),
            "{expr}: {r:?}"
        );
    }
}

/// 衝突列が複数あり付与が一部の列だけでも、付与を持つ主体は `42702`。
#[test]
fn mixed_readable_clash_columns_get_42702() {
    let w = world("sql3636-mixed", &[]);
    let q = "DO $$DECLARE n INTEGER := 1; m INTEGER := 1; v INTEGER; BEGIN v := 1 FROM t WHERE n >= m; END$$";
    // `rc` は `n` だけ付与を持つ。`n`・`m` の両方が衝突するので `42702`。
    let mut s = session("alice", Some(3), false);
    let err = w
        .core
        .execute_sql_in_session(&ctx("alice"), &mut s, q)
        .expect_err("conflict");
    assert_eq!(err.wire_code(), "42702");
}

/// `BEGIN` の後に列が追加された表を読む文は `40001`（Issue #4726）。取り直した Tx では、付与を持つ主体に
/// 衝突する名前が `42702`、衝突しない名前は成功する。
#[test]
fn column_added_after_begin_conflicts_for_grant_holder() {
    let w = world("sql3636-snapshot", &[]);
    let mut rc = session("alice", Some(3), false);
    let mut txn = w.core.new_session_transaction();
    let mut other = session("alice", None, true);
    w.core
        .execute_sql_in_txn(&ctx("alice"), &mut rc, &mut txn, "BEGIN")
        .expect("begin");
    w.core
        .execute_sql_in_txn(&ctx("alice"), &mut rc, &mut txn, "SELECT n FROM t")
        .expect("pin snapshot");
    w.core
        .execute_sql_in_session(
            &ctx("alice"),
            &mut other,
            "ALTER TABLE t ADD COLUMN p INTEGER",
        )
        .expect("add column");
    let mut probe = |var: &str| -> Obs {
        let q = format!(
            "DO $$DECLARE {var} INTEGER := 1; v INTEGER; BEGIN v := 1 FROM t WHERE n >= {var}; END$$"
        );
        let obs = w
            .core
            .execute_sql_in_txn(&ctx("alice"), &mut rc, &mut txn, &q)
            .map(|_| ())
            .map_err(|e| (e.wire_code(), format!("{e}")));
        // 次の観測のために Tx を取り直す（`ALTER` の後の `BEGIN`）。
        for sql in ["ROLLBACK", "BEGIN"] {
            w.core
                .execute_sql_in_txn(&ctx("alice"), &mut rc, &mut txn, sql)
                .expect(sql);
        }
        obs
    };
    let stale = probe("k");
    let plain = probe("k");
    let clash = probe("p");
    assert_eq!(stale.map_err(|e| e.0), Err("40001"));
    assert_eq!(plain, Ok(()));
    assert_eq!(clash.map_err(|e| e.0), Err("42702"));
}
