//! `SELECT DISTINCT`・`COUNT(DISTINCT <expr>)`（SQL-25 (c)・TASK-209）が
//! PostgreSQL wire プロトコル v3 の簡易クエリ経路（生バイトクライアント）で
//! 契約どおりの応答（`RowDescription`／`DataRow`／`CommandComplete`／
//! `ErrorResponse` の SQLSTATE）として観測できることを検証する結合テスト
//! （ポインタ: `docs/spec/05-tasks.md` TASK-209、
//! `docs/spec/04-behavior/sql-surface.md` SQL-25 (c)（関連: SQL-8・SQL-13・
//! SQL-14）、`docs/spec/04-behavior/rls.md` RLS-7・RLS-8）。
//!
//! 集計値・拒否形状そのものは `crates/engine/tests/sql25_distinct.rs`
//! （in-process）が既に確定オラクルとして検証済みのため、本ファイルは同じ
//! 規則を **wire フレーミング** 越しに再確認することに徹する（`wire_aggregate.rs`
//! と同じ既存フィクスチャ・オラクル値を再利用し、独自の再計算はしない）。

use crate::common;

use crate::temp_db;

use std::sync::Arc;

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::row_codec::Value;
use engine::storage::{Storage, Visibility};

use common::*;

/// `wire_aggregate.rs::new_core_aggregate_docs` と同一のフィクスチャ
/// （`docs(embedding VECTOR(2), lang TEXT)`。alice〔tenant-a〕の可視行は
/// Public 3 件 + 自テナント Private 1 件の計 4 件: id=1 (tenant-a, "ja") /
/// id=2 (tenant-b, "en") / id=3 (tenant-c, "ja") / id=11 (tenant-a, "xx")）。
/// `lang` の異なり値は `{en, ja, xx}` の 3 件、`COUNT(DISTINCT lang)=3`、
/// `COUNT(DISTINCT id)=4`（`id` に重複はない）。`"xx"` は自テナントの Private
/// 行にしか存在しない値のため、`SELECT DISTINCT lang` に現れても RLS 違反では
/// ない（read-your-writes。RLS-11・TASK-195）が、他テナント専有の値が
/// 混入していないことの対照として使う。
fn new_core_aggregate_docs() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("wire-sql25-distinct-docs");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            "docs",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(2), false),
                ColumnDef::new("lang", ColumnType::Text, false),
            ],
        ))
        .expect("create table");

    let public_rows: [(&str, u64, [f32; 2], &str); 3] = [
        ("tenant-a", 1, [1.0, 0.0], "ja"),
        ("tenant-b", 2, [0.0, 1.0], "en"),
        ("tenant-c", 3, [-1.0, 0.0], "ja"),
    ];
    for (tenant, id, emb, lang) in public_rows {
        let ctx =
            PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
                .expect("valid tenant");
        engine::tenant::insert_typed_row(
            &storage,
            "docs",
            &ctx,
            id,
            Visibility::Public,
            &[Value::Vector(emb.to_vec()), Value::Text(lang.to_string())],
            &engine::recovery::required_op_id::OperationId::parse(&format!("test-op-{id}"))
                .expect("valid operation_id"),
        )
        .expect("insert public row");
    }

    let private_rows: [(&str, u64, [f32; 2]); 2] =
        [("tenant-a", 11, [1.0, 0.0]), ("tenant-b", 12, [0.0, 1.0])];
    for (tenant, id, emb) in private_rows {
        let ctx =
            PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
                .expect("valid tenant");
        engine::tenant::insert_typed_row(
            &storage,
            "docs",
            &ctx,
            id,
            Visibility::Private,
            &[Value::Vector(emb.to_vec()), Value::Text("xx".to_string())],
            &engine::recovery::required_op_id::OperationId::parse(&format!("test-op-{id}"))
                .expect("valid operation_id"),
        )
        .expect("insert private row");
    }

    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    (Arc::new(core), guard)
}

fn connect_alice(addr: std::net::SocketAddr) -> std::net::TcpStream {
    authenticate_to_ready_for_query(addr, "alice", "pw-alice")
}

fn spawn_with_alice(core: Arc<EngineCore>) -> (std::net::TcpStream, common::UserStoreFile) {
    let users_path = write_user_store_file(&[("alice", "tenant-a", "pw-alice")]);
    let addr = spawn_server_with_engine(&users_path, core);
    (connect_alice(addr), users_path)
}

/// SQL-25 (c): `SELECT DISTINCT <TEXT 列>` が RowDescription・DataRow で
/// 異なり値（キー昇順）を返す。
#[test]
fn select_distinct_returns_key_ascending_rows_over_wire() {
    let (core, _guard) = new_core_aggregate_docs();
    let (mut stream, _users_path) = spawn_with_alice(core);

    send_simple_query(&mut stream, "SELECT DISTINCT lang FROM docs");
    let columns = read_row_description(&mut stream);
    assert_eq!(columns, vec!["lang"]);
    let mut rows = Vec::new();
    for _ in 0..3 {
        let row = read_data_row(&mut stream);
        rows.push(row[0].clone().expect("lang is not nullable"));
    }
    assert_eq!(
        rows,
        vec!["en", "ja", "xx"],
        "distinct values must be key-ascending (own-tenant Private row's \"xx\" included)"
    );
    assert_eq!(read_command_complete(&mut stream), "SELECT 3");
    read_ready_for_query(&mut stream);
}

/// SQL-25 (c): `WHERE`／`ORDER BY ... DESC`／`LIMIT` を伴う `SELECT DISTINCT`。
#[test]
fn select_distinct_with_where_order_by_desc_and_limit_over_wire() {
    let (core, _guard) = new_core_aggregate_docs();
    let (mut stream, _users_path) = spawn_with_alice(core);

    send_simple_query(
        &mut stream,
        "SELECT DISTINCT lang FROM docs ORDER BY lang DESC LIMIT 1",
    );
    let _columns = read_row_description(&mut stream);
    let row = read_data_row(&mut stream);
    assert_eq!(row[0].as_deref(), Some("xx"));
    assert_eq!(read_command_complete(&mut stream), "SELECT 1");
    read_ready_for_query(&mut stream);
}

