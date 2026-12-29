use anyhow::{Context, Result, ensure};
use std::{fs, path::Path};

mod split;

pub struct Srt {
    pub bytes: Vec<u8>,
    times: Vec<(u64, u64)>,
    text: String,
}

fn timestamp(s: &str) -> Option<u64> {
    let s = s.split_whitespace().next()?;
    let (h, rest) = s.split_once(':')?;
    let (m, rest) = rest.split_once(':')?;
    let (sec, ms) = rest.split_once([',', '.'])?;
    if h.len() > 6 || m.len() != 2 || sec.len() != 2 || ms.len() != 3 {
        return None;
    }
    let [h, m, s, ms] = [h, m, sec, ms].map(|x| x.parse::<u64>().ok());
    let (h, m, s, ms) = (h?, m?, s?, ms?);
    (s < 60 && m < 60 && ms < 1000).then_some(((h * 60 + m) * 60 + s) * 1000 + ms)
}

impl Srt {
    pub fn read(path: &Path) -> Result<Self> {
        let meta = fs::symlink_metadata(path)
            .with_context(|| format!("没有收到字幕文件 {}", path.display()))?;
        ensure!(
            meta.is_file() && (1..=64 * 1024 * 1024).contains(&meta.len()),
            "无效的字幕文件 {}",
            path.display()
        );
        Self::parse(fs::read(path)?).with_context(|| format!("检查字幕 {}", path.display()))
    }

    fn parse(bytes: Vec<u8>) -> Result<Self> {
        let raw = std::str::from_utf8(&bytes)?.trim_start_matches('\u{feff}');
        ensure!(!raw.contains('\0'), "SRT 含空字符");
        let mut lines = raw.lines().map(str::trim);
        let mut times = Vec::new();
        let mut text = String::new();
        while let Some(line) = lines.find(|s| !s.is_empty()) {
            let index = times.len() + 1;
            let range = if line.bytes().all(|b| b.is_ascii_digit()) {
                lines.next().context("SRT 缺时间轴")?
            } else {
                line
            };
            let (a, b) = range
                .split_once("-->")
                .with_context(|| format!("第 {index} 条无时间轴"))?;
            let from = timestamp(a).context("起始时间无效")?;
            let to = timestamp(b).context("结束时间无效")?;
            ensure!(to > from, "第 {index} 条时间范围无效");
            times.push((from, to));
            let before = text.len();
            for line in lines.by_ref().take_while(|line| !line.is_empty()) {
                ensure!(!line.contains("-->"), "第 {index} 条缺少分隔行");
                text.extend(line.chars().filter(|ch| !ch.is_whitespace()));
            }
            ensure!(text.len() > before, "第 {index} 条无正文");
            text.push('\n');
        }
        ensure!(!times.is_empty(), "SRT 没有有效字幕");
        Ok(Self { bytes, times, text })
    }

    pub fn len(&self) -> usize {
        self.times.len()
    }

    pub fn verify_translation(
        &self,
        translated: &Self,
        target: &str,
        project: &Path,
    ) -> Result<()> {
        ensure!(
            self.len() <= translated.len(),
            "译文条数不符，原文 {} 条，译文 {} 条",
            self.len(),
            translated.len()
        );
        if self.len() < translated.len() {
            split::verify(self, translated, target, project).with_context(|| {
                format!(
                    "原文 {} 条，译文 {} 条，未能验证拆句",
                    self.len(),
                    translated.len()
                )
            })?;
        } else if let Some(i) = self
            .times
            .iter()
            .zip(&translated.times)
            .position(|(a, b)| a != b)
        {
            anyhow::bail!("译文第 {} 条时间轴与原文不符", i + 1);
        }
        self.verify_text(translated, target)
    }

    fn verify_text(&self, translated: &Self, target: &str) -> Result<()> {
        // A different choice of line breaks alone is not a translation.
        ensure!(
            !self
                .text
                .lines()
                .flat_map(str::chars)
                .eq(translated.text.lines().flat_map(str::chars)),
            "译文与原文完全相同"
        );
        ensure!(
            !["Translation>", "Original>", "<summary>", "<scene>"]
                .iter()
                .any(|marker| translated.text.contains(marker)),
            "译文中含翻译提示标记"
        );
        if target.eq_ignore_ascii_case("chinese") {
            ensure!(
                translated
                    .text
                    .chars()
                    .any(|ch| matches!(ch,'\u{3400}'..='\u{9fff}' | '\u{20000}'..='\u{2ffff}')),
                "译文未发现汉字，请检查翻译结果"
            );
        }
        Ok(())
    }

