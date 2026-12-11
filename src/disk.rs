//! Storage: how full the recordings' file system is, and the cleanup that
//! deletes the oldest recordings while it is over a threshold.

use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::Serialize;

use crate::config::Config;

/// How full a file system is.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct StorageInfo {
    /// Its size in bytes.
    pub total_space: u64,
    /// Bytes an unprivileged process may still write.
    pub available_space: u64,
    /// `total_space - available_space`.
    pub used_space: u64,
    /// `used_space` as a percentage of `total_space`.
    pub usage_percent: f64,
}

impl StorageInfo {
    /// From a size and what is still available.
    pub fn new(total: u64, available: u64) -> Self {
        let used = total.saturating_sub(available);
        StorageInfo {
            total_space: total,
            available_space: available.min(total),
            used_space: used,
            usage_percent: if total == 0 {
                // A file system of no size has no room.
                100.0
            } else {
                used as f64 / total as f64 * 100.0
            },
        }
    }
}

/// Asks how full the file system holding a path is.
pub trait Probe {
    /// The file system of `path`.
    fn storage(&self, path: &Path) -> io::Result<StorageInfo>;
}

impl<F: Fn(&Path) -> io::Result<StorageInfo>> Probe for F {
    fn storage(&self, path: &Path) -> io::Result<StorageInfo> {
        self(path)
    }
}

/// `statvfs(2)`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Statvfs;

impl Probe for Statvfs {
    fn storage(&self, path: &Path) -> io::Result<StorageInfo> {
        let s = rustix::fs::statvfs(path)?;
        Ok(StorageInfo::new(
            s.f_blocks.saturating_mul(s.f_frsize),
            s.f_bavail.saturating_mul(s.f_frsize),
        ))
    }
}

/// One recording on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recording {
    /// Its path.
    pub path: PathBuf,
    /// When it was last written.
    pub modified: SystemTime,
    /// Its size.
    pub len: u64,
}

/// The `.mp4` files directly in `dir`, in no order. A missing directory
/// has none.
pub fn recordings_in(dir: &Path) -> io::Result<Vec<Recording>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let Ok(meta) = entry.metadata() else { continue };
        if meta.is_file() && path.extension().is_some_and(|x| x == "mp4") {
            found.push(Recording {
                path,
                modified: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                len: meta.len(),
            });
        }
    }
    Ok(found)
}

/// Every recording of `config`: the output directory's own files and each
/// stream's directory, each file once.
pub fn all_recordings(config: &Config) -> io::Result<Vec<Recording>> {
    let mut dirs = vec![config.output_dir.clone()];
    dirs.extend(config.streams.iter().map(|s| config.stream_dir(s)));
    dirs.sort();
    dirs.dedup();
    let mut all = Vec::new();
    for dir in dirs {
        all.extend(recordings_in(&dir)?);
    }
    Ok(all)
}

/// Watches the disk and deletes the oldest recordings (module docs).
#[derive(Debug)]
pub struct DiskManager<P> {
    probe: P,
    files_deleted: u64,
    last_cleanup: Option<u64>,
}

impl<P: Probe> DiskManager<P> {
    /// A manager asking `probe`.
    pub fn new(probe: P) -> Self {
        DiskManager {
            probe,
            files_deleted: 0,
            last_cleanup: None,
        }
    }

    /// How full the output directory's file system is.
    pub fn storage(&self, config: &Config) -> io::Result<StorageInfo> {
        self.probe.storage(&config.output_dir)
    }

    /// Whether the file system is under its threshold.
    pub fn has_space(&self, config: &Config) -> io::Result<bool> {
        Ok(self.storage(config)?.usage_percent < config.max_disk_usage_percent)
    }

    /// Recordings deleted since the start.
    pub fn files_deleted(&self) -> u64 {
        self.files_deleted
    }

    /// When the last cleanup ran (Unix seconds).
    pub fn last_cleanup(&self) -> Option<u64> {
        self.last_cleanup
    }

    /// Whether recordings must go: the file system at or over its
    /// threshold, or the recordings over their own byte limit.
    fn over(&self, config: &Config, recordings_bytes: u64) -> io::Result<bool> {
        let quota =
            config.max_recordings_bytes > 0 && recordings_bytes > config.max_recordings_bytes;
        Ok(quota || !self.has_space(config)?)
    }

