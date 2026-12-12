//! PL/pgSQL の変数と列の衝突検査（`42702`）と権限ゲートの順序の現状記録（SQL-68・RLS-10 のポインタ、Issue #3637）。
//!
//! 変数名と列名の衝突検査は文の権限ゲートより先に走るため、参照先の表に付与を持たないロールでも、
//! 変数名が実在列と一致するかどうかが SQLSTATE の差（`42702` と `42501`）で分かる。ここは main の現状を
//! そのまま固定する記録で、挙動を変える実装 Issue が期待値を更新する。
//! 設計: `docs/design/plpgsql-subset.md`「Issue #3637 追記」。
//! 準備は `sql80_txn_table_ddl.rs` と同じ流儀（実 `Storage` ＋ `CpuScalarProvider`、所有者 `own`・観測側 `r`）。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

type Verdict = Result<(), (String, String)>;

fn ctx() -> PolicyContext {
    PolicyContext::with_visibilities("alice", [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn verdict(r: Result<SqlOutcome, SqlSurfaceError>) -> Verdict {
    r.map(|_| ())
        .map_err(|e| (e.wire_code().to_string(), e.to_string()))
}

fn role_session(role_id: u64) -> SessionState {
    let mut s = SessionState::default();
    s.bind_role_ids(role_id, role_id);
    assert!(s.bind_resolution_tenant("alice"));
    s
}

/// 所有者 `own`（role id 1）・観測側 `r`（role id 2）・表 `docs (n, m)`・`r` が INSERT できる表 `ev`、
/// `docs` を読む 2 つの本体のトリガ（変数 `m`／`zz`）を備えた core。所有者セッションを返す。
fn world(label: &str) -> (EngineCore, CleanupGuard, SessionState) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let c = ctx();
    let mut op = SessionState::default();
    op.allow_ddl();
    assert!(op.bind_resolution_tenant("alice"));
    for sql in ["CREATE ROLE own", "CREATE ROLE r"] {
        core.execute_sql_in_session(&c, &mut op, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let mut owner = role_session(1);
    owner.allow_ddl();
    for sql in [
        "CREATE TABLE docs (n INTEGER, m INTEGER)",
        "INSERT INTO docs (n, m) VALUES (1, 1) USING OPERATION_ID 'op-docs-1'",
        "CREATE SCHEMA s",
        "CREATE TABLE s.ev (id INTEGER)",
        "GRANT USAGE ON SCHEMA s TO r",
        "GRANT INSERT ON s.ev TO r",
        "CREATE FUNCTION s.f_m() RETURNS INTEGER LANGUAGE plpgsql AS $$ DECLARE m INTEGER := 1; x INTEGER; BEGIN SELECT n INTO x FROM docs WHERE n >= m; RETURN 1; END $$",
        "CREATE FUNCTION s.f_zz() RETURNS INTEGER LANGUAGE plpgsql AS $$ DECLARE zz INTEGER := 1; x INTEGER; BEGIN SELECT n INTO x FROM docs WHERE n >= zz; RETURN 1; END $$",
        "GRANT EXECUTE ON FUNCTION s.f_m() TO r",
        "GRANT EXECUTE ON FUNCTION s.f_zz() TO r",
    ] {
        core.execute_sql_in_session(&c, &mut owner, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    (core, CleanupGuard(path), owner)
}

fn run_as_r(core: &EngineCore, sql: &str) -> Verdict {
    let mut s = role_session(2);
    core.load_session_udfs(&ctx(), &mut s).expect("load udfs");
    verdict(core.execute_sql_in_session(&ctx(), &mut s, sql))
}

fn owner_exec(core: &EngineCore, owner: &mut SessionState, sql: &str) {
    core.execute_sql_in_session(&ctx(), owner, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

/// 変数 `var` を宣言して `docs` を読む `DO` の本体（埋め込み SQL）。
fn do_embedded(var: &str) -> String {
    format!(
        "DO 'DECLARE {var} INTEGER := 1; x INTEGER; BEGIN SELECT n INTO x FROM docs WHERE n >= {var}; END'"
    )
}

/// 評価されない枝（`true OR (...)` の右辺）の副問い合わせ。
fn do_short_circuit(var: &str) -> String {
    format!(
        "DO 'DECLARE {var} INTEGER := 1; x INTEGER; BEGIN IF true OR (SELECT count(*) FROM docs WHERE n >= {var}) > 0 THEN x := 1; END IF; END'"
    )
}

fn code(v: &Verdict) -> Option<&str> {
    v.as_ref().err().map(|e| e.0.as_str())
}

/// 付与なし: 実在列と同名（m）は `42702`、別名（zz）は `42501` で、応答が異なる（再現そのもの）。
/// 対象は埋め込み SQL（`DO`）とルーチン呼び出し。
#[test]
fn without_any_grant_conflict_code_differs_from_privilege_denial_in_do_and_routine() {
    let (core, _guard, _owner) = world("sql3637-p0");
    for build in [do_embedded] {
        let hit = run_as_r(&core, &build("m"));
        let miss = run_as_r(&core, &build("zz"));
        assert_eq!(code(&hit), Some("42702"), "{hit:?}");
        assert_eq!(code(&miss), Some("42501"), "{miss:?}");
        assert_ne!(hit, miss);
    }
    let hit = run_as_r(&core, "SELECT s.f_m()");
    let miss = run_as_r(&core, "SELECT s.f_zz()");
    assert_eq!(code(&hit), Some("42702"), "{hit:?}");
    assert_eq!(code(&miss), Some("42501"), "{miss:?}");
}

/// 列単位の SELECT だけ（衝突しない列 n）でも、衝突は `42702`、別名は成功する。
#[test]
fn with_column_level_select_conflict_is_42702_and_other_name_succeeds() {
    let (core, _guard, mut owner) = world("sql3637-p1");
    owner_exec(&core, &mut owner, "GRANT SELECT (n) ON docs TO r");
    for build in [do_embedded] {
        assert_eq!(code(&run_as_r(&core, &build("m"))), Some("42702"));
        assert_eq!(run_as_r(&core, &build("zz")), Ok(()));
    }
    assert_eq!(code(&run_as_r(&core, "SELECT s.f_m()")), Some("42702"));
    assert_eq!(run_as_r(&core, "SELECT s.f_zz()"), Ok(()));
}

/// 表単位の SELECT（陽性対照）: 衝突は `42702`、別名は成功する。
#[test]
fn with_table_level_select_conflict_is_42702_and_other_name_succeeds() {
    let (core, _guard, mut owner) = world("sql3637-p2");
    owner_exec(&core, &mut owner, "GRANT SELECT ON docs TO r");
    for build in [do_embedded] {
        assert_eq!(code(&run_as_r(&core, &build("m"))), Some("42702"));
        assert_eq!(run_as_r(&core, &build("zz")), Ok(()));
    }
    assert_eq!(code(&run_as_r(&core, "SELECT s.f_m()")), Some("42702"));
    assert_eq!(run_as_r(&core, "SELECT s.f_zz()"), Ok(()));
}

/// 最上位の SQL（C5 の基準線）: 付与なしでは列の有無によらずコード・文言とも同じ `42501`。
/// 列単位の付与があると、未付与の実在列は `42501`、存在しない列は `42703` で区別できる。
#[test]
fn top_level_sql_baseline_is_indistinguishable_without_grant() {
    let (core, _guard, mut owner) = world("sql3637-top");
    let hit = run_as_r(&core, "SELECT m FROM docs");
    let miss = run_as_r(&core, "SELECT zz FROM docs");
    assert_eq!(code(&hit), Some("42501"), "{hit:?}");
    assert_eq!(hit, miss);
    owner_exec(&core, &mut owner, "GRANT SELECT (n) ON docs TO r");
    assert_eq!(code(&run_as_r(&core, "SELECT m FROM docs")), Some("42501"));
    assert_eq!(code(&run_as_r(&core, "SELECT zz FROM docs")), Some("42703"));
}

/// トリガ本体: `r` の INSERT で発火する本体が `docs` を読むとき、付与なしでは変数名が実在列と一致するかで
/// SQLSTATE が分かれる（`DO`・ルーチンと同じ）。
#[test]
fn trigger_body_without_grant_shows_the_same_difference() {
    for (var, expected) in [("m", "42702"), ("zz", "42501")] {
        let (core, _guard, mut owner) = world(&format!("sql3637-trg-{var}"));
        owner_exec(
            &core,
            &mut owner,
            &format!(
                "CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $$ DECLARE {var} INTEGER := 1; x INTEGER; BEGIN SELECT n INTO x FROM docs WHERE n >= {var}; RETURN NEW; END $$"
            ),
        );
        owner_exec(
            &core,
            &mut owner,
            "CREATE TRIGGER t_ev AFTER INSERT ON s.ev FOR EACH ROW EXECUTE FUNCTION trg()",
        );
        let got = run_as_r(&core, "INSERT INTO s.ev (id) VALUES (1)");
        assert_eq!(code(&got), Some(expected), "{var}: {got:?}");
    }
}

/// 短絡で評価されない副問い合わせ: 付与なしでも衝突の変数名は `42702` になり、別名は `42501` にならず成功する
/// （評価されないので権限ゲートに届かない）。応答の差は評価の有無に依らず残る。
#[test]
fn short_circuited_subquery_still_reports_conflict_without_grant() {
    let (core, _guard, _owner) = world("sql3637-short");
    let hit = run_as_r(&core, &do_short_circuit("m"));
    let miss = run_as_r(&core, &do_short_circuit("zz"));
    assert_eq!(code(&hit), Some("42702"), "{hit:?}");
    assert_eq!(miss, Ok(()));
}
