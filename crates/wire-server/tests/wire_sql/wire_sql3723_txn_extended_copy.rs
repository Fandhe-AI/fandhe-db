//! DDL を積んだ明示 Tx での拡張クエリ（Parse／Bind／Execute）の `COPY` を、生バイトのクライアント越しに固定する
//! （SQL-80・WIRE-17・WIRE-20・WIRE-21 のポインタ、Issue #3723。親 #3696。
//! 設計記録: `docs/design/explicit-transaction.md`「#3723 の実装記録」）。
//!
//! engine 側の `sql3723_txn_extended_copy`（in-process）が確定済みオラクルで、本ファイルは同じ観測を wire 越しに確かめる。
//! 比べるのは応答の列（`CopyInResponse`・`CopyOutResponse` の有無・データ行・コマンドタグ・SQLSTATE・`ReadyForQuery` の状態）。
//! 簡易クエリと拡張クエリの一致、従来どおりの拒否（`0A000`・`CopyInResponse` を送らず `E`）、Bind の後に DDL が入った
//! portal の拒否、他テナントの名前が存在の有無で変わらないことを固定する。
//! サーバーはポート 0・一意な一時 DB で独立させる。

use crate::common;
use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

pub(crate) fn serve(label: &str) -> (std::net::SocketAddr, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path(label);
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    let users_path = write_user_store_file(&[
        ("alice", "tenant-a", "pw-alice"),
        ("bob", "tenant-b", "pw-bob"),
        ("carol", "tenant-c", "pw-carol"),
    ]);
    let addr = spawn_server_with_engine_ddl_users(&users_path, core, &["alice", "bob", "carol"]);
    (addr, guard)
}

pub(crate) fn connect(addr: std::net::SocketAddr, user: &str) -> TcpStream {
    authenticate_to_ready_for_query(addr, user, &format!("pw-{user}"))
}

/// 1 回の問い合わせに対する応答の全体（`ReadyForQuery` まで）。
#[derive(Debug, PartialEq, Clone, Default)]
pub(crate) struct Resp {
    pub(crate) tags: Vec<String>,
    /// `COPY TO` のデータ行（`CopyData` の本文）。
    pub(crate) out_rows: Vec<String>,
    /// 最初の ErrorResponse の SQLSTATE とメッセージ。
    pub(crate) err: Option<(String, String)>,
    pub(crate) copy_in: bool,
    pub(crate) copy_out: bool,
    pub(crate) status: u8,
}

fn error_fields(body: &[u8]) -> (String, String) {
    let (mut code, mut msg) = (String::new(), String::new());
    let mut rest = body;
    while let Some((&kind, tail)) = rest.split_first() {
        if kind == 0 {
            break;
        }
        let end = tail.iter().position(|b| *b == 0).expect("terminated field");
        let value = String::from_utf8_lossy(&tail[..end]).to_string();
        match kind {
            b'C' => code = value,
            b'M' => msg = value,
            _ => {}
        }
        rest = &tail[end + 1..];
    }
    (code, msg)
}

/// `ReadyForQuery` まで読む。`CopyInResponse` を受けたら `data` を送って `CopyDone`。copy-in の完了後に
/// `resync` なら Sync をもう 1 つ送る（copy-in 中に届いた最初の Sync は無視されるため）。
fn read_resp(s: &mut TcpStream, data: Option<&[u8]>, resync: bool) -> Resp {
    let mut r = Resp::default();
    loop {
        let (kind, body) = read_message(s);
        match kind {
            b'C' => {
                r.tags
                    .push(String::from_utf8_lossy(&body[..body.len() - 1]).to_string());
                if r.copy_in && resync {
                    send_length_prefixed_message(s, b'S', b"");
                }
            }
            b'E' => {
                r.err.get_or_insert_with(|| error_fields(&body));
                // COPY の取り込み中に失敗した拡張クエリは、最初の Sync が無視されるためもう 1 つの Sync を待つ。
                if r.copy_in && resync {
                    send_length_prefixed_message(s, b'S', b"");
                }
            }
            b'G' => {
                r.copy_in = true;
                let d = data.expect("CopyInResponse must not be sent");
                send_length_prefixed_message(s, b'd', d);
                send_length_prefixed_message(s, b'c', b"");
            }
            b'H' => r.copy_out = true,
            b'd' => r
                .out_rows
                .push(String::from_utf8_lossy(&body).trim_end().replace('\t', "|")),
            b'Z' => {
                r.status = *body.last().expect("status");
                return r;
            }
            _ => {}
        }
    }
}

/// 簡易クエリ。
pub(crate) fn simple(s: &mut TcpStream, sql: &str, data: Option<&[u8]>) -> Resp {
    send_simple_query(s, sql);
    read_resp(s, data, false)
}

/// 拡張クエリ（Parse・Bind・Execute・Sync）。
pub(crate) fn extended(s: &mut TcpStream, sql: &str, data: Option<&[u8]>) -> Resp {
    send_length_prefixed_message(s, b'P', &parse_body("", sql, 0));
    send_length_prefixed_message(s, b'B', &bind_body("", ""));
    send_length_prefixed_message(s, b'E', &execute_body("", 0));
    send_length_prefixed_message(s, b'S', b"");
    read_resp(s, data, true)
}

