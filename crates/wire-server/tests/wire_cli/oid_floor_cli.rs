//! `wire-server oid-floor`（復元・昇格の後の OID の下限。Issue #4382）をバイナリ子プロセスで外形検証する。
//!
//! 復元・昇格の後に停止中になること、下限未満・範囲外の拒否が状態を変えないこと、有効な下限で停止が解けること、
//! 引数の誤りと使用中の DB の拒否を固定する。一意な一時ディレクトリだけを使う。

use crate::common;

use std::path::Path;
use std::process::{Command, Output};

use engine::storage::Storage;

use super::verify_restore_cli::{code, stderr, write_clean_db};

const MIN: u32 = 1 << 30;

fn bin(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_wire-server"))
        .args(args)
        .output()
        .expect("run wire-server")
}

fn show(db: &Path) -> (Option<i32>, String) {
    let o = bin(&["oid-floor", "--db", db.to_str().expect("utf-8"), "--show"]);
    (code(&o), String::from_utf8_lossy(&o.stdout).into_owned())
}

fn set(db: &Path, floor: &str) -> Output {
    bin(&[
        "oid-floor",
        "--db",
        db.to_str().expect("utf-8"),
        "--floor",
        floor,
    ])
}

#[test]
fn restore_suspends_and_a_valid_floor_resumes() {
    let fx = common::TempFixtureDir::new("oid-floor-restore");
    let dir = std::path::PathBuf::from(fx.db_path_str())
        .parent()
        .expect("parent")
        .to_path_buf();
    let src = dir.join("src.redb");
    write_clean_db(&src);
    let (c, out) = show(&src);
    assert_eq!(c, Some(0));
    assert_eq!(
        out,
        format!("oid-floor status: suspended=false floor={MIN} minimum={MIN}\n")
    );

    let dst = dir.join("restored.redb");
    let o = bin(&[
        "restore",
        "--from",
        src.to_str().expect("utf-8"),
        "--db",
        dst.to_str().expect("utf-8"),
    ]);
    assert_eq!(code(&o), Some(0), "{}", stderr(&o));
    let (c, out) = show(&dst);
    assert_eq!(c, Some(0));
    assert_eq!(
        out,
        format!("oid-floor status: suspended=true floor={MIN} minimum={MIN}\n")
    );

    // 範囲外・下限の引き下げは専用の終了コードで、状態は変わらない。
    for bad in ["0", "4294967295"] {
        let o = set(&dst, bad);
        assert_eq!(code(&o), Some(7), "{bad}: {}", stderr(&o));
    }
    let o = set(&dst, "2000000000");
    assert_eq!(code(&o), Some(0), "{}", stderr(&o));
    assert_eq!(
        String::from_utf8_lossy(&o.stdout),
        "oid-floor done: floor=2000000000\n"
    );
    let (_, out) = show(&dst);
    assert_eq!(
        out,
        "oid-floor status: suspended=false floor=2000000000 minimum=2000000000\n"
    );
    let o = set(&dst, "1500000000");
    assert_eq!(code(&o), Some(7), "{}", stderr(&o));
    let (_, out2) = show(&dst);
    assert_eq!(out, out2, "a rejected floor must not change the state");
    assert!(!stderr(&o).contains("restored.redb"));
}

#[test]
fn promotion_suspends() {
    let fx = common::TempFixtureDir::new("oid-floor-promote");
    let db = std::path::PathBuf::from(fx.db_path_str());
    {
        let mut s = Storage::open(&db).expect("open");
        s.enable_change_log().expect("enable");
    }
    let o = bin(&["replica-promote", "--db", db.to_str().expect("utf-8")]);
    assert_eq!(code(&o), Some(0), "{}", stderr(&o));
    let (c, out) = show(&db);
    assert_eq!(c, Some(0));
    assert!(out.contains("suspended=true"), "{out}");
}

#[test]
fn rejects_bad_arguments_and_a_database_in_use() {
    let fx = common::TempFixtureDir::new("oid-floor-args");
    let db = std::path::PathBuf::from(fx.db_path_str());
    write_clean_db(&db);
    let d = db.to_str().expect("utf-8");
    for args in [
        vec!["oid-floor"],
        vec!["oid-floor", "--db", d],
        vec!["oid-floor", "--db", d, "--show", "--floor", "5"],
        vec!["oid-floor", "--db", d, "--floor", "x"],
        vec!["oid-floor", "--db", d, "--floor", "4294967296"],
        vec!["oid-floor", "--db", d, "--bogus"],
        vec!["oid-floor", "--db", d, "--show", "--show"],
    ] {
        let o = bin(&args);
        assert_eq!(code(&o), Some(2), "{args:?}: {}", stderr(&o));
        assert!(!stderr(&o).contains(d));
    }
    let held = Storage::open(&db).expect("hold");
    let o = bin(&["oid-floor", "--db", d, "--show"]);
    assert_eq!(code(&o), Some(1), "{}", stderr(&o));
    assert!(stderr(&o).contains("in use"));
    drop(held);
    assert_eq!(code(&bin(&["oid-floor", "--db", d, "--show"])), Some(0));
}
