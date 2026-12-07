//! `sql4036_*` 共通の世界の組み立て（Issue #4036。SQL-80・SQL-63・SQL-52・TABLE-27 のポインタ。親 #3700）。
//!
//! 「`CREATE SCHEMA s` と配下の作成を autocommit で先に確定させた世界の、DDL を積んでいない Tx」（オラクル）と、
//! 「同じ Tx で作った世界」を同じ文列で比べる。`sql3748_common`・`sql4032_common` の補助を再利用する。

pub(crate) use crate::sql3748_common::{
    auto, base_world, read, session_for, tx_as, tx_ok, verdict, wire_ext, Entry, World,
};
pub(crate) use crate::sql4032_common::{normalize, DDL_TABLE, PATH_FIRST, PATH_LAST};

/// 両世界に先に確定させる公開側の表・SEQUENCE。`p` は SERIAL 表（暗黙 SEQUENCE `p_id_seq`）で、`s.p` と同名になる。
pub(crate) const PUBLIC_PRE: &[&str] = &[
    "CREATE TABLE p (id SERIAL PRIMARY KEY, body TEXT)",
    "INSERT INTO p (body) VALUES ('p1'), ('p2')",
    "CREATE SEQUENCE q",
    "CREATE TABLE obs (id BIGINT PRIMARY KEY, n BIGINT)",
];

/// `nextval` の観測文（`id` ごとに一意の OPERATION_ID を付ける）。
pub(crate) fn obs(id: u32, seq: &str) -> String {
    format!("INSERT INTO obs (id, n) VALUES ({id}, nextval('{seq}')) RETURNING n USING OPERATION_ID 'op-{id}'")
}

/// 同名の表・暗黙 SEQUENCE を SCHEMA `s` の配下に作る形。
pub(crate) const DDL_SERIAL_P: &[&str] = &[
    "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
    "CREATE TABLE s.p (id SERIAL PRIMARY KEY, body TEXT)",
];

/// 1 つの世界で `PUBLIC_PRE` と `ddls` を作った後、`stmts` を 1 つの Tx で順に流す。各文の表示（Tx の状態つき）・
/// `COMMIT`・確定後の観測 `after` を返す。
pub(crate) fn run(
    label: &str,
    world: World,
    entry: Entry,
    ddls: &[&str],
    stmts: &[&str],
    after: &[&str],
) -> Vec<String> {
    let (core, _g) = base_world(&format!("{label}-{world:?}-{entry:?}"), true);
    for p in PUBLIC_PRE {
        auto(&core, "alice", p);
    }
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

/// 両世界で `stmts` を流して結果が一致することを確かめ、対象の世界の結果を返す。
pub(crate) fn same_as_oracle(
    label: &str,
    entry: Entry,
    ddls: &[&str],
    stmts: &[&str],
    after: &[&str],
) -> Vec<String> {
    let oracle = run(label, World::Oracle, entry, ddls, stmts, after);
    let target = run(label, World::Target, entry, ddls, stmts, after);
    // Tx が失敗した場合、対象の世界は SCHEMA ごと巻き戻る（オラクルは確定済み）ため、COMMIT 以降は比べない。
    let end = oracle
        .iter()
        .position(|v| v.starts_with("COMMIT 25P02"))
        .map_or(oracle.len(), |i| i + 1);
    assert_eq!(
        target[..end]
            .iter()
            .map(|v| normalize(v))
            .collect::<Vec<_>>(),
        oracle[..end]
            .iter()
            .map(|v| normalize(v))
            .collect::<Vec<_>>(),
        "{stmts:?}"
    );
    target
}
