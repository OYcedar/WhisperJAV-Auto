//! Exercise the installed-style executable in a disposable tree. This test binary
//! doubles as the external tools so a normal cargo test never needs Python, a
//! model, the network, the user's config, or a second compiler invocation.
#[path = "support/tools.rs"]
mod tools;

use serde_json::{Value, json};
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::{Duration, Instant, SystemTime},
};
use tempfile::TempDir;

struct Fixture(TempDir);

impl Fixture {
    fn new() -> Self {
        let folder = tempfile::Builder::new()
            .prefix("test [字幕] & ")
            .tempdir_in(Path::new(env!("CARGO_MANIFEST_DIR")).join("target"))
            .unwrap();
        let root = folder.path();
        fs::create_dir(root.join("videos")).unwrap();
        let scripts = root.join("engine/Scripts");
        fs::create_dir_all(&scripts).unwrap();
        for tool in ["whisperjav", "whisperjav-translate", "ffprobe", "ffmpeg"] {
            let dest = scripts.join(format!("{tool}{}", env::consts::EXE_SUFFIX));
            fs::copy(env::current_exe().unwrap(), dest).unwrap();
        }
        let config = json!({
            "paths": {"videoRoots":["videos","videos"],"whisperJavInstallDir":"engine"},
            "processing":{"minAgeMinutes":0,"copyMode":"always","reserveSpaceMiB":0,
                          "maxConcurrentTranslations":2,"probeTimeoutSeconds":1},
            "deepSeek":{"apiKeyEnv":"WJ_TEST_KEY"}
        });
        fs::write(root.join("fixture.json"), config.to_string()).unwrap();
        Self(folder)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }
    fn media(&self, name: &str, content: &str) -> PathBuf {
        let video = self.path("videos").join(name);
        fs::create_dir_all(video.parent().unwrap()).unwrap();
        fs::write(&video, content).unwrap();
        video
    }
    fn run(&self, args: &[&str], mode: &str, code: i32) -> String {
        let out = Command::new(env!("CARGO_BIN_EXE_whisperjav-auto"))
            .current_dir(self.0.path())
            .args(["--config", "fixture.json"])
            .args(args)
            .env("WJ_TEST_ROOT", self.0.path())
            .env("WJ_TEST_MODE", mode)
            .env("DEEPSEEK_API_KEY", "override-unused-secret")
            .env("WJ_TEST_KEY", tools::SECRET)
            .output()
            .unwrap();
        let stdout = String::from_utf8(out.stdout).unwrap();
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(!stdout.contains(tools::SECRET) && !stderr.contains(tools::SECRET));
        assert_eq!(
            out.status.code(),
            Some(code),
            "{args:?} {mode}\n{stdout}\n{stderr}"
        );
        stdout
    }
    fn scan(&self) -> Value {
        serde_json::from_str(&self.run(&["scan", "--json", "--list"], "", 0)).unwrap()
    }
    fn calls(&self, tool: &str) -> usize {
        fs::read_dir(self.0.path())
            .unwrap()
            .flatten()
            .filter(|e| {
                let file = e.file_name();
                file.to_string_lossy()
                    .strip_suffix(".called")
                    .and_then(|f| f.rsplit_once('-'))
                    .is_some_and(|(name, _)| name == tool)
            })
            .count()
    }
    fn last(&self) -> Value {
        serde_json::from_slice(&fs::read(self.path("last-task.json")).unwrap()).unwrap()
    }
    fn idle(&self) {
        for name in [
            "current-task.json",
            "main-pid.txt",
            "videos/sample.mp4.whisperjav.lock",
        ] {
            assert!(!self.path(name).exists(), "{name}");
        }
        for dir in ["logs", "process-logs"] {
            for item in fs::read_dir(self.path(dir)).unwrap().flatten() {
                let text = fs::read_to_string(item.path()).unwrap();
                assert!(!text.contains(tools::SECRET));
            }
        }
    }
}

