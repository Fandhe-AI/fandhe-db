//! `REFRESH MATERIALIZED VIEW` を実行できる主体の結合テスト（SQL-40・RLS-12・TABLE-42 のポインタ。Issue #4665。設計記録:
//! `docs/design/role-privilege-model.md` の「matview の REFRESH」節）。
//!
//! 所有者の記録がある matview は、所有者（継承するメンバーを含む）・`MAINTAIN` の保持者・初期ロール（全権限）だけが
//! REFRESH でき、DDL 権限だけでは足りない。期待値は `postgres:17.11` の使い捨てコンテナでの照合結果。世界とヘルパは
//! `rls13_matview_refresh_owner_eval` と共有する（中身が誰の行になるかは同ファイルが受け持つ）。

use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::storage::Visibility;

use crate::rls13_matview_refresh_owner_eval::{
    bound, code, content, ctx, initial_role, new_core, ok, operator, tx, world, MEM, MNT, NOI, OTH,
    OWN, PLAIN,
};

const DENIED: &str = "42501: permission denied";
const REFRESH: &str = "REFRESH MATERIALIZED VIEW m_direct";
const FORMS: [&str; 3] = [
    "REFRESH MATERIALIZED VIEW m_direct",
    "REFRESH MATERIALIZED VIEW CONCURRENTLY m_direct",
    "REFRESH MATERIALIZED VIEW m_direct WITH NO DATA",
];

/// Issue #4665 の表の 4 行（所有者・`MAINTAIN` 保持者・どちらでもないロール・初期ロール）と、メンバー・
/// `INHERIT FALSE` のメンバー・PUBLIC への付与を、全形 × DDL 権限の有無 × autocommit・明示 Tx で判定する。
/// DDL 権限の有無は結果を変えない。
#[test]
fn only_owner_maintain_and_initial_roles_can_refresh() {
    for (who, id, initial, allowed) in [
        ("owner", OWN, false, true),
        ("maintain", MNT, false, true),
        ("member", MEM, false, true),
        ("member without inherit", NOI, false, false),
        ("other", OTH, false, false),
        ("plain", PLAIN, false, false),
        ("initial role", OTH, true, true),
    ] {
        for ddl in [false, true] {
            for sql in FORMS {
                let session = || {
                    if initial {
                        initial_role("t1", id, ddl)
                    } else {
                        bound("t1", id, ddl)
                    }
                };
                let want = if allowed { "ok" } else { DENIED };
                let after = match (allowed, sql.ends_with("NO DATA")) {
                    (true, true) => "55000",
                    _ => "1,2",
                };
                let label = format!("{who} ddl={ddl}: {sql}");

                let (core, _g) = new_core("rls12-refresh-authz", &["t1"]);
                world(&core, "t1");
                assert_eq!(code(&core, "t1", &mut session(), sql), want, "{label}");
                assert_eq!(content(&core, "t1", "m_direct"), after, "{label}");

                let (core, _g) = new_core("rls12-refresh-authz-tx", &["t1"]);
                world(&core, "t1");
                let mut s = session();
                let mut t = core.new_session_transaction();
                assert_eq!(tx(&core, "t1", &mut s, &mut t, "BEGIN"), "ok");
                assert_eq!(tx(&core, "t1", &mut s, &mut t, sql), want, "tx {label}");
                let end = if allowed { "COMMIT" } else { "ROLLBACK" };
                assert_eq!(tx(&core, "t1", &mut s, &mut t, end), "ok", "tx {label}");
                assert_eq!(content(&core, "t1", "m_direct"), after, "tx {label}");
            }
        }
    }
}

