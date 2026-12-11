//! データ変更 CTE（`WITH d AS (INSERT|UPDATE|DELETE ...) SELECT ...`）の副文のトリガが書いた表の遅延 FK を
//! Tx の終端で検査することの結合テスト（Issue #4232。TABLE-17・TABLE-45・SQL-63 のポインタ。設計記録:
//! `docs/design/explicit-transaction.md` の #4232 の実装記録）。
//!
//! 単独の INSERT・UPDATE・DELETE・MERGE の腕と同じく、データ変更 CTE の腕も `TriggerWrittenTablesScope` を張り、
//! トリガが書いた表を `mark_written` する。固定する観測は次のとおり。
//! - `DEFERRABLE INITIALLY DEFERRED`: 明示 Tx（DDL 済みを含む）では文が成功し、違反は COMMIT で `23503` になって
//!   Tx ごと巻き戻る。autocommit は 1 文が 1 Tx なので文の終わりに `23503`。
//! - `NOT DEFERRABLE`・`DEFERRABLE INITIALLY IMMEDIATE`: どの経路でも文末に `23503`（明示 Tx は `Failed`）。
//! - `SAVEPOINT` との組み合わせ: `ROLLBACK TO` で巻き戻した副文の書き込みは COMMIT の検査から外れ、残した
//!   違反は巻き戻しで見逃されない。副文の失敗は Tx を `Failed` にし、何も残さない。
//! - `SET CONSTRAINTS` は非対応のため `42601` のまま（fail-closed。`docs/design/foreign-key.md` の D14）。
//! - 3 テナント（alice・bob・carol）で、他テナントの表・親行・制約が検査にも応答にも現れない。
//!
//! 簡易クエリ（`execute_sql_in_session`・`execute_sql_in_txn`）と拡張クエリ（`execute_prepared_in_txn`）を、
//! autocommit・明示 Tx・DDL 済みの Tx の 3 経路で流す。

use engine::core::EngineCore;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};
use engine::sql::SqlOutcome;

use super::sql3737_txn_update_delete_triggers::{
    auto, auto_rows, ctx, ddl_session_for, ext, new_core, show, tx, tx_ok,
};

#[derive(Clone, Copy, Debug)]
enum Mode {
    Auto,
    AutoExt,
    Tx,
    TxExt,
    DdlTx,
    DdlTxExt,
}

const MODES: [Mode; 6] = [
    Mode::Auto,
    Mode::AutoExt,
    Mode::Tx,
    Mode::TxExt,
    Mode::DdlTx,
    Mode::DdlTxExt,
];

impl Mode {
    fn explicit(self) -> bool {
        matches!(self, Mode::Tx | Mode::TxExt | Mode::DdlTx | Mode::DdlTxExt)
    }
    fn extended(self) -> bool {
        matches!(self, Mode::AutoExt | Mode::TxExt | Mode::DdlTxExt)
    }
    fn ddl(self) -> bool {
        matches!(self, Mode::DdlTx | Mode::DdlTxExt)
    }
}

/// 子表 `dc`（`DEFERRABLE INITIALLY DEFERRED`）・`ic`（`NOT DEFERRABLE`）・`ii`（`DEFERRABLE INITIALLY IMMEDIATE`）。
/// トリガ関数 `w{dc,ic,ii}` がその子表へ親の無い行（pid = 99）を書く。
#[derive(Clone, Copy)]
enum Kind {
    Deferred,
    Immediate,
    InitImmediate,
}

impl Kind {
    fn table(self) -> &'static str {
        match self {
            Kind::Deferred => "dc",
            Kind::Immediate => "ic",
            Kind::InitImmediate => "ii",
        }
    }
}

/// DDL 済みの Tx に積む DDL（テナントごとの列名。公開表 `t` は全テナント共有のため重ならない名前にする）。
fn ddl_for(tenant: &str) -> String {
    format!("ALTER TABLE t ADD COLUMN extra_{tenant} TEXT")
}

