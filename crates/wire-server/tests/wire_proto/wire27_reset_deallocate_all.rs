//! `RESET ALL` と `DEALLOCATE ALL` を wire の簡易・拡張クエリで受理すること、消えた準備済み文・残る
//! portal・`TimeZone` の通知・テナント境界（Issue #4575。WIRE-27・TASK-348 のポインタ。設計記録:
//! `docs/design/discard-all.md`）。サーバーはポート 0・一意な一時 DB で独立させる。

use crate::common;
use crate::temp_db;

use std::io::Read;
use std::net::TcpStream;
use std::sync::Arc;

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::storage::{Storage, Visibility};

use common::*;

const USERS: [(&str, &str, &str); 3] = [
    ("alice", "tenant-a", "pw-a"),
    ("bob", "tenant-b", "pw-b"),
    ("carol", "tenant-c", "pw-c"),
];

/// 3 テナント（各 1・2・3 行の `documents`）のサーバーを起動し、各テナントの接続を返す。
fn serve(label: &str) -> (Vec<TcpStream>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path(label);
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            "documents",
            vec![ColumnDef::new("body", ColumnType::Text, false)],
        ))
        .expect("create table");
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    for (n, (_, tenant, _)) in USERS.iter().enumerate() {
        let ctx =
            PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
                .expect("valid tenant");
        for i in 0..=n {
            let sql = format!(
                "INSERT INTO documents (id, body) VALUES ({}, 'r') USING OPERATION_ID 'seed-{tenant}-{i}'",
                i + 1
            );
            core.execute_sql_in_session(&ctx, &mut SessionState::default(), &sql)
                .expect("seed");
        }
    }
    let users = write_user_store_file(&USERS);
    let addr = spawn_server_with_engine(&users, core);
    let streams = USERS
        .iter()
        .map(|(u, _, p)| authenticate_to_ready_for_query(addr, u, p))
        .collect();
    (streams, guard)
}

fn connect(label: &str) -> (TcpStream, temp_db::CleanupGuard) {
    let (mut streams, guard) = serve(label);
    (streams.remove(0), guard)
}

/// `ReadyForQuery` まで読み、`C:タグ`・`D:先頭セル`・`E:SQLSTATE`・`S:名前=値`・`Z:状態` の列にする。
fn cycle(s: &mut TcpStream) -> Vec<String> {
    let mut out = Vec::new();
    loop {
        let mut head = [0u8; 5];
        s.read_exact(&mut head).expect("read head");
        let len = i32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
        let mut body = vec![0u8; len.saturating_sub(4)];
        s.read_exact(&mut body).expect("read body");
        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        match head[0] {
            b'E' => {
                let code = body
                    .split(|b| *b == 0)
                    .find_map(|f| f.strip_prefix(b"C"))
                    .map(text)
                    .unwrap_or_default();
                out.push(format!("E:{code}"));
            }
            b'C' => out.push(format!("C:{}", text(&body).trim_end_matches('\0'))),
            b'D' => out.push(format!("D:{}", text(body.get(6..).unwrap_or_default()))),
            b'S' => {
                let mut parts = body.split(|b| *b == 0).map(text);
                let name = parts.next().unwrap_or_default();
                out.push(format!("S:{name}={}", parts.next().unwrap_or_default()));
            }
            b'Z' => {
                out.push(format!("Z:{}", body[0] as char));
                return out;
            }
            _ => {}
        }
    }
}

fn simple(s: &mut TcpStream, sql: &str) -> Vec<String> {
    send_simple_query(s, sql);
    cycle(s)
}

fn ok(s: &mut TcpStream, sql: &str) -> Vec<String> {
    let got = simple(s, sql);
    assert!(got.iter().all(|m| !m.starts_with("E:")), "{sql}: {got:?}");
    got
}

fn errored(got: &[String], code: &str) {
    assert!(got.contains(&format!("E:{code}")), "{code}: {got:?}");
}

