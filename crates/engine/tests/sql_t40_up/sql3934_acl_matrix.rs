//! ACL 主体ごとの Tx 内 `CREATE TABLE ... AS` の行列（SQL-52・SQL-80 のポインタ、Issue #3934。
//! 設計記録: `docs/design/explicit-transaction.md`「#3934 の実装記録」）。
//!
//! 世界: 運用者が `ra`（ID 1）・`rb`（ID 2）を作り、`ra` が `tc`（1 行）を作って `rb` へ付与し、`rb` 所有の SCHEMA `so` を作る。
//! 作成先は public の `dst`・SCHEMA 配下の `s.dst`・無い SCHEMA の `nos.dst`、入口は簡易クエリと拡張クエリ。
//! DDL 権限の無い主体が DDL 済みの Tx に入れるのは所有者で通る種別（`ALTER SCHEMA so ...`）だけ。

use engine::core::EngineCore;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;

use crate::sql3744_owner_equivalent_extended_after_ddl::wire_ext;
use crate::sql3934_common::*;

const AFTER_SCHEMA_DDL: &str = "0A000: not supported inside an explicit transaction: this statement is not supported after SCHEMA DDL inside a transaction block yet";
const DENIED: &str = "42501: permission denied";
const NO_SCHEMA: &str = "3F000: schema does not exist: nos";

fn bound(id: u64, ddl: bool) -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant("alice"));
    s.bind_role_ids(id, id);
    if ddl {
        s.allow_ddl();
    }
    s
}

#[derive(Clone, Copy, Debug)]
enum Who {
    /// 未束縛ロール・運用者権限。
    Operator,
    /// 束縛ロール `ra`・運用者権限（所有者相当）。
    RoleDdl,
    /// 束縛ロール `rb`・付与あり・運用者権限なし。
    RoleNoDdl,
    /// `rb` から `SELECT` を REVOKE した後。
    RoleNoDdlRevoked,
    /// 初期ロールの全権限のみ（運用者権限なし）。
    BootstrapOnly,
    /// 何も持たない既定のセッション。
    Default,
}

fn session(who: Who) -> SessionState {
    match who {
        Who::Operator => {
            let mut s = SessionState::default();
            s.allow_ddl();
            assert!(s.bind_resolution_tenant("alice"));
            s
        }
        Who::RoleDdl => bound(1, true),
        Who::RoleNoDdl | Who::RoleNoDdlRevoked => bound(2, false),
        Who::BootstrapOnly => {
            let mut s = bound(2, false);
            s.grant_bootstrap_all_privileges();
            s
        }
        Who::Default => {
            let mut s = SessionState::default();
            assert!(s.bind_resolution_tenant("alice"));
            s
        }
    }
}

fn acl_world(label: &str) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = world(label, None);
    auto_ok(&core, "alice", "CREATE ROLE ra");
    auto_ok(&core, "alice", "CREATE ROLE rb");
    let mut ra = bound(1, true);
    for q in [
        "CREATE TABLE tc (n INTEGER)",
        "INSERT INTO tc (n) VALUES (1)",
        "GRANT SELECT, INSERT, UPDATE ON tc TO rb",
        "CREATE SCHEMA so",
        "ALTER SCHEMA so OWNER TO rb",
    ] {
        core.execute_sql_in_session(&ctx("alice"), &mut ra, q)
            .unwrap_or_else(|e| panic!("{q}: {e:?}"));
    }
    (core, g)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Stage {
    Before,
    /// `CREATE TABLE early` を積んだ後（運用者権限のある主体だけが積める）。
    AfterEarly,
    /// 所有者で通る `ALTER SCHEMA so RENAME TO so2` を積んだ後。
    AfterOwnedSchemaDdl,
}

/// Tx を開始し `stage` まで進めて、`CREATE TABLE <target> AS SELECT n FROM tc` を流した結果の表示。
fn run(core: &EngineCore, who: Who, stage: Stage, target: &str, ext: bool) -> String {
    let mut s = session(who);
    let mut t: SessionTransaction<'_> = core.new_session_transaction();
    let _ = tx(core, "alice", &mut s, &mut t, "BEGIN");
    let pre = match stage {
        Stage::Before => None,
        Stage::AfterEarly => Some("CREATE TABLE early (n INTEGER)"),
        Stage::AfterOwnedSchemaDdl => Some("ALTER SCHEMA so RENAME TO so2"),
    };
    if let Some(p) = pre {
        let r = tx(core, "alice", &mut s, &mut t, p);
        if r.is_err() {
            // DDL を積めない主体の後続は `25P02`（失敗した Tx）。
            let pre_shown = show(&r, &t);
            let after = tx(core, "alice", &mut s, &mut t, "SELECT n FROM tc");
            let out = show(&after, &t);
            let _ = tx(core, "alice", &mut s, &mut t, "ROLLBACK");
            return format!("pre-denied({pre_shown}) then {out}");
        }
    }
    let sql = format!("CREATE TABLE {target} AS SELECT n FROM tc");
    let r = if ext {
        wire_ext(core, "alice", &mut s, &mut t, &sql, 1)
    } else {
        tx(core, "alice", &mut s, &mut t, &sql)
    };
    let out = show(&r, &t);
    let _ = tx(core, "alice", &mut s, &mut t, "ROLLBACK");
    out
}

