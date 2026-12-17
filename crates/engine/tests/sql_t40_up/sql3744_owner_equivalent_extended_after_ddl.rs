//! 運用者権限つきの束縛ロール（所有者相当。ACL を引かない主体）が DDL 済みの Tx で拡張クエリを流す経路の結合テスト
//! （SQL-80 のポインタ、Issue #3744。親 #3696。設計記録: `docs/design/explicit-transaction.md` の「#3744 の実装記録」）。
//!
//! 拡張クエリの各段は wire-server と同じ順で呼ぶ（Parse → Describe(S) → refresh → 同一性 → Bind → 同一性の再取得 →
//! Describe(P) → Execute 前の同一性・権限の再検査 → Execute。`sql3737_txn_update_delete_triggers::ext` は同一性・Describe(S)・
//! 再検査を呼ばないので使わない）。各ケースは「DDL を同じ Tx に積んだ世界」「同じ DDL を autocommit で先に確定させた世界の
//! DDL を積んでいない Tx（基準）」「DDL を積んだ Tx の簡易クエリ（対照）」を流し、結果・Tx の状態の一致と絶対値の両方を固定する。
//! 越境は alice・bob・carol の 3 テナントで確かめる。ACL の対象の拒否は #3533 の残件（Issue #3818。「#3818 の実装記録」）、COPY は #3723 の範囲。

use engine::core::EngineCore;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;

use crate::sql3737_common::rows_text;
use crate::sql3737_txn_update_delete_triggers::{
    auto, ctx, ddl_session, ddl_session_for, new_core, tx,
};

#[derive(Clone, Copy, Debug)]
enum Who {
    /// 運用者権限つきの束縛ロール `ra`（ID 1）。
    RoleDdl,
    /// 初期ロールの全権限＋運用者権限。
    BootstrapDdl,
}

const WHOS: [Who; 2] = [Who::RoleDdl, Who::BootstrapDdl];

fn principal(who: Who, tenant: &str) -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant(tenant));
    // ロール ID はカタログ全体で一意に採番される（`world`・`shared_world` が alice・bob・carol の順に `ra` を作る）。
    let id = match tenant {
        "bob" => 2,
        "carol" => 3,
        _ => 1,
    };
    s.bind_role_ids(id, id);
    s.allow_ddl();
    if matches!(who, Who::BootstrapDdl) {
        s.grant_bootstrap_all_privileges();
    }
    s
}

fn world(label: &str) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = new_core(label);
    let mut op = ddl_session();
    auto(&core, "alice", &mut op, "CREATE ROLE ra");
    (core, g)
}

/// 結果の簡約表示（成功は件数・行、失敗は `<SQLSTATE>: <文言>`）に Tx の状態を付ける。
fn show(r: &Result<SqlOutcome, SqlSurfaceError>, t: &SessionTransaction<'_>) -> String {
    let body = match r {
        Ok(SqlOutcome::Query(q)) => format!("ok SELECT {} [{}]", q.rows.len(), rows_text(q)),
        Ok(SqlOutcome::Update(o)) => format!("ok UPDATE {}", o.rows_affected),
        Ok(SqlOutcome::Delete(o)) => format!("ok DELETE {}", o.rows_affected),
        Ok(other) => {
            let d = format!("{other:?}");
            let name: String = d.chars().take_while(|c| c.is_alphanumeric()).collect();
            format!("ok {name}")
        }
        Err(e) => format!("{}: {e}", e.wire_code()),
    };
    format!("{body} [{:?}]", t.status())
}

/// 拡張クエリを wire-server と同じ順で流す（`rebinds` は同じ準備済み文への Bind・Execute の回数）。
pub(crate) fn wire_ext<'a>(
    core: &'a EngineCore,
    tenant: &str,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    sql: &str,
    rebinds: usize,
) -> Result<SqlOutcome, SqlSurfaceError> {
    let prepared =
        std::sync::Arc::new(core.parse_sql_prepared_with_declared_in_txn(s, t, sql, &[])?);
    core.describe_prepared_in_txn(s, t, &prepared)?;
    let mut last = None;
    for _ in 0..rebinds {
        let refreshed = core.refresh_prepared_in_txn(s, t, &prepared)?;
        let before = core.prepared_relation_identity_in_txn(s, t, &refreshed)?;
        let parsed = core.bind_refreshed_in_txn(s, t, &refreshed, &[])?;
        let after = core.prepared_relation_identity_in_txn(s, t, &refreshed)?;
        assert!(before == after, "identity moved during Bind");
        core.describe_parsed_in_txn(s, t, &parsed)?;
        core.check_prepared_relation_identity(s, t, &refreshed, &after)?;
        core.recheck_prepared_read_privileges_in_txn(s, t, &refreshed, &parsed)?;
        last = Some(core.execute_prepared_in_txn(&ctx(tenant), s, t, &refreshed, &parsed)?);
    }
    Ok(last.expect("rebinds >= 1"))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Path {
    Simple,
    Ext,
}

fn run_step<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    path: Path,
    sql: &str,
) -> String {
    let r = match path {
        Path::Simple => tx(core, "alice", s, t, sql),
        Path::Ext => wire_ext(core, "alice", s, t, sql, 1),
    };
    show(&r, t)
}

