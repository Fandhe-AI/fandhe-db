//! `--users` で起動したサーバーが作った DB の論理ダンプの往復と、ロール・権限の復元指示の改ざん拒否の外形
//! 検証（Issue #3096・RECOVER-16 ポインタ。設計は `docs/design/logical-dump.md` の第 14 節）。
//! バイナリを子プロセスとして起動し、終了コード・出力ファイルの権限・復元後に同じ users ファイルで
//! 起動したサーバーの認証と権限を確かめる。サーバーはポート 0 と一意な一時ディレクトリで起動する。

use crate::backup_cli::ChildGuard;
use crate::common;
use crate::dump_cli::{
    assert_no_temp_leftovers, assert_redump_matches, assert_restore_rejected, code, dir_of,
    dump_args, header, read_text, run, s, stderr, write_dump_with,
};

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use wire_server::dump_file::StmtKind;
use wire_server::dump_opt::{DumpParts, DumpScope};

/// `hash-password` で `pw` の PHC を作り、与えた (利用者, テナント) の行から users ファイルを書く。
/// 書いた PHC を返す（出力に漏れないことの確認に使う）。
pub(crate) fn write_store(path: &str, rows: &[(&str, &str)]) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_wire-server"))
        .arg("hash-password")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn hash-password");
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(b"pw\n")
        .expect("write password");
    let output = child.wait_with_output().expect("wait hash-password");
    assert!(output.status.success(), "hash-password must succeed");
    let phc = String::from_utf8(output.stdout).expect("utf-8 phc");
    let phc = phc.trim().to_string();
    let body: String = rows
        .iter()
        .map(|(u, t)| format!("{u}:{t}:{phc}\n"))
        .collect();
    std::fs::write(path, body).expect("write user store");
    phc
}

