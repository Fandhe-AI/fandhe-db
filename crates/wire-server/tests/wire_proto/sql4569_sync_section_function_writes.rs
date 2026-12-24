//! 本体で書き込む利用者定義関数を呼ぶ `SELECT` が、拡張クエリの Sync 区間の原子性に載ることの固定
//! （SQL-71・WIRE-11・RLS-9 のポインタ、Issue #4569）。

use crate::common;
use crate::temp_db;

use std::collections::BTreeMap;
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::storage::{Storage, Visibility};

use common::*;

const USERS: [(&str, &str, &str); 3] = [
    ("alice", "tenant-a", "correct-horse"),
    ("bob", "tenant-b", "battery-staple"),
    ("carol", "tenant-c", "paper-clip-stand"),
];

/// 呼び出しの形（`{n}` は書き込む id）。3 形 × 2 言語のうち、`FROM` の集合返却は `LANGUAGE sql` だけ。
const FORMS: [&str; 5] = [
    "SELECT w({n})",
    "SELECT 1 WHERE w({n}) = {n}",
    "SELECT wp({n})",
    "SELECT 1 WHERE wp({n}) = {n}",
    "SELECT * FROM s({n})",
];

fn call(form: &str, n: u32) -> String {
    form.replace("{n}", &n.to_string())
}

/// `SELECT 1 WHERE ...` は定数 1、それ以外は書き込んだ id を返す。
fn call_rows(form: &str, n: u32) -> Vec<String> {
    let value = if form.starts_with("SELECT 1 ") { 1 } else { n };
    vec![format!("D:{value}"), "C:SELECT 1".to_string()]
}

struct Env {
    addr: SocketAddr,
    _guard: temp_db::CleanupGuard,
}

fn new_core(label: &str) -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path(label);
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    (
        Arc::new(EngineCore::from_storage(
            storage,
            Box::new(CpuScalarProvider),
        )),
        guard,
    )
}

fn connect(addr: SocketAddr, who: usize) -> TcpStream {
    let (name, _, pass) = USERS[who];
    authenticate_to_ready_for_query(addr, name, pass)
}

/// 全テナントが DDL を実行できるサーバー。`log` は種の行 `0` を alice が持つ。
fn start() -> (Env, TcpStream) {
    let (core, guard) = new_core("sql4569-function-writes");
    let users = write_user_store_file(&USERS);
    let addr = spawn_server_with_engine_ddl_users(&users, core, &["alice", "bob", "carol"]);
    let mut s = connect(addr, 0);
    ok(
        &mut s,
        "CREATE TABLE log (id INTEGER PRIMARY KEY)",
        "CREATE TABLE",
    );
    ok(&mut s, "INSERT INTO log (id) VALUES (0)", "INSERT 0 1");
    for sql in [
        "CREATE FUNCTION w(x int) RETURNS int LANGUAGE sql AS $$ INSERT INTO log (id) VALUES (x); SELECT x $$",
        "CREATE FUNCTION wp(x int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN INSERT INTO log (id) VALUES (x); RETURN x; END $$",
        "CREATE FUNCTION s(x int) RETURNS SETOF int LANGUAGE sql AS $$ INSERT INTO log (id) VALUES (x); SELECT x $$",
    ] {
        ok(&mut s, sql, "CREATE FUNCTION");
    }
    (
        Env {
            addr,
            _guard: guard,
        },
        s,
    )
}

fn fields(body: &[u8]) -> BTreeMap<u8, String> {
    body.split(|b| *b == 0)
        .filter_map(|f| f.split_first())
        .map(|(tag, v)| (*tag, String::from_utf8_lossy(v).into_owned()))
        .collect()
}

/// 応答 1 通を比較用の文字列にする（`Parse`／`Bind` の完了と行記述は `None`）。
fn render(kind: u8, body: &[u8]) -> Option<String> {
    Some(match kind {
        b'N' => format!("N:{}", fields(body)[&b'C']),
        b'E' => format!("E:{}", fields(body)[&b'C']),
        b'C' => format!("C:{}", String::from_utf8_lossy(body).trim_end_matches('\0')),
        b'D' => format!(
            "D:{}",
            String::from_utf8_lossy(body.get(6..).unwrap_or_default())
        ),
        b'Z' => format!("Z:{}", body[0] as char),
        b'1' | b'2' | b'T' | b'n' => return None,
        other => panic!("unexpected message {}", other as char),
    })
}

