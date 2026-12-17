//! ACL の照会が要る主体（束縛済みで運用者権限・初期ロールの全権限を持たない）が、DDL の種別ごとに DDL 済みの Tx へ
//! 到達できるかを実測して固定する結合テスト（SQL-80 のポインタ、Issue #3818。親 #3696。
//! 設計記録: `docs/design/explicit-transaction.md` の「#3818 の実装記録」）。
//!
//! 世界: 運用者が `ra`（ID 1）・`rb`（ID 2）を作り、運用者権限つきの `ra` が表 `tc` と `rb` への `SELECT, INSERT, UPDATE`
//! の付与、各 DDL の対象を確定させる。主体は `rb`（`allow_ddl` を呼ばない束縛ロール）。拡張クエリは wire-server と同じ順で流す。
//! 到達の可否は、権限ゲートの種別（運用者権限・所有者可・束縛ロール）で決まる。到達する種別でも、拡張クエリは
//! `schema_changed`（意図的な拒否）で閉じ、所有者相当の対照（`ra`）も同じ文言になる。権限の DDL の後の読み取りは Issue #4151 で受理する。
use engine::core::EngineCore;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;

use crate::sql3737_common::rows_text;
use crate::sql3737_txn_update_delete_triggers::{auto, ddl_session, new_core, tx};
use crate::sql3744_owner_equivalent_extended_after_ddl::wire_ext;

const FN_TRG: &str =
    "CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END $$";
const FN_NEW: &str = "CREATE FUNCTION fnew() RETURNS int LANGUAGE sql AS $$ SELECT 1 $$";

