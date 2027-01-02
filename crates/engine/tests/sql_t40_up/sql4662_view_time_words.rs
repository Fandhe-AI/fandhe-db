//! 値として読む裸の日時の語を持つビュー本文は、作成の時点で拒否する（SQL-37 のポインタ。Issue #4662）。
//! 保存した本文は語の分類を持たず、読み直すと列名になる。列名として読む位置の語は作成できる。

use crate::sql3748_common::{new_core, session_for, tx_as, verdict};

const WORDS: [&str; 5] = [
    "current_date",
    "current_time",
    "current_timestamp",
    "localtime",
    "localtimestamp",
];

/// 値の位置に `{w}` を置く本文。直前の版はビューを作れて、読むと失敗するか同名の列を読んだ。
const VALUE_BODIES: [&str; 6] = [
    "SELECT id FROM c ORDER BY {w} LIMIT 5",
    "SELECT x, count(*) FROM c GROUP BY x ORDER BY {w}",
    "SELECT count(*) FILTER (WHERE {w} IS NOT NULL) FROM c",
    "SELECT count(*) FILTER (WHERE d < {w}) AS n, x FROM c GROUP BY x",
    "SELECT count(*) FILTER (WHERE d < {w}) FROM c UNION ALL SELECT count(*) FROM c",
    "SELECT count(*) FILTER (WHERE d < {w}(3)) FROM c",
];

/// 列名だけが入る位置に `{w}` を置く本文。作成でき、直接の問い合わせと同じ結果を返す。
const NAME_BODIES: [&str; 4] = [
    "SELECT DISTINCT x, {w} FROM c",
    "SELECT x, count(*) FROM c GROUP BY x, {w}",
    "SELECT count(*) AS n FROM c GROUP BY {w}",
    "SELECT {w}, count(*) FROM c GROUP BY {w} UNION ALL SELECT x, count(*) FROM c GROUP BY x",
];

const REFUSAL: &str = "42601|unsupported SQL syntax: view body uses a bare date/time word that a \
     stored view cannot keep; if it names a column, quote it";

/// 同名の列がある表と無い表の両方で確かめる。
#[test]
fn view_bodies_reading_a_time_value_are_refused_at_creation() {
    for word in WORDS {
        for column in [word, "other"] {
            let (core, _g) = new_core(&format!("sql4662-{word}-{column}"));
            let mut s = session_for("alice");
            let mut txn = core.new_session_transaction();
            let mut run = |sql: &str| verdict(&tx_as(&core, "alice", &mut s, &mut txn, sql));
            let ddl = format!(
                "CREATE TABLE c (id BIGINT PRIMARY KEY, x TEXT, d DATE, \"{column}\" TEXT)"
            );
            assert!(!run(&ddl).contains('|'), "{ddl}");
            for (i, body) in VALUE_BODIES.iter().enumerate() {
                // `current_date` は精度を取らないので、括弧つきは別の構文になる。
                if body.contains("{w}(3)") && word == "current_date" {
                    continue;
                }
                let body = body.replace("{w}", word);
                for head in ["CREATE VIEW", "CREATE MATERIALIZED VIEW"] {
                    let sql = format!("{head} v{i} AS {body}");
                    assert_eq!(run(&sql), REFUSAL, "{column}: {sql}");
                }
                let read = run(&format!("SELECT * FROM v{i}"));
                assert!(read.starts_with("42P01|"), "{column}: {body}: {read}");
            }
        }
    }
}

#[test]
fn view_bodies_reading_a_column_by_name_are_still_created() {
    for word in WORDS {
        let (core, _g) = new_core(&format!("sql4662-names-{word}"));
        let mut s = session_for("alice");
        let mut txn = core.new_session_transaction();
        let mut run = |sql: &str| verdict(&tx_as(&core, "alice", &mut s, &mut txn, sql));
        for sql in [
            format!("CREATE TABLE c (id BIGINT PRIMARY KEY, x TEXT, \"{word}\" TEXT)"),
            format!(
                "INSERT INTO c (id, x, \"{word}\") VALUES (1, 'p', 'a'), (2, 'q', 'b') \
                 USING OPERATION_ID 'w'"
            ),
        ] {
            assert!(!run(&sql).contains('|'), "{sql}");
        }
        for (i, body) in NAME_BODIES.iter().enumerate() {
            let body = body.replace("{w}", word);
            let create = run(&format!("CREATE VIEW v{i} AS {body}"));
            assert!(!create.contains('|'), "{body}: {create}");
            let direct = run(&body);
            assert!(direct.starts_with("rows "), "{body}: {direct}");
            assert_eq!(run(&format!("SELECT * FROM v{i}")), direct, "{body}");
        }
    }
}

