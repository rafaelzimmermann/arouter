//! Publication of activated rankings (plan §Weekly refresh): atomic
//! `rankings.auto.json` + bounded `ranking-history/`. Publication is
//! additive-then-swap: history entries are written first (harmless if the
//! swap fails), and the rankings file itself is replaced atomically
//! (tmp + fsync + rename, 0600), so an interrupted write can never expose a
//! partial snapshot. Serving reloads pick the file up on the next rebuild;
//! nothing here signals the daemon.
use super::snapshot::Snapshot;
use std::path::{Path, PathBuf};

/// History entries kept per state dir (newest by mtime). Bounded so
/// long-running deployments do not accumulate unbounded ranking history.
pub const HISTORY_KEEP: usize = 50;

pub struct Published {
    pub rankings_path: PathBuf,
    /// `arouter-<use-case>-<policy>` per activated route, in file order.
    pub routes: Vec<String>,
    pub history_dir: PathBuf,
}

/// Validate the route set (strict — duplicates abort before anything is
/// written), then publish. Snapshots must already be built and validated
/// (`ops::rank` does that); this function re-checks only what file layout
/// can break: route uniqueness and nonempty route list.
pub fn publish(state_dir: &Path, snapshots: Vec<Snapshot>) -> Result<Published, String> {
    if snapshots.is_empty() {
        return Err("no routes to publish (empty input)".into());
    }
    let mut seen = std::collections::BTreeSet::new();
    for snapshot in &snapshots {
        let key = format!(
            "arouter-{}-{}",
            snapshot.rules.use_case, snapshot.rules.policy
        );
        if !seen.insert(key.clone()) {
            return Err(format!("duplicate route {key} in input"));
        }
    }

    let history_dir = state_dir.join("ranking-history");
    std::fs::create_dir_all(&history_dir).map_err(|e| format!("history dir: {e}"))?;
    // history first: additive, ignored by serving
    for snapshot in &snapshots {
        let id = snapshot.id()?;
        let path = history_dir.join(format!("{id}.json"));
        let body = serde_json::to_vec(snapshot).map_err(|e| format!("serialize: {e}"))?;
        atomic_write(&path, &body)?;
    }
    prune_history(&history_dir)?;

    let rankings_path = state_dir.join("rankings.auto.json");
    let body = serde_json::json!({"schema_version": 1, "routes": &snapshots});
    let body = serde_json::to_vec(&body).map_err(|e| format!("serialize: {e}"))?;
    atomic_write(&rankings_path, &body)?;

    Ok(Published {
        routes: seen.into_iter().collect(),
        rankings_path,
        history_dir,
    })
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = path.with_extension("json.tmp");
    // Never follow or truncate a pre-existing temporary path. After a
    // crash, an operator must inspect/remove the stale temp file before
    // retrying; the previously published rankings remain untouched.
    {
        #[cfg(unix)]
        let mut file = {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)
                .map_err(|e| format!("write {}: {e}", path.display()))?
        };
        #[cfg(not(unix))]
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| format!("write {}: {e}", path.display()))?;
        use std::io::Write;
        file.write_all(bytes)
            .and_then(|_| file.sync_all())
            .map_err(|e| format!("write {}: {e}", path.display()))?;
    }
    std::fs::rename(&tmp, path).map_err(|e| format!("rename {}: {e}", path.display()))
}

fn prune_history(history_dir: &Path) -> Result<(), String> {
    let mut entries: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(history_dir)
        .map_err(|e| format!("history dir: {e}"))?
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().extension().is_some_and(|e| e == "json"))
        .filter_map(|entry| {
            let modified = entry.metadata().ok()?.modified().ok()?;
            Some((modified, entry.path()))
        })
        .collect();
    entries.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    for (_, path) in entries.iter().skip(HISTORY_KEEP) {
        // best effort: a stuck history file must not fail publication
        let _ = std::fs::remove_file(path);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn atomic_write_rejects_existing_temp_paths_and_creates_private_files() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = std::env::temp_dir().join(format!("arouter-pub-temp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rankings.auto.json");
        let tmp = path.with_extension("json.tmp");
        let victim = dir.join("unrelated.json");
        std::fs::write(&path, b"old rankings").unwrap();
        std::fs::write(&victim, b"unrelated contents").unwrap();
        symlink(&victim, &tmp).unwrap();
        assert!(atomic_write(&path, b"new rankings").is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"unrelated contents");
        assert_eq!(std::fs::read(&path).unwrap(), b"old rankings");
        std::fs::remove_file(&tmp).unwrap();
        std::fs::write(&tmp, b"stale temporary contents").unwrap();
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(atomic_write(&path, b"new rankings").is_err());
        assert_eq!(std::fs::read(&tmp).unwrap(), b"stale temporary contents");
        assert_eq!(std::fs::read(&path).unwrap(), b"old rankings");
        std::fs::remove_file(&tmp).unwrap();
        atomic_write(&path, b"new rankings").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new rankings");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(!tmp.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn duplicate_and_empty_inputs_abort_before_writes() {
        let dir = std::env::temp_dir().join(format!("arouter-pub-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(publish(&dir, vec![]).is_err());
        // same route twice → duplicate rejection, no rankings file created
        let one = crate::ranking::select::SelectionRules {
            use_case: crate::ranking::schema::UseCase::Coding,
            policy: crate::ranking::schema::SelectionPolicy::Best,
            pool: crate::config::Pool::Ondemand,
            source: "s".into(),
            recipe_version: "v".into(),
            workload_version: "w".into(),
            now: 1,
            max_evidence_age_secs: 1,
            max_price_age_secs: 1,
            min_samples: 1,
            quality_floor: 0.0,
            quality_gap: 1.0,
            max_task_usd: 1.0,
        };
        let empty = Snapshot::build(&[], &one).unwrap();
        assert!(publish(&dir, vec![empty.clone(), empty]).is_err());
        assert!(!dir.join("rankings.auto.json").exists());
        assert!(!dir.join("ranking-history").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