/// `ReadyForQuery` まで読む。
fn cycle(s: &mut TcpStream) -> Vec<String> {
    let mut out = Vec::new();
    loop {
        let (kind, body) = read_message(s);
        out.extend(render(kind, &body));
        if kind == b'Z' {
            return out;
        }
    }
}

/// `last`（`C` か `E`）で始まる応答まで読む（Flush の後）。
fn read_until(s: &mut TcpStream, last: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    while !out.last().is_some_and(|m| m.starts_with(last)) {
        let (kind, body) = read_message(s);
        out.extend(render(kind, &body));
    }
    out
}

fn simple(s: &mut TcpStream, sql: &str) -> Vec<String> {
    send_simple_query(s, sql);
    cycle(s)
}

fn ok(s: &mut TcpStream, sql: &str, tag: &str) {
    assert_eq!(
        simple(s, sql),
        [format!("C:{tag}"), "Z:I".to_string()],
        "{sql}"
    );
}

fn send_statement(s: &mut TcpStream, sql: &str) {
    send_length_prefixed_message(s, b'P', &parse_body("", sql, 0));
    send_length_prefixed_message(s, b'B', &bind_body("", ""));
    send_length_prefixed_message(s, b'E', &execute_body("", 0));
}

/// 文ごとに Parse／Bind／Execute を送り、最後に Sync を 1 回送る。
fn extended(s: &mut TcpStream, sqls: &[&str]) -> Vec<String> {
    for sql in sqls {
        send_statement(s, sql);
    }
    send_length_prefixed_message(s, b'S', b"");
    cycle(s)
}

/// 自テナントの `log` の id。
fn ids(s: &mut TcpStream) -> Vec<String> {
    simple(s, "SELECT id FROM log ORDER BY id LIMIT 100")
        .into_iter()
        .filter(|m| m.starts_with("D:"))
        .collect()
}

fn d(values: &[u32]) -> Vec<String> {
    values.iter().map(|v| format!("D:{v}")).collect()
}

#[test]
fn later_failure_discards_the_function_writes() {
    let (env, mut s) = start();
    let mut other = connect(env.addr, 0);
    for form in FORMS {
        for (failing, sqlstate) in [
            ("SELECT id FROM nope LIMIT 1", "42P01"),
            ("INSERT INTO log (id) VALUES (0)", "23505"),
        ] {
            let mut want = call_rows(form, 1);
            want.extend([format!("E:{sqlstate}"), "Z:I".to_string()]);
            assert_eq!(
                extended(&mut s, &[&call(form, 1), failing]),
                want,
                "{form} then {failing}"
            );
            assert_eq!(ids(&mut s), d(&[0]), "{form} then {failing}");
            assert_eq!(ids(&mut other), d(&[0]), "{form} then {failing}");
        }
    }
}

#[test]
fn function_writes_commit_at_sync_and_are_hidden_until_then() {
    let (env, mut s) = start();
    let mut other = connect(env.addr, 0);
    let mut committed = vec![0];
    for (n, form) in (1u32..).zip(FORMS) {
        send_statement(&mut s, &call(form, n));
        send_length_prefixed_message(&mut s, b'H', b"");
        assert_eq!(read_until(&mut s, "C:"), call_rows(form, n), "{form}");
        assert_eq!(ids(&mut other), d(&committed), "before sync: {form}");
        assert_eq!(
            extended(&mut s, &["SELECT 1"]),
            ["D:1", "C:SELECT 1", "Z:I"],
            "{form}"
        );
        committed.push(n);
        assert_eq!(ids(&mut other), d(&committed), "after sync: {form}");
    }
}

