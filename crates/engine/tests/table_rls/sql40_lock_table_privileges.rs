//! `LOCK TABLE` の権限の結合テスト（SQL-38・SQL-40・RLS-12 のポインタ。Issue #4675。設計記録:
//! `docs/design/privilege-check-paths.md` の「`LOCK TABLE` の権限」節）。
//!
//! 期待値は `postgres:17.11` の実測。エンジンと PG で違うもの（`READ ONLY` の Tx の `25006`・一時表の `0A000`・所有者の
//! 記録が無いビュー）は、各試験に書く。拒否は占有を取る前に返るので、拒否の後に別テナントが書けることも確かめる。

use std::sync::atomic::{AtomicU64, Ordering};

use engine::core::{BootstrapUser, EngineCore, UsersFileRoleBinding};
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;

use crate::rls13_matview_refresh_owner_eval::{bound, code, ok, operator, tx};
use crate::sql40_authorize_before_writer::{extended, new_core, other_writes};

/// `CREATE ROLE` の順（ID は 1 から）。
const ROLES: [&str; 17] = [
    "own",
    "vown",
    "nobody",
    "colsel",
    "colins",
    "colupd",
    "r_select",
    "r_insert",
    "r_update",
    "r_delete",
    "r_truncate",
    "r_references",
    "r_trigger",
    "r_maintain",
    "mem",
    "memnoinh",
    "boot",
];

const MODES: [&str; 8] = [
    "ACCESS SHARE",
    "ROW SHARE",
    "ROW EXCLUSIVE",
    "SHARE UPDATE EXCLUSIVE",
    "SHARE",
    "SHARE ROW EXCLUSIVE",
    "EXCLUSIVE",
    "ACCESS EXCLUSIVE",
];

fn id(role: &str) -> u64 {
    ROLES.iter().position(|r| *r == role).expect("role") as u64 + 1
}

fn as_role(core: &EngineCore, role: &str, sql: &str) {
    ok(core, "t1", &mut bound("t1", id(role), true), sql);
}

/// 表 `t`・`other`、ビュー `v`、matview・索引・SEQUENCE を `own` が持つ。
fn world(core: &EngineCore) {
    for r in ROLES {
        ok(core, "t1", &mut operator("t1"), &format!("CREATE ROLE {r}"));
    }
    for sql in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT)",
        "CREATE TABLE other (id BIGINT PRIMARY KEY)",
        "CREATE VIEW v AS SELECT id, n FROM t",
        "CREATE MATERIALIZED VIEW mv AS SELECT id FROM t",
        "CREATE INDEX ix ON t (n)",
        "CREATE SEQUENCE sq",
        "CREATE SCHEMA s1",
        "CREATE TABLE s1.t (id BIGINT PRIMARY KEY)",
        "GRANT UPDATE ON s1.t TO r_update",
        "GRANT own TO mem",
        "GRANT own TO memnoinh WITH INHERIT FALSE",
        "GRANT SELECT (id) ON t TO colsel",
        "GRANT INSERT (id) ON t TO colins",
        "GRANT UPDATE (id) ON t TO colupd",
    ] {
        as_role(core, "own", sql);
    }
    for p in [
        "SELECT",
        "INSERT",
        "UPDATE",
        "DELETE",
        "TRUNCATE",
        "REFERENCES",
        "TRIGGER",
        "MAINTAIN",
    ] {
        let role = format!("r_{}", p.to_ascii_lowercase());
        for o in ["t", "v"] {
            as_role(core, "own", &format!("GRANT {p} ON {o} TO {role}"));
        }
    }
    ok(
        core,
        "t2",
        &mut operator("t2"),
        "CREATE TABLE o (id BIGINT PRIMARY KEY)",
    );
}

/// `role` として明示 Tx で `sql` を流した応答の SQLSTATE（成功は `ok`）。拒否なら、Tx を開いたまま別テナントが書ける。
fn lock_as(core: &EngineCore, role: &str, sql: &str) -> String {
    // 別テナントが書く行の番号（試験の間で重ならないだけでよい）。
    static ROW: AtomicU64 = AtomicU64::new(1);
    let mut s = bound("t1", id(role), false);
    if role == "boot" {
        s.grant_bootstrap_all_privileges();
    }
    let mut t = core.new_session_transaction();
    assert_eq!(tx(core, "t1", &mut s, &mut t, "BEGIN"), "ok");
    assert_eq!(tx(core, "t1", &mut s, &mut t, "SAVEPOINT a"), "ok");
    let got = tx(core, "t1", &mut s, &mut t, sql);
    let writable = other_writes(core, &mut ROW.fetch_add(1, Ordering::Relaxed));
    if got == "ok" {
        assert!(writable.starts_with("55P03"), "{role} {sql}: {writable}");
    } else {
        assert_eq!(writable, "ok", "{role} {sql}: {got}");
    }
    assert_eq!(tx(core, "t1", &mut s, &mut t, "ROLLBACK"), "ok");
    got.get(..5).unwrap_or(&got).to_string()
}

