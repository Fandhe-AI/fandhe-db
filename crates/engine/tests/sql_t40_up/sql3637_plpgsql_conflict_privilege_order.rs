//! PL/pgSQL の変数と列の衝突検査（`42702`）と権限ゲートの順序の契約（SQL-68・RLS-10 のポインタ、Issue #3637・#4293）。
//!
//! 参照先の表に付与を 1 つも持たない主体には、衝突の有無で応答が変わらない（どちらも `42501`）。
//! 付与が 1 つでもある主体（列単位だけ・書き込みだけを含む）は従来どおり `42702`。
//! 設計: `docs/design/plpgsql-subset.md`「Issue #3637 追記」。
//! 準備は `sql80_txn_table_ddl.rs` と同じ流儀（実 `Storage` ＋ `CpuScalarProvider`、所有者 `own`・観測側 `r`）。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionLimits};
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
/// `docs` を読む 2 つの通常の plpgsql 関数 `s.f_m`／`s.f_zz`（本体の変数 `m`／`zz`）を備えた core。所有者セッションを返す。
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

/// 付与なし: 実在列と同名（m）も別名（zz）も、コード・文言とも同じ `42501`（`DO`・ルーチン）。
#[test]
fn without_any_grant_responses_are_identical_in_do_and_routine() {
    let (core, _guard, _owner) = world("sql3637-p0");
    let hit = run_as_r(&core, &do_embedded("m"));
    let miss = run_as_r(&core, &do_embedded("zz"));
    assert_eq!(code(&hit), Some("42501"), "{hit:?}");
    assert_eq!(hit, miss);
    let hit = run_as_r(&core, "SELECT s.f_m()");
    let miss = run_as_r(&core, "SELECT s.f_zz()");
    assert_eq!(code(&hit), Some("42501"), "{hit:?}");
    assert_eq!(hit, miss);
}

/// 列単位の SELECT だけ（衝突しない列 n）でも、衝突は `42702`、別名は成功する。
#[test]
fn with_column_level_select_conflict_is_42702_and_other_name_succeeds() {
    let (core, _guard, mut owner) = world("sql3637-p1");
    owner_exec(&core, &mut owner, "GRANT SELECT (n) ON docs TO r");
    assert_eq!(code(&run_as_r(&core, &do_embedded("m"))), Some("42702"));
    assert_eq!(run_as_r(&core, &do_embedded("zz")), Ok(()));
    assert_eq!(code(&run_as_r(&core, "SELECT s.f_m()")), Some("42702"));
    assert_eq!(run_as_r(&core, "SELECT s.f_zz()"), Ok(()));
}