/// DDL を同じ Tx に積み、続く文を `path` で流す。最後に ROLLBACK する。
fn stacked(label: &str, who: Who, ddl: &[&str], path: Path, steps: &[&str]) -> Vec<String> {
    let (core, _g) = world(label);
    let mut s = principal(who, "alice");
    let mut t = core.new_session_transaction();
    let _ = tx(&core, "alice", &mut s, &mut t, "BEGIN");
    for q in ddl {
        let r = tx(&core, "alice", &mut s, &mut t, q);
        assert!(r.is_ok(), "ddl {q}: {}", show(&r, &t));
    }
    let out = steps
        .iter()
        .map(|q| run_step(&core, &mut s, &mut t, path, q))
        .collect();
    let _ = tx(&core, "alice", &mut s, &mut t, "ROLLBACK");
    out
}

/// 基準: 同じ DDL を autocommit で確定させた世界の、DDL を積んでいない Tx。
fn oracle(label: &str, who: Who, ddl: &[&str], path: Path, steps: &[&str]) -> Vec<String> {
    let (core, _g) = world(label);
    let mut maker = principal(who, "alice");
    for q in ddl {
        auto(&core, "alice", &mut maker, q);
    }
    let mut s = principal(who, "alice");
    let mut t = core.new_session_transaction();
    let _ = tx(&core, "alice", &mut s, &mut t, "BEGIN");
    let out = steps
        .iter()
        .map(|q| run_step(&core, &mut s, &mut t, path, q))
        .collect();
    let _ = tx(&core, "alice", &mut s, &mut t, "ROLLBACK");
    out
}

/// 3 つの世界の一致を確かめ、絶対値を固定する。
fn check(name: &str, ddl: &[&str], steps: &[&str], want: &[&str]) {
    for who in WHOS {
        let l = |k: &str| format!("sql3744-{name}-{who:?}-{k}");
        let base = oracle(&l("base"), who, ddl, Path::Ext, steps);
        let got = stacked(&l("ext"), who, ddl, Path::Ext, steps);
        let simple = stacked(&l("simple"), who, ddl, Path::Simple, steps);
        assert_eq!(base, want, "{name} {who:?} oracle");
        assert_eq!(got, want, "{name} {who:?} extended after DDL");
        assert_eq!(simple, want, "{name} {who:?} simple after DDL");
    }
}

const CT: &str = "CREATE TABLE tb (n INTEGER, m INTEGER)";
const INS: &str = "INSERT INTO tb (n, m) VALUES (1, 1) USING OPERATION_ID 'op-3744'";

/// 同じ Tx で作った表への 5 種の文（4 段を wire と同じ順で通る）。
#[test]
fn created_table_statements_match_the_oracle() {
    check(
        "dml",
        &[CT],
        &[
            INS,
            "UPDATE tb SET m = 2 WHERE n = 1",
            "SELECT n, m FROM tb",
            "DELETE FROM tb WHERE n = 1",
            "TRUNCATE tb",
        ],
        &[
            "ok Insert [InTransaction]",
            "ok UPDATE 1 [InTransaction]",
            "ok SELECT 1 [1,2] [InTransaction]",
            "ok DELETE 1 [InTransaction]",
            "ok Truncate [InTransaction]",
        ],
    );
}

/// 同じ Tx で追加した列への読み書き。
#[test]
fn added_column_statements_match_the_oracle() {
    check(
        "addcol",
        &[CT, "ALTER TABLE tb ADD COLUMN k INTEGER"],
        &[
            "INSERT INTO tb (n, m, k) VALUES (1, 1, 7) USING OPERATION_ID 'op-3744-k'",
            "SELECT k FROM tb",
        ],
        &[
            "ok Insert [InTransaction]",
            "ok SELECT 1 [7] [InTransaction]",
        ],
    );
}

/// DROP した表は基準と同じ `42P01`。
#[test]
fn dropped_table_is_undefined_like_the_oracle() {
    for who in WHOS {
        let l = |k: &str| format!("sql3744-drop-{who:?}-{k}");
        let ddl_all = [CT, "DROP TABLE tb"];
        let steps = ["SELECT n FROM tb"];
        let got = stacked(&l("ext"), who, &ddl_all, Path::Ext, &steps);
        let base = oracle(&l("base"), who, &ddl_all, Path::Ext, &steps);
        assert_eq!(got, base, "{who:?}");
        assert!(
            base[0].starts_with("42P01: undefined table"),
            "{who:?}: {}",
            base[0]
        );
    }
}

/// 同じ準備済み文への再 Bind・再 Execute も受理する。
#[test]
fn rebinding_the_same_prepared_statement_is_accepted() {
    for who in WHOS {
        let (core, _g) = world(&format!("sql3744-rebind-{who:?}"));
        let mut s = principal(who, "alice");
        let mut t = core.new_session_transaction();
        let _ = tx(&core, "alice", &mut s, &mut t, "BEGIN");
        tx(&core, "alice", &mut s, &mut t, CT).expect("ddl");
        let r = wire_ext(&core, "alice", &mut s, &mut t, "SELECT n FROM tb", 2);
        assert!(matches!(r, Ok(SqlOutcome::Query(_))), "{who:?}: {r:?}");
        let _ = tx(&core, "alice", &mut s, &mut t, "ROLLBACK");
    }
}

