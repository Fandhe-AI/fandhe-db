//! Tx 内の `DROP SCHEMA`・`ALTER SCHEMA ... RENAME TO`（`schema_reshaped`）の後の SELECT・DML・EXPLAIN・COPY の拒否の固定
//! （SQL-80・TABLE-27 のポインタ、Issue #4038。親 #3700。設計記録: `docs/design/explicit-transaction.md`「#4038 の実装記録」）。
//!
//! 入口は簡易クエリ・拡張クエリ（DDL の後に Parse）・拡張クエリ（DDL の前に Parse）。固定文言は名前・存在・件数を含まない。

use std::sync::Arc;

use engine::sql::allowlist::SqlSurfaceError;

use crate::sql3723_txn_extended_copy::{begin_extended, bind_copy, rebind};
use crate::sql3748_common::{auto, base_world, ctx, session_for, tx_as, tx_ok, verdict, wire_ext};

pub(crate) const SCHEMA_TEXT: &str = "0A000|not supported inside an explicit transaction: this statement is not supported after SCHEMA DDL inside a transaction block yet";
pub(crate) const COPY_TEXT: &str = "0A000|not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Entry {
    Simple,
    ExtAfter,
    ExtBefore,
}

pub(crate) const ENTRIES: [Entry; 3] = [Entry::Simple, Entry::ExtAfter, Entry::ExtBefore];

fn copy_verdict<R>(r: Result<R, SqlSurfaceError>) -> String {
    match r {
        Ok(_) => "COPY-OK".to_string(),
        Err(e) => format!("{}|{e}", e.wire_code()),
    }
}

/// `ddl` を積んだ Tx で `stmt` を流した表示（Tx の状態つき）。`with_others` は bob・carol の同名 SCHEMA の有無。
pub(crate) fn observe(
    label: &str,
    with_others: bool,
    ddl: &str,
    stmt: &str,
    entry: Entry,
) -> String {
    let (core, _g) = base_world(label, with_others);
    if with_others {
        // 対象と同名の SCHEMA（改名先 s9 を含む）を bob・carol にも用意し、存在の有無が応答へ漏れないことを比べる。
        for who in ["bob", "carol"] {
            for q in [
                "CREATE SCHEMA s0",
                "CREATE SCHEMA se",
                "CREATE SCHEMA s9",
                "CREATE TABLE s0.t (id BIGINT PRIMARY KEY, body TEXT)",
                "CREATE TABLE s9.t (id BIGINT PRIMARY KEY, body TEXT)",
            ] {
                auto(&core, who, q);
            }
        }
    }
    let mut s = session_for("alice");
    let mut t = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut t, "BEGIN");
    let is_copy = stmt.starts_with("COPY");
    let pre = if entry == Entry::ExtBefore {
        match core.parse_sql_prepared_with_declared_in_txn(&s, &t, stmt, &[]) {
            Ok(p) => Some(Arc::new(p)),
            Err(e) => return format!("parse {}|{e}", e.wire_code()),
        }
    } else {
        None
    };
    tx_ok(&core, &mut s, &mut t, ddl);
    let out = if is_copy {
        if entry == Entry::Simple {
            copy_verdict(core.begin_copy_in_txn(&ctx("alice"), &s, &mut t, stmt))
        } else {
            let bound = match &pre {
                Some(p) => rebind(&core, &s, &t, p),
                None => bind_copy(&core, &s, &t, stmt),
            };
            match bound {
                Err(e) => format!("{}|{e}", e.wire_code()),
                Ok(p) => copy_verdict(begin_extended(
                    &core,
                    "alice",
                    &mut s,
                    &mut t,
                    &p,
                    stmt,
                    Some(&p.0),
                )),
            }
        }
    } else if let Some(p) = pre {
        let r = (|| {
            let refreshed = core.refresh_prepared_in_txn(&s, &t, &p)?;
            let parsed = core.bind_refreshed_in_txn(&s, &t, &refreshed, &[])?;
            core.describe_parsed_in_txn(&s, &t, &parsed)?;
            core.execute_prepared_in_txn(&ctx("alice"), &mut s, &mut t, &refreshed, &parsed)
        })();
        verdict(&r)
    } else if entry == Entry::Simple {
        verdict(&tx_as(&core, "alice", &mut s, &mut t, stmt))
    } else {
        verdict(&wire_ext(&core, "alice", &mut s, &mut t, stmt))
    };
    format!("{out} [{:?}]", t.status())
}

