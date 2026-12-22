//! DDL 済みの Tx の `EXPLAIN [ANALYZE]` の残形の拡張クエリの、COMMIT・ROLLBACK・DDL の前後の `SAVEPOINT` への `ROLLBACK TO` の
//! 後の portal（Bind 済み）と準備済み文（Parse 済み）の扱い（SQL-80・SQL-76 のポインタ、Issue #4049。設計記録:
//! `docs/design/explicit-transaction.md` の「#4049 の実装記録」。手本は `sql3743_rewind.rs`）。
//!
//! 基準は「同じ DDL を確定させた世界の、DDL を積んでいない Tx」の簡易クエリ。portal は `(refresh 済みの準備済み文, Bind 済みの文)`
//! の組で、wire-server の portal に相当する。

use std::sync::Arc;

use engine::core::{ParsedSql, PreparedSql};
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;

use crate::sql4048_common::norm;
use crate::sql4049_common::*;

/// 形（`sql4048_common::FORMS` の名前）。いずれも同じ Tx の新しい列 `extra` を名指しする。
const NAMES: [&str; 5] = [
    "update-from",
    "delete-using",
    "merge",
    "cte-join",
    "verbose-dml",
];

fn form(name: &str) -> &'static str {
    FORMS
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, q)| *q)
        .expect("known form")
}

type Portal = (Arc<PreparedSql>, ParsedSql);

fn bind_portal(
    w: &World,
    s: &SessionState,
    t: &SessionTransaction<'_>,
    p: &Arc<PreparedSql>,
) -> Result<Portal, SqlSurfaceError> {
    let r = w.core.refresh_prepared_in_txn(s, t, p)?;
    let b = w.core.bind_refreshed_in_txn(s, t, &r, &[])?;
    w.core.describe_parsed_in_txn(s, t, &b)?;
    Ok((r, b))
}

fn exec_portal<'a>(
    w: &'a World,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    portal: &Portal,
) -> String {
    let r = w
        .core
        .execute_prepared_in_txn(&ctx("alice"), s, t, &portal.0, &portal.1);
    format!("{} [{:?}]", norm(shown(&r)), t.status())
}

/// 基準: DDL を確定させた世界の Tx の簡易クエリ。
fn oracle(name: &str) -> String {
    let w = world(&format!("s4049w-oracle-{name}"));
    seed(&w, true, false);
    let mut s = operator("alice");
    let mut t = begin_with_ddl(&w, &mut s, false);
    let r = run(&w.core, "alice", &mut s, &mut t, form(name));
    format!("{} [{:?}]", norm(shown(&r)), t.status())
}

fn ddl_world(label: &str) -> (World, SessionState) {
    let w = world(label);
    seed(&w, false, false);
    (w, operator("alice"))
}

/// 巻き戻された列 `extra` が、段のどこか（形によって refresh・Bind・Execute）で `42703` になり、Execute は成功しない。
fn hides_extra(name: &str, st: &Stages) -> bool {
    if name == "delete-using" {
        // この形は `extra` を名指ししないので、巻き戻しの影響を受けず基準と同じ結果になる。
        return st.execute == oracle(name);
    }
    [&st.parse, &st.refresh, &st.bind, &st.execute]
        .iter()
        .any(|x| x.starts_with("42703"))
        && !st.execute.starts_with("EXPLAIN")
}

const FIXED_PORTAL: &str = "0A000: not supported inside an explicit transaction: the portal was bound before DDL in this transaction; bind it again";

/// COMMIT の後: DDL の窓で Parse した文を次の Tx で Bind し直すと、簡易クエリ（基準）と一致する。
#[test]
fn prepared_statement_after_commit_matches_the_oracle() {
    for name in NAMES {
        let (w, mut s) = ddl_world(&format!("s4049w-commit-{name}"));
        let mut t = begin_with_ddl(&w, &mut s, true);
        let p = parse(&w, &s, &t, form(name));
        assert!(p.is_ok(), "{name}");
        ok(&w.core, "alice", &mut s, &mut t, "COMMIT");
        // 次の Tx（DDL は確定済み）。
        let mut t2 = begin_with_ddl(&w, &mut s, false);
        let st = stages(&w, "alice", &mut s, &mut t2, &p, &[]);
        assert_eq!(st.execute, oracle(name), "{name}: {st:?}");
        assert_eq!(st.describe_s, st.describe_p, "{name}");
    }
}