/// Bind の後に同じ Tx で DDL が入った portal は、従来どおり固定文言の `0A000`（Bind し直すと受理）。
// intentional: docs/design/explicit-transaction.md
// 意図的な差の記録は同ファイルの「#3822 の実装記録」。
#[test]
fn portal_bound_before_ddl_is_rejected_until_bound_again() {
    for who in WHOS {
        let (core, _g) = world(&format!("sql3744-stale-{who:?}"));
        let mut s = principal(who, "alice");
        let mut t = core.new_session_transaction();
        let _ = tx(&core, "alice", &mut s, &mut t, "BEGIN");
        tx(&core, "alice", &mut s, &mut t, CT).expect("ddl");
        let prepared = std::sync::Arc::new(
            core.parse_sql_prepared_with_declared_in_txn(&s, &t, "SELECT n FROM tb", &[])
                .expect("parse"),
        );
        let refreshed = core
            .refresh_prepared_in_txn(&s, &t, &prepared)
            .expect("refresh");
        let parsed = core
            .bind_refreshed_in_txn(&s, &t, &refreshed, &[])
            .expect("bind");
        tx(
            &core,
            "alice",
            &mut s,
            &mut t,
            "ALTER TABLE tb ADD COLUMN k INTEGER",
        )
        .expect("ddl2");
        // Bind し直せば同じ Tx で受理される。
        let again = wire_ext(&core, "alice", &mut s, &mut t, "SELECT n FROM tb", 1);
        assert!(again.is_ok(), "{who:?}: {again:?}");
        let e = core
            .execute_prepared_in_txn(&ctx("alice"), &mut s, &mut t, &refreshed, &parsed)
            .expect_err("stale portal");
        assert_eq!(e.wire_code(), "0A000", "{who:?}");
        assert!(e.to_string().contains("bind it again"), "{who:?}: {e}");
        // 失敗した Execute は Tx を `Failed` にする（wire と同じ。部分適用は残らない）。
        assert_eq!(format!("{:?}", t.status()), "Failed", "{who:?}");
        let _ = tx(&core, "alice", &mut s, &mut t, "ROLLBACK");
    }
}

/// Tx の外（別セッションの autocommit）で文を流した結果の簡約表示（成功は件数・行、失敗は `<SQLSTATE>: <文言>`）。
fn obs(core: &EngineCore, tenant: &str, sql: &str) -> String {
    let r = core.execute_sql_in_session(&ctx(tenant), &mut SessionState::default(), sql);
    match &r {
        Ok(SqlOutcome::Query(q)) => format!("ok SELECT {} [{}]", q.rows.len(), rows_text(q)),
        Ok(other) => format!("ok {other:?}"),
        Err(e) => format!("{}: {e}", e.wire_code()),
    }
}

/// alice・bob・carol がそれぞれ `ra`（ID 1）を持ち、共有の公開表 `other (n, m)` に同じキー `n = 1` の行を別の値で持つ世界。
/// bob は `n = 2`、carol は `n = 3` の行も持つ（他テナントの行が alice の文で動かないことを行全体で固定するため）。
fn shared_world(label: &str) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = world(label);
    for tenant in ["bob", "carol"] {
        let mut op = ddl_session_for(tenant);
        auto(&core, tenant, &mut op, "CREATE ROLE ra");
    }
    let mut a = ddl_session();
    auto(
        &core,
        "alice",
        &mut a,
        "CREATE TABLE other (n INTEGER, m INTEGER)",
    );
    for (tenant, n, m) in [
        ("alice", 1, 10),
        ("bob", 1, 20),
        ("bob", 2, 21),
        ("carol", 1, 30),
        ("carol", 3, 31),
    ] {
        let mut s = ddl_session_for(tenant);
        auto(
            &core,
            tenant,
            &mut s,
            &format!(
                "INSERT INTO other (n, m) VALUES ({n}, {m}) USING OPERATION_ID 'op-{tenant}-{n}'"
            ),
        );
    }
    (core, g)
}

const OTHER_ROWS: &str = "SELECT n, m FROM other ORDER BY n";

/// 越境（書き込み）: alice の拡張クエリ（と簡易クエリ）の UPDATE・DELETE・TRUNCATE が共有の公開表へ流れても、bob・carol の
/// 行は行全体で不変。同じキー `n = 1` の行を 3 人が持つ配置で、alice の SELECT は自分の行だけを返す。
#[test]
fn writes_never_touch_other_tenants_rows() {
    // (名前, 文, 文の結果, Tx 内の alice の見え方, COMMIT 後の alice の見え方)
    let cases = [
        (
            "update",
            "UPDATE other SET m = 99 WHERE n = 1",
            "ok UPDATE 1 [InTransaction]",
            "ok SELECT 1 [1,99] [InTransaction]",
            "ok SELECT 1 [1,99]",
        ),
        (
            "update-bobs-key",
            "UPDATE other SET m = 99 WHERE n = 2",
            "ok UPDATE 0 [InTransaction]",
            "ok SELECT 1 [1,10] [InTransaction]",
            "ok SELECT 1 [1,10]",
        ),
        (
            "delete",
            "DELETE FROM other WHERE n = 1",
            "ok DELETE 1 [InTransaction]",
            "ok SELECT 0 [] [InTransaction]",
            "ok SELECT 0 []",
        ),
        (
            "delete-carols-key",
            "DELETE FROM other WHERE n = 3",
            "ok DELETE 0 [InTransaction]",
            "ok SELECT 1 [1,10] [InTransaction]",
            "ok SELECT 1 [1,10]",
        ),
        (
            "truncate",
            "TRUNCATE other",
            "ok Truncate [InTransaction]",
            "ok SELECT 0 [] [InTransaction]",
            "ok SELECT 0 []",
        ),
    ];
    for who in WHOS {
        for path in [Path::Ext, Path::Simple] {
            for (name, sql, want_stmt, want_in_tx, want_after) in cases {
                let (core, _g) = shared_world(&format!("sql3744-write-{name}-{who:?}-{path:?}"));
                let mut s = principal(who, "alice");
                let mut t = core.new_session_transaction();
                let _ = tx(&core, "alice", &mut s, &mut t, "BEGIN");
                tx(&core, "alice", &mut s, &mut t, CT).expect("ddl");
                let case = format!("{name} {who:?} {path:?}");
                // 同じキーを 3 人が持つ。alice の SELECT は自分の行だけ。
                assert_eq!(
                    run_step(&core, &mut s, &mut t, path, OTHER_ROWS),
                    "ok SELECT 1 [1,10] [InTransaction]",
                    "{case}"
                );
                assert_eq!(
                    run_step(&core, &mut s, &mut t, path, sql),
                    want_stmt,
                    "{case}"
                );
                assert_eq!(
                    run_step(&core, &mut s, &mut t, path, OTHER_ROWS),
                    want_in_tx,
                    "{case}"
                );
                tx(&core, "alice", &mut s, &mut t, "COMMIT").expect("commit");
                assert_eq!(obs(&core, "alice", OTHER_ROWS), want_after, "{case}");
                // bob・carol の行は行全体で不変。
                assert_eq!(
                    obs(&core, "bob", OTHER_ROWS),
                    "ok SELECT 2 [1,20;2,21]",
                    "{case}"
                );
                assert_eq!(
                    obs(&core, "carol", OTHER_ROWS),
                    "ok SELECT 2 [1,30;3,31]",
                    "{case}"
                );
            }
        }
    }
}

