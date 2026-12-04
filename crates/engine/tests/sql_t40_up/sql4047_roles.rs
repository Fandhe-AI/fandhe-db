//! `dropped` の Tx の簡易クエリ `COPY ... FROM STDIN`・`COPY ... TO STDOUT` の束縛ロールの結果表（SQL-80 のポインタ、
//! Issue #4047。設計記録: `docs/design/explicit-transaction.md` の「#4047 の実装記録」。手本は `sql3977_roles.rs`）。
//!
//! DDL は常に所有者（運用者権限つきの束縛ロール）のセッションで同じ `SessionTransaction` に積み、後続の `COPY` だけを
//! 各主体のセッションで流す。DDL 段の成功を assert してから主体の文を流す。比べる世界は 3 つ。
//! (a) DROP を積んだ Tx、(b) DROP を確定させた世界の DDL を積まない Tx、(c) 同じ世界の autocommit。
//! 結果（SQLSTATE・件数・判定順）が 3 つで一致することを固定する。他テナントの同名の表の有無が応答に現れないことも確かめる。

use engine::sql::mode::SessionState;

use crate::sql3737_common::copy_in;
use crate::sql3743_common::{auto, ok, operator, run, shown, world, World};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Who {
    /// 運用者権限つきの未束縛セッション（基準）。
    Operator,
    /// 運用者権限つきの束縛ロール（所有者。DDL を積む主体）。
    RoleDdl,
    /// 初期ロールの全権限（DDL 権限なし）。
    Bootstrap,
    /// 初期ロールの全権限＋運用者権限。
    BootstrapDdl,
}

fn principal(who: Who) -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant("alice"));
    match who {
        Who::Operator => s.allow_ddl(),
        Who::RoleDdl => {
            s.bind_role_ids(1, 1);
            s.allow_ddl();
        }
        Who::Bootstrap => {
            s.bind_role_ids(1, 1);
            s.grant_bootstrap_all_privileges();
        }
        Who::BootstrapDdl => {
            s.bind_role_ids(1, 1);
            s.grant_bootstrap_all_privileges();
            s.allow_ddl();
        }
    }
    s
}

/// 流す文（1 行目が文、以降が `CopyData` の本文）。判定順（名前解決がデータの検査より先）を含む。
const STMTS: [&str; 9] = [
    "COPY t (id, v) FROM STDIN USING OPERATION_ID 'r4047'\n10\ta\n11\tb\n",
    "COPY t (id, v) FROM STDIN\n12\tc\n",
    "COPY dx FROM STDIN\nnot-an-int\n",
    "COPY dv FROM STDIN\n1\n",
    "COPY dw FROM STDIN\n1\n", // 巻き込まれない生きた表
    "COPY t (nosuch) FROM STDIN\n1\n",
    "COPY t (id, v) FROM STDIN\nnot-an-int\tx\n",
    "COPY t TO STDOUT",
    "COPY (SELECT count(*) FROM t) TO STDOUT",
];

const TO_FORMS: [&str; 2] = ["COPY dx TO STDOUT", "COPY dv TO STDOUT"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// DROP を積んだ Tx。
    Dropped,
    /// DROP を確定させた世界の DDL を積まない Tx。
    CommittedTx,
    /// DROP を確定させた世界の autocommit。
    Autocommit,
}

fn world_for(label: &str, mode: Mode, others: bool) -> World {
    let w = world(label);
    let mut op = operator("alice");
    for q in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY, v TEXT)",
        "CREATE TABLE dx (k INTEGER)",
        "CREATE TABLE dw (k INTEGER)",
        "CREATE VIEW dv AS SELECT k FROM dw",
        "CREATE VIEW lv AS SELECT k FROM dw",
        "INSERT INTO t (id, v) VALUES (1, 'a') USING OPERATION_ID 'i1'",
    ] {
        auto(&w, "alice", &mut op, q);
    }
    if others {
        // 公開表の定義は共有で、行だけがテナントごと。他テナントは同じ主キーの行を持つ。
        for tenant in ["bob", "carol"] {
            let mut s = operator(tenant);
            auto(
                &w,
                tenant,
                &mut s,
                &format!(
                    "INSERT INTO t (id, v) VALUES (10, '{tenant}') USING OPERATION_ID 'o-{tenant}'"
                ),
            );
        }
    }
    if mode != Mode::Dropped {
        let mut own = principal(Who::RoleDdl);
        auto(&w, "alice", &mut own, "DROP TABLE dx");
        auto(&w, "alice", &mut own, "DROP VIEW dv");
    }
    w
}