/// ROLLBACK の後: 同じ Tx で足した列を名指しする準備済み文は、次の Tx の refresh で `42703`（古い列で通らない）。
/// ROLLBACK 前に Bind した portal を次の Tx で Execute しても、DDL 済みの世界の結果にならない。
#[test]
fn rolled_back_ddl_is_not_resurrected_by_prepared_statements_or_portals() {
    for name in NAMES {
        let (w, mut s) = ddl_world(&format!("s4049w-rollback-{name}"));
        let mut t = begin_with_ddl(&w, &mut s, true);
        let p = parse(&w, &s, &t, form(name));
        let portal = bind_portal(&w, &s, &t, p.as_ref().expect("parse")).expect("bind");
        ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK");
        let mut t2 = begin_with_ddl(&w, &mut s, false);
        let st = stages(&w, "alice", &mut s, &mut t2, &p, &[]);
        assert!(hides_extra(name, &st), "{name}: {st:?}");
        let _ = run(&w.core, "alice", &mut s, &mut t2, "ROLLBACK");
        // 古い portal: 版ゲートの固定文言で拒否され（全形で同じ。delete-using も例外にしない）、実行されない。
        // 無関係なエラーや成功を許容しない。
        let mut t3 = begin_with_ddl(&w, &mut s, false);
        let out = exec_portal(&w, &mut s, &mut t3, &portal);
        assert_eq!(
            out,
            format!("{FIXED_PORTAL} [Failed]"),
            "{name}: stale portal must be refused by the version gate"
        );
        let _ = run(&w.core, "alice", &mut s, &mut t3, "ROLLBACK");
        let mut other = operator("alice");
        let rows = shown(&w.core.execute_sql_in_session(
            &ctx("alice"),
            &mut other,
            "SELECT id, n, body FROM t ORDER BY id",
        ));
        assert_eq!(rows, "SELECT 3 [1,10,a;2,20,b;3,30,c]", "{name}");
    }
}

/// DDL の前の SAVEPOINT への `ROLLBACK TO`: 窓で Parse した文の refresh は `42703`、同じ DDL を積み直すと基準と一致する。
/// その前に Bind した portal は、DDL を積み直した後は版ゲートの固定文言の `0A000`。
// intentional: docs/design/explicit-transaction.md
// 意図的な差の記録は同ファイルの「#3822 の実装記録」。
#[test]
fn rollback_to_before_ddl_hides_the_column_and_restacking_matches_the_oracle() {
    for name in NAMES {
        let (w, mut s) = ddl_world(&format!("s4049w-rbto-before-{name}"));
        let mut t = w.core.new_session_transaction();
        ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
        ok(&w.core, "alice", &mut s, &mut t, "SAVEPOINT sp");
        ok(&w.core, "alice", &mut s, &mut t, DDL);
        let p = parse(&w, &s, &t, form(name));
        let portal = bind_portal(&w, &s, &t, p.as_ref().expect("parse")).expect("bind");
        ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK TO sp");
        let st = stages(&w, "alice", &mut s, &mut t, &p, &[]);
        assert!(hides_extra(name, &st), "{name}: {st:?}");
        // 失敗した段が Execute なら Tx は `Failed`。同じ SAVEPOINT へ戻せば復帰する。
        ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK TO sp");
        let r = run(&w.core, "alice", &mut s, &mut t, "SELECT 1");
        assert!(r.is_ok(), "{name}: {}", shown(&r));
        // 積み直し。
        ok(&w.core, "alice", &mut s, &mut t, DDL);
        let again = stages(&w, "alice", &mut s, &mut t, &p, &[]);
        assert_eq!(again.execute, oracle(name), "{name}: {again:?}");
        // 古い portal（DDL の前の SAVEPOINT より後に Bind したものだが、積み直しの前の世代）。
        let out = exec_portal(&w, &mut s, &mut t, &portal);
        assert!(
            out.starts_with(FIXED_PORTAL) || out.starts_with("42703"),
            "{name}: {out}"
        );
    }
}

