use crate::{
    config::{Config, CopyMode},
    engine::{self, Engine},
    monitor::Outcome,
    platform,
    runner::{Runner, Step},
    scan::{self, Video},
    storage::{self, VideoLock},
    subtitle::Srt,
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::Instant,
};

struct Job {
    n: usize,
    video: Video,
    dir: PathBuf,
    id: String,
    _video_lock: Option<VideoLock>,
}

#[derive(Serialize, Deserialize)]
struct LocalCopy {
    id: String,
    file: String,
    #[serde(flatten)]
    stamp: scan::Stamp,
    sha256: String,
}

const COPY_MARKER: &str = "video-copy.json";

fn stage_name(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix).is_some_and(|suffix| {
        suffix.len() == 6
            && suffix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    })
}

fn hash_video(path: &Path, r: &Runner<'_>) -> Result<String> {
    let mut file = File::open(path)?;
    let mut sha = Sha256::new();
    let mut block = vec![0; 4 * 1024 * 1024];
    loop {
        r.control.check()?;
        let n = file.read(&mut block)?;
        if n == 0 {
            return Ok(format!("{:x}", sha.finalize()));
        }
        sha.update(&block[..n]);
    }
}

// Keep the v2.0.0 identity byte-for-byte compatible. NAS drive and UNC aliases
// share a key; a different stamp or transcription configuration never does.
fn work_id(cfg: &Config, version: &str, video: &Video) -> Result<String> {
    let t = &cfg.deep_seek;
    let identity = serde_json::to_vec(&(
        &video.key,
        video.stamp,
        version,
        &cfg.transcription,
        &t.model,
        &t.target_language,
        &t.translate_tone,
        t.max_batch_size,
    ))?;
    Ok(format!("wj-{:x}", Sha256::digest(identity))[..27].to_owned())
}

fn validate_marker(
    cfg: &Config,
    version: &str,
    video: &Video,
    id: &str,
    marker: &Path,
) -> Result<()> {
    let info = fs::symlink_metadata(marker).context("工作目录缺少任务标识，未使用现有文件")?;
    ensure!(
        info.is_file() && !platform::reparse(&info) && info.len() < 1024 * 1024,
        "任务标识文件无效"
    );
    let meta: serde_json::Value = serde_json::from_slice(&fs::read(marker)?)?;
    let path = meta["videoPath"].as_str().context("任务标识缺少视频路径")?;
    ensure!(
        meta["id"] == id
            && meta["stamp"] == json!(video.stamp)
            && meta["whisperJavVersion"] == version
            && meta["model"] == cfg.deep_seek.model
            && meta["targetLanguage"] == cfg.deep_seek.target_language
            && cfg.paths.key(Path::new(path)) == video.key,
        "任务标识不符，未使用现有文件"
    );
    Ok(())
}

pub fn preview(cfg: &Config, version: &str, video: &Video) -> Option<String> {
    let id = work_id(cfg, version, video).ok()?;
    let dir = cfg.paths.work_root.join(&id);
    let meta = fs::symlink_metadata(&dir).ok()?;
    if !meta.is_dir() || platform::reparse(&meta) {
        return None;
    }
    validate_marker(cfg, version, video, &id, &dir.join("job.json")).ok()?;
    Some(if dir.join("source.srt").is_file() {
        "发现已保存的转录，启动时校验".into()
    } else {
        crate::resume::summary(&dir)
    })
}

impl Job {
    fn source(&self) -> PathBuf {
        self.dir.join("source.srt")
    }
    fn translated(&self) -> PathBuf {
        self.dir.join("translated.srt")
    }

