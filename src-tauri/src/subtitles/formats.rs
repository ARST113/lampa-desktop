use regex::Regex;
use serde::Serialize;
use std::borrow::Cow;
use std::sync::OnceLock;

const MAX_CUES: usize = 20_000;
const MAX_TEXT_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SubtitleKind {
    Srt,
    Vtt,
    Ass,
    Ssa,
}

impl SubtitleKind {
    pub fn codec(self) -> &'static str {
        match self {
            Self::Srt => "subrip",
            Self::Vtt => "webvtt",
            Self::Ass => "ass",
            Self::Ssa => "ssa",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Srt => "Субтитры SRT",
            Self::Vtt => "Субтитры WebVTT",
            Self::Ass => "Субтитры ASS",
            Self::Ssa => "Субтитры SSA",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TimedCue {
    pub start: f64,
    pub end: f64,
    pub text: String,
}

fn timing_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^\s*((?:\d+:)?\d{2}:\d{2}[.,]\d{1,3})\s*-->\s*((?:\d+:)?\d{2}:\d{2}[.,]\d{1,3})(?:\s+.*)?$",
        )
        .expect("valid subtitle timing regex")
    })
}

fn ass_time_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(\d+):(\d{2}):(\d{2})[.,](\d{1,2})$").expect("valid ASS timestamp regex")
    })
}

fn timestamp(value: &str) -> Option<f64> {
    let mut fields = value.split(':');
    let first = fields.next()?;
    let second = fields.next()?;
    let third = fields.next();
    if fields.next().is_some() {
        return None;
    }
    let (hours, minutes, seconds) = if let Some(seconds) = third {
        (
            first.parse::<u64>().ok()?,
            second.parse::<u64>().ok()?,
            seconds,
        )
    } else {
        (0, first.parse::<u64>().ok()?, second)
    };
    let (seconds, fraction) = seconds
        .split_once('.')
        .or_else(|| seconds.split_once(','))?;
    let seconds = seconds.parse::<u64>().ok()?;
    if minutes > 59 || seconds > 59 {
        return None;
    }
    let milliseconds = match fraction.len() {
        1 => fraction.parse::<u64>().ok()? * 100,
        2 => fraction.parse::<u64>().ok()? * 10,
        3 => fraction.parse::<u64>().ok()?,
        _ => return None,
    };
    let value = hours as f64 * 3600.0
        + minutes as f64 * 60.0
        + seconds as f64
        + milliseconds as f64 / 1000.0;
    value.is_finite().then_some(value)
}

fn cue(start: f64, end: f64, text: String) -> Option<TimedCue> {
    let text = text.trim_end_matches('\0').to_string();
    if !start.is_finite()
        || !end.is_finite()
        || start < 0.0
        || end <= start
        || end > 31_536_000.0
        || text.trim().is_empty()
        || text.len() > MAX_TEXT_BYTES
    {
        return None;
    }
    Some(TimedCue { start, end, text })
}

/// Retime already parsed cues without allowing invalid transforms to leak
/// non-finite or negative timestamps to the renderer.
pub fn retime(cues: Vec<TimedCue>, offset: f64, scale: f64) -> Vec<TimedCue> {
    if !offset.is_finite() || !scale.is_finite() || scale <= 0.0 {
        return Vec::new();
    }
    cues.into_iter()
        .filter_map(|item| {
            cue(
                item.start * scale + offset,
                item.end * scale + offset,
                item.text,
            )
        })
        .collect()
}

fn normalized(input: &str) -> String {
    input
        .trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .replace('\r', "\n")
}

/// Split on blank lines, including lines containing spaces or tabs. SRT and
/// WebVTT files in the wild do not consistently use an empty LF-only line.
fn blocks(input: &str) -> Vec<&str> {
    let mut output = Vec::new();
    let mut start = 0usize;
    let mut offset = 0usize;
    for line in input.split('\n') {
        let line_start = offset;
        offset = offset.saturating_add(line.len()).saturating_add(1);
        if line.trim().is_empty() {
            if line_start > start {
                output.push(&input[start..line_start]);
            }
            start = offset.min(input.len());
        }
    }
    if start < input.len() && !input[start..].trim().is_empty() {
        output.push(&input[start..]);
    }
    output
}