    /// Deletes the oldest recordings until neither limit is exceeded,
    /// never one of `keep` (the files being written). Returns the bytes
    /// freed; nothing is deleted while both limits hold.
    pub fn cleanup(&mut self, config: &Config, keep: &[PathBuf], now: u64) -> io::Result<u64> {
        let mut files = all_recordings(config)?;
        let mut bytes: u64 = files.iter().map(|f| f.len).sum();
        if !self.over(config, bytes)? {
            return Ok(0);
        }
        files.sort_by(|a, b| {
            a.modified
                .cmp(&b.modified)
                .then_with(|| a.path.cmp(&b.path))
        });
        let mut freed = 0;
        for file in files {
            if !self.over(config, bytes)? {
                break;
            }
            if keep.contains(&file.path) {
                continue;
            }
            match std::fs::remove_file(&file.path) {
                Ok(()) => {
                    eprintln!("cleanup: deleted {}", file.path.display());
                    self.files_deleted += 1;
                    freed += file.len;
                    bytes = bytes.saturating_sub(file.len);
                }
                Err(e) => eprintln!("cleanup: {}: {e}", file.path.display()),
            }
        }
        self.last_cleanup = Some(now);
        Ok(freed)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::config::StreamConfig;
    use std::cell::Cell;
    use std::rc::Rc;
    use std::time::Duration;

    /// A file system whose fullness the test sets: `used` percent of 1000
    /// bytes, less ten for every recording that is gone from `dir`.
    #[derive(Clone)]
    pub(crate) struct Fake {
        pub percent: Rc<Cell<f64>>,
        pub fail: Rc<Cell<bool>>,
    }

    impl Fake {
        pub(crate) fn at(percent: f64) -> Self {
            Fake {
                percent: Rc::new(Cell::new(percent)),
                fail: Rc::new(Cell::new(false)),
            }
        }
    }

    impl Probe for Fake {
        fn storage(&self, _: &Path) -> io::Result<StorageInfo> {
            if self.fail.get() {
                return Err(io::Error::other("no such file system"));
            }
            let used = (self.percent.get() * 10.0) as u64;
            Ok(StorageInfo::new(1000, 1000 - used))
        }
    }

    fn config(dir: &Path) -> Config {
        Config {
            output_dir: dir.to_path_buf(),
            streams: vec![
                StreamConfig {
                    id: "a".into(),
                    url: "rtsp://example.com/a".into(),
                    enabled: true,
                    output_subdir: None,
                },
                StreamConfig {
                    id: "b".into(),
                    url: "rtsp://example.com/b".into(),
                    enabled: false,
                    output_subdir: Some("bee".into()),
                },
            ],
            ..Config::default()
        }
    }

    /// Writes `len` bytes at `path`, last modified `age` seconds ago.
    fn file(path: &Path, len: usize, age: u64) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, vec![0u8; len]).unwrap();
        let f = std::fs::File::options().write(true).open(path).unwrap();
        f.set_modified(SystemTime::now() - Duration::from_secs(age))
            .unwrap();
    }

    #[test]
    fn fr6_storage_is_measured_with_statvfs() {
        let s = StorageInfo::new(1000, 250);
        assert_eq!(
            (s.total_space, s.available_space, s.used_space),
            (1000, 250, 750)
        );
        assert_eq!(s.usage_percent, 75.0);
        assert_eq!(StorageInfo::new(0, 0).usage_percent, 100.0);
        assert_eq!(StorageInfo::new(10, 50).used_space, 0);
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains("\"usage_percent\":75.0"), "{json}");
        // The real file system of the temporary directory.
        let dir = tempfile::tempdir().unwrap();
        let real = Statvfs.storage(dir.path()).unwrap();
        assert!(real.total_space > 0);
        assert!(real.available_space <= real.total_space);
        assert!((0.0..=100.0).contains(&real.usage_percent));
        assert!(Statvfs.storage(&dir.path().join("missing")).is_err());
    }

    #[test]
    fn fr7_the_oldest_recordings_go_first_until_the_threshold_holds() {
        let dir = tempfile::tempdir().unwrap();
        let c = config(dir.path());
        file(&dir.path().join("a/old.mp4"), 10, 400);
        file(&dir.path().join("bee/older.mp4"), 10, 500);
        file(&dir.path().join("oldest.mp4"), 10, 600);
        file(&dir.path().join("a/new.mp4"), 10, 100);
        file(&dir.path().join("a/notes.txt"), 10, 900);
        file(&dir.path().join("a/sub/deep.mp4"), 10, 900);
        let fake = Fake::at(50.0);
        let mut disk = DiskManager::new(fake.clone());
        assert!(disk.has_space(&c).unwrap());
        // Under the threshold nothing is touched.
        assert_eq!(disk.cleanup(&c, &[], 7).unwrap(), 0);
        assert_eq!((disk.files_deleted(), disk.last_cleanup()), (0, None));
        // Over it: one file frees enough (the fake drops with each look).
        fake.percent.set(90.0);
        assert!(!disk.has_space(&c).unwrap(), "at the threshold is over it");
        // A file system that is 88% full without recordings, and half a
        // percent fuller with each: 90% with the four, 89.5% with three.
        let counted = c.clone();
        let by_files = move |_: &Path| {
            let n = all_recordings(&counted)?.len() as u64;
            Ok(StorageInfo::new(1000, 1000 - (880 + 5 * n)))
        };
        let mut disk = DiskManager::new(by_files);
        assert_eq!(disk.cleanup(&c, &[], 42).unwrap(), 10);
        assert!(!dir.path().join("oldest.mp4").exists());
        assert!(dir.path().join("bee/older.mp4").exists());
        assert_eq!((disk.files_deleted(), disk.last_cleanup()), (1, Some(42)));
        // Never full enough: everything goes but what is being written and
        // what is not a recording of ours.
        let mut disk = DiskManager::new(Fake::at(99.0));
        let keep = [dir.path().join("a/old.mp4")];
        assert_eq!(disk.cleanup(&c, &keep, 43).unwrap(), 20);
        assert!(dir.path().join("a/old.mp4").exists());
        assert!(!dir.path().join("bee/older.mp4").exists());
        assert!(!dir.path().join("a/new.mp4").exists());
        assert!(dir.path().join("a/notes.txt").exists());
        assert!(dir.path().join("a/sub/deep.mp4").exists());
        assert_eq!(disk.files_deleted(), 2);
    }

    #[test]
    fn fr8_the_recordings_own_byte_limit_is_a_threshold_too() {
        let dir = tempfile::tempdir().unwrap();
        let c = Config {
            max_recordings_bytes: 250,
            ..config(dir.path())
        };
        for (i, age) in [500u64, 400, 300, 200].into_iter().enumerate() {
            file(&dir.path().join(format!("a/s{i}.mp4")), 100, age);
        }
        // Plenty of room on the file system; 400 bytes against 250.
        let mut disk = DiskManager::new(Fake::at(1.0));
        assert_eq!(disk.cleanup(&c, &[], 1).unwrap(), 200);
        let left: Vec<bool> = (0..4)
            .map(|i| dir.path().join(format!("a/s{i}.mp4")).exists())
            .collect();
        assert_eq!(left, [false, false, true, true]);
        assert_eq!(
            disk.cleanup(&c, &[], 2).unwrap(),
            0,
            "200 bytes are within 250"
        );
        assert_eq!(disk.last_cleanup(), Some(1));
    }

    #[test]
    fn a_disk_that_cannot_be_read_is_an_error_not_a_full_or_empty_one() {
        let dir = tempfile::tempdir().unwrap();
        let c = config(dir.path());
        file(&dir.path().join("a/x.mp4"), 10, 100);
        let fake = Fake::at(99.0);
        fake.fail.set(true);
        let mut disk = DiskManager::new(fake);
        assert!(disk.storage(&c).is_err());
        assert!(disk.has_space(&c).is_err());
        assert!(disk.cleanup(&c, &[], 1).is_err());
        assert!(dir.path().join("a/x.mp4").exists());
        // A directory that is a file is an error; one that is missing is empty.
        assert!(recordings_in(&dir.path().join("a/x.mp4")).is_err());
        assert!(recordings_in(&dir.path().join("nowhere"))
            .unwrap()
            .is_empty());
        assert_eq!(all_recordings(&c).unwrap().len(), 1);
    }
}
