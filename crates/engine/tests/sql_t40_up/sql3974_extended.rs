//! DDL を積んだ Tx のビュー書き込みは拡張クエリ（Describe・Bind・Execute）では閉じたまま（SQL-80・TABLE-43 のポインタ、
//! Issue #3974）。DDL の前に Parse した文も後に Parse した文も固定文言の `0A000` で、書き込みは残らず、Describe は
//! 確定済みカタログから列を公告しない。

use std::sync::Arc;

use engine::sql::transaction::TransactionStatus;

use crate::sql3743_common::{ctx, ok, operator, run};
use crate::sql3769_common::built;
use crate::sql3974_common::read;

const FIXED: &str = "this statement is not supported after DDL inside a transaction block yet";
const STMTS: [&str; 4] = [
    "INSERT INTO vw (id, body) VALUES (10, 'n') RETURNING id",
    "INSERT INTO vw (id, body) VALUES (10, 'n')",
    "UPDATE vw SET body = 'x' WHERE id = 1",
    "DELETE FROM vw WHERE id = 2",
];

// tracked: #3691
#[test]
fn describe_bind_and_execute_are_closed_before_and_after_the_ddl() {
    for (n, sql) in STMTS.iter().enumerate() {
        for parse_before_ddl in [true, false] {
            let w = built(&format!("e3974-{n}-{parse_before_ddl}"), &[]);
            let mut s = operator("alice");
            let mut t = w.core.new_session_transaction();
            ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
            let early = parse_before_ddl.then(|| {
                Arc::new(
                    w.core
                        .parse_sql_prepared_with_declared_in_txn(&s, &t, sql, &[])
                        .expect("parse before ddl"),
                )
            });
            ok(
                &w.core,
                "alice",
                &mut s,
                &mut t,
                "ALTER TABLE u ADD COLUMN extra TEXT",
            );
            let prepared = match early {
                Some(p) => p,
                None => Arc::new(
                    w.core
                        .parse_sql_prepared_with_declared_in_txn(&s, &t, sql, &[])
                        .expect("parse after ddl"),
                ),
            };
            // Describe(S) は列を公告せず、固定文言で拒否される。
            let described = w.core.describe_prepared_in_txn(&s, &t, &prepared);
            let err = described
                .err()
                .unwrap_or_else(|| panic!("{sql} / early={parse_before_ddl}: describe was open"));
            assert_eq!(err.wire_code(), "0A000", "{sql}");
            assert!(err.to_string().contains(FIXED), "{sql}: {err}");
            // Describe は拒否され、列を公告しない。
            let refreshed = w.core.refresh_prepared_in_txn(&s, &t, &prepared);
            let mut errors = Vec::new();
            match refreshed {
                Err(e) => errors.push(("refresh", e)),
                Ok(refreshed) => match w.core.bind_refreshed_in_txn(&s, &t, &refreshed, &[]) {
                    Err(e) => errors.push(("bind", e)),
                    Ok(parsed) => {
                        if let Err(e) = w.core.describe_parsed_in_txn(&s, &t, &parsed) {
                            errors.push(("describe", e));
                        }
                        // Describe を飛ばした Execute も閉じる。
                        match w.core.execute_prepared_in_txn(
                            &ctx("alice"),
                            &mut s,
                            &mut t,
                            &refreshed,
                            &parsed,
                        ) {
                            Err(e) => errors.push(("execute", e)),
                            Ok(o) => panic!("{sql}: executed: {o:?}"),
                        }
                    }
                },
            }
            assert!(!errors.is_empty(), "{sql}");
            for (stage, e) in &errors {
                assert_eq!(e.wire_code(), "0A000", "{sql} / {stage}");
                assert!(e.to_string().contains(FIXED), "{sql} / {stage}: {e}");
            }
            assert_ne!(t.status(), TransactionStatus::Idle);
            let _ = run(&w.core, "alice", &mut s, &mut t, "COMMIT");
            assert_eq!(
                read(&w, "alice", "SELECT id, body FROM u ORDER BY id"),
                "ROWS [1,a;2,b;3,c]",
                "{sql}"
            );
        }
    }
}
