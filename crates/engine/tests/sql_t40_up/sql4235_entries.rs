//! `CASCADE` の後の参照を、暗黙 Tx（複数文メッセージ）・簡易クエリの COPY・EXPLAIN・拡張クエリで固定する
//! （SQL-80 のポインタ、Issue #4235。設計記録: `docs/design/explicit-transaction.md`「#4235 の実装記録」）。
//!
//! 比較対象の世界・明示 Tx・暗黙 Tx の 3 つで簡約表示と確定後の状態が一致することを `observe` が確かめ、
//! 先頭の応答の絶対値（SQLSTATE・件数・行）を固定する。

use crate::sql3737_common::brief;
use crate::sql3737_txn_update_delete_triggers::{ddl_session, tx};
use crate::sql4196_common::{bind, execute, observe, parse, state, world, Kind};
use crate::sql4235_common::*;

macro_rules! kind {
    ($name:expr, $cascade:expr) => {
        Kind {
            name: $name,
            setup: SETUP,
            ddl: &[$cascade],
            probe: "SELECT id FROM u ORDER BY id",
            old_probe: "SELECT id FROM mvu ORDER BY id",
        }
    };
}

const K_DIRECT: Kind = kind!("casc-direct", CASCADE_VIEW_DIRECT);
const K_VIA: Kind = kind!("casc-via", CASCADE_VIEW_VIA_VIEW);
const K_TABLE: Kind = kind!("casc-table", CASCADE_TABLE);

/// `(文, 先頭の応答の接頭辞（全形共通）)`。
const CASES: &[(&str, &str)] = &[
    ("SELECT id FROM u ORDER BY id", "ROWS [7;8]"),
    ("SELECT id FROM mvu ORDER BY id", "ROWS [7;8]"),
    ("SELECT id FROM vu ORDER BY id", "ROWS [7;8]"),
    ("INSERT INTO u (id, body) VALUES (9, 'z')", "Insert("),
    ("UPDATE u SET body = 'q' WHERE id = 7", "UPDATE 1"),
    ("DELETE FROM u WHERE id = 8", "DELETE 1"),
    ("TRUNCATE u", "Truncate"),
    ("EXPLAIN SELECT id FROM u", "Explain("),
    ("EXPLAIN ANALYZE SELECT id FROM u", "Explain("),
    ("COPY u (id, body) FROM STDIN\n61\ta\n", "COPY 1"),
    ("COPY u TO STDOUT", "COPY 2 Text"),
    ("COPY (SELECT id FROM u) TO STDOUT", "COPY 2 Text"),
    ("COPY (SELECT id FROM mvu) TO STDOUT", "42601"),
];

/// 消えた matview・表を指す文はどの形でも `42P01` で全体が戻る（対象ごとに消える形が違うので、形ごとに期待を持つ）。
const GONE_CASES: &[(&str, &str)] = &[
    ("SELECT id FROM mv", "mv"),
    ("SELECT id FROM mvv", "mvv"),
    ("SELECT id FROM mvd", "mvd"),
    ("COPY mv TO STDOUT", "mv"),
    ("COPY (SELECT id FROM mv) TO STDOUT", "mv"),
    ("COPY mvv TO STDOUT", "mvv"),
    ("EXPLAIN SELECT id FROM mv", "mv"),
    ("INSERT INTO mv (id) VALUES (1)", "mv"),
];

#[test]
fn live_references_are_accepted_through_every_entry() {
    for k in [&K_DIRECT, &K_VIA, &K_TABLE] {
        for (q, prefix) in CASES {
            let (got, _) = observe(k, None, &[q], true);
            assert!(got[0].starts_with(prefix), "{}: {q}: {got:?}", k.name);
            let end = if prefix.starts_with("42") {
                "ABORT"
            } else {
                "COMMIT"
            };
            assert_eq!(got.last().map(String::as_str), Some(end), "{q}");
        }
    }
}

#[test]
fn gone_references_are_rejected_with_42p01_and_roll_the_message_back() {
    for (k, (_, _, gone)) in [&K_DIRECT, &K_VIA, &K_TABLE].into_iter().zip(FORMS) {
        for (q, name) in GONE_CASES {
            let (got, _) = observe(k, None, &[q], true);
            if gone.contains(name) {
                assert!(got[0].starts_with("42P01"), "{}: {q}: {got:?}", k.name);
                assert_eq!(got.last().map(String::as_str), Some("ABORT"), "{q}");
            } else {
                // 残る matview も matview 自体の制約（書き込み・COPY 不可）で拒否されうるが、`42P01` にはならない。
                assert!(!got[0].starts_with("42P01"), "{}: {q}: {got:?}", k.name);
            }
        }
    }
}

/// 生存側と消えた側を 1 メッセージに並べても 3 つの世界で一致する。消えた側を含めば全体が戻る。
#[test]
fn several_references_in_one_message_match() {
    let (got, st) = observe(
        &K_TABLE,
        None,
        &[
            "INSERT INTO u (id, body) VALUES (9, 'z')",
            "SELECT id FROM mvu",
            "COPY u (id, body) FROM STDIN\n61\ta\n",
        ],
        true,
    );
    assert_eq!(got.last().map(String::as_str), Some("COMMIT"), "{got:?}");
    assert_eq!(st, "7;8;9;61");
    let (got, _) = observe(
        &K_TABLE,
        None,
        &[
            "INSERT INTO u (id, body) VALUES (9, 'z')",
            "SELECT id FROM mv",
        ],
        true,
    );
    assert!(got[1].starts_with("42P01"), "{got:?}");
    assert_eq!(got.last().map(String::as_str), Some("ABORT"));
}

