//! DDL を積んだ Tx のビュー経由の読み取りの表駆動の結合テスト（SQL-80 のポインタ、Issue #3769。設計記録:
//! `docs/design/explicit-transaction.md` の「#3769 の実装記録」）。
//!
//! 各ケースは「同じ DDL を先に確定させた世界の Tx」（世界 B。オラクル）と「DDL を同じ Tx に積んだ世界」（世界 A）で同じ文を
//! 流し、結果・コマンドタグ・SQLSTATE・文言・Tx の状態の一致を比べる。あわせて絶対値も固定する。入口は簡易クエリ・拡張クエリ
//! （Parse を DDL の後に置く形）・暗黙 Tx。閉じたままの形は固定文言の `0A000` を絶対値で固定する。

use crate::sql3743_common::Entry;
use crate::sql3769_common::pair;

const DDLS: [&str; 4] = [
    "ALTER TABLE u ADD COLUMN extra TEXT",
    "CREATE TABLE z (id BIGINT PRIMARY KEY)",
    "DROP TABLE w",
    "CREATE INDEX u_body ON u (body)",
];

const ENTRIES: [Entry; 3] = [Entry::Simple, Entry::Ext, Entry::Implicit];

const INSERTED_3: &str =
    "Insert(InsertOutcome { rows_affected: 3, incremental: None }) [InTransaction]";
const INSERTED_2: &str =
    "Insert(InsertOutcome { rows_affected: 2, incremental: None }) [InTransaction]";

/// 受理する形。`(文, 世界 B の絶対値)`。世界 A は全 DDL・全入口で世界 B と一致する。
const ACCEPTED: [(&str, &str); 15] = [
    ("SELECT id, body FROM vw ORDER BY id", "SELECT 3 [1,a;2,b;3,c] [InTransaction]"),
    ("SELECT id FROM vw WHERE id = 2", "SELECT 1 [2] [InTransaction]"),
    ("SELECT * FROM vw", "SELECT 3 [1,a;2,b;3,c] [InTransaction]"),
    ("SELECT id, body FROM vv", "SELECT 2 [1,a;2,b] [InTransaction]"),
    ("SELECT id, body FROM vc ORDER BY id", "SELECT 2 [2,b;3,c] [InTransaction]"),
    ("SELECT count(*) FROM vw", "SELECT 1 [3] [InTransaction]"),
    ("SELECT id FROM mv ORDER BY id", "SELECT 3 [1;2;3] [InTransaction]"),
    ("INSERT INTO t (id, body) SELECT id, body FROM vw", INSERTED_3),
    ("INSERT INTO t (id, body) SELECT id, body FROM vv", INSERTED_2),
    ("INSERT INTO t (id, body) SELECT id, body FROM mv", INSERTED_3),
    (
        "EXPLAIN SELECT id FROM vw",
        "EXPLAIN [scalar_plan: plain_scan;access_path: full_scan] [InTransaction]",
    ),
    (
        "EXPLAIN ANALYZE SELECT id FROM vw WHERE id = 1",
        "EXPLAIN [scalar_plan: index_primary_key;access_path: primary_key_lookup;actual_rows: 1;actual_loops: 1] [InTransaction]",
    ),
    (
        "EXPLAIN INSERT INTO t (id, body) SELECT id, body FROM vw",
        "EXPLAIN [insert;insert_source: select;on_conflict: none;returning: none;operation_id: none;-> select;     scalar_plan: plain_scan;     access_path: full_scan] [InTransaction]",
    ),
    (
        "EXPLAIN ANALYZE INSERT INTO t (id, body) SELECT id, body FROM vw",
        "EXPLAIN [insert;insert_source: select;on_conflict: none;returning: none;operation_id: none;actual_rows: 0;actual_loops: 1;-> select;     scalar_plan: plain_scan;     access_path: full_scan] [InTransaction]",
    ),
    (
        "WITH c AS (SELECT id FROM vw) SELECT id FROM c",
        "SELECT 3 [1;2;3] [InTransaction]",
    ),
];

/// 閉じたままの形（ビューを読む。オラクルは受理または別の拒否）。受け皿はビューを対象・元にする更新が #3691、
/// 副問い合わせ・集合演算・行ロックの内側のビューが #3533。
const VIEW_GATE: &str = "0A000: not supported inside an explicit transaction: reading a view after DDL inside a transaction block is not supported yet";
const CLOSED_VIEW_GATE: [&str; 3] = [
    "SELECT id FROM t WHERE id IN (SELECT id FROM vw)",
    "SELECT id FROM vw UNION SELECT id FROM t",
    "SELECT id FROM vw FOR UPDATE",
];
const CLOSED_UPDATE: &str = "0A000: not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet";