/// Issue #1185・SQL-25 (c)(d): 複数列・疑似列 `id`（非 TEXT）の `SELECT DISTINCT` が
/// wire 越しに RowDescription（`Computed` 相当の text 列）・DataRow のテキスト表現で
/// 返る。
#[test]
fn select_distinct_multi_column_and_id_key_over_wire() {
    let (core, _guard) = new_core_aggregate_docs();
    let (mut stream, _users_path) = spawn_with_alice(core);

    send_simple_query(
        &mut stream,
        "SELECT DISTINCT lang, id FROM docs ORDER BY id DESC LIMIT 2",
    );
    let columns = read_row_description(&mut stream);
    assert_eq!(columns, vec!["lang", "id"]);
    let first = read_data_row(&mut stream);
    assert_eq!(first, vec![Some("xx".to_string()), Some("11".to_string())]);
    let second = read_data_row(&mut stream);
    assert_eq!(second, vec![Some("ja".to_string()), Some("3".to_string())]);
    assert_eq!(read_command_complete(&mut stream), "SELECT 2");
    read_ready_for_query(&mut stream);

    send_simple_query(&mut stream, "SELECT DISTINCT id FROM docs");
    let _columns = read_row_description(&mut stream);
    let mut ids = Vec::new();
    for _ in 0..4 {
        ids.push(read_data_row(&mut stream)[0].clone().expect("id"));
    }
    assert_eq!(ids, vec!["1", "2", "3", "11"]);
    assert_eq!(read_command_complete(&mut stream), "SELECT 4");
    read_ready_for_query(&mut stream);
}

/// Issue #1185・SQL-25 (a): 集計文の複数キー `ORDER BY`（集計値 DESC → グループキー
/// ASC）が wire 越しにも契約どおりの順序で返る。
#[test]
fn aggregate_multi_key_order_by_over_wire() {
    let (core, _guard) = new_core_aggregate_docs();
    let (mut stream, _users_path) = spawn_with_alice(core);

    send_simple_query(
        &mut stream,
        "SELECT lang, COUNT(*) AS n FROM docs GROUP BY lang ORDER BY n DESC, lang ASC",
    );
    let _columns = read_row_description(&mut stream);
    let mut got = Vec::new();
    for _ in 0..3 {
        let row = read_data_row(&mut stream);
        got.push((row[0].clone().expect("lang"), row[1].clone().expect("n")));
    }
    assert_eq!(
        got,
        vec![
            ("ja".to_string(), "2".to_string()),
            ("en".to_string(), "1".to_string()),
            ("xx".to_string(), "1".to_string())
        ]
    );
    assert_eq!(read_command_complete(&mut stream), "SELECT 3");
    read_ready_for_query(&mut stream);
}

/// SQL-25 (c): `COUNT(DISTINCT lang)`／`COUNT(DISTINCT id)` が別名どおりの列名・
/// オラクルどおりの値で返る。
#[test]
fn count_distinct_returns_expected_cardinality_over_wire() {
    let (core, _guard) = new_core_aggregate_docs();
    let (mut stream, _users_path) = spawn_with_alice(core);

    send_simple_query(
        &mut stream,
        "SELECT COUNT(DISTINCT lang) AS n_lang, COUNT(DISTINCT id) AS n_id FROM docs",
    );
    let columns = read_row_description(&mut stream);
    assert_eq!(columns, vec!["n_lang", "n_id"]);
    let row = read_data_row(&mut stream);
    let actual: Vec<Option<&str>> = row.iter().map(|c| c.as_deref()).collect();
    assert_eq!(actual, vec![Some("3"), Some("4")]);
    assert_eq!(read_command_complete(&mut stream), "SELECT 1");
    read_ready_for_query(&mut stream);
}

/// SQL-25 (c): 空集合（`WHERE` が可視行に一切一致しない）でも `COUNT(DISTINCT)`
/// は `0`（PostgreSQL 互換の空集合契約。既存の `COUNT` と同じ）。
#[test]
fn count_distinct_empty_set_contract_is_zero_over_wire() {
    let (core, _guard) = new_core_aggregate_docs();
    let (mut stream, _users_path) = spawn_with_alice(core);

    send_simple_query(
        &mut stream,
        "SELECT COUNT(DISTINCT lang) AS n FROM docs WHERE lang = 'zz'",
    );
    let _columns = read_row_description(&mut stream);
    let row = read_data_row(&mut stream);
    assert_eq!(row[0].as_deref(), Some("0"));
    assert_eq!(read_command_complete(&mut stream), "SELECT 1");
    read_ready_for_query(&mut stream);
}

/// RLS-7・RLS-8: 他テナントにしか存在しない `Private` 行の値が
/// `SELECT DISTINCT`／`COUNT(DISTINCT)` のいずれにも現れない（bob〔tenant-b〕の
/// Private 行 id=12 は alice〔tenant-a〕からは不可視）。
#[test]
fn distinct_and_count_distinct_never_reveal_other_tenants_private_rows() {
    let (core, _guard) = new_core_aggregate_docs();
    let (mut stream, _users_path) = spawn_with_alice(core);

    // alice の可視 lang は {en, ja, xx}（tenant-b の Private 行 id=12 の embedding
    // は他テナント専有だが lang は同じ "xx" なので、代わりに件数〔4〕で
    // 確認する。tenant-b の Private 行が数に含まれていれば 5 になるはず）。
    send_simple_query(&mut stream, "SELECT COUNT(DISTINCT id) AS n FROM docs");
    let _columns = read_row_description(&mut stream);
    let row = read_data_row(&mut stream);
    assert_eq!(
        row[0].as_deref(),
        Some("4"),
        "tenant-b's private row (id=12) must not be counted for alice"
    );
    assert_eq!(read_command_complete(&mut stream), "SELECT 1");
    read_ready_for_query(&mut stream);
}

