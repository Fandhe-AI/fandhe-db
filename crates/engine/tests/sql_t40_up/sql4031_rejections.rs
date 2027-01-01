//! Tx 内の SCHEMA 配下の DDL のうち、意図的に結線しない形の拒否固定（Issue #4031。SQL-80・TABLE-27 のポインタ。
//! 設計記録: `docs/design/explicit-transaction.md` の「#4031 の整理記録」）。
//!
//! 対象は、表・関数の DDL を積んだ Tx での、SCHEMA 配下の関数・`OWNER TO` の対象。比較対象（autocommit・DDL を積まない
//! Tx）では受理される。

use engine::sql::mode::SessionState;
use engine::sql::transaction::TransactionStatus;

use crate::sql3746_common::{ctx, ext, new_core, shown, tx_as, tx_ok, CREATE_ST};

const FIXED: &str = "not supported inside an explicit transaction: DDL on relations inside a schema is not supported after table or function DDL inside a transaction block yet";

const FN_BODY: &str = "RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$";

fn owner() -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant("alice"));
    s.bind_role_ids(1, 1);
    s.allow_ddl();
    s
}

fn world(label: &str) -> (engine::core::EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = new_core(label);
    let mut o = owner();
    for q in [
        "CREATE ROLE rb".to_string(),
        "CREATE SCHEMA s".to_string(),
        CREATE_ST.to_string(),
        format!("CREATE FUNCTION s.f() {FN_BODY}"),
    ] {
        // `o` が束縛するロール（ID 1）はここで作るので、`CREATE ROLE` は束縛しないセッションで流す。
        let mut unbound = SessionState::default();
        unbound.allow_ddl();
        let who = if q.starts_with("CREATE ROLE") {
            &mut unbound
        } else {
            &mut o
        };
        let r = core.execute_sql_in_session(&ctx("alice"), who, &q);
        assert_eq!(shown(&r), "ok", "{q}");
    }
    (core, g)
}

/// （先に積む DDL, 拒否される文）。
fn cases() -> Vec<(String, &'static str)> {
    let table = "CREATE TABLE s.t2 (id BIGINT PRIMARY KEY)".to_string();
    let func = format!("CREATE FUNCTION g() {FN_BODY}");
    vec![
        (table, "ALTER TABLE s.t OWNER TO rb"),
        (func.clone(), "DROP FUNCTION s.f()"),
        (func.clone(), "GRANT EXECUTE ON FUNCTION s.f() TO rb"),
        (
            func,
            "CREATE TRIGGER tg AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION s.f()",
        ),
    ]
}

/// 積んだ DDL の後は、SCHEMA 配下の関数・`OWNER TO` の対象が固定文言で閉じ、Tx は `Failed` になる。
/// 簡易・拡張の両入口で同じ。
// intentional: docs/design/explicit-transaction.md
// 根拠は同書の「#4031 の整理記録」の結線しない形。
#[test]
fn function_and_owner_targets_in_a_schema_stay_closed_after_ddl() {
    for (prior, stmt) in cases() {
        for extended in [false, true] {
            let (core, _g) = world("sql4031-closed");
            let mut o = owner();
            let mut t = core.new_session_transaction();
            tx_ok(&core, &mut o, &mut t, "BEGIN");
            tx_ok(&core, &mut o, &mut t, &prior);
            let r = if extended {
                ext(&core, "alice", &mut o, &mut t, stmt)
            } else {
                tx_as(&core, "alice", &mut o, &mut t, stmt)
            };
            let got = shown(&r);
            if extended {
                // 拡張入口は Parse 側の許可ゲートが先に同じ SQLSTATE で閉じる（文言は別）。
                assert!(got.starts_with("0A000: "), "{stmt}: {got}");
            } else {
                assert_eq!(got, format!("0A000: {FIXED}"), "{stmt}");
            }
            assert_eq!(t.status(), TransactionStatus::Failed, "{stmt}");
        }
    }
}

/// 比較対象: autocommit と、DDL を積まない Tx は受理する。
#[test]
fn function_and_owner_targets_in_a_schema_are_accepted_without_prior_ddl() {
    for (_, stmt) in cases() {
        let (core, _g) = world("sql4031-open");
        let mut o = owner();
        let auto = shown(&core.execute_sql_in_session(&ctx("alice"), &mut o, stmt));
        assert_eq!(auto, "ok", "autocommit {stmt}");
        let (core, _g) = world("sql4031-open-tx");
        let mut o = owner();
        let mut t = core.new_session_transaction();
        tx_ok(&core, &mut o, &mut t, "BEGIN");
        let r = shown(&tx_as(&core, "alice", &mut o, &mut t, stmt));
        assert_eq!(r, "ok", "tx {stmt}");
    }
}
