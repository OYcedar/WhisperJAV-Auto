use crate::{
    config::Config,
    monitor::Monitor,
    platform::Process,
    scan::{Failures, Video},
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs::File,
    io::{BufRead, BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

pub struct Control {
    cancelled: Arc<AtomicBool>,
    flag: Option<PathBuf>,
    service_error: OnceLock<&'static str>,
}

impl Control {
    pub fn new(flag: Option<PathBuf>) -> Result<Self> {
        let cancelled = Arc::new(AtomicBool::new(false));
        let signal = cancelled.clone();
        ctrlc::set_handler(move || signal.store(true, Ordering::Release))?;
        Ok(Self {
            cancelled,
            flag,
            service_error: OnceLock::new(),
        })
    }
    pub fn interrupted(&self) -> bool {
        if self.cancelled.load(Ordering::Acquire) {
            return true;
        }
        if self.flag.as_ref().is_some_and(|f| !f.is_file()) {
            self.cancelled.store(true, Ordering::Release);
            return true;
        }
        false
    }
    pub fn check(&self) -> Result<()> {
        ensure!(!self.interrupted(), "任务已中断");
        if let Some(message) = self.service_error.get() {
            bail!("{message}，本轮停止");
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Step {
    Asr,
    Translate,
}

pub struct Runner<'a> {
    pub cfg: &'a Config,
    pub control: &'a Control,
    pub monitor: &'a Monitor,
}

#[derive(Default)]
struct Evidence {
    resume: [Option<String>; 2],
    invalid_media: bool,
    service_error: Option<&'static str>,
    incomplete: bool,
    warning: Option<String>,
}

fn status_line(line: &str) -> Option<String> {
    if line.starts_with("Transcribing-progress [") {
        let percent = line
            .split_once('[')?
            .1
            .split_once(']')?
            .0
            .parse::<u8>()
            .ok()?;
        if percent <= 100 {
            return Some(format!("转录 {percent}%"));
        }
    }
    let text = line.rsplit_once(" - INFO - ").map_or(line, |(_, s)| s);
    if [
        "Transcribing [pass ",
        "Step ",
        "Pass 1 completed",
        "Pass 2 completed",
        "Pass 2 VAD:",
        "Transcribing:",
        "Transcribing group ",
        "Merge complete",
        "Translating ",
        "Scene ",
        "Batch ",
    ]
    .iter()
    .any(|prefix| text.starts_with(prefix))
    {
        return Some(text.chars().take(110).collect());
    }
    None
}

fn consume(line: &str, evidence: &mut Evidence, progress: &Mutex<String>) {
    if let Some((pass, detail)) = line
        .strip_prefix("WJA-RESUME ")
        .and_then(|s| s.split_once(' '))
        && matches!(pass, "1" | "2")
    {
        let message = format!(
            "第 {pass} 遍 {}",
            detail.chars().take(110).collect::<String>()
        );
        *progress.lock().unwrap() = message.clone();
        evidence.resume[usize::from(pass == "2")] = Some(message);
        return;
    }
    let lower = line.to_ascii_lowercase();
    evidence.invalid_media |= lower.contains("moov atom not found")
        || lower.contains("invalid data found when processing input");
    if [
        "insufficient balance",
        "insufficient_balance",
        "error code: 402",
        "http/1.1 402",
    ]
    .iter()
    .any(|s| lower.contains(s))
    {
        evidence.service_error = Some("DeepSeek 余额不足");
    } else if [
        "invalid api key",
        "invalid_api_key",
        "authenticationerror",
        "error code: 401",
        "http/1.1 401",
    ]
    .iter()
    .any(|s| lower.contains(s))
    {
        evidence.service_error = Some("DeepSeek 身份验证失败，请检查密钥");
    }
    evidence.incomplete |= [
        "translation incomplete",
        "translation failed",
        "any subtitles translated: no",
        "all subtitles translated: no",
    ]
    .iter()
    .any(|s| lower.contains(s));
    if lower.contains("auto-downgrading pass") {
        evidence.warning = Some(line.chars().take(220).collect());
    }
    if let Some(info) = status_line(line) {
        *progress.lock().unwrap() = info;
    }
}

fn drain(
    stream: impl Read,
    file: File,
    cfg: &Config,
    progress: &Mutex<String>,
) -> Result<Evidence> {
    // Drain both pipes while the child is live. Handle CR-only progress and bound memory
    // even if the tool emits an enormous unbroken diagnostic.
    let mut input = BufReader::new(stream);
    let mut out = BufWriter::new(file);
    let mut line = Vec::with_capacity(512);
    let mut overflow = false;
    let mut seen = Evidence::default();
    let mut write_error = None;
    let mut flushed = Instant::now();
    loop {
        let chunk = input.fill_buf()?;
        let eof = chunk.is_empty();
        let len = chunk
            .iter()
            .position(|&b| b == b'\r' || b == b'\n')
            .unwrap_or(chunk.len());
        let end = len != chunk.len();
        if line.len() + len <= 64 * 1024 && !overflow {
            line.extend_from_slice(&chunk[..len]);
        } else {
            overflow = true;
        }
        if (end || eof) && (overflow || !line.is_empty()) {
            let text = if overflow {
                "[过长的日志行已省略]".into()
            } else {
                cfg.deep_seek.redact(&String::from_utf8_lossy(&line))
            };
            consume(&text, &mut seen, progress);
            if write_error.is_none() {
                write_error = writeln!(out, "{text}").err();
                if write_error.is_none() && flushed.elapsed() >= Duration::from_secs(1) {
                    write_error = out.flush().err();
                    flushed = Instant::now();
                }
            }
            line.clear();
            overflow = false;
        }
        if eof {
            break;
        }
        input.consume(len + usize::from(end));
    }
    if let Some(e) = write_error {
        return Err(e.into());
    }
    out.flush()?;
    Ok(seen)
}

impl Runner<'_> {
    pub fn run(
        &self,
        n: usize,
        video: &Video,
        dir: &Path,
        step: Step,
        mut cmd: Command,
    ) -> Result<()> {
        self.control.check()?;
        let p = &self.cfg.processing;
        let (kind, title, minutes) = match step {
            Step::Asr => ("asr", "双遍转录", p.transcription_timeout_minutes),
            Step::Translate => ("translate", "DeepSeek 翻译", p.translation_timeout_minutes),
        };
        let timeout = (minutes > 0).then(|| Duration::from_secs(u64::from(minutes) * 60));
        let name = format!("{kind}-{}-{n}", self.monitor.id);
        let folder = self.monitor.base.join("process-logs");
        let stdout = folder.join(format!("{name}-stdout.log"));
        let stderr = folder.join(format!("{name}-stderr.log"));
        let out = File::create_new(&stdout)?;
        let err = File::create_new(&stderr)?;
        self.monitor.log(format!(
            "[任务 {n}] {title} | 程序 {} | 工作目录 {} | 日志 {} / {}",
            Path::new(cmd.get_program()).display(),
            dir.display(),
            stdout.display(),
            stderr.display()
        ));
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut process = Process::spawn(&mut cmd)?;
        let pid = process.child.id();
        self.monitor.phase(n, &video.path, dir, title, Some(pid));
        let out_pipe = process.child.stdout.take().context("缺少输出管道")?;
        let err_pipe = process.child.stderr.take().context("缺少错误管道")?;
        let current = Mutex::new(String::new());
        let started = Instant::now();
        let mut last = started;
        let mut prev = String::new();
        let (exit, a, b) = thread::scope(|scope| -> Result<_> {
            let left = scope.spawn(|| drain(out_pipe, out, self.cfg, &current));
            let right = scope.spawn(|| drain(err_pipe, err, self.cfg, &current));
            let exit = process.wait(timeout, || {
                self.control.check()?;
                if last.elapsed() >= Duration::from_secs(2) {
                    let now = current.lock().unwrap().clone();
                    if now != prev || last.elapsed() >= Duration::from_secs(30) {
                        self.monitor.progress(
                            n,
                            &format!("{title} {} 秒 | {now}", started.elapsed().as_secs()),
                        );
                        prev = now;
                        last = Instant::now();
                    }
                }
                Ok(())
            });
            let a = left
                .join()
                .map_err(|_| anyhow::anyhow!("读取标准输出失败"))??;
            let b = right
                .join()
                .map_err(|_| anyhow::anyhow!("读取错误输出失败"))??;
            Ok((exit?, a, b))
        })?;
        self.monitor.log(format!(
            "[任务 {n}] {title} {exit} | 耗时 {:.1} 秒",
            started.elapsed().as_secs_f64()
        ));
        for report in a.resume.into_iter().chain(b.resume).flatten() {
            self.monitor.log(format!("[任务 {n}] {report}"));
        }
        if let Some(warning) = a.warning.or(b.warning) {
            self.monitor
                .log(format!("[任务 {n}] 引擎参数调整 {warning}"));
        }
        self.control.check()?;
        if step == Step::Translate
            && let Some(message) = a.service_error.or(b.service_error)
        {
            let _ = self.control.service_error.set(message);
            bail!("{message}，已保留原字幕");
        }
        if !exit.success() && step == Step::Asr && (a.invalid_media || b.invalid_media) {
            Failures::record(&self.cfg.paths, video, "ffmpeg 报告媒体格式损坏")?;
            bail!("媒体损坏，已记录当前文件版本");
        }
        ensure!(exit.success(), "{title} 失败 {exit} | {}", stderr.display());
        ensure!(
            step != Step::Translate || !(a.incomplete || b.incomplete),
            "翻译器报告漏译或失败 | {}",
            stderr.display()
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn incomplete_and_errors_are_distinct() {
        let mut e = Evidence::default();
        let text = Mutex::new(String::new());
        consume("Invalid argument", &mut e, &text);
        consume("Translation completed in 4s", &mut e, &text);
        assert!(!e.incomplete && !e.invalid_media);
        consume(
            "[TRANSLATE]   TRANSLATION INCOMPLETE: 1 of 20 subtitles not translated",
            &mut e,
            &text,
        );
        assert!(e.incomplete);
        consume("Transcribing-progress [67]", &mut e, &text);
        assert_eq!(*text.lock().unwrap(), "转录 67%");
        assert!(e.service_error.is_none());
        consume("Error code: 401 - Authentication Fails", &mut e, &text);
        assert!(e.service_error.unwrap().contains("身份验证"));
        consume("Insufficient Balance", &mut e, &text);
        assert!(e.service_error.unwrap().contains("余额不足"));
    }
}
