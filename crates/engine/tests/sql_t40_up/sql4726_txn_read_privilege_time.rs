//! 明示トランザクションの中の読み取りは、文の開始時点の確定済みの権限を満たすときだけ通る（Issue #4726。
//! SQL-39・SQL-40・RLS-12 のポインタ。設計記録: `docs/design/privilege-check-paths.md`）。

use engine::core::{CopyPlan, EngineCore};
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::storage::{Storage, Visibility};

use crate::temp_db::{unique_db_path, CleanupGuard};

const ISOLATION: [&str; 3] = ["READ COMMITTED", "REPEATABLE READ", "SERIALIZABLE"];

fn ctx() -> PolicyContext {
    PolicyContext::with_visibilities("alice", [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

/// ロール `root`（ID 4）に束縛した運用者。
fn operator() -> SessionState {
    let mut s = SessionState::default();
    s.bind_role_ids(4, 4);
    s.allow_ddl();
    s.grant_bootstrap_all_privileges();
    assert!(s.bind_resolution_tenant("alice"));
    s
}

/// ロール `u`（ID 1）に束縛したセッション。
fn user() -> SessionState {
    let mut s = SessionState::default();
    s.set_session_user("u");
    s.bind_role_ids(1, 1);
    assert!(s.bind_resolution_tenant("alice"));
    s
}

fn code<T>(result: Result<T, SqlSurfaceError>) -> String {
    match result {
        Ok(_) => "ok".to_string(),
        Err(e) => e.wire_code().to_string(),
    }
}

fn admin(core: &EngineCore, sql: &str) {
    let got = code(core.execute_sql_in_session(&ctx(), &mut operator(), sql));
    assert_eq!(got, "ok", "{sql}");
}

/// `s.t` の付与・定義の変更を、`public.pt` にも同じように適用する。
fn apply(core: &EngineCore, sql: &str) {
    admin(core, sql);
    if sql.contains("s.t") && !sql.contains("s.v") {
        admin(core, &sql.replace("s.t", "pt"));
    }
}

const TABLE: &str = "CREATE TABLE s.t (id BIGINT PRIMARY KEY, n BIGINT)";
const FILL: &str = "INSERT INTO s.t (id, n) VALUES (1, 1)";

fn world() -> (EngineCore, CleanupGuard) {
    let path = unique_db_path("sql4726");
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let mut unbound = SessionState::default();
    unbound.allow_ddl();
    for sql in [
        "CREATE ROLE u",
        "CREATE ROLE g",
        "CREATE ROLE o",
        "CREATE ROLE root",
    ] {
        let got = code(core.execute_sql_in_session(&ctx(), &mut unbound, sql));
        assert_eq!(got, "ok", "{sql}");
    }
    for sql in [
        "CREATE TABLE pt (id BIGINT PRIMARY KEY, n BIGINT)",
        "INSERT INTO pt (id, n) VALUES (1, 1)",
        "GRANT g TO u",
        "CREATE SCHEMA s",
        TABLE,
        FILL,
        "CREATE VIEW s.v AS SELECT id, n FROM s.t",
        "CREATE SEQUENCE s.q",
        "GRANT USAGE, CREATE ON SCHEMA s TO o",
        "GRANT SELECT ON s.t TO o",
        "ALTER VIEW s.v OWNER TO o",
        "GRANT SELECT ON s.v TO u",
    ] {
        admin(&core, sql);
    }
    // ルーチンと `DO` の本体は SCHEMA の表を参照できないので、`public.pt` を読む。
    for sql in [
        "CREATE FUNCTION pf() RETURNS BIGINT LANGUAGE plpgsql AS $$ DECLARE c BIGINT; BEGIN SELECT id INTO c FROM pt WHERE id >= 0; RETURN c; END $$",
        "CREATE FUNCTION sf() RETURNS BIGINT LANGUAGE sql AS $$ SELECT count(*) FROM pt $$",
    ] {
        admin(&core, sql);
    }
    (core, guard)
}

/// 読み取りの経路。`ext` は拡張クエリの Parse から Execute まで。
const PATHS: &[(&str, &str)] = &[
    ("select", "SELECT id FROM s.t"),
    ("column", "SELECT n FROM s.t"),
    (
        "subquery",
        "SELECT id FROM s.t WHERE id IN (SELECT id FROM s.t)",
    ),
    ("view", "SELECT id FROM s.v"),
    ("declare", "DECLARE c CURSOR FOR SELECT id, n FROM s.t"),
    (
        "declare hold",
        "DECLARE h CURSOR WITH HOLD FOR SELECT id, n FROM s.t",
    ),
    ("copy to", "COPY s.t TO STDOUT"),
    ("explain", "EXPLAIN SELECT id FROM s.t"),
    ("explain analyze", "EXPLAIN ANALYZE SELECT id FROM s.t"),
    (
        "do",
        "DO $$ DECLARE c BIGINT; BEGIN SELECT count(*) INTO c FROM pt; END $$",
    ),
    ("plpgsql function", "SELECT pf()"),
    ("sql function", "SELECT sf()"),
    ("sequence", "SELECT currval('s.q')"),
    ("ext", "SELECT id FROM s.t"),
];

struct Case {
    name: &'static str,
    /// `BEGIN` の前に付与しておく文。
    before: &'static [&'static str],
    /// `BEGIN` の後に、別のセッションが確定する文。
    after: &'static [&'static str],
    /// `after` の後に拒否される経路と、その SQLSTATE。ほかの経路は通る。
    refused: &'static [(&'static str, &'static str)],
}

const ALL_BEFORE: &[&str] = &[
    "GRANT USAGE ON SCHEMA s TO u",
    "GRANT SELECT ON s.t TO u",
    "GRANT USAGE ON SEQUENCE s.q TO u",
];

const fn denied(
    paths: &'static [(&'static str, &'static str)],
) -> &'static [(&'static str, &'static str)] {
    paths
}

