//! Tx 内の関数・トリガ・GRANT・ポリシーの DDL の 3 テナント越境（alice・bob・carol）を表駆動で固定する
//! （Issue #4120。SQL-80・SQL-40 のポインタ。設計記録: `docs/design/explicit-transaction.md`「#4120 の記録」）。
//!
//! 3 テナントは同名の SCHEMA `s`・表・関数・トリガ・ポリシー・ロール `ra`/`rb` と、`rb` への権限を持つ。bob だけが同名のトリガ `g`・
//! ポリシー `p`、carol だけが同名の関数 `s.fnew`、各テナントがテナント専用の SCHEMA・関数も持つ。各ケースは alice（所有者ロール）の
//! 明示 Tx（簡易・拡張の両入口）で文を流し、COMMIT と ROLLBACK のそれぞれで次を固定する。
//! (1) bob・carol の権限・トリガの発火・ポリシー・関数の断面が、alice が何もしなかった世界の断面（絶対値）と一致する。
//! (2) alice の各文の応答（タグ・文言・SQLSTATE・Tx の状態）と終了後の断面が、alice だけの世界と完全に一致する。

use engine::core::{EngineCore, UsersFileRoleBinding};
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;

use crate::sql3737_common::{brief, rows_text};
use crate::sql3746_common::{ctx, ext_execute, ext_parse, new_core, tx_as};
use crate::temp_db::CleanupGuard;

/// 文を流す入口。
#[derive(Clone, Copy, Debug)]
enum Entry {
    Simple,
    Ext,
}

/// 表駆動の 1 ケース。`stmts` は alice の 1 つの明示 Tx に順に積む文。
struct Case {
    name: &'static str,
    stmts: &'static [&'static str],
    /// 簡易クエリ・COMMIT の各文の応答（`brief` の表示と Tx の状態）と COMMIT の応答を ` | ` で並べた絶対値。
    want_commit: &'static str,
    /// 拡張クエリ・COMMIT の同じ形の絶対値。
    want_ext: &'static str,
}

const TBL: &str = "CREATE TABLE s.t2 (id BIGINT PRIMARY KEY)";
const ADDQ: &str = "ALTER TABLE s.t ADD COLUMN q INTEGER";
const TRG: &str = "FOR EACH ROW EXECUTE FUNCTION rec()";
const REC2: &str = "CREATE FUNCTION rec2() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, ow) VALUES (TG_NAME, 1); RETURN NEW; END $$";
const FNEW: &str =
    "CREATE FUNCTION s.fnew() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$";

