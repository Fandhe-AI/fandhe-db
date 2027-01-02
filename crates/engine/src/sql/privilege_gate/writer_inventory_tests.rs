//! 占有を取る入口と、文の区間を置く入口の一覧が、設計記録（`docs/design/privilege-check-paths.md` の「占有を取る入口の
//! 一覧」節）とソースで一致すること（SQL-40 のポインタ。Issue #4675）。
//!
//! 行番号ではなく、ファイル・関数の名前と、関数ごとの件数で突き合わせる。引数の渡し忘れはコンパイルエラーになるので、
//! ここでは値の選び方と、一覧に無い呼び出しを見つける。落ちたら、その入口が占有の後に何で判定されるかを確かめてから表を直す。

use super::writer_recheck::NotNeeded;
use crate::storage::writer_use::InternalUse;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// ソースのファイルのパスと中身。
type Files = Vec<(PathBuf, String)>;

const HEADING: &str = "#### 占有を取る入口の一覧";
/// 目的を引数で受け取らない、専用の占有の入口（`Storage`）。
const DEDICATED: [&str; 5] = [
    "begin_maintenance_txn",
    "begin_background_job_txn",
    "begin_replica_apply_txn",
    "begin_partitioned_chunk_txn",
    "begin_rebuild_txn",
];

/// `Storage` の専用の入口の下で、占有か redb の書き込みを直に始める呼び出し。
const LOW_LEVEL: [(&str, &[&str]); 2] = [
    ("permit", &[".writer_gate", "acquire_writer_permit("]),
    (
        "redb",
        &[
            "begin_write_txn_raw(",
            "db.begin_write(",
            "db().begin_write(",
        ],
    ),
];
/// `(ファイル, 値, 関数)` ごとの呼び出しの件数。
type Calls = BTreeMap<(String, String, String), usize>;

fn source_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

/// `src` の下の全部のファイル。
fn all_files() -> Files {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("read dir") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }
    let mut paths = Vec::new();
    walk(&source_root(), &mut paths);
    paths
        .into_iter()
        .map(|p| {
            let source = std::fs::read_to_string(&p).expect("read source");
            (p, source)
        })
        .collect()
}

/// `read` のうち本番のソース。試験だけのファイルは、名前ではなく `#[cfg(test)]` の付いた `mod` の宣言で見分ける。
fn production(read: Files) -> Vec<(String, String)> {
    let root = source_root();
    let test_only: BTreeSet<PathBuf> = read
        .iter()
        .flat_map(|(path, source)| test_modules(path, source))
        .collect();
    read.into_iter()
        .filter(|(path, _)| {
            // `x.rs` が試験だけなら、`x/` の下も試験だけ。
            !path
                .ancestors()
                .any(|a| test_only.contains(&a.with_extension("")))
        })
        .map(|(path, source)| {
            let name = path.strip_prefix(&root).expect("under src");
            (name.to_string_lossy().replace('\\', "/"), source)
        })
        .collect()
}

/// `path` が `#[cfg(test)]` を付けて宣言するモジュールの、拡張子を除いたパス。
fn test_modules(path: &Path, source: &str) -> Vec<PathBuf> {
    let owns_dir = matches!(
        path.file_name().and_then(|n| n.to_str()),
        Some("lib.rs" | "mod.rs")
    );
    let dir = if owns_dir {
        path.parent().expect("parent").to_path_buf()
    } else {
        path.with_extension("")
    };
    let mut out = Vec::new();
    let mut gated = false;
    for line in source.lines().map(str::trim) {
        if line.starts_with("#[cfg(test)]") || line.starts_with("#[cfg(all(test") {
            gated = true;
        } else if !line.starts_with("#[") && !line.starts_with("//") {
            let module = line
                .strip_suffix(';')
                .and_then(|l| l.rsplit_once("mod "))
                .map(|(_, name)| name);
            if let Some(name) = module.filter(|_| gated) {
                out.push(dir.join(name));
            }
            gated = false;
        }
    }
    out
}

