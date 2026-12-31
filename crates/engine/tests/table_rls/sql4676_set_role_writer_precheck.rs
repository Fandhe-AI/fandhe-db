//! `SET ROLE` の間の権限の判定が、書き込みの占有を取る前（`core/writer_precheck.rs`。Issue #4675）と取った後（文の本体）で
//! 同じ結果になることの結合テスト（SQL-39・SQL-40・RLS-12 のポインタ。Issue #4676。設計記録:
//! `docs/design/role-privilege-model.md` の「`SET ROLE` の間の運用者権限」節）。
//!
//! どちらの判定が答えたかは、占有を誰が持つかで分ける（[`Writer`]）。
//! - 別テナントが持つ: 占有を取れないので、前の判定だけが `42501` を返せる。本体まで進む文は `55P03` になる。
//! - 自分の Tx が持つ: 前の判定は呼ばれないので、本体だけが答える。

use std::time::Duration;

use engine::core::EngineCore;
use engine::sql::mode::SessionState;

use crate::rls13_matview_refresh_owner_eval::{bound, code, new_core, ok, operator, tx};
use crate::sql4676_set_role_operator_privilege::{
    direct, ext, ext_section, world, DENIED_STATEMENTS, LOW, OP,
};
use crate::temp_db::CleanupGuard;

/// 対象の表の権限はあり、本体の中で初めて決まる権限（既定値の SEQUENCE・連鎖先の表）だけが `low` に無い文。
const DENIED_IN_BODY: &[&str] = &[
    "INSERT INTO dflt (id) VALUES (1)",
    "INSERT INTO vd (id) VALUES (1)",
    "INSERT INTO dflt (id, n) VALUES (1, nextval('sq'))",
    "TRUNCATE par CASCADE",
    "SELECT setval('sq', 5)",
];

/// 明示 Tx の中だけで受理される文（Issue #4675。モードごとの権限の表は `sql40_lock_table_privileges.rs`）。
const DENIED_LOCKS: &[&str] = &[
    "LOCK TABLE secret",
    "LOCK TABLE secret IN ACCESS SHARE MODE",
    "LOCK TABLE v",
    "LOCK TABLE own_w, secret",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Writer {
    Free,
    OtherTenant,
    Own,
}

fn fixture(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label, &["t1"]);
    let core = core.with_write_lock_wait(Duration::from_millis(10));
    world(&core, "t1");
    let mut op = bound("t1", OP, true);
    for sql in [
        // 占有を取るための、誰でも書ける表。
        "CREATE TABLE own_w (id INTEGER PRIMARY KEY)",
        "GRANT INSERT ON own_w TO low",
        "CREATE TABLE dflt (id BIGINT PRIMARY KEY, n BIGINT DEFAULT nextval('sq'))",
        "CREATE VIEW vd AS SELECT id, n FROM dflt",
        "GRANT INSERT ON dflt, vd TO low",
        "CREATE TABLE par (id BIGINT PRIMARY KEY)",
        "CREATE TABLE chi (id BIGINT PRIMARY KEY, p BIGINT REFERENCES par (id))",
        "GRANT TRUNCATE ON par TO low",
    ] {
        ok(&core, "t1", &mut op, sql);
    }
    ok(
        &core,
        "t2",
        &mut operator("t2"),
        "CREATE TABLE o (id INTEGER PRIMARY KEY)",
    );
    (core, g)
}