pub(crate) fn ok(s: &mut TcpStream, sql: &str, tag: &str, status: u8) {
    let r = simple(s, sql, None);
    assert_eq!(r.err, None, "{sql}");
    assert_eq!(r.tags, [tag], "{sql}");
    assert_eq!(r.status, status, "{sql}");
}

pub(crate) fn count_rows(s: &mut TcpStream, table: &str) -> Result<usize, String> {
    send_simple_query(s, &format!("SELECT id FROM {table}"));
    let mut n = 0;
    let mut err = None;
    loop {
        let (kind, body) = read_message(s);
        match kind {
            b'D' => n += 1,
            b'E' => err = Some(error_fields(&body).0),
            b'Z' => return err.map_or(Ok(n), Err),
            _ => {}
        }
    }
}

pub(crate) const CREATE_T: &str = "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT);";
const COPY_FROM: &str = "COPY t (id, body) FROM STDIN USING OPERATION_ID 'w3723-1'";
const DATA: &[u8] = b"1\ta\n2\tb\n";

/// 簡易クエリと拡張クエリで、同じ DDL（索引・列の追加・同じ Tx で作った表）の後の `COPY FROM`・`COPY TO` の応答の列が
/// 一致し、COMMIT 後・ROLLBACK 後の行数も一致する。
#[test]
fn extended_copy_responses_match_the_simple_query_after_ddl() {
    let worlds: [(&str, &[&str], &str, &str); 3] = [
        (
            "index",
            &[CREATE_T],
            "CREATE INDEX t_body ON t (body);",
            "COPY t (id, body) FROM STDIN USING OPERATION_ID 'w3723-i'",
        ),
        (
            "add-column",
            &[CREATE_T],
            "ALTER TABLE t ADD COLUMN extra INTEGER;",
            "COPY t (id, body, extra) FROM STDIN USING OPERATION_ID 'w3723-c'",
        ),
        (
            "create-table",
            &[],
            CREATE_T,
            "COPY t (id, body) FROM STDIN USING OPERATION_ID 'w3723-n'",
        ),
    ];
    for (name, setup, ddl, copy_from) in worlds {
        for commit in [true, false] {
            let mut results = Vec::new();
            for use_extended in [false, true] {
                let (addr, _g) = serve(&format!("wire-sql3723-{name}-{commit}-{use_extended}"));
                let mut a = connect(addr, "alice");
                for s in setup {
                    ok(&mut a, s, "CREATE TABLE", b'I');
                }
                ok(&mut a, "BEGIN;", "BEGIN", b'T');
                let r = simple(&mut a, ddl, None);
                assert_eq!(r.err, None, "{name}: {ddl}");
                let data: &[u8] = if name == "add-column" {
                    b"1\ta\t5\n2\tb\t6\n"
                } else {
                    DATA
                };
                let run = if use_extended { extended } else { simple };
                let from = run(&mut a, copy_from, Some(data));
                let to = run(&mut a, "COPY t TO STDOUT", None);
                let end = simple(&mut a, if commit { "COMMIT;" } else { "ROLLBACK;" }, None);
                results.push((from, to, end, count_rows(&mut a, "t")));
            }
            assert_eq!(
                results[0], results[1],
                "{name} commit={commit}: simple and extended must agree"
            );
            let (from, to, end, rows) = &results[1];
            assert!(from.copy_in && from.err.is_none(), "{name}: {from:?}");
            assert_eq!(from.tags, ["COPY 2"], "{name}");
            assert_eq!(from.status, b'T', "{name}");
            assert!(to.copy_out, "{name}");
            assert_eq!(to.tags, ["COPY 2"], "{name}");
            assert_eq!(end.status, b'I', "{name}");
            let want = if commit {
                Ok(2)
            } else if setup.is_empty() {
                Err("42P01".to_string())
            } else {
                Ok(0)
            };
            assert_eq!(rows, &want, "{name} commit={commit}");
        }
    }
}

/// `CopyFail` は `22000`・`E` で、続く `COMMIT` は `25P02`（簡易クエリと同じ）。
#[test]
fn extended_copy_fail_after_ddl_aborts_the_transaction() {
    let (addr, _g) = serve("wire-sql3723-copy-fail");
    let mut a = connect(addr, "alice");
    ok(&mut a, "BEGIN;", "BEGIN", b'T');
    ok(&mut a, CREATE_T, "CREATE TABLE", b'T');
    send_length_prefixed_message(&mut a, b'P', &parse_body("", COPY_FROM, 0));
    send_length_prefixed_message(&mut a, b'B', &bind_body("", ""));
    send_length_prefixed_message(&mut a, b'E', &execute_body("", 0));
    send_length_prefixed_message(&mut a, b'H', b"");
    loop {
        let (kind, _) = read_message(&mut a);
        if kind == b'G' {
            break;
        }
    }
    send_length_prefixed_message(&mut a, b'd', b"1\ta\n");
    send_length_prefixed_message(&mut a, b'f', b"abort\0");
    let (kind, body) = read_message(&mut a);
    assert_eq!(kind, b'E');
    assert_eq!(error_fields(&body).0, "22000");
    send_length_prefixed_message(&mut a, b'S', b"");
    assert_eq!(read_ready_for_query_status(&mut a), b'E');
    let r = simple(&mut a, "COMMIT;", None);
    assert_eq!(r.err.map(|e| e.0), Some("25P02".to_string()));
    ok(&mut a, "ROLLBACK;", "ROLLBACK", b'I');
}

