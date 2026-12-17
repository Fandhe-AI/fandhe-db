//! `Trigger` だけを積んだ Tx で残る拒否と、他の印との混在の拒否の結合テスト
//! （Issue #4153。SQL-80・TABLE-45 のポインタ。設計記録: `docs/design/explicit-transaction.md`「#4153 の実装記録」）。
//! 許可リストの外の形・混在は固定文言の `0A000` のまま。応答は名前を含まない。

use engine::core::EngineCore;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};

use crate::sql3746_common::ctx;
use crate::sql4150_policy_followers::alice;
use crate::sql4153_trigger_followers::world;

const FIXED: &str = "this statement is not supported after privilege, policy, role or trigger DDL inside a transaction block yet";
const TRG: &str = "CREATE TRIGGER lg_u AFTER UPDATE ON s.docs FOR EACH ROW EXECUTE FUNCTION logr()";

fn begin<'a>(core: &'a EngineCore, s: &mut SessionState, ddls: &[&str]) -> SessionTransaction<'a> {
    let mut txn = core.new_session_transaction();
    core.execute_sql_in_txn(&ctx("t1"), s, &mut txn, "BEGIN")
        .expect("begin");
    for d in ddls {
        core.execute_sql_in_txn(&ctx("t1"), s, &mut txn, d)
            .unwrap_or_else(|e| panic!("{d}: {e}"));
    }
    txn
}

fn assert_closed(e: &SqlSurfaceError, what: &str) {
    assert_eq!(e.wire_code(), "0A000", "{what}");
    let msg = e.to_string();
    assert!(msg.contains(FIXED), "{what}: {msg}");
    for banned in ["docs", "sink", "audit", "lg_u", "bob"] {
        assert!(!msg.contains(banned), "{what}: {msg}");
    }
}

/// 許可リストの外の形は固定文言の `0A000` で、Tx は `Failed`。
// tracked: #4346, #4347
#[test]
fn forms_outside_the_allowlist_stay_rejected() {
    let forms = [
        "CREATE TABLE ctas AS SELECT id FROM s.docs",
        "UPDATE s.docs d SET x = 1 FROM sink WHERE d.id = sink.id",
        "DELETE FROM s.docs d USING sink WHERE d.id = sink.id",
        "MERGE INTO s.docs d USING sink ON d.id = sink.id WHEN MATCHED THEN DELETE",
        "WITH d AS (DELETE FROM s.docs RETURNING id) SELECT id FROM d",
        "DECLARE c CURSOR FOR SELECT id FROM s.docs",
    ];
    let (core, _g) = world("sql4153_rej");
    for form in forms {
        let mut s = alice();
        let mut txn = begin(&core, &mut s, &[TRG]);
        let e = core
            .execute_sql_in_txn(&ctx("t1"), &mut s, &mut txn, form)
            .expect_err(form);
        assert_closed(&e, form);
        assert_eq!(txn.status(), TransactionStatus::Failed, "{form}");
        let _ = core.execute_sql_in_txn(&ctx("t1"), &mut s, &mut txn, "ROLLBACK");
    }
}

/// `Trigger` と他の結線済みの印（ロール・RLS・権限）が混ざった Tx は SELECT も COPY も受理し、関数の DROP との混在は固定文言の `0A000`。
// tracked: #4350
#[test]
fn mixture_with_another_kind_is_accepted_or_closed_for_functions() {
    let (core, _g) = world("sql4153_mix");
    for other in [
        "CREATE ROLE dave",
        "ALTER TABLE s.docs ENABLE ROW LEVEL SECURITY",
        "REVOKE SELECT ON s.docs FROM bob",
        "DROP FUNCTION logs",
    ] {
        for q in ["SELECT id FROM s.docs", "COPY s.docs TO STDOUT"] {
            let mut s = alice();
            let mut txn = begin(&core, &mut s, &[TRG, other]);
            let r = if q.starts_with("COPY") {
                core.begin_copy_in_txn(&ctx("t1"), &s, &mut txn, q)
                    .map(|_| ())
            } else {
                core.execute_sql_in_txn(&ctx("t1"), &mut s, &mut txn, q)
                    .map(|_| ())
            };
            let what = format!("{other} / {q}");
            if other.starts_with("DROP FUNCTION") {
                assert_closed(&r.expect_err(&what), &what);
            } else if let Err(e) = r {
                panic!("{what} must succeed: {} {e}", e.wire_code());
            }
        }
    }
}