type Row = (&'static str, &'static [&'static str], &'static str);

const ROWS: &[Row] = &[
    ("create_table", &[], "CREATE TABLE tb (n INTEGER)"),
    (
        "create_table_as",
        &[],
        "CREATE TABLE tb AS SELECT n FROM tc",
    ),
    (
        "drop_table",
        &["CREATE TABLE td (n INTEGER)"],
        "DROP TABLE td",
    ),
    (
        "alter_table",
        &["CREATE TABLE td (n INTEGER)"],
        "ALTER TABLE td ADD COLUMN k INTEGER",
    ),
    (
        "enable_rls",
        &["CREATE TABLE td (n INTEGER)"],
        "ALTER TABLE td ENABLE ROW LEVEL SECURITY",
    ),
    ("create_view", &[], "CREATE VIEW tv AS SELECT n FROM tc"),
    (
        "create_matview",
        &[],
        "CREATE MATERIALIZED VIEW tm AS SELECT n FROM tc",
    ),
    (
        "refresh_matview",
        &["CREATE MATERIALIZED VIEW tm AS SELECT n FROM tc"],
        "REFRESH MATERIALIZED VIEW tm",
    ),
    (
        "drop_view",
        &["CREATE VIEW tv AS SELECT n FROM tc"],
        "DROP VIEW tv",
    ),
    (
        "drop_matview",
        &["CREATE MATERIALIZED VIEW tm AS SELECT n FROM tc"],
        "DROP MATERIALIZED VIEW tm",
    ),
    ("create_index", &[], "CREATE INDEX ti ON tc (n)"),
    (
        "drop_index",
        &["CREATE INDEX ti ON tc (n)"],
        "DROP INDEX ti",
    ),
    ("create_type", &[], "CREATE TYPE mood AS ENUM ('a', 'b')"),
    (
        "drop_type",
        &["CREATE TYPE mood AS ENUM ('a', 'b')"],
        "DROP TYPE mood",
    ),
    ("create_sequence", &[], "CREATE SEQUENCE sq"),
    ("drop_sequence", &["CREATE SEQUENCE sq"], "DROP SEQUENCE sq"),
    (
        "alter_sequence",
        &["CREATE SEQUENCE sq"],
        "ALTER SEQUENCE sq INCREMENT BY 2",
    ),
    (
        "create_trigger",
        &[
            "CREATE SCHEMA s",
            "CREATE TABLE s.t (id BIGINT PRIMARY KEY)",
            FN_TRG,
        ],
        "CREATE TRIGGER tg AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION trg()",
    ),
    (
        "drop_trigger",
        &[
            "CREATE SCHEMA s",
            "CREATE TABLE s.t (id BIGINT PRIMARY KEY)",
            FN_TRG,
            "CREATE TRIGGER tg AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION trg()",
        ],
        "DROP TRIGGER tg ON s.t",
    ),
    (
        "create_policy",
        &["CREATE TABLE td (n INTEGER)"],
        "CREATE POLICY p ON td FOR SELECT USING (n > 0)",
    ),
    (
        "alter_policy",
        &[
            "CREATE TABLE td (n INTEGER)",
            "CREATE POLICY p ON td FOR SELECT USING (n > 0)",
        ],
        "ALTER POLICY p ON td USING (n > 1)",
    ),
    (
        "drop_policy",
        &[
            "CREATE TABLE td (n INTEGER)",
            "CREATE POLICY p ON td FOR SELECT USING (n > 0)",
        ],
        "DROP POLICY p ON td",
    ),
    ("create_role", &[], "CREATE ROLE rc"),
    ("drop_role", &["CREATE ROLE rc"], "DROP ROLE rc"),
    ("alter_role", &[], "ALTER ROLE rb NOINHERIT"),
    ("create_schema", &[], "CREATE SCHEMA sn"),
    (
        "create_schema_elems",
        &[],
        "CREATE SCHEMA sn CREATE TABLE t (id BIGINT)",
    ),
    (
        "drop_schema_owned",
        &["CREATE SCHEMA so", "ALTER SCHEMA so OWNER TO rb"],
        "DROP SCHEMA so",
    ),
    (
        "drop_schema_foreign",
        &["CREATE SCHEMA so"],
        "DROP SCHEMA so",
    ),
    (
        "alter_schema_owned",
        &["CREATE SCHEMA so", "ALTER SCHEMA so OWNER TO rb"],
        "ALTER SCHEMA so RENAME TO so2",
    ),
    ("create_function", &[], FN_NEW),
    ("drop_function_foreign", &[FN_NEW], "DROP FUNCTION fnew"),
    (
        "owner_to_foreign",
        &["CREATE TABLE td (n INTEGER)"],
        "ALTER TABLE td OWNER TO rb",
    ),
    ("grant_object", &[], "GRANT SELECT ON tc TO rb"),
    (
        "grant_other",
        &["CREATE TABLE td (n INTEGER)"],
        "GRANT SELECT ON td TO rb",
    ),
    ("revoke_object", &[], "REVOKE SELECT ON tc FROM rb"),
    ("grant_role", &[], "GRANT ra TO rb"),
    (
        "default_privileges",
        &[],
        "ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO rb",
    ),
    (
        "grant_owned",
        &["CREATE TABLE td (n INTEGER)", "ALTER TABLE td OWNER TO rb"],
        "GRANT SELECT ON td TO ra",
    ),
    (
        "revoke_owned",
        &[
            "CREATE TABLE td (n INTEGER)",
            "GRANT SELECT ON td TO ra",
            "ALTER TABLE td OWNER TO rb",
        ],
        "REVOKE SELECT ON td FROM ra",
    ),
    (
        "owner_to_owned",
        &["CREATE TABLE td (n INTEGER)", "ALTER TABLE td OWNER TO rb"],
        "ALTER TABLE td OWNER TO ra",
    ),
    (
        "default_privileges_other",
        &[],
        "ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO ra",
    ),
    ("revoke_role", &[], "REVOKE ra FROM rb"),
    ("create_temp_table", &[], "CREATE TEMP TABLE tt (n INTEGER)"),
];

fn bound(id: u64, ddl: bool) -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant("alice"));
    s.bind_role_ids(id, id);
    if ddl {
        s.allow_ddl();
    }
    s
}

