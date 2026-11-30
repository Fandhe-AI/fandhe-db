//! 実行本体の子表走査（`trigger::plan::walk_referential_children` の `interruptible` と、`referencing_foreign_keys_*` の
//! 内側の確認点）の中断を、確認点の通過回数 N を 0 から全回数まで掃引して固定する結合テスト（Issue #3737。SQL-80・
//! TABLE-45 のポインタ。設計記録: `docs/design/explicit-transaction.md` の「#3737 の実装記録」）。
//! 親の UPDATE・DELETE が参照アクション（CASCADE・SET NULL・ON UPDATE CASCADE）で子表・孫表の行トリガを発火させる文を、
//! DDL 済みの明示 Tx（簡易・拡張）・DDL なしの Tx・autocommit で流す。時間（sleep・実測時間）には依存しない。

use std::collections::BTreeSet;

use engine::core::EngineCore;
use engine::interrupt::{
    checks_seen, install_fire_after_checks_counting_immediate, probe_fired_site,
};
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};
use std::sync::Arc;

use crate::sql3737_common::{brief, probe_auto, probe_in_tx};
use crate::sql3737_txn_update_delete_triggers::{
    auto, ctx, ddl_session, new_core, trigger, tx, tx_ok, PUBLIC_DDL, SETUP,
};

const RECID: &str = "CREATE FUNCTION recid() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, OLD.id, NULL); RETURN NULL; END $$";

/// 観測する 5 表（祖父 gp・親 pa・子 ch・SET NULL の子 sn・監査）。
const STATE: [&str; 5] = [
    "SELECT id FROM s.gp ORDER BY id",
    "SELECT id, gid FROM s.pa ORDER BY id",
    "SELECT id, pid FROM s.ch ORDER BY id",
    "SELECT id, pid FROM s.sn ORDER BY id",
    "SELECT tg, op, o FROM audit ORDER BY tg, o",
];

const BASE: [&str; 5] = ["1", "1,1;2,1", "1,1;2,2", "1,1", ""];

const MSG: &str = "canceling statement due to statement timeout";

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    /// DDL を同じ Tx に積む。
    DdlTx,
    /// DDL を先に確定させた世界の Tx。
    CommittedTx,
    /// DDL を確定させた世界の autocommit。
    Autocommit,
}

fn world(label: &str, kind: Kind) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = new_core(label);
    let mut s = ddl_session();
    let mut qs: Vec<String> = SETUP.iter().map(|q| q.to_string()).collect();
    qs.extend(
        [
            "CREATE TABLE s.gp (id BIGINT PRIMARY KEY)",
            "CREATE TABLE s.pa (id BIGINT PRIMARY KEY, gid BIGINT REFERENCES s.gp ON DELETE CASCADE ON UPDATE CASCADE)",
            "CREATE TABLE s.ch (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES s.pa ON DELETE CASCADE ON UPDATE CASCADE)",
            "CREATE TABLE s.sn (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES s.pa ON DELETE SET NULL ON UPDATE CASCADE)",
            "INSERT INTO s.gp (id) VALUES (1) USING OPERATION_ID 'gp1'",
            "INSERT INTO s.pa (id, gid) VALUES (1, 1) USING OPERATION_ID 'pa1'",
            "INSERT INTO s.pa (id, gid) VALUES (2, 1) USING OPERATION_ID 'pa2'",
            "INSERT INTO s.ch (id, pid) VALUES (1, 1) USING OPERATION_ID 'ch1'",
            "INSERT INTO s.ch (id, pid) VALUES (2, 2) USING OPERATION_ID 'ch2'",
            "INSERT INTO s.sn (id, pid) VALUES (1, 1) USING OPERATION_ID 'sn1'",
            RECID,
        ]
        .map(String::from),
    );
    for (t, ev) in [
        ("pa", "DELETE"),
        ("pa", "UPDATE"),
        ("ch", "DELETE"),
        ("ch", "UPDATE"),
        ("sn", "UPDATE"),
    ] {
        qs.push(trigger(
            &format!("t_{t}_{}", ev[..1].to_lowercase()),
            &format!("AFTER {ev}"),
            &format!("s.{t}"),
            "ROW",
            "recid",
        ));
    }
    for q in &qs {
        auto(&core, "alice", &mut s, q);
    }
    if kind != Kind::DdlTx {
        auto(&core, "alice", &mut s, PUBLIC_DDL[0]);
    }
    (core, g)
}