/// 共有の公開表（親 `p`・子 `dc`・`ic`・`ii`・DDL 用の `t`）。行はテナントごとに分かれる。
fn shared(core: &EngineCore) {
    let mut s = ddl_session_for("alice");
    for q in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY)",
        "CREATE TABLE p (id BIGINT PRIMARY KEY, v TEXT)",
        "CREATE TABLE dc (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES p DEFERRABLE INITIALLY DEFERRED)",
        "CREATE TABLE ic (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES p)",
        "CREATE TABLE ii (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES p DEFERRABLE INITIALLY IMMEDIATE)",
    ] {
        auto(core, "alice", &mut s, q);
    }
}

/// テナントごとの世界（トリガは SCHEMA `s` 配下の表にだけ置ける。`s.tt` と関数・トリガは各テナントが持つ）。
/// `parent99` はそのテナントが親 `p` の行 99 を持つか。
fn world(core: &EngineCore, tenant: &str, parent99: bool, timing: &str) {
    let mut s = ddl_session_for(tenant);
    let mut stmts: Vec<String> = vec![
        "CREATE SCHEMA s".into(),
        "CREATE TABLE s.tt (id BIGINT PRIMARY KEY, body TEXT)".into(),
        "INSERT INTO p (id, v) VALUES (1, 'pv') USING OPERATION_ID 'p1'".into(),
        "INSERT INTO s.tt (id, body) VALUES (1, 'one') USING OPERATION_ID 'tt1'".into(),
        "INSERT INTO s.tt (id, body) VALUES (2, 'two') USING OPERATION_ID 'tt2'".into(),
    ];
    if parent99 {
        stmts.push("INSERT INTO p (id, v) VALUES (99, 'nine') USING OPERATION_ID 'p99'".into());
    }
    for k in ["dc", "ic", "ii"] {
        stmts.push(format!(
            "CREATE FUNCTION w{k}() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
             IF TG_OP = 'DELETE' THEN INSERT INTO {k} (id, pid) VALUES (OLD.id, 99); RETURN OLD; END IF; \
             INSERT INTO {k} (id, pid) VALUES (NEW.id, 99); RETURN NEW; END $$"
        ));
    }
    for q in stmts {
        auto(core, tenant, &mut s, &q);
    }
    for k in ["dc", "ic", "ii"] {
        for ev in ["INSERT", "UPDATE", "DELETE"] {
            auto(
                core,
                tenant,
                &mut s,
                &format!(
                    "CREATE TRIGGER g_{k}_{ev} {timing} {ev} ON s.tt FOR EACH ROW EXECUTE FUNCTION w{k}()"
                ),
            );
        }
    }
}

/// トリガを `kind` の子表へ書く関数に差し替える（既定の世界は 3 つとも発火するので、検査する種別の外は外す）。
fn only(core: &EngineCore, tenant: &str, kind: Kind) {
    let mut s = ddl_session_for(tenant);
    for k in ["dc", "ic", "ii"] {
        if k == kind.table() {
            continue;
        }
        for ev in ["INSERT", "UPDATE", "DELETE"] {
            auto(
                core,
                tenant,
                &mut s,
                &format!("DROP TRIGGER g_{k}_{ev} ON s.tt"),
            );
        }
    }
}

const FORMS: [(&str, &str); 3] = [
    (
        "insert",
        "WITH d AS (INSERT INTO s.tt (id, body) VALUES (5, 'n') RETURNING id) SELECT id FROM d",
    ),
    (
        "update",
        "WITH d AS (UPDATE s.tt SET body = 'u' WHERE id >= 1 AND id <= 1 RETURNING id) SELECT id FROM d",
    ),
    (
        "delete",
        "WITH d AS (DELETE FROM s.tt WHERE id >= 1 AND id <= 1 RETURNING id) SELECT id FROM d",
    ),
];

/// 1 文の観測。`stmt` は文の結果（`OK` か `ERR <SQLSTATE>: 文言`）、`commit` は明示 Tx の COMMIT の結果、
/// `in_tx` は明示 Tx の中で見える子表の行、`after_dc`・`after_tt` は終端後（autocommit）の子表・対象表の行。
#[derive(Debug, PartialEq)]
struct Obs {
    stmt: String,
    in_tx: Option<String>,
    commit: Option<String>,
    after_dc: String,
    after_tt: String,
}