fn show(r: &Result<SqlOutcome, SqlSurfaceError>, t: &SessionTransaction<'_>) -> String {
    let body = match r {
        Ok(SqlOutcome::Query(q)) => format!("ok SELECT {} [{}]", q.rows.len(), rows_text(q)),
        Ok(other) => {
            let d = format!("{other:?}");
            let name: String = d.chars().take_while(|c| c.is_alphanumeric()).collect();
            format!("ok {name}")
        }
        Err(e) => format!("{}: {e}", e.wire_code()),
    };
    format!("{body} [{:?}]", t.status())
}

fn world(label: &str, setup: &[&str]) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, g) = new_core(label);
    let mut op = ddl_session();
    auto(&core, "alice", &mut op, "CREATE ROLE ra");
    auto(&core, "alice", &mut op, "CREATE ROLE rb");
    let mut ra = bound(1, true);
    for q in [
        "CREATE TABLE tc (n INTEGER)",
        "GRANT SELECT, INSERT, UPDATE ON tc TO rb",
    ] {
        auto(&core, "alice", &mut ra, q);
    }
    for q in setup {
        auto(&core, "alice", &mut ra, q);
    }
    (core, g)
}

const SELECT_TC: &str = "SELECT n FROM tc";
/// DDL を積まない Tx の拡張クエリ（基準）。付与済みの `rb` は行を返す（表は空）。
const BASE_EXT: &str = "ok SELECT 0 [] [InTransaction]";
const DENIED: &str = "42501: permission denied [Failed]";
const ABORTED: &str = "25P02: current transaction is aborted, commands ignored until end of transaction block [Failed]";

fn row(name: &str) -> (&'static [&'static str], &'static str) {
    let r = ROWS
        .iter()
        .find(|r| r.0 == name)
        .unwrap_or_else(|| panic!("unknown row {name}"));
    (r.1, r.2)
}

/// 主体 `rb` が `BEGIN` → `ddl`（簡易クエリ）を流した結果。成功なら続けて拡張クエリ・簡易クエリの結果も返す。
fn rb_after_ddl(label: &str, setup: &[&str], ddl: &str) -> (String, Option<(String, String)>) {
    let (core, _g) = world(label, setup);
    let mut rb = bound(2, false);
    let mut t = core.new_session_transaction();
    let _ = tx(&core, "alice", &mut rb, &mut t, "BEGIN");
    let r = tx(&core, "alice", &mut rb, &mut t, ddl);
    let ddl_shown = show(&r, &t);
    let after = r.is_ok().then(|| {
        // 拡張クエリが Execute の段で `Failed` にしても、簡易クエリの応答を同じ Tx の状態で見るため戻す。
        let _ = tx(&core, "alice", &mut rb, &mut t, "SAVEPOINT rb_after");
        let e = wire_ext(&core, "alice", &mut rb, &mut t, SELECT_TC, 1);
        let ext = show(&e, &t);
        if t.status() == engine::sql::transaction::TransactionStatus::Failed {
            let _ = tx(&core, "alice", &mut rb, &mut t, "ROLLBACK TO rb_after");
        }
        let s = tx(&core, "alice", &mut rb, &mut t, SELECT_TC);
        (ext, show(&s, &t))
    });
    let _ = tx(&core, "alice", &mut rb, &mut t, "ROLLBACK");
    (ddl_shown, after)
}