/// 越境（SCHEMA の同名の表）: alice と bob が同名の SCHEMA・表 `sc.x` を別の値で持ち、carol は持たない。DDL 済みの Tx の
/// 拡張クエリは、各人が自分の `sc.x` だけを読み、carol の `sc.x` は誰も持たない世界と同じ SQLSTATE・文言になる。
#[test]
fn same_named_schema_tables_resolve_per_tenant() {
    let (core, _g) = shared_world("sql3744-same-schema");
    for (tenant, v) in [("alice", 1), ("bob", 2)] {
        let mut s = ddl_session_for(tenant);
        auto(&core, tenant, &mut s, "CREATE SCHEMA sc");
        auto(&core, tenant, &mut s, "CREATE TABLE sc.x (n INTEGER)");
        auto(
            &core,
            tenant,
            &mut s,
            &format!("INSERT INTO sc.x (n) VALUES ({v}) USING OPERATION_ID 'op-sc-{tenant}'"),
        );
    }
    let mut seen = Vec::new();
    for tenant in ["alice", "bob", "carol"] {
        let mut s = principal(Who::RoleDdl, tenant);
        let mut t = core.new_session_transaction();
        let _ = tx(&core, tenant, &mut s, &mut t, "BEGIN");
        // 表の名前は他テナントの DDL と衝突しないよう、テナントごとに作る（共有の公開表）。
        tx(
            &core,
            tenant,
            &mut s,
            &mut t,
            &format!("CREATE TABLE tb_{tenant} (n INTEGER)"),
        )
        .expect("ddl");
        seen.push(
            match wire_ext(&core, tenant, &mut s, &mut t, "SELECT n FROM sc.x", 1) {
                Ok(SqlOutcome::Query(q)) => {
                    format!("ok SELECT {} [{}]", q.rows.len(), rows_text(&q))
                }
                Ok(other) => panic!("{tenant}: {other:?}"),
                Err(e) => format!("{}: {e}", e.wire_code()),
            },
        );
        let _ = tx(&core, tenant, &mut s, &mut t, "ROLLBACK");
    }
    let nobody = nobody_schema_error("sql3744-same-schema-nobody", "SELECT n FROM sc.x");
    assert_eq!(seen[0], "ok SELECT 1 [1]");
    assert_eq!(seen[1], "ok SELECT 1 [2]");
    assert_eq!(seen[2], nobody);
    assert_eq!(nobody, "3F000: schema does not exist: sc");
}

/// 誰も持たない世界で、DDL 済みの Tx の拡張クエリが `bs.t` を指したときの `<SQLSTATE>: <文言>`。
fn nobody_schema_error(label: &str, sql: &str) -> String {
    let (core, _g) = shared_world(label);
    let mut s = principal(Who::RoleDdl, "alice");
    let mut t = core.new_session_transaction();
    let _ = tx(&core, "alice", &mut s, &mut t, "BEGIN");
    tx(&core, "alice", &mut s, &mut t, CT).expect("ddl");
    match wire_ext(&core, "alice", &mut s, &mut t, sql, 1) {
        Ok(o) => panic!("nobody world must reject: {o:?}"),
        Err(e) => format!("{}: {e}", e.wire_code()),
    }
}