/// 従来どおり拒否する形（関数の DDL を含む guarded の混在。権限・ポリシーだけの混在は Issue #4345、`dropped` は Issue #4046、
/// SCHEMA 配下の表の作成は Issue #4034 で受理に変えた。`CREATE SCHEMA` だけの Tx は Issue #3748 で受理）は `0A000`。`CopyInResponse` を
/// 送らず Tx は `E` になり、行は残らない。
// tracked: #4350
#[test]
fn extended_copy_after_unwired_ddl_is_rejected_over_the_wire() {
    let cases: [(&str, &[&str], &[&str]); 1] = [(
        "guarded",
        &["CREATE FUNCTION f3723() RETURNS INT LANGUAGE sql AS $$ SELECT 1 $$;"],
        &["CREATE ROLE rx;", "DROP FUNCTION f3723;"],
    )];
    for (name, setup, ddl) in cases {
        let (addr, _g) = serve(&format!("wire-sql3723-rej-{name}"));
        let mut a = connect(addr, "alice");
        ok(&mut a, CREATE_T, "CREATE TABLE", b'I');
        for s in setup {
            let r = simple(&mut a, s, None);
            assert_eq!(r.err, None, "{name}: {s}");
        }
        ok(&mut a, "BEGIN;", "BEGIN", b'T');
        for d in ddl {
            let r = simple(&mut a, d, None);
            assert_eq!(r.err, None, "{name}: {d}");
        }
        // `CopyInResponse` を受けると panic する（`data` が `None`）。
        let r = extended(&mut a, COPY_FROM, None);
        assert_eq!(r.err.map(|e| e.0), Some("0A000".to_string()), "{name}");
        assert!(!r.copy_in, "{name}");
        assert_eq!(r.status, b'E', "{name}");
        ok(&mut a, "ROLLBACK;", "ROLLBACK", b'I');
        assert_eq!(count_rows(&mut a, "t"), Ok(0), "{name}");
    }
}

/// Bind の後に同じ Tx で DDL が入った portal（名前付き。無名の portal は簡易クエリで消える）は、Execute で `0A000`（Bind し直しを促す）。`CopyInResponse` を送らず、
/// 宛先に行は残らない。
// intentional: docs/design/explicit-transaction.md
// 意図的な差の記録は同ファイルの「#3822 の実装記録」。
#[test]
fn extended_copy_portal_bound_before_more_ddl_is_rejected_over_the_wire() {
    let (addr, _g) = serve("wire-sql3723-stale");
    let mut a = connect(addr, "alice");
    ok(&mut a, CREATE_T, "CREATE TABLE", b'I');
    ok(&mut a, "BEGIN;", "BEGIN", b'T');
    ok(
        &mut a,
        "CREATE INDEX t_a ON t (body);",
        "CREATE INDEX",
        b'T',
    );
    send_length_prefixed_message(&mut a, b'P', &parse_body("", COPY_FROM, 0));
    send_length_prefixed_message(&mut a, b'B', &bind_body("p1", ""));
    send_length_prefixed_message(&mut a, b'S', b"");
    let r = read_resp(&mut a, None, true);
    assert_eq!(r.err, None);
    assert_eq!(r.status, b'T');
    ok(
        &mut a,
        "CREATE INDEX t_b ON t (id, body);",
        "CREATE INDEX",
        b'T',
    );
    send_length_prefixed_message(&mut a, b'E', &execute_body("p1", 0));
    send_length_prefixed_message(&mut a, b'S', b"");
    let r = read_resp(&mut a, None, true);
    let (code, msg) = r.err.expect("stale portal");
    assert_eq!(code, "0A000");
    assert!(msg.contains("bind it again"), "{msg}");
    assert!(!r.copy_in);
    assert_eq!(r.status, b'E');
    ok(&mut a, "ROLLBACK;", "ROLLBACK", b'I');
    assert_eq!(count_rows(&mut a, "t"), Ok(0));
}

