//! `dropped` の Tx（表・索引・ビューを DROP した明示 Tx。SQL-80 のポインタ。Issue #4046。親 #3694）の拡張クエリ
//! （Parse／Bind／Execute）の `COPY ... FROM STDIN`・`COPY ... TO STDOUT` が、簡易クエリ（#3773・#3774）と同じ範囲で
//! 受理されることの結合テスト。設計記録: `docs/design/explicit-transaction.md`「#4046 の実装記録」。
//!
//! 呼び出し順は wire-server の `COPY` 委譲経路と同じ（`sql3723_txn_extended_copy` の部品を再利用する）。同じ DDL を
//! autocommit で先に確定させた世界（DDL を積まない Tx）をオラクルとし、簡易クエリ・拡張クエリ（DDL の前に Parse した文と
//! 後に Parse した文）の結果・Tx の状態・終端後の確定済みの状態が一致することを確かめる。`removed`・SCHEMA の DDL・
//! guarded の DDL と重なった Tx は固定文言の `0A000` のまま残る。

use std::sync::Arc;

use engine::core::{CopyPlan, EngineCore, PreparedSql};
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};

use crate::sql3723_txn_extended_copy::{begin_extended, bind_copy, finish_from, rebind};
use crate::sql3737_common::{probe_auto, rows_text, Ddl};
use crate::sql3737_txn_update_delete_triggers::{
    auto, ctx, ddl_session, ddl_session_for, new_core, tx_ok, SETUP,
};

const RECINS: &str = "CREATE FUNCTION recins() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, NULL, NEW.v); RETURN NEW; END $$";
const BUMP: &str = "CREATE FUNCTION bump() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.v := NEW.v + 100; RETURN NEW; END $$";

const DROP_PREP: [&str; 4] = [
    "CREATE TABLE dx (k INTEGER)",
    "CREATE TABLE dw (k INTEGER)",
    "CREATE INDEX dix ON dx (k)",
    "CREATE VIEW dv AS SELECT k FROM dw",
];
const DROPS: [&str; 3] = ["DROP TABLE dx", "DROP INDEX dix", "DROP VIEW dv"];

const PROBES: [&str; 3] = [
    "SELECT tg, op, o, n FROM audit ORDER BY o, n, tg, op",
    "SELECT id, v, w FROM s.t ORDER BY id",
    "SELECT id FROM s.chi ORDER BY id",
];

/// 固定文言の末尾（`removed`・guarded は `after DDL`、SCHEMA の DDL は `after SCHEMA DDL` で始まる）。
const REJECT_TAIL: &str = "inside a transaction block yet";

/// 文の実行形態。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Mode {
    Simple,
    /// DDL の後に Parse・Bind・Execute する拡張クエリ。
    Ext,
    /// DDL の前に Parse し、DDL の後に Bind・Execute する拡張クエリ（`Ddl::InTx` のときだけ区別する）。
    ExtParseFirst,
}

/// `COPY` を 1 本流して簡約表示にする。`stmt_and_data` は 1 行目が文、2 行目以降が `CopyData` の本文。
/// 失敗は wire と同じく Tx を `Failed` へ倒す。
pub(crate) fn run_copy<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    mode: Mode,
    parsed_first: Option<&Arc<PreparedSql>>,
    stmt_and_data: &str,
) -> String {
    let (stmt, data) = stmt_and_data
        .split_once('\n')
        .unwrap_or((stmt_and_data, ""));
    let policy = ctx("alice");
    let r = (|| -> Result<String, SqlSurfaceError> {
        let plan = match mode {
            Mode::Simple => core.begin_copy_in_txn(&policy, session, txn, stmt)?,
            Mode::Ext | Mode::ExtParseFirst => {
                let portal = match parsed_first {
                    Some(p) => rebind(core, session, txn, p)?,
                    None => bind_copy(core, session, txn, stmt)?,
                };
                begin_extended(core, "alice", session, txn, &portal, stmt, Some(&portal.0))?
            }
        };
        match plan {
            CopyPlan::From(_) => finish_from(core, "alice", session, txn, plan, data.as_bytes())
                .map(|n| format!("COPY {n}")),
            CopyPlan::To(format, result, options) => Ok(format!(
                "COPY {} {format:?} {options:?} [{}]",
                result.rows.len(),
                rows_text(&result)
            )),
        }
    })();
    match r {
        Ok(shown) => shown,
        Err(e) => {
            txn.fail();
            format!("{}: {e}", e.wire_code())
        }
    }
}

