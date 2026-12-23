//! `removed` の残形（SCHEMA 配下を除く）の後の参照の検証で共有する部品（SQL-80 のポインタ、Issue #4335）。
//!
//! 比較対象（オラクル）は、同じ DDL を autocommit で先に確定させ、DDL を積まない Tx で同じ文を流す世界。

use engine::sql::transaction::TransactionStatus;

use crate::sql3737_common::{brief, probe_auto};
use crate::sql3737_txn_update_delete_triggers::{auto, ddl_session, new_core, tx};

/// 作り直し・置換の 1 形。`probes` は確定後の状態を読む文。
pub(crate) struct Form {
    pub(crate) name: &'static str,
    pub(crate) setup: &'static [&'static str],
    pub(crate) ddl: &'static [&'static str],
    pub(crate) stmts: &'static [&'static str],
    pub(crate) probes: &'static [&'static str],
}

/// 1 文の観測と、その Tx を終えた後の確定済みの状態。
#[derive(Debug, PartialEq)]
pub(crate) struct Seen {
    pub(crate) stmt: String,
    pub(crate) after: Vec<String>,
}

/// `form` の世界で `stmt`（改行区切りなら順に）を流して `COMMIT`（失敗した文は `ROLLBACK`）する。`stacked` なら DDL を同じ Tx に
/// 積み、偽なら先に autocommit で確定させる。失敗した文の世界は DDL の確定有無が違うため状態を読まない。
pub(crate) fn observe(form: &Form, stmt: &str, stacked: bool) -> Seen {
    let (core, _g) = new_core(&format!("sql4335-{}-{stacked}", form.name));
    let mut s = ddl_session();
    for q in form.setup {
        auto(&core, "alice", &mut s, q);
    }
    if !stacked {
        for q in form.ddl {
            auto(&core, "alice", &mut s, q);
        }
    }
    let mut t = core.new_session_transaction();
    tx(&core, "alice", &mut s, &mut t, "BEGIN").expect("begin");
    if stacked {
        for q in form.ddl {
            if let Err(e) = tx(&core, "alice", &mut s, &mut t, q) {
                panic!("{}: DDL {q}: {e:?}", form.name);
            }
        }
    }
    // 改行区切りの文は同じ Tx で順に流し（`DECLARE` と `FETCH`）、最初の失敗で止める。
    let mut shown = Vec::new();
    for q in stmt.lines() {
        let r = tx(&core, "alice", &mut s, &mut t, q);
        shown.push(mask_timing(brief(&r)));
        if r.is_err() {
            break;
        }
    }
    let shown = shown.join(" | ");
    let after = if t.status() == TransactionStatus::InTransaction {
        tx(&core, "alice", &mut s, &mut t, "COMMIT").expect("commit");
        form.probes
            .iter()
            .map(|q| probe_auto(&core, "alice", q))
            .collect()
    } else {
        let _ = tx(&core, "alice", &mut s, &mut t, "ROLLBACK");
        Vec::new()
    };
    Seen { stmt: shown, after }
}

/// `EXPLAIN ANALYZE` の経過時間は実行ごとに変わるので数値を伏せる。
pub(crate) fn mask_timing(s: String) -> String {
    let mut out = String::new();
    let mut rest = s.as_str();
    while let Some(i) = rest.find("_time_ms: ") {
        let end = i + "_time_ms: ".len();
        out.push_str(&rest[..end]);
        out.push('#');
        rest = rest[end..].trim_start_matches(|c: char| c.is_ascii_digit() || c == '.');
    }
    out.push_str(rest);
    out
}

/// `form` の全部の文をオラクルと比べ、食い違った文を集めて落とす。
pub(crate) fn assert_matches_oracle(form: &Form) {
    let mut diverged = Vec::new();
    for stmt in form.stmts {
        let want = observe(form, stmt, false);
        let got = observe(form, stmt, true);
        if got != want {
            diverged.push(format!("{stmt}\n   want {want:?}\n   got  {got:?}"));
        }
    }
    assert!(
        diverged.is_empty(),
        "{}:\n{}",
        form.name,
        diverged.join("\n")
    );
}
