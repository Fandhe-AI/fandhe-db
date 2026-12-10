//! 作り直し（DROP の後の同名・同種の CREATE）の中断の掃引で共有する部品（SQL-80 のポインタ、Issue #4197）。
//! 設計記録: `docs/design/explicit-transaction.md`「#4197 の実装記録」。構成は `sql4139_public_rename_ref_cancel.rs` と同じで、
//! 改名を「`prefix` の文」に、改名後の 1 文を「`stmt`」に置き換えたもの。
//!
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

pub(crate) const TENANTS: [&str; 3] = ["alice", "bob", "carol"];

/// 作り直しの形。
pub(crate) struct Shape {
    pub(crate) name: &'static str,
    /// alice の世界の準備。
    pub(crate) world: &'static [&'static str],
    /// 他テナントが共有表へ入れる行（`{id}`・`{tenant}` を置換する）。
    pub(crate) other_insert: &'static str,
    pub(crate) drop: &'static str,
    pub(crate) create: &'static str,
    /// Tx の中と確定後の両方で観測する読み。
    pub(crate) reads: &'static [&'static str],
    /// Tx の中だけで観測する文（入れ子の SAVEPOINT で戻す）。
    pub(crate) writes: &'static [&'static str],
}

/// 中断の対象。`prefix` は中断の外で通し、`stmt` を中断する。
pub(crate) struct Target {
    pub(crate) name: &'static str,
    pub(crate) shape: &'static Shape,
    pub(crate) prefix: &'static [&'static str],
    pub(crate) stmt: &'static str,
    /// 文が世界を変える（文の後の観測が文の前と異なる）か。
    pub(crate) mutates: bool,
    /// 確定後に `SELECT nextval('sq')` の値が下回らないこと（作り直した SEQUENCE の START）。
    pub(crate) first_value_min: Option<i64>,
}

pub(crate) const TABLE: Shape = Shape {
    name: "table",
    world: &[
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT, n INTEGER, embedding VECTOR(2) NOT NULL, \
         CONSTRAINT t_body UNIQUE (body), CONSTRAINT t_n CHECK (n < 100))",
        "CREATE INDEX t_n_idx ON t (n)",
        "INSERT INTO t (id, body, n, embedding) VALUES (1, 'b1', 1, '[1.0, 0.0]') USING OPERATION_ID 'w1'",
        "INSERT INTO t (id, body, n, embedding) VALUES (2, 'b2', 2, '[0.0, 1.0]') USING OPERATION_ID 'w2'",
        "INSERT INTO t (id, body, n, embedding) VALUES (3, 'b3', 3, '[5.0, 5.0]') USING OPERATION_ID 'w3'",
    ],
    other_insert: "INSERT INTO t (id, body, n, embedding) VALUES ({id}, 'x-{tenant}', 5, '[0.5, 0.5]') \
                   USING OPERATION_ID 'o1'",
    drop: "DROP TABLE t",
    create: "CREATE TABLE t (id BIGINT PRIMARY KEY, w TEXT DEFAULT 'd', embedding VECTOR(2) NOT NULL, \
             CHECK (id > 0), UNIQUE (w))",
    reads: &[
        "SELECT id, body, n FROM t ORDER BY id",
        "SELECT id, w FROM t ORDER BY id",
        "SELECT id FROM t WHERE n = 2",
        "SELECT id FROM t ORDER BY embedding <#> '[1.0, 0.0]' LIMIT 3",
    ],
    writes: &[
        "INSERT INTO t (id, w, embedding) VALUES (90, 'z', '[0.0, 0.0]') USING OPERATION_ID 'x1'",
        "INSERT INTO t (id, embedding) VALUES (-5, '[0.0, 0.0]') USING OPERATION_ID 'x2'",
        "INSERT INTO t (id, body, n, embedding) VALUES (91, 'b1', 9, '[0.0, 0.0]') USING OPERATION_ID 'x3'",
    ],
};

const VIEW_WORLD: &[&str] = &[
    "CREATE TABLE b (id BIGINT PRIMARY KEY, x INTEGER)",
    "INSERT INTO b (id, x) VALUES (1, 5) USING OPERATION_ID 'w1'",
    "INSERT INTO b (id, x) VALUES (2, 6) USING OPERATION_ID 'w2'",
    "CREATE VIEW vw AS SELECT id FROM b",
];
const B_INSERT: &str = "INSERT INTO b (id, x) VALUES ({id}, 9) USING OPERATION_ID 'o1'";