/// bob だけが SCHEMA `hidden`・表 `hidden.secret` を持つ世界と、誰も持たない世界で、alice の DDL 済みの Tx の拡張クエリの
/// `COPY hidden.secret` の応答（SQLSTATE・文言・`ReadyForQuery` の状態）が一致する（存在を漏らさない）。
#[test]
fn extended_copy_naming_another_tenants_table_looks_missing_over_the_wire() {
    let mut transcripts = Vec::new();
    for bob_has_it in [true, false] {
        let (addr, _g) = serve(&format!("wire-sql3723-tenant-{bob_has_it}"));
        if bob_has_it {
            let mut b = connect(addr, "bob");
            ok(&mut b, "CREATE SCHEMA hidden;", "CREATE SCHEMA", b'I');
            ok(
                &mut b,
                "CREATE TABLE hidden.secret (x INTEGER, id BIGINT);",
                "CREATE TABLE",
                b'I',
            );
        }
        let mut a = connect(addr, "alice");
        ok(&mut a, "BEGIN;", "BEGIN", b'T');
        ok(&mut a, CREATE_T, "CREATE TABLE", b'T');
        let r = extended(
            &mut a,
            "COPY hidden.secret (x, id) FROM STDIN USING OPERATION_ID 'w3723-x'",
            None,
        );
        assert!(!r.copy_in);
        transcripts.push(r);
    }
    assert_eq!(
        transcripts[0], transcripts[1],
        "response must not depend on bob"
    );
    let (code, _) = transcripts[0].err.clone().expect("rejected");
    assert_eq!(code, "3F000");
}

/// 行の中身（`D` の本文を連結した文字列）。`Err` は SQLSTATE。
fn cells(s: &mut TcpStream, sql: &str) -> Result<Vec<String>, String> {
    send_simple_query(s, sql);
    let mut rows = Vec::new();
    let mut err = None;
    loop {
        let (kind, body) = read_message(s);
        match kind {
            b'D' => rows.push(String::from_utf8_lossy(&body).to_string()),
            b'E' => err = Some(error_fields(&body).0),
            b'Z' => return err.map_or(Ok(rows), Err),
            _ => {}
        }
    }
}

/// bob（SCHEMA `bsch` の `secret_b`）・carol（SCHEMA `csch` の `secret_c`）が 1 行ずつ持つ世界を作る。
fn seed_other_schemas(addr: std::net::SocketAddr) {
    for (user, schema, table) in [("bob", "bsch", "secret_b"), ("carol", "csch", "secret_c")] {
        let mut c = connect(addr, user);
        ok(
            &mut c,
            &format!("CREATE SCHEMA {schema};"),
            "CREATE SCHEMA",
            b'I',
        );
        ok(
            &mut c,
            &format!("CREATE TABLE {schema}.{table} (x INTEGER, id BIGINT);"),
            "CREATE TABLE",
            b'I',
        );
        ok(
            &mut c,
            &format!("INSERT INTO {schema}.{table} VALUES (7, 7);"),
            "INSERT 0 1",
            b'I',
        );
    }
}

/// bob・carol の SCHEMA 配下の表が 1 行のまま変わらず、alice からは SCHEMA ごと存在しない（`3F000`）。
fn assert_other_schemas_untouched(addr: std::net::SocketAddr, a: &mut TcpStream, label: &str) {
    for (user, qualified) in [("bob", "bsch.secret_b"), ("carol", "csch.secret_c")] {
        let mut c = connect(addr, user);
        let sql = format!("SELECT x, id FROM {qualified}");
        assert_eq!(
            cells(&mut c, &sql).map(|r| r.len()),
            Ok(1),
            "{label}: {qualified}"
        );
        assert_eq!(
            cells(a, &sql),
            Err("3F000".to_string()),
            "{label}: {qualified}"
        );
    }
}

/// 3 テナントの越境（SCHEMA 修飾）。他テナントの SCHEMA 配下の表を `schema.table` で指す alice の DDL 済みの Tx の
/// 拡張クエリの `COPY` は `3F000`（`CopyInResponse` なし）で、誰も持たない世界・autocommit の世界と応答が一致し、
/// bob・carol の表の行は変わらない。
#[test]
fn extended_copy_naming_other_tenants_schema_qualified_is_3f000_over_the_wire() {
    for qualified in ["bsch.secret_b", "csch.secret_c"] {
        let sql = format!("COPY {qualified} (x, id) FROM STDIN USING OPERATION_ID 'w3723-q'");
        let mut transcripts = Vec::new();
        for world in 0..3 {
            let (addr, _g) = serve(&format!("wire-sql3723-qual-{world}"));
            if world != 1 {
                seed_other_schemas(addr);
            }
            let mut a = connect(addr, "alice");
            if world == 2 {
                ok(&mut a, CREATE_T, "CREATE TABLE", b'I');
            } else {
                ok(&mut a, "BEGIN;", "BEGIN", b'T');
                ok(&mut a, CREATE_T, "CREATE TABLE", b'T');
            }
            let r = extended(&mut a, &sql, None);
            assert!(!r.copy_in, "{qualified}: world {world}");
            let (code, _) = r.err.clone().expect("rejected");
            assert_eq!(code, "3F000", "{qualified}: world {world}");
            if world != 2 {
                assert_eq!(r.status, b'E', "{qualified}: world {world}");
            }
            transcripts.push((r.err.clone(), r.tags.clone(), r.copy_in));
            if world != 1 {
                if world != 2 {
                    ok(&mut a, "ROLLBACK;", "ROLLBACK", b'I');
                }
                assert_other_schemas_untouched(addr, &mut a, qualified);
            }
        }
        assert_eq!(
            transcripts[0], transcripts[1],
            "{qualified}: bob/carol leak"
        );
        assert_eq!(transcripts[0], transcripts[2], "{qualified}: autocommit");
    }
}

