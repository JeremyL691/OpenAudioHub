//! Merging chunk results into one transcript with absolute timestamps (spec section 11).

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::transcribe::{Segment, Transcript};

const SAMPLE_RATE: f64 = 16_000.0;
/// Overshoot past the chunk end that is still accepted (50 ms).
const GUARD_SECONDS: f64 = 0.050;
const OVERLAP_TOLERANCE_MS: i64 = 50;
const BOUNDARY_WORDS: usize = 8;

/// A chunk's stored provider answer.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Stored {
    pub text: String,
    pub language: Option<String>,
    pub segments: Vec<Segment>,
}

pub struct ChunkIn<'a> {
    pub index: usize,
    pub start_sample: u64,
    pub end_sample: u64,
    pub result: &'a Stored,
}

pub struct Merged {
    pub transcript: Transcript,
    /// Timeline items, empty when the timestamps could not be kept.
    pub timeline: Vec<Value>,
    pub timestamp_source: Option<&'static str>,
    pub needs_alignment: bool,
}

/// Item of the merged timeline, in milliseconds.
#[derive(Clone)]
struct Item {
    start_ms: i64,
    end_ms: i64,
    text: String,
    speaker: Option<String>,
    chunk_index: usize,
    correction: Option<(i64, i64)>,
    start_trimmed: bool,
}

#[derive(Clone, Copy)]
struct Overlap {
    start_ms: i64,
    end_ms: i64,
}

impl Overlap {
    fn between(left: &ChunkIn, right: &ChunkIn) -> Option<Self> {
        let start_ms =
            ms_round(left.start_sample.max(right.start_sample) as f64 / SAMPLE_RATE * 1000.0);
        let end_ms = ms_round(left.end_sample.min(right.end_sample) as f64 / SAMPLE_RATE * 1000.0);
        (start_ms < end_ms).then_some(Self { start_ms, end_ms })
    }

    fn touches(self, item: &Item) -> bool {
        item.start_ms < self.end_ms + OVERLAP_TOLERANCE_MS
            && item.end_ms > self.start_ms - OVERLAP_TOLERANCE_MS
    }
}

/// Round half to even, for millisecond values.
fn ms_round(ms: f64) -> i64 {
    ms.round_ties_even() as i64
}

/// Timeline of one chunk, or `None` when its timestamps are invalid.
fn chunk_items(chunk: &ChunkIn) -> Option<Vec<Item>> {
    let segments: Vec<&Segment> = chunk
        .result
        .segments
        .iter()
        .filter(|s| !s.text.trim().is_empty())
        .collect();
    if segments.is_empty() {
        return (chunk.result.text.trim().is_empty()).then(Vec::new);
    }
    let chunk_start = chunk.start_sample as f64 / SAMPLE_RATE;
    let chunk_len = (chunk.end_sample - chunk.start_sample) as f64 / SAMPLE_RATE;
    let chunk_end_ms = ms_round(chunk.end_sample as f64 / SAMPLE_RATE * 1000.0);
    let mut items = Vec::with_capacity(segments.len());
    let mut previous = 0.0f64;
    for seg in segments {
        if !seg.start.is_finite()
            || !seg.end.is_finite()
            || seg.start < 0.0
            || seg.end <= seg.start
            || seg.start < previous
        {
            return None;
        }
        previous = seg.start;
        let over = seg.end - chunk_len;
        if over > GUARD_SECONDS + 1e-9 {
            return None;
        }
        let raw_end_ms = ms_round((chunk_start + seg.end) * 1000.0);
        let start_ms = ms_round((chunk_start + seg.start) * 1000.0);
        let (end_ms, correction) = if over > 0.0 {
            (chunk_end_ms, Some((raw_end_ms, chunk_end_ms)))
        } else {
            (raw_end_ms, None)
        };
        if end_ms <= start_ms {
            return None;
        }
        items.push(Item {
            start_ms,
            end_ms,
            text: seg.text.clone(),
            speaker: seg.speaker.clone(),
            chunk_index: chunk.index,
            correction,
            start_trimmed: false,
        });
    }
    Some(items)
}

