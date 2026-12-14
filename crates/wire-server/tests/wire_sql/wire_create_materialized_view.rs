//! `CREATE MATERIALIZED VIEW`（TABLE-42・Issue #1664）の簡易クエリ・拡張クエリプロトコル経由
//! （生バイトクライアント）の検証（層 A）。
//!
//! 意味論そのもの（構文・初回実体化・行数上限・テナント境界・列型の確定）は
//! `crates/engine/tests/table42_create_materialized_view.rs` が確定オラクルとして検証済みのため、
//! 本ファイルは `wire_create_view.rs` と同じ流儀で次に徹する。
//! - 実体化対象の文脈が認証構成（`UserStore::materialization_contexts`。`main.rs` が起動時に
//!   1 回注入するのと同じ導出）から作られ、**作成していない別テナント**の接続でも自分の文脈の
//!   実体を読めること
//! - `CommandComplete` タグ（`WITH DATA` は `SELECT <n>`、`n` は作成者自身の文脈の行数だけ。
//!   `WITH NO DATA` は `CREATE MATERIALIZED VIEW`）
//! - `55000`（未実体化）・`42809`（書き込み）の `ErrorResponse` SQLSTATE
//! - 拡張クエリ（Parse／Bind／Describe／Execute）でも同じ列メタと結果になること

use crate::common;

use crate::temp_db;

use std::net::TcpListener;
use std::sync::Arc;
use std::time::Duration;

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;
use wire_server::auth::UserStore;
use wire_server::limits::ConnectionLimiter;

use common::*;

fn allowed_store(users: &[(&str, &str, &str)], allowed: &[&str]) -> UserStore {
    let users_path = write_user_store_file(users);
    let store = UserStore::load_from_file(&users_path).expect("valid user store");
    store
        .with_ddl_allowed_users(&allowed.iter().map(|s| s.to_string()).collect::<Vec<_>>())
        .expect("allowed usernames must be known")
}

/// 3 テナントのユーザーストアから、`main.rs` と同じ導出で実体化対象文脈を注入した core を作る。
fn spawn(label: &str) -> (std::net::SocketAddr, temp_db::CleanupGuard) {
    spawn_with(
        label,
        &[
            ("alice", "tenant-a", "correct-horse"),
            ("bob", "tenant-b", "battery-staple"),
            ("carol", "tenant-c", "staple-battery"),
        ],
    )
}

/// 同一テナント（`tenant-a`）だけのユーザーストア（alice は DDL 権限あり）。実行者が注入された全文脈を
/// 包含するため、Tx 内の `CREATE MATERIALIZED VIEW`（各構文形）が受理される構成（`REFRESH`・`DROP` は構成によらず `0A000`）。
fn spawn_single_tenant(label: &str) -> (std::net::SocketAddr, temp_db::CleanupGuard) {
    spawn_with(
        label,
        &[
            ("alice", "tenant-a", "correct-horse"),
            ("bob", "tenant-a", "battery-staple"),
        ],
    )
}

fn spawn_with(
    label: &str,
    users: &[(&str, &str, &str)],
) -> (std::net::SocketAddr, temp_db::CleanupGuard) {
    let (addr, guard, _core) = spawn_with_core(label, users);
    (addr, guard)
}

/// REFRESH が積んだ他文脈の実体化ジョブ（Issue #3943）を、テストのスレッドで `Idle` まで流しきる。
/// 常駐スレッド（`matview_executor::start_if_enabled`）は `main` だけが起動するので、サーバーを同じ構成で
/// 起こすこのテストは、流さなければ更新待ちの間の見え方（他文脈は旧実体を返す）を固定できる。
fn drain_materialization_jobs(core: &EngineCore) {
    for _ in 0..10_000 {
        if core.run_materialization_cycle(Duration::ZERO)
            == engine::core::MaterializationCycle::Idle
        {
            return;
        }
    }
    panic!("materialization jobs did not drain");
}

fn spawn_with_core(
    label: &str,
    users: &[(&str, &str, &str)],
) -> (std::net::SocketAddr, temp_db::CleanupGuard, Arc<EngineCore>) {
    let path = temp_db::unique_db_path(label);
    let guard = temp_db::CleanupGuard(path.clone());
    // writer 競合の待機を短くする（競合の有無だけを固定し、時間は計測しない）。
    let storage = Storage::open(&path)
        .expect("open storage")
        .with_write_lock_wait(Duration::from_millis(50));
    storage
        .create_table(&TableSchema::new(
            "docs",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(3), false),
                ColumnDef::new("lang", ColumnType::Text, false),
            ],
        ))
        .expect("create table");
    let store = allowed_store(users, &["alice"]);
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_materialization_contexts(store.materialization_contexts().expect("contexts"));
    let core = Arc::new(core);
    let store = Arc::new(store);
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");
    let limiter = ConnectionLimiter::new(16);
    let served = Arc::clone(&core);
    std::thread::spawn(move || {
        wire_server::server::accept_loop_with_engine(
            listener,
            store,
            served,
            limiter,
            Duration::from_secs(5),
        );
    });
    (addr, guard, core)
}

