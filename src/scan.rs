use crate::{
    config::{Config, Paths},
    engine,
    platform::{self, Process},
    storage,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Mutex, mpsc},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const VIDEO: &[&str] = &["mp4", "mkv", "avi", "mov", "m4v", "wmv", "flv", "ts"];
const SUB: &[&str] = &["srt", "ass", "ssa", "vtt", "sub", "idx", "sup"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stamp {
    pub size: u64,
    pub modified_ns: u64,
}
impl Stamp {
    fn from(meta: &fs::Metadata) -> Result<Self> {
        let timestamp = meta
            .modified()?
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        Ok(Self {
            size: meta.len(),
            modified_ns: timestamp.as_nanos().try_into()?,
        })
    }
}

#[derive(Debug)]
pub struct Video {
    pub path: PathBuf,
    pub key: String,
    pub stamp: Stamp,
}
impl Video {
    pub fn unchanged(&self) -> Result<()> {
        let meta = fs::symlink_metadata(&self.path)
            .with_context(|| format!("无法读取视频 {}", self.path.display()))?;
        ensure!(
            meta.is_file() && !platform::reparse(&meta) && Stamp::from(&meta)? == self.stamp,
            "视频已更改，推迟到下次扫描 {}",
            self.path.display()
        );
        Ok(())
    }
    pub fn target(&self) -> PathBuf {
        self.path.with_extension("srt")
    }
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Stats {
    pub directories: usize,
    pub videos: usize,
    pub too_new: usize,
    pub by_name: usize,
    pub external: usize,
    pub failed_list: usize,
    pub embedded: usize,
    pub probes: usize,
    pub cache_hits: usize,
    pub probe_errors: usize,
    pub pending_probes: usize,
    pub conflicts: usize,
    pub inaccessible: usize,
    pub eligible: usize,
    pub queued: usize,
    pub elapsed_ms: u128,
}

impl Stats {
    pub fn summary(&self) -> String {
        format!(
            "扫描 {} 个目录，{} 个视频，{} ms | 未到时间 {}，文件名 {}，外挂 {}，失败清单 {}，内嵌 {}，同名冲突 {} | MKV 探测 {}，命中缓存 {}，待探测 {}，探测失败 {}，访问失败 {} | 可处理 {}，本轮 {}",
            self.directories,
            self.videos,
            self.elapsed_ms,
            self.too_new,
            self.by_name,
            self.external,
            self.failed_list,
            self.embedded,
            self.conflicts,
            self.probes,
            self.cache_hits,
            self.pending_probes,
            self.probe_errors,
            self.inaccessible,
            self.eligible,
            self.queued
        )
    }
}

pub struct Scan {
    pub queue: Vec<Video>,
    pub stats: Stats,
}

#[derive(Default)]
pub struct Failures(HashMap<String, Option<Stamp>>);
impl Failures {
    pub fn load(paths: &Paths) -> Result<Self> {
        let mut entries = HashMap::new();
        if let Some(text) = storage::read_optional(&paths.base_dir.join("failed-videos.txt"))? {
            for line in text.lines() {
                let mut fields = line.split('\t');
                let Some(path) = fields.nth(1).map(str::trim).filter(|s| !s.is_empty()) else {
                    continue;
                };
                // Preserve legacy time/path/reason rows. New entries also identify the
                // failed version, so a repaired or replaced download gets another chance.
                let stamp = fields.nth(1).and_then(|v| serde_json::from_str(v).ok());
                entries.insert(paths.key(Path::new(path)), stamp);
            }
        }
        Ok(Self(entries))
    }
    pub fn count(&self) -> usize {
        self.0.len()
    }
    fn contains(&self, v: &Video) -> bool {
        self.0
            .get(&v.key)
            .is_some_and(|stamp| stamp.is_none_or(|s| s == v.stamp))
    }
    pub fn record(paths: &Paths, v: &Video, reason: &str) -> Result<()> {
        v.unchanged()?;
        let file = paths.base_dir.join("failed-videos.txt");
        let mut log = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&file)?;
        if log.metadata()?.len() > 0 {
            log.seek(SeekFrom::End(-1))?;
            let mut last = [0];
            log.read_exact(&mut last)?;
            if last != [b'\n'] {
                log.write_all(b"\n")?;
            }
        }
        let stamp = serde_json::to_string(&v.stamp)?;
        let line = format!(
            "{}\t{}\t{}\t{}\n",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
            v.path.display(),
            reason.replace(['\r', '\n', '\t'], " "),
            stamp
        );
        log.write_all(line.as_bytes())?;
        Ok(())
    }
}

fn skipped_name(stem: &str) -> bool {
    stem.match_indices("-c").any(|(i, _)| {
        stem[i + 2..]
            .chars()
            .next()
            .is_none_or(|ch| ch.is_whitespace() || "._-[]()".contains(ch))
    }) || stem
        .strip_suffix("ch")
        .and_then(|s| s.as_bytes().last())
        .is_some_and(u8::is_ascii_digit)
}

// 'a.b.zh.srt' covers both 'a.b.mp4' and 'a.mp4'. Never match a mere string prefix.
fn index_subtitle(index: &mut HashSet<String>, stem: &str) {
    index.insert(stem.to_owned());
    for (i, _) in stem.match_indices('.') {
        if i > 0 && i + 1 < stem.len() {
            index.insert(stem[..i].to_owned());
        }
    }
}

pub fn has_external(video: &Path) -> Result<bool> {
    let base = video
        .file_stem()
        .context("视频名称无效")?
        .to_string_lossy()
        .to_lowercase();
    for entry in fs::read_dir(video.parent().context("找不到视频目录")?)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_lowercase();
        if let Some((stem, ext)) = name.rsplit_once('.')
            && SUB.contains(&ext)
            && (stem == base
                || stem
                    .strip_prefix(&base)
                    .is_some_and(|tail| tail.starts_with('.') && tail.len() > 1))
            && !entry.file_type()?.is_dir()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn scan_dir(
    dir: &Path,
    paths: &Paths,
    cutoff: SystemTime,
    failures: &Failures,
    stats: &mut Stats,
    dirs: &mut Vec<PathBuf>,
    check: &Check<'_>,
) -> Result<Vec<Video>> {
    let mut videos = Vec::new();
    let mut subs = HashSet::new();
    let mut entries = fs::read_dir(dir)?;
    stats.directories += 1;
    for (i, entry) in entries.by_ref().enumerate() {
        if i % 256 == 0 {
            check()?;
        }
        let entry = entry?;
        let meta = entry.metadata()?;
        if platform::reparse(&meta) {
            continue;
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if meta.file_attributes()
                & (windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN
                    | windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_SYSTEM)
                != 0
            {
                continue;
            }
        }
        if meta.is_dir() {
            dirs.push(entry.path());
            continue;
        }
        if !meta.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_lowercase();
        let Some((stem, extension)) = name.rsplit_once('.') else {
            continue;
        };
        if SUB.contains(&extension) {
            index_subtitle(&mut subs, stem);
            continue;
        }
        if !VIDEO.contains(&extension) {
            continue;
        }
        stats.videos += 1;
        if meta.modified()? > cutoff {
            stats.too_new += 1;
            continue;
        }
        if skipped_name(stem) {
            stats.by_name += 1;
            continue;
        }
        videos.push((stem.to_owned(), entry.path(), Stamp::from(&meta)?));
    }
    // Do not enqueue from a partial directory listing: a missed subtitle could cost an API call.
    let mut candidates = Vec::new();
    for (name, path, stamp) in videos {
        if subs.contains(&name) {
            stats.external += 1;
            continue;
        }
        let v = Video {
            key: paths.key(&path),
            path,
            stamp,
        };
        if failures.contains(&v) {
            stats.failed_list += 1;
            continue;
        }
        candidates.push(v);
    }
    Ok(candidates)
}

type Check<'a> = dyn Fn() -> Result<()> + Sync + 'a;

#[derive(Serialize, Deserialize)]
struct Probe {
    stamp: Stamp,
    embedded: bool,
}

fn probe(cfg: &Config, ffprobe: &Path, v: &Video, check: &Check<'_>) -> Result<bool> {
    check()?;
    let mut cmd = engine::private_command(ffprobe, cfg);
    cmd.args([
        "-v",
        "error",
        "-select_streams",
        "s:0",
        "-show_entries",
        "stream=index",
        "-of",
        "csv=p=0",
        "-i",
    ])
    .arg(&v.path)
    .stdin(Stdio::null())
    .stderr(Stdio::null())
    .stdout(Stdio::piped());
    let mut process = Process::spawn(&mut cmd)?;
    let mut pipe = process.child.stdout.take().context("ffprobe 输出不可用")?;
    // s:0 limits successful output to one numeric index.
    let status = process.wait(
        Some(Duration::from_secs(
            cfg.processing.probe_timeout_seconds.into(),
        )),
        check,
    )?;
    ensure!(status.success(), "ffprobe {status}");
    let mut output = String::new();
    pipe.read_to_string(&mut output)?;
    let value = output.trim();
    ensure!(
        value.is_empty() || value.parse::<u32>().is_ok(),
        "ffprobe 返回了无效的字幕流索引"
    );
    Ok(!value.is_empty())
}

#[derive(Default)]
pub struct Options {
    pub write_cache: bool,
    pub metadata_only: bool,
    pub refresh: bool,
}

// Each worker asks for the next file as soon as its own probe is done.
// Once N distinct MKV targets are known to be eligible, later probes cannot
// change an oldest-first queue of length N. Always drain the earlier in-flight jobs.
fn probe_queue(
    cfg: &Config,
    pending: &[&Video],
    check: &Check<'_>,
    mut collect: impl FnMut(&Video, Result<bool>) -> Result<()>,
) -> Result<()> {
    if pending.is_empty() {
        return Ok(());
    }
    let ffprobe = engine::find_tool(&cfg.paths.whisper_jav_install_dir, "ffprobe")?;
    let limit = cfg.processing.max_files_per_run;
    let workers = cfg.processing.max_concurrent_probes.min(pending.len());
    let queue = Mutex::new((pending.iter().copied(), HashSet::new()));
    let (tx, rx) = mpsc::channel();
    thread::scope(|scope| {
        for _ in 0..workers {
            let tx = tx.clone();
            let queue = &queue;
            let ffprobe = &ffprobe;
            scope.spawn(move || {
                while check().is_ok() {
                    let next = {
                        let mut state = queue.lock().unwrap();
                        let (files, ready) = &mut *state;
                        if limit > 0 && ready.len() >= limit {
                            return;
                        }
                        files.next()
                    };
                    let Some(video) = next else { return };
                    let result = probe(cfg, ffprobe, video, check);
                    if limit > 0 && matches!(result, Ok(false)) {
                        queue.lock().unwrap().1.insert(video.key.as_str());
                    }
                    if tx.send((video, result)).is_err() {
                        return;
                    }
                }
            });
        }
        drop(tx);
        for (video, result) in rx {
            collect(video, result)?;
        }
        check()
    })
}

pub fn scan(cfg: &Config, opts: Options, check: &Check<'_>, note: &dyn Fn(String)) -> Result<Scan> {
    let started = Instant::now();
    let paths = &cfg.paths;
    let mut stats = Stats::default();
    let failures = Failures::load(paths)?;
    let cutoff = SystemTime::now()
        .checked_sub(Duration::from_secs(
            u64::from(cfg.processing.min_age_minutes) * 60,
        ))
        .context("minAgeMinutes 超出范围")?;
    let mut seen = HashSet::new();
    let mut dirs: Vec<_> = paths
        .video_roots
        .iter()
        .rev()
        .map(|root| paths.available_root(root))
        .collect();
    let mut candidates = Vec::new();
    let excluded = [
        paths.key(&paths.work_root),
        paths.key(&paths.manual_output_dir),
    ];
    let mut heartbeat = Instant::now();
    while let Some(path) = dirs.pop() {
        check()?;
        let key = paths.key(&path);
        if seen.contains(&key) || excluded.contains(&key) {
            continue;
        }
        match scan_dir(
            &path, paths, cutoff, &failures, &mut stats, &mut dirs, check,
        ) {
            Ok(videos) => {
                seen.insert(key);
                candidates.extend(videos);
            }
            Err(e) => {
                check()?;
                stats.inaccessible += 1;
                note(format!("目录读取不完整，已跳过 {} | {e:#}", path.display()));
            }
        }
        if heartbeat.elapsed() >= Duration::from_secs(10) {
            note(format!(
                "正在扫描，已读 {} 个目录，发现 {} 个视频",
                stats.directories, stats.videos
            ));
            heartbeat = Instant::now();
        }
    }
    candidates
        .sort_unstable_by(|a, b| (a.stamp.modified_ns, &a.key).cmp(&(b.stamp.modified_ns, &b.key)));
    let path = paths.base_dir.join("probe-cache.json");
    let mut cache: HashMap<String, Probe> = if opts.refresh {
        HashMap::new()
    } else {
        match storage::read_optional(&path) {
            Ok(Some(raw)) => serde_json::from_str(&raw).unwrap_or_else(|_| {
                note("探测缓存格式无效，将重新探测".into());
                HashMap::new()
            }),
            Ok(None) => HashMap::new(),
            Err(e) => {
                note(format!("无法读取探测缓存 {e:#}"));
                HashMap::new()
            }
        }
    };
    let mut changed = false;
    let mut pending = Vec::new();
    let mut blocked = HashSet::new();
    let mut in_view = HashSet::new();
    let mut confirmed = HashSet::new();
    let limit = cfg.processing.max_files_per_run;
    for v in &candidates {
        if v.key.ends_with(".mkv") {
            in_view.insert(v.key.as_str());
            if let Some(record) = cache.get(&v.key).filter(|r| r.stamp == v.stamp) {
                stats.cache_hits += 1;
                if record.embedded {
                    stats.embedded += 1;
                    blocked.insert(v.key.clone());
                    continue;
                }
            } else {
                // Until successfully probed, a file must not be sent to the translator.
                if !opts.metadata_only && (limit == 0 || confirmed.len() < limit) {
                    pending.push(v);
                }
                stats.pending_probes += 1;
                blocked.insert(v.key.clone());
                continue;
            }
        }
        if limit > 0 && confirmed.len() < limit {
            confirmed.insert(paths.key(&v.target()));
        }
    }
    probe_queue(cfg, &pending, check, |v, result| {
        stats.probes += 1;
        stats.pending_probes -= 1;
        match result {
            Ok(has_subs) => {
                if has_subs {
                    stats.embedded += 1;
                } else {
                    blocked.remove(&v.key);
                }
                cache.insert(
                    v.key.clone(),
                    Probe {
                        stamp: v.stamp,
                        embedded: has_subs,
                    },
                );
                changed = true;
            }
            Err(e) => {
                check()?;
                stats.probe_errors += 1;
                note(format!(
                    "内嵌字幕探测失败，稍后重试 {} | {e:#}",
                    v.path.display()
                ));
            }
        }
        if heartbeat.elapsed() >= Duration::from_secs(10) {
            note(format!("检查 MKV 字幕 {}/{}", stats.probes, pending.len()));
            heartbeat = Instant::now();
        }
        Ok(())
    })?;
    if opts.write_cache {
        if stats.inaccessible == 0 {
            let before = cache.len();
            cache.retain(|key, _| in_view.contains(key.as_str()));
            changed |= before != cache.len();
        }
        if changed && let Err(e) = storage::json(&path, &cache) {
            note(format!("保存探测缓存失败 {e:#}"));
        }
    }
    let mut targets = HashSet::new();
    let mut queue = Vec::new();
    for video in candidates {
        if blocked.contains(&video.key) {
            continue;
        }
        if !targets.insert(paths.key(&video.target())) {
            stats.conflicts += 1;
            note(format!(
                "同一字幕路径对应多个视频，跳过 {}",
                video.path.display()
            ));
            continue;
        }
        queue.push(video);
    }
    stats.eligible = queue.len();
    if cfg.processing.max_files_per_run > 0 {
        queue.truncate(cfg.processing.max_files_per_run);
    }
    stats.queued = queue.len();
    stats.elapsed_ms = started.elapsed().as_millis();
    Ok(Scan { queue, stats })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn markers_have_boundaries() {
        for s in [
            "foo-c",
            "abf-1-c_gg5",
            "abc-001ch",
            "test-c[wide]",
            "test-c.1",
            "a-c 中文",
        ] {
            assert!(skipped_name(s), "{s}");
        }
        for s in ["foo-camera", "a-ch", "cc", "abc-1ch.2", "foo-clip-cd"] {
            assert!(!skipped_name(s), "{s}");
        }
    }
    #[test]
    fn subtitle_index_matches_suffixed_and_dotted_names() {
        let mut set = HashSet::new();
        index_subtitle(&mut set, "a[1].part.中文");
        assert!(set.contains("a[1]") && set.contains("a[1].part"));
        assert!(!set.contains("a") && !set.contains("a[1].pa"));
    }
}
