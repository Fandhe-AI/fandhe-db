//! DDL 済みの Tx の、本文（新旧）・基底が matview の `CREATE VIEW`（列別名・`WITH CHECK OPTION`）と
//! `CREATE OR REPLACE VIEW`（Issue #4334。SQL-80・TABLE-41・TABLE-43 のポインタ）。
//! オラクルは同じ DDL を autocommit で確定させた世界の、DDL なしの Tx。

use crate::sql3746_common::{shown, tx_as, tx_ok};
use crate::sql3826_common::*;

/// (名前, 先行する DDL, 1 文, 期待する応答の先頭)
type Form = (
    &'static str,
    &'static [&'static str],
    &'static str,
    &'static str,
);

const SEQ: &str = "CREATE SEQUENCE zz";

const FORMS: &[Form] = &[
    (
        "alias",
        &[SEQ],
        "CREATE VIEW x (a, b) AS SELECT id, n FROM secretmv",
        "42P01",
    ),
    (
        "alias star",
        &[SEQ],
        "CREATE VIEW x (a, b) AS SELECT * FROM secretmv",
        "42P01",
    ),
    (
        "check option",
        &[SEQ],
        "CREATE VIEW x AS SELECT id, n FROM secretmv WHERE n > 0 WITH CHECK OPTION",
        "0A000",
    ),
    (
        "or replace new",
        &[SEQ],
        "CREATE OR REPLACE VIEW fresh AS SELECT id, n FROM secretmv",
        "42P01",
    ),
    (
        "or replace too many aliases",
        &[SEQ],
        "CREATE OR REPLACE VIEW fresh (a, b, c) AS SELECT * FROM secretmv",
        "42601",
    ),
    (
        "or replace duplicate alias",
        &[SEQ],
        "CREATE OR REPLACE VIEW fresh (n) AS SELECT * FROM secretmv",
        "42701",
    ),
    (
        "replace existing view with matview body",
        &[SEQ],
        "CREATE OR REPLACE VIEW pv AS SELECT id, n FROM secretmv",
        "42P01",
    ),
    (
        "replace existing view with matview body and aliases",
        &[SEQ],
        "CREATE OR REPLACE VIEW pv (id, n) AS SELECT id, n FROM secretmv",
        "42P01",
    ),
    (
        "too many aliases",
        &[SEQ],
        "CREATE VIEW x (a, b, c) AS SELECT * FROM secretmv",
        "42601",
    ),
    (
        "duplicate alias",
        &[SEQ],
        "CREATE VIEW x (n) AS SELECT * FROM secretmv",
        "42701",
    ),
];

fn matview_world(
    label: &str,
    others: bool,
) -> (engine::core::EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = world(label, others);
    // matview の名前は共有の名前空間のため、他テナントは別名の matview を持つ。
    for (tenant, name) in [
        ("alice", "secretmv"),
        ("bob", "bobmv"),
        ("carol", "carolmv"),
    ] {
        if tenant == "alice" || others {
            auto_ok_as(
                &core,
                tenant,
                &format!("CREATE MATERIALIZED VIEW {name} AS SELECT id, n FROM t"),
            );
        }
    }
    // 既存ビューを matview 本文で置き換える形のため、alice は平文のビューを先に確定させておく。
    auto_ok_as(&core, "alice", "CREATE VIEW pv AS SELECT id, n FROM t");
    (core, g)
}

fn probe(core: &engine::core::EngineCore, tenant: &str) -> String {
    let mut out = state(core, tenant);
    for name in ["x", "fresh", "base1", "pv"] {
        out.push_str(&format!(
            " {name}={}",
            shown(&auto_as(
                core,
                tenant,
                &format!("SELECT * FROM {name} ORDER BY id")
            ))
        ));
    }
    out
}

fn observe_form(form: &Form, entry: Entry, target: bool, label: &str, others: bool) -> Vec<String> {
    let (_n, setups, stmt, _) = form;
    let (core, _g) = matview_world(label, others);
    if !target {
        for d in *setups {
            auto_ok_as(&core, "alice", d);
        }
    }
    let (mut session, mut txn) = begin_alice(&core);
    if target {
        for d in *setups {
            tx_ok(&core, &mut session, &mut txn, d);
        }
    }
    let r = run_stmt(&core, &mut session, &mut txn, entry, stmt, None);
    let first = shown_tx(&r, &txn);
    let c = tx_as(&core, "alice", &mut session, &mut txn, "COMMIT");
    vec![first, shown(&c), probe(&core, "alice")]
}