fn insert(stream: &mut std::net::TcpStream, id: u64, lang: &str) {
    send_simple_query(
        stream,
        &format!(
            "INSERT INTO docs (id, embedding, lang) VALUES ({id}, '[0.1,0.2,0.3]', '{lang}') USING OPERATION_ID 'op-mv-{id}'"
        ),
    );
    let _tag = read_command_complete(stream);
    read_ready_for_query(stream);
}

/// 開いている明示 Tx の中で INSERT を 1 件実行する（最初の書き込みで writer を取得して保持する）。
fn insert_in_open_transaction(stream: &mut std::net::TcpStream, id: u64) {
    send_simple_query(
        stream,
        &format!(
            "INSERT INTO docs (id, embedding, lang) VALUES ({id}, '[0.1,0.2,0.3]', 'ja') USING OPERATION_ID 'op-mv-held-{id}'"
        ),
    );
    assert_eq!(read_command_complete(stream), "INSERT 0 1");
    read_ready_for_query(stream);
}

fn read_ids(stream: &mut std::net::TcpStream, sql: &str) -> (Vec<String>, String) {
    send_simple_query(stream, sql);
    let _columns = read_row_description(stream);
    let mut ids = Vec::new();
    loop {
        let (kind, body) = read_message(stream);
        match kind {
            b'D' => {
                // DataRow: i16 列数, 以降 (i32 長さ, 本体) の列。1 列目だけ読む。
                let len = i32::from_be_bytes(body[2..6].try_into().expect("len"));
                let value = &body[6..6 + len as usize];
                ids.push(String::from_utf8(value.to_vec()).expect("utf8"));
            }
            b'C' => {
                let tag = String::from_utf8(body[..body.len() - 1].to_vec()).expect("tag");
                read_ready_for_query(stream);
                return (ids, tag);
            }
            other => panic!("unexpected message {other}"),
        }
    }
}

/// 許可ユーザーが作成すると、タグは作成者自身の文脈の行数だけを運び、作成していない別テナントの
/// 接続でも自分の文脈の実体を読める（他テナントの行は混ざらない）。
#[test]
fn wire_with_data_tag_counts_only_the_creators_context_and_other_tenants_read_their_own() {
    let (addr, _guard, core) = spawn_with_core(
        "wire-mv-with-data",
        &[
            ("alice", "tenant-a", "correct-horse"),
            ("bob", "tenant-b", "battery-staple"),
            ("carol", "tenant-c", "staple-battery"),
        ],
    );
    let mut alice = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    let mut bob = authenticate_to_ready_for_query(addr, "bob", "battery-staple");
    insert(&mut alice, 1, "ja");
    insert(&mut alice, 2, "en");
    insert(&mut bob, 3, "ja");

    send_simple_query(
        &mut alice,
        "CREATE MATERIALIZED VIEW mv AS SELECT id FROM docs",
    );
    // alice の文脈で見える行は自分の 2 行だけ。bob の 1 行は合算されない。
    assert_eq!(read_command_complete(&mut alice), "SELECT 2");
    read_ready_for_query(&mut alice);

    let (alice_ids, tag) = read_ids(&mut alice, "SELECT id FROM mv LIMIT 100");
    assert_eq!(
        (alice_ids, tag.as_str()),
        (vec!["1".into(), "2".into()], "SELECT 2")
    );
    // bob は作成していないが、認証構成から導出された文脈の実体を、commit 後のジョブの完了後に読める
    // （Issue #3944。autocommit の同期範囲は実行者の文脈だけ。流す前は初回待ちの固定文言の 55000）。
    // intentional: docs/design/matview-materialization-boundary.md
    // 3.6 の表（初回待ちは固定文言の 55000）
    send_simple_query(&mut bob, "SELECT id FROM mv LIMIT 100");
    expect_error_response_with_sqlstate(&mut bob, "55000");
    read_ready_for_query(&mut bob);
    drain_materialization_jobs(&core);
    let (bob_ids, tag) = read_ids(&mut bob, "SELECT id FROM mv LIMIT 100");
    assert_eq!((bob_ids, tag.as_str()), (vec!["3".into()], "SELECT 1"));
    // carol は行を持たないが実体化対象で、空の結果が読める（`55000` ではない）。
    let mut carol = authenticate_to_ready_for_query(addr, "carol", "staple-battery");
    let (carol_ids, tag) = read_ids(&mut carol, "SELECT id FROM mv LIMIT 100");
    assert_eq!(
        (carol_ids, tag.as_str()),
        (Vec::<String>::new(), "SELECT 0")
    );
}