fn data(got: Vec<String>) -> Vec<String> {
    got.into_iter().filter(|m| m.starts_with("D:")).collect()
}

fn show(s: &mut TcpStream, name: &str) -> Vec<String> {
    data(ok(s, &format!("SHOW {name}")))
}

fn parse(s: &mut TcpStream, name: &str, sql: &str) {
    send_length_prefixed_message(s, b'P', &parse_body(name, sql, 0));
}

fn bind(s: &mut TcpStream, portal: &str, stmt: &str) {
    send_length_prefixed_message(s, b'B', &bind_body(portal, stmt));
}

fn execute(s: &mut TcpStream, portal: &str) {
    send_length_prefixed_message(s, b'E', &execute_body(portal, 0));
}

fn close_statement(s: &mut TcpStream, name: &str) {
    let mut body = vec![b'S'];
    body.extend_from_slice(name.as_bytes());
    body.push(0);
    send_length_prefixed_message(s, b'C', &body);
}

fn sync(s: &mut TcpStream) -> Vec<String> {
    send_length_prefixed_message(s, b'S', b"");
    cycle(s)
}

fn extended(s: &mut TcpStream, sqls: &[&str]) -> Vec<String> {
    for sql in sqls {
        parse(s, "", sql);
        bind(s, "", "");
        execute(s, "");
    }
    sync(s)
}

/// 存在しない準備済み文への Bind の SQLSTATE（`DEALLOCATE ALL` で消えた文も同じ）。
const UNKNOWN_STATEMENT: &str = "08P01";
/// 閉じた portal への Execute の SQLSTATE。
const UNKNOWN_PORTAL: &str = "08P01";

#[test]
fn simple_and_extended_return_the_pg_tags() {
    let (mut s, _g) = connect("wire27-reset-dealloc-tags");
    assert_eq!(ok(&mut s, "RESET ALL"), ["C:RESET", "Z:I"]);
    for sql in ["DEALLOCATE ALL", "deallocate prepare all;"] {
        assert_eq!(ok(&mut s, sql), ["C:DEALLOCATE ALL", "Z:I"], "{sql}");
    }
    assert_eq!(
        extended(&mut s, &["RESET ALL", "DEALLOCATE ALL"]),
        ["C:RESET", "C:DEALLOCATE ALL", "Z:I"]
    );
    ok(&mut s, "BEGIN");
    assert_eq!(ok(&mut s, "DEALLOCATE ALL"), ["C:DEALLOCATE ALL", "Z:T"]);
    assert_eq!(ok(&mut s, "RESET ALL"), ["C:RESET", "Z:T"]);
    errored(&simple(&mut s, "SELECT id FROM missing"), "42P01");
    errored(&simple(&mut s, "RESET ALL"), "25P02");
    errored(&simple(&mut s, "DEALLOCATE ALL"), "25P02");
}

#[test]
fn time_zone_is_reported_only_when_reset_all_changes_it() {
    let (mut s, _g) = connect("wire27-reset-tz");
    ok(&mut s, "SET TIME ZONE 'Asia/Tokyo'");
    assert_eq!(
        ok(&mut s, "RESET ALL"),
        ["C:RESET", "S:TimeZone=UTC", "Z:I"]
    );
    assert_eq!(ok(&mut s, "RESET ALL"), ["C:RESET", "Z:I"]);
}

#[test]
fn reset_all_is_reverted_when_a_later_statement_fails() {
    let (mut s, _g) = connect("wire27-reset-revert");
    let initial = show(&mut s, "statement_timeout");
    ok(&mut s, "SET statement_timeout = 1111");
    let changed = show(&mut s, "statement_timeout");
    errored(
        &simple(&mut s, "RESET ALL; SELECT id FROM missing"),
        "42P01",
    );
    assert_eq!(show(&mut s, "statement_timeout"), changed);
    errored(
        &extended(&mut s, &["RESET ALL", "SELECT id FROM missing"]),
        "42P01",
    );
    assert_eq!(show(&mut s, "statement_timeout"), changed);
    ok(&mut s, "SELECT id FROM documents; RESET ALL");
    assert_eq!(show(&mut s, "statement_timeout"), initial);
}

