use crate::config::{Config, Transcription};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

pub struct Engine {
    pub asr: PathBuf,
    pub resume_python: Option<PathBuf>,
    pub translator: PathBuf,
    pub version: String,
    pub modern: bool,
}

fn program_name(name: &str) -> String {
    format!("{name}{}", env::consts::EXE_SUFFIX)
}

pub fn find_tool(root: &Path, name: &str) -> Result<PathBuf> {
    let file = program_name(name);
    for dir in [
        "Scripts",
        ".venv/Scripts",
        "Library/bin",
        "ffmpeg",
        "ffmpeg/bin",
        "",
    ] {
        let path = root
            .join(dir.replace('/', std::path::MAIN_SEPARATOR_STR))
            .join(&file);
        if path.is_file() {
            return Ok(path);
        }
    }
    // Only media utilities may come from PATH. The translator receives credentials.
    if matches!(name, "ffprobe" | "ffmpeg")
        && let Some(path) = env::var_os("PATH")
        && let Some(exe) = env::split_paths(&path)
            .filter(|p| p.is_absolute())
            .map(|p| p.join(&file))
            .find(|p| p.is_file())
    {
        return Ok(exe);
    }
    bail!("在 {} 找不到 {file}", root.display())
}

pub fn installed_version(asr: &Path) -> Option<String> {
    let prefix = asr.parent()?.parent()?;
    let version_file = prefix.join("Lib/site-packages/whisperjav/__version__.py");
    let contents = fs::read_to_string(&version_file)
        .or_else(|_| {
            if prefix.ends_with(".venv") {
                fs::read_to_string(prefix.parent().unwrap().join("whisperjav/__version__.py"))
            } else {
                fs::read_to_string(prefix.join("whisperjav/__version__.py"))
            }
        })
        .ok()?;
    let version = contents
        .lines()
        .find_map(|line| line.strip_prefix("__version__ = "))?;
    Some(version.trim().trim_matches(['"', '\'']).to_string())
}

fn modern(version: &str) -> bool {
    let mut parts = version.split('.').map(|v| v.parse::<u32>().unwrap_or(0));
    let Some(major) = parts.next() else {
        return true;
    };
    (major, parts.next().unwrap_or(0), parts.next().unwrap_or(0)) >= (1, 9, 2)
}

fn segmentation(
    cmd: &mut Command,
    number: u8,
    pipeline: &str,
    setting: &str,
    modern: bool,
) -> Result<()> {
    if setting.trim().is_empty() || setting == "default" {
        return Ok(());
    }
    if modern && pipeline == "balanced" {
        // v1.9.2 removed external segmenters from Balanced. Passing the old
        // argument now exits with code 2, even in a two-pass invocation.
        let version = match setting {
            "silero" => return Ok(()),
            "silero-v3.1" | "3.1" => "3.1",
            "silero-v4.0" | "4.0" => "4.0",
            "silero-v6.2" | "6.2" => "6.2",
            _ => bail!("第 {number} 遍 balanced 不支持 {setting}，请选择 Silero 3.1、4.0 或 6.2"),
        };
        cmd.arg(format!("--pass{number}-vad-version")).arg(version);
    } else {
        cmd.arg(format!("--pass{number}-speech-segmenter"))
            .arg(setting);
    }
    Ok(())
}

