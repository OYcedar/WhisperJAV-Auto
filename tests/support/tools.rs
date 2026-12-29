//! Test-only stand-ins for the three external commands. No network access or Python.
use serde_json::json;
use std::{env, fs, path::Path, process, thread, time::Duration};

pub const SECRET: &str = "do-not-log-this-fixture-secret";
pub const SOURCE: &str = "1\r\n00:00:00,250 --> 00:00:01,500\r\nおはよう。\r\n\r\n2\r\n00:00:01,850 --> 00:00:02,220\r\nまたね。\r\n";
pub const TARGET: &str =
    "1\n00:00:00,250 --> 00:00:01,500\n早上好。\n\n2\n00:00:01,850 --> 00:00:02,220\n再见。\n";
pub const SPLIT: &str = "1\n00:00:00,250 --> 00:00:00,809\n早上\n\n2\n00:00:00,859 --> 00:00:01,500\n好。\n\n3\n00:00:01,850 --> 00:00:02,220\n再见。\n";

pub fn split_project() -> serde_json::Value {
    let lines = |content: [&str; 3]| {
        json!([
            {"index":1, "start":0.25, "end":0.809999, "content":content[0]},
            {"index":2, "start":0.859999, "end":1.5, "content":content[1]},
            {"index":3, "start":1.85, "end":2.22, "content":content[2]}
        ])
    };
    json!({
        "settings":{"target_language":"Chinese"}, "scenecount":1,
        "scenes":[{"all_translated":true,"batchcount":1,"linecount":3,"batches":[{
            "all_translated":true, "size":3,
            "originals":lines(["おは", "よう。","またね。"]),
            "translated":lines(["早上", "好。","再见。"])
        }]}]
    })
}

pub fn serve(name: &str) {
    let args: Vec<_> = env::args().skip(1).collect();
    let root = env::var_os("WJ_TEST_ROOT").unwrap();
    let root = Path::new(&root);
    let mode = env::var("WJ_TEST_MODE").unwrap();
    let arg = |key| &args[args.iter().position(|s| s == key).unwrap() + 1];
    assert!(args.iter().all(|s| !s.contains(SECRET)));
    assert!(env::var_os("WJ_TEST_KEY").is_none());
    if name == "whisperjav-translate" {
        assert_eq!(env::var("DEEPSEEK_API_KEY").unwrap(), SECRET);
    } else {
        assert!(env::var_os("DEEPSEEK_API_KEY").is_none());
    }
    assert!(root.join("fixture.json").is_file());
    fs::write(
        root.join(format!("{name}-{}.called", process::id())),
        mode.as_bytes(),
    )
    .unwrap();
    match name {
        "ffprobe" => {
            assert_eq!(arg("-select_streams"), "s:0");
            match fs::read_to_string(arg("-i")).unwrap().as_str() {
                "embedded" => println!("3"),
                "broken" => process::exit(1),
                "timeout" => thread::sleep(Duration::from_secs(15)),
                "plain" => (),
                other => panic!("unexpected probe input {other}"),
            }
        }
        "whisperjav" => {
            assert_eq!(arg("--pass2-vad-version"), "6.2");
            assert!(args.iter().any(|x| x == "--ensemble-serial"));
            assert_eq!(arg("--fail-on"), "empty,suspect");
            assert_eq!(arg("--pass1-speech-segmenter"), "ten");
            let input = Path::new(&args[0]);
            assert!(input.starts_with(root.join("work")));
            assert!(input.is_file());
            if mode == "broken" {
                eprintln!("Invalid data found when processing input");
                process::exit(3);
            }
            if mode == "hang" {
                fs::write(root.join("started"), process::id().to_string()).unwrap();
                thread::sleep(Duration::from_secs(20));
                process::exit(13);
            }
            let folder = Path::new(arg("--output-dir"));
            let merged = folder.join("input.ja.merged.whisperjav.srt");
            fs::write(&merged, SOURCE).unwrap();
            let report = json!({"exit_status":0, "files":[{
                "state":"done","path":input,"output":merged,
                "subtitle_count": if mode=="bad-count" {3} else {2}
            }]});
            fs::write(folder.join("whisperjav_run.json"), report.to_string()).unwrap();
            println!("Transcribing-progress [80]\rTranscribing-progress [100]");
        }
        "whisperjav-translate" => {
            assert_eq!(arg("--provider"), "deepseek");
            assert_eq!(arg("--model"), "deepseek-v4-flash");
            assert_eq!(arg("--source"), "japanese");
            let src = Path::new(arg("-i"));
            assert_eq!(fs::read_to_string(src).unwrap(), SOURCE);
            fs::write(src.with_extension("subtrans"), "mock resume data").unwrap();
            // Exercise redaction and the pipe reader, including a too-long line.
            println!("echo {SECRET}");
            eprintln!("{}", "x".repeat(80_000));
            let mut out = TARGET.to_owned();
            match mode.as_str() {
                "incomplete" => eprintln!("TRANSLATION INCOMPLETE: 1 of 2"),
                "balance" => {
                    eprintln!("Insufficient Balance");
                    process::exit(1);
                }
                "drift" => out = out.replace("01,850", "01,860"),
                "split" | "split-failure" | "split-invalid" | "split-race" => {
                    let mut project = split_project();
                    match mode.as_str() {
                        "split-failure" => eprintln!("TRANSLATION INCOMPLETE: 1 of 3"),
                        "split-invalid" => project["scenes"][0]["all_translated"] = json!(false),
                        "split-race" => {
                            fs::write(root.join("videos/sample.srt"), "user file").unwrap()
                        }
                        _ => (),
                    }
                    fs::write(src.with_extension("subtrans"), project.to_string()).unwrap();
                    out = SPLIT.into();
                }
                "race" => fs::write(root.join("videos/sample.srt"), "user file").unwrap(),
                "barrier" => {
                    let file = root.join(format!("ready-{}", process::id()));
                    fs::write(&file, "ready").unwrap();
                    let count = || {
                        fs::read_dir(root)
                            .unwrap()
                            .flatten()
                            .filter(|e| e.file_name().to_string_lossy().starts_with("ready-"))
                            .count()
                    };
                    let started = std::time::Instant::now();
                    while count() < 2 && started.elapsed().as_secs() < 5 {
                        thread::sleep(Duration::from_millis(20))
                    }
                    assert_eq!(count(), 2);
                }
                _ => (),
            }
            fs::write(arg("-o"), out).unwrap();
        }
        _ => panic!("unrecognized mock"),
    }
}