fn run_stmt<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
    extended: bool,
    n: Option<u32>,
) -> (
    Result<engine::sql::SqlOutcome, engine::sql::allowlist::SqlSurfaceError>,
    Option<&'static str>,
    u32,
) {
    // 拡張クエリは Parse・Bind・Describe を中断の範囲の外に置き、Execute だけを掃引する。
    let prepared = if extended {
        let p = Arc::new(
            core.parse_sql_prepared_with_declared_in_txn(s, txn, sql, &[])
                .expect("parse"),
        );
        let r = core.refresh_prepared_in_txn(s, txn, &p).expect("refresh");
        let b = core.bind_refreshed_in_txn(s, txn, &r, &[]).expect("bind");
        core.describe_parsed_in_txn(s, txn, &b).expect("describe");
        Some((r, b))
    } else {
        None
    };
    let guard = install_fire_after_checks_counting_immediate(n.unwrap_or(u32::MAX));
    let r = match &prepared {
        Some((r, b)) => core.execute_prepared_in_txn(&ctx("alice"), s, txn, r, b),
        None => tx(core, "alice", s, txn, sql),
    };
    let site = probe_fired_site();
    let seen = checks_seen();
    drop(guard);
    (r, site, seen)
}

fn state_tx<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
) -> Vec<String> {
    STATE.iter().map(|q| probe_in_tx(core, s, txn, q)).collect()
}

fn state_auto(core: &EngineCore) -> Vec<String> {
    STATE.iter().map(|q| probe_auto(core, "alice", q)).collect()
}

/// 1 つの文を、確認点 0..全回数で中断させる。発火した確認点の名前の集合と全回数を返す。
fn sweep(
    label: &str,
    kind: Kind,
    extended: bool,
    stmt: &str,
    want: &[&str; 5],
) -> (BTreeSet<&'static str>, u32) {
    let (core, _g) = world(&format!("sql3737-walk-{label}-{kind:?}-{extended}"), kind);
    let mut s = ddl_session();
    let mut sites = BTreeSet::new();
    let expected = |v: Vec<String>| {
        assert_eq!(
            v,
            want.to_vec(),
            "{label} {kind:?} ext={extended}: completed state"
        )
    };
    // Tx の世界は SAVEPOINT で戻す。autocommit の世界は失敗が副作用ゼロなので、そのまま繰り返す。
    let mut txn = core.new_session_transaction();
    let in_tx = kind != Kind::Autocommit;
    if in_tx {
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        if kind == Kind::DdlTx {
            tx_ok(&core, "alice", &mut s, &mut txn, PUBLIC_DDL[0]);
        }
        tx_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT sp");
    }
    let calibrate_total;
    if in_tx {
        let (r, _, seen) = run_stmt(&core, &mut s, &mut txn, stmt, extended, None);
        assert!(r.is_ok(), "{label} {kind:?}: calibration: {}", brief(&r));
        calibrate_total = seen;
        expected(state_tx(&core, &mut s, &mut txn));
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO sp");
        assert_eq!(state_tx(&core, &mut s, &mut txn), BASE.to_vec());
    } else {
        // autocommit: 較正は別の世界で行う（成功すると状態が変わるため）。
        let (c2, _g2) = world(&format!("sql3737-walk-cal2-{label}"), kind);
        let mut s2 = ddl_session();
        let guard = install_fire_after_checks_counting_immediate(u32::MAX);
        let r = c2.execute_sql_in_session(&ctx("alice"), &mut s2, stmt);
        calibrate_total = checks_seen();
        drop(guard);
        assert!(r.is_ok(), "{label}: {}", brief(&r));
        assert_eq!(state_auto(&c2), want.to_vec());
    }
    assert!(
        calibrate_total > 10,
        "{label}: {calibrate_total} check points"
    );
    for n in 0..calibrate_total {
        let (r, site, _) = if in_tx {
            run_stmt(&core, &mut s, &mut txn, stmt, extended, Some(n))
        } else {
            let guard = install_fire_after_checks_counting_immediate(n);
            let r = core.execute_sql_in_session(&ctx("alice"), &mut s, stmt);
            let site = probe_fired_site();
            drop(guard);
            (r, site, 0)
        };
        let e = r
            .as_ref()
            .err()
            .unwrap_or_else(|| panic!("{label} {kind:?} n={n}: completed: {}", brief(&r)));
        assert_eq!(e.wire_code(), "57014", "{label} {kind:?} n={n}");
        assert_eq!(e.to_string(), MSG, "{label} {kind:?} n={n}");
        sites.insert(site.unwrap_or_else(|| panic!("{label}: no fired site at n={n}")));
        if in_tx {
            assert_eq!(
                txn.status(),
                TransactionStatus::Failed,
                "{label} {kind:?} n={n}"
            );
            tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO sp");
            assert_eq!(txn.status(), TransactionStatus::InTransaction);
            assert_eq!(
                state_tx(&core, &mut s, &mut txn),
                BASE.to_vec(),
                "{label} {kind:?} n={n}: partial application"
            );
        } else {
            assert_eq!(
                state_auto(&core),
                BASE.to_vec(),
                "{label} {kind:?} n={n}: partial application"
            );
        }
    }
    // 境界: 全回数ぶん通せば完了し、効果は絶対値どおり。COMMIT の後も同じ。
    if in_tx {
        let (r, _, _) = run_stmt(
            &core,
            &mut s,
            &mut txn,
            stmt,
            extended,
            Some(calibrate_total),
        );
        assert!(r.is_ok(), "{label} {kind:?}: boundary: {}", brief(&r));
        expected(state_tx(&core, &mut s, &mut txn));
        tx_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
        expected(state_auto(&core));
    } else {
        let guard = install_fire_after_checks_counting_immediate(calibrate_total);
        let r = core.execute_sql_in_session(&ctx("alice"), &mut s, stmt);
        drop(guard);
        assert!(r.is_ok(), "{label}: boundary: {}", brief(&r));
        expected(state_auto(&core));
    }
    (sites, calibrate_total)
}