pub fn merge(chunks: &[ChunkIn]) -> Merged {
    let language = match chunks.first().and_then(|c| c.result.language.clone()) {
        Some(first)
            if chunks
                .iter()
                .all(|c| c.result.language.as_deref() == Some(first.as_str())) =>
        {
            Some(first)
        }
        _ => None,
    };

    let mut items: Vec<Item> = Vec::new();
    let mut untimed = Vec::new();
    let mut pieces = Vec::with_capacity(chunks.len());
    let mut previous_boundary: Option<Vec<Item>> = None;
    for (index, chunk) in chunks.iter().enumerate() {
        let found = chunk_items(chunk);
        let mut text = chunk.result.text.trim();
        let overlap = index
            .checked_sub(1)
            .and_then(|index| Overlap::between(&chunks[index], chunk));
        let mut trim = overlap.map_or(0, |window| {
            matching_boundary(
                previous_boundary.as_deref(),
                found.as_deref(),
                pieces[index - 1],
                text,
                window,
            )
        });
        if trim > 0 && previous_boundary.is_none() && found.is_some() {
            let previous = &mut pieces[index - 1];
            *previous = drop_suffix_words(previous, trim);
            trim = 0;
        }
        text = drop_prefix_words(text, trim);
        pieces.push(text);
        previous_boundary = found
            .as_ref()
            .map(|items| items[items.len().saturating_sub(BOUNDARY_WORDS)..].to_vec());
        match found {
            Some(found) => {
                if let Some(window) = overlap.filter(|_| trim > 0) {
                    items.extend(trim_timed_prefix(found, trim, window));
                } else {
                    items.extend(found);
                }
            }
            None => untimed.push(index),
        }
    }
    let gaps: Vec<_> = untimed
        .into_iter()
        .filter(|&index| !pieces[index].is_empty())
        .map(|index| {
            let chunk = &chunks[index];
            json!({
                "start_ms": ms_round(chunk.start_sample as f64 / SAMPLE_RATE * 1000.0),
                "end_ms": ms_round(chunk.end_sample as f64 / SAMPLE_RATE * 1000.0),
                "text": pieces[index],
                "chunk_index": chunk.index,
                "timestamp_source": "missing",
            })
        })
        .collect();
    pieces.retain(|piece| !piece.is_empty());
    let text = pieces.join("\n\n");
    let needs_alignment = !gaps.is_empty();
    if needs_alignment && items.is_empty() {
        return Merged {
            transcript: Transcript {
                text,
                language,
                segments: Vec::new(),
            },
            timeline: Vec::new(),
            timestamp_source: None,
            needs_alignment: true,
        };
    }
    items.sort_by_key(|i| (i.start_ms, i.end_ms));

    let normalized = items
        .iter()
        .any(|i| i.correction.is_some() || i.start_trimmed);
    let timestamp_source = if items.is_empty() {
        None
    } else if needs_alignment {
        Some("partial")
    } else if normalized {
        Some("normalized")
    } else {
        Some("native")
    };
    let mut timeline: Vec<_> = items
        .iter()
        .map(|i| {
            let source = if i.correction.is_some() || i.start_trimmed {
                "normalized"
            } else {
                "native"
            };
            let mut v = json!({
                "start_ms": i.start_ms,
                "end_ms": i.end_ms,
                "text": i.text,
                "timestamp_source": source,
                "chunk_index": i.chunk_index,
            });
            if let Some(speaker) = &i.speaker {
                v["speaker_id"] = json!(speaker);
                v["speaker_scope"] = json!("chunk");
            }
            if let Some((original, normalized_end)) = i.correction {
                v["timestamp_correction"] = json!({
                    "reason": "chunk_end_guard",
                    "original_end_ms": original,
                    "normalized_end_ms": normalized_end,
                    "chunk_index": i.chunk_index,
                });
            }
            v
        })
        .collect();
    timeline.extend(gaps);
    timeline.sort_by_key(|row| row["start_ms"].as_i64());
    let segments = items
        .into_iter()
        .map(|i| Segment {
            start: i.start_ms as f64 / 1000.0,
            end: i.end_ms as f64 / 1000.0,
            text: i.text,
            speaker: i.speaker,
        })
        .collect();
    Merged {
        transcript: Transcript {
            text,
            language,
            segments,
        },
        timeline,
        timestamp_source,
        needs_alignment,
    }
}

fn trim_timed_prefix(
    items: Vec<Item>,
    mut count: usize,
    overlap: Overlap,
) -> impl Iterator<Item = Item> {
    items.into_iter().filter_map(move |mut item| {
        if count == 0 {
            return Some(item);
        }
        let words = item.text.split_whitespace().count();
        if words <= count {
            count -= words;
            return None;
        }
        item.text = drop_prefix_words(&item.text, count).to_owned();
        count = 0;
        // The cut is a known bound, unlike an interpolated word time. Keep a
        // cue wholly inside the overlap when clipping would erase its duration.
        if item.start_ms < overlap.end_ms && overlap.end_ms < item.end_ms {
            item.start_ms = overlap.end_ms;
            item.start_trimmed = true;
        }
        Some(item)
    })
}

