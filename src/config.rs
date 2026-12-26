use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    env, fs,
    path::{Path, PathBuf},
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    pub paths: Paths,
    pub processing: Processing,
    pub deep_seek: DeepSeek,
    pub transcription: Transcription,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Paths {
    pub base_dir: PathBuf,
    pub work_root: PathBuf,
    pub manual_output_dir: PathBuf,
    pub video_roots: Vec<PathBuf>,
    pub nas_drive_prefix: String,
    pub nas_unc_prefix: String,
    pub whisper_jav_install_dir: PathBuf,
    pub model_cache_root: PathBuf,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Processing {
    pub log_retention_days: u32,
    pub max_files_per_run: usize,
    pub max_concurrent_translations: usize,
    pub min_age_minutes: u32,
    pub max_concurrent_probes: usize,
    pub probe_timeout_seconds: u32,
    pub transcription_timeout_minutes: u32,
    pub translation_timeout_minutes: u32,
    pub copy_mode: CopyMode,
    #[serde(rename = "reserveSpaceMiB")]
    pub reserve_space_mib: u32,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum CopyMode {
    Auto,
    Always,
    Never,
}

// Do not derive Debug or Serialize for credential-bearing types.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeepSeek {
    pub api_key_env: String,
    api_key: String,
    pub model: String,
    pub target_language: String,
    pub translate_tone: String,
    pub max_batch_size: usize,
}

impl DeepSeek {
    pub fn key(&self) -> Result<&str> {
        ensure!(
            !self.api_key.trim().is_empty(),
            "缺少 DeepSeek 密钥，请设置 {} 或配置 deepSeek.apiKey",
            self.api_key_env
        );
        Ok(self.api_key.trim())
    }

    pub fn redact(&self, line: &str) -> String {
        match self.key() {
            Ok(value) => line.replace(value, "[已隐藏]"),
            Err(_) => line.to_owned(),
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Transcription {
    pub offline: bool,
    pub source_language: String,
    pub subs_language: String,
    pub output_format: String,
    pub pass1_pipeline: String,
    pub pass1_sensitivity: String,
    pub pass1_scene_detector: String,
    pub pass1_speech_enhancer: String,
    pub pass1_speech_segmenter: String,
    pub pass1_model: String,
    pub pass2_pipeline: String,
    pub pass2_sensitivity: String,
    pub pass2_scene_detector: String,
    pub pass2_speech_enhancer: String,
    pub pass2_speech_segmenter: String,
    pub pass2_model: String,
    pub merge_strategy: String,
}

impl Transcription {
    pub fn subtitle_language(&self) -> &str {
        if self.subs_language == "direct-to-english" {
            "english"
        } else {
            &self.source_language
        }
    }
}

fn expand(raw: &str) -> Result<String> {
    let mut out = String::new();
    let mut rest = raw;
    while let Some((before, after)) = rest.split_once('%') {
        let Some((key, tail)) = after.split_once('%') else {
            break;
        };
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            out.push_str(before);
            out.push('%');
            rest = after;
            continue;
        }
        out.push_str(before);
        out.push_str(&env::var(key).with_context(|| format!("路径的环境变量 %{key}% 未设置"))?);
        rest = tail;
    }
    out.push_str(rest);
    Ok(out)
}

fn relative_to(base: &Path, path: &Path) -> Result<PathBuf> {
    let value = expand(&path.to_string_lossy())?;
    ensure!(!value.trim().is_empty(), "目录配置不能为空");
    Ok(std::path::absolute(base.join(value))?)
}

fn windows_key(value: &str) -> String {
    let path = value.replace('/', "\\").to_lowercase();
    let path = if let Some(unc) = path.strip_prefix(r"\\?\unc\") {
        format!(r"\\{unc}")
    } else {
        path.strip_prefix(r"\\?\").unwrap_or(&path).to_owned()
    };
    path.trim_end_matches('\\').to_owned()
}

impl Paths {
    fn resolve(&mut self, folder: &Path) -> Result<()> {
        self.base_dir = relative_to(folder, &self.base_dir)?;
        let base = &self.base_dir;
        self.work_root = relative_to(base, &self.work_root)?;
        self.manual_output_dir = relative_to(base, &self.manual_output_dir)?;
        self.whisper_jav_install_dir = relative_to(base, &self.whisper_jav_install_dir)?;
        if !self.model_cache_root.as_os_str().is_empty() {
            self.model_cache_root = relative_to(base, &self.model_cache_root)?;
        }
        for path in &mut self.video_roots {
            *path = relative_to(base, path)?;
        }
        self.nas_drive_prefix = windows_key(&self.nas_drive_prefix);
        self.nas_unc_prefix = windows_key(&self.nas_unc_prefix);
        Ok(())
    }

    // A mapped drive and its UNC name must share queue, failure and resume keys.
    pub fn key(&self, path: &Path) -> String {
        let key = windows_key(&path.to_string_lossy());
        if !self.nas_drive_prefix.is_empty()
            && !self.nas_unc_prefix.is_empty()
            && let Some(rest) = key.strip_prefix(&self.nas_drive_prefix)
            && (rest.is_empty() || rest.starts_with('\\'))
        {
            return format!("{}{rest}", self.nas_unc_prefix);
        }
        key
    }

    // A scheduled task may not have the interactive drive mapping. Do the
    // fallback check once per configured root, never for every subdirectory.
    pub fn available_root(&self, path: &Path) -> PathBuf {
        let key = self.key(path);
        if key.starts_with(r"\\") && !path.to_string_lossy().starts_with(r"\\") && !path.is_dir() {
            PathBuf::from(key)
        } else {
            path.to_path_buf()
        }
    }
}

impl Config {
    pub fn load(file: &Path) -> Result<Self> {
        let text = fs::read_to_string(file)
            .with_context(|| format!("无法读取 {}，请检查 config.json", file.display()))?;
        Self::parse(&text, file.parent().unwrap_or(Path::new(".")))
    }

    fn parse(text: &str, folder: &Path) -> Result<Self> {
        let mut user: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
            .context("config.json 不是有效的 JSON")?;
        let defaults: Value = serde_json::from_str(include_str!("../config.example.json"))?;
        ensure!(
            user["paths"]["videoRoots"].is_array(),
            "请配置 paths.videoRoots 数组"
        );
        // The distributed template is also the source of the per-field defaults.
        for (section, template) in defaults.as_object().unwrap() {
            if user[section].is_null() {
                user[section] = template.clone();
                continue;
            }
            ensure!(user[section].is_object(), "{section} 应为 JSON 对象");
            for (field, default) in template.as_object().unwrap() {
                let current = &mut user[section][field];
                if current.is_null()
                    || (section != "paths" && current.as_str().is_some_and(|s| s.trim().is_empty()))
                {
                    *current = default.clone();
                }
            }
        }
        let mut cfg: Self = serde_json::from_value(user).context("检查 config.json 的字段类型")?;
        cfg.paths.resolve(folder)?;
        let d = &mut cfg.deep_seek;
        ensure!(
            !d.api_key_env.contains(['=', '\0']),
            "deepSeek.apiKeyEnv 无效"
        );
        if d.api_key.trim().is_empty() {
            d.api_key = env::var(&d.api_key_env).unwrap_or_default();
        }
        Ok(cfg)
    }

    // Running validation separately keeps 'stop' usable when a tool or share is offline.
    pub fn validate(&self) -> Result<()> {
        let opts = &self.processing;
        ensure!(!self.paths.video_roots.is_empty(), "paths.videoRoots 为空");
        ensure!(
            (1..=32).contains(&opts.max_concurrent_translations),
            "maxConcurrentTranslations 范围 1–32"
        );
        ensure!(
            (1..=32).contains(&opts.max_concurrent_probes),
            "maxConcurrentProbes 范围 1–32"
        );
        ensure!(
            opts.probe_timeout_seconds > 0,
            "probeTimeoutSeconds 至少为 1"
        );
        ensure!(self.deep_seek.max_batch_size > 0, "maxBatchSize 至少为 1");
        if !matches!(self.transcription.output_format.as_str(), "srt" | "both") {
            bail!("翻译需要 SRT，outputFormat 应为 srt 或 both");
        }
        Ok(())
    }
}

pub fn default_config() -> Result<PathBuf> {
    let exe = env::current_exe()?;
    let bin = exe.parent().context("无法确定程序目录")?;
    let base = match bin.file_name().and_then(|s| s.to_str()) {
        Some("bin" | "internal") => bin.parent(),
        Some("release" | "debug") if bin.parent().is_some_and(|p| p.ends_with("target")) => {
            bin.parent().and_then(Path::parent)
        }
        _ => Some(bin),
    };
    Ok(base.context("找不到配置目录")?.join("config.json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_resolves_mapped_paths_and_omitted_defaults() {
        let c = Config::parse(
            concat!("\u{feff}", r#"{"paths":{"videoRoots":["v"],"nasDrivePrefix":"X:\\","nasUncPrefix":"\\\\SERVER\\Share\\"}}"#),
            Path::new("."),
        )
        .unwrap();
        c.validate().unwrap();
        assert_eq!(c.processing.min_age_minutes, 30);
        assert_eq!(c.transcription.pass2_speech_segmenter, "silero-v6.2");
        assert_eq!(
            c.paths.key(Path::new("x:/A/片.MKV")),
            r"\\server\share\a\片.mkv"
        );
        assert_eq!(
            c.paths.key(Path::new(r"\\?\UNC\SERVER\Share\A\片.mkv")),
            r"\\server\share\a\片.mkv"
        );
        assert_eq!(c.paths.key(Path::new(r"X:other")), "x:other");
        assert!(c.paths.video_roots[0].is_absolute());
    }

    #[test]
    fn reject_empty_roots_and_invalid_concurrency() {
        for text in [
            r#"{"paths":{"videoRoots":[]}}"#,
            r#"{"paths":{"videoRoots":["."]},"processing":{"maxConcurrentTranslations":0}}"#,
            r#"{"paths":{"videoRoots":["."]},"processing":{"maxConcurrentProbes":0}}"#,
        ] {
            assert!(
                Config::parse(text, Path::new("."))
                    .unwrap()
                    .validate()
                    .is_err()
            );
        }
    }
}