fn code(r: &Result<SqlOutcome, engine::sql::allowlist::SqlSurfaceError>) -> String {
    match r {
        Ok(_) => "OK".to_string(),
        Err(_) => show(r),
    }
}

/// `tenant` で `sql`（データ変更 CTE）を `mode` の経路で 1 文流す。`fixup` があれば、文が成功した明示 Tx の
/// COMMIT の前に流す（親行の後追加）。
fn observe(
    core: &EngineCore,
    tenant: &str,
    mode: Mode,
    kind: Kind,
    sql: &str,
    fixup: Option<&str>,
) -> Obs {
    let mut s = ddl_session_for(tenant);
    let mut txn: SessionTransaction<'_> = core.new_session_transaction();
    let table = kind.table();
    let dc_sql = format!("SELECT id, pid FROM {table} ORDER BY id");
    let (stmt, in_tx, commit);
    if mode.explicit() {
        tx_ok(core, tenant, &mut s, &mut txn, "BEGIN");
        if mode.ddl() {
            tx_ok(core, tenant, &mut s, &mut txn, &ddl_for(tenant));
        }
        let r = if mode.extended() {
            ext(core, tenant, &mut s, &mut txn, sql)
        } else {
            tx(core, tenant, &mut s, &mut txn, sql)
        };
        stmt = code(&r);
        if r.is_ok() {
            let probe = tx(core, tenant, &mut s, &mut txn, &dc_sql);
            in_tx = Some(format!("{:?}", probe.map(|o| rows_of(&o))));
            if let Some(f) = fixup {
                tx_ok(core, tenant, &mut s, &mut txn, f);
            }
            let c = tx(core, tenant, &mut s, &mut txn, "COMMIT");
            commit = Some(code(&c));
            // COMMIT の失敗（遅延制約違反）も成功も、Tx は `Idle` へ戻る。
            assert_eq!(txn.status(), TransactionStatus::Idle, "{tenant} {mode:?}");
        } else {
            in_tx = None;
            commit = None;
            // 文末検査の失敗は Tx を `Failed` にする。ROLLBACK だけが受理される。
            assert_eq!(txn.status(), TransactionStatus::Failed, "{tenant} {mode:?}");
            tx_ok(core, tenant, &mut s, &mut txn, "ROLLBACK");
        }
    } else {
        let r = if mode.extended() {
            ext(core, tenant, &mut s, &mut txn, sql)
        } else {
            core.execute_sql_in_session(&ctx(tenant), &mut s, sql)
        };
        stmt = code(&r);
        in_tx = None;
        commit = None;
        assert_eq!(txn.status(), TransactionStatus::Idle, "{tenant} {mode:?}");
    }
    Obs {
        stmt,
        in_tx,
        commit,
        after_dc: auto_rows(core, tenant, &dc_sql),
        after_tt: auto_rows(core, tenant, "SELECT id, body FROM s.tt ORDER BY id"),
    }
}

fn rows_of(o: &SqlOutcome) -> String {
    match o {
        SqlOutcome::Query(q) => format!("{:?}", q.rows),
        other => format!("{other:?}"),
    }
}

/// `s.tt` の初期の行（`SELECT id, body FROM s.tt ORDER BY id` の応答の Debug 表現）。
const TT_BASE: &str = "[ResultRow { id: 0, score: 0.0, cells: [SignedInteger(1), Text(\"one\")] }, ResultRow { id: 0, score: 0.0, cells: [SignedInteger(2), Text(\"two\")] }]";

fn single(label: &str, timing: &str, kind: Kind) -> (EngineCore, impl Drop) {
    let (core, g) = new_core(&format!("sql4232-{label}"));
    shared(&core);
    world(&core, "alice", false, timing);
    only(&core, "alice", kind);
    (core, g)
}

