//! DDL を積んだ Tx の `TRUNCATE` の越境（alice・bob・carol の 3 テナント）と、未コミットの変更の不可視性の結合テスト
//! （Issue #3738。SQL-80・TABLE-45・RLS のポインタ。設計記録: `docs/design/explicit-transaction.md` の「#3738 の実装記録」）。

use engine::core::EngineCore;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::TransactionStatus;
use engine::sql::SqlOutcome;

use crate::sql3737_common::{brief, probe_auto, probe_in_tx};
use crate::sql3737_txn_update_delete_triggers::{
    auto, ctx, ddl_session, ddl_session_for, ext, trigger, tx, tx_ok, PUBLIC_DDL, SETUP,
};
use crate::temp_db::CleanupGuard;

pub(crate) const PROBES: [&str; 6] = [
    "SELECT tg, op FROM audit ORDER BY tg",
    "SELECT id, v, w FROM s.t ORDER BY id",
    "SELECT id FROM s.chi ORDER BY id",
    "SELECT id FROM s.par ORDER BY id",
    "SELECT id, v FROM lg ORDER BY id",
    "SELECT id FROM bs.t ORDER BY id",
];

/// 失敗は `<SQLSTATE>|<to_string()>`、成功は簡約表示。
fn verdict(r: &Result<SqlOutcome, SqlSurfaceError>) -> String {
    match r {
        Ok(SqlOutcome::Truncate(_)) => "TRUNCATE".to_string(),
        Ok(_) => brief(r),
        Err(e) => format!("{}|{e}", e.wire_code()),
    }
}

fn tenant_world(label: &str, others: bool) -> (EngineCore, CleanupGuard) {
    let path = crate::temp_db::unique_db_path(label);
    let storage = engine::storage::Storage::open(&path).expect("open storage");
    storage
        .create_table(&engine::catalog::TableSchema::new(
            "lg",
            vec![engine::catalog::ColumnDef::new(
                "v",
                engine::catalog::ColumnType::Integer,
                true,
            )],
        ))
        .expect("legacy table");
    use engine::storage::Visibility::{Private, Public};
    let lg_rows: &[(&str, u64, engine::storage::Visibility, i32)] = if others {
        &[
            ("alice", 1, Public, 10),
            ("alice", 2, Private, 20),
            ("bob", 3, Private, 300),
            ("bob", 4, Public, 400),
            ("carol", 5, Private, 500),
            ("carol", 6, Public, 600),
        ]
    } else {
        &[("alice", 1, Public, 10), ("alice", 2, Private, 20)]
    };
    for (tenant, id, vis, v) in lg_rows {
        engine::tenant::insert_typed_row(
            &storage,
            "lg",
            &ctx(tenant),
            *id,
            *vis,
            &[engine::row_codec::Value::Integer(*v)],
            &engine::recovery::required_op_id::OperationId::parse(&format!("lg-{id}"))
                .expect("op id"),
        )
        .expect("insert legacy row");
    }
    let core = EngineCore::from_storage(storage, Box::new(engine::kernel::CpuScalarProvider));
    let mut a = ddl_session();
    for q in SETUP {
        auto(&core, "alice", &mut a, q);
    }
    for q in [
        trigger("tg_t", "AFTER TRUNCATE", "s.t", "STATEMENT", "recs"),
        trigger("tg_c", "AFTER TRUNCATE", "s.chi", "STATEMENT", "recs"),
        trigger("tg_pb", "BEFORE TRUNCATE", "s.par", "STATEMENT", "recs"),
    ] {
        auto(&core, "alice", &mut a, &q);
    }
    if others {
        for (tenant, rows) in [
            ("bob", [(1, 101, 11), (2, 102, 12)]),
            ("carol", [(1, 201, 21), (3, 203, 23)]),
        ] {
            let mut s = ddl_session_for(tenant);
            for q in SETUP
                .iter()
                .filter(|q| !q.starts_with("CREATE TABLE audit") && !q.starts_with("INSERT"))
            {
                auto(&core, tenant, &mut s, q);
            }
            for q in [
                trigger("tg_t", "AFTER TRUNCATE", "s.t", "STATEMENT", "recs"),
                trigger("tg_c", "AFTER TRUNCATE", "s.chi", "STATEMENT", "recs"),
                trigger("tg_pb", "BEFORE TRUNCATE", "s.par", "STATEMENT", "recs"),
            ] {
                auto(&core, tenant, &mut s, &q);
            }
            for (id, v, w) in rows {
                auto(
                    &core,
                    tenant,
                    &mut s,
                    &format!("INSERT INTO s.t (id, v, w) VALUES ({id}, {v}, {w}) USING OPERATION_ID '{tenant}-{id}'"),
                );
            }
            auto(
                &core,
                tenant,
                &mut s,
                &format!("INSERT INTO s.par (id) VALUES (1) USING OPERATION_ID '{tenant}-p1'"),
            );
            auto(
                &core,
                tenant,
                &mut s,
                &format!(
                    "INSERT INTO s.chi (id, pid) VALUES (7, 1) USING OPERATION_ID '{tenant}-c7'"
                ),
            );
            if tenant == "bob" {
                for q in [
                    "CREATE SCHEMA bs",
                    "CREATE TABLE bs.t (id BIGINT PRIMARY KEY)",
                    "CREATE TABLE s.bonly (id BIGINT PRIMARY KEY)",
                ] {
                    auto(&core, tenant, &mut s, q);
                }
                auto(
                    &core,
                    tenant,
                    &mut s,
                    "INSERT INTO bs.t (id) VALUES (9) USING OPERATION_ID 'bob-bs9'",
                );
            }
        }
    }
    (core, CleanupGuard(path))
}

