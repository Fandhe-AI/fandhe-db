//! SCHEMA の DDL の後の `ALTER TABLE ... ADD COLUMN`・`ALTER COLUMN TYPE`（Issue #4339。SQL-80・TABLE-27・TABLE-41 の
//! ポインタ）。基準は同じ DDL を autocommit で確定させた世界。型名・表名は Tx の write txn の `search_path` で解決する。

use crate::sql4339_common::*;

const PUBLIC_MOOD: &str = "CREATE TYPE public.mood AS ENUM ('p')";
const IN_N: &[&str] = &[
    "CREATE SCHEMA n",
    "CREATE TYPE n.mood AS ENUM ('a')",
    "CREATE TABLE n.t (id BIGINT PRIMARY KEY, body INT)",
];
const SEL_T: &str = "SELECT * FROM t ORDER BY id LIMIT 10";

/// 空の SCHEMA を足した後と、その配下へ表・型を作った後の結果と SQLSTATE が autocommit の基準と一致する。
#[test]
fn alter_table_after_create_schema_matches_autocommit() {
    let empty = |stmts: &'static [&'static str]| Case {
        setup: &[PUBLIC_MOOD],
        ddls: &["CREATE SCHEMA n"],
        stmts,
        after: &[SEL_T],
        ..Case::default()
    };
    let populated = |stmts: &'static [&'static str]| Case {
        setup: &[PUBLIC_MOOD],
        path: Some("n, public"),
        ddls: IN_N,
        stmts,
        after: &[
            "SELECT * FROM n.t ORDER BY id LIMIT 10",
            "SELECT * FROM public.t ORDER BY id LIMIT 10",
            // 列がどちらの型に依存するかを、削除の成否で見分ける。
            "DROP TYPE public.mood",
            "DROP TYPE n.mood",
        ],
    };
    let cases = [
        empty(&["ALTER TABLE t ADD COLUMN c INTEGER", SEL_T]),
        empty(&["ALTER TABLE t ADD COLUMN m mood", SEL_T]),
        empty(&["ALTER TABLE s.t ADD COLUMN c INTEGER DEFAULT 7"]),
        empty(&["ALTER TABLE p ADD COLUMN a INTEGER, ADD COLUMN b TEXT"]),
        empty(&["ALTER TABLE t ALTER COLUMN id TYPE TEXT"]),
        empty(&["ALTER TABLE t ALTER COLUMN body TYPE mood"]),
        empty(&["ALTER TABLE t ADD COLUMN body TEXT"]),
        empty(&["ALTER TABLE t ADD COLUMN IF NOT EXISTS body TEXT"]),
        empty(&["ALTER TABLE nosuch ADD COLUMN c INTEGER"]),
        empty(&["ALTER TABLE n.nosuch ADD COLUMN c INTEGER"]),
        empty(&["ALTER TABLE nosuch.t ADD COLUMN c INTEGER"]),
        empty(&["ALTER TABLE t ADD COLUMN m nosuchtype"]),
        populated(&["ALTER TABLE t ADD COLUMN m mood"]),
        populated(&["ALTER TABLE n.t ADD COLUMN m mood"]),
        populated(&["ALTER TABLE t ALTER COLUMN body TYPE mood"]),
        populated(&["ALTER TABLE t ALTER COLUMN body TYPE BIGINT"]),
        populated(&["ALTER TABLE t ALTER COLUMN body TYPE TEXT USING body"]),
    ];
    for case in &cases {
        for entry in [Entry::Simple, Entry::Extended] {
            let out = same_as_oracle("sql4339-alter", entry, case);
            assert_accepted(case, &out);
        }
    }
}