/// 越境（他テナントの SCHEMA を指す文）: bob・carol が `bs.t` を持つ世界の alice の応答は、誰も持たない世界と完全一致する
/// （SQLSTATE・`to_string()` の文言）。値も 1 つに固定する。簡易クエリ・基準（DDL を先に確定させた世界）とも一致する。
#[test]
fn other_tenants_schema_response_equals_the_nobody_world() {
    let nobody = nobody_schema_error("sql3744-nobody-a", "SELECT n FROM bs.t");
    assert_eq!(nobody, "3F000: schema does not exist: bs");
    for who in WHOS {
        let (core, _g) = shared_world(&format!("sql3744-bs-{who:?}"));
        for tenant in ["bob", "carol"] {
            let mut s = ddl_session_for(tenant);
            auto(&core, tenant, &mut s, "CREATE SCHEMA bs");
            auto(&core, tenant, &mut s, "CREATE TABLE bs.t (n INTEGER)");
            auto(
                &core,
                tenant,
                &mut s,
                &format!("INSERT INTO bs.t (n) VALUES (9) USING OPERATION_ID 'op-bs-{tenant}'"),
            );
        }
        let mut s = principal(who, "alice");
        let mut t = core.new_session_transaction();
        let _ = tx(&core, "alice", &mut s, &mut t, "BEGIN");
        tx(&core, "alice", &mut s, &mut t, CT).expect("ddl");
        let ext = match wire_ext(&core, "alice", &mut s, &mut t, "SELECT n FROM bs.t", 1) {
            Ok(o) => panic!("{who:?}: {o:?}"),
            Err(e) => format!("{}: {e}", e.wire_code()),
        };
        assert_eq!(ext, nobody, "{who:?}");
        let _ = tx(&core, "alice", &mut s, &mut t, "ROLLBACK");
        // 基準: DDL を先に確定させた世界の、DDL を積んでいない Tx。
        let mut maker = principal(who, "alice");
        auto(&core, "alice", &mut maker, CT);
        let mut t = core.new_session_transaction();
        let _ = tx(&core, "alice", &mut s, &mut t, "BEGIN");
        let base = match wire_ext(&core, "alice", &mut s, &mut t, "SELECT n FROM bs.t", 1) {
            Ok(o) => panic!("{who:?}: {o:?}"),
            Err(e) => format!("{}: {e}", e.wire_code()),
        };
        assert_eq!(base, nobody, "{who:?} oracle");
        let _ = tx(&core, "alice", &mut s, &mut t, "ROLLBACK");
        // 簡易クエリ（DDL 済みの Tx）の対照。
        let mut t = core.new_session_transaction();
        let _ = tx(&core, "alice", &mut s, &mut t, "BEGIN");
        tx(
            &core,
            "alice",
            &mut s,
            &mut t,
            "CREATE TABLE tb2 (n INTEGER)",
        )
        .expect("ddl");
        let simple = match tx(&core, "alice", &mut s, &mut t, "SELECT n FROM bs.t") {
            Ok(o) => panic!("{who:?}: {o:?}"),
            Err(e) => format!("{}: {e}", e.wire_code()),
        };
        assert_eq!(simple, nobody, "{who:?} simple");
        let _ = tx(&core, "alice", &mut s, &mut t, "ROLLBACK");
    }
}

/// 未コミットの可視性: Tx で作った表・追加した列・挿入した行は、同じテナントの別セッションにも別テナントにも見えない。
/// COMMIT の後は同じテナントの別セッションに見え、他テナントには表の定義だけが見えて行は見えない（行はテナント分離のまま）。
#[test]
fn uncommitted_changes_are_invisible_until_commit() {
    for who in WHOS {
        for path in [Path::Ext, Path::Simple] {
            let (core, _g) = shared_world(&format!("sql3744-vis-{who:?}-{path:?}"));
            let mut s = principal(who, "alice");
            let mut t = core.new_session_transaction();
            let _ = tx(&core, "alice", &mut s, &mut t, "BEGIN");
            tx(&core, "alice", &mut s, &mut t, CT).expect("ddl");
            tx(
                &core,
                "alice",
                &mut s,
                &mut t,
                "ALTER TABLE other ADD COLUMN k INTEGER",
            )
            .expect("ddl2");
            let case = format!("{who:?} {path:?}");
            assert_eq!(
                run_step(&core, &mut s, &mut t, path, INS),
                "ok Insert [InTransaction]",
                "{case}"
            );
            assert_eq!(
                run_step(
                    &core,
                    &mut s,
                    &mut t,
                    path,
                    "UPDATE other SET k = 5 WHERE n = 1"
                ),
                "ok UPDATE 1 [InTransaction]",
                "{case}"
            );
            assert_eq!(
                run_step(&core, &mut s, &mut t, path, "SELECT n, m, k FROM other"),
                "ok SELECT 1 [1,10,5] [InTransaction]",
                "{case}"
            );
            // 未コミット: alice の別セッション・bob・carol のどれからも新しい表・列は見えず、既存の行は元のまま。
            for tenant in ["alice", "bob", "carol"] {
                assert_eq!(
                    obs(&core, tenant, "SELECT n FROM tb"),
                    "42P01: undefined table: tb",
                    "{case} {tenant}"
                );
                assert_eq!(
                    obs(&core, tenant, "SELECT k FROM other"),
                    "42703: column does not exist: k",
                    "{case} {tenant}"
                );
            }
            assert_eq!(
                obs(&core, "alice", OTHER_ROWS),
                "ok SELECT 1 [1,10]",
                "{case}"
            );
            assert_eq!(
                obs(&core, "bob", OTHER_ROWS),
                "ok SELECT 2 [1,20;2,21]",
                "{case}"
            );
            assert_eq!(
                obs(&core, "carol", OTHER_ROWS),
                "ok SELECT 2 [1,30;3,31]",
                "{case}"
            );
            tx(&core, "alice", &mut s, &mut t, "COMMIT").expect("commit");
            // COMMIT の後: alice の別セッションにだけ行が見える。
            assert_eq!(
                obs(&core, "alice", "SELECT n, m FROM tb"),
                "ok SELECT 1 [1,1]",
                "{case}"
            );
            assert_eq!(
                obs(&core, "alice", "SELECT k FROM other"),
                "ok SELECT 1 [5]",
                "{case}"
            );
            for (tenant, rows) in [
                ("bob", "ok SELECT 2 [NULL;NULL]"),
                ("carol", "ok SELECT 2 [NULL;NULL]"),
            ] {
                assert_eq!(
                    obs(&core, tenant, "SELECT n FROM tb"),
                    "ok SELECT 0 []",
                    "{case} {tenant}"
                );
                assert_eq!(
                    obs(&core, tenant, "SELECT k FROM other ORDER BY n"),
                    rows,
                    "{case} {tenant}"
                );
            }
        }
    }
}

