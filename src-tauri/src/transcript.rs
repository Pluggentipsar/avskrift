//! The transcript data model and its export formats (txt, srt, vtt, json). Word/.docx export goes
//! through the reused `docio` module.
//!
//! A transcript is a list of utterances. Each utterance has a time range, the recognised text, and
//! (after diarisation) a speaker id like "TALARE_1". Speaker *labels* shown to the user are mapped
//! separately so they can be renamed without touching the model.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// One word with absolute timestamps in seconds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Word {
    pub start: f64,
    pub end: f64,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Utterance {
    /// Start time in seconds.
    pub start: f64,
    /// End time in seconds.
    pub end: f64,
    /// Speaker id, e.g. "TALARE_1". `None` when diarisation was off.
    pub speaker: Option<String>,
    /// Recognised text (trimmed).
    pub text: String,
    /// Word-level timings (empty unless requested).
    #[serde(default)]
    pub words: Vec<Word>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Transcript {
    pub utterances: Vec<Utterance>,
    /// Detected/forced language (ISO code), e.g. "sv".
    pub language: String,
    /// Whisper model id used.
    pub model: String,
    /// Whether diarisation was applied.
    pub diarized: bool,
}

impl Transcript {
    /// All utterance texts, in order — the unit of anonymisation (one "paragraph" each).
    #[allow(dead_code)] // helper kept for callers that anonymise per utterance
    pub fn segment_texts(&self) -> Vec<String> {
        self.utterances.iter().map(|u| u.text.clone()).collect()
    }

    /// Distinct speaker ids in first-appearance order.
    #[allow(dead_code)] // helper kept for speaker-aware export
    pub fn speakers(&self) -> Vec<String> {
        let mut seen = Vec::new();
        for u in &self.utterances {
            if let Some(s) = &u.speaker {
                if !seen.contains(s) {
                    seen.push(s.clone());
                }
            }
        }
        seen
    }

    /// Plain-text transcript. `texts`, when given, replaces each utterance's text in order
    /// (used to render the anonymised version while keeping speaker labels/timestamps).
    /// `labels` maps speaker id -> display name.
    pub fn to_text(&self, texts: Option<&[String]>, labels: &BTreeMap<String, String>) -> String {
        let mut out = String::new();
        let mut last_speaker: Option<&str> = None;
        for (i, u) in self.utterances.iter().enumerate() {
            let body = texts.and_then(|t| t.get(i)).map(String::as_str).unwrap_or(&u.text);
            match &u.speaker {
                Some(sp) => {
                    let name = labels.get(sp).map(String::as_str).unwrap_or(sp);
                    if last_speaker != Some(sp.as_str()) {
                        if !out.is_empty() {
                            out.push('\n');
                        }
                        out.push_str(&format!("{name}: {body}\n"));
                        last_speaker = Some(sp.as_str());
                    } else {
                        out.push_str(&format!("{body}\n"));
                    }
                }
                None => out.push_str(&format!("{body}\n")),
            }
        }
        out
    }

    /// Plain text with a `[mm:ss]` timestamp before each utterance, and a speaker prefix when the
    /// speaker changes. Used when the user wants timestamps in the text/Word export.
    pub fn to_text_timed(&self, texts: Option<&[String]>, labels: &BTreeMap<String, String>) -> String {
        self.timed_lines(texts, labels).join("\n") + "\n"
    }

    /// One "[mm:ss] Name: text" line per utterance (Name only when the speaker changes).
    fn timed_lines(&self, texts: Option<&[String]>, labels: &BTreeMap<String, String>) -> Vec<String> {
        let mut lines = Vec::with_capacity(self.utterances.len());
        let mut last_speaker: Option<&str> = None;
        for (i, u) in self.utterances.iter().enumerate() {
            let body = texts.and_then(|t| t.get(i)).map(String::as_str).unwrap_or(&u.text);
            let ts = clock(u.start);
            let name_part = match &u.speaker {
                Some(sp) if last_speaker != Some(sp.as_str()) => {
                    last_speaker = Some(sp.as_str());
                    let name = labels.get(sp).map(String::as_str).unwrap_or(sp);
                    format!("{name}: ")
                }
                _ => String::new(),
            };
            lines.push(format!("[{ts}] {name_part}{body}"));
        }
        lines
    }

    /// docx paragraphs with `[mm:ss]` timestamps (see [`to_text_timed`]).
    pub fn to_docx_paragraphs_timed(&self, texts: Option<&[String]>, labels: &BTreeMap<String, String>) -> Vec<String> {
        self.timed_lines(texts, labels)
    }

    /// SubRip (.srt) subtitles. Optional `texts` override as in [`to_text`].
    pub fn to_srt(&self, texts: Option<&[String]>, labels: &BTreeMap<String, String>) -> String {
        let mut out = String::new();
        for (i, u) in self.utterances.iter().enumerate() {
            let body = texts.and_then(|t| t.get(i)).map(String::as_str).unwrap_or(&u.text);
            let prefix = speaker_prefix(u, labels);
            out.push_str(&format!("{}\n", i + 1));
            out.push_str(&format!("{} --> {}\n", srt_time(u.start), srt_time(u.end)));
            out.push_str(&format!("{prefix}{body}\n\n"));
        }
        out
    }

    /// WebVTT (.vtt) subtitles. Optional `texts` override as in [`to_text`].
    pub fn to_vtt(&self, texts: Option<&[String]>, labels: &BTreeMap<String, String>) -> String {
        let mut out = String::from("WEBVTT\n\n");
        for (i, u) in self.utterances.iter().enumerate() {
            let body = texts.and_then(|t| t.get(i)).map(String::as_str).unwrap_or(&u.text);
            let prefix = speaker_prefix(u, labels);
            out.push_str(&format!("{} --> {}\n", vtt_time(u.start), vtt_time(u.end)));
            out.push_str(&format!("{prefix}{body}\n\n"));
        }
        out
    }

    /// WebVTT with one cue per **word** (precise karaoke-style timing). Raw text only — used when
    /// word-level timestamps were captured. Speaker, when present, prefixes the first word of a turn.
    pub fn to_vtt_words(&self, labels: &BTreeMap<String, String>) -> String {
        let mut out = String::from("WEBVTT\n\n");
        let mut last_speaker: Option<&str> = None;
        for u in &self.utterances {
            let speaker_changed = u.speaker.as_deref() != last_speaker;
            last_speaker = u.speaker.as_deref();
            for (wi, w) in u.words.iter().enumerate() {
                let prefix = if wi == 0 && speaker_changed { speaker_prefix(u, labels) } else { String::new() };
                out.push_str(&format!("{} --> {}\n", vtt_time(w.start), vtt_time(w.end)));
                out.push_str(&format!("{prefix}{}\n\n", w.text));
            }
        }
        out
    }

    /// JSON for other programs, described in docs/JSON-FORMAT.md: one entry per utterance with its
    /// times, speaker id and name, text and (unless `texts` masks the text) word times. Times are
    /// rounded to milliseconds. Fields may be added; a change to existing ones bumps `version`.
    pub fn to_json(&self, texts: Option<&[String]>, labels: &BTreeMap<String, String>) -> String {
        #[derive(Serialize)]
        struct Export<'a> {
            format: &'static str,
            version: u32,
            language: &'a str,
            model: &'a str,
            diarized: bool,
            /// True when the text is the de-identified version (and word times are left out).
            masked: bool,
            speakers: Vec<Speaker<'a>>,
            utterances: Vec<Entry<'a>>,
        }
        #[derive(Serialize)]
        struct Speaker<'a> {
            id: &'a str,
            name: &'a str,
        }
        #[derive(Serialize)]
        struct Entry<'a> {
            start: f64,
            end: f64,
            speaker: Option<&'a str>,
            name: Option<&'a str>,
            text: &'a str,
            #[serde(skip_serializing_if = "Vec::is_empty")]
            words: Vec<Word>,
        }
        let ms = |t: f64| (t * 1000.0).round() / 1000.0;
        fn display<'b>(labels: &'b BTreeMap<String, String>, id: &'b str) -> &'b str {
            labels.get(id).map_or(id, String::as_str)
        }
        let export = Export {
            format: "avskrift-transkript",
            version: 1,
            language: &self.language,
            model: &self.model,
            diarized: self.diarized,
            masked: texts.is_some(),
            speakers: self.speakers_ref().into_iter().map(|id| Speaker { id, name: display(labels, id) }).collect(),
            utterances: self
                .utterances
                .iter()
                .enumerate()
                .map(|(i, u)| Entry {
                    start: ms(u.start),
                    end: ms(u.end),
                    speaker: u.speaker.as_deref(),
                    name: u.speaker.as_deref().map(|id| display(labels, id)),
                    text: texts.and_then(|t| t.get(i)).map_or(u.text.as_str(), String::as_str),
                    words: if texts.is_some() {
                        Vec::new()
                    } else {
                        u.words
                            .iter()
                            .map(|w| Word { start: ms(w.start), end: ms(w.end), text: w.text.clone() })
                            .collect()
                    },
                })
                .collect(),
        };
        serde_json::to_string_pretty(&export).unwrap_or_default()
            + "
