//! DDL を積んだ Tx の `UPDATE ... FROM`・`DELETE ... USING` の未コミットの行・定義が、別セッション・別テナントから見えないことの
//! 結合テスト（SQL-53・SQL-80 のポインタ、Issue #4231。設計記録: `docs/design/explicit-transaction.md` の「#4231 の実装記録」）。
//!
//! 外から読む主体は alice の別セッション・bob・carol。Tx の各段（DDL の後・結合 DML の後・`ROLLBACK TO` の後）で、外の読みが
//! Tx を流す前と完全に一致し、追加した列 `extra` が見えない。COMMIT の後は alice の別セッションにだけ確定する。

use crate::sql3743_common::{auto, code, ctx, ext, ok, operator, run, shown, world, World};
use crate::sql4231_common::*;

/// 外から見た `t`（行と、追加列の読みの SQLSTATE）。alice・bob・carol の順。
fn outside(w: &World) -> Vec<String> {
    ["alice", "bob", "carol"]
        .iter()
        .map(|tenant| {
            let mut s = operator(tenant);
            let rows = shown(&w.core.execute_sql_in_session(
                &ctx(tenant),
                &mut s,
                "SELECT * FROM t ORDER BY id",
            ));
            let extra = w
                .core
                .execute_sql_in_session(&ctx(tenant), &mut s, "SELECT extra FROM t");
            format!("{tenant}: {rows} | extra: {}", code(&extra))
        })
        .collect()
}

const BASELINE: [&str; 3] = [
    "alice: SELECT 3 [1,a;2,b;3,c] | extra: 42703",
    "bob: SELECT 2 [1,bob-a;2,bob-b] | extra: 42703",
    "carol: SELECT 2 [1,carol-a;2,carol-b] | extra: 42703",
];

/// Tx の各段で、外の読みが Tx を流す前と同じ。COMMIT の後は alice の別セッションにだけ確定し、bob・carol は変わらない。
#[test]
fn uncommitted_rows_and_definitions_are_invisible_outside_the_tx() {
    for (name, stmt) in FORMS {
        for extended in [false, true] {
            let w = world(&format!("sql4231vis-{name}-{extended}"));
            seed(&w, false, true, 0);
            assert_eq!(outside(&w), BASELINE, "{name} baseline");
            let mut s = owner_session();
            let mut t = begin_with_ddl(&w, &mut s, true);
            assert_eq!(outside(&w), BASELINE, "{name} ext={extended}: after DDL");
            ok(&w.core, "alice", &mut s, &mut t, "SAVEPOINT sp");
            let r = if extended {
                ext(&w.core, "alice", &mut s, &mut t, stmt)
            } else {
                run(&w.core, "alice", &mut s, &mut t, stmt)
            };
            assert!(r.is_ok(), "{name}: {}", shown(&r));
            assert_eq!(outside(&w), BASELINE, "{name} ext={extended}: after DML");
            ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK TO sp");
            assert_eq!(outside(&w), BASELINE, "{name} ext={extended}: ROLLBACK TO");
            let r = if extended {
                ext(&w.core, "alice", &mut s, &mut t, stmt)
            } else {
                run(&w.core, "alice", &mut s, &mut t, stmt)
            };
            assert!(r.is_ok(), "{name} again: {}", shown(&r));
            ok(&w.core, "alice", &mut s, &mut t, "COMMIT");
            let after = outside(&w);
            // 公開表の定義は共有のため追加列は全テナントに現れるが、bob・carol の行は変わらず値は NULL のまま。
            assert_eq!(
                after[1], "bob: SELECT 2 [1,bob-a,NULL;2,bob-b,NULL] | extra: OK",
                "{name}: bob after COMMIT"
            );
            assert_eq!(
                after[2], "carol: SELECT 2 [1,carol-a,NULL;2,carol-b,NULL] | extra: OK",
                "{name}: carol after COMMIT"
            );
            let want = if name == "update-from" {
                "alice: SELECT 3 [1,a,ua;2,b,del;3,c,NULL] | extra: OK"
            } else {
                "alice: SELECT 1 [3,c,NULL] | extra: OK"
            };
            assert_eq!(after[0], want, "{name} ext={extended}: alice after COMMIT");
        }
    }
}

/// ROLLBACK の後は、Tx を流さなかった世界と完全に一致する（追加列も未適用）。
#[test]
fn rollback_restores_the_world_that_never_ran_the_tx() {
    for (name, stmt) in FORMS {
        for extended in [false, true] {
            let w = world(&format!("sql4231visrb-{name}-{extended}"));
            seed(&w, false, true, 0);
            let mut s = owner_session();
            let mut t = begin_with_ddl(&w, &mut s, true);
            let r = if extended {
                ext(&w.core, "alice", &mut s, &mut t, stmt)
            } else {
                run(&w.core, "alice", &mut s, &mut t, stmt)
            };
            assert!(r.is_ok(), "{name}: {}", shown(&r));
            ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK");
            assert_eq!(outside(&w), BASELINE, "{name} ext={extended}");
            for tenant in ["bob", "carol"] {
                assert_eq!(
                    other_tenant_reads(&w, tenant),
                    [
                        format!("SELECT 2 [1,{tenant}-a;2,{tenant}-b]"),
                        format!("SELECT 2 [1,{tenant}-ua;7,{tenant}-n]"),
                    ],
                    "{tenant}"
                );
            }
            let mut a = operator("alice");
            auto(&w, "alice", &mut a, "SELECT id FROM t");
        }
    }
}
