//! `sql4030_*` 共通の部品（Issue #4030。SQL-80・TABLE-27 のポインタ。設計記録: `docs/design/explicit-transaction.md`
//! 「#4030 の実装記録」）。SCHEMA 配下の索引・`DROP TABLE`・`ALTER TABLE` の中断の固定に使う、
//! 世界の組み立て・形の定義・probe・較正つきの掃引を持つ。

use std::cell::Cell;
use std::collections::BTreeSet;
use std::rc::Rc;
use std::time::Instant;

use engine::core::EngineCore;
use engine::interrupt::{
    install_fire_after_checks_counting_immediate, DeadlineScope, InterruptReason, InterruptScope,
    StatementDeadline,
};
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionLimits};
use engine::sql::SqlOutcome;

use crate::sql3737_common::rows_text;
use crate::sql3746_common::{shown, tx_as};
use crate::sql4029_common::{auto_as, auto_ok_as, ids_of, session_for, shown_tx, state};
use crate::temp_db::CleanupGuard;

/// 検査対象の形。`name` は識別子、`sql` は alice が流す DDL。
pub(crate) const FORMS: &[(&str, &str)] = &[
    ("create_index", "CREATE INDEX i2 ON s.t (body)"),
    ("create_unique_index", "CREATE UNIQUE INDEX u ON s.t (id)"),
    (
        "create_unique_index_dup",
        "CREATE UNIQUE INDEX ub ON s.t (body)",
    ),
    (
        "create_index_if_not_exists",
        "CREATE INDEX IF NOT EXISTS i ON s.t (body)",
    ),
    ("drop_index", "DROP INDEX s.i"),
    ("drop_index_if_exists", "DROP INDEX IF EXISTS s.nosuch"),
    ("drop_table", "DROP TABLE s.t"),
    ("drop_table_mixed", "DROP TABLE s.t, public.t2"),
    ("drop_table_cascade", "DROP TABLE s.q CASCADE"),
    ("drop_table_restrict", "DROP TABLE s.q RESTRICT"),
    ("drop_table_if_exists", "DROP TABLE IF EXISTS s.nosuch"),
    (
        "alter_add_column",
        "ALTER TABLE s.t ADD COLUMN c2 INTEGER DEFAULT 7",
    ),
    (
        "alter_add_column_not_null",
        "ALTER TABLE s.t ADD COLUMN c3 INTEGER NOT NULL DEFAULT 0",
    ),
    ("alter_drop_column", "ALTER TABLE s.t DROP COLUMN body"),
    (
        "alter_set_not_null",
        "ALTER TABLE s.t ALTER COLUMN body SET NOT NULL",
    ),
    (
        "alter_set_default",
        "ALTER TABLE s.t ALTER COLUMN body SET DEFAULT 'z'",
    ),
    (
        "alter_add_unique",
        "ALTER TABLE s.t ADD CONSTRAINT u1 UNIQUE (body)",
    ),
    (
        "alter_add_check",
        "ALTER TABLE s.t ADD CONSTRAINT k1 CHECK (id < 100)",
    ),
    (
        "alter_add_fk",
        "ALTER TABLE s.c ADD CONSTRAINT f FOREIGN KEY (pid) REFERENCES s.p (id)",
    ),
    (
        "alter_multi",
        "ALTER TABLE s.t ADD COLUMN m1 INTEGER, ADD COLUMN m2 TEXT DEFAULT 'q'",
    ),
    (
        "alter_add_column_if_not_exists",
        "ALTER TABLE s.t ADD COLUMN IF NOT EXISTS body TEXT",
    ),
];

/// 形の SQL を名前で引く。
pub(crate) fn form(name: &str) -> &'static str {
    FORMS
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, q)| *q)
        .expect("form")
}

/// 変更ログの強制有効時（`FANDHE_CHANGE_LOG_ORACLE` 設定時）は、`DROP TABLE` の確認点の総数が増えて絶対値が通常ビルドと一致しない。
pub(crate) fn change_log_forced() -> bool {
    std::env::var_os("FANDHE_CHANGE_LOG_ORACLE").is_some()
}

