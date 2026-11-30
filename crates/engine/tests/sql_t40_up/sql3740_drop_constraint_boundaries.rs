//! DDL を積んだ明示トランザクションで `ALTER TABLE ... DROP CONSTRAINT` の後に起きる境界の検証
//! （Issue #3740。SQL-80 のポインタ。設計記録: `docs/design/explicit-transaction.md`「#3740 の実装記録」）。
//!
//! 3 テナント（alice・bob・carol）の越境（行・SCHEMA 配下の同名の表・拒否文言）、別接続からの未コミットの不可視、
//! 束縛ロールの主体別の判定、行ポリシー・トリガつきの表、中断（`57014`）、世代キャッシュの再利用、COPY・EXPLAIN・
//! 暗黙 Tx の入口、巻き戻しを固定する。共有 helper と制約 × 文の表は `sql3740_drop_constraint_matrix.rs`。

use engine::core::EngineCore;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;

use crate::sql3740_drop_constraint_matrix::{
    aligned_pairs, auto, bound_session, code, compact, dump, new_core, play, render, seeded,
    stmt_v, tx_as, tx_ok, Obs, Oracle, Script, Step, D_CK, D_CODE, D_FK, D_PK, PORTAL_GATE,
};
use crate::temp_db::CleanupGuard;

/// bob・carol が確定済みの行・SCHEMA を持つか。`Absent` は誰も持たない世界。
#[derive(Clone, Copy, PartialEq, Debug)]
enum Others {
    Present,
    Absent,
}

/// alice の `seeded` な世界（public の `t`・`par` ほか）に、alice 自身の `s.t` と他テナントの行・SCHEMA を足す。
/// bob・carol は alice と同じキー・同じ `code` の行を持ち、alice が持たない親行（bob の `par` 3・carol の `par` 4）も持つ。
fn tenant_world(label: &str, others: Others) -> (EngineCore, CleanupGuard) {
    let (core, g) = seeded(label);
    auto(&core, "alice", "CREATE SCHEMA s");
    auto(
        &core,
        "alice",
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY, code TEXT UNIQUE, n INTEGER)",
    );
    auto(
        &core,
        "alice",
        "INSERT INTO s.t (id, code, n) VALUES (1, 'c1', 1) USING OPERATION_ID 'a-st'",
    );
    if others == Others::Present {
        for sql in [
            "INSERT INTO par (id, k) VALUES (1, 'b1'), (2, 'b2'), (3, 'b3') USING OPERATION_ID 'bob-par'",
            "INSERT INTO t (id, code, n, pid) VALUES (1, 'c1', 1, 1), (2, 'bx', 5, 3) USING OPERATION_ID 'bob-t'",
            "CREATE SCHEMA hidden",
            "CREATE TABLE hidden.t (id BIGINT PRIMARY KEY, code TEXT, CONSTRAINT h_code UNIQUE (code))",
            "INSERT INTO hidden.t (id, code) VALUES (1, 'h1') USING OPERATION_ID 'bob-h'",
            "CREATE SCHEMA s",
            "CREATE TABLE s.t (id BIGINT PRIMARY KEY, code TEXT UNIQUE, n INTEGER)",
            "INSERT INTO s.t (id, code, n) VALUES (1, 'c1', 1) USING OPERATION_ID 'bob-st'",
        ] {
            auto(&core, "bob", sql);
        }
        for sql in [
            "INSERT INTO par (id, k) VALUES (1, 'k1'), (4, 'k4') USING OPERATION_ID 'carol-par'",
            "INSERT INTO t (id, code, n, pid) VALUES (1, 'c1', 1, 1), (4, 'cx', 7, 4) USING OPERATION_ID 'carol-t'",
            "CREATE SCHEMA vault",
            "CREATE TABLE vault.t (id BIGINT PRIMARY KEY, code TEXT, CONSTRAINT v_code UNIQUE (code))",
            "INSERT INTO vault.t (id, code) VALUES (1, 'v1') USING OPERATION_ID 'carol-v'",
        ] {
            auto(&core, "carol", sql);
        }
    }
    (core, g)
}

fn begin_as<'a>(core: &'a EngineCore, tenant: &str) -> (SessionState, SessionTransaction<'a>) {
    let mut session = bound_session(tenant);
    let mut txn = core.new_session_transaction();
    tx_ok(core, tenant, &mut session, &mut txn, "BEGIN");
    (session, txn)
}

/// alice の Tx に `drops` を積み、`stmts` を 1 文ずつ SAVEPOINT で囲んで流した結果（`to_string()` 込み）を返す。
fn observe_guarded(core: &EngineCore, drops: &[&str], stmts: &[&str]) -> Vec<Obs> {
    let (mut s, mut t) = begin_as(core, "alice");
    for d in drops {
        tx_ok(core, "alice", &mut s, &mut t, d);
    }
    let mut out = Vec::new();
    for st in stmts {
        tx_ok(core, "alice", &mut s, &mut t, "SAVEPOINT g");
        out.push(render(tx_as(core, "alice", &mut s, &mut t, st)));
        tx_ok(core, "alice", &mut s, &mut t, "ROLLBACK TO g");
    }
    tx_ok(core, "alice", &mut s, &mut t, "ROLLBACK");
    out
}

/// bob・carol 自身が読む自分の表の中身（絶対値の確認用）。
fn others_view(core: &EngineCore) -> Vec<String> {
    [
        ("bob", "SELECT id, code, n, pid FROM t ORDER BY id"),
        ("bob", "SELECT id, k FROM par ORDER BY id"),
        ("bob", "SELECT id, code FROM hidden.t ORDER BY id"),
        ("bob", "SELECT id, code, n FROM s.t ORDER BY id"),
        ("carol", "SELECT id, code, n, pid FROM t ORDER BY id"),
        ("carol", "SELECT id, k FROM par ORDER BY id"),
        ("carol", "SELECT id, code FROM vault.t ORDER BY id"),
    ]
    .iter()
    .map(|(who, sql)| compact(&dump(core, who, sql)))
    .collect()
}

const OTHERS_SEED: [&str; 7] = [
    "[[1,c1,1,1],[2,bx,5,3]]",
    "[[1,b1],[2,b2],[3,b3]]",
    "[[1,h1]]",
    "[[1,c1,1]]",
    "[[1,c1,1,1],[4,cx,7,4]]",
    "[[1,k1],[4,k4]]",
    "[[1,v1]]",
];

/// (a) alice が制約を外して UNIQUE・PK・FK・CHECK に反する行を書き、`TRUNCATE`・`DELETE` を流しても、bob・carol の
/// 行・SCHEMA 配下の同名の表は COMMIT・ROLLBACK のどちらの後も変わらない（alice の `TRUNCATE` は alice の行だけ）。
#[test]
fn drop_constraint_never_reads_or_writes_other_tenants_rows() {
    for finish in ["COMMIT", "ROLLBACK"] {
        let (core, _g) = tenant_world(&format!("sql3740-tenant-rows-{finish}"), Others::Present);
        assert_eq!(others_view(&core), OTHERS_SEED, "seed");
        let (mut s, mut t) = begin_as(&core, "alice");
        for d in [
            "ALTER TABLE t DROP CONSTRAINT t_code",
            "ALTER TABLE t DROP CONSTRAINT t_ck",
            "ALTER TABLE t DROP CONSTRAINT t_fk",
            "ALTER TABLE t DROP CONSTRAINT t_pkey",
        ] {
            tx_ok(&core, "alice", &mut s, &mut t, d);
        }
        for st in [
            // bob・carol と同じキー・同じ code・存在しない親（bob の par 3）を alice が書く。
            "INSERT INTO t (id, code, n, pid) VALUES (1, 'c1', -1, 3)",
            "INSERT INTO t (id, code, n, pid) VALUES (2, 'bx', 5, 4)",
            "UPDATE t SET n = n + 100",
            "DELETE FROM par WHERE id = 1",
            "INSERT INTO t (id, code, n) VALUES (9, 'cx', 7)",
        ] {
            tx_ok(&core, "alice", &mut s, &mut t, st);
        }
        // alice の行だけが対象（bob・carol の行は件数にも値にも現れない）。
        assert_eq!(
            compact(&render(tx_as(
                &core,
                "alice",
                &mut s,
                &mut t,
                "SELECT id, code, n, pid FROM t ORDER BY id, code, n"
            ))),
            "[[1,c1,99,3],[1,c1,101,1],[2,bx,105,4],[2,c2,102,2],[9,cx,7,Null]]"
        );
        tx_ok(&core, "alice", &mut s, &mut t, "TRUNCATE t");
        tx_ok(&core, "alice", &mut s, &mut t, finish);
        assert_eq!(others_view(&core), OTHERS_SEED, "{finish}");
    }
}

/// alice が見る文の一覧。bob・carol の行（同じキー・同じ code・alice に無い親行）があっても、結果・文言が変わらない。
const ALICE_STMTS: [&str; 15] = [
    "INSERT INTO t (id, code, n) VALUES (3, 'bx', 5)",
    "INSERT INTO t (id, code, n) VALUES (3, 'c1', 5)",
    "INSERT INTO t (id, code, n) VALUES (1, 'z', 5)",
    "INSERT INTO t (id, code, n, pid) VALUES (3, 'z', 1, 3)",
    "INSERT INTO t (id, code, n) VALUES (3, 'cx', -7)",
    "INSERT INTO t (id, code, n) VALUES (3, 'c1', 9) ON CONFLICT (code) DO UPDATE SET n = excluded.n",
    "INSERT INTO t (id, code, n) VALUES (3, 'c1', 9) ON CONFLICT ON CONSTRAINT t_code DO NOTHING",
    "SELECT id, code FROM t ORDER BY id",
    "SELECT id FROM t WHERE code = 'bx'",
    "DELETE FROM par WHERE id = 3",
    "UPDATE t SET code = 'cx' WHERE id = 1",
    "TRUNCATE par",
    // alice 自身の SCHEMA 配下の同名の表（bob も `s.t` を持つ）。読み書きとも alice の行だけが対象。
    "SELECT id, code FROM s.t ORDER BY id",
    "INSERT INTO s.t (id, code, n) VALUES (1, 'z', 1)",
    "UPDATE s.t SET n = 5",
];

