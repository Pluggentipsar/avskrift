//! Combine spans from all detectors, resolve overlaps by priority, and apply replacements.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashSet};

use serde::Serialize;

use super::model::MODEL_CATEGORIES;
use super::pseudonym::Pseudonymizer;
use super::{Category, Source, Span};

fn priority(s: &Span) -> u8 {
    match s.source {
        Source::Manual => 4, // explicit user click — always wins
        Source::Rule => 3,   // validated, structured PII
        // The lists (explicit user terms / built-in gazetteers) and the NER model weigh the same,
        // so the longest hit wins. When a list always won, the model's "Lars-Erik Bengtsson-Krok"
        // lost to the name lists' "Lars-Erik" and "Bengtsson", and "Krok" was left in the text.
        Source::Dictionary | Source::Model => 2,
        Source::Ai => 1, // LLM suggestion (yields to better-categorized hits)
    }
}

/// Who wins between a list and the model when their hits are equally long. A list for something
/// the model cannot answer with (diagnoses, medicines, the user's own terms) knows better than the
/// model, which can take "Concerta" for a name. The model in turn beats the name and place lists,
/// since it sees the context: "i Lund" is a place, "Lund" in the list a surname.
fn tie_rank(s: &Span) -> u8 {
    match s.source {
        Source::Dictionary if !MODEL_CATEGORIES.contains(&s.category) => 2,
        Source::Model => 1,
        _ => 0,
    }
}

/// The order in which spans get to claim their text: highest priority first, then the longest,
/// then by `tie_rank`, then the leftmost. Spans that are still equal keep the order they came in.
fn precedence(a: &Span, b: &Span) -> Ordering {
    priority(b)
        .cmp(&priority(a))
        .then((b.end - b.start).cmp(&(a.end - a.start)))
        .then(tie_rank(b).cmp(&tie_rank(a)))
        .then(a.start.cmp(&b.start))
}

/// Keep only enabled categories and remove overlaps, letting the spans claim their text in order
/// of `precedence`. What is left of a span that had to yield is masked too, since everything a
/// detector has pointed out should go; spaces, hyphens and other non-word characters are peeled
/// off the edges of such a remainder. Returns spans sorted by start offset.
pub fn resolve(text: &str, spans: Vec<Span>, enabled: &HashSet<Category>) -> Vec<Span> {
    let mut cand: Vec<Span> = spans.into_iter().filter(|s| s.end > s.start && enabled.contains(&s.category)).collect();
    cand.sort_by(precedence);

    let mut kept = BTreeMap::<usize, Span>::new();
    for s in cand {
        // Accepted spans are disjoint, so the ones overlapping this span are the last ones that
        // start before its end. Walk those from the right and note what they leave free; avoid
        // rescanning every earlier accepted hit in a long document.
        let mut free: Vec<(usize, usize)> = Vec::new();
        let mut right = s.end;
        for k in kept.range(..s.end).rev().map(|(_, k)| k).take_while(|k| k.end > s.start) {
            if k.end < right {
                free.push((k.end, right));
            }
            right = k.start;
        }
        if s.start < right {
            free.push((s.start, right));
        }

        if free == [(s.start, s.end)] {
            kept.insert(s.start, s);
            continue;
        }
        let non_word = |c: char| !c.is_alphanumeric();
        for (start, end) in free {
            let rest = text[start..end].trim_start_matches(non_word);
            let start = end - rest.len();
            let rest = rest.trim_end_matches(non_word);
            if !rest.is_empty() {
                kept.insert(start, Span { start, end: start + rest.len(), text: rest.to_string(), ..s.clone() });
            }
        }
    }
    kept.into_values().collect()
}

#[derive(Debug, Clone, Serialize)]
pub struct Replacement {
    pub start: usize,
    pub end: usize,
    pub original: String,
    pub replacement: String,
    pub category: Category,
}

pub struct AppliedResult {
    pub text: String,
    /// Structured record of every applied replacement. Populated by `apply`; not read yet
    /// (kept for a future "what was masked" view / audit log).
    #[allow(dead_code)]
    pub replacements: Vec<Replacement>,
}