/// 巻き戻し: COMMIT で残り、ROLLBACK・DDL の前の SAVEPOINT への `ROLLBACK TO` で消え、戻した後に積み直せる。
/// DDL の後の SAVEPOINT への `ROLLBACK TO` は、その後に積んだ変更（追加した列と行）だけを消す。
#[test]
fn commit_rollback_and_rollback_to_follow_the_oracle() {
    for who in WHOS {
        // COMMIT: Tx の後の autocommit で行が見える。
        let (core, _g) = world(&format!("sql3744-commit-{who:?}"));
        let mut s = principal(who, "alice");
        let mut t = core.new_session_transaction();
        let _ = tx(&core, "alice", &mut s, &mut t, "BEGIN");
        tx(&core, "alice", &mut s, &mut t, CT).expect("ddl");
        assert_eq!(
            run_step(&core, &mut s, &mut t, Path::Ext, INS),
            "ok Insert [InTransaction]"
        );
        tx(&core, "alice", &mut s, &mut t, "COMMIT").expect("commit");
        assert_eq!(
            obs(&core, "alice", "SELECT n FROM tb"),
            "ok SELECT 1 [1]",
            "{who:?}"
        );

        // ROLLBACK TO（DDL の前）: 表が消え、積み直した表へ拡張クエリが通る。最後の ROLLBACK で何も残らない。
        let (core, _g) = world(&format!("sql3744-rewind-{who:?}"));
        let mut s = principal(who, "alice");
        let mut t = core.new_session_transaction();
        let _ = tx(&core, "alice", &mut s, &mut t, "BEGIN");
        tx(&core, "alice", &mut s, &mut t, "SAVEPOINT sp").expect("sp");
        tx(&core, "alice", &mut s, &mut t, CT).expect("ddl");
        assert_eq!(
            run_step(&core, &mut s, &mut t, Path::Ext, INS),
            "ok Insert [InTransaction]"
        );
        tx(&core, "alice", &mut s, &mut t, "ROLLBACK TO sp").expect("rollback to");
        assert_eq!(
            run_step(&core, &mut s, &mut t, Path::Ext, "SELECT n FROM tb"),
            "42P01: undefined table: tb [InTransaction]",
            "{who:?}"
        );
        tx(&core, "alice", &mut s, &mut t, CT).expect("ddl again");
        assert_eq!(
            run_step(&core, &mut s, &mut t, Path::Ext, INS),
            "ok Insert [InTransaction]"
        );
        tx(&core, "alice", &mut s, &mut t, "ROLLBACK").expect("rollback");
        assert_eq!(
            obs(&core, "alice", "SELECT n FROM tb"),
            "42P01: undefined table: tb",
            "{who:?}"
        );

        // ROLLBACK TO（DDL の後の SAVEPOINT）: 表は残り、その後に追加した列と挿入した行だけが消える。
        let (core, _g) = world(&format!("sql3744-rewind-after-{who:?}"));
        let mut s = principal(who, "alice");
        let mut t = core.new_session_transaction();
        let _ = tx(&core, "alice", &mut s, &mut t, "BEGIN");
        tx(&core, "alice", &mut s, &mut t, CT).expect("ddl");
        tx(&core, "alice", &mut s, &mut t, "SAVEPOINT sp").expect("sp");
        tx(
            &core,
            "alice",
            &mut s,
            &mut t,
            "ALTER TABLE tb ADD COLUMN k INTEGER",
        )
        .expect("ddl2");
        assert_eq!(
            run_step(
                &core,
                &mut s,
                &mut t,
                Path::Ext,
                "INSERT INTO tb (n, m, k) VALUES (1, 1, 7) USING OPERATION_ID 'op-3744-k'"
            ),
            "ok Insert [InTransaction]"
        );
        assert_eq!(
            run_step(&core, &mut s, &mut t, Path::Ext, "SELECT k FROM tb"),
            "ok SELECT 1 [7] [InTransaction]"
        );
        tx(&core, "alice", &mut s, &mut t, "ROLLBACK TO sp").expect("rollback to");
        assert_eq!(
            run_step(&core, &mut s, &mut t, Path::Ext, "SELECT k FROM tb"),
            "42703: column does not exist: k [InTransaction]",
            "{who:?}"
        );
        assert_eq!(
            run_step(&core, &mut s, &mut t, Path::Ext, "SELECT n FROM tb"),
            "ok SELECT 0 [] [InTransaction]",
            "{who:?}"
        );
        assert_eq!(
            run_step(&core, &mut s, &mut t, Path::Ext, INS),
            "ok Insert [InTransaction]",
            "{who:?}"
        );
        // 戻した後の積み直し: 追加した列を作り直して、拡張クエリが新しい列へ通る。
        tx(
            &core,
            "alice",
            &mut s,
            &mut t,
            "ALTER TABLE tb ADD COLUMN k INTEGER",
        )
        .expect("ddl3");
        assert_eq!(
            run_step(&core, &mut s, &mut t, Path::Ext, "SELECT n, k FROM tb"),
            "ok SELECT 1 [1,NULL] [InTransaction]",
            "{who:?}"
        );
        tx(&core, "alice", &mut s, &mut t, "COMMIT").expect("commit");
        assert_eq!(
            obs(&core, "alice", "SELECT n, m, k FROM tb"),
            "ok SELECT 1 [1,1,NULL]",
            "{who:?}"
        );
    }
}