/// 公開の無関係な表 `t` を指す文（名前解決が失敗しない形）。SCHEMA の文言で閉じる。
pub(crate) const STMTS: &[&str] = &[
    "SELECT id FROM t",
    "SELECT 1",
    "SELECT current_schema()",
    "INSERT INTO t (id, body) VALUES (9, 'n')",
    "UPDATE t SET body = 'u' WHERE id = 1",
    "DELETE FROM t WHERE id = 1",
    "TRUNCATE t",
    "INSERT INTO t (id, body) SELECT id + 100, body FROM t",
    "EXPLAIN SELECT id FROM t",
    "EXPLAIN ANALYZE SELECT id FROM t",
    "EXPLAIN INSERT INTO t (id, body) VALUES (9, 'n')",
];
pub(crate) const COPY_STMTS: &[&str] = &[
    "COPY t (id, body) FROM STDIN USING OPERATION_ID 'c4038'",
    "COPY t TO STDOUT",
];

fn closed(text: &str) -> String {
    format!("{text} [Failed]")
}

fn assert_matrix(ddl: &str) {
    for e in ENTRIES {
        for stmt in STMTS {
            let got = observe("sql4038-m", true, ddl, stmt, e);
            assert_eq!(got, closed(SCHEMA_TEXT), "{ddl}: {stmt}: {e:?}");
        }
        for stmt in COPY_STMTS {
            let got = observe("sql4038-c", true, ddl, stmt, e);
            assert_eq!(got, closed(COPY_TEXT), "{ddl}: {stmt}: {e:?}");
        }
    }
}

/// `DROP SCHEMA ... CASCADE`・`ALTER SCHEMA ... RENAME TO` の後は、すべての文・入口で固定文言で閉じる。
// intentional: docs/design/explicit-transaction.md
#[test]
fn cascade_and_rename_follow_ups_are_rejected_with_the_fixed_text() {
    for ddl in [
        "DROP SCHEMA s0 CASCADE",
        "ALTER SCHEMA s0 RENAME TO s9",
        "ALTER SCHEMA se RENAME TO s9",
    ] {
        assert_matrix(ddl);
    }
}

/// 空の SCHEMA の `DROP SCHEMA`（RESTRICT）の後は受理し、無関係な表への文は DDL を積まない Tx と同じ結果になる。
// intentional: docs/design/explicit-transaction.md
#[test]
fn empty_drop_follow_ups_match_a_transaction_without_ddl() {
    // 解決に影響しない文を「DDL なし」の対照に使う（`observe` は `ddl` を必ず流す）。
    const NO_DDL: &str = "SET search_path TO public";
    for e in ENTRIES {
        for stmt in STMTS.iter().chain(COPY_STMTS) {
            let got = observe("sql4038-e", true, "DROP SCHEMA se", stmt, e);
            let want = observe("sql4038-eo", true, NO_DDL, stmt, e);
            assert_eq!(got, want, "{stmt}: {e:?}");
            assert!(!got.starts_with("0A000"), "{stmt}: {e:?}: {got}");
        }
    }
}

/// 旧名・新名・消えた SCHEMA の修飾名の実測値。名前を解決できない形は PG17 と同じ SQLSTATE（Tx の状態は入口で違う）。
// intentional: docs/design/explicit-transaction.md
#[test]
fn qualified_names_after_cascade_and_rename_are_pinned() {
    let o = |ddl: &str, stmt: &str, e| observe("sql4038-q", true, ddl, stmt, e);
    for e in ENTRIES {
        let old = o("ALTER SCHEMA s0 RENAME TO s9", "SELECT id FROM s0.t", e);
        assert_eq!(old, closed(SCHEMA_TEXT), "{e:?}");
    }
    let renamed = "ALTER SCHEMA s0 RENAME TO s9";
    let new = "SELECT id FROM s9.t";
    assert_eq!(
        o(renamed, new, Entry::Simple),
        "3F000|schema does not exist: s9 [Failed]"
    );
    assert_eq!(
        o(renamed, new, Entry::ExtAfter),
        "3F000|schema does not exist: s9 [InTransaction]"
    );
    assert_eq!(
        o(renamed, new, Entry::ExtBefore),
        "parse 3F000|schema does not exist: s9"
    );
    let cascade = "DROP SCHEMA s0 CASCADE";
    let gone = "SELECT id FROM s0.t";
    assert_eq!(
        o(cascade, gone, Entry::Simple),
        "42P01|undefined table: s0.t [Failed]"
    );
    for e in [Entry::ExtAfter, Entry::ExtBefore] {
        assert_eq!(
            o(cascade, gone, e),
            "42P01|undefined table: s0.t [InTransaction]"
        );
    }
}