/// 世界。alice は `s.t`（id 1..4・索引 `i`）・`s.p`・`s.c`（子）・`public.t2`・`public.t`。`others` なら bob・carol も同名の表を別の行で持つ。
/// alice の行は `USING OPERATION_ID` 付きで投入する（台帳の検査用）。
pub(crate) fn world(label: &str, others: bool) -> (EngineCore, CleanupGuard) {
    let (core, g) = crate::sql4029_common::world(label, others);
    // 掃引は 1 Tx で多数の文を流すため、文数・時間の上限を外す。
    let core = core.with_transaction_limits(TransactionLimits {
        max_duration: std::time::Duration::from_secs(300),
        max_statements: u32::MAX,
    });
    for q in [
        "CREATE TABLE s.p (id BIGINT PRIMARY KEY)",
        "CREATE TABLE s.c (id BIGINT PRIMARY KEY, pid BIGINT)",
        "INSERT INTO s.p (id) VALUES (1) USING OPERATION_ID 'p1'",
        "INSERT INTO s.c (id, pid) VALUES (1, 1) USING OPERATION_ID 'c1'",
        "INSERT INTO s.t (id, body) VALUES (4, 'b4') USING OPERATION_ID 'w1'",
        "CREATE TABLE public.t2 (id BIGINT PRIMARY KEY)",
        // CASCADE・RESTRICT の形の対象。子 `s.k` が親 `s.q` を外部キーで参照する（依存制約の削除・依存先ありの拒否の観測用）。
        "CREATE TABLE s.q (id BIGINT PRIMARY KEY)",
        "CREATE TABLE s.k (id BIGINT PRIMARY KEY, qid BIGINT REFERENCES s.q (id))",
        "INSERT INTO s.q (id) VALUES (1) USING OPERATION_ID 'q1'",
        "INSERT INTO s.k (id, qid) VALUES (1, 1) USING OPERATION_ID 'k1'",
    ] {
        auto_ok_as(&core, "alice", q);
    }
    if others {
        for tenant in ["bob", "carol"] {
            for q in [
                "CREATE TABLE s.p (id BIGINT PRIMARY KEY)",
                "CREATE TABLE s.c (id BIGINT PRIMARY KEY, pid BIGINT)",
                "INSERT INTO s.p (id) VALUES (7)",
            ] {
                auto_ok_as(&core, tenant, q);
            }
        }
    }
    (core, g)
}

/// Tx の中の読み取りの断面（DDL を含まない）。行・件数・制約・索引の効き・台帳を、入れ子の SAVEPOINT の中の書き込みの応答で調べ、巻き戻す。
pub(crate) fn probes<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
) -> Vec<String> {
    let mut out = Vec::new();
    for q in [
        "SELECT * FROM s.t ORDER BY id",
        "SELECT count(*) FROM s.t",
        "SELECT * FROM s.p ORDER BY id",
        "SELECT * FROM s.c ORDER BY id",
        "SELECT * FROM s.q ORDER BY id",
        "SELECT * FROM s.k ORDER BY id",
        "SELECT id FROM s.t WHERE body = 'b1'",
    ] {
        out.push(fire(core, s, t, q));
    }
    tx_as(core, "alice", s, t, "SAVEPOINT q").expect("savepoint q");
    for q in [
        "INSERT INTO s.t (id, body) VALUES (50, 'b1')",
        "INSERT INTO s.t (id, body) VALUES (51, NULL)",
        "INSERT INTO s.t (id, body) VALUES (200, 'x')",
        "INSERT INTO s.c (id, pid) VALUES (9, 999)",
        "INSERT INTO s.k (id, qid) VALUES (9, 999)",
        "DELETE FROM s.q WHERE id = 1",
        "INSERT INTO s.t (id, body) VALUES (4, 'b4') USING OPERATION_ID 'w1'",
    ] {
        out.push(fire(core, s, t, q));
        tx_as(core, "alice", s, t, "ROLLBACK TO q").expect("rollback to q");
    }
    tx_as(core, "alice", s, t, "RELEASE q").expect("release q");
    out
}

/// 1 文を流して Tx の状態つきの簡約表示を返す。
pub(crate) fn fire<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    sql: &str,
) -> String {
    let r = tx_as(core, "alice", s, t, sql);
    shown_tx(&r, t)
}

/// 中断の掃引の観測。
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Sweep {
    /// 較正 `(確認点の総数, poll の総数)`。
    pub(crate) calibration: (u32, u32),
    /// 中断なしで流したときの応答。
    pub(crate) applied: String,
    /// 各位置の応答。
    pub(crate) rows: Vec<String>,
}

