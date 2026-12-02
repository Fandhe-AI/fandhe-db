//! `sql3772_*` のテスト（Issue #3772。SQL-80・TABLE-45 のポインタ）が共有する部品。
//! 世界の組み立ては `sql3737_common`（DDL を Tx に積む世界と、同じ DDL を autocommit で先に確定させた世界）を再利用し、
//! ここでは「トリガ本体を差し替えた関数・トリガ」と「DDL 列を指定できる世界」だけを足す。

use engine::core::EngineCore;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;

use crate::sql3737_common::Ddl;
use crate::sql3737_txn_update_delete_triggers::{auto, ddl_session, new_core, tx_ok, SETUP};
use crate::temp_db::CleanupGuard;

/// トリガ関数 `f()` の定義（本体は呼び出し側が書く。`AFTER` トリガ用に `RETURN NULL` で終える）。
pub(crate) fn body_fn(body: &str) -> String {
    body_fn_returning(body, "NULL")
}

/// [`body_fn`] の戻り値を指定できる版（`BEFORE ROW` トリガで行を通すときは `NEW`）。
pub(crate) fn body_fn_returning(body: &str, ret: &str) -> String {
    format!(
        "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ DECLARE x INTEGER; BEGIN {body} RETURN {ret}; END $$"
    )
}

/// `s.t` の AFTER ROW トリガ `g`（イベントは `UPDATE`・`DELETE`・`INSERT`）。
pub(crate) fn after_row_trigger(event: &str) -> String {
    format!("CREATE TRIGGER g AFTER {event} ON s.t FOR EACH ROW EXECUTE FUNCTION f()")
}

/// `with_world` の DDL 列を指定できる版。`SETUP` と `extra` を autocommit で流し、`Ddl::Committed` なら `ddls` を先に確定させ、
/// `Ddl::InTx` なら `BEGIN` の後に積む。`BEGIN` まで済ませた Tx を `f` へ渡す。
pub(crate) fn with_world_ddls<R>(
    label: &str,
    ddls: &[&str],
    ddl: Ddl,
    extra: &[&str],
    f: impl for<'a> FnOnce(&'a EngineCore, &mut SessionState, &mut SessionTransaction<'a>) -> R,
) -> R {
    let (core, _g): (EngineCore, CleanupGuard) = new_core(&format!("sql3772w-{label}-{ddl:?}"));
    let mut session = ddl_session();
    for q in SETUP.iter().chain(extra.iter()) {
        auto(&core, "alice", &mut session, q);
    }
    if ddl == Ddl::Committed {
        for q in ddls {
            auto(&core, "alice", &mut session, q);
        }
    }
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    if ddl == Ddl::InTx {
        for q in ddls {
            tx_ok(&core, "alice", &mut session, &mut txn, q);
        }
    }
    f(&core, &mut session, &mut txn)
}