pub(crate) const VIEW: Shape = Shape {
    name: "view",
    world: VIEW_WORLD,
    other_insert: B_INSERT,
    drop: "DROP VIEW vw",
    create: "CREATE VIEW vw AS SELECT id FROM b WHERE id > 1",
    reads: &[
        "SELECT id FROM vw ORDER BY id",
        "SELECT id FROM b ORDER BY id",
    ],
    writes: &["CREATE VIEW vw AS SELECT id FROM b"],
};

/// 消したビューの名前を取る `CREATE INDEX`。
pub(crate) const INDEX: Shape = Shape {
    name: "index",
    world: VIEW_WORLD,
    other_insert: B_INSERT,
    drop: "DROP VIEW vw",
    create: "CREATE INDEX vw ON b (x)",
    reads: &[
        "SELECT id FROM vw ORDER BY id",
        "SELECT id FROM b ORDER BY id",
    ],
    writes: &[
        "CREATE VIEW vw AS SELECT id FROM b",
        "CREATE INDEX vw ON b (x)",
    ],
};

pub(crate) const SEQUENCE: Shape = Shape {
    name: "sequence",
    world: &[
        "CREATE SEQUENCE sq START 5",
        "CREATE TABLE p (id BIGINT PRIMARY KEY, n BIGINT)",
    ],
    other_insert: "INSERT INTO p (id, n) VALUES ({id}, 0) USING OPERATION_ID 'o1'",
    drop: "DROP SEQUENCE sq",
    create: "CREATE SEQUENCE sq START 100",
    reads: &["SELECT id FROM p ORDER BY id"],
    // 採番は中断しても巻き戻らないため、値ではなく行の有無と作成の可否で観測する。
    writes: &[
        "INSERT INTO p (id, n) VALUES (10, nextval('sq')) USING OPERATION_ID 'x1'",
        "CREATE SEQUENCE sq",
    ],
};

/// 暗黙 SEQUENCE の自動名が、消したビューの名前を取り直す形。
pub(crate) const SERIAL: Shape = Shape {
    name: "serial",
    world: &[
        "CREATE TABLE b (id BIGINT PRIMARY KEY)",
        "INSERT INTO b (id) VALUES (7) USING OPERATION_ID 'w1'",
        "CREATE VIEW x_n_seq AS SELECT id FROM b",
    ],
    other_insert: "INSERT INTO b (id) VALUES ({id}) USING OPERATION_ID 'o1'",
    drop: "DROP VIEW x_n_seq",
    create: "CREATE TABLE x (n SERIAL PRIMARY KEY)",
    reads: &[
        "SELECT id FROM b ORDER BY id",
        "SELECT id FROM x_n_seq ORDER BY id",
        "SELECT n FROM x ORDER BY n",
    ],
    writes: &["INSERT INTO x (n) VALUES (5)", "CREATE SEQUENCE x_n_seq"],
};

/// 他テナントの行は共有表へ、そのテナントを束縛したセッションで置く。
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

pub(crate) fn setup(
    label: &str,
    shape: &Shape,
    others: bool,
) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = new_core(label);
    for q in shape.world {
        auto_ok_as(&core, "alice", q);
    }
    if others {
        for tenant in ["bob", "carol"] {
            let sql = shape
                .other_insert
                .replace("{id}", &other_id(tenant).to_string())
                .replace("{tenant}", tenant);
            auto_bound(&core, tenant, &sql);
        }
    }
    (core, g)
}

/// Tx 内の観測。各観測を入れ子の SAVEPOINT で囲み、観測の副作用と失敗を戻す。
pub(crate) fn probes_in_tx<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    shape: &Shape,
) -> Vec<String> {
    shape
        .reads
        .iter()
        .chain(shape.writes)
        .map(|sql| {
            tx_ok(core, s, t, "SAVEPOINT pr");
            let r = tag(&tx(core, s, t, sql));
            tx_ok(core, s, t, "ROLLBACK TO pr");
            tx_ok(core, s, t, "RELEASE pr");
            r
        })
        .collect()
}

/// 確定後の観測（別セッション）。各テナントの読みの結果。先頭は主体（テナント名）。
pub(crate) fn probes_auto(core: &EngineCore, shape: &Shape) -> Vec<String> {
    let mut v = Vec::new();
    for tenant in TENANTS {
        for sql in shape.reads {
            v.push(format!(
                "{tenant} {sql}: {}",
                tag(&auto_as(core, tenant, sql))
            ));
        }
    }
    v
}

fn others_only(v: &[String]) -> Vec<String> {
    v.iter()
        .filter(|s| !s.starts_with("alice"))
        .cloned()
        .collect()
}