/// 3 テナントの越境（search_path）。alice が `search_path` を他テナントの SCHEMA 名にして、修飾なしの表名を指す
/// DDL 済みの Tx の拡張クエリの `COPY` は `42P01`。誰も持たない世界・autocommit の世界と応答が一致し、
/// bob・carol の SCHEMA 配下の表の行は変わらない。
#[test]
fn extended_copy_through_another_tenants_search_path_is_42p01_over_the_wire() {
    for (schema, table) in [("bsch", "secret_b"), ("csch", "secret_c")] {
        let sql = format!("COPY {table} (x, id) FROM STDIN USING OPERATION_ID 'w3723-sp'");
        let mut transcripts = Vec::new();
        for world in 0..3 {
            let (addr, _g) = serve(&format!("wire-sql3723-sp-{world}"));
            if world != 1 {
                seed_other_schemas(addr);
            }
            let mut a = connect(addr, "alice");
            let set = simple(&mut a, &format!("SET search_path TO {schema};"), None);
            if world == 2 {
                ok(
                    &mut a,
                    "CREATE TABLE public.t (id BIGINT PRIMARY KEY, body TEXT);",
                    "CREATE TABLE",
                    b'I',
                );
            } else {
                ok(&mut a, "BEGIN;", "BEGIN", b'T');
                ok(
                    &mut a,
                    "CREATE TABLE public.t (id BIGINT PRIMARY KEY, body TEXT);",
                    "CREATE TABLE",
                    b'T',
                );
            }
            let r = extended(&mut a, &sql, None);
            assert!(!r.copy_in, "{schema}: world {world}");
            let (code, _) = r.err.clone().expect("rejected");
            assert_eq!(code, "42P01", "{schema}: world {world}");
            if world != 2 {
                assert_eq!(r.status, b'E', "{schema}: world {world}");
            }
            transcripts.push((
                set.err.clone(),
                set.tags.clone(),
                r.err.clone(),
                r.tags.clone(),
            ));
            if world != 1 {
                if world != 2 {
                    ok(&mut a, "ROLLBACK;", "ROLLBACK", b'I');
                }
                assert_other_schemas_untouched(addr, &mut a, schema);
            }
        }
        assert_eq!(transcripts[0], transcripts[1], "{schema}: bob/carol leak");
        assert_eq!(transcripts[0], transcripts[2], "{schema}: autocommit");
    }
}

/// 共有 public 表（bob の `pub_b`・carol の `pub_c`）への alice の DDL 済みの Tx の拡張クエリの `COPY` は受理される
/// （表は全テナント共有・行だけがテナント単位）。alice の行は alice にだけ見え、bob・carol から見た各表の件数・内容は
/// COPY の前後で変わらない。
#[test]
fn extended_copy_into_a_shared_public_table_keeps_rows_per_tenant_over_the_wire() {
    let (addr, _g) = serve("wire-sql3723-shared");
    let mut b = connect(addr, "bob");
    let mut c = connect(addr, "carol");
    for (s, table, v) in [(&mut b, "pub_b", 100), (&mut c, "pub_c", 200)] {
        ok(
            s,
            &format!("CREATE TABLE {table} (id BIGINT PRIMARY KEY, body TEXT);"),
            "CREATE TABLE",
            b'I',
        );
        ok(
            s,
            &format!("INSERT INTO {table} VALUES ({v}, 'mine');"),
            "INSERT 0 1",
            b'I',
        );
    }
    let snapshot = |b: &mut TcpStream, c: &mut TcpStream| {
        let q = |t: &str| format!("SELECT id, body FROM {t} ORDER BY id;");
        vec![
            cells(b, &q("pub_b")),
            cells(b, &q("pub_c")),
            cells(c, &q("pub_b")),
            cells(c, &q("pub_c")),
        ]
    };
    let before = snapshot(&mut b, &mut c);
    let lens: Vec<usize> = before
        .iter()
        .map(|r| r.as_ref().expect("rows").len())
        .collect();
    assert_eq!(lens, [1, 0, 0, 1]);

    let mut a = connect(addr, "alice");
    ok(&mut a, "BEGIN;", "BEGIN", b'T');
    ok(&mut a, CREATE_T, "CREATE TABLE", b'T');
    for (table, data) in [
        ("pub_b", &b"1\ta\n2\tb\n"[..]),
        ("pub_c", &b"3\ta\n4\tb\n"[..]),
    ] {
        let sql =
            format!("COPY {table} (id, body) FROM STDIN USING OPERATION_ID 'w3723-sh-{table}'");
        let r = extended(&mut a, &sql, Some(data));
        assert_eq!(r.err, None, "{table}");
        assert_eq!(r.tags, ["COPY 2"], "{table}");
        assert_eq!(r.status, b'T', "{table}");
    }
    ok(&mut a, "COMMIT;", "COMMIT", b'I');
    assert_eq!(count_rows(&mut a, "pub_b"), Ok(2));
    assert_eq!(count_rows(&mut a, "pub_c"), Ok(2));
    assert_eq!(snapshot(&mut b, &mut c), before);
}

