//! `ALTER COLUMN TYPE` の後の拡張クエリ（拒否される文）のテナント越境（alice・bob・carol の 3 テナント。SQL-80 の
//! ポインタ、Issue #3745。設計記録: `docs/design/explicit-transaction.md` の「#3745 の実装記録」）。
//!
//! 固定するのは (a) alice の文が bob・carol の行（同じキー）を読み書きしないこと、(b) 他テナントの SCHEMA の
//! オブジェクトを指す文の SQLSTATE・文言が、誰もその SCHEMA を持たない世界と一致すること、(c) bob・carol の行・
//! 定義の有無で alice の応答（段・文言・Tx の状態・行）が変わらないこと。あわせて、拒否の文言が固定文言で、対象の
//! 有無で変わらず、名前・件数を含まないことを `to_string()` の完全一致で固定する。

use engine::core::EngineCore;

use crate::sql3737_common::brief;
use crate::sql3745_common::{
    auto_ok, new_core, observe, operator, parse, probe_auto, texts, tx, tx_ok,
    REFRESH_INCOMPATIBLE as RI,
};

const CT: &str = "CREATE TABLE t (id BIGINT PRIMARY KEY, ni INTEGER)";
const CT_S: &str = "CREATE TABLE s.t (id BIGINT PRIMARY KEY, ni INTEGER)";

/// 世界を組む。alice は `t` を持つ。`others` が真なら bob・carol が同じキー（`id = 1`）の行と、同名の SCHEMA `s`・表
/// `s.t`（列名・型も同じ）を持つ。alice は `s` を持たない。
fn tenants_world(label: &str, others: bool) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = new_core(label);
    auto_ok(&core, "alice", CT);
    auto_ok(
        &core,
        "alice",
        "INSERT INTO t (id, ni) VALUES (1, 10) USING OPERATION_ID 'a1'",
    );
    if others {
        for (t, n) in [("bob", 200), ("carol", 300)] {
            auto_ok(
                &core,
                t,
                &format!("INSERT INTO t (id, ni) VALUES (1, {n}) USING OPERATION_ID '{t}1'"),
            );
            auto_ok(&core, t, "CREATE SCHEMA s");
            auto_ok(&core, t, CT_S);
            auto_ok(
                &core,
                t,
                &format!(
                    "INSERT INTO s.t (id, ni) VALUES (1, {}) USING OPERATION_ID '{t}2'",
                    n + 1
                ),
            );
        }
    }
    (core, g)
}

/// alice の観測（段・文言・状態・行）。他テナントの有無で変わってはならない。
fn alice_view(core: &EngineCore) -> Vec<String> {
    let mut out = Vec::new();
    let mut s = operator("alice");
    let mut t = core.new_session_transaction();
    tx_ok(core, "alice", &mut s, &mut t, "BEGIN");
    // 自分の表: 同じキー（id = 1）への UPSERT 相当の更新と、ALTER の後の再 Parse の照合。
    let upd = parse(
        core,
        &s,
        &t,
        "UPDATE t SET ni = $1 WHERE id = $2 USING OPERATION_ID 'u1'",
        &[],
    )
    .expect("parse");
    tx_ok(
        core,
        "alice",
        &mut s,
        &mut t,
        "ALTER TABLE t ALTER COLUMN ni TYPE BIGINT",
    );
    let got = observe(core, "alice", &mut s, &mut t, &upd, &texts(&["5", "1"]));
    out.push(format!("{got:?}"));
    // 他テナントにだけ在る SCHEMA を指す文（Parse・簡易クエリ・DDL）。
    for sql in [
        "INSERT INTO s.t (id, ni) VALUES ($1, $2) USING OPERATION_ID 'o9'",
        "UPDATE s.t SET ni = $1 WHERE id = $2 USING OPERATION_ID 'o9'",
        "SELECT id, ni FROM s.t",
    ] {
        match parse(core, &s, &t, sql, &[]) {
            Ok(p) => out.push(format!(
                "{sql} => {:?}",
                observe(core, "alice", &mut s, &mut t, &p, &texts(&["1", "2"]))
            )),
            Err(e) => out.push(format!("{sql} => PARSE {e}")),
        }
    }
    for sql in [
        "SELECT id, ni FROM s.t",
        "ALTER TABLE s.t ALTER COLUMN ni TYPE BIGINT",
        "UPDATE s.t SET ni = 1 WHERE id = 1 USING OPERATION_ID 'o8'",
    ] {
        // 拒否は Tx を `Failed` にするため、文ごとに新しい Tx で流す（`25P02` を比べる誤りを避ける）。
        let mut s2 = operator("alice");
        let mut t2 = core.new_session_transaction();
        tx_ok(core, "alice", &mut s2, &mut t2, "BEGIN");
        out.push(format!(
            "{sql} => {}",
            brief(&tx(core, "alice", &mut s2, &mut t2, sql))
        ));
    }
    let _ = tx(core, "alice", &mut s, &mut t, "ROLLBACK");
    out.push(probe_auto(
        core,
        "alice",
        "SELECT id, ni FROM t ORDER BY id",
    ));
    out
}

