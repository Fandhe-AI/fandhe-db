//! 列別名つき・`WITH CHECK OPTION` つき `CREATE VIEW` の入口別の固定（SQL-80 のポインタ、Issue #3821。設計記録:
//! `docs/design/explicit-transaction.md`「#3821 の実装記録」）。オラクルは同じ DDL を autocommit で確定させた世界。

use crate::sql3746_common::{ext_parse, shown, tx_as, tx_ok};
use crate::sql3821_common::*;

/// 対象（DDL を積んだ Tx）かオラクル（DDL を確定させた世界の DDL なし Tx）で 1 文を流した観測の列
/// （文の結果・`COMMIT` の結果・確定後の状態）。`ExtBefore` は DDL の前に Parse した文を後で実行する。
fn observe(case: &Case, entry: Entry, target: bool, label: &str) -> Vec<String> {
    let (_name, setups, stmt, _) = case;
    let (core, _g) = world(label, false);
    if !target {
        for d in *setups {
            auto_ok_as(&core, "alice", d);
        }
    }
    let (mut session, mut txn) = begin_alice(&core);
    let mut pre = None;
    if entry == Entry::ExtBefore {
        match ext_parse(&core, &mut session, &mut txn, stmt) {
            Ok(p) => pre = Some(p),
            Err(e) => {
                // Parse 段の拒否は DDL を流す前に閉じる。Tx を戻し、DDL の残存がないことを観測の列に含める。
                let mut out = vec![format!("{}: {e}", e.wire_code())];
                let rb = tx_as(&core, "alice", &mut session, &mut txn, "ROLLBACK");
                out.push(shown(&rb));
                out.push(state(&core, "alice"));
                out.push(residue(&core, "alice"));
                return out;
            }
        }
    }
    if target {
        for d in *setups {
            tx_ok(&core, &mut session, &mut txn, d);
        }
    }
    let r = run_stmt(&core, &mut session, &mut txn, entry, stmt, pre.as_ref());
    let mut out = vec![shown_tx(&r, &txn)];
    let c = tx_as(&core, "alice", &mut session, &mut txn, "COMMIT");
    out.push(shown(&c));
    out.push(state(&core, "alice"));
    out
}

/// 文の結果から Tx の状態の印を除いた文言。
fn bare(shown_tx: &str) -> &str {
    shown_tx.rsplit_once(" [").map_or(shown_tx, |(b, _)| b)
}

/// 簡易・拡張の各入口の結果と確定後の状態が、オラクルと一致し、絶対値（受理は `ok`・拒否は期待の SQLSTATE）も固定する。
#[test]
fn create_view_matches_oracle_for_every_entry() {
    for case in CASES {
        for entry in [Entry::Simple, Entry::Ext] {
            let t = observe(case, entry, true, "sql3821-e-t");
            let o = observe(case, entry, false, "sql3821-e-o");
            assert_eq!(t, o, "{} {entry:?}", case.0);
            match case.3 {
                None => {
                    assert_eq!(t[0], "ok [InTransaction]", "{} {entry:?}", case.0);
                    assert_eq!(t[1], "ok", "{} {entry:?}", case.0);
                    assert!(!t[2].contains("v=42P01"), "{} {entry:?}: {}", case.0, t[2]);
                }
                Some(code) => {
                    assert!(
                        t[0].starts_with(&format!("{code}: ")),
                        "{} {entry:?}: {}",
                        case.0,
                        t[0]
                    );
                    assert!(t[2].contains("v=42P01"), "{} {entry:?}: {}", case.0, t[2]);
                }
            }
            if entry == Entry::Simple && case.3.is_some() {
                assert!(t[0].ends_with("[Failed]"), "{}: {}", case.0, t[0]);
                assert!(t[1].starts_with("25P02: "), "{}: {}", case.0, t[1]);
            }
        }
    }
}

/// 同じ文の簡易と拡張が、受理のとき結果・確定後の状態まで一致し、拒否のとき文言まで一致する（Tx の状態の印は
/// 拡張の Parse 段の拒否が Tx を失敗させない分だけ異なりうるため除く）。
#[test]
fn simple_and_extended_agree() {
    for case in CASES {
        let s = observe(case, Entry::Simple, true, "sql3821-s");
        let x = observe(case, Entry::Ext, true, "sql3821-x");
        assert_eq!(bare(&s[0]), bare(&x[0]), "{}", case.0);
        assert_eq!(s[2], x[2], "{}", case.0);
        if case.3.is_none() {
            assert_eq!(s, x, "{}", case.0);
        }
    }
}

