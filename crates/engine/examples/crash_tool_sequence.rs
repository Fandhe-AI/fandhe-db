//! 採番状態・`operation_id` 台帳のクラッシュ耐性回帰テスト用ツール（TABLE-24 (3)(4)・RECOVER-10〜12・PERSIST-1）。
//! `scripts/crash_test_sequence.sh` から `write` をバックグラウンド起動して SIGKILL し、続けて `verify` で再オープン後の整合を検証する。
//! 公開 API の `EngineCore::execute_sql_in_session`／`execute_sql_in_txn`（production の SQL 表層。採番は `nextval`、台帳は `USING OPERATION_ID`）だけを使う。
//!
//! - `write <db_path>`: 表 `seq_rows (n BIGINT DEFAULT nextval('crash_seq'), via TEXT)` へ `RETURNING n` 付きで 1 行ずつ書く。形は
//!   行 id の `% 3` で決定的（0 = 省略列の `DEFAULT nextval`、1 = VALUES の `nextval`、2 = 明示 Tx）。どれも `USING OPERATION_ID
//!   'seq-<id>'` つき。成功ごとに `COMMITTED op=seq-<id> rows=<total> n=<value>` を flush する（開始同期点と「確認済み commit」の根拠）。
//!   数行ごとに `BEGIN` → `INSERT … nextval` → `ROLLBACK` を挟み、メモリ上の値が永続値より先行した状態を作る（`ROLLEDBACK` はログ専用）。
//! - `verify <db_path>`: 読み取り専用。オラクルは (1) 行 id が 1..=rows で連続、(2) 全行の `n` が非 NULL かつ 1 以上、(3) `n` が行 id の
//!   順に狭義単調増加（二重採番と、再起動後に commit 済みの値以下の払い出しの両方を検出する。TABLE-24 (4)）。ROLLBACK した値の再出現は
//!   オラクルにしない（永続化の約束外。`docs/design/sequence-namespace-and-ledger.md` §11）。
//! - `finish <db_path>`: セットの最後に 1 回（副作用あり）。最後の commit の文を同じテキストで再送して `23505`・行数と最大値が不変、
//!   同じ op で SEQUENCE 名を変えた文が `22023`、新しい id の 1 行がちょうど `max + 1`（再送が値を消費していない）を確かめ、`verify` を再適用する。
//! - `self-check <db_path>`: 負の対照。不正な列（重複・逆順・欠落・NULL）と、DB へ明示値で書いた重複 `n` でオラクルが空振りしないことを確かめる（空の DB パスを渡す）。
//!
//! 段（サブコマンド名の接尾辞で選ぶ）:
//! - `*-identity`（TABLE-24）: `mig_rows (n BIGINT, via TEXT)` を作って開き直し（移行で所有 SEQUENCE が付く）、`id` 省略 INSERT の採番を検証する。
//!   `n` が 1..=行数で連続し、`n` の順に `id` が狭義単調増加すること。`finish-identity` は再送の `23505`・内容違いの `22023` と `max + 1` を確かめる。
//! - `*-copy`（TABLE-24・SQL-80）: `copy_rows (n BIGINT DEFAULT nextval(..), via TEXT)` へ `n` を省いた `COPY FROM STDIN`（1 文 3 行）を書く。
//!   行 id が 1..=行数で連続し、`n` が id の順に狭義単調増加、`via` の 3 行組が全か無か。`finish-copy` は再送 `23505`・内容違い `22023`・`max + 1`。
//! - `*-do`（SQL-68・RLS-10）: `DO` を偶数 k は autocommit、奇数 k は明示 Tx + 証人 `do_w` への `USING OPERATION_ID 'do-<k>'` INSERT で書く。
//!   k ごとに `do_a`・`do_b` が全か無か、適用済みの k が 0 からの連続、奇数 k で台帳・証人・本体が一致、第 2 テナントが不変。
//! - `*-trigger`・`*-generated`・`*-savepoint`（`write-savepoint-pause` を含む）は `mod trigger_fire`・`mod generated`・`mod savepoint` のドキュメントコメントを参照。

use std::io::Write as _;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::Cell;
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

/// write/verify で固定して使うテナント識別子（単一テナントのクラッシュ耐性検証が目的。
/// `crash_tool_unique_index.rs` と同方針）。
// SQL 表層の `CREATE TABLE` は暗黙の `id` を持たない採番方式の表を作る（TABLE-23・Issue #2199）。
// この crash ツールは行 id を行の識別に使う従来方式の契約を検証するため、`CREATE TABLE` を従来方式の
// 表作成へ振り向ける（`LegacyExec`）。
#[path = "../src/test_util/legacy_table.rs"]
mod legacy_table;
use legacy_table::LegacyExec as _;

const CRASH_TOOL_TENANT_ID: &str = "crash-tool-sequence-tenant";
/// 検証対象の表。
const TABLE: &str = "seq_rows";
/// 検証対象の SEQUENCE（昇順・NO CYCLE の既定）。
const SEQ: &str = "crash_seq";
/// 内容不一致プローブ用の SEQUENCE。
const SEQ2: &str = "crash_seq2";
/// `SELECT … LIMIT` の上限。SQL 表層が SELECT の `LIMIT` に課す上限（1..=10000）と同じ。
/// 達したら全件を見られないので fail-closed に拒否する。
const SCAN_LIMIT: u64 = 10_000;
/// write の自走上限（安全弁。通常は SIGKILL で止まるため到達しない）。
const MAX_ROWS: u64 = 500_000;
/// ROLLBACK 値を挟む間隔（行数）。
const ROLLBACK_EVERY: u64 = 4;

fn main() {
    let mut args = std::env::args().skip(1);
    let sub = args.next();
    let path = args.next();
    let stage = args.next();
    let (sub, path) = match (sub, path) {
        (Some(sub), Some(path)) => (sub, path),
        _ => {
            eprintln!(
                "usage: crash_tool_sequence <write|verify|finish|self-check|write-identity|\
                 verify-identity|finish-identity|self-check-identity|write-do|verify-do|finish-do|\
                 self-check-do|write-trigger|verify-trigger|finish-trigger|self-check-trigger|write-savepoint|verify-savepoint|finish-savepoint|\
                 self-check-savepoint|write-savepoint-pause|write-generated|verify-generated|\
                 finish-generated|self-check-generated|write-copy|verify-copy|finish-copy|\
                 self-check-copy> <db_path> [stage]"
            );
            std::process::exit(2);
        }
    };
    let exit_code = match sub.as_str() {
        "write" => run_write(&path),
        "verify" => report(verify_inner(&path)),
        "finish" => report(finish_inner(&path)),
        "self-check" => run_self_check(&path),
        "write-identity" => run_write_identity(&path),
        "verify-identity" => report(identity::verify_inner(&path)),
        "finish-identity" => report(identity::finish_inner(&path)),
        "self-check-identity" => identity::run_self_check(&path),
        "write-do" => run_write_do(&path),
        "verify-do" => report(do_block::verify_inner(&path)),
        "finish-do" => report(do_block::finish_inner(&path)),
        "self-check-do" => do_block::run_self_check(&path),
        "write-trigger" => run_write_trigger(&path),
        "verify-trigger" => report(trigger_fire::verify_inner(&path)),
        "finish-trigger" => report(trigger_fire::finish_inner(&path)),
        "self-check-trigger" => trigger_fire::run_self_check(&path),
        "write-savepoint" => run_write_savepoint(&path),
        "verify-savepoint" => report(savepoint::verify_inner(&path)),
        "finish-savepoint" => report(savepoint::finish_inner(&path)),
        "self-check-savepoint" => savepoint::run_self_check(&path),
        "write-savepoint-pause" => run_write_savepoint_pause(&path, stage.as_deref()),
        "write-copy" => run_write_copy(&path),
        "verify-copy" => report(copy_default::verify_inner(&path)),
        "finish-copy" => report(copy_default::finish_inner(&path)),
        "self-check-copy" => copy_default::run_self_check(&path),
        "write-generated" => run_write_generated(&path),
        "verify-generated" => report(generated::verify_inner(&path)),
        "finish-generated" => report(generated::finish_inner(&path)),
        "self-check-generated" => generated::run_self_check(&path),
        other => {
            eprintln!("ERROR: unknown subcommand: {other}");
            2
        }
    };
    std::process::exit(exit_code);
}

/// `RESULT ok=…` 行を出力して終了コードを返す。
fn report(result: Result<(u64, i64), String>) -> i32 {
    match result {
        Ok((rows, max)) => {
            println!("RESULT ok=true rows={rows} max={max}");
            0
        }
        Err(reason) => {
            println!("RESULT ok=false reason={reason}");
            1
        }
    }
}

fn open_core(path: &str) -> Result<EngineCore, String> {
    let storage = Storage::open(path).map_err(|e| format!("open failed: {e}"))?;
    Ok(EngineCore::from_storage(
        storage,
        Box::new(CpuScalarProvider),
    ))
}

fn tenant_ctx() -> Result<PolicyContext, String> {
    // SQL 表層の INSERT は可視性を `Private` 固定で書くため、両方を許可する
    // （`crash_tool_unique_index.rs` と同じ理由）。
    PolicyContext::with_visibilities(
        CRASH_TOOL_TENANT_ID,
        [Visibility::Public, Visibility::Private],
    )
    .map_err(|e| format!("invalid tenant context: {e}"))
}

/// 既に存在する場合のエラー（`42710`・`42P07`）かどうか。
fn is_already_exists(e: &SqlSurfaceError) -> bool {
    matches!(e.wire_code(), "42710" | "42P07")
}

/// SEQUENCE・表を冪等に作る（既存 DB の再オープン時は重複エラーを無視する）。
fn ensure_schema(core: &EngineCore, ctx: &PolicyContext) -> Result<(), String> {
    let mut session = SessionState::default();
    session.allow_ddl();
    for sql in [
        format!("CREATE SEQUENCE {SEQ}"),
        format!("CREATE SEQUENCE {SEQ2}"),
        format!("CREATE TABLE {TABLE} (n BIGINT DEFAULT nextval('{SEQ}'), via TEXT)"),
    ] {
        match core.execute_sql_in_session_legacy(ctx, &mut session, &sql) {
            Ok(_) => {}
            Err(e) if is_already_exists(&e) => {}
            Err(e) => return Err(format!("ddl failed ({sql}): {e}")),
        }
    }
    Ok(())
}

/// 行 id から決まる書き込みの形。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    /// 省略列の `DEFAULT nextval`。
    Default,
    /// VALUES の `nextval`。
    Values,
    /// `BEGIN` … `COMMIT` の明示トランザクション内の VALUES `nextval`。
    Txn,
}

fn shape_of(id: u64) -> Shape {
    match id % 3 {
        0 => Shape::Default,
        1 => Shape::Values,
        _ => Shape::Txn,
    }
}

/// 行 id の INSERT 文（形ごと。`RETURNING n` と `USING OPERATION_ID` 付き）。再送は同じテキストを
/// 組み立て直すことで再現する。
fn insert_sql(id: u64) -> String {
    match shape_of(id) {
        Shape::Default => format!(
            "INSERT INTO {TABLE} (id, via) VALUES ({id}, 'default') RETURNING n \
             USING OPERATION_ID 'seq-{id}'"
        ),
        // 明示トランザクション形も文面は VALUES 形と同一（BEGIN／COMMIT で包むだけ）。再送時に
        // autocommit で送っても内容照合ハッシュは同じになる。
        Shape::Values | Shape::Txn => format!(
            "INSERT INTO {TABLE} (id, n, via) VALUES ({id}, nextval('{SEQ}'), 'values') \
             RETURNING n USING OPERATION_ID 'seq-{id}'"
        ),
    }
}

/// `RETURNING n` の結果から払い出された値を取り出す。
fn returned_value(outcome: SqlOutcome) -> Result<i64, String> {
    match outcome {
        SqlOutcome::Returning(o) => match o.result.rows.first().and_then(|r| r.cells.first()) {
            Some(Cell::SignedInteger(v)) => Ok(*v),
            other => Err(format!("unexpected RETURNING cell: {other:?}")),
        },
        other => Err(format!("expected RETURNING outcome, got {other:?}")),
    }
}

/// 行 id の INSERT を形どおりに実行し、払い出された値を返す。
fn execute_row(core: &EngineCore, ctx: &PolicyContext, id: u64) -> Result<i64, String> {
    let sql = insert_sql(id);
    let mut session = SessionState::default();
    if shape_of(id) == Shape::Txn {
        let mut txn = core.new_session_transaction();
        let mut value = None;
        for stmt in ["BEGIN", sql.as_str(), "COMMIT"] {
            let out = core
                .execute_sql_in_txn(ctx, &mut session, &mut txn, stmt)
                .map_err(|e| format!("txn statement failed at id={id} ({stmt}): {e}"))?;
            if stmt == sql {
                value = Some(returned_value(out)?);
            }
        }
        value.ok_or_else(|| "txn insert produced no value".to_string())
    } else {
        let out = core
            .execute_sql_in_session_legacy(ctx, &mut session, &sql)
            .map_err(|e| format!("insert failed at id={id}: {e}"))?;
        returned_value(out)
    }
}

/// `BEGIN` → `INSERT … nextval` → `ROLLBACK`。メモリ上の値を永続値より先行させる（ログ専用）。
fn rolled_back_probe(core: &EngineCore, ctx: &PolicyContext, id: u64) -> Result<i64, String> {
    let sql = format!(
        "INSERT INTO {TABLE} (id, n, via) VALUES ({id}, nextval('{SEQ}'), 'rolledback') \
         RETURNING n USING OPERATION_ID 'rb-{id}'"
    );
    let mut session = SessionState::default();
    let mut txn = core.new_session_transaction();
    let mut value = None;
    for stmt in ["BEGIN", sql.as_str(), "ROLLBACK"] {
        let out = core
            .execute_sql_in_txn(ctx, &mut session, &mut txn, stmt)
            .map_err(|e| format!("rollback probe failed at id={id} ({stmt}): {e}"))?;
        if stmt == sql {
            value = Some(returned_value(out)?);
        }
    }
    value.ok_or_else(|| "rollback probe produced no value".to_string())
}

/// 1 行分の `(行 id, n)`。`n` が NULL の行は `None`。
type RowPair = (u64, Option<i64>);

/// 全行を `(id, n)` の id 昇順で読む。`n` が NULL の行は `None`。上限に達したら fail-closed。
fn read_rows(core: &EngineCore, ctx: &PolicyContext) -> Result<Vec<RowPair>, String> {
    let result = core
        .execute_sql(
            ctx,
            &format!("SELECT id, n FROM {TABLE} LIMIT {SCAN_LIMIT}"),
        )
        .map_err(|e| format!("scan failed: {e}"))?;
    if result.rows.len() as u64 >= SCAN_LIMIT {
        return Err(format!(
            "row count reached this tool's scan limit ({SCAN_LIMIT}); reduce the crash \
             test's sets/iterations"
        ));
    }
    let mut rows = Vec::with_capacity(result.rows.len());
    for row in &result.rows {
        let id = row.id;
        let n = match row.cells.get(1) {
            Some(Cell::SignedInteger(v)) => Some(*v),
            Some(Cell::Null) => None,
            other => return Err(format!("unexpected n cell for id={id}: {other:?}")),
        };
        rows.push((id, n));
    }
    rows.sort_unstable();
    Ok(rows)
}