/// 遅延 FK: 明示 Tx（DDL 済みを含む）は文が成功して COMMIT で `23503`、autocommit は文の終わりに `23503`。
/// どちらも対象表・子表に何も残らない。BEFORE・AFTER のトリガ × INSERT・UPDATE・DELETE 副文 × 6 経路。
#[test]
fn deferred_fk_written_by_a_dm_cte_trigger_is_checked_at_the_end_of_the_tx() {
    for timing in ["AFTER", "BEFORE"] {
        for (form, sql) in FORMS {
            for mode in MODES {
                let label = format!("def-{timing}-{form}-{mode:?}");
                let (core, _g) = single(&label, timing, Kind::Deferred);
                let obs = observe(&core, "alice", mode, Kind::Deferred, sql, None);
                let ctxt = format!("{label}: {obs:?}");
                if mode.explicit() {
                    assert_eq!(obs.stmt, "OK", "{ctxt}");
                    assert!(
                        obs.in_tx
                            .as_deref()
                            .is_some_and(|r| r.contains("SignedInteger(99)")),
                        "{ctxt}"
                    );
                    let c = obs.commit.as_deref().unwrap_or_default();
                    assert!(c.starts_with("23503"), "{ctxt}");
                } else {
                    assert!(obs.stmt.contains("23503"), "{ctxt}");
                    assert_eq!(obs.commit, None, "{ctxt}");
                }
                assert_eq!(obs.after_dc, "[]", "{ctxt}");
                assert_eq!(obs.after_tt, TT_BASE, "{ctxt}");
            }
        }
    }
}

/// 親行を同じ Tx の COMMIT 前に足せば、遅延 FK は COMMIT で満たされて確定する（遅延が実際に効いている証拠）。
#[test]
fn deferred_fk_is_satisfied_by_a_parent_added_before_commit() {
    for (form, sql) in FORMS {
        for mode in MODES.into_iter().filter(|m| m.explicit()) {
            let label = format!("fix-{form}-{mode:?}");
            let (core, _g) = single(&label, "AFTER", Kind::Deferred);
            let obs = observe(
                &core,
                "alice",
                mode,
                Kind::Deferred,
                sql,
                Some("INSERT INTO p (id, v) VALUES (99, 'late')"),
            );
            let ctxt = format!("{label}: {obs:?}");
            assert_eq!(obs.stmt, "OK", "{ctxt}");
            assert_eq!(obs.commit.as_deref(), Some("OK"), "{ctxt}");
            assert!(obs.after_dc.contains("SignedInteger(99)"), "{ctxt}");
        }
    }
}

/// 即時制約（`NOT DEFERRABLE`・`DEFERRABLE INITIALLY IMMEDIATE`）は従来どおり文末に `23503`。
/// 明示 Tx は `Failed` になり、ROLLBACK 後に何も残らない。
#[test]
fn immediate_fk_written_by_a_dm_cte_trigger_is_still_checked_at_the_end_of_the_statement() {
    for kind in [Kind::Immediate, Kind::InitImmediate] {
        for (form, sql) in FORMS {
            for mode in MODES {
                let label = format!("imm-{}-{form}-{mode:?}", kind.table());
                let (core, _g) = single(&label, "AFTER", kind);
                let obs = observe(&core, "alice", mode, kind, sql, None);
                let ctxt = format!("{label}: {obs:?}");
                assert!(obs.stmt.contains("23503"), "{ctxt}");
                assert_eq!(obs.commit, None, "{ctxt}");
                assert_eq!(obs.after_dc, "[]", "{ctxt}");
                assert_eq!(obs.after_tt, TT_BASE, "{ctxt}");
            }
        }
    }
}

/// `SET CONSTRAINTS` は非対応（`42601`）のままで、即時検査への切り替えも遅延への切り替えも黙って受理しない。
/// autocommit・明示 Tx のどちらでも同じ。
/// tracked: #4242
#[test]
fn set_constraints_stays_unsupported() {
    let (core, _g) = single("setc", "AFTER", Kind::Deferred);
    let mut s = ddl_session_for("alice");
    for q in [
        "SET CONSTRAINTS ALL IMMEDIATE",
        "SET CONSTRAINTS ALL DEFERRED",
    ] {
        let r = core.execute_sql_in_session(&ctx("alice"), &mut s, q);
        assert!(show(&r).starts_with("42601"), "{q}: {}", show(&r));
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        let r = tx(&core, "alice", &mut s, &mut txn, q);
        assert!(show(&r).starts_with("42601"), "{q}: {}", show(&r));
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    }
}

