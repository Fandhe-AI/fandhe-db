//! Tx 内の public の表・SEQUENCE の `RENAME TO`（SQL-80 のポインタ、Issue #3782 の分を #4119 で受ける）の中断の固定。
//! 設計記録: `docs/design/explicit-transaction.md`「#4119 の実装記録」。SCHEMA 配下の掃引は
//! `sql4119_schema_rename_drop_constraint_cancel.rs`（`Fire`・`run_fired` を共用）。
//!
//! 確認点の N 回目・poll の N 回目・既に過ぎた期限のそれぞれで改名を中断し、`57014`・`Failed`・`ROLLBACK TO` での復帰・
//! 部分適用なし・同じ文の再送で改名後の後続文が通ること・COMMIT 後の状態が autocommit の基準の世界と一致することを固定する。
//! 位置は回数で決めるため時間・sleep に依存せず、束ねてよい。

use std::cell::Cell as StdCell;
use std::collections::BTreeSet;
use std::rc::Rc;

use engine::core::EngineCore;
use engine::interrupt::{InterruptReason, InterruptScope};
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};

use crate::sql3746_common::*;
use crate::sql3782_common::tag;
use crate::sql4030_common::change_log_forced;
use crate::sql4119_schema_rename_drop_constraint_cancel::{run_fired, Fire};

const TENANTS: [&str; 3] = ["alice", "bob", "carol"];

/// 1 つの改名の場合。`world` は alice の世界の準備、`probes` は旧名・新名・制約・採番の観測（成功・失敗とも文言で比べる）。
struct Case {
    name: &'static str,
    sql: &'static str,
    world: &'static [&'static str],
    probes: &'static [&'static str],
}

const TABLE: Case = Case {
    name: "table",
    sql: "ALTER TABLE t RENAME TO u",
    world: &[
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT, n INTEGER, \
         CONSTRAINT t_body UNIQUE (body), CONSTRAINT t_n CHECK (n < 100))",
        "CREATE INDEX t_n_idx ON t (n)",
        "INSERT INTO t (id, body, n) VALUES (1, 'b1', 1) USING OPERATION_ID 'w1'",
        "INSERT INTO t (id, body, n) VALUES (2, 'b2', 2) USING OPERATION_ID 'w2'",
    ],
    probes: &[
        "SELECT id, body, n FROM t ORDER BY id",
        "SELECT id, body, n FROM u ORDER BY id",
        "SELECT id FROM t WHERE n = 2",
        "SELECT id FROM u WHERE n = 2",
        "INSERT INTO t (id, body, n) VALUES (9, 'b9', 100) USING OPERATION_ID 'x1'",
        "INSERT INTO u (id, body, n) VALUES (9, 'b9', 100) USING OPERATION_ID 'x2'",
        "INSERT INTO t (id, body, n) VALUES (9, 'b1', 9) USING OPERATION_ID 'x3'",
        "INSERT INTO u (id, body, n) VALUES (9, 'b1', 9) USING OPERATION_ID 'x4'",
        "UPDATE u SET n = 0 WHERE id = 1",
        "DELETE FROM u WHERE id = 2",
    ],
};

const SEQUENCE: Case = Case {
    name: "sequence",
    sql: "ALTER SEQUENCE sq RENAME TO sq2",
    world: &[
        "CREATE SEQUENCE sq START 5",
        "CREATE TABLE p (id BIGINT PRIMARY KEY, n BIGINT)",
    ],
    probes: &[
        "INSERT INTO p (id, n) VALUES (1, nextval('sq')) USING OPERATION_ID 'q1'",
        "INSERT INTO p (id, n) VALUES (2, nextval('sq2')) USING OPERATION_ID 'q2'",
        "SELECT id FROM p ORDER BY id",
    ],
};

fn world(core: &EngineCore, tenant: &str, case: &Case) {
    if tenant == "alice" {
        for q in case.world {
            auto_ok_as(core, tenant, q);
        }
    } else {
        // public の表名はテナント間で共有されるため、他テナントは別名の表だけを持つ。
        let o = format!("o_{tenant}");
        auto_ok_as(
            core,
            tenant,
            &format!("CREATE TABLE {o} (id BIGINT PRIMARY KEY)"),
        );
        auto_ok_as(
            core,
            tenant,
            &format!("INSERT INTO {o} (id) VALUES (7) USING OPERATION_ID 'o1'"),
        );
    }
}