/// 権限の変更は次の文から効く（`MAINTAIN` の付与・取り消し、PUBLIC への付与、`OWNER TO`、メンバーシップの取り消し）。
/// 初期ロールの全権限は `SET ROLE` の間は効かない。
#[test]
fn privilege_changes_take_effect_for_the_next_statement() {
    let (core, _g) = new_core("rls12-refresh-changes", &[]);
    world(&core, "t1");
    let mut own = bound("t1", OWN, true);
    let try_as = |id: u64| code(&core, "t1", &mut bound("t1", id, false), REFRESH);
    assert_eq!(try_as(PLAIN), DENIED);
    ok(&core, "t1", &mut own, "GRANT MAINTAIN ON m_direct TO plain");
    assert_eq!(try_as(PLAIN), "ok");
    ok(
        &core,
        "t1",
        &mut own,
        "REVOKE MAINTAIN ON m_direct FROM plain",
    );
    assert_eq!(try_as(PLAIN), DENIED);
    ok(
        &core,
        "t1",
        &mut own,
        "GRANT MAINTAIN ON m_direct TO PUBLIC",
    );
    assert_eq!(try_as(PLAIN), "ok");
    ok(
        &core,
        "t1",
        &mut own,
        "REVOKE MAINTAIN ON m_direct FROM PUBLIC",
    );
    assert_eq!(try_as(MEM), "ok");
    ok(&core, "t1", &mut own, "REVOKE own FROM mem");
    assert_eq!(try_as(MEM), DENIED);
    // `SELECT` だけでは足りない。
    ok(&core, "t1", &mut own, "GRANT SELECT ON m_direct TO plain");
    assert_eq!(try_as(PLAIN), DENIED);
    ok(
        &core,
        "t1",
        &mut own,
        "ALTER MATERIALIZED VIEW m_direct OWNER TO oth",
    );
    assert_eq!(try_as(OWN), DENIED);
    assert_eq!(try_as(OTH), "ok");
    assert_eq!(content(&core, "t1", "m_direct"), "2,3,4");

    ok(&core, "t1", &mut own, "GRANT plain TO noi");
    let mut s = initial_role("t1", NOI, false);
    ok(&core, "t1", &mut s, REFRESH);
    ok(&core, "t1", &mut s, "SET ROLE plain");
    assert_eq!(code(&core, "t1", &mut s, REFRESH), DENIED);
    ok(&core, "t1", &mut s, "RESET ROLE");
    ok(&core, "t1", &mut s, REFRESH);
}

/// 所有者の記録が無い matview（未束縛の運用者が作ったもの）と、未束縛のセッションは従来どおり DDL 権限で決まる。
/// `MAINTAIN` の保持・初期ロールの全権限は、所有者の記録の代わりにならない。
#[test]
fn matviews_without_an_owner_record_keep_the_ddl_gate() {
    let (core, _g) = new_core("rls12-refresh-ownerless", &[]);
    let mut op = operator("t1");
    for sql in [
        "CREATE ROLE a",
        "CREATE TABLE docs (id BIGINT PRIMARY KEY)",
        "INSERT INTO docs (id) VALUES (1), (2)",
        "CREATE MATERIALIZED VIEW m_direct AS SELECT id FROM docs",
        "INSERT INTO docs (id) VALUES (3)",
    ] {
        ok(&core, "t1", &mut op, sql);
    }
    let mut unbound = SessionState::default();
    assert!(unbound.bind_resolution_tenant("t1"));
    assert_eq!(code(&core, "t1", &mut unbound, REFRESH), DENIED);
    assert_eq!(
        code(&core, "t1", &mut bound("t1", 1, false), REFRESH),
        DENIED
    );
    assert_eq!(
        code(&core, "t1", &mut initial_role("t1", 1, false), REFRESH),
        DENIED
    );
    assert_eq!(content(&core, "t1", "m_direct"), "1,2");
    ok(&core, "t1", &mut bound("t1", 1, true), REFRESH);
    assert_eq!(content(&core, "t1", "m_direct"), "1,2,3");
    ok(&core, "t1", &mut op, REFRESH);
}