/// `writer` の状況で、明示 Tx の中の `pre` に続けて `sql` を流す（`extended` なら拡張クエリ）。Tx は必ず取り消す。
/// 自分の Tx で占有を取る `INSERT` は `pre` の前に置く。
fn in_tx(
    core: &EngineCore,
    s: &mut SessionState,
    writer: Writer,
    pre: &[&str],
    extended: bool,
    sql: &str,
) -> String {
    let mut other = operator("t2");
    let mut ot = core.new_session_transaction();
    if writer == Writer::OtherTenant {
        for sql in ["BEGIN", "INSERT INTO o (id) VALUES (1)"] {
            assert_eq!(tx(core, "t2", &mut other, &mut ot, sql), "ok", "{sql}");
        }
    }
    let mut t = core.new_session_transaction();
    assert_eq!(tx(core, "t1", s, &mut t, "BEGIN"), "ok");
    if writer == Writer::Own {
        let take = "INSERT INTO own_w (id) VALUES (1)";
        assert_eq!(tx(core, "t1", s, &mut t, take), "ok");
    }
    for step in pre {
        // `!` で始まる文は、拒否されて Tx を失敗させるために流す。
        match step.strip_prefix('!') {
            Some(denied) => {
                let got = tx(core, "t1", s, &mut t, denied);
                assert!(got.starts_with("42501"), "{writer:?} {denied}: {got}");
            }
            None => assert_eq!(tx(core, "t1", s, &mut t, step), "ok", "{writer:?} {step}"),
        }
    }
    let got = if extended {
        ext(core, "t1", s, &mut t, sql)
    } else {
        tx(core, "t1", s, &mut t, sql)
    };
    if writer == Writer::Free && got.starts_with("42501") {
        // 拒否された文は、Tx を開いたままでも占有を残さない。
        let free = code(core, "t2", &mut other, "INSERT INTO o (id) VALUES (2)");
        assert!(!free.starts_with("55P03"), "{sql} kept the writer: {free}");
    }
    assert_eq!(tx(core, "t1", s, &mut t, "ROLLBACK"), "ok");
    if writer == Writer::OtherTenant {
        assert_eq!(tx(core, "t2", &mut other, &mut ot, "ROLLBACK"), "ok");
    }
    got
}

fn statements() -> impl Iterator<Item = &'static str> {
    DENIED_STATEMENTS.iter().chain(DENIED_IN_BODY).copied()
}

fn assert_none(bad: &[String]) {
    assert!(bad.is_empty(), "{} cells:\n{}", bad.len(), bad.join("\n"));
}

/// Tx の前か中で `SET ROLE` した運用者の全種類の文が、占有の状況に関係なく、同じロールに直接束縛したセッションと文言まで
/// 同じ `42501` になる。前の判定だけ、または本体だけに運用者の権限が残れば、ここで食い違う。
#[test]
fn both_checks_deny_a_switched_operator_with_the_same_answer() {
    let (core, _g) = fixture("sql4676-writer-denied");
    let mut bad = Vec::new();
    for sql in statements().chain(DENIED_LOCKS.iter().copied()) {
        for extended in [false, true] {
            // SCHEMA の中の表では、簡易と拡張で `42501` の文言が違う。基準はプロトコルごとに取る。
            let mut low = direct("t1", LOW);
            let want = in_tx(&core, &mut low, Writer::Free, &[], extended, sql);
            assert!(want.starts_with("42501"), "direct {sql}: {want}");
            for writer in [Writer::Free, Writer::OtherTenant, Writer::Own] {
                let mut low = direct("t1", LOW);
                let mut before = bound("t1", OP, true);
                ok(&core, "t1", &mut before, "SET ROLE low");
                let mut inside = bound("t1", OP, true);
                let mut again = before.clone();
                for (form, s, pre) in [
                    ("direct", &mut low, &[][..]),
                    ("switched before", &mut before, &[]),
                    ("switched inside", &mut inside, &["SET ROLE low"]),
                    (
                        "back and forth",
                        &mut again,
                        &["RESET ROLE", "SET ROLE low"],
                    ),
                ] {
                    let got = in_tx(&core, s, writer, pre, extended, sql);
                    if got != want {
                        bad.push(format!("{writer:?} ext={extended} {form} {sql}: {got}"));
                    }
                }
            }
        }
    }
    assert_none(&bad);
}