fn boundary_words<'a>(
    items: Option<&[Item]>,
    text: &'a str,
    tail: bool,
    overlap: Overlap,
) -> Vec<&'a str> {
    let words = text.split_whitespace();
    match (items, tail) {
        (None, true) => words.rev().take(BOUNDARY_WORDS).collect(),
        (None, false) => words.take(BOUNDARY_WORDS).collect(),
        (Some(items), true) => words
            .rev()
            .take(BOUNDARY_WORDS)
            .zip(
                items
                    .iter()
                    .rev()
                    .take_while(|item| overlap.touches(item))
                    .flat_map(|item| item.text.split_whitespace().rev()),
            )
            .take_while(|(word, segment)| same_word(word, segment))
            .map(|(word, _)| word)
            .collect(),
        (Some(items), false) => words
            .take(BOUNDARY_WORDS)
            .zip(
                items
                    .iter()
                    .take_while(|item| overlap.touches(item))
                    .flat_map(|item| item.text.split_whitespace()),
            )
            .take_while(|(word, segment)| same_word(word, segment))
            .map(|(word, _)| word)
            .collect(),
    }
}

fn matching_boundary(
    left: Option<&[Item]>,
    right: Option<&[Item]>,
    left_text: &str,
    right_text: &str,
    overlap: Overlap,
) -> usize {
    let left_words = boundary_words(left, left_text, true, overlap);
    let right_words = boundary_words(right, right_text, false, overlap);
    let single = left
        .and_then(|items| items.last())
        .zip(right.and_then(|items| items.first()))
        .is_some_and(|(a, b)| {
            a.start_ms == b.start_ms
                && a.end_ms == b.end_ms
                && overlap.start_ms <= a.start_ms
                && a.end_ms <= overlap.end_ms
                && a.text.split_whitespace().count() == 1
                && b.text.split_whitespace().count() == 1
        });
    (1..=left_words.len().min(right_words.len()))
        .rev()
        .find(|&count| {
            let prefix = &right_words[..count];
            (if count == 1 {
                single
            } else {
                prefix[1..].iter().any(|word| !same_word(prefix[0], word))
            }) && left_words[..count]
                .iter()
                .rev()
                .zip(prefix)
                .all(|(a, b)| same_word(a, b))
        })
        .unwrap_or(0)
}

fn same_word(left: &str, right: &str) -> bool {
    let trim = |c: char| c.is_ascii_punctuation();
    let left = left.trim_matches(trim);
    !left.is_empty() && left.eq_ignore_ascii_case(right.trim_matches(trim))
}

fn drop_prefix_words(text: &str, count: usize) -> &str {
    if count == 0 {
        return text;
    }
    text.split_whitespace().nth(count).map_or("", |word| {
        &text[word.as_ptr() as usize - text.as_ptr() as usize..]
    })
}

