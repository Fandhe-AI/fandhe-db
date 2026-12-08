//! SCHEMA 配下の表を作った明示 Tx の拡張クエリの `COPY` を、生バイトのクライアント越しに固定する
//! （SQL-80・TABLE-27 のポインタ、Issue #4034。親 #3700）。
//!
//! 簡易クエリと拡張クエリの応答の列（`CopyInResponse`・データ行・コマンドタグ・SQLSTATE・`ReadyForQuery` の状態）の一致、
//! `search_path` の先頭の SCHEMA への解決（`public.t` は不変）、失敗時の挙動、他テナントの同名の SCHEMA・表の不可視を確かめる。

use super::wire_sql3723_txn_extended_copy::*;

/// 同じ Tx で作った SCHEMA `s` と、確定済み SCHEMA `s` の配下へ Tx で作る表の DDL（setup は Tx の前に確定させる文）。
const WORLDS: [(&str, &[&str], &[&str]); 2] = [
    (
        "same",
        &[],
        &[
            "CREATE SCHEMA s;",
            "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT);",
        ],
    ),
    (
        "confirmed",
        &["CREATE SCHEMA s;"],
        &["CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT);"],
    ),
];

fn prepare(a: &mut std::net::TcpStream, setup: &[&str], ddl: &[&str]) {
    ok(a, CREATE_T, "CREATE TABLE", b'I');
    ok(
        a,
        "INSERT INTO t (id, body) VALUES (1, 'p');",
        "INSERT 0 1",
        b'I',
    );
    for s in setup {
        let r = simple(a, s, None);
        assert_eq!(r.err, None, "{s}");
    }
    ok(a, "BEGIN;", "BEGIN", b'T');
    for d in ddl {
        let r = simple(a, d, None);
        assert_eq!(r.err, None, "{d}");
    }
}

/// `search_path = s, public` の未修飾 `t` への拡張 `COPY` は `s.t` に入り、`public.t` は変わらない。応答は簡易クエリと一致する。
#[test]
fn extended_copy_resolves_to_the_schema_and_matches_the_simple_query() {
    for (name, setup, ddl) in WORLDS {
        let mut results = Vec::new();
        for use_extended in [false, true] {
            let (addr, _g) = serve(&format!("wire-sql4034-p0-{name}-{use_extended}"));
            let mut a = connect(addr, "alice");
            prepare(&mut a, setup, ddl);
            let r = simple(&mut a, "SET search_path = s, public;", None);
            assert_eq!(r.err, None);
            let run = if use_extended { extended } else { simple };
            let from = run(
                &mut a,
                "COPY t (id, body) FROM STDIN USING OPERATION_ID 'w4034-1'",
                Some(b"5\tx\n6\ty\n"),
            );
            assert_eq!(from.err, None, "{name}");
            assert!(from.copy_in, "{name}");
            assert_eq!(from.tags, ["COPY 2"], "{name}");
            assert_eq!(from.status, b'T', "{name}");
            let to = run(&mut a, "COPY t TO STDOUT", None);
            assert!(to.copy_out, "{name}");
            assert_eq!(to.out_rows, ["5|x", "6|y"], "{name}");
            let end = simple(&mut a, "COMMIT;", None);
            results.push((
                from,
                to,
                end,
                count_rows(&mut a, "public.t"),
                count_rows(&mut a, "s.t"),
            ));
        }
        assert_eq!(
            results[0], results[1],
            "{name}: simple and extended must agree"
        );
        assert_eq!(results[1].3, Ok(1), "{name}: public.t must not change");
        assert_eq!(results[1].4, Ok(2), "{name}");
    }
}

/// 型の不一致・存在しない表の拡張 `COPY` は、簡易クエリと同じ応答（SQLSTATE・`CopyInResponse` の有無・`E`）で、行も台帳の
/// 記録も残らない（同じ `OPERATION_ID` の `COPY` が次に受理される）。
#[test]
fn extended_copy_failures_match_the_simple_query_and_leave_nothing() {
    for (name, setup, ddl) in WORLDS {
        let mut results = Vec::new();
        for use_extended in [false, true] {
            let (addr, _g) = serve(&format!("wire-sql4034-fail-{name}-{use_extended}"));
            let mut a = connect(addr, "alice");
            let run = if use_extended { extended } else { simple };
            prepare(&mut a, setup, ddl);
            let mut seen = Vec::new();
            for (sql, data) in [
                (
                    "COPY s.t (id, body) FROM STDIN USING OPERATION_ID 'w4034-f'",
                    Some(&b"x\ta\n"[..]),
                ),
                ("COPY s.nope (id) FROM STDIN", None),
            ] {
                let r = run(&mut a, sql, data);
                assert!(r.err.is_some(), "{name}: {sql}");
                assert_eq!(r.status, b'E', "{name}: {sql}");
                assert_eq!(r.copy_in, data.is_some(), "{name}: {sql}");
                let end = simple(&mut a, "ROLLBACK;", None);
                seen.push((r, end));
                // 失敗した Tx を巻き戻し、同じ世界を組み直す。
                let r = simple(&mut a, "BEGIN;", None);
                assert_eq!(r.err, None);
                for d in ddl {
                    let r = simple(&mut a, d, None);
                    assert_eq!(r.err, None, "{name}: {d}");
                }
            }
            // 失敗した COPY の `OPERATION_ID` は台帳に残らず、同じ ID の COPY が成功する。
            let r = run(
                &mut a,
                "COPY s.t (id, body) FROM STDIN USING OPERATION_ID 'w4034-f'",
                Some(b"1\ta\n"),
            );
            assert_eq!(r.err, None, "{name}: ledger must not remember the failure");
            assert_eq!(r.tags, ["COPY 1"], "{name}");
            seen.push((r, simple(&mut a, "COMMIT;", None)));
            results.push(seen);
        }
        assert_eq!(results[0], results[1], "{name}");
    }
}

/// bob・carol が同名の SCHEMA `s`・表 `s.t` を持つ世界と持たない世界で、alice の拡張 `COPY` の応答は一致し、他テナントの
/// 行は現れない。
#[test]
fn extended_copy_does_not_see_other_tenants_names_or_rows() {
    for (name, setup, ddl) in WORLDS {
        let mut results = Vec::new();
        for others in [false, true] {
            let (addr, _g) = serve(&format!("wire-sql4034-ten-{name}-{others}"));
            if others {
                for user in ["bob", "carol"] {
                    let mut o = connect(addr, user);
                    for q in [
                        "CREATE SCHEMA s;",
                        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT);",
                        "INSERT INTO s.t (id, body) VALUES (99, 'other');",
                    ] {
                        let r = simple(&mut o, q, None);
                        assert_eq!(r.err, None, "{user}: {q}");
                    }
                }
            }
            let mut a = connect(addr, "alice");
            prepare(&mut a, setup, ddl);
            let r = simple(&mut a, "SET search_path = s, public;", None);
            assert_eq!(r.err, None);
            let from = extended(
                &mut a,
                "COPY t (id, body) FROM STDIN USING OPERATION_ID 'w4034-t'",
                Some(b"5\tx\n"),
            );
            let to = extended(&mut a, "COPY t TO STDOUT", None);
            assert!(!to.out_rows.iter().any(|r| r.contains("other")), "{name}");
            let end = simple(&mut a, "ROLLBACK;", None);
            results.push((from, to, end));
        }
        assert_eq!(
            results[0], results[1],
            "{name}: other tenants must be invisible"
        );
    }
}