/// 所有者相当の対照 `ra` が同じ DDL を積んだ後の拡張クエリ（拒否が ACL の対象に固有でないことを示す）。
fn ra_ext_after_ddl(label: &str, setup: &[&str], ddl: &str) -> String {
    let (core, _g) = world(label, setup);
    let mut ra = bound(1, true);
    let mut t = core.new_session_transaction();
    let _ = tx(&core, "alice", &mut ra, &mut t, "BEGIN");
    tx(&core, "alice", &mut ra, &mut t, ddl).expect("owner-equivalent ddl");
    let e = wire_ext(&core, "alice", &mut ra, &mut t, SELECT_TC, 1);
    let out = show(&e, &t);
    let _ = tx(&core, "alice", &mut ra, &mut t, "ROLLBACK");
    out
}

/// 運用者権限（`ServerDdl`）を要る種別・所有者でない対象への種別は、ACL の対象には作成の段で `42501`（固定文言）になり、
/// DDL 済みの Tx に到達しない。失敗した Tx は続く文を `25P02` で拒否する。対象が有る世界と無い世界で文言が一致する種別は
/// `to_string()` の完全一致で固定する（権限ゲートはカタログを引く前に判定するため存在のオラクルにならない）。
/// 一致しない種別（名前解決が先に走る `GRANT`・`DROP SCHEMA` の所有者検査など）は下の別テストで絶対値を固定する。
#[test]
fn acl_subject_cannot_stack_server_privilege_ddl_kinds_in_a_transaction() {
    const NAMES: &[&str] = &[
        "create_table",
        "create_table_as",
        "drop_table",
        "alter_table",
        "enable_rls",
        "create_view",
        "create_matview",
        "refresh_matview",
        "drop_view",
        "drop_matview",
        "create_index",
        "drop_index",
        "create_type",
        "drop_type",
        "create_sequence",
        "drop_sequence",
        "alter_sequence",
        "create_trigger",
        "drop_trigger",
        "create_policy",
        "alter_policy",
        "drop_policy",
        "create_role",
        "drop_role",
        "alter_role",
        "create_schema",
        "create_schema_elems",
        "create_function",
        "drop_function_foreign",
        "owner_to_foreign",
        "owner_to_owned",
        "grant_role",
        "revoke_role",
    ];
    for name in NAMES {
        let (setup, ddl) = row(name);
        let (got, after) = rb_after_ddl(&format!("sql3818-denied-{name}"), setup, ddl);
        assert_eq!(got, DENIED, "{name}");
        assert!(after.is_none(), "{name}");
        // 失敗した Tx は続く文を `25P02` で拒否する。
        let (core, _g) = world(&format!("sql3818-aborted-{name}"), setup);
        let mut rb = bound(2, false);
        let mut t = core.new_session_transaction();
        let _ = tx(&core, "alice", &mut rb, &mut t, "BEGIN");
        let _ = tx(&core, "alice", &mut rb, &mut t, ddl);
        let r = tx(&core, "alice", &mut rb, &mut t, SELECT_TC);
        assert_eq!(show(&r, &t), ABORTED, "{name}");
        let _ = tx(&core, "alice", &mut rb, &mut t, "ROLLBACK");
        // 対象が無い世界（準備を置かない）でも同じ文言。
        if !setup.is_empty()
            && !matches!(
                *name,
                "create_trigger"
                    | "drop_trigger"
                    | "drop_function_foreign"
                    | "owner_to_foreign"
                    | "owner_to_owned"
            )
        {
            let (absent, _) = rb_after_ddl(&format!("sql3818-absent-{name}"), &[], ddl);
            assert_eq!(absent, got, "{name}: existence must not change the message");
        }
    }
}