fn parse_timed_block(block: &str, offset: f64) -> Vec<TimedCue> {
    let lines: Vec<&str> = block.lines().collect();
    let timing_index = lines
        .iter()
        .position(|line| line.contains("-->"))
        .unwrap_or(usize::MAX);
    if timing_index == usize::MAX || timing_index > 1 {
        return Vec::new();
    }
    let captures = match timing_regex().captures(lines[timing_index]) {
        Some(value) => value,
        None => return Vec::new(),
    };
    let start = match timestamp(&captures[1]) {
        Some(value) => value + offset,
        None => return Vec::new(),
    };
    let end = match timestamp(&captures[2]) {
        Some(value) => value + offset,
        None => return Vec::new(),
    };
    let text = lines[timing_index + 1..].join("\n");
    cue(start, end, text).into_iter().collect()
}

pub fn parse_srt(input: &str) -> Vec<TimedCue> {
    let normalized = normalized(input);
    blocks(&normalized)
        .into_iter()
        .flat_map(|block| parse_timed_block(block, 0.0))
        .take(MAX_CUES)
        .collect()
}

pub fn parse_vtt(input: &str) -> Vec<TimedCue> {
    parse_vtt_offset(input, 0.0)
}

pub fn parse_vtt_offset(input: &str, offset: f64) -> Vec<TimedCue> {
    if !offset.is_finite() {
        return Vec::new();
    }
    let normalized = normalized(input);
    let cues: Vec<TimedCue> = blocks(&normalized)
        .into_iter()
        .filter_map(|raw_block| {
            let block = raw_block.trim();
            let first = block.lines().next()?.trim_start();
            if block.is_empty()
                || first.starts_with("WEBVTT")
                || first == "NOTE"
                || first.starts_with("NOTE ")
                || first.starts_with("NOTE\t")
                || first == "STYLE"
                || first == "REGION"
            {
                return None;
            }
            parse_timed_block(raw_block, 0.0).into_iter().next()
        })
        .take(MAX_CUES)
        .collect();
    retime(cues, offset, 1.0)
}

fn ass_timestamp(value: &str) -> Option<f64> {
    let captures = ass_time_regex().captures(value.trim())?;
    let hours = captures[1].parse::<u64>().ok()?;
    let minutes = captures[2].parse::<u64>().ok()?;
    let seconds = captures[3].parse::<u64>().ok()?;
    let fraction = captures[4].parse::<u64>().ok()?;
    if minutes > 59 || seconds > 59 {
        return None;
    }
    let centiseconds = match captures[4].len() {
        1 => fraction * 10,
        2 => fraction,
        _ => return None,
    };
    let value = hours as f64 * 3600.0
        + minutes as f64 * 60.0
        + seconds as f64
        + centiseconds as f64 / 100.0;
    value.is_finite().then_some(value)
}

fn split_ass_fields(value: &str, expected: usize) -> Vec<String> {
    if expected == 0 {
        return Vec::new();
    }
    let mut fields = Vec::with_capacity(expected);
    let mut start = 0usize;
    let mut quoted = false;
    let mut escaped = false;
    for (index, character) in value.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if character == '\\' {
            escaped = true;
            continue;
        }
        if character == '"' {
            quoted = !quoted;
            continue;
        }
        if character == ',' && !quoted && fields.len() + 1 < expected {
            fields.push(value[start..index].trim().to_string());
            start = index + character.len_utf8();
        }
    }
    fields.push(value[start..].trim().to_string());
    fields
}

fn ass_plain(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut drawing = false;
    let mut characters = input.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '{' => {
                let mut override_block = String::new();
                let mut depth = 1usize;
                while let Some(next) = characters.next() {
                    if next == '{' {
                        depth += 1;
                    } else if next == '}' {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    override_block.push(next);
                }
                if let Some(mode) = override_block.split("\\p").nth(1) {
                    let digits: String = mode.chars().take_while(char::is_ascii_digit).collect();
                    if !digits.is_empty() {
                        drawing = digits.parse::<u32>().unwrap_or(0) != 0;
                    }
                }
            }
            '\\' => match characters.next() {
                Some('N' | 'n') if !drawing => output.push('\n'),
                Some('h') if !drawing => output.push('\u{00a0}'),
                Some('\\') if !drawing => output.push('\\'),
                Some(_) | None => {}
            },
            _ if !drawing => output.push(character),
            _ => {}
        }
    }
    output
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