/// 拒否経路の fail-closed 確認（`wire_aggregate.rs::
/// sql_aggregate_rejections_are_fail_closed_and_connection_survives` と同じ
/// 形式）: 各エラーが期待 SQLSTATE で返り、接続は破棄されず、セッションが
/// 汚染されない。
#[test]
fn sql25_distinct_rejections_are_fail_closed_and_connection_survives() {
    let (core, _guard) = new_core_aggregate_docs();
    let (mut stream, _users_path) = spawn_with_alice(core);

    for (sql, expected_sqlstate) in [
        ("SELECT COUNT(DISTINCT embedding) FROM docs", "22000"),
        ("SELECT DISTINCT embedding FROM docs", "22000"),
        ("SELECT DISTINCT * FROM docs", "42601"),
        ("SELECT COUNT(DISTINCT *) FROM docs", "42601"),
        ("SELECT SUM(DISTINCT embedding) FROM docs", "22000"),
        ("SELECT DISTINCT lang FROM docs GROUP BY lang", "42601"),
        (
            "EXPLAIN SELECT DISTINCT lang FROM docs USING PLAN(full_scan())",
            "42601",
        ),
    ] {
        send_simple_query(&mut stream, sql);
        expect_error_response_with_sqlstate(&mut stream, expected_sqlstate);
        read_ready_for_query(&mut stream);
    }

    // セッションが汚染されず、直後の DISTINCT クエリが正常に成功する。
    send_simple_query(&mut stream, "SELECT COUNT(DISTINCT lang) AS n FROM docs");
    let _columns = read_row_description(&mut stream);
    let row = read_data_row(&mut stream);
    assert_eq!(row[0].as_deref(), Some("3"));
    assert_eq!(read_command_complete(&mut stream), "SELECT 1");
    read_ready_for_query(&mut stream);
}

/// Issue #3263: `SUM(DISTINCT)`・`AVG(DISTINCT)` が psql 同様の末尾 `;` 付き単独送信でも通る。
/// 可視 id は重複しないため、`AVG(DISTINCT id)` は同一接続の `AVG(id)` と一致する。
#[test]
fn sql3263_sum_avg_distinct_over_simple_query() {
    let (core, _guard) = new_core_aggregate_docs();
    let (mut stream, _users_path) = spawn_with_alice(core);

    send_simple_query(&mut stream, "SELECT AVG(id) AS a FROM docs;");
    let _ = read_row_description(&mut stream);
    let expected_avg = read_data_row(&mut stream);
    assert_eq!(read_command_complete(&mut stream), "SELECT 1");
    read_ready_for_query(&mut stream);

    send_simple_query(
        &mut stream,
        "SELECT SUM(DISTINCT id) AS s, AVG(DISTINCT id) AS a FROM docs;",
    );
    let columns = read_row_description(&mut stream);
    assert_eq!(columns, vec!["s".to_string(), "a".to_string()]);
    let row = read_data_row(&mut stream);
    assert_eq!(row[0].as_deref(), Some("17"));
    assert_eq!(row[1], expected_avg[0]);
    assert_eq!(read_command_complete(&mut stream), "SELECT 1");
    read_ready_for_query(&mut stream);
}

/// 後方互換: 列名 `distinct` を持つ表への既存の解釈が wire 越しにも壊れない。
#[test]
fn column_named_distinct_keeps_existing_projection_semantics_over_wire() {
    let path = temp_db::unique_db_path("wire-sql25-distinct-colname");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            "docs",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(2), false),
                ColumnDef::new("distinct", ColumnType::Text, false),
            ],
        ))
        .expect("create table");
    let ctx = PolicyContext::new("tenant-a").expect("valid tenant");
    engine::tenant::insert_typed_row(
        &storage,
        "docs",
        &ctx,
        1,
        Visibility::Public,
        &[Value::Vector(vec![1.0, 0.0]), Value::Text("x".to_string())],
        &engine::recovery::required_op_id::OperationId::parse("test-op-1")
            .expect("valid operation_id"),
    )
    .expect("insert row");
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    let (mut stream, _users_path) = spawn_with_alice(core);
    let _guard = guard;

    send_simple_query(&mut stream, "SELECT distinct FROM docs LIMIT 5");
    let columns = read_row_description(&mut stream);
    assert_eq!(columns, vec!["distinct"]);
    let row = read_data_row(&mut stream);
    assert_eq!(row[0].as_deref(), Some("x"));
    assert_eq!(read_command_complete(&mut stream), "SELECT 1");
    read_ready_for_query(&mut stream);
}

/// Issue #3260・#3261: `SELECT DISTINCT ON` は簡易クエリ（psql 風の末尾 `;` を含む）・拡張クエリの
/// どちらでも、先頭一致違反は 42P10、整合した文は各 ON キーの先頭行を返す（RowDescription・DataRow・
/// `SELECT n`）。いずれも `ReadyForQuery` は `I` に戻り接続は維持される。テナントは alice（tenant-a）で、
/// 可視行は public の 3 行と自テナントの private 1 行（lang = xx）。他テナントの private 行は現れない。
#[test]
fn distinct_on_is_classified_over_simple_and_extended_and_connection_survives() {
    let (core, _guard) = new_core_aggregate_docs();
    let (mut stream, _users_path) = spawn_with_alice(core);

    // 先頭一致違反は 42P10（簡易・拡張とも）。
    for sql in [
        "SELECT DISTINCT ON (lang) lang FROM docs ORDER BY id, lang;",
        "SELECT DISTINCT ON (lang) lang FROM docs ORDER BY id",
    ] {
        send_simple_query(&mut stream, sql);
        expect_error_response_with_sqlstate(&mut stream, "42P10");
        assert_eq!(read_ready_for_query_status(&mut stream), b'I', "{sql}");

        send_length_prefixed_message(&mut stream, b'P', &parse_body("", sql, 0));
        send_length_prefixed_message(&mut stream, b'B', &bind_body("", ""));
        send_length_prefixed_message(&mut stream, b'E', &execute_body("", 0));
        send_length_prefixed_message(&mut stream, b'S', &[]);
        expect_error_response_with_sqlstate(&mut stream, "42P10");
        assert_eq!(read_ready_for_query_status(&mut stream), b'I', "{sql}");
    }

    // 簡易クエリ（末尾 `;` 単独送信を含む）は lang ごとの先頭行（id 最大）を返す。
    for sql in [
        "SELECT DISTINCT ON (lang) lang, id FROM docs ORDER BY lang, id DESC;",
        "SELECT DISTINCT ON (lang) lang, id FROM docs ORDER BY lang, id DESC",
    ] {
        send_simple_query(&mut stream, sql);
        assert_eq!(read_row_description(&mut stream), vec!["lang", "id"]);
        for (lang, id) in [("en", "2"), ("ja", "3"), ("xx", "11")] {
            let row = read_data_row(&mut stream);
            assert_eq!(row[0].as_deref(), Some(lang), "{sql}");
            assert_eq!(row[1].as_deref(), Some(id), "{sql}");
        }
        assert_eq!(read_command_complete(&mut stream), "SELECT 3");
        assert_eq!(read_ready_for_query_status(&mut stream), b'I', "{sql}");
    }

    // 拡張クエリ（Parse/Bind/Execute/Sync）も同じ行を返す。
    let sql = "SELECT DISTINCT ON (lang) lang, id FROM docs ORDER BY lang, id DESC";
    send_length_prefixed_message(&mut stream, b'P', &parse_body("", sql, 0));
    send_length_prefixed_message(&mut stream, b'B', &bind_body("", ""));
    send_length_prefixed_message(&mut stream, b'E', &execute_body("", 0));
    send_length_prefixed_message(&mut stream, b'S', &[]);
    let mut kinds = Vec::new();
    loop {
        let (kind, body) = read_message(&mut stream);
        kinds.push(kind);
        if kind == b'C' {
            assert_eq!(body, b"SELECT 3\0");
        }
        if kind == b'Z' {
            assert_eq!(body, b"I");
            break;
        }
    }
    assert_eq!(kinds, vec![b'1', b'2', b'D', b'D', b'D', b'C', b'Z']);

    send_simple_query(&mut stream, "SELECT COUNT(DISTINCT lang) AS n FROM docs");
    let _columns = read_row_description(&mut stream);
    let row = read_data_row(&mut stream);
    assert_eq!(row[0].as_deref(), Some("3"));
    assert_eq!(read_command_complete(&mut stream), "SELECT 1");
    read_ready_for_query(&mut stream);
}