/// 3 テナント。親 `p` の行 99 を bob だけが持つ。同名の表・関数・トリガが並ぶ共有の世界で、alice の結果は alice だけの
/// 世界と一致し（bob の親行・子行で検査も一意性も変わらない）、bob・carol の状態は alice の失敗で変わらない。
/// bob は自分の親 99 で満たされて確定し、carol は alice と同じく拒否される。応答に他テナントの名前が出ない。
#[test]
fn three_tenants_never_see_each_others_rows_or_constraints() {
    for (form, sql) in FORMS {
        for mode in MODES {
            let label = format!("3t-{form}-{mode:?}");
            let (alone, _g1) = single(&format!("{label}-alone"), "AFTER", Kind::Deferred);
            let expected = observe(&alone, "alice", mode, Kind::Deferred, sql, None);

            let (core, _g2) = new_core(&format!("sql4232-{label}"));
            shared(&core);
            world(&core, "alice", false, "AFTER");
            world(&core, "bob", true, "AFTER");
            world(&core, "carol", false, "AFTER");
            for t in ["alice", "bob", "carol"] {
                only(&core, t, Kind::Deferred);
            }
            // bob が先に確定する（子表の同じ主キーを持つ行が bob の側にある状態で alice を流す）。
            let b = observe(&core, "bob", mode, Kind::Deferred, sql, None);
            assert!(!b.stmt.contains("23503"), "{label}: bob {b:?}");
            if mode.explicit() {
                assert_eq!(b.commit.as_deref(), Some("OK"), "{label}: bob");
            }
            assert!(
                b.after_dc.contains("SignedInteger(99)"),
                "{label}: bob {b:?}"
            );
            let a = observe(&core, "alice", mode, Kind::Deferred, sql, None);
            assert_eq!(a, expected, "{label}: alice");
            for needle in ["bob", "carol"] {
                assert!(!format!("{a:?}").contains(needle), "{label}");
            }
            let c = observe(&core, "carol", mode, Kind::Deferred, sql, None);
            assert_eq!(c.after_dc, "[]", "{label}: carol {c:?}");
            assert_eq!(c.after_tt, TT_BASE, "{label}: carol {c:?}");
            assert_eq!(c.commit.is_some(), mode.explicit(), "{label}: carol");
            assert_eq!(c.stmt == "OK", mode.explicit(), "{label}: carol {c:?}");
            // alice・carol は bob の確定の後も何も持たず、bob の行は alice の失敗で消えない。
            for t in ["alice", "carol"] {
                assert_eq!(
                    auto_rows(&core, t, "SELECT id FROM dc"),
                    "[]",
                    "{label}: {t}"
                );
            }
            assert!(
                auto_rows(&core, "bob", "SELECT id, pid FROM dc").contains("SignedInteger(99)"),
                "{label}"
            );
        }
    }
}

/// 明示 Tx（簡易・拡張）で `steps` を順に流す。`ext_cte` が真なら `WITH` で始まる文だけ拡張クエリで流す。
/// 各ステップの `code`（`OK` か `ERR`）を返し、最後の Tx の状態を添える。
fn run_steps(
    core: &EngineCore,
    extended: bool,
    steps: &[&str],
) -> (Vec<String>, TransactionStatus) {
    let mut s = ddl_session_for("alice");
    let mut txn: SessionTransaction<'_> = core.new_session_transaction();
    let mut out = Vec::new();
    for q in steps {
        let r = if extended && q.starts_with("WITH") {
            ext(core, "alice", &mut s, &mut txn, q)
        } else {
            tx(core, "alice", &mut s, &mut txn, q)
        };
        out.push(code(&r));
    }
    (out, txn.status())
}

const CTE5: &str =
    "WITH d AS (INSERT INTO s.tt (id, body) VALUES (5, 'n') RETURNING id) SELECT id FROM d";
const CTE6: &str =
    "WITH d AS (INSERT INTO s.tt (id, body) VALUES (6, 'm') RETURNING id) SELECT id FROM d";

