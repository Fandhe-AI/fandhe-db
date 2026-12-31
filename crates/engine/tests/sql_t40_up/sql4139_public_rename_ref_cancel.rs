//! Tx 内で public の表・SEQUENCE を `RENAME TO` した後の、改名後の名前を使う文の中断の固定（SQL-80 のポインタ、Issue #4139）。
//! 設計記録: `docs/design/explicit-transaction.md`「#4139 の実装記録」。改名そのものの中断は
//! `sql4119_public_rename_cancel.rs`（`Fire`・`run_fired` を共用）。
//!
//! 改名の後の文を確認点の N 回目・poll の N 回目・既に過ぎた期限のそれぞれで中断し、`57014`・`Failed`・`ROLLBACK TO` での復帰・
//! 部分適用なし（改名は残る）・同じ文の再送が中断なしの結果と一致すること・COMMIT／ROLLBACK 後の状態を固定する。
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

/// 改名の後に流す 1 文の場合。
struct Case {
    name: &'static str,
    rename: &'static str,
    stmt: &'static str,
    /// 文が世界を変える（文の後の観測が改名後・文の前と異なる）か。
    mutates: bool,
    sequence: bool,
}

const TABLE_WORLD: &[&str] = &[
    "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT, n INTEGER, embedding VECTOR(2) NOT NULL, \
     CONSTRAINT t_body UNIQUE (body), CONSTRAINT t_n CHECK (n < 100))",
    "CREATE INDEX t_n_idx ON t (n)",
    "INSERT INTO t (id, body, n, embedding) VALUES (1, 'b1', 1, '[1.0, 0.0]') USING OPERATION_ID 'w1'",
    "INSERT INTO t (id, body, n, embedding) VALUES (2, 'b2', 2, '[0.0, 1.0]') USING OPERATION_ID 'w2'",
    "INSERT INTO t (id, body, n, embedding) VALUES (3, 'b3', 3, '[5.0, 5.0]') USING OPERATION_ID 'w3'",
];

/// 旧名・新名・索引・KNN・制約（CHECK・UNIQUE）の観測。
const TABLE_PROBES: &[&str] = &[
    "SELECT id, body, n FROM t ORDER BY id",
    "SELECT id, body, n FROM u ORDER BY id",
    "SELECT id FROM u WHERE n = 2",
    "SELECT id FROM u ORDER BY embedding <#> '[1.0, 0.0]' LIMIT 3",
    "INSERT INTO u (id, body, n, embedding) VALUES (90, 'b90', 100, '[0.0, 0.0]') USING OPERATION_ID 'x1'",
    "INSERT INTO u (id, body, n, embedding) VALUES (91, 'b1', 9, '[0.0, 0.0]') USING OPERATION_ID 'x2'",
];

const SEQUENCE_WORLD: &[&str] = &[
    "CREATE SEQUENCE sq START 5",
    "CREATE TABLE p (id BIGINT PRIMARY KEY, n BIGINT)",
];

/// 採番は中断しても巻き戻らないため、値ではなく行の有無で比べる。
const SEQUENCE_PROBES: &[&str] = &[
    "INSERT INTO p (id, n) VALUES (10, nextval('sq')) USING OPERATION_ID 'x1'",
    "INSERT INTO p (id, n) VALUES (11, nextval('sq2')) USING OPERATION_ID 'x2'",
    "SELECT id FROM p ORDER BY id",
];

const T_RENAME: &str = "ALTER TABLE t RENAME TO u";
const S_RENAME: &str = "ALTER SEQUENCE sq RENAME TO sq2";

const fn table_case(name: &'static str, stmt: &'static str, mutates: bool) -> Case {
    Case {
        name,
        rename: T_RENAME,
        stmt,
        mutates,
        sequence: false,
    }
}