fn assert_all(core: &EngineCore, cases: &[(&str, &str, &str)]) {
    let mut bad = Vec::new();
    for (role, sql, want) in cases {
        let got = lock_as(core, role, sql);
        if got != *want {
            bad.push(format!("{role}: {sql}: got {got}, want {want}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// 8 モード × 権限の表（表とビューで同じ）。列だけの付与・`REFERENCES`・`TRIGGER` は、どのモードも許さない。
#[test]
fn each_mode_needs_one_of_its_table_privileges() {
    let (core, _g) = new_core("sql40-lock-modes");
    world(&core);
    let any_mode = ["r_update", "r_delete", "r_truncate", "r_maintain"];
    let mut bad = Vec::new();
    for object in ["t", "v"] {
        for (i, mode) in MODES.iter().enumerate() {
            for role in ROLES {
                if role == "vown" || (object == "v" && role.starts_with("col")) {
                    continue;
                }
                let allowed = any_mode.contains(&role)
                    || ["own", "mem", "boot"].contains(&role)
                    || (role == "r_insert" && i <= 2)
                    || (role == "r_select" && i == 0);
                let want = if allowed { "ok" } else { "42501" };
                let sql = format!("LOCK TABLE {object} IN {mode} MODE");
                let got = lock_as(&core, role, &sql);
                if got != want {
                    bad.push(format!("{role}: {sql}: got {got}, want {want}"));
                }
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));

    // 既定は ACCESS EXCLUSIVE。`ONLY` は判定を変えない。PUBLIC への付与も数える。
    assert_all(
        &core,
        &[
            ("r_insert", "LOCK TABLE t", "42501"),
            ("r_update", "LOCK t", "ok"),
            ("r_update", "LOCK TABLE ONLY t", "ok"),
            ("nobody", "LOCK TABLE ONLY t", "42501"),
            ("nobody", "LOCK TABLE t NOWAIT", "42501"),
        ],
    );
    as_role(&core, "own", "GRANT UPDATE ON t TO PUBLIC");
    assert_all(&core, &[("nobody", "LOCK TABLE t", "ok")]);
}

/// 対象は書かれた順に 1 つずつ、存在・種別 → 権限の順で判定する。表とビュー以外の種別は、権限に関係なく `42809`。
#[test]
fn targets_are_checked_one_by_one_in_the_written_order() {
    let (core, _g) = new_core("sql40-lock-targets");
    world(&core);
    let mut cases = vec![
        ("r_update", "LOCK TABLE t, other", "42501"),
        ("r_update", "LOCK TABLE other, t", "42501"),
        ("r_update", "LOCK TABLE other, nosuch", "42501"),
        ("r_update", "LOCK TABLE nosuch, other", "42P01"),
        ("r_update", "LOCK TABLE t, nosuch", "42P01"),
        ("r_update", "LOCK TABLE other, mv", "42501"),
        ("r_update", "LOCK TABLE mv, other", "42809"),
        ("own", "LOCK TABLE t, other", "ok"),
    ];
    for role in ["nobody", "r_update", "own", "boot"] {
        cases.extend([
            (role, "LOCK TABLE mv", "42809"),
            (role, "LOCK TABLE ix", "42809"),
            // SEQUENCE は `TRUNCATE` などと同じく表の名前空間で見えない（PG は `42809`）。
            (role, "LOCK TABLE sq", "42P01"),
            (role, "LOCK TABLE nosuch", "42P01"),
            (role, "LOCK TABLE nosch.t", "3F000"),
        ]);
    }
    // SCHEMA の `USAGE` が無ければ、対象の有無も権限も応答に出ない。
    for sql in ["LOCK TABLE s1.t", "LOCK TABLE s1.nosuch"] {
        cases.push(("r_update", sql, "42501"));
    }
    assert_all(&core, &cases);
}

/// ビューの本文が読む物は、実行者ではなくビューの所有者の権限で判定する（入れ子・副問い合わせ・JOIN・CTE・集合演算も
/// 同じ）。実行者が全権限を持っていても、所有者の不足は拒否する。
#[test]
fn view_bodies_are_checked_as_the_view_owner() {
    let (core, _g) = new_core("sql40-lock-views");
    world(&core);
    as_role(&core, "own", "GRANT SELECT ON other TO vown");
    as_role(&core, "own", "GRANT ALL ON t TO vown");
    let views = [
        ("w_simple", "SELECT id FROM other"),
        ("w_nested", "SELECT id FROM w_simple"),
        (
            "w_in",
            "SELECT id FROM t WHERE id IN (SELECT id FROM other LIMIT 3) LIMIT 5",
        ),
        (
            "w_scalar",
            "SELECT id FROM t WHERE n = (SELECT max(id) FROM other) LIMIT 5",
        ),
        (
            "w_join",
            "SELECT t.id FROM t JOIN other ON t.id = other.id LIMIT 5",
        ),
        (
            "w_lateral",
            "SELECT a.id FROM t a, LATERAL (SELECT id FROM other x WHERE x.id = a.id \
             ORDER BY id LIMIT 2) b LIMIT 5",
        ),
        (
            "w_cte",
            "WITH q AS (SELECT id FROM other) SELECT id FROM q LIMIT 5",
        ),
        ("w_union", "(SELECT id FROM t) UNION (SELECT id FROM other)"),
    ];
    for (name, body) in views {
        as_role(&core, "vown", &format!("CREATE VIEW {name} AS {body}"));
        as_role(&core, "vown", &format!("GRANT ALL ON {name} TO nobody"));
    }
    let expect = |mode: &str, want: &str, when: &str| {
        for (name, _) in views {
            let sql = format!("LOCK TABLE {name} IN {mode} MODE");
            for role in ["nobody", "boot"] {
                assert_eq!(lock_as(&core, role, &sql), want, "{when} {role} {sql}");
            }
            // ビューの所有者本人も、下の表の権限が要る。
            assert_eq!(lock_as(&core, "vown", &sql), want, "{when} {sql}");
            // ビュー自身への権限が無ければ、下の表の所有者でも拒否する。
            assert_eq!(lock_as(&core, "own", &sql), "42501", "{when} {sql}");
        }
    };
    expect("ACCESS SHARE", "ok", "owner has SELECT");
    expect("ROW SHARE", "42501", "owner has SELECT");
    expect("ACCESS EXCLUSIVE", "42501", "owner has SELECT");
    as_role(&core, "own", "GRANT UPDATE ON other TO vown");
    expect("ACCESS EXCLUSIVE", "ok", "owner has UPDATE");
    as_role(&core, "own", "REVOKE ALL ON other FROM vown");
    expect("ACCESS SHARE", "42501", "owner has nothing");

    // `FROM` に関数を置く本文・`CROSS JOIN`: 表の名前だけを判定し、関数の名前は対象にしない。
    as_role(
        &core,
        "own",
        "CREATE TABLE arrs (id INT PRIMARY KEY, arr INT[])",
    );
    let functions = [
        (
            "f_series",
            "SELECT a.id FROM arrs a, LATERAL generate_series(1, array_upper(a.arr, 1)) AS s(r) \
             LIMIT 5",
        ),
        (
            "f_unnest",
            "SELECT a.id, u.v FROM arrs a, LATERAL unnest(a.arr) AS u(v) LIMIT 5",
        ),
        (
            "f_lateral_unnest",
            "SELECT a.id, b.n FROM arrs a, LATERAL (SELECT n FROM t y WHERE y.id = a.id \
             ORDER BY n LIMIT 2) b, LATERAL unnest(a.arr) AS u(v) LIMIT 5",
        ),
        ("f_cross", "SELECT t.id FROM t CROSS JOIN arrs LIMIT 5"),
        ("f_comma", "SELECT t.id FROM t, arrs LIMIT 5"),
    ];
    let mut got = Vec::new();
    for owner in ["own", "vown"] {
        as_role(&core, "own", "GRANT SELECT ON arrs TO vown");
        for (name, body) in functions {
            let view = format!("{owner}_{name}");
            as_role(&core, owner, &format!("CREATE VIEW {view} AS {body}"));
            as_role(&core, owner, &format!("GRANT ALL ON {view} TO nobody"));
        }
        as_role(&core, "own", "REVOKE ALL ON arrs FROM vown");
        let want = if owner == "own" { "ok" } else { "42501" };
        for (name, _) in functions {
            let sql = format!("LOCK TABLE {owner}_{name}");
            let answer = lock_as(&core, "nobody", &sql);
            if answer != want {
                got.push(format!("{sql}: got {answer}, want {want}"));
            }
        }
    }
    assert!(got.is_empty(), "{got:#?}");
}

/// SCHEMA の中のビューも `public` と同じ規則で判定する。加えて実行者には SCHEMA の `USAGE` が要る（ビューの所有者には
/// 要らない）。`BEGIN` の後に取り消された `USAGE` も、占有を取る前に拒否する。
#[test]
fn views_in_a_schema_need_usage_and_the_same_table_privileges() {
    let (core, _g) = new_core("sql40-lock-schema-views");
    world(&core);
    let own = |sql: &str| as_role(&core, "own", sql);
    own("CREATE TABLE s1.other (id BIGINT PRIMARY KEY)");
    own("CREATE TABLE s1.arrs (id INT PRIMARY KEY, arr INT[])");
    own("GRANT USAGE ON SCHEMA s1 TO nobody");
    own("GRANT ALL ON s1.t, s1.arrs TO vown");
    own("GRANT SELECT ON s1.other TO vown");
    let views = [
        ("w_simple", "SELECT id FROM s1.other"),
        ("w_nested", "SELECT id FROM s1.w_simple"),
        (
            "w_in",
            "SELECT id FROM s1.t WHERE id IN (SELECT id FROM s1.other LIMIT 3) LIMIT 5",
        ),
        (
            "w_join",
            "SELECT a.id FROM s1.t a JOIN s1.other b ON a.id = b.id LIMIT 5",
        ),
        (
            "w_lateral",
            "SELECT a.id FROM s1.t a, LATERAL (SELECT id FROM s1.other x WHERE x.id = a.id \
             ORDER BY id LIMIT 2) b LIMIT 5",
        ),
        (
            "w_cte",
            "WITH q AS (SELECT id FROM s1.other) SELECT id FROM q LIMIT 5",
        ),
        (
            "w_union",
            "(SELECT id FROM s1.t) UNION (SELECT id FROM s1.other)",
        ),
        (
            "w_filter",
            "SELECT count(*) FILTER (WHERE id IN (SELECT id FROM s1.other)) AS c FROM s1.t",
        ),
        (
            "w_series",
            "SELECT a.id FROM s1.arrs a, s1.other b, \
             LATERAL generate_series(1, array_upper(a.arr, 1)) AS s(r) LIMIT 5",
        ),
    ];
    for (name, body) in views {
        as_role(&core, "vown", &format!("CREATE VIEW s1.{name} AS {body}"));
        as_role(&core, "vown", &format!("GRANT ALL ON s1.{name} TO nobody"));
    }
    let expect = |mode: &str, want: &str, when: &str| {
        for (name, _) in views {
            let sql = format!("LOCK TABLE s1.{name} IN {mode} MODE");
            assert_eq!(lock_as(&core, "nobody", &sql), want, "{when}: {sql}");
        }
    };
    expect("ACCESS SHARE", "ok", "owner has SELECT");
    expect("ACCESS EXCLUSIVE", "42501", "owner has SELECT");
    own("GRANT UPDATE ON s1.other TO vown");
    expect("ACCESS EXCLUSIVE", "ok", "owner has UPDATE");

    let mut s = bound("t1", id("nobody"), false);
    let mut t = core.new_session_transaction();
    assert_eq!(tx(&core, "t1", &mut s, &mut t, "BEGIN"), "ok");
    own("REVOKE USAGE ON SCHEMA s1 FROM nobody");
    let got = tx(&core, "t1", &mut s, &mut t, "LOCK TABLE s1.w_simple");
    assert!(got.starts_with("42501"), "{got}");
    assert_eq!(other_writes(&core, &mut 9_000), "ok");
    drop(t);
    expect("ACCESS SHARE", "42501", "executor has no USAGE");
}

/// 明示 Tx の中で、拡張クエリ（Parse → Bind → Execute）として `role` の 1 文を流した SQLSTATE（成功は `ok`）。
fn lock_extended(core: &EngineCore, role: &str, sql: &str) -> String {
    let mut s = bound("t1", id(role), false);
    let mut t = core.new_session_transaction();
    assert_eq!(tx(core, "t1", &mut s, &mut t, "BEGIN"), "ok");
    let ctx = engine::policy::PolicyContext::new("t1").expect("ctx");
    let got = core
        .parse_sql_prepared_with_declared_in_session(&s, sql, &[])
        .and_then(|p| core.bind_prepared_in_session(&s, &p, &[]))
        .and_then(|p| core.execute_parsed_in_txn(&ctx, &mut s, &mut t, &p));
    assert_eq!(tx(core, "t1", &mut s, &mut t, "ROLLBACK"), "ok");
    got.map_or_else(|e| e.wire_code().to_string(), |_| "ok".to_string())
}

/// ビューの本文の表を、構文解析の結果から集める（簡易クエリ・拡張クエリ・そのビューを読むビュー）。
#[test]
fn every_relation_in_a_view_body_is_checked() {
    let (core, _g) = new_core("sql40-lock-body-relations");
    world(&core);
    let names = ["hidden", "\"lateral\""];
    for name in names {
        let table = format!("CREATE TABLE {name} (id BIGINT PRIMARY KEY, n BIGINT)");
        as_role(&core, "own", &table);
    }
    as_role(&core, "own", "GRANT ALL ON t, other TO vown");
    let lateral = "LATERAL (SELECT id FROM other x WHERE x.id = a.id ORDER BY id LIMIT 2) l";
    let join = "SELECT x.id FROM other x JOIN hidden y ON x.id = y.id";
    let filter = "count(*) FILTER (WHERE id IN";
    // (本文, 全部の表の権限があるときの応答)
    let bodies = [
        // 構文の語と同じ名前の表。
        (
            format!("SELECT a.id FROM \"lateral\" a, {lateral} LIMIT 5"),
            "ok",
        ),
        (
            "SELECT a.id FROM t a, LATERAL (SELECT id FROM \"lateral\" x WHERE x.id = a.id \
             ORDER BY id LIMIT 2) l LIMIT 5"
                .to_string(),
            "ok",
        ),
        (
            format!("SELECT a.id FROM t a JOIN \"lateral\" b ON a.id = b.id, {lateral} LIMIT 5"),
            "ok",
        ),
        (
            format!("SELECT a.id FROM t a, hidden b, {lateral} LIMIT 5"),
            "ok",
        ),
        // 集計の `FILTER` の副問い合わせ。
        (
            format!("SELECT {filter} (SELECT id FROM hidden)) FROM t"),
            "ok",
        ),
        (
            format!("SELECT n, {filter} (SELECT id FROM hidden)) AS c FROM t GROUP BY n"),
            "ok",
        ),
        (format!("SELECT {filter} ({join})) FROM t"), "42501"),
        (
            format!("SELECT {filter} (SELECT d.id FROM (SELECT id FROM hidden) d)) FROM t"),
            "42501",
        ),
        (
            format!("SELECT {filter} (SELECT id FROM hidden GROUP BY id)) FROM t"),
            "42501",
        ),
        (
            format!("SELECT {filter} (SELECT DISTINCT id FROM hidden)) FROM t"),
            "42501",
        ),
        // 副問い合わせの集計の `FILTER`（`FILTER` の内側と `WHERE` の内側）。
        (
            format!(
                "SELECT count(*) FILTER (WHERE id = (SELECT {filter} (SELECT id FROM hidden)) \
                 FROM other)) FROM t"
            ),
            "ok",
        ),
        (
            format!(
                "SELECT id FROM t WHERE n = (SELECT count(*) FROM other WHERE id = \
                 (SELECT {filter} (SELECT id FROM hidden)) FROM other)) LIMIT 5"
            ),
            "ok",
        ),
        (
            format!(
                "SELECT id FROM t WHERE n = (SELECT count(*) FROM other WHERE id = \
                 (SELECT {filter} ({join})) FROM other)) LIMIT 5"
            ),
            "42501",
        ),
        // 主クエリが読まない CTE。
        (
            "WITH q AS (SELECT id FROM hidden) SELECT id FROM t LIMIT 5".to_string(),
            "ok",
        ),
    ];
    for (i, (body, _)) in bodies.iter().enumerate() {
        for sql in [
            format!("CREATE VIEW b{i} AS {body}"),
            format!("CREATE VIEW nb{i} AS SELECT * FROM b{i}"),
            format!("GRANT ALL ON b{i}, nb{i} TO nobody"),
        ] {
            as_role(&core, "vown", &sql);
        }
    }
    let check = |granted: bool| {
        let mut bad = Vec::new();
        for (i, (body, with_all)) in bodies.iter().enumerate() {
            let want = if granted { *with_all } else { "42501" };
            for view in [format!("b{i}"), format!("nb{i}")] {
                let sql = format!("LOCK TABLE {view}");
                for (path, got) in [
                    ("simple", lock_as(&core, "nobody", &sql)),
                    ("extended", lock_extended(&core, "nobody", &sql)),
                ] {
                    if got != want {
                        bad.push(format!("[{path}] {view}: got {got}, want {want}: {body}"));
                    }
                }
            }
        }
        assert!(bad.is_empty(), "granted={granted}\n{}", bad.join("\n"));
    };
    check(false);
    for name in names {
        as_role(&core, "own", &format!("GRANT ALL ON {name} TO vown"));
    }
    check(true);
}

/// 所有者の記録が無いビュー（束縛の無い運用者が作った・ほかのテナントが作った）は、ビュー自身だけを判定する。ビューの
/// `UPDATE` が基底の表の権限を見ないのと同じ規則（PG には、この状態が無い）。
#[test]
fn views_without_an_owner_are_checked_by_themselves() {
    let (core, _g) = new_core("sql40-lock-ownerless");
    world(&core);
    let mut unbound = operator("t1");
    ok(
        &core,
        "t1",
        &mut unbound,
        "CREATE VIEW free AS SELECT id, n FROM t",
    );
    ok(
        &core,
        "t2",
        &mut operator("t2"),
        "CREATE VIEW foreign_made AS SELECT id, n FROM t",
    );
    for v in ["free", "foreign_made"] {
        let mut op = bound("t1", id("own"), true);
        ok(
            &core,
            "t1",
            &mut op,
            &format!("GRANT UPDATE ON {v} TO nobody"),
        );
        let lock = format!("LOCK TABLE {v}");
        assert_all(
            &core,
            &[("nobody", &lock, "ok"), ("r_update", &lock, "42501")],
        );
        let update = format!("UPDATE {v} SET n = 1");
        let got = code(&core, "t1", &mut bound("t1", id("nobody"), false), &update);
        assert_eq!(got, "ok", "{update}");
    }
}

/// 初期ロールが所有するビューの本文は、所有者へ `SET ROLE` した普通のロールの `LOCK` でも、カタログの初期ロールの権限で
/// 判定する（`REFRESH` と同じ）。表を直接書いた `LOCK` には初期ロールの権限を付けない。
#[test]
fn switching_to_a_bootstrap_owner_keeps_the_owner_check_of_its_views() {
    let (core, _g) = new_core("sql40-lock-bootstrap-owner");
    core.bootstrap_users_file(&[BootstrapUser {
        line: 1,
        username: "first".to_string(),
        tenant_id: "t1".to_string(),
        phc: "$argon2id$dummy".to_string(),
        scram_verifier: None,
        ddl_listed: false,
    }])
    .expect("bootstrap");
    let mut op = operator("t1");
    for sql in [
        "CREATE ROLE member",
        "CREATE ROLE listed",
        "CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT)",
        "CREATE VIEW fv AS SELECT id, n FROM t",
        "CREATE MATERIALIZED VIEW fm AS SELECT id FROM t",
        "CREATE VIEW lv AS SELECT id FROM t",
    ] {
        ok(&core, "t1", &mut op, sql);
    }
    let id_of = |name: &str| match core.resolve_users_file_role("t1", name) {
        Ok(UsersFileRoleBinding::Role(c)) => c.role_id,
        other => panic!("{name}: {other:?}"),
    };
    let (first, member) = (id_of("first"), id_of("member"));
    let mut owner = bound("t1", first, true);
    for sql in [
        "GRANT first TO member",
        "GRANT listed TO member",
        "ALTER VIEW lv OWNER TO listed",
        "ALTER VIEW fv OWNER TO first",
        "ALTER MATERIALIZED VIEW fm OWNER TO first",
    ] {
        ok(&core, "t1", &mut owner, sql);
    }
    let locked = |s: &mut SessionState, sql: &str, want: &str| {
        let mut t = core.new_session_transaction();
        assert_eq!(tx(&core, "t1", s, &mut t, "BEGIN"), "ok");
        let got = tx(&core, "t1", s, &mut t, sql);
        assert!(got.starts_with(want), "{sql}: got {got}, want {want}");
        assert_eq!(tx(&core, "t1", s, &mut t, "ROLLBACK"), "ok");
    };
    let mut s = bound("t1", member, false);
    ok(&core, "t1", &mut s, "SET ROLE first");
    locked(&mut s, "LOCK TABLE fv", "ok");
    locked(&mut s, "REFRESH MATERIALIZED VIEW fm", "ok");
    locked(&mut s, "LOCK TABLE t", "42501");
    locked(&mut s, "SELECT id FROM t", "42501");

    // 所有者の根拠が運用者権限だけなら、所有者へ切り替えても許可は増えない（本人のセッションだけが取れる）。
    ok(&core, "t1", &mut s, "RESET ROLE");
    ok(&core, "t1", &mut s, "SET ROLE listed");
    locked(&mut s, "LOCK TABLE lv", "42501");
    locked(
        &mut bound("t1", id_of("listed"), true),
        "LOCK TABLE lv",
        "ok",
    );
}

/// ロールに束縛しない主体・運用者は、今までどおり権限を判定しない。
#[test]
fn unbound_sessions_and_operators_are_not_restricted() {
    let (core, _g) = new_core("sql40-lock-unbound");
    world(&core);
    for mut s in [
        operator("t1"),
        bound("t1", id("nobody"), true),
        engine::sql::mode::SessionState::default(),
    ] {
        for (sql, want) in [("LOCK TABLE t, v", "ok"), ("LOCK TABLE nosuch", "42P01")] {
            let mut t = core.new_session_transaction();
            assert_eq!(tx(&core, "t1", &mut s, &mut t, "BEGIN"), "ok");
            let got = tx(&core, "t1", &mut s, &mut t, sql);
            assert!(got.starts_with(want), "{sql}: {got}");
            assert_eq!(tx(&core, "t1", &mut s, &mut t, "ROLLBACK"), "ok");
        }
    }
}

/// `SET ROLE` の間の運用者は、切り替え先のロールの権限で判定する（Issue #4676）。`RESET ROLE`・`ROLLBACK TO` で戻る。運用者が
/// 所有するビューの本文は、所有者本人の間だけ運用者の権限で通る。占有の前後の一致は `sql4676_set_role_writer_precheck.rs`。
#[test]
fn switched_operators_are_checked_as_the_target_role() {
    let (core, _g) = new_core("sql40-lock-set-role");
    world(&core);
    let op = || bound("t1", id("nobody"), true);
    for sql in [
        "GRANT r_select, r_update, colsel TO nobody WITH INHERIT FALSE",
        "CREATE VIEW op_view AS SELECT id FROM t",
        "GRANT ALL ON op_view TO r_update",
    ] {
        ok(&core, "t1", &mut op(), sql);
    }
    let cases = [
        ("r_select", "LOCK TABLE t", "42501"),
        ("r_select", "LOCK TABLE t IN ACCESS SHARE MODE", "ok"),
        ("r_select", "LOCK TABLE v IN ROW SHARE MODE", "42501"),
        ("r_update", "LOCK TABLE t, v", "ok"),
        ("r_update", "LOCK TABLE other", "42501"),
        ("r_update", "LOCK TABLE op_view", "42501"),
        ("colsel", "LOCK TABLE t IN ACCESS SHARE MODE", "42501"),
    ];
    for (role, sql, want) in cases {
        assert_eq!(lock_as(&core, role, sql), want, "direct {role} {sql}");
        let set = format!("SET ROLE {role}");
        for inside in [false, true] {
            let mut s = op();
            let mut t = core.new_session_transaction();
            let mut step = |sql: &str| tx(&core, "t1", &mut s, &mut t, sql);
            if !inside {
                assert_eq!(step(&set), "ok", "{set}");
            }
            assert_eq!(step("BEGIN"), "ok");
            assert_eq!(step("SAVEPOINT a"), "ok");
            if inside {
                assert_eq!(step(&set), "ok", "{set}");
            }
            let got = step(sql);
            assert!(got.starts_with(want), "inside={inside} {role} {sql}: {got}");
            assert_eq!(step("ROLLBACK TO a"), "ok");
            if !inside {
                assert_eq!(step("RESET ROLE"), "ok");
            }
            assert_eq!(step(sql), "ok", "inside={inside} back from {role}: {sql}");
            assert_eq!(step("ROLLBACK"), "ok");
        }
    }
}

/// 別テナントが占有している間も、拒否の応答（文言まで）は空いているときと同じで `55P03` にならない。失敗した Tx の中の
/// `25P02`・Tx の外の `25P01` は権限より先。
#[test]
fn denials_do_not_depend_on_the_writer_and_keep_their_order() {
    let (core, _g) = new_core("sql40-lock-busy");
    world(&core);
    let mut hs = operator("t2");
    let mut ht: SessionTransaction<'_> = core.new_session_transaction();
    for sql in [
        "LOCK TABLE t",
        "LOCK TABLE t IN ACCESS SHARE MODE NOWAIT",
        "LOCK TABLE v",
        "LOCK TABLE nosuch",
        "LOCK TABLE nosuch, t",
        "LOCK TABLE mv",
    ] {
        let in_tx = || {
            let mut s = bound("t1", id("nobody"), false);
            let mut t = core.new_session_transaction();
            assert_eq!(tx(&core, "t1", &mut s, &mut t, "BEGIN"), "ok");
            let got = tx(&core, "t1", &mut s, &mut t, sql);
            let again = tx(&core, "t1", &mut s, &mut t, "LOCK TABLE t");
            assert!(again.starts_with("25P02"), "{sql}: {again}");
            got
        };
        let free = in_tx();
        assert_ne!(free, "ok", "{sql}");
        assert_eq!(tx(&core, "t2", &mut hs, &mut ht, "BEGIN"), "ok");
        assert_eq!(
            tx(
                &core,
                "t2",
                &mut hs,
                &mut ht,
                "INSERT INTO o (id) VALUES (9000)"
            ),
            "ok"
        );
        assert_eq!(in_tx(), free, "{sql}");
        for got in [
            code(&core, "t1", &mut bound("t1", id("nobody"), false), sql),
            extended(&core, &mut bound("t1", id("nobody"), false), sql),
        ] {
            assert!(got.starts_with("25P01"), "{sql}: {got}");
        }
        assert_eq!(tx(&core, "t2", &mut hs, &mut ht, "ROLLBACK"), "ok");
    }
}

/// 占有をすでに持つ Tx でも同じ判定をする。DDL を積んだ Tx の `LOCK` はこれまでどおり `0A000` で、未確定の権限・所有者・
/// 表で判定する経路は無い。
// intentional: docs/design/explicit-transaction.md
#[test]
fn transactions_that_already_hold_the_writer_are_checked_too() {
    let (core, _g) = new_core("sql40-lock-same-tx");
    world(&core);
    as_role(&core, "own", "GRANT nobody TO own WITH INHERIT FALSE");
    let insert = "INSERT INTO t (id, n) VALUES (1, 1)";
    let fresh = "CREATE TABLE fresh (id BIGINT PRIMARY KEY)";
    let cases = [
        ("r_insert", false, insert, "LOCK TABLE t", "42501"),
        (
            "r_insert",
            false,
            insert,
            "LOCK TABLE t IN ROW EXCLUSIVE MODE",
            "ok",
        ),
        ("r_insert", false, insert, "LOCK TABLE nosuch", "42P01"),
        ("own", true, fresh, "LOCK TABLE fresh", "0A000"),
        (
            "own",
            false,
            "ALTER TABLE t OWNER TO nobody",
            "LOCK TABLE t",
            "0A000",
        ),
        (
            "own",
            false,
            "GRANT UPDATE ON t TO nobody",
            "LOCK TABLE t",
            "0A000",
        ),
    ];
    for (role, ddl, before, sql, want) in cases {
        let mut s = bound("t1", id(role), ddl);
        let mut t = core.new_session_transaction();
        assert_eq!(tx(&core, "t1", &mut s, &mut t, "BEGIN"), "ok");
        assert_eq!(tx(&core, "t1", &mut s, &mut t, before), "ok", "{before}");
        let got = tx(&core, "t1", &mut s, &mut t, sql);
        assert!(got.starts_with(want), "{before} {sql}: {got}");
        assert_eq!(tx(&core, "t1", &mut s, &mut t, "ROLLBACK"), "ok");
    }
}

/// `READ ONLY` の Tx は、権限・対象の有無によらず `25006`（PG は権限と名前の解決が先で、弱いモードは成功する）。
#[test]
fn read_only_transactions_reject_every_lock_first() {
    let (core, _g) = new_core("sql40-lock-read-only");
    world(&core);
    for role in ["nobody", "own"] {
        for sql in [
            "LOCK TABLE t",
            "LOCK TABLE v IN ACCESS SHARE MODE",
            "LOCK TABLE nosuch",
        ] {
            let mut s = bound("t1", id(role), false);
            let mut t = core.new_session_transaction();
            assert_eq!(tx(&core, "t1", &mut s, &mut t, "BEGIN READ ONLY"), "ok");
            let got = tx(&core, "t1", &mut s, &mut t, sql);
            assert!(got.starts_with("25006"), "{role} {sql}: {got}");
        }
    }
}
