//! Tx の外の `COMMIT`・`ROLLBACK`（別名つき）が `25P01` の警告つきで成功する契約の固定
//! （SQL-31・SQL-69・ERR-6・WIRE-11・WIRE-19 のポインタ、Issue #4540）。
//!
//! 取り消せない効果が残る `ROLLBACK` は `25P01` のエラーのまま、Tx を開始していない `SET` は
//! `ROLLBACK` で戻ることもここで固定する。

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

const WARNING: &str = "there is no transaction in progress";
const FORMS: [(&str, &str); 6] = [
    ("COMMIT", "COMMIT"),
    ("END", "COMMIT"),
    ("COMMIT WORK", "COMMIT"),
    ("ROLLBACK", "ROLLBACK"),
    ("ABORT", "ROLLBACK"),
    ("ROLLBACK TRANSACTION", "ROLLBACK"),
];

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

fn connect() -> (TcpStream, SocketAddr, temp_db::CleanupGuard) {
    let (core, guard) = new_core("sql4540-commit-outside-txn");
    let users_path = write_user_store_file(&[("alice", "tenant-a", "correct-horse")]);
    let addr = spawn_server_with_engine_ddl_users(&users_path, core, &["alice"]);
    let mut s = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    ok(
        &mut s,
        "CREATE TABLE t (id INTEGER PRIMARY KEY)",
        "CREATE TABLE",
    );
    (s, addr, guard)
}

fn other_connection(addr: SocketAddr) -> TcpStream {
    authenticate_to_ready_for_query(addr, "alice", "correct-horse")
}

fn fields(body: &[u8]) -> BTreeMap<u8, String> {
    body.split(|b| *b == 0)
        .filter_map(|f| f.split_first())
        .map(|(tag, v)| (*tag, String::from_utf8_lossy(v).into_owned()))
        .collect()
}

/// 1 サイクルの応答を `ReadyForQuery` まで読み、比較用の短い列にする
/// （通知は `N:水準:SQLSTATE:文言`、完了は `C:タグ`、行は `D:先頭セル`、エラーは `E:SQLSTATE`、
/// 最後は `Z:状態`）。
fn cycle(s: &mut TcpStream) -> Vec<String> {
    let mut out = Vec::new();
    loop {
        let (kind, body) = read_message(s);
        match kind {
            b'N' => {
                let f = fields(&body);
                out.push(format!("N:{}:{}:{}", f[&b'S'], f[&b'C'], f[&b'M']));
            }
            b'E' => out.push(format!("E:{}", fields(&body)[&b'C'])),
            b'C' => out.push(format!(
                "C:{}",
                String::from_utf8_lossy(&body).trim_end_matches('\0')
            )),
            b'D' => {
                // 列数（2 バイト）と先頭セルの長さ（4 バイト）の後が先頭セルの本体。
                out.push(format!(
                    "D:{}",
                    String::from_utf8_lossy(body.get(6..).unwrap_or_default())
                ));
            }
            b'Z' => {
                out.push(format!("Z:{}", body[0] as char));
                return out;
            }
            b'1' | b'2' | b'T' | b'n' => {}
            other => panic!("unexpected message {}", other as char),
        }
    }
}

/// 簡易クエリ 1 通の応答を読む（複数文なら途中の文の応答も同じ列に並ぶ）。
fn simple(s: &mut TcpStream, sql: &str) -> Vec<String> {
    send_simple_query(s, sql);
    cycle(s)
}

/// 単一文を送り、Tx の外で完了タグだけが返ることを確かめる。
fn ok(s: &mut TcpStream, sql: &str, tag: &str) {
    assert_eq!(
        simple(s, sql),
        [format!("C:{tag}"), "Z:I".to_string()],
        "{sql}"
    );
}

/// 無名の Parse／Bind／Execute を文ごとに送り、最後に Sync を 1 回送る。
fn extended(s: &mut TcpStream, sqls: &[&str]) -> Vec<String> {
    for sql in sqls {
        send_length_prefixed_message(s, b'P', &parse_body("", sql, 0));
        let mut bind = vec![0u8, 0u8];
        bind.extend_from_slice(&[0; 6]);
        send_length_prefixed_message(s, b'B', &bind);
        send_length_prefixed_message(s, b'E', &execute_body("", 0));
    }
    send_length_prefixed_message(s, b'S', b"");
    cycle(s)
}

fn warned(tag: &str) -> Vec<String> {
    vec![
        format!("N:WARNING:25P01:{WARNING}"),
        format!("C:{tag}"),
        "Z:I".to_string(),
    ]
}