"
    }

    /// Distinct speaker ids in first-appearance order, borrowed.
    fn speakers_ref(&self) -> Vec<&str> {
        let mut seen: Vec<&str> = Vec::new();
        for s in self.utterances.iter().filter_map(|u| u.speaker.as_deref()) {
            if !seen.contains(&s) {
                seen.push(s);
            }
        }
        seen
    }

    /// Paragraphs for .docx export: one "Name: text" line per utterance.
    pub fn to_docx_paragraphs(&self, texts: Option<&[String]>, labels: &BTreeMap<String, String>) -> Vec<String> {
        self.utterances
            .iter()
            .enumerate()
            .map(|(i, u)| {
                let body = texts.and_then(|t| t.get(i)).map(String::as_str).unwrap_or(&u.text);
                format!("{}{}", speaker_prefix(u, labels), body)
            })
            .collect()
    }
}

fn speaker_prefix(u: &Utterance, labels: &BTreeMap<String, String>) -> String {
    match &u.speaker {
        Some(sp) => {
            let name = labels.get(sp).map(String::as_str).unwrap_or(sp);
            format!("{name}: ")
        }
        None => String::new(),
    }
}

fn srt_time(t: f64) -> String {
    let (h, m, s, ms) = hmsms(t);
    format!("{h:02}:{m:02}:{s:02},{ms:03}")
}