fn msg(shown: &str) -> &str {
    shown.rsplit_once(" [").map_or(shown, |(m, _)| m)
}

/// 所有者相当（運用者権限あり）の主体は、DDL を積む前と `CREATE TABLE` を積んだ後で受理し、結果は両入口で一致する。
#[test]
fn owner_equivalent_subjects_are_accepted_before_and_after_ddl() {
    for who in [Who::Operator, Who::RoleDdl] {
        for stage in [Stage::Before, Stage::AfterEarly] {
            for target in ["dst", "s.dst"] {
                let (core, _g) = acl_world("sql3934-acl-ok");
                let simple = run(&core, who, stage, target, false);
                let ext = run(&core, who, stage, target, true);
                assert_eq!(
                    simple, "ok CTAS Some(1) [InTransaction]",
                    "{who:?} {stage:?} {target}"
                );
                assert_eq!(ext, simple, "{who:?} {stage:?} {target}: ext vs simple");
            }
        }
    }
}

/// 運用者権限を持たない主体は、DDL を積む前は両入口で作成先を問わず `42501`（固定文言）。無い SCHEMA は同一テナント内の
/// 名前解決の結果として `3F000`。いずれも表名・SCHEMA の他テナントの有無を含まない。
#[test]
fn subjects_without_ddl_privilege_are_denied_before_any_ddl() {
    for who in [Who::RoleNoDdl, Who::BootstrapOnly, Who::Default] {
        let (core, _g) = acl_world("sql3934-acl-denied");
        for ext in [false, true] {
            for target in ["dst", "s.dst"] {
                let got = run(&core, who, Stage::Before, target, ext);
                assert_eq!(msg(&got), DENIED, "{who:?} {target} ext={ext}");
            }
            let got = run(&core, who, Stage::Before, "nos.dst", ext);
            assert_eq!(msg(&got), NO_SCHEMA, "{who:?} ext={ext}");
        }
        // 拒否の後に表も SCHEMA 配下の表も残らない。
        assert_eq!(count(&core, "alice", "dst"), Err(MISSING.to_string()));
        assert_eq!(count(&core, "alice", "s.dst"), Err(MISSING.to_string()));
    }
}

/// 簡易クエリの拒否は Tx を Failed にし、続く文は `25P02`。ROLLBACK の後に何も残らない。
#[test]
fn denied_ctas_fails_the_transaction_and_leaves_nothing() {
    let (core, _g) = acl_world("sql3934-acl-failed");
    let mut s = session(Who::RoleNoDdl);
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    let r = tx(
        &core,
        "alice",
        &mut s,
        &mut t,
        "CREATE TABLE dst AS SELECT n FROM tc USING OPERATION_ID 'acl-1'",
    );
    assert_eq!(show(&r, &t), format!("{DENIED} [Failed]"));
    let r = tx(&core, "alice", &mut s, &mut t, "SELECT n FROM tc");
    assert_eq!(
        show(&r, &t),
        "25P02: current transaction is aborted, commands ignored until end of transaction block [Failed]"
    );
    tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
    assert_eq!(count(&core, "alice", "dst"), Err(MISSING.to_string()));
    assert!(ledger_absent(
        &core,
        "alice",
        "CREATE TABLE dst AS SELECT n FROM tc USING OPERATION_ID 'acl-1'"
    ));
}

/// 運用者権限の無い主体は `CREATE TABLE early` を積めず（`42501`）、その後の文は `25P02`。
#[test]
fn subjects_without_ddl_privilege_cannot_stack_a_table_before_ctas() {
    for who in [Who::RoleNoDdl, Who::BootstrapOnly, Who::Default] {
        let (core, _g) = acl_world("sql3934-acl-early");
        for ext in [false, true] {
            let got = run(&core, who, Stage::AfterEarly, "dst", ext);
            assert!(
                got.starts_with(&format!("pre-denied({DENIED} [Failed]) then 25P02:")),
                "{who:?} ext={ext}: {got}"
            );
        }
    }
}