fn asr_arguments(cmd: &mut Command, t: &Transcription, modern: bool) -> Result<()> {
    cmd.args([
        "--ensemble",
        "--ensemble-serial",
        "--language",
        &t.source_language,
        "--subs-language",
        &t.subs_language,
        "--pass1-pipeline",
        &t.pass1_pipeline,
        "--pass1-sensitivity",
        &t.pass1_sensitivity,
        "--pass1-scene-detector",
        &t.pass1_scene_detector,
        "--pass1-speech-enhancer",
        &t.pass1_speech_enhancer,
        "--pass1-model",
        &t.pass1_model,
        "--pass2-pipeline",
        &t.pass2_pipeline,
        "--pass2-sensitivity",
        &t.pass2_sensitivity,
        "--pass2-scene-detector",
        &t.pass2_scene_detector,
        "--pass2-speech-enhancer",
        &t.pass2_speech_enhancer,
        "--pass2-model",
        &t.pass2_model,
        "--merge-strategy",
        &t.merge_strategy,
        "--output-format",
        &t.output_format,
    ]);
    segmentation(cmd, 1, &t.pass1_pipeline, &t.pass1_speech_segmenter, modern)?;
    segmentation(cmd, 2, &t.pass2_pipeline, &t.pass2_speech_segmenter, modern)?;
    if modern {
        cmd.args(["--fail-on", "empty,suspect"]);
        if t.offline {
            cmd.arg("--offline");
        }
    } else if t.offline {
        cmd.env("HF_HUB_OFFLINE", "1");
    }
    Ok(())
}

pub fn private_command(exe: &Path, cfg: &Config) -> Command {
    let mut cmd = Command::new(exe);
    cmd.env_remove("DEEPSEEK_API_KEY");
    if !cfg.deep_seek.api_key_env.is_empty() {
        cmd.env_remove(&cfg.deep_seek.api_key_env);
    }
    cmd
}

fn python_command(exe: &Path, cfg: &Config, cwd: &Path) -> Result<Command> {
    let mut cmd = private_command(exe, cfg);
    let install = &cfg.paths.whisper_jav_install_dir;
    let mut search = vec![exe.parent().context("找不到脚本目录")?.to_path_buf()];
    for sub in ["Library/bin", "ffmpeg", "ffmpeg/bin"] {
        let dir = install.join(sub);
        if dir.is_dir() {
            search.push(dir);
        }
    }
    if let Some(system) = env::var_os("PATH") {
        search.extend(env::split_paths(&system));
    }
    cmd.current_dir(cwd)
        .env("PATH", env::join_paths(search)?)
        .env("PYTHONIOENCODING", "utf-8")
        .env("PYTHONUTF8", "1")
        .env("PYTHONUNBUFFERED", "1")
        .env("TEMP", cwd)
        .env("TMP", cwd);
    Ok(cmd)
}

impl Engine {
    pub fn discover(cfg: &Config) -> Result<Self> {
        let root = &cfg.paths.whisper_jav_install_dir;
        let asr = find_tool(root, "whisperjav")?;
        let translator = find_tool(root, "whisperjav-translate")?;
        let version = installed_version(&asr);
        let modern = version.as_deref().is_none_or(modern);
        let dir = &cfg.paths.model_cache_root;
        ensure!(
            dir.as_os_str().is_empty() || dir.is_dir(),
            "模型缓存目录不可用 {}",
            dir.display()
        );
        asr_arguments(&mut Command::new(&asr), &cfg.transcription, modern)?;
        let version = version.unwrap_or_else(|| "未知，按新接口处理".into());
        let resume_python = crate::resume::interpreter(&asr, &version, &cfg.transcription);
        Ok(Self {
            asr,
            resume_python,
            translator,
            version,
            modern,
        })
    }

    pub fn transcribe(&self, cfg: &Config, video: &Path, out: &Path) -> Result<Command> {
        let python = &self.resume_python;
        let mut cmd = python_command(python.as_deref().unwrap_or(&self.asr), cfg, out)?;
        if python.is_some() {
            crate::resume::attach(&mut cmd, out)?;
        }
        cmd.arg(video);
        asr_arguments(&mut cmd, &cfg.transcription, self.modern)?;
        cmd.arg("--output-dir")
            .arg(out)
            .arg("--temp-dir")
            .arg(out.join("tmp"));
        cmd.env("WHISPERJAV_GUI_MARKERS", "1");
        let cache = &cfg.paths.model_cache_root;
        if !cache.as_os_str().is_empty() {
            let hf = cache.join("huggingface");
            cmd.env("XDG_CACHE_HOME", cache)
                .env("TORCH_HOME", cache.join("torch"))
                .env("HF_HOME", &hf)
                .env("HF_HUB_CACHE", hf.join("hub"))
                .env("HUGGINGFACE_HUB_CACHE", hf.join("hub"));
        }
        Ok(cmd)
    }

