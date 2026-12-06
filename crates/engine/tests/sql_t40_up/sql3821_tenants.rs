//! 3 テナント（alice・bob・carol）の境界の固定（SQL-80 のポインタ、Issue #3821。設計記録:
//! `docs/design/explicit-transaction.md`「#3821 の実装記録」）。(a) 他テナントの行を読み書きしない、
//! (b) 他テナントの SCHEMA を指す文は「誰も持たない世界」と同じ結果・文言になる。

use crate::sql3746_common::{shown, tx_as, tx_ok};
use crate::sql3821_common::*;

const CHECK_VIEW: &str =
    "CREATE VIEW v (a, b) AS SELECT id, n FROM t WHERE n > 0 WITH CHECK OPTION";

/// (a) ビュー経由の読み書きは呼んだテナントの行だけを対象にし、bob・carol の行は変わらない。未コミットの定義は
/// 同じテナントの別セッションにも他テナントにも見えない。
#[test]
fn alice_does_not_read_or_write_other_tenants_rows() {
    let (core, _g) = world("sql3821-ta", true);
    let before = |t: &str| ids_of(&core, t, "t");
    let (bob0, carol0) = (before("bob"), before("carol"));
    assert_eq!(bob0, Ok(vec![1001, 1002]));
    assert_eq!(carol0, Ok(vec![2001, 2002]));
    let (mut session, mut txn) = begin_alice(&core);
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN z BIGINT",
    );
    tx_ok(&core, &mut session, &mut txn, CHECK_VIEW);
    for who in ["alice", "bob", "carol"] {
        let r = shown(&auto_as(&core, who, "SELECT a FROM v"));
        assert!(
            r.starts_with("42P01: "),
            "{who} must not see the uncommitted view: {r}"
        );
    }
    tx_ok(&core, &mut session, &mut txn, "COMMIT");
    // alice だけがビューを持ち、読みは alice の行だけ。
    let rows = match auto_as(&core, "alice", "SELECT a FROM v ORDER BY a") {
        Ok(engine::sql::SqlOutcome::Query(q)) => crate::sql3737_common::rows_text(&q),
        other => panic!("{other:?}"),
    };
    assert_eq!(rows, "1;2");
    // 既定の SCHEMA のビューは表と同じく名前が共有され、他テナントは自分の行だけを読む。
    for (who, want) in [("bob", "1001;1002"), ("carol", "2001;2002")] {
        match auto_as(&core, who, "SELECT a FROM v ORDER BY a") {
            Ok(engine::sql::SqlOutcome::Query(q)) => {
                assert_eq!(crate::sql3737_common::rows_text(&q), want, "{who}")
            }
            other => panic!("{who}: {other:?}"),
        }
    }
    // 書きも alice の行だけ。CHECK OPTION の違反は 44000。
    auto_ok_as(&core, "alice", "INSERT INTO v (a, b) VALUES (50, 5)");
    auto_ok_as(&core, "alice", "UPDATE v SET b = 99");
    let r = shown(&auto_as(
        &core,
        "alice",
        "INSERT INTO v (a, b) VALUES (51, -1)",
    ));
    assert!(r.starts_with("44000: "), "{r}");
    assert_eq!(ids_of(&core, "alice", "t"), Ok(vec![1, 2, 50]));
    assert_eq!(ids_of(&core, "bob", "t"), bob0);
    assert_eq!(ids_of(&core, "carol", "t"), carol0);
    for who in ["bob", "carol"] {
        let r = auto_as(&core, who, "SELECT n FROM t ORDER BY id");
        let Ok(engine::sql::SqlOutcome::Query(q)) = r else {
            panic!("{who}: select")
        };
        assert_eq!(
            crate::sql3737_common::rows_text(&q),
            "10;20",
            "{who} rows are untouched"
        );
    }
}

/// 入口ごとに alice が `stmt` を流した観測の列（結果・COMMIT・状態）。暗黙 Tx は結果と状態のみ。
fn alice_run(core: &engine::core::EngineCore, mode: &str, stmt: &str) -> Vec<String> {
    if mode == "implicit" {
        let r = implicit(core, &["ALTER TABLE t ADD COLUMN z BIGINT", stmt], None);
        return vec![format!("{r:?}"), state(core, "alice")];
    }
    let entry = if mode == "simple" {
        Entry::Simple
    } else {
        Entry::Ext
    };
    let (mut session, mut txn) = begin_alice(core);
    tx_ok(
        core,
        &mut session,
        &mut txn,
        "ALTER TABLE t ADD COLUMN z BIGINT",
    );
    let r = run_stmt(core, &mut session, &mut txn, entry, stmt, None);
    let mut out = vec![shown_tx(&r, &txn)];
    out.push(shown(&tx_as(
        core,
        "alice",
        &mut session,
        &mut txn,
        "COMMIT",
    )));
    out.push(state(core, "alice"));
    out
}

/// (b) 他テナントの SCHEMA を指す文は、誰もその SCHEMA を持たない世界と、結果・文言・Tx の状態・確定後の状態まで一致する。
#[test]
fn other_tenants_schema_looks_absent() {
    let forms = [
        "CREATE VIEW v (a) AS SELECT id FROM bobonly.t",
        "CREATE VIEW v AS SELECT id FROM bobonly.t WHERE id > 0 WITH CHECK OPTION",
        "CREATE VIEW v AS SELECT id FROM t WHERE id IN (SELECT id FROM bobonly.t) WITH CHECK OPTION",
    ];
    for mode in ["simple", "ext", "implicit"] {
        for form in forms {
            let (with, _g1) = world("sql3821-tb1", true);
            let (without, _g2) = world("sql3821-tb2", false);
            let a = alice_run(&with, mode, form);
            let b = alice_run(&without, mode, form);
            assert_eq!(a, b, "{mode}: {form}");
            assert!(
                a[0].contains("3F000") || a[0].contains("42P01"),
                "{mode}: {}",
                a[0]
            );
            for secret in ["777", "carol", "1001"] {
                assert!(!a.join("|").contains(secret), "{mode}: leaks {secret}");
            }
        }
    }
}

/// 代表のケースの alice の応答と確定後の状態は、他テナントの表・行の有無で変わらない。
#[test]
fn responses_do_not_depend_on_other_tenants_objects() {
    for case in CASES {
        let (_n, setups, stmt, _) = case;
        for mode in ["simple", "ext"] {
            let run = |others: bool, label: &str| {
                let (core, _g) = world(label, others);
                let entry = if mode == "simple" {
                    Entry::Simple
                } else {
                    Entry::Ext
                };
                let (mut session, mut txn) = begin_alice(&core);
                let mut out = Vec::new();
                for d in *setups {
                    tx_ok(&core, &mut session, &mut txn, d);
                }
                let r = run_stmt(&core, &mut session, &mut txn, entry, stmt, None);
                out.push(shown_tx(&r, &txn));
                out.push(shown(&tx_as(
                    &core,
                    "alice",
                    &mut session,
                    &mut txn,
                    "COMMIT",
                )));
                out.push(state(&core, "alice"));
                out
            };
            assert_eq!(
                run(true, "sql3821-tc1"),
                run(false, "sql3821-tc2"),
                "{} {mode}",
                case.0
            );
        }
    }
}
