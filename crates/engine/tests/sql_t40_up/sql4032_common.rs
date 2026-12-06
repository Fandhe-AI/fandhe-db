//! `sql4032_*` 共通の世界の組み立て（Issue #4032。SQL-80・TABLE-27 のポインタ。親 #3700）。
//!
//! 「`CREATE SCHEMA s` と配下の作成を autocommit で先に確定させた世界の、DDL を積んでいない Tx」（オラクル）と、
//! 「同じ Tx で作った世界」を同じ文列で比べる。`sql3748_common` の補助を再利用する。

pub(crate) use crate::sql3748_common::{
    auto, base_world, ctx, read, session_for, tx_as, tx_ok, verdict, wire_ext, Entry, World,
};

pub(crate) const T_DEF: &str = "(id BIGINT PRIMARY KEY, body TEXT)";
pub(crate) const PATH_FIRST: &str = "SET search_path = s, public";
pub(crate) const PATH_LAST: &str = "SET search_path = public, s";
pub(crate) const FIXED: &str = "0A000|not supported inside an explicit transaction: this statement is not supported after SCHEMA DDL inside a transaction block yet";

/// 作成の形。`s.t` を作る表の作成と、型だけの作成。
pub(crate) const DDL_TABLE: &[&str] = &["CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)"];
pub(crate) const DDL_TYPE_ONLY: &[&str] = &["CREATE TYPE s.e AS ENUM ('a', 'b')"];
pub(crate) const DDL_ENUM_TABLE: &[&str] = &[
    "CREATE TYPE s.e AS ENUM ('a', 'b')",
    "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT, k s.e)",
];
pub(crate) const DDL_FK: &[&str] = &[
    "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
    "CREATE TABLE s.c (id BIGINT PRIMARY KEY, p BIGINT REFERENCES s.t (id))",
];
pub(crate) const DDL_SERIAL: &[&str] = &["CREATE TABLE s.t (id SERIAL PRIMARY KEY, body TEXT)"];

/// 1 つの世界で `ddls` を作った後、`stmts` を 1 つの Tx で順に流す。各文の表示（Tx の状態つき）・`COMMIT`・
/// 確定後の観測 `after` を返す。
pub(crate) fn run_pop(
    label: &str,
    world: World,
    entry: Entry,
    ddls: &[&str],
    stmts: &[&str],
    after: &[&str],
) -> Vec<String> {
    let (core, _g) = base_world(&format!("{label}-{world:?}-{entry:?}"), true);
    if world == World::Oracle {
        auto(&core, "alice", "CREATE SCHEMA s");
        for d in ddls {
            auto(&core, "alice", d);
        }
    }
    let mut session = session_for("alice");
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

/// エラーは SQLSTATE と Tx の状態だけ、成功は表示そのままにそろえる（新 SCHEMA 配下の名前の表示は #4037 の既知の差）。
pub(crate) fn normalize(v: &str) -> String {
    let code = v.split_once('|').map(|(c, _)| c).unwrap_or("");
    if code.len() == 5
        && code
            .chars()
            .all(|c| c.is_ascii_digit() || c.is_ascii_uppercase())
    {
        let tail = v.rsplit_once(" [").map(|(_, t)| t).unwrap_or("");
        format!("{code} [{tail}")
    } else {
        v.to_string()
    }
}
