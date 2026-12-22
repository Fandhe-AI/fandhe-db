//! guarded の種別を積んだ Tx で、CTAS・SEQUENCE 関数（`nextval`・`currval`・`setval`・`lastval`）・式の中の UDF 呼び出しが、
//! 同じ DDL を autocommit で先に確定させた世界（オラクル）と結果・SQLSTATE・COMMIT 後の状態まで一致することの固定
//! （Issue #4347。SQL-80・SQL-40・SQL-52・SQL-63・RLS-13・TABLE-45 のポインタ）。閉じる混在・主体は固定文言の `0A000` で名前を含まない。
//!
//! 文の先頭の `A:` は所有者相当（`ra`・運用者権限つき）、`V:` は DDL 権限つきで ACL で判定される `rb`、無印は `rb`。

use engine::core::EngineCore;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;

use crate::sql4039_common::{
    ctx, member, observe, owner, ra_id, rb_id, run, step, step_ok, world, World,
};
use crate::sql4040_common::ext_stages;
use crate::sql4345_guarded_mixtures::{Mix, ACCEPTED, CLOSED, REVOKE_T, USAGE};

/// 両世界で先に確定させる前提（SEQUENCE と宣言的 UDF）。
const BASE: &[&str] = &[
    "CREATE SEQUENCE q",
    "CREATE SEQUENCE s.q2",
    "CREATE FUNCTION g(x int) AS x + 1",
];

/// 固定文言の一部（`0A000` の拒否はこの語句を含み、名前を含まない）。
const FIXED: &str = "not supported";

/// 受理する形のシナリオ（各シナリオは新しい Tx で流す。DDL は状態側に置く）。
const FORMS: &[&[&str]] = &[
    // CTAS（所有者相当）。
    &[
        "A:CREATE TABLE c1 AS SELECT a FROM t",
        "A:SELECT a FROM c1 ORDER BY a",
        "A:CREATE TABLE c1 AS SELECT a FROM t",
    ],
    &["A:CREATE TABLE s.c2 AS SELECT a FROM s.t"],
    &[
        "A:CREATE TABLE IF NOT EXISTS t AS SELECT a FROM t",
        "A:CREATE TABLE c3 AS SELECT a FROM t WITH NO DATA",
        "A:SELECT a FROM c3",
    ],
    &[
        "A:CREATE TABLE c4 AS SELECT a FROM t USING OPERATION_ID 'op4347'",
        "A:SELECT a FROM c4",
    ],
    &[
        "A:CREATE TABLE c5 AS SELECT a FROM t",
        "SELECT a FROM c5 ORDER BY a",
    ],
    // ACL で判定される主体の CTAS は、DDL 権限の検査（`42501`）で両世界とも先に拒否される（V2 の閉鎖へは届かない）。
    &["V:CREATE TABLE c6 AS SELECT a FROM t"],
    &["CREATE TABLE c7 AS SELECT a FROM t"],
    // SEQUENCE 関数。
    &["SELECT nextval('q')", "SELECT currval('q')"],
    &["SELECT setval('q', 10)", "SELECT lastval()"],
    &["SELECT nextval('q') FROM t"],
    &["SELECT nextval('s.q2')", "SELECT nextval('q2')"],
    &["A:SELECT nextval('q')", "A:SELECT setval('q', 7)"],
    &["SELECT nextval('q')", "A:SELECT currval('q')"],
    // 式の中の UDF 呼び出し。
    &[
        "SELECT g(1)",
        "SELECT g(1) FROM t",
        "SELECT a FROM t WHERE g(1) = 2",
    ],
    &[
        "SELECT g(1)",
        "INSERT INTO t (a) VALUES ('x')",
        "UPDATE t SET a = 'u' WHERE g(1) = 2",
        "SELECT a FROM t ORDER BY a",
    ],
];

const GRANT_Q: &str = "GRANT USAGE ON SEQUENCE q TO rb";
const REVOKE_G: &str = "REVOKE EXECUTE ON FUNCTION g FROM PUBLIC";

