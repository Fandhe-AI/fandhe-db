//! `sql4339_*` 共通の 2 つの世界の比較（Issue #4339。SQL-80・TABLE-27・TABLE-41 のポインタ）。
//!
//! 「DDL を autocommit で先に確定させた世界の、DDL を積んでいない Tx」（オラクル）と、「同じ DDL を Tx に積んだ世界」で
//! 同じ文列を流し、応答・Tx の状態・COMMIT 後の観測を比べる。

pub(crate) use crate::sql3748_common::{
    auto, new_core, read, session_for, tx_as, tx_ok, verdict, wire_ext, Entry, World,
};

/// 全世界に先に確定させる表・ビュー。`public` と SCHEMA `s` に同名の表を置き、取り違えを観測できるようにする。
pub(crate) const BASE: &[&str] = &[
    "CREATE SCHEMA s",
    "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
    "INSERT INTO s.t (id, body) VALUES (1, 'x'), (2, 'y')",
    "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT)",
    "INSERT INTO t (id, body) VALUES (9, 'public')",
    "CREATE TABLE p (id BIGINT PRIMARY KEY, body TEXT)",
    "INSERT INTO p (id, body) VALUES (3, 'p3')",
];

/// 比較 1 件分の入力。`path` は Tx と autocommit の DDL の `search_path`。
#[derive(Clone, Copy, Default)]
pub(crate) struct Case<'a> {
    pub(crate) setup: &'a [&'a str],
    pub(crate) path: Option<&'a str>,
    pub(crate) ddls: &'a [&'a str],
    pub(crate) stmts: &'a [&'a str],
    pub(crate) after: &'a [&'a str],
}

pub(crate) fn run(label: &str, world: World, entry: Entry, case: &Case<'_>) -> Vec<String> {
    let (core, _g) = new_core(&format!("{label}-{world:?}-{entry:?}"));
    for q in BASE.iter().chain(case.setup) {
        auto(&core, "alice", q);
    }
    let mut session = session_for("alice");
    if let Some(p) = case.path {
        let mut t = core.new_session_transaction();
        tx_ok(
            &core,
            &mut session,
            &mut t,
            &format!("SET search_path TO {p}"),
        );
    }
    let mut txn = core.new_session_transaction();
    if world == World::Oracle {
        for d in case.ddls {
            tx_ok(&core, &mut session, &mut txn, d);
        }
    }
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    if world == World::Target {
        for d in case.ddls {
            tx_ok(&core, &mut session, &mut txn, d);
        }
    }
    let mut out = Vec::new();
    for sql in case.stmts {
        let r = match entry {
            Entry::Simple => tx_as(&core, "alice", &mut session, &mut txn, sql),
            Entry::Extended => wire_ext(&core, "alice", &mut session, &mut txn, sql),
        };
        out.push(format!("{} [{:?}]", verdict(&r), txn.status()));
    }
    let c = tx_as(&core, "alice", &mut session, &mut txn, "COMMIT");
    out.push(format!("COMMIT {}", verdict(&c)));
    for q in case.after {
        out.push(read(&core, "alice", q));
    }
    out
}

/// 両世界の結果が一致することを確かめ、対象の世界の結果を返す。失敗した Tx は対象側だけ DDL ごと巻き戻るため、
/// `COMMIT` より後の観測は比べない。
pub(crate) fn same_as_oracle(label: &str, entry: Entry, case: &Case<'_>) -> Vec<String> {
    let oracle = run(label, World::Oracle, entry, case);
    let target = run(label, World::Target, entry, case);
    let end = oracle
        .iter()
        .position(|v| v.starts_with("COMMIT 25P02"))
        .map_or(oracle.len(), |i| i + 1);
    assert_eq!(
        target[..end],
        oracle[..end],
        "{entry:?}: {:?} / {:?}",
        case.ddls,
        case.stmts
    );
    target
}

/// 本件で残る拒否の固定文言（対象の名前・テナント・件数を含まない）。
const FIXED_TEXTS: &[&str] = &[
    "this statement is not supported after SCHEMA DDL inside a transaction block yet",
    "this statement is not supported after DDL inside a transaction block yet",
    "CREATE OR REPLACE VIEW is not supported after DDL inside a transaction block yet",
    "this statement is not supported after changing relation names inside a schema in a transaction block yet",
    "this statement is not supported after creating a relation inside a schema in a transaction block yet",
    "this statement is not supported after security DDL inside a transaction block yet",
    "the portal was bound before DDL in this transaction; bind it again",
    "this ALTER TABLE action is not supported inside a transaction block yet",
    "DDL on relations inside a schema is not supported inside a transaction block yet",
];

/// 表示が `0A000` で、文言が [`FIXED_TEXTS`] のいずれかであることを確かめる。
pub(crate) fn assert_fixed_text(shown: &str) {
    assert!(shown.starts_with("0A000|"), "{shown}");
    assert!(
        FIXED_TEXTS.iter().any(|t| shown.contains(t)) && !shown.contains('#'),
        "{shown}"
    );
}

/// 対象の世界だけを流し、先頭の文が固定文言の `0A000` で Tx を失敗させることを確かめる。
pub(crate) fn assert_closed(label: &str, entry: Entry, case: &Case<'_>) {
    let target = run(label, World::Target, entry, case);
    assert_fixed_text(&target[0]);
    assert!(target[0].ends_with("[Failed]"), "{target:?}");
}

/// 先頭の文が受理されている（固定文言の拒否でない）ことを確かめる。
pub(crate) fn assert_accepted(case: &Case<'_>, out: &[String]) {
    assert!(!out[0].starts_with("0A000"), "{:?}: {out:?}", case.stmts);
}