/// DDL の後に Bind した `COPY` の portal は、文の失敗で Tx が `E` になった後の Execute でも簡易クエリの `COPY` と
/// 同じ `25P02`・同じ文言を返し（版の食い違いの `0A000` へ化けない）、`CopyInResponse` を送らず、行は残らない。
#[test]
fn extended_copy_portal_in_a_failed_tx_returns_25p02_over_the_wire() {
    let (addr, _g) = serve("wire-sql3723-failed-portal");
    let mut a = connect(addr, "alice");
    ok(&mut a, "BEGIN;", "BEGIN", b'T');
    ok(&mut a, CREATE_T, "CREATE TABLE", b'T');
    send_length_prefixed_message(&mut a, b'P', &parse_body("", COPY_FROM, 0));
    send_length_prefixed_message(&mut a, b'B', &bind_body("p1", ""));
    send_length_prefixed_message(&mut a, b'S', b"");
    let r = read_resp(&mut a, None, true);
    assert_eq!(r.err, None);
    assert_eq!(r.status, b'T');
    let failed = simple(&mut a, "SELECT id FROM nope;", None);
    assert_eq!(failed.err.map(|e| e.0), Some("42P01".to_string()));
    assert_eq!(failed.status, b'E');

    let simple_copy = simple(&mut a, COPY_FROM, None);
    send_length_prefixed_message(&mut a, b'E', &execute_body("p1", 0));
    send_length_prefixed_message(&mut a, b'S', b"");
    let r = read_resp(&mut a, None, true);
    let (code, msg) = r.err.clone().expect("failed tx");
    assert_eq!(code, "25P02");
    assert_eq!(
        msg,
        "current transaction is aborted, commands ignored until end of transaction block"
    );
    assert_eq!(simple_copy.err, r.err);
    assert!(!r.copy_in);
    assert_eq!(r.status, b'E');
    ok(&mut a, "ROLLBACK;", "ROLLBACK", b'I');
    assert_eq!(count_rows(&mut a, "t"), Err("42P01".to_string()));
}

/// `search_path = q2, public` で同じ Tx に `public.t` を作って `COPY t` を Bind した後に Tx が `E` になっても、
/// Execute は `25P02`・固定文言（簡易クエリと一致）で、`CopyInResponse` を送らず、行は残らない。
#[test]
fn extended_copy_portal_in_a_failed_tx_with_a_search_path_returns_25p02_over_the_wire() {
    let (addr, _g) = serve("wire-sql3723-failed-path");
    let mut a = connect(addr, "alice");
    ok(&mut a, "CREATE SCHEMA q2;", "CREATE SCHEMA", b'I');
    ok(&mut a, "SET search_path TO q2, public;", "SET", b'I');
    ok(&mut a, "BEGIN;", "BEGIN", b'T');
    ok(
        &mut a,
        "CREATE TABLE public.t (id BIGINT PRIMARY KEY, body TEXT);",
        "CREATE TABLE",
        b'T',
    );
    send_length_prefixed_message(&mut a, b'P', &parse_body("", COPY_FROM, 0));
    send_length_prefixed_message(&mut a, b'B', &bind_body("p1", ""));
    send_length_prefixed_message(&mut a, b'S', b"");
    let r = read_resp(&mut a, None, true);
    assert_eq!(r.err, None);
    assert_eq!(r.status, b'T');
    let failed = simple(&mut a, "SELECT id FROM nope;", None);
    assert_eq!(failed.err.map(|e| e.0), Some("42P01".to_string()));
    assert_eq!(failed.status, b'E');

    let simple_copy = simple(&mut a, COPY_FROM, None);
    send_length_prefixed_message(&mut a, b'E', &execute_body("p1", 0));
    send_length_prefixed_message(&mut a, b'S', b"");
    let r = read_resp(&mut a, None, true);
    let (code, msg) = r.err.clone().expect("failed tx");
    assert_eq!(code, "25P02");
    assert_eq!(
        msg,
        "current transaction is aborted, commands ignored until end of transaction block"
    );
    assert_eq!(simple_copy.err, r.err);
    assert!(!r.copy_in);
    assert_eq!(r.status, b'E');
    ok(&mut a, "ROLLBACK;", "ROLLBACK", b'I');
    assert_eq!(count_rows(&mut a, "public.t"), Err("42P01".to_string()));
}

// ---- Issue #4046: `dropped` の Tx の拡張クエリの `COPY` ----