const CASES: &[Case] = &[
    Case {
        name: "grant_table",
        stmts: &[TBL, "GRANT SELECT ON s.t TO rb"],
        want_commit: r##"CreateTable(CreateTableOutcome) [InTransaction] | GrantRevoke(GrantRevokeOutcome { is_revoke: false, is_role: false, warning: None }) [InTransaction] | COMMIT => Commit [Idle]"##,
        want_ext: r##"CreateTable(CreateTableOutcome) [InTransaction] | GrantRevoke(GrantRevokeOutcome { is_revoke: false, is_role: false, warning: None }) [InTransaction] | COMMIT => Commit [Idle]"##,
    },
    Case {
        name: "revoke_table",
        stmts: &[TBL, "REVOKE SELECT ON s.u FROM rb"],
        want_commit: r##"CreateTable(CreateTableOutcome) [InTransaction] | GrantRevoke(GrantRevokeOutcome { is_revoke: true, is_role: false, warning: None }) [InTransaction] | COMMIT => Commit [Idle]"##,
        want_ext: r##"CreateTable(CreateTableOutcome) [InTransaction] | GrantRevoke(GrantRevokeOutcome { is_revoke: true, is_role: false, warning: None }) [InTransaction] | COMMIT => Commit [Idle]"##,
    },
    Case {
        name: "grant_revoke_roundtrip",
        stmts: &[
            TBL,
            "GRANT SELECT ON s.t TO rb",
            "REVOKE SELECT ON s.t FROM rb",
        ],
        want_commit: r##"CreateTable(CreateTableOutcome) [InTransaction] | GrantRevoke(GrantRevokeOutcome { is_revoke: false, is_role: false, warning: None }) [InTransaction] | GrantRevoke(GrantRevokeOutcome { is_revoke: true, is_role: false, warning: None }) [InTransaction] | COMMIT => Commit [Idle]"##,
        want_ext: r##"CreateTable(CreateTableOutcome) [InTransaction] | GrantRevoke(GrantRevokeOutcome { is_revoke: false, is_role: false, warning: None }) [InTransaction] | GrantRevoke(GrantRevokeOutcome { is_revoke: true, is_role: false, warning: None }) [InTransaction] | COMMIT => Commit [Idle]"##,
    },
    Case {
        name: "grant_revoke_sequence",
        stmts: &[
            TBL,
            "GRANT USAGE ON SEQUENCE s.q TO rb",
            "REVOKE USAGE ON SEQUENCE s.q FROM rb",
            "GRANT USAGE ON SEQUENCE s.q TO rb",
        ],
        want_commit: r##"CreateTable(CreateTableOutcome) [InTransaction] | GrantRevoke(GrantRevokeOutcome { is_revoke: false, is_role: false, warning: None }) [InTransaction] | GrantRevoke(GrantRevokeOutcome { is_revoke: true, is_role: false, warning: None }) [InTransaction] | GrantRevoke(GrantRevokeOutcome { is_revoke: false, is_role: false, warning: None }) [InTransaction] | COMMIT => Commit [Idle]"##,
        want_ext: r##"CreateTable(CreateTableOutcome) [InTransaction] | GrantRevoke(GrantRevokeOutcome { is_revoke: false, is_role: false, warning: None }) [InTransaction] | GrantRevoke(GrantRevokeOutcome { is_revoke: true, is_role: false, warning: None }) [InTransaction] | GrantRevoke(GrantRevokeOutcome { is_revoke: false, is_role: false, warning: None }) [InTransaction] | COMMIT => Commit [Idle]"##,
    },
    Case {
        name: "create_trigger_same_name_as_bob",
        stmts: &[
            ADDQ,
            "CREATE TRIGGER g AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION rec()",
        ],
        want_commit: r##"AlterTable(AlterTableOutcome { table_name: "#1.t", action: AddColumn { column_name: "q" } }) [InTransaction] | CreateTrigger(CreateTriggerOutcome) [InTransaction] | COMMIT => Commit [Idle]"##,
        want_ext: r##"AlterTable(AlterTableOutcome { table_name: "#1.t", action: AddColumn { column_name: "q" } }) [InTransaction] | CreateTrigger(CreateTriggerOutcome) [InTransaction] | COMMIT => Commit [Idle]"##,
    },
    Case {
        name: "drop_trigger",
        stmts: &[TBL, "DROP TRIGGER ga ON s.t"],
        want_commit: r##"CreateTable(CreateTableOutcome) [InTransaction] | DropTrigger(DropTriggerOutcome { skipped: false }) [InTransaction] | COMMIT => Commit [Idle]"##,
        want_ext: r##"CreateTable(CreateTableOutcome) [InTransaction] | DropTrigger(DropTriggerOutcome { skipped: false }) [InTransaction] | COMMIT => Commit [Idle]"##,
    },
    Case {
        name: "trigger_update_of",
        stmts: &[
            ADDQ,
            "CREATE TRIGGER a_of AFTER UPDATE OF q ON s.t FOR EACH ROW EXECUTE FUNCTION rec()",
        ],
        want_commit: r##"AlterTable(AlterTableOutcome { table_name: "#1.t", action: AddColumn { column_name: "q" } }) [InTransaction] | CreateTrigger(CreateTriggerOutcome) [InTransaction] | COMMIT => Commit [Idle]"##,
        want_ext: r##"AlterTable(AlterTableOutcome { table_name: "#1.t", action: AddColumn { column_name: "q" } }) [InTransaction] | CreateTrigger(CreateTriggerOutcome) [InTransaction] | COMMIT => Commit [Idle]"##,
    },
    Case {
        name: "policy_lifecycle",
        stmts: &[
            ADDQ,
            "ALTER TABLE s.t ENABLE ROW LEVEL SECURITY",
            "CREATE POLICY p ON s.t FOR SELECT USING (true)",
            "ALTER POLICY p ON s.t RENAME TO p2",
            "DROP POLICY pa ON s.t",
            "ALTER TABLE s.t FORCE ROW LEVEL SECURITY",
        ],
        want_commit: r##"AlterTable(AlterTableOutcome { table_name: "#1.t", action: AddColumn { column_name: "q" } }) [InTransaction] | AlterTable(AlterTableOutcome { table_name: "#1.t", action: RowSecurity { action: Enable } }) [InTransaction] | CreatePolicy(CreatePolicyOutcome) [InTransaction] | AlterPolicy(AlterPolicyOutcome) [InTransaction] | DropPolicy(DropPolicyOutcome { skipped: false }) [InTransaction] | AlterTable(AlterTableOutcome { table_name: "#1.t", action: RowSecurity { action: Force } }) [InTransaction] | COMMIT => Commit [Idle]"##,
        want_ext: r##"AlterTable(AlterTableOutcome { table_name: "#1.t", action: AddColumn { column_name: "q" } }) [InTransaction] | AlterTable(AlterTableOutcome { table_name: "#1.t", action: RowSecurity { action: Enable } }) [InTransaction] | CreatePolicy(CreatePolicyOutcome) [InTransaction] | AlterPolicy(AlterPolicyOutcome) [InTransaction] | DropPolicy(DropPolicyOutcome { skipped: false }) [InTransaction] | AlterTable(AlterTableOutcome { table_name: "#1.t", action: RowSecurity { action: Force } }) [InTransaction] | COMMIT => Commit [Idle]"##,
    },
    Case {
        name: "unqualified_search_path_schema_first",
        stmts: &[
            "SET search_path TO s, public",
            TBL,
            "GRANT SELECT ON t TO rb",
            "CREATE TRIGGER g2 AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION rec()",
            "CREATE POLICY p ON t FOR SELECT USING (true)",
        ],
        want_commit: r##"SetSearchPath { reset: false } [InTransaction] | CreateTable(CreateTableOutcome) [InTransaction] | GrantRevoke(GrantRevokeOutcome { is_revoke: false, is_role: false, warning: None }) [InTransaction] | CreateTrigger(CreateTriggerOutcome) [InTransaction] | CreatePolicy(CreatePolicyOutcome) [InTransaction] | COMMIT => Commit [Idle]"##,
        want_ext: r##"SetSearchPath { reset: false } [InTransaction] | CreateTable(CreateTableOutcome) [InTransaction] | GrantRevoke(GrantRevokeOutcome { is_revoke: false, is_role: false, warning: None }) [InTransaction] | CreateTrigger(CreateTriggerOutcome) [InTransaction] | CreatePolicy(CreatePolicyOutcome) [InTransaction] | COMMIT => Commit [Idle]"##,
    },
    Case {
        name: "unqualified_search_path_public_first",
        stmts: &[
            "SET search_path TO public, s",
            TBL,
            "GRANT SELECT ON t TO rb",
            "CREATE TRIGGER g2 AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION rec()",
        ],
        want_commit: r##"SetSearchPath { reset: false } [InTransaction] | CreateTable(CreateTableOutcome) [InTransaction] | GrantRevoke(GrantRevokeOutcome { is_revoke: false, is_role: false, warning: None }) [InTransaction] | CreateTrigger(CreateTriggerOutcome) [InTransaction] | COMMIT => Commit [Idle]"##,
        want_ext: r##"SetSearchPath { reset: false } [InTransaction] | CreateTable(CreateTableOutcome) [InTransaction] | GrantRevoke(GrantRevokeOutcome { is_revoke: false, is_role: false, warning: None }) [InTransaction] | CreateTrigger(CreateTriggerOutcome) [InTransaction] | COMMIT => Commit [Idle]"##,
    },
    Case {
        name: "create_function_then_trigger",
        stmts: &[
            REC2,
            "CREATE TRIGGER g3 AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION rec2()",
        ],
        want_commit: r##"CreateFunction { name: "rec2" } [InTransaction] | CreateTrigger(CreateTriggerOutcome) [InTransaction] | COMMIT => Commit [Idle]"##,
        want_ext: r##"CreateFunction { name: "rec2" } [InTransaction] | CreateTrigger(CreateTriggerOutcome) [InTransaction] | COMMIT => Commit [Idle]"##,
    },
    Case {
        name: "table_ddl_then_function_then_trigger",
        stmts: &[
            TBL,
            REC2,
            "CREATE TRIGGER g3 AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION rec2()",
        ],
        want_commit: r##"CreateTable(CreateTableOutcome) [InTransaction] | 0A000: not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet [Failed] | 25P02: current transaction is aborted, commands ignored until end of transaction block [Failed] | COMMIT => 25P02: current transaction is aborted, commands ignored until end of transaction block [Failed]"##,
        want_ext: r##"CreateTable(CreateTableOutcome) [InTransaction] | 0A000: not supported inside an explicit transaction: this statement is not supported after creating a relation inside a schema in a transaction block yet [Failed] | 25P02: current transaction is aborted, commands ignored until end of transaction block [Failed] | COMMIT => 25P02: current transaction is aborted, commands ignored until end of transaction block [Failed]"##,
    },
    Case {
        name: "create_function_same_name_as_carol",
        stmts: &[FNEW],
        want_commit: r##"CreateFunction { name: "#1.fnew" } [InTransaction] | COMMIT => Commit [Idle]"##,
        want_ext: r##"CreateFunction { name: "#1.fnew" } [InTransaction] | COMMIT => Commit [Idle]"##,
    },
    Case {
        name: "drop_function_alone",
        stmts: &["DROP FUNCTION s.fx()"],
        want_commit: r##"DropFunction(DropFunctionOutcome { skipped: false }) [InTransaction] | COMMIT => Commit [Idle]"##,
        want_ext: r##"DropFunction(DropFunctionOutcome { skipped: false }) [InTransaction] | COMMIT => Commit [Idle]"##,
    },
    Case {
        name: "function_keys_after_table_ddl",
        stmts: &[
            TBL,
            "GRANT EXECUTE ON FUNCTION s.f() TO rb",
            "DROP FUNCTION s.f()",
        ],
        want_commit: r##"CreateTable(CreateTableOutcome) [InTransaction] | GrantRevoke(GrantRevokeOutcome { is_revoke: false, is_role: false, warning: None }) [InTransaction] | DropFunction(DropFunctionOutcome { skipped: false }) [InTransaction] | COMMIT => Commit [Idle]"##,
        want_ext: r##"CreateTable(CreateTableOutcome) [InTransaction] | GrantRevoke(GrantRevokeOutcome { is_revoke: false, is_role: false, warning: None }) [InTransaction] | 0A000: not supported inside an explicit transaction: this statement is not supported after creating a relation inside a schema in a transaction block yet [Failed] | COMMIT => 25P02: current transaction is aborted, commands ignored until end of transaction block [Failed]"##,
    },
    Case {
        name: "foreign_grant_revoke_targets",
        stmts: &[
            TBL,
            "GRANT SELECT ON bobonly.t TO rb",
            "REVOKE SELECT ON carolonly.t FROM rb",
        ],
        want_commit: r##"CreateTable(CreateTableOutcome) [InTransaction] | 3F000: schema does not exist: bobonly [Failed] | 25P02: current transaction is aborted, commands ignored until end of transaction block [Failed] | COMMIT => 25P02: current transaction is aborted, commands ignored until end of transaction block [Failed]"##,
        want_ext: r##"CreateTable(CreateTableOutcome) [InTransaction] | 3F000: schema does not exist: bobonly [InTransaction] | 3F000: schema does not exist: carolonly [InTransaction] | COMMIT => Commit [Idle]"##,
    },
    Case {
        name: "foreign_trigger_targets",
        stmts: &[
            TBL,
            "CREATE TRIGGER x AFTER INSERT ON bobonly.t FOR EACH ROW EXECUTE FUNCTION rec()",
            "DROP TRIGGER gb ON bobonly.t",
            "DROP TRIGGER g ON s.t",
        ],
        want_commit: r##"CreateTable(CreateTableOutcome) [InTransaction] | 3F000: schema does not exist: bobonly [Failed] | 25P02: current transaction is aborted, commands ignored until end of transaction block [Failed] | 25P02: current transaction is aborted, commands ignored until end of transaction block [Failed] | COMMIT => 25P02: current transaction is aborted, commands ignored until end of transaction block [Failed]"##,
        want_ext: r##"CreateTable(CreateTableOutcome) [InTransaction] | 3F000: schema does not exist: bobonly [InTransaction] | 3F000: schema does not exist: bobonly [InTransaction] | 42704: index does not exist: g [Failed] | COMMIT => 25P02: current transaction is aborted, commands ignored until end of transaction block [Failed]"##,
    },
    Case {
        name: "foreign_policy_targets",
        stmts: &[
            TBL,
            "CREATE POLICY x ON carolonly.t FOR SELECT USING (true)",
            "DROP POLICY p ON s.t",
        ],
        want_commit: r##"CreateTable(CreateTableOutcome) [InTransaction] | 3F000: schema does not exist: carolonly [Failed] | 25P02: current transaction is aborted, commands ignored until end of transaction block [Failed] | COMMIT => 25P02: current transaction is aborted, commands ignored until end of transaction block [Failed]"##,
        want_ext: r##"CreateTable(CreateTableOutcome) [InTransaction] | 3F000: schema does not exist: carolonly [InTransaction] | 42704: index does not exist: p [Failed] | COMMIT => 25P02: current transaction is aborted, commands ignored until end of transaction block [Failed]"##,
    },
    Case {
        name: "foreign_role_name",
        stmts: &[TBL, "GRANT SELECT ON s.t TO bobrole"],
        want_commit: r##"CreateTable(CreateTableOutcome) [InTransaction] | 42704: role "bobrole" does not exist [Failed] | COMMIT => 25P02: current transaction is aborted, commands ignored until end of transaction block [Failed]"##,
        want_ext: r##"CreateTable(CreateTableOutcome) [InTransaction] | 42704: role "bobrole" does not exist [Failed] | COMMIT => 25P02: current transaction is aborted, commands ignored until end of transaction block [Failed]"##,
    },
    Case {
        name: "foreign_function_names",
        stmts: &[
            TBL,
            "CREATE TRIGGER y AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION carolfn()",
            "DROP FUNCTION bobonly.f()",
        ],
        want_commit: r##"CreateTable(CreateTableOutcome) [InTransaction] | 42883: undefined function: function does not exist [Failed] | 25P02: current transaction is aborted, commands ignored until end of transaction block [Failed] | COMMIT => 25P02: current transaction is aborted, commands ignored until end of transaction block [Failed]"##,
        want_ext: r##"CreateTable(CreateTableOutcome) [InTransaction] | 42883: undefined function: function does not exist [Failed] | 3F000: schema does not exist: bobonly [Failed] | COMMIT => 25P02: current transaction is aborted, commands ignored until end of transaction block [Failed]"##,
    },
];