/// alice の Tx（簡易・拡張）で `stmts` を流す。DDL（`PUBLIC_DDL`）を積み、`SAVEPOINT sp` の後に各文を流す（失敗した文の後は
/// `ROLLBACK TO sp` で復帰する）。返り値は各文の `応答 [Tx の状態]`。
fn alice_run<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    txn: &mut engine::sql::transaction::SessionTransaction<'a>,
    extended: bool,
    stmts: &[&str],
) -> Vec<String> {
    let mut out = Vec::new();
    for sql in stmts {
        let r = if extended {
            ext(core, "alice", s, txn, sql)
        } else {
            tx(core, "alice", s, txn, sql)
        };
        out.push(format!("{} [{:?}]", verdict(&r), txn.status()));
        if txn.status() == TransactionStatus::Failed {
            tx_ok(core, "alice", s, txn, "ROLLBACK TO sp");
        }
    }
    out
}

fn snapshot(core: &EngineCore, tenant: &str) -> Vec<String> {
    PROBES.iter().map(|q| probe_auto(core, tenant, q)).collect()
}

const BOB_BEFORE: [&str; 6] = [
    "",
    "1,101,11;2,102,12",
    "7",
    "1",
    "1,10;3,300;4,400;6,600",
    "9",
];
/// alice の `TRUNCATE` が alice 自身の公開行（lg の id 1）を消した後の bob・carol の見え方（自分の行は不変。他テナントの公開行
/// として見えていた alice の行が消えるだけ）。
const BOB_AFTER: [&str; 6] = ["", "1,101,11;2,102,12", "7", "1", "3,300;4,400;6,600", "9"];
const CAROL_AFTER_LG: &str = "4,400;5,500;6,600";
const CAROL_BEFORE: [&str; 6] = [
    "",
    "1,201,21;3,203,23",
    "7",
    "1",
    "1,10;4,400;5,500;6,600",
    "probe failed: 3F000: schema does not exist: bs",
];