/// `USING`・生成列の式に書いた SEQUENCE の関数・`current_schema()` は基準と同じく拒否し、どちらの SEQUENCE も進めない。
/// 失敗した文は `ROLLBACK TO` で取り消して DDL を確定させ、`COMMIT` 後の次の値を両世界で固定する。
#[test]
fn calls_inside_alter_table_expressions_match_autocommit() {
    let after: &[&str] = &[
        "SELECT nextval('public.p_id_seq')",
        "SELECT nextval('n.p_id_seq')",
    ];
    for stmt in [
        "ALTER TABLE p ALTER COLUMN body TYPE BIGINT USING nextval('p_id_seq')",
        "ALTER TABLE p ALTER COLUMN body TYPE TEXT USING current_schema()",
        "ALTER TABLE p ADD COLUMN g BIGINT GENERATED ALWAYS AS (nextval('p_id_seq')) STORED",
        "ALTER TABLE p ADD COLUMN g TEXT GENERATED ALWAYS AS (current_schema()) STORED",
    ] {
        for entry in [Entry::Simple, Entry::Extended] {
            let oracle = run_then_discard(World::Oracle, entry, stmt, after);
            let target = run_then_discard(World::Target, entry, stmt, after);
            // SCHEMA 配下へ作った Tx の拡張クエリは、SEQUENCE の関数を持つ文を固定文言で閉じる（意図的な拒否）。
            if entry == Entry::Extended && stmt.contains("USING nextval") {
                assert_fixed_text(&target[0]);
            } else {
                assert_eq!(target[0], oracle[0], "{entry:?}: {stmt}");
            }
            for out in [&oracle, &target] {
                assert!(!out[0].starts_with("AlterTable"), "{stmt}: {out:?}");
                // `public` は未採番、`n` は `INSERT` の 1 回だけ。
                assert_eq!(
                    out[1..],
                    ["rows [[SignedInteger(1)]]", "rows [[SignedInteger(2)]]"],
                    "{entry:?}: {stmt}: {out:?}"
                );
            }
        }
    }
}

/// SCHEMA 配下の表を持つ DDL を積んで（オラクルは先に確定して）`stmt` を流し、`ROLLBACK TO` で失敗だけを取り消して
/// `COMMIT` する。`SAVEPOINT`・`ROLLBACK TO`・`COMMIT` は簡易クエリで流す。`stmt` の表示と確定後の `after` を返す。
fn run_then_discard(world: World, entry: Entry, stmt: &str, after: &[&str]) -> Vec<String> {
    let (core, _g) = new_core(&format!("sql4339-alter-expr-{world:?}-{entry:?}"));
    for q in BASE.iter().copied().chain(["CREATE SEQUENCE p_id_seq"]) {
        auto(&core, "alice", q);
    }
    let ddls = [
        "CREATE SCHEMA n",
        "CREATE TABLE n.p (id SERIAL PRIMARY KEY, body INT)",
        "INSERT INTO n.p (body) VALUES (1)",
    ];
    let mut session = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(
        &core,
        &mut session,
        &mut txn,
        "SET search_path TO n, public",
    );
    if world == World::Oracle {
        for d in ddls {
            tx_ok(&core, &mut session, &mut txn, d);
        }
    }
    tx_ok(&core, &mut session, &mut txn, "BEGIN");
    if world == World::Target {
        for d in ddls {
            tx_ok(&core, &mut session, &mut txn, d);
        }
    }
    tx_ok(&core, &mut session, &mut txn, "SAVEPOINT a");
    let r = match entry {
        Entry::Simple => tx_as(&core, "alice", &mut session, &mut txn, stmt),
        Entry::Extended => wire_ext(&core, "alice", &mut session, &mut txn, stmt),
    };
    let mut out = vec![format!("{} [{:?}]", verdict(&r), txn.status())];
    for q in ["ROLLBACK TO a", "COMMIT"] {
        tx_ok(&core, &mut session, &mut txn, q);
    }
    out.extend(after.iter().map(|q| read(&core, "alice", q)));
    out
}

/// 空の SCHEMA の `DROP SCHEMA` の後も、空の SCHEMA を足した後と同じ形を受理する。
#[test]
fn alter_table_after_dropping_an_empty_schema_matches_autocommit() {
    for stmt in [
        "ALTER TABLE t ADD COLUMN c INTEGER",
        "ALTER TABLE t ALTER COLUMN id TYPE TEXT",
    ] {
        for entry in [Entry::Simple, Entry::Extended] {
            let case = Case {
                setup: &["CREATE SCHEMA e"],
                ddls: &["DROP SCHEMA e"],
                stmts: &[stmt, SEL_T],
                after: &[SEL_T],
                ..Case::default()
            };
            let out = same_as_oracle("sql4339-alter-empty-drop", entry, &case);
            assert_accepted(&case, &out);
        }
    }
}