fn probe_in_tx<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> String {
    match core.execute_sql_in_txn(&ctx("alice"), session, txn, sql) {
        Ok(engine::sql::SqlOutcome::Query(q)) => rows_text(&q),
        other => format!("probe failed: {other:?}"),
    }
}

/// 世界を組み、DDL（`ddls`）を積む／先に確定させた状態で `copies` を順に流す。観測は各文の表示（Tx の状態つき）・
/// Tx 内の probe・終端後の autocommit の probe。
fn observe(
    label: &str,
    mode: Mode,
    ddl: Ddl,
    extra: &[&str],
    ddls: &[&str],
    copies: &[&str],
    end: &str,
) -> Vec<String> {
    let (core, _g) = new_core(&format!("sql4046-{label}-{mode:?}-{ddl:?}-{end}"));
    let mut session = ddl_session();
    for q in SETUP.iter().chain(DROP_PREP.iter()).chain(extra.iter()) {
        auto(&core, "alice", &mut session, q);
    }
    if ddl == Ddl::Committed {
        for q in ddls {
            auto(&core, "alice", &mut session, q);
        }
    }
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    // DDL の前に Parse する形（Bind は DDL の後）。
    let pre: Vec<Option<Arc<PreparedSql>>> = if mode == Mode::ExtParseFirst && ddl == Ddl::InTx {
        copies
            .iter()
            .map(|c| {
                let stmt = c.split_once('\n').map_or(*c, |(s, _)| s);
                Some(Arc::new(
                    core.parse_sql_prepared_with_declared_in_txn(&session, &txn, stmt, &[])
                        .expect("parse before ddl"),
                ))
            })
            .collect()
    } else {
        copies.iter().map(|_| None).collect()
    };
    if ddl == Ddl::InTx {
        for q in ddls {
            tx_ok(&core, "alice", &mut session, &mut txn, q);
        }
    }
    let mut out = Vec::new();
    for (c, p) in copies.iter().zip(pre.iter()) {
        let shown = run_copy(&core, &mut session, &mut txn, mode, p.as_ref(), c);
        out.push(format!("{shown} [{:?}]", txn.status()));
    }
    if txn.status() != TransactionStatus::Failed {
        for q in PROBES {
            out.push(probe_in_tx(&core, &mut session, &mut txn, q));
        }
    }
    let end = if txn.status() == TransactionStatus::Failed {
        "ROLLBACK"
    } else {
        end
    };
    tx_ok(&core, "alice", &mut session, &mut txn, end);
    for q in PROBES {
        out.push(probe_auto(&core, "alice", q));
    }
    out
}

/// オラクル（DDL を先に確定した簡易クエリ）と、DDL を積んだ簡易・拡張（DDL の前後に Parse）の各世界の観測が一致する。
/// オラクルの観測を返す。
fn assert_all_agree(
    label: &str,
    extra: &[&str],
    ddls: &[&str],
    copies: &[&str],
    end: &str,
) -> Vec<String> {
    let want = observe(
        label,
        Mode::Simple,
        Ddl::Committed,
        extra,
        ddls,
        copies,
        end,
    );
    for mode in [Mode::Simple, Mode::Ext, Mode::ExtParseFirst] {
        let got = observe(label, mode, Ddl::InTx, extra, ddls, copies, end);
        assert_eq!(
            got, want,
            "{label} {mode:?} end={end}: dropped Tx vs oracle"
        );
    }
    // 拡張クエリのオラクル（DDL を先に確定した世界の拡張クエリ）とも一致する。
    let ext_oracle = observe(label, Mode::Ext, Ddl::Committed, extra, ddls, copies, end);
    assert_eq!(ext_oracle, want, "{label} end={end}: extended oracle");
    want
}

const FROM_SQL: &str =
    "COPY s.t (id, v, w) FROM STDIN USING OPERATION_ID 'e4046'\n10\t7\t70\n11\t8\t80\n";

