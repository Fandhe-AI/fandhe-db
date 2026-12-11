//! トリガ関数の本体からのビュー書き込み（SQL-68・TABLE-43・TABLE-45・RLS-10 のポインタ、Issue #4228。設計記録:
//! `docs/design/plpgsql-subset.md` の「Issue #4228 追記」）。autocommit・明示 Tx（DDL の前後・COMMIT・ROLLBACK）で、
//! 同じ DDL を先に確定させた世界（オラクル）と結果が一致し、閉じる形は固定文言で拒否される。

use crate::sql3769_common::built;
use crate::sql3974_common::{read, run_pair_with};

const ADD_COLUMN: &str = "ALTER TABLE u ADD COLUMN extra TEXT";

/// 外側の表 `s.t`（SCHEMA 配下）の AFTER INSERT トリガが、本体から `vw`（`u` の自動更新ビュー）へ書く。
const INSERT_BODY: [&str; 4] = [
    "CREATE SCHEMA s",
    "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
    "CREATE FUNCTION fb() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO vw (id, body) VALUES (40, 'tb'); RETURN NEW; END $$",
    "CREATE TRIGGER a_ins AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION fb()",
];
const UPDATE_BODY: [&str; 5] = [
    "CREATE SCHEMA s",
    "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
    "CREATE TABLE audit (n BIGINT)",
    "CREATE FUNCTION fb() RETURNS trigger LANGUAGE plpgsql AS $$ DECLARE c BIGINT; BEGIN UPDATE vc SET body = 'z' WHERE id >= 2; IF FOUND THEN INSERT INTO audit (n) VALUES (1); END IF; RETURN NEW; END $$",
    "CREATE TRIGGER a_ins AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION fb()",
];
const DELETE_BODY: [&str; 5] = [
    "CREATE SCHEMA s",
    "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
    "CREATE TABLE audit (n BIGINT)",
    "CREATE FUNCTION fb() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN DELETE FROM vc WHERE id = 3; IF FOUND THEN INSERT INTO audit (n) VALUES (1); END IF; RETURN NEW; END $$",
    "CREATE TRIGGER a_ins AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION fb()",
];

fn leaf(body: &[&'static str], label: &str) -> crate::sql3743_common::World {
    built(label, body)
}

#[test]
fn autocommit_view_insert_update_delete_from_body() {
    let w = leaf(&INSERT_BODY, "r4228-ac-i");
    let out = read(&w, "alice", "INSERT INTO s.t (id, body) VALUES (1, 'x')");
    assert!(out.starts_with("Insert"), "{out}");
    assert_eq!(
        read(&w, "alice", "SELECT id, body FROM u ORDER BY id"),
        "ROWS [1,a;2,b;3,c;40,tb]"
    );
    let w = leaf(&UPDATE_BODY, "r4228-ac-u");
    read(&w, "alice", "INSERT INTO s.t (id, body) VALUES (1, 'x')");
    assert_eq!(
        read(&w, "alice", "SELECT id, body FROM u ORDER BY id"),
        "ROWS [1,a;2,z;3,z]"
    );
    assert_eq!(read(&w, "alice", "SELECT n FROM audit"), "ROWS [1]");
    let w = leaf(&DELETE_BODY, "r4228-ac-d");
    read(&w, "alice", "INSERT INTO s.t (id, body) VALUES (1, 'x')");
    assert_eq!(
        read(&w, "alice", "SELECT id FROM u ORDER BY id"),
        "ROWS [1;2]"
    );
    assert_eq!(read(&w, "alice", "SELECT n FROM audit"), "ROWS [1]");
}

#[test]
fn explicit_tx_matches_the_oracle_before_and_after_ddl() {
    for (i, body) in [&INSERT_BODY[..], &UPDATE_BODY[..], &DELETE_BODY[..]]
        .iter()
        .enumerate()
    {
        let body: Vec<&'static str> = body.to_vec();
        for (j, ddls) in [&[][..], &[ADD_COLUMN][..]].iter().enumerate() {
            for end in ["COMMIT", "ROLLBACK"] {
                let (a, b) = run_pair_with(
                    &format!("r4228-tx-{i}-{j}-{end}"),
                    &body,
                    ddls,
                    &["INSERT INTO s.t (id, body) VALUES (1, 'x')", end],
                    &["SELECT id, body FROM u ORDER BY id"],
                );
                assert_eq!(a, b, "{i}/{j}/{end}");
                assert!(!a[0].contains("Failed"), "{i}/{j}/{end}: {a:?}");
            }
        }
    }
}

fn body(extra: &[&str], stmt: &str) -> Vec<String> {
    let mut v = vec![
        "CREATE SCHEMA s".to_string(),
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)".to_string(),
    ];
    v.extend(extra.iter().map(|s| s.to_string()));
    v.extend([
        format!("CREATE FUNCTION fb() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN {stmt}; RETURN NEW; END $$"),
        "CREATE TRIGGER a_ins AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION fb()".to_string(),
    ]);
    v
}