    fn open(r: &Runner<'_>, engine: &Engine, n: usize, video: Video) -> Result<Option<Self>> {
        r.control.check()?;
        video.unchanged()?;
        if scan::has_external(&video.path)? {
            r.monitor.log(format!(
                "[任务 {n}] 已新增外挂字幕，跳过 {}",
                video.path.display()
            ));
            return Ok(None);
        }
        let lock = match VideoLock::new(&video.path) {
            Ok(guard) => {
                if guard.recovered {
                    r.monitor
                        .log(format!("[任务 {n}] 已独占接管上次中断遗留的视频锁"));
                }
                Some(guard)
            }
            Err(e)
                if e.kind() == io::ErrorKind::PermissionDenied
                    && !PathBuf::from(format!("{}.whisperjav.lock", video.path.display()))
                        .try_exists()? =>
            {
                r.monitor
                    .log(format!("[任务 {n}] 视频目录只读，完成后尝试人工输出目录"));
                None
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::AlreadyExists | io::ErrorKind::PermissionDenied
                ) || e.raw_os_error() == Some(32) =>
            {
                r.monitor.log(format!(
                    "[任务 {n}] 视频锁正在使用或无法安全接管，跳过 {}",
                    video.path.display()
                ));
                return Ok(None);
            }
            Err(e) => return Err(e).context("无法创建视频锁"),
        };
        let t = &r.cfg.deep_seek;
        let id = work_id(r.cfg, &engine.version, &video)?;
        let dir = r.cfg.paths.work_root.join(&id);
        let marker = dir.join("job.json");
        match fs::create_dir(&dir) {
            Ok(()) => {
                let meta = json!({"id":id,"videoPath":video.path,"stamp":video.stamp,
                    "whisperJavVersion":engine.version,"model":t.model,"targetLanguage":t.target_language});
                storage::json(&marker, &meta)?;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                storage::ensure_directory(&dir)?;
                for item in fs::read_dir(&dir)? {
                    ensure!(
                        !platform::reparse(&item?.metadata()?),
                        "工作目录含链接，已跳过"
                    );
                }
                validate_marker(r.cfg, &engine.version, &video, &id, &marker)?;
            }
            Err(e) => return Err(e.into()),
        }
        r.monitor.phase(n, &video.path, &dir, "准备处理", None);
        Ok(Some(Self {
            n,
            video,
            dir,
            id,
            _video_lock: lock,
        }))
    }