/// 3 種の DROP × 方向と形 × DDL の前後の Parse × COMMIT・ROLLBACK。オラクルと一致し、件数も絶対値で固定する。
#[test]
fn extended_copy_matches_oracle_after_each_drop() {
    let forms: [(&str, &str); 7] = [
        (FROM_SQL, "COPY 2"),
        ("COPY s.t FROM STDIN\n12\t1\t1\n", "COPY 1"),
        ("COPY s.t TO STDOUT", "COPY 3 "),
        ("COPY s.t (id, v) TO STDOUT", "COPY 3 "),
        ("COPY s.t TO STDOUT WITH (FORMAT csv, HEADER)", "COPY 3 "),
        (
            "COPY (SELECT id, v FROM s.t WHERE v > 1) TO STDOUT",
            "COPY 2 ",
        ),
        ("COPY (SELECT count(*) FROM s.t) TO STDOUT", "COPY 1 "),
    ];
    for (i, drop) in DROPS.iter().enumerate() {
        for (j, (sql, want)) in forms.iter().enumerate() {
            for end in ["COMMIT", "ROLLBACK"] {
                let got = assert_all_agree(&format!("m{i}{j}"), &[], &[drop], &[sql], end);
                assert!(
                    got[0].starts_with(want) && got[0].ends_with("[InTransaction]"),
                    "{drop} {sql}: {got:?}"
                );
            }
        }
    }
    // COMMIT の後は自テナントの行が確定する（FROM の絶対値）。
    let got = assert_all_agree("abs", &[], &["DROP TABLE dx"], &[FROM_SQL], "COMMIT");
    assert_eq!(got[5], "1,1,10;2,2,20;3,3,30;10,7,70;11,8,80", "{got:?}");
    let got = assert_all_agree("abs-rb", &[], &["DROP TABLE dx"], &[FROM_SQL], "ROLLBACK");
    assert_eq!(got[5], "1,1,10;2,2,20;3,3,30", "{got:?}");
}

/// 消した表・ビューへの `COPY` は、オラクルと同じ `42P01`（別の表へ化けず、行・台帳は残らない）。
#[test]
fn extended_copy_naming_the_dropped_relation_is_42p01_like_the_oracle() {
    for (drop, stmt) in [
        ("DROP TABLE dx", "COPY dx (k) FROM STDIN\n1\n"),
        ("DROP TABLE dx", "COPY dx TO STDOUT"),
    ] {
        let got = assert_all_agree("gone", &[], &[drop], &[stmt], "ROLLBACK");
        assert!(got[0].starts_with("42P01"), "{stmt}: {got:?}");
        assert!(got[0].ends_with("[Failed]"), "{stmt}: {got:?}");
    }
}

/// `search_path = public, s` で `public.t` を DROP した後の `COPY t` は、オラクルと同じく後順位の `s.t` へ解決する
/// （DDL の前に Parse した文も、Bind の再解決は重ね見を読む。確定済みカタログの消えた `public.t` へは落ちない）。
#[test]
fn extended_copy_resolves_through_the_search_path_like_the_oracle() {
    let extra = [
        "CREATE TABLE t (id BIGINT PRIMARY KEY, v INTEGER, w INTEGER)",
        "SET search_path = public, s",
    ];
    let got = assert_all_agree(
        "sp",
        &extra,
        &["DROP TABLE t"],
        &[
            "COPY t (id, v, w) FROM STDIN\n91\t9\t9\n",
            "COPY t TO STDOUT",
        ],
        "COMMIT",
    );
    assert!(got[0].starts_with("COPY 1"), "{got:?}");
    assert!(got[1].starts_with("COPY 4 "), "{got:?}");
    assert_eq!(got[3], "1,1,10;2,2,20;3,3,30;91,9,9", "{got:?}");
}