pub fn parse_ass(input: &str) -> Vec<TimedCue> {
    let normalized = normalized(input);
    let mut in_events = false;
    let mut format: Option<Vec<String>> = None;
    let mut cues = Vec::new();
    for raw_line in normalized.lines() {
        let line = raw_line.trim();
        if line.starts_with('[') {
            in_events = line.eq_ignore_ascii_case("[Events]");
            continue;
        }
        if !in_events {
            continue;
        }
        if let Some(names) = line
            .get(..7)
            .filter(|prefix| prefix.eq_ignore_ascii_case("Format:"))
            .and_then(|_| line.get(7..))
        {
            format = Some(
                names
                    .split(',')
                    .map(|name| name.trim().to_ascii_lowercase())
                    .collect(),
            );
            continue;
        }
        let Some(dialogue) = line
            .get(..9)
            .filter(|prefix| prefix.eq_ignore_ascii_case("Dialogue:"))
            .and_then(|_| line.get(9..))
        else {
            continue;
        };
        let default: Vec<String> = [
            "layer", "start", "end", "style", "name", "marginl", "marginr", "marginv", "effect",
            "text",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        let names = format.as_ref().unwrap_or(&default);
        if names.len() < 3 {
            continue;
        }
        let fields = split_ass_fields(dialogue, names.len());
        let field = |name: &str| {
            names
                .iter()
                .position(|candidate| candidate == name)
                .and_then(|index| fields.get(index))
        };
        let (Some(start), Some(end), Some(text)) = (field("start"), field("end"), field("text"))
        else {
            continue;
        };
        let (Some(start), Some(end)) = (ass_timestamp(start), ass_timestamp(end)) else {
            continue;
        };
        // SSA's legacy Marked=0 means the line is unmarked in the editor.
        // It is not a hidden/disabled flag; normal SSA dialogue uses 0.
        if let Some(value) = cue(start, end, ass_plain(text)) {
            cues.push(value);
            if cues.len() == MAX_CUES {
                break;
            }
        }
    }
    cues
}

fn decode_subtitle_text(bytes: &[u8]) -> Result<Cow<'_, str>, String> {
    if bytes.starts_with(&[0xff, 0xfe]) || bytes.starts_with(&[0xfe, 0xff]) {
        let little_endian = bytes[0] == 0xff;
        let body = &bytes[2..];
        if body.len() % 2 != 0 {
            return Err("Некорректная кодировка UTF-16 субтитров.".to_string());
        }
        let units = body
            .chunks_exact(2)
            .map(|pair| {
                if little_endian {
                    u16::from_le_bytes([pair[0], pair[1]])
                } else {
                    u16::from_be_bytes([pair[0], pair[1]])
                }
            })
            .collect::<Vec<_>>();
        String::from_utf16(&units)
            .map(Cow::Owned)
            .map_err(|_| "Некорректная кодировка UTF-16 субтитров.".to_string())
    } else {
        std::str::from_utf8(bytes)
            .map(Cow::Borrowed)
            .map_err(|_| "Субтитры должны быть в кодировке UTF-8 или UTF-16 с BOM.".to_string())
    }
}

pub fn parse_document(bytes: &[u8], hint: &str) -> Result<(SubtitleKind, Vec<TimedCue>), String> {
    if bytes.len() > MAX_TEXT_BYTES {
        return Err("Слишком большой объём субтитров.".to_string());
    }
    let text = decode_subtitle_text(bytes)?;
    if text.len() > MAX_TEXT_BYTES {
        return Err("Слишком большой объём субтитров.".to_string());
    }
    let extension = hint
        .rsplit_once('.')
        .map(|(_, value)| value.to_ascii_lowercase())
        .unwrap_or_default();
    let upper = text.trim_start_matches('\u{feff}');
    let kind = if upper.starts_with("[Script Info]")
        || upper.starts_with("[V4+ Styles]")
        || upper.starts_with("[V4 Styles]")
        || upper.starts_with("[Events]")
    {
        if extension == "ssa" || upper.starts_with("[V4 Styles]") {
            SubtitleKind::Ssa
        } else {
            SubtitleKind::Ass
        }
    } else if upper.starts_with("WEBVTT") || extension == "vtt" {
        SubtitleKind::Vtt
    } else if extension == "ass" {
        SubtitleKind::Ass
    } else if extension == "ssa" {
        SubtitleKind::Ssa
    } else if extension == "srt" || upper.contains("-->") {
        SubtitleKind::Srt
    } else {
        return Err("Не удалось определить формат субтитров.".to_string());
    };
    let cues = match kind {
        SubtitleKind::Srt => parse_srt(&text),
        SubtitleKind::Vtt => parse_vtt(&text),
        SubtitleKind::Ass | SubtitleKind::Ssa => parse_ass(&text),
    };
    Ok((kind, cues))
}

