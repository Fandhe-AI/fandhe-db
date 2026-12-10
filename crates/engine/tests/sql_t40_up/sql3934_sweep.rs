//! 暗黙 Tx・DDL 済みの明示 Tx・SCHEMA 配下の作成先の `CREATE TABLE ... AS` を、全確認点で期限切れ（`57014`）にして
//! 表・行・台帳が残らないことを固定する（SQL-52・SQL-80・WIRE-16 のポインタ、Issue #3934）。実時間の Tx 持続時間の上限
//! （`54000`）は `tests/sql80_txn_ddl_deadline.rs` が代表点で固定する。

use engine::core::EngineCore;
use engine::sql::transaction::TransactionStatus;

use crate::sql3934_common::*;

const INS: &str = "INSERT INTO src (id, a, t) VALUES (7777, 1, 'x') USING OPERATION_ID 'sw-ins'";

#[derive(Clone, Copy, Debug)]
enum Variant {
    /// 暗黙 Tx の public の作成先。
    Implicit,
    /// 暗黙 Tx の SCHEMA 配下の作成先。
    ImplicitSchema,
    /// DDL を積んだ後の明示 Tx。
    ExplicitAfterDdl,
}

impl Variant {
    fn ctas(self) -> &'static str {
        match self {
            Variant::ImplicitSchema => {
                "CREATE TABLE s.dst AS SELECT id FROM src USING OPERATION_ID 'sw-ctas'"
            }
            _ => "CREATE TABLE dst AS SELECT id FROM src USING OPERATION_ID 'sw-ctas'",
        }
    }
    fn target(self) -> &'static str {
        match self {
            Variant::ImplicitSchema => "s.dst",
            _ => "dst",
        }
    }
}

/// CTAS（のみ）を確認回数 `fire_after` の後で期限切れにして流し、SQLSTATE（成功なら `ok`）を返す。
/// 成功・失敗のどちらも Tx は破棄する（成功の中身は別テストで確定させる）。
fn run_expiring(core: &EngineCore, v: Variant, fire_after: u32) -> String {
    let mut s = ddl_session();
    assert!(s.bind_resolution_tenant("alice"));
    let mut t = core.new_session_transaction();
    let implicit = !matches!(v, Variant::ExplicitAfterDdl);
    if implicit {
        core.begin_implicit_transaction(&mut t, &s).expect("begin");
        tx_ok(core, "alice", &mut s, &mut t, INS);
    } else {
        tx_ok(core, "alice", &mut s, &mut t, "BEGIN");
        tx_ok(
            core,
            "alice",
            &mut s,
            &mut t,
            "CREATE TABLE early (n INTEGER)",
        );
    }
    let r = {
        let _p = engine::interrupt::install_fire_after_checks_counting_immediate(fire_after);
        tx(core, "alice", &mut s, &mut t, v.ctas())
    };
    let out = match r {
        Ok(_) => "ok".to_string(),
        Err(e) => e.wire_code().to_string(),
    };
    if out != "ok" {
        // 暗黙 Tx は失敗した時点で自ら終わり（Idle）、明示 Tx は Failed で ROLLBACK を待つ。
        let want = if implicit {
            TransactionStatus::Idle
        } else {
            TransactionStatus::Failed
        };
        assert_eq!(t.status(), want, "{v:?} n={fire_after}");
    }
    if implicit {
        t.abort_implicit();
    } else {
        tx_ok(core, "alice", &mut s, &mut t, "ROLLBACK");
    }
    out
}

