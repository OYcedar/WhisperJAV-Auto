//! Verify PySubtrans duration splits against both sides of its saved project.
//! Never infer a complete translation from a plausible-looking timeline alone.
use super::Srt;
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{fs, path::Path};

#[derive(Deserialize)]
struct Project {
    settings: Settings,
    scenecount: usize,
    scenes: Vec<Scene>,
}

#[derive(Deserialize)]
struct Settings {
    target_language: String,
}

#[derive(Deserialize)]
struct Scene {
    all_translated: bool,
    batchcount: usize,
    linecount: usize,
    batches: Vec<Batch>,
}

#[derive(Deserialize)]
struct Batch {
    all_translated: bool,
    size: usize,
    originals: Vec<Line>,
    translated: Vec<Line>,
}

#[derive(Deserialize)]
struct Line {
    index: usize,
    start: f64,
    end: f64,
    content: String,
}

// PySubtrans stores timedelta in seconds with microsecond resolution. Its SRT
// writer truncates fractional milliseconds, including on internal split points.
fn ms(seconds: f64) -> u64 {
    (seconds * 1_000_000.).round() as u64 / 1_000
}

fn compact(text: &str) -> impl Iterator<Item = char> + '_ {
    text.chars().filter(|c| !c.is_whitespace())
}

fn read_project(target: &str, path: &Path) -> Result<Project> {
    let meta = fs::symlink_metadata(path).context("缺少翻译项目记录")?;
    ensure!(
        meta.is_file()
            && !crate::platform::reparse(&meta)
            && (1..=128 * 1024 * 1024).contains(&meta.len()),
        "无效的翻译项目文件"
    );
    let bytes = fs::read(path)?;
    // Ignore prompts, credentials and other unrelated fields. Do not include
    // input fragments from deserialization errors in user-visible logs.
    let project: Project =
        serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes))
            .map_err(|_| anyhow::anyhow!("翻译项目记录不完整或格式不兼容"))?;
    ensure!(
        project
            .settings
            .target_language
            .eq_ignore_ascii_case(target)
            && project.scenecount == project.scenes.len(),
        "翻译项目语言或场景数不符"
    );

    for scene in &project.scenes {
        ensure!(
            scene.all_translated
                && scene.batchcount == scene.batches.len()
                && scene.linecount
                    == scene
                        .batches
                        .iter()
                        .map(|b| b.originals.len())
                        .sum::<usize>(),
            "翻译场景未完成或条数不符"
        );
        for batch in &scene.batches {
            ensure!(
                batch.all_translated
                    && batch.size > 0
                    && batch.size == batch.originals.len()
                    && batch.size == batch.translated.len(),
                "翻译批次未完成或条数不符"
            );
        }
    }
    Ok(project)
}

