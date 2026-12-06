//! #3699 で Tx 内に受理した SCHEMA 配下の DDL の 3 テナント越境（alice・bob・carol）を 1 つの表駆動テストで固定する
//! （Issue #4031。SQL-80・TABLE-27 のポインタ。設計記録: `docs/design/explicit-transaction.md`「#4031 の整理記録」）。
//!
//! 3 テナントは同名の SCHEMA（`s`・`s2`）・表（`s.t`）・索引・ビュー・SEQUENCE・ENUM 型を持つ。各ケースは alice の明示 Tx
//! （簡易・拡張の両入口）で DDL を流し、COMMIT と ROLLBACK のそれぞれで次を固定する。
//! (1) bob・carol の定義・行・採番値の断面が、alice が何もしなかった世界の断面（絶対値のリテラル）と一致する。
//! (2) alice の各文の応答（タグ・文言・SQLSTATE）と終了後の断面が、alice だけの世界と完全に一致する。

use engine::core::EngineCore;
use engine::sql::SqlOutcome;

use crate::sql3737_common::{brief, rows_text};
use crate::sql3746_common::{ext_execute, ext_parse, new_core, tx_as};
use crate::sql4029_common::{auto_as, auto_ok_as, begin_alice};
use crate::temp_db::CleanupGuard;

/// DDL を流す入口。
#[derive(Clone, Copy, Debug)]
enum Entry {
    Simple,
    Ext,
}

/// 表駆動の 1 ケース。`stmts` は alice の 1 つの明示 Tx に順に積む DDL。
struct Case {
    name: &'static str,
    stmts: &'static [&'static str],
    /// 簡易クエリ・COMMIT で流したときの alice の各文の応答（`brief` の表示と Tx の状態）と COMMIT の応答を ` | ` で並べた絶対値。
    want_commit: &'static str,
    /// 拡張クエリ・COMMIT で流したときの同じ形の絶対値。
    want_ext: &'static str,
}