/// (c) bob・carol の行・SCHEMA の有無で alice の応答（結果・タグ・SQLSTATE・文言）が変わらない。外した UNIQUE・残した
/// UNIQUE のどちらでも、alice が bob と同じ code を持つ形（alice が先・bob が先の両方向）が成否に現れない。
#[test]
fn other_tenants_rows_do_not_change_alices_answers_across_drop_constraint() {
    let drop_sets: [(&str, &[&str]); 5] = [
        ("none", &[]),
        ("code", D_CODE),
        ("pk", D_PK),
        ("fk", D_FK),
        ("check", D_CK),
    ];
    for (name, drops) in drop_sets {
        let (present, _g1) = tenant_world(&format!("sql3740-tenant-eq-p-{name}"), Others::Present);
        let (absent, _g2) = tenant_world(&format!("sql3740-tenant-eq-a-{name}"), Others::Absent);
        let with = observe_guarded(&present, drops, &ALICE_STMTS);
        let without = observe_guarded(&absent, drops, &ALICE_STMTS);
        assert_eq!(with, without, "{name}");
        let codes: Vec<&str> = with.iter().map(code).collect();
        // 絶対値: bob の code・par 3 は alice に影響せず、alice 自身の行との衝突だけが判定に現れる。
        let dup_code = if name == "code" { "ok" } else { "23505" };
        assert_eq!(codes[0], "ok", "{name}: bob's code is free for alice");
        assert_eq!(codes[1], dup_code, "{name}: alice's own duplicate code");
        assert_eq!(
            codes[2],
            if name == "pk" { "ok" } else { "23505" },
            "{name}"
        );
        assert_eq!(
            codes[3],
            if name == "fk" { "ok" } else { "23503" },
            "{name}: bob's par 3 is invisible"
        );
        assert_eq!(
            codes[4],
            if name == "check" { "ok" } else { "23514" },
            "{name}"
        );
        assert_eq!(code(&with[8]), "ok", "{name}");
        assert_eq!(compact(&with[8]), "[]", "{name}: bob's code never appears");
        // bob・carol 自身の世界は alice の Tx（ROLLBACK 済み）で何も変わっていない。
        assert_eq!(others_view(&present), OTHERS_SEED, "{name}");
    }
}

/// 他テナントの SCHEMA を指す DROP CONSTRAINT・DML は、誰も持たない世界と SQLSTATE・文言が一致する（`to_string()`）。
/// 同じ Tx で public の制約を外していても同じ。陽性対照として、alice が自分で同じ SCHEMA を持つ世界は応答が変わる。
#[test]
fn foreign_schema_statements_match_a_world_nobody_owns() {
    let stmts = [
        "ALTER TABLE hidden.t DROP CONSTRAINT h_code",
        "ALTER TABLE vault.t DROP CONSTRAINT nope",
        "ALTER TABLE hidden.t DROP CONSTRAINT t_code",
        "INSERT INTO hidden.t (id, code) VALUES (2, 'h1')",
        "INSERT INTO vault.t (id, code) VALUES (2, 'v1') ON CONFLICT (code) DO NOTHING",
        "SELECT id, code FROM hidden.t",
        "UPDATE vault.t SET code = 'x' WHERE id = 1",
        "DELETE FROM hidden.t WHERE id = 1",
        "TRUNCATE vault.t",
    ];
    for drops in [D_CODE, &[][..]] {
        let (present, _g1) = tenant_world("sql3740-foreign-p", Others::Present);
        let (absent, _g2) = tenant_world("sql3740-foreign-a", Others::Absent);
        let with = observe_guarded(&present, drops, &stmts);
        let without = observe_guarded(&absent, drops, &stmts);
        assert_eq!(with, without, "{drops:?}");
        for (st, o) in stmts.iter().zip(&with) {
            assert_eq!(
                code(o),
                "3F000",
                "{st}: must look like a missing schema: {o:?}"
            );
        }
        // 陽性対照: 自分の SCHEMA なら応答が変わる（常に拒否する実装を弾く）。
        let (own, _g3) = tenant_world("sql3740-foreign-own", Others::Absent);
        auto(&own, "alice", "CREATE SCHEMA hidden");
        auto(
            &own,
            "alice",
            "CREATE TABLE hidden.t (id BIGINT PRIMARY KEY, code TEXT, CONSTRAINT h_code UNIQUE (code))",
        );
        let mine = observe_guarded(&own, drops, &stmts);
        assert_ne!(mine, without, "{drops:?}: own schema must resolve");
    }
}

/// 別接続（同じテナント・別テナント）から、未コミットの DROP は見えない（`ON CONFLICT` の推論は確定済みの制約のまま）。
/// COMMIT の後にだけ効かなくなり、ROLLBACK の後は元のまま。確定した重複書き込みは COMMIT 後にだけ現れる。
#[test]
fn uncommitted_drop_constraint_is_invisible_to_other_connections() {
    let probes = [
        "EXPLAIN INSERT INTO t (id, code, n) VALUES (7, 'g', 7) ON CONFLICT (code) DO NOTHING",
        "EXPLAIN INSERT INTO t (id, code, n) VALUES (7, 'g', 7) ON CONFLICT ON CONSTRAINT t_code DO NOTHING",
        "EXPLAIN INSERT INTO t (id, code, n) VALUES (7, 'g', 7) ON CONFLICT (id) DO NOTHING",
        "SELECT id, code FROM t ORDER BY id",
    ];
    let observe = |core: &EngineCore, who: &str| -> Vec<Obs> {
        probes.iter().map(|p| dump(core, who, p)).collect()
    };
    for finish in ["ROLLBACK", "COMMIT"] {
        let (core, _g) = tenant_world(&format!("sql3740-other-{finish}"), Others::Present);
        let a0 = observe(&core, "alice");
        let b0 = observe(&core, "bob");
        // 確定済みの制約（`t_code`・`t_pkey`）が効いている間の推論は、計画を返す（拒否されない）。
        assert!(a0[..3].iter().all(|o| o.is_ok()), "{a0:?}");
        assert_eq!(compact(&a0[3]), "[[1,c1],[2,c2]]");
        assert_eq!(compact(&b0[3]), "[[1,c1],[2,bx]]");
        let (mut s, mut t) = begin_as(&core, "alice");
        tx_ok(
            &core,
            "alice",
            &mut s,
            &mut t,
            "ALTER TABLE t DROP CONSTRAINT t_code",
        );
        tx_ok(
            &core,
            "alice",
            &mut s,
            &mut t,
            "ALTER TABLE t DROP CONSTRAINT t_pkey",
        );
        tx_ok(
            &core,
            "alice",
            &mut s,
            &mut t,
            "INSERT INTO t (id, code, n) VALUES (1, 'c1', 3)",
        );
        assert_eq!(observe(&core, "alice"), a0, "same tenant, other connection");
        assert_eq!(observe(&core, "bob"), b0, "other tenant");
        tx_ok(&core, "alice", &mut s, &mut t, finish);
        if finish == "ROLLBACK" {
            assert_eq!(observe(&core, "alice"), a0);
            assert_eq!(observe(&core, "bob"), b0);
            // 制約は復元している: 重複は拒否される。
            assert_eq!(
                code(&dump(
                    &core,
                    "alice",
                    "INSERT INTO t (id, code, n) VALUES (1, 'c1', 3) USING OPERATION_ID 'r-1'"
                )),
                "23505"
            );
        } else {
            let a1 = observe(&core, "alice");
            let b1 = observe(&core, "bob");
            assert_eq!(code(&a1[0]), "42P10", "{a1:?}");
            assert_eq!(code(&a1[1]), "42704", "{a1:?}");
            assert_eq!(code(&a1[2]), "42P10", "{a1:?}");
            // 確定した DROP はカタログを共有する別テナントにも見える。行はテナントごとのまま。
            assert_eq!(b1[..3], a1[..3]);
            assert_eq!(compact(&a1[3]), "[[1,c1],[1,c1],[2,c2]]");
            assert_eq!(compact(&b1[3]), "[[1,c1],[2,bx]]");
            // bob も外れた UNIQUE で自分の重複を書ける。
            assert_eq!(
                code(&dump(
                    &core,
                    "bob",
                    "INSERT INTO t (id, code, n) VALUES (3, 'c1', 3) USING OPERATION_ID 'bob-dup'"
                )),
                "ok"
            );
        }
    }
}

// ---- 巻き戻し 4 形と積み直し ----

