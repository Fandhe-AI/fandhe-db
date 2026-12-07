//! Tx 内の SCHEMA 配下の表の `RENAME TO`・`DROP CONSTRAINT`（SQL-80・TABLE-27 のポインタ、Issue #4119）の中断の固定。
//! 設計記録: `docs/design/explicit-transaction.md`「#4119 の実装記録」。手本は `sql4047_cancel.rs`。
//!
//! 確認点の N 回目（期限切れ相当）・`InterruptScope` の N 回目の poll（キャンセル）・既に過ぎた期限のそれぞれで文を中断し、
//! `57014`・Tx が `Failed`・`ROLLBACK TO` で復帰・部分適用なし・同じ Tx での再送が通常どおり適用されることを固定する。
//! 確定後の状態は、同じ文を autocommit で流した基準の世界と一致させる。
//! 位置は回数で決めるため時間・sleep に依存せず、束ねてよい。

use std::cell::Cell as StdCell;
use std::collections::BTreeSet;
use std::rc::Rc;
use std::time::Instant;

use engine::core::EngineCore;
use engine::interrupt::{
    install_fire_after_checks_counting_immediate, probe_fired_site, DeadlineScope, InterruptReason,
    InterruptScope, StatementDeadline,
};
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::Cell;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};
use engine::sql::SqlOutcome;

use crate::sql3746_common::*;
use crate::sql4030_common::change_log_forced;

/// `probes_auto` が 1 テナントあたり返す観測の数（5 つの表の観測と `s.c` への FK 制約確認 `INSERT` の結果）。
const PROBES_PER_TENANT: usize = 6;

const TENANTS: [&str; 3] = ["alice", "bob", "carol"];

fn world(core: &EngineCore, tenant: &str) {
    auto_ok_as(core, tenant, "CREATE SCHEMA s");
    auto_ok_as(
        core,
        tenant,
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT, n INTEGER, \
         CONSTRAINT t_body UNIQUE (body), CONSTRAINT t_n CHECK (n < 100))",
    );
    auto_ok_as(
        core,
        tenant,
        "CREATE TABLE s.c (id BIGINT PRIMARY KEY, p BIGINT, \
         CONSTRAINT c_fk FOREIGN KEY (p) REFERENCES s.t (id))",
    );
    auto_ok_as(core, tenant, "CREATE INDEX t_n_idx ON s.t (n)");
    auto_ok_as(
        core,
        tenant,
        "CREATE FUNCTION s.f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$",
    );
    auto_ok_as(
        core,
        tenant,
        "CREATE TRIGGER g AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION s.f()",
    );
    if tenant == "alice" {
        // public の同名表は表名がテナント間で共有されるため alice だけに置く（取り違えの対照）。
        auto_ok_as(core, tenant, "CREATE TABLE t (id BIGINT PRIMARY KEY)");
        auto_ok_as(core, tenant, "CREATE TABLE u (id BIGINT PRIMARY KEY)");
    }
    for i in 1..=3 {
        auto_ok_as(
            core,
            tenant,
            &format!(
                "INSERT INTO s.t (id, body, n) VALUES ({i}, 'b{i}', {i}) USING OPERATION_ID 'w{i}'"
            ),
        );
    }
    auto_ok_as(
        core,
        tenant,
        "INSERT INTO s.c (id, p) VALUES (1, 1) USING OPERATION_ID 'c1'",
    );
}