const CASES: &[Case] = &[
    Case {
        name: "create_index",
        stmts: &["CREATE INDEX i2 ON s.t (body)"],
        want_commit: r##"CreateIndex(CreateIndexOutcome) [InTransaction] | COMMIT => Commit [Idle]"##,
        want_ext: r##"CreateIndex(CreateIndexOutcome) [InTransaction] | COMMIT => Commit [Idle]"##,
    },
    Case {
        name: "create_unique_index_name_collision",
        stmts: &["CREATE UNIQUE INDEX u ON s.t (id)"],
        want_commit: r##"42P07: relation already exists: s.u [Failed] | COMMIT => 25P02: current transaction is aborted, commands ignored until end of transaction block [Failed]"##,
        want_ext: r##"42P07: relation already exists: s.u [Failed] | COMMIT => 25P02: current transaction is aborted, commands ignored until end of transaction block [Failed]"##,
    },
    Case {
        name: "create_unique_index",
        stmts: &["CREATE UNIQUE INDEX ux_t_id ON s.t (id)"],
        want_commit: r##"CreateIndex(CreateIndexOutcome) [InTransaction] | COMMIT => Commit [Idle]"##,
        want_ext: r##"CreateIndex(CreateIndexOutcome) [InTransaction] | COMMIT => Commit [Idle]"##,
    },
    Case {
        name: "drop_index",
        stmts: &["DROP INDEX s.i"],
        want_commit: r##"DropIndex(DropIndexOutcome { skipped: false }) [InTransaction] | COMMIT => Commit [Idle]"##,
        want_ext: r##"DropIndex(DropIndexOutcome { skipped: false }) [InTransaction] | COMMIT => Commit [Idle]"##,
    },
    Case {
        name: "drop_table",
        stmts: &["DROP TABLE s.u"],
        want_commit: r##"DropTable(DropTableOutcome { skipped: false, cascaded: [] }) [InTransaction] | COMMIT => Commit [Idle]"##,
        want_ext: r##"DropTable(DropTableOutcome { skipped: false, cascaded: [] }) [InTransaction] | COMMIT => Commit [Idle]"##,
    },
    Case {
        name: "alter_add_drop_column",
        stmts: &["ALTER TABLE s.t ADD COLUMN c2 INTEGER DEFAULT 7", "ALTER TABLE s.t DROP COLUMN body"],
        want_commit: r##"AlterTable(AlterTableOutcome { table_name: "#1.t", action: AddColumn { column_name: "c2" } }) [InTransaction] | AlterTable(AlterTableOutcome { table_name: "#1.t", action: DropColumn { column_name: "body" } }) [InTransaction] | COMMIT => Commit [Idle]"##,
        want_ext: r##"AlterTable(AlterTableOutcome { table_name: "#1.t", action: AddColumn { column_name: "c2" } }) [InTransaction] | AlterTable(AlterTableOutcome { table_name: "#1.t", action: DropColumn { column_name: "body" } }) [InTransaction] | COMMIT => Commit [Idle]"##,
    },
    Case {
        name: "alter_rename_column_type",
        stmts: &["ALTER TABLE s.t RENAME COLUMN body TO b2", "ALTER TABLE s.t ALTER COLUMN b2 TYPE VARCHAR(10)"],
        want_commit: r##"AlterTable(AlterTableOutcome { table_name: "#1.t", action: RenameColumn { column_name: "body", new_column_name: "b2" } }) [InTransaction] | AlterTable(AlterTableOutcome { table_name: "#1.t", action: AlterColumnType { column_name: "b2" } }) [InTransaction] | COMMIT => Commit [Idle]"##,
        want_ext: r##"AlterTable(AlterTableOutcome { table_name: "#1.t", action: RenameColumn { column_name: "body", new_column_name: "b2" } }) [InTransaction] | AlterTable(AlterTableOutcome { table_name: "#1.t", action: AlterColumnType { column_name: "b2" } }) [InTransaction] | COMMIT => Commit [Idle]"##,
    },
    Case {
        name: "alter_rename_to_and_drop_constraint",
        stmts: &["ALTER TABLE s.t DROP CONSTRAINT t_pkey", "ALTER TABLE s.t RENAME TO tnew"],
        want_commit: r##"AlterTable(AlterTableOutcome { table_name: "#1.t", action: DropConstraint { constraint_name: "t_pkey" } }) [InTransaction] | AlterTable(AlterTableOutcome { table_name: "#1.t", action: RenameTable { new_table_name: "tnew" } }) [InTransaction] | COMMIT => Commit [Idle]"##,
        want_ext: r##"AlterTable(AlterTableOutcome { table_name: "#1.t", action: DropConstraint { constraint_name: "t_pkey" } }) [InTransaction] | AlterTable(AlterTableOutcome { table_name: "#1.t", action: RenameTable { new_table_name: "tnew" } }) [InTransaction] | COMMIT => Commit [Idle]"##,
    },
    Case {
        name: "alter_set_schema",
        stmts: &["ALTER TABLE s.t SET SCHEMA s2"],
        want_commit: r##"AlterTable(AlterTableOutcome { table_name: "#1.t", action: SetSchema { schema_name: "s2" } }) [InTransaction] | COMMIT => Commit [Idle]"##,
        want_ext: r##"AlterTable(AlterTableOutcome { table_name: "#1.t", action: SetSchema { schema_name: "s2" } }) [InTransaction] | COMMIT => Commit [Idle]"##,
    },
    Case {
        name: "alter_add_column_serial_identity",
        stmts: &["ALTER TABLE s.t ADD COLUMN n SERIAL", "ALTER TABLE s.t ADD COLUMN m BIGINT GENERATED BY DEFAULT AS IDENTITY (START WITH 10 INCREMENT BY 5)"],
        want_commit: r##"AlterTable(AlterTableOutcome { table_name: "#1.t", action: AddColumn { column_name: "n" } }) [InTransaction] | AlterTable(AlterTableOutcome { table_name: "#1.t", action: AddColumn { column_name: "m" } }) [InTransaction] | COMMIT => Commit [Idle]"##,
        want_ext: r##"AlterTable(AlterTableOutcome { table_name: "#1.t", action: AddColumn { column_name: "n" } }) [InTransaction] | 0A000: not supported inside an explicit transaction: this statement is not supported after creating a relation inside a schema in a transaction block yet [Failed] | COMMIT => 25P02: current transaction is aborted, commands ignored until end of transaction block [Failed]"##,
    },
    Case {
        name: "view_create_replace_drop",
        stmts: &["CREATE VIEW s.vnew AS SELECT id FROM s.t", "DROP VIEW s.v"],
        want_commit: r##"CreateView(CreateViewOutcome) [InTransaction] | DropView(DropViewOutcome { skipped: false, cascaded: [] }) [InTransaction] | COMMIT => Commit [Idle]"##,
        want_ext: r##"CreateView(CreateViewOutcome) [InTransaction] | 0A000: not supported inside an explicit transaction: this statement is not supported after creating a relation inside a schema in a transaction block yet [Failed] | COMMIT => 25P02: current transaction is aborted, commands ignored until end of transaction block [Failed]"##,
    },
    Case {
        name: "sequence_create_drop",
        stmts: &["CREATE SEQUENCE s.qnew START 5", "DROP SEQUENCE s.q"],
        want_commit: r##"CreateSequence(CreateSequenceOutcome) [InTransaction] | DropSequence(DropSequenceOutcome) [InTransaction] | COMMIT => Commit [Idle]"##,
        want_ext: r##"CreateSequence(CreateSequenceOutcome) [InTransaction] | 0A000: not supported inside an explicit transaction: this statement is not supported after creating a relation inside a schema in a transaction block yet [Failed] | COMMIT => 25P02: current transaction is aborted, commands ignored until end of transaction block [Failed]"##,
    },
    Case {
        name: "sequence_alter",
        stmts: &["ALTER SEQUENCE s.q RESTART WITH 50", "ALTER SEQUENCE s.q INCREMENT BY 5", "ALTER SEQUENCE s.q RENAME TO qnew"],
        want_commit: r##"AlterSequence(AlterSequenceOutcome) [InTransaction] | AlterSequence(AlterSequenceOutcome) [InTransaction] | AlterSequence(AlterSequenceOutcome) [InTransaction] | COMMIT => Commit [Idle]"##,
        want_ext: r##"AlterSequence(AlterSequenceOutcome) [InTransaction] | AlterSequence(AlterSequenceOutcome) [InTransaction] | AlterSequence(AlterSequenceOutcome) [InTransaction] | COMMIT => Commit [Idle]"##,
    },
    Case {
        name: "drop_type",
        stmts: &["DROP TYPE s.mood"],
        want_commit: r##"DropType(DropTypeOutcome { skipped: false }) [InTransaction] | COMMIT => Commit [Idle]"##,
        want_ext: r##"DropType(DropTypeOutcome { skipped: false }) [InTransaction] | COMMIT => Commit [Idle]"##,
    },
    Case {
        name: "absent_names_owned_by_others",
        stmts: &["DROP TABLE bobonly.t"],
        want_commit: r##"3F000: schema does not exist: bobonly [Failed] | COMMIT => 25P02: current transaction is aborted, commands ignored until end of transaction block [Failed]"##,
        want_ext: r##"3F000: schema does not exist: bobonly [InTransaction] | COMMIT => Commit [Idle]"##,
    },
    Case {
        name: "absent_view",
        stmts: &["DROP VIEW carolonly.v"],
        want_commit: r##"3F000: schema does not exist: carolonly [Failed] | COMMIT => 25P02: current transaction is aborted, commands ignored until end of transaction block [Failed]"##,
        want_ext: r##"3F000: schema does not exist: carolonly [InTransaction] | COMMIT => Commit [Idle]"##,
    },
    Case {
        name: "absent_sequence_ops",
        stmts: &["ALTER SEQUENCE bobonly.q RESTART"],
        want_commit: r##"3F000: schema does not exist: bobonly [Failed] | COMMIT => 25P02: current transaction is aborted, commands ignored until end of transaction block [Failed]"##,
        want_ext: r##"3F000: schema does not exist: bobonly [InTransaction] | COMMIT => Commit [Idle]"##,
    },
    Case {
        name: "absent_sequence_drop",
        stmts: &["DROP SEQUENCE carolonly.q"],
        want_commit: r##"3F000: schema does not exist: carolonly [Failed] | COMMIT => 25P02: current transaction is aborted, commands ignored until end of transaction block [Failed]"##,
        want_ext: r##"3F000: schema does not exist: carolonly [InTransaction] | COMMIT => Commit [Idle]"##,
    },
    Case {
        name: "absent_type",
        stmts: &["DROP TYPE bobonly.mood"],
        want_commit: r##"3F000: schema does not exist: bobonly [Failed] | COMMIT => 25P02: current transaction is aborted, commands ignored until end of transaction block [Failed]"##,
        want_ext: r##"3F000: schema does not exist: bobonly [InTransaction] | COMMIT => Commit [Idle]"##,
    },
    Case {
        name: "absent_index",
        stmts: &["CREATE INDEX x ON bobonly.t (id)"],
        want_commit: r##"3F000: schema does not exist: bobonly [Failed] | COMMIT => 25P02: current transaction is aborted, commands ignored until end of transaction block [Failed]"##,
        want_ext: r##"3F000: schema does not exist: bobonly [InTransaction] | COMMIT => Commit [Idle]"##,
    },
    Case {
        name: "absent_drop_index",
        stmts: &["DROP INDEX carolonly.i"],
        want_commit: r##"3F000: schema does not exist: carolonly [Failed] | COMMIT => 25P02: current transaction is aborted, commands ignored until end of transaction block [Failed]"##,
        want_ext: r##"3F000: schema does not exist: carolonly [InTransaction] | COMMIT => Commit [Idle]"##,
    },
    Case {
        name: "absent_set_schema_target",
        stmts: &["ALTER TABLE s.t SET SCHEMA bobonly"],
        want_commit: r##"3F000: schema does not exist: bobonly [Failed] | COMMIT => 25P02: current transaction is aborted, commands ignored until end of transaction block [Failed]"##,
        want_ext: r##"3F000: schema does not exist: bobonly [Failed] | COMMIT => 25P02: current transaction is aborted, commands ignored until end of transaction block [Failed]"##,
    },
    Case {
        name: "absent_set_schema_source",
        stmts: &["ALTER TABLE bobonly.t SET SCHEMA s"],
        want_commit: r##"3F000: schema does not exist: bobonly [Failed] | COMMIT => 25P02: current transaction is aborted, commands ignored until end of transaction block [Failed]"##,
        want_ext: r##"3F000: schema does not exist: bobonly [InTransaction] | COMMIT => Commit [Idle]"##,
    },
    Case {
        name: "absent_create_view_in_schema",
        stmts: &["CREATE VIEW carolonly.v2 AS SELECT id FROM s.t"],
        want_commit: r##"3F000: schema does not exist: carolonly [Failed] | COMMIT => 25P02: current transaction is aborted, commands ignored until end of transaction block [Failed]"##,
        want_ext: r##"3F000: schema does not exist: carolonly [InTransaction] | COMMIT => Commit [Idle]"##,
    },
    Case {
        name: "absent_alter_table",
        stmts: &["ALTER TABLE bobonly.t ADD COLUMN c INTEGER", "ALTER TABLE bobonly.t RENAME TO t9"],
        want_commit: r##"3F000: schema does not exist: bobonly [Failed] | 25P02: current transaction is aborted, commands ignored until end of transaction block [Failed] | COMMIT => 25P02: current transaction is aborted, commands ignored until end of transaction block [Failed]"##,
        want_ext: r##"3F000: schema does not exist: bobonly [InTransaction] | 3F000: schema does not exist: bobonly [InTransaction] | COMMIT => Commit [Idle]"##,
    },
    Case {
        name: "alter_set_not_null_add_unique",
        stmts: &["ALTER TABLE s.t ALTER COLUMN body SET NOT NULL", "ALTER TABLE s.t ADD CONSTRAINT u1 UNIQUE (body)"],
        want_commit: r##"AlterTable(AlterTableOutcome { table_name: "#1.t", action: AlterColumnSetNotNull { column_name: "body" } }) [InTransaction] | AlterTable(AlterTableOutcome { table_name: "#1.t", action: AddConstraint { constraint_name: "u1" } }) [InTransaction] | COMMIT => Commit [Idle]"##,
        want_ext: r##"AlterTable(AlterTableOutcome { table_name: "#1.t", action: AlterColumnSetNotNull { column_name: "body" } }) [InTransaction] | AlterTable(AlterTableOutcome { table_name: "#1.t", action: AddConstraint { constraint_name: "u1" } }) [InTransaction] | COMMIT => Commit [Idle]"##,
    },
    Case {
        name: "rls_policy_after_table_ddl",
        stmts: &["ALTER TABLE s.t ADD COLUMN q INTEGER", "ALTER TABLE s.t ENABLE ROW LEVEL SECURITY", "CREATE POLICY p ON s.t FOR SELECT USING (true)", "DROP POLICY p ON s.t"],
        want_commit: r##"AlterTable(AlterTableOutcome { table_name: "#1.t", action: AddColumn { column_name: "q" } }) [InTransaction] | AlterTable(AlterTableOutcome { table_name: "#1.t", action: RowSecurity { action: Enable } }) [InTransaction] | CreatePolicy(CreatePolicyOutcome) [InTransaction] | DropPolicy(DropPolicyOutcome { skipped: false }) [InTransaction] | COMMIT => Commit [Idle]"##,
        want_ext: r##"AlterTable(AlterTableOutcome { table_name: "#1.t", action: AddColumn { column_name: "q" } }) [InTransaction] | AlterTable(AlterTableOutcome { table_name: "#1.t", action: RowSecurity { action: Enable } }) [InTransaction] | CreatePolicy(CreatePolicyOutcome) [InTransaction] | DropPolicy(DropPolicyOutcome { skipped: false }) [InTransaction] | COMMIT => Commit [Idle]"##,
    },
];