/// Issue #3262: ORDER BY なしの `SELECT DISTINCT ON` は、簡易クエリ（psql 風の末尾 `;` 単独送信・
/// 末尾 `;` なし）・拡張クエリのいずれでも、lang 昇順・各 lang の最小 id を代表とする固定の行を返す
/// （契約は `docs/design/select-distinct-on.md` §6）。alice（tenant-a）の可視行は id=1 ja・id=2 en・
/// id=3 ja・id=11 xx で、tenant-b の private 行（id=12）は現れない。
#[test]
fn distinct_on_without_order_by_is_deterministic_over_simple_and_extended() {
    let (core, _guard) = new_core_aggregate_docs();
    let (mut stream, _users_path) = spawn_with_alice(core);

    for sql in [
        "SELECT DISTINCT ON (lang) lang, id FROM docs;",
        "SELECT DISTINCT ON (lang) lang, id FROM docs",
    ] {
        send_simple_query(&mut stream, sql);
        assert_eq!(read_row_description(&mut stream), vec!["lang", "id"]);
        for (lang, id) in [("en", "2"), ("ja", "1"), ("xx", "11")] {
            let row = read_data_row(&mut stream);
            assert_eq!(row[0].as_deref(), Some(lang), "{sql}");
            assert_eq!(row[1].as_deref(), Some(id), "{sql}");
        }
        assert_eq!(read_command_complete(&mut stream), "SELECT 3");
        assert_eq!(read_ready_for_query_status(&mut stream), b'I', "{sql}");
    }

    let sql = "SELECT DISTINCT ON (lang) lang, id FROM docs";
    send_length_prefixed_message(&mut stream, b'P', &parse_body("", sql, 0));
    send_length_prefixed_message(&mut stream, b'B', &bind_body("", ""));
    send_length_prefixed_message(&mut stream, b'E', &execute_body("", 0));
    send_length_prefixed_message(&mut stream, b'S', &[]);
    let mut kinds = Vec::new();
    let mut rows: Vec<Vec<u8>> = Vec::new();
    loop {
        let (kind, body) = read_message(&mut stream);
        kinds.push(kind);
        if kind == b'D' {
            rows.push(body.clone());
        }
        if kind == b'C' {
            assert_eq!(body, b"SELECT 3\0");
        }
        if kind == b'Z' {
            assert_eq!(body, b"I");
            break;
        }
    }
    assert_eq!(kinds, vec![b'1', b'2', b'D', b'D', b'D', b'C', b'Z']);
    // DataRow: 列数(2) + [長さ(4) + 値]*2。lang 昇順・ja の代表は最小 id の 1。
    let expect: [(&str, &str); 3] = [("en", "2"), ("ja", "1"), ("xx", "11")];
    for (body, (lang, id)) in rows.iter().zip(expect) {
        let mut want = vec![0u8, 2];
        for v in [lang, id] {
            want.extend_from_slice(&(v.len() as i32).to_be_bytes());
            want.extend_from_slice(v.as_bytes());
        }
        assert_eq!(body, &want);
    }

    send_simple_query(&mut stream, "SELECT COUNT(DISTINCT lang) AS n FROM docs");
    let _columns = read_row_description(&mut stream);
    let row = read_data_row(&mut stream);
    assert_eq!(row[0].as_deref(), Some("3"));
    assert_eq!(read_command_complete(&mut stream), "SELECT 1");
    read_ready_for_query(&mut stream);
}