/// 表 `t`・`u`・`w`・索引 `t_body`・ビュー `v`（`w` の上）を autocommit で作る。
fn seed_drop_world(a: &mut TcpStream) {
    ok(a, CREATE_T, "CREATE TABLE", b'I');
    ok(a, "CREATE TABLE u (k INTEGER);", "CREATE TABLE", b'I');
    ok(a, "CREATE TABLE w (k INTEGER);", "CREATE TABLE", b'I');
    ok(a, "CREATE INDEX t_body ON t (body);", "CREATE INDEX", b'I');
    ok(a, "CREATE VIEW v AS SELECT k FROM w;", "CREATE VIEW", b'I');
}

/// 名前付き文で Parse だけ行う（DDL の前に Parse した形。Bind は DDL の後）。
fn parse_named(s: &mut TcpStream, name: &str, sql: &str) {
    send_length_prefixed_message(s, b'P', &parse_body(name, sql, 0));
    send_length_prefixed_message(s, b'S', b"");
    let r = read_resp(s, None, false);
    assert_eq!(r.err, None, "{sql}");
}

/// 名前付き文を Bind・Execute・Sync する。
fn exec_named(s: &mut TcpStream, name: &str, data: Option<&[u8]>) -> Resp {
    send_length_prefixed_message(s, b'B', &bind_body("", name));
    send_length_prefixed_message(s, b'E', &execute_body("", 0));
    send_length_prefixed_message(s, b'S', b"");
    read_resp(s, data, true)
}

/// 3 種の DROP（索引・表・ビュー）の後の拡張クエリの `COPY FROM`・`COPY TO` は、簡易クエリと応答の列が一致し
/// （DDL の前に Parse した文も同じ）、COMMIT 後・ROLLBACK 後の行数も一致する。
#[test]
fn extended_copy_after_drop_matches_the_simple_query_over_the_wire() {
    for (i, drop_sql) in ["DROP INDEX t_body;", "DROP TABLE u;", "DROP VIEW v;"]
        .iter()
        .enumerate()
    {
        for commit in [true, false] {
            let mut results = Vec::new();
            for mode in ["simple", "extended", "parse-first"] {
                let (addr, _g) = serve(&format!("wire-sql4046-m-{i}-{commit}-{mode}"));
                let mut a = connect(addr, "alice");
                seed_drop_world(&mut a);
                ok(&mut a, "BEGIN;", "BEGIN", b'T');
                if mode == "parse-first" {
                    parse_named(&mut a, "sf", COPY_FROM);
                    parse_named(&mut a, "st", "COPY t TO STDOUT");
                }
                let r = simple(&mut a, drop_sql, None);
                assert_eq!(r.err, None, "{drop_sql}");
                let (from, to) = match mode {
                    "simple" => (
                        simple(&mut a, COPY_FROM, Some(DATA)),
                        simple(&mut a, "COPY t TO STDOUT", None),
                    ),
                    "extended" => (
                        extended(&mut a, COPY_FROM, Some(DATA)),
                        extended(&mut a, "COPY t TO STDOUT", None),
                    ),
                    _ => (
                        exec_named(&mut a, "sf", Some(DATA)),
                        exec_named(&mut a, "st", None),
                    ),
                };
                let end = simple(&mut a, if commit { "COMMIT;" } else { "ROLLBACK;" }, None);
                results.push((from, to, end, count_rows(&mut a, "t")));
            }
            assert_eq!(
                results[0], results[1],
                "{drop_sql} commit={commit}: extended"
            );
            assert_eq!(
                results[0], results[2],
                "{drop_sql} commit={commit}: parse-first"
            );
            let (from, to, end, rows) = &results[1];
            assert!(from.copy_in && from.err.is_none(), "{drop_sql}: {from:?}");
            assert_eq!(from.tags, ["COPY 2"], "{drop_sql}");
            assert_eq!(from.status, b'T', "{drop_sql}");
            assert!(to.copy_out && to.err.is_none(), "{drop_sql}: {to:?}");
            assert_eq!(to.tags, ["COPY 2"], "{drop_sql}");
            assert_eq!(to.out_rows, ["1|a", "2|b"], "{drop_sql}");
            assert_eq!(end.status, b'I', "{drop_sql}");
            assert_eq!(
                rows,
                &Ok(if commit { 2 } else { 0 }),
                "{drop_sql} commit={commit}"
            );
        }
    }
}

/// 消えた表への拡張クエリの `COPY` は `42P01`: `CopyInResponse`・`CopyOutResponse` を送らず Tx は `E`、行は残らない。
#[test]
fn extended_copy_naming_the_dropped_table_is_42p01_over_the_wire() {
    for sql in ["COPY u (k) FROM STDIN", "COPY u TO STDOUT"] {
        let (addr, _g) = serve("wire-sql4046-gone");
        let mut a = connect(addr, "alice");
        seed_drop_world(&mut a);
        ok(&mut a, "BEGIN;", "BEGIN", b'T');
        ok(&mut a, "DROP TABLE u;", "DROP TABLE", b'T');
        // `CopyInResponse` を受けると panic する（`data` が `None`）。
        let r = extended(&mut a, sql, None);
        assert_eq!(r.err.map(|e| e.0), Some("42P01".to_string()), "{sql}");
        assert!(!r.copy_in && !r.copy_out, "{sql}");
        assert_eq!(r.status, b'E', "{sql}");
        ok(&mut a, "ROLLBACK;", "ROLLBACK", b'I');
        assert_eq!(count_rows(&mut a, "t"), Ok(0), "{sql}");
    }
}