/// COMMIT・ROLLBACK・DDL の前の SAVEPOINT への `ROLLBACK TO`・DDL の後の SAVEPOINT への `ROLLBACK TO` の 4 形で、
/// Tx の中の制約の効き方と、Tx の後の autocommit の制約の効き方・表の中身を絶対値で固定する。積み直し（巻き戻した後に
/// 同じ DROP を再び積む）も確かめる。
#[test]
fn rollback_forms_and_restacking_around_drop_constraint() {
    // (終わり方, Tx 内の重複 INSERT の結果, COMMIT 後の t, autocommit の重複 INSERT の結果)
    let forms: [(&str, &str, &str, &str); 4] = [
        ("COMMIT", "-", "[[1,c1,1,1],[2,c2,2,2],[3,c1,3,Null]]", "ok"),
        ("ROLLBACK", "-", "[[1,c1,1,1],[2,c2,2,2]]", "23505"),
        (
            "ROLLBACK TO s0",
            "23505",
            "[[1,c1,1,1],[2,c2,2,2]]",
            "23505",
        ),
        (
            "ROLLBACK TO s1",
            "ok",
            "[[1,c1,1,1],[2,c2,2,2],[4,c1,4,Null]]",
            "ok",
        ),
    ];
    for (i, (finish, in_tx_probe, after_t, auto_probe)) in forms.into_iter().enumerate() {
        let (core, _g) = seeded(&format!("sql3740-rbforms-{i}"));
        let (mut s, mut t) = begin_as(&core, "alice");
        tx_ok(&core, "alice", &mut s, &mut t, "SAVEPOINT s0");
        tx_ok(
            &core,
            "alice",
            &mut s,
            &mut t,
            "ALTER TABLE t DROP CONSTRAINT t_code",
        );
        tx_ok(&core, "alice", &mut s, &mut t, "SAVEPOINT s1");
        tx_ok(
            &core,
            "alice",
            &mut s,
            &mut t,
            "INSERT INTO t (id, code, n) VALUES (3, 'c1', 3)",
        );
        let mut end = finish;
        if finish.starts_with("ROLLBACK TO") {
            tx_ok(&core, "alice", &mut s, &mut t, finish);
            tx_ok(&core, "alice", &mut s, &mut t, "SAVEPOINT g");
            let probe = render(tx_as(
                &core,
                "alice",
                &mut s,
                &mut t,
                "INSERT INTO t (id, code, n) VALUES (4, 'c1', 4)",
            ));
            assert_eq!(code(&probe), in_tx_probe, "{finish}: in-Tx probe");
            if in_tx_probe == "ok" {
                // 成功した probe の行は残す（`ROLLBACK TO s1` は DROP を残す形なので、行も確定する）。
            } else {
                tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK TO g");
            }
            end = "COMMIT";
        }
        tx_ok(&core, "alice", &mut s, &mut t, end);
        assert_eq!(
            compact(&dump(
                &core,
                "alice",
                "SELECT id, code, n, pid FROM t ORDER BY id, code"
            )),
            after_t,
            "{finish}"
        );
        let probe = dump(
            &core,
            "alice",
            "INSERT INTO t (id, code, n) VALUES (5, 'c1', 5) USING OPERATION_ID 'rb-auto'",
        );
        assert_eq!(code(&probe), auto_probe, "{finish}: autocommit probe");
        // 積み直し: 同じ DROP を新しい Tx に積み直しても、同じ結果になる（巻き戻しの残骸が無い）。
        if finish != "COMMIT" {
            let (mut s, mut t) = begin_as(&core, "alice");
            if auto_probe == "ok" {
                // 既に DROP 済み: 再度 DROP は 42704。
                assert_eq!(
                    code(&render(tx_as(
                        &core,
                        "alice",
                        &mut s,
                        &mut t,
                        "ALTER TABLE t DROP CONSTRAINT t_code"
                    ))),
                    "42704"
                );
            } else {
                tx_ok(
                    &core,
                    "alice",
                    &mut s,
                    &mut t,
                    "ALTER TABLE t DROP CONSTRAINT t_code",
                );
                tx_ok(
                    &core,
                    "alice",
                    &mut s,
                    &mut t,
                    "INSERT INTO t (id, code, n) VALUES (6, 'c1', 6)",
                );
                tx_ok(&core, "alice", &mut s, &mut t, "COMMIT");
                assert_eq!(
                    compact(&dump(
                        &core,
                        "alice",
                        "SELECT id FROM t WHERE code = 'c1' ORDER BY id"
                    )),
                    "[[1],[6]]"
                );
            }
        }
    }
}

/// 失敗した文は Tx を `Failed` にし、直前に張った SAVEPOINT へ `ROLLBACK TO` で戻すと、先に成功した文（SAVEPOINT の前）の
/// 値だけが残り、COMMIT の後も同じ。保証するのは SAVEPOINT による復元まで。SAVEPOINT なしで失敗した文の途中の行が残らないこと
/// （文単位の原子性）は、`Failed` の間は読めず外から観測できないため、このテストでは確かめない。
#[test]
fn failed_statement_marks_tx_failed_and_keeps_only_earlier_statements() {
    use engine::sql::transaction::TransactionStatus;
    let (core, _g) = seeded("sql3740-failed-partial");
    let (mut s, mut t) = begin_as(&core, "alice");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut t,
        "ALTER TABLE t DROP CONSTRAINT t_ck",
    );
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut t,
        "INSERT INTO t (id, code, n) VALUES (5, 'p5', -5)",
    );
    tx_ok(&core, "alice", &mut s, &mut t, "SAVEPOINT g");
    let r = render(tx_as(
        &core,
        "alice",
        &mut s,
        &mut t,
        "INSERT INTO t (id, code, n) VALUES (6, 'p6', -6), (7, 'c1', -7)",
    ));
    assert_eq!(code(&r), "23505");
    assert_eq!(t.status(), TransactionStatus::Failed);
    tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK TO g");
    assert_eq!(t.status(), TransactionStatus::InTransaction);
    let seen = render(tx_as(
        &core,
        "alice",
        &mut s,
        &mut t,
        "SELECT id, n FROM t ORDER BY id",
    ));
    assert_eq!(compact(&seen), "[[1,1],[2,2],[5,-5]]");
    tx_ok(&core, "alice", &mut s, &mut t, "COMMIT");
    assert_eq!(
        compact(&dump(
            &core,
            "alice",
            "SELECT id, code, n, pid FROM t ORDER BY id"
        )),
        "[[1,c1,1,1],[2,c2,2,2],[5,p5,-5,Null]]"
    );
}

// ---- 残る拒否の文言 ----

/// 残る拒否（RENAME を積んだ `removed` の Tx・SCHEMA 配下の DDL・マテビュー）は、対象が他テナントの表・誰も持たない表・
/// 名前の違う表のどれでも、SQLSTATE も文言も同じ（`to_string()`）。DROP CONSTRAINT を積んだ Tx でも同じ。
// RENAME を積んだ Tx の非 DDL 文の拒否（受け皿 #3693）。
// tracked: #3693
#[test]
fn remaining_rejections_do_not_depend_on_the_target() {
    let templates = [
        "ALTER TABLE {T} DROP CONSTRAINT h_code",
        "ALTER TABLE {T} RENAME TO t9",
        "ALTER TABLE {T} ADD CONSTRAINT x UNIQUE (code)",
        "ALTER TABLE {T} DROP COLUMN code",
        "REFRESH MATERIALIZED VIEW {T}",
        "DROP MATERIALIZED VIEW {T}",
        "CREATE INDEX ix ON {T} (code)",
        "TRUNCATE {T}",
        "SELECT * FROM {T}",
        "INSERT INTO {T} (id, code) VALUES (9, 'q')",
    ];
    let targets = ["hidden.t", "vault.t", "nosuch.t", "other.zz", "nosuchplain"];
    let scenarios: [(&str, &[&str]); 2] = [
        ("drop constraint only", D_CODE),
        (
            "removed by rename",
            &[
                "ALTER TABLE t DROP CONSTRAINT t_code",
                "ALTER TABLE par RENAME TO par_x",
            ],
        ),
    ];
    for (name, drops) in scenarios {
        let (present, _g1) = tenant_world("sql3740-rej-p", Others::Present);
        let (absent, _g2) = tenant_world("sql3740-rej-a", Others::Absent);
        for tpl in templates {
            let sqls: Vec<String> = targets.iter().map(|t| tpl.replace("{T}", t)).collect();
            let refs: Vec<&str> = sqls.iter().map(String::as_str).collect();
            let with = observe_guarded(&present, drops, &refs);
            let without = observe_guarded(&absent, drops, &refs);
            assert_eq!(
                with, without,
                "{name}: {tpl}: other tenants change the answer"
            );
            // 対象の名前・存在で文言が変わらない（利用者自身が書いた対象名の反映は除いて比べる）。
            let norm = |t: &str, o: &Obs| -> Obs {
                o.clone()
                    .map(|v| {
                        v.replace(t, "{T}")
                            .replace(t.split('.').next().unwrap_or(t), "{S}")
                    })
                    .map_err(|e| {
                        e.replace(t, "{T}")
                            .replace(t.split('.').next().unwrap_or(t), "{S}")
                    })
            };
            for (t, o) in targets.iter().zip(&with).filter(|(t, _)| t.contains('.')) {
                assert_eq!(
                    norm(t, o),
                    norm(targets[0], &with[0]),
                    "{name}: {tpl}: target {t} changes the answer"
                );
            }
        }
    }
    // RENAME を積んだ（`removed`）Tx の非 DDL 文。alice 自身の表（`t`・`s.t`）は、名前を含まない同一の固定文言。
    // 他テナントの SCHEMA・誰も持たない SCHEMA を指す文は、SCHEMA の存在の検査が先に働き、どちらも同じ `3F000`
    // （書いた名前の反映を除いて同一）。他テナントの行・SCHEMA の有無で応答は変わらない。
    let removed: &[&str] = &[
        "ALTER TABLE t DROP CONSTRAINT t_code",
        "ALTER TABLE par RENAME TO par_x",
    ];
    let own = ["t", "s.t"];
    let foreign = ["hidden.t", "vault.t", "nosuch.t", "other.zz"];
    let all: Vec<&str> = own.iter().chain(foreign.iter()).copied().collect();
    let (present, _g1) = tenant_world("sql3740-rej-removed-p", Others::Present);
    let (absent, _g2) = tenant_world("sql3740-rej-removed-a", Others::Absent);
    for tpl in [
        "SELECT * FROM {T}",
        "INSERT INTO {T} (id, code) VALUES (9, 'q')",
        "UPDATE {T} SET code = 'x'",
        "DELETE FROM {T}",
        "TRUNCATE {T}",
    ] {
        let sqls: Vec<String> = all.iter().map(|t| tpl.replace("{T}", t)).collect();
        let refs: Vec<&str> = sqls.iter().map(String::as_str).collect();
        let with = observe_guarded(&present, removed, &refs);
        let without = observe_guarded(&absent, removed, &refs);
        assert_eq!(with, without, "{tpl}: other tenants change the answer");
        for i in 0..own.len() {
            assert_eq!(code(&with[i]), "0A000", "{tpl}: {}", all[i]);
            assert_eq!(
                with[i], with[0],
                "{tpl}: own target {} changes the answer",
                all[i]
            );
        }
        for i in own.len()..all.len() {
            assert_eq!(code(&with[i]), "3F000", "{tpl}: {}", all[i]);
            assert_eq!(
                normalize_target(all[i], &with[i]),
                normalize_target(all[own.len()], &with[own.len()]),
                "{tpl}: foreign target {} changes the answer",
                all[i]
            );
        }
    }
}

/// 利用者が書いた対象名（SCHEMA 修飾を含む）の反映を伏せた応答。
fn normalize_target(t: &str, o: &Obs) -> Obs {
    let schema = t.split('.').next().unwrap_or(t);
    let f = |v: &String| v.replace(t, "{T}").replace(schema, "{S}");
    o.as_ref().map(f).map_err(f)
}

// ---- 束縛ロール（主体 × 入口 × 文） ----