const DELETE_ALL: [&str; 5] = [
    "",
    "",
    "",
    "1,NULL",
    "t_ch_d,DELETE,1;t_ch_d,DELETE,2;t_pa_d,DELETE,1;t_pa_d,DELETE,2;t_sn_u,UPDATE,1",
];

const UPDATE_KEYS: [&str; 5] = [
    "1",
    "11,1;12,1",
    "1,11;2,12",
    "1,11",
    "t_ch_u,UPDATE,1;t_ch_u,UPDATE,2;t_pa_u,UPDATE,1;t_pa_u,UPDATE,2;t_sn_u,UPDATE,1",
];

/// 子表・孫表の行トリガが発火する親の DELETE（CASCADE の連鎖・SET NULL）と UPDATE（ON UPDATE CASCADE）を、確認点ごとに
/// 中断する。どの位置でも 57014（文言も固定）・Tx は Failed・部分適用なし・`ROLLBACK TO` で復帰・全回数で完了して絶対値どおり。
/// 発火した確認点に、子表走査の `trigger_walk` と `referencing_fks_*` が含まれる。DDL 済みの Tx（簡易・拡張）・DDL を確定させた
/// 世界の Tx・autocommit のすべてで同じ（実行本体の走査は常に中断できる）。
#[test]
fn referential_walk_is_interruptible_at_every_check_point() {
    for (label, stmt, want) in [
        ("delete", "DELETE FROM s.gp WHERE id = 1", &DELETE_ALL),
        ("update", "UPDATE s.pa SET id = id + 10", &UPDATE_KEYS),
    ] {
        for (kind, extended) in [
            (Kind::DdlTx, false),
            (Kind::DdlTx, true),
            (Kind::CommittedTx, false),
            (Kind::Autocommit, false),
        ] {
            let (sites, total) = sweep(label, kind, extended, stmt, want);
            for must in [
                "trigger_walk",
                "referencing_fks_scan",
                "referencing_fks_decode",
            ] {
                assert!(
                    sites.contains(must),
                    "{label} {kind:?} ext={extended}: {must} not among {sites:?} ({total} points)"
                );
            }
        }
    }
}