/// 世界を組む。alice は SCHEMA `s`（表 `t`・`u`・`audit`・SEQUENCE `q`・関数 `rec`・`fx`・`f`・トリガ `ga`・ポリシー `pa`）と
/// ロール `ra`（所有者）・`rb`（ACL の対象）を持つ。`others` が真なら bob・carol も同名のオブジェクトを持ち、
/// bob だけが同名のトリガ `g`・ポリシー `p`・`rb` への `s.t` の SELECT と `s.q` の USAGE を、carol だけが同名の関数 `s.fnew` を持つ。
/// bob・carol はさらに専用の SCHEMA・関数（`<名>only`・`<名>fn`）を持ち、bob は専用ロール `bobrole` も持つ。
fn world(label: &str, others: bool) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    let tenants: &[&str] = if others {
        &["alice", "bob", "carol"]
    } else {
        &["alice"]
    };
    for t in tenants {
        let t = *t;
        let mut op = SessionState::default();
        op.allow_ddl();
        assert!(op.bind_resolution_tenant(t));
        run_ok(&core, t, &mut op, "CREATE ROLE ra");
        run_ok(&core, t, &mut op, "CREATE ROLE rb");
        if t == "bob" {
            run_ok(&core, t, &mut op, "CREATE ROLE bobrole");
        }
        let mut o = owner(&core, t);
        let n = match t {
            "alice" => 1,
            "bob" => 2,
            _ => 3,
        };
        let noop = "RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$";
        // 公開の表は全テナントで共有され、行がテナントで分かれる（監査表は alice だけが作る）。
        if t == "alice" {
            run_ok(&core, t, &mut o, "CREATE TABLE audit (tg TEXT, ow BIGINT)");
        }
        let mut stmts = vec![
            "CREATE SCHEMA s".to_string(),
            "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)".to_string(),
            "CREATE TABLE s.u (id BIGINT PRIMARY KEY)".to_string(),
            "CREATE SEQUENCE s.q".to_string(),
            format!("INSERT INTO s.t (id, body) VALUES (1, '{t}1')"),
            "INSERT INTO s.u (id) VALUES (7)".to_string(),
            format!("CREATE FUNCTION rec() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, ow) VALUES (TG_NAME, {n}); RETURN NEW; END $$"),
            format!("CREATE FUNCTION s.fx() {noop}"),
            format!("CREATE FUNCTION s.f() {noop}"),
            format!("CREATE TRIGGER ga AFTER INSERT ON s.t {TRG}"),
            "ALTER TABLE s.t ENABLE ROW LEVEL SECURITY".to_string(),
            "CREATE POLICY pa ON s.t USING (true) WITH CHECK (true)".to_string(),
            "GRANT USAGE ON SCHEMA s TO rb".to_string(),
            "GRANT SELECT ON s.u TO rb".to_string(),
            "GRANT INSERT ON s.u TO rb".to_string(),
        ];
        match t {
            "bob" => stmts.extend([
                format!("CREATE TRIGGER g AFTER INSERT ON s.t {TRG}"),
                "CREATE POLICY p ON s.t FOR SELECT USING (true)".to_string(),
                "GRANT SELECT ON s.t TO rb".to_string(),
                "GRANT USAGE ON SEQUENCE s.q TO rb".to_string(),
            ]),
            "carol" => stmts.push(format!("CREATE FUNCTION s.fnew() {noop}")),
            _ => {}
        }
        if t != "alice" {
            let own = format!("{t}only");
            stmts.extend([
                format!("CREATE SCHEMA {own}"),
                format!("CREATE TABLE {own}.t (id BIGINT PRIMARY KEY)"),
                format!("CREATE FUNCTION {own}.f() {noop}"),
                format!("CREATE FUNCTION {t}fn() {noop}"),
                format!("CREATE TRIGGER gb AFTER INSERT ON {own}.t FOR EACH ROW EXECUTE FUNCTION {t}fn()"),
            ]);
        }
        for q in stmts {
            run_ok(&core, t, &mut o, &q);
        }
    }
    (core, g)
}