pub(crate) fn spawn_server(users: &str, db: &str) -> (ChildGuard, std::net::SocketAddr) {
    let mut g = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_wire-server"))
            .args(["--users", users, "--db", db, "--bind", "127.0.0.1:0"])
            .args(["--ddl-allowed-users", "alice"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn wire-server"),
    );
    let (addr, _) = common::wait_for_listening_addr_and_lines(&mut g.0, Duration::from_secs(10));
    (g, addr)
}

/// 文を実行し、成功なら `Ok(行数)`、失敗なら `Err(SQLSTATE)` を返す。
fn try_exec(stream: &mut std::net::TcpStream, sql: &str) -> Result<usize, String> {
    common::send_simple_query(stream, sql);
    let mut rows = 0usize;
    let mut failed: Option<String> = None;
    loop {
        let (ty, body) = common::read_message(stream);
        match ty {
            b'D' => rows += 1,
            b'E' => {
                let mut state = String::new();
                for field in body.split(|b| *b == 0) {
                    if let Some((b'C', rest)) = field.split_first() {
                        state = String::from_utf8_lossy(rest).into_owned();
                    }
                }
                failed = Some(state);
            }
            b'Z' => return failed.map_or(Ok(rows), Err),
            _ => {}
        }
    }
}

pub(crate) fn exec_ok(stream: &mut std::net::TcpStream, sql: &str) {
    if let Err(state) = try_exec(stream, sql) {
        panic!("{sql} failed with sqlstate {state}");
    }
}

/// 各ロールの権限の観測結果（元の DB と復元先で同じになることを確かめる）。
fn probe(addr: std::net::SocketAddr) -> Vec<Result<usize, String>> {
    let mut out = Vec::new();
    for (user, sqls) in [
        ("alice", &["SELECT id FROM tab", "SELECT f(1)"][..]),
        (
            "carol",
            &[
                "SELECT id FROM tab",
                "DELETE FROM tab WHERE id = 99",
                "SELECT f(1)",
                "CREATE TABLE carol_t (id BIGINT PRIMARY KEY)",
            ][..],
        ),
    ] {
        let mut c = common::authenticate_to_ready_for_query(addr, user, "pw");
        for sql in sqls {
            out.push(try_exec(&mut c, sql));
        }
    }
    out
}

/// `--users` で起動したサーバーが作った DB（alice・carol=tenant-a、dave=tenant-b）を
/// `dump` → `dump-restore` で往復し、同じ users ファイルで復元先を起動しても認証・権限が元と同じ。
#[test]
fn users_file_database_round_trips_with_roles_and_privileges() {
    let fx = common::TempFixtureDir::new("dump-users-rt");
    let users = fx.users_path_str();
    let db = fx.db_path_str();
    let dir = dir_of(&db);
    let phc = write_store(
        &users,
        &[
            ("alice", "tenant-a"),
            ("carol", "tenant-a"),
            ("dave", "tenant-b"),
        ],
    );
    let before;
    {
        let (g, addr) = spawn_server(&users, &db);
        let mut a = common::authenticate_to_ready_for_query(addr, "alice", "pw");
        for sql in [
            "CREATE TABLE tab (id BIGINT PRIMARY KEY, v TEXT)",
            "INSERT INTO tab (id, v) VALUES (1, 'one'), (2, 'two')",
            "CREATE FUNCTION f(x INTEGER) RETURNS INTEGER LANGUAGE sql AS $q$ SELECT x $q$",
            "GRANT SELECT ON tab TO carol",
            "REVOKE EXECUTE ON FUNCTION f FROM PUBLIC",
            "ALTER DEFAULT PRIVILEGES REVOKE EXECUTE ON FUNCTIONS FROM PUBLIC",
            "CREATE ROLE helper NOLOGIN",
            "GRANT helper TO carol",
        ] {
            exec_ok(&mut a, sql);
        }
        drop(a);
        before = probe(addr);
        // 他テナントにも別の状態を作る（ダンプに混ざらないこと）。dave は DDL 権限が無いので失敗してよい。
        let mut d = common::authenticate_to_ready_for_query(addr, "dave", "pw");
        let _ = try_exec(&mut d, "CREATE ROLE secret_b NOLOGIN");
        drop(d);
        drop(g);
    }

    let out = s(&dir.join("a.sql")).to_string();
    let o = run(&dump_args(&db, &out, &["--tenant", "tenant-a"]));
    assert_eq!(code(&o), Some(0), "stderr: {}", stderr(&o));
    assert_eq!(
        std::fs::metadata(&out).expect("meta").permissions().mode() & 0o777,
        0o600
    );
    let text = read_text(&out);
    assert!(text.contains("RESTORE BOOTSTRAP MARKER"));
    assert!(text.contains("RESTORE ROLE \"alice\" LEGACY PASSWORD"));
    assert!(text.contains("RESTORE ROLE \"alice\" BOOTSTRAP PRIVILEGES"));
    for leaked in ["dave", "tenant-b", "secret_b"] {
        assert!(!text.contains(leaked), "dump leaked {leaked:?}");
    }
    // 標準出力・標準エラーにパスワード検証子は出ない。
    assert!(!String::from_utf8_lossy(&o.stdout).contains(&phc));
    assert!(!stderr(&o).contains(&phc));

    let restored = s(&dir.join("restored.redb")).to_string();
    let o = run(&["dump-restore", "--from", &out, "--db", &restored]);
    assert_eq!(code(&o), Some(0), "stderr: {}", stderr(&o));
    assert!(!String::from_utf8_lossy(&o.stdout).contains(&phc));
    assert!(!stderr(&o).contains(&phc));
    assert_no_temp_leftovers(&dir);
    // サーバーを起動する前に再ダンプを取る（起動するとブートストラップの結果で状態が変わりうる）。
    let again = s(&dir.join("again.sql")).to_string();
    let o = run(&dump_args(&restored, &again, &["--tenant", "tenant-a"]));
    assert_eq!(code(&o), Some(0), "stderr: {}", stderr(&o));
    // 復元の完了時に復元の世代番号が進む（#2451）ので、ヘッダの `restore-generation` 行だけは比較から除く。
    let without_generation = |t: &str| -> String {
        t.lines()
            .filter(|l| !l.starts_with("-- restore-generation: "))
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert_eq!(
        without_generation(&read_text(&again)),
        without_generation(&text),
        "re-dump must match the original"
    );

    // 同じ users ファイルで復元先を起動する。ブートストラップは再投入せず、認証と権限が元と同じ。
    let (g, addr) = spawn_server(&users, &restored);
    let after = probe(addr);
    assert_eq!(before, after, "privileges must match the original database");
    // 観測が空振りでないこと（alice も carol も `tab` を読める）。状態そのものの一致は再ダンプの一致が担う。
    assert_eq!(after[0], Ok(2));
    assert_eq!(after[2], Ok(2));
    let mut a = common::authenticate_to_ready_for_query(addr, "alice", "pw");
    exec_ok(&mut a, "CREATE TABLE after_restore (id BIGINT PRIMARY KEY)");
    drop(a);
    drop(g);
}

/// 文を実行し、成功なら DataRow の本文の列、失敗なら SQLSTATE を返す（行の値まで比べる観測）。
pub(crate) fn query(stream: &mut std::net::TcpStream, sql: &str) -> Result<Vec<Vec<u8>>, String> {
    common::send_simple_query(stream, sql);
    let mut rows = Vec::new();
    let mut failed: Option<String> = None;
    loop {
        let (ty, body) = common::read_message(stream);
        match ty {
            b'D' => rows.push(body),
            b'E' => {
                let mut state = String::new();
                for field in body.split(|b| *b == 0) {
                    if let Some((b'C', rest)) = field.split_first() {
                        state = String::from_utf8_lossy(rest).into_owned();
                    }
                }
                failed = Some(state);
            }
            b'Z' => return failed.map_or(Ok(rows), Err),
            _ => {}
        }
    }
}

/// `role` が `alice` なら `alice`、ほかのロールなら `bob` で接続して `SET ROLE` で現在ロールを切り替える。
/// DDL 権限を持つ `alice` は `SET ROLE` の後も所有者相当のままで、users ファイル由来の利用者は本人の間
/// 全権限を持つ。このため権限の可否は、DDL 権限の無い `bob` が SQL で作ったロールへ切り替えて観測する。
pub(crate) fn connect_as(addr: std::net::SocketAddr, role: &str) -> std::net::TcpStream {
    let user = if role == "alice" { "alice" } else { "bob" };
    let mut c = common::authenticate_to_ready_for_query(addr, user, "pw");
    if role != "alice" {
        exec_ok(&mut c, &format!("SET ROLE {role}"));
    }
    c
}

/// matview の観測（ロール・文・期待。`Ok` は行数、`Err` は SQLSTATE）。元の DB と復元先の両方で、
/// この順に流す。`REFRESH` は状態を変えるので、同じ順で流すことが比較の前提になる。
/// `rd` は SELECT を受けた側、`mt` は `md`・`mn` の表の権限と再付与を受けた側、`ow` は `m3` の所有者。
const MATVIEW_PROBES: &[(&str, &str, Result<usize, &str>)] = &[
    // 実体化の状態と行（`WITH NO DATA` のままのものは 55000）。
    ("alice", "SELECT id, v FROM m ORDER BY id", Ok(2)),
    ("alice", "SELECT id, v FROM s1.m2 ORDER BY id", Ok(1)),
    ("alice", "SELECT id FROM m3 ORDER BY id", Ok(2)),
    ("alice", "SELECT id FROM mv ORDER BY id", Ok(2)),
    ("alice", "SELECT id FROM mn ORDER BY id", Err("55000")),
    // 依存（DROP は拒否されて何も変えない）。
    ("alice", "DROP TABLE t", Err("2BP01")),
    ("alice", "DROP TABLE s1.u", Err("2BP01")),
    ("alice", "DROP MATERIALIZED VIEW m", Err("2BP01")),
    ("alice", "DROP VIEW vt", Err("2BP01")),
    // SELECT の可否（直接の GRANT・再付与・PUBLIC・所有者・既定権限）。
    ("rd", "SELECT id, v FROM m ORDER BY id", Ok(2)),
    ("rd", "SELECT id, v FROM s1.m2 ORDER BY id", Ok(1)),
    ("rd", "SELECT id FROM mv ORDER BY id", Err("42501")),
    ("rd", "SELECT id FROM m3 ORDER BY id", Err("42501")),
    ("rd", "SELECT id FROM md ORDER BY id", Ok(2)),
    ("rd", "SELECT id FROM mn ORDER BY id", Err("55000")),
    ("mt", "SELECT id, v FROM s1.m2 ORDER BY id", Ok(1)),
    ("mt", "SELECT id, v FROM m ORDER BY id", Err("42501")),
    ("mt", "SELECT id FROM md ORDER BY id", Ok(2)),
    ("ow", "SELECT id FROM m3 ORDER BY id", Ok(2)),
    ("ow", "SELECT id, v FROM s1.m2 ORDER BY id", Err("42501")),
    // REFRESH できるのは所有者・`MAINTAIN` の保持者・初期ロール。`m3` の所有者 `ow` は本文の `m` の SELECT を
    // 持たないので、誰が実行しても 42501（評価は所有者の権限。Issue #4665。`role-privilege-model.md`）。
    ("rd", "REFRESH MATERIALIZED VIEW m", Err("42501")),
    ("mt", "REFRESH MATERIALIZED VIEW mn", Ok(0)),
    ("ow", "REFRESH MATERIALIZED VIEW m3", Err("42501")),
    ("alice", "REFRESH MATERIALIZED VIEW m3", Err("42501")),
    ("alice", "REFRESH MATERIALIZED VIEW mn", Ok(0)),
    ("alice", "SELECT id FROM mn ORDER BY id", Ok(2)),
    // 一意索引が戻っていること（`CONCURRENTLY` は一意索引を要する）。
    ("alice", "REFRESH MATERIALIZED VIEW CONCURRENTLY m", Ok(0)),
    (
        "alice",
        "REFRESH MATERIALIZED VIEW CONCURRENTLY m3",
        Err("55000"),
    ),
];

/// 観測を流し、期待どおりであることを確かめたうえで、行の値を含む結果を返す。
fn probe_matviews(addr: std::net::SocketAddr) -> Vec<Result<Vec<Vec<u8>>, String>> {
    MATVIEW_PROBES
        .iter()
        .map(|(role, sql, want)| {
            let got = query(&mut connect_as(addr, role), sql);
            let shape = got.as_ref().map(Vec::len).map_err(String::as_str);
            assert_eq!(shape, *want, "{role}: {sql}");
            got
        })
        .collect()
}

/// ロールを束縛した接続で作った matview（所有者・表の権限・再付与・PUBLIC・既定権限・SCHEMA 配下・索引・
/// matview と VIEW を読む matview・`WITH NO DATA`）が `dump` → `dump-restore` で往復する（Issue #4656・
/// RECOVER-16 ポインタ）。
#[test]
fn matviews_created_by_bound_roles_round_trip_with_owners_and_privileges() {
    let fx = common::TempFixtureDir::new("dump-users-matview");
    let users = fx.users_path_str();
    let db = fx.db_path_str();
    let dir = dir_of(&db);
    write_store(&users, &[("alice", "tenant-a"), ("bob", "tenant-a")]);
    {
        let (g, addr) = spawn_server(&users, &db);
        let mut a = connect_as(addr, "alice");
        for sql in [
            "CREATE ROLE rd NOLOGIN",
            "CREATE ROLE mt NOLOGIN",
            "CREATE ROLE ow NOLOGIN",
            "GRANT rd TO bob",
            "GRANT mt TO bob",
            "GRANT ow TO bob",
            "CREATE TABLE t (id BIGINT PRIMARY KEY, v TEXT)",
            "INSERT INTO t (id, v) VALUES (1, 'one'), (2, 'two')",
            "CREATE SCHEMA s1",
            "CREATE TABLE s1.u (id BIGINT PRIMARY KEY, v TEXT)",
            "INSERT INTO s1.u (id, v) VALUES (3, 'three')",
            "CREATE MATERIALIZED VIEW m AS SELECT id, v FROM t",
            "CREATE MATERIALIZED VIEW s1.m2 AS SELECT id, v FROM s1.u",
            "CREATE MATERIALIZED VIEW m3 AS SELECT id FROM m",
            "CREATE VIEW vt AS SELECT id FROM t",
            "CREATE MATERIALIZED VIEW mv AS SELECT id FROM vt",
            "CREATE MATERIALIZED VIEW mn AS SELECT id FROM t WITH NO DATA",
            "CREATE UNIQUE INDEX m_id ON m (id)",
            "CREATE INDEX m_v ON m (v)",
            "CREATE INDEX m2_v ON s1.m2 (v)",
            "ALTER DEFAULT PRIVILEGES FOR ROLE alice GRANT SELECT ON TABLES TO rd",
            "CREATE MATERIALIZED VIEW md AS SELECT id FROM t",
            "ALTER DEFAULT PRIVILEGES FOR ROLE alice REVOKE SELECT ON TABLES FROM rd",
            "GRANT SELECT ON m TO rd",
            "GRANT USAGE ON SCHEMA s1 TO rd",
            "GRANT USAGE ON SCHEMA s1 TO mt",
            "GRANT USAGE ON SCHEMA s1 TO ow",
            "GRANT SELECT ON s1.m2 TO rd WITH GRANT OPTION",
            "GRANT ALL ON md TO mt",
            "GRANT MAINTAIN ON mn TO mt",
            "GRANT SELECT ON mn TO PUBLIC",
            "ALTER MATERIALIZED VIEW m3 OWNER TO ow",
        ] {
            exec_ok(&mut a, sql);
        }
        drop(a);
        // 付与者の連鎖（非所有者の再付与）。
        exec_ok(&mut connect_as(addr, "rd"), "GRANT SELECT ON s1.m2 TO mt");
        drop(g);
    }

    // 観測は `REFRESH` で状態を変えるため、書き出した後に流す。
    let out = s(&dir.join("a.sql")).to_string();
    let o = run(&dump_args(&db, &out, &["--tenant", "tenant-a"]));
    assert_eq!(code(&o), Some(0), "stderr: {}", stderr(&o));
    let text = read_text(&out);
    for needle in [
        "RESTORE OWNER TABLE \"m\" TO \"alice\"",
        "RESTORE OWNER TABLE \"s1\".\"m2\" TO \"alice\"",
        "RESTORE OWNER TABLE \"m3\" TO \"ow\"",
        "RESTORE OWNER TABLE \"mn\" TO \"alice\"",
        "RESTORE ACL TABLE \"m\" TO \"rd\" BY \"alice\" PRIVILEGES SELECT",
        "RESTORE ACL TABLE \"s1\".\"m2\" TO \"mt\" BY \"rd\" PRIVILEGES SELECT",
        "RESTORE ACL TABLE \"md\" TO \"rd\" BY \"alice\" PRIVILEGES SELECT",
        "RESTORE ACL TABLE \"md\" TO \"mt\" BY \"alice\"",
        "RESTORE ACL TABLE \"mn\" TO \"mt\" BY \"alice\" PRIVILEGES MAINTAIN",
        "RESTORE ACL TABLE \"mn\" TO PUBLIC BY \"alice\" PRIVILEGES SELECT",
    ] {
        assert!(text.contains(needle), "dump lacks {needle:?}\n{text}");
    }

    let restored = s(&dir.join("restored.redb")).to_string();
    let o = run(&["dump-restore", "--from", &out, "--db", &restored]);
    assert_eq!(code(&o), Some(0), "stderr: {}", stderr(&o));
    assert_no_temp_leftovers(&dir);
    // 所有者・権限・定義・索引・再計算の文は、再ダンプの一致で確かめる（サーバーの起動前に取る）。
    let again = s(&dir.join("again.sql")).to_string();
    let o = run(&dump_args(&restored, &again, &["--tenant", "tenant-a"]));
    assert_eq!(code(&o), Some(0), "stderr: {}", stderr(&o));
    assert_redump_matches(&read_text(&again), &text);

    let (g, addr) = spawn_server(&users, &db);
    let before = probe_matviews(addr);
    drop(g);
    let (g, addr) = spawn_server(&users, &restored);
    assert_eq!(before, probe_matviews(addr));
    drop(g);
}

/// `TO <ロール>` の許可・制限ポリシーがある表を、直接・VIEW 経由・別の matview 経由で読む matview が
/// `dump` → `dump-restore` で往復し、復元後の中身は所有者に見える行のまま（全行に広がらない。Issue #4665・
/// RECOVER-16・RLS-13 ポインタ）。書き出しの前に所有者の `SELECT` を取り消していても復元できる（復元だけが
/// 所有者の `SELECT` の検査を省く）一方、起動後の通常の REFRESH は `42501` になる。
#[test]
fn matviews_over_role_policies_round_trip_as_their_owner() {
    let fx = common::TempFixtureDir::new("dump-users-policy-matview");
    let users = fx.users_path_str();
    let db = fx.db_path_str();
    let dir = dir_of(&db);
    write_store(&users, &[("alice", "tenant-a"), ("bob", "tenant-a")]);
    // （matview, 所有者に見える行数）。`ow` は制限ポリシーで 2〜4、`alice` は 1・2 だけが見える。
    let contents = [("md", 3), ("mv", 3), ("mm", 3), ("ma", 2)];
    let observe = |addr: std::net::SocketAddr| -> Vec<Result<Vec<Vec<u8>>, String>> {
        let mut out = Vec::new();
        for (mv, rows) in contents {
            let sql = format!("SELECT id FROM {mv} ORDER BY id");
            let got = query(&mut connect_as(addr, "rd"), &sql);
            assert_eq!(got.as_ref().map(Vec::len), Ok(rows), "{sql}");
            out.push(got);
        }
        for (role, sql, want) in [
            ("rd", "SELECT id FROM mn", Err("55000")),
            ("rd", "SELECT id FROM t ORDER BY id", Err("42501")),
            ("rd", "REFRESH MATERIALIZED VIEW ma", Err("42501")),
            ("ow", "REFRESH MATERIALIZED VIEW md", Err("42501")),
            ("alice", "REFRESH MATERIALIZED VIEW md", Err("42501")),
            ("mt", "REFRESH MATERIALIZED VIEW CONCURRENTLY ma", Ok(0)),
            ("rd", "SELECT id FROM ma ORDER BY id", Ok(2)),
        ] {
            let got = query(&mut connect_as(addr, role), sql);
            let shape = got.as_ref().map(Vec::len).map_err(String::as_str);
            assert_eq!(shape, want, "{role}: {sql}");
            out.push(got);
        }
        out
    };
    {
        let (g, addr) = spawn_server(&users, &db);
        let mut a = connect_as(addr, "alice");
        for sql in [
            "CREATE ROLE rd NOLOGIN",
            "CREATE ROLE mt NOLOGIN",
            "CREATE ROLE ow NOLOGIN",
            "GRANT rd TO bob",
            "GRANT mt TO bob",
            "GRANT ow TO bob",
            "CREATE TABLE t (id BIGINT PRIMARY KEY, v TEXT)",
            "INSERT INTO t (id, v) VALUES (1, 'a'), (2, 'b'), (3, 'c'), (4, 'd')",
            "GRANT SELECT ON t TO ow",
            "CREATE POLICY p_alice ON t TO alice USING (id <= 2)",
            "CREATE POLICY p_ow ON t TO ow USING (true)",
            "CREATE POLICY r_ow ON t AS RESTRICTIVE TO ow USING (id >= 2)",
            "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
            "CREATE VIEW vt AS SELECT id FROM t",
            "GRANT SELECT ON vt TO ow",
            "CREATE MATERIALIZED VIEW md AS SELECT id FROM t",
            "CREATE MATERIALIZED VIEW mv AS SELECT id FROM vt",
            "CREATE MATERIALIZED VIEW mm AS SELECT id FROM md",
            "CREATE MATERIALIZED VIEW ma AS SELECT id FROM t",
            "CREATE MATERIALIZED VIEW mn AS SELECT id FROM t WITH NO DATA",
            "CREATE UNIQUE INDEX ma_id ON ma (id)",
            "GRANT MAINTAIN ON ma TO mt",
            "ALTER MATERIALIZED VIEW md OWNER TO ow",
            "ALTER MATERIALIZED VIEW mv OWNER TO ow",
            "ALTER MATERIALIZED VIEW mm OWNER TO ow",
        ] {
            exec_ok(&mut a, sql);
        }
        for mv in ["md", "mv", "mm", "ma", "mn"] {
            exec_ok(
                &mut connect_as(addr, "alice"),
                &format!("GRANT SELECT ON {mv} TO rd"),
            );
        }
        // 所有者自身が、DDL 権限なしで中身を作り直す。
        for mv in ["md", "mv", "mm"] {
            exec_ok(
                &mut connect_as(addr, "ow"),
                &format!("REFRESH MATERIALIZED VIEW {mv}"),
            );
        }
        exec_ok(&mut a, "REVOKE SELECT ON t FROM ow");
        drop(a);
        drop(g);
    }

    let out = s(&dir.join("a.sql")).to_string();
    let o = run(&dump_args(&db, &out, &["--tenant", "tenant-a"]));
    assert_eq!(code(&o), Some(0), "stderr: {}", stderr(&o));
    let restored = s(&dir.join("restored.redb")).to_string();
    let o = run(&["dump-restore", "--from", &out, "--db", &restored]);
    assert_eq!(code(&o), Some(0), "stderr: {}", stderr(&o));
    assert_no_temp_leftovers(&dir);
    let again = s(&dir.join("again.sql")).to_string();
    let o = run(&dump_args(&restored, &again, &["--tenant", "tenant-a"]));
    assert_eq!(code(&o), Some(0), "stderr: {}", stderr(&o));
    assert_redump_matches(&read_text(&again), &read_text(&out));

    let (g, addr) = spawn_server(&users, &db);
    let before = observe(addr);
    drop(g);
    let (g, addr) = spawn_server(&users, &restored);
    assert_eq!(before, observe(addr));
    drop(g);
}

/// 復元指示の改ざんは、適用前（許可表・段階・範囲）か適用時（名前の解決・文法）に拒否され、何も公開されず、
/// 標準エラーにパスワード検証子・名前が出ない。
#[test]
fn restore_rejects_tampered_role_and_privilege_directives() {
    let fx = common::TempFixtureDir::new("dump-directive-tamper");
    let dir = dir_of(&fx.db_path_str());
    let from = s(&dir.join("d.sql")).to_string();
    let tenant = || header(DumpScope::Tenant("t1".into()), DumpParts::All);
    let role = "CREATE ROLE r1 NOLOGIN";
    let secret = "$argon2id$v=19$m=1,t=1,p=1$c2FsdA$SECRET-HASH";

    // 存在しないロールへの指示: 適用に失敗（終了コード 1・SQLSTATE 42704）し、検証子・名前は出ない。
    write_dump_with(&from, tenant(), |w| {
        w.statement(StmtKind::Role, role).expect("s");
        w.statement(
            StmtKind::RoleBootstrap,
            &format!("RESTORE ROLE \"ghost\" LEGACY PASSWORD '{secret}'"),
        )
        .expect("s");
    });
    let err = assert_restore_rejected(&dir, &from, &[], 1, "unknown role");
    assert!(err.contains("42704"), "{err}");
    assert!(
        !err.contains("SECRET-HASH") && !err.contains("ghost"),
        "{err}"
    );

    // 文法に合わない指示（余分な語・SQL の混入）は 42601。
    for bad in [
        "RESTORE BOOTSTRAP MARKER; DROP TABLE t",
        "RESTORE ROLE \"r1\" BOOTSTRAP PRIVILEGES SUPERUSER",
    ] {
        write_dump_with(&from, tenant(), |w| {
            w.statement(StmtKind::Role, role).expect("s");
            w.statement(StmtKind::RoleBootstrap, bad).expect("s");
        });
        let err = assert_restore_rejected(&dir, &from, &[], 1, bad);
        assert!(err.contains("42601"), "{bad}: {err}");
    }

    // 種別の許可表に合わない本文（GRANT・別の指示の接頭辞）は適用前に拒否（終了コード 4）。
    for (kind, body) in [
        (StmtKind::Privilege, "GRANT SELECT ON t TO r1"),
        (
            StmtKind::Owner,
            "RESTORE ACL TABLE \"t\" TO PUBLIC BY \"r1\" PRIVILEGES SELECT",
        ),
        (
            StmtKind::RoleBootstrap,
            "RESTORE OWNER TABLE \"t\" TO \"r1\"",
        ),
    ] {
        write_dump_with(&from, tenant(), |w| {
            w.statement(StmtKind::Role, role).expect("s");
            w.statement(kind, body).expect("s");
        });
        assert_restore_rejected(&dir, &from, &[], 4, body);
    }

    // 指示は後段の枠で、データの前には置けない。
    write_dump_with(&from, tenant(), |w| {
        w.statement(StmtKind::Table, "CREATE TABLE t (id BIGINT PRIMARY KEY)")
            .expect("s");
        w.statement(StmtKind::Role, role).expect("s");
        w.statement(StmtKind::RoleBootstrap, "RESTORE BOOTSTRAP MARKER")
            .expect("s");
        w.statement(StmtKind::Insert, "INSERT INTO t (id) VALUES (1)")
            .expect("s");
    });
    assert_restore_rejected(&dir, &from, &[], 4, "directive before data");

    // 共有のみ（scope: shared）のダンプに指示は現れない。
    write_dump_with(
        &from,
        header(DumpScope::Shared, DumpParts::SchemaOnly),
        |w| {
            w.statement(StmtKind::RoleBootstrap, "RESTORE BOOTSTRAP MARKER")
                .expect("s");
        },
    );
    assert_restore_rejected(&dir, &from, &[], 4, "directive in a shared dump");
    assert!(Path::new(&from).exists());
}

/// 復元した DB の中身を、行ポリシーの無い matview の読み取りで確かめる（未束縛の運用者。matview ごとの `1,2` の形か SQLSTATE）。
fn matview_ids(db: &str, tenant: &str, mvs: &[&str]) -> Vec<String> {
    let core = open_core(db);
    mvs.iter()
        .map(|mv| {
            let sql = format!("SELECT id FROM {mv} ORDER BY id");
            match operator_sql(&core, tenant, &sql) {
                Ok(engine::sql::SqlOutcome::Query(r)) => r
                    .rows
                    .iter()
                    .map(|row| match row.cells.first() {
                        Some(engine::sql::exec::Cell::Integer(n)) => n.to_string(),
                        Some(engine::sql::exec::Cell::SignedInteger(n)) => n.to_string(),
                        other => panic!("unexpected cell {other:?}"),
                    })
                    .collect::<Vec<_>>()
                    .join(","),
                Ok(o) => panic!("expected rows, got {o:?}"),
                Err(e) => e.wire_code().to_string(),
            }
        })
        .collect()
}

fn open_core(db: &str) -> engine::core::EngineCore {
    engine::core::EngineCore::open(Path::new(db)).expect("open database")
}

/// ロールに束縛しない運用者（DDL 権限あり）として 1 文を実行する。この主体が作った matview には所有者の記録が無い。
fn operator_sql(
    core: &engine::core::EngineCore,
    tenant: &str,
    sql: &str,
) -> Result<engine::sql::SqlOutcome, engine::sql::allowlist::SqlSurfaceError> {
    sql_as(core, tenant, None, sql)
}

/// 認証済みセッションと同じ可視性の文脈・DDL 権限ありで 1 文を実行する（`role` があれば束縛する）。
fn sql_as(
    core: &engine::core::EngineCore,
    tenant: &str,
    role: Option<u64>,
    sql: &str,
) -> Result<engine::sql::SqlOutcome, engine::sql::allowlist::SqlSurfaceError> {
    run_sql(core, tenant, role, true, sql)
}

/// ロール `role` に束縛した、DDL 権限の無いセッションで 1 文を実行する。
fn sql_without_ddl(
    core: &engine::core::EngineCore,
    tenant: &str,
    role: u64,
    sql: &str,
) -> Result<engine::sql::SqlOutcome, engine::sql::allowlist::SqlSurfaceError> {
    run_sql(core, tenant, Some(role), false, sql)
}

fn run_sql(
    core: &engine::core::EngineCore,
    tenant: &str,
    role: Option<u64>,
    ddl: bool,
    sql: &str,
) -> Result<engine::sql::SqlOutcome, engine::sql::allowlist::SqlSurfaceError> {
    use engine::storage::Visibility;
    let ctx = engine::policy::PolicyContext::with_visibilities(
        tenant,
        [Visibility::Public, Visibility::Private],
    )
    .expect("context");
    let mut session = engine::sql::mode::SessionState::default();
    assert!(session.bind_resolution_tenant(tenant));
    if ddl {
        session.allow_ddl();
    }
    if let Some(id) = role {
        session.bind_role_ids(id, id);
    }
    core.execute_sql_in_session(&ctx, &mut session, sql)
}

/// 所有者の記録が無く、`TO <ロール>` のポリシーがある表を読む matview は、評価するロールが決まらない。復元全体は止めず、
/// その matview とそれを読む matview だけを中身なし（`55000`）で戻し、名前と直し方を標準エラーに、件数を標準出力に出して、
/// 終了コード 6 で終わる（Issue #4666・RECOVER-16 ポインタ）。ほかの matview は中身も戻る。
#[test]
fn ownerless_matviews_over_role_policies_are_restored_without_data() {
    let fx = common::TempFixtureDir::new("dump-ownerless-matview");
    let db = fx.db_path_str();
    let dir = dir_of(&db);
    let mvs = [
        "direct",
        "via_view",
        "nested",
        "app.in_schema",
        "owned",
        "open",
    ];
    {
        let core = open_core(&db);
        for sql in [
            "CREATE ROLE ow NOLOGIN",
            "CREATE TABLE t (id BIGINT PRIMARY KEY)",
            "CREATE TABLE free (id BIGINT PRIMARY KEY)",
            "INSERT INTO t (id) VALUES (1), (2), (3) USING OPERATION_ID 'op-1'",
            "INSERT INTO free (id) VALUES (9) USING OPERATION_ID 'op-2'",
            "CREATE VIEW v AS SELECT id FROM t",
            "CREATE MATERIALIZED VIEW direct AS SELECT id FROM t",
            "CREATE MATERIALIZED VIEW via_view AS SELECT id FROM v",
            "CREATE MATERIALIZED VIEW nested AS SELECT id FROM direct",
            "CREATE SCHEMA app",
            "CREATE TABLE app.st (id BIGINT PRIMARY KEY)",
            "INSERT INTO app.st (id) VALUES (1), (2), (3) USING OPERATION_ID 'op-3'",
            "CREATE MATERIALIZED VIEW app.in_schema AS SELECT id FROM app.st",
            "CREATE MATERIALIZED VIEW owned AS SELECT id FROM t",
            "CREATE MATERIALIZED VIEW open AS SELECT id FROM free",
            "CREATE UNIQUE INDEX direct_u ON direct (id)",
            // ポリシーは matview の後で付ける（付けた後は、未束縛の運用者には作れない）。
            "CREATE POLICY p ON t TO ow USING (id <= 2)",
            "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
            "CREATE POLICY p ON app.st TO ow USING (id <= 2)",
            "ALTER TABLE app.st ENABLE ROW LEVEL SECURITY",
        ] {
            operator_sql(&core, "tenant-a", sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        let owned = "ALTER MATERIALIZED VIEW owned OWNER TO ow";
        sql_as(&core, "tenant-a", Some(1), owned).expect(owned);
    }
    assert_eq!(
        matview_ids(&db, "tenant-a", &mvs),
        ["1,2,3", "1,2,3", "1,2,3", "1,2,3", "1,2,3", "9"]
    );
    let out = s(&dir.join("a.sql")).to_string();
    let o = run(&dump_args(&db, &out, &["--tenant", "tenant-a"]));
    assert_eq!(code(&o), Some(0), "stderr: {}", stderr(&o));

    // 見出しが `v2` のダンプは `dumps_written_before_the_owner_evaluation_are_restored` が受け持つ。
    assert!(read_text(&out).starts_with("-- fandhe-db logical dump v3\n"));

    let restored = s(&dir.join("restored.redb")).to_string();
    let o = run(&["dump-restore", "--from", &out, "--db", &restored]);
    let err = stderr(&o);
    assert_eq!(code(&o), Some(6), "stderr: {err}");
    let warnings: Vec<&str> = err.lines().filter(|l| l.contains("WARNING")).collect();
    assert_eq!(warnings.len(), 4, "{err}");
    let owner_fix = "<role> needs SELECT on the tables and views it reads";
    for (mv, fix) in [
        ("\"direct\"", owner_fix),
        ("\"via_view\"", owner_fix),
        ("app.in_schema", owner_fix),
        ("\"nested\"", "populate that one first"),
    ] {
        assert!(
            warnings.iter().any(|l| l
                .contains(&format!("materialized view {mv} was restored without data"))
                && l.contains(fix)),
            "{mv}: {err}"
        );
    }
    let summary = String::from_utf8_lossy(&o.stdout).into_owned();
    assert!(summary.starts_with("dump-restore written: "), "{summary}");
    assert!(
        summary.trim_end().ends_with(" matviews_not_populated=4"),
        "{summary}"
    );
    assert_no_temp_leftovers(&dir);
    // 中身なしの matview は全行でも推測したロールの行でもなく `55000`。所有者の記録があるものは所有者に見える行。
    assert_eq!(
        matview_ids(&restored, "tenant-a", &mvs),
        ["55000", "55000", "55000", "55000", "1,2", "9"]
    );

    // 直さずに取り直したダンプでは `WITH NO DATA` で作ったものと区別されず、復元は警告なしで成功する。
    let again = s(&dir.join("again.sql")).to_string();
    let o = run(&dump_args(&restored, &again, &["--tenant", "tenant-a"]));
    assert_eq!(code(&o), Some(0), "stderr: {}", stderr(&o));
    let second = s(&dir.join("second.redb")).to_string();
    let o = run(&["dump-restore", "--from", &again, "--db", &second]);
    assert_eq!(code(&o), Some(0), "stderr: {}", stderr(&o));
    assert!(!stderr(&o).contains("WARNING"), "{}", stderr(&o));
    assert_eq!(
        matview_ids(&second, "tenant-a", &mvs),
        ["55000", "55000", "55000", "55000", "1,2", "9"]
    );

    // 警告の案内どおりに直せる。`OWNER TO` は DDL 権限のある束縛済みロール（`ow`。ロール ID は作成順で 1）で行い、
    // `REFRESH` は所有者本人ではない運用者で行う（所有者の `SELECT` が検査される）。
    {
        let core = open_core(&restored);
        for mv in ["direct", "via_view", "app.in_schema"] {
            let sql = format!("ALTER MATERIALIZED VIEW {mv} OWNER TO ow");
            sql_as(&core, "tenant-a", Some(1), &sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        for (mv, source) in [
            ("direct", "t"),
            ("via_view", "v"),
            ("app.in_schema", "app.st"),
        ] {
            let refresh = format!("REFRESH MATERIALIZED VIEW {mv}");
            let e = operator_sql(&core, "tenant-a", &refresh).expect_err(&refresh);
            assert_eq!(e.wire_code(), "42501", "{refresh}");
            let grant = format!("GRANT SELECT ON {source} TO ow");
            sql_as(&core, "tenant-a", Some(1), &grant).unwrap_or_else(|e| panic!("{grant}: {e}"));
            operator_sql(&core, "tenant-a", &refresh).unwrap_or_else(|e| panic!("{refresh}: {e}"));
        }
        // DDL 権限の無い所有者本人が SCHEMA 配下の matview を指すときだけ、その SCHEMA の `USAGE` が要る。
        let own = "REFRESH MATERIALIZED VIEW app.in_schema";
        let e = sql_without_ddl(&core, "tenant-a", 1, own).expect_err(own);
        assert_eq!(e.wire_code(), "42501", "{own}");
        let usage = "GRANT USAGE ON SCHEMA app TO ow";
        sql_as(&core, "tenant-a", Some(1), usage).expect(usage);
        sql_without_ddl(&core, "tenant-a", 1, own).expect(own);
        let nested = "REFRESH MATERIALIZED VIEW \"nested\"";
        operator_sql(&core, "tenant-a", nested).expect(nested);
    }
    assert_eq!(
        matview_ids(&restored, "tenant-a", &mvs),
        ["1,2", "1,2", "1,2", "1,2", "1,2", "9"]
    );
}

/// Issue #4665 より前の版（`0e98c05e8`）の `dump` が書いたファイルそのもの。matview の所有者 `ow` には、許可・制限
/// ポリシーで 2〜4 だけが見える。その版の `dump-restore` は、最初の `REFRESH` で全体を `0A000` で失敗させていた。
const DUMP_BEFORE_OWNER_EVALUATION: &str = r#"-- fandhe-db logical dump v2
-- scope: tenant=tenant-a
-- parts: all
-- format: copy
-- restore-generation: 0
-- body
-- @stmt role 56
CREATE ROLE "ow" NOLOGIN INHERIT NOCREATEROLE NOCREATEDB;
-- @stmt role 56
CREATE ROLE "rd" NOLOGIN INHERIT NOCREATEROLE NOCREATEDB;
-- @stmt table 59
CREATE TABLE "t" ("id" BIGINT NOT NULL, PRIMARY KEY ("id"));
-- @stmt view 35
CREATE VIEW "v" AS SELECT id FROM t;
-- @stmt materialized-view 66
CREATE MATERIALIZED VIEW "direct" AS SELECT id FROM t WITH NO DATA;
-- @stmt materialized-view 65
CREATE MATERIALIZED VIEW "empty" AS SELECT id FROM t WITH NO DATA;
-- @stmt materialized-view 71
CREATE MATERIALIZED VIEW "nested" AS SELECT id FROM direct WITH NO DATA;
-- @stmt materialized-view 68
CREATE MATERIALIZED VIEW "via_view" AS SELECT id FROM v WITH NO DATA;
-- @copy 26
COPY "t" ("id") FROM STDIN;
1
2
3
4
\.
-- @stmt index 49
CREATE UNIQUE INDEX "direct_u" ON "direct" ("id");
-- @stmt policy 70
CREATE POLICY "p_ow" ON "t" AS PERMISSIVE FOR ALL TO "ow" USING (TRUE);
-- @stmt policy 72
CREATE POLICY "p_rd" ON "t" AS PERMISSIVE FOR ALL TO "rd" USING (id = 1);
-- @stmt policy 74
CREATE POLICY "r_ow" ON "t" AS RESTRICTIVE FOR ALL TO "ow" USING (id >= 2);
-- @stmt row-security 41
ALTER TABLE "t" ENABLE ROW LEVEL SECURITY;
-- @stmt owner 36
RESTORE OWNER TABLE "direct" TO "ow";
-- @stmt owner 35
RESTORE OWNER TABLE "empty" TO "ow";
-- @stmt owner 36
RESTORE OWNER TABLE "nested" TO "ow";
-- @stmt owner 31
RESTORE OWNER TABLE "t" TO "ow";
-- @stmt owner 31
RESTORE OWNER TABLE "v" TO "ow";
-- @stmt owner 38
RESTORE OWNER TABLE "via_view" TO "ow";
-- @stmt privilege 70
RESTORE ACL TABLE "direct" TO "rd" BY "ow" PRIVILEGES SELECT, MAINTAIN;
-- @stmt materialized-view-refresh 34
REFRESH MATERIALIZED VIEW "direct";
-- @stmt materialized-view-refresh 34
REFRESH MATERIALIZED VIEW "nested";
-- @stmt materialized-view-refresh 36
REFRESH MATERIALIZED VIEW "via_view";
-- end
"#;

/// 修正前に書き出したダンプも復元できる（Issue #4666・RECOVER-16 ポインタ）。所有者の記録があれば中身は所有者に見える行に
/// なり、matview の所有者の記録が無ければ中身なしで戻る。
#[test]
fn dumps_written_before_the_owner_evaluation_are_restored() {
    let fx = common::TempFixtureDir::new("dump-before-owner-eval");
    let dir = dir_of(&fx.db_path_str());
    let mvs = ["direct", "via_view", "nested", "empty"];
    let mut ownerless = String::new();
    let mut lines = DUMP_BEFORE_OWNER_EVALUATION.lines().peekable();
    while let Some(line) = lines.next() {
        let of_matview = lines.peek().is_some_and(|next| {
            next.starts_with("RESTORE OWNER TABLE") && mvs.iter().any(|m| next.contains(m))
        });
        if of_matview {
            lines.next();
        } else {
            ownerless.push_str(line);
            ownerless.push('\n');
        }
    }
    for (label, text, exit, want) in [
        (
            "owned",
            DUMP_BEFORE_OWNER_EVALUATION,
            0,
            ["2,3,4", "2,3,4", "2,3,4", "55000"],
        ),
        ("ownerless", ownerless.as_str(), 6, ["55000"; 4]),
    ] {
        let from = s(&dir.join(format!("{label}.sql"))).to_string();
        std::fs::write(&from, text).expect("write dump");
        let restored = s(&dir.join(format!("{label}.redb"))).to_string();
        let o = run(&["dump-restore", "--from", &from, "--db", &restored]);
        assert_eq!(code(&o), Some(exit), "{label}: stderr: {}", stderr(&o));
        assert_eq!(matview_ids(&restored, "tenant-a", &mvs), want, "{label}");
    }
}