/// 世界を組む。alice は SCHEMA `s`・`s2`、表 `s.t`（行 1..3）・索引 `s.i`・ビュー `s.v`・SEQUENCE `s.q`・ENUM `s.mood` を持つ。
/// `others` が真なら bob・carol も同名のオブジェクトを別の値で持ち、さらに alice が持たない同名の候補
/// （`s.tnew`・`s.vnew`・`s.qnew`・`s2.t`・`s.e`（`s.mood` に依存する列）と、そのテナント専用の SCHEMA `<名>only`）を持つ。
fn world(label: &str, others: bool) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    let tenants: &[(&str, i64, i64)] = if others {
        &[("alice", 1, 100), ("bob", 1000, 200), ("carol", 2000, 300)]
    } else {
        &[("alice", 1, 100)]
    };
    for (t, seq_start, base) in tenants {
        let t = *t;
        for q in [
            "CREATE SCHEMA s".to_string(),
            "CREATE SCHEMA s2".to_string(),
            "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)".to_string(),
            "CREATE TABLE s.u (id BIGINT PRIMARY KEY)".to_string(),
            "CREATE INDEX i ON s.t (body)".to_string(),
            "CREATE VIEW s.v AS SELECT id FROM s.t".to_string(),
            "CREATE TYPE s.mood AS ENUM ('a', 'b')".to_string(),
            format!("CREATE SEQUENCE s.q START {seq_start}"),
        ] {
            auto_ok_as(&core, t, &q);
        }
        if t == "alice" {
            auto_ok_as(
                &core,
                t,
                "CREATE TABLE public.d (id BIGINT PRIMARY KEY, n BIGINT)",
            );
        }
        auto_ok_as(
            &core,
            t,
            &format!("INSERT INTO s.u (id) VALUES ({})", base + 4),
        );
        for k in 1..=3 {
            auto_ok_as(
                &core,
                t,
                &format!("INSERT INTO s.t (id, body) VALUES ({}, '{t}{k}')", base + k),
            );
        }
        if t != "alice" {
            let own = format!("{t}only");
            for q in [
                "CREATE TABLE s.tnew (id BIGINT PRIMARY KEY)".to_string(),
                "CREATE VIEW s.vnew AS SELECT id FROM s.tnew".to_string(),
                format!("CREATE SEQUENCE s.qnew START {}", seq_start + 7),
                "CREATE TABLE s2.t (id BIGINT PRIMARY KEY)".to_string(),
                "CREATE TABLE s.e (id BIGINT PRIMARY KEY, m s.mood)".to_string(),
                format!("INSERT INTO s.e (id, m) VALUES ({}, 'b')", base + 9),
                format!("INSERT INTO s.tnew (id) VALUES ({})", base + 5),
                format!("INSERT INTO s2.t (id) VALUES ({})", base + 6),
                format!("CREATE SCHEMA {own}"),
                format!("CREATE TABLE {own}.t (id BIGINT PRIMARY KEY)"),
                format!("CREATE INDEX i ON {own}.t (id)"),
                format!("CREATE VIEW {own}.v AS SELECT id FROM {own}.t"),
                format!("CREATE SEQUENCE {own}.q START {}", seq_start + 3),
                format!("CREATE TYPE {own}.mood AS ENUM ('x')"),
                format!("INSERT INTO {own}.t (id) VALUES ({})", base + 7),
            ] {
                auto_ok_as(&core, t, &q);
            }
        }
    }
    (core, g)
}

