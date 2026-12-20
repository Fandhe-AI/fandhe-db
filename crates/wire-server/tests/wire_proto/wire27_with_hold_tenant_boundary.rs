//! 3 テナントの `WITH HOLD` カーソルの越境試験（WIRE-27・TASK-347・TASK-348・Issue #3341。
//! 設計記録: `docs/design/sql-cursor-with-hold.md` の D4「テナント」・D3）。
//!
//! 他テナントの非 public の行が現れないこと、許された他テナントの `Public` 行は宣言時の結果どおり返ること、
//! 他テナントの書き込みで結果が変わらないこと、別接続・再接続からは不在名と同じ `34000` になることを固定する。

use crate::common;

use crate::temp_db;

use std::io::Read;
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::row_codec::Value;
use engine::storage::{Storage, Visibility};

use common::*;

const TABLE: &str = "docs";

/// テナント・id の範囲・印。各範囲の偶数 id は `Public`、奇数 id は `Private`。
const TENANTS: [(&str, [u64; 4], &str); 3] = [
    ("tenant-a", [1, 2, 3, 4], "ta"),
    ("tenant-b", [101, 102, 103, 104], "tb"),
    ("tenant-c", [201, 202, 203, 204], "tc"),
];

const CREDS: [(&str, &str); 3] = [
    ("alice", "correct-horse"),
    ("bob", "battery-staple"),
    ("carol", "purple-monkey"),
];

fn visibility_of(id: u64) -> Visibility {
    if id.is_multiple_of(2) {
        Visibility::Public
    } else {
        Visibility::Private
    }
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn insert_row(storage: &Storage, tenant: &str, id: u64, mark: &str, op: &str) {
    let op_id = engine::recovery::required_op_id::OperationId::parse(op).expect("valid op id");
    engine::tenant::insert_typed_row(
        storage,
        TABLE,
        &ctx(tenant),
        id,
        visibility_of(id),
        &[
            Value::Vector(vec![1.0, 0.0, 0.0]),
            Value::Text(mark.to_string()),
        ],
        &op_id,
    )
    .expect("insert row");
}

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("wire27-with-hold-tenant-boundary");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            TABLE,
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(3), false),
                ColumnDef::new("lang", ColumnType::Text, false),
            ],
        ))
        .expect("create table");
    for (tenant, ids, mark) in TENANTS {
        for id in ids {
            insert_row(&storage, tenant, id, mark, &format!("seed-{mark}-{id}"));
        }
    }
    (
        Arc::new(EngineCore::from_storage(
            storage,
            Box::new(CpuScalarProvider),
        )),
        guard,
    )
}

fn serve(core: Arc<EngineCore>) -> SocketAddr {
    let users = write_user_store_file(&[
        ("alice", "tenant-a", "correct-horse"),
        ("bob", "tenant-b", "battery-staple"),
        ("carol", "tenant-c", "purple-monkey"),
    ]);
    spawn_server_with_engine(&users, core)
}

fn connect(addr: SocketAddr, who: usize) -> TcpStream {
    let (user, pass) = CREDS[who];
    authenticate_to_ready_for_query(addr, user, pass)
}

fn read_message(stream: &mut TcpStream) -> (u8, Vec<u8>) {
    let mut head = [0u8; 5];
    stream.read_exact(&mut head).expect("read head");
    let len = i32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
    let mut body = vec![0u8; len.saturating_sub(4)];
    stream.read_exact(&mut body).expect("read body");
    (head[0], body)
}

/// 簡易クエリの結果。`Ok` は `(id, lang)` の行、`Err` は SQLSTATE 付きのエラー本文。
/// エラーのとき、先に `DataRow` を受けていたら失敗にする（未受信の行を飛ばさない）。
fn query(stream: &mut TcpStream, sql: &str) -> Result<Vec<(u64, String)>, String> {
    send_simple_query(stream, sql);
    let (mut rows, mut err) = (Vec::new(), None);
    loop {
        let (k, body) = read_message(stream);
        match k {
            b'D' => {
                let cells = parse_data_row(&body);
                rows.push((cells[0].parse().expect("id"), cells[1].clone()));
            }
            b'E' => err = Some(String::from_utf8_lossy(&body).into_owned()),
            b'Z' => {
                return match err {
                    Some(e) => {
                        assert!(rows.is_empty(), "{sql}: rows before error");
                        Err(e)
                    }
                    None => Ok(rows),
                }
            }
            _ => {}
        }
    }
}

fn parse_data_row(body: &[u8]) -> Vec<String> {
    let n = u16::from_be_bytes([body[0], body[1]]) as usize;
    let mut pos = 2;
    let mut out = Vec::new();
    for _ in 0..n {
        let len = i32::from_be_bytes([body[pos], body[pos + 1], body[pos + 2], body[pos + 3]]);
        pos += 4;
        let len = usize::try_from(len).expect("non-null cell");
        out.push(String::from_utf8_lossy(&body[pos..pos + len]).into_owned());
        pos += len;
    }
    out
}

