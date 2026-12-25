//! `WITH HOLD` カーソルの再検査の記録が、接続のバイト予算の合算に入ることを SQL 経由で固定する結合テスト
//! （WIRE-27・TASK-347・Issue #4573。設計記録: `docs/design/sql-cursor-with-hold.md` の D5）。
//!
//! 記録の量はビュー本文の長さで変え、行の内容と行数は変えない。
//! 大小関係（[`SLACK`]・[`LONG`]・[`MID`]・[`SHORT`]）が崩れた場合は、各テストの対照が失敗する。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::cursor::MAX_CURSOR_BYTES_PER_SESSION;
use engine::sql::exec::{Cell, ResultRow};
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

/// `big` の全行を読んだ結果の課金を除いた予算の残り。
const SLACK: usize = 40 * 1024;
/// ビュー本文のリテラル長。1 本の記録で [`SLACK`] を超える（ビュー本文の上限 64 KiB 未満）。
const LONG: usize = 60_000;
/// 1 本の記録は [`SLACK`] に収まり、2 本で超える長さ。
const MID: usize = 28_000;
/// 記録が最小になる長さ。
const SHORT: usize = 1;

const BIG_ROWS: u64 = 8;

/// `big` の 1 行の `TEXT` 長。全 8 行の課金の合計が上限 - [`SLACK`] になる。
fn big_text_len() -> usize {
    (MAX_CURSOR_BYTES_PER_SESSION - SLACK) / BIG_ROWS as usize
        - std::mem::size_of::<ResultRow>()
        - 2 * std::mem::size_of::<Cell>()
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

/// 表 `big`（8 行）と `tiny`（1 行）を持ち、指定のビュー（名前・表・リテラル長）を作った engine。
/// ビューの条件はどの行の値とも一致しないリテラルとの不一致で、全行が残る。
fn new_core(views: &[(&str, &str, usize)]) -> (EngineCore, CleanupGuard) {
    use engine::catalog::{ColumnDef, ColumnType, TableSchema};
    let path = unique_db_path("sql-cursor-with-hold-premise-budget");
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let big = "x".repeat(big_text_len());
    for (table, rows, text) in [("big", BIG_ROWS, big.as_str()), ("tiny", 1, "x")] {
        storage
            .create_table(&TableSchema::new(
                table,
                vec![
                    ColumnDef::new("embedding", ColumnType::Vector(2), false),
                    ColumnDef::new("k", ColumnType::Text, false),
                ],
            ))
            .expect("create table");
        for id in 1..=rows {
            engine::tenant::insert_typed_row(
                &storage,
                table,
                &ctx("tenant-a"),
                id,
                Visibility::Public,
                &[
                    engine::row_codec::Value::Vector(vec![1.0, 0.0]),
                    engine::row_codec::Value::Text(text.to_string()),
                ],
                &engine::recovery::required_op_id::OperationId::parse(&format!("{table}-{id}"))
                    .expect("valid operation id"),
            )
            .expect("seed row");
        }
    }
    let engine = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let mut ddl = SessionState::default();
    ddl.allow_ddl();
    for (name, table, len) in views {
        let sql = format!(
            "CREATE VIEW {name} AS SELECT id, k FROM {table} WHERE k <> '{}'",
            "y".repeat(*len)
        );
        engine
            .execute_sql_in_session(&ctx("tenant-a"), &mut ddl, &sql)
            .unwrap_or_else(|e| panic!("create view {name}: {e}"));
    }
    (engine, guard)
}

struct Conn<'e> {
    engine: &'e EngineCore,
    caller: PolicyContext,
    session: SessionState,
    txn: SessionTransaction<'e>,
}

impl<'e> Conn<'e> {
    fn new(engine: &'e EngineCore) -> Self {
        Self {
            engine,
            caller: ctx("tenant-a"),
            session: SessionState::default(),
            txn: engine.new_session_transaction(),
        }
    }

    fn run(&mut self, sql: &str) -> Result<SqlOutcome, engine::sql::allowlist::SqlSurfaceError> {
        self.engine
            .execute_sql_in_txn(&self.caller, &mut self.session, &mut self.txn, sql)
    }