/// Build the anonymized text by replacing each span (must be sorted, non-overlapping) with its
/// pseudonym. Numbering follows first appearance in the document.
pub fn apply(text: &str, spans: &[Span], pseudo: &mut Pseudonymizer) -> AppliedResult {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    let mut replacements = Vec::new();

    for span in spans {
        if span.start < cursor {
            continue; // defensive: skip any residual overlap
        }
        out.push_str(&text[cursor..span.start]);
        let label = span.custom.clone().unwrap_or_else(|| pseudo.label_for(span.category, &span.text));
        out.push_str(&label);
        replacements.push(Replacement {
            start: span.start,
            end: span.end,
            original: span.text.clone(),
            replacement: label,
            category: span.category,
        });
        cursor = span.end;
    }
    out.push_str(&text[cursor..]);

    AppliedResult { text: out, replacements }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexed_overlap_matches_priority_scan_for_nested_and_adjacent_spans() {
        // Words with spaces and hyphens between them, so that a remainder often has an edge to peel.
        let text = "ord-och fler ord ".repeat(600);
        let mut seed = 57usize;
        let mut spans = Vec::new();
        for i in 0..3000 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let start = seed % 10000;
            let end = start + (i % 23) + 1;
            let (source, category) = match i % 6 {
                0 => (Source::Rule, Category::Telefon),
                1 => (Source::Model, Category::Person),
                2 => (Source::Manual, Category::Egen),
                3 => (Source::Dictionary, Category::Person),
                4 => (Source::Dictionary, Category::Medicin),
                _ => (Source::Ai, Category::Ovrigt),
            };
            spans.push(Span::new(start, end, &text[start..end], category, source, 1.0));
        }
        let mut candidates = spans.clone();
        candidates.sort_by(precedence);
        // The plain way: cut each candidate against every accepted span.
        let mut expected: Vec<Span> = Vec::new();
        for s in candidates {
            let mut free = vec![(s.start, s.end)];
            for k in &expected {
                free = free
                    .into_iter()
                    .flat_map(|(a, b)| {
                        if k.end <= a || k.start >= b {
                            vec![(a, b)]
                        } else {
                            [(a, k.start), (k.end, b)].into_iter().filter(|(a, b)| a < b).collect()
                        }
                    })
                    .collect();
            }
            for (mut a, mut b) in free {
                if (a, b) != (s.start, s.end) {
                    let bytes = text.as_bytes();
                    while a < b && !bytes[a].is_ascii_alphanumeric() {
                        a += 1;
                    }
                    while a < b && !bytes[b - 1].is_ascii_alphanumeric() {
                        b -= 1;
                    }
                }
                if a < b {
                    expected.push(Span { start: a, end: b, text: text[a..b].to_string(), ..s.clone() });
                }
            }
        }
        expected.sort_by_key(|s| s.start);
        let actual = resolve(&text, spans.clone(), &enabled_all());
        let positions =
            |spans: &[Span]| spans.iter().map(|s| (s.start, s.end, s.source, s.text.clone())).collect::<Vec<_>>();
        assert_eq!(positions(&actual), positions(&expected));

        // In text order without overlap, and every letter a detector pointed out is covered.
        let mut covered = vec![false; text.len()];
        let mut end = 0;
        for s in &actual {
            assert!(s.start >= end && s.end > s.start);
            covered[s.start..s.end].fill(true);
            end = s.end;
        }
        for s in &spans {
            assert!((s.start..s.end).all(|i| covered[i] || !text.as_bytes()[i].is_ascii_alphanumeric()));
        }
    }

    fn enabled_all() -> HashSet<Category> {
        Category::ALL.into_iter().collect()
    }

    /// A span over the first occurrence of `needle` in `text`.
    fn hit(text: &str, needle: &str, category: Category, source: Source) -> Span {
        let start = text.find(needle).unwrap();
        Span::new(start, start + needle.len(), needle, category, source, 1.0)
    }

    fn shape(spans: &[Span]) -> Vec<(&str, Category, Source)> {
        spans.iter().map(|s| (s.text.as_str(), s.category, s.source)).collect()
    }

    #[test]
    fn higher_priority_wins_overlap() {
        // A model "person" span overlapping a rule personnummer span: rule wins.
        let spans = vec![
            Span::new(0, 11, "900101-1234", Category::Person, Source::Model, 0.8),
            Span::new(0, 11, "900101-1234", Category::Personnummer, Source::Rule, 1.0),
        ];
        let kept = resolve("900101-1234", spans, &enabled_all());
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].category, Category::Personnummer);
    }

    #[test]
    fn whole_name_from_model_beats_the_parts_the_lists_know() {
        // The name lists know "Lars-Erik" and "Bengtsson" but not "Krok". When the lists always
        // won, the model's whole name was dropped and "Krok" left in the text.
        let text = "Rektorn Lars-Erik Bengtsson-Krok föreslog ett möte med BUP i Lund.";
        let spans = vec![
            hit(text, "Lars-Erik", Category::Person, Source::Dictionary),
            hit(text, "Bengtsson", Category::Person, Source::Dictionary),
            hit(text, "Lars-Erik Bengtsson-Krok", Category::Person, Source::Model),
        ];
        let kept = resolve(text, spans, &enabled_all());
        assert_eq!(shape(&kept), [("Lars-Erik Bengtsson-Krok", Category::Person, Source::Model)]);
    }

    #[test]
    fn model_beats_name_and_place_lists_at_equal_length() {
        // "Lund" is a surname in one list and a municipality in another; the model reads "i Lund".
        let text = "i Lund";
        let spans = vec![
            hit(text, "Lund", Category::Person, Source::Dictionary),
            hit(text, "Lund", Category::Plats, Source::Dictionary),
            hit(text, "Lund", Category::Plats, Source::Model),
        ];
        assert_eq!(shape(&resolve(text, spans, &enabled_all())), [("Lund", Category::Plats, Source::Model)]);
    }

    #[test]
    fn lists_for_what_the_model_cannot_answer_with_beat_it_at_equal_length() {
        let text = "Concerta mot ADHD i projekt Solros";
        let spans = vec![
            hit(text, "Concerta", Category::Person, Source::Model),
            hit(text, "Concerta", Category::Medicin, Source::Dictionary),
            hit(text, "ADHD", Category::Organisation, Source::Model),
            hit(text, "ADHD", Category::Diagnos, Source::Dictionary),
            hit(text, "Solros", Category::Organisation, Source::Model),
            hit(text, "Solros", Category::Egen, Source::Dictionary),
        ];
        assert_eq!(
            shape(&resolve(text, spans, &enabled_all())),
            [
                ("Concerta", Category::Medicin, Source::Dictionary),
                ("ADHD", Category::Diagnos, Source::Dictionary),
                ("Solros", Category::Egen, Source::Dictionary),
            ]
        );
    }

    #[test]
    fn without_a_model_hit_the_order_of_the_lists_decides() {
        let text = "i Lund";
        let spans = vec![
            hit(text, "Lund", Category::Person, Source::Dictionary),
            hit(text, "Lund", Category::Plats, Source::Dictionary),
        ];
        assert_eq!(shape(&resolve(text, spans, &enabled_all())), [("Lund", Category::Person, Source::Dictionary)]);
    }

    #[test]
    fn what_is_left_of_a_span_that_yields_is_still_masked() {
        // The rest of the name, without the space that separated it from the part that won.
        let text = "Kalle Svensson-Berg kom";
        let spans = vec![
            hit(text, "Kalle", Category::Egen, Source::Manual),
            hit(text, "Kalle Svensson-Berg", Category::Person, Source::Model),
        ];
        assert_eq!(
            shape(&resolve(text, spans, &enabled_all())),
            [("Kalle", Category::Egen, Source::Manual), ("Svensson-Berg", Category::Person, Source::Model)]
        );

        // Cut in the middle: both ends remain. Offsets are bytes ("Å" and "Ö" are two each).
        let text = "Åsa 070-123 45 67 Öberg-Ek kom";
        let spans = vec![
            hit(text, "070-123 45 67", Category::Telefon, Source::Rule),
            hit(text, "Åsa 070-123 45 67 Öberg-Ek", Category::Person, Source::Model),
        ];
        let kept = resolve(text, spans, &enabled_all());
        assert_eq!(
            shape(&kept),
            [
                ("Åsa", Category::Person, Source::Model),
                ("070-123 45 67", Category::Telefon, Source::Rule),
                ("Öberg-Ek", Category::Person, Source::Model),
            ]
        );
        assert!(kept.iter().all(|s| text[s.start..s.end] == s.text));

        // Nothing but a hyphen is left: no span for it.
        let text = "Bengtsson-Krok";
        let spans = vec![
            hit(text, "Bengtsson", Category::Person, Source::Rule),
            hit(text, "Krok", Category::Person, Source::Rule),
            hit(text, "Bengtsson-Krok", Category::Person, Source::Model),
        ];
        assert_eq!(resolve(text, spans, &enabled_all()).len(), 2);
    }

    #[test]
    fn disabled_category_filtered() {
        let spans = vec![Span::new(0, 4, "Lund", Category::Plats, Source::Model, 0.9)];
        let enabled: HashSet<Category> = [Category::Person].into_iter().collect();
        assert!(resolve("Lund", spans, &enabled).is_empty());
    }

    #[test]
    fn applies_consistent_pseudonyms() {
        // Byte offsets ("ä" is 2 bytes, so "träffade" occupies bytes 5..14).
        let text = "Anna träffade Anna och Erik.";
        let spans = vec![
            Span::new(0, 4, "Anna", Category::Person, Source::Model, 0.9),
            Span::new(15, 19, "Anna", Category::Person, Source::Model, 0.9),
            Span::new(24, 28, "Erik", Category::Person, Source::Model, 0.9),
        ];
        let resolved = resolve(text, spans, &enabled_all());
        let mut p = Pseudonymizer::new();
        let res = apply(text, &resolved, &mut p);
        assert_eq!(res.text, "Person 1 träffade Person 1 och Person 2.");
    }
}