/// 本番のコードの行を `(関数名, 行)` で返す。`#[cfg(test)]` の付いた項目とコメントの行は除く。
fn production_lines(source: &str) -> Vec<(String, &str)> {
    let indent = |l: &str| l.len() - l.trim_start().len();
    let mut out = Vec::new();
    let mut current = String::new();
    let mut lines = source.lines();
    while let Some(line) = lines.next() {
        let code = line.trim_start();
        if code.starts_with("#[cfg(test)]") || code.starts_with("#[cfg(all(test") {
            let depth = indent(line);
            // 項目は、同じ字下げの行の `}`・`;`・`,` か、括弧を開かない文の `;` で終わる（rustfmt の整形を前提にする）。
            let mut opened = false;
            for l in lines.by_ref() {
                let t = l.trim();
                if t.is_empty() || t.starts_with("#[") || t.starts_with("//") {
                    continue;
                }
                let closes = indent(l) == depth && t.ends_with(['}', ';', ',']);
                if closes || (!opened && t.ends_with(';')) {
                    break;
                }
                opened |= t.ends_with(['{', '(', '[']);
            }
            continue;
        }
        if code.starts_with("//") {
            continue;
        }
        if let Some(name) = fn_name(code) {
            current = name;
        }
        out.push((current.clone(), line));
    }
    out
}

fn fn_name(code: &str) -> Option<String> {
    let (head, rest) = code.split_once("fn ")?;
    let is_item = head.split_whitespace().all(|w| {
        w.starts_with("pub") || w.ends_with(')') || matches!(w, "const" | "async" | "unsafe" | "in")
    });
    let name: String = rest
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    (is_item && !name.is_empty()).then_some(name)
}

/// `text` の中の `prefix` の直後の識別子。
fn idents_after<'a>(text: &'a str, prefix: &str) -> Vec<&'a str> {
    text.match_indices(prefix)
        .map(|(at, _)| {
            let rest = &text[at + prefix.len()..];
            let end = rest.find(|c: char| !(c.is_alphanumeric() || c == '_'));
            &rest[..end.unwrap_or(rest.len())]
        })
        .filter(|w| !w.is_empty())
        .collect()
}

/// 設計記録の節から、`(ファイル, 値, 関数)` と件数を読む。表の行は `| ファイル | 値 | 関数・関数 |` で、2 件以上の関数は
/// 名前の後に ` ×件数` を書く。
fn recorded(kind: &str) -> Calls {
    let doc = doc_section();
    let words = |cell: &str| -> Vec<(String, usize)> {
        let parts: Vec<&str> = cell.split('`').collect();
        parts
            .chunks(2)
            .zip(parts.chunks(2).skip(1))
            .filter_map(|(this, next)| {
                let count = next
                    .first()
                    .and_then(|after| after.strip_prefix(" ×"))
                    .map_or(1, |n| {
                        let digits: String = n.chars().take_while(char::is_ascii_digit).collect();
                        digits.parse().expect("count")
                    });
                this.get(1).map(|w| (w.to_string(), count))
            })
            .collect()
    };
    let mut out = Calls::new();
    let mut inside = false;
    for line in doc.lines() {
        if line.starts_with("| ") && !inside {
            inside = line.starts_with(&format!("| {kind} |"));
            continue;
        }
        if !line.starts_with('|') {
            inside = false;
            continue;
        }
        if !inside {
            continue;
        }
        let cells: Vec<&str> = line.split('|').collect();
        let (Some(file), Some(value), Some(names)) = (cells.get(1), cells.get(2), cells.get(3))
        else {
            continue;
        };
        for (file, _) in words(file) {
            for (value, _) in words(value) {
                for (name, count) in words(names) {
                    *out.entry((file.clone(), value.clone(), name)).or_default() += count;
                }
            }
        }
    }
    out
}

fn doc_section() -> String {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/design/privilege-check-paths.md");
    let doc = std::fs::read_to_string(path).expect("read design record");
    let start = doc.find(HEADING).expect("section heading");
    let body = &doc[start + HEADING.len()..];
    let end = body.find("\n### ").unwrap_or(body.len());
    body[..end].to_string()
}

fn assert_same(what: &str, found: &Calls, recorded: &Calls) {
    let minus = |a: &Calls, b: &Calls| -> Vec<String> {
        a.iter()
            .filter(|(k, n)| b.get(*k) != Some(*n))
            .map(|((file, value, name), n)| format!("{file} / {value} / {name} ×{n}"))
            .collect()
    };
    let missing = minus(found, recorded);
    let stale = minus(recorded, found);
    assert!(
        missing.is_empty() && stale.is_empty(),
        "{what}: in the source {missing:#?}\nin the design record {stale:#?}"
    );
}