fn drop_suffix_words(text: &str, count: usize) -> &str {
    let Some(last_removed) = count.checked_sub(1) else {
        return text;
    };
    text.split_whitespace()
        .rev()
        .nth(last_removed)
        .map_or("", |word| {
            text[..word.as_ptr() as usize - text.as_ptr() as usize].trim_end()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(start: f64, end: f64, text: &str) -> Segment {
        Segment {
            start,
            end,
            text: text.into(),
            speaker: None,
        }
    }

    fn stored(text: &str, language: Option<&str>, segments: Vec<Segment>) -> Stored {
        Stored {
            text: text.into(),
            language: language.map(Into::into),
            segments,
        }
    }

    #[test]
    fn ties_round_to_even() {
        assert_eq!(ms_round(0.5), 0);
        assert_eq!(ms_round(1.5), 2);
        assert_eq!(ms_round(2.5), 2);
    }

    #[test]
    fn two_chunks_get_absolute_times() {
        let a = stored("one", Some("en"), vec![seg(1.0, 2.0, "one")]);
        let b = stored("two", Some("en"), vec![seg(0.5, 1.0, "two")]);
        let m = merge(&[
            ChunkIn {
                index: 0,
                start_sample: 0,
                end_sample: 160_000,
                result: &a,
            },
            ChunkIn {
                index: 1,
                start_sample: 160_000,
                end_sample: 240_000,
                result: &b,
            },
        ]);
        assert!(!m.needs_alignment);
        assert_eq!(m.transcript.text, "one\n\ntwo");
        assert_eq!(m.transcript.language.as_deref(), Some("en"));
        assert_eq!(m.timestamp_source, Some("native"));
        assert_eq!(m.timeline[1]["start_ms"], 10_500);
        assert_eq!(m.timeline[1]["end_ms"], 11_000);
    }

    #[test]
    fn small_overshoot_is_normalized_and_large_one_needs_alignment() {
        let ok = stored("x", None, vec![seg(0.0, 10.04, "x")]);
        let m = merge(&[ChunkIn {
            index: 0,
            start_sample: 0,
            end_sample: 160_000,
            result: &ok,
        }]);
        assert!(!m.needs_alignment);
        assert_eq!(m.timeline[0]["end_ms"], 10_000);
        assert_eq!(
            m.timeline[0]["timestamp_correction"]["original_end_ms"],
            10_040
        );
        assert_eq!(m.timestamp_source, Some("normalized"));

        let bad = stored("x", None, vec![seg(0.0, 10.08, "x")]);
        let m = merge(&[ChunkIn {
            index: 0,
            start_sample: 0,
            end_sample: 160_000,
            result: &bad,
        }]);
        assert!(m.needs_alignment);
        assert!(m.timeline.is_empty());
    }

    #[test]
    fn text_without_timings_needs_alignment_and_disagreeing_languages_drop() {
        let a = stored("hello", Some("en"), vec![]);
        let b = stored("hallo", Some("de"), vec![seg(0.0, 1.0, "hallo")]);
        let m = merge(&[
            ChunkIn {
                index: 0,
                start_sample: 0,
                end_sample: 16_000,
                result: &b,
            },
            ChunkIn {
                index: 1,
                start_sample: 16_000,
                end_sample: 32_000,
                result: &a,
            },
        ]);
        assert!(m.needs_alignment);
        assert_eq!(m.transcript.language, None);
        assert_eq!(m.timestamp_source, Some("partial"));
        assert_eq!(m.timeline[0]["timestamp_source"], "native");
        assert_eq!(m.timeline[1]["timestamp_source"], "missing");
        assert_eq!(m.timeline[1]["text"], "hello");
    }

    #[test]
    fn overlap_stitches_text_and_timeline_together() {
        struct Case {
            name: &'static str,
            left: Stored,
            right: Stored,
            right_start: u64,
            transcript: &'static str,
            right_cues: &'static [(&'static str, i64, &'static str)],
        }
        let cases = [
            Case {
                name: "no shared audio",
                left: stored("thank you", None, vec![seg(1.7, 2.0, "thank you")]),
                right: stored("thank you", None, vec![seg(0.0, 0.3, "thank you")]),
                right_start: 32_000,
                transcript: "thank you\n\nthank you",
                right_cues: &[("thank you", 2_000, "native")],
            },
            Case {
                name: "separate utterances despite shared audio",
                left: stored("thank you", None, vec![seg(0.5, 1.0, "thank you")]),
                right: stored("thank you", None, vec![seg(0.6, 1.0, "thank you")]),
                right_start: 24_000,
                transcript: "thank you\n\nthank you",
                right_cues: &[("thank you", 2_100, "native")],
            },
            Case {
                name: "different segment grouping with punctuation and case",
                left: stored(
                    "one two Three!",
                    None,
                    vec![seg(0.5, 2.0, "one two Three!")],
                ),
                right: stored(
                    "Two, three. four",
                    None,
                    vec![seg(0.0, 0.25, "Two,"), seg(0.25, 1.5, "three. four")],
                ),
                right_start: 24_000,
                transcript: "one two Three!\n\nfour",
                right_cues: &[("four", 2_000, "normalized")],
            },
            Case {
                name: "ambiguous repeated single word",
                left: stored("late yes", None, vec![seg(0.7, 2.0, "late yes")]),
                right: stored("yes next", None, vec![seg(0.0, 1.0, "yes next")]),
                right_start: 24_000,
                transcript: "late yes\n\nyes next",
                right_cues: &[("yes next", 1_500, "native")],
            },
            Case {
                name: "exact shared single word with word-level bounds",
                left: stored(
                    "one two",
                    None,
                    vec![seg(0.5, 1.0, "one"), seg(1.75, 2.0, "two")],
                ),
                right: stored(
                    "two three",
                    None,
                    vec![seg(0.25, 0.5, "two"), seg(0.5, 0.8, "three")],
                ),
                right_start: 24_000,
                transcript: "one two\n\nthree",
                right_cues: &[("three", 2_000, "native")],
            },
            Case {
                name: "same phrase with disjoint timestamp estimates in shared audio",
                left: stored("same phrase", None, vec![seg(1.50, 1.70, "same phrase")]),
                right: stored(
                    "same phrase next",
                    None,
                    vec![seg(0.27, 0.45, "same phrase"), seg(0.55, 0.8, "next")],
                ),
                right_start: 24_000,
                transcript: "same phrase\n\nnext",
                right_cues: &[("next", 2_050, "native")],
            },
            Case {
                name: "retained subtitle matches a separate earlier cue",
                left: stored(
                    "go right now",
                    None,
                    vec![seg(1.55, 1.62, "go"), seg(1.62, 1.95, "right now")],
                ),
                right: stored("right now go", None, vec![seg(0.0, 1.0, "right now go")]),
                right_start: 24_000,
                transcript: "go right now\n\ngo",
                right_cues: &[("go", 2_000, "normalized")],
            },
            Case {
                name: "retained subtitle wholly in overlap is not collapsed",
                left: stored("right now", None, vec![seg(1.5, 1.8, "right now")]),
                right: stored("right now go", None, vec![seg(0.1, 0.45, "right now go")]),
                right_start: 24_000,
                transcript: "right now\n\ngo",
                right_cues: &[("go", 1_600, "native")],
            },
            Case {
                name: "untimed gap uses identical trim and original chunk bounds",
                left: stored("one two three", None, vec![seg(0.5, 2.0, "one two three")]),
                right: stored("two three four", None, vec![]),
                right_start: 24_000,
                transcript: "one two three\n\nfour",
                right_cues: &[("four", 1_500, "missing")],
            },
            Case {
                name: "untimed single word is insufficient",
                left: stored("one two", None, vec![seg(0.5, 2.0, "one two")]),
                right: stored("two three", None, vec![]),
                right_start: 24_000,
                transcript: "one two\n\ntwo three",
                right_cues: &[("two three", 1_500, "missing")],
            },
        ];
        for case in cases {
            let merged = merge(&[
                ChunkIn {
                    index: 0,
                    start_sample: 0,
                    end_sample: 32_000,
                    result: &case.left,
                },
                ChunkIn {
                    index: 1,
                    start_sample: case.right_start,
                    end_sample: case.right_start + 32_000,
                    result: &case.right,
                },
            ]);
            assert_eq!(merged.transcript.text, case.transcript, "{}", case.name);
            assert_eq!(
                merged.timeline.len(),
                case.left.segments.len() + case.right_cues.len(),
                "{}",
                case.name
            );
            let right: Vec<_> = merged
                .timeline
                .iter()
                .filter(|cue| cue["chunk_index"] == 1)
                .map(|cue| {
                    (
                        cue["text"].as_str().unwrap(),
                        cue["start_ms"].as_i64().unwrap(),
                        cue["timestamp_source"].as_str().unwrap(),
                    )
                })
                .collect();
            assert_eq!(right, case.right_cues, "{}", case.name);
        }
    }

    #[test]
    fn overlap_keeps_a_timed_copy_when_the_previous_chunk_is_untimed() {
        let right = stored("same phrase", None, vec![seg(0.0, 0.45, "same phrase")]);
        for (left_text, transcript, gap, source) in [
            ("same phrase", "same phrase", None, "native"),
            (
                "intro same phrase",
                "intro\n\nsame phrase",
                Some("intro"),
                "partial",
            ),
        ] {
            let left = stored(left_text, None, vec![]);
            let merged = merge(&[
                ChunkIn {
                    index: 0,
                    start_sample: 0,
                    end_sample: 32_000,
                    result: &left,
                },
                ChunkIn {
                    index: 1,
                    start_sample: 24_000,
                    end_sample: 56_000,
                    result: &right,
                },
            ]);
            assert_eq!(merged.transcript.text, transcript);
            assert_eq!(merged.transcript.segments.len(), 1);
            assert_eq!(merged.transcript.segments[0].text, "same phrase");
            assert_eq!(merged.timestamp_source, Some(source));
            assert_eq!(merged.needs_alignment, gap.is_some());
            assert_eq!(merged.timeline.len(), 1 + usize::from(gap.is_some()));
            if let Some(gap) = gap {
                assert_eq!(merged.timeline[0]["text"], gap);
                assert_eq!(merged.timeline[0]["timestamp_source"], "missing");
                assert_eq!(merged.timeline[0]["end_ms"], 2_000);
            }
            let timed = merged.timeline.last().unwrap();
            assert_eq!(timed["text"], "same phrase");
            assert_eq!(timed["timestamp_source"], "native");
            assert_eq!(timed["start_ms"], 1_500);
            assert_eq!(timed["end_ms"], 1_950);
        }
    }
}