/// `ROLLBACK TO` は足した列を戻し、失敗した文の後も復帰できる。
#[test]
fn alter_table_after_create_schema_rewinds() {
    let out = run(
        "sql4339-alter-rewind",
        World::Target,
        Entry::Simple,
        &Case {
            ddls: &["CREATE SCHEMA n"],
            stmts: &[
                "SAVEPOINT a",
                "ALTER TABLE t ADD COLUMN c INTEGER",
                "ROLLBACK TO a",
                "ALTER TABLE t ADD COLUMN m nosuchtype",
                "ROLLBACK TO a",
                "ALTER TABLE t ADD COLUMN c TEXT",
            ],
            ..Case::default()
        },
    );
    assert!(out[3].starts_with("42704"), "{out:?}");
    assert!(out[5].starts_with("AlterTable"), "{out:?}");
}

/// 採番を伴う形・他のアクション・一時表は閉じたまま。
#[test]
// tracked: #3533
fn other_alter_table_forms_stay_closed_after_create_schema() {
    for stmt in [
        "ALTER TABLE t ADD COLUMN c SERIAL",
        "ALTER TABLE t ADD COLUMN c BIGINT GENERATED ALWAYS AS IDENTITY",
        "ALTER TABLE t ADD COLUMN c BIGINT DEFAULT nextval('sq')",
        "ALTER TABLE t ADD COLUMN c INTEGER, ADD COLUMN d SERIAL",
        "ALTER TABLE t ADD COLUMN c INTEGER, DROP COLUMN body",
        "ALTER TABLE t DROP COLUMN body",
        "ALTER TABLE t RENAME TO t2",
        "ALTER TABLE t ADD CONSTRAINT c1 UNIQUE (body)",
    ] {
        assert_closed(
            "sql4339-alter-closed",
            Entry::Simple,
            &Case {
                setup: &["CREATE SEQUENCE sq"],
                ddls: &["CREATE SCHEMA n"],
                stmts: &[stmt],
                ..Case::default()
            },
        );
    }
    // 一時表は Tx の中で作れないため、同じセッションの autocommit で先に作る。
    let (core, _g) = new_core("sql4339-alter-temp");
    let mut session = session_for("alice");
    let mut t = core.new_session_transaction();
    tx_ok(
        &core,
        &mut session,
        &mut t,
        "CREATE TEMP TABLE tt (a INTEGER)",
    );
    for stmt in ["BEGIN", "CREATE SCHEMA n"] {
        tx_ok(&core, &mut session, &mut t, stmt);
    }
    let r = tx_as(
        &core,
        "alice",
        &mut session,
        &mut t,
        "ALTER TABLE tt ADD COLUMN c INTEGER",
    );
    assert!(verdict(&r).starts_with("0A000|"), "{}", verdict(&r));
}