/// BEFORE・AFTER × ROW・STATEMENT のトリガのある表への `COPY FROM`: 発火結果・audit・NEW の書き換えがオラクルと一致する。
#[test]
fn extended_copy_fires_triggers_like_the_oracle() {
    let trigs = [
        "CREATE TRIGGER b_r BEFORE INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION recins()",
        "CREATE TRIGGER a_r AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION recins()",
        "CREATE TRIGGER b_s BEFORE INSERT ON s.t FOR EACH STATEMENT EXECUTE FUNCTION recs()",
        "CREATE TRIGGER a_s AFTER INSERT ON s.t FOR EACH STATEMENT EXECUTE FUNCTION recs()",
    ];
    for (i, drop) in DROPS.iter().enumerate() {
        for (j, trg) in trigs.iter().enumerate() {
            let extra = [RECINS, BUMP, *trg];
            let got = assert_all_agree(
                &format!("trg{i}{j}"),
                &extra,
                &[drop],
                &[FROM_SQL],
                "COMMIT",
            );
            assert!(got[0].starts_with("COPY 2"), "{got:?}");
            assert!(got[5].contains("10,7,70"), "{got:?}");
            assert!(!got[1].is_empty(), "trigger must have fired: {got:?}");
        }
    }
    let extra = [
        RECINS,
        BUMP,
        "CREATE TRIGGER bmp BEFORE INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION bump()",
    ];
    let got = assert_all_agree("bump", &extra, &["DROP TABLE dx"], &[FROM_SQL], "COMMIT");
    assert!(
        got[5].contains("10,107,70") && got[5].contains("11,108,80"),
        "{got:?}"
    );
}

/// 巻き戻しの 2 形（COMMIT・ROLLBACK は上で固定済み）。SAVEPOINT を DDL の前・後に置いた `ROLLBACK TO` の後、同じ文を
/// Parse・Bind し直して流し、行と台帳（同じ operation_id の再送）が簡易クエリと一致する。
#[test]
fn rollback_to_savepoint_forms_match_the_simple_query() {
    for before_ddl in [true, false] {
        let mut seen = Vec::new();
        for ext in [false, true] {
            let (core, _g) = new_core(&format!("sql4046-rb-{before_ddl}-{ext}"));
            let mut s = ddl_session();
            for q in SETUP.iter().chain(DROP_PREP.iter()) {
                auto(&core, "alice", &mut s, q);
            }
            let mode = if ext { Mode::Ext } else { Mode::Simple };
            let mut txn = core.new_session_transaction();
            let mut out = Vec::new();
            tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            if before_ddl {
                tx_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT a");
            }
            tx_ok(&core, "alice", &mut s, &mut txn, "DROP TABLE dx");
            if !before_ddl {
                tx_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT a");
            }
            out.push(run_copy(&core, &mut s, &mut txn, mode, None, FROM_SQL));
            tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO a");
            out.push(format!("{:?}", txn.status()));
            out.push(probe_in_tx(&core, &mut s, &mut txn, PROBES[1]));
            out.push(run_copy(&core, &mut s, &mut txn, mode, None, FROM_SQL));
            tx_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
            out.push(probe_auto(&core, "alice", PROBES[1]));
            // 確定後の再送は台帳が効いて行が増えない。
            let mut again = core.new_session_transaction();
            tx_ok(&core, "alice", &mut s, &mut again, "BEGIN");
            out.push(run_copy(&core, &mut s, &mut again, mode, None, FROM_SQL));
            tx_ok(&core, "alice", &mut s, &mut again, "ROLLBACK");
            out.push(probe_auto(&core, "alice", PROBES[1]));
            seen.push(out);
        }
        assert_eq!(seen[0], seen[1], "before_ddl={before_ddl}");
        assert!(seen[1][0].starts_with("COPY 2"), "{:?}", seen[1]);
        assert_eq!(seen[1][1], "InTransaction");
        assert_eq!(seen[1][2], "1,1,10;2,2,20;3,3,30", "{:?}", seen[1]);
        assert_eq!(seen[1][4], "1,1,10;2,2,20;3,3,30;10,7,70;11,8,80");
    }
}