fn vtt_time(t: f64) -> String {
    let (h, m, s, ms) = hmsms(t);
    format!("{h:02}:{m:02}:{s:02}.{ms:03}")
}

fn hmsms(t: f64) -> (u64, u64, u64, u64) {
    let total_ms = (t.max(0.0) * 1000.0).round() as u64;
    let ms = total_ms % 1000;
    let total_s = total_ms / 1000;
    (total_s / 3600, (total_s % 3600) / 60, total_s % 60, ms)
}

/// Short `mm:ss` (or `h:mm:ss` past an hour) clock for inline text timestamps.
fn clock(t: f64) -> String {
    let s = t.max(0.0).round() as u64;
    let (h, m, sec) = (s / 3600, (s % 3600) / 60, s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{sec:02}")
    } else {
        format!("{m:02}:{sec:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Transcript {
        Transcript {
            language: "sv".into(),
            model: "kb-whisper-small".into(),
            diarized: true,
            utterances: vec![
                Utterance {
                    start: 0.0,
                    end: 2.5,
                    speaker: Some("TALARE_1".into()),
                    text: "Hej.".into(),
                    words: vec![],
                },
                Utterance {
                    start: 2.5,
                    end: 5.0,
                    speaker: Some("TALARE_2".into()),
                    text: "Hejsan.".into(),
                    words: vec![],
                },
            ],
        }
    }

    #[test]
    fn srt_has_indices_and_timestamps() {
        let srt = sample().to_srt(None, &BTreeMap::new());
        assert!(srt.contains("1\n00:00:00,000 --> 00:00:02,500"));
        assert!(srt.contains("TALARE_1: Hej."));
    }

    #[test]
    fn vtt_header_and_dotted_time() {
        let vtt = sample().to_vtt(None, &BTreeMap::new());
        assert!(vtt.starts_with("WEBVTT"));
        assert!(vtt.contains("00:00:02.500 --> 00:00:05.000"));
    }

    #[test]
    fn text_groups_consecutive_speaker() {
        let t = sample().to_text(None, &BTreeMap::new());
        assert!(t.contains("TALARE_1: Hej."));
        assert!(t.contains("TALARE_2: Hejsan."));
    }

    #[test]
    fn json_export_for_other_programs() {
        let mut t = sample();
        t.utterances[0].end = 2.5000001;
        t.utterances[0].words = vec![Word { start: 0.1234567, end: 0.5, text: "Hej.".into() }];
        let labels = BTreeMap::from([("TALARE_1".to_string(), "Kim".to_string())]);
        let v: serde_json::Value = serde_json::from_str(&t.to_json(None, &labels)).unwrap();
        assert_eq!(v["format"], "avskrift-transkript");
        assert_eq!(v["version"], 1);
        assert_eq!(v["masked"], false);
        assert_eq!(
            v["speakers"],
            serde_json::json!([{"id": "TALARE_1", "name": "Kim"}, {"id": "TALARE_2", "name": "TALARE_2"}])
        );
        let first = &v["utterances"][0];
        assert_eq!(
            (first["start"].as_f64(), first["end"].as_f64()),
            (Some(0.0), Some(2.5)),
            "times in whole milliseconds"
        );
        assert_eq!(
            (first["speaker"].as_str(), first["name"].as_str(), first["text"].as_str()),
            (Some("TALARE_1"), Some("Kim"), Some("Hej."))
        );
        assert_eq!(first["words"][0]["start"].as_f64(), Some(0.123));
        assert!(v["utterances"][1].get("words").is_none(), "no empty word lists");

        let masked = vec!["[NAMN].".to_string(), "Hejsan.".to_string()];
        let v: serde_json::Value = serde_json::from_str(&t.to_json(Some(&masked), &labels)).unwrap();
        assert_eq!(v["masked"], true);
        assert_eq!(v["utterances"][0]["text"], "[NAMN].");
        assert!(v["utterances"][0].get("words").is_none(), "word times would show the masked words");
    }

    #[test]
    fn anonymised_override_replaces_text() {
        let labels = BTreeMap::new();
        let masked = vec!["[maskerat]".to_string(), "Hejsan.".to_string()];
        let t = sample().to_text(Some(&masked), &labels);
        assert!(t.contains("[maskerat]"));
        assert!(!t.contains("Hej."));
    }
}