fn rows(s: &mut TcpStream, sql: &str) -> Vec<String> {
    simple(s, sql)
        .into_iter()
        .filter(|m| m.starts_with("D:"))
        .collect()
}

#[test]
fn commit_and_rollback_outside_txn_warn_and_succeed() {
    let (mut s, _addr, _g) = connect();
    for (sql, tag) in FORMS {
        assert_eq!(simple(&mut s, sql), warned(tag), "simple {sql}");
        assert_eq!(extended(&mut s, &[sql]), warned(tag), "extended {sql}");
    }
}

#[test]
fn statements_after_leading_commit_or_rollback_in_section_run() {
    let (mut s, addr, _g) = connect();
    let mut other = other_connection(addr);
    for (i, (sql, tag)) in [("COMMIT", "COMMIT"), ("ROLLBACK", "ROLLBACK")]
        .into_iter()
        .enumerate()
    {
        let insert = format!("INSERT INTO t (id) VALUES ({i})");
        let got = extended(&mut s, &[sql, &insert]);
        let mut want = warned(tag);
        want.pop();
        want.extend(["C:INSERT 0 1".to_string(), "Z:I".to_string()]);
        assert_eq!(got, want, "{sql}");
    }
    assert_eq!(
        rows(&mut other, "SELECT id FROM t ORDER BY id LIMIT 10"),
        ["D:0", "D:1"]
    );
}

/// 別接続が writer を持つ間も待たずに成功し、行を変えない（writer を取りに行けば `55P03` になる）。
#[test]
fn commit_and_rollback_outside_txn_do_not_take_the_writer() {
    let (mut s, addr, _g) = connect();
    let mut holder = other_connection(addr);
    ok_in_txn(&mut holder, "BEGIN", "BEGIN");
    ok_in_txn(&mut holder, "INSERT INTO t (id) VALUES (7)", "INSERT 0 1");
    for (sql, tag) in FORMS {
        assert_eq!(simple(&mut s, sql), warned(tag), "simple {sql}");
        assert_eq!(extended(&mut s, &[sql]), warned(tag), "extended {sql}");
    }
    assert_eq!(
        simple(&mut s, "SELECT id FROM t LIMIT 10"),
        ["C:SELECT 0", "Z:I"]
    );
    ok(&mut holder, "ROLLBACK", "ROLLBACK");
}

fn ok_in_txn(s: &mut TcpStream, sql: &str, tag: &str) {
    assert_eq!(
        simple(s, sql),
        [format!("C:{tag}"), "Z:T".to_string()],
        "{sql}"
    );
}

// intentional: docs/design/wire-extended-query-bind-execute-sync.md
#[test]
fn rollback_after_irreversible_effect_stays_25p01() {
    let (mut s, _addr, _g) = connect();
    // 拡張: 区間 Tx に載らない DDL は自動コミット済みのため、破棄できたように見せない。
    let got = extended(&mut s, &["CREATE TABLE kept (id INTEGER)", "ROLLBACK"]);
    assert_eq!(got, ["C:CREATE TABLE", "E:25P01", "Z:I"]);
    assert_eq!(
        simple(&mut s, "SELECT id FROM kept LIMIT 1"),
        ["C:SELECT 0", "Z:I"]
    );
    // `COMMIT` は確定済みの効果と結果が一致するため成功。
    let got = extended(&mut s, &["CREATE TABLE kept2 (id INTEGER)", "COMMIT"]);
    let mut want = vec!["C:CREATE TABLE".to_string()];
    want.extend(warned("COMMIT"));
    assert_eq!(got, want);
    // 簡易: 宣言したカーソルは残るため拒否する。
    assert_eq!(
        simple(
            &mut s,
            "DECLARE c CURSOR WITH HOLD FOR SELECT id FROM t LIMIT 1; ROLLBACK"
        ),
        ["C:DECLARE CURSOR", "E:25P01", "Z:I"]
    );
    // 構文検証を通らない `ROLLBACK` は、`DECLARE` の後でもその文のエラーのまま。
    for (i, (rollback, sqlstate)) in [("ROLLBACK AND CHAIN", "0A000"), ("ROLLBACK foo", "42601")]
        .into_iter()
        .enumerate()
    {
        let sql = format!("DECLARE d{i} CURSOR WITH HOLD FOR SELECT id FROM t LIMIT 1; {rollback}");
        assert_eq!(
            simple(&mut s, &sql),
            [
                "C:DECLARE CURSOR".to_string(),
                format!("E:{sqlstate}"),
                "Z:I".to_string()
            ],
            "{rollback}"
        );
    }
}