/// Tx 内の matview の 1 文を送り、`expected`（`Some(SQLSTATE)` なら ErrorResponse、`None` ならコマンドタグを
/// 返す成功）を確かめて ROLLBACK する。
fn in_tx_expect(stream: &mut std::net::TcpStream, sql: &str, expected: Option<&str>) {
    send_simple_query(stream, "BEGIN");
    assert_eq!(read_command_complete(stream), "BEGIN");
    read_ready_for_query(stream);
    send_simple_query(stream, sql);
    match expected {
        Some(sqlstate) => expect_error_response_with_sqlstate(stream, sqlstate),
        None => {
            let (kind, body) = read_message(stream);
            assert_eq!(
                kind,
                b'C',
                "{sql}: expected CommandComplete, got {:?}",
                String::from_utf8_lossy(&body)
            );
        }
    }
    read_ready_for_query(stream);
    send_simple_query(stream, "ROLLBACK");
    assert_eq!(read_command_complete(stream), "ROLLBACK");
    read_ready_for_query(stream);
}

/// Tx 内の `CREATE MATERIALIZED VIEW` の全形（`WITH DATA`・`WITH NO DATA`・`IF NOT EXISTS`・別名・存在する名前・
/// しない名前）。
const TX_CREATE_STATEMENTS: [&str; 6] = [
    "CREATE MATERIALIZED VIEW mv_new AS SELECT id FROM docs",
    "CREATE MATERIALIZED VIEW mv_new AS SELECT id FROM docs WITH NO DATA",
    "CREATE MATERIALIZED VIEW mv_new (i) AS SELECT id FROM docs WITH DATA",
    "CREATE MATERIALIZED VIEW mv AS SELECT id FROM docs",
    "CREATE MATERIALIZED VIEW IF NOT EXISTS mv AS SELECT id FROM docs",
    "CREATE MATERIALIZED VIEW IF NOT EXISTS mv_new AS SELECT id FROM docs",
];

/// 認証構成に別テナントが含まれる（3 テナント）場合、autocommit は従来どおり成功し、明示 Tx 内の CREATE は全形
/// （`WITH NO DATA`・`IF NOT EXISTS`・存在する名前を含む）が固定の `42501` で拒否される（#3629 の判断。
/// autocommit は分離した実行境界のまま成功し、Tx 内の包含しない構成は `42501` に据え置く。実行境界の設計記録の 3.7 の決定）。Tx 内の `REFRESH`・`DROP` は main と同じ `0A000`（受け皿 #3703）。
/// 拒否後は ROLLBACK でき、何も変わらない。
// tracked: #3703
// intentional: docs/design/matview-materialization-boundary.md
#[test]
fn wire_cross_tenant_configuration_rejects_every_create_form_inside_a_transaction() {
    let (addr, _guard) = spawn("wire-mv-tx-cross");
    let mut alice = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    insert(&mut alice, 1, "ja");
    // autocommit は複数テナントの構成でも成功する（main と同じ）。
    send_simple_query(
        &mut alice,
        "CREATE MATERIALIZED VIEW mv AS SELECT id FROM docs",
    );
    assert_eq!(read_command_complete(&mut alice), "SELECT 1");
    read_ready_for_query(&mut alice);

    for sql in TX_CREATE_STATEMENTS {
        in_tx_expect(&mut alice, sql, Some("42501"));
    }
    for sql in [
        "REFRESH MATERIALIZED VIEW mv",
        "DROP MATERIALIZED VIEW mv",
        "DROP MATERIALIZED VIEW IF EXISTS ghost",
    ] {
        in_tx_expect(&mut alice, sql, Some("0A000"));
    }
    // 何も変わっていない: `mv` は読め、`mv_new` は作られていない。
    let (ids, _) = read_ids(&mut alice, "SELECT id FROM mv LIMIT 10");
    assert_eq!(ids, vec!["1".to_string()]);
    send_simple_query(&mut alice, "SELECT id FROM mv_new LIMIT 10");
    expect_error_response_with_sqlstate(&mut alice, "42P01");
    read_ready_for_query(&mut alice);

    // autocommit の REFRESH・DROP も従来どおり成功する。
    send_simple_query(&mut alice, "REFRESH MATERIALIZED VIEW mv");
    assert_eq!(
        read_command_complete(&mut alice),
        "REFRESH MATERIALIZED VIEW"
    );
    read_ready_for_query(&mut alice);
    send_simple_query(&mut alice, "DROP MATERIALIZED VIEW mv");
    assert_eq!(read_command_complete(&mut alice), "DROP MATERIALIZED VIEW");
    read_ready_for_query(&mut alice);
}