/// Issue #4586: `WITH` 主クエリとその JOIN の `SELECT DISTINCT ON` は、簡易・拡張クエリの両方で
/// 各 ON キーの先頭行を返し、先頭一致違反は 42P10。
#[test]
fn distinct_on_with_main_over_simple_and_extended() {
    let (core, _guard) = new_core_aggregate_docs();
    let (mut stream, _users_path) = spawn_with_alice(core);

    for sql in [
        "WITH c AS (SELECT lang, id FROM docs) SELECT DISTINCT ON (lang) lang, id FROM c ORDER BY lang, id DESC",
        "WITH c AS (SELECT id FROM docs) SELECT DISTINCT ON (d.lang) d.lang, d.id FROM docs d JOIN c ON d.id = c.id ORDER BY d.lang, d.id DESC",
    ] {
        send_simple_query(&mut stream, sql);
        assert_eq!(read_row_description(&mut stream), vec!["lang", "id"]);
        for (lang, id) in [("en", "2"), ("ja", "3"), ("xx", "11")] {
            let row = read_data_row(&mut stream);
            assert_eq!(row[0].as_deref(), Some(lang), "{sql}");
            assert_eq!(row[1].as_deref(), Some(id), "{sql}");
        }
        assert_eq!(read_command_complete(&mut stream), "SELECT 3");
        assert_eq!(read_ready_for_query_status(&mut stream), b'I', "{sql}");

        send_length_prefixed_message(&mut stream, b'P', &parse_body("", sql, 0));
        send_length_prefixed_message(&mut stream, b'B', &bind_body("", ""));
        send_length_prefixed_message(&mut stream, b'E', &execute_body("", 0));
        send_length_prefixed_message(&mut stream, b'S', &[]);
        let mut kinds = Vec::new();
        loop {
            let (kind, body) = read_message(&mut stream);
            kinds.push(kind);
            if kind == b'Z' {
                assert_eq!(body, b"I");
                break;
            }
        }
        assert_eq!(kinds, vec![b'1', b'2', b'D', b'D', b'D', b'C', b'Z'], "{sql}");
    }

    let sql = "SELECT DISTINCT ON (lang) lang, count(*) FROM docs GROUP BY lang";
    send_simple_query(&mut stream, sql);
    assert_eq!(read_row_description(&mut stream), vec!["lang", "count"]);
    for lang in ["en", "ja", "xx"] {
        assert_eq!(
            read_data_row(&mut stream)[0].as_deref(),
            Some(lang),
            "{sql}"
        );
    }
    assert_eq!(read_command_complete(&mut stream), "SELECT 3");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I', "{sql}");

    let sql =
        "WITH c AS (SELECT lang, id FROM docs) SELECT DISTINCT ON (lang) lang FROM c ORDER BY id";
    send_simple_query(&mut stream, sql);
    expect_error_response_with_sqlstate(&mut stream, "42P10");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I', "{sql}");

    // 投影・`WHERE` の未知列は、先頭一致の不一致より先に 42703（簡易・拡張とも）。
    for sql in [
        "WITH c AS (SELECT lang, id FROM docs) SELECT DISTINCT ON (lang) nope FROM c ORDER BY id",
        "WITH c AS (SELECT lang, id FROM docs) SELECT DISTINCT ON (lang) lang FROM c WHERE nope = 1 ORDER BY id",
    ] {
        send_simple_query(&mut stream, sql);
        expect_error_response_with_sqlstate(&mut stream, "42703");
        assert_eq!(read_ready_for_query_status(&mut stream), b'I', "{sql}");

        send_length_prefixed_message(&mut stream, b'P', &parse_body("", sql, 0));
        send_length_prefixed_message(&mut stream, b'S', &[]);
        expect_error_response_with_sqlstate(&mut stream, "42703");
        assert_eq!(read_ready_for_query_status(&mut stream), b'I', "{sql}");
    }

    // パラメータを含む文は、列が揃っていれば先頭一致の不一致（42P10）のまま。`WITH` と
    // 派生表はパラメータ自体を受理しない。
    for (sql, code) in [
        (
            "SELECT DISTINCT ON (lang) lang FROM docs WHERE lang = $1 ORDER BY id",
            "42P10",
        ),
        (
            "WITH c AS (SELECT lang, id FROM docs) SELECT DISTINCT ON (lang) lang FROM c \
             WHERE lang = $1 ORDER BY id",
            "42601",
        ),
        (
            "SELECT DISTINCT ON (lang) lang FROM (SELECT lang, id FROM docs) s WHERE lang = $1 \
             ORDER BY id",
            "42601",
        ),
    ] {
        send_length_prefixed_message(&mut stream, b'P', &parse_body("", sql, 0));
        send_length_prefixed_message(&mut stream, b'D', b"S\0");
        send_length_prefixed_message(&mut stream, b'S', &[]);
        expect_error_response_with_sqlstate(&mut stream, code);
        assert_eq!(read_ready_for_query_status(&mut stream), b'I', "{sql}");
    }
}

/// `RowDescription` 本文の列名（列ごとに名前＋18 バイトの属性）。
fn row_description_names(body: &[u8]) -> Vec<String> {
    let count = usize::from(u16::from_be_bytes([body[0], body[1]]));
    let mut rest = &body[2..];
    (0..count)
        .map(|_| {
            let end = rest.iter().position(|&b| b == 0).expect("column name");
            let name = String::from_utf8(rest[..end].to_vec()).expect("utf-8 name");
            rest = &rest[end + 19..];
            name
        })
        .collect()
}

/// 簡易クエリと拡張クエリ（Describe を含む）の両方で、期待する行（テキスト表現）を同じ順で返すことを確かめる。
fn assert_rows_over_both(stream: &mut std::net::TcpStream, sql: &str, want: &[&[&str]]) {
    send_simple_query(stream, sql);
    let columns = read_row_description(stream);
    assert_eq!(columns.len(), want[0].len(), "{sql}");
    for row in want {
        let got = read_data_row(stream);
        let got: Vec<Option<&str>> = got.iter().map(|c| c.as_deref()).collect();
        let row: Vec<Option<&str>> = row.iter().map(|v| Some(*v)).collect();
        assert_eq!(got, row, "{sql}");
    }
    let tag = format!("SELECT {}", want.len());
    assert_eq!(read_command_complete(stream), tag, "{sql}");
    assert_eq!(read_ready_for_query_status(stream), b'I', "{sql}");

    send_length_prefixed_message(stream, b'P', &parse_body("", sql, 0));
    send_length_prefixed_message(stream, b'D', b"S\0");
    send_length_prefixed_message(stream, b'B', &bind_body("", ""));
    send_length_prefixed_message(stream, b'E', &execute_body("", 0));
    send_length_prefixed_message(stream, b'S', &[]);
    let mut bodies: Vec<Vec<u8>> = Vec::new();
    loop {
        let (kind, body) = read_message(stream);
        assert_ne!(kind, b'E', "{sql}");
        if kind == b'T' {
            assert_eq!(row_description_names(&body), columns, "{sql}");
        }
        if kind == b'D' {
            bodies.push(body.clone());
        }
        if kind == b'Z' {
            assert_eq!(body, b"I");
            break;
        }
    }
    // DataRow: 列数(2) + [長さ(4) + 値]*列数。
    let expected: Vec<Vec<u8>> = want
        .iter()
        .map(|row| {
            let mut out = (row.len() as u16).to_be_bytes().to_vec();
            for v in row.iter() {
                out.extend_from_slice(&(v.len() as i32).to_be_bytes());
                out.extend_from_slice(v.as_bytes());
            }
            out
        })
        .collect();
    assert_eq!(bodies, expected, "{sql}");
}