#[test]
fn rollback_in_the_section_discards_the_function_writes() {
    let (env, mut s) = start();
    let mut other = connect(env.addr, 0);
    for form in FORMS {
        let mut want = call_rows(form, 1);
        want.extend(["C:ROLLBACK".to_string(), "Z:I".to_string()]);
        assert_eq!(
            extended(&mut s, &[&call(form, 1), "ROLLBACK"]),
            want,
            "{form}"
        );
        assert_eq!(ids(&mut other), d(&[0]), "{form}");
    }
}

/// 区間 Tx に載せない文の `ROLLBACK` は変えない。
// intentional: docs/design/wire-extended-query-bind-execute-sync.md
#[test]
fn rollback_after_statements_outside_the_section_is_unchanged() {
    let (_env, mut s) = start();
    ok(&mut s, "CREATE SEQUENCE sq", "CREATE SEQUENCE");
    assert_eq!(
        extended(&mut s, &["SELECT nextval('sq')", "ROLLBACK"]),
        ["D:1", "C:SELECT 1", "N:25P01", "C:ROLLBACK", "Z:I"]
    );
    assert_eq!(
        extended(&mut s, &["CREATE TABLE kept (id INTEGER)", "ROLLBACK"]),
        ["C:CREATE TABLE", "E:25P01", "Z:I"]
    );
}

// intentional: docs/design/wire-extended-query-bind-execute-sync.md
#[test]
fn simple_query_before_sync_rolls_the_section_back() {
    let (env, mut s) = start();
    let mut other = connect(env.addr, 0);
    send_statement(&mut s, "SELECT w(1)");
    send_simple_query(&mut s, "SELECT 1");
    assert_eq!(cycle(&mut s), ["D:1", "C:SELECT 1", "E:0A000", "Z:I"]);
    assert_eq!(ids(&mut other), d(&[0]));
}

/// 3 テナントが同名の関数を持っても、区間の確定・失敗・`ROLLBACK` は自テナントの行だけに効く。
#[test]
fn section_outcomes_stay_within_the_calling_tenant() {
    let (env, alice) = start();
    let mut conns = [alice, connect(env.addr, 1), connect(env.addr, 2)];
    for (i, s) in conns.iter_mut().enumerate() {
        let offset = 10 * (i + 1);
        ok(
            s,
            &format!(
                "CREATE FUNCTION tw(x int) RETURNS int LANGUAGE sql AS $$ INSERT INTO log (id) VALUES (x + {offset}); SELECT x $$"
            ),
            "CREATE FUNCTION",
        );
    }
    let mut want: [Vec<u32>; 3] = [vec![0], vec![], vec![]];
    for who in 0..3 {
        let base = 10 * (who as u32 + 1);
        let s = &mut conns[who];
        assert_eq!(extended(s, &["SELECT tw(1)"]), ["D:1", "C:SELECT 1", "Z:I"]);
        want[who].push(base + 1);
        assert_eq!(
            extended(s, &["SELECT tw(2)", "SELECT id FROM nope LIMIT 1"]),
            ["D:2", "C:SELECT 1", "E:42P01", "Z:I"]
        );
        assert_eq!(
            extended(s, &["SELECT tw(3)", "ROLLBACK"]),
            ["D:3", "C:SELECT 1", "C:ROLLBACK", "Z:I"]
        );
        for (reader, expected) in want.iter().enumerate() {
            assert_eq!(
                ids(&mut conns[reader]),
                d(expected),
                "after {who}, {reader}"
            );
        }
    }
}

/// 他テナントだけが持つ関数への応答は、関数がどこにも無いときと同じ。
#[test]
fn another_tenants_function_is_indistinguishable_from_a_missing_one() {
    let (env, mut alice) = start();
    let mut bob = connect(env.addr, 1);
    let probe = |s: &mut TcpStream| {
        let mut out = Vec::new();
        for sql in [
            "SELECT only_a(1)",
            "SELECT 1 WHERE only_a(1) = 1",
            "SELECT * FROM only_a(1)",
        ] {
            send_statement(s, sql);
            send_length_prefixed_message(s, b'S', b"");
            loop {
                let (kind, body) = read_message(s);
                out.push((kind, body.clone()));
                if kind == b'Z' {
                    break;
                }
            }
        }
        out
    };
    let missing = probe(&mut bob);
    assert!(missing
        .iter()
        .any(|(_, b)| fields(b).get(&b'C').is_some_and(|c| c == "42883")));
    ok(
        &mut alice,
        "CREATE FUNCTION only_a(x int) RETURNS int LANGUAGE sql AS $$ INSERT INTO log (id) VALUES (x); SELECT x $$",
        "CREATE FUNCTION",
    );
    assert_eq!(probe(&mut bob), missing);
    assert_eq!(ids(&mut alice), d(&[0]));
}