/// 1 文の観測。成功は行・列、失敗は SQLSTATE と文言（どちらも全体を残す）。
fn probe(core: &EngineCore, tenant: &str, sql: &str) -> String {
    match auto_as(core, tenant, sql) {
        Ok(SqlOutcome::Query(q)) => format!("{:?} {}", q.columns, rows_text(&q)),
        Ok(other) => brief(&Ok(other)),
        Err(e) => format!("{}: {e}", e.wire_code()),
    }
}

/// テナントの確定済みの状態の断面（定義の列・行・採番の次の値・型の許容値・索引名の占有）。採番・索引の探りは世界を変えるため、
/// 世界ごとに 1 度だけ・末尾で呼ぶ。
fn snapshot(core: &EngineCore, tenant: &str) -> String {
    let own = format!("{tenant}only");
    let mut out = Vec::new();
    for sql in [
        "SELECT * FROM s.t ORDER BY id".to_string(),
        "SELECT * FROM s.u ORDER BY id".to_string(),
        "SELECT * FROM s.v ORDER BY id".to_string(),
        "SELECT * FROM s.tnew ORDER BY id".to_string(),
        "SELECT * FROM s.vnew ORDER BY id".to_string(),
        "SELECT * FROM s2.t ORDER BY id".to_string(),
        "SELECT * FROM s.e ORDER BY id".to_string(),
        format!("SELECT * FROM {own}.t ORDER BY id"),
        format!("SELECT * FROM {own}.v ORDER BY id"),
        "INSERT INTO s.e (id, m) VALUES (1, 'zz')".to_string(),
        "INSERT INTO public.d (id, n) VALUES (1, nextval('s.q')) USING OPERATION_ID 'snap1'".to_string(),
        "INSERT INTO public.d (id, n) VALUES (2, nextval('s.qnew')) USING OPERATION_ID 'snap2'".to_string(),
        format!("INSERT INTO public.d (id, n) VALUES (3, nextval('{own}.q')) USING OPERATION_ID 'snap3'"),
        "SELECT id, n FROM public.d ORDER BY id".to_string(),
        "CREATE INDEX i ON s.t (body)".to_string(),
        format!("CREATE INDEX i ON {own}.t (id)"),
        "CREATE INDEX i2 ON s.t (body)".to_string(),
    ] {
        out.push(format!("{sql} => {}", probe(core, tenant, &sql)));
    }
    out.join("\n")
}