/// 名前解決・所有者検査が権限ゲートの後に走る種別（所有者でない `DROP SCHEMA`・`GRANT` の対象が無い／有る）の絶対値。
/// ACL の対象は作成の段で `42501`（対象が有るが所有者でない）または対象の解決の失敗になる。いずれも同一テナント内の
/// 名前解決の結果で、他テナントの情報を含まない（PG17 と同じ区別）。DDL 済みの Tx には到達しない。
#[test]
fn acl_subject_name_resolution_after_the_gate_stays_in_tenant() {
    let (setup, ddl) = row("drop_schema_foreign");
    let (present, after) = rb_after_ddl("sql3818-ds-present", setup, ddl);
    assert_eq!(present, DENIED);
    assert!(after.is_none());
    let (absent, after) = rb_after_ddl("sql3818-ds-absent", &[], ddl);
    assert_eq!(absent, "3F000: schema does not exist: so [Failed]");
    assert!(after.is_none());
    let (setup, ddl) = row("grant_other");
    let (present, _) = rb_after_ddl("sql3818-gr-present", setup, ddl);
    assert_eq!(present, DENIED);
    let (absent, _) = rb_after_ddl("sql3818-gr-absent", &[], ddl);
    assert_eq!(absent, "42P01: undefined table: td [Failed]");
    // 対象の関数が無い `DROP FUNCTION` は `42883`（所有者でない関数が有る場合は `42501`）。
    let (setup, ddl) = row("drop_function_foreign");
    let (present, _) = rb_after_ddl("sql3818-fn-present", setup, ddl);
    assert_eq!(present, DENIED);
    let (absent, _) = rb_after_ddl("sql3818-fn-absent", &[], ddl);
    assert_eq!(
        absent,
        "42883: undefined function: function does not exist [Failed]"
    );
    // `ALTER TABLE ... OWNER TO` は対象の表の解決が先に走る（所有者でない表が有れば `42501`、無ければ `42P01`）。
    for name in ["owner_to_foreign", "owner_to_owned"] {
        let (setup, ddl) = row(name);
        let (present, _) = rb_after_ddl(&format!("sql3818-ot-present-{name}"), setup, ddl);
        assert_eq!(present, DENIED, "{name}");
        let (absent, _) = rb_after_ddl(&format!("sql3818-ot-absent-{name}"), &[], ddl);
        assert_eq!(absent, "42P01: undefined table: td [Failed]", "{name}");
    }
    // スキーマ修飾の対象を持つ `CREATE TRIGGER`・`DROP TRIGGER` も、対象のスキーマの解決が先に走る（PG17 と同じ区別）。
    for name in ["create_trigger", "drop_trigger"] {
        let (setup, ddl) = row(name);
        let (present, _) = rb_after_ddl(&format!("sql3818-tg-present-{name}"), setup, ddl);
        assert_eq!(present, DENIED, "{name}");
        let (absent, _) = rb_after_ddl(&format!("sql3818-tg-absent-{name}"), &[], ddl);
        assert_eq!(absent, "3F000: schema does not exist: s [Failed]", "{name}");
    }
}

/// ゲートより前の許可リストで、主体を問わず拒否される種別。`rb` の結果は所有者相当の `ra` と同じ文言・Tx の状態になる
/// （拒否は ACL の対象に固有でない）。
#[test]
fn ddl_kinds_rejected_before_the_gate_do_not_depend_on_the_principal() {
    let name = "create_temp_table";
    let (setup, ddl) = row(name);
    let (rb_got, after) = rb_after_ddl(&format!("sql3818-pre-rb-{name}"), setup, ddl);
    assert!(after.is_none(), "{name}");
    let (core, _g) = world(&format!("sql3818-pre-ra-{name}"), setup);
    let mut ra = bound(1, true);
    let mut t = core.new_session_transaction();
    let _ = tx(&core, "alice", &mut ra, &mut t, "BEGIN");
    let r = tx(&core, "alice", &mut ra, &mut t, ddl);
    assert!(r.is_err(), "{name}");
    assert_eq!(rb_got, show(&r, &t), "{name}");
    assert!(rb_got.ends_with("[Failed]"), "{name}: {rb_got}");
}

