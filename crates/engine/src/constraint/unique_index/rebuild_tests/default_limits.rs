//! 1,024 行以下のまま、キーのバイト数だけで変更ログの既定の上限を超える作り直しが進むことの試験（TABLE-16、
//! Issue #4661。設計記録: `docs/design/unique-index-split-rebuild.md`）。
//!
//! 列の文字数と、1 commit の上限のバイト数を同じ [`SCALE`] 分の 1 に縮める（実寸では一時ファイルが 1.5 GB になる）。
//! 行数は実寸と同じなので、行の目安では小さい作り直しに見え、文の中で作ると commit の上限を超える。1 回に進める量は
//! 縮尺どおりではない（実寸は固定の 4 MiB、ここでは上限の 4 分の 1 で決まる）。

use super::limits::{section, with_admin};
use super::resume::*;
use super::*;
use crate::storage::change_log::CaptureLimits;
use std::path::PathBuf;
use std::sync::Arc;

const SCALE: usize = 100;

/// `columns` がどれも `width` 文字の `UNIQUE` 列である 1,000 行の表 `w` と、同じ形の `extra` 行の `src` を持つ、索引の
/// 無い DB。
fn seed(label: &str, columns: &[&str], width: usize, extra: usize) -> (CleanupGuard, PathBuf) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let declared: Vec<String> = columns.iter().map(|c| format!("{c} TEXT UNIQUE")).collect();
    let wide: Vec<String> = columns
        .iter()
        .map(|_| format!("lpad(CAST(id AS TEXT), {width}, 'x')"))
        .collect();
    let ids: Vec<String> = (1..=1000 + extra).map(|i| format!("({i})")).collect();
    let fill = |table: &str, from: usize, to: usize| {
        format!(
            "INSERT INTO {table} (id, {}) SELECT id, {} FROM ids WHERE id > {from} AND id <= {to}",
            columns.join(", "),
            wide.join(", ")
        )
    };
    let mut statements = vec![
        "CREATE TABLE ids (id INT PRIMARY KEY)".to_string(),
        format!("INSERT INTO ids (id) VALUES {}", ids.join(", ")),
        format!(
            "CREATE TABLE w (id INT PRIMARY KEY, {})",
            declared.join(", ")
        ),
    ];
    statements.extend((0..4).map(|i| fill("w", i * 250, (i + 1) * 250)));
    if extra > 0 {
        let plain: Vec<String> = columns.iter().map(|c| format!("{c} TEXT")).collect();
        statements.push(format!(
            "CREATE TABLE src (id INT PRIMARY KEY, {})",
            plain.join(", ")
        ));
        let step = |from: usize| fill("src", from, (from + 250).min(1000 + extra));
        statements.extend((1000..1000 + extra).step_by(250).map(step));
    }
    let statements: Vec<&str> = statements.iter().map(String::as_str).collect();
    super::rename::run(&path, &statements);
    with_admin(&path);
    delete_every_index_table(&path);
    (guard, path)
}

fn open(path: &Path) -> Arc<EngineCore> {
    let default = CaptureLimits::default();
    super::limits::open_with(
        path,
        CaptureLimits {
            max_payload_bytes: default.max_payload_bytes / SCALE,
            max_key_bytes: default.max_key_bytes / SCALE,
            ..default
        },
    )
}

/// `sql` が、自動コミットと Sync 区間の最初の文では失敗を見せず、明示 Tx では有限回の再試行で通る。
fn assert_progress(path: &Path, sql: &str, undo: &str) {
    for entry in ["autocommit", "section", "explicit"] {
        let core = open(path);
        let mut failures = 0;
        let attempt = || match entry {
            "autocommit" => exec(&core, "t1", sql),
            "section" => section(&core, &[sql]),
            _ => try_txn(&core, "t1", &["BEGIN", sql, "COMMIT"]),
        };
        while let Err(code) = attempt() {
            assert_eq!(code, "54000", "{entry}");
            failures += 1;
            assert!(failures < 60, "{entry}: no progress");
        }
        assert!(entry == "explicit" || failures <= 1, "{entry}: {failures}");
        exec(&core, "t1", undo).expect("undo");
        drop(core);
        delete_every_index_table(path);
    }
}

/// 1,000 行・10 万文字の `UNIQUE` 列が 2 本の表への 1 行の `INSERT`。
#[test]
fn one_row_into_a_small_table_with_two_wide_unique_columns() {
    let (_g, path) = seed("uniq-default-two", &["a", "b"], 100_000 / SCALE, 0);
    assert_progress(
        &path,
        "INSERT INTO w (id, a, b) VALUES (5000, 'n', 'n')",
        "DELETE FROM w WHERE id = 5000",
    );
}

/// 残り 1,000 行（5 万文字）の表への 1,300 行の `INSERT ... SELECT`。
#[test]
fn many_wide_rows_into_a_small_table_with_a_wide_unique_column() {
    let (_g, path) = seed("uniq-default-select", &["a"], 50_000 / SCALE, 1300);
    assert_progress(
        &path,
        "INSERT INTO w (id, a) SELECT id, a FROM src",
        "DELETE FROM w WHERE id > 1000",
    );
}
