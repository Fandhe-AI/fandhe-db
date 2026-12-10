//! `CASCADE` で道連れに消えた matview の索引名への書き込みの SQLSTATE を、比較対象の世界との一致と絶対値で固定する
//! （SQL-80 のポインタ、Issue #4237。設計記録: `docs/design/explicit-transaction.md`「#4237 の実装記録」）。

use crate::sql3737_txn_update_delete_triggers::{ddl_session, tx};
use crate::sql4196_common::{bind, observe, parse, state};
use crate::sql4237_common::*;

/// 3 つの世界（比較対象・明示 Tx・暗黙 Tx）で応答・終端・確定後の状態が一致し、消えた索引名は全文で `42P01`。
#[test]
fn gone_index_names_are_undefined_table_in_every_world() {
    for (label, k, _, gone) in FORMS {
        for x in gone {
            for tpl in STMTS {
                let q = stmt(tpl, x);
                let (got, _) = observe(k, None, &[&q], true);
                assert_eq!(got.len(), 2, "{label}: {q}: {got:?}");
                assert_eq!(
                    got[0],
                    format!("42P01: undefined table: {x}"),
                    "{label}: {q}"
                );
                assert_eq!(got[1], "ABORT", "{label}: {q}");
            }
        }
    }
}

/// 生き残る索引は DDL の前後で変わらない（DML は `42809`、`COPY` は `42P01`）。
#[test]
fn surviving_index_name_keeps_its_response() {
    let x = SURVIVING_INDEX;
    for (label, k, _, _) in FORMS {
        for tpl in STMTS {
            let q = stmt(tpl, x);
            let (got, _) = observe(k, None, &[&q], true);
            let want = if tpl.starts_with("COPY") {
                format!("42P01: undefined table: {x}")
            } else {
                format!("42809: wrong object type: {x}")
            };
            assert_eq!(got, vec![want, "ABORT".to_string()], "{label}: {q}");
        }
    }
}

/// 拡張クエリ。CASCADE の後に Parse した書き込みは、消えた索引名なら `42P01`、生きた索引名なら `42809`。
#[test]
fn extended_query_after_cascade() {
    for (label, k, cascade, gone) in FORMS {
        let (core, _g) =
            crate::sql4196_common::world(&format!("sql4237-ext-{label}"), k, false, false);
        let mut s = ddl_session();
        let mut txn = core.new_session_transaction();
        tx(&core, "alice", &mut s, &mut txn, "BEGIN").expect("begin");
        tx(&core, "alice", &mut s, &mut txn, cascade).expect("cascade");
        let cases = gone
            .iter()
            .map(|x| (*x, "42P01"))
            .chain([(SURVIVING_INDEX, "42809")]);
        for (x, want) in cases {
            for tpl in &STMTS[..4] {
                let q = stmt(tpl, x);
                let err = parse(&core, &s, &txn, &q)
                    .and_then(|p| bind(&core, &s, &txn, &p, &[]))
                    .err()
                    .unwrap_or_else(|| panic!("{label}: {q} was accepted"));
                assert_eq!(err.wire_code(), want, "{label}: {q}: {err}");
                assert!(err.to_string().contains(x), "{label}: {q}: {err}");
            }
        }
        tx(&core, "alice", &mut s, &mut txn, "ROLLBACK").expect("rollback");
        assert_eq!(state(&core, k.probe), "7;8", "{label}");
    }
}

/// `ROLLBACK TO` で CASCADE より前へ戻すと索引が復活し、消えた索引名は DDL 前と同じ `42809` に戻る。
/// CASCADE の後に取った savepoint へ戻しても `42P01` のまま。
#[test]
fn rollback_to_restores_the_index_names() {
    for (label, k, cascade, gone) in FORMS {
        let (core, _g) =
            crate::sql4196_common::world(&format!("sql4237-rb-{label}"), k, false, false);
        let mut s = ddl_session();
        let mut txn = core.new_session_transaction();
        let q = stmt(STMTS[0], gone[0]);
        let run = |s: &mut _, txn: &mut _, sql: &str| {
            crate::sql3782_common::tag(&tx(&core, "alice", s, txn, sql))
        };
        assert_eq!(run(&mut s, &mut txn, "BEGIN"), "ok Begin");
        assert!(run(&mut s, &mut txn, "SAVEPOINT a").starts_with("ok"));
        assert!(run(&mut s, &mut txn, cascade).starts_with("ok"));
        assert!(run(&mut s, &mut txn, "SAVEPOINT b").starts_with("ok"));
        assert!(run(&mut s, &mut txn, &q).starts_with("42P01"), "{label}");
        assert!(
            run(&mut s, &mut txn, "ROLLBACK TO b").starts_with("ok"),
            "{label}"
        );
        assert!(
            run(&mut s, &mut txn, &q).starts_with("42P01"),
            "{label}: after b"
        );
        assert!(run(&mut s, &mut txn, "ROLLBACK TO b").starts_with("ok"));
        assert!(
            run(&mut s, &mut txn, "ROLLBACK TO a").starts_with("ok"),
            "{label}"
        );
        let r = run(&mut s, &mut txn, &q);
        assert!(r.starts_with("42809"), "{label}: {r}");
        let _ = run(&mut s, &mut txn, "ROLLBACK");
        assert_eq!(state(&core, k.probe), "7;8", "{label}");
    }
}