fn assert_nothing_left(core: &EngineCore, ctxt: &str) {
    assert_eq!(
        auto_rows(core, "alice", "SELECT id, pid FROM dc"),
        "[]",
        "{ctxt}"
    );
    assert_eq!(
        auto_rows(core, "alice", "SELECT id, body FROM s.tt ORDER BY id"),
        TT_BASE,
        "{ctxt}"
    );
}

/// `SAVEPOINT` の後の副文の違反は `ROLLBACK TO` で消え、COMMIT は成功して何も残らない。
#[test]
fn savepoint_rollback_to_drops_the_deferred_fk_check_of_a_dm_cte() {
    for extended in [false, true] {
        let (core, _g) = single(&format!("sp-rb-{extended}"), "AFTER", Kind::Deferred);
        let (r, st) = run_steps(
            &core,
            extended,
            &["BEGIN", "SAVEPOINT sp", CTE5, "ROLLBACK TO sp", "COMMIT"],
        );
        assert!(r.iter().all(|c| c == "OK"), "{extended}: {r:?}");
        assert_eq!(st, TransactionStatus::Idle, "{extended}");
        assert_nothing_left(&core, &format!("{extended}"));
    }
}

/// 同じ形で `ROLLBACK TO` せずに COMMIT すると `23503` で Tx ごと巻き戻る。
#[test]
fn savepoint_without_rollback_to_fails_at_commit() {
    for extended in [false, true] {
        let (core, _g) = single(&format!("sp-keep-{extended}"), "AFTER", Kind::Deferred);
        let (r, st) = run_steps(&core, extended, &["BEGIN", "SAVEPOINT sp", CTE5, "COMMIT"]);
        assert_eq!(&r[..3], ["OK", "OK", "OK"], "{extended}: {r:?}");
        assert!(r[3].starts_with("23503"), "{extended}: {r:?}");
        assert_eq!(st, TransactionStatus::Idle, "{extended}");
        assert_nothing_left(&core, &format!("{extended}"));
    }
}

/// `SAVEPOINT` の前の違反を残したまま、後の副文を `ROLLBACK TO` で巻き戻しても、前の違反は COMMIT で `23503`
/// になる（巻き戻しで書き込みの記録が丸ごと消えて見逃されない）。
#[test]
fn savepoint_rollback_to_keeps_the_earlier_violation() {
    for extended in [false, true] {
        let (core, _g) = single(&format!("sp-earlier-{extended}"), "AFTER", Kind::Deferred);
        let (r, st) = run_steps(
            &core,
            extended,
            &[
                "BEGIN",
                CTE5,
                "SAVEPOINT sp",
                CTE6,
                "ROLLBACK TO sp",
                "COMMIT",
            ],
        );
        assert_eq!(&r[..5], ["OK", "OK", "OK", "OK", "OK"], "{extended}: {r:?}");
        assert!(r[5].starts_with("23503"), "{extended}: {r:?}");
        assert_eq!(st, TransactionStatus::Idle, "{extended}");
        assert_nothing_left(&core, &format!("{extended}"));
    }
}

/// 副文が 2 つで 2 つ目が失敗（主キー重複）する形は、Tx を `Failed` にし、ROLLBACK の後に何も残らない。
#[test]
fn second_substatement_failure_fails_the_tx_and_leaves_nothing() {
    let two = "WITH a AS (INSERT INTO s.tt (id, body) VALUES (5, 'n') RETURNING id), \
               b AS (INSERT INTO s.tt (id, body) VALUES (1, 'dup') RETURNING id) \
               SELECT id FROM a";
    for extended in [false, true] {
        let (core, _g) = single(&format!("two-{extended}"), "AFTER", Kind::Deferred);
        let mut s = ddl_session_for("alice");
        let mut txn: SessionTransaction<'_> = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        let r = if extended {
            ext(&core, "alice", &mut s, &mut txn, two)
        } else {
            tx(&core, "alice", &mut s, &mut txn, two)
        };
        assert!(r.is_err(), "{extended}: {}", show(&r));
        assert_eq!(txn.status(), TransactionStatus::Failed, "{extended}");
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
        assert_nothing_left(&core, &format!("{extended}"));
    }
}
