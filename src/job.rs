use crate::{
    config::CopyMode,
    engine::{self, Engine},
    monitor::Outcome,
    platform,
    runner::{Runner, Step},
    scan::{self, Video},
    storage::{self, VideoLock},
    subtitle::Srt,
};
use anyhow::{Context, Result, bail, ensure};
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
            Ok(guard) => Some(guard),
            Err(e)
                if e.kind() == io::ErrorKind::PermissionDenied
                    && !PathBuf::from(format!("{}.whisperjav.lock", video.path.display()))
                        .try_exists()? =>
            {
                r.monitor
                    .log(format!("[任务 {n}] 视频目录只读，完成后尝试人工输出目录"));
                None
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists || e.raw_os_error() == Some(32) => {
                r.monitor.log(format!(
                    "[任务 {n}] 已有视频锁，未改动 {}",
                    video.path.display()
                ));
                return Ok(None);
            }
            Err(e) => return Err(e).context("无法创建视频锁"),
        };
        let t = &r.cfg.deep_seek;
        // Never infer ownership from a basename. A replaced video or different
        // language/model configuration gets a separate, deterministic workspace.
        let identity = serde_json::to_vec(&(
            &video.key,
            video.stamp,
            &engine.version,
            &r.cfg.transcription,
            &t.model,
            &t.target_language,
            &t.translate_tone,
            t.max_batch_size,
        ))?;
        let id = format!("wj-{:x}", Sha256::digest(identity))[..27].to_owned();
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
                let meta: serde_json::Value = serde_json::from_slice(
                    &fs::read(&marker).context("工作目录缺少任务标识，未使用现有文件")?,
                )?;
                ensure!(meta["id"] == id, "任务标识不符，未使用现有文件");
                for item in fs::read_dir(&dir)? {
                    ensure!(
                        !platform::reparse(&item?.metadata()?),
                        "工作目录含链接，已跳过"
                    );
                }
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

    fn input(&self, r: &Runner<'_>, temp: &Path) -> Result<PathBuf> {
        let settings = &r.cfg.processing;
        let copy = match settings.copy_mode {
            CopyMode::Auto => {
                self.video.key.starts_with(r"\\") || platform::network(&self.video.path)
            }
            CopyMode::Always => true,
            CopyMode::Never => false,
        };
        let needed = if copy { self.video.stamp.size } else { 0 };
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
        r.monitor
            .phase(self.n, &self.video.path, &self.dir, "复制视频到本地", None);
        let dest = temp
            .join("input")
            .with_extension(self.video.path.extension().context("缺少扩展名")?);
        let mut input = File::open(&self.video.path)?;
        let mut output = File::create_new(&dest)?;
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
        Ok(dest)
    }

    fn prepare(&self, r: &Runner<'_>, engine: &Engine) -> Result<()> {
        if self.source().try_exists()? {
            Srt::read(&self.source())?;
            r.monitor.log(format!("[任务 {}] 复用已校验的转录", self.n));
            return Ok(());
        }
        let temp = tempfile::Builder::new()
            .prefix("asr-")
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
        let translated = if self.translated().try_exists()? {
            let srt = Srt::read(&self.translated())?;
            original.verify_translation(&srt, target)?;
            r.monitor.log(format!("[任务 {}] 复用待写回的译文", self.n));
            srt
        } else {
            // Stable input lets PySubtrans resume its source.subtrans project. A fresh
            // output directory prevents a failed invocation from publishing an older SRT.
            let temp = tempfile::Builder::new()
                .prefix("translate-")
                .tempdir_in(&self.dir)?;
            let pending = temp.path().join("pending.srt");
            let cmd = engine.translate(r.cfg, &self.source(), &pending, temp.path())?;
            let exit = r.run(self.n, &self.video, &self.dir, Step::Translate, cmd);
            let result = exit.and_then(|()| {
                let translated = Srt::read(&pending)?;
                original.verify_translation(&translated, target)?;
                Ok(translated)
            });
            let srt = match result {
                Ok(srt) => srt,
                Err(e) => {
                    if let Ok(srt) = Srt::read(&pending) {
                        storage::replace(&self.dir.join("incomplete.srt"), &srt.bytes)?;
                    }
                    return Err(e);
                }
            };
            storage::publish(&self.translated(), &srt.bytes)?;
            temp.close().context("无法清理本轮翻译临时文件")?;
            srt
        };
        r.control.check()?;
        self.deliver(r, &translated)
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
        // Never recursively remove a reused work folder. Unknown files belong to the user.
        const OWNED: &[&str] = &[
            "source.srt",
            "source.subtrans",
            "source.srt.subtrans",
            "translated.srt",
            "whisperjav_run.json",
            "incomplete.srt",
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
