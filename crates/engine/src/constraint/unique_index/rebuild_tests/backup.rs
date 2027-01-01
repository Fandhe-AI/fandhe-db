//! 分けて作り直す索引が、バックアップと復元の後も行と一致することの試験（TABLE-16・RECOVER-13・RECOVER-14
//! ポインタ、Issue #4661。設計記録: `docs/design/unique-index-split-rebuild.md`）。
//!
//! 作り直しの commit のたびに、その時点の写しと、動いている DB からのフルバックアップを取る。増分の適用と途中の
//! 時点への復元の結果を、同じ時点の写しとバイト列で比べ、続きから作り終えた索引を一度に作った索引と比べる。

use super::rename::{assert_matches_rebuilt, Names, TENANTS};
use super::resume::{count_steps, is_complete, limited, on_step, stuck, INSERT};
use super::*;
use crate::storage::{
    apply_incremental_segments, chain_point_of, restore_to_point, ArchiveOptions, ChainPoint,
    PitrTarget,
};
use crate::test_util::temp_db::TempDir;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

const NAMES: Names<'static> = ["id", "a2", "k", "v"];

/// ある commit の直後の DB。`backup` は動いている DB から取ったもので、`image` はファイルの写し（比べる相手）。
struct Moment {
    lsn: u64,
    backup: PathBuf,
    point: ChainPoint,
    image: PathBuf,
}

/// 書き出し先に使える（他者が書けない）一時ディレクトリ。
fn private_dir(label: &str) -> TempDir {
    let d = TempDir::new(label);
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o755)).expect("chmod");
    d
}

fn moment(core: &EngineCore, db: &Path, out: &Path, name: &str) -> Moment {
    let storage = core.storage_handle();
    let backup = out.join(format!("{name}.backup"));
    let image = out.join(format!("{name}.image"));
    storage.export_snapshot(&backup).expect("backup");
    std::fs::copy(db, &image).expect("copy");
    Moment {
        lsn: storage.current_generation().expect("lsn"),
        point: chain_point_of(&backup).expect("point"),
        backup,
        image,
    }
}

/// 作り直しの前・作り直しの各 commit の直後・作り終えた後の書き込みの各 commit の直後の記録と、変更ログのアーカイブ。
struct History {
    _db: CleanupGuard,
    _core: Arc<EngineCore>,
    out: TempDir,
    archive: TempDir,
    moments: Vec<Moment>,
    /// 作り直しの commit の数。`moments[1..=steps]` がその直後。
    steps: usize,
}

fn history(label: &str) -> History {
    let (guard, path) = stuck(label);
    let out = private_dir(&format!("{label}-out"));
    let archive = private_dir(&format!("{label}-arc"));
    let core = limited(&path);
    // 変更ログの起点を作る書き込み。別の表なので `ux` の索引は作り直さない。
    exec(&core, "t1", "CREATE TABLE other (id INT PRIMARY KEY)").expect("other");
    let moments = Arc::new(Mutex::new(vec![moment(&core, &path, out.path(), "before")]));
    let (sink, db, dir) = (moments.clone(), path.clone(), out.path().to_path_buf());
    on_step(&core, move |core, n| {
        let m = moment(core, &db, &dir, &format!("step{n}"));
        sink.lock().expect("moments").push(m);
    });
    exec(&core, "t1", INSERT).expect("insert");
    core.storage_handle().set_sync_hook(None);
    let mut moments = std::mem::take(&mut *moments.lock().expect("moments"));
    let steps = moments.len() - 1;
    assert!(steps > 5, "{steps}");
    moments.push(moment(&core, &path, out.path(), "inserted"));
    for (n, sql) in [
        "UPDATE ux SET a2 = 901 WHERE id = 8",
        "DELETE FROM ux WHERE id = 9",
        "INSERT INTO ux (id, a2, k, v) VALUES (9, 909, 909, 'back')",
    ]
    .into_iter()
    .enumerate()
    {
        exec(&core, "t1", sql).expect(sql);
        moments.push(moment(&core, &path, out.path(), &format!("write{n}")));
    }
    let mut opts = ArchiveOptions::new(archive.path());
    opts.segment_bytes = 1;
    core.storage_handle()
        .archive_change_log(&opts)
        .expect("archive");
    for pair in moments.windows(2) {
        assert!(pair[0].lsn < pair[1].lsn, "every moment is its own commit");
    }
    History {
        _db: guard,
        _core: core,
        out,
        archive,
        moments,
        steps,
    }
}