fn selection() {
    let f = Fixture::new();
    f.media("镜头.1.ASS", "already here");
    f.media("镜头.mp4", "skip");
    f.media("字幕-C_hi.mp4", "skip");
    f.media("clip-31Ch.avi", "skip");
    f.media("ab-Camera.flv", "ok");
    let older = f.media("sub/ab-Camera.flv", "ok");
    fs::File::options()
        .write(true)
        .open(&older)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(600))
        .unwrap();
    let newer = f.media("new.mov", "future");
    fs::File::options()
        .write(true)
        .open(&newer)
        .unwrap()
        .set_modified(SystemTime::now() + Duration::from_secs(3600))
        .unwrap();
    let failed = f.media("bad.wmv", "skip");
    fs::write(
        f.path("failed-videos.txt"),
        format!("\u{feff}legacy\t{}\tcorrupt", failed.display()),
    )
    .unwrap();
    f.media("twin.ts", "ok");
    f.media("twin.m4v", "ok");
    f.run(&["check"], "", 0);
    f.run(&["run"], "", 0);
    let scan = f.scan();
    assert_eq!(scan["videos"], 9);
    assert_eq!(scan["external"], 1);
    assert_eq!(scan["byName"], 2);
    assert_eq!(scan["tooNew"], 1);
    assert_eq!(scan["failedList"], 1);
    assert_eq!(scan["conflicts"], 1);
    assert_eq!(scan["queued"], 3);
    assert_eq!(Path::new(scan["queue"][0].as_str().unwrap()), older);
    for file in ["work", "logs", "probe-cache.json", "enabled.flag"] {
        assert!(!f.path(file).exists());
    }
}

fn mkv_cache() {
    let f = Fixture::new();
    f.media("sample.MKV", "embedded");
    let initial: Value =
        serde_json::from_str(&f.run(&["scan", "--json", "--metadata-only"], "", 0)).unwrap();
    assert_eq!(initial["pendingProbes"], 1);
    assert_eq!(f.calls("ffprobe"), 0);
    let scan = f.scan();
    assert_eq!(scan["embedded"], 1);
    assert!(!f.path("probe-cache.json").exists());
    f.run(&["start"], "", 0);
    assert_eq!(f.calls("ffprobe"), 2);
    assert_eq!(f.scan()["cacheHits"], 1);
    f.run(&["run"], "", 0);
    assert_eq!(f.calls("ffprobe"), 2);
    f.media("sample.MKV", "broken");
    f.run(&["run"], "", 1);
    assert_eq!(f.calls("whisperjav"), 0);
    f.media("sample.MKV", "timeout");
    let start = Instant::now();
    f.run(&["run"], "", 1);
    assert!(start.elapsed() < Duration::from_secs(10));
    f.media("sample.MKV", "plain");
    f.run(&["run"], "", 0);
    assert_eq!(f.calls("ffprobe"), 5);
    assert_eq!(f.last()["completed"], 1);
    assert_eq!(
        fs::read_to_string(f.path("videos/sample.srt")).unwrap(),
        tools::TARGET
    );
    assert_eq!(f.scan()["queued"], 0);
    f.idle();
}

fn bounded_probes() {
    let f = Fixture::new();
    let cfg = f.path("fixture.json");
    let mut settings: Value = serde_json::from_slice(&fs::read(&cfg).unwrap()).unwrap();
    settings["processing"]["maxFilesPerRun"] = json!(1);
    settings["processing"]["maxConcurrentProbes"] = json!(2);
    fs::write(cfg, settings.to_string()).unwrap();
    let earliest = f.media("first.mkv", "plain");
    fs::File::options()
        .write(true)
        .open(&earliest)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(600))
        .unwrap();
    for i in 0..8 {
        f.media(&format!("part{i}.mkv"), "plain");
    }
    let scan = f.scan();
    assert_eq!(scan["queued"], 1);
    assert_eq!(scan["queue"][0], json!(earliest));
    assert!((1..=2).contains(&f.calls("ffprobe")));
    assert_eq!(scan["pendingProbes"], 9 - f.calls("ffprobe"));
    let oldest = f.media("older.mp4", "local");
    fs::File::options()
        .write(true)
        .open(&oldest)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(1200))
        .unwrap();
    let scan = f.scan();
    assert_eq!(scan["queue"][0], json!(oldest));
    assert_eq!(scan["probes"], 0);
}

fn resume() {
    let f = Fixture::new();
    f.media("sample.mp4", "video");
    f.run(&["start"], "bad-count", 1);
    assert_eq!(f.calls("whisperjav-translate"), 0);
    f.run(&["run"], "incomplete", 1);
    f.run(&["run"], "drift", 1);
    f.run(&["run"], "balance", 1);
    assert!(!f.path("videos/sample.srt").exists());
    assert!(!f.path("failed-videos.txt").exists());
    assert_eq!(f.calls("whisperjav"), 2);
    f.run(&["run"], "", 0);
    assert_eq!(f.calls("whisperjav"), 2);
    assert_eq!(f.calls("whisperjav-translate"), 4);
    assert_eq!(fs::read_dir(f.path("work")).unwrap().count(), 0);
    f.run(&["run"], "", 0);
    assert_eq!(f.last()["total"], 0);
    f.idle();
}