/// 表単位の SELECT（陽性対照）: 衝突は `42702`、別名は成功する。
#[test]
fn with_table_level_select_conflict_is_42702_and_other_name_succeeds() {
    let (core, _guard, mut owner) = world("sql3637-p2");
    owner_exec(&core, &mut owner, "GRANT SELECT ON docs TO r");
    assert_eq!(code(&run_as_r(&core, &do_embedded("m"))), Some("42702"));
    assert_eq!(run_as_r(&core, &do_embedded("zz")), Ok(()));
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

fn trigger_verdict(var: &str, grant: Option<&str>, label: &str) -> Verdict {
    let (core, _guard, mut owner) = world(label);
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
    if let Some(g) = grant {
        owner_exec(&core, &mut owner, g);
    }
    run_as_r(&core, "INSERT INTO s.ev (id) VALUES (1)")
}

/// トリガ本体: 付与なしでは衝突の有無で応答が同じ `42501`。付与があれば衝突は `42702`、別名は成功する。
#[test]
fn trigger_body_without_grant_responses_are_identical() {
    let hit = trigger_verdict("m", None, "sql3637-trg-m");
    let miss = trigger_verdict("zz", None, "sql3637-trg-zz");
    assert_eq!(code(&hit), Some("42501"), "{hit:?}");
    assert_eq!(hit, miss);
    for (i, g) in ["GRANT SELECT (n) ON docs TO r", "GRANT SELECT ON docs TO r"]
        .into_iter()
        .enumerate()
    {
        let hit = trigger_verdict("m", Some(g), &format!("sql3637-trgg-m{i}"));
        let miss = trigger_verdict("zz", Some(g), &format!("sql3637-trgg-z{i}"));
        assert_eq!(code(&hit), Some("42702"), "{g}: {hit:?}");
        assert_eq!(miss, Ok(()), "{g}");
    }
}

/// 短絡で評価されない副問い合わせ: 付与なしでは衝突の有無によらず成功し、応答が同じ。
#[test]
fn short_circuited_subquery_without_grant_is_identical() {
    let (core, _guard, _owner) = world("sql3637-short");
    let hit = run_as_r(&core, &do_short_circuit("m"));
    let miss = run_as_r(&core, &do_short_circuit("zz"));
    assert_eq!(hit, Ok(()));
    assert_eq!(hit, miss);
}

/// PUBLIC への付与だけ・INHERIT の閉包経由の付与でも、付与ありとして `42702`。
#[test]
fn public_and_inherited_grants_count_as_grants() {
    let (core, _guard, mut owner) = world("sql3637-pub");
    owner_exec(&core, &mut owner, "GRANT SELECT (n) ON docs TO PUBLIC");
    assert_eq!(code(&run_as_r(&core, &do_embedded("m"))), Some("42702"));
    let (core, _guard, mut owner) = world("sql3637-inh");
    owner_exec(&core, &mut owner, "CREATE ROLE g");
    owner_exec(&core, &mut owner, "GRANT SELECT (n) ON docs TO g");
    owner_exec(&core, &mut owner, "GRANT g TO r");
    assert_eq!(code(&run_as_r(&core, &do_embedded("m"))), Some("42702"));
}

/// 束縛済み・非運用者の所有者は付与ありとして `42702`。
#[test]
fn owner_counts_as_grant_holder() {
    let (core, _guard, _owner) = world("sql3637-own");
    let mut s = role_session(1);
    core.load_session_udfs(&ctx(), &mut s).expect("load udfs");
    let got = verdict(core.execute_sql_in_session(&ctx(), &mut s, &do_embedded("m")));
    assert_eq!(code(&got), Some("42702"), "{got:?}");
}

/// 書き込みだけの主体は従来どおり `42702` で、書き込む文の `WHERE` が定数化して行が変わらない。
#[test]
fn write_only_grant_keeps_conflict_and_does_not_fail_open() {
    let cases = [
        (
            "GRANT DELETE ON docs TO r",
            "DO 'DECLARE m INTEGER := 1; BEGIN DELETE FROM docs WHERE n >= m; END'",
        ),
        (
            "GRANT UPDATE ON docs TO r",
            "DO 'DECLARE m INTEGER := 1; BEGIN UPDATE docs SET n = n WHERE n >= m; END'",
        ),
    ];
    for (i, (g, sql)) in cases.into_iter().enumerate() {
        let (core, _guard, mut owner) = world(&format!("sql3637-w{i}"));
        owner_exec(&core, &mut owner, g);
        let got = run_as_r(&core, sql);
        assert_eq!(code(&got), Some("42702"), "{g}: {got:?}");
        let rows = core
            .execute_sql_in_session(&ctx(), &mut owner, "SELECT n FROM docs")
            .expect("select");
        match rows {
            SqlOutcome::Query(q) => assert_eq!(q.rows.len(), 1, "{g}"),
            other => panic!("unexpected {other:?}"),
        }
    }
}

/// 付与ゼロの主体: 副問い合わせを含む式・最上位 `WHERE` の衝突・埋め込み書き込みでも、衝突の有無で応答が同じ。
#[test]
fn zero_grant_subquery_and_write_forms_are_identical() {
    let (core, _guard, _owner) = world("sql3637-forms");
    let forms: [fn(&str) -> String; 3] = [
        |v| {
            format!("DO 'DECLARE {v} INTEGER := 1; x INTEGER; BEGIN x := (SELECT n FROM docs WHERE n >= {v}); END'")
        },
        |v| {
            format!("DO 'DECLARE {v} INTEGER := 1; x INTEGER; BEGIN x := (SELECT 1) + 1 FROM docs WHERE n >= {v}; END'")
        },
        |v| {
            format!(
                "DO 'DECLARE {v} INTEGER := 1; BEGIN UPDATE docs SET n = 0 WHERE n >= {v}; END'"
            )
        },
    ];
    for (i, f) in forms.iter().enumerate() {
        let hit = run_as_r(&core, &f("m"));
        let miss = run_as_r(&core, &f("zz"));
        assert_eq!(hit, miss, "form {i}");
    }
    let hit = run_as_r(&core, &forms[2]("m"));
    assert_eq!(code(&hit), Some("42501"), "{hit:?}");
}

/// 明示 Tx: ACL は BEGIN 時のスナップショットから引く。付与ゼロで固定した後の別セッションの GRANT は見えず、
/// 衝突の有無で応答が同じ（失敗で Tx が中断するため、変数ごとに別の world で流す）。
#[test]
fn explicit_tx_uses_snapshot_acl_for_zero_grant() {
    let mut out = Vec::new();
    for var in ["zz", "m"] {
        let (core, _guard, mut owner) = world(&format!("sql3637-tx-{var}"));
        let c = ctx();
        let mut s = role_session(2);
        core.load_session_udfs(&c, &mut s).expect("load udfs");
        let mut txn = SessionTransaction::new(TransactionLimits::default());
        core.execute_sql_in_txn(&c, &mut s, &mut txn, "BEGIN")
            .expect("begin");
        let _ = core.execute_sql_in_txn(&c, &mut s, &mut txn, "SELECT 1");
        owner_exec(&core, &mut owner, "GRANT SELECT ON docs TO r");
        out.push(verdict(core.execute_sql_in_txn(
            &c,
            &mut s,
            &mut txn,
            &do_embedded(var),
        )));
    }
    assert_eq!(code(&out[0]), Some("42501"), "{out:?}");
    assert_eq!(out[0], out[1]);
}
