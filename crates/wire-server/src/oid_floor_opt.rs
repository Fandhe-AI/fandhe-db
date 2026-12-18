//! `wire-server oid-floor` サブコマンドの引数解釈・終了コード・出力文言（Issue #4382。運用手順は README と
//! `docs/design/system-catalog-tenant-boundary.md`）。
//!
//! 責務境界: untrusted な CLI 文字列を検証済みの [`OidFloorOptions`] に変換し、標準出力の文言を作るところまで。
//! DB を開いて状態を読む・下限を与えるのは `main.rs::run_oid_floor`（engine の `Storage::oid_floor_status`・
//! `Storage::set_oid_floor`）で、DB に触れる前に [`parse`] を呼ぶ。
//!
//! - `--db <path>`: 停止中の DB（既存の空でない通常ファイル。必須・重複不可）
//! - `--show` または `--floor <N>`: どちらか一方が必須。`N` は 10 進の u32
//!
//! 未知のフラグ・値の欠落・重複・不正値は拒否で、エラー文は固定の英語（パスを含まない）。

use std::path::PathBuf;

use crate::backup_opt;

/// 終了コード: 成功。
pub const EXIT_OK: u8 = 0;
/// 終了コード: 実行時の失敗（DB を開けない・使用中・保存された状態が壊れている）。
pub const EXIT_FAILURE: u8 = backup_opt::EXIT_FAILURE;
/// 終了コード: 引数・パスの拒否（DB は開いていない）。
pub const EXIT_USAGE: u8 = backup_opt::EXIT_USAGE;
/// 終了コード: 下限が範囲外、または `minimum` 未満で拒否した（DB は変わらない）。
pub const EXIT_FLOOR_REJECTED: u8 = 7;
/// 終了コード: 下限は確定したが、報告（標準出力）を書けなかった。
pub const EXIT_SET_OUTPUT_FAILED: u8 = 8;

/// 実行する操作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OidFloorAction {
    /// 状態を表示する。
    Show,
    /// 下限を与えて停止を解く。
    SetFloor(u32),
}

/// 検証済みの引数。
pub struct OidFloorOptions {
    /// 対象の停止中の DB。
    pub db: PathBuf,
    /// 操作。
    pub action: OidFloorAction,
}

impl std::fmt::Debug for OidFloorOptions {
    /// パスを含めない。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OidFloorOptions")
            .field("action", &self.action)
            .finish_non_exhaustive()
    }
}

const USAGE: &str = "unknown argument (usage: oid-floor --db <path> (--show | --floor <N>))";

/// `oid-floor` の引数（サブコマンド名の後ろ）を検証する。
pub fn parse(args: &[String]) -> Result<OidFloorOptions, String> {
    let mut db: Option<&str> = None;
    let mut action: Option<OidFloorAction> = None;
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "--db" => {
                let value = it
                    .next()
                    .ok_or_else(|| format!("{flag} requires a value"))?;
                if db.is_some() {
                    return Err(format!("{flag} specified more than once"));
                }
                db = Some(value.as_str());
            }
            "--show" => {
                if action.is_some() {
                    return Err("exactly one of --show and --floor is allowed".to_string());
                }
                action = Some(OidFloorAction::Show);
            }
            "--floor" => {
                let value = it
                    .next()
                    .ok_or_else(|| format!("{flag} requires a value"))?;
                if action.is_some() {
                    return Err("exactly one of --show and --floor is allowed".to_string());
                }
                let n = parse_u32(value)?;
                action = Some(OidFloorAction::SetFloor(n));
            }
            _ => return Err(USAGE.to_string()),
        }
    }
    let db = db.ok_or("oid-floor requires --db")?;
    let action = action.ok_or("oid-floor requires --show or --floor")?;
    Ok(OidFloorOptions {
        db: backup_opt::validate_db(db)?,
        action,
    })
}

/// 10 進数字だけの u32。符号・空白・空文字・桁あふれは拒否する。
fn parse_u32(raw: &str) -> Result<u32, String> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err("--floor must be an unsigned decimal integer".to_string());
    }
    raw.parse::<u32>()
        .map_err(|_| "--floor is out of range".to_string())
}

/// `--show` の標準出力（1 行）。
pub fn status_report(suspended: bool, floor: u32, minimum: u32) -> String {
    format!("oid-floor status: suspended={suspended} floor={floor} minimum={minimum}\n")
}

/// `--floor` 成功時の標準出力（1 行）。
pub fn done_report(floor: u32) -> String {
    format!("oid-floor done: floor={floor}\n")
}

/// 下限の確定後に報告を書けなかったときの標準エラーの固定文言。
pub fn output_failed_message(floor: u32) -> String {
    format!(
        "oid-floor: the floor WAS set (floor={floor}) but the report could not be written to stdout \
         (exit code {EXIT_SET_OUTPUT_FAILED})"
    )
}

