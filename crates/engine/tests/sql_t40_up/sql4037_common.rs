//! `sql4037_*` 共通の世界の組み立て（Issue #4037。SQL-80・TABLE-27 のポインタ。親 #3700）。
//!
//! 「確定済みの前提（`setup`）の上で `CREATE SCHEMA s` と配下の作成を autocommit で先に確定させた世界の、DDL を
//! 積んでいない Tx」（オラクル）と、「同じ Tx で作った世界」を同じ文列で比べる。

pub(crate) use crate::sql3748_common::{
    auto, base_world, ctx, read, session_for, tx_as, tx_ok, verdict, wire_ext, Entry, World,
};

pub(crate) const PATH_FIRST: &str = "SET search_path = s, public";
pub(crate) const DDL_TABLE: &[&str] = &["CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)"];
pub(crate) const DDL_TYPE: &[&str] = &["CREATE TYPE s.e AS ENUM ('a', 'b')"];

/// `setup` を autocommit で確定させた世界で、`ddls` を積んだ後に `stmts` を 1 つの Tx で流す。各文の表示（Tx の状態つき）・
/// `COMMIT`・確定後の観測 `after` を返す。`with_others` は bob・carol の世界を含めるか。
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_with(
    label: &str,
    with_others: bool,
    world: World,
    entry: Entry,
    setup: &[&str],
    ddls: &[&str],
    stmts: &[&str],
    after: &[&str],
) -> Vec<String> {
    let (core, _g) = base_world(&format!("{label}-{world:?}-{entry:?}"), with_others);
    for q in setup {
        auto(&core, "alice", q);
    }
    if world == World::Oracle {
        auto(&core, "alice", "CREATE SCHEMA s");
        for d in ddls {
            auto(&core, "alice", d);
        }
    }
    let mut session = session_for("alice");
    core.refresh_session_udfs(&ctx("alice"), &mut session);
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    if world == World::Target {
        tx_ok(&core, &mut session, &mut txn, "CREATE SCHEMA s");
        for d in ddls {
            tx_ok(&core, &mut session, &mut txn, d);
        }
    }
    let mut out = Vec::new();
    for sql in stmts {
        let r = match entry {
            Entry::Simple => tx_as(&core, "alice", &mut session, &mut txn, sql),
            Entry::Extended => wire_ext(&core, "alice", &mut session, &mut txn, sql),
        };
        out.push(format!("{} [{:?}]", verdict(&r), txn.status()));
    }
    let c = tx_as(&core, "alice", &mut session, &mut txn, "COMMIT");
    out.push(format!("COMMIT {}", verdict(&c)));
    for q in after {
        out.push(read(&core, "alice", q));
    }
    out
}