/// B1(a)(c): alice の DDL 済みの Tx の `TRUNCATE`（`CASCADE`・複数表・従来方式の表を含む）は、bob・carol の行
/// （private・public、同じキー、SCHEMA の同名の表、従来方式の表の公開行）を消さず・書き換えず、bob・carol のトリガを発火させない。
/// bob・carol の行・定義の有無で alice の応答（タグ・Tx の状態・発火した監査行・行の残り）は変わらない。COMMIT の前後とも不変。
#[test]
fn truncate_after_ddl_never_touches_other_tenants_and_the_response_is_independent() {
    let mut observed: Vec<Vec<String>> = Vec::new();
    for others in [false, true] {
        for extended in [false, true] {
            let (core, _g) = tenant_world(&format!("sql3738-b1-{others}-{extended}"), others);
            if others {
                assert_eq!(snapshot(&core, "bob"), BOB_BEFORE);
                assert_eq!(snapshot(&core, "carol"), CAROL_BEFORE);
            }
            let mut a = ddl_session();
            let mut txn = core.new_session_transaction();
            tx_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
            for q in PUBLIC_DDL {
                tx_ok(&core, "alice", &mut a, &mut txn, q);
            }
            tx_ok(&core, "alice", &mut a, &mut txn, "SAVEPOINT sp");
            let mut seen = alice_run(
                &core,
                &mut a,
                &mut txn,
                extended,
                &["TRUNCATE s.par, s.t, lg CASCADE"],
            );
            // lg は他テナントの公開行の有無でだけ alice の見え方が変わるので、応答の比較から外して別に固定する。
            for q in &PROBES[..4] {
                seen.push(probe_in_tx(&core, &mut a, &mut txn, q));
            }
            let lg_in_tx = probe_in_tx(&core, &mut a, &mut txn, PROBES[4]);
            if others {
                assert_eq!(snapshot(&core, "bob"), BOB_BEFORE, "before COMMIT");
                assert_eq!(snapshot(&core, "carol"), CAROL_BEFORE, "before COMMIT");
                assert_eq!(lg_in_tx, "4,400;6,600");
            } else {
                assert_eq!(lg_in_tx, "");
            }
            tx_ok(&core, "alice", &mut a, &mut txn, "COMMIT");
            if others {
                assert_eq!(snapshot(&core, "bob"), BOB_AFTER, "after COMMIT");
                let mut carol_after = CAROL_BEFORE.map(String::from);
                carol_after[4] = CAROL_AFTER_LG.to_string();
                assert_eq!(snapshot(&core, "carol"), carol_after, "after COMMIT");
                assert_eq!(probe_auto(&core, "alice", PROBES[4]), "4,400;6,600");
            }
            for q in &PROBES[..4] {
                seen.push(probe_auto(&core, "alice", q));
            }
            observed.push(seen);
        }
    }
    for o in &observed[1..] {
        assert_eq!(o, &observed[0]);
    }
    assert_eq!(
        observed[0],
        [
            "TRUNCATE [InTransaction]",
            "tg_c,TRUNCATE;tg_pb,TRUNCATE;tg_t,TRUNCATE",
            "",
            "",
            "",
            "tg_c,TRUNCATE;tg_pb,TRUNCATE;tg_t,TRUNCATE",
            "",
            "",
            "",
        ]
    );
}

/// B1(b)(c): 他テナントの SCHEMA・表を指す `TRUNCATE`（単独・複数表の列挙・`CASCADE`）の SQLSTATE・文言は、誰も持たない世界と
/// 一致し、絶対値で固定する。失敗した文は Tx を `Failed` にし（簡易）、部分適用（先頭の自分の表の削除・発火）を残さない。
#[test]
fn truncate_naming_other_tenants_objects_matches_a_world_without_them() {
    let missing_schema = "3F000|schema does not exist: bs";
    let missing_table = "42P01|undefined table: s.bonly";
    let stmts = [
        "TRUNCATE bs.t",
        "TRUNCATE bs.t CASCADE",
        "TRUNCATE s.t, bs.t",
        "TRUNCATE s.par, bs.t CASCADE",
        "TRUNCATE s.bonly",
        "TRUNCATE s.t, s.bonly",
    ];
    let want = [
        missing_schema,
        missing_schema,
        missing_schema,
        missing_schema,
        missing_table,
        missing_table,
    ];
    // 基準: DDL を積まない Tx（簡易・拡張それぞれ）。DDL 済みの Tx は基準と、他テナントの有無の両方で一致する。
    let run = |others: bool, extended: bool, ddl: bool| -> Vec<String> {
        let (core, _g) = tenant_world(&format!("sql3738-b2-{others}-{extended}-{ddl}"), others);
        let mut a = ddl_session();
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
        if ddl {
            for q in PUBLIC_DDL {
                tx_ok(&core, "alice", &mut a, &mut txn, q);
            }
        }
        tx_ok(&core, "alice", &mut a, &mut txn, "SAVEPOINT sp");
        let seen = alice_run(&core, &mut a, &mut txn, extended, &stmts);
        // 部分適用なし: alice の行・監査は不変。
        assert_eq!(probe_in_tx(&core, &mut a, &mut txn, PROBES[0]), "");
        assert_eq!(
            probe_in_tx(&core, &mut a, &mut txn, PROBES[1]),
            "1,1,10;2,2,20;3,3,30"
        );
        tx_ok(&core, "alice", &mut a, &mut txn, "ROLLBACK");
        if others {
            assert_eq!(snapshot(&core, "bob"), BOB_BEFORE);
            assert_eq!(snapshot(&core, "carol"), CAROL_BEFORE);
        }
        seen
    };
    for extended in [false, true] {
        let nobody = run(false, extended, true);
        assert_eq!(run(true, extended, true), nobody, "ext={extended}: others");
        assert_eq!(run(true, extended, false), nobody, "ext={extended}: oracle");
        // 絶対値: 簡易クエリは Tx を `Failed` にして `ROLLBACK TO` で復帰し、拡張クエリは Parse の段の拒否で Tx の状態を変えない。
        let state = if extended { "InTransaction" } else { "Failed" };
        let want = want.map(|w| format!("{w} [{state}]"));
        assert_eq!(nobody, want, "ext={extended}");
    }
}