const SELECT_ALL: Case = table_case("select", "SELECT id, body, n FROM u ORDER BY id", false);
const SELECT_INDEX: Case = table_case("index", "SELECT id FROM u WHERE n = 2", false);
const KNN: Case = table_case(
    "knn",
    "SELECT id FROM u ORDER BY embedding <#> '[1.0, 0.0]' LIMIT 3",
    false,
);
const EXPLAIN: Case = table_case("explain", "EXPLAIN SELECT id FROM u WHERE n = 2", false);
const INSERT: Case = table_case(
    "insert",
    "INSERT INTO u (id, body, n, embedding) VALUES (4, 'b4', 4, '[2.0, 2.0]') USING OPERATION_ID 'r1'",
    true,
);
const INSERT_SELECT: Case = table_case(
    "insert-select",
    "INSERT INTO u (id, body, n, embedding) SELECT id + 10, 'c' || body, n, embedding FROM u WHERE id = 1 USING OPERATION_ID 'r2'",
    true,
);
const UPDATE: Case = table_case("update", "UPDATE u SET n = n + 10 WHERE id = 1", true);
const DELETE: Case = table_case("delete", "DELETE FROM u WHERE id = 2", true);
const SEQ_INSERT: Case = Case {
    name: "seq-insert",
    rename: S_RENAME,
    stmt: "INSERT INTO p (id, n) VALUES (1, nextval('sq2')) USING OPERATION_ID 'q1'",
    mutates: true,
    sequence: true,
};

impl Case {
    fn world(&self) -> &'static [&'static str] {
        if self.sequence {
            SEQUENCE_WORLD
        } else {
            TABLE_WORLD
        }
    }

    fn probes(&self) -> &'static [&'static str] {
        if self.sequence {
            SEQUENCE_PROBES
        } else {
            TABLE_PROBES
        }
    }
}

/// 他テナントの行は同じ共有表へ、そのテナントを束縛したセッションで置く。
fn auto_bound(core: &EngineCore, tenant: &str, sql: &str) {
    let mut s = ddl_session();
    assert!(s.bind_resolution_tenant(tenant));
    core.execute_sql_in_session(&ctx(tenant), &mut s, sql)
        .unwrap_or_else(|e| panic!("{tenant}: {sql}: {e:?}"));
}

fn other_id(tenant: &str) -> i64 {
    if tenant == "bob" {
        101
    } else {
        201
    }
}