fn run_ok(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) {
    core.execute_sql_in_session(&ctx(tenant), s, sql)
        .unwrap_or_else(|e| panic!("{tenant}: {sql}: {e:?}"));
}

/// テナントのロールの ID（採番カウンタは全テナントで共有されるため、名前から引く）。
fn role_id(core: &EngineCore, tenant: &str, name: &str) -> u64 {
    let UsersFileRoleBinding::Role(c) = core.resolve_users_file_role(tenant, name).expect("find")
    else {
        panic!("{tenant}.{name} must be bound");
    };
    c.role_id
}

/// 所有者ロール `ra`（運用者権限つき）のセッション。
fn owner(core: &EngineCore, tenant: &str) -> SessionState {
    let id = role_id(core, tenant, "ra");
    let mut s = SessionState::default();
    s.bind_role_ids(id, id);
    assert!(s.bind_resolution_tenant(tenant));
    s.allow_ddl();
    s
}

/// ACL の対象 `rb` のセッション。
fn subject(core: &EngineCore, tenant: &str) -> SessionState {
    let id = role_id(core, tenant, "rb");
    let mut s = SessionState::default();
    s.bind_role_ids(id, id);
    assert!(s.bind_resolution_tenant(tenant));
    s
}

/// 1 文の観測。成功は行・列、失敗は SQLSTATE と文言（どちらも全体を残す）。
fn probe(core: &EngineCore, tenant: &str, s: &mut SessionState, sql: &str) -> String {
    match core.execute_sql_in_session(&ctx(tenant), s, sql) {
        Ok(SqlOutcome::Query(q)) => format!("{:?} {}", q.columns, rows_text(&q)),
        Ok(other) => brief(&Ok(other)),
        Err(e) => format!("{}: {e}", e.wire_code()),
    }
}