impl Sweep {
    /// 応答の種類（位置の番号を除く。重複なし）。
    pub(crate) fn kinds(&self) -> BTreeSet<String> {
        self.rows
            .iter()
            .map(|r| r.split_once(": ").map_or(r.clone(), |(_, o)| o.to_string()))
            .collect()
    }
}

/// 中断した文の後始末。`57014`・`Failed` を確かめ、`ROLLBACK TO sp` で復帰して probe が baseline と一致し、同じ文の再送が
/// 中断なしの応答と一致することを確かめて、もう一度戻す。
fn recover<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    (sql, baseline, applied): (&str, &[String], &str),
    what: &str,
    r: &str,
) {
    assert!(r.starts_with("57014"), "{what}: {r}");
    assert!(r.ends_with("[Failed]"), "{what}: {r}");
    tx_as(core, "alice", s, t, "ROLLBACK TO sp").expect("rollback to sp");
    assert_eq!(format!("{:?}", t.status()), "InTransaction", "{what}");
    assert_eq!(probes(core, s, t), baseline, "{what}: partial application");
    assert_eq!(fire(core, s, t, sql), applied, "{what}: resend");
    tx_as(core, "alice", s, t, "ROLLBACK TO sp").expect("rollback to sp");
    assert_eq!(
        probes(core, s, t),
        baseline,
        "{what}: after resend rollback"
    );
}

/// `state` が見ない対象の断面（`s.p`・`s.c`・`public.t2` の存在と行、外部キー・CHECK・既定値の効き）。世界を変えるため `state` の後に呼ぶ。
fn extra_state(core: &EngineCore, tenant: &str) -> String {
    let mut out = format!(
        "s.p={:?} s.c={:?} s.q={:?} s.k={:?} public.t2={:?}",
        ids_of(core, tenant, "s.p"),
        ids_of(core, tenant, "s.c"),
        ids_of(core, tenant, "s.q"),
        ids_of(core, tenant, "s.k"),
        ids_of(core, tenant, "public.t2")
    );
    for probe in [
        "INSERT INTO s.c (id, pid) VALUES (9, 999)",
        "INSERT INTO s.k (id, qid) VALUES (9, 999)",
        "DELETE FROM s.q WHERE id = 1",
        "INSERT INTO s.t (id, body) VALUES (200, 'x')",
        "INSERT INTO s.t (id) VALUES (9001)",
        "SELECT * FROM s.t ORDER BY id",
    ] {
        let r = auto_as(core, tenant, probe);
        // SELECT は全列の値を落とさず返す（追加列・既定値の既存行と省略挿入行への適用を観測値の差にするため）。
        let text = match &r {
            Ok(SqlOutcome::Query(q)) => format!("rows[{}]", rows_text(q)),
            other => shown(other),
        };
        out.push_str(&format!(" | {text}"));
    }
    out
}

/// 確定後の断面（応答の SQLSTATE、alice と他テナントの状態）。
fn committed(core: &EngineCore, others: bool, code: String) -> Vec<String> {
    let mut v = vec![code];
    let tenants: &[&str] = if others {
        &["alice", "bob", "carol"]
    } else {
        &["alice"]
    };
    for t in tenants {
        v.push(state(core, t));
        v.push(extra_state(core, t));
    }
    v
}

/// 同じ世界の組み立てで `sql` を autocommit で流したオラクルの確定後の断面。
fn oracle(label: &str, sql: &str, others: bool) -> Vec<String> {
    let (core, _g) = world(label, others);
    let code = match auto_as(&core, "alice", sql) {
        Ok(_) => "ok".to_string(),
        Err(e) => e.wire_code().to_string(),
    };
    committed(&core, others, code)
}

/// 明示 Tx を開始する。`ddl_first` が偽なら、先に `CREATE TABLE s.t9` を同じ Tx に積んでおく変種。
fn begin<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    ddl_first: bool,
) -> SessionTransaction<'a> {
    let mut t = core.new_session_transaction();
    tx_as(core, "alice", s, &mut t, "BEGIN").expect("begin");
    if !ddl_first {
        tx_as(
            core,
            "alice",
            s,
            &mut t,
            "CREATE TABLE s.t9 (id BIGINT PRIMARY KEY)",
        )
        .expect("prior ddl");
    }
    t
}