pub(crate) struct Reference {
    pub(crate) applied: String,
    pub(crate) orig: Vec<String>,
    pub(crate) base: Vec<String>,
    pub(crate) after: Vec<String>,
}

/// 新しい Tx。`SAVEPOINT a` の後に `prefix` を通し、`SAVEPOINT sp` を置く。
fn open_tx<'a>(core: &'a EngineCore, target: &Target) -> (SessionState, SessionTransaction<'a>) {
    let (mut s, mut t) = begin_session(core, None);
    tx_ok(core, &mut s, &mut t, "SAVEPOINT a");
    for q in target.prefix {
        tx_ok(core, &mut s, &mut t, q);
    }
    tx_ok(core, &mut s, &mut t, "SAVEPOINT sp");
    (s, t)
}

/// `fire` の位置で `stmt` を中断する。中断されず完走したら `None`。中断したら `57014`・`Failed`・復帰・部分適用なし・
/// 他テナントに変化なし・再送と再送後の観測が `r` と一致することを確かめ、`commit` なら COMMIT（そうでなければ
/// `ROLLBACK TO a` で `prefix` の前の観測が `r.orig` と一致することを確かめてから ROLLBACK）する。
fn attempt(
    core: &EngineCore,
    target: &Target,
    fire: Fire,
    r: &Reference,
    before: &[String],
    commit: bool,
    others: bool,
) -> Option<String> {
    let shape = target.shape;
    let (mut s, mut t) = open_tx(core, target);
    let what = format!("{} {fire:?}", target.stmt);
    let (res, _) = run_fired(core, &mut s, &mut t, fire, target.stmt);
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
        probes_in_tx(core, &mut s, &mut t, shape),
        r.base,
        "{what}: partial"
    );
    if others {
        // 未確定の作り直しは他テナントに見えず、他テナントの観測は動かない。
        assert_eq!(
            others_only(&probes_auto(core, shape)),
            others_only(before),
            "{what}: others"
        );
    }
    assert_eq!(
        tag(&tx(core, &mut s, &mut t, target.stmt)),
        r.applied,
        "{what}: resend"
    );
    assert_eq!(
        probes_in_tx(core, &mut s, &mut t, shape),
        r.after,
        "{what}: after"
    );
    if commit {
        tx_ok(core, &mut s, &mut t, "COMMIT");
    } else {
        tx_ok(core, &mut s, &mut t, "ROLLBACK TO a");
        assert_eq!(
            probes_in_tx(core, &mut s, &mut t, shape),
            r.orig,
            "{what}: rewind"
        );
        tx_ok(core, &mut s, &mut t, "ROLLBACK");
    }
    Some(out)
}

#[derive(Debug)]
pub(crate) struct Sweep {
    pub(crate) calibration: (u32, u32),
    pub(crate) messages: Vec<String>,
    pub(crate) after: Vec<String>,
}

fn commit_plain(core: &EngineCore, target: &Target, r: &Reference) {
    let (mut s, mut t) = open_tx(core, target);
    assert_eq!(tag(&tx(core, &mut s, &mut t, target.stmt)), r.applied);
    tx_ok(core, &mut s, &mut t, "COMMIT");
}

fn first_value(core: &EngineCore, target: &Target) {
    if let Some(min) = target.first_value_min {
        let got = tag(&auto_as(core, "alice", "SELECT nextval('sq')"));
        // 成功した単一行の単一セルだけを整数として読む（エラーコードや行数を数値扱いしない）。
        let n: i64 = got
            .strip_prefix("ok SELECT 1 [")
            .and_then(|r| r.strip_suffix(']'))
            .and_then(|c| c.trim().parse().ok())
            .unwrap_or_else(|| panic!("{got}"));
        assert!(n >= min, "{got}");
    }
}