const TABLE_PATHS: &[(&str, &str)] = &[
    ("select", "42501"),
    ("column", "42501"),
    ("subquery", "42501"),
    ("declare", "42501"),
    ("declare hold", "42501"),
    ("copy to", "42501"),
    ("explain", "42501"),
    ("explain analyze", "42501"),
    ("do", "42501"),
    ("plpgsql function", "42501"),
    ("sql function", "42501"),
    ("ext", "42501"),
];

/// 静的な `EXPLAIN` は最新だけで判定するので、後の付与が効く。
const LATER_GRANT_PATHS: &[(&str, &str)] = &[
    ("select", "42501"),
    ("column", "42501"),
    ("subquery", "42501"),
    ("declare", "42501"),
    ("declare hold", "42501"),
    ("copy to", "42501"),
    ("explain analyze", "42501"),
    ("do", "42501"),
    ("plpgsql function", "42501"),
    ("sql function", "42501"),
    ("ext", "42501"),
];

/// ビューは利用者の `s.t` の権限に依らないので、定義の変化だけが返る。
const LATER_GRANT_AFTER_CHANGE: &[(&str, &str)] = &[
    ("select", "42501"),
    ("column", "42501"),
    ("subquery", "42501"),
    ("declare", "42501"),
    ("declare hold", "42501"),
    ("copy to", "42501"),
    ("explain analyze", "42501"),
    ("do", "42501"),
    ("plpgsql function", "42501"),
    ("sql function", "42501"),
    ("ext", "42501"),
    ("view", "40001"),
];

const REVOKE_AFTER_CHANGE: &[(&str, &str)] = &[
    ("select", "42501"),
    ("column", "42501"),
    ("subquery", "42501"),
    ("declare", "42501"),
    ("declare hold", "42501"),
    ("copy to", "42501"),
    ("explain", "42501"),
    ("explain analyze", "42501"),
    ("do", "42501"),
    ("plpgsql function", "42501"),
    ("sql function", "42501"),
    ("ext", "42501"),
    ("view", "40001"),
];

const USAGE_REVOKED_AFTER_CHANGE: &[(&str, &str)] = &[
    ("select", "42501"),
    ("column", "42501"),
    ("subquery", "42501"),
    ("view", "42501"),
    ("declare", "42501"),
    ("declare hold", "42501"),
    ("copy to", "42501"),
    ("explain", "42501"),
    ("explain analyze", "42501"),
    ("sequence", "42501"),
    ("ext", "42501"),
    ("do", "40001"),
    ("plpgsql function", "40001"),
    ("sql function", "40001"),
];

const USAGE_REVOKED_AFTER_DROP: &[(&str, &str)] = &[
    ("select", "42501"),
    ("column", "42501"),
    ("subquery", "42501"),
    ("view", "42501"),
    ("declare", "42501"),
    ("declare hold", "42501"),
    ("copy to", "42501"),
    ("explain", "42501"),
    ("explain analyze", "42501"),
    ("sequence", "42501"),
    ("ext", "42501"),
    ("do", "42P01"),
    ("plpgsql function", "42P01"),
    ("sql function", "42P01"),
];

/// 権限は両方の時点で満たすが、`BEGIN` の後に定義が変わった関係を読む経路。静的な `EXPLAIN` は最新だけを読む。
const CHANGED_PATHS: &[(&str, &str)] = &[
    ("select", "40001"),
    ("column", "40001"),
    ("subquery", "40001"),
    ("view", "40001"),
    ("declare", "40001"),
    ("declare hold", "40001"),
    ("copy to", "40001"),
    ("explain analyze", "40001"),
    ("do", "40001"),
    ("plpgsql function", "40001"),
    ("sql function", "40001"),
    ("ext", "40001"),
];

