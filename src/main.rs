mod config;
mod engine;
mod job;
mod monitor;
mod platform;
mod resume;
mod runner;
mod scan;
mod storage;
mod subtitle;

use anyhow::{Result, bail, ensure};
use clap::{Parser, Subcommand};
use config::Config;
use engine::Engine;
use monitor::Monitor;
use runner::{Control, Runner};
use std::{
    path::PathBuf,
    process::ExitCode,
    thread,
    time::{Duration, Instant},
};

#[derive(Parser)]
#[command(
    version,
    about = "WhisperJAV 中文字幕自动处理",
    subcommand_required = true
)]
struct Cli {
    /// 使用指定配置，默认读取安装目录的 config.json
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    /// 验证配置、工具、密钥是否配置及视频目录可达性，不访问翻译服务
    Check,
    /// 只读预览本轮队列，不启用任务，也不写入缓存
    Scan {
        /// 输出 JSON 统计
        #[arg(long)]
        json: bool,
        /// 同时列出入队路径
        #[arg(long)]
        list: bool,
        /// 不打开媒体，未缓存的 MKV 单独计为待探测
        #[arg(long, conflicts_with = "refresh")]
        metadata_only: bool,
        /// 忽略 MKV 探测缓存
        #[arg(long)]
        refresh: bool,
    },
    /// 开启并在本窗口执行一轮
    Start,
    /// 已开启时执行一轮，供已有的计划任务使用
    Run,
    /// 查看开关、任务与最近日志
    Status,
    /// 关闭开关，通知本轮转录和翻译退出
    Stop,
}

fn check(cfg: &Config) -> Result<()> {
    cfg.validate()?;
    let engine = Engine::discover(cfg)?;
    let paths = &cfg.paths;
    println!("WhisperJAV {} | {}", engine.version, engine.asr.display());
    println!("翻译器 {}", engine.translator.display());
    for tool in ["ffprobe", "ffmpeg"] {
        println!(
            "{tool} {}",
            engine::find_tool(&paths.whisper_jav_install_dir, tool)?.display()
        );
    }
    println!(
        "工作目录 {} | 模型缓存 {}",
        paths.work_root.display(),
        paths.model_cache_root.display()
    );
    let mut available = true;
    for root in &paths.video_roots {
        let root = paths.available_root(root);
        let ok = std::fs::read_dir(&root).is_ok();
        available &= ok;
        println!(
            "{} {}",
            if ok { "可读" } else { "无法读取" },
            root.display()
        );
    }
    cfg.deep_seek.key()?;
    println!("DeepSeek {} | 密钥已配置，未调用 API", cfg.deep_seek.model);
    ensure!(available, "部分视频目录不可用");
    println!("配置检查通过");
    Ok(())
}

fn stop(cfg: &Config) -> Result<()> {
    let base = &cfg.paths.base_dir;
    storage::remove_file(&base.join("enabled.flag"))?;
    let start = Instant::now();
    while storage::active(base)? {
        // A concurrent start can acquire the run lock just before publishing its flag.
        if base.join("enabled.flag").try_exists()? {
            storage::remove_file(&base.join("enabled.flag"))?;
        }
        if start.elapsed() > Duration::from_secs(30) {
            bail!("开关已关闭，任务仍在退出中，请查看 status");
        }
        thread::sleep(Duration::from_millis(150));
    }
    println!("自动处理已关闭，本轮任务已退出。");
    Ok(())
}

fn run(cfg: &Config, enable: bool) -> Result<ExitCode> {
    let p = &cfg.paths;
    let flag = p.base_dir.join("enabled.flag");
    if !enable && !flag.try_exists()? {
        println!("自动处理已关闭，跳过本轮。");
        return Ok(ExitCode::SUCCESS);
    }
    cfg.validate()?;
    cfg.deep_seek.key()?;
    let engine = Engine::discover(cfg)?;
    storage::ensure_directory(&p.base_dir)?;
    let Some(_lock) = storage::acquire(&p.base_dir.join("whisperjav-auto.lock"), true)? else {
        println!("已有任务运行，本次未重复启动。");
        return Ok(ExitCode::SUCCESS);
    };
    let control = Control::new(Some(flag.clone()))?;
    storage::ensure_directory(&p.work_root)?;
    let monitor = Monitor::new(&p.base_dir)?;
    if enable {
        storage::replace(&flag, b"enabled\r\n")?;
    }
    let runner = Runner {
        cfg,
        control: &control,
        monitor: &monitor,
    };
    monitor.log(format!(
        "WhisperJAV {} | 双 Pass 串行转录，最多 {} 路翻译 | {} → {} | {}",
        engine.version,
        cfg.processing.max_concurrent_translations,
        cfg.transcription.subtitle_language(),
        cfg.deep_seek.target_language,
        cfg.deep_seek.model
    ));
    monitor.log("Ctrl+C 中断本轮，运行 stop 关闭自动处理。");
    monitor::prune_logs(&monitor, cfg.processing.log_retention_days);
    let result = (|| -> Result<bool> {
        let scan = scan::scan(
            cfg,
            scan::Options {
                write_cache: true,
                ..Default::default()
            },
            &|| control.check(),
            &|s| monitor.log(s),
        )?;
        monitor.log(scan.stats.summary());
        job::process(&runner, &engine, scan.queue)?;
        Ok(scan.stats.inaccessible + scan.stats.probe_errors > 0)
    })();
    if let Err(e) = &result {
        monitor.log(format!("本轮终止 {e:#}"));
    }
    let interrupted = control.interrupted();
    let ok = monitor.finish(interrupted, result.unwrap_or(true))?;
    Ok(ExitCode::from(if interrupted {
        130
    } else if ok {
        0
    } else {
        1
    }))
}

fn execute() -> Result<ExitCode> {
    let cli = Cli::parse();
    let path = match cli.config {
        Some(file) => std::path::absolute(file)?,
        None => config::default_config()?,
    };
    let cfg = Config::load(&path)?;
    match cli.command {
        Action::Check => check(&cfg)?,
        Action::Status => monitor::status(&cfg)?,
        Action::Start => return run(&cfg, true),
        Action::Run => return run(&cfg, false),
        Action::Stop => stop(&cfg)?,
        Action::Scan {
            json,
            list,
            metadata_only,
            refresh,
        } => {
            cfg.validate()?;
            let control = Control::new(None)?;
            let result = scan::scan(
                &cfg,
                scan::Options {
                    write_cache: false,
                    metadata_only,
                    refresh,
                },
                &|| control.check(),
                &|line| eprintln!("{line}"),
            )?;
            if json {
                let mut data = serde_json::to_value(&result.stats)?;
                if list {
                    data["queue"] = serde_json::to_value(
                        result.queue.iter().map(|v| &v.path).collect::<Vec<_>>(),
                    )?;
                }
                println!("{data}");
            } else {
                println!("{}", result.stats.summary());
                if list {
                    let version =
                        engine::find_tool(&cfg.paths.whisper_jav_install_dir, "whisperjav")
                            .ok()
                            .and_then(|exe| engine::installed_version(&exe));
                    for video in &result.queue {
                        println!("{}", video.path.display());
                        if let Some(summary) = version
                            .as_deref()
                            .and_then(|v| job::preview(&cfg, v, video))
                        {
                            println!("  {summary}");
                        }
                    }
                }
            }
            if result.stats.inaccessible + result.stats.probe_errors > 0 {
                return Ok(ExitCode::FAILURE);
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    match execute() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("错误 {e:#}");
            ExitCode::FAILURE
        }
    }
}