/// テナントの確定済みの状態の断面。`rb` による読み取りと採番（権限・ポリシーの効き）、所有者による INSERT の後の監査表
/// （トリガの有無・発火・関数のテナント）、DROP の成否（トリガ・ポリシー・関数・表の有無）。破壊的な探りを含むため、
/// 世界ごとに 1 度だけ・末尾で呼ぶ。
fn snapshot(core: &EngineCore, tenant: &str) -> String {
    let mut out = Vec::new();
    let mut rb = subject(core, tenant);
    for sql in [
        "SELECT id FROM s.t ORDER BY id",
        "SELECT id FROM s.u ORDER BY id",
        "SELECT id FROM s.t2 ORDER BY id",
        "INSERT INTO s.u (id) VALUES (nextval('s.q')) USING OPERATION_ID 'snap-seq'",
    ] {
        out.push(format!(
            "rb: {sql} => {}",
            probe(core, tenant, &mut rb, sql)
        ));
    }
    let mut o = owner(core, tenant);
    for sql in [
        "INSERT INTO s.t (id, body) VALUES (900, 'snap') USING OPERATION_ID 'snap-ins'",
        "SELECT tg, ow FROM audit ORDER BY tg",
        "SELECT id FROM s.u ORDER BY id",
        "DROP TRIGGER g ON s.t",
        "DROP TRIGGER ga ON s.t",
        "DROP TRIGGER g2 ON s.t",
        "DROP TRIGGER g3 ON s.t",
        "DROP TRIGGER a_of ON s.t",
        "DROP POLICY p ON s.t",
        "DROP POLICY p2 ON s.t",
        "DROP POLICY pa ON s.t",
        "DROP FUNCTION s.fx()",
        "DROP FUNCTION s.fnew()",
        "DROP FUNCTION s.f()",
        "DROP FUNCTION rec2()",
    ] {
        out.push(format!(
            "owner: {sql} => {}",
            probe(core, tenant, &mut o, sql)
        ));
    }
    out.join("\n")
}