    // 失敗時の表示は、長いリテラルや行の中身を含まない文だけを前提にする。
    fn ok(&mut self, sql: &str) {
        self.run(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }

    fn code(&mut self, sql: &str) -> String {
        match self.run(sql) {
            Ok(_) => panic!("{sql}: expected an error"),
            Err(e) => e.wire_code().to_string(),
        }
    }

    /// 取得した各行の id と `k` の長さ。
    fn shape(&mut self, sql: &str) -> Vec<(u64, usize)> {
        match self.run(sql).unwrap_or_else(|e| panic!("{sql}: {e}")) {
            SqlOutcome::Fetch(r) => r
                .rows
                .iter()
                .map(|row| match row.cells.as_slice() {
                    [_, Cell::Text(k)] => (row.id, k.len()),
                    other => panic!("{sql}: unexpected cell count {}", other.len()),
                })
                .collect(),
            _ => panic!("{sql}: not a FETCH"),
        }
    }
}

fn declare(name: &str, hold: &str, from: &str) -> String {
    format!("DECLARE {name} CURSOR {hold} FOR SELECT id, k FROM {from} LIMIT {BIG_ROWS}")
}

/// 行集合が同じで記録の量だけが違う 2 つの `WITH HOLD` は、記録が大きい側だけが `54000` になる。
#[test]
fn record_size_alone_decides_whether_a_hold_declare_fits() {
    let (engine, _cleanup) = new_core(&[("vb_short", "big", SHORT), ("vb_long", "big", LONG)]);
    let mut c = Conn::new(&engine);
    let all_rows: Vec<(u64, usize)> = (1..=BIG_ROWS).map(|id| (id, big_text_len())).collect();

    // 対照: 記録を取らなければ、長い定義のビューでも行集合は上限に収まる。
    c.ok("BEGIN");
    c.ok(&declare("w", "WITHOUT HOLD", "vb_long"));
    assert_eq!(c.shape("FETCH ALL FROM w"), all_rows);
    c.ok("ROLLBACK");

    c.ok(&declare("s", "WITH HOLD", "vb_short"));
    assert_eq!(c.shape("FETCH ALL FROM s"), all_rows);
    c.ok("CLOSE s");

    assert_eq!(c.code(&declare("l", "WITH HOLD", "vb_long")), "54000");
    assert_eq!(c.code("FETCH 1 FROM l"), "34000");

    // 同じ定義でも行を 1 つ減らせば入る（定義の指紋の上限による `54000` ではない）。
    c.ok("DECLARE l CURSOR WITH HOLD FOR SELECT id, k FROM vb_long LIMIT 7");
    c.ok("CLOSE l");

    // 失敗した宣言は課金を残さない。
    c.ok(&declare("s", "WITH HOLD", "vb_short"));
}

/// 記録の分は、Tx 登録簿にある間も COMMIT で持ち越した後も予算に数えられ、`CLOSE` で空く。
#[test]
fn record_bytes_stay_charged_across_commit_until_close() {
    let (engine, _cleanup) = new_core(&[("vt_short", "tiny", SHORT), ("vt_long", "tiny", LONG)]);
    let fill_txn = declare("f", "WITHOUT HOLD", "big");
    let fill_held = declare("f", "WITH HOLD", "big");

    // 対照: 記録が小さければ、どの位置の宣言も収まる。
    let mut c = Conn::new(&engine);
    c.ok("BEGIN");
    c.ok(&declare("h", "WITH HOLD", "vt_short"));
    c.ok(&fill_txn);
    c.ok("CLOSE f");
    c.ok("COMMIT");
    c.ok("BEGIN");
    c.ok(&fill_txn);
    c.ok("ROLLBACK");
    c.ok(&fill_held);
    c.ok("CLOSE f");
    c.ok("CLOSE h");

    c.ok("BEGIN");
    c.ok(&declare("h", "WITH HOLD", "vt_long"));
    c.ok("SAVEPOINT s");
    assert_eq!(c.code(&fill_txn), "54000");
    c.ok("ROLLBACK TO SAVEPOINT s");
    c.ok("COMMIT");

    c.ok("BEGIN");
    assert_eq!(c.code(&fill_txn), "54000");
    c.ok("ROLLBACK");
    assert_eq!(c.code(&fill_held), "54000");

    assert_eq!(c.shape("FETCH ALL FROM h"), vec![(1, 1)]);
    c.ok("CLOSE h");
    c.ok(&fill_held);
}

/// Tx 登録簿と held 登録簿の記録は合算して判定される。
#[test]
fn records_of_both_registries_are_summed() {
    let (engine, _cleanup) = new_core(&[("vm_a", "tiny", MID), ("vm_b", "tiny", MID)]);
    let fill = declare("f", "WITHOUT HOLD", "big");
    let mut c = Conn::new(&engine);
    c.ok(&declare("a", "WITH HOLD", "vm_a"));

    c.ok("BEGIN");
    // held 側の 1 本だけなら収まる。
    c.ok(&fill);
    c.ok("CLOSE f");
    c.ok(&declare("b", "WITH HOLD", "vm_b"));
    c.ok("SAVEPOINT s");
    assert_eq!(c.code(&fill), "54000");
    c.ok("ROLLBACK TO SAVEPOINT s");
    // held 側を閉じれば、Tx 側の 1 本だけでも収まる。
    c.ok("CLOSE a");
    c.ok(&fill);
    c.ok("CLOSE f");
    c.ok("ROLLBACK");
}