/// DDL 権限の無い主体へは、不在・種別違い・権限なし・他テナントの SCHEMA をすべて同じ応答で返す（存在オラクルにしない。
/// PostgreSQL は不在を `42P01` で返す意図的な差）。DDL 権限のある主体は従来どおり `42P01`・`42809`。
// intentional: docs/design/role-privilege-model.md
#[test]
fn denial_does_not_reveal_whether_the_target_exists() {
    let (core, _g) = new_core("rls12-refresh-oracle", &[]);
    world(&core, "t1");
    let mut own = bound("t1", OWN, true);
    for sql in [
        "CREATE SCHEMA s1",
        "CREATE TABLE s1.src (id BIGINT PRIMARY KEY)",
        "INSERT INTO s1.src (id) VALUES (1), (2)",
        "CREATE MATERIALIZED VIEW s1.mine AS SELECT id FROM s1.src",
        "GRANT USAGE ON SCHEMA s1 TO PUBLIC",
        "CREATE TABLE plain_owned (id BIGINT PRIMARY KEY)",
        "ALTER TABLE plain_owned OWNER TO plain",
    ] {
        ok(&core, "t1", &mut own, sql);
    }
    let mut other = operator("t2");
    for sql in [
        "CREATE SCHEMA s2",
        "CREATE TABLE s2.src (id BIGINT PRIMARY KEY)",
        "CREATE MATERIALIZED VIEW s2.mine AS SELECT id FROM s2.src",
    ] {
        ok(&core, "t2", &mut other, sql);
    }
    let targets = [
        "m_direct",
        "nosuch",
        "docs",
        "v",
        "m_direct_u",
        "plain_owned",
        "s1.mine",
        "s1.nosuch",
        "s2.mine",
        "nosuch.mine",
    ];
    for path in [
        None,
        Some(vec!["s1"]),
        Some(vec!["nosuch"]),
        Some(vec!["s1", "public"]),
    ] {
        let mut s = bound("t1", PLAIN, false);
        if let Some(p) = &path {
            ok(
                &core,
                "t1",
                &mut s,
                &format!("SET search_path TO {}", p.join(", ")),
            );
        }
        for target in targets.iter().chain(&["mine"]) {
            for tail in ["", " WITH NO DATA"] {
                let sql = format!("REFRESH MATERIALIZED VIEW {target}{tail}");
                assert_eq!(code(&core, "t1", &mut s, &sql), DENIED, "{path:?} {sql}");
                let e = core
                    .parse_sql_prepared_with_declared_in_session(&s, &sql, &[])
                    .and_then(|p| core.bind_prepared_in_session(&s, &p, &[]))
                    .and_then(|p| core.execute_parsed_in_session(&ctx("t1"), &mut s, &p))
                    .expect_err(&sql);
                assert_eq!(
                    format!("{}: {e}", e.wire_code()),
                    DENIED,
                    "extended {path:?} {sql}"
                );
                let mut t = core.new_session_transaction();
                assert_eq!(tx(&core, "t1", &mut s, &mut t, "BEGIN"), "ok");
                assert_eq!(
                    tx(&core, "t1", &mut s, &mut t, &sql),
                    DENIED,
                    "tx {path:?} {sql}"
                );
                assert_eq!(tx(&core, "t1", &mut s, &mut t, "ROLLBACK"), "ok");
            }
        }
    }
    for (target, want) in [("nosuch", "42P01"), ("docs", "42809")] {
        let got = code(
            &core,
            "t1",
            &mut own,
            &format!("REFRESH MATERIALIZED VIEW {target}"),
        );
        assert!(got.starts_with(want), "{target}: {got}");
    }
    // ほかのテナントの SCHEMA は、DDL 権限のある主体（所有者・初期ロール・未束縛の運用者）にも、中の matview の有無に
    // よらず、どこにも無い SCHEMA と同じ応答になる（名前の部分だけが違う）。
    for mut s in [
        bound("t1", OWN, true),
        initial_role("t1", OTH, true),
        operator("t1"),
    ] {
        for tail in ["", " WITH NO DATA"] {
            let mut answer = |schema: &str, rel: &str| {
                let sql = format!("REFRESH MATERIALIZED VIEW {schema}.{rel}{tail}");
                code(&core, "t1", &mut s, &sql).replace(schema, "<schema>")
            };
            let missing = answer("nosuch", "mine");
            assert!(!missing.starts_with("ok"), "{missing}");
            assert_eq!(answer("s2", "mine"), missing);
            assert_eq!(answer("s2", "absent"), missing);
        }
    }
}