/// 失敗した `COPY`（一意制約違反・消えた表）の後は Tx が `Failed` で、行・台帳・audit が残らない。`ROLLBACK TO` で復帰して
/// 同じ operation_id の文が通る。
#[test]
fn failed_extended_copy_leaves_nothing_and_recovers() {
    let (core, _g) = new_core("sql4046-fail");
    let mut s = ddl_session();
    for q in SETUP.iter().chain(DROP_PREP.iter()).chain([RECINS].iter()) {
        auto(&core, "alice", &mut s, q);
    }
    auto(
        &core,
        "alice",
        &mut s,
        "CREATE TRIGGER a_r AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION recins()",
    );
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    tx_ok(&core, "alice", &mut s, &mut txn, "DROP TABLE dx");
    tx_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT a");
    let dup = "COPY s.t (id, v, w) FROM STDIN USING OPERATION_ID 'f4046'\n20\t1\t1\n1\t2\t2\n";
    let r = run_copy(&core, &mut s, &mut txn, Mode::Ext, None, dup);
    assert!(r.starts_with("23505"), "{r}");
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO a");
    assert_eq!(txn.status(), TransactionStatus::InTransaction);
    let ok = "COPY s.t (id, v, w) FROM STDIN USING OPERATION_ID 'f4046'\n20\t1\t1\n";
    assert_eq!(
        run_copy(&core, &mut s, &mut txn, Mode::Ext, None, ok),
        "COPY 1"
    );
    tx_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    assert_eq!(
        probe_auto(&core, "alice", PROBES[1]),
        "1,1,10;2,2,20;3,3,30;20,1,1"
    );
    assert_eq!(probe_auto(&core, "alice", "SELECT tg FROM audit"), "a_r");
    // 消えた表の COPY も Failed にして何も残さない。
    auto(&core, "alice", &mut s, "CREATE TABLE dq (k INTEGER)");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    tx_ok(&core, "alice", &mut s, &mut txn, "DROP TABLE dq");
    let gone = run_copy(
        &core,
        &mut s,
        &mut txn,
        Mode::Ext,
        None,
        "COPY dq (k) FROM STDIN\n1\n",
    );
    assert!(gone.starts_with("42P01"), "{gone}");
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
}

/// `dropped` と重なっても、`removed`・SCHEMA の削除の DDL の Tx の拡張クエリの `COPY` は固定文言の `0A000` のまま。
/// guarded の DDL との混在は受理する（Issue #4345）。
// tracked: #4335
// intentional: docs/design/explicit-transaction.md
#[test]
fn overlapping_removed_schema_and_guarded_ddl_stay_rejected() {
    let cases: [(&str, &[&str]); 2] = [
        (
            "removed",
            &[
                "DROP TABLE dx",
                "ALTER TABLE sq RENAME TO sq_rn ;; ALTER TABLE sq_rn RENAME TO sq",
            ],
        ),
        (
            "schema",
            &[
                "DROP TABLE dx",
                "CREATE SCHEMA sx",
                "DROP SCHEMA sx CASCADE",
            ],
        ),
    ];
    for (label, ddls) in cases {
        for stmt in [FROM_SQL, "COPY s.t TO STDOUT"] {
            for mode in [Mode::Ext, Mode::ExtParseFirst] {
                let extra = ["CREATE TABLE sq (id SERIAL PRIMARY KEY, w INTEGER)"];
                let got = observe(label, mode, Ddl::InTx, &extra, ddls, &[stmt], "ROLLBACK");
                assert!(
                    got[0].starts_with("0A000") && got[0].contains(REJECT_TAIL),
                    "{label} {stmt}: {got:?}"
                );
                assert!(got[0].ends_with("[Failed]"), "{got:?}");
                assert_eq!(got[2], "1,1,10;2,2,20;3,3,30", "{label}: no row may remain");
            }
        }
    }
}