/// 簡易・拡張の各入口で、結果・COMMIT の結果・確定後の状態がオラクルと一致し、絶対値（受理か SQLSTATE）も固定する。
#[test]
fn matview_forms_match_the_oracle() {
    let mut bad = Vec::new();
    for form in FORMS {
        for entry in [Entry::Simple, Entry::Ext] {
            let t = observe_form(form, entry, true, "sql4334-mv-t", false);
            let o = observe_form(form, entry, false, "sql4334-mv-o", false);
            let want = form.3;
            let head_ok = if want == "ok" {
                t[0].starts_with("ok")
            } else {
                t[0].starts_with(&format!("{want}: "))
            };
            // Tx 固有の固定文言（DDL 後の未対応）に倒れていない・名前を含まない。
            if t != o || !head_ok || t[0].contains("after DDL") {
                bad.push(format!("{} {entry:?}: {t:?} / {o:?}", form.0));
            }
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// 暗黙 Tx でも、受理はメッセージ一体で確定し、拒否は全体が戻る（オラクルと一致）。
#[test]
fn implicit_transaction_matches_the_oracle() {
    let mut bad = Vec::new();
    for form in FORMS {
        let (_n, setups, stmt, _) = form;
        let (core, _g) = matview_world("sql4334-mv-it", false);
        let mut all: Vec<&str> = setups.to_vec();
        all.push(stmt);
        let tr = implicit(&core, &all, None);
        let (oc, _og) = matview_world("sql4334-mv-io", false);
        for d in *setups {
            auto_ok_as(&oc, "alice", d);
        }
        let or = implicit(&oc, &[stmt], None);
        let head_ok = match &tr {
            Ok(()) => form.3 == "ok",
            Err(e) => e.starts_with(form.3),
        };
        if tr != or || !head_ok || probe(&core, "alice") != probe(&oc, "alice") {
            bad.push(format!("{}: {tr:?} / {or:?}", form.0));
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// 他テナントが同名の matview・ビュー・表を持つかで、alice の応答・Tx の状態・確定後の状態は変わらない。
/// 未確定の定義は、他テナント・同じテナントの別セッションから見えない。
#[test]
fn responses_do_not_depend_on_other_tenants() {
    let mut bad = Vec::new();
    for form in FORMS {
        let mut seen = Vec::new();
        for others in [false, true] {
            let (core, _g) = matview_world("sql4334-mv-ten", others);
            let (mut session, mut txn) = begin_alice(&core);
            for d in form.1 {
                tx_ok(&core, &mut session, &mut txn, d);
            }
            let r = run_stmt(&core, &mut session, &mut txn, Entry::Simple, form.2, None);
            let first = shown_tx(&r, &txn);
            for tenant in ["alice", "bob", "carol"] {
                for name in ["x", "fresh"] {
                    let r = shown(&auto_as(&core, tenant, &format!("SELECT * FROM {name}")));
                    if !r.starts_with("42P01") {
                        bad.push(format!("{} {tenant} {name}: {r}", form.0));
                    }
                }
            }
            let _ = tx_as(&core, "alice", &mut session, &mut txn, "ROLLBACK");
            seen.push((first, probe(&core, "alice")));
        }
        if seen[0] != seen[1] {
            bad.push(format!("{}: {seen:?}", form.0));
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// 拒否された文の後、`ROLLBACK TO` で Tx が復帰し、痕跡が残らない。
#[test]
fn rollback_to_savepoint_leaves_no_trace() {
    let (core, _g) = matview_world("sql4334-mv-sp", false);
    let (mut session, mut txn) = begin_alice(&core);
    tx_ok(&core, &mut session, &mut txn, SEQ);
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT s1");
    let r = run_stmt(
        &core,
        &mut session,
        &mut txn,
        Entry::Simple,
        "CREATE VIEW x (a, b) AS SELECT id, n FROM secretmv",
        None,
    );
    assert!(r.is_err());
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK TO s1");
    let r = run_stmt(
        &core,
        &mut session,
        &mut txn,
        Entry::Simple,
        "SELECT * FROM x",
        None,
    );
    let text = shown_tx(&r, &txn);
    assert!(text.starts_with("42P01"), "{text}");
    tx_ok(&core, &mut session, &mut txn, "ROLLBACK");
}