#[test]
fn deallocate_all_removes_named_statements_and_keeps_bound_portals() {
    let (mut s, _g) = connect("wire27-dealloc-portal");
    ok(&mut s, "BEGIN");
    parse(&mut s, "keep", "SELECT id FROM documents");
    bind(&mut s, "bound", "keep");
    parse(&mut s, "", "DEALLOCATE ALL");
    bind(&mut s, "", "");
    execute(&mut s, "");
    execute(&mut s, "bound");
    let got = sync(&mut s);
    assert!(got.iter().all(|m| !m.starts_with("E:")), "{got:?}");
    assert_eq!(data(got).len(), 1);
    // 無名の文は残り、名前付きの文は消える。同じ名前で解析し直せる。
    bind(&mut s, "", "");
    execute(&mut s, "");
    assert_eq!(sync(&mut s), ["C:DEALLOCATE ALL", "Z:T"]);
    bind(&mut s, "p", "keep");
    errored(&sync(&mut s), UNKNOWN_STATEMENT);
    ok(&mut s, "ROLLBACK");
    parse(&mut s, "keep", "SELECT id FROM documents");
    assert_eq!(sync(&mut s), ["Z:I"]);
}

/// `DEALLOCATE ALL` の後も残る portal は、消えた文の名前への `Close(S)` に巻き込まれない（PG17 と同じ）。
#[test]
fn closing_a_name_after_deallocate_all_keeps_the_older_portal() {
    let (mut s, _g) = connect("wire27-dealloc-close");
    for reparse in [false, true] {
        ok(&mut s, "BEGIN");
        parse(&mut s, "s1", "SELECT id FROM documents");
        bind(&mut s, "p1", "s1");
        parse(&mut s, "", "DEALLOCATE ALL");
        bind(&mut s, "", "");
        execute(&mut s, "");
        // 無名の文に由来する portal は、この後の `Close(S, "s1")` の対象外のまま。
        parse(&mut s, "", "SELECT id FROM documents");
        bind(&mut s, "anon", "");
        if reparse {
            parse(&mut s, "s1", "SELECT id FROM documents");
            bind(&mut s, "p2", "s1");
        }
        close_statement(&mut s, "s1");
        execute(&mut s, "p1");
        execute(&mut s, "anon");
        let got = sync(&mut s);
        assert!(
            got.iter().all(|m| !m.starts_with("E:")),
            "reparse={reparse}: {got:?}"
        );
        assert_eq!(data(got).len(), 2, "reparse={reparse}");
        if reparse {
            // 同じ名前で解析し直した文の portal は、従来どおり `Close(S)` で閉じる。
            execute(&mut s, "p2");
            errored(&sync(&mut s), UNKNOWN_PORTAL);
        }
        ok(&mut s, "ROLLBACK");
    }
}

#[test]
fn deallocate_all_survives_rollback_and_later_failures() {
    let (mut s, _g) = connect("wire27-dealloc-rollback");
    type Failure = fn(&mut TcpStream);
    let failures: [(&str, Failure); 3] = [
        ("rollback", |s| {
            ok(s, "BEGIN");
            ok(s, "DEALLOCATE ALL");
            ok(s, "ROLLBACK");
        }),
        ("multi statement", |s| {
            errored(
                &simple(s, "DEALLOCATE ALL; SELECT id FROM missing"),
                "42P01",
            );
        }),
        ("section", |s| {
            errored(
                &extended(s, &["DEALLOCATE ALL", "SELECT id FROM missing"]),
                "42P01",
            );
        }),
    ];
    for (label, run) in failures {
        parse(&mut s, "gone", "SELECT id FROM documents");
        assert_eq!(sync(&mut s), ["Z:I"], "{label}");
        run(&mut s);
        bind(&mut s, "p", "gone");
        errored(&sync(&mut s), UNKNOWN_STATEMENT);
    }
}

