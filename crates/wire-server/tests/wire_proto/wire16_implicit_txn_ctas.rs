//! 暗黙トランザクション（`BEGIN` を含まない複数文メッセージ）内の `CREATE TABLE ... AS`
//! （CTAS）の応答・原子性・台帳・テナント境界を、生バイトの wire クライアント越しに固定する
//! 結合テスト（Issue #3863。ポインタ: WIRE-16・SQL-52・SQL-80・SQL-31）。
//!
//! Tx 内の CTAS の受理は engine 側の `sql_t40_up/sql80_txn_ctas.rs`・`sql80_txn_ctas_ledger.rs`・
//! `sql3861_txn_ctas_schema_target.rs` が固定する。本ファイルは wire の簡易クエリ 1 メッセージの
//! 暗黙 Tx で、コマンドタグ（autocommit の CTAS と同形）・後続文の失敗でメッセージ全体が戻ること・
//! 台帳の再送（`23505`）と別の文での再利用（`22023`）・3 テナントの非干渉が観測できることを確かめる。
//! 設計記録: `docs/design/explicit-transaction.md`・`docs/design/wire-multi-statement.md`。
//!
//! public の表名はテナント間で共有のカタログのため、同名の作成が互いを妨げない観測は
//! テナントごとの SCHEMA 配下（`s.dst`）を作成先にした形で固定する。同じ Tx（同じメッセージ）内の
//! `operation_id` の再利用は台帳の照合より前に `25000` になるため、`23505`・`22023` は確定後の
//! 別メッセージでの再送・再利用として固定する。

use crate::common;
use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::storage::Storage;

use common::*;