/// シーケンスの前進は `ROLLBACK` の取り消し対象外のため、簡易・拡張とも警告つきで成功し、値は戻らない。
#[test]
fn rollback_after_sequence_advance_warns_and_keeps_the_value() {
    let (mut s, _addr, _g) = connect();
    ok(&mut s, "CREATE SEQUENCE sq", "CREATE SEQUENCE");
    let want = |value: &str| {
        let mut want = vec![format!("D:{value}"), "C:SELECT 1".to_string()];
        want.extend(warned("ROLLBACK"));
        want
    };
    for (sql, value) in [
        ("SELECT nextval('sq')", "1"),
        ("SELECT setval('sq', 10)", "10"),
    ] {
        assert_eq!(
            simple(&mut s, &format!("{sql}; ROLLBACK")),
            want(value),
            "simple {sql}"
        );
    }
    for (sql, value) in [
        ("SELECT nextval('sq')", "11"),
        ("SELECT setval('sq', 20)", "20"),
    ] {
        assert_eq!(
            extended(&mut s, &[sql, "ROLLBACK"]),
            want(value),
            "extended {sql}"
        );
    }
    assert_eq!(rows(&mut s, "SELECT lastval()"), ["D:20"]);
    assert_eq!(rows(&mut s, "SELECT nextval('sq')"), ["D:21"]);
}

/// 括弧で始まる集合演算（読み取り）は、後の `ROLLBACK` を妨げない。
#[test]
fn rollback_after_parenthesized_set_operation_warns_and_succeeds() {
    let (mut s, _addr, _g) = connect();
    ok(&mut s, "INSERT INTO t (id) VALUES (1)", "INSERT 0 1");
    let initial = timeout(&mut s);
    let query = "(SELECT id FROM t LIMIT 1) UNION (SELECT id FROM t LIMIT 1)";
    let read = ["D:1".to_string(), "C:SELECT 1".to_string()];
    let mut want = read.to_vec();
    want.extend(warned("ROLLBACK"));
    assert_eq!(simple(&mut s, &format!("{query}; ROLLBACK")), want);
    assert_eq!(extended(&mut s, &[query, "ROLLBACK"]), want);
    assert_eq!(unsynced_then_simple(&mut s, query, "ROLLBACK"), want);
    // 区間内の先行する `SET` は、後に集合演算があっても戻る。
    let mut want = vec!["C:SET".to_string()];
    want.extend(read);
    want.extend(warned("ROLLBACK"));
    let got = extended(&mut s, &["SET statement_timeout = 1111", query, "ROLLBACK"]);
    assert_eq!(got, want);
    assert_eq!(timeout(&mut s), initial);
}

fn timeout(s: &mut TcpStream) -> Vec<String> {
    rows(s, "SHOW statement_timeout")
}

#[test]
fn set_before_rollback_outside_txn_is_reverted_and_before_commit_is_kept() {
    let (mut s, _addr, _g) = connect();
    let initial = timeout(&mut s);
    for extended_protocol in [false, true] {
        let run = |s: &mut TcpStream, sqls: &[&str]| {
            if extended_protocol {
                extended(s, sqls)
            } else {
                simple(s, &sqls.join("; "))
            }
        };
        let got = run(&mut s, &["SET statement_timeout = 1111", "ROLLBACK"]);
        let mut want = vec!["C:SET".to_string()];
        want.extend(warned("ROLLBACK"));
        assert_eq!(got, want, "extended={extended_protocol}");
        assert_eq!(timeout(&mut s), initial, "extended={extended_protocol}");
    }
    let mut want = vec!["C:SET".to_string()];
    want.extend(warned("COMMIT"));
    let got = extended(&mut s, &["SET statement_timeout = 2222", "COMMIT"]);
    assert_eq!(got, want);
    let kept = timeout(&mut s);
    assert_ne!(kept, initial);
    // 区間内の `COMMIT` より後の `SET` だけが戻る。
    let got = extended(
        &mut s,
        &[
            "SET statement_timeout = 3333",
            "COMMIT",
            "SET statement_timeout = 4444",
            "ROLLBACK",
        ],
    );
    let notice = format!("N:WARNING:25P01:{WARNING}");
    assert_eq!(
        got,
        [
            "C:SET",
            notice.as_str(),
            "C:COMMIT",
            "C:SET",
            notice.as_str(),
            "C:ROLLBACK",
            "Z:I"
        ]
    );
    let after = timeout(&mut s);
    ok(&mut s, "SET statement_timeout = 3333", "SET");
    assert_eq!(after, timeout(&mut s));
    // 簡易クエリの `SET` → `COMMIT` は残る。
    let mut want = vec!["C:SET".to_string()];
    want.extend(warned("COMMIT"));
    assert_eq!(simple(&mut s, "SET statement_timeout = 5555; COMMIT"), want);
    let after = timeout(&mut s);
    ok(&mut s, "SET statement_timeout = 5555", "SET");
    assert_eq!(after, timeout(&mut s));
}