/// SCHEMA の削除・改名・要素つき作成・作り直しの後も、型名・表名を write txn の `search_path` で解決し、autocommit の
/// 基準と一致する。`public` と SCHEMA 配下に同名の表・型を置き、解決先の取り違えを `DROP TYPE` の成否と列で見分ける。
#[test]
fn alter_table_after_reshaping_schema_ddl_matches_autocommit() {
    const SETUP: &[&str] = &[PUBLIC_MOOD, "CREATE TYPE s.mood AS ENUM ('a')"];
    let renamed = |path: &'static str, stmts: &'static [&'static str]| Case {
        setup: SETUP,
        path: Some(path),
        ddls: &["ALTER SCHEMA s RENAME TO s2"],
        stmts,
        after: &[
            "SELECT * FROM s2.t ORDER BY id LIMIT 10",
            SEL_T,
            "DROP TYPE public.mood",
            "DROP TYPE s2.mood",
        ],
    };
    let cascaded = |stmts: &'static [&'static str]| Case {
        setup: SETUP,
        path: Some("s, public"),
        ddls: &["DROP SCHEMA s CASCADE"],
        stmts,
        after: &[
            "SELECT * FROM public.t ORDER BY id LIMIT 10",
            "DROP TYPE public.mood",
        ],
    };
    let elements = |stmts: &'static [&'static str]| Case {
        setup: SETUP,
        path: Some("n, public"),
        ddls: &["CREATE SCHEMA n CREATE TABLE t (id BIGINT PRIMARY KEY, body INT)"],
        stmts,
        after: &[
            "SELECT * FROM n.t ORDER BY id LIMIT 10",
            "SELECT * FROM public.t ORDER BY id LIMIT 10",
            "DROP TYPE public.mood",
        ],
    };
    let recreated = |stmts: &'static [&'static str]| Case {
        setup: SETUP,
        path: Some("s, public"),
        ddls: &["DROP SCHEMA s CASCADE", "CREATE SCHEMA s"],
        stmts,
        after: &["SELECT * FROM public.t ORDER BY id LIMIT 10"],
    };
    let cases = [
        renamed("s2, public", &["ALTER TABLE t ADD COLUMN m mood"]),
        renamed("s2, public", &["ALTER TABLE t ALTER COLUMN body TYPE mood"]),
        renamed("s2, public", &["ALTER TABLE s2.t ADD COLUMN c INTEGER"]),
        // 旧名のままの `search_path` は `public` へ解決する。
        renamed("s, public", &["ALTER TABLE t ADD COLUMN m mood"]),
        renamed("s, public", &["ALTER TABLE s.t ADD COLUMN c INTEGER"]),
        cascaded(&["ALTER TABLE t ADD COLUMN m mood"]),
        cascaded(&["ALTER TABLE t ALTER COLUMN id TYPE TEXT"]),
        cascaded(&["ALTER TABLE s.t ADD COLUMN c INTEGER"]),
        elements(&["ALTER TABLE t ADD COLUMN m mood"]),
        elements(&["ALTER TABLE t ALTER COLUMN body TYPE BIGINT"]),
        elements(&["ALTER TABLE n.t ADD COLUMN c INTEGER"]),
        elements(&["ALTER TABLE nosuch.t ADD COLUMN c INTEGER"]),
        recreated(&["ALTER TABLE t ADD COLUMN c INTEGER"]),
        recreated(&["ALTER TABLE s.t ADD COLUMN c INTEGER"]),
    ];
    for case in &cases {
        for entry in [Entry::Simple, Entry::Extended] {
            let out = same_as_oracle("sql4339-alter-reshaped", entry, case);
            assert_accepted(case, &out);
        }
    }
}

/// SCHEMA の作り変えの後も、採番を伴う形・他のアクションは閉じたまま。
#[test]
// tracked: #3533
fn other_alter_table_forms_stay_closed_after_reshaping_schema_ddl() {
    for stmt in [
        "ALTER TABLE t ADD COLUMN c SERIAL",
        "ALTER TABLE t DROP COLUMN body",
        "ALTER TABLE t RENAME TO t2",
    ] {
        assert_closed(
            "sql4339-alter-reshaped-closed",
            Entry::Simple,
            &Case {
                ddls: &["ALTER SCHEMA s RENAME TO s2"],
                stmts: &[stmt],
                ..Case::default()
            },
        );
    }
}

/// 権限系（guarded）の DDL の後に SCHEMA を作り変えた Tx の `ALTER TABLE` は閉じたまま
/// （逆順は権限系の DDL 自体が SCHEMA の DDL の後で拒否される）。`GRANT`／`REVOKE` は所有者の束縛ロールで流す。
#[test]
// tracked: #3533
fn alter_table_after_guarded_and_reshaping_ddl_stays_closed() {
    for guarded in [
        "CREATE ROLE r1",
        "CREATE POLICY pp ON tc USING (n > 0)",
        "GRANT SELECT ON tc TO rb",
        "GRANT USAGE ON SCHEMA sx TO rb",
        "REVOKE USAGE ON SCHEMA sx FROM ra",
    ] {
        let (core, _g) = new_core("sql4339-alter-guarded");
        for q in ["CREATE ROLE ra", "CREATE ROLE rb"] {
            auto(&core, "alice", q);
        }
        let mut session = session_for("alice");
        session.bind_role_ids(1, 1);
        let mut txn = core.new_session_transaction();
        for q in [
            "CREATE TABLE tc (n INTEGER)",
            "CREATE SCHEMA sx",
            // `REVOKE` が no-op にならないよう、先に付与を確定させる。
            "GRANT USAGE ON SCHEMA sx TO ra",
            "BEGIN",
            guarded,
            "ALTER SCHEMA sx RENAME TO sy",
        ] {
            tx_ok(&core, &mut session, &mut txn, q);
        }
        let r = tx_as(
            &core,
            "alice",
            &mut session,
            &mut txn,
            "ALTER TABLE tc ADD COLUMN c INTEGER",
        );
        let shown = verdict(&r);
        assert!(shown.starts_with("0A000|"), "{guarded}: {shown}");
        assert_fixed_text(&shown);
    }
}