    // Keep the original export intact for project verification on a write retry.
    // Drop a trailing decoder replacement only when it came from the same ASR cue.
    pub fn clean_for_output(&self, source: &Self, target: &str) -> Result<Option<Self>> {
        if !self.text.contains('\u{fffd}') {
            return Ok(None);
        }
        let mut src = source.times.iter().zip(source.text.lines()).peekable();
        for ((_, end), line) in self.times.iter().zip(self.text.lines()) {
            let (range, text) = src.peek().context("译文超出原文时间轴")?;
            if line.contains('\u{fffd}') {
                ensure!(
                    range.1 == *end
                        && text.ends_with('\u{fffd}')
                        && line.ends_with('\u{fffd}')
                        && line.matches('\u{fffd}').count() == 1,
                    "译文含无法核对的乱码，已保留供检查"
                );
            }
            if range.1 == *end {
                src.next();
            }
        }
        let clean = Self::parse(
            std::str::from_utf8(&self.bytes)?
                .replace('\u{fffd}', "")
                .into_bytes(),
        )?;
        ensure!(clean.times == self.times, "清理乱码后字幕时间轴有变化");
        source.verify_text(&clean, target)?;
        Ok(Some(clean))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parse(s: &str) -> Result<Srt> {
        Srt::parse(s.as_bytes().to_vec())
    }
    const SAMPLE: &str = "\u{feff}1\r\n00:00:00,510 --> 00:00:02,000\r\nこんにちは。\r\n\r\n2\r\n00:01:00,000 --> 00:01:01,500\r\n今日は\r\n晴れです。\r\n";
    const ZH: &str = "1\n00:00:00,510 --> 00:00:02,000\n你好。\n\n2\n00:01:00,000 --> 00:01:01,500\n今天是晴天。\n";
    #[test]
    fn handle_bom_crlf_and_multiline() {
        let src = parse(SAMPLE).unwrap();
        assert_eq!(src.len(), 2);
        src.verify_translation(&parse(ZH).unwrap(), "chinese", Path::new(""))
            .unwrap();
    }

    #[test]
    fn remove_only_correlated_trailing_replacement() {
        let src = parse(&SAMPLE.replace("こんにちは。", "こんにちは。\u{fffd}")).unwrap();
        let good = parse(&ZH.replace("你好。", "你好。\u{fffd}")).unwrap();
        let cleaned = good.clean_for_output(&src, "chinese").unwrap().unwrap();
        assert_eq!(cleaned.bytes, ZH.as_bytes());
        assert!(cleaned.clean_for_output(&src, "chinese").unwrap().is_none());
        for bad in [
            ZH.replace("你好。", "\u{fffd}"),
            ZH.replace("你好。", "你\u{fffd}好。"),
            ZH.replace("晴天。", "晴天。\u{fffd}"),
        ] {
            assert!(
                parse(&bad)
                    .unwrap()
                    .clean_for_output(&src, "chinese")
                    .is_err()
            );
        }
    }

    #[test]
    fn reject_empty_malformed_partial_and_untranslated() {
        for raw in [
            "",
            "\u{feff}",
            "1\nbad\nhello",
            "2\n00:00:03,999 --> 00:00:01,000\n正文",
            "1\n00:00:01,101 --> 00:00:02,200\n \n",
            "1\n00:60:00,000 --> 00:61:02,000\n你好",
        ] {
            assert!(parse(raw).is_err());
        }
        let src = parse(SAMPLE).unwrap();
        for raw in [
            SAMPLE.to_string(),
            ZH.replace(",510", ",512"),
            ZH.split("\n\n").next().unwrap().to_owned(),
            ZH.replace("你好", "Translation>你好"),
            ZH.replace("你好。", "Hello")
                .replace("今天是晴天。", "Sunny"),
        ] {
            assert!(
                src.verify_translation(&parse(&raw).unwrap(), "chinese", Path::new(""))
                    .is_err()
            );
        }
    }
}