/// SCHEMA 配下の関係を作った Tx は、所有者相当の主体の拡張クエリも受理する（Issue #4033。簡易クエリと同じ範囲）。
#[test]
fn schema_relations_are_accepted_for_extended_queries() {
    for who in WHOS {
        let (core, _g) = world(&format!("sql3744-schema-{who:?}"));
        let mut maker = ddl_session();
        auto(&core, "alice", &mut maker, "CREATE SCHEMA sc");
        let mut s = principal(who, "alice");
        let mut t = core.new_session_transaction();
        let _ = tx(&core, "alice", &mut s, &mut t, "BEGIN");
        tx(
            &core,
            "alice",
            &mut s,
            &mut t,
            "CREATE TABLE sc.x (n INTEGER)",
        )
        .expect("table");
        wire_ext(&core, "alice", &mut s, &mut t, "SELECT n FROM sc.x", 1)
            .unwrap_or_else(|e| panic!("{who:?}: {e:?}"));
        let _ = tx(&core, "alice", &mut s, &mut t, "ROLLBACK");
    }
}

#[derive(Clone, Copy, Debug)]
enum Stage {
    Parse,
    DescribeStatement,
    Bind,
    DescribePortal,
    Execute,
}

const STAGES: [Stage; 5] = [
    Stage::Parse,
    Stage::DescribeStatement,
    Stage::Bind,
    Stage::DescribePortal,
    Stage::Execute,
];

/// 対象の表 `t` を指す、ACL の対象への拒否の形（SELECT・INSERT・UPDATE・COPY）。
fn acl_statements(t: &str) -> [String; 4] {
    [
        format!("SELECT n FROM {t}"),
        format!("INSERT INTO {t} (n) VALUES (1) USING OPERATION_ID 'op-acl-{t}'"),
        format!("UPDATE {t} SET n = 2 WHERE n = 1"),
        format!("COPY {t} (n) FROM STDIN"),
    ]
}

/// 所有者相当の `owner` で前の段を通し、`stage` の段だけ ACL の対象 `subject` で流して、その段の結果を `<SQLSTATE>|<文言>`
/// （成功なら `ok`）にする。ACL の対象は DDL 済みの Tx の Parse で拒否されるため、後段へは所有者の準備済み文で届かせる。
fn acl_stage<'a>(
    core: &'a EngineCore,
    owner: &mut SessionState,
    subject: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    sql: &str,
    stage: Stage,
) -> String {
    use std::sync::Arc;
    let fmt = |e: SqlSurfaceError| format!("{}|{e}", e.wire_code());
    if matches!(stage, Stage::Parse) {
        return match core.parse_sql_prepared_with_declared_in_txn(subject, t, sql, &[]) {
            Ok(_) => "ok".to_string(),
            Err(e) => fmt(e),
        };
    }
    let prepared = match core.parse_sql_prepared_with_declared_in_txn(owner, t, sql, &[]) {
        Ok(p) => Arc::new(p),
        Err(e) => return format!("owner parse: {}", fmt(e)),
    };
    if matches!(stage, Stage::DescribeStatement) {
        return match core.describe_prepared_in_txn(subject, t, &prepared) {
            Ok(_) => "ok".to_string(),
            Err(e) => fmt(e),
        };
    }
    if matches!(stage, Stage::Bind) {
        let r = core
            .refresh_prepared_in_txn(subject, t, &prepared)
            .and_then(|r| core.bind_refreshed_in_txn(subject, t, &r, &[]));
        return match r {
            Ok(_) => "ok".to_string(),
            Err(e) => fmt(e),
        };
    }
    let refreshed = core
        .refresh_prepared_in_txn(owner, t, &prepared)
        .expect("owner refresh");
    let parsed = match core.bind_refreshed_in_txn(owner, t, &refreshed, &[]) {
        Ok(p) => p,
        Err(e) => return format!("owner bind: {}", fmt(e)),
    };
    if matches!(stage, Stage::DescribePortal) {
        return match core.describe_parsed_in_txn(subject, t, &parsed) {
            Ok(_) => "ok".to_string(),
            Err(e) => fmt(e),
        };
    }
    match core.execute_prepared_in_txn(&ctx("alice"), subject, t, &refreshed, &parsed) {
        Ok(_) => "ok".to_string(),
        Err(e) => fmt(e),
    }
}

/// 対象の表の状態（ACL の対象 `rb` に付与済み・存在するが付与なし・存在しない）。
#[derive(Clone, Copy, Debug)]
enum Target {
    Granted,
    Ungranted,
    Absent,
}