/// `LATERAL` と `WHERE` の副問い合わせで、語が列名だけが入る位置にある本文。作成でき、読み取りは直接の
/// 問い合わせと同じ結果かエラーになる。
const NAME_NESTED_BODIES: [&str; 7] = [
    "SELECT a.id FROM c a JOIN LATERAL (SELECT b.id FROM c b WHERE b.id = a.id LIMIT 1) l ON true \
     ORDER BY {w} LIMIT 5",
    "SELECT a.id, {w} FROM c a JOIN LATERAL (SELECT b.id FROM c b WHERE b.id = a.id LIMIT 1) l \
     ON true LIMIT 5",
    "SELECT a.id FROM c a JOIN LATERAL (SELECT b.id FROM c b WHERE b.id = a.id LIMIT 1) l ON true \
     WHERE a.d < {w} LIMIT 5",
    "SELECT count(*) FROM c WHERE id = (SELECT max(id) FROM c GROUP BY {w})",
    "SELECT count(*) FROM c WHERE NOT id = (SELECT max(id) FROM c GROUP BY {w})",
    "SELECT count(*) FROM c WHERE x = 'p' OR id = (SELECT max(id) FROM c GROUP BY {w})",
    "SELECT a.id FROM c a JOIN LATERAL (SELECT b.id FROM c b WHERE b.id = a.id LIMIT 1) l \
     ON true AND a.x = {w} LIMIT 5",
];

/// `LATERAL` の内側と副問い合わせの中で、語が値の位置にある本文。
const VALUE_NESTED_BODIES: [&str; 7] = [
    "SELECT a.id FROM c a JOIN LATERAL (SELECT b.id FROM c b WHERE b.id = a.id ORDER BY {w} \
     LIMIT 1) l ON true LIMIT 5",
    "SELECT x FROM c WHERE id IN (SELECT id FROM c ORDER BY {w} LIMIT 1) LIMIT 5",
    "SELECT count(*) FROM c WHERE id IN (SELECT id FROM c ORDER BY {w} LIMIT 1)",
    "SELECT x FROM c WHERE id = (SELECT max(id) FILTER (WHERE d < {w}) FROM c) LIMIT 5",
    // 外側参照を含む `WHERE` の連言は依存先列挙の解析に現れない。
    "SELECT a.id FROM c a JOIN LATERAL (SELECT b.id FROM c b WHERE a.d < {w} LIMIT 1) l ON true \
     LIMIT 5",
    "SELECT a.id FROM c a JOIN LATERAL (SELECT b.id FROM c b WHERE b.id = a.id OR b.d < {w} \
     LIMIT 1) l ON true LIMIT 5",
    "SELECT a.id FROM c a JOIN LATERAL (SELECT b.id FROM c b WHERE b.id = a.id AND b.d \
     BETWEEN {w} AND {w} LIMIT 1) l ON true LIMIT 5",
];

/// `LATERAL` の内側が非修飾の外側参照を持つ本文。語が括弧の外にあれば作成でき、直接の問い合わせと同じになる。
#[test]
fn lateral_bodies_with_unqualified_outer_references_keep_name_positions() {
    for word in WORDS {
        let (core, _g) = new_core(&format!("sql4662-unqualified-{word}"));
        let mut s = session_for("alice");
        let mut txn = core.new_session_transaction();
        let mut run = |sql: &str| verdict(&tx_as(&core, "alice", &mut s, &mut txn, sql));
        for sql in [
            format!("CREATE TABLE c (id BIGINT PRIMARY KEY, pk BIGINT, \"{word}\" TEXT)"),
            "CREATE TABLE r (id BIGINT PRIMARY KEY, k BIGINT, x BIGINT)".to_string(),
            format!(
                "INSERT INTO c (id, pk, \"{word}\") VALUES (1, 1, 'b'), (2, 2, 'a') \
                 USING OPERATION_ID 'w'"
            ),
            "INSERT INTO r (id, k, x) VALUES (1, 1, 1), (2, 2, 2) USING OPERATION_ID 'x'"
                .to_string(),
        ] {
            assert!(!run(&sql).contains('|'), "{sql}");
        }
        let body = format!(
            "SELECT a.id FROM c a JOIN LATERAL (SELECT t.id FROM r t WHERE t.k = a.id AND t.x = pk \
             LIMIT 2) l ON true ORDER BY {word} LIMIT 5"
        );
        let create = run(&format!("CREATE VIEW v AS {body}"));
        assert!(!create.contains('|'), "{body}: {create}");
        let direct = run(&body);
        assert!(direct.starts_with("rows "), "{body}: {direct}");
        assert_eq!(run("SELECT * FROM v"), direct, "{body}");
        let sql = format!(
            "CREATE VIEW r0 AS SELECT a.id FROM c a JOIN LATERAL (SELECT t.id FROM r t \
             WHERE t.k = a.id AND t.x = pk ORDER BY {word} LIMIT 2) l ON true LIMIT 5"
        );
        assert_eq!(run(&sql), REFUSAL, "{sql}");
    }
}