/// 占有を取る関数と、渡す目的。
fn writer_calls(files: Files) -> Calls {
    let mut found = Calls::new();
    for (file, source) in production(files) {
        if file == "storage/writer_use.rs" {
            continue;
        }
        for (function, line) in production_lines(&source) {
            let mut add = |value: &str, count: usize| {
                if count > 0 {
                    let key = (file.clone(), value.to_string(), function.clone());
                    *found.entry(key).or_default() += count;
                }
            };
            add("Statement", line.matches("WriterUse::Statement").count());
            for reason in idents_after(line, "InternalUse::") {
                add(reason, 1);
            }
            for entry in DEDICATED {
                if function != entry {
                    add(entry, line.matches(&format!("{entry}(")).count());
                }
            }
            for (value, calls) in LOW_LEVEL {
                for call in calls {
                    if !call.starts_with(&format!("{function}(")) {
                        add(value, line.matches(call).count());
                    }
                }
            }
        }
    }
    found
}

/// 占有を取る関数と、渡す目的が、設計記録の表と一致する。
#[test]
fn every_writer_entry_is_recorded_with_its_use() {
    let found = writer_calls(all_files());
    assert!(found.len() > 60, "scan found only {}", found.len());
    assert_same("writer entries", &found, &recorded("占有を取るファイル"));
}

/// 走査が、一覧にある関数の 2 つ目の呼び出し・占有を直に取る関数・名前に `test` を含む本番のファイルを見落とさない。
#[test]
fn the_scan_sees_every_kind_of_new_call() {
    let before = writer_calls(all_files());
    let core = source_root().join("core.rs");
    let added = |edit: &dyn Fn(&mut Files)| -> Vec<(String, String, String, usize)> {
        let mut files = all_files();
        edit(&mut files);
        writer_calls(files)
            .into_iter()
            .filter(|(k, n)| before.get(k) != Some(n))
            .map(|((file, value, name), n)| (file, value, name, n))
            .collect()
    };
    let call = "        self.storage.begin_write_txn_for(WriterUse::Statement)?;\n";
    let entry = |file: &str, value: &str, name: &str, n: usize| {
        vec![(file.to_string(), value.to_string(), name.to_string(), n)]
    };

    let (file, value, name) = before
        .iter()
        .find(|((_, value, _), n)| value == "Statement" && **n == 1)
        .map(|(k, _)| k.clone())
        .expect("a single statement entry");
    let twice = added(&|files| {
        let path = source_root().join(&file);
        let (_, source) = files.iter_mut().find(|(p, _)| *p == path).expect("file");
        source.push_str(&format!("fn {name}() {{\n{call}}}\n"));
    });
    assert_eq!(twice, entry(&file, &value, &name, 2));

    let direct = added(&|files| {
        let (_, source) = files.iter_mut().find(|(p, _)| *p == core).expect("core");
        source.push_str("fn sneaky(s: &Storage) {\n    s.writer_gate.lock();\n}\n");
    });
    assert_eq!(direct, entry("core.rs", "permit", "sneaky", 1));

    let body = format!("fn sneaky(&self) {{\n{call}}}\n");
    let named = added(&|files| {
        files.push((source_root().join("core/test_tools.rs"), body.clone()));
    });
    assert_eq!(named, entry("core/test_tools.rs", "Statement", "sneaky", 1));
    let gated = added(&|files| {
        let (_, source) = files.iter_mut().find(|(p, _)| *p == core).expect("core");
        source.push_str("#[cfg(test)]\nmod test_tools;\n");
        files.push((source_root().join("core/test_tools.rs"), body.clone()));
    });
    assert!(gated.is_empty(), "{gated:?}");
}