fn acl_world(label: &str, target: Target) -> (EngineCore, crate::temp_db::CleanupGuard, String) {
    let (core, g) = world(label);
    let mut owner = principal(Who::RoleDdl, "alice");
    auto(&core, "alice", &mut owner, "CREATE ROLE rb");
    let name = match target {
        Target::Granted => {
            auto(&core, "alice", &mut owner, "CREATE TABLE tc (n INTEGER)");
            auto(
                &core,
                "alice",
                &mut owner,
                "GRANT SELECT, INSERT, UPDATE ON tc TO rb",
            );
            "tc"
        }
        Target::Ungranted => {
            auto(&core, "alice", &mut owner, "CREATE TABLE tc (n INTEGER)");
            "tc"
        }
        Target::Absent => "tc",
    };
    (core, g, name.to_string())
}

/// `acl_subject_stays_rejected_with_a_fixed_message` が文ごと・段ごとに集める、世界ごとの `to_string()` の記録。
type AclDump = Vec<(usize, Stage, Vec<(Target, String)>)>;

/// `acl_statements` の `COPY` の添字と、その Execute の段が DDL 済みの Tx で返す固定文言。
const COPY_STMT: usize = 3;
const COPY_EXECUTE_AFTER_DDL: &str = "0A000|not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet";

/// ACL の対象（束縛済みで所有者相当でない）の拡張クエリも、DDL 済みの Tx で基準（同じ DDL を確定させた世界の Tx）と同じ結果になる
/// （Issue #4343）。Parse・Describe(S)・Bind・Describe(P)・Execute の各段と SELECT・INSERT・UPDATE・COPY の形を表駆動で流し、
/// 対象が付与済み・付与なし（・Parse は存在しない）の世界の `to_string()` が基準と完全一致すること、固定文言の `0A000` に
/// ならないことを確かめる。
// intentional: docs/design/explicit-transaction.md
#[test]
fn acl_subject_matches_the_oracle_after_ddl() {
    let mut dump: AclDump = Vec::new();
    for (si, _) in acl_statements("tc").iter().enumerate() {
        for stage in STAGES {
            let mut seen: Vec<(Target, String)> = Vec::new();
            for target in [Target::Granted, Target::Ungranted, Target::Absent] {
                if !matches!(stage, Stage::Parse) && matches!(target, Target::Absent) {
                    continue;
                }
                let (core, _g, name) =
                    acl_world(&format!("sql3744-acl-{si}-{stage:?}-{target:?}"), target);
                let sql = acl_statements(&name)[si].clone();
                let mut owner = principal(Who::RoleDdl, "alice");
                let mut subject = SessionState::default();
                assert!(subject.bind_resolution_tenant("alice"));
                subject.bind_role_ids(2, 2);
                let mut t = core.new_session_transaction();
                let _ = tx(&core, "alice", &mut owner, &mut t, "BEGIN");
                tx(&core, "alice", &mut owner, &mut t, CT).expect("ddl");
                let r = acl_stage(&core, &mut owner, &mut subject, &mut t, &sql, stage);
                let _ = tx(&core, "alice", &mut owner, &mut t, "ROLLBACK");
                // 基準: 同じ DDL を確定させた世界の Tx（DDL を積まない）。
                let (core2, _g2, name2) = acl_world(
                    &format!("sql3744-acl-base-{si}-{stage:?}-{target:?}"),
                    target,
                );
                let sql2 = acl_statements(&name2)[si].clone();
                let mut owner2 = principal(Who::RoleDdl, "alice");
                let mut subject2 = SessionState::default();
                assert!(subject2.bind_resolution_tenant("alice"));
                subject2.bind_role_ids(2, 2);
                auto(&core2, "alice", &mut owner2, CT);
                let mut t2 = core2.new_session_transaction();
                let _ = tx(&core2, "alice", &mut owner2, &mut t2, "BEGIN");
                let base = acl_stage(&core2, &mut owner2, &mut subject2, &mut t2, &sql2, stage);
                let _ = tx(&core2, "alice", &mut owner2, &mut t2, "ROLLBACK");
                if si == COPY_STMT && matches!(stage, Stage::Execute) {
                    // `COPY` を通常の Execute の入口へ流す形は、DDL 済みの Tx では主体に依らない固定文言の `0A000` で閉じ
                    // （所有者相当も同じ）、基準では拡張クエリ未対応の `0A000`。どちらも閉じている。
                    assert_eq!(r, COPY_EXECUTE_AFTER_DDL, "{target:?}");
                } else {
                    assert_eq!(base, r, "stmt {si} {stage:?} {target:?} oracle");
                }
                seen.push((target, r));
            }
            dump.push((si, stage, seen));
        }
    }
    for (stmt, stage, seen) in &dump {
        for (t, got) in seen {
            let copy_execute = *stmt == COPY_STMT && matches!(stage, Stage::Execute);
            assert!(
                copy_execute || !got.starts_with("0A000"),
                "stmt {stmt} {stage:?} {t:?}: {got}"
            );
        }
        // 付与なし・存在しないは DDL を積まない Tx と同じ `42501`・`42P01`（Parse）。名前を含まない `42501` の文言は固定。
        if matches!(stage, Stage::Parse) {
            let want = [
                (Target::Granted, "ok"),
                (Target::Ungranted, "42501|permission denied for relation"),
                (Target::Absent, "42P01|undefined table: tc"),
            ];
            for ((t, got), (wt, w)) in seen.iter().zip(want) {
                assert_eq!(
                    (format!("{t:?}"), got.as_str()),
                    (format!("{wt:?}"), w),
                    "stmt {stmt} {stage:?}"
                );
            }
        }
    }
}