#[derive(Clone, Copy, Debug, PartialEq)]
enum Who {
    /// 未束縛の運用者（DDL 権限つき）。
    Operator,
    /// 運用者権限つきの束縛ロール（`rb`）。
    OperatorRole,
    /// 初期ロールの全権限（DDL 権限なし。表の所有者 `ra` ではない `rc`）。
    Bootstrap,
    /// ACL の対象（権限の付与なし）。
    AclNone,
    /// ACL の対象（`t` への SELECT だけ付与）。
    AclSelect,
}

const WHOS: [Who; 5] = [
    Who::Operator,
    Who::OperatorRole,
    Who::Bootstrap,
    Who::AclNone,
    Who::AclSelect,
];

fn who_session(w: Who) -> SessionState {
    let mut s = SessionState::default();
    // wire-server の handshake と同じく、解決テナントを束縛する（拡張クエリの Parse が SCHEMA 修飾の解決に使う）。
    assert!(s.bind_resolution_tenant("alice"));
    match w {
        Who::Operator => s.allow_ddl(),
        Who::OperatorRole => {
            s.bind_role_ids(2, 2);
            s.allow_ddl();
        }
        Who::Bootstrap => {
            s.bind_role_ids(3, 3);
            s.grant_bootstrap_all_privileges();
        }
        Who::AclNone | Who::AclSelect => s.bind_role_ids(2, 2),
    }
    s
}

const ROLE_STMTS: [&str; 7] = [
    "SELECT id FROM t",
    "INSERT INTO t (id, code, n) VALUES (3, 'c1', 9)",
    "UPDATE t SET n = 5 WHERE id = 1",
    "DELETE FROM t WHERE id = 1",
    "TRUNCATE t",
    "INSERT INTO t (id, code, n) VALUES (3, 'c1', 9) ON CONFLICT (code) DO NOTHING",
    "SELECT id FROM t WHERE code = 'c1'",
];

#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    /// DROP を同じ Tx に積む。
    InTx,
    /// DROP を運用者が先に確定させる。
    Committed,
    /// DROP を流さない。
    NoDrop,
}

/// 主体 `who` の Tx で `ROLE_STMTS` を（SAVEPOINT 付きで）流した結果。先頭は DROP の応答（`InTx` 以外は `None`）。
/// `ext` が真なら各文を Parse・Bind・Execute の拡張クエリで流す。
fn role_obs(label: &str, who: Who, mode: Mode, ext: bool) -> (Option<Obs>, Vec<Obs>) {
    // ロール `ra`（ID 1）が表の所有者になる（`GRANT` は所有者だけが流せる）。`rb`（ID 2）が束縛ロールの主体。
    let (core, _g) = new_core(label);
    for sql in ["CREATE ROLE ra", "CREATE ROLE rb", "CREATE ROLE rc"] {
        auto(&core, "alice", sql);
    }
    let mut owner = SessionState::default();
    owner.bind_role_ids(1, 1);
    owner.allow_ddl();
    let mut owner_run = |sql: &str| {
        core.execute_sql_in_session(
            &crate::sql3740_drop_constraint_matrix::ctx("alice"),
            &mut owner,
            sql,
        )
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    };
    for sql in crate::sql3740_drop_constraint_matrix::SETUP
        .iter()
        .chain(crate::sql3740_drop_constraint_matrix::SEED.iter())
    {
        owner_run(sql);
    }
    if who == Who::AclSelect {
        owner_run("GRANT SELECT ON t TO rb");
    }
    if mode == Mode::Committed {
        owner_run("ALTER TABLE t DROP CONSTRAINT t_code");
    }
    let mut s = who_session(who);
    let mut t = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut t, "BEGIN");
    let drop_obs = (mode == Mode::InTx).then(|| {
        render(tx_as(
            &core,
            "alice",
            &mut s,
            &mut t,
            "ALTER TABLE t DROP CONSTRAINT t_code",
        ))
    });
    let mut out = Vec::new();
    for st in ROLE_STMTS {
        let _ = tx_as(&core, "alice", &mut s, &mut t, "SAVEPOINT g");
        let r = if ext {
            match crate::sql3740_drop_constraint_matrix::bind(&core, &s, &t, st, &[]) {
                Ok(p) => render(crate::sql3740_drop_constraint_matrix::execute(
                    &core, "alice", &mut s, &mut t, &p,
                )),
                Err(e) => Err(format!("{}: {e}", e.wire_code())),
            }
        } else {
            render(tx_as(&core, "alice", &mut s, &mut t, st))
        };
        out.push(r);
        let _ = tx_as(&core, "alice", &mut s, &mut t, "ROLLBACK TO g");
    }
    let _ = tx_as(&core, "alice", &mut s, &mut t, "ROLLBACK");
    (drop_obs, out)
}

fn short(o: &Obs) -> String {
    match o {
        Ok(_) => "ok".into(),
        Err(e) => e.split(':').next().unwrap_or("").to_string(),
    }
}

/// 主体 × 簡易・拡張 × 文の表。運用者権限を持つ主体は DROP を Tx に積め、全文がオラクル（DROP 確定済み）と一致する。
/// DDL 権限を持たない主体（初期ロール・ACL の対象）は DROP 自体が `42501` で、DDL 済みの状態に到達しない。
/// ACL の判定（権限なし `42501`・SELECT のみ付与）は DROP を確定させても流さなくても同じ。
// tracked: #3696
#[test]
fn bound_role_principals_by_entry_and_statement() {
    let mut table = Vec::new();
    let mut bad = Vec::new();
    for who in WHOS {
        for ext in [false, true] {
            let tag = format!("{who:?}-{}", if ext { "ext" } else { "simple" });
            let (drop_obs, got) = role_obs(&format!("sql3740-role-{tag}-tx"), who, Mode::InTx, ext);
            let (_, orc) = role_obs(&format!("sql3740-role-{tag}-or"), who, Mode::Committed, ext);
            let (_, nod) = role_obs(&format!("sql3740-role-{tag}-nd"), who, Mode::NoDrop, ext);
            let drop_code = drop_obs.as_ref().map(short).unwrap_or_default();
            table.push(format!(
                "{tag}: drop={drop_code} tx={:?} oracle={:?} nodrop={:?}",
                got.iter().map(short).collect::<Vec<_>>(),
                orc.iter().map(short).collect::<Vec<_>>(),
                nod.iter().map(short).collect::<Vec<_>>(),
            ));
            if drop_code == "ok" {
                if who == Who::OperatorRole && ext {
                    // 束縛ロールの拡張クエリは DDL を積んだ Tx で固定文言の `0A000`（受け皿 #3696）。DROP を流さない世界は受理する
                    // ので過剰な拒否（fail-closed 側）で、文言は全文で同一。
                    if !got.iter().all(|o| code(o) == "0A000" && o == &got[0]) {
                        bad.push(format!("{tag}: expected the fixed gate: {got:?}"));
                    }
                } else if got != orc {
                    bad.push(format!("{tag}: tx differs from the oracle"));
                }
            } else {
                if drop_code != "42501" {
                    bad.push(format!("{tag}: DDL gate is {drop_code}"));
                }
                if !got.iter().all(|o| matches!(code(o), "25P02" | "42501")) {
                    bad.push(format!("{tag}: reached a DDL-ed state: {got:?}"));
                }
            }
        }
    }
    let joined = table.join("\n");
    assert!(bad.is_empty(), "{}\n{joined}", bad.join("\n"));
    assert_eq!(joined, ROLE_TABLE.trim(), "measured role table");
}

/// 実測表（`<主体>-<入口>: drop=<DROP の応答> tx=<各文> oracle=<DROP 確定済み> nodrop=<DROP なし>`）。ACL の対象は
/// DDL の段で `42501` になり DDL 済みの状態に届かない。運用者権限つきの束縛ロールの拡張クエリは、DDL を積んだ Tx で固定文言の
/// `0A000`（受け皿 #3696）。
const ROLE_TABLE: &str = "\
Operator-simple: drop=ok tx=[\"ok\", \"ok\", \"ok\", \"ok\", \"ok\", \"42P10\", \"ok\"] oracle=[\"ok\", \"ok\", \"ok\", \"ok\", \"ok\", \"42P10\", \"ok\"] nodrop=[\"ok\", \"23505\", \"ok\", \"ok\", \"ok\", \"ok\", \"ok\"]\n\
Operator-ext: drop=ok tx=[\"ok\", \"ok\", \"ok\", \"ok\", \"ok\", \"42P10\", \"ok\"] oracle=[\"ok\", \"ok\", \"ok\", \"ok\", \"ok\", \"42P10\", \"ok\"] nodrop=[\"ok\", \"23505\", \"ok\", \"ok\", \"ok\", \"ok\", \"ok\"]\n\
OperatorRole-simple: drop=ok tx=[\"ok\", \"ok\", \"ok\", \"ok\", \"ok\", \"42P10\", \"ok\"] oracle=[\"ok\", \"ok\", \"ok\", \"ok\", \"ok\", \"42P10\", \"ok\"] nodrop=[\"ok\", \"23505\", \"ok\", \"ok\", \"ok\", \"ok\", \"ok\"]\n\
OperatorRole-ext: drop=ok tx=[\"0A000\", \"0A000\", \"0A000\", \"0A000\", \"0A000\", \"0A000\", \"0A000\"] oracle=[\"ok\", \"ok\", \"ok\", \"ok\", \"ok\", \"42P10\", \"ok\"] nodrop=[\"ok\", \"23505\", \"ok\", \"ok\", \"ok\", \"ok\", \"ok\"]\n\
Bootstrap-simple: drop=42501 tx=[\"25P02\", \"25P02\", \"25P02\", \"25P02\", \"25P02\", \"25P02\", \"25P02\"] oracle=[\"ok\", \"ok\", \"ok\", \"ok\", \"ok\", \"42P10\", \"ok\"] nodrop=[\"ok\", \"23505\", \"ok\", \"ok\", \"ok\", \"ok\", \"ok\"]\n\
Bootstrap-ext: drop=42501 tx=[\"25P02\", \"25P02\", \"25P02\", \"25P02\", \"25P02\", \"25P02\", \"25P02\"] oracle=[\"ok\", \"ok\", \"ok\", \"ok\", \"ok\", \"42P10\", \"ok\"] nodrop=[\"ok\", \"23505\", \"ok\", \"ok\", \"ok\", \"ok\", \"ok\"]\n\
AclNone-simple: drop=42501 tx=[\"25P02\", \"25P02\", \"25P02\", \"25P02\", \"25P02\", \"25P02\", \"25P02\"] oracle=[\"42501\", \"42501\", \"42501\", \"42501\", \"42501\", \"42501\", \"42501\"] nodrop=[\"42501\", \"42501\", \"42501\", \"42501\", \"42501\", \"42501\", \"42501\"]\n\
AclNone-ext: drop=42501 tx=[\"42501\", \"42501\", \"42501\", \"42501\", \"42501\", \"42501\", \"42501\"] oracle=[\"42501\", \"42501\", \"42501\", \"42501\", \"42501\", \"42501\", \"42501\"] nodrop=[\"42501\", \"42501\", \"42501\", \"42501\", \"42501\", \"42501\", \"42501\"]\n\
AclSelect-simple: drop=42501 tx=[\"25P02\", \"25P02\", \"25P02\", \"25P02\", \"25P02\", \"25P02\", \"25P02\"] oracle=[\"ok\", \"42501\", \"42501\", \"42501\", \"42501\", \"42501\", \"ok\"] nodrop=[\"ok\", \"42501\", \"42501\", \"42501\", \"42501\", \"42501\", \"ok\"]\n\
AclSelect-ext: drop=42501 tx=[\"25P02\", \"42501\", \"42501\", \"42501\", \"42501\", \"42501\", \"25P02\"] oracle=[\"ok\", \"42501\", \"42501\", \"42501\", \"42501\", \"42501\", \"ok\"] nodrop=[\"ok\", \"42501\", \"42501\", \"42501\", \"42501\", \"42501\", \"ok\"]\
";