/// オラクル本体（純関数。`self-check` が不正な列で `Err` になることを確かめる）。
/// 戻り値は `(行数, 最大の n)`。
fn check_rows(rows: &[RowPair]) -> Result<(u64, i64), String> {
    if rows.is_empty() {
        return Err("no rows found".to_string());
    }
    let mut prev: Option<i64> = None;
    for (index, (id, n)) in rows.iter().enumerate() {
        let expected = index as u64 + 1;
        if *id != expected {
            return Err(format!(
                "id gap or disorder: expected={expected} actual={id}"
            ));
        }
        let Some(n) = n else {
            return Err(format!("n is NULL at id={id}"));
        };
        if *n < 1 {
            return Err(format!("n={n} is below the sequence start at id={id}"));
        }
        if let Some(p) = prev {
            if *n <= p {
                return Err(format!(
                    "n is not strictly increasing: id={id} n={n} previous={p} \
                     (double allocation or re-issued committed value)"
                ));
            }
        }
        prev = Some(*n);
    }
    Ok((rows.len() as u64, prev.unwrap_or(0)))
}

fn verify_with(core: &EngineCore, ctx: &PolicyContext) -> Result<(u64, i64), String> {
    check_rows(&read_rows(core, ctx)?)
}

fn verify_inner(path: &str) -> Result<(u64, i64), String> {
    let core = open_core(path)?;
    let ctx = tenant_ctx()?;
    verify_with(&core, &ctx)
}

fn run_write(path: &str) -> i32 {
    match write_inner(path) {
        Ok(()) => 0,
        Err(reason) => {
            eprintln!("ERROR: {reason}");
            1
        }
    }
}