/// 受理する状態。`ACCEPTED` の混在に加え、単位ごとの代表と、SEQUENCE・関数の権限の DDL。
const SINGLE: &[Mix] = &[
    Mix {
        name: "single-privilege-revoke",
        pre: &[],
        ddls: &[REVOKE_T],
    },
    Mix {
        name: "single-usage",
        pre: &[],
        ddls: &[USAGE],
    },
    Mix {
        name: "single-role",
        pre: &[],
        ddls: &["CREATE ROLE extra"],
    },
    Mix {
        name: "single-owner",
        pre: &[],
        ddls: &["ALTER TABLE t OWNER TO rc"],
    },
    Mix {
        name: "single-rls",
        pre: &[],
        ddls: &["ALTER TABLE t ENABLE ROW LEVEL SECURITY"],
    },
    Mix {
        name: "single-policy",
        pre: &[],
        ddls: &[
            "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
            "CREATE POLICY p4347 ON t USING (a <> 'p1')",
        ],
    },
    Mix {
        name: "single-default-privileges",
        pre: &[],
        ddls: &["ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO rb"],
    },
    Mix {
        name: "seq-usage-grant",
        pre: &[],
        ddls: &[GRANT_Q, "GRANT USAGE ON SEQUENCE s.q2 TO rb", USAGE],
    },
    Mix {
        name: "seq-usage-granted-then-revoked",
        pre: &[GRANT_Q],
        ddls: &["REVOKE USAGE ON SEQUENCE q FROM rb"],
    },
    Mix {
        name: "seq-select-grant",
        pre: &[],
        ddls: &["GRANT SELECT ON SEQUENCE q TO rb"],
    },
    Mix {
        name: "seq-update-grant",
        pre: &[],
        ddls: &["GRANT UPDATE ON SEQUENCE q TO rb"],
    },
    Mix {
        name: "seq-grant-and-table",
        pre: &[],
        ddls: &[GRANT_Q, "CREATE TABLE late (a TEXT)"],
    },
    Mix {
        name: "seq-grant-and-schema-usage-revoke",
        pre: &[USAGE, "GRANT USAGE ON SEQUENCE s.q2 TO rb"],
        ddls: &["REVOKE USAGE ON SCHEMA s FROM rb", GRANT_Q],
    },
    Mix {
        name: "fn-revoke",
        pre: &[],
        ddls: &[REVOKE_G],
    },
    Mix {
        name: "fn-revoke-then-grant",
        pre: &[REVOKE_G],
        ddls: &["GRANT EXECUTE ON FUNCTION g TO rb"],
    },
    Mix {
        name: "fn-granted-then-revoked",
        pre: &[],
        ddls: &[REVOKE_G, "GRANT EXECUTE ON FUNCTION g TO rb", REVOKE_G],
    },
    Mix {
        name: "fn-revoke-and-seq-grant",
        pre: &[],
        ddls: &[REVOKE_G, GRANT_Q, "CREATE TABLE late (a TEXT)"],
    },
];

/// 文を流す。`A:`・`V:` の接頭辞で主体を選ぶ。
fn step_as<'a>(
    core: &'a EngineCore,
    a: &mut SessionState,
    v: &mut SessionState,
    m: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> String {
    if let Some(rest) = sql.strip_prefix("A:") {
        step(core, "alice", a, txn, rest)
    } else if let Some(rest) = sql.strip_prefix("V:") {
        step(core, "alice", v, txn, rest)
    } else {
        step(core, "alice", m, txn, sql)
    }
}

/// ACL で判定される `rb`（現在のロール）に、初期ロール `ra` の全権限で DDL 権限を持たせたセッション（V2 の対象）。
fn member_ddl() -> SessionState {
    let mut s = SessionState::default();
    s.grant_bootstrap_all_privileges();
    s.bind_role_ids(rb_id(0), ra_id(0));
    s
}