/// Issue #4586: LATERAL の内側・CTE→CTE の連鎖・`GROUP BY` 併用の `SELECT DISTINCT ON`。
/// alice の可視行は id=1 ja・id=2 en・id=3 ja・id=11 xx。
#[test]
fn distinct_on_lateral_chain_and_group_by_over_simple_and_extended() {
    let (core, _guard) = new_core_aggregate_docs();
    let (mut stream, _users_path) = spawn_with_alice(core);

    assert_rows_over_both(
        &mut stream,
        "SELECT d.id, x.lang, x.id FROM docs d, LATERAL (SELECT DISTINCT ON (lang) lang, id \
         FROM docs WHERE docs.id <= d.id ORDER BY lang, id DESC) x ORDER BY d.id, x.lang",
        &[
            &["1", "ja", "1"],
            &["2", "en", "2"],
            &["2", "ja", "1"],
            &["3", "en", "2"],
            &["3", "ja", "3"],
            &["11", "en", "2"],
            &["11", "ja", "3"],
            &["11", "xx", "11"],
        ],
    );
    assert_rows_over_both(
        &mut stream,
        "WITH p AS (SELECT lang, id FROM docs), c AS (SELECT DISTINCT ON (lang) lang, id FROM p \
         ORDER BY lang, id DESC) SELECT lang, id FROM c",
        &[&["en", "2"], &["ja", "3"], &["xx", "11"]],
    );
    assert_rows_over_both(
        &mut stream,
        "SELECT DISTINCT ON (lang) lang, count(*) FROM docs GROUP BY lang",
        &[&["en", "1"], &["ja", "2"], &["xx", "1"]],
    );
}

/// Issue #4586: 派生表・CTE 本文・集合演算の枝・JOIN の `GROUP BY` 併用と、FROM なしの式キー。
/// 先頭不一致と未知列が同時にある `WITH` 主クエリは 42703。
#[test]
fn distinct_on_grouped_contexts_and_from_less_over_simple_and_extended() {
    let (core, _guard) = new_core_aggregate_docs();
    let (mut stream, _users_path) = spawn_with_alice(core);
    let groups: &[&[&str]] = &[&["en", "1"], &["ja", "2"], &["xx", "1"]];

    for sql in [
        "SELECT lang, n FROM (SELECT DISTINCT ON (lang) lang, count(*) AS n FROM docs \
         GROUP BY lang) t ORDER BY lang",
        "WITH c AS (SELECT DISTINCT ON (lang) lang, count(*) AS n FROM docs GROUP BY lang) \
         SELECT lang, n FROM c ORDER BY lang",
        "SELECT DISTINCT ON (lang) lang, count(*) FROM docs GROUP BY lang \
         UNION ALL SELECT lang, count(*) FROM docs WHERE id = 999 GROUP BY lang ORDER BY 1",
        "SELECT DISTINCT ON (a.lang) a.lang, count(*) FROM docs a JOIN docs b ON a.id = b.id \
         GROUP BY a.lang ORDER BY a.lang",
    ] {
        assert_rows_over_both(&mut stream, sql, groups);
    }
    assert_rows_over_both(
        &mut stream,
        "SELECT DISTINCT ON (1 + 1) 1 AS x ORDER BY 1 + 1",
        &[&["1"]],
    );

    let sql =
        "WITH c AS (SELECT lang, id FROM docs) SELECT DISTINCT ON (nope) lang FROM c ORDER BY id";
    send_simple_query(&mut stream, sql);
    expect_error_response_with_sqlstate(&mut stream, "42703");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I', "{sql}");
}

/// Issue #4586: FROM なしの隠しキーは列に現れず、拒否は Describe でも同じ SQLSTATE。
// 式キーを持つ `set_config` の拒否は未対応の形、ほかは固定の拒否。
// tracked: #3534
// intentional: docs/design/select-distinct-on.md
#[test]
fn distinct_on_describe_hides_keys_and_rejects_like_execute() {
    let (core, _guard) = new_core_aggregate_docs();
    let (mut stream, _users_path) = spawn_with_alice(core);
    for sql in [
        "SELECT DISTINCT ON (1 + 1) 1 AS x ORDER BY 1 + 1",
        "SELECT DISTINCT ON (count(*) + 1) 1 AS x ORDER BY count(*) + 1",
        "SELECT DISTINCT ON (current_schema) 1",
    ] {
        assert_rows_over_both(&mut stream, sql, &[&["1"]]);
    }
    // FROM なしの表を読まない集計は 1 行を数える。
    assert_rows_over_both(
        &mut stream,
        "SELECT DISTINCT ON (1) count(*) ORDER BY count",
        &[&["1"]],
    );
    assert_rows_over_both(
        &mut stream,
        "SELECT DISTINCT ON (1) current_schema ORDER BY current_schema",
        &[&["public"]],
    );
    for (sql, code) in [
        (
            "SELECT DISTINCT ON (b.lang) a.lang, count(*) FROM docs a JOIN docs b ON a.id = b.id \
             GROUP BY a.lang",
            "42803",
        ),
        ("SELECT DISTINCT ON (1 + $1) 1", "42601"),
        ("SELECT DISTINCT ON (1) 1 ORDER BY 1, $1", "42601"),
        (
            "SELECT DISTINCT ON (1 + 1) set_config('application_name', 'x', false)",
            "0A000",
        ),
    ] {
        send_length_prefixed_message(&mut stream, b'P', &parse_body("", sql, 0));
        send_length_prefixed_message(&mut stream, b'D', b"S\0");
        send_length_prefixed_message(&mut stream, b'S', &[]);
        let mut error = None;
        loop {
            let (kind, body) = read_message(&mut stream);
            if kind == b'E' {
                error = Some(String::from_utf8_lossy(&body).into_owned());
            }
            if kind == b'Z' {
                break;
            }
        }
        let error = error.unwrap_or_else(|| panic!("{sql}: expected an error"));
        assert!(!error.contains("CXX000"), "{sql}: {error}");
        assert!(error.contains(&format!("C{code}")), "{sql}: {error}");
    }
}