pub(super) fn verify(source: &Srt, output: &Srt, target: &str, path: &Path) -> Result<()> {
    let project = read_project(target, path)?;
    let mut lines = project
        .scenes
        .into_iter()
        .flat_map(|scene| scene.batches)
        .flat_map(|batch| batch.originals.into_iter().zip(batch.translated))
        .enumerate();
    let mut exports = output.times.iter().zip(output.text.lines());
    for (&(from, limit), mut remaining) in source.times.iter().zip(source.text.lines()) {
        let mut expected_start = from;
        loop {
            let (i, (original, translated)) = lines.next().context("翻译项目缺少条目")?;
            let index = i + 1;
            let (&(start, end), text) = exports.next().context("导出字幕缺少条目")?;
            ensure!(
                original.index == index
                    && translated.index == index
                    && original.start >= 0.0
                    && original.start == translated.start
                    && original.end == translated.end
                    && (ms(original.start), ms(original.end)) == (start, end)
                    && start == expected_start
                    && end <= limit,
                "第 {index} 条拆句序号或时间轴不符"
            );
            ensure!(
                compact(&translated.content).eq(text.chars()),
                "第 {index} 条译文与项目记录不符"
            );
            let piece: String = compact(&original.content).collect();
            ensure!(!piece.is_empty(), "第 {index} 条拆句原文为空");
            remaining = remaining
                .strip_prefix(&piece)
                .with_context(|| format!("第 {index} 条拆句与原文不符"))?;
            if end == limit {
                ensure!(remaining.is_empty(), "第 {index} 条拆句遗漏原文");
                break;
            }
            // The default 50 ms gap is applied only within a split cue.
            expected_start = end + 50;
        }
    }
    ensure!(
        lines.next().is_none() && exports.next().is_none(),
        "翻译项目或导出字幕含多余条目"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const ORIGINAL: &str = "1\n00:00:00,200 --> 00:00:06,000\n朝は 晴れ、\n夜は雨。\n";
    const SPLIT: &str = "1\n00:00:00,200 --> 00:00:01,001\n早上\n\n2\n00:00:01,051 --> 00:00:03,510\n天晴，\n\n3\n00:00:03,560 --> 00:00:06,000\n夜晚有雨。\n";

    fn project() -> Value {
        let batch = |i: usize, start: f64, end: f64, src: &str, zh: &str| {
            json!({
                "size":1, "all_translated":true,
                "originals":[{"index":i,"start":start,"end":end,"content":src}],
                "translated":[{"index":i,"start":start,"end":end,"content":zh}]
            })
        };
        json!({
            "settings":{"target_language":"Chinese"},"scenecount":1,
            "scenes":[{"batchcount":3, "linecount":3,"all_translated":true,
                "batches":[batch(1,0.2,1.001999,"朝は","早上"),
                           batch(2,1.051999,3.510,"晴れ、","天晴，"),
                           batch(3,3.560,6.0,"夜は雨。","夜晚有雨。")]}]
        })
    }

    fn verify_export(project: &Value, export: &str) -> Result<()> {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("source.subtrans");
        fs::write(&path, project.to_string()).unwrap();
        let source = Srt::parse(ORIGINAL.as_bytes().to_vec()).unwrap();
        let output = Srt::parse(export.as_bytes().to_vec()).unwrap();
        source.verify_translation(&output, "chinese", &path)
    }

    #[test]
    fn split_across_batches_requires_complete_matching_project() {
        verify_export(&project(), SPLIT).unwrap();
        assert!(verify_export(&Value::Null, SPLIT).is_err());
        for (pointer, replacement) in [
            ("/settings/target_language", json!("English")),
            ("/scenecount", json!(2)),
            ("/scenes/0/all_translated", json!(false)),
            ("/scenes/0/batches/0/all_translated", json!(false)),
            ("/scenes/0/batches/0/originals/0/content", json!("昼は")),
            ("/scenes/0/batches/1/translated/0/content", json!("大雨")),
            ("/scenes/0/batches/1/translated/0/index", json!(1)),
            ("/scenes/0/batches/1/translated/0/start", json!(1.051)),
            ("/scenes/0/batches/2/translated", json!([])),
            ("/scenes/0/batches/2/originals/0/content", json!("夜は雨")),
        ] {
            let mut data = project();
            *data.pointer_mut(pointer).unwrap() = replacement;
            assert!(verify_export(&data, SPLIT).is_err(), "{pointer}");
        }
        assert!(verify_export(&project(), &SPLIT.replace("天晴", "晴天")).is_err());
        assert!(
            verify_export(
                &project(),
                &format!("{SPLIT}\n4\n00:00:06,050 --> 00:00:08,999\n重复\n")
            )
            .is_err()
        );
    }

    #[test]
    fn reject_drift_even_when_export_and_project_agree() {
        for (piece, field, ms, changed, t) in [
            (0, "start", "00,200", "00,201", 0.201),
            (1, "start", "01,051", "01,050", 1.050),
            (1, "start", "01,051", "00,999", 0.999),
            (2, "end", "06,000", "05,999", 5.999),
            (2, "end", "06,000", "06,001", 6.001),
        ] {
            let mut p = project();
            for side in ["originals", "translated"] {
                p["scenes"][0]["batches"][piece][side][0][field] = json!(t);
            }
            assert!(
                verify_export(&p, &SPLIT.replace(ms, changed)).is_err(),
                "{changed}"
            );
        }
    }
}