    fn local_input(&self, r: &Runner<'_>, name: &Path) -> Result<Option<PathBuf>> {
        let marker = self.dir.join(COPY_MARKER);
        let saved = if marker.try_exists()? {
            serde_json::from_slice::<LocalCopy>(&fs::read(&marker)?).ok()
        } else {
            None
        };
        let mut dirs = Vec::new();
        if let Some(saved) = saved
            && saved.id == self.id
            && saved.stamp == self.video.stamp
            && (stage_name(&saved.file, "media-") || stage_name(&saved.file, "asr-"))
        {
            dirs.push((saved.file, Some(saved.sha256)));
        } else {
            // v2.0.0 had no copy receipt. Verify the entire file once against
            // the source before adopting it; never infer completion from size.
            for item in fs::read_dir(&self.dir)? {
                let item = item?;
                let folder = item.file_name().to_string_lossy().into_owned();
                if stage_name(&folder, "asr-") {
                    dirs.push((folder, None));
                }
            }
        }
        for (folder, expected) in dirs {
            let dir = self.dir.join(&folder);
            let path = dir.join(name);
            if !fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir() && !platform::reparse(&m))
                || !fs::symlink_metadata(&path).is_ok_and(|m| {
                    m.is_file() && !platform::reparse(&m) && m.len() == self.video.stamp.size
                })
            {
                continue;
            }
            r.monitor.phase(
                self.n,
                &self.video.path,
                &self.dir,
                "校验本地视频副本",
                None,
            );
            let sha256 = hash_video(&path, r)?;
            let matched = match expected {
                Some(value) => sha256 == value,
                None => {
                    r.monitor.log(format!(
                        "[任务 {}] 首次续跑，核对旧副本与原视频的完整内容",
                        self.n
                    ));
                    let same = hash_video(&self.video.path, r)? == sha256;
                    if same {
                        self.video.unchanged()?;
                        self.save_copy(&folder, &sha256)?;
                    }
                    same
                }
            };
            if matched {
                self.video.unchanged()?;
                r.monitor
                    .log(format!("[任务 {}] 已复用完整本地副本，跳过复制", self.n));
                return Ok(Some(path));
            }
            r.monitor.log(format!(
                "[任务 {}] 副本校验不符，将从源视频重新复制",
                self.n
            ));
        }
        Ok(None)
    }

    fn save_copy(&self, folder: &str, hash: &str) -> Result<()> {
        storage::json(
            &self.dir.join(COPY_MARKER),
            &LocalCopy {
                id: self.id.clone(),
                stamp: self.video.stamp,
                file: folder.to_owned(),
                sha256: hash.to_owned(),
            },
        )
    }

    fn input(&self, r: &Runner<'_>, temp: &Path) -> Result<PathBuf> {
        let settings = &r.cfg.processing;
        let copy = match settings.copy_mode {
            CopyMode::Auto => {
                self.video.key.starts_with(r"\\") || platform::network(&self.video.path)
            }
            CopyMode::Always => true,
            CopyMode::Never => false,
        };
        let name =
            Path::new("input").with_extension(self.video.path.extension().context("缺少扩展名")?);
        let existing = if copy {
            self.local_input(r, &name)?
        } else {
            None
        };
        let needed = if copy && existing.is_none() {
            self.video.stamp.size
        } else {
            0
        };
        let free = platform::free_space(temp)?;
        let reserve = u64::from(settings.reserve_space_mib) * 1024 * 1024;
        ensure!(
            free >= needed.saturating_add(reserve),
            "工作盘空间不足，{} 可用 {} MiB，需 {} MiB",
            temp.display(),
            free >> 20,
            needed.saturating_add(reserve) >> 20
        );
        if !copy {
            return Ok(self.video.path.clone());
        }
        if let Some(path) = existing {
            return Ok(path);
        }
        r.monitor
            .phase(self.n, &self.video.path, &self.dir, "复制视频到本地", None);
        let folder = tempfile::Builder::new()
            .prefix("media-")
            .tempdir_in(&self.dir)?;
        let dest = folder.path().join(name);
        let mut input = File::open(&self.video.path)?;
        let mut output = File::create_new(&dest)?;
        let mut sha = Sha256::new();
        let mut block = vec![0; 4 * 1024 * 1024];
        let mut copied = 0u64;
        let mut heartbeat = Instant::now();
        loop {
            r.control.check()?;
            let len = input.read(&mut block)?;
            if len == 0 {
                break;
            }
            output.write_all(&block[..len])?;
            sha.update(&block[..len]);
            copied += len as u64;
            ensure!(copied <= needed, "视频复制时源文件变大");
            if heartbeat.elapsed().as_secs() >= 5 {
                r.monitor.progress(
                    self.n,
                    &format!("复制 {}/{} MiB", copied >> 20, needed >> 20),
                );
                heartbeat = Instant::now();
            }
        }
        output.flush()?;
        ensure!(
            copied == needed && output.metadata()?.len() == needed,
            "本地副本大小不符"
        );
        self.video.unchanged()?;
        drop(output);
        self.save_copy(
            folder
                .path()
                .file_name()
                .and_then(|s| s.to_str())
                .context("副本目录无效")?,
            &format!("{:x}", sha.finalize()),
        )?;
        let _ = folder.keep();
        Ok(dest)
    }

    fn release_copy(&self, input: &Path) -> Result<()> {
        // Only remove the file from our own verified media directory. Old
        // workspaces, the source video and unknown files are never removed.
        if input == self.video.path {
            return Ok(());
        }
        if let Some(dir) = input.parent()
            && dir.parent() == Some(self.dir.as_path())
            && dir
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|name| stage_name(name, "media-"))
        {
            storage::remove_file(input)?;
            fs::remove_dir(dir)?;
        }
        storage::remove_file(&self.dir.join(COPY_MARKER))?;
        Ok(())
    }

    fn prepare(&self, r: &Runner<'_>, engine: &Engine) -> Result<()> {
        if self.source().try_exists()? {
            Srt::read(&self.source())?;
            r.monitor.log(format!("[任务 {}] 复用已校验的转录", self.n));
            return Ok(());
        }
        if engine.resume_python.is_some() {
            r.monitor.log(format!(
                "[任务 {}] 已开启分段续跑 | {} | 重新切分后按音频逐段校验",
                self.n,
                crate::resume::summary(&self.dir)
            ));
        } else {
            r.monitor.log(format!(
                "[任务 {}] 当前引擎使用完整转录模式，仅复用已完成的整份字幕",
                self.n
            ));
        }
        let temp = tempfile::Builder::new()
            .prefix("asr-run-")
            .tempdir_in(&self.dir)?;
        let input = self.input(r, temp.path())?;
        let cmd = engine.transcribe(r.cfg, &input, temp.path())?;
        let exit = r.run(self.n, &self.video, &self.dir, Step::Asr, cmd);
        let report = temp.path().join("whisperjav_run.json");
        if report.is_file() {
            storage::replace(&self.dir.join("whisperjav_run.json"), &fs::read(report)?)?;
        }
        if let Err(e) = exit {
            // Keep a suspect merged SRT for inspection, never as a resume point.
            for file in fs::read_dir(temp.path())?.flatten() {
                if file
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".merged.whisperjav.srt")
                    && let Ok(srt) = Srt::read(&file.path())
                {
                    storage::replace(&self.dir.join("review.srt"), &srt.bytes)?;
                }
            }
            return Err(e);
        }
        let (path, count) = engine::read_result(temp.path(), &input, engine.modern)?;
        let src = Srt::read(&path)?;
        ensure!(
            count.is_none_or(|count| count == src.len()),
            "转录报告条数与合并字幕不符"
        );
        self.video.unchanged()?;
        storage::publish(&self.source(), &src.bytes)?;
        if let Err(e) = self.release_copy(&input) {
            r.monitor.log(format!(
                "[任务 {}] 完整转录已保存，保留本地副本 {e:#}",
                self.n
            ));
        }
        r.monitor
            .log(format!("[任务 {}] 转录完成，共 {} 条", self.n, src.len()));
        temp.close().context("无法清理本轮转录临时文件")?;
        Ok(())
    }

    fn translate(&self, r: &Runner<'_>, engine: &Engine) -> Result<Outcome> {
        r.control.check()?;
        self.video.unchanged()?;
        if scan::has_external(&self.video.path)? {
            r.monitor
                .log(format!("[任务 {}] 处理期间已有字幕，未启动翻译", self.n));
            return Ok(Outcome::Skipped);
        }
        let original = Srt::read(&self.source())?;
        let target = &r.cfg.deep_seek.target_language;
        let project = self.source().with_extension("subtrans");
        let review = self.dir.join("review-translation.srt");
        let verify = |srt: Srt| -> Result<_> {
            original.verify_translation(&srt, target, &project)?;
            let cleaned = srt.clean_for_output(&original, target)?;
            Ok((srt, cleaned))
        };
        let cached = self.translated().try_exists()?;
        let (translated, cleaned) = if cached {
            let ready = verify(Srt::read(&self.translated())?)?;
            r.monitor.log(format!("[任务 {}] 复用待写回的译文", self.n));
            ready
        } else if !review.try_exists()?
            && let Ok(srt) = Srt::read(&self.dir.join("incomplete.srt"))
            && srt.len() > original.len()
            && let Ok(ready) = verify(srt)
        {
            // v2.1.0 quarantined successful exports when PySubtrans split long
            // lines. Only recover them with full independent project evidence.
            r.monitor
                .log(format!("[任务 {}] 复用已核实的拆句译文，跳过翻译", self.n));
            ready
        } else {
            // Stable input lets PySubtrans resume its source.subtrans project. A fresh
            // output directory prevents a failed invocation from publishing an older SRT.
            let temp = tempfile::Builder::new()
                .prefix("translate-")
                .tempdir_in(&self.dir)?;
            let pending = temp.path().join("pending.srt");
            let cmd = engine.translate(r.cfg, &self.source(), &pending, temp.path())?;
            let exit = r.run(self.n, &self.video, &self.dir, Step::Translate, cmd);
            let result = exit.and_then(|()| Srt::read(&pending)).and_then(verify);
            let ready = match result {
                Ok(ready) => ready,
                Err(e) => {
                    // A failed export is diagnostic only, never a resume point.
                    if let Ok(srt) = Srt::read(&pending) {
                        storage::replace(&review, &srt.bytes)?;
                    }
                    return Err(e);
                }
            };
            if let Err(e) = temp.close() {
                r.monitor
                    .log(format!("[任务 {}] 翻译临时目录清理失败 {e}", self.n));
            }
            ready
        };
        if !cached {
            storage::publish(&self.translated(), &translated.bytes)?;
        }
        r.control.check()?;
        if translated.len() > original.len() {
            r.monitor.log(format!(
                "[任务 {}] 拆句校验通过，原文 {} 条，译文 {} 条",
                self.n,
                original.len(),
                translated.len()
            ));
        }
        if cleaned.is_some() {
            r.monitor
                .log(format!("[任务 {}] 已去除与原文对应的句尾乱码", self.n));
        }
        self.deliver(r, cleaned.as_ref().unwrap_or(&translated))
    }

    fn deliver(&self, r: &Runner<'_>, srt: &Srt) -> Result<Outcome> {
        let target = self.video.target();
        r.monitor
            .phase(self.n, &self.video.path, &self.dir, "写回字幕", None);
        let write = (|| -> Result<()> {
            self.video.unchanged()?;
            ensure!(
                !scan::has_external(&self.video.path)?,
                "检测到新加入的字幕，未覆盖"
            );
            storage::publish(&target, &srt.bytes)
        })();
        if let Err(e) = write {
            let folder = &r.cfg.paths.manual_output_dir;
            storage::ensure_directory(folder)?;
            let name = target.file_name().context("字幕路径无效")?;
            let mut fallback = folder.join(name);
            if fallback.try_exists()? && fs::read(&fallback)? != srt.bytes {
                let sub = folder.join(&self.id);
                storage::ensure_directory(&sub)?;
                fallback = sub.join(name);
            }
            if fallback.try_exists()? {
                ensure!(
                    fs::read(&fallback)? == srt.bytes,
                    "人工输出目录存在不同的同名文件"
                );
            } else {
                storage::publish(&fallback, &srt.bytes)?;
            }
            r.monitor.log(format!(
                "[任务 {}] 写回失败 {e:#} | 已保留 {}，下次可重试写回",
                self.n,
                fallback.display()
            ));
            return Ok(Outcome::Manual);
        }
        r.monitor.log(format!(
            "[任务 {}] 已写回 {} 条字幕到 {}",
            self.n,
            srt.len(),
            target.display()
        ));
        if let Err(e) = self.cleanup() {
            r.monitor.log(format!("已写回，工作目录未完全清理 {e:#}"));
        }
        Ok(Outcome::Complete)
    }

    fn cleanup(&self) -> Result<()> {
        crate::resume::cleanup(&self.dir)?;
        // Never recursively remove a reused work folder. Unknown files belong to the user.
        const OWNED: &[&str] = &[
            "source.srt",
            "source.subtrans",
            "source.srt.subtrans",
            "translated.srt",
            "whisperjav_run.json",
            "incomplete.srt",
            "review-translation.srt",
            "review.srt",
            "job.json",
        ];
        for item in fs::read_dir(&self.dir)? {
            let item = item?;
            if !OWNED.contains(&item.file_name().to_string_lossy().as_ref())
                || !item.file_type()?.is_file()
            {
                bail!("目录含附加内容，保留 {}", self.dir.display());
            }
        }
        for name in OWNED {
            storage::remove_file(&self.dir.join(name))?;
        }
        fs::remove_dir(&self.dir)?;
        Ok(())
    }
}

