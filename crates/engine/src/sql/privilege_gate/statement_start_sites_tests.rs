//! `BEGIN` の時点のスナップショットを読む箇所の一覧（SQL-40 のポインタ）。
//!
//! 明示 Tx の読み取りの権限は、文の開始時点の確定済みの状態でも判定する（`read::require_at_statement_start`）。
//! ゲートへは `AclSource::Begin` で渡す（最新のスナップショットの `AclSource::Snapshot` には重ねない）。占有を遅らせる
//! 暗黙 Tx の文の時点（`TxnReadSource::StatementSnapshot`。Issue #4675）は `AclSource::Snapshot` で、ここには数えない。
//! ファイルごとの件数を突き合わせる。増減すると失敗するので、追加した箇所の扱いを確かめてから一覧を直す。

use std::collections::BTreeMap;
use std::path::Path;

/// `BEGIN` の時点のスナップショットを扱う綴り。
const PATTERNS: [&str; 4] = [
    "TxnReadSource::BeginSnapshot",
    "describe_snapshot(",
    "AclSource::Begin",
    "RegSrc::Snapshot",
];

/// （ファイル、出現数、権限の判定の扱い）。
const SITES: &[(&str, usize, &str)] = &[
    (
        "core.rs",
        23,
        "privilege gates judge both points; other sites read definitions and rows",
    ),
    ("core/acl_points.rs", 2, "selects both points"),
    (
        "core/failed_parse_gate.rs",
        4,
        "failed statements, judged at the points given by AclPoints",
    ),
    (
        "core/merge_exec.rs",
        1,
        "binding only; the statement writes",
    ),
    (
        "core/plpgsql_host.rs",
        8,
        "embedded statements pass the parse gate; the rest read definitions",
    ),
    ("core/plpgsql_validate.rs", 1, "judges both points"),
    ("core/reg_scope.rs", 1, "schema usage judged at both points"),
    (
        "core/routine_call.rs",
        2,
        "sequence privileges judged at both points",
    ),
    (
        "core/row_lock_exec.rs",
        2,
        "definitions and row policies; privileges pass the parse gate",
    ),
    (
        "core/temp_route.rs",
        6,
        "AclPoints::of_statement judges both points",
    ),
    (
        "sql/privilege_gate/copy.rs",
        1,
        "COPY TO judges both points",
    ),
    ("sql/privilege_gate/deferred.rs", 1, "collects names only"),
    ("sql/privilege_gate/read.rs", 4, "the gate itself"),
    ("sql/transaction.rs", 1, "produces the read source"),
];

/// 占有を遅らせる暗黙 Tx の、文の時点のスナップショットを扱う綴り（Issue #4675）。
const STATEMENT_PATTERNS: [&str; 4] = [
    "TxnReadSource::StatementSnapshot",
    "statement_snapshot_of(",
    "PathSnap::Statement",
    "RegSrc::Statement",
];

/// （ファイル、出現数、扱い）。どれも権限は 1 つの時点で判定する（`AclSource::Begin` を渡さない）。
const STATEMENT_SITES: &[(&str, usize, &str)] = &[
    (
        "core.rs",
        26,
        "reads rows and definitions; gates receive AclSource::Snapshot",
    ),
    (
        "core/plpgsql_host.rs",
        9,
        "embedded statements, ACL source and column conflict check",
    ),
    ("core/reg_scope.rs", 1, "schema usage judged once"),
    ("core/routine_call.rs", 2, "sequence privileges judged once"),
    (
        "core/row_lock_exec.rs",
        2,
        "definitions and row policies; privileges pass the parse gate",
    ),
    (
        "core/temp_route.rs",
        4,
        "prepared statements judge the same snapshot as latest",
    ),
    ("sql/transaction.rs", 1, "produces the read source"),
];

fn collect(root: &Path, dir: &Path, patterns: &[&str], out: &mut BTreeMap<String, usize>) {
    for entry in std::fs::read_dir(dir).expect("read source directory") {
        let path = entry.expect("directory entry").path();
        if path.is_dir() {
            collect(root, &path, patterns, out);
            continue;
        }
        let name = path
            .strip_prefix(root)
            .expect("under the source root")
            .to_string_lossy()
            .replace('\\', "/");
        if !name.ends_with(".rs") || name.contains("tests") {
            continue;
        }
        let source = std::fs::read_to_string(&path).expect("read source file");
        let count: usize = source
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .map(|line| {
                patterns
                    .iter()
                    .map(|p| line.matches(p).count())
                    .sum::<usize>()
            })
            .sum();
        if count > 0 {
            out.insert(name, count);
        }
    }
}

fn assert_listed(patterns: &[&str], sites: &[(&str, usize, &str)]) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut found = BTreeMap::new();
    collect(&root, &root, patterns, &mut found);
    let listed: BTreeMap<String, usize> = sites
        .iter()
        .map(|(file, count, _)| ((*file).to_string(), *count))
        .collect();
    assert_eq!(found, listed, "review how the new site judges privileges");
}

#[test]
fn every_use_of_the_begin_snapshot_is_listed() {
    assert_listed(&PATTERNS, SITES);
}

#[test]
fn every_use_of_the_statement_snapshot_is_listed() {
    assert_listed(&STATEMENT_PATTERNS, STATEMENT_SITES);
}
