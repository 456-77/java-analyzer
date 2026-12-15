//! 依赖包（jar、sources jar）的只读访问：最近用过的目录缓存在内存里，文件句柄只在一次读取期间打开。
//!
//! Windows 上被打开着的文件不能被改名覆盖，而 Maven 更新 SNAPSHOT 正是把下载好的新包
//! 改名覆盖旧包；一直持有句柄会让构建失败。包被替换（大小或修改时间变了）后，下次
//! 访问重新读目录。

use std::{
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, LazyLock, Mutex,
    },
    time::SystemTime,
};

/// 判断包是否被替换的依据。
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    len: u64,
    modified: Option<SystemTime>,
}

impl Stamp {
    fn of(path: &Path) -> Option<Stamp> {
        let meta = fs::metadata(path).ok()?;
        Some(Stamp {
            len: meta.len(),
            modified: meta.modified().ok(),
        })
    }
}

/// 读的时候才打开文件的 reader；句柄放在共享的槽里，读完由 [`CachedZip::with`] 关掉。
pub(crate) struct Reopening {
    path: Arc<Path>,
    handle: Arc<Mutex<Option<File>>>,
    pos: u64,
}

impl Reopening {
    fn file<T>(&self, f: impl FnOnce(&mut File) -> io::Result<T>) -> io::Result<T> {
        let mut slot = self.handle.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *slot = Some(File::open(&self.path)?);
        }
        f(slot.as_mut().expect("opened above"))
    }
}

impl Read for Reopening {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let pos = self.pos;
        let n = self.file(|file| {
            file.seek(SeekFrom::Start(pos))?;
            file.read(buf)
        })?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for Reopening {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let target = match to {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
            SeekFrom::End(d) => self
                .file(|file| file.metadata())?
                .len()
                .checked_add_signed(d),
        };
        self.pos = target
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek before the start"))?;
        Ok(self.pos)
    }
}

struct Loaded {
    stamp: Stamp,
    zip: zip::ZipArchive<Reopening>,
}

// ZIP 目录的开销主要取决于条目数。按最近一次使用的顺序淘汰，避免一次
// 工作区扫描把所有依赖包的目录常驻内存。只计空闲的目录，读取期间不持有全局锁。
const MAX_ENTRIES: usize = 64 * 1024;
const MAX_ARCHIVES: usize = 128;

#[derive(Default)]
struct Directories {
    idle: hashlink::LinkedHashMap<usize, Loaded>,
    entries: usize,
}

impl Directories {
    fn take(&mut self, id: usize) -> Option<Loaded> {
        let loaded = self.idle.remove(&id)?;
        self.entries -= loaded.zip.len();
        Some(loaded)
    }

    fn put(&mut self, id: usize, loaded: Loaded) {
        let len = loaded.zip.len();
        if len > MAX_ENTRIES {
            return;
        }
        while self.entries + len > MAX_ENTRIES || self.idle.len() >= MAX_ARCHIVES {
            let (_, old) = self.idle.pop_front().unwrap();
            self.entries -= old.zip.len();
        }
        self.entries += len;
        self.idle.insert(id, loaded);
    }
}

static DIRECTORIES: LazyLock<Mutex<Directories>> = LazyLock::new(Default::default);

pub(crate) struct CachedZip {
    // 同一个路径可能有多个独立的源码索引，fresh 必须按实例判断。
    id: usize,
    path: Arc<Path>,
    access: Mutex<()>,
    handle: Arc<Mutex<Option<File>>>,
}

impl Drop for CachedZip {
    fn drop(&mut self) {
        DIRECTORIES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take(self.id);
    }
}

impl CachedZip {
    pub(crate) fn new(path: PathBuf) -> CachedZip {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        CachedZip {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            path: path.into(),
            access: Mutex::new(()),
            handle: Arc::default(),
        }
    }