fn record(r: &Runner<'_>, n: usize, path: &Path, result: Result<Outcome>) {
    let outcome = match result {
        Ok(value) => value,
        Err(_) if r.control.interrupted() => return,
        Err(e) => {
            r.monitor
                .log(format!("[任务 {n}] 失败 {} | {e:#}", path.display()));
            Outcome::Failed
        }
    };
    r.monitor.record(n, outcome);
}

pub fn process(r: &Runner<'_>, engine: &Engine, queue: Vec<Video>) -> Result<()> {
    r.monitor.queue(queue.len());
    if queue.is_empty() {
        return Ok(());
    }
    let workers = r
        .cfg
        .processing
        .max_concurrent_translations
        .min(queue.len());
    // Zero buffered jobs: a worker must take ownership of the lock and the durable
    // transcript before the single GPU lane can move on to the next video.
    let (sender, receiver) = mpsc::sync_channel::<Job>(0);
    let receiver = Arc::new(Mutex::new(receiver));
    thread::scope(|scope| -> Result<()> {
        for _ in 0..workers {
            let receiver = Arc::clone(&receiver);
            scope.spawn(move || {
                loop {
                    let received = receiver.lock().unwrap().recv();
                    let Ok(job) = received else { break };
                    if r.control.check().is_err() {
                        break;
                    }
                    record(r, job.n, &job.video.path, job.translate(r, engine));
                }
            });
        }
        drop(receiver);
        let submit = || -> Result<()> {
            for (index, video) in queue.into_iter().enumerate() {
                r.control.check()?;
                let n = index + 1;
                let path = video.path.clone();
                let ready = Job::open(r, engine, n, video).and_then(|job| {
                    if let Some(job) = &job {
                        job.prepare(r, engine)?;
                    }
                    Ok(job)
                });
                match ready {
                    Ok(Some(job)) => {
                        r.monitor
                            .phase(n, &job.video.path, &job.dir, "等待翻译或写回", None);
                        sender
                            .send(job)
                            .map_err(|_| anyhow::anyhow!("翻译线程已结束"))?;
                    }
                    Ok(None) => record(r, n, &path, Ok(Outcome::Skipped)),
                    Err(e) => record(r, n, &path, Err(e)),
                }
            }
            Ok(())
        };
        let result = submit();
        drop(sender);
        result
    })?;
    r.control.check()
}