// ---- 行ポリシー・トリガつきの表 ----

/// `observe_world` の入力。`pre` は運用者が先に確定させる準備、`tx_ddl` は Tx に積む DDL。
fn observe_world(
    label: &str,
    pre: &[&str],
    tx_ddl: &[&str],
    committed: &[&str],
    stmts: &[&str],
) -> Vec<Obs> {
    let (core, _g) = seeded(label);
    for p in pre {
        auto(&core, "alice", p);
    }
    for d in committed {
        auto(&core, "alice", d);
    }
    observe_guarded(&core, tx_ddl, stmts)
}

const POLICY_PRE: [&str; 3] = [
    "INSERT INTO t (id, code, n, pid) VALUES (9, 'hid', 9, 1) USING OPERATION_ID 'hid-row'",
    "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
    "CREATE POLICY p ON t AS PERMISSIVE FOR ALL USING (n < 5)",
];

const POLICY_STMTS: [&str; 8] = [
    "SELECT id FROM t ORDER BY id",
    "UPDATE t SET n = n + 1",
    "DELETE FROM t WHERE id = 9",
    "INSERT INTO t (id, code, n) VALUES (3, 'c3', 3)",
    "INSERT INTO t (id, code, n) VALUES (4, 'c4', 9)",
    "INSERT INTO t (id, code, n) VALUES (5, 'c1', 3)",
    "SELECT count(*) FROM t",
    "INSERT INTO t (id, code, n) VALUES (9, 'hid', 1) ON CONFLICT (code) DO UPDATE SET n = excluded.n",
];

/// 行ポリシーつきの表で、DROP CONSTRAINT を積んだ Tx の判定は DROP を先に確定させた世界と一致し、ポリシーが隠す行
/// （n = 9）は読まれも更新もされない。
#[test]
fn row_policy_table_verdicts_do_not_change_across_drop_constraint() {
    for (name, drops) in [("code", D_CODE), ("check", D_CK)] {
        let tx = observe_world(
            &format!("sql3740-policy-{name}-tx"),
            &POLICY_PRE,
            drops,
            &[],
            &POLICY_STMTS,
        );
        let or = observe_world(
            &format!("sql3740-policy-{name}-or"),
            &POLICY_PRE,
            &[],
            drops,
            &POLICY_STMTS,
        );
        assert_eq!(tx, or, "{name}");
        // 絶対値（隠す行 id 9・n = 9 は、読み取り・件数・UPDATE・DELETE・INSERT・`ON CONFLICT` のどれにも現れない）。
        let got: Vec<String> = tx.iter().map(compact).collect();
        assert_eq!(got, policy_expected(name), "{name}");
    }
}

/// `POLICY_STMTS` の各文の絶対値（`compact` 形）。
fn policy_expected(name: &str) -> Vec<String> {
    POLICY_EXPECT
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, v)| v.iter().map(|x| x.to_string()).collect())
        .unwrap_or_default()
}

const POLICY_EXPECT: [(&str, [&str; 8]); 2] = [
    (
        "code",
        [
            "[[1],[2]]",
            "Update(UpdateOutcome{rows_affected:2",
            "Delete(DeleteOutcome{rows_affected:0",
            "Insert(InsertOutcome{rows_affected:1,incremental:None",
            "ERR 42501: new row violates row-level security policy for table \"t\"",
            "Insert(InsertOutcome{rows_affected:1,incremental:None",
            "[[2]]",
            "ERR 42P10: there is no unique or exclusion constraint matching the ON CONFLICT specification",
        ],
    ),
    (
        "check",
        [
            "[[1],[2]]",
            "Update(UpdateOutcome{rows_affected:2",
            "Delete(DeleteOutcome{rows_affected:0",
            "Insert(InsertOutcome{rows_affected:1,incremental:None",
            "ERR 42501: new row violates row-level security policy for table \"t\"",
            "ERR 23505: unique constraint violation",
            "[[2]]",
            "ERR 42501: new row violates row-level security policy (USING expression) for table \"t\"",
        ],
    ),
];

/// SCHEMA 配下の表 `s.tt`（共有の public 表にはトリガを置けない）に BEFORE INSERT のトリガを置く。本体は public の `t` へ
/// code `c1`（既存の行と重複）を書くため、`t_code` の有無が本体の成否に現れる。
const TRIGGER_PRE: [&str; 4] = [
    "CREATE SCHEMA s",
    "CREATE TABLE s.tt (id BIGINT PRIMARY KEY, body TEXT)",
    "CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO t (id, code, n) VALUES (NEW.id + 100, 'c1', 1); RETURN NEW; END $$",
    "CREATE TRIGGER tg BEFORE INSERT ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
];

const TRIGGER_STMTS: [&str; 6] = [
    "SELECT id FROM s.tt ORDER BY id",
    "INSERT INTO s.tt (id, body) VALUES (1, 'x')",
    "UPDATE s.tt SET body = 'y' WHERE id = 1",
    "DELETE FROM s.tt WHERE id = 1",
    "TRUNCATE s.tt",
    "INSERT INTO t (id, code, n) VALUES (3, 'c3', 3)",
];

/// トリガのある表は既存の判定のまま: DROP CONSTRAINT を積んだ Tx の各文の結果は、制約に依存しない文では無関係な DDL
/// （`CREATE TABLE`）を積んだ Tx と同じ。本体が `t_code` に触れる INSERT は、DROP を確定させた世界と一致する
/// （トリガ本体は同じ Tx の制約の状態を読み、古い制約の判定で成功も失敗もしない）。
#[test]
fn trigger_table_verdicts_match_a_neutral_ddl_tx() {
    for (name, drops) in [("code", D_CODE), ("check", D_CK)] {
        let with_drop = observe_world(
            &format!("sql3740-trig-{name}-d"),
            &TRIGGER_PRE,
            drops,
            &[],
            &TRIGGER_STMTS,
        );
        let neutral = observe_world(
            &format!("sql3740-trig-{name}-n"),
            &TRIGGER_PRE,
            &["CREATE TABLE zz (x INTEGER)"],
            &[],
            &TRIGGER_STMTS,
        );
        let oracle = observe_world(
            &format!("sql3740-trig-{name}-o"),
            &TRIGGER_PRE,
            &[],
            drops,
            &TRIGGER_STMTS,
        );
        let shorts = |v: &[Obs]| v.iter().map(short).collect::<Vec<_>>();
        // 制約の有無に依存しない文は、無関係な DDL を積んだ Tx と同じ。
        for i in [0, 2, 3, 4] {
            assert_eq!(with_drop[i], neutral[i], "{name}: {}", TRIGGER_STMTS[i]);
        }
        // 全文がオラクル（DROP を先に確定させた世界）と一致する。
        assert_eq!(with_drop, oracle, "{name}");
        // 絶対値: 本体の重複 INSERT は `t_code` を外せば通り、残せば `23505`。
        let expected: Vec<&str> = if name == "code" {
            vec!["ok"; 6]
        } else {
            vec!["ok", "23505", "ok", "ok", "ok", "ok"]
        };
        assert_eq!(shorts(&with_drop), expected, "{name}");
        assert_eq!(
            shorts(&neutral)[1],
            "23505",
            "{name}: neutral DDL keeps the constraint"
        );
    }
}

// ---- 世代キャッシュ ----

/// ベクトル列つきの `vt` を足した世界。alice は `v1`・`v2`、bob は同じ code の `v1` を持つ。
fn vt_world(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, g) = seeded(label);
    for sql in [
        "CREATE TABLE vt (id BIGINT PRIMARY KEY, code TEXT, embedding VECTOR(2) NOT NULL)",
        "ALTER TABLE vt ADD CONSTRAINT vt_code UNIQUE (code)",
        "INSERT INTO vt (id, code, embedding) VALUES (1, 'v1', '[1,0]'), (2, 'v2', '[0,1]') USING OPERATION_ID 'vt-a'",
    ] {
        auto(&core, "alice", sql);
    }
    auto(
        &core,
        "bob",
        "INSERT INTO vt (id, code, embedding) VALUES (7, 'v1', '[1,0]') USING OPERATION_ID 'vt-b'",
    );
    (core, g)
}

const VT_READS: [&str; 4] = [
    "SELECT id FROM vt ORDER BY embedding <=> '[1,0]' LIMIT 5",
    "SELECT id FROM vt WHERE code = 'v1'",
    "SELECT count(*) FROM vt",
    "SELECT id, code FROM vt ORDER BY id",
];

fn vt_observe(core: &EngineCore) -> Vec<Obs> {
    let mut out = Vec::new();
    for who in ["alice", "bob"] {
        for r in VT_READS {
            out.push(dump(core, who, r));
        }
    }
    // 一意検査・ON CONFLICT の推論も、確定済みの宣言（巻き戻した DROP を含まない）で働く。
    out.extend(observe_guarded(
        core,
        &[],
        &[
            "INSERT INTO vt (id, code, embedding) VALUES (9, 'v1', '[1,1]')",
            "INSERT INTO vt (id, code, embedding) VALUES (9, 'v1', '[1,1]') ON CONFLICT (code) DO NOTHING",
        ],
    ));
    out
}