/// `view` は所有者の権限で本体を読むので、`s.t` の利用者の権限に依らない。
fn cases() -> Vec<Case> {
    const SCHEMA_PATHS: &[(&str, &str)] = &[
        ("select", "42501"),
        ("column", "42501"),
        ("subquery", "42501"),
        ("view", "42501"),
        ("declare", "42501"),
        ("declare hold", "42501"),
        ("copy to", "42501"),
        ("explain", "42501"),
        ("explain analyze", "42501"),
        ("sequence", "42501"),
        ("ext", "42501"),
    ];
    vec![
        Case {
            name: "revoke table",
            before: ALL_BEFORE,
            after: &["REVOKE SELECT ON s.t FROM u"],
            refused: denied(TABLE_PATHS),
        },
        Case {
            name: "revoke columns",
            before: &[
                "GRANT USAGE ON SCHEMA s TO u",
                "GRANT SELECT (id, n) ON s.t TO u",
                "GRANT USAGE ON SEQUENCE s.q TO u",
            ],
            after: &["REVOKE SELECT (id, n) ON s.t FROM u"],
            refused: denied(TABLE_PATHS),
        },
        Case {
            name: "revoke membership",
            before: &[
                "GRANT USAGE ON SCHEMA s TO u",
                "GRANT SELECT ON s.t TO g",
                "GRANT USAGE ON SEQUENCE s.q TO u",
            ],
            after: &["REVOKE g FROM u"],
            refused: denied(TABLE_PATHS),
        },
        Case {
            name: "revoke usage",
            before: ALL_BEFORE,
            after: &["REVOKE USAGE ON SCHEMA s FROM u"],
            refused: denied(SCHEMA_PATHS),
        },
        Case {
            name: "revoke view",
            before: ALL_BEFORE,
            after: &["REVOKE SELECT ON s.v FROM u"],
            refused: &[("view", "42501")],
        },
        Case {
            name: "revoke from view owner",
            before: ALL_BEFORE,
            after: &["REVOKE SELECT ON s.t FROM o"],
            refused: &[("view", "42501")],
        },
        Case {
            name: "revoke sequence",
            before: ALL_BEFORE,
            after: &["REVOKE USAGE ON SEQUENCE s.q FROM u"],
            refused: &[("sequence", "42501")],
        },
        // `BEGIN` の時点に権限が無ければ、後の付与は効かない。
        Case {
            name: "grant later",
            before: &[
                "GRANT USAGE ON SCHEMA s TO u",
                "GRANT USAGE ON SEQUENCE s.q TO u",
            ],
            after: &["GRANT SELECT ON s.t TO u"],
            refused: LATER_GRANT_PATHS,
        },
        Case {
            name: "recreate and grant",
            before: ALL_BEFORE,
            after: &[
                "DROP VIEW s.v",
                "DROP TABLE s.t",
                "CREATE TABLE s.t (id BIGINT PRIMARY KEY, n BIGINT)",
                "CREATE VIEW s.v AS SELECT id, n FROM s.t",
                "GRANT SELECT ON s.t TO o",
                "ALTER VIEW s.v OWNER TO o",
                "GRANT SELECT ON s.v TO u",
                "GRANT SELECT ON s.t TO u",
            ],
            refused: CHANGED_PATHS,
        },
        Case {
            name: "add column",
            before: ALL_BEFORE,
            after: &["ALTER TABLE s.t ADD COLUMN m BIGINT"],
            refused: CHANGED_PATHS,
        },
        Case {
            name: "recreate column and grant",
            before: &[
                "GRANT USAGE ON SCHEMA s TO u",
                "GRANT SELECT (id, n) ON s.t TO u",
                "GRANT USAGE ON SEQUENCE s.q TO u",
            ],
            after: &[
                "DROP VIEW s.v",
                "ALTER TABLE s.t DROP COLUMN n",
                "ALTER TABLE s.t ADD COLUMN n BIGINT",
                "CREATE VIEW s.v AS SELECT id, n FROM s.t",
                "GRANT SELECT ON s.t TO o",
                "ALTER VIEW s.v OWNER TO o",
                "GRANT SELECT ON s.v TO u",
                "GRANT SELECT (n) ON s.t TO u",
            ],
            refused: CHANGED_PATHS,
        },
        // 権限の無い主体には、定義の変化より前に `42501` を返す。
        Case {
            name: "add column and revoke",
            before: ALL_BEFORE,
            after: &[
                "ALTER TABLE s.t ADD COLUMN m BIGINT",
                "REVOKE SELECT ON s.t FROM u",
            ],
            refused: REVOKE_AFTER_CHANGE,
        },
        Case {
            name: "add column before a grant",
            before: &[
                "GRANT USAGE ON SCHEMA s TO u",
                "GRANT USAGE ON SEQUENCE s.q TO u",
            ],
            after: &[
                "ALTER TABLE s.t ADD COLUMN m BIGINT",
                "GRANT SELECT ON s.t TO u",
            ],
            refused: LATER_GRANT_AFTER_CHANGE,
        },
        // `USAGE` の取り消しと定義の変化・削除が重なっても、`USAGE` が先に立つ。`DO` と関数は `public.pt` を読む。
        Case {
            name: "add column and revoke usage",
            before: ALL_BEFORE,
            after: &[
                "ALTER TABLE s.t ADD COLUMN m BIGINT",
                "REVOKE USAGE ON SCHEMA s FROM u",
            ],
            refused: USAGE_REVOKED_AFTER_CHANGE,
        },
        Case {
            name: "drop table and revoke usage",
            before: ALL_BEFORE,
            after: &[
                "DROP VIEW s.v",
                "DROP TABLE s.t",
                "REVOKE USAGE ON SCHEMA s FROM u",
            ],
            refused: USAGE_REVOKED_AFTER_DROP,
        },
        Case {
            name: "unchanged",
            before: ALL_BEFORE,
            after: &["GRANT SELECT ON s.t TO g"],
            refused: &[],
        },
    ]
}

fn ext<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    sql: &str,
) -> String {
    let parsed = match core.parse_sql_prepared_with_declared_in_txn(s, t, sql, &[]) {
        Ok(p) => p,
        Err(e) => return e.wire_code().to_string(),
    };
    let bound = match core.bind_prepared_in_txn(s, t, &parsed, &[]) {
        Ok(b) => b,
        Err(e) => return e.wire_code().to_string(),
    };
    code(core.execute_prepared_in_txn(&ctx(), s, t, &parsed, &bound))
}

fn run_path(case: &Case, isolation: &str, path: &str, sql: &str) -> String {
    let (core, _g) = world();
    for sql in case.before {
        apply(&core, sql);
    }
    let mut s = user();
    core.load_session_udfs(&ctx(), &mut s)
        .expect("load functions");
    // `currval` はセッションで値を取った後だけ読める（付与が無ければ取れず、後の確認も拒否になる）。
    admin(&core, "GRANT USAGE ON SCHEMA s TO g");
    admin(&core, "GRANT USAGE ON SEQUENCE s.q TO g");
    let _ = core.execute_sql_in_session(&ctx(), &mut s, "SELECT nextval('s.q')");
    admin(&core, "REVOKE USAGE ON SEQUENCE s.q FROM g");
    admin(&core, "REVOKE USAGE ON SCHEMA s FROM g");
    let mut t = core.new_session_transaction();
    let begin = format!("BEGIN ISOLATION LEVEL {isolation}");
    assert_eq!(
        code(core.execute_sql_in_txn(&ctx(), &mut s, &mut t, &begin)),
        "ok"
    );
    for sql in case.after {
        apply(&core, sql);
    }
    match path {
        "ext" => ext(&core, &mut s, &mut t, sql),
        "copy to" => match core.begin_copy_in_txn(&ctx(), &s, &mut t, sql) {
            Ok(CopyPlan::To(..)) => "ok".to_string(),
            other => code(other),
        },
        _ => code(core.execute_sql_in_txn(&ctx(), &mut s, &mut t, sql)),
    }
}