/// 別セッションの autocommit の観測（`audit.z` 列・`pubx` 表・`audit` の行・`s.t` の行）。失敗は `<SQLSTATE>` だけにする。
fn outsider(core: &EngineCore, tenant: &str) -> Vec<String> {
    [
        "SELECT z FROM audit",
        "SELECT k FROM pubx",
        PROBES[0],
        PROBES[1],
    ]
    .iter()
    .map(
        |q| match core.execute_sql_in_session(&ctx(tenant), &mut SessionState::default(), q) {
            Err(e) => e.wire_code().to_string(),
            Ok(_) => probe_auto(core, tenant, q),
        },
    )
    .collect()
}

/// 5: DDL 済みの Tx の未コミットの `TRUNCATE`（発火・行の削除）は、同じテナントの別セッションと別テナント（bob・carol）の
/// セッションから見えず、COMMIT の後にだけ alice の別セッションから見える（bob・carol は自分の行のまま）。ROLLBACK では
/// 何も現れない。
#[test]
fn uncommitted_truncate_is_visible_only_after_commit() {
    for commit in [true, false] {
        let (core, _g) = tenant_world(&format!("sql3738-vis-{commit}"), true);
        let alice_before = ["42703", "42P01", "", "1,1,10;2,2,20;3,3,30"];
        assert_eq!(outsider(&core, "alice"), alice_before);
        let mut a = ddl_session();
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut a, &mut txn, "BEGIN");
        for q in PUBLIC_DDL {
            tx_ok(&core, "alice", &mut a, &mut txn, q);
        }
        let r = tx(
            &core,
            "alice",
            &mut a,
            &mut txn,
            "TRUNCATE s.par, s.t CASCADE",
        );
        assert_eq!(verdict(&r), "TRUNCATE");
        // Tx の中では見える。
        assert_eq!(
            probe_in_tx(&core, &mut a, &mut txn, PROBES[0]),
            "tg_c,TRUNCATE;tg_pb,TRUNCATE;tg_t,TRUNCATE"
        );
        assert_eq!(probe_in_tx(&core, &mut a, &mut txn, PROBES[1]), "");
        // COMMIT の前: 同じテナントの別セッションにも別テナントにも見えない。
        assert_eq!(outsider(&core, "alice"), alice_before);
        assert_eq!(snapshot(&core, "bob"), BOB_BEFORE);
        assert_eq!(snapshot(&core, "carol"), CAROL_BEFORE);
        assert_eq!(
            outsider(&core, "bob"),
            ["42703", "42P01", "", "1,101,11;2,102,12"]
        );
        assert_eq!(
            outsider(&core, "carol"),
            ["42703", "42P01", "", "1,201,21;3,203,23"]
        );
        tx_ok(
            &core,
            "alice",
            &mut a,
            &mut txn,
            if commit { "COMMIT" } else { "ROLLBACK" },
        );
        if commit {
            assert_eq!(
                outsider(&core, "alice"),
                [
                    "NULL;NULL;NULL",
                    "",
                    "tg_c,TRUNCATE;tg_pb,TRUNCATE;tg_t,TRUNCATE",
                    ""
                ]
            );
            // この文は lg を含まないので、bob・carol の見え方は COMMIT の後も変わらない。
            assert_eq!(snapshot(&core, "bob"), BOB_BEFORE);
            assert_eq!(snapshot(&core, "carol"), CAROL_BEFORE);
            assert_eq!(outsider(&core, "bob"), ["", "", "", "1,101,11;2,102,12"]);
            assert_eq!(outsider(&core, "carol"), ["", "", "", "1,201,21;3,203,23"]);
        } else {
            assert_eq!(outsider(&core, "alice"), alice_before);
            assert_eq!(snapshot(&core, "bob"), BOB_BEFORE);
            assert_eq!(snapshot(&core, "carol"), CAROL_BEFORE);
        }
    }
}