/// 総確認数を二分探索で求める（`fire_after` が総確認数以上なら成功する単調性を使う）。
fn total_check_points(core: &EngineCore, v: Variant) -> u32 {
    let (mut lo, mut hi) = (0u32, 1_000_000u32);
    assert_eq!(run_expiring(core, v, hi), "ok");
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if run_expiring(core, v, mid) == "ok" {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    lo
}

fn assert_nothing_left(core: &EngineCore, v: Variant, n: u32) {
    assert_eq!(
        count(core, "alice", v.target()),
        Err(MISSING.to_string()),
        "{v:?} n={n}: table"
    );
    assert_eq!(
        ids(core, "alice", "src"),
        Ok(vec![1, 2]),
        "{v:?} n={n}: rows"
    );
    assert!(
        ledger_absent(core, "alice", v.ctas()),
        "{v:?} n={n}: ctas ledger"
    );
    if !matches!(v, Variant::ExplicitAfterDdl) {
        assert!(
            ledger_absent(core, "alice", INS),
            "{v:?} n={n}: insert ledger"
        );
    }
}

/// どの確認点で発火しても `57014` で表・行・台帳が残らず、総確認数ちょうどでは成功する。確認数は行数で増える。
#[test]
fn every_check_point_expires_cleanly() {
    for v in [
        Variant::Implicit,
        Variant::ImplicitSchema,
        Variant::ExplicitAfterDdl,
    ] {
        let (core, _g) = world("sql3934-sweep", None);
        let small = total_check_points(&core, v);
        for i in 0..200u32 {
            auto_ok(
                &core,
                "alice",
                &format!(
                    "INSERT INTO src (id, a, t) VALUES ({}, 1, 'x') USING OPERATION_ID 'bulk-{i}'",
                    1000 + i
                ),
            );
        }
        let total = total_check_points(&core, v);
        assert!(
            total > small,
            "{v:?}: checks grow with rows {small} -> {total}"
        );
        for n in [0, 1, 2, total / 4, total / 2, total - 2, total - 1] {
            assert_eq!(run_expiring(&core, v, n), "57014", "{v:?} n={n} of {total}");
            assert_eq!(
                count(&core, "alice", v.target()),
                Err(MISSING.to_string()),
                "{v:?} n={n}"
            );
            assert!(ledger_absent(&core, "alice", v.ctas()), "{v:?} n={n}");
        }
        assert_eq!(run_expiring(&core, v, total), "ok", "{v:?}");
    }
}

/// 小さな世界で、発火の位置ごとの全痕跡（行・先行 INSERT・台帳）を確かめる。
#[test]
fn expiry_leaves_no_row_table_or_ledger_in_a_small_world() {
    for v in [
        Variant::Implicit,
        Variant::ImplicitSchema,
        Variant::ExplicitAfterDdl,
    ] {
        let (core, _g) = world("sql3934-sweep-small", None);
        let total = total_check_points(&core, v);
        assert!(total >= 3, "{v:?}: {total}");
        for n in 0..total {
            assert_eq!(run_expiring(&core, v, n), "57014", "{v:?} n={n} of {total}");
            assert_nothing_left(&core, v, n);
        }
        assert_eq!(run_expiring(&core, v, total), "ok", "{v:?}");
        assert_nothing_left(&core, v, total);
    }
}

/// 失敗の後の再送は成功する（台帳が残らない）。bob・carol の同じ `operation_id`・同名の表は alice の結果に影響しない。
#[test]
fn expiry_does_not_touch_other_tenants_and_the_retry_succeeds() {
    let (core, _g) = world("sql3934-sweep-tenants", None);
    let v = Variant::ImplicitSchema;
    let total = total_check_points(&core, v);
    auto_ok(
        &core,
        "bob",
        "CREATE TABLE s.dst AS SELECT id FROM src USING OPERATION_ID 'sw-ctas'",
    );
    assert_eq!(run_expiring(&core, v, total / 2), "57014");
    assert_eq!(ids(&core, "bob", "s.dst"), Ok(vec![3]));
    assert_eq!(run_expiring(&core, v, total), "ok");
    // alice の本番の再送（確定する）。bob の同じ ID は alice の台帳に影響しない。
    let mut s = ddl_session();
    assert!(s.bind_resolution_tenant("alice"));
    let mut t = core.new_session_transaction();
    core.begin_implicit_transaction(&mut t, &s).expect("begin");
    let out = tx_ok(&core, "alice", &mut s, &mut t, v.ctas());
    assert_eq!(ctas_rows(&out), Some(2));
    t.commit_implicit(&mut s).expect("commit");
    assert_eq!(ids(&core, "alice", "s.dst"), Ok(vec![1, 2]));
    assert_eq!(ids(&core, "bob", "s.dst"), Ok(vec![3]));
    assert_eq!(count(&core, "carol", "s.dst"), Err("3F000".to_string()));
}