// intentional: docs/design/discard-all.md
#[test]
fn a_rejected_deallocate_keeps_the_statements() {
    let (mut s, _g) = connect("wire27-dealloc-rejected");
    parse(&mut s, "keep", "SELECT id FROM documents");
    assert_eq!(sync(&mut s), ["Z:I"]);
    errored(&simple(&mut s, "DEALLOCATE keep"), "0A000");
    errored(&simple(&mut s, "DO $$ BEGIN RESET ALL; END $$"), "0A000");
    bind(&mut s, "p", "keep");
    execute(&mut s, "p");
    assert_eq!(data(sync(&mut s)).len(), 1);
}

#[test]
fn both_work_with_a_temp_table_and_a_changed_search_path() {
    let (mut s, _g) = connect("wire27-reset-dealloc-temp");
    ok(&mut s, "CREATE TEMP TABLE tt (a INTEGER)");
    for is_extended in [false, true] {
        ok(&mut s, "SET search_path TO pg_temp");
        let got = if is_extended {
            extended(&mut s, &["DEALLOCATE ALL", "RESET ALL"])
        } else {
            ok(&mut s, "DEALLOCATE ALL; RESET ALL")
        };
        assert_eq!(
            got,
            ["C:DEALLOCATE ALL", "C:RESET", "Z:I"],
            "extended={is_extended}"
        );
        ok(&mut s, "SELECT a FROM tt");
    }
}

/// Sync せずに拡張命令を送り、Flush で応答を受け取る（直後の簡易クエリが区間へ割り込む）。
fn execute_without_sync(s: &mut TcpStream, sqls: &[&str]) {
    for sql in sqls {
        parse(s, "", sql);
        bind(s, "", "");
        execute(s, "");
    }
    send_length_prefixed_message(s, b'H', b"");
    for sql in sqls {
        loop {
            let mut head = [0u8; 5];
            s.read_exact(&mut head).expect("read head");
            let len = i32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
            let mut body = vec![0u8; len.saturating_sub(4)];
            s.read_exact(&mut body).expect("read body");
            assert_ne!(head[0], b'E', "{sql}: {body:?}");
            if matches!(head[0], b'C' | b'I' | b's') {
                break;
            }
        }
    }
}

const INSERT: &str = "INSERT INTO documents (id, body) VALUES (50, 'x') USING OPERATION_ID 'i50'";

#[test]
fn interrupting_discard_all_follows_the_prior_executes() {
    let (mut s, _g) = connect("wire27-interrupt-discard");
    // 先行 Execute が無い・区間が終わっている・直前の簡易クエリが引き継ぎ済みなら成功する。
    parse(&mut s, "", "SELECT id FROM documents");
    bind(&mut s, "", "");
    ok(&mut s, "DISCARD ALL");
    sync(&mut s);
    for sqls in [
        &["BEGIN", "COMMIT"][..],
        &["SELECT id FROM documents", "COMMIT"],
        &["DISCARD ALL"],
    ] {
        execute_without_sync(&mut s, sqls);
        ok(&mut s, "DISCARD ALL");
        sync(&mut s);
    }
    ok(&mut s, "BEGIN");
    execute_without_sync(&mut s, &["COMMIT"]);
    ok(&mut s, "DISCARD ALL");
    sync(&mut s);
    execute_without_sync(&mut s, &["SELECT id FROM documents"]);
    ok(&mut s, "SELECT id FROM documents");
    ok(&mut s, "DISCARD ALL");
    sync(&mut s);
    // 先行 Execute があれば 25001。
    for (sqls, sql) in [
        (&["SELECT id FROM documents"][..], "DISCARD ALL"),
        (
            &["BEGIN", "COMMIT", "SELECT id FROM documents"],
            "DISCARD ALL",
        ),
        (&["SELECT id FROM documents"], "SELECT 1; DISCARD ALL"),
        // 空文を除くと 1 文になる形も同じ。
        (&["SELECT id FROM documents"], "DISCARD ALL;;"),
        (&["SELECT id FROM documents"], ";DISCARD ALL"),
    ] {
        execute_without_sync(&mut s, sqls);
        errored(&simple(&mut s, sql), "25001");
        sync(&mut s);
    }
    // 構文が正しくない形は `25001` でなく構文エラー。
    for sql in ["DISCARD ALL foo", ";DISCARD ALL foo"] {
        execute_without_sync(&mut s, &["SELECT id FROM documents"]);
        errored(&simple(&mut s, sql), "42601");
        sync(&mut s);
    }
    // 開いた Tx の中は失敗状態になる。
    execute_without_sync(&mut s, &["BEGIN"]);
    let got = simple(&mut s, "DISCARD ALL");
    errored(&got, "25001");
    assert!(got.contains(&"Z:E".to_string()), "{got:?}");
    sync(&mut s);
    ok(&mut s, "ROLLBACK");
}