/// JOIN の式キーは簡易・拡張クエリで同じ行を返し、隠しキーは Describe に現れない。拒否は
/// 拡張クエリの Parse／Describe でも同じ SQLSTATE。alice の可視行は id=1 ja・id=2 en・id=3 ja・id=11 xx。
// サブクエリ・ルーチンを含むキーは未対応の形。
// tracked: #3534
// intentional: docs/design/select-distinct-on.md
#[test]
fn distinct_on_join_expression_keys_over_simple_and_extended() {
    let (core, _guard) = new_core_aggregate_docs();
    let (mut stream, _users_path) = spawn_with_alice(core);

    assert_rows_over_both(
        &mut stream,
        "SELECT DISTINCT ON (a.id / 2) a.lang, a.id FROM docs a JOIN docs b ON a.id = b.id \
         ORDER BY a.id / 2, a.id",
        &[&["ja", "1"], &["en", "2"], &["xx", "11"]],
    );
    assert_rows_over_both(
        &mut stream,
        "SELECT DISTINCT ON (upper(a.lang)) a.lang, a.id FROM docs a JOIN docs b ON a.id = b.id \
         ORDER BY upper(a.lang), a.id DESC",
        &[&["en", "2"], &["ja", "3"], &["xx", "11"]],
    );

    for (sql, code) in [
        (
            "SELECT DISTINCT ON (a.id + 1) a.lang FROM docs a JOIN docs b ON a.id = b.id \
             ORDER BY a.id",
            "42P10",
        ),
        (
            "SELECT DISTINCT ON (nextval('s')) a.lang FROM docs a JOIN docs b ON a.id = b.id",
            "0A000",
        ),
        (
            "SELECT a.lang FROM docs a JOIN docs b ON a.id = b.id ORDER BY a.id + 1",
            "42601",
        ),
        (
            "SELECT DISTINCT ON (a.id + $1) a.lang FROM docs a JOIN docs b ON a.id = b.id",
            "42601",
        ),
    ] {
        send_simple_query(&mut stream, sql);
        expect_error_response_with_sqlstate(&mut stream, code);
        assert_eq!(read_ready_for_query_status(&mut stream), b'I', "{sql}");

        send_length_prefixed_message(&mut stream, b'P', &parse_body("", sql, 0));
        send_length_prefixed_message(&mut stream, b'D', b"S\0");
        send_length_prefixed_message(&mut stream, b'S', &[]);
        // 先頭一致は束縛段の検査のため、Parse は通り Describe で返る。
        if code == "42P10" {
            assert_eq!(read_message(&mut stream).0, b'1', "{sql}");
        }
        expect_error_response_with_sqlstate(&mut stream, code);
        assert_eq!(read_ready_for_query_status(&mut stream), b'I', "{sql}");
    }
}

/// Issue #4586: JOIN の式キーの引用付き `"true"`・`"null"` は、簡易・拡張クエリの両方で列参照になる。
/// 引用なしの `CURRENT_DATE` だけのキーは文で 1 つの値になる。
#[test]
fn distinct_on_join_quoted_keyword_column_keys_over_simple_and_extended() {
    let path = temp_db::unique_db_path("wire-sql25-distinct-quoted");
    let _guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let ctx = PolicyContext::new("tenant-a").expect("valid tenant");
    for table in ["k", "u"] {
        let mut columns = vec![ColumnDef::new("embedding", ColumnType::Vector(2), false)];
        if table == "k" {
            columns.push(ColumnDef::new("true", ColumnType::Text, false));
            columns.push(ColumnDef::new("null", ColumnType::Text, false));
        }
        storage
            .create_table(&TableSchema::new(table, columns))
            .expect("create table");
        for id in 1..=3u64 {
            let mut values = vec![Value::Vector(vec![1.0, 0.0])];
            if table == "k" {
                values.push(Value::Text(format!("t{id}")));
                values.push(Value::Text(format!("n{id}")));
            }
            engine::tenant::insert_typed_row(
                &storage,
                table,
                &ctx,
                id,
                Visibility::Public,
                &values,
                &engine::recovery::required_op_id::OperationId::parse(&format!("op-{table}-{id}"))
                    .expect("valid operation_id"),
            )
            .expect("insert row");
        }
    }
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    let (mut stream, _users_path) = spawn_with_alice(core);
    for key in [
        r#""true" || 'x'"#,
        r#""null" || 'x'"#,
        r#"coalesce("null", 'z')"#,
    ] {
        assert_rows_over_both(
            &mut stream,
            &format!(
                "SELECT DISTINCT ON ({key}) a.id FROM k a JOIN u b ON a.id = b.id \
                 ORDER BY {key} DESC"
            ),
            &[&["3"], &["2"], &["1"]],
        );
    }
    assert_rows_over_both(
        &mut stream,
        "SELECT DISTINCT ON (CURRENT_DATE) a.id FROM k a JOIN u b ON a.id = b.id \
         ORDER BY CURRENT_DATE, a.id DESC",
        &[&["3"]],
    );
}