fn rows<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    sql: &str,
) -> String {
    match tx(core, s, t, sql) {
        Ok(SqlOutcome::Query(q)) => q
            .rows
            .iter()
            .map(|r| {
                r.cells
                    .iter()
                    .map(|c| match c {
                        Cell::SignedInteger(v) => v.to_string(),
                        Cell::Integer(v) => v.to_string(),
                        other => format!("{other:?}"),
                    })
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .collect::<Vec<_>>()
            .join(";"),
        Ok(_) => "ok".to_string(),
        Err(e) => e.wire_code().to_string(),
    }
}

/// Tx 内（`ROLLBACK TO sp` 直後）の観測。旧名・新名・制約・二次索引・FK の効き。各観測の後に `sp` へ戻す。
fn probes_in_tx<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
) -> Vec<String> {
    let sqls = [
        "SELECT id, body, n FROM s.t ORDER BY id",
        "SELECT id FROM s.u",
        "SELECT id FROM s.t WHERE n = 2",
        "SELECT id, p FROM s.c ORDER BY id",
        "INSERT INTO s.t (id, body, n) VALUES (9, 'b9', 100) USING OPERATION_ID 'x1'",
        "INSERT INTO s.t (id, body, n) VALUES (9, 'b1', 9) USING OPERATION_ID 'x2'",
        "INSERT INTO s.c (id, p) VALUES (9, 99) USING OPERATION_ID 'x3'",
    ];
    sqls.iter()
        .map(|sql| {
            let r = rows(core, s, t, sql);
            tx_ok(core, s, t, "ROLLBACK TO sp");
            r
        })
        .collect()
}

/// 確定後の観測（別セッション）。3 テナントの表の中身と FK の効き。
fn probes_auto(core: &EngineCore) -> Vec<String> {
    let mut v = Vec::new();
    for tenant in TENANTS {
        for table in ["s.t", "s.u", "s.c", "t", "u"] {
            v.push(format!(
                "{tenant} {table}: {:?}",
                ids_of(core, tenant, table)
            ));
        }
        let sql = "INSERT INTO s.c (id, p) VALUES (9, 99) USING OPERATION_ID 'z3'";
        v.push(format!("{tenant}: {}", shown(&auto_as(core, tenant, sql))));
    }
    v
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Fire {
    Check(u32),
    Poll(u32),
    Past,
}

pub(crate) type Fired = (Result<SqlOutcome, SqlSurfaceError>, Option<&'static str>);

pub(crate) fn run_fired<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    fire: Fire,
    sql: &str,
) -> Fired {
    match fire {
        Fire::Check(n) => {
            let _g = install_fire_after_checks_counting_immediate(n);
            let r = tx(core, s, t, sql);
            (r, probe_fired_site())
        }
        Fire::Poll(at) => {
            let seen = Rc::new(StdCell::new(0u32));
            let c = seen.clone();
            let _g = InterruptScope::install(Box::new(move || {
                c.set(c.get() + 1);
                (c.get() == at).then_some(InterruptReason::UserCancel)
            }));
            (tx(core, s, t, sql), None)
        }
        Fire::Past => {
            let _g = DeadlineScope::install(StatementDeadline::at(Instant::now()));
            (tx(core, s, t, sql), None)
        }
    }
}

/// 新しい Tx で `sql` を `fire` の位置で中断する。中断されず完走したら `None`。
/// 中断した場合は、`Failed`・`ROLLBACK TO` での復帰・部分適用なし・同じ文の再送が `applied` と一致することを確かめ、
/// 結果の文言と発火した確認点を返す。
fn attempt(
    core: &EngineCore,
    sql: &str,
    fire: Fire,
    baseline: &[String],
    applied: &str,
) -> Option<(String, Option<&'static str>)> {
    let (mut s, mut t) = begin_session(core, None);
    tx_ok(core, &mut s, &mut t, "SAVEPOINT sp");
    let what = format!("{sql} {fire:?}");
    let (r, site) = run_fired(core, &mut s, &mut t, fire, sql);
    let out = match r {
        Ok(_) => {
            tx_ok(core, &mut s, &mut t, "ROLLBACK");
            return None;
        }
        Err(e) => {
            assert_eq!(e.wire_code(), "57014", "{what}: {e}");
            e.to_string()
        }
    };
    assert_eq!(t.status(), TransactionStatus::Failed, "{what}");
    tx_ok(core, &mut s, &mut t, "ROLLBACK TO sp");
    assert_eq!(t.status(), TransactionStatus::InTransaction, "{what}");
    assert_eq!(
        probes_in_tx(core, &mut s, &mut t),
        baseline,
        "{what}: partial"
    );
    assert_eq!(
        shown(&tx(core, &mut s, &mut t, sql)),
        applied,
        "{what}: resend"
    );
    tx_ok(core, &mut s, &mut t, "ROLLBACK TO sp");
    assert_eq!(
        probes_in_tx(core, &mut s, &mut t),
        baseline,
        "{what}: after resend"
    );
    tx_ok(core, &mut s, &mut t, "ROLLBACK");
    Some((out, site))
}

#[derive(Debug, PartialEq, Eq)]
struct Sweep {
    /// 確認点の総数・poll の総数。
    calibration: (u32, u32),
    /// 位置順の発火した確認点の名前。
    sites: Vec<&'static str>,
    /// 各位置の文言（確認点の掃引・poll の掃引・既に過ぎた期限の順）。
    messages: Vec<String>,
    after: Vec<String>,
}

fn sweep(label: &str, sql: &str, others: bool) -> Sweep {
    let (core, _g) = new_core(label);
    world(&core, "alice");
    if others {
        for o in ["bob", "carol"] {
            world(&core, o);
        }
    }
    let (mut s, mut t) = begin_session(&core, None);
    tx_ok(&core, &mut s, &mut t, "SAVEPOINT sp");
    let baseline = probes_in_tx(&core, &mut s, &mut t);
    let polls = Rc::new(StdCell::new(0u32));
    let applied = {
        let c = polls.clone();
        let _g = InterruptScope::install(Box::new(move || {
            c.set(c.get() + 1);
            None
        }));
        shown(&tx(&core, &mut s, &mut t, sql))
    };
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    assert_eq!(applied, "ok", "{sql}");

    let mut sites = Vec::new();
    let mut messages = Vec::new();
    let mut checks = 0u32;
    for n in 0..5000u32 {
        match attempt(&core, sql, Fire::Check(n), &baseline, &applied) {
            Some((m, site)) => {
                messages.push(m);
                sites.push(site.unwrap_or_else(|| panic!("{sql} n={n}: no fired site")));
            }
            None => {
                checks = n;
                break;
            }
        }
    }
    assert!(checks > 0, "{sql}: no check sites observed");
    assert_eq!(messages.len() as u32, checks, "{sql}: converge");
    for at in 1..=polls.get() {
        let (m, _) = attempt(&core, sql, Fire::Poll(at), &baseline, &applied)
            .unwrap_or_else(|| panic!("{sql}: poll {at} did not fire"));
        messages.push(m);
    }
    let (m, _) = attempt(&core, sql, Fire::Past, &baseline, &applied)
        .unwrap_or_else(|| panic!("{sql}: past deadline did not fire"));
    messages.push(m);

    // 次の Tx で再実行して確定する。
    let (mut s, mut t) = begin_session(&core, None);
    assert_eq!(shown(&tx(&core, &mut s, &mut t, sql)), applied);
    tx_ok(&core, &mut s, &mut t, "COMMIT");
    Sweep {
        calibration: (checks, polls.get()),
        sites,
        messages,
        after: probes_auto(&core),
    }
}

/// 基準の世界（同じ文を autocommit で確定）の確定後の観測。
fn oracle(label: &str, sql: &str) -> Vec<String> {
    let (core, _g) = new_core(label);
    for tenant in TENANTS {
        world(&core, tenant);
    }
    auto_ok_as(&core, "alice", sql);
    probes_auto(&core)
}

fn check(name: &str, sql: &str) -> Sweep {
    let a = sweep(&format!("sql4119-{name}-a"), sql, true);
    assert_eq!(a.after, oracle(&format!("sql4119-{name}-o"), sql), "{sql}");
    // statement timeout 相当（確認点・既に過ぎた期限）と user request（poll）の 2 系統の文言が潰れていない。
    let (c, p) = (a.calibration.0 as usize, a.calibration.1 as usize);
    let (timeouts, rest) = a.messages.split_at(c);
    let (cancels, past) = rest.split_at(p);
    for m in timeouts.iter().chain(past) {
        assert!(m.contains("statement timeout"), "{sql}: {m}");
    }
    for m in cancels {
        assert!(m.contains("user request"), "{sql}: {m}");
    }
    for m in &a.messages {
        for tenant in TENANTS {
            assert!(!m.contains(tenant), "{sql}: {m}");
        }
    }
    // 他テナントの有無で alice の結果が変わらない。確認点の総数は他テナントの行を走査するぶん変わるため、
    // 到達する確認点の集合・文言の集合・終端後の alice の観測で比べる。
    let b = sweep(&format!("sql4119-{name}-b"), sql, false);
    let set = |v: &[&'static str]| v.iter().copied().collect::<BTreeSet<_>>();
    assert_eq!(set(&a.sites), set(&b.sites), "{sql}");
    let msgs = |v: &[String]| v.iter().cloned().collect::<BTreeSet<_>>();
    assert_eq!(msgs(&a.messages), msgs(&b.messages), "{sql}");
    assert_eq!(
        a.after[..PROBES_PER_TENANT],
        b.after[..PROBES_PER_TENANT],
        "{sql}"
    );
    a
}

/// 較正（確認点・poll の総数）と、到達する名前付き確認点の集合（辞書順）を絶対値で固定する。
fn pin(a: &Sweep, calibration: (u32, u32), sites: &[&str]) {
    let got: BTreeSet<&str> = a.sites.iter().copied().collect();
    if change_log_forced() {
        // 変更ログの強制有効時は記録ぶん確認点が増える。総数は下限・poll は絶対値・名前付き確認点は包含で固定する。
        assert!(
            a.calibration.0 >= calibration.0 && a.calibration.1 == calibration.1,
            "{:?}",
            a.calibration
        );
        let want: BTreeSet<&str> = sites.iter().copied().collect();
        assert!(want.is_subset(&got), "missing: {:?}", want.difference(&got));
    } else {
        assert_eq!(a.calibration, calibration);
        assert_eq!(got.into_iter().collect::<Vec<_>>(), sites);
    }
}

#[test]
fn rename_cancel_sweep() {
    let a = check("rename", "ALTER TABLE s.t RENAME TO u");
    pin(
        &a,
        (283, 20),
        &[
            "catalog_scan_18",
            "catalog_scan_6",
            "ddl_final",
            "key_index_scan_1",
            "key_index_scan_2",
            "key_index_scan_5",
            "ledger_scan_1",
            "ledger_scan_2",
            "ledger_scan_3",
            "ledger_scan_4",
            "ledger_write_3",
            "ledger_write_4",
            "owner_sweep_1",
            "owner_sweep_3",
            "policy_sweep_1",
            "policy_sweep_3",
            "referencing_fks_decode",
            "referencing_fks_scan",
            "rename_acl",
            "rename_children",
            "rename_index_defs",
            "rename_key_indexes",
            "rename_ledgers",
            "rename_owners",
            "rename_policies",
            "rename_row_security",
            "rename_sequences",
            "rename_triggers",
            "rename_views",
            "row_security_sweep_1",
            "row_security_sweep_3",
            "rowid_scan_1",
            "rowid_scan_3",
            "rowid_scan_4",
            "table_listing_job",
            "table_listing_ledger",
            "table_listing_revision",
            "table_listing_rowid",
            "trigger_sweep_1",
            "trigger_sweep_3",
            "trigger_sweep_4",
        ],
    );
}

#[test]
fn drop_check_constraint_cancel_sweep() {
    let a = check("dropchk", "ALTER TABLE s.t DROP CONSTRAINT t_n");
    pin(
        &a,
        (21, 10),
        &[
            "ddl_final",
            "key_index_scan_10",
            "key_index_scan_5",
            "referencing_fks_decode",
            "referencing_fks_scan",
            "required_index_names_scan",
        ],
    );
}

#[test]
fn drop_unique_constraint_cancel_sweep() {
    let a = check("dropuq", "ALTER TABLE s.t DROP CONSTRAINT t_body");
    pin(
        &a,
        (38, 18),
        &[
            "catalog_scan_26",
            "ddl_final",
            "key_index_scan_10",
            "key_index_scan_5",
            "referencing_fks_decode",
            "referencing_fks_scan",
            "required_index_names_scan",
        ],
    );
}

#[test]
fn drop_foreign_key_cancel_sweep() {
    let a = check("dropfk", "ALTER TABLE s.c DROP CONSTRAINT c_fk");
    pin(
        &a,
        (39, 18),
        &[
            "ddl_final",
            "key_index_scan_10",
            "key_index_scan_5",
            "key_index_scan_6",
            "key_index_scan_9",
            "referencing_fks_decode",
            "referencing_fks_scan",
        ],
    );
}
