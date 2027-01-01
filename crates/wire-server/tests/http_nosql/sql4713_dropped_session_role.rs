//! セッションロールの削除後の HTTP 要求の拒否（Issue #4713。SQL-39・SQL-40 のポインタ）。
//! 表の有無にも権限にも依らず同じ応答になることを固定する。

use crate::common;
use crate::http_common;

use std::net::SocketAddr;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::json::{parse_json, JsonValue};
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::storage::{Storage, Visibility};

use http_common::temp_db;
use http_common::{AfterWrite, HttpResponse};
use wire_server::http::session::store::SessionStore;

fn operator(core: &EngineCore, sql: &str) {
    let ctx =
        PolicyContext::with_visibilities("tenant-a", [Visibility::Public, Visibility::Private])
            .expect("valid tenant");
    let mut op = SessionState::default();
    // `CREATE ROLE` は束縛なしで実行し、他の文は専用のロール `root`（ID 2）に束縛する（権限の付与に要る）。
    if !sql.starts_with("CREATE ROLE") {
        op.bind_role_ids(2, 2);
        op.grant_bootstrap_all_privileges();
    }
    op.allow_ddl();
    core.execute_sql_in_session(&ctx, &mut op, sql).expect(sql);
}

fn post(addr: SocketAddr, path: &str, token: Option<&str>, body: &str) -> HttpResponse {
    let length = body.len().to_string();
    let bearer = token.map(|t| format!("Bearer {t}"));
    let mut headers = vec![
        ("Content-Type", "application/json"),
        ("Content-Length", length.as_str()),
    ];
    if let Some(b) = bearer.as_deref() {
        headers.push(("Authorization", b));
    }
    let request = http_common::build_request(path, &headers, body.as_bytes());
    http_common::parse_single_response(&http_common::send_raw(
        addr,
        &request,
        AfterWrite::HalfClose,
    ))
}

// intentional: docs/design/role-privilege-model.md
#[test]
fn requests_are_refused_alike_after_the_role_is_dropped() {
    let path = temp_db::unique_db_path("sql4713-http");
    let _guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    for sql in [
        "CREATE ROLE alice LOGIN",
        "CREATE ROLE root",
        "CREATE TABLE open_t (id BIGINT PRIMARY KEY, n BIGINT)",
        "CREATE TABLE closed_t (id BIGINT PRIMARY KEY, n BIGINT)",
        "GRANT SELECT, INSERT ON open_t TO PUBLIC",
        // 暗黙の `id` を持たない表（`aggregate` は engine の実行より前の表の事前判定で拒否される）。
        "CREATE TABLE keyed_t (k TEXT PRIMARY KEY, n BIGINT)",
        "GRANT SELECT ON keyed_t TO PUBLIC",
    ] {
        operator(&core, sql);
    }
    let users = common::write_user_store_file(&[("alice", "tenant-a", "pw-alice")]);
    let addr = http_common::spawn_router_listener_with_engine(
        &users,
        SessionStore::new(),
        Arc::clone(&core),
    );
    let login = post(
        addr,
        "/v1/session",
        None,
        r#"{"user":"alice","password":"pw-alice"}"#,
    );
    assert_eq!(login.status, 200, "{login:?}");
    let JsonValue::Object(mut top) =
        parse_json(&String::from_utf8_lossy(&login.body)).expect("json")
    else {
        panic!("expected object");
    };
    let Some(JsonValue::String(token)) = top.remove("token") else {
        panic!("expected token");
    };
    let scan = |table: &str| {
        let body = format!(r#"{{"op":"scan","table":"{table}","limit":5}}"#);
        post(addr, "/v1/query", Some(&token), &body)
    };
    let insert = |id: u32| {
        let body = format!(
            r#"{{"op":"insert","table":"open_t","rows":[{{"id":{id},"n":1}}],"operation_id":"op-{id}"}}"#
        );
        post(addr, "/v1/query", Some(&token), &body)
    };
    assert_eq!(scan("open_t").status, 200);
    let before = insert(1);
    assert_eq!(before.status, 200, "{before:?}");
    let aggregate = || {
        let body =
            r#"{"op":"aggregate","table":"keyed_t","aggregates":[{"fn":"count","column":"*"}]}"#;
        post(addr, "/v1/query", Some(&token), body)
    };
    let preflight = aggregate();
    assert!(
        String::from_utf8_lossy(&preflight.body).contains("0A000"),
        "{preflight:?}"
    );

    operator(&core, "DROP ROLE alice");

    let answers: Vec<(u16, Vec<u8>)> = ["open_t", "closed_t", "missing"]
        .iter()
        .map(|t| {
            let r = scan(t);
            (r.status, r.body)
        })
        .collect();
    assert_eq!(answers[0].0, 403, "{answers:?}");
    assert!(
        String::from_utf8_lossy(&answers[0].1).contains("42501"),
        "{answers:?}"
    );
    assert!(answers.iter().all(|a| *a == answers[0]), "{answers:?}");
    let write = insert(2);
    assert_eq!((write.status, write.body), answers[0].clone());
    let keyed = aggregate();
    assert_eq!((keyed.status, keyed.body), answers[0].clone());
}
