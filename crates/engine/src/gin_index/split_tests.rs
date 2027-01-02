//! GIN 索引を分けて作る経路の試験（Issue #4669。設計記録: `docs/design/key-gin-index-rebuild.md`）。
//!
//! 小さい変更ログの上限で開き、文の中で作れない索引が、成功した書き込みのたびに少しずつ作られることを固定する。
//! 途中の状態でも検索は全行走査と一致し、完成した索引は一度に作ったものとバイト列で一致する。

use super::split::{self, parse_partial};
use super::*;
use crate::core::EngineCore;
use crate::policy::PolicyContext;
use crate::sql::mode::SessionState;
use crate::storage::change_log::CaptureLimits;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use redb::ReadableDatabase;
use std::path::Path;

const ROWS: i64 = 200;
/// 1 行の書き込みは収まり、[`ROWS`] 行分の作り直しは収まらない上限。1 回分は 25 キー。
const MAX_KEYS: usize = 100;
const TOUCH: &str = "UPDATE g SET note = 1 WHERE id = 5";
const INDEX: &str = "g_doc";

type Entries = Vec<(Vec<u8>, Vec<u8>)>;

fn context(tenant: &str) -> (PolicyContext, SessionState) {
    let ctx = PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant");
    let mut session = SessionState::default();
    session.allow_ddl();
    (ctx, session)
}

fn exec_as(core: &EngineCore, tenant: &str, sql: &str) -> Result<(), String> {
    let (ctx, mut session) = context(tenant);
    core.execute_sql_in_session(&ctx, &mut session, sql)
        .map(|_| ())
        .map_err(|e| e.wire_code().to_string())
}