impl History {
    /// `from` の終点から `to` の終点までの増分。`to` の時点のバックアップを開いて書き出す。
    fn increment(&self, from: &Moment, to: &Moment) -> PathBuf {
        let dest = self.out.path().join(format!("{}-{}.seg", from.lsn, to.lsn));
        let source = self.copy(&to.image, "source");
        let core = limited(&source);
        core.export_incremental(&from.point, &dest)
            .expect("increment");
        dest
    }

    fn copy(&self, from: &Path, name: &str) -> PathBuf {
        let to = self.out.path().join(format!("{name}.work"));
        std::fs::copy(from, &to).expect("copy");
        to
    }

    /// 復元した DB の索引が、その時点の写しと全テナントで一致し、作り終えた時点だけ完成していること。
    fn assert_same(&self, restored: &Path, at: &Moment, what: &str) {
        let image = self.copy(&at.image, "expected");
        for tenant in TENANTS {
            assert_eq!(
                entries(restored, tenant),
                entries(&image, tenant),
                "{what}: {tenant}"
            );
        }
        let last_step = self.moments[self.steps].lsn;
        assert_eq!(is_complete(restored, "t1"), at.lsn >= last_step, "{what}");
    }
}

/// 復元した DB が重複を拒否し、残りだけを作り直し、どのテナントの索引も一度に作ったものと一致すること。
fn assert_usable(restored: &Path, remaining: usize, what: &str) {
    let core = limited(restored);
    let duplicate = "INSERT INTO ux (id, a2, k, v) VALUES (901, 7, 9901, 'm')";
    let (result, steps) = count_steps(&core, || exec(&core, "t1", duplicate));
    assert_eq!(result, Err("23505".to_string()), "{what}");
    assert_eq!(steps, remaining, "{what}: only the rest is rebuilt");
    for tenant in ["t10", "t2"] {
        exec(&core, tenant, INSERT).expect(tenant);
    }
    drop(core);
    assert_matches_rebuilt(restored, NAMES, 1000);
}

/// 作り直しの途中を含むどの時点へ復元しても、索引はその時点のものと一致し、続きから作り終えられる。
#[test]
fn point_in_time_recovery_reproduces_the_index_at_every_commit() {
    let h = history("uniq-backup-pitr");
    let base = &h.moments[0];
    let whole = h.increment(base, h.moments.last().expect("last"));
    for (n, at) in h.moments.iter().enumerate().skip(1) {
        for (source, incs, archive) in [
            ("archive", vec![], Some(h.archive.path())),
            ("increment", vec![whole.clone()], None),
        ] {
            let what = format!("moment {n} from the {source}");
            let db = h.copy(&base.backup, "restored");
            let summary = restore_to_point(&db, &incs, archive, PitrTarget::Lsn(at.lsn))
                .unwrap_or_else(|e| panic!("{what}: {e}"));
            assert_eq!(summary.last_lsn, at.lsn, "{what}");
            h.assert_same(&db, at, &what);
            assert_usable(&db, h.steps.saturating_sub(n), &what);
        }
    }
}

/// 作り直しの途中で取ったバックアップは、そのままでも、後の増分を重ねても、行と一致する索引になる。
#[test]
fn backups_taken_between_the_steps_restore_a_matching_index() {
    let h = history("uniq-backup-between");
    let last = h.moments.last().expect("last");
    for (n, at) in h.moments.iter().enumerate() {
        let what = format!("backup at moment {n}");
        assert_eq!(at.point.end_lsn, at.lsn, "{what}");
        let db = h.copy(&at.backup, "restored");
        h.assert_same(&db, at, &what);
        assert_usable(&db, h.steps.saturating_sub(n), &what);

        // 途中のバックアップ → 次の時点までの増分 → 最後までの増分、の連鎖。
        let Some(next) = h.moments.get(n + 1).filter(|next| next.lsn < last.lsn) else {
            continue;
        };
        let what = format!("{what} with increments");
        let chain = [h.increment(at, next), h.increment(next, last)];
        let db = h.copy(&at.backup, "restored");
        let summary =
            apply_incremental_segments(&db, &chain).unwrap_or_else(|e| panic!("{what}: {e}"));
        assert_eq!(summary.last_lsn, last.lsn, "{what}");
        h.assert_same(&db, last, &what);
        assert_usable(&db, 0, &what);
    }
}