fn split_translations() {
    let f = Fixture::new();
    f.media("sample.mp4", "video");
    f.run(&["start"], "split-failure", 1);
    let out = f.path("videos/sample.srt");
    assert!(!out.exists());
    f.run(&["run"], "split-invalid", 1);
    assert_eq!(f.calls("whisperjav-translate"), 2);
    assert!(!out.exists());
    let log = f.run(&["run"], "split", 0);
    assert!(log.contains("拆句校验通过"));
    assert_eq!(f.calls("whisperjav"), 1);
    assert_eq!(f.calls("whisperjav-translate"), 3);
    assert_eq!(fs::read_to_string(out).unwrap(), tools::SPLIT);
    assert_eq!(f.scan()["queued"], 0);
    assert_eq!(fs::read_dir(f.path("work")).unwrap().count(), 0);
    f.idle();
}

fn recover_old_split_without_api() {
    let f = Fixture::new();
    f.media("sample.mp4", "video");
    f.run(&["start"], "split-invalid", 1);
    let work = fs::read_dir(f.path("work"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    // Recreate the v2.1.0 layout, including its old quarantine filename.
    fs::rename(
        work.join("review-translation.srt"),
        work.join("incomplete.srt"),
    )
    .unwrap();
    fs::write(
        work.join("source.subtrans"),
        tools::split_project().to_string(),
    )
    .unwrap();
    let log = f.run(&["run"], "balance", 0);
    assert!(log.contains("跳过翻译"));
    assert_eq!(f.calls("whisperjav"), 1);
    assert_eq!(f.calls("whisperjav-translate"), 1);
    assert_eq!(
        fs::read_to_string(f.path("videos/sample.srt")).unwrap(),
        tools::SPLIT
    );
    f.idle();
}

fn split_write_retry() {
    let f = Fixture::new();
    f.media("sample.mp4", "video");
    let out = f.path("videos/sample.srt");
    f.run(&["start"], "split-race", 1);
    assert_eq!(fs::read_to_string(&out).unwrap(), "user file");
    assert_eq!(
        fs::read_to_string(f.path("manual-output/sample.srt")).unwrap(),
        tools::SPLIT
    );
    fs::remove_file(&out).unwrap();
    f.run(&["run"], "balance", 0);
    assert_eq!(f.calls("whisperjav-translate"), 1);
    assert_eq!(fs::read_to_string(out).unwrap(), tools::SPLIT);
    f.idle();
}

fn recover_only_idle_video_lock() {
    let f = Fixture::new();
    f.media("sample.mp4", "video");
    let lock = f.path("videos/sample.mp4.whisperjav.lock");
    fs::write(&lock, "reserved").unwrap();
    f.run(&["start"], "", 0);
    assert_eq!(f.last()["skipped"], 1);
    assert_eq!(fs::read_to_string(&lock).unwrap(), "reserved");
    fs::write(&lock, []).unwrap();
    let guard = fs::File::options()
        .read(true)
        .write(true)
        .open(&lock)
        .unwrap();
    guard.try_lock().unwrap();
    f.run(&["run"], "", 0);
    assert_eq!(f.last()["skipped"], 1);
    assert_eq!(f.calls("whisperjav"), 0);
    assert!(lock.exists());
    drop(guard);
    let log = f.run(&["run"], "", 0);
    assert!(log.contains("已独占接管"));
    assert_eq!(f.last()["completed"], 1);
    assert_eq!(f.calls("whisperjav"), 1);
    f.idle();
}

fn changed_local_copy_is_not_reused() {
    let f = Fixture::new();
    f.media("sample.mp4", "video");
    f.run(&["start"], "bad-count", 1);
    let job = fs::read_dir(f.path("work"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let marker: Value =
        serde_json::from_slice(&fs::read(job.join("video-copy.json")).unwrap()).unwrap();
    let cached = job.join(marker["file"].as_str().unwrap()).join("input.mp4");
    assert_eq!(fs::read(&cached).unwrap(), b"video");
    fs::write(&cached, b"other").unwrap();
    let log = f.run(&["run"], "", 0);
    assert!(log.contains("副本校验不符"));
    assert!(!log.contains("已复用完整本地副本"));
    assert_eq!(fs::read(&cached).unwrap(), b"other");
    assert_eq!(f.last()["completed"], 1);
    f.idle();
}

fn mismatched_job_cannot_resume() {
    let f = Fixture::new();
    f.media("sample.mp4", "video");
    f.run(&["start"], "incomplete", 1);
    let job = fs::read_dir(f.path("work"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let path = job.join("job.json");
    let mut marker: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    marker["videoPath"] = json!("unrelated.mp4");
    fs::write(&path, marker.to_string()).unwrap();
    assert!(f.run(&["run"], "", 1).contains("任务标识不符"));
    assert_eq!(f.calls("whisperjav-translate"), 1);
    assert!(!f.path("videos/sample.srt").exists());
    assert!(job.join("source.srt").exists());
    f.idle();
}

fn no_clobber() {
    let f = Fixture::new();
    f.media("sample.mp4", "video");
    f.run(&["start"], "race", 1);
    assert_eq!(f.last()["manual"], 1);
    let path = f.path("videos/sample.srt");
    assert_eq!(fs::read_to_string(&path).unwrap(), "user file");
    assert_eq!(
        fs::read_to_string(f.path("manual-output/sample.srt")).unwrap(),
        tools::TARGET
    );
    fs::remove_file(&path).unwrap();
    f.run(&["run"], "", 0);
    assert_eq!(fs::read_to_string(path).unwrap(), tools::TARGET);
    assert_eq!(f.calls("whisperjav"), 1);
    assert_eq!(f.calls("whisperjav-translate"), 1);
    f.idle();
}

fn updated_media() {
    let f = Fixture::new();
    f.media("sample.mp4", "bad");
    fs::write(
        f.path("failed-videos.txt"),
        "legacy\tC:\\other\\movie.mp4\told record",
    )
    .unwrap();
    f.run(&["start"], "broken", 1);
    assert_eq!(f.scan()["failedList"], 1);
    assert_eq!(
        fs::read_to_string(f.path("failed-videos.txt"))
            .unwrap()
            .lines()
            .count(),
        2
    );
    f.media("sample.mp4", "good file");
    f.run(&["run"], "", 0);
    assert_eq!(f.calls("whisperjav"), 2);
    assert_eq!(f.calls("whisperjav-translate"), 1);
    f.idle();
}

fn parallel_translation() {
    let f = Fixture::new();
    f.media("a/同名 & 1 [2].mp4", "a");
    f.media("b/同名 & 1 [2].mp4", "b");
    f.run(&["start"], "barrier", 0);
    assert_eq!(f.last()["completed"], 2);
    for dir in ["a", "b"] {
        assert_eq!(
            fs::read_to_string(f.path(&format!("videos/{dir}/同名 & 1 [2].srt"))).unwrap(),
            tools::TARGET
        );
    }
    f.idle();
}

fn cancellation() {
    let f = Fixture::new();
    f.media("sample.mp4", "video");
    let start = Instant::now();
    thread::scope(|scope| {
        scope.spawn(|| {
            while !f.path("started").is_file() {
                assert!(
                    start.elapsed() < Duration::from_secs(8),
                    "test ASR did not start"
                );
                thread::sleep(Duration::from_millis(25));
            }
            assert!(f.run(&["status"], "", 0).contains("正在运行"));
            assert!(f.run(&["start"], "", 0).contains("未重复启动"));
            f.run(&["stop"], "", 0);
        });
        f.run(&["start"], "hang", 130);
    });
    assert!(start.elapsed() < Duration::from_secs(12));
    assert_eq!(f.calls("whisperjav"), 1);
    assert_eq!(f.calls("whisperjav-translate"), 0);
    assert_eq!(f.last()["status"], "interrupted");
    assert!(!f.path("enabled.flag").exists());
    f.run(&["run"], "", 0);
    let resumed = f.run(&["start"], "", 0);
    assert!(resumed.contains("已复用完整本地副本"));
    assert_eq!(f.last()["completed"], 1);
    assert_eq!(fs::read_dir(f.path("work")).unwrap().count(), 0);
    f.idle();
}

fn main() {
    let exe = env::current_exe().unwrap();
    let name = exe.file_stem().unwrap().to_str().unwrap();
    if matches!(
        name,
        "whisperjav" | "whisperjav-translate" | "ffprobe" | "ffmpeg"
    ) {
        tools::serve(name);
        return;
    }
    let tests: [(&str, fn()); 14] = [
        ("bounded_probes", bounded_probes),
        ("selection", selection),
        ("mkv_cache", mkv_cache),
        ("resume", resume),
        ("split_translations", split_translations),
        (
            "recover_old_split_without_api",
            recover_old_split_without_api,
        ),
        ("split_write_retry", split_write_retry),
        ("recover_only_idle_video_lock", recover_only_idle_video_lock),
        (
            "changed_local_copy_is_not_reused",
            changed_local_copy_is_not_reused,
        ),
        ("mismatched_job_cannot_resume", mismatched_job_cannot_resume),
        ("no_clobber", no_clobber),
        ("updated_media", updated_media),
        ("parallel_translation", parallel_translation),
        ("cancellation", cancellation),
    ];
    for (name, case) in tests {
        eprintln!("testing {name}");
        case();
    }
    println!(
        "test result: ok. {} offline pipeline cases passed",
        tests.len()
    );
}