/// alice が何もしなかった世界での bob・carol の断面（絶対値）。`base` は行の基準（bob 200・carol 300）、`start` は SEQUENCE の開始値
/// （bob 1000・carol 2000）、`enum_id` は ENUM 型 `s.mood` の内部名（確定順で決まる）。
fn expected_other(tenant: &str, base: i64, start: i64, enum_id: &str) -> String {
    let id = r#"[Scalar { name: "id", ty: BigInt }]"#;
    let own = format!("{tenant}only");
    let lines = [
        format!(r#"SELECT * FROM s.t ORDER BY id => [Scalar {{ name: "id", ty: BigInt }}, Scalar {{ name: "body", ty: Text }}] {a},{tenant}1;{b},{tenant}2;{c},{tenant}3"#, a = base + 1, b = base + 2, c = base + 3),
        format!("SELECT * FROM s.u ORDER BY id => {id} {}", base + 4),
        format!("SELECT * FROM s.v ORDER BY id => {id} {};{};{}", base + 1, base + 2, base + 3),
        format!("SELECT * FROM s.tnew ORDER BY id => {id} {}", base + 5),
        format!("SELECT * FROM s.vnew ORDER BY id => {id} {}", base + 5),
        format!("SELECT * FROM s2.t ORDER BY id => {id} {}", base + 6),
        format!(r#"SELECT * FROM s.e ORDER BY id => [Scalar {{ name: "id", ty: BigInt }}, Scalar {{ name: "m", ty: Enum(EnumTypeDef {{ name: "{enum_id}.mood", labels: ["a", "b"] }}) }}] {},b"#, base + 9),
        format!("SELECT * FROM {own}.t ORDER BY id => {id} {}", base + 7),
        format!("SELECT * FROM {own}.v ORDER BY id => {id} {}", base + 7),
        r#"INSERT INTO s.e (id, m) VALUES (1, 'zz') => 22P02: invalid text representation: column "m" (enum "s.mood") does not accept label "zz""#.to_string(),
        "INSERT INTO public.d (id, n) VALUES (1, nextval('s.q')) USING OPERATION_ID 'snap1' => Insert(InsertOutcome { rows_affected: 1, incremental: None })".to_string(),
        "INSERT INTO public.d (id, n) VALUES (2, nextval('s.qnew')) USING OPERATION_ID 'snap2' => Insert(InsertOutcome { rows_affected: 1, incremental: None })".to_string(),
        format!("INSERT INTO public.d (id, n) VALUES (3, nextval('{own}.q')) USING OPERATION_ID 'snap3' => Insert(InsertOutcome {{ rows_affected: 1, incremental: None }})"),
        format!(r#"SELECT id, n FROM public.d ORDER BY id => [Scalar {{ name: "id", ty: BigInt }}, Scalar {{ name: "n", ty: BigInt }}] 1,{};2,{};3,{}"#, start, start + 7, start + 3),
        "CREATE INDEX i ON s.t (body) => 42P07: relation already exists: s.i".to_string(),
        format!("CREATE INDEX i ON {own}.t (id) => 42P07: relation already exists: {own}.i"),
        "CREATE INDEX i2 ON s.t (body) => CreateIndex(CreateIndexOutcome)".to_string(),
    ];
    lines.join("\n")
}

/// ケースを 1 つ流した alice の観測。各文の応答（タグ・文言・SQLSTATE と Tx の状態）、終了の応答、終了後の alice の断面。
fn run_case(core: &EngineCore, entry: Entry, stmts: &[&str], commit: bool) -> Vec<String> {
    let (mut session, mut txn) = begin_alice(core);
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

#[test]
fn alice_ddl_in_a_tx_never_crosses_tenants_and_responses_do_not_depend_on_others() {
    let want_bob = expected_other("bob", 200, 1000, "#3");
    let want_carol = expected_other("carol", 300, 2000, "#6");
    // 絶対値の足場: alice が何もしない世界の bob・carol の断面がリテラルと一致する。
    let (base_core, _gb) = world("sql4031-ten-base", true);
    assert_eq!(snapshot(&base_core, "bob"), want_bob);
    assert_eq!(snapshot(&base_core, "carol"), want_carol);
    for case in CASES {
        for commit in [true, false] {
            for entry in [Entry::Simple, Entry::Ext] {
                let label = format!("{} commit={commit} {entry:?}", case.name);
                let (full, _g1) = world("sql4031-ten-full", true);
                let (alone, _g2) = world("sql4031-ten-alone", false);
                let with = run_case(&full, entry, case.stmts, commit);
                let without = run_case(&alone, entry, case.stmts, commit);
                // 他テナントの有無で alice の応答（タグ・文言・SQLSTATE・Tx の状態）が一致する。
                assert_eq!(with, without, "{label}");
                // 入口ごとの絶対値（ROLLBACK は終了の応答だけが COMMIT と異なる）。
                let want = match entry {
                    Entry::Simple => case.want_commit,
                    Entry::Ext => case.want_ext,
                };
                {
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
                }
                // bob・carol の定義・行・採番値は alice の DDL の前後で変わらない。
                assert_eq!(snapshot(&full, "bob"), want_bob, "{label}: bob");
                assert_eq!(snapshot(&full, "carol"), want_carol, "{label}: carol");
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