/// Tx の中で `RESET ROLE`・`SET ROLE NONE`・`ROLLBACK TO` により戻した後は、切り替えていない運用者と応答が一致する。前の判定が
/// 切り替え先のロールで拒否し続けることも、占有が空かないときに `55P03` 以外になることもない。
#[test]
fn both_checks_answer_like_the_operator_after_switching_back_in_a_transaction() {
    let (core, _g) = fixture("sql4676-writer-back");
    let mut bad = Vec::new();
    let mut waited = 0;
    for sql in statements().chain(DENIED_LOCKS.iter().copied()) {
        for writer in [Writer::Free, Writer::OtherTenant, Writer::Own] {
            for extended in [false, true] {
                let mut op = bound("t1", OP, true);
                let want = in_tx(&core, &mut op, writer, &[], extended, sql);
                assert!(!want.starts_with("42501"), "{writer:?} {sql}: {want}");
                waited += usize::from(want.starts_with("55P03"));
                for (switch_first, pre) in [
                    (true, &["RESET ROLE"][..]),
                    (false, &["SET ROLE low", "SET ROLE NONE"]),
                    (
                        false,
                        &[
                            "SAVEPOINT a",
                            "SET ROLE low",
                            "!GRANT SELECT ON secret TO low",
                            "ROLLBACK TO a",
                        ],
                    ),
                ] {
                    // `INSERT` で占有を取るのは切り替えたロールでもできる（`own_w`）。
                    let mut s = bound("t1", OP, true);
                    if switch_first {
                        ok(&core, "t1", &mut s, "SET ROLE low");
                    }
                    let got = in_tx(&core, &mut s, writer, pre, extended, sql);
                    if got != want {
                        bad.push(format!(
                            "{writer:?} ext={extended} {pre:?} {sql}: {got}, want {want}"
                        ));
                    }
                }
            }
        }
    }
    assert_none(&bad);
    // 別テナントの占有が効いている（対照が空回りしていない）。
    assert!(waited > statements().count(), "waited {waited}");
}

/// 自動コミットと Sync 区間の開始でも、別テナントが占有を持つ間の拒否は `55P03` ではなく `42501`。`RESET ROLE` の後は占有を待つ。
#[test]
fn autocommit_is_decided_before_the_writer() {
    let (core, _g) = fixture("sql4676-writer-auto");
    let mut other = operator("t2");
    let mut ot = core.new_session_transaction();
    for sql in ["BEGIN", "INSERT INTO o (id) VALUES (1)"] {
        assert_eq!(tx(&core, "t2", &mut other, &mut ot, sql), "ok", "{sql}");
    }
    let mut bad = Vec::new();
    for sql in statements() {
        let mut s = bound("t1", OP, true);
        ok(&core, "t1", &mut s, "SET ROLE low");
        let mut low = direct("t1", LOW);
        let mut t = core.new_session_transaction();
        for (got, want) in [
            (
                code(&core, "t1", &mut s, sql),
                code(&core, "t1", &mut low, sql),
            ),
            (
                ext(&core, "t1", &mut s, &mut t, sql),
                ext(&core, "t1", &mut low, &mut t, sql),
            ),
            (
                ext_section(&core, "t1", &mut s, sql),
                ext_section(&core, "t1", &mut low, sql),
            ),
        ] {
            if got != want || !got.starts_with("42501") {
                bad.push(format!("{sql}: {got}, want {want}"));
            }
        }
    }
    assert_none(&bad);
    let mut s = bound("t1", OP, true);
    for sql in ["SET ROLE low", "RESET ROLE"] {
        ok(&core, "t1", &mut s, sql);
    }
    for sql in ["GRANT SELECT ON secret TO low", "TRUNCATE par CASCADE"] {
        for got in [
            code(&core, "t1", &mut s, sql),
            ext_section(&core, "t1", &mut s, sql),
        ] {
            assert!(got.starts_with("55P03"), "{sql}: {got}");
        }
    }
}