pub struct VttParser {
    buffer: String,
    offset: f64,
    cue_count: usize,
    discarding: bool,
}

impl VttParser {
    pub fn new(offset: f64) -> Self {
        Self {
            buffer: String::new(),
            offset,
            cue_count: 0,
            discarding: false,
        }
    }

    pub fn push(&mut self, text: &str) -> Vec<TimedCue> {
        if text.len() > MAX_TEXT_BYTES {
            self.buffer.clear();
            self.discarding = true;
            return Vec::new();
        }
        // FFmpeg uses LF, but removing CR also handles a CRLF pair split
        // across two stdout chunks without creating a spurious blank line.
        self.buffer.push_str(&text.replace('\r', ""));
        let mut cues = Vec::new();
        if self.discarding {
            let Some(index) = self.buffer.find("\n\n") else {
                // Retain one LF so a delimiter split across chunks is detected.
                let keep = usize::from(self.buffer.ends_with('\n'));
                let drain = self.buffer.len().saturating_sub(keep);
                self.buffer.drain(..drain);
                return cues;
            };
            self.buffer.drain(..=index + 1);
            self.discarding = false;
        }
        while let Some(index) = self.buffer.find("\n\n") {
            let block = self.buffer[..index].to_string();
            self.buffer.drain(..=index + 1);
            if self.cue_count < MAX_CUES {
                let parsed = parse_timed_block(block.trim(), self.offset);
                self.cue_count = self.cue_count.saturating_add(parsed.len());
                cues.extend(parsed);
            }
        }
        if self.buffer.len() > MAX_TEXT_BYTES {
            self.buffer.clear();
            self.discarding = true;
        }
        cues
    }