#[test]
fn reads_in_a_transaction_require_the_privileges_committed_at_statement_start() {
    let mut failures = Vec::new();
    for case in cases() {
        for (path, sql) in PATHS {
            let want = case
                .refused
                .iter()
                .find(|(p, _)| p == path)
                .map_or("ok", |(_, c)| *c);
            for isolation in ISOLATION {
                let got = run_path(&case, isolation, path, sql);
                if got != want {
                    failures.push(format!(
                        "{} / {path} / {isolation}: {got}, want {want}",
                        case.name
                    ));
                    break;
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// 文の開始時点に無い表は、`BEGIN` の時点に残っていても読めない。
#[test]
fn a_table_dropped_or_renamed_after_begin_is_undefined() {
    for change in ["DROP TABLE s.t", "ALTER TABLE s.t RENAME TO t2"] {
        for isolation in ISOLATION {
            let (core, _g) = world();
            for sql in ALL_BEFORE {
                admin(&core, sql);
            }
            admin(&core, "DROP VIEW s.v");
            let mut s = user();
            let mut t = core.new_session_transaction();
            let begin = format!("BEGIN ISOLATION LEVEL {isolation}");
            assert_eq!(
                code(core.execute_sql_in_txn(&ctx(), &mut s, &mut t, &begin)),
                "ok"
            );
            admin(&core, change);
            let got = code(core.execute_sql_in_txn(&ctx(), &mut s, &mut t, "SELECT id FROM s.t"));
            assert_eq!(got, "42P01", "{change} / {isolation}");
        }
    }
}

/// 同じ Tx の未確定の付与・剥奪は、そのまま見える。
#[test]
fn uncommitted_privilege_changes_of_the_transaction_are_unchanged() {
    let (core, _g) = world();
    admin(&core, "GRANT USAGE ON SCHEMA s TO u");
    admin(&core, "GRANT SELECT ON s.t TO u");
    let (mut op, mut u) = (operator(), user());
    let mut t = core.new_session_transaction();
    for (as_user, sql, want) in [
        (false, "BEGIN", "ok"),
        (false, "REVOKE SELECT ON s.t FROM u", "ok"),
        (true, "SELECT id FROM s.t", "42501"),
        (false, "ROLLBACK", "ok"),
    ] {
        let s = if as_user { &mut u } else { &mut op };
        let got = code(core.execute_sql_in_txn(&ctx(), s, &mut t, sql));
        assert_eq!(got, want, "{sql}");
    }
}

/// SCHEMA の `USAGE` だけで決まる経路は、`BEGIN` の後の取り消しが、`BEGIN` の前の取り消しと同じ結果になる。
#[test]
fn usage_only_statements_match_a_transaction_begun_after_the_revoke() {
    for sql in [
        "SET CONSTRAINTS s.c_fk DEFERRED",
        "SELECT 's'::regnamespace",
    ] {
        for isolation in ISOLATION {
            // `revoke_after_begin`: `None` は取り消さない（成功する対照）。
            let run = |revoke_after_begin: Option<bool>| {
                let (core, _g) = world();
                for sql in [
                    "CREATE TABLE s.p (id BIGINT PRIMARY KEY)",
                    "CREATE TABLE s.c (id BIGINT PRIMARY KEY, r BIGINT, CONSTRAINT c_fk FOREIGN KEY (r) REFERENCES s.p (id) DEFERRABLE)",
                    "GRANT USAGE ON SCHEMA s TO u",
                ] {
                    admin(&core, sql);
                }
                let revoke = "REVOKE USAGE ON SCHEMA s FROM u";
                if revoke_after_begin == Some(false) {
                    admin(&core, revoke);
                }
                let mut s = user();
                let mut t = core.new_session_transaction();
                let begin = format!("BEGIN ISOLATION LEVEL {isolation}");
                assert_eq!(
                    code(core.execute_sql_in_txn(&ctx(), &mut s, &mut t, &begin)),
                    "ok"
                );
                if revoke_after_begin == Some(true) {
                    admin(&core, revoke);
                }
                match core.execute_sql_in_txn(&ctx(), &mut s, &mut t, sql) {
                    Ok(outcome) => format!("{outcome:?}"),
                    Err(e) => e.wire_code().to_string(),
                }
            };
            let refused = run(Some(false));
            assert_eq!(run(Some(true)), refused, "{sql} / {isolation}");
            assert_ne!(run(None), refused, "{sql} / {isolation}");
        }
    }
}

/// 呼び出す関数の `EXECUTE` が無い主体には、定義の変化を知らせない。
#[test]
fn a_missing_execute_privilege_is_reported_before_a_definition_change() {
    for sql in [
        "SELECT pf()",
        "SELECT id FROM pt WHERE id >= sf()",
        "SELECT id, pf() FROM pt",
        "SELECT count(*) FROM pt WHERE sf() > 0",
    ] {
        for extended in [false, true] {
            for (revoke, want) in [(false, "40001"), (true, "42501")] {
                let (core, _g) = world();
                apply(&core, "GRANT SELECT ON pt TO u");
                let mut s = user();
                core.load_session_udfs(&ctx(), &mut s)
                    .expect("load functions");
                let mut t = core.new_session_transaction();
                assert_eq!(
                    code(core.execute_sql_in_txn(&ctx(), &mut s, &mut t, "BEGIN")),
                    "ok"
                );
                if revoke {
                    apply(&core, "REVOKE EXECUTE ON FUNCTION sf() FROM PUBLIC");
                    apply(&core, "REVOKE EXECUTE ON FUNCTION pf() FROM PUBLIC");
                }
                apply(&core, "ALTER TABLE pt ADD COLUMN extra BIGINT");
                let got = if extended {
                    ext(&core, &mut s, &mut t, sql)
                } else {
                    code(core.execute_sql_in_txn(&ctx(), &mut s, &mut t, sql))
                };
                assert_eq!(got, want, "{sql} extended={extended}");
            }
        }
    }
}

/// 文の開始時点に権限が無ければ、本体の変数と列の衝突（`42702`）より先に拒否する。
#[test]
fn a_variable_conflict_is_not_reported_without_the_current_privilege() {
    let sql = "DO $$ DECLARE n BIGINT; BEGIN SELECT count(*) INTO n FROM pt WHERE n > 0; END $$";
    for (revoke, want) in [(false, "42702"), (true, "42501")] {
        let (core, _g) = world();
        apply(&core, "GRANT SELECT ON pt TO u");
        let mut s = user();
        let mut t = core.new_session_transaction();
        assert_eq!(
            code(core.execute_sql_in_txn(&ctx(), &mut s, &mut t, "BEGIN")),
            "ok"
        );
        if revoke {
            apply(&core, "REVOKE SELECT ON pt FROM u");
        }
        assert_eq!(
            code(core.execute_sql_in_txn(&ctx(), &mut s, &mut t, sql)),
            want
        );
    }
}

/// 定義の変化の `40001` の後は、`SAVEPOINT` へ戻れない（直列化の衝突と同じ扱い）。
#[test]
fn a_definition_change_leaves_the_transaction_to_be_rolled_back() {
    let (core, _g) = world();
    apply(&core, "GRANT SELECT ON pt TO u");
    let mut s = user();
    let mut t = core.new_session_transaction();
    for (sql, want) in [("BEGIN", "ok"), ("SAVEPOINT sp", "ok")] {
        assert_eq!(
            code(core.execute_sql_in_txn(&ctx(), &mut s, &mut t, sql)),
            want
        );
    }
    apply(&core, "ALTER TABLE pt ADD COLUMN extra BIGINT");
    for (sql, want) in [
        ("SELECT id FROM pt", "40001"),
        ("ROLLBACK TO SAVEPOINT sp", "25P02"),
        ("ROLLBACK", "ok"),
    ] {
        assert_eq!(
            code(core.execute_sql_in_txn(&ctx(), &mut s, &mut t, sql)),
            want
        );
    }
}

/// `BEGIN` を実行した `session` の Tx。
fn begin<'a>(core: &'a EngineCore, session: &mut SessionState) -> SessionTransaction<'a> {
    let mut t = core.new_session_transaction();
    assert_eq!(run(core, session, &mut t, "BEGIN"), "ok");
    t
}

fn run<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    sql: &str,
) -> String {
    code(core.execute_sql_in_txn(&ctx(), session, t, sql))
}

/// 運用者権限を持たず、初期ロールの全権限だけを持つセッション。
fn initial_role() -> SessionState {
    let mut s = SessionState::default();
    s.bind_role_ids(4, 4);
    s.grant_bootstrap_all_privileges();
    assert!(s.bind_resolution_tenant("alice"));
    s
}

/// テナントも利用者も束縛しないロールなしのセッション。
fn unbound() -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant("alice"));
    s
}