/// Tx 内の観測。各観測を入れ子の SAVEPOINT で囲み、観測の副作用と失敗を戻す。
fn probes_in_tx<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    case: &Case,
) -> Vec<String> {
    case.probes
        .iter()
        .map(|sql| {
            tx_ok(core, s, t, "SAVEPOINT pr");
            let r = tag(&tx(core, s, t, sql));
            tx_ok(core, s, t, "ROLLBACK TO pr");
            tx_ok(core, s, t, "RELEASE pr");
            r
        })
        .collect()
}

/// 確定後の観測（別セッション）。各テナントの表の中身と、alice の観測 SQL の結果。
/// - 各行の先頭は主体（テナント名）。alice の行だけを他テナント有無の比較に使う。
/// - 他テナントの表は `world` が作る `o_{tenant}`。
fn probes_auto(core: &EngineCore, case: &Case) -> Vec<String> {
    let mut v = Vec::new();
    for tenant in TENANTS {
        let tables: Vec<String> = if tenant == "alice" {
            ["t", "u", "p"].map(String::from).to_vec()
        } else {
            vec![format!("o_{tenant}")]
        };
        for table in tables {
            v.push(format!(
                "{tenant} {table}: {:?}",
                ids_of(core, tenant, &table)
            ));
        }
    }
    for sql in case.probes {
        v.push(format!(
            "alice probe: {}",
            tag(&auto_as(core, "alice", sql))
        ));
    }
    v
}

struct Reference {
    /// 中断なしの改名の結果。
    applied: String,
    /// 改名前（`ROLLBACK TO sp` 後）の観測。
    baseline: Vec<String>,
    /// 改名後（同じ Tx）の観測。
    renamed: Vec<String>,
}

/// 新しい Tx で `fire` の位置で改名を中断する。中断されず完走したら `None`。中断したら復帰・部分適用なし・再送の結果と
/// 改名後の観測が `r` と一致することを確かめ、`commit` なら同じ Tx を COMMIT して返す（そうでなければ ROLLBACK）。
fn attempt(
    core: &EngineCore,
    case: &Case,
    fire: Fire,
    r: &Reference,
    commit: bool,
) -> Option<String> {
    let (mut s, mut t) = begin_session(core, None);
    tx_ok(core, &mut s, &mut t, "SAVEPOINT sp");
    let what = format!("{} {fire:?}", case.sql);
    let (res, _) = run_fired(core, &mut s, &mut t, fire, case.sql);
    let out = match res {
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
        probes_in_tx(core, &mut s, &mut t, case),
        r.baseline,
        "{what}: partial"
    );
    assert_eq!(
        shown(&tx(core, &mut s, &mut t, case.sql)),
        r.applied,
        "{what}: resend"
    );
    assert_eq!(
        probes_in_tx(core, &mut s, &mut t, case),
        r.renamed,
        "{what}: renamed"
    );
    tx_ok(
        core,
        &mut s,
        &mut t,
        if commit { "COMMIT" } else { "ROLLBACK" },
    );
    Some(out)
}

#[derive(Debug)]
struct Sweep {
    calibration: (u32, u32),
    messages: Vec<String>,
    after: Vec<String>,
}

