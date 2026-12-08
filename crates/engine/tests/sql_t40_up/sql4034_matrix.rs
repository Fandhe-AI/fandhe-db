//! SCHEMA 配下の表を作った Tx の拡張 `COPY` の受理（SQL-80・TABLE-27 のポインタ、Issue #4034。親 #3700）。
//!
//! 同じ Tx で作った世界・確定済み SCHEMA の配下へ作った世界の簡易・拡張 `COPY` が、作成を先に確定させた世界（オラクル）の
//! 簡易 `COPY` と、応答・Tx の状態・COMMIT 後の `public.t`・`s.t` の中身まで一致する。DDL の前に Parse した文も同じ。

use crate::sql4034_common::*;

const STMTS: [(&str, &[u8]); 5] = [
    ("COPY t TO STDOUT", b""),
    ("COPY t (id, body) FROM STDIN", b"3\tc\n4\td\n"),
    ("COPY {S}.t TO STDOUT", b""),
    ("COPY {S}.t (id, body) FROM STDIN", b"3\tc\n"),
    ("COPY (SELECT id, body FROM t ORDER BY id) TO STDOUT", b""),
];

#[test]
fn extended_copy_matches_the_autocommit_world() {
    for (kind, sch) in [(Kind::Same, "s"), (Kind::Confirmed, "se")] {
        for first in [true, false] {
            for (sql, data) in STMTS {
                let want = run_copy(
                    "sql4034-mx",
                    Kind::Oracle,
                    sch,
                    Via::Simple,
                    first,
                    sql,
                    data,
                );
                assert!(
                    want[0].starts_with("TO ") || want[0].starts_with("FROM "),
                    "oracle {sch} {first} {sql}: {}",
                    want[0]
                );
                for via in [Via::Simple, Via::ExtAfter, Via::ExtBefore] {
                    if via == Via::ExtBefore && sql.contains("{S}") {
                        continue; // 修飾名は DDL の前の Parse が失敗する。
                    }
                    let got = run_copy("sql4034-mx", kind, sch, via, first, sql, data);
                    assert_eq!(got, want, "{kind:?} {via:?} first={first} / {sql}");
                }
            }
        }
    }
}