    pub fn finish(&mut self) -> Vec<TimedCue> {
        if self.discarding {
            self.buffer.clear();
            return Vec::new();
        }
        let mut cues = self.push("\n\n");
        if !self.buffer.trim().is_empty() && self.cue_count < MAX_CUES {
            let parsed = parse_timed_block(self.buffer.trim(), self.offset);
            self.cue_count = self.cue_count.saturating_add(parsed.len());
            cues.extend(parsed);
        }
        self.buffer.clear();
        cues
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn srt_parses_crlf_identifiers_and_final_unterminated_cue() {
        let cues = parse_srt(
            "1\r\n00:00:01,250 --> 00:00:03,500\r\nПервая\r\nстрока\r\n\r\n2\r\n01:02:03,5 --> 01:02:05,000\r\nFinal",
        );
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].start, 1.25);
        assert_eq!(cues[0].end, 3.5);
        assert_eq!(cues[0].text, "Первая\nстрока");
        assert_eq!(cues[1].start, 3723.5);
        assert_eq!(cues[1].end, 3725.0);
    }

    #[test]
    fn vtt_parses_hours_identifiers_settings_and_rejects_bad_intervals() {
        let cues = parse_vtt(
            "WEBVTT\n\nNOTE comment\n\n00:10.000 --> 00:01.000\nBad\n\nmy-cue\n01:02:03.500 --> 01:02:05.000 align:start\nHello\n world",
        );
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].start, 3723.5);
        assert_eq!(cues[0].end, 3725.0);
        assert_eq!(cues[0].text, "Hello\n world");
    }

    #[test]
    fn streaming_vtt_applies_seek_offset_only_to_complete_blocks() {
        let mut parser = VttParser::new(120.0);
        assert!(parser
            .push("WEBVTT\n\n00:02.000 --> 00:05.000\nПри")
            .is_empty());
        assert_eq!(
            parser.push("вет\nмир\n\n"),
            vec![TimedCue {
                start: 122.0,
                end: 125.0,
                text: "Привет\nмир".to_string(),
            }]
        );
    }

    #[test]
    fn ass_and_ssa_convert_dialogue_and_strip_override_drawing() {
        let input = "[Script Info]\nTitle: test\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Marked, Text\nDialogue: 0,0:00:01.00,0:00:03.50,Default,,0,0,0,,1,{\\an8}Hello\\N{\\p1}drawing{\\p0}world\nDialogue: 0,0:00:04.00,0:00:05.00,Default,,0,0,0,,0,Skip\n";
        let cues = parse_ass(input);
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].start, 1.0);
        assert_eq!(cues[0].end, 3.5);
        assert_eq!(cues[0].text, "Hello\nworld");
        assert_eq!(cues[1].start, 4.0);
        assert_eq!(cues[1].text, "Skip");
    }

    #[test]
    fn ssa_marked_zero_dialogue_is_visible() {
        let input = "[Script Info]\nScriptType: v4.00\n[V4 Styles]\n[Events]\nFormat: Marked, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: Marked=0,0:00:01.00,0:00:03.00,Default,,0000,0000,0000,,Visible line\n";
        let (kind, cues) = parse_document(input.as_bytes(), "legacy.ssa").unwrap();
        assert_eq!(kind, SubtitleKind::Ssa);
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].text, "Visible line");
    }

    #[test]
    fn utf16_bom_subtitles_decode_in_both_byte_orders_and_reject_truncated_data() {
        let input = "1\n00:00:01,000 --> 00:00:02,500\nРусский текст\n";
        for little_endian in [true, false] {
            let mut encoded = if little_endian {
                vec![0xff, 0xfe]
            } else {
                vec![0xfe, 0xff]
            };
            for word in input.encode_utf16() {
                encoded.extend(if little_endian {
                    word.to_le_bytes()
                } else {
                    word.to_be_bytes()
                });
            }
            let (kind, cues) = parse_document(&encoded, "subtitles.srt").unwrap();
            assert_eq!(kind, SubtitleKind::Srt);
            assert_eq!(cues.len(), 1);
            assert_eq!(cues[0].text, "Русский текст");
        }
        assert!(parse_document(&[0xff, 0xfe, 0x31], "bad.srt").is_err());
        assert!(parse_document(&[0xff, 0xfe, 0x00, 0xd8], "bad.srt").is_err());
    }

    #[test]
    fn blank_lines_with_whitespace_split_cues_without_trimming_text() {
        let cues = parse_srt(
            "1\n00:00:01,000 --> 00:00:02,000\n  indented  \n \t \n2\n00:00:03,000 --> 00:00:04,000\nsecond",
        );
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].text, "  indented  ");
        assert_eq!(cues[1].text, "second");
    }

    #[test]
    fn retiming_supports_negative_offsets_and_positive_scale_only() {
        let cues = parse_srt(
            "1\n00:00:01,000 --> 00:00:03,000\none\n\n2\n00:00:04,000 --> 00:00:05,000\ntwo",
        );
        let adjusted = retime(cues.clone(), -2.0, 2.0);
        assert_eq!(adjusted[0].start, 0.0);
        assert_eq!(adjusted[0].end, 4.0);
        assert_eq!(adjusted[1].start, 6.0);
        assert!(retime(cues.clone(), f64::NAN, 1.0).is_empty());
        assert!(retime(cues.clone(), 0.0, 0.0).is_empty());
        assert!(retime(cues, 0.0, f64::INFINITY).is_empty());
        let shifted = parse_vtt_offset(
            "WEBVTT\n\n00:01.000 --> 00:02.000\nearly\n\n00:03.000 --> 00:04.000\nlate",
            -2.0,
        );
        assert_eq!(shifted.len(), 1);
        assert_eq!(shifted[0].text, "late");
    }

    #[test]
    fn ass_escapes_markup_and_document_detects_legacy_ssa() {
        let input = "\u{feff}[V4 Styles]\n[Events]\nformat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\ndialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,A & <B>, comma\n";
        let (kind, cues) = parse_document(input.as_bytes(), "subtitle").unwrap();
        assert_eq!(kind, SubtitleKind::Ssa);
        assert_eq!(cues[0].text, "A &amp; &lt;B&gt;, comma");
        assert!(parse_document(b"\xff\xfeWEBVT", "subtitle.vtt").is_err());
    }

    #[test]
    fn streaming_parser_enforces_a_lifetime_cue_limit() {
        let mut parser = VttParser::new(0.0);
        let mut input = String::from("WEBVTT\n\n");
        for index in 0..MAX_CUES + 5 {
            input.push_str(&format!("{index}\n00:00:01.000 --> 00:00:02.000\nx\n\n"));
        }
        let first = parser.push(&input);
        let second = parser.finish();
        assert_eq!(first.len() + second.len(), MAX_CUES);
    }
}
