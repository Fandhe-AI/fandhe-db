//! DDL 済みの Tx の `removed` 印が残る形の拒否の固定文言とテナント越境（SQL-80 のポインタ、Issue #3787。設計記録:
//! `docs/design/explicit-transaction.md` の「#3787 の整理記録」）。
//!
//! 残る形ごとに、後続の `SELECT`・`EXPLAIN SELECT` が固定文言の `0A000`（Tx は `Failed`）で、対象の名前・存在・件数を含まず、
//! bob・carol が同名のオブジェクトを持つ世界と持たない世界で alice の応答が一致することを固定する。

use crate::sql3737_common::copy_in;
use crate::sql3743_common::*;

const SETUP: &[&str] = &[
    "CREATE ROLE rjo_role",
    "CREATE TABLE rjo_t (k INTEGER)",
    "CREATE TABLE rjo_u (k INTEGER)",
    "CREATE TABLE rjo_w (k INTEGER)",
    "CREATE VIEW rjo_v AS SELECT k FROM rjo_u",
    "CREATE SEQUENCE rjo_s1",
    "CREATE SEQUENCE rjo_s2",
];

/// 表・ビュー・SEQUENCE は DB 共有のため alice だけが作る。SCHEMA 配下は各テナントが同名で持つ。
const PER_TENANT: &[&str] = &[
    "CREATE SCHEMA rjo_sch",
    "CREATE TABLE rjo_sch.rjo_st (k INTEGER)",
    "INSERT INTO rjo_u (k) VALUES (1)",
];

const FIXED: &str = "0A000: not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet [Failed]";

/// 残る形（`removed` を立てる DDL の列。` ;; ` 区切りで順に実行する）。
const FORMS: &[(&str, &str)] = &[
    (
        "rename-back",
        "ALTER TABLE rjo_t RENAME TO rjo_t2 ;; ALTER TABLE rjo_t2 RENAME TO rjo_t",
    ),
    (
        "rename-to-dropped-name",
        "DROP TABLE rjo_w ;; ALTER TABLE rjo_t RENAME TO rjo_w",
    ),
    (
        "rename-swap",
        "ALTER TABLE rjo_t RENAME TO rjo_t2 ;; ALTER TABLE rjo_w RENAME TO rjo_t",
    ),
    (
        "sequence-rename-back",
        "ALTER SEQUENCE rjo_s1 RENAME TO rjo_s3 ;; ALTER SEQUENCE rjo_s3 RENAME TO rjo_s1",
    ),
    (
        "sequence-rename-swap",
        "ALTER SEQUENCE rjo_s1 RENAME TO rjo_s3 ;; ALTER SEQUENCE rjo_s2 RENAME TO rjo_s1",
    ),
    (
        "sequence-rename-to-dropped-name",
        "DROP SEQUENCE rjo_s2 ;; ALTER SEQUENCE rjo_s1 RENAME TO rjo_s2",
    ),
    ("schema-drop", "DROP TABLE rjo_sch.rjo_st"),
];

/// `schema_relations_dropped` を伴う形の門の固定文言。
const SCHEMA_DROPPED: &str = "0A000: not supported inside an explicit transaction: this statement is not supported after dropping a table inside a schema in a transaction block yet [Failed]";

const NAMES: &[&str] = &[
    "rjo_t", "rjo_t2", "rjo_u", "rjo_v", "rjo_w", "rjo_s1", "rjo_s2", "rjo_s3", "rjo_sch",
    "rjo_st", "rjo_role",
];

fn world_with(label: &str, others: bool) -> World {
    let w = world(label);
    for tenant in ["alice", "bob", "carol"] {
        if tenant != "alice" && !others {
            continue;
        }
        let mut s = operator(tenant);
        let shared: &[&str] = if tenant == "alice" { SETUP } else { &[] };
        for q in shared.iter().chain(PER_TENANT) {
            auto(&w, tenant, &mut s, q);
        }
    }
    w
}

/// alice の Tx で `ddl` を積んだ後の `sql` の観測（文言と Tx の状態）。
fn alice_after(w: &World, ddl: &str, sql: &str) -> String {
    let mut s = owner("alice");
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
    ok(&w.core, "alice", &mut s, &mut t, ddl);
    let r = run(&w.core, "alice", &mut s, &mut t, sql);
    let out = format!("{} [{:?}]", shown(&r), t.status());
    let _ = run(&w.core, "alice", &mut s, &mut t, "ROLLBACK");
    out
}