/// ACL を引かない主体は、`BEGIN` の後の定義の変化・削除でこれまでと同じ結果になる。ビューの所有者の権限は見る。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn principals_that_skip_privilege_checks_keep_their_previous_results() {
    type Make = fn() -> SessionState;
    let principals: [(&str, Make); 3] = [
        ("operator", operator),
        ("initial role", initial_role),
        ("unbound", unbound),
    ];
    for (who, make) in principals {
        for (change, extended_want) in [
            ("ALTER TABLE s.t ADD COLUMN m BIGINT", "0A000"),
            ("DROP TABLE s.t", "ok"),
        ] {
            let (core, _g) = world();
            admin(&core, "DROP VIEW s.v");
            let mut s = make();
            let mut t = begin(&core, &mut s);
            let parsed = core
                .parse_sql_prepared_with_declared_in_txn(&s, &t, "SELECT id FROM s.t", &[])
                .expect("parse");
            admin(&core, change);
            assert_eq!(
                run(&core, &mut s, &mut t, "SELECT id FROM s.t"),
                "ok",
                "{who}: {change}"
            );
            let got = match core.bind_prepared_in_txn(&s, &t, &parsed, &[]) {
                Ok(bound) => {
                    code(core.execute_prepared_in_txn(&ctx(), &mut s, &mut t, &parsed, &bound))
                }
                Err(e) => e.wire_code().to_string(),
            };
            // ロールなしは最新の判定をしないので、拡張クエリも変化を返さない。
            let want = if who == "unbound" {
                "ok"
            } else {
                extended_want
            };
            assert_eq!(got, want, "{who}: {change}");
        }
        let (core, _g) = world();
        let mut s = make();
        let mut t = begin(&core, &mut s);
        admin(&core, "REVOKE SELECT ON s.t FROM o");
        let want = if who == "unbound" { "ok" } else { "42501" };
        for sql in [
            "SELECT id FROM s.v",
            "SELECT id FROM s.t WHERE id IN (SELECT id FROM s.v)",
        ] {
            let mut t2 = core.new_session_transaction();
            let t = if sql.contains("WHERE") {
                // 先の拒否で失敗した Tx は使わず、取り消しの前の状態から始め直す。
                admin(&core, "GRANT SELECT ON s.t TO o");
                assert_eq!(run(&core, &mut s, &mut t2, "BEGIN"), "ok");
                admin(&core, "REVOKE SELECT ON s.t FROM o");
                &mut t2
            } else {
                &mut t
            };
            assert_eq!(run(&core, &mut s, t, sql), want, "{who}: {sql}");
        }
    }
}

/// 表の所有者と付与を受けた主体には、定義の版を照合する。
#[test]
fn owners_and_grantees_are_told_about_a_definition_change() {
    for setup in ["ALTER TABLE s.t OWNER TO u", "GRANT SELECT ON s.t TO u"] {
        let (core, _g) = world();
        admin(&core, "DROP VIEW s.v");
        admin(&core, "GRANT USAGE, CREATE ON SCHEMA s TO u");
        admin(&core, setup);
        let mut s = user();
        let mut t = begin(&core, &mut s);
        admin(&core, "ALTER TABLE s.t ADD COLUMN m BIGINT");
        assert_eq!(
            run(&core, &mut s, &mut t, "SELECT id FROM s.t"),
            "40001",
            "{setup}"
        );
    }
}