fn world(core: &EngineCore, tenant: &str, case: &Case) {
    if tenant == "alice" {
        for q in case.world() {
            auto_ok_as(core, tenant, q);
        }
    } else if case.sequence {
        // SEQUENCE の世界の表 `p` は alice の行を持つため、他テナントは別名の表だけを持つ。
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
    } else {
        let id = other_id(tenant);
        auto_bound(
            core,
            tenant,
            &format!(
                "INSERT INTO t (id, body, n, embedding) VALUES ({id}, 'x-{tenant}', 5, '[0.5, 0.5]') \
                 USING OPERATION_ID 'o1'"
            ),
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
    case.probes()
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

/// 確定後の観測（別セッション）。各テナントの表の中身と、alice の観測 SQL の結果。先頭は主体（テナント名）。
fn probes_auto(core: &EngineCore, case: &Case) -> Vec<String> {
    let mut v = Vec::new();
    for tenant in TENANTS {
        let tables: Vec<String> = match (case.sequence, tenant == "alice") {
            (true, true) => vec!["p".to_string()],
            (true, false) => vec![format!("o_{tenant}")],
            (false, _) => vec!["t".to_string(), "u".to_string()],
        };
        for table in tables {
            v.push(format!(
                "{tenant} {table}: {:?}",
                ids_of(core, tenant, &table)
            ));
        }
    }
    for sql in case.probes() {
        // 採番の INSERT は確定後の世界を変えるため、読みだけを観測する。
        if case.sequence && sql.starts_with("INSERT") {
            continue;
        }
        v.push(format!(
            "alice probe: {}",
            tag(&auto_as(core, "alice", sql))
        ));
    }
    v
}

struct Reference {
    /// 中断なしの文の結果。
    applied: String,
    /// 改名後・文の前の観測。
    base: Vec<String>,
    /// 文の後の観測。
    after: Vec<String>,
}

/// 改名済みの新しい Tx。改名は中断の外で通し、`SAVEPOINT sp` を置く。
fn renamed_tx<'a>(core: &'a EngineCore, case: &Case) -> (SessionState, SessionTransaction<'a>) {
    let (mut s, mut t) = begin_session(core, None);
    tx_ok(core, &mut s, &mut t, case.rename);
    tx_ok(core, &mut s, &mut t, "SAVEPOINT sp");
    (s, t)
}

/// 改名済みの新しい Tx で `fire` の位置で文を中断する。中断されず完走したら `None`。中断したら復帰・部分適用なし・
/// 再送の結果と文の後の観測が `r` と一致することを確かめ、`commit` なら同じ Tx を COMMIT して返す（そうでなければ ROLLBACK）。
fn attempt(
    core: &EngineCore,
    case: &Case,
    fire: Fire,
    r: &Reference,
    commit: bool,
    others: bool,
) -> Option<String> {
    let (mut s, mut t) = renamed_tx(core, case);
    let what = format!("{} {fire:?}", case.stmt);
    let (res, _) = run_fired(core, &mut s, &mut t, fire, case.stmt);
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
        r.base,
        "{what}: partial"
    );
    if others && !case.sequence {
        // 未確定の改名は他テナントに見えず、他テナントの行は動かない。
        for tenant in ["bob", "carol"] {
            assert_eq!(
                ids_of(core, tenant, "t"),
                Ok(vec![other_id(tenant)]),
                "{what}: {tenant}"
            );
            assert_eq!(
                ids_of(core, tenant, "u"),
                Err("42P01".to_string()),
                "{what}: {tenant}"
            );
        }
    }
    assert_eq!(
        tag(&tx(core, &mut s, &mut t, case.stmt)),
        r.applied,
        "{what}: resend"
    );
    assert_eq!(
        probes_in_tx(core, &mut s, &mut t, case),
        r.after,
        "{what}: after"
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

fn setup(label: &str, case: &Case, others: bool) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = new_core(label);
    world(&core, "alice", case);
    if others {
        for o in ["bob", "carol"] {
            world(&core, o, case);
        }
    }
    (core, g)
}

/// 改名済みの新しい Tx で文を中断なしで流して COMMIT する。
fn commit_plain(core: &EngineCore, case: &Case, r: &Reference) {
    let (mut s, mut t) = renamed_tx(core, case);
    assert_eq!(tag(&tx(core, &mut s, &mut t, case.stmt)), r.applied);
    tx_ok(core, &mut s, &mut t, "COMMIT");
}

fn sweep(label: &str, case: &Case, others: bool) -> Sweep {
    let (core, _g) = setup(label, case, others);
    let before = probes_auto(&core, case);
    let (mut s, mut t) = renamed_tx(&core, case);
    let base = probes_in_tx(&core, &mut s, &mut t, case);
    let polls = Rc::new(StdCell::new(0u32));
    let applied = {
        let c = polls.clone();
        let _g = InterruptScope::install(Box::new(move || {
            c.set(c.get() + 1);
            None::<InterruptReason>
        }));
        tag(&tx(&core, &mut s, &mut t, case.stmt))
    };
    assert!(applied.starts_with("ok"), "{}: {applied}", case.stmt);
    let after = probes_in_tx(&core, &mut s, &mut t, case);
    if case.mutates {
        assert_ne!(after, base, "{}: statement not observable", case.stmt);
    } else {
        assert_eq!(after, base, "{}", case.stmt);
    }
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    let r = Reference {
        applied,
        base,
        after,
    };

    let mut messages = Vec::new();
    let mut checks = 0u32;
    for n in 0..5000u32 {
        match attempt(&core, case, Fire::Check(n), &r, false, others) {
            Some(m) => messages.push(m),
            None => {
                checks = n;
                break;
            }
        }
    }
    for at in 1..=polls.get() {
        messages.push(
            attempt(&core, case, Fire::Poll(at), &r, false, others)
                .unwrap_or_else(|| panic!("{}: poll {at} did not fire", case.stmt)),
        );
    }
    let past = attempt(&core, case, Fire::Past, &r, false, others);
    // 確認点も poll も無い文は期限切れでも中断されない（EXPLAIN）。
    let interruptible = past.is_some();
    match past {
        Some(m) => messages.push(m),
        None => assert!(checks == 0 && polls.get() == 0, "{}", case.stmt),
    }
    // ROLLBACK を繰り返した後は、改名前の世界のまま。
    assert_eq!(probes_auto(&core, case), before, "{}: rollback", case.stmt);

    // 同じ Tx での再送を COMMIT まで通す（中断できない文は完走させて COMMIT する）。
    if interruptible {
        assert!(attempt(&core, case, Fire::Check(0), &r, true, others).is_some());
    } else {
        commit_plain(&core, case, &r);
    }
    let committed = probes_auto(&core, case);
    // 取り消された世界（別の Tx で ROLLBACK した後）で、次の Tx の再実行が確定する。
    let (core2, _g2) = setup(&format!("{label}-next"), case, others);
    if interruptible {
        attempt(&core2, case, Fire::Check(0), &r, false, others).expect("fires");
    }
    commit_plain(&core2, case, &r);
    let after = probes_auto(&core2, case);
    assert_eq!(after, committed, "{}: same Tx vs next Tx", case.stmt);
    Sweep {
        calibration: (checks, polls.get()),
        messages,
        after,
    }
}

/// 基準の世界。改名と（`with_stmt` なら）文を autocommit で確定させる。
fn oracle(label: &str, case: &Case, with_stmt: bool) -> Vec<String> {
    let (core, _g) = setup(label, case, true);
    auto_ok_as(&core, "alice", case.rename);
    if with_stmt {
        auto_ok_as(&core, "alice", case.stmt);
    }
    probes_auto(&core, case)
}

fn check(case: &Case) -> Sweep {
    let name = case.name;
    let a = sweep(&format!("sql4139-ref-{name}-a"), case, true);
    assert_eq!(
        a.after,
        oracle(&format!("sql4139-ref-{name}-o"), case, true),
        "{}",
        case.stmt
    );
    // 他テナントの断面は、alice が改名だけを確定させた世界と一致する（alice の文は他テナントの行に触れない）。
    let rename_only = oracle(&format!("sql4139-ref-{name}-r"), case, false);
    let others = |v: &[String]| {
        v.iter()
            .filter(|s| !s.starts_with("alice"))
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(others(&a.after), others(&rename_only), "{}", case.stmt);
    let (c, p) = (a.calibration.0 as usize, a.calibration.1 as usize);
    let (timeouts, rest) = a.messages.split_at(c);
    let (cancels, past) = rest.split_at(p);
    for m in timeouts.iter().chain(past) {
        assert!(m.contains("statement timeout"), "{}: {m}", case.stmt);
    }
    for m in cancels {
        assert!(m.contains("user request"), "{}: {m}", case.stmt);
    }
    for m in &a.messages {
        for tenant in TENANTS {
            assert!(!m.contains(tenant), "{}: {m}", case.stmt);
        }
    }
    // 他テナントの有無で alice の結果と文言の集合が変わらない。
    let b = sweep(&format!("sql4139-ref-{name}-b"), case, false);
    let msgs = |v: &[String]| v.iter().cloned().collect::<BTreeSet<_>>();
    assert_eq!(msgs(&a.messages), msgs(&b.messages), "{}", case.stmt);
    let alice = |v: &[String]| {
        v.iter()
            .filter(|s| s.starts_with("alice"))
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(alice(&a.after), alice(&b.after), "{}", case.stmt);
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
fn renamed_table_select_cancel_sweep() {
    pin(&check(&SELECT_ALL), (8, 1));
}

#[test]
fn renamed_table_index_select_cancel_sweep() {
    pin(&check(&SELECT_INDEX), (5, 1));
}

#[test]
fn renamed_table_knn_cancel_sweep() {
    // 検索の前後の 2 点は、間引かずに確かめる（poll も数える）。
    pin(&check(&KNN), (7, 3));
}

#[test]
fn renamed_table_explain_cancel_sweep() {
    pin(&check(&EXPLAIN), (0, 0));
}

#[test]
fn renamed_table_insert_cancel_sweep() {
    // 改名の後の最初の書き込みは、一意キーの索引の作り直しで行ごとに確認する（自分の行を含む 4 行）。
    pin(&check(&INSERT), (6, 1));
}

#[test]
fn renamed_table_insert_select_cancel_sweep() {
    pin(&check(&INSERT_SELECT), (11, 1));
}

#[test]
fn renamed_table_update_cancel_sweep() {
    pin(&check(&UPDATE), (9, 1));
}

#[test]
fn renamed_table_delete_cancel_sweep() {
    pin(&check(&DELETE), (7, 1));
}

#[test]
fn renamed_sequence_insert_cancel_sweep() {
    pin(&check(&SEQ_INSERT), (4, 1));
}