    /// 对压缩包执行 `f`；`fresh` 表示目录是这次才读的（首次访问、淘汰或包被替换）。
    /// 返回前关掉文件句柄。包不存在或读不出目录时返回 `None`。
    pub(crate) fn with<T>(
        &self,
        f: impl FnOnce(&mut zip::ZipArchive<Reopening>, bool) -> T,
    ) -> Option<T> {
        let _access = self.access.lock().unwrap_or_else(|e| e.into_inner());
        let mut loaded = DIRECTORIES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take(self.id);
        let result = (|| {
            let stamp = Stamp::of(&self.path)?;
            let fresh = loaded.as_ref().is_none_or(|l| l.stamp != stamp);
            if fresh {
                loaded = None;
                let reader = Reopening {
                    path: self.path.clone(),
                    handle: self.handle.clone(),
                    pos: 0,
                };
                match zip::ZipArchive::new(reader) {
                    Ok(zip) => loaded = Some(Loaded { stamp, zip }),
                    Err(err) => {
                        tracing::warn!("无法打开 {}: {err}", self.path.display());
                        return None;
                    }
                }
            }
            loaded.as_mut().map(|l| f(&mut l.zip, fresh))
        })();
        *self.handle.lock().unwrap_or_else(|e| e.into_inner()) = None;
        if let Some(loaded) = loaded {
            DIRECTORIES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .put(self.id, loaded);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    fn write_jar(path: &Path, entries: &[(&str, &str)]) {
        let mut zip = zip::ZipWriter::new(File::create(path).unwrap());
        for (name, text) in entries {
            zip.start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(text.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
    }

    fn read(zip: &CachedZip, name: &str) -> Option<String> {
        zip.with(|archive, _| {
            let mut text = String::new();
            archive.by_name(name).ok()?.read_to_string(&mut text).ok()?;
            Some(text)
        })
        .flatten()
    }

    #[test]
    fn idle_directories_are_evicted_and_reopened() {
        let dir = std::env::temp_dir().join(format!("ja-zip-lru-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("lib.jar");
        write_jar(&path, &[("A.class", "data")]);
        let archives: Vec<_> = (0..=MAX_ARCHIVES)
            .map(|_| CachedZip::new(path.clone()))
            .collect();
        for zip in &archives {
            assert_eq!(read(zip, "A.class").as_deref(), Some("data"));
        }
        assert_eq!(archives[0].with(|_, fresh| fresh), Some(true));
        assert_eq!(read(&archives[0], "A.class").as_deref(), Some("data"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_jar_is_closed_between_reads_and_reloaded_after_it_is_replaced() {
        let dir = std::env::temp_dir().join(format!("ja-zip-reload-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let jar = dir.join("lib-1.0-SNAPSHOT.jar");
        write_jar(&jar, &[("a/A.class", "old")]);
        let zip = CachedZip::new(jar.clone());
        assert_eq!(read(&zip, "a/A.class").as_deref(), Some("old"));
        assert!(
            zip.handle.lock().unwrap().is_none(),
            "no handle is kept after a read"
        );

        // What Maven does with a newer snapshot: download next to it, then rename over it.
        let download = dir.join("lib-1.0-SNAPSHOT.jar.tmp");
        write_jar(&download, &[("a/A.class", "newer"), ("a/B.class", "added")]);
        fs::rename(&download, &jar).unwrap();
        assert_eq!(read(&zip, "a/A.class").as_deref(), Some("newer"));
        assert_eq!(read(&zip, "a/B.class").as_deref(), Some("added"));
        assert_eq!(zip.with(|_, fresh| fresh), Some(false));

        fs::remove_file(&jar).unwrap();
        assert_eq!(read(&zip, "a/A.class"), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_jar_on_the_class_path_can_be_replaced_while_it_is_indexed() {
        use crate::{ClassContainer, JarContainer};
        let dir = std::env::temp_dir().join(format!("ja-jar-replace-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let jar = dir.join("fms-0.0.1-SNAPSHOT.jar");
        write_jar(&jar, &[("a/A.class", "old")]);
        let container = JarContainer::new(jar.clone());
        assert_eq!(container.class_names(), vec!["a/A".to_owned()]);
        assert_eq!(container.read_class("a/A").as_deref(), Some(&b"old"[..]));

        // Windows refuses to rename over a file that is still open.
        let download = dir.join("fms-0.0.1-SNAPSHOT.jar.1234.tmp");
        write_jar(&download, &[("a/A.class", "newer")]);
        fs::rename(&download, &jar).unwrap();
        assert_eq!(container.read_class("a/A").as_deref(), Some(&b"newer"[..]));
        let _ = fs::remove_dir_all(&dir);
    }
}
