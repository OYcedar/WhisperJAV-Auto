use crate::platform;
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

pub fn read_optional(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(
            text.strip_prefix('\u{feff}')
                .map(str::to_owned)
                .unwrap_or(text),
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("无法读取 {}", path.display())),
    }
}

fn stage(path: &Path, bytes: &[u8]) -> Result<NamedTempFile> {
    let dir = path.parent().context("缺少目标目录")?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".whisperjav-")
        .suffix(".tmp")
        .tempfile_in(dir)
        .with_context(|| format!("无法在 {} 创建临时文件", dir.display()))?;
    tmp.write_all(bytes)?;
    tmp.flush()?;
    Ok(tmp)
}

pub fn replace(path: &Path, bytes: &[u8]) -> Result<()> {
    stage(path, bytes)?
        .persist(path)
        .with_context(|| format!("写入 {} 失败", path.display()))?;
    Ok(())
}

pub fn json(path: &Path, value: &impl Serialize) -> Result<()> {
    replace(path, &serde_json::to_vec_pretty(value)?)
}

/// Commit in the destination directory, without replacing a file that arrived mid-run.
pub fn publish(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = stage(path, bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(path)
        .with_context(|| format!("无法发布到 {}，目录不可写或目标已存在", path.display()))?;
    ensure!(
        fs::read(path)? == bytes,
        "字幕写入后内容不一致 {}",
        path.display()
    );
    Ok(())
}

pub fn remove_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

pub fn ensure_directory(path: &Path) -> Result<()> {
    fs::create_dir_all(path)?;
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_dir() && !platform::reparse(&meta),
        "目录为链接或类型不符 {}",
        path.display()
    );
    Ok(())
}

pub fn acquire(path: &Path, create: bool) -> Result<Option<File>> {
    let file = match OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .truncate(false)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound && !create => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("无法打开锁 {}", path.display())),
    };
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

pub fn active(base: &Path) -> Result<bool> {
    let path = base.join("whisperjav-auto.lock");
    Ok(path.try_exists()? && acquire(&path, false)?.is_none())
}

pub struct VideoLock {
    _handle: File,
    pub recovered: bool,
    #[cfg(not(windows))]
    path: PathBuf,
}

impl VideoLock {
    pub fn new(video: &Path) -> io::Result<Self> {
        let mut name = video.as_os_str().to_owned();
        name.push(".whisperjav.lock");
        let path = PathBuf::from(name);
        let (handle, recovered) = platform::video_lock(&path)?;
        Ok(Self {
            _handle: handle,
            recovered,
            #[cfg(not(windows))]
            path,
        })
    }
}

#[cfg(not(windows))]
impl Drop for VideoLock {
    fn drop(&mut self) {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(held), Ok(entry)) = (self._handle.metadata(), fs::symlink_metadata(&self.path))
            && (held.dev(), held.ino()) == (entry.dev(), entry.ino())
        {
            let _ = remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn video_sidecar_recovery_is_exclusive_and_never_truncates() {
        let base = tempfile::tempdir().unwrap();
        let video = base.path().join("片段 [1].mp4");
        let sidecar = base.path().join("片段 [1].mp4.whisperjav.lock");
        for recovered in [false, true] {
            if recovered {
                fs::write(&sidecar, []).unwrap();
            }
            let lock = VideoLock::new(&video).unwrap();
            assert_eq!(lock.recovered, recovered);
            assert!(VideoLock::new(&video).is_err());
            drop(lock);
            assert!(!sidecar.exists());
        }
        fs::write(&sidecar, b"someone else's lock").unwrap();
        assert!(VideoLock::new(&video).is_err());
        assert_eq!(fs::read(&sidecar).unwrap(), b"someone else's lock");
        fs::remove_file(&sidecar).unwrap();
        let other = base.path().join("another-file");
        fs::write(&other, []).unwrap();
        fs::hard_link(&other, &sidecar).unwrap();
        assert!(VideoLock::new(&video).is_err());
        assert!(other.is_file() && sidecar.is_file());
    }

    #[test]
    fn publish_does_not_overwrite() {
        let base = tempfile::tempdir().unwrap();
        let target = base.path().join("测试 [1].srt");
        publish(&target, b"my subtitle").unwrap();
        assert!(publish(&target, b"another subtitle").is_err());
        assert_eq!(fs::read(&target).unwrap(), b"my subtitle");
        assert_eq!(fs::read_dir(base.path()).unwrap().count(), 1);
    }
    #[test]
    fn abandoned_lock_file_does_not_block() {
        let base = tempfile::tempdir().unwrap();
        let lock = base.path().join("whisperjav-auto.lock");
        assert!(!active(base.path()).unwrap());
        assert!(!lock.exists());
        let guard = acquire(&lock, true).unwrap().unwrap();
        assert!(active(base.path()).unwrap());
        drop(guard);
        assert!(!active(base.path()).unwrap());
    }
}