/// Sync を送らずに Execute し、続けて簡易クエリを送る。区間の応答（`Z` の前まで）と簡易クエリの応答が並ぶ。
fn unsynced_then_simple(s: &mut TcpStream, sql: &str, query: &str) -> Vec<String> {
    send_length_prefixed_message(s, b'P', &parse_body("", sql, 0));
    let mut bind = vec![0u8, 0u8];
    bind.extend_from_slice(&[0; 6]);
    send_length_prefixed_message(s, b'B', &bind);
    send_length_prefixed_message(s, b'E', &execute_body("", 0));
    send_simple_query(s, query);
    cycle(s)
}

#[test]
fn simple_rollback_before_sync_follows_the_section() {
    let (mut s, _addr, _g) = connect();
    let initial = timeout(&mut s);
    // 取り消せない効果は、割り込んだ `ROLLBACK` でも破棄できたように見せない。
    let cases: [(&str, &[&str]); 2] = [
        ("ROLLBACK", &["C:CREATE TABLE", "E:25P01", "Z:I"]),
        (
            "SELECT id FROM t LIMIT 1; ROLLBACK",
            &["C:CREATE TABLE", "C:SELECT 0", "E:25P01", "Z:I"],
        ),
    ];
    for (i, (query, want)) in cases.into_iter().enumerate() {
        let create = format!("CREATE TABLE kept{i} (id INTEGER)");
        assert_eq!(
            unsynced_then_simple(&mut s, &create, query),
            want,
            "{query}"
        );
        assert_eq!(
            simple(&mut s, &format!("SELECT id FROM kept{i} LIMIT 1")),
            ["C:SELECT 0", "Z:I"]
        );
    }
    // 区間内の `SET` は戻る。同じメッセージの 2 回目の `ROLLBACK` でも戻ったまま。
    for query in ["ROLLBACK", "ROLLBACK; ROLLBACK"] {
        let got = unsynced_then_simple(&mut s, "SET statement_timeout = 1111", query);
        let mut want = vec!["C:SET".to_string()];
        for _ in query.split(';') {
            want.extend(warned("ROLLBACK"));
            want.pop();
        }
        want.push("Z:I".to_string());
        assert_eq!(got, want, "{query}");
        assert_eq!(timeout(&mut s), initial, "{query}");
    }
    // 引き継ぎは直後の 1 通だけ。
    assert_eq!(
        unsynced_then_simple(
            &mut s,
            "CREATE TABLE kept9 (id INTEGER)",
            "SELECT id FROM t LIMIT 1",
        ),
        ["C:CREATE TABLE", "C:SELECT 0", "Z:I"]
    );
    assert_eq!(simple(&mut s, "ROLLBACK"), warned("ROLLBACK"));
}

// intentional: docs/design/wire-extended-query-bind-execute-sync.md
#[test]
fn rollback_followed_by_write_runs_and_write_before_commit_is_still_rejected() {
    let (mut s, _addr, _g) = connect();
    let mut want = warned("ROLLBACK");
    want.pop();
    want.extend(["C:INSERT 0 1".to_string(), "Z:I".to_string()]);
    assert_eq!(
        simple(&mut s, "ROLLBACK; INSERT INTO t (id) VALUES (1)"),
        want
    );
    for sql in [
        "INSERT INTO t (id) VALUES (2); COMMIT",
        "INSERT INTO t (id) VALUES (3); ROLLBACK",
    ] {
        assert_eq!(simple(&mut s, sql), ["E:0A000", "Z:I"], "{sql}");
    }
    assert_eq!(
        rows(&mut s, "SELECT id FROM t ORDER BY id LIMIT 10"),
        ["D:1"]
    );
}

