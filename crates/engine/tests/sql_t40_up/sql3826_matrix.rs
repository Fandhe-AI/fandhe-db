//! 本文がビューを指す `CREATE VIEW`・`CREATE OR REPLACE VIEW` を DDL を積んだ Tx で流す形の、入口別の固定
//! （SQL-80 のポインタ、Issue #3826。設計記録: `docs/design/explicit-transaction.md`「#3826 の実装記録」）。
//! オラクルは同じ DDL を autocommit で確定させた世界。

use crate::sql3826_common::*;

/// 簡易・拡張の各入口で、結果がオラクルと一致し、絶対値（受理は `ok`・拒否は期待の SQLSTATE）も固定する。
/// 受理は確定後の状態までオラクルと一致する。拒否は Tx 全体が戻るため、先行 DDL も残らない（基準の世界と同じ状態）。
#[test]
fn matches_oracle_for_every_entry() {
    let (base, _g) = world("sql3826-base", false);
    let base_state = state(&base, "alice");
    for case in CASES {
        for entry in [Entry::Simple, Entry::Ext] {
            let t = observe(case, entry, true, "sql3826-e-t", false);
            let o = observe(case, entry, false, "sql3826-e-o", false);
            assert_eq!(t[..2], o[..2], "{} {entry:?}", case.0);
            match case.3 {
                None => {
                    assert_eq!(t[0], "ok [InTransaction]", "{} {entry:?}", case.0);
                    assert_eq!(t[1], "ok", "{} {entry:?}", case.0);
                    assert_eq!(t[2], o[2], "{} {entry:?}", case.0);
                }
                Some(code) => {
                    assert!(
                        t[0].starts_with(&format!("{code}: ")),
                        "{} {entry:?}: {}",
                        case.0,
                        t[0]
                    );
                    // 失敗した Tx は先行 DDL ごと戻る。拡張クエリの Parse 段の拒否は Tx を失敗させず、先行 DDL は確定する。
                    let want = if t[0].ends_with("[Failed]") {
                        &base_state
                    } else {
                        &o[2]
                    };
                    assert_eq!(&t[2], want, "{} {entry:?}", case.0);
                }
            }
        }
    }
}

/// 受理した定義が COMMIT 後に効く: 作ったビューは基表の行を返し、空でない。
#[test]
fn accepted_views_return_rows_after_commit() {
    for case in CASES.iter().filter(|c| c.3.is_none()) {
        let t = observe(case, Entry::Simple, true, "sql3826-r", false);
        assert!(
            t[2].contains("rows=[1,10;2,10]") || t[2].contains("rows=[1,10;2,20]"),
            "{}: {}",
            case.0,
            t[2]
        );
    }
}

/// 暗黙 Tx（`BEGIN` なしの複数文メッセージ）でも、受理はメッセージ一体で確定し、拒否は全体が戻る。
#[test]
fn implicit_transaction_matches_oracle() {
    for case in CASES {
        let (_n, setups, stmt, code) = case;
        let (core, _g) = world("sql3826-i-t", false);
        let mut all: Vec<&str> = setups.to_vec();
        all.push(stmt);
        let tr = implicit(&core, &all, None);
        let (oc, _og) = world("sql3826-i-o", false);
        for d in *setups {
            auto_ok_as(&oc, "alice", d);
        }
        let or = implicit(&oc, &[stmt], None);
        match code {
            None => {
                assert_eq!(tr, Ok(()), "{}", case.0);
                assert_eq!(or, Ok(()), "{}", case.0);
                assert_eq!(state(&core, "alice"), state(&oc, "alice"), "{}", case.0);
            }
            Some(c) => {
                let e = tr.expect_err(case.0);
                assert!(e.starts_with(&format!("{c}: ")), "{}: {e}", case.0);
                assert_eq!(Err(e), or, "{}", case.0);
                let (base, _bg) = world("sql3826-i-b", false);
                assert_eq!(state(&core, "alice"), state(&base, "alice"), "{}", case.0);
            }
        }
    }
}

/// 本文がマテリアライズドビューを指す形は、write txn の Describe に未結線のため固定文言の `0A000`（名前を含まない）。
// tracked: #3533
#[test]
fn matview_body_is_rejected_with_fixed_message() {
    let forms = [
        "CREATE VIEW x (a, b) AS SELECT id, n FROM secretmv",
        "CREATE VIEW x AS SELECT id, n FROM secretmv WHERE n > 0 WITH CHECK OPTION",
        "CREATE OR REPLACE VIEW fresh AS SELECT id, n FROM secretmv",
        // 列別名の過多・重複より matview の拒否が先に効き、`CREATE VIEW` と同じ `0A000` になる。
        // 過多・重複は列を明示した本文だと構文段で拒否されるため、カタログから列を導出する `*` で作る。
        "CREATE OR REPLACE VIEW fresh (a, b, c) AS SELECT * FROM secretmv",
        "CREATE OR REPLACE VIEW fresh (n) AS SELECT * FROM secretmv",
        "CREATE VIEW x (a, b, c) AS SELECT * FROM secretmv",
        "CREATE VIEW x (n) AS SELECT * FROM secretmv",
    ];
    for form in forms {
        for entry in [Entry::Simple, Entry::Ext] {
            let (core, _g) = world("sql3826-mv", false);
            auto_ok_as(
                &core,
                "alice",
                "CREATE MATERIALIZED VIEW secretmv AS SELECT id, n FROM t",
            );
            let (mut session, mut txn) = begin_alice(&core);
            crate::sql3746_common::tx_ok(&core, &mut session, &mut txn, "CREATE SEQUENCE zz");
            let r = run_stmt(&core, &mut session, &mut txn, entry, form, None);
            let text = shown_tx(&r, &txn);
            assert!(text.starts_with("0A000: "), "{entry:?} {form}: {text}");
            assert!(text.contains("not supported"), "{text}");
            assert!(!text.contains("secretmv"), "{text}");
        }
    }
}