/// JOIN の `GROUP BY` 併用の集計キー・式キーは簡易・拡張クエリで同じ行を返し、隠しキーは
/// Describe に現れない。alice の可視行は id=1 ja・id=2 en・id=3 ja・id=11 xx。
// 集計を含む式のキーは未対応の形。
// tracked: #3534
// intentional: docs/design/select-distinct-on.md
#[test]
fn distinct_on_join_group_by_keys_over_simple_and_extended() {
    let (core, _guard) = new_core_aggregate_docs();
    let (mut stream, _users_path) = spawn_with_alice(core);
    let from = "FROM docs a JOIN docs b ON a.id = b.id GROUP BY a.lang";

    assert_rows_over_both(
        &mut stream,
        &format!("SELECT DISTINCT ON (count(*)) a.lang {from} ORDER BY count(*), a.lang"),
        &[&["en"], &["ja"]],
    );
    assert_rows_over_both(
        &mut stream,
        &format!(
            "SELECT DISTINCT ON (upper(a.lang)) a.lang, count(*) {from} \
             ORDER BY upper(a.lang) DESC"
        ),
        &[&["xx", "1"], &["ja", "2"], &["en", "1"]],
    );

    // `COPY` の入口は受理しない。
    let copy = format!("COPY (SELECT DISTINCT ON (count(*)) a.lang {from}) TO STDOUT");
    send_simple_query(&mut stream, &copy);
    expect_error_response_with_sqlstate(&mut stream, "0A000");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I', "{copy}");

    for (key, code) in [
        ("count(*) + 1", "0A000"),
        ("nextval('s')", "0A000"),
        ("upper(b.lang)", "42803"),
    ] {
        let sql = format!("SELECT DISTINCT ON ({key}) a.lang {from}");
        send_simple_query(&mut stream, &sql);
        expect_error_response_with_sqlstate(&mut stream, code);
        assert_eq!(read_ready_for_query_status(&mut stream), b'I', "{sql}");

        send_length_prefixed_message(&mut stream, b'P', &parse_body("", &sql, 0));
        send_length_prefixed_message(&mut stream, b'D', b"S\0");
        send_length_prefixed_message(&mut stream, b'S', &[]);
        // `42803` は束縛段の検査のため、Parse は通り Describe で返る。
        if code == "42803" {
            assert_eq!(read_message(&mut stream).0, b'1', "{sql}");
        }
        expect_error_response_with_sqlstate(&mut stream, code);
        assert_eq!(read_ready_for_query_status(&mut stream), b'I', "{sql}");
    }
}

/// `t(embedding VECTOR(2), a INTEGER, b BIGINT)`。id 1..=8 の `a` は 3, 2, -1, 0, 1, -2, -3, NULL。
/// `b` は id 1 が `2^53`（倍精度で正確に運べる上限）、ほかは `a` と同じ。
fn integer_key_stream() -> (std::net::TcpStream, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("wire-sql4621-keys");
    let guard = temp_db::CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            "t",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(2), false),
                ColumnDef::new("a", ColumnType::Integer, true),
                ColumnDef::new("b", ColumnType::BigInt, true),
            ],
        ))
        .expect("create table");
    let core = Arc::new(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ));
    let (mut stream, _users_path) = spawn_with_alice(core);
    for (id, a) in ["3", "2", "-1", "0", "1", "-2", "-3", "NULL"]
        .iter()
        .enumerate()
        .map(|(i, a)| (i + 1, *a))
    {
        let b = if id == 1 { "9007199254740992" } else { a };
        send_simple_query(
            &mut stream,
            &format!(
                "INSERT INTO t (id, embedding, a, b) VALUES ({id}, '[0.1,0.1]', {a}, {b}) \
                 USING OPERATION_ID 'seed-{id}'"
            ),
        );
        assert_eq!(read_command_complete(&mut stream), "INSERT 0 1");
        read_ready_for_query(&mut stream);
    }
    (stream, guard)
}

/// Issue #4621: 整数の式キーは整数除算で組と順序を決める（期待値は PostgreSQL 17 の意味論）。
#[test]
fn integer_expression_keys_use_integer_division_over_simple_and_extended() {
    let (mut stream, _guard) = integer_key_stream();
    assert_rows_over_both(
        &mut stream,
        "SELECT DISTINCT ON (a / 2) id, a FROM t WHERE a IS NOT NULL ORDER BY a / 2, id",
        &[&["6", "-2"], &["3", "-1"], &["1", "3"]],
    );
    assert_rows_over_both(
        &mut stream,
        "SELECT DISTINCT ON (a / 2) id FROM t ORDER BY a / 2, id",
        &[&["6"], &["3"], &["1"], &["8"]],
    );
    assert_rows_over_both(
        &mut stream,
        "SELECT id FROM t ORDER BY a / 2, id",
        &[
            &["6"],
            &["7"],
            &["3"],
            &["4"],
            &["5"],
            &["1"],
            &["2"],
            &["8"],
        ],
    );
    assert_rows_over_both(
        &mut stream,
        "SELECT id FROM t ORDER BY a % 2, id",
        &[
            &["3"],
            &["7"],
            &["2"],
            &["4"],
            &["6"],
            &["1"],
            &["5"],
            &["8"],
        ],
    );
    assert_rows_over_both(
        &mut stream,
        "SELECT id FROM t ORDER BY b - 1 DESC NULLS LAST LIMIT 1",
        &[&["1"]],
    );
}

/// ゼロ除算は `22012`、範囲外は `22003`、キー位置の `$n` は `42601`。失敗後も接続を使える。
#[test]
fn integer_expression_key_errors_keep_the_connection() {
    let (mut stream, _guard) = integer_key_stream();
    for (sql, code) in [
        ("SELECT id FROM t ORDER BY a / 0", "22012"),
        ("SELECT DISTINCT ON (a % 0) id FROM t", "22012"),
        ("SELECT id FROM t ORDER BY a + 2147483647", "22003"),
        ("SELECT id FROM t ORDER BY b + 1", "22003"),
    ] {
        send_simple_query(&mut stream, sql);
        expect_error_response_with_sqlstate(&mut stream, code);
        assert_eq!(read_ready_for_query_status(&mut stream), b'I', "{sql}");
    }
    let sql = "SELECT id FROM t ORDER BY a / $1";
    send_length_prefixed_message(&mut stream, b'P', &parse_body("", sql, 0));
    send_length_prefixed_message(&mut stream, b'S', &[]);
    expect_error_response_with_sqlstate(&mut stream, "42601");
    assert_eq!(read_ready_for_query_status(&mut stream), b'I', "{sql}");
    assert_rows_over_both(
        &mut stream,
        "SELECT id FROM t WHERE a = 3 ORDER BY a / 2",
        &[&["1"]],
    );
}
