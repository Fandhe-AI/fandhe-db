//! 運用者権限つきの束縛ロール（所有者相当。ACL を引かない主体）が DDL 済みの Tx で拡張クエリを流す経路の結合テスト
//! （SQL-80 のポインタ、Issue #3744。親 #3696。設計記録: `docs/design/explicit-transaction.md` の「#3744 の実装記録」）。
//!
//! 拡張クエリの各段は wire-server と同じ順で呼ぶ（Parse → Describe(S) → refresh → 同一性 → Bind → 同一性の再取得 →
//! Describe(P) → Execute 前の同一性・権限の再検査 → Execute。`sql3737_txn_update_delete_triggers::ext` は同一性・Describe(S)・
//! 再検査を呼ばないので使わない）。各ケースは「DDL を同じ Tx に積んだ世界」「同じ DDL を autocommit で先に確定させた世界の
//! DDL を積んでいない Tx（基準）」「DDL を積んだ Tx の簡易クエリ（対照）」を流し、結果・Tx の状態の一致と絶対値の両方を固定する。
//! 越境は alice・bob・carol の 3 テナントで確かめる。ACL の対象の受理は #3713、COPY は #3723 の範囲。

use engine::core::EngineCore;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;

use crate::sql3737_common::{probe_auto, rows_text};
use crate::sql3737_txn_update_delete_triggers::{auto, ctx, ddl_session, new_core, tx};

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
    s.bind_role_ids(1, 1);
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
fn wire_ext<'a>(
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
// tracked: #3697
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

/// 巻き戻し: COMMIT で残り、ROLLBACK・DDL の前の SAVEPOINT への `ROLLBACK TO` で消え、戻した後に積み直せる。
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
            probe_auto(&core, "alice", "SELECT n FROM tb"),
            "1",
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
        let gone = run_step(&core, &mut s, &mut t, Path::Ext, "SELECT n FROM tb");
        assert!(gone.starts_with("42P01"), "{who:?}: {gone}");
        tx(&core, "alice", &mut s, &mut t, CT).expect("ddl again");
        assert_eq!(
            run_step(&core, &mut s, &mut t, Path::Ext, INS),
            "ok Insert [InTransaction]"
        );
        tx(&core, "alice", &mut s, &mut t, "ROLLBACK").expect("rollback");
        let after = probe_auto(&core, "alice", "SELECT n FROM tb");
        assert!(after.starts_with("probe failed"), "{who:?}: {after}");
    }
}

/// 拒否が残る形（SCHEMA 配下の関係を作った Tx）は、所有者相当の主体の拡張クエリでも固定文言の `0A000`。
// tracked: #3700
#[test]
fn schema_relations_stay_rejected_for_extended_queries() {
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
        let e = wire_ext(&core, "alice", &mut s, &mut t, "SELECT n FROM sc.x", 1)
            .expect_err("schema relation after DDL");
        assert_eq!(e.wire_code(), "0A000", "{who:?}");
        let _ = tx(&core, "alice", &mut s, &mut t, "ROLLBACK");
    }
}

/// ACL の対象（束縛済みで所有者相当でない）は DDL 済みの Tx の拡張クエリが固定文言の `0A000`（受け皿 #3713）。
/// 文言に対象の名前を含まない。
// tracked: #3713
#[test]
fn acl_subject_stays_rejected_with_a_fixed_message() {
    let (core, _g) = world("sql3744-acl");
    let mut owner = principal(Who::RoleDdl, "alice");
    auto(&core, "alice", &mut owner, "CREATE ROLE rb");
    auto(&core, "alice", &mut owner, "CREATE TABLE tc (n INTEGER)");
    auto(&core, "alice", &mut owner, "GRANT SELECT ON tc TO rb");
    let mut subject = SessionState::default();
    assert!(subject.bind_resolution_tenant("alice"));
    subject.bind_role_ids(2, 2);
    let mut t = core.new_session_transaction();
    let _ = tx(&core, "alice", &mut owner, &mut t, "BEGIN");
    tx(&core, "alice", &mut owner, &mut t, CT).expect("ddl");
    let r = wire_ext(&core, "alice", &mut subject, &mut t, "SELECT n FROM tc", 1);
    let _ = tx(&core, "alice", &mut owner, &mut t, "ROLLBACK");
    let e = r.expect_err("ACL subject");
    assert_eq!(e.wire_code(), "0A000");
    assert!(!e.to_string().contains("tc"), "{e}");
}

/// 越境: alice の Tx 内の拡張クエリは bob・carol の行・SCHEMA の定義の有無で応答が変わらず（他テナントの SCHEMA を
/// 指す文は誰も持たない世界と同じ SQLSTATE・文言）、未コミットの表は他セッション・他テナントから見えず、COMMIT の後は
/// alice の別セッションにだけ見える。
#[test]
fn other_tenants_never_change_or_see_the_responses() {
    let mut seen = Vec::new();
    for others in [false, true] {
        let (core, _g) = world(&format!("sql3744-tenants-{others}"));
        let mut shared = ddl_session();
        auto(
            &core,
            "alice",
            &mut shared,
            "CREATE TABLE other (n INTEGER)",
        );
        if others {
            for (tenant, n) in [("bob", 9), ("carol", 8)] {
                let mut op = SessionState::default();
                op.allow_ddl();
                assert!(op.bind_resolution_tenant(tenant));
                auto(
                    &core,
                    tenant,
                    &mut op,
                    &format!("INSERT INTO other (n) VALUES ({n}) USING OPERATION_ID 'op-{tenant}'"),
                );
            }
            let mut bob = SessionState::default();
            bob.allow_ddl();
            assert!(bob.bind_resolution_tenant("bob"));
            auto(&core, "bob", &mut bob, "CREATE SCHEMA bs");
            auto(&core, "bob", &mut bob, "CREATE TABLE bs.t (n INTEGER)");
        }
        let mut s = principal(Who::RoleDdl, "alice");
        let mut t = core.new_session_transaction();
        let _ = tx(&core, "alice", &mut s, &mut t, "BEGIN");
        tx(&core, "alice", &mut s, &mut t, CT).expect("ddl");
        let a = run_step(&core, &mut s, &mut t, Path::Ext, INS);
        let b = run_step(&core, &mut s, &mut t, Path::Ext, "SELECT n FROM other");
        let c = run_step(&core, &mut s, &mut t, Path::Ext, "SELECT n FROM tb");
        let hidden = probe_auto(&core, "alice", "SELECT n FROM tb");
        let d = run_step(&core, &mut s, &mut t, Path::Ext, "SELECT n FROM bs.t");
        assert!(d.starts_with("3F000") || d.starts_with("42P01"), "{d}");
        if others {
            assert_eq!(probe_auto(&core, "bob", "SELECT n FROM other"), "9");
        }
        let _ = tx(&core, "alice", &mut s, &mut t, "ROLLBACK");
        seen.push(format!(
            "{a} / {b} / {c} / {d} / {}",
            hidden.starts_with("probe failed")
        ));
    }
    assert_eq!(seen[0], seen[1], "other tenants changed alice's responses");
    assert!(
        seen[0].starts_with(
            "ok Insert [InTransaction] / ok SELECT 0 [] [InTransaction] / ok SELECT 1 [1]"
        ),
        "{}",
        seen[0]
    );
    assert!(seen[0].ends_with("/ true"), "{}", seen[0]);
}