/// EXECUTE の判定は区間の先頭でも区間 Tx の中でも同じで、あるテナントの `REVOKE` は他テナントの
/// 同名の関数の呼び出し可否を変えない。拒否された区間の書き込みは残らず、他テナントの行も変わらない。
#[test]
fn execute_privilege_is_checked_inside_the_section_per_tenant() {
    let (core, _guard) = new_core("sql4569-execute-privilege");
    let ctxs = ["tenant-a", "tenant-b", "tenant-c"].map(|tenant| {
        PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
            .expect("valid tenant")
    });
    let run = |who: usize, session: &mut SessionState, sql: &str| {
        if let Err(e) = core.execute_sql_in_session(&ctxs[who], session, sql) {
            panic!("{who}: {sql}: {e}");
        }
    };
    // ロール ID はサーバー全体の連番なので、テナントごとの `adm` は 1・3・5。
    let owner = |who: usize| {
        let adm = 2 * who as u64 + 1;
        let mut owner = SessionState::default();
        owner.bind_role_ids(adm, adm);
        owner.grant_bootstrap_all_privileges();
        owner.allow_ddl();
        owner
    };
    for (who, (name, _, _)) in USERS.iter().enumerate() {
        let mut op = SessionState::default();
        op.allow_ddl();
        run(who, &mut op, "CREATE ROLE adm");
        run(who, &mut op, &format!("CREATE ROLE {name} LOGIN"));
        let mut owner = owner(who);
        // 表のカタログはテナント間で共有する（行と権限はテナントごと）。
        if who == 0 {
            run(who, &mut owner, "CREATE TABLE log (id INTEGER PRIMARY KEY)");
        }
        for sql in [
            format!("GRANT SELECT, INSERT ON log TO {name}"),
            "CREATE FUNCTION w(x int) RETURNS int LANGUAGE sql AS $$ INSERT INTO log (id) VALUES (x); SELECT x $$".to_string(),
            "CREATE FUNCTION s(x int) RETURNS SETOF int LANGUAGE sql AS $$ INSERT INTO log (id) VALUES (x); SELECT x $$".to_string(),
            "REVOKE EXECUTE ON FUNCTION w FROM PUBLIC".to_string(),
            "REVOKE EXECUTE ON FUNCTION s FROM PUBLIC".to_string(),
        ] {
            run(who, &mut owner, &sql);
        }
    }
    let users = write_user_store_file(&USERS);
    let addr = spawn_server_with_engine(&users, Arc::clone(&core));
    let mut conns = [connect(addr, 0), connect(addr, 1), connect(addr, 2)];
    let forms = [
        "SELECT w({n})",
        "SELECT 1 WHERE w({n}) = {n}",
        "SELECT * FROM s({n})",
    ];

    for s in &mut conns {
        for form in forms {
            let sql = call(form, 1);
            assert_eq!(simple(s, &sql), ["E:42501", "Z:I"], "{sql}");
            assert_eq!(extended(s, &[&sql]), ["E:42501", "Z:I"], "{sql}");
            assert_eq!(
                extended(s, &["INSERT INTO log (id) VALUES (5)", &sql]),
                ["C:INSERT 0 1", "E:42501", "Z:I"],
                "{sql}"
            );
            assert_eq!(ids(s), d(&[]), "{sql}");
        }
    }

    // 対照: EXECUTE を与えれば同じ主体の区間内の呼び出しが通る。
    for (who, (name, _, _)) in USERS.iter().enumerate() {
        for function in ["w", "s"] {
            run(
                who,
                &mut owner(who),
                &format!("GRANT EXECUTE ON FUNCTION {function} TO {name}"),
            );
        }
    }
    let mut want: [Vec<u32>; 3] = Default::default();
    for (who, s) in conns.iter_mut().enumerate() {
        assert_eq!(
            extended(s, &["INSERT INTO log (id) VALUES (5)", "SELECT w(1)"]),
            ["C:INSERT 0 1", "D:1", "C:SELECT 1", "Z:I"]
        );
        want[who] = vec![1, 5];
    }

    // tenant-b の `REVOKE` は、区間内の tenant-a・tenant-c の呼び出しを変えない。
    for function in ["w", "s"] {
        run(
            1,
            &mut owner(1),
            &format!("REVOKE EXECUTE ON FUNCTION {function} FROM bob"),
        );
    }
    for (n, form) in (10u32..).zip(forms) {
        for who in 0..3 {
            let sql = call(form, n);
            let before = format!("INSERT INTO log (id) VALUES ({})", n + 100);
            let got = extended(&mut conns[who], &[&before, &sql]);
            if who == 1 {
                assert_eq!(got, ["C:INSERT 0 1", "E:42501", "Z:I"], "{sql}");
            } else {
                let mut expected = vec!["C:INSERT 0 1".to_string()];
                expected.extend(call_rows(form, n));
                expected.push("Z:I".to_string());
                assert_eq!(got, expected, "{who}: {sql}");
                want[who].extend([n, n + 100]);
                want[who].sort_unstable();
            }
            for (reader, rows) in want.iter().enumerate() {
                assert_eq!(ids(&mut conns[reader]), d(rows), "after {who}, {reader}");
            }
        }
    }
}