// tracked: #4338
// intentional: docs/design/explicit-transaction.md
#[test]
fn remaining_removed_forms_reject_with_the_fixed_text_for_every_tenant_layout() {
    for (name, ddl) in FORMS {
        for sql in ["SELECT k FROM rjo_u", "EXPLAIN SELECT k FROM rjo_u"] {
            let alone = alice_after(&world_with(&format!("sql3787-a-{name}"), false), ddl, sql);
            let shared = alice_after(&world_with(&format!("sql3787-s-{name}"), true), ddl, sql);
            assert_eq!(alone, shared, "{name} {sql}");
            let want = if name.starts_with("schema-") {
                SCHEMA_DROPPED
            } else {
                FIXED
            };
            assert_eq!(alone, want, "{name} {sql}");
            for n in NAMES {
                assert!(!alone.contains(n), "{name}: the text names {n}");
            }
        }
    }
}

/// 対照（`rename-back` の 1 形だけ）: 同じ DDL を確定させた後は同じ後続文が受理される（拒否は Tx 内の未結線による差）。
/// 他の形は確定側の対照を持たない（設計記録「#3787 の整理記録」）。
#[test]
fn committed_oracle_accepts_the_same_follow_up() {
    let w = world_with("sql3787-oracle", false);
    let mut s = operator("alice");
    auto(&w, "alice", &mut s, "ALTER TABLE rjo_t RENAME TO rjo_t2");
    auto(&w, "alice", &mut s, "ALTER TABLE rjo_t2 RENAME TO rjo_t");
    auto(&w, "alice", &mut s, "SELECT k FROM rjo_u");
}

/// 形ごとの期待文言（`schema-` で始まる形は SCHEMA の門の文言）。
fn want_for(name: &str) -> &'static str {
    if name.starts_with("schema-") {
        SCHEMA_DROPPED
    } else {
        FIXED
    }
}

/// 拡張クエリ（Parse → Bind → Execute）・暗黙 Tx（複数文の簡易クエリ）の入口でも、簡易クエリと同じ固定文言で、
/// bob・carol の同名オブジェクトの有無で応答が変わらない。
// tracked: #4338
// intentional: docs/design/explicit-transaction.md
#[test]
fn extended_and_implicit_entries_reject_with_the_same_fixed_text_for_every_tenant_layout() {
    for (name, ddl) in FORMS {
        for entry in [Entry::Ext, Entry::Implicit] {
            let sql = "SELECT k FROM rjo_u";
            let observe = |others: bool, tag: &str| {
                let w = world_with(&format!("sql3787-{tag}-{entry:?}-{name}"), others);
                let mut s = owner("alice");
                observe_one(&w, "alice", entry, &mut s, &[ddl], &[], sql)
            };
            let alone = observe(false, "a");
            let shared = observe(true, "s");
            assert_eq!(alone, shared, "{name} {entry:?}");
            // 暗黙 Tx は失敗で中止され、観測時点の状態は `Idle`（明示 Tx は `Failed`）。
            // SCHEMA の門は拡張クエリの Parse の段で拒否され、Tx は `InTransaction` のまま。
            let want = if entry == Entry::Implicit {
                want_for(name).replace("[Failed]", "[Idle]")
            } else if entry == Entry::Ext && name.starts_with("schema-") {
                want_for(name).replace("[Failed]", "[InTransaction]")
            } else {
                want_for(name).to_string()
            };
            assert_eq!(alone, want, "{name} {entry:?}");
            for n in NAMES {
                assert!(!alone.contains(n), "{name} {entry:?}: the text names {n}");
            }
        }
    }
}

/// `COPY ... FROM STDIN`・`COPY ... TO STDOUT` の入口でも、同じ固定文言（Tx の状態の接尾辞を除く）で、テナントの構成に
/// よらない。
// tracked: #4338
// intentional: docs/design/explicit-transaction.md
#[test]
fn copy_entries_reject_with_the_same_fixed_text_for_every_tenant_layout() {
    for (name, ddl) in FORMS {
        for stmt in [
            "COPY rjo_u (k) FROM STDIN\n5\n",
            "COPY rjo_u (k) TO STDOUT\n",
        ] {
            let observe = |others: bool, tag: &str| {
                let w = world_with(&format!("sql3787-c{tag}-{name}"), others);
                let mut s = owner("alice");
                let mut t = w.core.new_session_transaction();
                ok(&w.core, "alice", &mut s, &mut t, "BEGIN");
                ok(&w.core, "alice", &mut s, &mut t, ddl);
                let out = copy_in(&w.core, "alice", &mut s, &mut t, stmt);
                let out = format!("{out} [{:?}]", t.status());
                let _ = run(&w.core, "alice", &mut s, &mut t, "ROLLBACK");
                out
            };
            let alone = observe(false, "a");
            let shared = observe(true, "s");
            assert_eq!(alone, shared, "{name} {stmt}");
            // `COPY` の入口の門は SCHEMA の形でも同じ固定文言（名前・存在・件数を含まない）。
            assert_eq!(alone, FIXED, "{name} {stmt}");
            for n in NAMES {
                assert!(!alone.contains(n), "{name}: the text names {n}");
            }
        }
    }
}