/// 最後でない `COMMIT` を含む複数文は、Tx の外でも全体を拒否し、1 文も実行しない（1 メッセージの commit は
/// 高々 1 回）。割り込んだ区間があっても同じ。
// intentional: docs/design/wire-multi-statement.md
#[test]
fn non_final_commit_in_multi_statement_is_rejected_without_effect() {
    let (mut s, _addr, _g) = connect();
    let initial = timeout(&mut s);
    let declare = "DECLARE c CURSOR WITH HOLD FOR SELECT id FROM t LIMIT 1";
    for sql in [
        "COMMIT; ROLLBACK".to_string(),
        "SET statement_timeout = 1111; COMMIT; ROLLBACK".to_string(),
        "SET statement_timeout = 1111; COMMIT; SELECT id FROM nope LIMIT 1".to_string(),
        format!("{declare}; COMMIT; ROLLBACK"),
    ] {
        assert_eq!(simple(&mut s, &sql), ["E:0A000", "Z:I"], "{sql}");
        assert_eq!(timeout(&mut s), initial, "{sql}");
    }
    // カーソルは作られていないため、同じ名前を宣言できる。
    ok(&mut s, declare, "DECLARE CURSOR");
    assert_eq!(
        unsynced_then_simple(&mut s, "CREATE TABLE kept (id INTEGER)", "COMMIT; ROLLBACK"),
        ["C:CREATE TABLE", "E:0A000", "Z:I"]
    );
}

// intentional: docs/design/wire-extended-query-bind-execute-sync.md
#[test]
fn and_chain_outside_txn_is_still_rejected() {
    let (mut s, _addr, _g) = connect();
    for sql in ["COMMIT AND CHAIN", "ROLLBACK AND CHAIN"] {
        assert_eq!(simple(&mut s, sql), ["E:0A000", "Z:I"], "{sql}");
        assert_eq!(extended(&mut s, &[sql]), ["E:0A000", "Z:I"], "{sql}");
    }
}

/// `ROLLBACK` は Tx の外の `SET ROLE`／`RESET ROLE` を戻し、権限は開始時点より広くならない。
#[test]
fn rollback_restores_role_outside_txn() {
    const TENANT: &str = "tenant-a";
    let (core, _guard) = new_core("sql4540-role");
    let ctx = PolicyContext::with_visibilities(TENANT, [Visibility::Public, Visibility::Private])
        .expect("valid tenant");
    let run = |session: &mut SessionState, sql: &str| {
        if let Err(e) = core.execute_sql_in_session(&ctx, session, sql) {
            panic!("{sql}: {e}");
        }
    };
    let mut op = SessionState::default();
    op.allow_ddl();
    for sql in [
        "CREATE ROLE adm",
        "CREATE ROLE alice LOGIN",
        "CREATE ROLE other_r",
    ] {
        run(&mut op, sql);
    }
    // `adm`（作成順で 1）が表の所有者。`other_r` は `t` の権限を持たない。
    let mut owner = SessionState::default();
    owner.bind_role_ids(1, 1);
    owner.grant_bootstrap_all_privileges();
    owner.allow_ddl();
    for sql in [
        "GRANT other_r TO alice",
        "CREATE TABLE t (id BIGINT PRIMARY KEY)",
        "GRANT SELECT ON t TO alice",
    ] {
        run(&mut owner, sql);
    }
    let users = write_user_store_file(&[("alice", TENANT, "pw-alice")]);
    let addr = spawn_server_with_engine(&users, Arc::clone(&core));
    let mut s = authenticate_to_ready_for_query(addr, "alice", "pw-alice");
    let denied =
        |s: &mut TcpStream| simple(s, "SELECT id FROM t LIMIT 1").contains(&"E:42501".to_string());
    assert!(!denied(&mut s));

    let reverted = |tag: &str| {
        let mut want = vec![format!("C:{tag}")];
        want.extend(warned("ROLLBACK"));
        want
    };
    assert_eq!(
        simple(&mut s, "SET ROLE other_r; ROLLBACK"),
        reverted("SET")
    );
    assert!(!denied(&mut s));
    assert_eq!(
        extended(&mut s, &["SET ROLE other_r", "ROLLBACK"]),
        reverted("SET")
    );
    assert!(!denied(&mut s));

    ok(&mut s, "SET ROLE other_r", "SET");
    assert!(denied(&mut s));
    assert_eq!(simple(&mut s, "RESET ROLE; ROLLBACK"), reverted("RESET"));
    assert!(denied(&mut s));
    assert_eq!(
        extended(&mut s, &["RESET ROLE", "ROLLBACK"]),
        reverted("RESET")
    );
    assert!(denied(&mut s));
}
