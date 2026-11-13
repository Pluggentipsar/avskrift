//! Whole-word matching of a term list against text, tagged with a chosen category.
//! Used both for the user's custom dictionary (Egen) and for built-in gazetteers (e.g. Diagnos).

use std::borrow::Cow;
use std::cmp::Reverse;

use aho_corasick::AhoCorasick;

use super::{char_after_is_alnum, char_before_is_alnum, Category, Source, Span};

pub struct Dictionary {
    ac: Option<AhoCorasick>,
    category: Category,
    case_insensitive: bool,
}

/// Lowercase `text` without moving any byte offset: a letter is only folded when its lowercase
/// form takes up as many bytes ("Å" -> "å"), so a position in the folded text is the same position
/// in the original. (aho-corasick's own case-insensitivity covers a-z only, which made the list
/// word "ångest" miss "Ångest" at the start of a sentence.)
fn fold(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        let mut lower = c.to_lowercase();
        match (lower.next(), lower.next()) {
            (Some(l), None) if l.len_utf8() == c.len_utf8() => out.push(l),
            _ => out.push(c),
        }
    }
    out
}

impl Dictionary {
    pub fn new(terms: &[String], category: Category, case_insensitive: bool) -> Self {
        let clean: Vec<String> = terms
            .iter()
            .map(|t| t.trim())
            .filter(|t| !t.is_empty())
            .map(|t| if case_insensitive { fold(t) } else { t.to_string() })
            .collect();
        // The default match kind (standard) is what lets `detect` ask for every match.
        let ac = if clean.is_empty() { None } else { AhoCorasick::new(&clean).ok() };
        Dictionary { ac, category, case_insensitive }
    }

    pub fn detect(&self, text: &str) -> Vec<Span> {
        let Some(ac) = &self.ac else {
            return Vec::new();
        };
        let haystack = if self.case_insensitive { Cow::Owned(fold(text)) } else { Cow::Borrowed(text) };
        // Every occurrence of a term that is a whole word or phrase.
        let mut hits: Vec<(usize, usize)> = ac
            .find_overlapping_iter(haystack.as_ref())
            .map(|m| (m.start(), m.end()))
            .filter(|&(s, e)| !char_before_is_alnum(text, s) && !char_after_is_alnum(text, e))
            .collect();
        // At each word start the longest of them wins. Picking the longest term first and checking
        // the word boundary afterwards would lose "Anna" in "Anna Bergström" to the term "Anna Berg".
        hits.sort_unstable_by_key(|&(s, e)| (s, Reverse(e)));
        let mut out = Vec::new();
        let mut cursor = 0;
        for (s, e) in hits {
            if s >= cursor {
                out.push(Span::new(s, e, &text[s..e], self.category, Source::Dictionary, 1.0));
                cursor = e;
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(spans: &[Span]) -> Vec<&str> {
        spans.iter().map(|s| s.text.as_str()).collect()
    }

    #[test]
    fn matches_whole_words_case_insensitive() {
        let d = Dictionary::new(&["Projekt Solros".to_string(), "Avdelning 5".to_string()], Category::Egen, true);
        let hits = d.detect("Vi startade projekt solros på Avdelning 5.");
        assert_eq!(hits.len(), 2);
    }

    #[test]
    fn ignores_substring_inside_word() {
        let d = Dictionary::new(&["sol".to_string()], Category::Egen, true);
        assert!(d.detect("solros").is_empty());
    }

    #[test]
    fn case_sensitive_only_matches_exact() {
        let d = Dictionary::new(&["ADD".to_string()], Category::Diagnos, false);
        assert_eq!(d.detect("Diagnosen ADD ställdes").len(), 1);
        assert!(d.detect("vi vill add en rad").is_empty());
    }

    #[test]
    fn case_insensitive_covers_swedish_letters() {
        // "ångest" in the list must match "Ångest" at the start of a sentence.
        let d = Dictionary::new(&["ångest".to_string(), "Ätstörning".to_string()], Category::Diagnos, true);
        let text = "Ångest och ÄTSTÖRNING togs upp, även ångest.";
        let hits = d.detect(text);
        assert_eq!(texts(&hits), ["Ångest", "ÄTSTÖRNING", "ångest"]);
        assert_eq!((hits[1].start, hits[1].end), (12, 24)); // byte offsets: "Å" is two bytes
    }

    #[test]
    fn case_folding_keeps_byte_offsets() {
        // "İ" and "ẞ" change length when lowercased; they must not shift what follows.
        let d = Dictionary::new(&["ångest".to_string()], Category::Diagnos, true);
        let text = "İ ẞ Ångest";
        let hits = d.detect(text);
        assert_eq!(texts(&hits), ["Ångest"]);
        assert_eq!(hits[0].start, text.find("Ångest").unwrap());
    }

    #[test]
    fn case_sensitive_list_still_requires_exact_swedish_letters() {
        let d = Dictionary::new(&["Åhus".to_string()], Category::Plats, false);
        assert_eq!(d.detect("Familjen bor i Åhus.").len(), 1);
        assert!(d.detect("ett åhus").is_empty());
    }

    #[test]
    fn picks_longest_phrase_that_ends_at_a_word_boundary() {
        // "Anna Berg" does not end at a word boundary in "Anna Bergström", but "Anna" does.
        let d = Dictionary::new(&["Anna".to_string(), "Anna Berg".to_string()], Category::Person, false);
        assert_eq!(texts(&d.detect("Anna Bergström och Anna Berg kom.")), ["Anna", "Anna Berg"]);
    }
}