#[test]
fn accepted_view_reads_match_the_committed_ddl_oracle() {
    for (i, ddl) in DDLS.iter().enumerate() {
        let p = pair(&format!("m3769-{i}"), &[ddl]);
        for entry in ENTRIES {
            for (sql, want) in ACCEPTED {
                let a = p.observe_a(entry, sql);
                let b = p.observe_b(entry, sql);
                assert_eq!(a, b, "{ddl} / {entry:?} / {sql}");
                if i == 0 && entry == Entry::Simple {
                    assert_eq!(b, want, "{sql}");
                }
            }
        }
    }
}

// tracked: #3533, #3691
#[test]
fn closed_view_forms_stay_fixed_in_every_entry() {
    for (i, ddl) in DDLS.iter().enumerate() {
        let p = pair(&format!("c3769-{i}"), &[ddl]);
        for entry in ENTRIES {
            for sql in CLOSED_VIEW_GATE {
                // 拡張クエリの副問い合わせは DDL の有無によらず構文の段で `42601`。
                if entry == Entry::Ext && sql.contains("IN (SELECT") {
                    continue;
                }
                assert_eq!(
                    without_state(&p.observe_a(entry, sql)),
                    VIEW_GATE,
                    "{ddl} / {entry:?} / {sql}"
                );
            }
            // ビューへの `UPDATE` は、簡易クエリ・暗黙 Tx では Issue #3974 で受理（オラクルと一致）し、拡張クエリは閉じたまま。
            let update = "UPDATE vw SET body = 'x' WHERE id = 1";
            if entry == Entry::Ext {
                assert_eq!(
                    without_state(&p.observe_a(entry, update)),
                    CLOSED_UPDATE,
                    "{ddl} / {entry:?}"
                );
            } else {
                assert_eq!(
                    p.observe_a(entry, update),
                    p.observe_b(entry, update),
                    "{ddl} / {entry:?}"
                );
            }
        }
    }
}

/// 観測の末尾の Tx の状態（`[Failed]`・`[InTransaction]`）を除く。拡張クエリの Parse・Bind の拒否は Tx を失敗させない。
fn without_state(observed: &str) -> String {
    observed
        .rsplit_once(" [")
        .map_or(observed, |(head, _)| head)
        .to_string()
}

/// 束縛ロール（所有者）の主体: 世界 A が世界 B（オラクル）より広く通ることはない。受理した文は結果がオラクルと一致し、
/// オラクルが拒否する形は拒否のまま。
#[test]
fn bound_role_never_reads_more_than_the_oracle() {
    use crate::sql3743_common::{observe_one, owner};
    let p = pair("r3769", &[DDLS[0]]);
    let rejected =
        |o: &str| o.contains(": ") && !o.starts_with("SELECT") && !o.starts_with("EXPLAIN");
    for entry in [Entry::Simple, Entry::Implicit] {
        for sql in ACCEPTED.iter().map(|(s, _)| *s).chain(CLOSED_VIEW_GATE) {
            let mut sa = owner("alice");
            let a = observe_one(&p.a, "alice", entry, &mut sa, &p.ddls, &[], sql);
            let mut sb = owner("alice");
            let b = observe_one(&p.b, "alice", entry, &mut sb, &[], &[], sql);
            if !rejected(&a) {
                assert_eq!(a, b, "{entry:?} / {sql}");
            }
            if rejected(&b) {
                assert!(rejected(&a), "{entry:?} / {sql}: {a}");
            }
        }
    }
}

/// 閉じた区間（`with_view_reads` の外）での matview 経由の読みは、ビューと同じく固定文言の `0A000` で拒否する。
/// 確定済みの matview の列定義へ素通りさせない（fail-closed。Closed の扱いをビューと揃える）。
#[test]
fn closed_matview_read_is_rejected_like_a_view() {
    let p = pair("cm3769", &[DDLS[0]]);
    for entry in ENTRIES {
        for sql in [
            "CREATE TABLE cv AS SELECT id FROM vw",
            "CREATE TABLE cm AS SELECT id FROM mv",
        ] {
            assert_eq!(
                without_state(&p.observe_a(entry, sql)),
                VIEW_GATE,
                "{entry:?} / {sql}"
            );
        }
    }
}