/// 照合の要否は、文を実行する時点の現在のロールで決まる。
#[test]
fn the_current_role_decides_whether_the_statement_start_state_is_checked() {
    let (core, _g) = world();
    apply(&core, "GRANT SELECT ON pt TO u");
    admin(&core, "GRANT u TO root");
    let mut s = operator();
    let mut t = begin(&core, &mut s);
    apply(&core, "ALTER TABLE pt ADD COLUMN extra BIGINT");
    assert_eq!(run(&core, &mut s, &mut t, "SELECT id FROM pt"), "ok");
    assert_eq!(run(&core, &mut s, &mut t, "SET ROLE u"), "ok");
    assert_eq!(run(&core, &mut s, &mut t, "SAVEPOINT sp"), "ok");
    apply(&core, "REVOKE SELECT ON pt FROM u");
    assert_eq!(run(&core, &mut s, &mut t, "SELECT id FROM pt"), "42501");
    // `42501` の後は `SAVEPOINT` へ戻れるが、権限は戻らない。
    assert_eq!(run(&core, &mut s, &mut t, "ROLLBACK TO SAVEPOINT sp"), "ok");
    assert_eq!(run(&core, &mut s, &mut t, "SELECT id FROM pt"), "42501");
    assert_eq!(run(&core, &mut s, &mut t, "ROLLBACK TO SAVEPOINT sp"), "ok");
    assert_eq!(run(&core, &mut s, &mut t, "RESET ROLE"), "ok");
    assert_eq!(run(&core, &mut s, &mut t, "SELECT id FROM pt"), "ok");
}

/// `BEGIN` の後に足した列が本体の変数と衝突しても、列名を含む `42702` は返さない。
#[test]
fn a_column_added_after_begin_does_not_surface_a_variable_conflict() {
    let sql = "DO $$ DECLARE extra BIGINT; BEGIN SELECT count(*) INTO extra FROM pt WHERE extra > 0; END $$";
    for (revoke, want) in [(false, "40001"), (true, "42501")] {
        let (core, _g) = world();
        apply(&core, "GRANT SELECT ON pt TO u");
        let mut s = user();
        let mut t = begin(&core, &mut s);
        apply(&core, "ALTER TABLE pt ADD COLUMN extra BIGINT");
        if revoke {
            apply(&core, "REVOKE SELECT ON pt FROM u");
        }
        let err = core
            .execute_sql_in_txn(&ctx(), &mut s, &mut t, sql)
            .expect_err("refused");
        assert_eq!(err.wire_code(), want);
        assert!(!err.to_string().contains("extra"), "{err}");
    }
}

/// Tx の外で解析した文も、明示 Tx の中の束縛は両方の時点で判定する。
#[test]
fn a_statement_parsed_outside_the_transaction_is_judged_at_both_points() {
    for (before, after, want) in [
        (None, None, "ok"),
        (None, Some("REVOKE SELECT ON pt FROM u"), "42501"),
        (
            Some("REVOKE SELECT ON pt FROM u"),
            Some("GRANT SELECT ON pt TO u"),
            "42501",
        ),
        (
            None,
            Some("ALTER TABLE pt ADD COLUMN extra BIGINT"),
            "40001",
        ),
    ] {
        let (core, _g) = world();
        apply(&core, "GRANT SELECT ON pt TO u");
        let mut s = user();
        let mut t = core.new_session_transaction();
        let parsed = core
            .parse_sql_prepared_with_declared_in_txn(&s, &t, "SELECT id FROM pt", &[])
            .expect("parse");
        if let Some(sql) = before {
            apply(&core, sql);
        }
        assert_eq!(run(&core, &mut s, &mut t, "BEGIN"), "ok");
        if let Some(sql) = after {
            apply(&core, sql);
        }
        let got = match core.bind_prepared_in_txn(&s, &t, &parsed, &[]) {
            Ok(bound) => {
                code(core.execute_prepared_in_txn(&ctx(), &mut s, &mut t, &parsed, &bound))
            }
            Err(e) => e.wire_code().to_string(),
        };
        assert_eq!(got, want, "{before:?} {after:?}");
    }
}

/// 占有を取る前の暗黙 Tx（読み書き・読み取り専用）は、文の開始時点の状態だけで判定して読む。前の文の後に確定した
/// `REVOKE`・`GRANT` は次の文に効き、定義の変化は `40001` にしない（Issue #4675）。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn an_implicit_transaction_without_the_writer_is_judged_at_each_statement() {
    const READ: &str = "SELECT id FROM pt";
    for read_only in [false, true] {
        let (core, _g) = world();
        for sql in ALL_BEFORE {
            apply(&core, sql);
        }
        apply(&core, "GRANT SELECT ON pt TO u");
        let mut s = user();
        core.load_session_udfs(&ctx(), &mut s).expect("udfs");
        let drawn = code(core.execute_sql_in_session(&ctx(), &mut s, "SELECT nextval('s.q')"));
        assert_eq!(drawn, "ok");
        if read_only {
            let mut setup = core.new_session_transaction();
            let set = "SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY";
            assert_eq!(run(&core, &mut s, &mut setup, set), "ok");
        }
        let mut t = core.new_session_transaction();
        // 既存のルーチン・採番の現在値の経路も、占有の前のまま読める。
        core.begin_implicit_transaction(&mut t, &s)
            .expect("implicit transaction");
        for (path, sql) in PATHS {
            if matches!(*path, "ext" | "declare" | "declare hold") {
                continue;
            }
            let got = if *path == "copy to" {
                code(core.begin_copy_in_txn(&ctx(), &s, &mut t, sql))
            } else {
                run(&core, &mut s, &mut t, sql)
            };
            assert_eq!(got, "ok", "read_only={read_only} {path}");
        }
        t.abort_implicit();

        core.begin_implicit_transaction(&mut t, &s)
            .expect("implicit transaction");
        assert_eq!(run(&core, &mut s, &mut t, READ), "ok");
        apply(&core, "REVOKE SELECT ON pt FROM u");
        assert_eq!(run(&core, &mut s, &mut t, READ), "42501");

        core.begin_implicit_transaction(&mut t, &s)
            .expect("implicit transaction");
        assert_eq!(run(&core, &mut s, &mut t, "SELECT id FROM s.t"), "ok");
        apply(&core, "GRANT SELECT ON pt TO u");
        assert_eq!(run(&core, &mut s, &mut t, READ), "ok");
        apply(&core, "ALTER TABLE pt ADD COLUMN extra BIGINT");
        assert_eq!(run(&core, &mut s, &mut t, READ), "ok");
        // 読み書きの Tx では採番の現在値の文も占有を取るので、占有の前の経路は読み取り専用で確かめる。
        if read_only {
            assert_eq!(run(&core, &mut s, &mut t, "SELECT currval('s.q')"), "ok");
            assert_eq!(run(&core, &mut s, &mut t, "SELECT lastval()"), "ok");
            apply(&core, "REVOKE USAGE ON SEQUENCE s.q FROM u");
            assert_eq!(run(&core, &mut s, &mut t, "SELECT currval('s.q')"), "42501");
        }
        t.abort_implicit();
    }
}

