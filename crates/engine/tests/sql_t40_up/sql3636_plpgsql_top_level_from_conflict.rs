//! PL/pgSQL の式の最上位の `FROM`（`v := 1 FROM t WHERE n >= m`）での変数と列の衝突（`42702`）の検出
//! （SQL-80 のポインタ、Issue #3636。設計記録: `docs/design/plpgsql-subset.md`「42702 の検出」）。
//!
//! 衝突列を読める主体は `42702`、読めない主体は衝突の有無で応答が変わらない（`42501`。P0）。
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

/// 衝突列を読める主体（所有者・表の SELECT・衝突列への列権限）は 3 経路・3 形すべてで `42702`。
/// 衝突しない変数名なら通る。
#[test]
fn readable_roles_get_42702() {
    let w = world("sql3636-readable", &[]);
    for role in [None, Some(5), Some(4)] {
        for (form, expr) in FORMS {
            let got = observe(&w, role, form, expr, "m");
            assert_eq!(codes(&got), ["42702"; 3], "{role:?}/{form}");
        }
    }
    for role in [None, Some(5)] {
        for (form, expr) in FORMS {
            let got = observe(&w, role, form, expr, "k");
            assert_eq!(codes(&got), ["ok"; 3], "{role:?}/{form}/k");
        }
    }
}

/// 衝突列を読めない主体の応答（SQLSTATE・文言）は、衝突の有無で完全一致する（列名のオラクルを作らない）。
#[test]
fn unreadable_roles_see_identical_responses() {
    let w = world("sql3636-unreadable", &[]);
    // `rb`: 権限なし。`rc`: `n` だけ読める（本体は `n` しか読まないので両方通る）。
    for (role, want) in [(Some(2), "42501"), (Some(3), "ok")] {
        for (form, expr) in FORMS {
            let clash = observe(&w, role, form, expr, "m");
            let plain = observe(&w, role, form, expr, "k");
            assert_eq!(clash, plain, "{role:?}/{form}");
            assert_eq!(codes(&clash), [want; 3], "{role:?}/{form}");
        }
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

/// 衝突列が複数あり読める列と読めない列が混在するとき、読める衝突列が 1 つでもあれば `42702`
/// （全列 AND で判定すると、非公開列 `m` の存在が応答の差で判別できる）。
#[test]
fn mixed_readable_clash_columns_get_42702() {
    let w = world("sql3636-mixed", &[]);
    let q = "DO $$DECLARE n INTEGER := 1; m INTEGER := 1; v INTEGER; BEGIN v := 1 FROM t WHERE n >= m; END$$";
    // `rc` は `n` だけ読める。`n`・`m` の両方が衝突し、読める `n` があるので `42702`。
    let mut s = session("alice", Some(3), false);
    let err = w
        .core
        .execute_sql_in_session(&ctx("alice"), &mut s, q)
        .expect_err("conflict");
    assert_eq!(err.wire_code(), "42702");
}

/// 衝突検査が読む最新スキーマにだけ存在する列（BEGIN 後に別セッションが追加）は、ACL 時点の形に無いため
/// 列権限のみのロールでは読める扱いにならない。列の追加有無で応答が変わらない（列名の存在オラクルを作らない）。
#[test]
fn column_added_after_begin_is_not_readable_by_column_grantee() {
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
        w.core
            .execute_sql_in_txn(&ctx("alice"), &mut rc, &mut txn, &q)
            .map(|_| ())
            .map_err(|e| (e.wire_code(), format!("{e}")))
    };
    // 衝突側は失敗すると Tx が中断するため、衝突しない側を先に流す。
    let plain = probe("k");
    let clash = probe("p");
    assert_eq!(plain, Ok(()));
    assert_eq!(clash, plain);
}
