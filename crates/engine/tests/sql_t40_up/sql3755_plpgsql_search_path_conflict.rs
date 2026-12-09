//! PL/pgSQL 本体の `FROM` が `search_path` で SCHEMA の表へ解決されるときの変数と列の衝突（`42702`）の検出
//! （SQL-80 のポインタ、Issue #3755。設計記録: `docs/design/plpgsql-subset.md`「42702 の検出」）。
//!
//! 検査は本体の文が実際に読む表（`search_path` の順位で解決した表）の列で判定する。トリガ本体・`DO`・ルーチンの
//! 3 経路で、public の表の結果と一致することを固定する。他テナントの SCHEMA の同名の表は判定に使わず、
//! 他テナントの定義の有無は応答（SQLSTATE・文言・件数）を変えない（P0）。
//! `sql3719_txn_trigger_body_schema.rs` と同じ流儀（実 `Storage` ＋ `CpuScalarProvider`）。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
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

fn bound_session(tenant: &str) -> SessionState {
    let mut session = SessionState::default();
    session.allow_ddl();
    assert!(session.bind_resolution_tenant(tenant));
    session
}

fn setup(core: &EngineCore, tenant: &str, sql: &str) {
    core.execute_sql_in_session(&ctx(tenant), &mut bound_session(tenant), sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

/// 観測結果。成功は件数（トリガは `s0.tt` の行数、`DO`・ルーチンは 0）、失敗は `(SQLSTATE, 文言)`。
type Obs = Result<usize, (&'static str, String)>;

fn obs<T>(r: Result<T, engine::sql::allowlist::SqlSurfaceError>, ok: usize) -> Obs {
    r.map(|_| ok).map_err(|e| (e.wire_code(), format!("{e}")))
}

/// 本体 SQL。変数 `v` を宣言し、`FROM <from> WHERE v = 1` を置く。
fn body_sql(v: &str, from: &str, tail: &str) -> String {
    format!("DECLARE {v} INTEGER := 1; BEGIN PERFORM 1 FROM {from} WHERE {v} = 1; {tail} END")
}

/// 1 つの世界。`tenant_setup` は `(テナント, SQL)` の準備、`path` は alice の `search_path`（`SET` の右辺。
/// 無ければ既定）、`var` は変数名、`from` は本体の `FROM` の対象。トリガ・`DO`・ルーチンの結果を返す。
fn run_world(
    label: &str,
    tenant_setup: &[(&str, &str)],
    path: Option<&str>,
    var: &str,
    from: &str,
) -> [Obs; 3] {
    let (core, _g) = new_core(label);
    setup(&core, "alice", "CREATE SCHEMA s0");
    setup(
        &core,
        "alice",
        "CREATE TABLE s0.tt (id BIGINT PRIMARY KEY, body TEXT)",
    );
    for (tenant, sql) in tenant_setup {
        setup(&core, tenant, sql);
    }
    let mut session = bound_session("alice");
    let run = |session: &mut SessionState, sql: &str| {
        core.execute_sql_in_session(&ctx("alice"), session, sql)
    };
    if let Some(p) = path {
        run(&mut session, &format!("SET search_path = {p}")).expect("set search_path");
    }
    let trg = run(
        &mut session,
        &format!(
            "CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $${}$$",
            body_sql(var, from, "RETURN NEW;")
        ),
    )
    .and_then(|_| {
        run(
            &mut session,
            "CREATE TRIGGER tt BEFORE INSERT ON s0.tt FOR EACH ROW EXECUTE FUNCTION trg()",
        )
    })
    .and_then(|_| run(&mut session, "INSERT INTO s0.tt (id, body) VALUES (1, 'x')"));
    let trg_obs = match trg {
        Ok(_) => match run(&mut session, "SELECT id FROM s0.tt") {
            Ok(SqlOutcome::Query(r)) => Ok(r.rows.len()),
            other => panic!("count: {other:?}"),
        },
        Err(e) => Err((e.wire_code(), format!("{e}"))),
    };
    let do_obs = obs(
        run(&mut session, &format!("DO $${}$$", body_sql(var, from, ""))),
        0,
    );
    let rt = run(
        &mut session,
        &format!(
            "CREATE FUNCTION f() RETURNS integer LANGUAGE plpgsql AS $${}$$",
            body_sql(var, from, "RETURN 1;")
        ),
    )
    .and_then(|_| run(&mut session, "SELECT f()"));
    [trg_obs, do_obs, obs(rt, 0)]
}

const PATHS: [&str; 3] = ["trigger", "do", "routine"];

fn expect_all(label: &str, got: &[Obs; 3], code: Option<&str>) {
    for (i, o) in got.iter().enumerate() {
        match (code, o) {
            (None, Ok(_)) => {}
            (Some(c), Err((got_code, _))) if *got_code == c => {}
            _ => panic!("{label}/{}: expected {code:?}, got {o:?}", PATHS[i]),
        }
    }
}

/// 対照: public の表の列と変数の衝突は従来どおり `42702`（既定の path）。
#[test]
fn public_table_clash_is_detected_by_default() {
    let got = run_world(
        "sql3755-public",
        &[("alice", "CREATE TABLE t (x INTEGER)")],
        None,
        "x",
        "t",
    );
    expect_all("public", &got, Some("42702"));
}

/// `search_path = s1, public` の `FROM t` が `s1.t` へ解決されるとき、`s1.t` の列と変数の衝突を検出する。
#[test]
fn schema_table_resolved_by_search_path_clash_is_detected() {
    let setup_sql = [
        ("alice", "CREATE SCHEMA s1"),
        ("alice", "CREATE TABLE s1.t (x INTEGER)"),
    ];
    let got = run_world("sql3755-schema", &setup_sql, Some("s1, public"), "x", "t");
    expect_all("schema", &got, Some("42702"));
    // 列と衝突しない変数は成功する（件数は従来どおり）。
    let got = run_world(
        "sql3755-schema-ok",
        &setup_sql,
        Some("s1, public"),
        "w",
        "t",
    );
    expect_all("schema-ok", &got, None);
    assert_eq!(got[0], Ok(1));
}

/// `public` が隠れた path（`s1` のみ）でも、`s1.t` へ解決される裸の名前は `s1, public` と同じく `42702` になる。
#[test]
fn hidden_public_path_still_detects_clash_on_resolved_schema_table() {
    let setup_sql = [
        ("alice", "CREATE SCHEMA s1"),
        ("alice", "CREATE TABLE s1.t (x INTEGER)"),
    ];
    let got = run_world("sql3755-hidden-res", &setup_sql, Some("s1"), "x", "t");
    expect_all("hidden-resolved", &got, Some("42702"));
    let got = run_world("sql3755-hidden-res-ok", &setup_sql, Some("s1"), "w", "t");
    expect_all("hidden-resolved-ok", &got, None);
}

/// 順位: 先の SCHEMA の表だけを読む。後ろの SCHEMA・public の同名の表の列は判定に使わない。
#[test]
fn search_path_order_decides_which_table_is_read() {
    let all = [
        ("alice", "CREATE SCHEMA s1"),
        ("alice", "CREATE SCHEMA s2"),
        ("alice", "CREATE TABLE s1.t (x INTEGER)"),
        ("alice", "CREATE TABLE s2.t (y INTEGER)"),
        ("alice", "CREATE TABLE t (z INTEGER)"),
    ];
    for (i, (path, var, clash)) in [
        ("s2, s1, public", "x", false),
        ("s2, s1, public", "y", true),
        ("s2, s1, public", "z", false),
        ("s1, s2, public", "x", true),
        ("s1, s2, public", "y", false),
        ("public, s1", "z", true),
        ("public, s1", "x", false),
    ]
    .into_iter()
    .enumerate()
    {
        let got = run_world(&format!("sql3755-order-{i}"), &all, Some(path), var, "t");
        expect_all(&format!("{path}/{var}"), &got, clash.then_some("42702"));
    }
}

/// `public` が隠れた path では、衝突の有無によらず裸の名前は `42P01`（`42702` で表の存在を示さない）。
#[test]
fn hidden_public_name_is_not_found_regardless_of_clash() {
    let got = run_world(
        "sql3755-hidden",
        &[
            ("alice", "CREATE SCHEMA s9"),
            ("alice", "CREATE TABLE t (x INTEGER)"),
        ],
        Some("s9"),
        "x",
        "t",
    );
    expect_all("hidden", &got, Some("42P01"));
}

/// 一時表が優先で、同名の public の表の列では判定しない。
#[test]
fn temp_table_shadows_public_table_for_detection() {
    let (core, _g) = new_core("sql3755-temp");
    setup(&core, "alice", "CREATE TABLE t (x INTEGER)");
    let mut session = bound_session("alice");
    let run = |session: &mut SessionState, sql: &str| {
        core.execute_sql_in_session(&ctx("alice"), session, sql)
    };
    run(&mut session, "CREATE TEMPORARY TABLE t (q INTEGER)").expect("temp");
    let r = run(&mut session, &format!("DO $${}$$", body_sql("x", "t", "")));
    assert!(r.is_ok(), "temp table must win: {r:?}");
}

/// 越境: 他テナントの SCHEMA・同名の表の有無・形は alice の応答を変えない。陽性対照として alice 自身の表なら `42702`。
#[test]
fn other_tenants_tables_do_not_change_the_response() {
    for (path, var, schema) in [("s, public", "x", "s"), ("vault, public", "y", "vault")] {
        let create_schema = format!("CREATE SCHEMA {schema}");
        let wide = format!("CREATE TABLE {schema}.t (x INTEGER, y INTEGER)");
        let narrow = format!("CREATE TABLE {schema}.t (w INTEGER)");
        let run = |label: &str, w: &[(&str, &str)]| {
            run_world(
                &format!("sql3755-x-{label}-{schema}"),
                w,
                Some(path),
                var,
                "t",
            )
        };
        let absent = run("absent", &[]);
        let present = run(
            "present",
            &[
                ("bob", &create_schema),
                ("bob", &wide),
                ("carol", &create_schema),
                ("carol", &wide),
            ],
        );
        assert_eq!(absent, present, "{schema}: other tenants must not matter");
        // 他テナントの SCHEMA だけでは `t` は alice の SCHEMA に解決されず、public の `t`（無い）を引く。
        expect_all(schema, &present, Some("42P01"));
        // 陽性対照。
        let own = run("own", &[("alice", &create_schema), ("alice", &wide)]);
        expect_all(schema, &own, Some("42702"));
        // alice の表の形が優先で、bob の同名の表の形は使わない。
        let shaped = run(
            "shaped",
            &[
                ("alice", &create_schema),
                ("alice", &narrow),
                ("bob", &create_schema),
                ("bob", &wide),
            ],
        );
        expect_all(schema, &shaped, None);
    }
}
/// DDL を積んだ Tx のトリガ本体は、同じ Tx で変えた SCHEMA の表の形で判定する。DDL を先に済ませた世界と一致する。
#[test]
fn trigger_body_reads_the_shape_changed_in_the_same_tx() {
    let fire = |in_tx: bool, label: &str, var: &str| -> Obs {
        let (core, _g) = new_core(label);
        setup(&core, "alice", "CREATE SCHEMA s0");
        setup(&core, "alice", "CREATE SCHEMA s1");
        setup(&core, "alice", "CREATE TABLE s0.tt (id BIGINT PRIMARY KEY)");
        setup(&core, "alice", "CREATE TABLE s1.t (x INTEGER)");
        let mut session = bound_session("alice");
        let c = ctx("alice");
        core.execute_sql_in_session(&c, &mut session, "SET search_path = s1, public")
            .expect("set path");
        let ddl = "ALTER TABLE s1.t ADD COLUMN y INTEGER";
        if !in_tx {
            core.execute_sql_in_session(&c, &mut session, ddl)
                .expect("ddl");
        }
        let func = format!(
            "CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $${}$$",
            body_sql(var, "t", "RETURN NEW;")
        );
        core.execute_sql_in_session(&c, &mut session, &func)
            .expect("fn");
        core.execute_sql_in_session(
            &c,
            &mut session,
            "CREATE TRIGGER tt BEFORE INSERT ON s0.tt FOR EACH ROW EXECUTE FUNCTION trg()",
        )
        .expect("trigger");
        let mut txn = core.new_session_transaction();
        core.execute_sql_in_txn(&c, &mut session, &mut txn, "BEGIN")
            .expect("begin");
        if in_tx {
            core.execute_sql_in_txn(&c, &mut session, &mut txn, ddl)
                .expect("ddl in tx");
        }
        let r = obs(
            core.execute_sql_in_txn(
                &c,
                &mut session,
                &mut txn,
                "INSERT INTO s0.tt (id) VALUES (1)",
            ),
            1,
        );
        let _ = core.execute_sql_in_txn(&c, &mut session, &mut txn, "ROLLBACK");
        r
    };
    for (i, (var, clash)) in [("y", true), ("x", true), ("w", false)]
        .into_iter()
        .enumerate()
    {
        let a = fire(false, &format!("sql3755-tx-a{i}"), var);
        let b = fire(true, &format!("sql3755-tx-b{i}"), var);
        assert_eq!(a, b, "{var}: same result in both worlds");
        match (clash, &a) {
            (true, Err((code, _))) => assert_eq!(*code, "42702", "{var}"),
            (false, Ok(1)) => {}
            _ => panic!("{var}: {a:?}"),
        }
    }
}

/// `public` が隠れた path でも、本体内の修飾名（`public.t`・`s1.t`）の `FROM` は構文で拒否され、検査から黙って外れない。
/// 同じ path の未修飾名は文が `42P01` になる（`bare` は修飾名の表名を含まない）。
#[test]
fn qualified_names_are_rejected_not_skipped_when_public_is_hidden() {
    let setup_sql = [
        ("alice", "CREATE SCHEMA s1"),
        ("alice", "CREATE SCHEMA s9"),
        ("alice", "CREATE TABLE s1.t (x INTEGER)"),
        ("alice", "CREATE TABLE t (x INTEGER)"),
    ];
    for (i, from) in ["s1.t", "public.t"].into_iter().enumerate() {
        let got = run_world(
            &format!("sql3755-qual-{i}"),
            &setup_sql,
            Some("s9"),
            "x",
            from,
        );
        // 本体内の修飾名の `FROM` は 42702 の検査の前に構文で拒否される（黙って通らない。fail-closed）。
        expect_all(from, &got, Some("42601"));
    }
    let got = run_world("sql3755-qual-bare", &setup_sql, Some("s9"), "x", "t");
    expect_all("bare", &got, Some("42P01"));
}

/// `EXCEPTION` で `42702` を捕捉するループ関数を `iters` 周で `SELECT f()` として呼ぶ。
fn run_catch_loop(label: &str, iters: u32) -> Result<SqlOutcome, SqlSurfaceError> {
    let (core, _g) = new_core(label);
    setup(&core, "alice", "CREATE TABLE t (x INTEGER)");
    let mut session = bound_session("alice");
    let c = ctx("alice");
    let body = format!(
        "DECLARE x INTEGER := 1; n INTEGER := 0; st TEXT := ''; BEGIN \
         FOR i IN 1..{iters} LOOP \
           BEGIN PERFORM 1 FROM t WHERE x = 1; \
           EXCEPTION WHEN OTHERS THEN n := n + 1; st := SQLSTATE; END; \
         END LOOP; \
         IF st = '42702' THEN RETURN n; END IF; RETURN -1; END"
    );
    let create = format!("CREATE FUNCTION f() RETURNS integer LANGUAGE plpgsql AS $${body}$$");
    core.execute_sql_in_session(&c, &mut session, &create)
        .expect("create");
    core.execute_sql_in_session(&c, &mut session, "SELECT f()")
}

/// 1 周目は `42702` を捕捉して `n = 1`（捕捉した SQLSTATE も `42702`）。2 周目も検査は素通りしない
/// （検査済みの記録は衝突なしで完了したときだけ残す。fail-closed）。再検出は、書き込み後は捕捉できない
/// 固定文言の `0A000` で観測する。素通りすると 2 周目の `PERFORM` が成功し、関数は成功してしまう。
/// intentional: docs/design/plpgsql-subset.md
#[test]
fn caught_conflict_is_detected_again_on_the_next_iteration() {
    match run_catch_loop("sql3755-loop1", 1) {
        Ok(SqlOutcome::Query(q)) => {
            assert_eq!(q.rows.len(), 1);
            let dbg = format!("{:?}", q.rows);
            assert!(dbg.contains("SignedInteger(1)"), "{dbg}");
        }
        other => panic!("1 iteration: expected n = 1 with 42702: {other:?}"),
    }
    match run_catch_loop("sql3755-loop2", 2) {
        Err(e) => assert_eq!(e.wire_code(), "0A000", "{e:?}"),
        Ok(r) => panic!("second iteration skipped the 42702 check: {r:?}"),
    }
}