/// Tx の DROP CONSTRAINT と重複行の書き込み・読み取り（キャッシュを温めうる）を ROLLBACK（または ROLLBACK TO）した後、
/// 同じ表の別の書き込みを COMMIT して世代を進めても、別接続の一意検査・SELECT・ベクトル検索・件数に取り消した行・
/// 外れた制約が現れない。Tx を流さない世界（オラクル）と全応答が一致する。
///
/// 経路上のキャッシュの根拠: 世代キーのキャッシュ（`SqlArenaCache`・`ScalarIndexCache`・`VisibleBitmapCache`・
/// `SparseIndexCache`・`PrefilterCache`・`IndexCatalogGateCache`・HNSW）は、DDL を積んだ Tx の読み取り源が共有 write
/// txn のとき lookup も insert もしない（`ReadSource::snapshot()` が `None`。V4・P0）。確定済み側のキャッシュは
/// 世代の再利用後も確定済みの内容だけから作り直される。
#[test]
fn rolled_back_drop_constraint_leaves_no_state_in_generation_keyed_caches() {
    for finish in ["ROLLBACK", "ROLLBACK TO"] {
        let (core, _g) = vt_world(&format!("sql3740-cache-{}", finish.len()));
        let (oracle, _g2) = vt_world(&format!("sql3740-cache-o-{}", finish.len()));
        // 温める（確定済みの世代 N でキャッシュを作る）。
        let warm = vt_observe(&core);
        assert_eq!(warm, vt_observe(&oracle));
        // 温めた確定済みの内容の絶対値（alice は 2 行、bob は同じ code の 1 行）。
        assert_eq!(compact(&warm[0]), "[[1],[2]]");
        assert_eq!(compact(&warm[1]), "[[1]]");
        assert_eq!(compact(&warm[2]), "[[2]]");
        assert_eq!(compact(&warm[4]), "[[7]]");
        let (mut s, mut t) = begin_as(&core, "alice");
        tx_ok(&core, "alice", &mut s, &mut t, "SAVEPOINT sp");
        tx_ok(
            &core,
            "alice",
            &mut s,
            &mut t,
            "ALTER TABLE vt DROP CONSTRAINT vt_code",
        );
        tx_ok(
            &core,
            "alice",
            &mut s,
            &mut t,
            "INSERT INTO vt (id, code, embedding) VALUES (3, 'v1', '[1,0.01]')",
        );
        // Tx 内の読み取り（write txn の内容。キャッシュには載らない）。重複行 3 を含む絶対値。
        for (r, want) in VT_READS.iter().zip([
            "[[1],[3],[2]]",
            "[[1],[3]]",
            "[[3]]",
            "[[1,v1],[2,v2],[3,v1]]",
        ]) {
            let got = compact(&render(tx_as(&core, "alice", &mut s, &mut t, r)));
            assert_eq!(got, want, "{r}");
        }
        assert_eq!(
            compact(&render(tx_as(
                &core,
                "alice",
                &mut s,
                &mut t,
                "SELECT count(*) FROM vt"
            ))),
            "[[3]]"
        );
        if finish == "ROLLBACK" {
            tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
        } else {
            tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK TO sp");
            tx_ok(&core, "alice", &mut s, &mut t, "COMMIT");
        }
        // 世代を進める別の書き込み（同じ表）。Tx が捨てた番号を再利用する。
        for c in [&core, &oracle] {
            auto(
                c,
                "alice",
                "INSERT INTO vt (id, code, embedding) VALUES (4, 'v4', '[0.5,0.5]') USING OPERATION_ID 'vt-reuse'",
            );
        }
        let after = vt_observe(&core);
        assert_eq!(after, vt_observe(&oracle), "{finish}");
        // 絶対値。
        assert_eq!(compact(&after[0]), "[[1],[4],[2]]", "{finish}");
        assert_eq!(compact(&after[1]), "[[1]]", "{finish}");
        assert_eq!(compact(&after[2]), "[[3]]", "{finish}");
        assert_eq!(compact(&after[4]), "[[7]]", "{finish}: bob's vector search");
        assert_eq!(compact(&after[6]), "[[1]]", "{finish}: bob's count");
        assert_eq!(
            code(&after[8]),
            "23505",
            "{finish}: the unique constraint is back"
        );
        assert_eq!(
            code(&after[9]),
            "ok",
            "{finish}: upsert on code resolves again"
        );
    }
}

// ---- 中断（57014） ----

/// 確認点の通過回数 `n` を 0 から掃引し、DROP CONSTRAINT 本体（UNIQUE・PRIMARY KEY・CHECK・FOREIGN KEY）で `57014` に
/// しても、`ROLLBACK TO` で復帰でき、部分適用（索引の刈り込み・カタログの更新）が残らない（制約は効いたまま）。掃引は時計に
/// 頼らず、`n` が確認点の総数以上で成功して終わる。発火した確認点の名前の集合も固定する。
#[test]
fn deadline_during_drop_constraint_leaves_no_partial_application() {
    use engine::interrupt::{install_fire_after_checks_counting_immediate, probe_fired_site};
    let seed = crate::sql3740_drop_constraint_matrix::seed_dumps();
    // (外す制約, その制約が効いていることを示す文, 期待する SQLSTATE)
    let constraints = [
        (
            "ALTER TABLE t DROP CONSTRAINT t_code",
            "INSERT INTO t (id, code, n) VALUES (3, 'c1', 3)",
            "23505",
        ),
        (
            "ALTER TABLE t DROP CONSTRAINT t_pkey",
            "INSERT INTO t (id, code, n) VALUES (1, 'z', 3)",
            "23505",
        ),
        (
            "ALTER TABLE t DROP CONSTRAINT t_ck",
            "INSERT INTO t (id, code, n) VALUES (3, 'c3', -1)",
            "23514",
        ),
        (
            "ALTER TABLE t DROP CONSTRAINT t_fk",
            "INSERT INTO t (id, code, n, pid) VALUES (3, 'c3', 3, 99)",
            "23503",
        ),
    ];
    let mut all_sites: Vec<&'static str> = Vec::new();
    for (ci, (drop_sql, probe, probe_code)) in constraints.iter().enumerate() {
        let mut sites: Vec<&'static str> = Vec::new();
        for n in 0..400u32 {
            let (core, _g) = seeded(&format!("sql3740-57014-drop-{ci}-{n}"));
            let (mut s, mut t) = begin_as(&core, "alice");
            tx_ok(&core, "alice", &mut s, &mut t, "SAVEPOINT sp");
            let (r, site) = {
                let _p = install_fire_after_checks_counting_immediate(n);
                let r = render(tx_as(&core, "alice", &mut s, &mut t, drop_sql));
                (r, probe_fired_site())
            };
            match r {
                Err(_) => {
                    assert_eq!(code(&r), "57014", "{drop_sql}: n={n}");
                    sites.push(site.expect("a failure needs a fired site"));
                    tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK TO sp");
                    // 制約は効いたまま（部分適用なし）。
                    let r = render(tx_as(&core, "alice", &mut s, &mut t, probe));
                    assert_eq!(
                        code(&r),
                        *probe_code,
                        "{drop_sql}: n={n}: constraint must be intact"
                    );
                    tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK TO sp");
                    tx_ok(&core, "alice", &mut s, &mut t, "COMMIT");
                    let dumps: Vec<Obs> = crate::sql3740_drop_constraint_matrix::DUMPS
                        .iter()
                        .map(|d| dump(&core, "alice", d))
                        .collect();
                    assert_eq!(dumps, seed, "{drop_sql}: n={n}");
                    // 復帰後に同じ DROP をやり直せ、外れる。
                    auto(&core, "alice", drop_sql);
                }
                Ok(_) => {
                    assert_eq!(site, None, "{drop_sql}: n={n}");
                    break;
                }
            }
        }
        assert!(!sites.is_empty(), "{drop_sql}: no check point on the path");
        all_sites.extend(sites);
    }
    all_sites.sort_unstable();
    all_sites.dedup();
    assert!(
        all_sites.contains(&"ddl_final"),
        "the final check of the DDL body is on the path: {all_sites:?}"
    );
    assert!(all_sites.len() >= 2, "{all_sites:?}");
}

/// DROP の後の DML（INSERT・INSERT ... SELECT・UPDATE・DELETE・TRUNCATE）の途中で `57014` にしても、`ROLLBACK TO` で
/// 戻り、先に成功した文の値だけが残る。掃引は `n` が確認点の総数以上で成功して終わる。
#[test]
fn deadline_during_dml_after_drop_constraint_keeps_only_earlier_statements() {
    use engine::interrupt::{install_fire_after_checks_counting_immediate, probe_fired_site};
    let stmts = [
        "INSERT INTO t (id, code, n) SELECT id + 10, k, id FROM par",
        "UPDATE t SET n = n + 100",
        "DELETE FROM par WHERE id = 1",
        "TRUNCATE t",
        "INSERT INTO t (id, code, n) VALUES (3, 'c1', -1)",
    ];
    for (si, st) in stmts.iter().enumerate() {
        let mut fired = 0;
        for n in 0..400u32 {
            let (core, _g) = seeded(&format!("sql3740-57014-dml-{si}-{n}"));
            let (mut s, mut t) = begin_as(&core, "alice");
            for d in [
                "ALTER TABLE t DROP CONSTRAINT t_code",
                "ALTER TABLE t DROP CONSTRAINT t_ck",
                "ALTER TABLE t DROP CONSTRAINT t_fk",
            ] {
                tx_ok(&core, "alice", &mut s, &mut t, d);
            }
            tx_ok(
                &core,
                "alice",
                &mut s,
                &mut t,
                "INSERT INTO t (id, code, n) VALUES (5, 'p5', 5)",
            );
            tx_ok(&core, "alice", &mut s, &mut t, "SAVEPOINT sp");
            let (r, site) = {
                let _p = install_fire_after_checks_counting_immediate(n);
                let r = render(tx_as(&core, "alice", &mut s, &mut t, st));
                (r, probe_fired_site())
            };
            if r.is_err() {
                assert_eq!(code(&r), "57014", "{st}: n={n}");
                assert!(site.is_some(), "{st}: n={n}");
                fired += 1;
                tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK TO sp");
                tx_ok(&core, "alice", &mut s, &mut t, "COMMIT");
                assert_eq!(
                    compact(&dump(
                        &core,
                        "alice",
                        "SELECT id, code, n, pid FROM t ORDER BY id"
                    )),
                    "[[1,c1,1,1],[2,c2,2,2],[5,p5,5,Null]]",
                    "{st}: n={n}: only the earlier statement remains"
                );
                assert_eq!(
                    compact(&dump(&core, "alice", "SELECT id, k FROM par ORDER BY id")),
                    "[[1,p1],[2,p2]]",
                    "{st}: n={n}"
                );
            } else {
                assert_eq!(site, None, "{st}: n={n}");
                tx_ok(&core, "alice", &mut s, &mut t, "ROLLBACK");
                break;
            }
        }
        let expected = match si {
            0 => 5,
            1 => 8,
            2 => 6,
            // TRUNCATE: 閉包の走査の確認点（`truncate_closure` と逆参照の走査。Issue #3738 で実行本体へ移した）を含む。
            3 => 20,
            _ => 2,
        };
        assert_eq!(fired, expected, "{st}: number of sweep points");
    }
}