/// DDL 権限の無い所有者も、`search_path` で SCHEMA 配下の matview を未修飾名で REFRESH できる（拡張クエリも同じ）。
#[test]
fn owner_without_ddl_resolves_names_through_search_path() {
    let (core, _g) = new_core("rls12-refresh-path", &[]);
    world(&core, "t1");
    let mut own = bound("t1", OWN, true);
    for sql in [
        "CREATE SCHEMA s1",
        "CREATE TABLE s1.src (id BIGINT PRIMARY KEY)",
        "INSERT INTO s1.src (id) VALUES (1), (2)",
        "CREATE MATERIALIZED VIEW s1.mine AS SELECT id FROM s1.src",
        "INSERT INTO s1.src (id) VALUES (0)",
    ] {
        ok(&core, "t1", &mut own, sql);
    }
    assert_eq!(content(&core, "t1", "s1.mine"), "1,2");
    let mut s = bound("t1", OWN, false);
    ok(&core, "t1", &mut s, "SET search_path TO s1");
    ok(&core, "t1", &mut s, "REFRESH MATERIALIZED VIEW mine");
    assert_eq!(content(&core, "t1", "s1.mine"), "0,1,2");
    let p = core
        .parse_sql_prepared_with_declared_in_session(&s, "REFRESH MATERIALIZED VIEW mine", &[])
        .expect("parse");
    let b = core.bind_prepared_in_session(&s, &p, &[]).expect("bind");
    core.execute_parsed_in_session(&ctx("t1"), &mut s, &b)
        .expect("execute");
}

/// 拡張クエリは実行の時点で判定する（Parse・Bind の後の `REVOKE` が効く）。
#[test]
fn prepared_refresh_is_rechecked_at_execute() {
    let (core, _g) = new_core("rls12-refresh-ext", &[]);
    world(&core, "t1");
    let mut s = bound("t1", MNT, false);
    let p = core
        .parse_sql_prepared_with_declared_in_session(&s, REFRESH, &[])
        .expect("parse");
    let b = core.bind_prepared_in_session(&s, &p, &[]).expect("bind");
    core.execute_parsed_in_session(&ctx("t1"), &mut s, &b)
        .expect("execute");
    ok(
        &core,
        "t1",
        &mut bound("t1", OWN, true),
        "REVOKE MAINTAIN ON m_direct FROM mnt",
    );
    let e = core
        .execute_parsed_in_session(&ctx("t1"), &mut s, &b)
        .expect_err("revoked");
    assert_eq!(format!("{}: {e}", e.wire_code()), DENIED);
}

/// ほかのテナントと共有する matview: DDL 権限の無い所有者の `WITH NO DATA` は `42501`（全テナントの中身を読めなくするため。
/// PostgreSQL より厳しい差）、`WITH DATA` は自テナントの中身だけを入れ替える。明示 Tx は従来の包含の認可で拒否する。
/// 所有者の記録の無いテナントのロールは DDL 権限で決まる。
// intentional: docs/design/role-privilege-model.md
#[test]
fn shared_matviews_are_not_emptied_for_other_tenants() {
    let (core, _g) = new_core("rls12-refresh-shared", &["t1", "t2"]);
    world(&core, "t1");
    let mut op2 = operator("t2");
    ok(&core, "t2", &mut op2, "CREATE ROLE r2");
    ok(&core, "t2", &mut op2, "REFRESH MATERIALIZED VIEW m_direct");
    assert_eq!(content(&core, "t2", "m_direct"), "");
    let no_data = "REFRESH MATERIALIZED VIEW m_direct WITH NO DATA";
    let mut own = bound("t1", OWN, false);
    assert_eq!(code(&core, "t1", &mut own, no_data), DENIED);
    assert_eq!(content(&core, "t1", "m_direct"), "1,2");
    assert_eq!(content(&core, "t2", "m_direct"), "");
    ok(&core, "t1", &mut own, REFRESH);
    let mut t = core.new_session_transaction();
    assert_eq!(tx(&core, "t1", &mut own, &mut t, "BEGIN"), "ok");
    assert_eq!(tx(&core, "t1", &mut own, &mut t, REFRESH), DENIED);
    assert_eq!(tx(&core, "t1", &mut own, &mut t, "ROLLBACK"), "ok");
    let r2 = 7;
    assert_eq!(
        code(&core, "t2", &mut bound("t2", r2, false), REFRESH),
        DENIED
    );
    ok(&core, "t2", &mut bound("t2", r2, true), REFRESH);
    ok(&core, "t1", &mut bound("t1", OWN, true), no_data);
}