/// 停止中の DB を起動したときの標準エラーの固定文言（数字・パス・テナントを含まない）。
pub const SUSPENDED_STARTUP_WARNING: &str = "wire-server: object identifier allocation is suspended after a restore or promotion; stop the server and set a new floor with wire-server oid-floor";

/// 停止の印を読めなかったときの標準エラーの固定文言。払い出しは拒否されたままで、起動可否は変えない。
pub const STATE_UNREADABLE_STARTUP_WARNING: &str = "wire-server: object identifier allocation state could not be read; object identifier allocation stays refused";

/// 読み取り結果から起動時の警告を決める。読み取りの失敗は「印なし」と扱わず、別の固定文言にする。
pub fn startup_warning_for<E>(state: Result<bool, E>) -> Option<&'static str> {
    match state {
        Ok(true) => Some(SUSPENDED_STARTUP_WARNING),
        Ok(false) => None,
        Err(_) => Some(STATE_UNREADABLE_STARTUP_WARNING),
    }
}

/// 起動時に出す警告（無ければ `None`）。DB から 1 行を読むだけで書かない。
pub fn startup_warning(core: &engine::core::EngineCore) -> Option<&'static str> {
    startup_warning_for(core.oid_allocation_suspended())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_warning_maps_state_to_fixed_wording() {
        assert_eq!(startup_warning_for::<()>(Ok(false)), None);
        assert_eq!(
            startup_warning_for::<()>(Ok(true)),
            Some(SUSPENDED_STARTUP_WARNING)
        );
        assert_eq!(
            startup_warning_for(Err(())),
            Some(STATE_UNREADABLE_STARTUP_WARNING)
        );
        for w in [SUSPENDED_STARTUP_WARNING, STATE_UNREADABLE_STARTUP_WARNING] {
            assert!(!w.bytes().any(|b| b.is_ascii_digit() || b == b'/'));
            assert!(!w.to_ascii_lowercase().contains("tenant"));
        }
    }

    #[test]
    fn startup_warning_reads_the_stored_mark() {
        use engine::core::EngineCore;
        use engine::kernel::CpuScalarProvider;
        use engine::storage::Storage;
        let (dir, f) = temp_db("oid-floor-opt-startup");
        std::fs::remove_file(&f).expect("rm");
        let open = || {
            EngineCore::from_storage(
                Storage::open(&f).expect("open"),
                Box::new(CpuScalarProvider),
            )
        };
        assert_eq!(startup_warning(&open()), None);
        {
            let mut st = Storage::open(&f).expect("open");
            st.advance_restore_generation().expect("advance");
        }
        assert_eq!(startup_warning(&open()), Some(SUSPENDED_STARTUP_WARNING));
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_string()).collect()
    }

    fn temp_db(label: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("{label}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let f = dir.join("db.redb");
        std::fs::write(&f, b"x").expect("write");
        (dir, f)
    }

    #[test]
    fn rejects_malformed_arguments_without_leaking_paths() {
        let (dir, f) = temp_db("oid-floor-opt-bad");
        let db = f.to_str().expect("utf8");
        for bad in [
            args(&[]),
            args(&["--db", db]),
            args(&["--show"]),
            args(&["--db", db, "--show", "--floor", "5"]),
            args(&["--db", db, "--floor", "5", "--show"]),
            args(&["--db", db, "--floor", "5", "--floor", "6"]),
            args(&["--db", db, "--show", "--show"]),
            args(&["--db", db, "--db", db, "--show"]),
            args(&["--db", db, "--floor"]),
            args(&["--db", db, "--floor", "x"]),
            args(&["--db", db, "--floor", "-1"]),
            args(&["--db", db, "--floor", "+1"]),
            args(&["--db", db, "--floor", ""]),
            args(&["--db", db, "--floor", "4294967296"]),
            args(&["--db", db, "--bogus"]),
            args(&["--db", "/nonexistent/x.redb", "--show"]),
        ] {
            let err = parse(&bad).expect_err("rejected");
            assert!(!err.contains("oid-floor-opt-bad"), "{err}");
        }
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn accepts_show_and_floor_and_hides_the_path_in_debug() {
        let (dir, f) = temp_db("oid-floor-opt-ok");
        let db = f.to_str().expect("utf8");
        let o = parse(&args(&["--db", db, "--show"])).expect("show");
        assert_eq!(o.action, OidFloorAction::Show);
        let o = parse(&args(&["--floor", "4294967295", "--db", db])).expect("floor");
        assert_eq!(o.action, OidFloorAction::SetFloor(u32::MAX));
        assert!(!format!("{o:?}").contains("oid-floor-opt-ok"));
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn reports_use_fixed_one_line_wording() {
        assert_eq!(
            status_report(true, 5, 9),
            "oid-floor status: suspended=true floor=5 minimum=9\n"
        );
        assert_eq!(done_report(9), "oid-floor done: floor=9\n");
    }
}