/// 形 `sql` の掃引。確認点の発火位置 n・poll の n 回目・過ぎた期限のすべてで、`57014`・`Failed`・部分適用なし・`ROLLBACK TO` での
/// 復帰と同じ文の再送の一致を確かめる。終端は COMMIT して、同じ DDL を autocommit で流したオラクルの世界と一致することを確かめる。
pub(crate) fn sweep(label: &str, sql: &str, ddl_first: bool, others: bool) -> Sweep {
    let (core, _g) = world(label, others);
    let mut s = session_for("alice");
    let mut t = begin(&core, &mut s, ddl_first);
    tx_as(&core, "alice", &mut s, &mut t, "SAVEPOINT sp").expect("savepoint");
    let baseline = probes(&core, &mut s, &mut t);

    // 較正: n を上げ、中断以外の応答が初めて返る n を確認点の総数とする（`checks_seen` は入れ子の期限の走査で戻るため使わない）。
    let mut rows = Vec::new();
    let mut checks = 0u32;
    let applied = loop {
        assert!(checks < 5000, "{label}: never completed");
        let r = {
            let _g = install_fire_after_checks_counting_immediate(checks);
            fire(&core, &mut s, &mut t, sql)
        };
        tx_as(&core, "alice", &mut s, &mut t, "ROLLBACK TO sp").expect("rollback");
        if r.starts_with("57014") {
            rows.push(format!("check {checks}: {r}"));
            checks += 1;
        } else {
            break r;
        }
    };
    assert_eq!(
        probes(&core, &mut s, &mut t),
        baseline,
        "{label}: calibration rollback"
    );
    for n in 0..checks {
        let r = {
            let _g = install_fire_after_checks_counting_immediate(n);
            fire(&core, &mut s, &mut t, sql)
        };
        recover(
            &core,
            &mut s,
            &mut t,
            (sql, &baseline, &applied),
            &format!("check {n}"),
            &r,
        );
    }
    // poll の総数。
    let polls = Rc::new(Cell::new(0u32));
    {
        let c = polls.clone();
        let _p = InterruptScope::install(Box::new(move || {
            c.set(c.get() + 1);
            None
        }));
        assert_eq!(
            fire(&core, &mut s, &mut t, sql),
            applied,
            "{label}: poll run"
        );
    }
    tx_as(&core, "alice", &mut s, &mut t, "ROLLBACK TO sp").expect("rollback");
    for fire_at in 1..=polls.get() {
        let seen = Rc::new(Cell::new(0u32));
        let c = seen.clone();
        let r = {
            let _g = InterruptScope::install(Box::new(move || {
                c.set(c.get() + 1);
                (c.get() == fire_at).then_some(InterruptReason::UserCancel)
            }));
            fire(&core, &mut s, &mut t, sql)
        };
        rows.push(format!("poll {fire_at}: {r}"));
        recover(
            &core,
            &mut s,
            &mut t,
            (sql, &baseline, &applied),
            &format!("poll {fire_at}"),
            &r,
        );
    }
    // 期限切れ（すでに過ぎた期限）。
    let r = {
        let _g = DeadlineScope::install(StatementDeadline::at(Instant::now()));
        fire(&core, &mut s, &mut t, sql)
    };
    rows.push(format!("deadline: {r}"));
    if checks == 0 && polls.get() == 0 {
        assert_eq!(
            r, applied,
            "{label}: no check site, deadline is not observed"
        );
        tx_as(&core, "alice", &mut s, &mut t, "ROLLBACK TO sp").expect("rollback");
    } else {
        recover(
            &core,
            &mut s,
            &mut t,
            (sql, &baseline, &applied),
            "deadline",
            &r,
        );
    }
    // 終端: 中断なしで流して COMMIT し、確定後の世界が autocommit のオラクルと一致する。
    assert_eq!(fire(&core, &mut s, &mut t, sql), applied);
    let code = match applied.split(':').next() {
        Some(c) if c.len() == 5 && c.chars().all(|ch| ch.is_ascii_alphanumeric()) => c.to_string(),
        _ => "ok".to_string(),
    };
    // 拒否された形（RESTRICT の依存先あり等）は Tx が Failed なので、COMMIT ではなく ROLLBACK で閉じて writer を手放す。
    let end = if code == "ok" { "COMMIT" } else { "ROLLBACK" };
    let _ = tx_as(&core, "alice", &mut s, &mut t, end);
    assert_eq!(
        committed(&core, others, code),
        oracle(&format!("{label}-o"), sql, others),
        "{label}: committed world vs autocommit oracle"
    );
    Sweep {
        calibration: (checks, polls.get()),
        applied,
        rows,
    }
}