/// 暗黙 Tx（複数文メッセージ）は main の既存の契約で開始時に writer を取るため、別セッションが writer を
/// 保持している間は、包含しない構成の CREATE でも `55P03` が先に返る（対象が存在してもしなくても同じ応答。
/// `55P03` は writer の使用状況だけに依存する）。保持者がいなければ、同じ文が（対象の有無によらず）固定の
/// `42501` になる。明示 Tx と違い、認可より先に writer を取る。時間は計測しない。
// intentional: docs/design/matview-materialization-boundary.md
#[test]
fn wire_implicit_transaction_takes_the_writer_before_the_inclusion_rejection() {
    let (addr, _guard) = spawn("wire-mv-implicit-writer");
    let mut alice = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    let mut bob = authenticate_to_ready_for_query(addr, "bob", "battery-staple");
    insert(&mut alice, 1, "ja");
    send_simple_query(
        &mut alice,
        "CREATE MATERIALIZED VIEW mv AS SELECT id FROM docs WITH NO DATA",
    );
    assert_eq!(
        read_command_complete(&mut alice),
        "CREATE MATERIALIZED VIEW"
    );
    read_ready_for_query(&mut alice);

    let creates = [
        "CREATE MATERIALIZED VIEW mv_new AS SELECT id FROM docs",
        "CREATE MATERIALIZED VIEW mv AS SELECT id FROM docs",
        "CREATE MATERIALIZED VIEW IF NOT EXISTS mv AS SELECT id FROM docs",
        "CREATE MATERIALIZED VIEW IF NOT EXISTS mv_new AS SELECT id FROM docs WITH NO DATA",
    ];
    // bob が writer を保持する（明示 Tx の最初の書き込みで取得）。
    send_simple_query(&mut bob, "BEGIN");
    assert_eq!(read_command_complete(&mut bob), "BEGIN");
    read_ready_for_query(&mut bob);
    insert_in_open_transaction(&mut bob, 90);
    for (i, create) in creates.iter().enumerate() {
        send_simple_query(
            &mut alice,
            &format!(
                "INSERT INTO docs (id, embedding, lang) VALUES ({}, '[0.1,0.2,0.3]', 'ja') \
                 USING OPERATION_ID 'op-imp-held-{i}'; {create}",
                100 + i
            ),
        );
        expect_error_response_with_sqlstate(&mut alice, "55P03");
        read_ready_for_query(&mut alice);
    }
    send_simple_query(&mut bob, "ROLLBACK");
    assert_eq!(read_command_complete(&mut bob), "ROLLBACK");
    read_ready_for_query(&mut bob);

    // 保持者がいなければ、同じ文は対象の有無によらず固定の 42501（1 文目の INSERT も巻き戻る）。
    for (i, create) in creates.iter().enumerate() {
        send_simple_query(
            &mut alice,
            &format!(
                "INSERT INTO docs (id, embedding, lang) VALUES ({}, '[0.1,0.2,0.3]', 'ja') \
                 USING OPERATION_ID 'op-imp-free-{i}'; {create}",
                200 + i
            ),
        );
        assert_eq!(read_command_complete(&mut alice), "INSERT 0 1");
        expect_error_response_with_sqlstate(&mut alice, "42501");
        read_ready_for_query(&mut alice);
    }
    let (ids, _) = read_ids(&mut alice, "SELECT id FROM docs LIMIT 100");
    assert_eq!(ids, vec!["1".to_string()]);
}