/// HTTP の bound の入口は、読み取りだけのものを除き、決めていない区間を先に張る（占有の後の判定を、束縛したロールの
/// 主体に必ず行うため）。
#[test]
fn every_bound_write_entry_opens_the_scope() {
    const READS: [&str; 6] = [
        "execute_bound_search_in_session",
        "execute_bound_search_with_index_metric_in_session",
        "execute_bound_plan_search_in_session",
        "execute_bound_scan_in_session",
        "execute_bound_scan_page_in_session",
        "execute_bound_aggregate_in_session",
    ];
    let source = std::fs::read_to_string(source_root().join("core.rs")).expect("core.rs");
    let mut entries: BTreeMap<String, bool> = BTreeMap::new();
    for (function, line) in production_lines(&source) {
        if function.starts_with("execute_bound_") && function.ends_with("_in_session") {
            *entries.entry(function).or_default() |=
                line.contains("self.begin_bound_write(ctx, session)?");
        }
    }
    let without: Vec<&str> = entries
        .iter()
        .filter(|(_, opens)| !**opens)
        .map(|(name, _)| name.as_str())
        .collect();
    let mut reads = READS.to_vec();
    reads.sort_unstable();
    assert_eq!(without, reads);
    assert_eq!(entries.len(), READS.len() + 14);
}

/// 文の区間に決定を置く関数と、置きうる「判定し直さない」理由。
#[test]
fn every_statement_decision_is_recorded_with_its_reasons() {
    let mut found = Calls::new();
    for (file, source) in production(all_files()) {
        if file == "sql/privilege_gate/writer_recheck.rs" {
            continue;
        }
        for (function, line) in production_lines(&source) {
            let opens = ["WriterRecheckScope::enter(", "WriterRecheckScope::run("];
            let checks = opens.iter().map(|o| line.matches(o).count()).sum();
            let reasons = idents_after(line, "NotNeeded::");
            for value in reasons
                .into_iter()
                .chain(std::iter::repeat_n("Check", checks))
            {
                let key = (file.clone(), value.to_string(), function.clone());
                *found.entry(key).or_default() += 1;
            }
        }
    }
    assert!(found.len() > 15, "scan found only {}", found.len());
    assert_same("decisions", &found, &recorded("決定を置くファイル"));
}

/// 照合するビューの定義が無いと値で渡して、文の区間に決定を置く関数。
#[test]
fn every_decision_without_views_is_recorded() {
    let mut found: BTreeMap<String, usize> = BTreeMap::new();
    for (file, source) in production(all_files()) {
        let defines = [
            "sql/privilege_gate/writer_recheck.rs",
            "sql/privilege_gate/view_definitions.rs",
        ];
        if defines.contains(&file.as_str()) {
            continue;
        }
        for (_, line) in production_lines(&source) {
            let count = line.matches("StatementViews::None").count();
            if count > 0 {
                *found.entry(file.clone()).or_default() += count;
            }
        }
    }
    // 設計記録はファイルごとの件数だけを持つ。
    let recorded: BTreeMap<String, usize> = doc_section()
        .lines()
        .skip_while(|l| !l.starts_with("| 控えが無い区間のファイル |"))
        .skip(2)
        .take_while(|l| l.starts_with('|'))
        .map(|l| {
            let cells: Vec<&str> = l.split('|').map(str::trim).collect();
            let file = cells.get(1).and_then(|c| c.split('`').nth(1));
            let count = cells.get(2).and_then(|c| c.parse().ok());
            (file.expect("file").to_string(), count.expect("count"))
        })
        .collect();
    assert_eq!(found, recorded);
}

/// 理由の値の全部に、設計記録の説明がある。
#[test]
fn every_reason_is_explained() {
    let doc = doc_section();
    let explained: BTreeSet<&str> = doc
        .lines()
        .skip_while(|l| !l.starts_with("| 理由 |"))
        .skip(2)
        .take_while(|l| l.starts_with('|'))
        .filter_map(|l| l.split('`').nth(1))
        .collect();
    let all: BTreeSet<String> = NotNeeded::ALL
        .iter()
        .map(|r| format!("{r:?}"))
        .chain(InternalUse::ALL.iter().map(|r| format!("{r:?}")))
        .collect();
    let all: BTreeSet<&str> = all.iter().map(String::as_str).collect();
    assert_eq!(all, explained);
}

/// `function` の本体が、条件の外（本体の直下）で現在ロールの確認を呼ぶか。呼び出しより前に `return` があれば
/// 無条件とは数えない。
fn checks_unconditionally(source: &str, function: &str) -> bool {
    const CALLS: [&str; 2] = [
        "        self.recheck_statement_privileges(writer_use)?;",
        "        self.recheck_chunk_role(role)?;",
    ];
    let header = format!("fn {function}(");
    let mut body = source
        .lines()
        .skip_while(|l| !l.contains(&header))
        .take_while(|l| *l != "    }");
    body.by_ref()
        .take_while(|l| !l.trim_start().starts_with("return ") && !l.contains(" return "))
        .any(|l| CALLS.contains(&l))
}