/// 結果が変わらない成功（権限の変更が起きない `GRANT`・`REVOKE`）は印を巻き戻すため、DDL 済みの Tx にならず、
/// 拡張クエリは基準と同じく受理される。
#[test]
fn acl_subject_noop_privilege_ddl_keeps_extended_statements_accepted() {
    for name in ["grant_object", "revoke_object", "revoke_owned"] {
        let (setup, ddl) = row(name);
        let (got, after) = rb_after_ddl(&format!("sql3818-noop-{name}"), setup, ddl);
        assert_eq!(got, "ok GrantRevoke [InTransaction]", "{name}");
        let (ext, simple) = after.expect("ddl succeeded");
        assert_eq!(ext, BASE_EXT, "{name}");
        assert_eq!(simple, BASE_EXT, "{name}");
    }
}

/// 失敗した DDL を `SAVEPOINT` まで取り消せば印も戻り、拡張クエリは基準と同じく受理される（変更は残らない）。
#[test]
fn acl_subject_failed_ddl_rolled_back_to_a_savepoint_keeps_extended_statements_accepted() {
    let (setup, ddl) = row("drop_schema_foreign");
    let (core, _g) = world("sql3818-savepoint", setup);
    let mut rb = bound(2, false);
    let mut t = core.new_session_transaction();
    let _ = tx(&core, "alice", &mut rb, &mut t, "BEGIN");
    tx(&core, "alice", &mut rb, &mut t, "SAVEPOINT a").expect("savepoint");
    let r = tx(&core, "alice", &mut rb, &mut t, ddl);
    assert_eq!(show(&r, &t), DENIED);
    tx(&core, "alice", &mut rb, &mut t, "ROLLBACK TO a").expect("rollback to");
    let e = wire_ext(&core, "alice", &mut rb, &mut t, SELECT_TC, 1);
    assert_eq!(show(&e, &t), BASE_EXT);
    let _ = tx(&core, "alice", &mut rb, &mut t, "ROLLBACK");
}

const AFTER_SCHEMA_DDL_SIMPLE: &str = "0A000: not supported inside an explicit transaction: this statement is not supported after SCHEMA DDL inside a transaction block yet [Failed]";