/// (a)(c): bob・carol の行・SCHEMA が有る世界と無い世界で、alice の観測が完全に一致する。絶対値も固定する。
/// (b): 他テナントの SCHEMA を指す文の SQLSTATE・文言が、誰も持たない世界と一致する。
// tracked: #3697
#[test]
fn other_tenants_rows_and_schemas_never_change_alices_answer() {
    let (with, _g1) = tenants_world("sql3745-with", true);
    let (without, _g2) = tenants_world("sql3745-without", false);
    let a = alice_view(&with);
    let b = alice_view(&without);
    assert_eq!(a, b);
    let missing = "3F000: schema does not exist: s";
    let want = vec![
        format!(
            "{:?}",
            crate::sql3745_common::Ext::of(RI, RI, "skipped", "InTransaction")
        ),
        format!(
            "INSERT INTO s.t (id, ni) VALUES ($1, $2) USING OPERATION_ID 'o9' => PARSE {missing}"
        ),
        format!("UPDATE s.t SET ni = $1 WHERE id = $2 USING OPERATION_ID 'o9' => PARSE {missing}"),
        format!("SELECT id, ni FROM s.t => PARSE {missing}"),
        format!("SELECT id, ni FROM s.t => {missing}"),
        format!("ALTER TABLE s.t ALTER COLUMN ni TYPE BIGINT => {missing}"),
        format!("UPDATE s.t SET ni = 1 WHERE id = 1 USING OPERATION_ID 'o8' => {missing}"),
        "1,10".to_string(),
    ];
    assert_eq!(a, want);
}

/// (a): alice の文（拒否・受理）が bob・carol の行を書き換えない。
#[test]
fn alices_statements_never_write_other_tenants_rows() {
    let (core, _g) = tenants_world("sql3745-writes", true);
    let _ = alice_view(&core);
    for (t, want) in [("bob", "1,200"), ("carol", "1,300")] {
        assert_eq!(
            probe_auto(&core, t, "SELECT id, ni FROM t ORDER BY id"),
            want,
            "{t}"
        );
    }
    for (t, want) in [("bob", "1,201"), ("carol", "1,301")] {
        assert_eq!(
            probe_auto(&core, t, "SELECT id, ni FROM s.t ORDER BY id"),
            want,
            "{t}"
        );
    }
    assert_eq!(
        probe_auto(&core, "alice", "SELECT id, ni FROM t ORDER BY id"),
        "1,10"
    );
}

/// A9: 拒否の文言は固定文言で、名前・存在・件数を含まない。対象（列の型が変わった表）が有る場合の拒否と、他テナントの
/// 表・無い表を指す場合の文言を `to_string()` で比べる。
// tracked: #3697
#[test]
fn rejection_text_is_fixed_and_does_not_depend_on_what_exists() {
    let (core, _g) = tenants_world("sql3745-fixed-text", true);
    let mut s = operator("alice");
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    let p = parse(
        &core,
        &s,
        &t,
        "INSERT INTO t (id, ni) VALUES ($1, $2) USING OPERATION_ID 'o1'",
        &[],
    )
    .expect("parse");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut t,
        "ALTER TABLE t ALTER COLUMN ni TYPE BIGINT",
    );
    let got = observe(&core, "alice", &mut s, &mut t, &p, &texts(&["2", "5"]));
    assert_eq!(got.bind, RI);
    for forbidden in [
        "\"t\"", " t ", "ni", "alice", "bob", "carol", "10", "200", "300",
    ] {
        assert!(!got.bind.contains(forbidden), "{forbidden}: {}", got.bind);
    }
}
