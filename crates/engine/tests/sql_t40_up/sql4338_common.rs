//! `sql4338_*` の共有部品（Issue #4338。SQL-80・TABLE-27 のポインタ。設計記録: `docs/design/explicit-transaction.md`
//! 「#4338 の実装記録」）。
//!
//! 基準は「同じ DDL を autocommit で先に確定させた世界」。文ごとに 2 つの世界を作り直し（採番は巻き戻らないため）、
//! 文の結果と `COMMIT` 後の状態を突き合わせる。

use engine::core::EngineCore;

use crate::sql3737_txn_update_delete_triggers::{auto, ctx, ddl_session, new_core, tx};
use crate::sql3746_common::ext;
use crate::sql3782_common::{step_ok, tag};

/// `public` と SCHEMA `s`・`s2` に同名の関係を持つ既定の構成。
pub(crate) const SETUP: &[&str] = &[
    "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT)",
    "INSERT INTO t (id, body) VALUES (1, 'pub')",
    "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
    "INSERT INTO u (id, body) VALUES (5, 'pubu')",
    "CREATE SEQUENCE q START 10",
    "CREATE SEQUENCE q2 START 20",
    "CREATE SCHEMA s",
    "CREATE SCHEMA s2",
    "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
    "CREATE INDEX i ON s.t (body)",
    "INSERT INTO s.t (id, body) VALUES (2, 'sch')",
    "CREATE TABLE s.w (id BIGINT PRIMARY KEY, body TEXT)",
    "CREATE VIEW s.v AS SELECT id FROM s.w",
    "CREATE VIEW v AS SELECT id FROM u",
    "CREATE SEQUENCE s.q START 100",
];

/// `COMMIT` の後に比べる状態（不在の失敗も SQLSTATE として比べる）。
const STATE: &[&str] = &[
    "SELECT id, body FROM public.t LIMIT 100",
    "SELECT id, body FROM public.u LIMIT 100",
    "SELECT id, body FROM s.t LIMIT 100",
    "SELECT id, body FROM s.u LIMIT 100",
    "SELECT id, body FROM s2.t LIMIT 100",
    "SELECT nextval('public.q')",
    "SELECT nextval('public.q2')",
    "SELECT nextval('s.q')",
    "SELECT nextval('s.q2')",
    // 後続の DDL がどの表を変えたかを見る（列の追加と索引の作成先。索引の `DROP` は状態を変えるため末尾に置く）。
    "SELECT c FROM public.t LIMIT 1",
    "SELECT c FROM public.u LIMIT 1",
    "SELECT c FROM s.t LIMIT 1",
    "SELECT c FROM s.u LIMIT 1",
    "SELECT c FROM s2.t LIMIT 1",
    "SELECT id FROM public.v LIMIT 10",
    "SELECT id FROM s.v LIMIT 10",
    "DROP INDEX public.z",
    "DROP INDEX s.z",
    "DROP INDEX s2.z",
];

/// 後続文の入口。`Ext` は Parse・Bind・Describe・Execute、`Implicit` は複数文メッセージの暗黙 Tx。
#[derive(Clone, Copy, Debug)]
pub(crate) enum Entry {
    Simple,
    Ext,
    Implicit,
}

pub(crate) const ENTRIES: [Entry; 3] = [Entry::Simple, Entry::Ext, Entry::Implicit];

/// 1 つの世界で `ddl`・`probe` を流し、`probe` の結果と `COMMIT` 後の状態を返す。`in_txn` が偽なら `ddl` を
/// 先に autocommit で確定させる（基準）。
fn world(
    setup: &[&str],
    path: &str,
    ddl: &[&str],
    probe: &str,
    in_txn: bool,
    entry: Entry,
) -> Vec<String> {
    let (core, _guard) = new_core("sql4338");
    let mut s = ddl_session();
    for q in setup {
        auto(&core, "alice", &mut s, q);
    }
    let mut who = ddl_session();
    auto(
        &core,
        "alice",
        &mut who,
        &format!("SET search_path TO {path}"),
    );
    if !in_txn {
        for q in ddl {
            auto(&core, "alice", &mut who, q);
        }
    }
    let mut out = Vec::new();
    {
        let stacked: &[&str] = if in_txn { ddl } else { &[] };
        let mut t = core.new_session_transaction();
        if matches!(entry, Entry::Implicit) {
            let mut all = stacked.to_vec();
            all.push(probe);
            core.begin_implicit_transaction_for(&mut t, &who, &all)
                .expect("begin implicit");
        } else {
            step_ok(&core, &mut who, &mut t, "BEGIN");
        }
        for q in stacked {
            step_ok(&core, &mut who, &mut t, q);
        }
        let r = match entry {
            Entry::Ext => tag(&ext(&core, "alice", &mut who, &mut t, probe)),
            Entry::Simple | Entry::Implicit => tag(&tx(&core, "alice", &mut who, &mut t, probe)),
        };
        if matches!(entry, Entry::Implicit) {
            if r.starts_with("ok") {
                t.commit_implicit(&mut who).expect("commit implicit");
            } else {
                t.abort_implicit();
            }
        } else {
            let _ = tx(&core, "alice", &mut who, &mut t, "COMMIT");
        }
        out.push(r);
    }
    out.extend(state(&core));
    out
}

fn state(core: &EngineCore) -> Vec<String> {
    let mut s = ddl_session();
    STATE
        .iter()
        .map(|q| tag(&core.execute_sql_in_session(&ctx("alice"), &mut s, q)))
        .collect()
}

/// `ddl` を Tx に積んだ後の `probe` の簡約表示。
pub(crate) fn run_in_txn(setup: &[&str], path: &str, ddl: &[&str], probe: &str) -> String {
    world(setup, path, ddl, probe, true, Entry::Simple).swap_remove(0)
}

/// `ddl` の後の `probe` が基準と一致し、`0A000` で閉じていないことを確かめる。違いは `label` つきで返す。
pub(crate) fn diff(
    setup: &[&str],
    path: &str,
    ddl: &[&str],
    probe: &str,
    entry: Entry,
) -> Option<String> {
    let base = world(setup, path, ddl, probe, false, entry);
    let got = world(setup, path, ddl, probe, true, entry);
    // 文が失敗した Tx は `COMMIT` が巻き戻し（積んだ DDL も消える）になるため、状態は成功した組だけ比べる。
    let same = base[0] == got[0] && (!got[0].starts_with("ok") || base == got);
    if same && !got[0].starts_with("0A000") {
        return None;
    }
    Some(format!(
        "[{path}] {entry:?} {ddl:?} -> {probe}\n  base {base:?}\n  got  {got:?}"
    ))
}

/// 行列の全組を流し、基準と違う組をまとめて失敗にする。
pub(crate) fn assert_matrix(setup: &[&str], cases: &[(&[&str], &[&str])]) {
    let mut failures = Vec::new();
    for path in ["s, public", "public, s"] {
        for (ddl, probes) in cases {
            for probe in *probes {
                for entry in ENTRIES {
                    failures.extend(diff(setup, path, ddl, probe, entry));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