// ---- 温めた本体・参照アクションが DROP の前後で古い制約を使わない ----

/// SCHEMA 配下の表 `s.tt` の BEFORE INSERT トリガ。本体は `body = 'dup'` のとき `t` へ code `c1`（既存の行と重複）を、それ以外は
/// `body` を code として書く。本体を 1 回発火させて温めた後でも、`t_code` の有無が次の発火の成否に現れる。
const TRG_SETUP: &[&str] = &[
    "CREATE SCHEMA s",
    "CREATE TABLE s.tt (id BIGINT PRIMARY KEY, body TEXT)",
    "CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.body = 'dup' THEN INSERT INTO t (id, code, n) VALUES (NEW.id + 100, 'c1', 1); ELSE INSERT INTO t (id, code, n) VALUES (NEW.id + 100, NEW.body, 1); END IF; RETURN NEW; END $$",
    "CREATE TRIGGER tg BEFORE INSERT ON s.tt FOR EACH ROW EXECUTE FUNCTION trg()",
];
const FIRE_WARM: &str = "INSERT INTO s.tt (id, body) VALUES (1, 'w1')";
const FIRE_DUP2: &str = "INSERT INTO s.tt (id, body) VALUES (2, 'dup')";
const FIRE_DUP3: &str = "INSERT INTO s.tt (id, body) VALUES (3, 'dup')";
const FIRE_EXT: &str = "INSERT INTO s.tt (id, body) VALUES ($1, $2)";

fn codes_of_pairs(pairs: &[(Obs, Obs)]) -> Vec<String> {
    pairs.iter().map(|(g, _)| code(g).to_string()).collect()
}

fn trg_script(drops: &'static [&'static str], steps: Vec<Step>, oracle: Oracle) -> Script {
    let mut sc = Script::new(drops, steps);
    sc.setup_extra = TRG_SETUP;
    sc.oracle = oracle;
    sc
}

/// 同じセッションで DROP の前にトリガを 1 回発火させて本体を温めてから DROP し、もう一度発火する。DROP を先に確定させた世界と
/// 全手一致し（簡易・拡張）、`t_code` を残した世界（`control`）では `23505` になる。
#[test]
fn warmed_trigger_body_follows_the_dropped_constraint() {
    use Step::*;
    let simple = vec![Sql(FIRE_WARM), Drop, Sql(FIRE_DUP2)];
    let ext = vec![
        Bind("a", stmt_v(FIRE_EXT, &["1", "w1"])),
        Exec("a"),
        Drop,
        Bind("b", stmt_v(FIRE_EXT, &["2", "dup"])),
        Exec("b"),
    ];
    for (name, steps, want) in [
        ("simple", simple, vec!["ok", "ok"]),
        ("ext", ext, vec!["ok", "ok", "ok", "ok"]),
    ] {
        let sc = trg_script(D_CODE, steps, Oracle::Committed);
        let got = play(&format!("sql3740-trgwarm-{name}-t"), &sc, true);
        let orc = play(&format!("sql3740-trgwarm-{name}-o"), &sc, false);
        let pairs = aligned_pairs(&sc, &got, &orc);
        for (i, (g, o)) in pairs.iter().enumerate() {
            assert_eq!(g, o, "{name}: step {i}");
        }
        assert_eq!(codes_of_pairs(&pairs), want, "{name}");
        assert_eq!(got.dumps, orc.dumps, "{name}");
        // 対照: 制約を残した世界では、同じ 2 回目の発火が `23505`。
        let ctl = trg_script(
            &[],
            match name {
                "simple" => vec![Sql(FIRE_WARM), Drop, Sql(FIRE_DUP2)],
                _ => vec![
                    Bind("a", stmt_v(FIRE_EXT, &["1", "w1"])),
                    Exec("a"),
                    Drop,
                    Bind("b", stmt_v(FIRE_EXT, &["2", "dup"])),
                    Exec("b"),
                ],
            },
            Oracle::Committed,
        );
        let c = play(&format!("sql3740-trgwarm-{name}-c"), &ctl, true);
        assert_eq!(
            code(c.steps.last().expect("steps")),
            "23505",
            "{name}: control"
        );
    }
}

/// 温めた後の `ROLLBACK TO`（DROP を戻す）と、ROLLBACK の後に別の書き込みを COMMIT して世代を進めた後の発火は、DROP を
/// 流さない世界と一致し、制約が復元している（`23505`）。DROP の間の発火は通る。
#[test]
fn warmed_trigger_body_after_rollback_to_and_rollback_matches_no_drop_world() {
    use Step::*;
    // ROLLBACK TO。
    let simple = vec![
        Sql(FIRE_WARM),
        Sql("SAVEPOINT sp"),
        Drop,
        Sql(FIRE_DUP2),
        Sql("ROLLBACK TO sp"),
        Sql("SAVEPOINT g"),
        Sql(FIRE_DUP3),
        Sql("ROLLBACK TO g"),
    ];
    let ext = vec![
        Bind("a", stmt_v(FIRE_EXT, &["1", "w1"])),
        Exec("a"),
        Sql("SAVEPOINT sp"),
        Drop,
        Bind("b", stmt_v(FIRE_EXT, &["2", "dup"])),
        Exec("b"),
        Sql("ROLLBACK TO sp"),
        Sql("SAVEPOINT g"),
        Bind("c", stmt_v(FIRE_EXT, &["3", "dup"])),
        Exec("c"),
        Sql("ROLLBACK TO g"),
    ];
    for (name, steps, from, want) in [
        (
            "simple",
            simple,
            4,
            vec!["ok", "ok", "ok", "ok", "ok", "23505", "ok"],
        ),
        (
            "ext",
            ext,
            6,
            vec![
                "ok", "ok", "ok", "ok", "ok", "ok", "ok", "ok", "23505", "ok",
            ],
        ),
    ] {
        let sc = trg_script(D_CODE, steps, Oracle::NoDrop);
        let got = play(&format!("sql3740-trgrb-{name}-t"), &sc, true);
        let orc = play(&format!("sql3740-trgrb-{name}-o"), &sc, false);
        let pairs = aligned_pairs(&sc, &got, &orc);
        assert_eq!(codes_of_pairs(&pairs), want, "{name}");
        for (i, (g, o)) in pairs.iter().enumerate().skip(from) {
            assert_eq!(g, o, "{name}: step {i} after the rollback");
        }
        assert_eq!(got.dumps, orc.dumps, "{name}");
    }
    // ROLLBACK した後に、別の書き込みを COMMIT して（世代を進めて）新しい Tx で発火する。
    let other = "INSERT INTO par (id, k) VALUES (9, 'w') USING OPERATION_ID 'other-w'";
    let simple = vec![
        Sql(FIRE_WARM),
        Drop,
        Sql(FIRE_DUP2),
        Sql("ROLLBACK"),
        Sql(other),
        Sql("BEGIN"),
        Sql(FIRE_DUP3),
        Sql("ROLLBACK"),
    ];
    let ext = vec![
        Bind("a", stmt_v(FIRE_EXT, &["1", "w1"])),
        Exec("a"),
        Drop,
        Bind("b", stmt_v(FIRE_EXT, &["2", "dup"])),
        Exec("b"),
        Sql("ROLLBACK"),
        Sql(other),
        Sql("BEGIN"),
        Bind("c", stmt_v(FIRE_EXT, &["3", "dup"])),
        Exec("c"),
        Sql("ROLLBACK"),
    ];
    for (name, steps, from, want) in [
        (
            "simple",
            simple,
            4,
            vec!["ok", "ok", "ok", "ok", "ok", "23505", "ok"],
        ),
        (
            "ext",
            ext,
            6,
            vec![
                "ok", "ok", "ok", "ok", "ok", "ok", "ok", "ok", "23505", "ok",
            ],
        ),
    ] {
        let sc = trg_script(D_CODE, steps, Oracle::NoDrop);
        let got = play(&format!("sql3740-trgrc-{name}-t"), &sc, true);
        let orc = play(&format!("sql3740-trgrc-{name}-o"), &sc, false);
        let pairs = aligned_pairs(&sc, &got, &orc);
        assert_eq!(codes_of_pairs(&pairs), want, "{name}: {pairs:?}");
        for (i, (g, o)) in pairs.iter().enumerate().skip(from) {
            assert_eq!(g, o, "{name}: step {i} after the commit");
        }
        assert_eq!(got.dumps, orc.dumps, "{name}");
    }
}