/// 未束縛のセッションが REFRESH できるのは DDL 権限を持つ運用者だけで、PL/pgSQL・`DO`・トリガの中からは誰も実行できない。
// intentional: docs/design/explicit-transaction.md
#[test]
fn unbound_refresh_is_limited_to_operators_and_plain_statements() {
    let (core, _g) = new_core("rls12-refresh-unbound", &[]);
    world(&core, "t1");
    let mut unbound = SessionState::default();
    assert!(unbound.bind_resolution_tenant("t1"));
    for sql in FORMS {
        assert_eq!(code(&core, "t1", &mut unbound, sql), DENIED, "{sql}");
    }
    let body = "BEGIN REFRESH MATERIALIZED VIEW m_direct; RETURN NULL; END";
    for (who, mut s) in [
        ("unbound", operator("t1")),
        ("owner", bound("t1", OWN, true)),
        ("initial", initial_role("t1", OTH, true)),
    ] {
        for sql in [
            "DO $$ BEGIN REFRESH MATERIALIZED VIEW m_direct; END $$".to_string(),
            format!("CREATE FUNCTION tf_{who}() RETURNS trigger LANGUAGE plpgsql AS $$ {body} $$"),
            format!(
                "CREATE FUNCTION td_{who}() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER \
                 AS $$ {body} $$"
            ),
        ] {
            let got = code(&core, "t1", &mut s, &sql);
            assert!(got.starts_with("0A000"), "{who}: {sql}: {got}");
        }
    }
    assert_eq!(content(&core, "t1", "m_direct"), "1,2");
}

/// 所有者の `SELECT` の検査を省く復元専用の入口は、wire-server では `dump-restore` だけが呼ぶ（SQL の実行経路・認証・
/// HTTP から呼ぶ箇所が増えたら失敗する）。engine の中で省略の印を立てるのもその入口だけ。
#[test]
fn the_restore_entry_is_called_only_by_dump_restore() {
    fn scan(dir: &std::path::Path, needle: &str, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).expect("read dir") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                scan(&path, needle, out);
            } else if path.extension().is_some_and(|e| e == "rs")
                && std::fs::read_to_string(&path)
                    .expect("read source")
                    .contains(needle)
            {
                out.push(
                    path.file_name()
                        .expect("file name")
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
    }
    let engine = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let find = |root: std::path::PathBuf, needle: &str| {
        let mut out = Vec::new();
        scan(&root, needle, &mut out);
        out
    };
    assert_eq!(
        find(
            engine.join("../wire-server/src"),
            "restore_refresh_materialized_view("
        ),
        ["dump_restore.rs"]
    );
    assert_eq!(
        find(engine.join("src"), "for_restore = true"),
        ["matview_subject.rs"]
    );
    assert_eq!(find(engine.join("src"), "for_restore: true"), [""; 0]);
}

/// 明示 Tx の DDL 権限の無い所有者の REFRESH は、`ROLLBACK TO`・`ROLLBACK` で中身が戻り、拒否された文の後も
/// セーブポイントから続けられる。
#[test]
fn owner_refresh_in_a_transaction_can_be_rolled_back() {
    let (core, _g) = new_core("rls12-refresh-savepoint", &["t1"]);
    world(&core, "t1");
    let mut own = bound("t1", OWN, false);
    let mut t = core.new_session_transaction();
    for sql in [
        "BEGIN",
        "SAVEPOINT a",
        "REFRESH MATERIALIZED VIEW m_direct WITH NO DATA",
        "ROLLBACK TO a",
    ] {
        assert_eq!(tx(&core, "t1", &mut own, &mut t, sql), "ok", "{sql}");
    }
    assert_eq!(
        tx(
            &core,
            "t1",
            &mut own,
            &mut t,
            "REFRESH MATERIALIZED VIEW nosuch"
        ),
        DENIED
    );
    for sql in ["ROLLBACK TO a", REFRESH, "COMMIT"] {
        assert_eq!(tx(&core, "t1", &mut own, &mut t, sql), "ok", "{sql}");
    }
    assert_eq!(content(&core, "t1", "m_direct"), "1,2");
    for sql in [
        "BEGIN",
        "REFRESH MATERIALIZED VIEW m_direct WITH NO DATA",
        "ROLLBACK",
    ] {
        assert_eq!(tx(&core, "t1", &mut own, &mut t, sql), "ok", "{sql}");
    }
    assert_eq!(content(&core, "t1", "m_direct"), "1,2");
}