/// 本体の文 `stmt` を持つ世界で、外側の INSERT の出力と基表の読みを返す。
fn probe(label: &str, extra: &[&str], stmt: &str, steps: &[&str]) -> (Vec<String>, String, String) {
    let all: Vec<String> = body(extra, stmt);
    let leaked: Vec<&'static str> = all
        .into_iter()
        .map(|s| &*Box::leak(s.into_boxed_str()))
        .collect();
    let w = built(label, &leaked);
    let out = crate::sql3974_common::script(
        &w,
        "alice",
        &mut crate::sql3743_common::operator("alice"),
        steps,
    );
    (
        out,
        read(&w, "alice", "SELECT id, body FROM u ORDER BY id"),
        read(&w, "alice", "SELECT id FROM s.t ORDER BY id"),
    )
}

// intentional: docs/design/plpgsql-subset.md
#[test]
fn closed_forms_are_rejected_with_fixed_wording() {
    let cases: [(&str, &[&str], &str, &str); 4] = [
        (
            "vv",
            &[],
            "INSERT INTO vv (id, body) VALUES (40, 'tb')",
            "55000",
        ),
        (
            "ret",
            &[],
            "INSERT INTO vw (id, body) VALUES (40, 'tb') RETURNING id",
            "0A000",
        ),
        (
            "notnull",
            &[],
            "INSERT INTO vw (body) VALUES ('tb')",
            "23502",
        ),
        (
            "sub",
            &[],
            "UPDATE vw SET body = 'q' WHERE id IN (SELECT id FROM u)",
            "42601",
        ),
    ];
    for (label, extra, stmt, want) in cases {
        let (out, u, t) = probe(&format!("r4228-closed-{label}"), extra, stmt, &[OUTER]);
        assert!(out[1].contains(want), "{label}: {out:?}");
        assert_eq!(u, "ROWS [1,a;2,b;3,c]", "{label}");
        assert_eq!(t, "ROWS []", "{label}");
    }
}

const FIXED_AFTER_DDL: &str = "0A000: not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet [Failed]";

/// セッション経路が閉じる Tx の状態（SCHEMA の DDL・保護対象 DDL の後）では、本体からのビュー書き込みも同じ固定文言で閉じる。
/// 外側の文は受理される状態を選び、基表は変わらない。
// intentional: docs/design/plpgsql-subset.md
#[test]
fn view_writes_stay_closed_after_unwired_ddl() {
    for (label, ddls) in [
        ("schema", vec!["CREATE SCHEMA q"]),
        (
            "policy",
            vec![
                "ALTER TABLE u ENABLE ROW LEVEL SECURITY",
                "CREATE POLICY p ON u FOR SELECT USING (id > 0)",
            ],
        ),
    ] {
        let (out, u, t) = probe(
            &format!("r4228-closed-ddl-{label}"),
            &[],
            "INSERT INTO vw (id, body) VALUES (40, 'tb')",
            &[&ddls[..], &[OUTER]].concat(),
        );
        assert_eq!(
            out.last().map(String::as_str),
            Some(FIXED_AFTER_DDL),
            "{label}: {out:?}"
        );
        assert!(
            out[..out.len() - 1].iter().all(|o| !o.contains("[Failed]")),
            "{label}: {out:?}"
        );
        assert_eq!(u, "ROWS [1,a;2,b;3,c]", "{label}");
        assert_eq!(t, "ROWS []", "{label}");
    }
}

#[test]
fn check_option_violation_cancels_the_outer_statement() {
    let extra = ["CREATE VIEW wco AS SELECT id, body FROM u WHERE id > 1 WITH CHECK OPTION"];
    let (out, u, t) = probe(
        "r4228-wco",
        &extra,
        "INSERT INTO wco (id, body) VALUES (1000, 'ok'); INSERT INTO wco (id, body) VALUES (0, 'bad')",
        &[OUTER],
    );
    assert!(out[1].starts_with("44000"), "{out:?}");
    assert_eq!(u, "ROWS [1,a;2,b;3,c]");
    assert_eq!(t, "ROWS []");
}

/// 本体のビュー書き込みの後は `EXCEPTION` で握りつぶせない（書き込みの試行を数える）。
// intentional: docs/design/plpgsql-subset.md
#[test]
fn exception_block_cannot_swallow_a_view_write_attempt() {
    let (out, u, t) = probe(
        "r4228-exc",
        &[],
        "BEGIN INSERT INTO vv (id, body) VALUES (40, 'tb'); EXCEPTION WHEN OTHERS THEN NULL; END",
        &[OUTER],
    );
    assert!(
        out[1].starts_with("0A000") || out[1].starts_with("55000"),
        "{out:?}"
    );
    assert_eq!(u, "ROWS [1,a;2,b;3,c]");
    assert_eq!(t, "ROWS []");
}

const OUTER: &str = "INSERT INTO s.t (id, body) VALUES (1, 'x')";