/// ケースを 1 つ流した alice の観測。各文の応答（タグ・文言・SQLSTATE と Tx の状態）と終了の応答。
fn run_case(core: &EngineCore, entry: Entry, stmts: &[&str], commit: bool) -> Vec<String> {
    let mut session = owner(core, "alice");
    let mut txn = core.new_session_transaction();
    tx_as(core, "alice", &mut session, &mut txn, "BEGIN").expect("BEGIN");
    let mut out = Vec::new();
    for sql in stmts {
        let r = match entry {
            Entry::Simple => tx_as(core, "alice", &mut session, &mut txn, sql),
            Entry::Ext => ext_parse(core, &mut session, &mut txn, sql)
                .and_then(|p| ext_execute(core, "alice", &mut session, &mut txn, &p)),
        };
        out.push(format!("{} [{:?}]", brief(&r), txn.status()));
    }
    let end = if commit { "COMMIT" } else { "ROLLBACK" };
    let r = tx_as(core, "alice", &mut session, &mut txn, end);
    out.push(format!("{end} => {} [{:?}]", brief(&r), txn.status()));
    out
}

/// alice が何もしなかった世界での bob の断面（絶対値）。
const WANT_BOB: &str = r##"rb: SELECT id FROM s.t ORDER BY id => [Scalar { name: "id", ty: BigInt }] 1
rb: SELECT id FROM s.u ORDER BY id => [Scalar { name: "id", ty: BigInt }] 7
rb: SELECT id FROM s.t2 ORDER BY id => 42P01: undefined table: s.t2
rb: INSERT INTO s.u (id) VALUES (nextval('s.q')) USING OPERATION_ID 'snap-seq' => Insert(InsertOutcome { rows_affected: 1, incremental: None })
owner: INSERT INTO s.t (id, body) VALUES (900, 'snap') USING OPERATION_ID 'snap-ins' => Insert(InsertOutcome { rows_affected: 1, incremental: None })
owner: SELECT tg, ow FROM audit ORDER BY tg => [Scalar { name: "tg", ty: Text }, Scalar { name: "ow", ty: BigInt }] g,2;ga,2
owner: SELECT id FROM s.u ORDER BY id => [Scalar { name: "id", ty: BigInt }] 1;7
owner: DROP TRIGGER g ON s.t => DropTrigger(DropTriggerOutcome { skipped: false })
owner: DROP TRIGGER ga ON s.t => DropTrigger(DropTriggerOutcome { skipped: false })
owner: DROP TRIGGER g2 ON s.t => 42704: index does not exist: g2
owner: DROP TRIGGER g3 ON s.t => 42704: index does not exist: g3
owner: DROP TRIGGER a_of ON s.t => 42704: index does not exist: a_of
owner: DROP POLICY p ON s.t => DropPolicy(DropPolicyOutcome { skipped: false })
owner: DROP POLICY p2 ON s.t => 42704: index does not exist: p2
owner: DROP POLICY pa ON s.t => DropPolicy(DropPolicyOutcome { skipped: false })
owner: DROP FUNCTION s.fx() => DropFunction(DropFunctionOutcome { skipped: false })
owner: DROP FUNCTION s.fnew() => 42883: undefined function: function does not exist
owner: DROP FUNCTION s.f() => DropFunction(DropFunctionOutcome { skipped: false })
owner: DROP FUNCTION rec2() => 42883: undefined function: function does not exist"##;
/// alice が何もしなかった世界での carol の断面（絶対値）。
const WANT_CAROL: &str = r##"rb: SELECT id FROM s.t ORDER BY id => 42501: permission denied for relation
rb: SELECT id FROM s.u ORDER BY id => [Scalar { name: "id", ty: BigInt }] 7
rb: SELECT id FROM s.t2 ORDER BY id => 42P01: undefined table: s.t2
rb: INSERT INTO s.u (id) VALUES (nextval('s.q')) USING OPERATION_ID 'snap-seq' => 42501: permission denied
owner: INSERT INTO s.t (id, body) VALUES (900, 'snap') USING OPERATION_ID 'snap-ins' => Insert(InsertOutcome { rows_affected: 1, incremental: None })
owner: SELECT tg, ow FROM audit ORDER BY tg => [Scalar { name: "tg", ty: Text }, Scalar { name: "ow", ty: BigInt }] ga,3
owner: SELECT id FROM s.u ORDER BY id => [Scalar { name: "id", ty: BigInt }] 7
owner: DROP TRIGGER g ON s.t => 42704: index does not exist: g
owner: DROP TRIGGER ga ON s.t => DropTrigger(DropTriggerOutcome { skipped: false })
owner: DROP TRIGGER g2 ON s.t => 42704: index does not exist: g2
owner: DROP TRIGGER g3 ON s.t => 42704: index does not exist: g3
owner: DROP TRIGGER a_of ON s.t => 42704: index does not exist: a_of
owner: DROP POLICY p ON s.t => 42704: index does not exist: p
owner: DROP POLICY p2 ON s.t => 42704: index does not exist: p2
owner: DROP POLICY pa ON s.t => DropPolicy(DropPolicyOutcome { skipped: false })
owner: DROP FUNCTION s.fx() => DropFunction(DropFunctionOutcome { skipped: false })
owner: DROP FUNCTION s.fnew() => DropFunction(DropFunctionOutcome { skipped: false })
owner: DROP FUNCTION s.f() => DropFunction(DropFunctionOutcome { skipped: false })
owner: DROP FUNCTION rec2() => 42883: undefined function: function does not exist"##;