fn sweep(label: &str, case: &Case, others: bool) -> Sweep {
    let (core, _g) = new_core(label);
    world(&core, "alice", case);
    if others {
        for o in ["bob", "carol"] {
            world(&core, o, case);
        }
    }
    let (mut s, mut t) = begin_session(&core, None);
    tx_ok(&core, &mut s, &mut t, "SAVEPOINT sp");
    let baseline = probes_in_tx(&core, &mut s, &mut t, case);
    let polls = Rc::new(StdCell::new(0u32));
    let applied = {
        let c = polls.clone();
        let _g = InterruptScope::install(Box::new(move || {
            c.set(c.get() + 1);
            None::<InterruptReason>
        }));
        shown(&tx(&core, &mut s, &mut t, case.sql))
    };
    assert_eq!(applied, "ok", "{}", case.sql);
    let renamed = probes_in_tx(&core, &mut s, &mut t, case);
    assert_ne!(renamed, baseline, "{}: rename not observable", case.sql);
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    let r = Reference {
        applied,
        baseline,
        renamed,
    };

    let mut messages = Vec::new();
    let mut checks = 0u32;
    for n in 0..5000u32 {
        match attempt(&core, case, Fire::Check(n), &r, false) {
            Some(m) => messages.push(m),
            None => {
                checks = n;
                break;
            }
        }
    }
    assert!(checks > 0, "{}: no check sites observed", case.sql);
    for at in 1..=polls.get() {
        messages.push(
            attempt(&core, case, Fire::Poll(at), &r, false)
                .unwrap_or_else(|| panic!("{}: poll {at} did not fire", case.sql)),
        );
    }
    messages.push(
        attempt(&core, case, Fire::Past, &r, false)
            .unwrap_or_else(|| panic!("{}: past deadline did not fire", case.sql)),
    );

    // 同じ Tx での再送を COMMIT まで通す。
    assert!(attempt(&core, case, Fire::Check(1), &r, true).is_some());
    let committed = probes_auto(&core, case);
    // 取り消された世界（別の Tx で改めて ROLLBACK した後）で、次の Tx の再実行が確定する。
    let (core2, _g2) = new_core(&format!("{label}-next"));
    world(&core2, "alice", case);
    if others {
        for o in ["bob", "carol"] {
            world(&core2, o, case);
        }
    }
    attempt(&core2, case, Fire::Check(1), &r, false).expect("fires");
    let (mut s, mut t) = begin_session(&core2, None);
    assert_eq!(shown(&tx(&core2, &mut s, &mut t, case.sql)), r.applied);
    tx_ok(&core2, &mut s, &mut t, "COMMIT");
    let after = probes_auto(&core2, case);
    assert_eq!(after, committed, "{}: same Tx vs next Tx", case.sql);
    Sweep {
        calibration: (checks, polls.get()),
        messages,
        after,
    }
}

fn oracle(label: &str, case: &Case) -> Vec<String> {
    let (core, _g) = new_core(label);
    for tenant in TENANTS {
        world(&core, tenant, case);
    }
    auto_ok_as(&core, "alice", case.sql);
    probes_auto(&core, case)
}

fn check(case: &Case) -> Sweep {
    let name = case.name;
    let a = sweep(&format!("sql4119-pub-{name}-a"), case, true);
    assert_eq!(
        a.after,
        oracle(&format!("sql4119-pub-{name}-o"), case),
        "{}",
        case.sql
    );
    let (c, p) = (a.calibration.0 as usize, a.calibration.1 as usize);
    let (timeouts, rest) = a.messages.split_at(c);
    let (cancels, past) = rest.split_at(p);
    for m in timeouts.iter().chain(past) {
        assert!(m.contains("statement timeout"), "{}: {m}", case.sql);
    }
    for m in cancels {
        assert!(m.contains("user request"), "{}: {m}", case.sql);
    }
    for m in &a.messages {
        for tenant in TENANTS {
            assert!(!m.contains(tenant), "{}: {m}", case.sql);
        }
    }
    // 他テナントの有無で alice の結果と文言の集合が変わらない（確認点の総数は他テナントの行ぶん変わりうる）。
    let b = sweep(&format!("sql4119-pub-{name}-b"), case, false);
    let msgs = |v: &[String]| v.iter().cloned().collect::<BTreeSet<_>>();
    assert_eq!(msgs(&a.messages), msgs(&b.messages), "{}", case.sql);
    let alice = |v: &[String]| {
        v.iter()
            .filter(|s| s.starts_with("alice"))
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(alice(&a.after), alice(&b.after), "{}", case.sql);
    a
}

/// 較正（確認点・poll の総数）を絶対値で固定する。変更ログの強制有効時は記録ぶん確認点が増えるため下限で比べる。
fn pin(a: &Sweep, calibration: (u32, u32)) {
    if change_log_forced() {
        assert!(
            a.calibration.0 >= calibration.0 && a.calibration.1 == calibration.1,
            "{:?}",
            a.calibration
        );
    } else {
        assert_eq!(a.calibration, calibration);
    }
}

#[test]
fn public_table_rename_cancel_sweep() {
    let a = check(&TABLE);
    pin(&a, (160, 15));
}

#[test]
fn public_sequence_rename_cancel_sweep() {
    let a = check(&SEQUENCE);
    pin(&a, (8, 2));
}