/// 拒否される REFRESH は書き込みの占有を取らない。明示 Tx・SAVEPOINT の中で拒否され、Tx を開いたままでも、別テナントの
/// 書き込みは待たない（同じスレッドから試すので、占有が残っていれば待たずに `55P03` になる）。
#[test]
fn denied_refresh_does_not_hold_the_writer() {
    let (core, _g) = new_core("rls12-refresh-writer", &[]);
    world(&core, "t1");
    let mut own = bound("t1", OWN, true);
    for sql in [
        "CREATE SCHEMA su",
        "CREATE TABLE su.src (id BIGINT PRIMARY KEY)",
        "CREATE MATERIALIZED VIEW su.mine AS SELECT id FROM su.src",
        "GRANT USAGE ON SCHEMA su TO PUBLIC",
    ] {
        ok(&core, "t1", &mut own, sql);
    }
    let mut other = operator("t2");
    ok(
        &core,
        "t2",
        &mut other,
        "CREATE TABLE o (id BIGINT PRIMARY KEY)",
    );
    let mut next = 0;
    for (ddl, target) in [
        (false, "m_direct"),
        (false, "nosuch"),
        (false, "su.nosuch"),
        (false, "su.mine"),
        (true, "m_direct"),
    ] {
        for tail in ["", " WITH NO DATA"] {
            let sql = format!("REFRESH MATERIALIZED VIEW {target}{tail}");
            let mut s = bound("t1", PLAIN, ddl);
            let mut t = core.new_session_transaction();
            let mut write = |when: &str| {
                next += 1;
                let insert = format!("INSERT INTO o (id) VALUES ({next})");
                assert_eq!(
                    code(&core, "t2", &mut operator("t2"), &insert),
                    "ok",
                    "{when} {sql}"
                );
            };
            assert_eq!(tx(&core, "t1", &mut s, &mut t, "BEGIN"), "ok");
            assert_eq!(tx(&core, "t1", &mut s, &mut t, "SAVEPOINT a"), "ok");
            assert_eq!(tx(&core, "t1", &mut s, &mut t, &sql), DENIED, "{sql}");
            write("after the denial of");
            assert_eq!(tx(&core, "t1", &mut s, &mut t, "ROLLBACK TO a"), "ok");
            write("after ROLLBACK TO of");
            assert_eq!(tx(&core, "t1", &mut s, &mut t, "ROLLBACK"), "ok");
        }
    }
}

/// ほかの書き込みの最中でも、権限の無い主体への応答は `42501` のまま（`55P03` との差で書き込み中かどうかを示さない）。
/// 権限のある主体は占有を待つ。
#[test]
fn denied_refresh_is_42501_while_another_write_is_open() {
    let (core, _g) = new_core("rls12-refresh-busy", &["t1"]);
    world(&core, "t1");
    let mut other = operator("t2");
    ok(
        &core,
        "t2",
        &mut other,
        "CREATE TABLE o (id BIGINT PRIMARY KEY)",
    );
    let mut writer = core.new_session_transaction();
    for sql in ["BEGIN", "INSERT INTO o (id) VALUES (1)"] {
        assert_eq!(tx(&core, "t2", &mut other, &mut writer, sql), "ok", "{sql}");
    }
    for ddl in [false, true] {
        let mut s = bound("t1", PLAIN, ddl);
        for sql in FORMS {
            assert_eq!(code(&core, "t1", &mut s, sql), DENIED, "ddl={ddl}: {sql}");
            let mut t = core.new_session_transaction();
            assert_eq!(tx(&core, "t1", &mut s, &mut t, "BEGIN"), "ok");
            assert_eq!(tx(&core, "t1", &mut s, &mut t, sql), DENIED, "tx {sql}");
            assert_eq!(tx(&core, "t1", &mut s, &mut t, "ROLLBACK"), "ok");
        }
    }
    let got = code(&core, "t1", &mut bound("t1", MNT, false), REFRESH);
    assert!(got.starts_with("55P03"), "{got}");
    assert_eq!(tx(&core, "t2", &mut other, &mut writer, "ROLLBACK"), "ok");
    ok(&core, "t1", &mut bound("t1", MNT, false), REFRESH);
}