/// 行セキュリティの書き込み検査は、テナントごとのポリシーに従い、単独実行（簡易クエリ）と区間内で
/// 同じ結果になる。他テナントの行は変わらない。
#[test]
fn row_security_decides_the_same_inside_the_section_per_tenant() {
    let (env, alice) = start();
    let mut conns = [alice, connect(env.addr, 1), connect(env.addr, 2)];
    let limits = [100u32, 200, 300];
    for (s, limit) in conns.iter_mut().zip(limits) {
        // 関数は定義したテナントだけに見える。alice の `w` は `start` が作っている。
        let create_w = "CREATE FUNCTION w(x int) RETURNS int LANGUAGE sql AS $$ INSERT INTO log (id) VALUES (x); SELECT x $$";
        if limit != limits[0] {
            ok(s, create_w, "CREATE FUNCTION");
        }
        ok(
            s,
            "CREATE POLICY p_sel ON log FOR SELECT USING (true)",
            "CREATE POLICY",
        );
        ok(
            s,
            &format!("CREATE POLICY p_ins ON log FOR INSERT WITH CHECK (id < {limit})"),
            "CREATE POLICY",
        );
        ok(
            s,
            "ALTER TABLE log ENABLE ROW LEVEL SECURITY",
            "ALTER TABLE",
        );
    }
    let mut want: [Vec<u32>; 3] = [vec![0], vec![], vec![]];
    for (who, limit) in limits.into_iter().enumerate() {
        let s = &mut conns[who];
        let denied = format!("SELECT w({limit})");
        assert_eq!(simple(s, &denied), ["E:42501", "Z:I"], "{who}");
        assert_eq!(extended(s, &[&denied]), ["E:42501", "Z:I"], "{who}");
        assert_eq!(
            extended(s, &["SELECT w(1)", &denied]),
            ["D:1", "C:SELECT 1", "E:42501", "Z:I"],
            "{who}"
        );
        // 自テナントの上限の直下は通る（前のテナントが拒否した値を含む）。
        let (outside, inside) = (limit - 2, limit - 1);
        assert_eq!(
            simple(s, &format!("SELECT w({outside})")),
            [format!("D:{outside}"), "C:SELECT 1".into(), "Z:I".into()]
        );
        assert_eq!(
            extended(s, &[&format!("SELECT w({inside})")]),
            [format!("D:{inside}"), "C:SELECT 1".into(), "Z:I".into()]
        );
        want[who].extend([outside, inside]);
        for (reader, rows) in want.iter().enumerate() {
            assert_eq!(ids(&mut conns[reader]), d(rows), "after {who}, {reader}");
        }
    }
}