fn ok(stream: &mut TcpStream, sql: &str) {
    query(stream, sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn err_code(stream: &mut TcpStream, sql: &str, code: &str) -> String {
    let e = query(stream, sql).expect_err(sql);
    assert!(e.contains(code), "{sql}: expected {code}, got {e:?}");
    e
}

const SELECT_ALL: &str = "SELECT id, lang FROM docs ORDER BY id LIMIT 100";

fn declare_held(stream: &mut TcpStream) {
    ok(stream, "BEGIN;");
    ok(
        stream,
        &format!("DECLARE h SCROLL CURSOR WITH HOLD FOR {SELECT_ALL};"),
    );
    ok(stream, "COMMIT;");
}

/// 他テナントの `Private` 行（偶数でない id）が 1 件も無いこと。
fn assert_no_foreign_private(rows: &[(u64, String)], own_mark: &str) {
    for (id, lang) in rows {
        if lang != own_mark {
            assert_eq!(id % 2, 0, "foreign private row {id} ({lang}) is visible");
        }
    }
}

#[test]
fn three_tenants_held_cursor_matches_non_held_select_and_has_no_foreign_private_rows() {
    let (core, _g) = new_core();
    let addr = serve(core);
    let mut conns: Vec<TcpStream> = (0..3).map(|i| connect(addr, i)).collect();
    for c in &mut conns {
        declare_held(c);
    }
    for (i, (_, ids, mark)) in TENANTS.iter().enumerate() {
        let expected = query(&mut conns[i], &format!("{SELECT_ALL};")).expect("select");
        let held = query(&mut conns[i], "FETCH ALL FROM h;").expect("fetch");
        assert_eq!(held, expected, "tenant {i}");
        assert_no_foreign_private(&held, mark);
        // 自テナントの全行（Public と Private）と、他テナントの Public 行だけ。
        let own: Vec<u64> = held.iter().filter(|r| r.1 == *mark).map(|r| r.0).collect();
        assert_eq!(own, ids.to_vec(), "tenant {i} own rows");
        let foreign: Vec<u64> = held.iter().filter(|r| r.1 != *mark).map(|r| r.0).collect();
        let want_foreign: Vec<u64> = TENANTS
            .iter()
            .filter(|t| t.2 != *mark)
            .flat_map(|t| t.1)
            .filter(|id| id % 2 == 0)
            .collect();
        assert_eq!(foreign, want_foreign, "tenant {i} foreign rows");
    }
}

#[test]
fn foreign_writes_and_deletes_do_not_change_held_rows() {
    let (core, _g) = new_core();
    let addr = serve(Arc::clone(&core));
    let mut a = connect(addr, 0);
    declare_held(&mut a);
    let before = query(&mut a, "FETCH ALL FROM h;").expect("fetch");
    ok(&mut a, "MOVE BACKWARD ALL IN h;");
    let mut b = connect(addr, 1);
    ok(
        &mut b,
        "INSERT INTO docs (id, embedding, lang) VALUES (150, '[1.0,0.0,0.0]', 'tb') USING OPERATION_ID 'b-w1'",
    );
    ok(&mut b, "DELETE FROM docs WHERE id = 102");
    let mut c = connect(addr, 2);
    ok(&mut c, "DELETE FROM docs WHERE id = 204");
    ok(&mut a, "DELETE FROM docs WHERE id = 1");
    let after = query(&mut a, "FETCH ALL FROM h;").expect("fetch again");
    assert_eq!(after, before);
}

#[test]
fn other_connection_and_reconnect_get_34000_without_leaking_names() {
    let (core, _g) = new_core();
    let addr = serve(core);
    let mut a = connect(addr, 0);
    declare_held(&mut a);
    ok(&mut a, "FETCH 1 FROM h;");

    let absent = err_code(&mut connect(addr, 0), "FETCH 1 FROM zz_absent;", "34000");
    for (who, label) in [(0, "same user"), (1, "other tenant")] {
        let mut other = connect(addr, who);
        for sql in ["FETCH 1 FROM h;", "CLOSE h;", "MOVE 1 FROM h;"] {
            let e = err_code(&mut other, sql, "34000");
            assert!(!e.contains("100") || absent.contains("100"), "{label}: {e}");
            assert_eq!(
                e.replace('h', "N"),
                absent.replace("zz_absent", "N").replace('h', "N"),
                "{label}: message differs from absent name"
            );
        }
    }

    // 宣言した接続は引き続き使える。切断して再接続すると前の個体は見えず、同名の DECLARE は成功する。
    ok(&mut a, "FETCH 1 FROM h;");
    drop(a);
    let mut again = connect(addr, 0);
    err_code(&mut again, "FETCH 1 FROM h;", "34000");
    err_code(&mut again, "CLOSE h;", "34000");
    declare_held(&mut again);
    assert!(!query(&mut again, "FETCH 1 FROM h;")
        .expect("fetch")
        .is_empty());
}