/// 同じ Tx の先の文と矛盾しない。`SET ROLE` は次の REFRESH から効き、書き込みの後（占有を持つ Tx）でも同じ判定になる。
#[test]
fn refresh_in_a_transaction_follows_set_role_and_earlier_writes() {
    let (core, _g) = new_core("rls12-refresh-set-role", &[]);
    world(&core, "t1");
    ok(
        &core,
        "t1",
        &mut bound("t1", OWN, true),
        "GRANT INSERT ON docs TO PUBLIC",
    );
    ok(
        &core,
        "t1",
        &mut bound("t1", OWN, true),
        "CREATE POLICY p_ins ON docs FOR INSERT TO PUBLIC WITH CHECK (true)",
    );
    for write_first in [false, true] {
        // `noi` は INHERIT FALSE のメンバーなので、`SET ROLE own` の間だけ REFRESH できる。
        let mut s = bound("t1", NOI, false);
        let mut t = core.new_session_transaction();
        let mut run = |sql: &str| tx(&core, "t1", &mut s, &mut t, sql);
        assert_eq!(run("BEGIN"), "ok");
        if write_first {
            assert_eq!(run("INSERT INTO docs (id, v) VALUES (0, 'z')"), "ok");
        }
        assert_eq!(run("SAVEPOINT a"), "ok");
        assert_eq!(run(REFRESH), DENIED, "write_first={write_first}");
        for sql in ["ROLLBACK TO a", "SET ROLE own", REFRESH, "COMMIT"] {
            assert_eq!(run(sql), "ok", "write_first={write_first}: {sql}");
        }
        let want = if write_first { "0,1,2" } else { "1,2" };
        assert_eq!(content(&core, "t1", "m_direct"), want);
    }
}

/// 実体化の文脈を注入しない構成（埋め込み利用）では、共有かどうかを判定できないので、DDL 権限の無い所有者・`MAINTAIN` の
/// 保持者の `WITH NO DATA` を拒否する。`WITH DATA` と DDL 権限のある所有者は通る。
// intentional: docs/design/role-privilege-model.md
#[test]
fn no_data_without_injected_contexts_requires_ddl() {
    let (core, _g) = new_core("rls12-refresh-uninjected", &[]);
    world(&core, "t1");
    let no_data = "REFRESH MATERIALIZED VIEW m_direct WITH NO DATA";
    ok(&core, "t2", &mut operator("t2"), REFRESH);
    for id in [OWN, MNT] {
        let mut s = bound("t1", id, false);
        assert_eq!(code(&core, "t1", &mut s, no_data), DENIED);
        let mut t = core.new_session_transaction();
        assert_eq!(tx(&core, "t1", &mut s, &mut t, "BEGIN"), "ok");
        assert_eq!(tx(&core, "t1", &mut s, &mut t, no_data), DENIED);
        assert_eq!(tx(&core, "t1", &mut s, &mut t, "ROLLBACK"), "ok");
        ok(&core, "t1", &mut s, REFRESH);
    }
    assert_eq!(content(&core, "t2", "m_direct"), "");
    ok(&core, "t1", &mut bound("t1", OWN, true), no_data);
}

/// 注入なしの構成の拒否は SCHEMA 配下の matview にも掛かる（Issue #4666）。可視性を `Public` に絞った文脈からの
/// `WITH NO DATA` は、同じテナントの広い文脈の中身も読めなくするため、DDL 権限の無い所有者には許さない。
// intentional: docs/design/role-privilege-model.md
#[test]
fn no_data_in_a_schema_without_injected_contexts_requires_ddl() {
    let (core, _g) = new_core("rls12-refresh-uninjected-schema", &[]);
    world(&core, "t1");
    let mut own = bound("t1", OWN, true);
    for sql in [
        "CREATE SCHEMA s1",
        "CREATE TABLE s1.src (id BIGINT PRIMARY KEY)",
        "INSERT INTO s1.src (id) VALUES (1), (2)",
        "CREATE MATERIALIZED VIEW s1.mine AS SELECT id FROM s1.src",
    ] {
        ok(&core, "t1", &mut own, sql);
    }
    let narrow = PolicyContext::with_visibilities("t1", [Visibility::Public]).expect("ctx");
    let no_data = "REFRESH MATERIALIZED VIEW s1.mine WITH NO DATA";
    for c in [&narrow, &ctx("t1")] {
        let e = core
            .execute_sql_in_session(c, &mut bound("t1", OWN, false), no_data)
            .expect_err("denied");
        assert_eq!(format!("{}: {e}", e.wire_code()), DENIED);
    }
    assert_eq!(content(&core, "t1", "s1.mine"), "1,2");
    ok(
        &core,
        "t1",
        &mut bound("t1", OWN, false),
        "REFRESH MATERIALIZED VIEW s1.mine",
    );
    ok(&core, "t1", &mut own, no_data);
}
