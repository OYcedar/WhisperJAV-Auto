use crate::{config::Config, engine, scan::Failures, storage};
use anyhow::{Context, Result};
use chrono::Local;
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, SystemTime},
};

pub fn now() -> String {
    Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Activity {
    video_path: PathBuf,
    job_dir: PathBuf,
    step: String,
    process_id: Option<u32>,
    started_at: String,
    progress: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct State {
    updated_at: String,
    status: String,
    step: String,
    main_pid: u32,
    process_id: Option<u32>,
    video_path: PathBuf,
    job_dir: PathBuf,
    log_file: PathBuf,
    active: BTreeMap<usize, Activity>,
    total: usize,
    completed: usize,
    failed: usize,
    manual: usize,
    skipped: usize,
}

#[derive(Clone, Copy)]
pub enum Outcome {
    Complete,
    Failed,
    Manual,
    Skipped,
}

struct Live {
    state: State,
    log: File,
    warned: bool,
}

pub struct Monitor {
    pub base: PathBuf,
    pub id: String,
    live: Mutex<Live>,
}

impl Monitor {
    pub fn new(base: &Path) -> Result<Self> {
        storage::ensure_directory(&base.join("logs"))?;
        storage::ensure_directory(&base.join("process-logs"))?;
        let main_pid = std::process::id();
        let id = format!("{}-{main_pid}", Local::now().format("%Y%m%d-%H%M%S-%3f"));
        let log_file = base.join("logs").join(format!("run-{id}.log"));
        let log = File::create_new(&log_file)?;
        let state = State {
            updated_at: now(),
            status: "running".into(),
            step: "扫描队列".into(),
            main_pid,
            process_id: None,
            video_path: PathBuf::new(),
            job_dir: PathBuf::new(),
            log_file,
            active: BTreeMap::new(),
            total: 0,
            completed: 0,
            failed: 0,
            manual: 0,
            skipped: 0,
        };
        storage::json(&base.join("current-task.json"), &state)?;
        storage::replace(&base.join("main-pid.txt"), main_pid.to_string().as_bytes())?;
        Ok(Self {
            base: base.to_owned(),
            id,
            live: Mutex::new(Live {
                state,
                log,
                warned: false,
            }),
        })
    }

    pub fn log(&self, message: impl AsRef<str>) {
        let line = format!("[{}] {}", now(), message.as_ref());
        let mut live = self.live.lock().unwrap_or_else(|e| e.into_inner());
        let _ = writeln!(io::stdout().lock(), "{line}");
        if let Err(e) = writeln!(live.log, "{line}") {
            eprintln!("日志写入失败 {e}");
        }
    }

    fn update(&self, modify: impl FnOnce(&mut State)) {
        let mut live = self.live.lock().unwrap_or_else(|e| e.into_inner());
        let state = &mut live.state;
        modify(state);
        state.updated_at = now();
        if let Some((_, a)) = state.active.last_key_value() {
            state.step.clone_from(&a.step);
            state.video_path.clone_from(&a.video_path);
            state.job_dir.clone_from(&a.job_dir);
            state.process_id = a.process_id;
        } else {
            state.video_path.clear();
            state.job_dir.clear();
            state.process_id = None;
        }
        if let Err(e) = storage::json(&self.base.join("current-task.json"), state)
            && !live.warned
        {
            eprintln!("任务状态更新失败 {e:#}");
            live.warned = true;
        }
    }

    pub fn queue(&self, total: usize) {
        self.update(|s| {
            s.total = total;
            s.step = "队列就绪".into();
        });
    }

    pub fn phase(&self, n: usize, path: &Path, dir: &Path, step: &str, pid: Option<u32>) {
        self.update(|s| {
            s.active.insert(
                n,
                Activity {
                    video_path: path.into(),
                    job_dir: dir.into(),
                    step: step.into(),
                    process_id: pid,
                    started_at: now(),
                    progress: String::new(),
                },
            );
        });
        let process = pid.map(|id| format!(" | PID {id}")).unwrap_or_default();
        self.log(format!("[任务 {n}] {step}{process} | {}", path.display()));
    }

    pub fn progress(&self, n: usize, message: &str) {
        self.update(|s| {
            if let Some(a) = s.active.get_mut(&n) {
                a.progress = message.into();
            }
        });
        self.log(format!("[任务 {n}] {message}"));
    }

    pub fn record(&self, n: usize, result: Outcome) {
        let mut summary = String::new();
        self.update(|s| {
            s.active.remove(&n);
            match result {
                Outcome::Complete => s.completed += 1,
                Outcome::Failed => s.failed += 1,
                Outcome::Manual => s.manual += 1,
                Outcome::Skipped => s.skipped += 1,
            }
            let finished = s.completed + s.failed + s.manual + s.skipped;
            let percent = finished * 100 / s.total.max(1);
            summary = format!(
                "进度 {percent}% ({finished}/{}) | 成功 {}，待写回 {}，跳过 {}，失败 {}",
                s.total, s.completed, s.manual, s.skipped, s.failed
            );
            s.step.clone_from(&summary);
        });
        self.log(summary);
    }

    pub fn finish(&self, interrupted: bool, error: bool) -> Result<bool> {
        let (ok, message) = {
            let mut live = self.live.lock().unwrap_or_else(|e| e.into_inner());
            let s = &mut live.state;
            let ok = !error && !interrupted && s.failed == 0 && s.manual == 0;
            s.status = if interrupted {
                "interrupted"
            } else if ok {
                "finished"
            } else {
                "failed"
            }
            .into();
            s.step = format!(
                "{} | 成功 {}，待写回 {}，跳过 {}，失败 {}，未完成 {}",
                if interrupted {
                    "已中断"
                } else if ok {
                    "本轮结束"
                } else {
                    "本轮存在错误"
                },
                s.completed,
                s.manual,
                s.skipped,
                s.failed,
                s.total
                    .saturating_sub(s.completed + s.manual + s.skipped + s.failed)
            );
            s.active.clear();
            s.process_id = None;
            s.updated_at = now();
            storage::json(&self.base.join("last-task.json"), s)?;
            (ok, s.step.clone())
        };
        self.log(message);
        Ok(ok)
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        for file in ["main-pid.txt", "current-task.json"] {
            if let Err(e) = storage::remove_file(&self.base.join(file)) {
                eprintln!("无法移除本轮状态 {file} {e}");
            }
        }
    }
}

fn generated_log(dir: &str, name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".log") else {
        return false;
    };
    let mut parts = stem.split('-');
    let kind = parts.next();
    for width in [8, 6, 3] {
        if !parts
            .next()
            .is_some_and(|p| p.len() == width && p.bytes().all(|b| b.is_ascii_digit()))
        {
            return false;
        }
    }
    let number = |p: &str| p.parse::<u32>().is_ok_and(|n| n > 0);
    if !parts.next().is_some_and(number) {
        return false;
    }
    match (dir, kind) {
        ("logs", Some("run")) => parts.next().is_none(),
        ("process-logs", Some("translate" | "asr")) => {
            parts.next().is_some_and(number)
                && matches!(parts.next(), Some("stdout" | "stderr"))
                && parts.next().is_none()
        }
        _ => false,
    }
}

pub fn prune_logs(monitor: &Monitor, days: u32) {
    if days == 0 {
        return;
    }
    let age = Duration::from_secs(u64::from(days) * 86400);
    for dir in ["logs", "process-logs"] {
        let Ok(entries) = fs::read_dir(monitor.base.join(dir)) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if !generated_log(dir, name) {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_file()
                && !crate::platform::reparse(&meta)
                && meta
                    .modified()
                    .is_ok_and(|t| t.elapsed().is_ok_and(|e| e > age))
                && let Err(e) = fs::remove_file(entry.path())
            {
                monitor.log(format!("清理旧日志失败 {} | {e}", entry.path().display()));
            }
        }
    }
}

fn recent(dir: &Path, folders: bool) -> Vec<PathBuf> {
    let Ok(files) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut items = files
        .flatten()
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            if crate::platform::reparse(&meta)
                || meta.is_dir() != folders
                || (!folders && e.path().extension()? != "log")
            {
                return None;
            }
            Some((meta.modified().unwrap_or(SystemTime::UNIX_EPOCH), e.path()))
        })
        .collect::<Vec<_>>();
    items.sort_unstable_by(|a, b| b.cmp(a));
    items.into_iter().take(5).map(|(_, p)| p).collect()
}