/// 所有者で通る DDL（`ALTER SCHEMA so RENAME`）を積んだ後は、判定順が主体で変わらない。
/// SCHEMA の DDL の後の CTAS は固定文言（意図でなく未対応）で閉じ、`rb` の簡易クエリの SCHEMA 配下だけは権限検査が先に走る。
// tracked: #4339
#[test]
fn after_owned_schema_ddl_the_closure_precedes_the_privilege_gate() {
    for who in [Who::Operator, Who::RoleDdl, Who::BootstrapOnly] {
        let (core, _g) = acl_world("sql3934-acl-owned");
        for ext in [false, true] {
            for target in ["dst", "s.dst"] {
                let got = run(&core, who, Stage::AfterOwnedSchemaDdl, target, ext);
                assert_eq!(
                    got,
                    format!("{AFTER_SCHEMA_DDL} [Failed]"),
                    "{who:?} {target} ext={ext}"
                );
            }
        }
    }
    let (core, _g) = acl_world("sql3934-acl-owned-rb");
    let who = Who::RoleNoDdl;
    let stage = Stage::AfterOwnedSchemaDdl;
    assert_eq!(
        run(&core, who, stage, "dst", false),
        format!("{AFTER_SCHEMA_DDL} [Failed]")
    );
    assert_eq!(msg(&run(&core, who, stage, "dst", true)), AFTER_SCHEMA_DDL);
    // SCHEMA 配下は簡易・拡張とも権限検査が先（`42501`。Issue #4343 で拡張クエリも ACL を共有 write txn で判定する）。
    // どちらも名前を含まない。
    assert_eq!(
        run(&core, who, stage, "s.dst", false),
        format!("{DENIED} [Failed]")
    );
    assert_eq!(msg(&run(&core, who, stage, "s.dst", true)), DENIED);
    for ext in [false, true] {
        assert_eq!(
            msg(&run(&core, who, stage, "nos.dst", ext)),
            NO_SCHEMA,
            "ext={ext}"
        );
    }
}

/// 拒否の応答は他テナントの表・SCHEMA・行の有無で変わらない（存在のオラクルにならない）。
#[test]
fn denial_does_not_depend_on_other_tenants() {
    let mut seen: Vec<Vec<String>> = Vec::new();
    for variant in 0..3 {
        let (core, _g) = acl_world(&format!("sql3934-acl-tenants-{variant}"));
        match variant {
            1 => {
                auto_ok(&core, "bob", "DROP TABLE s.src");
                auto_ok(&core, "bob", "DROP SCHEMA s");
            }
            2 => {
                auto_ok(&core, "bob", "CREATE SCHEMA nos");
                auto_ok(&core, "carol", "CREATE SCHEMA nos");
            }
            _ => {}
        }
        let mut row = Vec::new();
        for who in [Who::RoleNoDdl, Who::BootstrapOnly, Who::Default] {
            for ext in [false, true] {
                for target in ["dst", "s.dst", "nos.dst"] {
                    row.push(run(&core, who, Stage::Before, target, ext));
                }
            }
        }
        seen.push(row);
    }
    assert_eq!(seen[0], seen[1], "bob's SCHEMA must not matter");
    assert_eq!(seen[0], seen[2], "other tenants' SCHEMA must not matter");
    // carol は `s` を持たないので、alice が持つ `s` を作成先にしても同じ形の `3F000` になる。
    let (core, _g) = acl_world("sql3934-acl-carol");
    let mut s = SessionState::default();
    s.allow_ddl();
    assert!(s.bind_resolution_tenant("carol"));
    let mut t = core.new_session_transaction();
    tx_ok(&core, "carol", &mut s, &mut t, "BEGIN");
    let r = tx(
        &core,
        "carol",
        &mut s,
        &mut t,
        "CREATE TABLE s.dst AS SELECT id FROM src",
    );
    assert_eq!(show(&r, &t), "3F000: schema does not exist: s [Failed]");
}

/// `ra` は `rb` へ `SET ROLE` できず（`42501`）、`rb` として CTAS を流す経路は無い。REVOKE の後の `rb` も入口の運用者権限で閉じる。
#[test]
fn set_role_is_unreachable_and_revoked_subject_stays_denied() {
    let (core, _g) = acl_world("sql3934-acl-setrole");
    let mut s = session(Who::RoleDdl);
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    assert_eq!(
        code(tx(&core, "alice", &mut s, &mut t, "SET ROLE rb")),
        "42501"
    );
    tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
    let mut ra = bound(1, true);
    core.execute_sql_in_session(&ctx("alice"), &mut ra, "REVOKE SELECT ON tc FROM rb")
        .expect("revoke");
    for ext in [false, true] {
        let got = run(&core, Who::RoleNoDdlRevoked, Stage::Before, "dst", ext);
        assert_eq!(msg(&got), DENIED, "ext={ext}");
    }
}
