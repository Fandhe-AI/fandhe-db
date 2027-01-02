//! 定数式の引用付きの `"current_user"` 等は、同名の列が無い名前として扱う。裸の語は値のまま
//! （SQL-37 のポインタ。Issue #4662）。

use crate::sql3748_common::{new_core, session_for, tx_as, verdict};

const WORDS: [&str; 5] = [
    "current_user",
    "session_user",
    "user",
    "current_role",
    "current_catalog",
];

const NOT_HERE: &str =
    "0A000|feature not supported: current_user and similar values are not supported in this context";
const VOLATILE: &str = "42601|unsupported SQL syntax: volatile or session-dependent value is not \
                        allowed in a constant expression";

/// `{w}` が対象の語。2 つ目は裸で書いたときの結果（`{w}` は語に置き換える）。
const FORMS: [(&str, &str); 7] = [
    (
        "INSERT INTO t (id, v) VALUES (1, {w}) USING OPERATION_ID 'a'",
        "0A000|feature not supported: {w} is not supported in this context",
    ),
    (
        "INSERT INTO t (id, v) VALUES (2, upper({w})) USING OPERATION_ID 'b'",
        VOLATILE,
    ),
    (
        "INSERT INTO t (id, v) VALUES (3, 'x' || {w}) USING OPERATION_ID 'c'",
        VOLATILE,
    ),
    (
        "CREATE TABLE d1 (id BIGINT PRIMARY KEY, v TEXT DEFAULT {w})",
        NOT_HERE,
    ),
    (
        "CREATE TABLE d2 (id BIGINT PRIMARY KEY, v TEXT DEFAULT upper({w}))",
        NOT_HERE,
    ),
    (
        "ALTER TABLE t ALTER COLUMN v SET DEFAULT upper({w})",
        NOT_HERE,
    ),
    (
        "ALTER TABLE t ADD COLUMN c2 TEXT DEFAULT upper({w})",
        NOT_HERE,
    ),
];

#[test]
fn quoted_session_words_are_names_in_constant_expressions() {
    for word in WORDS {
        let (core, _g) = new_core(&format!("sql4662-session-{word}"));
        let mut s = session_for("alice");
        let mut txn = core.new_session_transaction();
        let mut run = |sql: &str| verdict(&tx_as(&core, "alice", &mut s, &mut txn, sql));
        assert!(!run("CREATE TABLE t (id BIGINT PRIMARY KEY, v TEXT)").contains('|'));
        let missing = format!("42703|column does not exist: {word}");
        for (form, bare) in FORMS {
            let sql = form.replace("{w}", &format!("\"{word}\""));
            assert_eq!(run(&sql), missing, "{sql}");
            let sql = form.replace("{w}", word);
            let got = run(&sql);
            // 裸の `current_catalog` は単独の `VALUES` 要素で値を書ける。
            if word == "current_catalog" && sql.contains("VALUES (1,") {
                assert!(got.starts_with("Insert("), "{sql}: {got}");
            } else {
                assert_eq!(got, bare.replace("{w}", word), "{sql}");
            }
        }
        // 埋め込みの文の名前解決は実行時（普通の未知の列と同じ）。
        let body = format!(
            "CREATE FUNCTION f() RETURNS TEXT LANGUAGE plpgsql AS $$ BEGIN \
             INSERT INTO t (id, v) VALUES (4, upper(\"{word}\")); RETURN 'a'; END $$"
        );
        assert!(!run(&body).contains('|'), "{body}");
        assert_eq!(run("SELECT f()"), missing);
    }
}

/// `LANGUAGE sql` の本体と `BEGIN ATOMIC` の定数式でも、裸の語は作成の時点で拒否する。
#[test]
fn bare_session_words_are_refused_in_sql_function_bodies() {
    for word in WORDS {
        let (core, _g) = new_core(&format!("sql4662-sqlbody-{word}"));
        let mut s = session_for("alice");
        let mut txn = core.new_session_transaction();
        let mut run = |sql: &str| verdict(&tx_as(&core, "alice", &mut s, &mut txn, sql));
        assert!(!run("CREATE TABLE t (id BIGINT PRIMARY KEY, v TEXT)").contains('|'));
        let insert = format!("INSERT INTO t (id, v) VALUES (1, upper({word}))");
        for sql in [
            format!("CREATE FUNCTION a() RETURNS TEXT LANGUAGE sql AS $$ {insert}; SELECT 'a' $$"),
            format!("CREATE FUNCTION b() RETURNS TEXT LANGUAGE sql BEGIN ATOMIC {insert}; SELECT 'a'; END"),
        ] {
            assert_eq!(run(&sql), NOT_HERE, "{sql}");
        }
    }
}