/// 既定が `REPEATABLE READ` の読み取り専用の暗黙 Tx は開始時点を読むので、明示 Tx と同じく `BEGIN` の時点と文の開始時点の
/// 両方で判定する。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn a_repeatable_read_read_only_implicit_transaction_is_judged_at_both_points() {
    const READ: &str = "SELECT id FROM pt";
    const GRANT: &str = "GRANT SELECT ON pt TO u";
    const REVOKE: &str = "REVOKE SELECT ON pt FROM u";
    for (before, after, want) in [
        (GRANT, REVOKE, "42501"),
        (REVOKE, GRANT, "42501"),
        (GRANT, "ALTER TABLE pt ADD COLUMN extra BIGINT", "40001"),
    ] {
        let (core, _g) = world();
        apply(&core, GRANT);
        let mut s = user();
        let mut setup = core.new_session_transaction();
        for set in [
            "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL REPEATABLE READ",
            "SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY",
        ] {
            assert_eq!(run(&core, &mut s, &mut setup, set), "ok", "{set}");
        }
        apply(&core, before);
        let mut t = core.new_session_transaction();
        core.begin_implicit_transaction(&mut t, &s)
            .expect("implicit transaction");
        apply(&core, after);
        assert_eq!(run(&core, &mut s, &mut t, READ), want, "{before} / {after}");
    }
}

/// `BEGIN` の後に付与した `USAGE` と `EXECUTE` の扱い。表の読み取りの `USAGE` は、簡易クエリは名前の解決の時点（最新）で
/// 判定し、拡張クエリは `BEGIN` の時点でも要る。`EXECUTE` は最新だけで判定する。
#[test]
fn usage_and_execute_granted_after_begin() {
    for (revoke, grant, sql, simple, extended) in [
        (
            "REVOKE USAGE ON SCHEMA s FROM u",
            "GRANT USAGE ON SCHEMA s TO u",
            "SELECT id FROM s.t",
            "ok",
            "42501",
        ),
        (
            "REVOKE EXECUTE ON FUNCTION sf() FROM PUBLIC",
            "GRANT EXECUTE ON FUNCTION sf() TO PUBLIC",
            "SELECT sf()",
            "ok",
            "ok",
        ),
    ] {
        for (ext_path, want) in [(false, simple), (true, extended)] {
            let (core, _g) = world();
            for sql in [
                "GRANT USAGE ON SCHEMA s TO u",
                "GRANT SELECT ON s.t TO u",
                "GRANT SELECT ON pt TO u",
            ] {
                admin(&core, sql);
            }
            admin(&core, revoke);
            let mut s = user();
            core.load_session_udfs(&ctx(), &mut s)
                .expect("load functions");
            let mut t = begin(&core, &mut s);
            admin(&core, grant);
            let got = if ext_path {
                ext(&core, &mut s, &mut t, sql)
            } else {
                run(&core, &mut s, &mut t, sql)
            };
            assert_eq!(got, want, "{grant} extended={ext_path}");
        }
    }
}

/// 拡張クエリの入口ごとの応答。`stage` は、`after` の前に済ませておく段。
fn staged(sql: &str, stage: &str, session: fn() -> SessionState, after: &[&str]) -> String {
    let (core, _g) = world();
    for sql in ALL_BEFORE {
        admin(&core, sql);
    }
    admin(&core, "GRANT SELECT ON pt TO u");
    let mut s = session();
    core.load_session_udfs(&ctx(), &mut s)
        .expect("load functions");
    let mut t = core.new_session_transaction();
    let parse = |s: &SessionState, t: &SessionTransaction<'_>| {
        core.parse_sql_prepared_with_declared_in_txn(s, t, sql, &[])
            .expect("parse")
    };
    let outside = (stage == "parsed outside").then(|| parse(&s, &t));
    assert_eq!(run(&core, &mut s, &mut t, "BEGIN"), "ok");
    let parsed = outside.unwrap_or_else(|| parse(&s, &t));
    let bound = (stage == "bound").then(|| {
        core.bind_prepared_in_txn(&s, &t, &parsed, &[])
            .expect("bind")
    });
    for sql in after {
        admin(&core, sql);
    }
    match (stage, bound) {
        ("describe", _) => code(core.describe_prepared_in_txn(&s, &t, &parsed)),
        (_, Some(bound)) => {
            code(core.recheck_prepared_read_privileges_in_txn(&s, &t, &parsed, &bound))
        }
        _ => code(core.bind_prepared_in_txn(&s, &t, &parsed, &[])),
    }
}

const STAGES: [&str; 4] = ["parsed", "parsed outside", "describe", "bound"];