// intentional: docs/design/discard-all.md
#[test]
fn interrupting_discard_all_cancels_the_section_write() {
    let (mut s, _g) = connect("wire27-interrupt-insert");
    execute_without_sync(&mut s, &[INSERT]);
    errored(&simple(&mut s, "DISCARD ALL"), "25001");
    sync(&mut s);
    assert_eq!(data(ok(&mut s, "SELECT id FROM documents")).len(), 1);
    // 区間 Tx が生きていても、空文を足した形と後続の文がある形は `25001`。
    for sql in ["DISCARD ALL;;", ";DISCARD ALL", "DISCARD ALL; SELECT 1"] {
        execute_without_sync(&mut s, &[INSERT]);
        errored(&simple(&mut s, sql), "25001");
        sync(&mut s);
    }
    // 区間 Tx が生きている間の `RESET ALL` は、他の簡易クエリと同じ `0A000`（既存の差）。
    execute_without_sync(&mut s, &[INSERT]);
    errored(&simple(&mut s, "RESET ALL"), "0A000");
    sync(&mut s);
}

#[test]
fn interrupting_reset_and_deallocate_succeed_without_a_section_transaction() {
    let (mut s, _g) = connect("wire27-interrupt-reset");
    let initial = show(&mut s, "statement_timeout");
    for sql in ["RESET ALL", "DEALLOCATE ALL"] {
        execute_without_sync(&mut s, &["SELECT id FROM documents"]);
        ok(&mut s, sql);
        sync(&mut s);
    }
    ok(&mut s, "SET statement_timeout = 1111");
    let before = show(&mut s, "statement_timeout");
    execute_without_sync(&mut s, &["SET statement_timeout = 2222"]);
    errored(
        &simple(&mut s, "RESET ALL; SELECT id FROM missing"),
        "42P01",
    );
    sync(&mut s);
    assert_eq!(show(&mut s, "statement_timeout"), before);
    execute_without_sync(&mut s, &["SET statement_timeout = 2222"]);
    ok(&mut s, "RESET ALL");
    sync(&mut s);
    assert_eq!(show(&mut s, "statement_timeout"), initial);
}

#[test]
fn a_rollback_after_extended_discard_all_does_not_restore_anything() {
    let (mut s, _g) = connect("wire27-discard-then-rollback");
    ok(&mut s, "SET statement_timeout = 1111");
    let got = extended(&mut s, &["DISCARD ALL", "ROLLBACK"]);
    assert!(got.iter().all(|m| !m.starts_with("E:")), "{got:?}");
    assert_eq!(show(&mut s, "statement_timeout"), ["D:0"]);
}

#[test]
fn three_tenants_see_only_their_own_rows_after_both() {
    let (mut streams, _g) = serve("wire27-reset-dealloc-tenants");
    for (i, s) in streams.iter_mut().enumerate() {
        ok(s, "SET row_security = off");
        ok(s, "RESET ALL");
        ok(s, "DEALLOCATE ALL");
        assert_eq!(data(ok(s, "SELECT id FROM documents")).len(), i + 1);
    }
}