fn write_inner(path: &str) -> Result<(), String> {
    let core = open_core(path)?;
    let ctx = tenant_ctx()?;
    ensure_schema(&core, &ctx)?;
    // 再開: 既存行の最大 id の次から続ける（verify が行 id の連続性を保証している）。
    let existing = read_rows(&core, &ctx)?;
    let mut next_id = existing
        .last()
        .map_or(Ok(1), |(id, _)| id.checked_add(1).ok_or("row id overflow"))?;

    let stdout = std::io::stdout();
    let mut handle = stdout.lock();
    for _ in 0..MAX_ROWS {
        if next_id % ROLLBACK_EVERY == 0 {
            let v = rolled_back_probe(&core, &ctx, next_id)?;
            writeln!(handle, "ROLLEDBACK value={v}")
                .map_err(|e| format!("stdout write failed: {e}"))?;
        }
        let value = execute_row(&core, &ctx, next_id)?;
        // 進捗行はスクリプトの同期点なので毎回 flush する。行 id は 1 起点で連続するため
        // `rows` は id と一致する。
        writeln!(
            handle,
            "COMMITTED op=seq-{next_id} rows={next_id} n={value}"
        )
        .map_err(|e| format!("stdout write failed: {e}"))?;
        handle
            .flush()
            .map_err(|e| format!("stdout flush failed: {e}"))?;
        next_id = next_id.checked_add(1).ok_or("row id overflow")?;
        // 意図的なスロットリング: 累積行数が `SCAN_LIMIT` に達する前に SIGKILL されるようにする
        // （`crash_tool_unique_index.rs` と同方針）。
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
    Ok(())
}

/// 最後の commit を再送し、内容不一致を拒否させ、新しい 1 行を書いて値の消費の有無を確かめる。
fn finish_inner(path: &str) -> Result<(u64, i64), String> {
    let core = open_core(path)?;
    let ctx = tenant_ctx()?;
    let (rows, max) = verify_with(&core, &ctx)?;
    let last_id = rows;

    // (i) 同じ op・同じ内容の再送は台帳が拒否する（再実行も採番もしない）。
    let mut session = SessionState::default();
    match core.execute_sql_in_session_legacy(&ctx, &mut session, &insert_sql(last_id)) {
        Err(SqlSurfaceError::DuplicateOperationId) => {}
        Err(e) => {
            return Err(format!(
                "resend failed with an unexpected error (expected DuplicateOperationId): {e}"
            ))
        }
        Ok(_) => return Err("resend of a committed operation_id was wrongly accepted".to_string()),
    }
    let after = verify_with(&core, &ctx)?;
    if after != (rows, max) {
        return Err(format!(
            "resend changed the table: before=({rows},{max}) after=({},{})",
            after.0, after.1
        ));
    }

    // (ii) 同じ op で SEQUENCE 名を変えた文は内容不一致（採番前に拒否される）。
    let mismatch = format!(
        "INSERT INTO {TABLE} (id, n, via) VALUES ({last_id}, nextval('{SEQ2}'), 'values') \
         RETURNING n USING OPERATION_ID 'seq-{last_id}'"
    );
    match core.execute_sql_in_session_legacy(&ctx, &mut session, &mismatch) {
        Err(SqlSurfaceError::OperationIdContentMismatch) => {}
        Err(e) => {
            return Err(format!(
                "mismatch probe failed with an unexpected error (expected \
                 OperationIdContentMismatch): {e}"
            ))
        }
        Ok(_) => return Err("mismatch probe was wrongly accepted".to_string()),
    }

    // (ii-b) 内容不一致の文が参照した SEQUENCE も消費されていない（SEQ2 は finish でしか使わず、
    // 内容照合前に払い出していれば初期値 1 を飛ばす）。新しい op で払い出して 1 を確認する。
    let probe2_id = last_id.checked_add(1).ok_or("row id overflow")?;
    let probe2_sql = format!(
        "INSERT INTO {TABLE} (id, n, via) VALUES ({probe2_id}, nextval('{SEQ2}'), 'probe2') \
         RETURNING n USING OPERATION_ID 'seq-probe2-{probe2_id}'"
    );
    let mut txn = core.new_session_transaction();
    let mut v2 = None;
    for stmt in ["BEGIN", probe2_sql.as_str(), "ROLLBACK"] {
        let out = core
            .execute_sql_in_txn(&ctx, &mut session, &mut txn, stmt)
            .map_err(|e| format!("seq2 probe failed ({stmt}): {e}"))?;
        if stmt == probe2_sql {
            v2 = Some(returned_value(out)?);
        }
    }
    if v2 != Some(1) {
        return Err(format!(
            "{SEQ2} first value is {v2:?}, expected 1 (a mismatch-rejected statement consumed a value)"
        ));
    }

    // (iii) 新しい id で VALUES 形を書く。(i)(ii) が値を消費していなければ、値はちょうど max + 1
    // （再起動直後のプロセスなので、メモリ上の先行払い出しは無い）。
    let new_id = last_id.checked_add(1).ok_or("row id overflow")?;
    let out = core
        .execute_sql_in_session_legacy(
            &ctx,
            &mut session,
            &format!(
                "INSERT INTO {TABLE} (id, n, via) VALUES ({new_id}, nextval('{SEQ}'), 'finish') \
                 RETURNING n USING OPERATION_ID 'seq-finish-{new_id}'"
            ),
        )
        .map_err(|e| format!("finish insert failed: {e}"))?;
    let value = returned_value(out)?;
    let expected = max.checked_add(1).ok_or("value overflow")?;
    if value != expected {
        return Err(format!(
            "next value after resend/mismatch probes is {value}, expected {expected} \
             (a rejected statement consumed a value, or a committed value was re-issued)"
        ));
    }
    verify_with(&core, &ctx)
}

/// 負の対照。オラクルが不正な状態を検出できる（`ok=false` を返す）ことを確かめる。
fn run_self_check(path: &str) -> i32 {
    match self_check_inner(path) {
        Ok(()) => {
            println!("SELF-CHECK ok=true");
            0
        }
        Err(reason) => {
            println!("SELF-CHECK ok=false reason={reason}");
            1
        }
    }
}

fn self_check_inner(path: &str) -> Result<(), String> {
    // 純関数: 不正な列はすべて拒否され、正しい列は受理される。
    let bad: [(&str, Vec<RowPair>); 6] = [
        ("empty", vec![]),
        ("duplicate n", vec![(1, Some(3)), (2, Some(3))]),
        ("reversed n", vec![(1, Some(5)), (2, Some(2))]),
        ("id gap", vec![(1, Some(1)), (3, Some(2))]),
        ("null n", vec![(1, Some(1)), (2, None)]),
        ("zero n", vec![(1, Some(0))]),
    ];
    for (label, rows) in &bad {
        if check_rows(rows).is_ok() {
            return Err(format!("oracle accepted a bad sequence: {label}"));
        }
    }
    // 欠番（n の飛び）は正当（ROLLBACK・失敗した文の欠番）。
    if check_rows(&[(1, Some(1)), (2, Some(7))]) != Ok((2, 7)) {
        return Err("oracle rejected a valid gapped sequence".to_string());
    }
    // DB 経由: 明示値で重複 n を書くと、verify 本体が検出する。
    let core = open_core(path)?;
    let ctx = tenant_ctx()?;
    ensure_schema(&core, &ctx)?;
    let mut session = SessionState::default();
    for (id, n) in [(1u64, 5i64), (2, 5)] {
        core.execute_sql_in_session_legacy(
            &ctx,
            &mut session,
            &format!(
                "INSERT INTO {TABLE} (id, n, via) VALUES ({id}, {n}, 'selfcheck') \
                 USING OPERATION_ID 'selfcheck-{id}'"
            ),
        )
        .map_err(|e| format!("self-check insert failed: {e}"))?;
    }
    if verify_with(&core, &ctx).is_ok() {
        return Err("oracle accepted a duplicated n written to the database".to_string());
    }
    Ok(())
}
/// Issue #1700 の migrated-id モード（`id` を省略した INSERT の採番）。既存モードの表・SEQUENCE とは
/// 独立した表 `mig_rows` を使う（同じ DB パスで両モードを混ぜない。スクリプトはモードごとに新規 DB）。
mod identity {
    use super::*;

    /// 検証対象の表（従来方式で作り、開き直しの移行で所有 SEQUENCE を持つ）。
    const MIG_TABLE: &str = "mig_rows";
    /// 文の形のサイクル長（文の通し番号 `% 4`）。
    const SHAPES: u64 = 4;

    /// 開く（開く時点の移行を走らせるため `EngineCore::open` を使う）。
    fn open(path: &str) -> Result<EngineCore, String> {
        EngineCore::open(path).map_err(|e| format!("open failed: {e}"))
    }

    /// 表を従来方式で冪等に作り、いったん閉じて開き直す（移行 2 段目で所有 SEQUENCE が付く）。
    fn open_ready(path: &str) -> Result<EngineCore, String> {
        {
            let core = open(path)?;
            let ctx = tenant_ctx()?;
            let mut session = SessionState::default();
            session.allow_ddl();
            let sql = format!("CREATE TABLE {MIG_TABLE} (n BIGINT, via TEXT)");
            match core.execute_sql_in_session_legacy(&ctx, &mut session, &sql) {
                Ok(_) => {}
                Err(e) if is_already_exists(&e) => {}
                Err(e) => return Err(format!("ddl failed ({sql}): {e}")),
            }
        }
        open(path)
    }

    /// 文の通し番号（0 始まり）から、その文の行数と、明示トランザクションで包むか。
    /// 行番号 `first_n` は 1 文あたり 1〜3 ずつ進み剰余が偏るため、形は通し番号で選ぶ
    /// （全 4 形に到達する）。復旧後も `statements` が文境界から通し番号を再構成する。
    fn shape_of(stmt_idx: u64) -> (u64, bool) {
        match stmt_idx % SHAPES {
            0 => (2, false),
            1 => (3, false),
            2 => (1, true),
            _ => (1, false),
        }
    }

    /// `upto_rows` 行目までを覆う文の列 `(first_n, 行数, 明示 txn か)`（文は 1 から始まり、前の文の
    /// 次の `n` から続く）。
    fn statements(upto_rows: u64) -> Vec<(u64, u64, bool)> {
        let mut out = Vec::new();
        let mut first = 1u64;
        let mut idx = 0u64;
        while first <= upto_rows {
            let (len, txn) = shape_of(idx);
            out.push((first, len, txn));
            first += len;
            idx += 1;
        }
        out
    }

    /// 文の INSERT（`id` 省略・`RETURNING id`・`USING OPERATION_ID`）。再送は同じテキストの組み直し。
    fn insert_sql(first_n: u64, len: u64, via: &str) -> String {
        let values: Vec<String> = (0..len)
            .map(|i| format!("({}, '{via}')", first_n + i))
            .collect();
        format!(
            "INSERT INTO {MIG_TABLE} (n, via) VALUES {} RETURNING id \
             USING OPERATION_ID 'mig-{first_n}'",
            values.join(", ")
        )
    }

    /// `RETURNING id` の全行の `id`。
    fn returned_ids(outcome: SqlOutcome) -> Result<Vec<u64>, String> {
        match outcome {
            SqlOutcome::Returning(o) => o
                .result
                .rows
                .iter()
                .map(|r| match r.cells.first() {
                    Some(Cell::Integer(v)) => Ok(*v),
                    other => Err(format!("unexpected RETURNING cell: {other:?}")),
                })
                .collect(),
            other => Err(format!("expected RETURNING outcome, got {other:?}")),
        }
    }

    fn execute_statement(
        core: &EngineCore,
        ctx: &PolicyContext,
        first_n: u64,
        len: u64,
        txn_wrapped: bool,
    ) -> Result<Vec<u64>, String> {
        let sql = insert_sql(first_n, len, "ident");
        let mut session = SessionState::default();
        if txn_wrapped {
            let mut txn = core.new_session_transaction();
            let mut ids = None;
            for stmt in ["BEGIN", sql.as_str(), "COMMIT"] {
                let out = core
                    .execute_sql_in_txn(ctx, &mut session, &mut txn, stmt)
                    .map_err(|e| format!("txn statement failed at n={first_n} ({stmt}): {e}"))?;
                if stmt == sql {
                    ids = Some(returned_ids(out)?);
                }
            }
            ids.ok_or_else(|| "txn insert produced no ids".to_string())
        } else {
            let out = core
                .execute_sql_in_session_legacy(ctx, &mut session, &sql)
                .map_err(|e| format!("insert failed at n={first_n}: {e}"))?;
            returned_ids(out)
        }
    }

    /// `BEGIN` → `id` 省略 INSERT → `ROLLBACK`（メモリ上の採番状態を永続値より先行させる。ログ専用）。
    fn rolled_back_probe(
        core: &EngineCore,
        ctx: &PolicyContext,
        first_n: u64,
    ) -> Result<u64, String> {
        let sql = format!(
            "INSERT INTO {MIG_TABLE} (n, via) VALUES (0, 'rolledback') RETURNING id \
             USING OPERATION_ID 'mig-rb-{first_n}'"
        );
        let mut session = SessionState::default();
        let mut txn = core.new_session_transaction();
        let mut id = None;
        for stmt in ["BEGIN", sql.as_str(), "ROLLBACK"] {
            let out = core
                .execute_sql_in_txn(ctx, &mut session, &mut txn, stmt)
                .map_err(|e| format!("rollback probe failed at n={first_n} ({stmt}): {e}"))?;
            if stmt == sql {
                id = returned_ids(out)?.first().copied();
            }
        }
        id.ok_or_else(|| "rollback probe produced no id".to_string())
    }

    /// 1 行分の `(id, n)`。
    type Pair = (u64, i64);

    fn read_rows(core: &EngineCore, ctx: &PolicyContext) -> Result<Vec<Pair>, String> {
        let result = core
            .execute_sql(
                ctx,
                &format!("SELECT id, n FROM {MIG_TABLE} LIMIT {SCAN_LIMIT}"),
            )
            .map_err(|e| format!("scan failed: {e}"))?;
        if result.rows.len() as u64 >= SCAN_LIMIT {
            return Err(format!(
                "row count reached this tool's scan limit ({SCAN_LIMIT}); reduce the crash \
                 test's sets/iterations"
            ));
        }
        let mut rows = Vec::with_capacity(result.rows.len());
        for row in &result.rows {
            match row.cells.get(1) {
                Some(Cell::SignedInteger(n)) => rows.push((row.id, *n)),
                other => return Err(format!("unexpected n cell for id={}: {other:?}", row.id)),
            }
        }
        Ok(rows)
    }

    /// `n` の順に並べ、`n` が 1..=行数で連続し、`id` が 1 以上で狭義単調増加であることを確かめる
    /// （文の境界の検査は含まない）。戻り値は `n` 順の `(id, n)`。
    fn check_order(rows: &[Pair]) -> Result<Vec<Pair>, String> {
        if rows.is_empty() {
            return Err("no rows found".to_string());
        }
        let mut by_n: Vec<Pair> = rows.to_vec();
        by_n.sort_unstable_by_key(|(_, n)| *n);
        let mut prev_id: Option<u64> = None;
        for (index, (id, n)) in by_n.iter().enumerate() {
            let expected = index as i64 + 1;
            if *n != expected {
                return Err(format!(
                    "n gap or duplicate (a partial statement or lost row): \
                     expected={expected} actual={n}"
                ));
            }
            if *id < 1 {
                return Err(format!("id={id} is below the sequence start at n={n}"));
            }
            if let Some(p) = prev_id {
                if *id <= p {
                    return Err(format!(
                        "id is not strictly increasing in n order: n={n} id={id} previous={p} \
                         (double allocation or re-issued committed value)"
                    ));
                }
            }
            prev_id = Some(*id);
        }
        Ok(by_n)
    }

    /// オラクル本体（純関数）。戻り値は `(行数, 最大の id)`。
    pub(super) fn check_rows(rows: &[Pair]) -> Result<(u64, i64), String> {
        let by_n = check_order(rows)?;
        let total = by_n.len() as u64;
        if !statements(total)
            .last()
            .is_some_and(|(first, len, _)| first + len - 1 == total)
        {
            return Err(format!("row count {total} is not a statement boundary"));
        }
        let max = by_n.last().map_or(0, |(id, _)| *id);
        let max = i64::try_from(max).map_err(|_| "id overflow".to_string())?;
        Ok((total, max))
    }

    fn verify_with(core: &EngineCore, ctx: &PolicyContext) -> Result<(u64, i64), String> {
        check_rows(&read_rows(core, ctx)?)
    }

    pub(super) fn verify_inner(path: &str) -> Result<(u64, i64), String> {
        let core = open(path)?;
        let ctx = tenant_ctx()?;
        verify_with(&core, &ctx)
    }

    pub(super) fn write_inner(path: &str) -> Result<(), String> {
        let core = open_ready(path)?;
        let ctx = tenant_ctx()?;
        let existing = read_rows(&core, &ctx)?;
        // 再開: 既存の行数の次の `n` から続ける（verify が文の境界を保証している）。
        let first_idx = u64::try_from(statements(u64::try_from(existing.len()).unwrap_or(0)).len())
            .map_err(|_| "statement count overflow".to_string())?;
        let mut next_n = u64::try_from(existing.len())
            .map_err(|_| "row count overflow".to_string())?
            .checked_add(1)
            .ok_or("n overflow")?;
        let stdout = std::io::stdout();
        let mut handle = stdout.lock();
        for stmt_idx in first_idx..first_idx.saturating_add(MAX_ROWS) {
            let (len, txn_wrapped) = shape_of(stmt_idx);
            if next_n % ROLLBACK_EVERY == 0 {
                let id = rolled_back_probe(&core, &ctx, next_n)?;
                writeln!(handle, "ROLLEDBACK id={id}")
                    .map_err(|e| format!("stdout write failed: {e}"))?;
            }
            let ids = execute_statement(&core, &ctx, next_n, len, txn_wrapped)?;
            let last_id = ids.last().copied().ok_or("statement returned no ids")?;
            let total = next_n + len - 1;
            writeln!(handle, "COMMITTED op=mig-{next_n} rows={total} n={last_id}")
                .map_err(|e| format!("stdout write failed: {e}"))?;
            handle
                .flush()
                .map_err(|e| format!("stdout flush failed: {e}"))?;
            next_n = total.checked_add(1).ok_or("n overflow")?;
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        Ok(())
    }

    pub(super) fn finish_inner(path: &str) -> Result<(u64, i64), String> {
        let core = open(path)?;
        let ctx = tenant_ctx()?;
        let (rows, max) = verify_with(&core, &ctx)?;
        let (first, len, _) = *statements(rows).last().ok_or("no statements")?;

        // (i) 同じ op・同じ内容の再送は台帳が拒否する（再実行も採番もしない）。
        let mut session = SessionState::default();
        match core.execute_sql_in_session_legacy(
            &ctx,
            &mut session,
            &insert_sql(first, len, "ident"),
        ) {
            Err(SqlSurfaceError::DuplicateOperationId) => {}
            Err(e) => {
                return Err(format!(
                    "resend failed with an unexpected error (expected DuplicateOperationId): {e}"
                ))
            }
            Ok(_) => return Err("resend of a committed operation_id was wrongly accepted".into()),
        }
        let after = verify_with(&core, &ctx)?;
        if after != (rows, max) {
            return Err(format!(
                "resend changed the table: before=({rows},{max}) after=({},{})",
                after.0, after.1
            ));
        }
        // (ii) 内容を変えた再送は内容不一致（採番前に拒否される）。
        match core.execute_sql_in_session_legacy(
            &ctx,
            &mut session,
            &insert_sql(first, len, "changed"),
        ) {
            Err(SqlSurfaceError::OperationIdContentMismatch) => {}
            Err(e) => {
                return Err(format!(
                    "mismatch probe failed with an unexpected error (expected \
                     OperationIdContentMismatch): {e}"
                ))
            }
            Ok(_) => return Err("mismatch probe was wrongly accepted".to_string()),
        }
        // (iii) 新しい op の 1 行はちょうど max + 1（再起動直後のプロセスで、再送が値を消費していない）。
        let new_n = rows.checked_add(1).ok_or("n overflow")?;
        let out = core
            .execute_sql_in_session_legacy(
                &ctx,
                &mut session,
                &format!(
                    "INSERT INTO {MIG_TABLE} (n, via) VALUES ({new_n}, 'finish') RETURNING id \
                     USING OPERATION_ID 'mig-finish-{new_n}'"
                ),
            )
            .map_err(|e| format!("finish insert failed: {e}"))?;
        let ids = returned_ids(out)?;
        let expected = u64::try_from(max)
            .map_err(|_| "max overflow".to_string())?
            .checked_add(1)
            .ok_or("id overflow")?;
        if ids != vec![expected] {
            return Err(format!(
                "next id after resend/mismatch probes is {ids:?}, expected {expected} \
                 (a rejected statement consumed a value, or a committed value was re-issued)"
            ));
        }
        // 1 行追加した状態は文の境界とは限らないため、`n` と `id` の順序だけを再確認する。
        let by_n = check_order(&read_rows(&core, &ctx)?)?;
        let max_after = by_n.last().map_or(0, |(id, _)| *id);
        Ok((
            by_n.len() as u64,
            i64::try_from(max_after).map_err(|_| "id overflow".to_string())?,
        ))
    }

    pub(super) fn run_self_check(path: &str) -> i32 {
        match self_check_inner(path) {
            Ok(()) => {
                println!("SELF-CHECK ok=true");
                0
            }
            Err(reason) => {
                println!("SELF-CHECK ok=false reason={reason}");
                1
            }
        }
    }

    fn self_check_inner(path: &str) -> Result<(), String> {
        let bad: [(&str, Vec<Pair>); 6] = [
            ("empty", vec![]),
            ("duplicate id", vec![(1, 1), (1, 2)]),
            ("reversed id", vec![(5, 1), (2, 2)]),
            ("n gap", vec![(1, 1), (2, 3)]),
            ("zero id", vec![(0, 1)]),
            // n=1 だけでは、2 行の文（first_n=1）の途中で終わっている。
            ("partial statement", vec![(1, 1)]),
        ];
        for (label, rows) in &bad {
            if check_rows(rows).is_ok() {
                return Err(format!("oracle accepted a bad sequence: {label}"));
            }
        }
        // 欠番（id の飛び）は正当（ROLLBACK・失敗した文の欠番）。n=1..=2 は 2 行の文の境界。
        if check_rows(&[(1, 1), (4, 2)]) != Ok((2, 4)) {
            return Err("oracle rejected a valid gapped sequence".to_string());
        }
        // DB 経由: 逆順の id を明示して書くと verify 本体が検出する。
        let core = open_ready(path)?;
        let ctx = tenant_ctx()?;
        let mut session = SessionState::default();
        core.execute_sql_in_session_legacy(
            &ctx,
            &mut session,
            &format!(
                "INSERT INTO {MIG_TABLE} (id, n, via) \
                 VALUES (5, 1, 'selfcheck'), (2, 2, 'selfcheck') \
                 USING OPERATION_ID 'mig-selfcheck-1'"
            ),
        )
        .map_err(|e| format!("self-check insert failed: {e}"))?;
        if verify_with(&core, &ctx).is_ok() {
            return Err("oracle accepted reversed ids written to the database".to_string());
        }
        Ok(())
    }
}

fn run_write_identity(path: &str) -> i32 {
    match identity::write_inner(path) {
        Ok(()) => 0,
        Err(reason) => {
            eprintln!("ERROR: {reason}");
            1
        }
    }
}
/// Issue #2229（SQL-68・RLS-10・RECOVER-11・RECOVER-12）の `DO` ブロックの段（`*-do` サブコマンド）。
///
/// `DO` の本体（複数表への INSERT）が「全か無か」で永続化され、明示 Tx で `USING OPERATION_ID` 付きの
/// 証人 INSERT と同じコミットに載せた場合は台帳と本体の書き込みが原子的であることを、SIGKILL 後の
/// 再オープンで検証する。`DO` 自体は `USING OPERATION_ID` を受理しない（`0A000`）ため、台帳の鍵は
/// 証人表 `do_w` への INSERT が担う（設計記録 `docs/design/plpgsql-subset.md` 「Issue #2229 追記」）。
mod do_block {
    use super::*;

    /// 本体が 3 行を書く表（`k` = 反復番号、`j` = 1..=3）。
    const TABLE_A: &str = "do_a";
    /// 本体が 1 行を書く表（`k` ごとにちょうど 1 行）。
    const TABLE_B: &str = "do_b";
    /// 証人表（奇数 `k` の明示 Tx で `USING OPERATION_ID 'do-<k>'` と一緒に書く）。
    const TABLE_W: &str = "do_w";
    /// 不干渉確認用の第 2 テナント。
    const OTHER_TENANT: &str = "crash-tool-sequence-other";
    /// 第 2 テナントの種行の `k`（反復番号とは重ならない負値）。
    const SEED_K: i64 = -1;
    /// 1 反復が `do_a` に書く行数。
    const ROWS_PER_K: u64 = 3;

    fn other_ctx() -> Result<PolicyContext, String> {
        PolicyContext::with_visibilities(OTHER_TENANT, [Visibility::Public, Visibility::Private])
            .map_err(|e| format!("invalid tenant context: {e}"))
    }

    /// 表と第 2 テナントの種行を冪等に用意する（再オープン時は重複エラー・既存の種行を無視する）。
    fn ensure_schema(core: &EngineCore) -> Result<(), String> {
        let ctx = tenant_ctx()?;
        let mut session = SessionState::default();
        session.allow_ddl();
        for sql in [
            format!("CREATE TABLE {TABLE_A} (k BIGINT, j INTEGER)"),
            format!("CREATE TABLE {TABLE_B} (k BIGINT)"),
            format!("CREATE TABLE {TABLE_W} (k BIGINT)"),
        ] {
            match core.execute_sql_in_session(&ctx, &mut session, &sql) {
                Ok(_) => {}
                Err(e) if is_already_exists(&e) => {}
                Err(e) => return Err(format!("ddl failed ({sql}): {e}")),
            }
        }
        let other = other_ctx()?;
        let seeded = read_i64(
            core,
            &other,
            &format!("SELECT k FROM {TABLE_A} LIMIT {SCAN_LIMIT}"),
        )?;
        if seeded.is_empty() {
            let mut s = SessionState::default();
            core.execute_sql_in_session(
                &other,
                &mut s,
                &format!("INSERT INTO {TABLE_A} (k, j) VALUES ({SEED_K}, 0)"),
            )
            .map_err(|e| format!("seed failed: {e}"))?;
        }
        Ok(())
    }

    fn cell_i64(cell: Option<&Cell>) -> Result<i64, String> {
        match cell {
            Some(Cell::SignedInteger(v)) => Ok(*v),
            Some(Cell::Integer(v)) => i64::try_from(*v).map_err(|_| "cell overflow".to_string()),
            other => Err(format!("unexpected cell: {other:?}")),
        }
    }

    /// 1 列目の整数を全件読む（`SCAN_LIMIT` へ達したら全件を見られないため fail-closed）。
    fn read_i64(core: &EngineCore, ctx: &PolicyContext, sql: &str) -> Result<Vec<i64>, String> {
        let r = core
            .execute_sql(ctx, sql)
            .map_err(|e| format!("scan failed ({sql}): {e}"))?;
        if r.rows.len() as u64 >= SCAN_LIMIT {
            return Err(format!(
                "scan limit ({SCAN_LIMIT}) reached; reduce sets/iterations"
            ));
        }
        r.rows
            .iter()
            .map(|row| cell_i64(row.cells.first()))
            .collect()
    }

    /// 反復 `k` の `DO` 文（本体の文字列へはツール内部の整数だけを埋め込む）。
    fn do_sql(k: u64) -> String {
        format!(
            "DO 'BEGIN INSERT INTO {TABLE_A} (k, j) VALUES ({k}, 1); \
             INSERT INTO {TABLE_A} (k, j) VALUES ({k}, 2); \
             INSERT INTO {TABLE_A} (k, j) VALUES ({k}, 3); \
             INSERT INTO {TABLE_B} (k) VALUES ({k}); END'"
        )
    }

    fn witness_sql(k: u64) -> String {
        format!("INSERT INTO {TABLE_W} (k) VALUES ({k}) USING OPERATION_ID 'do-{k}'")
    }

    /// 反復 `k` を適用する。偶数は autocommit の `DO`、奇数は明示 Tx の `DO` + 証人 INSERT。
    fn apply_k(core: &EngineCore, ctx: &PolicyContext, k: u64) -> Result<(), String> {
        let mut session = SessionState::default();
        if k.is_multiple_of(2) {
            core.execute_sql_in_session(ctx, &mut session, &do_sql(k))
                .map_err(|e| format!("do failed at k={k}: {e}"))?;
        } else {
            let mut txn = core.new_session_transaction();
            for stmt in [
                "BEGIN".to_string(),
                do_sql(k),
                witness_sql(k),
                "COMMIT".to_string(),
            ] {
                core.execute_sql_in_txn(ctx, &mut session, &mut txn, &stmt)
                    .map_err(|e| format!("txn statement failed at k={k}: {e}"))?;
            }
        }
        Ok(())
    }

    /// オラクル本体（純関数）。`a` = `do_a` の `(k, j)`、`b` = `do_b` の `k`、`w` = `do_w` の `k`、
    /// `ledger` = 台帳に記録済みの `k`。戻り値は `(do_a の行数, 適用済みの k の個数)`。
    pub(super) fn check_state(
        a: &[(i64, i64)],
        b: &[i64],
        w: &[i64],
        ledger: &[i64],
    ) -> Result<(u64, i64), String> {
        use std::collections::BTreeMap;
        let mut per_k: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
        for (k, j) in a {
            per_k.entry(*k).or_default().push(*j);
        }
        let mut per_b: BTreeMap<i64, u64> = BTreeMap::new();
        for k in b {
            *per_b.entry(*k).or_default() += 1;
        }
        // (1) 全か無か: do_a がちょうど j=1..=3 ⟺ do_b がちょうど 1 行。
        for (k, js) in &per_k {
            let mut js = js.clone();
            js.sort_unstable();
            if js != [1, 2, 3] {
                return Err(format!("partial do_a rows at k={k} (count={})", js.len()));
            }
            if per_b.get(k) != Some(&1) {
                return Err(format!("do_a without exactly one do_b row at k={k}"));
            }
        }
        if let Some(k) = per_b.keys().find(|k| !per_k.contains_key(k)) {
            return Err(format!("do_b row without do_a rows at k={k}"));
        }
        // (2) 適用済みの k は 0 から連続する接頭辞。
        let applied = i64::try_from(per_k.len()).map_err(|_| "overflow".to_string())?;
        if per_k.keys().copied().ne(0..applied) {
            return Err("applied k values are not a contiguous prefix from 0".to_string());
        }
        // (3) 台帳・証人・本体の書き込みが一致する（奇数 k のみ）。
        for k in 0..applied {
            let witnessed = w.iter().filter(|x| **x == k).count();
            let recorded = ledger.contains(&k);
            let expect = k % 2 == 1;
            if witnessed != usize::from(expect) || recorded != expect {
                return Err(format!(
                    "ledger/witness/body mismatch at k={k} (witness={witnessed}, recorded={recorded})"
                ));
            }
        }
        if w.iter().chain(ledger).any(|k| *k >= applied || *k < 0) {
            return Err("witness or ledger entry without an applied body".to_string());
        }
        let rows = u64::try_from(applied).map_err(|_| "overflow".to_string())? * ROWS_PER_K;
        Ok((rows, applied))
    }

    fn read_a(core: &EngineCore, ctx: &PolicyContext) -> Result<Vec<(i64, i64)>, String> {
        let r = core
            .execute_sql(
                ctx,
                &format!("SELECT k, j FROM {TABLE_A} LIMIT {SCAN_LIMIT}"),
            )
            .map_err(|e| format!("scan failed: {e}"))?;
        if r.rows.len() as u64 >= SCAN_LIMIT {
            return Err(format!(
                "scan limit ({SCAN_LIMIT}) reached; reduce sets/iterations"
            ));
        }
        r.rows
            .iter()
            .map(|row| Ok((cell_i64(row.cells.first())?, cell_i64(row.cells.get(1))?)))
            .collect()
    }

    fn recorded(core: &EngineCore, ctx: &PolicyContext, k: i64) -> Result<bool, String> {
        use engine::recovery::ledger::LedgerLookup;
        use engine::recovery::required_op_id::OperationId;
        let op = OperationId::parse(&format!("do-{k}")).map_err(|e| format!("op id: {e:?}"))?;
        match core.operation_recorded(ctx, TABLE_W, &op) {
            Ok(LedgerLookup::Recorded) => Ok(true),
            Ok(LedgerLookup::NotRecorded) => Ok(false),
            Ok(LedgerLookup::NoLedger) => Err("ledger unavailable".to_string()),
            Err(e) => Err(format!("ledger lookup failed: {e}")),
        }
    }

    fn verify_with(core: &EngineCore, ctx: &PolicyContext) -> Result<(u64, i64), String> {
        // 書き込みが走っていない前提（kill 後・finish 中）の連続 read。
        let a_all = read_a(core, ctx)?;
        let b_all = read_i64(
            core,
            ctx,
            &format!("SELECT k FROM {TABLE_B} LIMIT {SCAN_LIMIT}"),
        )?;
        let w_all = read_i64(
            core,
            ctx,
            &format!("SELECT k FROM {TABLE_W} LIMIT {SCAN_LIMIT}"),
        )?;
        // 台帳は奇数 k を、適用済みの個数 + 2 まで探る（未適用の k が記録されていれば検出する）。
        let probe_to = i64::try_from(a_all.len() as u64 / ROWS_PER_K + 2)
            .map_err(|_| "overflow".to_string())?;
        let mut ledger = Vec::new();
        for k in (1..probe_to).step_by(2) {
            if recorded(core, ctx, k)? {
                ledger.push(k);
            }
        }
        let state = check_state(&a_all, &b_all, &w_all, &ledger)?;
        // (4) 第 2 テナントは種行のまま、台帳に do-* が載っていない。
        let other = other_ctx()?;
        let seen = read_i64(
            core,
            &other,
            &format!("SELECT k FROM {TABLE_A} LIMIT {SCAN_LIMIT}"),
        )?;
        if seen != [SEED_K] {
            return Err(format!("other tenant rows changed (count={})", seen.len()));
        }
        for k in 0..probe_to {
            if recorded(core, &other, k)? {
                return Err("other tenant ledger holds a do-* entry".to_string());
            }
        }
        Ok(state)
    }

    pub(super) fn verify_inner(path: &str) -> Result<(u64, i64), String> {
        let core = open_core(path)?;
        verify_with(&core, &tenant_ctx()?)
    }

    pub(super) fn write_inner(path: &str) -> Result<(), String> {
        let core = open_core(path)?;
        ensure_schema(&core)?;
        let ctx = tenant_ctx()?;
        // 再開: verify が接頭辞を保証しているため、既存の行数から次の k を決める。
        let first = u64::try_from(read_a(&core, &ctx)?.len())
            .map_err(|_| "overflow".to_string())?
            / ROWS_PER_K;
        let stdout = std::io::stdout();
        let mut handle = stdout.lock();
        for k in first..first.saturating_add(MAX_ROWS) {
            apply_k(&core, &ctx, k)?;
            let total = (k + 1) * ROWS_PER_K;
            writeln!(handle, "COMMITTED op=do-{k} rows={total} n={}", k + 1)
                .map_err(|e| format!("stdout write failed: {e}"))?;
            handle
                .flush()
                .map_err(|e| format!("stdout flush failed: {e}"))?;
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        Ok(())
    }

    pub(super) fn finish_inner(path: &str) -> Result<(u64, i64), String> {
        let core = open_core(path)?;
        ensure_schema(&core)?;
        let ctx = tenant_ctx()?;
        let (mut rows, mut max) = verify_with(&core, &ctx)?;
        // 再送対象の奇数 k が無いほど短い実行でも検証が空振りしないよう、足りない分を適用する。
        while max < 2 {
            apply_k(
                &core,
                &ctx,
                u64::try_from(max).map_err(|_| "overflow".to_string())?,
            )?;
            (rows, max) = verify_with(&core, &ctx)?;
        }
        let applied = u64::try_from(max).map_err(|_| "overflow".to_string())?;
        let last_odd = if (applied - 1) % 2 == 1 {
            applied - 1
        } else {
            applied - 2
        };

        // (i) 順序 B（DO が先、続く証人 INSERT が台帳で拒否される）の再送は全体が破棄される。
        let mut session = SessionState::default();
        let mut txn = core.new_session_transaction();
        core.execute_sql_in_txn(&ctx, &mut session, &mut txn, "BEGIN")
            .map_err(|e| format!("begin failed: {e}"))?;
        core.execute_sql_in_txn(&ctx, &mut session, &mut txn, &do_sql(last_odd))
            .map_err(|e| format!("resend do failed: {e}"))?;
        match core.execute_sql_in_txn(&ctx, &mut session, &mut txn, &witness_sql(last_odd)) {
            Err(SqlSurfaceError::DuplicateOperationId) => {}
            Err(e) => return Err(format!("resend failed with an unexpected error: {e}")),
            Ok(_) => return Err("resend of a committed operation_id was wrongly accepted".into()),
        }
        core.execute_sql_in_txn(&ctx, &mut session, &mut txn, "ROLLBACK")
            .map_err(|e| format!("rollback failed: {e}"))?;
        let after = verify_with(&core, &ctx)?;
        if after != (rows, max) {
            return Err(format!(
                "resend changed the tables: before=({rows},{max}) after=({},{})",
                after.0, after.1
            ));
        }
        // (ii) `DO ... USING OPERATION_ID` は受理せず（0A000）、何も書かない。
        let mut s2 = SessionState::default();
        let sql = format!("{} USING OPERATION_ID 'do-x'", do_sql(applied));
        match core.execute_sql_in_session(&ctx, &mut s2, &sql) {
            Err(e) if e.wire_code() == "0A000" => {}
            Err(e) => return Err(format!("unexpected error for DO USING OPERATION_ID: {e}")),
            Ok(_) => return Err("DO USING OPERATION_ID was wrongly accepted".to_string()),
        }
        if verify_with(&core, &ctx)? != (rows, max) {
            return Err("rejected DO USING OPERATION_ID changed the tables".to_string());
        }
        // (iii) 新しい k がちょうど 1 回分だけ適用される。
        apply_k(&core, &ctx, applied)?;
        let done = verify_with(&core, &ctx)?;
        if done != (rows + ROWS_PER_K, max + 1) {
            return Err(format!("unexpected state after the new k: {done:?}"));
        }
        Ok(done)
    }

    pub(super) fn run_self_check(path: &str) -> i32 {
        match self_check_inner(path) {
            Ok(()) => {
                println!("SELF-CHECK ok=true");
                0
            }
            Err(reason) => {
                println!("SELF-CHECK ok=false reason={reason}");
                1
            }
        }
    }

    fn self_check_inner(path: &str) -> Result<(), String> {
        let full = |k: i64| [(k, 1), (k, 2), (k, 3)];
        // 妥当な状態（k=0 は autocommit、k=1 は証人と台帳つき）。
        let a: Vec<(i64, i64)> = full(0).into_iter().chain(full(1)).collect();
        if check_state(&a, &[0, 1], &[1], &[1]) != Ok((6, 2)) {
            return Err("oracle rejected a valid state".to_string());
        }
        type Case = (&'static str, Vec<(i64, i64)>, Vec<i64>, Vec<i64>, Vec<i64>);
        let bad: Vec<Case> = vec![
            ("do_a only", full(0).to_vec(), vec![], vec![], vec![]),
            ("do_b only", vec![], vec![0], vec![], vec![]),
            (
                "partial do_a",
                vec![(0, 1), (0, 2)],
                vec![0],
                vec![],
                vec![],
            ),
            (
                "duplicate do_b",
                full(0).to_vec(),
                vec![0, 0],
                vec![],
                vec![],
            ),
            ("gap in k", full(1).to_vec(), vec![1], vec![1], vec![1]),
            (
                "ledger without witness",
                a.clone(),
                vec![0, 1],
                vec![],
                vec![1],
            ),
            (
                "witness without ledger",
                a.clone(),
                vec![0, 1],
                vec![1],
                vec![],
            ),
            (
                "ledger without body effect",
                full(0).to_vec(),
                vec![0],
                vec![],
                vec![1],
            ),
            (
                "duplicate witness",
                a.clone(),
                vec![0, 1],
                vec![1, 1],
                vec![1],
            ),
        ];
        for (label, a, b, w, ledger) in &bad {
            if check_state(a, b, w, ledger).is_ok() {
                return Err(format!("oracle accepted a bad state: {label}"));
            }
        }
        // DB 経由: do_a だけが書かれた状態を verify 本体が検出する。
        let core = open_core(path)?;
        ensure_schema(&core)?;
        let ctx = tenant_ctx()?;
        let mut session = SessionState::default();
        core.execute_sql_in_session(
            &ctx,
            &mut session,
            &format!("INSERT INTO {TABLE_A} (k, j) VALUES (0, 1)"),
        )
        .map_err(|e| format!("self-check insert failed: {e}"))?;
        if verify_with(&core, &ctx).is_ok() {
            return Err("oracle accepted a partial state written to the database".to_string());
        }
        Ok(())
    }
}

fn run_write_do(path: &str) -> i32 {
    match do_block::write_inner(path) {
        Ok(()) => 0,
        Err(reason) => {
            eprintln!("ERROR: {reason}");
            1
        }
    }
}
/// Issue #3188（TABLE-45・SQL-68・RLS-10・RECOVER-10〜12 のポインタ）の、本番 invoker（`EngineCore` の
/// 既定の `PlpgsqlTriggerInvoker`）でのトリガ発火の crash 耐性の段（`*-trigger` サブコマンド）。
///
/// `scripts/crash_test_sequence.sh` から呼ばれ、BEFORE ROW（`NEW.v` の書き換え）・AFTER ROW（監査表への本体
/// INSERT）・AFTER STATEMENT（カウンタ表への本体 UPDATE）を持つ表 `s.trg_main` へ、1 文で 2 行を
/// `USING OPERATION_ID 'trg-<k>'` つきで INSERT し続けるプロセス（偶数 `k` は autocommit、奇数 `k` は明示 Tx）を
/// SIGKILL する。再オープン後に「文は全か無か（本表・監査・カウンタが一緒に残る／消える）」「適用済みの `k` は
/// 0 からの連続接頭辞」「第 2 テナントは不変」を検証する。台帳（`s.trg_main` はテナント SCHEMA 配下で内部キーに
/// なるため直接は照会できない）は `finish-trigger` が再送の `23505` と未適用 `k` の適用成功で検証する。
/// - `write-trigger <db_path>`: 成功ごとに `COMMITTED op=trg-<k> rows=<2(k+1)> n=<k+1>`。
/// - `verify-trigger <db_path>`: 読み取り専用。`RESULT` の `rows` は本表の行数、`max` は適用済み `k` の個数。
/// - `finish-trigger <db_path>`: 全適用済み `k` の再送が `23505`、内容違いが `22023`、新しい `k` が 1 回分だけ発火。
/// - `self-check-trigger <db_path>`: 負の対照。
mod trigger_fire {
    use super::*;

    const MAIN: &str = "s.trg_main";
    const AUDIT: &str = "trg_audit";
    const CTR: &str = "trg_ctr";
    const OTHER_TENANT: &str = "crash-tool-sequence-other";
    /// 第 2 テナントの種行の `k`（反復番号とは重ならない負値）。
    const SEED_K: i64 = -1;
    /// 1 反復（1 文）が本表へ書く行数。
    const ROWS_PER_K: u64 = 2;

    fn other_ctx() -> Result<PolicyContext, String> {
        PolicyContext::with_visibilities(OTHER_TENANT, [Visibility::Public, Visibility::Private])
            .map_err(|e| format!("invalid tenant context: {e}"))
    }

    fn exists_error(e: &SqlSurfaceError) -> bool {
        matches!(e.wire_code(), "42710" | "42P07" | "42P06" | "42723")
    }

    fn cell_i64(cell: Option<&Cell>) -> Result<i64, String> {
        match cell {
            Some(Cell::SignedInteger(v)) => Ok(*v),
            Some(Cell::Integer(v)) => i64::try_from(*v).map_err(|_| "cell overflow".to_string()),
            other => Err(format!("unexpected cell: {other:?}")),
        }
    }

    /// 先頭 2 列（2 列目が無ければ 0）の整数を全件読む（`SCAN_LIMIT` へ達したら fail-closed）。
    fn read_pairs(
        core: &EngineCore,
        ctx: &PolicyContext,
        sql: &str,
    ) -> Result<Vec<(i64, i64)>, String> {
        let mut session = SessionState::default();
        let out = core
            .execute_sql_in_session(ctx, &mut session, sql)
            .map_err(|e| format!("scan failed ({sql}): {e}"))?;
        let SqlOutcome::Query(q) = out else {
            return Err(format!("expected a query result for {sql}"));
        };
        if q.rows.len() as u64 >= SCAN_LIMIT {
            return Err(format!(
                "scan limit ({SCAN_LIMIT}) reached; reduce sets/iterations"
            ));
        }
        q.rows
            .iter()
            .map(|row| {
                let a = cell_i64(row.cells.first())?;
                let b = match row.cells.get(1) {
                    Some(c) => cell_i64(Some(c))?,
                    None => 0,
                };
                Ok((a, b))
            })
            .collect()
    }

    /// スキーマ・表・関数・トリガ・カウンタ種行・第 2 テナントの種行を冪等に用意する。
    /// 監査表・カウンタ表は public（名前空間を共有し、行だけがテナントごと）。トリガの対象表は SCHEMA 配下。
    fn ensure_schema(core: &EngineCore) -> Result<(), String> {
        let ddl = [
            "CREATE SCHEMA s".to_string(),
            format!("CREATE TABLE {MAIN} (k BIGINT, v BIGINT)"),
            format!("CREATE TABLE {AUDIT} (k BIGINT)"),
            format!("CREATE TABLE {CTR} (n BIGINT)"),
            "CREATE FUNCTION trg_bump() RETURNS trigger LANGUAGE plpgsql AS $$ \
             BEGIN NEW.v := NEW.v + 1000; RETURN NEW; END $$"
                .to_string(),
            format!(
                "CREATE FUNCTION trg_log() RETURNS trigger LANGUAGE plpgsql AS $$ \
                 BEGIN INSERT INTO {AUDIT} (k) VALUES (NEW.k); RETURN NULL; END $$"
            ),
            format!(
                "CREATE FUNCTION trg_count() RETURNS trigger LANGUAGE plpgsql AS $$ \
                 BEGIN UPDATE {CTR} SET n = n + 1 WHERE n >= 0; RETURN NULL; END $$"
            ),
            format!(
                "CREATE TRIGGER trg_b BEFORE INSERT ON {MAIN} FOR EACH ROW EXECUTE FUNCTION trg_bump()"
            ),
            format!(
                "CREATE TRIGGER trg_a AFTER INSERT ON {MAIN} FOR EACH ROW EXECUTE FUNCTION trg_log()"
            ),
            format!(
                "CREATE TRIGGER trg_s AFTER INSERT ON {MAIN} FOR EACH STATEMENT EXECUTE FUNCTION trg_count()"
            ),
        ];
        // 第 2 テナントは表だけを持ち、トリガは定義しない（越境して発火しないことの対照）。
        for (ctx, stmts) in [(tenant_ctx()?, &ddl[..]), (other_ctx()?, &ddl[..2])] {
            let mut session = SessionState::default();
            session.allow_ddl();
            for sql in stmts {
                match core.execute_sql_in_session(&ctx, &mut session, sql) {
                    Ok(_) => {}
                    Err(e) if exists_error(&e) => {}
                    Err(e) => return Err(format!("ddl failed ({sql}): {e}")),
                }
            }
        }
        // 種行。カウンタは両テナントで 0 から始める。
        for ctx in [tenant_ctx()?, other_ctx()?] {
            if read_pairs(core, &ctx, &format!("SELECT n FROM {CTR}"))?.is_empty() {
                let mut s = SessionState::default();
                core.execute_sql_in_session(
                    &ctx,
                    &mut s,
                    &format!("INSERT INTO {CTR} (n) VALUES (0)"),
                )
                .map_err(|e| format!("seed failed: {e}"))?;
            }
        }
        let other = other_ctx()?;
        if read_pairs(core, &other, &format!("SELECT k FROM {MAIN}"))?.is_empty() {
            let mut s = SessionState::default();
            core.execute_sql_in_session(
                &other,
                &mut s,
                &format!("INSERT INTO {MAIN} (k, v) VALUES ({SEED_K}, 0)"),
            )
            .map_err(|e| format!("seed failed: {e}"))?;
        }
        Ok(())
    }

    /// 反復 `k` の外側の文（ツール内部の整数だけを埋め込む）。
    fn insert_sql(k: u64) -> String {
        format!("INSERT INTO {MAIN} (k, v) VALUES ({k}, 1), ({k}, 2) USING OPERATION_ID 'trg-{k}'")
    }

    /// 反復 `k` を適用する。偶数は autocommit、奇数は明示 Tx。
    fn apply_k(core: &EngineCore, ctx: &PolicyContext, k: u64) -> Result<(), String> {
        let mut session = SessionState::default();
        if k.is_multiple_of(2) {
            core.execute_sql_in_session(ctx, &mut session, &insert_sql(k))
                .map_err(|e| format!("insert failed at k={k}: {e}"))?;
        } else {
            let mut txn = core.new_session_transaction();
            for stmt in ["BEGIN".to_string(), insert_sql(k), "COMMIT".to_string()] {
                core.execute_sql_in_txn(ctx, &mut session, &mut txn, &stmt)
                    .map_err(|e| format!("txn statement failed at k={k}: {e}"))?;
            }
        }
        Ok(())
    }

    /// オラクル本体（純関数）。`main` = 本表の `(k, v)`、`audit` = 監査表の `k`、`ctr` = カウンタ値（種行は 0）。
    /// 戻り値は `(本表の行数, 適用済みの k の個数)`。
    pub(super) fn check_state(
        main: &[(i64, i64)],
        audit: &[i64],
        ctr: i64,
    ) -> Result<(u64, i64), String> {
        use std::collections::BTreeMap;
        let mut per_k: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
        for (k, v) in main {
            per_k.entry(*k).or_default().push(*v);
        }
        let mut per_audit: BTreeMap<i64, u64> = BTreeMap::new();
        for k in audit {
            *per_audit.entry(*k).or_default() += 1;
        }
        // (1) 全か無か: 本表がちょうど v=1001,1002 ⟺ 監査がちょうど 2 行。
        for (k, vs) in &per_k {
            let mut vs = vs.clone();
            vs.sort_unstable();
            if vs != [1001, 1002] {
                return Err(format!("unexpected main rows at k={k} (values={vs:?})"));
            }
            if per_audit.get(k) != Some(&ROWS_PER_K) {
                return Err(format!("main rows without exactly two audit rows at k={k}"));
            }
        }
        if let Some(k) = per_audit.keys().find(|k| !per_k.contains_key(k)) {
            return Err(format!("audit rows without main rows at k={k}"));
        }
        // (2) 適用済みの k は 0 から連続する接頭辞。
        let applied = i64::try_from(per_k.len()).map_err(|_| "overflow".to_string())?;
        if per_k.keys().copied().ne(0..applied) {
            return Err("applied k values are not a contiguous prefix from 0".to_string());
        }
        // (3) AFTER STATEMENT の本体 UPDATE が文ごとにちょうど 1 回。
        if ctr != applied {
            return Err(format!(
                "counter {ctr} does not match applied statements {applied}"
            ));
        }
        let rows = u64::try_from(applied).map_err(|_| "overflow".to_string())? * ROWS_PER_K;
        Ok((rows, applied))
    }

    fn verify_with(core: &EngineCore, ctx: &PolicyContext) -> Result<(u64, i64), String> {
        // 書き込みが走っていない前提（kill 後・finish 中）の連続 read。
        let main = read_pairs(
            core,
            ctx,
            &format!("SELECT k, v FROM {MAIN} LIMIT {SCAN_LIMIT}"),
        )?;
        let audit: Vec<i64> = read_pairs(
            core,
            ctx,
            &format!("SELECT k FROM {AUDIT} LIMIT {SCAN_LIMIT}"),
        )?
        .into_iter()
        .map(|p| p.0)
        .collect();
        let ctr_rows = read_pairs(core, ctx, &format!("SELECT n FROM {CTR}"))?;
        let [(ctr, _)] = ctr_rows[..] else {
            return Err(format!(
                "counter table must hold exactly one row (got {})",
                ctr_rows.len()
            ));
        };
        let state = check_state(&main, &audit, ctr)?;
        // (4) 第 2 テナントは種行のまま（本表・監査・カウンタ）。
        let other = other_ctx()?;
        let seen = read_pairs(core, &other, &format!("SELECT k, v FROM {MAIN}"))?;
        if seen != [(SEED_K, 0)] {
            return Err(format!(
                "other tenant main rows changed (count={})",
                seen.len()
            ));
        }
        if !read_pairs(core, &other, &format!("SELECT k FROM {AUDIT}"))?.is_empty() {
            return Err("other tenant audit rows appeared".to_string());
        }
        if read_pairs(core, &other, &format!("SELECT n FROM {CTR}"))? != [(0, 0)] {
            return Err("other tenant counter changed".to_string());
        }
        Ok(state)
    }

    pub(super) fn verify_inner(path: &str) -> Result<(u64, i64), String> {
        let core = open_core(path)?;
        verify_with(&core, &tenant_ctx()?)
    }

    pub(super) fn write_inner(path: &str) -> Result<(), String> {
        let core = open_core(path)?;
        ensure_schema(&core)?;
        let ctx = tenant_ctx()?;
        // 再開: verify が接頭辞を保証しているため、既存の行数から次の k を決める。
        let existing = read_pairs(
            &core,
            &ctx,
            &format!("SELECT k, v FROM {MAIN} LIMIT {SCAN_LIMIT}"),
        )?;
        let first = u64::try_from(existing.len()).map_err(|_| "overflow".to_string())? / ROWS_PER_K;
        let stdout = std::io::stdout();
        let mut handle = stdout.lock();
        for k in first..first.saturating_add(MAX_ROWS) {
            apply_k(&core, &ctx, k)?;
            let total = (k + 1) * ROWS_PER_K;
            writeln!(handle, "COMMITTED op=trg-{k} rows={total} n={}", k + 1)
                .map_err(|e| format!("stdout write failed: {e}"))?;
            handle
                .flush()
                .map_err(|e| format!("stdout flush failed: {e}"))?;
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        Ok(())
    }

    pub(super) fn finish_inner(path: &str) -> Result<(u64, i64), String> {
        let core = open_core(path)?;
        ensure_schema(&core)?;
        let ctx = tenant_ctx()?;
        let (mut rows, mut max) = verify_with(&core, &ctx)?;
        // 再送対象が無いほど短い実行でも検証が空振りしないよう、足りない分を適用する。
        while max < 2 {
            apply_k(
                &core,
                &ctx,
                u64::try_from(max).map_err(|_| "overflow".to_string())?,
            )?;
            (rows, max) = verify_with(&core, &ctx)?;
        }
        let applied = u64::try_from(max).map_err(|_| "overflow".to_string())?;

        // (i) 適用済みの全 k の再送が台帳で 23505 になり、トリガ本体は再実行されない。
        for k in 0..applied {
            let mut session = SessionState::default();
            match core.execute_sql_in_session(&ctx, &mut session, &insert_sql(k)) {
                Err(SqlSurfaceError::DuplicateOperationId) => {}
                Err(e) => return Err(format!("resend at k={k} failed unexpectedly: {e}")),
                Ok(_) => return Err(format!("resend at k={k} was wrongly accepted")),
            }
        }
        if verify_with(&core, &ctx)? != (rows, max) {
            return Err("resends changed the tables".to_string());
        }
        // (ii) 同じ operation_id・内容違いは 22023 で、何も書かない。
        let last = applied - 1;
        let mut session = SessionState::default();
        let changed = format!(
            "INSERT INTO {MAIN} (k, v) VALUES ({last}, 1), ({last}, 3) USING OPERATION_ID 'trg-{last}'"
        );
        match core.execute_sql_in_session(&ctx, &mut session, &changed) {
            Err(e) if e.wire_code() == "22023" => {}
            Err(e) => return Err(format!("unexpected error for a changed resend: {e}")),
            Ok(_) => return Err("a changed resend was wrongly accepted".to_string()),
        }
        if verify_with(&core, &ctx)? != (rows, max) {
            return Err("the rejected changed resend changed the tables".to_string());
        }
        // (iii) 新しい k がちょうど 1 回分だけ発火する（台帳に未適用の k が載っていれば 23505 で失敗する）。
        apply_k(&core, &ctx, applied)?;
        let done = verify_with(&core, &ctx)?;
        if done != (rows + ROWS_PER_K, max + 1) {
            return Err(format!("unexpected state after the new k: {done:?}"));
        }
        Ok(done)
    }

    pub(super) fn run_self_check(path: &str) -> i32 {
        match self_check_inner(path) {
            Ok(()) => {
                println!("SELF-CHECK ok=true");
                0
            }
            Err(reason) => {
                println!("SELF-CHECK ok=false reason={reason}");
                1
            }
        }
    }

    fn self_check_inner(path: &str) -> Result<(), String> {
        let full = |k: i64| [(k, 1001), (k, 1002)];
        let main: Vec<(i64, i64)> = full(0).into_iter().chain(full(1)).collect();
        if check_state(&main, &[0, 0, 1, 1], 2) != Ok((4, 2)) {
            return Err("oracle rejected a valid state".to_string());
        }
        type Case = (&'static str, Vec<(i64, i64)>, Vec<i64>, i64);
        let bad: Vec<Case> = vec![
            ("main only", full(0).to_vec(), vec![], 1),
            ("audit only", vec![], vec![0, 0], 0),
            ("missing audit row", full(0).to_vec(), vec![0], 1),
            ("counter behind", main.clone(), vec![0, 0, 1, 1], 1),
            ("counter ahead", main.clone(), vec![0, 0, 1, 1], 3),
            ("gap in k", full(1).to_vec(), vec![1, 1], 1),
            (
                "duplicate main rows",
                vec![(0, 1001), (0, 1001)],
                vec![0, 0],
                1,
            ),
            (
                "BEFORE rewrite missing",
                vec![(0, 1), (0, 2)],
                vec![0, 0],
                1,
            ),
            ("extra audit row", full(0).to_vec(), vec![0, 0, 0], 1),
        ];
        for (label, main, audit, ctr) in &bad {
            if check_state(main, audit, *ctr).is_ok() {
                return Err(format!("oracle accepted a bad state: {label}"));
            }
        }
        // DB 経由: 監査表だけが書かれた状態を verify 本体が検出する。
        let core = open_core(path)?;
        ensure_schema(&core)?;
        let ctx = tenant_ctx()?;
        let mut session = SessionState::default();
        core.execute_sql_in_session(
            &ctx,
            &mut session,
            &format!("INSERT INTO {AUDIT} (k) VALUES (0)"),
        )
        .map_err(|e| format!("self-check insert failed: {e}"))?;
        if verify_with(&core, &ctx).is_ok() {
            return Err("oracle accepted a partial state written to the database".to_string());
        }
        Ok(())
    }
}

fn run_write_trigger(path: &str) -> i32 {
    match trigger_fire::write_inner(path) {
        Ok(()) => 0,
        Err(reason) => {
            eprintln!("ERROR: {reason}");
            1
        }
    }
}
/// Issue #1948（SQL-69・RECOVER-5 のポインタ）の savepoint の段（`*-savepoint` サブコマンド）。
///
/// `scripts/crash_test_sequence.sh` から呼ばれ、`BEGIN` 直後（書き込み前）に作った savepoint を
/// `ROLLBACK TO`／`RELEASE` する明示 Tx を `COMMIT` まで書き続けるプロセスを SIGKILL し、再オープン後に
/// 「巻き戻した書き込み（`j = 9`）が永続化されていない」「commit 済みの Tx は全か無かで欠けない」
/// 「冪等台帳が commit 済みの `operation_id` だけを持つ」ことを検証する。書き込み後に作った savepoint は
/// `ROLLBACK TO` できない（`Unrestorable`）ため、Tx の形は常に「`BEGIN` → `SAVEPOINT` → 書き込み」とする。
///
/// 表 `sp_rows (k BIGINT, j INTEGER)`。反復 `k` の Tx は `k % 3` で形を決める（0 = 巻き戻し＋同じ
/// `operation_id` の再利用、1 = `RELEASE`、2 = 入れ子の巻き戻し＋基底の `RELEASE`）。commit 後に残る行は
/// `(k, 1)`（`USING OPERATION_ID 'sp-<k>'` 付き）と `(k, 2)` のちょうど 2 行。
/// - `write-savepoint <db_path>`: 成功ごとに `COMMITTED op=sp-<k> rows=<2(k+1)> n=<k+1>`。
/// - `verify-savepoint <db_path>`: 読み取り専用。`RESULT` の `rows` は `2 * 適用済み k の個数`、`max` は個数。
/// - `finish-savepoint <db_path>`: 再送の `23505`、巻き戻した内容での再送の `22023`、新しい k の 1 回適用。
/// - `self-check-savepoint <db_path>`: 負の対照。
/// - `write-savepoint-pause <db_path> <stage>`: `after-rollback-to`／`after-release`／`after-commit` の
///   各点で `PAUSED stage=<stage> n=<期待する適用済み個数>` を出して停止し、決定的な SIGKILL を待つ。
mod savepoint {
    use super::*;
    use engine::sql::transaction::SessionTransaction;

    const TABLE_SP: &str = "sp_rows";
    const OTHER_TENANT: &str = "crash-tool-sequence-other-sp";
    const SEED_K: i64 = -1;
    /// pause 段の writer が SIGKILL を待つ上限（暴走防止。到達したら非 0 で自己終了する）。
    const PAUSE_LIMIT_SECS: u64 = 60;

    /// Tx 内の観測点。
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Event {
        RolledBack,
        Released,
    }

    fn other_ctx() -> Result<PolicyContext, String> {
        PolicyContext::with_visibilities(OTHER_TENANT, [Visibility::Public, Visibility::Private])
            .map_err(|e| format!("invalid tenant context: {e}"))
    }

    fn cell_i64(cell: Option<&Cell>) -> Result<i64, String> {
        match cell {
            Some(Cell::SignedInteger(v)) => Ok(*v),
            Some(Cell::Integer(v)) => i64::try_from(*v).map_err(|_| "cell overflow".to_string()),
            other => Err(format!("unexpected cell: {other:?}")),
        }
    }

    fn read_pairs(core: &EngineCore, ctx: &PolicyContext) -> Result<Vec<(i64, i64)>, String> {
        let r = core
            .execute_sql(
                ctx,
                &format!("SELECT k, j FROM {TABLE_SP} LIMIT {SCAN_LIMIT}"),
            )
            .map_err(|e| format!("scan failed: {e}"))?;
        if r.rows.len() as u64 >= SCAN_LIMIT {
            return Err(format!(
                "scan limit ({SCAN_LIMIT}) reached; reduce sets/iterations"
            ));
        }
        r.rows
            .iter()
            .map(|row| Ok((cell_i64(row.cells.first())?, cell_i64(row.cells.get(1))?)))
            .collect()
    }

    /// 表と第 2 テナントの種行を冪等に用意する。
    fn ensure_schema(core: &EngineCore) -> Result<(), String> {
        let ctx = tenant_ctx()?;
        let mut session = SessionState::default();
        session.allow_ddl();
        let sql = format!("CREATE TABLE {TABLE_SP} (k BIGINT, j INTEGER)");
        match core.execute_sql_in_session(&ctx, &mut session, &sql) {
            Ok(_) => {}
            Err(e) if is_already_exists(&e) => {}
            Err(e) => return Err(format!("ddl failed ({sql}): {e}")),
        }
        let other = other_ctx()?;
        if read_pairs(core, &other)?.is_empty() {
            let mut s = SessionState::default();
            core.execute_sql_in_session(
                &other,
                &mut s,
                &format!("INSERT INTO {TABLE_SP} (k, j) VALUES ({SEED_K}, 0)"),
            )
            .map_err(|e| format!("seed failed: {e}"))?;
        }
        Ok(())
    }

    /// `(k, j)` の INSERT。`with_op` なら `USING OPERATION_ID 'sp-<k>'` を付ける（内部の整数のみ連結）。
    fn ins(k: u64, j: u8, with_op: bool) -> String {
        let base = format!("INSERT INTO {TABLE_SP} (k, j) VALUES ({k}, {j})");
        if with_op {
            format!("{base} USING OPERATION_ID 'sp-{k}'")
        } else {
            base
        }
    }

    fn step<'a>(
        core: &'a EngineCore,
        ctx: &PolicyContext,
        session: &mut SessionState,
        txn: &mut SessionTransaction<'a>,
        sql: &str,
    ) -> Result<(), String> {
        core.execute_sql_in_txn(ctx, session, txn, sql)
            .map(|_| ())
            .map_err(|e| format!("statement failed ({sql}): {e}"))
    }

    /// 反復 `k` を形 `shape`（0 = 巻き戻し、1 = RELEASE、2 = 入れ子）の明示 Tx として commit まで行う。
    /// 観測点ごとに `obs` を呼ぶ（ログ出力・sleep・pause 用）。
    fn apply_shape(
        core: &EngineCore,
        ctx: &PolicyContext,
        k: u64,
        shape: u64,
        obs: &mut dyn FnMut(Event) -> Result<(), String>,
    ) -> Result<(), String> {
        let mut session = SessionState::default();
        let mut txn = core.new_session_transaction();
        let t = &mut txn;
        let s = &mut session;
        step(core, ctx, s, t, "BEGIN")?;
        step(core, ctx, s, t, "SAVEPOINT a")?;
        match shape {
            0 => {
                step(core, ctx, s, t, &ins(k, 9, true))?;
                step(core, ctx, s, t, "ROLLBACK TO a")?;
                obs(Event::RolledBack)?;
                step(core, ctx, s, t, &ins(k, 1, true))?;
            }
            1 => {
                step(core, ctx, s, t, &ins(k, 1, true))?;
                step(core, ctx, s, t, "RELEASE a")?;
                obs(Event::Released)?;
            }
            _ => {
                step(core, ctx, s, t, "SAVEPOINT b")?;
                step(core, ctx, s, t, &ins(k, 9, true))?;
                step(core, ctx, s, t, "ROLLBACK TO b")?;
                obs(Event::RolledBack)?;
                step(core, ctx, s, t, "RELEASE a")?;
                obs(Event::Released)?;
                step(core, ctx, s, t, &ins(k, 1, true))?;
            }
        }
        step(core, ctx, s, t, &ins(k, 2, false))?;
        step(core, ctx, s, t, "COMMIT")
    }

    fn apply_plain(core: &EngineCore, ctx: &PolicyContext, k: u64) -> Result<(), String> {
        apply_shape(core, ctx, k, k % 3, &mut |_| Ok(()))
    }

    fn recorded(core: &EngineCore, ctx: &PolicyContext, k: i64) -> Result<bool, String> {
        use engine::recovery::ledger::LedgerLookup;
        use engine::recovery::required_op_id::OperationId;
        let op = OperationId::parse(&format!("sp-{k}")).map_err(|e| format!("op id: {e:?}"))?;
        match core.operation_recorded(ctx, TABLE_SP, &op) {
            Ok(LedgerLookup::Recorded) => Ok(true),
            Ok(LedgerLookup::NotRecorded) => Ok(false),
            Ok(LedgerLookup::NoLedger) => Err("ledger unavailable".to_string()),
            Err(e) => Err(format!("ledger lookup failed: {e}")),
        }
    }

    /// オラクル本体（純関数）。`rows` = 自テナントの `(k, j)`、`ledger` = 台帳に記録済みの `k`。
    /// 戻り値は `(2 * 適用済み k の個数, 適用済み k の個数)`。
    pub(super) fn check_state(rows: &[(i64, i64)], ledger: &[i64]) -> Result<(u64, i64), String> {
        use std::collections::BTreeMap;
        // (1) 巻き戻した書き込み（j = 9）が永続化されていない。
        if rows.iter().any(|(_, j)| *j == 9) {
            return Err("rolled-back row (j=9) is persisted".to_string());
        }
        let mut per_k: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
        for (k, j) in rows {
            per_k.entry(*k).or_default().push(*j);
        }
        // (2) Tx は全か無か（RELEASE 済みの書き込みも COMMIT と一緒に永続化されている）。
        for (k, js) in &mut per_k {
            js.sort_unstable();
            if js.as_slice() != [1, 2] {
                return Err(format!("partial rows at k={k} (js={js:?})"));
            }
        }
        // (3) commit 済み分が 0 からの連続した接頭辞（欠落なし）。
        let applied = i64::try_from(per_k.len()).map_err(|_| "overflow".to_string())?;
        if per_k.keys().copied().ne(0..applied) {
            return Err("applied k values are not a contiguous prefix from 0".to_string());
        }
        // (4) 台帳は適用済みの k とちょうど一致する。
        let mut l = ledger.to_vec();
        l.sort_unstable();
        l.dedup();
        if l.iter().copied().ne(0..applied) {
            return Err(format!(
                "ledger entries do not match applied bodies (ledger={})",
                l.len()
            ));
        }
        let n = u64::try_from(applied).map_err(|_| "overflow".to_string())?;
        Ok((n * 2, applied))
    }

    fn verify_with(core: &EngineCore, ctx: &PolicyContext) -> Result<(u64, i64), String> {
        let rows = read_pairs(core, ctx)?;
        let probe_to =
            i64::try_from(rows.len() as u64 / 2 + 2).map_err(|_| "overflow".to_string())?;
        let mut ledger = Vec::new();
        for k in 0..probe_to {
            if recorded(core, ctx, k)? {
                ledger.push(k);
            }
        }
        let state = check_state(&rows, &ledger)?;
        // (5) 第 2 テナントは種行のまま、台帳に sp-* が載っていない。
        let other = other_ctx()?;
        if read_pairs(core, &other)? != [(SEED_K, 0)] {
            return Err("other tenant rows changed".to_string());
        }
        for k in 0..probe_to {
            if recorded(core, &other, k)? {
                return Err("other tenant ledger holds an sp-* entry".to_string());
            }
        }
        Ok(state)
    }

    pub(super) fn verify_inner(path: &str) -> Result<(u64, i64), String> {
        let core = open_core(path)?;
        verify_with(&core, &tenant_ctx()?)
    }

    fn next_k(core: &EngineCore, ctx: &PolicyContext) -> Result<u64, String> {
        Ok(read_pairs(core, ctx)?.len() as u64 / 2)
    }

    fn emit(line: &str) -> Result<(), String> {
        let stdout = std::io::stdout();
        let mut h = stdout.lock();
        writeln!(h, "{line}").map_err(|e| format!("stdout write failed: {e}"))?;
        h.flush().map_err(|e| format!("stdout flush failed: {e}"))
    }

    pub(super) fn write_inner(path: &str) -> Result<(), String> {
        let core = open_core(path)?;
        ensure_schema(&core)?;
        let ctx = tenant_ctx()?;
        let first = next_k(&core, &ctx)?;
        for k in first..first.saturating_add(MAX_ROWS) {
            // 巻き戻し・RELEASE の直後に Tx を開いたまま短く待ち、ランダム kill がその区間に当たりやすくする。
            let mut obs = |e: Event| -> Result<(), String> {
                match e {
                    Event::RolledBack => emit(&format!("ROLLEDBACK k={k}"))?,
                    Event::Released => emit(&format!("RELEASED k={k}"))?,
                }
                std::thread::sleep(std::time::Duration::from_millis(12));
                Ok(())
            };
            apply_shape(&core, &ctx, k, k % 3, &mut obs)?;
            emit(&format!(
                "COMMITTED op=sp-{k} rows={} n={}",
                (k + 1) * 2,
                k + 1
            ))?;
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        Ok(())
    }

    /// 決定的 kill 用。指定の点で `PAUSED` を出して SIGKILL を待つ（上限到達で Err）。
    pub(super) fn write_pause_inner(path: &str, stage: &str) -> Result<(), String> {
        if !matches!(
            stage,
            "after-rollback-to" | "after-release" | "after-commit"
        ) {
            return Err(format!("unknown stage: {stage}"));
        }
        let core = open_core(path)?;
        ensure_schema(&core)?;
        let ctx = tenant_ctx()?;
        let mut k = next_k(&core, &ctx)?;
        for _ in 0..2 {
            apply_plain(&core, &ctx, k)?;
            emit(&format!(
                "COMMITTED op=sp-{k} rows={} n={}",
                (k + 1) * 2,
                k + 1
            ))?;
            k += 1;
        }
        let pause = |n: u64| -> Result<(), String> {
            emit(&format!("PAUSED stage={stage} n={n}"))?;
            std::thread::sleep(std::time::Duration::from_secs(PAUSE_LIMIT_SECS));
            Err("pause limit reached without SIGKILL".to_string())
        };
        match stage {
            "after-rollback-to" => {
                let mut obs = |e: Event| match e {
                    Event::RolledBack => pause(k),
                    Event::Released => Ok(()),
                };
                apply_shape(&core, &ctx, k, 0, &mut obs)
            }
            "after-release" => {
                let mut obs = |e: Event| match e {
                    Event::Released => pause(k),
                    Event::RolledBack => Ok(()),
                };
                apply_shape(&core, &ctx, k, 1, &mut obs)
            }
            _ => {
                apply_shape(&core, &ctx, k, 0, &mut |_| Ok(()))?;
                emit(&format!(
                    "COMMITTED op=sp-{k} rows={} n={}",
                    (k + 1) * 2,
                    k + 1
                ))?;
                pause(k + 1)
            }
        }
    }

    pub(super) fn finish_inner(path: &str) -> Result<(u64, i64), String> {
        let core = open_core(path)?;
        ensure_schema(&core)?;
        let ctx = tenant_ctx()?;
        let (mut rows, mut max) = verify_with(&core, &ctx)?;
        // 巻き戻し・入れ子の形を必ず含めるため、足りない分を適用する。
        while max < 3 {
            apply_plain(
                &core,
                &ctx,
                u64::try_from(max).map_err(|_| "overflow".to_string())?,
            )?;
            (rows, max) = verify_with(&core, &ctx)?;
        }
        let applied = u64::try_from(max).map_err(|_| "overflow".to_string())?;

        let expect_err = |sql: &str, code: &str| -> Result<(), String> {
            let mut s = SessionState::default();
            match core.execute_sql_in_session(&ctx, &mut s, sql) {
                Err(e) if e.wire_code() == code => Ok(()),
                Err(e) => Err(format!("unexpected error (want {code}): {e}")),
                Ok(_) => Err(format!("statement was wrongly accepted (want {code})")),
            }
        };
        // (i) 最後に commit した k の同一文の再送は 23505 で、状態は不変。
        expect_err(&ins(applied - 1, 1, true), "23505")?;
        if verify_with(&core, &ctx)? != (rows, max) {
            return Err("resend changed the table".to_string());
        }
        // (ii) 巻き戻した内容（j = 9）での再送は 22023。台帳は commit した内容を保持している。
        let mut probed = false;
        for k in (0..applied).filter(|k| k % 3 != 1) {
            expect_err(&ins(k, 9, true), "22023")?;
            probed = true;
        }
        if !probed {
            return Err("no rollback-shaped k to probe".to_string());
        }
        if verify_with(&core, &ctx)? != (rows, max) {
            return Err("mismatch resend changed the table".to_string());
        }
        // (iii) 新しい k がちょうど 1 回分適用される。
        apply_plain(&core, &ctx, applied)?;
        let done = verify_with(&core, &ctx)?;
        if done != (rows + 2, max + 1) {
            return Err(format!("unexpected state after the new k: {done:?}"));
        }
        Ok(done)
    }

    pub(super) fn run_self_check(path: &str) -> i32 {
        match self_check_inner(path) {
            Ok(()) => {
                println!("SELF-CHECK ok=true");
                0
            }
            Err(reason) => {
                println!("SELF-CHECK ok=false reason={reason}");
                1
            }
        }
    }

    fn self_check_inner(path: &str) -> Result<(), String> {
        let full = |k: i64| [(k, 1), (k, 2)];
        let good: Vec<(i64, i64)> = full(0).into_iter().chain(full(1)).collect();
        if check_state(&good, &[0, 1]) != Ok((4, 2)) {
            return Err("oracle rejected a valid state".to_string());
        }
        type Case = (&'static str, Vec<(i64, i64)>, Vec<i64>);
        let bad: Vec<Case> = vec![
            ("rolled-back row", vec![(0, 1), (0, 2), (0, 9)], vec![0]),
            ("half transaction", vec![(0, 1)], vec![0]),
            ("gap in k", full(1).to_vec(), vec![1]),
            ("ledger without body", full(0).to_vec(), vec![0, 1]),
            ("body without ledger", good.clone(), vec![0]),
        ];
        for (label, rows, ledger) in &bad {
            if check_state(rows, ledger).is_ok() {
                return Err(format!("oracle accepted a bad state: {label}"));
            }
        }
        // DB 経由: 巻き戻されるべき j = 9 の行が書かれた状態を verify 本体が検出する。
        let core = open_core(path)?;
        ensure_schema(&core)?;
        let ctx = tenant_ctx()?;
        let mut session = SessionState::default();
        core.execute_sql_in_session(&ctx, &mut session, &ins(0, 9, false))
            .map_err(|e| format!("self-check insert failed: {e}"))?;
        if verify_with(&core, &ctx).is_ok() {
            return Err("oracle accepted a persisted rolled-back row".to_string());
        }
        Ok(())
    }
}

fn run_write_savepoint(path: &str) -> i32 {
    match savepoint::write_inner(path) {
        Ok(()) => 0,
        Err(reason) => {
            eprintln!("ERROR: {reason}");
            1
        }
    }
}

fn run_write_savepoint_pause(path: &str, stage: Option<&str>) -> i32 {
    let Some(stage) = stage else {
        eprintln!("usage: crash_tool_sequence write-savepoint-pause <db_path> <stage>");
        return 2;
    };
    match savepoint::write_pause_inner(path, stage) {
        Ok(()) => 0,
        Err(reason) => {
            eprintln!("ERROR: {reason}");
            if reason.starts_with("unknown stage") {
                2
            } else {
                1
            }
        }
    }
}
/// Issue #3332（TABLE-50 (5)・RECOVER-11 のポインタ）の生成列の段（`*-generated` サブコマンド）。
///
/// `scripts/crash_test_sequence.sh` から呼ばれ、生成列（`GENERATED ALWAYS AS (...) STORED`）つきの表へ
/// 書き続けるプロセスを SIGKILL し、再オープン後に「行・生成列の値・台帳が 1 つの write txn として全か無か」
/// で残ることと、commit 済みの文の再送が重複しないことを検証する。engine の公開 API だけを使う。
///
/// 表 `gen_rows (k BIGINT, j INTEGER, a INTEGER, b TEXT, g INTEGER GENERATED ALWAYS AS (a * 2) STORED,
/// h TEXT GENERATED ALWAYS AS (b || '!') STORED)`。反復 `k` は常にちょうど 2 行（`j = 0, 1`）を残し、
/// 文の形は `k % 4`（0 = 生成列を省略した複数行 INSERT、1 = `DEFAULT` 形の複数行 INSERT、
/// 2 = 明示 Tx の単一行 INSERT 2 本、3 = 明示 Tx の複数行 INSERT と述語形 UPDATE `SET a = a + 1`）。
/// 台帳の `USING OPERATION_ID 'gen-<k>'` は各反復の最初の INSERT に付ける。第 2 テナントには種行を 1 行置く。
/// - `write-generated <db_path>`: 成功ごとに `COMMITTED op=gen-<k> rows=<2(k+1)> n=<k+1>`。
/// - `verify-generated <db_path>`: 読み取り専用。オラクルは (1) 全行で `g = 2a`・`h = b || '!'`、(2) `k` ごとに
///   ちょうど `j = 0, 1` の 2 行で `k` が 0 からの連続（文は全か無か）、(3) `a` が文の形から決まる期待値
///   （UPDATE を適用した `k` は適用後の値）、(4) 第 2 テナントの種行が不変。
/// - `finish-generated <db_path>`: 適用済みの全 `k` の再送が `23505`（省略形と `DEFAULT` 形の入れ替えも同様）、
///   内容違いが `22023`、新しい `k` がちょうど 1 回適用されることを確かめ、最後に verify と同じオラクルを適用する。
/// - `self-check-generated <db_path>`: 負の対照（オラクルの純関数と、DB へ書いた不完全な状態）。
mod generated {
    use super::*;

    const TABLE_G: &str = "gen_rows";
    const OTHER_TENANT: &str = "crash-tool-sequence-other-gen";
    const ROWS_PER_K: u64 = 2;

    /// 1 行分の読み取り結果。
    #[derive(Clone, Debug, PartialEq)]
    pub(super) struct Row {
        k: i64,
        j: i64,
        a: i64,
        b: String,
        g: i64,
        h: String,
    }

    fn other_ctx() -> Result<PolicyContext, String> {
        PolicyContext::with_visibilities(OTHER_TENANT, [Visibility::Public, Visibility::Private])
            .map_err(|e| format!("invalid tenant context: {e}"))
    }

    fn cell_i64(cell: Option<&Cell>) -> Result<i64, String> {
        match cell {
            Some(Cell::SignedInteger(v)) => Ok(*v),
            Some(Cell::Integer(v)) => i64::try_from(*v).map_err(|_| "cell overflow".to_string()),
            other => Err(format!("unexpected cell: {other:?}")),
        }
    }

    fn cell_text(cell: Option<&Cell>) -> Result<String, String> {
        match cell {
            Some(Cell::Text(s)) => Ok(s.clone()),
            other => Err(format!("unexpected cell: {other:?}")),
        }
    }

    fn read_rows(core: &EngineCore, ctx: &PolicyContext) -> Result<Vec<Row>, String> {
        let sql = format!("SELECT k, j, a, b, g, h FROM {TABLE_G} LIMIT {SCAN_LIMIT}");
        let mut session = SessionState::default();
        let out = core
            .execute_sql_in_session(ctx, &mut session, &sql)
            .map_err(|e| format!("scan failed: {e}"))?;
        let SqlOutcome::Query(q) = out else {
            return Err("expected a query result".to_string());
        };
        if q.rows.len() as u64 >= SCAN_LIMIT {
            return Err(format!(
                "scan limit ({SCAN_LIMIT}) reached; reduce sets/iterations"
            ));
        }
        q.rows
            .iter()
            .map(|r| {
                Ok(Row {
                    k: cell_i64(r.cells.first())?,
                    j: cell_i64(r.cells.get(1))?,
                    a: cell_i64(r.cells.get(2))?,
                    b: cell_text(r.cells.get(3))?,
                    g: cell_i64(r.cells.get(4))?,
                    h: cell_text(r.cells.get(5))?,
                })
            })
            .collect()
    }

    fn ensure_schema(core: &EngineCore) -> Result<(), String> {
        let ddl = format!(
            "CREATE TABLE {TABLE_G} (k BIGINT, j INTEGER, a INTEGER, b TEXT, \
             g INTEGER GENERATED ALWAYS AS (a * 2) STORED, \
             h TEXT GENERATED ALWAYS AS (b || '!') STORED)"
        );
        let mut session = SessionState::default();
        session.allow_ddl();
        match core.execute_sql_in_session(&tenant_ctx()?, &mut session, &ddl) {
            Ok(_) => {}
            Err(e) if is_already_exists(&e) => {}
            Err(e) => return Err(format!("ddl failed: {e}")),
        }
        let other = other_ctx()?;
        if read_rows(core, &other)?.is_empty() {
            let mut s = SessionState::default();
            core.execute_sql_in_session(
                &other,
                &mut s,
                &format!("INSERT INTO {TABLE_G} (k, j, a, b) VALUES (-1, 0, 5, 'seed')"),
            )
            .map_err(|e| format!("seed failed: {e}"))?;
        }
        Ok(())
    }

    fn base_a(k: u64, j: u64) -> i64 {
        i64::try_from((k * 3 + j) % 50 + 1).unwrap_or(1)
    }

    fn expected_a(k: u64, j: u64) -> i64 {
        base_a(k, j) + i64::from(k % 4 == 3)
    }

    fn row_b(k: u64, j: u64) -> String {
        format!("s{k}j{j}")
    }

    fn values(k: u64, with_defaults: bool) -> String {
        (0..ROWS_PER_K)
            .map(|j| {
                if with_defaults {
                    format!(
                        "({k}, {j}, {}, '{}', DEFAULT, DEFAULT)",
                        base_a(k, j),
                        row_b(k, j)
                    )
                } else {
                    format!("({k}, {j}, {}, '{}')", base_a(k, j), row_b(k, j))
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn cols(with_defaults: bool) -> &'static str {
        if with_defaults {
            "(k, j, a, b, g, h)"
        } else {
            "(k, j, a, b)"
        }
    }

    /// 反復 `k` の「台帳つき INSERT」（再送の対象になる文）。
    fn op_stmt(k: u64) -> String {
        let op = format!("USING OPERATION_ID 'gen-{k}'");
        match k % 4 {
            1 => format!(
                "INSERT INTO {TABLE_G} {} VALUES {} {op}",
                cols(true),
                values(k, true)
            ),
            2 => format!(
                "INSERT INTO {TABLE_G} {} VALUES ({k}, 0, {}, '{}') {op}",
                cols(false),
                base_a(k, 0),
                row_b(k, 0)
            ),
            _ => format!(
                "INSERT INTO {TABLE_G} {} VALUES {} {op}",
                cols(false),
                values(k, false)
            ),
        }
    }

    /// 0・1 の形で、省略形と `DEFAULT` 形を入れ替えた同内容の文。
    fn swapped_stmt(k: u64) -> Option<String> {
        let op = format!("USING OPERATION_ID 'gen-{k}'");
        match k % 4 {
            0 => Some(format!(
                "INSERT INTO {TABLE_G} {} VALUES {} {op}",
                cols(true),
                values(k, true)
            )),
            1 => Some(format!(
                "INSERT INTO {TABLE_G} {} VALUES {} {op}",
                cols(false),
                values(k, false)
            )),
            _ => None,
        }
    }

    fn apply_k(core: &EngineCore, ctx: &PolicyContext, k: u64) -> Result<(), String> {
        let mut session = SessionState::default();
        match k % 4 {
            0 | 1 => {
                core.execute_sql_in_session(ctx, &mut session, &op_stmt(k))
                    .map_err(|e| format!("insert failed at k={k}: {e}"))?;
            }
            shape => {
                let mut stmts = vec!["BEGIN".to_string(), op_stmt(k)];
                if shape == 2 {
                    stmts.push(format!(
                        "INSERT INTO {TABLE_G} (k, j, a, b) VALUES ({k}, 1, {}, '{}')",
                        base_a(k, 1),
                        row_b(k, 1)
                    ));
                } else {
                    stmts.push(format!("UPDATE {TABLE_G} SET a = a + 1 WHERE k = {k}"));
                }
                stmts.push("COMMIT".to_string());
                let mut txn = core.new_session_transaction();
                for stmt in &stmts {
                    core.execute_sql_in_txn(ctx, &mut session, &mut txn, stmt)
                        .map_err(|e| format!("txn statement failed at k={k}: {e}"))?;
                }
            }
        }
        Ok(())
    }

    /// オラクル本体（純関数）。`rows` は実行者テナントの全行。戻り値は `(行数, 適用済みの k の個数)`。
    pub(super) fn check_rows(rows: &[Row]) -> Result<(u64, i64), String> {
        use std::collections::BTreeMap;
        let mut per_k: BTreeMap<i64, Vec<&Row>> = BTreeMap::new();
        for r in rows {
            per_k.entry(r.k).or_default().push(r);
        }
        for (k, group) in &per_k {
            let ku = u64::try_from(*k).map_err(|_| format!("negative k={k}"))?;
            let mut js: Vec<i64> = group.iter().map(|r| r.j).collect();
            js.sort_unstable();
            if js != [0, 1] {
                return Err(format!(
                    "statement is not all-or-nothing at k={k} (j={js:?})"
                ));
            }
            for r in group {
                let j = u64::try_from(r.j).map_err(|_| "negative j".to_string())?;
                if r.a != expected_a(ku, j) || r.b != row_b(ku, j) {
                    return Err(format!("unexpected base values at k={k} j={j}"));
                }
                if r.g != r.a * 2 {
                    return Err(format!("generated g does not follow a at k={k} j={j}"));
                }
                if r.h != format!("{}!", r.b) {
                    return Err(format!("generated h does not follow b at k={k} j={j}"));
                }
            }
        }
        let applied = i64::try_from(per_k.len()).map_err(|_| "overflow".to_string())?;
        if per_k.keys().copied().ne(0..applied) {
            return Err("applied k values are not a contiguous prefix from 0".to_string());
        }
        let n = u64::try_from(applied).map_err(|_| "overflow".to_string())?;
        Ok((n * ROWS_PER_K, applied))
    }

    fn verify_with(core: &EngineCore, ctx: &PolicyContext) -> Result<(u64, i64), String> {
        let state = check_rows(&read_rows(core, ctx)?)?;
        let seen = read_rows(core, &other_ctx()?)?;
        let seed = Row {
            k: -1,
            j: 0,
            a: 5,
            b: "seed".to_string(),
            g: 10,
            h: "seed!".to_string(),
        };
        if seen != [seed] {
            return Err(format!("other tenant rows changed (count={})", seen.len()));
        }
        Ok(state)
    }

    pub(super) fn verify_inner(path: &str) -> Result<(u64, i64), String> {
        let core = open_core(path)?;
        verify_with(&core, &tenant_ctx()?)
    }

    pub(super) fn write_inner(path: &str) -> Result<(), String> {
        let core = open_core(path)?;
        ensure_schema(&core)?;
        let ctx = tenant_ctx()?;
        let existing = read_rows(&core, &ctx)?;
        let first = u64::try_from(existing.len()).map_err(|_| "overflow".to_string())? / ROWS_PER_K;
        let stdout = std::io::stdout();
        let mut handle = stdout.lock();
        for k in first..first.saturating_add(MAX_ROWS) {
            apply_k(&core, &ctx, k)?;
            writeln!(
                handle,
                "COMMITTED op=gen-{k} rows={} n={}",
                (k + 1) * ROWS_PER_K,
                k + 1
            )
            .map_err(|e| format!("stdout write failed: {e}"))?;
            handle
                .flush()
                .map_err(|e| format!("stdout flush failed: {e}"))?;
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        Ok(())
    }

    fn expect_code(
        core: &EngineCore,
        ctx: &PolicyContext,
        sql: &str,
        want: &str,
    ) -> Result<(), String> {
        let mut session = SessionState::default();
        match core.execute_sql_in_session(ctx, &mut session, sql) {
            Err(e) if e.wire_code() == want => Ok(()),
            Err(e) => Err(format!("expected {want}, got {}: {e}", e.wire_code())),
            Ok(_) => Err(format!("a resend was wrongly accepted (expected {want})")),
        }
    }

    pub(super) fn finish_inner(path: &str) -> Result<(u64, i64), String> {
        let core = open_core(path)?;
        ensure_schema(&core)?;
        let ctx = tenant_ctx()?;
        let (mut rows, mut max) = verify_with(&core, &ctx)?;
        // 短い実行でも省略形・DEFAULT 形の双方を再送できるよう、少なくとも 2 件を適用しておく。
        while max < 2 {
            apply_k(
                &core,
                &ctx,
                u64::try_from(max).map_err(|_| "overflow".to_string())?,
            )?;
            (rows, max) = verify_with(&core, &ctx)?;
        }
        let applied = u64::try_from(max).map_err(|_| "overflow".to_string())?;
        for k in 0..applied {
            expect_code(&core, &ctx, &op_stmt(k), "23505")?;
            if let Some(s) = swapped_stmt(k) {
                expect_code(&core, &ctx, &s, "23505")?;
            }
        }
        if verify_with(&core, &ctx)? != (rows, max) {
            return Err("resends changed the table".to_string());
        }
        let last = applied - 1;
        let changed = op_stmt(last).replacen(&format!("'{}'", row_b(last, 0)), "'changed'", 1);
        if changed == op_stmt(last) {
            return Err("failed to build a changed resend".to_string());
        }
        expect_code(&core, &ctx, &changed, "22023")?;
        if verify_with(&core, &ctx)? != (rows, max) {
            return Err("the rejected changed resend changed the table".to_string());
        }
        apply_k(&core, &ctx, applied)?;
        let done = verify_with(&core, &ctx)?;
        if done != (rows + ROWS_PER_K, max + 1) {
            return Err(format!("unexpected state after the new k: {done:?}"));
        }
        Ok(done)
    }

    pub(super) fn run_self_check(path: &str) -> i32 {
        match self_check_inner(path) {
            Ok(()) => {
                println!("SELF-CHECK ok=true");
                0
            }
            Err(reason) => {
                println!("SELF-CHECK ok=false reason={reason}");
                1
            }
        }
    }

    fn mk_row(k: u64, j: u64) -> Row {
        let a = expected_a(k, j);
        let b = row_b(k, j);
        Row {
            k: i64::try_from(k).unwrap_or(0),
            j: i64::try_from(j).unwrap_or(0),
            a,
            g: a * 2,
            h: format!("{b}!"),
            b,
        }
    }

    fn self_check_inner(path: &str) -> Result<(), String> {
        let good: Vec<Row> = (0..2)
            .flat_map(|k| (0..2).map(move |j| mk_row(k, j)))
            .collect();
        if check_rows(&good) != Ok((4, 2)) {
            return Err("oracle rejected a valid state".to_string());
        }
        let mut bad_g = good.clone();
        bad_g[1].g += 1;
        let mut bad_h = good.clone();
        bad_h[2].h = "x".to_string();
        let mut bad_a = good.clone();
        bad_a[0].a += 1;
        bad_a[0].g = bad_a[0].a * 2;
        let partial: Vec<Row> = good[..3].to_vec();
        let gap: Vec<Row> = good[2..].to_vec();
        let dup: Vec<Row> = good.iter().cloned().chain([mk_row(0, 0)]).collect();
        for (label, rows) in [
            ("g mismatch", bad_g),
            ("h mismatch", bad_h),
            ("a mismatch", bad_a),
            ("partial statement", partial),
            ("gap in k", gap),
            ("duplicate row", dup),
        ] {
            if check_rows(&rows).is_ok() {
                return Err(format!("oracle accepted a bad state: {label}"));
            }
        }
        // DB 経由: 文の一部の行を DELETE した状態を verify 本体が検出する。
        let core = open_core(path)?;
        ensure_schema(&core)?;
        let ctx = tenant_ctx()?;
        apply_k(&core, &ctx, 0)?;
        verify_with(&core, &ctx)?;
        let mut session = SessionState::default();
        core.execute_sql_in_session(
            &ctx,
            &mut session,
            &format!("DELETE FROM {TABLE_G} WHERE k = 0 AND j = 1"),
        )
        .map_err(|e| format!("self-check delete failed: {e}"))?;
        if verify_with(&core, &ctx).is_ok() {
            return Err("oracle accepted a partial state written to the database".to_string());
        }
        Ok(())
    }
}

fn run_write_generated(path: &str) -> i32 {
    match generated::write_inner(path) {
        Ok(()) => 0,
        Err(reason) => {
            eprintln!("ERROR: {reason}");
            1
        }
    }
}

fn run_write_copy(path: &str) -> i32 {
    match copy_default::write_inner(path) {
        Ok(()) => 0,
        Err(reason) => {
            eprintln!("ERROR: {reason}");
            1
        }
    }
}

/// Issue #3762（TABLE-24・SQL-80）の `DEFAULT nextval` の列を省いた COPY の段（`*-copy` サブコマンド）。
/// 1 文 `K` 行の COPY が全か無かで永続化され、採番値が id の順に狭義単調増加することを SIGKILL 後に検証する。
mod copy_default {
    use super::*;
    use engine::core::CopyPlan;

    const COPY_TABLE: &str = "copy_rows";
    const COPY_SEQ: &str = "crash_copy_seq";
    /// 1 文の行数。
    const K: u64 = 3;

    /// `(id, n, via)`。
    type Row = (u64, i64, String);

    fn open_ready(path: &str) -> Result<EngineCore, String> {
        let core = open_core(path)?;
        let ctx = tenant_ctx()?;
        let mut session = SessionState::default();
        session.allow_ddl();
        for sql in [
            format!("CREATE SEQUENCE {COPY_SEQ}"),
            format!("CREATE TABLE {COPY_TABLE} (n BIGINT DEFAULT nextval('{COPY_SEQ}'), via TEXT)"),
        ] {
            match core.execute_sql_in_session_legacy(&ctx, &mut session, &sql) {
                Ok(_) => {}
                Err(e) if is_already_exists(&e) => {}
                Err(e) => return Err(format!("ddl failed ({sql}): {e}")),
            }
        }
        Ok(core)
    }

    fn stmt(first: u64) -> String {
        format!("COPY {COPY_TABLE} (id, via) FROM STDIN USING OPERATION_ID 'copy-{first}'")
    }

    fn data(first: u64, via: &str) -> String {
        (0..K).map(|i| format!("{}\t{via}\n", first + i)).collect()
    }

    /// COPY を開始→投入→確定する（wire-server の CopyIn 完了処理と同じ呼び出し順）。
    fn run_copy<'e>(
        core: &'e EngineCore,
        ctx: &PolicyContext,
        session: &mut SessionState,
        txn: &mut engine::sql::transaction::SessionTransaction<'e>,
        sql: &str,
        data: &str,
    ) -> Result<u64, SqlSurfaceError> {
        let CopyPlan::From(mut cs) = core.begin_copy_in_txn(ctx, session, txn, sql)? else {
            return Err(SqlSurfaceError::Internal {
                detail: "expected COPY FROM plan".to_string(),
            });
        };
        cs.feed(data.as_bytes())?;
        let batch = cs.finish()?;
        core.commit_copy_in_txn_in_session(ctx, session, txn, batch)
            .map(|o| o.rows_affected)
    }

    fn read_rows(core: &EngineCore, ctx: &PolicyContext) -> Result<Vec<Row>, String> {
        let result = core
            .execute_sql(
                ctx,
                &format!("SELECT id, n, via FROM {COPY_TABLE} LIMIT {SCAN_LIMIT}"),
            )
            .map_err(|e| format!("scan failed: {e}"))?;
        if result.rows.len() as u64 >= SCAN_LIMIT {
            return Err("row count reached this tool's scan limit".to_string());
        }
        let mut rows = Vec::new();
        for row in &result.rows {
            let n = match row.cells.get(1) {
                Some(Cell::SignedInteger(n)) => *n,
                other => return Err(format!("unexpected n cell for id={}: {other:?}", row.id)),
            };
            let via = match row.cells.get(2) {
                Some(Cell::Text(v)) => v.clone(),
                other => return Err(format!("unexpected via cell for id={}: {other:?}", row.id)),
            };
            rows.push((row.id, n, via));
        }
        rows.sort_unstable_by_key(|r| r.0);
        Ok(rows)
    }

    /// id 連続・`n` の狭義単調増加（1 以上）。
    fn check_order(rows: &[Row]) -> Result<(), String> {
        if rows.is_empty() {
            return Err("no rows found".to_string());
        }
        let mut prev = 0i64;
        for (index, (id, n, _)) in rows.iter().enumerate() {
            if *id != index as u64 + 1 {
                return Err(format!(
                    "id gap or duplicate: expected={} actual={id}",
                    index + 1
                ));
            }
            if *n < 1 || *n <= prev {
                return Err(format!(
                    "n is not strictly increasing in id order: id={id} n={n} previous={prev}"
                ));
            }
            prev = *n;
        }
        Ok(())
    }

    /// オラクル本体。戻り値は `(行数, 最大の n)`。3 行組（`via` が同じ）が欠けていれば部分適用として拒否する。
    pub(super) fn check_rows(rows: &[Row]) -> Result<(u64, i64), String> {
        check_order(rows)?;
        if !(rows.len() as u64).is_multiple_of(K) {
            return Err(format!(
                "row count {} is not a statement boundary",
                rows.len()
            ));
        }
        for (g, chunk) in rows.chunks(K as usize).enumerate() {
            let first = g as u64 * K + 1;
            let want = format!("copy-{first}");
            if chunk.iter().any(|r| r.2 != want) {
                return Err(format!(
                    "statement group starting at id={first} is partial or mixed"
                ));
            }
        }
        let max = rows.last().map_or(0, |r| r.1);
        Ok((rows.len() as u64, max))
    }

    fn verify_with(core: &EngineCore, ctx: &PolicyContext) -> Result<(u64, i64), String> {
        check_rows(&read_rows(core, ctx)?)
    }

    pub(super) fn verify_inner(path: &str) -> Result<(u64, i64), String> {
        let core = open_core(path)?;
        verify_with(&core, &tenant_ctx()?)
    }

    pub(super) fn write_inner(path: &str) -> Result<(), String> {
        let core = open_ready(path)?;
        let ctx = tenant_ctx()?;
        let existing = read_rows(&core, &ctx)?;
        let mut first = existing.len() as u64 + 1;
        let stdout = std::io::stdout();
        let mut handle = stdout.lock();
        for stmt_idx in 0..MAX_ROWS {
            let mut session = SessionState::default();
            let mut txn = core.new_session_transaction();
            if stmt_idx % ROLLBACK_EVERY == 0 {
                // 払い出し値をメモリ上で永続値より先行させる（ログ専用）。
                let probe_first = 1_000_000_000 + first;
                let _ = core.execute_sql_in_txn(&ctx, &mut session, &mut txn, "BEGIN");
                run_copy(
                    &core,
                    &ctx,
                    &mut session,
                    &mut txn,
                    &stmt(probe_first),
                    &data(probe_first, "rolledback"),
                )
                .map_err(|e| format!("rollback probe failed: {e}"))?;
                core.execute_sql_in_txn(&ctx, &mut session, &mut txn, "ROLLBACK")
                    .map_err(|e| format!("rollback failed: {e}"))?;
                writeln!(handle, "ROLLEDBACK first={probe_first}")
                    .map_err(|e| format!("stdout write failed: {e}"))?;
            }
            let mut session = SessionState::default();
            let mut txn = core.new_session_transaction();
            run_copy(
                &core,
                &ctx,
                &mut session,
                &mut txn,
                &stmt(first),
                &data(first, &format!("copy-{first}")),
            )
            .map_err(|e| format!("copy failed at first={first}: {e}"))?;
            let total = first + K - 1;
            let max = read_rows(&core, &ctx)?.last().map_or(0, |r| r.1);
            writeln!(handle, "COMMITTED op=copy-{first} rows={total} n={max}")
                .map_err(|e| format!("stdout write failed: {e}"))?;
            handle
                .flush()
                .map_err(|e| format!("stdout flush failed: {e}"))?;
            first = total + 1;
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        Ok(())
    }

    pub(super) fn finish_inner(path: &str) -> Result<(u64, i64), String> {
        let core = open_core(path)?;
        let ctx = tenant_ctx()?;
        let (rows, max) = verify_with(&core, &ctx)?;
        let first = rows - K + 1;
        let run = |via: &str| {
            let mut session = SessionState::default();
            let mut txn = core.new_session_transaction();
            run_copy(
                &core,
                &ctx,
                &mut session,
                &mut txn,
                &stmt(first),
                &data(first, via),
            )
        };
        // (i) 同じ op・同じ内容の再送は台帳が拒否し、表も採番位置も変えない。
        match run(&format!("copy-{first}")) {
            Err(e) if e.wire_code() == "23505" => {}
            other => return Err(format!("resend was not rejected with 23505: {other:?}")),
        }
        if verify_with(&core, &ctx)? != (rows, max) {
            return Err("resend changed the table".to_string());
        }
        // (ii) 内容違いの再送は 22023。
        match run("changed") {
            Err(e) if e.wire_code() == "22023" => {}
            other => {
                return Err(format!(
                    "mismatch probe was not rejected with 22023: {other:?}"
                ))
            }
        }
        // (iii) 新しい 1 行の採番値はちょうど max + 1（拒否が値を消費していない）。
        let id = rows + 1;
        let mut session = SessionState::default();
        let mut txn = core.new_session_transaction();
        run_copy(
            &core,
            &ctx,
            &mut session,
            &mut txn,
            &format!(
                "COPY {COPY_TABLE} (id, via) FROM STDIN USING OPERATION_ID 'copy-finish-{id}'"
            ),
            &format!("{id}\tfinish\n"),
        )
        .map_err(|e| format!("finish copy failed: {e}"))?;
        let after = read_rows(&core, &ctx)?;
        check_order(&after)?;
        let new_n = after.last().map_or(0, |r| r.1);
        if new_n != max + 1 {
            return Err(format!(
                "next value is {new_n}, expected {} (a rejected COPY consumed a value)",
                max + 1
            ));
        }
        Ok((after.len() as u64, new_n))
    }

    pub(super) fn run_self_check(_path: &str) -> i32 {
        match self_check_inner() {
            Ok(()) => {
                println!("SELF-CHECK ok=true");
                0
            }
            Err(reason) => {
                println!("SELF-CHECK ok=false reason={reason}");
                1
            }
        }
    }

    fn self_check_inner() -> Result<(), String> {
        let g = |first: u64, n0: i64| -> Vec<Row> {
            (0..K)
                .map(|i| (first + i, n0 + i as i64, format!("copy-{first}")))
                .collect()
        };
        let good: Vec<Row> = [g(1, 1), g(4, 4)].concat();
        if check_rows(&good) != Ok((6, 6)) {
            return Err("oracle rejected a valid sequence".to_string());
        }
        let mut missing_group = g(1, 1);
        missing_group.extend(g(7, 4));
        let mut duplicate = g(1, 1);
        duplicate.extend(g(1, 4));
        let mut reversed = g(1, 4);
        reversed.extend(g(4, 1));
        let mut partial = g(1, 1);
        partial.truncate(2);
        let mut mixed = g(1, 1);
        mixed[1].2 = "copy-9".to_string();
        let mut null_like = g(1, 1);
        null_like[0].1 = 0;
        let bad: [(&str, Vec<Row>); 6] = [
            ("missing group", missing_group),
            ("duplicate id", duplicate),
            ("reversed n", reversed),
            ("partial group", partial),
            ("mixed group", mixed),
            ("n below start", null_like),
        ];
        for (label, rows) in &bad {
            if check_rows(rows).is_ok() {
                return Err(format!("oracle accepted a bad sequence: {label}"));
            }
        }
        Ok(())
    }
}