/// 1 つの世界で各シナリオを新しい Tx で流し、各文の表示と COMMIT 後の観測（シナリオごと）を返す。
/// `COMMIT` するシナリオは新しい DB を使うため、世界はシナリオごとに作る。
fn run_forms(
    label: &str,
    kind: World,
    pre: &[&str],
    ddls: &[&str],
    scenarios: &[&[&str]],
    commit: bool,
) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    for (n, stmts) in scenarios.iter().enumerate() {
        let (core, _g) = world(&format!("{label}-{kind:?}-{n}"), false);
        let mut a = owner(0);
        for sql in BASE.iter().chain(pre) {
            run(&core, "alice", &mut a, sql);
        }
        if kind == World::Oracle {
            for sql in ddls {
                run(&core, "alice", &mut a, sql);
            }
        }
        let mut a = owner(0);
        let mut v = member_ddl();
        let mut m = member(0);
        let mut txn = core.new_session_transaction();
        step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
        if kind == World::Target {
            for sql in ddls {
                step_ok(&core, "alice", &mut a, &mut txn, sql);
            }
        }
        core.load_session_udfs(&ctx("alice"), &mut m)
            .expect("load udfs");
        core.load_session_udfs(&ctx("alice"), &mut v)
            .expect("load udfs");
        let mut row = Vec::new();
        for sql in *stmts {
            row.push(format!(
                "{} [{:?}]",
                step_as(&core, &mut a, &mut v, &mut m, &mut txn, sql),
                txn.status()
            ));
        }
        let end = if commit { "COMMIT" } else { "ROLLBACK" };
        row.push(format!(
            "{end} {}",
            step(&core, "alice", &mut a, &mut txn, end)
        ));
        if commit {
            for probe in [
                "SELECT a FROM t ORDER BY a",
                "SELECT a FROM c1 ORDER BY a",
                "SELECT a FROM s.c2 ORDER BY a",
                "SELECT nextval('q')",
            ] {
                row.push(format!(
                    "{probe} => {}",
                    observe(&core, "alice", owner(0), probe)
                ));
            }
        }
        out.push(row);
    }
    out
}

fn first_word(v: &str) -> &str {
    v.split(['|', ' ']).next().unwrap_or("")
}