/// 拡張クエリ（Parse／Bind／Execute／Sync）で `sql` を 1 回実行し、`(コマンドタグ, ErrorResponse の本文)` と、
/// 最後の ReadyForQuery のトランザクション状態を返す。
fn extended_once(
    stream: &mut std::net::TcpStream,
    sql: &str,
) -> (Option<String>, Option<String>, u8) {
    send_length_prefixed_message(stream, b'P', &parse_body("", sql, 0));
    send_length_prefixed_message(stream, b'B', &bind_body("", ""));
    send_length_prefixed_message(stream, b'E', &execute_body("", 0));
    send_length_prefixed_message(stream, b'S', &[]);
    let (mut tag, mut error) = (None, None);
    loop {
        let (kind, body) = read_message(stream);
        match kind {
            b'C' => {
                tag = Some(
                    String::from_utf8_lossy(&body[..body.len().saturating_sub(1)]).into_owned(),
                )
            }
            b'E' => error = Some(String::from_utf8_lossy(&body).replace('\0', " ")),
            b'Z' => return (tag, error, body.first().copied().unwrap_or(0)),
            _ => {}
        }
    }
}

/// 明示 Tx 内の拡張クエリ（Parse／Bind／Execute／Sync）でも、Execute は認可付きの経路へ入る。単一テナントの構成では
/// COMMIT 後に実体が読め、複数テナントの構成では Execute が固定の `42501` を返し、何も作られない（#3629）。
#[test]
fn wire_extended_query_inside_a_transaction_follows_the_inclusion_rule() {
    let create = "CREATE MATERIALIZED VIEW mv_x AS SELECT id FROM docs";
    // 単一テナント（包含する）: 受理され、COMMIT 後に読める。
    let (addr, _guard) = spawn_single_tenant("wire-mv-ext-single");
    let mut alice = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    insert(&mut alice, 1, "ja");
    send_simple_query(&mut alice, "BEGIN");
    assert_eq!(read_command_complete(&mut alice), "BEGIN");
    read_ready_for_query(&mut alice);
    let (tag, error, status) = extended_once(&mut alice, create);
    assert_eq!(
        (tag.as_deref(), error, status),
        (Some("SELECT 1"), None, b'T')
    );
    send_simple_query(&mut alice, "COMMIT");
    assert_eq!(read_command_complete(&mut alice), "COMMIT");
    read_ready_for_query(&mut alice);
    let (ids, _) = read_ids(&mut alice, "SELECT id FROM mv_x LIMIT 10");
    assert_eq!(ids, vec!["1".to_string()]);

    // 複数テナント（包含しない）: Execute が 42501 で、Tx は失敗状態になり、何も作られない。
    let (addr, _guard2) = spawn("wire-mv-ext-cross");
    let mut alice = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    insert(&mut alice, 1, "ja");
    send_simple_query(&mut alice, "BEGIN");
    assert_eq!(read_command_complete(&mut alice), "BEGIN");
    read_ready_for_query(&mut alice);
    let (tag, error, status) = extended_once(&mut alice, create);
    assert_eq!(tag, None);
    assert!(
        error.as_deref().is_some_and(|e| e.contains("42501")),
        "{error:?}"
    );
    assert_eq!(status, b'E');
    send_simple_query(&mut alice, "ROLLBACK");
    assert_eq!(read_command_complete(&mut alice), "ROLLBACK");
    read_ready_for_query(&mut alice);
    send_simple_query(&mut alice, "SELECT id FROM mv_x LIMIT 10");
    expect_error_response_with_sqlstate(&mut alice, "42P01");
    read_ready_for_query(&mut alice);
}

/// 認証構成のテナントが 1 つ（実行者が全文脈を包含する）なら、Tx 内の CREATE の全形が受理される。
/// 存在の有無による通常のエラー（`42P07`）は従来どおり。
#[test]
fn wire_single_tenant_configuration_accepts_create_forms_inside_a_transaction() {
    let (addr, _guard) = spawn_single_tenant("wire-mv-tx-single");
    let mut alice = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    insert(&mut alice, 1, "ja");
    send_simple_query(
        &mut alice,
        "CREATE MATERIALIZED VIEW mv AS SELECT id FROM docs",
    );
    assert_eq!(read_command_complete(&mut alice), "SELECT 1");
    read_ready_for_query(&mut alice);
    let expected: [Option<&str>; 6] = [None, None, None, Some("42P07"), None, None];
    for (sql, expected) in TX_CREATE_STATEMENTS.iter().zip(expected) {
        in_tx_expect(&mut alice, sql, expected);
    }
}