/// FK の親側の参照アクション（CASCADE）を DROP の前に 1 回走らせて（`ROLLBACK TO` で戻す）から DROP し、もう一度親を消す。
/// 子は消えない（DROP を先に確定させた世界と一致）。簡易・拡張の両方。
#[test]
fn warmed_foreign_key_action_follows_the_dropped_constraint() {
    use Step::*;
    let simple = vec![
        Sql("SAVEPOINT a"),
        Sql("DELETE FROM par WHERE id = 1"),
        Sql("SELECT id FROM t ORDER BY id"),
        Sql("ROLLBACK TO a"),
        Drop,
        Sql("DELETE FROM par WHERE id = 1"),
        Sql("SELECT id FROM t ORDER BY id"),
    ];
    let ext = vec![
        Sql("SAVEPOINT a"),
        Bind("w", stmt_v("DELETE FROM par WHERE id = $1", &["1"])),
        Exec("w"),
        Sql("SELECT id FROM t ORDER BY id"),
        Sql("ROLLBACK TO a"),
        Drop,
        Bind("d", stmt_v("DELETE FROM par WHERE id = $1", &["1"])),
        Exec("d"),
        Sql("SELECT id FROM t ORDER BY id"),
    ];
    for (name, steps, from, cascade_at, last_at) in
        [("simple", simple, 4, 2, 5), ("ext", ext, 5, 3, 7)]
    {
        let sc = trg_script(D_FK, steps, Oracle::Committed);
        let mut sc = sc;
        sc.setup_extra = &[];
        let got = play(&format!("sql3740-fkwarm-{name}-t"), &sc, true);
        let orc = play(&format!("sql3740-fkwarm-{name}-o"), &sc, false);
        let pairs = aligned_pairs(&sc, &got, &orc);
        for (i, (g, o)) in pairs.iter().enumerate().skip(from) {
            assert_eq!(g, o, "{name}: step {i}");
        }
        // 温めた CASCADE は子を消し（Tx 側のみ。ROLLBACK TO で戻る）、DROP 後は子が残る。
        assert_eq!(
            compact(&pairs[cascade_at].0),
            "[[2]]",
            "{name}: warm-up cascades"
        );
        assert_eq!(
            compact(&pairs[last_at].0),
            "[[1],[2]]",
            "{name}: no cascade after the drop"
        );
        assert_eq!(got.dumps, orc.dumps, "{name}");
    }
}

/// SQL 関数・PL/pgSQL 関数の呼び出し。DROP の前に温め、DROP と重複行の書き込みの後に呼ぶ。DDL を積んだ Tx のルーチン呼び出しは
/// 固定文言で拒否される（`0A000`。DROP を先に確定させた世界は受理するので過剰な拒否で、古い定義の値は返らない）。
// tracked: #3533
#[test]
fn routine_calls_after_drop_constraint_are_gated_not_stale() {
    use Step::*;
    // 関数は作ったセッションだけで呼べる。同じセッションで（Tx の前に）作り、呼んで温めてから BEGIN する。
    let mut sc = Script::new(
        D_CODE,
        vec![
            Sql("CREATE FUNCTION f1() RETURNS BIGINT LANGUAGE sql AS $$ SELECT count(*) FROM t WHERE code = 'c1' $$"),
            Sql("CREATE FUNCTION f2() RETURNS BIGINT LANGUAGE plpgsql AS $$ DECLARE c BIGINT; BEGIN SELECT count(*) INTO c FROM t WHERE code = 'c1'; RETURN c; END $$"),
            Sql("SELECT f1()"),
            Sql("SELECT f2()"),
            Sql("BEGIN"),
            Drop,
            Sql("INSERT INTO t (id, code, n) VALUES (3, 'c1', 3)"),
            Sql("SAVEPOINT g1"),
            Sql("SELECT f1()"),
            Sql("ROLLBACK TO g1"),
            Sql("SAVEPOINT g2"),
            Sql("SELECT f2()"),
            Sql("ROLLBACK TO g2"),
        ],
    );
    sc.explicit_begin = true;
    let got = play("sql3740-routine-t", &sc, true);
    let orc = play("sql3740-routine-o", &sc, false);
    let pairs = aligned_pairs(&sc, &got, &orc);
    let gate: Obs = Err("0A000: not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet".to_string());
    // DROP の前（DDL の無い Tx）の呼び出しは温め: 重複前の 1 行。
    assert_eq!(compact(&pairs[2].0), "[[1]]");
    assert_eq!(compact(&pairs[3].0), "[[1]]");
    // DROP と重複行の書き込みの後: DDL を積んだ Tx のルーチン呼び出しは固定文言の拒否（古い定義の値は返らない）。
    // DROP を先に確定させた世界は、外れた制約の下で重複を含む 2 を返す。
    assert_eq!(pairs[7].0, gate, "SQL function");
    assert_eq!(pairs[10].0, gate, "PL/pgSQL function");
    assert_eq!(compact(&pairs[7].1), "[[2]]");
    assert_eq!(compact(&pairs[10].1), "[[2]]");
}

// ---- 依存するビュー・matview と GROUP BY の主キー依存 ----

/// `DROP CONSTRAINT` の依存判定は、DDL の無い Tx・DDL を積んだ Tx・autocommit で同じ応答（SQLSTATE・文言）になる。
/// 依存するビュー・matview があっても拒否されない。外した後のビュー・matview の読み取りは、DDL を積んだ Tx では固定文言の
/// `0A000`（受け皿 #3533。DROP を先に確定させた世界は 2 行を返すので過剰な拒否で、古い行は返らない）で、存在しない名前は
/// DROP を先に確定させた世界と同じ `42P01`。
// tracked: #3533
#[test]
fn drop_constraint_with_dependent_views_matches_autocommit() {
    const VIEW: &str = "CREATE VIEW vw AS SELECT id, count(*) AS c FROM t GROUP BY id";
    const MV: &str = "CREATE MATERIALIZED VIEW mv AS SELECT id, count(*) AS c FROM t GROUP BY id";
    let worlds: [(&str, &[&str]); 3] =
        [("view", &[VIEW]), ("matview", &[MV]), ("both", &[VIEW, MV])];
    let mut table = Vec::new();
    for (name, extras) in worlds {
        for drop in [
            "ALTER TABLE t DROP CONSTRAINT t_pkey",
            "ALTER TABLE t DROP CONSTRAINT t_code",
        ] {
            let mk = |tag: &str| {
                let (core, g) = seeded(&format!("sql3740-viewdep-{name}-{tag}"));
                for e in extras {
                    auto(&core, "alice", e);
                }
                (core, g)
            };
            let (c1, _g1) = mk("auto");
            let auto_obs = dump(&c1, "alice", drop);
            let (c2, _g2) = mk("plain");
            let (mut s, mut t) = begin_as(&c2, "alice");
            let plain = render(tx_as(&c2, "alice", &mut s, &mut t, drop));
            tx_ok(&c2, "alice", &mut s, &mut t, "ROLLBACK");
            let (c3, _g3) = mk("ddl");
            let (mut s, mut t) = begin_as(&c3, "alice");
            tx_ok(&c3, "alice", &mut s, &mut t, "CREATE TABLE zz (x INTEGER)");
            let ddl = render(tx_as(&c3, "alice", &mut s, &mut t, drop));
            assert_eq!(plain, auto_obs, "{name}: {drop}: plain tx");
            assert_eq!(ddl, auto_obs, "{name}: {drop}: DDL-ed tx");
            // 依存するビュー・matview があっても、制約の DROP は拒否されない（制約へ依存するビューという概念が無い）。
            assert_eq!(code(&auto_obs), "ok", "{name}: {drop}");
            table.push(format!("{name}: {drop}: {}", short(&auto_obs)));
            if auto_obs.is_ok() {
                // 受理された DROP の後の読み取りは、DROP を先に確定させた世界と一致する。
                for read in [
                    "SELECT id, c FROM vw ORDER BY id",
                    "SELECT id, c FROM mv ORDER BY id",
                ] {
                    let want = dump(&c1, "alice", read);
                    tx_ok(&c3, "alice", &mut s, &mut t, "SAVEPOINT g");
                    let got = render(tx_as(&c3, "alice", &mut s, &mut t, read));
                    tx_ok(&c3, "alice", &mut s, &mut t, "ROLLBACK TO g");
                    let is_view = read.contains("vw");
                    let exists = if is_view {
                        name != "matview"
                    } else {
                        name != "view"
                    };
                    if exists {
                        // 存在するビュー・matview の読み取り: DDL を積んだ Tx は固定文言の拒否（ビュー展開は DROP の後は未結線）。
                        // DROP を先に確定させた世界は 2 行を返す。古い定義の行は返らない。
                        let text = if is_view {
                            "0A000: not supported inside an explicit transaction: reading a view after DDL inside a transaction block is not supported yet"
                        } else {
                            "0A000: not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet"
                        };
                        assert_eq!(got, Err(text.to_string()), "{name}: {drop}: {read}");
                        assert_eq!(compact(&want), "[[1,1],[2,1]]", "{name}: {drop}: {read}");
                    } else {
                        assert_eq!(got, want, "{name}: {drop}: {read}");
                        assert_eq!(code(&got), "42P01", "{name}: {drop}: {read}");
                    }
                    table.push(format!("{name}: {drop}: {read}"));
                }
            }
            tx_ok(&c3, "alice", &mut s, &mut t, "ROLLBACK");
        }
    }
    // 3 つの世界 × 2 つの DROP × （DROP の応答 ＋ 2 つの読み取り）。
    assert_eq!(table.len(), 18);
}

/// DDL を積んだ Tx で張った SAVEPOINT へ `ROLLBACK TO` すると版が進み、その前に Bind した portal は固定文言の拒否になる
/// （fail-closed）。DDL の開始前に張った SAVEPOINT へ戻した場合は portal をそのまま使える（`rollback_to_after_drop_...` が固定）。
/// 文言は DDL を積んだ Tx に共通の PORTAL_GATE か、別の固定文言かを実測する。
// intentional: docs/design/explicit-transaction.md
#[test]
fn portal_bound_before_a_savepoint_taken_after_ddl_is_rejected_after_rollback_to() {
    use Step::*;
    let dup = stmt_v(
        "INSERT INTO t (id, code, n) VALUES ($1, $2, $3)",
        &["3", "c1", "9"],
    );
    let mut sc = Script::new(
        D_CODE,
        vec![
            Bind("p", dup.clone()),
            Drop,
            Sql("SAVEPOINT s1"),
            Sql("ROLLBACK TO s1"),
            Exec("p"),
        ],
    );
    sc.oracle = Oracle::Committed;
    let got = play("sql3740-spafter-t", &sc, true);
    let pairs = aligned_pairs(&sc, &got, &got);
    let last = pairs.last().expect("steps").0.clone();
    assert_eq!(last, Err(PORTAL_GATE.to_string()), "{:?}", pairs);
}