fn exec(core: &EngineCore, sql: &str) {
    exec_as(core, "t1", sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn open(path: &Path, max_keys: Option<usize>) -> EngineCore {
    let mut storage = Storage::open(path).expect("open");
    let limits = CaptureLimits {
        max_keys: max_keys.unwrap_or(CaptureLimits::default().max_keys),
        ..CaptureLimits::default()
    };
    storage.enable_change_log_with(limits).expect("enable");
    EngineCore::from_storage(storage, Box::new(crate::kernel::CpuScalarProvider))
}

fn rows(ids: std::ops::RangeInclusive<i64>) -> String {
    ids.map(|i| format!("({i}, '{{\"k\": {i}}}', 0)"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// `t1` と `t2` の行と索引を作り、`t1` のマーカーだけを壊す。戻り値は一度に作った `t1`・`t2` の索引。
fn seed(path: &Path) -> (Entries, Entries) {
    {
        let core = open(path, None);
        exec(
            &core,
            "CREATE TABLE g (id INT PRIMARY KEY, doc JSONB, note INT)",
        );
        exec(
            &core,
            &format!("INSERT INTO g (id, doc, note) VALUES {}", rows(1..=ROWS)),
        );
        let other = format!("INSERT INTO g (id, doc, note) VALUES {}", rows(1001..=1020));
        exec_as(&core, "t2", &other).expect("other tenant");
        exec(&core, "CREATE INDEX g_doc ON g USING gin (doc)");
    }
    let built = (entries(path, "t1"), entries(path, "t2"));
    let db = redb::Database::open(path).expect("open");
    let txn = db.begin_write().expect("write");
    let name = user_gin_table_name(INDEX);
    txn.open_table(user_gin_table_def(&name))
        .expect("index")
        .insert(("t1", MARKER_SUBKEY.as_slice()), [0u8; 4].as_slice())
        .expect("insert");
    txn.commit().expect("commit");
    built
}

fn read_entries(core: &EngineCore, tenant: &str) -> Entries {
    let txn = core.storage_handle().db().begin_read().expect("read");
    let table = txn
        .open_table(user_gin_table_def(&user_gin_table_name(INDEX)))
        .expect("index");
    let start = (tenant, [].as_slice());
    let end = (tenant, [0xffu8].as_slice());
    table
        .range::<(&str, &[u8])>(start..end)
        .expect("range")
        .map(|e| {
            let (k, v) = e.expect("entry");
            (k.value().1.to_vec(), v.value().to_vec())
        })
        .collect()
}

fn entries(path: &Path, tenant: &str) -> Entries {
    read_entries(&open(path, None), tenant)
}

fn marker(core: &EngineCore) -> Option<Vec<u8>> {
    read_entries(core, "t1")
        .into_iter()
        .find(|(k, _)| k == &MARKER_SUBKEY)
        .map(|(_, v)| v)
}

/// 作りかけの位置。作りかけでなければ `None`。
fn position(core: &EngineCore) -> Option<u64> {
    let signature = signature_of(GinOpClass::JsonbOps, "doc").expect("signature");
    parse_partial(&marker(core)?, &signature).map(RowId::to_index_raw)
}

fn audit(core: &EngineCore) -> (bool, usize, usize) {
    let (ctx, _) = context("t1");
    let audit = core.verify_gin_index_read_only(&ctx, INDEX).expect("audit");
    (audit.marker_valid, audit.missing, audit.stale)
}

/// 休みを終わらせてから 1 文を実行する（成功した文の後に 1 回分が進む）。
fn step_with(core: &EngineCore, sql: &str) {
    core.storage_handle()
        .pending_rebuilds()
        .end_rests_for_test();
    exec(core, sql);
}

/// 完成するまで書き込む。戻り値は書き込みの回数。
fn finish(core: &EngineCore) -> usize {
    for n in 1..=200 {
        step_with(core, TOUCH);
        if audit(core).0 {
            return n;
        }
    }
    panic!("no progress: {:?}", position(core));
}

/// 消し残しを消し終わり、作りかけが置かれるまで書き込む。
fn until_partial(core: &EngineCore) {
    for _ in 0..100 {
        if position(core).is_some() {
            return;
        }
        assert!(marker(core).is_none() || marker(core) == Some(vec![0; 4]));
        step_with(core, TOUCH);
    }
    panic!("never partial");
}

/// 位置が `bound` を超えるまで書き込む。
fn past(core: &EngineCore, bound: u64) {
    for _ in 0..200 {
        if position(core).is_some_and(|p| p > bound) {
            return;
        }
        step_with(core, TOUCH);
    }
    panic!("never past {bound}: {:?}", position(core));
}

fn ids(core: &EngineCore, k: i64) -> String {
    let (ctx, mut session) = context("t1");
    let sql = format!("SELECT id FROM g WHERE doc @> '{{\"k\": {k}}}' LIMIT 10");
    let found = core
        .execute_sql_in_session(&ctx, &mut session, &sql)
        .expect("select");
    format!("{found:?}")
}

fn scan_ids(core: &EngineCore, k: i64) -> String {
    let (ctx, mut session) = context("t1");
    let sql = format!("SELECT id FROM g WHERE id = {k} LIMIT 10");
    let found = core
        .execute_sql_in_session(&ctx, &mut session, &sql)
        .expect("select");
    format!("{found:?}")
}

#[test]
fn successful_writes_build_the_index_in_steps() {
    let path = unique_db_path("gin-split-steps");
    let _g = CleanupGuard(path.clone());
    let (own, other) = seed(&path);
    let mut positions = Vec::new();
    // 書き込みのたびに開き直しても（覚えと登録が消えても）、続きから進む。
    loop {
        let core = open(&path, Some(MAX_KEYS));
        let before = core.storage_handle().current_generation().expect("lsn");
        step_with(&core, TOUCH);
        let after = core.storage_handle().current_generation().expect("lsn");
        assert!(after - before <= 2, "the statement and one step");
        assert_eq!(read_entries(&core, "t2"), other, "another tenant");
        if audit(&core).0 {
            break;
        }
        positions.push(position(&core));
        assert_eq!(ids(&core, 199), scan_ids(&core, 199), "{positions:?}");
        assert!(positions.len() < 100, "{positions:?}");
    }
    assert!(positions.len() > 3, "{positions:?}");
    let reached: Vec<_> = positions.iter().flatten().collect();
    assert!(reached.windows(2).all(|w| w[0] < w[1]), "{positions:?}");
    assert_eq!(entries(&path, "t1"), own);
}

#[test]
fn writes_on_both_sides_of_the_position_keep_the_index_right() {
    let path = unique_db_path("gin-split-writes");
    let _g = CleanupGuard(path.clone());
    seed(&path);
    let core = open(&path, Some(MAX_KEYS));
    let mut n = 0;
    while !audit(&core).0 {
        n += 1;
        assert!(n < 100, "no progress");
        let sql = match n % 4 {
            0 => format!(
                "UPDATE g SET doc = '{{\"k\": {}}}' WHERE id = {n}",
                5000 + n
            ),
            1 => format!(
                "UPDATE g SET doc = '{{\"k\": {}}}' WHERE id = {}",
                5000 + n,
                200 - n
            ),
            2 => format!("DELETE FROM g WHERE id = {}", n * 2),
            _ => format!(
                "INSERT INTO g (id, doc, note) VALUES {}",
                rows(300 + n..=300 + n)
            ),
        };
        step_with(&core, &sql);
    }
    assert_eq!(audit(&core), (true, 0, 0));
}

/// 位置より後ろの行は書き手が保たないので、作りかけの間の大量の追加が上限に当たらない。
#[test]
fn a_bulk_insert_is_not_charged_for_the_unread_part() {
    let path = unique_db_path("gin-split-bulk");
    let _g = CleanupGuard(path.clone());
    seed(&path);
    let core = open(&path, Some(MAX_KEYS));
    until_partial(&core);
    let insert = format!("INSERT INTO g (id, doc, note) VALUES {}", rows(301..=330));
    step_with(&core, &insert);
    finish(&core);
    assert_eq!(audit(&core), (true, 0, 0));
}

/// 位置より前の行を保つ分が収まらなければ無効へ戻し、残ったエントリを消し終わってから作りかけを置く。
#[test]
fn an_update_too_large_to_maintain_restarts_the_build() {
    let path = unique_db_path("gin-split-restart");
    let _g = CleanupGuard(path.clone());
    seed(&path);
    let core = open(&path, Some(MAX_KEYS));
    past(&core, 60);
    let update = "UPDATE g SET doc = '{\"k\": 7000}' WHERE id <= 30";
    exec(&core, update);
    // 消している間は無効のまま。作りかけを置くのは空になってから。
    assert_eq!(position(&core), None);
    let mut invalid = 0;
    while position(&core).is_none() {
        assert!(marker(&core).is_none());
        invalid += 1;
        assert!(invalid < 100);
        step_with(&core, TOUCH);
    }
    assert!(invalid > 1, "{invalid}");
    finish(&core);
    assert_eq!(audit(&core), (true, 0, 0));
}

#[test]
fn a_partial_index_keeps_the_value_limits() {
    let path = unique_db_path("gin-split-limits");
    let _g = CleanupGuard(path.clone());
    seed(&path);
    let core = open(&path, Some(MAX_KEYS));
    until_partial(&core);
    let long = "x".repeat(5000);
    for sql in [
        format!("UPDATE g SET doc = '{{\"k\": \"{long}\"}}' WHERE id = 1"),
        format!("UPDATE g SET doc = '{{\"k\": \"{long}\"}}' WHERE id = 199"),
        format!("INSERT INTO g (id, doc, note) VALUES (900, '{{\"k\": \"{long}\"}}', 0)"),
    ] {
        assert_eq!(exec_as(&core, "t1", &sql), Err("54000".to_string()));
    }
}

/// 列の改名は位置を保つ。`TRUNCATE` は空の完成した索引にする。
#[test]
fn a_rename_keeps_the_position() {
    let path = unique_db_path("gin-split-rename");
    let _g = CleanupGuard(path.clone());
    seed(&path);
    let core = open(&path, Some(MAX_KEYS));
    until_partial(&core);
    let before = position(&core).expect("partial");
    exec(&core, "ALTER TABLE g RENAME COLUMN doc TO body");
    let signature = signature_of(GinOpClass::JsonbOps, "body").expect("signature");
    let carried = parse_partial(&marker(&core).expect("marker"), &signature);
    assert_eq!(carried.map(RowId::to_index_raw), Some(before));
    finish(&core);
    assert_eq!(audit(&core), (true, 0, 0));
    drop(core);
    let core = open(&path, None);
    exec(&core, "TRUNCATE TABLE g");
    assert_eq!(audit(&core), (true, 0, 0));
}

/// 明示 Tx の中では進まず、次の Tx が writer を取る前に 1 回分だけ進む。取り消した Tx は登録しない。
#[test]
fn an_explicit_transaction_does_not_advance_inside() {
    let path = unique_db_path("gin-split-explicit");
    let _g = CleanupGuard(path.clone());
    let (own, _) = seed(&path);
    let core = open(&path, Some(MAX_KEYS));
    let (ctx, mut session) = context("t1");
    let mut txn = core.new_session_transaction();
    let mut run = |sql: &str| {
        core.execute_sql_in_txn(&ctx, &mut session, &mut txn, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    };
    let pending = core.storage_handle().pending_rebuilds();
    for sql in ["BEGIN", TOUCH, "ROLLBACK", "BEGIN", TOUCH, "COMMIT"] {
        run(sql);
    }
    // 消したのはマーカーだけで、登録は次の Tx の開始で登録簿へ移る。
    assert!(pending.tables_for_test("t1").is_empty());
    let committed = read_entries(&core, "t1").len();
    assert_eq!(committed, own.len() - 1);
    pending.end_rests_for_test();
    for sql in ["BEGIN", TOUCH] {
        run(sql);
    }
    assert_eq!(pending.tables_for_test("t1"), ["g"]);
    run("COMMIT");
    let advanced = read_entries(&core, "t1").len();
    assert!(
        advanced < committed && advanced + 40 > committed,
        "{committed} {advanced}"
    );
}

/// 1 行が 1 回分に入らず失敗しても、文は成功したままで、しばらく試さない。
#[test]
fn a_failing_step_leaves_the_statement_successful() {
    let path = unique_db_path("gin-split-blocked");
    let _g = CleanupGuard(path.clone());
    seed(&path);
    {
        // 1 行目を、この後の上限の 1 commit に収まらない大きさにする（索引は無効のまま）。
        let core = open(&path, None);
        let keys = (0..80)
            .map(|i| format!("\"a{i}\": {i}"))
            .collect::<Vec<_>>()
            .join(", ");
        exec(
            &core,
            &format!("UPDATE g SET doc = '{{{keys}}}' WHERE id = 1"),
        );
        let txn = core.storage_handle().db().begin_write().expect("write");
        txn.open_table(user_gin_table_def(&user_gin_table_name(INDEX)))
            .expect("index")
            .retain(|k, _| k.0 != "t1")
            .expect("clear");
        txn.commit().expect("commit");
    }
    let core = open(&path, Some(MAX_KEYS));
    let touch = "UPDATE g SET note = 2 WHERE id = 5";
    let pending = core.storage_handle().pending_rebuilds();
    step_with(&core, touch);
    assert_eq!(position(&core), None);
    assert!(
        pending.tables_for_test("t1").is_empty(),
        "dropped after the failure"
    );
    for n in 0..8 {
        step_with(&core, touch);
        assert!(pending.tables_for_test("t1").is_empty(), "{n}");
        assert!(pending.rest_until_for_test("t1").is_none(), "{n}: tried");
    }
    step_with(&core, touch);
    assert!(pending.rest_until_for_test("t1").is_some(), "tried again");
    drop(core);
    // どの入口でも、1 回分の失敗は結果と Tx の状態を変えない。覚えを空にするため開き直して試す。
    for entrance in ["copy", "explicit", "section"] {
        let core = open(&path, Some(MAX_KEYS));
        let pending = core.storage_handle().pending_rebuilds();
        let (ctx, mut session) = context("t1");
        let mut txn = core.new_session_transaction();
        match entrance {
            "copy" => {
                let crate::core::CopyPlan::From(mut state) = core
                    .begin_copy(&ctx, &session, "COPY g (id, doc, note) FROM STDIN")
                    .expect("begin copy")
                else {
                    panic!("copy in expected");
                };
                state.feed(b"900\t{}\t0\n").expect("feed");
                core.commit_copy_in(&ctx, state.finish().expect("finish"))
                    .expect("copy");
            }
            "explicit" => {
                for sql in ["BEGIN", touch, "COMMIT", "BEGIN", touch, "COMMIT"] {
                    core.execute_sql_in_txn(&ctx, &mut session, &mut txn, sql)
                        .unwrap_or_else(|e| panic!("{sql}: {e}"));
                }
            }
            _ => {
                for _ in 0..2 {
                    let prepared = core
                        .parse_sql_prepared_with_declared_in_session(&session, touch, &[])
                        .expect("parse");
                    let parsed = core
                        .bind_prepared_in_txn(&session, &txn, &prepared, &[])
                        .expect("bind");
                    assert!(core
                        .begin_sync_section_transaction(&mut txn, &session, &parsed)
                        .expect("begin"));
                    core.execute_prepared_in_txn(&ctx, &mut session, &mut txn, &prepared, &parsed)
                        .expect("execute");
                    assert!(txn.is_sync_section_active(), "{entrance}");
                    txn.commit_implicit(&mut session).expect("commit");
                }
            }
        }
        assert!(
            pending.rest_until_for_test("t1").is_some(),
            "{entrance}: tried"
        );
        assert_eq!(position(&core), None, "{entrance}");
    }
}

/// 最大の rowid の行があっても、位置はあふれず、完成する。
#[test]
fn a_row_with_the_largest_rowid_is_indexed() {
    let path = unique_db_path("gin-split-max");
    let _g = CleanupGuard(path.clone());
    seed(&path);
    let core = open(&path, Some(MAX_KEYS));
    {
        let txn = core.storage_handle().db().begin_write().expect("write");
        {
            let name = user_rows_table_name("g");
            let mut table = txn.open_table(user_rows_table_def(&name)).expect("rows");
            let row = table
                .get(("t1", 1u64))
                .expect("get")
                .map(|g| g.value().to_vec())
                .or_else(|| {
                    let first = table.range(("t1", 0u64)..).expect("range").next()?;
                    Some(first.expect("row").1.value().to_vec())
                })
                .expect("a row");
            table
                .insert(("t1", u64::MAX), row.as_slice())
                .expect("insert");
        }
        txn.commit().expect("commit");
    }
    finish(&core);
    assert_eq!(audit(&core), (true, 0, 0));
}

/// 1 回分の commit は行を変えない commit として変更ログに残り、途中の各時点への復元と、増分の適用
/// （レプリカの適用と同じ経路）で、その時点の索引が再現する。
#[test]
fn every_step_is_recorded_and_restores_at_its_point() {
    use crate::storage::{
        apply_incremental_segments, chain_point_of, restore_to_point, ArchiveOptions, PitrTarget,
    };
    use std::os::unix::fs::PermissionsExt;
    let path = unique_db_path("gin-split-pitr");
    let _g = CleanupGuard(path.clone());
    seed(&path);
    let out = crate::test_util::temp_db::TempDir::new("gin-split-pitr-out");
    let archive = crate::test_util::temp_db::TempDir::new("gin-split-pitr-arc");
    for dir in [out.path(), archive.path()] {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    let core = open(&path, Some(MAX_KEYS));
    let base = out.path().join("base.backup");
    core.storage_handle()
        .export_snapshot(&base)
        .expect("backup");
    let point = chain_point_of(&base).expect("point");
    let mut moments = Vec::new();
    while !audit(&core).0 {
        step_with(&core, TOUCH);
        let lsn = core.storage_handle().current_generation().expect("lsn");
        moments.push((lsn, read_entries(&core, "t1")));
        assert!(moments.len() < 100);
    }
    let segment = out.path().join("all.seg");
    core.export_incremental(&point, &segment)
        .expect("increment");
    let mut opts = ArchiveOptions::new(archive.path());
    opts.segment_bytes = 1;
    core.storage_handle()
        .archive_change_log(&opts)
        .expect("archive");
    drop(core);
    let restored = out.path().join("restored.work");
    let mut partial = 0;
    for (lsn, expected) in &moments {
        std::fs::copy(&base, &restored).expect("copy");
        restore_to_point(&restored, &[], Some(archive.path()), PitrTarget::Lsn(*lsn))
            .unwrap_or_else(|e| panic!("{lsn}: {e}"));
        assert_eq!(&entries(&restored, "t1"), expected, "{lsn}");
        partial += usize::from(position(&open(&restored, None)).is_some());
    }
    assert!(partial > 1, "{partial}");
    std::fs::copy(&base, &restored).expect("copy");
    apply_incremental_segments(&restored, &[segment]).expect("apply");
    assert_eq!(
        Some(&entries(&restored, "t1")),
        moments.last().map(|m| &m.1)
    );
    // 途中の時点から続けて完成する。
    let middle = moments.get(moments.len() / 2).expect("middle").0;
    std::fs::copy(&base, &restored).expect("copy");
    restore_to_point(
        &restored,
        &[],
        Some(archive.path()),
        PitrTarget::Lsn(middle),
    )
    .expect("restore");
    let core = open(&restored, Some(MAX_KEYS));
    finish(&core);
    assert_eq!(audit(&core), (true, 0, 0));
}

/// 表の改名・削除・作り直しで古くなった登録は外れ、新しい名前への書き込みから作り直せる。
#[test]
fn a_renamed_or_dropped_table_leaves_no_stale_work() {
    let path = unique_db_path("gin-split-ddl");
    let _g = CleanupGuard(path.clone());
    seed(&path);
    let core = open(&path, Some(MAX_KEYS));
    until_partial(&core);
    let pending = core.storage_handle().pending_rebuilds();
    exec(&core, "ALTER TABLE g RENAME TO g2");
    for _ in 0..200 {
        step_with(&core, "UPDATE g2 SET note = 1 WHERE id = 5");
        if audit(&core).0 {
            break;
        }
    }
    assert_eq!(audit(&core), (true, 0, 0));
    assert!(!pending.tables_for_test("t1").contains(&"g".to_string()));
    exec(&core, "DROP TABLE g2");
    exec(
        &core,
        "CREATE TABLE g (id INT PRIMARY KEY, doc JSONB, note INT)",
    );
    exec(&core, "CREATE INDEX g_doc ON g USING gin (doc)");
    step_with(&core, "INSERT INTO g (id, doc, note) VALUES (1, '{}', 0)");
    assert_eq!(audit(&core), (true, 0, 0));
}

/// ドライバの拡張クエリ（Sync 区間の暗黙 Tx）だけで書いても、確定のたびに進んで完成する。
#[test]
fn writes_through_sync_sections_build_the_index() {
    let path = unique_db_path("gin-split-section");
    let _g = CleanupGuard(path.clone());
    seed(&path);
    let core = open(&path, Some(MAX_KEYS));
    let (ctx, mut session) = context("t1");
    let mut txn = core.new_session_transaction();
    for _ in 0..200 {
        core.storage_handle()
            .pending_rebuilds()
            .end_rests_for_test();
        let prepared = core
            .parse_sql_prepared_with_declared_in_session(&session, TOUCH, &[])
            .expect("parse");
        let parsed = core
            .bind_prepared_in_txn(&session, &txn, &prepared, &[])
            .expect("bind");
        assert!(core
            .begin_sync_section_transaction(&mut txn, &session, &parsed)
            .expect("begin"));
        core.execute_prepared_in_txn(&ctx, &mut session, &mut txn, &prepared, &parsed)
            .expect("execute");
        txn.commit_implicit(&mut session).expect("commit");
        if audit(&core).0 {
            break;
        }
    }
    assert_eq!(audit(&core), (true, 0, 0));
}

/// 無効へ戻すたびに、分割を見送る書き込みの回数が延びる（作っては戻すを書き込みのたびに繰り返さない）。
#[test]
fn a_repeated_restart_backs_off() {
    let path = unique_db_path("gin-split-backoff");
    let _g = CleanupGuard(path.clone());
    seed(&path);
    let core = open(&path, Some(MAX_KEYS));
    for (value, skipped) in [(7000, 7), (8000, 15)] {
        past(&core, 60);
        exec(
            &core,
            &format!("UPDATE g SET doc = '{{\"k\": {value}}}' WHERE id <= 30"),
        );
        assert_eq!(position(&core), None);
        let left = read_entries(&core, "t1");
        for n in 0..skipped {
            if n == 0 {
                // 明示 Tx の開始も、無効へ戻す前からの登録を進めない。
                let (ctx, mut session) = context("t1");
                let mut txn = core.new_session_transaction();
                core.storage_handle()
                    .pending_rebuilds()
                    .end_rests_for_test();
                for sql in ["BEGIN", TOUCH, "COMMIT"] {
                    core.execute_sql_in_txn(&ctx, &mut session, &mut txn, sql)
                        .unwrap_or_else(|e| panic!("{sql}: {e}"));
                }
            } else {
                step_with(&core, TOUCH);
            }
            assert_eq!(read_entries(&core, "t1"), left, "write {n}");
        }
        step_with(&core, TOUCH);
        assert_ne!(read_entries(&core, "t1"), left);
    }
    finish(&core);
    assert_eq!(audit(&core), (true, 0, 0));
}

/// 消し残しを消す回でも、続けて読む 1 行目を合わせた量が上限を超えるなら、行は次の回に回す。
#[test]
fn clearing_and_a_large_first_row_are_not_committed_together() {
    let path = unique_db_path("gin-split-clear-row");
    let _g = CleanupGuard(path.clone());
    seed(&path);
    let fields: Vec<String> = (0..45).map(|i| format!("\"f{i}\": {}", 9000 + i)).collect();
    {
        let core = open(&path, None);
        exec(
            &core,
            &format!(
                "UPDATE g SET doc = '{{{}}}' WHERE id = 1",
                fields.join(", ")
            ),
        );
    }
    let expected = entries(&path, "t1");
    {
        let db = redb::Database::open(&path).expect("open");
        let txn = db.begin_write().expect("write");
        {
            let mut index = txn
                .open_table(user_gin_table_def(&user_gin_table_name(INDEX)))
                .expect("index");
            let start = ("t1", [].as_slice());
            let end = ("t1", [0xffu8].as_slice());
            index.retain_in(start..end, |_, _| false).expect("clear");
            for i in 0..20u8 {
                index
                    .insert(("t1", [1u8, i].as_slice()), [].as_slice())
                    .expect("leftover");
            }
        }
        txn.commit().expect("commit");
    }
    let core = open(&path, Some(MAX_KEYS));
    step_with(&core, TOUCH);
    assert_eq!(position(&core), Some(1), "leftovers only");
    finish(&core);
    assert_eq!(audit(&core), (true, 0, 0));
    assert_eq!(read_entries(&core, "t1"), expected);
}

/// 時間の予算が無くても、どの回も位置が進むか残りのキーが減る（確定だけを繰り返さない）。
#[test]
fn every_step_makes_progress_without_any_time() {
    let path = unique_db_path("gin-split-progress");
    let _g = CleanupGuard(path.clone());
    let (own, _) = seed(&path);
    let core = open(&path, Some(MAX_KEYS));
    let storage = core.storage_handle();
    let mut last = (position(&core), read_entries(&core, "t1").len());
    for _ in 0..1000 {
        let txn = storage
            .begin_rebuild_txn(false, std::time::Duration::from_secs(5))
            .expect("write");
        let step = split::advance(&txn, "t1", "g", INDEX, std::time::Duration::ZERO).expect("step");
        if step == split::GinStep::Done {
            assert_eq!(read_entries(&core, "t1"), own);
            return;
        }
        crate::recovery::commit_boundary::commit_cleanup(storage, txn).expect("commit");
        let now = (position(&core), read_entries(&core, "t1").len());
        let advanced = match (last.0, now.0) {
            _ if audit(&core).0 => true,
            (Some(before), Some(after)) => after > before,
            (None, Some(_)) => true,
            (None, None) => now.1 < last.1,
            (Some(_), None) => false,
        };
        assert!(advanced, "{last:?} -> {now:?}");
        last = now;
    }
    panic!("never complete: {last:?}");
}

/// `ROLLBACK TO` は、作りかけの位置の前後の行への書き込みも、無効へ戻した控えも取り消す。
#[test]
fn rollback_to_keeps_the_partial_index_and_no_backoff() {
    let path = unique_db_path("gin-split-savepoint");
    let _g = CleanupGuard(path.clone());
    seed(&path);
    let core = open(&path, Some(MAX_KEYS));
    past(&core, 60);
    let at = position(&core);
    let (ctx, mut session) = context("t1");
    let mut txn = core.new_session_transaction();
    for sql in [
        "BEGIN",
        "SAVEPOINT s",
        "UPDATE g SET doc = '{\"k\": 7000}' WHERE id <= 30",
        "ROLLBACK TO SAVEPOINT s",
        "UPDATE g SET doc = '{\"k\": 7001}' WHERE id = 2",
        "SAVEPOINT t",
        "DELETE FROM g WHERE id = 3",
        "UPDATE g SET doc = '{\"k\": 7002}' WHERE id = 190",
        "ROLLBACK TO SAVEPOINT t",
        "UPDATE g SET doc = '{\"k\": 7003}' WHERE id = 191",
        "COMMIT",
    ] {
        core.execute_sql_in_txn(&ctx, &mut session, &mut txn, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    assert_eq!(position(&core), at);
    // 見送りが残っていなければ、次の書き込みで位置が進む。
    step_with(&core, TOUCH);
    assert!(position(&core) > at, "{at:?} {:?}", position(&core));
    finish(&core);
    assert_eq!(audit(&core), (true, 0, 0));
}

/// 分割実行の DML と、HTTP 表層が使う束縛済みの入口でも、成功した書き込みの後に 1 回分が進む。
#[test]
fn partitioned_and_bound_writes_build_the_index() {
    let path = unique_db_path("gin-split-bound");
    let _g = CleanupGuard(path.clone());
    seed(&path);
    let core = open(&path, Some(MAX_KEYS));
    past(&core, 30);
    let (ctx, session) = context("t1");
    let op = |id: &str| crate::recovery::required_op_id::OperationId::parse(id).expect("id");
    let rest = || {
        core.storage_handle()
            .pending_rebuilds()
            .end_rests_for_test()
    };
    for (n, sql) in [
        "UPDATE g SET note = 3 WHERE id < 9 USING OPERATION_ID 'p1' PARTITIONED CHUNK 3",
        "bound update",
    ]
    .into_iter()
    .enumerate()
    {
        let before = position(&core);
        rest();
        if n == 0 {
            exec(&core, sql);
        } else {
            core.execute_bound_predicate_update_in_session(
                &ctx,
                &session,
                "g",
                Some(&op("h1")),
                |_| {
                    Ok((
                        vec![(
                            "note".to_string(),
                            crate::sql::allowlist::InsertLiteral::Number("4".to_string()),
                        )],
                        vec![crate::sql::allowlist::WherePredicate::Equality {
                            column: "id".to_string(),
                            value: "180".to_string(),
                        }],
                    ))
                },
            )
            .expect("update");
        }
        assert!(position(&core) > before, "{sql}: {before:?}");
    }
    finish(&core);
    assert_eq!(audit(&core), (true, 0, 0));
}

/// 明示 Tx の開始で進める GIN の 1 回分は、中断では見送らず、writer を取れなくてもテナントを休ませず、
/// 一意キー索引の 1 回分を進めた扱いにもしない。
#[test]
fn a_registered_gin_step_does_not_get_in_the_way() {
    use crate::constraint::rebuild::advance_registered;
    let path = unique_db_path("gin-split-registered");
    let _g = CleanupGuard(path.clone());
    seed(&path);
    let core = open(&path, Some(MAX_KEYS));
    past(&core, 0);
    let storage = core.storage_handle();
    let pending = storage.pending_rebuilds();
    let step = || {
        pending.end_rests_for_test();
        advance_registered(storage, "t1", None).map(|carried| {
            let advanced = carried.advanced();
            carried.finish();
            advanced
        })
    };

    // writer を取れない回。休みを終わらせずに、次が進む。
    let held = storage
        .begin_rebuild_txn(false, std::time::Duration::from_secs(5))
        .expect("writer");
    assert_eq!(step(), None);
    drop(held);
    let before = position(&core);
    let carried = advance_registered(storage, "t1", None).expect("not resting");
    assert!(!carried.advanced(), "a gin step is not a key step");
    carried.finish();
    assert!(position(&core) > before);

    // 占有を取った後に期限で中断した回（確認点を 1 つずつずらして起こす）。登録は残り、次が進む。
    let mut interrupted = false;
    for n in 0..4 {
        let before = position(&core);
        let claimed = {
            let _expired = crate::interrupt::install_fire_after_checks_counting_immediate(n);
            step()
        };
        if position(&core) != before {
            continue;
        }
        interrupted |= claimed.is_some();
        assert_eq!(pending.tables_for_test("t1"), ["g"], "{n}");
        step();
        assert!(position(&core) > before, "{n}: not blocked");
    }
    assert!(interrupted);
}