const COPIES: [&str; 2] = ["COPY s.t TO STDOUT", "COPY (SELECT id FROM s.t) TO STDOUT"];

/// 準備済みの `COPY TO` も、`USAGE` → 表の権限 → 定義の版の順に判定する。
#[test]
fn a_prepared_copy_to_reports_privileges_before_definition_changes() {
    const ALTER: &str = "ALTER TABLE s.t ADD COLUMN m BIGINT";
    const REVOKE_USAGE: &str = "REVOKE USAGE ON SCHEMA s FROM u";
    let changes: [(&[&str], &str); 5] = [
        (&[REVOKE_USAGE, ALTER], "42501"),
        (&[REVOKE_USAGE, "DROP VIEW s.v", "DROP TABLE s.t"], "42501"),
        (&["REVOKE SELECT ON s.t FROM u", ALTER], "42501"),
        (&["DROP VIEW s.v", "DROP TABLE s.t"], "42P01"),
        (&[ALTER], "40001"),
    ];
    let mut failures = Vec::new();
    for sql in COPIES {
        for stage in STAGES {
            for (after, want) in changes {
                let got = staged(sql, stage, user, after);
                if got != want {
                    failures.push(format!("{sql} / {stage} / {after:?}: {got}, want {want}"));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// ACL を引かない主体の準備済みの `COPY TO` は、定義の版を照合しない。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn a_prepared_copy_to_of_an_unchecked_principal_ignores_definition_changes() {
    let principals: [fn() -> SessionState; 2] = [operator, initial_role];
    for session in principals {
        for sql in COPIES {
            for stage in STAGES {
                for after in [
                    &["ALTER TABLE s.t ADD COLUMN m BIGINT"][..],
                    &["DROP VIEW s.v", "DROP TABLE s.t"][..],
                ] {
                    assert_eq!(
                        staged(sql, stage, session, after),
                        "ok",
                        "{sql} / {stage} / {after:?}"
                    );
                }
            }
        }
    }
}

/// 値を取っていないセッションの `currval` も、未定義より先に権限を判定する。
#[test]
fn currval_without_a_session_value_reports_the_privilege_first() {
    for (revoke, want) in [(false, "55000"), (true, "42501")] {
        for sql in [
            "SELECT currval('pq')",
            "SELECT id, currval('pq') FROM pt",
            "SELECT cf()",
            "DO $$ DECLARE c BIGINT; BEGIN c := currval('pq'); END $$",
            "COPY (SELECT currval('pq') FROM pt) TO STDOUT",
        ] {
            for extended in [false, true] {
                if extended && sql.starts_with("COPY") {
                    continue;
                }
                let (core, _g) = world();
                for sql in [
                    "GRANT SELECT ON pt TO u",
                    "CREATE SEQUENCE pq",
                    "GRANT USAGE ON SEQUENCE pq TO u",
                    "CREATE FUNCTION cf() RETURNS BIGINT LANGUAGE plpgsql AS $$ BEGIN RETURN currval('pq'); END $$",
                ] {
                    admin(&core, sql);
                }
                let mut s = user();
                core.load_session_udfs(&ctx(), &mut s)
                    .expect("load functions");
                let mut t = begin(&core, &mut s);
                if revoke {
                    admin(&core, "REVOKE USAGE ON SEQUENCE pq FROM u");
                }
                let got = if extended {
                    ext(&core, &mut s, &mut t, sql)
                } else if sql.starts_with("COPY") {
                    code(core.begin_copy_in_txn(&ctx(), &s, &mut t, sql))
                } else {
                    run(&core, &mut s, &mut t, sql)
                };
                assert_eq!(got, want, "{sql} extended={extended}");
            }
        }
    }
}

/// 準備済みの `COPY TO` が呼ぶ関数の `EXECUTE` が無い主体には、定義の変化より先に `42501` を返す。
#[test]
fn a_prepared_copy_to_reports_a_missing_execute_before_a_definition_change() {
    const ALTER: &str = "ALTER TABLE pt ADD COLUMN extra BIGINT";
    const REVOKE: &str = "REVOKE EXECUTE ON FUNCTION sf() FROM PUBLIC";
    let sql = "COPY (SELECT id FROM pt WHERE id >= sf()) TO STDOUT";
    let mut failures = Vec::new();
    for stage in STAGES {
        for (after, want) in [
            (&[][..], "ok"),
            (&[ALTER][..], "40001"),
            (&[ALTER, REVOKE][..], "42501"),
        ] {
            let got = staged(sql, stage, user, after);
            if got != want {
                failures.push(format!("{stage} / {after:?}: {got}, want {want}"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// 文の中で呼ぶ SEQUENCE の関数は、権限を実行のときに判定し、現在値は最後に見る。表の定義の版は、どちらより先に返りうる。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn a_definition_change_is_reported_before_the_sequence_checks_of_a_scan() {
    const ALTER: &str = "ALTER TABLE pt ADD COLUMN extra BIGINT";
    const REVOKE: &str = "REVOKE USAGE ON SEQUENCE pq FROM u";
    for (after, want) in [
        (&[REVOKE][..], "42501"),
        (&[ALTER, REVOKE][..], "40001"),
        (&[ALTER][..], "40001"),
        (&[][..], "55000"),
    ] {
        for extended in [false, true] {
            let (core, _g) = world();
            for sql in [
                "GRANT SELECT ON pt TO u",
                "CREATE SEQUENCE pq",
                "GRANT USAGE ON SEQUENCE pq TO u",
            ] {
                admin(&core, sql);
            }
            let mut s = user();
            let mut t = begin(&core, &mut s);
            for sql in after {
                admin(&core, sql);
            }
            let sql = "SELECT id, currval('pq') FROM pt";
            let got = if extended {
                ext(&core, &mut s, &mut t, sql)
            } else {
                run(&core, &mut s, &mut t, sql)
            };
            assert_eq!(got, want, "{after:?} extended={extended}");
        }
    }
}