fn sweep(label: &str, target: &Target, others: bool) -> Sweep {
    let shape = target.shape;
    let (core, _g) = setup(label, shape, others);
    let before = probes_auto(&core, shape);
    let (mut s, mut t) = begin_session(&core, None);
    let orig = probes_in_tx(&core, &mut s, &mut t, shape);
    tx_ok(&core, &mut s, &mut t, "SAVEPOINT a");
    for q in target.prefix {
        tx_ok(&core, &mut s, &mut t, q);
    }
    let base = probes_in_tx(&core, &mut s, &mut t, shape);
    let polls = Rc::new(StdCell::new(0u32));
    let applied = {
        let c = polls.clone();
        let _g = InterruptScope::install(Box::new(move || {
            c.set(c.get() + 1);
            None::<InterruptReason>
        }));
        tag(&tx(&core, &mut s, &mut t, target.stmt))
    };
    assert!(applied.starts_with("ok"), "{}: {applied}", target.stmt);
    let after = probes_in_tx(&core, &mut s, &mut t, shape);
    if target.mutates {
        assert_ne!(after, base, "{}: statement not observable", target.stmt);
    } else {
        assert_eq!(after, base, "{}", target.stmt);
    }
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    let r = Reference {
        applied,
        orig,
        base,
        after,
    };

    let mut messages = Vec::new();
    let mut checks = 0u32;
    for n in 0..5000u32 {
        match attempt(&core, target, Fire::Check(n), &r, &before, false, others) {
            Some(m) => messages.push(m),
            None => {
                checks = n;
                break;
            }
        }
    }
    for at in 1..=polls.get() {
        messages.push(
            attempt(&core, target, Fire::Poll(at), &r, &before, false, others)
                .unwrap_or_else(|| panic!("{}: poll {at} did not fire", target.stmt)),
        );
    }
    let past = attempt(&core, target, Fire::Past, &r, &before, false, others);
    // 確認点も poll も無い文は期限切れでも中断されない。
    let interruptible = past.is_some();
    match past {
        Some(m) => messages.push(m),
        None => assert!(checks == 0 && polls.get() == 0, "{}", target.stmt),
    }
    // ROLLBACK を繰り返した後は、作り直し前の世界のまま。
    assert_eq!(
        probes_auto(&core, shape),
        before,
        "{}: rollback",
        target.stmt
    );

    // 同じ Tx での再送を COMMIT まで通す。
    if interruptible {
        assert!(attempt(&core, target, Fire::Check(0), &r, &before, true, others).is_some());
    } else {
        commit_plain(&core, target, &r);
    }
    let committed = probes_auto(&core, shape);
    first_value(&core, target);
    // 取り消された世界で、次の Tx の再実行が確定する。
    let (core2, _g2) = setup(&format!("{label}-next"), shape, others);
    if interruptible {
        let b2 = probes_auto(&core2, shape);
        attempt(&core2, target, Fire::Check(0), &r, &b2, false, others).expect("fires");
    }
    commit_plain(&core2, target, &r);
    let after = probes_auto(&core2, shape);
    first_value(&core2, target);
    assert_eq!(after, committed, "{}: same Tx vs next Tx", target.stmt);
    Sweep {
        calibration: (checks, polls.get()),
        messages,
        after,
    }
}

/// 基準の世界。`prefix` と文を autocommit で確定させる。
fn oracle(label: &str, target: &Target) -> Vec<String> {
    let (core, _g) = setup(label, target.shape, true);
    for q in target.prefix.iter().chain([&target.stmt]) {
        auto_ok_as(&core, "alice", q);
    }
    first_value(&core, target);
    probes_auto(&core, target.shape)
}

/// 掃引し、基準の世界との一致・文言・テナント非依存を確かめる。
pub(crate) fn check(target: &Target) -> Sweep {
    let tag_name = format!("sql4197-{}-{}", target.shape.name, target.name);
    let a = sweep(&format!("{tag_name}-a"), target, true);
    assert_eq!(
        a.after,
        oracle(&format!("{tag_name}-o"), target),
        "{}",
        target.stmt
    );
    let (c, p) = (a.calibration.0 as usize, a.calibration.1 as usize);
    let (timeouts, rest) = a.messages.split_at(c);
    let (cancels, past) = rest.split_at(p);
    for m in timeouts.iter().chain(past) {
        assert!(m.contains("statement timeout"), "{}: {m}", target.stmt);
    }
    for m in cancels {
        assert!(m.contains("user request"), "{}: {m}", target.stmt);
    }
    for m in &a.messages {
        for tenant in TENANTS {
            assert!(!m.contains(tenant), "{}: {m}", target.stmt);
        }
    }
    // 他テナントの有無で alice の結果と文言の集合が変わらない。
    let b = sweep(&format!("{tag_name}-b"), target, false);
    let msgs = |v: &[String]| v.iter().cloned().collect::<BTreeSet<_>>();
    assert_eq!(msgs(&a.messages), msgs(&b.messages), "{}", target.stmt);
    let alice = |v: &[String]| {
        v.iter()
            .filter(|s| s.starts_with("alice"))
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(alice(&a.after), alice(&b.after), "{}", target.stmt);
    a
}

/// 較正（確認点・poll の総数）を絶対値で固定する。変更ログの強制有効時は記録ぶん確認点が増えるため下限で比べる。
pub(crate) fn pin(a: &Sweep, calibration: (u32, u32)) {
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