/// `WITH NO DATA` は定義だけを作り（タグ `CREATE MATERIALIZED VIEW`）、読み取りは `55000`。
/// 書き込みは `42809`。DDL 権限の無いユーザーは `42501`。
#[test]
fn wire_no_data_write_and_permission_errors() {
    let (addr, _guard) = spawn("wire-mv-errors");
    let mut bob = authenticate_to_ready_for_query(addr, "bob", "battery-staple");
    send_simple_query(
        &mut bob,
        "CREATE MATERIALIZED VIEW mv AS SELECT id FROM docs",
    );
    expect_error_response_with_sqlstate(&mut bob, "42501");
    read_ready_for_query(&mut bob);

    let mut alice = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    send_simple_query(
        &mut alice,
        "CREATE MATERIALIZED VIEW mv AS SELECT id FROM docs WITH NO DATA",
    );
    assert_eq!(
        read_command_complete(&mut alice),
        "CREATE MATERIALIZED VIEW"
    );
    read_ready_for_query(&mut alice);

    for stream in [&mut alice, &mut bob] {
        send_simple_query(stream, "SELECT id FROM mv LIMIT 10");
        expect_error_response_with_sqlstate(stream, "55000");
        read_ready_for_query(stream);
    }

    send_simple_query(
        &mut alice,
        "INSERT INTO mv (id) VALUES (9) USING OPERATION_ID 'op-mv-w'",
    );
    expect_error_response_with_sqlstate(&mut alice, "42809");
    read_ready_for_query(&mut alice);

    // `IF NOT EXISTS` の no-op は固定タグ。
    send_simple_query(
        &mut alice,
        "CREATE MATERIALIZED VIEW IF NOT EXISTS mv AS SELECT id FROM docs",
    );
    assert_eq!(
        read_command_complete(&mut alice),
        "CREATE MATERIALIZED VIEW"
    );
    read_ready_for_query(&mut alice);
}

/// 拡張クエリ（Parse／Bind／Describe portal／Execute／Sync）でも、matview の読み取りが
/// 簡易クエリと同じ列メタ・行を返す。
#[test]
fn wire_extended_query_reads_a_materialized_view() {
    let (addr, _guard) = spawn("wire-mv-extended");
    let mut alice = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    insert(&mut alice, 1, "ja");
    send_simple_query(
        &mut alice,
        "CREATE MATERIALIZED VIEW mv AS SELECT id, lang FROM docs",
    );
    assert_eq!(read_command_complete(&mut alice), "SELECT 1");
    read_ready_for_query(&mut alice);

    send_length_prefixed_message(
        &mut alice,
        b'P',
        &parse_body("", "SELECT id, lang FROM mv LIMIT 10", 0),
    );
    send_length_prefixed_message(&mut alice, b'B', &bind_body("", ""));
    send_length_prefixed_message(&mut alice, b'D', b"P\0");
    send_length_prefixed_message(&mut alice, b'E', &execute_body("", 0));
    send_length_prefixed_message(&mut alice, b'S', &[]);

    let mut kinds = Vec::new();
    let mut data_rows = 0;
    let mut tag = String::new();
    loop {
        let (kind, body) = read_message(&mut alice);
        kinds.push(kind);
        match kind {
            b'D' => data_rows += 1,
            b'C' => tag = String::from_utf8(body[..body.len() - 1].to_vec()).expect("tag"),
            b'Z' => break,
            b'E' => panic!("unexpected ErrorResponse: {body:?}"),
            _ => {}
        }
    }
    assert!(kinds.contains(&b'T'), "RowDescription expected: {kinds:?}");
    assert_eq!(data_rows, 1);
    assert_eq!(tag, "SELECT 1");
}