/// 3 テナント: alice の `dropped` の Tx の拡張クエリの `COPY` の結果・件数・エラー文言は、bob・carol の同名の表の有無で
/// 変わらず、他テナントの行は現れず、alice の未コミットの行は bob・carol に見えない。
#[test]
fn tenants_stay_isolated_with_extended_copy_after_drop() {
    let other_schema_copy = "COPY bobonly.t (id) FROM STDIN\n1\n";
    // 比較対象: bob・carol のいない世界。
    let solo = observe(
        "solo",
        Mode::Ext,
        Ddl::InTx,
        &[],
        &["DROP TABLE dx"],
        &[FROM_SQL, "COPY s.t TO STDOUT"],
        "ROLLBACK",
    );
    let (core, _g) = new_core("sql4046-tenants");
    let mut s = ddl_session();
    for q in SETUP.iter().chain(DROP_PREP.iter()) {
        auto(&core, "alice", &mut s, q);
    }
    for tenant in ["bob", "carol"] {
        let mut bs = ddl_session_for(tenant);
        for q in [
            "CREATE SCHEMA s",
            "CREATE SCHEMA bobonly",
            "CREATE TABLE bobonly.t (id BIGINT PRIMARY KEY)",
            "CREATE TABLE s.t (id BIGINT PRIMARY KEY, v INTEGER, w INTEGER)",
            "INSERT INTO s.t (id, v, w) VALUES (70, 7, 7) USING OPERATION_ID 'b1'",
        ] {
            auto(&core, tenant, &mut bs, q);
        }
    }
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    tx_ok(&core, "alice", &mut s, &mut txn, "DROP TABLE dx");
    let from = run_copy(&core, &mut s, &mut txn, Mode::Ext, None, FROM_SQL);
    assert_eq!(format!("{from} [{:?}]", txn.status()), solo[0]);
    // 未コミットの行は他テナントに見えない。
    for tenant in ["bob", "carol"] {
        assert_eq!(
            probe_auto(&core, tenant, "SELECT id, v FROM s.t"),
            "70,7",
            "{tenant}"
        );
    }
    let to = run_copy(
        &core,
        &mut s,
        &mut txn,
        Mode::Ext,
        None,
        "COPY s.t TO STDOUT",
    );
    assert_eq!(format!("{to} [{:?}]", txn.status()), solo[1]);
    assert!(!to.contains("70,7,7"), "{to}");
    tx_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    for tenant in ["bob", "carol"] {
        assert_eq!(
            probe_auto(&core, tenant, "SELECT id, v FROM s.t"),
            "70,7",
            "{tenant}"
        );
    }
    // 他テナントの SCHEMA: 誰も持たない世界と同じ SQLSTATE・文言。
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    tx_ok(&core, "alice", &mut s, &mut txn, "DROP VIEW dv");
    let other_schema = run_copy(&core, &mut s, &mut txn, Mode::Ext, None, other_schema_copy);
    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    let (core2, _g2) = new_core("sql4046-tenants-none");
    let mut s2 = ddl_session();
    for q in DROP_PREP {
        auto(&core2, "alice", &mut s2, q);
    }
    let mut txn2 = core2.new_session_transaction();
    tx_ok(&core2, "alice", &mut s2, &mut txn2, "BEGIN");
    tx_ok(&core2, "alice", &mut s2, &mut txn2, "DROP VIEW dv");
    let none = run_copy(
        &core2,
        &mut s2,
        &mut txn2,
        Mode::Ext,
        None,
        other_schema_copy,
    );
    assert!(other_schema.starts_with("3F000"), "{other_schema}");
    assert_eq!(other_schema, none);
    // 消した名前は 42P01（他テナントの存在を示す別の文言にならない）。
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    tx_ok(&core, "alice", &mut s, &mut txn, "DROP VIEW dv");
    let gone = run_copy(
        &core,
        &mut s,
        &mut txn,
        Mode::Ext,
        None,
        "COPY dv TO STDOUT",
    );
    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    assert!(gone.starts_with("42P01"), "{gone}");
}

/// `dropped` と guarded の DDL の混在の Tx の拡張クエリの `COPY` は受理し、`ROLLBACK` の後に行は残らない。
#[test]
fn dropped_with_guarded_ddl_accepts_extended_copy() {
    let extra = ["CREATE TABLE sq (id SERIAL PRIMARY KEY, w INTEGER)"];
    let ddls: &[&str] = &["DROP TABLE dx", "CREATE ROLE rx"];
    for stmt in [FROM_SQL, "COPY s.t TO STDOUT"] {
        for mode in [Mode::Ext, Mode::ExtParseFirst] {
            let got = observe(
                "guarded",
                mode,
                Ddl::InTx,
                &extra,
                ddls,
                &[stmt],
                "ROLLBACK",
            );
            assert!(got[0].starts_with("COPY"), "{stmt}: {got:?}");
            assert!(got[0].ends_with("[InTransaction]"), "{stmt}: {got:?}");
            assert_eq!(got[5], "1,1,10;2,2,20;3,3,30", "{stmt}: no row may remain");
        }
    }
}