/// 1 セルの観測。`ddl_stmts` は Tx に積む DROP（`Dropped` のときだけ）。返す文字列は各文の簡約表示と Tx の状態を並べたもの。
fn cell(who: Who, mode: Mode, others: bool) -> Vec<String> {
    let mut own = principal(Who::RoleDdl);
    let mut subject = principal(who);
    let mut out = Vec::new();
    for (i, stmt) in STMTS.iter().chain(TO_FORMS.iter()).enumerate() {
        // 文ごとに世界を作り直す（autocommit の `COPY` は確定し、後続の文の観測を変えてしまうため）。
        let w = world_for(
            &format!("sql4047ro-{who:?}-{mode:?}-{others}-{i}"),
            mode,
            others,
        );
        // 各文は独立した Tx（直前の失敗で `Failed` になった Tx の `25P02` を比べてしまう誤りを避ける）。
        let mut t = w.core.new_session_transaction();
        if mode != Mode::Autocommit {
            ok(&w.core, "alice", &mut own, &mut t, "BEGIN");
        }
        if mode == Mode::Dropped {
            for q in ["DROP TABLE dx", "DROP VIEW dv"] {
                let r = run(&w.core, "alice", &mut own, &mut t, q);
                assert!(r.is_ok(), "DDL stage: {}", shown(&r));
            }
        }
        let r = copy_in(&w.core, "alice", &mut subject, &mut t, stmt);
        out.push(format!("{r} [{:?}]", t.status()));
        if mode != Mode::Autocommit {
            let _ = run(&w.core, "alice", &mut own, &mut t, "ROLLBACK");
        }
    }
    out
}

/// 比べる 3 つの世界で、結果の文字列（Tx の状態を除く）が一致する。(a)・(b) は Tx の状態も一致する。
#[test]
fn bound_roles_match_committed_and_autocommit_worlds() {
    for who in [
        Who::Operator,
        Who::RoleDdl,
        Who::Bootstrap,
        Who::BootstrapDdl,
    ] {
        let a = cell(who, Mode::Dropped, false);
        let b = cell(who, Mode::CommittedTx, false);
        let c = cell(who, Mode::Autocommit, false);
        assert_eq!(a, b, "{who:?}: dropped Tx vs committed-DDL Tx");
        let strip = |v: &[String]| -> Vec<String> {
            v.iter()
                .map(|s| s.rsplit_once(" [").map(|x| x.0).unwrap_or(s).to_string())
                .collect()
        };
        assert_eq!(strip(&a), strip(&c), "{who:?}: dropped Tx vs autocommit");
        // 他テナントが同名の表・同じ主キーの行を持つ世界でも alice の結果は変わらない。
        let with_others = cell(who, Mode::Dropped, true);
        assert_eq!(with_others, a, "{who:?}: other tenants must not show");
    }
}

/// 絶対値: 運用者権限つきの束縛ロールの結果表。名前解決がデータの検査より先、消した表・ビューは `42P01`。
#[test]
fn role_ddl_result_table_is_pinned() {
    let a = cell(Who::RoleDdl, Mode::Dropped, false);
    // 初期ロールの全権限も同じ結果表（`dw` は DROP の巻き込まれない生きた表なので取り込める）。
    assert_eq!(cell(Who::Bootstrap, Mode::Dropped, false), a);
    assert_eq!(a[4], "COPY 1 [InTransaction]");
    assert!(a[6].starts_with("22P02"), "{a:?}");
    assert_eq!(a[0], "COPY 2 [InTransaction]", "{a:?}");
    assert_eq!(a[1], "COPY 1 [InTransaction]", "{a:?}");
    for (i, name) in [(2, "dx"), (3, "dv")] {
        assert!(
            a[i].starts_with("42P01") && a[i].ends_with("[Failed]"),
            "{name}: {}",
            a[i]
        );
    }
    assert!(
        a[5].starts_with("42703") && a[5].ends_with("[Failed]"),
        "{a:?}"
    );
    assert!(a[7].starts_with("COPY 1 "), "{a:?}");
    assert!(a[9].starts_with("42P01"), "{a:?}");
    assert!(a[10].starts_with("42P01"), "{a:?}");
}