#[test]
fn a_conditional_or_skipped_check_is_not_counted() {
    let ok = "    fn f(\n        &self,\n    ) {\n        self.recheck_chunk_role(role)?;\n    }";
    let inside = "    fn f() {\n        if x {\n            self.recheck_chunk_role(role)?;\n        }\n    }";
    let early = "    fn f() {\n        if x {\n            return Ok(());\n        }\n        self.recheck_chunk_role(role)?;\n    }";
    let next = "    fn f() {\n    }\n    fn g() {\n        self.recheck_chunk_role(role)?;\n    }";
    assert!(checks_unconditionally(ok, "f"));
    for source in [inside, early, next] {
        assert!(!checks_unconditionally(source, "f"), "{source}");
    }
}

/// `Storage` の占有の入口ごとに、現在ロールの実在を確かめるかが設計記録の表と一致する。占有を直に取る関数を足すと、
/// 表に行（確かめないなら理由）が要る。
#[test]
fn every_storage_entry_records_whether_it_checks_the_current_role() {
    let entries: BTreeSet<String> = writer_calls(all_files())
        .into_keys()
        .filter(|(file, value, _)| file == "storage.rs" && (value == "permit" || value == "redb"))
        .map(|(_, _, function)| function)
        .collect();
    let source = std::fs::read_to_string(source_root().join("storage.rs")).expect("storage.rs");
    let checking: BTreeSet<String> = entries
        .iter()
        .filter(|name| checks_unconditionally(&source, name))
        .cloned()
        .collect();

    let doc = doc_section();
    let recorded: BTreeMap<String, bool> = doc
        .lines()
        .skip_while(|l| !l.starts_with("| 占有の入口 |"))
        .skip(2)
        .take_while(|l| l.starts_with('|'))
        .map(|l| {
            let cells: Vec<&str> = l.split('|').map(str::trim).collect();
            let (Some(name), Some(checks), Some(reason)) =
                (cells.get(1), cells.get(2), cells.get(3))
            else {
                panic!("broken row: {l}");
            };
            assert!(!reason.is_empty(), "no reason: {l}");
            let checks = match *checks {
                "確かめる" => true,
                "確かめない" => false,
                other => panic!("unknown value {other}: {l}"),
            };
            (name.trim_matches('`').to_string(), checks)
        })
        .collect();

    let found: BTreeMap<String, bool> = entries
        .into_iter()
        .map(|name| {
            let checks = checking.contains(&name);
            (name, checks)
        })
        .collect();
    assert_eq!(found, recorded);
}

/// 現在ロールの確かめを外すチャンクは、記録した裏の処理だけ。
#[test]
fn only_the_recorded_job_takes_a_chunk_without_a_statement_role() {
    let mut found = BTreeSet::new();
    for (file, source) in production(all_files()) {
        let internal = production_lines(&source)
            .into_iter()
            .any(|(_, line)| line.contains("ChunkRole::Internal"));
        // 定義側は除く。
        if internal && file != "sql/privilege_gate/writer_recheck.rs" {
            found.insert(file);
        }
    }
    assert_eq!(
        found,
        BTreeSet::from(["core/matview_cleanup.rs".to_string()])
    );
}

/// 文の区間へ渡す現在ロールは、セッションの主体から作る 1 か所と、暗黙 Tx の開始の 3 か所だけが作る。
#[test]
fn the_statement_role_is_built_only_in_the_recorded_places() {
    let mut found = BTreeSet::new();
    for (file, source) in production(all_files()) {
        if file == "sql/privilege_gate/writer_recheck.rs" {
            continue;
        }
        for (function, line) in production_lines(&source) {
            for constructor in ["StatementRole::of(", "StatementRole::per_statement("] {
                if line.contains(constructor) {
                    found.insert(format!("{file} {function} {constructor}"));
                }
            }
        }
    }
    let expected: BTreeSet<String> = [
        "core.rs begin_implicit_transaction StatementRole::per_statement(",
        "core.rs begin_implicit_transaction_for StatementRole::per_statement(",
        "core.rs begin_sync_section_transaction StatementRole::per_statement(",
        "core.rs statement_role StatementRole::of(",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    assert_eq!(found, expected);
}