/// 拡張クエリ。CASCADE の後に Parse・Bind・Execute した生存側の読み・書き込みは受理され、消えた側は `42P01`。
#[test]
fn extended_query_after_cascade_accepts_live_and_rejects_gone() {
    for (k, (_, cascade, gone)) in [&K_DIRECT, &K_VIA, &K_TABLE].into_iter().zip(FORMS) {
        let (core, _g) = world(&format!("sql4235-ext-{}", k.name), k, false, false);
        let mut s = ddl_session();
        let mut txn = core.new_session_transaction();
        tx(&core, "alice", &mut s, &mut txn, "BEGIN").expect("begin");
        tx(&core, "alice", &mut s, &mut txn, cascade).expect("cascade");
        for (q, want) in [
            ("SELECT id FROM mvu ORDER BY id", "ROWS [7;8]"),
            ("INSERT INTO u (id, body) VALUES ($1, 'e')", "Insert("),
        ] {
            let p = parse(&core, &s, &txn, q).expect("parse");
            let vals: Vec<Option<Vec<u8>>> = if q.contains("$1") {
                vec![Some(b"70".to_vec())]
            } else {
                vec![]
            };
            let portal = bind(&core, &s, &txn, &p, &vals).expect("bind");
            let r = execute(&core, &mut s, &mut txn, &portal);
            assert!(
                brief(&r).starts_with(want),
                "{}: {q}: {}",
                k.name,
                brief(&r)
            );
        }
        for name in gone {
            let q = format!("SELECT id FROM {name}");
            let err = parse(&core, &s, &txn, &q)
                .and_then(|p| bind(&core, &s, &txn, &p, &[]))
                .err()
                .unwrap_or_else(|| panic!("{}: {q} was accepted", k.name));
            assert_eq!(err.wire_code(), "42P01", "{}: {q}", k.name);
        }
        tx(&core, "alice", &mut s, &mut txn, "ROLLBACK").expect("rollback");
        assert_eq!(state(&core, k.probe), "7;8", "{}", k.name);
    }
}

// intentional: docs/design/explicit-transaction.md
#[test]
fn portal_bound_before_cascade_is_rejected_with_the_fixed_message() {
    for (k, (_, cascade, _)) in [&K_DIRECT, &K_VIA, &K_TABLE].into_iter().zip(FORMS) {
        let (core, _g) = world(&format!("sql4235-portal-{}", k.name), k, false, false);
        let mut s = ddl_session();
        let mut txn = core.new_session_transaction();
        tx(&core, "alice", &mut s, &mut txn, "BEGIN").expect("begin");
        let p = parse(&core, &s, &txn, "SELECT id FROM mvu").expect("parse");
        let portal = bind(&core, &s, &txn, &p, &[]).expect("bind");
        tx(&core, "alice", &mut s, &mut txn, cascade).expect("cascade");
        let err = execute(&core, &mut s, &mut txn, &portal).expect_err("stale portal");
        assert_eq!(err.wire_code(), "0A000", "{}", k.name);
        assert!(
            err.to_string().contains("bound before DDL"),
            "{}: {err}",
            k.name
        );
        txn.fail();
        tx(&core, "alice", &mut s, &mut txn, "ROLLBACK").expect("rollback");
        assert_eq!(state(&core, k.probe), "7;8", "{}", k.name);
    }
}

const K_SCHEMA: Kind = Kind {
    name: "casc-schema",
    setup: &[
        "CREATE SCHEMA s",
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
        "INSERT INTO s.t (id, body) VALUES (1, 'x')",
        "CREATE MATERIALIZED VIEW s.m AS SELECT id FROM s.t",
    ],
    ddl: &["DROP TABLE s.t CASCADE"],
    probe: "SELECT id FROM s.t ORDER BY id",
    old_probe: "SELECT id FROM s.m ORDER BY id",
};

/// SCHEMA 配下の表の `DROP TABLE ... CASCADE` が matview に届く形は受理される（Issue #3703）。COMMIT で表も matview も
/// 消え、ROLLBACK では両方が戻る。
#[test]
fn schema_cascade_reaching_a_matview_is_accepted_in_an_explicit_tx() {
    for commit in [false, true] {
        let (core, _g) = world("sql4235-schema", &K_SCHEMA, false, false);
        let before = state(&core, K_SCHEMA.old_probe);
        let mut s = ddl_session();
        let mut t = core.new_session_transaction();
        tx(&core, "alice", &mut s, &mut t, "BEGIN").expect("begin");
        tx(&core, "alice", &mut s, &mut t, "DROP TABLE s.t CASCADE").expect("cascade is accepted");
        tx(
            &core,
            "alice",
            &mut s,
            &mut t,
            if commit { "COMMIT" } else { "ROLLBACK" },
        )
        .expect("end");
        if commit {
            assert!(state(&core, K_SCHEMA.old_probe).contains("42P01"));
            assert!(state(&core, K_SCHEMA.probe).contains("42P01"));
        } else {
            assert_eq!(state(&core, K_SCHEMA.old_probe), before);
        }
    }
}