    pub fn translate(&self, cfg: &Config, src: &Path, out: &Path, dir: &Path) -> Result<Command> {
        let t = &cfg.deep_seek;
        let mut cmd = python_command(&self.translator, cfg, dir)?;
        cmd.env("DEEPSEEK_API_KEY", t.key()?)
            .arg("-i")
            .arg(src)
            .arg("-o")
            .arg(out)
            .args([
                "--provider",
                "deepseek",
                "--model",
                &t.model,
                "-t",
                &t.target_language,
                "--source",
                cfg.transcription.subtitle_language(),
                "--tone",
                &t.translate_tone,
                "--max-batch-size",
                &t.max_batch_size.to_string(),
            ]);
        Ok(cmd)
    }
}

#[derive(Deserialize)]
struct Manifest {
    exit_status: i32,
    files: Vec<Outcome>,
}
#[derive(Deserialize)]
struct Outcome {
    path: PathBuf,
    state: String,
    #[serde(default)]
    detail: String,
    output: Option<PathBuf>,
    subtitle_count: Option<usize>,
}

/// Only accept this run's merged output. One pass or a stale SRT is not a completed ensemble.
pub fn read_result(dir: &Path, input: &Path, modern: bool) -> Result<(PathBuf, Option<usize>)> {
    let manifest = dir.join("whisperjav_run.json");
    let (file, count) = if modern || manifest.try_exists()? {
        let report: Manifest = serde_json::from_slice(
            &fs::read(&manifest)
                .with_context(|| format!("找不到转录报告 {}", manifest.display()))?,
        )?;
        ensure!(report.files.len() == 1, "转录报告的输入数量不符");
        let data = &report.files[0];
        ensure!(
            data.state == "done" && report.exit_status == 0,
            "转录结果 {} {}",
            data.state,
            data.detail
        );
        ensure!(
            data.path.canonicalize()? == input.canonicalize()?,
            "转录报告的视频路径不符"
        );
        let path = data.output.as_ref().context("转录报告没有输出文件")?;
        (dir.join(path), data.subtitle_count)
    } else {
        let mut merged = Vec::new();
        for item in fs::read_dir(dir)? {
            let p = item?.path();
            if is_merged(&p) {
                merged.push(p);
            }
        }
        ensure!(merged.len() == 1, "未发现唯一合并字幕，保留工作目录");
        (merged.remove(0), None)
    };
    ensure!(
        is_merged(&file) && file.canonicalize()?.parent() == Some(dir.canonicalize()?.as_path()),
        "合并字幕路径无效 {}",
        file.display()
    );
    Ok((file, count))
}

fn is_merged(path: &Path) -> bool {
    path.file_name().is_some_and(|s| {
        s.to_string_lossy()
            .to_ascii_lowercase()
            .ends_with(".merged.whisperjav.srt")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_aware_vad() {
        for (version, flag, value) in [
            ("1.8.14", "--pass2-speech-segmenter", "silero-v6.2"),
            ("1.9.2", "--pass2-vad-version", "6.2"),
            ("1.10.4", "--pass2-vad-version", "6.2"),
        ] {
            let mut cmd = Command::new("asr");
            segmentation(&mut cmd, 2, "balanced", "silero-v6.2", modern(version)).unwrap();
            assert_eq!(cmd.get_args().collect::<Vec<_>>(), [flag, value]);
        }
        assert!(segmentation(&mut Command::new("asr"), 1, "balanced", "ten", true).is_err());
    }
}