#[test]
fn nested_view_bodies_are_judged_by_how_the_word_is_read() {
    for word in WORDS {
        for column in [word, "other"] {
            let (core, _g) = new_core(&format!("sql4662-nested-{word}-{column}"));
            let mut s = session_for("alice");
            let mut txn = core.new_session_transaction();
            let mut run = |sql: &str| verdict(&tx_as(&core, "alice", &mut s, &mut txn, sql));
            for sql in [
                format!(
                    "CREATE TABLE c (id BIGINT PRIMARY KEY, x TEXT, d DATE, \"{column}\" TEXT)"
                ),
                format!(
                    "INSERT INTO c (id, x, d, \"{column}\") VALUES (1, 'p', '2000-01-01', 'b'), \
                     (2, 'r', '2999-01-01', 'a') USING OPERATION_ID 'w'"
                ),
            ] {
                assert!(!run(&sql).contains('|'), "{sql}");
            }
            for (i, body) in NAME_NESTED_BODIES.iter().enumerate() {
                let body = body.replace("{w}", word);
                let create = run(&format!("CREATE VIEW n{i} AS {body}"));
                assert!(!create.contains('|'), "{column}: {body}: {create}");
                let direct = run(&body);
                assert_eq!(
                    run(&format!("SELECT * FROM n{i}")),
                    direct,
                    "{column}: {body}"
                );
            }
            for (i, body) in VALUE_NESTED_BODIES.iter().enumerate() {
                let body = body.replace("{w}", word);
                let sql = format!("CREATE VIEW r{i} AS {body}");
                assert_eq!(run(&sql), REFUSAL, "{column}: {sql}");
            }
        }
    }
}

/// `WHERE` の値の語は、本文の形の検査で作成できない。`JOIN` の `ORDER BY` は列名だけが入る位置で、
/// 直接の問い合わせとビューの読み取りは同じエラーになる（#3534 の範囲）。
#[test]
fn where_and_join_bodies_keep_their_previous_verdicts() {
    for word in WORDS {
        for column in [word, "other"] {
            let (core, _g) = new_core(&format!("sql4662-where-{word}-{column}"));
            let mut s = session_for("alice");
            let mut txn = core.new_session_transaction();
            let mut run = |sql: &str| verdict(&tx_as(&core, "alice", &mut s, &mut txn, sql));
            let ddl = format!(
                "CREATE TABLE c (id BIGINT PRIMARY KEY, x TEXT, d DATE, \"{column}\" TEXT)"
            );
            assert!(!run(&ddl).contains('|'), "{ddl}");
            for body in [
                "SELECT id FROM c WHERE d < {w} LIMIT 5",
                "SELECT count(*) AS n FROM c WHERE d < {w}",
            ] {
                let sql = format!("CREATE VIEW w AS {}", body.replace("{w}", word));
                let got = run(&sql);
                assert!(got.starts_with("42601|"), "{column}: {sql}: {got}");
            }
            let body =
                format!("SELECT a.id FROM c a JOIN c b ON a.id = b.id ORDER BY {word} LIMIT 2");
            let direct = run(&body);
            let code = if column == word { "42702|" } else { "42703|" };
            assert!(direct.starts_with(code), "{column}: {body}: {direct}");
            let create = run(&format!("CREATE VIEW j AS {body}"));
            assert!(!create.contains('|'), "{column}: {body}: {create}");
            assert_eq!(run("SELECT * FROM j"), direct, "{column}: {body}");
        }
    }
}