/// 所有者なら通る種別（`DROP SCHEMA`・`ALTER SCHEMA ... RENAME`）は、ACL の対象でも DDL 済みの Tx に到達する。到達した後の
/// 拡張クエリは、主体に依らないゲートで固定文言の `0A000`（Execute の段で止まり Tx は `Failed`。Issue #4343。受け皿は #4338。根拠は設計記録）。
/// この Tx は `schema_changed` で閉じており、所有者相当の対照も同じ文言になる。付与の無い世界でも後段の判定は基準と同じ
/// （Parse の段の `42501`）。権限の変更（所有する表への `GRANT`・`ALTER DEFAULT PRIVILEGES`）は Issue #4151 で受理に変わった
/// （下の `acl_subject_reaches_privilege_ddl_and_reads_are_accepted`）。
// tracked: #4338
#[test]
fn acl_subject_reaches_ddl_through_owner_kinds_and_stays_rejected() {
    // (行, 拡張クエリの固定文言, 簡易クエリの固定文言, 所有者相当の対照の固定文言（状態を除く。無ければ対照を取らない）)
    let cases: [(&str, &str, &str, Option<&str>); 2] = [
        (
            "drop_schema_owned",
            AFTER_SCHEMA_DDL_SIMPLE,
            AFTER_SCHEMA_DDL_SIMPLE,
            Some(AFTER_SCHEMA_DDL_SIMPLE),
        ),
        (
            "alter_schema_owned",
            AFTER_SCHEMA_DDL_SIMPLE,
            AFTER_SCHEMA_DDL_SIMPLE,
            Some(AFTER_SCHEMA_DDL_SIMPLE),
        ),
    ];
    for (name, want_ext, want_simple, want_ra) in cases {
        let (setup, ddl) = row(name);
        let (got, after) = rb_after_ddl(&format!("sql3818-reach-{name}"), setup, ddl);
        assert!(got.starts_with("ok "), "{name}: {got}");
        assert!(got.ends_with("[InTransaction]"), "{name}: {got}");
        let (ext, simple) = after.expect("ddl succeeded");
        assert_eq!(ext, want_ext, "{name}");
        assert_eq!(simple, want_simple, "{name}");
        // 固定文言に対象の名前・テナント名を含まない。
        for banned in ["tc", "td", "so", "alice", "rb"] {
            assert!(
                !want_ext.contains(&format!(" {banned} ")),
                "{name}: {banned}"
            );
        }
        if let Some(want_ra) = want_ra {
            let ra = ra_ext_after_ddl(&format!("sql3818-reach-ra-{name}"), setup, ddl);
            // 所有者相当は拒否の段が Execute のため Tx が `Failed` になる。文言（状態を除く）の一致で比べる。
            let strip = |s: &str| {
                s.rsplit_once(" [")
                    .map_or(s.to_string(), |(m, _)| m.to_string())
            };
            assert_eq!(
                strip(&ra),
                strip(want_ra),
                "{name}: owner-equivalent control"
            );
        }
        // 付与の無い世界: Parse の段が ACL → 解決の順で `42501` になり、DDL を積まない Tx と一致する。
        let mut revoked: Vec<&str> = setup.to_vec();
        revoked.push("REVOKE SELECT ON tc FROM rb");
        let (_, after_revoked) =
            rb_after_ddl(&format!("sql3818-reach-nogrant-{name}"), &revoked, ddl);
        let (ext_revoked, _) = after_revoked.expect("ddl succeeded");
        assert_eq!(
            ext_revoked, "42501: permission denied for relation [InTransaction]",
            "{name}"
        );
    }
    // 基準: DDL を積まない Tx では、同じ拡張クエリが受理される。
    let (core, _g) = world("sql3818-reach-base", &[]);
    let mut rb = bound(2, false);
    let mut t = core.new_session_transaction();
    let _ = tx(&core, "alice", &mut rb, &mut t, "BEGIN");
    let e = wire_ext(&core, "alice", &mut rb, &mut t, SELECT_TC, 1);
    assert_eq!(show(&e, &t), BASE_EXT);
}

/// 束縛ロールで通る権限の変更（所有する表への実際に変わる `GRANT`・`ALTER DEFAULT PRIVILEGES`）は DDL 済みの Tx に到達し、
/// その後の読み取りは簡易クエリ・拡張クエリとも受理される（Issue #4151）。所有者相当の対照も同じ。付与の無い世界は
/// Parse の段の `42501` で、DDL を積まない Tx と一致する。
#[test]
fn acl_subject_reaches_privilege_ddl_and_reads_are_accepted() {
    for name in ["grant_owned", "default_privileges_other"] {
        let (setup, ddl) = row(name);
        let (got, after) = rb_after_ddl(&format!("sql3818-priv-{name}"), setup, ddl);
        assert!(got.starts_with("ok "), "{name}: {got}");
        assert!(got.ends_with("[InTransaction]"), "{name}: {got}");
        let (ext, simple) = after.expect("ddl succeeded");
        assert_eq!(ext, BASE_EXT, "{name}");
        assert_eq!(simple, BASE_EXT, "{name}");
        let ra = ra_ext_after_ddl(&format!("sql3818-priv-ra-{name}"), setup, ddl);
        assert_eq!(ra, BASE_EXT, "{name}: owner-equivalent control");
        let mut revoked: Vec<&str> = setup.to_vec();
        revoked.push("REVOKE SELECT ON tc FROM rb");
        let (_, after_revoked) =
            rb_after_ddl(&format!("sql3818-priv-nogrant-{name}"), &revoked, ddl);
        let (ext_revoked, _) = after_revoked.expect("ddl succeeded");
        assert_eq!(
            ext_revoked, "42501: permission denied for relation [InTransaction]",
            "{name}"
        );
    }
}
