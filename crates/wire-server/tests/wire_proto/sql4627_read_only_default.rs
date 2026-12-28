//! `SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY` の既定が、簡易クエリの 1 通・Sync 区間の
//! 暗黙のトランザクションに効く時点の固定（SQL-38・WIRE-11・WIRE-16 のポインタ、Issue #4627）。
//! 期待値は `postgres:17.11` の実測（`scripts/pg17_compare/read_only_default/`）と同じ並び。

use crate::common;
use crate::temp_db;

use std::net::TcpStream;
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::recovery::required_op_id::LedgerMode;
use engine::sql::mode::SessionState;
use engine::storage::{Storage, Visibility};

use common::*;

const RO: &str = "SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY";
const RW: &str = "SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE";
const SHOW: &str = "SHOW transaction_read_only";
const SHOW_DEFAULT: &str = "SHOW default_transaction_read_only";

struct Server {
    s: TcpStream,
    _guard: temp_db::CleanupGuard,
}

fn serve() -> Server {
    let path = temp_db::unique_db_path("sql4627-ro-default");
    let guard = temp_db::CleanupGuard(path.clone());
    let core = Arc::new(
        EngineCore::from_storage(
            Storage::open(&path).expect("open storage"),
            Box::new(CpuScalarProvider),
        )
        .with_ledger_mode(LedgerMode::CompareOnlyWithoutLedger),
    );
    let ctx = PolicyContext::with_visibilities("tenant-a", [Visibility::Public]).expect("ctx");
    let mut admin = SessionState::default();
    admin.allow_ddl();
    for sql in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY)",
        "CREATE SEQUENCE sq",
        "CREATE FUNCTION fr() RETURNS int LANGUAGE sql AS $$ SELECT 7 $$",
        "CREATE FUNCTION fw(x bigint) RETURNS bigint LANGUAGE sql AS \
         $$ INSERT INTO t (id) VALUES (x); SELECT x $$",
    ] {
        core.execute_sql_in_session(&ctx, &mut admin, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let users = write_user_store_file(&[("alice", "tenant-a", "pw-alice")]);
    let addr = spawn_server_with_engine_ddl_users(&users, core, &["alice"]);
    Server {
        s: authenticate_to_ready_for_query(addr, "alice", "pw-alice"),
        _guard: guard,
    }
}

/// `ReadyForQuery` まで読み、`タグ`・`=先頭セル`・`!SQLSTATE`・`Z状態` を空白区切りにする。
fn cycle(s: &mut TcpStream) -> String {
    let mut out: Vec<String> = Vec::new();
    loop {
        let (kind, body) = read_message(s);
        let text = |b: &[u8]| {
            String::from_utf8_lossy(b)
                .trim_end_matches('\0')
                .to_string()
        };
        match kind {
            b'E' => {
                let code = body
                    .split(|b| *b == 0)
                    .find_map(|f| f.strip_prefix(b"C"))
                    .unwrap_or_default();
                out.push(format!("!{}", text(code)));
            }
            b'C' => out.push(text(&body).replace(' ', "_")),
            b'D' => out.push(format!("={}", text(body.get(6..).unwrap_or_default()))),
            b'G' => out.push("COPY_IN".to_string()),
            b'Z' => {
                out.push(format!("Z{}", body[0] as char));
                return out.join(" ");
            }
            _ => {}
        }
    }
}

fn simple(s: &mut TcpStream, sql: &str) -> String {
    send_simple_query(s, sql);
    cycle(s)
}

fn execute(s: &mut TcpStream, sql: &str) {
    send_length_prefixed_message(s, b'P', &parse_body("", sql, 0));
    send_length_prefixed_message(s, b'B', &bind_body("", ""));
    send_length_prefixed_message(s, b'E', &execute_body("", 0));
}

fn extended(s: &mut TcpStream, sqls: &[&str]) -> String {
    for sql in sqls {
        execute(s, sql);
    }
    send_length_prefixed_message(s, b'S', b"");
    cycle(s)
}

fn insert(id: u32) -> String {
    format!("INSERT INTO t (id) VALUES ({id})")
}

fn ids(s: &mut TcpStream) -> String {
    simple(s, "SELECT id FROM t ORDER BY id")
}

/// 受入基準の表の 4 行を、簡易・拡張クエリの両方で。
#[test]
fn autocommit_writes_are_rejected_in_both_protocols() {
    let mut srv = serve();
    let s = &mut srv.s;
    assert_eq!(simple(s, &insert(1)), "INSERT_0_1 ZI");
    assert_eq!(simple(s, RO), "SET ZI");
    for is_extended in [false, true] {
        let mut run = |sql: &str| {
            if is_extended {
                extended(s, &[sql])
            } else {
                simple(s, sql)
            }
        };
        for sql in [
            "INSERT INTO t (id) VALUES (2)",
            "UPDATE t SET id = 3 WHERE id = 1",
            "DELETE FROM t WHERE id = 1",
            "TRUNCATE t",
            "CREATE TABLE t2 (id BIGINT PRIMARY KEY)",
            "SELECT id FROM t FOR UPDATE",
            "SELECT nextval('sq')",
            "SELECT setval('sq', 9)",
            "SELECT fw(4)",
            "DO $$ BEGIN DELETE FROM t WHERE id = 1; END $$",
            "COPY t (id) FROM STDIN",
        ] {
            assert_eq!(run(sql), "!25006 ZI", "extended={is_extended}: {sql}");
        }
        assert_eq!(run("LOCK TABLE t"), "!25P01 ZI", "extended={is_extended}");
        assert_eq!(run(SHOW), "=on SHOW ZI", "extended={is_extended}");
        assert_eq!(run(SHOW_DEFAULT), "=on SHOW ZI", "extended={is_extended}");
        assert_eq!(run("SELECT fr()"), "=7 SELECT_1 ZI");
        assert_eq!(run("SELECT id FROM t"), "=1 SELECT_1 ZI");
        assert_eq!(run("BEGIN"), "BEGIN ZT");
        assert_eq!(run(&insert(5)), "!25006 ZE");
        assert_eq!(run("ROLLBACK"), "ROLLBACK ZI");
    }
    assert_eq!(simple(s, RW), "SET ZI");
    assert_eq!(simple(s, "SELECT nextval('sq')"), "=1 SELECT_1 ZI");
    assert_eq!(ids(s), "=1 SELECT_1 ZI");
}

/// 期待値の表: 送る内容と応答。`Sync` は 1 区間、`Simple` は 1 通。
enum Step {
    Simple(&'static str, &'static str),
    Sync(&'static [&'static str], &'static str),
}

fn play(steps: &[Step]) {
    let mut srv = serve();
    for (i, step) in steps.iter().enumerate() {
        match step {
            Step::Simple(sql, want) => assert_eq!(&simple(&mut srv.s, sql), want, "#{i} {sql}"),
            Step::Sync(sqls, want) => {
                assert_eq!(&extended(&mut srv.s, sqls), want, "#{i} {sqls:?}")
            }
        }
    }
}

/// 既定を変えた文と同じ通の後続の文は、通の始まりのモードのまま。
#[test]
fn a_simple_message_keeps_the_mode_of_its_start() {
    use Step::Simple as Q;
    play(&[
        Q(
            "SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY; INSERT INTO t (id) VALUES (1)",
            "SET INSERT_0_1 ZI",
        ),
        Q(SHOW_DEFAULT, "=on SHOW ZI"),
        Q("INSERT INTO t (id) VALUES (2)", "!25006 ZI"),
        Q(RW, "SET ZI"),
        Q(
            "INSERT INTO t (id) VALUES (3); \
             SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY; INSERT INTO t (id) VALUES (4)",
            "INSERT_0_1 SET INSERT_0_1 ZI",
        ),
        Q("INSERT INTO t (id) VALUES (5)", "!25006 ZI"),
        // READ WRITE へ変えても同じ通の書き込みは拒否され、`SET` も戻る。
        Q(
            "SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE; INSERT INTO t (id) VALUES (6)",
            "SET !25006 ZI",
        ),
        Q(SHOW_DEFAULT, "=on SHOW ZI"),
        Q(
            "SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE; \
             INSERT INTO t (id) VALUES (7); INSERT INTO t (id) VALUES (8)",
            "SET !25006 ZI",
        ),
        Q(SHOW_DEFAULT, "=on SHOW ZI"),
        Q(
            "SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE; SHOW transaction_read_only; \
             SHOW default_transaction_read_only; SELECT current_setting('transaction_read_only')",
            "SET =on SHOW =off SHOW =on SELECT_1 ZI",
        ),
        Q(SHOW, "=off SHOW ZI"),
        Q("INSERT INTO t (id) VALUES (9)", "INSERT_0_1 ZI"),
        Q(
            "SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY; SHOW transaction_read_only; \
             SHOW default_transaction_read_only; SELECT current_setting('transaction_read_only')",
            "SET =off SHOW =on SHOW =off SELECT_1 ZI",
        ),
        Q(SHOW, "=on SHOW ZI"),
        Q(
            "RESET ALL; SHOW transaction_read_only; INSERT INTO t (id) VALUES (10)",
            "RESET =on SHOW !25006 ZI",
        ),
        Q(SHOW_DEFAULT, "=on SHOW ZI"),
        Q("RESET ALL", "RESET ZI"),
        Q("INSERT INTO t (id) VALUES (11)", "INSERT_0_1 ZI"),
        Q(RO, "SET ZI"),
        Q("DISCARD ALL", "DISCARD_ALL ZI"),
        Q("INSERT INTO t (id) VALUES (12)", "INSERT_0_1 ZI"),
        Q(
            "SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY; SELECT 1 / 0",
            "SET !22012 ZI",
        ),
        Q("INSERT INTO t (id) VALUES (13)", "INSERT_0_1 ZI"),
        Q(
            "SELECT id FROM t ORDER BY id",
            "=1 =3 =4 =9 =11 =12 =13 SELECT_7 ZI",
        ),
    ]);
}

/// 通の途中の `BEGIN` は通の始まりのモードを継ぎ、Tx を終えた後の文は、その時点の既定で始まる。
#[test]
fn begin_and_rollback_inside_a_message_follow_postgresql() {
    use Step::Simple as Q;
    play(&[
        Q(RO, "SET ZI"),
        Q(
            "BEGIN READ WRITE; INSERT INTO t (id) VALUES (1); COMMIT",
            "BEGIN INSERT_0_1 COMMIT ZI",
        ),
        Q(
            "SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE; BEGIN; SHOW transaction_read_only",
            "SET BEGIN =on SHOW ZT",
        ),
        Q("INSERT INTO t (id) VALUES (2)", "!25006 ZE"),
        Q("ROLLBACK", "ROLLBACK ZI"),
        Q(RO, "SET ZI"),
        Q(
            "SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE; ROLLBACK; \
             INSERT INTO t (id) VALUES (3)",
            "SET ROLLBACK !25006 ZI",
        ),
        Q(SHOW_DEFAULT, "=on SHOW ZI"),
        Q(
            "BEGIN READ WRITE; ROLLBACK; INSERT INTO t (id) VALUES (4)",
            "BEGIN ROLLBACK !25006 ZI",
        ),
        Q(
            "BEGIN READ WRITE; ROLLBACK; SHOW transaction_read_only",
            "BEGIN ROLLBACK =on SHOW ZI",
        ),
        // 前の通で始めた Tx を終えた後も同じ。
        Q("BEGIN READ WRITE", "BEGIN ZT"),
        Q(
            "ROLLBACK; SHOW transaction_read_only; INSERT INTO t (id) VALUES (5)",
            "ROLLBACK =on SHOW !25006 ZI",
        ),
        Q(RW, "SET ZI"),
        Q(
            "SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY; BEGIN; \
             SHOW transaction_read_only; INSERT INTO t (id) VALUES (6)",
            "SET BEGIN =off SHOW INSERT_0_1 ZT",
        ),
        Q("COMMIT", "COMMIT ZI"),
        Q("INSERT INTO t (id) VALUES (7)", "!25006 ZI"),
        Q("SELECT id FROM t ORDER BY id", "=1 =6 SELECT_2 ZI"),
    ]);
}

/// 前の通の `ROLLBACK` が戻したセッションから、古い通のモードがよみがえらない。
#[test]
fn a_rollback_does_not_resurrect_the_mode_of_an_earlier_message() {
    use Step::Simple as Q;
    play(&[
        Q(
            "SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY; BEGIN",
            "SET BEGIN ZT",
        ),
        Q("ROLLBACK", "ROLLBACK ZI"),
        Q(RO, "SET ZI"),
        Q("INSERT INTO t (id) VALUES (1)", "!25006 ZI"),
        Q(SHOW, "=on SHOW ZI"),
        Q("SELECT id FROM t", "SELECT_0 ZI"),
    ]);
}

#[test]
fn a_sync_section_keeps_the_mode_of_its_start() {
    use Step::{Simple as Q, Sync as S};
    play(&[
        S(
            &[RO, "INSERT INTO t (id) VALUES (1)", SHOW],
            "SET INSERT_0_1 =off SHOW ZI",
        ),
        S(&["INSERT INTO t (id) VALUES (2)"], "!25006 ZI"),
        S(
            &[RW, SHOW, "INSERT INTO t (id) VALUES (3)"],
            "SET =on SHOW !25006 ZI",
        ),
        Q(SHOW_DEFAULT, "=on SHOW ZI"),
        S(&[RW], "SET ZI"),
        S(
            &[
                "INSERT INTO t (id) VALUES (4)",
                RO,
                "INSERT INTO t (id) VALUES (5)",
            ],
            "INSERT_0_1 SET INSERT_0_1 ZI",
        ),
        S(&["INSERT INTO t (id) VALUES (6)"], "!25006 ZI"),
        // Tx を終えた後の文は、その時点の既定で始まる。
        S(
            &[
                "BEGIN READ WRITE",
                "INSERT INTO t (id) VALUES (7)",
                "COMMIT",
                SHOW,
                "INSERT INTO t (id) VALUES (8)",
            ],
            "BEGIN INSERT_0_1 COMMIT =on SHOW !25006 ZI",
        ),
        S(&[RW, "BEGIN", SHOW], "SET BEGIN =on SHOW ZT"),
        Q("ROLLBACK", "ROLLBACK ZI"),
        Q(RO, "SET ZI"),
        S(
            &[RW, "COMMIT", SHOW, "INSERT INTO t (id) VALUES (9)"],
            "SET COMMIT =off SHOW INSERT_0_1 ZI",
        ),
        S(
            &[RO, "ROLLBACK", "INSERT INTO t (id) VALUES (10)"],
            "SET ROLLBACK INSERT_0_1 ZI",
        ),
        S(
            &[RO, "BEGIN", "INSERT INTO t (id) VALUES (11)", "COMMIT"],
            "SET BEGIN INSERT_0_1 COMMIT ZI",
        ),
        // 書き込む関数・COPY も区間の始まりのモードに従う。
        S(&[RW, "SELECT fw(12)"], "SET !25006 ZI"),
        S(&[RW, "COPY t (id) FROM STDIN"], "SET !25006 ZI"),
        Q(SHOW_DEFAULT, "=on SHOW ZI"),
        Q(RW, "SET ZI"),
        Q(
            "SELECT id FROM t ORDER BY id",
            "=1 =4 =5 =7 =9 =10 =11 SELECT_7 ZI",
        ),
    ]);
}

/// 区間の途中へ割り込んだ簡易クエリは区間のモードを継ぎ、割り込みの後の区間は新しい既定で始まる。
#[test]
fn an_interrupting_simple_query_joins_the_section_mode() {
    let mut srv = serve();
    let s = &mut srv.s;
    assert_eq!(simple(s, RO), "SET ZI");
    execute(s, RW);
    let show_and_insert = format!("{SHOW}; {}", insert(1));
    assert_eq!(simple(s, &show_and_insert), "SET =on SHOW !25006 ZI");
    send_length_prefixed_message(s, b'S', b"");
    assert_eq!(cycle(s), "ZI");
    assert_eq!(simple(s, SHOW_DEFAULT), "=on SHOW ZI");
    assert_eq!(simple(s, "RESET ALL"), "RESET ZI");
    execute(s, RO);
    assert_eq!(simple(s, &insert(2)), "SET INSERT_0_1 ZI");
    assert_eq!(extended(s, &[&insert(3)]), "!25006 ZI");
    assert_eq!(simple(s, "RESET ALL"), "RESET ZI");
    assert_eq!(ids(s), "=2 SELECT_1 ZI");
}

/// 区間へ割り込んだ簡易クエリの `ROLLBACK` は区間の `SET` を戻し、後の書き込みは戻った既定に従う。
#[test]
fn an_interrupting_rollback_restarts_from_the_restored_default() {
    let mut srv = serve();
    let s = &mut srv.s;
    for (before, inside, write, after, show) in [
        (RO, RW, 1, "SET ROLLBACK !25006 ZI", "=on SHOW ZI"),
        (
            RO,
            "SELECT 1",
            2,
            "=1 SELECT_1 ROLLBACK !25006 ZI",
            "=on SHOW ZI",
        ),
        (RW, RO, 3, "SET ROLLBACK INSERT_0_1 ZI", "=off SHOW ZI"),
    ] {
        assert_eq!(simple(s, before), "SET ZI");
        execute(s, inside);
        let sql = format!("ROLLBACK; {}", insert(write));
        assert_eq!(simple(s, &sql), after, "{before} / {inside}");
        send_length_prefixed_message(s, b'S', b"");
        assert_eq!(cycle(s), "ZI");
        assert_eq!(simple(s, SHOW_DEFAULT), show, "{before} / {inside}");
    }
    assert_eq!(ids(s), "=3 SELECT_1 ZI");
}

/// 読み取り専用で始まった区間・通は、問い合わせの後に `BEGIN READ WRITE` で読み書きへ変えられない。
#[test]
fn begin_read_write_after_a_query_is_25001() {
    use Step::{Simple as Q, Sync as S};
    play(&[
        Q(RO, "SET ZI"),
        S(
            &[
                "SELECT fr()",
                "BEGIN READ WRITE",
                "INSERT INTO t (id) VALUES (1)",
                "COMMIT",
            ],
            "=7 SELECT_1 !25001 ZI",
        ),
        S(
            &[
                "SELECT fr()",
                "BEGIN",
                SHOW,
                "INSERT INTO t (id) VALUES (2)",
            ],
            "=7 SELECT_1 BEGIN =on SHOW !25006 ZE",
        ),
        Q("ROLLBACK", "ROLLBACK ZI"),
        S(
            &[
                "SELECT 1",
                "BEGIN READ WRITE",
                "INSERT INTO t (id) VALUES (3)",
                "COMMIT",
            ],
            "=1 SELECT_1 !25001 ZI",
        ),
        Q(
            "SELECT 1; BEGIN READ WRITE; INSERT INTO t (id) VALUES (4); COMMIT",
            "=1 SELECT_1 !25001 ZI",
        ),
        Q(
            "SHOW TIME ZONE; BEGIN READ WRITE; INSERT INTO t (id) VALUES (5); COMMIT",
            "=UTC SHOW BEGIN INSERT_0_1 COMMIT ZI",
        ),
        // 問い合わせだけの通の後は、次の通に影響しない。
        Q("SELECT 1", "=1 SELECT_1 ZI"),
        Q("BEGIN READ WRITE", "BEGIN ZT"),
        Q("INSERT INTO t (id) VALUES (6)", "INSERT_0_1 ZT"),
        Q("COMMIT", "COMMIT ZI"),
        Q("SELECT id FROM t ORDER BY id", "=5 =6 SELECT_2 ZI"),
    ]);
}

/// 準備済み文は、準備した時点ではなく実行する区間のモードに従う。
#[test]
fn a_prepared_write_follows_the_mode_at_execute() {
    let mut srv = serve();
    let s = &mut srv.s;
    let write = "INSERT INTO t (id) VALUES (nextval('sq'))";
    send_length_prefixed_message(s, b'P', &parse_body("w", write, 0));
    send_length_prefixed_message(s, b'S', b"");
    assert_eq!(cycle(s), "ZI");
    let run = |s: &mut TcpStream| {
        send_length_prefixed_message(s, b'B', &bind_body("", "w"));
        send_length_prefixed_message(s, b'E', &execute_body("", 0));
        send_length_prefixed_message(s, b'S', b"");
        cycle(s)
    };
    assert_eq!(run(s), "INSERT_0_1 ZI");
    assert_eq!(simple(s, RO), "SET ZI");
    assert_eq!(run(s), "!25006 ZI");
    assert_eq!(simple(s, RW), "SET ZI");
    assert_eq!(run(s), "INSERT_0_1 ZI");
    assert_eq!(ids(s), "=1 =2 SELECT_2 ZI");
}