fn new_core() -> (Arc<EngineCore>, temp_db::CleanupGuard) {
    let path = temp_db::unique_db_path("wire16-implicit-ctas");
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

/// DDL 権限つきの 3 ユーザー（alice→tenant-a・bob→tenant-b・carol→tenant-c）で接続する。
fn connect_three(core: Arc<EngineCore>) -> (TcpStream, TcpStream, TcpStream) {
    let users_path = write_user_store_file(&[
        ("alice", "tenant-a", "pw-alice"),
        ("bob", "tenant-b", "pw-bob"),
        ("carol", "tenant-c", "pw-carol"),
    ]);
    let addr = spawn_server_with_engine_ddl_users(&users_path, core, &["alice", "bob", "carol"]);
    (
        authenticate_to_ready_for_query(addr, "alice", "pw-alice"),
        authenticate_to_ready_for_query(addr, "bob", "pw-bob"),
        authenticate_to_ready_for_query(addr, "carol", "pw-carol"),
    )
}

fn expect_tag(stream: &mut TcpStream, sql: &str, tag: &str) {
    send_simple_query(stream, sql);
    assert_eq!(read_command_complete(stream), tag, "{sql}");
    assert_eq!(read_ready_for_query_status(stream), b'I', "{sql}");
}

fn expect_error(stream: &mut TcpStream, sql: &str, sqlstate: &str) {
    send_simple_query(stream, sql);
    expect_error_response_with_sqlstate(stream, sqlstate);
    assert_eq!(read_ready_for_query_status(stream), b'I', "{sql}");
}

/// `SELECT id FROM <table>` の id を昇順で返す（表が無ければ panic するため存在する表だけに使う）。
fn ids(stream: &mut TcpStream, table: &str) -> Vec<String> {
    send_simple_query(
        stream,
        &format!("SELECT id FROM {table} ORDER BY id LIMIT 100"),
    );
    let _ = read_row_description(stream);
    let mut out = Vec::new();
    loop {
        let (kind, body) = read_message(stream);
        match kind {
            b'D' => {
                let flen = i32::from_be_bytes([body[2], body[3], body[4], body[5]]) as usize;
                out.push(String::from_utf8(body[6..6 + flen].to_vec()).expect("utf8"));
            }
            b'C' => {}
            b'Z' => return out,
            other => panic!("unexpected message {other}"),
        }
    }
}

fn strs(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

/// `ErrorResponse` 本体から SQLSTATE（フィールド `C`）を取り出す。
fn sqlstate_of(body: &[u8]) -> String {
    let mut rest = body;
    while let Some((&tag, tail)) = rest.split_first() {
        if tag == 0 {
            break;
        }
        let end = tail.iter().position(|&b| b == 0).unwrap_or(tail.len());
        if tag == b'C' {
            return String::from_utf8_lossy(&tail[..end]).to_string();
        }
        rest = tail.get(end + 1..).unwrap_or(&[]);
    }
    String::new()
}

/// 1 メッセージを送り `ReadyForQuery` までの応答を正規化列で返す
/// （`CommandComplete` はタグ、`ErrorResponse` は `E:<SQLSTATE>`、`NoticeResponse` は `N`、
/// `ReadyForQuery` は `Z:<状態>`）。autocommit のオラクルと暗黙 Tx の応答列を同形で比較する。
fn responses(stream: &mut TcpStream, sql: &str) -> Vec<String> {
    send_simple_query(stream, sql);
    let mut out = Vec::new();
    loop {
        let (kind, body) = read_message(stream);
        match kind {
            b'C' => out.push(String::from_utf8_lossy(&body[..body.len() - 1]).to_string()),
            b'E' => out.push(format!("E:{}", sqlstate_of(&body))),
            b'N' => out.push("N".to_string()),
            b'Z' => {
                out.push(format!("Z:{}", *body.last().expect("status") as char));
                return out;
            }
            other => panic!("unexpected message {other}"),
        }
    }
}

/// 世界の種。alice は src に 2 行、bob は 1 行、carol は 3 行。alice と bob は同名 SCHEMA `s` と
/// `s.src` に別内容の行を持つ（SCHEMA は CTAS と別メッセージで作る）。
fn seed(alice: &mut TcpStream, bob: &mut TcpStream, carol: &mut TcpStream) {
    expect_tag(
        alice,
        "CREATE TABLE src (id BIGINT PRIMARY KEY, a INTEGER, t TEXT)",
        "CREATE TABLE",
    );
    let rows: [(&mut TcpStream, &str, &[u32]); 3] = [
        (alice, "alice", &[1, 2]),
        (bob, "bob", &[3]),
        (carol, "carol", &[4, 5, 6]),
    ];
    for (stream, who, ids) in rows {
        for id in ids {
            expect_tag(
                stream,
                &format!(
                    "INSERT INTO src (id, a, t) VALUES ({id}, {}, 'r{id}') \
                     USING OPERATION_ID 'seed-{who}-{id}'",
                    id * 10
                ),
                "INSERT 0 1",
            );
        }
    }
    let schema_rows: [(&mut TcpStream, &str, &[u32]); 2] =
        [(alice, "alice", &[101]), (bob, "bob", &[201, 202])];
    for (stream, who, ids) in schema_rows {
        expect_tag(stream, "CREATE SCHEMA s", "CREATE SCHEMA");
        expect_tag(
            stream,
            "CREATE TABLE s.src (id BIGINT PRIMARY KEY, a INTEGER, t TEXT)",
            "CREATE TABLE",
        );
        for id in ids {
            expect_tag(
                stream,
                &format!(
                    "INSERT INTO s.src (id, a, t) VALUES ({id}, 0, 's{id}') \
                     USING OPERATION_ID 'seed-s-{who}-{id}'"
                ),
                "INSERT 0 1",
            );
        }
    }
}

fn setup() -> (
    Arc<EngineCore>,
    temp_db::CleanupGuard,
    TcpStream,
    TcpStream,
    TcpStream,
) {
    let (core, guard) = new_core();
    let (mut a, mut b, mut c) = connect_three(core.clone());
    seed(&mut a, &mut b, &mut c);
    (core, guard, a, b, c)
}

fn insert_sql(id: u32, op: &str) -> String {
    format!("INSERT INTO src (id, a, t) VALUES ({id}, {id}, 'x') USING OPERATION_ID '{op}'")
}

/// 単文のオラクル応答の先頭に、先行 INSERT のタグを足した応答列にする。
fn with_insert(oracle: &[String]) -> Vec<String> {
    let mut out = vec!["INSERT 0 1".to_string()];
    out.extend_from_slice(oracle);
    out
}

/// (R1) INSERT と CTAS は 1 つの暗黙 Tx で確定し、タグは autocommit の CTAS と同形になる。
#[test]
fn insert_then_ctas_commits_as_one_implicit_transaction_with_autocommit_tags() {
    let (_core, _guard, mut alice, _bob, _carol) = setup();

    assert_eq!(
        responses(
            &mut alice,
            "CREATE TABLE oracle AS SELECT id, a, t FROM src"
        ),
        strs(&["SELECT 2", "Z:I"])
    );
    assert_eq!(
        responses(
            &mut alice,
            &format!(
                "{}; CREATE TABLE dst AS SELECT id, a, t FROM src",
                insert_sql(7, "imp-1")
            )
        ),
        strs(&["INSERT 0 1", "SELECT 3", "Z:I"])
    );
    assert_eq!(ids(&mut alice, "dst"), strs(&["1", "2", "7"]));

    // WITH NO DATA は autocommit のオラクルと同じ `CREATE TABLE AS` タグ。
    let oracle = responses(
        &mut alice,
        "CREATE TABLE e_oracle AS SELECT id FROM src WITH NO DATA",
    );
    let implicit = responses(
        &mut alice,
        &format!(
            "{}; CREATE TABLE e AS SELECT id FROM src WITH NO DATA",
            insert_sql(8, "imp-2")
        ),
    );
    assert_eq!(oracle, strs(&["CREATE TABLE AS", "Z:I"]));
    assert_eq!(implicit, with_insert(&oracle));

    // 既存名への IF NOT EXISTS の no-op も、autocommit のオラクルと応答の形（Notice 含む）が一致する。
    let oracle = responses(
        &mut alice,
        "CREATE TABLE IF NOT EXISTS dst AS SELECT id FROM src",
    );
    let implicit = responses(
        &mut alice,
        &format!(
            "{}; CREATE TABLE IF NOT EXISTS dst AS SELECT id FROM src",
            insert_sql(9, "imp-3")
        ),
    );
    assert_eq!(implicit, with_insert(&oracle));
    // no-op のため dst は増えない。
    assert_eq!(ids(&mut alice, "dst"), strs(&["1", "2", "7"]));
}

/// (R2) CTAS の後の文が失敗するとメッセージ全体が戻り、接続は `'I'` のまま。
/// 同じメッセージを失敗文なしで再送すると通る（カタログ・台帳に残骸が無い）。
#[test]
fn failure_after_ctas_rolls_back_insert_and_table_and_connection_stays_usable() {
    let (_core, _guard, mut alice, _bob, _carol) = setup();

    let msg = |tail: &str| {
        format!(
            "{}; CREATE TABLE dst2 AS SELECT id FROM src USING OPERATION_ID 'ctas-2'{tail}",
            insert_sql(8, "imp-2")
        )
    };
    assert_eq!(
        responses(&mut alice, &msg("; SELECT id FROM no_such_table LIMIT 1")),
        strs(&["INSERT 0 1", "SELECT 3", "E:42P01", "Z:I"])
    );
    assert_eq!(ids(&mut alice, "src"), strs(&["1", "2"]));
    expect_error(&mut alice, "SELECT id FROM dst2 LIMIT 1", "42P01");

    assert_eq!(
        responses(&mut alice, &msg("")),
        strs(&["INSERT 0 1", "SELECT 3", "Z:I"])
    );
    assert_eq!(ids(&mut alice, "dst2"), strs(&["1", "2", "8"]));

    // 失敗文が INSERT の変種でも同じく全体が戻る。
    assert_eq!(
        responses(
            &mut alice,
            &format!(
                "{}; CREATE TABLE dst3 AS SELECT id FROM src; \
                 INSERT INTO no_such_table (id) VALUES (1) USING OPERATION_ID 'bad-1'",
                insert_sql(9, "imp-4")
            )
        ),
        strs(&["INSERT 0 1", "SELECT 4", "E:42P01", "Z:I"])
    );
    expect_error(&mut alice, "SELECT id FROM dst3 LIMIT 1", "42P01");
    assert_eq!(ids(&mut alice, "src"), strs(&["1", "2", "8"]));
}

/// (R3) 確定後の同じ CTAS の再送は `23505`、別の文での `operation_id` の再利用は `22023`。
/// autocommit の単文と同じ SQLSTATE になり、いずれの場合も同じメッセージの INSERT は残らない。
/// 同じメッセージ内での再利用は台帳の照合より前に `25000` で全体が戻る。
#[test]
fn ledgered_ctas_replay_is_23505_and_reuse_by_another_statement_is_22023() {
    let (_core, _guard, mut alice, _bob, _carol) = setup();

    // オラクル（autocommit の単文）。
    assert_eq!(
        responses(
            &mut alice,
            "CREATE TABLE oracle AS SELECT id, a FROM src USING OPERATION_ID 'op-o'"
        ),
        strs(&["SELECT 2", "Z:I"])
    );
    let oracle_replay = responses(
        &mut alice,
        "CREATE TABLE oracle AS SELECT id, a FROM src USING OPERATION_ID 'op-o'",
    );
    let oracle_reuse = responses(
        &mut alice,
        "CREATE TABLE oracle AS SELECT id FROM src USING OPERATION_ID 'op-o'",
    );
    assert_eq!(oracle_replay, strs(&["E:23505", "Z:I"]));
    assert_eq!(oracle_reuse, strs(&["E:22023", "Z:I"]));

    // 暗黙 Tx で確定する。
    let ctas = "CREATE TABLE dst AS SELECT id, a FROM src USING OPERATION_ID 'op-1'";
    assert_eq!(
        responses(&mut alice, &format!("{}; {ctas}", insert_sql(9, "ins-1"))),
        strs(&["INSERT 0 1", "SELECT 3", "Z:I"])
    );

    // 再送（INSERT は新しい operation_id・新しい id）。
    assert_eq!(
        responses(&mut alice, &format!("{}; {ctas}", insert_sql(10, "ins-2"))),
        with_insert(&oracle_replay)
    );
    assert_eq!(ids(&mut alice, "src"), strs(&["1", "2", "9"]));

    // 別の文での再利用。
    assert_eq!(
        responses(
            &mut alice,
            &format!(
                "{}; CREATE TABLE dst AS SELECT id FROM src USING OPERATION_ID 'op-1'",
                insert_sql(11, "ins-3")
            )
        ),
        with_insert(&oracle_reuse)
    );
    assert_eq!(ids(&mut alice, "src"), strs(&["1", "2", "9"]));

    // 同じメッセージ内の再利用は 25000 で全体が戻る。
    assert_eq!(
        responses(
            &mut alice,
            "CREATE TABLE d3 AS SELECT id FROM src USING OPERATION_ID 'dup'; \
             INSERT INTO src (id, a, t) VALUES (12, 12, 'x') USING OPERATION_ID 'dup'"
        ),
        strs(&["SELECT 3", "E:25000", "Z:I"])
    );
    expect_error(&mut alice, "SELECT id FROM d3 LIMIT 1", "42P01");
}

/// (R4) 3 テナントの境界。public の作成先は他テナントから行が見えず、タグの件数も自分の行だけ。
/// 各テナントの同名 SCHEMA 配下を作成先にすると、同名の作成が互いを妨げず、
/// 他テナントからは存在しない名前と同じ SQLSTATE（`3F000`）になる。台帳はテナント単位。
#[test]
fn three_tenants_do_not_see_each_others_ctas_and_same_names_do_not_interfere() {
    let (_core, _guard, mut alice, mut bob, mut carol) = setup();

    // public の作成先（別名の表）。各操作は逐次化する。
    let plan: [(&mut TcpStream, &str, u32, &str); 3] = [
        (&mut alice, "alice", 30, "SELECT 3"),
        (&mut bob, "bob", 31, "SELECT 2"),
        (&mut carol, "carol", 32, "SELECT 4"),
    ];
    for (stream, who, id, tag) in plan {
        assert_eq!(
            responses(
                stream,
                &format!(
                    "{}; CREATE TABLE d_{who} AS SELECT id, a, t FROM src",
                    insert_sql(id, &format!("x-{who}"))
                )
            ),
            strs(&["INSERT 0 1", tag, "Z:I"])
        );
    }
    assert_eq!(ids(&mut alice, "d_alice"), strs(&["1", "2", "30"]));
    assert_eq!(ids(&mut bob, "d_bob"), strs(&["3", "31"]));
    assert_eq!(ids(&mut carol, "d_carol"), strs(&["4", "5", "6", "32"]));
    // 他テナントの接続からは作成先の行が見えない。
    assert!(ids(&mut bob, "d_alice").is_empty());
    assert!(ids(&mut carol, "d_alice").is_empty());
    assert!(ids(&mut alice, "d_bob").is_empty());
    assert!(ids(&mut carol, "d_bob").is_empty());
    assert!(ids(&mut alice, "d_carol").is_empty());
    assert!(ids(&mut bob, "d_carol").is_empty());

    // 同名の SCHEMA 配下を別内容で作る。
    assert_eq!(
        responses(
            &mut alice,
            "INSERT INTO s.src (id, a, t) VALUES (102, 0, 'z') USING OPERATION_ID 'sx-alice'; \
             CREATE TABLE s.dst AS SELECT id FROM s.src"
        ),
        strs(&["INSERT 0 1", "SELECT 2", "Z:I"])
    );
    assert_eq!(
        responses(
            &mut bob,
            "INSERT INTO s.src (id, a, t) VALUES (203, 0, 'z') USING OPERATION_ID 'sx-bob'; \
             CREATE TABLE s.dst AS SELECT id FROM s.src"
        ),
        strs(&["INSERT 0 1", "SELECT 3", "Z:I"])
    );
    assert_eq!(ids(&mut alice, "s.dst"), strs(&["101", "102"]));
    assert_eq!(ids(&mut bob, "s.dst"), strs(&["201", "202", "203"]));
    // carol は s を持たない。存在情報を漏らさない。
    // 存在しない SCHEMA の参照は `3F000`（自テナントに無い `s` も、一度も作られていない名前も同じ）。
    expect_error(&mut carol, "SELECT id FROM s.dst LIMIT 1", "3F000");
    expect_error(
        &mut carol,
        "SELECT id FROM never_made_schema.dst LIMIT 1",
        "3F000",
    );

    // 台帳はテナント単位: 同じ operation_id 文字列でも bob は alice と衝突しない。
    let ledgered = "CREATE TABLE s.dst2 AS SELECT id FROM s.src USING OPERATION_ID 'shared-op'";
    assert_eq!(
        responses(
            &mut alice,
            &format!("{}; {ledgered}", insert_sql(33, "l-alice"))
        ),
        strs(&["INSERT 0 1", "SELECT 2", "Z:I"])
    );
    assert_eq!(
        responses(
            &mut bob,
            &format!("{}; {ledgered}", insert_sql(34, "l-bob"))
        ),
        strs(&["INSERT 0 1", "SELECT 3", "Z:I"])
    );

    // 暗黙 Tx 内の失敗応答はテナントによらず同一（他テナントの情報が混ざらない）。
    let fail = "CREATE TABLE f AS SELECT id FROM src; SELECT id FROM no_such_table LIMIT 1";
    send_simple_query(&mut alice, fail);
    send_simple_query(&mut bob, fail);
    let mut errors = Vec::new();
    for stream in [&mut alice, &mut bob] {
        let (kind, _) = read_message(stream);
        assert_eq!(kind, b'C');
        let (kind, body) = read_message(stream);
        assert_eq!(kind, b'E');
        errors.push(body);
        assert_eq!(read_ready_for_query_status(stream), b'I');
    }
    assert_eq!(errors[0], errors[1]);
}
