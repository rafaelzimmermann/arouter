//! Single-run lock for ranking publication operations (plan §Weekly
//! refresh): a weekly timer, a manual `rank apply`, and a rollback must
//! never interleave their add-then-swap sequences. The lock is an
//! exclusive flock on `{state_dir}/ranking.lock` — held for the duration
//! of one publication, released by the OS if the holder dies, so a
//! crashed job never wedges the schedule. Fail-fast (LOCK_NB): a second
//! concurrent run reports the holder's pid and exits nonzero rather than
//! queueing behind a possibly-stale operation.
#[cfg(unix)]
mod imp {
    use std::fs::{File, OpenOptions};
    use std::io::{Seek, Write};
    use std::os::unix::io::AsRawFd;
    use std::path::Path;

    // LOCK_EX | LOCK_NB
    const LOCK_EX_NB: i32 = 2 | 4;
    const LOCK_UN: i32 = 8;

    extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }

    pub struct RankingLock {
        file: File,
    }

    impl Drop for RankingLock {
        fn drop(&mut self) {
            // SAFETY: unlock our own fd; the flock is also released when
            // the fd closes, this just makes the release explicit
            unsafe { flock(self.file.as_raw_fd(), LOCK_UN) };
        }
    }

    impl RankingLock {
        pub fn acquire(path: &Path) -> Result<Self, String> {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("create {}: {e}", parent.display()))?;
            }
            let file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .open(path)
                .map_err(|e| format!("open lock {}: {e}", path.display()))?;
            // SAFETY: flock(2) on a raw fd we own; the fd stays open for
            // the guard's lifetime and the lock is advisory, process-scoped.
            let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX_NB) };
            if rc != 0 {
                let holder = read_holder(path);
                return Err(format!(
                    "another ranking operation holds {}{}",
                    path.display(),
                    holder
                ));
            }
            // record the holder for diagnostics (best effort — the flock
            // is the authority, this file content is advisory only)
            let mut f = &file;
            let _ = f
                .set_len(0)
                .and_then(|_| f.rewind())
                .and_then(|_| f.write_all(std::process::id().to_string().as_bytes()));
            Ok(Self { file })
        }
    }

    fn read_holder(path: &Path) -> String {
        std::fs::read_to_string(path)
            .ok()
            .filter(|s| !s.trim().is_empty())
            .and_then(|s| s.trim().parse::<u32>().ok())
            .map(|pid| format!(" (pid {pid})"))
            .unwrap_or_default()
    }
}

#[cfg(not(unix))]
mod imp {
    use std::path::Path;

    pub struct RankingLock;

    impl RankingLock {
        pub fn acquire(_path: &Path) -> Result<Self, String> {
            // no portable advisory lock on this platform; publication is
            // still atomic, only mutual exclusion of concurrent runs is
            // unavailable
            Ok(Self)
        }
    }
}

pub use imp::RankingLock;

/// Lock path for a state dir (`{state_dir}/ranking.lock`).
pub fn lock_path(state_dir: &std::path::Path) -> std::path::PathBuf {
    state_dir.join("ranking.lock")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_acquire_fails_and_reports_holder() {
        let dir = std::env::temp_dir().join(format!("arouter-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = lock_path(&dir);
        let first = RankingLock::acquire(&path).expect("first acquire");
        let second = RankingLock::acquire(&path);
        let err = second.err().expect("concurrent acquire must fail fast");
        #[cfg(unix)]
        assert!(
            err.contains(&std::process::id().to_string()),
            "holder pid in {err}"
        );
        drop(first);
        // released → a new acquire succeeds
        let third = RankingLock::acquire(&path).expect("re-acquire after release");
        drop(third);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