/// `CopyFail` は `22000`・`E`、続く `COMMIT` は `25P02` で、行は残らない（`dropped` の Tx）。
#[test]
fn extended_copy_fail_after_drop_aborts_the_transaction() {
    let (addr, _g) = serve("wire-sql4046-copy-fail");
    let mut a = connect(addr, "alice");
    seed_drop_world(&mut a);
    ok(&mut a, "BEGIN;", "BEGIN", b'T');
    ok(&mut a, "DROP TABLE u;", "DROP TABLE", b'T');
    send_length_prefixed_message(&mut a, b'P', &parse_body("", COPY_FROM, 0));
    send_length_prefixed_message(&mut a, b'B', &bind_body("", ""));
    send_length_prefixed_message(&mut a, b'E', &execute_body("", 0));
    send_length_prefixed_message(&mut a, b'H', b"");
    loop {
        let (kind, _) = read_message(&mut a);
        if kind == b'G' {
            break;
        }
    }
    send_length_prefixed_message(&mut a, b'd', b"1\ta\n");
    send_length_prefixed_message(&mut a, b'f', b"abort\0");
    let (kind, body) = read_message(&mut a);
    assert_eq!(kind, b'E');
    assert_eq!(error_fields(&body).0, "22000");
    send_length_prefixed_message(&mut a, b'S', b"");
    assert_eq!(read_ready_for_query_status(&mut a), b'E');
    let r = simple(&mut a, "COMMIT;", None);
    assert_eq!(r.err.map(|e| e.0), Some("25P02".to_string()));
    ok(&mut a, "ROLLBACK;", "ROLLBACK", b'I');
    assert_eq!(count_rows(&mut a, "t"), Ok(0));
}

/// 3 テナント: alice の `dropped` の Tx の拡張クエリの `COPY` に、bob・carol の行（共有の表の別テナント分）は現れず、
/// alice の未コミットの行は bob・carol に見えない。他テナントの SCHEMA 名は存在の有無で応答が変わらない（`3F000`）。
#[test]
fn extended_copy_after_drop_keeps_the_tenants_apart() {
    let (addr, _g) = serve("wire-sql4046-tenants");
    let mut a = connect(addr, "alice");
    seed_drop_world(&mut a);
    ok(&mut a, "CREATE SCHEMA hidden;", "CREATE SCHEMA", b'I');
    let mut b = connect(addr, "bob");
    let mut c = connect(addr, "carol");
    ok(
        &mut b,
        "INSERT INTO t (id, body) VALUES (30, 'b') USING OPERATION_ID 'w4046-b';",
        "INSERT 0 1",
        b'I',
    );
    ok(
        &mut c,
        "INSERT INTO t (id, body) VALUES (40, 'c') USING OPERATION_ID 'w4046-c';",
        "INSERT 0 1",
        b'I',
    );
    ok(&mut a, "BEGIN;", "BEGIN", b'T');
    ok(&mut a, "DROP TABLE u;", "DROP TABLE", b'T');
    let from = extended(&mut a, COPY_FROM, Some(DATA));
    assert_eq!(from.tags, ["COPY 2"]);
    let to = extended(&mut a, "COPY t TO STDOUT", None);
    assert_eq!(
        to.out_rows,
        ["1|a", "2|b"],
        "other tenants' rows must not appear"
    );
    assert_eq!(count_rows(&mut b, "t"), Ok(1));
    assert_eq!(count_rows(&mut c, "t"), Ok(1));
    // bob だけが SCHEMA を持つ世界と持たない世界で、alice への応答は同じ（`hidden` は alice の SCHEMA なので別名で比べる）。
    let miss = extended(&mut a, "COPY bobonly.t (id) FROM STDIN", None);
    assert_eq!(miss.err.as_ref().map(|e| e.0.as_str()), Some("3F000"));
    assert!(!miss.copy_in);
    ok(&mut a, "ROLLBACK;", "ROLLBACK", b'I');
    ok(&mut b, "CREATE SCHEMA bobonly;", "CREATE SCHEMA", b'I');
    ok(&mut a, "BEGIN;", "BEGIN", b'T');
    ok(&mut a, "DROP TABLE u;", "DROP TABLE", b'T');
    let miss2 = extended(&mut a, "COPY bobonly.t (id) FROM STDIN", None);
    assert_eq!(miss, miss2, "response must not depend on bob");
    ok(&mut a, "ROLLBACK;", "ROLLBACK", b'I');
    assert_eq!(count_rows(&mut b, "t"), Ok(1));
}
