//! Age-based pruning of the log and backtrace files `init_logging` writes.
//!
//! The application creates one log file and one backtrace file per launch and nothing else
//! removes them, so the log folder grows without bound. Only files whose names match what
//! `init_logging` creates are considered, and only directly inside the log folder, because
//! the folder defaults to the cache folder, which also holds credentials and caches.

use std::path::Path;
use std::time::{Duration, SystemTime};

/// How many days a log or backtrace file is kept after its last modification.
pub const LOG_RETENTION_DAYS: u64 = 90;
pub const LOG_RETENTION: Duration = Duration::from_hours(LOG_RETENTION_DAYS * 24);

const LOG_FILE_PREFIX: &str = "spotify-player-";
const LOG_FILE_EXTENSIONS: &[&str] = &[".log", ".backtrace"];

/// Whether `name` is a file `init_logging` creates.
fn is_app_log_file(name: &str) -> bool {
    name.strip_prefix(LOG_FILE_PREFIX).is_some_and(|rest| {
        LOG_FILE_EXTENSIONS
            .iter()
            .any(|ext| rest.strip_suffix(ext).is_some_and(|stem| !stem.is_empty()))
    })
}

/// Deletes the application's log and backtrace files in `log_folder` last modified more than
/// `max_age` before `now`, returning how many were deleted.
///
/// A file that cannot be inspected or deleted is logged and skipped, so one bad entry does
/// not stop the rest from being pruned.
pub fn prune_old_logs(log_folder: &Path, max_age: Duration, now: SystemTime) -> usize {
    let entries = match std::fs::read_dir(log_folder) {
        Ok(entries) => entries,
        Err(err) => {
            tracing::warn!(folder = %log_folder.display(), "Failed to list the log folder for pruning: {err:#}");
            return 0;
        }
    };

    let mut pruned = 0;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                tracing::warn!("Failed to read a log folder entry for pruning: {err:#}");
                continue;
            }
        };
        if !entry.file_name().to_str().is_some_and(is_app_log_file) {
            continue;
        }

        let path = entry.path();
        let modified = match entry.metadata() {
            Ok(metadata) if !metadata.is_file() => continue,
            Ok(metadata) => metadata.modified(),
            Err(err) => Err(err),
        };
        let modified = match modified {
            Ok(modified) => modified,
            Err(err) => {
                tracing::warn!(path = %path.display(), "Failed to read a log file's age: {err:#}");
                continue;
            }
        };

        // A modification time in the future reads as age zero, so the file is kept.
        let age = now.duration_since(modified).unwrap_or_default();
        if age <= max_age {
            continue;
        }

        match std::fs::remove_file(&path) {
            Ok(()) => pruned += 1,
            Err(err) => {
                tracing::warn!(path = %path.display(), "Failed to delete an old log file: {err:#}");
            }
        }
    }
    pruned
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::path::PathBuf;

    const DAY: Duration = Duration::from_hours(24);

    /// A fresh, empty folder for one test, removed when dropped.
    struct TestFolder(PathBuf);

    impl TestFolder {
        fn new(test: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "spotify_player_log_retention_{test}_{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create test folder");
            Self(path)
        }

        fn file(&self, name: &str, modified: SystemTime) {
            let path = self.0.join(name);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("create parent folder");
            }
            File::create(&path)
                .and_then(|file| file.set_modified(modified))
                .expect("create test file");
        }

        fn remaining(&self) -> Vec<String> {
            let mut names: Vec<String> = walk(&self.0)
                .into_iter()
                .map(|path| {
                    path.strip_prefix(&self.0)
                        .expect("inside test folder")
                        .to_string_lossy()
                        .into_owned()
                })
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for TestFolder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn walk(dir: &Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        for entry in std::fs::read_dir(dir).expect("list test folder") {
            let path = entry.expect("read entry").path();
            if path.is_dir() {
                files.extend(walk(&path));
            } else {
                files.push(path);
            }
        }
        files
    }

    #[test]
    fn deletes_only_the_apps_own_files_past_the_retention() {
        let now = SystemTime::now();
        let old = now - 100 * DAY;
        let folder = TestFolder::new("own_files");
        folder.file("spotify-player-26-09-01-08-57.log", old);
        folder.file("spotify-player-26-09-01-08-57.backtrace", old);
        folder.file("spotify-player-26-12-08-09-31.log", now - DAY);
        folder.file("credentials.json", old);
        folder.file("SavedAlbums_cache.json", old);
        folder.file("spotify-player-.log", old);
        folder.file("other-26-09-01-08-57.log", old);
        folder.file("laptop/spotify-player-26-07-14-13-41.log", old);

        let pruned = prune_old_logs(&folder.0, 90 * DAY, now);

        assert_eq!(pruned, 2);
        assert_eq!(
            folder.remaining(),
            [
                "SavedAlbums_cache.json",
                "credentials.json",
                "laptop/spotify-player-26-07-14-13-41.log",
                "other-26-09-01-08-57.log",
                "spotify-player-.log",
                "spotify-player-26-12-08-09-31.log",
            ]
        );
    }

    #[test]
    fn keeps_a_file_exactly_at_the_retention_and_one_dated_in_the_future() {
        let now = SystemTime::now();
        let folder = TestFolder::new("boundary");
        folder.file("spotify-player-at-limit.log", now - 90 * DAY);
        folder.file("spotify-player-future.log", now + DAY);

        assert_eq!(prune_old_logs(&folder.0, 90 * DAY, now), 0);
        assert_eq!(folder.remaining().len(), 2);
    }

    #[test]
    fn a_missing_folder_prunes_nothing() {
        let folder = TestFolder::new("missing");
        let missing = folder.0.join("absent");

        assert_eq!(prune_old_logs(&missing, 90 * DAY, SystemTime::now()), 0);
    }
}
