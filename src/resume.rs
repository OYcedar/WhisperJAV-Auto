use crate::{config::Transcription, platform, storage};
use anyhow::{Result, ensure};
use std::{
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    process::Command,
};

const ADAPTER: &[u8] = include_bytes!("scene_resume.py");
const CACHE: &str = "scenes-v1";

/// Only use the adapter with the tested worker API and the engine's own
/// interpreter. Other engines retain their normal command line and checks.
pub fn interpreter(asr: &Path, version: &str, settings: &Transcription) -> Option<PathBuf> {
    if version != "1.10.4"
        || ![&settings.pass1_pipeline, &settings.pass2_pipeline]
            .iter()
            .any(|p| matches!(p.as_str(), "fidelity" | "balanced"))
    {
        return None;
    }
    let scripts = asr.parent()?;
    [scripts.to_owned(), scripts.parent()?.to_owned()]
        .into_iter()
        .map(|p| p.join(format!("python{}", std::env::consts::EXE_SUFFIX)))
        .find(|p| p.is_file())
}

/// The script never comes from an old work folder or the engine installation.
/// Each worker is launched in an entirely new stage, even on resume.
pub fn attach(cmd: &mut Command, stage: &Path) -> Result<()> {
    let script = stage.join("wj_auto_resume.py");
    File::create_new(&script)?.write_all(ADAPTER)?;
    cmd.args(["-I", "-B", "-u", "-X", "utf8"]).arg(script);
    Ok(())
}

fn checkpoint(name: &str) -> Option<usize> {
    let (pass, number) = name.strip_suffix(".json")?.split_once('-')?;
    if !(4..=9).contains(&number.len()) || !number.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    match pass {
        "p1" => Some(0),
        "p2" => Some(1),
        _ => None,
    }
}

fn counts(job: &Path) -> [usize; 2] {
    let mut totals = [0; 2];
    let cache = job.join(CACHE);
    if fs::symlink_metadata(&cache).is_ok_and(|m| m.is_dir() && !platform::reparse(&m))
        && let Ok(entries) = fs::read_dir(cache)
    {
        for entry in entries.flatten() {
            if let Some(index) = checkpoint(&entry.file_name().to_string_lossy())
                && entry
                    .metadata()
                    .is_ok_and(|m| m.is_file() && !platform::reparse(&m))
            {
                totals[index] += 1;
            }
        }
    }
    totals
}

// Preview is deliberately metadata-only. Only the ASR worker can check the
// audio against newly generated scenes and confirm the actual number reused.
pub fn summary(job: &Path) -> String {
    let [first, second] = counts(job);
    let mut result = format!("新版分段断点 第一遍 {first}，第二遍 {second}");
    let mut legacy = 0;
    for entry in fs::read_dir(job).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("asr-") || name.len() != 10 {
            continue;
        }
        let stage = entry.path();
        let tmp = stage.join("tmp");
        let worker = tmp.join("pass1_worker");
        let srts = worker.join("scene_srts");
        if ![stage, tmp, worker, srts.clone()]
            .iter()
            .all(|p| fs::symlink_metadata(p).is_ok_and(|m| m.is_dir() && !platform::reparse(&m)))
        {
            continue;
        }
        legacy += fs::read_dir(srts)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .ends_with(".transcribe.json")
                    && e.metadata()
                        .is_ok_and(|m| m.is_file() && !platform::reparse(&m))
            })
            .count();
    }
    if legacy > 0 {
        result.push_str(&format!(" | 旧版第一遍 {legacy} 份记录待校验"));
    }
    result
}

// Never delete a legacy ASR directory, an unrelated file or a linked folder.
pub fn cleanup(job: &Path) -> Result<()> {
    let cache = job.join(CACHE);
    if !cache.try_exists()? {
        return Ok(());
    }
    let meta = fs::symlink_metadata(&cache)?;
    ensure!(
        meta.is_dir() && !platform::reparse(&meta),
        "断点目录类型不符"
    );
    let mut files = Vec::new();
    for entry in fs::read_dir(&cache)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let meta = entry.metadata()?;
        ensure!(
            (checkpoint(&name).is_some() || name.starts_with(".pending-"))
                && meta.is_file()
                && !platform::reparse(&meta),
            "断点目录含额外内容，未清理"
        );
        files.push(entry.path());
    }
    for file in files {
        storage::remove_file(&file)?;
    }
    fs::remove_dir(cache)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoints_are_per_pass_and_cleanup_preserves_foreign_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join(CACHE);
        fs::create_dir(&dir).unwrap();
        for name in ["p1-0000.json", "p1-0123.json", "p2-0000.json", "mine.txt"] {
            fs::write(dir.join(name), b"test").unwrap();
        }
        assert_eq!(counts(tmp.path()), [2, 1]);
        assert!(cleanup(tmp.path()).is_err());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 4);
        fs::remove_file(dir.join("mine.txt")).unwrap();
        cleanup(tmp.path()).unwrap();
        assert!(!dir.exists());
    }
}