/// REFRESH（Issue #1665）: タグは件数を持たない固定の `REFRESH MATERIALIZED VIEW`。REFRESH 後は
/// 作成者でない別テナントの接続は、ジョブの完了まで旧実体を読み、完了後は更新後の自分の文脈の実体を読める（Issue #3943）。
#[test]
fn wire_refresh_tag_and_other_tenants_read_refreshed_rows() {
    let (addr, _guard, core) = spawn_with_core(
        "wire-mv-refresh",
        &[
            ("alice", "tenant-a", "correct-horse"),
            ("bob", "tenant-b", "battery-staple"),
            ("carol", "tenant-c", "staple-battery"),
        ],
    );
    let mut alice = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    let mut bob = authenticate_to_ready_for_query(addr, "bob", "battery-staple");
    insert(&mut alice, 1, "ja");
    insert(&mut bob, 3, "ja");
    send_simple_query(
        &mut alice,
        "CREATE MATERIALIZED VIEW mv AS SELECT id FROM docs",
    );
    assert_eq!(read_command_complete(&mut alice), "SELECT 1");
    read_ready_for_query(&mut alice);
    // 他文脈の旧実体は commit 後のジョブが書く（Issue #3944）。流しきってから REFRESH の旧実体として読む。
    drain_materialization_jobs(&core);

    insert(&mut bob, 4, "en");
    // REFRESH 前の bob は旧実体（1 行）。
    let (bob_ids, _) = read_ids(&mut bob, "SELECT id FROM mv LIMIT 100");
    assert_eq!(bob_ids, vec!["3".to_string()]);

    // DDL 権限の無い bob は 42501。
    send_simple_query(&mut bob, "REFRESH MATERIALIZED VIEW mv");
    expect_error_response_with_sqlstate(&mut bob, "42501");
    read_ready_for_query(&mut bob);

    send_simple_query(&mut alice, "REFRESH MATERIALIZED VIEW mv");
    assert_eq!(
        read_command_complete(&mut alice),
        "REFRESH MATERIALIZED VIEW"
    );
    read_ready_for_query(&mut alice);

    // 更新待ちの間、bob は自分の旧実体を返す。commit 後のジョブが流れると更新後の実体になる。
    let (bob_ids, _) = read_ids(&mut bob, "SELECT id FROM mv LIMIT 100");
    assert_eq!(bob_ids, vec!["3".to_string()]);
    drain_materialization_jobs(&core);
    let (bob_ids, _) = read_ids(&mut bob, "SELECT id FROM mv LIMIT 100");
    assert_eq!(bob_ids, vec!["3".to_string(), "4".to_string()]);
}

/// `WITH NO DATA` の REFRESH 後は全テナントの読み取りが `55000`、続く REFRESH で再び読める。
#[test]
fn wire_refresh_with_no_data_then_read_is_55000() {
    let (addr, _guard, core) = spawn_with_core(
        "wire-mv-refresh-nodata",
        &[
            ("alice", "tenant-a", "correct-horse"),
            ("bob", "tenant-b", "battery-staple"),
            ("carol", "tenant-c", "staple-battery"),
        ],
    );
    let mut alice = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    let mut bob = authenticate_to_ready_for_query(addr, "bob", "battery-staple");
    insert(&mut bob, 3, "ja");
    send_simple_query(
        &mut alice,
        "CREATE MATERIALIZED VIEW mv AS SELECT id FROM docs",
    );
    let _ = read_command_complete(&mut alice);
    read_ready_for_query(&mut alice);

    send_simple_query(&mut alice, "REFRESH MATERIALIZED VIEW mv WITH NO DATA");
    assert_eq!(
        read_command_complete(&mut alice),
        "REFRESH MATERIALIZED VIEW"
    );
    read_ready_for_query(&mut alice);
    send_simple_query(&mut bob, "SELECT id FROM mv LIMIT 10");
    expect_error_response_with_sqlstate(&mut bob, "55000");
    read_ready_for_query(&mut bob);

    send_simple_query(&mut alice, "REFRESH MATERIALIZED VIEW mv");
    let _ = read_command_complete(&mut alice);
    read_ready_for_query(&mut alice);
    // 旧実体の無い bob は、ジョブが流れるまで固定の 55000（Issue #3943。設計記録 3.6）。
    send_simple_query(&mut bob, "SELECT id FROM mv LIMIT 10");
    expect_error_response_with_sqlstate(&mut bob, "55000");
    read_ready_for_query(&mut bob);
    drain_materialization_jobs(&core);
    let (bob_ids, _) = read_ids(&mut bob, "SELECT id FROM mv LIMIT 10");
    assert_eq!(bob_ids, vec!["3".to_string()]);
}