/// DDL の前に Parse した文を DDL の後に Bind・Execute する形。Parse 段で閉じる文（別名の過多・重複）はその文言のまま、
/// それ以外は DDL の後に Parse した場合と同じ結果・状態になる。
#[test]
fn extended_parsed_before_ddl_matches_parsed_after() {
    for case in CASES {
        let before = observe(case, Entry::ExtBefore, true, "sql3821-b");
        let after = observe(case, Entry::Ext, true, "sql3821-a");
        match case.3 {
            Some(code @ ("42601" | "42701")) => {
                // Parse 段で閉じるため、確定後の状態は基準のまま。
                assert!(before[0].starts_with(&format!("{code}: ")), "{}", case.0);
                assert!(before[2].contains("v=42P01"), "{}", case.0);
                // 先行 DDL（表・列・SEQUENCE）が確定していない。
                let (base, _g) = world("sql3821-b-base", false);
                assert_eq!(before[3], residue(&base, "alice"), "{}", case.0);
            }
            _ => assert_eq!(before, after, "{}", case.0),
        }
    }
}

fn implicit_state(case: &Case, target: bool, label: &str) -> (Result<(), String>, String, String) {
    let (_name, setups, stmt, _) = case;
    let (core, _g) = world(label, false);
    let r = if target {
        let mut all: Vec<&str> = setups.to_vec();
        all.push(stmt);
        implicit(&core, &all, None)
    } else {
        for d in *setups {
            auto_ok_as(&core, "alice", d);
        }
        implicit(&core, &[stmt], None)
    };
    (r, state(&core, "alice"), residue(&core, "alice"))
}

/// `BEGIN` を含まない複数文メッセージ（暗黙 Tx）。受理はメッセージ一体で確定し、拒否はメッセージ全体が戻る
/// （先行 DDL も残らない）。オラクルは先行 DDL を確定させた世界で `CREATE VIEW` だけを流した結果。
#[test]
fn implicit_transaction_messages_match_oracle() {
    for case in CASES {
        let (tr, ts, tres) = implicit_state(case, true, "sql3821-i-t");
        let (or, os, ores) = implicit_state(case, false, "sql3821-i-o");
        match case.3 {
            None => {
                assert_eq!(tr, Ok(()), "{}", case.0);
                assert_eq!(or, Ok(()), "{}", case.0);
                assert_eq!(ts, os, "{}", case.0);
                assert_eq!(tres, ores, "{}", case.0);
            }
            Some(code) => {
                let e = tr.expect_err(case.0);
                assert!(e.starts_with(&format!("{code}: ")), "{}: {e}", case.0);
                assert_eq!(Err(e), or, "{}", case.0);
                // 先行 DDL も残らない: 基準の世界（DDL なし）と同じ状態で、ビューも無い。
                let (base, _g) = world("sql3821-i-base", false);
                assert_eq!(ts, state(&base, "alice"), "{}", case.0);
                assert!(ts.contains("v=42P01"), "{}: {ts}", case.0);
                assert_eq!(tres, residue(&base, "alice"), "{}", case.0);
            }
        }
    }
}

/// 残る拒否（関数 DDL の後・本文がビューを指す形）は、簡易・拡張・暗黙 Tx のどれでも固定文言の `0A000` で、名前を含まない。
// tracked: #3713, #3693
#[test]
fn remaining_rejections_are_fixed_messages_for_every_entry() {
    let forms = [
        (
            "CREATE FUNCTION f1() RETURNS integer LANGUAGE sql AS $$ SELECT 1 $$",
            "CREATE VIEW v (a, b) AS SELECT id, n FROM t",
        ),
        (
            "CREATE VIEW base1 AS SELECT id, n FROM t",
            "CREATE VIEW v (a, b) AS SELECT id, n FROM base1",
        ),
    ];
    for (setup, form) in forms {
        for entry in [Entry::Simple, Entry::Ext] {
            let (core, _g) = world("sql3821-rej", false);
            let (mut session, mut txn) = begin_alice(&core);
            tx_ok(&core, &mut session, &mut txn, setup);
            let r = run_stmt(&core, &mut session, &mut txn, entry, form, None);
            let text = shown_tx(&r, &txn);
            assert!(text.starts_with("0A000: "), "{entry:?} {form}: {text}");
            assert!(text.contains("not supported"), "{text}");
            for name in ["base1", "f1"] {
                assert!(!text.contains(name), "{text}");
            }
        }
        let (core, _g) = world("sql3821-rej-i", false);
        let e = implicit(&core, &[setup, form], None).expect_err(form);
        assert!(e.starts_with("0A000: "), "{form}: {e}");
        for name in ["base1", "f1"] {
            assert!(!e.contains(name), "{e}");
        }
        assert!(state(&core, "alice").contains("v=42P01"), "nothing remains");
    }
}