/// DDL の後の SAVEPOINT への `ROLLBACK TO`: Bind し直した文は基準と一致する。SAVEPOINT の後の ANALYZE の書き込みは取り消され、
/// 前の書き込みは残る。`ROLLBACK TO` の前に Bind した portal は版ゲートの固定文言で拒否される。
// intentional: docs/design/explicit-transaction.md
// 意図的な差の記録は同ファイルの「#3822 の実装記録」。
#[test]
fn rollback_to_after_ddl_keeps_the_ddl_and_undoes_later_writes() {
    for name in NAMES {
        let (w, mut s) = ddl_world(&format!("s4049w-rbto-after-{name}"));
        let mut t = begin_with_ddl(&w, &mut s, true);
        ok(&w.core, "alice", &mut s, &mut t, "SAVEPOINT sp");
        let p = parse(&w, &s, &t, form(name));
        let portal = bind_portal(&w, &s, &t, p.as_ref().expect("parse")).expect("bind");
        let st = stages(&w, "alice", &mut s, &mut t, &p, &[]);
        assert_eq!(st.execute, oracle(name), "{name}: {st:?}");
        ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK TO sp");
        // DDL は残る: 列 `extra` は読め、書き込みは取り消されている。
        let rows = shown(&run(&w.core, "alice", &mut s, &mut t, READ_T));
        assert_eq!(
            rows, "SELECT 3 [1,10,a,NULL;2,20,b,NULL;3,30,c,NULL]",
            "{name}"
        );
        let st2 = stages(&w, "alice", &mut s, &mut t, &p, &[]);
        assert_eq!(
            st2.execute,
            oracle(name),
            "{name}: re-run after ROLLBACK TO"
        );
        // SAVEPOINT の後に Bind した portal でも、`ROLLBACK TO` は版を進めるため、Execute は版ゲートの固定文言（古い portal を
        // 通さない）。Bind し直せば基準と一致する。
        let out = exec_portal(&w, &mut s, &mut t, &portal);
        assert_eq!(out, format!("{FIXED_PORTAL} [Failed]"), "{name}");
        ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK TO sp");
        let fresh = bind_portal(&w, &s, &t, p.as_ref().expect("parse")).expect("rebind");
        assert_eq!(
            exec_portal(&w, &mut s, &mut t, &fresh),
            oracle(name),
            "{name}"
        );
    }
    // SAVEPOINT の前の書き込みは残る（ANALYZE の `UPDATE ... FROM`）。
    let (w, mut s) = ddl_world("s4049w-rbto-keep");
    let mut t = begin_with_ddl(&w, &mut s, true);
    let p = parse(&w, &s, &t, form("update-from"));
    let st = stages(&w, "alice", &mut s, &mut t, &p, &[]);
    assert!(st.execute.ends_with("[InTransaction]"), "{st:?}");
    ok(&w.core, "alice", &mut s, &mut t, "SAVEPOINT sp");
    ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK TO sp");
    let rows = shown(&run(&w.core, "alice", &mut s, &mut t, READ_T));
    assert_eq!(rows, "SELECT 3 [1,10,a,ua;2,20,b,del;3,30,c,NULL]");
}

/// 拡張クエリの Execute が失敗して `Failed` になった後、`ROLLBACK TO` で `InTransaction` に戻り、同じ文の再送が基準と一致する。
/// 閉じる状態（名前を消す DDL とロールの DDL の同居）の後に失敗した形は、`ROLLBACK TO` で復帰して基準と一致する。
// intentional: docs/design/explicit-transaction.md
#[test]
fn failed_extended_execute_recovers_via_rollback_to() {
    let mut failed = 0;
    for name in NAMES {
        let (w, mut s) = ddl_world(&format!("s4049w-failed-{name}"));
        let mut t = begin_with_ddl(&w, &mut s, true);
        ok(&w.core, "alice", &mut s, &mut t, "SAVEPOINT sp");
        // 名前を消す DDL とロール系の DDL の同居の後は、同じ Tx の `EXPLAIN` が固定文言の `0A000` で `Failed` になる。
        ok(&w.core, "alice", &mut s, &mut t, "CREATE ROLE rx");
        ok(
            &w.core,
            "alice",
            &mut s,
            &mut t,
            "ALTER TABLE t RENAME TO t_rn",
        );
        ok(
            &w.core,
            "alice",
            &mut s,
            &mut t,
            "ALTER TABLE t_rn RENAME TO t",
        );
        let p = parse(&w, &s, &t, form(name));
        let st = stages(&w, "alice", &mut s, &mut t, &p, &[]);
        if !st.execute.starts_with("0A000") {
            assert_eq!(st.execute, oracle(name), "{name}: {st:?}");
            continue;
        }
        failed += 1;
        assert!(st.execute.ends_with("[Failed]"), "{name}: {st:?}");
        ok(&w.core, "alice", &mut s, &mut t, "ROLLBACK TO sp");
        assert_eq!(
            format!("{:?}", t.status()),
            "InTransaction",
            "{name}: recovered"
        );
        let st = stages(&w, "alice", &mut s, &mut t, &p, &[]);
        assert_eq!(st.execute, oracle(name), "{name}: {st:?}");
    }
    assert!(failed > 0);
}
