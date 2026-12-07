//! DDL 済みの Tx の `current_schema()`・表示名が他テナントの同名 SCHEMA に左右されないことと、巻き戻し後に取り消した
//! SCHEMA が残らないこと（SQL-80・TABLE-27 のポインタ、Issue #4037。親 #3700）。

use crate::sql4037_common::*;

const OBS: &[&str] = &[
    PATH_FIRST,
    "SELECT current_schema()",
    "SELECT current_schemas(false)",
    "SELECT id FROM s.nosuch",
];

/// bob・carol が同名の `s`・`s.t` を持つ世界と持たない世界で、alice の値・文言・Tx の状態は同一。
#[test]
fn values_and_text_do_not_depend_on_other_tenants() {
    for ddls in [&[][..], DDL_TABLE] {
        let with = run_with(
            "s4037t1",
            true,
            World::Target,
            Entry::Simple,
            &[],
            ddls,
            OBS,
            &[],
        );
        let without = run_with(
            "s4037t2",
            false,
            World::Target,
            Entry::Simple,
            &[],
            ddls,
            OBS,
            &[],
        );
        assert_eq!(with, without, "{ddls:?}");
        assert!(with[1].contains("Text(\"s\")"), "{with:?}");
    }
}

/// alice の未コミットの `s` は、別セッション・他テナントから値としても存在としても見えず、COMMIT の後にだけ見える。
#[test]
fn uncommitted_schema_is_invisible_to_other_sessions() {
    let (core, _g) = base_world("s4037t3", false);
    let mut a = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut a, &mut txn, "BEGIN");
    tx_ok(&core, &mut a, &mut txn, "CREATE SCHEMA s");
    tx_ok(&core, &mut a, &mut txn, PATH_FIRST);
    let own = verdict(&tx_as(
        &core,
        "alice",
        &mut a,
        &mut txn,
        "SELECT current_schemas(false)",
    ));
    assert!(own.contains("Some(\"s\")"), "{own}");
    for tenant in ["alice", "bob", "carol"] {
        let mut other = session_for(tenant);
        core.execute_sql_in_session(&ctx(tenant), &mut other, PATH_FIRST)
            .expect("set");
        let v = verdict(&core.execute_sql_in_session(
            &ctx(tenant),
            &mut other,
            "SELECT current_schemas(false)",
        ));
        assert!(!v.contains("Some(\"s\")"), "{tenant}: {v}");
    }
    tx_ok(&core, &mut a, &mut txn, "COMMIT");
    let mut after = session_for("alice");
    core.execute_sql_in_session(&ctx("alice"), &mut after, PATH_FIRST)
        .expect("set");
    let v = verdict(&core.execute_sql_in_session(
        &ctx("alice"),
        &mut after,
        "SELECT current_schemas(false)",
    ));
    assert!(v.contains("Some(\"s\")"), "{v}");
}

/// `ROLLBACK` の後、取り消した SCHEMA は値にも文言にも現れない。世代キャッシュを温めた後でも同じ。
#[test]
fn rolled_back_schema_does_not_linger() {
    let (core, _g) = base_world("s4037rb", false);
    let mut s = session_for("alice");
    core.execute_sql_in_session(&ctx("alice"), &mut s, PATH_FIRST)
        .expect("set");
    let probe = |core: &engine::core::EngineCore, s: &mut engine::sql::mode::SessionState| {
        (
            verdict(&core.execute_sql_in_session(&ctx("alice"), s, "SELECT current_schema()")),
            verdict(&core.execute_sql_in_session(&ctx("alice"), s, "SELECT id FROM s.t")),
        )
    };
    let before = probe(&core, &mut s);
    for _ in 0..2 {
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut s, &mut txn, "BEGIN");
        tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s");
        tx_ok(
            &core,
            &mut s,
            &mut txn,
            "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
        );
        let v = verdict(&tx_as(
            &core,
            "alice",
            &mut s,
            &mut txn,
            "SELECT current_schema()",
        ));
        assert_eq!(v, "rows [[Text(\"s\")]]");
        tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
        assert_eq!(probe(&core, &mut s), before);
    }
    assert!(before.0.contains("public"), "{before:?}");
    assert!(before.1.starts_with("3F000"), "{before:?}");
}

/// `ROLLBACK TO` は、取り消した範囲の SCHEMA だけを値から外す（オラクルは取り消し点までの DDL を確定させた世界）。
#[test]
fn rollback_to_removes_only_the_undone_schema() {
    let (core, _g) = base_world("s4037rt", false);
    let mut s = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s");
    tx_ok(&core, &mut s, &mut txn, "SAVEPOINT a");
    tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s2");
    tx_ok(&core, &mut s, &mut txn, "SET search_path = s2, s, public");
    let v = verdict(&tx_as(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "SELECT current_schemas(false)",
    ));
    assert!(
        v.contains("Some(\"s2\"), Some(\"s\"), Some(\"public\")"),
        "{v}"
    );
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO a");
    tx_ok(&core, &mut s, &mut txn, "SET search_path = s2, s, public");
    let v = verdict(&tx_as(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "SELECT current_schemas(false)",
    ));
    assert!(
        v.contains("Some(\"s\"), Some(\"public\")") && !v.contains("s2"),
        "{v}"
    );
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
}