fn field<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or("")
}

pub fn status(cfg: &Config) -> Result<()> {
    let p = &cfg.paths;
    let t = &cfg.deep_seek;
    let active = storage::active(&p.base_dir)?;
    let enabled = p.base_dir.join("enabled.flag").is_file();
    println!("WhisperJAV-Auto {} | Rust", env!("CARGO_PKG_VERSION"));
    match engine::find_tool(&p.whisper_jav_install_dir, "whisperjav") {
        Ok(exe) => println!(
            "WhisperJAV {} | {}",
            engine::installed_version(&exe)
                .as_deref()
                .unwrap_or("未知版本"),
            exe.display()
        ),
        Err(e) => println!("WhisperJAV 不可用 | {e}"),
    }
    println!(
        "自动处理 {} | {}",
        if enabled { "ON" } else { "OFF" },
        if active {
            "本轮正在运行"
        } else {
            "当前空闲"
        }
    );
    println!(
        "DeepSeek 模型 {} | 目标语言 {} | 翻译风格 {} | 密钥 {}",
        t.model,
        t.target_language,
        t.translate_tone,
        if t.key().is_ok() {
            "已配置"
        } else {
            "未配置"
        }
    );
    println!("失败跳过清单 {} 项", Failures::load(p)?.count());
    let current = storage::read_optional(&p.base_dir.join("current-task.json"))?;
    let last = storage::read_optional(&p.base_dir.join("last-task.json"))?;
    if let Some(json) = current.as_deref().or(last.as_deref()) {
        let v: Value = serde_json::from_str(json).context("状态文件格式不正确")?;
        let label = if current.is_none() {
            "最近任务"
        } else if active {
            "当前任务"
        } else {
            "上次未正常退出，保留的记录"
        };
        println!(
            "{label} {} | {} | {}",
            field(&v, "updatedAt"),
            field(&v, "status"),
            field(&v, "step")
        );
        if active {
            println!("主进程 PID {}", v["mainPid"]);
        }
        if let Some(tasks) = v["active"].as_object().filter(|m| !m.is_empty()) {
            for (n, a) in tasks {
                println!(
                    "[{n}] {} {} | {} | {} | PID {} | {}",
                    field(a, "step"),
                    field(a, "progress"),
                    field(a, "videoPath"),
                    field(a, "jobDir"),
                    a["processId"],
                    field(a, "startedAt")
                );
            }
        } else if !field(&v, "videoPath").is_empty() {
            println!("{} | {}", field(&v, "videoPath"), field(&v, "jobDir"));
        }
        println!("运行日志 {}", field(&v, "logFile"));
    }
    for dir in recent(&p.work_root, true) {
        let count = fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| {
                e.path()
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("srt"))
            })
            .count();
        println!(
            "工作目录 {} | {count} 个任务级 SRT | {}",
            dir.display(),
            crate::resume::summary(&dir)
        );
    }
    for file in recent(&p.base_dir.join("logs"), false) {
        println!("近期日志 {}", file.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_prune_owned_logs() {
        assert!(generated_log("logs", "run-20261226-132030-001-121.log"));
        assert!(generated_log(
            "process-logs",
            "asr-20261226-132030-001-121-1-stdout.log"
        ));
        for name in [
            "run-20261226-132030.log",
            "run-20261226-132030-001-121-backup.log",
            "translate-eacde1fda21f85c1-stderr.log",
            "run-20261226-132030-001-121-3-stderr.log",
            "run-20261226-132030-001-121.txt",
        ] {
            assert!(!generated_log("logs", name) && !generated_log("process-logs", name));
        }
    }
}