fn compare(
    label: &str,
    states: impl Iterator<Item = &'static Mix>,
    commit: bool,
) -> (usize, usize) {
    let mut mismatches = Vec::new();
    let mut accepted = 0usize;
    let mut denied = 0usize;
    for c in states {
        let o = run_forms(
            &format!("o4347{label}-{}", c.name),
            World::Oracle,
            c.pre,
            c.ddls,
            FORMS,
            commit,
        );
        let t = run_forms(
            &format!("t4347{label}-{}", c.name),
            World::Target,
            c.pre,
            c.ddls,
            FORMS,
            commit,
        );
        for (i, (ro, rt)) in o.iter().zip(&t).enumerate() {
            // COMMIT できなかったシナリオは状態の DDL が確定しない（オラクルは事前に確定済み）ため、COMMIT より前だけ比べる。
            let (ro, rt) = match ro.iter().position(|v| v.starts_with("COMMIT")) {
                Some(k) if commit && ro[k] != "COMMIT Commit" => (&ro[..k], &rt[..k]),
                _ => (&ro[..], &rt[..]),
            };
            if ro == rt {
                accepted += ro
                    .iter()
                    .filter(|v| v.starts_with("CreateTableAs") || v.starts_with("rows"))
                    .count();
                denied += ro.iter().filter(|v| first_word(v) == "42501").count();
                continue;
            }
            // 改名の結線（`Writer`）では、同じ Tx で別ロールが作った表への `rb` の読み取りが `42P01` ではなく `42501` になる
            // （どちらも拒否。他テナントの情報は含まない）。CTAS に限らず `CREATE TABLE` の後の読み取りと同じ。
            let created_read = ro.iter().zip(rt).all(|(a, b)| {
                a == b || (a.starts_with("42P01|undefined table: c") && b.starts_with("42501|"))
            });
            // `schema_added` を積んだ Tx の採番つき `Scan` は、guarded に依らず従来の許可リストが固定文言で閉じる。
            let scan_closed = c.name.contains("schema-added")
                && FORMS[i] == ["SELECT nextval('q') FROM t"]
                && rt[0].starts_with("0A000")
                && rt[0].contains(FIXED);
            if scan_closed {
                continue;
            }
            if created_read && c.name.contains("rename") {
                continue;
            }
            mismatches.push(format!(
                "{} {:?}\n  oracle: {ro:?}\n  target: {rt:?}",
                c.name, FORMS[i]
            ));
        }
    }
    assert!(
        mismatches.is_empty(),
        "{} mismatches:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
    (accepted, denied)
}

/// CTAS・SEQUENCE 関数・UDF を、受理する全状態でオラクルと一致させる（ROLLBACK で終える）。
#[test]
fn ctas_sequence_and_udf_forms_match_the_oracle_for_every_accepted_state() {
    let (accepted, denied) = compare("r", ACCEPTED.iter().chain(SINGLE), false);
    assert!(accepted > 0, "no accepted cell observed");
    assert!(denied > 0, "no denied cell observed");
}

/// COMMIT した後の状態（表・行・採番値）もオラクルと一致する。
#[test]
fn committed_state_matches_the_oracle() {
    let pick = ACCEPTED
        .iter()
        .filter(|c| {
            matches!(
                c.name,
                "privilege-and-table" | "privilege-and-dropped" | "usage-and-schema-added"
            )
        })
        .chain(SINGLE.iter().filter(|c| {
            matches!(
                c.name,
                "single-privilege-revoke" | "seq-usage-grant" | "single-policy"
            )
        }));
    let pick: Vec<&'static Mix> = pick.collect();
    // 名前の書き間違いで検証が黙って抜けないよう、拾った件数を固定する。
    assert_eq!(pick.len(), 6, "picked cases must all exist");
    let (accepted, _) = compare("c", pick.into_iter(), true);
    assert!(accepted > 0);
}

/// 閉じる混在（関数 DDL・`removed`・SCHEMA の改名／削除）では、各形が固定文言の `0A000` で名前を含まず、Tx は `Failed` になる。
// tracked: #4338
// intentional: docs/design/explicit-transaction.md
#[test]
fn closed_states_keep_forms_rejected_without_names() {
    let removed = Mix {
        name: "policy-and-removed",
        pre: &[],
        ddls: &[
            "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
            "ALTER TABLE t RENAME TO t2",
            "ALTER TABLE t2 RENAME TO t",
        ],
    };
    // `Policy` だけは結線するが、SCHEMA 配下に作った後は `open` ではない（読み取り元をそろえない）。
    let policy_schema_table = Mix {
        name: "policy-and-schema-table",
        pre: &[],
        ddls: &[
            "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
            "CREATE TABLE s.made (a TEXT)",
        ],
    };
    let privilege_schema_table = Mix {
        name: "privilege-and-schema-table",
        pre: &[],
        ddls: &[REVOKE_T, "CREATE TABLE s.made (a TEXT)"],
    };
    // 宣言的 UDF の式は ACL を変えない状態では従来から受理する形のため、閉じる対象は採番と CTAS に限る。
    let forms: Vec<&[&str]> = FORMS
        .iter()
        .copied()
        .filter(|f| !f[0].contains("g(1)"))
        .collect();
    let mut rejected = 0usize;
    for c in CLOSED
        .iter()
        .chain([&removed, &policy_schema_table, &privilege_schema_table])
    {
        let t = run_forms(
            &format!("c4347-{}", c.name),
            World::Target,
            c.pre,
            c.ddls,
            &forms,
            false,
        );
        for (i, rt) in t.iter().enumerate() {
            let first = &rt[0];
            let w = first_word(first);
            assert!(
                matches!(w, "0A000" | "42501"),
                "{} {:?}: {first}",
                c.name,
                forms[i]
            );
            if w == "0A000" {
                rejected += 1;
                assert!(first.contains(FIXED), "{} {:?}: {first}", c.name, forms[i]);
                assert!(
                    first.ends_with("[Failed]"),
                    "{} {:?}: {first}",
                    c.name,
                    forms[i]
                );
            }
            for banned in [
                "f4345", "g4345", "gone", "fresh", "alice", "bob", "carol", "c1", "q2",
            ] {
                assert!(
                    !first.contains(banned),
                    "{} {:?}: {first}",
                    c.name,
                    forms[i]
                );
            }
        }
    }
    assert!(rejected > 0);
}

/// 未確定の GRANT・`setval`・CTAS は他セッションから見えず、他テナントに同名の SCHEMA 配下の SEQUENCE・表がある世界と無い世界で
/// 応答と Tx の状態が変わらない（公開の名前は全テナントで共有のため、同名は各テナントの SCHEMA `s` の配下に置く）。
#[test]
fn tenants_and_sessions_do_not_observe_uncommitted_ddl() {
    let mut seen = Vec::new();
    for others in [false, true] {
        let (core, _g) = world("sql4347-tenants", others);
        let mut a = owner(0);
        for sql in BASE {
            run(&core, "alice", &mut a, sql);
        }
        if others {
            for (i, t) in ["bob", "carol"].iter().enumerate() {
                let mut o = owner(i + 1);
                for sql in [
                    "CREATE SEQUENCE s.q2",
                    "CREATE TABLE s.c2 (a TEXT)",
                    "INSERT INTO s.c2 (a) VALUES ('o')",
                    "SELECT setval('s.q2', 900)",
                ] {
                    run(&core, t, &mut o, sql);
                }
            }
        }
        let mut m = member(0);
        let mut txn = core.new_session_transaction();
        step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
        for ddl in [GRANT_Q, USAGE, "GRANT USAGE ON SEQUENCE s.q2 TO rb"] {
            step_ok(&core, "alice", &mut a, &mut txn, ddl);
        }
        core.load_session_udfs(&ctx("alice"), &mut m)
            .expect("load udfs");
        let mut inside = Vec::new();
        for (who, sql) in [
            ("m", "SELECT nextval('q')"),
            ("m", "SELECT nextval('s.q2')"),
            ("m", "SELECT g(1)"),
            ("a", "SELECT setval('s.q2', 50)"),
            ("a", "CREATE TABLE s.c2 AS SELECT a FROM s.t"),
        ] {
            let s = if who == "m" { &mut m } else { &mut a };
            inside.push(format!(
                "{} [{:?}]",
                step(&core, "alice", s, &mut txn, sql),
                txn.status()
            ));
        }
        assert!(inside[0].starts_with("rows"), "{inside:?}");
        assert!(inside[1].starts_with("rows"), "{inside:?}");
        assert!(inside[4].starts_with("CreateTableAs"), "{inside:?}");
        let outside = [
            observe(&core, "alice", owner(0), "SELECT a FROM s.c2"),
            observe(&core, "alice", member(0), "SELECT a FROM s.t"),
        ];
        assert!(outside[0].starts_with("42P01"), "{outside:?}");
        assert!(!outside[1].starts_with("rows"), "{outside:?}");
        for banned in ["bob", "carol", "900"] {
            assert!(inside.iter().all(|s| !s.contains(banned)), "{inside:?}");
        }
        let _ = step(&core, "alice", &mut a, &mut txn, "ROLLBACK");
        seen.push((inside, outside));
    }
    assert_eq!(seen[0], seen[1]);
}

/// `SAVEPOINT`／`ROLLBACK TO` で戻ったとき、CTAS の表・採番が write txn に追随し、後続文もオラクルにそろう。
#[test]
fn rewinds_follow_the_write_txn() {
    let scenario: &[&str] = &[
        "A:SAVEPOINT s0",
        "A:CREATE TABLE c1 AS SELECT a FROM t",
        "A:SELECT a FROM c1",
        "A:ROLLBACK TO SAVEPOINT s0",
        "A:CREATE TABLE c1 AS SELECT a FROM t",
        "A:SELECT a FROM c1",
        "SELECT nextval('q')",
        "A:SAVEPOINT s1",
        "SELECT setval('q', 9)",
        "A:ROLLBACK TO SAVEPOINT s1",
        "SELECT nextval('q')",
        "A:SELECT a FROM t",
    ];
    let mut cells = 0usize;
    for c in ACCEPTED.iter().chain(SINGLE) {
        let o = run_forms("o4347rw", World::Oracle, c.pre, c.ddls, &[scenario], false);
        let t = run_forms("t4347rw", World::Target, c.pre, c.ddls, &[scenario], false);
        assert_eq!(o, t, "{}", c.name);
        cells += o[0]
            .iter()
            .filter(|v| v.starts_with("CreateTableAs"))
            .count();
    }
    assert!(cells > 0);
}

/// DDL の前後へ戻る `ROLLBACK TO`: 戻した後の採番の判定は、その DDL を積まなかった世界と同じ。
#[test]
fn rolling_back_a_grant_restores_the_denial() {
    let (core, _g) = world("sql4347-rw-ddl", false);
    let mut a = owner(0);
    for sql in BASE {
        run(&core, "alice", &mut a, sql);
    }
    let mut m = member(0);
    let mut txn = core.new_session_transaction();
    step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
    step_ok(&core, "alice", &mut a, &mut txn, "SAVEPOINT s0");
    step_ok(&core, "alice", &mut a, &mut txn, GRANT_Q);
    let granted = step(&core, "alice", &mut m, &mut txn, "SELECT nextval('q')");
    step_ok(&core, "alice", &mut a, &mut txn, "ROLLBACK TO SAVEPOINT s0");
    let after = step(&core, "alice", &mut m, &mut txn, "SELECT nextval('q')");
    let _ = step(&core, "alice", &mut a, &mut txn, "ROLLBACK");
    assert!(granted.starts_with("rows"), "{granted}");
    assert!(after.starts_with("42501"), "{after}");
}

/// SCHEMA 配下に CTAS で作った後の後続文は、`CREATE TABLE s.x` と同じく固定文言の `0A000`（名前なし）で閉じる。
// tracked: #4338
#[test]
fn schema_created_ctas_closes_followers_without_names() {
    let (core, _g) = world("sql4347-schema-ctas", false);
    let mut a = owner(0);
    let mut txn = core.new_session_transaction();
    step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
    step_ok(&core, "alice", &mut a, &mut txn, REVOKE_T);
    let made = step(
        &core,
        "alice",
        &mut a,
        &mut txn,
        "CREATE TABLE s.c2 AS SELECT a FROM s.t",
    );
    let after = step(&core, "alice", &mut a, &mut txn, "SELECT a FROM s.c2");
    let _ = step(&core, "alice", &mut a, &mut txn, "ROLLBACK");
    assert_eq!(made, "CreateTableAs");
    assert!(
        after.starts_with("0A000") && after.contains(FIXED),
        "{after}"
    );
    assert!(!after.contains("c2"), "{after}");
}

/// 拡張クエリ（Parse → Describe → Bind → Execute）の 1 文の表示。`rb`（ACL で判定される主体）で流す。
fn run_ext(label: &str, kind: World, c: &Mix, sql: &str) -> String {
    let (core, _g) = world(&format!("{label}-{kind:?}"), false);
    let mut a = owner(0);
    for q in BASE.iter().chain(c.pre) {
        run(&core, "alice", &mut a, q);
    }
    if kind == World::Oracle {
        for q in c.ddls {
            run(&core, "alice", &mut a, q);
        }
    }
    let mut m = member(0);
    assert!(m.bind_resolution_tenant("alice"));
    core.load_session_udfs(&ctx("alice"), &mut m)
        .expect("load udfs");
    let mut txn = core.new_session_transaction();
    step_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
    if kind == World::Target {
        for q in c.ddls {
            step_ok(&core, "alice", &mut a, &mut txn, q);
        }
    }
    let prepared = core
        .parse_sql_prepared_with_declared_in_txn(&m, &txn, sql, &[])
        .map(std::sync::Arc::new);
    let (cols, v) = ext_stages(&core, "alice", &mut m, &mut txn, prepared, sql);
    let _ = core.execute_sql_in_txn(&ctx("alice"), &mut a, &mut txn, "ROLLBACK");
    format!("{cols} => {v}")
}

/// 拡張クエリの SEQUENCE 関数・UDF 呼び出しも、受理する状態でオラクルと一致する。
#[test]
fn extended_forms_match_the_oracle() {
    let forms = [
        "SELECT nextval('q')",
        "SELECT currval('q')",
        "SELECT setval('q', 5)",
        "SELECT lastval()",
        "SELECT nextval('q') FROM t",
        "SELECT g(1)",
        "SELECT a FROM t WHERE g(1) = 2",
    ];
    let mut rows = 0usize;
    let mut denied = 0usize;
    for c in ACCEPTED.iter().chain(SINGLE) {
        for (n, sql) in forms.iter().enumerate() {
            let o = run_ext(&format!("o4347e{n}-{}", c.name), World::Oracle, c, sql);
            let t = run_ext(&format!("t4347e{n}-{}", c.name), World::Target, c, sql);
            // `schema_added` を積んだ Tx の拡張クエリの採番は、従来どおり SCHEMA の文言で閉じる（guarded に依らない拒否）。
            if c.name.contains("schema-added") && t.contains("after SCHEMA DDL") {
                continue;
            }
            assert_eq!(o, t, "{} {sql}", c.name);
            rows += usize::from(o.contains("=> rows"));
            denied += usize::from(o.contains("=> 42501"));
        }
    }
    assert!(rows > 0 && denied > 0, "rows={rows} denied={denied}");
}

/// 宣言的 UDF の EXECUTE は write txn で判定する。`REVOKE`・`GRANT` の後の呼び出しが、簡易・拡張の両入口でオラクルと一致し、拒否は `42501`。
#[test]
fn declarative_udf_execute_follows_the_write_txn() {
    let cases: [(&str, bool); 3] = [
        ("fn-revoke", false),
        ("fn-revoke-then-grant", true),
        ("fn-granted-then-revoked", true),
    ];
    for (name, allowed) in cases {
        let c = SINGLE.iter().find(|c| c.name == name).expect("state");
        let o = run_forms(
            &format!("o4347u-{name}"),
            World::Oracle,
            c.pre,
            c.ddls,
            &[&["SELECT g(1)"]],
            false,
        );
        let t = run_forms(
            &format!("t4347u-{name}"),
            World::Target,
            c.pre,
            c.ddls,
            &[&["SELECT g(1)"]],
            false,
        );
        assert_eq!(o, t, "{name}");
        let first = &t[0][0];
        assert_eq!(first.starts_with("rows"), allowed, "{name}: {first}");
        assert_eq!(first.starts_with("42501"), !allowed, "{name}: {first}");
        let oe = run_ext(&format!("o4347ue-{name}"), World::Oracle, c, "SELECT g(1)");
        let te = run_ext(&format!("t4347ue-{name}"), World::Target, c, "SELECT g(1)");
        assert_eq!(oe, te, "{name}");
        assert_eq!(te.contains("=> rows"), allowed, "{name}: {te}");
        assert_eq!(te.contains("=> 42501"), !allowed, "{name}: {te}");
    }
}