/// `REFRESH ... CONCURRENTLY`（TABLE-42 (4)・Issue #1666）: 適格な UNIQUE 索引が無ければ `55000`、
/// 作成後は固定タグ `REFRESH MATERIALIZED VIEW` で成功し、他テナントは更新後の実体を読める。
#[test]
fn wire_refresh_concurrently_prereqs_and_tag() {
    let (addr, _guard, core) = spawn_with_core(
        "wire-mv-refresh-conc",
        &[
            ("alice", "tenant-a", "correct-horse"),
            ("bob", "tenant-b", "battery-staple"),
            ("carol", "tenant-c", "staple-battery"),
        ],
    );
    let mut alice = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    let mut bob = authenticate_to_ready_for_query(addr, "bob", "battery-staple");
    insert(&mut bob, 3, "ja");
    send_simple_query(
        &mut alice,
        "CREATE MATERIALIZED VIEW mv AS SELECT id FROM docs",
    );
    let _ = read_command_complete(&mut alice);
    read_ready_for_query(&mut alice);
    // 他文脈の旧実体は commit 後のジョブが書く（Issue #3944）。流しきってから REFRESH の旧実体として読む。
    drain_materialization_jobs(&core);
    insert(&mut bob, 4, "en");

    send_simple_query(&mut alice, "REFRESH MATERIALIZED VIEW CONCURRENTLY mv");
    expect_error_response_with_sqlstate(&mut alice, "55000");
    read_ready_for_query(&mut alice);

    send_simple_query(&mut alice, "CREATE UNIQUE INDEX mv_id ON mv (id)");
    let _ = read_command_complete(&mut alice);
    read_ready_for_query(&mut alice);
    send_simple_query(&mut alice, "REFRESH MATERIALIZED VIEW CONCURRENTLY mv");
    assert_eq!(
        read_command_complete(&mut alice),
        "REFRESH MATERIALIZED VIEW"
    );
    read_ready_for_query(&mut alice);
    let (bob_ids, _) = read_ids(&mut bob, "SELECT id FROM mv LIMIT 100");
    assert_eq!(bob_ids, vec!["3".to_string()], "pending: old entity");
    drain_materialization_jobs(&core);
    let (bob_ids, _) = read_ids(&mut bob, "SELECT id FROM mv LIMIT 100");
    assert_eq!(bob_ids, vec!["3".to_string(), "4".to_string()]);
}

/// matview への索引と `DROP MATERIALIZED VIEW`（TABLE-42 (5)・Issue #1667）の CommandComplete タグ・
/// 権限ゲート・他テナント不可視。意味論は `crates/engine/tests/table42_matview_index_drop.rs`
/// が確定オラクル。
#[test]
fn wire_index_and_drop_tags_permission_gate_and_other_tenants_see_the_drop() {
    let (addr, _guard, core) = spawn_with_core(
        "wire-mv-index-drop",
        &[
            ("alice", "tenant-a", "correct-horse"),
            ("bob", "tenant-b", "battery-staple"),
            ("carol", "tenant-c", "staple-battery"),
        ],
    );
    let mut alice = authenticate_to_ready_for_query(addr, "alice", "correct-horse");
    let mut bob = authenticate_to_ready_for_query(addr, "bob", "battery-staple");
    insert(&mut alice, 1, "ja");
    insert(&mut bob, 2, "en");

    send_simple_query(
        &mut alice,
        "CREATE MATERIALIZED VIEW mv AS SELECT id, lang FROM docs",
    );
    assert_eq!(read_command_complete(&mut alice), "SELECT 1");
    read_ready_for_query(&mut alice);
    // 他文脈の実体は commit 後のジョブが書く（Issue #3944）。
    drain_materialization_jobs(&core);

    // 索引の作成タグ。DDL 権限の無い bob は存在の有無によらず 42501。
    send_simple_query(&mut alice, "CREATE UNIQUE INDEX ux_id ON mv (id)");
    assert_eq!(read_command_complete(&mut alice), "CREATE INDEX");
    read_ready_for_query(&mut alice);
    for sql in [
        "CREATE INDEX ix_b ON mv (lang)",
        "DROP MATERIALIZED VIEW mv",
        "DROP MATERIALIZED VIEW ghost",
    ] {
        send_simple_query(&mut bob, sql);
        expect_error_response_with_sqlstate(&mut bob, "42501");
        read_ready_for_query(&mut bob);
    }
    // 索引があっても bob は自分の文脈の行だけを読む。
    let (bob_ids, _) = read_ids(&mut bob, "SELECT id FROM mv LIMIT 100");
    assert_eq!(bob_ids, vec!["2".to_string()]);

    // DROP のタグ。依存する表の RESTRICT 削除は 2BP01。
    send_simple_query(&mut alice, "DROP TABLE docs");
    expect_error_response_with_sqlstate(&mut alice, "2BP01");
    read_ready_for_query(&mut alice);
    send_simple_query(&mut alice, "DROP MATERIALIZED VIEW mv");
    assert_eq!(read_command_complete(&mut alice), "DROP MATERIALIZED VIEW");
    read_ready_for_query(&mut alice);
    // 作成していない bob の接続でも、削除後は 42P01（55000 ではない）。
    send_simple_query(&mut bob, "SELECT id FROM mv LIMIT 10");
    expect_error_response_with_sqlstate(&mut bob, "42P01");
    read_ready_for_query(&mut bob);
    // IF EXISTS の no-op も固定タグ。
    send_simple_query(&mut alice, "DROP MATERIALIZED VIEW IF EXISTS mv");
    assert_eq!(read_command_complete(&mut alice), "DROP MATERIALIZED VIEW");
    read_ready_for_query(&mut alice);
}