/// テナント専用の名前。alice の応答は、自分の入力の反響を除いてこれらを含まない。
const FOREIGN: &[&str] = &["bob", "carol", "carolfn", "bobrole"];

/// 一部のケースの `0A000`（積んだ DDL の後の関数・トリガ関数の作成）は、本番の拒否のまま絶対値で固定する。
// intentional: docs/design/explicit-transaction.md
// 根拠は同書の「#4031 の整理記録」の結線しない形。
#[test]
fn alice_security_ddl_in_a_tx_never_crosses_tenants_and_responses_do_not_depend_on_others() {
    // 絶対値の足場: alice が何もしない世界の bob・carol の断面がリテラルと一致する。
    let (base_core, _gb) = world("sql4120-ten-base", true);
    assert_eq!(snapshot(&base_core, "bob"), WANT_BOB);
    assert_eq!(snapshot(&base_core, "carol"), WANT_CAROL);
    for case in CASES {
        for commit in [true, false] {
            for entry in [Entry::Simple, Entry::Ext] {
                let label = format!("{} commit={commit} {entry:?}", case.name);
                let (full, _g1) = world("sql4120-ten-full", true);
                let (alone, _g2) = world("sql4120-ten-alone", false);
                let with = run_case(&full, entry, case.stmts, commit);
                let without = run_case(&alone, entry, case.stmts, commit);
                // 他テナントの有無で alice の応答（タグ・文言・SQLSTATE・Tx の状態）が一致する。
                assert_eq!(with, without, "{label}");
                let want = match entry {
                    Entry::Simple => case.want_commit,
                    Entry::Ext => case.want_ext,
                };
                let got = with.join(" | ");
                if commit {
                    assert_eq!(got, want, "{label}");
                } else {
                    let (stmts_want, _) = want.rsplit_once(" | ").expect("commit response");
                    assert_eq!(
                        got,
                        format!("{stmts_want} | ROLLBACK => Rollback [Idle]"),
                        "{label}"
                    );
                }
                // 他テナントの名前を、自分の入力の反響以外では返さない。
                let input = case.stmts.join(" ");
                for name in FOREIGN {
                    assert!(
                        input.contains(name) || !got.contains(name),
                        "{label}: leaked {name}"
                    );
                }
                // bob・carol の権限・トリガ・ポリシー・関数は alice の文の前後で変わらない。
                assert_eq!(snapshot(&full, "bob"), WANT_BOB, "{label}: bob");
                assert_eq!(snapshot(&full, "carol"), WANT_CAROL, "{label}: carol");
                // alice 自身の確定後の断面も、他テナントの有無に依らない。
                assert_eq!(
                    snapshot(&full, "alice"),
                    snapshot(&alone, "alice"),
                    "{label}: alice"
                );
            }
        }
    }
}
